//! Paths that stand for several nodes, such as `$.jobs[*].name` and `$..image`.

use memchr::memchr2;

use super::path::format_path_from_segments;
use crate::json_scanner::{ParsedPathQuery, Wildcard, next_wildcard, parse_path_pattern};

/// What a stretch of a path must be.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Stretch {
    /// These keys and indexes, as [`crate::jq_path`] writes them.
    Plain(String),
    /// Any one key or index.
    One,
    /// Any number of keys and indexes.
    Any,
}

/// A path pattern with wildcards, or with a value whose case doesn't matter.
#[derive(Debug, Clone)]
pub(crate) struct LoosePath {
    /// What follows the `$`.
    stretches: Vec<Stretch>,
    /// The text of the value a node must have, and whether to ignore its case.
    value: Option<(String, bool)>,
    /// Whether the path may start in a document of a stream, which has a path of its own.
    /// Patterns that start with an index name the document themselves.
    pub(super) starts_in_document: bool,
    pub(super) pattern_index: usize,
}

impl LoosePath {
    /// Compiles `text`, a path that starts with `$` and may end in `=value`.
    ///
    /// # Errors
    ///
    /// Returns what is wrong with the path.
    pub(crate) fn new(
        text: &str,
        pattern_index: usize,
        ignores_case: bool,
    ) -> Result<Self, String> {
        let mut stretches = Vec::new();
        let mut value = None;
        let mut rest = text
            .strip_prefix('$')
            .ok_or_else(|| format!("`{text}` is not a path, which starts with `$`"))?;
        // Adds the keys and indexes between wildcards, which are parsed as a path.
        let mut add_plain = |plain: &str, stretches: &mut Vec<Stretch>| {
            let ParsedPathQuery {
                segments,
                expected_value,
                ..
            } = parse_path_pattern(plain, pattern_index)?;
            if !segments.is_empty() {
                let path = format_path_from_segments(&segments);
                stretches.push(Stretch::Plain(path["$".len()..].to_owned()));
            }
            value = expected_value;
            Ok::<_, String>(())
        };
        while let Some((wildcard, before, after)) = next_wildcard(rest) {
            add_plain(before, &mut stretches)?;
            rest = after;
            if wildcard == Wildcard::Child {
                stretches.push(Stretch::One);
                continue;
            }
            stretches.push(Stretch::Any);
            // The key after `..` lacks the dot of its own that others start with.
            match after.as_bytes().first() {
                Some(b'[') => {}
                Some(b'*') => {
                    stretches.push(Stretch::One);
                    rest = &after[1..];
                }
                None | Some(b'.' | b'=') => {
                    return Err(format!("a key is missing after `..` in `{text}`"));
                }
                Some(_) => {
                    let len = after.find(['.', '[', '=']).unwrap_or(after.len());
                    add_plain(&format!(".{}", &after[..len]), &mut stretches)?;
                    rest = &after[len..];
                }
            }
        }
        add_plain(rest, &mut stretches)?;
        Ok(Self {
            stretches,
            value: value.map(|value| (value, ignores_case)),
            starts_in_document: !text.starts_with("$[")
                || text.starts_with("$[\"")
                || text.starts_with("$['"),
            pattern_index,
        })
    }

    /// Whether the pattern names values as well as paths.
    pub(crate) fn has_value(&self) -> bool {
        self.value.is_some()
    }

    pub(crate) fn stretches(&self) -> &[Stretch] {
        &self.stretches
    }

    pub(crate) fn pattern_index(&self) -> usize {
        self.pattern_index
    }

    /// Whether a node at `path` whose text is `value` matches.
    pub(crate) fn matches(&self, path: &[u8], value: Option<&str>) -> bool {
        let value_matches = match (&self.value, value) {
            (None, _) => true,
            (Some((expected, true)), Some(value)) => expected.eq_ignore_ascii_case(value),
            (Some((expected, false)), Some(value)) => expected == value,
            (Some(_), None) => false,
        };
        value_matches
            && path
                .strip_prefix(b"$")
                .is_some_and(|keys| self.matches_keys(keys))
    }

    /// Whether the keys and indexes of a path match.
    fn matches_keys(&self, mut keys: &[u8]) -> bool {
        // How most paths differ.
        if let Some(Stretch::Plain(last)) = self.stretches.last()
            && !keys.ends_with(last.as_bytes())
        {
            return false;
        }
        let mut stretches = self.stretches.as_slice();
        // Where to go on if the keys after the last `Any` turn out to be more of it.
        let mut retry = None;
        loop {
            let after = match stretches.first() {
                Some(Stretch::Any) => {
                    stretches = &stretches[1..];
                    retry = Some((stretches, keys));
                    continue;
                }
                Some(Stretch::Plain(plain)) => (keys.strip_prefix(plain.as_bytes()))
                    .filter(|after| matches!(after.first(), None | Some(b'.' | b'['))),
                Some(Stretch::One) => after_first_key(keys),
                None if keys.is_empty() => return true,
                None => None,
            };
            if let Some(after) = after {
                (stretches, keys) = (&stretches[1..], after);
                continue;
            }
            let Some((after_any, from)) = retry else {
                return false;
            };
            let Some(from) = after_first_key(from) else {
                return false;
            };
            (stretches, keys) = (after_any, from);
            retry = Some((after_any, from));
        }
    }

    /// Whether the node at `path` matches, also from the root of its document, whose index is
    /// the first `index_len` bytes after the `$`.
    #[cfg(feature = "cli")]
    pub(crate) fn names(&self, path: &str, index_len: usize) -> bool {
        let in_document = || format!("${}", &path["$".len() + index_len..]);
        self.matches(path.as_bytes(), None)
            || (index_len > 0
                && self.starts_in_document
                && self.matches(in_document().as_bytes(), None))
    }
}

/// What follows the first key or index of `keys`, or `None` if there is none.
fn after_first_key(keys: &[u8]) -> Option<&[u8]> {
    let len = match keys {
        [b'[', b'"', quoted @ ..] => {
            let mut at = 0;
            loop {
                at += memchr2(b'"', b'\\', &quoted[at..])?;
                if quoted[at] == b'"' {
                    break;
                }
                at += 2;
            }
            // The quotes and brackets around it.
            at + 4
        }
        [first, rest @ ..] => {
            let len = memchr2(b'.', b'[', rest).unwrap_or(rest.len());
            usize::from(matches!(first, b'.' | b'[')) + len
        }
        [] => return None,
    };
    keys.get(len..)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matches(pattern: &str, path: &str) -> bool {
        LoosePath::new(pattern, 0, false)
            .expect("the pattern parses")
            .matches(path.as_bytes(), Some("on"))
    }

    #[test]
    fn wildcards_stand_for_keys_and_indexes() {
        for (pattern, path) in [
            ("$.jobs[*].name", "$.jobs[12].name"),
            ("$.jobs[].name", r#"$.jobs["a].b"].name"#),
            ("$.*.name", r#"$["my-job"].name"#),
            ("$..name", "$.name"),
            ("$..name", "$.a[0].b.name"),
            ("$..[0].x", "$.a[0].x"),
            ("$..*", "$.a.b"),
            ("$.a..my-key[*]", r#"$.a.b["my-key"][3]"#),
            ("$..name=on", "$.a.name"),
            ("$..a.b..c", "$.a.a.b.a.b.x.c"),
            ("$..a.*.c", "$.a.a.b.c"),
            ("$..*..c", r#"$["\\\"].c"].c"#),
        ] {
            assert!(matches(pattern, path), "{pattern} {path}");
        }
        for (pattern, path) in [
            ("$.jobs[*].name", "$.jobs[12].x.name"),
            ("$.jobs[*]", "$.jobs"),
            ("$..name", "$.a.surname"),
            ("$..*", "$"),
            ("$..name", r#"$.a["x.name"]"#),
            ("$..name=off", "$.a.name"),
            ("$..a.*.c", "$.a.b.b.c"),
            ("$.*.name", r#"$["a.name"]"#),
            ("$.a.*", "$.ab.c"),
            ("$..*..c", "$.c"),
        ] {
            assert!(!matches(pattern, path), "{pattern} {path}");
        }
    }

    #[test]
    fn paths_that_end_early_are_errors() {
        for pattern in ["$..", "$.a...b", "$[*", "$.a[*]b", "$..=x", "$.a[*][1:2]"] {
            assert!(LoosePath::new(pattern, 0, false).is_err(), "{pattern}");
        }
    }
}
