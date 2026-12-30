mod lines;
mod parallel;
mod paths;
mod stream;
#[cfg(test)]
mod tests;

#[cfg(feature = "cli")]
pub(crate) use lines::{LineVisit, MatchedLine};
pub(crate) use parallel::line_split_points;
pub(crate) use paths::ScannedTextFile;

use rayon::iter::{IndexedParallelIterator, IntoParallelRefIterator, ParallelIterator};
use serde::de::DeserializeOwned;

use crate::approx::ApproximateEngine;
use crate::boolean_query::BooleanQueryEngine;
use crate::exact::{BlockPlan, MultiPatternEngine, PairScanner, SinglePatternEngine};
use crate::regex::{Reach, RegexEngine};
use crate::structured::StructuredEngine;
use crate::{
    CaseMode, Match, SearchConfig, SearchError, StructuredMatch, StructuredMode, effective_limit,
    normalize_pattern,
};

/// High-performance matcher for one or many patterns, literal unless configured otherwise.
///
/// The matcher operates on bytes, so offsets are byte-based rather than char-indexed.
pub struct Searcher {
    /// How to search. Case may be told apart where that makes no difference to the patterns.
    config: SearchConfig,
    given_case_mode: CaseMode,
    pub(crate) pattern_labels: Vec<Box<str>>,
    pattern_count: usize,
    max_pattern_len: usize,
    has_newline_patterns: bool,
    engine: Engine,
    /// Counts matching lines of large inputs for small exact pattern sets.
    line_pairs: Option<PairScanner>,
}

impl std::fmt::Debug for Searcher {
    // Compiled engines hold large automata; the configuration and patterns identify a searcher.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Searcher")
            .field("config", &self.config())
            .field("patterns", &self.pattern_labels)
            .finish_non_exhaustive()
    }
}

enum Engine {
    Single(Box<SinglePatternEngine>),
    Multi(Box<MultiPatternEngine>),
    Approximate(ApproximateEngine),
    Boolean(Box<BooleanQueryEngine>),
    Regex(RegexEngine),
    Structured(Box<StructuredEngine>),
}

impl Searcher {
    /// Compiles one or more patterns into an optimized matcher.
    ///
    /// # Arguments
    ///
    /// * `patterns` - Patterns to search for: literal text unless `config` says otherwise.
    /// * `config` - Matching behavior and result limits.
    ///
    /// # Returns
    ///
    /// A compiled matcher optimized for single-pattern or multi-pattern search.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::EmptyPatternSet`] when `patterns` is empty.
    /// Returns [`SearchError::EmptyPattern`] when any pattern is empty.
    /// Returns [`SearchError::PatternSetTooLarge`] when automaton state count exceeds `u32::MAX`.
    /// Returns [`SearchError::AutomatonBuild`] when the multi-pattern backend fails to compile.
    /// Returns [`SearchError::EditDistanceTooLarge`] when the configured edit distance exceeds
    /// `u32::MAX`.
    /// Returns [`SearchError::BooleanApproximateUnsupported`] or
    /// [`SearchError::StructuredApproximateUnsupported`] when an edit distance is combined
    /// with boolean queries or a structured mode.
    /// Returns [`SearchError::InvalidRegex`] when a regular expression does not compile, and
    /// [`SearchError::RegexUnsupported`] when `config` combines regular expressions with an
    /// option they can't be combined with.
    /// Returns [`SearchError::InvalidBooleanPattern`] when a boolean query does not parse, and
    /// [`SearchError::InvalidStructuredPattern`] when a structured predicate does not.
    pub fn new<I, P>(patterns: I, config: SearchConfig) -> Result<Self, SearchError>
    where
        I: IntoIterator<Item = P>,
        P: AsRef<str>,
    {
        let mut raw_patterns = Vec::new();
        let mut pattern_labels = Vec::new();

        for (index, pattern) in patterns.into_iter().enumerate() {
            let pattern = pattern.as_ref();
            // An empty expression matches on every line; empty text has nothing to find.
            if pattern.is_empty() && !config.regex() {
                return Err(SearchError::EmptyPattern { index });
            }

            raw_patterns.push(pattern.as_bytes().to_vec());
            pattern_labels.push(pattern.to_owned().into_boxed_str());
        }

        if raw_patterns.is_empty() {
            return Err(SearchError::EmptyPatternSet);
        }
        Self::compile(raw_patterns, pattern_labels, config)
    }

    /// Compiles literal patterns that need not be UTF-8, and aren't empty, under `config`.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::new`] for patterns that don't compile.
    pub(crate) fn from_bytes(
        patterns: Vec<Vec<u8>>,
        config: SearchConfig,
    ) -> Result<Self, SearchError> {
        let labels = patterns
            .iter()
            .map(|pattern| String::from_utf8_lossy(pattern).into())
            .collect();
        Self::compile(patterns, labels, config)
    }

    fn compile(
        raw_patterns: Vec<Vec<u8>>,
        pattern_labels: Vec<Box<str>>,
        mut config: SearchConfig,
    ) -> Result<Self, SearchError> {
        let given_case_mode = config.case_mode();
        let is_literal =
            !config.regex() && !config.boolean_queries() && config.structured_mode().is_none();
        let has_letters = || raw_patterns.iter().flatten().any(u8::is_ascii_alphabetic);
        // Only ASCII letters are matched in either case.
        if is_literal && !has_letters() {
            config.case_mode = CaseMode::Sensitive;
        }
        let has_newline_patterns = raw_patterns
            .iter()
            .any(|pattern| pattern.iter().any(|&byte| byte == b'\n' || byte == b'\r'));
        let max_pattern_len = raw_patterns.iter().map(Vec::len).max().unwrap_or(1);

        let engine = if config.regex() {
            let conflicts = [
                (config.structured_mode().is_some(), "a structured mode"),
                (config.boolean_queries(), "boolean queries"),
                (config.max_edit_distance().is_some(), "an edit distance"),
                (config.overlapping(), "overlapping matches"),
            ];
            if let Some(&(_, option)) = conflicts.iter().find(|(set, _)| *set) {
                return Err(SearchError::RegexUnsupported { option });
            }
            Engine::Regex(RegexEngine::new(&raw_patterns, config, Reach::Line)?)
        } else if config.structured_mode().is_some() {
            if config.max_edit_distance().is_some() {
                return Err(SearchError::StructuredApproximateUnsupported);
            }
            Engine::Structured(Box::new(StructuredEngine::new(&raw_patterns, config)?))
        } else if config.boolean_queries() {
            if config.max_edit_distance().is_some() {
                return Err(SearchError::BooleanApproximateUnsupported);
            }
            Engine::Boolean(Box::new(BooleanQueryEngine::new(&raw_patterns, config)?))
        } else if config.max_edit_distance().is_some() {
            Engine::Approximate(ApproximateEngine::new(&raw_patterns, config)?)
        } else if raw_patterns.len() == 1 {
            let normalized_single =
                normalize_pattern(raw_patterns[0].as_slice(), config.case_mode());
            Engine::Single(Box::new(SinglePatternEngine::new(normalized_single)))
        } else {
            Engine::Multi(Box::new(MultiPatternEngine::new(&raw_patterns, config)?))
        };

        // A pair scan follows no pattern across a line end.
        let pair_scannable = !has_newline_patterns;
        let line_pairs = match &engine {
            Engine::Single(single) if pair_scannable => {
                // The insensitive single-pattern count stops on one anchor byte, which is as
                // fast as a pair scan when that byte is rare.
                let rival = (config.case_mode() == CaseMode::AsciiInsensitive)
                    .then(|| single.anchor_byte());
                PairScanner::new(&raw_patterns, config, rival)
            }
            Engine::Multi(_) if pair_scannable => PairScanner::new(&raw_patterns, config, None),
            Engine::Single(_)
            | Engine::Multi(_)
            | Engine::Approximate(_)
            | Engine::Boolean(_)
            | Engine::Regex(_)
            | Engine::Structured(_) => None,
        };

        Ok(Self {
            config,
            given_case_mode,
            pattern_labels,
            pattern_count: raw_patterns.len(),
            max_pattern_len,
            has_newline_patterns,
            engine,
            line_pairs,
        })
    }

    /// Returns the search configuration used by this matcher.
    ///
    /// # Returns
    ///
    /// The configuration the searcher was built with.
    #[must_use]
    pub fn config(&self) -> SearchConfig {
        SearchConfig {
            case_mode: self.given_case_mode,
            ..self.config
        }
    }

    /// Returns the number of compiled patterns.
    ///
    /// # Returns
    ///
    /// How many patterns were supplied to [`Searcher::new`].
    #[must_use]
    pub fn pattern_count(&self) -> usize {
        self.pattern_count
    }

    /// Finds all matches in `haystack` according to the configured semantics.
    ///
    /// # Arguments
    ///
    /// * `haystack` - Input text to scan.
    ///
    /// # Returns
    ///
    /// Matches sorted by discovery order. Offsets are byte-based.
    #[inline]
    #[must_use]
    pub fn find(&self, haystack: &str) -> Vec<Match> {
        self.try_find(haystack).unwrap_or_default()
    }

    /// Finds all matches in `haystack`, returning structured parse errors when relevant.
    ///
    /// # Arguments
    ///
    /// * `haystack` - Input text to scan.
    ///
    /// # Returns
    ///
    /// Matches sorted by discovery order. Offsets are byte-based.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::StructuredParse`] when structured mode is enabled and the input
    /// cannot be parsed as the configured AST format.
    pub fn try_find(&self, haystack: &str) -> Result<Vec<Match>, SearchError> {
        self.try_find_with_limit(haystack, None)
    }

    /// Finds the first match in `haystack`, if one exists.
    ///
    /// # Arguments
    ///
    /// * `haystack` - Input text to scan.
    ///
    /// # Returns
    ///
    /// The earliest accepted match or `None`.
    #[inline]
    #[must_use]
    pub fn find_first(&self, haystack: &str) -> Option<Match> {
        self.try_find_first(haystack).unwrap_or(None)
    }

    /// Finds the first match in `haystack`, returning structured parse errors when relevant.
    ///
    /// # Arguments
    ///
    /// * `haystack` - Input text to scan.
    ///
    /// # Returns
    ///
    /// The earliest accepted match or `None`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::StructuredParse`] when structured mode is enabled and the input
    /// cannot be parsed as the configured AST format.
    #[inline]
    pub fn try_find_first(&self, haystack: &str) -> Result<Option<Match>, SearchError> {
        if self.config.max_matches() == Some(0) {
            return Ok(None);
        }
        match &self.engine {
            Engine::Structured(_) => self
                .try_find_with_limit(haystack, Some(1))
                .map(|matches| matches.into_iter().next()),
            Engine::Single(_)
            | Engine::Multi(_)
            | Engine::Approximate(_)
            | Engine::Boolean(_)
            | Engine::Regex(_) => Ok(self.find_first_in_bytes(haystack.as_bytes())),
        }
    }

    /// Finds the first match in bytes that need not be UTF-8.
    ///
    /// Callers handle a match limit of zero and route structured engines elsewhere.
    #[inline]
    fn find_first_in_bytes(&self, haystack: &[u8]) -> Option<Match> {
        match &self.engine {
            Engine::Single(engine) => engine.find_first(haystack, self.config),
            Engine::Multi(engine) => engine.find_first(haystack, self.config),
            Engine::Approximate(engine) => engine.find_first(haystack, self.config),
            Engine::Boolean(engine) => engine.find_first(haystack, self.config),
            Engine::Regex(engine) => engine.search(haystack, 1).into_iter().next(),
            Engine::Structured(_) => {
                // `debug_assert!` is checked in debug builds only.
                debug_assert!(false, "structured searches dispatch on text");
                None
            }
        }
    }

    /// Whether `haystack` holds a match, under the conditions of [`Self::find_first_in_bytes`].
    #[inline]
    pub(crate) fn contains_in_bytes(&self, haystack: &[u8]) -> bool {
        match &self.engine {
            Engine::Single(engine) => engine.contains(haystack, self.config),
            Engine::Multi(engine) => engine.contains(haystack, self.config),
            Engine::Regex(engine) => engine.contains(haystack),
            Engine::Approximate(engine) => engine.contains(haystack, self.config),
            Engine::Boolean(engine) => engine.contains(haystack, self.config),
            Engine::Structured(_) => self.find_first_in_bytes(haystack).is_some(),
        }
    }

    /// Whether a line of `haystack` has a match. Only fuzzy matches can span lines when patterns
    /// don't.
    #[cfg(feature = "cli")]
    pub(crate) fn contains_in_lines(&self, haystack: &str) -> bool {
        match &self.engine {
            Engine::Approximate(engine) if engine.supports_line_local_search() => {
                engine.contains_in_lines(haystack.as_bytes(), self.config)
            }
            Engine::Approximate(_) => !self.find_lines(haystack).is_empty(),
            Engine::Single(_)
            | Engine::Multi(_)
            | Engine::Boolean(_)
            | Engine::Regex(_)
            | Engine::Structured(_) => self.contains(haystack),
        }
    }

    /// Counts the matches in the lines of `haystack`, like [`Self::contains_in_lines`].
    #[cfg(feature = "cli")]
    pub(crate) fn count_in_lines(&self, haystack: &str) -> usize {
        if !matches!(self.engine, Engine::Approximate(_)) {
            return self.count(haystack);
        }
        let lines = self.find_lines(haystack);
        lines.iter().map(|line| line.matches.len()).sum()
    }

    /// Counts matches in bytes when raw-byte matching is equivalent to text matching.
    #[cfg(feature = "cli")]
    pub(crate) fn count_in_bytes(&self, haystack: &[u8]) -> usize {
        let limit = effective_limit(self.config.max_matches(), None);
        if let Some(count) = self.count_exact(haystack, limit) {
            return count;
        }
        self.find_bytes_with_limit(haystack, None).len()
    }

    /// Returns true if at least one match exists in `haystack`.
    ///
    /// # Arguments
    ///
    /// * `haystack` - Input text to scan.
    ///
    /// # Returns
    ///
    /// Whether any accepted match exists.
    #[inline]
    #[must_use]
    pub fn contains(&self, haystack: &str) -> bool {
        self.try_contains(haystack).unwrap_or(false)
    }

    /// Returns true if at least one match exists in `haystack`.
    ///
    /// # Arguments
    ///
    /// * `haystack` - Input text to scan.
    ///
    /// # Returns
    ///
    /// Whether any accepted match exists.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::StructuredParse`] when structured mode is enabled and the input
    /// cannot be parsed as the configured AST format.
    #[inline]
    pub fn try_contains(&self, haystack: &str) -> Result<bool, SearchError> {
        if self.config.max_matches() == Some(0) {
            return Ok(false);
        }
        match &self.engine {
            Engine::Structured(_) => self.try_find_first(haystack).map(|found| found.is_some()),
            Engine::Single(_)
            | Engine::Multi(_)
            | Engine::Approximate(_)
            | Engine::Boolean(_)
            | Engine::Regex(_) => Ok(self.contains_in_bytes(haystack.as_bytes())),
        }
    }

    /// Counts matches in `haystack` while honoring configured limits.
    ///
    /// # Arguments
    ///
    /// * `haystack` - Input text to scan.
    ///
    /// # Returns
    ///
    /// Number of emitted matches.
    #[must_use]
    pub fn count(&self, haystack: &str) -> usize {
        self.try_count(haystack).unwrap_or_default()
    }

    /// Counts matches while preserving structured parsing errors.
    ///
    /// # Arguments
    ///
    /// * `haystack` - Input text to scan.
    ///
    /// # Returns
    ///
    /// Number of emitted matches.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::StructuredParse`] when structured mode is enabled and the input
    /// cannot be parsed as the configured format. Predicate errors are also propagated when strict
    /// structured predicate handling is enabled.
    pub fn try_count(&self, haystack: &str) -> Result<usize, SearchError> {
        let limit = effective_limit(self.config.max_matches(), None);
        if let Some(count) = self.count_exact(haystack.as_bytes(), limit) {
            return Ok(count);
        }

        self.try_find_with_limit(haystack, None)
            .map(|matches| matches.len())
    }

    /// Finds structured matches with jq-like path metadata.
    ///
    /// # Arguments
    ///
    /// * `haystack` - Structured input text to parse and search.
    ///
    /// # Returns
    ///
    /// Matches with their jq-like paths, in document order.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::StructuredModeDisabled`] if the searcher was built without a
    /// structured mode. Returns [`SearchError::StructuredParse`] when parsing fails.
    pub fn find_structured<'a>(
        &self,
        haystack: &'a str,
    ) -> Result<Vec<StructuredMatch<'a>>, SearchError> {
        match &self.engine {
            Engine::Structured(engine) => engine.search(
                haystack,
                self.config,
                effective_limit(self.config.max_matches(), None),
            ),
            Engine::Single(_)
            | Engine::Multi(_)
            | Engine::Approximate(_)
            | Engine::Boolean(_)
            | Engine::Regex(_) => Err(SearchError::StructuredModeDisabled),
        }
    }

    /// Reads the values that the structured patterns match in `text`.
    ///
    /// Documents of about 1 MiB and more are searched on several threads. For smaller ones,
    /// deserializing the whole document into a type that names only the needed fields is
    /// often faster. TOML dates and times are read as RFC 3339 text. YAML numbers and booleans
    /// also deserialize into a `String`, as written: `3.10` stays `"3.10"`. YAML aliases are
    /// copied within the document's expansion limit; integers outside `i128`/`u128` are errors.
    ///
    /// # Arguments
    ///
    /// * `text` - JSON, YAML, or TOML document, or JSON Lines to search
    ///
    /// # Returns
    ///
    /// The values in the order of [`Self::try_find`], up to the configured match limit
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::StructuredModeDisabled`] without a structured mode, and
    /// [`SearchError::StructuredParse`] for invalid documents, values in an unsupported format,
    /// and the first value that doesn't deserialize into `T`.
    ///
    /// # Examples
    ///
    /// ```
    /// use byteseek::{SearchConfig, Searcher, StructuredMode};
    ///
    /// let config = SearchConfig::builder()
    ///     .structured_mode(Some(StructuredMode::Json))
    ///     .build();
    /// let searcher = Searcher::new(["$.users[*].name"], config)?;
    /// let text = r#"{"users": [{"id": 1, "name": "Ada"}, {"id": 2, "name": "Lin"}]}"#;
    ///
    /// let names: Vec<String> = searcher.find_structured_values(text)?;
    /// assert_eq!(names, ["Ada", "Lin"]);
    /// # Ok::<(), byteseek::SearchError>(())
    /// ```
    pub fn find_structured_values<T>(&self, text: &str) -> Result<Vec<T>, SearchError>
    where
        T: DeserializeOwned + Send,
    {
        let mode = self
            .config
            .structured_mode()
            .ok_or(SearchError::StructuredModeDisabled)?;
        let parse_error = |message| SearchError::StructuredParse { mode, message };
        match mode {
            StructuredMode::Json => {}
            StructuredMode::Toml => return self.find_toml_values(text),
            StructuredMode::Yaml => return self.find_yaml_values(text),
        }

        let matches = self.find_checked_json(text)?;
        let read = |&Match { start, end, .. }: &Match| {
            serde_json::from_str(&text[start..end]).map_err(|error| {
                parse_error(format!(
                    "can't read the value at bytes {start}..{end}: {error}"
                ))
            })
        };
        let cost: usize = matches
            .iter()
            .map(|matched| VALUE_COST + matched.end - matched.start)
            .sum();
        let tasks = cost / VALUES_TASK_COST;
        // On an error, reading in order finds the first one.
        if tasks > 1
            && let Ok(values) = matches
                .par_iter()
                .with_min_len(matches.len().div_ceil(tasks))
                .map(read)
                .collect::<Result<_, _>>()
        {
            return Ok(values);
        }
        matches.iter().map(read).collect()
    }

    fn find_toml_values<T>(&self, text: &str) -> Result<Vec<T>, SearchError>
    where
        T: DeserializeOwned,
    {
        let Engine::Structured(engine) = &self.engine else {
            return Err(SearchError::StructuredModeDisabled);
        };
        let config = self.config();
        let limit = effective_limit(config.max_matches(), None);
        crate::structured::read_toml_values(engine, text, config, limit)
    }

    fn find_yaml_values<T>(&self, text: &str) -> Result<Vec<T>, SearchError>
    where
        T: DeserializeOwned,
    {
        let Engine::Structured(engine) = &self.engine else {
            return Err(SearchError::StructuredModeDisabled);
        };
        let config = self.config();
        let limit = effective_limit(config.max_matches(), None);
        crate::structured::read_yaml_values(engine, text, config, limit)
    }

    /// Finds structured matches in `text` like [`Self::try_find`], but reports all invalid JSON.
    pub(crate) fn find_checked_json(&self, text: &str) -> Result<Vec<Match>, SearchError> {
        let Engine::Structured(engine) = &self.engine else {
            return Err(SearchError::StructuredModeDisabled);
        };
        let limit = effective_limit(self.config.max_matches(), None);
        engine
            .search_checked_spans(text, self.config, limit)
            .map(match_spans)
    }

    /// Returns the structured engine used by tree-based object searches.
    #[cfg(feature = "python")]
    pub(crate) fn structured_engine(&self) -> Option<&StructuredEngine> {
        match &self.engine {
            Engine::Structured(engine) => Some(engine),
            _ => None,
        }
    }

    /// Validates object extraction before the search starts.
    #[cfg(feature = "python")]
    pub(crate) fn validate_objects(&self) -> Result<(), SearchError> {
        let Engine::Structured(engine) = &self.engine else {
            return Err(SearchError::StructuredModeDisabled);
        };
        engine.validate_objects(self.pattern_count, self.config())
    }

    /// Finds JSON predicate containers for the Python value API, reading in order on one thread.
    #[cfg(feature = "python")]
    pub(crate) fn find_json_objects(&self, haystack: &str) -> Result<Vec<Match>, SearchError> {
        let Engine::Structured(engine) = &self.engine else {
            return Err(SearchError::StructuredModeDisabled);
        };
        let config = self.config();
        let limit = effective_limit(config.max_matches(), None);
        engine
            .search_json_objects(haystack, config, limit)
            .map(match_spans)
    }

    /// Finds up to `limit` structured matches in `lines`, whole lines of longer JSON Lines, on
    /// this thread. Their paths are left empty unless `with_paths`.
    ///
    /// # Returns
    ///
    /// The matches, or `None` if only a search of all the JSON Lines tells what they are: see
    /// [`StructuredEngine::search_json_lines`].
    #[cfg(feature = "cli")]
    pub(crate) fn find_in_json_lines<'a>(
        &self,
        lines: &'a str,
        limit: usize,
        with_paths: bool,
    ) -> Option<Vec<StructuredMatch<'a>>> {
        let Engine::Structured(engine) = &self.engine else {
            return None;
        };
        if with_paths {
            engine.search_json_lines::<String>(lines, self.config, limit)
        } else {
            engine.search_json_lines::<()>(lines, self.config, limit)
        }
    }

    #[inline]
    fn find_with_limit(&self, haystack: &str, limit_override: Option<usize>) -> Vec<Match> {
        self.try_find_with_limit(haystack, limit_override)
            .unwrap_or_default()
    }

    /// Dispatches on `&str` so structured engines never revalidate UTF-8.
    #[inline]
    fn try_find_with_limit(
        &self,
        haystack: &str,
        limit_override: Option<usize>,
    ) -> Result<Vec<Match>, SearchError> {
        if let Engine::Structured(engine) = &self.engine {
            let limit = effective_limit(self.config.max_matches(), limit_override);
            return structured_spans(engine, haystack, self.config, limit);
        }
        Ok(self.find_bytes_with_limit(haystack.as_bytes(), limit_override))
    }

    fn find_bytes_with_limit(&self, haystack: &[u8], limit_override: Option<usize>) -> Vec<Match> {
        let limit = effective_limit(self.config.max_matches(), limit_override);

        let searches_within_lines = match &self.engine {
            Engine::Regex(_) => true,
            // The first few matches of a query are found sooner on one thread.
            Engine::Boolean(_) => limit == usize::MAX,
            Engine::Single(_)
            | Engine::Multi(_)
            | Engine::Approximate(_)
            | Engine::Structured(_) => false,
        };
        if searches_within_lines && self.should_parallelize(haystack.len()) {
            // Matches lie within lines, so chunks of whole lines search apart.
            let splits =
                parallel::line_split_points(haystack, self.exact_chunk_count(haystack.len()));
            return parallel::search_disjoint_chunks(haystack, &splits, limit, |chunk| {
                self.find_sequential(chunk, limit)
            });
        }
        // Approximate engines split their own work, since each piece needs context from the
        // text before it.
        if !self.should_parallelize(haystack.len())
            || matches!(
                self.engine,
                Engine::Approximate(_) | Engine::Boolean(_) | Engine::Regex(_)
            )
        {
            return self.find_sequential(haystack, limit);
        }

        // Plan once from the whole input so short chunks scan like the input they came from.
        let planned = self.block_plan(haystack);
        let search = |chunk: &[u8]| self.find_planned(chunk, limit, planned);
        if self.config.overlapping() && !self.config.whole_word() {
            return self.find_parallel_chunks(haystack, limit, search);
        }
        match self.exact_split_points(haystack) {
            Some(splits) => parallel::search_disjoint_chunks(haystack, &splits, limit, search),
            None => self.find_sequential(haystack, limit),
        }
    }

    /// The exact engine's block scan plan for `haystack`, if it has one.
    #[inline]
    fn block_plan(&self, haystack: &[u8]) -> BlockPlan<'_> {
        match &self.engine {
            Engine::Single(engine) => engine.block_plan(haystack, self.config),
            Engine::Multi(engine) => engine.block_plan(haystack, self.config),
            Engine::Approximate(_)
            | Engine::Boolean(_)
            | Engine::Regex(_)
            | Engine::Structured(_) => None,
        }
    }

    /// Searches a piece of an input with the plan [`Self::block_plan`] made for all of it.
    #[inline]
    fn find_planned(&self, piece: &[u8], limit: usize, planned: BlockPlan<'_>) -> Vec<Match> {
        match &self.engine {
            Engine::Single(engine) => engine.search_planned(piece, self.config, limit, planned),
            Engine::Multi(engine) if !self.config.overlapping() && !self.config.whole_word() => {
                engine.search_non_overlapping(piece, limit, planned)
            }
            Engine::Multi(_)
            | Engine::Approximate(_)
            | Engine::Boolean(_)
            | Engine::Regex(_)
            | Engine::Structured(_) => self.find_sequential(piece, limit),
        }
    }

    #[inline]
    fn find_sequential(&self, haystack: &[u8], limit: usize) -> Vec<Match> {
        match &self.engine {
            Engine::Single(engine) => engine.search(haystack, self.config, limit),
            Engine::Multi(engine) => engine.search(haystack, self.config, limit),
            Engine::Approximate(engine) => engine.search(haystack, self.config, limit),
            Engine::Boolean(engine) => engine.search(haystack, self.config, limit),
            Engine::Regex(engine) => engine.search(haystack, limit),
            // Structured searches dispatch on `&str` earlier; this arm only guards that.
            Engine::Structured(engine) => std::str::from_utf8(haystack)
                .ok()
                .and_then(|text| structured_spans(engine, text, self.config, limit).ok())
                .unwrap_or_default(),
        }
    }
}

/// Cost of reading any JSON value, as the number of bytes that take the same time.
const VALUE_COST: usize = 16;
/// Least cost of the JSON values that one task reads. Smaller tasks wake up more threads than
/// they gain from.
const VALUES_TASK_COST: usize = 256 << 10;

/// Runs a structured search and keeps only match spans.
fn structured_spans(
    engine: &StructuredEngine,
    haystack: &str,
    config: SearchConfig,
    limit: usize,
) -> Result<Vec<Match>, SearchError> {
    engine
        .search_spans(haystack, config, limit)
        .map(match_spans)
}

fn match_spans(matches: Vec<StructuredMatch<'_>>) -> Vec<Match> {
    matches
        .into_iter()
        .map(|matched| Match {
            start: matched.start,
            end: matched.end,
            pattern_index: matched.pattern_index,
        })
        .collect()
}
