//! ripgrep's less common flags: more ways to choose files, and output with more detail than
//! lines.

use std::ffi::OsString;
use std::path::PathBuf;

use clap::Args;

use super::SUMMARIES;
use crate::cli::links::LinkFormat;

/// Flags that choose which files are searched, and how they are read.
#[derive(Debug, Args)]
pub struct FilterArgs {
    /// List the files that would be searched instead of searching them.
    #[arg(long, conflicts_with_all = ["patterns", "pattern_files"], help_heading = "Filter")]
    pub files: bool,
    /// List the file types -t and -T know, with their globs.
    #[arg(long, exclusive = false, help_heading = "Filter")]
    pub type_list: bool,
    /// Search what compressed files hold (gzip, bzip2, xz, lz4, lzma, brotli, zstd), using the
    /// installed tools for them.
    #[arg(short = 'z', long, help_heading = "Filter")]
    pub search_zip: bool,
    /// The encoding of files without a byte order mark, such as utf-16le or latin1; "none"
    /// searches bytes as they are [default: auto].
    #[arg(
        short = 'E',
        long,
        value_name = "ENCODING",
        help_heading = "Filter",
        hide_short_help = true
    )]
    pub encoding: Option<String>,
    /// Search the paths listed in a file, one per line; "-" reads the list from stdin.
    #[arg(
        long = "in",
        value_name = "INPUTFILE",
        help_heading = "Filter",
        hide_short_help = true
    )]
    pub path_files: Vec<PathBuf>,
    /// Like --in, with paths ended by NUL bytes.
    #[arg(
        long = "in0",
        value_name = "INPUTFILE",
        help_heading = "Filter",
        hide_short_help = true
    )]
    pub nul_path_files: Vec<PathBuf>,
    /// Exclude files matching GLOB, like -g with a leading '!'. Repeatable.
    #[arg(
        short = 'G',
        long,
        value_name = "GLOB",
        help_heading = "Filter",
        hide_short_help = true
    )]
    pub glob_not: Vec<String>,
    /// Like -g, ignoring case. Repeatable.
    #[arg(
        long,
        value_name = "GLOB",
        help_heading = "Filter",
        hide_short_help = true
    )]
    pub iglob: Vec<String>,
    /// Ignore case in every -g glob.
    #[arg(long, help_heading = "Filter", hide_short_help = true)]
    pub glob_case_insensitive: bool,
    /// Skip files larger than SIZE, such as 500K or 2M.
    #[arg(long, value_name = "SIZE", value_parser = byte_size, help_heading = "Filter",
        hide_short_help = true)]
    pub max_filesize: Option<u64>,
    /// Don't cross into other file systems.
    #[arg(long, help_heading = "Filter", hide_short_help = true)]
    pub one_file_system: bool,
    /// Define a file type, as in 'web:*.{html,css,js}'. Repeatable.
    #[arg(
        long,
        value_name = "TYPESPEC",
        help_heading = "Filter",
        hide_short_help = true
    )]
    pub type_add: Vec<String>,
    /// Remove the globs of TYPE. Repeatable.
    #[arg(
        long,
        value_name = "TYPE",
        help_heading = "Filter",
        hide_short_help = true
    )]
    pub type_clear: Vec<String>,
    /// Apply the .gitignore-style rules in a file. Repeatable.
    #[arg(
        long,
        value_name = "PATH",
        help_heading = "Filter",
        hide_short_help = true
    )]
    pub ignore_file: Vec<PathBuf>,
    /// Match the rules of ignore files without regard to case.
    #[arg(long, help_heading = "Filter", hide_short_help = true)]
    pub ignore_file_case_insensitive: bool,
    /// Don't respect .ignore and .rgignore files.
    #[arg(long, help_heading = "Filter", hide_short_help = true)]
    pub no_ignore_dot: bool,
    /// Don't respect .git/info/exclude.
    #[arg(long, help_heading = "Filter", hide_short_help = true)]
    pub no_ignore_exclude: bool,
    /// Don't respect --ignore-file.
    #[arg(long, help_heading = "Filter", hide_short_help = true)]
    pub no_ignore_files: bool,
    /// Don't respect git's global ignore file.
    #[arg(long, help_heading = "Filter", hide_short_help = true)]
    pub no_ignore_global: bool,
    /// Don't respect ignore files in parent directories.
    #[arg(long, help_heading = "Filter", hide_short_help = true)]
    pub no_ignore_parent: bool,
    /// Don't respect .gitignore files.
    #[arg(long, help_heading = "Filter", hide_short_help = true)]
    pub no_ignore_vcs: bool,
    /// Respect .gitignore files outside git repositories too.
    #[arg(long, help_heading = "Filter", hide_short_help = true)]
    pub no_require_git: bool,
}

/// Flags whose output shows more than the lines of a file, or matches that span them.
#[derive(Debug, Clone, Args)]
pub struct DetailArgs {
    /// Let matches span lines; `\n` in a pattern then matches a line's end.
    #[arg(short = 'U', long, conflicts_with_all = ["max_errors", "query"],
        help_heading = "Search")]
    pub multiline: bool,
    /// Let `.` match line ends with -U.
    #[arg(long, help_heading = "Search", hide_short_help = true)]
    pub multiline_dotall: bool,

    /// Print results as JSON Lines, in ripgrep's format.
    #[arg(long, overrides_with_all = SUMMARIES, help_heading = "Output modes")]
    pub json: bool,
    /// Print each match on its own line as PATH:LINE:COLUMN:TEXT, for editors.
    #[arg(long, help_heading = "Output modes")]
    pub vimgrep: bool,
    /// Print lines that don't match too.
    #[arg(long, overrides_with_all = ["after_context", "before_context", "context"],
        help_heading = "Output modes")]
    pub passthru: bool,
    /// Print totals of the search after its results.
    #[arg(long, help_heading = "Output modes")]
    pub stats: bool,

    /// Print TEXT in place of each match; $1 and $name stand for capture groups. Files don't
    /// change.
    #[arg(
        short = 'r',
        long,
        value_name = "TEXT",
        allow_hyphen_values = true,
        help_heading = "Output"
    )]
    pub replace: Option<String>,
    /// Omit lines longer than NUM bytes; 0 omits none. With --pretty, cut them to NUM columns;
    /// 0 cuts none, and without this option only lines of over 640 columns are cut.
    #[arg(short = 'M', long, value_name = "NUM", help_heading = "Output")]
    pub max_columns: Option<usize>,
    /// Show the start of lines that -M omits.
    #[arg(long, help_heading = "Output")]
    pub max_columns_preview: bool,
    /// Drop the whitespace that starts each line.
    #[arg(long, help_heading = "Output")]
    pub trim: bool,
    /// Show the offset in bytes of each line, or of each match with -o.
    #[arg(short = 'b', long, help_heading = "Output")]
    pub byte_offset: bool,
    /// Print TEXT between groups of lines with context instead of "--".
    #[arg(
        long,
        value_name = "TEXT",
        overrides_with = "no_context_separator",
        allow_hyphen_values = true,
        help_heading = "Output",
        hide_short_help = true
    )]
    pub context_separator: Option<String>,
    /// Print nothing between groups of lines with context.
    #[arg(
        long,
        overrides_with = "context_separator",
        help_heading = "Output",
        hide_short_help = true
    )]
    pub no_context_separator: bool,
    /// Print TEXT after the path and numbers of selected lines instead of ":".
    #[arg(
        long,
        value_name = "TEXT",
        allow_hyphen_values = true,
        help_heading = "Output",
        hide_short_help = true
    )]
    pub field_match_separator: Option<String>,
    /// Print TEXT after the path and numbers of context lines instead of "-".
    #[arg(
        long,
        value_name = "TEXT",
        allow_hyphen_values = true,
        help_heading = "Output",
        hide_short_help = true
    )]
    pub field_context_separator: Option<String>,
}

impl DetailArgs {
    /// The first flag given, if any.
    pub fn first(&self) -> Option<&'static str> {
        [
            (self.multiline, "-U/--multiline"),
            (self.json, "--json"),
            (self.vimgrep, "--vimgrep"),
            (self.passthru, "--passthru"),
            (self.stats, "--stats"),
            (self.replace.is_some(), "-r/--replace"),
            (self.line_limit().is_some(), "-M/--max-columns"),
            (self.trim, "--trim"),
            (self.byte_offset, "-b/--byte-offset"),
            (self.context_separator.is_some(), "--context-separator"),
            (self.no_context_separator, "--no-context-separator"),
            (
                self.field_match_separator.is_some(),
                "--field-match-separator",
            ),
            (
                self.field_context_separator.is_some(),
                "--field-context-separator",
            ),
        ]
        .into_iter()
        .find_map(|(given, flag)| given.then_some(flag))
    }

    /// Whether a flag finds or shows more than whether lines are limited or trimmed.
    pub fn finds_more(&self) -> bool {
        self.multiline || self.passthru || self.stats || self.replace.is_some() || self.byte_offset
    }

    /// The most bytes of a line that prints whole, if lines are limited.
    pub fn line_limit(&self) -> Option<usize> {
        self.max_columns.filter(|&most| most > 0)
    }

    /// What goes between groups of lines with context, if anything.
    pub fn context_break(&self) -> Option<&str> {
        (!self.no_context_separator).then(|| self.context_separator.as_deref().unwrap_or("--"))
    }
}

/// Flags for the look of `--pretty`.
#[derive(Debug, Args)]
pub struct LookArgs {
    /// What paths and line numbers link to with --pretty: default, none, vscode, cursor, kitty,
    /// or another name or URL that ripgrep takes, such as 'x://{path}:{line}'.
    #[arg(
        long,
        value_name = "FORMAT",
        default_value = "default",
        hide_default_value = true,
        help_heading = "Output",
        hide_short_help = true
    )]
    pub hyperlink_format: LinkFormat,
}

/// Flags accepted so that ripgrep commands and configuration files run unchanged.
#[derive(Debug, Args)]
pub struct AcceptedArgs {
    /// Don't read the configuration file that RIPGREP_CONFIG_PATH names.
    #[arg(long, help_heading = "Other", hide_short_help = true)]
    pub no_config: bool,
    /// Don't print errors about files that can't be read; the exit status still tells.
    #[arg(long, help_heading = "Other", hide_short_help = true)]
    pub no_messages: bool,
    /// Accepted; errors in ignore files are never printed.
    #[arg(long, hide = true)]
    pub no_ignore_messages: bool,
    /// Print each line as soon as it is found, as on a terminal.
    #[arg(
        long,
        overrides_with = "block_buffered",
        help_heading = "Output",
        hide_short_help = true
    )]
    pub line_buffered: bool,
    /// Print results in blocks, which is the default when output is piped.
    #[arg(
        long,
        overrides_with = "line_buffered",
        help_heading = "Output",
        hide_short_help = true
    )]
    pub block_buffered: bool,
    /// Accepted; `$` always matches before the `\r` of a CRLF line end.
    #[arg(long, hide = true)]
    pub crlf: bool,
    /// Accepted; byteseek reads files its own way.
    #[arg(long, hide = true, overrides_with = "no_mmap")]
    pub mmap: bool,
    /// Accepted; see --mmap.
    #[arg(long, hide = true, overrides_with = "mmap")]
    pub no_mmap: bool,
    /// Rejected with an explanation: PCRE2 is not included.
    #[arg(short = 'P', long, hide = true)]
    pub pcre2: bool,
    /// The regular expression engine; `default` is the only one.
    #[arg(long, value_name = "ENGINE", hide = true)]
    pub engine: Option<OsString>,
}

/// Parses a size such as `10`, `10K`, `5M`, or `1G`.
fn byte_size(size: &str) -> Result<u64, String> {
    let (number, unit) = size.split_at(size.trim_end_matches(|c: char| !c.is_ascii_digit()).len());
    let shift = match unit.to_ascii_uppercase().as_str() {
        "" => 0,
        "K" => 10,
        "M" => 20,
        "G" => 30,
        _ => return Err(format!("unknown unit `{unit}`; expected K, M, or G")),
    };
    let number: u64 = number
        .parse()
        .map_err(|_| "expected a number such as 500K".to_owned())?;
    number
        .checked_mul(1 << shift)
        .ok_or_else(|| "too large".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_take_binary_units() {
        assert_eq!(byte_size("10"), Ok(10));
        assert_eq!(byte_size("2k"), Ok(2048));
        assert_eq!(byte_size("3G"), Ok(3 << 30));
        for invalid in [
            "",
            "K",
            "5T",
            "1.5M",
            "99999999999999999999",
            "99999999999G",
        ] {
            assert!(byte_size(invalid).is_err(), "{invalid}");
        }
    }
}
