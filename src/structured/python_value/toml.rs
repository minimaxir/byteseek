use pyo3::IntoPyObjectExt;
use pyo3::prelude::*;
use pyo3::types::{PyDate, PyDateTime, PyDelta, PyTime, PyTzInfo};
use toml_spanner::{
    DateTime as TomlDateTime, Item as TomlItem, TimeOffset as TomlTimeOffset, Value as TomlValue,
};

use crate::json_scanner::{PathSegment, parse_path_pattern};
use crate::python_bindings::to_python_error;
use crate::structured::StructuredEngine;
use crate::{SearchConfig, StructuredMatch, StructuredMode};

use super::super::error::toml_parse_error;
use super::super::value::toml_item_span;
use super::{DocumentSource, Expanded, build_python, toml_starts_line, unreadable};

pub(super) fn toml_document<'py>(py: Python<'py>, text: &str) -> PyResult<Bound<'py, PyAny>> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let arena = toml_spanner::Arena::new();
    let document = toml_spanner::parse(text, &arena)
        .map_err(|error| to_python_error(toml_parse_error(text, &error)))?;
    toml_item(py, document.table().as_item())
}

/// Builds predicate objects from the items of one parsed TOML document.
pub(crate) fn toml_objects<'py>(
    py: Python<'py>,
    engine: &StructuredEngine,
    text: &str,
    config: SearchConfig,
    limit: usize,
) -> PyResult<Vec<Bound<'py, PyAny>>> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let arena = toml_spanner::Arena::new();
    let document = toml_spanner::parse(text, &arena)
        .map_err(|error| to_python_error(toml_parse_error(text, &error)))?;
    let items = engine
        .toml_predicate_objects(document.table().as_item(), text, config, limit)
        .map_err(to_python_error)?;
    items.into_iter().map(|item| toml_item(py, item)).collect()
}

/// Converts all matches from one parse of their TOML document.
pub(crate) fn toml_values<'py>(
    py: Python<'py>,
    text: &str,
    matches: Vec<StructuredMatch<'_>>,
    source: &DocumentSource,
) -> PyResult<Vec<Bound<'py, PyAny>>> {
    let arena = toml_spanner::Arena::new();
    let document = toml_spanner::parse(text, &arena)
        .map_err(|error| to_python_error(toml_parse_error(text, &error)))?;
    let mut values = Vec::with_capacity(matches.len());
    for matched in matches {
        let starts_line = toml_starts_line(text, matched.start);
        let item = parse_path_pattern(&matched.path, 0)
            .ok()
            .and_then(|parsed| {
                parsed
                    .segments
                    .iter()
                    .try_fold(document.table().as_item(), |item, segment| match segment {
                        PathSegment::Key(key) => item.as_table()?.get(key),
                        PathSegment::Index(index) => item.as_array()?.get(*index),
                    })
            });
        if let Some(item) =
            item.filter(|item| toml_item_span(item, text) == (matched.start, matched.end))
        {
            values.push(toml_item(py, item)?);
        } else {
            values.push(toml_value(
                py,
                matched.node_text,
                &matched.path,
                starts_line,
                source,
            )?);
        }
    }
    Ok(values)
}

pub(super) fn toml_value<'py>(
    py: Python<'py>,
    text: &str,
    path: &str,
    starts_line: bool,
    source: &DocumentSource,
) -> PyResult<Bound<'py, PyAny>> {
    let arena = toml_spanner::Arena::new();
    // Text written after a key, or as an array element, reads after one. Table text, such as
    // dotted keys in an inline table, doesn't, and falls through to the document.
    if !(starts_line && text.starts_with('[')) {
        let assignment = format!("v = {text}");
        if let Ok(document) = toml_spanner::parse(&assignment, &arena) {
            let table = document.table();
            if let Some(item) = table.get("v").filter(|_| table.len() == 1) {
                return toml_item(py, item);
            }
        }
    }
    let document = toml_spanner::parse(source.text(py)?, &arena)
        .map_err(|error| unreadable(StructuredMode::Toml, error))?;
    let segments = parse_path_pattern(path, 0)
        .map_err(|error| unreadable(StructuredMode::Toml, error))?
        .segments;
    let item = segments
        .iter()
        .try_fold(document.table().as_item(), |item, segment| match segment {
            PathSegment::Key(key) => item.as_table()?.get(key),
            PathSegment::Index(index) => item.as_array()?.get(*index),
        })
        .ok_or_else(|| unreadable(StructuredMode::Toml, "its path isn't in the document"))?;
    toml_item(py, item)
}

fn toml_item<'py>(py: Python<'py>, item: &TomlItem<'_>) -> PyResult<Bound<'py, PyAny>> {
    build_python(py, item, |item| {
        Ok(match item.value() {
            TomlValue::String(text) => Expanded::Value(text.into_bound_py_any(py)?),
            TomlValue::Integer(integer) => {
                Expanded::Value(integer.as_i128().into_bound_py_any(py)?)
            }
            TomlValue::Float(number) => Expanded::Value(number.into_bound_py_any(py)?),
            TomlValue::Boolean(flag) => Expanded::Value(flag.into_bound_py_any(py)?),
            TomlValue::DateTime(datetime) => Expanded::Value(toml_datetime(py, datetime)?),
            TomlValue::Array(items) => Expanded::List(items.iter().collect()),
            TomlValue::Table(table) => Expanded::Dict(
                table
                    .entries()
                    .iter()
                    .map(|(key, child)| (key.name, child))
                    .collect(),
            ),
        })
    })
}

/// Converts a TOML datetime to `datetime`, `date`, or `time`, with a fixed `tzinfo` when it
/// has an offset. Python keeps microseconds, so finer fractions are truncated, and a value
/// Python can't hold, such as year 0 or a leap second, raises `ValueError`.
fn toml_datetime<'py>(py: Python<'py>, datetime: &TomlDateTime) -> PyResult<Bound<'py, PyAny>> {
    let tzinfo = match datetime.offset() {
        None => None,
        Some(TomlTimeOffset::Z) => Some(PyTzInfo::utc(py)?.to_owned()),
        Some(TomlTimeOffset::Custom { minutes }) => Some(PyTzInfo::fixed_offset(
            py,
            PyDelta::new(py, 0, i32::from(minutes) * 60, 0, true)?,
        )?),
    };
    match (datetime.date(), datetime.time()) {
        (Some(date), Some(time)) => Ok(PyDateTime::new(
            py,
            i32::from(date.year),
            date.month,
            date.day,
            time.hour,
            time.minute,
            time.second,
            time.nanosecond / 1_000,
            tzinfo.as_ref(),
        )?
        .into_any()),
        (Some(date), None) => {
            Ok(PyDate::new(py, i32::from(date.year), date.month, date.day)?.into_any())
        }
        (None, time) => {
            let time = time.ok_or_else(|| unreadable(StructuredMode::Toml, "an empty datetime"))?;
            Ok(PyTime::new(
                py,
                time.hour,
                time.minute,
                time.second,
                time.nanosecond / 1_000,
                tzinfo.as_ref(),
            )?
            .into_any())
        }
    }
}
