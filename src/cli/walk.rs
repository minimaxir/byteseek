//! Searching stdin, named files, and directories, and printing each file's output whole:
//! named inputs in command-line order, then the files found in directories in `--sort` order.

use std::fs::{File, Metadata};
use std::io::{self, IsTerminal, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::SystemTime;
use std::{env, mem, thread};

use anyhow::{Context, Result};
use ignore::overrides::OverrideBuilder;
use ignore::types::TypesBuilder;
use ignore::{DirEntry, WalkBuilder, WalkState};
use memchr::memchr_iter;

use crate::StructuredMode;
use crate::cli::args::{Args, DetailArgs, Mode, SortBy};
use crate::cli::changed::{History, LastChange};
use crate::cli::decode::{Decoding, Decompressed};
use crate::cli::index::{Index, Needles};
use crate::cli::inputs::{Input, Inputs};
use crate::cli::pieces::{CONCURRENT_PIECE_LEN, PIECE_LEN, ReadAt};
use crate::cli::pretty::Pretty;
use crate::cli::printer::Printer;
use crate::cli::search::{Binary, Emit, FileSearcher, Source, WriteError};

/// The name printed for standard input.
pub const STDIN_NAME: &[u8] = b"<stdin>";
/// Files whose output may wait in the channel while the main thread prints.
const PENDING_FILES: usize = 256;
/// Bytes of listed paths that a thread gathers before they are printed.
const LISTED_LEN: usize = 1 << 13;
/// Length past which a file may be read in parts on several threads.
const LONG_FILE_LEN: u64 = 2 * CONCURRENT_PIECE_LEN as u64;
/// Most threads that list files: more of them contend for directories and list no faster.
const LISTING_THREADS: usize = 4;

/// How a search ended, for the exit status.
#[derive(Debug, Default)]
pub struct Outcome {
    /// Some file counted as a success.
    pub matched: AtomicBool,
    /// Some file or path could not be searched.
    pub errored: AtomicBool,
}

/// Searches inputs and prints their output.
pub struct Walker<'a> {
    files: FileSearcher<'a>,
    args: &'a Args,
    decoding: Decoding,
    implicit_dir: bool,
    outcome: Outcome,
    /// Tells which files in directories can't match, with `--index`.
    index: Option<Index>,
}

/// The file type that selects the files of the structured formats being searched.
const STRUCTURED_TYPE: &str = "structured";

/// A file's output, with the file's path when its last change orders the output or ends a
/// `--pretty` heading.
#[derive(Debug, Default)]
struct FileOutput {
    bytes: Vec<u8>,
    path: Option<PathBuf>,
    /// The output starts with a `--pretty` heading, which shows when the file last changed.
    headed: bool,
}

impl FileOutput {
    /// Ends the heading, the output's first line, with when the file last changed. The path
    /// in the heading is printed as is, so its own line breaks are skipped.
    fn add_last_change(&mut self, pretty: &Pretty<'_>, change: LastChange) {
        let Some(path) = self.path.as_ref().filter(|_| self.headed) else {
            return;
        };
        let breaks_in_path = memchr_iter(b'\n', path.as_os_str().as_encoded_bytes()).count();
        let Some(heading_end) = memchr_iter(b'\n', &self.bytes).nth(breaks_in_path) else {
            return;
        };
        let mut detail = Vec::new();
        pretty.last_change(&mut detail, &self.bytes[..heading_end], change);
        self.bytes.splice(heading_end..heading_end, detail);
    }
}

/// Writes whole files to stdout, separated as ripgrep separates them.
struct Sink<'a, W> {
    out: W,
    /// Output is flushed as it is written, for a terminal or `--line-buffered`.
    live: bool,
    /// Written between files: a blank line in heading mode, or `--` between lines of context.
    file_separator: Vec<u8>,
    wrote_file: bool,
    /// The `--pretty` layout, whose headings show when files last changed.
    pretty: Option<Pretty<'a>>,
    history: History,
}

impl<W: Write> Sink<'_, W> {
    /// Writes `outputs`, dating their `--pretty` headings with one lookup for all of them.
    /// With `newest_first`, the most recently changed file comes first, to the minute that
    /// headings show, then files by path; files whose last change can't be read come last.
    fn files(&mut self, outputs: Vec<FileOutput>, newest_first: bool) -> io::Result<()> {
        let dates_headings = self.pretty.is_some();
        if !newest_first && !dates_headings {
            return outputs
                .iter()
                .try_for_each(|output| self.file(&output.bytes));
        }
        let looked_up: Vec<usize> = outputs
            .iter()
            .enumerate()
            .filter(|(_, output)| {
                output.path.is_some() && (newest_first || (dates_headings && output.headed))
            })
            .map(|(index, _)| index)
            .collect();
        let paths: Vec<&Path> = looked_up
            .iter()
            .filter_map(|&index| outputs[index].path.as_deref())
            .collect();
        let changes = self.history.last_changes(&paths);
        let mut keyed: Vec<(Option<i64>, FileOutput)> =
            outputs.into_iter().map(|output| (None, output)).collect();
        for (index, change) in looked_up.into_iter().zip(changes) {
            let Some(change) = change else {
                continue;
            };
            let (time, output) = &mut keyed[index];
            *time = Some(change.minute());
            if let Some(pretty) = &self.pretty {
                output.add_last_change(pretty, change);
            }
        }
        if newest_first {
            keyed.sort_unstable_by(|(left_time, left), (right_time, right)| {
                right_time
                    .cmp(left_time)
                    .then_with(|| left.path.cmp(&right.path))
            });
        }
        keyed
            .iter()
            .try_for_each(|(_, output)| self.file(&output.bytes))
    }

    fn file(&mut self, output: &[u8]) -> io::Result<()> {
        self.file_part(output, &mut false)
    }

    /// Writes part of a file's output. `started` says whether the file wrote any before, so
    /// the blank line between files comes before its first part.
    fn file_part(&mut self, output: &[u8], started: &mut bool) -> io::Result<()> {
        if output.is_empty() {
            return Ok(());
        }
        if !*started {
            *started = true;
            if self.wrote_file {
                self.out.write_all(&self.file_separator)?;
            }
            self.wrote_file = true;
        }
        self.out.write_all(output)?;
        if self.live { self.out.flush() } else { Ok(()) }
    }

    /// Writes files as they arrive until the walk ends, taking every file already waiting as
    /// one batch when headings are dated. Returning drops `receiver`, which stops the walk on
    /// a write error.
    fn drain(&mut self, receiver: Receiver<FileOutput>) -> io::Result<()> {
        if self.pretty.is_none() {
            return receiver
                .into_iter()
                .try_for_each(|output| self.file(&output.bytes));
        }
        while let Ok(first) = receiver.recv() {
            let mut batch = vec![first];
            batch.extend(receiver.try_iter().take(PENDING_FILES));
            self.files(batch, false)?;
        }
        Ok(())
    }
}

impl<'a> Walker<'a> {
    /// Creates a walker for the inputs `inputs` describes.
    ///
    /// # Errors
    ///
    /// Returns an error if `args` names an encoding that doesn't exist.
    pub fn new(files: FileSearcher<'a>, args: &'a Args, inputs: &Inputs) -> Result<Self> {
        Ok(Self {
            files,
            args,
            decoding: args.decoding()?,
            implicit_dir: inputs.implicit_dir,
            outcome: Outcome::default(),
            index: None,
        })
    }

    /// Opens the index of the files in `directories`, if `--index` is given and the search
    /// prints nothing of files without a match.
    fn open_index(&self, inputs: &Inputs, directories: &[&Path]) -> Option<Index> {
        let files = &self.files;
        let prints_every_file = files.selection.invert
            || files.include_zero
            || files.mode == Mode::FilesWithoutMatch
            || files.report.is_some()
            || (self.args.detail())
                .is_some_and(|detail| detail.json || detail.stats || detail.passthru);
        if !self.args.filter().index || prints_every_file || !self.decoding.reads_plainly() {
            return None;
        }
        let needles = inputs.required_texts(self.args)?;
        Index::open(directories, Needles::new(&needles)?)
            .inspect_err(|error| tracing::warn!("searching without the index: {error}"))
            .ok()
    }

    /// Searches every input in order, printing as files finish.
    ///
    /// # Returns
    ///
    /// Whether a file counted as a success, and whether any input failed.
    ///
    /// # Errors
    ///
    /// Returns an error if stdout cannot be written or the filters are invalid. Failures to
    /// read inputs are logged and recorded in the outcome instead.
    pub fn run(mut self, inputs: &Inputs) -> Result<(bool, bool)> {
        let mut sink = Sink {
            out: io::BufWriter::new(io::stdout()),
            live: self.args.line_buffered() || io::stdout().is_terminal(),
            file_separator: self.file_separator(),
            wrote_file: false,
            pretty: self.files.pretty.filter(|_| self.dates_headings()),
            history: History::default(),
        };
        let directories: Vec<&Path> = (inputs.inputs)
            .iter()
            .filter_map(|input| match input {
                Input::Dir(path) => Some(path.as_path()),
                Input::Stdin | Input::File(_) => None,
            })
            .collect();
        for input in &inputs.inputs {
            if self.done() {
                break;
            }
            // Output a search can't write as it goes, such as `--pretty` output, comes back whole.
            let mut started = false;
            let mut emit = |bytes: &[u8]| sink.file_part(bytes, &mut started);
            let output = match input {
                Input::Stdin => self.stdin(Some(&mut emit))?,
                Input::File(path) => self.named_file(path, Some(&mut emit))?,
                Input::Dir(_) => continue,
            };
            if !started {
                sink.files(vec![output], false)?;
            }
        }
        if !directories.is_empty() && !self.done() {
            self.index = self.open_index(inputs, &directories);
            self.directories(&directories, &mut sink)?;
        }
        sink.out.flush()?;
        if let Some(Err(error)) = self.index.map(Index::save) {
            tracing::warn!("the index was not saved: {error}");
        }
        Ok((
            self.outcome.matched.into_inner(),
            self.outcome.errored.into_inner(),
        ))
    }

    /// What separates files' output, as in ripgrep: a blank line between files of lines or
    /// matches in heading mode, even without paths, else `--` when lines print with context.
    fn file_separator(&self) -> Vec<u8> {
        let (files, printer) = (&self.files, self.files.printer);
        let detail = self.args.detail();
        if !files.prints_lines() || detail.is_some_and(|detail| detail.json) {
            Vec::new()
        } else if printer.heading {
            b"\n".to_vec()
        } else if files.context != (0, 0) && files.pretty.is_none() {
            let text = detail.map_or(Some("--"), DetailArgs::context_break);
            text.map_or_else(Vec::new, |text| format!("{text}\n").into_bytes())
        } else {
            Vec::new()
        }
    }

    /// Whether `--pretty` headings head each file's lines or matches, and show when the file
    /// last changed.
    fn dates_headings(&self) -> bool {
        self.files.pretty.is_some_and(|pretty| pretty.headings)
            && matches!(self.files.mode, Mode::Lines | Mode::OnlyMatching)
    }

    /// Whether `--quiet` has found what it needs.
    fn done(&self) -> bool {
        // Totals cover every file, whichever matched first.
        self.files.mode == Mode::Quiet
            && !self.args.detail().is_some_and(|detail| detail.stats)
            && self.outcome.matched.load(Ordering::Relaxed)
    }

    fn failed(&self) {
        self.outcome.errored.store(true, Ordering::Relaxed);
        if let Some(tally) = self.files.tally {
            tally.failed();
        }
    }

    /// Records how searching an input ended. A failed write ends the whole search, so it is
    /// returned instead.
    fn record(&self, path: &[u8], result: Result<bool>) -> Result<()> {
        match result {
            Ok(true) => self.outcome.matched.store(true, Ordering::Relaxed),
            Ok(false) => {}
            Err(error) if error.is::<WriteError>() => return Err(error),
            Err(error) => {
                let path = String::from_utf8_lossy(path);
                self.args.log_unreadable(format_args!("{path}: {error:#}"));
                self.failed();
            }
        }
        Ok(())
    }

    /// Searches standard input, writing output to `emit` as it is found when given.
    fn stdin(&self, emit: Option<Emit<'_>>) -> Result<FileOutput> {
        let mut output = FileOutput::default();
        let source = Source {
            name: STDIN_NAME,
            reader: self.decoding.reader(io::stdin().lock()),
            len: None,
            file: None,
            binary: self.explicit_binary(),
            piece_len: PIECE_LEN,
            parallel: false,
            live: true,
        };
        let result = self.search_input(source, &mut output, emit);
        self.record(STDIN_NAME, result)?;
        Ok(output)
    }

    /// Searches a file named on the command line, whatever the filters say, writing output to
    /// `emit` as it is found when given.
    fn named_file(&self, path: &Path, emit: Option<Emit<'_>>) -> Result<FileOutput> {
        let name = path.as_os_str().as_encoded_bytes();
        let mut output = FileOutput::default();
        let result = File::open(path)
            .map_err(anyhow::Error::from)
            .and_then(|file| {
                let how = (self.explicit_binary(), PIECE_LEN, true);
                self.search_file((name, path), file, how, &mut output, emit)
            });
        if output.headed {
            output.path = Some(path.to_path_buf());
        }
        self.record(name, result)?;
        Ok(output)
    }

    /// Searches `file`, which prints as `name`, decoding it if its bytes aren't UTF-8 text. NUL
    /// bytes do what `binary` says, and pieces are as [`Source`] describes them.
    fn search_file(
        &self,
        (name, path): (&[u8], &Path),
        file: File,
        (binary, piece_len, parallel): (Binary, usize, bool),
        output: &mut FileOutput,
        emit: Option<Emit<'_>>,
    ) -> Result<bool> {
        let len = regular_len(&file);
        let source = Source {
            name,
            reader: (),
            len: None,
            file: None,
            binary,
            piece_len,
            parallel,
            live: len.is_none(),
        };
        if len.is_some()
            && let Some(decompressor) = self.decoding.decompressor(path)
        {
            let text = Decompressed::new(decompressor, file)?;
            let decompressed = source.reading(self.decoding.reader(text));
            // A failed program is told as it is, not as a failed read.
            return (self.search_input(decompressed, output, emit)).map_err(|error| {
                (error.downcast::<io::Error>()).map_or_else(|error| error, Into::into)
            });
        }
        // Long files are read on several threads, which each see only a part.
        let long = len.is_some_and(|len| len > LONG_FILE_LEN);
        let text = long
            .then(|| self.decoding.read_whole(&file))
            .transpose()?
            .flatten();
        let Some(text) = text else {
            let (mut from_start, mut from_here) = (
                ReadAt {
                    file: &file,
                    offset: 0,
                },
                &file,
            );
            // Elsewhere the file can be read directly, which is faster.
            let reader: &mut (dyn Read + Send) = if long && cfg!(windows) {
                &mut from_start
            } else {
                &mut from_here
            };
            let plain = Source {
                len,
                file: long.then_some(&file),
                ..source.reading(self.decoding.reader(reader))
            };
            return self.search_input(plain, output, emit);
        };
        let decoded = Source {
            len: Some(text.len() as u64),
            ..source.reading(&text[..])
        };
        self.search_input(decoded, output, emit)
    }

    /// What a NUL byte does to an input the user named, as in ripgrep: without `--text`, lines
    /// print up to the first one's line, then a notice if any line matched. Counts and paths
    /// search NUL bytes as they are.
    fn explicit_binary(&self) -> Binary {
        let json = self.args.detail().is_some_and(|detail| detail.json);
        if json && !self.files.selection.text {
            Binary::Convert
        } else if self.files.report.is_none()
            && self.files.prints_lines()
            && !self.files.selection.text
        {
            Binary::Notice
        } else {
            Binary::Search
        }
    }

    /// What a NUL byte does to a file found by walking a directory, as in ripgrep: the search
    /// stops at its line unless `--text` or `--binary` is given.
    fn walked_binary(&self) -> Binary {
        let selection = self.files.selection;
        if selection.text || selection.binary {
            self.explicit_binary()
        } else {
            Binary::Quit
        }
    }

    /// Searches an input a piece of whole lines at a time when its output allows it, else
    /// whole. Output goes to `emit` as it is found when both it and the search allow it.
    fn search_input<R: Read>(
        &self,
        mut source: Source<'_, R>,
        output: &mut FileOutput,
        emit: Option<Emit<'_>>,
    ) -> Result<bool> {
        if let Some(report) = self.files.report {
            let mut bytes = read_whole(source.reader, source.len, Vec::new())?;
            return (self.files).search_for_report(report, source.name, &mut bytes, source.binary);
        }
        let streams = self.files.streams();
        if self.files.presence_by_stream()
            && !source.binary.stops()
            && !(streams && source.reads_in_parallel())
        {
            return self
                .files
                .presence_stream(source.name, source.reader, &mut output.bytes);
        }
        if !source.binary.stops()
            && self.files.counts_by_stream()
            && !(streams && source.reads_in_parallel())
        {
            return (self.files).count_stream(source.name, source.reader, &mut output.bytes);
        }
        if streams {
            return self.files.search_reader(source, &mut output.bytes, emit);
        }
        let mut bytes = Vec::new();
        if let Some(matched) =
            (self.files).search_json_lines(&mut source, &mut bytes, &mut output.bytes, emit)?
        {
            return Ok(matched);
        }
        let Source {
            name,
            reader,
            len,
            binary,
            ..
        } = source;
        let mut bytes = read_whole(reader, len, bytes)?;
        let (matched, headed) = (self.files).search(name, &mut bytes, binary, &mut output.bytes)?;
        output.headed = self.dates_headings() && headed;
        Ok(matched)
    }

    /// Whether the index tells that a file can't match, which counts as searching it.
    fn is_ruled_out(&self, entry: &DirEntry) -> bool {
        // Only asked for with an index, as it takes a system call for each file.
        let with_metadata = |index| Some((index, entry.metadata().ok()?));
        let Some((index, metadata)) = self.index.as_ref().and_then(with_metadata) else {
            return false;
        };
        let tally = self.files.tally;
        // Of a file with a NUL byte, totals only count what comes before it.
        let ruled_out = index.rules_out(entry.path(), &metadata, tally.is_some());
        if let Some(tally) = tally.filter(|_| ruled_out) {
            tally.searched(metadata.len() as usize);
        }
        ruled_out
    }

    /// Searches a file found by walking a directory, in pieces of at most `piece_len` bytes,
    /// on every thread when `parallel`, writing output to `emit` as it is found when given.
    fn walked_file(
        &self,
        entry: Result<DirEntry, ignore::Error>,
        emit: Option<Emit<'_>>,
        (piece_len, parallel): (usize, bool),
    ) -> Result<FileOutput> {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                self.args.log_unreadable(error);
                self.failed();
                return Ok(FileOutput::default());
            }
        };
        if !entry
            .file_type()
            .is_some_and(|file_type| file_type.is_file())
        {
            return Ok(FileOutput::default());
        }
        let path = entry.path();
        if self.is_ruled_out(&entry) {
            return Ok(FileOutput::default());
        }
        let shown = walked_path(path, self.implicit_dir);
        let name = shown.as_os_str().as_encoded_bytes();
        let mut output = FileOutput::default();
        let result = File::open(path)
            .map_err(anyhow::Error::from)
            .and_then(|file| {
                let how = (self.walked_binary(), piece_len, parallel);
                self.search_file((name, path), file, how, &mut output, emit)
            });
        let ordered = self.args.sort() == SortBy::Recent && !output.bytes.is_empty();
        if output.headed || ordered {
            output.path = Some(shown.to_path_buf());
        }
        self.record(name, result)?;
        Ok(output)
    }

    /// The formats structured search parses: the one `--parse` names, or all of them when
    /// each file's extension names its own. Empty for text search.
    fn structured_formats(&self) -> &'static [StructuredMode] {
        match self.args.structured_mode() {
            Some(StructuredMode::Json) => &[StructuredMode::Json],
            Some(StructuredMode::Yaml) => &[StructuredMode::Yaml],
            Some(StructuredMode::Toml) => &[StructuredMode::Toml],
            None if self.files.formats.is_some() => &[
                StructuredMode::Json,
                StructuredMode::Yaml,
                StructuredMode::Toml,
            ],
            None => &[],
        }
    }

    /// Walks directories with ripgrep's filters: hidden files and ignore files are skipped
    /// unless asked otherwise, and `-g` and `-t` select files.
    fn directories<W: Write + Send>(&self, roots: &[&Path], sink: &mut Sink<'_, W>) -> Result<()> {
        let mut builder = builder(self.args, roots, self.structured_formats())?;
        let rules_out_most = (self.index.as_ref()).is_some_and(Index::rules_out_most);
        if rules_out_most && self.args.threads().is_none() {
            builder.threads(rayon::current_num_threads().min(LISTING_THREADS));
        }

        let sort = self.args.sort();
        let sequential = is_sequential(self.args);
        // Files searched one at a time each have every thread for their pieces.
        let alone = (PIECE_LEN, true);
        if sequential && sort != SortBy::Recent && sink.pretty.is_none() {
            for entry in ordered(&builder, self.args) {
                let mut started = false;
                let mut emit = |bytes: &[u8]| sink.file_part(bytes, &mut started);
                let output = self.walked_file(entry, Some(&mut emit), alone)?;
                sink.file_part(&output.bytes, &mut started)?;
                if self.done() {
                    break;
                }
            }
            return Ok(());
        }
        // Files print on this thread while the walk goes on, so a batch of finished files
        // can be dated together, in walk order when the walk is sequential. Ordering by last
        // change needs every file first, so all of them are dated and ordered at once.
        let (sender, receiver) = mpsc::sync_channel::<FileOutput>(PENDING_FILES);
        // Whether to stop walking after `output`: a closed channel means printing failed. Held
        // output is never written here, so searching a file can't fail to write.
        let stops = move |sender: &mpsc::SyncSender<FileOutput>, output: Result<FileOutput>| {
            output.map_or(true, |output| {
                (!output.bytes.is_empty() && sender.send(output).is_err()) || self.done()
            })
        };
        thread::scope(|scope| {
            scope.spawn(move || {
                if sequential {
                    for entry in ordered(&builder, self.args) {
                        if stops(&sender, self.walked_file(entry, None, alone)) {
                            break;
                        }
                    }
                    return;
                }
                builder.build_parallel().run(|| {
                    let sender = sender.clone();
                    Box::new(move |entry| {
                        let output = self.walked_file(entry, None, (CONCURRENT_PIECE_LEN, false));
                        if stops(&sender, output) {
                            WalkState::Quit
                        } else {
                            WalkState::Continue
                        }
                    })
                });
            });
            let printed = match sort {
                SortBy::Recent => sink.files(receiver.into_iter().collect(), true),
                SortBy::Path
                | SortBy::Modified
                | SortBy::Accessed
                | SortBy::Created
                | SortBy::None => sink.drain(receiver),
            };
            printed.map_err(anyhow::Error::from)
        })
    }
}

/// The path to print for a file found at `path`: without the `./` of a directory that is only
/// implied.
pub fn walked_path(path: &Path, implicit_dir: bool) -> &Path {
    if implicit_dir {
        path.strip_prefix("./").unwrap_or(path)
    } else {
        path
    }
}

/// Whether files are found and searched one at a time, for their order or for want of threads.
pub fn is_sequential(args: &Args) -> bool {
    !matches!(args.sort(), SortBy::Recent | SortBy::None)
        || args.threads().is_some_and(|threads| threads.get() == 1)
}

/// The entries of a sequential walk in `sort` order. Orders by time need every entry first.
pub fn ordered(
    builder: &WalkBuilder,
    args: &Args,
) -> Box<dyn Iterator<Item = Result<DirEntry, ignore::Error>>> {
    let time: fn(&Metadata) -> io::Result<SystemTime> = match args.sort() {
        SortBy::Modified => Metadata::modified,
        SortBy::Accessed => Metadata::accessed,
        SortBy::Created => Metadata::created,
        SortBy::Path | SortBy::Recent | SortBy::None => return Box::new(builder.build()),
    };
    let mut entries: Vec<_> = (builder.build())
        .map(|entry| {
            let time = (entry.as_ref().ok())
                .and_then(|entry| entry.metadata().ok())
                .and_then(|metadata| time(&metadata).ok());
            (time, entry)
        })
        .collect();
    entries.sort_by_key(|&(time, _)| time);
    if args.reverses_sort() {
        entries.reverse();
    }
    Box::new(entries.into_iter().map(|(_, entry)| entry))
}

/// Paths listed by one thread, sent to be printed as they fill up and when the thread ends.
struct Listed {
    paths: Vec<u8>,
    sender: mpsc::Sender<Vec<u8>>,
}

impl Listed {
    /// Sends the paths, and returns whether they can still be printed.
    fn send(&mut self) -> bool {
        self.sender.send(mem::take(&mut self.paths)).is_ok()
    }
}

impl Drop for Listed {
    fn drop(&mut self) {
        self.send();
    }
}

/// Prints the files that a search of `inputs` would read, in `--sort` order or else as they are
/// found.
///
/// # Returns
///
/// Whether there were any, and whether some directory could not be read.
///
/// # Errors
///
/// Returns an error if stdout cannot be written or the filters are invalid.
pub fn list_files(args: &Args, inputs: &Inputs) -> Result<(bool, bool)> {
    let printing = args.printing();
    let printer = Printer {
        with_filename: true,
        heading: false,
        line_number: false,
        column: false,
        null: printing.null,
        color: printing.color,
    };
    let quiet = printing.mode == Mode::Quiet;
    let Outcome {
        matched: found,
        errored,
    } = Outcome::default();
    let mut out = io::BufWriter::new(io::stdout().lock());
    let list = |path: &Path, paths: &mut Vec<u8>| {
        found.store(true, Ordering::Relaxed);
        if !quiet {
            printer.path(paths, path.as_os_str().as_encoded_bytes());
        }
    };
    let mut paths = Vec::new();
    let mut roots = Vec::new();
    for input in &inputs.inputs {
        match input {
            Input::Stdin => {}
            Input::File(path) if path.exists() => list(path, &mut paths),
            Input::File(path) => {
                errored.store(true, Ordering::Relaxed);
                args.log_unreadable(format_args!("{}: No such file", path.display()));
            }
            Input::Dir(path) => roots.push(path.as_path()),
        }
    }
    out.write_all(&paths)?;
    let list_entry = |entry: Result<DirEntry, ignore::Error>, paths: &mut Vec<u8>| match entry {
        Ok(entry) if entry.file_type().is_some_and(|kind| kind.is_file()) => {
            list(walked_path(entry.path(), inputs.implicit_dir), paths);
        }
        Ok(_) => {}
        Err(error) => {
            errored.store(true, Ordering::Relaxed);
            args.log_unreadable(error);
        }
    };
    if roots.is_empty() {
        // Only files were named.
    } else if is_sequential(args) || args.sort() != SortBy::None {
        for entry in ordered(&builder(args, &roots, &[])?, args) {
            paths.clear();
            list_entry(entry, &mut paths);
            out.write_all(&paths)?;
        }
    } else {
        let mut builder = builder(args, &roots, &[])?;
        if args.threads().is_none() {
            builder.threads(rayon::current_num_threads().min(LISTING_THREADS));
        }
        let (sender, receiver) = mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(move || {
                builder.build_parallel().run(|| {
                    let mut listed = Listed {
                        paths: Vec::with_capacity(LISTED_LEN),
                        sender: sender.clone(),
                    };
                    Box::new(move |entry| {
                        list_entry(entry, &mut listed.paths);
                        if listed.paths.len() >= LISTED_LEN && !listed.send() {
                            WalkState::Quit
                        } else {
                            WalkState::Continue
                        }
                    })
                });
            });
            // Returning drops `receiver`, which stops the walk on a write error.
            (receiver.into_iter()).try_for_each(|paths| out.write_all(&paths))
        })?;
    }
    out.flush()?;
    Ok((found.into_inner(), errored.into_inner()))
}

/// Prints the file types `-t` and `-T` know, each with its globs.
///
/// # Errors
///
/// Returns an error if stdout cannot be written or a type given is invalid.
pub fn list_types(args: &Args) -> Result<()> {
    let mut out = io::stdout().lock();
    for definition in types(args)?.definitions() {
        writeln!(
            out,
            "{}: {}",
            definition.name(),
            definition.globs().join(", ")
        )?;
    }
    Ok(())
}

/// The file types known, with those the flags add and without those they clear.
fn types(args: &Args) -> Result<TypesBuilder> {
    let mut types = TypesBuilder::new();
    types.add_defaults();
    for name in &args.filter().type_clear {
        types.clear(name);
    }
    for definition in &args.filter().type_add {
        (types.add_def(definition))
            .with_context(|| format!("invalid --type-add `{definition}`"))?;
    }
    Ok(types)
}

/// A walk of `roots` with ripgrep's filters: hidden files and ignore files are skipped unless
/// asked otherwise, and `-g` and `-t` select files. Of `formats`, if any, only files of those
/// are found unless `-g` or `-t` choose others.
///
/// # Errors
///
/// Returns an error if a glob, file type, or ignore file is invalid.
pub fn builder(args: &Args, roots: &[&Path], formats: &[StructuredMode]) -> Result<WalkBuilder> {
    let mut builder = WalkBuilder::new(roots[0]);
    for root in &roots[1..] {
        builder.add(root);
    }
    let respect = args.respect_ignore_files();
    let filter = args.filter();
    let (respect_dot, respect_git) = (
        respect && !filter.no_ignore_dot,
        respect && !filter.no_ignore_vcs,
    );
    builder
        .hidden(!args.hidden())
        .ignore(respect_dot)
        .git_ignore(respect_git)
        .git_global(respect_git && !filter.no_ignore_global)
        .git_exclude(respect_git && !filter.no_ignore_exclude)
        .parents(respect && !filter.no_ignore_parent)
        .require_git(!filter.no_require_git)
        .ignore_case_insensitive(filter.ignore_file_case_insensitive)
        .max_filesize(filter.max_filesize)
        .same_file_system(filter.one_file_system)
        .follow_links(args.follow())
        .max_depth(args.max_depth())
        .threads(args.threads().map_or(0, |threads| threads.get()));
    if respect_dot {
        builder.add_custom_ignore_filename(".rgignore");
    }
    if respect && !filter.no_ignore_files {
        for path in &filter.ignore_file {
            if let Some(error) = builder.add_ignore(path) {
                args.log_unreadable(error);
            }
        }
    }
    if is_sequential(args) && matches!(args.sort(), SortBy::Path) && args.reverses_sort() {
        builder.sort_by_file_path(|left, right| right.cmp(left));
    } else if is_sequential(args) {
        builder.sort_by_file_path(Path::cmp);
    }
    let (selected, negated) = args.file_types();
    let chooses_files = !selected.is_empty() || !negated.is_empty();
    // Structured search walks only files of its formats, unless -t or -g choose files.
    let chooses_globs = [args.globs(), &filter.glob_not, &filter.iglob]
        .iter()
        .any(|globs| !globs.is_empty());
    let formats = if chooses_files || chooses_globs {
        &[][..]
    } else {
        formats
    };
    if chooses_files || !formats.is_empty() {
        let mut types = types(args)?;
        for name in selected {
            types.select(name);
        }
        for name in negated {
            types.negate(name);
        }
        for &mode in formats {
            for glob in mode.globs() {
                types.add(STRUCTURED_TYPE, glob)?;
            }
        }
        if !formats.is_empty() {
            types.select(STRUCTURED_TYPE);
        }
        builder.types(types.build().context("invalid file type")?);
    }
    if chooses_globs {
        let mut overrides = OverrideBuilder::new(env::current_dir()?);
        overrides.case_insensitive(filter.glob_case_insensitive)?;
        let excluded = filter.glob_not.iter().map(|glob| format!("!{glob}"));
        for glob in args.globs().iter().cloned().chain(excluded) {
            (overrides.add(&glob)).with_context(|| format!("invalid glob `{glob}`"))?;
        }
        overrides.case_insensitive(true)?;
        for glob in &filter.iglob {
            (overrides.add(glob)).with_context(|| format!("invalid glob `{glob}`"))?;
        }
        builder.overrides(overrides.build()?);
    }
    Ok(builder)
}

/// Reads all of `reader`, whose length is `len` when known, after the `bytes` already read.
fn read_whole(mut reader: impl Read, len: Option<u64>, mut bytes: Vec<u8>) -> io::Result<Vec<u8>> {
    bytes.reserve_exact(len.map_or(0, |len| usize::try_from(len).unwrap_or(0)));
    reader.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// The length of `file` if it is a regular file, whose length is its content's, and is read
/// from its start. One that another process passes on, such as `/dev/stdin`, may not be; only
/// long files are read in parts, so only for them it matters.
fn regular_len(mut file: &File) -> Option<u64> {
    let metadata = file.metadata().ok().filter(Metadata::is_file)?;
    let is_long = metadata.len() > LONG_FILE_LEN;
    (!is_long || file.stream_position().ok()? == 0).then_some(metadata.len())
}

#[cfg(test)]
mod tests {
    use jiff::Timestamp;

    use super::*;
    use crate::cli::style::Theme;

    #[test]
    fn the_separator_goes_between_files_that_wrote_output() {
        let mut sink = Sink {
            out: Vec::new(),
            live: false,
            file_separator: b"--\n".to_vec(),
            wrote_file: false,
            pretty: None,
            history: History::default(),
        };

        for output in [&b"a\n"[..], b"", b"b\n", b"c\n"] {
            sink.file(output).expect("writes to memory succeed");
        }

        assert_eq!(sink.out, b"a\n--\nb\n--\nc\n");
    }

    #[test]
    fn last_changes_end_the_heading_past_line_breaks_in_its_path() {
        let pretty = Pretty {
            theme: &Theme::default(),
            width: None,
            several: true,
            numbers: true,
            columns: false,
            headings: true,
            values: None,
            limit: crate::cli::pretty::Limit::Rows,
            trim: false,
        };
        let change = LastChange::Committed(Timestamp::UNIX_EPOCH);
        let mut detail = Vec::new();
        pretty.last_change(&mut detail, b"", change);
        let detail = String::from_utf8(detail).expect("the detail is UTF-8");
        let dated = |path: &str| {
            let mut output = FileOutput {
                bytes: format!("{path}  1 line\n1 x\n").into_bytes(),
                path: Some(PathBuf::from(path)),
                headed: true,
            };
            output.add_last_change(&pretty, change);
            String::from_utf8(output.bytes).expect("the output is UTF-8")
        };

        assert_eq!(dated("a.rs"), format!("a.rs  1 line{detail}\n1 x\n"));
        assert_eq!(dated("a\nb.rs"), format!("a\nb.rs  1 line{detail}\n1 x\n"));
    }
}
