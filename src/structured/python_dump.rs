//! Writes Python values as JSON, YAML, and TOML: compactly, or laid out for reading in the
//! look that `--pretty` has.

use std::fmt::Write as _;

use base64::Engine as _;
use libyaml_safer::ScalarStyle;
use pyo3::exceptions::{PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::{
    PyBool, PyBytes, PyDate, PyDateTime, PyDict, PyFloat, PyInt, PyList, PyString, PyTime, PyTuple,
    PyType,
};
use toml_spanner::DateTime as TomlDateTime;

use super::value::{PlainYamlScalarKind, classify_yaml_plain_scalar};
use super::with_stack_room;
use crate::StructuredMode;
use crate::cli::style::{Ink, Theme};

/// Columns that a list on one line may reach.
const MOST_COLUMNS: usize = 80;
/// Longest YAML key written before its `:`, which has to come within 1,024 characters.
const MOST_KEY_BYTES: usize = 1_000;

/// Numbers, in the hue of a first pattern.
const NUMBER: Ink = Ink::Bar(0);
/// Booleans, null, dates, and times, in the hue of a second pattern.
const WORD: Ink = Ink::Bar(1);

/// A Python value as the formats see it.
enum Node<'a, 'py> {
    Null,
    Bool(bool),
    Integer(i64),
    /// An integer beyond 64 bits, in decimal digits.
    Wide(String),
    Float(f64),
    Text(&'a str),
    Bytes(&'a [u8]),
    /// A date with or without a time, in ISO 8601.
    Date(String),
    /// A time without a date, in ISO 8601.
    Time(String),
    List(Bound<'py, PyList>),
    Table(Bound<'py, PyDict>),
}

impl<'a, 'py> Node<'a, 'py> {
    /// Reads `value`, or returns `None` if it has a type that no format has.
    fn read(value: &'a Bound<'py, PyAny>) -> PyResult<Option<Self>> {
        let iso_format = || value.call_method0("isoformat")?.extract();
        Ok(Some(if let Ok(text) = value.cast::<PyString>() {
            Self::Text(text.to_str()?)
        } else if value.is_none() {
            Self::Null
        } else if let Ok(flag) = value.cast::<PyBool>() {
            Self::Bool(flag.is_true())
        } else if value.is_instance_of::<PyInt>() {
            match value.extract() {
                Ok(integer) => Self::Integer(integer),
                Err(_) => Self::Wide(value.call_method1("__format__", ("d",))?.extract()?),
            }
        } else if let Ok(float) = value.cast::<PyFloat>() {
            Self::Float(float.value())
        } else if let Ok(table) = value.cast::<PyDict>() {
            Self::Table(table.clone())
        } else if let Ok(list) = value.cast::<PyList>() {
            Self::List(list.clone())
        } else if let Ok(tuple) = value.cast::<PyTuple>() {
            Self::List(tuple.to_list())
        } else if let Ok(bytes) = value.cast::<PyBytes>() {
            Self::Bytes(bytes.as_bytes())
        } else if value.is_instance_of::<PyDateTime>() || value.is_instance_of::<PyDate>() {
            Self::Date(iso_format()?)
        } else if value.is_instance_of::<PyTime>() {
            Self::Time(iso_format()?)
        } else {
            return Ok(None);
        }))
    }

    /// Whether this is a list or a table with something in it.
    fn has_children(&self) -> bool {
        match self {
            Self::List(items) => !items.is_empty(),
            Self::Table(table) => !table.is_empty(),
            _ => false,
        }
    }

    fn ink(&self) -> Ink {
        match self {
            Self::Integer(_) | Self::Wide(_) | Self::Float(_) => NUMBER,
            Self::Null | Self::Bool(_) | Self::Date(_) | Self::Time(_) => WORD,
            Self::Text(_) | Self::Bytes(_) => Ink::Plain,
            Self::List(_) | Self::Table(_) => Ink::Quiet,
        }
    }

    /// Writes a scalar, or an empty list or table.
    fn write(&self, out: &mut Vec<u8>, mode: StructuredMode) -> PyResult<()> {
        let unsupported = |what: &str| {
            Err(PyValueError::new_err(format!(
                "{what} can't be written as {}",
                mode.name()
            )))
        };
        match (self, mode) {
            (Self::Null, StructuredMode::Toml) => return unsupported("None"),
            (Self::Null, _) => out.extend_from_slice(b"null"),
            (Self::Bool(flag), _) => out.extend_from_slice(if *flag { b"true" } else { b"false" }),
            (Self::Integer(integer), _) => {
                out.extend_from_slice(itoa::Buffer::new().format(*integer).as_bytes());
            }
            (Self::Wide(digits), _) => out.extend_from_slice(digits.as_bytes()),
            (Self::Float(float), _) if float.is_finite() => write_float(out, *float, mode),
            // As orjson does; JSON has nothing closer.
            (Self::Float(_), StructuredMode::Json) => out.extend_from_slice(b"null"),
            (Self::Float(float), _) => {
                let point: &[u8] = if mode == StructuredMode::Yaml {
                    b"."
                } else {
                    b""
                };
                out.extend_from_slice(if *float < 0.0 { b"-" } else { b"" });
                out.extend_from_slice(point);
                out.extend_from_slice(if float.is_nan() { b"nan" } else { b"inf" });
            }
            (Self::Text(text), _) => write_text(out, text, mode),
            (Self::Bytes(bytes), StructuredMode::Yaml) => {
                let text = base64::engine::general_purpose::STANDARD.encode(bytes);
                out.extend_from_slice(b"!!binary ");
                write_json_text(out, &text);
            }
            (Self::Bytes(_), _) => return unsupported("bytes"),
            (Self::Date(text) | Self::Time(text), StructuredMode::Toml) => {
                if text.parse::<TomlDateTime>().is_err() {
                    return unsupported(text);
                }
                out.extend_from_slice(text.as_bytes());
            }
            (Self::Date(text), StructuredMode::Yaml) => out.extend_from_slice(text.as_bytes()),
            // YAML 1.1 reads a plain time as a number in base 60.
            (Self::Date(text) | Self::Time(text), _) => write_json_text(out, text),
            (Self::List(_), _) => out.extend_from_slice(b"[]"),
            (Self::Table(_), _) => out.extend_from_slice(b"{}"),
        }
        Ok(())
    }
}

fn write_json_text(out: &mut Vec<u8>, text: &str) {
    // Without an early exit, this looks at many bytes at once.
    let has_escapes = (text.bytes()).fold(false, |found, byte| {
        found | (byte < b' ') | (byte == b'"') | (byte == b'\\')
    });
    if !has_escapes {
        out.reserve(text.len() + 2);
        out.push(b'"');
        out.extend_from_slice(text.as_bytes());
        out.push(b'"');
        return;
    }
    serde_json::to_writer(out, text).expect("text can be written to memory");
}

fn write_float(out: &mut Vec<u8>, float: f64, mode: StructuredMode) {
    let start = out.len();
    serde_json::to_writer(&mut *out, &float).expect("a float can be written to memory");
    if mode != StructuredMode::Yaml {
        return;
    }
    // YAML 1.1 takes an exponent for a number only after a point, and with a sign.
    let Some(at) = memchr::memchr(b'e', &out[start..]) else {
        return;
    };
    let exponent = out.split_off(start + at + 1);
    out.pop();
    if !out[start..].contains(&b'.') {
        out.extend_from_slice(b".0");
    }
    out.push(b'e');
    if exponent[0].is_ascii_digit() {
        out.push(b'+');
    }
    out.extend_from_slice(&exponent);
}

/// Whether YAML or TOML want `character` escaped where JSON doesn't.
fn needs_escape(character: char) -> bool {
    matches!(
        character,
        '\u{7f}'..='\u{9f}' | '\u{2028}' | '\u{2029}' | '\u{feff}' | '\u{fffe}' | '\u{ffff}'
    )
}

fn write_text(out: &mut Vec<u8>, text: &str, mode: StructuredMode) {
    if mode == StructuredMode::Yaml && is_plain_yaml(text) {
        out.extend_from_slice(text.as_bytes());
    } else if mode == StructuredMode::Json || !text.contains(needs_escape) {
        write_json_text(out, text);
    } else {
        let mut quoted = Vec::with_capacity(text.len() + 16);
        write_json_text(&mut quoted, text);
        let quoted = String::from_utf8(quoted).expect("JSON is UTF-8");
        let mut escaped = String::with_capacity(quoted.len() + 16);
        for character in quoted.chars() {
            if needs_escape(character) {
                write!(escaped, "\\u{:04X}", u32::from(character)).expect("strings grow");
            } else {
                escaped.push(character);
            }
        }
        out.extend_from_slice(escaped.as_bytes());
    }
}

/// Whether YAML reads `text` without quotes as that text, in versions 1.1 and 1.2 alike.
fn is_plain_yaml(text: &str) -> bool {
    let bytes = text.as_bytes();
    let starts_plain = match bytes {
        [b'.', next, ..] => next.is_ascii_alphabetic(),
        [first, ..] => {
            first.is_ascii_alphanumeric()
                || matches!(first, b'_' | b'/' | b'$' | b'(' | b'^' | 0x80..)
        }
        [] => false,
    };
    if !starts_plain || matches!(bytes.last(), Some(b' ' | b':')) {
        return false;
    }
    if bytes.iter().any(|&byte| byte < b' ')
        || memchr::memchr2_iter(b':', b'#', bytes).any(|at| {
            if bytes[at] == b':' {
                bytes[at + 1] == b' '
            } else {
                bytes[at - 1] == b' '
            }
        })
        || text.contains(needs_escape)
    {
        return false;
    }
    // What is only made of these could be a number or a date to some parser.
    if bytes[0].is_ascii_digit() {
        return !bytes
            .iter()
            .all(|byte| byte.is_ascii_hexdigit() || b"xXoO_+-.:tTzZ ".contains(byte));
    }
    !["y", "n"]
        .iter()
        .any(|word| text.eq_ignore_ascii_case(word))
        && matches!(
            classify_yaml_plain_scalar(text, ScalarStyle::Plain),
            PlainYamlScalarKind::String
        )
}

/// The indicator of a YAML block that keeps the lines of `text`, if one can hold it.
fn yaml_block_indicator(text: &str) -> Option<&'static str> {
    let holds = text.contains('\n')
        && !text.starts_with([' ', '\t', '\n'])
        && !text.contains(|character: char| {
            needs_escape(character) || (character < ' ' && !matches!(character, '\n' | '\t'))
        });
    holds.then(|| match text.strip_suffix('\n') {
        None => "|-",
        Some(rest) if rest.ends_with('\n') => "|+",
        Some(_) => "|",
    })
}

/// Writes the name of an entry. Numbers, booleans, and `None` name entries by their text.
fn write_key(out: &mut Vec<u8>, key: &Bound<'_, PyAny>, mode: StructuredMode) -> PyResult<()> {
    match Node::read(key)? {
        Some(Node::Text(text)) => {
            let is_bare = mode == StructuredMode::Toml
                && !text.is_empty()
                && (text.bytes()).all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte));
            if is_bare {
                out.extend_from_slice(text.as_bytes());
            } else {
                write_text(out, text, mode);
            }
            Ok(())
        }
        Some(
            node @ (Node::Null | Node::Bool(_) | Node::Integer(_) | Node::Wide(_) | Node::Float(_)),
        ) => {
            let quote: &[u8] = if mode == StructuredMode::Yaml {
                b""
            } else {
                b"\""
            };
            out.extend_from_slice(quote);
            node.write(out, mode)?;
            out.extend_from_slice(quote);
            Ok(())
        }
        Some(Node::Bytes(_) | Node::Date(_) | Node::Time(_) | Node::List(_) | Node::Table(_))
        | None => Err(PyTypeError::new_err(format!(
            "keys must be str, int, float, bool, or None, not {}",
            key.get_type().name()?
        ))),
    }
}

/// The value of an enum member, the public fields of a dataclass, or the text of a UUID, which
/// orjson writes too.
fn known_value<'py>(value: &Bound<'py, PyAny>) -> PyResult<Option<Bound<'py, PyAny>>> {
    static ENUM: PyOnceLock<Py<PyType>> = PyOnceLock::new();
    static UUID: PyOnceLock<Py<PyType>> = PyOnceLock::new();

    let py = value.py();
    if value.is_instance(ENUM.import(py, "enum", "Enum")?)? {
        return value.getattr("value").map(Some);
    }
    if value.is_instance(UUID.import(py, "uuid", "UUID")?)? {
        return Ok(Some(value.str()?.into_any()));
    }
    let fields = value.get_type().getattr_opt("__dataclass_fields__")?;
    if fields.is_none() {
        return Ok(None);
    }
    let table = PyDict::new(py);
    for field in py
        .import("dataclasses")?
        .call_method1("fields", (value,))?
        .try_iter()?
    {
        let name = field?.getattr("name")?.cast_into::<PyString>()?;
        if !name.to_str()?.starts_with('_') {
            table.set_item(&name, value.getattr(&name)?)?;
        }
    }
    Ok(Some(table.into_any()))
}

/// Whether `value` is a list of tables only, which TOML writes under `[[headers]]`.
fn is_table_list(value: &Bound<'_, PyAny>) -> bool {
    value.cast::<PyList>().is_ok_and(|items| {
        !items.is_empty() && items.iter().all(|item| item.is_instance_of::<PyDict>())
    })
}

fn is_toml_section(value: &Bound<'_, PyAny>) -> bool {
    value.is_instance_of::<PyDict>() || is_table_list(value)
}

/// How values are written.
pub(crate) struct Style<'a, 'py> {
    /// The look for reading, or `None` for text that other programs read.
    pub(crate) theme: Option<&'a Theme>,
    /// Spaces that each level of JSON is indented by, or `None` to write it on one line.
    pub(crate) indent: Option<usize>,
    /// Writes tables in the order of their keys.
    pub(crate) sort_keys: bool,
    /// Called with a value of another type, for one to write instead.
    pub(crate) default: Option<Bound<'py, PyAny>>,
}

struct Writer<'a, 'py> {
    out: Vec<u8>,
    mode: StructuredMode,
    theme: &'a Theme,
    style: &'a Style<'a, 'py>,
    /// Lists and tables stay on their line.
    inline: bool,
    /// Short lists stay on their line.
    fits_lists: bool,
    comma: &'static str,
    /// Between a key and its value in JSON and TOML.
    colon: &'static str,
    /// Spaces of a level.
    width: usize,
    /// Levels that new lines are indented by.
    indent: usize,
    depth: usize,
    /// Where the current line starts, not counting the escapes written since.
    line_start: usize,
}

impl<'py> Writer<'_, 'py> {
    fn paint<R>(&mut self, ink: Ink, write: impl FnOnce(&mut Vec<u8>) -> R) -> R {
        let codes = self.theme.codes(ink).as_bytes();
        if codes.is_empty() {
            return write(&mut self.out);
        }
        self.out.extend_from_slice(codes);
        let result = write(&mut self.out);
        self.out.extend_from_slice(Theme::RESET.as_bytes());
        self.line_start += codes.len() + Theme::RESET.len();
        result
    }

    fn mark(&mut self, mark: &str) {
        self.paint(Ink::Quiet, |out| out.extend_from_slice(mark.as_bytes()));
    }

    fn key(&mut self, key: &Bound<'_, PyAny>) -> PyResult<()> {
        let mode = self.mode;
        self.paint(Ink::Strong, |out| write_key(out, key, mode))
    }

    fn scalar(&mut self, node: &Node<'_, '_>) -> PyResult<()> {
        let mode = self.mode;
        self.paint(node.ink(), |out| node.write(out, mode))
    }

    fn new_line(&mut self) {
        self.out.push(b'\n');
        self.line_start = self.out.len();
        self.out
            .resize(self.line_start + self.width * self.indent, b' ');
    }

    /// Reads a value that is about to be written, if it isn't deeper than `loads` can read.
    /// `made` holds what `default` makes of it.
    fn read<'v>(
        &self,
        value: &'v Bound<'py, PyAny>,
        made: &'v mut Option<Bound<'py, PyAny>>,
    ) -> PyResult<Node<'v, 'py>> {
        let mut node = match Node::read(value)? {
            Some(node) => node,
            None => {
                let made = made.insert(self.supported(value)?);
                Node::read(made)?.ok_or_else(|| PyTypeError::new_err("default made no value"))?
            }
        };
        if let Node::Table(table) = &mut node {
            *table = self.ordered(table)?;
        }
        let most = match self.mode {
            StructuredMode::Json => 127,
            StructuredMode::Yaml => 512,
            StructuredMode::Toml => 256,
        };
        if self.depth >= most && matches!(node, Node::List(_) | Node::Table(_)) {
            return Err(PyValueError::new_err(format!(
                "the value contains itself, or is nested more than {most} levels deep"
            )));
        }
        Ok(node)
    }

    /// What is written for `value`, which has a type that no format has.
    fn supported(&self, value: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
        /// Calls of `default` for one value, as many as orjson allows.
        const MOST_CALLS: usize = 254;

        let mut made = value.clone();
        for _ in 0..MOST_CALLS {
            made = if let Some(known) = known_value(&made)? {
                known
            } else if let Some(default) = &self.style.default {
                default.call1((made,))?
            } else {
                return Err(PyTypeError::new_err(format!(
                    "{} can't be written as {}",
                    made.get_type().name()?,
                    self.mode.name()
                )));
            };
            if Node::read(&made)?.is_some() {
                return Ok(made);
            }
        }
        Err(PyTypeError::new_err(
            "default keeps returning values that can't be written",
        ))
    }

    /// The entries of `table` in the order they are written.
    fn ordered(&self, table: &Bound<'py, PyDict>) -> PyResult<Bound<'py, PyDict>> {
        if !self.style.sort_keys {
            return Ok(table.clone());
        }
        let entries = table.items();
        entries.sort()?;
        PyDict::from_sequence(&entries)
    }

    /// Writes what is in a list or table with `write`, `indent` levels further in.
    fn nested(
        &mut self,
        indent: usize,
        write: impl FnOnce(&mut Self) -> PyResult<()>,
    ) -> PyResult<()> {
        self.depth += 1;
        self.indent += indent;
        write(self)?;
        self.indent -= indent;
        self.depth -= 1;
        Ok(())
    }

    /// Writes a value as JSON, or as what follows a key in TOML.
    fn flow(&mut self, value: &Bound<'py, PyAny>) -> PyResult<()> {
        let mut made = None;
        let node = self.read(value, &mut made)?;
        match &node {
            Node::List(items) if node.has_children() => {
                let start = (self.out.len(), self.line_start);
                if !(self.inline || self.fits_lists) || !self.list_on_line(items)? {
                    self.out.truncate(start.0);
                    self.line_start = start.1;
                    self.list_on_lines(items)?;
                }
                Ok(())
            }
            Node::Table(table) if node.has_children() => {
                // TOML before 1.1 has no line breaks in these.
                let inline = self.inline;
                self.inline |= self.mode == StructuredMode::Toml;
                self.table(table)?;
                self.inline = inline;
                Ok(())
            }
            _ => self.scalar(&node),
        }
    }

    /// Writes a list on the current line, or returns `false` if it should have several.
    fn list_on_line(&mut self, items: &Bound<'py, PyList>) -> PyResult<bool> {
        let inline = self.inline;
        let fits = |writer: &Self| inline || writer.out.len() - writer.line_start <= MOST_COLUMNS;
        self.mark("[");
        for (index, item) in items.iter().enumerate() {
            if index > 0 {
                self.mark(self.comma);
            }
            // `default` may make a list or a table of what no format has.
            let may_be_long =
                || Node::read(&item).is_ok_and(|node| node.is_none_or(|node| node.has_children()));
            if !fits(self) || !inline && may_be_long() {
                return Ok(false);
            }
            self.nested(0, |writer| writer.flow(&item))?;
        }
        self.mark("]");
        Ok(fits(self))
    }

    fn list_on_lines(&mut self, items: &Bound<'py, PyList>) -> PyResult<()> {
        self.mark("[");
        self.nested(1, |writer| {
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    writer.mark(",");
                }
                writer.new_line();
                writer.flow(&item)?;
            }
            Ok(())
        })?;
        self.new_line();
        self.mark("]");
        Ok(())
    }

    fn table(&mut self, table: &Bound<'py, PyDict>) -> PyResult<()> {
        self.mark("{");
        self.nested(1, |writer| {
            for (index, (key, value)) in table.iter().enumerate() {
                if index > 0 {
                    writer.mark(if writer.inline { writer.comma } else { "," });
                }
                if !writer.inline {
                    writer.new_line();
                }
                writer.key(&key)?;
                writer.mark(writer.colon);
                writer.flow(&value)?;
            }
            Ok(())
        })?;
        if !self.inline {
            self.new_line();
        }
        self.mark("}");
        Ok(())
    }

    /// Writes a YAML value whose first line starts here.
    fn yaml(&mut self, node: &Node<'_, 'py>) -> PyResult<()> {
        match node {
            Node::List(items) if node.has_children() => {
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        self.new_line();
                    }
                    self.mark("- ");
                    let mut made = None;
                    let item = self.read(&item, &mut made)?;
                    let indent = usize::from(item.has_children());
                    self.nested(indent, |writer| writer.yaml(&item))?;
                }
                Ok(())
            }
            Node::Table(table) if node.has_children() => {
                for (index, (key, value)) in table.iter().enumerate() {
                    if index > 0 {
                        self.new_line();
                    }
                    self.yaml_entry(&key, &value)?;
                }
                Ok(())
            }
            Node::Text(text) if let Some(indicator) = yaml_block_indicator(text) => {
                self.mark(indicator);
                self.indent += 1;
                for line in text.strip_suffix('\n').unwrap_or(text).split('\n') {
                    if line.is_empty() {
                        self.out.push(b'\n');
                    } else {
                        self.new_line();
                        self.out.extend_from_slice(line.as_bytes());
                    }
                }
                self.indent -= 1;
                Ok(())
            }
            _ => self.scalar(node),
        }
    }

    fn yaml_entry(&mut self, key: &Bound<'py, PyAny>, value: &Bound<'py, PyAny>) -> PyResult<()> {
        let start = self.out.len();
        self.key(key)?;
        if self.out.len() - start > MOST_KEY_BYTES {
            self.out.splice(start..start, *b"? ");
            self.new_line();
        }
        self.mark(":");
        let mut made = None;
        let value = self.read(value, &mut made)?;
        if value.has_children() {
            self.nested(1, |writer| {
                writer.new_line();
                writer.yaml(&value)
            })
        } else {
            self.out.push(b' ');
            self.nested(0, |writer| writer.yaml(&value))
        }
    }

    /// Writes the entries of the TOML table at `path`: first values, then tables, which would
    /// otherwise take the values after them as theirs.
    fn toml(&mut self, table: &Bound<'py, PyDict>, path: &mut Vec<u8>) -> PyResult<()> {
        let table = &self.ordered(table)?;
        for (key, value) in table.iter().filter(|(_, value)| !is_toml_section(value)) {
            if !self.out.is_empty() {
                self.new_line();
            }
            self.key(&key)?;
            self.mark(self.colon);
            self.nested(0, |writer| writer.flow(&value))?;
        }
        for (key, value) in table.iter().filter(|(_, value)| is_toml_section(value)) {
            let parent = path.len();
            if parent > 0 {
                path.push(b'.');
            }
            write_key(path, &key, self.mode)?;
            if let Ok(table) = value.cast::<PyDict>() {
                // Tables that only hold tables are named by those.
                let named =
                    !table.is_empty() && table.iter().all(|(_, value)| is_toml_section(&value));
                self.toml_section((!named).then_some(("[", "]")), table, path)?;
            } else if let Ok(tables) = value.cast::<PyList>() {
                self.nested(0, |writer| {
                    (tables.iter()).try_for_each(|table| {
                        writer.toml_section(Some(("[[", "]]")), table.cast()?, path)
                    })
                })?;
            }
            path.truncate(parent);
        }
        Ok(())
    }

    fn toml_section(
        &mut self,
        brackets: Option<(&str, &str)>,
        table: &Bound<'py, PyDict>,
        path: &mut Vec<u8>,
    ) -> PyResult<()> {
        self.read(table, &mut None)?;
        if let Some((open, close)) = brackets {
            if !self.out.is_empty() {
                self.out.push(b'\n');
                self.new_line();
            }
            self.mark(open);
            self.paint(Ink::Strong, |out| out.extend_from_slice(path));
            self.mark(close);
        }
        self.nested(0, |writer| writer.toml(table, path))
    }
}

/// Writes `value` in format `mode` as `style` says.
///
/// # Errors
///
/// Returns `TypeError` for types that the format has nothing for, and `ValueError` for values
/// it can't hold, for values that contain themselves or are nested too deeply, and for an
/// indent in a format other than JSON.
pub(crate) fn dump<'py>(
    value: &Bound<'py, PyAny>,
    mode: StructuredMode,
    style: &Style<'_, 'py>,
) -> PyResult<Bound<'py, PyString>> {
    if style.indent.is_some() && mode != StructuredMode::Json {
        return Err(PyValueError::new_err("indent is only for JSON"));
    }
    let plain = Theme::default();
    let is_compact = mode == StructuredMode::Json && style.indent.is_none();
    let mut writer = Writer {
        out: Vec::new(),
        mode,
        theme: style.theme.unwrap_or(&plain),
        style,
        inline: is_compact,
        fits_lists: style.theme.is_some() || mode == StructuredMode::Toml,
        comma: if is_compact { "," } else { ", " },
        colon: match mode {
            StructuredMode::Toml => " = ",
            _ if is_compact => ":",
            _ => ": ",
        },
        width: style.indent.unwrap_or(2),
        indent: 0,
        depth: 0,
        line_start: 0,
    };
    with_stack_room(|| match mode {
        StructuredMode::Json => writer.flow(value),
        StructuredMode::Yaml => {
            let mut made = None;
            let node = writer.read(value, &mut made)?;
            writer.yaml(&node)
        }
        StructuredMode::Toml => {
            let mut made = None;
            let Node::Table(table) = writer.read(value, &mut made)? else {
                return Err(PyTypeError::new_err("a TOML document must be a dict"));
            };
            writer.nested(0, |writer| writer.toml(&table, &mut Vec::new()))
        }
    })?;
    // `print` ends the last line itself.
    if style.theme.is_none() && mode != StructuredMode::Json && !writer.out.is_empty() {
        writer.out.push(b'\n');
    }
    let text = simdutf8::basic::from_utf8(&writer.out).expect("only UTF-8 is written");
    Ok(PyString::new(value.py(), text))
}
