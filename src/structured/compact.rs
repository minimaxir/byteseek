//! Values of structured documents on one line, with their nesting intact.

use std::borrow::Cow;
use std::io::BufRead;

use libyaml_safer::{EventData as YamlEvent, Parser as YamlParser, ScalarStyle as YamlScalarStyle};
use toml_spanner::{Item as TomlItem, Value as TomlValue};

use super::value::{MAX_NESTING, PlainYamlScalarKind, classify_yaml_plain_scalar};
use super::with_stack_room;
use crate::StructuredMode;
use crate::json_scanner::{PathSegment, parse_path_pattern};

/// Writes the value `text` on one line: containers as `{key: value}` and `[item]` however the
/// document lays them out, and strings that span lines with `\n` where they break.
///
/// # Arguments
///
/// * `mode` - The format of the document
/// * `text` - The value as the document has it
/// * `path` - The value's path, which a TOML table's own header repeats
/// * `column` - How many characters come before the value on its first line, which YAML's
///   later lines are indented against
///
/// # Returns
///
/// The value, or its lines joined by `\n` if it can't be read apart from its document.
pub(crate) fn one_line_value<'t>(
    mode: StructuredMode,
    text: &'t str,
    path: &str,
    column: usize,
) -> Cow<'t, str> {
    if text.is_empty() {
        // A key without a value has null.
        return Cow::Borrowed("null");
    }
    let is_container = text.starts_with(['{', '[']);
    if !is_container && !text.contains('\n') {
        return Cow::Borrowed(text);
    }
    Cow::Owned(compact(mode, text, path, column).unwrap_or_else(|| {
        let lines: Vec<&str> = text.lines().map(str::trim).collect();
        lines.join("\\n")
    }))
}

/// As [`one_line_value`], but `None` if the value can't be read apart from its document, and
/// with TOML strings in double quotes.
pub(super) fn compact(
    mode: StructuredMode,
    text: &str,
    path: &str,
    column: usize,
) -> Option<String> {
    with_stack_room(|| match mode {
        StructuredMode::Json => Some(compact_json(text, String::push_str)),
        StructuredMode::Yaml => flow_yaml(text, column),
        StructuredMode::Toml => compact_toml(text, path),
    })
}

/// Writes a YAML scalar so that equal ones are the same text: strings in double quotes,
/// whether or not the document has them, and one word for null and for each boolean.
pub(super) fn write_comparable_scalar(out: &mut String, value: &str, style: YamlScalarStyle) {
    match classify_yaml_plain_scalar(value, style) {
        PlainYamlScalarKind::Null => out.push_str("null"),
        PlainYamlScalarKind::String if value.is_empty() && style == YamlScalarStyle::Plain => {
            out.push_str("null");
        }
        PlainYamlScalarKind::Bool(flag) => out.push_str(if flag { "true" } else { "false" }),
        PlainYamlScalarKind::Number => out.push_str(value),
        PlainYamlScalarKind::String => write_quoted(out, value),
    }
}

/// `text`, which parses as JSON, with only a space after each comma and colon, and with its
/// strings as `write_string` writes them.
fn compact_json(text: &str, write_string: impl Fn(&mut String, &str)) -> String {
    let mut compact = String::with_capacity(text.len());
    let mut string = None;
    let mut escaped = false;
    for (at, character) in text.char_indices() {
        match (string, character) {
            (Some(start), '"') if !escaped => {
                write_string(&mut compact, &text[start..=at]);
                string = None;
            }
            (Some(_), _) => escaped = !escaped && character == '\\',
            (None, '"') => string = Some(at),
            (None, ' ' | '\t' | '\r' | '\n') => {}
            (None, ',' | ':') => compact.extend([character, ' ']),
            (None, _) => compact.push(character),
        }
    }
    compact
}

/// The JSON value `text` on one line, so that equal strings are the same text however they
/// are escaped.
pub(super) fn comparable_json(text: &str) -> String {
    compact_json(text, |out, string| {
        match serde_json::from_str::<String>(string) {
            Ok(value) => write_quoted(out, &value),
            // Half of a surrogate pair is valid JSON, but not a string in Rust.
            Err(_) => out.push_str(string),
        }
    })
}

/// The YAML value `text`, whose first line starts after `column` characters, in flow style with
/// its tags, aliases, and merge keys.
fn flow_yaml(text: &str, column: usize) -> Option<String> {
    // The first line gets back the indentation that the ones after it kept.
    let padded = format!("{}{text}", " ".repeat(column));
    let mut bytes = padded.as_bytes();
    let mut parser = YamlParser::new();
    parser.set_input_string(&mut bytes);
    loop {
        match parser.parse().ok()?.data {
            YamlEvent::StreamStart { .. } | YamlEvent::DocumentStart { .. } => {}
            event => {
                let mut flow = String::with_capacity(text.len());
                write_yaml(&mut flow, &mut parser, event, 0)?;
                return Some(flow);
            }
        }
    }
}

/// Writes the value that starts with `event`, reading the rest of it from `parser`.
fn write_yaml<R: BufRead>(
    out: &mut String,
    parser: &mut YamlParser<R>,
    event: YamlEvent,
    depth: usize,
) -> Option<()> {
    if depth >= MAX_NESTING
        && matches!(
            &event,
            YamlEvent::SequenceStart { .. }
                | YamlEvent::MappingStart { .. }
                | YamlEvent::Scalar { .. }
                | YamlEvent::Alias { .. }
        )
    {
        return None;
    }
    match event {
        YamlEvent::Alias { anchor } => {
            out.push('*');
            out.push_str(&anchor);
        }
        YamlEvent::Scalar {
            tag, value, style, ..
        } => {
            write_tag(out, tag.as_deref());
            if style != YamlScalarStyle::Plain {
                write_quoted(out, &value);
            } else if value.is_empty() {
                out.push_str("null");
            } else {
                write_plain(out, &value);
            }
        }
        YamlEvent::SequenceStart { tag, .. } => {
            write_tag(out, tag.as_deref());
            let mut items = Vec::new();
            loop {
                match parser.parse().ok()?.data {
                    YamlEvent::SequenceEnd => break,
                    event => {
                        let mut item = String::new();
                        write_yaml(&mut item, parser, event, depth + 1)?;
                        items.push(item);
                    }
                }
            }
            write_list(out, ('[', ']'), items.iter(), |out, item| {
                out.push_str(item)
            });
        }
        YamlEvent::MappingStart { tag, .. } => {
            write_tag(out, tag.as_deref());
            let mut entries = Vec::new();
            loop {
                let mut entry = String::new();
                match parser.parse().ok()?.data {
                    YamlEvent::MappingEnd => break,
                    YamlEvent::Scalar { value, .. } => {
                        if depth + 1 >= MAX_NESTING {
                            return None;
                        }
                        write_plain(&mut entry, &value);
                    }
                    event => write_yaml(&mut entry, parser, event, depth + 1)?,
                }
                entry.push_str(": ");
                let value = parser.parse().ok()?.data;
                write_yaml(&mut entry, parser, value, depth + 1)?;
                entries.push(entry);
            }
            write_list(out, ('{', '}'), entries.iter(), |out, entry| {
                out.push_str(entry)
            });
        }
        YamlEvent::StreamStart { .. }
        | YamlEvent::StreamEnd
        | YamlEvent::DocumentStart { .. }
        | YamlEvent::DocumentEnd { .. }
        | YamlEvent::SequenceEnd
        | YamlEvent::MappingEnd => return None,
    }
    Some(())
}

/// Writes the tag of a value, which is part of what it means.
pub(super) fn write_tag(out: &mut String, tag: Option<&str>) {
    let Some(tag) = tag else {
        return;
    };
    match tag.strip_prefix("tag:yaml.org,2002:") {
        Some(standard) => {
            out.push_str("!!");
            out.push_str(standard);
        }
        None => out.push_str(tag),
    }
    out.push(' ');
}

/// The TOML value `text` at `path` on one line.
fn compact_toml(text: &str, path: &str) -> Option<String> {
    let mut compact = String::with_capacity(text.len());
    let arena = toml_spanner::Arena::new();
    let assignment = format!("v = {text}");
    if let Ok(document) = toml_spanner::parse(&assignment, &arena)
        && let Some(item) = document.table().get("v")
    {
        write_toml(&mut compact, item, &assignment);
        return Some(compact);
    }
    // A table written with a header names itself from the root.
    let document = toml_spanner::parse(text, &arena).ok()?;
    let segments = parse_path_pattern(path, 0).ok()?.segments;
    let mut item = document.table().as_item();
    for segment in &segments {
        item = match segment {
            PathSegment::Key(key) => item.as_table()?.get(key)?,
            PathSegment::Index(_) => item.as_array()?.get(0)?,
        };
    }
    write_toml(&mut compact, item, text);
    Some(compact)
}

/// Writes `item` of the document `text`.
fn write_toml(out: &mut String, item: &TomlItem<'_>, text: &str) {
    match item.value() {
        TomlValue::String(value) => write_quoted(out, value),
        TomlValue::Integer(_)
        | TomlValue::Float(_)
        | TomlValue::Boolean(_)
        | TomlValue::DateTime(_) => {
            let span = item.span();
            out.push_str(&text[span.start as usize..span.end as usize]);
        }
        TomlValue::Array(items) => write_list(out, ('[', ']'), items.iter(), |out, item| {
            write_toml(out, item, text);
        }),
        TomlValue::Table(table) => {
            let entries = table.entries().iter();
            write_list(out, ('{', '}'), entries, |out, (key, value)| {
                write_plain(out, key.name);
                out.push_str(" = ");
                write_toml(out, value, text);
            });
        }
    }
}

pub(super) fn write_list<T>(
    out: &mut String,
    (open, close): (char, char),
    items: impl Iterator<Item = T>,
    mut write: impl FnMut(&mut String, T),
) {
    out.push(open);
    for (index, item) in items.enumerate() {
        if index > 0 {
            out.push_str(", ");
        }
        write(out, item);
    }
    out.push(close);
}

/// Writes `text` as it is, unless it would read as something else between other values.
fn write_plain(out: &mut String, text: &str) {
    let is_plain = !text.is_empty()
        && !text.contains([',', '{', '}', '[', ']', '"', '#', '\n'])
        && !text.contains(": ");
    if is_plain {
        out.push_str(text);
    } else {
        write_quoted(out, text);
    }
}

pub(super) fn write_quoted(out: &mut String, text: &str) {
    out.push_str(&serde_json::Value::from(text).to_string());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_keeps_text_in_strings() {
        let value = one_line_value(
            StructuredMode::Json,
            "{\n  \"a\" : [1,2],\n  \"b, \\\" c\":\"x  y\"\n}",
            "$",
            0,
        );

        assert_eq!(value, r#"{"a": [1, 2], "b, \" c": "x  y"}"#);
    }

    #[test]
    fn yaml_blocks_become_flow_values() {
        let yaml = |text, column| one_line_value(StructuredMode::Yaml, text, "$.a", column);

        assert_eq!(
            yaml("replicas: 1\n  spec:\n    - name: x\n    - b, c\n  end:", 2),
            r#"{replicas: 1, spec: [{name: x}, "b, c"], end: null}"#
        );
        assert_eq!(yaml("|\n  set -e\n  exec x\n", 0), r#""set -e\nexec x\n""#);
        assert_eq!(yaml("*outside", 0), "*outside");
        assert_eq!(
            yaml("a: *outside\nb: !Ref c", 0),
            "{a: *outside, b: !Ref c}"
        );
        assert_eq!(yaml("l:\n  <<: *d\nc: 2", 0), "{l: {<<: *d}, c: 2}");
        assert_eq!(yaml("l:\n  <<: *d\n  c: 2", 0), "{l: {<<: *d, c: 2}}");
        assert_eq!(yaml("", 0), "null");
    }

    #[test]
    fn toml_tables_drop_their_headers() {
        let toml = |text, path| one_line_value(StructuredMode::Toml, text, path, 0);

        assert_eq!(
            toml(
                "[a.server]\nport = 8000\nhosts = [\n  \"x\",\n]\n",
                "$.a.server"
            ),
            r#"{port = 8000, hosts = ["x"]}"#
        );
        assert_eq!(toml("[\n 1,\n 2,\n]", "$.b"), "[1, 2]");
        assert_eq!(
            toml("[[jobs]]\nname = \"x\"\n", "$.jobs[3]"),
            r#"{name = "x"}"#
        );
    }
}
