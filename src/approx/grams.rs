//! Finds the pieces of many patterns by the bytes they start with.

use crate::fold_ascii;

/// Fewest bytes of a piece that is looked for.
pub(super) const MIN_PIECE_LEN: usize = 3;
/// Bytes that a piece is looked up by, if it has as many.
const GRAM_LEN: usize = 4;
/// Set in the bytes of a gram, this makes letters alike in either case.
const EITHER_CASE: u32 = 0x2020_2020;
/// Hashes per piece, few of which are then hit by chance.
const HASHES_PER_PIECE: usize = 64;
/// Positions looked up before those that may start a piece are looked at.
const BATCH: usize = 256;

/// A piece of a pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Piece {
    gram: u32,
    pattern: usize,
    /// Where the piece starts and ends in its pattern.
    start: usize,
    end: usize,
}

/// The pieces of patterns by the bytes they start with.
#[derive(Debug)]
pub(super) struct PieceGrams {
    /// The bits of a gram that every piece is long enough for.
    gram_mask: u32,
    /// A bit per hash, set for those of a piece.
    known: Vec<u64>,
    /// Where the pieces of each bucket start in `pieces`, and where the last ones end.
    buckets: Vec<usize>,
    pieces: Vec<Piece>,
    folds: bool,
}

/// Spreads `gram` over all bits, best over the top ones.
#[inline(always)]
fn hash(gram: u32) -> u32 {
    gram.wrapping_mul(0x9E37_79B1)
}

/// The top bits of `hash` that tell `count` entries apart, a power of two.
#[inline(always)]
fn slot(hash: u32, count: usize) -> usize {
    ((u64::from(hash) * count as u64) >> u32::BITS) as usize
}

impl PieceGrams {
    /// Compiles a search for the `pieces_each` even pieces of each pattern, which must have at
    /// least [`MIN_PIECE_LEN`] bytes. With `folds`, letters match in either case.
    pub(super) fn new<'p>(
        patterns: impl Iterator<Item = (usize, &'p [u8])>,
        pieces_each: usize,
        folds: bool,
    ) -> Self {
        let mut pieces = Vec::new();
        let mut shortest = GRAM_LEN;
        for (pattern, bytes) in patterns {
            for (start, end) in piece_bounds(bytes.len(), pieces_each) {
                let mut first = [0; GRAM_LEN];
                let len = GRAM_LEN.min(end - start);
                first[..len].copy_from_slice(&bytes[start..start + len]);
                shortest = shortest.min(len);
                pieces.push(Piece {
                    gram: u32::from_le_bytes(first) | EITHER_CASE,
                    pattern,
                    start,
                    end,
                });
            }
        }
        let gram_mask = u32::MAX >> (8 * (GRAM_LEN - shortest));
        let bucket_count = pieces.len().next_power_of_two();
        let mut known = vec![0; (pieces.len() * HASHES_PER_PIECE).next_power_of_two() / 64];
        for piece in &mut pieces {
            piece.gram &= gram_mask;
            let at = slot(hash(piece.gram), known.len() * 64);
            known[at / 64] |= 1 << (at % 64);
        }
        let bucket_of = |piece: &Piece| slot(hash(piece.gram), bucket_count);
        pieces.sort_unstable_by_key(|piece| (bucket_of(piece), piece.pattern, piece.start));
        let buckets = (0..=bucket_count)
            .map(|bucket| pieces.partition_point(|piece| bucket_of(piece) < bucket))
            .collect();
        Self {
            gram_mask,
            known,
            buckets,
            pieces,
            folds,
        }
    }

    /// Passes each piece in `text`, as where it is, the index of its pattern and where it is in
    /// that, to `visit`. `pattern_at` gives the bytes of patterns by index.
    pub(super) fn scan<'p>(
        &self,
        text: &[u8],
        pattern_at: impl Fn(usize) -> &'p [u8],
        mut visit: impl FnMut(usize, usize, usize),
    ) {
        // Clearing room for more would take longer than searching short text.
        let mut hits = [0_u8; BATCH];
        let gram_of =
            |bytes: [u8; GRAM_LEN]| (u32::from_le_bytes(bytes) | EITHER_CASE) & self.gram_mask;
        let mut scan_batch = |start: usize, bytes: &[u8]| {
            let mut count = 0;
            for (at, &bytes) in bytes.array_windows().enumerate() {
                let gram = gram_of(bytes);
                let bit = slot(hash(gram), self.known.len() * 64);
                // `min` elides the bounds check.
                hits[count.min(BATCH - 1)] = at as u8;
                count += (self.known[bit / 64] >> (bit % 64) & 1) as usize;
            }
            for &at in &hits[..count] {
                let Some(&bytes) = bytes.array_windows().nth(usize::from(at)) else {
                    continue;
                };
                let (at, gram) = (start + usize::from(at), gram_of(bytes));
                let bucket = slot(hash(gram), self.buckets.len() - 1);
                let pieces = &self.pieces[self.buckets[bucket]..self.buckets[bucket + 1]];
                for piece in pieces.iter().filter(|piece| piece.gram == gram) {
                    let bytes = &pattern_at(piece.pattern)[piece.start..piece.end];
                    if self.starts_with(&text[at..], bytes) {
                        visit(at, piece.pattern, piece.start);
                    }
                }
            }
        };
        const OVERLAP: usize = GRAM_LEN - 1;
        let whole = text.len().saturating_sub(OVERLAP);
        for start in (0..whole).step_by(BATCH) {
            scan_batch(start, &text[start..text.len().min(start + BATCH + OVERLAP)]);
        }
        // Shorter pieces also start where no whole gram does.
        let mut last = [0; 2 * OVERLAP];
        last[..text.len() - whole].copy_from_slice(&text[whole..]);
        scan_batch(whole, &last[..text.len() - whole + OVERLAP]);
    }

    fn starts_with(&self, text: &[u8], piece: &[u8]) -> bool {
        text.get(..piece.len()).is_some_and(|text| {
            if self.folds {
                text.iter()
                    .copied()
                    .map(fold_ascii)
                    .eq(piece.iter().copied())
            } else {
                text == piece
            }
        })
    }
}

/// Where the `count` even pieces of a pattern of `len` bytes start and end.
pub(super) fn piece_bounds(len: usize, count: usize) -> impl Iterator<Item = (usize, usize)> {
    (0..count).map(move |piece| (len * piece / count, len * (piece + 1) / count))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::approx::tests::random_below;

    #[test]
    fn pieces_are_found_wherever_the_text_has_them() {
        let mut state = 0x6a09_e667_f3bc_c908_u64;
        let mut next = |bound| random_below(&mut state, bound) as usize;
        let mut found_any = 0;
        for round in 0..300 {
            let alphabet = [&b"abAB"[..], b"ab\0@`\xe9"][round % 2];
            let mut random = |len: usize| -> Vec<u8> {
                (0..len)
                    .map(|_| alphabet[next(alphabet.len() as u64)])
                    .collect()
            };
            let folds = round % 3 == 0;
            let pieces_each = 1 + round % 4;
            // Pieces from the shortest that are looked for to longer than a gram.
            let shortest = pieces_each * (MIN_PIECE_LEN + round % 3);
            let patterns: Vec<Vec<u8>> = (0..1 + round % 20)
                .map(|extra| random(shortest + extra % 5))
                .map(|pattern| {
                    if folds {
                        pattern.to_ascii_lowercase()
                    } else {
                        pattern
                    }
                })
                .collect();
            let text = random([0, 2, 3, 50, 3 * BATCH + 1][round % 5]);
            let grams = PieceGrams::new(
                patterns.iter().map(Vec::as_slice).enumerate(),
                pieces_each,
                folds,
            );

            let mut found = Vec::new();
            let pattern_at = |index: usize| patterns[index].as_slice();
            grams.scan(&text, pattern_at, |at, pattern, start| {
                found.push((at, pattern, start))
            });

            let mut expected = Vec::new();
            for (index, pattern) in patterns.iter().enumerate() {
                for (start, end) in piece_bounds(pattern.len(), pieces_each) {
                    let piece = &pattern[start..end];
                    let is_piece = |window: &[u8]| {
                        if folds {
                            window.eq_ignore_ascii_case(piece)
                        } else {
                            window == piece
                        }
                    };
                    let windows = text.windows(piece.len()).enumerate();
                    let places = windows.filter(|(_, window)| is_piece(window));
                    expected.extend(places.map(|(at, _)| (at, index, start)));
                }
            }
            found.sort_unstable();
            expected.sort_unstable();
            found_any += found.len();
            assert_eq!(found, expected, "{patterns:?} {folds}");
        }
        assert!(found_any > 10_000, "{found_any}");
    }

    #[test]
    fn pieces_cover_their_pattern_evenly() {
        let bounds = |len, count| piece_bounds(len, count).collect::<Vec<_>>();

        assert_eq!(bounds(9, 3), [(0, 3), (3, 6), (6, 9)]);
        assert_eq!(bounds(11, 3), [(0, 3), (3, 7), (7, 11)]);
        assert_eq!(bounds(2, 1), [(0, 2)]);
    }
}
