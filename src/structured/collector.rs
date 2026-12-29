use std::borrow::Cow;
use std::ops::Range;

use smallvec::SmallVec;
use toml_spanner::{Item as TomlItem, Value as TomlValue};

use super::fast::make_structured_match;
use super::path::format_path_with_base;
use super::predicate::{PredicateNode, evaluate_compiled_predicate};
use super::tree::{NodeData, NodeRef, Tree};
use super::value::{mapping_entries, scalar_text, toml_item_span, toml_scalar_text};
use super::{PatternMatcher, StructuredEngine, with_stack_room};
use crate::jq_path::{append_array_segment, append_key_segment};
use crate::json_scanner::PathSegment;
use crate::occurrences::Needle;
use crate::structured_predicate::PredicateTypeError;
use crate::{
    SearchConfig, SearchError, StructuredMatch, StructuredMatchKind, StructuredPredicateHandling,
};

macro_rules! current_node {
    ($collector:ident, $node:ident) => {
        None
    };
    ($collector:ident, $node:ident, $id:expr) => {
        Some($id)
    };
}

// Generates the same traversal for each parser's AST without type erasure.
macro_rules! visit_ast {
    ($method:ident($collector:ident, $node:ident: $node_type:ty) {
        span: $span:expr, full_span: $full_span:expr, scalar: $scalar:path,
        value: $value:expr,
        sequence: $sequence:pat => $children:expr,
        mapping: $mapping:pat => $entries:expr,
        key: $key:ident => $key_segment:expr,
        leaf: $leaf:pat $(, node_id: $node_id:expr)?
    }) => {
        pub(super) fn $method(&mut $collector, $node: $node_type) -> Result<(), SearchError> {
            if $collector.is_full() {
                return Ok(());
            }
            $collector.current_node = current_node!($collector, $node $(, $node_id)?);
            $collector.charge(NODE_WORK + $collector.path.len())?;
            let (start, end) = $span;
            if $collector.record_nodes {
                let text = &$collector.haystack[start..end];
                $collector.record_node((start, end), $full_span, $scalar($node, text));
                if $collector.is_full() {
                    return Ok(());
                }
            }
            match $value {
                $sequence => {
                    $collector.evaluate_predicates_at::<true>($node)?;
                    with_stack_room(|| {
                        for (index, child) in $children {
                            $collector.with_array_index(index, |collector| {
                                collector.$method(child)
                            })?;
                            if $collector.is_full() {
                                break;
                            }
                        }
                        Ok::<_, SearchError>(())
                    })?;
                }
                $mapping => {
                    $collector.evaluate_predicates_at::<false>($node)?;
                    with_stack_room(|| {
                        for ($key, child) in $entries {
                            $collector.with_key($key_segment, |collector| {
                                collector.$method(child)
                            })?;
                            if $collector.is_full() {
                                break;
                            }
                        }
                        Ok::<_, SearchError>(())
                    })?;
                }
                $leaf => $collector.charge(end - start)?,
            }
            Ok(())
        }
    };
}

/// Work charged per visited node, on top of its path and text bytes.
const NODE_WORK: usize = 16;
/// Work budget per document byte. Generous for normal documents, but bounds YAML alias
/// expansion, where a short document can stand for enormous text or paths.
const WORK_PER_BYTE: usize = 256;
/// Minimum work budget for any document.
const MIN_WORK: usize = 1 << 24;

pub(super) struct MatchCollector<'engine, 'haystack> {
    engine: &'engine StructuredEngine,
    haystack: &'haystack str,
    config: SearchConfig,
    record_nodes: bool,
    record_node_ids: bool,
    current_node: Option<u32>,
    keep_paths: bool,
    matches: Vec<StructuredMatch<'haystack>>,
    node_ids: Vec<Option<u32>>,
    path: Vec<u8>,
    /// Length of the path of the document being read: `$`, or `$[i]` in a stream.
    document_path_len: usize,
    /// Holds text that patterns name nodes by while it is looked up.
    node_text: Vec<u8>,
    limit: usize,
    /// Path and scalar bytes handled so far, plus [`NODE_WORK`] per node.
    work: usize,
    work_budget: usize,
    /// Values that aliases stand for are only searched where they are written.
    pub(super) skips_aliases: bool,
    value_occurrences: Option<ValueOccurrences<'haystack>>,
}

/// Where a single value pattern occurs in the searched text, found in one pass up front. A
/// value read straight from that text, rather than unescaped or normalized, contains the
/// pattern only if one of those occurrences lies inside it, which spares most values their
/// own search. Values that may contain it are still searched, so whole-word and folded
/// matching keep their rules.
struct ValueOccurrences<'t> {
    text: &'t str,
    /// Starts of every occurrence, overlapping ones included, in order.
    starts: Vec<usize>,
    needle_len: usize,
    /// The first occurrence at or after the last value checked. Values come mostly in
    /// document order, so the next one usually needs a step or two forward from here.
    next: usize,
}

impl<'t> ValueOccurrences<'t> {
    /// Text bytes per occurrence below which the pattern is too common to be worth indexing.
    const MIN_SPACING: usize = 32;

    fn find(needle: &Needle, haystack: &'t str) -> Option<Self> {
        let bytes = haystack.as_bytes();
        let most = bytes.len() / Self::MIN_SPACING;
        let mut starts = Vec::new();
        let mut from = 0;
        while let Some(found) = bytes.get(from..).and_then(|rest| needle.find(rest)) {
            if starts.len() == most {
                return None;
            }
            starts.push(from + found);
            from += found + 1;
        }
        Some(Self {
            text: haystack,
            starts,
            needle_len: needle.as_bytes().len(),
            next: 0,
        })
    }

    /// Whether the pattern may occur in `value`: false only for a value lying in the text with
    /// no occurrence inside it.
    fn may_occur_in(&mut self, value: &str) -> bool {
        let Some(offset) = (value.as_ptr() as usize)
            .checked_sub(self.text.as_ptr() as usize)
            .filter(|offset| offset + value.len() <= self.text.len())
        else {
            return true;
        };
        let starts = &self.starts;
        let before = |index: usize| starts.get(index).is_some_and(|&start| start < offset);
        // Out-of-order values, such as a table's later subtables, fall back to a search.
        if self.next > 0 && !before(self.next - 1) {
            self.next = starts.partition_point(|&start| start < offset);
        }
        while before(self.next) {
            self.next += 1;
        }
        starts
            .get(self.next)
            .is_some_and(|&start| start + self.needle_len <= offset + value.len())
    }
}

impl<'engine, 'haystack> MatchCollector<'engine, 'haystack> {
    /// A collector for the document at `span` of `haystack`, in which values are looked for
    /// ahead of the visit.
    pub(super) fn new(
        engine: &'engine StructuredEngine,
        (haystack, span): (&'haystack str, Range<usize>),
        config: SearchConfig,
        limit: usize,
    ) -> Self {
        Self::new_inner(engine, (haystack, span), config, limit, true)
    }

    /// A collector for a span-only search, which leaves match paths empty.
    pub(super) fn new_spans(
        engine: &'engine StructuredEngine,
        (haystack, span): (&'haystack str, Range<usize>),
        config: SearchConfig,
        limit: usize,
    ) -> Self {
        Self::new_inner(engine, (haystack, span), config, limit, false)
    }

    pub(super) fn new_values(
        engine: &'engine StructuredEngine,
        (haystack, span): (&'haystack str, Range<usize>),
        config: SearchConfig,
        limit: usize,
    ) -> Self {
        let mut collector = Self::new_inner(engine, (haystack, span), config, limit, true);
        collector.record_node_ids = true;
        collector.node_ids.reserve(limit.min(64));
        collector
    }

    fn new_inner(
        engine: &'engine StructuredEngine,
        (haystack, span): (&'haystack str, Range<usize>),
        config: SearchConfig,
        limit: usize,
        keep_paths: bool,
    ) -> Self {
        let mut path = Vec::with_capacity(128);
        path.push(b'$');
        let value_occurrences = engine
            .value_matcher
            .as_ref()
            .and_then(PatternMatcher::prefilter_needle)
            .filter(|_| !span.is_empty())
            .and_then(|needle| ValueOccurrences::find(needle, &haystack[span]));

        Self {
            engine,
            haystack,
            config,
            record_nodes: engine.value_matcher.is_some()
                || !engine.parsed_path_queries.is_empty()
                || !engine.parsed_path_value_queries.is_empty()
                || !engine.loose_paths.is_empty(),
            record_node_ids: false,
            current_node: None,
            keep_paths,
            matches: Vec::with_capacity(limit.min(64)),
            node_ids: Vec::new(),
            path,
            document_path_len: 1,
            node_text: Vec::with_capacity(128),
            limit,
            work: 0,
            work_budget: haystack
                .len()
                .saturating_mul(WORK_PER_BYTE)
                .saturating_add(MIN_WORK),
            skips_aliases: false,
            value_occurrences,
        }
    }

    /// Adds `work` to the running total, failing with [`SearchError::StructuredParse`] once
    /// it exceeds the budget.
    fn charge(&mut self, work: usize) -> Result<(), SearchError> {
        self.work = self.work.saturating_add(work);
        if self.is_within_budget() {
            return Ok(());
        }
        Err(SearchError::StructuredParse {
            mode: self
                .config
                .structured_mode()
                .expect("structured searches are configured with a mode"),
            message: "aliases or nested keys repeat more text than a search can read".to_owned(),
        })
    }

    fn finish_inner(&mut self, limit: usize) {
        if !self.engine.compiled_predicates.is_empty() {
            if self.record_node_ids {
                let mut paired: Vec<_> = std::mem::take(&mut self.matches)
                    .into_iter()
                    .zip(std::mem::take(&mut self.node_ids))
                    .collect();
                paired.sort_by_key(|(matched, _)| (matched.start, matched.pattern_index));
                if self.engine.has_alternatives {
                    paired.dedup_by(|(left, _), (right, _)| left == right);
                }
                (self.matches, self.node_ids) = paired.into_iter().unzip();
            } else {
                self.matches
                    .sort_by_key(|matched| (matched.start, matched.pattern_index));
                if self.engine.has_alternatives {
                    self.matches.dedup();
                }
            }
        }
        self.matches.truncate(limit);
        self.node_ids.truncate(limit);
    }

    pub(super) fn finish(mut self, limit: usize) -> Vec<StructuredMatch<'haystack>> {
        self.finish_inner(limit);
        self.matches
    }

    pub(super) fn finish_with_nodes(
        mut self,
        limit: usize,
    ) -> (Vec<StructuredMatch<'haystack>>, Vec<Option<u32>>) {
        self.finish_inner(limit);
        (self.matches, self.node_ids)
    }

    /// Adds what `other` found in a later part of the document.
    pub(super) fn append(&mut self, mut other: Self) {
        self.matches.append(&mut other.matches);
        self.node_ids.append(&mut other.node_ids);
        self.work = self.work.saturating_add(other.work);
    }

    pub(super) fn is_within_budget(&self) -> bool {
        self.work <= self.work_budget
    }

    pub(super) fn is_full(&self) -> bool {
        self.matches.len() >= self.limit
    }

    /// Records the matches of a node spanning `own`, whose text when matched is the span
    /// `full_span` returns for `own` in the haystack; it can cost more, so it is found only
    /// for a match.
    // Kept out of line so the recursive visits keep small stack frames.
    #[inline(never)]
    fn record_node(
        &mut self,
        own: (usize, usize),
        full_span: impl Fn((usize, usize), &str) -> (usize, usize),
        value_text: Option<Cow<'_, str>>,
    ) {
        let engine = self.engine;
        let haystack = self.haystack;
        let mut span = None;
        for kind in [
            StructuredMatchKind::Path,
            StructuredMatchKind::Value,
            StructuredMatchKind::PathValue,
        ] {
            if self.is_full() {
                break;
            }
            let mut matched_patterns = SmallVec::<[usize; 4]>::new();
            match (kind, value_text.as_deref()) {
                (StructuredMatchKind::Path, _) => self.patterns_naming(None, &mut matched_patterns),
                (StructuredMatchKind::PathValue, Some(value)) => {
                    self.patterns_naming(Some(value), &mut matched_patterns);
                }
                (StructuredMatchKind::Value, Some(value)) => {
                    let may_occur = (self.value_occurrences.as_mut())
                        .is_none_or(|found| found.may_occur_in(value));
                    if let Some(matcher) = engine.value_matcher.as_ref().filter(|_| may_occur) {
                        matcher.for_each_match(value.as_bytes(), self.config, |index| {
                            matched_patterns.push(index);
                        });
                    }
                }
                (StructuredMatchKind::Value | StructuredMatchKind::PathValue, None)
                | (StructuredMatchKind::Predicate, _) => {}
            }
            if matched_patterns.is_empty() {
                continue;
            }
            let span = *span.get_or_insert_with(|| full_span(own, haystack));
            self.push_matches(span, kind, matched_patterns);
        }
    }

    /// Adds the patterns that name the current node by its path, or by its path and `value`,
    /// in pattern order. In a stream, patterns name nodes by their path from the root of
    /// their document as well.
    fn patterns_naming(&mut self, value: Option<&str>, patterns: &mut SmallVec<[usize; 4]>) {
        let engine = self.engine;
        let nodes = match value {
            None => &engine.nodes_by_path,
            Some(_) => &engine.nodes_by_path_value,
        };
        let in_document = &self.path[self.document_path_len..];
        // An index first is that of the document.
        let starts_with_key = in_document.starts_with(b".") || in_document.starts_with(b"[\"");
        let in_document = (self.document_path_len > 1 && starts_with_key).then_some(in_document);
        for (keys, relative) in [(Some(&self.path[1..]), false), (in_document, true)] {
            let Some(keys) = keys else {
                continue;
            };
            let path_len = 1 + keys.len();
            let named_len = path_len + value.map_or(0, |value| 1 + value.len());
            let named = nodes.names_length(named_len);
            if !named && engine.loose_paths.is_empty() {
                continue;
            }
            let path = if relative {
                self.node_text.clear();
                self.node_text.push(b'$');
                self.node_text.extend_from_slice(keys);
                Cow::Borrowed(self.node_text.as_slice())
            } else {
                Cow::Borrowed(self.path.as_slice())
            };
            for loose in &engine.loose_paths {
                if loose.has_value() == value.is_some()
                    && (!relative || loose.starts_in_document)
                    && loose.matches(path.as_ref(), value)
                {
                    patterns.push(loose.pattern_index);
                }
            }
            if named {
                if let Some(value) = value {
                    let mut named_path = Vec::with_capacity(path.len() + 1 + value.len());
                    named_path.extend_from_slice(path.as_ref());
                    named_path.push(b'=');
                    named_path.extend_from_slice(value.as_bytes());
                    patterns.extend(nodes.get(&named_path).into_iter().flatten().copied());
                } else {
                    patterns.extend(nodes.get(path.as_ref()).into_iter().flatten().copied());
                }
            }
        }
        patterns.sort_unstable();
        patterns.dedup();
    }

    fn push_matches(
        &mut self,
        span: (usize, usize),
        match_kind: StructuredMatchKind,
        mut matched_patterns: SmallVec<[usize; 4]>,
    ) {
        let remaining = self.limit.saturating_sub(self.matches.len());
        matched_patterns.truncate(remaining);
        let Some(last_pattern_index) = matched_patterns.pop() else {
            return;
        };
        let path = if self.keep_paths {
            self.current_path_string()
        } else {
            String::new()
        };
        let node_text = &self.haystack[span.0..span.1];
        // Charge for the path copies now; the budget is checked at the next node.
        let copied = path.len().saturating_mul(matched_patterns.len() + 1);
        self.work = self.work.saturating_add(copied);

        self.matches.reserve(matched_patterns.len() + 1);
        for pattern_index in matched_patterns {
            self.matches.push(make_structured_match(
                node_text,
                span,
                pattern_index,
                path.clone(),
                match_kind,
            ));
            if self.record_node_ids {
                self.node_ids.push(self.current_node);
            }
        }

        self.matches.push(make_structured_match(
            node_text,
            span,
            last_pattern_index,
            path,
            match_kind,
        ));
        if self.record_node_ids {
            self.node_ids.push(self.current_node);
        }
    }

    fn with_array_index<T>(&mut self, index: usize, visit: impl FnOnce(&mut Self) -> T) -> T {
        let original_len = self.path.len();
        append_array_segment(&mut self.path, index);
        let output = visit(self);
        self.path.truncate(original_len);
        output
    }

    fn with_key<T>(&mut self, key: &str, visit: impl FnOnce(&mut Self) -> T) -> T {
        let original_len = self.path.len();
        append_key_segment(&mut self.path, key.as_bytes());
        let output = visit(self);
        self.path.truncate(original_len);
        output
    }

    fn current_path_string(&self) -> String {
        String::from_utf8(self.path.clone()).expect("structured paths are always valid UTF-8")
    }

    fn predicate_path_string(&self, segments: &[PathSegment]) -> String {
        format_path_with_base(self.path.as_slice(), segments)
    }

    fn handle_predicate_error(
        &self,
        pattern_index: usize,
        path: String,
        error: PredicateTypeError,
    ) -> Result<(), SearchError> {
        match self.config.structured_predicate_handling() {
            StructuredPredicateHandling::Ignore => Ok(()),
            StructuredPredicateHandling::Error => Err(SearchError::StructuredPredicate {
                pattern_index,
                path,
                message: error.to_string(),
            }),
        }
    }

    /// Evaluates the predicates whose paths start in containers such as `node`: with an index
    /// if it is a `SEQUENCE`, or else with a key.
    fn evaluate_predicates_at<'value, const SEQUENCE: bool>(
        &mut self,
        node: impl PredicateNode<'value>,
    ) -> Result<(), SearchError>
    where
        'haystack: 'value,
    {
        for predicate in &self.engine.compiled_predicates {
            if self.is_full() {
                break;
            }
            if predicate.starts_with_index() != SEQUENCE {
                continue;
            }
            match evaluate_compiled_predicate(node, self.haystack, predicate) {
                Ok(Some((start, end, node_id))) => {
                    let path = if self.keep_paths {
                        self.predicate_path_string(&predicate.clauses[0].segments)
                    } else {
                        String::new()
                    };
                    self.matches.push(make_structured_match(
                        &self.haystack[start..end],
                        (start, end),
                        predicate.pattern_index,
                        path,
                        StructuredMatchKind::Predicate,
                    ));
                    if self.record_node_ids {
                        self.node_ids.push(node_id);
                    }
                }
                Ok(None) => {}
                Err((segments, error)) => {
                    let path = self.predicate_path_string(segments);
                    self.handle_predicate_error(predicate.pattern_index, path, error)?;
                }
            }
        }
        Ok(())
    }

    /// Visits the document `tree`, at `index` among those of its stream if there are several.
    pub(super) fn visit_document(
        &mut self,
        tree: &Tree,
        index: Option<usize>,
    ) -> Result<(), SearchError> {
        let Some(root) = tree.root() else {
            return Ok(());
        };
        match index {
            None => self.visit_node(root),
            Some(index) => self.with_array_index(index, |collector| {
                collector.document_path_len = collector.path.len();
                collector.visit_node(root)
            }),
        }
    }

    /// Visits a value of the document, read into `tree` alone, that `path` leads to.
    pub(super) fn visit_part(
        &mut self,
        tree: &Tree,
        path: &mut Vec<u8>,
    ) -> Result<(), SearchError> {
        std::mem::swap(&mut self.path, path);
        let visited = tree.root().map_or(Ok(()), |root| self.visit_node(root));
        std::mem::swap(&mut self.path, path);
        visited
    }

    /// Visits the container at `span`, which `path` leads to, but nothing in it.
    pub(super) fn visit_container_part(&mut self, span: (usize, usize), path: &mut Vec<u8>) {
        std::mem::swap(&mut self.path, path);
        self.visit_container(span);
        std::mem::swap(&mut self.path, path);
    }

    fn visit_container(&mut self, span: (usize, usize)) {
        self.work = self.work.saturating_add(NODE_WORK + self.path.len());
        if self.record_nodes {
            self.record_node(span, |span, _| span, None);
        }
    }

    /// Visits the object that is the root of `tree`, if there is one, but nothing in it.
    pub(super) fn visit_root_object(&mut self, tree: &Tree) -> Result<(), SearchError> {
        let Some(root) = tree.root() else {
            return Ok(());
        };
        self.visit_container(root.span());
        self.evaluate_predicates_at::<false>(root)
    }

    visit_ast!(visit_node(self, node: NodeRef<'_, '_>) {
        span: node.span(), full_span: |span, _| span, scalar: scalar_text,
        value: node.data(),
        sequence: NodeData::Sequence => {
            let skips_aliases = self.skips_aliases;
            let children = node.children().enumerate();
            let visited = children.filter(move |(_, child)| !skips_aliases || !child.is_alias());
            visited.map(|(index, child)| (index, child.resolved()))
        },
        mapping: NodeData::Mapping => mapping_entries(node, self.haystack, self.skips_aliases),
        key: key => key,
        leaf: NodeData::Written(_) | NodeData::Read(..) | NodeData::Alias(_),
        node_id: node.index()
    });

    // toml-spanner keeps entries in source order, so they need no sorting. A table's text
    // can span its subtables, which takes a walk over them, so only matches find it.
    visit_ast!(visit_toml(self, node: &TomlItem<'_>) {
        span: (node.span().start as usize, node.span().end as usize),
        full_span: |_, haystack| toml_item_span(node, haystack), scalar: toml_scalar_text,
        value: node.value(),
        sequence: TomlValue::Array(values) => values.iter().enumerate(),
        mapping: TomlValue::Table(entries) => entries,
        key: key => key.name,
        leaf: TomlValue::String(_) | TomlValue::Integer(_) | TomlValue::Float(_)
            | TomlValue::Boolean(_) | TomlValue::DateTime(_)
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn value_occurrences_overlap_and_skip_patterns_too_common_to_index() {
        let haystack = format!("aaa{}", " ".repeat(125)).repeat(4);

        let found = ValueOccurrences::find(&Needle::new(b"aa", false), &haystack);
        let too_common = ValueOccurrences::find(&Needle::new(b" ", false), &haystack);

        let starts = found.map(|found| found.starts);
        assert_eq!(starts, Some(vec![0, 1, 128, 129, 256, 257, 384, 385]));
        assert!(too_common.is_none());
    }

    #[test]
    fn values_in_the_text_may_hold_the_pattern_only_around_an_occurrence() {
        let haystack = format!("{}x = \"cat\"\ny = \"dog\"\nz = \"cat\"\n", " ".repeat(64));
        let mut found =
            ValueOccurrences::find(&Needle::new(b"cat", false), &haystack).expect("rare enough");
        let value = |text: &str| {
            let start = haystack.find(text).expect("the text holds it");
            &haystack[start..start + text.len()]
        };
        let owned = String::from("cat");

        // In order, backwards, then outside the text, which is always searched.
        assert!(found.may_occur_in(value("cat\"\ny")));
        assert!(!found.may_occur_in(value("dog")));
        assert!(found.may_occur_in(value("cat\"\n")));
        assert!(!found.may_occur_in(value("ca")));
        assert!(!found.may_occur_in(value("dog")));
        assert!(found.may_occur_in(&owned));
    }
}
