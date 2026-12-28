//! `--report`: tables that sum up a search in place of its matches.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::io::Write;
use std::sync::{Mutex, PoisonError};

use anyhow::{Result, anyhow};

use crate::cli::args::ReportSection;
use crate::cli::fit::columns;
use crate::cli::layout::{
    Cell, GAP, Glyph, beside, by_word, clipped, columns_of, file_path, glyphs, jq_path,
};
use crate::cli::pieces::{Binary, Nuls, Piece};
use crate::cli::pretty::{Limit, Totals, flow, grouped, legend, sentence, shown_pattern};
use crate::cli::search::{FileSearcher, lossy_text};
use crate::cli::style::{Ink, Theme};
use crate::structured::{Documents, LoosePath};
use crate::{StructuredMatch, StructuredMatchKind};

/// Columns of the longest bar in a table.
const BAR_WIDTH: usize = 24;
/// Fewest columns the longest bar takes; where fewer are left, there are none.
const MIN_BAR: usize = 6;
/// Fewest columns that labels wrap to beside their figures.
const MIN_LABEL: usize = 20;
/// Most columns of labels on a terminal unless most are longer, so that figures stay near what
/// they are about.
const MOST_LABEL: usize = 56;
/// Rows that a value wraps to before its middle is left out.
const MOST_ROWS: usize = 4;
/// Patterns that take more columns head theirs with a number, which the legend explains.
const MOST_HEADER: usize = 16;
/// A column of a bar, and half of one.
const BAR: &str = "\u{2501}";
const HALF_BAR: &str = "\u{2578}";

/// What a report says about one file with matches.
#[derive(Debug)]
struct Record {
    path: String,
    /// Lines with a match; none in structured documents, which have values instead.
    lines: usize,
    /// Matches of each pattern.
    counts: Vec<usize>,
    /// The values that matched in structured documents.
    nodes: Vec<Node>,
}

/// A value of a structured document.
#[derive(Debug)]
struct Node {
    path: String,
    /// The length of the document's index in `path`, if there are several documents.
    index_len: usize,
    value: String,
}

impl Record {
    fn matches(&self) -> usize {
        self.counts.iter().sum()
    }
}

/// Files searched and what was found in them, shared by the threads that search.
#[derive(Debug, Default)]
struct Entries {
    files: usize,
    matched: Vec<Record>,
}

/// Collects a search's matches and prints tables of them.
#[derive(Debug)]
pub struct Report<'a> {
    sections: &'a [ReportSection],
    /// Rows per table.
    top: usize,
    /// The patterns as they are shown, after their numbers if those stand for them.
    names: Vec<String>,
    /// What heads the column of each pattern.
    headers: Vec<String>,
    structured: bool,
    /// The look of what is written.
    theme: &'a Theme,
    /// Terminal columns, if stdout is a terminal.
    width: Option<usize>,
    /// How much of long labels is shown on a terminal.
    limit: Limit,
    entries: Mutex<Entries>,
}

/// A row of a table.
#[derive(Debug)]
struct Row {
    label: String,
    /// The look of the label, which marks a pattern as its matches are.
    ink: Ink,
    /// Nothing where a pattern meets itself.
    figures: Vec<Option<usize>>,
}

/// How a table shows its labels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Labels {
    /// Paths of files.
    Files,
    /// Paths in structured documents.
    Nodes,
    /// Patterns.
    Patterns,
    /// Values in structured documents, which can be whole objects.
    Values,
}

/// A table without its look.
#[derive(Debug)]
struct Table {
    title: String,
    /// The heading of each figure, and its look.
    headers: Vec<(String, Ink)>,
    rows: Vec<Row>,
    labels: Labels,
    /// The first figure has a bar.
    has_bars: bool,
    /// Rows that were left out.
    more: usize,
}

impl<'a> Report<'a> {
    /// Prepares a report.
    ///
    /// # Arguments
    ///
    /// * `sections` - Tables to print
    /// * `top` - Most rows per table
    /// * `patterns` - The patterns searched for
    /// * `structured` - Whether they select values in structured documents
    /// * `(theme, width)` - The look of the output, and its columns if it is a terminal
    ///
    /// # Errors
    ///
    /// Returns an error for a section that only structured patterns have, or for one whose
    /// path does not parse.
    pub fn new(
        sections: &'a [ReportSection],
        top: usize,
        patterns: &'a [String],
        structured: bool,
        (theme, width, limit): (&'a Theme, Option<usize>, Limit),
    ) -> Result<Self> {
        for section in sections {
            match section {
                ReportSection::Paths | ReportSection::Values(_) if !structured => {
                    return Err(anyhow!(
                        "the paths and values sections need structured patterns: start one with \
                         $. or $[, or pass --parse"
                    ));
                }
                ReportSection::Values(path) => {
                    values_path(path)?;
                }
                ReportSection::Files
                | ReportSection::Dirs
                | ReportSection::Patterns
                | ReportSection::Compare
                | ReportSection::Cooccur
                | ReportSection::Paths => {}
            }
        }
        let shown: Vec<String> = (patterns.iter())
            .map(|pattern| shown_pattern(pattern).into_owned())
            .collect();
        let crosses = |section: &ReportSection| {
            matches!(section, ReportSection::Compare | ReportSection::Cooccur)
        };
        let numbered = patterns.len() > 1
            && sections.iter().any(crosses)
            && shown.iter().any(|pattern| columns(pattern) > MOST_HEADER);
        let (names, headers) = if numbered {
            let numbers = (1..=shown.len()).map(|number| format!("#{number}"));
            let named = shown.iter().zip(numbers.clone());
            let names = named.map(|(pattern, number)| format!("{number} {pattern}"));
            (names.collect(), numbers.collect())
        } else {
            (shown.clone(), shown)
        };
        Ok(Self {
            sections,
            top,
            names,
            headers,
            structured,
            theme,
            width,
            limit,
            entries: Mutex::default(),
        })
    }

    fn add(&self, record: Option<Record>) {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        entries.files += 1;
        entries.matched.extend(record);
    }

    /// Prints the totals and each section's table.
    ///
    /// # Errors
    ///
    /// Returns the error of a failed write.
    pub fn print(self, out: &mut impl Write) -> Result<()> {
        let Entries { files, mut matched } =
            std::mem::take(&mut *self.entries.lock().unwrap_or_else(PoisonError::into_inner));
        matched.sort_unstable_by(|left, right| {
            (Reverse(left.matches()), &left.path).cmp(&(Reverse(right.matches()), &right.path))
        });
        let totals = Totals {
            matches: matched.iter().map(Record::matches).sum(),
            lines: matched.iter().map(|file| file.lines).sum(),
            matched_files: matched.len(),
            files,
            ..Totals::default()
        };
        let mut text = Vec::new();
        sentence(&mut text, self.theme, self.width, totals.phrases());
        let count = |pattern: usize| matched.iter().map(|file| file.counts[pattern]).sum();
        // A table of all patterns says the same and more.
        let has_table = self.sections.contains(&ReportSection::Patterns);
        if self.names.len() > 1
            && !matched.is_empty()
            && !(has_table && self.names.len() <= self.top)
        {
            legend(&mut text, self.theme, self.width, &self.names, count);
        }
        if !matched.is_empty() {
            for section in self.sections {
                text.push(b'\n');
                self.section(&mut text, section, &matched)?;
            }
        }
        Ok(out.write_all(&text)?)
    }

    fn section(
        &self,
        out: &mut Vec<u8>,
        section: &ReportSection,
        matched: &[Record],
    ) -> Result<()> {
        // Patterns keep the order of the command line everywhere.
        let totals: Vec<usize> = (0..self.names.len())
            .map(|pattern| matched.iter().map(|file| file.counts[pattern]).sum())
            .collect();
        let pattern_row = |pattern: usize, figures| Row {
            label: self.names[pattern].clone(),
            ink: Ink::Match(pattern),
            figures,
        };
        let pattern_headers = || {
            let headers = self.headers.iter().cloned().enumerate();
            headers.map(|(pattern, header)| (header, Ink::Match(pattern)))
        };
        let table = match section {
            ReportSection::Files => {
                let shown = if self.structured { 1 } else { 2 };
                let rows = matched.iter().map(|file| Row {
                    label: file.path.clone(),
                    ink: Ink::Plain,
                    figures: [Some(file.matches()), Some(file.lines)][..shown].to_vec(),
                });
                self.ranked("Files", &["matches", "lines"][..shown], rows, Labels::Files)
            }
            ReportSection::Dirs => {
                let mut dirs = BTreeMap::<&str, (usize, usize)>::new();
                for file in matched {
                    let dir = file.path.rfind('/').map_or("./", |at| &file.path[..=at]);
                    let (matches, files) = dirs.entry(dir).or_default();
                    *matches += file.matches();
                    *files += 1;
                }
                let rows = dirs.into_iter().map(|(dir, (matches, files))| Row {
                    label: dir.to_owned(),
                    ink: Ink::Plain,
                    figures: vec![Some(matches), Some(files)],
                });
                self.ranked("Directories", &["matches", "files"], rows, Labels::Files)
            }
            ReportSection::Patterns => {
                let mut frequent: Vec<usize> = (0..self.names.len()).collect();
                frequent.sort_by_key(|&pattern| Reverse(totals[pattern]));
                let more = frequent.len().saturating_sub(self.top);
                frequent.truncate(self.top);
                frequent.sort_unstable();
                let rows = frequent.into_iter().map(|pattern| {
                    let files = matched.iter().filter(|file| file.counts[pattern] > 0);
                    pattern_row(pattern, vec![Some(totals[pattern]), Some(files.count())])
                });
                Table {
                    title: "Patterns".to_owned(),
                    headers: quiet(&["matches", "files"]),
                    rows: rows.collect(),
                    labels: Labels::Patterns,
                    has_bars: true,
                    more,
                }
            }
            ReportSection::Compare => {
                let rows = matched.iter().take(self.top).map(|file| Row {
                    label: file.path.clone(),
                    ink: Ink::Plain,
                    figures: (std::iter::once(file.matches()).chain(file.counts.iter().copied()))
                        .map(Some)
                        .collect(),
                });
                Table {
                    title: "By pattern".to_owned(),
                    headers: (std::iter::once(("total".to_owned(), Ink::Quiet)))
                        .chain(pattern_headers())
                        .collect(),
                    rows: rows.collect(),
                    labels: Labels::Files,
                    has_bars: false,
                    more: matched.len().saturating_sub(self.top),
                }
            }
            ReportSection::Cooccur => {
                let shares = |one: usize, other: usize| {
                    let both = (matched.iter())
                        .filter(|file| file.counts[one] > 0 && file.counts[other] > 0);
                    both.count()
                };
                let patterns = 0..self.names.len();
                if matched
                    .iter()
                    .all(|file| file.counts.iter().all(|&count| count > 0))
                {
                    let every = match matched.len() {
                        _ if self.names.len() == 1 => {
                            "needs two patterns or more to compare".to_owned()
                        }
                        1 => "every pattern is in the one file with matches".to_owned(),
                        2 => "every pattern is in both files with matches".to_owned(),
                        files => {
                            format!(
                                "every pattern is in each of the {} files with matches",
                                grouped(files)
                            )
                        }
                    };
                    self.remark(out, Ink::Quiet, Some("Shared files "), &every);
                    return Ok(());
                }
                let rows = patterns.clone().map(|pattern| {
                    let shared = patterns
                        .clone()
                        .map(|other| (other != pattern).then(|| shares(pattern, other)));
                    pattern_row(pattern, shared.collect())
                });
                Table {
                    title: "Shared files".to_owned(),
                    headers: pattern_headers().collect(),
                    rows: rows.collect(),
                    labels: Labels::Patterns,
                    has_bars: false,
                    more: 0,
                }
            }
            ReportSection::Paths => {
                let mut counts = BTreeMap::<String, (usize, usize)>::new();
                for file in matched {
                    let mut in_file = BTreeMap::<String, usize>::new();
                    for Node { path, .. } in &file.nodes {
                        *in_file.entry(any_index(path)).or_default() += 1;
                    }
                    for (path, count) in in_file {
                        let (matches, files) = counts.entry(path).or_default();
                        *matches += count;
                        *files += 1;
                    }
                }
                let rows = counts.into_iter().map(|(path, (matches, files))| Row {
                    label: path,
                    ink: Ink::Plain,
                    figures: vec![Some(matches), Some(files)],
                });
                self.ranked("Paths", &["matches", "files"], rows, Labels::Nodes)
            }
            ReportSection::Values(path) => {
                let selected = values_path(path)?;
                let mut counts = BTreeMap::<&str, usize>::new();
                let nodes = matched.iter().flat_map(|file| &file.nodes);
                for node in nodes.filter(|node| selected.names(&node.path, node.index_len)) {
                    *counts.entry(&node.value).or_default() += 1;
                }
                if counts.is_empty() {
                    let hint = if self.sections.contains(&ReportSection::Paths) {
                        ""
                    } else {
                        "; --report=paths lists where they are"
                    };
                    let none = format!("No match is at {path}{hint}");
                    self.remark(out, Ink::Plain, None, &none);
                    return Ok(());
                }
                let rows = counts.into_iter().map(|(value, count)| Row {
                    label: value.to_owned(),
                    ink: Ink::Plain,
                    figures: vec![Some(count)],
                });
                self.ranked(
                    &format!("Values at {path}"),
                    &["matches"],
                    rows,
                    Labels::Values,
                )
            }
        };
        self.table(out, &table);
        Ok(())
    }

    /// A table of the rows with the most matches, their first figure.
    fn ranked(
        &self,
        title: &str,
        headers: &[&str],
        rows: impl Iterator<Item = Row>,
        labels: Labels,
    ) -> Table {
        let mut rows: Vec<Row> = rows.collect();
        rows.sort_by_key(|row| Reverse(row.figures[0]));
        let more = rows.len().saturating_sub(self.top);
        rows.truncate(self.top);
        Table {
            title: title.to_owned(),
            headers: quiet(headers),
            rows,
            labels,
            has_bars: true,
            more,
        }
    }

    /// The labels of `rows` in as many columns as `widths` has for each. Only the longest values
    /// lose their middle, unless different ones would then look the same.
    fn labels(&self, rows: &[Row], labels: Labels, widths: &[usize]) -> Vec<Cell> {
        let breaks = match labels {
            Labels::Files => file_path,
            Labels::Nodes => jq_path,
            Labels::Patterns | Labels::Values => by_word,
        };
        let whole = rows.iter().map(|row| label_glyphs(row, labels));
        let is_terminal = self.width.is_some();
        let most = |width: usize| match labels {
            Labels::Values if is_terminal => self.limit.room(width, MOST_ROWS).whole,
            Labels::Files | Labels::Nodes | Labels::Patterns | Labels::Values => usize::MAX,
        };
        let shown: Vec<Vec<Glyph>> = (whole.clone().zip(widths))
            .map(|(label, &width)| clipped(label, most(width)))
            .collect();
        let mut alike = BTreeMap::<String, &str>::new();
        let looks_alike = shown.iter().zip(rows).any(|(shown, row)| {
            let shown = shown.iter().map(|glyph| glyph.character).collect();
            *alike.entry(shown).or_insert(&row.label) != row.label
        });
        let shown = if looks_alike { whole.collect() } else { shown };
        let cells =
            (shown.into_iter().zip(widths)).map(|(label, &width)| Cell::new(label, width, breaks));
        cells.collect()
    }

    /// Writes `table` under its title, wrapping labels to the terminal or putting figures
    /// below them, and columns that don't fit beside the others below those.
    fn table(&self, out: &mut Vec<u8>, table: &Table) {
        let widths: Vec<usize> = (table.headers.iter().enumerate())
            .map(|(column, (header, _))| {
                let figures = table
                    .rows
                    .iter()
                    .map(|row| shown_figure(row.figures[column]).len());
                figures.max().unwrap_or(0).max(columns(header))
            })
            .collect();
        let lengths: Vec<usize> = (table.rows.iter())
            .map(|row| columns_of(&label_glyphs(row, table.labels)))
            .collect();
        let title_width = columns(&table.title);
        let longest = lengths.iter().copied().fold(title_width, usize::max);
        // Columns that fit beside `before` columns, then those below them.
        let split = |before: usize| {
            let mut blocks = Vec::new();
            let (mut start, mut taken) = (0, before);
            for (column, width) in widths.iter().enumerate() {
                let is_full = self.width.is_some_and(|room| taken + width + GAP > room);
                if is_full && column > start {
                    blocks.push(start..column);
                    (start, taken) = (column, before);
                }
                taken += width + GAP;
            }
            blocks.push(start..widths.len());
            blocks
        };
        let beside_all: usize = widths.iter().map(|width| width + GAP).sum();
        // Most columns of labels beside figures. Those that would take more than two rows there
        // get all of the width instead, with their figures below them.
        let most = self.width.map(|width| {
            let mut sorted = lengths.clone();
            sorted.sort_unstable();
            let usual = sorted.get(sorted.len() / 2).copied().unwrap_or(0);
            (width.saturating_sub(beside_all)).min(MOST_LABEL.max(usual))
        });
        let is_long = |length: usize| {
            most.is_some_and(|most| length > most && (most < MIN_LABEL || length > 2 * most))
        };
        let beside_width = (lengths.iter().copied())
            .filter(|&length| !is_long(length))
            .max()
            .map(|longest| longest.max(title_width).min(most.unwrap_or(usize::MAX)));
        // All figures go below if there is no room beside labels, or none that they need.
        let is_below = self.width.zip(most).is_some_and(|(width, most)| {
            lengths.iter().any(|&length| is_long(length))
                && (beside_width.is_none()
                    || (most < MIN_LABEL
                        && (longest > width / 2 || split(0).len() < split(longest).len())))
        });
        let label_width = match (self.width, most, beside_width) {
            (Some(width), ..) if is_below => width,
            (_, Some(most), Some(beside_width)) if most >= MIN_LABEL => beside_width,
            _ => longest,
        };
        let is_alone = |length: usize| {
            is_below || (is_long(length) && most.is_some_and(|most| most >= MIN_LABEL))
        };
        // Figures below a label are indented by an empty cell and the gap after it.
        let before = if is_below { 0 } else { label_width };
        let blocks = split(before);
        let bars = if table.has_bars && blocks.len() == 1 {
            let room = self
                .width
                .map(|width| width.saturating_sub(before + beside_all + GAP));
            bars(&table.rows, room)
        } else {
            Vec::new()
        };
        let write = |out: &mut Vec<u8>, label: Cell, is_alone: bool, figures: Vec<Cell>| {
            let label = if is_alone {
                beside(out, self.theme, b"", &[label]);
                Cell::figure(Ink::Plain, "", before, false)
            } else {
                label
            };
            let cells: Vec<Cell> = std::iter::once(label).chain(figures).collect();
            beside(out, self.theme, b"", &cells);
        };

        let label_widths = lengths.iter().map(|&length| match self.width {
            Some(width) if is_alone(length) => width,
            _ => label_width,
        });
        let labels = self.labels(&table.rows, table.labels, &label_widths.collect::<Vec<_>>());
        if is_below && blocks.len() > 1 {
            self.list(out, table, labels);
            return;
        }
        for (index, block) in blocks.into_iter().enumerate() {
            let title = if index == 0 {
                Ink::Strong
            } else {
                out.push(b'\n');
                Ink::Quiet
            };
            let title = Cell::figure(title, &table.title, label_width, false);
            let headers = block.clone().map(|column| {
                let (header, ink) = &table.headers[column];
                Cell::figure(*ink, header, widths[column], true)
            });
            write(out, title, is_below, headers.collect());
            for (index, (row, label)) in table.rows.iter().zip(&labels).enumerate() {
                let figures = block.clone().map(|column| {
                    let ink = match row.figures[column] {
                        None | Some(0) => Ink::Quiet,
                        Some(_) => Ink::Plain,
                    };
                    let figure = shown_figure(row.figures[column]);
                    Cell::figure(ink, &figure, widths[column], true)
                });
                let bar = bars
                    .get(index)
                    .map(|bar| Cell::figure(Ink::Quiet, bar, columns(bar), false));
                let is_alone = is_alone(lengths[index]);
                write(out, label.clone(), is_alone, figures.chain(bar).collect());
            }
        }
        self.more(out, table.more);
    }

    /// Writes `table` with each label above its figures, which are named, as its columns don't
    /// fit beside each other.
    fn list(&self, out: &mut Vec<u8>, table: &Table, labels: Vec<Cell>) {
        self.theme.paint(out, Ink::Strong, &table.title);
        out.push(b'\n');
        let width = self.width.map(|width| width.saturating_sub(2 * GAP));
        for (row, label) in table.rows.iter().zip(labels) {
            beside(out, self.theme, b"", &[label]);
            let named = (table.headers.iter().zip(&row.figures))
                .filter(|(_, figure)| figure.is_some())
                .map(|((header, ink), figure)| {
                    let (name, value) = match figure {
                        Some(0) | None => (Ink::Quiet, Ink::Quiet),
                        Some(_) => (*ink, Ink::Plain),
                    };
                    let figure = shown_figure(*figure);
                    let mut entry = Vec::new();
                    self.theme.paint(&mut entry, name, header);
                    entry.extend_from_slice(b"  ");
                    self.theme.paint(&mut entry, value, &figure);
                    (columns(header) + 2 + figure.len(), entry)
                });
            let mut figures = Vec::new();
            flow(&mut figures, width, named, "    ");
            for figures in figures.split_inclusive(|&byte| byte == b'\n') {
                out.extend_from_slice(" ".repeat(2 * GAP).as_bytes());
                out.extend_from_slice(figures);
            }
        }
        self.more(out, table.more);
    }

    /// Says that `more` rows are not shown, if there are any.
    fn more(&self, out: &mut Vec<u8>, more: usize) {
        if more > 0 {
            let more = format!("{} more; --top sets how many show", grouped(more));
            self.remark(out, Ink::Quiet, None, &more);
        }
    }

    /// Writes `text`, which wraps at any space, after its `title`.
    fn remark(&self, out: &mut Vec<u8>, ink: Ink, title: Option<&str>, text: &str) {
        let title = title.map(|title| (Ink::Strong, title.to_owned()));
        let words = text.split(' ').map(|word| (ink, word.to_owned()));
        let words = title.into_iter().chain(words).collect();
        sentence(out, self.theme, self.width, words);
    }
}

/// The label of `row`, in which only the name of a file stands out from its directory.
fn label_glyphs(row: &Row, labels: Labels) -> Vec<Glyph> {
    let name = match labels {
        Labels::Files => row.label.rfind('/').map_or(0, |slash| slash + 1),
        Labels::Nodes | Labels::Patterns | Labels::Values => 0,
    };
    // A directory's path has no name.
    let name = if name == row.label.len() { 0 } else { name };
    let (directory, name) = row.label.split_at(name);
    glyphs(&[(Ink::Quiet, directory), (row.ink, name)])
}

fn shown_figure(figure: Option<usize>) -> String {
    figure.map_or_else(|| "-".to_owned(), grouped)
}

/// Bars for the first figures of `rows` in `room` columns, exact to half a column: an amount
/// too small for that has none. There are no bars at all where they would not compare rows,
/// as all are equal or most too small.
fn bars(rows: &[Row], room: Option<usize>) -> Vec<String> {
    let width = room.map_or(BAR_WIDTH, |room| room.min(BAR_WIDTH));
    let amounts = || {
        rows.iter()
            .filter_map(|row| row.figures[0])
            .filter(|&amount| amount > 0)
    };
    let most = amounts().max().unwrap_or(0);
    let halves = |amount: usize| (4 * width * amount + most) / (2 * most);
    if width < MIN_BAR
        || amounts().all(|amount| amount == most)
        || 2 * amounts().filter(|&amount| halves(amount) < 2).count() > amounts().count()
    {
        return Vec::new();
    }
    let bars = rows.iter().map(|row| {
        let halves = halves(row.figures[0].unwrap_or(0));
        BAR.repeat(halves / 2) + if halves % 2 == 1 { HALF_BAR } else { "" }
    });
    bars.collect()
}

fn quiet(headers: &[&str]) -> Vec<(String, Ink)> {
    let headers = headers.iter();
    headers
        .map(|&header| (header.to_owned(), Ink::Quiet))
        .collect()
}

/// Parses the path of a values section.
fn values_path(path: &str) -> Result<LoosePath> {
    // jq's paths start with a dot instead.
    let rooted = if path.starts_with(['.', '[']) {
        format!("${path}")
    } else {
        path.to_owned()
    };
    LoosePath::new(&rooted, 0, false).map_err(|error| anyhow!("--report=values: {error}"))
}

/// `path` with `[*]` for each index, so that the items of an array count as one path.
fn any_index(path: &str) -> String {
    let mut general = String::with_capacity(path.len());
    let mut rest = path;
    while let Some(open) = rest.find('[') {
        let (before, bracketed) = rest.split_at(open);
        general.push_str(before);
        let digits = bracketed[1..]
            .bytes()
            .take_while(u8::is_ascii_digit)
            .count();
        rest = if digits > 0 && bracketed[1 + digits..].starts_with(']') {
            general.push_str("[*]");
            &bracketed[digits + 2..]
        } else {
            general.push('[');
            &bracketed[1..]
        };
    }
    general.push_str(rest);
    general
}

impl FileSearcher<'_> {
    /// Searches `bytes`, a whole file, for `report`, doing with NUL bytes what `binary` says.
    ///
    /// # Returns
    ///
    /// Whether the file had a match.
    ///
    /// # Errors
    ///
    /// Returns an error if a structured document does not parse; what could be read of it
    /// still counts.
    pub fn search_for_report(
        &self,
        report: &Report,
        path: &[u8],
        bytes: &mut [u8],
        binary: Binary,
    ) -> Result<bool> {
        let mut nuls = Nuls::new(binary);
        nuls.scan(bytes, 0);
        let piece = Piece::new(bytes, (0, 0), 0, nuls.first());
        if piece.nul.is_some() && binary.stops() {
            return Ok(false);
        }
        let text = lossy_text(bytes);
        let mut record = Record {
            path: String::from_utf8_lossy(path).into_owned(),
            lines: 0,
            counts: vec![0; report.names.len()],
            nodes: Vec::new(),
        };
        let mut error = None;
        if self.structured {
            let (found, unread) = self.find_structured(path, &text)?;
            error = unread;
            let mode = self.format_of(path, &text)?;
            let documents = Documents::new(&text, mode);
            for item in &found {
                record.counts[item.pattern_index] += 1;
            }
            // A match of a predicate has the first value it compares, and `compared` has all.
            let compared = self.compared(path, &text).map(|(_, compared)| compared);
            let is_other = |item: &StructuredMatch| {
                compared.is_none() || item.match_kind != StructuredMatchKind::Predicate
            };
            let mut nodes: Vec<&StructuredMatch> =
                found.iter().filter(|item| is_other(item)).collect();
            nodes.extend(compared.iter().flatten());
            let place = |item: &&StructuredMatch| (item.start, item.end);
            nodes.sort_by(|one, other| (place(one), &one.path).cmp(&(place(other), &other.path)));
            if compared.is_some() {
                nodes.dedup_by(|one, other| place(one) == place(other) && one.path == other.path);
            }
            for item in nodes {
                record.nodes.push(Node {
                    index_len: documents.index_len(&item.path),
                    path: item.path.clone(),
                    value: documents.comparable(item).into_owned(),
                });
            }
        } else {
            for line in self.lines_in(&text) {
                record.lines += 1;
                for found in &line.matches {
                    record.counts[found.pattern_index] += 1;
                }
            }
        }
        let matched = record.matches() > 0;
        report.add(matched.then_some(record));
        error.map_or(Ok(matched), Err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(path: &str, lines: usize, counts: &[usize], nodes: &[(&str, &str)]) -> Record {
        Record {
            path: path.to_owned(),
            lines,
            counts: counts.to_vec(),
            nodes: (nodes.iter())
                .map(|(path, value)| Node {
                    path: (*path).to_owned(),
                    index_len: 0,
                    value: (*value).to_owned(),
                })
                .collect(),
        }
    }

    fn print(sections: &[&str], width: Option<usize>, structured: bool) -> String {
        let sections: Vec<ReportSection> = (sections.iter())
            .map(|section| section.parse().expect("the section exists"))
            .collect();
        let patterns = ["ERROR".to_owned(), "WARN".to_owned()];
        let theme = Theme::default();
        let report = Report::new(
            &sections,
            2,
            &patterns,
            structured,
            (&theme, width, Limit::Rows),
        )
        .expect("the sections fit");
        report.add(None);
        let nodes = [("$[0].level", "\"a\""), ("$[12].level", "\"a\"")];
        report.add(Some(record("logs/one.log", 2, &[1, 1], &nodes)));
        report.add(Some(record("logs/two.log", 3, &[4, 0], &[("$.x", "1")])));
        report.add(Some(record("three", 1, &[1, 0], &[])));
        let mut out = Vec::new();
        report.print(&mut out).expect("writes to memory succeed");
        String::from_utf8(out).expect("reports are UTF-8")
    }

    #[test]
    fn tables_rank_and_align_their_rows() {
        let [full, half, sixth] = [24, 12, 4].map(|len| BAR.repeat(len));
        assert_eq!(
            print(&["files", "patterns"], None, false),
            format!(
                "7 matches on 6 lines in 3 of 4 files\n\
             \n\
             Files         matches  lines\n\
             logs/two.log        4      3  {full}\n\
             logs/one.log        2      2  {half}\n\
             1 more; --top sets how many show\n\
             \n\
             Patterns  matches  files\n\
             ERROR           6      3  {full}\n\
             WARN            1      1  {sixth}\n"
            )
        );
    }

    #[test]
    fn patterns_compare_by_file_and_by_shared_files() {
        let report = print(&["compare", "cooccur", "dirs"], None, false);

        assert!(
            report.contains("logs/one.log      2      1     1\n"),
            "{report}"
        );
        assert!(report.contains("WARN              1     -\n"), "{report}");
        assert!(report.contains(&format!(
            "logs/              6      2  {}\n",
            BAR.repeat(24)
        )));
    }

    #[test]
    fn items_of_an_array_share_a_path() {
        let report = print(&["paths", "values=$[*].level", "values=$.none"], None, true);

        assert!(report.contains("$[*].level        2      1  "), "{report}");
        assert!(
            report.contains("\"a\"                         2\n"),
            "{report}"
        );
        assert!(report.contains("No match is at $.none"), "{report}");
        assert_eq!(
            any_index(r#"$.a[3]["[4]x"][5]"#),
            r#"$.a[*]["[4]x"][*]"#.replace("[4]", "[*]")
        );
    }

    #[test]
    fn bars_compare_rows_or_are_left_out() {
        let bars = |amounts: &[usize]| {
            let rows: Vec<Row> = (amounts.iter())
                .map(|&amount| Row {
                    label: String::new(),
                    ink: Ink::Plain,
                    figures: vec![Some(amount)],
                })
                .collect();
            super::bars(&rows, Some(8))
        };

        assert_eq!(
            bars(&[80, 40, 5, 1]),
            [
                "\u{2501}".repeat(8),
                "\u{2501}".repeat(4),
                HALF_BAR.to_owned(),
                String::new()
            ]
        );
        assert!(bars(&[5000, 80, 2, 1]).is_empty());
        assert!(bars(&[3, 3]).is_empty());
        assert!(bars(&[]).is_empty());
    }

    #[test]
    fn long_patterns_are_numbered_and_every_column_shows() {
        let sections = [ReportSection::Compare];
        let theme = Theme::default();
        let patterns: Vec<String> = (["$.latency_ms > 2000", "$.latency_ms > 500", "x"])
            .map(str::to_owned)
            .to_vec();
        let report = Report::new(
            &sections,
            5,
            &patterns,
            false,
            (&theme, Some(28), Limit::Rows),
        )
        .expect("the sections fit");
        report.add(Some(record("one.log", 9, &[1, 2, 6], &[])));
        let mut out = Vec::new();
        report.print(&mut out).expect("writes to memory succeed");
        let text = String::from_utf8(out).expect("reports are UTF-8");

        assert!(text.contains("#1 $.latency_ms > 2000  1"), "{text}");
        for header in ["#1", "#2", "#3", "total"] {
            assert!(text.split_whitespace().any(|word| word == header), "{text}");
        }
        assert!(text.lines().all(|line| columns(line) <= 28), "{text}");
    }

    #[test]
    fn figures_are_named_where_columns_do_not_fit() {
        let report = print(&["compare"], Some(18), false);

        assert!(report.lines().all(|line| columns(line) <= 18), "{report}");
        assert_eq!(report.matches("two.log").count(), 1, "{report}");
        assert!(
            report.contains("two.log\n    total  4\n    ERROR  4\n"),
            "{report}"
        );
    }

    #[test]
    fn narrow_terminals_get_figures_below_labels() {
        let report = print(&["files", "compare", "dirs"], Some(27), false);

        assert!(report.lines().all(|line| columns(line) <= 27), "{report}");
        assert!(
            report
                .contains("By pattern\n  total  ERROR  WARN\nlogs/two.log\n      4      4     0\n"),
            "{report}"
        );
    }

    #[test]
    fn sections_of_values_need_structured_patterns() {
        let theme = Theme::default();
        let sections = [ReportSection::Paths];
        assert!(Report::new(&sections, 1, &[], false, (&theme, None, Limit::Rows)).is_err());
        let sections = [ReportSection::Values("level".to_owned())];
        assert!(Report::new(&sections, 1, &[], true, (&theme, None, Limit::Rows)).is_err());
    }
}
