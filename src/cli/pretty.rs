//! `--pretty`: a terminal layout for reading. Paths head their matches, which are marked in the
//! color of the pattern that matched, long lines wrap or are cut between matches instead of
//! through them, and a sentence sums up the search.

use std::borrow::Cow;
use std::cmp::Reverse;
use std::iter;
use std::ops::Range;
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use memchr::memchr_iter;

use crate::cli::args::Mode;
use crate::cli::changed::LastChange;
use crate::cli::fit::{ELLIPSIS, Excerpts, TAB_WIDTH, char_columns, columns, excerpts};
use crate::cli::layout::{Glyph, HANG, by_word, columns_of, draw, glyphs, picture, prose, rows};
use crate::cli::links::{FileLinks, LinkFormat, linked};
use crate::cli::style::{Ink, Theme};
use crate::cli::walk::STDIN_NAME;
use crate::reporting::append_byte_size;
use crate::{Match, Searcher};

/// Fewest columns a pattern is cut to.
const MIN_LABEL: usize = 12;
/// Fewest columns of the number column, so that most files' lines start at the same one.
const NUMBER_WIDTH: usize = 3;
/// Runs down the rows of a line that matched, in the color of its first match.
const BAR: &str = "\u{258e}";
/// Fewest columns text is fitted to, however narrow the terminal.
const MIN_TEXT: usize = 16;
/// Rows that a text wraps to before it is cut.
pub const MOST_ROWS: usize = 3;
/// Columns of a line that is shown whole however many rows it takes, as most of a log are: what
/// is left out of one could be what happened, or where.
const WHOLE_LINE: usize = 640;
/// Fewest columns shown of a longer line.
const CUT_LINE: usize = WHOLE_LINE / 2;
/// Most columns of a level of indentation that is made narrow.
const NARROW_LEVEL: usize = 2;
/// Most columns of a step in indentation that is not a level.
const SMALL_STEP: usize = 3;
/// Columns set aside for how many matches a cut line hides, and for only the number.
const HIDDEN_ROOM: usize = 14;
const HIDDEN_NUMBER_ROOM: usize = 5;
/// Fewest columns of a cut line that says more than the number.
const WORDY_ROOM: usize = 48;
/// Columns that counts of `-c` are aligned to.
const COUNT_WIDTH: usize = 7;
/// Searches that take less say nothing about it.
const LONG_SEARCH: Duration = Duration::from_secs(1);

/// Totals of a search, shared by the threads that search files.
#[derive(Debug, Default)]
pub struct Tally {
    files: AtomicUsize,
    bytes: AtomicU64,
    matched_files: AtomicUsize,
    lines: AtomicUsize,
    matches: AtomicUsize,
    errors: AtomicUsize,
    per_pattern: Box<[AtomicUsize]>,
}

impl Tally {
    /// Creates a tally for `patterns` patterns.
    pub fn new(patterns: usize) -> Self {
        Self {
            per_pattern: (0..patterns).map(|_| AtomicUsize::new(0)).collect(),
            ..Self::default()
        }
    }

    /// Records a searched file of `bytes` bytes.
    pub fn searched(&self, bytes: usize) {
        self.files.fetch_add(1, Ordering::Relaxed);
        self.bytes.fetch_add(bytes as u64, Ordering::Relaxed);
    }

    /// Records a file or directory that could not be searched.
    pub fn failed(&self) {
        self.errors.fetch_add(1, Ordering::Relaxed);
    }

    /// Records a file's `lines` selected lines and the patterns of its matches.
    pub fn found(&self, lines: usize, patterns: impl Iterator<Item = usize>) {
        if lines == 0 {
            return;
        }
        self.matched_files.fetch_add(1, Ordering::Relaxed);
        self.lines.fetch_add(lines, Ordering::Relaxed);
        let mut matches = 0;
        for pattern in patterns {
            matches += 1;
            if let Some(count) = self.per_pattern.get(pattern) {
                count.fetch_add(1, Ordering::Relaxed);
            }
        }
        self.matches.fetch_add(matches, Ordering::Relaxed);
    }
}

/// A line of a file to write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Line<'a> {
    /// Its one-based number.
    pub number: usize,
    /// Its text.
    pub text: &'a str,
    /// Matches as offsets into the text.
    pub matches: &'a [Match],
    /// The search selected it; others are context.
    pub selected: bool,
    /// How many of its matches start on a line before it.
    pub carried: usize,
    /// Where its first match starts, if not where `matches` say.
    pub column: Option<usize>,
    /// The offset in bytes to show, if any.
    pub offset: Option<usize>,
}

impl<'a> Line<'a> {
    /// A line of context.
    pub fn context(number: usize, text: &'a str) -> Self {
        Self {
            number,
            text,
            matches: &[],
            selected: false,
            carried: 0,
            column: None,
            offset: None,
        }
    }

    /// A line with `matches`, or one that inverting selects.
    pub fn selected(number: usize, text: &'a str, matches: &'a [Match]) -> Self {
        Self {
            matches,
            selected: true,
            ..Self::context(number, text)
        }
    }

    /// The one-based column of its first match.
    fn first_column(&self) -> Option<usize> {
        let starts = self.matches.iter().map(|found| found.start + 1);
        self.column.or_else(|| starts.min())
    }

    /// The line with what `changed` has, if anything, in place of its text and matches. Its
    /// column stays the one in the file.
    fn with(self, changed: &'a Option<(String, Vec<Match>)>) -> Self {
        match changed {
            Some((text, matches)) => Self {
                text,
                matches,
                column: self.first_column(),
                ..self
            },
            None => self,
        }
    }
}

/// How much of a long line is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Limit {
    /// A few rows.
    #[default]
    Rows,
    /// At most this many columns.
    Columns(usize),
    /// All of it.
    None,
}

impl Limit {
    /// The room for a text on `rows` rows of `columns` each.
    pub fn room(self, columns: usize, rows: usize) -> Room {
        let (most, whole) = match self {
            // Rows that break at spaces are not full.
            Self::Rows => (columns * rows * 5 / 6, columns * rows),
            Self::Columns(most) => (most.max(MIN_TEXT), most.max(MIN_TEXT)),
            Self::None => (usize::MAX, usize::MAX),
        };
        Room {
            columns,
            most,
            whole,
        }
    }
}

/// The place there is for a text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Room {
    /// Columns of each row.
    pub columns: usize,
    /// Most columns of the text that are shown if it is cut.
    pub most: usize,
    /// Columns of a text that is shown whole, as cutting it would save little.
    pub whole: usize,
}

/// The `--pretty` renderer.
#[derive(Debug, Clone, Copy)]
pub struct Pretty<'a> {
    /// The look of what is written.
    pub theme: &'a Theme,
    /// Where paths and line numbers link to.
    pub links: &'a LinkFormat,
    /// Terminal columns, if stdout is a terminal; longer lines wrap or are cut to fit.
    pub width: Option<usize>,
    /// How much of long lines is shown on a terminal.
    pub limit: Limit,
    /// Lines are shown without the whitespace that starts them.
    pub trim: bool,
    /// Several files may be searched, so that each says what was found in it.
    pub several: bool,
    /// Lines, or matches in structured documents, after which a file's search stops.
    pub max_count: Option<usize>,
    /// Show line numbers.
    pub numbers: bool,
    /// Show columns after line numbers.
    pub columns: bool,
    /// Head each file's matches with its path.
    pub headings: bool,
    /// The patterns without structured parsing, to find where a structured value matched.
    pub values: Option<&'a Searcher>,
}

/// `count` in groups of three digits.
pub fn grouped(count: usize) -> String {
    let digits = count.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.char_indices() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

/// `count` with the noun for it.
pub fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{} {}", grouped(count), if count == 1 { one } else { many })
}

/// `bytes` in binary units, like `3.2 MB`.
fn byte_size(bytes: u64) -> String {
    let mut size = String::new();
    append_byte_size(&mut size, bytes);
    size
}

/// What a search found and where, to be put in a sentence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Totals {
    /// Matches of any pattern.
    pub matches: usize,
    /// Selected lines; none in structured documents.
    pub lines: usize,
    /// Files with matches.
    pub matched_files: usize,
    /// Files searched.
    pub files: usize,
    /// Files and directories that couldn't be searched.
    pub errors: usize,
    /// Lines were asked for, not matches.
    pub counts_lines: bool,
    /// Where each file's search stopped.
    pub max_count: Option<usize>,
}

impl Totals {
    /// The sentence as phrases, such as `81 matches`, `on 54 lines`, `in 3 of 12 files`.
    pub fn phrases(&self) -> Vec<(Ink, String)> {
        let mut phrases = Vec::with_capacity(5);
        let lines = plural(self.lines, "line", "lines");
        if self.matches > 0 && !(self.counts_lines && self.lines > 0) {
            phrases.push((Ink::Strong, plural(self.matches, "match", "matches")));
            if self.lines > 0 && self.lines != self.matches {
                phrases.push((Ink::Quiet, format!("on {lines}")));
            }
        } else if self.lines > 0 {
            phrases.push((Ink::Strong, lines));
        } else if self.matched_files > 0 {
            phrases.push((Ink::Strong, plural(self.matched_files, "file", "files")));
        } else {
            phrases.push((Ink::Strong, "No matches".to_owned()));
        }
        let found = self.matches > 0 || self.lines > 0;
        if self.files > 1 {
            let files = plural(self.files, "file", "files");
            phrases.push((
                Ink::Quiet,
                match self.matched_files {
                    2 if self.files == 2 => "in both files".to_owned(),
                    matched if matched == self.files && matched > 0 => format!("in all {files}"),
                    0 => format!("in {files}"),
                    _ if !found => format!("of {}", grouped(self.files)),
                    matched => format!("in {} of {files}", grouped(matched)),
                },
            ));
        }
        if let Some(most) = self.max_count.filter(|_| found) {
            phrases.push((
                Ink::Quiet,
                format!("(-m stops each file at {})", grouped(most)),
            ));
        }
        if self.errors > 0 {
            let last = phrases.last_mut().map(|(_, phrase)| phrase);
            last.into_iter().for_each(|phrase| phrase.push(','));
            phrases.push((Ink::Alert, plural(self.errors, "error", "errors")));
        }
        phrases
    }
}

/// Writes `parts`, each its columns and its text, with `separator` between them, on as many
/// lines of `width` columns as they need.
pub fn flow(
    out: &mut Vec<u8>,
    width: Option<usize>,
    parts: impl IntoIterator<Item = (usize, Vec<u8>)>,
    separator: &str,
) {
    let mut used = 0;
    for (index, (len, part)) in parts.into_iter().enumerate() {
        let with_separator = used + separator.len() + len;
        if index == 0 {
            used = len;
        } else if width.is_some_and(|width| with_separator > width) {
            out.push(b'\n');
            used = len;
        } else {
            out.extend_from_slice(separator.as_bytes());
            used = with_separator;
        }
        out.extend_from_slice(&part);
    }
    out.push(b'\n');
}

/// Writes `phrases` as one sentence.
pub fn sentence(
    out: &mut Vec<u8>,
    theme: &Theme,
    width: Option<usize>,
    phrases: Vec<(Ink, String)>,
) {
    let words = phrases.into_iter().map(|(ink, phrase)| {
        let mut painted = Vec::new();
        theme.paint(&mut painted, ink, &phrase);
        (columns(&phrase), painted)
    });
    flow(out, width, words, " ");
}

/// Writes each of `patterns` as its matches are marked, with its count.
pub fn legend(
    out: &mut Vec<u8>,
    theme: &Theme,
    width: Option<usize>,
    patterns: &[String],
    count: impl Fn(usize) -> usize,
) {
    let entries = patterns.iter().enumerate().map(|(index, pattern)| {
        let count = grouped(count(index));
        let room = width.map_or(usize::MAX, |width| {
            width.saturating_sub(2 + count.len()).max(MIN_LABEL)
        });
        // A pattern is whole even if it takes several rows, to be told from the others.
        let pattern = glyphs(&[(Ink::Match(index), pattern)]);
        let mut entry = Vec::new();
        for (index, row) in rows(&pattern, room, room - HANG, by_word)
            .into_iter()
            .enumerate()
        {
            if index > 0 {
                entry.push(b'\n');
                entry.extend(iter::repeat_n(b' ', HANG));
            }
            draw(&mut entry, theme, &pattern[row]);
        }
        entry.extend_from_slice(b"  ");
        let ink = if count == "0" { Ink::Quiet } else { Ink::Plain };
        theme.paint(&mut entry, ink, &count);
        (columns_of(&pattern) + 2 + count.len(), entry)
    });
    flow(out, width, entries, "    ");
}

/// `pattern` as a label: as it was typed, but with control characters as symbols, and in
/// quotes if it would not show or its ends would not.
pub fn shown_pattern(pattern: &str) -> Cow<'_, str> {
    let hides_ends = pattern.is_empty() || pattern.trim() != pattern;
    if !hides_ends && !pattern.chars().any(char::is_control) {
        return Cow::Borrowed(pattern);
    }
    let shown: String = (pattern.chars())
        .map(|character| picture(character).unwrap_or(character))
        .collect();
    Cow::Owned(if hides_ends {
        format!("'{shown}'")
    } else {
        shown
    })
}

/// Where the lines of a text start.
#[derive(Debug)]
pub struct LineStarts(Vec<usize>);

impl LineStarts {
    /// Finds the lines of `text`.
    pub fn new(text: &str) -> Self {
        let after_breaks = memchr_iter(b'\n', text.as_bytes()).map(|index| index + 1);
        Self(iter::once(0).chain(after_breaks).collect())
    }

    /// The number of each line of `text`, counted from 1, and its span without its line feed.
    pub fn spans<'t>(self, text: &'t str) -> impl Iterator<Item = (usize, Range<usize>)> + 't {
        let mut starts = self.0.into_iter().peekable();
        let mut number = 0;
        iter::from_fn(move || {
            let start = starts.next()?;
            number += 1;
            let end = starts.peek().map_or(text.len(), |next| next - 1);
            Some((number, start..end))
        })
    }

    /// The line that holds the byte at `offset`, and the byte's column, both counted from 1.
    pub fn place(&self, offset: usize) -> (usize, usize) {
        let line = self.0.partition_point(|&start| start <= offset);
        (line, offset - self.0[line - 1] + 1)
    }
}

/// Columns that `bytes` take on a terminal, without their escapes.
fn visible_columns(bytes: &[u8]) -> usize {
    let text = String::from_utf8_lossy(bytes);
    let mut visible = 0;
    for (index, part) in text.split('\x1b').enumerate() {
        // An escape is a link, which its end follows as an escape of its own, or a look.
        let shown = match part.as_bytes().first() {
            _ if index == 0 => part,
            Some(b'\\') => &part[1..],
            Some(b'[') => part.split_once('m').map_or("", |(_, shown)| shown),
            _ => "",
        };
        visible += columns(shown);
    }
    visible
}

/// The parts of a text to mark, sorted and without overlaps. Where matches overlap, the
/// shortest shows, so that one inside another doesn't hide.
pub fn match_spans(matches: &[Match]) -> Vec<(Range<usize>, Ink)> {
    let mut sorted: Vec<&Match> = matches
        .iter()
        .filter(|found| found.end > found.start)
        .collect();
    sorted.sort_unstable_by_key(|found| (found.start, Reverse(found.end), found.pattern_index));
    let mut spans: Vec<(Range<usize>, Ink)> = Vec::with_capacity(sorted.len());
    // Matches that reach past `at`, up to where the spans go.
    let mut open: Vec<&Match> = Vec::new();
    let mut at = 0;
    let mut fill = |open: &mut Vec<&Match>, at: &mut usize, until: usize| {
        while *at < until {
            open.retain(|found| found.end > *at);
            let shortest = open
                .iter()
                .min_by_key(|found| (found.end - found.start, found.pattern_index));
            let Some(shortest) = shortest else {
                *at = until;
                break;
            };
            let end = shortest.end.min(until);
            let ink = Ink::Match(shortest.pattern_index);
            match spans
                .last_mut()
                .filter(|last| last.0.end == *at && last.1 == ink)
            {
                // The rest of a match around another, or one that touches the last.
                Some(last) => last.0.end = end,
                None => spans.push((*at..end, ink)),
            }
            *at = end;
        }
    };
    for found in sorted {
        fill(&mut open, &mut at, found.start);
        open.push(found);
    }
    let end = open.iter().map(|found| found.end).max().unwrap_or(0);
    fill(&mut open, &mut at, end);
    spans
}

impl Pretty<'_> {
    /// Writes `text` in `ink`.
    pub fn paint(&self, out: &mut Vec<u8>, ink: Ink, text: &str) {
        self.theme.paint(out, ink, text);
    }

    /// The links to the file at `path`, if the output can have any.
    fn file_links(&self, path: &[u8]) -> Option<FileLinks> {
        if !self.theme.links || path == STDIN_NAME {
            return None;
        }
        (self.links).to_file(Path::new(String::from_utf8_lossy(path).as_ref()))
    }

    /// The links to lines of the file at `path`, if the output can have any.
    pub fn line_links(&self, path: &[u8]) -> Option<FileLinks> {
        self.file_links(path).filter(FileLinks::tell_lines_apart)
    }

    /// Writes `path` with a quiet directory and a strong name, as a link to `place`. It is
    /// never cut: another file's might then look the same.
    fn path(&self, out: &mut Vec<u8>, path: &[u8], (line, column): (usize, usize)) {
        let text = String::from_utf8_lossy(path);
        let links = self.file_links(path);
        let url = links.map(|links| links.to_place(line, column));
        linked(out, url.as_deref(), |out| {
            let (directory, name) = text.split_at(text.rfind('/').map_or(0, |slash| slash + 1));
            self.paint(out, Ink::Quiet, directory);
            self.paint(out, Ink::Strong, name);
        });
    }

    /// Writes a file's heading: its path, which links to `place`, then what was found in it.
    pub fn header(&self, out: &mut Vec<u8>, path: &[u8], place: (usize, usize), found: &str) {
        if !self.headings {
            return;
        }
        self.path(out, path, place);
        if !found.is_empty() {
            self.paint(out, Ink::Quiet, &format!("  {found}"));
        }
        out.push(b'\n');
    }

    /// Writes when a file last changed, to end its `heading` if there is room.
    pub fn last_change(&self, out: &mut Vec<u8>, heading: &[u8], change: LastChange) {
        let separator = if self.several { ", " } else { "  " };
        // Output that is kept needs a time that stays true.
        let change = change.describe_local(self.width.is_some());
        let taken = visible_columns(heading) + separator.len() + change.len();
        if self.width.is_none_or(|width| taken <= width) {
            self.paint(out, Ink::Quiet, &format!("{separator}{change}"));
        }
    }

    /// What a heading says was found: nothing for a file searched alone, whose totals follow.
    pub fn found_in_file(&self, lines: usize, matches: usize) -> String {
        if !self.several {
            return String::new();
        }
        let counted = if lines > 0 { lines } else { matches };
        if self.max_count == Some(counted) {
            return match (lines, counted) {
                // Those that `-v` selects have no matches.
                _ if matches == 0 => format!("first {}", plural(counted, "line", "lines")),
                (0, 1) => "first match".to_owned(),
                (0, _) => format!("first {} matches", grouped(counted)),
                (_, 1) => "first matching line".to_owned(),
                _ => format!("first {} matching lines", grouped(counted)),
            };
        }
        let found = plural(matches, "match", "matches");
        match (lines, matches) {
            (_, 0) => plural(lines, "line", "lines"),
            _ if lines == 0 || lines == matches => found,
            _ => format!("{found} on {}", plural(lines, "line", "lines")),
        }
    }

    /// Says that a file is binary from its NUL byte at `offset` on, under the lines shown
    /// before it, or else under a heading with `path`.
    pub fn binary(&self, out: &mut Vec<u8>, path: Option<&[u8]>, offset: usize) {
        match path {
            Some(path) => self.header(out, path, (1, 1), "binary file matches"),
            None => {
                let offset = grouped(offset);
                let from =
                    format!("{ELLIPSIS} binary from byte {offset} on; -a searches it as text\n");
                self.paint(out, Ink::Quiet, &from);
            }
        }
    }

    /// What the number column shows for `line`.
    fn place(&self, line: &Line) -> String {
        let column = line
            .first_column()
            .filter(|_| self.columns && line.selected);
        let number = self.numbers.then_some(line.number);
        let parts = [number, column, line.offset];
        let parts = parts.into_iter().flatten().map(|part| part.to_string());
        parts.collect::<Vec<_>>().join(":")
    }

    /// The width of a number column with `places`; without any, there is no column.
    pub fn margin_width<'p>(places: impl Iterator<Item = &'p String>) -> usize {
        match places.map(String::len).max().unwrap_or(0) {
            0 => 0,
            width => width.max(NUMBER_WIDTH),
        }
    }

    /// Writes the number column, `width` wide, and the `bar` in its ink that tells a line with
    /// a match from context, with or without color.
    pub fn margin(
        &self,
        out: &mut Vec<u8>,
        width: usize,
        place: &str,
        bar: Option<Ink>,
        url: Option<&str>,
    ) {
        out.extend(iter::repeat_n(b' ', width - place.len()));
        linked(out, url.filter(|_| !place.is_empty()), |out| {
            self.paint(out, Ink::Quiet, place);
        });
        if width > 0 {
            out.push(b' ');
        }
        self.paint(
            out,
            bar.unwrap_or(Ink::Plain),
            if bar.is_some() { BAR } else { " " },
        );
        out.push(b' ');
    }

    /// What starts the other rows of a line, under its margin.
    pub fn lead(&self, width: usize, bar: Option<Ink>) -> Vec<u8> {
        let mut lead = Vec::new();
        self.margin(&mut lead, width, "", bar, None);
        lead
    }

    /// Columns that a margin with a number column `width` wide takes.
    pub fn margin_columns(width: usize) -> usize {
        if width > 0 { width + 3 } else { 2 }
    }

    /// The room for text that starts after `before` columns, of `rows` rows unless the user
    /// set a limit. There is no limit where stdout is no terminal.
    pub fn room(&self, before: usize, rows: usize) -> Option<Room> {
        let columns = self.width?.saturating_sub(before).max(MIN_TEXT);
        Some(self.limit.room(columns, rows))
    }

    /// The room for lines after a number column `width` wide.
    fn line_room(&self, width: usize) -> Option<Room> {
        let room = self.room(Self::margin_columns(width), MOST_ROWS)?;
        Some(match self.limit {
            Limit::Rows => Room {
                most: room.most.max(CUT_LINE),
                whole: room.whole.max(WHOLE_LINE),
                ..room
            },
            Limit::Columns(_) | Limit::None => room,
        })
    }

    /// Writes `text` in `base` ink with `matches` marked, showing control characters as
    /// symbols. Text that is wider than its row wraps; of text wider than all of `room`,
    /// [`excerpts`] are shown, then how many matches they leave out.
    pub fn text(
        &self,
        out: &mut Vec<u8>,
        text: &str,
        matches: &[Match],
        base: Ink,
        (lead, room): (&[u8], Option<Room>),
    ) {
        let glyphs = self.glyphs(text, matches, base, room);
        let Some(room) = room else {
            return draw(out, self.theme, &glyphs);
        };
        let indent = (glyphs.iter())
            .take_while(|glyph| glyph.character == ' ')
            .count();
        let hang = if indent == glyphs.len() { 0 } else { indent }.min(room.columns / 3) + HANG;
        let rows = rows(&glyphs, room.columns, room.columns - hang, prose);
        for (index, row) in rows.into_iter().enumerate() {
            if index > 0 {
                out.push(b'\n');
                out.extend_from_slice(lead);
                out.extend(iter::repeat_n(b' ', hang));
            }
            draw(out, self.theme, &glyphs[row]);
        }
    }

    /// The characters to draw for as much of `text` as `room` has columns for.
    pub fn glyphs(
        &self,
        text: &str,
        matches: &[Match],
        base: Ink,
        room: Option<Room>,
    ) -> Vec<Glyph> {
        let characters: Vec<(usize, char)> = text.char_indices().collect();
        let most = room.map_or(usize::MAX, |room| room.most);
        let Excerpts { shown, hidden } = if room.is_none_or(|room| columns(text) <= room.whole) {
            Excerpts {
                shown: iter::once(0..characters.len()).collect(),
                hidden: 0,
            }
        } else {
            let offsets: Vec<usize> = iter::once(0)
                .chain(characters.iter().scan(0, |column, &(_, character)| {
                    *column += char_columns(character);
                    Some(*column)
                }))
                .collect();
            let index_of = |byte: usize| characters.partition_point(|&(at, _)| at < byte);
            let mut ranges: Vec<_> = (matches.iter())
                .map(|found| {
                    (
                        index_of(found.start)..index_of(found.end),
                        found.pattern_index,
                    )
                })
                .collect();
            ranges.sort_by_key(|(range, _)| (range.start, range.end));
            let reserved = match ranges.len() {
                0 | 1 => 0,
                _ if most < WORDY_ROOM => HIDDEN_NUMBER_ROOM,
                _ => HIDDEN_ROOM,
            };
            let starts_word = |at: usize| {
                let before = at.checked_sub(1).map(|before| characters[before].1);
                before.is_none_or(|before| !before.is_alphanumeric())
            };
            excerpts(&offsets, starts_word, &ranges, most - reserved)
        };
        let quiet = |character| Glyph {
            character,
            ink: Ink::Quiet,
        };
        let spans = match_spans(matches);
        let mut spans = spans.iter().peekable();
        let mut glyphs = Vec::with_capacity(characters.len().min(most));
        let mut written = 0;
        for range in shown {
            if range.start > written {
                glyphs.extend(ELLIPSIS.chars().map(quiet));
            }
            written = range.end;
            for &(byte, character) in &characters[range] {
                while spans.next_if(|(span, _)| span.end <= byte).is_some() {}
                let marked = spans.peek().filter(|(span, _)| span.start <= byte);
                let picture = picture(character).filter(|_| character != '\t');
                let ink = match (marked, picture) {
                    (Some((_, ink)), _) => *ink,
                    (None, Some(_)) => Ink::Quiet,
                    (None, None) => base,
                };
                let (character, times) = match character {
                    '\t' => (' ', TAB_WIDTH),
                    _ => (picture.unwrap_or(character), 1),
                };
                glyphs.extend(iter::repeat_n(Glyph { character, ink }, times));
            }
        }
        if written < characters.len() {
            glyphs.extend(ELLIPSIS.chars().map(quiet));
        }
        if hidden > 0 {
            let hidden = if most < WORDY_ROOM {
                format!(" +{}", grouped(hidden))
            } else {
                format!(" +{}", plural(hidden, "match", "matches"))
            };
            glyphs.extend(hidden.chars().map(quiet));
        }
        glyphs
    }

    /// Writes a file's selected lines and their context under a heading, with a row for each
    /// gap between them.
    pub fn lines(&self, out: &mut Vec<u8>, path: &[u8], lines: &[Line]) {
        let unstyled: Vec<_> = (lines.iter())
            .map(|line| unstyled(line.text, line.matches))
            .collect();
        let lines: Vec<Line> = (lines.iter().zip(&unstyled))
            .map(|(line, unstyled)| line.with(unstyled))
            .collect();
        let selected = || lines.iter().filter(|line| line.selected);
        let matches = selected()
            .map(|line| line.matches.len() - line.carried)
            .sum();
        // With `-o`, a line has a row for each match.
        let mut numbers: Vec<usize> = selected().map(|line| line.number).collect();
        numbers.dedup();
        let found = self.found_in_file(numbers.len(), matches);
        let first = selected().next();
        let first = first.map_or((1, 1), |line| {
            (line.number, line.first_column().unwrap_or(1))
        });
        self.header(out, path, first, &found);

        let links = self.line_links(path);
        let mut places: Vec<String> = lines.iter().map(|line| self.place(line)).collect();
        let width = Self::margin_width(places.iter());
        for index in (1..places.len()).rev() {
            if places[index] == places[index - 1] {
                places[index].clear();
            }
        }
        let row = self.line_room(width);
        let indented = self.reindented(&lines, row.map(|row| row.columns));
        let lines: Vec<Line> = (lines.iter().zip(&indented))
            .map(|(line, indented)| line.with(indented))
            .collect();
        let mut next_place = places.iter();
        let mut last: Option<usize> = None;
        for hunk in lines.chunk_by(|one, other| one.number + 1 >= other.number) {
            let skipped = last.map_or(0, |last| hunk[0].number.saturating_sub(last + 1));
            // Without context, that lines lie between matches goes without saying.
            if skipped > 0 && !hunk.iter().all(|line| line.selected) {
                self.margin(out, width, "", None, None);
                let skipped = plural(skipped, "line", "lines");
                self.paint(out, Ink::Quiet, &format!("{ELLIPSIS} {skipped}"));
                out.push(b'\n');
            }
            last = hunk.last().map(|line| line.number);
            for line in hunk {
                let column = line.first_column().unwrap_or(1);
                let url = links
                    .as_ref()
                    .map(|links| links.to_place(line.number, column));
                let place = next_place.next().map_or("", String::as_str);
                let first = line.matches.iter().min_by_key(|found| found.start);
                let bar = line.selected.then(|| {
                    // Lines selected by `-v` or `NOT` alone have no match to take a color from.
                    first.map_or(Ink::Quiet, |found| Ink::Bar(found.pattern_index))
                });
                self.margin(out, width, place, bar, url.as_deref());
                let base = if line.selected {
                    Ink::Plain
                } else {
                    Ink::Context
                };
                let lead = self.lead(width, bar);
                let room = self.line_room(width);
                self.text(out, line.text, line.matches, base, (&lead, room));
                out.push(b'\n');
            }
        }
    }

    /// The lines whose indentation has to change for rows of `row` columns, with their matches.
    /// Lines keep it relative to all others under the heading: if some don't fit, all lose what
    /// they share, and if what is left takes over a third of a row, each level becomes narrow.
    fn reindented(&self, lines: &[Line], row: Option<usize>) -> Vec<Option<(String, Vec<Match>)>> {
        let mut levels: Vec<usize> = (lines.iter())
            .filter_map(|line| indent_of(line.text).map(|(_, columns)| columns))
            .collect();
        levels.sort_unstable();
        levels.dedup();
        let row = row.filter(|&row| lines.iter().any(|line| columns(line.text) > row));
        let shared = levels.first().copied().unwrap_or(0);
        let deepest = levels.last().map_or(0, |last| last - shared);
        let narrow = (row.map(|row| row / 3))
            .filter(|&most| deepest > most)
            .map(|most| narrowed(&levels, most));
        let new_indent = |indent: usize| match (self.trim, row, &narrow) {
            (true, ..) => 0,
            (_, None, _) => indent,
            (_, _, None) => indent - shared,
            (_, _, Some(narrow)) => narrow[levels.partition_point(|&level| level < indent)],
        };
        let reindented = lines.iter().map(|line| {
            let (len, indent) = indent_of(line.text)?;
            let new = new_indent(indent);
            let moved = |at: usize| {
                if at < len {
                    at.min(new)
                } else {
                    at - len + new
                }
            };
            (new != indent).then(|| {
                let matches = line.matches.iter().map(|found| Match {
                    start: moved(found.start),
                    end: moved(found.end),
                    pattern_index: found.pattern_index,
                });
                let text = format!("{}{}", " ".repeat(new), &line.text[len..]);
                (text, matches.collect())
            })
        });
        reindented.collect()
    }

    /// Writes each match on its own row under a heading.
    pub fn only_matches(&self, out: &mut Vec<u8>, path: &[u8], lines: &[Line]) {
        let mut pieces = Vec::with_capacity(lines.len());
        for line in lines {
            for (index, found) in line.matches.iter().enumerate() {
                let piece = Line {
                    column: Some(line.column.unwrap_or(found.start + 1)),
                    ..*line
                };
                // Without columns, matches after a line's first have nothing to add.
                let place = if index == 0 || self.columns {
                    self.place(&piece)
                } else {
                    String::new()
                };
                pieces.push((piece, *found, place));
            }
        }
        let first = pieces.first().map_or((1, 1), |(piece, ..)| {
            (piece.number, piece.column.unwrap_or(1))
        });
        let lines = lines.iter().filter(|line| !line.matches.is_empty()).count();
        self.header(out, path, first, &self.found_in_file(lines, pieces.len()));
        let links = self.line_links(path);
        let width = Self::margin_width(pieces.iter().map(|(.., place)| place));
        for (piece, found, place) in &pieces {
            let column = piece.column.unwrap_or(1);
            let url = links
                .as_ref()
                .map(|links| links.to_place(piece.number, column));
            let bar = Some(Ink::Bar(found.pattern_index));
            self.margin(out, width, place, bar, url.as_deref());
            let text = String::from_utf8_lossy(&piece.text.as_bytes()[found.start..found.end]);
            let whole = vec![Match {
                start: 0,
                end: text.len(),
                pattern_index: found.pattern_index,
            }];
            let (text, whole) =
                unstyled(&text, &whole).unwrap_or_else(|| (text.into_owned(), whole));
            let room = self.line_room(width);
            let lead = self.lead(width, bar);
            self.text(out, &text, &whole, Ink::Plain, (&lead, room));
            out.push(b'\n');
        }
    }

    /// Writes a file's count before its path, where counts align.
    pub fn count(&self, out: &mut Vec<u8>, path: &[u8], count: usize) {
        let count = grouped(count);
        if !self.headings {
            self.paint(out, Ink::Strong, &count);
            out.push(b'\n');
            return;
        }
        self.paint(out, Ink::Plain, &format!("{count:>COUNT_WIDTH$}  "));
        self.file(out, path);
    }

    /// Writes a matching file's path.
    pub fn file(&self, out: &mut Vec<u8>, path: &[u8]) {
        self.path(out, path, (1, 1));
        out.push(b'\n');
    }

    /// Writes the closing summary: totals in a sentence, then each pattern's matches when
    /// there are several and any matched.
    ///
    /// # Arguments
    ///
    /// * `out` - Receives the summary
    /// * `tally` - What was found
    /// * `patterns` - The patterns as they are shown
    /// * `took` - How long the search took
    /// * `(mode, structured)` - What was printed, and whether files were structured documents
    pub fn summary(
        &self,
        out: &mut Vec<u8>,
        tally: &Tally,
        patterns: &[String],
        took: Duration,
        (mode, structured): (Mode, bool),
    ) {
        let load = |count: &AtomicUsize| count.load(Ordering::Relaxed);
        let totals = Totals {
            matches: load(&tally.matches),
            lines: if structured { 0 } else { load(&tally.lines) },
            matched_files: load(&tally.matched_files),
            files: load(&tally.files),
            errors: load(&tally.errors),
            counts_lines: mode == Mode::Count,
            max_count: self.max_count,
        };
        let mut phrases = totals.phrases();
        if took >= LONG_SEARCH {
            let size = byte_size(tally.bytes.load(Ordering::Relaxed));
            phrases.push((
                Ink::Quiet,
                format!("({size} in {:.1} s)", took.as_secs_f64()),
            ));
        }
        sentence(out, self.theme, self.width, phrases);
        // A legend of zeros, as after `-v`, says nothing that "No matches" does not.
        if patterns.len() > 1 && totals.matches > 0 {
            legend(out, self.theme, self.width, patterns, |index| {
                tally.per_pattern.get(index).map_or(0, load)
            });
        }
    }
}

/// The length of the escape that `text` starts with, if it is one that shows nothing: of a
/// color, a link, a title, a character set, or the cursor.
fn escape_len(text: &str) -> Option<usize> {
    let rest = text.strip_prefix('\x1b')?;
    let len = match rest.as_bytes().first()? {
        b']' => {
            let (end, terminator) = rest.match_indices(['\x07', '\x1b']).next()?;
            let is_whole = terminator == "\x07" || rest[end..].starts_with("\x1b\\");
            is_whole.then_some(end + if terminator == "\x07" { 1 } else { 2 })?
        }
        b'[' => {
            let end = rest[1..].find(|byte: char| !matches!(byte, ' '..='?'))? + 1;
            matches!(rest.as_bytes()[end], b'@'..=b'~').then_some(end + 1)?
        }
        b'(' | b')' => rest
            .as_bytes()
            .get(1)?
            .is_ascii_alphanumeric()
            .then_some(2)?,
        _ => return None,
    };
    Some(1 + len)
}

/// `text` without the escapes that show nothing, as in the logs of many programs, and `matches`
/// in what is left.
///
/// # Returns
///
/// `None` if it has none or a match is in one, which then has to show.
fn unstyled(text: &str, matches: &[Match]) -> Option<(String, Vec<Match>)> {
    let mut plain = String::new();
    // Where each piece of text starts in `text`, and in `plain`.
    let mut pieces = Vec::new();
    let mut copied = 0;
    for escape in memchr_iter(b'\x1b', text.as_bytes()) {
        let Some(len) = escape_len(&text[escape..]).filter(|_| escape >= copied) else {
            continue;
        };
        pieces.push((copied, plain.len()));
        plain.push_str(&text[copied..escape]);
        copied = escape + len;
    }
    if copied == 0 {
        return None;
    }
    pieces.push((copied, plain.len()));
    plain.push_str(&text[copied..]);
    let moved = |at: usize| {
        let next = pieces.partition_point(|&(start, _)| start <= at);
        let (start, plain_start) = pieces[next.saturating_sub(1)];
        let end = pieces.get(next).map_or(plain.len(), |&(_, end)| end);
        (plain_start + at.saturating_sub(start)).min(end)
    };
    let moved: Vec<Match> = (matches.iter())
        .map(|found| Match {
            start: moved(found.start),
            end: moved(found.end),
            pattern_index: found.pattern_index,
        })
        .collect();
    let hidden = (matches.iter().zip(&moved))
        .any(|(found, moved)| found.start < found.end && moved.start == moved.end);
    (!hidden).then_some((plain, moved))
}

/// Where each of the `levels` of indentation goes so that the deepest takes `most` columns, if
/// they fit. Steps too small for a level, as of comments and aligned text, stay as they are.
fn narrowed(levels: &[usize], most: usize) -> Vec<usize> {
    let moved = |level_width: usize, kept: usize| -> Vec<usize> {
        let steps = levels.windows(2).map(|pair| pair[1] - pair[0]);
        let steps = steps.map(|step| if step > kept { level_width } else { step });
        let places = steps.scan(0, |place, step| {
            *place += step;
            Some(*place)
        });
        iter::once(0).chain(places).collect()
    };
    let ways = [(NARROW_LEVEL, SMALL_STEP), (1, SMALL_STEP), (1, 0)];
    let ways = ways.map(|(level_width, kept)| moved(level_width, kept));
    let fits = |places: &Vec<usize>| places.last().is_none_or(|&last| last <= most);
    let [.., narrowest] = &ways;
    (ways.iter().find(|places| fits(places)))
        .unwrap_or(narrowest)
        .clone()
}

/// The whitespace that starts `text`, in bytes and columns, unless there is nothing else.
fn indent_of(text: &str) -> Option<(usize, usize)> {
    let len = text.len() - text.trim_start().len();
    (len < text.len()).then(|| (len, columns(&text[..len])))
}

#[cfg(test)]
mod tests {
    use std::sync::LazyLock;

    use super::*;

    static PLAIN: LazyLock<Theme> = LazyLock::new(Theme::default);
    static MARKED: LazyLock<Theme> = LazyLock::new(Theme::marked);
    static LINKS: LazyLock<LinkFormat> = LazyLock::new(LinkFormat::default);

    fn uncolored() -> Pretty<'static> {
        Pretty {
            theme: &PLAIN,
            links: &LINKS,
            width: None,
            limit: Limit::Rows,
            trim: false,
            several: true,
            max_count: None,
            numbers: true,
            columns: false,
            headings: true,
            values: None,
        }
    }

    /// What `text` shows on one row of `columns`, with each span as `<0:match>`.
    fn cut(text: &str, spans: &[(usize, usize)], columns: usize) -> String {
        let matches: Vec<Match> = (spans.iter())
            .map(|&(start, end)| span(start, end, 0))
            .collect();
        let pretty = Pretty {
            theme: &MARKED,
            ..uncolored()
        };
        let room = Room {
            columns,
            most: columns,
            whole: columns,
        };
        render(|out| pretty.text(out, text, &matches, Ink::Plain, (b"", Some(room))))
            .replace("\x1b[0m", ">")
    }

    fn span(start: usize, end: usize, pattern_index: usize) -> Match {
        Match {
            start,
            end,
            pattern_index,
        }
    }

    fn render(write: impl FnOnce(&mut Vec<u8>)) -> String {
        let mut out = Vec::new();
        write(&mut out);
        String::from_utf8(out).expect("output should be UTF-8")
    }

    #[test]
    fn lines_align_numbers_and_mark_gaps() {
        let first = [span(2, 5, 0)];
        let second = [span(0, 3, 1)];
        let rows = [
            Line::context(1, "a"),
            Line::selected(2, "b hit", &first),
            Line::selected(10, "hit\tx", &second),
            Line::context(11, "b"),
        ];

        let output = render(|out| uncolored().lines(out, b"f.txt", &rows));

        assert_eq!(
            output,
            "f.txt  2 matches\n  1   a\n  2 \u{258e} b hit\n      \u{2026} 7 lines\n 10 \u{258e} hit    x\n 11   b\n"
        );
    }

    #[test]
    fn only_matches_number_each_line_once() {
        let found = [span(0, 3, 0), span(4, 7, 1)];

        let line = Line::selected(3, "hit hit", &found);
        let output = render(|out| uncolored().only_matches(out, b"f", &[line]));

        assert_eq!(
            output,
            "f  2 matches on 1 line\n  3 \u{258e} hit\n    \u{258e} hit\n"
        );
    }

    #[test]
    fn rows_show_only_the_parts_asked_for() {
        let found = [span(2, 5, 0), span(6, 9, 1)];
        let rows = [
            Line::context(9, "a"),
            Line::selected(10, "b hit hit", &found),
        ];
        let bare = Pretty {
            numbers: false,
            headings: false,
            ..uncolored()
        };
        let columns = Pretty {
            columns: true,
            ..uncolored()
        };

        assert_eq!(
            render(|out| bare.lines(out, b"f", &rows)),
            "  a\n\u{258e} b hit hit\n"
        );
        assert_eq!(
            render(|out| columns.lines(out, b"f", &rows)),
            "f  2 matches on 1 line\n   9   a\n10:3 \u{258e} b hit hit\n"
        );
        assert_eq!(
            render(|out| columns.only_matches(out, b"f", &rows[1..])),
            "f  2 matches on 1 line\n10:3 \u{258e} hit\n10:7 \u{258e} hit\n"
        );
    }

    #[test]
    fn narrow_terminals_get_whole_paths_and_wrapped_totals() {
        let narrow = Pretty {
            width: Some(32),
            ..uncolored()
        };
        let tally = Tally::new(2);
        tally.searched(10);
        tally.found(2, [0, 1, 1].into_iter());
        let patterns = [
            "a pattern that takes more than its line has".to_owned(),
            "y".to_owned(),
        ];

        let took = Duration::from_micros(1500);
        let heading = render(|out| {
            narrow.lines(
                out,
                b"some/long/path/to/another/file.rs",
                &[Line::selected(1, "x", &[])],
            );
        });
        let summary = render(|out| {
            narrow.summary(out, &tally, &patterns, took, (Mode::Lines, false));
        });

        assert!(
            heading.starts_with("some/long/path/to/another/file.rs  1 line\n"),
            "{heading}"
        );
        for line in summary.lines() {
            assert!(columns(line) <= 32, "{line}");
        }
        assert_eq!(summary.lines().count(), 4, "{summary}");
    }

    #[test]
    fn long_text_shows_its_start_and_says_what_it_hides() {
        let filler = "a".repeat(40);
        let text = format!("start {}", format!("{filler} hit ").repeat(20));
        let spans: Vec<_> = (text.match_indices("hit"))
            .map(|(start, hit)| (start, start + hit.len()))
            .collect();

        assert_eq!(cut(&text, &spans, 1000).replace("<0:hit>", "hit"), text);
        for room in [50, 60, 70] {
            let some = cut(&text, &spans, room);
            let shown = some.matches("<0:hit>").count();
            assert!(some.starts_with("start"), "{some}");
            assert!(
                some.ends_with(&format!(" +{} matches", 20 - shown)),
                "{some}"
            );
        }
    }

    #[test]
    fn cut_text_never_exceeds_its_room() {
        let text =
            "\u{65e5}\u{672c} a hit \u{65e5}\u{672c}\u{8a9e} and hit\tthen a long hit at the end";
        let spans: Vec<_> = (text.match_indices("hit"))
            .map(|(start, hit)| (start, start + hit.len()))
            .collect();

        for spans in [&spans[..], &[(0, text.len())], &[]] {
            for room in 16..70 {
                let shown = cut(text, spans, room).replace("<0:", "").replace('>', "");
                assert!(!shown.contains('\n'), "{room}: {shown:?}");
                assert!(columns(&shown) <= room, "{room}: {shown:?}");
            }
        }
    }

    #[test]
    fn long_lines_wrap_under_their_text() {
        let pretty = Pretty {
            width: Some(25),
            ..uncolored()
        };
        let lines = [
            Line::selected(1, "        let value = one.two(three);", &[]),
            Line::context(2, "        a context line that is cut"),
        ];

        assert_eq!(
            render(|out| pretty.lines(out, b"f", &lines)),
            "f  1 line\n  1 \u{258e} let value = one.\n    \u{258e}   two(three);\n  2   a context line \n        that is cut\n"
        );
    }

    #[test]
    fn deep_indentation_narrows_by_level() {
        let pretty = Pretty {
            width: Some(29),
            ..uncolored()
        };
        let lines = [
            Line::selected(1, "    fn a() {", &[]),
            Line::selected(2, "\t\t\t\t\tcall(first, second, third);", &[]),
            Line::selected(3, "            }", &[]),
        ];

        assert_eq!(
            render(|out| pretty.lines(out, b"f", &lines)),
            "f  3 lines\n  1 \u{258e} fn a() {\n  2 \u{258e}     call(first, second,\n    \u{258e}        third);\n  3 \u{258e}   }\n"
        );
    }

    #[test]
    fn escapes_that_show_nothing_are_left_out() {
        let text = "\x1b[1;31mERROR\x1b[0m \x1b[36mapi\x1b[0m down\x1b[2J";
        let found = [span(7, 12, 0), span(22, 25, 1)];

        let (plain, moved) = unstyled(text, &found).expect("the text has escapes");

        assert_eq!(plain, "ERROR api down");
        assert_eq!(moved, [span(0, 5, 0), span(6, 9, 1)]);
        assert_eq!(unstyled(text, &[span(2, 6, 0)]), None);
        assert_eq!(unstyled("plain", &[]), None);
        let linked = "see \x1b]8;;https://x.y\x1b\\docs\x1b]8;;\x07";
        let (plain, _) = unstyled(linked, &[]).expect("the text has links");
        assert_eq!(plain, "see docs");
        let (plain, _) = unstyled("\x1b]0;ci\x07\x1b(Bok\x1bc", &[]).expect("the text has a title");
        assert_eq!(plain, "ok\x1bc");
    }

    #[test]
    fn matches_inside_others_show() {
        let matches = [
            span(0, 14, 1),
            span(0, 5, 0),
            span(6, 14, 2),
            span(20, 22, 0),
        ];

        assert_eq!(
            match_spans(&matches),
            [
                (0..5, Ink::Match(0)),
                (5..6, Ink::Match(1)),
                (6..14, Ink::Match(2)),
                (20..22, Ink::Match(0)),
            ]
        );
        assert_eq!(match_spans(&[span(3, 3, 0)]), []);
    }

    #[test]
    fn links_take_no_columns() {
        let linked = b"\x1b]8;;file:///d/f\x1b\\\x1b[2md/\x1b[0mf\x1b]8;;\x1b\\  1 line";

        assert_eq!(visible_columns(linked), "d/f  1 line".len());
    }

    #[test]
    fn control_characters_show_as_pictures() {
        let output = render(|out| {
            uncolored().text(out, "a\u{1}b\u{7f}\u{85}", &[], Ink::Plain, (b"", None))
        });

        assert_eq!(output, "a\u{2401}b\u{2421}\u{fffd}");
    }

    #[test]
    fn summary_totals_the_search_and_each_pattern() {
        let tally = Tally::new(2);
        tally.searched(10);
        tally.searched(2000);
        tally.searched(5);
        tally.found(2, [0, 1, 1].into_iter());
        tally.found(0, iter::empty());
        let took = Duration::from_micros(1500);
        let patterns = ["x".to_owned(), "y".to_owned()];

        let failed = Tally::new(1);
        failed.failed();

        let output =
            render(|out| uncolored().summary(out, &tally, &patterns, took, (Mode::Lines, false)));
        let unmatched = render(|out| {
            uncolored().summary(out, &Tally::new(2), &patterns, took, (Mode::Lines, false))
        });
        let empty = render(|out| uncolored().summary(out, &failed, &[], took, (Mode::Lines, true)));

        assert_eq!(
            output,
            "3 matches on 2 lines in 1 of 3 files\nx  1    y  2\n"
        );
        assert_eq!(unmatched, "No matches\n");
        assert_eq!(empty, "No matches, 1 error\n");
    }

    #[test]
    fn long_searches_say_what_they_took() {
        let tally = Tally::new(1);
        tally.searched(3 << 20);

        let took = Duration::from_millis(1540);
        let output =
            render(|out| uncolored().summary(out, &tally, &[], took, (Mode::Lines, false)));

        assert_eq!(output, "No matches (3.0 MB in 1.5 s)\n");
    }

    #[test]
    fn counts_align_before_their_paths() {
        let output = render(|out| {
            uncolored().count(out, b"a", 1);
            uncolored().count(out, b"b", 1234);
        });

        assert_eq!(output, "      1  a\n  1,234  b\n");
    }

    #[test]
    fn colored_paths_and_lines_link_to_their_files() {
        let mut theme = Theme::default();
        theme.links = true;
        let links = "x://{path}:{line}:{column}"
            .parse()
            .expect("the format is valid");
        let pretty = Pretty {
            theme: &theme,
            links: &links,
            ..uncolored()
        };

        let found = [span(2, 5, 0)];
        let output =
            render(|out| pretty.lines(out, b"/d/f", &[Line::selected(7, "a hit", &found)]));

        assert_eq!(
            output,
            "\u{1b}]8;;x:///d/f:7:3\u{1b}\\/d/f\u{1b}]8;;\u{1b}\\  1 match\n  \u{1b}]8;;x:///d/f:7:3\u{1b}\\7\u{1b}]8;;\u{1b}\\ \u{258e} a hit\n"
        );
    }

    #[test]
    fn sizes_and_counts_are_formatted() {
        assert_eq!(byte_size(512), "512 B");
        assert_eq!(byte_size(1536), "1.5 KB");
        assert_eq!(plural(1, "match", "matches"), "1 match");
        assert_eq!(grouped(999), "999");
        assert_eq!(grouped(1_234_567), "1,234,567");
    }
}
