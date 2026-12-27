//! Regular expressions, matched within lines as grep matches them.

use std::ops::Range;

use memchr::memrchr;
use regex_automata::meta::{self, Regex};
use regex_automata::{Input, MatchKind};
use regex_syntax::ParserBuilder;
use regex_syntax::hir::{Hir, HirKind, Look};

use crate::matcher::terminated_line_content_end;
use crate::{CaseMode, Match, SearchConfig, SearchError, line_end_from};

/// Memory a compiled pattern set may take, the limit ripgrep defaults to.
const SIZE_LIMIT: usize = 100 << 20;
/// Memory one thread's lazily built automaton may take before it starts over.
const CACHE_CAPACITY: usize = 64 << 20;

/// Finds the matches of regular expressions that lie within single lines.
///
/// `^` and `$` hold at the ends of every line, also before the `\r` of a CRLF line ending. Of
/// matches that start together, the one of the earliest pattern wins.
#[derive(Debug)]
pub(crate) struct RegexEngine {
    regex: Regex,
}

/// Where matches may lie.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reach {
    /// Within single lines.
    Line,
    /// Across lines, and whether `.` matches line ends.
    #[cfg_attr(not(feature = "cli"), expect(dead_code))]
    Text { dot_matches_line_ends: bool },
}

impl RegexEngine {
    /// Compiles `patterns`, with `config`'s case and whole-word rules, which cover Unicode.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::InvalidRegex`] for a pattern that does not parse or holds a line
    /// feed, which no line does, and [`SearchError::PatternSetTooLarge`] for patterns that
    /// compile to more than 100 MB.
    pub(crate) fn new(
        patterns: &[Vec<u8>],
        config: SearchConfig,
        reach: Reach,
    ) -> Result<Self, SearchError> {
        let mut parser = ParserBuilder::new()
            .utf8(false)
            .multi_line(true)
            .crlf(true)
            // Matches within lines are kept there when they are found, so `.` need not exclude
            // line endings, which would also keep it from matching a lone `\r`.
            .dot_matches_new_line(match reach {
                Reach::Line => true,
                Reach::Text {
                    dot_matches_line_ends,
                } => dot_matches_line_ends,
            })
            .case_insensitive(config.case_mode() == CaseMode::AsciiInsensitive)
            .build();
        let expressions = patterns
            .iter()
            .enumerate()
            .map(|(index, pattern)| {
                let invalid = |message| SearchError::InvalidRegex { index, message };
                let pattern =
                    std::str::from_utf8(pattern).map_err(|error| invalid(error.to_string()))?;
                let expression = parser
                    .parse(pattern)
                    .map_err(|error| invalid(error.to_string()))?;
                if reach == Reach::Line && requires_line_feed(&expression) {
                    return Err(invalid(format!(
                        "`{}` can never match, since matches lie within one line (-U in the \
                         command line lets them span lines)",
                        pattern.escape_debug()
                    )));
                }
                let expression = if reach == Reach::Line {
                    at_line_ends(expression)
                } else {
                    expression
                };
                Ok(if config.whole_word() {
                    Hir::concat(vec![
                        Hir::look(Look::WordStartHalfUnicode),
                        expression,
                        Hir::look(Look::WordEndHalfUnicode),
                    ])
                } else {
                    expression
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let regex = Regex::builder()
            .configure(
                meta::Config::new()
                    .match_kind(MatchKind::LeftmostFirst)
                    .utf8_empty(false)
                    .nfa_size_limit(Some(SIZE_LIMIT))
                    .hybrid_cache_capacity(CACHE_CAPACITY),
            )
            .build_many_from_hir(&expressions)
            .map_err(|_| SearchError::PatternSetTooLarge)?;
        Ok(Self { regex })
    }

    /// Passes the content of each line of `haystack` that may match to `visit`, in order,
    /// until it returns false. Every line with a match is passed.
    fn visit_candidate_lines(&self, haystack: &[u8], mut visit: impl FnMut(Range<usize>) -> bool) {
        let mut from = 0;
        while from < haystack.len() {
            // The earliest offset where some match ends, perhaps one that crosses lines. A
            // match within a line ends there or later, so no line before the offset has one.
            let candidate = Input::new(haystack).range(from..).earliest(true);
            let Some(end) = self.regex.search_half(&candidate).map(|half| half.offset()) else {
                return;
            };
            let start = memrchr(b'\n', &haystack[from..end]).map_or(from, |at| from + at + 1);
            if start == haystack.len() {
                return;
            }
            let line_end = line_end_from(haystack, start);
            if !visit(start..terminated_line_content_end(haystack, start, line_end)) {
                return;
            }
            from = line_end + 1;
        }
    }

    /// Finds up to `limit` matches in order.
    pub(crate) fn search(&self, haystack: &[u8], limit: usize) -> Vec<Match> {
        let mut matches = Vec::new();
        if limit == 0 {
            return matches;
        }
        self.visit_candidate_lines(haystack, |line| {
            matches.extend(
                self.regex
                    .find_iter(Input::new(haystack).range(line))
                    .take(limit - matches.len())
                    .map(|found| Match {
                        start: found.start(),
                        end: found.end(),
                        pattern_index: found.pattern().as_usize(),
                    }),
            );
            matches.len() < limit
        });
        matches
    }

    /// Finds every match in order, across lines too.
    #[cfg(feature = "cli")]
    pub(crate) fn search_text(&self, haystack: &[u8]) -> Vec<Match> {
        (self.regex.find_iter(haystack))
            .map(|found| Match {
                start: found.start(),
                end: found.end(),
                pattern_index: found.pattern().as_usize(),
            })
            .collect()
    }

    /// Appends `template` to `out`, with `$1` and `$name` as the capture groups of the match
    /// that starts at `start` and lies before `end`.
    #[cfg(feature = "cli")]
    pub(crate) fn expand(
        &self,
        haystack: &[u8],
        (start, end): (usize, usize),
        template: &[u8],
        out: &mut Vec<u8>,
    ) {
        let mut captures = self.regex.create_captures();
        (self.regex).search_captures(&Input::new(haystack).range(start..end), &mut captures);
        captures.interpolate_bytes_into(haystack, template, out);
    }

    /// Counts the lines with a match, passing `on_line` an offset in each, in order.
    pub(crate) fn visit_matching_lines(
        &self,
        haystack: &[u8],
        mut on_line: impl FnMut(usize),
    ) -> usize {
        let mut count = 0;
        self.visit_candidate_lines(haystack, |line| {
            let start = line.start;
            if self.regex.is_match(Input::new(haystack).range(line)) {
                on_line(start);
                count += 1;
            }
            true
        });
        count
    }

    /// Whether some line of `haystack` has a match.
    pub(crate) fn contains(&self, haystack: &[u8]) -> bool {
        let mut found = false;
        self.visit_candidate_lines(haystack, |line| {
            found = self.regex.is_match(Input::new(haystack).range(line));
            !found
        });
        found
    }
}

/// `expression` with `\A` and `\z` at the ends of every line, as each line is searched alone.
fn at_line_ends(expression: Hir) -> Hir {
    let looks = expression.properties().look_set();
    if !looks.contains(Look::Start) && !looks.contains(Look::End) {
        return expression;
    }
    match expression.into_kind() {
        HirKind::Look(Look::Start) => Hir::look(Look::StartCRLF),
        HirKind::Look(Look::End) => Hir::look(Look::EndCRLF),
        HirKind::Look(look) => Hir::look(look),
        HirKind::Repetition(mut repetition) => {
            repetition.sub = Box::new(at_line_ends(*repetition.sub));
            Hir::repetition(repetition)
        }
        HirKind::Capture(mut capture) => {
            capture.sub = Box::new(at_line_ends(*capture.sub));
            Hir::capture(capture)
        }
        HirKind::Concat(parts) => Hir::concat(parts.into_iter().map(at_line_ends).collect()),
        HirKind::Alternation(branches) => {
            Hir::alternation(branches.into_iter().map(at_line_ends).collect())
        }
        HirKind::Empty => Hir::empty(),
        HirKind::Literal(literal) => Hir::literal(literal.0),
        HirKind::Class(class) => Hir::class(class),
    }
}

/// Whether every match of `expression` holds a line feed, as `\n` written out does.
fn requires_line_feed(expression: &Hir) -> bool {
    match expression.kind() {
        HirKind::Empty | HirKind::Look(_) => false,
        HirKind::Literal(literal) => literal.0.contains(&b'\n'),
        HirKind::Class(class) => class.literal().is_some_and(|text| text == b"\n"),
        HirKind::Repetition(repetition) => {
            repetition.min > 0 && requires_line_feed(&repetition.sub)
        }
        HirKind::Capture(capture) => requires_line_feed(&capture.sub),
        HirKind::Concat(parts) => parts.iter().any(requires_line_feed),
        HirKind::Alternation(branches) => branches.iter().all(requires_line_feed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engine(patterns: &[&str], config: SearchConfig) -> RegexEngine {
        let patterns: Vec<Vec<u8>> = patterns
            .iter()
            .map(|pattern| pattern.as_bytes().to_vec())
            .collect();
        RegexEngine::new(&patterns, config, Reach::Line).expect("test expressions compile")
    }

    fn found<'t>(engine: &RegexEngine, text: &'t [u8]) -> Vec<(&'t [u8], usize)> {
        engine
            .search(text, usize::MAX)
            .into_iter()
            .map(|found| (&text[found.start..found.end], found.pattern_index))
            .collect()
    }

    #[test]
    fn matches_stay_within_lines_that_candidates_cross() {
        let text = b"foo one\nbar\nfoo two bar\nfoo\n\nbar foo\n";

        let dots = engine(&["foo.*bar"], SearchConfig::default());
        let negated = engine(&["foo[^x]*bar"], SearchConfig::default());
        let spaces = engine(&[r"\s+"], SearchConfig::default());

        assert_eq!(found(&dots, text), [(&b"foo two bar"[..], 0)]);
        assert_eq!(found(&negated, text), [(&b"foo two bar"[..], 0)]);
        assert_eq!(found(&spaces, text).len(), 4);
        assert_eq!(dots.visit_matching_lines(text, |_| {}), 1);
        assert!(dots.contains(text) && !dots.contains(b"foo\nbar\n"));
    }

    #[test]
    fn every_search_agrees_with_searching_each_line_alone() {
        let text = "fn main() {\r\n    let x = 10;\n\n}\n\tfoo\u{e9}\rbar\nlast line 42";
        for pattern in [
            "",
            "^",
            "$",
            "^$",
            r"\d+",
            r"^\s*let",
            "[^a]*",
            r"\w+$",
            "(?i)FN|LAST",
            "x*",
            r"\s",
            "foo.*bar",
            r"\bl",
        ] {
            let engine = engine(&[pattern], SearchConfig::default());
            let mut starts = Vec::new();
            let mut expected = Vec::new();
            let mut start = 0;
            let mut matching = 0;
            for line in text.split_inclusive('\n') {
                let content = line.lines().next().unwrap_or_default();
                let alone = engine.search(content.as_bytes(), usize::MAX);
                // An empty text has no lines, unlike an empty line within one.
                let blank = content.is_empty() && engine.regex.is_match("");
                matching += usize::from(blank || !alone.is_empty());
                expected.extend(blank.then_some((start, start)));
                expected.extend(
                    alone
                        .iter()
                        .map(|found| (start + found.start, start + found.end)),
                );
                start += line.len();
            }

            let all = engine.search(text.as_bytes(), usize::MAX);
            let spans: Vec<_> = all.iter().map(|found| (found.start, found.end)).collect();
            let count = engine.visit_matching_lines(text.as_bytes(), |at| starts.push(at));

            assert_eq!(spans, expected, "{pattern}");
            assert_eq!(count, matching, "{pattern}");
            assert_eq!(starts.len(), matching, "{pattern}");
            assert_eq!(engine.contains(text.as_bytes()), matching > 0, "{pattern}");
            assert_eq!(engine.search(text.as_bytes(), 1), all[..all.len().min(1)]);
        }
    }

    #[test]
    fn case_and_word_rules_cover_unicode_and_the_first_pattern_wins() {
        let folded = SearchConfig::builder()
            .case_mode(CaseMode::AsciiInsensitive)
            .build();
        let words = SearchConfig::builder().whole_word(true).build();
        let text = "caf\u{c9} foobar".as_bytes();

        assert_eq!(found(&engine(&["caf\u{e9}"], folded), text).len(), 1);
        assert!(!engine(&["caf"], words).contains(text));
        assert_eq!(
            found(&engine(&["foo", "foobar"], SearchConfig::default()), text),
            [(&b"foo"[..], 0)]
        );
        assert_eq!(
            found(&engine(&["foo", "foobar"], words), text),
            [(&b"foobar"[..], 1)]
        );
    }

    #[test]
    fn text_anchors_hold_at_the_ends_of_lines() {
        let text = b"one\ntwo\r\none";
        let engine = engine(&[r"\Aone\z|(x|\Atwo)\z"], SearchConfig::default());

        assert_eq!(
            found(&engine, text),
            [(&b"one"[..], 0), (b"two", 0), (b"one", 0)]
        );
    }

    #[test]
    fn expressions_that_cannot_match_a_line_or_parse_are_rejected() {
        let compile = |pattern: &str| {
            let patterns = [pattern.as_bytes().to_vec()];
            RegexEngine::new(&patterns, SearchConfig::default(), Reach::Line).map(|_| ())
        };

        for pattern in ["a\\nb", "a\nb", "(\\n|\\n\\n)c", "[\\n]"] {
            assert!(
                matches!(
                    compile(pattern),
                    Err(SearchError::InvalidRegex { index: 0, .. })
                ),
                "{pattern:?}"
            );
        }
        for pattern in ["a\\n?b", "a|\\n", "[^\\n]", "[a\\n]"] {
            assert_eq!(compile(pattern), Ok(()), "{pattern:?}");
        }
        assert!(matches!(
            compile("foo("),
            Err(SearchError::InvalidRegex { .. })
        ));
        assert_eq!(
            compile(r"(\w{1000}){1000}"),
            Err(SearchError::PatternSetTooLarge)
        );
    }

    #[test]
    fn bytes_that_are_not_utf8_are_searched_as_they_are() {
        let text = b"caf\xe9 one\n\xff\xfe\ncafe two\n";

        assert_eq!(
            engine(&[r"caf\w? \w+"], SearchConfig::default())
                .search(text, 9)
                .len(),
            1
        );
        assert_eq!(
            engine(&["^"], SearchConfig::default())
                .search(text, 9)
                .len(),
            3
        );
    }
}
