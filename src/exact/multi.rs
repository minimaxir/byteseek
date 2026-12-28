use std::sync::OnceLock;

use aho_corasick::{AhoCorasick, Match as AhoMatch, packed};
use grep_regex::RegexMatcher;
use memchr::{memchr, memmem};

use super::{BlockPlan, LiteralScanner, STOP, collect_up_to, count_up_to};
use crate::profiles;
use crate::{
    CaseMode, Match, SearchConfig, SearchError, WholeWords, build_automaton, build_line_matcher,
    fold_ascii_bytes, is_word_boundary,
};

/// Bytes folded per chunk for ASCII-insensitive packed search; chunks extend to a line end.
const FOLDED_CHUNK_LEN: usize = 32 * 1024;

/// Pattern sets above this size bypass the literal regex line matcher.
const LARGE_LINE_MATCHER_PATTERN_COUNT: usize = 128;
/// Long literals bypass the regex line matcher; small sets may use direct finders instead.
const LINE_MATCHER_MAX_PATTERN_LEN: usize = 64;
/// Direct finders are only worthwhile when a long literal set is also small.
const LITERAL_FINDER_MAX_PATTERNS: usize = 16;

#[cfg(any(target_pointer_width = "32", target_pointer_width = "64"))]
const MAX_AUTOMATON_INDEX: usize = i32::MAX as usize - 1;
#[cfg(target_pointer_width = "16")]
const MAX_AUTOMATON_INDEX: usize = isize::MAX as usize - 1;

/// Fewest patterns whose words an automaton finds faster than packed search in text shorter than
/// [`SHORT_TEXT_LEN`]. Many patterns share few starts in packed search, which then stops often.
const MANY_WORDS: usize = 16;
const SHORT_TEXT_LEN: usize = 512;
/// Shortest haystack searched for the start that all patterns share.
const MIN_PREFIXED_LEN: usize = 512;

/// Compares per position at which the block scan costs about as much as packed search's
/// table lookups.
const PACKED_PARITY_COMPARES: usize = 8;
/// Largest average match spacing at which the block scan beats packed search regardless
/// of its compares.
const DENSE_MATCH_SPACING: usize = 32;

#[inline]
fn next_line_start(haystack: &[u8], match_end: usize) -> usize {
    memchr(b'\n', &haystack[match_end..])
        .map_or(haystack.len(), |relative| match_end + relative + 1)
}

#[inline(always)]
fn candidate_match(candidate: AhoMatch) -> Match {
    candidate_match_at(candidate, 0)
}

#[inline(always)]
fn candidate_match_at(candidate: AhoMatch, offset: usize) -> Match {
    Match {
        start: offset + candidate.start(),
        end: offset + candidate.end(),
        pattern_index: candidate.pattern().as_usize(),
    }
}

/// Owned finders for line counting; folded mode preserves byte offsets.
#[derive(Debug, Clone)]
struct LiteralLineSearch {
    finders: Vec<memmem::Finder<'static>>,
    fold_haystack: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct MultiPatternEngine {
    /// Standard-semantics automaton, built on first use when another backend cannot serve the
    /// requested operation.
    standard: OnceLock<AhoCorasick>,
    leftmost_longest: OnceLock<Option<AhoCorasick>>,
    /// Original patterns used by the lazy automata when packed search is unavailable.
    automaton_patterns: Vec<Vec<u8>>,
    /// Leftmost-longest SIMD searcher. When `fold_haystack`, it holds folded patterns and
    /// searches folded line-aligned chunks.
    packed_leftmost_longest: Option<Box<packed::Searcher>>,
    /// The patterns `packed_leftmost_longest` searches for, folded like it when needed.
    packed_patterns: Vec<Vec<u8>>,
    fold_haystack: bool,
    /// Picks the matches of whole-word search, unless they may overlap.
    words: Option<WholeWords>,
    /// Block scanner over `packed_patterns` for small sets; folds without copying.
    scanner: Option<LiteralScanner>,
    /// Finds patterns that all start alike by their shared start.
    prefixed: Option<PrefixedPatterns>,
    config: SearchConfig,
    /// Literal line matcher for line counting without a packed searcher.
    line_matcher: Option<RegexMatcher>,
    /// Sensitive automaton over folded patterns for insensitive line-count fallbacks.
    folded_line_automaton: Option<AhoCorasick>,
    /// Direct finders for a small set of long, line-local literals.
    literal_line_search: Option<LiteralLineSearch>,
    min_pattern_len: usize,
}

/// Returns whether the standard automaton can be built lazily. If the conservative bound is
/// exceeded, callers build it eagerly to surface the backend's actual error.
fn can_build_standard_lazily(patterns: &[Vec<u8>]) -> Result<bool, SearchError> {
    if patterns.is_empty() {
        return Err(SearchError::EmptyPatternSet);
    }
    if let Some((index, _)) = patterns
        .iter()
        .enumerate()
        .find(|(_, pattern)| pattern.is_empty())
    {
        return Err(SearchError::EmptyPattern { index });
    }
    let total_len = patterns
        .iter()
        .try_fold(0_usize, |total, pattern| total.checked_add(pattern.len()));
    // Bound states times their possible byte transitions and failure-match entries. This keeps
    // lazy automaton construction from panicking on inputs that exceed backend state limits.
    let work = total_len
        .and_then(|total| total.checked_add(1))
        .and_then(|states| states.checked_mul(patterns.len().saturating_add(256)));
    Ok(total_len.is_some_and(|total| total <= MAX_AUTOMATON_INDEX)
        && work.is_some_and(|work| work <= MAX_AUTOMATON_INDEX))
}

fn build_literal_line_search(
    patterns: &[Vec<u8>],
    config: SearchConfig,
    packed: bool,
) -> Option<LiteralLineSearch> {
    if packed
        || config.whole_word()
        || config.overlapping()
        || patterns.len() > LITERAL_FINDER_MAX_PATTERNS
        || !patterns
            .iter()
            .all(|pattern| pattern.len() > LINE_MATCHER_MAX_PATTERN_LEN)
        || patterns.iter().any(|pattern| pattern.contains(&b'\n'))
    {
        return None;
    }

    let fold_haystack = config.case_mode() == CaseMode::AsciiInsensitive;
    let finders = patterns
        .iter()
        .map(|pattern| {
            if fold_haystack {
                let folded = fold_ascii_bytes(pattern);
                memmem::Finder::new(folded.as_slice()).into_owned()
            } else {
                memmem::Finder::new(pattern.as_slice()).into_owned()
            }
        })
        .collect();
    Some(LiteralLineSearch {
        finders,
        fold_haystack,
    })
}

impl MultiPatternEngine {
    pub(crate) fn new(patterns: &[Vec<u8>], config: SearchConfig) -> Result<Self, SearchError> {
        let lazy_standard = can_build_standard_lazily(patterns)?;
        let packed_leftmost_longest = build_packed_searcher(patterns, config);
        let literal_line_search =
            build_literal_line_search(patterns, config, packed_leftmost_longest.is_some());
        let has_newline_patterns = patterns.iter().any(|pattern| pattern.contains(&b'\n'));
        let all_long_patterns = patterns
            .iter()
            .all(|pattern| pattern.len() > LINE_MATCHER_MAX_PATTERN_LEN);
        let use_line_matcher = packed_leftmost_longest.is_none()
            && literal_line_search.is_none()
            && patterns.len() <= LARGE_LINE_MATCHER_PATTERN_COUNT
            && (has_newline_patterns || !all_long_patterns);
        // Defer construction when the bound proves it safe; otherwise build now so `new`
        // returns the backend's actual error instead of rejecting a valid pattern set.
        let standard = if packed_leftmost_longest.is_some() || lazy_standard {
            OnceLock::new()
        } else {
            OnceLock::from(build_automaton(
                patterns,
                config,
                aho_corasick::MatchKind::Standard,
                true,
            )?)
        };
        let (standard, leftmost_longest, line_matcher, automaton_patterns) =
            if packed_leftmost_longest.is_some() {
                (standard, OnceLock::new(), None, Vec::new())
            } else {
                (
                    standard,
                    OnceLock::new(),
                    use_line_matcher
                        .then(|| build_line_matcher(patterns, config))
                        .transpose()?,
                    patterns.to_vec(),
                )
            };
        let folded_line_automaton = if packed_leftmost_longest.is_none()
            && !config.boolean_queries()
            && config.structured_mode().is_none()
            && config.case_mode() == CaseMode::AsciiInsensitive
            && !use_line_matcher
            && literal_line_search.is_none()
            && !has_newline_patterns
        {
            let folded_patterns = patterns
                .iter()
                .map(|pattern| fold_ascii_bytes(pattern))
                .collect::<Vec<_>>();
            Some(build_automaton(
                &folded_patterns,
                SearchConfig::default(),
                aho_corasick::MatchKind::Standard,
                true,
            )?)
        } else {
            None
        };
        let packed_patterns = match (&packed_leftmost_longest, config.case_mode()) {
            (None, _) => Vec::new(),
            (Some(_), CaseMode::Sensitive) => patterns.to_vec(),
            (Some(_), CaseMode::AsciiInsensitive) => patterns
                .iter()
                .map(|pattern| fold_ascii_bytes(pattern))
                .collect(),
        };

        let scanner = packed_leftmost_longest
            .as_ref()
            .and_then(|_| LiteralScanner::new(&packed_patterns, config.case_mode()));

        let words = (config.whole_word() && !config.overlapping())
            .then(|| WholeWords::new(patterns, config.case_mode(), config.earliest_word_wins));

        Ok(Self {
            scanner,
            prefixed: PrefixedPatterns::new(patterns, config),
            words,
            packed_patterns,
            standard,
            leftmost_longest,
            automaton_patterns,
            fold_haystack: packed_leftmost_longest.is_some()
                && config.case_mode() == CaseMode::AsciiInsensitive,
            packed_leftmost_longest,
            config,
            line_matcher,
            folded_line_automaton,
            literal_line_search,
            min_pattern_len: patterns.iter().map(Vec::len).min().unwrap_or(1),
        })
    }

    /// The block scanner and its plan for `haystack`, if it beats packed search. Only for
    /// small sets, long haystacks, and non-overlapping searches without word boundaries.
    #[inline]
    pub(crate) fn block_plan(&self, haystack: &[u8], config: SearchConfig) -> BlockPlan<'_> {
        if config.overlapping() || config.whole_word() {
            return None;
        }
        let scanner = self.scanner.as_ref()?;
        let plan = scanner.plan(haystack)?;
        // Packed search costs little per byte but restarts at every match; the block scan
        // never stops but pays per probe. So it wins with few probes or dense matches.
        (scanner.compares_per_position(&plan) <= PACKED_PARITY_COMPARES
            || plan.is_denser_than(DENSE_MATCH_SPACING))
        .then_some((scanner, plan))
    }

    /// The patterns as automata are built from them.
    fn patterns(&self) -> &[Vec<u8>] {
        // Packed-eligible pattern sets are a few short literals, far below automaton limits,
        // and case folding commutes with ASCII-insensitive automaton construction.
        if self.packed_leftmost_longest.is_some() {
            &self.packed_patterns
        } else {
            &self.automaton_patterns
        }
    }

    #[inline]
    fn standard(&self) -> &AhoCorasick {
        self.standard.get_or_init(|| {
            build_automaton(
                self.patterns(),
                self.config,
                aho_corasick::MatchKind::Standard,
                true,
            )
            .expect("pattern sets always fit a standard automaton")
        })
    }

    #[inline]
    fn leftmost_longest(&self) -> &AhoCorasick {
        self.leftmost_longest
            .get_or_init(|| {
                build_automaton(
                    self.patterns(),
                    self.config,
                    aho_corasick::MatchKind::LeftmostLongest,
                    // It serves patterns that suit packed search only where that is slower,
                    // and so would be a prefilter, which is packed search again.
                    self.packed_leftmost_longest.is_none(),
                )
                .ok()
            })
            .as_ref()
            .unwrap_or_else(|| self.standard())
    }

    pub(crate) fn search(&self, haystack: &[u8], config: SearchConfig, limit: usize) -> Vec<Match> {
        if limit == 0 || haystack.is_empty() {
            return Vec::new();
        }

        if !config.overlapping() && self.words.is_none() {
            let planned = self.block_plan(haystack, config);
            return self.search_non_overlapping(haystack, limit, planned);
        }

        let mut matches = Vec::with_capacity(profiles::multi_initial_capacity(
            haystack.len(),
            self.min_pattern_len,
            limit,
        ));
        if let Some(words) = &self.words {
            self.visit_words(words, haystack, |word| {
                matches.push(word);
                (matches.len() < limit).then_some(word.end)
            });
            return matches;
        }
        self.visit_groups(haystack, |pending| {
            if config.whole_word() {
                pending.retain(|found| is_word_boundary(haystack, found.start, found.end));
            }
            pending.sort_unstable_by_key(|found| (found.start, found.pattern_index));
            matches.extend(pending.iter().copied().take(limit - matches.len()));
            matches.len() < limit
        });
        matches
    }

    pub(crate) fn find_first(&self, haystack: &[u8], config: SearchConfig) -> Option<Match> {
        if haystack.is_empty() {
            return None;
        }
        if let Some(words) = &self.words {
            let mut first = None;
            self.visit_words(words, haystack, |word| {
                first = Some(word);
                None
            });
            return first;
        }

        if !config.whole_word() {
            if !config.overlapping()
                && let Some(searcher) = &self.packed_leftmost_longest
            {
                let mut first = None;
                self.for_each_packed_chunk(haystack, |offset, chunk| {
                    first = searcher
                        .find(chunk)
                        .map(|candidate| candidate_match_at(candidate, offset));
                    first.is_none()
                });
                return first;
            }

            let candidate = if config.overlapping() {
                self.standard().find(haystack)
            } else {
                self.leftmost_longest().find(haystack)
            };

            return candidate.map(candidate_match);
        }

        self.standard()
            .find_overlapping_iter(haystack)
            .map(candidate_match)
            .find(|found| is_word_boundary(haystack, found.start, found.end))
    }

    pub(crate) fn contains(&self, haystack: &[u8], config: SearchConfig) -> bool {
        if let Some(prefixed) = self.prefixed(haystack.len()) {
            let mut found = false;
            prefixed.scan(self.patterns(), haystack, |_| {
                found = true;
                STOP
            });
            return found;
        }
        if !config.whole_word()
            && !config.overlapping()
            && let Some(searcher) = &self.packed_leftmost_longest
        {
            if !self.fold_haystack {
                return searcher.find(haystack).is_some();
            }
            let mut found = false;
            self.for_each_packed_chunk(haystack, |_, chunk| {
                found = searcher.find(chunk).is_some();
                !found
            });
            return found;
        }
        if config.whole_word() || self.packed_leftmost_longest.is_some() {
            self.find_first(haystack, config).is_some()
        } else {
            self.leftmost_longest().is_match(haystack)
        }
    }

    /// Counts up to `limit` leftmost-longest matches, block-scanning with `planned` (from
    /// [`Self::block_plan`]) as far as it goes. Returns `None` for overlapping search.
    pub(crate) fn count_planned(
        &self,
        haystack: &[u8],
        config: SearchConfig,
        limit: usize,
        planned: BlockPlan<'_>,
    ) -> Option<usize> {
        if limit == 0 || haystack.is_empty() {
            return Some(0);
        }
        if config.overlapping() {
            return None;
        }

        let mut count = 0_usize;
        if let Some(words) = &self.words {
            self.visit_words(words, haystack, |word| {
                count += 1;
                (count < limit).then_some(word.end)
            });
            return Some(count);
        }
        let Some(resume) = self.scan_planned(haystack, planned, |matched| {
            count += 1;
            if count == limit { STOP } else { matched.end }
        }) else {
            return Some(count);
        };
        let rest = &haystack[resume..];
        let Some(searcher) = &self.packed_leftmost_longest else {
            let remaining = limit - count;
            return Some(count + count_up_to(self.leftmost_longest().find_iter(rest), remaining));
        };
        // The common sensitive case counts native hits without offsets or a Match visitor.
        if !self.fold_haystack {
            return Some(count + count_up_to(searcher.find_iter(&rest), limit - count));
        }
        self.for_each_packed_chunk(rest, |_, chunk| {
            count += count_up_to(searcher.find_iter(&chunk), limit - count);
            count < limit
        });
        Some(count)
    }

    /// Visits leftmost-longest matches, or whole words, in order until `visit` returns `false`,
    /// block-scanning with `planned` as far as it goes and searching the rest normally.
    #[inline]
    pub(crate) fn visit_planned(
        &self,
        haystack: &[u8],
        planned: BlockPlan<'_>,
        mut visit: impl FnMut(Match) -> bool,
    ) {
        if let Some(words) = &self.words {
            self.visit_words(words, haystack, |word| visit(word).then_some(word.end));
            return;
        }
        let Some(resume) = self.scan_planned(haystack, planned, |matched| {
            if visit(matched) { matched.end } else { STOP }
        }) else {
            return;
        };
        let rest = &haystack[resume..];
        if let Some(searcher) = &self.packed_leftmost_longest {
            self.for_each_packed_chunk(rest, |offset, chunk| {
                searcher
                    .find_iter(&chunk)
                    .all(|candidate| visit(candidate_match_at(candidate, resume + offset)))
            });
            return;
        }

        for candidate in self.leftmost_longest().find_iter(rest) {
            if !visit(candidate_match_at(candidate, resume)) {
                break;
            }
        }
    }

    /// The search for the start that all patterns share, if it suits a haystack of `len` bytes.
    fn prefixed(&self, len: usize) -> Option<&PrefixedPatterns> {
        (self.prefixed.as_ref()).filter(|_| len >= MIN_PREFIXED_LEN)
    }

    /// Scans `haystack` in blocks with `planned`, or else for the start that patterns share,
    /// handing matches to `visit` (which returns the next start or [`STOP`]). Returns where
    /// the other searchers must resume: zero if neither suits, the give-up offset, or `None`
    /// if nothing is left.
    #[inline]
    fn scan_planned(
        &self,
        haystack: &[u8],
        planned: BlockPlan<'_>,
        visit: impl FnMut(Match) -> usize,
    ) -> Option<usize> {
        if let Some((scanner, plan)) = planned {
            return scanner.scan(&plan, haystack, visit);
        }
        let Some(prefixed) = self.prefixed(haystack.len()) else {
            return Some(0);
        };
        prefixed.scan(self.patterns(), haystack, visit);
        None
    }

    /// Whether no pattern occurrence crosses `boundary` or, for whole words, which depend on
    /// the text after them, ends there.
    pub(crate) fn boundary_is_safe(
        &self,
        haystack: &[u8],
        boundary: usize,
        max_pattern_len: usize,
    ) -> bool {
        if boundary == 0 || boundary == haystack.len() {
            return true;
        }

        let whole_word = self.config.whole_word();
        let overlap = max_pattern_len.saturating_sub(usize::from(!whole_word));
        let window_start = boundary.saturating_sub(overlap);
        let window_end = boundary.saturating_add(overlap).min(haystack.len());
        self.standard()
            .find_overlapping_iter(&haystack[window_start..window_end])
            .all(|candidate| {
                let start = window_start + candidate.start();
                let end = window_start + candidate.end();
                start >= boundary || end < boundary + usize::from(!whole_word)
            })
    }

    /// Collects up to `limit` leftmost-longest matches in order, block-scanning with
    /// `planned` as far as it goes.
    pub(crate) fn search_non_overlapping(
        &self,
        haystack: &[u8],
        limit: usize,
        planned: BlockPlan<'_>,
    ) -> Vec<Match> {
        if limit == 0 || haystack.is_empty() {
            return Vec::new();
        }
        let capacity =
            profiles::multi_initial_capacity(haystack.len(), self.min_pattern_len, limit);
        let mut matches = Vec::new();
        if let Some((_, plan)) = &planned {
            // The sampled density sizes the result better than lengths alone can.
            let expected = plan.expected_occurrences(haystack.len());
            let most = haystack.len() / self.min_pattern_len.max(1);
            matches.reserve(expected.min(most).max(capacity).min(limit));
        }
        let Some(resume) = self.scan_planned(haystack, planned, |matched| {
            matches.push(matched);
            if matches.len() == limit {
                STOP
            } else {
                matched.end
            }
        }) else {
            return matches;
        };
        let rest = &haystack[resume..];
        let Some(searcher) = &self.packed_leftmost_longest else {
            let candidates = self.leftmost_longest().find_iter(rest);
            if matches.capacity() == 0 {
                return collect_up_to(candidates.map(candidate_match), capacity, limit);
            }
            extend_up_to(&mut matches, candidates, resume, limit);
            return matches;
        };
        if !self.fold_haystack {
            if matches.capacity() == 0 {
                return collect_up_to(
                    searcher.find_iter(&rest).map(candidate_match),
                    capacity,
                    limit,
                );
            }
            extend_up_to(&mut matches, searcher.find_iter(&rest), resume, limit);
            return matches;
        }
        matches.reserve(capacity.saturating_sub(matches.len()).min(limit));
        self.for_each_packed_chunk(rest, |offset, chunk| {
            extend_up_to(
                &mut matches,
                searcher.find_iter(&chunk),
                resume + offset,
                limit,
            );
            matches.len() < limit
        });
        matches
    }
}

mod anchors;
mod lines;
mod prefix;
mod scan;
#[cfg(test)]
mod tests;

pub(crate) use lines::LineCountPlan;
use prefix::PrefixedPatterns;
use scan::{build_packed_searcher, extend_up_to};
