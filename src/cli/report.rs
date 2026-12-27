//! `--report`: tables that sum up a search in place of its matches.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::sync::{Mutex, PoisonError};

use anyhow::{Result, anyhow};

use crate::cli::args::ReportSection;
use crate::cli::pieces::{Binary, Nuls, Piece};
use crate::cli::pretty::{byte_size, columns, cut_end, cut_start, plural};
use crate::cli::search::{FileSearcher, lossy_text, spans_line};
use crate::cli::style::{self, BOLD, Depth, FAINT, Ink, PLAIN};
use crate::structured::LoosePath;

/// Columns of the longest bar in the directory table.
const BAR_WIDTH: usize = 24;
/// Fewest columns the longest bar takes; where fewer are left, there are none.
const MIN_BAR: usize = 6;
/// Columns set aside for each pattern that has a column of its own.
const PATTERN_ROOM: usize = 10;
/// Fewest columns a table's labels are cut to.
const MIN_LABEL: usize = 16;

/// What a report says about one file with matches.
#[derive(Debug)]
struct Record {
    path: String,
    /// Lines with a match; none in structured documents, which have values instead.
    lines: usize,
    /// Matches of each pattern.
    counts: Vec<usize>,
    /// The path and text of each structured match.
    nodes: Vec<(String, String)>,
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
    bytes: u64,
    matched: Vec<Record>,
}

/// Collects a search's matches and prints tables of them.
#[derive(Debug)]
pub struct Report<'a> {
    sections: &'a [ReportSection],
    /// Rows per table.
    top: usize,
    patterns: &'a [String],
    structured: bool,
    /// Color depth of stdout.
    depth: Depth,
    /// Terminal columns, if stdout is a terminal.
    width: Option<usize>,
    entries: Mutex<Entries>,
}

/// A row of a table: its label, its figures, and the length of a bar after them.
type TableRow = (String, Vec<String>, usize);

impl<'a> Report<'a> {
    /// Prepares a report.
    ///
    /// # Arguments
    ///
    /// * `sections` - Tables to print
    /// * `top` - Most rows per table
    /// * `patterns` - The patterns searched for
    /// * `structured` - Whether they select values in structured documents
    /// * `(depth, width)` - Colors of stdout, and its columns if it is a terminal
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
        (depth, width): (Depth, Option<usize>),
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
        Ok(Self {
            sections,
            top,
            patterns,
            structured,
            depth,
            width,
            entries: Mutex::default(),
        })
    }

    fn add(&self, bytes: usize, record: Option<Record>) {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        entries.files += 1;
        entries.bytes += bytes as u64;
        entries.matched.extend(record);
    }

    /// Prints the totals and each section's table.
    ///
    /// # Errors
    ///
    /// Returns the error of a failed write.
    pub fn print(self, out: &mut impl Write) -> Result<()> {
        let Entries {
            files,
            bytes,
            mut matched,
        } = std::mem::take(&mut *self.entries.lock().unwrap_or_else(PoisonError::into_inner));
        matched.sort_unstable_by(|left, right| {
            (Reverse(left.matches()), &left.path).cmp(&(Reverse(right.matches()), &right.path))
        });
        let matches = matched.iter().map(Record::matches).sum();
        let lines = matched.iter().map(|file| file.lines).sum();
        let mut totals = vec![plural(matches, "match", "matches")];
        if !self.structured {
            totals.push(plural(lines, "line", "lines"));
        }
        totals.push(format!(
            "{} of {}",
            matched.len(),
            plural(files, "file", "files")
        ));
        totals.push(byte_size(bytes));
        let mut used = 0;
        for (index, total) in totals.iter().enumerate() {
            let len = columns(total);
            let fits = self.width.is_none_or(|width| used + 3 + len <= width);
            let (separator, before) = match (index, fits) {
                (0, _) => ("", 0),
                (_, true) => (" \u{b7} ", used + 3),
                (_, false) => ("\n", 0),
            };
            write!(out, "{separator}{total}")?;
            used = before + len;
        }
        writeln!(out)?;
        if matched.is_empty() {
            return Ok(());
        }
        for section in self.sections {
            writeln!(out)?;
            self.section(out, section, &matched)?;
        }
        Ok(())
    }

    fn section(
        &self,
        out: &mut impl Write,
        section: &ReportSection,
        matched: &[Record],
    ) -> Result<()> {
        let figures = |figures: &[usize]| figures.iter().map(usize::to_string).collect();
        // Patterns that each have a column leave room for labels and a total.
        let most_columns = (self.width).map_or(usize::MAX, |width| {
            (width.saturating_sub(MIN_LABEL + PATTERN_ROOM) / PATTERN_ROOM).max(1)
        });
        // The patterns that matched, most frequent first.
        let mut patterns: Vec<(usize, usize)> = (0..self.patterns.len())
            .map(|pattern| {
                (
                    pattern,
                    matched.iter().map(|file| file.counts[pattern]).sum(),
                )
            })
            .collect();
        patterns.sort_by_key(|&(_, count)| Reverse(count));
        let matching = patterns.iter().filter(|&&(_, count)| count > 0).count();
        let compared: Vec<usize> = (patterns.iter().take(matching))
            .map(|&(pattern, _)| pattern)
            .take(self.top.min(most_columns))
            .collect();
        let names = |patterns: &[usize]| {
            let names = patterns
                .iter()
                .map(|&pattern| self.patterns[pattern].clone());
            names.collect::<Vec<_>>()
        };
        let ranked = |counts: BTreeMap<String, Vec<usize>>| {
            let mut ranked: Vec<_> = counts.into_iter().collect();
            ranked.sort_by_key(|(_, counts)| Reverse(counts[0]));
            ranked
        };
        let (title, headers, rows): (_, Vec<String>, Vec<TableRow>) = match section {
            ReportSection::Files => {
                let rows = matched.iter().map(|file| {
                    let counts = [file.matches(), file.lines];
                    let shown = if self.structured { 1 } else { 2 };
                    (file.path.clone(), figures(&counts[..shown]), 0)
                });
                let headers: &[_] = if self.structured {
                    &["matches"]
                } else {
                    &["matches", "lines"]
                };
                ("Files", owned(headers), rows.collect())
            }
            ReportSection::Dirs => {
                let mut counts = BTreeMap::new();
                for file in matched {
                    let dir = file.path.rfind('/').map_or("./", |at| &file.path[..=at]);
                    let count: &mut Vec<usize> =
                        counts.entry(dir.to_owned()).or_insert_with(|| vec![0, 0]);
                    count[0] += file.matches();
                    count[1] += 1;
                }
                let counts = ranked(counts);
                let most = counts.first().map_or(1, |(_, counts)| counts[0]);
                let rows = counts.into_iter().map(|(dir, counts)| {
                    let bar = (counts[0] * BAR_WIDTH).div_ceil(most);
                    (dir, figures(&counts), bar)
                });
                ("Directories", owned(&["matches", "files"]), rows.collect())
            }
            ReportSection::Patterns => {
                let rows = patterns.iter().map(|&(pattern, count)| {
                    let files = matched.iter().filter(|file| file.counts[pattern] > 0);
                    let name = self.patterns[pattern].clone();
                    (name, figures(&[count, files.count()]), 0)
                });
                ("Patterns", owned(&["matches", "files"]), rows.collect())
            }
            ReportSection::Compare => {
                let rows = matched.iter().map(|file| {
                    let counts = compared.iter().map(|&pattern| file.counts[pattern]);
                    let counts: Vec<usize> = counts.chain([file.matches()]).collect();
                    (file.path.clone(), figures(&counts), 0)
                });
                let mut headers = names(&compared);
                headers.push("total".to_owned());
                ("Matches of each pattern", headers, rows.collect())
            }
            ReportSection::Cooccur => {
                let rows = compared.iter().map(|&pattern| {
                    let files = |other: usize| {
                        let both = matched
                            .iter()
                            .filter(|file| file.counts[pattern] > 0 && file.counts[other] > 0);
                        both.count()
                    };
                    let counts: Vec<usize> = compared.iter().map(|&other| files(other)).collect();
                    (self.patterns[pattern].clone(), figures(&counts), 0)
                });
                (
                    "Files that patterns share",
                    names(&compared),
                    rows.collect(),
                )
            }
            ReportSection::Paths => {
                let mut counts = BTreeMap::new();
                for file in matched {
                    let mut in_file = BTreeMap::<String, usize>::new();
                    for (path, _) in &file.nodes {
                        *in_file.entry(any_index(path)).or_default() += 1;
                    }
                    for (path, count) in in_file {
                        let total: &mut Vec<usize> =
                            counts.entry(path).or_insert_with(|| vec![0, 0]);
                        total[0] += count;
                        total[1] += 1;
                    }
                }
                let rows = ranked(counts).into_iter();
                let rows = rows.map(|(path, counts)| (path, figures(&counts), 0));
                ("Paths", owned(&["matches", "files"]), rows.collect())
            }
            ReportSection::Values(path) => {
                let selected = values_path(path)?;
                let mut counts = BTreeMap::new();
                let nodes = matched.iter().flat_map(|file| &file.nodes);
                for (_, value) in nodes.filter(|(path, _)| selected.matches(path.as_bytes(), None))
                {
                    let count: &mut Vec<usize> =
                        counts.entry(value.clone()).or_insert_with(|| vec![0]);
                    count[0] += 1;
                }
                let rows = ranked(counts).into_iter();
                let rows = rows.map(|(value, counts)| (value, figures(&counts), 0));
                let rows: Vec<TableRow> = rows.collect();
                if rows.is_empty() {
                    writeln!(
                        out,
                        "No match is at {path}; --report=paths lists where they are"
                    )?;
                    return Ok(());
                }
                let title = format!("Values at {path}");
                self.table(out, (&title, false), &owned(&["matches"]), &rows)?;
                return Ok(());
            }
        };
        let labels_are_paths = matches!(
            section,
            ReportSection::Files | ReportSection::Dirs | ReportSection::Compare
        );
        self.table(out, (title, labels_are_paths), &headers, &rows)?;
        let left_out = matching - compared.len();
        if left_out > 0 && matches!(section, ReportSection::Compare | ReportSection::Cooccur) {
            let more = plural(left_out, "more pattern has", "more patterns have");
            let more = format!("{more} no column\n");
            let mut note = Vec::new();
            style::paint(&mut note, self.depth, FAINT, more.as_bytes());
            out.write_all(&note)?;
        }
        Ok(())
    }

    /// Writes the first rows of a table under its title, cutting labels to the terminal: paths
    /// at their start, since their ends tell them apart.
    fn table(
        &self,
        out: &mut impl Write,
        (title, labels_are_paths): (&str, bool),
        headers: &[String],
        rows: &[TableRow],
    ) -> io::Result<()> {
        let shown = &rows[..rows.len().min(self.top)];
        // Headers may be patterns of any length, which share half of the line.
        let header_room = (self.width).map(|width| (width / 2 / headers.len()).max(6));
        let headers: Vec<_> = headers
            .iter()
            .map(|header| cut_end(header, header_room))
            .collect();
        let widths: Vec<usize> = (headers.iter().enumerate())
            .map(|(column, header)| {
                let figures = shown.iter().map(|(_, figures, _)| figures[column].len());
                figures.max().unwrap_or(0).max(columns(header))
            })
            .collect();
        let bars = shown.iter().any(|&(_, _, bar)| bar > 0);
        let taken: usize = widths.iter().map(|width| width + 2).sum();
        let longest = shown.iter().map(|(label, ..)| columns(label)).max();
        let labels_need = longest.unwrap_or(0).max(columns(title));
        // Bars shrink so that labels are cut last.
        let bar_width = self.width.filter(|_| bars).map_or(BAR_WIDTH, |width| {
            let left = width.saturating_sub(taken + labels_need + 2);
            if left < MIN_BAR {
                0
            } else {
                left.min(BAR_WIDTH)
            }
        });
        let bars_take = if bars && bar_width > 0 {
            bar_width + 2
        } else {
            0
        };
        let room = (self.width).map(|width| width.saturating_sub(taken + bars_take).max(MIN_LABEL));
        let labels: Vec<_> = shown
            .iter()
            .map(|(label, ..)| {
                if labels_are_paths {
                    cut_start(label, room)
                } else {
                    cut_end(label, room)
                }
            })
            .collect();
        let title = &cut_end(title, room);
        let label_width = (labels.iter().map(|label| columns(label)))
            .max()
            .unwrap_or(0)
            .max(columns(title));

        let mut table = Vec::new();
        let mut cell = |ink: Ink, before: usize, text: &str, after: usize| {
            table.extend(std::iter::repeat_n(b' ', before));
            style::paint(&mut table, self.depth, ink, text.as_bytes());
            table.extend(std::iter::repeat_n(b' ', after));
        };
        cell(BOLD, 0, title, label_width - columns(title));
        for (header, width) in headers.iter().zip(&widths) {
            cell(FAINT, 2 + width - columns(header), header, 0);
        }
        cell(PLAIN, 0, "\n", 0);
        for ((_, figures, bar), label) in shown.iter().zip(&labels) {
            cell(PLAIN, 0, label, label_width - columns(label));
            for (figure, width) in figures.iter().zip(&widths) {
                cell(PLAIN, 2 + width - figure.len(), figure, 0);
            }
            let bar = (bar * bar_width).div_ceil(BAR_WIDTH);
            if bar > 0 {
                cell(FAINT, 2, &"\u{2588}".repeat(bar), 0);
            }
            cell(PLAIN, 0, "\n", 0);
        }
        if rows.len() > shown.len() {
            let more = format!(
                "{} more; --top sets how many show\n",
                rows.len() - shown.len()
            );
            cell(FAINT, 0, &more, 0);
        }
        out.write_all(&table)
    }
}

fn owned(headers: &[&str]) -> Vec<String> {
    headers.iter().map(|&header| header.to_owned()).collect()
}

/// Parses the path of a values section.
fn values_path(path: &str) -> Result<LoosePath> {
    LoosePath::new(path, 0, false).map_err(|error| anyhow!("--report=values: {error}"))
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
            counts: vec![0; report.patterns.len()],
            nodes: Vec::new(),
        };
        let mut error = None;
        if self.structured {
            let (found, unread) = self.find_structured(path, &text)?;
            error = unread;
            for item in found {
                record.counts[item.pattern_index] += 1;
                record.nodes.push((item.path, item.node_text.to_owned()));
            }
        } else {
            for line in self.searcher.find_lines(&text) {
                let whole_line = self.selection.whole_line;
                let mut found = (line.matches.iter())
                    .filter(|found| !whole_line || spans_line(found, line.line.len()))
                    .peekable();
                record.lines += usize::from(found.peek().is_some());
                for found in found {
                    record.counts[found.pattern_index] += 1;
                }
            }
        }
        let matched = record.matches() > 0;
        report.add(bytes.len(), matched.then_some(record));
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
                .map(|(path, value)| ((*path).to_owned(), (*value).to_owned()))
                .collect(),
        }
    }

    fn print(sections: &[&str], width: Option<usize>, structured: bool) -> String {
        let sections: Vec<ReportSection> = (sections.iter())
            .map(|section| section.parse().expect("the section exists"))
            .collect();
        let patterns = ["ERROR".to_owned(), "WARN".to_owned()];
        let report = Report::new(&sections, 2, &patterns, structured, (Depth::None, width))
            .expect("the sections fit");
        report.add(1024, None);
        let nodes = [("$[0].level", "\"a\""), ("$[12].level", "\"a\"")];
        report.add(512, Some(record("logs/one.log", 2, &[1, 1], &nodes)));
        report.add(
            512,
            Some(record("logs/two.log", 3, &[4, 0], &[("$.x", "1")])),
        );
        report.add(0, Some(record("three", 1, &[1, 0], &[])));
        let mut out = Vec::new();
        report.print(&mut out).expect("writes to memory succeed");
        String::from_utf8(out).expect("reports are UTF-8")
    }

    #[test]
    fn tables_rank_and_align_their_rows() {
        assert_eq!(
            print(&["files", "patterns"], None, false),
            "7 matches \u{b7} 6 lines \u{b7} 3 of 4 files \u{b7} 2.0 KB\n\
             \n\
             Files         matches  lines\n\
             logs/two.log        4      3\n\
             logs/one.log        2      2\n\
             1 more; --top sets how many show\n\
             \n\
             Patterns  matches  files\n\
             ERROR           6      3\n\
             WARN            1      1\n"
        );
    }

    #[test]
    fn patterns_compare_by_file_and_by_shared_files() {
        let report = print(&["compare", "cooccur", "dirs"], None, false);

        assert!(
            report.contains("logs/one.log                 1     1      2\n"),
            "{report}"
        );
        assert!(
            report.contains("WARN                           1     1\n"),
            "{report}"
        );
        assert!(report.contains(&format!(
            "logs/              6      2  {}\n",
            "\u{2588}".repeat(24)
        )));
    }

    #[test]
    fn items_of_an_array_share_a_path() {
        let report = print(&["paths", "values=$[*].level", "values=$.none"], None, true);

        assert!(report.contains("$[*].level        2      1\n"), "{report}");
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
    fn narrow_terminals_get_cut_labels() {
        let report = print(&["files", "compare", "dirs"], Some(32), false);

        assert!(report.lines().all(|line| columns(line) <= 32), "{report}");
        assert!(report.contains("\u{2026}"), "{report}");
    }

    #[test]
    fn sections_of_values_need_structured_patterns() {
        let sections = [ReportSection::Paths];
        assert!(Report::new(&sections, 1, &[], false, (Depth::None, None)).is_err());
        let sections = [ReportSection::Values("level".to_owned())];
        assert!(Report::new(&sections, 1, &[], true, (Depth::None, None)).is_err());
    }
}
