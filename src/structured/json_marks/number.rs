//! JSON number grammar shared by token walking and Python value conversion.

/// The grammar and fast-conversion metadata of a JSON number.
#[derive(Clone, Copy, Debug)]
pub(crate) struct NumberParts {
    pub(crate) mantissa: u64,
    pub(crate) whole: usize,
    pub(crate) whole_zero: bool,
    pub(crate) places: usize,
    pub(crate) exponent: bool,
    pub(crate) exponent_value: i32,
    pub(crate) end: usize,
}

/// Appends the digits from `at` on to `mantissa`, wrapping, and returns how many there are.
#[inline]
fn digits(rest: &[u8], at: &mut usize, mantissa: &mut u64) -> usize {
    let from = *at;
    while let Some(value) = rest
        .get(*at..)
        .and_then(|rest| rest.first_chunk())
        .and_then(eight)
    {
        *mantissa = mantissa.wrapping_mul(100_000_000).wrapping_add(value);
        *at += 8;
    }
    single(rest, at, mantissa);
    *at - from
}

#[inline]
fn single(rest: &[u8], at: &mut usize, mantissa: &mut u64) -> usize {
    let from = *at;
    while let Some(digit) = rest
        .get(*at)
        .map(|byte| byte.wrapping_sub(b'0'))
        .filter(|digit| *digit < 10)
    {
        *mantissa = mantissa.wrapping_mul(10).wrapping_add(u64::from(digit));
        *at += 1;
    }
    *at - from
}

/// The value of 8 ASCII digits, or `None` if any byte isn't one.
#[inline]
fn eight(chunk: &[u8; 8]) -> Option<u64> {
    let value = u64::from_le_bytes(*chunk);
    if (value & 0xf0f0_f0f0_f0f0_f0f0)
        | ((value.wrapping_add(0x0606_0606_0606_0606) & 0xf0f0_f0f0_f0f0_f0f0) >> 4)
        != 0x3333_3333_3333_3333
    {
        return None;
    }
    let value = (value & 0x0f0f_0f0f_0f0f_0f0f).wrapping_mul(2561) >> 8;
    let value = (value & 0x00ff_00ff_00ff_00ff).wrapping_mul(6_553_601) >> 16;
    Some((value & 0x0000_ffff_0000_ffff).wrapping_mul(42_949_672_960_001) >> 32)
}

#[cold]
#[inline(never)]
fn exponent_end(rest: &[u8], mut at: usize) -> Option<(usize, i32)> {
    at += 1;
    let negative = matches!(rest.get(at), Some(b'-'));
    if matches!(rest.get(at), Some(b'+' | b'-')) {
        at += 1;
    }
    let start = at;
    let mut unused = 0;
    if digits(rest, &mut at, &mut unused) == 0 {
        return None;
    }
    let mut value = 0_i32;
    for &digit in &rest[start..at] {
        value = value
            .saturating_mul(10)
            .saturating_add(i32::from(digit - b'0'))
            .min(10_000);
    }
    Some((at, if negative { -value } else { value }))
}

/// Parses the grammar at the start of `rest` and retains the metadata used by converters.
#[inline(always)]
pub(crate) fn number_parts(rest: &[u8]) -> Option<NumberParts> {
    let negative = rest.first() == Some(&b'-');
    let first = usize::from(negative);
    let (mut at, mut mantissa) = (first, 0_u64);
    let whole = single(rest, &mut at, &mut mantissa);
    if whole == 0 || (whole > 1 && rest[first] == b'0') {
        return None;
    }
    let whole_zero = whole == 1 && rest[first] == b'0';
    let places = if rest.get(at) == Some(&b'.') {
        at += 1;
        let places = digits(rest, &mut at, &mut mantissa);
        if places == 0 {
            return None;
        }
        places
    } else {
        0
    };
    let exponent = matches!(rest.get(at), Some(b'e' | b'E'));
    let mut exponent_value = 0;
    if exponent {
        let parsed = exponent_end(rest, at)?;
        at = parsed.0;
        exponent_value = parsed.1;
    }
    Some(NumberParts {
        mantissa,
        whole,
        whole_zero,
        places,
        exponent,
        exponent_value,
        end: at,
    })
}

/// Returns the length of a JSON number the old parser can read without conversion here.
///
/// Potentially overflowing numbers return `None`, so the caller can use the old parser rather
/// than risking a different result. This is a range check, not a floating-point conversion.
#[inline]
pub(crate) fn number_len(rest: &[u8]) -> Option<usize> {
    let parts = number_parts(rest)?;
    if parts.whole_zero {
        if parts.exponent && parts.exponent_value > 0 && (parts.places != 0 || parts.mantissa != 0)
        {
            return None;
        }
    } else if parts.whole as i64 + i64::from(parts.exponent_value) >= 309 {
        return None;
    }
    Some(parts.end)
}

#[cfg(test)]
mod tests {
    use super::number_len;

    #[test]
    fn grammar_is_shared_without_value_conversion() {
        for (text, length) in [
            ("0", 1),
            ("-0", 2),
            ("12.34e+5", 8),
            ("1e-400", 6),
            ("18446744073709551615", 20),
            ("0.1", 3),
        ] {
            assert_eq!(number_len(text.as_bytes()), Some(length), "{text}");
        }
        for text in [
            "", "-", "01", "-01", ".5", "+1", "1.", "1e", "1e+", "1e400", "0.1e2",
        ] {
            assert_eq!(number_len(text.as_bytes()), None, "{text}");
        }
    }
}
