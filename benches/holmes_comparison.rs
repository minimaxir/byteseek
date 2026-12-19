//! Compares byteseek and ripgrep on literal search scenarios in two similarly sized files of
//! repeated Project Gutenberg Sherlock Holmes text.
//!
//! Set `BYTESEEK_HOLMES_MEMOIRS` to the plain-text file for Project Gutenberg ebook #834
//! (https://www.gutenberg.org/files/834/834-0.txt). Set `BYTESEEK_REQUIRE_WIN=1` to require
//! byteseek to win every paired run in the original five-name scenario.

use std::env;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use byteseek::CaseMode;

#[path = "support/cli.rs"]
mod cli;
#[allow(dead_code)]
#[path = "support/scenarios.rs"]
mod scenarios;

use cli::{byteseek_path, checked_output, write_corpus};
use scenarios::{Output, match_like_byteseek};

const RUNS: usize = 32;
const BASELINE_CASE: &str = "five_holmes_names";
const NAMES: [&str; 5] = [
    "Sherlock Holmes",
    "Dr. Watson",
    "Mrs. Hudson",
    "Professor Moriarty",
    "Mycroft Holmes",
];
const SINGLE_NAME: [&str; 1] = ["Sherlock Holmes"];
const SHARED_PREFIX_NAMES: [&str; 6] = [
    "Sherlock",
    "Sherlock Holmes",
    "Holmes",
    "Dr. Watson",
    "Watson",
    "Mrs. Hudson",
];
const DENSE_WORDS: [&str; 3] = ["the", "and", "of"];
const ABSENT_NAMES: [&str; 3] = [
    "Byteseek Missing Pattern",
    "No Such Holmes Character",
    "Absent Pattern 123",
];

struct Case {
    name: &'static str,
    patterns: Vec<String>,
    case_mode: CaseMode,
    whole_word: bool,
}

impl Case {
    fn new(name: &'static str, patterns: &[&str], case_mode: CaseMode) -> Self {
        Self::from_patterns(
            name,
            patterns
                .iter()
                .map(|pattern| (*pattern).to_owned())
                .collect(),
            case_mode,
        )
    }

    fn from_patterns(name: &'static str, patterns: Vec<String>, case_mode: CaseMode) -> Self {
        Self {
            name,
            patterns,
            case_mode,
            whole_word: false,
        }
    }
}

/// One matching name plus absent literals to cross the packed searcher's 128-pattern limit.
fn large_patterns(absent_count: usize) -> Vec<String> {
    std::iter::once("Sherlock Holmes".to_owned())
        .chain((0..absent_count).map(|index| format!("absent-{index:03}")))
        .collect()
}

/// Five 961-byte literals exceed the packed searcher's 4096-byte total-pattern limit.
fn long_patterns() -> Vec<String> {
    (0..5)
        .map(|index| format!("{}{}", "Sherlock Holmes ".repeat(60), index))
        .collect()
}

fn tool_command(program: &Path, case: &Case, paths: &[&Path], ripgrep: bool) -> Command {
    let mut command = Command::new(program);
    command.args(Output::Count.flags());
    match case.case_mode {
        CaseMode::Sensitive => {}
        CaseMode::AsciiInsensitive => {
            command.arg("--ignore-case");
        }
    }
    if case.whole_word {
        command.arg("--word-regexp");
    }
    for pattern in &case.patterns {
        command.arg("--regexp").arg(pattern);
    }
    command.args(["--fixed-strings", "--threads", "1"]);
    if ripgrep {
        match_like_byteseek(&mut command);
    }
    command.args(paths);
    command
}

fn run_tool(command: Command, tool: &str) -> (Vec<u8>, Duration) {
    let start = Instant::now();
    let output = checked_output(command, tool);
    (output, start.elapsed())
}

fn compare_case(case: &Case, paths: &[&Path]) -> usize {
    println!("scenario: {}", case.name);
    let byteseek_command = || tool_command(byteseek_path(), case, paths, false);
    let ripgrep_command = || tool_command(Path::new("rg"), case, paths, true);
    let byteseek_output = checked_output(byteseek_command(), "byteseek");
    let ripgrep_output = checked_output(ripgrep_command(), "ripgrep");
    assert_eq!(
        byteseek_output, ripgrep_output,
        "byteseek and ripgrep must produce identical counts for {}",
        case.name
    );

    let mut byteseek_wins = 0_usize;
    let mut ripgrep_wins = 0_usize;
    let mut ties = 0_usize;
    for iteration in 0..RUNS {
        let (byteseek_output, byteseek_time, ripgrep_output, ripgrep_time) = if iteration % 2 == 0 {
            let (byteseek_output, byteseek_time) = run_tool(byteseek_command(), "byteseek");
            let (ripgrep_output, ripgrep_time) = run_tool(ripgrep_command(), "ripgrep");
            (byteseek_output, byteseek_time, ripgrep_output, ripgrep_time)
        } else {
            let (ripgrep_output, ripgrep_time) = run_tool(ripgrep_command(), "ripgrep");
            let (byteseek_output, byteseek_time) = run_tool(byteseek_command(), "byteseek");
            (byteseek_output, byteseek_time, ripgrep_output, ripgrep_time)
        };
        assert_eq!(
            byteseek_output,
            ripgrep_output,
            "output changed during run {} of {}",
            iteration + 1,
            case.name
        );
        println!(
            "run {:02}: byteseek {:.3} ms, ripgrep {:.3} ms",
            iteration + 1,
            byteseek_time.as_secs_f64() * 1000.0,
            ripgrep_time.as_secs_f64() * 1000.0
        );
        if byteseek_time < ripgrep_time {
            byteseek_wins += 1;
        } else if ripgrep_time < byteseek_time {
            ripgrep_wins += 1;
        } else {
            ties += 1;
        }
    }

    println!(
        "{}: byteseek wins {byteseek_wins}/{RUNS}; ripgrep wins {ripgrep_wins}/{RUNS}; ties {ties}",
        case.name
    );
    byteseek_wins
}

fn main() {
    let Some(source) = env::var_os("BYTESEEK_HOLMES_MEMOIRS") else {
        eprintln!("skipping Holmes comparison: set BYTESEEK_HOLMES_MEMOIRS to ebook #834 text");
        return;
    };
    let text = std::fs::read_to_string(source).expect("Holmes text should be readable UTF-8");
    let file_a = write_corpus("holmes_a", &text.repeat(4));
    let file_b = write_corpus("holmes_b", &format!("File B\n{}", text.repeat(4)));
    let paths = [file_a.path(), file_b.path()];
    let cases = vec![
        Case::new(BASELINE_CASE, &NAMES, CaseMode::Sensitive),
        Case::new("single_holmes_name", &SINGLE_NAME, CaseMode::Sensitive),
        Case::new(
            "five_holmes_names_ascii_insensitive",
            &NAMES,
            CaseMode::AsciiInsensitive,
        ),
        Case {
            whole_word: true,
            ..Case::new("five_holmes_names_whole_word", &NAMES, CaseMode::Sensitive)
        },
        Case {
            whole_word: true,
            ..Case::new(
                "five_holmes_names_whole_word_ascii_insensitive",
                &NAMES,
                CaseMode::AsciiInsensitive,
            )
        },
        Case::new(
            "shared_prefix_names",
            &SHARED_PREFIX_NAMES,
            CaseMode::Sensitive,
        ),
        Case::new("dense_common_words", &DENSE_WORDS, CaseMode::Sensitive),
        Case::new("absent_names", &ABSENT_NAMES, CaseMode::Sensitive),
        Case::from_patterns(
            "packed_128_patterns",
            large_patterns(127),
            CaseMode::Sensitive,
        ),
        Case::from_patterns(
            "automaton_129_patterns",
            large_patterns(128),
            CaseMode::Sensitive,
        ),
        Case::from_patterns(
            "automaton_129_patterns_ascii_insensitive",
            large_patterns(128),
            CaseMode::AsciiInsensitive,
        ),
        Case {
            whole_word: true,
            ..Case::from_patterns(
                "automaton_129_patterns_whole_word",
                large_patterns(128),
                CaseMode::Sensitive,
            )
        },
        Case::from_patterns("long_absent_patterns", long_patterns(), CaseMode::Sensitive),
    ];
    let mut baseline_byteseek_wins = 0_usize;
    for case in &cases {
        let byteseek_wins = compare_case(case, &paths);
        if case.name == BASELINE_CASE {
            baseline_byteseek_wins = byteseek_wins;
        }
    }
    if env::var_os("BYTESEEK_REQUIRE_WIN").is_some() {
        assert_eq!(
            baseline_byteseek_wins, RUNS,
            "byteseek did not win every paired run in the original scenario"
        );
    }
}
