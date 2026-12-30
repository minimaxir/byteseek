use super::predicate::{parse_numeric_text, yaml_integer_text};
use super::tree::NodeRef;
use super::value::{PlainYamlScalarKind, classify_yaml_plain_scalar, yaml_base_60};
use super::value_de::{Shape, ValueDeError, ValueNode};
use crate::structured_predicate::Number;
use base64::Engine as _;
use libyaml_safer::ScalarStyle;
use std::borrow::Cow;
pub(crate) enum YamlScalar<'a> {
    Null,
    Bool(bool),
    Integer(Cow<'a, str>, u32),
    Float(f64),
    String(&'a str),
    Binary(Vec<u8>),
}
fn integer(text: &str) -> Option<YamlScalar<'_>> {
    if let Some((normalized, radix)) = yaml_integer_text(text) {
        return Some(YamlScalar::Integer(normalized, radix));
    }
    match yaml_base_60(text) {
        Some(Number::Integer(integer)) => {
            Some(YamlScalar::Integer(Cow::Owned(integer.to_string()), 10))
        }
        Some(Number::Float(_)) | None => None,
    }
}
fn tagged_integer(text: &str) -> Option<YamlScalar<'_>> {
    yaml_integer_text(text).map(|(text, radix)| YamlScalar::Integer(text, radix))
}
fn integer_shape<'a, N: ValueNode<'a>>(
    text: &str,
    radix: u32,
) -> Result<Shape<'a, N>, ValueDeError> {
    let outside = || ValueDeError::new("integer is outside i128/u128");
    let negative = text.starts_with('-');
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    let digits = if radix == 10 {
        unsigned
    } else {
        unsigned.get(2..).ok_or_else(outside)?
    };
    let magnitude = u128::from_str_radix(digits, radix).map_err(|_| outside())?;
    if negative {
        if magnitude > i128::MAX as u128 + 1 {
            return Err(outside());
        }
        let value = i128::try_from(magnitude).map_or(i128::MIN, |value| -value);
        return Ok(i64::try_from(value).map_or(Shape::Wide(value), Shape::Signed));
    }
    Ok(match magnitude {
        value if value <= i64::MAX as u128 => Shape::Signed(value as i64),
        value if value <= u64::MAX as u128 => Shape::Unsigned(value as u64),
        value if value <= i128::MAX as u128 => Shape::Wide(value as i128),
        value => Shape::UnsignedWide(value),
    })
}
impl<'a> YamlScalar<'a> {
    pub(crate) fn shape<N: ValueNode<'a>>(self) -> Result<Shape<'a, N>, ValueDeError> {
        match self {
            Self::Null => Ok(Shape::Null),
            Self::Bool(value) => Ok(Shape::Bool(value)),
            Self::Integer(text, radix) => integer_shape(&text, radix),
            Self::Float(value) => Ok(Shape::Float(value)),
            Self::String(value) => Ok(Shape::Text(Cow::Borrowed(value))),
            Self::Binary(value) => Ok(Shape::Bytes(value)),
        }
    }
}
pub(crate) struct YamlScalarError {
    pub(crate) tag: String,
    pub(crate) span: (usize, usize),
}
fn explicit_yaml_string(node: NodeRef<'_, '_>, text: &str, tag: Option<&str>) -> bool {
    if !matches!(tag, Some("tag:yaml.org,2002:str" | "!"))
        || !matches!(node.scalar(), Some((_, ScalarStyle::Plain)))
    {
        return false;
    }
    let Some(source) = text.get(node.span().0..) else {
        return false;
    };
    let mut words = source.split_ascii_whitespace();
    let first = words.next().unwrap_or_default();
    first.starts_with('!')
        || first.starts_with('&') && words.next().is_some_and(|word| word.starts_with('!'))
}
pub(crate) fn yaml_scalar<'a>(
    node: NodeRef<'a, '_>,
    text: &str,
) -> Result<YamlScalar<'a>, YamlScalarError> {
    let node = node.resolved();
    let tag = node.tag();
    let scalar = node.scalar();
    let error = |tag: &str| YamlScalarError {
        tag: tag.to_owned(),
        span: node.span(),
    };
    let required = || scalar.ok_or_else(|| error(tag.expect("tag is present")));
    match tag {
        Some("tag:yaml.org,2002:int") => {
            let (value, _) = required()?;
            return tagged_integer(value).ok_or_else(|| error(tag.expect("tag is present")));
        }
        Some("tag:yaml.org,2002:float") => {
            let (value, _) = required()?;
            return match parse_numeric_text(value) {
                Ok(Number::Integer(integer)) => Ok(YamlScalar::Float(integer as f64)),
                Ok(Number::Float(number)) => Ok(YamlScalar::Float(number)),
                Err(_) => Err(error(tag.expect("tag is present"))),
            };
        }
        Some("tag:yaml.org,2002:bool") => {
            let (value, _) = required()?;
            return match classify_yaml_plain_scalar(value, ScalarStyle::Plain) {
                PlainYamlScalarKind::Bool(flag) => Ok(YamlScalar::Bool(flag)),
                _ => Err(error(tag.expect("tag is present"))),
            };
        }
        Some("tag:yaml.org,2002:null") => return Ok(YamlScalar::Null),
        Some("tag:yaml.org,2002:binary") => {
            let (value, _) = required()?;
            let normalized = value
                .bytes()
                .filter(|byte| !byte.is_ascii_whitespace())
                .collect::<Vec<_>>();
            return base64::engine::general_purpose::STANDARD
                .decode(normalized)
                .map(YamlScalar::Binary)
                .map_err(|_| error(tag.expect("tag is present")));
        }
        _ => {}
    }
    let explicit_string = explicit_yaml_string(node, text, tag);
    let Some((value, style)) = scalar else {
        return Ok(if explicit_string {
            YamlScalar::String("")
        } else {
            YamlScalar::Null
        });
    };
    if explicit_string {
        return Ok(YamlScalar::String(value));
    }
    if value.is_empty() && style == ScalarStyle::Plain {
        return Ok(YamlScalar::Null);
    }
    Ok(match classify_yaml_plain_scalar(value, style) {
        PlainYamlScalarKind::Null => YamlScalar::Null,
        PlainYamlScalarKind::Bool(flag) => YamlScalar::Bool(flag),
        PlainYamlScalarKind::Number => {
            if let Some(scalar) = integer(value) {
                scalar
            } else {
                match parse_numeric_text(value) {
                    Ok(Number::Integer(integer)) => {
                        YamlScalar::Integer(Cow::Owned(integer.to_string()), 10)
                    }
                    Ok(Number::Float(number)) => YamlScalar::Float(number),
                    Err(_) => YamlScalar::String(value),
                }
            }
        }
        PlainYamlScalarKind::String => YamlScalar::String(value),
    })
}
