//! Paths that stand for several nodes, such as `$.jobs[*].name` and `$..image`.

use regex_automata::meta::Regex;
use regex_syntax::escape_into;

use super::path::format_path_from_segments;
use crate::json_scanner::{ParsedPathQuery, Wildcard, next_wildcard, parse_path_pattern};

/// Matches one key or index of a path as [`crate::jq_path`] writes it.
const SEGMENT: &str = r#"(?:\.[A-Za-z_][A-Za-z0-9_]*|\["(?:[^"\\]|\\.)*"\]|\[[0-9]+\])"#;

/// A path pattern with wildcards, or with a value whose case doesn't matter.
#[derive(Debug)]
pub(crate) struct LoosePath {
    paths: Regex,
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
        let mut regex = String::from(r"^\$");
        let mut value = None;
        let mut rest = text
            .strip_prefix('$')
            .ok_or_else(|| format!("`{text}` is not a path, which starts with `$`"))?;
        // Adds the keys and indexes between wildcards, which are parsed as a path.
        let mut add_plain = |plain: &str, regex: &mut String| {
            let ParsedPathQuery {
                segments,
                expected_value,
                ..
            } = parse_path_pattern(plain, pattern_index)?;
            escape_into(&format_path_from_segments(&segments)[1..], regex);
            value = expected_value;
            Ok::<_, String>(())
        };
        while let Some((wildcard, before, after)) = next_wildcard(rest) {
            add_plain(before, &mut regex)?;
            regex.push_str(SEGMENT);
            rest = after;
            if wildcard == Wildcard::Child {
                continue;
            }
            regex.push('*');
            // The key after `..` lacks the dot of its own that others start with.
            match after.as_bytes().first() {
                Some(b'[') => {}
                Some(b'*') => {
                    regex.push_str(SEGMENT);
                    rest = &after[1..];
                }
                None | Some(b'.' | b'=') => {
                    return Err(format!("a key is missing after `..` in `{text}`"));
                }
                Some(_) => {
                    let len = after.find(['.', '[', '=']).unwrap_or(after.len());
                    add_plain(&format!(".{}", &after[..len]), &mut regex)?;
                    rest = &after[len..];
                }
            }
        }
        add_plain(rest, &mut regex)?;
        regex.push('$');
        Ok(Self {
            paths: Regex::new(&regex).map_err(|error| error.to_string())?,
            value: value.map(|value| (value, ignores_case)),
            starts_in_document: !text.starts_with("$[")
                || text.starts_with("$[\"")
                || text.starts_with("$['"),
            pattern_index,
        })
    }

    /// Whether the pattern names values as well as paths.
    pub(super) fn has_value(&self) -> bool {
        self.value.is_some()
    }

    /// Whether a node at `path` whose text is `value` matches.
    pub(crate) fn matches(&self, path: &[u8], value: Option<&str>) -> bool {
        let value_matches = match (&self.value, value) {
            (None, _) => true,
            (Some((expected, true)), Some(value)) => expected.eq_ignore_ascii_case(value),
            (Some((expected, false)), Some(value)) => expected == value,
            (Some(_), None) => false,
        };
        value_matches && self.paths.is_match(path)
    }

    /// Whether the node at `path` matches, also from the root of its document, whose index is
    /// the first `index_len` bytes after the `$`.
    pub(crate) fn names(&self, path: &str, index_len: usize) -> bool {
        let in_document = || format!("${}", &path["$".len() + index_len..]);
        self.matches(path.as_bytes(), None)
            || (index_len > 0
                && self.starts_in_document
                && self.matches(in_document().as_bytes(), None))
    }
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
