//! When files last changed: their last commit when git tracks them, or else their
//! modification time. Results are ordered by it, and `--pretty` headings show it.
//!
//! A file's last commit is the one `git log -1 -- file` names. A few files get a `git log`
//! each. As every one of those walks the history again, many files share one walk instead:
//! [`Reader`] compares commits with their parents on every thread, and [`Lineage`] follows
//! all files through them at once.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};
use std::{env, fs, thread};

use bstr::ByteSlice;
use hashbrown::{HashMap, HashSet};

use jiff::Timestamp;
use jiff::tz::TimeZone;
use rayon::prelude::*;

/// When a file last changed, and how that was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LastChange {
    /// The time of the last commit that touched the file.
    Committed(Timestamp),
    /// The time of the oldest commit read that led to the file, none of which touched it: its
    /// last commit is further back than histories are read.
    CommittedBefore(Timestamp),
    /// The file's modification time, for a file outside git or never committed.
    Modified(Timestamp),
}

/// The local time zone, which headings show times in.
static LOCAL: LazyLock<TimeZone> = LazyLock::new(TimeZone::system);
/// Most files of a repository looked up with a `git log` each.
const MOST_ALONE: usize = 16;
/// How long those may take before the history is read for all files as well.
const PATIENCE: Duration = Duration::from_millis(50);
/// Most files of a repository looked up by naming them all to one `git log`.
const MOST_NAMED: usize = 256;
/// Most bytes of packs in a repository whose whole history one `git log` lists as fast as a
/// file's, and most commits it lists in case there are many outside packs.
const SHORT_HISTORY_LEN: u64 = 1 << 20;
const SHORT_HISTORY_COMMITS: usize = 512;
/// Commits that one `git diff-tree` compares with their parents, enough to outweigh starting it.
const BATCH_COMMITS: usize = 1024;
/// Most commits read of a repository, which bounds the time that huge histories take.
const MOST_COMMITS: usize = 1 << 18;
/// Comes before the files of each comparison in `git` output; no path in a tree has this name.
const COMPARISON_MARK: &str = "/";

impl LastChange {
    /// When the change happened.
    pub fn time(self) -> Timestamp {
        match self {
            Self::Committed(time) | Self::CommittedBefore(time) | Self::Modified(time) => time,
        }
    }

    /// The minute of the change since the Unix epoch, the precision headings show, so files
    /// that show the same time can be ordered another way.
    pub fn minute(self) -> i64 {
        self.time().as_second().div_euclid(60)
    }

    /// Describes the change in `zone` to the minute, such as `committed 2026-03-18 14:02`.
    pub fn describe(self, zone: &TimeZone) -> String {
        let verb = match self {
            Self::Committed(_) => "committed",
            Self::CommittedBefore(_) => "committed before",
            Self::Modified(_) => "modified",
        };
        let local = zone.to_datetime(self.time());
        // Written from fields: a format string would link jiff's whole formatter.
        format!(
            "{verb} {:04}-{:02}-{:02} {:02}:{:02}",
            local.year(),
            local.month(),
            local.day(),
            local.hour(),
            local.minute()
        )
    }

    /// Describes the change in the local time zone.
    pub fn describe_local(self) -> String {
        self.describe(&LOCAL)
    }
}

/// A file to find in a repository's history: its index among the paths asked about, and its
/// path relative to the repository root as `git` prints it.
type TrackedFile = (usize, Vec<u8>);

/// Finds when files last changed, reading the history of each repository at most once.
#[derive(Debug, Default)]
pub struct History {
    /// Repositories by their root.
    repositories: HashMap<PathBuf, Repository>,
}

impl History {
    /// Finds when each file in `paths` last changed.
    ///
    /// # Returns
    ///
    /// For each path in order: its last commit when its repository's `HEAD` has it, else its
    /// modification time, or `None` when neither can be read.
    pub fn last_changes(&mut self, paths: &[&Path]) -> Vec<Option<LastChange>> {
        let mut changes = vec![None; paths.len()];
        for (root, files) in group_by_repository(paths) {
            let repository =
                (self.repositories.entry(root)).or_insert_with_key(|root| Repository::new(root));
            repository.date(&files);
            for (index, name) in &files {
                changes[*index] = repository.last_change(name);
            }
        }
        changes
            .par_iter_mut()
            .zip(paths)
            .filter(|(change, _)| change.is_none())
            .for_each(|(change, path)| {
                *change = fs::metadata(path)
                    .and_then(|metadata| metadata.modified())
                    .ok()
                    .and_then(|modified| Timestamp::try_from(modified).ok())
                    .map(LastChange::Modified);
            });
        changes
    }
}

/// A repository and what is known of when its files last changed.
#[derive(Debug)]
struct Repository {
    root: PathBuf,
    /// The last commits of files looked up by name; `None` for a file that `HEAD` lacks.
    named: HashMap<Vec<u8>, Option<LastChange>>,
    /// The history that files share, once it is needed; `None` inside if `git` can't read it.
    shared: Option<Option<SharedHistory>>,
}

impl Repository {
    fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            named: HashMap::new(),
            shared: None,
        }
    }

    /// Reads as much history as it takes to date `files`.
    fn date(&mut self, files: &[TrackedFile]) {
        let mut lookups = None;
        if self.shared.is_none() {
            let asked = self.named.len() + files.len();
            if files.len() > 1 && asked <= MOST_NAMED && has_short_history(&self.root) {
                self.date_by_short_history(files);
            } else if asked <= MOST_ALONE {
                (lookups.insert(Lookups::start(&self.root, files)))
                    .wait(&mut self.named, files.len());
            } else if asked <= MOST_NAMED && self.root.join(".git/shallow").exists() {
                self.date_by_only_commit(files);
            }
            if files.iter().all(|(_, name)| self.named.contains_key(name)) {
                return;
            }
        }
        let shared = self
            .shared
            .get_or_insert_with(|| SharedHistory::open(&self.root, MOST_COMMITS));
        let Some(shared) = shared else {
            return;
        };
        while !files
            .iter()
            .all(|(_, name)| self.named.contains_key(name) || shared.is_dated(name))
            && shared.read_batch()
        {
            self.named.extend(
                lookups
                    .iter()
                    .flat_map(|lookups| lookups.answers.try_iter()),
            );
        }
    }

    /// Dates `files` with one `git` process that lists all commits, if they aren't too many.
    fn date_by_short_history(&mut self, files: &[TrackedFile]) {
        let Ok(output) = log(&self.root)
            // Lists what differs from each parent, instead of from all of them.
            .args(["-m", "--name-status", "--format=/%ct %T %H %P"])
            .arg(format!("--max-count={SHORT_HISTORY_COMMITS}"))
            .output()
        else {
            return;
        };
        // Overlapping paths find a file more than once.
        let mut numbers = FileNumbers::new();
        for (_, name) in files {
            let number = numbers.len();
            numbers.entry(name.clone()).or_insert(number);
        }
        let mut history = ShortHistory::read(&output.stdout, &numbers);
        self.named
            .extend(numbers.into_iter().filter_map(|(name, file)| {
                let change = history.last_change(file)?;
                Some((name, change))
            }));
    }

    /// Dates `files` with one `git` process if `HEAD` has no parents, as in most shallow
    /// clones: every file then changed in it.
    fn date_by_only_commit(&mut self, files: &[TrackedFile]) {
        let Ok(output) = log(&self.root)
            .args(["--no-walk", "--name-only", "--format=%ct %P", "HEAD", "--"])
            .args(files.iter().map(|(_, name)| name.to_os_str_lossy()))
            .output()
        else {
            return;
        };
        let mut fields = output.stdout.split(|&byte| byte == 0);
        let Some(seconds) = fields.next().and_then(|field| field.strip_suffix(b" ")) else {
            return;
        };
        let change = parse_number(seconds).and_then(committed);
        self.named
            .extend(files.iter().map(|(_, name)| (name.clone(), None)));
        for (index, name) in fields.enumerate() {
            let name = file_name(name, index == 0);
            if let Some(known) = self.named.get_mut(name) {
                *known = change;
            }
        }
    }

    /// When the file `name` last changed, if it is in `HEAD`.
    fn last_change(&mut self, name: &[u8]) -> Option<LastChange> {
        match self.named.get(name) {
            Some(change) => *change,
            None => self.shared.as_mut()?.as_mut()?.last_change(name),
        }
    }
}

/// Whether the repository at `root` has few objects, going by its packs. A wrong guess costs
/// time only.
fn has_short_history(root: &Path) -> bool {
    fs::read_dir(root.join(".git/objects/pack")).is_ok_and(|packs| {
        let lens = packs.map(|pack| Some(pack.ok()?.metadata().ok()?.len()));
        lens.sum::<Option<u64>>()
            .is_some_and(|len| len <= SHORT_HISTORY_LEN)
    })
}

/// A commit in a [`ShortHistory`] log, with the files that differ from each parent. Parents
/// from which none do are left out, unless that leaves none.
#[derive(Debug)]
struct LoggedCommit<'a> {
    seconds: i64,
    tree: &'a [u8],
    id: CommitId,
    parents: Vec<CommitId>,
    differing: Vec<Vec<usize>>,
}

/// A history that is listed whole.
#[derive(Debug)]
struct ShortHistory {
    /// Follows the files, with the position of each commit in place of its time.
    lineage: Lineage,
    seconds: Vec<i64>,
    /// The commits, by position, and the files that they added or changed but didn't delete.
    written: HashSet<(usize, usize)>,
}

impl ShortHistory {
    /// Reads `log`: for each parent of each commit a slash, the time and the ids of the tree,
    /// the commit and its parents, then the status and the name of each file that differs.
    fn read(log: &[u8], files: &FileNumbers) -> Self {
        let mut logged: Vec<LoggedCommit<'_>> = Vec::new();
        let mut written = HashSet::new();
        let mut fields = log.split(|&byte| byte == 0);
        while let Some(field) = fields.next() {
            if let Some(header) = field.strip_prefix(b"/") {
                let Some(commit) = LoggedCommit::parse(header) else {
                    break;
                };
                match logged.last_mut() {
                    Some(last) if last.id == commit.id => last.differing.push(Vec::new()),
                    _ => logged.push(commit),
                }
            } else if let Some(&file) = fields.next().and_then(|name| files.get(name)) {
                let position = logged.len().saturating_sub(1);
                if let Some(differing) =
                    (logged.last_mut()).and_then(|commit| commit.differing.last_mut())
                {
                    differing.push(file);
                }
                if !field.trim_ascii_start().starts_with(b"D") {
                    written.insert((position, file));
                }
            }
        }
        let trees: HashMap<CommitId, &[u8]> = (logged.iter())
            .map(|commit| (commit.id, commit.tree))
            .collect();
        let seconds = logged.iter().map(|commit| commit.seconds).collect();
        let mut lineage = Lineage::new(files.len());
        lineage.extend(
            (0..)
                .zip(logged)
                .map(|(position, commit)| commit.compared(position, &trees))
                .collect(),
        );
        Self {
            lineage,
            seconds,
            written,
        }
    }

    /// The last change of `file`: `Some(None)` if `HEAD` lacks it, and `None` if it is further
    /// back than the log goes.
    fn last_change(&mut self, file: usize) -> Option<Option<LastChange>> {
        let Trail::Changed(position) = self.lineage.trail(file) else {
            return None;
        };
        let position = usize::try_from(position).ok()?;
        let is_written = self.written.contains(&(position, file));
        Some(
            is_written
                .then(|| committed(self.seconds[position]))
                .flatten(),
        )
    }
}

impl<'a> LoggedCommit<'a> {
    fn parse(header: &'a [u8]) -> Option<Self> {
        let mut words = header
            .split(|&byte| byte == b' ')
            .filter(|word| !word.is_empty());
        Some(Self {
            seconds: parse_number(words.next()?)?,
            tree: words.next()?,
            id: parse_id(words.next()?)?,
            parents: words.map(parse_id).collect::<Option<_>>()?,
            differing: vec![Vec::new()],
        })
    }

    /// The commit for a [`Lineage`], at `position` instead of its time. `trees` has the tree of
    /// each logged commit: a merge has nothing listed for the parents whose tree is its own.
    fn compared(self, position: i64, trees: &HashMap<CommitId, &[u8]>) -> Commit {
        let is_merge = self.parents.len() > 1;
        let mut listed = self.differing.into_iter();
        let mut from_all: Option<Vec<usize>> = None;
        let parents = (self.parents.into_iter())
            .map(|parent| {
                let differing = match trees.get(&parent) {
                    Some(&tree) if is_merge && tree == self.tree => Vec::new(),
                    None if is_merge => return (parent, None),
                    _ => listed.next().unwrap_or_default(),
                };
                let from_all = match &mut from_all {
                    Some(from_all) => {
                        from_all.retain(|file| differing.contains(file));
                        from_all
                    }
                    None => from_all.insert(differing),
                };
                (parent, Some(from_all.clone()))
            })
            .collect();
        Commit {
            id: self.id,
            seconds: position,
            parents,
        }
    }
}

/// One `git log` for each of a few files, killed when dropped.
#[derive(Debug)]
struct Lookups {
    processes: Vec<Child>,
    /// Files and their last commits, as the processes find them.
    answers: Receiver<(Vec<u8>, Option<LastChange>)>,
}

impl Lookups {
    fn start(root: &Path, files: &[TrackedFile]) -> Self {
        let (sender, answers) = mpsc::channel();
        let processes = files
            .par_iter()
            .filter_map(|(_, name)| {
                let mut process = log(root)
                    // The status tells whether the commit deleted the file.
                    .args(["-1", "--name-status", "--format=%ct", "--"])
                    .arg(name.to_os_str_lossy())
                    .stdout(Stdio::piped())
                    .spawn()
                    .ok()?;
                let mut stdout = process.stdout.take()?;
                let (sender, name) = (sender.clone(), name.clone());
                thread::spawn(move || {
                    let mut log = Vec::new();
                    let read = stdout.read_to_end(&mut log);
                    // Nobody listens any more once all files are dated.
                    let _ = read.map(|_| sender.send((name, logged_change(&log))));
                });
                Some(process)
            })
            .collect();
        Self { processes, answers }
    }

    /// Adds the answers to `named` until all `expected` ones or [`PATIENCE`] ran out.
    fn wait(&self, named: &mut HashMap<Vec<u8>, Option<LastChange>>, expected: usize) {
        let deadline = Instant::now() + PATIENCE;
        named.extend((0..expected).map_while(|_| {
            let left = deadline.saturating_duration_since(Instant::now());
            self.answers.recv_timeout(left).ok()
        }));
    }
}

impl Drop for Lookups {
    fn drop(&mut self) {
        for process in &mut self.processes {
            // It may have exited.
            let _ = process.kill();
            let _ = process.wait();
        }
    }
}

/// The change in `log`, a commit's time and what it did to one file; `None` when it deleted
/// the file, or when no commit has it.
fn logged_change(log: &[u8]) -> Option<LastChange> {
    let mut fields = log.split(|&byte| byte == 0);
    let seconds = parse_number(fields.next()?)?;
    let status = fields.find(|field| !field.is_empty())?;
    if status.trim_ascii_start().starts_with(b"D") {
        return None;
    }
    committed(seconds)
}

/// The files in `HEAD`, numbered.
type FileNumbers = HashMap<Vec<u8>, usize>;

/// The history of all files in `HEAD`, as far as it is read.
#[derive(Debug)]
struct SharedHistory {
    files: Arc<OnceLock<FileNumbers>>,
    lineage: Lineage,
    /// Batches of commits by their place in the history, in the order they get ready.
    batches: Receiver<(usize, Vec<Commit>)>,
    /// Batches that got ready before the `next` one.
    early: BTreeMap<usize, Vec<Commit>>,
    next: usize,
}

impl SharedHistory {
    /// Starts reading the newest `most_commits` commits of the repository at `root`, or
    /// returns `None` if `git` can't.
    fn open(root: &Path, most_commits: usize) -> Option<Self> {
        let files = Arc::new(OnceLock::new());
        let reader = Arc::new(Reader {
            root: root.to_path_buf(),
            lister: Mutex::new(Lister::start(root, most_commits)?),
            files: Arc::clone(&files),
        });
        // Without room for batches that nobody waits for, no thread reads more than one ahead.
        let (sender, batches) = mpsc::sync_channel(0);
        for _ in 0..rayon::current_num_threads() {
            let (reader, sender) = (Arc::clone(&reader), sender.clone());
            thread::spawn(move || {
                while let Some(batch) = reader.next_batch() {
                    if sender.send(batch).is_err() {
                        return;
                    }
                }
            });
        }
        let names = git(root)
            .args(["ls-tree", "-r", "-z", "--name-only", "--full-tree", "HEAD"])
            .output()
            .map(|output| output.stdout)
            .unwrap_or_default();
        let numbers = files.get_or_init(|| {
            names
                .split(|&byte| byte == 0)
                .filter(|name| !name.is_empty())
                .enumerate()
                .map(|(number, name)| (name.to_vec(), number))
                .collect()
        });
        let lineage = Lineage::new(numbers.len());
        Some(Self {
            files,
            lineage,
            batches,
            early: BTreeMap::new(),
            next: 0,
        })
    }

    /// Waits for another batch of commits and follows the files through it.
    ///
    /// # Returns
    ///
    /// Whether there was one.
    fn read_batch(&mut self) -> bool {
        let Ok((place, commits)) = self.batches.recv() else {
            return false;
        };
        self.early.insert(place, commits);
        while let Some(commits) = self.early.remove(&self.next) {
            self.lineage.extend(commits);
            self.next += 1;
        }
        true
    }

    fn number(&self, name: &[u8]) -> Option<usize> {
        self.files.get()?.get(name).copied()
    }

    /// Whether more history can't tell more about the file `name`.
    fn is_dated(&mut self, name: &[u8]) -> bool {
        self.number(name)
            .is_none_or(|file| matches!(self.lineage.trail(file), Trail::Changed(_)))
    }

    fn last_change(&mut self, name: &[u8]) -> Option<LastChange> {
        match self.lineage.trail(self.number(name)?) {
            Trail::Changed(seconds) => committed(seconds),
            Trail::Unchanged(seconds) => Timestamp::from_second(seconds?)
                .ok()
                .map(LastChange::CommittedBefore),
            Trail::Joined(_) => None,
        }
    }
}

/// Reads batches of commits and the files they changed, on several threads at once.
#[derive(Debug)]
struct Reader {
    root: PathBuf,
    lister: Mutex<Lister>,
    /// The files whose changes matter, set while the first batches are read.
    files: Arc<OnceLock<FileNumbers>>,
}

impl Reader {
    /// Reads the next batch.
    ///
    /// # Returns
    ///
    /// The batch's place in the history and its commits, or `None` after the last one.
    fn next_batch(&self) -> Option<(usize, Vec<Commit>)> {
        let (place, listing) = self.lister.lock().ok()?.next_batch()?;
        let comparisons = comparisons(&listing);
        let output = if comparisons.is_empty() {
            Vec::new()
        } else {
            compare_all(&self.root, &comparisons).unwrap_or_default()
        };
        let mut changed = changed_files(&output, self.files.wait()).into_iter();
        let commits = listed_commits(&listing)
            .filter_map(|(seconds, mut ids)| {
                Some(Commit {
                    id: parse_id(ids.next()?)?,
                    seconds: parse_number(seconds)?,
                    parents: ids
                        .map(|id| Some((parse_id(id)?, changed.next())))
                        .collect::<Option<_>>()?,
                })
            })
            .collect();
        Some((place, commits))
    }
}

/// The `git` process that lists commits, newest first, and how many batches were taken.
#[derive(Debug)]
struct Lister {
    process: Child,
    commits: BufReader<ChildStdout>,
    batches: usize,
}

impl Lister {
    fn start(root: &Path, most_commits: usize) -> Option<Self> {
        let mut process = git(root)
            // Otherwise it writes each commit on its own.
            .env("GIT_FLUSH", "0")
            .args(["rev-list", "--timestamp", "--parents"])
            .args([&format!("--max-count={most_commits}"), "HEAD"])
            .stdout(Stdio::piped())
            .spawn()
            .ok()?;
        let commits = BufReader::new(process.stdout.take()?);
        Some(Self {
            process,
            commits,
            batches: 0,
        })
    }

    /// The place of the next batch and its commits, a line each with the time, the id and
    /// the parents' ids; `None` when no commits are left.
    fn next_batch(&mut self) -> Option<(usize, Vec<u8>)> {
        let place = self.batches;
        let mut listing = Vec::new();
        for _ in 0..BATCH_COMMITS {
            if !(self.commits.read_until(b'\n', &mut listing)).is_ok_and(|read| read > 0) {
                break;
            }
        }
        self.batches += 1;
        (!listing.is_empty()).then_some((place, listing))
    }
}

impl Drop for Lister {
    fn drop(&mut self) {
        // The rest of the history is not needed; `git` may have exited.
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

/// The commits in `listing`, output of a [`Lister`]: their times, and their ids followed by
/// those of their parents.
fn listed_commits(listing: &[u8]) -> impl Iterator<Item = (&[u8], impl Iterator<Item = &[u8]>)> {
    listing.split(|&byte| byte == b'\n').filter_map(|line| {
        let mut words = line.split(|&byte| byte == b' ');
        Some((words.next()?, words))
    })
}

/// What `git diff-tree` has to compare to follow files through the commits in `listing`: each
/// commit with its first parent, then with its first two, and so on. Given several parents,
/// `git` prints the files that differ from all of them, far fewer than differ from each.
fn comparisons(listing: &[u8]) -> Vec<u8> {
    let mut lines = Vec::with_capacity(listing.len());
    for line in listing.split(|&byte| byte == b'\n') {
        let Some(start) = memchr::memchr(b' ', line).map(|space| space + 1) else {
            continue;
        };
        let ends = memchr::memchr_iter(b' ', line).chain([line.len()]).skip(2);
        for end in ends {
            lines.extend_from_slice(&line[start..end]);
            lines.push(b'\n');
        }
    }
    lines
}

/// The output of `git` for `comparisons`: a mark for each, then the files that differ.
fn compare_all(root: &Path, comparisons: &[u8]) -> Option<Vec<u8>> {
    let mut process = git(root)
        // Otherwise it writes each comparison on its own.
        .env("GIT_FLUSH", "0")
        .args(["diff-tree", "--stdin", "-r", "-c", "-z", "--always"])
        .args(["--no-renames", "--name-only"])
        .arg(format!("--format=tformat:{COMPARISON_MARK}"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    let mut stdin = process.stdin.take()?;
    // `git` prints while it reads, so writing and reading take turns.
    thread::scope(|scope| {
        // A failed write means `git` exited, and its output then ends early.
        scope.spawn(move || stdin.write_all(comparisons));
        process.wait_with_output().ok()
    })
    .map(|output| output.stdout)
}

/// The numbers of the files in `output`, for each comparison that [`compare_all`] made. The
/// last one is left out if `git` stopped early, as when a partial clone lacks a directory.
fn changed_files(output: &[u8], files: &FileNumbers) -> Vec<Vec<usize>> {
    let mut changed: Vec<Vec<usize>> = Vec::new();
    let mut after_mark = false;
    for field in output.split(|&byte| byte == 0) {
        if field == COMPARISON_MARK.as_bytes() {
            changed.push(Vec::new());
            after_mark = true;
            continue;
        }
        if let Some(&file) = files.get(file_name(field, after_mark))
            && let Some(changed) = changed.last_mut()
        {
            changed.push(file);
        }
        after_mark = false;
    }
    changed
}

/// A file's name in `field`, which starts with a line break if it is the first of its commit.
fn file_name(field: &[u8], is_first: bool) -> &[u8] {
    if is_first {
        return field.strip_prefix(b"\n").unwrap_or(field);
    }
    field
}

/// The first 128 bits of a commit's id, which tell all commits apart.
type CommitId = u128;

/// A commit, and how it differs from its parents.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Commit {
    id: CommitId,
    seconds: i64,
    /// Each parent with the files that differ from it and every parent before it, or `None`
    /// if `git` couldn't compare them.
    parents: Vec<(CommitId, Option<Vec<usize>>)>,
}

/// Where the last change of some files is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Trail {
    /// In the commit of this time.
    Changed(i64),
    /// Before the commit of this time, if any was read.
    Unchanged(Option<i64>),
    /// Where that of another trail's files is.
    Joined(usize),
}

/// Follows every file of `HEAD` back to its last change, the way `git log -- file` does: from
/// a commit to the first parent that has the same file, until none has.
///
/// Files at the same commit share a trail, so passing a commit costs only as much as it
/// changed. Commits are passed after those they are parents of, unless clocks were wrong.
#[derive(Debug)]
struct Lineage {
    commits: Vec<Commit>,
    positions: HashMap<CommitId, usize>,
    trails: Vec<Trail>,
    /// The trail that each file was last put on.
    files: Vec<usize>,
    /// The trails at commits that are read, by position, and at those that are not.
    ready: BTreeMap<usize, usize>,
    waiting: HashMap<CommitId, usize>,
}

impl Lineage {
    /// Starts all `files` at the first commit to come.
    fn new(files: usize) -> Self {
        Self {
            commits: Vec::new(),
            positions: HashMap::new(),
            trails: vec![Trail::Unchanged(None)],
            files: vec![0; files],
            ready: BTreeMap::from([(0, 0)]),
            waiting: HashMap::new(),
        }
    }

    /// Adds the next `commits` and follows the files as far as they lead.
    fn extend(&mut self, commits: Vec<Commit>) {
        for (position, commit) in (self.commits.len()..).zip(&commits) {
            self.positions.insert(commit.id, position);
            if let Some(trail) = self.waiting.remove(&commit.id) {
                self.ready.insert(position, trail);
            }
        }
        self.commits.extend(commits);
        while let Some(entry) = self.ready.first_entry()
            && *entry.key() < self.commits.len()
        {
            let (position, trail) = entry.remove_entry();
            self.pass(position, trail);
        }
    }

    /// Takes the files on `trail` from the commit at `position` to its parents, except those
    /// that differ from all of them.
    fn pass(&mut self, position: usize, mut trail: usize) {
        let Commit {
            seconds, parents, ..
        } = &self.commits[position];
        for (parent, changed) in parents {
            let Some(changed) = changed else {
                self.trails[trail] = Trail::Unchanged(Some(*seconds));
                return;
            };
            let rest = self.trails.len();
            self.trails.push(Trail::Unchanged(None));
            let mut differs = false;
            for &file in changed {
                if shorten(&mut self.trails, self.files[file]) == trail {
                    self.files[file] = rest;
                    differs = true;
                }
            }
            let joined = *match self.positions.get(parent) {
                Some(&position) => self.ready.entry(position).or_insert(trail),
                None => self.waiting.entry(*parent).or_insert(trail),
            };
            self.trails[trail] = Trail::Joined(joined);
            self.trails[joined] = Trail::Unchanged(Some(*seconds));
            if !differs {
                self.trails.pop();
                return;
            }
            trail = rest;
        }
        self.trails[trail] = Trail::Changed(*seconds);
    }

    /// Where the last change of `file` is; never [`Trail::Joined`].
    fn trail(&mut self, file: usize) -> Trail {
        let trail = shorten(&mut self.trails, self.files[file]);
        self.trails[trail]
    }
}

/// The trail that `trail` joined in the end. Halves the way there for the next time.
fn shorten(trails: &mut [Trail], mut trail: usize) -> usize {
    while let Trail::Joined(joined) = trails[trail] {
        if let further @ Trail::Joined(_) = trails[joined] {
            trails[trail] = further;
        }
        trail = joined;
    }
    trail
}

/// The change of a file by a commit at `seconds` since the Unix epoch.
fn committed(seconds: i64) -> Option<LastChange> {
    Timestamp::from_second(seconds)
        .ok()
        .map(LastChange::Committed)
}

fn parse_number(digits: &[u8]) -> Option<i64> {
    std::str::from_utf8(digits).ok()?.parse().ok()
}

fn parse_id(digits: &[u8]) -> Option<CommitId> {
    let digits = digits.get(..CommitId::BITS as usize / 4)?;
    CommitId::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()
}

/// A `git` command in the repository at `root` that takes paths literally, and never downloads
/// what a partial clone lacks.
fn git(root: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .arg("--literal-pathspecs")
        .arg("-C")
        .arg(root)
        .env("GIT_NO_LAZY_FETCH", "1")
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    command
}

/// A `git log` command that lists files for roots and merges too, whatever is configured. It
/// ends each field with a NUL, and puts a line break before a commit's first file, or an empty
/// field for a merge.
fn log(root: &Path) -> Command {
    let mut command = git(root);
    command.args(["log", "--root", "-c", "-z", "--no-renames", "--no-follow"]);
    command.arg("--no-show-signature");
    command
}

/// Groups the files of `paths` that are inside git repositories by repository root, the
/// nearest directory above a file with a `.git`. Each directory is resolved once, and files
/// outside repositories cost no `git` process. A file's own name is kept unresolved, as git
/// tracks a symbolic link by its name.
fn group_by_repository(paths: &[&Path]) -> HashMap<PathBuf, Vec<TrackedFile>> {
    let Ok(current) = env::current_dir() else {
        return HashMap::new();
    };
    let mut roots: HashMap<&Path, Option<(PathBuf, Vec<u8>)>> = HashMap::new();
    let mut known_roots = HashMap::new();
    let mut repositories: HashMap<PathBuf, Vec<TrackedFile>> = HashMap::new();
    for (index, path) in paths.iter().enumerate() {
        let (Some(directory), Some(name)) = (path.parent(), path.file_name()) else {
            continue;
        };
        let located = roots.entry(directory).or_insert_with(|| {
            let absolute = absolute_directory(&current, directory)?;
            let root = repository_root(&absolute, &mut known_roots)?;
            let prefix = git_path(absolute.strip_prefix(&root).ok()?);
            Some((root, prefix))
        });
        let Some((root, prefix)) = located else {
            continue;
        };
        let mut relative = Vec::with_capacity(prefix.len() + name.len() + 1);
        relative.extend_from_slice(prefix);
        if !prefix.is_empty() {
            relative.push(b'/');
        }
        relative.extend_from_slice(name.as_encoded_bytes());
        repositories
            .entry(root.clone())
            .or_default()
            .push((index, relative));
    }
    repositories
}

/// `directory` as an absolute path without `.` components. Only a path that steps up with
/// `..` needs the file system to resolve it, as the directory it names depends on symbolic
/// links; `git` takes any other path as written, through links or not.
fn absolute_directory(current: &Path, directory: &Path) -> Option<PathBuf> {
    let joined = current.join(directory);
    if joined
        .components()
        .any(|component| component == Component::ParentDir)
    {
        return fs::canonicalize(joined).ok();
    }
    Some(joined.components().collect())
}

/// The root of the repository holding the absolute `directory`: its nearest ancestor with a
/// `.git`. The answer is remembered in `known` for every directory checked on the way, so
/// directories that share ancestors check each of them once.
fn repository_root(
    directory: &Path,
    known: &mut HashMap<PathBuf, Option<PathBuf>>,
) -> Option<PathBuf> {
    let mut checked = Vec::new();
    let mut root = None;
    for ancestor in directory.ancestors() {
        if let Some(known_root) = known.get(ancestor) {
            root = known_root.clone();
            break;
        }
        checked.push(ancestor);
        if ancestor.join(".git").exists() {
            root = Some(ancestor.to_path_buf());
            break;
        }
    }
    for directory in checked {
        known.insert(directory.to_path_buf(), root.clone());
    }
    root
}

/// `relative` as `git` prints it: components joined by `/` on every platform.
fn git_path(relative: &Path) -> Vec<u8> {
    let mut joined = Vec::new();
    for (index, component) in relative.iter().enumerate() {
        if index > 0 {
            joined.push(b'/');
        }
        joined.extend_from_slice(component.as_encoded_bytes());
    }
    joined
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::time::{Duration, SystemTime};

    use jiff::tz::Offset;

    use super::*;

    /// 2026-03-18 10:15:00 UTC.
    const SECONDS: i64 = 1_773_828_900;

    fn timestamp(seconds: i64) -> Timestamp {
        Timestamp::from_second(seconds).expect("the time is in range")
    }

    #[test]
    fn changes_are_described_to_the_minute_in_the_given_zone() {
        let pacific = TimeZone::fixed(Offset::constant(-7));

        assert_eq!(
            LastChange::Committed(timestamp(SECONDS)).describe(&pacific),
            "committed 2026-03-18 03:15"
        );
        assert_eq!(
            LastChange::Modified(timestamp(SECONDS)).describe(&TimeZone::UTC),
            "modified 2026-03-18 10:15"
        );
    }

    #[test]
    fn changes_of_either_kind_order_by_their_time() {
        let earlier = LastChange::Committed(timestamp(SECONDS));
        let later = LastChange::Modified(timestamp(SECONDS + 1));

        assert!(earlier.time() < later.time());
        assert_eq!(later.time(), timestamp(SECONDS + 1));
        assert_eq!(earlier.minute(), later.minute());
        assert_eq!(LastChange::Modified(timestamp(-1)).minute(), -1);
    }

    #[test]
    fn repository_roots_are_found_once_for_directories_sharing_ancestors() {
        let root = tempfile::tempdir().expect("temporary directory should be created");
        let repository = fs::canonicalize(root.path()).expect("the directory resolves");
        fs::create_dir_all(repository.join(".git")).expect("the directory should be created");
        fs::create_dir_all(repository.join("a/b")).expect("the directory should be created");
        let outside = repository
            .parent()
            .expect("temporary directories have parents");
        let mut known = HashMap::new();

        let nested = repository_root(&repository.join("a/b"), &mut known);
        let sibling = repository_root(&repository.join("a"), &mut known);

        assert_eq!(nested.as_deref(), Some(repository.as_path()));
        assert_eq!(sibling.as_deref(), Some(repository.as_path()));
        assert_eq!(known.len(), 3);
        assert_ne!(
            repository_root(outside, &mut known).as_deref(),
            Some(repository.as_path())
        );
    }

    #[test]
    fn directories_become_absolute_and_resolve_only_steps_up() {
        let root = tempfile::tempdir().expect("temporary directory should be created");
        let current = fs::canonicalize(root.path()).expect("the directory resolves");
        fs::create_dir_all(current.join("a/b")).expect("the directory should be created");

        let joined = |directory: &str| absolute_directory(&current, Path::new(directory));

        assert_eq!(joined(""), Some(current.clone()));
        assert_eq!(joined("./a/b"), Some(current.join("a/b")));
        assert_eq!(joined("a/b/.."), Some(current.join("a")));
        assert_eq!(joined("missing/.."), None);
    }

    #[test]
    fn git_paths_join_components_with_slashes() {
        assert_eq!(git_path(Path::new("src/bin/main.rs")), b"src/bin/main.rs");
        assert_eq!(git_path(Path::new("lib.rs")), b"lib.rs");
    }

    #[test]
    fn files_outside_git_report_their_modification_time() {
        let root = tempfile::tempdir().expect("temporary directory should be created");
        let path = root.path().join("notes.txt");
        let file = File::create(&path).expect("the file should be created");
        let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(SECONDS as u64);
        file.set_modified(modified)
            .expect("the modification time should be set");

        let changes = History::default().last_changes(&[&path, &root.path().join("missing.txt")]);

        assert_eq!(
            changes,
            [Some(LastChange::Modified(timestamp(SECONDS))), None]
        );
    }

    /// A temporary repository, or `None` without git, when files report their modification
    /// time instead.
    struct TestRepository(tempfile::TempDir);

    impl TestRepository {
        fn new() -> Option<Self> {
            let root = tempfile::tempdir().expect("temporary directory should be created");
            let repository = Self(root);
            let created = repository
                .command(0, &["init", "-q", "-b", "main"])
                .status();
            created
                .is_ok_and(|status| status.success())
                .then_some(repository)
        }

        fn command(&self, seconds: i64, arguments: &[&str]) -> Command {
            let mut command = git(self.0.path());
            command
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
                .args(arguments)
                .env("GIT_COMMITTER_DATE", format!("@{seconds} +0000"))
                .env("GIT_AUTHOR_DATE", format!("@{seconds} +0000"))
                .stdout(Stdio::null());
            command
        }

        fn git(&self, seconds: i64, arguments: &[&str]) {
            let status = self.command(seconds, arguments).status();
            assert!(
                status.is_ok_and(|status| status.success()),
                "git {arguments:?} should succeed"
            );
        }

        fn write(&self, name: &str, text: &str) {
            fs::write(self.0.path().join(name), text).expect("the file is written");
        }

        /// Writes `text` to each of `names` and commits them.
        fn commit(&self, seconds: i64, names: &[&str], text: &str) {
            for name in names {
                self.write(name, text);
                self.git(seconds, &["add", name]);
            }
            self.git(seconds, &["commit", "-q", "-m", text]);
        }

        fn output(&self, arguments: &[&str]) -> Vec<u8> {
            let output = self.command(0, arguments).stdout(Stdio::piped()).output();
            output.expect("git runs").stdout
        }

        /// The files in `HEAD`, each with the time that `git log -1 -- file` prints.
        fn logged_files(&self) -> Vec<(String, Option<LastChange>)> {
            let names = self.output(&["ls-tree", "-r", "-z", "--name-only", "HEAD"]);
            String::from_utf8(names)
                .expect("test files have UTF-8 names")
                .split_terminator('\0')
                .map(|name| {
                    let log =
                        self.output(&["log", "-1", "--no-follow", "--format=%ct", "--", name]);
                    (
                        name.to_owned(),
                        parse_number(log.trim_ascii()).and_then(committed),
                    )
                })
                .collect()
        }
    }

    /// A history in which following only first parents, or only dates, finds wrong commits.
    fn tangled_repository() -> Option<TestRepository> {
        let repository = TestRepository::new()?;
        let numbered: Vec<String> = (0..MOST_ALONE).map(|n| format!("same {n}.txt")).collect();
        let numbered: Vec<&str> = numbered.iter().map(String::as_str).collect();
        repository.commit(SECONDS, &numbered, "one");
        repository.commit(
            SECONDS + 60,
            &[
                "main", "side", "picked", "dropped", "evil", "readded", "é\nü",
            ],
            "one",
        );

        repository.git(0, &["checkout", "-q", "-b", "side"]);
        repository.commit(SECONDS + 120, &["side"], "two");
        repository.commit(SECONDS + 180, &["picked"], "two");
        repository.commit(SECONDS + 240, &["evil"], "side");
        repository.git(0, &["checkout", "-q", "main"]);
        repository.commit(SECONDS + 300, &["main"], "two");
        repository.commit(SECONDS + 360, &["picked"], "two");
        repository
            .command(SECONDS + 420, &["merge", "-q", "--no-commit", "side"])
            .status()
            .expect("git runs");
        repository.commit(SECONDS + 420, &["evil"], "merged");

        repository.git(0, &["checkout", "-q", "-b", "unwanted"]);
        repository.commit(SECONDS + 480, &["dropped"], "two");
        repository.git(0, &["checkout", "-q", "main"]);
        repository.git(SECONDS + 540, &["rm", "-q", "readded"]);
        repository.git(SECONDS + 540, &["commit", "-q", "-m", "remove"]);
        repository.git(SECONDS + 600, &["merge", "-q", "-s", "ours", "unwanted"]);
        repository.commit(SECONDS + 660, &["readded"], "one");

        for (branch, minute) in [("first", 12), ("second", 13), ("third", 14)] {
            repository.git(0, &["checkout", "-q", "-b", branch, "main"]);
            repository.commit(SECONDS + 60 * minute, &[branch], "one");
        }
        repository.git(0, &["checkout", "-q", "main"]);
        // The clock was years behind, so git lists this commit after its own parents.
        repository.commit(SECONDS - 100_000_000, &["late"], "one");
        repository.git(
            SECONDS + 960,
            &["merge", "-q", "-m", "all", "first", "second", "third"],
        );
        Some(repository)
    }

    #[test]
    fn files_get_the_commit_that_git_log_names() {
        let Some(repository) = tangled_repository() else {
            return;
        };
        let expected = repository.logged_files();
        let paths: Vec<PathBuf> = (expected.iter())
            .map(|(name, _)| repository.0.path().join(name))
            .collect();
        let paths: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
        let (names, expected): (Vec<String>, Vec<Option<LastChange>>) =
            expected.into_iter().unzip();

        let whole = History::default().last_changes(&paths);
        let alone: Vec<Option<LastChange>> = (paths.iter())
            .flat_map(|path| History::default().last_changes(&[path]))
            .collect();
        let mut history = SharedHistory::open(repository.0.path(), MOST_COMMITS)
            .expect("git reads the repository");
        while history.read_batch() {}
        let shared: Vec<Option<LastChange>> = names
            .iter()
            .map(|name| history.last_change(name.as_bytes()))
            .collect();

        assert_eq!(whole, expected);
        assert_eq!(alone, expected);
        assert_eq!(shared, expected);
    }

    #[test]
    fn files_of_a_shallow_clone_changed_in_its_only_commit() {
        let Some(repository) = tangled_repository() else {
            return;
        };
        let clone = tempfile::tempdir().expect("temporary directory should be created");
        let source = format!("file://{}", repository.0.path().display());
        let clone_path = clone.path().to_str().expect("the path is UTF-8");
        repository.git(0, &["clone", "-q", "--depth=1", &source, clone_path]);
        fs::write(clone.path().join("draft"), "").expect("the file is written");
        let mut files: Vec<TrackedFile> = (repository.logged_files().into_iter().enumerate())
            .map(|(index, (name, _))| (index, name.into_bytes()))
            .collect();
        files.push((files.len(), b"draft".to_vec()));
        let committed = Some(LastChange::Committed(timestamp(SECONDS + 960)));

        let mut cloned = Repository::new(clone.path());
        cloned.date_by_only_commit(&files);

        let (draft, tracked) = files.split_last().expect("there are files");
        assert!((tracked.iter()).all(|(_, name)| cloned.last_change(name) == committed));
        assert_eq!(cloned.last_change(&draft.1), None);
    }

    #[test]
    fn files_found_more_than_once_are_dated() {
        let Some(repository) = TestRepository::new() else {
            return;
        };
        let names = ["a", "b", "c"];
        repository.commit(SECONDS, &names, "one");
        let files: Vec<TrackedFile> = (names.iter().chain(&names).chain(&names).enumerate())
            .map(|(index, name)| (index, name.as_bytes().to_vec()))
            .collect();
        let mut dated = Repository::new(repository.0.path());

        dated.date_by_short_history(&files);

        let committed = Some(LastChange::Committed(timestamp(SECONDS)));
        assert_eq!(
            names.map(|name| dated.last_change(name.as_bytes())),
            [committed; 3]
        );
    }

    #[test]
    fn files_that_head_lacks_have_no_commit() {
        let Some(repository) = TestRepository::new() else {
            return;
        };
        repository.write("deleted", "");
        let files = [(0, b"deleted".to_vec()), (1, b"never".to_vec())];
        let mut empty = Repository::new(repository.0.path());
        empty.date(&files);
        assert_eq!(empty.last_change(b"deleted"), None);

        repository.commit(SECONDS, &["deleted", "kept"], "one");
        repository.git(SECONDS, &["rm", "-q", "deleted"]);
        repository.git(SECONDS, &["commit", "-q", "-m", "remove"]);
        repository.write("deleted", "");
        let mut alone = Repository::new(repository.0.path());
        alone.date(&files);
        let mut shared = SharedHistory::open(repository.0.path(), MOST_COMMITS)
            .expect("git reads the repository");
        while shared.read_batch() {}

        for (_, name) in &files {
            assert_eq!(alone.last_change(name), None);
            assert_eq!(shared.last_change(name), None);
            assert!(shared.is_dated(name));
        }
    }

    #[test]
    fn histories_are_read_up_to_a_number_of_commits() {
        let Some(repository) = TestRepository::new() else {
            return;
        };
        repository.commit(SECONDS, &["old", "new"], "one");
        repository.commit(SECONDS + 60, &["new"], "two");

        let mut newest =
            SharedHistory::open(repository.0.path(), 1).expect("git reads the repository");
        while newest.read_batch() {}

        let time = timestamp(SECONDS + 60);
        assert_eq!(
            newest.last_change(b"new"),
            Some(LastChange::Committed(time))
        );
        assert_eq!(
            newest.last_change(b"old"),
            Some(LastChange::CommittedBefore(time))
        );
    }

    /// A commit at time `id` with the files that differ from its parents.
    fn commit(id: u32, parents: &[(CommitId, &[usize])]) -> Commit {
        Commit {
            id: id.into(),
            seconds: id.into(),
            parents: parents
                .iter()
                .map(|&(parent, changed)| (parent, Some(changed.to_vec())))
                .collect(),
        }
    }

    fn trails(lineage: &mut Lineage) -> Vec<Trail> {
        (0..lineage.files.len())
            .map(|file| lineage.trail(file))
            .collect()
    }

    #[test]
    fn files_are_followed_to_the_first_parent_that_has_them() {
        let mut lineage = Lineage::new(4);

        // File 0 is as in the first parent, 1 as in the second, 2 as in neither.
        lineage.extend(vec![commit(9, &[(8, &[1, 2]), (7, &[2])])]);
        assert_eq!(
            trails(&mut lineage),
            [
                Trail::Unchanged(Some(9)),
                Trail::Unchanged(Some(9)),
                Trail::Changed(9),
                Trail::Unchanged(Some(9)),
            ]
        );

        // Commits that changed files on the other parent's side don't count.
        lineage.extend(vec![
            commit(8, &[(6, &[1])]),
            commit(7, &[(6, &[0])]),
            commit(6, &[(5, &[0, 1])]),
            commit(5, &[]),
        ]);
        assert_eq!(
            trails(&mut lineage),
            [
                Trail::Changed(6),
                Trail::Changed(6),
                Trail::Changed(9),
                Trail::Changed(5),
            ]
        );
    }

    #[test]
    fn files_are_followed_to_parents_listed_before_their_children() {
        let mut lineage = Lineage::new(2);

        lineage.extend(vec![
            commit(9, &[(1, &[1]), (7, &[])]),
            commit(7, &[(6, &[])]),
            commit(6, &[(5, &[0])]),
        ]);
        lineage.extend(vec![commit(5, &[]), commit(1, &[(6, &[])])]);

        assert_eq!(trails(&mut lineage), [Trail::Changed(6), Trail::Changed(5)]);
    }

    #[test]
    fn files_stay_at_commits_that_git_cannot_compare() {
        let mut lineage = Lineage::new(1);
        let mut unreadable = commit(8, &[(7, &[])]);
        unreadable.parents[0].1 = None;

        lineage.extend(vec![commit(9, &[(8, &[])]), unreadable, commit(7, &[])]);

        assert_eq!(trails(&mut lineage), [Trail::Unchanged(Some(8))]);
    }

    #[test]
    fn logs_of_one_file_tell_when_it_changed_unless_it_was_deleted() {
        let changed = Some(LastChange::Committed(timestamp(SECONDS)));

        assert_eq!(logged_change(b"1773828900\0\nA\0a\0"), changed);
        assert_eq!(logged_change(b"1773828900\0\0MM\0a\0"), changed);
        assert_eq!(logged_change(b"1773828900\0\nD\0a\0"), None);
        assert_eq!(logged_change(b"1773828900\0\0DD\0a\0"), None);
        assert_eq!(logged_change(b""), None);
    }

    #[test]
    fn commits_are_compared_with_each_parent_and_those_before_it() {
        assert_eq!(
            comparisons(b"9 a b c d\n8 b e\n7 e\n"),
            b"a b\na b c\na b c d\nb e\n"
        );
    }

    #[test]
    fn differing_files_are_read_for_each_comparison() {
        let files = HashMap::from([(b"a".to_vec(), 0), (b"b".to_vec(), 1), (b"\nb".to_vec(), 2)]);

        assert_eq!(
            changed_files(b"/\0\na\0gone\0\nb\0/\0/\0\0b\0", &files),
            [vec![0, 2], vec![], vec![1]]
        );
        assert!(changed_files(b"", &files).is_empty());
    }
}
