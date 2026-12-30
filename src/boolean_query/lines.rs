use std::ops::Range;

use aho_corasick::automaton::{Automaton, StateID};
use aho_corasick::nfa::{contiguous, noncontiguous};
use aho_corasick::{Anchored, MatchKind, dfa};
use memchr::memrchr;

use super::anchors::{AnchorCache, BooleanLinePlan, SAMPLED_HAYSTACK_LEN};
use super::program::Tally;
use super::{BooleanQueryEngine, Windows};
use crate::{CaseMode, Match, SearchConfig, SearchError, is_word_boundary, line_end_from};

/// Most bytes of terms compiled into a DFA, whose table takes at most a kilobyte for each.
const DFA_MAX_TERM_BYTES: usize = 32 * 1024;

/// Lines with an anchor before the first review of whether it is rare enough to look for.
const FIRST_REVIEW: usize = 8;
/// How many times as many each later review is after, since a plan is likely to stay good.
const REVIEW_GROWTH: usize = 8;

/// Finds every occurrence of every term in one pass, however many terms there are.
#[derive(Debug)]
pub(super) enum TermAutomaton {
    Dfa(dfa::DFA),
    /// Several times slower, but its size stays in proportion to the terms.
    Nfa(contiguous::NFA),
}

/// Where a pass over a haystack is: after the byte before `at`, in `state`.
#[derive(Clone, Copy)]
struct Cursor {
    at: usize,
    state: StateID,
}

impl TermAutomaton {
    /// Whether [`Self::new`] can't fail. An automaton has at most a state for each byte of
    /// `terms`, each with up to 256 transitions and an occurrence of every term, and numbers
    /// all of these below 2^31.
    pub(super) fn always_compiles(terms: &[Vec<u8>]) -> bool {
        let states = terms.iter().map(Vec::len).sum::<usize>() + 1;
        states.saturating_mul(terms.len() + 256) < 1 << 31
    }

    pub(super) fn new(terms: &[Vec<u8>], case_mode: CaseMode) -> Result<Self, SearchError> {
        let build = || {
            let nfa = noncontiguous::Builder::new()
                .match_kind(MatchKind::Standard)
                .ascii_case_insensitive(case_mode == CaseMode::AsciiInsensitive)
                .prefilter(false)
                .build(terms)?;
            if terms.iter().map(Vec::len).sum::<usize>() <= DFA_MAX_TERM_BYTES {
                dfa::Builder::new()
                    .build_from_noncontiguous(&nfa)
                    .map(Self::Dfa)
            } else {
                contiguous::Builder::new()
                    .build_from_noncontiguous(&nfa)
                    .map(Self::Nfa)
            }
        };
        build().map_err(|error| SearchError::AutomatonBuild {
            message: error.to_string(),
        })
    }
}

fn start_of(automaton: &impl Automaton, at: usize) -> Cursor {
    let state = automaton
        .start_state(Anchored::No)
        .expect("term automata search unanchored");
    Cursor { at, state }
}

/// Moves `cursor` past the next byte that ends a term, or to the end of `haystack`. Returns
/// whether it ends one.
#[inline(always)]
fn advance(automaton: &impl Automaton, haystack: &[u8], cursor: &mut Cursor) -> bool {
    let mut state = cursor.state;
    for (offset, &byte) in haystack[cursor.at..].iter().enumerate() {
        state = automaton.next_state(Anchored::No, state, byte);
        // Without a prefilter, only matching states are special.
        if automaton.is_special(state) {
            cursor.at += offset + 1;
            cursor.state = state;
            return true;
        }
    }
    cursor.at = haystack.len();
    false
}

/// The occurrences of terms ending at `cursor`, whose state must be a matching one.
#[inline(always)]
fn occurrences(
    automaton: &impl Automaton,
    haystack: &[u8],
    cursor: Cursor,
    config: SearchConfig,
) -> impl Iterator<Item = Match> {
    (0..automaton.match_len(cursor.state))
        .map(move |position| {
            let term = automaton.match_pattern(cursor.state, position);
            Match {
                start: cursor.at - automaton.pattern_len(term),
                end: cursor.at,
                pattern_index: term.as_usize(),
            }
        })
        .filter(move |found| {
            !config.whole_word() || is_word_boundary(haystack, found.start, found.end)
        })
}

/// A line, known by a byte on it.
#[derive(Debug, Clone, Copy)]
pub(super) struct FoundLine {
    /// The offset of some byte of the line, or of its end.
    at: usize,
    /// The offset of its line feed, or of the end of the haystack.
    pub(super) end: usize,
}

/// The start of the line of `haystack` that `at` is on. A line starts at `from`, and `at` is on
/// that or a later one.
fn line_start_from(haystack: &[u8], from: usize, at: usize) -> usize {
    memrchr(b'\n', &haystack[from..at]).map_or(from, |feed| from + feed + 1)
}

/// Finds, in order, the lines of a haystack whose terms change their outcome from that of a
/// line without terms.
pub(super) struct ChangedLines<'e> {
    engine: &'e BooleanQueryEngine,
    config: SearchConfig,
    plan: BooleanLinePlan,
    tally: Tally<'e>,
    /// Memory for searches for the anchor.
    cache: Option<AnchorCache<'e>>,
    /// Whether the plan was made without sampling even a large text, as the search may stop.
    is_unsampled: bool,
    /// Lines the anchor was found on since the plan was last reviewed.
    candidates: usize,
    /// Bytes of haystack passed since then.
    passed: usize,
    /// How many candidates the next review is after.
    review_after: usize,
    /// What the last window was searched for.
    terms: Vec<Match>,
    /// Which of `terms` are on the last line found in a window.
    on_line: Range<usize>,
    /// The terms of the last line found otherwise.
    line_terms: Vec<Match>,
    windows: Windows,
}

impl<'e> ChangedLines<'e> {
    /// Finds lines by `plan`, which is for a search that `may_stop` early or for one that won't.
    pub(super) fn new(
        engine: &'e BooleanQueryEngine,
        config: SearchConfig,
        plan: BooleanLinePlan,
        may_stop: bool,
    ) -> Self {
        Self {
            engine,
            config,
            plan,
            tally: Tally::new(&engine.program),
            cache: None,
            is_unsampled: may_stop,
            candidates: 0,
            passed: 0,
            review_after: FIRST_REVIEW,
            terms: Vec::new(),
            on_line: 0..0,
            line_terms: Vec::new(),
            windows: Windows::new(may_stop),
        }
    }

    /// Finds the first such line of `haystack` from the line starting at `from` on, which is
    /// the first or the one after a line found before.
    #[inline]
    pub(super) fn next(&mut self, haystack: &[u8], mut from: usize) -> Option<FoundLine> {
        let Self { engine, config, .. } = *self;
        while from < haystack.len() {
            let ahead = &haystack[from..];
            if self.candidates == self.review_after {
                self.review_plan(ahead);
            }
            let anchor = match self.plan {
                BooleanLinePlan::Anchor(anchor) => anchor,
                BooleanLinePlan::AnchorWindows(_) | BooleanLinePlan::Windows => {
                    return self.next_in_windows(haystack, from);
                }
                BooleanLinePlan::Scan => {
                    return engine.scan_for_changed_line(haystack, from, config, &mut self.tally);
                }
            };
            let (at, found) = engine.find_anchor(anchor, ahead, config, &mut self.cache)?;
            let at = from + at;
            let line = line_start_from(haystack, from, at)..line_end_from(haystack, at);
            self.candidates += 1;
            self.passed += line.end - from;
            if engine.line_changes(&haystack[line.clone()], found, config, &mut self.tally) {
                return Some(FoundLine {
                    at: line.start,
                    end: line.end,
                });
            }
            from = line.end + 1;
        }
        None
    }

    /// Plans anew if the anchor has been common. `ahead` is text to come.
    fn review_plan(&mut self, ahead: &[u8]) {
        let is_long = self.passed.min(ahead.len()) >= SAMPLED_HAYSTACK_LEN;
        let plan = if self.is_unsampled && is_long {
            self.is_unsampled = false;
            self.engine.line_count_plan(ahead, self.config)
        } else {
            let spacing = self.passed / self.candidates;
            (self.engine).review_plan(self.plan, spacing, ahead, self.config)
        };
        if plan != self.plan {
            self.plan = plan;
            // The cache was that of the anchor before.
            self.cache = None;
        }
        (self.candidates, self.passed) = (0, 0);
        self.review_after *= REVIEW_GROWTH;
    }

    /// [`Self::next`] by searching windows of whole lines for the anchor or for all terms.
    fn next_in_windows(&mut self, haystack: &[u8], from: usize) -> Option<FoundLine> {
        self.windows.start_at(from);
        loop {
            while let Some(first) = self.terms.get(self.on_line.end) {
                let first_start = first.start;
                let line_end = line_end_from(haystack, first_start);
                let rest = &self.terms[self.on_line.end..];
                let count = rest.iter().take_while(|it| it.start < line_end).count();
                self.on_line = self.on_line.end..self.on_line.end + count;
                let terms = &self.terms[self.on_line.clone()];
                let differs = if let BooleanLinePlan::AnchorWindows(anchor) = self.plan {
                    let line = &haystack[line_start_from(haystack, 0, first_start)..line_end];
                    let found = self
                        .engine
                        .anchor_term_at(anchor, &haystack[first_start..line_end]);
                    (self.engine).line_changes(line, found, self.config, &mut self.tally)
                } else {
                    self.tally.count(terms);
                    self.tally.differs()
                };
                if differs {
                    return Some(FoundLine {
                        at: first_start,
                        end: line_end,
                    });
                }
            }
            let window = self.windows.next(haystack)?;
            let (engine, config, terms) = (self.engine, self.config, &mut self.terms);
            match self.plan {
                BooleanLinePlan::AnchorWindows(anchor) => {
                    engine.collect_anchor(anchor, haystack, window, config, terms);
                }
                BooleanLinePlan::Anchor(_) | BooleanLinePlan::Windows | BooleanLinePlan::Scan => {
                    engine.collect_terms(haystack, window, config, terms);
                }
            }
            self.on_line = 0..0;
        }
    }

    /// The occurrences of terms on `line` of `haystack`, which was found last.
    pub(super) fn terms(&mut self, haystack: &[u8], line: FoundLine) -> &[Match] {
        if self.plan == BooleanLinePlan::Windows {
            return &self.terms[self.on_line.clone()];
        }
        let line = line_start_from(haystack, 0, line.at)..line.end;
        (self.engine).collect_terms(haystack, line, self.config, &mut self.line_terms);
        &self.line_terms
    }
}

impl BooleanQueryEngine {
    /// Finds the next line like [`ChangedLines::next`], in one pass over all terms.
    pub(super) fn scan_for_changed_line(
        &self,
        haystack: &[u8],
        from: usize,
        config: SearchConfig,
        tally: &mut Tally,
    ) -> Option<FoundLine> {
        match self.automaton() {
            TermAutomaton::Dfa(dfa) => self.scan(dfa, haystack, from, config, tally),
            TermAutomaton::Nfa(nfa) => self.scan(nfa, haystack, from, config, tally),
        }
    }

    fn scan(
        &self,
        automaton: &impl Automaton,
        haystack: &[u8],
        mut from: usize,
        config: SearchConfig,
        tally: &mut Tally,
    ) -> Option<FoundLine> {
        while from < haystack.len() {
            let mut cursor = start_of(automaton, from);
            if !advance(automaton, haystack, &mut cursor) {
                return None;
            }
            let line_end = line_end_from(haystack, cursor.at);
            tally.reset();
            let changed = loop {
                let settled = occurrences(automaton, haystack, cursor, config)
                    .any(|found| tally.see(found.pattern_index));
                if settled {
                    break false;
                }
                if self.is_one_way && tally.differs() {
                    break true;
                }
                if !advance(automaton, &haystack[..line_end], &mut cursor) {
                    break tally.differs();
                }
            };
            if changed {
                return Some(FoundLine {
                    at: cursor.at,
                    end: line_end,
                });
            }
            from = line_end + 1;
        }
        None
    }

    /// Replaces `terms` with every occurrence of a term in `range` of `haystack`, which holds
    /// whole lines, by where they start.
    pub(super) fn collect_terms(
        &self,
        haystack: &[u8],
        range: Range<usize>,
        config: SearchConfig,
        terms: &mut Vec<Match>,
    ) {
        fn collect(
            automaton: &impl Automaton,
            haystack: &[u8],
            from: usize,
            config: SearchConfig,
            terms: &mut Vec<Match>,
        ) {
            let mut cursor = start_of(automaton, from);
            while advance(automaton, haystack, &mut cursor) {
                terms.extend(occurrences(automaton, haystack, cursor, config));
            }
        }
        let text = &haystack[range.clone()];
        let found = match (&self.terms[..], &self.literal_engine) {
            ([_], _) => Some(self.checker(0).search(text, config, usize::MAX)),
            (_, Some(engine)) => Some(engine.search(text, config, usize::MAX)),
            (_, None) => None,
        };
        if let Some(found) = found {
            *terms = found;
            for found in terms {
                found.start += range.start;
                found.end += range.start;
            }
            return;
        }
        terms.clear();
        let haystack = &haystack[..range.end];
        match self.automaton() {
            TermAutomaton::Dfa(dfa) => collect(dfa, haystack, range.start, config, terms),
            TermAutomaton::Nfa(nfa) => collect(nfa, haystack, range.start, config, terms),
        }
        terms.sort_unstable_by_key(|found| found.start);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terms_too_many_for_a_dfa_are_found_by_an_nfa() {
        let config = SearchConfig::builder().boolean_queries(true).build();
        // Queries limit their operators, so it takes several to have this many terms.
        let queries = (0..8)
            .map(|query| {
                let terms = (0..1_000).map(|term| format!("term-{query}-{term:03}"));
                terms.collect::<Vec<_>>().join(" OR ").into_bytes()
            })
            .collect::<Vec<_>>();
        let engine = BooleanQueryEngine::new(&queries, config).expect("the queries are valid");
        let haystack = b"none\nsome term-7-999 text\nterm-8-000\nterm-0-000";

        assert!(matches!(engine.automaton(), TermAutomaton::Nfa(_)));
        let found = engine.search(haystack, config, usize::MAX);
        let spans = found
            .iter()
            .map(|found| (found.start, found.end, found.pattern_index));
        assert_eq!(spans.collect::<Vec<_>>(), [(10, 20, 7), (37, 47, 0)]);
        assert_eq!(engine.count_matching_lines(haystack, config), 2);
        assert!(engine.contains(haystack, config));
    }

    #[test]
    fn plans_find_the_same_lines() {
        let config = SearchConfig::builder().boolean_queries(true).build();
        let query = b"error AND (disk OR net) AND NOT debug".to_vec();
        let engine = BooleanQueryEngine::new(&[query], config).expect("the query is valid");
        let haystack = "error disk\nerror\n\ndisk net\ndebug error net\nnet error error\nerror"
            .repeat(2_000)
            .into_bytes();
        let ends = |plan| {
            let mut lines = ChangedLines::new(&engine, config, plan, false);
            let mut from = 0;
            std::iter::from_fn(|| {
                let line = lines.next(&haystack, from)?;
                from = line.end + 1;
                Some(line.end)
            })
            .collect::<Vec<_>>()
        };
        let expected = haystack
            .split(|&byte| byte == b'\n')
            .scan(0, |start, line| {
                let end = *start + line.len();
                *start = end + 1;
                Some((end, line))
            })
            .filter(|(_, line)| {
                let has = |term: &str| memchr::memmem::find(line, term.as_bytes()).is_some();
                has("error") && (has("disk") || has("net")) && !has("debug")
            })
            .map(|(end, _)| end)
            .collect::<Vec<_>>();

        // The first anchor is `error`, and the other either of the two terms.
        for plan in [
            BooleanLinePlan::Anchor(0),
            BooleanLinePlan::Anchor(1),
            BooleanLinePlan::AnchorWindows(0),
            BooleanLinePlan::AnchorWindows(1),
            BooleanLinePlan::Windows,
            BooleanLinePlan::Scan,
        ] {
            assert_eq!(ends(plan), expected, "{plan:?}");
        }
    }
}
