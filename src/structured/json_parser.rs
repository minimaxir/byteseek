//! Reads JSON into [`Tree`]s, borrowing from its text.

use std::borrow::Cow;
use std::collections::HashSet;

use libyaml_safer::ScalarStyle;
use serde::de::{Deserialize, Deserializer, Error as _, MapAccess, SeqAccess, Visitor};

use super::tree::{NodeData, Tree};
use crate::jq_path::append_key_segment;
use crate::{SearchError, StructuredMode};

/// Containers that `serde_json` reads inside each other before it gives up.
const MAX_DEPTH: usize = 127;

/// Reads the JSON document `text`.
///
/// # Errors
///
/// Returns [`SearchError::StructuredParse`] if it is not valid JSON or an object repeats a key.
pub(super) fn read_json(text: &str) -> Result<Tree<'_>, SearchError> {
    let mut reader = JsonReader::new(text);
    reader.tree = Tree::with_capacity(text, text.len() / 16);
    if reader.document().is_some() {
        return Ok(reader.tree);
    }
    let message = match serde_json::from_str::<UniqueKeys>(text) {
        Err(error) => error.to_string(),
        Ok(UniqueKeys) => "invalid JSON".to_owned(),
    };
    Err(SearchError::StructuredParse {
        mode: StructuredMode::Json,
        message,
    })
}

/// Reads JSON values into a tree.
pub(super) struct JsonReader<'t> {
    text: &'t str,
    bytes: &'t [u8],
    pos: usize,
    depth: usize,
    tree: Tree<'t>,
    /// The keys of the objects being read, innermost last.
    keys: Vec<Cow<'t, str>>,
}

impl<'t> JsonReader<'t> {
    pub(super) fn new(text: &'t str) -> Self {
        Self {
            text,
            bytes: text.as_bytes(),
            pos: 0,
            depth: 0,
            tree: Tree::with_capacity(text, 0),
            keys: Vec::new(),
        }
    }

    /// The values read.
    pub(super) fn tree(&self) -> &Tree<'t> {
        &self.tree
    }

    /// Forgets the values read.
    pub(super) fn clear(&mut self) {
        self.tree.clear();
        self.keys.clear();
    }

    /// Reads the value at `pos`, inside of `depth` containers, and returns where it ends, or
    /// `None` if it isn't valid.
    pub(super) fn read_value(&mut self, pos: usize, depth: usize) -> Option<usize> {
        (self.pos, self.depth) = (pos, depth);
        self.value()?;
        Some(self.pos)
    }

    /// Reads the document's root. If that is an object, the tree gets it with only the members
    /// that `keeps` picks by key.
    ///
    /// # Arguments
    ///
    /// * `read` - Reads a value given where it starts, how many containers it is in, and its
    ///   path, and returns where it ends: that of each member of an object, or the root itself
    /// * `keeps` - Whether to keep the member with a key
    ///
    /// # Returns
    ///
    /// `None` if the document is not a valid object or array, which `read` tells of the
    /// values it reads.
    pub(super) fn read_root(
        &mut self,
        mut read: impl FnMut(usize, usize, &mut Vec<u8>) -> usize,
        keeps: impl Fn(&str) -> bool,
    ) -> Option<()> {
        let mut path = b"$".to_vec();
        self.skip_blanks();
        let start = self.pos;
        let first = self.byte()?;
        if first == b'{' {
            self.container(NodeData::Mapping, b'}', |reader| {
                let node = reader.key()?;
                let key = reader.keys.last()?;
                append_key_segment(&mut path, key.as_bytes());
                let is_kept = keeps(key);
                let value = reader.pos;
                let end = read(value, reader.depth, &mut path);
                path.truncate(1);
                if is_kept {
                    reader.value()?;
                } else {
                    reader.tree.truncate(node);
                }
                reader.pos = end;
                Some(())
            })?;
        } else if first == b'[' {
            self.pos = read(start, 0, &mut path);
        } else {
            return None;
        }
        self.skip_blanks();
        (self.pos == self.bytes.len()).then_some(())
    }

    fn document(&mut self) -> Option<()> {
        self.skip_blanks();
        self.value()?;
        self.skip_blanks();
        (self.pos == self.bytes.len()).then_some(())
    }

    fn byte(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    #[inline]
    fn skip_blanks(&mut self) {
        while matches!(self.byte(), Some(b' ' | b'\n' | b'\t' | b'\r')) {
            self.pos += 1;
        }
    }

    fn value(&mut self) -> Option<()> {
        let start = self.pos;
        match self.byte()? {
            b'"' => {
                let value = self.string()?;
                let span = (start, self.pos);
                self.tree
                    .push_scalar(span, value, ScalarStyle::DoubleQuoted);
            }
            b'{' => self.container(NodeData::Mapping, b'}', Self::entry)?,
            b'[' => self.container(NodeData::Sequence, b']', Self::value)?,
            b't' => self.literal("true")?,
            b'f' => self.literal("false")?,
            b'n' => self.literal("null")?,
            _ => self.number()?,
        }
        Some(())
    }

    fn literal(&mut self, literal: &str) -> Option<()> {
        let start = self.pos;
        self.pos += literal.len();
        (self.bytes.get(start..self.pos)? == literal.as_bytes()).then(|| self.push_plain(start))
    }

    /// Adds the unquoted scalar from `start` to `pos`.
    fn push_plain(&mut self, start: usize) {
        self.tree
            .push(start, self.pos, NodeData::Written(ScalarStyle::Plain));
    }

    fn number(&mut self) -> Option<()> {
        /// Numbers this long may be too large to read.
        const MAX_DIGITS: usize = 300;

        let start = self.pos;
        self.pos += usize::from(self.byte() == Some(b'-'));
        let integer = self.digits()?;
        // Only zero itself starts with a zero.
        if self.bytes[integer] == b'0' && self.pos - integer > 1 {
            return None;
        }
        if self.byte() == Some(b'.') {
            self.pos += 1;
            self.digits()?;
        }
        let has_exponent = matches!(self.byte(), Some(b'e' | b'E'));
        if has_exponent {
            self.pos += 1;
            self.pos += usize::from(matches!(self.byte(), Some(b'+' | b'-')));
            self.digits()?;
        }
        if has_exponent || self.pos - start > MAX_DIGITS {
            let number = self.text[start..self.pos].parse::<f64>().ok()?;
            if number.is_infinite() {
                return None;
            }
        }
        self.push_plain(start);
        Some(())
    }

    /// Reads digits, of which there must be one, and returns where they start.
    fn digits(&mut self) -> Option<usize> {
        let start = self.pos;
        while matches!(self.byte(), Some(b'0'..=b'9')) {
            self.pos += 1;
        }
        (self.pos > start).then_some(start)
    }

    /// Reads the string at `pos`.
    #[inline]
    fn string(&mut self) -> Option<Cow<'t, str>> {
        let start = self.pos + 1;
        let mut at = start;
        loop {
            // Whole words without a quote, a backslash, or a control character.
            while let Some(word) = self.bytes.get(at..).and_then(<[u8]>::first_chunk::<8>) {
                let special = special_bytes(u64::from_le_bytes(*word));
                at += special.trailing_zeros() as usize / 8;
                if special != 0 {
                    break;
                }
            }
            match *self.bytes.get(at)? {
                b'"' => break,
                b'\\' => at += 2,
                0..=0x1F => return None,
                _ => at += 1,
            }
        }
        self.pos = at + 1;
        let written = &self.text[start..at];
        if memchr::memchr(b'\\', written.as_bytes()).is_none() {
            return Some(Cow::Borrowed(written));
        }
        let read = serde_json::from_str(&self.text[start - 1..self.pos]);
        read.ok().map(Cow::Owned)
    }

    /// Reads the object or array at `pos` up to `close`, with `child` reading each of its
    /// entries or items.
    fn container(
        &mut self,
        data: NodeData,
        close: u8,
        mut child: impl FnMut(&mut Self) -> Option<()>,
    ) -> Option<()> {
        if self.depth == MAX_DEPTH {
            return None;
        }
        self.depth += 1;
        let first_key = self.keys.len();
        let node = self.tree.open(self.pos, data);
        self.pos += 1;
        self.skip_blanks();
        if self.byte()? != close {
            loop {
                child(self)?;
                self.skip_blanks();
                match self.byte()? {
                    b',' => self.pos += 1,
                    byte if byte == close => break,
                    _ => return None,
                }
                self.skip_blanks();
            }
        }
        self.pos += 1;
        self.tree.close(node, self.pos);
        if !are_distinct(&self.keys[first_key..]) {
            return None;
        }
        self.keys.truncate(first_key);
        self.depth -= 1;
        Some(())
    }

    fn entry(&mut self) -> Option<()> {
        self.key()?;
        self.value()
    }

    /// Reads a key up to its value, and returns its node.
    fn key(&mut self) -> Option<u32> {
        let start = self.pos;
        if self.byte()? != b'"' {
            return None;
        }
        let key = self.string()?;
        let span = (start, self.pos);
        self.keys.push(key.clone());
        let node = self.tree.push_scalar(span, key, ScalarStyle::DoubleQuoted);
        self.skip_blanks();
        if self.byte()? != b':' {
            return None;
        }
        self.pos += 1;
        self.skip_blanks();
        Some(node)
    }
}

/// Sets the high bit of the bytes of `word` that end a run of text in a string: quotes,
/// backslashes, and control characters. Only the lowest flag is exact.
#[inline]
fn special_bytes(word: u64) -> u64 {
    const ONES: u64 = 0x0101_0101_0101_0101;
    const HIGH: u64 = ONES << 7;
    let below = |word: u64, limit: u64| word.wrapping_sub(ONES * limit) & !word;
    let quotes = below(word ^ (ONES * u64::from(b'"')), 1);
    let backslashes = below(word ^ (ONES * u64::from(b'\\')), 1);
    (below(word, 0x20) | quotes | backslashes) & HIGH
}

/// Whether no two of an object's `keys` are the same.
fn are_distinct(keys: &[Cow<'_, str>]) -> bool {
    /// Objects of this many keys or fewer compare each with each.
    const MOST_COMPARED: usize = 12;

    if keys.len() > MOST_COMPARED {
        let mut seen = HashSet::with_capacity(keys.len());
        return keys.iter().all(|key| seen.insert(key.as_ref()));
    }
    (keys.iter().enumerate()).all(|(index, key)| keys[..index].iter().all(|other| other != key))
}

/// Reads any JSON value whose objects don't repeat keys, only to tell what is wrong with it.
struct UniqueKeys;

impl<'de> Deserialize<'de> for UniqueKeys {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(Self)
    }
}

impl<'de> Visitor<'de> for UniqueKeys {
    type Value = Self;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("any valid JSON value")
    }

    fn visit_bool<E>(self, _: bool) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_i64<E>(self, _: i64) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_u64<E>(self, _: u64) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_f64<E>(self, _: f64) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_str<E>(self, _: &str) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_unit<E>(self) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<Self, A::Error> {
        while items.next_element::<Self>()?.is_some() {}
        Ok(self)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut entries: A) -> Result<Self, A::Error> {
        let mut seen = HashSet::new();
        while let Some(key) = entries.next_key::<String>()? {
            if seen.contains(&key) {
                return Err(A::Error::custom(format!("Duplicate field: {key:?}")));
            }
            entries.next_value::<Self>()?;
            seen.insert(key);
        }
        Ok(self)
    }
}
