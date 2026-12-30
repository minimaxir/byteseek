use std::{borrow::Cow, cell::Cell, fmt};

use serde::Deserializer;
use serde::de::value::{
    CowStrDeserializer, MapAccessDeserializer, MapDeserializer, SeqDeserializer,
};
use serde::de::{IntoDeserializer, Visitor};

/// A value of a parsed document that serde can read.
pub(crate) trait ValueNode<'source>: Copy {
    type List: Iterator<Item = Self>;
    type Table: Iterator<Item = (Cow<'source, str>, Self)>;

    /// Whether [`Self::shape`] is a list or a table, without reading a scalar.
    fn is_collection(self) -> bool;
    fn shape(self) -> Result<Shape<'source, Self>, ValueDeError>;
    fn span(self) -> (usize, usize);

    /// The text of a number or boolean, if the format lets it stand for a string.
    fn written(self) -> Option<Cow<'source, str>> {
        None
    }
}

/// What a [`ValueNode`] is, with its children for collections.
pub(crate) enum Shape<'source, N: ValueNode<'source>> {
    Null,
    Bool(bool),
    Signed(i64),
    Unsigned(u64),
    Wide(i128),
    UnsignedWide(u128),
    Float(f64),
    Text(Cow<'source, str>),
    Bytes(Vec<u8>),
    List(N::List),
    /// The number of entries, and the entries.
    Table(usize, N::Table),
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct ValueDeError(String, Option<(usize, usize)>);

impl ValueDeError {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self(message.into(), None)
    }

    pub(crate) fn at(mut self, span: (usize, usize)) -> Self {
        self.1.get_or_insert(span);
        self
    }

    pub(crate) fn span(&self) -> Option<(usize, usize)> {
        self.1
    }
}

impl serde::de::Error for ValueDeError {
    fn custom<T>(message: T) -> Self
    where
        T: fmt::Display,
    {
        Self(message.to_string(), None)
    }
}

/// A key of a table, whose text also reads as a number or boolean if the type asks for one.
struct KeyDeserializer<'source>(Cow<'source, str>);

impl<'de> IntoDeserializer<'de, ValueDeError> for KeyDeserializer<'de> {
    type Deserializer = Self;

    fn into_deserializer(self) -> Self {
        self
    }
}

macro_rules! deserialize_parsed_key {
    ($($deserialize:ident => $visit:ident,)*) => {$(
        fn $deserialize<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, ValueDeError> {
            match self.0.parse() {
                Ok(value) => visitor.$visit(value),
                Err(_) => self.deserialize_any(visitor),
            }
        }
    )*};
}

impl<'de> Deserializer<'de> for KeyDeserializer<'de> {
    type Error = ValueDeError;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, ValueDeError> {
        CowStrDeserializer::new(self.0).deserialize_any(visitor)
    }

    deserialize_parsed_key! {
        deserialize_bool => visit_bool,
        deserialize_i8 => visit_i8,
        deserialize_i16 => visit_i16,
        deserialize_i32 => visit_i32,
        deserialize_i64 => visit_i64,
        deserialize_i128 => visit_i128,
        deserialize_u8 => visit_u8,
        deserialize_u16 => visit_u16,
        deserialize_u32 => visit_u32,
        deserialize_u64 => visit_u64,
        deserialize_u128 => visit_u128,
        deserialize_f32 => visit_f32,
        deserialize_f64 => visit_f64,
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, ValueDeError> {
        visitor.visit_some(self)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, ValueDeError> {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, ValueDeError> {
        visitor.visit_enum(CowStrDeserializer::new(self.0))
    }

    serde::forward_to_deserialize_any! {
        char str string bytes byte_buf unit unit_struct seq tuple tuple_struct map struct
        identifier ignored_any
    }
}

pub(crate) struct ValueDeserializer<'source, 'budget, N: ValueNode<'source>> {
    node: N,
    shape: Result<Shape<'source, N>, ValueDeError>,
    span: (usize, usize),
    budget: Option<&'budget Cell<usize>>,
}

impl<'source, 'budget, N: ValueNode<'source>> ValueDeserializer<'source, 'budget, N> {
    pub(crate) fn new(node: N, budget: Option<&'budget Cell<usize>>) -> Self {
        let span = node.span();
        let shape = node
            .shape()
            .map_err(|error| error.at(span))
            .and_then(|shape| {
                if let Some(budget) = &budget {
                    let remaining = budget.get();
                    if remaining == 0 {
                        return Err(ValueDeError::new("aliases stand for too many values").at(span));
                    }
                    budget.set(remaining - 1);
                }
                Ok(shape)
            });
        Self {
            node,
            shape,
            span,
            budget,
        }
    }

    fn child(node: N, budget: Option<&'budget Cell<usize>>) -> Self {
        Self::new(node, budget)
    }
}

impl<'de, 'budget, N: ValueNode<'de>> IntoDeserializer<'de, ValueDeError>
    for ValueDeserializer<'de, 'budget, N>
{
    type Deserializer = Self;

    fn into_deserializer(self) -> Self {
        self
    }
}

impl<'de, 'budget, N: ValueNode<'de>> Deserializer<'de> for ValueDeserializer<'de, 'budget, N> {
    type Error = ValueDeError;

    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let Self {
            shape,
            span,
            budget,
            ..
        } = self;
        let result = match shape? {
            Shape::Null => visitor.visit_unit(),
            Shape::Bool(value) => visitor.visit_bool(value),
            Shape::Signed(value) => visitor.visit_i64(value),
            Shape::Unsigned(value) => visitor.visit_u64(value),
            Shape::Wide(value) => visitor.visit_i128(value),
            Shape::UnsignedWide(value) => visitor.visit_u128(value),
            Shape::Float(value) => visitor.visit_f64(value),
            Shape::Text(Cow::Borrowed(value)) => visitor.visit_str(value),
            Shape::Text(Cow::Owned(value)) => visitor.visit_string(value),
            Shape::Bytes(value) => visitor.visit_byte_buf(value),
            Shape::List(iter) => visitor.visit_seq(SeqDeserializer::new(
                iter.map(move |node| Self::child(node, budget)),
            )),
            Shape::Table(_, entries) => {
                visitor.visit_map(MapDeserializer::new(entries.map(move |(key, node)| {
                    (KeyDeserializer(key), Self::child(node, budget))
                })))
            }
        };
        result.map_err(|error| error.at(span))
    }

    fn deserialize_option<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let span = self.span;
        if matches!(&self.shape, Ok(Shape::Null)) {
            visitor.visit_none()
        } else {
            visitor.visit_some(self).map_err(|error| error.at(span))
        }
    }

    fn deserialize_newtype_struct<V>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_enum<V>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let Self {
            shape,
            span,
            budget,
            ..
        } = self;
        let result = match shape? {
            Shape::Text(text) => visitor.visit_enum(CowStrDeserializer::<ValueDeError>::new(text)),
            Shape::Table(1, entries) => {
                visitor.visit_enum(MapAccessDeserializer::new(MapDeserializer::new(
                    entries
                        .map(move |(key, node)| (KeyDeserializer(key), Self::child(node, budget))),
                )))
            }
            _ => Err(ValueDeError(
                "expected text or a single-entry table for an enum".into(),
                None,
            )),
        };
        result.map_err(|error| error.at(span))
    }

    fn deserialize_str<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let span = self.span;
        match self.shape? {
            Shape::Text(Cow::Borrowed(value)) => visitor.visit_str(value),
            Shape::Text(Cow::Owned(value)) => visitor.visit_string(value),
            Shape::Bool(_)
            | Shape::Signed(_)
            | Shape::Unsigned(_)
            | Shape::Wide(_)
            | Shape::UnsignedWide(_)
            | Shape::Float(_)
                if let Some(text) = self.node.written() =>
            {
                visitor.visit_str(&text)
            }
            _ => Err(ValueDeError::new("expected text").at(span)),
        }
    }

    fn deserialize_string<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_str(visitor)
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char bytes byte_buf
        unit unit_struct seq tuple tuple_struct map struct identifier ignored_any
    }
}
