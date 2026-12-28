//! Links that terminals open when a path or line number is clicked, in the formats of
//! ripgrep's `--hyperlink-format`.

use std::path::Path;
use std::str::FromStr;
use std::sync::LazyLock;

/// Formats that go by a name.
const NAMED: [(&str, &str); 10] = [
    ("none", ""),
    ("default", "file://{host}{path}"),
    ("file", "file://{host}{path}"),
    ("cursor", "cursor://file{path}:{line}:{column}"),
    ("grep+", "grep+://{path}:{line}"),
    ("kitty", "file://{host}{path}#{line}"),
    (
        "macvim",
        "mvim://open?url=file://{path}&line={line}&column={column}",
    ),
    (
        "textmate",
        "txmt://open?url=file://{path}&line={line}&column={column}",
    ),
    ("vscode", "vscode://file{path}:{line}:{column}"),
    ("vscodium", "vscodium://file{path}:{line}:{column}"),
];

/// This machine's name, which file URLs carry so a terminal can tell a file on another
/// machine, as over SSH, from a local one.
static HOST: LazyLock<String> =
    LazyLock::new(|| gethostname::gethostname().to_string_lossy().into_owned());

/// How links to files are written; no text writes none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkFormat(String);

impl Default for LinkFormat {
    fn default() -> Self {
        Self("file://{host}{path}".to_owned())
    }
}

impl FromStr for LinkFormat {
    type Err = String;

    /// Reads the name of a format, or a format with `{path}` and optionally `{host}`,
    /// `{line}`, `{column}`, and `{wslprefix}` in it.
    fn from_str(format: &str) -> Result<Self, Self::Err> {
        if let Some((_, named)) = NAMED.iter().find(|(name, _)| *name == format) {
            return Ok(Self((*named).to_owned()));
        }
        if format.is_empty() {
            return Ok(Self(String::new()));
        }
        let known = ["{path}", "{host}", "{line}", "{column}", "{wslprefix}"];
        let rest = (known.iter()).fold(format.to_owned(), |rest, name| rest.replace(name, ""));
        if !format.contains("{path}") || rest.contains(['{', '}']) || !format.contains("://") {
            let names = NAMED.map(|(name, _)| name).join(", ");
            return Err(format!(
                "expected one of {names}, or a URL with {{path}} in it and optionally {{host}}, \
                 {{line}}, and {{column}}"
            ));
        }
        Ok(Self(format.to_owned()))
    }
}

impl LinkFormat {
    /// The links to places in the file at `path`, or `None` if nothing links to it.
    pub fn to_file(&self, path: &Path) -> Option<FileLinks> {
        if self.0.is_empty() {
            return None;
        }
        let absolute = std::path::absolute(path).ok()?;
        let url = (self.0)
            .replace("{host}", &encoded(HOST.as_bytes()))
            .replace("{wslprefix}", "")
            .replace("{path}", &encoded(absolute.as_os_str().as_encoded_bytes()));
        Some(FileLinks(url))
    }
}

/// Links to places in one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileLinks(String);

impl FileLinks {
    /// The link to the byte at `column` of line `line`, both counted from 1.
    pub fn to_place(&self, line: usize, column: usize) -> String {
        (self.0)
            .replace("{line}", &line.to_string())
            .replace("{column}", &column.to_string())
    }

    /// Whether lines have links of their own.
    pub fn tell_lines_apart(&self) -> bool {
        self.0.contains("{line}")
    }
}

/// `bytes` with all but unreserved bytes and separators percent-encoded.
fn encoded(bytes: &[u8]) -> String {
    let mut url = String::with_capacity(bytes.len());
    for &byte in bytes {
        if byte.is_ascii_alphanumeric() || b"-._~/".contains(&byte) {
            url.push(char::from(byte));
        } else {
            url.push_str(&format!("%{byte:02X}"));
        }
    }
    url
}

/// Writes what `write` does as a link to `url`, if there is one.
pub fn linked(out: &mut Vec<u8>, url: Option<&str>, write: impl FnOnce(&mut Vec<u8>)) {
    let Some(url) = url else {
        return write(out);
    };
    out.extend_from_slice(format!("\x1b]8;;{url}\x1b\\").as_bytes());
    write(out);
    out.extend_from_slice(b"\x1b]8;;\x1b\\");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_are_named_or_hold_a_path() {
        let url = |format: &str| {
            let format: LinkFormat = format.parse().expect("the format is valid");
            let links = format.to_file(Path::new("/tmp/a b%.rs"));
            links.map(|links| links.to_place(3, 7))
        };

        assert_eq!(
            url("vscode").as_deref(),
            Some("vscode://file/tmp/a%20b%25.rs:3:7")
        );
        assert_eq!(
            url("x://{path}?l={line}").as_deref(),
            Some("x:///tmp/a%20b%25.rs?l=3")
        );
        assert_eq!(url("none"), None);
        for invalid in ["foo", "x://{line}", "x://{path}{nope}", "{path}"] {
            assert!(invalid.parse::<LinkFormat>().is_err(), "{invalid}");
        }
    }

    #[test]
    fn links_wrap_what_is_written() {
        let mut out = Vec::new();

        linked(&mut out, Some("x://y"), |out| out.push(b'a'));
        linked(&mut out, None, |out| out.push(b'b'));

        assert_eq!(out, b"\x1b]8;;x://y\x1b\\a\x1b]8;;\x1b\\b");
    }
}
