mod anchors;
mod expression;
mod lines;
mod parser;
mod program;

pub(crate) use anchors::BooleanLinePlan;

use std::cmp::Reverse;
use std::collections::HashMap;
use std::ops::Range;
use std::sync::OnceLock;

use crate::exact::{MultiPatternEngine, SinglePatternEngine};
use crate::matcher::{count_lines, line_content_end};
use crate::{CaseMode, Match, SearchConfig, SearchError, line_end_from, normalize_pattern};

use anchors::{Anchor, anchors};
use expression::Formula;
use lines::{ChangedLines, TermAutomaton};
use parser::parse_query;
use program::{Program, Tally};

/// Most terms looked for at once by a literal search. For more, the automaton is faster.
const MAX_LITERAL_TERMS: usize = 32;

/// Bytes of whole lines first searched for terms at once when a few lines may do.
const FIRST_WINDOW_LEN: usize = 4 * 1024;
/// Most bytes searched at once: enough for literal searches to be fast, and few enough for
/// their results to stay in fast memory.
const MAX_WINDOW_LEN: usize = 256 * 1024;

/// Splits a haystack into windows of whole lines.
#[derive(Debug)]
struct Windows {
    /// Where the next window starts.
    from: usize,
    /// Its length, which the end of a line then extends.
    len: usize,
}

impl Windows {
    /// Starts with a short window if the search `may_stop` early.
    fn new(may_stop: bool) -> Self {
        let len = if may_stop {
            FIRST_WINDOW_LEN
        } else {
            MAX_WINDOW_LEN
        };
        Self { from: 0, len }
    }

    /// Skips to the line starting at `from`, unless a window reached it before.
    fn start_at(&mut self, from: usize) {
        self.from = self.from.max(from);
    }

    fn next(&mut self, haystack: &[u8]) -> Option<Range<usize>> {
        let start = self.from;
        if start >= haystack.len() {
            return None;
        }
        let end = line_end_from(haystack, (start + self.len).min(haystack.len()));
        self.from = end + 1;
        self.len = (2 * self.len).min(MAX_WINDOW_LEN);
        Some(start..end)
    }
}

/// Finds the lines that boolean queries hold on.
///
/// Whatever the queries, a line without any of their terms has a known outcome, so only lines
/// that differ from it are looked for: with a literal search for a few terms that all of them
/// need, or else in one pass over all terms.
pub(crate) struct BooleanQueryEngine {
    /// The distinct terms of all queries, normalized for the case mode.
    terms: Vec<Vec<u8>>,
    case_mode: CaseMode,
    overlapping: bool,
    formulas: Vec<Formula>,
    /// What is left of them where a term is present, by term, made when first used.
    formulas_given: Vec<OnceLock<Vec<Formula>>>,
    program: Program,
    /// See [`Program::is_one_way`].
    is_one_way: bool,
    /// Built when first used, which few queries of rare terms do.
    automaton: OnceLock<TermAutomaton>,
    anchors: Vec<Anchor>,
    /// The rarest anchor in the first text sampled, for texts too small to sample.
    usual_anchor: OnceLock<usize>,
    /// Searches for single terms, by term, built when first used.
    checkers: Vec<OnceLock<Box<SinglePatternEngine>>>,
    /// Searches windows for all terms, if that finds each: `None` for many terms or for
    /// ones that share bytes, like `cat` and `category`, which would hide each other.
    literal_engine: Option<MultiPatternEngine>,
}

/// Whether occurrences of two `terms` can share bytes: one contains the other, or one's
/// suffix is the other's prefix.
fn terms_share_bytes(terms: &[Vec<u8>]) -> bool {
    let shares = |first: &[u8], second: &[u8]| {
        memchr::memmem::find(first, second).is_some()
            || (1..first.len().min(second.len())).any(|shared| first.ends_with(&second[..shared]))
    };
    terms.iter().enumerate().any(|(index, first)| {
        terms
            .iter()
            .enumerate()
            .any(|(other, second)| index != other && shares(first, second))
    })
}

impl BooleanQueryEngine {
    pub(crate) fn new(patterns: &[Vec<u8>], config: SearchConfig) -> Result<Self, SearchError> {
        let mut terms = Vec::new();
        let mut term_indexes = HashMap::<Vec<u8>, usize>::new();
        let mut intern = |text: String| {
            let term = normalize_pattern(text.as_bytes(), config.case_mode());
            *term_indexes.entry(term).or_insert_with_key(|term| {
                terms.push(term.clone());
                terms.len() - 1
            })
        };
        let mut formulas = patterns
            .iter()
            .enumerate()
            .map(|(pattern_index, pattern)| {
                let text =
                    std::str::from_utf8(pattern).expect("patterns originate from UTF-8 strings");
                parse_query(text, pattern_index, &mut intern)
            })
            .collect::<Result<Vec<_>, _>>()?;

        let term_lengths = terms.iter().map(Vec::len).collect::<Vec<_>>();
        for formula in &mut formulas {
            formula.order_members(&term_lengths);
        }

        // Terms too many to be sure of compile now, to report the error.
        let automaton = if TermAutomaton::always_compiles(&terms) {
            OnceLock::new()
        } else {
            OnceLock::from(TermAutomaton::new(&terms, config.case_mode())?)
        };
        let program = Program::new(&formulas, terms.len());
        let searches_literals = (2..=MAX_LITERAL_TERMS).contains(&terms.len())
            && !config.overlapping()
            && !terms_share_bytes(&terms);
        Ok(Self {
            is_one_way: program.is_one_way(),
            automaton,
            case_mode: config.case_mode(),
            overlapping: config.overlapping(),
            anchors: anchors(&formulas, !program.holds_without_terms(), &terms),
            usual_anchor: OnceLock::new(),
            formulas_given: terms.iter().map(|_| OnceLock::new()).collect(),
            checkers: terms.iter().map(|_| OnceLock::new()).collect(),
            literal_engine: searches_literals
                .then(|| MultiPatternEngine::new(&terms, config))
                .transpose()?,
            terms,
            formulas,
            program,
        })
    }

    #[inline]
    fn checker(&self, term: usize) -> &SinglePatternEngine {
        self.checkers[term]
            .get_or_init(|| Box::new(SinglePatternEngine::new(self.terms[term].clone())))
    }

    fn automaton(&self) -> &TermAutomaton {
        self.automaton.get_or_init(|| {
            TermAutomaton::new(&self.terms, self.case_mode)
                .expect("terms not compiled at first always compile")
        })
    }

    /// Whether [`BooleanLinePlan::Windows`] finds all terms.
    #[inline]
    fn searches_literals(&self) -> bool {
        self.terms.len() == 1 || self.literal_engine.is_some()
    }

    /// Whether looking for matching lines skips most of a haystack instead of passing over
    /// all of it.
    pub(crate) fn skips_lines(&self) -> bool {
        !self.anchors.is_empty()
    }

    /// Finds the matches of the lines each query holds on: the occurrences of the query's
    /// positive terms, or the whole line when it holds through `NOT` alone.
    pub(crate) fn search(&self, haystack: &[u8], config: SearchConfig, limit: usize) -> Vec<Match> {
        let mut results = Vec::new();
        if self.program.holds_without_terms() {
            self.search_every_line(haystack, config, limit, &mut results);
        } else {
            let may_stop = limit != usize::MAX;
            let plan = self.plan_lines(haystack, config, may_stop);
            let mut lines = ChangedLines::new(self, config, plan, may_stop);
            let mut tally = Tally::new(&self.program);
            let mut from = 0;
            while results.len() < limit
                && let Some(line) = lines.next(haystack, from)
            {
                from = line.end + 1;
                let terms = lines.terms(haystack, line);
                // The only query holds on every line found.
                if let [_] = self.formulas[..] {
                    self.push_terms(terms, |_| true, &mut results);
                } else {
                    tally.count(terms);
                    self.push_terms(terms, |query| tally.query_holds(query), &mut results);
                }
            }
        }
        results.truncate(limit);
        results
    }

    /// [`Self::search`] for queries that hold on lines without terms, and so on most lines.
    fn search_every_line(
        &self,
        haystack: &[u8],
        config: SearchConfig,
        limit: usize,
        results: &mut Vec<Match>,
    ) {
        let mut tally = Tally::new(&self.program);
        let mut terms = Vec::new();
        results.reserve(limit.min(64));
        let mut windows = Windows::new(limit != usize::MAX);
        while results.len() < limit
            && let Some(window) = windows.next(haystack)
        {
            let mut from = window.start;
            self.collect_terms(haystack, window, config, &mut terms);
            let mut rest = terms.as_slice();
            while from < windows.from.min(haystack.len()) && results.len() < limit {
                let start = from;
                let end = line_end_from(haystack, start);
                from = end + 1;
                let mut holding = self.program.query_without_terms();
                if rest.first().is_some_and(|found| found.start < end) {
                    let on_line = rest.iter().take_while(|it| it.start < end).count();
                    let (found, after) = rest.split_at(on_line);
                    rest = after;
                    tally.count(found);
                    if tally.differs() {
                        // No query holds here, unlike on a line without terms.
                        continue;
                    }
                    let holds = |query: usize| tally.query_holds(query);
                    if self.push_terms(found, holds, results) {
                        continue;
                    }
                    holding = (0..self.formulas.len()).find(|&query| holds(query));
                }
                // A query that holds by a lack of terms alone has the whole line for a match.
                results.extend(holding.map(|pattern_index| Match {
                    start,
                    end: line_content_end(haystack, start, end),
                    pattern_index,
                }));
            }
        }
    }

    /// Adds the matches of a line given the `terms` on it: those that count toward one of the
    /// queries for which `holds`. Returns whether there are any.
    #[inline]
    fn push_terms(
        &self,
        terms: &[Match],
        holds: impl Fn(usize) -> bool,
        results: &mut Vec<Match>,
    ) -> bool {
        let first = results.len();
        for found in terms {
            let mut last_query = None;
            for term_use in self.program.uses(found.pattern_index) {
                let query = term_use.query as usize;
                // A query's uses of a term follow one another.
                if !term_use.negated && last_query != Some(query) && holds(query) {
                    last_query = Some(query);
                    results.push(Match {
                        pattern_index: query,
                        ..*found
                    });
                }
            }
        }
        results[first..]
            .sort_unstable_by_key(|found| (found.start, found.pattern_index, Reverse(found.end)));
        if !self.overlapping {
            // Queries sharing a term, and terms sharing bytes, overlap; the leftmost match wins.
            let mut kept = first;
            for index in first..results.len() {
                if kept == first || results[index].start >= results[kept - 1].end {
                    results[kept] = results[index];
                    kept += 1;
                }
            }
            results.truncate(kept);
        }
        results.len() > first
    }

    pub(crate) fn find_first(&self, haystack: &[u8], config: SearchConfig) -> Option<Match> {
        self.search(haystack, config, 1).into_iter().next()
    }

    /// Whether some query holds on a line of `haystack`.
    #[inline]
    pub(crate) fn contains(&self, haystack: &[u8], config: SearchConfig) -> bool {
        let plan = self.plan_lines(haystack, config, true);
        let mut lines = ChangedLines::new(self, config, plan, true);
        if !self.program.holds_without_terms() {
            return lines.next(haystack, 0).is_some();
        }
        let mut from = 0;
        while from < haystack.len() {
            let end = line_end_from(haystack, from);
            if lines.next(&haystack[..end], from).is_none() {
                return true;
            }
            from = end + 1;
        }
        false
    }

    pub(crate) fn count_matching_lines(&self, haystack: &[u8], config: SearchConfig) -> usize {
        self.count_planned_lines(haystack, config, &self.line_count_plan(haystack, config))
    }

    /// Counts matching lines of `chunk`, a line-aligned part of the haystack `plan` is for.
    pub(crate) fn count_planned_lines(
        &self,
        chunk: &[u8],
        config: SearchConfig,
        plan: &BooleanLinePlan,
    ) -> usize {
        let mut lines = ChangedLines::new(self, config, *plan, false);
        let mut changed = 0;
        let mut from = 0;
        while let Some(line) = lines.next(chunk, from) {
            changed += 1;
            from = line.end + 1;
        }
        if self.program.holds_without_terms() {
            count_lines(chunk) - changed
        } else {
            changed
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terms_share_bytes_when_one_holds_or_continues_another() {
        let shares = |terms: &[&str]| {
            terms_share_bytes(
                &terms
                    .iter()
                    .map(|term| term.as_bytes().to_vec())
                    .collect::<Vec<_>>(),
            )
        };

        assert!(shares(&["cat", "category"]));
        assert!(shares(&["category", "cat"]));
        // The end of one term starts the other, in either order of the two.
        assert!(shares(&["status", "user", "error"]));
        assert!(shares(&["error", "status", "user"]));
        assert!(!shares(&["error", "status=500"]));
        assert!(!shares(&["cat"]));
        assert!(!shares(&[]));
    }

    #[test]
    fn windows_are_whole_lines_that_cover_a_haystack() {
        let haystack = "some words of a line\n\n".repeat(60_000).into_bytes();
        for may_stop in [false, true] {
            let mut windows = Windows::new(may_stop);
            let mut from = 0;
            while let Some(window) = windows.next(&haystack) {
                assert_eq!(window.start, from);
                assert!(window.end == haystack.len() || haystack[window.end] == b'\n');
                from = window.end + 1;
            }
            assert!(from >= haystack.len());
        }
    }
}
