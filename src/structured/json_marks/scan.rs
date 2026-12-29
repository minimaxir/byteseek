//! Reads JSON by the marks of its tokens, found 64 bytes at a time.

use std::array;

use wide::u8x16;

use crate::json_scanner::bytes::escaped_bytes;

/// Receives JSON values without an intermediate token representation.
#[cfg(any(feature = "python", test))]
pub trait Visitor<'input> {
    type Error;

    fn string(&mut self, value: &'input str, is_key: bool) -> Result<(), Self::Error>;
    fn escaped_string(&mut self, value: &str, is_key: bool) -> Result<(), Self::Error>;
    /// Converts a number and returns its length, or `None` when it is invalid.
    fn number(&mut self, rest: &'input [u8]) -> Result<Option<usize>, Self::Error>;
    fn boolean(&mut self, value: bool) -> Result<(), Self::Error>;
    fn null(&mut self) -> Result<(), Self::Error>;
    fn begin_list(&mut self) -> Result<(), Self::Error>;
    fn end_list(&mut self, count: usize) -> Result<(), Self::Error>;
    fn begin_object(&mut self) -> Result<(), Self::Error>;
    fn end_object(&mut self, count: usize) -> Result<(), Self::Error>;
}

#[cfg(any(feature = "python", test))]
#[derive(Debug)]
pub enum ScanError<E> {
    Syntax,
    Visitor(E),
}

/// Containers that `serde_json` reads inside each other before it gives up.
pub(crate) const MAX_DEPTH: usize = 127;

/// Positions of brackets, commas, colons, both quotes of each string, and the first bytes of
/// numbers and literals.
pub(crate) struct Marks<'a> {
    pub(crate) bytes: &'a [u8],
    /// Marks of the current block not yet read, and the block's start.
    pub(crate) bits: u64,
    pub(crate) block: usize,
    pub(crate) next_block: usize,
    /// All ones if the next block starts inside a string.
    pub(crate) in_string: u64,
    /// Whether the next block's first byte is escaped.
    pub(crate) escape: bool,
    /// Scalar continuation state for a number or literal.
    pub(crate) scalar: u64,
    /// The last backslash seen, which may lie after the current mark.
    pub(crate) last_backslash: usize,
    /// Whether a control character was seen where JSON allows none.
    pub(crate) invalid: bool,
}

#[inline]
fn mask(block: &[u8x16; 4], matches: impl Fn(u8x16) -> u8x16) -> u64 {
    (0..4).fold(0, |mask, i| {
        mask | u64::from(matches(block[i]).to_bitmask() as u16) << (16 * i)
    })
}

impl<'a> Marks<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            bits: 0,
            block: 0,
            next_block: 0,
            in_string: 0,
            escape: false,
            scalar: 0,
            last_backslash: 0,
            invalid: false,
        }
    }

    /// The next mark, or the text's length after the last one.
    #[inline]
    pub(crate) fn next(&mut self) -> usize {
        while self.bits == 0 {
            if self.next_block >= self.bytes.len() {
                return self.bytes.len();
            }
            self.read_block();
        }
        let at = self.block + self.bits.trailing_zeros() as usize;
        self.bits &= self.bits - 1;
        at
    }

    #[inline(never)]
    fn read_block(&mut self) {
        let start = self.next_block;
        let rest = &self.bytes[start..];
        let mut last = [b' '; 64];
        let bytes = rest.first_chunk::<64>().unwrap_or_else(|| {
            last[..rest.len()].copy_from_slice(rest);
            &last
        });
        let v: [u8x16; 4] = array::from_fn(|i| {
            u8x16::from(<[u8; 16]>::try_from(&bytes[16 * i..16 * i + 16]).expect("16 bytes"))
        });
        let is = |b: u8| move |v: u8x16| v.simd_eq(u8x16::splat(b));
        let up_to = |b: u8| move |v: u8x16| v.min(u8x16::splat(b)).simd_eq(v);
        let mut quotes = mask(&v, is(b'"'));
        let [a, b, c, d] = v.map(is(b'\\'));
        if self.escape || (a | b | c | d).to_bitmask() != 0 {
            let backslashes = mask(&v, is(b'\\'));
            if backslashes != 0 {
                self.last_backslash = start + 63 - backslashes.leading_zeros() as usize;
            }
            quotes &= !escaped_bytes(backslashes, &mut self.escape);
        }
        let mut inside = quotes;
        for shift in [1, 2, 4, 8, 16, 32] {
            inside ^= inside << shift;
        }
        inside ^= self.in_string;
        self.in_string = ((inside as i64) >> 63) as u64;

        let control = mask(&v, up_to(0x1f));
        if control != 0 {
            let allowed = mask(&v, |v| is(b'\n')(v) | is(b'\r')(v) | is(b'\t')(v));
            self.invalid |= control & (inside | !allowed) != 0;
        }
        let blank = control | mask(&v, is(b' '));
        // 0x20 turns `[` into `{` and `]` into `}`.
        let operators = mask(&v, |v| {
            let folded = v | u8x16::splat(0x20);
            is(b'{')(folded) | is(b'}')(folded) | is(b',')(v) | is(b':')(v)
        });
        let outside = !(inside | quotes);
        let scalars = outside & !(blank | operators);
        let starts = scalars & !(scalars << 1 | self.scalar);
        self.scalar = scalars >> 63;
        self.bits = quotes | (operators & outside) | starts;
        self.block = start;
        self.next_block = start + 64;
    }
}

pub(crate) struct Scanner<'a> {
    pub(crate) input: &'a str,
    pub(crate) marks: Marks<'a>,
    pub(crate) decoded: String,
}

#[cfg(any(feature = "python", test))]
type Scan<E> = Result<(), ScanError<E>>;

#[cfg(any(feature = "python", test))]
pub fn scan<'a, V: Visitor<'a>>(input: &'a str, visitor: &mut V) -> Scan<V::Error> {
    let bytes = input.as_bytes();
    let mut scanner = Scanner::new(input);
    let first = scanner.marks.next();
    scanner.value(visitor, first, 0)?;
    let whole = scanner.marks.next() == bytes.len() && !scanner.marks.invalid;
    if whole {
        Ok(())
    } else {
        Err(ScanError::Syntax)
    }
}

#[cfg(any(feature = "python", test))]
#[inline]
fn visit<E>(result: Result<(), E>) -> Scan<E> {
    result.map_err(ScanError::Visitor)
}

impl<'a> Scanner<'a> {
    pub(crate) fn new(input: &'a str) -> Self {
        Self {
            input,
            marks: Marks::new(input.as_bytes()),
            decoded: String::new(),
        }
    }

    /// Starts at a value outside a string and consumes its first mark.
    pub(crate) fn seek_value(&mut self, at: usize) -> bool {
        self.marks = Marks::new(self.marks.bytes);
        self.marks.next_block = at;
        self.decoded.clear();
        self.marks.next() == at
    }

    #[inline]
    fn byte(&self, at: usize) -> Option<u8> {
        self.marks.bytes.get(at).copied()
    }

    #[cfg(any(feature = "python", test))]
    #[inline]
    pub(crate) fn value<V: Visitor<'a>>(
        &mut self,
        visitor: &mut V,
        at: usize,
        depth: usize,
    ) -> Result<usize, ScanError<V::Error>> {
        match self.byte(at) {
            Some(b'"') => self.string(visitor, at, false),
            Some(b'{') => self.object(visitor, depth),
            Some(b'[') => self.list(visitor, depth),
            Some(b'-' | b'0'..=b'9') => {
                let len = visitor
                    .number(&self.marks.bytes[at..])
                    .map_err(ScanError::Visitor)?
                    .ok_or(ScanError::Syntax)?;
                self.scalar_end(at + len).map_err(|()| ScanError::Syntax)?;
                Ok(at + len)
            }
            Some(b't') => {
                self.literal(at, b"true").map_err(|()| ScanError::Syntax)?;
                visit(visitor.boolean(true))?;
                Ok(at + 4)
            }
            Some(b'f') => {
                self.literal(at, b"false").map_err(|()| ScanError::Syntax)?;
                visit(visitor.boolean(false))?;
                Ok(at + 5)
            }
            Some(b'n') => {
                self.literal(at, b"null").map_err(|()| ScanError::Syntax)?;
                visit(visitor.null())?;
                Ok(at + 4)
            }
            _ => Err(ScanError::Syntax),
        }
    }

    #[inline]
    pub(crate) fn literal(&self, at: usize, literal: &[u8]) -> Result<(), ()> {
        if !self.marks.bytes[at..].starts_with(literal) {
            return Err(());
        }
        self.scalar_end(at + literal.len())
    }

    /// A number or literal has one mark, so what directly follows it must be checked here.
    #[inline]
    pub(crate) fn scalar_end(&self, end: usize) -> Result<(), ()> {
        match self.byte(end) {
            None | Some(b',' | b']' | b'}' | b' ' | b'\n' | b'\r' | b'\t') => Ok(()),
            _ => Err(()),
        }
    }

    #[cfg(any(feature = "python", test))]
    #[inline(never)]
    fn list<V: Visitor<'a>>(
        &mut self,
        visitor: &mut V,
        depth: usize,
    ) -> Result<usize, ScanError<V::Error>> {
        if depth == MAX_DEPTH {
            return Err(ScanError::Syntax);
        }
        visit(visitor.begin_list())?;
        let mut at = self.marks.next();
        let mut count = 0;
        if self.byte(at) != Some(b']') {
            loop {
                self.value(visitor, at, depth + 1)?;
                count += 1;
                let after = self.marks.next();
                match self.byte(after) {
                    Some(b',') => at = self.marks.next(),
                    Some(b']') => {
                        at = after;
                        break;
                    }
                    _ => return Err(ScanError::Syntax),
                }
            }
        }
        visit(visitor.end_list(count))?;
        Ok(at + 1)
    }

    #[cfg(any(feature = "python", test))]
    #[inline(never)]
    fn object<V: Visitor<'a>>(
        &mut self,
        visitor: &mut V,
        depth: usize,
    ) -> Result<usize, ScanError<V::Error>> {
        if depth == MAX_DEPTH {
            return Err(ScanError::Syntax);
        }
        visit(visitor.begin_object())?;
        let mut at = self.marks.next();
        let mut count = 0;
        if self.byte(at) != Some(b'}') {
            loop {
                if self.byte(at) != Some(b'"') {
                    return Err(ScanError::Syntax);
                }
                self.string(visitor, at, true)?;
                let colon = self.marks.next();
                if self.byte(colon) != Some(b':') {
                    return Err(ScanError::Syntax);
                }
                let value = self.marks.next();
                self.value(visitor, value, depth + 1)?;
                count += 1;
                let after = self.marks.next();
                match self.byte(after) {
                    Some(b',') => at = self.marks.next(),
                    Some(b'}') => {
                        at = after;
                        break;
                    }
                    _ => return Err(ScanError::Syntax),
                }
            }
        }
        visit(visitor.end_object(count))?;
        Ok(at + 1)
    }

    /// The string whose opening quote is at `open`: inside it, only its closing quote is marked.
    #[cfg(any(feature = "python", test))]
    #[inline]
    fn string<V: Visitor<'a>>(
        &mut self,
        visitor: &mut V,
        open: usize,
        is_key: bool,
    ) -> Result<usize, ScanError<V::Error>> {
        let close = self.marks.next();
        let text = self.input.get(open + 1..close).ok_or(ScanError::Syntax)?;
        if close == self.input.len() {
            return Err(ScanError::Syntax);
        }
        if self.marks.last_backslash > open && text.contains('\\') {
            self.escaped(visitor, text, is_key)?;
        } else {
            visit(visitor.string(text, is_key))?;
        }
        Ok(close + 1)
    }

    #[cfg(any(feature = "python", test))]
    #[inline(never)]
    fn escaped<V: Visitor<'a>>(
        &mut self,
        visitor: &mut V,
        text: &str,
        is_key: bool,
    ) -> Scan<V::Error> {
        let mut decoded = std::mem::take(&mut self.decoded);
        decoded.clear();
        unescape(text, &mut decoded).ok_or(ScanError::Syntax)?;
        let result = visit(visitor.escaped_string(&decoded, is_key));
        self.decoded = decoded;
        result
    }
}

fn hex(text: &str, at: usize) -> Option<u32> {
    let digits = text.get(at..at + 4)?;
    if !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(digits, 16).ok()
}

/// Appends `text` to `decoded` with its escapes replaced.
pub(crate) fn unescape(mut text: &str, decoded: &mut String) -> Option<()> {
    while let Some(at) = text.find('\\') {
        decoded.push_str(&text[..at]);
        let mut end = at + 2;
        decoded.push(match text.as_bytes().get(at + 1)? {
            b'"' => '"',
            b'\\' => '\\',
            b'/' => '/',
            b'b' => '\u{8}',
            b'f' => '\u{c}',
            b'n' => '\n',
            b'r' => '\r',
            b't' => '\t',
            b'u' => {
                let mut code = hex(text, at + 2)?;
                end = at + 6;
                if (0xd800..0xdc00).contains(&code) && text[end..].starts_with("\\u") {
                    let low = hex(text, end + 2)?;
                    if !(0xdc00..0xe000).contains(&low) {
                        return None;
                    }
                    code = 0x10000 + ((code - 0xd800) << 10) + (low - 0xdc00);
                    end += 6;
                }
                char::from_u32(code)?
            }
            _ => return None,
        });
        text = &text[end..];
    }
    decoded.push_str(text);
    Some(())
}

#[cfg(test)]
mod tests;
