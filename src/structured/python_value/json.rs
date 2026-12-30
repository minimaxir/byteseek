use pyo3::prelude::*;
use serde::de::Error as _;

use crate::python_bindings::structured_parse_error;
use crate::structured::json_marks::scan::Scanner;
use crate::structured::with_stack_room;
use crate::{Match, StructuredMode};

use super::unreadable;

mod builder;
pub(super) use builder::{KEYS, KeyCache, MAX_CACHED_KEY_LEN};
mod number;
pub(super) mod selection;

fn invalid_json(text: &str) -> serde_json::Error {
    match serde_json::from_str::<serde_json::Value>(text) {
        Err(error) => error,
        Ok(_) => serde_json::Error::custom("the JSON reader can't read this document"),
    }
}

fn value_error(error: serde_json::Error) -> PyErr {
    unreadable(StructuredMode::Json, error)
}

fn document_error(error: serde_json::Error) -> PyErr {
    structured_parse_error(StructuredMode::Json, error)
}

fn read_value<'py>(
    py: Python<'py>,
    text: &str,
    invalid: fn(serde_json::Error) -> PyErr,
) -> PyResult<Bound<'py, PyAny>> {
    let mut strings = builder::KEYS.try_lock().ok();
    let result = match strings.as_deref_mut() {
        Some(strings) => builder::build_scan(py, text, Some(strings)),
        None => builder::build_scan(py, text, None),
    };
    match result {
        Ok(value) => Ok(value),
        Err((builder::BuildError::Python, Some(error))) => Err(error),
        Err((builder::BuildError::Python, None)) | Err((builder::BuildError::Syntax, _)) => {
            Err(invalid(invalid_json(text)))
        }
    }
}

pub(super) fn json_value<'py>(py: Python<'py>, text: &str) -> PyResult<Bound<'py, PyAny>> {
    read_value(py, text, value_error)
}

/// Reads the values at the spans `matches` of `source`, which is one JSON document or a stream.
pub(super) fn json_values<'py>(
    py: Python<'py>,
    source: &str,
    matches: Vec<Match>,
) -> PyResult<Vec<Bound<'py, PyAny>>> {
    let mut strings = builder::KEYS.try_lock().ok();
    let mut builder = builder::Builder::new(py, strings.as_deref_mut(), false);
    let mut scanner = Scanner::new(source);
    matches
        .into_iter()
        .map(|Match { start, end, .. }| {
            let is_read = scanner.seek_value(start)
                && scanner.value(&mut builder, start, 0).ok() == Some(end)
                && !scanner.marks.invalid;
            match builder.finish_value() {
                Ok(value) if is_read => Ok(value),
                // Alone, the value is read the same way, or its error is worded.
                _ => json_value(py, &source[start..end]),
            }
        })
        .collect()
}

pub(super) fn json_document<'py>(py: Python<'py>, text: &str) -> PyResult<Bound<'py, PyAny>> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    with_stack_room(|| read_value(py, text, document_error))
}
