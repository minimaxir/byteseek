use pyo3::prelude::*;

use super::builder::{self, KeyCache};
use super::json_value;
use crate::structured::json_marks::select::{Sink, Walk, make_walk, prepare, run, span_search};
use crate::structured::{StructuredEngine, with_stack_room};
use crate::{BYTE_ORDER_MARK, Match, SearchConfig};

pub(crate) enum SelectionValue<'py> {
    Span(Match),
    Value(Bound<'py, PyAny>),
}

pub(crate) enum Selection<'py> {
    Spans(Vec<Match>),
    Values(Vec<SelectionValue<'py>>),
}

struct Values<'py, 'cache> {
    builder: builder::Builder<'py, 'cache>,
    results: Vec<SelectionValue<'py>>,
    limit: usize,
}

impl<'py, 'cache> Values<'py, 'cache> {
    fn new(py: Python<'py>, limit: usize, strings: Option<&'cache mut KeyCache>) -> Self {
        Self {
            builder: builder::Builder::new(py, strings, true),
            results: Vec::new(),
            limit,
        }
    }
}

impl<'a, 'py, 'cache> Sink<'a> for Values<'py, 'cache> {
    fn value(
        &mut self,
        walk: &mut Walk<'a>,
        at: usize,
        depth: usize,
        state: u64,
        accepted: u64,
    ) -> Option<usize> {
        if self.results.len() >= self.limit {
            return walk.skim(at, depth);
        }
        let container = matches!(walk.byte(at), Some(b'{' | b'['));
        if !container || state == 0 {
            let end = walk.scanner.value(&mut self.builder, at, depth).ok()?;
            let value = self.builder.finish_value().ok()?;
            self.results.push(SelectionValue::Value(value));
            return Some(end);
        }
        let bit = accepted.trailing_zeros() as usize;
        let pattern_index = walk.selector.patterns[bit].index;
        self.results.push(SelectionValue::Span(Match {
            start: at,
            end: at,
            pattern_index,
        }));
        let index = self.results.len() - 1;
        let end = match walk.byte(at)? {
            b'{' => walk.object(self, depth, state)?,
            b'[' => walk.list(self, depth, state)?,
            _ => return None,
        };
        if let SelectionValue::Span(matched) = &mut self.results[index] {
            matched.end = end;
        }
        Some(end)
    }
}

pub(crate) fn selection_values<'py>(
    py: Python<'py>,
    source: &str,
    values: Vec<SelectionValue<'py>>,
) -> PyResult<Vec<Bound<'py, PyAny>>> {
    values
        .into_iter()
        .map(|value| match value {
            SelectionValue::Value(value) => Ok(value),
            SelectionValue::Span(matched) => json_value(py, &source[matched.start..matched.end]),
        })
        .collect()
}

pub(crate) fn select<'py>(
    py: Python<'py>,
    engine: &StructuredEngine,
    input: &str,
    config: SearchConfig,
    limit: usize,
) -> Option<Selection<'py>> {
    let selector = prepare(engine, config, limit)?;
    let document = input.strip_prefix(BYTE_ORDER_MARK).unwrap_or(input);
    let offset = input.len() - document.len();
    if selector.patterns.len() != 1 {
        let mut matches = py.detach(|| span_search(selector, document, limit))?;
        for matched in &mut matches {
            matched.start += offset;
            matched.end += offset;
        }
        return Some(Selection::Spans(matches));
    }
    let mut walk = make_walk(selector, document);
    let first = walk.scanner.marks.next();
    let state = walk.selector.initial();
    let mut strings = builder::KEYS.try_lock().ok();
    let mut values = Values::new(py, limit, strings.as_deref_mut());
    with_stack_room(|| run(&mut walk, &mut values, first, state))?;
    for result in &mut values.results {
        if let SelectionValue::Span(matched) = result {
            matched.start += offset;
            matched.end += offset;
        }
    }
    Some(Selection::Values(values.results))
}
