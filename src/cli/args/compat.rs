//! ripgrep's flags that turn others off, that change nothing here, or that byteseek does not
//! have, so that ripgrep commands and configuration files run or say why they can't.

use clap::{Arg, ArgAction, ArgMatches, Command};

/// Flags that undo an earlier one, with the argument they undo.
const NEGATIONS: [(&str, &str); 36] = [
    ("ignore", "no_ignore"),
    ("ignore-dot", "no_ignore_dot"),
    ("ignore-exclude", "no_ignore_exclude"),
    ("ignore-files", "no_ignore_files"),
    ("ignore-global", "no_ignore_global"),
    ("ignore-messages", "no_ignore_messages"),
    ("ignore-parent", "no_ignore_parent"),
    ("ignore-vcs", "no_ignore_vcs"),
    ("messages", "no_messages"),
    ("no-binary", "binary"),
    ("no-block-buffered", "block_buffered"),
    ("no-byte-offset", "byte_offset"),
    ("no-crlf", "crlf"),
    ("no-encoding", "encoding"),
    ("no-fixed-strings", "fixed_strings"),
    ("no-follow", "follow"),
    ("no-glob-case-insensitive", "glob_case_insensitive"),
    ("no-hidden", "hidden"),
    (
        "no-ignore-file-case-insensitive",
        "ignore_file_case_insensitive",
    ),
    ("no-include-zero", "include_zero"),
    ("no-invert-match", "invert_match"),
    ("no-json", "json"),
    ("no-line-buffered", "line_buffered"),
    ("no-max-columns-preview", "max_columns_preview"),
    ("no-multiline", "multiline"),
    ("no-multiline-dotall", "multiline_dotall"),
    ("no-one-file-system", "one_file_system"),
    ("no-pcre2", "pcre2"),
    ("no-pretty", "pretty"),
    ("no-query", "query"),
    ("no-search-zip", "search_zip"),
    ("no-sort-files", "sort_files"),
    ("no-stats", "stats"),
    ("no-text", "text"),
    ("no-trim", "trim"),
    ("require-git", "no_require_git"),
];

/// Flags that ask for what already holds, or for diagnostics.
const IGNORED: [&str; 8] = [
    "auto-hybrid-regex",
    "debug",
    "no-auto-hybrid-regex",
    "no-pcre2-unicode",
    "no-pre",
    "pcre2-unicode",
    "trace",
    "unicode",
];

/// Settings that tune ripgrep's own engine or colors.
const IGNORED_SETTINGS: [&str; 5] = [
    "colors",
    "dfa-size-limit",
    "hostname-bin",
    "hyperlink-format",
    "regex-size-limit",
];

/// Flags byteseek does not have, whether they take a value, and what to know instead.
const UNSUPPORTED: [(&str, bool, &str); 9] = [
    (
        "generate",
        true,
        "there are no completions or man page to print",
    ),
    (
        "no-unicode",
        false,
        "patterns always follow Unicode; (?-u) turns it off in a pattern",
    ),
    ("null-data", false, "lines always end with line feeds"),
    (
        "path-separator",
        true,
        "paths print with the system's separator",
    ),
    ("pcre2-version", false, "PCRE2 is not included"),
    ("pre", true, "files are never passed through a preprocessor"),
    (
        "pre-glob",
        true,
        "files are never passed through a preprocessor",
    ),
    (
        "stop-on-nonmatch",
        false,
        "-m limits the lines selected per file instead",
    ),
    (
        "max-bytes",
        true,
        "--max-filesize skips large files instead",
    ),
];

fn hidden(flag: &'static str) -> Arg {
    Arg::new(flag).long(flag).hide(true)
}

/// Adds the flags to `command`, out of its help.
pub fn accept(command: Command) -> Command {
    let command = (NEGATIONS.iter()).fold(command, |command, &(flag, undoes)| {
        command.mut_arg(undoes, |arg| arg.overrides_with(flag)).arg(
            hidden(flag)
                .action(ArgAction::SetTrue)
                .overrides_with(undoes),
        )
    });
    command
        .args(IGNORED.map(|flag| hidden(flag).action(ArgAction::SetTrue)))
        .args(IGNORED_SETTINGS.map(|flag| hidden(flag).action(ArgAction::Append)))
        .args(UNSUPPORTED.map(|(flag, takes_value, _)| {
            hidden(flag).action(if takes_value {
                ArgAction::Append
            } else {
                ArgAction::Count
            })
        }))
}

/// The first flag in `matches` that byteseek does not have, and what to know instead.
pub fn unsupported(matches: &ArgMatches) -> Option<(&'static str, &'static str)> {
    UNSUPPORTED.iter().find_map(|&(flag, takes_value, reason)| {
        let given = if takes_value {
            matches.contains_id(flag)
        } else {
            matches.get_count(flag) > 0
        };
        given.then_some((flag, reason))
    })
}
