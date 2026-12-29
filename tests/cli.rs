//! End-to-end checks of the `byteseek` binary's ripgrep-compatible behavior.
#![cfg(feature = "cli")]

use std::fs::{self, File};
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

/// A directory tree with an ignored file, a hidden file, and a binary file. The empty `.git`
/// directory makes `.gitignore` apply, as it would in a repository.
fn fixture() -> tempfile::TempDir {
    let root = tempfile::tempdir().expect("temporary directory should be created");
    let write = |relative: &str, contents: &[u8]| {
        let path = root.path().join(relative);
        fs::create_dir_all(path.parent().expect("fixture paths have parents"))
            .expect("fixture directories should be created");
        fs::write(path, contents).expect("fixture file should be written");
    };
    fs::create_dir(root.path().join(".git")).expect("fixture .git should be created");
    write(".gitignore", b"ignored.log\n");
    write("app.log", b"INFO ready\nERROR failed\nerror lower\n");
    write("src/lib.rs", b"// ERROR in code\nfn ok() {}\n");
    write("ignored.log", b"ERROR ignored\n");
    write(".hidden/secret.log", b"ERROR hidden\n");
    write("blob.bin", b"ERROR\0binary\n");
    root
}

fn byteseek(root: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_byteseek"))
        .args(arguments)
        .current_dir(root)
        .stdin(Stdio::null())
        .output()
        .expect("byteseek should run")
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).expect("stdout should be UTF-8")
}

#[test]
fn searches_the_current_directory_like_ripgrep() {
    let root = fixture();

    let output = byteseek(root.path(), &["--sort", "path", "ERROR"]);

    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        stdout(&output),
        "app.log:ERROR failed\nsrc/lib.rs:// ERROR in code\n"
    );
}

/// Sets the modification time of the fixture file at `relative` to `seconds` after the epoch.
fn set_modified(root: &Path, relative: &str, seconds: u64) {
    File::options()
        .write(true)
        .open(root.join(relative))
        .and_then(|file| file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)))
        .expect("the modification time should be set");
}

#[test]
fn recent_sort_prints_the_latest_change_first_and_is_the_pretty_default() {
    let root = fixture();
    fs::write(root.path().join("src/main.rs"), "// ERROR in main\n").expect("file is written");
    // The fixture's `.git` is empty, so every file is ordered by its modification time.
    set_modified(root.path(), "app.log", 1_000);
    set_modified(root.path(), "src/main.rs", 2_000);
    set_modified(root.path(), "src/lib.rs", 2_000);

    let files = byteseek(root.path(), &["--sort", "recent", "-l", "ERROR"]);
    let lines = byteseek(root.path(), &["--sort", "recent", "-j1", "ERROR"]);
    let pretty = byteseek(root.path(), &["-p", "-l", "ERROR"]);

    assert_eq!(stdout(&files), "src/lib.rs\nsrc/main.rs\napp.log\n");
    assert_eq!(
        stdout(&lines),
        "src/lib.rs:// ERROR in code\nsrc/main.rs:// ERROR in main\napp.log:ERROR failed\n"
    );
    assert!(
        stdout(&pretty).starts_with("src/lib.rs\nsrc/main.rs\napp.log\n\n"),
        "{}",
        stdout(&pretty)
    );
}

#[test]
fn filters_lift_with_flags() {
    let root = fixture();

    let output = byteseek(root.path(), &["--sort", "path", "-uu", "-l", "ERROR"]);

    assert_eq!(
        stdout(&output),
        ".hidden/secret.log\napp.log\nignored.log\nsrc/lib.rs\n"
    );
}

#[test]
fn named_files_print_without_paths_and_binary_files_print_a_notice() {
    let root = fixture();

    let lines = byteseek(root.path(), &["-n", "-i", "error", "app.log"]);
    let binary = byteseek(root.path(), &["ERROR", "blob.bin"]);

    assert_eq!(stdout(&lines), "2:ERROR failed\n3:error lower\n");
    assert_eq!(
        stdout(&binary),
        "binary file matches (found \"\\0\" byte around offset 5)\n"
    );
}

#[test]
fn columns_and_nul_terminated_paths_follow_ripgrep() {
    let root = fixture();

    let columns = byteseek(root.path(), &["--sort", "path", "--column", "ERROR"]);
    let paths = byteseek(root.path(), &["--sort", "path", "-0", "-l", "ERROR"]);

    assert_eq!(
        stdout(&columns),
        "app.log:2:1:ERROR failed\nsrc/lib.rs:1:4:// ERROR in code\n"
    );
    assert_eq!(stdout(&paths), "app.log\0src/lib.rs\0");
}

#[test]
fn exit_status_follows_ripgrep() {
    let root = fixture();

    let missing = byteseek(root.path(), &["nothing-matches-this"]);
    let error = byteseek(root.path(), &["ERROR", "no-such-file"]);
    let regex = byteseek(root.path(), &["ERR.R"]);
    let invalid = byteseek(root.path(), &["ERR(R"]);

    assert_eq!(missing.status.code(), Some(1));
    assert!(missing.stdout.is_empty());
    assert_eq!(error.status.code(), Some(2));
    assert_eq!(regex.status.code(), Some(0));
    assert_eq!(invalid.status.code(), Some(2));
    assert_eq!(
        byteseek(root.path(), &["-F", "ERR.R"]).status.code(),
        Some(1)
    );
}

#[test]
fn reads_piped_stdin_without_paths() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_byteseek"))
        .args(["-c", "ERROR"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("byteseek should start");
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(b"ERROR one\nok\nERROR two\n")
        .expect("stdin should be written");

    let output = child.wait_with_output().expect("byteseek should finish");

    assert_eq!(stdout(&output), "2\n");
}

#[test]
fn structured_search_prints_document_paths() {
    let root = fixture();
    fs::write(
        root.path().join("event.json"),
        br#"{"user":{"name":"alice"},"latency_ms":912}"#,
    )
    .expect("JSON should be written");

    let output = byteseek(
        root.path(),
        &["--parse", "json", "$.latency_ms > 500", "event.json"],
    );

    assert_eq!(stdout(&output), "$.latency_ms:912\n");
}

#[test]
fn structured_equality_predicates_need_spaces_or_double_equals() {
    let root = fixture();
    fs::write(
        root.path().join("users.json"),
        br#"[{"user":{"name":"alice","vip":true}},{"user":{"name":"bob","vip":false}}]"#,
    )
    .expect("JSON should be written");
    let search = |pattern| {
        stdout(&byteseek(
            root.path(),
            &["--parse", "json", pattern, "users.json"],
        ))
    };

    assert_eq!(search("$.user.vip == true"), "$[0].user.vip:true\n");
    assert_eq!(search("$.user.name = \"bob\""), "$[1].user.name:\"bob\"\n");
    assert_eq!(search("$.user.vip=true"), "");
    assert_eq!(search("$[1].user.name=bob"), "$[1].user.name:\"bob\"\n");
}

#[test]
fn pretty_output_heads_matches_and_sums_up_without_escapes_when_piped() {
    let root = fixture();
    // 2026-03-18 10:15:00 UTC. The fixture's `.git` is empty, so no file has a commit.
    for relative in ["app.log", "src/lib.rs"] {
        set_modified(root.path(), relative, 1_773_828_900);
    }

    let output = Command::new(env!("CARGO_BIN_EXE_byteseek"))
        .args(["-p", "ERROR"])
        .current_dir(root.path())
        .env("TZ", "UTC")
        .stdin(Stdio::null())
        .output()
        .expect("byteseek should run");
    let text = stdout(&output);

    assert_eq!(output.status.code(), Some(0));
    assert!(
        text.starts_with(
            "app.log  1 match, modified 2026-03-18 10:15\n  2 \u{258e} ERROR failed\n\n\
             src/lib.rs  1 match, modified 2026-03-18 10:15\n\
             \x20 1 \u{258e} // ERROR in code\n\n\
             2 matches in both files\n"
        ),
        "{text}"
    );
    assert!(!text.contains('\x1b'));
}

#[test]
fn pretty_output_keeps_its_layout_with_flags_that_change_lines() {
    let root = tempfile::tempdir().expect("a directory should be created");
    let text = "    fn main() {\n        run();\n    }\nfn main() {}\nfn main() {}\n";
    fs::write(root.path().join("a.rs"), text).expect("text should be written");
    let search = |args: &[&str]| {
        let args = [&["-p", "--sort=path"], args, &["a.rs"]].concat();
        let text = stdout(&byteseek(root.path(), &args));
        let (heading, rest) = text.split_once('\n').expect("a heading should be written");
        assert!(heading.starts_with("a.rs  modified"), "{heading}");
        rest.to_owned()
    };

    assert_eq!(
        search(&["-U", r"main\(\) \{\n[^}]*\}"]),
        "  1 \u{258e}     fn main() {\n  2 \u{258e}         run();\n  3 \u{258e}     }\n\n1 match on 3 lines\n"
    );
    assert_eq!(
        search(&["-r", "go", "run"]),
        "  2 \u{258e}         go();\n\n1 match\n"
    );
    assert_eq!(
        search(&["-m1", "-C4", "--trim", "main"]),
        "  1 \u{258e} fn main() {\n  2   run();\n  3   }\n  4   fn main() {}\n  5   fn main() {}\n\n1 match\n"
    );
    assert_eq!(
        search(&["-bo", "-e", "main", "-e", "main..", "-m1"]),
        "1:7 \u{258e} main\n    \u{258e} main()\n\n2 matches on 1 line\nmain  1    main..  1\n"
    );
}

#[test]
fn usage_and_file_errors_are_labeled_on_stderr() {
    let root = fixture();

    let missing_pattern = byteseek(root.path(), &[]);
    let missing_file = byteseek(root.path(), &["-p", "ERROR", "app.log", "missing.txt"]);
    let stderr = |output: &Output| String::from_utf8_lossy(&output.stderr).into_owned();

    assert_eq!(missing_pattern.status.code(), Some(2));
    assert!(
        stderr(&missing_pattern).starts_with("error: no pattern given\n\nUsage: byteseek"),
        "{}",
        stderr(&missing_pattern)
    );
    assert_eq!(missing_file.status.code(), Some(2));
    assert!(stderr(&missing_file).starts_with("error: missing.txt: "));
    assert!(stdout(&missing_file).ends_with("\n1 match, 1 error\n"));
}

/// One service described in each structured format, beside text that mentions the same key.
fn structured_fixture() -> tempfile::TempDir {
    let root = tempfile::tempdir().expect("temporary directory should be created");
    for (relative, contents) in [
        ("api.json", "{\"name\": \"api\", \"replicas\": 3}\n"),
        (
            "events.jsonl",
            "{\"name\": \"deploy\"}\n{\"name\": \"rollback\"}\n",
        ),
        ("web.yml", "name: web\nreplicas: 1\n"),
        ("worker.toml", "name = \"worker\"\nreplicas = 2\n"),
        ("notes.txt", "name: notes\n"),
    ] {
        fs::write(root.path().join(relative), contents).expect("fixture file should be written");
    }
    root
}

#[test]
fn structured_patterns_parse_each_file_in_the_format_its_extension_names() {
    let root = structured_fixture();

    let output = byteseek(root.path(), &["--sort", "path", "$.replicas >= 2"]);

    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        stdout(&output),
        "api.json:$.replicas:3\nworker.toml:$.replicas:2\n"
    );
    let lines = byteseek(root.path(), &["--sort", "path", "$.name"]);
    assert_eq!(
        stdout(&lines),
        "api.json:$.name:\"api\"\nevents.jsonl:$.name:\"deploy\"\nevents.jsonl:$.name:\"rollback\"\n\
         web.yml:$.name:web\nworker.toml:$.name:\"worker\"\n"
    );
}

#[test]
fn inferred_structured_presence_does_not_match_literal_text() {
    let root = structured_fixture();
    fs::write(root.path().join("literal.json"), br#"{"value":"$.name"}"#)
        .expect("literal JSON should be written");

    let output = byteseek(root.path(), &["-l", "$.name", "api.json", "literal.json"]);

    assert_eq!(output.status.code(), Some(0));
    assert_eq!(stdout(&output), "api.json\n");
}

#[test]
fn parse_walks_only_files_of_its_format_unless_globs_choose() {
    let root = structured_fixture();

    let yaml = byteseek(
        root.path(),
        &["--sort", "path", "--parse", "yaml", "-c", "$.name"],
    );
    let chosen = byteseek(root.path(), &["--parse", "yaml", "-g", "*.txt", "$.name"]);

    assert_eq!(yaml.status.code(), Some(0));
    assert_eq!(stdout(&yaml), "web.yml:1\n");
    assert_eq!(stdout(&chosen), "notes.txt:$.name:notes\n");
}

#[test]
fn structured_patterns_need_a_format_for_files_without_a_known_extension() {
    let root = structured_fixture();

    let output = byteseek(root.path(), &["$.name", "notes.txt"]);
    let literal = byteseek(root.path(), &["-F", "-c", "$.name", "notes.txt"]);

    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("pass --parse"));
    assert_eq!(literal.status.code(), Some(1));
}

#[test]
fn strict_predicates_work_with_inferred_formats_and_need_structured_patterns() {
    let root = structured_fixture();

    let strict = byteseek(root.path(), &["--strict", "$.name > 1", "api.json"]);
    let plain = byteseek(root.path(), &["--strict", "name", "notes.txt"]);

    assert_eq!(strict.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&strict.stderr).contains("numeric"));
    assert_eq!(plain.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&plain.stderr).contains("--strict needs structured patterns"));
}

#[test]
fn regexes_and_their_options_follow_ripgrep() {
    let root = fixture();
    let found = |arguments: &[&str]| {
        let output = byteseek(root.path(), arguments);
        assert_eq!(output.status.code(), Some(0), "{arguments:?}");
        stdout(&output)
    };

    assert_eq!(
        found(&["-n", r"^\w+ [fr]", "app.log"]),
        "1:INFO ready\n2:ERROR failed\n"
    );
    assert_eq!(found(&["-o", "ERR|low", "app.log"]), "ERR\nlow\n");
    assert_eq!(found(&["-F", "-c", "R", "app.log"]), "1\n");
    assert_eq!(
        found(&[r"(\w+) (\w+)", "-r", "$2 $1", "-m1", "app.log"]),
        "ready INFO\n"
    );
    fs::write(root.path().join("end.txt"), "abc").expect("text should be written");
    assert_eq!(found(&["-o", "-r", "", "abc", "end.txt"]), "\n");
    assert_eq!(found(&["-r", "", "abc", "end.txt"]), "\n");
    assert_eq!(
        found(&["--vimgrep", "ERROR", "app.log"]),
        "app.log:2:1:ERROR failed\n"
    );
    assert_eq!(found(&["-U", "-c", r"ready\nERROR", "app.log"]), "1\n");
    assert_eq!(found(&["-b", "-o", "failed", "app.log"]), "17:failed\n");
    assert!(found(&["--stats", "ERROR", "app.log"]).contains("1 matched lines\n"));
    let json = found(&["--json", "ERROR", "app.log"]);
    assert!(json.contains(r#""submatches":[{"match":{"text":"ERROR"},"start":0,"end":5}]"#));
}

#[test]
fn files_and_types_list_without_a_pattern() {
    let root = fixture();

    let files = byteseek(root.path(), &["--files", "--sort", "path"]);
    let unsorted = stdout(&byteseek(root.path(), &["--files"]));
    let mut found: Vec<&str> = unsorted.lines().collect();
    found.sort_unstable();
    let rust = byteseek(root.path(), &["--files", "-t", "rust"]);
    let types = byteseek(root.path(), &["--type-list"]);

    assert_eq!(stdout(&files), "app.log\nblob.bin\nsrc/lib.rs\n");
    assert_eq!(found, ["app.log", "blob.bin", "src/lib.rs"]);
    assert_eq!(stdout(&rust), "src/lib.rs\n");
    assert!(stdout(&types).contains("\nrust: *.rs\n"));
}

#[test]
fn structured_wildcards_and_alternatives_select_values() {
    let root = structured_fixture();
    fs::write(
        root.path().join("jobs.json"),
        "{\"jobs\": [\n  {\"id\": 1, \"tag\": \"a\"},\n  {\"id\": 2, \"tag\": \"b\"}\n]}\n",
    )
    .expect("fixture file should be written");
    let found = |arguments: &[&str]| stdout(&byteseek(root.path(), arguments));

    assert_eq!(
        found(&["$.jobs[*].id", "jobs.json"]),
        "$.jobs[0].id:1\n$.jobs[1].id:2\n"
    );
    assert_eq!(found(&["$..tag=b", "jobs.json"]), "$.jobs[1].tag:\"b\"\n");
    assert_eq!(
        found(&["$.id > 1 OR $.tag =~ ^a", "jobs.json"]),
        "$.jobs[0].tag:\"a\"\n$.jobs[1].id:2\n"
    );
    // A value that spans lines prints on one.
    assert_eq!(
        found(&["-n", "$.jobs", "jobs.json"]),
        "1:$.jobs:[ {\"id\": 1, \"tag\": \"a\"}, {\"id\": 2, \"tag\": \"b\"} ]\n"
    );
}

#[test]
fn structured_mistakes_are_explained() {
    let root = structured_fixture();
    fs::write(
        root.path().join("cut.jsonl"),
        "{\"a\": 1}\n{oops\n{\"a\": 3}\n",
    )
    .expect("fixture file should be written");

    for (arguments, expected) in [
        (&["$.a >", "api.json"][..], "a value is missing"),
        (&["$.a[1:2]", "api.json"], "invalid pattern `$.a[1:2]`"),
        (&["-v", "$.a", "api.json"], "compare with != or !~"),
        (&["-C1", "$.a", "api.json"], "select values, not lines"),
        (
            &["--report=paths", "name", "api.json"],
            "need structured patterns",
        ),
    ] {
        let output = byteseek(root.path(), arguments);
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert_eq!(output.status.code(), Some(2), "{arguments:?}");
        assert!(stderr.contains(expected), "{arguments:?}: {stderr}");
    }
    let salvaged = byteseek(root.path(), &["$.a > 0", "cut.jsonl"]);
    assert_eq!(salvaged.status.code(), Some(2));
    assert_eq!(stdout(&salvaged), "$.a:1\n$.a:3\n");
    assert!(String::from_utf8_lossy(&salvaged.stderr).contains("line 2 is not valid JSON"));
}

#[test]
fn structured_counts_keep_fallbacks_and_format_semantics() {
    let root = tempfile::tempdir().expect("temporary directory should be created");
    for (relative, contents) in [
        ("event.json", r#"{"id":1,"nested":{"id":2}}"#),
        ("events.jsonl", "{\"id\":1}\nnot json\n{\"id\":2}\n"),
        ("alias.yml", "base: &base\n  id: 1\ncopy: *base\n"),
        ("items.toml", "[[items]]\nid = 1\n[[items]]\nid = 2\n"),
    ] {
        fs::write(root.path().join(relative), contents).expect("fixture file should be written");
    }

    let json = byteseek(
        root.path(),
        &["--parse", "json", "--count", "$..id", "event.json"],
    );
    assert_eq!(json.status.code(), Some(0));
    assert_eq!(stdout(&json), "2\n");
    assert!(json.stderr.is_empty());

    let broken = byteseek(
        root.path(),
        &["--parse", "json", "--count", "$..id", "events.jsonl"],
    );
    assert_eq!(broken.status.code(), Some(2));
    assert_eq!(stdout(&broken), "2\n");
    assert!(String::from_utf8_lossy(&broken.stderr).contains("line 2 is not valid JSON"));

    let capped = byteseek(
        root.path(),
        &[
            "--parse",
            "json",
            "--count",
            "--max-count",
            "1",
            "$..id",
            "event.json",
        ],
    );
    assert_eq!(capped.status.code(), Some(0));
    assert_eq!(stdout(&capped), "1\n");

    let alias = byteseek(
        root.path(),
        &["--parse", "yaml", "--count", "$.copy.id", "alias.yml"],
    );
    assert_eq!(alias.status.code(), Some(0));
    assert_eq!(stdout(&alias), "1\n");

    let toml = byteseek(
        root.path(),
        &["--parse", "toml", "--count", "$.items[*].id", "items.toml"],
    );
    assert_eq!(toml.status.code(), Some(0));
    assert_eq!(stdout(&toml), "2\n");
}

#[test]
fn reports_follow_the_filters_of_the_search() {
    let root = fixture();

    let report = byteseek(root.path(), &["--report", "-i", "err(or)"]);
    let logs = byteseek(root.path(), &["--report=files", "-g", "!src", "ERROR"]);
    let mistaken = byteseek(root.path(), &["--report", "dirs"]);

    assert_eq!(
        stdout(&report),
        format!(
            "3 matches in both files\n\n\
             Files       matches  lines\n\
             app.log           2      2  {}\n\
             src/lib.rs        1      1  {}\n\n\
             Patterns  matches  files\nerr(or)         3      2\n",
            "\u{2501}".repeat(24),
            "\u{2501}".repeat(12)
        )
    );
    assert!(stdout(&logs).starts_with("1 match\n"));
    assert_eq!(mistaken.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&mistaken.stderr).contains("pass --report=dirs"));
}

#[test]
fn reports_count_named_files_with_nul_bytes() {
    let directory = tempfile::tempdir().expect("temporary directory should be created");
    let write = |name: &str, bytes: &[u8]| {
        fs::write(directory.path().join(name), bytes).expect("fixture file should be written");
    };
    write("a.log", b"Failed\nok\nFailed\n");
    write("b.log", b"Failed\nok\nFailed\n\0\n");

    let output = Command::new(env!("CARGO_BIN_EXE_byteseek"))
        .args(["--report", "Failed", "a.log", "b.log"])
        .current_dir(directory.path())
        .output()
        .expect("byteseek should run");

    let report = String::from_utf8_lossy(&output.stdout);
    assert!(
        report.contains("a.log") && report.contains("b.log"),
        "{report}"
    );
}

#[test]
fn matches_across_lines_take_carriage_returns_as_text() {
    let directory = tempfile::tempdir().expect("temporary directory should be created");
    fs::write(directory.path().join("t"), "a 1\r\nb 2\r\nc\r\n")
        .expect("fixture file should be written");
    let found = |args: &[&str]| stdout(&byteseek(directory.path(), args));
    let count = |pattern: &str| found(&["-U", "-c", pattern, "t"]);

    assert_eq!(count(r"a.*\nb"), "1\n");
    assert_eq!(found(&["-U", "-m1", "-rZ", ".", "t"]), "ZZZZ\n");
    // As part of the line end with --crlf.
    assert_eq!(found(&["-U", "--crlf", "-c", r"a.*\nb", "t"]), "");
    assert_eq!(found(&["-U", "--crlf", "-m1", "-rZ", ".", "t"]), "ZZZ\r\n");
    // Line anchors still hold before a CRLF line ending.
    assert_eq!(count(r"(?s)1$.*2$"), "1\n");
}

#[test]
fn json_reports_binary_files_and_yields_to_later_modes() {
    let root = fixture();
    let found = |arguments: &[&str]| stdout(&byteseek(root.path(), arguments));

    let json = found(&["--json", "ERROR", "blob.bin"]);

    assert!(
        json.contains(r#""lines":{"text":"ERROR\n"},"line_number":1"#),
        "{json}"
    );
    assert!(json.contains(r#""binary_offset":5"#), "{json}");
    assert_eq!(found(&["--json", "-c", "ERROR", "app.log"]), "1\n");
    assert!(found(&["-c", "--json", "ERROR", "app.log"]).starts_with("{\"type\":\"begin\""));
    assert_eq!(
        found(&["-F", "--no-fixed-strings", "-c", "ERR.R", "app.log"]),
        "1\n"
    );
}

#[test]
fn detailed_output_stops_at_nul_bytes_where_plain_output_does() {
    let root = tempfile::tempdir().expect("create a temporary directory");
    fs::write(root.path().join("nul.bin"), b"a\nx\0y\nhit\n").expect("write a file");
    let run = |arguments: &[&str]| {
        let output = byteseek(root.path(), arguments);
        (stdout(&output), output.status.code())
    };
    let notice = "binary file matches (found \"\\0\" byte around offset 3)\n";

    assert_eq!(run(&["-b", "hit", "nul.bin"]), (notice.to_owned(), Some(0)));
    for pattern in ["a", "hit"] {
        for context in ["-A1", "-B1"] {
            let plain = run(&[context, pattern, "nul.bin"]);
            assert_eq!(run(&["-b", context, pattern, "nul.bin"]), plain);
        }
    }
    // With every other line as context, only a selected line that comes first is reached.
    let passed_through = |pattern| run(&["--passthru", pattern, "nul.bin"]);
    assert_eq!(passed_through("a"), (notice.to_owned(), Some(0)));
    assert_eq!(passed_through("hit"), (String::new(), Some(1)));
}

#[test]
fn previews_of_lines_that_are_not_text_end_within_them() {
    let root = tempfile::tempdir().expect("create a temporary directory");
    fs::write(root.path().join("latin.log"), b"a\xff\xffbc\n").expect("write a file");

    let output = byteseek(
        root.path(),
        &["-M4", "--max-columns-preview", "a", "latin.log"],
    );

    assert_eq!(
        output.stdout,
        b"a\xff\xffb [... omitted end of long line]\n"
    );
}

#[test]
fn utf16_files_are_searched_as_text() {
    let root = fixture();
    let units = "\u{feff}one\r\nna\u{ef}ve ERROR\r\n".encode_utf16();
    let bytes: Vec<u8> = units.flat_map(u16::to_le_bytes).collect();
    fs::write(root.path().join("windows.log"), &bytes).expect("fixture file should be written");
    fs::write(root.path().join("bare.log"), &bytes[2..]).expect("fixture file should be written");
    let found = |arguments: &[&str]| stdout(&byteseek(root.path(), arguments));

    assert_eq!(
        found(&["-n", "ERROR$", "windows.log"]),
        "2:na\u{ef}ve ERROR\r\n"
    );
    assert_eq!(
        found(&["-l", "ve ERROR", "-g", "windows.log"]),
        "windows.log\n"
    );
    assert_eq!(found(&["-c", "-E", "utf-16le", "ERROR", "bare.log"]), "1\n");
    assert_eq!(found(&["-c", "-E", "none", "ve ERROR", "windows.log"]), "");
}

#[test]
#[cfg(unix)]
fn compressed_files_are_searched_as_they_decompress() {
    let root = tempfile::tempdir().expect("temporary directory should be created");
    let mut text = String::from("ERROR first\n");
    text.push_str(&"filler\n".repeat(200_000));
    text.push_str("ERROR last\n");
    let gzip = |name: &str, contents: &[u8]| {
        fs::write(root.path().join(name), contents).expect("the file is written");
        let status = Command::new("gzip")
            .arg(name)
            .current_dir(root.path())
            .status();
        assert!(status.expect("gzip should run").success());
    };
    gzip("a.log", text.as_bytes());
    let utf16: Vec<u8> = "\u{feff}ERROR wide\n"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    gzip("wide.log", &utf16);
    let whole = fs::read(root.path().join("a.log.gz")).expect("the compressed file reads");
    let cut = &whole[..whole.len() - 4];
    fs::write(root.path().join("cut.gz"), cut).expect("the file is written");
    fs::write(root.path().join("bad.gz"), "ERROR").expect("the file is written");
    let search =
        |arguments: &[&str]| byteseek(root.path(), &[&["-z", "ERROR"], arguments].concat());

    let context = search(&["-n", "-B1", "a.log.gz"]);
    assert_eq!(
        stdout(&context),
        "1:ERROR first\n--\n200001-filler\n200002:ERROR last\n"
    );
    assert_eq!(stdout(&search(&["wide.log.gz"])), "ERROR wide\n");
    for (arguments, expected) in [
        (["-m1", "a.log.gz"], "ERROR first\n"),
        (["-l", "a.log.gz"], "a.log.gz\n"),
        (["-q", "a.log.gz"], ""),
    ] {
        let output = search(&arguments);
        assert_eq!(stdout(&output), expected);
        assert_eq!(output.status.code(), Some(0));
        assert!(output.stderr.is_empty(), "ending gzip early is no error");
    }

    // Lines before the failure print, but a count of only some of them doesn't.
    for (arguments, expected) in [
        (&["cut.gz"][..], "ERROR first\nERROR last\n"),
        (&["-c", "cut.gz"], ""),
        (&["bad.gz"], ""),
    ] {
        let output = search(arguments);
        let errors = String::from_utf8_lossy(&output.stderr);
        assert_eq!(stdout(&output), expected);
        assert_eq!(output.status.code(), Some(2));
        assert!(errors.contains(".gz: `gzip` failed: "), "{errors}");
    }
}

#[test]
fn json_without_a_telling_name_is_recognized() {
    let root = structured_fixture();
    fs::write(root.path().join("app.log"), "{\"ms\": 5}\n{\"ms\": 9}\n")
        .expect("fixture file should be written");

    let output = byteseek(root.path(), &["$.ms > 5", "app.log"]);

    assert_eq!(stdout(&output), "$.ms:9\n");
}

#[test]
fn flags_that_are_missing_or_conflict_say_so() {
    let root = fixture();

    for (arguments, expected) in [
        (&["--pre", "cat", "x"][..], "--pre is not supported"),
        (&["--null-data", "x"], "--null-data is not supported"),
        (&["-P", "x"], "PCRE2"),
        (&["--report", "--stats", "x"], "cannot be used with"),
        (&["--query", "ERROR AND"], "invalid query `ERROR AND`"),
        (&["-E", "nope", "x"], "unknown encoding `nope`"),
        (&["-f", "-", "-"], "stdin can't be both"),
    ] {
        let output = byteseek(root.path(), arguments);
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert_eq!(output.status.code(), Some(2), "{arguments:?}");
        assert!(stderr.contains(expected), "{arguments:?}: {stderr}");
    }
}

#[test]
fn pretty_output_heads_and_counts_binary_files() {
    let root = fixture();

    let output = stdout(&byteseek(root.path(), &["-p", "ERROR", "blob.bin"]));

    assert!(
        output.starts_with("blob.bin  binary file matches\n"),
        "{output}"
    );
    assert!(output.ends_with("\n1 match\n"), "{output}");
}

#[test]
fn the_pattern_given_first_wins_among_matches_that_start_together() {
    let root = tempfile::tempdir().expect("temporary directory should be created");
    fs::write(
        root.path().join("a.txt"),
        "in New York City now\nfoobarbaz, foo-bar\n",
    )
    .expect("fixture file should be written");
    let cases: &[(&[&str], &str)] = &[
        (&["-e", "foo", "-e", "foobar"], "foo\nfoo\n"),
        (&["-e", "foobar", "-e", "foo"], "foobar\nfoo\n"),
        (&["-i", "-e", "FOO", "-e", "foobar"], "foo\nfoo\n"),
        (
            &["-w", "-e", "New York", "-e", "New York City"],
            "New York\n",
        ),
        (
            &["-w", "-e", "New York City", "-e", "New York"],
            "New York City\n",
        ),
        (&["-w", "-e", "foo", "-e", "foo-bar"], "foo\n"),
        (&["-w", "-e", "foob", "-e", "foobarbaz"], "foobarbaz\n"),
    ];
    for (patterns, expected) in cases {
        let output = byteseek(
            root.path(),
            &[&["-F", "-o"], *patterns, &["a.txt"]].concat(),
        );

        assert_eq!(stdout(&output), *expected, "{patterns:?}");
    }

    // Enough patterns that need Unicode folding to be searched as folded literals.
    let filler: Vec<String> = (0..20).map(|index| format!("-eж{index}")).collect();
    let mut replace = vec!["-F", "-i", "-o", "-r", "[$0]", "-e", "FOO", "-e", "foobar"];
    replace.extend(filler.iter().map(String::as_str));
    replace.push("a.txt");
    assert_eq!(stdout(&byteseek(root.path(), &replace)), "[foo]\n[foo]\n");

    let whole_line = [
        "-F",
        "-x",
        "-c",
        "-e",
        "in",
        "-e",
        "in New York City now",
        "a.txt",
    ];
    assert_eq!(stdout(&byteseek(root.path(), &whole_line)), "1\n");
}

#[test]
fn whole_words_are_bounded_by_unicode_word_characters() {
    let root = tempfile::tempdir().expect("temporary directory should be created");
    fs::write(
        root.path().join("a.txt"),
        "человека\nо человек!\nnaïve\n«na»\n",
    )
    .expect("fixture file should be written");

    for (pattern, expected) in [("человек", "2:о человек!\n"), ("na", "4:«na»\n")]
    {
        let output = byteseek(root.path(), &["-F", "-w", "-n", pattern, "a.txt"]);

        assert_eq!(stdout(&output), expected);
    }
}

#[test]
fn empty_files_have_no_fuzzy_matches() {
    let root = tempfile::tempdir().expect("temporary directory should be created");
    fs::write(root.path().join("a.txt"), "").expect("fixture file should be written");

    for mode in ["-l", "-q", "-c"] {
        let output = byteseek(root.path(), &["-F", "-k", "2", mode, "recieve", "."]);

        assert_eq!(
            (output.status.code(), stdout(&output)),
            (Some(1), String::new())
        );
    }
}

#[test]
#[cfg(unix)]
fn the_index_changes_no_output() {
    let root = fixture();
    let caches = tempfile::tempdir().expect("temporary directory should be created");
    fs::write(
        root.path().join("utf16.txt"),
        b"\xFF\xFEE\0R\0R\0O\0R\0\n\0",
    )
    .expect("fixture file should be written");
    fs::write(root.path().join("none.txt"), "nothing here\n").expect("file is written");
    let search = |arguments: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_byteseek"))
            .args(["--sort", "path"])
            .args(arguments)
            .current_dir(root.path())
            .env("XDG_CACHE_HOME", caches.path())
            .stdin(Stdio::null())
            .output()
            .expect("byteseek should run");
        assert!(output.stderr.is_empty(), "{output:?}");
        (output.status.code(), stdout(&output))
    };
    let indexes = || {
        let entries = fs::read_dir(caches.path().join("byteseek")).into_iter();
        entries.flatten().count()
    };

    // Files get a fingerprint once their last change is some seconds ago.
    std::thread::sleep(Duration::from_millis(3_100));
    assert_eq!(search(&["ERROR"]), search(&["--index", "ERROR"]));
    assert_eq!(indexes(), 1);
    for arguments in [
        &["ERROR"][..],
        &["-i", "error"],
        &["-w", r"fa\w+"],
        &["(failed|absent)"],
        &["-k", "1", "faimed"],
        &["ab"],
        &["absent"],
        &["-c", "--include-zero", "failed"],
        &["-v", "ERROR"],
        &["--files-without-match", "failed"],
        &["-a", "binary"],
        &["-E", "utf-16le", "ERROR"],
        &["-l", "ERROR", "src"],
    ] {
        let indexed = [&["--index"], arguments].concat();

        assert_eq!(search(&indexed), search(arguments), "{arguments:?}");
    }
    // A search of a directory in the repository uses the same index.
    assert_eq!(indexes(), 1);
}

#[test]
fn inverted_lines_with_invalid_utf8_are_those_of_a_count() {
    let root = tempfile::tempdir().expect("temporary directory should be created");
    fs::write(root.path().join("a.txt"), b"ab\xE9cd 12\nabcd 12\n").expect("file is written");

    for flags in [&["-c"][..], &["-m5", "-c"], &["-q"], &["-l"]] {
        let arguments = [&["-v"], flags, &[r"^\S+ \d", "a.txt"]].concat();

        assert_eq!(
            byteseek(root.path(), &arguments).status.code(),
            Some(0),
            "{flags:?}"
        );
    }
    let context = byteseek(root.path(), &["-v", "-n", "-A1", r"^\S+ \d", "a.txt"]);
    let capped = byteseek(root.path(), &["-v", "-n", "-m5", r"^\S+ \d", "a.txt"]);
    assert_eq!(context.stdout, b"1:ab\xE9cd 12\n2-abcd 12\n");
    assert_eq!(capped.stdout, b"1:ab\xE9cd 12\n");
}

#[test]
fn vimgrep_writes_a_line_again_for_each_match_in_it() {
    let root = tempfile::tempdir().expect("temporary directory should be created");
    fs::write(root.path().join("a.txt"), "ab ab\nb\nabab ab").expect("file is written");

    let whole = byteseek(root.path(), &["--vimgrep", "ab", "a.txt"]);
    let limited = byteseek(root.path(), &["--vimgrep", "-M6", "ab", "a.txt"]);

    let expected = "a.txt:1:1:ab ab\na.txt:1:4:ab ab\n\
                    a.txt:3:1:abab ab\na.txt:3:3:abab ab\na.txt:3:6:abab ab\n";
    assert_eq!(stdout(&whole), expected);
    let omitted = "[Omitted long line with 3 matches]";
    assert_eq!(stdout(&limited), expected.replace("abab ab", omitted));
}

/// Runs byteseek on a pipe that holds `lines` and stays open until byteseek exits.
fn byteseek_on_open_pipe(arguments: &[&str], lines: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_byteseek"))
        .args(arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("byteseek should start");
    let mut stdin = child.stdin.take().expect("stdin is piped");
    stdin
        .write_all(lines.as_bytes())
        .expect("byteseek should read its input");
    let deadline = Instant::now() + Duration::from_secs(20);
    while child
        .try_wait()
        .expect("byteseek can be waited for")
        .is_none()
    {
        if Instant::now() > deadline {
            child.kill().expect("byteseek should end");
            panic!("{arguments:?} should not wait for more lines");
        }
        thread::sleep(Duration::from_millis(5));
    }
    drop(stdin);
    child.wait_with_output().expect("byteseek ran")
}

#[test]
fn structured_searches_end_at_the_line_of_a_pipe_that_decides() {
    let lines = "{\"a\":1}\n{\"b\":2}\n{\"b\":3}\n";
    let long = format!("{lines}{{\"c\":\"{}\"}}\n", "x".repeat(20_000));

    let first = byteseek_on_open_pipe(&["--parse", "json", "-m1", "$.b"], lines);
    let numbered = byteseek_on_open_pipe(&["-n", "-m2", "$.b"], lines);
    let quiet = byteseek_on_open_pipe(&["-q", "$.b == 2"], lines);
    let listed = byteseek_on_open_pipe(&["-l", "$.b"], lines);

    let after_long = byteseek_on_open_pipe(&["-l", "$.c"], &long);

    assert_eq!(stdout(&after_long), "<stdin>\n");
    assert_eq!(stdout(&first), "$.b:2\n");
    assert_eq!(stdout(&numbered), "2:$.b:2\n3:$.b:3\n");
    assert_eq!(stdout(&quiet), "");
    assert_eq!(stdout(&listed), "<stdin>\n");
    for output in [first, numbered, quiet, listed] {
        assert_eq!(output.status.code(), Some(0));
        assert!(output.stderr.is_empty());
    }
}

#[test]
fn long_json_lines_print_the_same_with_a_malformed_line_or_a_nul_byte() {
    let root = tempfile::tempdir().expect("temporary directory should be created");
    let lines: String = (0..60_000)
        .map(|id| format!("{{\"id\":{id},\"note\":\"{}\"}}\n", "x".repeat(id % 90)))
        .collect();
    let write = |name: &str, end: &str| {
        fs::write(root.path().join(name), format!("{lines}{end}")).expect("the file is written");
    };
    write("plain.jsonl", "");
    write("cut.jsonl", "{\"id\":60000,\"note\":");
    write("nul.jsonl", "{\"id\":\"\0\"}\n");
    let expected: String = (0..60_000)
        .map(|id| format!("{}:$.id:{id}\n", id + 1))
        .collect();

    let search = |name: &str| byteseek(root.path(), &["-n", "$.id", name]);
    let (plain, cut, nul) = (
        search("plain.jsonl"),
        search("cut.jsonl"),
        search("nul.jsonl"),
    );
    let first = byteseek(root.path(), &["-m1", "$.id", "cut.jsonl"]);

    assert!(stdout(&plain) == expected);
    assert_eq!(plain.status.code(), Some(0));
    assert!(stdout(&cut) == expected);
    assert_eq!(cut.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&cut.stderr).contains("line 60001 is not valid JSON"));
    assert!(stdout(&nul).starts_with("binary file matches"));
    assert_eq!(
        (stdout(&first).as_str(), first.status.code()),
        ("$.id:0\n", Some(0))
    );
}

#[test]
fn json_lines_after_a_first_line_that_does_not_parse_are_searched() {
    let root = tempfile::tempdir().expect("temporary directory should be created");
    let search = |name: &str, content: &str| {
        fs::write(root.path().join(name), content).expect("the file is written");
        let output = byteseek(root.path(), &["--parse", "json", "-n", "$.a", name]);
        let error = String::from_utf8_lossy(&output.stderr).into_owned();
        (String::from_utf8_lossy(&output.stdout).into_owned(), error)
    };

    let (found, error) = search("cut", "\"b\":2}\n{\"a\":1}\n");
    assert_eq!(found, "2:$.a:1\n");
    assert!(error.contains("line 1 is not valid JSON"), "{error}");
    let (found, error) = search("banner", "one {\ntwo\n\n{\"a\":1}\n{\"a\":2}\n");
    assert_eq!(found, "4:$.a:1\n5:$.a:2\n");
    assert!(error.contains("; 1 more line isn't either"), "{error}");
    // Documents cut short aren't lines, whatever the values in them.
    for document in [
        "[\n{\"a\":1},\n{\"a\":2}\n",
        "{\"b\":\n{\"a\":1}\n",
        "{\n\"a\":1,\n\"b\":[\n{\"a\":2}\n",
    ] {
        let (found, error) = search("document", document);
        assert_eq!(found, "", "{document}");
        assert!(error.contains("not valid JSON: "), "{error}");
    }
}

#[test]
fn two_patterns_that_start_alike_are_both_found() {
    let root = tempfile::tempdir().expect("temporary directory should be created");
    let endings: Vec<String> = ('a'..='z')
        .map(|letter| format!("{letter}{letter}x"))
        .collect();
    for pair in endings.chunks(2) {
        let text: String = (0..300)
            .map(|line| format!("10:{line} sshd: Fail{} for root\n", pair[line % 2]))
            .collect();
        fs::write(root.path().join("log"), text).expect("the file is written");
        let [one, two] = [&pair[0], &pair[1]].map(|ending| format!("Fail{ending}"));

        let literal = byteseek(root.path(), &["-cF", "-e", &one, "-e", &two, "log"]);
        let expression = byteseek(root.path(), &["-c", &format!("{one}|{two}"), "log"]);

        assert_eq!(literal.stdout, b"300\n", "{one} {two}");
        assert_eq!(expression.stdout, b"300\n", "{one}|{two}");
    }
}

#[cfg(unix)]
#[test]
fn a_file_passed_on_open_is_read_once_from_where_it_is() {
    let root = tempfile::tempdir().expect("temporary directory should be created");
    let line = |id: usize| format!("{{\"id\":{id},\"text\":\"{}\"}}\n", "x".repeat(id % 90));
    let text: String = (0..60_000).map(line).collect();
    fs::write(root.path().join("log"), &text).expect("the file is written");
    let search = |args: &[&str], skipped: usize| {
        let mut file = File::open(root.path().join("log")).expect("the file opens");
        file.seek(SeekFrom::Start(skipped as u64))
            .expect("the file seeks");
        let output = Command::new(env!("CARGO_BIN_EXE_byteseek"))
            .args(args)
            .arg("/dev/stdin")
            .stdin(file)
            .output()
            .expect("byteseek runs");
        String::from_utf8_lossy(&output.stdout).into_owned()
    };

    for _ in 0..5 {
        assert_eq!(search(&["-c", "text"], 0), "60000\n");
        assert_eq!(search(&["--parse", "json", "-c", "$.id"], 0), "60000\n");
    }
    let half: usize = (0..30_000).map(|id| line(id).len()).sum();
    let read_on = search(&["-c", "text"], half);
    // Opening it starts from the beginning on some systems.
    assert!(
        ["30000\n", "60000\n"].contains(&read_on.as_str()),
        "{read_on}"
    );
}

#[test]
fn lines_written_in_between_the_parts_of_another_are_searched() {
    let root = tempfile::tempdir().expect("temporary directory should be created");
    let line =
        |id: usize| format!("{{\"id\":{id},\"type\":\"Fork\",\"in\":[{{\"a\":\"b, [c]\"}}]}}");
    let torn = line(7);
    // Few lines, which are searched at once, and enough to be searched in pieces.
    for (before, between, after) in [(2, 1, 1), (0, 3, 0), (3, 40, 5), (30_000, 90, 30_000)] {
        for cut in 1..torn.len() {
            if before > 100 && cut % 9 != 0 {
                continue;
            }
            let (start, end) = torn.split_at(cut);
            let lines: Vec<String> = (0..before)
                .map(line)
                .chain([start.to_owned()])
                .chain((0..between).map(line))
                .chain([end.to_owned()])
                .chain((0..after).map(line))
                .collect();
            fs::write(root.path().join("log"), lines.join("\n") + "\n")
                .expect("the file is written");
            for pattern in ["$.type == \"Fork\"", "$.type", "Fork"] {
                let output = byteseek(root.path(), &["--parse", "json", "-c", pattern, "log"]);

                let found = String::from_utf8_lossy(&output.stdout)
                    .trim()
                    .parse()
                    .unwrap_or(0);
                let case = format!("{before} {between} {after} {start:?} {pattern}");
                // One part may hold the text and be valid, or both make a value of all lines.
                assert!(found >= before + between + after, "{found} of {case}");
            }
        }
    }
}

#[test]
fn long_files_are_searched_from_their_start() {
    let root = tempfile::tempdir().expect("temporary directory should be created");
    // Lengths of which files are read in parts by one thread, and by several.
    for line_count in [20_000, 60_000, 600_000] {
        let log = "Dec 10 06:55:00 started\n".repeat(line_count);
        let array = format!("[{}]", vec![r#"{"status": 503}"#; line_count].join(",\n"));
        fs::write(root.path().join("log"), log).expect("the file is written");
        fs::write(root.path().join("array"), array).expect("the file is written");
        for threads in ["-j1", "-j4"] {
            let found =
                |args: &[&str]| stdout(&byteseek(root.path(), &[&[threads], args].concat()));

            let count = format!("{line_count}\n");
            assert_eq!(found(&["-c", "^Dec", "log"]), count);
            assert_eq!(
                found(&["-b", "-m1", "06", "log"]),
                "0:Dec 10 06:55:00 started\n"
            );
            assert_eq!(
                found(&["--parse", "json", "-c", "$[*].status", "array"]),
                count
            );
        }
    }
}

#[test]
fn pretty_output_of_many_lines_ends_with_one_thread() {
    let root = tempfile::tempdir().expect("temporary directory should be created");
    fs::write(root.path().join("log"), "error x\n".repeat(10_000)).expect("the file is written");

    let one = stdout(&byteseek(root.path(), &["-j1", "-p", "error"]));

    assert!(one.lines().count() >= 10_000);
    let several = stdout(&byteseek(root.path(), &["-j4", "-p", "error"]));
    let rows = |output: &str| {
        let lines = output.lines().filter(|line| line.contains("error x"));
        lines.map(str::to_owned).collect::<Vec<_>>()
    };
    assert_eq!(rows(&one), rows(&several));
}

#[test]
fn fuzzy_matches_never_span_lines_in_any_mode() {
    let root = tempfile::tempdir().expect("a temporary directory");
    let split = "upstream connection\nrefused by peer\n";
    let whole = format!("{split}connection-refused\n");
    fs::write(root.path().join("split.log"), split).expect("the file is written");
    fs::write(root.path().join("whole.log"), whole).expect("the file is written");

    for (file, code) in [("split.log", 1), ("whole.log", 0)] {
        for (flag, expected) in [
            ("-q", ""),
            ("-l", "whole.log\n"),
            ("-c", "1\n"),
            ("--count-matches", "1\n"),
        ] {
            let output = byteseek(root.path(), &["-k1", flag, "connection refused", file]);
            let expected = if code == 0 { expected } else { "" };
            assert_eq!(stdout(&output), expected, "{flag} {file}");
            assert_eq!(output.status.code(), Some(code), "{flag} {file}");
        }
    }
}

#[test]
fn fuzzy_counts_and_lines_read_invalid_utf8_alike() {
    let root = tempfile::tempdir().expect("a temporary directory");
    let text = b"conn time\xe9out x\nconn timeout y\nconn tim\xe9out z\n";
    fs::write(root.path().join("latin.log"), text).expect("the file is written");

    let lines = byteseek(root.path(), &["-k1", "-n", "timeout", "latin.log"]);
    let count = byteseek(root.path(), &["-k1", "-c", "timeout", "latin.log"]);

    let printed = String::from_utf8_lossy(&lines.stdout).lines().count();
    assert_eq!(stdout(&count), format!("{printed}\n"));
}

#[test]
fn predicates_find_a_record_inside_one_torn_in_a_string() {
    let root = tempfile::tempdir().expect("a temporary directory");
    let torn = concat!(
        "{\"id\":1,\"type\":\"x\"}\n",
        "{\"id\":2,\"type\":\"x\",\"msg\":\"payload:\n",
        "{\"id\":3,\"type\":\"x\",\"msg\":\"items: [a,b,\\\"c\\\"]\",\"o\":{\"k\":[1]}}\n",
        " {\\\"k\\\":1}{\\\"k\\\":2}\",\"o\":{\"k\":[1]}}\n",
        "{\"id\":4,\"type\":\"x\"}\n",
    );
    fs::write(root.path().join("torn.jsonl"), torn).expect("the file is written");

    let output = byteseek(root.path(), &["-n", "$.type == \"x\"", "torn.jsonl"]);

    let numbers: Vec<_> = (stdout(&output).lines())
        .filter_map(|line| line.split(':').next().map(str::to_owned))
        .collect();
    assert_eq!(numbers, ["1", "3", "5"]);
    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn inline_flags_apply_only_to_the_pattern_that_sets_them() {
    let root = tempfile::tempdir().expect("a temporary directory");
    fs::write(root.path().join("code.c"), "Zmalloc\nzmalloc\nJEMALLOC\n")
        .expect("the file is written");

    for (arguments, expected) in [
        (
            ["-e", "(?i)jemalloc", "-e", "zmalloc"].as_slice(),
            "zmalloc\nJEMALLOC\n",
        ),
        (
            &["-i", "-e", "(?-i)xmalloc", "-e", "ZMALLOC"],
            "Zmalloc\nzmalloc\n",
        ),
        (&["-i", "(?-i)zmalloc"], "zmalloc\n"),
    ] {
        let output = byteseek(root.path(), &[arguments, &["code.c"]].concat());
        assert_eq!(stdout(&output), expected, "{arguments:?}");
    }
}
