//! Searching JSON Lines in pieces of whole lines, each on a thread, instead of whole: a search
//! then holds the pieces being searched, and ends at the piece that decides its output.
//!
//! Lines that don't parse are left out of the search and reported. What other lines add to the
//! output can still depend on the whole input: a NUL byte anywhere makes it binary, and values
//! may span lines. So output is held until no piece has either, and an input with a piece that
//! does is searched whole instead.

use std::fs::File;
use std::io::{self, ErrorKind, Read};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};

use anyhow::{Result, anyhow};
use memchr::{memchr, memrchr};
use serde::de::IgnoredAny;

use crate::chunks::{map_chunks, merge_chunks};
use crate::cli::args::Mode;
use crate::cli::pieces::{Binary, CONCURRENT_PIECE_LEN, FIRST_READ_LEN, ReadAt, read_piece_at};
use crate::cli::search::{Emit, FileSearcher, Source, WriteError};
use crate::json_scanner::{STREAM_PROBE_LEN, first_line_holds_value, last_line_holds_value};
use crate::lossy_text;
use crate::searcher::line_split_points;
use crate::{
    SearchError, Searcher, StructuredMatch, StructuredMode, StructuredPredicateHandling,
    count_lines,
};

/// Most bytes a piece of a file reads, unless one line is longer: enough that threads seldom
/// meet in the system's file cache.
const FILE_PIECE_LEN: usize = 1024 * 1024;
/// Fewest bytes a piece of a file reads, unless it is the last.
const MIN_FILE_PIECE_LEN: u64 = 64 * 1024;
/// Pieces a file is split into while they are shorter than the most they read: enough for every
/// thread to stay busy.
const FILE_PIECES: u64 = 64;
/// Bytes read of each end of a file to tell whether it holds JSON Lines, unless the line there
/// is longer.
const END_LEN: usize = 16 * 1024;

/// JSON Lines to search, split into pieces of whole lines.
enum Lines<'a> {
    /// A regular file, read `piece_len` bytes at a time.
    File {
        file: &'a File,
        len: u64,
        piece_len: u64,
    },
    /// All bytes read so far, and where each piece of the last lines starts and the last ends.
    Read(&'a [u8], Vec<usize>),
}

impl Lines<'_> {
    fn piece_count(&self) -> usize {
        match self {
            Self::File { len, piece_len, .. } => len.div_ceil(*piece_len) as usize,
            Self::Read(_, splits) => splits.len() - 1,
        }
    }

    /// The lines of piece `index`, which are none where a long line spans it, and whether they
    /// are the last ones.
    fn piece<'b>(&'b self, index: usize, buffer: &'b mut Vec<u8>) -> io::Result<(&'b [u8], bool)> {
        match self {
            Self::File {
                file,
                len,
                piece_len,
            } => {
                let start = index as u64 * piece_len;
                let segment = start..(start + piece_len).min(*len);
                // Pieces with a NUL byte are searched whole, whatever it does.
                let piece = read_piece_at(file, segment, 0, Binary::Search, buffer)?;
                Ok(piece.map_or((&[], false), |piece| {
                    let end = piece.offset + piece.bytes.len();
                    (piece.bytes, end as u64 >= *len)
                }))
            }
            Self::Read(bytes, splits) => {
                let end = splits[index + 1];
                Ok((&bytes[splits[index]..end], end == bytes.len()))
            }
        }
    }

    /// How many lines of the input come before piece `index`.
    fn lines_before(&self, index: usize) -> usize {
        match self {
            Self::File { .. } => map_chunks(index, |index| {
                self.piece(index, &mut Vec::new())
                    .map_or(0, |(piece, _)| count_lines(piece))
            })
            .into_iter()
            .sum(),
            Self::Read(bytes, splits) => count_lines(&bytes[..splits[index]]),
        }
    }
}

/// Lines that aren't valid JSON, which a search leaves out.
#[derive(Debug, Default)]
struct Skipped {
    count: usize,
    /// The number of the first one, counted from zero, and what is wrong with it.
    first: Option<(usize, String)>,
}

impl Skipped {
    /// Adds the line numbered `line`, which failed to parse for `reason`.
    fn add(&mut self, line: usize, reason: impl FnOnce() -> String) {
        self.count += 1;
        self.first.get_or_insert_with(|| (line, reason()));
    }

    /// Adds the lines `skipped` among those that `lines_before` lines precede.
    fn append(&mut self, skipped: Self, lines_before: impl FnOnce() -> usize) {
        self.count += skipped.count;
        if self.first.is_none() {
            self.first = (skipped.first).map(|(line, reason)| (lines_before() + line, reason));
        }
    }

    /// The error that reports them, if there are any.
    fn into_error(self) -> Option<anyhow::Error> {
        let (line, reason) = self.first?;
        let others = match self.count - 1 {
            0 => String::new(),
            1 => "; 1 more line isn't either".to_owned(),
            more => format!("; {more} more lines aren't either"),
        };
        let number = line + 1;
        Some(anyhow!("line {number} is not valid JSON: {reason}{others}"))
    }
}

/// What searching lines one by one found.
#[derive(Default)]
struct LineByLine<'t> {
    matches: Vec<StructuredMatch<'t>>,
    skipped: Skipped,
    /// The line whose search failed for another reason, which ended it.
    failed: Option<(usize, SearchError)>,
}

/// Searches each line of `text` as if it were alone, up to `most` matches, until one that isn't
/// valid JSON but `goes_on` past its end, given where it starts and ends.
///
/// # Returns
///
/// What was found, or `None` if a line goes on.
fn search_each_line<'t>(
    searcher: &Searcher,
    text: &'t str,
    (most, with_paths): (usize, bool),
    goes_on: impl Fn(Range<usize>) -> bool,
) -> Option<LineByLine<'t>> {
    let mut found = LineByLine::default();
    let mut end = 0;
    for (index, line) in text.split_inclusive('\n').enumerate() {
        let start = end;
        end += line.len();
        let room = most - found.matches.len();
        if room == 0 {
            break;
        }
        if line.trim_ascii().is_empty() {
            continue;
        }
        let matches = match searcher.find_in_json_lines(line, room, with_paths) {
            Some(matches) => Ok(matches),
            None => searcher.find_structured(line),
        };
        match matches {
            Ok(matches) => {
                let matches = matches.into_iter().take(room);
                found.matches.extend(matches.map(|item| moved(item, start)));
            }
            Err(SearchError::StructuredParse { message, .. }) => {
                if goes_on(start..end) {
                    return None;
                }
                (found.skipped).add(index, || match parse(line) {
                    Err(error) => reason(&error),
                    Ok(()) => message,
                });
            }
            Err(error) => {
                found.failed = Some((index, error));
                break;
            }
        }
    }
    Some(found)
}

/// `item`, found in text that starts at `start`.
fn moved(item: StructuredMatch<'_>, start: usize) -> StructuredMatch<'_> {
    StructuredMatch {
        start: item.start + start,
        end: item.end + start,
        ..item
    }
}

fn parse(text: &str) -> serde_json::Result<()> {
    serde_json::from_str::<IgnoredAny>(text).map(|_| ())
}

/// What `error` says is wrong, without the place, which counts from the start of its line.
fn reason(error: &serde_json::Error) -> String {
    let error = error.to_string();
    (error.split(" at line ").next().unwrap_or_default()).to_owned()
}

/// Whether `text`, which isn't a stream of values, is JSON Lines of which some don't parse. In
/// a document cut short, a comma or the end follows a value on a line of its own, so another
/// one after it tells the lines of a log, as does one after a first line that no value starts
/// with.
fn has_json_lines(text: &str) -> bool {
    let mut may_follow = true;
    let lines = text.strip_prefix('\u{feff}').unwrap_or(text).lines();
    for (index, line) in (lines.map(str::trim).filter(|line| !line.is_empty())).enumerate() {
        let has_ends = line.starts_with(['{', '[']) && line.ends_with(['}', ']']);
        let is_whole = has_ends && parse(line).is_ok();
        if is_whole && may_follow {
            return true;
        }
        let goes_on = || parse(line).is_err_and(|error| error.is_eof());
        may_follow = is_whole || (index == 0 && !goes_on());
    }
    false
}

/// Whether a value starts on `line` of `text` that ends on a later one, or may do so past
/// `text` unless that `is_last`.
fn value_goes_on(text: &str, line: Range<usize>, is_last: bool) -> bool {
    let mut values = serde_json::Deserializer::from_str(&text[line.start..]).into_iter();
    match values.next() {
        Some(Ok(IgnoredAny)) => values.byte_offset() > line.len(),
        Some(Err(error)) => error.is_eof() && !is_last,
        None => false,
    }
}

/// Finds the matches in `text`, and in JSON Lines with lines that don't parse, those of the
/// other lines.
///
/// # Returns
///
/// The matches, then what kept some of the text from being searched.
pub fn find_in_documents<'t>(
    searcher: &Searcher,
    text: &'t str,
) -> (Vec<StructuredMatch<'t>>, Option<anyhow::Error>) {
    let error = match searcher.find_structured(text) {
        Ok(found) => return (found, None),
        Err(error) => error,
    };
    let is_json = matches!(&error, SearchError::StructuredParse { mode, .. }
        if *mode == StructuredMode::Json);
    if !is_json || !has_json_lines(text) {
        return (Vec::new(), Some(error.into()));
    }
    let count = (text.len() / CONCURRENT_PIECE_LEN).max(1);
    let splits = line_split_points(text.as_bytes(), count);
    let mut found = Vec::new();
    let mut skipped = Skipped::default();
    let mut failed = None;
    merge_chunks(
        splits.len() - 1,
        |index| {
            let lines = &text[splits[index]..splits[index + 1]];
            search_each_line(searcher, lines, (usize::MAX, true), |_| false).unwrap_or_default()
        },
        |index, piece| {
            if failed.is_some() {
                return;
            }
            let start = splits[index];
            let lines_before = || count_lines(&text.as_bytes()[..start]);
            found.extend((piece.matches).into_iter().map(|item| moved(item, start)));
            failed = (piece.failed)
                .map(|(line, error)| anyhow!("line {}: {error}", lines_before() + line + 1));
            skipped.append(piece.skipped, lines_before);
        },
    );
    let unread = failed.or_else(|| skipped.into_error());
    (found, Some(unread.unwrap_or_else(|| error.into())))
}

/// What the pieces searched so far add up to.
#[derive(Default)]
struct Found {
    /// Matches found.
    count: usize,
    /// The matches as they print, without the file's heading.
    output: Vec<u8>,
    /// Lines searched, if lines are numbered.
    lines: usize,
    skipped: Skipped,
}

/// What one piece holds.
#[derive(Default)]
struct PieceFound {
    count: usize,
    output: Vec<u8>,
    /// Where each match ends in the output, if there may be more than are wanted.
    ends: Vec<usize>,
    skipped: Skipped,
}

/// Numbers the lines of pieces that are searched side by side.
struct Numbering {
    /// How many lines each piece has, once it is read. Pieces are taken in order and count
    /// their lines before anything else, so none waits long for those before it.
    counts: Vec<OnceLock<usize>>,
    /// How many lines come before each piece, as far as asked for.
    starts: Mutex<Vec<usize>>,
}

impl Numbering {
    /// Numbers `piece_count` pieces, the first of which `lines_before` lines precede.
    fn new(piece_count: usize, lines_before: usize) -> Self {
        Self {
            counts: (0..piece_count).map(|_| OnceLock::new()).collect(),
            starts: Mutex::new(vec![lines_before]),
        }
    }

    /// How many lines come before piece `index`, once the pieces before it are read.
    fn lines_before(&self, index: usize) -> usize {
        let mut starts = self.starts.lock().unwrap_or_else(PoisonError::into_inner);
        while starts.len() <= index {
            let last = starts.len() - 1;
            let start = starts[last] + self.counts[last].wait();
            starts.push(start);
        }
        starts[index]
    }
}

/// How a search goes through its input.
#[derive(Clone, Copy)]
struct Search<'a> {
    name: &'a [u8],
    searcher: &'a Searcher,
    binary: Binary,
    /// Most matches wanted, after which the search ends.
    most: usize,
    /// Whether the input is known to be JSON Lines, so that lines that don't parse are left out.
    skips: bool,
    /// Whether the input ends with the last piece.
    ends: bool,
}

impl FileSearcher<'_> {
    /// Searches `source` in pieces if it holds JSON Lines and that gives the output that
    /// searching it whole gives. The search ends once it has the matches it needs, so what is
    /// wrong with later lines goes unnoticed.
    ///
    /// Lines that don't parse are an error once the others' output is written.
    ///
    /// # Arguments
    ///
    /// * `source` - The input, of which a regular file's reader is left as it is
    /// * `bytes` - Takes the bytes read from any other input
    /// * `out` - Takes the output that `emit` doesn't
    /// * `emit` - Receives the values found
    ///
    /// # Returns
    ///
    /// Whether the input counts as a success for the exit status, or `None` if it has to be
    /// searched whole.
    ///
    /// # Errors
    ///
    /// Returns the error of a failed read of an input that isn't a regular file, one that tells
    /// of lines that don't parse, or a [`WriteError`] if `emit` fails.
    pub fn search_json_lines<R: Read>(
        &self,
        source: &mut Source<'_, R>,
        bytes: &mut Vec<u8>,
        out: &mut Vec<u8>,
        emit: Option<Emit<'_>>,
    ) -> Result<Option<bool>> {
        let handling = self.searcher.config().structured_predicate_handling();
        let most = match self.mode {
            Mode::Quiet | Mode::FilesWithMatches | Mode::FilesWithoutMatch => 1,
            Mode::Lines | Mode::OnlyMatching | Mode::Count | Mode::CountMatches => usize::MAX,
        }
        .min(self.selection.max_count.unwrap_or(usize::MAX));
        if !self.structured
            || self.pretty.is_some()
            || self.detail.is_some()
            || handling == StructuredPredicateHandling::Error
            || most == 0
        {
            return Ok(None);
        }
        let found = match (source.file, source.len) {
            (Some(file), Some(len)) => {
                let most_len = source.piece_len.min(FILE_PIECE_LEN) as u64;
                (len > 2 * most_len)
                    .then_some(Lines::File {
                        file,
                        len,
                        piece_len: (len / FILE_PIECES).max(MIN_FILE_PIECE_LEN).min(most_len),
                    })
                    .and_then(|lines| self.search_file(source, &lines, most))
            }
            (_, None) if most < usize::MAX => self.search_arriving(source, bytes, most)?,
            _ => None,
        };
        let Some(found) = found else {
            return Ok(None);
        };
        let matched = match self.mode {
            Mode::Quiet | Mode::FilesWithMatches | Mode::FilesWithoutMatch => {
                self.write_presence(source.name, found.count > 0, out)
            }
            Mode::Count | Mode::CountMatches => self.write_count(source.name, found.count, out),
            Mode::Lines | Mode::OnlyMatching => {
                if found.count > 0 {
                    self.printer.heading(out, source.name);
                    match emit {
                        Some(emit) => {
                            emit(out)
                                .and_then(|()| emit(&found.output))
                                .map_err(WriteError)?;
                            out.clear();
                        }
                        None => out.extend_from_slice(&found.output),
                    }
                }
                found.count > 0
            }
        };
        found.skipped.into_error().map_or(Ok(Some(matched)), Err)
    }

    /// The searcher of the input `name`, which starts with `head`, if it reads JSON.
    fn json_searcher(&self, name: &[u8], head: &[u8]) -> Option<&Searcher> {
        let searcher = self.searcher_for(name, &lossy_text(head)).ok()?;
        (searcher.config().structured_mode() == Some(StructuredMode::Json)).then_some(searcher)
    }

    /// Searches a regular file for up to `most` matches.
    ///
    /// # Returns
    ///
    /// What was found, or `None` if the file has to be searched whole, which also tells of a
    /// failed read.
    fn search_file<R>(
        &self,
        source: &Source<'_, R>,
        lines: &Lines<'_>,
        most: usize,
    ) -> Option<Found> {
        let (file, len) = (source.file?, source.len?);
        let read_end = |is_last: bool| {
            let mut end = Vec::new();
            for end_len in [END_LEN, STREAM_PROBE_LEN] {
                let end_len = len.min(end_len as u64);
                let start = if is_last { len - end_len } else { 0 };
                end.resize(end_len as usize, 0);
                let mut reader = ReadAt {
                    file,
                    offset: start,
                };
                reader.read_exact(&mut end).ok()?;
                if memchr(b'\n', end.trim_ascii()).is_some() {
                    break;
                }
            }
            Some(end)
        };
        let head = read_end(false)?;
        // A line cut there doesn't parse, and takes long to try.
        let head_lines = memrchr(b'\n', &head).map_or(&[][..], |line_feed| &head[..line_feed]);
        let search = Search {
            name: source.name,
            searcher: self.json_searcher(source.name, &head)?,
            binary: source.binary,
            most,
            skips: has_json_lines(&lossy_text(head_lines)),
            ends: true,
        };
        if !search.skips
            && !first_line_holds_value(&head, STREAM_PROBE_LEN)
            && !last_line_holds_value(&read_end(true)?, STREAM_PROBE_LEN)
        {
            return None;
        }
        let mut found = Found::default();
        let count = lines.piece_count();
        // The first piece often decides a search for a few matches, which then needs no thread.
        let alone = usize::from(most < usize::MAX);
        let is_plain = self.search_pieces(search, lines, 0..alone, &mut found)
            && (found.count == most || self.search_pieces(search, lines, alone..count, &mut found));
        is_plain.then_some(found)
    }

    /// Searches an input that can't be read again for up to `most` matches as its lines
    /// arrive, keeping what it reads in `bytes`.
    ///
    /// # Returns
    ///
    /// What was found, or `None` if the input has to be searched whole.
    ///
    /// # Errors
    ///
    /// Returns the error of a failed read.
    fn search_arriving<R: Read>(
        &self,
        source: &mut Source<'_, R>,
        bytes: &mut Vec<u8>,
        most: usize,
    ) -> io::Result<Option<Found>> {
        /// Lines that tell JSON Lines even if the first one doesn't parse.
        const TELLING_LINES: usize = 3;

        let mut found = Found::default();
        let mut searcher = None;
        let mut skips = false;
        let mut searched = 0;
        loop {
            // Reading as much again as before gives long inputs pieces that threads share.
            let ended =
                append_arriving(&mut source.reader, bytes.len().max(FIRST_READ_LEN), bytes)?;
            let end = if ended {
                bytes.len()
            } else {
                match memrchr(b'\n', &bytes[searched..]) {
                    Some(line_feed) => searched + line_feed + 1,
                    None => continue,
                }
            };
            let lines = &bytes[searched..end];
            if searcher.is_none() && !ended {
                skips = has_json_lines(&lossy_text(lines));
                if skips || first_line_holds_value(lines, STREAM_PROBE_LEN) {
                    searcher = self.json_searcher(source.name, lines);
                } else if count_lines(lines) < TELLING_LINES {
                    continue;
                }
            }
            let Some(searcher) = searcher else {
                return Ok(None);
            };
            let search = Search {
                name: source.name,
                searcher,
                binary: source.binary,
                most,
                skips,
                ends: ended,
            };
            let count = (lines.len() / CONCURRENT_PIECE_LEN).max(1);
            let mut splits = line_split_points(lines, count);
            splits.iter_mut().for_each(|split| *split += searched);
            let lines = Lines::Read(&bytes[..end], splits);
            if !self.search_pieces(search, &lines, 0..lines.piece_count(), &mut found) {
                return Ok(None);
            }
            if ended || found.count == most {
                return Ok(Some(found));
            }
            searched = end;
        }
    }

    /// Searches the `pieces` of `lines` on the pool and adds what they hold to `found`, until
    /// it has the most matches wanted.
    ///
    /// # Returns
    ///
    /// Whether that is what searching the whole input finds in them.
    fn search_pieces(
        &self,
        search: Search<'_>,
        lines: &Lines<'_>,
        pieces: Range<usize>,
        found: &mut Found,
    ) -> bool {
        let numbers = self.prints_lines() && self.printer.line_number;
        let numbering = numbers.then(|| Numbering::new(pieces.len(), found.lines));
        let buffers = Mutex::new(Vec::<Vec<u8>>::new());
        let lock = || buffers.lock().unwrap_or_else(PoisonError::into_inner);
        let ended = AtomicBool::new(false);
        let search_piece = |index: usize| {
            let mut buffer = lock().pop().unwrap_or_default();
            let piece = if ended.load(Ordering::Relaxed) {
                Ok((&[][..], false))
            } else {
                lines.piece(pieces.start + index, &mut buffer)
            };
            if let Some(numbering) = &numbering {
                let count = || piece.as_ref().map_or(0, |(piece, _)| count_lines(piece));
                numbering.counts[index].get_or_init(count);
            }
            let lines_before =
                || (numbering.as_ref()).map_or(0, |numbering| numbering.lines_before(index));
            let found = (piece.ok()).and_then(|(piece, is_last)| {
                self.search_piece(search, (piece, is_last && search.ends), lines_before)
            });
            lock().push(buffer);
            found
        };
        let mut is_plain = true;
        // The piece of the first line left out, if it is one of these.
        let mut first_skipped = None;
        let mut add = |index, piece: Option<PieceFound>| {
            if ended.load(Ordering::Relaxed) {
                return;
            }
            match piece {
                Some(piece) => {
                    if found.skipped.first.is_none() && piece.skipped.first.is_some() {
                        first_skipped = Some(pieces.start + index);
                    }
                    found.add(piece, search.most);
                }
                None => is_plain = false,
            }
            ended.store(!is_plain || found.count == search.most, Ordering::Relaxed);
        };
        if pieces.len() == 1 {
            // The pool, which this doesn't need, may not have started.
            add(0, search_piece(0));
        } else {
            merge_chunks(pieces.len(), search_piece, add);
        }
        if let Some(numbering) = &numbering {
            found.lines = numbering.lines_before(pieces.len());
        }
        if let Some((index, (line, _))) = first_skipped.zip(found.skipped.first.as_mut()) {
            *line += lines.lines_before(index);
        }
        is_plain
    }

    /// Searches `piece`, the last of the input if `is_last`, which as many lines precede as
    /// `lines_before` tells.
    ///
    /// # Returns
    ///
    /// What it holds, or `None` if only a search of the whole input tells.
    fn search_piece(
        &self,
        search: Search<'_>,
        (piece, is_last): (&[u8], bool),
        lines_before: impl FnOnce() -> usize,
    ) -> Option<PieceFound> {
        if search.binary != Binary::Search && memchr(0, piece).is_some() {
            return None;
        }
        let text = lossy_text(piece);
        let prints = self.prints_lines();
        let (searcher, most) = (search.searcher, search.most);
        let (matches, skipped) = match searcher.find_in_json_lines(&text, most, prints) {
            Some(matches) => (matches, Skipped::default()),
            None if search.skips => {
                let goes_on = |line| value_goes_on(&text, line, is_last);
                let found = search_each_line(searcher, &text, (most, prints), goes_on)?;
                // Lines that parse alone but not together leave the error to the whole input.
                let is_told = found.failed.is_none() && found.skipped.count > 0;
                is_told.then_some((found.matches, found.skipped))?
            }
            None => return None,
        };
        let mut found = PieceFound {
            count: matches.len(),
            skipped,
            ..PieceFound::default()
        };
        if prints && !matches.is_empty() {
            let PieceFound { output, ends, .. } = &mut found;
            let text = (&*text, lines_before());
            self.write_values(search.name, text, &matches, output, |end| {
                if search.most < usize::MAX {
                    ends.push(end);
                }
            });
        }
        Some(found)
    }
}

/// Appends some `len` bytes to `bytes`, fewer when a line has ended and a short read shows that
/// the input has no more to give for now. Returns whether the input ended.
fn append_arriving(reader: &mut impl Read, len: usize, bytes: &mut Vec<u8>) -> io::Result<bool> {
    /// Most bytes read at once, which are zeroed before.
    const MOST_READ: usize = 1024 * 1024;
    /// A read shorter than any pipe's buffer.
    const SHORT_READ: usize = 4 * 1024;

    let from = bytes.len();
    // A pipe that is kept full gives reads of any length, which would make for pieces too short
    // to share among threads. That only costs little at the start.
    let short_read = if from < MOST_READ {
        FIRST_READ_LEN
    } else {
        SHORT_READ
    };
    let mut filled = from;
    let ended = loop {
        if filled == bytes.len() {
            bytes.resize(filled + len.min(MOST_READ), 0);
        }
        let read = match reader.read(&mut bytes[filled..]) {
            Ok(0) => break Ok(true),
            Ok(read) => read,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => break Err(error),
        };
        filled += read;
        let paused = read < short_read && filled < bytes.len();
        if filled - from >= len || (paused && memchr(b'\n', &bytes[from..filled]).is_some()) {
            break Ok(false);
        }
    };
    bytes.truncate(filled);
    ended
}

impl Found {
    /// Adds what the next piece holds, up to `most` matches in all.
    fn add(&mut self, mut piece: PieceFound, most: usize) {
        let room = most - self.count;
        if piece.count > room {
            piece.count = room;
            piece
                .output
                .truncate(piece.ends.get(room - 1).copied().unwrap_or(0));
        }
        self.count += piece.count;
        self.output.append(&mut piece.output);
        // Lines before the piece are added once it is known to have the first one.
        self.skipped.append(piece.skipped, || 0);
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;
    use crate::SearchConfig;
    use crate::cli::args::Selection;
    use crate::cli::printer::Printer;

    const PATTERNS: [&[&str]; 5] = [
        &["$.type"],
        &["$..id", "$.type"],
        &["$.type == \"b\""],
        &["b"],
        &["$.id=7"],
    ];

    fn searcher(patterns: &[&str]) -> Searcher {
        let config = SearchConfig::builder()
            .structured_mode(Some(StructuredMode::Json))
            .build();
        Searcher::new(patterns, config).expect("the patterns parse")
    }

    fn files(searcher: &Searcher, mode: Mode, max_count: Option<usize>) -> FileSearcher<'_> {
        FileSearcher {
            searcher,
            selection: Selection {
                invert: false,
                whole_line: false,
                max_count,
                text: false,
                binary: false,
            },
            mode,
            include_zero: true,
            context: (0, 0),
            printer: Printer {
                with_filename: true,
                heading: true,
                line_number: true,
                column: true,
                null: false,
                color: false,
            },
            pretty: None,
            each: &[],
            fields: None,
            tally: None,
            structured: true,
            formats: None,
            detail: None,
            report: None,
            line_local: true,
        }
    }

    /// The output of a search, and whether it succeeded or what kept text from being searched.
    type Searched = (String, Result<bool, String>);

    /// Searches `text` whole.
    fn search_whole(files: &FileSearcher, text: &[u8], binary: Binary) -> Searched {
        let mut out = Vec::new();
        let matched = (files.search(b"t", &mut text.to_vec(), binary, &mut out))
            .map(|(matched, _)| matched)
            .map_err(|error| error.to_string());
        (String::from_utf8_lossy(&out).into_owned(), matched)
    }

    /// Searches `reader`, or the file at `path` in pieces of `piece_len` bytes; `None` if it is
    /// left to be searched whole.
    fn search_in_pieces(
        files: &FileSearcher,
        reader: impl Read,
        file: Option<(&File, u64)>,
        (binary, piece_len): (Binary, usize),
    ) -> Option<Searched> {
        let mut source = Source {
            name: b"t",
            reader,
            len: file.map(|(_, len)| len),
            file: file.map(|(file, _)| file),
            binary,
            piece_len,
            parallel: true,
            live: file.is_none(),
        };
        let mut out = Vec::new();
        let matched = files
            .search_json_lines(&mut source, &mut Vec::new(), &mut out, None)
            .map_err(|error| error.to_string())
            .transpose()?;
        Some((String::from_utf8_lossy(&out).into_owned(), matched))
    }

    fn temporary_file(content: &[u8]) -> tempfile::NamedTempFile {
        let mut file = tempfile::NamedTempFile::new().expect("create a temporary file");
        file.write_all(content).expect("write the temporary file");
        file
    }

    fn lines() -> String {
        (0..40)
            .map(|id| {
                let kind = ["a", "b", "caf\u{e9} b"][id % 3];
                let pad = "x".repeat(id * 7 % 31);
                format!("{{\"id\":{id},\"type\":\"{kind}\",\"in\":[{{\"id\":\"{pad}\"}}]}}\n")
            })
            .collect()
    }

    /// Gives at most `step` bytes at a time, like a pipe.
    struct Arriving<'a> {
        rest: &'a [u8],
        step: usize,
        read: usize,
    }

    impl Read for &mut Arriving<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let len = self.step.min(buffer.len()).min(self.rest.len());
            buffer[..len].copy_from_slice(&self.rest[..len]);
            self.rest = &self.rest[len..];
            self.read += len;
            Ok(len)
        }
    }

    #[test]
    fn pieces_give_the_output_of_the_whole_input_or_leave_it() {
        let plain = lines();
        let (start, end) = plain.split_at(plain.len() / 2);
        let start = &start[..start.rfind('\n').expect("the half has lines") + 1];
        let with = |middle: &str| format!("{start}{middle}{end}").into_bytes();
        let end_line = &end[end.find('\n').expect("the half has lines") + 1..];
        let with_line = |middle: &str| format!("{start}{middle}\n{end_line}").into_bytes();
        let long = format!("{{\"type\":\"{}b\",\"id\":7}}", "y".repeat(900));
        // Each input, and whether pieces of any length can tell what it holds.
        let inputs: Vec<(Vec<u8>, bool)> = vec![
            (plain.clone().into_bytes(), true),
            (plain.trim_end().into(), true),
            (plain.replace('\n', "\r\n").into(), true),
            (plain.replace('\n', "\n\n \n").into(), true),
            (with_line(&long), true),
            (with_line("{\"id\":7} {\"type\":\"b\"} [1] \"b\" 7"), true),
            (with_line("{\n\"type\": \"b\",\n\"id\": 7\n}"), false),
            (with_line("{\"type\":\"b\",\"id\":7"), false),
            (with_line("{\"type\":\"b\"}}"), true),
            (with_line("{ { ] }\n}"), false),
            (with_line("oops"), true),
            (format!("oops\n{plain}").into(), true),
            (format!("{plain}{{\"type\":\"b\",\"in\":[").into(), true),
            (format!("in\":[]}}\n{end_line}oops\n\n[1,\n").into(), false),
            (format!("banner\nof two lines\n{plain}oops").into(), true),
            (with("\u{feff}"), false),
            (format!("\u{feff}{plain}").into(), false),
            (
                format!("[{}]", plain.trim_end().replace('\n', ",\n")).into(),
                false,
            ),
            (
                format!("[{}]", plain.trim_end().replace('\n', ",")).into(),
                false,
            ),
            (plain.replace(',', ",\n").into(), false),
        ];
        let modes = [
            Mode::Lines,
            Mode::Count,
            Mode::CountMatches,
            Mode::FilesWithMatches,
            Mode::FilesWithoutMatch,
        ];
        for (input, (text, is_plain)) in inputs.iter().enumerate() {
            let file = temporary_file(text);
            let len = text.len() as u64;
            for patterns in PATTERNS {
                let searcher = searcher(patterns);
                for mode in modes {
                    let files = files(&searcher, mode, None);
                    let whole = search_whole(&files, text, Binary::Search);
                    for piece_len in [1, 7, 50, 64, 333, 1000] {
                        let how = (Binary::Search, piece_len);
                        let path = Some((file.as_file(), len));

                        let found = search_in_pieces(&files, io::empty(), path, how);

                        let case = format!("{input} {patterns:?} {mode:?} {piece_len}");
                        let full = matches!(mode, Mode::Lines | Mode::Count | Mode::CountMatches);
                        assert!(!full || !is_plain || found.is_some(), "{case}");
                        // A search that ends early misses what is wrong with later lines.
                        match found {
                            Some(found) if full || whole.1.is_ok() => {
                                assert_eq!(found, whole, "{case}");
                            }
                            Some((output, matched)) => {
                                assert_eq!(output, whole.0, "{case}");
                                assert!(matched.is_ok() || whole.1.is_err(), "{case}");
                            }
                            None => {}
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn matches_past_the_most_wanted_are_left_out() {
        let text = lines();
        let file = temporary_file(text.as_bytes());
        for patterns in PATTERNS {
            let searcher = searcher(patterns);
            for most in [1, 2, 5, 39, 1000] {
                for mode in [Mode::Lines, Mode::Count] {
                    let files = files(&searcher, mode, Some(most));
                    let whole = Some(search_whole(&files, text.as_bytes(), Binary::Search));
                    for piece_len in [1, 50, 333, 1000] {
                        let path = Some((file.as_file(), text.len() as u64));
                        let how = (Binary::Search, piece_len);

                        let found = search_in_pieces(&files, io::empty(), path, how);

                        assert_eq!(found, whole, "{patterns:?} {most} {mode:?} {piece_len}");
                    }
                    for step in [1, 90, 5000] {
                        let mut arriving = Arriving {
                            rest: text.as_bytes(),
                            step,
                            read: 0,
                        };
                        let how = (Binary::Search, CONCURRENT_PIECE_LEN);

                        let found = search_in_pieces(&files, &mut arriving, None, how);

                        // What arrives at once is searched whole.
                        assert!(found == whole || (found.is_none() && step == 5000));
                    }
                }
            }
        }
    }

    #[test]
    fn arriving_lines_are_read_up_to_the_one_that_decides() {
        let searcher = searcher(&["$.type == \"b\""]);
        let text = format!("{}{{\"id\":", lines());
        let mut arriving = Arriving {
            rest: text.as_bytes(),
            step: 16,
            read: 0,
        };
        let files = files(&searcher, Mode::Lines, Some(1));

        let found = search_in_pieces(&files, &mut arriving, None, (Binary::Notice, 1));

        assert_eq!(found, Some(("t\n2:16:$.type:\"b\"\n".to_owned(), Ok(true))));
        assert!(arriving.read < 200, "{}", arriving.read);
    }

    #[test]
    fn the_first_or_last_line_tells_that_a_file_holds_json_lines() {
        let searcher = searcher(&["$.type"]);
        let files = files(&searcher, Mode::Count, None);
        // Longer than what is first read of each end.
        let long = format!("{{\"id\":\"{}\"}}\n", "z".repeat(END_LEN + 5000));
        let plain = lines();
        for (text, is_told) in [
            (format!("{long}{plain}"), true),
            (format!("{plain}{long}"), true),
            (format!("{long}{plain}{long}"), true),
            (format!("[1,\n{long}]\n"), false),
        ] {
            let file = temporary_file(text.as_bytes());
            let path = Some((file.as_file(), text.len() as u64));

            let found = search_in_pieces(&files, io::empty(), path, (Binary::Search, 100));

            let whole = Some(search_whole(&files, text.as_bytes(), Binary::Search));
            assert_eq!(found, whole.filter(|_| is_told));
        }
    }

    #[test]
    fn a_nul_byte_leaves_the_input_to_be_searched_whole() {
        let searcher = searcher(&["$.type"]);
        let text = format!("{}{{\"type\":\"\0\"}}\n", lines());
        let file = temporary_file(text.as_bytes());
        let path = Some((file.as_file(), text.len() as u64));
        let search = |mode, binary| {
            let files = files(&searcher, mode, None);
            let found = search_in_pieces(&files, io::empty(), path, (binary, 100));
            (found, Some(search_whole(&files, text.as_bytes(), binary)))
        };

        let (found, whole) = search(Mode::Count, Binary::Search);
        assert_eq!(found, whole);
        assert_eq!(search(Mode::Lines, Binary::Notice).0, None);
        assert_eq!(search(Mode::Count, Binary::Quit).0, None);
    }
}
