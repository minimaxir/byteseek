//! Finds the lines that may have a match by what every match must have.

use std::ops::Range;

use memchr::{memchr, memrchr};

use crate::matcher::terminated_line_content_end;
use crate::{CaseMode, SearchConfig, Searcher, line_end_from};

/// Length of the first window of text searched; each next one is four times longer. A search
/// that ends early reads little more than it needs.
const FIRST_WINDOW: usize = 16 * 1024;
/// Length of the longest window.
const LONGEST_WINDOW: usize = 1024 * 1024;
/// Bytes per candidate line without a match, below which looking for candidates doesn't pay off.
const MISS_SPACING: usize = 512;
/// Shortest text in which looking for candidates pays off.
pub(crate) const MIN_TEXT_LEN: usize = 1024;
/// Shortest match that few enough lines are long enough for.
const MIN_MATCH_LEN: usize = 32;

/// What tells the lines that may have a match.
#[derive(Debug)]
pub(crate) enum CandidateLines {
    /// They have one of some literals.
    Literals(Box<Searcher>),
    /// They are this long or longer.
    Long(usize),
}

impl CandidateLines {
    /// Compiles a search for `literals`, whose ASCII letters match in any case if `folds`.
    /// `None` if they can't be looked for.
    pub(crate) fn with_literals(literals: Vec<Vec<u8>>, folds: bool) -> Option<Self> {
        let case_mode = if folds {
            CaseMode::AsciiInsensitive
        } else {
            CaseMode::Sensitive
        };
        let config = SearchConfig::builder().case_mode(case_mode).build();
        let searcher = Searcher::from_bytes(literals, config).ok()?;
        Some(Self::Literals(Box::new(searcher)))
    }

    /// Lines that may have a match of `len` bytes or more, or `None` if most lines may.
    pub(crate) fn longer_than_match(len: usize) -> Option<Self> {
        (len >= MIN_MATCH_LEN).then_some(Self::Long(len))
    }

    /// Whether `text` may have a match. One lookup settles most short texts, for which starting
    /// the regex engine costs more than searching them.
    pub(crate) fn may_be_in(&self, text: &[u8]) -> bool {
        match self {
            Self::Literals(literals) => literals.contains_in_bytes(text),
            Self::Long(len) => text.len() >= *len,
        }
    }

    /// Passes the content of each candidate line of `haystack` that `matches` to `visit`, in
    /// order, until that returns false or candidates turn out not to pay off.
    ///
    /// # Returns
    ///
    /// The start of the first line not searched, or `None` once `visit` returned false.
    pub(crate) fn visit(
        &self,
        haystack: &[u8],
        mut matches: impl FnMut(Range<usize>) -> bool,
        mut visit: impl FnMut(Range<usize>) -> bool,
    ) -> Option<usize> {
        let mut from = 0;
        if haystack.len() < MIN_TEXT_LEN {
            let may_match = self.may_be_in(haystack);
            return Some(if may_match { from } else { haystack.len() });
        }
        let mut window_len = FIRST_WINDOW;
        let counter = match self {
            Self::Literals(literals) => Some(literals.line_counter(haystack)),
            Self::Long(_) => None,
        };
        while from < haystack.len() {
            let probed = haystack.len().min(from + window_len);
            let last_end = line_end_from(haystack, probed);
            let end = haystack.len().min(last_end + 1);
            let (mut goes_on, mut misses) = (true, 0);
            let mut check = |at: usize| {
                if !goes_on {
                    return;
                }
                // Past `probed`, the next line end is known, however far it is.
                let at = from + at;
                let line_end = (haystack.get(at..probed))
                    .and_then(|rest| memchr(b'\n', rest))
                    .map_or(last_end, |feed| at + feed);
                let line = line_ending_at(haystack, from, at, line_end);
                if matches(line.clone()) {
                    goes_on = visit(line);
                } else {
                    misses += 1;
                }
            };
            let window = &haystack[from..end];
            match (self, &counter) {
                (Self::Long(len), _) => visit_long_lines(window, *len, check),
                (Self::Literals(_), Some(counter)) => counter.visit_all(window, &mut check),
                (Self::Literals(_), None) => {}
            }
            if !goes_on {
                return None;
            }
            let searched = end - from;
            from = end;
            if misses * MISS_SPACING > searched {
                break;
            }
            window_len = LONGEST_WINDOW.min(window_len * 4);
        }
        Some(from)
    }
}

/// Passes where each line of `text` of at least `len` bytes starts to `visit`, in order.
fn visit_long_lines(text: &[u8], len: usize, mut visit: impl FnMut(usize)) {
    let mut from = 0;
    while let Some(start) = text.get(from..from + len) {
        // Several short lines are passed over at once.
        if let Some(feed) = memrchr(b'\n', start) {
            from += feed + 1;
            continue;
        }
        visit(from);
        let Some(feed) = memchr(b'\n', &text[from + len..]) else {
            return;
        };
        from += len + feed + 1;
    }
}

/// The content of the line of `haystack` that `at` is in, given that one starts at `from`, at
/// or before it.
pub(crate) fn line_around(haystack: &[u8], from: usize, at: usize) -> Range<usize> {
    line_ending_at(haystack, from, at, line_end_from(haystack, at))
}

/// Like [`line_around`], given that the line ends at `line_end`.
fn line_ending_at(haystack: &[u8], from: usize, at: usize, line_end: usize) -> Range<usize> {
    let start = memrchr(b'\n', &haystack[from..at]).map_or(from, |feed| from + feed + 1);
    start..terminated_line_content_end(haystack, start, line_end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_lines_are_those_a_match_fits_in() {
        let mut text = Vec::new();
        for index in 0..3000_usize {
            // Mostly short lines, some of them just long enough or not.
            let len = if index % 11 == 3 {
                38 + index % 5
            } else {
                index % 30
            };
            text.resize(text.len() + len, b'a');
            text.extend_from_slice([b"\n".as_slice(), b"\r\n"][index % 2]);
        }
        let expected: Vec<usize> = (text.split_inclusive(|&byte| byte == b'\n'))
            .filter(|line| line.trim_ascii_end().len() >= 40)
            .map(|line| line.as_ptr() as usize - text.as_ptr() as usize)
            .collect();
        let candidates = CandidateLines::longer_than_match(40).expect("the match is long");
        let mut starts = Vec::new();
        let fits = |line: Range<usize>| line.len() >= 40;

        let rest = candidates.visit(&text, fits, |line| {
            starts.push(line.start);
            true
        });

        assert_eq!(rest, Some(text.len()));
        assert_eq!(starts, expected);
        assert!(CandidateLines::longer_than_match(3).is_none());
    }
}
