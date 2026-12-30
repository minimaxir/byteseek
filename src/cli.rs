//! The `byteseek` command line: literal, fuzzy, boolean, and structured search with ripgrep's
//! options, shared by the `byteseek` binary and the Python package's console script.

pub(crate) mod args;
mod changed;
mod decode;
mod detail;
mod diagnostics;
mod fit;
mod index;
mod inputs;
mod json_lines;
mod layout;
mod pieces;
mod pretty;
mod printer;
mod records;
mod report;
mod search;
pub(crate) mod style;
mod walk;

use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail};

use crate::cli::args::{Args, Mode};
use crate::cli::detail::Detail;
use crate::cli::diagnostics::Diagnostics;
use crate::cli::inputs::{Input, Inputs};
use crate::cli::pretty::{Pretty, Tally, shown_pattern};
use crate::cli::printer::Printer;
use crate::cli::records::Fields;
use crate::cli::report::Report;
use crate::cli::search::{FileSearcher, FormatSearchers};
use crate::cli::style::Theme;
use crate::cli::walk::Walker;
use crate::{
    CaseMode, SearchConfig, SearchError, Searcher, StructuredMode, StructuredPredicateHandling,
    unshadowed,
};

/// Exit status when a line was selected, or for `--help` and `--version`.
const SUCCESS: u8 = 0;
/// Exit status when nothing was selected.
const NO_MATCH: u8 = 1;
/// Exit status after an error.
const ERROR: u8 = 2;

/// Runs the `byteseek` command line, writing results to standard output and diagnostics to
/// standard error.
///
/// Unlike a process's `main`, it never exits the process, so it can run inside another
/// program such as the Python interpreter. Settings that belong to the whole process stay
/// with the first call: the size of Rayon's global thread pool, which a later `--threads`
/// cannot change, and how diagnostics are formatted.
///
/// # Arguments
///
/// * `args` - The command line, starting with the program name, as `std::env::args_os`
///   gives it
///
/// # Returns
///
/// ripgrep's exit status: 0 if a line was selected, 1 if none was, and 2 after an error,
/// including invalid arguments. `--help` and `--version` return 0.
///
/// # Examples
///
/// ```no_run
/// let status = byteseek::cli::run(["byteseek", "--count", "error", "app.log"]);
/// std::process::exit(status.into());
/// ```
pub fn run<I, T>(args: I) -> u8
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    // A later call in the same process keeps the subscriber the first one installed.
    let _ = tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .event_format(Diagnostics {
            color: style::colors_stderr(),
        })
        .try_init();
    let args = match parse(args.into_iter().map(Into::into).collect()) {
        Ok(args) => args,
        Err(usage) => return usage_status(&usage),
    };
    // Rust only flushes standard output when a Rust `main` returns, so flush a last line
    // without a newline, such as `--null` output, before an embedding process exits.
    let outcome = search(&args).and_then(|status| {
        io::stdout().flush()?;
        Ok(status)
    });
    match outcome {
        Ok(status) => status,
        // A closed pipe, as in `byteseek ... | head`, ends the search normally.
        Err(error) if is_broken_pipe(&error) => SUCCESS,
        Err(error) => match error.downcast_ref::<clap::Error>() {
            Some(usage) => usage_status(usage),
            None => {
                tracing::error!("{error:#}");
                ERROR
            }
        },
    }
}

/// Parses `command_line`, after the arguments in the configuration file that ripgrep reads: one
/// per line of the file that `RIPGREP_CONFIG_PATH` names, but for comments that start with `#`.
fn parse(command_line: Vec<OsString>) -> Result<Args, clap::Error> {
    let config = env::var_os("RIPGREP_CONFIG_PATH").filter(|path| !path.is_empty());
    let args = Args::from_line(&command_line);
    let Some(config) = config.map(PathBuf::from) else {
        return args;
    };
    if args.is_ok_and(|args| args.no_config()) {
        return Args::from_line(command_line);
    }
    let settings = match fs::read_to_string(&config) {
        Ok(settings) => settings,
        Err(error) => {
            tracing::warn!("{}: configuration not read: {error}", config.display());
            return Args::from_line(command_line);
        }
    };
    let settings = (settings.lines().map(str::trim))
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(OsString::from);
    let mut command_line = command_line.into_iter();
    let program = command_line.next();
    Args::from_line(program.into_iter().chain(settings).chain(command_line)).inspect_err(|error| {
        if error.use_stderr() {
            tracing::warn!("{} adds arguments; --no-config skips it", config.display());
        }
    })
}

/// Prints a usage error, help, or version as `clap::Error::exit` does, without exiting.
fn usage_status(usage: &clap::Error) -> u8 {
    // Like `exit`, a closed output stream leaves only the status to report.
    let _ = usage.print();
    if usage.use_stderr() { ERROR } else { SUCCESS }
}

fn is_broken_pipe(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<io::Error>()
            .is_some_and(|io_error| io_error.kind() == io::ErrorKind::BrokenPipe)
    })
}

fn search(args: &Args) -> Result<u8> {
    let started = Instant::now();
    if let Some(threads) = args.threads() {
        let mut pool = rayon::ThreadPoolBuilder::new().num_threads(threads.get());
        if threads.get() == 1 {
            // Searches then run inline on this thread instead of waking a worker.
            pool = pool.use_current_thread();
        }
        pool.build_global()
            .context("failed to start worker threads")?;
    }

    if args.wants_pcre2() {
        bail!(
            "PCRE2 (-P) is not included; patterns have the syntax of ripgrep's default engine, \
             without lookaround and backreferences"
        );
    }
    if args.filter().type_list {
        walk::list_types(args)?;
        return Ok(SUCCESS);
    }
    let inputs = Inputs::from_args(args)?;
    if args.filter().files {
        let (found, errored) = walk::list_files(args, &inputs)?;
        return Ok(exit_status(found, errored, args.printing().mode));
    }
    if inputs.expressions.is_none()
        && inputs.case_mode == CaseMode::AsciiInsensitive
        && inputs.patterns.iter().any(|p| !p.is_ascii())
    {
        tracing::warn!("this kind of search only ignores the case of ASCII letters");
    }
    let builder = SearchConfig::builder()
        .case_mode(inputs.case_mode)
        .regex(inputs.expressions.is_some())
        .whole_word(args.word())
        .max_edit_distance(args.max_errors())
        .boolean_queries(args.query())
        .overlapping(args.overlapping())
        .structured_mode(args.structured_mode())
        .structured_predicate_handling(args.predicate_handling());
    // As in ripgrep, the pattern given first wins among matches that start together, but any
    // pattern that spans a whole line selects it.
    let earliest_wins = inputs.expressions.is_none()
        && !inputs.infers_format
        && args.structured_mode().is_none()
        && !args.query()
        && !args.overlapping()
        && args.max_errors().is_none()
        && !args.selection().whole_line;
    let config = SearchConfig {
        earliest_word_wins: earliest_wins,
        ..builder.build()
    };
    let any_line = [String::new()];
    let searched = match &inputs.expressions {
        // Only detailed output has matches that span lines, and it finds them itself.
        Some(_) if args.detail().is_some_and(|detail| detail.multiline) => &any_line[..],
        Some(expressions) => expressions,
        None => &inputs.patterns,
    };
    let invalid = |error| match error {
        SearchError::InvalidStructuredPattern { index, message } => {
            anyhow!("invalid pattern `{}`: {message}", inputs.patterns[index])
        }
        SearchError::InvalidBooleanPattern { index, message } => {
            anyhow!("invalid query `{}`: {message}", inputs.patterns[index])
        }
        error => anyhow::Error::new(error).context("invalid pattern"),
    };
    let searcher = if earliest_wins && !args.word() {
        Searcher::new(unshadowed(searched, inputs.case_mode), config)
    } else {
        Searcher::new(searched, config)
    }
    .map_err(invalid)?;
    let formats = inputs
        .infers_format
        .then(|| {
            FormatSearchers::new(|mode| {
                Searcher::new(
                    &inputs.patterns,
                    builder.structured_mode(Some(mode)).build(),
                )
            })
        })
        .transpose()
        .map_err(invalid)?;
    let structured = args.structured_mode().is_some() || formats.is_some();
    if !structured && args.predicate_handling() == StructuredPredicateHandling::Error {
        bail!("--strict needs structured patterns: start one with $. or $[, or pass --parse");
    }

    let mut printing = args.printing();
    if let Some(flag) = args.line_flag().filter(|_| structured) {
        let hint = if flag == "-v/--invert-match" {
            "; compare with != or !~ instead"
        } else {
            ""
        };
        bail!("{flag} doesn't work with structured patterns, which select values, not lines{hint}");
    }
    // Output that tells how often each pattern matched counts matches inside others' too.
    let overlaps =
        (args.pretty() || args.report().is_some()) && !structured && inputs.patterns.len() > 1;
    let each = (searched.iter())
        .filter(|_| overlaps && !args.selection().invert)
        .map(|pattern| Searcher::new([pattern], builder.build()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(invalid)?;
    let names: Vec<String> = (inputs.typed.iter())
        .map(|pattern| shown_pattern(pattern).into_owned())
        .collect();
    // Counts and paths have no more detail, unless matches differ or totals follow.
    let prints_lines = matches!(printing.mode, Mode::Lines | Mode::OnlyMatching);
    let detail = (args.detail())
        .filter(|detail| prints_lines || detail.multiline || detail.json || detail.stats)
        .map(|detail| {
            // Only the searcher finds fuzzy matches and boolean queries.
            let regex = args.max_errors().is_none() && !args.query();
            let expressions = regex.then(|| inputs.as_expressions(args.selection().whole_line));
            Detail::new(detail, expressions, (searcher.config(), overlaps))
        })
        .transpose()?;
    let values = (args.pretty() && structured)
        .then(|| Searcher::new(&inputs.patterns, builder.structured_mode(None).build()).ok())
        .flatten();
    let fields = if (args.pretty() || args.report().is_some()) && structured {
        Fields::new(&inputs.patterns, inputs.infers_format, |patterns, mode| {
            let mode = mode
                .or(args.structured_mode())
                .or(Some(StructuredMode::Json));
            Searcher::new(patterns, builder.structured_mode(mode).build())
        })
        .map_err(invalid)?
    } else {
        None
    };
    let terminal = io::stdout().is_terminal();
    let theme = if args.report().is_some() || (args.pretty() && printing.mode != Mode::Quiet) {
        Theme::for_stdout(args.color(), io::stdout().is_terminal())
    } else {
        Theme::default()
    };
    let searches_several = inputs.inputs.len() > 1
        || inputs
            .inputs
            .iter()
            .any(|input| matches!(input, Input::Dir(_)));
    let width = terminal
        .then(terminal_size::terminal_size)
        .flatten()
        .map(|(width, _)| usize::from(width.0));
    if let Some(sections) = args.section_like_pattern(&inputs.patterns) {
        tracing::warn!("searching for `{sections}`; to choose tables, pass --report={sections}");
    }
    let report = (args.report())
        .map(|sections| {
            Report::new(
                sections,
                args.top(),
                &inputs.typed,
                structured,
                (&theme, width, args.line_look().0),
            )
        })
        .transpose()?;
    let pretty = (args.pretty() && report.is_none()).then(|| Pretty {
        theme: &theme,
        width,
        limit: args.line_look().0,
        trim: args.line_look().1,
        several: searches_several,
        numbers: printing.line_number,
        columns: printing.column,
        headings: printing.with_filename != Some(false),
        values: values.as_ref(),
    });
    if let Some(pretty) = &pretty {
        printing.with_filename = Some(pretty.headings);
        printing.heading = pretty.headings;
    }
    let tally = Tally::new(inputs.patterns.len());
    let files = FileSearcher {
        searcher: &searcher,
        selection: args.selection(),
        mode: printing.mode,
        include_zero: printing.include_zero,
        context: (printing.before, printing.after),
        printer: Printer {
            with_filename: printing.with_filename.unwrap_or(searches_several),
            heading: printing.heading,
            line_number: printing.line_number,
            column: printing.column,
            null: printing.null,
            color: printing.color,
        },
        pretty,
        each: &each,
        fields: fields.as_ref(),
        tally: pretty.is_some().then_some(&tally),
        structured,
        formats: formats.as_ref(),
        detail: detail.as_ref(),
        report: report.as_ref(),
        line_local: !inputs.patterns.iter().any(|pattern| pattern.contains('\n')),
    };
    let (matched, errored) = Walker::new(files, args, &inputs)?.run(&inputs)?;
    if let Some(report) = report {
        let mut out = io::BufWriter::new(io::stdout().lock());
        report.print(&mut out)?;
        out.flush()?;
    }
    if let Some(pretty) = pretty.filter(|_| printing.mode != Mode::Quiet) {
        let mut summary = Vec::new();
        if matched {
            summary.push(b'\n');
        }
        pretty.summary(
            &mut summary,
            &tally,
            &names,
            started.elapsed(),
            (printing.mode, structured),
        );
        io::stdout().lock().write_all(&summary)?;
    }
    if let Some(detail) = &detail {
        detail.write_totals(&mut io::stdout().lock(), started)?;
    }
    Ok(exit_status(matched, errored, printing.mode))
}

/// ripgrep's exit status: 2 after an error unless `--quiet` found a match, else 0 if a line
/// was selected and 1 if none was.
fn exit_status(matched: bool, errored: bool, mode: Mode) -> u8 {
    if errored && !(mode == Mode::Quiet && matched) {
        ERROR
    } else if matched {
        SUCCESS
    } else {
        NO_MATCH
    }
}

#[cfg(test)]
mod tests {
    use clap::error::ErrorKind;
    use tempfile::NamedTempFile;

    use super::*;

    /// Runs `--quiet` so a selected line prints nothing, only setting the status.
    fn quiet_search(pattern: &str, text: &str) -> u8 {
        let mut file = NamedTempFile::new().expect("create a temporary file");
        file.write_all(text.as_bytes())
            .expect("write the temporary file");
        run([
            OsString::from("byteseek"),
            "--quiet".into(),
            pattern.into(),
            file.path().into(),
        ])
    }

    #[test]
    fn run_returns_statuses_instead_of_exiting() {
        assert_eq!(quiet_search("beta", "alpha\nbeta\n"), SUCCESS);
        assert_eq!(quiet_search("gamma", "alpha\nbeta\n"), NO_MATCH);
        assert_eq!(run(["byteseek", "--no-such-flag"]), ERROR);
        // The diagnostics subscriber from the first run stays installed.
        assert_eq!(quiet_search("alpha", "alpha\n"), SUCCESS);
    }

    #[test]
    fn usage_status_follows_where_clap_prints() {
        assert_eq!(
            usage_status(&clap::Error::new(ErrorKind::DisplayVersion)),
            SUCCESS
        );
        assert_eq!(
            usage_status(&clap::Error::new(ErrorKind::UnknownArgument)),
            ERROR
        );
    }

    #[test]
    fn broken_pipe_is_found_under_context() {
        let closed = anyhow::Error::from(io::Error::from(io::ErrorKind::BrokenPipe));
        assert!(is_broken_pipe(&closed.context("writing results")));
        let missing = anyhow::Error::from(io::Error::from(io::ErrorKind::NotFound));
        assert!(!is_broken_pipe(&missing));
    }

    #[test]
    fn exit_status_matches_ripgrep() {
        assert_eq!(exit_status(true, false, Mode::Lines), SUCCESS);
        assert_eq!(exit_status(false, false, Mode::Lines), NO_MATCH);
        assert_eq!(exit_status(true, true, Mode::Lines), ERROR);
        assert_eq!(exit_status(true, true, Mode::Quiet), SUCCESS);
        assert_eq!(exit_status(false, true, Mode::Quiet), ERROR);
    }
}
