use pyo3::prelude::*;
use serde::de::Error as _;

use crate::StructuredMode;
use crate::python_bindings::structured_parse_error;
use crate::structured::with_stack_room;

use super::unreadable;

mod builder;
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

pub(super) fn json_document<'py>(py: Python<'py>, text: &str) -> PyResult<Bound<'py, PyAny>> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    with_stack_room(|| read_value(py, text, document_error))
}
