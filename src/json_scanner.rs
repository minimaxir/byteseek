use std::borrow::Cow;

use bytes::{balanced_escapes, container_end_within, skip_string, skip_value, skip_ws};
use memchr::{memchr, memchr_iter, memrchr};

use crate::chunks::map_chunks;
use crate::jq_path::unquote;
use crate::profiles;

mod batch;
/// Shared JSON-compatible double-quoted string scanning.
pub(crate) mod bytes;
/// Shared hit collection policy for the line-oriented structured scanners.
pub(crate) mod collection;
mod parallel;
mod traversal;

pub(crate) use batch::JsonPathBatch;
pub(crate) use parallel::{PARALLEL_SCAN_LEN as JSON_PARALLEL_SCAN_LEN, SplitScan, split_array};
#[cfg(feature = "python")]
pub(crate) use traversal::json_fold_objects_with_paths;
pub(crate) use traversal::{
    json_fold_small_document, json_fold_values_with_paths, json_scan_values,
    json_scan_values_prefiltered, json_scan_values_with_paths,
};

#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) use tests::json_value_stream;

/// How far from each end of a document the JSON Lines probes look for a line break, which
/// bounds their cost however large the document is. A document on one line takes far longer to
/// parse than to look through for a line break.
pub(crate) const STREAM_PROBE_LEN: usize = 4 * 1024 * 1024;

/// [`STREAM_PROBE_LEN`] for a document whose brackets are read next, which tells a stream from
/// one document too, and in less time than one thread takes to look through long lines.
pub(crate) const SHORT_STREAM_PROBE_LEN: usize = 4 * 1024;

/// Where the values of a stream of JSON values, such as JSON Lines, lie.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct JsonStream {
    /// The span of the first value.
    pub(crate) first: (usize, usize),
    /// Where the last value ends.
    pub(crate) end: usize,
}

/// Returns the extent of a stream of JSON values, such as JSON Lines, or `None` for a single
/// document. A stream is recognized when its first or last line, found within `probe_len` bytes
/// of its end of the document, holds a whole value with more beside it, which no single
/// document does. Others, such as the indented values that `jq` writes, turn out to be one when
/// they are searched as a document: see [`json_stream_of`].
pub(crate) fn json_stream_extent(bytes: &[u8], probe_len: usize) -> Option<JsonStream> {
    let end = content_end(bytes)?;
    let content = &bytes[..end];
    if !first_line_holds_value(content, probe_len) && !last_line_holds_value(content, probe_len) {
        return None;
    }
    json_stream_of(content)
}

/// Returns the extent of the JSON values in `bytes`, or `None` if nothing follows the first.
pub(crate) fn json_stream_of(bytes: &[u8]) -> Option<JsonStream> {
    let end = content_end(bytes)?;
    let start = skip_ws(bytes, 0);
    let (first, second) = json_stream_value(bytes, start, end)?;
    (second < end).then_some(JsonStream { first, end })
}

/// Where the content of `bytes` ends, without the whitespace after it.
fn content_end(bytes: &[u8]) -> Option<usize> {
    Some((bytes.iter()).rposition(|byte| !byte.is_ascii_whitespace())? + 1)
}

/// Whether the first line of a document that starts with `head` holds a whole value and ends
/// within `probe_len` bytes.
pub(crate) fn first_line_holds_value(head: &[u8], probe_len: usize) -> bool {
    let start = skip_ws(head, 0);
    let probe = &head[start..head.len().min(start + probe_len)];
    memchr(b'\n', probe)
        .is_some_and(|line_len| value_end_within(head, start, start + line_len).is_some())
}

/// Whether the last line of a document that ends with `tail` holds a whole value and starts
/// within `probe_len` bytes of its end.
pub(crate) fn last_line_holds_value(tail: &[u8], probe_len: usize) -> bool {
    let Some(end) = content_end(tail) else {
        return false;
    };
    let probe_start = end.saturating_sub(probe_len);
    memrchr(b'\n', &tail[probe_start..end]).is_some_and(|line_feed| {
        let line_start = skip_ws(tail, probe_start + line_feed + 1);
        value_end_within(tail, line_start, end).is_some()
    })
}

/// Returns the span of the value at `start` in a stream of JSON values whose last one ends at
/// `content_end`, and where the value after it starts, which is `content_end` after the last;
/// `None` for an unparseable value, which the stream ends with.
pub(crate) fn json_stream_value(
    bytes: &[u8],
    start: usize,
    content_end: usize,
) -> Option<((usize, usize), usize)> {
    let end = skip_value(bytes, start);
    (end > start && is_apart(bytes, start, end)).then(|| {
        (
            (start, end.min(content_end)),
            skip_ws(bytes, end).min(content_end),
        )
    })
}

/// Returns [`json_stream_value`]'s span and next value for a value shorter than `max_len`
/// bytes, reading no more than that of a longer array or object; `None` for a longer value
/// or an unparseable one.
pub(crate) fn json_short_stream_value(
    bytes: &[u8],
    start: usize,
    content_end: usize,
    max_len: usize,
) -> Option<((usize, usize), usize)> {
    let limit = start.saturating_add(max_len.saturating_sub(1));
    let end = value_end_within(bytes, start, limit.min(content_end))?;
    Some(((start, end), skip_ws(bytes, end).min(content_end)))
}

/// Returns where the first line after `target` holds its first byte that is not whitespace,
/// which is where a value of JSON Lines starts; `None` if no line after it holds one.
pub(crate) fn json_line_value_start(bytes: &[u8], target: usize) -> Option<usize> {
    let line = target + memchr(b'\n', &bytes[target..])? + 1;
    Some(skip_ws(bytes, line)).filter(|&start| start < bytes.len())
}

/// Whether the value at `start..end` is told apart from what follows it: `null` and `1` aren't
/// in `null1`.
fn is_apart(bytes: &[u8], start: usize, end: usize) -> bool {
    matches!(bytes[start], b'{' | b'[' | b'"')
        || bytes
            .get(end)
            .is_none_or(|next| matches!(next, b' ' | b'\t' | b'\n' | b'\r' | b'{' | b'[' | b'"'))
}

/// Returns where the JSON value at `start` ends if it ends by `limit`.
fn value_end_within(bytes: &[u8], start: usize, limit: usize) -> Option<usize> {
    match *bytes.get(start)? {
        b'{' => container_end_within(bytes, start, (b'{', b'}'), limit),
        b'[' => container_end_within(bytes, start, (b'[', b']'), limit),
        _ => Some(skip_value(bytes, start))
            .filter(|&end| start < end && end <= limit && is_apart(bytes, start, end)),
    }
}

/// Whether `bytes` starts and ends like a JSON object or array, with only whitespace around it
/// and every bracket and string in it closed and in place, so that it holds one value.
pub(crate) fn is_whole_json(bytes: &[u8]) -> bool {
    whole_json_escapes(bytes).is_some()
}

/// Whether text in the JSON that [`is_whole_json`] may have escapes that JSON doesn't need,
/// such as `\u00e9` or `\/`, or `None` if it is not whole.
pub(crate) fn whole_json_escapes(bytes: &[u8]) -> Option<bool> {
    let bytes = bytes.trim_ascii();
    let has_ends = matches!(
        (bytes.first(), bytes.last()),
        (Some(b'{'), Some(b'}')) | (Some(b'['), Some(b']'))
    );
    has_ends.then(|| balanced_escapes(bytes)).flatten()
}

/// Whether an escape in `bytes` may stand for a character that `is_sought`.
pub(crate) fn has_escaped(bytes: &[u8], is_sought: impl Fn(char) -> bool + Sync) -> bool {
    let has_escaped = |chunk: usize| {
        let start = chunk * profiles::PARALLEL_PASS_CHUNK;
        let searched = &bytes[start..];
        let len = searched.len().min(profiles::PARALLEL_PASS_CHUNK);
        memchr_iter(b'\\', &searched[..len]).any(|at| match searched.get(at + 1) {
            Some(b'/') => is_sought('/'),
            Some(b'u') => {
                let digits = searched.get(at + 2..at + 6);
                let digits = digits.and_then(|digits| std::str::from_utf8(digits).ok());
                let unit = digits.and_then(|digits| u32::from_str_radix(digits, 16).ok());
                // Half of a pair stands for any character that takes two.
                unit.is_some_and(|unit| is_sought(char::from_u32(unit).unwrap_or(char::MAX)))
            }
            _ => false,
        })
    };
    let chunks = bytes.len().div_ceil(profiles::PARALLEL_PASS_CHUNK);
    if chunks < 2 || !profiles::has_parallel_workers() {
        return (0..chunks).any(has_escaped);
    }
    map_chunks(chunks, has_escaped).contains(&true)
}

/// Returns `(key_start, key_end, value_start)` for the object member at `position`.
#[inline(always)]
fn object_member(bytes: &[u8], position: usize) -> Option<(usize, usize, usize)> {
    let (string_end, colon) = member_header(bytes, position)?;
    Some((position + 1, string_end - 1, skip_ws(bytes, colon + 1)))
}

/// Locates the key string's end and colon without scanning its value.
#[inline(always)]
fn member_header(bytes: &[u8], position: usize) -> Option<(usize, usize)> {
    if bytes.get(position) != Some(&b'"') {
        return None;
    }
    let string_end = skip_string(bytes, position);
    let colon = skip_ws(bytes, string_end);
    (bytes.get(colon) == Some(&b':')).then_some((string_end, colon))
}

/// Finds the next member or element after a value, stopping at any other separator.
#[inline(always)]
fn next_item(bytes: &[u8], end: usize) -> Option<usize> {
    let separator = skip_ws(bytes, end);
    (bytes.get(separator) == Some(&b',')).then(|| skip_ws(bytes, separator + 1))
}

/// A path segment for navigating structured documents.
#[derive(Debug, Clone)]
pub(crate) enum PathSegment {
    Key(String),
    Index(usize),
}

/// A parsed structured path query with optional value constraint.
#[derive(Debug)]
pub(crate) struct ParsedPathQuery {
    pub(crate) segments: Vec<PathSegment>,
    pub(crate) expected_value: Option<String>,
    pub(crate) pattern_index: usize,
}

/// Parse a structured pattern like `$.events[777].payload.user.name` or
/// `$.events[38].payload.status=failed` into path segments.
///
/// # Errors
///
/// Returns what is wrong with the path.
pub(crate) fn parse_path_pattern(
    text: &str,
    pattern_index: usize,
) -> Result<ParsedPathQuery, String> {
    let bytes = text.as_bytes();
    let mut segments = Vec::new();
    let mut pos = usize::from(text.starts_with('$'));
    // The path ends at an `=` outside brackets, which starts the expected value.
    while pos < bytes.len() && bytes[pos] != b'=' {
        let segment_start = pos;
        pos += 1;
        match (bytes[segment_start], bytes.get(pos)) {
            (b'.', _) => {
                let len = (bytes[pos..].iter())
                    .position(|byte| matches!(byte, b'.' | b'[' | b'='))
                    .unwrap_or(bytes.len() - pos);
                if len == 0 {
                    return Err(format!("a key is missing after `{}`", &text[..pos]));
                }
                segments.push(PathSegment::Key(text[pos..pos + len].to_owned()));
                pos += len;
            }
            (b'[', Some(b'"' | b'\'')) => {
                let (key, rest) = unquote(&text[pos..])
                    .ok_or_else(|| format!("the quote in `{text}` is never closed"))?;
                let quoted = &text[pos..text.len() - rest.len()];
                // Paths print keys as JSON strings, which have more escapes.
                let key = serde_json::from_str(quoted).unwrap_or(key);
                if !rest.starts_with(']') {
                    return Err(format!(
                        "`]` is missing after `{}`",
                        &text[..text.len() - rest.len()]
                    ));
                }
                segments.push(PathSegment::Key(key));
                pos = text.len() - rest.len() + 1;
            }
            (b'[', _) => {
                let len = memchr(b']', &bytes[pos..])
                    .ok_or_else(|| format!("`]` is missing in `{text}`"))?;
                let index = &text[pos..pos + len];
                segments.push(PathSegment::Index(index.parse().map_err(|_| {
                    format!(
                        "`[{index}]` is not an index; expected a number from 0, `[*]`, or a \
                         quoted key"
                    )
                })?));
                pos += len + 1;
            }
            _ => {
                return Err(format!(
                    "`{text}` is not a path; keys follow a `.`, as in `$.key`"
                ));
            }
        }
    }
    Ok(ParsedPathQuery {
        segments,
        expected_value: text.get(pos + 1..).map(str::to_owned),
        pattern_index,
    })
}

/// Whether the path that `text` starts with has a wildcard.
pub(crate) fn has_wildcard(text: &str) -> bool {
    next_wildcard(text).is_some()
}

/// A part of a path that stands for several.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wildcard {
    /// `[*]`, `[]`, or `.*`: any one key or index.
    Child,
    /// `..`: any number of keys and indexes, before the key or index that follows.
    Descendants,
}

/// Finds the first wildcard in the path that `text` starts with, outside quoted keys.
///
/// # Returns
///
/// The wildcard, the text before it, and the text after it.
pub(crate) fn next_wildcard(text: &str) -> Option<(Wildcard, &str, &str)> {
    let mut rest = text;
    while let Some(at) = rest.find(['.', '[', '=']) {
        let before = &text[..text.len() - rest.len() + at];
        rest = &rest[at..];
        let found = [
            ("[*]", Wildcard::Child),
            ("[]", Wildcard::Child),
            (".*", Wildcard::Child),
            ("..", Wildcard::Descendants),
        ]
        .into_iter()
        .find_map(|(token, wildcard)| {
            let after = rest.strip_prefix(token)?;
            // `.*` is a wildcard alone, not the start of a key.
            let ends = token != ".*" || after.is_empty() || after.starts_with(['.', '[', '=']);
            ends.then_some((wildcard, before, after))
        });
        if found.is_some() || rest.starts_with('=') {
            return found;
        }
        rest = &rest[1..];
        if rest.starts_with(['"', '\'']) && text[..text.len() - rest.len()].ends_with('[') {
            rest = unquote(rest)?.1;
        }
    }
    None
}

/// Find a key in a JSON object. `pos` points to `{`.
/// Returns the position of the value after the colon.
#[inline]
fn find_key_in_object(bytes: &[u8], pos: usize, target_key: &[u8]) -> Option<usize> {
    debug_assert!(bytes[pos] == b'{');
    let mut position = skip_ws(bytes, pos + 1);
    loop {
        let (start, end, value) = object_member(bytes, position)?;
        if json_key_matches(&bytes[start..end], target_key) {
            return Some(value);
        }
        position = next_item(bytes, skip_value(bytes, value))?;
    }
}

/// Returns whether the raw body of a JSON key string spells `key` once decoded. Escapes only
/// shorten a key, so a raw key as long as `key` must match it verbatim and without escapes.
#[inline(always)]
fn json_key_matches(raw: &[u8], key: &[u8]) -> bool {
    if raw.len() == key.len() {
        return raw == key && !raw.contains(&b'\\');
    }
    raw.len() > key.len() && raw.contains(&b'\\') && unescape_json_string(raw).as_bytes() == key
}

/// Returns the decoded text of a raw JSON key when it has escapes, or `None` when it reads as
/// written.
#[inline]
pub(crate) fn decoded_json_key(raw: &[u8]) -> Option<String> {
    raw.contains(&b'\\').then(|| unescape_json_string(raw))
}

/// Find an element by index in a JSON array. `pos` points to `[`.
/// Returns the position of the element value.
#[inline]
fn find_index_in_array(bytes: &[u8], pos: usize, target_index: usize) -> Option<usize> {
    debug_assert!(bytes[pos] == b'[');
    let mut position = skip_ws(bytes, pos + 1);
    if bytes.get(position) == Some(&b']') {
        return None;
    }
    for _ in 0..target_index {
        if position >= bytes.len() {
            return None;
        }
        position = next_item(bytes, skip_value(bytes, position))?;
    }
    (position < bytes.len()).then_some(position)
}

/// Navigate a JSON document along path segments.
///
/// # Returns
///
/// `(start, end)` byte offsets of the target value, or `None` if not found.
#[inline]
pub(crate) fn json_navigate_path(bytes: &[u8], segments: &[PathSegment]) -> Option<(usize, usize)> {
    let mut pos = skip_ws(bytes, 0);

    for segment in segments {
        pos = match (bytes.get(pos), segment) {
            (Some(b'{'), PathSegment::Key(key)) => find_key_in_object(bytes, pos, key.as_bytes())?,
            (Some(b'['), PathSegment::Index(index)) => find_index_in_array(bytes, pos, *index)?,
            _ => return None,
        };
    }

    let start = pos;
    let end = skip_value(bytes, pos);
    Some((start, end))
}

/// Extract the scalar text from a JSON value at `[start, end)`.
/// For strings, returns the unquoted content. For numbers/bools/null,
/// returns the raw text. For containers, returns `None`.
#[inline]
pub(crate) fn json_scalar_text_at<'a>(
    bytes: &'a [u8],
    start: usize,
    end: usize,
) -> Option<Cow<'a, str>> {
    if start >= bytes.len() {
        return None;
    }
    match bytes[start] {
        b'"' => {
            let inner = &bytes[start + 1..end - 1];
            if !inner.contains(&b'\\') {
                std::str::from_utf8(inner).ok().map(Cow::Borrowed)
            } else {
                Some(Cow::Owned(unescape_json_string(inner)))
            }
        }
        b'{' | b'[' => None,
        _ => std::str::from_utf8(&bytes[start..end])
            .ok()
            .map(Cow::Borrowed),
    }
}

/// Decodes the escapes of a JSON string body. Unknown escapes are kept verbatim and a `\u`
/// escape that is not a valid character is dropped.
fn unescape_json_string(inner: &[u8]) -> String {
    fn code_unit(inner: &[u8], at: usize) -> Option<u32> {
        let digits = std::str::from_utf8(inner.get(at..at + 4)?).ok()?;
        u32::from_str_radix(digits, 16).ok()
    }

    // Built as bytes so the text between escapes is copied without decoding.
    let mut result = Vec::with_capacity(inner.len());
    let mut i = 0;
    while let Some(run) = memchr(b'\\', &inner[i..]) {
        result.extend_from_slice(&inner[i..i + run]);
        i += run;
        let Some(&escape) = inner.get(i + 1) else {
            break;
        };
        match escape {
            escaped @ (b'"' | b'\\' | b'/') => result.push(escaped),
            b'n' => result.push(b'\n'),
            b'r' => result.push(b'\r'),
            b't' => result.push(b'\t'),
            b'b' => result.push(0x08),
            b'f' => result.push(0x0C),
            b'u' if i + 5 < inner.len() => {
                let mut escape_len = 6;
                let mut code_point = code_unit(inner, i + 2);
                // Characters above U+FFFF are written as a surrogate pair.
                if let Some(high @ 0xD800..=0xDBFF) = code_point
                    && inner.get(i + 6..i + 8) == Some(b"\\u")
                    && let Some(low @ 0xDC00..=0xDFFF) = code_unit(inner, i + 8)
                {
                    code_point = Some(0x1_0000 + ((high - 0xD800) << 10) + (low - 0xDC00));
                    escape_len = 12;
                }
                if let Some(character) = code_point.and_then(char::from_u32) {
                    result.extend_from_slice(character.encode_utf8(&mut [0; 4]).as_bytes());
                }
                i += escape_len;
                continue;
            }
            other => result.extend_from_slice(&[b'\\', other]),
        }
        i += 2;
    }
    result.extend_from_slice(&inner[i..]);
    // Valid UTF-8 input stays valid; anything else is replaced lossily.
    String::from_utf8(result)
        .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned())
}

/// Result from scanning all values in a JSON document.
pub(crate) use collection::{Checked, HitPath, ScalarHit as JsonScalarHit};
