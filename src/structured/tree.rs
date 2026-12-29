//! Parsed documents as one array of nodes in document order.
//!
//! A node's descendants follow it, so its children are found by stepping over their subtrees.
//! Scalars that mean what is written are read from the text, so only others are copied.

use std::borrow::Cow;
use std::num::NonZeroU32;
use std::sync::OnceLock;

use libyaml_safer::{
    Document as YamlDocument, Node as YamlNode, NodeData as YamlNodeData, ScalarStyle,
};

use super::with_stack_room;

/// A parsed document.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Tree<'t> {
    text: &'t str,
    nodes: Vec<Node>,
    /// Values of scalars that differ from what is written.
    values: Vec<String>,
    /// The tags that nodes are written with, by node.
    tags: Vec<(u32, String)>,
    has_aliases: bool,
    repeats_anchors: bool,
    /// What [`Self::has_special_keys`] says, once it was asked.
    special_keys: OnceLock<bool>,
}

#[derive(Debug, Clone, PartialEq)]
struct Node {
    start: usize,
    end: usize,
    data: NodeData,
    /// The node after this one's descendants.
    next: u32,
}

/// What a node is.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum NodeData {
    /// A scalar whose value is its text, without the quotes around it.
    Written(ScalarStyle),
    /// A scalar whose value is at this index of [`Tree::values`].
    Read(ScalarStyle, u32),
    Sequence,
    /// Its children are keys, each before its value.
    Mapping,
    /// Stands for an earlier node, if the document names one so. That is never the root, which
    /// contains every alias.
    Alias(Option<NonZeroU32>),
}

/// A node of a [`Tree`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct NodeRef<'a, 't> {
    tree: &'a Tree<'t>,
    index: u32,
}

pub(crate) struct NodeIter<'a, 't> {
    tree: &'a Tree<'t>,
    index: u32,
    end: u32,
}

impl<'a, 't> Iterator for NodeIter<'a, 't> {
    type Item = NodeRef<'a, 't>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.index >= self.end {
            return None;
        }
        let child = NodeRef {
            tree: self.tree,
            index: self.index,
        };
        self.index = child.node().next;
        Some(child)
    }
}

/// Most values that aliases may add to a document read without libyaml, whose checks are exact
/// but slow.
const MOST_ALIASED_VALUES: usize = 1 << 15;
/// Most nesting levels with aliases followed in such a document.
const MOST_ALIASED_LEVELS: usize = 256;

impl<'t> Tree<'t> {
    /// An empty document of `text`.
    pub(super) fn with_capacity(text: &'t str, nodes: usize) -> Self {
        Self {
            text,
            nodes: Vec::with_capacity(nodes),
            values: Vec::new(),
            tags: Vec::new(),
            has_aliases: false,
            repeats_anchors: false,
            special_keys: OnceLock::new(),
        }
    }

    /// Removes every node.
    pub(super) fn clear(&mut self) {
        self.nodes.clear();
        self.values.clear();
        self.special_keys.take();
    }

    /// Removes the nodes from `node` on.
    pub(super) fn truncate(&mut self, node: u32) {
        self.nodes.truncate(node as usize);
    }

    #[inline]
    fn next_index(&self) -> u32 {
        u32::try_from(self.nodes.len()).expect("documents have fewer than 2^32 nodes")
    }

    /// Adds a node without children that spans `start..end`.
    #[inline]
    pub(super) fn push(&mut self, start: usize, end: usize, data: NodeData) -> u32 {
        let index = self.next_index();
        self.nodes.push(Node {
            start,
            end,
            data,
            next: index + 1,
        });
        index
    }

    /// Adds a scalar without text.
    pub(super) fn push_empty(&mut self, start: usize, end: usize) -> u32 {
        self.push_scalar((start, end), Cow::Borrowed(""), ScalarStyle::Plain)
    }

    /// Adds a scalar that spans `start..end`. A borrowed `value` is part of the text.
    #[inline]
    pub(super) fn push_scalar(
        &mut self,
        (start, end): (usize, usize),
        value: Cow<'t, str>,
        style: ScalarStyle,
    ) -> u32 {
        let is_written =
            matches!(value, Cow::Borrowed(_)) && value.len() + 2 * quote_len(style) == end - start;
        let data = if is_written {
            NodeData::Written(style)
        } else {
            let index = u32::try_from(self.values.len()).expect("documents have few values");
            self.values.push(value.into_owned());
            NodeData::Read(style, index)
        };
        self.push(start, end, data)
    }

    pub(super) fn push_alias(&mut self, start: usize, end: usize, node: Option<u32>) {
        self.has_aliases = true;
        self.push(start, end, NodeData::Alias(node.and_then(NonZeroU32::new)));
    }

    /// Adds a collection at `start`, whose children are the nodes added until
    /// [`Self::close`].
    pub(super) fn open(&mut self, start: usize, data: NodeData) -> u32 {
        self.push(start, start, data)
    }

    pub(super) fn close(&mut self, node: u32, end: usize) {
        let next = self.next_index();
        let node = &mut self.nodes[node as usize];
        node.end = end;
        node.next = next;
    }

    pub(super) fn tag(&mut self, node: u32, tag: String) {
        self.tags.push((node, tag));
    }

    pub(crate) fn len(&self) -> usize {
        self.nodes.len()
    }

    /// The document's root, unless it has no nodes.
    pub(crate) fn root(&self) -> Option<NodeRef<'_, 't>> {
        (!self.nodes.is_empty()).then_some(NodeRef {
            tree: self,
            index: 0,
        })
    }

    /// Every node but aliases, in document order.
    pub(crate) fn nodes(&self) -> impl Iterator<Item = NodeRef<'_, 't>> {
        (0..self.next_index())
            .map(|index| NodeRef { tree: self, index })
            .filter(|node| !matches!(node.data(), NodeData::Alias(_)))
    }

    pub(crate) fn get(&self, index: u32) -> NodeRef<'_, 't> {
        NodeRef { tree: self, index }
    }

    /// Whether some mapping has a key that is a collection, an alias, or YAML's merge key.
    pub(crate) fn has_special_keys(&self) -> bool {
        *self.special_keys.get_or_init(|| {
            self.nodes().any(|node| {
                let keys = matches!(node.data(), NodeData::Mapping)
                    .then(|| node.children().step_by(2))
                    .into_iter()
                    .flatten();
                keys.into_iter().any(|key| {
                    key.scalar()
                        .is_none_or(|key| key == ("<<", ScalarStyle::Plain))
                })
            })
        })
    }

    /// Remembers what [`Self::has_special_keys`] would find.
    pub(super) fn set_special_keys(&self, special: bool) {
        // Whoever was first found the same.
        let _ = self.special_keys.set(special);
    }

    /// Whether some node is an alias, or some anchor names several nodes.
    pub(crate) fn has_loose_names(&self) -> bool {
        self.has_aliases || self.repeats_anchors
    }

    pub(super) fn set_repeats_anchors(&mut self) {
        self.repeats_anchors = true;
    }

    /// Whether every alias stands for a node, and following aliases stays well within the limits
    /// of values and nesting that documents are held to. False for an alias to a collection that
    /// contains it. Repeated anchors are allowed when an alias follows them; the parser keeps the
    /// nearest definition before each alias.
    pub(super) fn can_follow_aliases(&self) -> bool {
        if !self.has_aliases {
            return !self.repeats_anchors;
        }
        // The values and levels each finished node stands for.
        let mut extents = vec![(1_usize, 1_usize); self.nodes.len()];
        let mut open: Vec<usize> = Vec::new();
        let finish = |extents: &mut Vec<(usize, usize)>, open: &mut Vec<usize>| {
            let Some((values, levels)) = open.pop().map(|node| extents[node]) else {
                return;
            };
            if let Some(&parent) = open.last() {
                let extent = &mut extents[parent];
                extent.0 = extent.0.saturating_add(values);
                extent.1 = extent.1.max(levels + 1);
            }
        };
        for (index, node) in self.nodes.iter().enumerate() {
            while (open.last()).is_some_and(|&parent| self.nodes[parent].next as usize <= index) {
                finish(&mut extents, &mut open);
            }
            if let NodeData::Alias(target) = node.data {
                let target = target.map(|target| target.get() as usize);
                let Some(target) = target.filter(|&at| self.nodes[at].next as usize <= index)
                else {
                    return false;
                };
                extents[index] = extents[target];
                if open.len() + extents[index].1 > MOST_ALIASED_LEVELS {
                    return false;
                }
            }
            open.push(index);
        }
        while open.len() > 1 {
            finish(&mut extents, &mut open);
        }
        extents[0].0 <= self.nodes.len() + MOST_ALIASED_VALUES
    }

    /// Copies a document that libyaml read, in which aliases are the nodes they stand for, from
    /// the `len` bytes of `text` that start at `offset`.
    pub(super) fn from_libyaml(
        document: YamlDocument,
        text: &'t str,
        (offset, len): (usize, usize),
        trim_final_newline: bool,
    ) -> Self {
        let mut copy = Copied {
            tree: Self::with_capacity(text, document.nodes.len()),
            indexes: vec![None; document.nodes.len()],
            nodes: document.nodes,
            offset,
            len,
            trim_final_newline,
        };
        if !copy.nodes.is_empty() {
            copy.add(1);
        }
        copy.tree
    }
}

/// libyaml-safer ends an indentless sequence after a following explicit key's `?` token.
pub(super) fn sequence_end_before_explicit_key(text: &str, start: usize, end: usize) -> usize {
    let bytes = text.as_bytes();
    if end == 0 || end > bytes.len() {
        return end;
    }
    let question = end - 1;
    if bytes.get(question) != Some(&b'?')
        || !matches!(
            bytes.get(question + 1).copied(),
            None | Some(b' ' | b'\t' | b'\n' | b'\r')
        )
    {
        return end;
    }
    let line_start = text[..question].rfind('\n').map_or(0, |index| index + 1);
    let sequence_line_start = text[..start].rfind('\n').map_or(0, |index| index + 1);
    if !bytes[line_start..question].iter().all(|byte| *byte == b' ')
        || question - line_start != start - sequence_line_start
    {
        return end;
    }
    question
}

/// Takes the line break off `value` that libyaml was given for a block scalar at the end of
/// `text`, unless the scalar has it anyway.
fn trim_block_scalar_newline(text: &str, start: usize, end: usize, value: &mut String) {
    let original = &text[..end];
    let header_end = original[start..].find(['\n', '\r']).unwrap_or(end - start) + start;
    let header = &original.as_bytes()[start..header_end];
    if value.ends_with('\n') && !header.contains(&b'-') && !text.ends_with('\r') {
        let last = original.rsplit(['\n', '\r']).next().unwrap_or(original);
        if last.trim().is_empty() {
            if header.contains(&b'+') {
                value.pop();
            }
        } else if value.trim_end_matches('\n').ends_with(last.trim_start()) {
            value.pop();
        }
    }
}

/// How long each quote around a scalar is.
#[inline]
fn quote_len(style: ScalarStyle) -> usize {
    usize::from(matches!(
        style,
        ScalarStyle::SingleQuoted | ScalarStyle::DoubleQuoted
    ))
}

/// A [`Tree`] being copied from libyaml's nodes.
struct Copied<'t> {
    nodes: Vec<YamlNode>,
    /// Where nodes are in the tree.
    indexes: Vec<Option<u32>>,
    tree: Tree<'t>,
    offset: usize,
    len: usize,
    trim_final_newline: bool,
}

impl Copied<'_> {
    /// Adds the node `id`, which counts from one, and its descendants.
    fn add(&mut self, id: i32) {
        let Some(at) = usize::try_from(id).ok().and_then(|id| id.checked_sub(1)) else {
            return;
        };
        let node = &mut self.nodes[at];
        let mark = |index: u64| {
            self.offset + usize::try_from(index).map_or(self.len, |at| at.min(self.len))
        };
        let reaches_end = usize::try_from(node.end_mark.index).is_ok_and(|index| index >= self.len);
        let (start, end) = (mark(node.start_mark.index), mark(node.end_mark.index));
        // Definitions come before the aliases to them.
        if let Some(node) = self.indexes[at] {
            return self.tree.push_alias(start, end, Some(node));
        }
        let end = if matches!(&node.data, YamlNodeData::Sequence { .. }) {
            sequence_end_before_explicit_key(self.tree.text, start, end)
        } else {
            end
        };
        let tag = node.tag.take();
        let (index, children) = match std::mem::take(&mut node.data) {
            YamlNodeData::NoNode => (self.tree.push_empty(start, end), Vec::new()),
            YamlNodeData::Scalar { mut value, style } => {
                if self.trim_final_newline
                    && reaches_end
                    && matches!(style, ScalarStyle::Literal | ScalarStyle::Folded)
                {
                    trim_block_scalar_newline(self.tree.text, start, end, &mut value);
                }
                let node = self
                    .tree
                    .push_scalar((start, end), Cow::Owned(value), style);
                (node, Vec::new())
            }
            YamlNodeData::Sequence { items, .. } => {
                (self.tree.open(start, NodeData::Sequence), items)
            }
            YamlNodeData::Mapping { pairs, .. } => {
                let children = pairs.iter().flat_map(|pair| [pair.key, pair.value]);
                (self.tree.open(start, NodeData::Mapping), children.collect())
            }
        };
        self.indexes[at] = Some(index);
        self.tree.tags.extend(tag.map(|tag| (index, tag)));
        if !children.is_empty() {
            with_stack_room(|| children.into_iter().for_each(|child| self.add(child)));
        }
        self.tree.close(index, end);
    }
}

impl<'a, 't> NodeRef<'a, 't> {
    fn node(self) -> &'a Node {
        &self.tree.nodes[self.index as usize]
    }

    /// The node itself, or the one that an alias stands for.
    #[inline]
    pub(crate) fn resolved(self) -> Self {
        match self.node().data {
            NodeData::Alias(Some(index)) => Self {
                index: index.get(),
                ..self
            },
            NodeData::Alias(None)
            | NodeData::Written(_)
            | NodeData::Read(..)
            | NodeData::Sequence
            | NodeData::Mapping => self,
        }
    }

    #[inline]
    pub(crate) fn is_alias(self) -> bool {
        matches!(self.data(), NodeData::Alias(_))
    }

    pub(crate) fn index(self) -> u32 {
        self.index
    }

    pub(crate) fn data(self) -> NodeData {
        self.node().data
    }

    pub(crate) fn tree_has_special_keys(self) -> bool {
        self.tree.has_special_keys()
    }

    /// The start and end of the node in the text.
    pub(crate) fn span(self) -> (usize, usize) {
        (self.node().start, self.node().end)
    }

    pub(crate) fn text(self) -> &'t str {
        self.tree.text
    }

    pub(crate) fn value_budget(self) -> usize {
        self.tree.len().saturating_mul(64).max(1 << 16)
    }

    fn tag_entry(self) -> Option<&'a (u32, String)> {
        let tags = &self.tree.tags;
        let at = tags.binary_search_by_key(&self.index, |&(node, _)| node);
        at.ok().map(|at| &tags[at])
    }

    /// The tag that the node is written with, or a standard one.
    pub(crate) fn tag(self) -> Option<&'a str> {
        self.tag_entry().map(|entry| entry.1.as_str())
    }

    /// The value of a scalar and how it is written.
    #[inline]
    pub(crate) fn scalar(self) -> Option<(&'a str, ScalarStyle)> {
        match self.data() {
            NodeData::Written(style) => {
                let (start, end) = self.span();
                let quote = quote_len(style);
                Some((&self.tree.text[start + quote..end - quote], style))
            }
            NodeData::Read(style, index) => {
                Some((self.tree.values[index as usize].as_str(), style))
            }
            NodeData::Sequence | NodeData::Mapping | NodeData::Alias(_) => None,
        }
    }

    /// The nodes right below this one, aliases included.
    #[inline]
    pub(crate) fn children(self) -> NodeIter<'a, 't> {
        NodeIter {
            tree: self.tree,
            index: self.index + 1,
            end: self.node().next,
        }
    }

    /// The items of a sequence, with aliases followed.
    pub(crate) fn items(self) -> impl Iterator<Item = Self> + use<'a, 't> {
        self.children().map(Self::resolved)
    }

    /// The keys and values of a mapping, aliases included.
    #[inline]
    pub(crate) fn written_pairs(self) -> impl Iterator<Item = (Self, Self)> + use<'a, 't> {
        let mut children = self.children();
        std::iter::from_fn(move || Some((children.next()?, children.next()?)))
    }

    /// The keys and values of a mapping, with aliases followed.
    #[inline]
    pub(crate) fn pairs(self) -> impl Iterator<Item = (Self, Self)> + use<'a, 't> {
        let pairs = self.written_pairs();
        pairs.map(|(key, value)| (key.resolved(), value.resolved()))
    }
}
