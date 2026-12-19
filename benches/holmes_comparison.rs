//! Compares byteseek and ripgrep on five names in two similarly sized files of repeated
//! Project Gutenberg Sherlock Holmes text.
//!
//! Set `BYTESEEK_HOLMES_MEMOIRS` to the plain-text file for Project Gutenberg ebook #834
//! (https://www.gutenberg.org/files/834/834-0.txt). Set `BYTESEEK_REQUIRE_WIN=1` to require
//! byteseek to win every paired run.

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
use scenarios::{Output, Scenario, match_like_byteseek, search_command};

const RUNS: usize = 32;
const NAMES: [&str; 5] = [
    "Sherlock Holmes",
    "Dr. Watson",
    "Mrs. Hudson",
    "Professor Moriarty",
    "Mycroft Holmes",
];

fn tool_command(program: &Path, scenario: &Scenario, paths: &[&Path], ripgrep: bool) -> Command {
    let mut command = search_command(program, scenario, Output::Count.flags());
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

fn main() {
    let Some(source) = env::var_os("BYTESEEK_HOLMES_MEMOIRS") else {
        eprintln!("skipping Holmes comparison: set BYTESEEK_HOLMES_MEMOIRS to ebook #834 text");
        return;
    };
    let text = std::fs::read_to_string(source).expect("Holmes text should be readable UTF-8");
    let file_a = write_corpus("holmes_a", &text.repeat(4));
    let file_b = write_corpus("holmes_b", &format!("File B\n{}", text.repeat(4)));
    let paths = [file_a.path(), file_b.path()];
    let scenario = Scenario::new("five_holmes_names", &NAMES, CaseMode::Sensitive);

    let byteseek_command = || tool_command(byteseek_path(), &scenario, &paths, false);
    let ripgrep_command = || tool_command(Path::new("rg"), &scenario, &paths, true);
    let byteseek_output = checked_output(byteseek_command(), "byteseek");
    let ripgrep_output = checked_output(ripgrep_command(), "ripgrep");
    assert_eq!(
        byteseek_output, ripgrep_output,
        "byteseek and ripgrep must produce identical counts"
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
            "output changed during run {}",
            iteration + 1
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
        "byteseek wins {byteseek_wins}/{RUNS}; ripgrep wins {ripgrep_wins}/{RUNS}; ties {ties}"
    );
    if env::var_os("BYTESEEK_REQUIRE_WIN").is_some() {
        assert_eq!(byteseek_wins, RUNS, "byteseek did not win every paired run");
    }
}
