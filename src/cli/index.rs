//! `--index`: a fingerprint of the text of every file searched, kept between searches, that
//! tells which files can't match without opening them.
//!
//! A fingerprint is a set of the three-byte sequences in a file, hashed to a few bits each. It
//! may claim more than the file holds but never less, so a file is only skipped when it lacks
//! part of every pattern. It counts only while the file's identity, length, and times of change
//! are those it had when it was read.

use std::collections::hash_map::DefaultHasher;
use std::ffi::OsStr;
use std::fs::{self, DirBuilder, File, Metadata};
use std::hash::{Hash, Hasher};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{env, process};

use rayon::iter::{IntoParallelIterator, ParallelIterator};

/// Starts every index file and tells its layout; one with another start is built anew.
const MAGIC: u64 = u64::from_le_bytes(*b"bseekix1");
/// Words of a record in an index file.
const RECORD_WORDS: usize = 6;
/// Length of an index file's name without its extension, a hash in hexadecimal digits.
const NAME_LEN: usize = 16;
/// Bytes of the magic number and the number of records.
const HEADER_LEN: usize = 16;
/// Bits per distinct sequence. One that a file lacks is taken for one it has about every
/// seventh time, and patterns have several.
const BITS_PER_GRAM: usize = 6;
/// Bytes of the sequences.
const GRAM_LEN: usize = 3;
/// Words that hold a bit for every sequence there is.
const SEEN_WORDS: usize = 1 << (8 * GRAM_LEN - 6);
/// Longest file with a fingerprint. Longer ones are few, and often still being written to.
const MOST_LEN: u64 = 64 << 20;
/// Bytes of a file read at a time.
const READ_LEN: usize = 1 << 18;
/// Words of fingerprints that a thread checks at a time.
const CHECKED_WORDS: usize = 1 << 16;
/// Files new to the index are only read for it, and it is only written, once more than one in
/// this many are, so that searches between edits search the few files changed and no more.
const WRITTEN_SHARE: usize = 64;
/// Finding files takes longer than searching those that may match if they are fewer than one in
/// this many, and fewer than [`FEW_SEARCHED`].
const SEARCHED_SHARE: usize = 8;
const FEW_SEARCHED: usize = 512;
/// Times the index is written without a file being found before the file is dropped from it.
const MOST_MISSED: u64 = 16;
/// Age of a file's last change before it gets a fingerprint: another change right after it might
/// leave the same time on file systems with coarse clocks.
const SETTLED: Duration = Duration::from_secs(3);
/// The same for a file that has changed since it got one, such as a log still being written to,
/// which would otherwise be read for the index again and again.
const SETTLED_AGAIN: Duration = Duration::from_secs(600);

/// Age of the last search that used an index before it is deleted, as its files may be gone.
const UNUSED: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// Age of an index file's modification time, which tells when it was last used, before a search
/// sets it again.
const USED_AGAIN: Duration = Duration::from_secs(24 * 60 * 60);

/// What tells that a file is one read before, and unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Stamp {
    device: u64,
    inode: u64,
    len: u64,
    /// In nanoseconds since the epoch.
    modified: i64,
    /// When its content or metadata changed, which programs can't set as they can `modified`.
    changed: i64,
}

impl Stamp {
    #[cfg(unix)]
    fn of(metadata: &Metadata) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;

        let time = |seconds: i64, nanoseconds| {
            seconds.checked_mul(1_000_000_000)?.checked_add(nanoseconds)
        };
        Some(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            len: metadata.len(),
            modified: time(metadata.mtime(), metadata.mtime_nsec())?,
            changed: time(metadata.ctime(), metadata.ctime_nsec())?,
        })
    }

    /// Other systems don't tell reliably whether a file changed, so none gets a fingerprint.
    #[cfg(not(unix))]
    fn of(_: &Metadata) -> Option<Self> {
        None
    }

    fn file(&self) -> (u64, u64) {
        (self.device, self.inode)
    }

    /// Whether the last change is at least `age` ago.
    fn is_settled(&self, age: Duration) -> bool {
        let latest = SystemTime::now()
            .checked_sub(age)
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .and_then(|time| i64::try_from(time.as_nanos()).ok());
        latest.is_some_and(|latest| self.changed.max(self.modified) < latest)
    }
}

/// A file in the index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Record {
    stamp: Stamp,
    /// Length of its fingerprint in words: none for text in another encoding, which is always
    /// searched.
    words: u32,
    /// It has a NUL byte.
    binary: bool,
    /// Times the index was written since a search last found it.
    missed: u64,
}

impl Record {
    fn encode(&self) -> [u64; RECORD_WORDS] {
        let stamp = self.stamp;
        [
            stamp.device,
            stamp.inode,
            stamp.len,
            stamp.modified.cast_unsigned(),
            stamp.changed.cast_unsigned(),
            u64::from(self.words) | u64::from(self.binary) << 32 | self.missed << 33,
        ]
    }

    fn decode([device, inode, len, modified, changed, rest]: [u64; RECORD_WORDS]) -> Self {
        Self {
            stamp: Stamp {
                device,
                inode,
                len,
                modified: modified.cast_signed(),
                changed: changed.cast_signed(),
            },
            words: rest as u32,
            binary: rest >> 32 & 1 == 1,
            missed: rest >> 33,
        }
    }
}

/// The hash of a sequence, given in the low bytes of `gram`.
fn hash(gram: u32) -> u32 {
    gram.wrapping_mul(0x9E37_79B1)
}

/// The word and bit that stand for a hash in a fingerprint of `words` words.
fn place(hash: u32, words: usize) -> (usize, u64) {
    let bit = (u64::from(hash) * (words as u64 * 64)) >> 32;
    ((bit / 64) as usize, 1 << (bit % 64))
}

/// Passes `on_gram` each three bytes in a row of `text`, with ASCII letters in lowercase.
fn visit_grams(text: &[u8], mut on_gram: impl FnMut(u32)) {
    let mut gram = 0;
    for (index, byte) in text.iter().enumerate() {
        gram = (gram << 8 | u32::from(byte.to_ascii_lowercase())) & 0xFF_FFFF;
        if index + 1 >= GRAM_LEN {
            on_gram(gram);
        }
    }
}

/// Texts of which every match has one, as the hashes of their sequences.
#[derive(Debug)]
pub struct Needles(Vec<Vec<u32>>);

impl Needles {
    /// Prepares to look for `texts`, in any case.
    ///
    /// # Returns
    ///
    /// `None` if one is too short for a fingerprint to tell of it.
    pub fn new<T: AsRef<[u8]>>(texts: &[T]) -> Option<Self> {
        let hashes = |text: &T| {
            let mut hashes = Vec::new();
            visit_grams(text.as_ref(), |gram| hashes.push(hash(gram)));
            (!hashes.is_empty()).then_some(hashes)
        };
        texts.iter().map(hashes).collect::<Option<_>>().map(Self)
    }

    /// Whether a file with this fingerprint may have one of the texts.
    fn may_be_in(&self, fingerprint: &[u64]) -> bool {
        let has = |&hash: &u32| {
            let (word, bit) = place(hash, fingerprint.len());
            fingerprint[word] & bit != 0
        };
        fingerprint.is_empty() || self.0.iter().any(|hashes| hashes.iter().all(has))
    }
}

/// Makes fingerprints, reusing its memory.
#[derive(Debug, Default)]
struct Fingerprinter {
    /// A bit for each sequence of the file so far.
    seen: Vec<u64>,
    /// Those sequences.
    grams: Vec<u32>,
    buffer: Vec<u8>,
}

impl Fingerprinter {
    /// The fingerprint of what `file` holds, empty for UTF-16 text, and whether it has a NUL
    /// byte.
    fn read(&mut self, mut file: impl Read) -> io::Result<(Vec<u64>, bool)> {
        self.seen.resize(SEEN_WORDS, 0);
        self.buffer.resize(READ_LEN, 0);
        let mut binary = false;
        // Bytes before the ones just read, for the sequences that they end.
        let mut kept = 0;
        let mut starts = true;
        let mut other_encoding = false;
        let ended = loop {
            let read = match file.read(&mut self.buffer[kept..]) {
                Ok(0) => break Ok(()),
                Ok(read) => read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => break Err(error),
            };
            let end = kept + read;
            let text = &self.buffer[..end];
            binary |= memchr::memchr(0, &text[kept..]).is_some();
            visit_grams(text, |gram| {
                let (word, bit) = (gram as usize / 64, 1 << (gram % 64));
                if self.seen[word] & bit == 0 {
                    self.seen[word] |= bit;
                    self.grams.push(gram);
                }
            });
            if starts && end >= 2 {
                starts = false;
                other_encoding = matches!(text[..2], [0xFF, 0xFE] | [0xFE, 0xFF]);
                if other_encoding {
                    break Ok(());
                }
            }
            kept = end.min(GRAM_LEN - 1);
            self.buffer.copy_within(end - kept..end, 0);
        };
        let words = (self.grams.len() * BITS_PER_GRAM).div_ceil(64).max(1);
        let mut fingerprint = vec![0; if other_encoding { 0 } else { words }];
        for gram in self.grams.drain(..) {
            self.seen[gram as usize / 64] = 0;
            if !other_encoding {
                let (word, bit) = place(hash(gram), words);
                fingerprint[word] |= bit;
            }
        }
        ended.map(|()| (fingerprint, binary))
    }
}

/// The fingerprints of earlier searches, checked for what this one looks for, and new ones.
#[derive(Debug)]
pub struct Index {
    path: PathBuf,
    needles: Needles,
    /// The index file, unless there is none yet.
    file: Option<File>,
    /// Its records, ordered by file.
    records: Vec<Record>,
    /// Whether each record's file may match.
    may_match: Vec<bool>,
    /// Whether each record's file was found, and unchanged.
    found: Vec<AtomicBool>,
    /// Files found that have no record as they are now.
    unknown: AtomicUsize,
    added: Mutex<Vec<(Record, Vec<u64>)>>,
    idle: Mutex<Vec<Fingerprinter>>,
}

impl Index {
    /// Opens the index of the files in `roots`, or starts one: the index of the repository that
    /// they are in, or else of the directory.
    ///
    /// # Errors
    ///
    /// Returns an error if a directory can't be found, there is no place for caches, or the
    /// index can't be read.
    pub fn open(roots: &[&Path], needles: Needles) -> io::Result<Self> {
        let caches = cache_dir().ok_or_else(|| io::Error::other("no home directory is set"))?;
        Self::open_at(caches.join(index_name(roots)?), needles)
    }

    fn open_at(path: PathBuf, needles: Needles) -> io::Result<Self> {
        let file = match File::open(&path) {
            Ok(file) => Some(file),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        let records = file.as_ref().map(read_records).transpose()?.flatten();
        let file = file.filter(|_| records.is_some());
        if let Some(file) = &file {
            mark_used(file);
        }
        let records = records.unwrap_or_default();
        let may_match = file
            .as_ref()
            .map(|file| check(file, &records, &needles))
            .transpose()?
            .unwrap_or_default();
        Ok(Self {
            path,
            needles,
            file,
            found: records.iter().map(|_| AtomicBool::new(false)).collect(),
            records,
            may_match,
            unknown: AtomicUsize::new(0),
            added: Mutex::default(),
            idle: Mutex::default(),
        })
    }

    /// Whether so few files may match that finding them takes longer than searching them.
    pub fn rules_out_most(&self) -> bool {
        let candidates = self
            .may_match
            .iter()
            .filter(|&&may_match| may_match)
            .count();
        candidates < FEW_SEARCHED && candidates * SEARCHED_SHARE < self.records.len()
    }

    /// Whether the file at `path`, with `metadata`, can't match. If the index doesn't have it as
    /// it is now, reads it once enough other files are new to it as well.
    ///
    /// # Arguments
    ///
    /// * `path` - Where the file is
    /// * `metadata` - The file's metadata, read during this search
    /// * `keeps_binary` - Whether to never rule out files with a NUL byte
    pub fn rules_out(&self, path: &Path, metadata: &Metadata, keeps_binary: bool) -> bool {
        let Some(stamp) = Stamp::of(metadata).filter(|stamp| stamp.len <= MOST_LEN) else {
            return false;
        };
        let known = (self.records)
            .binary_search_by_key(&stamp.file(), |record| record.stamp.file())
            .ok();
        if let Some(index) = known.filter(|&index| self.records[index].stamp == stamp) {
            self.found[index].store(true, Ordering::Relaxed);
            return !self.may_match[index] && !(keeps_binary && self.records[index].binary);
        }
        // Renaming a file, say, only changes when its metadata did.
        let was_written = known.is_some_and(|index| {
            let earlier = &self.records[index].stamp;
            (earlier.len, earlier.modified) != (stamp.len, stamp.modified)
        });
        if !stamp.is_settled(if was_written { SETTLED_AGAIN } else { SETTLED }) {
            return false;
        }
        let unknown = 1 + self.unknown.fetch_add(1, Ordering::Relaxed);
        if unknown * WRITTEN_SHARE <= self.records.len() {
            return false;
        }
        // A file that can't be read is searched, which reports it.
        let Ok(Some((record, fingerprint))) = self.fingerprint(path) else {
            return false;
        };
        let rules_out = !self.needles.may_be_in(&fingerprint) && !(keeps_binary && record.binary);
        self.added
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((record, fingerprint));
        rules_out
    }

    /// Reads the file at `path`, unless it is changing.
    fn fingerprint(&self, path: &Path) -> io::Result<Option<(Record, Vec<u64>)>> {
        let file = File::open(path)?;
        // Taken before reading, so a change while reading leaves another stamp.
        let metadata = file.metadata()?;
        let stamp = Stamp::of(&metadata).filter(|stamp| {
            metadata.is_file() && stamp.is_settled(SETTLED) && stamp.len <= MOST_LEN
        });
        let Some(stamp) = stamp else {
            return Ok(None);
        };
        let idle = || self.idle.lock().unwrap_or_else(PoisonError::into_inner);
        let mut fingerprinter = idle().pop().unwrap_or_default();
        let read = fingerprinter.read(file.take(MOST_LEN));
        idle().push(fingerprinter);
        let (fingerprint, binary) = read?;
        let record = Record {
            stamp,
            words: fingerprint.len() as u32,
            binary,
            missed: 0,
        };
        Ok(Some((record, fingerprint)))
    }

    /// Writes the index if files were read for it.
    ///
    /// # Errors
    ///
    /// Returns an error if the index can't be written, which leaves the one there was.
    pub fn save(self) -> io::Result<()> {
        let mut added = (self.added.into_inner()).unwrap_or_else(PoisonError::into_inner);
        if added.is_empty() {
            return Ok(());
        }
        added.sort_unstable_by_key(|(record, _)| record.stamp.file());
        // A file with several names is found under each.
        added.dedup_by_key(|(record, _)| record.stamp.file());
        let is_added = |record: &Record| {
            let file = record.stamp.file();
            (added.binary_search_by_key(&file, |(record, _)| record.stamp.file())).is_ok()
        };
        let kept: Vec<Option<Record>> = (self.records.iter().zip(self.found))
            .map(|(record, found)| {
                let missed = if found.into_inner() {
                    0
                } else {
                    record.missed + 1
                };
                (missed < MOST_MISSED && !is_added(record)).then_some(Record { missed, ..*record })
            })
            .collect();

        if let Some(directory) = self.path.parent() {
            create_private_dir(directory)?;
        }
        let unfinished = self.path.with_extension(process::id().to_string());
        let written = write(&unfinished, (self.file, &self.records, &kept), &added)
            .and_then(|()| fs::rename(&unfinished, &self.path));
        if written.is_err() {
            // What is left of it is only in the way.
            let _ = fs::remove_file(&unfinished);
        } else if let Some(directory) = self.path.parent() {
            remove_unused(directory);
        }
        written
    }
}

/// Whether the file with `metadata` was last modified at least `age` ago.
fn is_older(metadata: &Metadata, age: Duration) -> bool {
    let modified = metadata.modified().ok();
    modified.is_some_and(|time| time.elapsed().is_ok_and(|elapsed| elapsed >= age))
}

/// Notes in an index file that it is in use. One that can't be changed is only deleted too
/// early, and then built again.
fn mark_used(file: &File) {
    if (file.metadata()).is_ok_and(|metadata| is_older(&metadata, USED_AGAIN)) {
        let _ = file.set_modified(SystemTime::now());
    }
}

/// Deletes the indexes in `directory` that no search has used for [`UNUSED`], and what
/// interrupted searches left of others. One that can't be deleted is left for the next time.
fn remove_unused(directory: &Path) {
    for entry in fs::read_dir(directory).into_iter().flatten().flatten() {
        let path = entry.path();
        let is_named_like_one = (path.file_stem().and_then(OsStr::to_str))
            .is_some_and(|name| name.len() == NAME_LEN && u64::from_str_radix(name, 16).is_ok())
            && (path.extension().and_then(OsStr::to_str)).is_some_and(|extension| {
                extension == "index" || extension.bytes().all(|byte| byte.is_ascii_digit())
            });
        let is_unused = (entry.metadata())
            .is_ok_and(|metadata| metadata.is_file() && is_older(&metadata, UNUSED));
        if is_named_like_one && is_unused {
            let _ = fs::remove_file(path);
        }
    }
}

/// Writes an index of the records `kept` of `old`, whose fingerprints are in `file`, and of
/// those `added`, both ordered by file.
fn write(
    path: &Path,
    (file, old, kept): (Option<File>, &[Record], &[Option<Record>]),
    added: &[(Record, Vec<u64>)],
) -> io::Result<()> {
    // Where each fingerprint comes from: the old index or, with its words, this search.
    let mut entries: Vec<(Record, Option<&[u64]>)> = (kept.iter().flatten())
        .map(|&record| (record, None))
        .chain((added.iter()).map(|(record, words)| (*record, Some(words.as_slice()))))
        .collect();
    entries.sort_by_key(|(record, _)| record.stamp.file());

    let mut out = BufWriter::with_capacity(READ_LEN, create_private(path)?);
    let mut put =
        |words: &[u64]| (words.iter()).try_for_each(|word| out.write_all(&word.to_le_bytes()));
    put(&[MAGIC, entries.len() as u64])?;
    for (record, _) in &entries {
        put(&record.encode())?;
    }
    let mut old_words = file.map(|file| BufReader::with_capacity(READ_LEN, file));
    if let Some(words) = &mut old_words {
        words.seek(SeekFrom::Start(words_start(old.len())))?;
    }
    let mut old = old.iter().zip(kept);
    let mut copied = Vec::new();
    for (_, words) in &entries {
        if let Some(words) = words {
            put(words)?;
            continue;
        }
        let Some(file) = &mut old_words else {
            continue;
        };
        for (record, kept) in old.by_ref() {
            let len = record.words as usize * 8;
            if kept.is_none() {
                file.seek_relative(len as i64)?;
                continue;
            }
            copied.resize(len, 0);
            file.read_exact(&mut copied)?;
            put(&words_of(&copied).collect::<Vec<_>>())?;
            break;
        }
    }
    let file = out.into_inner().map_err(io::IntoInnerError::into_error)?;
    // Without this, a crash may leave a file of the right length without its content.
    file.sync_all()
}

/// Where fingerprints start in an index of `records` files.
fn words_start(records: usize) -> u64 {
    (HEADER_LEN + records * RECORD_WORDS * 8) as u64
}

fn words_of(bytes: &[u8]) -> impl Iterator<Item = u64> + '_ {
    bytes
        .as_chunks()
        .0
        .iter()
        .map(|&word| u64::from_le_bytes(word))
}

/// The records of an index file, or `None` if it is damaged or of another version.
fn read_records(mut file: &File) -> io::Result<Option<Vec<Record>>> {
    let len = file.metadata()?.len();
    let mut header = Vec::with_capacity(HEADER_LEN);
    file.take(HEADER_LEN as u64).read_to_end(&mut header)?;
    let mut header = words_of(&header);
    let (Some(MAGIC), Some(count)) = (header.next(), header.next()) else {
        return Ok(None);
    };
    let records_len = count.checked_mul(RECORD_WORDS as u64 * 8);
    let Some(records_len) = records_len.filter(|&records_len| records_len <= len) else {
        return Ok(None);
    };
    let mut bytes = vec![0; records_len as usize];
    file.read_exact(&mut bytes)?;
    let records: Vec<Record> = (bytes.as_chunks::<{ RECORD_WORDS * 8 }>().0.iter())
        .map(|record| {
            let mut words = [0; RECORD_WORDS];
            (words.iter_mut().zip(words_of(record))).for_each(|(word, read)| *word = read);
            Record::decode(words)
        })
        .collect();
    let words: u64 = records.iter().map(|record| u64::from(record.words)).sum();
    Ok((words_start(records.len()) + words * 8 == len).then_some(records))
}

/// Whether the file of each record may have one of `needles`. Reads fingerprints a part at a
/// time on each thread, as together they may take hundreds of megabytes.
fn check(file: &File, records: &[Record], needles: &Needles) -> io::Result<Vec<bool>> {
    let mut parts = Vec::new();
    let mut offset = words_start(records.len());
    let mut rest = records;
    while !rest.is_empty() {
        let (mut len, mut words) = (0, 0);
        while words < CHECKED_WORDS && len < rest.len() {
            words += rest[len].words as usize;
            len += 1;
        }
        let (part, after) = rest.split_at(len);
        parts.push((offset, words, part));
        offset += words as u64 * 8;
        rest = after;
    }
    let checked = (parts.into_par_iter())
        .map_init(
            || (Vec::new(), Vec::new()),
            |(bytes, words), (offset, len, part)| {
                bytes.resize(len * 8, 0);
                read_at(file, bytes, offset)?;
                words.clear();
                words.extend(words_of(bytes));
                let mut rest = words.as_slice();
                Ok((part.iter())
                    .map(|record| {
                        let (fingerprint, after) = rest.split_at(record.words as usize);
                        rest = after;
                        needles.may_be_in(fingerprint)
                    })
                    .collect::<Vec<bool>>())
            },
        )
        .collect::<io::Result<Vec<_>>>()?;
    Ok(checked.concat())
}

/// Fills `bytes` from `offset` of `file`, which several threads may do at once.
#[cfg(unix)]
fn read_at(file: &File, bytes: &mut [u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, bytes, offset)
}

#[cfg(not(unix))]
fn read_at(file: &File, bytes: &mut [u8], offset: u64) -> io::Result<()> {
    let mut file = file.try_clone()?;
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(bytes)
}

/// The directory for the indexes of this user.
fn cache_dir() -> Option<PathBuf> {
    let absolute = |name| {
        env::var_os(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    absolute("XDG_CACHE_HOME")
        .or_else(|| absolute("LOCALAPPDATA").filter(|_| cfg!(windows)))
        .or_else(|| {
            let caches = if cfg!(target_os = "macos") {
                "Library/Caches"
            } else {
                ".cache"
            };
            absolute("HOME").map(|home| home.join(caches))
        })
        .map(|caches| caches.join("byteseek"))
}

/// The name of the index for searches of `roots`. Two directories may get the same one, whose
/// index then has the files of both.
fn index_name(roots: &[&Path]) -> io::Result<String> {
    let mut shared: Option<PathBuf> = None;
    for root in roots {
        let root = root.canonicalize()?;
        shared = Some(match shared {
            None => root,
            Some(shared) => (shared.components().zip(root.components()))
                .take_while(|(left, right)| left == right)
                .map(|(component, _)| component)
                .collect(),
        });
    }
    let shared = shared.unwrap_or_default();
    let indexed = (shared.ancestors())
        .find(|directory| directory.join(".git").exists())
        .unwrap_or(&shared);
    let mut hasher = DefaultHasher::new();
    indexed.hash(&mut hasher);
    Ok(format!("{:0NAME_LEN$x}.index", hasher.finish()))
}

/// Creates a directory that only this user can look into, unless it exists.
fn create_private_dir(path: &Path) -> io::Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)
}

/// Creates a file that only this user can read, as fingerprints tell something of the files.
fn create_private(path: &Path) -> io::Result<File> {
    let mut options = File::options();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn needles(texts: &[&str]) -> Needles {
        Needles::new(texts).expect("the texts are long enough")
    }

    fn fingerprint(text: &[u8]) -> (Vec<u64>, bool) {
        (Fingerprinter::default().read(text)).expect("memory reads")
    }

    /// Writes a file that last changed long enough ago to get a fingerprint.
    fn write_settled(path: &Path, text: &str) {
        fs::write(path, text).expect("the file is written");
    }

    /// Which of `paths` the index at `index` can't rule out for `text`, saving it after.
    fn searched<'p>(index: &Path, text: &str, paths: &[&'p Path]) -> Vec<&'p Path> {
        let index = Index::open_at(index.to_path_buf(), needles(&[text])).expect("it opens");
        let searched = (paths.iter().copied())
            .filter(|path| {
                let metadata = fs::metadata(path).expect("the file exists");
                !index.rules_out(path, &metadata, false)
            })
            .collect();
        index.save().expect("it saves");
        searched
    }

    #[test]
    fn fingerprints_have_every_part_of_a_text() {
        // Longer than one read, so that some sequences span two.
        let text: String = (0..60_000)
            .map(|number| format!("Line {number}\n"))
            .collect();
        let (words, binary) = fingerprint(text.as_bytes());

        assert!(!binary);
        for start in (0..text.len() - 20).step_by(997).chain([READ_LEN - 10]) {
            let part = &text[start..start + 20];
            assert!(needles(&[part]).may_be_in(&words), "{part:?}");
        }
        assert!(needles(&["absent", "lINE 5"]).may_be_in(&words));
        assert!(!needles(&["mutex_lock"]).may_be_in(&words));
    }

    #[test]
    fn a_fingerprinter_forgets_the_file_before() {
        let mut fingerprinter = Fingerprinter::default();
        fingerprinter
            .read(&b"mutex_lock"[..])
            .expect("memory reads");

        let (words, binary) = fingerprinter.read(&b"other\0"[..]).expect("memory reads");

        assert_eq!((words, binary), fingerprint(b"other\0"));
        assert!(binary);
    }

    #[test]
    fn utf_16_and_short_texts_are_never_ruled_out() {
        let (words, _) = fingerprint(b"\xFF\xFEa\0b\0c\0");

        assert!(words.is_empty() && needles(&["absent"]).may_be_in(&words));
        assert!(Needles::new(&["long enough", "ab"]).is_none());
    }

    #[test]
    fn changed_files_are_searched_again() {
        let root = tempfile::tempdir().expect("a temporary directory");
        let (index, one, two) = (
            root.path().join("cache/test.index"),
            root.path().join("one"),
            root.path().join("two"),
        );
        write_settled(&one, "first text\n");
        write_settled(&two, "second text\n");
        let paths = [one.as_path(), two.as_path()];

        // Files that just changed get no fingerprint, so there is nothing to save.
        assert_eq!(searched(&index, "first", &paths), paths);
        assert!(!index.exists());
        std::thread::sleep(SETTLED + Duration::from_millis(100));
        // The first search reads both, and later ones neither.
        assert_eq!(searched(&index, "first", &paths), [&one]);
        assert!(index.exists());
        assert_eq!(searched(&index, "SECOND", &paths), [&two]);
        assert!(searched(&index, "third", &paths).is_empty());

        // The same length and modification time don't hide a change.
        let modified = fs::metadata(&two).and_then(|metadata| metadata.modified());
        fs::write(&two, "third! text\n").expect("the file is written");
        (File::options().write(true).open(&two))
            .and_then(|file| file.set_modified(modified?))
            .expect("the time is set");
        assert_eq!(searched(&index, "third", &paths), [&two]);
    }

    #[test]
    fn few_new_files_and_changed_ones_are_searched_without_reading_them_for_the_index() {
        let root = tempfile::tempdir().expect("a temporary directory");
        let index = root.path().join("cache/test.index");
        let files: Vec<PathBuf> = (0..2 * WRITTEN_SHARE + 3)
            .map(|number| root.path().join(number.to_string()))
            .collect();
        files.iter().for_each(|path| write_settled(path, "text\n"));
        let paths: Vec<&Path> = files.iter().map(PathBuf::as_path).collect();
        std::thread::sleep(SETTLED + Duration::from_millis(100));
        assert!(searched(&index, "absent", &paths[3..]).is_empty());
        let written = || {
            fs::metadata(&index)
                .and_then(|metadata| metadata.modified())
                .ok()
        };
        let first_written = written();

        assert_eq!(searched(&index, "absent", &paths[1..]), paths[1..3]);
        assert_eq!(written(), first_written);
        // One more is enough to read it, which writes the index.
        assert_eq!(searched(&index, "absent", &paths).len(), 2);

        // Files that change in place may do so again soon, however many they are.
        let last_written = written();
        for path in &paths[..9] {
            write_settled(path, "other\n");
        }
        std::thread::sleep(SETTLED + Duration::from_millis(100));
        assert_eq!(searched(&index, "absent", &paths), paths[..9]);
        assert_eq!(written(), last_written);
        // Others only got another name.
        for path in &paths[9..] {
            let other = path.with_extension("old");
            fs::rename(path, &other).expect("the file is renamed");
            fs::rename(&other, path).expect("the file is renamed");
        }
        std::thread::sleep(SETTLED + Duration::from_millis(100));
        searched(&index, "absent", &paths);
        assert_eq!(searched(&index, "absent", &paths), paths[..9]);
        let records = Index::open_at(index, needles(&["absent"]))
            .expect("it opens")
            .records;
        // The first two were searched before it was clear that there are enough.
        assert_eq!(records.len(), paths.len() - 2);
    }

    #[test]
    fn saving_keeps_the_files_a_search_did_not_find_for_a_while() {
        let root = tempfile::tempdir().expect("a temporary directory");
        let index = root.path().join("test.index");
        let record = |inode, text: &str, missed| {
            let (words, binary) = fingerprint(text.as_bytes());
            let stamp = Stamp {
                device: 1,
                inode,
                len: text.len() as u64,
                modified: 1,
                changed: 1,
            };
            let words_len = words.len() as u32;
            (
                Record {
                    stamp,
                    words: words_len,
                    binary,
                    missed,
                },
                words,
            )
        };
        let old = [
            record(1, "one alpha", 0),
            record(3, "three beta", MOST_MISSED - 1),
            record(5, "five gamma", 2),
        ];
        write(&index, (None, &[], &[]), &old).expect("the index is written");
        let opened = Index::open_at(index.clone(), needles(&["gamma"])).expect("it opens");
        assert_eq!(opened.may_match, [false, false, true]);
        (opened.added.lock().expect("no thread panicked")).push(record(4, "four gamma", 0));

        opened.save().expect("it saves");

        let opened = Index::open_at(index.clone(), needles(&["alpha"])).expect("it opens");
        let files: Vec<_> = (opened.records.iter())
            .map(|record| (record.stamp.inode, record.missed))
            .collect();
        assert_eq!(files, [(1, 1), (4, 0), (5, 3)]);
        assert_eq!(opened.may_match, [true, false, false]);
    }

    #[test]
    fn writing_an_index_deletes_those_long_unused() {
        let root = tempfile::tempdir().expect("a temporary directory");
        let names = [
            "00000000000000aa.index",
            "00000000000000bb.index",
            "00000000000000cc.4321",
            "notes.index",
            "00000000000000dd.index",
        ];
        let paths = names.map(|name| root.path().join(name));
        for path in &paths {
            write(path, (None, &[], &[]), &[]).expect("the index is written");
        }
        let set_age = |path: &Path, age: Duration| {
            (File::options().write(true).open(path))
                .and_then(|file| file.set_modified(SystemTime::now() - age))
                .expect("the time is set");
        };
        paths.iter().for_each(|path| set_age(path, UNUSED));
        set_age(&paths[0], UNUSED - Duration::from_secs(60));
        // A search that uses an index keeps it, even without writing it.
        Index::open_at(paths[4].clone(), needles(&["text"]))
            .and_then(Index::save)
            .expect("it opens");
        let text = root.path().join("text");
        write_settled(&text, "text\n");
        std::thread::sleep(SETTLED + Duration::from_millis(100));

        searched(
            &root.path().join("00000000000000ee.index"),
            "absent",
            &[&text],
        );

        assert_eq!(
            paths.each_ref().map(|path| path.exists()),
            [true, false, false, true, true]
        );
    }

    #[test]
    fn damaged_indexes_are_built_anew() {
        let root = tempfile::tempdir().expect("a temporary directory");
        let index = root.path().join("test.index");
        let huge = [MAGIC.to_le_bytes(), u64::MAX.to_le_bytes()].concat();
        for damaged in [&b""[..], b"short", &[0; 64], &huge] {
            fs::write(&index, damaged).expect("the file is written");

            let opened = Index::open_at(index.clone(), needles(&["text"])).expect("it opens");

            assert!(opened.records.is_empty() && !opened.rules_out_most());
        }
    }
}
