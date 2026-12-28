//! Output with more detail than lines: JSON, one line per match, replaced matches, offsets,
//! limited or trimmed lines, totals, and matches that span lines. Files are searched whole.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::io::{self, Write};
use std::ops::Range;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use memchr::memchr_iter;
use regex_automata::util::interpolate;
use smallvec::SmallVec;

use crate::cli::args::{DetailArgs, Mode};
use crate::cli::pieces::{Binary, Nuls, Piece};
use crate::cli::pretty::Line;
use crate::cli::printer::{COLUMN_COLOR, LINE_NUMBER_COLOR, PATH_COLOR};
use crate::cli::search::{FileSearcher, aligned_matches, lossy_text};
use crate::matcher::terminated_line_content_end;
use crate::regex::{Reach, RegexEngine};
use crate::{Match, SearchConfig};

/// Totals of the files searched.
#[derive(Debug, Default, Clone, Copy)]
struct Totals {
    elapsed: Duration,
    searches: usize,
    searches_with_match: usize,
    bytes_searched: usize,
    bytes_printed: usize,
    matched_lines: usize,
    matches: usize,
}

impl Totals {
    fn add(&mut self, file: &Self) {
        self.elapsed += file.elapsed;
        self.searches += file.searches;
        self.searches_with_match += file.searches_with_match;
        self.bytes_searched += file.bytes_searched;
        self.bytes_printed += file.bytes_printed;
        self.matched_lines += file.matched_lines;
        self.matches += file.matches;
    }
}

/// How detailed output is found and written.
#[derive(Debug)]
pub struct Detail<'a> {
    args: &'a DetailArgs,
    /// Finds matches and their capture groups; `None` for fuzzy matches and boolean queries,
    /// which the files' own searcher finds.
    regex: Option<RegexEngine>,
    /// Finds the matches of each pattern alone, which may overlap; empty if `regex` does.
    each: Vec<RegexEngine>,
    totals: Mutex<Totals>,
}

/// Whole lines that matches touch, or a line without one that inverting selects.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Block {
    lines: Range<usize>,
    matches: Vec<Match>,
}

/// The text of one file and where its lines start.
struct Document<'t> {
    path: &'t [u8],
    text: &'t [u8],
    starts: Vec<usize>,
}

impl<'t> Document<'t> {
    fn new(path: &'t [u8], text: &'t [u8]) -> Self {
        let starts = std::iter::once(0)
            .chain(memchr_iter(b'\n', text).map(|at| at + 1))
            .filter(|&start| start < text.len())
            .collect();
        Self { path, text, starts }
    }

    /// The bytes that `lines` span, with their line ends.
    fn span(&self, lines: &Range<usize>) -> Range<usize> {
        let end = self.starts.get(lines.end).copied();
        self.starts[lines.start]..end.unwrap_or(self.text.len())
    }

    /// Groups `matches`, in order, by the lines they touch. An empty match past the last line
    /// touches none.
    fn blocks(&self, matches: Vec<Match>) -> Vec<Block> {
        let line_of = |at: usize| self.starts.partition_point(|&start| start <= at) - 1;
        let mut blocks: Vec<Block> = Vec::new();
        for found in matches {
            if self.text.is_empty()
                || (found.start == self.text.len() && self.text.ends_with(b"\n"))
            {
                continue;
            }
            let first = line_of(found.start);
            let end = line_of(found.start.max(found.end.saturating_sub(1))) + 1;
            match blocks.last_mut().filter(|block| block.lines.end > first) {
                Some(block) => {
                    block.lines.end = block.lines.end.max(end);
                    block.matches.push(found);
                }
                None => blocks.push(Block {
                    lines: first..end,
                    matches: vec![found],
                }),
            }
        }
        blocks
    }

    /// The lines outside `blocks`, each alone.
    fn others(&self, blocks: &[Block]) -> Vec<Block> {
        let mut next = 0;
        let mut others = Vec::new();
        let ends = std::iter::once(self.starts.len()..self.starts.len());
        for lines in blocks.iter().map(|block| block.lines.clone()).chain(ends) {
            others.extend((next..lines.start).map(|line| Block {
                lines: line..line + 1,
                matches: Vec::new(),
            }));
            next = lines.end;
        }
        others
    }
}

/// The parts of a line's prefix after the path.
#[derive(Clone, Copy)]
struct Place {
    line: usize,
    column: Option<usize>,
    offset: usize,
}

/// `bytes` as ripgrep writes them in JSON: text, or base64 when they aren't UTF-8.
fn json_data(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => format!("{{\"text\":{}}}", serde_json::Value::from(text)),
        Err(_) => format!("{{\"bytes\":\"{}\"}}", base64(bytes)),
    }
}

fn base64(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut encoded = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let group = (0..3).fold(0_usize, |group, index| {
            group << 8 | usize::from(chunk.get(index).copied().unwrap_or(0))
        });
        for index in 0..4 {
            encoded.push(if index <= chunk.len() {
                char::from(DIGITS[group >> (18 - 6 * index) & 63])
            } else {
                '='
            });
        }
    }
    encoded
}

/// A duration as ripgrep writes it in JSON.
fn json_duration(elapsed: Duration) -> serde_json::Value {
    serde_json::json!({
        "secs": elapsed.as_secs(),
        "nanos": elapsed.subsec_nanos(),
        "human": format!("{:.6}s", elapsed.as_secs_f64()),
    })
}

impl<'a> Detail<'a> {
    /// Prepares the output that `args` asks for.
    ///
    /// # Arguments
    ///
    /// * `args` - The flags for detailed output
    /// * `expressions` - The patterns as regular expressions, unless only the files' searcher
    ///   can find their matches
    /// * `(config, overlaps)` - How case and word boundaries apply to the expressions, and
    ///   whether matches of several may overlap
    ///
    /// # Errors
    ///
    /// Returns an error if an expression is invalid.
    pub fn new(
        args: &'a DetailArgs,
        expressions: Option<Vec<String>>,
        (config, overlaps): (SearchConfig, bool),
    ) -> Result<Self> {
        let reach = if args.multiline {
            Reach::Text {
                dot_matches_line_ends: args.multiline_dotall,
            }
        } else {
            Reach::Line
        };
        let patterns: Option<Vec<_>> = expressions
            .map(|expressions| expressions.into_iter().map(String::into_bytes).collect());
        let compile =
            |patterns: &[_]| RegexEngine::new(patterns, config, reach).context("invalid pattern");
        let regex = patterns.as_deref().map(compile).transpose()?;
        // Text can only be replaced once.
        let each = patterns.filter(|_| overlaps && args.replace.is_none());
        let each = each
            .iter()
            .flat_map(|patterns| patterns.chunks(1))
            .map(compile);
        Ok(Self {
            args,
            regex,
            each: each.collect::<Result<_>>()?,
            totals: Mutex::default(),
        })
    }

    /// Writes the totals of a search that began at `started`, if they were asked for.
    ///
    /// # Errors
    ///
    /// Returns the error of a failed write.
    pub fn write_totals(&self, out: &mut impl Write, started: Instant) -> io::Result<()> {
        let totals = *self.totals.lock().unwrap_or_else(PoisonError::into_inner);
        let elapsed = started.elapsed();
        if self.args.json {
            let summary = serde_json::json!({
                "type": "summary",
                "data": {
                    "elapsed_total": json_duration(elapsed),
                    "stats": {
                        "elapsed": json_duration(totals.elapsed),
                        "searches": totals.searches,
                        "searches_with_match": totals.searches_with_match,
                        "bytes_searched": totals.bytes_searched,
                        "bytes_printed": totals.bytes_printed,
                        "matched_lines": totals.matched_lines,
                        "matches": totals.matches,
                    },
                },
            });
            return writeln!(out, "{summary}");
        }
        if !self.args.stats {
            return Ok(());
        }
        write!(
            out,
            "\n{} matches\n{} matched lines\n{} files contained matches\n{} files searched\n\
             {} bytes printed\n{} bytes searched\n{:.6} seconds spent searching\n\
             {:.6} seconds total\n",
            totals.matches,
            totals.matched_lines,
            totals.searches_with_match,
            totals.searches,
            totals.bytes_printed,
            totals.bytes_searched,
            totals.elapsed.as_secs_f64(),
            elapsed.as_secs_f64(),
        )
    }

    /// The text that replaces `found` in `document`.
    fn replacement(&self, document: &Document, found: &Match, template: &str) -> Vec<u8> {
        let (text, template) = (document.text, template.as_bytes());
        let mut replaced = Vec::new();
        match &self.regex {
            Some(regex) => {
                let end = if self.args.multiline {
                    text.len()
                } else {
                    let line = document
                        .starts
                        .partition_point(|&start| start <= found.start)
                        - 1;
                    let span = document.span(&(line..line + 1));
                    let line_end = span.end - usize::from(text[..span.end].ends_with(b"\n"));
                    terminated_line_content_end(text, span.start, line_end)
                };
                regex.expand(text, (found.start, end), template, &mut replaced);
            }
            // Only the whole match, `$0`, has a name.
            None => interpolate::bytes(
                template,
                |group, out| {
                    if group == 0 {
                        out.extend_from_slice(&text[found.start..found.end]);
                    }
                },
                |_| None,
                &mut replaced,
            ),
        }
        replaced
    }
}

/// Writes one file's blocks and the context around them.
struct Writer<'w> {
    files: &'w FileSearcher<'w>,
    detail: &'w Detail<'w>,
    document: &'w Document<'w>,
    out: &'w mut Vec<u8>,
    /// Lines for `--pretty` to lay out, which are kept in place of writing them.
    kept: Vec<KeptLine>,
}

/// A line to lay out.
struct KeptLine {
    place: Place,
    text: String,
    matches: Vec<Match>,
    selected: bool,
    /// How many of `matches` start on a line before it.
    carried: usize,
}

impl Writer<'_> {
    /// Writes `selected` blocks with their context. Blocks in `all` that context reaches print
    /// as selected.
    fn blocks(&mut self, selected: &[Block], all: &[Block]) {
        let lines = self.document.starts.len();
        let passthru = self.detail.args.passthru;
        let (before, after) = if passthru {
            (usize::MAX, usize::MAX)
        } else {
            self.files.context
        };
        // One past the last line written, and one past the last line of context owed.
        let mut written = 0;
        let mut owed = if passthru { lines } else { 0 };
        for (index, block) in selected.iter().enumerate() {
            self.context(written..owed.min(block.lines.start), all);
            written = written.max(owed.min(block.lines.start));
            let from = block.lines.start.saturating_sub(before).max(written);
            if index > 0 && from > written && (before, after) != (0, 0) {
                self.context_break();
            }
            self.context(from..block.lines.start, all);
            self.block(block);
            written = block.lines.end;
            owed = written.saturating_add(after);
        }
        self.context(written..owed.min(lines), all);
    }

    fn context_break(&mut self) {
        if !self.detail.args.json
            && self.files.pretty.is_none()
            && let Some(text) = self.detail.args.context_break()
        {
            self.out.extend_from_slice(text.as_bytes());
            self.out.push(b'\n');
        }
    }

    /// Writes context `lines`.
    fn context(&mut self, lines: Range<usize>, all: &[Block]) {
        for line in lines {
            // `--pretty` says how many matches `-m` stops at, which these are past.
            if self.files.pretty.is_none()
                && let Ok(at) = all.binary_search_by_key(&line, |block| block.lines.start)
            {
                self.block(&all[at]);
                continue;
            }
            let span = self.document.span(&(line..line + 1));
            if self.detail.args.json {
                self.json_event("context", line, &span, &[]);
                continue;
            }
            let place = Place {
                line,
                column: None,
                offset: span.start,
            };
            self.put(place, &self.document.text[span], &[], false);
        }
    }

    /// Writes a selected block.
    fn block(&mut self, block: &Block) {
        let args = self.detail.args;
        let span = self.document.span(&block.lines);
        if args.json {
            return self.json_event("match", block.lines.start, &span, &block.matches);
        }
        // The block's text and matches in it, after any replacement.
        let (text, matches) = match &args.replace {
            Some(template) => self.replaced(block, &span, template),
            None => {
                let matches = block.matches.iter().map(|found| Match {
                    start: found.start - span.start,
                    end: found.end - span.start,
                    pattern_index: found.pattern_index,
                });
                let document = self.document;
                let text = Cow::Borrowed(&document.text[span.clone()]);
                (text, matches.collect::<Vec<_>>())
            }
        };
        if text.is_empty() {
            return;
        }
        let lines = Document::new(self.document.path, &text);
        let line_of = |at: usize| {
            let line = lines.starts.partition_point(|&start| start <= at).max(1) - 1;
            (line, lines.span(&(line..line + 1)))
        };
        let first = block.lines.start;

        if self.files.mode == Mode::OnlyMatching && !matches.is_empty() {
            for found in &matches {
                let (line, own) = line_of(found.start);
                let place = Place {
                    line: first + line,
                    column: Some(found.start - own.start + 1),
                    offset: span.start + found.start,
                };
                let whole = Match { start: 0, ..*found };
                // A match over several lines prints as one line for each.
                for (index, part) in text[found.start..found.end]
                    .split(|&byte| byte == b'\n')
                    .enumerate()
                    .filter(|(index, part)| *index == 0 || !part.is_empty())
                {
                    let line = place.line + index;
                    let end = part.len();
                    self.put(
                        Place { line, ..place },
                        part,
                        &[Match { end, ..whole }],
                        true,
                    );
                    self.carry(usize::from(index > 0));
                }
            }
        } else if args.vimgrep && !matches.is_empty() {
            for found in &matches {
                let (line, own) = line_of(found.start);
                let place = Place {
                    line: first + line,
                    column: Some(found.start - own.start + 1),
                    offset: span.start + found.start,
                };
                self.put(place, &text[own.clone()], &within(&matches, &own), true);
            }
        } else {
            let column = matches.first().map(|found| found.start + 1);
            for (line, &start) in lines.starts.iter().enumerate() {
                let own = lines.span(&(line..line + 1));
                let place = Place {
                    line: first + line,
                    column,
                    offset: span.start + start,
                };
                self.put(place, &text[own.clone()], &within(&matches, &own), true);
                let carried = matches.iter().take_while(|found| found.start < own.start);
                self.carry(carried.filter(|found| found.end >= own.start).count());
            }
        }
    }

    /// The text of `block`, which spans `span`, with its matches replaced as `template` says,
    /// and where the replacements are. The matches must not overlap.
    fn replaced(
        &self,
        block: &Block,
        span: &Range<usize>,
        template: &str,
    ) -> (Cow<'static, [u8]>, Vec<Match>) {
        let mut text = Vec::with_capacity(span.len());
        let mut matches = Vec::with_capacity(block.matches.len());
        let mut copied = span.start;
        for found in &block.matches {
            text.extend_from_slice(&self.document.text[copied..found.start]);
            let start = text.len();
            text.append(&mut self.detail.replacement(self.document, found, template));
            copied = found.end;
            matches.push(Match {
                start,
                end: text.len(),
                pattern_index: found.pattern_index,
            });
        }
        text.extend_from_slice(&self.document.text[copied..span.end]);
        // A last line without a line end is still a line if nothing is left of it.
        let has_end = self.document.text[span.clone()].ends_with(b"\n");
        if text.is_empty() && block.lines.len() == 1 && !has_end {
            text.push(b'\n');
        }
        (Cow::Owned(text), matches)
    }

    /// Tells the line kept last how many of its matches start before it.
    fn carry(&mut self, carried: usize) {
        if let Some(line) = self.kept.last_mut() {
            line.carried = carried.min(line.matches.len());
        }
    }

    /// Writes a line, given what comes before it, or keeps it for `--pretty`.
    fn put(&mut self, place: Place, line: &[u8], matches: &[Match], selected: bool) {
        if self.files.pretty.is_none() {
            self.prefix(place, selected);
            return self.line(line, matches, selected);
        }
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let text = lossy_text(line).into_owned();
        // Matches may reach over the line's end.
        let end_within = |found: &Match| Match {
            end: found.end.min(line.len()),
            ..*found
        };
        let matches: Vec<Match> = matches.iter().map(end_within).collect();
        // Offsets no longer fit text that had bytes replaced.
        let matches = if text.as_bytes() == line {
            matches
        } else {
            Vec::new()
        };
        self.kept.push(KeptLine {
            place,
            text,
            matches,
            selected,
            carried: 0,
        });
    }

    /// Writes what comes before a line's text.
    fn prefix(&mut self, place: Place, selected: bool) {
        let (printer, args) = (self.files.printer, self.detail.args);
        let separator = if selected {
            args.field_match_separator.as_deref().unwrap_or(":")
        } else {
            args.field_context_separator.as_deref().unwrap_or("-")
        };
        if printer.with_filename && !printer.heading {
            printer.colored(self.out, PATH_COLOR, self.document.path);
            if printer.null {
                self.out.push(b'\0');
            } else {
                self.out.extend_from_slice(separator.as_bytes());
            }
        }
        for (color, number) in [
            (
                LINE_NUMBER_COLOR,
                printer.line_number.then_some(place.line + 1),
            ),
            (COLUMN_COLOR, place.column.filter(|_| printer.column)),
            (COLUMN_COLOR, args.byte_offset.then_some(place.offset)),
        ] {
            if let Some(number) = number {
                printer.colored(self.out, color, number.to_string().as_bytes());
                self.out.extend_from_slice(separator.as_bytes());
            }
        }
    }

    /// Writes a line's text, with the line end it may have, highlighting `matches` in it.
    fn line(&mut self, line: &[u8], matches: &[Match], selected: bool) {
        let (printer, args) = (self.files.printer, self.detail.args);
        // ripgrep's limit counts the line feed.
        let (written_len, mut line) = (line.len(), line.strip_suffix(b"\n").unwrap_or(line));
        let trimmed = if args.trim {
            line.len() - line.trim_ascii_start().len()
        } else {
            0
        };
        line = &line[trimmed..];
        let limit = args
            .line_limit()
            .filter(|&limit| written_len - trimmed > limit);
        // ripgrep only counts the matches of lines whose output needs them.
        let counts = printer.color
            || printer.column
            || args.vimgrep
            || args.stats
            || args.replace.is_some()
            || self.files.mode == Mode::OnlyMatching;
        let counted = if counts { matches.len() } else { 0 };
        let shown = match limit {
            None => line.len(),
            Some(limit) if args.max_columns_preview => String::from_utf8_lossy(line)
                .char_indices()
                .nth(limit)
                .map_or(line.len(), |(end, _)| end),
            Some(_) => {
                let message = match counted {
                    _ if !selected => "[Omitted long context line]".to_owned(),
                    0 => "[Omitted long matching line]".to_owned(),
                    _ if self.files.mode == Mode::OnlyMatching => {
                        "[Omitted long matching line]".to_owned()
                    }
                    count => format!("[Omitted long line with {count} matches]"),
                };
                self.out.extend_from_slice(message.as_bytes());
                self.out.push(b'\n');
                return;
            }
        };
        let visible = matches.iter().map(|found| Match {
            start: found.start.saturating_sub(trimmed),
            end: found.end.saturating_sub(trimmed),
            pattern_index: found.pattern_index,
        });
        let visible: SmallVec<[Match; 4]> = visible.filter(|found| found.start < shown).collect();
        printer.highlighted(self.out, &line[..shown], &visible);
        if limit.is_some() {
            let more = (matches.iter())
                .filter(|found| found.start.saturating_sub(trimmed) >= shown)
                .count();
            let message = match (counted, more) {
                (0, _) => " [... omitted end of long line]".to_owned(),
                (_, 1) => " [... 1 more match]".to_owned(),
                (_, more) => format!(" [... {more} more matches]"),
            };
            self.out.extend_from_slice(message.as_bytes());
        }
        self.out.push(b'\n');
    }

    /// Writes a `match` or `context` message for the lines at `span`, the first of them
    /// `line`.
    fn json_event(&mut self, kind: &str, line: usize, span: &Range<usize>, matches: &[Match]) {
        let text = self.document.text;
        let mut event = format!(
            "{{\"type\":\"{kind}\",\"data\":{{\"path\":{},\"lines\":{},\"line_number\":{},\
             \"absolute_offset\":{},\"submatches\":[",
            json_data(self.document.path),
            json_data(&text[span.clone()]),
            line + 1,
            span.start,
        );
        for (index, found) in matches.iter().enumerate() {
            let comma = if index > 0 { "," } else { "" };
            let replacement = self.detail.args.replace.as_ref().map(|template| {
                let replaced = self.detail.replacement(self.document, found, template);
                format!("\"replacement\":{},", json_data(&replaced))
            });
            let _ = write!(
                event,
                "{comma}{{\"match\":{},{}\"start\":{},\"end\":{}}}",
                json_data(&text[found.start..found.end]),
                replacement.unwrap_or_default(),
                found.start - span.start,
                found.end - span.start,
            );
        }
        event.push_str("]}}\n");
        self.out.extend_from_slice(event.as_bytes());
    }
}

/// The parts of `matches` within the line at `own`, as offsets into it.
fn within(matches: &[Match], own: &Range<usize>) -> Vec<Match> {
    matches
        .iter()
        .filter(|found| found.start < own.end && found.end >= own.start)
        .map(|found| Match {
            start: found.start.max(own.start) - own.start,
            end: found.end.min(own.end) - own.start,
            pattern_index: found.pattern_index,
        })
        .collect()
}

impl KeptLine {
    /// The line as `--pretty` takes it, with the offset that `args` may ask for.
    fn shown(args: &DetailArgs) -> impl Fn(&Self) -> Line<'_> + '_ {
        |line| Line {
            column: line.place.column,
            offset: args.byte_offset.then_some(line.place.offset),
            selected: line.selected,
            carried: line.carried,
            ..Line::selected(line.place.line + 1, &line.text, &line.matches)
        }
    }
}

impl FileSearcher<'_> {
    /// The matches in `text` in order, by the lines they touch.
    fn detailed_blocks(&self, detail: &Detail, document: &Document) -> Vec<Block> {
        let text = document.text;
        let every = |detail: &Detail| {
            let engines = detail.each.iter().enumerate();
            let mut every: Vec<Match> = engines
                .flat_map(|(pattern_index, regex)| {
                    let found = if detail.args.multiline {
                        regex.search_text(text)
                    } else {
                        regex.search(text, usize::MAX)
                    };
                    found.into_iter().map(move |found| Match {
                        pattern_index,
                        ..found
                    })
                })
                .collect();
            every.sort_unstable_by_key(|found| (found.start, found.end, found.pattern_index));
            every
        };
        let matches = match &detail.regex {
            Some(_) if !detail.each.is_empty() => every(detail),
            Some(regex) if detail.args.multiline => regex.search_text(text),
            Some(regex) => regex.search(text, usize::MAX),
            None => {
                let searched = lossy_text(text);
                let mut found = Vec::new();
                for line in self.lines_in(&searched) {
                    let own = document.span(&(line.line_number - 1..line.line_number));
                    let raw = &text[own.clone()];
                    let raw = raw.strip_suffix(b"\n").unwrap_or(raw);
                    let matches = aligned_matches(line.line.as_bytes(), raw, &line.matches);
                    found.extend(matches.iter().map(|found| Match {
                        start: own.start + found.start,
                        end: own.start + found.end,
                        pattern_index: found.pattern_index,
                    }));
                }
                found
            }
        };
        document.blocks(matches)
    }

    /// Searches `bytes`, a whole file, for detailed output, appending it to `out`, doing with
    /// NUL bytes what `binary` says.
    ///
    /// # Returns
    ///
    /// Whether the file counts as a success for the exit status, then whether lines were
    /// written under a `--pretty` heading.
    pub fn search_detailed(
        &self,
        detail: &Detail,
        path: &[u8],
        bytes: &mut [u8],
        binary: Binary,
        out: &mut Vec<u8>,
    ) -> (bool, bool) {
        let started = Instant::now();
        let mut nuls = Nuls::new(binary);
        nuls.scan(bytes, 0);
        let piece = Piece::new(bytes, (0, 0), 0, nuls.first().filter(|_| binary.stops()));
        let document = Document::new(path, piece.bytes);
        let matching = self.detailed_blocks(detail, &document);
        let all = if self.selection.invert {
            document.others(&matching)
        } else {
            matching
        };
        let most = self.selection.max_count.unwrap_or(usize::MAX);
        let selected = &all[..most.min(all.len())];
        let matches: usize = selected.iter().map(|block| block.matches.len()).sum();
        let matched_lines: usize = selected.iter().map(|block| block.lines.len()).sum();
        let printed_from = out.len();
        let prints = self.prints_lines();
        // Lines past a NUL byte only decide whether a notice is printed.
        let past_nul = binary == Binary::Notice && piece.nul.is_some() && selected.is_empty() && {
            let rest = Document::new(path, piece.past_nul);
            let found = self.detailed_blocks(detail, &rest);
            if self.selection.invert {
                !rest.others(&found).is_empty()
            } else {
                !found.is_empty()
            }
        };

        if let Some(tally) = self.tally {
            tally.searched(bytes.len());
            let patterns = selected.iter().flat_map(|block| &block.matches);
            tally.found(matched_lines, patterns.map(|found| found.pattern_index));
            if past_nul {
                tally.found(1, std::iter::once(0));
            }
        }
        let success = if prints {
            if detail.args.json {
                if !selected.is_empty() {
                    let begin = format!(
                        "{{\"type\":\"begin\",\"data\":{{\"path\":{}}}}}\n",
                        json_data(path)
                    );
                    out.extend_from_slice(begin.as_bytes());
                }
            } else if self.pretty.is_none() && (!selected.is_empty() || detail.args.passthru) {
                self.printer.heading(out, path);
            }
            if !(detail.args.json && selected.is_empty()) {
                let mut writer = Writer {
                    files: self,
                    detail,
                    document: &document,
                    out,
                    kept: Vec::new(),
                };
                writer.blocks(selected, &all);
                let kept = writer.kept;
                if let Some(pretty) = self.pretty.filter(|_| !kept.is_empty()) {
                    let lines: Vec<Line> = kept.iter().map(KeptLine::shown(detail.args)).collect();
                    pretty.lines(out, path, &lines);
                }
            }
            if let Some(nul) = piece.nul.filter(|_| !detail.args.json) {
                if let Some(pretty) = self.pretty {
                    if past_nul || !selected.is_empty() {
                        pretty.binary(out, selected.is_empty().then_some(path), nul);
                    }
                } else if binary == Binary::Quit && !selected.is_empty() {
                    self.printer.binary_stopped(out, path, nul);
                } else if binary == Binary::Notice && (past_nul || !selected.is_empty()) {
                    self.printer.binary_match(out, path, nul);
                }
            }
            !selected.is_empty() || past_nul
        } else {
            match self.mode {
                Mode::CountMatches if !self.selection.invert => {
                    self.write_count(path, matches, out)
                }
                Mode::Count | Mode::CountMatches => self.write_count(path, selected.len(), out),
                Mode::Lines
                | Mode::OnlyMatching
                | Mode::FilesWithMatches
                | Mode::FilesWithoutMatch
                | Mode::Quiet => self.write_presence(path, !selected.is_empty(), out),
            }
        };

        let file = Totals {
            elapsed: started.elapsed(),
            searches: 1,
            searches_with_match: usize::from(!selected.is_empty() || past_nul),
            bytes_searched: bytes.len(),
            // As in ripgrep, only lines and matches count as printed.
            bytes_printed: if prints { out.len() - printed_from } else { 0 },
            matched_lines: matched_lines + usize::from(past_nul),
            matches: matches + usize::from(past_nul),
        };
        if detail.args.json && prints && !selected.is_empty() {
            let elapsed = file.elapsed;
            let end = format!(
                "{{\"type\":\"end\",\"data\":{{\"path\":{},\"binary_offset\":{},\"stats\":{{\
                 \"elapsed\":{{\"secs\":{},\"nanos\":{},\"human\":\"{:.6}s\"}},\"searches\":1,\
                 \"searches_with_match\":1,\"bytes_searched\":{},\"bytes_printed\":{},\
                 \"matched_lines\":{matched_lines},\"matches\":{matches}}}}}}}\n",
                json_data(path),
                nuls.first()
                    .map_or("null".to_owned(), |offset| offset.to_string()),
                elapsed.as_secs(),
                elapsed.subsec_nanos(),
                elapsed.as_secs_f64(),
                file.bytes_searched,
                file.bytes_printed,
            );
            out.extend_from_slice(end.as_bytes());
        }
        let mut totals = detail.totals.lock().unwrap_or_else(PoisonError::into_inner);
        totals.add(&file);
        let headed = prints && self.pretty.is_some() && !selected.is_empty();
        (success, headed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(start: usize, end: usize) -> Match {
        Match {
            start,
            end,
            pattern_index: 0,
        }
    }

    #[test]
    fn matches_group_by_the_lines_they_touch() {
        let document = Document::new(b"p", b"one\ntwo\nthree\nfour\n");
        let block = |lines: Range<usize>, matches: &[Match]| Block {
            lines,
            matches: matches.to_vec(),
        };

        let blocks = document.blocks(vec![found(0, 1), found(2, 5), found(6, 8), found(19, 19)]);

        assert_eq!(
            blocks,
            [block(0..2, &[found(0, 1), found(2, 5), found(6, 8)])]
        );
        assert_eq!(
            document.others(&blocks),
            [block(2..3, &[]), block(3..4, &[])]
        );
        assert!(
            Document::new(b"p", b"")
                .blocks(vec![found(0, 0)])
                .is_empty()
        );
    }

    #[test]
    fn bytes_that_are_not_text_are_base64_in_json() {
        assert_eq!(json_data(b"a\"b\n"), r#"{"text":"a\"b\n"}"#);
        assert_eq!(json_data(b"\xff"), r#"{"bytes":"/w=="}"#);
        for (bytes, encoded) in [
            (&b""[..], ""),
            (b"fo", "Zm8="),
            (b"foo", "Zm9v"),
            (b"foob", "Zm9vYg=="),
        ] {
            assert_eq!(base64(bytes), encoded);
        }
    }
}
