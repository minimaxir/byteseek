use std::array;

use memchr::{memchr, memchr_iter};
use wide::u8x16;

use super::STREAM_PROBE_LEN;
use crate::chunks::map_chunks;
use crate::profiles;

/// Skip whitespace bytes.
#[inline(always)]
pub(crate) fn skip_ws(bytes: &[u8], mut pos: usize) -> usize {
    while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t' | b'\n' | b'\r') {
        pos += 1;
    }
    pos
}

/// Sets the high bit of each byte of `word` equal to `byte`. Only the lowest flag is exact,
/// since borrows can flag bytes above a match.
#[inline(always)]
fn swar_byte_matches(word: u64, byte: u8) -> u64 {
    const LOW_BITS: u64 = 0x0101_0101_0101_0101;
    let diff = word ^ (LOW_BITS * u64::from(byte));
    diff.wrapping_sub(LOW_BITS) & !diff & (LOW_BITS << 7)
}

/// Skip a JSON string starting at the opening `"`. Returns position after closing `"`.
#[inline]
pub(crate) fn skip_string(bytes: &[u8], pos: usize) -> usize {
    debug_assert!(pos < bytes.len() && bytes[pos] == b'"');
    // Fast path for short unescaped strings: SWAR-scan for the quote until a backslash shows up.
    const SWAR_WORDS: usize = 4;
    let mut word_start = pos + 1;
    for _ in 0..SWAR_WORDS {
        let Some(chunk) = bytes.get(word_start..).and_then(<[u8]>::first_chunk::<8>) else {
            break;
        };
        let word = u64::from_le_bytes(*chunk);
        let quotes = swar_byte_matches(word, b'"');
        let backslashes = swar_byte_matches(word, b'\\');
        if quotes != 0
            && (backslashes == 0 || quotes.trailing_zeros() < backslashes.trailing_zeros())
        {
            return word_start + quotes.trailing_zeros() as usize / 8 + 1;
        }
        if backslashes != 0 {
            break;
        }
        word_start += 8;
    }
    skip_escaped_string(bytes, pos)
}

/// Escape-aware string skipping: a quote preceded by an odd backslash run does not close it.
#[inline]
pub(super) fn skip_escaped_string(bytes: &[u8], pos: usize) -> usize {
    skip_string_rest(bytes, pos + 1)
}

/// Returns the position after the closing quote of the string containing `from`.
fn skip_string_rest(bytes: &[u8], from: usize) -> usize {
    let mut i = from;
    while let Some(offset) = memchr(b'"', &bytes[i..]) {
        let quote_pos = i + offset;
        let backslashes = bytes[..quote_pos]
            .iter()
            .rev()
            .take_while(|&&byte| byte == b'\\')
            .count();
        if backslashes % 2 == 0 {
            return quote_pos + 1;
        }
        i = quote_pos + 1;
    }
    bytes.len()
}

/// Skip a JSON value. `pos` points to the first byte of the value.
#[inline]
pub(crate) fn skip_value(bytes: &[u8], pos: usize) -> usize {
    if pos >= bytes.len() {
        return pos;
    }
    match bytes[pos] {
        b'"' => skip_string(bytes, pos),
        b'{' => skip_container(bytes, pos, b'{', b'}'),
        b'[' => skip_container(bytes, pos, b'[', b']'),
        b't' | b'n' => literal_end(bytes, pos + 4),
        b'f' => literal_end(bytes, pos + 5),
        _ => {
            let mut i = pos;
            while i < bytes.len()
                && matches!(bytes[i], b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E')
            {
                i += 1;
            }
            i
        }
    }
}

/// Returns the end of a `true`, `false` or `null` literal expected to end at `end`, clamped to
/// the input and moved to a char boundary so malformed input still yields a valid `str` span.
#[inline]
fn literal_end(bytes: &[u8], end: usize) -> usize {
    let mut end = end.min(bytes.len());
    // Skip UTF-8 continuation bytes (`10xxxxxx`).
    while bytes.get(end).is_some_and(|byte| byte & 0xC0 == 0x80) {
        end += 1;
    }
    end
}

/// Skips a JSON object or array, returning the position after the matching close, or
/// `bytes.len()` when it is unterminated. Only brackets of the container's own kind are counted.
pub(super) fn skip_container(bytes: &[u8], pos: usize, open: u8, close: u8) -> usize {
    container_end_within(bytes, pos, (open, close), bytes.len()).unwrap_or(bytes.len())
}

/// Like [`skip_container`], but returns `None` unless the container ends at or before `limit`.
///
/// Scans 64-byte blocks with bitmasks and falls back to a byte-wise scan for the tail and for
/// blocks with backslashes outside strings.
pub(super) fn container_end_within(
    bytes: &[u8],
    pos: usize,
    (open, close): (u8, u8),
    limit: usize,
) -> Option<usize> {
    debug_assert!(pos < bytes.len() && bytes[pos] == open);
    let mut scan = ContainerScan {
        open,
        close,
        depth: 1,
        in_string: false,
        escaped: false,
    };
    let mut block_start = pos + 1;

    while block_start < limit
        && let Some(block) = bytes
            .get(block_start..)
            .and_then(<[u8]>::first_chunk::<BLOCK_LEN>)
    {
        let closed_at = match scan.bitwise_block(block) {
            BlockOutcome::Closed(offset) => Some(offset),
            BlockOutcome::Open => None,
            // A string spanning a whole block is likely long: memchr to its end instead.
            BlockOutcome::InsideString => {
                block_start = skip_string_rest(bytes, block_start + BLOCK_LEN);
                scan.in_string = false;
                scan.escaped = false;
                continue;
            }
            BlockOutcome::NeedsScalar => scan.scalar(block),
        };
        if let Some(offset) = closed_at {
            return Some(block_start + offset + 1).filter(|&end| end <= limit);
        }
        block_start += BLOCK_LEN;
    }
    if block_start >= limit {
        return None;
    }
    scan.scalar(&bytes[block_start..])
        .map(|offset| block_start + offset + 1)
        .filter(|&end| end <= limit)
}

pub(crate) const BLOCK_LEN: usize = 64;

/// Bracket-matching state carried across blocks.
struct ContainerScan {
    open: u8,
    close: u8,
    depth: u32,
    in_string: bool,
    escaped: bool,
}

enum BlockOutcome {
    /// The container closes at this block offset.
    Closed(usize),
    /// The container is still open after the block.
    Open,
    /// The whole block lies inside one string that is still open after it.
    InsideString,
    /// A backslash outside a string makes escapes ambiguous; the state is untouched and the
    /// scalar scan must run.
    NeedsScalar,
}

/// Loads a block for [`block_mask`].
#[inline(always)]
pub(crate) fn load_block(block: &[u8; BLOCK_LEN]) -> [u8x16; 4] {
    let quarters = block.as_chunks::<16>().0;
    array::from_fn(|quarter| u8x16::from(quarters[quarter]))
}

/// Which bytes of `block` satisfy `matches`, which sets all bits of those that do.
#[inline(always)]
pub(crate) fn block_mask(block: &[u8x16; 4], matches: impl Fn(u8x16) -> u8x16) -> u64 {
    (0..4).fold(0, |mask, quarter| {
        mask | u64::from(matches(block[quarter]).to_bitmask() as u16) << (16 * quarter)
    })
}

/// Whether any byte of `block` satisfies `matches`, which is cheaper to tell than which do.
#[inline(always)]
pub(crate) fn block_has(block: &[u8x16; 4], matches: impl Fn(u8x16) -> u8x16) -> bool {
    let [a, b, c, d] = block.map(matches);
    (a | b | c | d).any()
}

/// Tells which bytes equal `byte`.
#[inline(always)]
pub(crate) fn is_byte(byte: u8) -> impl Fn(u8x16) -> u8x16 {
    move |bytes| bytes.simd_eq(u8x16::splat(byte))
}

/// Returns the bytes that follow an odd backslash run, carrying `escaped` across blocks.
///
/// This is simdjson's trick: adding the odd-position run starts to the backslash mask carries
/// through each run, flipping the parity of the byte after it.
#[inline(always)]
pub(crate) fn escaped_bytes(backslashes: u64, escaped: &mut bool) -> u64 {
    const EVEN_BITS: u64 = 0x5555_5555_5555_5555;
    let carried = u64::from(*escaped);
    // An escaped first byte is never itself an escape.
    let backslashes = backslashes & !carried;
    let follows_escape = (backslashes << 1) | carried;
    let odd_starts = backslashes & !EVEN_BITS & !follows_escape;
    let (even_start_runs, overflowed) = odd_starts.overflowing_add(backslashes);
    *escaped = overflowed;
    (EVEN_BITS ^ (even_start_runs << 1)) & follows_escape
}

/// Prefix XOR of `bits`, turning quote positions into an in-string mask.
#[inline(always)]
fn prefix_xor(mut bits: u64) -> u64 {
    bits ^= bits << 1;
    bits ^= bits << 2;
    bits ^= bits << 4;
    bits ^= bits << 8;
    bits ^= bits << 16;
    bits ^= bits << 32;
    bits
}

/// The first line feeds of `value`, which tell whether it is a line of JSON Lines torn in two by
/// lines that another process wrote in between: those follow its first line.
fn probed_line_feeds(value: &[u8]) -> impl Iterator<Item = usize> {
    /// More lines than there are likely to be parts of other torn ones before a whole one.
    const PROBED_LINES: usize = 64;

    memchr_iter(b'\n', &value[..value.len().min(STREAM_PROBE_LEN)]).take(PROBED_LINES)
}

/// Whether `value`, whose brackets pair up, is a torn line around others, unless it is torn in a
/// string where a line break looks like one between values.
fn is_torn(value: &[u8]) -> bool {
    probed_line_feeds(value).any(|line_feed| splits_values(value, line_feed))
}

/// Whether `value`, whose brackets pair up, may be a torn line around others, as a line in it
/// starts with a bracket. Only parsing it tells.
pub(crate) fn may_hold_lines(value: &[u8]) -> bool {
    probed_line_feeds(value).any(|line_feed| {
        let line = value[line_feed..].trim_ascii_start();
        matches!(line.first(), Some(b'{' | b'['))
    })
}

/// Whether the bytes around `line_feed` can't be parts of one JSON value: a bracket that opens
/// after anything but a separator or another one, or something else after one that closes.
fn splits_values(bytes: &[u8], line_feed: usize) -> bool {
    let before = bytes[..line_feed].trim_ascii_end().last();
    let after = bytes[line_feed..].trim_ascii_start().first();
    let (Some(before), Some(after)) = (before, after) else {
        return false;
    };
    (matches!(after, b'{' | b'[') && !matches!(before, b',' | b':' | b'['))
        || (matches!(before, b'}' | b']') && !matches!(after, b',' | b'}' | b']'))
}

/// The lowest depth right after a bracket in `closes`, from `depth` before their block on.
#[inline(always)]
fn lowest_depth(depth: i64, opens: u64, mut closes: u64) -> i64 {
    let (mut lowest, mut closed) = (i64::MAX, 0);
    while closes != 0 {
        let opened = (opens & (closes ^ (closes - 1))).count_ones();
        closes &= closes - 1;
        closed += 1;
        lowest = lowest.min(depth + i64::from(opened) - closed);
    }
    lowest
}

/// How a run of bytes changes the nesting depth outside strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Nesting {
    /// The change if the run starts outside a string, and if it starts inside one.
    changes: [i64; 2],
    /// The lowest change after a closing bracket in either case.
    lowest: [i64; 2],
    /// Whether the run holds an odd number of quotes, and so ends in the other state.
    flips: bool,
    /// Whether a `u` or a `/` follows a backslash.
    escapes_text: bool,
    /// Whether the run holds a line feed.
    breaks_line: bool,
}

impl Nesting {
    /// The start of a run after bytes that aren't known.
    const UNKNOWN: Self = Self {
        changes: [0; 2],
        lowest: [i64::MAX; 2],
        flips: false,
        escapes_text: false,
        breaks_line: false,
    };
    /// The start of the first run, outside strings. Depths are only looked at below 1, which is
    /// where the first value ends.
    const FIRST: Self = Self {
        lowest: [1; 2],
        ..Self::UNKNOWN
    };

    /// Goes on with the brackets of `bytes`, whose first byte is `escaped` by one before them.
    /// Only the first of `STATES` is counted for: a second is that `self` ended in a string.
    // Inlined into its callers, the loop compiles to code that is a third slower.
    #[inline(never)]
    fn read<const STATES: usize>(self, bytes: &[u8], mut escaped: bool) -> Self {
        let Self {
            mut changes,
            mut lowest,
            mut escapes_text,
            mut breaks_line,
            ..
        } = self;
        // All ones if a block starts inside a string.
        let mut carried = if self.flips { u64::MAX } else { 0 };
        let (blocks, rest) = bytes.as_chunks::<BLOCK_LEN>();
        let mut last = [b' '; BLOCK_LEN];
        last[..rest.len()].copy_from_slice(rest);
        for block in blocks.iter().chain([&last]) {
            let block = load_block(block);
            let mut quotes = block_mask(&block, is_byte(b'"'));
            if escaped || block_has(&block, is_byte(b'\\')) {
                let backslashes = block_mask(&block, is_byte(b'\\'));
                let after_escapes = escaped_bytes(backslashes, &mut escaped);
                quotes &= !after_escapes;
                if !escapes_text {
                    let text = |bytes| is_byte(b'u')(bytes) | is_byte(b'/')(bytes);
                    escapes_text = block_mask(&block, text) & after_escapes != 0;
                }
            }
            breaks_line |= block_has(&block, is_byte(b'\n'));
            let inside = prefix_xor(quotes) ^ carried;
            carried = if inside >> (BLOCK_LEN - 1) == 1 {
                u64::MAX
            } else {
                0
            };
            // `[` and `{` differ in one bit, as `]` and `}` do.
            let folded = block.map(|bytes| bytes | u8x16::splat(0x20));
            let opens = block_mask(&folded, is_byte(b'{'));
            let closes = block_mask(&folded, is_byte(b'}'));
            for state in 0..STATES {
                let counted = [!inside, inside][state];
                let (opens, closes) = (opens & counted, closes & counted);
                let (depth, closed) = (changes[state], i64::from(closes.count_ones()));
                if depth - closed < lowest[state] {
                    lowest[state] = lowest[state].min(lowest_depth(depth, opens, closes));
                }
                changes[state] = depth + i64::from(opens.count_ones()) - closed;
            }
        }
        Self {
            changes,
            lowest,
            flips: carried != 0,
            escapes_text,
            breaks_line,
        }
    }
}

/// Whether the last byte of `bytes` closes the bracket that opens first, outside strings, which
/// all end, and the lines in between aren't of other values, as [`is_torn`] tells. Long inputs
/// are read in parallel.
///
/// # Returns
///
/// `None` if not, or else whether some character that JSON needs no escape for may be written
/// as one, such as `\u00e9` or `\/`.
pub(super) fn balanced_escapes(bytes: &[u8]) -> Option<bool> {
    /// Shorter than other passes split at, as this one does more work per byte.
    const PARALLEL_LEN: usize = 256 * 1024;
    const CHUNK_LEN: usize = 32 * 1024;

    let value = bytes;
    let (_, bytes) = bytes.split_last()?;
    let chunk_at = |chunk: usize| {
        let start = chunk * CHUNK_LEN;
        let backslashes = bytes[..start]
            .iter()
            .rev()
            .take_while(|&&byte| byte == b'\\');
        let end = (start + CHUNK_LEN).min(bytes.len());
        (&bytes[start..end], backslashes.count() % 2 == 1)
    };
    let chunk_count = bytes.len().div_ceil(CHUNK_LEN);
    if bytes.len() < PARALLEL_LEN || !profiles::has_parallel_workers() {
        let whole = (0..chunk_count).fold(Nesting::FIRST, |nesting, chunk| {
            let (bytes, escaped) = chunk_at(chunk);
            nesting.read::<1>(bytes, escaped)
        });
        let is_one = whole.changes[0] == 1
            && whole.lowest[0] == 1
            && !whole.flips
            && !(whole.breaks_line && is_torn(value));
        return is_one.then_some(whole.escapes_text);
    }
    let chunks = map_chunks(chunk_count, |chunk| {
        let (bytes, escaped) = chunk_at(chunk);
        Nesting::UNKNOWN.read::<2>(bytes, escaped)
    });
    let (mut depth, mut in_string) = (0_i64, false);
    let (mut escapes_text, mut breaks_line) = (false, false);
    for chunk in chunks {
        let state = usize::from(in_string);
        if depth.saturating_add(chunk.lowest[state]) < 1 {
            return None;
        }
        depth += chunk.changes[state];
        in_string ^= chunk.flips;
        escapes_text |= chunk.escapes_text;
        breaks_line |= chunk.breaks_line;
    }
    let is_one = depth == 1 && !in_string && !(breaks_line && is_torn(value));
    is_one.then_some(escapes_text)
}

impl ContainerScan {
    /// Processes a block with bitmasks, assuming every backslash is inside a string. Blocks
    /// where that assumption fails return [`BlockOutcome::NeedsScalar`].
    #[inline(always)]
    fn bitwise_block(&mut self, bytes: &[u8; BLOCK_LEN]) -> BlockOutcome {
        let block = load_block(bytes);
        let mut quotes = block_mask(&block, is_byte(b'"'));
        let mut backslashes = 0;
        let mut escaped = self.escaped;
        if escaped || block_has(&block, is_byte(b'\\')) {
            backslashes = block_mask(&block, is_byte(b'\\'));
            quotes &= !escaped_bytes(backslashes, &mut escaped);
        }
        let carried = if self.in_string { u64::MAX } else { 0 };
        let outside = !(prefix_xor(quotes) ^ carried);
        if backslashes & outside != 0 {
            return BlockOutcome::NeedsScalar;
        }
        self.escaped = escaped;
        if quotes == 0 && self.in_string {
            return BlockOutcome::InsideString;
        }
        self.in_string ^= quotes.count_ones() % 2 == 1;
        let (is_open, is_close) = (is_byte(self.open), is_byte(self.close));
        let mut brackets = block_mask(&block, |bytes| is_open(bytes) | is_close(bytes)) & outside;
        while brackets != 0 {
            let offset = brackets.trailing_zeros() as usize;
            brackets &= brackets - 1;
            if bytes[offset] == self.open {
                self.depth += 1;
            } else {
                self.depth -= 1;
                if self.depth == 0 {
                    return BlockOutcome::Closed(offset);
                }
            }
        }
        BlockOutcome::Open
    }

    /// Byte-at-a-time version of [`Self::bitwise_block`], returning the closing offset if any.
    fn scalar(&mut self, bytes: &[u8]) -> Option<usize> {
        for (offset, &byte) in bytes.iter().enumerate() {
            if self.in_string {
                if self.escaped {
                    self.escaped = false;
                } else if byte == b'\\' {
                    self.escaped = true;
                } else if byte == b'"' {
                    self.in_string = false;
                }
            } else if byte == b'"' {
                self.in_string = true;
            } else if byte == self.open {
                self.depth += 1;
            } else if byte == self.close {
                self.depth -= 1;
                if self.depth == 0 {
                    return Some(offset);
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brackets_and_lines_tell_one_value_from_several() {
        let record = r#"{"id": [1, {"a": "}{ ]["}, [], "x"], "b": {}}"#;
        // Borders of blocks fall between every two tokens.
        for blank in ["", " ", "\n", &" ".repeat(63), &"\n".repeat(130)] {
            for padding in 0..BLOCK_LEN {
                let start = format!("[{}", " ".repeat(padding));
                let is_whole = |parts: &[&str]| {
                    let text = format!("{start}{}]", parts.join(blank));
                    balanced_escapes(text.as_bytes()).is_some()
                };

                assert!(is_whole(&[record, ",", record, ",", "[", "]"]));
                assert!(is_whole(&["{", r#""k""#, ":", record, "}"]));
                for several in [
                    &["]", "["][..],
                    &["]", record, "["],
                    &[record, "]", "null", "[", record],
                ] {
                    assert!(!is_whole(several), "{padding} {blank:?} {several:?}");
                }
                for torn in [
                    &[r#"{"a":1"#, record, r#","b":2}"#][..],
                    &[r#"{"a":"#, record, r#""b":2}"#],
                    &[r#"{"a":"b"#, record, record, r#"c"}"#],
                ] {
                    assert!(blank != "\n" || !is_whole(torn), "{padding} {torn:?}");
                }
            }
        }
    }

    /// [`balanced_escapes`] for text without line feeds, one byte at a time.
    fn balanced_escapes_bytewise(bytes: &[u8]) -> Option<bool> {
        let (_, bytes) = bytes.split_last()?;
        let (mut depth, mut in_string, mut escaped, mut escapes_text) = (0, false, false, false);
        for (index, &byte) in bytes.iter().enumerate() {
            if escaped {
                escapes_text |= matches!(byte, b'u' | b'/');
                escaped = false;
                continue;
            }
            match byte {
                b'\\' => escaped = true,
                b'"' => in_string = !in_string,
                b'{' | b'[' if !in_string => depth += 1,
                b'}' | b']' if !in_string => depth -= 1,
                _ => {}
            }
            if index > 0 && depth < 1 {
                return None;
            }
        }
        (depth == 1 && !in_string).then_some(escapes_text)
    }

    #[test]
    fn balance_matches_a_bytewise_scan_on_one_thread_and_several() {
        const TOKENS: [&str; 10] = [
            r#"{"a":1},"#,
            r#""]}","#,
            r#""\\","#,
            r#""\"[","#,
            "[[],{}],",
            r#""é中","#,
            "12, ",
            r#"{"k":[{"b":"{"}]},"#,
            r#""long text without any brackets in it, longer than one block of bytes","#,
            r#""\n","#,
        ];
        const STRAY: [&str; 6] = ["]", "}", "[", "\"", r#""\u00e9","#, r#""\/","#];

        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = |below: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as usize % below
        };
        let mut outcomes = [0; 3];
        for round in 0..400 {
            // Every fourth text is long enough to be read in parallel.
            let len = if round % 4 == 0 { 300_000 } else { next(2_000) };
            let mut text = String::from("[");
            while text.len() < len {
                text.push_str(TOKENS[next(TOKENS.len())]);
            }
            text.push_str("0]");
            if round % 3 != 0 {
                let mut at = 1 + next(text.len() - 1);
                while !text.is_char_boundary(at) {
                    at -= 1;
                }
                text.insert_str(at, STRAY[next(STRAY.len())]);
            }

            let expected = balanced_escapes_bytewise(text.as_bytes());

            assert_eq!(balanced_escapes(text.as_bytes()), expected, "{round}");
            outcomes[expected.map_or(0, |escapes_text| 1 + usize::from(escapes_text))] += 1;
        }
        assert!(outcomes.iter().all(|&count| count > 20), "{outcomes:?}");
    }

    #[test]
    fn balance_ignores_strings_however_long_the_input() {
        for (padding, copies) in [(0, 1), (61, 1), (70, 40_000)] {
            let item = format!(
                r#"{{"a": ["]}}\\\"[", {{}}], "{}": 1}}"#,
                "\\\\".repeat(padding / 2)
            );
            let whole = format!("[{}]", vec![item.as_str(); copies].join(","));

            assert_eq!(balanced_escapes(whole.as_bytes()), Some(false), "{padding}");
            assert!(
                balanced_escapes(&whole.as_bytes()[..whole.len() - 1]).is_none(),
                "{padding}"
            );
            assert!(
                balanced_escapes(format!("{whole}}}").as_bytes()).is_none(),
                "{padding}"
            );
            assert!(
                balanced_escapes(format!("{whole}\"").as_bytes()).is_none(),
                "{padding}"
            );
        }
        for padding in 0..130 {
            let has_escape = |escape: &str| {
                let text = format!(r#"["{}{escape}"]"#, "a".repeat(padding));
                balanced_escapes(text.as_bytes())
            };

            assert_eq!(has_escape(r"\u00e9"), Some(true), "{padding}");
            assert_eq!(has_escape(r"\/"), Some(true), "{padding}");
            assert_eq!(has_escape(r"\nu/"), Some(false), "{padding}");
        }
    }
}
