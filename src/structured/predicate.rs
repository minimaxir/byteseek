use std::borrow::Cow;

use libyaml_safer::ScalarStyle as YamlScalarStyle;
use memchr::memchr;
use toml_spanner::{Item as TomlItem, Value as TomlValue};

use super::tree::{NodeData, NodeRef};
use super::value::is_yaml_decimal;
use super::value::{
    PlainYamlScalarKind, classify_yaml_plain_scalar, is_yaml_merge_key, key_text, mapping_entries,
    yaml_base_60, yaml_special_float,
};
use super::yaml_stream::read_yaml;
use super::{CompiledPredicatePattern, PathSegment};
use crate::json_scanner::json_scalar_text_at;
use crate::structured_predicate::{Number, PredicateTypeError, PredicateValue, evaluate_clause};

pub(super) struct ResolvedPredicateScalar<'value> {
    pub(super) start: usize,
    pub(super) end: usize,
    pub(super) node_id: Option<u32>,
    pub(super) value: PredicateValue<'value>,
}

type PredicateEvaluationError<'a> = (&'a [PathSegment], PredicateTypeError);

/// Finds the value that `predicate` compares first in the object `node`, if it matches.
pub(super) fn evaluate_compiled_predicate<'pattern, 'value>(
    node: impl PredicateNode<'value>,
    haystack: &'value str,
    predicate: &'pattern CompiledPredicatePattern,
) -> Result<Option<(usize, usize, Option<u32>)>, PredicateEvaluationError<'pattern>> {
    let mut anchor = None;
    for clause in &predicate.clauses {
        let resolved = resolve(node, haystack, &clause.segments)
            .map_err(|error| (clause.segments.as_slice(), error))?;
        let Some(resolved) = resolved else {
            return Ok(None);
        };
        if !evaluate_clause(&resolved.value, &clause.operator)
            .map_err(|error| (clause.segments.as_slice(), error))?
        {
            return Ok(None);
        }
        anchor.get_or_insert((resolved.start, resolved.end, resolved.node_id));
    }
    Ok(anchor)
}

/// A node of a parsed document whose values predicates compare.
pub(super) trait PredicateNode<'value>: Copy {
    /// The value at `segment`, or an error if the node has no such children.
    fn child(
        self,
        segment: &PathSegment,
        haystack: &'value str,
    ) -> Result<Option<Self>, PredicateTypeError>;

    fn scalar(
        self,
        haystack: &'value str,
    ) -> Result<ResolvedPredicateScalar<'value>, PredicateTypeError>;
}

fn resolve<'value>(
    node: impl PredicateNode<'value>,
    haystack: &'value str,
    segments: &[PathSegment],
) -> Result<Option<ResolvedPredicateScalar<'value>>, PredicateTypeError> {
    let mut node = node;
    for segment in segments {
        let Some(child) = node.child(segment, haystack)? else {
            return Ok(None);
        };
        node = child;
    }
    node.scalar(haystack).map(Some)
}

impl<'value> PredicateNode<'value> for NodeRef<'value, '_> {
    fn child(
        self,
        segment: &PathSegment,
        haystack: &'value str,
    ) -> Result<Option<Self>, PredicateTypeError> {
        match (segment, self.data()) {
            (PathSegment::Key(expected), NodeData::Mapping) => {
                let mut merges = false;
                for (key, child) in self.pairs() {
                    if is_yaml_merge_key(key) {
                        merges = true;
                    } else if key_text(key, haystack) == expected {
                        return Ok(Some(child));
                    }
                }
                // Merged keys never replace the mapping's own, so they're only looked up after.
                Ok(merges
                    .then(|| {
                        mapping_entries(self, haystack, false).find(|&(key, _)| key == expected)
                    })
                    .flatten()
                    .map(|(_, child)| child))
            }
            (PathSegment::Index(index), NodeData::Sequence) => Ok(self.items().nth(*index)),
            (PathSegment::Key(_) | PathSegment::Index(_), _) => {
                Err(PredicateTypeError::InvalidContainer)
            }
        }
    }

    fn scalar(
        self,
        _haystack: &'value str,
    ) -> Result<ResolvedPredicateScalar<'value>, PredicateTypeError> {
        let Some((text, style)) = NodeRef::scalar(self) else {
            return Err(PredicateTypeError::MissingScalar);
        };
        let (start, end) = self.span();
        let value = match classify_yaml_plain_scalar(text, style) {
            PlainYamlScalarKind::Null => PredicateValue::Null,
            // A key without a value has null.
            PlainYamlScalarKind::String if style == YamlScalarStyle::Plain && text.is_empty() => {
                PredicateValue::Null
            }
            PlainYamlScalarKind::Bool(value) => PredicateValue::Bool(value),
            PlainYamlScalarKind::Number => PredicateValue::Number(parse_numeric_text(text)?),
            PlainYamlScalarKind::String => PredicateValue::String(Cow::Borrowed(text)),
        };
        Ok(ResolvedPredicateScalar {
            start,
            end,
            node_id: Some(self.index()),
            value,
        })
    }
}

impl<'value> PredicateNode<'value> for &'value TomlItem<'_> {
    fn child(
        self,
        segment: &PathSegment,
        _haystack: &'value str,
    ) -> Result<Option<Self>, PredicateTypeError> {
        match (segment, self.value()) {
            (PathSegment::Key(key), TomlValue::Table(entries)) => Ok(entries.get(key)),
            (PathSegment::Index(index), TomlValue::Array(values)) => Ok(values.get(*index)),
            (PathSegment::Key(_) | PathSegment::Index(_), _) => {
                Err(PredicateTypeError::InvalidContainer)
            }
        }
    }

    // TOML datetimes compare as written, like RFC 3339 timestamps in JSON and YAML strings.
    // Only scalars are compared, so a table's span, which takes a walk over it, isn't needed.
    fn scalar(
        self,
        haystack: &'value str,
    ) -> Result<ResolvedPredicateScalar<'value>, PredicateTypeError> {
        let (start, end) = (self.span().start as usize, self.span().end as usize);
        let raw_text = &haystack[start..end];
        let value = match self.value() {
            TomlValue::Boolean(value) => PredicateValue::Bool(*value),
            TomlValue::Integer(_) | TomlValue::Float(_) => {
                PredicateValue::Number(parse_numeric_text(raw_text)?)
            }
            TomlValue::String(value) => PredicateValue::String(Cow::Borrowed(*value)),
            TomlValue::DateTime(_) => PredicateValue::String(Cow::Borrowed(raw_text)),
            TomlValue::Array(_) | TomlValue::Table(_) => {
                return Err(PredicateTypeError::MissingScalar);
            }
        };
        Ok(ResolvedPredicateScalar {
            start,
            end,
            node_id: None,
            value,
        })
    }
}

pub(super) fn parse_numeric_text(raw_text: &str) -> Result<Number, PredicateTypeError> {
    if let Some(value) = parse_small_integer(raw_text.as_bytes()) {
        return Ok(Number::Integer(value));
    }
    let normalized = if raw_text.contains('_') {
        Cow::Owned(raw_text.replace('_', ""))
    } else {
        Cow::Borrowed(raw_text)
    };
    parse_radix_integer(&normalized)
        .or_else(|| Number::parse(&normalized))
        .or_else(|| yaml_special_float(&normalized).map(Number::Float))
        .or_else(|| yaml_base_60(&normalized))
        .ok_or(PredicateTypeError::InvalidNumber)
}

/// The normalized text and radix of a YAML integer, including integers too large for `Number`.
pub(super) fn yaml_integer_text(raw_text: &str) -> Option<(Cow<'_, str>, u32)> {
    let normalized = if raw_text.contains('_') {
        Cow::Owned(raw_text.replace('_', ""))
    } else {
        Cow::Borrowed(raw_text)
    };
    let unsigned = normalized
        .strip_prefix(['+', '-'])
        .unwrap_or(normalized.as_ref());
    let valid_digits = |digits: &[u8], radix: u32| {
        !digits.is_empty()
            && digits.iter().all(|byte| match radix {
                16 => byte.is_ascii_hexdigit(),
                8 => matches!(byte, b'0'..=b'7'),
                2 => matches!(byte, b'0' | b'1'),
                _ => false,
            })
    };
    let radix = match unsigned.as_bytes() {
        [b'0', b'x' | b'X', digits @ ..] if valid_digits(digits, 16) => 16,
        [b'0', b'o' | b'O', digits @ ..] if valid_digits(digits, 8) => 8,
        [b'0', b'b' | b'B', digits @ ..] if valid_digits(digits, 2) => 2,
        bytes
            if is_yaml_decimal(bytes)
                && !bytes.contains(&b'.')
                && !bytes.contains(&b'e')
                && !bytes.contains(&b'E') =>
        {
            10
        }
        _ => return None,
    };
    Some((normalized, radix))
}

/// Parses YAML and TOML integers written with a `0x`, `0o`, or `0b` prefix.
fn parse_radix_integer(text: &str) -> Option<Number> {
    let (negative, unsigned) = match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    let radix = match unsigned.get(..2)? {
        "0x" | "0X" => 16,
        "0o" | "0O" => 8,
        "0b" | "0B" => 2,
        _ => return None,
    };
    let digits = &unsigned[2..];
    if digits.starts_with(['+', '-']) {
        return None;
    }
    let magnitude = i128::from(u64::from_str_radix(digits, radix).ok()?);
    let value = if negative { -magnitude } else { magnitude };
    Some(i64::try_from(value).map_or(Number::Float(value as f64), Number::Integer))
}

/// Fast path for decimal integers of at most 18 digits, which always fit an `i64`.
fn parse_small_integer(text: &[u8]) -> Option<i64> {
    let (negative, digits) = match text.split_first() {
        Some((b'-', digits)) => (true, digits),
        _ => (false, text),
    };
    if digits.is_empty() || digits.len() > 18 {
        return None;
    }
    let magnitude = digits.iter().try_fold(0_i64, |value, &byte| {
        byte.is_ascii_digit()
            .then(|| value * 10 + i64::from(byte - b'0'))
    })?;
    Some(if negative { -magnitude } else { magnitude })
}

/// Parses the JSON scalar at `text[start..end]`, whose bounds sit on ASCII delimiters.
pub(super) fn parse_json_predicate_value(
    text: &str,
    start: usize,
    end: usize,
) -> Option<PredicateValue<'_>> {
    if start >= end || start >= text.len() {
        return None;
    }
    match text.as_bytes()[start] {
        b'"' => {
            let inner = text.get(start + 1..end.saturating_sub(1))?;
            let value = json_scalar_text_at(text.as_bytes(), start, end)
                .filter(|_| memchr(b'\\', inner.as_bytes()).is_some())
                .unwrap_or(Cow::Borrowed(inner));
            Some(PredicateValue::String(value))
        }
        b'n' => Some(PredicateValue::Null),
        b't' => Some(PredicateValue::Bool(true)),
        b'f' => Some(PredicateValue::Bool(false)),
        _ => parse_numeric_text(text.get(start..end)?)
            .ok()
            .map(PredicateValue::Number),
    }
}

pub(super) fn parse_yaml_predicate_value(raw_text: &str) -> Option<PredicateValue<'_>> {
    let trimmed = raw_text.trim();
    if is_wrapped_quote(trimmed) {
        let inner = &trimmed[1..trimmed.len() - 1];
        return Some(PredicateValue::String(
            if inner.contains(['\\', '\'', '\n']) {
                Cow::Owned(yaml_quoted_text(trimmed)?)
            } else {
                Cow::Borrowed(inner)
            },
        ));
    }
    match classify_yaml_plain_scalar(trimmed, YamlScalarStyle::Plain) {
        PlainYamlScalarKind::Null => Some(PredicateValue::Null),
        PlainYamlScalarKind::String if trimmed.is_empty() => Some(PredicateValue::Null),
        PlainYamlScalarKind::Bool(value) => Some(PredicateValue::Bool(value)),
        PlainYamlScalarKind::Number => parse_numeric_text(trimmed).ok().map(PredicateValue::Number),
        PlainYamlScalarKind::String => Some(PredicateValue::String(Cow::Borrowed(trimmed))),
    }
}

/// Reads a quoted YAML scalar with escapes or line breaks in it.
#[cold]
fn yaml_quoted_text(quoted: &str) -> Option<String> {
    let (documents, _) = read_yaml(quoted);
    let (text, _) = documents.first()?.root()?.scalar()?;
    Some(text.to_owned())
}

pub(super) fn parse_toml_predicate_value(raw_text: &str) -> Option<PredicateValue<'_>> {
    let trimmed = raw_text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if is_wrapped_quote(trimmed) {
        let inner = &trimmed[1..trimmed.len() - 1];
        let as_written =
            !inner.starts_with(['"', '\'']) && (trimmed.starts_with('\'') || !inner.contains('\\'));
        return Some(PredicateValue::String(if as_written {
            Cow::Borrowed(inner)
        } else {
            Cow::Owned(toml_quoted_text(trimmed)?)
        }));
    }
    if trimmed.eq_ignore_ascii_case("true") {
        return Some(PredicateValue::Bool(true));
    }
    if trimmed.eq_ignore_ascii_case("false") {
        return Some(PredicateValue::Bool(false));
    }
    Some(parse_numeric_text(trimmed).ok().map_or(
        PredicateValue::String(Cow::Borrowed(trimmed)),
        PredicateValue::Number,
    ))
}

/// Reads a TOML string with escapes or three quotes around it.
#[cold]
fn toml_quoted_text(quoted: &str) -> Option<String> {
    let arena = toml_spanner::Arena::new();
    let assignment = format!("v = {quoted}");
    let document = toml_spanner::parse(&assignment, &arena).ok()?;
    match document.table().get("v")?.value() {
        TomlValue::String(value) => Some((*value).to_owned()),
        TomlValue::Integer(_)
        | TomlValue::Float(_)
        | TomlValue::Boolean(_)
        | TomlValue::DateTime(_)
        | TomlValue::Array(_)
        | TomlValue::Table(_) => None,
    }
}

fn is_wrapped_quote(text: &str) -> bool {
    text.len() >= 2
        && matches!(text.as_bytes()[0], b'"' | b'\'')
        && text.as_bytes()[0] == *text.as_bytes().last().unwrap_or(&0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integers_parse_exactly_and_other_numbers_as_floats() {
        for (text, expected) in [
            ("0", 0),
            ("-0", 0),
            ("007", 7),
            ("-42", -42),
            ("+12", 12),
            ("1_000", 1000),
            ("999999999999999999", 999_999_999_999_999_999),
            ("9007199254740993", 9_007_199_254_740_993),
            ("-9223372036854775808", i64::MIN),
        ] {
            assert!(
                matches!(parse_numeric_text(text), Ok(Number::Integer(value)) if value == expected),
                "{text}"
            );
        }
        for (text, expected) in [
            ("1.5", 1.5),
            ("1e3", 1e3),
            ("18446744073709551616", 18_446_744_073_709_551_616.0),
        ] {
            assert!(
                matches!(parse_numeric_text(text), Ok(Number::Float(value)) if value == expected),
                "{text}"
            );
        }
        for text in ["", "-", "+1", "1.5", "1_000", "0x1F", "1234567890123456789"] {
            assert_eq!(parse_small_integer(text.as_bytes()), None, "{text}");
        }
    }

    #[cfg(feature = "python")]
    #[test]
    fn yaml_integer_text_recognizes_arbitrary_size_integers() {
        for (raw, expected, radix) in [
            ("9223372036854775808", "9223372036854775808", 10),
            (
                "+1_000_000_000_000_000_000_000",
                "+1000000000000000000000",
                10,
            ),
            ("-0xFFFF_FFFF", "-0xFFFFFFFF", 16),
            ("0o777_777", "0o777777", 8),
            ("0b1010_1010", "0b10101010", 2),
        ] {
            let (text, found_radix) = yaml_integer_text(raw).expect("an integer");
            assert_eq!(text, expected, "{raw}");
            assert_eq!(found_radix, radix, "{raw}");
        }
        for raw in [
            "1.0",
            "1e3",
            "0x",
            "1:30",
            "1000000000000000000000:20:30",
            "1:60",
            ".inf",
            "1:30.5",
        ] {
            assert!(yaml_integer_text(raw).is_none(), "{raw}");
        }
    }

    #[test]
    fn radix_and_base_60_integers_parse_with_signs_and_separators() {
        for (text, expected) in [
            ("0x1F", 31),
            ("0XdEaD_bEeF", 3_735_928_559),
            ("-0o17", -15),
            ("+0b1010", 10),
            ("-0x8000000000000000", i64::MIN),
        ] {
            assert!(
                matches!(parse_numeric_text(text), Ok(Number::Integer(value)) if value == expected),
                "{text}"
            );
        }
        for (text, expected) in [("1:30", 90), ("-1:30", -90), ("190:20:30", 685_230)] {
            assert!(
                matches!(parse_numeric_text(text), Ok(Number::Integer(value)) if value == expected),
                "{text}"
            );
        }
        assert_eq!(parse_numeric_text("1:30.5"), Ok(Number::Float(90.5)));
        assert_eq!(parse_numeric_text("1:30."), Ok(Number::Float(90.0)));
        assert_eq!(
            parse_numeric_text("0xFFFFFFFFFFFFFFFF"),
            Ok(Number::Float(u64::MAX as f64))
        );
        for text in ["0x", "0x+5", "0o8", "0b2", "0xg"] {
            assert_eq!(
                parse_numeric_text(text),
                Err(PredicateTypeError::InvalidNumber),
                "{text}"
            );
        }
    }
}
