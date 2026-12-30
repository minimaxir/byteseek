use std::ops::{Range, RangeInclusive};
use std::sync::OnceLock;

use memchr::memchr;
use regex_automata::Input;
use regex_automata::meta::{Cache, Regex};
use regex_automata::util::pool::{Pool, PoolGuard};
use regex_automata::util::syntax;
use smallvec::SmallVec;

use super::expression::Formula;
use super::program::Tally;
use super::{BooleanQueryEngine, MAX_LITERAL_TERMS};
use crate::regex::{New, caches};
use crate::{CaseMode, Match, SearchConfig, Searcher};

/// Most terms looked for at once by a literal search. Larger sets are common enough in text,
/// and slow enough to look for, that one pass over all terms is faster.
const MAX_ANCHOR_TERMS: usize = 32;
/// Most bytes in the terms of an anchor, which bounds the size of its matcher.
const MAX_ANCHOR_BYTES: usize = 4 * 1024;
/// Most alternative anchors weighed against each other.
const MAX_ANCHORS: usize = 8;

/// Fewest bytes for each line with an anchor at which it is not worth looking for a rarer one,
/// nor for all of its occurrences at once.
const RARE_ANCHOR_SPACING: usize = 1024;

/// Haystacks at least this large sample how common each anchor is before choosing one.
pub(super) const SAMPLED_HAYSTACK_LEN: usize = 64 * 1024;
/// The first haystack at least this large is sampled for smaller ones too, for which sampling
/// each would take longer than it saves.
const FIRST_SAMPLED_LEN: usize = 8 * 1024;
/// Shortest haystack in which windows are searched in blocks, which common terms don't slow.
const MIN_WINDOWED_LEN: usize = 32 * 1024;
/// Fewest and most windows sampled from a haystack.
const SAMPLE_WINDOWS: RangeInclusive<usize> = 4..=32;
const SAMPLE_WINDOW_LEN: usize = 2 * 1024;
/// Bytes of haystack for each byte that sampling more than the fewest windows looks at.
const BYTES_PER_SAMPLED: usize = 64;

/// Haystacks shorter than this are searched for one term in any case without the matcher, which
/// starts slower but passes over text faster.
const SHORT_HAYSTACK_LEN: usize = 1024;

/// Terms of which every line that differs from a line without terms has one. Looking for
/// them skips all other lines.
#[derive(Debug)]
pub(super) struct Anchor {
    terms: Vec<usize>,
    /// Finds the lines with any of several terms.
    matcher: OnceLock<AnchorMatcher>,
    /// Finds the lines with any of a few terms in blocks.
    literals: OnceLock<Box<Searcher>>,
}

impl Anchor {
    /// Whether the anchor is one term that its own search passes over any text for fast.
    #[inline]
    fn finds_directly(&self, config: SearchConfig) -> bool {
        self.terms.len() == 1 && config.case_mode() == CaseMode::Sensitive
    }

    /// Whether the anchor is a few terms whose occurrences in `text` are found in blocks, and
    /// `text` has lines short enough for that not to pass over much of one it settled.
    #[inline]
    fn is_block_scanned(&self, text: &[u8], config: SearchConfig) -> bool {
        self.terms.len() <= MAX_LITERAL_TERMS
            && !config.whole_word()
            && !config.overlapping()
            && (text.get(..MIN_WINDOWED_LEN)).is_some_and(|start| memchr(b'\n', start).is_some())
    }
}

#[derive(Debug)]
struct AnchorMatcher {
    regex: Regex,
    /// Each pass over a text takes one cache, since taking one for each search would have
    /// threads wait for each other.
    caches: Pool<Cache, New<Cache>>,
}

pub(super) type AnchorCache<'e> = PoolGuard<'e, Cache, New<Cache>>;

/// How to find lines in a haystack and in its line-aligned chunks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BooleanLinePlan {
    /// Look for this anchor, and evaluate the lines with it.
    Anchor(usize),
    /// Do so too, but search windows of whole lines for the few terms of the anchor.
    AnchorWindows(usize),
    /// Search windows of whole lines for all of a few terms, literally.
    Windows,
    /// Pass over all terms with the automaton.
    Scan,
}

/// Finds the anchors of queries, likely rarest first, for the lines on which some query holds
/// if `outcome`, or those on which none does otherwise.
pub(super) fn anchors(formulas: &[Formula], outcome: bool, terms: &[Vec<u8>]) -> Vec<Anchor> {
    // Each byte makes a term some eight times rarer.
    let weight = |set: &Vec<usize>| {
        set.iter().fold(0_u64, |sum, &term| {
            sum.saturating_add(u64::MAX >> (3 * terms[term].len()).min(63))
        })
    };
    let prune = |sets: &mut Vec<Vec<usize>>| {
        for set in &mut *sets {
            set.sort_unstable();
            set.dedup();
        }
        sets.retain(|set| {
            set.len() <= MAX_ANCHOR_TERMS
                && set.iter().map(|&term| terms[term].len()).sum::<usize>() <= MAX_ANCHOR_BYTES
        });
        sets.sort_by_cached_key(|set| (weight(set), set.clone()));
        sets.dedup();
        sets.truncate(MAX_ANCHORS);
    };
    Formula::group_needs(false, formulas, outcome, &prune)
        .into_iter()
        .map(|terms| Anchor {
            terms,
            matcher: OnceLock::new(),
            literals: OnceLock::new(),
        })
        .collect()
}

impl BooleanQueryEngine {
    /// Plans finding lines in `haystack` for reuse on its chunks.
    #[inline]
    pub(crate) fn line_count_plan(&self, haystack: &[u8], config: SearchConfig) -> BooleanLinePlan {
        self.plan_lines(haystack, config, false)
    }

    /// Plans finding lines in `haystack`, or only the first few if the search `may_stop` early.
    #[inline]
    pub(super) fn plan_lines(
        &self,
        haystack: &[u8],
        config: SearchConfig,
        may_stop: bool,
    ) -> BooleanLinePlan {
        let is_sampled = self.anchors.len() > 1
            && if haystack.len() >= SAMPLED_HAYSTACK_LEN {
                !may_stop
            } else {
                haystack.len() >= FIRST_SAMPLED_LEN && self.usual_anchor.get().is_none()
            };
        if is_sampled {
            return self.plan_from_samples(&self.sample_windows(haystack), haystack, config);
        }
        let anchor = self.usual_anchor.get().copied().unwrap_or(0);
        // Most lines without terms match, so the others are likely to be common.
        let is_common = self.program.holds_without_terms()
            && self.searches_literals()
            && (haystack.len() >= MIN_WINDOWED_LEN
                || !(self.anchors.get(anchor)).is_some_and(|it| it.finds_directly(config)));
        if is_common || self.anchors.is_empty() {
            self.plan_without_anchor()
        } else if may_stop {
            BooleanLinePlan::Anchor(anchor)
        } else {
            self.plan_with_anchor(anchor, haystack, config)
        }
    }

    /// Plans to look for anchor number `index` in `haystack`.
    fn plan_with_anchor(
        &self,
        index: usize,
        haystack: &[u8],
        config: SearchConfig,
    ) -> BooleanLinePlan {
        let anchor = &self.anchors[index];
        if !anchor.finds_directly(config) && anchor.is_block_scanned(haystack, config) {
            BooleanLinePlan::AnchorWindows(index)
        } else {
            BooleanLinePlan::Anchor(index)
        }
    }

    fn plan_without_anchor(&self) -> BooleanLinePlan {
        if self.searches_literals() {
            BooleanLinePlan::Windows
        } else {
            BooleanLinePlan::Scan
        }
    }

    /// Plans to look in `haystack` for the anchor that is rarest in `samples` of it, unless even
    /// that is common.
    fn plan_from_samples(
        &self,
        samples: &[&[u8]],
        haystack: &[u8],
        config: SearchConfig,
    ) -> BooleanLinePlan {
        let sampled_bytes = samples.iter().map(|sample| sample.len()).sum::<usize>();
        let lines_with = |&term: &usize| {
            let checker = self.checker(term);
            (samples.iter())
                .map(|sample| checker.count_matching_lines(sample, config))
                .sum::<usize>()
        };
        let rarest = (self.anchors.iter())
            .map(|anchor| anchor.terms.iter().map(lines_with).sum::<usize>())
            .enumerate()
            .min_by_key(|&(_, lines)| lines);
        let Some((anchor, lines)) = rarest else {
            return self.plan_without_anchor();
        };
        self.usual_anchor.get_or_init(|| anchor);
        if lines * self.min_anchor_spacing(anchor, haystack.len()) <= sampled_bytes {
            self.plan_with_anchor(anchor, haystack, config)
        } else {
            self.plan_without_anchor()
        }
    }

    /// Plans anew if lines have the anchor of `plan` as often as once in `spacing` bytes and
    /// something else may be faster. `ahead` is text to come.
    pub(super) fn review_plan(
        &self,
        plan: BooleanLinePlan,
        spacing: usize,
        ahead: &[u8],
        config: SearchConfig,
    ) -> BooleanLinePlan {
        let (BooleanLinePlan::Anchor(anchor) | BooleanLinePlan::AnchorWindows(anchor)) = plan
        else {
            return plan;
        };
        let is_unsampled = self.anchors.len() > 1 && self.usual_anchor.get().is_none();
        if is_unsampled && spacing < RARE_ANCHOR_SPACING {
            let sample = &ahead[..ahead.len().min(SAMPLE_WINDOW_LEN)];
            self.plan_from_samples(&[sample], ahead, config)
        } else if spacing < self.min_anchor_spacing(anchor, ahead.len()) {
            self.plan_without_anchor()
        } else if spacing < RARE_ANCHOR_SPACING
            && self.anchors[anchor].is_block_scanned(ahead, config)
        {
            BooleanLinePlan::AnchorWindows(anchor)
        } else {
            plan
        }
    }

    /// Fewest bytes for each line with an anchor at which looking for it in `len` bytes is
    /// faster than looking for all terms.
    fn min_anchor_spacing(&self, anchor: usize, len: usize) -> usize {
        match (self.searches_literals(), self.anchors[anchor].terms.len()) {
            (false, _) => 96,
            (true, 1) => 0,
            // Starting the matcher of several terms again after each line takes longer.
            (true, _) if len >= MIN_WINDOWED_LEN => 256,
            (true, _) => 0,
        }
    }

    /// The offset in `haystack`, which starts a line, of a byte of the first line with a term
    /// of `anchor`, or past its last, with the term if it is known to be there. `cache` keeps
    /// memory for the next search for the same anchor.
    #[inline]
    pub(super) fn find_anchor<'e>(
        &'e self,
        anchor: usize,
        haystack: &[u8],
        config: SearchConfig,
        cache: &mut Option<AnchorCache<'e>>,
    ) -> Option<(usize, Option<usize>)> {
        let anchor = &self.anchors[anchor];
        if let [term] = anchor.terms[..]
            && (anchor.finds_directly(config) || haystack.len() < SHORT_HAYSTACK_LEN)
        {
            // An overlapping search would be slower to find the same first occurrence.
            let config = SearchConfig {
                overlapping: false,
                ..config
            };
            let found = self.checker(term).find_first(haystack, config)?;
            return Some((found.start, Some(term)));
        }
        let matcher = anchor
            .matcher
            .get_or_init(|| self.build_matcher(&anchor.terms, config.case_mode()));
        let cache = cache.get_or_insert_with(|| matcher.caches.get());
        let input = Input::new(haystack).earliest(true);
        let found = matcher.regex.search_half_with(cache, &input);
        found.map(|found| (found.offset(), None))
    }

    /// Compiles a matcher of any of the terms numbered `terms`.
    fn build_matcher(&self, terms: &[usize], case_mode: CaseMode) -> AnchorMatcher {
        // Terms are UTF-8 themselves, but only their ASCII letters match in either case.
        let text = |&term: &usize| {
            let text = std::str::from_utf8(&self.terms[term]).expect("folding ASCII keeps UTF-8");
            regex_syntax::escape(text)
        };
        let any_term = terms.iter().map(text).collect::<Vec<_>>().join("|");
        let syntax = syntax::Config::new()
            .case_insensitive(case_mode == CaseMode::AsciiInsensitive)
            .unicode(false)
            .utf8(false);
        let regex = (Regex::builder().syntax(syntax).build(&any_term))
            .expect("a few short literals always compile");
        AnchorMatcher {
            caches: caches(&regex),
            regex,
        }
    }

    /// Replaces `found` with where terms of `anchor`, which has only a few, are in `range` of
    /// `haystack`, which holds whole lines: at least one on each line with any.
    pub(super) fn collect_anchor(
        &self,
        anchor: usize,
        haystack: &[u8],
        range: Range<usize>,
        config: SearchConfig,
        found: &mut Vec<Match>,
    ) {
        let anchor = &self.anchors[anchor];
        let text = &haystack[range.clone()];
        if let [term] = anchor.terms[..] {
            *found = self.checker(term).search(text, config, usize::MAX);
            for found in found {
                found.start += range.start;
                found.end += range.start;
            }
            return;
        }
        found.clear();
        let literals = anchor.literals.get_or_init(|| {
            let terms = anchor.terms.iter().map(|&term| self.terms[term].clone());
            let config = SearchConfig::builder().case_mode(self.case_mode).build();
            let searcher = Searcher::from_bytes(terms.collect(), config);
            Box::new(searcher.expect("a few short literals always compile"))
        });
        literals.line_counter(text).visit_all(text, &mut |at| {
            found.push(Match {
                start: range.start + at,
                end: range.start + at,
                pattern_index: 0,
            });
        });
    }

    /// The term of `anchor` that `text`, from where one was found on, starts with; `None` if it
    /// was found by another byte than its first.
    #[inline]
    pub(super) fn anchor_term_at(&self, anchor: usize, text: &[u8]) -> Option<usize> {
        (self.anchors[anchor].terms.iter().copied()).find(|&term| {
            let term = &self.terms[term];
            (text.get(..term.len())).is_some_and(|start| match self.case_mode {
                CaseMode::Sensitive => start == term,
                CaseMode::AsciiInsensitive => start.eq_ignore_ascii_case(term),
            })
        })
    }

    /// Whether the terms of `line`, of which `found` is known to be there, change its outcome
    /// from that of a line without terms.
    #[inline]
    pub(super) fn line_changes(
        &self,
        line: &[u8],
        found: Option<usize>,
        config: SearchConfig,
        tally: &mut Tally,
    ) -> bool {
        if self.terms.len() > MAX_ANCHOR_TERMS {
            return self.scan_for_changed_line(line, 0, config, tally).is_some();
        }
        let mut is_present = |term| self.checker(term).contains_line_term(line, config);
        let formulas = match found {
            Some(term) => self.formulas_given[term].get_or_init(|| {
                let lengths = self.terms.iter().map(Vec::len).collect::<Vec<_>>();
                let given = |formula: &Formula| formula.given(term, &lengths);
                self.formulas.iter().map(given).collect()
            }),
            None => &self.formulas,
        };
        let holds = (formulas.iter()).any(|formula| formula.holds(&mut is_present));
        holds != self.program.holds_without_terms()
    }

    /// Returns evenly spaced windows of a haystack of at least [`FIRST_SAMPLED_LEN`], more of
    /// them for a larger one, in which looking for all anchors still takes little of the time.
    fn sample_windows<'h>(&self, haystack: &'h [u8]) -> SmallVec<[&'h [u8]; 32]> {
        let terms = (self.anchors.iter())
            .map(|anchor| anchor.terms.len())
            .sum::<usize>();
        let windows = (haystack.len() / (BYTES_PER_SAMPLED * SAMPLE_WINDOW_LEN * terms))
            .clamp(*SAMPLE_WINDOWS.start(), *SAMPLE_WINDOWS.end());
        let last_start = haystack.len() - SAMPLE_WINDOW_LEN;
        (0..windows)
            .map(|window| {
                let start = last_start * window / (windows - 1);
                &haystack[start..start + SAMPLE_WINDOW_LEN]
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engine(query: &str, config: SearchConfig) -> BooleanQueryEngine {
        BooleanQueryEngine::new(&[query.as_bytes().to_vec()], config).expect("the query is valid")
    }

    #[test]
    fn large_haystacks_are_searched_for_their_rarest_anchor() {
        let config = SearchConfig::builder().boolean_queries(true).build();
        // Of terms as long, the first is taken to be as rare.
        let engine = engine("often AND never", config);
        let small = b"often\n".repeat(100);
        let large = b"often\nand other words\n".repeat(10_000);

        assert_eq!(
            engine.line_count_plan(&small, config),
            BooleanLinePlan::Anchor(0)
        );
        assert_eq!(
            engine.line_count_plan(&large, config),
            BooleanLinePlan::Anchor(1)
        );
        // Small ones then follow what a larger one was like.
        assert_eq!(
            engine.line_count_plan(&small, config),
            BooleanLinePlan::Anchor(1)
        );
    }

    #[test]
    fn long_word_lists_have_no_anchor() {
        let config = SearchConfig::builder().boolean_queries(true).build();
        let list = |count: usize| {
            let words = (0..count).map(|word| format!("word{word:03}"));
            words.collect::<Vec<_>>().join(" OR ")
        };

        assert_eq!(
            engine(&list(MAX_ANCHOR_TERMS), config).anchors[0]
                .terms
                .len(),
            MAX_ANCHOR_TERMS
        );
        assert!(
            engine(&list(MAX_ANCHOR_TERMS + 1), config)
                .anchors
                .is_empty()
        );
        // One rare word needed with them is enough.
        let query = format!("rare AND ({})", list(MAX_ANCHOR_TERMS + 1));
        assert_eq!(engine(&query, config).anchors.len(), 1);
    }
}
