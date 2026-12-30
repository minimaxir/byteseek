use std::sync::Mutex;

use pyo3::IntoPyObjectExt;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyDictMethods, PyList, PyListMethods, PyString};

use super::number::{Number, number as parse_number};
use crate::structured::json_marks::scan;
use crate::structured::json_marks::words::words;

pub(crate) const KEY_CACHE_LEN: usize = 1024;
pub(crate) const MAX_CACHED_KEY_LEN: usize = 64;
const MAX_WORD_LEN: usize = 16;

pub(crate) type KeyCache = Table<Py<PyString>, KEY_CACHE_LEN>;

/// Process-wide key cache, allocated on first use and never cleared between calls.
/// At most 1,024 keys of at most 64 bytes are retained. Entries occupy about 48 KB;
/// retained Python strings and long-key text are additional.
pub(crate) static KEYS: Mutex<KeyCache> = Mutex::new(Table::new());

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BuildError {
    Python,
    Syntax,
}

pub(super) fn build_scan<'py>(
    py: Python<'py>,
    input: &str,
    strings: Option<&mut KeyCache>,
) -> Result<Bound<'py, PyAny>, (BuildError, Option<PyErr>)> {
    let mut builder = Builder::new(py, strings, false);
    let result = scan::scan(input, &mut builder);
    let python = builder.error.take();
    match result {
        Ok(()) => builder.finish_value().map_err(|error| (error, None)),
        Err(scan::ScanError::Syntax) => Err((BuildError::Syntax, python)),
        Err(scan::ScanError::Visitor(error)) => Err((error, python)),
    }
}

enum Frame<'py> {
    List {
        list: Bound<'py, PyList>,
    },
    Object {
        dict: Bound<'py, PyDict>,
        key: Option<Bound<'py, PyString>>,
    },
}

pub(super) struct Builder<'py, 'cache> {
    py: Python<'py>,
    frames: Vec<Frame<'py>>,
    root: Option<Bound<'py, PyAny>>,
    strings: Option<&'cache mut KeyCache>,
    error: Option<PyErr>,
    rejects_duplicates: bool,
}

impl<'py, 'cache> Builder<'py, 'cache> {
    pub(super) fn new(
        py: Python<'py>,
        strings: Option<&'cache mut KeyCache>,
        rejects_duplicates: bool,
    ) -> Self {
        Self {
            py,
            frames: Vec::new(),
            root: None,
            strings,
            error: None,
            rejects_duplicates,
        }
    }

    #[cold]
    fn python_error(slot: &mut Option<PyErr>, error: PyErr) -> BuildError {
        *slot = Some(error);
        BuildError::Python
    }

    fn push(&mut self, value: Bound<'py, PyAny>) -> Result<(), BuildError> {
        let error_slot = &mut self.error;
        match self.frames.last_mut() {
            Some(Frame::List { list }) => list
                .append(value)
                .map_err(|error| Self::python_error(error_slot, error))?,
            Some(Frame::Object { dict, key }) => {
                let key = key.take().ok_or(BuildError::Syntax)?;
                dict.set_item(key, value)
                    .map_err(|error| Self::python_error(error_slot, error))?;
            }
            None => {
                if self.root.is_some() {
                    return Err(BuildError::Syntax);
                }
                self.root = Some(value);
            }
        }
        Ok(())
    }

    fn string(&mut self, value: &str, is_key: bool) -> Result<(), BuildError> {
        if is_key {
            let key = self.cached_key(value)?;
            match self.frames.last_mut() {
                Some(Frame::Object { key: pending, .. }) if pending.is_none() => {
                    *pending = Some(key);
                    Ok(())
                }
                _ => Err(BuildError::Syntax),
            }
        } else {
            self.push(PyString::new(self.py, value).into_any())
        }
    }

    fn cached_key(&mut self, value: &str) -> Result<Bound<'py, PyString>, BuildError> {
        if value.len() > MAX_CACHED_KEY_LEN {
            return Ok(PyString::new(self.py, value));
        }
        let Some(strings) = self.strings.as_mut() else {
            return Ok(PyString::new(self.py, value));
        };
        let py = self.py;
        let string = strings.get_or_insert_with(value, || PyString::new(py, value).unbind());
        Ok(string.clone_ref(py).into_bound(py))
    }

    fn int_i64(&mut self, value: i64) -> Result<(), BuildError> {
        let value = value
            .into_bound_py_any(self.py)
            .map_err(|error| Self::python_error(&mut self.error, error))?;
        self.push(value)
    }

    fn int_u64(&mut self, value: u64) -> Result<(), BuildError> {
        let value = value
            .into_bound_py_any(self.py)
            .map_err(|error| Self::python_error(&mut self.error, error))?;
        self.push(value)
    }

    fn float(&mut self, value: f64) -> Result<(), BuildError> {
        let value = value
            .into_bound_py_any(self.py)
            .map_err(|error| Self::python_error(&mut self.error, error))?;
        self.push(value)
    }

    pub(super) fn finish_value(&mut self) -> Result<Bound<'py, PyAny>, BuildError> {
        let result = if self.frames.is_empty() {
            self.root.take().ok_or(BuildError::Syntax)
        } else {
            Err(BuildError::Syntax)
        };
        if result.is_err() {
            self.frames.clear();
            self.root = None;
            self.error = None;
        }
        result
    }
}

impl<'py, 'input, 'cache> scan::Visitor<'input> for Builder<'py, 'cache> {
    type Error = BuildError;

    fn string(&mut self, value: &'input str, is_key: bool) -> Result<(), BuildError> {
        Builder::string(self, value, is_key)
    }

    fn escaped_string(&mut self, value: &str, is_key: bool) -> Result<(), BuildError> {
        Builder::string(self, value, is_key)
    }

    fn number(&mut self, rest: &'input [u8]) -> Result<Option<usize>, BuildError> {
        let Some((value, length)) = parse_number(rest) else {
            return Ok(None);
        };
        match value {
            Number::Int(value) => self.int_i64(value)?,
            Number::Unsigned(value) => self.int_u64(value)?,
            Number::Float(value) => self.float(value)?,
        }
        Ok(Some(length))
    }

    fn boolean(&mut self, value: bool) -> Result<(), BuildError> {
        let value = value
            .into_bound_py_any(self.py)
            .map_err(|error| Self::python_error(&mut self.error, error))?;
        self.push(value)
    }

    fn null(&mut self) -> Result<(), BuildError> {
        self.push(self.py.None().into_bound(self.py).into_any())
    }

    fn begin_list(&mut self) -> Result<(), BuildError> {
        self.frames.push(Frame::List {
            list: PyList::empty(self.py),
        });
        Ok(())
    }

    fn end_list(&mut self, _count: usize) -> Result<(), BuildError> {
        let Some(Frame::List { list }) = self.frames.pop() else {
            return Err(BuildError::Syntax);
        };
        self.push(list.into_any())
    }

    fn begin_object(&mut self) -> Result<(), BuildError> {
        self.frames.push(Frame::Object {
            dict: PyDict::new(self.py),
            key: None,
        });
        Ok(())
    }

    fn end_object(&mut self, count: usize) -> Result<(), BuildError> {
        let Some(Frame::Object { dict, key }) = self.frames.pop() else {
            return Err(BuildError::Syntax);
        };
        if key.is_some() || (self.rejects_duplicates && dict.len() != count) {
            return Err(BuildError::Syntax);
        }
        self.push(dict.into_any())
    }
}

struct Entry<V> {
    first: u64,
    last: u64,
    value: V,
    text: Option<Box<str>>,
    len: u8,
}

pub(crate) struct Table<V, const N: usize> {
    entries: Vec<Option<Entry<V>>>,
}

impl<V, const N: usize> Table<V, N> {
    const fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    fn slot(first: u64, last: u64, len: usize) -> usize {
        let mixed = (first ^ last.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ len as u64)
            .wrapping_mul(0xff51_afd7_ed55_8ccd);
        (mixed >> (u64::BITS - N.trailing_zeros())) as usize
    }

    pub(crate) fn get_or_insert_with<F>(&mut self, text: &str, make: F) -> &V
    where
        F: FnOnce() -> V,
    {
        let bytes = text.as_bytes();
        let (first, last) = words(bytes);
        let index = Self::slot(first, last, bytes.len());
        if self.entries.is_empty() {
            self.entries.resize_with(N, || None);
        }
        let holds = |entry: &Option<Entry<V>>| {
            entry.as_ref().is_some_and(|entry| {
                entry.first == first
                    && entry.last == last
                    && entry.len as usize == bytes.len()
                    && (bytes.len() <= MAX_WORD_LEN || entry.text.as_deref() == Some(text))
            })
        };
        // Each text has two slots, so that two frequent keys can't keep replacing each other.
        let other = index ^ 1;
        let found = if holds(&self.entries[index]) {
            index
        } else if holds(&self.entries[other]) {
            other
        } else {
            self.entries.swap(index, other);
            self.entries[index] = Some(Entry {
                first,
                last,
                len: bytes.len() as u8,
                value: make(),
                text: (bytes.len() > MAX_WORD_LEN).then(|| Box::<str>::from(text)),
            });
            index
        };
        &self.entries[found].as_ref().expect("entry exists").value
    }
}

#[cfg(test)]
mod tests {
    use super::{BuildError, Table, scan, words};

    #[test]
    fn scan_error_is_small() {
        assert!(std::mem::size_of::<Result<(), scan::ScanError<BuildError>>>() <= 2);
    }

    #[test]
    fn words_distinguish_single_byte_changes() {
        for len in 0..=16 {
            let base = vec![b'a'; len];
            let mut texts = vec![base.clone()];
            for at in 0..len {
                let mut changed = base.clone();
                changed[at] = b'b';
                texts.push(changed);
            }
            for (index, left) in texts.iter().enumerate() {
                for right in &texts[index + 1..] {
                    assert_ne!(
                        words(left),
                        words(right),
                        "length {len}: {left:?} {right:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn two_texts_with_the_same_slot_stay_cached() {
        let slot = |text: &str| {
            let (first, last) = words(text.as_bytes());
            Table::<usize, 1024>::slot(first, last, text.len())
        };
        let texts: Vec<String> = (0..4000).map(|id| format!("key {id}")).collect();
        let other = texts[1..]
            .iter()
            .find(|text| slot(text) == slot(&texts[0]))
            .expect("4,000 texts share 1,024 slots");
        let mut table = Table::<usize, 1024>::new();

        table.get_or_insert_with(&texts[0], || 1);
        table.get_or_insert_with(other, || 2);

        assert_eq!(*table.get_or_insert_with(&texts[0], || 3), 1);
        assert_eq!(*table.get_or_insert_with(other, || 4), 2);
    }

    #[test]
    fn long_text_comparison_handles_word_collisions() {
        let mut table = Table::<usize, 1024>::new();
        let left = "aaaaaaaaaaaaaaaaa";
        let right = "aaaaaaaabaaaaaaaa";
        assert_eq!(words(left.as_bytes()), words(right.as_bytes()));
        assert_eq!(*table.get_or_insert_with(left, || 1), 1);
        assert_eq!(*table.get_or_insert_with(right, || 2), 2);
    }
}
