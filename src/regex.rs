//! Regular expressions, matched within lines as grep matches them.

mod folded;
mod literals;

use std::ops::Range;
use std::panic::{RefUnwindSafe, UnwindSafe};
#[cfg(feature = "cli")]
use std::sync::OnceLock;

use memchr::{memchr2, memrchr};
use regex_automata::hybrid::dfa::{self, DFA};
use regex_automata::meta::{self, Cache, Regex};
use regex_automata::nfa::thompson::pikevm::{self, PikeVM};
use regex_automata::nfa::thompson::{self, WhichCaptures};
use regex_automata::util::iter::Searcher as Matches;
use regex_automata::util::pool::Pool;
#[cfg(feature = "cli")]
use regex_automata::util::{captures::Captures, interpolate, pool::PoolGuard};
use regex_automata::{Anchored, Input, MatchKind};
use regex_syntax::ParserBuilder;
use regex_syntax::hir::{
    Class, ClassBytes, ClassBytesRange, ClassUnicode, ClassUnicodeRange, Hir, HirKind, Look,
};

use self::folded::FoldedLiterals;
use self::literals::Literals;
use crate::candidate_lines::{CandidateLines, MIN_TEXT_LEN};
use crate::matcher::terminated_line_content_end;
use crate::{CaseMode, Match, SearchConfig, SearchError, line_end_from};

/// Memory a compiled pattern set may take, the limit ripgrep defaults to.
const SIZE_LIMIT: usize = 100 << 20;
/// Memory that the lazily built automata of all threads may take before they start over, unless
/// that leaves a thread less than [`MIN_CACHE_CAPACITY`].
const TOTAL_CACHE_CAPACITY: usize = 1 << 30;
const MIN_CACHE_CAPACITY: usize = 64 << 20;

/// Memory one thread's automaton may take.
fn cache_capacity() -> usize {
    MIN_CACHE_CAPACITY.max(TOTAL_CACHE_CAPACITY / rayon::current_num_threads())
}

/// Most patterns told apart by the automaton that finds them. One that keeps track of a match
/// of each pattern in each state takes memory quadratic in their number.
const MOST_TRACKED_PATTERNS: usize = 16;

/// Shortest line that is skipped faster than an automaton reads it.
const MIN_SKIPPED_LEN: usize = 48;

/// Builds the state one search needs. Each search takes one for its whole text, since threads
/// that share an expression would otherwise wait for each other at every match.
pub(crate) type New<T> = Box<dyn Fn() -> T + Send + Sync + UnwindSafe + RefUnwindSafe>;

/// Finds the matches of regular expressions that lie within single lines.
///
/// `^` and `$` hold at the ends of every line, also before the `\r` of a CRLF line ending. Of
/// matches that start together, the one of the earliest pattern wins.
#[derive(Debug)]
pub(crate) struct RegexEngine(Kind);

#[derive(Debug)]
enum Kind {
    /// Expressions that are literal text to find in any case.
    Folded(Box<FoldedLiterals>),
    Expressions(Box<Expressions>),
}

/// Compiled expressions.
#[derive(Debug)]
struct Expressions {
    regex: Regex,
    caches: Pool<Cache, New<Cache>>,
    /// Every match starts where a line does.
    starts_lines: bool,
    /// Finds the literals of which every match within a line has one.
    candidates: Option<CandidateLines>,
    /// The patterns, if there are too many for `regex` to tell which one matched.
    patterns: Option<Box<Patterns>>,
}

/// Patterns that are searched for as one expression.
#[derive(Debug)]
struct Patterns {
    /// Tells which one a match is of, except next to some text that isn't ASCII.
    dfa: DFA,
    /// Tells it always, but slowly.
    vm: PikeVM,
    caches: Pool<PatternCaches, New<PatternCaches>>,
    #[cfg(feature = "cli")]
    expressions: Vec<Hir>,
    /// Each pattern compiled alone, once its groups are asked for.
    #[cfg(feature = "cli")]
    alone: Vec<OnceLock<Regex>>,
}

/// The state that telling patterns apart needs.
#[derive(Debug)]
struct PatternCaches {
    dfa: dfa::Cache,
    vm: pikevm::Cache,
}

/// Where matches may lie.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reach {
    /// Within single lines.
    Line,
    /// Across lines, and whether `.` matches line ends or else, for `crlf`, leaves out `\r` too.
    #[cfg_attr(not(feature = "cli"), expect(dead_code))]
    Text {
        dot_matches_line_ends: bool,
        crlf: bool,
    },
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
        if let Some(literals) = folded_literals(patterns, config, reach) {
            return Ok(Self(Kind::Folded(Box::new(literals))));
        }
        // Each pattern needs its own parser, as one keeps the flags that a pattern sets.
        let mut parsers = ParserBuilder::new();
        parsers
            .utf8(false)
            .multi_line(true)
            // `for_lines` keeps matches within lines, and `.` is to match a lone `\r`.
            .dot_matches_new_line(match reach {
                Reach::Line => true,
                Reach::Text {
                    dot_matches_line_ends,
                    ..
                } => dot_matches_line_ends,
            })
            .crlf(matches!(reach, Reach::Text { crlf: true, .. }))
            .case_insensitive(config.case_mode() == CaseMode::AsciiInsensitive);
        let expressions = patterns
            .iter()
            .enumerate()
            .map(|(index, pattern)| {
                let invalid = |message| SearchError::InvalidRegex { index, message };
                let pattern =
                    std::str::from_utf8(pattern).map_err(|error| invalid(error.to_string()))?;
                let expression = parsers
                    .build()
                    .parse(pattern)
                    .map_err(|error| invalid(error.to_string()))?;
                if reach == Reach::Line && requires_line_feed(&expression) {
                    return Err(invalid(format!(
                        "`{}` can never match, since matches lie within one line (-U in the \
                         command line lets them span lines)",
                        pattern.escape_debug()
                    )));
                }
                let expression = for_lines(expression, reach == Reach::Line);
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
        Expressions::new(expressions, reach)
            .map(|compiled| Self(Kind::Expressions(Box::new(compiled))))
    }

    /// Finds up to `limit` matches in order.
    pub(crate) fn search(&self, haystack: &[u8], limit: usize) -> Vec<Match> {
        let literals = match &self.0 {
            Kind::Folded(literals) => literals,
            Kind::Expressions(expressions) => return expressions.search(haystack, limit),
        };
        let mut matches = Vec::new();
        if limit > 0 {
            literals.visit(haystack, |found| {
                matches.push(found);
                (matches.len() < limit).then_some(found.end)
            });
        }
        matches
    }

    /// Finds every match in order, across lines too.
    #[cfg(feature = "cli")]
    pub(crate) fn search_text(&self, haystack: &[u8]) -> Vec<Match> {
        match &self.0 {
            Kind::Folded(_) => self.search(haystack, usize::MAX),
            Kind::Expressions(expressions) => expressions.search_text(haystack),
        }
    }

    /// Prepares to fill templates with the capture groups of matches.
    #[cfg(feature = "cli")]
    pub(crate) fn expander(&self) -> Expander<'_> {
        let groups = match &self.0 {
            Kind::Expressions(expressions) => match &expressions.patterns {
                Some(patterns) => Groups::Alone(patterns),
                None => Groups::Tracked {
                    regex: &expressions.regex,
                    cache: expressions.caches.get(),
                    captures: expressions.regex.create_captures(),
                },
            },
            Kind::Folded(_) => Groups::None,
        };
        Expander(groups)
    }

    /// Counts the lines with a match, passing `on_line` an offset in each, in order.
    pub(crate) fn visit_matching_lines(
        &self,
        haystack: &[u8],
        mut on_line: impl FnMut(usize),
    ) -> usize {
        let mut count = 0;
        match &self.0 {
            Kind::Folded(literals) => literals.visit(haystack, |found| {
                on_line(found.start);
                count += 1;
                Some(line_end_from(haystack, found.end) + 1)
            }),
            Kind::Expressions(expressions) => expressions.visit_lines(haystack, |line| {
                on_line(line.start);
                count += 1;
                true
            }),
        }
        count
    }

    /// Whether some line of `haystack` has a match.
    pub(crate) fn contains(&self, haystack: &[u8]) -> bool {
        let mut found = false;
        match &self.0 {
            Kind::Folded(literals) => literals.visit(haystack, |_| {
                found = true;
                None
            }),
            Kind::Expressions(expressions) => expressions.visit_lines(haystack, |_| {
                found = true;
                false
            }),
        }
        found
    }
}

impl Expressions {
    fn new(expressions: Vec<Hir>, reach: Reach) -> Result<Self, SearchError> {
        let candidates = (reach == Reach::Line)
            .then(|| candidate_lines(&expressions))
            .flatten();
        let starts_lines = (expressions.iter()).all(|expression| {
            let first_looks = expression.properties().look_set_prefix();
            first_looks.contains(Look::StartCRLF)
        });
        let is_tracked = expressions.len() <= MOST_TRACKED_PATTERNS;
        let (regex, patterns) = if is_tracked {
            (compile(&expressions, WhichCaptures::All)?, None)
        } else {
            let any = Hir::alternation(expressions.clone());
            let any = compile(&[any], WhichCaptures::Implicit)?;
            (any, Some(Box::new(Patterns::new(expressions)?)))
        };
        Ok(Self {
            caches: caches(&regex),
            regex,
            starts_lines,
            candidates,
            patterns,
        })
    }

    /// Whether a match that ends at `end` takes the `\r` of a CRLF line ending, which isn't
    /// part of the line. A match ending earlier may still be in the line.
    fn takes_line_ending(haystack: &[u8], end: usize) -> bool {
        haystack[..end].ends_with(b"\r") && haystack.get(end) == Some(&b'\n')
    }

    fn matches_within(&self, cache: &mut Cache, haystack: &[u8], line: Range<usize>) -> bool {
        let input = Input::new(haystack).range(line).earliest(true);
        self.regex.search_half_with(cache, &input).is_some()
    }

    /// Passes the content of each line of `haystack` with a match to `visit`, in order, until
    /// it returns false.
    fn visit_lines(&self, haystack: &[u8], mut visit: impl FnMut(Range<usize>) -> bool) {
        let mut cache = self.caches.get();
        let mut from = 0;
        if let Some(candidates) = &self.candidates {
            let matches = |line| self.matches_within(&mut cache, haystack, line);
            let Some(unsearched) = candidates.visit(haystack, matches, &mut visit) else {
                return;
            };
            from = unsearched;
        }
        while from < haystack.len() {
            // No match crosses lines, so the first offset where one ends is in its line.
            let mut search = |input: &Input<'_>| {
                let input = input.clone().earliest(true);
                self.regex.search_half_with(&mut cache, &input)
            };
            let rest = from..haystack.len();
            let end = if self.starts_lines {
                find_at_line_starts(haystack, rest, search)
            } else {
                search(&Input::new(haystack).range(rest))
            };
            let Some(end) = end.map(|end| end.offset()) else {
                return;
            };
            let start = memrchr(b'\n', &haystack[from..end]).map_or(from, |at| from + at + 1);
            if start == haystack.len() {
                return;
            }
            let line_end = line_end_from(haystack, end);
            let line = start..terminated_line_content_end(haystack, start, line_end);
            let has_match = !Self::takes_line_ending(haystack, end)
                || self.matches_within(&mut cache, haystack, line.clone());
            if has_match && !visit(line) {
                return;
            }
            from = line_end + 1;
        }
    }

    fn search(&self, haystack: &[u8], limit: usize) -> Vec<Match> {
        let mut matches = Vec::new();
        if limit == 0 {
            return matches;
        }
        let search_line = |cache: &mut Cache, line, matches: &mut Vec<Match>| {
            self.add_matches(cache, Input::new(haystack).range(line), |found| {
                matches.push(found);
                matches.len() < limit
            });
            matches.len() < limit
        };
        let mut cache = self.caches.get();
        if let Some(candidates) = &self.candidates {
            if haystack.len() >= MIN_TEXT_LEN {
                self.visit_lines(haystack, |line| search_line(&mut cache, line, &mut matches));
                return matches;
            }
            if !candidates.may_be_in(haystack) {
                return matches;
            }
        }

        let mut from = 0;
        while from < haystack.len() && matches.len() < limit {
            // The start of a match that takes a line ending.
            let mut too_long = None;
            self.add_matches(&mut cache, Input::new(haystack).range(from..), |found| {
                if Self::takes_line_ending(haystack, found.end) {
                    too_long = Some(found.start);
                    return false;
                }
                // There is no line after the last line feed.
                if found.start == haystack.len() && haystack.ends_with(b"\n") {
                    return false;
                }
                matches.push(found);
                matches.len() < limit
            });
            let Some(at) = too_long else {
                break;
            };
            // Search its line alone.
            let start = memrchr(b'\n', &haystack[from..at]).map_or(from, |at| from + at + 1);
            let line_end = line_end_from(haystack, at);
            while matches.last().is_some_and(|last| last.start >= start) {
                matches.pop();
            }
            let line = start..terminated_line_content_end(haystack, start, line_end);
            search_line(&mut cache, line, &mut matches);
            from = line_end + 1;
        }
        matches
    }

    /// Passes the matches in `input` to `add`, in order, until it returns false.
    fn add_matches(&self, cache: &mut Cache, input: Input<'_>, mut add: impl FnMut(Match) -> bool) {
        let haystack = input.haystack();
        let mut add = |found: regex_automata::Match| {
            let pattern_index = match &self.patterns {
                Some(patterns) => patterns.index_of(haystack, found.range()),
                None => found.pattern().as_usize(),
            };
            add(Match {
                start: found.start(),
                end: found.end(),
                pattern_index,
            })
        };
        if !self.starts_lines {
            let mut matches = Matches::new(input);
            while let Some(found) =
                matches.advance(|input| Ok(self.regex.search_with(cache, input)))
            {
                if !add(found) {
                    return;
                }
            }
            return;
        }
        let (mut from, end) = (input.start(), input.end());
        while let Some(found) = find_at_line_starts(haystack, from..end, |input| {
            self.regex.search_with(cache, input)
        }) {
            // The match may end with the line end that the next one starts after.
            let last = found.end() - usize::from(!found.is_empty());
            let next = next_line_start(haystack, last..end);
            if !add(found) {
                return;
            }
            let Some(next) = next else {
                return;
            };
            from = next;
        }
    }

    #[cfg(feature = "cli")]
    fn search_text(&self, haystack: &[u8]) -> Vec<Match> {
        let mut matches = Vec::new();
        self.add_matches(&mut self.caches.get(), Input::new(haystack), |found| {
            matches.push(found);
            true
        });
        matches
    }
}

/// Fills templates with the capture groups of matches, keeping what finding the groups needs
/// from one match to the next.
#[cfg(feature = "cli")]
pub(crate) struct Expander<'e>(Groups<'e>);

/// How the capture groups of a match are found.
#[cfg(feature = "cli")]
enum Groups<'e> {
    /// Literals have no groups of their own.
    None,
    Tracked {
        regex: &'e Regex,
        cache: PoolGuard<'e, Cache, New<Cache>>,
        captures: Captures,
    },
    /// By the pattern that the match is of.
    Alone(&'e Patterns),
}

#[cfg(feature = "cli")]
impl Expander<'_> {
    /// Appends `template` to `out`, with `$1` and `$name` as the capture groups of `found`, a
    /// match in the text before `end`.
    pub(crate) fn expand(
        &mut self,
        haystack: &[u8],
        found: &Match,
        end: usize,
        template: &[u8],
        out: &mut Vec<u8>,
    ) {
        let input = (Input::new(haystack).range(found.start..end)).anchored(Anchored::Yes);
        match &mut self.0 {
            Groups::None => {
                let append = |group, out: &mut Vec<u8>| {
                    if group == 0 {
                        out.extend_from_slice(&haystack[found.start..found.end]);
                    }
                };
                interpolate::bytes(template, append, |_| None, out);
            }
            Groups::Tracked {
                regex,
                cache,
                captures,
            } => {
                regex.search_captures_with(cache, &input, captures);
                captures.interpolate_bytes_into(haystack, template, out);
            }
            Groups::Alone(patterns) => {
                let regex = patterns.alone(patterns.index_of(haystack, found.start..end));
                let mut captures = regex.create_captures();
                regex.search_captures(&input, &mut captures);
                captures.interpolate_bytes_into(haystack, template, out);
            }
        }
    }
}

impl Patterns {
    fn new(expressions: Vec<Hir>) -> Result<Self, SearchError> {
        let too_large = |_| SearchError::PatternSetTooLarge;
        // Without groups, the automata take memory linear in the number of patterns.
        let config = thompson::Config::new()
            .utf8(false)
            .which_captures(WhichCaptures::None)
            .nfa_size_limit(Some(SIZE_LIMIT));
        let nfa = (thompson::Compiler::new().configure(config))
            .build_many_from_hir(&expressions)
            .map_err(too_large)?;
        let config = DFA::config()
            .unicode_word_boundary(true)
            .cache_capacity(cache_capacity())
            .skip_cache_capacity_check(true);
        let dfa = (DFA::builder().configure(config).build_from_nfa(nfa.clone()))
            .map_err(|_| SearchError::PatternSetTooLarge)?;
        let vm = PikeVM::new_from_nfa(nfa).map_err(too_large)?;
        let (for_dfa, for_vm) = (dfa.clone(), vm.clone());
        Ok(Self {
            dfa,
            vm,
            caches: Pool::new(Box::new(move || PatternCaches {
                dfa: for_dfa.create_cache(),
                vm: for_vm.create_cache(),
            })),
            #[cfg(feature = "cli")]
            alone: expressions.iter().map(|_| OnceLock::new()).collect(),
            #[cfg(feature = "cli")]
            expressions,
        })
    }

    /// The pattern that `found`, a match of any of them, is of.
    fn index_of(&self, haystack: &[u8], found: Range<usize>) -> usize {
        let input = Input::new(haystack).range(found).anchored(Anchored::Yes);
        let mut caches = self.caches.get();
        let pattern = match self.dfa.try_search_fwd(&mut caches.dfa, &input) {
            Ok(found) => found.map(|found| found.pattern()),
            Err(_) => self.vm.search_slots(&mut caches.vm, &input, &mut []),
        };
        pattern.expect("some pattern has the match").as_usize()
    }

    #[cfg(feature = "cli")]
    fn alone(&self, index: usize) -> &Regex {
        self.alone[index].get_or_init(|| {
            compile(&self.expressions[index..=index], WhichCaptures::All)
                .expect("a pattern compiles alone if it does with others")
        })
    }
}

/// The first match that `search` finds in `range` of `haystack`, given that one is where it
/// starts or where a later line does. Long lines without one are skipped, not searched.
fn find_at_line_starts<T>(
    haystack: &[u8],
    mut range: Range<usize>,
    mut search: impl FnMut(&Input<'_>) -> Option<T>,
) -> Option<T> {
    loop {
        let rest = Input::new(haystack).range(range.clone());
        if let Some(found) = search(&rest.clone().anchored(Anchored::Yes)) {
            return Some(found);
        }
        let next = next_line_start(haystack, range.clone())?;
        if next - range.start < MIN_SKIPPED_LEN {
            return search(&rest);
        }
        range.start = next;
    }
}

/// Where the first line after a line end in `range` starts, for `^`, which a lone carriage
/// return ends a line for too.
fn next_line_start(haystack: &[u8], range: Range<usize>) -> Option<usize> {
    let text = &haystack[range.clone()];
    let line_end = memchr2(b'\r', b'\n', text)?;
    let is_crlf = text[line_end..].starts_with(b"\r\n");
    Some(range.start + line_end + 1 + usize::from(is_crlf))
}

/// What tells the lines that may have a match of `expressions`, if that is quickly found.
fn candidate_lines(expressions: &[Hir]) -> Option<CandidateLines> {
    let with_literals = Literals::required_by(expressions)
        .and_then(|literals| CandidateLines::with_literals(literals.texts, literals.folds));
    with_literals.or_else(|| {
        let shortest = |expression: &Hir| expression.properties().minimum_len();
        let len = expressions.iter().map(shortest).min().flatten()?;
        CandidateLines::longer_than_match(len)
    })
}

/// Texts of which every match of one of `patterns` has one, in lowercase if in any case, if
/// there are such texts.
#[cfg(feature = "cli")]
pub(crate) fn required_texts(patterns: &[String], case_mode: CaseMode) -> Option<Vec<Vec<u8>>> {
    let mut parsers = ParserBuilder::new();
    parsers
        .utf8(false)
        .multi_line(true)
        .case_insensitive(case_mode == CaseMode::AsciiInsensitive);
    let expressions: Vec<Hir> = (patterns.iter())
        .map(|pattern| parsers.build().parse(pattern).ok())
        .collect::<Option<_>>()?;
    Literals::required_by(&expressions).map(|literals| literals.texts)
}

/// Compiles `patterns` as literal text, if all of them are that and are to match in any case
/// within lines. Few are found faster as expressions.
fn folded_literals(
    patterns: &[Vec<u8>],
    config: SearchConfig,
    reach: Reach,
) -> Option<FoldedLiterals> {
    let is_folded = config.case_mode() == CaseMode::AsciiInsensitive;
    let is_few = patterns.len() <= MOST_TRACKED_PATTERNS;
    if !is_folded || is_few || reach != Reach::Line {
        return None;
    }
    let literal = |pattern: &Vec<u8>| {
        let pattern = std::str::from_utf8(pattern).ok()?;
        // Flags may turn case folding off.
        let expression = regex_syntax::parse(pattern).ok()?;
        if pattern.contains("(?") {
            return None;
        }
        match expression.into_kind() {
            HirKind::Literal(literal) => String::from_utf8(literal.0.into_vec()).ok(),
            _ => None,
        }
    };
    let literals: Vec<String> = patterns.iter().map(literal).collect::<Option<_>>()?;
    let literals: Vec<&str> = literals.iter().map(String::as_str).collect();
    FoldedLiterals::new(&literals, config.whole_word())
}

/// Compiles `expressions`, of which earlier ones win.
fn compile(expressions: &[Hir], captures: WhichCaptures) -> Result<Regex, SearchError> {
    let config = meta::Config::new()
        .match_kind(MatchKind::LeftmostFirst)
        .utf8_empty(false)
        .which_captures(captures)
        .nfa_size_limit(Some(SIZE_LIMIT))
        .hybrid_cache_capacity(cache_capacity());
    (Regex::builder().configure(config))
        .build_many_from_hir(expressions)
        .map_err(|_| SearchError::PatternSetTooLarge)
}

pub(crate) fn caches(regex: &Regex) -> Pool<Cache, New<Cache>> {
    let regex = regex.clone();
    Pool::new(Box::new(move || regex.create_cache()))
}

/// `expression` with its line anchors also before the `\r` of a CRLF line ending. For matches
/// `within_lines`, `\A` and `\z` hold at the ends of every line, as each line is searched
/// alone, and nothing matches a line feed.
fn for_lines(expression: Hir, within_lines: bool) -> Hir {
    let looks = expression.properties().look_set();
    if !within_lines && looks.is_empty() {
        return expression;
    }
    let convert = |part| for_lines(part, within_lines);
    match expression.into_kind() {
        HirKind::Look(Look::StartLF) => Hir::look(Look::StartCRLF),
        HirKind::Look(Look::EndLF) => Hir::look(Look::EndCRLF),
        HirKind::Look(Look::Start) if within_lines => Hir::look(Look::StartCRLF),
        HirKind::Look(Look::End) if within_lines => Hir::look(Look::EndCRLF),
        HirKind::Look(look) => Hir::look(look),
        HirKind::Repetition(mut repetition) => {
            repetition.sub = Box::new(convert(*repetition.sub));
            Hir::repetition(repetition)
        }
        HirKind::Capture(mut capture) => {
            capture.sub = Box::new(convert(*capture.sub));
            Hir::capture(capture)
        }
        HirKind::Concat(parts) => Hir::concat(parts.into_iter().map(convert).collect()),
        HirKind::Alternation(branches) => {
            Hir::alternation(branches.into_iter().map(convert).collect())
        }
        HirKind::Empty => Hir::empty(),
        HirKind::Literal(literal) if within_lines && literal.0.contains(&b'\n') => Hir::fail(),
        HirKind::Literal(literal) => Hir::literal(literal.0),
        HirKind::Class(Class::Unicode(mut class)) if within_lines => {
            class.difference(&ClassUnicode::new([ClassUnicodeRange::new('\n', '\n')]));
            Hir::class(Class::Unicode(class))
        }
        HirKind::Class(Class::Bytes(mut class)) if within_lines => {
            class.difference(&ClassBytes::new([ClassBytesRange::new(b'\n', b'\n')]));
            Hir::class(Class::Bytes(class))
        }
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

    fn expressions(engine: &mut RegexEngine) -> &mut Expressions {
        match &mut engine.0 {
            Kind::Expressions(expressions) => expressions,
            Kind::Folded(_) => panic!("the patterns are not only literals"),
        }
    }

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
    fn matches_at_line_starts_are_found_past_every_line_end() {
        let long = "x".repeat(MIN_SKIPPED_LEN);
        let text = format!(
            "ab 1\nab 2 ab 3\r\n{long} ab 4\nab 5\rab 6\n\n ab 7\n{long}\r{long}\r\nab 8\r\r\n\r"
        );
        let text = text.as_bytes();
        let starts = engine(&[r"^\w\w \d"], SearchConfig::default());
        let empty = engine(&["^"], SearchConfig::default());
        let several = engine(&[r"^\w\w \d", "^x", r"^a."], SearchConfig::default());
        let mixed = engine(&[r"^\w\w \d", "ab"], SearchConfig::default());

        let numbers: Vec<&[u8]> = found(&starts, text).iter().map(|found| found.0).collect();
        assert_eq!(numbers, [b"ab 1", b"ab 2", b"ab 5", b"ab 6", b"ab 8"]);
        assert_eq!(starts.visit_matching_lines(text, |_| {}), 4);
        assert!(!starts.contains(format!("{long} ab 1\n{long}").as_bytes()));
        // After the line feeds of CRLF line ends, not between the two.
        let expected = (1..text.len())
            .filter(|&at| text[at - 1] == b'\n' || (text[at - 1] == b'\r' && text[at] != b'\n'));
        let expected: Vec<usize> = [0].into_iter().chain(expected).collect();
        let places: Vec<usize> = (empty.search(text, usize::MAX).iter())
            .map(|found| found.start)
            .filter(|&start| start < text.len())
            .collect();
        assert_eq!(places, expected);
        let indexes: Vec<usize> = found(&several, text).iter().map(|found| found.1).collect();
        assert_eq!(indexes, [0, 0, 1, 0, 0, 1, 1, 0]);
        assert_eq!(found(&mixed, text).len(), 8);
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
            let mut engine = engine(&[pattern], SearchConfig::default());
            let mut starts = Vec::new();
            let mut expected = Vec::new();
            let mut start = 0;
            let mut matching = 0;
            for line in text.split_inclusive('\n') {
                let content = line.lines().next().unwrap_or_default();
                let alone = engine.search(content.as_bytes(), usize::MAX);
                // An empty text has no lines, unlike an empty line within one.
                let blank = content.is_empty() && expressions(&mut engine).regex.is_match("");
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
    fn literals_find_the_lines_that_a_search_without_them_finds() {
        let mut text = String::new();
        for index in 0..6000 {
            let level = ["INFO", "warn", "ERROR", "Error", "tas\u{212a}"][index % 5];
            let rare = if index % 701 == 9 {
                "x=TimeoutException"
            } else {
                "x=1"
            };
            let end = ["\n", "\r\n", "\r\r\n"][index % 3];
            text.push_str(&format!(
                "{index} {level} {rare} took {}ms{end}",
                index % 37
            ));
        }
        for pattern in [
            r"\w+Exception",
            r"^\d+ ERROR .*Exception",
            r"\d+ms$",
            r"\d+ms.",
            r"took 3\dms\s",
            "(?i)error|task",
            r"ERROR|Time\w+",
            r"[^x]* Error [^y]*",
            r"\bwarn\b",
        ] {
            for insensitive in [false, true] {
                let case_mode = if insensitive {
                    CaseMode::AsciiInsensitive
                } else {
                    CaseMode::Sensitive
                };
                let config = SearchConfig::builder().case_mode(case_mode).build();
                let mut engine = engine(&[pattern], config);
                assert!(expressions(&mut engine).candidates.is_some(), "{pattern}");
                let mut plain = self::engine(&[pattern], config);
                expressions(&mut plain).candidates = None;
                let bytes = text.as_bytes();
                let (mut lines, mut plain_lines) = (Vec::new(), Vec::new());

                let count = engine.visit_matching_lines(bytes, |at| lines.push(at));
                plain.visit_matching_lines(bytes, |at| plain_lines.push(at));

                assert_eq!(lines, plain_lines, "{pattern}");
                assert_eq!(count, lines.len());
                assert!(count > 0, "{pattern}");
                let matches = plain.search(bytes, usize::MAX);
                assert_eq!(engine.search(bytes, usize::MAX), matches, "{pattern}");
                assert_eq!(engine.search(bytes, 3), matches[..matches.len().min(3)]);
                let mut each = Vec::new();
                for line in text.split_inclusive('\n') {
                    let start = line.as_ptr() as usize - text.as_ptr() as usize;
                    let content = line.lines().next().unwrap_or_default();
                    let found = plain.search(content.as_bytes(), usize::MAX).into_iter();
                    each.extend(found.map(|found| (start + found.start, start + found.end)));
                }
                let spans: Vec<_> = matches
                    .iter()
                    .map(|found| (found.start, found.end))
                    .collect();
                assert_eq!(spans, each, "{pattern}");
            }
        }
    }

    #[test]
    fn literals_in_any_case_match_as_expressions_do() {
        for whole_word in [false, true] {
            let config = SearchConfig::builder()
                .case_mode(CaseMode::AsciiInsensitive)
                .whole_word(whole_word);
            check_literals_in_any_case(config.build());
        }
    }

    fn check_literals_in_any_case(config: SearchConfig) {
        let text = "Кот и КОТИК\nTask tas\u{212a}!\r\nне кот\n\u{17f}ea SEA\nend\u{e9}Котик, \
                    котикa кот\u{301} Кот Task tas\u{212a}s\n\u{212a}Task кот тест\nend"
            .repeat(1000);
        let mut bytes = text.into_bytes();
        bytes.extend_from_slice(b"sea\xff \xd0sea sea\n\xffta\xe2\x84\xaa task");
        let mut literals = vec!["кот", "котик", "кот тест", "task", "Sea", r"k\!"];
        literals.resize(MOST_TRACKED_PATTERNS + 1, "unused");
        let folded = engine(&literals, config);
        assert!(matches!(folded.0, Kind::Folded(_)));
        // A group keeps the patterns from being literals.
        let grouped: Vec<String> = literals.iter().map(|text| format!("({text})")).collect();
        let grouped: Vec<&str> = grouped.iter().map(String::as_str).collect();
        let expressions = engine(&grouped, config);
        let bytes = &bytes[..];

        assert_eq!(
            folded.search(bytes, usize::MAX),
            expressions.search(bytes, usize::MAX)
        );
        assert_eq!(folded.search(bytes, 7), expressions.search(bytes, 7));
        let lines = |engine: &RegexEngine| {
            let mut lines = Vec::new();
            engine.visit_matching_lines(bytes, |at| lines.push(crate::count_lines(&bytes[..at])));
            lines
        };
        assert_eq!(lines(&folded).len(), lines(&expressions).len());
        assert!(folded.contains(bytes) && !folded.contains(b"none"));
    }

    #[test]
    fn many_patterns_match_as_few_do() {
        let words: Vec<String> = (0..60).map(|index| format!(r"w{index}(\d*)x")).collect();
        let patterns: Vec<&str> = words.iter().map(String::as_str).collect();
        let text = "w7x w59123x\nnone\nw12x w1x w120x\r\n".repeat(20);
        let mut many = engine(&patterns, SearchConfig::default());
        assert!(expressions(&mut many).patterns.is_some());

        let matches = many.search(text.as_bytes(), usize::MAX);

        let indexes: Vec<_> = matches[..5]
            .iter()
            .map(|found| found.pattern_index)
            .collect();
        // Of patterns that match at the same place, the first wins: `w1` and `20` of `w120x`.
        assert_eq!(indexes, [7, 5, 1, 1, 1]);
        assert_eq!(matches.len(), 100);
        let few = [patterns[7], patterns[5], patterns[1]];
        let few = engine(&few, SearchConfig::default()).search(text.as_bytes(), usize::MAX);
        let spans = |matches: &[Match]| -> Vec<_> {
            matches
                .iter()
                .map(|found| (found.start, found.end))
                .collect()
        };
        assert_eq!(spans(&matches), spans(&few));
        #[cfg(feature = "cli")]
        {
            let mut out = Vec::new();
            many.expander().expand(
                text.as_bytes(),
                &matches[1],
                matches[1].end,
                b"<$1>",
                &mut out,
            );
            assert_eq!(out, b"<9123>");
        }
    }

    #[test]
    fn many_patterns_are_told_apart_next_to_any_text() {
        let words: Vec<String> = (10..40).map(|index| format!(r"\bд{index}\b")).collect();
        let patterns: Vec<&str> = words.iter().map(String::as_str).collect();
        let engine = engine(&patterns, SearchConfig::default());

        let found = engine.search("é д12 é\nд39é д20".as_bytes(), usize::MAX);

        let indexes: Vec<_> = found.iter().map(|found| found.pattern_index).collect();
        assert_eq!(indexes, [2, 10]);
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
