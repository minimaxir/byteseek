//! Searching one file's bytes and formatting what it selects.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read};
use std::mem;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use bstr::ByteSlice;
use memchr::{memchr, memrchr_iter};
use smallvec::SmallVec;

use crate::chunks::map_chunks;
use crate::cli::args::{Mode, Selection};
use crate::cli::detail::{self, Detail, Detailed, FileTotals};
use crate::cli::json_lines::find_in_documents;
pub use crate::cli::pieces::Binary;
use crate::cli::pieces::{
    CONCURRENT_PIECE_LEN, FIRST_READ_LEN, Nuls, Piece, Pieces, SHARED_PIECE_LEN, read_piece_at,
};
use crate::cli::pretty::{Line, LineStarts, Pretty, Tally};
use crate::cli::printer::{CONTEXT_SEPARATOR, MATCH_SEPARATOR, Printer};
use crate::cli::records::{Fields, Found};
use crate::cli::report::Report;
use crate::matcher::terminated_line_content_end;
use crate::searcher::line_split_points;
use crate::{
    LineMatch, LineVisit, Match, MatchedLine, SearchError, Searcher, StructuredMatch,
    StructuredMode, Watch, Watched, count_lines, line_end_from, lossy_text,
};

/// A selected line: zero-based index, searched text, and matches. Inverted selections have
/// neither text nor matches.
struct Selected<'a> {
    index: usize,
    line: Option<&'a [u8]>,
    matches: SmallVec<[Match; 2]>,
}

impl<'a> Selected<'a> {
    fn text(&self) -> Cow<'a, str> {
        lossy_text(self.line.unwrap_or_default())
    }
}

/// The original bytes of a file's lines, `\r` included, which are printed in place of the
/// searched text as ripgrep prints them.
enum RawLines<'a> {
    /// The searched text borrows these bytes, so a line's address gives its position in them.
    Borrowed {
        bytes: &'a [u8],
        /// The index and start of the line after the one last read, at first the first line
        /// that no earlier piece held.
        next: (usize, usize),
    },
    /// Every line, for inverted selections and text with replaced bytes.
    Indexed(Vec<&'a [u8]>),
}

impl<'a> RawLines<'a> {
    fn new(piece: &Piece<'a>, indexed: bool) -> Self {
        if !indexed {
            return Self::Borrowed {
                bytes: piece.bytes,
                next: (piece.kept_lines, piece.new_start),
            };
        }
        Self::Indexed(
            (piece.bytes)
                .lines_with_terminator()
                .map(|line| line.strip_suffix(b"\n").unwrap_or(line))
                .collect(),
        )
    }

    fn len(&self) -> usize {
        match self {
            Self::Borrowed { .. } => 0,
            Self::Indexed(lines) => lines.len(),
        }
    }

    /// The bytes of line `index`, whose searched text is `line` if it was matched; any other
    /// line must follow the one last read or moved to.
    fn get(&mut self, index: usize, line: Option<&[u8]>) -> &'a [u8] {
        match self {
            Self::Indexed(lines) => lines[index],
            Self::Borrowed { bytes, next } => {
                let (start, len) =
                    line.map_or((next.1, 0), |line| (offset_in(bytes, line), line.len()));
                let end = line_end_from(bytes, start + len);
                *next = (index + 1, end + 1);
                &bytes[start..end]
            }
        }
    }

    /// Moves to line `index`, unless it is next, back from the matched line that `after` finds
    /// past it.
    fn move_to<'l>(&mut self, index: usize, after: impl FnOnce() -> Option<(usize, &'l [u8])>) {
        if let Self::Borrowed { bytes, next } = self
            && next.0 != index
            && let Some((after, line)) = after()
        {
            // Going back, the line feed that ends the line before `index` comes after those of
            // the lines between.
            let start = memrchr_iter(b'\n', &bytes[..offset_in(bytes, line)])
                .nth(after - index)
                .map_or(0, |line_feed| line_feed + 1);
            *next = (index, start);
        }
    }
}

/// Where `line`, a part of `bytes`, starts in them.
fn offset_in(bytes: &[u8], line: &[u8]) -> usize {
    line.as_ptr() as usize - bytes.as_ptr() as usize
}

/// A row of a file's line output before it is rendered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    /// Lines were skipped between groups with context.
    Gap,
    /// A context line, by index.
    Context(usize),
    /// A selected line, by position in the selection.
    Selected(usize),
}

/// Selected lines laid out among their context, to write.
#[derive(Clone, Copy)]
struct Laid<'l, 'a> {
    selected: &'l [Selected<'a>],
    /// Lines selected past `--max-count`, which print as selected where they are context.
    past_max: &'l [Selected<'a>],
    slots: &'l [Slot],
}

/// Places selected lines among their context, piece by piece, merging context that overlaps
/// and marking gaps between groups. Line indexes count from the start of the file.
#[derive(Debug, Default)]
struct Layout {
    /// One past the last line laid out.
    written_end: Option<usize>,
    /// One past the last line of after-context owed.
    after_end: usize,
}

impl Layout {
    /// Lays out `selected` groups of lines with `before` and `after` lines of context, taking
    /// context from the lines `lines` spans, then the after-context owed within them.
    fn place(
        &mut self,
        selected: impl ExactSizeIterator<Item = Range<usize>>,
        (before, after): (usize, usize),
        lines: Range<usize>,
    ) -> Vec<Slot> {
        let mut slots = Vec::with_capacity(selected.len());
        for (position, group) in selected.enumerate() {
            self.flush_after_context(group.start, &mut slots);
            let before_start = group
                .start
                .saturating_sub(before)
                .max(self.written_end.unwrap_or(0))
                .max(lines.start);
            if (before > 0 || after > 0) && self.written_end.is_some_and(|end| before_start > end) {
                slots.push(Slot::Gap);
            }
            slots.extend((before_start..group.start).map(Slot::Context));
            slots.push(Slot::Selected(position));
            self.written_end = Some(group.end);
            self.after_end = group.end.saturating_add(after);
        }
        self.flush_after_context(lines.end, &mut slots);
        slots
    }

    /// Lays out the after-context owed before line `end`.
    fn flush_after_context(&mut self, end: usize, slots: &mut Vec<Slot>) {
        let from = self.written_end.unwrap_or(0);
        let to = self.after_end.min(end);
        if to > from {
            slots.extend((from..to).map(Slot::Context));
            self.written_end = Some(to);
        }
    }

    /// Whether after-context is still owed past the lines laid out.
    fn owes_context(&self) -> bool {
        self.after_end > self.written_end.unwrap_or(0)
    }
}

/// A searcher per structured format, for structured patterns given without `--parse`: each
/// file is parsed in the format its extension names.
#[derive(Debug)]
pub struct FormatSearchers {
    json: Searcher,
    yaml: Searcher,
    toml: Searcher,
}

impl FormatSearchers {
    /// Compiles the patterns once per format.
    ///
    /// # Arguments
    ///
    /// * `build` - Compiles the patterns for one structured mode
    ///
    /// # Errors
    ///
    /// Returns the first compilation error.
    pub fn new(
        build: impl Fn(StructuredMode) -> Result<Searcher, SearchError>,
    ) -> Result<Self, SearchError> {
        Ok(Self {
            json: build(StructuredMode::Json)?,
            yaml: build(StructuredMode::Yaml)?,
            toml: build(StructuredMode::Toml)?,
        })
    }

    /// The searcher for the format the extension of `path` names.
    fn for_path(&self, path: &[u8]) -> Option<&Searcher> {
        Some(match StructuredMode::of_path(path)? {
            StructuredMode::Json => &self.json,
            StructuredMode::Yaml => &self.yaml,
            StructuredMode::Toml => &self.toml,
        })
    }
}

/// Writing output failed, which ends the whole search instead of one input's.
#[derive(Debug, thiserror::Error)]
#[error("failed to write output")]
pub struct WriteError(#[source] pub io::Error);

/// Receives an input's output as its search finds it, on whichever thread finds it.
pub type Emit<'e> = &'e mut (dyn FnMut(&[u8]) -> io::Result<()> + Send);

/// An input searched in pieces.
#[derive(Debug)]
pub struct Source<'a, R> {
    /// The name printed for the input.
    pub name: &'a [u8],
    /// Reads the input.
    pub reader: R,
    /// The input's length, when known.
    pub len: Option<u64>,
    /// The regular file holding the input, for threads to read parts of.
    pub file: Option<&'a File>,
    /// What a NUL byte does to the search.
    pub binary: Binary,
    /// Most bytes a piece reads, unless one line is longer. Pieces searched on many threads
    /// read at most [`SHARED_PIECE_LEN`].
    pub piece_len: usize,
    /// A regular file's pieces may be read and searched on every thread of the pool, as
    /// when the file is searched alone.
    pub parallel: bool,
    /// The input may pause between lines, as a pipe does.
    pub live: bool,
}

impl<'a, R> Source<'a, R> {
    /// The same source, reading its input from `reader`.
    pub fn reading<S>(self, reader: S) -> Source<'a, S> {
        Source {
            name: self.name,
            reader,
            len: self.len,
            file: self.file,
            binary: self.binary,
            piece_len: self.piece_len,
            parallel: self.parallel,
            live: self.live,
        }
    }

    /// Whether the input is a regular file whose pieces are read and searched on many
    /// threads: one long enough to give each thread a piece.
    pub fn reads_in_parallel(&self) -> bool {
        self.parallel_file().is_some()
    }

    fn parallel_file(&self) -> Option<ParallelFile<'_>> {
        let (file, len) = (self.file?, self.len?);
        let piece_len = self.piece_len.min(SHARED_PIECE_LEN);
        // Asking for the pool's threads starts the pool, which a short file never needs.
        if !self.parallel || len <= 2 * piece_len as u64 {
            return None;
        }
        let threads = rayon::current_num_threads();
        (threads > 1 && len > threads.saturating_mul(piece_len) as u64).then_some(ParallelFile {
            name: self.name,
            file,
            len,
            binary: self.binary,
            piece_len,
            threads,
        })
    }
}

/// A regular file searched a piece at a time on many threads.
#[derive(Debug, Clone, Copy)]
struct ParallelFile<'a> {
    name: &'a [u8],
    file: &'a File,
    len: u64,
    binary: Binary,
    piece_len: usize,
    threads: usize,
}

/// What a file's search carries from one piece of it to the next.
#[derive(Debug, Default)]
pub struct Progress {
    /// Index of the first line that the next piece reads anew.
    next_line: usize,
    /// Lines selected so far, or groups of lines that matches span.
    pub selected: usize,
    /// Lines in those groups, for totals.
    pub matched_lines: usize,
    /// Matches counted so far, for `--count-matches` and totals.
    pub matches: usize,
    /// The file's heading was written.
    headed: bool,
    layout: Layout,
}

impl Progress {
    /// Adds the progress of a piece searched apart, which starts from none.
    fn add(&mut self, piece: &Self) {
        self.next_line += piece.next_line;
        self.selected += piece.selected;
        self.matched_lines += piece.matched_lines;
        self.matches += piece.matches;
    }
}

/// What searching one piece of a file found, before it adds to the file's output.
enum Scan<'a> {
    /// Lines with a match, counted as bytes.
    MatchingLines(usize),
    /// Matches in the piece's text.
    Matches(usize),
    /// Whether the piece's text has a match.
    Presence(bool),
    /// Lines selected past the `kept` lines an earlier piece searched, by index from the
    /// piece's first line.
    Lines {
        selected: Vec<Selected<'a>>,
        raw: RawLines<'a>,
        kept: usize,
        /// Lines past the kept ones, when they are counted.
        new_lines: usize,
    },
    /// A piece's whole lines, whose output is formatted straight from the searcher's
    /// matches in them: see [`FileSearcher::formats_bytes`]. With their line feeds, when
    /// those were counted as the piece was read.
    Bytes(&'a [u8], Option<usize>),
    /// What detailed output shows of a piece.
    Detailed(Detailed<'a>),
    /// Output formatted apart from the rest of the file, which adding swaps in for the
    /// output's buffer, and the piece's own progress, which counts the lines it read anew when
    /// lines are numbered.
    Formatted {
        output: &'a mut Vec<u8>,
        progress: Progress,
    },
}

impl Scan<'_> {
    /// The scan, unless it borrows from its piece.
    fn into_owned(self) -> Result<Scan<'static>, Self> {
        match self {
            Self::MatchingLines(count) => Ok(Scan::MatchingLines(count)),
            Self::Matches(count) => Ok(Scan::Matches(count)),
            Self::Presence(found) => Ok(Scan::Presence(found)),
            Self::Lines { .. } | Self::Bytes(..) | Self::Detailed(_) | Self::Formatted { .. } => {
                Err(self)
            }
        }
    }
}

/// What a piece of a file holds past its first NUL byte.
#[derive(Debug, Clone, Copy, Default)]
struct Place {
    /// The file's first NUL byte, when the piece ends at its line.
    nul: Option<usize>,
    /// What the piece selects past the NUL byte's line.
    past_nul: PastNul,
}

/// Lines selected past a NUL byte's line, with NUL bytes as line feeds, which decide whether
/// a file with [`Binary::Notice`] matched.
#[derive(Debug, Clone, Copy, Default)]
struct PastNul {
    /// A line is selected.
    selected: bool,
    /// The first line is selected: with context before selected lines, any other selected
    /// line follows a line ripgrep prints as context, where its search stops.
    first_selected: bool,
}

/// A file's output as its pieces add to it in order, up to the line of a NUL byte that stops
/// it.
struct Assembly<'o, 'e> {
    progress: Progress,
    binary: Binary,
    /// Later pieces can still change what the file's lines add to the output.
    searching: bool,
    /// The first NUL byte, once the search reached its line.
    nul: Option<usize>,
    /// Lines after selected ones were still owed as context at the NUL byte's line.
    context_owed_at_nul: bool,
    past_nul: PastNul,
    /// Output, of which bytes from `start` on are the file's and not yet emitted.
    out: &'o mut Vec<u8>,
    start: usize,
    /// Receives output as it is added; without it, all output is held.
    emit: Option<Emit<'e>>,
    /// Bytes of output emitted.
    emitted: usize,
    started: Instant,
    /// No later piece can change the output.
    settled: bool,
}

impl<'o, 'e> Assembly<'o, 'e> {
    fn new(
        files: &FileSearcher,
        (name, binary): (&[u8], Binary),
        out: &'o mut Vec<u8>,
        emit: Option<Emit<'e>>,
    ) -> Self {
        let start = out.len();
        Self {
            progress: files.start(name, out),
            binary,
            searching: true,
            nul: None,
            context_owed_at_nul: false,
            past_nul: PastNul::default(),
            start,
            out,
            emit,
            emitted: 0,
            started: Instant::now(),
            settled: false,
        }
    }

    /// Emits the output not yet emitted, if it goes anywhere.
    fn emit(&mut self) -> Result<(), WriteError> {
        if let Some(emit) = &mut self.emit {
            emit(&self.out[self.start..]).map_err(WriteError)?;
            self.emitted += self.out.len() - self.start;
            self.out.truncate(self.start);
        }
        Ok(())
    }

    /// Adds the next piece of the file, at `place`, with what scanning it found if the file
    /// was still searched, and emits its output.
    ///
    /// # Errors
    ///
    /// Returns a [`WriteError`] if emitting fails.
    fn add(
        &mut self,
        files: &FileSearcher,
        name: &[u8],
        place: Place,
        scan: Option<Scan>,
    ) -> Result<(), WriteError> {
        if self.searching
            && let Some(scan) = scan
        {
            if self.nul.is_none() || !self.binary.stops() {
                self.searching = files.apply(name, scan, &mut self.progress, self.out);
                self.emit()?;
            } else {
                // Past the NUL byte's line, only whether a line is selected matters.
                let selected = self.progress.selected;
                files.apply(name, scan, &mut self.progress, &mut Vec::new());
                self.past_nul.selected |= self.progress.selected > selected;
                self.progress.selected = selected;
            }
        }
        // A search that has what it needs before the NUL byte's line never reaches it, but
        // ripgrep's `--files-without-match` reads on to one.
        let reads_on = self.binary == Binary::Quit && files.mode == Mode::FilesWithoutMatch;
        // JSON output tells of one that ripgrep reads before it searches any line.
        let is_told = |nul| self.binary == Binary::Convert && nul < FIRST_READ_LEN;
        let reaches = self.searching || reads_on || place.nul.is_some_and(is_told);
        if self.nul.is_none() && place.nul.is_some() && reaches {
            self.nul = place.nul;
            self.context_owed_at_nul =
                self.progress.selected > 0 && self.progress.layout.owes_context();
            self.past_nul = place.past_nul;
        } else if self.nul.is_some() {
            self.past_nul.selected |= place.past_nul.selected;
        }
        self.settled = match self.nul.filter(|_| self.binary.stops()) {
            None => !self.searching && !reads_on,
            Some(_) => {
                self.binary == Binary::Quit
                    || self.context_owed_at_nul
                    || self.past_nul.selected
                    || (self.progress.selected > 0 && files.context_shown() == (0, 0))
            }
        };
        Ok(())
    }

    /// Writes what the file's pieces add up to, of whose bytes `searched` were searched, and
    /// emits the output not yet emitted.
    ///
    /// # Returns
    ///
    /// Whether the file counts as a success for the exit status.
    ///
    /// # Errors
    ///
    /// Returns a [`WriteError`] if emitting fails.
    fn finish(
        mut self,
        files: &FileSearcher,
        name: &[u8],
        searched: usize,
    ) -> Result<bool, WriteError> {
        let selected = self.progress.selected > 0;
        let matched = match (self.nul, self.binary) {
            (None, _) | (_, Binary::Search | Binary::Convert) => {
                files.finish(name, &self.progress, self.out)
            }
            (Some(nul_offset), Binary::Quit) if files.prints_lines() => {
                // JSON output gives the offset at its end.
                if selected && !files.prints_json() {
                    match files.pretty {
                        Some(pretty) => pretty.binary(self.out, None, nul_offset),
                        None => files.printer.binary_stopped(self.out, name, nul_offset),
                    }
                }
                selected
            }
            // A stopped search prints no count or path, which only `--files-without-match`
            // counts as a success.
            (Some(_), Binary::Quit) => files.mode == Mode::FilesWithoutMatch,
            (Some(nul_offset), Binary::Notice) => {
                // ripgrep's search past the NUL byte's line stops at the first line it would
                // print, after the separator before it.
                let past = self.past_nul.selected && !self.context_owed_at_nul;
                let has_before = files.context_shown().0 > 0;
                let counted = past && (!has_before || self.past_nul.first_selected);
                if selected && past && files.context != (0, 0) {
                    files.printer.context_break(self.out);
                }
                if selected || counted {
                    let heads = (!selected).then_some(name);
                    match files.pretty {
                        Some(pretty) => pretty.binary(self.out, heads, nul_offset),
                        None => files.printer.binary_match(self.out, name, nul_offset),
                    }
                }
                selected || counted
            }
        };
        if let Some(detail) = files.detail {
            let printed = self.emitted + self.out.len() - self.start;
            let file = FileTotals {
                elapsed: self.started.elapsed(),
                searched,
                printed: if files.prints_lines() { printed } else { 0 },
                nul: self.nul,
                // What a notice stands for counts as a match.
                noticed: matched && !selected && files.prints_lines(),
            };
            detail.finish(name, &self.progress, &file, self.out);
        }
        self.emit()?;
        Ok(matched)
    }
}

/// Bytes at the start of a long piece whose search is timed, to tell whether threads should share
/// the rest.
const TIMED_LEN: usize = 16 * 1024;
/// How long searching [`TIMED_LEN`] bytes takes when sharing the rest is worth waking threads.
/// Plain literals take a fraction of this.
const SLOW_SEARCH: Duration = Duration::from_micros(10);
/// Parts of a shared piece per thread, so that slower cores take fewer.
const SHARES_PER_THREAD: usize = 4;
/// Shortest part of a shared piece.
const MIN_SHARE_LEN: usize = 128 * 1024;

/// Most output that pieces formatted apart may leave in turns not yet run before their
/// threads wait for their own turns instead.
const LEFT_OUTPUT_LIMIT: usize = 2 * 1024 * 1024;

/// What the threads searching a file's pieces share.
struct Shared<'f, 'o, 'e> {
    file: ParallelFile<'f>,
    /// Lines kept before each piece for context.
    keep: usize,
    /// Numbers the lines of pieces formatted apart.
    numbering: Turns<'f, Numbering>,
    output: Turns<'f, Output<'o, 'e>>,
    /// Whether the file is still searched, as of the last turn run.
    searching: &'f AtomicBool,
    /// Bytes of formatted output in turns left and not yet run.
    left_output: &'f AtomicUsize,
    /// Buffers that formatted output was added in, to format again.
    spares: &'f Mutex<Vec<Vec<u8>>>,
    /// No later piece can change the output, so the search ends.
    ended: AtomicBool,
}

impl<'f, 'o, 'e> Shared<'f, 'o, 'e> {
    /// Ends the search, waking every thread waiting for a turn.
    fn end(&self) {
        self.ended.store(true, Ordering::Relaxed);
        self.numbering.wake_all();
        self.output.wake_all();
    }

    /// Runs `turn` in the turn of piece `index` in `turns`, waiting for it.
    fn take<T>(&self, turns: &Turns<'f, T>, index: usize, turn: impl FnOnce(&mut T) -> bool) {
        if turns.take(index, &self.ended, turn) {
            self.end();
        }
    }

    /// Leaves `turn` to run in the turn of piece `index` in `turns`, on whichever thread
    /// reaches it.
    fn leave<T>(&self, turns: &Turns<'f, T>, index: usize, turn: Turn<'f, T>) {
        if turns.leave(index, &self.ended, turn) {
            self.end();
        }
    }

    /// Ends the search in the turn of piece `index`, which failed to read.
    fn fail(&self, index: usize, error: io::Error) {
        self.take(&self.output, index, |output| {
            output.error = Some(anyhow::Error::from(error).context("read failed"));
            true
        });
    }

    /// A buffer to format a piece's output in.
    fn spare(&self) -> Vec<u8> {
        let mut spares = self.spares.lock().unwrap_or_else(PoisonError::into_inner);
        spares.pop().unwrap_or_default()
    }

    /// Returns a buffer that formatted output was added in.
    fn put_back(spares: &Mutex<Vec<Vec<u8>>>, mut buffer: Vec<u8>) {
        buffer.clear();
        spares
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(buffer);
    }
}

/// Ends a file's search if its thread panics, so that no other thread waits for its turns.
struct EndOnPanic<'s, 'f, 'o, 'e>(&'s Shared<'f, 'o, 'e>);

impl Drop for EndOnPanic<'_, '_, '_, '_> {
    fn drop(&mut self) {
        if thread::panicking() {
            self.0.end();
        }
    }
}

/// A piece's turn, which changes the state and returns whether the search ends.
type Turn<'f, T> = Box<dyn FnOnce(&mut T) -> bool + Send + 'f>;

/// State that a file's pieces change one at a time, in order. A piece's thread either waits
/// for its turn or leaves the turn to whichever thread reaches it and goes on. Turns run
/// outside the queue's lock, so leaving a turn never waits on one running.
struct Turns<'f, T> {
    queue: Mutex<Queue<'f, T>>,
    /// Only the thread running turns locks it, but for reads of passed turns.
    value: Mutex<T>,
    /// Wakes each thread, by its first piece, when the turn of one of its pieces comes or
    /// passes.
    wake: Vec<Condvar>,
}

struct Queue<'f, T> {
    /// The piece whose turn it is.
    next: usize,
    /// A thread is running turns, from `next` on.
    running: bool,
    /// Turns left for later pieces, by piece.
    left: BTreeMap<usize, Turn<'f, T>>,
}

impl<'f, T> Turns<'f, T> {
    fn new(value: T, threads: usize) -> Self {
        Self {
            queue: Mutex::new(Queue {
                next: 0,
                running: false,
                left: BTreeMap::new(),
            }),
            value: Mutex::new(value),
            wake: (0..threads).map(|_| Condvar::new()).collect(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Queue<'f, T>> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits on piece `index`'s thread's wake.
    fn wait<'s>(
        &self,
        index: usize,
        queue: MutexGuard<'s, Queue<'f, T>>,
    ) -> MutexGuard<'s, Queue<'f, T>> {
        (self.wake[index % self.wake.len()].wait(queue)).unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs `turn` on this thread in the turn of piece `index`, waiting for it, unless
    /// `ended` says the search ended first.
    ///
    /// # Returns
    ///
    /// Whether a turn ended the search.
    fn take(&self, index: usize, ended: &AtomicBool, turn: impl FnOnce(&mut T) -> bool) -> bool {
        let mut queue = self.lock();
        while (queue.next != index || queue.running) && !ended.load(Ordering::Relaxed) {
            queue = self.wait(index, queue);
        }
        if ended.load(Ordering::Relaxed) {
            return false;
        }
        queue.running = true;
        drop(queue);
        self.run(turn)
    }

    /// Runs `turn` in the turn of piece `index`: now if it has come, else on the thread that
    /// reaches it.
    ///
    /// # Returns
    ///
    /// Whether a turn ended the search.
    fn leave(&self, index: usize, ended: &AtomicBool, turn: Turn<'f, T>) -> bool {
        let mut queue = self.lock();
        if ended.load(Ordering::Relaxed) {
            return false;
        }
        if queue.next != index || queue.running {
            queue.left.insert(index, turn);
            return false;
        }
        queue.running = true;
        drop(queue);
        self.run(turn)
    }

    /// Reads the state once the turn of piece `index` has passed, unless the search ends
    /// first.
    fn read_past<R>(
        &self,
        index: usize,
        ended: &AtomicBool,
        read: impl FnOnce(&T) -> R,
    ) -> Option<R> {
        let mut queue = self.lock();
        while queue.next <= index && !ended.load(Ordering::Relaxed) {
            queue = self.wait(index, queue);
        }
        drop(queue);
        let value = self.value.lock().unwrap_or_else(PoisonError::into_inner);
        (!ended.load(Ordering::Relaxed)).then(|| read(&value))
    }

    /// Runs `turn`, whose piece's turn this thread claimed, then the turns left for the
    /// pieces after it, passing the turn on and waking the threads whose pieces' turns passed
    /// or came.
    ///
    /// # Returns
    ///
    /// Whether a turn ended the search.
    fn run(&self, turn: impl FnOnce(&mut T) -> bool) -> bool {
        let threads = self.wake.len();
        let mut value = self.value.lock().unwrap_or_else(PoisonError::into_inner);
        let mut ends = turn(&mut value);
        loop {
            let mut queue = self.lock();
            self.wake[queue.next % threads].notify_one();
            queue.next += 1;
            let next = queue.next;
            let turn = if ends { None } else { queue.left.remove(&next) };
            let Some(turn) = turn else {
                queue.running = false;
                self.wake[next % threads].notify_one();
                return ends;
            };
            drop(queue);
            ends = turn(&mut value);
        }
    }

    /// Wakes every thread waiting for a turn. Taking the lock first lets a thread that just
    /// saw the search going on start waiting.
    fn wake_all(&self) {
        let _queue = self.lock();
        self.wake.iter().for_each(Condvar::notify_one);
    }

    fn into_inner(self) -> T {
        (self.value.into_inner()).unwrap_or_else(PoisonError::into_inner)
    }
}

/// Numbers the lines of pieces formatted apart.
struct Numbering {
    /// The number of the next piece's first line, counting from zero.
    next_line: usize,
    /// The first line of the piece each thread, by its first piece, numbered last.
    first_lines: Vec<usize>,
}

/// The file's output, which its pieces add to in their turns.
struct Output<'o, 'e> {
    assembly: Assembly<'o, 'e>,
    /// Reading the file or writing its output failed, which ends its search.
    error: Option<anyhow::Error>,
}

impl Output<'_, '_> {
    /// Adds the next piece of `file`, at `place`, with what scanning it found, and records
    /// whether the file is still `searching`.
    ///
    /// # Returns
    ///
    /// Whether the search ends.
    fn add(
        &mut self,
        files: &FileSearcher,
        file: &ParallelFile,
        searching: &AtomicBool,
        (place, scan): (Place, Option<Scan>),
    ) -> bool {
        let added = (self.assembly).add(files, file.name, place, scan);
        searching.store(self.assembly.searching, Ordering::Relaxed);
        match added {
            Ok(()) => self.assembly.settled,
            Err(error) => {
                self.error = Some(error.into());
                true
            }
        }
    }
}

/// Writes the selected lines of a piece's bytes as a [`FileSearcher`] prints them, numbering
/// lines only when their numbers print, and copying runs of lines printed bare whole.
struct LineWriter<'w> {
    files: &'w FileSearcher<'w>,
    name: &'w [u8],
    bytes: &'w [u8],
    /// The number of the piece's first line, counting from zero.
    first_line: usize,
    /// Bytes of lines that print bare, as they are, not yet copied.
    run: Range<usize>,
    out: &'w mut Vec<u8>,
}

impl LineWriter<'_> {
    /// Writes `line` with `matches`, the ones of its matches that select it.
    fn matched(&mut self, line: &MatchedLine, matches: &[Match]) {
        let printer = self.files.printer;
        let number = self.first_line + line.index + 1;
        if self.files.mode == Mode::OnlyMatching {
            for found in matches {
                let text = &self.bytes[line.start + found.start..line.start + found.end];
                (printer).only_match(self.out, self.name, number, found.start + 1, text);
            }
        } else if printer.prints_lines_bare() {
            self.copy(line.start..(line.end + 1).min(self.bytes.len()));
        } else {
            let bytes = &self.bytes[line.start..line.end];
            printer.line(self.out, self.name, number, bytes, matches, MATCH_SEPARATOR);
        }
    }

    /// Writes the whole lines spanning `lines`, the first of them line `index` of the piece,
    /// which no match selected, as inverted lines; with `--only-matching` too, as in ripgrep.
    ///
    /// # Returns
    ///
    /// Whether there were any.
    fn unmatched(&mut self, lines: Range<usize>, index: usize) -> bool {
        if lines.is_empty() {
            return false;
        }
        let printer = self.files.printer;
        if printer.prints_lines_bare() {
            self.copy(lines);
            return true;
        }
        let mut start = lines.start;
        for number in self.first_line + index + 1.. {
            let end = line_end_from(&self.bytes[..lines.end], start);
            let bytes = &self.bytes[start..end];
            printer.line(self.out, self.name, number, bytes, &[], MATCH_SEPARATOR);
            start = end + 1;
            if start >= lines.end {
                break;
            }
        }
        true
    }

    /// Adds whole lines spanning `lines` to the run copied as they are.
    fn copy(&mut self, lines: Range<usize>) {
        if self.run.end != lines.start {
            self.flush();
            self.run.start = lines.start;
        }
        self.run.end = lines.end;
    }

    /// Copies the run of lines printed bare, ending the input's last line with a line feed.
    fn flush(&mut self) {
        let run = mem::replace(&mut self.run, 0..0);
        if run.is_empty() {
            return;
        }
        let bytes = &self.bytes[run];
        self.out.extend_from_slice(bytes);
        if bytes.last() != Some(&b'\n') {
            self.out.push(b'\n');
        }
    }
}

/// Searches files and formats their output.
#[derive(Debug, Clone, Copy)]
pub struct FileSearcher<'a> {
    /// The compiled patterns.
    pub searcher: &'a Searcher,
    /// Which lines are selected.
    pub selection: Selection,
    /// What each file contributes to the output.
    pub mode: Mode,
    /// Print counts of zero.
    pub include_zero: bool,
    /// Line context before and after selected lines.
    pub context: (usize, usize),
    /// Output formatting.
    pub printer: Printer,
    /// The `--pretty` layout, which replaces the printer's.
    pub pretty: Option<Pretty<'a>>,
    /// A searcher for each pattern alone, where matches of several may overlap and output
    /// tells how often each matched; empty if the searcher's own matches do.
    pub each: &'a [Searcher],
    /// Finds the other values that matching predicates compare, for `--pretty`.
    pub fields: Option<&'a Fields>,
    /// Totals for the `--pretty` summary.
    pub tally: Option<&'a Tally>,
    /// Files are parsed as structured documents.
    pub structured: bool,
    /// Searchers chosen by extension, when files are parsed without `--parse`.
    pub formats: Option<&'a FormatSearchers>,
    /// Searches files for detailed output, which replaces the printer's lines.
    pub detail: Option<&'a Detail<'a>>,
    /// Collects matches for a report instead of printing them.
    pub report: Option<&'a Report<'a>>,
    /// No match spans lines, so a file's matches and presence add up over its lines. Those of
    /// patterns with line feeds can.
    pub line_local: bool,
}

impl FileSearcher<'_> {
    /// Whether the output is a line count that a stream can give without reading the whole input
    /// into memory. Exact inverted counts use total lines minus matching lines.
    pub fn counts_by_stream(&self) -> bool {
        self.mode == Mode::Count
            && (!self.selection.invert || self.line_local)
            && !self.selection.whole_line
            && !self.structured
            && self.tally.is_none()
            && self.detail.is_none()
    }

    /// Whether presence output can be produced by a direct streaming search.
    pub fn presence_by_stream(&self) -> bool {
        matches!(
            self.mode,
            Mode::Quiet | Mode::FilesWithMatches | Mode::FilesWithoutMatch
        ) && self.searches_whole_text()
            && !self.structured
            && self.line_local
            && !self.searcher.config().regex()
            && !self.searcher.config().whole_word()
            && self.searcher.matches_bytes_as_text()
    }

    /// Searches for presence directly from `reader` and writes the selected path or status.
    pub fn presence_stream(
        &self,
        path: &[u8],
        reader: impl Read,
        out: &mut Vec<u8>,
    ) -> Result<bool> {
        let found = self
            .searcher
            .contains_in_reader(reader)
            .context("read failed")?;
        Ok(self.write_presence(path, found, out))
    }

    /// Whether a file searched in pieces of whole lines gives the output it gives searched
    /// whole. Of structured documents, [`Self::search_json_lines`] tells; `--pretty` lays a
    /// file's lines out together, matches of `--multiline` span any number of lines, and the
    /// presence and match counts of searchers whose matches can span lines search the whole
    /// text.
    pub fn streams(&self) -> bool {
        !self.structured
            && self.pretty.is_none()
            && self.tally.is_none()
            && self.detail.is_none_or(Detail::streams)
            && (self.line_local || !self.searches_whole_text())
    }

    /// Whether every match counts, without selecting lines: `--count-matches`, or presence.
    fn searches_whole_text(&self) -> bool {
        self.plain()
            && match self.mode {
                Mode::Quiet | Mode::FilesWithMatches | Mode::FilesWithoutMatch => true,
                Mode::CountMatches => self.selection.max_count.is_none(),
                Mode::Lines | Mode::OnlyMatching | Mode::Count => false,
            }
    }

    /// Whether lines are selected by their matches alone; the summary counts every match, so
    /// its searches take the full path.
    fn plain(&self) -> bool {
        !self.selection.invert
            && !self.selection.whole_line
            && self.tally.is_none()
            && self.detail.is_none()
    }

    /// Counts the matching lines of `reader` and writes the count; needs
    /// [`Self::counts_by_stream`].
    ///
    /// # Returns
    ///
    /// Whether a line was selected.
    ///
    /// # Errors
    ///
    /// Returns the reader's error if a read fails.
    pub fn count_stream(&self, path: &[u8], reader: impl Read, out: &mut Vec<u8>) -> Result<bool> {
        let count = if self.selection.invert {
            self.searcher
                .count_nonmatching_lines_in_reader(reader)
                .context("read failed")?
        } else {
            self.searcher
                .count_matching_lines_in_reader(reader)
                .context("read failed")?
        };
        Ok(self.write_count(path, self.capped(count), out))
    }

    /// Searches `bytes`, appending what they contribute to the output to `out`, doing with
    /// NUL bytes what `binary` says. Bytes that are not UTF-8 are searched with replacement
    /// characters in their place.
    ///
    /// # Returns
    ///
    /// Whether the file counts as a success for the exit status: a line was selected, or for
    /// `--files-without-match`, none was. Then whether lines were written, under a heading.
    ///
    /// # Errors
    ///
    /// Returns an error if a structured document does not parse or a strict predicate fails.
    pub fn search(
        &self,
        path: &[u8],
        bytes: &mut [u8],
        binary: Binary,
        out: &mut Vec<u8>,
    ) -> Result<(bool, bool)> {
        let mut nuls = Nuls::new(binary);
        nuls.scan(bytes, 0);
        let bytes = &*bytes;
        if self.counts_by_stream() && !binary.stops() {
            return Ok((self.count_stream(path, bytes, out)?, false));
        }
        let whole = Piece::new(bytes, (0, 0), 0, &nuls);
        // A file whose search stops before its first line is not searched.
        let searched = if binary == Binary::Quit {
            whole.bytes.len()
        } else {
            bytes.len()
        };
        if let Some(tally) = self.tally
            && (whole.nul.is_none() || searched > 0)
        {
            tally.searched(searched);
        }
        if self.structured {
            return self.search_document(path, bytes, whole.nul, out);
        }
        let place = self.place(path, &whole, binary);
        let mut assembly = Assembly::new(self, (path, binary), out, None);
        self.scan_piece(&whole, true, |scan| assembly.add(self, path, place, scan))?;
        // Only lines were written before the notice or warning that finishing may write.
        let selected = assembly.progress.selected > 0;
        let headed = selected && assembly.out.len() > assembly.start;
        let matched = assembly.finish(self, path, bytes.len())?;
        // What a notice stands for counts as a match.
        if let Some(tally) = self.tally
            && whole.nul.is_some()
            && matched
            && !selected
        {
            tally.found(1, std::iter::once(0).filter(|_| self.prints_lines()));
        }
        Ok((matched, headed))
    }

    /// The searcher for the format of the file at `path`, which holds `text`.
    ///
    /// # Errors
    ///
    /// Returns an error if structured patterns need a format that neither tells.
    pub fn searcher_for(&self, path: &[u8], text: &str) -> Result<&Searcher> {
        let Some(formats) = self.formats else {
            return Ok(self.searcher);
        };
        let json = || starts_like_json(text).then_some(&formats.json);
        formats.for_path(path).or_else(json).context(
            "can't tell the format of this text; pass --parse json, yaml, or toml to search it by \
             path, or -F to search for the pattern as text",
        )
    }

    /// Finds the matches in the structured document `text` of the file at `path`, with what
    /// kept some of it from being searched.
    ///
    /// # Errors
    ///
    /// Returns an error if the format of the document isn't known.
    pub fn find_structured<'t>(
        &self,
        path: &[u8],
        text: &'t str,
    ) -> Result<(Vec<StructuredMatch<'t>>, Option<anyhow::Error>)> {
        Ok(find_in_documents(self.searcher_for(path, text)?, text))
    }

    /// Searches a structured document, which a NUL byte at `nul` stops before it parses or,
    /// with a notice, replaces the output of. Returns as [`Self::search`] does.
    fn search_document(
        &self,
        path: &[u8],
        text: &[u8],
        nul: Option<usize>,
        out: &mut Vec<u8>,
    ) -> Result<(bool, bool)> {
        let Some(nul_offset) = nul else {
            let len = out.len();
            let matched = self.search_structured(path, &lossy_text(text), out)?;
            return Ok((matched, out.len() > len));
        };
        if !self.prints_lines() {
            return Ok((false, false));
        }
        let matched = self.search_structured(path, &lossy_text(text), &mut Vec::new())?;
        if matched {
            match self.pretty {
                Some(pretty) => pretty.binary(out, Some(path), nul_offset),
                None => self.printer.binary_match(out, path, nul_offset),
            }
        }
        Ok((matched, false))
    }

    /// Searches an input a piece of whole lines at a time; needs [`Self::streams`]. Its output
    /// equals [`Self::search`]'s on the whole input, with the source's `binary` deciding what
    /// a NUL byte does. With `emit`, output goes to it as it is found; without, it is appended
    /// to `out`.
    ///
    /// # Arguments
    ///
    /// * `source` - The input and what is known about it
    /// * `out` - Holds output not yet emitted
    /// * `emit` - Receives output as it is found
    ///
    /// # Returns
    ///
    /// Whether the input counts as a success for the exit status.
    ///
    /// # Errors
    ///
    /// Returns the error of a failed read, or a [`WriteError`] if `emit` fails.
    pub fn search_reader<R: Read>(
        &self,
        source: Source<'_, R>,
        out: &mut Vec<u8>,
        emit: Option<Emit<'_>>,
    ) -> Result<bool> {
        if let Some(file) = source.parallel_file() {
            return self.search_in_parallel(file, out, emit);
        }
        let Source {
            name,
            reader,
            len,
            binary,
            piece_len,
            live,
            ..
        } = source;
        // A search that formats bytes finds their NUL bytes in its own pass over them.
        let defers_nuls =
            binary != Binary::Search && (self.formats_bytes() || self.selects_from_bytes());
        let mut pieces = Pieces::new(reader, len, piece_len, binary)
            .deferring_nuls(defers_nuls)
            .live(live);
        let mut assembly = Assembly::new(self, (name, binary), out, emit);
        let keep = self.kept_lines();
        let mut formatted = Vec::new();
        while !assembly.settled
            && let Some(mut piece) = pieces.next(keep).context("read failed")?
        {
            if piece.unchecked {
                let first_line = assembly.progress.next_line;
                let scan = (assembly.searching && self.prints_bytes_as_text(piece.bytes))
                    .then(|| self.scan_unchecked(name, &piece, first_line, &mut formatted))
                    .flatten();
                if let Some(scan) = scan {
                    assembly.add(self, name, Place::default(), Some(scan))?;
                    continue;
                }
                // What was formatted before a NUL byte turned up is not the piece's output.
                formatted.clear();
                piece = pieces.checked();
            }
            let place = self.place(name, &piece, binary);
            self.scan_piece(&piece, assembly.searching, |scan| {
                assembly.add(self, name, place, scan)
            })?;
        }
        Ok(assembly.finish(self, name, pieces.searched(len))?)
    }

    /// Searches a regular file on many threads, each reading and searching every so many of
    /// its pieces, which add to the output in order and emit it in their turns.
    fn search_in_parallel(
        &self,
        file: ParallelFile<'_>,
        out: &mut Vec<u8>,
        emit: Option<Emit<'_>>,
    ) -> Result<bool> {
        let pieces = file.len.div_ceil(file.piece_len as u64);
        let threads = file
            .threads
            .min(usize::try_from(pieces).unwrap_or(usize::MAX));
        let (searching, left_output) = (AtomicBool::new(true), AtomicUsize::new(0));
        let spares = Mutex::new(Vec::new());
        let numbering = Numbering {
            next_line: 0,
            first_lines: vec![0; threads],
        };
        let output = Output {
            assembly: Assembly::new(self, (file.name, file.binary), out, emit),
            error: None,
        };
        let shared = Shared {
            file,
            keep: self.kept_lines(),
            numbering: Turns::new(numbering, threads),
            output: Turns::new(output, threads),
            searching: &searching,
            left_output: &left_output,
            spares: &spares,
            ended: AtomicBool::new(false),
        };
        thread::scope(|scope| {
            for first in 0..threads {
                let shared = &shared;
                scope.spawn(move || {
                    let _guard = EndOnPanic(shared);
                    self.search_share(shared, first);
                });
            }
        });
        let output = shared.output.into_inner();
        if let Some(error) = output.error {
            return Err(error);
        }
        Ok((output.assembly).finish(self, file.name, file.len as usize)?)
    }

    /// Reads and searches the pieces of a shared file from piece `first` on, as many pieces
    /// apart as there are threads, adding each to the output in its turn.
    fn search_share<'f>(&'f self, shared: &Shared<'f, '_, '_>, first: usize) {
        let file = shared.file;
        let numbers = self.formats_alone() && self.numbers_lines();
        // Pieces whose bytes format as they are get one pass that both counts their lines
        // and looks for NUL bytes, in place of one of each.
        let watch = Watch {
            nuls: file.binary != Binary::Search && self.formats_bytes(),
            feeds: numbers,
        };
        let read_binary = if watch.nuls {
            Binary::Search
        } else {
            file.binary
        };
        let threads = shared.output.wake.len();
        let mut buffer = Vec::new();
        let pieces =
            usize::try_from(file.len.div_ceil(file.piece_len as u64)).unwrap_or(usize::MAX);
        for index in (first..pieces).step_by(threads) {
            if shared.ended.load(Ordering::Relaxed) {
                return;
            }
            let start = index as u64 * file.piece_len as u64;
            let segment = start..file.len.min(start + file.piece_len as u64);
            let at = segment.clone();
            let read = read_piece_at(file.file, at, shared.keep, read_binary, &mut buffer);
            let mut piece = match read {
                Ok(piece) => piece,
                Err(error) => return shared.fail(index, error),
            };
            let mut watched = Watched::default();
            if let Some(piece) = &mut piece {
                watched.pass(piece.bytes, watch);
                piece.feeds = (watch.feeds && !watched.nul).then_some(watched.feeds);
            }
            if watched.nul {
                // Read again, with the NUL bytes as the search needs them.
                let read = read_piece_at(file.file, segment, shared.keep, file.binary, &mut buffer);
                piece = match read {
                    Ok(piece) => piece,
                    Err(error) => return shared.fail(index, error),
                };
            }
            if numbers {
                let new_lines = piece.as_ref().map_or(0, Piece::new_lines);
                shared.leave(
                    &shared.numbering,
                    index,
                    Box::new(move |numbering: &mut Numbering| {
                        numbering.first_lines[index % threads] = numbering.next_line;
                        numbering.next_line += new_lines;
                        false
                    }),
                );
            }
            let Some(piece) = piece else {
                shared.leave(&shared.output, index, Box::new(|_| false));
                continue;
            };
            let place = self.place(file.name, &piece, file.binary);
            let searching = shared.searching.load(Ordering::Relaxed);
            self.scan_piece(&piece, searching, |scan| {
                self.pass_on(shared, (index, place), scan);
            });
        }
    }

    /// Adds what scanning piece `index` at `place` found to the output in its turn, formatting
    /// its lines first when pieces format apart. The turn is left to whichever thread reaches
    /// it unless the scan borrows from the piece or much formatted output waits already.
    fn pass_on<'f>(
        &'f self,
        shared: &Shared<'f, '_, '_>,
        (index, place): (usize, Place),
        scan: Option<Scan>,
    ) {
        let (file, searching, spares) = (shared.file, shared.searching, shared.spares);
        let lines = match scan.map(Scan::into_owned) {
            None => {
                let turn =
                    move |output: &mut Output| output.add(self, &file, searching, (place, None));
                return shared.leave(&shared.output, index, Box::new(turn));
            }
            Some(Ok(owned)) => {
                let turn = move |output: &mut Output| {
                    output.add(self, &file, searching, (place, Some(owned)))
                };
                return shared.leave(&shared.output, index, Box::new(turn));
            }
            Some(Err(lines)) if self.formats_alone() => lines,
            Some(Err(borrowed)) => {
                let turn = |output: &mut Output| {
                    output.add(self, &file, searching, (place, Some(borrowed)))
                };
                return shared.take(&shared.output, index, turn);
            }
        };
        let Some(first_line) = self.first_line(shared, index) else {
            return;
        };
        let mut formatted = shared.spare();
        let progress = self.format_alone(file.name, lines, first_line, &mut formatted);
        let len = formatted.len();
        let left_output = shared.left_output;
        let waiting = left_output.fetch_add(len, Ordering::Relaxed) + len;
        let turn: Turn<Output> = Box::new(move |output: &mut Output| {
            let scan = Scan::Formatted {
                output: &mut formatted,
                progress,
            };
            let ends = output.add(self, &file, searching, (place, Some(scan)));
            left_output.fetch_sub(len, Ordering::Relaxed);
            Shared::put_back(spares, formatted);
            ends
        });
        // Past the limit, this thread holds its output until its turn instead of going on.
        if waiting > LEFT_OUTPUT_LIMIT {
            shared.take(&shared.output, index, turn);
        } else {
            shared.leave(&shared.output, index, turn);
        }
    }

    /// The number of piece `index`'s first line, counting from zero, once the pieces before
    /// it are numbered; zero when line numbers don't print, and `None` if the search ends.
    fn first_line(&self, shared: &Shared, index: usize) -> Option<usize> {
        if !self.numbers_lines() {
            return Some(0);
        }
        let threads = shared.numbering.wake.len();
        (shared.numbering).read_past(index, &shared.ended, |numbering| {
            numbering.first_lines[index % threads]
        })
    }

    /// What `piece` holds past its file's first NUL byte, as `binary` treats it.
    fn place(&self, name: &[u8], piece: &Piece, binary: Binary) -> Place {
        let past_nul = if binary == Binary::Notice && piece.nul.is_some() {
            let past = piece.past_nul;
            let first_end = memchr(b'\n', past).map_or(past.len(), |at| at + 1);
            PastNul {
                selected: self.selects_a_line(name, past),
                first_selected: self.context_shown().0 > 0
                    && self.selects_a_line(name, &past[..first_end]),
            }
        } else {
            PastNul::default()
        };
        Place {
            nul: piece.nul,
            past_nul,
        }
    }

    /// Whether whole lines `bytes` select a line, apart from the rest of their file.
    fn selects_a_line(&self, name: &[u8], bytes: &[u8]) -> bool {
        let mut progress = Progress::default();
        let piece = Piece::new(bytes, (0, 0), 0, &Nuls::new(Binary::Search));
        let uncounted = FileSearcher {
            tally: None,
            ..*self
        };
        self.scan_piece(&piece, true, |scan| {
            if let Some(scan) = scan {
                uncounted.apply(name, scan, &mut progress, &mut Vec::new());
            }
        });
        progress.selected > 0
    }

    /// Whether files print their lines or matches, rather than a count or a path.
    pub fn prints_lines(&self) -> bool {
        matches!(self.mode, Mode::Lines | Mode::OnlyMatching)
    }

    /// Whether lines and matches print as JSON.
    fn prints_json(&self) -> bool {
        self.detail.is_some_and(Detail::is_json)
    }

    /// Whether lines print with their numbers.
    fn numbers_lines(&self) -> bool {
        self.printer.line_number || self.prints_json()
    }

    /// Whether a piece's output depends on nothing but its lines and their numbers: without
    /// context that merges with other pieces' or a cap on the lines selected, pieces format
    /// their lines apart.
    fn formats_alone(&self) -> bool {
        matches!(self.mode, Mode::Lines | Mode::OnlyMatching)
            && self.context == (0, 0)
            && self.selection.max_count.is_none()
            && self.pretty.is_none()
            && self.tally.is_none()
    }

    /// Whether pieces format their lines apart straight from the searcher's matches in their
    /// bytes, with no text decoded: see [`Searcher::matches_bytes_as_text`].
    fn formats_bytes(&self) -> bool {
        self.formats_alone() && self.detail.is_none() && self.searcher.matches_bytes_as_text()
    }

    /// Whether a piece of `bytes` prints as it would from its text. Matches in bytes are the
    /// text's, but where they sit in a line with replaced bytes, which highlights and columns
    /// show, can differ. Regular expressions and whole words match the bytes themselves either
    /// way.
    fn prints_bytes_as_text(&self, bytes: &[u8]) -> bool {
        !(self.printer.color || self.printer.column)
            || self.searcher.config().regex()
            || self.searcher.config().whole_word()
            || simdutf8::basic::from_utf8(bytes).is_ok()
    }

    /// Whether pieces select the lines to print, up to a maximum or among their context,
    /// straight from the searcher's matches in their bytes, with no text decoded.
    fn selects_from_bytes(&self) -> bool {
        let is_capped = self.selection.max_count.is_some()
            && matches!(self.mode, Mode::Lines | Mode::OnlyMatching);
        (is_capped || self.lays_out_context())
            && !self.selection.invert
            && self.pretty.is_none()
            && self.tally.is_none()
            && self.detail.is_none()
            && self.searcher.matches_bytes_as_text()
    }

    /// Whether lines are needed with their matches, not only as matching.
    fn needs_matches(&self) -> bool {
        self.selection.whole_line
            || self.mode == Mode::OnlyMatching
            || self.printer.color
            || self.printer.column
    }

    /// Searches `piece`, whose lines are numbered from `first_line`, looking for NUL bytes in
    /// the same pass; needs [`Self::formats_bytes`], which formats into `formatted`, or
    /// [`Self::selects_from_bytes`].
    ///
    /// # Returns
    ///
    /// What the piece holds, or `None` if it holds a NUL byte.
    fn scan_unchecked<'a>(
        &self,
        name: &[u8],
        piece: &Piece<'a>,
        first_line: usize,
        formatted: &'a mut Vec<u8>,
    ) -> Option<Scan<'a>> {
        if self.selects_from_bytes() {
            return self.select_from_bytes(piece, true);
        }
        let how = LineVisit {
            nuls: true,
            ..LineVisit::default()
        };
        let (selected, new_lines) =
            self.format_bytes(name, piece.bytes, (first_line, how), formatted)?;
        Some(Scan::Formatted {
            output: formatted,
            progress: Progress {
                next_line: new_lines,
                selected: usize::from(selected),
                ..Progress::default()
            },
        })
    }

    /// Selects the lines of `piece` from the searcher's matches in its bytes; needs
    /// [`Self::selects_from_bytes`]. Threads share a long piece whose start searches slowly.
    ///
    /// # Returns
    ///
    /// The lines, or `None` if `nuls` are looked for and the piece holds one.
    fn select_from_bytes<'a>(&self, piece: &Piece<'a>, nuls: bool) -> Option<Scan<'a>> {
        let (bytes, kept) = (piece.bytes, piece.kept_lines);
        let start_len = if bytes.len() > CONCURRENT_PIECE_LEN {
            (line_end_from(bytes, TIMED_LEN) + 1).min(bytes.len())
        } else {
            bytes.len()
        };
        let (start, rest) = bytes.split_at(start_len);
        let started = Instant::now();
        let (mut selected, mut lines) = self.select_lines(start, nuls)?;
        if !rest.is_empty() {
            let chunks = if started.elapsed() > SLOW_SEARCH {
                (rest.len() / MIN_SHARE_LEN)
                    .clamp(1, SHARES_PER_THREAD * rayon::current_num_threads())
            } else {
                1
            };
            let splits = line_split_points(rest, chunks);
            let shares = map_chunks(splits.len() - 1, |chunk| {
                self.select_lines(&rest[splits[chunk]..splits[chunk + 1]], nuls)
            });
            for share in shares {
                let (mut found, count) = share?;
                for line in &mut found {
                    line.index += lines;
                }
                selected.append(&mut found);
                lines += count;
            }
        }
        selected.drain(..selected.partition_point(|line| line.index < kept));
        Some(Scan::Lines {
            selected,
            raw: RawLines::new(piece, false),
            kept,
            new_lines: lines - kept,
        })
    }

    /// Selects lines of `bytes`, whole lines, as [`Self::select_from_bytes`] does, on this
    /// thread.
    ///
    /// # Returns
    ///
    /// The selected lines, by index in `bytes`, and how many lines `bytes` holds.
    fn select_lines<'a>(&self, bytes: &'a [u8], nuls: bool) -> Option<(Vec<Selected<'a>>, usize)> {
        let whole_line = self.selection.whole_line;
        let how = LineVisit {
            with_matches: self.needs_matches(),
            nuls,
            ..LineVisit::default()
        };
        let mut selected = Vec::new();
        let lines = (self.searcher).visit_matching_lines::<true>(bytes, how, |line| {
            let end = terminated_line_content_end(bytes, line.start, line.end);
            let len = end - line.start;
            // Matches may reach into the carriage return that ends the line.
            let matches: SmallVec<[Match; 2]> = (line.matches.iter())
                .map(|found| Match {
                    end: found.end.min(len),
                    ..*found
                })
                .filter(|found| !whole_line || spans_line(found, len))
                .collect();
            if !whole_line || !matches.is_empty() {
                selected.push(Selected {
                    index: line.index,
                    line: Some(&bytes[line.start..end]),
                    matches,
                });
            }
        })?;
        Some((selected, lines))
    }

    /// Formats the lines that `bytes`, whole lines of a file from its line `first_line` on,
    /// select into `out`, straight from the searcher's matches in them; needs
    /// [`Self::formats_bytes`]. `how` says whether the search also looks for NUL bytes and
    /// gives the line feeds of `bytes` if they are counted already.
    ///
    /// # Returns
    ///
    /// Whether a line was selected, and how many lines `bytes` holds when lines are numbered.
    /// `None` if NUL bytes are looked for and `bytes` hold one: `out` then holds output to
    /// discard.
    fn format_bytes(
        &self,
        name: &[u8],
        bytes: &[u8],
        (first_line, how): (usize, LineVisit),
        out: &mut Vec<u8>,
    ) -> Option<(bool, usize)> {
        let numbers = self.printer.line_number;
        let mut lines = LineWriter {
            files: self,
            name,
            bytes,
            first_line,
            run: 0..0,
            out,
        };
        let (invert, whole_line) = (self.selection.invert, self.selection.whole_line);
        let mut selected = false;
        // The start and index of the line after the last one selected by matches, whose
        // lines print when inverting.
        let mut unmatched = (0, 0);
        let mut visit = |line: MatchedLine| {
            let whole: SmallVec<[Match; 1]>;
            let matches = if whole_line {
                let len = terminated_line_content_end(bytes, line.start, line.end) - line.start;
                let spans = line.matches.iter().filter(|found| spans_line(found, len));
                whole = spans.copied().collect();
                if whole.is_empty() {
                    return;
                }
                &whole[..]
            } else {
                line.matches
            };
            if invert {
                selected |= lines.unmatched(unmatched.0..line.start, unmatched.1);
                unmatched = (line.end + 1, line.index + 1);
            } else {
                selected = true;
                lines.matched(&line, matches);
            }
        };
        let how = LineVisit {
            with_matches: self.needs_matches(),
            ..how
        };
        let new_lines = if numbers {
            self.searcher
                .visit_matching_lines::<true>(bytes, how, &mut visit)
        } else {
            self.searcher
                .visit_matching_lines::<false>(bytes, how, &mut visit)
        }?;
        if invert {
            selected |= lines.unmatched(unmatched.0.min(bytes.len())..bytes.len(), unmatched.1);
        }
        lines.flush();
        Some((selected, new_lines))
    }

    /// Formats what scanning a piece found into `out`, apart from the rest of its file,
    /// numbering its lines from `first_line`; needs [`Self::formats_alone`].
    ///
    /// # Returns
    ///
    /// The piece's own progress, which counts the lines it read anew when lines are numbered.
    fn format_alone(
        &self,
        name: &[u8],
        scan: Scan,
        first_line: usize,
        out: &mut Vec<u8>,
    ) -> Progress {
        // The heading is written once the output is added in order.
        let mut progress = Progress {
            next_line: first_line,
            headed: true,
            layout: self.layout_from(first_line),
            ..Progress::default()
        };
        self.apply(name, scan, &mut progress, out);
        progress.next_line -= first_line;
        progress
    }

    /// The progress of a file's search before its first piece. What prints even if no line is
    /// selected is headed in `out` from the start.
    fn start(&self, name: &[u8], out: &mut Vec<u8>) -> Progress {
        let mut progress = Progress {
            layout: self.layout_from(0),
            ..Progress::default()
        };
        if progress.layout.owes_context() && self.pretty.is_none() && !self.prints_json() {
            self.write_heading(name, &mut progress, out);
        }
        progress
    }

    /// A layout that starts at line `first_line`: `--passthru` owes every line as context.
    fn layout_from(&self, first_line: usize) -> Layout {
        if self.prints_lines() && self.detail.is_some_and(Detail::passes_through) {
            Layout {
                written_end: Some(first_line),
                after_end: usize::MAX,
            }
        } else {
            Layout::default()
        }
    }

    /// Lines of context before and after selected lines, which are all with `--passthru`.
    fn context_shown(&self) -> (usize, usize) {
        if self.detail.is_some_and(Detail::passes_through) {
            (usize::MAX, usize::MAX)
        } else {
            self.context
        }
    }

    /// Lines kept before each piece for context.
    fn kept_lines(&self) -> usize {
        if self.lays_out_context() {
            self.context.0
        } else {
            0
        }
    }

    /// Whether selected lines print among lines of context, as ripgrep prints them for lines
    /// and, without `--pretty` or with detailed output, for matches.
    fn lays_out_context(&self) -> bool {
        self.context != (0, 0)
            && (self.mode == Mode::Lines
                || (self.mode == Mode::OnlyMatching
                    && (self.pretty.is_none() || self.detail.is_some())))
    }

    /// Searches `piece` apart from the rest of its file while the file is `searching`, and
    /// passes what it found to `then`.
    fn scan_piece<T>(
        &self,
        piece: &Piece,
        searching: bool,
        then: impl FnOnce(Option<Scan>) -> T,
    ) -> T {
        if !searching {
            return then(None);
        }
        let bytes = piece.bytes;
        if let Some(detail) = self.detail {
            return then(Some(Scan::Detailed(self.scan_detailed(detail, piece))));
        }
        if self.formats_bytes() && self.prints_bytes_as_text(bytes) {
            return then(Some(Scan::Bytes(bytes, piece.feeds)));
        }
        if self.selects_from_bytes() && self.prints_bytes_as_text(bytes) {
            return then(self.select_from_bytes(piece, false));
        }
        if self.counts_by_stream() {
            // Counted as bytes, like `count_stream`, so replaced bytes never match.
            let count = if self.selection.invert {
                self.searcher.count_nonmatching_lines_in_bytes(bytes)
            } else {
                self.searcher.count_matching_lines_in_bytes(bytes)
            };
            return then(Some(Scan::MatchingLines(count)));
        }
        if self.searches_whole_text() {
            if self.searcher.matches_bytes_as_text() {
                return then(Some(if self.mode == Mode::CountMatches {
                    Scan::Matches(self.searcher.count_in_bytes(bytes))
                } else {
                    Scan::Presence(self.searcher.contains_in_bytes(bytes))
                }));
            }
            let text = lossy_text(bytes);
            return then(Some(if self.mode == Mode::CountMatches {
                Scan::Matches(self.searcher.count_in_lines(&text))
            } else {
                Scan::Presence(self.searcher.contains_in_lines(&text))
            }));
        }

        if self.selection.invert
            && self.searcher.matches_bytes_as_text()
            && let Some(Scan::Lines { selected, .. }) = self.select_from_bytes(piece, false)
        {
            let raw = RawLines::new(piece, true);
            let (kept, lines) = (piece.kept_lines, raw.len());
            return then(Some(Scan::Lines {
                selected: unmatched(selected.iter().map(|line| line.index), kept..lines),
                raw,
                kept,
                new_lines: lines - kept,
            }));
        }

        let text = lossy_text(bytes);
        let found = self.lines_in(&text);
        let prints_raw_lines = self.mode == Mode::Lines
            || self.lays_out_context()
            || (self.mode == Mode::OnlyMatching && self.printer.column);
        let raw = RawLines::new(
            piece,
            self.selection.invert
                // Text that does not share the bytes' address had bytes replaced.
                || (prints_raw_lines && !std::ptr::eq(text.as_ptr(), bytes.as_ptr())),
        );
        // Without an index of lines, they are only counted when line numbers print: pieces then
        // number lines from zero, which only line numbers and context would show.
        let new_lines = match raw.len() {
            0 if self.printer.line_number || self.lays_out_context() => {
                count_lines(piece.new_bytes())
            }
            0 => 0,
            indexed => indexed - piece.kept_lines,
        };
        let selected = self.select(found, piece.kept_lines, raw.len());
        then(Some(Scan::Lines {
            selected,
            raw,
            kept: piece.kept_lines,
            new_lines,
        }))
    }

    /// Adds what searching a piece found to its file's `progress`, writing its selected lines
    /// to `out`.
    ///
    /// # Returns
    ///
    /// Whether later pieces can still change the output.
    fn apply(&self, path: &[u8], scan: Scan, progress: &mut Progress, out: &mut Vec<u8>) -> bool {
        let wants_more = |progress: &Progress| {
            self.selection
                .max_count
                .is_none_or(|max| progress.selected < max)
        };
        let (mut selected, mut raw, kept, new_lines) = match scan {
            Scan::MatchingLines(count) => {
                progress.selected += count;
                return wants_more(progress);
            }
            Scan::Matches(count) => {
                progress.matches += count;
                return true;
            }
            Scan::Presence(found) => {
                progress.selected += usize::from(found);
                return !found;
            }
            Scan::Bytes(bytes, feeds) => {
                // The heading goes first, and back out if no line is selected.
                let (len, headed) = (out.len(), progress.headed);
                self.write_heading(path, progress, out);
                let how = LineVisit {
                    feeds,
                    ..LineVisit::default()
                };
                let (selected, new_lines) = self
                    .format_bytes(path, bytes, (progress.next_line, how), out)
                    .expect("only a search that looks for NUL bytes stops at one");
                if !selected {
                    out.truncate(len);
                    progress.headed = headed;
                }
                progress.selected += usize::from(selected);
                progress.next_line += new_lines;
                return wants_more(progress);
            }
            Scan::Detailed(found) => {
                self.apply_detailed(path, &found, progress, out);
                return match self.mode {
                    Mode::Quiet | Mode::FilesWithMatches | Mode::FilesWithoutMatch
                        if progress.selected > 0 =>
                    {
                        wants_more(progress) && self.detail.is_some_and(Detail::sums_up)
                    }
                    Mode::Lines
                    | Mode::OnlyMatching
                    | Mode::Count
                    | Mode::CountMatches
                    | Mode::Quiet
                    | Mode::FilesWithMatches
                    | Mode::FilesWithoutMatch => {
                        wants_more(progress) || progress.layout.owes_context()
                    }
                };
            }
            Scan::Formatted {
                output,
                progress: piece,
            } => {
                progress.add(&piece);
                // Selected lines head the file even with no match to print, as when inverted.
                if piece.selected > 0 {
                    self.write_heading(path, progress, out);
                }
                // Swapping buffers passes the output on without copying it.
                if !out.is_empty() {
                    out.append(output);
                } else if !output.is_empty() {
                    mem::swap(out, output);
                }
                return wants_more(progress);
            }
            Scan::Lines {
                selected,
                raw,
                kept,
                new_lines,
            } => (selected, raw, kept, new_lines),
        };
        let first_line = progress.next_line - kept;
        progress.next_line += new_lines;
        for line in &mut selected {
            line.index += first_line;
        }
        // Lines past the cap still print as selected among the context owed after it.
        let past_max = match self.selection.max_count {
            Some(max_count) => {
                selected.split_off((max_count - progress.selected).min(selected.len()))
            }
            None => Vec::new(),
        };
        progress.selected += selected.len();
        if let Some(tally) = self.tally {
            let patterns = selected.iter().flat_map(|line| &line.matches);
            tally.found(selected.len(), patterns.map(|span| span.pattern_index));
        }

        match self.mode {
            Mode::Quiet | Mode::FilesWithMatches | Mode::FilesWithoutMatch => {
                progress.selected == 0
            }
            Mode::Count => wants_more(progress),
            Mode::CountMatches => {
                progress.matches += selected
                    .iter()
                    .map(|line| line.matches.len())
                    .sum::<usize>();
                wants_more(progress)
            }
            Mode::OnlyMatching if !self.lays_out_context() => {
                self.write_only_matching(path, &selected, (&mut raw, first_line), progress, out);
                wants_more(progress)
            }
            Mode::Lines | Mode::OnlyMatching => {
                let lines = first_line..progress.next_line;
                let groups = selected.iter().map(|line| line.index..line.index + 1);
                let slots = progress.layout.place(groups, self.context, lines);
                let lines = Laid {
                    selected: &selected,
                    past_max: &past_max,
                    slots: &slots,
                };
                self.write_lines(path, &lines, (&mut raw, first_line), progress, out);
                wants_more(progress) || progress.layout.owes_context()
            }
        }
    }

    /// Adds what detailed output shows of a piece to its file's `progress`, writing its
    /// selected lines to `out`.
    fn apply_detailed(
        &self,
        path: &[u8],
        found: &Detailed,
        progress: &mut Progress,
        out: &mut Vec<u8>,
    ) {
        let first_line = progress.next_line - found.kept_lines;
        progress.next_line += found.new_lines;
        let selected = self.selection.max_count.map_or(found.blocks.len(), |most| {
            found.blocks.len().min(most - progress.selected)
        });
        let blocks = &found.blocks[..selected];
        let matched_lines = blocks.iter().map(|block| block.lines.len()).sum();
        progress.selected += selected;
        progress.matched_lines += matched_lines;
        progress.matches += (blocks.iter())
            .map(|block| block.matches.len())
            .sum::<usize>();
        if let Some(tally) = self.tally {
            let matches = blocks.iter().flat_map(|block| &block.matches);
            tally.found(matched_lines, matches.map(|found| found.pattern_index));
        }
        if !self.prints_lines() {
            return;
        }
        let groups = (blocks.iter())
            .map(|block| first_line + block.lines.start..first_line + block.lines.end);
        let lines = first_line..progress.next_line;
        let slots = progress.layout.place(groups, self.context_shown(), lines);
        if slots.is_empty() || (self.prints_json() && progress.selected == 0) {
            return;
        }
        if self.pretty.is_none() {
            self.write_heading(path, progress, out);
        }
        self.write_detailed((path, first_line), found, (&slots, selected), out);
    }

    /// Writes the count or presence a file's pieces add up to.
    ///
    /// # Returns
    ///
    /// Whether the file counts as a success for the exit status.
    fn finish(&self, path: &[u8], progress: &Progress, out: &mut Vec<u8>) -> bool {
        match self.mode {
            Mode::Quiet | Mode::FilesWithMatches | Mode::FilesWithoutMatch => {
                self.write_presence(path, progress.selected > 0, out)
            }
            Mode::Count => self.write_count(path, self.capped(progress.selected), out),
            Mode::CountMatches if self.selection.invert => {
                self.write_count(path, progress.selected, out)
            }
            Mode::CountMatches => self.write_count(path, progress.matches, out),
            Mode::Lines | Mode::OnlyMatching => progress.selected > 0,
        }
    }

    /// The lines of `text` with matches that select them. With [`Self::each`], every match of
    /// every pattern is among them, whether or not it overlaps another's.
    pub fn lines_in<'t>(&self, text: &'t str) -> Vec<LineMatch<'t>> {
        let mut found = self.searcher.find_lines(text);
        if !self.each.is_empty() {
            for line in &mut found {
                line.matches.clear();
                for (pattern_index, searcher) in self.each.iter().enumerate() {
                    let matches = searcher.find(line.line).into_iter();
                    line.matches.extend(matches.map(|found| Match {
                        pattern_index,
                        ..found
                    }));
                }
                (line.matches)
                    .sort_unstable_by_key(|found| (found.start, found.end, found.pattern_index));
            }
        }
        if self.selection.whole_line {
            found.retain_mut(|line| {
                let len = line.line.len();
                line.matches.retain(|span| spans_line(span, len));
                !line.matches.is_empty()
            });
        }
        found
    }

    /// The values that predicates matching in the structured document `text` compare, and what
    /// they are, if there are predicates.
    pub fn compared<'t>(
        &self,
        path: &[u8],
        text: &'t str,
    ) -> Option<(&Fields, Vec<StructuredMatch<'t>>)> {
        let fields = self.fields?;
        let files = FileSearcher {
            searcher: &fields.searcher,
            formats: fields.formats.as_ref(),
            ..*self
        };
        Some((fields, files.find_structured(path, text).ok()?.0))
    }

    /// The format of the structured document `text` of the file at `path`.
    ///
    /// # Errors
    ///
    /// Returns an error if neither the file's name nor its text tells.
    pub fn format_of(&self, path: &[u8], text: &str) -> Result<StructuredMode> {
        let mode = self.searcher_for(path, text)?.config().structured_mode();
        mode.context("the search is not structured")
    }

    /// The lines of a piece selected by `found` matches, or of its `line_count` lines the
    /// others when inverting, past the `kept` lines an earlier piece searched. Indexes count
    /// from the piece's first line.
    fn select<'a>(
        &self,
        found: Vec<LineMatch<'a>>,
        kept: usize,
        line_count: usize,
    ) -> Vec<Selected<'a>> {
        if !self.selection.invert {
            return found
                .into_iter()
                .filter(|line| line.line_number > kept)
                .map(|line| Selected {
                    index: line.line_number - 1,
                    line: Some(line.line.as_bytes()),
                    matches: line.matches,
                })
                .collect();
        }
        let matched = found.iter().map(|line| line.line_number - 1);
        unmatched(matched, kept..line_count)
    }

    /// Writes the file's heading, or what begins its JSON output, before its first output.
    fn write_heading(&self, path: &[u8], progress: &mut Progress, out: &mut Vec<u8>) {
        if !progress.headed {
            progress.headed = true;
            if self.prints_json() {
                detail::write_json_begin(out, path);
            } else {
                self.printer.heading(out, path);
            }
        }
    }

    /// Writes each match of `selected` lines, read from `raw` lines that start with line
    /// `first_line` of the file.
    fn write_only_matching(
        &self,
        path: &[u8],
        selected: &[Selected],
        (raw, first_line): (&mut RawLines, usize),
        progress: &mut Progress,
        out: &mut Vec<u8>,
    ) {
        if selected.is_empty() {
            return;
        }
        if let Some(pretty) = self.pretty {
            let texts: Vec<Cow<str>> = selected.iter().map(Selected::text).collect();
            let lines: Vec<Line> = (selected.iter().zip(&texts))
                .map(|(line, text)| Line::selected(line.index + 1, text, &line.matches))
                .collect();
            pretty.only_matches(out, path, &lines);
            return;
        }
        self.write_heading(path, progress, out);
        for line in selected {
            let bytes = if self.printer.column || line.matches.is_empty() {
                raw.get(line.index - first_line, line.line)
            } else {
                &[]
            };
            self.write_matches(path, line, bytes, out);
        }
    }

    /// Writes each match of a selected `line`, or the whole line when inverting selects it,
    /// as ripgrep does. Its bytes are `bytes` when columns print or it has no match.
    fn write_matches(&self, path: &[u8], line: &Selected, bytes: &[u8], out: &mut Vec<u8>) {
        if line.matches.is_empty() {
            let number = line.index + 1;
            return (self.printer).line(out, path, number, bytes, &[], MATCH_SEPARATOR);
        }
        let searched = line.line.unwrap_or_default();
        // Columns count the file's bytes, which replaced bytes may shift.
        let aligned = if self.printer.column {
            aligned_matches(searched, bytes, &line.matches)
        } else {
            Cow::Borrowed(&line.matches[..])
        };
        for (span, aligned) in line.matches.iter().zip(aligned.iter()) {
            let text = &searched[span.start..span.end];
            self.printer
                .only_match(out, path, line.index + 1, aligned.start + 1, text);
        }
    }

    /// Writes `laid` lines, read from `raw` lines that start with line `first_line` of the
    /// file.
    fn write_lines(
        &self,
        path: &[u8],
        laid: &Laid,
        (raw, first_line): (&mut RawLines, usize),
        progress: &mut Progress,
        out: &mut Vec<u8>,
    ) {
        let Laid {
            selected,
            past_max,
            slots,
        } = *laid;
        if slots.is_empty() {
            return;
        }
        // Each slot's bytes with its selected line, or the index of its context line; `None` for
        // a gap. Slots are to be shown in order.
        let mut shown = |at: usize| match slots[at] {
            Slot::Gap => None,
            Slot::Selected(position) => {
                let line = &selected[position];
                Some((raw.get(line.index - first_line, line.line), Ok(line)))
            }
            Slot::Context(index) => {
                raw.move_to(index - first_line, || {
                    slots[at..].iter().find_map(|slot| match *slot {
                        Slot::Selected(position) => {
                            let line = &selected[position];
                            Some((line.index - first_line, line.line?))
                        }
                        Slot::Gap | Slot::Context(_) => None,
                    })
                });
                let found = past_max.binary_search_by_key(&index, |line| line.index);
                let found = found.map(|position| &past_max[position]).map_err(|_| index);
                Some((raw.get(index - first_line, None), found))
            }
        };
        if let Some(pretty) = self.pretty {
            // Pretty rows show text, so a CRLF line's `\r` is dropped instead of drawn.
            // Columns count the file's bytes, which replaced bytes may shift.
            let texts: Vec<(Cow<str>, Option<usize>)> = (0..slots.len())
                .map(|at| match shown(at) {
                    None => (Cow::Borrowed(""), None),
                    Some((bytes, Ok(line))) if line.line.is_some() => {
                        let text = line.text();
                        let aligned = aligned_matches(text.as_bytes(), bytes, &line.matches);
                        let column = aligned.iter().map(|found| found.start + 1).min();
                        (text, column)
                    }
                    Some((bytes, _)) => {
                        let bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
                        (String::from_utf8_lossy(bytes), None)
                    }
                })
                .collect();
            let lines: Vec<Line> = (slots.iter().zip(&texts))
                .filter_map(|(slot, (text, column))| {
                    Some(match *slot {
                        Slot::Gap => return None,
                        // Lines past the limit of `-m` are not among those counted.
                        Slot::Context(index) => Line::context(index + 1, text),
                        Slot::Selected(position) => {
                            let line = &selected[position];
                            Line {
                                column: *column,
                                ..Line::selected(line.index + 1, text, &line.matches)
                            }
                        }
                    })
                })
                .collect();
            pretty.lines(out, path, &lines);
            return;
        }
        self.write_heading(path, progress, out);
        for at in 0..slots.len() {
            match shown(at) {
                None => self.printer.context_break(out),
                Some((bytes, Err(index))) => {
                    self.printer
                        .line(out, path, index + 1, bytes, &[], CONTEXT_SEPARATOR);
                }
                Some((bytes, Ok(line))) if self.mode == Mode::OnlyMatching => {
                    self.write_matches(path, line, bytes, out);
                }
                Some((bytes, Ok(line))) => {
                    let highlights = line.line.map_or(Cow::Borrowed(&[][..]), |searched| {
                        aligned_matches(searched, bytes, &line.matches)
                    });
                    self.printer.line(
                        out,
                        path,
                        line.index + 1,
                        bytes,
                        &highlights,
                        MATCH_SEPARATOR,
                    );
                }
            }
        }
    }

    /// Searches a structured document; each match prints as `path:JQ_PATH:text`. Lines of JSON
    /// that don't parse keep none of the others from printing.
    fn search_structured(&self, path: &[u8], text: &str, out: &mut Vec<u8>) -> Result<bool> {
        if matches!(self.mode, Mode::Count | Mode::CountMatches)
            && self.tally.is_none()
            && self.detail.is_none()
            && self.pretty.is_none()
            && self.each.is_empty()
            && self.report.is_none()
            && let Ok(count) = self.searcher_for(path, text)?.try_count(text)
        {
            return Ok(self.write_count(path, self.capped(count), out));
        }
        let (mut found, error) = self.find_structured(path, text)?;
        if let Some(max_count) = self.selection.max_count {
            found.truncate(max_count);
        }
        let matched = self.write_structured(path, text, &found, out);
        error.map_or(Ok(matched), Err)
    }

    /// Writes the matches `found` in a structured document, and returns whether the file
    /// counts as a success.
    fn write_structured(
        &self,
        path: &[u8],
        text: &str,
        found: &[StructuredMatch],
        out: &mut Vec<u8>,
    ) -> bool {
        if let Some(tally) = self.tally {
            tally.found(found.len(), found.iter().map(|item| item.pattern_index));
        }
        match self.mode {
            Mode::Quiet | Mode::FilesWithMatches | Mode::FilesWithoutMatch => {
                self.write_presence(path, !found.is_empty(), out)
            }
            Mode::Count | Mode::CountMatches => self.write_count(path, found.len(), out),
            Mode::Lines | Mode::OnlyMatching if found.is_empty() => false,
            Mode::Lines | Mode::OnlyMatching => {
                if let Some(pretty) = self.pretty {
                    let Ok(mode) = self.format_of(path, text) else {
                        return false;
                    };
                    let compared = self.compared(path, text);
                    let found = Found {
                        text,
                        mode,
                        matches: found,
                        fields: (compared.as_ref()).map(|(fields, found)| (*fields, &found[..])),
                    };
                    pretty.structured(out, path, found);
                    return true;
                }
                self.printer.heading(out, path);
                self.write_values(path, (text, 0), found, out, |_| {});
                true
            }
        }
    }

    /// Writes the matches `found` in `text`, which follows `lines_before` lines of the file, as
    /// the printer prints them, calling `written` with the length of `out` after each.
    pub fn write_values(
        &self,
        path: &[u8],
        (text, lines_before): (&str, usize),
        found: &[StructuredMatch],
        out: &mut Vec<u8>,
        mut written: impl FnMut(usize),
    ) {
        let places =
            (self.printer.line_number || self.printer.column).then(|| LineStarts::new(text));
        for item in found {
            let (line, column) = (places.as_ref()).map_or((0, 0), |lines| lines.place(item.start));
            let place = (lines_before + line, column);
            let value = single_line(item.node_text);
            self.printer
                .structured(out, path, place, &item.path, &value);
            written(out.len());
        }
    }

    /// Caps a count of selected lines at `--max-count`.
    fn capped(&self, count: usize) -> usize {
        self.selection
            .max_count
            .map_or(count, |max_count| count.min(max_count))
    }

    /// Writes a count; zero counts print only with `--include-zero`, as in ripgrep.
    pub fn write_count(&self, path: &[u8], count: usize, out: &mut Vec<u8>) -> bool {
        if count > 0 || self.include_zero {
            match self.pretty {
                Some(pretty) => pretty.count(out, path, count),
                None => self.printer.count(out, path, count),
            }
        }
        count > 0
    }

    /// Writes the path for `-l` or `--files-without-match` and returns the file's success.
    pub fn write_presence(&self, path: &[u8], found: bool, out: &mut Vec<u8>) -> bool {
        let success = match self.mode {
            Mode::FilesWithoutMatch => !found,
            Mode::Lines
            | Mode::OnlyMatching
            | Mode::Count
            | Mode::CountMatches
            | Mode::FilesWithMatches
            | Mode::Quiet => found,
        };
        if success && self.mode != Mode::Quiet {
            match self.pretty {
                Some(pretty) => pretty.file(out, path),
                None => self.printer.path(out, path),
            }
        }
        success
    }
}

/// Whether `text` starts like JSON documents: with an object, or an array that a TOML table's
/// header isn't.
fn starts_like_json(text: &str) -> bool {
    let text = text.trim_start_matches('\u{feff}').trim_start();
    match text.strip_prefix('[') {
        Some(items) => {
            items.trim_start().starts_with(['{', '[', '"', ']', '-']) || {
                let item = items.trim_start();
                item.starts_with(|first: char| first.is_ascii_digit())
            }
        }
        None => text.starts_with('{'),
    }
}

/// `text` on one line: line breaks in `{...}` and `[...]` with the indentation after them
/// become spaces, and other line breaks are written as `\n`.
fn single_line(text: &str) -> Cow<'_, str> {
    if !text.contains('\n') {
        return Cow::Borrowed(text);
    }
    let encloses = |open, close| text.starts_with(open) && text.ends_with(close);
    let lines = text.lines();
    Cow::Owned(if encloses('{', '}') || encloses('[', ']') {
        lines.map(str::trim).collect::<Vec<_>>().join(" ")
    } else {
        lines.collect::<Vec<_>>().join("\\n")
    })
}

/// The lines among `lines` that `matched`, indexes in order, leaves out.
fn unmatched<'a>(matched: impl Iterator<Item = usize>, lines: Range<usize>) -> Vec<Selected<'a>> {
    let mut matched = matched.peekable();
    lines
        .filter(|index| {
            while matched.next_if(|matched| matched < index).is_some() {}
            matched.next_if_eq(index).is_none()
        })
        .map(|index| Selected {
            index,
            line: None,
            matches: SmallVec::new(),
        })
        .collect()
}

/// Whether `found` spans all `len` bytes of its line's text, as `--line-regexp` selects.
pub fn spans_line(found: &Match, len: usize) -> bool {
    found.start == 0 && found.end == len
}

/// `matches`, offsets into `searched`, moved onto `raw`: the same line before each invalid
/// UTF-8 sequence was replaced.
pub fn aligned_matches<'m>(searched: &[u8], raw: &[u8], matches: &'m [Match]) -> Cow<'m, [Match]> {
    if raw.starts_with(searched) {
        return Cow::Borrowed(matches);
    }
    // Where the text after each replacement starts, in `searched` and in `raw`.
    let mut texts = vec![(0, 0)];
    let (mut searched_end, mut raw_end) = (0, 0);
    for chunk in raw
        .utf8_chunks()
        .filter(|chunk| !chunk.invalid().is_empty())
    {
        searched_end += chunk.valid().len() + char::REPLACEMENT_CHARACTER.len_utf8();
        raw_end += chunk.valid().len() + chunk.invalid().len();
        texts.push((searched_end, raw_end));
    }
    let moved = |at: usize| {
        let next = texts.partition_point(|&(start, _)| start <= at);
        let (searched_start, raw_start) = texts[next - 1];
        // Fuzzy matches may start or end within a replacement, which stands for fewer bytes.
        let next_start = texts.get(next).map_or(raw.len(), |&(_, start)| start);
        (raw_start + at - searched_start).min(next_start)
    };
    Cow::Owned(
        (matches.iter())
            .map(|found| Match {
                start: moved(found.start),
                end: moved(found.end),
                pattern_index: found.pattern_index,
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use std::path::Path;

    use crate::cli::args::Args;
    use crate::cli::pieces::PIECE_LEN;
    use crate::{CaseMode, SearchConfig, SearchConfigBuilder};

    use super::*;

    const PRINTER: Printer = Printer {
        with_filename: false,
        heading: false,
        line_number: true,
        column: false,
        null: false,
        color: false,
    };
    const SELECTION: Selection = Selection {
        invert: false,
        whole_line: false,
        max_count: None,
        text: false,
        binary: false,
    };
    const TEXT: &[u8] = b"one hit\ntwo\nthree\nfour hit\nfive\nsix\nseven\neight hit\nhit\n";

    /// A plain searcher of files, with `--pretty` off.
    fn file_searcher(
        searcher: &Searcher,
        (mode, selection): (Mode, Selection),
        context: (usize, usize),
        printer: Printer,
    ) -> FileSearcher<'_> {
        FileSearcher {
            searcher,
            selection,
            mode,
            include_zero: false,
            context,
            printer,
            pretty: None,
            each: &[],
            fields: None,
            tally: None,
            structured: false,
            formats: None,
            detail: None,
            report: None,
            line_local: true,
        }
    }

    /// Searches `text` whole, doing with NUL bytes what `binary` says.
    fn search_whole(files: &FileSearcher, text: &[u8], binary: Binary) -> (Vec<u8>, bool) {
        let mut out = Vec::new();
        let (success, _) = files
            .search(b"t", &mut text.to_vec(), binary, &mut out)
            .expect("search should succeed");
        (out, success)
    }

    fn run(mode: Mode, selection: Selection, context: (usize, usize)) -> (String, bool) {
        let searcher =
            Searcher::new(["hit"], SearchConfig::default()).expect("searcher should compile");
        let files = file_searcher(&searcher, (mode, selection), context, PRINTER);
        let (out, success) = search_whole(&files, TEXT, Binary::Search);
        (
            String::from_utf8(out).expect("output should be UTF-8"),
            success,
        )
    }

    #[test]
    fn lines_print_with_numbers() {
        assert_eq!(
            run(Mode::Lines, SELECTION, (0, 0)),
            (
                "1:one hit\n4:four hit\n8:eight hit\n9:hit\n".to_owned(),
                true
            )
        );
    }

    #[test]
    fn context_merges_overlaps_and_breaks_gaps() {
        let (output, _) = run(Mode::Lines, SELECTION, (1, 1));

        assert_eq!(
            output,
            "1:one hit\n2-two\n3-three\n4:four hit\n5-five\n--\n7-seven\n8:eight hit\n9:hit\n"
        );
    }

    #[test]
    fn inverted_and_capped_selections() {
        let inverted = Selection {
            invert: true,
            max_count: Some(2),
            ..SELECTION
        };

        assert_eq!(run(Mode::Lines, inverted, (0, 0)).0, "2:two\n3:three\n");
        assert_eq!(run(Mode::Count, inverted, (0, 0)).0, "2\n");
    }

    #[test]
    fn whole_line_selection_keeps_exact_lines() {
        let whole = Selection {
            whole_line: true,
            ..SELECTION
        };

        assert_eq!(run(Mode::Lines, whole, (0, 0)).0, "9:hit\n");
    }

    #[test]
    fn counts_and_presence() {
        assert_eq!(run(Mode::Count, SELECTION, (0, 0)).0, "4\n");
        assert_eq!(run(Mode::CountMatches, SELECTION, (0, 0)).0, "4\n");
        assert_eq!(
            run(Mode::FilesWithMatches, SELECTION, (0, 0)),
            ("t\n".to_owned(), true)
        );
        assert_eq!(
            run(Mode::FilesWithoutMatch, SELECTION, (0, 0)),
            (String::new(), false)
        );
        assert_eq!(run(Mode::Quiet, SELECTION, (0, 0)), (String::new(), true));
    }

    #[test]
    fn inverted_count_and_presence_handle_invalid_utf8_and_nuls() {
        let searcher =
            Searcher::new(["hit"], SearchConfig::default()).expect("literal pattern compiles");
        let inverted = Selection {
            invert: true,
            ..SELECTION
        };
        let files = file_searcher(&searcher, (Mode::Count, inverted), (0, 0), PRINTER);
        let (out, success) = search_whole(&files, b"hit\n\xff\nnone\n", Binary::Search);
        assert_eq!(out, b"2\n");
        assert!(success);

        let capped = Selection {
            max_count: Some(1),
            ..inverted
        };
        let files = file_searcher(&searcher, (Mode::Count, capped), (0, 0), PRINTER);
        let (out, success) = search_whole(&files, b"hit\n\xff\nnone\n", Binary::Search);
        assert_eq!(out, b"1\n");
        assert!(success);

        let files = file_searcher(&searcher, (Mode::Count, inverted), (0, 0), PRINTER);
        let (out, success) = search_whole(&files, b"hit\n\0\nnone\n", Binary::Search);
        assert_eq!(out, b"2\n");
        assert!(success);

        let files = file_searcher(
            &searcher,
            (Mode::FilesWithMatches, SELECTION),
            (0, 0),
            PRINTER,
        );
        let (out, success) = search_whole(&files, b"\xffhit\nnone\n", Binary::Search);
        assert_eq!(out, b"t\n");
        assert!(success);

        let files = file_searcher(&searcher, (Mode::CountMatches, SELECTION), (0, 0), PRINTER);
        let (out, success) = search_whole(&files, b"\xffhit\nnone\n", Binary::Search);
        assert_eq!(out, b"1\n");
        assert!(success);
    }

    #[test]
    fn matches_align_around_replaced_bytes() {
        let span = |start, end| Match {
            start,
            end,
            pattern_index: 0,
        };
        let searched = "caf\u{fffd} ERROR \u{fffd}\u{fffd}x".as_bytes();
        let raw = b"caf\xe9 ERROR \xe2\x82\xffx\r";
        let matches = [span(0, 3), span(7, 12), span(2, 6), span(19, 20)];

        let aligned = aligned_matches(searched, raw, &matches);

        assert_eq!(
            aligned.as_ref(),
            [span(0, 3), span(5, 10), span(2, 4), span(14, 15)]
        );
    }

    #[test]
    fn invalid_utf8_lines_print_as_their_original_bytes() {
        let searcher =
            Searcher::new(["ERROR"], SearchConfig::default()).expect("searcher should compile");
        let files = FileSearcher {
            searcher: &searcher,
            selection: SELECTION,
            mode: Mode::Lines,
            include_zero: false,
            context: (0, 0),
            printer: PRINTER,
            pretty: None,
            each: &[],
            fields: None,
            tally: None,
            structured: false,
            formats: None,
            detail: None,
            report: None,
            line_local: true,
        };
        let (out, _) = search_whole(&files, b"caf\xe9 ERROR\r\nok\n", Binary::Search);

        assert_eq!(out, b"1:caf\xe9 ERROR\r\n");

        let files = FileSearcher {
            printer: Printer {
                column: true,
                ..PRINTER
            },
            ..files
        };
        let (out, _) = search_whole(&files, b"\xe9 ERROR \xe9\n", Binary::Search);
        assert_eq!(out, b"1:3:\xe9 ERROR \xe9\n");
    }

    #[test]
    fn pretty_lines_drop_carriage_returns_and_count_matches() {
        let searcher =
            Searcher::new(["ERROR"], SearchConfig::default()).expect("searcher should compile");
        let tally = Tally::new(1);
        let files = FileSearcher {
            searcher: &searcher,
            selection: SELECTION,
            mode: Mode::Lines,
            include_zero: false,
            context: (0, 0),
            printer: PRINTER,
            pretty: Some(Pretty {
                theme: &crate::cli::style::Theme::default(),
                width: None,
                several: true,
                numbers: true,
                columns: false,
                headings: true,
                values: None,
                limit: crate::cli::pretty::Limit::Rows,
                trim: false,
            }),
            each: &[],
            fields: None,
            tally: Some(&tally),
            structured: false,
            formats: None,
            detail: None,
            report: None,
            line_local: true,
        };
        let (out, _) = search_whole(&files, b"ok\r\nERROR one ERROR\r\n", Binary::Search);

        assert_eq!(
            String::from_utf8(out).expect("output should be UTF-8"),
            "t  2 matches on 1 line\n  2 \u{258e} ERROR one ERROR\n"
        );

        let pretty = files.pretty.map(|pretty| Pretty {
            columns: true,
            ..pretty
        });
        let files = FileSearcher { pretty, ..files };
        let (out, _) = search_whole(&files, b"\xe9 ERROR\n", Binary::Search);

        assert_eq!(
            String::from_utf8(out).expect("output should be UTF-8"),
            "t  1 match\n1:3 \u{258e} \u{fffd} ERROR\n"
        );
    }

    /// Lines with matches scattered among CRLF, invalid UTF-8, and lines without one, ending
    /// without a line feed.
    fn long_text() -> Vec<u8> {
        let mut text: Vec<u8> = (0..600)
            .flat_map(|index| match index % 37 {
                0 => format!("{index} hit\n").into_bytes(),
                5 => format!("{index} hit and hit\r\n").into_bytes(),
                11 => b"caf\xe9 hit\n".to_vec(),
                12 => b"hit\n".to_vec(),
                _ => format!("{index} filler\n").into_bytes(),
            })
            .collect();
        text.extend_from_slice(b"last hit");
        text
    }

    /// Searches `text` in pieces of at most `piece_len` bytes, holding all of the output.
    fn search_in_pieces(
        files: &FileSearcher,
        text: &[u8],
        binary: Binary,
        piece_len: usize,
    ) -> (Vec<u8>, bool) {
        let source = Source {
            name: b"t",
            reader: text,
            len: None,
            file: None,
            binary,
            piece_len,
            parallel: false,
            live: false,
        };
        let mut out = Vec::new();
        let success = files
            .search_reader(source, &mut out, None)
            .expect("reads from memory succeed");
        (out, success)
    }

    /// Searches the file at `path` in a pool of three threads, in pieces of at most
    /// `piece_len` bytes, holding all of the output.
    fn search_in_parallel(
        files: &FileSearcher,
        path: &Path,
        binary: Binary,
        piece_len: usize,
    ) -> (Vec<u8>, bool) {
        let file = std::fs::File::open(path).expect("the temporary file opens");
        let source = Source {
            name: b"t",
            len: Some(file.metadata().expect("the file has metadata").len()),
            reader: &file,
            file: Some(&file),
            binary,
            piece_len,
            parallel: true,
            live: false,
        };
        let mut out = Vec::new();
        let success = on_threads(3, || {
            assert!(source.reads_in_parallel());
            files.search_reader(source, &mut out, None)
        })
        .expect("the file reads");
        (out, success)
    }

    /// Runs `run` in a pool of `threads` threads.
    fn on_threads<T: Send>(threads: usize, run: impl FnOnce() -> T + Send) -> T {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build();
        pool.expect("the pool starts").install(run)
    }

    /// A temporary file holding `content`.
    fn temporary_file(content: &[u8]) -> tempfile::NamedTempFile {
        let mut file = tempfile::NamedTempFile::new().expect("create a temporary file");
        io::Write::write_all(&mut file, content).expect("write the temporary file");
        file
    }

    #[test]
    fn pieces_give_the_output_of_the_whole_text() {
        let searcher =
            Searcher::new(["hit"], SearchConfig::default()).expect("searcher should compile");
        let text = long_text();
        let selections = [
            SELECTION,
            Selection {
                invert: true,
                ..SELECTION
            },
            Selection {
                max_count: Some(5),
                ..SELECTION
            },
            Selection {
                invert: true,
                max_count: Some(40),
                ..SELECTION
            },
            Selection {
                whole_line: true,
                ..SELECTION
            },
            Selection {
                max_count: Some(0),
                ..SELECTION
            },
        ];
        let modes = [
            Mode::Lines,
            Mode::OnlyMatching,
            Mode::Count,
            Mode::CountMatches,
            Mode::FilesWithMatches,
            Mode::FilesWithoutMatch,
            Mode::Quiet,
        ];
        let printers = [
            PRINTER,
            Printer {
                line_number: false,
                ..PRINTER
            },
            Printer {
                column: true,
                heading: true,
                with_filename: true,
                ..PRINTER
            },
        ];
        let file = temporary_file(&text);
        for (mode, selection, context, printer) in combinations_of(&modes, &selections, &printers) {
            let files = file_searcher(&searcher, (mode, selection), context, printer);
            let (whole, success) = search_whole(&files, &text, Binary::Search);
            for piece_len in [1, 60, 700, PIECE_LEN] {
                assert_eq!(
                    search_in_pieces(&files, &text, Binary::Search, piece_len),
                    (whole.clone(), success),
                    "{mode:?} {selection:?} {context:?} {printer:?} in pieces of {piece_len}"
                );
            }
            for piece_len in [7, 60, 700] {
                assert_eq!(
                    search_in_parallel(&files, file.path(), Binary::Search, piece_len),
                    (whole.clone(), success),
                    "{mode:?} {selection:?} {context:?} {printer:?} on threads in pieces of \
                     {piece_len}"
                );
            }
        }
    }

    /// `output` with the times in it, which differ from run to run, left out.
    fn untimed(output: &[u8]) -> String {
        let mut text = String::from_utf8_lossy(output).into_owned();
        while let Some(start) = text.find("\"elapsed\"") {
            let end = text[start..]
                .find('}')
                .map_or(text.len(), |at| start + at + 1);
            text.replace_range(start..end, "");
        }
        text
    }

    #[test]
    fn pieces_give_the_detailed_output_of_the_whole_text() {
        let searcher =
            Searcher::new(["hit"], SearchConfig::default()).expect("searcher should compile");
        let text = long_text();
        let file = temporary_file(&text);
        let selections = [
            SELECTION,
            Selection {
                invert: true,
                ..SELECTION
            },
            Selection {
                max_count: Some(5),
                ..SELECTION
            },
        ];
        let printer = Printer {
            column: true,
            with_filename: true,
            ..PRINTER
        };
        let bare = Printer {
            line_number: false,
            heading: true,
            ..printer
        };
        for flags in [
            &["--json"][..],
            &["--json", "-r", "<$1>"],
            &["--vimgrep", "-b"],
            &["-r", "$1\n$0"],
            &["--passthru", "-b"],
            &["--stats", "-M", "9", "--max-columns-preview"],
        ] {
            let args = Args::try_parse_from([&["byteseek"], flags, &["hit"]].concat())
                .expect("the flags parse");
            let args = args.detail().expect("the flags ask for detail");
            let expressions = Some(vec!["h(i)t".to_owned()]);
            let detail = Detail::new(args, expressions, (SearchConfig::default(), false))
                .expect("the pattern compiles");
            for (mode, selection, context, printer) in combinations_of(
                &[Mode::Lines, Mode::OnlyMatching, Mode::CountMatches],
                &selections,
                &[printer, bare],
            ) {
                let context = if args.passthru { (0, 0) } else { context };
                let files = FileSearcher {
                    detail: Some(&detail),
                    ..file_searcher(&searcher, (mode, selection), context, printer)
                };
                let (whole, success) = search_whole(&files, &text, Binary::Search);
                let case = format!("{flags:?} {mode:?} {selection:?} {context:?} {printer:?}");
                // What isn't read past `--max-count` is only known of an input with a length.
                if selection.max_count.is_none() {
                    for piece_len in [1, 700] {
                        let (pieces, found) =
                            search_in_pieces(&files, &text, Binary::Search, piece_len);
                        assert_eq!(
                            (untimed(&pieces), found),
                            (untimed(&whole), success),
                            "{case} in pieces of {piece_len}"
                        );
                    }
                }
                for piece_len in [60, 700] {
                    let (parallel, found) =
                        search_in_parallel(&files, file.path(), Binary::Search, piece_len);
                    assert_eq!(
                        (untimed(&parallel), found),
                        (untimed(&whole), success),
                        "{case} on threads in pieces of {piece_len}"
                    );
                }
            }
        }
    }

    /// Gives a line, then fails: a search that reads on after it has what it needs fails too.
    struct OneLine(bool);

    impl Read for OneLine {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            if mem::replace(&mut self.0, true) {
                return Err(io::Error::other("read past the first line"));
            }
            let line = b"a hit\n";
            buffer[..line.len()].copy_from_slice(line);
            Ok(line.len())
        }
    }

    #[test]
    fn detailed_output_comes_line_by_line_and_stops_reading_at_the_most_lines() {
        let searcher =
            Searcher::new(["hit"], SearchConfig::default()).expect("searcher should compile");
        let args = Args::try_parse_from(["byteseek", "--vimgrep", "hit"]).expect("flags parse");
        let args = args.detail().expect("the flags ask for detail");
        let detail = Detail::new(
            args,
            Some(vec!["hit".to_owned()]),
            (SearchConfig::default(), false),
        )
        .expect("the pattern compiles");
        for max_count in [None, Some(1)] {
            let selection = Selection {
                max_count,
                ..SELECTION
            };
            let files = FileSearcher {
                detail: Some(&detail),
                ..file_searcher(&searcher, (Mode::Lines, selection), (0, 0), PRINTER)
            };
            let source = Source {
                name: b"t",
                reader: OneLine(false),
                len: None,
                file: None,
                binary: Binary::Notice,
                piece_len: PIECE_LEN,
                parallel: false,
                live: true,
            };
            let mut emitted = Vec::new();
            let mut emit = |bytes: &[u8]| {
                emitted.extend_from_slice(bytes);
                Ok(())
            };

            let searched = files.search_reader(source, &mut Vec::new(), Some(&mut emit));

            assert_eq!(emitted, b"1:a hit\n");
            assert_eq!(searched.is_ok(), max_count.is_some());
        }
    }

    #[test]
    fn matches_within_replacements_stay_in_the_bytes_replaced() {
        let raw = b"a\xe6\x97b\xff";
        let searched = String::from_utf8_lossy(raw);
        let found = |start, end| Match {
            start,
            end,
            pattern_index: 0,
        };
        for start in 0..=searched.len() {
            for end in start..=searched.len() {
                let aligned = aligned_matches(searched.as_bytes(), raw, &[found(start, end)])[0];

                assert!(aligned.start <= aligned.end && aligned.end <= raw.len());
            }
        }
        let whole = [found(0, 1), found(1, 4), found(4, 5), found(5, 8)];
        let expected = [found(0, 1), found(1, 3), found(3, 4), found(4, 5)];
        assert_eq!(
            aligned_matches(searched.as_bytes(), raw, &whole)[..],
            expected
        );
    }

    #[test]
    fn a_panic_on_a_thread_ends_the_search_of_the_others() {
        let ended = thread::spawn(|| {
            let file = tempfile::tempfile().expect("create a temporary file");
            let (searching, left_output) = (AtomicBool::new(true), AtomicUsize::new(0));
            let (spares, mut out) = (Mutex::default(), Vec::new());
            let searcher =
                Searcher::new(["hit"], SearchConfig::default()).expect("searcher should compile");
            let files = file_searcher(&searcher, (Mode::Lines, SELECTION), (0, 0), PRINTER);
            let assembly = Assembly::new(&files, (b"t", Binary::Search), &mut out, None);
            let shared = Shared {
                file: ParallelFile {
                    name: b"t",
                    file: &file,
                    len: 2,
                    binary: Binary::Search,
                    piece_len: 1,
                    threads: 2,
                },
                keep: 0,
                numbering: Turns::new(
                    Numbering {
                        next_line: 0,
                        first_lines: vec![0; 2],
                    },
                    2,
                ),
                output: Turns::new(
                    Output {
                        assembly,
                        error: None,
                    },
                    2,
                ),
                searching: &searching,
                left_output: &left_output,
                spares: &spares,
                ended: AtomicBool::new(false),
            };
            thread::scope(|scope| {
                let shared = &shared;
                scope.spawn(move || shared.take(&shared.output, 1, |_| false));
                let panicked = scope.spawn(move || {
                    let _guard = EndOnPanic(shared);
                    panic!("a piece's search fails");
                });
                panicked.join().is_err()
            })
        });

        assert!(ended.join().expect("the search ends"));
    }

    /// Lines with matches of `hit` and `café` among invalid UTF-8, line feeds after carriage
    /// returns, and a last line without a line feed.
    fn mixed_text() -> Vec<u8> {
        let mut text = Vec::new();
        for index in 0..300 {
            text.extend_from_slice(match index % 7 {
                0 => b"caf\xe9 hit\r\n",
                1 => b"miss\n",
                2 => b"hit\r\n",
                3 => b"\xff\xfe hit hit \x80\n",
                4 => b"hit\n",
                // `café` after a lone lead byte and a cut-off sequence, and before a stray
                // continuation byte.
                5 => b"\xc3caf\xc3\xa9\xa9 \xe2\x82caf\xc3\xa9 hit\n",
                _ => b"plain line\n",
            });
        }
        text.extend_from_slice(b"last hit");
        text
    }

    #[test]
    fn bytes_format_like_their_decoded_text() {
        for pattern in ["hit", "caf\u{e9}", "CAF\u{e9}"] {
            for case_mode in [CaseMode::Sensitive, CaseMode::AsciiInsensitive] {
                let config = SearchConfig::builder().case_mode(case_mode);
                bytes_format_like_decoded_text_of(pattern, config);
            }
        }
    }

    /// Checks that searching for `pattern` with `config` in raw bytes prints what searching
    /// decoded text does.
    fn bytes_format_like_decoded_text_of(pattern: &str, config: SearchConfigBuilder) {
        let fused = Searcher::new([pattern], config.build()).expect("searcher should compile");
        // Overlapping matches keep this searcher on decoded text, with the same matches.
        let decoded = Searcher::new([pattern, "absent"], config.overlapping(true).build())
            .expect("searcher should compile");
        assert!(fused.matches_bytes_as_text() && !decoded.matches_bytes_as_text());
        let text = mixed_text();
        let file = temporary_file(&text);
        let selections = [
            SELECTION,
            Selection {
                invert: true,
                ..SELECTION
            },
            Selection {
                whole_line: true,
                ..SELECTION
            },
            Selection {
                whole_line: true,
                invert: true,
                ..SELECTION
            },
        ];
        let bare = Printer {
            line_number: false,
            ..PRINTER
        };
        let printers = [
            PRINTER,
            bare,
            Printer {
                color: true,
                ..bare
            },
            Printer {
                column: true,
                with_filename: true,
                ..PRINTER
            },
            Printer {
                with_filename: true,
                heading: true,
                ..bare
            },
        ];
        for mode in [Mode::Lines, Mode::OnlyMatching] {
            for (&selection, &printer) in selections
                .iter()
                .flat_map(|s| printers.iter().map(move |p| (s, p)))
            {
                let expected = file_searcher(&decoded, (mode, selection), (0, 0), printer);
                let files = file_searcher(&fused, (mode, selection), (0, 0), printer);
                let (whole, success) = search_whole(&expected, &text, Binary::Search);
                for piece_len in [1, 60, PIECE_LEN] {
                    assert_eq!(
                        search_in_pieces(&files, &text, Binary::Search, piece_len),
                        (whole.clone(), success),
                        "{pattern} {mode:?} {selection:?} {printer:?} in pieces of {piece_len}"
                    );
                }
                assert_eq!(
                    search_in_parallel(&files, file.path(), Binary::Search, 60),
                    (whole.clone(), success),
                    "{pattern} {mode:?} {selection:?} {printer:?} on threads"
                );
            }
        }
    }

    #[test]
    fn context_of_lines_selected_from_bytes_prints_like_that_of_decoded_text() {
        let config = SearchConfig::builder();
        let from_bytes = Searcher::new(["hit"], config.build()).expect("searcher should compile");
        // Overlapping matches keep this searcher on decoded text, with the same matches.
        let decoded = Searcher::new(["hit", "absent"], config.overlapping(true).build())
            .expect("searcher should compile");
        let capped = Selection {
            max_count: Some(3),
            ..SELECTION
        };
        let whole_line = Selection {
            whole_line: true,
            ..SELECTION
        };
        let bare = Printer {
            line_number: false,
            ..PRINTER
        };
        let column = Printer {
            column: true,
            ..PRINTER
        };
        // Long enough for threads to share its search.
        let long = [long_text().repeat(20), mixed_text()].concat();
        for (mode, selection, context, printer) in combinations_of(
            &[Mode::Lines, Mode::OnlyMatching],
            &[SELECTION, capped, whole_line],
            &[PRINTER, bare, column],
        ) {
            let expected = file_searcher(&decoded, (mode, selection), context, printer);
            let files = file_searcher(&from_bytes, (mode, selection), context, printer);
            for (text, piece_len) in [
                (&mixed_text(), 1),
                (&mixed_text(), 60),
                (&long, 700),
                (&long, PIECE_LEN),
            ] {
                assert_eq!(
                    search_in_pieces(&files, text, Binary::Notice, piece_len),
                    search_whole(&expected, text, Binary::Notice),
                    "{mode:?} {selection:?} {context:?} {printer:?} in pieces of {piece_len}"
                );
            }
        }
    }

    #[test]
    fn whole_words_are_never_found_next_to_bytes_that_are_not_utf8() {
        let config = SearchConfig::builder().whole_word(true).build();
        let searcher = Searcher::new(["hit"], config).expect("searcher should compile");
        let columns = Printer {
            column: true,
            ..PRINTER
        };
        for printer in [PRINTER, columns] {
            let files = file_searcher(&searcher, (Mode::Lines, SELECTION), (0, 0), printer);

            let (out, _) = search_whole(&files, b"\xffhit\nhit\xc3\n\xff hit\n", Binary::Search);

            let column = if printer.column { "3:" } else { "" };
            assert_eq!(out, [b"3:", column.as_bytes(), b"\xff hit\n"].concat());
        }
    }

    #[test]
    fn highlights_and_columns_format_from_bytes_only_when_valid() {
        let searcher =
            Searcher::new(["hit"], SearchConfig::default()).expect("searcher should compile");
        let plain = file_searcher(&searcher, (Mode::Lines, SELECTION), (0, 0), PRINTER);
        let colored = Printer {
            color: true,
            ..PRINTER
        };
        let colored = file_searcher(&searcher, (Mode::Lines, SELECTION), (0, 0), colored);

        assert!(plain.prints_bytes_as_text(b"caf\xe9 hit"));
        assert!(colored.prints_bytes_as_text("caf\u{e9} hit".as_bytes()));
        assert!(!colored.prints_bytes_as_text(b"caf\xe9 hit"));
    }

    #[test]
    fn turns_run_in_order_whichever_thread_leaves_or_takes_them() {
        let (threads, pieces) = (3, 60);
        let turns = Turns::new(Vec::new(), threads);
        let ended = AtomicBool::new(false);
        thread::scope(|scope| {
            for first in 0..threads {
                let (turns, ended) = (&turns, &ended);
                scope.spawn(move || {
                    for index in (first..pieces).step_by(threads) {
                        let turn = move |order: &mut Vec<usize>| {
                            order.push(index);
                            false
                        };
                        if index % 4 == 0 {
                            turns.take(index, ended, turn);
                        } else {
                            turns.leave(index, ended, Box::new(turn));
                        }
                        let passed = turns.read_past(index, ended, Vec::len);
                        assert!(passed.is_some_and(|len| len > index));
                    }
                });
            }
        });

        assert_eq!(turns.into_inner(), (0..pieces).collect::<Vec<_>>());
    }

    #[test]
    fn a_turn_that_ends_the_search_runs_no_later_turn() {
        let turns = Turns::new(0, 1);
        let ended = AtomicBool::new(false);
        let add = |ends| {
            Box::new(move |count: &mut usize| {
                *count += 1;
                ends
            })
        };
        turns.leave(2, &ended, add(false));
        turns.leave(1, &ended, add(true));

        assert!(turns.leave(0, &ended, add(false)));
        assert_eq!(turns.into_inner(), 2);
    }

    /// Every mode, selection, context, and printer together.
    fn combinations_of(
        modes: &[Mode],
        selections: &[Selection],
        printers: &[Printer],
    ) -> Vec<(Mode, Selection, (usize, usize), Printer)> {
        let contexts = [(0, 0), (2, 0), (0, 3), (2, 2)];
        let mut combinations = Vec::new();
        for &mode in modes {
            for &selection in selections {
                for context in contexts {
                    for &printer in printers {
                        combinations.push((mode, selection, context, printer));
                    }
                }
            }
        }
        combinations
    }

    /// Lines with matches, more than ripgrep's first read holds, then a NUL byte's line and
    /// `after` past it; returns them and where the NUL byte's line starts.
    fn text_with_late_nul(after: &[u8]) -> (Vec<u8>, usize) {
        let mut text = long_text().repeat(20);
        text.push(b'\n');
        let line_start = text.len();
        text.extend_from_slice(b"late\0 hit\n");
        text.extend_from_slice(after);
        (text, line_start)
    }

    #[test]
    fn every_search_path_stops_at_the_line_of_a_late_nul_byte() {
        let searcher =
            Searcher::new(["hit"], SearchConfig::default()).expect("searcher should compile");
        let capped = Selection {
            max_count: Some(3),
            ..SELECTION
        };
        let inverted = Selection {
            invert: true,
            ..SELECTION
        };
        let modes = [
            Mode::Lines,
            Mode::OnlyMatching,
            Mode::Count,
            Mode::FilesWithMatches,
            Mode::FilesWithoutMatch,
        ];
        let (text, _) = text_with_late_nul(b"filler\nhit\n");
        let file = temporary_file(&text);
        for (mode, selection, context, printer) in
            combinations_of(&modes, &[SELECTION, capped, inverted], &[PRINTER])
        {
            let files = file_searcher(&searcher, (mode, selection), context, printer);
            for binary in [Binary::Notice, Binary::Quit] {
                let whole = search_whole(&files, &text, binary);
                let case = format!("{mode:?} {selection:?} {context:?} {binary:?}");

                assert_eq!(search_in_pieces(&files, &text, binary, 60), whole, "{case}");
                assert_eq!(
                    search_in_parallel(&files, file.path(), binary, 60),
                    whole,
                    "{case}"
                );
            }
        }
    }

    #[test]
    fn a_nul_byte_ends_the_lines_printed_with_a_notice_or_warning() {
        let searcher =
            Searcher::new(["hit"], SearchConfig::default()).expect("searcher should compile");
        let files = file_searcher(&searcher, (Mode::Lines, SELECTION), (0, 0), PRINTER);
        let counts = file_searcher(&searcher, (Mode::Count, SELECTION), (0, 0), PRINTER);
        let (text, line_start) = text_with_late_nul(b"");
        let (mut notice, _) = search_whole(&files, &text[..line_start], Binary::Search);
        let mut stopped = notice.clone();
        files
            .printer
            .binary_match(&mut notice, b"t", line_start + 4);
        files
            .printer
            .binary_stopped(&mut stopped, b"t", line_start + 4);

        assert_eq!(search_whole(&files, &text, Binary::Notice), (notice, true));
        assert_eq!(search_whole(&files, &text, Binary::Quit), (stopped, true));
        assert_eq!(
            search_whole(&counts, &text, Binary::Quit),
            (Vec::new(), false)
        );
        // A NUL byte in ripgrep's first read prints only the notice.
        let mut early = Vec::new();
        files.printer.binary_match(&mut early, b"t", 5);
        assert_eq!(
            search_whole(&files, b"hit\nx\0 hit\n", Binary::Notice),
            (early, true)
        );
        assert_eq!(
            search_whole(&files, b"hit\nx\0 hit\n", Binary::Quit),
            (Vec::new(), false)
        );
        // NUL bytes past the notice's line end lines.
        let mut past = Vec::new();
        files.printer.binary_match(&mut past, b"t", 1);
        assert_eq!(
            search_whole(&files, b"x\0hit\n", Binary::Notice),
            (past, true)
        );
    }

    #[test]
    fn context_past_a_nul_byte_ends_the_search_as_in_ripgrep() {
        let searcher =
            Searcher::new(["hit"], SearchConfig::default()).expect("searcher should compile");
        let after = file_searcher(&searcher, (Mode::Lines, SELECTION), (0, 1), PRINTER);
        let before = file_searcher(&searcher, (Mode::Lines, SELECTION), (1, 0), PRINTER);
        let notice = |prefix: &[u8], nul_offset| {
            let mut out = prefix.to_vec();
            PRINTER.binary_match(&mut out, b"t", nul_offset);
            (out, true)
        };

        // A line selected past the NUL byte ends the group of lines before it.
        assert_eq!(
            search_whole(&after, b"hit\nx\0\nhit\n", Binary::Notice),
            notice(b"", 5)
        );
        let filler = b"filler\n".repeat(10_000);
        let text = [b"hit\n", &filler[..], b"x\0\nhit\n"].concat();
        assert_eq!(
            search_whole(&after, &text, Binary::Notice),
            notice(b"1:hit\n2-filler\n--\n", 5 + filler.len())
        );
        // Context still owed at the NUL byte's line ends the search there.
        let owed = [&filler[..], b"hit\nx\0\nhit\n"].concat();
        assert_eq!(
            search_whole(&after, &owed, Binary::Notice),
            notice(format!("{}:hit\n", 10_001).as_bytes(), filler.len() + 5)
        );
        // With context before it, a line selected past the NUL byte follows a context line,
        // unless it is the first.
        assert_eq!(
            search_whole(&before, b"x\0y\nhit\n", Binary::Notice),
            (Vec::new(), false)
        );
        assert_eq!(
            search_whole(&before, b"x\0hit\n", Binary::Notice),
            (Vec::new(), false)
        );
        assert_eq!(
            search_whole(&before, b"\0hit\n", Binary::Notice),
            (Vec::new(), false)
        );
        assert_eq!(
            search_whole(&before, b"hit x\0\n", Binary::Notice),
            notice(b"", 5)
        );
    }

    /// Searches the file at `path` in a pool of `threads` threads, with output emitted as it is
    /// found.
    fn search_emitting(
        files: &FileSearcher,
        path: &Path,
        binary: Binary,
        threads: usize,
    ) -> (Vec<u8>, usize, bool) {
        let file = std::fs::File::open(path).expect("the temporary file opens");
        let len = file.metadata().expect("the file has metadata").len();
        let source = Source {
            name: b"t",
            reader: &file,
            len: Some(len),
            file: Some(&file),
            binary,
            piece_len: 64 * 1024,
            parallel: true,
            live: false,
        };
        let (mut emitted, mut writes) = (Vec::new(), 0);
        let mut emit = |bytes: &[u8]| {
            writes += usize::from(!bytes.is_empty());
            emitted.extend_from_slice(bytes);
            Ok(())
        };
        let mut held = Vec::new();
        let success = on_threads(threads, || {
            assert_eq!(source.reads_in_parallel(), threads > 1);
            files.search_reader(source, &mut held, Some(&mut emit))
        })
        .expect("the file reads");
        assert!(held.is_empty(), "emitted searches hold no output");
        (emitted, writes, success)
    }

    #[test]
    fn output_before_a_late_nul_byte_streams_as_it_is_found() {
        let searcher =
            Searcher::new(["hit"], SearchConfig::default()).expect("searcher should compile");
        let files = file_searcher(&searcher, (Mode::Lines, SELECTION), (0, 0), PRINTER);
        let lines = b"hit and some filler text\n".repeat(40_000);
        let binary_file = temporary_file(&[&lines[..], b"\0\n"].concat());
        let (mut expected, _) = search_whole(&files, &lines, Binary::Search);
        PRINTER.binary_match(&mut expected, b"t", lines.len());

        for threads in [1, 3] {
            let (emitted, writes, success) =
                search_emitting(&files, binary_file.path(), Binary::Notice, threads);

            assert_eq!((&emitted, success), (&expected, true));
            assert!(writes > 1, "output was written as it was found");
        }
    }

    #[test]
    fn only_matching_prints_each_match() {
        assert_eq!(
            run(Mode::OnlyMatching, SELECTION, (0, 0)).0,
            "1:hit\n4:hit\n8:hit\n9:hit\n"
        );
    }

    #[test]
    fn only_matching_prints_context_and_inverted_lines_as_ripgrep_does() {
        let inverted = Selection {
            invert: true,
            ..SELECTION
        };

        assert_eq!(
            run(Mode::OnlyMatching, SELECTION, (0, 1)).0,
            "1:hit\n2-two\n--\n4:hit\n5-five\n--\n8:hit\n9:hit\n"
        );
        assert_eq!(
            run(Mode::OnlyMatching, inverted, (0, 0)).0,
            "2:two\n3:three\n5:five\n6:six\n7:seven\n"
        );
    }

    #[test]
    fn lines_past_the_cap_print_as_selected_within_the_context_owed() {
        let capped = Selection {
            max_count: Some(1),
            ..SELECTION
        };
        let dense = b"hit 1\nx\nhit 2\nhit 3\nhit 4\n";
        let searcher =
            Searcher::new(["hit"], SearchConfig::default()).expect("searcher should compile");
        let files = file_searcher(&searcher, (Mode::Lines, capped), (0, 3), PRINTER);

        assert_eq!(
            search_whole(&files, dense, Binary::Search),
            (b"1:hit 1\n2-x\n3:hit 2\n4:hit 3\n".to_vec(), true)
        );
        assert_eq!(
            search_in_pieces(&files, dense, Binary::Search, 1),
            search_whole(&files, dense, Binary::Search)
        );
    }
}
