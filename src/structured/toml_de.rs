use std::{borrow::Cow, mem::MaybeUninit};

use serde::de::DeserializeOwned;
use toml_spanner::{Item as TomlItem, Value as TomlValue};

use super::StructuredEngine;
use super::value_de::{Shape, ValueDeError, ValueDeserializer, ValueNode};
use crate::{SearchConfig, SearchError, StructuredMode};

type TomlEntry<'item, 'source> = fn(
    &'item (toml_spanner::Key<'source>, TomlItem<'source>),
) -> (Cow<'source, str>, &'item TomlItem<'source>);

impl<'item, 'source> ValueNode<'source> for &'item TomlItem<'source> {
    type List = std::slice::Iter<'item, TomlItem<'source>>;
    type Table = std::iter::Map<
        std::slice::Iter<'item, (toml_spanner::Key<'source>, TomlItem<'source>)>,
        TomlEntry<'item, 'source>,
    >;

    fn is_collection(self) -> bool {
        matches!(self.value(), TomlValue::Array(_) | TomlValue::Table(_))
    }

    fn shape(self) -> Result<Shape<'source, Self>, ValueDeError> {
        let shape = match self.value() {
            TomlValue::String(text) => Shape::Text(Cow::Borrowed(*text)),
            TomlValue::Integer(integer) => {
                let wide = integer.as_i128();
                if let Some(value) = integer.as_i64() {
                    Shape::Signed(value)
                } else if let Ok(value) = u64::try_from(wide) {
                    Shape::Unsigned(value)
                } else {
                    Shape::Wide(wide)
                }
            }
            TomlValue::Float(value) => Shape::Float(*value),
            TomlValue::Boolean(value) => Shape::Bool(*value),
            TomlValue::DateTime(datetime) => {
                let mut buffer = MaybeUninit::uninit();
                Shape::Text(Cow::Owned(datetime.format(&mut buffer).to_owned()))
            }
            TomlValue::Array(array) => Shape::List(array.iter()),
            TomlValue::Table(table) => Shape::Table(
                table.len(),
                table
                    .entries()
                    .iter()
                    .map(toml_entry as TomlEntry<'item, 'source>),
            ),
        };
        Ok(shape)
    }

    fn span(self) -> (usize, usize) {
        item_span(self)
    }
}

fn toml_entry<'item, 'source>(
    entry: &'item (toml_spanner::Key<'source>, TomlItem<'source>),
) -> (Cow<'source, str>, &'item TomlItem<'source>) {
    (Cow::Borrowed(entry.0.name), &entry.1)
}

fn item_span(item: &TomlItem<'_>) -> (usize, usize) {
    let span = item.span();
    (span.start as usize, span.end as usize)
}

/// Deserializes the matched items of one parsed TOML document.
pub(crate) fn read_values<T>(
    engine: &StructuredEngine,
    text: &str,
    config: SearchConfig,
    limit: usize,
) -> Result<Vec<T>, SearchError>
where
    T: DeserializeOwned,
{
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let arena = toml_spanner::Arena::new();
    let document = toml_spanner::parse(text, &arena)
        .map_err(|error| super::error::toml_parse_error(text, &error))?;
    let items = engine.toml_value_items(document.table().as_item(), text, config, limit)?;
    let mut values = Vec::with_capacity(items.len());
    for item in items {
        let value = T::deserialize(ValueDeserializer::new(item, None)).map_err(|error| {
            let (start, end) = error.span().unwrap_or_else(|| item_span(item));
            SearchError::StructuredParse {
                mode: StructuredMode::Toml,
                message: format!("can't read the value at bytes {start}..{end}: {error}"),
            }
        })?;
        values.push(value);
    }
    Ok(values)
}
