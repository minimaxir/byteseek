//! Reading inputs that aren't plain UTF-8 as if they were: UTF-16, the encodings `--encoding`
//! names, and compressed files with `--search-zip`.

use std::fs::File;
use std::io::{self, Cursor, Read};
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, anyhow, bail};
use encoding_rs::{Encoding, UTF_8};

/// Bytes of the longest byte order mark.
const MARK_LEN: usize = 3;

/// Commands that write what a file decompresses to, by the extensions of their files.
const DECOMPRESSORS: [(&[&str], &str, &[&str]); 8] = [
    (&["gz", "tgz", "Z"], "gzip", &["-dc"]),
    (&["bz2", "tbz2"], "bzip2", &["-dc"]),
    (&["xz", "txz"], "xz", &["-dc"]),
    (&["lzma"], "xz", &["--format=lzma", "-dc"]),
    (&["lz4"], "lz4", &["-dc"]),
    (&["br"], "brotli", &["-dc"]),
    (&["zst", "zstd"], "zstd", &["-q", "-dc"]),
    (&["tzst"], "zstd", &["-q", "-dc"]),
];

/// How the bytes of inputs become the text that is searched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Decoding {
    /// The encoding of inputs without a byte order mark, if one is named.
    encoding: Option<&'static Encoding>,
    /// Byte order marks tell the encoding.
    reads_marks: bool,
    /// Compressed files are decompressed.
    decompresses: bool,
}

/// An input read as UTF-8: as it is, unless its first bytes tell that it is in an encoding to
/// decode, which reads it whole.
#[derive(Debug)]
pub struct Decoded<R> {
    input: R,
    decoding: Decoding,
    /// The first bytes were looked at.
    started: bool,
    /// Text decoded, or bytes looked at, and not yet read.
    held: Cursor<Vec<u8>>,
}

impl<R: Read> Read for Decoded<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.started {
            let held = self.held.read(buffer)?;
            return if held > 0 || buffer.is_empty() {
                Ok(held)
            } else {
                self.input.read(buffer)
            };
        }
        let len = self.input.read(buffer)?;
        if buffer.is_empty() {
            return Ok(0);
        }
        self.started = true;
        let start = &buffer[..len];
        // A short read may end within a mark.
        let may_start_mark =
            self.decoding.reads_marks && matches!(start.first(), Some(0xEF | 0xFE | 0xFF));
        if len >= MARK_LEN && self.decoding.encoding_of(start).is_none()
            || !may_start_mark && self.decoding.encoding.is_none()
        {
            return Ok(len);
        }
        let mut bytes = start.to_vec();
        let missing = MARK_LEN.saturating_sub(len) as u64;
        self.input.by_ref().take(missing).read_to_end(&mut bytes)?;
        if let Some(encoding) = self.decoding.encoding_of(&bytes) {
            self.input.read_to_end(&mut bytes)?;
            bytes = decode(encoding, &bytes);
        }
        self.held = Cursor::new(bytes);
        self.read(buffer)
    }

    /// Reads straight into `text`, which the default implementation would clear first.
    fn read_to_end(&mut self, text: &mut Vec<u8>) -> io::Result<usize> {
        let from = text.len();
        self.held.read_to_end(text)?;
        self.input.read_to_end(text)?;
        if !self.started {
            self.started = true;
            if let Some(encoding) = self.decoding.encoding_of(&text[from..]) {
                let decoded = decode(encoding, &text[from..]);
                text.truncate(from);
                text.extend_from_slice(&decoded);
            }
        }
        Ok(text.len() - from)
    }
}

impl Decoding {
    /// Prepares to decode inputs.
    ///
    /// # Arguments
    ///
    /// * `encoding` - The value of `--encoding`: a label such as `utf-16le`, `none` to search
    ///   bytes as they are, or `auto`, the default, to follow byte order marks
    /// * `decompresses` - Whether to search what compressed files hold
    ///
    /// # Errors
    ///
    /// Returns an error for a label that names no encoding.
    pub fn new(encoding: Option<&str>, decompresses: bool) -> Result<Self> {
        let encoding = encoding.unwrap_or("auto");
        let named = match encoding {
            "auto" | "none" => None,
            label => Some(
                Encoding::for_label_no_replacement(label.as_bytes())
                    .ok_or_else(|| anyhow!("unknown encoding `{label}`"))?,
            ),
        };
        Ok(Self {
            encoding: named,
            reads_marks: encoding != "none",
            decompresses,
        })
    }

    /// The text of the file at `path` if its first bytes don't tell how to read it in pieces:
    /// what a compressed file holds, or a file longer than `most_read` that isn't UTF-8.
    ///
    /// # Returns
    ///
    /// The text, or `None` for a file to read through [`Self::reader`].
    ///
    /// # Errors
    ///
    /// Returns an error if the file can't be read or decompressed.
    pub fn read_whole(&self, path: &Path, most_read: u64) -> Result<Option<Vec<u8>>> {
        if let Some((program, arguments)) = self.decompressor(path) {
            let output = Command::new(program)
                .args(arguments)
                .stdin(File::open(path)?)
                .output()
                .with_context(|| format!("can't run `{program}` to decompress"))?;
            if !output.status.success() {
                let reason = String::from_utf8_lossy(&output.stderr);
                bail!("`{program}` failed: {}", reason.trim());
            }
            let mut text = Vec::new();
            self.reader(&output.stdout[..]).read_to_end(&mut text)?;
            return Ok(Some(text));
        }
        let mut file = File::open(path)?;
        if file.metadata()?.len() <= most_read {
            return Ok(None);
        }
        let mut start = Vec::with_capacity(MARK_LEN);
        file.by_ref()
            .take(MARK_LEN as u64)
            .read_to_end(&mut start)?;
        let Some(encoding) = self.encoding_of(&start) else {
            return Ok(None);
        };
        file.read_to_end(&mut start)?;
        Ok(Some(decode(encoding, &start)))
    }

    /// Whether [`Self::read_whole`] can give the text of a file at `path` `len` bytes long.
    pub fn reads_whole(&self, path: &Path, len: u64, most_read: u64) -> bool {
        len > most_read || self.decompressor(path).is_some()
    }

    /// Reads `input` as UTF-8, whole if its bytes are anything else.
    pub fn reader<R>(&self, input: R) -> Decoded<R> {
        Decoded {
            input,
            decoding: *self,
            started: false,
            held: Cursor::default(),
        }
    }

    /// The encoding of an input that starts with `start`, unless it is searched as it is.
    fn encoding_of(&self, start: &[u8]) -> Option<&'static Encoding> {
        let marked = Encoding::for_bom(start)
            .filter(|_| self.reads_marks)
            .map(|(encoding, _)| encoding);
        marked.or(self.encoding.filter(|&encoding| encoding != UTF_8))
    }

    /// The command that decompresses the file at `path`, if it is to be decompressed.
    fn decompressor(&self, path: &Path) -> Option<(&'static str, &'static [&'static str])> {
        let extension = path.extension().filter(|_| self.decompresses)?.to_str()?;
        DECOMPRESSORS
            .iter()
            .find(|(extensions, ..)| extensions.contains(&extension))
            .map(|&(_, program, arguments)| (program, arguments))
    }
}

/// `bytes` as UTF-8, without a byte order mark.
fn decode(encoding: &'static Encoding, bytes: &[u8]) -> Vec<u8> {
    encoding.decode(bytes).0.into_owned().into_bytes()
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    const AUTO: Decoding = Decoding {
        encoding: None,
        reads_marks: true,
        decompresses: false,
    };

    fn utf16(text: &str, mark: bool) -> Vec<u8> {
        let units = mark
            .then_some(0xFEFF)
            .into_iter()
            .chain(text.encode_utf16());
        units.flat_map(u16::to_le_bytes).collect()
    }

    fn read_both(decoding: Decoding, bytes: &[u8]) -> Vec<u8> {
        let mut file = tempfile::NamedTempFile::new().expect("create a temporary file");
        file.write_all(bytes).expect("write the temporary file");
        let mut text = Vec::new();
        let mut reader = decoding.reader(bytes);
        reader.read_to_end(&mut text).expect("memory reads");
        // Pieces of bytes that arrive one at a time read alike.
        let mut slowly = Vec::new();
        let mut reader = decoding.reader(
            bytes
                .iter()
                .fold(Box::new(io::empty()) as Box<dyn Read>, |before, byte| {
                    Box::new(before.chain(std::slice::from_ref(byte)))
                }),
        );
        io::copy(&mut reader, &mut slowly).expect("memory reads");

        assert_eq!(slowly, text);
        let from_file = (decoding.read_whole(file.path(), 0)).expect("the file reads");
        assert_eq!(from_file.unwrap_or_else(|| bytes.to_vec()), text);
        text
    }

    #[test]
    fn marks_and_labels_name_encodings() {
        let label = |label| Decoding::new(Some(label), false).expect("the encoding exists");
        let marked = utf16("h\u{e9}llo\n", true);

        assert_eq!(read_both(AUTO, &marked), "h\u{e9}llo\n".as_bytes());
        assert_eq!(read_both(AUTO, b"\xEF\xBB\xBFtext"), b"text");
        assert_eq!(read_both(label("none"), &marked), marked);
        assert_eq!(
            read_both(label("utf-16le"), &utf16("h\u{e9}", false)),
            "h\u{e9}".as_bytes()
        );
        assert_eq!(read_both(label("latin1"), b"h\xE9"), "h\u{e9}".as_bytes());
        assert!(Decoding::new(Some("no-such"), false).is_err());
    }

    #[test]
    fn other_bytes_are_left_as_they_are() {
        for bytes in [
            &b""[..],
            b"a",
            b"ab\0",
            b"\xFFa",
            b"\xEF\xBBx",
            b"plain text\n",
        ] {
            assert_eq!(read_both(AUTO, bytes), bytes);
        }
    }

    #[test]
    fn compressed_files_are_told_by_their_extension() {
        let zipped = Decoding {
            decompresses: true,
            ..AUTO
        };
        let program = |path: &str| zipped.decompressor(Path::new(path)).map(|(name, _)| name);

        assert_eq!(program("logs/a.log.gz"), Some("gzip"));
        assert_eq!(program("a.zst"), Some("zstd"));
        assert_eq!(program("a.log"), None);
        assert_eq!(AUTO.decompressor(Path::new("a.gz")), None);
    }
}
