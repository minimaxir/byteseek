use std::{borrow::Cow, cell::Cell, ops::Range};

use serde::de::DeserializeOwned;

use hashbrown::HashSet;
use libyaml_safer::ScalarStyle;
use rayon::prelude::*;
use smallvec::SmallVec;

use super::collector::MatchCollector;
use super::json_marks::select::Selector;
use super::tree::{NodeData, NodeIter, NodeRef, Tree};
use super::value::{is_yaml_merge_key, key_text, mapping_entries};
use super::value_de::{Shape, ValueDeError, ValueDeserializer, ValueNode};
use super::yaml_scalar::yaml_scalar;
use super::yaml_stream::{YamlStream, read_with_libyaml};
use super::{StructuredEngine, value_walk, with_stack_room};
use crate::{SearchConfig, SearchError, StructuredMatchKind, StructuredMode};

const DOCUMENTS_PER_BATCH: usize = 256;
const NODES_PER_TASK: usize = 1024;
const PARALLEL_NODES: usize = 4096;
#[derive(Debug)]
pub(crate) enum YamlValuesError<E> {
    Search(SearchError),
    Visit(E),
}
impl<E> From<SearchError> for YamlValuesError<E> {
    fn from(error: SearchError) -> Self {
        Self::Search(error)
    }
}
pub(crate) type YamlItems<'a, 't> =
    std::iter::Map<NodeIter<'a, 't>, fn(NodeRef<'a, 't>) -> NodeRef<'a, 't>>;

pub(crate) enum YamlEntries<'a, 't> {
    Pure(NodeIter<'a, 't>, &'a str),
    Merged(std::vec::IntoIter<(Cow<'a, str>, NodeRef<'a, 't>)>),
}

impl<'a, 't> YamlEntries<'a, 't> {
    fn new(node: NodeRef<'a, 't>, text: &'a str) -> (usize, Self) {
        if !node.tree_has_special_keys() {
            let size = node.children().count() / 2;
            return (size, Self::Pure(node.children(), text));
        }
        let entries = mapping_entries(node, text, false)
            .map(|(key, child)| (Cow::Borrowed(key), child))
            .collect::<Vec<_>>();
        let size = entries.len();
        (size, Self::Merged(entries.into_iter()))
    }
}

impl<'a, 't> Iterator for YamlEntries<'a, 't> {
    type Item = (Cow<'a, str>, NodeRef<'a, 't>);

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Pure(children, text) => {
                let key = children.next()?.resolved();
                let value = children.next()?.resolved();
                Some((Cow::Borrowed(key_text(key, text)), value))
            }
            Self::Merged(entries) => entries.next(),
        }
    }
}

impl<'a, 't> ValueNode<'a> for NodeRef<'a, 't>
where
    't: 'a,
{
    type List = YamlItems<'a, 't>;
    type Table = YamlEntries<'a, 't>;

    fn is_collection(self) -> bool {
        matches!(
            self.resolved().data(),
            NodeData::Sequence | NodeData::Mapping
        )
    }

    fn shape(self) -> Result<Shape<'a, Self>, ValueDeError> {
        let node = self.resolved();
        match node.data() {
            NodeData::Sequence => Ok(Shape::List(
                node.children().map(NodeRef::resolved as fn(_) -> _),
            )),
            NodeData::Mapping => {
                let (size, entries) = YamlEntries::new(node, node.text());
                Ok(Shape::Table(size, entries))
            }
            NodeData::Written(_) | NodeData::Read(..) | NodeData::Alias(_) => {
                yaml_scalar(node, node.text())
                    .map_err(|error| {
                        let name = error.tag.rsplit(':').next().unwrap_or(&error.tag);
                        ValueDeError::new(format!("invalid value for !!{name}")).at(error.span)
                    })?
                    .shape()
            }
        }
    }

    fn span(self) -> (usize, usize) {
        self.span()
    }

    fn written(self) -> Option<Cow<'a, str>> {
        self.resolved()
            .scalar()
            .map(|(text, _)| Cow::Borrowed(text))
    }
}
fn repeated_key(key: NodeRef<'_, '_>, name: &str) -> SearchError {
    let (start, end) = key.span();
    SearchError::StructuredParse {
        mode: StructuredMode::Yaml,
        message: format!("duplicate key {name:?} at bytes {start}..{end}"),
    }
}
fn validate_range(tree: &Tree<'_>, text: &str, range: Range<usize>) -> Result<bool, SearchError> {
    let mut hashed = HashSet::new();
    let mut special = false;
    for index in range {
        let node = tree.get(index as u32);
        if node.data() != NodeData::Mapping {
            continue;
        }
        let mut small = SmallVec::<[&str; 16]>::new();
        let mut large = false;
        for (key, _) in node.written_pairs() {
            special |= key
                .scalar()
                .is_none_or(|key| key == ("<<", ScalarStyle::Plain));
            let key = key.resolved();
            if is_yaml_merge_key(key) {
                continue;
            }
            let name = key_text(key, text);
            if !large && small.len() < 16 {
                if small.contains(&name) {
                    return Err(repeated_key(key, name));
                }
                small.push(name);
                continue;
            }
            if !large {
                large = true;
                hashed.clear();
                hashed.extend(small.drain(..));
            }
            if !hashed.insert(name) {
                return Err(repeated_key(key, name));
            }
        }
    }
    Ok(special)
}
fn validate_tree(tree: &Tree<'_>, text: &str) -> Result<bool, SearchError> {
    let len = tree.len();
    if len < PARALLEL_NODES {
        return validate_range(tree, text, 0..len);
    }
    let special = (0..len.div_ceil(NODES_PER_TASK))
        .into_par_iter()
        .map(|task| {
            let start = task * NODES_PER_TASK;
            validate_range(tree, text, start..(start + NODES_PER_TASK).min(len))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(special.into_iter().any(|special| special))
}

struct Document<'t> {
    tree: Tree<'t>,
    span: Range<usize>,
    index: usize,
    is_stream: bool,
    fast: bool,
}

struct Values<'e, 't> {
    engine: &'e StructuredEngine,
    text: &'t str,
    config: SearchConfig,
    limit: usize,
    visited: usize,
    selector: Option<Selector>,
    objects: bool,
}
impl<'e, 't> Values<'e, 't> {
    fn tree<E>(
        &mut self,
        document: Document<'t>,
        visit: &mut impl FnMut(NodeRef<'_, 't>, &'t str) -> Result<(), E>,
    ) -> Result<(), YamlValuesError<E>> {
        let special_keys = validate_tree(&document.tree, self.text)?;
        document.tree.set_special_keys(special_keys);
        if self.visited >= self.limit {
            return Ok(());
        }
        let Some(root) = document.tree.root() else {
            return Ok(());
        };
        let remaining = self.limit - self.visited;
        if self.objects {
            let nodes = self.engine.yaml_predicate_objects(
                &document.tree,
                self.text,
                self.config,
                remaining,
            )?;
            for node in nodes {
                visit(document.tree.get(node), self.text).map_err(YamlValuesError::Visit)?;
                self.visited += 1;
            }
            return Ok(());
        }
        if let (Some(selector), false) = (self.selector.as_ref(), document.is_stream)
            && (document.fast || !document.tree.has_loose_names())
            && !special_keys
        {
            let nodes = value_walk::items(root, selector, remaining).map_err(|error| {
                SearchError::StructuredParse {
                    mode: StructuredMode::Yaml,
                    message: error.to_string(),
                }
            })?;
            for node in nodes {
                visit(node, self.text).map_err(YamlValuesError::Visit)?;
                self.visited += 1;
            }
            return Ok(());
        }

        let skips_aliases = !document.is_stream
            && !self.text.starts_with("---")
            && document.fast
            && self.engine.fast_query_kind() == Some(StructuredMatchKind::Value)
            && document.tree.has_loose_names()
            && !special_keys;
        let mut collector = MatchCollector::new_values(
            self.engine,
            (self.text, document.span),
            self.config,
            remaining,
        );
        collector.skips_aliases = skips_aliases;
        with_stack_room(|| {
            collector.visit_document(&document.tree, document.is_stream.then_some(document.index))
        })?;
        let (_, nodes) = collector.finish_with_nodes(remaining);
        for node in nodes {
            let node = node.ok_or_else(|| SearchError::StructuredParse {
                mode: StructuredMode::Yaml,
                message: "a YAML match has no node".to_owned(),
            })?;
            visit(document.tree.get(node), self.text).map_err(YamlValuesError::Visit)?;
            self.visited += 1;
        }
        Ok(())
    }

    fn fast<E>(
        &mut self,
        stream: &YamlStream<'t>,
        spans: &[Range<usize>],
        visit: &mut impl FnMut(NodeRef<'_, 't>, &'t str) -> Result<(), E>,
    ) -> Result<(), YamlValuesError<E>> {
        let is_stream = spans.len() > 1;
        for (batch, spans) in spans.chunks(DOCUMENTS_PER_BATCH).enumerate() {
            let parsed = spans
                .par_iter()
                .map(|span| with_stack_room(|| stream.document_checked(span.clone())))
                .collect::<Vec<_>>();
            for (offset, document) in parsed.into_iter().enumerate() {
                let (tree, fast) = document?;
                let Some(tree) = tree else {
                    continue;
                };
                self.tree(
                    Document {
                        tree,
                        span: spans[offset].clone(),
                        index: batch * DOCUMENTS_PER_BATCH + offset,
                        is_stream,
                        fast,
                    },
                    visit,
                )?;
            }
        }
        Ok(())
    }

    fn libyaml<E>(
        &mut self,
        visit: &mut impl FnMut(NodeRef<'_, 't>, &'t str) -> Result<(), E>,
    ) -> Result<(), YamlValuesError<E>> {
        let text = self.text;
        let mut pending: Option<(usize, Tree<'t>)> = None;
        let mut count = 0;
        let mut visit_error = None;
        let read = read_with_libyaml(text, 0..text.len(), |tree| {
            if let Some((document, previous)) = pending.take() {
                let result = self.tree(
                    Document {
                        tree: previous,
                        span: 0..text.len(),
                        index: document,
                        is_stream: true,
                        fast: false,
                    },
                    visit,
                );
                if let Err(error) = result {
                    match error {
                        YamlValuesError::Visit(error) => {
                            visit_error = Some(error);
                            return Ok(false);
                        }
                        YamlValuesError::Search(error) => return Err(error),
                    }
                }
            }
            pending = Some((count, tree));
            count += 1;
            Ok(true)
        });
        if let Some(error) = visit_error {
            return Err(YamlValuesError::Visit(error));
        }
        read?;
        if let Some((document, tree)) = pending {
            self.tree(
                Document {
                    tree,
                    span: 0..text.len(),
                    index: document,
                    is_stream: count > 1,
                    fast: false,
                },
                visit,
            )?;
        }
        Ok(())
    }
}
pub(crate) fn yaml_values_mode<'t, E>(
    engine: &StructuredEngine,
    text: &'t str,
    config: SearchConfig,
    limit: usize,
    objects: bool,
    mut visit: impl FnMut(NodeRef<'_, 't>, &'t str) -> Result<(), E>,
) -> Result<(), YamlValuesError<E>> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let stream = YamlStream::new(text);
    let mut values = Values {
        engine,
        text,
        config,
        limit,
        visited: 0,
        selector: engine.value_paths().and_then(Selector::new),
        objects,
    };
    match stream.spans() {
        Some(spans) => values.fast(&stream, &spans, &mut visit),
        None => values.libyaml(&mut visit),
    }
}
pub(crate) fn read_values<T>(
    engine: &StructuredEngine,
    text: &str,
    config: SearchConfig,
    limit: usize,
) -> Result<Vec<T>, SearchError>
where
    T: DeserializeOwned,
{
    let mut values = Vec::new();
    let result = yaml_values(engine, text, config, limit, |node, _| {
        let budget = Cell::new(node.value_budget());
        let value =
            T::deserialize(ValueDeserializer::new(node, Some(&budget))).map_err(|error| {
                let (start, end) = error.span().unwrap_or_else(|| node.span());
                SearchError::StructuredParse {
                    mode: StructuredMode::Yaml,
                    message: format!("can't read the value at bytes {start}..{end}: {error}"),
                }
            })?;
        values.push(value);
        Ok(())
    });
    match result {
        Ok(()) => Ok(values),
        Err(YamlValuesError::Search(error) | YamlValuesError::Visit(error)) => Err(error),
    }
}

pub(crate) fn yaml_values<'t, E>(
    engine: &StructuredEngine,
    text: &'t str,
    config: SearchConfig,
    limit: usize,
    visit: impl FnMut(NodeRef<'_, 't>, &'t str) -> Result<(), E>,
) -> Result<(), YamlValuesError<E>> {
    yaml_values_mode(engine, text, config, limit, false, visit)
}

#[cfg(test)]
mod tests;
