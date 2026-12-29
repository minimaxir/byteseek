use super::parallel::{boundary_is_safe, line_split_points};
use super::{Engine, SearchConfig, Searcher};
use crate::{CaseMode, Match, SearchError, StructuredMode};
mod toml_tests;

#[test]
fn non_overlapping_parallel_search_uses_semantics_safe_splits() {
    let searcher = Searcher::new(["aaaa", "aaaa"], SearchConfig::default())
        .expect("test patterns should compile");
    let mut haystack = vec![b'x'; 128 * 1024];
    let num_chunks = searcher.exact_chunk_count(haystack.len());
    let base_chunk_size = haystack.len() / num_chunks;
    for chunk_index in 1..num_chunks {
        let boundary = chunk_index * base_chunk_size;
        haystack[boundary - 1..boundary + 6].fill(b'a');
    }
    let expected = searcher.find_sequential(&haystack, usize::MAX);

    let actual = searcher.find_bytes_with_limit(&haystack, None);

    assert_eq!(actual, expected);
}

#[test]
fn ordinary_single_pattern_safe_splits_preserve_case_modes() {
    let cases = [
        (SearchConfig::default(), b"abcde".as_slice()),
        (
            SearchConfig::builder()
                .case_mode(crate::CaseMode::AsciiInsensitive)
                .build(),
            b"AbCdE".as_slice(),
        ),
    ];

    for (config, occurrence) in cases {
        let searcher = Searcher::new(["abcde"], config).expect("test pattern should compile");
        let mut haystack = vec![b'x'; 600_000];
        let num_chunks = searcher.exact_chunk_count(haystack.len());
        let base_chunk_size = haystack.len() / num_chunks;
        for chunk_index in 1..num_chunks {
            let boundary = chunk_index * base_chunk_size;
            haystack[boundary - 2..boundary + 3].copy_from_slice(occurrence);
        }
        let expected = searcher.find_sequential(&haystack, usize::MAX);

        let actual = searcher.find_bytes_with_limit(&haystack, None);

        assert!(!expected.is_empty());
        assert_eq!(actual, expected);
    }
}

#[test]
fn low_alphabet_splits_avoid_occurrences_at_chunk_boundaries() {
    let searcher =
        Searcher::new(["ACGTAC"], SearchConfig::default()).expect("test pattern should compile");
    let mut haystack = vec![b'A'; 600_000];
    let chunk_count = searcher.exact_chunk_count(haystack.len());
    let nominal_boundary = haystack.len() / chunk_count;
    haystack[nominal_boundary - 2..nominal_boundary + 4].copy_from_slice(b"ACGTAC");
    let Engine::Single(engine) = &searcher.engine else {
        panic!("one exact pattern should build a single-pattern engine");
    };

    let splits = searcher
        .exact_split_points(&haystack)
        .expect("sparse exact matches permit safe partitions");

    assert!(splits.len() > 2);
    assert!(splits.iter().copied().all(|split| boundary_is_safe(
        &haystack,
        engine.pattern_bytes(),
        split,
        searcher.config
    )));
    assert_eq!(searcher.find_bytes_with_limit(&haystack, None).len(), 1);
}

#[test]
fn low_alphabet_counts_equal_collected_match_counts() {
    // Limits fall both below and above the number of occurrences.
    let mut seed = 0x1234_5678_9ABC_DEF0_u64;
    let haystack = (0..700_000)
        .map(|_| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            char::from(b"ACGT"[(seed >> 32) as usize & 3])
        })
        .collect::<String>();
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(4)
        .build()
        .expect("a four-thread pool should build");

    for max_matches in [None, Some(7), Some(100_000)] {
        let config = SearchConfig::builder().max_matches(max_matches).build();
        let searcher = Searcher::new(["ACGTAC"], config).expect("test pattern should compile");
        let found = searcher.find(&haystack).len();
        let pooled = pool.install(|| searcher.count(&haystack));

        assert!(found > 0);
        assert_eq!(searcher.count(&haystack), found, "{max_matches:?}");
        assert_eq!(pooled, found, "{max_matches:?}");
    }
}

#[test]
fn line_splits_are_distinct_and_cover_long_and_empty_lines() {
    for text in [
        "",
        "a",
        "a\n",
        "\n\n\n",
        "long line without separators",
        "a\r\nb\nc",
    ] {
        for count in [2, 4, 32] {
            let splits = line_split_points(text.as_bytes(), count);
            assert_eq!(splits.first(), Some(&0));
            assert_eq!(splits.last(), Some(&text.len()));
            assert!(
                splits
                    .windows(2)
                    .all(|pair| pair[0] < pair[1] || text.is_empty())
            );
            assert!(
                splits[1..splits.len() - 1]
                    .iter()
                    .all(|&offset| text.as_bytes()[offset - 1] == b'\n')
            );
        }
    }
}

#[test]
fn debug_output_names_config_and_patterns_without_engine_internals() {
    let searcher =
        Searcher::new(["alpha", "beta"], SearchConfig::default()).expect("patterns compile");

    let debug = format!("{searcher:?}");

    assert!(debug.starts_with("Searcher {"));
    assert!(debug.contains("\"alpha\"") && debug.contains("\"beta\""));
    assert!(debug.ends_with(".. }"));
}

#[test]
fn engines_that_search_bytes_find_matches_beside_bytes_that_are_not_utf8() {
    let haystack = &b"x \xff needle and thread \xfe"[..];
    let builder = SearchConfig::builder;
    // Expected first-match starts; `None` where boolean or approximate matches only need to
    // lie within the haystack.
    let searchers = [
        (Searcher::new(["needle"], builder().build()), Some(4)),
        (
            Searcher::new(["needle", "thread"], builder().build()),
            Some(4),
        ),
        (
            Searcher::new(
                ["needle AND thread"],
                builder().boolean_queries(true).build(),
            ),
            None,
        ),
        (
            Searcher::new(["nedle"], builder().max_edit_distance(Some(1)).build()),
            None,
        ),
    ];
    for (searcher, exact_start) in searchers {
        let searcher = searcher.expect("test searchers compile");

        let first = searcher.find_first_in_bytes(haystack);
        let contains = searcher.contains_in_bytes(haystack);
        let absent = searcher.contains_in_bytes(b"\xff\xfe no match");

        assert!(
            first.is_some_and(|found| found.start < found.end && found.end <= haystack.len()),
            "{searcher:?}"
        );
        if let Some(start) = exact_start {
            assert_eq!(first.map(|found| found.start), Some(start), "{searcher:?}");
        }
        assert!(contains, "{searcher:?}");
        assert!(!absent, "{searcher:?}");
    }
}

#[test]
fn lines_counted_one_by_one_are_the_lines_that_text_splits_into() {
    let texts = ["", "\n", "a", "a\n", "a\r\na\n\nb\r", "\n\na\r\r\n", "b\na"];
    // `\r` is found only where line splitting keeps it, never before a line feed.
    for pattern in ["a", "\r"] {
        let searcher = Searcher::new([pattern], SearchConfig::default()).expect("pattern compiles");
        for text in texts {
            let expected = text.lines().filter(|line| line.contains(pattern)).count();

            let count = searcher.count_lines_one_by_one(text.as_bytes());

            assert_eq!(count, expected, "{pattern:?} in {text:?}");
        }
    }
}

#[test]
fn no_line_is_counted_one_by_one_under_a_match_limit_of_zero() {
    let none = SearchConfig::builder().max_matches(Some(0)).build();
    let searcher = Searcher::new(["a"], none).expect("pattern compiles");

    let count = searcher.count_lines_one_by_one(b"a\na\n");

    assert_eq!(count, 0);
}

#[test]
fn one_thread_pools_search_sequentially_with_identical_results() {
    let searcher =
        Searcher::new(["ACGTAC"], SearchConfig::default()).expect("test pattern should compile");
    let mut seed = 0x1234_5678_9ABC_DEF0_u64;
    let haystack = (0..1_200_000)
        .map(|_| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            b"ACGT"[(seed >> 62) as usize]
        })
        .collect::<Vec<_>>();
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .expect("a one-thread pool should build");

    // `install` runs the closure inside the pool, so rayon reports one thread there.
    let (workers, sequential) = pool.install(|| {
        (
            crate::profiles::has_parallel_workers(),
            searcher.find_bytes_with_limit(&haystack, None),
        )
    });

    assert!(!workers);
    assert!(!sequential.is_empty());
    assert_eq!(sequential, searcher.find_bytes_with_limit(&haystack, None));
}

#[test]
fn shared_boolean_plan_counts_chunks_like_the_whole_haystack() {
    let config = SearchConfig::builder().boolean_queries(true).build();
    let searcher = Searcher::new(["ERROR AND status=500 OR (WARN AND NOT retry)"], config)
        .expect("boolean query should compile");
    let haystack = (0..8_000)
        .map(|index| {
            let level = ["INFO", "WARN", "ERROR"][index % 3];
            let status = if index % 7 == 0 { 500 } else { 200 };
            let retry = if index % 5 == 0 { " retry" } else { "" };
            format!("{index} {level} status={status}{retry}\n")
        })
        .collect::<String>();
    let Engine::Boolean(engine) = &searcher.engine else {
        panic!("boolean queries should build a boolean engine");
    };
    let bytes = haystack.as_bytes();

    let plan = engine.line_count_plan(bytes, config);
    let splits = line_split_points(bytes, 5);
    let chunked = splits
        .windows(2)
        .map(|window| engine.count_planned_lines(&bytes[window[0]..window[1]], config, &plan))
        .sum::<usize>();

    assert_eq!(chunked, engine.count_matching_lines(bytes, config));
    assert_eq!(
        chunked,
        haystack
            .lines()
            .filter(|line| searcher.contains(line))
            .count()
    );
}

#[test]
fn one_thread_approximate_regions_match_parallel_regions() {
    let config = SearchConfig::builder().max_edit_distance(Some(1)).build();
    let searcher = Searcher::new(["needle"], config).expect("approximate pattern compiles");
    let haystack = (0..250_000)
        .map(|index| match index % 5 {
            0 => "a needle here\n",
            1 => "a needel there\n",
            2 => "no match line.\n",
            3 => "neddle and nedle\n",
            _ => "plain filler text\n",
        })
        .collect::<String>();
    assert!(haystack.len() > 3 * 1024 * 1024);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .expect("a one-thread pool should build");

    let (sequential, first) =
        pool.install(|| (searcher.find(&haystack), searcher.find_first(&haystack)));

    assert!(!sequential.is_empty());
    assert_eq!(sequential, searcher.find(&haystack));
    assert_eq!(first, sequential.first().copied());
}

#[test]
fn parallel_counts_equal_collected_match_counts() {
    let case_insensitive = SearchConfig::builder().case_mode(crate::CaseMode::AsciiInsensitive);
    let configs = [
        SearchConfig::default(),
        case_insensitive.build(),
        case_insensitive.whole_word(true).build(),
        case_insensitive.overlapping(true).build(),
        case_insensitive.max_matches(Some(1_000)).build(),
    ];
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(4)
        .build()
        .expect("a four-thread pool should build");
    // Mixed-case occurrences everywhere, including chunk boundaries, some inside words.
    let mut haystack = b"Abab abab. ABABx ".repeat(40_000);
    let searcher = Searcher::new(["abab"], SearchConfig::default()).expect("pattern compiles");
    let num_chunks = pool.install(|| searcher.exact_chunk_count(haystack.len()));
    for chunk_index in 1..num_chunks {
        let boundary = chunk_index * (haystack.len() / num_chunks);
        haystack[boundary - 2..boundary + 2].copy_from_slice(b"aBAb");
    }
    let haystack = String::from_utf8(haystack).expect("ASCII is UTF-8");

    for config in configs {
        for patterns in [&["abab"][..], &["abab", "ab. "]] {
            let searcher = Searcher::new(patterns.iter().copied(), config)
                .expect("test patterns should compile");

            let (counted, found) =
                pool.install(|| (searcher.count(&haystack), searcher.find(&haystack).len()));

            assert!(found > 0, "{config:?} {patterns:?}");
            assert_eq!(counted, found, "{config:?} {patterns:?}");
        }
    }
}

/// Pieces of text that words are made of and stand between, some of them not UTF-8.
const WORD_PIECES: &[&[u8]] = &[
    b"a",
    b"ab",
    b"b",
    b"A",
    b"7",
    b"_",
    b"-",
    b" ",
    b" ",
    b" ",
    b", ",
    b"\n",
    b"\r\n",
    "\u{43c}\u{438}".as_bytes(),
    "\u{440}".as_bytes(),
    "\u{41c}".as_bytes(),
    "\u{e9}".as_bytes(),
    "e\u{301}".as_bytes(),
    "\u{65e5}".as_bytes(),
    "\u{200d}".as_bytes(),
    "\u{2014}".as_bytes(),
    "\u{1d4b3}".as_bytes(),
    "\u{1f600}".as_bytes(),
    "\u{fffd}".as_bytes(),
    b"\xff",
    b"\xd0",
    b"\x80",
    b"\xe2\x82",
];

/// Draws pieces of text at random, the same ones for the same seed.
struct Pieces(u64);

impl Pieces {
    fn below(&mut self, end: usize) -> usize {
        self.0 = (self.0)
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) as usize % end
    }

    fn text(&mut self, pieces: usize) -> Vec<u8> {
        (0..pieces)
            .flat_map(|_| WORD_PIECES[self.below(WORD_PIECES.len())])
            .copied()
            .collect()
    }

    /// Patterns without line ends, many of which start with others.
    fn patterns(&mut self, count: usize) -> Vec<String> {
        let mut patterns: Vec<String> = Vec::new();
        while patterns.len() < count {
            let start = match self.below(3) {
                0 if !patterns.is_empty() => patterns[self.below(patterns.len())].clone(),
                _ => String::new(),
            };
            let len = 1 + self.below(3);
            if let Ok(end) = String::from_utf8(self.text(len))
                && !end.contains(['\r', '\n'])
            {
                patterns.push(start + &end);
            }
        }
        patterns
    }
}

/// The matches of `patterns` in each line of `text` that a regular expression finds, as in
/// ripgrep.
fn matches_by_regex(patterns: &[String], config: SearchConfig, text: &[u8]) -> Vec<Match> {
    use regex_automata::{meta, util::syntax};

    let mut order: Vec<usize> = (0..patterns.len()).collect();
    if !config.earliest_word_wins {
        order.sort_by_key(|&index| std::cmp::Reverse(patterns[index].len()));
    }
    let fold = if config.case_mode() == CaseMode::AsciiInsensitive {
        "i"
    } else {
        ""
    };
    let expressions: Vec<String> = (order.iter())
        .map(|&index| {
            let literal = regex_syntax::escape(&patterns[index]);
            format!(r"\b{{start-half}}(?{fold}-u:{literal})\b{{end-half}}")
        })
        .collect();
    let regex = meta::Regex::builder()
        .syntax(syntax::Config::new().utf8(false))
        .build_many(&expressions)
        .expect("escaped literals compile");
    let mut matches = Vec::new();
    let mut line_start = 0;
    for line in text.split_inclusive(|&byte| byte == b'\n') {
        matches.extend(regex.find_iter(line).map(|found| Match {
            start: line_start + found.start(),
            end: line_start + found.end(),
            pattern_index: order[found.pattern().as_usize()],
        }));
        line_start += line.len();
    }
    matches
}

/// Checks every way to search `text` for `patterns` as whole words against
/// [`matches_by_regex`].
fn check_whole_words(patterns: &[String], config: SearchConfig, text: &[u8]) {
    let context = || format!("{patterns:?} {config:?} {:?}", bstr::BStr::new(text));
    let searcher = Searcher::new(patterns, config).expect("literal patterns compile");
    let expected = matches_by_regex(patterns, config, text);

    let found = searcher.find_bytes_with_limit(text, None);
    let limited = searcher.find_bytes_with_limit(text, Some(3));

    // Of equal patterns, either may be named.
    let spelled = |found: &[Match]| -> Vec<_> {
        let spelling = |index: usize| match config.case_mode() {
            CaseMode::Sensitive => patterns[index].clone(),
            CaseMode::AsciiInsensitive => patterns[index].to_ascii_lowercase(),
        };
        found
            .iter()
            .map(|found| (found.start, found.end, spelling(found.pattern_index)))
            .collect()
    };
    assert_eq!(spelled(&found), spelled(&expected), "{}", context());
    assert_eq!(limited, found[..found.len().min(3)], "{}", context());
    assert_eq!(
        searcher.count_exact(text, usize::MAX),
        Some(found.len()),
        "{}",
        context()
    );
    assert_eq!(searcher.find_first_in_bytes(text), found.first().copied());
    assert_eq!(searcher.contains_in_bytes(text), !found.is_empty());
    let lines = text
        .split_inclusive(|&byte| byte == b'\n')
        .filter(|line| !matches_by_regex(patterns, config, line).is_empty())
        .count();
    let counted = searcher
        .count_matching_lines_in_reader(text)
        .expect("reading memory never fails");
    assert_eq!(counted, lines, "{}", context());

    let overlapping = SearchConfig {
        overlapping: true,
        ..config
    };
    let spans = |patterns: &[String]| -> Vec<_> {
        let searcher = Searcher::new(patterns, overlapping).expect("literal patterns compile");
        let found = searcher.find_bytes_with_limit(text, None).into_iter();
        found.map(|found| (found.start, found.end)).collect()
    };
    let mut every = spans(patterns);
    let mut each = Vec::new();
    for pattern in patterns {
        let alone = spans(std::slice::from_ref(pattern));
        assert_eq!(
            alone,
            words_one_by_one(pattern, config, text),
            "{}",
            context()
        );
        each.extend(alone);
    }
    every.sort_unstable();
    each.sort_unstable();
    assert_eq!(every, each, "{}", context());
}

/// The spans of the whole words `pattern` in `text`, each start tried in turn.
fn words_one_by_one(pattern: &str, config: SearchConfig, text: &[u8]) -> Vec<(usize, usize)> {
    text.windows(pattern.len())
        .enumerate()
        .map(|(start, window)| (window, start, start + pattern.len()))
        .filter(|&(window, start, end)| {
            let is_equal = match config.case_mode() {
                CaseMode::Sensitive => window == pattern.as_bytes(),
                CaseMode::AsciiInsensitive => window.eq_ignore_ascii_case(pattern.as_bytes()),
            };
            is_equal && crate::is_word_boundary(text, start, end)
        })
        .map(|(_, start, end)| (start, end))
        .collect()
}

fn whole_word_configs() -> impl Iterator<Item = SearchConfig> {
    let config = SearchConfig::builder().whole_word(true);
    [CaseMode::Sensitive, CaseMode::AsciiInsensitive]
        .into_iter()
        .flat_map(move |case_mode| {
            [false, true].map(|earliest_word_wins| SearchConfig {
                earliest_word_wins,
                ..config.case_mode(case_mode).build()
            })
        })
}

#[test]
fn whole_words_are_those_a_regular_expression_finds() {
    let mut pieces = Pieces(7);
    for round in 0..60 {
        // More patterns than packed search takes in the last of each ten rounds.
        let count = [1, 1, 2, 3, 3, 5, 8, 17, 30, 140][round % 10];
        let patterns = pieces.patterns(count);
        let len = 1 + pieces.below(400);
        let text = pieces.text(len);
        for config in whole_word_configs() {
            check_whole_words(&patterns, config, &text);
        }
    }
}

#[test]
fn whole_words_are_found_across_the_pieces_of_a_split_text() {
    let mut pieces = Pieces(11);
    let mut text = pieces.text(400_000);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(4)
        .build()
        .expect("a four-thread pool should build");
    for one_line in [false, true] {
        if one_line {
            text.iter_mut()
                .filter(|byte| **byte == b'\n')
                .for_each(|byte| *byte = b'x');
        }
        for count in [1, 4, 150] {
            let patterns = pieces.patterns(count);
            for config in whole_word_configs() {
                let searcher = Searcher::new(&patterns, config).expect("literal patterns compile");
                pool.install(|| {
                    assert!(searcher.exact_split_points(&text).is_some(), "{patterns:?}");
                    assert_eq!(
                        searcher.find_bytes_with_limit(&text, None),
                        searcher.find_sequential(&text, usize::MAX),
                        "{patterns:?} {config:?}"
                    );
                    assert_eq!(
                        searcher.count_exact(&text, usize::MAX),
                        Some(searcher.find_sequential(&text, usize::MAX).len()),
                        "{patterns:?} {config:?}"
                    );
                });
            }
        }
    }
}

#[test]
fn whole_words_end_a_pair_scan_as_they_do_elsewhere() {
    // The scan stops short of the end, which the engine searches from inside a word there.
    let config = SearchConfig::builder().whole_word(true).build();
    let searcher = Searcher::new(["needle", "thread"], config).expect("literal patterns compile");
    let filler = "nothing to see on this line\n".repeat(20_000);
    for padding in 0..100 {
        for joined in ["x", "\u{e9}", "\u{43c}"] {
            let end = format!("{joined}needle{}", ".".repeat(padding));

            let counted = searcher.count_matching_lines(&format!("{filler}{end}"));

            assert_eq!(counted, 0, "{end}");
        }
    }
}

#[test]
fn line_splits_skip_the_targets_that_a_long_line_covers() {
    let long = "x".repeat(60);

    assert_eq!(
        line_split_points(format!("{long}\n{}", "ab\n".repeat(13)).as_bytes(), 10),
        [0, 61, 73, 82, 91, 100]
    );
    assert_eq!(line_split_points(long.as_bytes(), 10), [0, 60]);
    assert_eq!(line_split_points(b"a\nb\n", 2), [0, 4]);
}

fn json_searcher(pattern: &str) -> Searcher {
    let config = SearchConfig::builder()
        .structured_mode(Some(StructuredMode::Json))
        .build();
    Searcher::new([pattern], config).expect("pattern compiles")
}

#[test]
fn yaml_sequence_navigation_handles_empty_items_and_crlf_mappings() {
    let sequence = "- first\n-\n  a: 1\n- last\n";
    let found = yaml_searcher("$[1]")
        .find_structured(sequence)
        .expect("the empty item reads");
    assert_eq!(found.len(), 1);
    assert!(found[0].node_text.contains("a: 1"));
    assert_eq!(
        yaml_searcher("$[1]").find_structured_values::<serde_json::Value>(sequence),
        Ok(vec![serde_json::json!({"a": 1})])
    );
    assert_eq!(
        yaml_searcher("$[2]").find_structured_values::<String>(sequence),
        Ok(vec!["last".to_owned()])
    );

    let nested = "a:\n- first\n-\n  b: 2\n- last\n";
    let found = yaml_searcher("$.a[1]")
        .find_structured(nested)
        .expect("the nested empty item reads");
    assert_eq!(found.len(), 1);
    assert!(found[0].node_text.contains("b: 2"));
    assert_eq!(
        yaml_searcher("$.a[1]").find_structured_values::<serde_json::Value>(nested),
        Ok(vec![serde_json::json!({"b": 2})])
    );

    let crlf = "- key:\r\n  nested: 1\r\n- next\r\n";
    let found = yaml_searcher("$[0]")
        .find_structured(crlf)
        .expect("the CRLF mapping reads");
    assert_eq!(found.len(), 1);
    assert!(found[0].node_text.contains("key:"));
    assert_eq!(
        yaml_searcher("$[1]").find_structured_values::<String>(crlf),
        Ok(vec!["next".to_owned()])
    );
}

#[test]
fn structured_values_are_read_in_document_order() {
    let text = r#"{"items":[{"name":"é\n","n":2},{"name":"b","n":null}]}"#;

    let names: Vec<String> = json_searcher("$.items[*].name")
        .find_structured_values(text)
        .expect("names are strings");
    let numbers: Vec<Option<u64>> = json_searcher("$.items[*].n")
        .find_structured_values(text)
        .expect("numbers are optional");
    let lines: Vec<u64> = json_searcher("$.n")
        .find_structured_values("{\"n\":1}\n{\"n\":2}\n")
        .expect("JSON Lines are read");

    assert_eq!(names, ["é\n", "b"]);
    assert_eq!(numbers, [Some(2), None]);
    assert_eq!(lines, [1, 2]);
}

#[test]
fn many_structured_values_are_read_like_few() {
    let numbers: Vec<usize> = (0..4 * super::VALUES_TASK_COST / super::VALUE_COST).collect();
    let text = serde_json::to_string(&numbers).expect("numbers serialize");
    let searcher = json_searcher("$[*]");

    let values: Vec<usize> = searcher
        .find_structured_values(&text)
        .expect("numbers are read");
    let error = searcher
        .find_structured_values::<u8>(&text)
        .expect_err("256 is too large");

    assert_eq!(values, numbers);
    let start = text.find("256").expect("256 is in the list");
    let position = format!("bytes {start}..{}", start + 3);
    assert!(error.to_string().contains(&position), "{error}");
}

#[test]
fn structured_values_need_json() {
    let yaml = SearchConfig::builder()
        .structured_mode(Some(StructuredMode::Yaml))
        .build();
    let read = |config| {
        Searcher::new(["$.a"], config)
            .expect("pattern compiles")
            .find_structured_values::<u64>("a: 1")
    };

    assert!(matches!(
        read(yaml),
        Err(SearchError::StructuredParse {
            mode: StructuredMode::Yaml,
            ..
        })
    ));
    assert_eq!(
        read(SearchConfig::default()),
        Err(SearchError::StructuredModeDisabled)
    );
}

#[test]
fn structured_values_come_from_valid_json_only() {
    let filler = r#"{"a":1,"text":"\"é\"]"},"#.repeat(60_000);
    let invalid = [
        "[1 2]",
        "[1,]",
        "[,1]",
        r#"{"b":1,}"#,
        r#"{"b" 1}"#,
        r#"{"b":1 "c":2}"#,
        r#"{"b":1,"b":2}"#,
        "01",
        "1.",
        "-",
        "1e400",
        "tru",
        "NaN",
        r#""\x""#,
        r#""\ud800""#,
        "\"\u{1}\"",
        "'b'",
        "\u{feff}1",
        "]",
    ];
    for pattern in ["$.a", "$..a", "$.a > 0", "$.nowhere"] {
        let searcher = json_searcher(pattern);
        let read = |text: &str| searcher.find_structured_values::<u64>(text);

        for value in invalid {
            for text in [
                format!(r#"{{"b":{value},"a":1}}"#),
                format!(r#"{{"a":1,"b":{value}}}"#),
                format!("{{\"a\":1}}\n{{\"a\":1,\"b\":{value}}}"),
                format!(r#"{{"b":[{filler}{value}],"a":1}}"#),
            ] {
                assert!(read(&text).is_err(), "{pattern} in JSON with {value}");
            }
        }
        for text in ["{\"a\":1}\u{feff}{\"a\":1}", "null1", "[1]true[2]false0"] {
            assert!(read(text).is_err(), "{pattern} in {text}");
        }
    }
}
