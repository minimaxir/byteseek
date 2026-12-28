//! End-to-end checks of the `byteseek` binary's ripgrep-compatible behavior.
#![cfg(feature = "cli")]

use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, SystemTime};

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
        "  1 \u{258e} fn main() {\n  2   run();\n  3   }\n  4   fn main() {}\n  5   fn main() {}\n\n1 match (-m stops each file at 1)\n"
    );
    assert_eq!(
        search(&["-bo", "-e", "main", "-e", "main..", "-m1"]),
        "1:7 \u{258e} main\n    \u{258e} main()\n\n2 matches on 1 line (-m stops each file at 1)\nmain  1    main..  1\n"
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
    let rust = byteseek(root.path(), &["--files", "-t", "rust"]);
    let types = byteseek(root.path(), &["--type-list"]);

    assert_eq!(stdout(&files), "app.log\nblob.bin\nsrc/lib.rs\n");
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
