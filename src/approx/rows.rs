//! Bit-sliced search for where text within some edits of patterns ends.
//!
//! The recurrence is that of Wu and Manber, turned on its side: rather than a bit per pattern
//! byte for one position of the text, a row has a bit per position of a block of text for one
//! pattern byte. No position waits for the one before it, and a block is done with a pattern
//! at the first row that no position reaches, which takes a few rows however long the pattern.

use std::ops::Range;

use smallvec::{SmallVec, smallvec};

/// Positions that a word has bits of.
const WORD_LEN: usize = 64;
/// Most words of positions in a block, which compilers turn into vectors.
pub(super) const MAX_LANES: usize = 4;
/// Longest text that blocks of one word are faster for, which leave less of the last one unused.
const MAX_ONE_LANE_LEN: usize = 2 * WORD_LEN;

/// A bit per position of a block.
pub(super) type Bits<const LANES: usize> = [u64; LANES];

/// Which positions of a block hold which bits, by two adjacent bits of their bytes at a time,
/// and by bit 4 alone, for letters in either case.
struct ByteSets<const LANES: usize>([Bits<LANES>; 18]);

/// The four of [`ByteSets`] that together hold the positions of a byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BytePicks([u8; 4]);

impl BytePicks {
    /// Picks the positions of `byte`, or with `either_case` of the letter in both cases.
    fn new(byte: u8, either_case: bool) -> Self {
        let case_free = if either_case {
            16 + (byte >> 4 & 1)
        } else {
            8 + (byte >> 4 & 3)
        };
        Self([byte & 3, 4 + (byte >> 2 & 3), case_free, 12 + (byte >> 6)])
    }
}

/// Moves the bytes at even places of `from` to the front of `to` and the others behind them.
#[inline(always)]
fn unzip<const LANES: usize>(from: &[[u8; WORD_LEN]; LANES], to: &mut [[u8; WORD_LEN]; LANES]) {
    let (even, odd) = to.as_flattened_mut().split_at_mut(LANES * WORD_LEN / 2);
    for ((pair, even), odd) in from
        .as_flattened()
        .as_chunks::<2>()
        .0
        .iter()
        .zip(even)
        .zip(odd)
    {
        [*even, *odd] = *pair;
    }
}

/// Swaps the bits of `planes[low]` and of the plane `gap` after it that a transposition of
/// eight by eight bits moves; `kept` are those that stay in the lower plane.
#[inline(always)]
fn swap_bits<const LANES: usize>(planes: &mut [Bits<LANES>; 8], low: usize, gap: usize, kept: u64) {
    let (lower, higher) = (planes[low], planes[low + gap]);
    for lane in 0..LANES {
        let moved = ((lower[lane] >> gap) ^ higher[lane]) & kept;
        planes[low + gap][lane] = higher[lane] ^ moved;
        planes[low][lane] = lower[lane] ^ (moved << gap);
    }
}

impl<const LANES: usize> ByteSets<LANES> {
    #[inline(always)]
    fn new(block: &[[u8; WORD_LEN]; LANES]) -> Self {
        // Three times over, this gathers every eighth byte.
        let mut gathered = [[[0; WORD_LEN]; LANES]; 2];
        let [once, twice] = &mut gathered;
        unzip(block, once);
        unzip(once, twice);
        unzip(twice, once);
        let words = once.as_flattened().as_chunks::<8>().0;
        let mut planes: [Bits<LANES>; 8] = std::array::from_fn(|plane| {
            std::array::from_fn(|lane| u64::from_le_bytes(words[plane * LANES + lane]))
        });
        for low in [0, 1, 2, 3] {
            swap_bits(&mut planes, low, 4, 0x0F0F_0F0F_0F0F_0F0F);
        }
        for low in [0, 1, 4, 5] {
            swap_bits(&mut planes, low, 2, 0x3333_3333_3333_3333);
        }
        for low in [0, 2, 4, 6] {
            swap_bits(&mut planes, low, 1, 0x5555_5555_5555_5555);
        }

        let mut sets = [[0; LANES]; 18];
        for pair in 0..4 {
            for lane in 0..LANES {
                let (low, high) = (planes[2 * pair][lane], planes[2 * pair + 1][lane]);
                sets[4 * pair][lane] = !(low | high);
                sets[4 * pair + 1][lane] = low & !high;
                sets[4 * pair + 2][lane] = high & !low;
                sets[4 * pair + 3][lane] = low & high;
            }
        }
        sets[16] = planes[4].map(|bits| !bits);
        sets[17] = planes[4];
        Self(sets)
    }

    #[inline(always)]
    fn positions(&self, picks: BytePicks) -> Bits<LANES> {
        // `min` elides the bounds check.
        let [first, second, third, fourth] = picks.0.map(|set| &self.0[usize::from(set).min(17)]);
        std::array::from_fn(|lane| first[lane] & second[lane] & third[lane] & fourth[lane])
    }
}

/// `bits` moved to the next position each, the first taking the top bit of `before`.
#[inline(always)]
fn moved_on<const LANES: usize>(bits: &Bits<LANES>, before: u64) -> Bits<LANES> {
    std::array::from_fn(|lane| {
        let carried = if lane == 0 { before } else { bits[lane - 1] };
        bits[lane] << 1 | carried >> 63
    })
}

/// The first position from `from` on that is set in `bits`.
#[inline(always)]
pub(super) fn next_position(bits: &[u64], from: usize) -> Option<usize> {
    let first = from / WORD_LEN;
    let mut set = bits.get(first)? & u64::MAX << (from % WORD_LEN);
    for (lane, next) in (first..).zip(bits.iter().skip(first + 1).chain([&0])) {
        if set != 0 {
            return Some(WORD_LEN * lane + set.trailing_zeros() as usize);
        }
        set = *next;
    }
    None
}

/// Learns where matches end, block by block.
pub(super) trait EndVisitor {
    /// Takes, by number of edits, the positions of the block of the text at `start` that text
    /// within that many edits of a pattern ends with, and returns whether to go on. More edits
    /// include fewer.
    fn visit_pattern<const LANES: usize>(
        &mut self,
        start: usize,
        pattern: usize,
        ends: &[Bits<LANES>],
    ) -> bool;

    /// Ends the block of the text at `start`, and returns whether to go on.
    fn visit_block(&mut self, start: usize) -> bool;
}

/// Patterns searched for within some edits.
#[derive(Debug)]
pub(super) struct EditRows {
    /// The bytes of all patterns.
    picks: Vec<BytePicks>,
    /// Where each pattern is in `picks`.
    patterns: Vec<Range<usize>>,
    /// Most edits counted. No pattern takes more than it has bytes.
    edits: usize,
}

impl EditRows {
    /// Compiles `patterns`, none of them empty. With `folds`, their lowercase letters also match
    /// uppercase ones.
    pub(super) fn new<'p>(
        patterns: impl Iterator<Item = &'p [u8]>,
        edits: usize,
        folds: bool,
    ) -> Self {
        let mut picks = Vec::new();
        let patterns: Vec<Range<usize>> = patterns
            .map(|pattern| {
                let start = picks.len();
                let either_case = |byte: u8| folds && byte.is_ascii_lowercase();
                picks.extend((pattern.iter()).map(|&byte| BytePicks::new(byte, either_case(byte))));
                start..picks.len()
            })
            .collect();
        let longest = patterns.iter().map(Range::len).max().unwrap_or(0);
        Self {
            picks,
            patterns,
            edits: edits.min(longest),
        }
    }

    /// Most bytes that text within the edits of the pattern at `pattern` has.
    pub(super) fn reach(&self, pattern: usize) -> usize {
        let len = self.patterns[pattern].len();
        len + self.edits.min(len)
    }

    /// Passes the ends of all text within the edits of `patterns` to `visitor`.
    ///
    /// # Arguments
    ///
    /// * `patterns` - Indexes of the patterns searched for
    /// * `text` - The text, read as if nothing came before it
    /// * `in_lines` - Whether matches must not hold line feeds, which no pattern may then have
    /// * `visitor` - Told of the ends in each block; those past the text are to be ignored
    ///
    /// # Returns
    ///
    /// Whether the visitor let the scan go on to the end.
    pub(super) fn scan(
        &self,
        patterns: Range<usize>,
        text: &[u8],
        in_lines: bool,
        visitor: &mut impl EndVisitor,
    ) -> bool {
        if text.len() <= MAX_ONE_LANE_LEN {
            self.scan_lanes::<1>(patterns, text, in_lines, visitor)
        } else {
            self.scan_lanes::<MAX_LANES>(patterns, text, in_lines, visitor)
        }
    }

    /// Does what [`Self::scan`] does in blocks of `LANES` words. The usual numbers of edits have
    /// code of their own.
    #[inline(always)]
    fn scan_lanes<const LANES: usize>(
        &self,
        patterns: Range<usize>,
        text: &[u8],
        in_lines: bool,
        visitor: &mut impl EndVisitor,
    ) -> bool {
        match self.edits {
            1 => self.scan_with(patterns, text, in_lines, [[[0; LANES]; 2]; 2], visitor),
            2 => self.scan_with(patterns, text, in_lines, [[[0; LANES]; 3]; 2], visitor),
            3 => self.scan_with(patterns, text, in_lines, [[[0; LANES]; 4]; 2], visitor),
            4 => self.scan_with(patterns, text, in_lines, [[[0; LANES]; 5]; 2], visitor),
            5 => self.scan_with(patterns, text, in_lines, [[[0; LANES]; 6]; 2], visitor),
            6 => self.scan_with(patterns, text, in_lines, [[[0; LANES]; 7]; 2], visitor),
            7 => self.scan_with(patterns, text, in_lines, [[[0; LANES]; 8]; 2], visitor),
            edits => {
                let row = || vec![[0; LANES]; edits + 1];
                self.scan_with(patterns, text, in_lines, [row(), row()], visitor)
            }
        }
    }

    /// Does what [`Self::scan`] does, with room for the bits of a row and for the same bits
    /// moved on, by number of edits.
    #[inline(never)]
    fn scan_with<const LANES: usize, R: AsMut<[Bits<LANES>]>>(
        &self,
        patterns: Range<usize>,
        text: &[u8],
        in_lines: bool,
        [mut row, mut row_moved]: [R; 2],
        visitor: &mut impl EndVisitor,
    ) -> bool {
        let (row, row_moved) = (row.as_mut(), row_moved.as_mut());
        let states = row.len();
        let first_pick = self.patterns[patterns.start].start;
        let picks = self.patterns[patterns.end - 1].end - first_pick;
        // Nothing is kept for a next block if there is none.
        let has_next = text.len() > LANES * WORD_LEN;
        let kept = |len: usize| if has_next { len } else { 0 };
        // By row and number of edits, the bits of the block before, for the top one.
        let mut carries: SmallVec<[u64; 64]> = smallvec![0; kept(picks * states)];
        // The last row of each pattern that the last position of the block before reached.
        let mut reached: SmallVec<[usize; 8]> = smallvec![0; kept(patterns.len())];

        let feeds = BytePicks::new(b'\n', false);
        let mut scan_block = |start: usize, block: &[[u8; WORD_LEN]; LANES]| {
            let sets = ByteSets::new(block);
            let unbroken = if in_lines {
                sets.positions(feeds).map(|feeds| !feeds)
            } else {
                [u64::MAX; LANES]
            };
            for index in patterns.clone() {
                let pattern = self.patterns[index].clone();
                let first_carry = (pattern.start - first_pick) * states;
                let carries = carries.get_mut(first_carry..).unwrap_or_default();
                if fill_rows(
                    (&sets, &unbroken),
                    &self.picks[pattern],
                    (carries, reached.get_mut(index - patterns.start)),
                    (&mut *row, &mut *row_moved),
                ) && !visitor.visit_pattern(start, index, row)
                {
                    return false;
                }
            }
            visitor.visit_block(start)
        };
        let block_len = LANES * WORD_LEN;
        let (blocks, _) = text.as_chunks::<WORD_LEN>().0.as_chunks::<LANES>();
        for (index, block) in blocks.iter().enumerate() {
            if !scan_block(index * block_len, block) {
                return false;
            }
        }
        let rest = &text[blocks.len() * block_len..];
        if rest.is_empty() {
            return true;
        }
        let mut last = [[0; WORD_LEN]; LANES];
        last.as_flattened_mut()[..rest.len()].copy_from_slice(rest);
        scan_block(blocks.len() * block_len, &last)
    }
}

/// Goes through the rows of a pattern in one block until no position reaches one.
///
/// # Arguments
///
/// * `sets`, `unbroken` - The block's bytes, and the positions that a match may hold
/// * `picks` - The pattern's bytes
/// * `carries`, `reached` - What the pattern keeps between blocks, if there are several
/// * `row`, `moved` - Room for the bits of a row, and for the same bits moved on
///
/// # Returns
///
/// Whether some position reaches the last row, which is then in `row`.
#[inline(always)]
fn fill_rows<const LANES: usize>(
    (sets, unbroken): (&ByteSets<LANES>, &Bits<LANES>),
    picks: &[BytePicks],
    (carries, reached): (&mut [u64], Option<&mut usize>),
    (row, moved): (&mut [Bits<LANES>], &mut [Bits<LANES>]),
) -> bool {
    let states = row.len();
    // Nothing of the pattern matches everywhere.
    row.fill([u64::MAX; LANES]);
    moved.fill([u64::MAX; LANES]);
    let carried_to = reached.as_deref().copied().unwrap_or(0);
    let mut last_reached = 0;
    let mut carries = carries.chunks_exact_mut(states);
    let mut any = false;
    for (index, &picks) in picks.iter().enumerate() {
        let carries = carries.next().unwrap_or_default();
        let matching = sets.positions(picks);
        // With an edit less: a byte in place of the pattern's or a byte too many, and a byte
        // too few.
        let mut in_text: Bits<LANES> = [0; LANES];
        let mut missing: Bits<LANES> = [0; LANES];
        for (edits, (row, moved)) in row.iter_mut().zip(moved.iter_mut()).enumerate() {
            // Everywhere, all bytes so far may be missing.
            if edits > index {
                break;
            }
            let bits: Bits<LANES> = std::array::from_fn(|lane| {
                moved[lane] & matching[lane] | in_text[lane] & unbroken[lane] | missing[lane]
            });
            let before = (carries.get_mut(edits))
                .map_or(0, |carry| std::mem::replace(carry, bits[LANES - 1]));
            let bits_moved = moved_on(&bits, before);
            in_text = std::array::from_fn(|lane| moved[lane] | bits_moved[lane]);
            missing = *row;
            *row = bits;
            *moved = bits_moved;
        }
        // The last state includes the others.
        if row[states - 1][LANES - 1] >> 63 != 0 {
            last_reached = index;
        }
        any = row[states - 1].iter().fold(0, |any, bits| any | bits) != 0;
        if !any && index > carried_to {
            break;
        }
    }
    if let Some(reached) = reached {
        *reached = last_reached;
    }
    any
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::approx::tests::random_below;

    /// By end and pattern, the fewest edits of each match.
    #[derive(Default)]
    struct Collected {
        ends: Vec<(usize, usize, usize)>,
    }

    impl EndVisitor for Collected {
        fn visit_pattern<const LANES: usize>(
            &mut self,
            start: usize,
            pattern: usize,
            ends: &[Bits<LANES>],
        ) -> bool {
            for position in 0..LANES * WORD_LEN {
                let holds = |bits: &Bits<LANES>| next_position(bits, position) == Some(position);
                let fewest = ends.iter().position(holds);
                assert!(ends.iter().skip_while(|bits| !holds(bits)).all(holds));
                self.ends
                    .extend(fewest.map(|edits| (start + position + 1, pattern, edits)));
            }
            true
        }

        fn visit_block(&mut self, _start: usize) -> bool {
            true
        }
    }

    /// The fewest edits of `pattern` for each end in `text`, after Sellers.
    fn fewest_edits(pattern: &[u8], text: &[u8], in_lines: bool) -> Vec<usize> {
        let mut costs: Vec<usize> = (0..=pattern.len()).collect();
        let mut fewest = Vec::new();
        for &byte in text {
            let mut diagonal = costs[0];
            for (index, &wanted) in pattern.iter().enumerate() {
                let replaced = diagonal + usize::from(wanted != byte);
                diagonal = costs[index + 1];
                costs[index + 1] = replaced.min(diagonal + 1).min(costs[index] + 1);
            }
            if in_lines && byte == b'\n' {
                costs = (0..=pattern.len()).collect();
            }
            fewest.push(costs[pattern.len()]);
        }
        fewest
    }

    #[test]
    fn ends_are_those_a_table_of_edits_has() {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = |bound| random_below(&mut state, bound) as usize;
        let mut matched = 0;
        for round in 0..1500 {
            let alphabet: &[u8] = [&b"ab\n"[..], b"abAB@`\0\r\n", b"abcdefgh\xe9\xff\n"][round % 3];
            let edits = next(11);
            let longest = [8, 30, 200][next(3)];
            let patterns: Vec<Vec<u8>> = (0..1 + next(4))
                .map(|_| {
                    (0..1 + next(longest))
                        .map(|_| alphabet[next(alphabet.len() as u64 - 1)])
                        .collect()
                })
                .collect();
            let mut text: Vec<u8> = (0..next([100, 900][round % 2]))
                .map(|_| alphabet[next(alphabet.len() as u64)])
                .collect();
            for pattern in &patterns {
                let at = next(text.len() as u64 + 1);
                let mut near = pattern.clone();
                for _ in 0..next(edits as u64 + 1) {
                    let at = next(near.len() as u64);
                    near[at] = b'b';
                }
                text.splice(at..at, near);
            }
            let folds = round % 2 == 0;
            let normalized = |bytes: &[u8]| {
                if folds {
                    bytes.to_ascii_lowercase()
                } else {
                    bytes.to_vec()
                }
            };
            let patterns: Vec<Vec<u8>> = patterns.iter().map(|bytes| normalized(bytes)).collect();
            let rows = EditRows::new(patterns.iter().map(Vec::as_slice), edits, folds);
            let in_lines = next(2) == 0;

            let mut found = Collected::default();
            assert!(rows.scan(0..patterns.len(), &text, in_lines, &mut found));

            let mut expected = Vec::new();
            for (index, pattern) in patterns.iter().enumerate() {
                let fewest = fewest_edits(pattern, &normalized(&text), in_lines);
                let within = (1..).zip(fewest).filter(|&(_, fewest)| fewest <= edits);
                expected.extend(within.map(|(end, fewest)| (end, index, fewest)));
            }
            expected.sort_unstable();
            found.ends.sort_unstable();
            found.ends.retain(|&(end, ..)| end <= text.len());
            matched += expected.len();
            assert_eq!(found.ends, expected, "{patterns:?} {edits} {text:?}");
        }
        assert!(matched > 10_000, "{matched}");
    }
}
