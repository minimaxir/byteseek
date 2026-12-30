use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, Ordering};

use hashbrown::HashMap;
use smallvec::SmallVec;

use self::collector::MatchCollector;
#[cfg(feature = "cli")]
pub(crate) use self::compact::one_line_value;
use self::error::toml_parse_error;
#[cfg(feature = "python")]
use self::fast::error_in_stream;
use self::fast::{append_task_matches, document_tasks};
use self::json_parser::read_json;
pub(crate) use self::loose::LoosePath;
pub(crate) use self::loose::Stretch;
pub(crate) use self::path::format_path_from_segments;
#[cfg(feature = "cli")]
pub(crate) use self::resolved::Documents;
pub(crate) use self::toml_de::read_values as read_toml_values;
use self::yaml_parser::parse_yaml_document;
use self::yaml_stream::{YamlStream, read_with_libyaml};
#[cfg(feature = "python")]
use crate::StructuredPredicateHandling;
use crate::exact::{MultiPatternEngine, SinglePatternEngine};
use crate::json_scanner::{
    Checked, HitPath, JsonPathBatch, ParsedPathQuery, PathSegment, SHORT_STREAM_PROBE_LEN,
    STREAM_PROBE_LEN, has_wildcard, json_stream_extent, json_stream_of, parse_path_pattern,
    whole_json_escapes,
};
#[cfg(feature = "python")]
use crate::json_scanner::{JsonStream, json_stream_value};
use crate::occurrences::Needle;
use crate::structured_predicate::{
    PredicateLiteral, PredicateOperator, PredicatePattern, is_predicate_pattern,
    parse_predicate_pattern,
};
use crate::toml_scanner::TomlPath;
use crate::yaml_scanner::ItemText;
use crate::{
    BYTE_ORDER_MARK, CaseMode, SearchConfig, SearchError, StructuredMatch, StructuredMatchKind,
    StructuredMode, normalize_pattern,
};
#[cfg(feature = "python")]
use pyo3::Python;

mod collector;
#[cfg(feature = "cli")]
mod compact;
mod error;
mod fast;
mod json_marks;
mod json_parser;
mod json_parts;
mod loose;
mod object_tree;
mod objects;
mod path;
mod predicate;
#[cfg(feature = "python")]
pub(crate) mod python_dump;
#[cfg(feature = "python")]
pub(crate) mod python_value;
#[cfg(feature = "cli")]
mod resolved;
mod toml_de;
mod tree;
mod value;
mod value_de;
mod value_walk;
mod yaml_parser;
mod yaml_scalar;
mod yaml_stream;
mod yaml_values;

pub(crate) use self::yaml_values::read_values as read_yaml_values;
#[cfg(feature = "python")]
pub(crate) use self::yaml_values::{YamlValuesError, yaml_values_mode};

/// Pattern indexes keyed by the node text (path, or `path=value`) they name. Most node texts
/// have a length no name has, which rejects them before hashing.
#[derive(Default)]
struct PatternsByText {
    patterns: HashMap<Vec<u8>, SmallVec<[usize; 4]>>,
    /// Whether some name is as long as the index.
    lengths: Vec<bool>,
}

impl PatternsByText {
    /// Records that `pattern_index` names `text`, whose keys are quoted as printed paths are.
    fn name(&mut self, text: Vec<u8>, pattern_index: usize) {
        if self.lengths.len() <= text.len() {
            self.lengths.resize(text.len() + 1, false);
        }
        self.lengths[text.len()] = true;
        let patterns = self.patterns.entry(text).or_default();
        if patterns.last() != Some(&pattern_index) {
            patterns.push(pattern_index);
        }
    }

    /// Whether some name is `len` bytes long.
    fn names_length(&self, len: usize) -> bool {
        self.lengths.get(len).copied().unwrap_or(false)
    }

    /// The patterns naming `text`, in pattern order. A few names are compared directly,
    /// from the last byte, where paths of the same length usually differ, which beats
    /// hashing the whole text.
    fn get(&self, text: &[u8]) -> Option<&SmallVec<[usize; 4]>> {
        const MOST_COMPARED: usize = 8;
        if !self.names_length(text.len()) {
            return None;
        }
        if self.patterns.len() > MOST_COMPARED {
            return self.patterns.get(text);
        }
        self.patterns
            .iter()
            .find(|(name, _)| name.last() == text.last() && name.as_slice() == text)
            .map(|(_, patterns)| patterns)
    }
}

pub(crate) struct StructuredEngine {
    /// Path patterns by exact node path, so parsed documents match only that node, as the
    /// scanners do, rather than every path containing the pattern text.
    nodes_by_path: PatternsByText,
    /// `path=value` patterns by exact node path and value.
    nodes_by_path_value: PatternsByText,
    /// Paths that several nodes can have, or whose values ignore case, which only parsed
    /// documents are searched for.
    loose_paths: Vec<LoosePath>,
    /// All path-only patterns, including exact paths, for pruning TOML item walks.
    selector_paths: Vec<LoosePath>,
    value_matcher: Option<PatternMatcher>,
    /// One entry per alternative of each predicate pattern, in pattern order.
    compiled_predicates: Vec<CompiledPredicatePattern>,
    /// Whether some predicate pattern has alternatives, which may match the same node.
    has_alternatives: bool,
    /// Whether some predicate clause's path suffix ends with the index byte; one lookup
    /// rejects most scalar paths.
    predicate_suffix_last_bytes: [bool; 256],
    /// Text every YAML sequence item holding a predicate match must hold.
    predicate_item_text: Option<ItemText>,
    /// Path queries for direct navigation without a full parse.
    parsed_path_queries: Vec<ParsedPathQuery>,
    json_path_batch: Option<JsonPathBatch>,
    /// Path-value queries for direct navigation plus a value check.
    parsed_path_value_queries: Vec<ParsedPathQuery>,
    /// TOML navigation paths per path query (`None` if not navigable); empty unless TOML.
    toml_paths: Vec<Option<TomlPath>>,
    /// TOML navigation paths per path-value query.
    toml_path_value_paths: Vec<Option<TomlPath>>,
}

enum ExactStructuredEngine {
    Single(Box<SinglePatternEngine>),
    Multi(Box<MultiPatternEngine>),
}

struct PatternMatcher {
    engine: ExactStructuredEngine,
    /// Whole-document finder for a single pattern, used to skip regions without it. Built
    /// once, since building it per search dominated first-match searches.
    prefilter_needle: Option<Needle>,
    /// The same for the items of YAML sequences.
    yaml_item_text: Option<ItemText>,
    pattern_indexes: Vec<usize>,
}

struct CompiledPredicatePattern {
    pattern_index: usize,
    clauses: Vec<CompiledPredicateClause>,
}

impl CompiledPredicatePattern {
    /// Whether its paths start in a sequence rather than in an object.
    fn starts_with_index(&self) -> bool {
        matches!(
            self.clauses[0].segments.first(),
            Some(PathSegment::Index(_))
        )
    }
}

struct CompiledPredicateClause {
    clause_index: usize,
    segments: Vec<PathSegment>,
    suffix_bytes: Vec<u8>,
    operator: crate::structured_predicate::PredicateOperator,
}

/// A pattern sorted by kind.
enum StructuredPatternKind {
    Path(ParsedPathQuery),
    PathValue(ParsedPathQuery),
    LoosePath(LoosePath),
    Value,
    /// The alternatives of a predicate.
    Predicate(Vec<PredicatePattern>),
}

fn compile_predicate_pattern(predicate: PredicatePattern) -> CompiledPredicatePattern {
    let clauses = predicate
        .clauses
        .into_iter()
        .enumerate()
        .map(|(clause_index, clause)| {
            let mut suffix = format_path_from_segments(&clause.segments);
            suffix.remove(0);
            CompiledPredicateClause {
                clause_index,
                segments: clause.segments,
                suffix_bytes: suffix.into_bytes(),
                operator: clause.operator,
            }
        })
        .collect();

    CompiledPredicatePattern {
        pattern_index: predicate.pattern_index,
        clauses,
    }
}

/// Returns the string the only predicate pattern requires some value to equal that has the
/// longest part for items to be searched for.
///
/// Only applies when no clause indexes a sequence, so all clauses read one object, and any
/// sequence item lacking the string cannot match.
fn predicate_item_text(predicates: &[CompiledPredicatePattern]) -> Option<ItemText> {
    // Slice pattern: matches exactly one element.
    let [pattern] = predicates else {
        return None;
    };
    let reads_one_object = pattern.clauses.iter().all(|clause| {
        clause
            .segments
            .iter()
            .all(|segment| matches!(segment, PathSegment::Key(_)))
    });
    if !reads_one_object {
        return None;
    }
    pattern
        .clauses
        .iter()
        .filter_map(|clause| match &clause.operator {
            PredicateOperator::Eq(PredicateLiteral::String(text)) => Some((text.as_str(), false)),
            PredicateOperator::Eq(PredicateLiteral::CaselessString(text)) => {
                Some((text.as_str(), true))
            }
            PredicateOperator::Eq(
                PredicateLiteral::Null
                | PredicateLiteral::Bool(_)
                | PredicateLiteral::Number(_)
                | PredicateLiteral::Timestamp(_)
                | PredicateLiteral::Date(_),
            )
            | PredicateOperator::NotEq(_)
            | PredicateOperator::GreaterThan(_)
            | PredicateOperator::GreaterThanOrEqual(_)
            | PredicateOperator::LessThan(_)
            | PredicateOperator::LessThanOrEqual(_)
            | PredicateOperator::Between { .. }
            | PredicateOperator::Matches { .. } => None,
        })
        .filter(|(text, _)| text.len() >= 2)
        .filter_map(|(text, ignores_case)| {
            let text = if ignores_case {
                Cow::Owned(text.to_ascii_lowercase())
            } else {
                Cow::Borrowed(text)
            };
            ItemText::new(text.as_bytes(), ignores_case, true)
        })
        .max_by_key(|text| text.part().len())
}

/// Stack kept free below each document search and each container visit. Scanners and
/// parsers recurse per nesting level, needing up to 512 KiB at their depth limits in debug
/// builds and a quarter of that in release builds; TOML dotted keys nest the visit without
/// any limit.
const STACK_RED_ZONE: usize = 1 << 20;
/// Heap stack segment allocated when less than [`STACK_RED_ZONE`] remains. Pages are only
/// committed as they are touched.
const STACK_SEGMENT: usize = 4 << 20;

/// JSON documents below this size are searched for spans by one thread, since splitting them
/// gains little and most can't be split.
pub(crate) const SPAN_WALK_MAX_LEN: usize = 1 << 20;

/// Runs `work` with at least [`STACK_RED_ZONE`] bytes of stack, moving it onto a new heap
/// segment when the current thread's stack runs low, so deeply nested documents can't
/// overflow small thread stacks.
pub(crate) fn with_stack_room<R>(work: impl FnOnce() -> R) -> R {
    stacker::maybe_grow(STACK_RED_ZONE, STACK_SEGMENT, work)
}

fn span_matches<'a>(haystack: &'a str, matches: Vec<crate::Match>) -> Vec<StructuredMatch<'a>> {
    matches
        .into_iter()
        .map(|matched| {
            self::fast::make_structured_match(
                &haystack[matched.start..matched.end],
                (matched.start, matched.end),
                matched.pattern_index,
                String::new(),
                StructuredMatchKind::Path,
            )
        })
        .collect()
}

impl StructuredEngine {
    /// The patterns, if all are paths with wildcards.
    pub(crate) fn select_paths(&self) -> Option<&[LoosePath]> {
        self.value_paths()
            .filter(|_| self.parsed_path_queries.is_empty())
    }

    /// The patterns, if all are paths, which a walk over a parsed document can follow.
    pub(crate) fn value_paths(&self) -> Option<&[LoosePath]> {
        (self.parsed_path_value_queries.is_empty()
            && self.value_matcher.is_none()
            && self.compiled_predicates.is_empty()
            && !self.selector_paths.is_empty())
        .then_some(self.selector_paths.as_slice())
    }

    #[cfg(feature = "python")]
    pub(crate) fn select_json<'py>(
        &self,
        py: Python<'py>,
        haystack: &str,
        config: SearchConfig,
        limit: usize,
    ) -> Option<self::python_value::Selection<'py>> {
        self::python_value::select_json(py, self, haystack, config, limit)
    }

    pub(crate) fn new(patterns: &[Vec<u8>], config: SearchConfig) -> Result<Self, SearchError> {
        let mut value_patterns = Vec::new();
        let mut compiled_predicates = Vec::new();
        let mut has_alternatives = false;
        let mut loose_paths = Vec::new();
        let mut selector_paths = Vec::new();
        let mut parsed_path_queries = Vec::new();
        let mut parsed_path_value_queries = Vec::new();
        let mut nodes_by_path = PatternsByText::default();
        let mut nodes_by_path_value = PatternsByText::default();

        for (pattern_index, pattern) in patterns.iter().enumerate() {
            let kind = classify_structured_pattern(pattern, pattern_index, config.case_mode())?;
            match kind {
                StructuredPatternKind::Path(query) => {
                    let path = format_path_from_segments(&query.segments);
                    selector_paths.push(
                        LoosePath::new(&path, pattern_index, false)
                            .expect("formatted paths are valid"),
                    );
                    nodes_by_path.name(path.into_bytes(), pattern_index);
                    parsed_path_queries.push(query);
                }
                StructuredPatternKind::PathValue(query) => {
                    let path = format_path_from_segments(&query.segments);
                    let value = query.expected_value.as_deref().unwrap_or_default();
                    let named = format!("{path}={value}").into_bytes();
                    nodes_by_path_value.name(named, pattern_index);
                    parsed_path_value_queries.push(query);
                }
                StructuredPatternKind::LoosePath(path) => {
                    selector_paths.push(path.clone());
                    loose_paths.push(path);
                }
                StructuredPatternKind::Value => {
                    value_patterns.push((pattern_index, pattern.clone()));
                }
                StructuredPatternKind::Predicate(alternatives) => {
                    has_alternatives |= alternatives.len() > 1;
                    let compiled = alternatives.into_iter().map(compile_predicate_pattern);
                    compiled_predicates.extend(compiled);
                }
            }
        }

        let json_path_batch = (parsed_path_queries.len() >= 8
            && config
                .max_matches()
                .is_none_or(|limit| limit >= parsed_path_queries.len())
            && config.structured_mode() == Some(StructuredMode::Json)
            && value_patterns.is_empty()
            && parsed_path_value_queries.is_empty()
            && loose_paths.is_empty()
            && compiled_predicates.is_empty())
        .then(|| JsonPathBatch::new(&parsed_path_queries));

        let navigates_toml = config.structured_mode() == Some(StructuredMode::Toml);
        let toml_paths_of = |queries: &[ParsedPathQuery]| -> Vec<Option<TomlPath>> {
            if !navigates_toml {
                return Vec::new();
            }
            let paths = queries.iter().map(|query| TomlPath::new(&query.segments));
            paths.collect()
        };
        let toml_paths = toml_paths_of(&parsed_path_queries);
        let toml_path_value_paths = toml_paths_of(&parsed_path_value_queries);

        let mut predicate_suffix_last_bytes = [false; 256];
        for clause in compiled_predicates
            .iter()
            .flat_map(|pattern| &pattern.clauses)
        {
            if let Some(&last) = clause.suffix_bytes.last() {
                predicate_suffix_last_bytes[usize::from(last)] = true;
            }
        }

        Ok(Self {
            nodes_by_path,
            nodes_by_path_value,
            json_path_batch,
            predicate_item_text: predicate_item_text(&compiled_predicates),
            predicate_suffix_last_bytes,
            loose_paths,
            selector_paths,
            value_matcher: PatternMatcher::new(value_patterns, config)?,
            compiled_predicates,
            has_alternatives,
            parsed_path_queries,
            parsed_path_value_queries,
            toml_paths,
            toml_path_value_paths,
        })
    }

    /// Finds structured matches with their paths.
    pub(crate) fn search<'a>(
        &self,
        haystack: &'a str,
        config: SearchConfig,
        limit: usize,
    ) -> Result<Vec<StructuredMatch<'a>>, SearchError> {
        self.search_keeping::<String>(haystack, config, limit)
    }

    /// Like [`Self::search`], but fast paths may leave `path` empty to skip allocating it.
    pub(crate) fn search_spans<'a>(
        &self,
        haystack: &'a str,
        config: SearchConfig,
        limit: usize,
    ) -> Result<Vec<StructuredMatch<'a>>, SearchError> {
        self.search_keeping::<()>(haystack, config, limit)
    }

    /// Like [`Self::search_spans`], but reports all invalid JSON, also where it holds no match.
    pub(crate) fn search_checked_spans<'a>(
        &self,
        haystack: &'a str,
        config: SearchConfig,
        limit: usize,
    ) -> Result<Vec<StructuredMatch<'a>>, SearchError> {
        self.search_keeping::<Checked>(haystack, config, limit)
    }

    /// Searches past a leading byte order mark, which the YAML parser excludes from its
    /// offsets, then shifts match offsets back to the original haystack.
    fn search_keeping<'a, P: HitPath>(
        &self,
        haystack: &'a str,
        config: SearchConfig,
        limit: usize,
    ) -> Result<Vec<StructuredMatch<'a>>, SearchError> {
        let Some(document) = haystack.strip_prefix(BYTE_ORDER_MARK) else {
            return self.search_document::<P>(haystack, config, limit);
        };
        let mut matches = self.search_document::<P>(document, config, limit)?;
        shift_matches(&mut matches, BYTE_ORDER_MARK.len());
        Ok(matches)
    }

    /// Validates the pattern set for object extraction.
    #[cfg(feature = "python")]
    pub(crate) fn validate_objects(
        &self,
        pattern_count: usize,
        config: SearchConfig,
    ) -> Result<(), SearchError> {
        let mut predicates = vec![false; pattern_count];
        for pattern in &self.compiled_predicates {
            predicates[pattern.pattern_index] = true;
        }
        if let Some(index) = predicates.iter().position(|&predicate| !predicate) {
            return Err(SearchError::PredicateObjectPattern { index });
        }
        if config.structured_predicate_handling() != StructuredPredicateHandling::Ignore {
            return Err(SearchError::PredicateObjectsStrict);
        }
        Ok(())
    }

    /// Finds JSON predicate containers without entering an ordinary structured search.
    #[cfg(feature = "python")]
    pub(crate) fn search_json_objects<'a>(
        &self,
        haystack: &'a str,
        config: SearchConfig,
        limit: usize,
    ) -> Result<Vec<StructuredMatch<'a>>, SearchError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let (document, offset) = haystack
            .strip_prefix(BYTE_ORDER_MARK)
            .map_or((haystack, 0), |document| (document, BYTE_ORDER_MARK.len()));
        if document.trim_ascii_start().is_empty() {
            return Ok(Vec::new());
        }
        let mut matches = with_stack_room(|| {
            let probe_len = if self.can_use_fast_predicates(config) {
                SHORT_STREAM_PROBE_LEN
            } else {
                STREAM_PROBE_LEN
            };
            if let Some(extent) = json_stream_extent(document.as_bytes(), probe_len) {
                return self.search_json_objects_stream(document, extent, limit);
            }
            let searched = self.search_json_objects_document(document, limit);
            if matches!(searched, Err(SearchError::StructuredParse { .. }))
                && let Some(extent) = json_stream_of(document.as_bytes())
            {
                return self.search_json_objects_stream(document, extent, limit);
            }
            searched
        })?;
        shift_matches(&mut matches, offset);
        Ok(matches)
    }

    #[cfg(feature = "python")]
    fn search_json_objects_document<'a>(
        &self,
        haystack: &'a str,
        limit: usize,
    ) -> Result<Vec<StructuredMatch<'a>>, SearchError> {
        if !self::json_marks::select::is_valid_json(haystack) {
            read_json(haystack)?;
        }
        Ok(self.fast_predicate_objects(haystack, limit))
    }

    #[cfg(feature = "python")]
    fn search_json_objects_stream<'a>(
        &self,
        haystack: &'a str,
        extent: JsonStream,
        limit: usize,
    ) -> Result<Vec<StructuredMatch<'a>>, SearchError> {
        let stream = &haystack[..extent.end];
        let bytes = stream.as_bytes();
        let mut spans = Vec::new();
        let mut next = extent.first.0;
        while next < bytes.len() {
            let value = json_stream_value(bytes, next, bytes.len())
                .or(Some(((next, bytes.len()), bytes.len())));
            let Some(((start, end), following)) = value else {
                break;
            };
            spans.push(start..end);
            next = following;
        }
        let tasks = document_tasks(&spans);
        let search_task = |task: usize| {
            with_stack_room(|| {
                let mut found = Vec::new();
                for index in tasks[task].clone() {
                    let span = spans[index].clone();
                    let document = &stream[span.clone()];
                    let mut matches = self
                        .search_json_objects_document(document, usize::MAX)
                        .map_err(|error| error_in_stream(error, &stream[..span.start]))?;
                    shift_matches(&mut matches, span.start);
                    found.append(&mut matches);
                }
                Ok(found)
            })
        };
        let mut matches = Vec::new();
        append_task_matches(tasks.len(), search_task, &mut matches)?;
        matches.truncate(limit);
        Ok(matches)
    }

    fn search_document<'a, P: HitPath>(
        &self,
        haystack: &'a str,
        config: SearchConfig,
        limit: usize,
    ) -> Result<Vec<StructuredMatch<'a>>, SearchError> {
        if limit == 0 || haystack.trim_ascii_start().is_empty() {
            return Ok(Vec::new());
        }
        // The byte scanners and parsers recurse per nesting level.
        with_stack_room(|| self.search_nonempty_document::<P>(haystack, config, limit))
    }

    fn search_nonempty_document<'a, P: HitPath>(
        &self,
        haystack: &'a str,
        config: SearchConfig,
        limit: usize,
    ) -> Result<Vec<StructuredMatch<'a>>, SearchError> {
        let mode = config.structured_mode().unwrap_or(StructuredMode::Json);
        if mode == StructuredMode::Json
            && let Some(extent) = json_stream_extent(
                haystack.as_bytes(),
                if self.has_scan(config) {
                    SHORT_STREAM_PROBE_LEN
                } else {
                    STREAM_PROBE_LEN
                },
            )
        {
            return self.search_json_stream::<P>(haystack, extent, config, limit);
        }
        let searched = self.search_one_document::<P>(haystack, config, limit);
        if mode == StructuredMode::Json
            && matches!(searched, Err(SearchError::StructuredParse { .. }))
            && let Some(extent) = json_stream_of(haystack.as_bytes())
        {
            return self.search_json_stream::<P>(haystack, extent, config, limit);
        }
        searched
    }

    /// Searches `haystack` as one document of its format, or a stream of YAML documents,
    /// which the parser reads. Each value of a JSON stream is searched so. Callers pass a
    /// haystack that is not empty and a `limit` above zero, and give the search stack room.
    fn search_one_document<'a, P: HitPath>(
        &self,
        haystack: &'a str,
        config: SearchConfig,
        limit: usize,
    ) -> Result<Vec<StructuredMatch<'a>>, SearchError> {
        let mode = config.structured_mode().unwrap_or(StructuredMode::Json);
        let scan = || {
            if self.can_use_fast_predicates(config) {
                self.fast_predicate_search::<P>(haystack, mode).map(Ok)
            } else if self.compiled_predicates.is_empty() {
                self.fast_search::<P>(haystack, config, mode, limit)
            } else {
                None
            }
        };
        // Several threads read a large document in parts sooner than one passes over it.
        let one_pass =
            haystack.len() < SPAN_WALK_MAX_LEN || !crate::profiles::has_parallel_workers();
        // The scanners assume valid JSON; one cut short, say, is the parser's to report.
        let scans = self.has_scan(config)
            && match mode {
                StructuredMode::Json => match whole_json_escapes(haystack.as_bytes()) {
                    Some(escapes) => {
                        !self.escapes_hide_value(haystack, escapes, config)
                            && (P::TRUSTS_JSON
                                || (one_pass && self::json_marks::select::is_valid_json(haystack)))
                    }
                    None => {
                        if let Some(extent) = json_stream_of(haystack.as_bytes()) {
                            return self.search_json_stream::<P>(haystack, extent, config, limit);
                        }
                        false
                    }
                },
                StructuredMode::Yaml => true,
                StructuredMode::Toml => !self.escapes_hide_value(haystack, true, config),
            };
        let scanned = scans.then(scan).flatten();
        if let Some(result) = scanned {
            return Ok(truncate_structured_matches(result?, limit));
        }
        // Searches for one span keep to the tree search, which can stop early.
        let spans_only = mode == StructuredMode::Json && !P::KEEPS_PATH && limit > 1;
        if spans_only
            && one_pass
            && let Some(matches) =
                self::json_marks::select::span_search_json(self, haystack, config, limit)
        {
            return Ok(span_matches(haystack, matches));
        }
        if spans_only && let Some(result) = self.search_json_parts_spans(haystack, config, limit) {
            return result;
        }
        if mode == StructuredMode::Json
            && (P::KEEPS_PATH || spans_only)
            && let Some(result) = self.search_json_parts(haystack, config, limit, None)
        {
            return result;
        }

        if mode == StructuredMode::Yaml {
            return self.search_yaml_stream::<P>(haystack, config, limit);
        }
        let mut collector = if P::KEEPS_PATH {
            MatchCollector::new(
                self,
                (haystack, 0..haystack.len()),
                config,
                self.most(limit),
            )
        } else {
            MatchCollector::new_spans(
                self,
                (haystack, 0..haystack.len()),
                config,
                self.most(limit),
            )
        };
        if mode == StructuredMode::Json {
            collector.visit_document(&read_json(haystack)?, None)?;
        } else {
            let arena = toml_spanner::Arena::new();
            let document = toml_spanner::parse(haystack, &arena)
                .map_err(|error| toml_parse_error(haystack, &error))?;
            collector.visit_toml(document.table().as_item())?;
        }
        Ok(collector.finish(limit))
    }

    /// Finds TOML values from one parse, pruning path-only searches with a selector.
    pub(crate) fn toml_value_items<'item, 'source>(
        &self,
        root: &'item toml_spanner::Item<'source>,
        haystack: &'item str,
        config: SearchConfig,
        limit: usize,
    ) -> Result<Vec<&'item toml_spanner::Item<'source>>, SearchError> {
        if haystack.trim_ascii_start().is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        if let Some(selector) = self
            .value_paths()
            .and_then(self::json_marks::select::Selector::new)
        {
            return self::value_walk::items(root, &selector, limit).map_err(|error| {
                SearchError::StructuredParse {
                    mode: StructuredMode::Toml,
                    message: error.to_string(),
                }
            });
        }
        self.toml_value_items_collected(root, haystack, config, limit)
    }

    fn toml_value_items_collected<'item, 'source>(
        &self,
        root: &'item toml_spanner::Item<'source>,
        haystack: &'item str,
        config: SearchConfig,
        limit: usize,
    ) -> Result<Vec<&'item toml_spanner::Item<'source>>, SearchError> {
        let mut collector = MatchCollector::new(
            self,
            (haystack, 0..haystack.len()),
            config,
            self.most(limit),
        );
        with_stack_room(|| collector.visit_toml(root))?;
        let matches = collector.finish(limit);
        let mut items = Vec::with_capacity(matches.len());
        for matched in matches {
            let path =
                parse_path_pattern(&matched.path, 0).expect("the collector emits valid TOML paths");
            let item = path
                .segments
                .iter()
                .try_fold(root, |item, segment| match segment {
                    PathSegment::Key(key) => item.as_table()?.get(key),
                    PathSegment::Index(index) => item.as_array()?.get(*index),
                })
                .expect("collector paths identify a TOML item");
            items.push(item);
        }
        Ok(items)
    }

    /// Whether a byte scanner can run the search, on a document that is complete.
    fn has_scan(&self, config: SearchConfig) -> bool {
        if self.compiled_predicates.is_empty() {
            self.fast_query_kind().is_some()
        } else {
            self.can_use_fast_predicates(config)
        }
    }

    /// The most matches to collect for a search of up to `limit`. An object's predicates are
    /// evaluated before the nodes ahead of the match are read.
    fn most(&self, limit: usize) -> usize {
        if self.compiled_predicates.is_empty() {
            limit
        } else {
            usize::MAX
        }
    }

    /// Searches the documents of the YAML stream `haystack`, each read whole: in parallel, or
    /// one after another until `limit` matches are found.
    ///
    /// # Errors
    ///
    /// Returns the error of the first document that doesn't parse or whose search fails.
    fn search_yaml_stream<'a, P: HitPath>(
        &self,
        haystack: &'a str,
        config: SearchConfig,
        limit: usize,
    ) -> Result<Vec<StructuredMatch<'a>>, SearchError> {
        let stream = YamlStream::new(haystack);
        let Some(spans) = stream.spans() else {
            return self.search_yaml_in_order::<P>(haystack, config, limit);
        };
        let is_stream = spans.len() > 1;
        // Only values are searched where a stream of one document has them, not at aliases.
        let skips_aliases = !is_stream
            && !haystack.starts_with("---")
            && self.fast_query_kind() == Some(StructuredMatchKind::Value);
        // Set when a document can't be read on its own.
        let unread = AtomicBool::new(false);
        let search = |index: usize, room: usize| {
            let span = spans[index].clone();
            let alone = skips_aliases
                .then(|| parse_yaml_document(haystack, span.clone()))
                .flatten()
                .filter(|tree| tree.has_loose_names() && !tree.has_special_keys());
            let skips_aliases = alone.is_some();
            let Some(tree) = alone.or_else(|| stream.document(span.clone())) else {
                unread.store(true, Ordering::Relaxed);
                return Ok(Vec::new());
            };
            let mut collector = if P::KEEPS_PATH {
                MatchCollector::new(self, (haystack, span), config, self.most(room))
            } else {
                MatchCollector::new_spans(self, (haystack, span), config, self.most(room))
            };
            collector.skips_aliases = skips_aliases;
            collector.visit_document(&tree, is_stream.then_some(index))?;
            Ok(collector.finish(room))
        };

        let mut matches = Vec::new();
        let searched = if limit == usize::MAX && is_stream {
            let tasks = document_tasks(&spans);
            let search_task = |task: usize| {
                let mut found = Vec::new();
                for index in tasks[task].clone() {
                    if unread.load(Ordering::Relaxed) {
                        break;
                    }
                    found.append(&mut with_stack_room(|| search(index, usize::MAX))?);
                }
                Ok(found)
            };
            append_task_matches(tasks.len(), search_task, &mut matches)
        } else {
            (0..spans.len()).try_for_each(|index| {
                if matches.len() < limit {
                    matches.append(&mut search(index, limit - matches.len())?);
                }
                Ok(())
            })
        };
        // libyaml tells what is wrong with the first such document.
        if unread.into_inner() {
            return self.search_yaml_in_order::<P>(haystack, config, limit);
        }
        searched.map(|()| matches)
    }

    /// Searches the documents of the YAML stream `haystack` as libyaml reads them in order.
    ///
    /// # Errors
    ///
    /// Returns the error of the first document that doesn't parse or whose search fails.
    fn search_yaml_in_order<'a, P: HitPath>(
        &self,
        haystack: &'a str,
        config: SearchConfig,
        limit: usize,
    ) -> Result<Vec<StructuredMatch<'a>>, SearchError> {
        let mut collector = if P::KEEPS_PATH {
            MatchCollector::new(
                self,
                (haystack, 0..haystack.len()),
                config,
                self.most(limit),
            )
        } else {
            MatchCollector::new_spans(
                self,
                (haystack, 0..haystack.len()),
                config,
                self.most(limit),
            )
        };
        // Whether there are several documents, which paths tell, is known at the second.
        let mut first = None;
        let mut count = 0;
        read_with_libyaml(haystack, 0..haystack.len(), |document| {
            count += 1;
            if count == 1 {
                first = Some(document);
                return Ok(true);
            }
            if let Some(first) = first.take() {
                collector.visit_document(&first, Some(0))?;
            }
            collector.visit_document(&document, Some(count - 1))?;
            Ok(!collector.is_full())
        })?;
        if let Some(only) = first {
            collector.visit_document(&only, None)?;
        }
        Ok(collector.finish(limit))
    }
}

impl PatternMatcher {
    fn new(
        patterns: Vec<(usize, Vec<u8>)>,
        config: SearchConfig,
    ) -> Result<Option<Self>, SearchError> {
        if patterns.is_empty() {
            return Ok(None);
        }

        let pattern_indexes = patterns.iter().map(|(index, _)| *index).collect::<Vec<_>>();
        let owned_patterns = patterns
            .into_iter()
            .map(|(_, pattern)| pattern)
            .collect::<Vec<_>>();
        let engine = if owned_patterns.len() == 1 {
            let normalized = normalize_pattern(owned_patterns[0].as_slice(), config.case_mode());
            ExactStructuredEngine::Single(Box::new(SinglePatternEngine::new(normalized)))
        } else {
            ExactStructuredEngine::Multi(Box::new(MultiPatternEngine::new(
                &owned_patterns,
                config,
            )?))
        };

        let folds = config.case_mode() == CaseMode::AsciiInsensitive;
        let pattern = match &engine {
            ExactStructuredEngine::Single(engine) => Some(engine.pattern_bytes()),
            ExactStructuredEngine::Multi(_) => None,
        };
        let prefilter_needle = pattern.map(|pattern| Needle::new(pattern, folds));
        // Text is found where it is written, not at aliases.
        let yaml_item_text = pattern
            .filter(|_| config.structured_mode() == Some(StructuredMode::Yaml))
            .and_then(|pattern| ItemText::new(pattern, folds, false));

        Ok(Some(Self {
            engine,
            prefilter_needle,
            yaml_item_text,
            pattern_indexes,
        }))
    }

    fn any_pattern_matches(&self, haystack: &[u8], config: SearchConfig) -> bool {
        match &self.engine {
            ExactStructuredEngine::Single(engine) => engine.contains(haystack, config),
            ExactStructuredEngine::Multi(engine) => {
                let matches = engine.search(haystack, config, 1);
                !matches.is_empty()
            }
        }
    }

    /// The single pattern's whole-document finder; `None` for multi-pattern matchers.
    fn prefilter_needle(&self) -> Option<&Needle> {
        self.prefilter_needle.as_ref()
    }

    fn for_each_match(
        &self,
        haystack: &[u8],
        config: SearchConfig,
        mut callback: impl FnMut(usize),
    ) {
        match &self.engine {
            ExactStructuredEngine::Single(engine) => {
                if engine.contains(haystack, config) {
                    callback(self.pattern_indexes[0]);
                }
            }
            ExactStructuredEngine::Multi(engine) => {
                let matches = engine.search(haystack, config, usize::MAX);
                let mut matched_patterns = SmallVec::<[usize; 4]>::new();

                for matched in matches {
                    if matched_patterns.contains(&matched.pattern_index) {
                        continue;
                    }
                    matched_patterns.push(matched.pattern_index);
                }

                matched_patterns.sort_unstable();
                for pattern_index in matched_patterns {
                    callback(self.pattern_indexes[pattern_index]);
                }
            }
        }
    }
}

/// Sorts `pattern` by kind and parses it.
///
/// # Errors
///
/// Returns [`SearchError::InvalidStructuredPattern`] for a path or predicate that doesn't
/// parse.
fn classify_structured_pattern(
    pattern: &[u8],
    pattern_index: usize,
    case_mode: CaseMode,
) -> Result<StructuredPatternKind, SearchError> {
    // Text such as `$100` is a value.
    let path_text = std::str::from_utf8(pattern).ok().filter(|text| {
        text.strip_prefix('$').is_some_and(|rest| {
            rest.is_empty() || rest.starts_with(['.', '[', '=']) || rest.starts_with(' ')
        })
    });
    let Some(text) = path_text else {
        return Ok(StructuredPatternKind::Value);
    };
    // Spaces that end a path are not part of a key; after `=`, they are part of the value.
    let text = if text.contains('=') {
        text
    } else {
        text.trim_end()
    };
    let ignores_case = case_mode == CaseMode::AsciiInsensitive;
    if is_predicate_pattern(text) {
        return parse_predicate_pattern(text, pattern_index, ignores_case)
            .map(StructuredPatternKind::Predicate);
    }
    let invalid = |message| SearchError::InvalidStructuredPattern {
        index: pattern_index,
        message,
    };
    if has_wildcard(text) {
        return LoosePath::new(text, pattern_index, ignores_case)
            .map(StructuredPatternKind::LoosePath)
            .map_err(invalid);
    }
    let query = parse_path_pattern(text, pattern_index).map_err(invalid)?;
    Ok(match query.expected_value {
        None => StructuredPatternKind::Path(query),
        Some(_) if ignores_case => LoosePath::new(text, pattern_index, true)
            .map(StructuredPatternKind::LoosePath)
            .map_err(invalid)?,
        Some(_) => StructuredPatternKind::PathValue(query),
    })
}

/// Moves the offsets of `matches`, found in a slice that starts `offset` bytes into a
/// haystack, to that haystack.
fn shift_matches(matches: &mut [StructuredMatch<'_>], offset: usize) {
    for matched in matches {
        matched.start += offset;
        matched.end += offset;
    }
}

fn truncate_structured_matches<'a>(
    mut matches: Vec<StructuredMatch<'a>>,
    limit: usize,
) -> Vec<StructuredMatch<'a>> {
    matches.truncate(limit);
    matches
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json_scanner::json_value_stream;

    #[test]
    fn json_span_walk_matches_tree_count_and_find() {
        let cases: [(&[&str], &str); 15] = [
            (&["$.*"], r#"{"a":1,"b":[2,3]}"#),
            (&["$..a"], r#"{"a":1,"nested":{"a":2}}"#),
            (&["$..*"], r#"{"a":{"b":1},"c":[2]}"#),
            (&["$.a[*]"], r#"{"a":[1,{"b":2}]}"#),
            (&["$.a[*].b"], r#"{"a":[{"b":1},{"b":2}]}"#),
            (&["$..[0]"], r#"{"a":[[1],{"b":[2]}]}"#),
            (&["$.*"], r#"{"a":1,"\u0061":2}"#),
            (&["$.*"], r#"{"a":1,"a":2}"#),
            (&["$.*"], r#"{"a":1} trailing"#),
            (&["$..a"], r#"{"a":1}{"a":2}"#),
            (&["$.*"], " \n {\"a\":[true,false,null,-12.34e+5]} \t"),
            (&["$..*"], r#"{"a":"x\u0042","b":"q\"uote"}"#),
            (&["$.*"], r#"{"a":1,"b":2,}"#),
            (&["$..a"], r#"[{"a":1},{"a":2},]"#),
            (&["$.*"], r#"{"a":1,"b":2}"#),
        ];

        for (patterns, document) in cases {
            for max_matches in [None, Some(2)] {
                let config = SearchConfig::builder()
                    .structured_mode(Some(StructuredMode::Json))
                    .max_matches(max_matches)
                    .build();
                let searcher = crate::Searcher::new(patterns.iter().copied(), config)
                    .expect("the JSON patterns compile");
                let expected = searcher
                    .find_structured(document)
                    .map(|matches| {
                        matches
                            .into_iter()
                            .map(|matched| (matched.start, matched.end, matched.pattern_index))
                            .collect::<Vec<_>>()
                    })
                    .map_err(|error| error.to_string());
                let found = searcher
                    .try_find(document)
                    .map(|matches| {
                        matches
                            .into_iter()
                            .map(|matched| (matched.start, matched.end, matched.pattern_index))
                            .collect::<Vec<_>>()
                    })
                    .map_err(|error| error.to_string());
                let counted = searcher
                    .try_count(document)
                    .map_err(|error| error.to_string());
                let expected_count = expected.as_ref().map(Vec::len).map_err(Clone::clone);

                assert_eq!(found, expected, "{patterns:?} {document:?}");
                assert_eq!(counted, expected_count, "{patterns:?} {document:?}");
            }
        }
    }

    #[test]
    fn shifted_matches_point_into_the_haystack_their_slice_was_cut_from() {
        let haystack = "{\"a\":1}\n{\"a\":2}";
        let second = &haystack[8..];
        let found = |start: usize, end: usize| StructuredMatch {
            start,
            end,
            pattern_index: 0,
            path: String::from("$.a"),
            node_text: &second[start..end],
            match_kind: StructuredMatchKind::Value,
        };
        let mut matches = [found(5, 6), found(0, 7)];

        shift_matches(&mut matches, 8);

        assert_eq!(
            matches.map(|matched| &haystack[matched.start..matched.end]),
            ["2", "{\"a\":2}"]
        );
    }

    #[test]
    fn named_node_texts_are_found_by_exact_text_however_many_names_share_a_length() {
        let mut few = PatternsByText::default();
        few.name(b"$.a.name".to_vec(), 0);
        few.name(b"$.a.tier".to_vec(), 1);
        few.name(b"$.a.tier".to_vec(), 2);
        let mut many = PatternsByText::default();
        for index in 0..20 {
            many.name(format!("$.k{index:02}").into_bytes(), index);
        }

        assert_eq!(
            few.get(b"$.a.tier").map(|found| found.to_vec()),
            Some(vec![1, 2])
        );
        assert_eq!(
            few.get(b"$.a.name").map(|found| found.to_vec()),
            Some(vec![0])
        );
        assert!(few.get(b"$.a.nome").is_none());
        assert!(few.get(b"$.a").is_none());
        assert!(few.names_length(8) && !few.names_length(3) && !few.names_length(100));
        assert_eq!(
            many.get(b"$.k13").map(|found| found.to_vec()),
            Some(vec![13])
        );
        assert!(many.get(b"$.k99").is_none());
    }

    #[test]
    fn unlimited_json_stream_searches_match_limited_ones_read_in_order() {
        let config = SearchConfig::builder()
            .structured_mode(Some(StructuredMode::Json))
            .build();
        let line = |index: usize| {
            format!(
                "{{\"id\":{index},\"latency_ms\":{},\"level\":\"{}\"}}\n",
                (index * 37) % 2000,
                ["INFO", "WARN", "ERROR"][index % 3]
            )
        };
        let lines = |count: usize| (0..count).map(line).collect::<String>();
        // An array of numbers, which no search splits, in a value long enough to be outsized
        // among eight threads' shares of the streams below.
        let long = format!(
            "{{\"latency_ms\":1999,\"level\":\"WARN\",\"samples\":[{}1950]}}\n",
            "1,".repeat(74_000)
        );
        let pretty = "{\n  \"latency_ms\": 1998,\n  \"level\": \"WARN\"\n}\n";
        let streams = [
            // Tasks that start at lines find every value.
            lines(6_000),
            // A task that starts inside the value spread over lines goes astray.
            format!("{}{pretty}{}", lines(3_000), lines(3_000)),
            // A value that the parser rejects, with matches after it.
            format!("{}{{\"latency_ms\":1997,}}\n{}", lines(3_000), lines(3_000)),
            // Outsized values: first, next to each other, and apart.
            format!("{long}{}", lines(2_000)),
            format!("{}{long}{long}{}", lines(500), lines(500)),
            format!("{long}{}{long}{}{long}{}", line(1), line(2), line(3)),
        ];
        let pattern_sets: [&[&str]; 3] = [
            &["$.latency_ms > 1900"],
            &["WARN", "1950"],
            &["$.level", "$.latency_ms > 1990"],
        ];
        let pools = [2, 8].map(|threads| {
            rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .expect("a small pool starts")
        });

        let mut searches = Vec::new();
        for patterns in pattern_sets {
            let patterns: Vec<Vec<u8>> = patterns
                .iter()
                .map(|pattern| pattern.as_bytes().to_vec())
                .collect();
            let engine = StructuredEngine::new(&patterns, config).expect("patterns should compile");
            for stream in &streams {
                for pool in &pools {
                    let in_tasks = pool.install(|| engine.search(stream, config, usize::MAX));
                    // Any limit has the values read and searched one after another.
                    let in_order = pool.install(|| engine.search(stream, config, usize::MAX - 1));
                    searches.push((in_tasks, in_order));
                }
            }
        }

        for (search, (in_tasks, in_order)) in searches.iter().enumerate() {
            assert_eq!(in_tasks, in_order, "search {search}");
        }
        let in_order = searches.iter().map(|(_, in_order)| in_order);
        let found_fewest = in_order.clone().flatten().map(Vec::len).min();
        // Two of the pattern sets have the parser read the values, in either pool.
        assert_eq!(in_order.filter(|searched| searched.is_err()).count(), 4);
        assert_eq!(found_fewest, Some(3));
    }

    #[test]
    fn json_stream_predicates_match_searching_each_value_alone() {
        let config = SearchConfig::builder()
            .structured_mode(Some(StructuredMode::Json))
            .build();
        let mut stream = (0..600)
            .map(|index| {
                format!(
                    "{{\"id\":{index},\"latency_ms\":{},\"level\":\"{}\",\
                     \"tags\":[{{\"n\":{}}}]}}\n",
                    (index * 37) % 2000,
                    ["INFO", "WARN", "ERROR"][index % 3],
                    index % 5
                )
            })
            .collect::<String>();
        // One value large enough to be split across threads.
        let items = (0..9_000)
            .map(|index| format!("{{\"latency_ms\":{},\"level\":\"ERROR\"}}", index % 2000))
            .collect::<Vec<_>>();
        stream.push_str(&format!("{{\"items\":[{}]}}\n", items.join(",")));
        // Several such values in a row, which take a task each, before one that outweighs
        // those after it.
        let batch = format!("{{\"items\":[{}]}}\n", items[..4_500].join(","));
        stream.push_str(&batch.repeat(3));
        stream.push_str(&format!(
            "{{\"items\":[{}]}}\n",
            vec![items.join(","); 8].join(",")
        ));
        stream.push_str(&batch);
        // Values spread over lines, so tasks that start at a line start inside one go astray.
        for index in 0..900 {
            stream.push_str(&format!(
                "{{\n  \"latency_ms\": {},\n  \"level\": \"WARN\",\n  \
                 \"note\": \"caf\u{e9} {index}\"\n}}\n",
                1000 + index
            ));
        }
        // Short lines again, a long run of whitespace, and a last value cut short.
        for index in 0..2_000 {
            stream.push_str(&format!(
                "{{\"latency_ms\":{},\"level\":\"ERROR\"}}\n",
                index + 5
            ));
        }
        stream.push_str(&" \n".repeat(40_000));
        stream.push_str("{\"latency_ms\":1999,\"level\":\"ERROR\"}\n");
        // The parser, which reads values for patterns other than predicates, rejects a last
        // value cut short; the byte scanner reads what there is of it.
        let cut_short = format!("{stream}{{\"latency_ms\":1950,\"level\"");
        // Predicates fold values in place; the other patterns search each as a document.
        let pattern_sets: [&[&str]; 5] = [
            &["$.latency_ms > 1900"],
            &["$.latency_ms > 1500 AND $.level = \"ERROR\""],
            &[
                "$.latency_ms > 1900",
                "$.n = 4 AND $.n < 9",
                "$.level = \"WARN\"",
            ],
            &["WARN", "caf\u{e9} 7"],
            &["$.level", "$.latency_ms > 1990"],
        ];
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .expect("a small pool starts");

        for patterns in pattern_sets {
            let patterns: Vec<Vec<u8>> = patterns
                .iter()
                .map(|pattern| pattern.as_bytes().to_vec())
                .collect();
            let engine = StructuredEngine::new(&patterns, config).expect("patterns should compile");
            for stream in [&stream, &cut_short] {
                let alone = json_value_stream(stream.as_bytes())
                    .expect("lines should be a stream")
                    .into_iter()
                    .map(|(start, end)| {
                        let mut found = engine.search(&stream[start..end], config, usize::MAX)?;
                        shift_matches(&mut found, start);
                        Ok(found)
                    })
                    .collect::<Result<Vec<_>, SearchError>>()
                    .map(|found| found.concat());

                let unlimited = pool.install(|| engine.search(stream, config, usize::MAX));

                assert_eq!(unlimited.ok(), alone.clone().ok(), "{patterns:?}");
                let Ok(alone) = alone else {
                    assert!(
                        std::ptr::eq(stream, &cut_short),
                        "{patterns:?} should parse"
                    );
                    continue;
                };
                assert!(alone.len() > 30, "{patterns:?} should match often");
                for limit in [alone.len() + 1, alone.len(), 7, 1] {
                    let found = pool.install(|| engine.search(stream, config, limit));

                    let expected = &alone[..limit.min(alone.len())];
                    assert_eq!(found.as_deref(), Ok(expected), "{patterns:?} up to {limit}");
                }
            }
        }
    }

    #[test]
    fn yaml_streams_are_read_by_the_parser_whatever_the_patterns() {
        let config = SearchConfig::builder()
            .structured_mode(Some(StructuredMode::Yaml))
            .build();
        // A sequence at its key's indentation, and a scalar with an escape.
        let stream = "kind: Pod\n---\nspec:\n  containers:\n  - name: \"a\\x70p\"\n    \
                      image: nginx\n";
        let pattern_sets: [&[&str]; 2] = [&["$.containers[0].image = \"nginx\""], &["app"]];

        let found = pattern_sets.map(|patterns| {
            let patterns: Vec<Vec<u8>> = patterns
                .iter()
                .map(|pattern| pattern.as_bytes().to_vec())
                .collect();
            let engine = StructuredEngine::new(&patterns, config).expect("patterns should compile");
            let matches = engine
                .search(stream, config, usize::MAX)
                .expect("stream should parse");
            matches
                .into_iter()
                .map(|matched| matched.path)
                .collect::<Vec<_>>()
        });

        assert_eq!(
            found,
            [
                ["$[1].spec.containers[0].image"],
                ["$[1].spec.containers[0].name"]
            ]
        );
    }

    #[test]
    fn path_patterns_leave_yaml_streams_to_the_parser() {
        let config = SearchConfig::builder()
            .structured_mode(Some(StructuredMode::Yaml))
            .build();
        let stream = "spec:\n  replicas: 4\n---\nspec:\n  replicas: 5\n";
        let engine = StructuredEngine::new(&[b"$[1].spec.replicas".to_vec()], config)
            .expect("pattern should compile");

        let found = engine
            .search(stream, config, usize::MAX)
            .expect("stream should parse");

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].path, "$[1].spec.replicas");
        assert_eq!(found[0].node_text, "5");
    }

    #[test]
    fn predicate_items_are_told_by_the_longest_string_one_object_must_hold() {
        let needle = |patterns: &[&str]| {
            let patterns: Vec<Vec<u8>> = patterns
                .iter()
                .map(|pattern| pattern.as_bytes().to_vec())
                .collect();
            let config = SearchConfig::builder()
                .structured_mode(Some(StructuredMode::Yaml))
                .build();
            StructuredEngine::new(&patterns, config)
                .expect("patterns should compile")
                .predicate_item_text
                .map(|text| text.part().to_vec())
        };

        let longest_string = needle(&["$.code=\"E1\" AND $.status=\"failed\" AND $.retries>3"]);
        let numbers_only = needle(&["$.retries>3 AND $.status=500"]);
        let one_byte_string = needle(&["$.retries>3 AND $.code=\"E\""]);
        let spaced_strings = needle(&["$.note=\"in the red\" AND $.status=\"failed\""]);
        let indexed_path = needle(&["$.tags[0]=\"failed\" AND $.code=\"E1\""]);
        let two_patterns = needle(&[
            "$.status=\"failed\" AND $.retries>3",
            "$.status=\"failed\" AND $.retries<1",
        ]);

        assert_eq!(longest_string, Some(b"failed".to_vec()));
        assert_eq!(numbers_only, None);
        assert_eq!(one_byte_string, None);
        assert_eq!(spaced_strings, Some(b"failed".to_vec()));
        assert_eq!(indexed_path, None);
        assert_eq!(two_patterns, None);
    }
}
