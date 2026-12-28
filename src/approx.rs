use std::borrow::Cow;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};

use memchr::{memchr, memchr_iter};
use smallvec::SmallVec;

use crate::chunks::{
    concat_chunks, map_chunks, merge_chunks, release_unused_capacity, reserve_for_other_chunks,
};
use crate::exact::PairSample;
use crate::searcher::line_split_points;
use crate::{
    CaseMode, Match, SearchConfig, SearchError, is_word_boundary, normalize_pattern, profiles,
};

/// One haystack with how it is searched.
struct PrefilterContext<'a> {
    haystack: &'a [u8],
    /// Whether ASCII case is ignored: the patterns are stored lowered, and the passes lower
    /// the haystack bytes they read.
    folds: bool,
    config: SearchConfig,
    line_local: bool,
}

impl<'a> PrefilterContext<'a> {
    /// The context of a search of `haystack` with `config`.
    fn new(haystack: &'a [u8], config: SearchConfig, line_local: bool) -> Self {
        Self {
            haystack,
            folds: ignores_case(config),
            config,
            line_local,
        }
    }
}

/// Whether letters match in either ASCII case under `config`, which the scans of the
/// haystack then allow for themselves rather than reading a lowered copy.
fn ignores_case(config: SearchConfig) -> bool {
    config.case_mode() == CaseMode::AsciiInsensitive
}

/// Approximate (fuzzy) matching engine using Levenshtein edit distance.
///
/// A window within one edit of a pattern contains one of its halves unedited, so the main
/// pass scans for two "mark" bytes of each half and verifies the windows around each hit.
/// Text where marks are dense uses a bit-parallel pass instead, and patterns without halves
/// (too short, or edit distance other than one) are left to [`EditSearch`].
pub(crate) struct ApproximateEngine {
    patterns: Vec<ApproximatePattern>,
    bitap: Option<Box<BitapPrefilter>>,
    /// Default marks, used for haystacks too short to sample.
    marks: MarkPlan,
    /// Number of candidate byte pairs weighed when choosing marks from a sample.
    mark_choices: usize,
    edits: Box<EditSearch>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ApproximateCandidate {
    matched: Match,
    edit_distance: u32,
}

impl ApproximateCandidate {
    #[inline(always)]
    fn new(start: usize, end: usize, pattern_index: usize, edit_distance: u32) -> Self {
        Self {
            matched: Match {
                start,
                end,
                pattern_index,
            },
            edit_distance,
        }
    }

    /// Keeps each start's best candidate from a run sorted by `approximate_candidate_cmp`.
    fn dedup_starts(mut candidates: Vec<Self>) -> Vec<Self> {
        candidates.dedup_by_key(|candidate| candidate.matched.start);
        candidates
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ApproximatePattern {
    bytes: Vec<u8>,
    /// Packed form for fast window comparison; `None` if the pattern is too long.
    packed: Option<PackedPattern>,
    /// Ranges of the pattern's two halves, if its length and edit distance allow them.
    halves: Option<[Range<usize>; 2]>,
}

impl ApproximatePattern {
    fn new(bytes: Vec<u8>, max_edit_distance: u32) -> Self {
        Self {
            packed: PackedPattern::new(&bytes),
            halves: pattern_halves(&bytes, max_edit_distance),
            bytes,
        }
    }
}

/// Plan for counting matching lines without a full search: every pattern half with its
/// marks, all in a single pass group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ApproximateLinePlan {
    halves: Vec<MarkedHalf>,
}

/// Minimum parallel region length for the bit-parallel pass and the mark pass. The mark
/// pass is cheap per byte, so its regions are larger to amortize per-region costs.
const MIN_DENSE_REGION_LEN: usize = 16 * 1024;
const MIN_SPARSE_REGION_LEN: usize = 64 * 1024;
/// Regions per pool thread, so slower threads can take fewer.
const REGIONS_PER_THREAD: usize = 4;
/// Minimum haystack length for parallel search when per-byte work is high (several
/// patterns, or the bit-parallel pass).
const DENSE_PARALLEL_LEN: usize = 64 * 1024;
/// Region length for single-thread pools, where regions only bound candidate list sizes.
const SEQUENTIAL_REGION_LEN: usize = 1024 * 1024;
/// Minimum haystack length sampled to check whether marks are too dense for the mark pass.
const SAMPLED_HAYSTACK_LEN: usize = 16 * 1024;

/// Fewest patterns with halves that [`EditSearch`] finds faster than a pass for every few marks.
const MIN_COUNTED_PATTERNS: usize = 20;
/// The same in haystacks from [`COUNTED_HAYSTACK_LEN`] on, if they have many marks.
const MIN_LONG_COUNTED_PATTERNS: usize = 36;
/// The same if they have few, up to where a sample tells.
const MIN_RARE_COUNTED_PATTERNS: usize = 48;
/// Shortest haystack in which a pass for rare marks pays off with few patterns.
const COUNTED_HAYSTACK_LEN: usize = 768;
/// Shortest haystack that repays a sample of how many marks it has.
const COUNTED_SAMPLE_LEN: usize = 6 * 1024;
/// Bytes per mark stop of each pattern at which a pass for every few marks takes as long.
const COUNTED_STOP_SPACING: usize = 64;
/// Least length of a region of [`EditSearch`] by how much text it reads before.
const MIN_REGION_REACHES: usize = 8;
/// Length of the first part of a haystack searched for a limited number of matches.
const FIRST_LIMITED_LEN: usize = 16 * 1024;

/// Splits a haystack's start positions into consecutive regions of `region_len`, the last
/// one possibly shorter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RegionLayout {
    haystack_len: usize,
    region_len: usize,
}

impl RegionLayout {
    fn count(self) -> usize {
        self.haystack_len.div_ceil(self.region_len)
    }

    fn starts(self, region_index: usize) -> Range<usize> {
        let first_start = region_index * self.region_len;
        first_start..(first_start + self.region_len).min(self.haystack_len)
    }
}

impl ApproximateEngine {
    /// Builds an engine from raw patterns; `config` must set `max_edit_distance`.
    ///
    /// # Errors
    ///
    /// Returns `SearchError::EditDistanceTooLarge` if the distance exceeds `u32::MAX`.
    pub(crate) fn new(patterns: &[Vec<u8>], config: SearchConfig) -> Result<Self, SearchError> {
        let distance = config
            .max_edit_distance()
            .expect("approximate engine requires a configured edit distance");
        let max_edit_distance =
            u32::try_from(distance).map_err(|_| SearchError::EditDistanceTooLarge { distance })?;
        let patterns: Vec<ApproximatePattern> = patterns
            .iter()
            .map(|pattern| {
                let normalized = normalize_pattern(pattern.as_slice(), config.case_mode());
                ApproximatePattern::new(normalized, max_edit_distance)
            })
            .collect();

        let folds = ignores_case(config);
        Ok(Self {
            edits: Box::new(EditSearch::new(&patterns, distance, folds)),
            bitap: BitapPrefilter::build(&patterns, folds),
            marks: MarkPlan::new(&patterns, None),
            mark_choices: MarkPlan::choices(&patterns),
            patterns,
        })
    }

    /// Returns up to `limit` approximate matches in `haystack`, sorted by position.
    pub(crate) fn search(&self, haystack: &[u8], config: SearchConfig, limit: usize) -> Vec<Match> {
        self.search_scoped(haystack, config, limit, false)
    }

    /// Returns whether [`Self::search_line_local`] is available: no pattern has a line feed.
    pub(crate) fn supports_line_local_search(&self) -> bool {
        !(self.patterns.iter()).any(|pattern| pattern.bytes.contains(&b'\n'))
    }

    fn all_have_halves(&self) -> bool {
        self.patterns.iter().all(|pattern| pattern.halves.is_some())
    }

    /// Whether [`EditSearch`] searches `haystack`, rather than the passes for halves.
    fn counts_edits(&self, haystack: &[u8], config: SearchConfig) -> bool {
        if !self.all_have_halves() {
            return true;
        }
        let count = self.patterns.len();
        let is_long = haystack.len() >= COUNTED_HAYSTACK_LEN;
        let fewest = if is_long {
            MIN_LONG_COUNTED_PATTERNS
        } else {
            MIN_COUNTED_PATTERNS
        };
        if count < fewest {
            return false;
        }
        // Marks seldom stop at rare patterns, unlike a search everywhere for the short ones.
        if haystack.len() < SAMPLED_HAYSTACK_LEN {
            let finds_rare = !is_long || count >= MIN_RARE_COUNTED_PATTERNS;
            if finds_rare && self.edits.has_mostly_pieces() {
                return true;
            }
            let has_letters = self.edits.has_letters_of(haystack);
            if !has_letters || haystack.len() < COUNTED_SAMPLE_LEN {
                return has_letters;
            }
        }
        PairSample::new(haystack, ignores_case(config)).is_none_or(|sample| {
            self.marks
                .stops_within(count, COUNTED_STOP_SPACING, &sample)
        })
    }

    /// Searches the whole haystack, admitting only windows within a single line. The result
    /// equals concatenating unlimited per-line searches, since windows never span lines.
    ///
    /// Callers must check [`Self::supports_line_local_search`].
    pub(crate) fn search_line_local(&self, haystack: &[u8], config: SearchConfig) -> Vec<Match> {
        self.search_scoped(haystack, config, usize::MAX, true)
    }

    fn search_scoped(
        &self,
        haystack: &[u8],
        config: SearchConfig,
        limit: usize,
        line_local: bool,
    ) -> Vec<Match> {
        if limit == 0 || haystack.is_empty() || self.edits.lacks_match(haystack) {
            return Vec::new();
        }

        let ctx = PrefilterContext::new(haystack, config, line_local);
        if self.counts_edits(haystack, config) {
            self.search_edits(&ctx, limit)
        } else {
            self.search_halves(&ctx, limit)
        }
    }

    /// Searches by halves, which every pattern must have.
    fn search_halves(&self, ctx: &PrefilterContext<'_>, limit: usize) -> Vec<Match> {
        let (haystack, config) = (ctx.haystack, ctx.config);
        let sampled = haystack.len() >= SAMPLED_HAYSTACK_LEN && !self.marks.groups().is_empty();
        let sample = sampled
            .then(|| PairSample::new(haystack, ctx.folds))
            .flatten();
        // Choosing marks costs a sample scan per candidate pair, which short haystacks don't
        // repay.
        let marks = match &sample {
            Some(sample) if haystack.len() >= self.mark_choices * sample.counted_positions() => {
                Cow::Owned(MarkPlan::new(&self.patterns, Some(sample)))
            }
            Some(_) | None => Cow::Borrowed(&self.marks),
        };
        let marks = marks.as_ref();
        // The bit-parallel pass has fixed cost, while the mark pass costs per mark hit, so
        // text dense in marks goes to the bit-parallel pass.
        let bitap = self.bitap.as_deref().filter(|bitap| {
            sample
                .as_ref()
                .is_some_and(|sample| marks.stops_within(1, bitap.stop_spacing(), sample))
        });
        let regions = self.region_layout(haystack.len(), bitap.is_some());
        let search_region = |region_index: usize| {
            self.search_region(ctx, bitap, marks, regions.starts(region_index))
        };
        let region_count = regions.count();
        if region_count == 1 {
            return select_approximate_matches(search_region(0), config, limit);
        }
        if !profiles::has_parallel_workers() {
            // Lazy iteration lets a limited search stop early.
            return select_approximate_matches(
                (0..region_count).flat_map(search_region),
                config,
                limit,
            );
        }
        if limit != usize::MAX {
            let runs = map_chunks(region_count, search_region);
            return select_approximate_matches(runs.into_iter().flatten(), config, limit);
        }
        if config.overlapping() {
            // Overlapping search selects every candidate, so regions have nothing to stitch.
            return concat_chunks(region_count, None, |region_index| {
                search_region(region_index)
                    .into_iter()
                    .map(|candidate| candidate.matched)
                    .collect()
            });
        }
        let mut matches = Vec::new();
        // Each region selects matches speculatively, as if nothing overlapped from the left.
        // Stitching replays only the picks affected by the previous region's last match.
        let mut last_end = 0;
        merge_chunks(
            region_count,
            |region_index| {
                let candidates = search_region(region_index);
                let speculative =
                    select_approximate_matches(candidates.iter().copied(), config, usize::MAX);
                (candidates, speculative)
            },
            |region_index, (candidates, speculative)| {
                if region_index == 0 {
                    // Only a hint: a replay may pick a few more than the speculative selection.
                    let every_region = speculative.len().saturating_mul(region_count);
                    reserve_for_other_chunks(&mut matches, every_region, None);
                }
                stitch_region_selection(&mut matches, &mut last_end, &candidates, &speculative);
            },
        );
        release_unused_capacity(&mut matches);
        matches
    }

    /// Plans counting matching lines with one mark pass and no full search, using `sample`
    /// (the input or its beginning) to choose marks.
    ///
    /// Returns `None` if lines must be counted by [`Self::count_searched_lines`]: in
    /// whole-word mode, for patterns without halves, or when one pass can't cover the halves
    /// (ambiguous, too many, or marks too dense).
    pub(crate) fn line_count_plan(
        &self,
        sample: &[u8],
        config: SearchConfig,
    ) -> Option<ApproximateLinePlan> {
        if config.whole_word() || self.counts_edits(sample, config) {
            return None;
        }
        let insensitive = ignores_case(config);
        let sample = PairSample::new(sample, insensitive);
        let marks = MarkPlan::new(&self.patterns, sample.as_ref());
        // Dense marks are left to the search only if it has the bit-parallel pass.
        let dense = self
            .bitap
            .as_ref()
            .zip(sample)
            .is_some_and(|(bitap, sample)| marks.stops_within(1, bitap.stop_spacing(), &sample));
        let halves = marks.into_single_group()?;
        (!dense).then_some(ApproximateLinePlan { halves })
    }

    /// Counts the lines with a match of [`Self::search_line_local`] using `plan`, which must
    /// have been made with the same `config` for this input (or one it is whole lines of).
    pub(crate) fn count_planned_lines(
        &self,
        haystack: &[u8],
        config: SearchConfig,
        plan: &ApproximateLinePlan,
    ) -> usize {
        if haystack.is_empty() {
            return 0;
        }
        let folds = ignores_case(config);
        // Cheap per byte, so this uses the mark pass's region sizes.
        let regions = self.region_layout(haystack.len(), false);
        let mut counted = CountedLines::default();
        for region in map_chunks(regions.count(), |region_index| {
            let owned = regions.starts(region_index);
            if folds {
                let text = SearchedText::<true> { bytes: haystack };
                count_marked_lines(text, owned, &self.patterns, &plan.halves)
            } else {
                let text = SearchedText::<false> { bytes: haystack };
                count_marked_lines(text, owned, &self.patterns, &plan.halves)
            }
        }) {
            counted.append(region, haystack);
        }
        counted.count()
    }

    /// Counts the lines with a match of [`Self::search_line_local`] by searching.
    pub(crate) fn count_searched_lines(&self, haystack: &[u8], config: SearchConfig) -> usize {
        let matches = if config.whole_word() {
            Some(self.search_line_local(haystack, config))
        } else {
            (!self.counts_edits(haystack, config)).then(|| {
                let ctx = PrefilterContext::new(haystack, config, true);
                self.search_halves(&ctx, usize::MAX)
            })
        };
        if let Some(matches) = matches {
            return count_matching_lines_from_global_matches(haystack, matches);
        }
        let pieces = self.edits.pieces_for(haystack);
        if pieces.is_some() || self.edits.counts_by_steps() {
            let counts = map_lines(haystack, |_, chunk| {
                self.edits.count_lines(&self.patterns, pieces, chunk)
            });
            return counts.into_iter().sum();
        }
        let regions = self.edit_regions(haystack.len());
        let lasts = map_chunks(regions.count(), |region| {
            (self.edits).matched_lines(&self.patterns, haystack, regions.starts(region))
        });
        let found = lasts.iter().map(Vec::len).sum::<usize>();
        // A line that regions share counts once.
        let mut found_in = lasts.iter().filter(|lasts| !lasts.is_empty());
        let mut last = found_in.next().map(|lasts| lasts[lasts.len() - 1]);
        let shared = found_in.filter(|lasts| {
            let before = last.replace(lasts[lasts.len() - 1]);
            before.is_some_and(|before| memchr(b'\n', &haystack[before..lasts[0]]).is_none())
        });
        found - shared.count()
    }

    /// Splits the starts of a haystack into regions of [`Self::region_len`].
    fn region_layout(&self, haystack_len: usize, bit_parallel: bool) -> RegionLayout {
        RegionLayout {
            haystack_len,
            region_len: self.region_len(haystack_len, bit_parallel),
        }
    }

    /// Returns the region length, at least 1: the whole haystack if it's too small to repay waking the
    /// pool, `SEQUENTIAL_REGION_LEN` for a single-thread pool, or else a multiple of 64 that
    /// gives each thread several regions.
    fn region_len(&self, haystack_len: usize, bit_parallel: bool) -> usize {
        let parallel_len = if bit_parallel || self.patterns.len() > 1 {
            DENSE_PARALLEL_LEN
        } else {
            profiles::PARALLEL_APPROX_THRESHOLD
        };
        if haystack_len < parallel_len {
            return haystack_len.max(1);
        }
        if !profiles::has_parallel_workers() {
            return haystack_len.min(SEQUENTIAL_REGION_LEN);
        }
        let min_region_len = if bit_parallel {
            MIN_DENSE_REGION_LEN
        } else {
            MIN_SPARSE_REGION_LEN
        };
        let region_count = (haystack_len / min_region_len)
            .clamp(1, REGIONS_PER_THREAD * rayon::current_num_threads());
        haystack_len.div_ceil(region_count).next_multiple_of(64)
    }

    /// Returns the candidates starting in `owned`, sorted by `approximate_candidate_cmp`.
    /// With several patterns, only each start's best candidate is kept.
    fn search_region(
        &self,
        ctx: &PrefilterContext<'_>,
        bitap: Option<&BitapPrefilter>,
        marks: &MarkPlan,
        owned: Range<usize>,
    ) -> Vec<ApproximateCandidate> {
        if let Some(bitap) = bitap {
            let mut candidates = bitap.region_windows(ctx, owned);
            if ctx.config.whole_word() {
                candidates
                    .retain(|c| is_word_boundary(ctx.haystack, c.matched.start, c.matched.end));
            }
            sort_nearly_sorted(&mut candidates);
            if self.patterns.len() > 1 {
                candidates.dedup_by_key(|candidate| candidate.matched.start);
            }
            return candidates;
        }
        let region = StartRegion::new(owned, ctx.haystack.len());
        let mut per_pattern = marked_candidates(ctx, &region, &self.patterns, marks);
        if let [candidates] = per_pattern.as_mut_slice() {
            return std::mem::take(candidates);
        }
        let per_pattern = per_pattern
            .into_iter()
            .map(ApproximateCandidate::dedup_starts)
            .collect::<SmallVec<[_; 8]>>();
        merge_sorted_runs(per_pattern.iter().map(Vec::as_slice).collect())
    }

    /// The regions of last bytes that [`EditSearch`] searches a haystack by.
    fn edit_regions(&self, haystack_len: usize) -> RegionLayout {
        // Several patterns or many matches take as long for each byte as a dense pass.
        let is_dense = self.patterns.len() > 1 || self.edits.is_likely();
        let layout = self.region_layout(haystack_len, is_dense);
        // Each region also reads what matches with its first bytes may start with.
        let region_len = layout
            .region_len
            .max(MIN_REGION_REACHES * self.edits.reach());
        RegionLayout {
            region_len: region_len.min(haystack_len.max(1)),
            ..layout
        }
    }

    /// Searches with [`EditSearch`].
    fn search_edits(&self, ctx: &PrefilterContext<'_>, limit: usize) -> Vec<Match> {
        let len = ctx.haystack.len();
        let mut searched = if limit == usize::MAX {
            len
        } else {
            len.min(FIRST_LIMITED_LEN)
        };
        loop {
            let mut candidates = self.edit_candidates(ctx, searched);
            // Later text may have better matches with the starts that they can reach.
            if searched < len {
                let settled = searched.saturating_sub(self.edits.reach());
                candidates.truncate(candidates.partition_point(|c| c.matched.start < settled));
            }
            let matches = if candidates.is_empty() {
                Vec::new()
            } else {
                select_approximate_matches(candidates, ctx.config, limit)
            };
            if matches.len() == limit || searched == len {
                return matches;
            }
            searched = len.min(4 * searched);
        }
    }

    /// The best candidate of [`EditSearch`] for each start in the first `searched` bytes.
    fn edit_candidates(
        &self,
        ctx: &PrefilterContext<'_>,
        searched: usize,
    ) -> Vec<ApproximateCandidate> {
        let (haystack, patterns) = (ctx.haystack, self.patterns.as_slice());
        let whole_word = ctx.config.whole_word();
        let is_match = |candidate: &ApproximateCandidate| {
            let Match { start, end, .. } = candidate.matched;
            !whole_word || is_word_boundary(haystack, start, end)
        };
        let mut candidates = if ctx.line_local
            && let Some(pieces) = self.edits.pieces_for(haystack)
        {
            let runs = map_lines(haystack, |offset, chunk| {
                let moved = |mut candidate: ApproximateCandidate| {
                    candidate.matched.start += offset;
                    candidate.matched.end += offset;
                    candidate
                };
                let is_match = |candidate: &ApproximateCandidate| is_match(&moved(*candidate));
                let found = (self.edits).line_candidates(patterns, pieces, chunk, is_match);
                found.into_iter().map(moved).collect::<Vec<_>>()
            });
            runs.concat()
        } else {
            let regions = self.edit_regions(searched);
            let search_region = |region| {
                let owned = regions.starts(region);
                (self.edits).candidates(patterns, haystack, owned, ctx.line_local, is_match)
            };
            match regions.count() {
                1 => search_region(0),
                count => concat_chunks(count, None, search_region),
            }
        };
        if whole_word {
            candidates.extend(self.empty_candidates(ctx).filter(is_match));
        }
        sort_nearly_sorted(&mut candidates);
        ApproximateCandidate::dedup_starts(candidates)
    }

    /// The matches without any text of patterns that may lack all their bytes, where the text
    /// or, if matches are in lines, one that is not empty starts. Elsewhere, and unless words
    /// must be whole, a byte in place of the pattern's makes a better match.
    fn empty_candidates(
        &self,
        ctx: &PrefilterContext<'_>,
    ) -> impl Iterator<Item = ApproximateCandidate> {
        let edits = ctx.config.max_edit_distance().unwrap_or(0);
        let lens = self.patterns.iter().map(|pattern| pattern.bytes.len());
        let shortest = lens.enumerate().min_by_key(|&(_, len)| len);
        let shortest = shortest.filter(|&(_, len)| len <= edits);
        let lines = shortest.into_iter().flat_map(move |shortest| {
            let feeds = memchr_iter(b'\n', ctx.haystack).filter(|_| ctx.line_local);
            let starts = std::iter::once(0).chain(feeds.map(|feed| feed + 1));
            starts.map(move |start| (start, shortest))
        });
        lines.filter_map(move |(start, (index, len))| {
            let is_empty = start == ctx.haystack.len()
                || ctx.line_local
                    && matches!(ctx.haystack[start..], [b'\n', ..] | [b'\r', b'\n', ..]);
            let edits = u32::try_from(len).ok()?;
            (!is_empty).then(|| ApproximateCandidate::new(start, start, index, edits))
        })
    }

    /// Returns the first match in `haystack`, if any.
    pub(crate) fn find_first(&self, haystack: &[u8], config: SearchConfig) -> Option<Match> {
        self.search(haystack, config, 1).into_iter().next()
    }

    /// Whether a line of `haystack` has a match, unlike one that spans lines. Callers must check
    /// [`Self::supports_line_local_search`].
    #[cfg(feature = "cli")]
    pub(crate) fn contains_in_lines(&self, haystack: &[u8], config: SearchConfig) -> bool {
        // Most text without a match in a line has none at all, which takes less time to tell.
        (config.whole_word() || self.contains(haystack, config))
            && !self.search_scoped(haystack, config, 1, true).is_empty()
    }

    /// Whether `haystack` has a match.
    pub(crate) fn contains(&self, haystack: &[u8], config: SearchConfig) -> bool {
        if config.whole_word() {
            return self.find_first(haystack, config).is_some();
        }
        let from = match self.edits.quickly_matches(haystack) {
            Ok(is_match) => return is_match,
            Err(from) => from,
        };
        if !self.counts_edits(haystack, config) {
            if let Some(end) = self.edits.likely_part(haystack)
                && (self.edits).match_ends_in(&self.patterns, haystack, from.min(end)..end)
            {
                return true;
            }
            let ctx = PrefilterContext::new(haystack, config, false);
            return !self.search_halves(&ctx, 1).is_empty();
        }
        let regions = self.edit_regions(haystack.len());
        let is_found = AtomicBool::new(false);
        let search = |region: usize| {
            let owned = regions.starts(region);
            let owned = owned.start.max(from).min(owned.end)..owned.end;
            if !is_found.load(Ordering::Relaxed)
                && (self.edits).match_ends_in(&self.patterns, haystack, owned)
            {
                is_found.store(true, Ordering::Relaxed);
            }
        };
        search(0);
        if regions.count() > 1 && !is_found.load(Ordering::Relaxed) {
            map_chunks(regions.count() - 1, |region| search(region + 1));
        }
        is_found.into_inner()
    }
}

/// Counts distinct lines wholly containing at least one of `global_matches` (sorted by start).
pub(crate) fn count_matching_lines_from_global_matches(
    haystack: &[u8],
    global_matches: Vec<Match>,
) -> usize {
    if global_matches.is_empty() {
        return 0;
    }

    let mut count = 0_usize;
    let mut newline_iter = memchr_iter(b'\n', haystack);
    let mut line_end = newline_iter.next().unwrap_or(haystack.len());
    let mut counted_current_line = false;

    for candidate in global_matches {
        while candidate.start >= line_end {
            if line_end == haystack.len() {
                return count;
            }

            line_end = newline_iter.next().unwrap_or(haystack.len());
            counted_current_line = false;
        }

        if candidate.end > line_end || counted_current_line {
            continue;
        }

        count += 1;
        counted_current_line = true;
    }

    count
}

/// Maps chunks of whole lines of `haystack`, given with where they start, on every thread if
/// that pays off.
fn map_lines<R: Send>(haystack: &[u8], map: impl Fn(usize, &[u8]) -> R + Sync) -> Vec<R> {
    let most = REGIONS_PER_THREAD * rayon::current_num_threads();
    let count = if profiles::has_parallel_workers() {
        (haystack.len() / MIN_DENSE_REGION_LEN).clamp(1, most)
    } else {
        1
    };
    let splits = line_split_points(haystack, count);
    map_chunks(splits.len() - 1, |chunk| {
        let start = splits[chunk];
        map(start, &haystack[start..splits[chunk + 1]])
    })
}

mod automaton;
mod candidates;
mod edits;
mod grams;
mod prefilter;
mod rows;
#[cfg(test)]
mod tests;

use edits::EditSearch;

use candidates::{
    CountedLines, MarkPlan, MarkedHalf, PackedPattern, SearchedText, StartRegion,
    count_marked_lines, marked_candidates, merge_sorted_runs, pattern_halves,
    select_approximate_matches, sort_nearly_sorted, stitch_region_selection,
};
use prefilter::BitapPrefilter;
