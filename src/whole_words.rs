//! Whole words among literal patterns that may start one another, like `New York` and
//! `New York City`.

use aho_corasick::Match as AhoMatch;

use crate::matcher::{follows_word, precedes_word, word_run_len};
use crate::{CaseMode, Match, normalize_pattern};

/// For each of `patterns`, the longest other one that it starts with. Of equal patterns, each
/// starts with the one before it.
fn longest_prefixes(patterns: &[Vec<u8>]) -> Vec<Option<usize>> {
    let mut order: Vec<usize> = (0..patterns.len()).collect();
    order.sort_by_key(|&index| &patterns[index]);
    let mut prefixes = vec![None; patterns.len()];
    // Sorted patterns directly follow those they start with, which nest.
    let mut open: Vec<usize> = Vec::new();
    for index in order {
        while (open.last()).is_some_and(|&last| !patterns[index].starts_with(&patterns[last])) {
            open.pop();
        }
        prefixes[index] = open.last().copied();
        open.push(index);
    }
    prefixes
}

/// Those of `patterns` that can match when the earliest pattern wins among matches that start
/// together, as in ripgrep: the ones that don't start with an earlier one. If one of them starts
/// with another, it comes first, so the longest of their matches is also the earliest pattern's.
#[cfg(feature = "cli")]
pub(crate) fn unshadowed(patterns: &[String], case_mode: CaseMode) -> Vec<&str> {
    let prefixes = longest_prefixes(&folded(patterns, case_mode));
    let is_unshadowed = |index: usize| {
        std::iter::successors(prefixes[index], |&prefix| prefixes[prefix])
            .all(|prefix| prefix > index)
    };
    (patterns.iter().enumerate())
        .filter(|&(index, _)| is_unshadowed(index))
        .map(|(_, pattern)| pattern.as_str())
        .collect()
}

/// `patterns` as they compare with text in `case_mode`.
fn folded(patterns: &[impl AsRef<[u8]>], case_mode: CaseMode) -> Vec<Vec<u8>> {
    patterns
        .iter()
        .map(|pattern| normalize_pattern(pattern.as_ref(), case_mode))
        .collect()
}

/// Picks the whole words among the matches of a search that finds the longest pattern at each
/// start. The others that match there are the ones that pattern starts with.
#[derive(Debug, Clone)]
pub(crate) struct WholeWords {
    lengths: Vec<usize>,
    prefixes: Vec<Option<usize>>,
    /// Whether the earliest pattern wins among words that start together, not the longest.
    earliest_wins: bool,
}

impl WholeWords {
    /// Prepares picking among `patterns` as they are searched for, folded like the text.
    pub(crate) fn new(patterns: &[Vec<u8>], case_mode: CaseMode, earliest_wins: bool) -> Self {
        Self {
            lengths: patterns.iter().map(Vec::len).collect(),
            prefixes: longest_prefixes(&folded(patterns, case_mode)),
            earliest_wins,
        }
    }

    /// The word at `start` of `haystack`, where `longest` is the longest pattern that matches.
    #[inline]
    fn pick(&self, haystack: &[u8], start: usize, longest: usize) -> Option<Match> {
        if follows_word(haystack, start) {
            return None;
        }
        let mut words = std::iter::successors(Some(longest), |&pattern| self.prefixes[pattern])
            .filter(|&pattern| !precedes_word(haystack, start + self.lengths[pattern]));
        let pattern_index = if self.earliest_wins {
            words.min()
        } else {
            words.next()
        }?;
        Some(Match {
            start,
            end: start + self.lengths[pattern_index],
            pattern_index,
        })
    }

    /// Passes the words in `haystack` to `visit` in order. `find` gives the leftmost-longest
    /// match from an offset on, and `visit` where to go on searching, at the end of the word or
    /// later, or `None` to end the search.
    ///
    /// # Returns
    ///
    /// Where the search ended, or `None` if `visit` ended it.
    #[inline]
    pub(crate) fn visit(
        &self,
        haystack: &[u8],
        find: impl Fn(usize) -> Option<AhoMatch>,
        visit: &mut impl FnMut(Match) -> Option<usize>,
    ) -> Option<usize> {
        let mut at = 0;
        while at < haystack.len()
            && let Some(found) = find(at)
        {
            let start = found.start();
            at = match self.pick(haystack, start, found.pattern().as_usize()) {
                Some(word) => visit(word)?,
                // No word starts right after a word character.
                None => start + word_run_len(&haystack[start..]) + 1,
            };
        }
        Some(at)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(patterns: &[&str]) -> Vec<Vec<u8>> {
        patterns
            .iter()
            .map(|pattern| pattern.as_bytes().to_vec())
            .collect()
    }

    #[test]
    fn prefixes_are_the_longest_and_equal_patterns_chain() {
        let patterns = bytes(&["abc", "a", "ab", "b", "abc", "abd", "a"]);

        assert_eq!(
            longest_prefixes(&patterns),
            [Some(2), None, Some(6), None, Some(0), Some(2), Some(1)]
        );
    }

    #[cfg(feature = "cli")]
    #[test]
    fn patterns_that_start_with_an_earlier_one_are_shadowed() {
        let patterns = ["foobar", "foo", "Food", "bar", "foobarn", "foo", "ba"].map(str::to_owned);

        assert_eq!(
            unshadowed(&patterns, CaseMode::Sensitive),
            ["foobar", "foo", "Food", "bar", "ba"]
        );
        assert_eq!(
            unshadowed(&patterns, CaseMode::AsciiInsensitive),
            ["foobar", "foo", "bar", "ba"]
        );
    }

    #[test]
    fn the_longest_or_the_earliest_word_wins() {
        let patterns = bytes(&["New", "New York", "New York City"]);
        let text = "New York City, New York Cityx";
        let picked = |earliest_wins, start| {
            WholeWords::new(&patterns, CaseMode::Sensitive, earliest_wins)
                .pick(text.as_bytes(), start, 2)
                .map(|word| word.pattern_index)
        };

        assert_eq!(picked(false, 0), Some(2));
        assert_eq!(picked(true, 0), Some(0));
        assert_eq!(picked(false, 15), Some(1));
        assert_eq!(picked(true, 15), Some(0));
    }
}
