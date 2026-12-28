//! Values of structured documents on one line, with their nesting intact.

use std::borrow::Cow;
use std::fmt::Write;
use std::io::BufRead;

use libyaml_safer::{EventData as YamlEvent, Parser as YamlParser, ScalarStyle as YamlScalarStyle};
use serde_json::Value as JsonValue;
use toml_spanner::{Item as TomlItem, Value as TomlValue};

use super::predicate::parse_numeric_text;
use super::value::{PlainYamlScalarKind, classify_yaml_plain_scalar};
use super::with_stack_room;
use crate::StructuredMode;
use crate::json_scanner::{PathSegment, parse_path_pattern};
use crate::structured_predicate::Number;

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
    let compact = with_stack_room(|| match mode {
        StructuredMode::Json => Some(compact_json(text)),
        StructuredMode::Yaml => flow_yaml(text, column),
        StructuredMode::Toml => read_toml(text, path, |item, text| {
            let mut compact = String::with_capacity(text.len());
            write_toml(&mut compact, item, text);
            Some(compact)
        }),
    });
    Cow::Owned(compact.unwrap_or_else(|| {
        let lines: Vec<&str> = text.lines().map(str::trim).collect();
        lines.join("\\n")
    }))
}

/// The JSON or TOML value `text` as JSON on one line, so that equal values are the same text
/// however their documents write them. Objects have sorted keys.
///
/// # Returns
///
/// `None` if JSON has no such value or it can't be read apart from its document.
pub(super) fn comparable_json(mode: StructuredMode, text: &str, path: &str) -> Option<String> {
    let value = with_stack_room(|| match mode {
        StructuredMode::Yaml => None,
        StructuredMode::Json => serde_json::from_str(text).ok().and_then(json_value),
        StructuredMode::Toml => read_toml(text, path, |item, _| toml_value(item)),
    });
    value.map(|value| compact_json(&value.to_string()))
}

/// A number that is the same however it is written: whole ones have no fraction.
fn number_value(number: Number) -> Option<JsonValue> {
    /// The first whole number that floats skip.
    const EXACT: f64 = 9_007_199_254_740_992.0;
    match number {
        Number::Integer(integer) => Some(integer.into()),
        Number::Float(number) if number.fract() == 0.0 && number.abs() < EXACT => {
            Some((number as i64).into())
        }
        // Whole numbers past that would lose digits.
        Number::Float(number) if number.fract() == 0.0 => None,
        Number::Float(number) => serde_json::Number::from_f64(number).map(JsonValue::Number),
    }
}

/// `value` with its numbers as [`number_value`] has them.
fn json_value(value: JsonValue) -> Option<JsonValue> {
    Some(match value {
        JsonValue::Number(number) if number.is_f64() => {
            number_value(Number::Float(number.as_f64()?))?
        }
        JsonValue::Array(items) => {
            JsonValue::Array(items.into_iter().map(json_value).collect::<Option<_>>()?)
        }
        JsonValue::Object(entries) => {
            let entries = entries
                .into_iter()
                .map(|(key, value)| Some((key, json_value(value)?)));
            JsonValue::Object(entries.collect::<Option<_>>()?)
        }
        JsonValue::Null | JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::String(_) => value,
    })
}

/// Writes a YAML scalar as JSON, or as it is written if JSON has no such value.
pub(super) fn write_comparable_scalar(out: &mut String, value: &str, style: YamlScalarStyle) {
    let digits = value.trim_start_matches(['+', '-']).as_bytes();
    // YAML 1.1 reads these as octal and 1.2 doesn't.
    let is_octal = matches!(digits, [b'0', b'0'..=b'9', ..]);
    let json = match classify_yaml_plain_scalar(value, style) {
        PlainYamlScalarKind::Null => Some(JsonValue::Null),
        PlainYamlScalarKind::String if value.is_empty() && style == YamlScalarStyle::Plain => {
            Some(JsonValue::Null)
        }
        PlainYamlScalarKind::Bool(flag) => Some(flag.into()),
        PlainYamlScalarKind::Number if is_octal => None,
        PlainYamlScalarKind::Number => parse_numeric_text(value).ok().and_then(number_value),
        PlainYamlScalarKind::String => Some(value.into()),
    };
    match json {
        Some(json) => out.push_str(&json.to_string()),
        None => out.push_str(value),
    }
}

fn toml_value(item: &TomlItem<'_>) -> Option<JsonValue> {
    Some(match item.value() {
        TomlValue::String(value) => (&**value).into(),
        TomlValue::Integer(integer) => i64::try_from(integer.as_i128()).ok()?.into(),
        TomlValue::Float(number) => number_value(Number::Float(*number))?,
        TomlValue::Boolean(flag) => (*flag).into(),
        // Not equal to a string with the same text.
        TomlValue::DateTime(_) => return None,
        TomlValue::Array(items) => {
            let items = items.iter().map(|item| toml_value(item));
            JsonValue::Array(items.collect::<Option<_>>()?)
        }
        TomlValue::Table(table) => {
            let entries = table.entries().iter();
            let entries =
                entries.map(|(key, value)| Some((key.name.to_owned(), toml_value(value)?)));
            JsonValue::Object(entries.collect::<Option<_>>()?)
        }
    })
}

/// `text`, which parses as JSON, with only a space after each comma and colon.
fn compact_json(text: &str) -> String {
    let mut compact = String::with_capacity(text.len());
    let (mut quoted, mut escaped) = (false, false);
    for character in text.chars() {
        if quoted {
            compact.push(character);
            quoted = escaped || character != '"';
            escaped = !escaped && character == '\\';
            continue;
        }
        match character {
            ' ' | '\t' | '\r' | '\n' => {}
            ',' | ':' => compact.extend([character, ' ']),
            _ => {
                quoted = character == '"';
                compact.push(character);
            }
        }
    }
    compact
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
                write_yaml(&mut flow, &mut parser, event)?;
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
) -> Option<()> {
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
                        write_yaml(&mut item, parser, event)?;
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
                    YamlEvent::Scalar { value, .. } => write_plain(&mut entry, &value),
                    event => write_yaml(&mut entry, parser, event)?,
                }
                entry.push_str(": ");
                let value = parser.parse().ok()?.data;
                write_yaml(&mut entry, parser, value)?;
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

/// Gives `read` the value `text` at `path`, with the text of the document it makes.
fn read_toml<T>(
    text: &str,
    path: &str,
    read: impl FnOnce(&TomlItem<'_>, &str) -> Option<T>,
) -> Option<T> {
    let arena = toml_spanner::Arena::new();
    let assignment = format!("v = {text}");
    if let Ok(document) = toml_spanner::parse(&assignment, &arena)
        && let Some(item) = document.table().get("v")
    {
        return read(item, &assignment);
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
    read(item, text)
}

/// Writes `item` of the document `text`.
fn write_toml(out: &mut String, item: &TomlItem<'_>, text: &str) {
    match item.value() {
        TomlValue::String(value) => write_quoted(out, value),
        TomlValue::Integer(integer) => {
            let _ = write!(out, "{}", integer.as_i128());
        }
        TomlValue::Float(number) => {
            let _ = write!(out, "{number:?}");
        }
        TomlValue::Boolean(flag) => out.push_str(if *flag { "true" } else { "false" }),
        TomlValue::DateTime(_) => {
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
