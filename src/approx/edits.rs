//! Finds text within some edits of patterns: where it ends, and where the best match with that
//! end starts.

use std::ops::Range;

use memchr::{memchr, memrchr};
use smallvec::SmallVec;

use super::automaton::{EditAutomaton, MAX_PATTERN_LEN};
use super::candidates::sort_nearly_sorted;
use super::grams::{MIN_PIECE_LEN, PieceGrams, piece_bounds};
use super::rows::{Bits, EditRows, EndVisitor, MAX_LANES, next_position};
use super::{ApproximateCandidate, ApproximatePattern, MIN_COUNTED_PATTERNS};
use crate::candidate_lines::{CandidateLines, line_around};
use crate::exact::PairSample;
use crate::line_end_from;

/// Fewest patterns whose pieces are found by their grams faster than each pattern is alone.
const MIN_GRAM_PATTERNS: usize = 8;
/// Most pieces that literals ever find faster than grams, as only so many are searched for at once.
const MAX_LITERAL_PIECES: usize = 64;
/// Bytes for each start of a piece above which literals are found faster than by their grams.
const MIN_PIECE_SPACING: usize = 64;
/// Shortest text that repays a sample of how often pieces start in it.
const MIN_SAMPLED_LEN: usize = 1024;
/// Longest first line of a text whose other lines are likely short enough to search one by one.
const MAX_FIRST_LINE_LEN: usize = 64 * 1024;
/// Most edits of a part of a pattern searched for in its place.
const MAX_PART_EDITS: usize = 3;
/// Shortest part of a pattern that text seldom has within so many edits.
const MIN_PART_LEN: usize = 12;

/// Whether the content of a line of `text` holds the byte at `at`, which a line ending does not.
fn is_content(text: &[u8], at: usize) -> bool {
    match text[at] {
        b'\n' => false,
        b'\r' => text.get(at + 1) != Some(&b'\n'),
        _ => true,
    }
}

/// Stops at a match of any pattern that ends with a byte in `ends`.
struct FirstEnd {
    ends: Range<usize>,
}

impl EndVisitor for FirstEnd {
    #[inline(always)]
    fn visit_pattern<const LANES: usize>(
        &mut self,
        start: usize,
        _pattern: usize,
        ends: &[Bits<LANES>],
    ) -> bool {
        let first = (ends.last())
            .and_then(|ends| next_position(ends, self.ends.start.saturating_sub(start)));
        first.is_none_or(|first| start + first >= self.ends.end)
    }

    #[inline(always)]
    fn visit_block(&mut self, _start: usize) -> bool {
        true
    }
}

/// Visits, by the last byte, ends of matches of any pattern in order.
struct AnyEnds<F> {
    /// The first position of interest, which `visit` moves on, or `None` to end the scan.
    from: usize,
    block: Bits<MAX_LANES>,
    visit: F,
}

impl<F: FnMut(usize) -> Option<usize>> EndVisitor for AnyEnds<F> {
    #[inline(always)]
    fn visit_pattern<const LANES: usize>(
        &mut self,
        _start: usize,
        _pattern: usize,
        ends: &[Bits<LANES>],
    ) -> bool {
        for (any, ends) in self.block.iter_mut().zip(ends.last().into_iter().flatten()) {
            *any |= ends;
        }
        true
    }

    #[inline(always)]
    fn visit_block(&mut self, start: usize) -> bool {
        if self.block == [0; MAX_LANES] {
            return true;
        }
        let ends = std::mem::take(&mut self.block);
        while let Some(at) = next_position(&ends, self.from.saturating_sub(start)) {
            let Some(from) = (self.visit)(start + at) else {
                return false;
            };
            self.from = from;
        }
        true
    }
}

/// Visits, by the last byte, the ends of matches of each pattern with their fewest edits.
struct EachEnd<F> {
    from: usize,
    visit: F,
}

impl<F: FnMut(usize, usize, usize)> EndVisitor for EachEnd<F> {
    #[inline(always)]
    fn visit_pattern<const LANES: usize>(
        &mut self,
        start: usize,
        pattern: usize,
        ends: &[Bits<LANES>],
    ) -> bool {
        let Some(within) = ends.last() else {
            return true;
        };
        let mut from = self.from.saturating_sub(start);
        while let Some(at) = next_position(within, from) {
            let lacks = |ends: &&Bits<LANES>| ends[at / 64] >> (at % 64) & 1 == 0;
            let edits = ends.iter().take_while(lacks).count();
            (self.visit)(pattern, start + at, edits);
            from = at + 1;
        }
        true
    }

    #[inline(always)]
    fn visit_block(&mut self, _start: usize) -> bool {
        true
    }
}

/// Finds where the best match with a given end starts, by the edits that text read backwards
/// from there takes to become a pattern read backwards.
///
/// After Myers and Hyyrö: a bit per pattern byte tells whether one byte more of the pattern
/// takes an edit more, and another whether it takes one less.
#[derive(Debug, Default)]
struct StartFinder {
    /// The pattern of `rows` that `masks` are of.
    row: Option<usize>,
    /// By byte and word, the bits of the bytes from the end of the pattern that it matches.
    masks: Vec<u64>,
    more: SmallVec<[u64; 1]>,
    less: SmallVec<[u64; 1]>,
}

impl StartFinder {
    /// Makes this find matches of `bytes`, the pattern of `rows` at `row`. With `folds`,
    /// lowercase letters also match uppercase ones.
    fn set_pattern(&mut self, row: usize, bytes: &[u8], folds: bool) {
        if self.row.replace(row) == Some(row) {
            return;
        }
        let words = bytes.len().div_ceil(64);
        self.masks.clear();
        self.masks.resize(256 * words, 0);
        for (bit, &byte) in bytes.iter().rev().enumerate() {
            let mut set = |byte: u8| {
                self.masks[usize::from(byte) * words + bit / 64] |= 1 << (bit % 64);
            };
            set(byte);
            if folds {
                set(byte.to_ascii_uppercase());
            }
        }
        self.more.resize(words, 0);
        self.less.resize(words, 0);
    }

    /// The length of the best match that ends `text`, given that `edits` are the fewest that
    /// one of the pattern, of `len` bytes, takes there: the longest one, or the shortest.
    fn match_len(&mut self, len: usize, text: &[u8], edits: usize, shortest: bool) -> usize {
        self.more.fill(u64::MAX);
        self.less.fill(0);
        let words = self.more.len();
        let last_bit = (len - 1) % 64;
        let mut distance = len;
        let mut best = 0;
        for (read, &byte) in (1..).zip(text.iter().rev()) {
            let masks = &self.masks[usize::from(byte) * words..][..words];
            // None of the pattern takes an edit for each byte of the text.
            let (mut more_in, mut less_in) = (1, 0);
            let mut change = (0, 0);
            for ((mask, more), less) in masks.iter().zip(&mut self.more).zip(&mut self.less) {
                let same = mask | less_in;
                let kept = mask | *less;
                let carried = ((same & *more).wrapping_add(*more) ^ *more) | same;
                let more_text = *less | !(carried | *more);
                let less_text = *more & carried;
                change = (more_text >> last_bit & 1, less_text >> last_bit & 1);
                let more_moved = more_text << 1 | more_in;
                let less_moved = less_text << 1 | less_in;
                (more_in, less_in) = (more_text >> 63, less_text >> 63);
                *more = less_moved | !(kept | more_moved);
                *less = more_moved & kept;
            }
            distance = distance + change.0 as usize - change.1 as usize;
            if distance == edits {
                best = read;
                if shortest {
                    break;
                }
            }
        }
        best
    }
}

/// Parts of patterns, of which every match has one within fewer edits than the whole.
#[derive(Debug)]
struct Parts {
    rows: EditRows,
    /// For each part, the index of its pattern and how many bytes that has after it.
    places: Vec<(usize, usize)>,
}

impl Parts {
    /// Compiles a search for the parts of `patterns`, or `None` if that doesn't pay off.
    fn new<'p>(
        patterns: impl Iterator<Item = &'p [u8]> + Clone,
        edits: usize,
        folds: bool,
    ) -> Option<Self> {
        let count = edits / (MAX_PART_EDITS + 1) + 1;
        let are_long = |pattern: &[u8]| pattern.len() / count >= MIN_PART_LEN;
        if count == 1 || !patterns.clone().all(are_long) {
            return None;
        }
        let parts = patterns.enumerate().flat_map(|(index, pattern)| {
            piece_bounds(pattern.len(), count)
                .map(move |(start, end)| (&pattern[start..end], (index, pattern.len() - end)))
        });
        let (parts, places): (Vec<&[u8]>, _) = parts.unzip();
        Some(Self {
            rows: EditRows::new(parts.into_iter(), edits / count, folds),
            places,
        })
    }
}

/// The distinct pieces of `patterns`, `pieces_each` of each, or `None` if some are too short to
/// find lines by. They are cut between characters, as literals are searched for as UTF-8.
fn literal_pieces(patterns: &[ApproximatePattern], pieces_each: usize) -> Option<Vec<Vec<u8>>> {
    let mut pieces = Vec::with_capacity(patterns.len() * pieces_each);
    for pattern in patterns {
        let text = std::str::from_utf8(&pattern.bytes).ok()?;
        for (start, end) in piece_bounds(text.len(), pieces_each) {
            let piece = &text[text.floor_char_boundary(start)..text.floor_char_boundary(end)];
            if piece.len() < MIN_PIECE_LEN {
                return None;
            }
            pieces.push(piece.as_bytes().to_vec());
        }
    }
    pieces.sort_unstable();
    pieces.dedup();
    Some(pieces)
}

/// Most bytes of a text that automata step through.
const MAX_STEPPED_LEN: usize = 4096;
/// How many times as long a search by halves takes as trying whether its text soon has a match.
const MIN_SEARCHES_PER_TRY: usize = 24;
/// Fewest patterns that an automaton steps over text for faster than blocks are searched for each.
const MIN_STEPPED_EACH: usize = 5;
/// How many patterns to one searched for everywhere make a search by pieces pay off.
const MIN_PIECED_EACH: usize = 4;
/// Lines without a match that are searched one by one before blocks of text are instead.
const MIN_MISSED_LINES: usize = 16;
/// How many more of them for each line with a match.
const MAX_MISSES_EACH: usize = 4;

/// Matches kept before all but the best for each start are dropped.
const MAX_LOOSE_CANDIDATES: usize = 8 * 1024;

/// Sorts `candidates` and drops all but the best for each start.
fn settle(candidates: &mut Vec<ApproximateCandidate>) {
    sort_nearly_sorted(candidates);
    candidates.dedup_by_key(|candidate| candidate.matched.start);
}

/// About how many letters are as likely as those of text are.
const LETTERS: f64 = 8.0;

/// About how many matches of a pattern of `len` bytes a byte of text ends: the ways to have
/// `edits` there, by the chance of the other bytes.
fn match_rate(len: usize, edits: usize) -> f64 {
    let edits = edits.min(len);
    let ways = (0..edits).map(|edit| ((len - edit) as f64 / (edit + 1) as f64).ln());
    (ways.sum::<f64>() - (len - edits) as f64 * LETTERS.ln()).exp()
}

/// About how long ways to search a text take, in picoseconds, as measured on short texts
/// without a match.
#[derive(Debug)]
struct Costs {
    /// A step of an automaton.
    step: usize,
    /// A search of text of at most [`SHORT_BLOCK_LEN`] bytes, or of any without blocks.
    fixed: usize,
    /// Each byte that is not in a block.
    byte: usize,
    /// Each [`LONG_BLOCK_LEN`] bytes of longer text, or none if there are no blocks.
    block: usize,
}

const SHORT_BLOCK_LEN: usize = 64;
const LONG_BLOCK_LEN: usize = 256;

impl Costs {
    /// The costs of searching for `patterns`, `scanned` of them everywhere, within `edits`.
    fn new(patterns: &[ApproximatePattern], scanned: usize, edits: usize) -> Self {
        let step = 670 + 170 * edits;
        let count = patterns.len();
        if count < MIN_COUNTED_PATTERNS && patterns.iter().all(|pattern| pattern.halves.is_some()) {
            return Self {
                step,
                fixed: 35_000 + 17_000 * count,
                byte: 16 * count,
                block: 0,
            };
        }
        // Of many patterns, few have pieces in the text.
        let pieced = count - scanned;
        let searched = scanned + pieced.min(8 + pieced / 4);
        Self {
            step,
            fixed: 30_000 + 9_000 * edits * searched,
            byte: 0,
            block: (35 * edits).saturating_sub(25) * 1_000 * searched,
        }
    }

    fn of_search(&self, len: usize) -> usize {
        if len <= SHORT_BLOCK_LEN || self.block == 0 {
            return self.fixed + self.byte * len;
        }
        45_000 + self.block * len.div_ceil(LONG_BLOCK_LEN)
    }
}

/// Indexes of patterns, and the last bytes that their matches are searched for with.
type Scan = (Range<usize>, Range<usize>);

/// A search for text within some edits of patterns, whatever their lengths.
#[derive(Debug)]
pub(super) struct EditSearch {
    rows: EditRows,
    /// The index among all patterns of each pattern of `rows`.
    order: Vec<usize>,
    /// Finds lines by pieces of the patterns, of which every match has one unedited, unless
    /// there are many or short ones.
    pieces: Option<CandidateLines>,
    /// The first two bytes of each of those pieces.
    piece_starts: Vec<[u8; 2]>,
    /// Finds such pieces of the last patterns of `rows` if there are many patterns.
    grams: Option<PieceGrams>,
    /// How many patterns of `rows` are searched for everywhere, those before the ones of
    /// `grams`.
    scanned: usize,
    /// Finds parts of those patterns if they take many edits.
    parts: Option<Parts>,
    /// Finds whether short text has a match of any pattern but long ones.
    automata: Vec<EditAutomaton>,
    /// Length of the shortest text that has a match of a pattern without an automaton.
    unstepped_len: usize,
    /// Length of the shortest pattern.
    shortest: usize,
    /// About how much text has a match, by the lengths of the patterns.
    likely_len: usize,
    /// Whether each byte is in a pattern.
    letters: [bool; 256],
    costs: Costs,
    /// Most bytes that text within the edits of a pattern has.
    reach: usize,
    edits: usize,
    folds: bool,
}

impl EditSearch {
    /// Compiles a search for text within `edits` of `patterns`. With `folds`, their lowercase
    /// letters also match uppercase ones.
    pub(super) fn new(patterns: &[ApproximatePattern], edits: usize, folds: bool) -> Self {
        // Edits are in at most as many pieces as there are edits.
        let pieces_each = edits.saturating_add(1);
        let has_pieces =
            |index: &usize| patterns[*index].bytes.len() / pieces_each >= MIN_PIECE_LEN;
        let mut order: Vec<usize> = (0..patterns.len()).collect();
        // Of those searched for everywhere, the shortest are the likeliest to match first.
        order.sort_by_key(|index| (has_pieces(index), patterns[*index].bytes.len()));
        let mut scanned = order.partition_point(|index| !has_pieces(index));
        let has_grams = patterns.len() - scanned >= MIN_GRAM_PATTERNS;
        let grams = has_grams.then(|| {
            let searched = (scanned..).zip(&order[scanned..]);
            let searched = searched.map(|(row, &index)| (row, patterns[index].bytes.as_slice()));
            PieceGrams::new(searched, pieces_each, folds)
        });
        let are_few = patterns.len().saturating_mul(pieces_each) <= MAX_LITERAL_PIECES;
        let pieces = (scanned == 0 && (are_few || !has_grams))
            .then(|| literal_pieces(patterns, pieces_each))
            .flatten()
            .unwrap_or_default();
        let piece_starts = pieces.iter().map(|piece| [piece[0], piece[1]]).collect();
        let pieces = (!pieces.is_empty())
            .then(|| CandidateLines::with_literals(pieces, folds))
            .flatten();
        if !has_grams {
            scanned = patterns.len();
        }
        let ordered = order.iter().map(|&index| patterns[index].bytes.as_slice());
        let rows = EditRows::new(ordered.clone(), edits, folds);
        let parts = (scanned > 0)
            .then(|| Parts::new(ordered.clone().take(scanned), edits, folds))
            .flatten();
        let is_short = |bytes: &&[u8]| bytes.len() <= MAX_PATTERN_LEN;
        let automata = EditAutomaton::cover(ordered.clone().filter(is_short), edits, folds);
        let lens = ordered.map(<[u8]>::len);
        let unstepped = lens.clone().filter(|&len| len > MAX_PATTERN_LEN).min();
        let likely_len = lens.clone().map(|len| match_rate(len, edits)).sum::<f64>();
        let likely_len = likely_len.recip() as usize;
        let shortest = lens.min().unwrap_or(0);
        let mut letters = [false; 256];
        for &byte in patterns.iter().flat_map(|pattern| &pattern.bytes) {
            letters[usize::from(byte)] = true;
            letters[usize::from(byte.to_ascii_uppercase())] |= folds;
        }
        Self {
            reach: (0..patterns.len())
                .map(|index| rows.reach(index))
                .max()
                .unwrap_or(0),
            rows,
            order,
            pieces,
            piece_starts,
            grams,
            parts,
            automata,
            unstepped_len: unstepped.map_or(usize::MAX, |len| len.saturating_sub(edits)),
            shortest,
            likely_len,
            letters,
            costs: Costs::new(patterns, scanned, edits),
            scanned,
            edits,
            folds,
        }
    }

    /// What to scan for the matches that end with a byte in `owned`: some patterns of `rows`,
    /// each with the last bytes that their matches may have. Those found by pieces or parts are
    /// only looked for after the others.
    fn scans(
        &self,
        patterns: &[ApproximatePattern],
        text: &[u8],
        owned: Range<usize>,
    ) -> impl Iterator<Item = Scan> {
        let everywhere =
            (self.scanned > 0 && self.parts.is_none()).then(|| (0..self.scanned, owned.clone()));
        let is_found = self.grams.is_some() || self.parts.is_some();
        let found = move || {
            is_found
                .then(|| self.found_scans(patterns, text, owned))
                .into_iter()
                .flatten()
        };
        (everywhere.into_iter()).chain(std::iter::once_with(found).flatten())
    }

    /// The scans around the pieces and parts of patterns in `text`.
    fn found_scans(
        &self,
        patterns: &[ApproximatePattern],
        text: &[u8],
        owned: Range<usize>,
    ) -> Vec<Scan> {
        let mut scans: Vec<Scan> = Vec::new();
        let from = owned.start.saturating_sub(self.reach);
        // By pattern, the first last byte that a match around a piece or part may have.
        let mut lasts = Vec::new();
        if let Some(parts) = &self.parts {
            let mut visitor = EachEnd {
                from: 0,
                visit: |part: usize, at: usize, _edits| {
                    let (row, after) = parts.places[part];
                    lasts.push((row, (from + at + after).saturating_sub(self.edits)));
                },
            };
            let searched = &text[from..owned.end];
            (parts.rows).scan(0..parts.places.len(), searched, false, &mut visitor);
        }
        if let Some(grams) = &self.grams {
            let pattern_at = |row: usize| patterns[self.order[row]].bytes.as_slice();
            grams.scan(&text[from..owned.end], pattern_at, |at, row, offset| {
                let last = from + at + pattern_at(row).len();
                lasts.push((row, last.saturating_sub(offset + self.edits + 1)));
            });
        }
        lasts.sort_unstable();
        for (row, first) in lasts {
            let ends = first.max(owned.start)..owned.end.min(first + 2 * self.edits + 1);
            match scans.last_mut() {
                Some((rows, before)) if rows.start == row && ends.start <= before.end => {
                    before.end = before.end.max(ends.end);
                }
                _ if ends.is_empty() => {}
                _ => scans.push((row..row + 1, ends)),
            }
        }
        scans
    }

    /// The part of the text to scan for matches of patterns of `rows` that end in `ends`.
    fn scanned_for(&self, rows: &Range<usize>, ends: &Range<usize>) -> Range<usize> {
        let reach = if rows.len() == 1 {
            self.rows.reach(rows.start)
        } else {
            self.reach
        };
        ends.start.saturating_sub(reach)..ends.end
    }

    /// Whether `text` has a match that ends with a byte in `owned`.
    pub(super) fn match_ends_in(
        &self,
        patterns: &[ApproximatePattern],
        text: &[u8],
        owned: Range<usize>,
    ) -> bool {
        self.scans(patterns, text, owned).any(|(rows, ends)| {
            let scanned = self.scanned_for(&rows, &ends);
            let mut visitor = FirstEnd {
                ends: ends.start - scanned.start..scanned.len(),
            };
            !self
                .rows
                .scan(rows, &text[scanned.clone()], false, &mut visitor)
        })
    }

    /// What finds the lines of `text` with a match by pieces of the patterns, if that pays off.
    pub(super) fn pieces_for(&self, text: &[u8]) -> Option<&CandidateLines> {
        let are_rare = || {
            let sample = (text.len() >= MIN_SAMPLED_LEN)
                .then(|| PairSample::new(text, self.folds))
                .flatten();
            sample.is_some_and(|sample| {
                let starts = self.piece_starts.iter();
                let count: usize = starts.map(|&start| sample.occurrences(start)).sum();
                count * MIN_PIECE_SPACING <= sample.counted_positions()
            })
        };
        // One long line is searched by blocks on several threads, but as a line on one.
        let start = &text[..text.len().min(MAX_FIRST_LINE_LEN)];
        let has_lines = start.len() == text.len() || memchr(b'\n', start).is_some();
        (self.pieces.as_ref()).filter(|_| has_lines && (self.grams.is_none() || are_rare()))
    }

    /// Whether few patterns are searched for everywhere, and the others by their pieces.
    pub(super) fn has_mostly_pieces(&self) -> bool {
        self.order.len() >= self.scanned * MIN_PIECED_EACH
    }

    /// Whether `text` has a match, if its length tells.
    fn told_by_len(&self, text: &[u8]) -> Option<bool> {
        if self.shortest <= self.edits {
            return Some(!text.is_empty());
        }
        (text.len() < self.shortest - self.edits).then_some(false)
    }

    /// Whether automata step through all of `text` in less time than it takes to search it in
    /// blocks, even if it has no match.
    fn steps_through(&self, text: &[u8]) -> bool {
        !self.automata.is_empty()
            && text.len() <= MAX_STEPPED_LEN
            && self.costs.step * self.automata.len() * text.len()
                <= self.costs.of_search(text.len())
    }

    /// Whether `text` has a match, by automata alone. Long patterns have none, so without a
    /// match this is `None` if the text is long enough for theirs.
    fn stepped_match(&self, text: &[u8]) -> Option<bool> {
        let is_match = (self.automata.iter()).any(|automaton| automaton.matches(text));
        (is_match || text.len() < self.unstepped_len).then_some(is_match)
    }

    /// Whether `text` has a match, if its length or automata tell that in less time than it takes
    /// to search for one in blocks.
    ///
    /// # Errors
    ///
    /// If they don't tell, returns the first byte that a match may end with.
    pub(super) fn quickly_matches(&self, text: &[u8]) -> Result<bool, usize> {
        if let Some(is_match) = self.told_by_len(text) {
            return Ok(is_match);
        }
        if self.steps_through(text) {
            return self.stepped_match(text).ok_or(0);
        }
        // Halves are searched for in all of the text, even in what automata stepped through.
        let (tries, most) = if self.edits == 1 {
            (MIN_SEARCHES_PER_TRY, self.likely_len.saturating_mul(4))
        } else {
            (1, MAX_STEPPED_LEN)
        };
        let steps = self.costs.step * self.automata.len().max(1);
        let affordable = self.costs.of_search(text.len()) / (tries * steps);
        let tried = affordable.min(most).min(MAX_STEPPED_LEN).min(text.len());
        if self.automata.is_empty() || tried < self.likely_len {
            return Err(0);
        }
        match self.stepped_match(&text[..tried]) {
            Some(false) => Err(tried),
            is_match => is_match.ok_or(0),
        }
    }

    /// Whether it is quickly told that `text` has no match.
    pub(super) fn lacks_match(&self, text: &[u8]) -> bool {
        let is_match = (self.told_by_len(text))
            .or_else(|| self.steps_through(text).then(|| self.stepped_match(text))?);
        is_match == Some(false)
    }

    /// Whether `text` is mostly of bytes in patterns, unlike text in another script.
    pub(super) fn has_letters_of(&self, text: &[u8]) -> bool {
        /// Few enough to cost nothing next to a search of a short text.
        const PROBED_LEN: usize = 32;

        let probed = &text[text.len().saturating_sub(PROBED_LEN) / 2..];
        let probed = &probed[..probed.len().min(PROBED_LEN)];
        let known = probed
            .iter()
            .filter(|&&byte| self.letters[usize::from(byte)]);
        known.count() * 2 >= probed.len()
    }

    /// The part of `text` to search first for a match that text like the patterns likely has.
    pub(super) fn likely_part(&self, text: &[u8]) -> Option<usize> {
        /// Lengths of text with a match on average that are searched.
        const TRIED_LENS: usize = 16;

        (self.likely_len < MIN_PIECE_SPACING && self.has_letters_of(text))
            .then(|| (self.likely_len * TRIED_LENS).min(text.len()))
    }

    /// Whether text likely has a match every few bytes.
    pub(super) fn is_likely(&self) -> bool {
        self.likely_len < MIN_PIECE_SPACING
    }

    /// Whether [`Self::count_lines`] counts faster than [`Self::matched_lines`] finds lines, even
    /// without pieces.
    pub(super) fn counts_by_steps(&self) -> bool {
        !self.automata.is_empty() && self.automata.len() * MIN_STEPPED_EACH <= self.order.len()
    }

    /// Counts the lines of `text`, which is whole lines, with a match, given what
    /// [`Self::pieces_for`] it returns.
    pub(super) fn count_lines(
        &self,
        patterns: &[ApproximatePattern],
        pieces: Option<&CandidateLines>,
        text: &[u8],
    ) -> usize {
        let mut count = 0;
        let matches = |line: Range<usize>| {
            let line = &text[line];
            (self.quickly_matches(line))
                .unwrap_or_else(|from| self.match_ends_in(patterns, line, from..line.len()))
        };
        let from = match pieces {
            Some(pieces) => pieces.visit(text, matches, |_| {
                count += 1;
                true
            }),
            None => {
                // Whole blocks take less time than lines without matches.
                let (mut from, mut misses) = (0, 0);
                while from < text.len() && misses <= MIN_MISSED_LINES + MAX_MISSES_EACH * count {
                    let line = line_around(text, from, from);
                    from = line_end_from(text, line.end) + 1;
                    if matches(line) {
                        count += 1;
                    } else {
                        misses += 1;
                    }
                }
                (from < text.len()).then_some(from)
            }
        };
        let from = from.unwrap_or(text.len());
        count + self.matched_lines(patterns, text, from..text.len()).len()
    }

    /// The last byte of a match in `owned` for each line of `text` with one there, in order.
    pub(super) fn matched_lines(
        &self,
        patterns: &[ApproximatePattern],
        text: &[u8],
        owned: Range<usize>,
    ) -> Vec<usize> {
        let mut lasts = Vec::new();
        for (rows, ends) in self.scans(patterns, text, owned) {
            let scanned = self.scanned_for(&rows, &ends);
            let mut visitor = AnyEnds {
                from: ends.start - scanned.start,
                block: [0; MAX_LANES],
                visit: |at| {
                    let at = scanned.start + at;
                    if at >= ends.end {
                        return None;
                    }
                    let mut next = at + 1;
                    if is_content(text, at) {
                        lasts.push(at);
                        next = line_end_from(text, at) + 1;
                    }
                    (next < ends.end).then(|| next - scanned.start)
                },
            };
            self.rows
                .scan(rows, &text[scanned.clone()], true, &mut visitor);
        }
        if self.grams.is_some() || self.parts.is_some() {
            lasts.sort_unstable();
            lasts.dedup_by(|next, last| memchr(b'\n', &text[*last..*next]).is_none());
        }
        lasts
    }

    /// How far back from its end text within the edits of a pattern may start.
    pub(super) fn reach(&self) -> usize {
        self.reach
    }

    /// The best for each start of the matches that `is_match` admits, in order, among the best
    /// match for each last byte in `owned` and each pattern. With `in_lines`, matches are
    /// within one line's content.
    pub(super) fn candidates(
        &self,
        patterns: &[ApproximatePattern],
        text: &[u8],
        owned: Range<usize>,
        in_lines: bool,
        is_match: impl Fn(&ApproximateCandidate) -> bool,
    ) -> Vec<ApproximateCandidate> {
        let mut candidates = Vec::new();
        // Dense matches have many ends for each start, too many to keep.
        let mut most = MAX_LOOSE_CANDIDATES;
        let mut starts = StartFinder::default();
        for (rows, ends) in self.scans(patterns, text, owned) {
            let scanned = self.scanned_for(&rows, &ends);
            let mut visitor = EachEnd {
                from: ends.start - scanned.start,
                visit: |row: usize, at: usize, edits: usize| {
                    let end = scanned.start + at + 1;
                    if end > ends.end || in_lines && !is_content(text, end - 1) {
                        return;
                    }
                    let index = self.order[row];
                    let ApproximatePattern { bytes, halves, .. } = &patterns[index];
                    let mut first = end.saturating_sub(bytes.len() + edits);
                    if in_lines && let Some(feed) = memrchr(b'\n', &text[first..end]) {
                        first += feed + 1;
                    }
                    starts.set_pattern(row, bytes, self.folds);
                    let text = &text[first..end];
                    let len = starts.match_len(bytes.len(), text, edits, halves.is_some());
                    let candidate = ApproximateCandidate::new(end - len, end, index, edits as u32);
                    if is_match(&candidate) {
                        candidates.push(candidate);
                    }
                    if candidates.len() == most {
                        settle(&mut candidates);
                        most = MAX_LOOSE_CANDIDATES.max(2 * candidates.len());
                    }
                },
            };
            self.rows
                .scan(rows, &text[scanned.clone()], in_lines, &mut visitor);
        }
        settle(&mut candidates);
        candidates
    }

    /// Visits the candidate lines of `text` as [`Self::candidates`] does its owned bytes.
    pub(super) fn line_candidates(
        &self,
        patterns: &[ApproximatePattern],
        pieces: &CandidateLines,
        text: &[u8],
        is_match: impl Fn(&ApproximateCandidate) -> bool,
    ) -> Vec<ApproximateCandidate> {
        let mut candidates = Vec::new();
        let matches = |line: Range<usize>| {
            let found = self.candidates(patterns, &text[..line.end], line, true, &is_match);
            let is_match = !found.is_empty();
            candidates.extend(found);
            is_match
        };
        let from = pieces.visit(text, matches, |_| true);
        let rest = from.unwrap_or(text.len())..text.len();
        candidates.extend(self.candidates(patterns, text, rest, true, &is_match));
        candidates
    }
}
