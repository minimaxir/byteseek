use std::borrow::Cow;
use std::mem;

use super::number::number_len;
use super::scan::{MAX_DEPTH, Scanner, unescape};
use super::words::words;
use crate::json_scanner::{PathSegment, parse_path_pattern};
use crate::structured::{LoosePath, Stretch, StructuredEngine, with_stack_room};
use crate::{Match, SearchConfig, StructuredMode};

enum StepKind {
    Key(String),
    Index(usize),
    One,
    Any,
}

struct Step {
    kind: StepKind,
    pattern: usize,
    next: Option<usize>,
}

pub(crate) struct Pattern {
    first: usize,
    pub(crate) index: usize,
    bit: u64,
    root: bool,
}

pub(crate) struct Selector {
    steps: Vec<Step>,
    pub(crate) patterns: Vec<Pattern>,
    index_mask: u64,
}

impl Selector {
    pub(crate) fn new(paths: &[LoosePath]) -> Option<Self> {
        if paths.is_empty() || paths.len() > 64 {
            return None;
        }
        let mut steps = Vec::new();
        let mut patterns = Vec::new();
        for path in paths {
            if path.has_value() {
                return None;
            }
            let pattern_index = patterns.len();
            let start = steps.len();
            for stretch in path.stretches() {
                match stretch {
                    Stretch::One => steps.push(Step {
                        kind: StepKind::One,
                        pattern: pattern_index,
                        next: None,
                    }),
                    Stretch::Any => steps.push(Step {
                        kind: StepKind::Any,
                        pattern: pattern_index,
                        next: None,
                    }),
                    Stretch::Plain(plain) => {
                        let query = parse_path_pattern(plain, path.pattern_index()).ok()?;
                        if query.expected_value.is_some() {
                            return None;
                        }
                        for segment in query.segments {
                            let kind = match segment {
                                PathSegment::Key(key) => StepKind::Key(key),
                                PathSegment::Index(index) => StepKind::Index(index),
                            };
                            steps.push(Step {
                                kind,
                                pattern: pattern_index,
                                next: None,
                            });
                        }
                    }
                }
            }
            let end = steps.len();
            if start == end {
                if !path.stretches().is_empty() {
                    return None;
                }
                patterns.push(Pattern {
                    first: 0,
                    index: path.pattern_index(),
                    bit: 1_u64 << pattern_index,
                    root: true,
                });
                continue;
            }
            if end > 64 {
                return None;
            }
            for (bit, step) in steps.iter_mut().enumerate().take(end).skip(start) {
                step.next = (bit + 1 < end).then_some(bit + 1);
            }
            patterns.push(Pattern {
                first: start,
                index: path.pattern_index(),
                bit: 1_u64 << pattern_index,
                root: false,
            });
        }
        let index_mask = steps.iter().enumerate().fold(0, |mask, (bit, step)| {
            if matches!(&step.kind, StepKind::Index(_)) {
                mask | (1_u64 << bit)
            } else {
                mask
            }
        });
        Some(Self {
            steps,
            patterns,
            index_mask,
        })
    }

    pub(crate) fn initial(&self) -> u64 {
        let mut state = 0;
        for pattern in &self.patterns {
            if !pattern.root {
                state |= 1_u64 << pattern.first;
            }
        }
        self.close(state)
    }

    pub(crate) fn initial_accepted(&self) -> u64 {
        self.patterns
            .iter()
            .filter(|pattern| pattern.root)
            .fold(0, |accepted, pattern| accepted | pattern.bit)
    }

    pub(crate) fn path_state(&self, path: &[u8]) -> Option<(u64, u64)> {
        let query = parse_path_pattern(std::str::from_utf8(path).ok()?, 0).ok()?;
        Some(
            query.segments.into_iter().fold(
                (self.initial(), 0),
                |(state, _), segment| match segment {
                    PathSegment::Key(key) => self.child(state, Relation::Key(&key)),
                    PathSegment::Index(index) => self.child(state, Relation::Index(index)),
                },
            ),
        )
    }

    fn close(&self, mut state: u64) -> u64 {
        let mut pending = state;
        while pending != 0 {
            let bit = pending.trailing_zeros() as usize;
            pending &= pending - 1;
            if matches!(&self.steps[bit].kind, StepKind::Any)
                && let Some(next) = self.steps[bit].next
            {
                let next_bit = 1_u64 << next;
                if state & next_bit == 0 {
                    state |= next_bit;
                    pending |= next_bit;
                }
            }
        }
        state
    }

    fn has_index(&self, state: u64) -> bool {
        state & self.index_mask != 0
    }

    pub(crate) fn child(&self, mut state: u64, relation: Relation<'_>) -> (u64, u64) {
        let mut next_state = 0;
        let mut accepted = 0;
        while state != 0 {
            let bit = state.trailing_zeros() as usize;
            state &= state - 1;
            let step = &self.steps[bit];
            if matches!(&step.kind, StepKind::Any) {
                next_state |= 1_u64 << bit;
                continue;
            }
            let matches = match (&step.kind, relation) {
                (StepKind::One, _) => true,
                (StepKind::Key(expected), Relation::Key(actual)) => expected == actual,
                (StepKind::Index(expected), Relation::Index(actual)) => *expected == actual,
                _ => false,
            };
            if !matches {
                continue;
            }
            if step.next.is_none() {
                accepted |= self.patterns[step.pattern].bit;
            } else {
                next_state |= 1_u64 << (bit + 1);
            }
        }
        (self.close(next_state), accepted)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Relation<'a> {
    Key(&'a str),
    Index(usize),
}

const KEY_HASH_K: u64 = 0x9e37_79b9_7f4a_7c15;

#[inline]
fn mix_word(mut hash: u64, word: u64) -> u64 {
    hash = (hash ^ word).wrapping_mul(KEY_HASH_K);
    hash ^ (hash >> 32)
}

fn key_hash(text: &str) -> u64 {
    let bytes = text.as_bytes();
    let mut hash = bytes.len() as u64;
    if bytes.len() <= 16 {
        let (first, last) = words(bytes);
        return mix_word(mix_word(hash, first), last);
    }
    let (chunks, rest) = bytes.as_chunks::<8>();
    for chunk in chunks {
        hash = mix_word(hash, u64::from_le_bytes(*chunk));
    }
    if !rest.is_empty() {
        let mut word = [0; 8];
        word[..rest.len()].copy_from_slice(rest);
        hash = mix_word(hash, u64::from_le_bytes(word));
    }
    hash
}

pub(crate) struct Walk<'a> {
    pub(crate) scanner: Scanner<'a>,
    pub(crate) selector: Selector,
    pub(crate) matches: Vec<Match>,
    keys: Vec<u64>,
}

pub(crate) trait Sink<'a> {
    fn value(
        &mut self,
        walk: &mut Walk<'a>,
        at: usize,
        depth: usize,
        state: u64,
        accepted: u64,
    ) -> Option<usize>;
}

impl<'a> Walk<'a> {
    pub(crate) fn byte(&self, at: usize) -> Option<u8> {
        self.scanner.marks.bytes.get(at).copied()
    }

    fn scalar(&self, at: usize) -> Option<usize> {
        match self.byte(at)? {
            b'-' | b'0'..=b'9' => {
                let len = number_len(&self.scanner.marks.bytes[at..])?;
                self.scanner.scalar_end(at + len).ok()?;
                Some(at + len)
            }
            b't' => {
                self.scanner.literal(at, b"true").ok()?;
                Some(at + 4)
            }
            b'f' => {
                self.scanner.literal(at, b"false").ok()?;
                Some(at + 5)
            }
            b'n' => {
                self.scanner.literal(at, b"null").ok()?;
                Some(at + 4)
            }
            _ => None,
        }
    }

    fn string(&mut self, open: usize, keep: bool) -> Option<(usize, Cow<'a, str>)> {
        let close = self.scanner.marks.next();
        let raw = self.scanner.input.get(open + 1..close)?;
        if close == self.scanner.input.len() {
            return None;
        }
        let text = if self.scanner.marks.last_backslash > open && raw.contains('\\') {
            let mut decoded = mem::take(&mut self.scanner.decoded);
            decoded.clear();
            unescape(raw, &mut decoded)?;
            if keep {
                Cow::Owned(decoded)
            } else {
                self.scanner.decoded = decoded;
                Cow::Borrowed(raw)
            }
        } else {
            Cow::Borrowed(raw)
        };
        Some((close + 1, text))
    }

    fn duplicate(&self, key_start: usize, hash: u64) -> bool {
        let earlier = &self.keys[key_start..];
        earlier.len() < 32 && earlier.contains(&hash)
    }

    fn finish_object(&mut self, key_start: usize) -> Option<()> {
        let keys = &mut self.keys[key_start..];
        if keys.len() > 32 {
            keys.sort_unstable();
            if keys.windows(2).any(|pair| pair[0] == pair[1]) {
                return None;
            }
        }
        self.keys.truncate(key_start);
        Some(())
    }

    fn read_key(&mut self, at: usize, key_start: usize) -> Option<(usize, Cow<'a, str>)> {
        if self.byte(at) != Some(b'"') {
            return None;
        }
        let (_, key) = self.string(at, true)?;
        let hash = key_hash(key.as_ref());
        if self.duplicate(key_start, hash) {
            return None;
        }
        self.keys.push(hash);
        let colon = self.scanner.marks.next();
        if self.byte(colon) != Some(b':') {
            return None;
        }
        let value_at = self.scanner.marks.next();
        Some((value_at, key))
    }

    pub(crate) fn record(&mut self, start: usize, mut accepted: u64, open: &mut Vec<usize>) {
        while accepted != 0 {
            let bit = accepted.trailing_zeros() as usize;
            open.push(self.matches.len());
            self.matches.push(Match {
                start,
                end: start,
                pattern_index: self.selector.patterns[bit].index,
            });
            accepted &= accepted - 1;
        }
    }

    pub(crate) fn value<S: Sink<'a>>(
        &mut self,
        sink: &mut S,
        at: usize,
        depth: usize,
        state: u64,
        accepted: u64,
    ) -> Option<usize> {
        if state == 0 && accepted == 0 {
            return self.skim(at, depth);
        }
        if accepted != 0 {
            return sink.value(self, at, depth, state, accepted);
        }
        match self.byte(at)? {
            b'"' => self.string(at, false).map(|(end, _)| end),
            b'{' => self.object(sink, depth, state),
            b'[' => self.list(sink, depth, state),
            _ => self.scalar(at),
        }
    }

    pub(crate) fn skim(&mut self, at: usize, depth: usize) -> Option<usize> {
        match self.byte(at)? {
            b'"' => self.string(at, false).map(|(end, _)| end),
            b'{' => self.skim_object(depth),
            b'[' => self.skim_list(depth),
            _ => self.scalar(at),
        }
    }

    fn next_item(&mut self, close: u8) -> Option<(usize, bool)> {
        let at = self.scanner.marks.next();
        match self.byte(at) {
            Some(b',') => Some((self.scanner.marks.next(), true)),
            Some(byte) if byte == close => Some((at + 1, false)),
            _ => None,
        }
    }

    fn list_impl(
        &mut self,
        depth: usize,
        mut visit: impl FnMut(&mut Self, usize) -> Option<usize>,
    ) -> Option<usize> {
        if depth >= MAX_DEPTH {
            return None;
        }
        let mut next = self.scanner.marks.next();
        if self.byte(next) == Some(b']') {
            return Some(next + 1);
        }
        loop {
            visit(self, next)?;
            let (following, more) = self.next_item(b']')?;
            if !more {
                return Some(following);
            }
            next = following;
        }
    }

    fn skim_list(&mut self, depth: usize) -> Option<usize> {
        self.list_impl(depth, |walk, at| walk.skim(at, depth + 1))
    }

    pub(crate) fn list<S: Sink<'a>>(
        &mut self,
        sink: &mut S,
        depth: usize,
        state: u64,
    ) -> Option<usize> {
        let track_index = self.selector.has_index(state);
        let mut index = 0;
        self.list_impl(depth, |walk, at| {
            let (child_state, accepted) = if state == 0 {
                (0, 0)
            } else {
                walk.selector
                    .child(state, Relation::Index(if track_index { index } else { 0 }))
            };
            let result = if state == 0 {
                walk.skim(at, depth + 1)
            } else {
                walk.value(sink, at, depth + 1, child_state, accepted)
            };
            if track_index {
                index += 1;
            }
            result
        })
    }

    fn object_impl(
        &mut self,
        depth: usize,
        mut visit: impl FnMut(&mut Self, usize, Cow<'a, str>) -> Option<usize>,
    ) -> Option<usize> {
        if depth >= MAX_DEPTH {
            return None;
        }
        let mut next = self.scanner.marks.next();
        if self.byte(next) == Some(b'}') {
            return Some(next + 1);
        }
        let key_start = self.keys.len();
        let end = loop {
            let (value_at, key) = self.read_key(next, key_start)?;
            visit(self, value_at, key)?;
            let (following, more) = self.next_item(b'}')?;
            if !more {
                break following;
            }
            next = following;
        };
        self.finish_object(key_start)?;
        Some(end)
    }

    fn skim_object(&mut self, depth: usize) -> Option<usize> {
        self.object_impl(depth, |walk, value_at, _| walk.skim(value_at, depth + 1))
    }

    pub(crate) fn object<S: Sink<'a>>(
        &mut self,
        sink: &mut S,
        depth: usize,
        state: u64,
    ) -> Option<usize> {
        self.object_impl(depth, |walk, value_at, key| {
            let (child_state, accepted) = if state == 0 {
                (0, 0)
            } else {
                walk.selector.child(state, Relation::Key(key.as_ref()))
            };
            if state == 0 {
                walk.skim(value_at, depth + 1)
            } else {
                walk.value(sink, value_at, depth + 1, child_state, accepted)
            }
        })
    }
}

pub(crate) struct Spans;

impl<'a> Sink<'a> for Spans {
    fn value(
        &mut self,
        walk: &mut Walk<'a>,
        at: usize,
        depth: usize,
        state: u64,
        accepted: u64,
    ) -> Option<usize> {
        let container = matches!(walk.byte(at), Some(b'{' | b'['));
        let mut open = Vec::new();
        walk.record(at, accepted, &mut open);
        let end = if !container || state == 0 {
            walk.skim(at, depth)?
        } else {
            match walk.byte(at)? {
                b'{' => walk.object(self, depth, state)?,
                b'[' => walk.list(self, depth, state)?,
                _ => return None,
            }
        };
        for index in open {
            walk.matches[index].end = end;
        }
        Some(end)
    }
}

pub(crate) fn make_walk<'a>(selector: Selector, input: &'a str) -> Walk<'a> {
    Walk {
        scanner: Scanner::new(input),
        selector,
        matches: Vec::new(),
        keys: Vec::new(),
    }
}

pub(crate) fn run<'a, S: Sink<'a>>(
    walk: &mut Walk<'a>,
    sink: &mut S,
    first: usize,
    state: u64,
) -> Option<()> {
    walk.value(sink, first, 0, state, walk.selector.initial_accepted())?;
    if walk.scanner.marks.next() != walk.scanner.input.len() || walk.scanner.marks.invalid {
        return None;
    }
    Some(())
}

/// Whether `text` is one valid JSON document whose objects don't repeat keys. Few valid ones are
/// taken for invalid.
pub(crate) fn is_valid_json(text: &str) -> bool {
    let selector = Selector {
        steps: Vec::new(),
        patterns: Vec::new(),
        index_mask: 0,
    };
    let mut walk = make_walk(selector, text);
    let first = walk.scanner.marks.next();
    run(&mut walk, &mut Spans, first, 0).is_some()
}

pub(crate) fn prepare(
    engine: &StructuredEngine,
    config: SearchConfig,
    limit: usize,
) -> Option<Selector> {
    let allowed = SearchConfig {
        structured_mode: Some(StructuredMode::Json),
        max_matches: config.max_matches(),
        ..SearchConfig::default()
    };
    if config != allowed || limit == 0 {
        return None;
    }
    Selector::new(engine.select_paths()?)
}

pub(crate) fn span_search_json(
    engine: &StructuredEngine,
    document: &str,
    config: SearchConfig,
    limit: usize,
) -> Option<Vec<Match>> {
    span_search(prepare(engine, config, limit)?, document, limit)
}

pub(crate) fn span_search(selector: Selector, document: &str, limit: usize) -> Option<Vec<Match>> {
    let mut walk = make_walk(selector, document);
    let first = walk.scanner.marks.next();
    let state = walk.selector.initial();
    let mut spans = Spans;
    with_stack_room(|| run(&mut walk, &mut spans, first, state))?;
    walk.matches.truncate(limit);
    Some(walk.matches)
}

#[cfg(test)]
mod tests {
    use super::key_hash;

    #[test]
    fn key_hash_covers_short_and_long_keys() {
        for len in 0..=16 {
            let base = "a".repeat(len);
            for at in 0..len {
                let mut changed = base.clone().into_bytes();
                changed[at] = b'b';
                let changed = String::from_utf8(changed).expect("ASCII key");
                assert_ne!(key_hash(&base), key_hash(&changed));
            }
        }
        let left = "node_modules/@scope/package-000001/dist";
        let right = "node_modules/@scope/package-000002/dist";
        assert_ne!(key_hash(left), key_hash(right));
    }
}
