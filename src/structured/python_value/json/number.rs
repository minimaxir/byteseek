#![forbid(unsafe_code)]

use crate::structured::json_marks::number::{NumberParts, number_parts};

const POW10: [u64; 20] = {
    let mut powers = [1_u64; 20];
    let mut index = 1;
    while index < 20 {
        powers[index] = powers[index - 1] * 10;
        index += 1;
    }
    powers
};
const POW10F: [f64; 23] = [
    1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15, 1e16,
    1e17, 1e18, 1e19, 1e20, 1e21, 1e22,
];

#[derive(Clone, Copy, Debug)]
pub enum Number {
    Int(i64),
    Unsigned(u64),
    Float(f64),
}

/// `2^(63 + bits) / 10^k`, rounded down, where `bits` is the length of `10^k`: 64 bits long.
const RECIPROCAL: [(u64, i32); 20] = {
    let mut table = [(0, 0); 20];
    let mut k = 1;
    while k < 20 {
        let scale = 63 + (64 - POW10[k].leading_zeros());
        table[k] = (((1_u128 << scale) / POW10[k] as u128) as u64, scale as i32);
        k += 1;
    }
    table
};

/// `mantissa / 10^places` correctly rounded, or `None` where the estimate can't tell.
///
/// The true quotient, scaled to 64 bits, lies in `high..high + 3`: the reciprocal is cut off by
/// less than one unit, which with the product's own cut makes less than 3 after the shift. So
/// rounding to 53 bits is certain unless the 11 bits below them are within 3 of one half.
#[inline]
fn divide(mantissa: u64, places: usize) -> Option<f64> {
    let (reciprocal, scale) = RECIPROCAL[places];
    let zeros = mantissa.leading_zeros();
    let product = u128::from(mantissa << zeros) * u128::from(reciprocal);
    let short = product.leading_zeros();
    let high = ((product << short) >> 64) as u64;
    let below = high & 0x7ff;
    if (0x3fd..=0x400).contains(&below) {
        return None;
    }
    let rounded = (high >> 11) + (below >> 10);
    let exponent = 64 + 11 - zeros as i32 - scale - short as i32;
    Some(rounded as f64 * f64::from_bits(((1023 + exponent) as u64) << 52))
}

/// Converts grammar metadata into a Python JSON number without parsing the grammar again.
#[inline]
pub(super) fn convert(rest: &[u8], parts: NumberParts) -> Option<(Number, usize)> {
    let negative = rest.first() == Some(&b'-');
    let NumberParts {
        mantissa,
        whole,
        places,
        exponent,
        end: at,
        ..
    } = parts;
    if !exponent && whole + places <= 19 {
        if places == 0 && whole <= 18 {
            return Some((
                Number::Int(if negative {
                    -(mantissa as i64)
                } else {
                    mantissa as i64
                }),
                at,
            ));
        }
        if places > 0 {
            let value = if mantissa <= 1 << 53 {
                mantissa as f64 / POW10F[places]
            } else {
                match divide(mantissa, places) {
                    Some(value) => value,
                    None => return slow(rest, parts),
                }
            };
            return Some((Number::Float(if negative { -value } else { value }), at));
        }
    }
    slow(rest, parts)
}

/// The number at the start of `rest` and its length, or `None` if it breaks JSON's grammar.
#[inline(always)]
pub fn number(rest: &[u8]) -> Option<(Number, usize)> {
    convert(rest, number_parts(rest)?)
}

#[inline(never)]
fn slow(rest: &[u8], parts: NumberParts) -> Option<(Number, usize)> {
    let at = parts.end;
    if !parts.exponent && !rest[..at].contains(&b'.') {
        let text = std::str::from_utf8(&rest[..at]).ok()?;
        if text.starts_with('-') {
            if let Ok(value) = text.parse::<i64>() {
                return Some((Number::Int(value), at));
            }
        } else if let Ok(value) = text.parse::<i64>() {
            return Some((Number::Int(value), at));
        } else if let Ok(value) = text.parse::<u64>() {
            return Some((Number::Unsigned(value), at));
        }
    }
    let value = fast_float2::parse::<f64, _>(&rest[..at]).ok()?;
    value.is_finite().then_some((Number::Float(value), at))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check_float(text: &str) {
        let expected: f64 = text.parse().expect("std float");
        match number(text.as_bytes()) {
            Some((Number::Float(actual), length)) => {
                assert_eq!(length, text.len(), "{text}");
                assert_eq!(actual.to_bits(), expected.to_bits(), "{text}");
            }
            other => panic!("wrong number for {text}: {other:?}"),
        }
    }

    #[test]
    fn random_and_midpoint_floats_match_std() {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut random = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for index in 0..200_000_u64 {
            let mantissa = random() >> (random() % 40);
            let places = 1 + (random() % 18) as usize;
            let digits = mantissa.to_string();
            if digits.len() > 19 {
                continue;
            }
            let digits = format!("{digits:0>width$}", width = places + 1);
            if digits.len() > 19 {
                continue;
            }
            let (whole, fraction) = digits.split_at(digits.len() - places);
            let sign = if index % 2 == 0 { "-" } else { "" };
            check_float(&format!("{sign}{whole}.{fraction}"));
        }
        for _ in 0..200_000 {
            let exponent = random() % 10;
            let mantissa = (1_u64 << 53 | random() >> 11) * 2 + 1;
            let value = mantissa as u128 * 5_u128.pow(exponent as u32 + 1);
            let digits = value.to_string();
            let places = exponent as usize + 1;
            if digits.len() > 19 || digits.len() <= places {
                continue;
            }
            let (whole, fraction) = digits.split_at(digits.len() - places);
            check_float(&format!("{whole}.{fraction}"));
        }
    }

    #[test]
    fn integers_and_grammar_are_exact() {
        for (text, expected) in [
            ("-0", Number::Int(0)),
            ("9223372036854775807", Number::Int(i64::MAX)),
            ("-9223372036854775808", Number::Int(i64::MIN)),
            (
                "9223372036854775808",
                Number::Unsigned(9_223_372_036_854_775_808),
            ),
            ("18446744073709551615", Number::Unsigned(u64::MAX)),
        ] {
            match number(text.as_bytes()) {
                Some((actual, length)) => {
                    assert_eq!(length, text.len());
                    match (actual, expected) {
                        (Number::Int(left), Number::Int(right)) => assert_eq!(left, right),
                        (Number::Unsigned(left), Number::Unsigned(right)) => {
                            assert_eq!(left, right)
                        }
                        _ => panic!("wrong integer type for {text}"),
                    }
                }
                other => panic!("wrong integer for {text}: {other:?}"),
            }
        }
        check_float("-0.0");
        check_float("18446744073709551616");
        check_float("-9223372036854775809");
        for text in ["01", "-", "1.", ".5", "+1", "1e", "1e400", "-01"] {
            assert!(
                number(text.as_bytes()).is_none_or(|(_, length)| length != text.len()),
                "accepted {text}"
            );
        }
    }
}
