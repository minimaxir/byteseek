use base64::Engine as _;
use libyaml_safer::ScalarStyle as YamlScalarStyle;
use pyo3::IntoPyObjectExt;
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyInt};

use crate::Match;
use crate::SearchConfig;
use crate::StructuredMatch;
use crate::StructuredMode;
use crate::json_scanner::{PathSegment, parse_path_pattern};
use crate::python_bindings::{SearchText, structured_parse_error, to_python_error};
use crate::structured::StructuredEngine;
use crate::structured::predicate::{parse_numeric_text, yaml_integer_text};
use crate::structured::tree::{NodeData, NodeRef, Tree};
use crate::structured::value::{PlainYamlScalarKind, classify_yaml_plain_scalar, mapping_entries};
use crate::structured::yaml_stream::read_yaml;
use crate::structured_predicate::Number;

use super::super::error::character_line_column;
use super::json::KEYS;
use super::{
    DocumentSource, Expanded, MatchValue, NodeContext, build_python, is_block_scalar, python_key,
    unreadable,
};

fn explicit_yaml_string(node: NodeRef<'_, '_>, text: &str, tag: Option<&str>) -> bool {
    if !matches!(tag, Some("tag:yaml.org,2002:str" | "!"))
        || !matches!(node.scalar(), Some((_, YamlScalarStyle::Plain)))
    {
        return false;
    }
    let (start, _) = node.span();
    let Some(source) = text.get(start..) else {
        return false;
    };
    let source = if let Some(anchor) = source.strip_prefix('&') {
        let name_len = anchor
            .bytes()
            .position(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
            .unwrap_or(anchor.len());
        &anchor[name_len..]
    } else {
        source
    };
    source
        .trim_start_matches([' ', '\t', '\r', '\n'])
        .starts_with('!')
}

fn yaml_tag_error(node: NodeRef<'_, '_>, text: &str, tag: &str) -> PyErr {
    let (line, column) = character_line_column(text, node.span().0);
    let name = tag.rsplit(':').next().unwrap_or(tag);
    structured_parse_error(
        StructuredMode::Yaml,
        format!("invalid value for !!{name} at line {line} column {column}"),
    )
}

fn yaml_tagged_scalar<'py>(
    py: Python<'py>,
    node: NodeRef<'_, '_>,
    text: &str,
    tag: &str,
    scalar: Option<(&str, YamlScalarStyle)>,
) -> Option<PyResult<Bound<'py, PyAny>>> {
    let result = match tag {
        "tag:yaml.org,2002:int" => match scalar {
            Some((value, _)) => match python_yaml_integer(py, value) {
                Some(Ok(value)) => Ok(value),
                _ => Err(yaml_tag_error(node, text, tag)),
            },
            None => Err(yaml_tag_error(node, text, tag)),
        },
        "tag:yaml.org,2002:float" => match scalar {
            Some((value, _)) => match parse_numeric_text(value) {
                Ok(Number::Integer(integer)) => (integer as f64).into_bound_py_any(py),
                Ok(Number::Float(number)) => number.into_bound_py_any(py),
                Err(_) => Err(yaml_tag_error(node, text, tag)),
            },
            None => Err(yaml_tag_error(node, text, tag)),
        },
        "tag:yaml.org,2002:bool" => match scalar {
            Some((value, _)) => match classify_yaml_plain_scalar(value, YamlScalarStyle::Plain) {
                PlainYamlScalarKind::Bool(flag) => flag.into_bound_py_any(py),
                _ => Err(yaml_tag_error(node, text, tag)),
            },
            None => Err(yaml_tag_error(node, text, tag)),
        },
        "tag:yaml.org,2002:null" => Ok(py.None().into_bound(py)),
        "tag:yaml.org,2002:binary" => {
            let Some((value, _)) = scalar else {
                return Some(Err(yaml_tag_error(node, text, tag)));
            };
            let normalized = value
                .bytes()
                .filter(|byte| !byte.is_ascii_whitespace())
                .collect::<Vec<_>>();
            match base64::engine::general_purpose::STANDARD.decode(normalized) {
                Ok(decoded) => Ok(PyBytes::new(py, &decoded).into_any()),
                Err(_) => Err(yaml_tag_error(node, text, tag)),
            }
        }
        _ => return None,
    };
    Some(result)
}

fn resolved_yaml<'a, 't>(mut node: NodeRef<'a, 't>) -> NodeRef<'a, 't> {
    let mut seen = Vec::new();
    while node.is_alias() {
        if seen.contains(&node.index()) {
            break;
        }
        seen.push(node.index());
        node = node.resolved();
    }
    node
}

fn build_yaml<'py>(
    py: Python<'py>,
    root: NodeRef<'_, '_>,
    text: &str,
    item: Option<NodeRef<'_, '_>>,
) -> PyResult<Bound<'py, PyAny>> {
    build_yaml_inner::<false>(py, root, text, item, None)
}

fn build_yaml_with_budget<'py>(
    py: Python<'py>,
    root: NodeRef<'_, '_>,
    text: &str,
    item: Option<NodeRef<'_, '_>>,
    budget: Option<&mut usize>,
) -> PyResult<Bound<'py, PyAny>> {
    build_yaml_inner::<true>(py, root, text, item, budget)
}

fn build_yaml_inner<'py, const BUDGET: bool>(
    py: Python<'py>,
    root: NodeRef<'_, '_>,
    text: &str,
    item: Option<NodeRef<'_, '_>>,
    mut budget: Option<&mut usize>,
) -> PyResult<Bound<'py, PyAny>> {
    let mut strings = KEYS.try_lock().ok();
    build_python(py, item.unwrap_or(root), |node| {
        if BUDGET && let Some(remaining) = budget.as_deref_mut() {
            if *remaining == 0 {
                return Err(unreadable(
                    StructuredMode::Yaml,
                    "aliases stand for too many values",
                ));
            }
            *remaining -= 1;
        }
        Ok(match node.data() {
            NodeData::Sequence => Expanded::List(node.items().collect()),
            NodeData::Mapping => Expanded::Dict(
                mapping_entries(node, text, false)
                    .map(|(key, child)| (python_key(py, key, strings.as_deref_mut()), child))
                    .collect(),
            ),
            NodeData::Written(_) | NodeData::Read(..) | NodeData::Alias(_) => {
                let tag = node.tag();
                let scalar = node.scalar();
                let explicit_string = explicit_yaml_string(node, text, tag);
                let tagged = tag.and_then(|tag| yaml_tagged_scalar(py, node, text, tag, scalar));
                Expanded::Value(match tagged {
                    Some(result) => result?,
                    None => match scalar {
                        Some((value, _)) if explicit_string => value.into_bound_py_any(py)?,
                        // A key without a value has null unless it has an explicit string tag.
                        Some(("", YamlScalarStyle::Plain)) if !explicit_string => {
                            py.None().into_bound(py)
                        }
                        Some((value, style)) => yaml_scalar(py, value, style)?,
                        None if explicit_string => "".into_bound_py_any(py)?,
                        None => py.None().into_bound(py),
                    },
                })
            }
        })
    })
}

pub(super) fn yaml_value<'py>(
    py: Python<'py>,
    text: &str,
    column: u32,
) -> PyResult<Bound<'py, PyAny>> {
    // A block scalar needs an owner to be indented from.
    let is_block = is_block_scalar(text) && column > 0;
    let owner = if is_block { "- " } else { "" };
    let indented = format!("{:width$}{owner}{text}", "", width = column as usize);
    // Reading checks nesting depth and alias expansion, which bound the values built here.
    let (documents, error) = read_yaml(&indented);
    let Some(root) = documents.first().and_then(Tree::root) else {
        return match error {
            None => Ok(py.None().into_bound(py)),
            Some(crate::SearchError::StructuredParse { message, .. }) => {
                Err(unreadable(StructuredMode::Yaml, message))
            }
            Some(other) => Err(unreadable(StructuredMode::Yaml, other)),
        };
    };
    let item = is_block.then(|| root.items().next()).flatten();
    build_yaml(py, root, &indented, item)
}

struct YamlDocumentReader<'t> {
    text: &'t str,
    documents: Vec<Tree<'t>>,
    bom: usize,
    budget: usize,
}

impl<'t> YamlDocumentReader<'t> {
    fn new(document: &'t str) -> PyResult<Self> {
        let text = document.strip_prefix('\u{feff}').unwrap_or(document);
        let (documents, error) = read_yaml(text);
        if let Some(error) = error {
            return Err(yaml_document_error(text, error));
        }
        let nodes = documents
            .iter()
            .map(|document| document.nodes().count())
            .sum::<usize>();
        Ok(Self {
            text,
            documents,
            bom: document.len() - text.len(),
            budget: nodes.saturating_mul(64).max(1 << 16),
        })
    }

    fn node(&self, matched: &MatchValue<'_>) -> Option<NodeRef<'_, 't>> {
        let start = matched.start.checked_sub(self.bom)?;
        let end = matched.end.checked_sub(self.bom)?;
        let parsed = parse_path_pattern(matched.path, 0).ok()?;
        let mut segments = parsed.segments.as_slice();
        let document_index = if self.documents.len() > 1 {
            let PathSegment::Index(index) = segments.first()? else {
                return None;
            };
            segments = &segments[1..];
            *index
        } else {
            0
        };
        let mut node = self.documents.get(document_index)?.root()?;
        for segment in segments {
            node = resolved_yaml(node);
            node = match (node.data(), segment) {
                (NodeData::Mapping, PathSegment::Key(key)) => {
                    mapping_entries(node, self.text, false)
                        .find(|(candidate, _)| *candidate == key.as_str())
                        .map(|(_, value)| value)?
                }
                (NodeData::Sequence, PathSegment::Index(index)) => node.children().nth(*index)?,
                _ => return None,
            };
        }
        let node = resolved_yaml(node);
        (matched.node_text.starts_with('*') || node.span() == (start, end)).then_some(node)
    }

    fn value<'py>(
        &mut self,
        py: Python<'py>,
        matched: &MatchValue<'_>,
    ) -> PyResult<Option<Bound<'py, PyAny>>> {
        let mut budget = std::mem::take(&mut self.budget);
        let result = match self.node(matched) {
            Some(node) => {
                build_yaml_with_budget(py, node, self.text, None, Some(&mut budget)).map(Some)
            }
            None => Ok(None),
        };
        self.budget = budget;
        result
    }
}

fn read_match<'py, 't>(
    py: Python<'py>,
    matched: MatchValue<'_>,
    column: u32,
    document: &'t str,
    reader: &mut Option<YamlDocumentReader<'t>>,
) -> PyResult<Bound<'py, PyAny>> {
    let error = match yaml_value(py, matched.node_text, column) {
        Ok(value) => return Ok(value),
        Err(error) => error,
    };
    let reader = match reader {
        Some(reader) => reader,
        None => reader.insert(YamlDocumentReader::new(document)?),
    };
    match reader.value(py, &matched)? {
        Some(value) => Ok(value),
        None => Err(error),
    }
}

pub(crate) fn yaml_match_value<'py>(
    py: Python<'py>,
    matched: MatchValue<'_>,
    document: &str,
    column: u32,
) -> PyResult<Bound<'py, PyAny>> {
    let mut reader = None;
    read_match(py, matched, column, document, &mut reader)
}

/// Reads span-only matches, returning `None` when one needs its document for aliases.
pub(crate) fn yaml_values<'py>(
    py: Python<'py>,
    source: &SearchText,
    matches: Vec<Match>,
) -> PyResult<Option<Vec<Bound<'py, PyAny>>>> {
    let text = source.text(py)?;
    let mut values = Vec::with_capacity(matches.len());
    for matched in matches {
        let Some(node_text) = text.get(matched.start..matched.end) else {
            return Err(unreadable(
                StructuredMode::Yaml,
                "its match span is invalid",
            ));
        };
        let context = NodeContext::of(StructuredMode::Yaml, text, matched.start, node_text, || {
            DocumentSource::Text(source.clone_ref(py))
        });
        let column = match context {
            NodeContext::YamlColumn(column, _) => column,
            _ => 0,
        };
        match yaml_value(py, node_text, column) {
            Ok(value) => values.push(value),
            Err(_) => return Ok(None),
        }
    }
    Ok(Some(values))
}

/// Rebuilds every value from full matches after an alias-related failure.
pub(crate) fn yaml_values_from_full<'py>(
    py: Python<'py>,
    source: &SearchText,
    matches: Vec<StructuredMatch<'_>>,
) -> PyResult<Vec<Bound<'py, PyAny>>> {
    let text = source.text(py)?;
    let mut reader = None;
    let mut values = Vec::with_capacity(matches.len());
    for matched in matches {
        let Some(node_text) = text.get(matched.start..matched.end) else {
            return Err(unreadable(
                StructuredMode::Yaml,
                "its match span is invalid",
            ));
        };
        let context = NodeContext::of(StructuredMode::Yaml, text, matched.start, node_text, || {
            DocumentSource::Text(source.clone_ref(py))
        });
        let column = match context {
            NodeContext::YamlColumn(column, _) => column,
            _ => 0,
        };
        let matched_value = MatchValue {
            node_text,
            path: &matched.path,
            start: matched.start,
            end: matched.end,
        };
        values.push(read_match(py, matched_value, column, text, &mut reader)?);
    }
    Ok(values)
}

fn yaml_document_error(text: &str, error: crate::SearchError) -> PyErr {
    let crate::SearchError::StructuredParse { mode, message } = error else {
        return to_python_error(error);
    };
    if message.contains("line ") && message.contains("column") {
        return to_python_error(crate::SearchError::StructuredParse { mode, message });
    }
    // read_yaml exposes only the formatted SearchError, so its reader offset is parsed here.
    let offset = message
        .split("(offset ")
        .nth(1)
        .and_then(|rest| rest.split([',', ')']).next())
        .and_then(|offset| offset.parse::<usize>().ok())
        .unwrap_or(0);
    let (line, column) = character_line_column(text, offset);
    to_python_error(crate::SearchError::StructuredParse {
        mode,
        message: format!("{message} at line {line} column {column}"),
    })
}

pub(super) fn yaml_document<'py>(py: Python<'py>, text: &str) -> PyResult<Bound<'py, PyAny>> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let (documents, error) = read_yaml(text);
    if let Some(error) = error {
        return Err(yaml_document_error(text, error));
    }
    if documents.len() > 1 {
        return Err(structured_parse_error(
            StructuredMode::Yaml,
            "multiple YAML documents are not allowed",
        ));
    }
    let Some(root) = documents.first().and_then(Tree::root) else {
        return Ok(py.None().into_bound(py));
    };
    build_yaml(py, root, text, None)
}

/// Builds predicate objects from the nodes of one parsed YAML document or stream.
pub(crate) fn yaml_objects<'py>(
    py: Python<'py>,
    engine: &StructuredEngine,
    text: &str,
    config: SearchConfig,
    limit: usize,
) -> PyResult<Vec<Bound<'py, PyAny>>> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let (documents, error) = read_yaml(text);
    if let Some(error) = error {
        return Err(yaml_document_error(text, error));
    }
    let mut values = Vec::new();
    for tree in &documents {
        let Some(root) = tree.root() else {
            continue;
        };
        let remaining = limit.saturating_sub(values.len());
        if remaining == 0 {
            break;
        }
        let nodes = engine
            .yaml_predicate_objects(tree, text, config, remaining)
            .map_err(to_python_error)?;
        for index in nodes {
            values.push(build_yaml(py, root, text, Some(tree.get(index)))?);
        }
    }
    Ok(values)
}

fn python_integer_error(error: PyErr) -> PyErr {
    PyValueError::new_err(format!("YAML integer cannot be converted: {error}"))
}

fn python_yaml_integer<'py>(py: Python<'py>, value: &str) -> Option<PyResult<Bound<'py, PyAny>>> {
    let (text, radix) = yaml_integer_text(value)?;
    Some(
        py.get_type::<PyInt>()
            .call1((text.as_ref(), radix))
            .map_err(python_integer_error),
    )
}

fn yaml_scalar<'py>(
    py: Python<'py>,
    value: &str,
    style: YamlScalarStyle,
) -> PyResult<Bound<'py, PyAny>> {
    match classify_yaml_plain_scalar(value, style) {
        PlainYamlScalarKind::Null => Ok(py.None().into_bound(py)),
        PlainYamlScalarKind::Bool(flag) => flag.into_bound_py_any(py),
        PlainYamlScalarKind::Number => match parse_numeric_text(value) {
            Ok(Number::Integer(number)) => number.into_bound_py_any(py),
            Ok(Number::Float(number)) => match python_yaml_integer(py, value) {
                Some(integer) => integer,
                None => number.into_bound_py_any(py),
            },
            // Predicates can't compare it as a number either, so it stays text.
            Err(_) => match python_yaml_integer(py, value) {
                Some(integer) => integer,
                None => value.into_bound_py_any(py),
            },
        },
        PlainYamlScalarKind::String => value.into_bound_py_any(py),
    }
}
