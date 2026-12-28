//! `--pretty` output of structured documents. Values that belong to one object, such as the
//! fields a predicate compares, make a row of a table with a column per field; matches that
//! have little in common are listed as aligned paths and values.

use std::borrow::Cow;
use std::collections::HashMap;

use crate::cli::fit::{columns, split_leaf};
use crate::cli::layout::{self, GAP, Glyph, beside, glyphs, jq_path, prose};
use crate::cli::pretty::{LineStarts, MOST_ROWS, Pretty};
use crate::cli::search::FormatSearchers;
use crate::cli::style::Ink;
use crate::structured::{Documents, one_line_value};
use crate::structured_predicate::clause_patterns;
use crate::{Match, SearchError, Searcher, StructuredMatch, StructuredMatchKind, StructuredMode};

/// Most fields that a table has columns for.
const MOST_FIELDS: usize = 12;
/// Most columns a field takes in a table before the others have what they need.
const WIDE_FIELD: usize = 48;
/// Fewest columns a field that is cut keeps; with less room there is no table.
const NARROW_FIELD: usize = 14;
/// Fewest columns that listed paths are cut to.
const NARROW_PATH: usize = 20;

/// Searches for each of the values that predicates compare, of which matches have the first.
#[derive(Debug)]
pub struct Fields {
    /// Finds [`clause_patterns`].
    pub searcher: Searcher,
    /// The same for each format, when files are parsed as their extensions say.
    pub formats: Option<FormatSearchers>,
    /// The pattern each belongs to, and the path it compares, without the `$`.
    of: Vec<(usize, String)>,
}

impl Fields {
    /// Prepares to find the values that the predicates among `patterns` compare.
    ///
    /// # Arguments
    ///
    /// * `patterns` - The patterns searched for
    /// * `infers_format` - Whether files are parsed as their extensions say
    /// * `build` - Compiles patterns for one structured mode, or for the one searched with
    ///
    /// # Returns
    ///
    /// `None` if no pattern is a predicate.
    ///
    /// # Errors
    ///
    /// Returns the first compilation error.
    pub fn new(
        patterns: &[String],
        infers_format: bool,
        build: impl Fn(&[String], Option<StructuredMode>) -> Result<Searcher, SearchError>,
    ) -> Result<Option<Self>, SearchError> {
        let (texts, of): (Vec<String>, Vec<_>) = (patterns.iter().enumerate())
            .flat_map(|(index, pattern)| {
                let clauses = clause_patterns(pattern).into_iter();
                clauses.map(move |(text, path)| (text, (index, path)))
            })
            .unzip();
        if texts.is_empty() {
            return Ok(None);
        }
        let formats = infers_format
            .then(|| FormatSearchers::new(|mode| build(&texts, Some(mode))))
            .transpose()?;
        Ok(Some(Self {
            searcher: build(&texts, None)?,
            formats,
            of,
        }))
    }
}

/// A value to show.
#[derive(Debug)]
struct Cell<'t> {
    start: usize,
    /// Its line and column.
    place: (usize, usize),
    /// The path of the object it belongs to.
    object: String,
    /// Its path within that.
    field: String,
    value: Cow<'t, str>,
    kind: StructuredMatchKind,
    pattern: usize,
    /// Which of the values that its pattern compares it is.
    clause: usize,
}

impl Cell<'_> {
    /// Its path as glyphs, all but its last key or index quiet.
    fn path(&self) -> Vec<Glyph> {
        let key = match self.kind {
            StructuredMatchKind::Path => Ink::Match(self.pattern),
            StructuredMatchKind::Value
            | StructuredMatchKind::PathValue
            | StructuredMatchKind::Predicate => Ink::Plain,
        };
        let dot = if self.field.starts_with(['[', '$']) {
            ""
        } else {
            "."
        };
        glyphs(&[
            (Ink::Quiet, &self.object),
            (Ink::Quiet, dot),
            (key, &self.field),
        ])
    }
}

/// A structured document and what was found in it.
#[derive(Debug, Clone, Copy)]
pub struct Found<'a, 't> {
    /// The document.
    pub text: &'t str,
    /// Its format.
    pub mode: StructuredMode,
    /// The matches.
    pub matches: &'a [StructuredMatch<'t>],
    /// What [`Fields`] finds in it, with what they are.
    pub fields: Option<(&'a Fields, &'a [StructuredMatch<'t>])>,
}

impl<'t> Found<'_, 't> {
    /// The values to show, by the objects they belong to, in the order of the document.
    fn records(&self) -> Vec<Vec<Cell<'t>>> {
        let lines = LineStarts::new(self.text);
        let documents = Documents::new(self.text, self.mode);
        let cell = |item: &StructuredMatch<'t>, pattern: usize, compared: Option<(&str, usize)>| {
            let (object, leaf) = match compared {
                Some((field, _)) => item.path.split_at(item.path.len() - field.len()),
                None => split_leaf(&item.path),
            };
            let place = lines.place(item.start);
            let before = &self.text[item.start + 1 - place.1..item.start];
            let indent = before.chars().count();
            Cell {
                start: item.start,
                place,
                object: object.to_owned(),
                field: leaf.strip_prefix('.').unwrap_or(leaf).to_owned(),
                value: one_line_value(self.mode, documents.node_text(item), &item.path, indent),
                kind: item.match_kind,
                pattern,
                clause: compared.map_or(0, |(_, clause)| clause),
            }
        };
        let (fields, compared) = self.fields.map_or((None, &[][..]), |(fields, compared)| {
            (Some(fields), compared)
        });
        let is_compared = |item: &&StructuredMatch| {
            fields.is_some() && item.match_kind == StructuredMatchKind::Predicate
        };
        let mut cells: Vec<Cell> = (self.matches.iter())
            .filter(|item| !is_compared(item))
            .map(|item| cell(item, item.pattern_index, None))
            .collect();
        if let Some(fields) = fields {
            cells.extend(compared.iter().map(|item| {
                let (pattern, field) = &fields.of[item.pattern_index];
                cell(item, *pattern, Some((field, item.pattern_index)))
            }));
        }
        cells.sort_by_key(|cell| (cell.start, cell.pattern));
        // YAML aliases give a value several paths.
        cells.dedup_by(|cell, last| {
            (cell.start, cell.pattern) == (last.start, last.pattern)
                && (&cell.object, &cell.field) == (&last.object, &last.field)
        });

        let mut records: Vec<Vec<Cell>> = Vec::new();
        let mut latest = HashMap::<String, usize>::new();
        for cell in cells {
            // Objects of several JSON documents in one file share their paths.
            let record = latest.get(&cell.object).copied().filter(|&record| {
                let last = records[record].last().map_or(0, |last| last.start);
                self.mode != StructuredMode::Json || stays_inside(&self.text[last..cell.start])
            });
            match record {
                Some(record) => records[record].push(cell),
                None => {
                    latest.insert(cell.object.clone(), records.len());
                    records.push(vec![cell]);
                }
            }
        }
        if fields.is_some() {
            // With a limit on matches, fields of objects past it were found too.
            let kept: Vec<(usize, usize)> = (self.matches.iter())
                .map(|item| (item.start, item.pattern_index))
                .collect();
            let is_kept = |cell: &Cell| kept.binary_search(&(cell.start, cell.pattern)).is_ok();
            records.retain(|record| record.iter().any(is_kept));
        }
        records
    }
}

/// Whether the JSON between two values of an object, which starts with the first, never
/// leaves the object.
fn stays_inside(json: &str) -> bool {
    let (mut depth, mut quoted, mut escaped) = (0_usize, false, false);
    for byte in json.bytes() {
        if quoted {
            quoted = escaped || byte != b'"';
            escaped = !escaped && byte == b'\\';
            continue;
        }
        match byte {
            b'"' => quoted = true,
            b'{' | b'[' => depth += 1,
            b'}' | b']' => match depth.checked_sub(1) {
                Some(outer) => depth = outer,
                None => return false,
            },
            _ => {}
        }
    }
    true
}

/// Whether `value` is a number, which compares by its last digits, if it is not null.
fn is_number(value: &str) -> Option<bool> {
    let is_null = matches!(value, "null" | "~");
    (!is_null).then(|| {
        value.starts_with(|first: char| first.is_ascii_digit() || first == '-')
            && value.parse::<f64>().is_ok()
    })
}

/// Whether some of `values` are numbers and all others null, so that they align at their ends.
fn are_numbers<'v>(values: impl Iterator<Item = &'v str>) -> bool {
    let mut numbers = values.filter_map(is_number).peekable();
    numbers.peek().is_some() && numbers.all(|is_number| is_number)
}

/// A column of a table.
struct Column<'c> {
    field: &'c str,
    /// The look of its name: that of a pattern if the pattern selects the name.
    ink: Ink,
    width: usize,
    /// Its values are numbers, which align at their ends.
    numbers: bool,
}

/// Records as a table.
struct Table<'c> {
    columns: Vec<Column<'c>>,
    /// Columns for the path of each record's object, if any is not `$`.
    object_width: Option<usize>,
}

/// The cell of `record` for `field`.
fn cell_of<'r, 't>(record: &'r [Cell<'t>], field: &str) -> Option<&'r Cell<'t>> {
    record.iter().find(|cell| cell.field == field)
}

/// The fields that `records` share, in the order of their patterns, if enough for a table.
fn shared_fields<'c>(records: &'c [Vec<Cell<'_>>]) -> Option<Vec<&'c str>> {
    let mut fields: Vec<(&str, (usize, usize))> = Vec::new();
    let mut filled = 0;
    for record in records {
        for (index, cell) in record.iter().enumerate() {
            // Items of an array are a list, not fields.
            if cell.field.starts_with('[') && !cell.field.starts_with("[\"") {
                return None;
            }
            let mut before = record[..index].iter();
            if before.any(|other| other.field == cell.field) {
                continue;
            }
            filled += 1;
            let order = (cell.pattern, cell.clause);
            match fields.iter_mut().find(|(field, _)| *field == cell.field) {
                Some((_, first)) => *first = order.min(*first),
                None => fields.push((&cell.field, order)),
            }
        }
        if fields.len() > MOST_FIELDS {
            return None;
        }
    }
    let is_shared = fields.len() > 1 && filled > records.len();
    if !is_shared || 5 * filled < 3 * fields.len() * records.len() {
        return None;
    }
    fields.sort_by_key(|&(_, order)| order);
    Some(fields.into_iter().map(|(field, _)| field).collect())
}

impl Pretty<'_> {
    /// Writes a file's structured matches under a heading.
    pub fn structured(&self, out: &mut Vec<u8>, path: &[u8], found: Found) {
        let records = found.records();
        let first = records.first().map_or((1, 1), |record| record[0].place);
        let count = self.found_in_file(0, found.matches.len());
        self.header(out, path, first, &count);
        let shown = |cell: &Cell| self.shown_place(cell.place);
        let places: Vec<String> = records.iter().flatten().map(shown).collect();
        let margin = Self::margin_width(places.iter());
        match self.lay_out(&records, margin) {
            Some(table) => self.table(out, path, (&records, &table), margin),
            None => self.list(out, path, records, margin),
        }
    }

    fn shown_place(&self, (line, column): (usize, usize)) -> String {
        match (self.numbers, self.columns) {
            (false, false) => String::new(),
            (true, false) => line.to_string(),
            (false, true) => column.to_string(),
            (true, true) => format!("{line}:{column}"),
        }
    }

    /// The columns that text after a number column `margin` wide has, if there is a limit.
    fn columns_after(&self, margin: usize) -> Option<usize> {
        self.room(Self::margin_columns(margin), 1)
            .map(|room| room.columns)
    }

    /// The value of `cell` for `width` columns, or `whole` however many rows that takes.
    fn value(&self, cell: &Cell, width: usize, whole: bool) -> Vec<Glyph> {
        let room = self.width.filter(|_| !whole);
        let room = room.map(|_| self.limit.room(width, MOST_ROWS));
        self.glyphs(&cell.value, &self.value_matches(cell), Ink::Plain, room)
    }

    /// Whether some of `cells` have different values that look the same in `width` columns.
    fn look_alike<'r>(&self, cells: impl Iterator<Item = &'r Cell<'r>>, width: usize) -> bool {
        if self.width.is_none() {
            return false;
        }
        let most = self.limit.room(width, MOST_ROWS).whole;
        let mut whole = HashMap::<String, &str>::new();
        cells
            .filter(|cell| columns(&cell.value) > most)
            .any(|cell| {
                let shown = self.value(cell, width, false);
                let shown = shown.iter().map(|glyph| glyph.character).collect();
                *whole.entry(shown).or_insert(&cell.value) != cell.value
            })
    }

    /// Lays `records` out as a table, if they share enough fields and it has room for them.
    fn lay_out<'c>(&self, records: &'c [Vec<Cell<'_>>], margin: usize) -> Option<Table<'c>> {
        let fields = shared_fields(records)?;
        let room = self.columns_after(margin);
        let objects = records.iter().map(|record| record[0].object.as_str());
        let longest = objects.clone().map(columns).max().unwrap_or(0);
        let most = room.map_or(usize::MAX, |room| (room * 2 / 5).max(NARROW_PATH));
        let has_objects = objects.clone().any(|object| object != "$");
        let mut object_width = has_objects.then_some(longest);
        let mut columns: Vec<Column> = (fields.into_iter())
            .map(|field| {
                let cells = || records.iter().filter_map(|record| cell_of(record, field));
                let pattern = cells().next().map_or(0, |cell| cell.pattern);
                let names = cells()
                    .all(|cell| cell.kind == StructuredMatchKind::Path && cell.pattern == pattern);
                let widths = cells().map(|cell| self::columns(&cell.value));
                Column {
                    field,
                    ink: if names {
                        Ink::Match(pattern)
                    } else {
                        Ink::Quiet
                    },
                    width: widths.max().unwrap_or(0).max(self::columns(field)),
                    numbers: are_numbers(cells().map(|cell| cell.value.as_ref())),
                }
            })
            .collect();
        let Some(room) = room else {
            return Some(Table {
                columns,
                object_width,
            });
        };
        let taken = |columns: &[Column], object_width: Option<usize>| -> usize {
            let widths = columns.iter().map(|column| column.width);
            widths
                .chain(object_width)
                .map(|width| width + GAP)
                .sum::<usize>()
                - GAP
        };
        if records.len() == 1 && taken(&columns, object_width) > room {
            // A lone record's values have more room below each other.
            return None;
        }
        if taken(&columns, object_width) > room {
            object_width = object_width.map(|width| width.min(most));
        }
        while taken(&columns, object_width) > room {
            let widest = columns.iter_mut().max_by_key(|column| column.width)?;
            let least = NARROW_FIELD.max(self::columns(widest.field));
            if widest.width <= least {
                return None;
            }
            widest.width = if widest.width > WIDE_FIELD {
                WIDE_FIELD.max(least)
            } else {
                widest.width - 1
            };
        }
        for column in &columns {
            let cells = || {
                records
                    .iter()
                    .filter_map(|record| cell_of(record, column.field))
            };
            let too_high = |cell: &Cell| {
                let value = self.value(cell, column.width, false);
                layout::Cell::new(value, column.width, prose).height() > MOST_ROWS + 2
            };
            if self.look_alike(cells(), column.width) || cells().any(too_high) {
                return None;
            }
        }
        Some(Table {
            columns,
            object_width,
        })
    }

    fn table(
        &self,
        out: &mut Vec<u8>,
        path: &[u8],
        (records, table): (&[Vec<Cell>], &Table),
        margin: usize,
    ) {
        let links = self.line_links(path);
        let lead = self.lead(margin, None);
        out.extend_from_slice(&lead);
        let names = table.columns.iter().map(|column| {
            layout::Cell::figure(column.ink, column.field, column.width, column.numbers)
        });
        let corner =
            (table.object_width).map(|width| layout::Cell::figure(Ink::Plain, "", width, false));
        beside(
            out,
            self.theme,
            &lead,
            &corner.into_iter().chain(names).collect::<Vec<_>>(),
        );
        for record in records {
            let first = record[0].place;
            let url = links.as_ref().map(|links| links.to_place(first.0, first.1));
            let bar = Some(Ink::Bar(record[0].pattern));
            self.margin(out, margin, &self.shown_place(first), bar, url.as_deref());
            let object = table.object_width.map(|width| {
                let (parents, leaf) = split_leaf(&record[0].object);
                let object = glyphs(&[(Ink::Quiet, parents), (Ink::Plain, leaf)]);
                layout::Cell::new(object, width, jq_path)
            });
            let values = table.columns.iter().map(|column| {
                match cell_of(record, column.field) {
                    Some(cell) => {
                        let value = self.value(cell, column.width, false);
                        layout::Cell::new(value, column.width, prose).aligned(column.numbers)
                    }
                    // Told apart from a value that is empty.
                    None => layout::Cell::figure(Ink::Quiet, "-", column.width, column.numbers),
                }
            });
            beside(
                out,
                self.theme,
                &self.lead(margin, bar),
                &object.into_iter().chain(values).collect::<Vec<_>>(),
            );
        }
    }

    /// Writes each value on a row of its own, after its path.
    fn list(&self, out: &mut Vec<u8>, path: &[u8], records: Vec<Vec<Cell>>, margin: usize) {
        let mut cells: Vec<Cell> = records.into_iter().flatten().collect();
        cells.sort_by_key(|cell| (cell.start, cell.pattern));
        let paths = cells.iter().map(|cell| layout::columns_of(&cell.path()));
        let longest_path = paths.max().unwrap_or(0);
        let values = cells.iter().map(|cell| columns(&cell.value));
        let longest_value = values.max().unwrap_or(0);
        let numbers = are_numbers(cells.iter().map(|cell| cell.value.as_ref()));
        // Values keep what they need, up to a share that leaves room for paths.
        let (path_width, value_width) = match self.columns_after(margin) {
            None => (longest_path, longest_value),
            Some(room) => {
                let value_room = longest_value.min(room * 2 / 5);
                let left = room.saturating_sub(value_room + GAP);
                let path_width = longest_path.min(left.max(NARROW_PATH));
                let left = room.saturating_sub(path_width + GAP).max(NARROW_FIELD);
                (path_width, longest_value.min(left))
            }
        };
        let whole = self.look_alike(cells.iter(), value_width);
        let links = self.line_links(path);
        for cell in &cells {
            let url = links
                .as_ref()
                .map(|links| links.to_place(cell.place.0, cell.place.1));
            let bar = Some(Ink::Bar(cell.pattern));
            self.margin(
                out,
                margin,
                &self.shown_place(cell.place),
                bar,
                url.as_deref(),
            );
            let value = self.value(cell, value_width, whole);
            let cells = [
                layout::Cell::new(cell.path(), path_width, jq_path),
                layout::Cell::new(value, value_width, prose).aligned(numbers),
            ];
            beside(out, self.theme, &self.lead(margin, bar), &cells);
        }
    }

    /// Which parts of a value matched: none if its path did.
    fn value_matches(&self, cell: &Cell) -> Vec<Match> {
        let whole = Match {
            start: 0,
            end: cell.value.len(),
            pattern_index: cell.pattern,
        };
        match (cell.kind, self.values) {
            (StructuredMatchKind::Path, _) => Vec::new(),
            (StructuredMatchKind::Value, Some(values)) => {
                let mut found = values.find(&cell.value);
                found.retain(|found| found.pattern_index == cell.pattern);
                found
            }
            // Predicates and `path=value` patterns select the whole value.
            (
                StructuredMatchKind::Value
                | StructuredMatchKind::PathValue
                | StructuredMatchKind::Predicate,
                _,
            ) => vec![whole],
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::LazyLock;

    use super::*;
    use crate::SearchConfig;
    use crate::cli::links::LinkFormat;
    use crate::cli::pretty::Limit;
    use crate::cli::style::Theme;

    static PLAIN: LazyLock<Theme> = LazyLock::new(Theme::default);
    static LINKS: LazyLock<LinkFormat> = LazyLock::new(LinkFormat::default);

    /// What `--pretty` prints for `patterns` in `text`, without the heading.
    fn shown(mode: StructuredMode, patterns: &[&str], text: &str, width: Option<usize>) -> String {
        let build = |patterns: &[String], _: Option<StructuredMode>| {
            let config = SearchConfig::builder().structured_mode(Some(mode)).build();
            Searcher::new(patterns, config)
        };
        let patterns: Vec<String> = patterns.iter().map(|&pattern| pattern.to_owned()).collect();
        let searcher = build(&patterns, None).expect("the patterns parse");
        let fields = Fields::new(&patterns, false, build).expect("the patterns parse");
        let find = |searcher: &Searcher| searcher.find_structured(text).expect("the text parses");
        let matches = find(&searcher);
        let compared = fields.as_ref().map(|fields| find(&fields.searcher));
        let pretty = Pretty {
            theme: &PLAIN,
            links: &LINKS,
            width,
            limit: Limit::Rows,
            trim: false,
            several: true,
            max_count: None,
            numbers: true,
            columns: false,
            headings: false,
            values: None,
        };
        let mut out = Vec::new();
        pretty.structured(
            &mut out,
            b"d",
            Found {
                text,
                mode,
                matches: &matches,
                fields: fields.as_ref().zip(compared.as_deref()),
            },
        );
        String::from_utf8(out).expect("output is UTF-8")
    }

    #[test]
    fn compared_fields_make_a_table_in_either_order() {
        let log = "{\"level\":\"error\",\"ms\":1922,\"at\":1}\n\
                   {\"level\":\"info\",\"ms\":5}\n\
                   {\"level\":\"error\",\"ms\":20,\"at\":2}\n";

        for (pattern, expected) in [
            (
                "$.level == \"error\" AND $.ms > 10",
                "      level      ms\n  1 \u{258e} \"error\"  1922\n  3 \u{258e} \"error\"    20\n",
            ),
            (
                "$.ms > 10 AND $.level == \"error\"",
                "        ms  level\n  1 \u{258e} 1922  \"error\"\n  3 \u{258e}   20  \"error\"\n",
            ),
        ] {
            assert_eq!(shown(StructuredMode::Json, &[pattern], log, None), expected);
        }
    }

    #[test]
    fn values_of_different_objects_are_listed_in_one_column() {
        let text = "{\n  \"a\": 1,\n  \"b\": {\n    \"long\": \"x\"\n  }\n}";

        assert_eq!(
            shown(StructuredMode::Json, &["$.a", "$.b.long"], text, None),
            "  2 \u{258e} $.a       1\n  4 \u{258e} $.b.long  \"x\"\n"
        );
    }

    #[test]
    fn records_name_their_objects() {
        let text = "jobs:\n- name: x\n  image: a:1\n- name: y\n  image: b:2\n";

        assert_eq!(
            shown(StructuredMode::Yaml, &["$..name", "$..image"], text, None),
            "                 name  image\n  2 \u{258e} $.jobs[0]  x     a:1\n  4 \u{258e} $.jobs[1]  y     b:2\n"
        );
    }

    #[test]
    fn long_paths_wrap_at_their_keys() {
        let text = r#"{"a":{"first_long_key":{"other":{"value":1}},"second_long_key":{"other":{"value":2}}}}"#;

        let listed = shown(StructuredMode::Json, &["$..value"], text, Some(32));

        assert_eq!(
            listed,
            "  1 \u{258e} $.a.first_long_key       1\n    \u{258e}   .other.value\n  1 \u{258e} $.a.second_long_key      2\n    \u{258e}   .other.value\n"
        );
    }

    #[test]
    fn documents_that_share_paths_stay_apart() {
        assert!(stays_inside(r#""}", "b": {"c": 1}, "#));
        assert!(!stays_inside("1}\n{"));
    }
}
