//! Patterns that all start alike, as the identifiers of one kind do: `blk_1073`, `blk_-88`.

use hashbrown::HashMap;
use memchr::memmem;
use smallvec::SmallVec;

use super::super::STOP;
use crate::{CaseMode, Match, SearchConfig};

/// Shortest start that is rare enough in text to look for alone.
const MIN_PREFIX_LEN: usize = 3;
/// Most bytes after the start that patterns are looked up by.
const MAX_KEY_LEN: usize = 8;
/// Bits of the filter per pattern, so that few texts pass it that no pattern goes on with.
const FILTER_BITS_PER_PATTERN: usize = 16;

/// Finds the start that all patterns share, then looks up the bytes after it. Other searches
/// for many patterns stop at each start as well, and take longer to tell that none matches.
#[derive(Debug, Clone)]
pub(super) struct PrefixedPatterns {
    prefix: memmem::Finder<'static>,
    /// Selects the bytes of a key in a word read after the prefix.
    key_len: usize,
    /// A bit for the hash of each key, in a power of two of words.
    filter: Vec<u64>,
    /// The patterns that go on with each key, longest first, then in order.
    by_key: HashMap<u64, SmallVec<[usize; 1]>>,
}

/// The word and bit that stand for `key` in a filter of `words` words.
#[inline(always)]
fn place(key: u64, words: usize) -> (usize, u64) {
    let bit = (key.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32) as usize % (words * 64);
    (bit / 64, 1 << (bit % 64))
}

impl PrefixedPatterns {
    /// Prepares to find `patterns`, unless they start too differently or `config` asks for
    /// more than matches of their exact text.
    pub(super) fn new(patterns: &[Vec<u8>], config: SearchConfig) -> Option<Self> {
        if config.overlapping()
            || config.whole_word()
            || config.case_mode() != CaseMode::Sensitive
            || patterns.len() < 2
        {
            return None;
        }
        let (first, others) = patterns.split_first()?;
        let prefix_len = others.iter().fold(first.len(), |len, pattern| {
            let shared = first[..len].iter().zip(pattern);
            shared.take_while(|(left, right)| left == right).count()
        });
        let shortest = patterns.iter().map(Vec::len).min()?;
        let key_len = (shortest - prefix_len).min(MAX_KEY_LEN);
        if prefix_len < MIN_PREFIX_LEN || key_len == 0 {
            return None;
        }

        let filter_bits = patterns.len() * FILTER_BITS_PER_PATTERN;
        let mut filter = vec![0; filter_bits.div_ceil(64).next_power_of_two()];
        let mut by_key: HashMap<u64, SmallVec<[usize; 1]>> = HashMap::new();
        for (index, pattern) in patterns.iter().enumerate() {
            let key = key_of(&pattern[prefix_len..], key_len)?;
            let (word, bit) = place(key, filter.len());
            filter[word] |= bit;
            by_key.entry(key).or_default().push(index);
        }
        for indexes in by_key.values_mut() {
            indexes.sort_by_key(|&index| std::cmp::Reverse(patterns[index].len()));
        }
        Some(Self {
            prefix: memmem::Finder::new(&first[..prefix_len]).into_owned(),
            key_len,
            filter,
            by_key,
        })
    }

    /// Passes leftmost-longest matches of `patterns`, which it was made for, to `visit`, which
    /// returns where to search on or [`STOP`].
    #[inline]
    pub(super) fn scan(
        &self,
        patterns: &[Vec<u8>],
        haystack: &[u8],
        mut visit: impl FnMut(Match) -> usize,
    ) {
        let prefix_len = self.prefix.needle().len();
        let mut from = 0;
        while let Some(found) = haystack.get(from..).and_then(|rest| self.prefix.find(rest)) {
            let start = from + found;
            from = start + 1;
            let Some(key) = key_of(&haystack[start + prefix_len..], self.key_len) else {
                // Every pattern is longer than what is left.
                return;
            };
            let (word, bit) = place(key, self.filter.len());
            if self.filter[word] & bit == 0 {
                continue;
            }
            let longest = (self.by_key.get(&key).into_iter().flatten())
                .find(|&&index| haystack[start..].starts_with(&patterns[index]));
            if let Some(&pattern_index) = longest {
                from = visit(Match {
                    start,
                    end: start + patterns[pattern_index].len(),
                    pattern_index,
                });
                if from == STOP {
                    return;
                }
            }
        }
    }
}

/// The first `len` bytes of `text`, at most [`MAX_KEY_LEN`], as a number.
#[inline(always)]
fn key_of(text: &[u8], len: usize) -> Option<u64> {
    let word = match text.first_chunk() {
        Some(word) => *word,
        None => {
            let mut word = [0; MAX_KEY_LEN];
            word[..len].copy_from_slice(text.get(..len)?);
            word
        }
    };
    Some(u64::from_le_bytes(word) & (u64::MAX >> (64 - 8 * len)))
}

#[cfg(test)]
mod tests {
    use aho_corasick::{AhoCorasick, MatchKind};

    use super::*;

    fn scanned(patterns: &[Vec<u8>], haystack: &[u8]) -> Vec<(usize, usize, usize)> {
        let prefixed = PrefixedPatterns::new(patterns, SearchConfig::default())
            .expect("the patterns start alike");
        let mut matches = Vec::new();
        prefixed.scan(patterns, haystack, |found| {
            matches.push((found.start, found.end, found.pattern_index));
            found.end
        });
        matches
    }

    #[test]
    fn matches_are_those_of_an_automaton() {
        // The prefix overlaps itself, and patterns are prefixes of others or repeated.
        for (prefix, tails) in [
            ("aba", &["b", "ba", "bab", "c", "bb", "b", "cabab"][..]),
            ("aaa", &["b", "ab", "aab", "bcbcbcbcbc", "bcbcbcbcbcbc"]),
            ("id_", &["12345678", "123456789", "1234567", "a", "ab"]),
        ] {
            let patterns: Vec<Vec<u8>> = (tails.iter())
                .map(|tail| format!("{prefix}{tail}").into_bytes())
                .collect();
            let automaton = AhoCorasick::builder()
                .match_kind(MatchKind::LeftmostLongest)
                .build(&patterns)
                .expect("the automaton builds");
            let mut state = 7_u32;
            for len in (0..40).chain([500, 3000]) {
                let haystack: Vec<u8> = (0..len)
                    .flat_map(|_| {
                        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                        let choice = (state >> 16) as usize;
                        match choice % 5 {
                            0 => patterns[choice / 5 % patterns.len()].clone(),
                            1 => prefix.as_bytes().to_vec(),
                            _ => vec![b"abc1"[choice / 5 % 4]],
                        }
                    })
                    .collect();
                let expected: Vec<_> = (automaton.find_iter(&haystack))
                    .map(|found| (found.start(), found.end(), found.pattern().as_usize()))
                    .collect();

                assert_eq!(scanned(&patterns, &haystack), expected);
            }
        }
    }

    #[test]
    fn sets_of_any_size_find_each_pattern() {
        for count in [2, 3, 4, 5, 8, 9, 60, 1000] {
            for first in 0..50 {
                let patterns: Vec<Vec<u8>> = (first..first + count)
                    .map(|number| format!("Fail{:03}", number * 7 % 1000).into_bytes())
                    .collect();
                let found = scanned(&patterns, &patterns.join(&b" x "[..]));

                let indexes: Vec<usize> = found.iter().map(|&(_, _, index)| index).collect();
                let same = |&index: &usize| {
                    (patterns.iter()).position(|pattern| *pattern == patterns[index])
                };
                let expected: Vec<_> = (0..count).map(|index| same(&index)).collect();
                assert_eq!(indexes.iter().map(same).collect::<Vec<_>>(), expected);
            }
        }
    }

    #[test]
    fn patterns_that_start_differently_have_other_searches() {
        let sensitive = SearchConfig::default();
        let folded = SearchConfig::builder()
            .case_mode(CaseMode::AsciiInsensitive)
            .build();
        for (patterns, config) in [
            (&["blk_1"][..], sensitive),
            (&["blk_1", "id_1"], sensitive),
            (&["blk_", "blk_1"], sensitive),
            (&["ab1", "ab2"], sensitive),
            (&["blk_1", "blk_2"], folded),
        ] {
            let patterns: Vec<Vec<u8>> =
                patterns.iter().map(|text| text.bytes().collect()).collect();

            assert!(PrefixedPatterns::new(&patterns, config).is_none());
        }
    }
}
