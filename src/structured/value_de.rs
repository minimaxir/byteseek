use std::{borrow::Cow, fmt};

use serde::Deserializer;
use serde::de::value::{
    CowStrDeserializer, MapAccessDeserializer, MapDeserializer, SeqDeserializer,
};
use serde::de::{IntoDeserializer, Visitor};

/// A value of a parsed document that serde can read.
pub(crate) trait ValueNode<'source>: Copy {
    type List: Iterator<Item = Self>;
    type Table: Iterator<Item = (Cow<'source, str>, Self)>;

    fn shape(self) -> Result<Shape<'source, Self>, ValueDeError>;
    fn span(self) -> (usize, usize);
}

/// What a [`ValueNode`] is, with its children for collections.
#[allow(dead_code)] // YAML supplies null, bytes, and unsigned-wide values.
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
    fn at(mut self, span: (usize, usize)) -> Self {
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

pub(crate) struct ValueDeserializer<'source, N: ValueNode<'source>> {
    shape: Result<Shape<'source, N>, ValueDeError>,
    span: (usize, usize),
}

impl<'source, N: ValueNode<'source>> ValueDeserializer<'source, N> {
    pub(crate) fn new(node: N) -> Self {
        let span = node.span();
        let shape = node.shape().map_err(|error| error.at(span));
        Self { shape, span }
    }
}

impl<'de, N: ValueNode<'de>> IntoDeserializer<'de, ValueDeError> for ValueDeserializer<'de, N> {
    type Deserializer = Self;

    fn into_deserializer(self) -> Self {
        self
    }
}

impl<'de, N: ValueNode<'de>> Deserializer<'de> for ValueDeserializer<'de, N> {
    type Error = ValueDeError;

    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let span = self.span;
        let result = match self.shape? {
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
            Shape::List(iter) => {
                visitor.visit_seq(SeqDeserializer::new(iter.map(ValueDeserializer::new)))
            }
            Shape::Table(_, entries) => {
                visitor.visit_map(MapDeserializer::new(entries.map(|(key, node)| {
                    (CowStrDeserializer::new(key), ValueDeserializer::new(node))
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
            visitor
                .visit_some(ValueDeserializer {
                    shape: self.shape,
                    span,
                })
                .map_err(|error| error.at(span))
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
        let span = self.span;
        let result = match self.shape? {
            Shape::Text(text) => visitor.visit_enum(CowStrDeserializer::<ValueDeError>::new(text)),
            Shape::Table(1, entries) => visitor.visit_enum(MapAccessDeserializer::new(
                MapDeserializer::new(entries.map(|(key, node)| {
                    (CowStrDeserializer::new(key), ValueDeserializer::new(node))
                })),
            )),
            _ => Err(ValueDeError(
                "expected text or a single-entry table for an enum".into(),
                None,
            )),
        };
        result.map_err(|error| error.at(span))
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes byte_buf
        unit unit_struct seq tuple tuple_struct map struct identifier ignored_any
    }
}
