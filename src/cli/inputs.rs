//! Patterns and inputs from the command line.

use std::ffi::OsString;
use std::fs;
#[cfg(not(unix))]
use std::io::IsTerminal;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use bstr::ByteSlice;
use clap::CommandFactory;
use clap::error::ErrorKind;
use regex_syntax::hir::HirKind;

use crate::CaseMode;
use crate::cli::args::Args;
use crate::regex::required_texts;

/// Reads the paths listed in the file at `path`, or stdin for `-`, each ended by `terminator`.
fn listed_paths(path: &Path, terminator: u8) -> Result<Vec<OsString>> {
    let list = if path.as_os_str() == "-" {
        let mut list = Vec::new();
        io::stdin().read_to_end(&mut list).map(|_| list)
    } else {
        fs::read(path)
    }
    .with_context(|| format!("{}: failed to read paths", path.display()))?;
    list.split(|&byte| byte == terminator)
        .map(|entry| match terminator {
            b'\n' => entry.strip_suffix(b"\r").unwrap_or(entry),
            _ => entry,
        })
        .filter(|entry| !entry.is_empty())
        .map(|entry| Ok(entry.to_os_str()?.to_owned()))
        .collect()
}

/// Something to search.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Input {
    /// Standard input.
    Stdin,
    /// A path that is not a directory. It is searched even if ignore rules or filters would
    /// skip it, and failures to read it surface when it is searched.
    File(PathBuf),
    /// A directory, searched recursively.
    Dir(PathBuf),
}

impl Input {
    fn new(path: OsString) -> Self {
        if path == "-" {
            return Self::Stdin;
        }
        let path = PathBuf::from(path);
        if fs::metadata(&path).is_ok_and(|metadata| metadata.is_dir()) {
            Self::Dir(path)
        } else {
            Self::File(path)
        }
    }
}

/// What to search for and where.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inputs {
    /// Literal patterns, or byteseek queries and predicates.
    pub patterns: Vec<String>,
    /// The patterns as they were typed.
    pub typed: Vec<String>,
    /// Inputs in command-line order; never empty.
    pub inputs: Vec<Input>,
    /// No path was given, so `./` is searched and printed paths drop that prefix.
    pub implicit_dir: bool,
    /// Structured patterns without `--parse`, so each file is parsed as its extension says.
    pub infers_format: bool,
    /// How ignoring case applies to the patterns.
    pub case_mode: CaseMode,
    /// Regular expressions to search with in place of `patterns`, which stay as the user
    /// wrote them for output to name.
    pub expressions: Option<Vec<String>>,
}

impl Inputs {
    /// Collects patterns from positionals, `-e`, and `-f`, then the inputs.
    ///
    /// # Arguments
    ///
    /// * `args` - Parsed command-line arguments.
    ///
    /// # Returns
    ///
    /// The patterns, as literal text where every one matches a single string and as regular
    /// expressions otherwise, and the inputs.
    ///
    /// # Errors
    ///
    /// Returns an error if no pattern is given, a positional pattern is not UTF-8, a pattern
    /// file cannot be read, or a regular expression does not parse or is used with an option
    /// that searches for literal text.
    pub fn from_args(args: &Args) -> Result<Self> {
        let (positionals, flagged, files) = args.pattern_sources();
        let mut patterns = flagged.to_vec();
        for path in files {
            let text = if path.as_os_str() == "-" {
                io::read_to_string(io::stdin())
            } else {
                fs::read_to_string(path)
            }
            .with_context(|| format!("{}: failed to read patterns", path.display()))?;
            patterns.extend(text.lines().map(str::to_owned));
        }

        let mut positionals = positionals.iter().cloned();
        let lists_files = args.filter().files;
        if flagged.is_empty() && files.is_empty() && !lists_files {
            let pattern = positionals.next().ok_or_else(|| {
                usage_error(ErrorKind::MissingRequiredArgument, "no pattern given")
            })?;
            patterns.push(
                pattern.into_string().map_err(|_| {
                    usage_error(ErrorKind::InvalidUtf8, "pattern is not valid UTF-8")
                })?,
            );
        }
        let typed = patterns.clone();
        let infers_format = args.infers_format(&patterns);
        let case_mode = args.case_mode(&patterns);
        let own_syntax = infers_format || args.query() || args.structured_mode().is_some();
        let expressions = if own_syntax || lists_files {
            None
        } else {
            expressions(args, case_mode, &mut patterns)?
        };

        let mut inputs: Vec<Input> = positionals.map(Input::new).collect();
        for (lists, terminator) in [
            (&args.filter().path_files, b'\n'),
            (&args.filter().nul_path_files, b'\0'),
        ] {
            for list in lists {
                inputs.extend(listed_paths(list, terminator)?.into_iter().map(Input::new));
            }
        }
        // Stdin holds no text to search when patterns or nothing at all is read from it.
        let reads_patterns = lists_files || files.iter().any(|path| path.as_os_str() == "-");
        let implicit_dir = inputs.is_empty() && (reads_patterns || !stdin_is_readable());
        if reads_patterns && !lists_files && inputs.contains(&Input::Stdin) {
            anyhow::bail!("stdin can't be both the patterns (-f -) and the text to search (-)");
        }
        if inputs.is_empty() {
            inputs.push(if implicit_dir {
                Input::Dir(PathBuf::from("./"))
            } else {
                Input::Stdin
            });
        }
        Ok(Self {
            patterns,
            typed,
            inputs,
            implicit_dir,
            infers_format,
            case_mode,
            expressions,
        })
    }
}

impl Inputs {
    /// The patterns as regular expressions, whichever engine they are searched with, that
    /// match whole lines only if `whole_line`.
    pub fn as_expressions(&self, whole_line: bool) -> Vec<String> {
        self.expressions.clone().unwrap_or_else(|| {
            (self.patterns.iter())
                .map(|pattern| expression(regex_syntax::escape(pattern), whole_line))
                .collect()
        })
    }
}

/// Most texts that tell files apart; with more, few files have none of them.
const MOST_TEXTS: usize = 64;

impl Inputs {
    /// Texts of which every selected line has one, in some case, if there are such texts and
    /// they are few.
    pub fn required_texts(&self, args: &Args) -> Option<Vec<Vec<u8>>> {
        if self.infers_format || args.query() || args.structured_mode().is_some() {
            return None;
        }
        let texts = if let Some(expressions) = &self.expressions {
            required_texts(expressions, self.case_mode)?
        } else {
            // Each error changes one part of a pattern, so one of these parts has none. Within a
            // longer character, it may change two.
            let parts = args.max_errors().unwrap_or(0).saturating_add(1);
            if parts > MOST_TEXTS
                || (parts > 1 && !self.patterns.iter().all(|pattern| pattern.is_ascii()))
            {
                return None;
            }
            let folds = self.case_mode == CaseMode::AsciiInsensitive;
            let part = |pattern: &[u8], part: usize| {
                let len = pattern.len();
                let part = &pattern[len * part / parts..len * (part + 1) / parts];
                if folds {
                    longest_with_ascii_cases(part).to_vec()
                } else {
                    part.to_vec()
                }
            };
            (self.patterns.iter())
                .flat_map(|pattern| (0..parts).map(move |index| part(pattern.as_bytes(), index)))
                .collect()
        };
        (texts.len() <= MOST_TEXTS).then_some(texts)
    }
}

/// The longest part of `text` whose characters have no other case outside of ASCII, as `k` has
/// the Kelvin sign and `s` the long s, which some searches take for them.
fn longest_with_ascii_cases(text: &[u8]) -> &[u8] {
    (text.split(|byte| !byte.is_ascii() || matches!(byte, b'k' | b'K' | b's' | b'S')))
        .max_by_key(|part| part.len())
        .unwrap_or_default()
}

/// Whether stdin is a file, pipe, or socket, which ripgrep searches when no path is given.
/// A terminal, `/dev/null`, or a closed descriptor means the current directory is searched.
fn stdin_is_readable() -> bool {
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        use std::os::unix::fs::FileTypeExt;

        io::stdin()
            .as_fd()
            .try_clone_to_owned()
            .and_then(|descriptor| fs::File::from(descriptor).metadata())
            .is_ok_and(|metadata| {
                let file_type = metadata.file_type();
                file_type.is_file() || file_type.is_fifo() || file_type.is_socket()
            })
    }
    #[cfg(not(unix))]
    {
        !io::stdin().is_terminal()
    }
}

/// A misused command line, which `main` reports with clap's usage and hint.
fn usage_error(kind: ErrorKind, message: impl std::fmt::Display) -> anyhow::Error {
    Args::command().error(kind, message).into()
}

/// The one string a regular expression matches, or `None` if it matches others too.
///
/// # Errors
///
/// Returns an error if `pattern` does not parse.
fn literal(pattern: &str) -> Result<Option<String>> {
    Ok(match regex_syntax::parse(pattern)?.kind() {
        HirKind::Empty => Some(String::new()),
        HirKind::Literal(literal) => Some(
            String::from_utf8(literal.0.to_vec())
                .context("a literal in Unicode mode is always UTF-8")?,
        ),
        HirKind::Class(_)
        | HirKind::Look(_)
        | HirKind::Repetition(_)
        | HirKind::Capture(_)
        | HirKind::Concat(_)
        | HirKind::Alternation(_) => None,
    })
}

/// `regex`, or if `whole_line` one that matches the lines it matches in full.
fn expression(regex: String, whole_line: bool) -> String {
    if whole_line {
        format!("^(?:{regex})$")
    } else {
        regex
    }
}

/// The regular expressions to search with, or `None` when the engines for literal text, which
/// are faster, find the same. Regular expressions that match a single string, such as
/// `foo\.bar`, become that string in `patterns`.
///
/// # Errors
///
/// Returns an error if a pattern does not parse, or needs a regular expression where an option
/// only searches for literal text.
fn expressions(
    args: &Args,
    case_mode: CaseMode,
    patterns: &mut Vec<String>,
) -> Result<Option<Vec<String>>> {
    // Flags in a pattern may turn case folding off, which literal text would lose.
    let sets_case =
        |pattern: &String| case_mode == CaseMode::AsciiInsensitive && pattern.contains("(?");
    let literals = if args.literal_patterns() {
        Some(patterns.clone())
    } else if patterns.iter().any(sets_case) {
        None
    } else {
        patterns
            .iter()
            .map(|pattern| literal(pattern))
            .collect::<Result<Option<Vec<_>>>>()?
    };
    let literal_option = [
        (args.max_errors().is_some(), "-k/--max-errors"),
        (args.overlapping(), "--overlapping"),
    ]
    .into_iter()
    .find_map(|(set, option)| set.then_some(option));
    if let Some(option) = literal_option {
        *patterns = literals.with_context(|| {
            format!("{option} searches for literal text; add -F to search for patterns as written")
        })?;
        return Ok(None);
    }
    // The literal engines find no empty text and fold the case of ASCII letters only. They do
    // find text over several lines, which only -F or -U allows.
    let suits_literal_engines = |pattern: &String| {
        !pattern.is_empty()
            && (args.literal_patterns() || !pattern.contains('\n'))
            && (case_mode == CaseMode::Sensitive || pattern.is_ascii())
    };
    if let Some(literals) = &literals {
        *patterns = literals.clone();
        if !literals.is_empty() && literals.iter().all(suits_literal_engines) {
            return Ok(None);
        }
    }
    if patterns.is_empty() {
        // An empty pattern file matches nothing.
        return Ok(Some(vec![r"[^\s\S]".to_owned()]));
    }
    let expressions = patterns.iter().map(|pattern| {
        let regex = if literals.is_some() {
            regex_syntax::escape(pattern)
        } else {
            pattern.clone()
        };
        expression(regex, args.selection().whole_line)
    });
    Ok(Some(expressions.collect()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inputs(arguments: &[&str]) -> Result<Inputs> {
        let args = Args::from_line(std::iter::once("byteseek").chain(arguments.iter().copied()))
            .expect("arguments should parse");
        Inputs::from_args(&args)
    }

    #[test]
    fn regexes_that_match_one_string_are_literal() {
        let literal = |pattern| literal(pattern).expect("the pattern parses");

        assert_eq!(literal("foo").as_deref(), Some("foo"));
        assert_eq!(literal(r"foo\.bar\(").as_deref(), Some("foo.bar("));
        assert_eq!(literal("").as_deref(), Some(""));
        assert_eq!(literal("foo.*bar"), None);
        assert_eq!(literal("a|b"), None);
        assert!(super::literal("(unclosed").is_err());
    }

    #[test]
    fn first_positional_is_the_pattern_without_e() {
        let found = inputs(&["ERROR", "-"]).expect("arguments should split");

        assert_eq!(found.patterns, ["ERROR"]);
        assert_eq!(found.inputs, [Input::Stdin]);
        assert!(!found.implicit_dir);
    }

    #[test]
    fn every_positional_is_an_input_with_e() {
        let directory = tempfile::tempdir().expect("temporary directory should be created");
        let directory_arg = directory
            .path()
            .to_str()
            .expect("temporary path should be UTF-8");

        let found = inputs(&["-e", "a", "-e", "b", directory_arg, "missing.txt"])
            .expect("arguments should split");

        assert_eq!(found.patterns, ["a", "b"]);
        assert_eq!(
            found.inputs,
            [
                Input::Dir(directory.path().to_path_buf()),
                Input::File(PathBuf::from("missing.txt"))
            ]
        );
    }

    #[test]
    fn pattern_files_add_one_pattern_per_line() {
        let mut file = tempfile::NamedTempFile::new().expect("temporary file should be created");
        io::Write::write_all(&mut file, b"alpha\nbe.ta\n").expect("patterns should write");
        let file_arg = file
            .path()
            .to_str()
            .expect("temporary path should be UTF-8");

        let regexes = inputs(&["-f", file_arg, "-"]).expect("regular expressions");
        let fixed = inputs(&["-F", "-f", file_arg, "-"]).expect("fixed strings");

        assert_eq!(regexes.patterns, ["alpha", "be.ta"]);
        assert_eq!(regexes.expressions.as_deref(), Some(&regexes.patterns[..]));
        assert_eq!(fixed.patterns, ["alpha", "be.ta"]);
        assert_eq!(fixed.expressions, None);
    }

    #[test]
    fn patterns_search_as_regexes_only_where_literal_engines_fall_short() {
        let expressions = |arguments: &[&str]| {
            inputs(arguments)
                .expect("arguments should be accepted")
                .expressions
        };
        let one = |expression: &str| Some(vec![expression.to_owned()]);

        assert_eq!(expressions(&["a+b", "-"]), one("a+b"));
        assert_eq!(expressions(&["-F", "a+b", "-"]), None);
        assert_eq!(expressions(&[r"a\+b", "-"]), None);
        assert_eq!(expressions(&["-x", "a|b", "-"]), one("^(?:a|b)$"));
        assert_eq!(expressions(&["-iF", "\u{e9}.", "-"]), one("\u{e9}\\."));
        assert_eq!(expressions(&["", "-"]), one(""));
        assert_eq!(expressions(&["--query", "a AND (b OR c)", "-"]), None);
        assert!(inputs(&["-k", "1", "a+b", "-"]).is_err());
        assert!(inputs(&["-k", "1", "-F", "a+b", "-"]).is_ok());
    }

    #[test]
    fn required_texts_leave_out_letters_with_cases_outside_of_ascii() {
        let texts = |arguments: &[&str]| {
            let found = inputs(&[arguments, &["-"]].concat()).expect("arguments should parse");
            let args =
                Args::from_line(std::iter::once("byteseek").chain(arguments.iter().copied()))
                    .expect("arguments should parse");
            let texts = found.required_texts(&args).expect("there are texts");
            texts.concat()
        };

        assert_eq!(texts(&["mutex_lock"]), b"mutex_lock");
        assert_eq!(texts(&["-i", "mutex_lock"]), b"mutex_loc");
        assert_eq!(texts(&["-i", "mask"]), b"ma");
    }
}
