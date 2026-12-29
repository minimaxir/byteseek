use std::collections::BTreeMap;

use super::*;
use crate::structured::json_marks::number::number_len;

struct Count(usize);

impl<'input> Visitor<'input> for Count {
    type Error = ();

    fn string(&mut self, _: &'input str, _: bool) -> Result<(), ()> {
        self.0 += 1;
        Ok(())
    }

    fn escaped_string(&mut self, _: &str, _: bool) -> Result<(), ()> {
        self.0 += 1;
        Ok(())
    }

    fn number(&mut self, rest: &'input [u8]) -> Result<Option<usize>, ()> {
        let Some(length) = number_len(rest) else {
            return Ok(None);
        };
        self.0 += 1;
        Ok(Some(length))
    }

    fn boolean(&mut self, _: bool) -> Result<(), ()> {
        self.0 += 1;
        Ok(())
    }

    fn null(&mut self) -> Result<(), ()> {
        self.0 += 1;
        Ok(())
    }

    fn begin_list(&mut self) -> Result<(), ()> {
        Ok(())
    }

    fn end_list(&mut self, _: usize) -> Result<(), ()> {
        Ok(())
    }

    fn begin_object(&mut self) -> Result<(), ()> {
        Ok(())
    }

    fn end_object(&mut self, _: usize) -> Result<(), ()> {
        Ok(())
    }
}

#[test]
fn scans_values_and_rejects_trailing_commas() {
    let mut count = Count(0);
    scan(r#"{"a":[1,-0.0,"x\u0042",true,null]}"#, &mut count).expect("valid");
    assert_eq!(count.0, 6);
    assert!(scan("[1,]", &mut Count(0)).is_err());
    assert!(scan("{\"a\":1,}", &mut Count(0)).is_err());
}

#[test]
fn whitespace_is_exact() {
    for document in ["[ \t\r\n1 , 2 ]", "{\"a\"\t:\r\n1}"] {
        scan(document, &mut Count(0)).expect("valid whitespace");
    }
    for document in ["[1,\u{0}", "[1,\u{b}", "{\"a\":1,\u{c}"] {
        assert!(scan(document, &mut Count(0)).is_err(), "{document:?}");
    }
}

#[derive(Clone, Debug, PartialEq)]
enum TestValue {
    Null,
    Bool(bool),
    Int(i64),
    Unsigned(u64),
    Float(u64),
    String(String),
    List(Vec<TestValue>),
    Object(BTreeMap<String, TestValue>),
}

fn test_number(rest: &[u8]) -> Option<(TestValue, usize)> {
    let length = number_len(rest)?;
    let text = std::str::from_utf8(&rest[..length]).ok()?;
    if !text.contains(['.', 'e', 'E']) {
        if let Ok(value) = text.parse::<i64>() {
            return Some((TestValue::Int(value), length));
        }
        if let Ok(value) = text.parse::<u64>() {
            return Some((TestValue::Unsigned(value), length));
        }
    }
    let value = text.parse::<f64>().ok()?;
    value
        .is_finite()
        .then_some((TestValue::Float(value.to_bits()), length))
}

enum Frame {
    List(Vec<TestValue>),
    Object {
        values: BTreeMap<String, TestValue>,
        key: Option<String>,
        count: usize,
    },
}

#[derive(Default)]
struct TestVisitor {
    root: Option<TestValue>,
    frames: Vec<Frame>,
}

impl TestVisitor {
    fn push(&mut self, value: TestValue) -> Result<(), &'static str> {
        match self.frames.last_mut() {
            Some(Frame::List(values)) => values.push(value),
            Some(Frame::Object { values, key, count }) => {
                let key = key.take().ok_or("value without a key")?;
                values.insert(key, value);
                *count += 1;
            }
            None => {
                if self.root.is_some() {
                    return Err("multiple roots");
                }
                self.root = Some(value);
            }
        }
        Ok(())
    }

    fn key(&mut self, value: &str) -> Result<(), &'static str> {
        match self.frames.last_mut() {
            Some(Frame::Object { key, .. }) if key.is_none() => {
                *key = Some(value.to_owned());
                Ok(())
            }
            _ => Err("key outside an object"),
        }
    }

    fn finish(self) -> Result<TestValue, &'static str> {
        if !self.frames.is_empty() {
            return Err("unclosed container");
        }
        self.root.ok_or("missing root")
    }
}

impl<'input> Visitor<'input> for TestVisitor {
    type Error = &'static str;

    fn string(&mut self, value: &'input str, is_key: bool) -> Result<(), Self::Error> {
        if is_key {
            self.key(value)
        } else {
            self.push(TestValue::String(value.to_owned()))
        }
    }

    fn escaped_string(&mut self, value: &str, is_key: bool) -> Result<(), Self::Error> {
        if is_key {
            self.key(value)
        } else {
            self.push(TestValue::String(value.to_owned()))
        }
    }

    fn number(&mut self, rest: &'input [u8]) -> Result<Option<usize>, Self::Error> {
        let Some((value, length)) = test_number(rest) else {
            return Ok(None);
        };
        self.push(value)?;
        Ok(Some(length))
    }

    fn boolean(&mut self, value: bool) -> Result<(), Self::Error> {
        self.push(TestValue::Bool(value))
    }

    fn null(&mut self) -> Result<(), Self::Error> {
        self.push(TestValue::Null)
    }

    fn begin_list(&mut self) -> Result<(), Self::Error> {
        self.frames.push(Frame::List(Vec::new()));
        Ok(())
    }

    fn end_list(&mut self, count: usize) -> Result<(), Self::Error> {
        let Some(Frame::List(values)) = self.frames.pop() else {
            return Err("wrong container");
        };
        if values.len() != count {
            return Err("wrong list count");
        }
        self.push(TestValue::List(values))
    }

    fn begin_object(&mut self) -> Result<(), Self::Error> {
        self.frames.push(Frame::Object {
            values: BTreeMap::new(),
            key: None,
            count: 0,
        });
        Ok(())
    }

    fn end_object(&mut self, count: usize) -> Result<(), Self::Error> {
        let Some(Frame::Object {
            values,
            key,
            count: actual,
        }) = self.frames.pop()
        else {
            return Err("wrong container");
        };
        if key.is_some() || actual != count {
            return Err("wrong object count");
        }
        self.push(TestValue::Object(values))
    }
}

fn from_serde(value: serde_json::Value) -> TestValue {
    match value {
        serde_json::Value::Null => TestValue::Null,
        serde_json::Value::Bool(value) => TestValue::Bool(value),
        serde_json::Value::Number(value) => {
            if let Some(value) = value.as_i64() {
                TestValue::Int(value)
            } else if let Some(value) = value.as_u64() {
                TestValue::Unsigned(value)
            } else {
                TestValue::Float(value.as_f64().expect("JSON number").to_bits())
            }
        }
        serde_json::Value::String(value) => TestValue::String(value),
        serde_json::Value::Array(values) => {
            TestValue::List(values.into_iter().map(from_serde).collect())
        }
        serde_json::Value::Object(values) => TestValue::Object(
            values
                .into_iter()
                .map(|(key, value)| (key, from_serde(value)))
                .collect(),
        ),
    }
}

fn normalize_negative_zero(value: &mut TestValue) {
    match value {
        TestValue::Float(bits) if *bits == (-0.0_f64).to_bits() => *value = TestValue::Int(0),
        TestValue::List(values) => values.iter_mut().for_each(normalize_negative_zero),
        TestValue::Object(values) => values.values_mut().for_each(normalize_negative_zero),
        _ => {}
    }
}

fn has_lone_surrogate(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] != b'\\' {
            at += 1;
            continue;
        }
        if bytes.get(at + 1) == Some(&b'u') {
            let Some(code) = hex(text, at + 2) else {
                at += 2;
                continue;
            };
            if (0xd800..0xdc00).contains(&code) {
                if bytes.get(at + 6..at + 8) == Some(b"\\u")
                    && let Some(low) = hex(text, at + 8)
                    && (0xdc00..0xe000).contains(&low)
                {
                    at += 12;
                    continue;
                }
                return true;
            }
            if (0xdc00..0xe000).contains(&code) {
                return true;
            }
            at += 6;
        } else {
            at += 2;
        }
    }
    false
}

fn depth_over_limit(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut depth = 0_usize;
    let mut in_string = false;
    let mut at = 0;
    while at < bytes.len() {
        let byte = bytes[at];
        if in_string {
            if byte == b'\\' {
                at += 2;
                continue;
            }
            if byte == b'"' {
                in_string = false;
            }
        } else {
            match byte {
                b'"' => in_string = true,
                b'[' | b'{' => {
                    depth += 1;
                    if depth > MAX_DEPTH {
                        return true;
                    }
                }
                b']' | b'}' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
        at += 1;
    }
    false
}

fn nonfinite_number(bytes: &[u8]) -> bool {
    #[cfg(feature = "python")]
    {
        fast_float2::parse::<f64, _>(bytes).is_ok_and(|value| !value.is_finite())
    }
    #[cfg(not(feature = "python"))]
    {
        std::str::from_utf8(bytes)
            .ok()
            .and_then(|text| text.parse::<f64>().ok())
            .is_some_and(|value| !value.is_finite())
    }
}

fn has_out_of_range_number(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut in_string = false;
    let mut at = 0;
    while at < bytes.len() {
        if in_string {
            if bytes[at] == b'\\' {
                at += 2;
                continue;
            }
            if bytes[at] == b'"' {
                in_string = false;
            }
            at += 1;
            continue;
        }
        if bytes[at] == b'"' {
            in_string = true;
            at += 1;
            continue;
        }
        if !matches!(bytes[at], b'-' | b'0'..=b'9')
            || (at > 0
                && !matches!(
                    bytes[at - 1],
                    b'[' | b'{' | b',' | b':' | b' ' | b'\n' | b'\r' | b'\t'
                ))
        {
            at += 1;
            continue;
        }
        let rest = &bytes[at..];
        let end = rest
            .iter()
            .position(|byte| matches!(byte, b',' | b']' | b'}' | b' ' | b'\n' | b'\r' | b'\t'))
            .map_or(bytes.len(), |offset| at + offset);
        let Some(length) = number_len(rest) else {
            if nonfinite_number(&bytes[at..end]) {
                return true;
            }
            at += 1;
            continue;
        };
        let token = &rest[..length];
        if (token.contains(&b'.') || token.contains(&b'e') || token.contains(&b'E'))
            && nonfinite_number(token)
        {
            return true;
        }
        at += length;
    }
    false
}

fn known_difference(text: &str) -> bool {
    has_lone_surrogate(text) || depth_over_limit(text) || has_out_of_range_number(text)
}

fn check_against_serde(
    text: &str,
    excluded: &mut usize,
    negative_zero_differences: &mut Vec<String>,
    differences: &mut Vec<String>,
) {
    let expected = serde_json::from_str::<serde_json::Value>(text);
    let mut visitor = TestVisitor::default();
    let actual = scan(text, &mut visitor);
    match (expected, actual) {
        (Ok(expected), Ok(())) => {
            let actual = visitor.finish().expect("accepted scan must build a value");
            let expected = from_serde(expected);
            if actual != expected {
                if known_difference(text) {
                    *excluded += 1;
                } else {
                    let mut normalized_actual = actual.clone();
                    let mut normalized_expected = expected.clone();
                    normalize_negative_zero(&mut normalized_actual);
                    normalize_negative_zero(&mut normalized_expected);
                    if normalized_actual == normalized_expected {
                        negative_zero_differences.push(format!(
                            "negative-zero difference for {text:?}: {actual:?} != {expected:?}"
                        ));
                    } else {
                        differences.push(format!(
                            "value difference for {text:?}: {actual:?} != {expected:?}"
                        ));
                    }
                }
            }
        }
        (Err(_), Err(_)) => {}
        (expected, actual) => {
            if known_difference(text) {
                *excluded += 1;
            } else {
                differences.push(format!(
                    "acceptance difference for {text:?}: serde={}, scanner={}",
                    expected.is_ok(),
                    actual.is_ok()
                ));
            }
        }
    }
}

#[test]
fn random_texts_match_serde_json() {
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    let mut random = |n: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % n as u64) as usize
    };
    let parts = [
        "{",
        "}",
        "[",
        "]",
        ",",
        ":",
        "\"",
        "\"a\"",
        "\"a\":",
        "\"\\\\\"",
        "\"\\\"\"",
        "\"\\u00e9\\ud83d\\ude00\"",
        "\"\\ud800\"",
        "1",
        "-0",
        "1.5e3",
        "01",
        "true",
        "nul",
        "null",
        " ",
        "\n",
        "\t",
        "\r",
        "\u{1}",
        "\u{c}",
        "\\",
        "é",
        "[1,2]",
        "[1,-2.5,3 ,4, 5,1234567890123456789012345678901234567890123456789012345678901234567890,1,2,3]",
        "1,2,",
        "-",
        "{\"k\":[]}",
        "                              ",
        "\"long string of more than sixteen bytes, with é\"",
        "x",
        "\"\n\"",
        ",",
    ];
    let mut excluded = 0;
    let mut negative_zero_differences = Vec::new();
    let mut differences = Vec::new();
    for _ in 0..100_000 {
        let text: String = (0..1 + random(9))
            .map(|_| parts[random(parts.len())])
            .collect();
        check_against_serde(
            &text,
            &mut excluded,
            &mut negative_zero_differences,
            &mut differences,
        );
    }
    // serde_json represents integer -0 as float -0.0. Keep that difference visible
    // instead of adding it to the permitted exclusion list.
    assert!(!negative_zero_differences.is_empty());
    assert!(differences.is_empty(), "{differences:?}");
}

#[test]
fn a_value_ends_after_its_last_byte() {
    for text in [
        "[]",
        "{}",
        "[1, [2, 3 ] ]",
        r#"{"a": [1], "b": {"c": "]"} }"#,
        r#""text""#,
        "-1.5e3",
        "null",
    ] {
        let document = format!("{}[{text} , 0]", " ".repeat(61));
        let start = 62;
        let mut scanner = Scanner::new(&document);
        let mut visitor = TestVisitor::default();

        assert!(scanner.seek_value(start), "{text}");
        let end = scanner.value(&mut visitor, start, 0);

        assert_eq!(end.ok(), Some(start + text.len()), "{text}");
        assert!(visitor.finish().is_ok(), "{text}");
    }
}
