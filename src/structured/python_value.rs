//! Reads a structured match's `node_text` into the Python value it means, reading scalars as
//! byteseek's predicates do.
//!
//! Values are built without recursion, so a deeply nested document costs heap rather than the
//! calling thread's stack.

use std::fmt;
use std::sync::Arc;

use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList, PyString};

use super::with_stack_room;
use crate::Match;
use crate::StructuredMode;
use crate::python_bindings::SearchText;

mod json;
mod toml;

pub(crate) use self::json::selection::{Selection, select as select_json, selection_values};
mod yaml;

use self::json::{KeyCache, MAX_CACHED_KEY_LEN};

pub(crate) use self::toml::{toml_objects, toml_values};
pub(crate) use self::yaml::{yaml_objects, yaml_values, yaml_values_from_full};

/// The text a TOML match was found in.
///
/// A table written with headers or dotted keys names itself from the table holding it, and
/// text starting its line with `[` may be a header or an element of an array that spans
/// lines, so their `node_text` can't be read alone. They are read from this document by their
/// path instead, which TOML's unique keys make exact.
#[derive(Debug)]
pub(crate) enum DocumentSource {
    /// The text given to `find_structured`, retained for later value reads.
    Text(SearchText),
    /// A file's contents, shared by the matches found in it.
    File(Arc<str>),
}

impl DocumentSource {
    fn clone_ref(&self, py: Python<'_>) -> Self {
        match self {
            Self::Text(text) => Self::Text(text.clone_ref(py)),
            Self::File(contents) => Self::File(Arc::clone(contents)),
        }
    }

    fn text<'a>(&'a self, py: Python<'a>) -> PyResult<&'a str> {
        match self {
            Self::Text(text) => text.text(py),
            Self::File(contents) => Ok(contents),
        }
    }
}

/// Whether a TOML node at `start` begins its line, ignoring a leading byte order mark.
pub(crate) fn toml_starts_line(haystack: &str, start: usize) -> bool {
    let before = &haystack[..start];
    let before = before.strip_prefix('\u{feff}').unwrap_or(before);
    before
        .trim_end_matches([' ', '\t'])
        .bytes()
        .next_back()
        .is_none_or(|byte| byte == b'\n')
}

/// The part of a structured match needed to read its value.
#[derive(Clone, Copy)]
pub(crate) struct MatchValue<'a> {
    pub(crate) node_text: &'a str,
    pub(crate) path: &'a str,
    pub(crate) start: usize,
    pub(crate) end: usize,
}

/// What a pickled match holds of its document and value-reading context.
pub(crate) type ContextState = (Option<u32>, Option<(Py<PyAny>, bool)>);

/// What reading a match's `node_text` needs from the text around it.
#[derive(Debug)]
pub(crate) enum NodeContext {
    /// The text reads as a value by itself.
    Standalone,
    /// A YAML node spanning lines whose first line starts this many characters into its
    /// line. The lines after it keep their indentation, so the first line needs it back. For
    /// a block scalar, it is where the key or the list item that the scalar belongs to
    /// starts, which its indentation counts from.
    /// A YAML node's indentation, with its document only when `*` may need alias fallback.
    YamlColumn(u32, Option<DocumentSource>),
    /// A TOML node, with the document it was found in.
    Toml {
        source: DocumentSource,
        /// Whether the text starts its line, as headers and arrays of tables do.
        starts_line: bool,
    },
}

impl NodeContext {
    /// Finds what the node at `start` in `haystack`, written as `node_text`, needs to be read.
    /// `document_source` gives the searched document, and is called only when it is needed.
    pub(crate) fn of(
        mode: StructuredMode,
        haystack: &str,
        start: usize,
        node_text: &str,
        document_source: impl FnOnce() -> DocumentSource,
    ) -> Self {
        let before = &haystack[..start];
        // A byte order mark takes no column.
        let before = before.strip_prefix('\u{feff}').unwrap_or(before);
        match mode {
            StructuredMode::Json => Self::Standalone,
            StructuredMode::Yaml => {
                let multiline = memchr::memchr(b'\n', node_text.as_bytes()).is_some();
                let column = if multiline {
                    let line_start = before.rfind('\n').map_or(0, |newline| newline + 1);
                    let line = &before[line_start..];
                    if is_block_scalar(node_text) {
                        owner_column(line)
                    } else {
                        line.chars().count()
                    }
                } else {
                    0
                };
                let column = u32::try_from(column).ok();
                if node_text.as_bytes().contains(&b'*') {
                    return Self::YamlColumn(column.unwrap_or(0), Some(document_source()));
                }
                match (multiline, column) {
                    (true, Some(column)) if column > 0 => Self::YamlColumn(column, None),
                    _ => Self::Standalone,
                }
            }
            StructuredMode::Toml => Self::Toml {
                source: document_source(),
                starts_line: toml_starts_line(haystack, start),
            },
        }
    }

    /// The YAML column, and the document and TOML starts-line flag in a pickle.
    pub(crate) fn parts(&self, py: Python<'_>) -> ContextState {
        match self {
            Self::Standalone => (None, None),
            Self::YamlColumn(column, source) => match source {
                Some(source) => (
                    Some(*column),
                    Some((Self::document_object(source, py), false)),
                ),
                None => (Some(*column), None),
            },
            Self::Toml {
                source,
                starts_line,
            } => (
                None,
                Some((Self::document_object(source, py), *starts_line)),
            ),
        }
    }

    fn document_object(source: &DocumentSource, py: Python<'_>) -> Py<PyAny> {
        match source {
            DocumentSource::Text(text) => text.object(py),
            DocumentSource::File(contents) => PyString::new(py, contents).into_any().unbind(),
        }
    }

    /// Like [`Self::parts`], with `document` as the searched text of a node's document.
    pub(crate) fn parts_in(&self, py: Python<'_>, document: &Py<PyAny>) -> ContextState {
        match self {
            Self::YamlColumn(column, source) => (
                Some(*column),
                source.as_ref().map(|_| (document.clone_ref(py), false)),
            ),
            Self::Toml { starts_line, .. } => (None, Some((document.clone_ref(py), *starts_line))),
            Self::Standalone => self.parts(py),
        }
    }

    pub(crate) fn from_parts((column, document): ContextState) -> Self {
        match (column, document) {
            (Some(column), Some((document, _))) => Self::YamlColumn(
                column,
                Some(DocumentSource::Text(SearchText::from_object(document))),
            ),
            (None, Some((document, starts_line))) => Self::Toml {
                source: DocumentSource::Text(SearchText::from_object(document)),
                starts_line,
            },
            (Some(column), None) => Self::YamlColumn(column, None),
            (None, None) => Self::Standalone,
        }
    }

    /// Copies the context for another match object, sharing its document.
    pub(crate) fn clone_ref(&self, py: Python<'_>) -> Self {
        match self {
            Self::Standalone => Self::Standalone,
            Self::YamlColumn(column, source) => {
                Self::YamlColumn(*column, source.as_ref().map(|source| source.clone_ref(py)))
            }
            Self::Toml {
                source,
                starts_line,
            } => Self::Toml {
                source: source.clone_ref(py),
                starts_line: *starts_line,
            },
        }
    }
}

/// Reads a match in a document of format `mode` into Python objects.
///
/// # Errors
///
/// Returns `ValueError` when the value cannot be read or its alias expansion is too large.
pub(crate) fn node_value<'py>(
    py: Python<'py>,
    mode: StructuredMode,
    matched: MatchValue<'_>,
    context: &NodeContext,
) -> PyResult<Bound<'py, PyAny>> {
    // The JSON and TOML parsers recurse per nesting level.
    with_stack_room(|| match (mode, context) {
        (StructuredMode::Json, _) => json::json_value(py, matched.node_text),
        (StructuredMode::Yaml, NodeContext::YamlColumn(column, source)) => {
            if let Some(source) = source {
                let document = source.text(py)?;
                yaml::yaml_match_value(py, matched, document, *column)
            } else {
                yaml::yaml_value(py, matched.node_text, *column)
            }
        }
        (StructuredMode::Yaml, _) => yaml::yaml_value(py, matched.node_text, 0),
        (
            StructuredMode::Toml,
            NodeContext::Toml {
                source,
                starts_line,
            },
        ) => toml::toml_value(py, matched.node_text, matched.path, *starts_line, source),
        (StructuredMode::Toml, NodeContext::Standalone | NodeContext::YamlColumn(..)) => Err(
            unreadable(StructuredMode::Toml, "the searched document is unavailable"),
        ),
    })
}

/// Reads every matched JSON span through one call from the Python binding.
///
/// # Errors
///
/// Returns `ValueError` when a span doesn't read as one JSON value.
pub(crate) fn json_values<'py>(
    py: Python<'py>,
    source: &str,
    matches: Vec<Match>,
) -> PyResult<Vec<Bound<'py, PyAny>>> {
    json::json_values(py, source, matches)
}

/// Reads a whole document into the Python value of its root path.
pub(crate) fn document_value<'py>(
    py: Python<'py>,
    mode: StructuredMode,
    text: &str,
) -> PyResult<Bound<'py, PyAny>> {
    with_stack_room(|| match mode {
        StructuredMode::Json => json::json_document(py, text),
        StructuredMode::Yaml => yaml::yaml_document(py, text),
        StructuredMode::Toml => toml::toml_document(py, text),
    })
}

fn is_block_scalar(yaml: &str) -> bool {
    let mut words = yaml.split_whitespace();
    let first = words.find(|word| !word.starts_with(['!', '&']));
    first.is_some_and(|word| word.starts_with(['|', '>']))
}

/// The column of the key or the list item that the block scalar after `line` is the value of.
fn owner_column(line: &str) -> usize {
    let mut column = 0;
    let mut item = 0;
    let mut rest = line;
    loop {
        let trimmed = rest.trim_start_matches(' ');
        column += rest.len() - trimmed.len();
        let Some(after) = trimmed
            .strip_prefix(['-', '?'])
            .filter(|after| after.starts_with(' '))
        else {
            // Without a key, only a tag or an anchor may come before the scalar.
            return if trimmed.contains(':') { column } else { item };
        };
        item = column;
        column += 1;
        rest = after;
    }
}

fn unreadable(mode: StructuredMode, reason: impl fmt::Display) -> PyErr {
    pyo3::exceptions::PyValueError::new_err(format!(
        "node_text does not read as a {} value: {reason}",
        mode.name()
    ))
}

#[inline]
fn python_key<'py>(
    py: Python<'py>,
    text: &str,
    strings: Option<&mut KeyCache>,
) -> Bound<'py, PyString> {
    if let Some(strings) = strings
        && text.len() <= MAX_CACHED_KEY_LEN
    {
        return strings
            .get_or_insert_with(text, || PyString::new(py, text).unbind())
            .clone_ref(py)
            .into_bound(py);
    }
    PyString::new(py, text)
}

/// A node's Python value, or the children of the `list` or `dict` it becomes.
enum Expanded<'py, N> {
    Value(Bound<'py, PyAny>),
    List(Vec<N>),
    Dict(Vec<(Bound<'py, PyString>, N)>),
}

/// An open `list` or `dict` with the children it has left to build.
enum OpenContainer<'py, N> {
    List(Bound<'py, PyList>, std::vec::IntoIter<N>),
    /// The key is that of the child being built.
    Dict(
        Bound<'py, PyDict>,
        std::vec::IntoIter<(Bound<'py, PyString>, N)>,
        Option<Bound<'py, PyString>>,
    ),
}

/// Builds the Python value of `root` depth first with a heap stack of open containers,
/// expanding each node with `expand`.
fn build_python<'py, N>(
    py: Python<'py>,
    root: N,
    mut expand: impl FnMut(N) -> PyResult<Expanded<'py, N>>,
) -> PyResult<Bound<'py, PyAny>> {
    let mut open: Vec<OpenContainer<'py, N>> = Vec::new();
    let mut node = root;
    loop {
        let mut finished = match expand(node)? {
            Expanded::Value(value) => Some(value),
            Expanded::List(items) => {
                open.push(OpenContainer::List(PyList::empty(py), items.into_iter()));
                None
            }
            Expanded::Dict(entries) => {
                open.push(OpenContainer::Dict(
                    PyDict::new(py),
                    entries.into_iter(),
                    None,
                ));
                None
            }
        };
        // Add finished values to their containers, closing each container whose children are
        // all built, until a child is left to build.
        node = loop {
            let Some(container) = open.last_mut() else {
                // Only the root finishes with no container open.
                return Ok(finished.unwrap_or_else(|| py.None().into_bound(py)));
            };
            let next = match container {
                OpenContainer::List(list, items) => {
                    if let Some(value) = finished.take() {
                        list.append(value)?;
                    }
                    items.next()
                }
                OpenContainer::Dict(dict, entries, key) => {
                    if let (Some(value), Some(key)) = (finished.take(), key.take()) {
                        dict.set_item(key, value)?;
                    }
                    entries.next().map(|(next_key, child)| {
                        *key = Some(next_key);
                        child
                    })
                }
            };
            if let Some(next) = next {
                break next;
            }
            finished = open.pop().map(|closed| match closed {
                OpenContainer::List(list, _) => list.into_any(),
                OpenContainer::Dict(dict, ..) => dict.into_any(),
            });
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context_at(mode: StructuredMode, haystack: &str, node_text: &str) -> NodeContext {
        let start = haystack
            .find(node_text)
            .expect("the node is in the haystack");
        NodeContext::of(mode, haystack, start, node_text, || {
            DocumentSource::File(Arc::from(haystack))
        })
    }

    fn starts_line(context: &NodeContext) -> Option<bool> {
        match context {
            NodeContext::Toml { starts_line, .. } => Some(*starts_line),
            NodeContext::Standalone | NodeContext::YamlColumn(..) => None,
        }
    }

    #[test]
    fn yaml_nodes_spanning_lines_keep_their_column_in_characters() {
        let haystack = "spec:\n  - ключ: 1\n    b: 2\n";
        let column = |node_text| match context_at(StructuredMode::Yaml, haystack, node_text) {
            NodeContext::YamlColumn(column, _) => Some(column),
            NodeContext::Standalone | NodeContext::Toml { .. } => None,
        };

        assert_eq!(column("ключ: 1\n    b: 2\n"), Some(4));
        assert_eq!(column("1"), None);
        assert_eq!(column("spec:\n  - ключ"), None);
    }

    #[test]
    fn byte_order_marks_take_no_column() {
        let yaml = context_at(
            StructuredMode::Yaml,
            "\u{feff}- a: 1\n  b: 2\n",
            "a: 1\n  b: 2\n",
        );
        let toml = context_at(StructuredMode::Toml, "\u{feff}[a]\nb = 1\n", "[a]\nb = 1\n");

        assert!(matches!(yaml, NodeContext::YamlColumn(2, None)), "{yaml:?}");
        assert_eq!(starts_line(&toml), Some(true));
    }

    #[test]
    fn yaml_block_scalars_keep_the_column_of_their_key_or_item() {
        for (line, column) in [
            ("  key: ", 2),
            ("  - ", 2),
            ("  - key: ", 4),
            (" - - ", 3),
            ("  - &a ", 2),
            ("  ключ: !!str ", 2),
        ] {
            let haystack = format!("{line}|2\n        x\n");

            let context = context_at(StructuredMode::Yaml, &haystack, "|2\n        x\n");

            assert!(
                matches!(context, NodeContext::YamlColumn(found, _) if found == column),
                "{line}"
            );
        }
        assert!(is_block_scalar("&a !!str |2\n  x\n") && !is_block_scalar("a: |\n  x\n"));
    }

    #[test]
    fn toml_text_starting_its_line_is_marked() {
        let haystack = "a = [\n  [\"x\"],\n]\n  [t]\nk = 1\n";
        let marked =
            |node_text| starts_line(&context_at(StructuredMode::Toml, haystack, node_text));

        assert_eq!(marked("[t]\nk = 1"), Some(true));
        assert_eq!(marked("[\"x\"]"), Some(true));
        assert_eq!(marked("[\n  [\"x\"],\n]"), Some(false));
        assert_eq!(
            starts_line(&context_at(StructuredMode::Json, "{\"a\":\n[1]}", "[1]")),
            None
        );
    }
}
