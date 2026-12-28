//! Output with more detail than lines: JSON, one line per match, replaced matches, offsets,
//! limited or trimmed lines, totals, and matches that span lines.

use std::borrow::Cow;
use std::cell::OnceCell;
use std::io::{self, Write};
use std::mem;
use std::ops::Range;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use bstr::ByteSlice;
use memchr::{memchr_iter, memrchr};
use regex_automata::util::interpolate;
use smallvec::SmallVec;

use crate::cli::args::{DetailArgs, Mode};
use crate::cli::pieces::Piece;
use crate::cli::pretty::Line;
use crate::cli::printer::{COLUMN_COLOR, LINE_NUMBER_COLOR, PATH_COLOR};
use crate::cli::search::{FileSearcher, Progress, Slot, aligned_matches};
use crate::matcher::terminated_line_content_end;
use crate::regex::{Expander, Reach, RegexEngine};
use crate::{Match, SearchConfig, count_lines, line_end_from, lossy_text};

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

/// How the search of one file went, for totals.
#[derive(Debug, Clone, Copy)]
pub struct FileTotals {
    /// How long it took.
    pub elapsed: Duration,
    /// Bytes searched.
    pub searched: usize,
    /// Bytes of lines and matches printed.
    pub printed: usize,
    /// The file's first NUL byte, if the search came to it.
    pub nul: Option<usize>,
    /// The file only matched past its first NUL byte, which printed a notice.
    pub noticed: bool,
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
pub struct Block {
    /// The lines, counted from the piece's first.
    pub lines: Range<usize>,
    /// The bytes of the piece that they span, with their line ends.
    span: Range<usize>,
    /// The matches in the piece.
    pub matches: SmallVec<[Match; 1]>,
}

/// What detailed output shows of a piece of a file.
#[derive(Debug)]
pub struct Detailed<'t> {
    text: &'t [u8],
    /// Offset of `text` in the file.
    offset: usize,
    /// Lines at the front of `text` that an earlier piece searched.
    pub kept_lines: usize,
    /// The lines after those.
    pub new_lines: usize,
    /// The lines selected past the kept ones, however many `--max-count` allows.
    pub blocks: Vec<Block>,
    /// Where the lines of `text` start, once asked for.
    starts: OnceCell<Vec<usize>>,
}

/// Where the lines of `text` start.
fn line_starts(text: &[u8]) -> impl Iterator<Item = usize> {
    std::iter::once(0)
        .chain(memchr_iter(b'\n', text).map(|at| at + 1))
        .filter(|&start| start < text.len())
}

/// Where the line of `text` that starts at `start` ends, with its line end.
fn line_end(text: &[u8], start: usize) -> usize {
    text.len().min(line_end_from(text, start) + 1)
}

/// Groups `matches` in `text`, which has `line_count` lines, in order, by the lines they touch. An
/// empty match past the last line touches none.
fn blocks_of(
    text: &[u8],
    line_count: usize,
    matches: impl IntoIterator<Item = Match>,
) -> Vec<Block> {
    let mut blocks: Vec<Block> = Vec::new();
    for found in matches {
        if text.is_empty() || (found.start == text.len() && text.ends_with(b"\n")) {
            continue;
        }
        let last = found.start.max(found.end.saturating_sub(1));
        let (line, end) = match blocks.last_mut() {
            Some(block) if found.start < block.span.end || block.span.end == text.len() => {
                if last >= block.span.end && block.span.end < text.len() {
                    let end = line_end(text, last);
                    block.lines.end += count_lines(&text[block.span.end..end]);
                    block.span.end = end;
                }
                block.matches.push(found);
                continue;
            }
            Some(block) => (block.lines.end, block.span.end),
            // One line, however long, is not searched for its ends again.
            None if line_count == 1 => {
                blocks.push(Block {
                    lines: 0..1,
                    span: 0..text.len(),
                    matches: SmallVec::from_elem(found, 1),
                });
                continue;
            }
            None => (0, 0),
        };
        let start = memrchr(b'\n', &text[end..found.start]).map_or(end, |at| end + at + 1);
        let span = start..line_end(text, last);
        let line = line + count_lines(&text[end..start]);
        blocks.push(Block {
            lines: line..line + count_lines(&text[span.clone()]),
            span,
            matches: SmallVec::from_elem(found, 1),
        });
    }
    blocks
}

/// The lines of `text` outside `blocks`, each alone.
fn others(text: &[u8], blocks: &[Block]) -> Vec<Block> {
    let mut others = Vec::new();
    let (mut line, mut start) = (0, 0);
    let ends = std::iter::once((text.len(), 0, text.len()));
    let touched = blocks
        .iter()
        .map(|block| (block.span.start, block.lines.end, block.span.end));
    for (until, next_line, next_start) in touched.chain(ends) {
        while start < until {
            let end = line_end(text, start);
            others.push(Block {
                lines: line..line + 1,
                span: start..end,
                matches: SmallVec::new(),
            });
            (line, start) = (line + 1, end);
        }
        (line, start) = (next_line, next_start);
    }
    others
}

impl Detailed<'_> {
    /// The bytes of line `line`, with its line end.
    fn line_span(&self, line: usize) -> Range<usize> {
        let starts = self.starts.get_or_init(|| line_starts(self.text).collect());
        let end = starts.get(line + 1).copied();
        starts[line]..end.unwrap_or(self.text.len())
    }
}

/// The parts of a line's prefix after the path.
#[derive(Clone, Copy)]
struct Place {
    line: usize,
    column: Option<usize>,
    offset: usize,
}

/// Writes `bytes` as ripgrep writes them in JSON: text, or base64 when they aren't UTF-8.
fn write_json_data(out: &mut Vec<u8>, bytes: &[u8]) {
    match simdutf8::basic::from_utf8(bytes) {
        Ok(text) => {
            out.extend_from_slice(b"{\"text\":");
            serde_json::to_writer(&mut *out, text).expect("text is written to memory as JSON");
            out.push(b'}');
        }
        Err(_) => {
            out.extend_from_slice(b"{\"bytes\":\"");
            out.extend_from_slice(base64(bytes).as_bytes());
            out.extend_from_slice(b"\"}");
        }
    }
}

/// Writes `value` in decimal.
fn write_number(out: &mut Vec<u8>, value: usize) {
    out.extend_from_slice(itoa::Buffer::new().format(value).as_bytes());
}

/// Writes the message that begins the JSON output of the file at `path`.
pub fn write_json_begin(out: &mut Vec<u8>, path: &[u8]) {
    out.extend_from_slice(b"{\"type\":\"begin\",\"data\":{\"path\":");
    write_json_data(out, path);
    out.extend_from_slice(b"}}\n");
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
                crlf: args.crlf,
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

    /// The matches of `regex` in `text`, in order.
    fn matches(&self, regex: &RegexEngine, text: &[u8]) -> Vec<Match> {
        if self.args.multiline {
            regex.search_text(text)
        } else {
            regex.search(text, usize::MAX)
        }
    }

    /// Every match of every pattern in `text`, in order, whether or not it overlaps another's.
    fn every_match(&self, text: &[u8]) -> Vec<Match> {
        let mut every: Vec<Match> = (self.each.iter().enumerate())
            .flat_map(|(pattern_index, regex)| {
                let found = self.matches(regex, text).into_iter();
                found.map(move |found| Match {
                    pattern_index,
                    ..found
                })
            })
            .collect();
        every.sort_unstable_by_key(|found| (found.start, found.end, found.pattern_index));
        every
    }

    /// Whether output is JSON.
    pub fn is_json(&self) -> bool {
        self.args.json
    }

    /// Whether lines that aren't selected print too.
    pub fn passes_through(&self) -> bool {
        self.args.passthru
    }

    /// Whether totals of every file are written after the output.
    pub fn sums_up(&self) -> bool {
        self.args.stats || self.args.json
    }

    /// Whether files can be searched in pieces of whole lines: unless matches span lines, or
    /// JSON output has to know whether a line is selected before it passes others through.
    pub fn streams(&self) -> bool {
        !self.args.multiline && !(self.args.json && self.args.passthru)
    }

    /// Ends the output of the file at `path`, whose search found `progress`, and adds it to the
    /// totals.
    pub fn finish(&self, path: &[u8], progress: &Progress, file: &FileTotals, out: &mut Vec<u8>) {
        let selected = progress.selected > 0;
        if self.args.json && selected && file.printed > 0 {
            let (elapsed, nul) = (file.elapsed, file.nul);
            out.extend_from_slice(b"{\"type\":\"end\",\"data\":{\"path\":");
            write_json_data(out, path);
            let end = format!(
                ",\"binary_offset\":{},\"stats\":{{\"elapsed\":{{\"secs\":{},\"nanos\":{},\
                 \"human\":\"{:.6}s\"}},\"searches\":1,\"searches_with_match\":1,\
                 \"bytes_searched\":{},\"bytes_printed\":{},\"matched_lines\":{},\
                 \"matches\":{}}}}}}}\n",
                nul.map_or("null".to_owned(), |offset| offset.to_string()),
                elapsed.as_secs(),
                elapsed.subsec_nanos(),
                elapsed.as_secs_f64(),
                file.searched,
                file.printed,
                progress.matched_lines,
                progress.matches,
            );
            out.extend_from_slice(end.as_bytes());
        }
        let mut totals = self.totals.lock().unwrap_or_else(PoisonError::into_inner);
        totals.add(&Totals {
            elapsed: file.elapsed,
            searches: 1,
            searches_with_match: usize::from(selected || file.noticed),
            bytes_searched: file.searched,
            bytes_printed: file.printed,
            matched_lines: progress.matched_lines + usize::from(file.noticed),
            matches: progress.matches + usize::from(file.noticed),
        });
    }
}

/// Writes a piece's blocks and the context around them.
struct Writer<'w> {
    files: &'w FileSearcher<'w>,
    detail: &'w Detail<'w>,
    path: &'w [u8],
    found: &'w Detailed<'w>,
    /// The number of the piece's first line, counting from zero.
    first_line: usize,
    /// Fills in the capture groups that replacements name, if the regular expressions find
    /// matches and the template names any.
    expander: Option<Expander<'w>>,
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
    fn context_break(&mut self) {
        if !self.detail.args.json
            && self.files.pretty.is_none()
            && let Some(text) = self.detail.args.context_break()
        {
            self.out.extend_from_slice(text.as_bytes());
            self.out.push(b'\n');
        }
    }

    /// Writes a line of context, counted from the piece's first.
    fn context(&mut self, line: usize) {
        let span = self.found.line_span(line);
        if self.detail.args.json {
            return self.json_event("context", line, &span, &[]);
        }
        let place = Place {
            line,
            column: None,
            offset: span.start,
        };
        self.put(place, &self.found.text[span], &[], false);
    }

    /// Writes a selected block.
    fn block(&mut self, block: &Block) {
        let args = self.detail.args;
        let span = &block.span;
        if args.json {
            return self.json_event("match", block.lines.start, span, &block.matches);
        }
        // The block's text and matches in it, after any replacement.
        let (text, matches) = match &args.replace {
            Some(template) => self.replaced(block, template),
            None => {
                let matches = block.matches.iter().map(|found| Match {
                    start: found.start - span.start,
                    end: found.end - span.start,
                    pattern_index: found.pattern_index,
                });
                let text = Cow::Borrowed(&self.found.text[span.clone()]);
                (text, matches.collect())
            }
        };
        if text.is_empty() {
            return;
        }
        // Replacements may add lines to a block of one, and take them from others.
        let starts: SmallVec<[usize; 2]> = if args.replace.is_none() && block.lines.len() == 1 {
            SmallVec::from_elem(0, 1)
        } else {
            line_starts(&text).collect()
        };
        let own_span = |line: usize| {
            let end = starts.get(line + 1).copied();
            starts[line]..end.unwrap_or(text.len())
        };
        let line_of = |at: usize| {
            let line = starts.partition_point(|&start| start <= at).max(1) - 1;
            (line, own_span(line))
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
            // The line written last and where its text is in the output, for its next match.
            let mut written = (usize::MAX, 0..0);
            for found in &matches {
                let (line, own) = line_of(found.start);
                let place = Place {
                    line: first + line,
                    column: Some(found.start - own.start + 1),
                    offset: span.start + found.start,
                };
                self.prefix(self.in_file(place), true);
                let start = self.out.len();
                if written.0 == line {
                    self.out.extend_from_within(written.1.clone());
                } else {
                    self.line(&text[own.clone()], &within(&matches, &own), true);
                }
                written = (line, start..self.out.len());
            }
        } else {
            let column = matches.first().map(|found| found.start + 1);
            for (line, &start) in starts.iter().enumerate() {
                let own = own_span(line);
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

    /// Appends the text that replaces `found`, a match on the lines at `span`, to `out`.
    fn replace(&mut self, span: &Range<usize>, found: &Match, template: &str, out: &mut Vec<u8>) {
        let (text, template) = (self.found.text, template.as_bytes());
        if let Some(expander) = &mut self.expander {
            let end = if self.detail.args.multiline {
                text.len()
            } else {
                let line_end = line_end_from(text, span.start);
                terminated_line_content_end(text, span.start, line_end)
            };
            return expander.expand(text, found, end, template, out);
        }
        // Only the whole match, `$0`, has a name.
        let append = |group, out: &mut Vec<u8>| {
            if group == 0 {
                out.extend_from_slice(&text[found.start..found.end]);
            }
        };
        interpolate::bytes(template, append, |_| None, out);
    }

    /// The text of `block` with its matches replaced as `template` says, and where the
    /// replacements are. The matches must not overlap.
    fn replaced(
        &mut self,
        block: &Block,
        template: &str,
    ) -> (Cow<'static, [u8]>, SmallVec<[Match; 1]>) {
        let (searched, span) = (self.found.text, &block.span);
        let mut text = Vec::with_capacity(span.len());
        let mut matches = SmallVec::with_capacity(block.matches.len());
        let mut copied = span.start;
        for found in &block.matches {
            text.extend_from_slice(&searched[copied..found.start]);
            let start = text.len();
            self.replace(span, found, template, &mut text);
            copied = found.end;
            matches.push(Match {
                start,
                end: text.len(),
                pattern_index: found.pattern_index,
            });
        }
        text.extend_from_slice(&searched[copied..span.end]);
        // A last line without a line end is still a line if nothing is left of it.
        let has_end = searched[span.clone()].ends_with(b"\n");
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

    /// `place`, which counts from the piece's start, counted from the file's.
    fn in_file(&self, place: Place) -> Place {
        Place {
            line: self.first_line + place.line,
            offset: self.found.offset + place.offset,
            ..place
        }
    }

    /// Writes a line, given what comes before it, or keeps it for `--pretty`. `place` counts
    /// from the piece's start.
    fn put(&mut self, place: Place, line: &[u8], matches: &[Match], selected: bool) {
        let place = self.in_file(place);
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
            printer.colored(self.out, PATH_COLOR, self.path);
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
                printer.colored(
                    self.out,
                    color,
                    itoa::Buffer::new().format(number).as_bytes(),
                );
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
            Some(limit) if args.max_columns_preview => line
                .char_indices()
                .nth(limit)
                .map_or(line.len(), |(end, ..)| end),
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
        let text = self.found.text;
        let mut out = mem::take(self.out);
        for part in ["{\"type\":\"", kind, "\",\"data\":{\"path\":"] {
            out.extend_from_slice(part.as_bytes());
        }
        write_json_data(&mut out, self.path);
        out.extend_from_slice(b",\"lines\":");
        write_json_data(&mut out, &text[span.clone()]);
        out.extend_from_slice(b",\"line_number\":");
        write_number(&mut out, self.first_line + line + 1);
        out.extend_from_slice(b",\"absolute_offset\":");
        write_number(&mut out, self.found.offset + span.start);
        out.extend_from_slice(b",\"submatches\":[");
        for (index, found) in matches.iter().enumerate() {
            if index > 0 {
                out.push(b',');
            }
            out.extend_from_slice(b"{\"match\":");
            write_json_data(&mut out, &text[found.start..found.end]);
            if let Some(template) = &self.detail.args.replace {
                let mut replaced = Vec::new();
                self.replace(span, found, template, &mut replaced);
                out.extend_from_slice(b",\"replacement\":");
                write_json_data(&mut out, &replaced);
            }
            out.extend_from_slice(b",\"start\":");
            write_number(&mut out, found.start - span.start);
            out.extend_from_slice(b",\"end\":");
            write_number(&mut out, found.end - span.start);
            out.push(b'}');
        }
        out.extend_from_slice(b"]}}\n");
        *self.out = out;
    }
}

/// The parts of `matches` within the line at `own`, as offsets into it.
fn within(matches: &[Match], own: &Range<usize>) -> SmallVec<[Match; 1]> {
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
    /// Finds what detailed output shows of `piece`.
    pub fn scan_detailed<'t>(&self, detail: &Detail, piece: &Piece<'t>) -> Detailed<'t> {
        let text = piece.bytes;
        let mut found = Detailed {
            text,
            offset: piece.offset,
            kept_lines: piece.kept_lines,
            new_lines: piece.new_lines(),
            blocks: Vec::new(),
            starts: OnceCell::new(),
        };
        let matches = match &detail.regex {
            Some(_) if !detail.each.is_empty() => detail.every_match(text),
            Some(regex) => detail.matches(regex, text),
            None => self.searcher_matches(&found),
        };
        let matching = blocks_of(text, piece.kept_lines + found.new_lines, matches);
        found.blocks = if self.selection.invert {
            others(text, &matching)
        } else {
            matching
        };
        let kept = (found.blocks).partition_point(|block| block.lines.start < piece.kept_lines);
        found.blocks.drain(..kept);
        found
    }

    /// The matches that the files' own searcher finds in the lines of `found`.
    fn searcher_matches(&self, found: &Detailed) -> Vec<Match> {
        let searched = lossy_text(found.text);
        let mut matches = Vec::new();
        for line in self.lines_in(&searched) {
            let own = found.line_span(line.line_number - 1);
            let raw = &found.text[own.clone()];
            let raw = raw.strip_suffix(b"\n").unwrap_or(raw);
            let aligned = aligned_matches(line.line.as_bytes(), raw, &line.matches);
            matches.extend(aligned.iter().map(|found| Match {
                start: own.start + found.start,
                end: own.start + found.end,
                pattern_index: found.pattern_index,
            }));
        }
        matches
    }

    /// Writes the lines of the piece `found` that `slots` lay out, of the file at `path`, to
    /// `out`. The piece's first line is line `first_line` of the file, and `max_count` allows
    /// `selected` of its blocks.
    pub fn write_detailed(
        &self,
        (path, first_line): (&[u8], usize),
        found: &Detailed,
        (slots, selected): (&[Slot], usize),
        out: &mut Vec<u8>,
    ) {
        let Some(detail) = self.detail else {
            return;
        };
        let (selected, past_max) = found.blocks.split_at(selected);
        let mut writer = Writer {
            files: self,
            detail,
            path,
            found,
            first_line,
            expander: (detail.regex.as_ref())
                .filter(|_| (detail.args.replace.as_ref()).is_some_and(|text| text.contains('$')))
                .map(RegexEngine::expander),
            out,
            kept: Vec::new(),
        };
        for slot in slots {
            match *slot {
                Slot::Gap => writer.context_break(),
                Slot::Selected(position) => writer.block(&selected[position]),
                Slot::Context(line) => {
                    let line = line - first_line;
                    let past = past_max.binary_search_by_key(&line, |block| block.lines.start);
                    match past.ok().filter(|_| self.pretty.is_none()) {
                        Some(position) => writer.block(&past_max[position]),
                        // `--pretty` says how many matches `-m` stops at, which others are past.
                        None => writer.context(line),
                    }
                }
            }
        }
        let kept = writer.kept;
        if let Some(pretty) = self.pretty.filter(|_| !kept.is_empty()) {
            let lines: Vec<Line> = kept.iter().map(KeptLine::shown(detail.args)).collect();
            pretty.lines(writer.out, path, &lines);
        }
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
        let text = b"one\ntwo\nthree\nfour\n";
        let block = |lines: Range<usize>, span: Range<usize>, matches: &[Match]| Block {
            lines,
            span,
            matches: SmallVec::from_slice(matches),
        };

        let blocks = blocks_of(
            text,
            count_lines(text),
            [found(0, 1), found(2, 5), found(6, 8), found(19, 19)],
        );

        assert_eq!(
            blocks,
            [block(0..2, 0..8, &[found(0, 1), found(2, 5), found(6, 8)])]
        );
        assert_eq!(
            others(text, &blocks),
            [block(2..3, 8..14, &[]), block(3..4, 14..19, &[])]
        );
        assert_eq!(
            blocks_of(b"a\n\nbc", 3, [found(4, 5), found(5, 5)]),
            [block(2..3, 3..5, &[found(4, 5), found(5, 5)])]
        );
        assert!(blocks_of(b"", 0, [found(0, 0)]).is_empty());
    }

    #[test]
    fn bytes_that_are_not_text_are_base64_in_json() {
        let json_data = |bytes: &[u8]| {
            let mut out = Vec::new();
            write_json_data(&mut out, bytes);
            String::from_utf8(out).expect("JSON is UTF-8")
        };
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
