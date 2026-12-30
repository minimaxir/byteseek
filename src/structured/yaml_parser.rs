//! Reads YAML into [`Tree`]s straight from its bytes.
//!
//! libyaml decodes a document into characters and tokens, one at a time. Reading lines and
//! borrowing scalars from the text instead is many times faster, and gives the same nodes with
//! the same spans. Syntax that is rare, and anything that libyaml might reject, is left to it, so
//! errors are always its own.

use std::borrow::Cow;
use std::ops::Range;

use hashbrown::HashMap;
use libyaml_safer::ScalarStyle;
use memchr::{memchr, memchr2, memchr3};

use super::tree::{NodeData, Tree};
use super::value::MAX_NESTING;

/// Deepest nesting read here. Reading recurses per level.
const MAX_DEPTH: usize = 200;
/// Most bytes between the start of a key and its colon, as the YAML specification limits them.
const MAX_KEY_LEN: usize = 1024;

/// Whether `text` only has characters that this parser reads as libyaml does: no control
/// characters, which YAML forbids, no byte order marks past the start, and no line breaks other
/// than `\n` and `\r\n`.
pub(super) fn has_plain_characters(text: &str) -> bool {
    const BLOCK: usize = 128;
    let bytes = text.as_bytes();
    let is_odd = |byte: u8, next: u8, after: u8| {
        let control = (byte < b' ') & (byte != b'\n') & (byte != b'\t') & (byte != b'\r');
        let lone_return = (byte == b'\r') & (next != b'\n');
        // U+0080 to U+009F, U+2028 and U+2029, then U+FEFF, U+FFFE, and U+FFFF.
        let c1 = (byte == 0xC2) & (next < 0xA0);
        let separator = (byte == 0xE2) & (next == 0x80) & ((after == 0xA8) | (after == 0xA9));
        let mark = (byte == 0xEF) & (next == 0xBB) & (after == 0xBF);
        let noncharacter = (byte == 0xEF) & (next == 0xBF) & (after >= 0xBE);
        control | (byte == 0x7F) | lone_return | c1 | separator | mark | noncharacter
    };
    let mut start = 0;
    while let Some(window) = bytes.get(start..start + BLOCK + 2) {
        let triples = window.iter().zip(&window[1..]).zip(&window[2..]);
        // `|` rather than `any` keeps the loop free of branches, so it vectorizes.
        if triples.fold(false, |odd, ((&byte, &next), &after)| {
            odd | is_odd(byte, next, after)
        }) {
            return false;
        }
        start += BLOCK;
    }
    let rest = &bytes[start..];
    let at = |index: usize| rest.get(index).copied().unwrap_or(0);
    !(0..rest.len()).any(|index| is_odd(rest[index], at(index + 1), at(index + 2)))
}

/// Whether `text` may exceed the YAML collection-depth limit. This is deliberately conservative:
/// brackets in quoted text can cause an extra event scan, but cannot hide a deep document.
pub(super) fn yaml_may_exceed_nesting(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut openings = 0;
    let mut indentation = 0;
    let mut compact_markers = 0;
    let mut prefix = true;
    let mut after_dash = false;
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if matches!(byte, b'\n' | b'\r') {
            indentation = 0;
            compact_markers = 0;
            prefix = true;
            after_dash = false;
            index += 1;
            continue;
        }
        if matches!(byte, b'[' | b'{') {
            openings += 1;
            if openings >= MAX_NESTING {
                return true;
            }
        }
        if prefix {
            if matches!(byte, b' ' | b'\t') {
                if !after_dash && byte == b' ' {
                    indentation += 1;
                    if indentation >= MAX_NESTING - 1 {
                        return true;
                    }
                }
                index += 1;
                continue;
            }
            if byte == b'-' && matches!(bytes.get(index + 1), Some(b' ' | b'\t')) {
                compact_markers += 1;
                if compact_markers >= MAX_NESTING {
                    return true;
                }
                after_dash = true;
                index += 1;
                continue;
            }
            prefix = false;
        }
        index += 1;
    }
    false
}

/// Starts of the documents of the YAML stream `text`: the stream's start, then each line that
/// starts with a `---` marker, which no syntax can hold as text.
pub(super) fn document_starts(text: &str) -> Vec<usize> {
    let bytes = text.as_bytes();
    let is_marker = |start: usize| {
        bytes[start..].starts_with(b"---") && is_blank_or_end(bytes.get(start + 3).copied())
    };
    let markers = memchr::memmem::find_iter(bytes, b"\n---").map(|newline| newline + 1);
    let mut starts: Vec<_> = std::iter::once(0)
        .chain(markers.filter(|&start| is_marker(start)))
        .collect();
    // Comments, directives, and blank lines before the first marker belong to its document.
    if let Some(&first) = starts.get(1)
        && text[..first].lines().all(|line| {
            let content = line.trim_start_matches(' ');
            content.is_empty() || content.starts_with('#') || line.starts_with('%')
        })
    {
        starts.remove(1);
    }
    starts
}

/// Reads the document at `span` of `text`, which [`document_starts`] found and
/// [`has_plain_characters`] accepted.
///
/// # Returns
///
/// The document, without nodes if there is none, or `None` when it is libyaml's to read. Its
/// aliases can only be followed if [`Tree::can_follow_aliases`].
pub(super) fn parse_yaml_document(text: &str, span: Range<usize>) -> Option<Tree<'_>> {
    let Range { start, end } = span;
    let text = &text[..end];
    let mut parser = Parser {
        text,
        bytes: text.as_bytes(),
        pos: start,
        line_start: start,
        may_start_key: true,
        depth: 0,
        tree: Tree::with_capacity(text, (end - start) / 24),
        anchors: HashMap::new(),
    };
    parser.document()?;
    Some(parser.tree)
}

fn is_blank_or_end(byte: Option<u8>) -> bool {
    matches!(byte, None | Some(b' ' | b'\n' | b'\t' | b'\r'))
}

/// An anchor and a tag before a node.
#[derive(Default)]
struct Properties<'t> {
    anchor: Option<&'t str>,
    tag: Option<String>,
    /// Where the last of them ends.
    end: usize,
}

impl Properties<'_> {
    fn is_empty(&self) -> bool {
        self.anchor.is_none() && self.tag.is_none()
    }
}

/// A scalar's end in the text, its value, and its style.
struct Scalar<'t> {
    end: usize,
    value: Cow<'t, str>,
    style: ScalarStyle,
    /// It started on an earlier line than it ended, so it can't be a key.
    spans_lines: bool,
}

struct Parser<'t> {
    text: &'t str,
    bytes: &'t [u8],
    pos: usize,
    /// Start of the line `pos` is on.
    line_start: usize,
    /// A key or `- ` may start at `pos` in a block collection: only indentation and dashes come
    /// before it on its line.
    may_start_key: bool,
    depth: usize,
    tree: Tree<'t>,
    anchors: HashMap<&'t str, u32>,
}

impl<'t> Parser<'t> {
    fn byte(&self, at: usize) -> Option<u8> {
        self.bytes.get(at).copied()
    }

    /// The column of `pos`, exact where only indentation, dashes, anchors, or tags precede it.
    fn column(&self) -> isize {
        // Slices are at most `isize::MAX` long.
        (self.pos - self.line_start) as isize
    }

    /// Whether a `---` or `...` marker is at `at`, the start of a line.
    fn is_marker(&self, at: usize) -> bool {
        let rest = &self.bytes[at..];
        (rest.starts_with(b"---") || rest.starts_with(b"...")) && is_blank_or_end(self.byte(at + 3))
    }

    /// Whether the document ends at `pos`, the start of a token.
    fn is_at_end(&self) -> bool {
        self.pos == self.bytes.len() || (self.pos == self.line_start && self.is_marker(self.pos))
    }

    fn is_at_entry(&self) -> bool {
        self.byte(self.pos) == Some(b'-') && is_blank_or_end(self.byte(self.pos + 1))
    }

    /// Moves to the next token, past blanks, comments, and line breaks. `None` at a tab where
    /// only spaces may indent.
    #[inline]
    fn skip_to_token(&mut self, in_flow: bool) -> Option<()> {
        loop {
            match self.byte(self.pos) {
                Some(b' ') => self.pos += 1,
                Some(b'\n') => {
                    self.pos += 1;
                    self.line_start = self.pos;
                    self.may_start_key |= !in_flow;
                }
                Some(b'\t') if in_flow || !self.may_start_key => self.pos += 1,
                Some(b'\t') => return None,
                // A line feed follows.
                Some(b'\r') => self.pos += 1,
                Some(b'#') => self.pos = self.line_end(self.pos),
                Some(_) | None => return Some(()),
            }
        }
    }

    fn line_end(&self, from: usize) -> usize {
        memchr(b'\n', &self.bytes[from..]).map_or(self.bytes.len(), |offset| from + offset)
    }

    /// Moves past a directive for a version of YAML that reads the same, if one is at `pos`.
    fn skip_version(&mut self) -> bool {
        let line = &self.bytes[self.pos..self.line_end(self.pos)];
        let is_version = [b"%YAML 1.1".as_slice(), b"%YAML 1.2"].contains(&line.trim_ascii_end());
        if is_version {
            self.pos += line.len();
        }
        is_version
    }

    fn document(&mut self) -> Option<()> {
        self.skip_to_token(false)?;
        if self.pos == self.bytes.len() {
            return Some(());
        }
        let has_version = self.pos == self.line_start && self.skip_version();
        if has_version {
            self.skip_to_token(false)?;
            if !self.bytes[self.pos..].starts_with(b"---") || !self.is_at_end() {
                return None;
            }
        }
        if self.pos == self.line_start && self.is_marker(self.pos) {
            if self.byte(self.pos) == Some(b'.') {
                return None;
            }
            self.pos += 3;
            self.may_start_key = false;
            self.skip_to_token(false)?;
        }
        if self.is_at_end() {
            self.tree.push_empty(self.pos, self.pos);
        } else {
            self.block_node(-1, false, self.pos)?;
            self.skip_to_token(false)?;
        }
        while self.pos == self.line_start && self.bytes[self.pos..].starts_with(b"...") {
            if !self.is_marker(self.pos) {
                return None;
            }
            self.pos += 3;
            self.may_start_key = false;
            self.skip_to_token(false)?;
        }
        (self.pos == self.bytes.len()).then_some(())
    }

    /// Reads the node at `pos`, a token inside the collection indented by `indent`. In a
    /// mapping's value, a sequence may be `indentless`: no deeper than the mapping. A node that
    /// isn't there is an empty scalar at `empty_at`.
    fn block_node(&mut self, indent: isize, indentless: bool, empty_at: usize) -> Option<()> {
        let start = self.pos;
        let line = self.line_start;
        let key_may_follow = self.may_start_key;
        let mut properties = Properties::default();
        if matches!(self.byte(start), Some(b'&' | b'!')) && self.column() > indent {
            properties = self.properties(false)?;
        }

        let column = self.column();
        let is_entry = self.is_at_entry();
        let is_absent =
            self.is_at_end() || column < indent || (column == indent && !(indentless && is_entry));
        if is_absent {
            if properties.is_empty() {
                self.tree.push_empty(empty_at, empty_at);
            } else {
                let node = self.tree.push_empty(start, properties.end);
                self.name(node, properties);
            }
            return Some(());
        }
        if self.depth == MAX_DEPTH {
            return None;
        }

        match self.byte(self.pos)? {
            b'-' if is_entry => {
                if !self.may_start_key {
                    return None;
                }
                self.depth += 1;
                self.block_sequence(start, properties, column == indent)?;
                self.depth -= 1;
            }
            b'[' | b'{' => {
                self.flow_collection(start, properties)?;
                self.may_start_key = false;
            }
            b'*' => {
                if !properties.is_empty() {
                    return None;
                }
                self.alias()?;
                self.may_start_key = false;
            }
            b'|' | b'>' => {
                let scalar = self.block_scalar(indent)?;
                self.push_scalar(start, scalar, properties);
                self.may_start_key = true;
            }
            b'?' if is_blank_or_end(self.byte(self.pos + 1)) => {
                if !self.may_start_key || !properties.is_empty() {
                    return None;
                }
                self.explicit_block_mapping(start, column)?;
            }
            _ => {
                let same_line = self.line_start == line;
                // Properties on the line of a key are the key's.
                let (key_start, may_be_key) = if properties.is_empty() || !same_line {
                    (self.pos, self.may_start_key)
                } else {
                    (start, key_may_follow)
                };
                let key_line = self.line_start;
                let scalar = self.scalar(indent + 1, false)?;
                self.may_start_key = false;
                let Some(colon) = self.colon_after(&scalar) else {
                    self.push_scalar(start, scalar, properties);
                    return Some(());
                };
                if !may_be_key || scalar.spans_lines || colon - key_start > MAX_KEY_LEN {
                    return None;
                }
                let (mapping, key) = if key_start == start {
                    (Properties::default(), properties)
                } else {
                    (properties, Properties::default())
                };
                self.depth += 1;
                let column = (key_start - key_line) as isize;
                let node = self.tree.open(start, NodeData::Mapping);
                self.name(node, mapping);
                self.push_scalar(key_start, scalar, key);
                self.pos = colon + 1;
                self.may_start_key = false;
                self.block_mapping(node, column, colon)?;
                self.depth -= 1;
            }
        }
        Some(())
    }

    /// Reads a block mapping whose first key uses the explicit `?` indicator. Only a single-line
    /// scalar key and a colon on the following line are accepted; more complex keys stay with
    /// libyaml.
    // Explicit keys are rare; keep their fallback out of the normal mapping path.
    #[cold]
    #[inline(never)]
    fn explicit_block_mapping(&mut self, start: usize, column: isize) -> Option<()> {
        let question_line = self.line_start;
        self.pos += 1;
        self.skip_to_token(false)?;
        if self.line_start != question_line {
            return None;
        }
        let key_start = self.pos;
        let scalar = self.scalar(column + 1, false)?;
        if self.line_start != question_line || scalar.spans_lines {
            return None;
        }
        self.skip_to_token(false)?;
        let colon = self.pos;
        if self.column() != column
            || self.byte(colon) != Some(b':')
            || !is_blank_or_end(self.byte(colon + 1))
        {
            return None;
        }
        if self.depth == MAX_DEPTH {
            return None;
        }
        self.depth += 1;
        let node = self.tree.open(start, NodeData::Mapping);
        self.push_scalar(key_start, scalar, Properties::default());
        self.pos = colon + 1;
        self.may_start_key = true;
        self.block_mapping(node, column, colon)?;
        self.depth -= 1;
        Some(())
    }

    /// The colon that makes `scalar`, which ends at or before `pos`, a key.
    #[inline]
    fn colon_after(&self, scalar: &Scalar) -> Option<usize> {
        let mut at = scalar.end;
        while matches!(self.byte(at), Some(b' ' | b'\t')) {
            at += 1;
        }
        (self.byte(at) == Some(b':') && is_blank_or_end(self.byte(at + 1))).then_some(at)
    }

    /// Reads the rest of the block mapping `node` at `column`, from its first key's `colon`.
    #[inline]
    fn block_mapping(&mut self, node: u32, column: isize, mut colon: usize) -> Option<()> {
        loop {
            self.skip_to_token(false)?;
            self.block_node(column, true, colon + 1)?;
            self.skip_to_token(false)?;
            if self.is_at_end() || self.column() < column {
                break;
            }
            if self.column() > column || !self.may_start_key || self.is_at_entry() {
                return None;
            }

            let start = self.pos;
            let line = self.line_start;
            let mut properties = Properties::default();
            if matches!(self.byte(start), Some(b'&' | b'!')) {
                properties = self.properties(false)?;
            }
            let scalar = self.scalar(column + 1, false)?;
            colon = self.colon_after(&scalar)?;
            if self.line_start != line || scalar.spans_lines || colon - start > MAX_KEY_LEN {
                return None;
            }
            self.push_scalar(start, scalar, properties);
            self.pos = colon + 1;
            self.may_start_key = false;
        }
        self.tree.close(node, self.pos);
        Some(())
    }

    /// Reads the block sequence whose first dash is at `pos`.
    fn block_sequence(
        &mut self,
        start: usize,
        properties: Properties<'t>,
        indentless: bool,
    ) -> Option<()> {
        let column = self.column();
        let node = self.tree.open(start, NodeData::Sequence);
        self.name(node, properties);
        loop {
            self.pos += 1;
            let empty_at = self.pos;
            self.may_start_key = true;
            self.skip_to_token(false)?;
            self.block_node(column, false, empty_at)?;
            self.skip_to_token(false)?;
            if self.is_at_end() || self.column() < column {
                break;
            }
            if self.column() > column || !self.may_start_key {
                return None;
            }
            if !self.is_at_entry() {
                // A key of the mapping that holds the sequence ends it.
                if indentless {
                    break;
                }
                return None;
            }
        }
        self.tree.close(node, self.pos);
        Some(())
    }

    /// Reads the flow collection at `pos`.
    fn flow_collection(&mut self, start: usize, properties: Properties<'t>) -> Option<()> {
        if self.depth == MAX_DEPTH {
            return None;
        }
        self.depth += 1;
        let (data, close) = match self.byte(self.pos)? {
            b'[' => (NodeData::Sequence, b']'),
            _ => (NodeData::Mapping, b'}'),
        };
        let is_mapping = close == b'}';
        let node = self.tree.open(start, data);
        self.name(node, properties);
        self.pos += 1;
        loop {
            self.skip_in_flow()?;
            if self.byte(self.pos)? == close {
                break;
            }
            let (key_start, key_line) = (self.pos, self.line_start);
            self.flow_node()?;
            self.skip_in_flow()?;
            if self.byte(self.pos)? == b':' {
                let is_key = self.line_start == key_line && self.pos - key_start <= MAX_KEY_LEN;
                if !is_mapping || !is_key {
                    return None;
                }
                self.pos += 1;
                self.skip_in_flow()?;
                if matches!(self.byte(self.pos)?, b',' | b'}') {
                    self.tree.push_empty(self.pos, self.pos);
                } else {
                    self.flow_node()?;
                    self.skip_in_flow()?;
                }
            } else if is_mapping {
                self.tree.push_empty(self.pos, self.pos);
            }
            match self.byte(self.pos)? {
                b',' => self.pos += 1,
                byte if byte == close => break,
                _ => return None,
            }
        }
        self.pos += 1;
        self.tree.close(node, self.pos);
        self.depth -= 1;
        Some(())
    }

    /// Moves to the next token of a flow collection, which neither markers nor directives are.
    #[inline]
    fn skip_in_flow(&mut self) -> Option<()> {
        self.skip_to_token(true)?;
        let starts_line = self.pos == self.line_start;
        (!starts_line || !(self.is_marker(self.pos) || self.byte(self.pos) == Some(b'%')))
            .then_some(())
    }

    /// Reads the node at `pos` in a flow collection.
    fn flow_node(&mut self) -> Option<()> {
        let start = self.pos;
        let properties = if matches!(self.byte(start), Some(b'&' | b'!')) {
            self.properties(true)?
        } else {
            Properties::default()
        };
        match self.byte(self.pos)? {
            b'[' | b'{' => self.flow_collection(start, properties),
            b'*' if properties.is_empty() => self.alias(),
            b',' | b':' | b']' | b'}' if !properties.is_empty() => {
                let node = self.tree.push_empty(start, properties.end);
                self.name(node, properties);
                Some(())
            }
            _ => {
                let scalar = self.scalar(0, true)?;
                self.push_scalar(start, scalar, properties);
                Some(())
            }
        }
    }

    /// Reads the anchor and tag at `pos`, in either order, and moves to the token after them.
    #[cold]
    fn properties(&mut self, in_flow: bool) -> Option<Properties<'t>> {
        let mut properties = Properties::default();
        let line = self.line_start;
        loop {
            match self.byte(self.pos) {
                Some(b'&' | b'!') if self.line_start != line => return None,
                Some(b'&') if properties.anchor.is_none() => {
                    properties.anchor = Some(self.anchor_name()?);
                }
                Some(b'!') if properties.tag.is_none() => properties.tag = Some(self.tag(in_flow)?),
                Some(b'&' | b'!') => return None,
                _ => return Some(properties),
            }
            properties.end = self.pos;
            // Both count only up to the end of the document.
            self.may_start_key = false;
            self.skip_to_token(in_flow)?;
            if self.is_at_end() {
                return Some(properties);
            }
        }
    }

    /// Reads the name after the `&` or `*` at `pos`.
    fn anchor_name(&mut self) -> Option<&'t str> {
        let start = self.pos + 1;
        let is_name = |byte: &u8| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-');
        let len = self.bytes[start..].iter().take_while(|&byte| is_name(byte));
        let end = start + len.count();
        self.pos = end;
        let ends = is_blank_or_end(self.byte(end)) || matches!(self.bytes[end], b',' | b']' | b'}');
        (end > start && ends).then(|| &self.text[start..end])
    }

    /// Reads the tag at `pos`: `!name` or `!!name`.
    fn tag(&mut self, in_flow: bool) -> Option<String> {
        let start = self.pos + 1;
        let (prefix, start) = match self.byte(start) {
            Some(b'!') => ("tag:yaml.org,2002:", start + 1),
            _ => ("!", start),
        };
        let is_name = |byte: &u8| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b'/' | b':')
        };
        let len = self.bytes[start..].iter().take_while(|&byte| is_name(byte));
        let end = start + len.count();
        self.pos = end;
        let ends = is_blank_or_end(self.byte(end)) || (in_flow && self.bytes[end] == b',');
        (end > start && ends).then(|| format!("{prefix}{}", &self.text[start..end]))
    }

    fn alias(&mut self) -> Option<()> {
        let start = self.pos;
        let name = self.anchor_name()?;
        // An anchor may be repeated, and an alias stands for the last one before it.
        let node = self.anchors.get(name).copied();
        self.tree.push_alias(start, self.pos, node);
        Some(())
    }

    /// Gives `node` its anchor and tag.
    #[inline]
    fn name(&mut self, node: u32, properties: Properties<'t>) {
        if let Some(anchor) = properties.anchor
            && self.anchors.insert(anchor, node).is_some()
        {
            self.tree.set_repeats_anchors();
        }
        if let Some(tag) = properties.tag {
            self.tree.tag(node, tag);
        }
    }

    #[inline]
    fn push_scalar(&mut self, start: usize, scalar: Scalar<'t>, properties: Properties<'t>) {
        let span = (start, scalar.end);
        let node = self.tree.push_scalar(span, scalar.value, scalar.style);
        self.name(node, properties);
    }

    /// Reads the plain or quoted scalar at `pos`, whose later lines are indented by at least
    /// `min_column` outside flow collections, and moves to its end.
    #[inline]
    fn scalar(&mut self, min_column: isize, in_flow: bool) -> Option<Scalar<'t>> {
        let scalar = match self.byte(self.pos)? {
            quote @ (b'"' | b'\'') => self.quoted_scalar(quote)?,
            b'-' | b'?' | b':' => {
                let next = self.byte(self.pos + 1);
                let is_text = !is_blank_or_end(next)
                    && (!in_flow || self.byte(self.pos) == Some(b'-'))
                    && !(in_flow && matches!(next, Some(b',' | b'[' | b']' | b'{' | b'}')));
                if !is_text {
                    return None;
                }
                self.plain_scalar(min_column, in_flow)?
            }
            b',' | b'[' | b']' | b'{' | b'}' | b'#' | b'&' | b'*' | b'!' | b'|' | b'>' | b'%'
            | b'@' | b'`' => return None,
            _ => self.plain_scalar(min_column, in_flow)?,
        };
        self.pos = scalar.end;
        Some(scalar)
    }

    /// The end of the plain scalar text in the line from `from` on, and where reading it
    /// stopped: a line break, a comment, or an indicator.
    #[inline]
    fn plain_line(&self, from: usize, in_flow: bool) -> Option<(usize, usize)> {
        let mut at = from;
        let stop = loop {
            let Some(&byte) = self.bytes.get(at) else {
                break at;
            };
            let class = PLAIN_CLASSES[usize::from(byte)];
            if class == TEXT {
                at += 1;
                continue;
            }
            match byte {
                b'\n' => break at,
                b':' => {
                    let next = self.byte(at + 1);
                    if is_blank_or_end(next) {
                        break at;
                    }
                    if in_flow && matches!(next, Some(b',' | b'?' | b'[' | b']' | b'{' | b'}')) {
                        return None;
                    }
                }
                b'#' if at > from && matches!(self.bytes[at - 1], b' ' | b'\t') => break at,
                b',' | b'[' | b']' | b'{' | b'}' if in_flow => break at,
                _ => {}
            }
            at += 1;
        };
        let mut end = stop;
        while end > from && matches!(self.bytes[end - 1], b' ' | b'\t' | b'\r') {
            end -= 1;
        }
        Some((end, stop))
    }

    #[inline]
    fn plain_scalar(&mut self, min_column: isize, in_flow: bool) -> Option<Scalar<'t>> {
        let start = self.pos;
        let (end, stop) = self.plain_line(start, in_flow)?;
        let mut scalar = Scalar {
            end,
            value: Cow::Borrowed(&self.text[start..end]),
            style: ScalarStyle::Plain,
            spans_lines: false,
        };
        if self.byte(stop) == Some(b'\n') {
            self.continue_plain_scalar(&mut scalar, stop, (min_column, in_flow))?;
        }
        Some(scalar)
    }

    /// Adds the lines after the line break at `stop` that continue `scalar`.
    fn continue_plain_scalar(
        &mut self,
        scalar: &mut Scalar<'t>,
        mut stop: usize,
        (min_column, in_flow): (isize, bool),
    ) -> Option<()> {
        loop {
            let mut breaks = 1;
            let mut line = stop + 1;
            let content = loop {
                let mut at = line;
                while self.byte(at) == Some(b' ') {
                    at += 1;
                }
                match self.byte(at) {
                    Some(b'\n') => line = at + 1,
                    Some(b'\r') => line = at + 2,
                    Some(b'\t') => return None,
                    _ => break at,
                }
                breaks += 1;
            };
            let Some(byte) = self.byte(content) else {
                return Some(());
            };
            let is_over = byte == b'#'
                || (!in_flow && ((content - line) as isize) < min_column)
                || (content == line && self.is_marker(content))
                || (in_flow && matches!(byte, b',' | b'[' | b']' | b'{' | b'}'))
                || (byte == b':' && is_blank_or_end(self.byte(content + 1)));
            if is_over {
                return Some(());
            }

            let (end, next_stop) = self.plain_line(content, in_flow)?;
            let value = scalar.value.to_mut();
            if breaks == 1 {
                value.push(' ');
            }
            value.extend(std::iter::repeat_n('\n', breaks - 1));
            value.push_str(&self.text[content..end]);
            scalar.end = end;
            scalar.spans_lines = true;
            self.line_start = line;
            if self.byte(next_stop) != Some(b'\n') {
                return Some(());
            }
            stop = next_stop;
        }
    }

    #[inline]
    fn quoted_scalar(&mut self, quote: u8) -> Option<Scalar<'t>> {
        let start = self.pos + 1;
        let rest = &self.bytes[start..];
        let style = if quote == b'"' {
            ScalarStyle::DoubleQuoted
        } else {
            ScalarStyle::SingleQuoted
        };
        let special = if quote == b'"' {
            memchr3(b'"', b'\\', b'\n', rest)
        } else {
            memchr2(b'\'', b'\n', rest)
        }?;
        let end = start + special;
        let is_as_written =
            rest[special] == quote && (quote == b'"' || rest.get(special + 1) != Some(&quote));
        if is_as_written {
            return Some(Scalar {
                end: end + 1,
                value: Cow::Borrowed(&self.text[start..end]),
                style,
                spans_lines: false,
            });
        }
        let line = self.line_start;
        let (value, end) = self.folded_quoted_text(quote)?;
        Some(Scalar {
            end,
            value: Cow::Owned(value),
            style,
            spans_lines: self.line_start != line,
        })
    }

    /// Reads the text of the quoted scalar at `pos`, with escapes replaced and lines folded, and
    /// where the scalar ends.
    fn folded_quoted_text(&mut self, quote: u8) -> Option<(String, usize)> {
        let mut value = String::new();
        let mut at = self.pos + 1;
        loop {
            if at == self.line_start && self.is_marker(at) {
                return None;
            }
            let special =
                |byte: &u8| matches!(byte, b' ' | b'\t' | b'\r' | b'\n' | b'\\') || *byte == quote;
            let text_end = at + self.bytes[at..].iter().position(special)?;
            value.push_str(&self.text[at..text_end]);
            at = text_end;
            let mut is_escaped_break = false;
            match self.bytes[at] {
                b'\\' if quote == b'\'' => {
                    value.push('\\');
                    at += 1;
                    continue;
                }
                b'\\' if matches!(self.byte(at + 1), Some(b'\r' | b'\n')) => {
                    is_escaped_break = true;
                    at += 1;
                }
                b'\\' => {
                    at = self.escaped(at + 1, &mut value)?;
                    continue;
                }
                byte if byte == quote => {
                    if quote == b'"' || self.byte(at + 1) != Some(quote) {
                        return Some((value, at + 1));
                    }
                    value.push('\'');
                    at += 2;
                    continue;
                }
                _ => {}
            }

            let blanks = at;
            let mut blanks_end = at;
            let mut breaks = 0;
            while let Some(byte @ (b' ' | b'\t' | b'\r' | b'\n')) = self.byte(at) {
                at += 1;
                if byte == b'\n' {
                    breaks += 1;
                    self.line_start = at;
                } else if breaks == 0 {
                    blanks_end = at;
                }
            }
            match breaks {
                0 => value.push_str(&self.text[blanks..blanks_end]),
                1 if !is_escaped_break => value.push(' '),
                _ => value.extend(std::iter::repeat_n('\n', breaks - 1)),
            }
        }
    }

    /// Adds the character that the escape after a backslash stands for, and returns its end.
    fn escaped(&self, at: usize, value: &mut String) -> Option<usize> {
        let digits = match self.byte(at)? {
            b'x' => 2,
            b'u' => 4,
            b'U' => 8,
            byte => {
                value.push(match byte {
                    b'0' => '\0',
                    b'a' => '\x07',
                    b'b' => '\x08',
                    b't' | b'\t' => '\t',
                    b'n' => '\n',
                    b'v' => '\x0B',
                    b'f' => '\x0C',
                    b'r' => '\r',
                    b'e' => '\x1B',
                    b' ' | b'"' | b'/' | b'\\' => char::from(byte),
                    b'N' => '\u{85}',
                    b'_' => '\u{A0}',
                    b'L' => '\u{2028}',
                    b'P' => '\u{2029}',
                    _ => return None,
                });
                return Some(at + 1);
            }
        };
        let end = at + 1 + digits;
        let code = self.text.get(at + 1..end)?;
        if !code.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        value.push(char::from_u32(u32::from_str_radix(code, 16).ok()?)?);
        Some(end)
    }

    /// Reads the literal or folded scalar at `pos`, in a collection indented by `indent`, and
    /// moves to the start of the line after it.
    fn block_scalar(&mut self, indent: isize) -> Option<Scalar<'t>> {
        let is_literal = self.byte(self.pos) == Some(b'|');
        let mut at = self.pos + 1;
        let (mut keeps, mut strips, mut increment) = (false, false, 0);
        for _ in 0..2 {
            match self.byte(at) {
                Some(b'+') if !keeps && !strips => keeps = true,
                Some(b'-') if !keeps && !strips => strips = true,
                Some(digit @ b'1'..=b'9') if increment == 0 => {
                    increment = isize::from(digit - b'0')
                }
                _ => break,
            }
            at += 1;
        }
        while matches!(self.byte(at), Some(b' ' | b'\t')) {
            at += 1;
        }
        if self.byte(at) == Some(b'#') {
            at = self.line_end(at);
        }
        if self.byte(at) == Some(b'\r') {
            at += 1;
        }
        match self.byte(at) {
            None => {}
            Some(b'\n') => {
                at += 1;
                self.line_start = at;
            }
            Some(_) => return None,
        }

        // Blank lines count for the indentation that the first line with text sets.
        let mut width = usize::try_from(indent.max(0) + increment).ok()?;
        if increment == 0 {
            width = usize::try_from(indent + 1).ok()?.max(1);
            let mut line = at;
            loop {
                let content = line + self.spaces(line, usize::MAX);
                width = width.max(content - line);
                match self.byte(content) {
                    Some(b'\n') => line = content + 1,
                    Some(b'\r') => line = content + 2,
                    Some(b'\t') => return None,
                    _ => break,
                }
            }
        }

        let mut value = String::new();
        // A line break not yet added, blank lines after it, and whether its line started with
        // a blank.
        let (mut has_break, mut blank_lines, mut was_indented) = (false, 0, false);
        loop {
            let content = at + self.spaces(at, width);
            match self.byte(content) {
                Some(b'\n' | b'\r') => {
                    at = self.line_end(content) + 1;
                    self.line_start = at;
                    blank_lines += 1;
                    continue;
                }
                Some(b'\t') if content - at < width => return None,
                Some(_) if content - at == width => {}
                _ => break,
            }
            let is_indented = matches!(self.bytes[content], b' ' | b'\t');
            if has_break {
                if is_literal || was_indented || is_indented {
                    value.push('\n');
                } else if blank_lines == 0 {
                    value.push(' ');
                }
            }
            value.extend(std::iter::repeat_n('\n', blank_lines));
            (blank_lines, was_indented) = (0, is_indented);

            let line_end = self.line_end(content);
            let text = &self.text[content..line_end];
            has_break = line_end < self.bytes.len();
            value.push_str(
                text.strip_suffix('\r')
                    .filter(|_| has_break)
                    .unwrap_or(text),
            );
            at = line_end + usize::from(has_break);
            if !has_break {
                break;
            }
            self.line_start = at;
        }
        if has_break && !strips {
            value.push('\n');
        }
        if keeps {
            value.extend(std::iter::repeat_n('\n', blank_lines));
        }
        self.pos = at;
        Some(Scalar {
            end: at,
            value: Cow::Owned(value),
            style: if is_literal {
                ScalarStyle::Literal
            } else {
                ScalarStyle::Folded
            },
            spans_lines: true,
        })
    }

    /// How many spaces are at `from`, up to `most`.
    #[inline]
    fn spaces(&self, from: usize, most: usize) -> usize {
        let spaces = self.bytes[from..].iter().take(most);
        spaces.take_while(|&&byte| byte == b' ').count()
    }
}

/// Bytes that only ever are text in a plain scalar.
const TEXT: u8 = 0;

/// Whether each byte may end a plain scalar.
const PLAIN_CLASSES: [u8; 256] = {
    let mut classes = [TEXT; 256];
    let ends = b"\n:#,[]{}";
    let mut index = 0;
    while index < ends.len() {
        classes[ends[index] as usize] = 1;
        index += 1;
    }
    classes
};
