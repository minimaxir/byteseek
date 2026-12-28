use byteseek::{CaseMode, Match, SearchConfig, SearchConfigBuilder, SearchError, Searcher};

fn build_searcher(patterns: &[&str], config: SearchConfig) -> Searcher {
    Searcher::new(patterns.iter().copied(), config).expect("searcher should build")
}

#[test]
fn boolean_queries_are_opt_in_for_plain_text_search() {
    let haystack = "time AND date\ndate before time\n";

    let literal = build_searcher(&["time AND date"], SearchConfig::default());
    assert_eq!(
        literal
            .find_lines(haystack)
            .into_iter()
            .map(|line| line.line)
            .collect::<Vec<_>>(),
        vec!["time AND date"]
    );

    let boolean = build_searcher(
        &["time AND date"],
        SearchConfig::builder().boolean_queries(true).build(),
    );
    assert_eq!(
        boolean
            .find_lines(haystack)
            .into_iter()
            .map(|line| line.line)
            .collect::<Vec<_>>(),
        vec!["time AND date", "date before time"]
    );
}

#[test]
fn boolean_and_matches_are_order_insensitive_per_line() {
    let haystack = "time before date\ndate before time\ntime only\n";
    let searcher = build_searcher(
        &["time AND date"],
        SearchConfig::builder().boolean_queries(true).build(),
    );

    let lines = searcher.find_lines(haystack);
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0].line, "time before date");
    assert_eq!(lines[1].line, "date before time");
    let span = |start, end| Match {
        start,
        end,
        pattern_index: 0,
    };
    // Matches are the query's terms, wherever they are on the line.
    assert_eq!(lines[0].matches.as_slice(), [span(0, 4), span(12, 16)]);
    assert_eq!(lines[1].matches.as_slice(), [span(0, 4), span(12, 16)]);
}

#[test]
fn matches_are_positive_terms_or_the_line_a_negation_selects() {
    let config = SearchConfig::builder().boolean_queries(true).build();
    let searcher = build_searcher(&["ERROR AND NOT retry", "NOT ok"], config);
    let haystack = "ERROR x ERROR
ERROR retry
ok
warn
";
    let span = |start, end, pattern_index| Match {
        start,
        end,
        pattern_index,
    };

    let found = searcher.find(haystack);

    // The first line holds both queries; only the first query has terms to show. The last
    // line holds only through `NOT ok`, so the whole line is its match.
    assert_eq!(
        found,
        [
            span(0, 5, 0),
            span(8, 13, 0),
            span(14, 25, 1),
            span(29, 33, 1)
        ]
    );
    assert_eq!(searcher.find_first(haystack), Some(span(0, 5, 0)));
    assert_eq!(searcher.count(haystack), 4);
    assert_eq!(searcher.count_matching_lines(haystack), 3);
}

#[test]
fn overlapping_terms_of_several_queries_keep_the_leftmost_unless_overlapping() {
    let queries = ["cat AND category", "category AND NOT dog"];
    let span = |start, end, pattern_index| Match {
        start,
        end,
        pattern_index,
    };
    let plain = build_searcher(
        &queries,
        SearchConfig::builder().boolean_queries(true).build(),
    );
    let overlapping = build_searcher(
        &queries,
        SearchConfig::builder()
            .boolean_queries(true)
            .overlapping(true)
            .build(),
    );

    assert_eq!(plain.find("category"), [span(0, 8, 0)]);
    assert_eq!(
        overlapping.find("category"),
        [span(0, 8, 0), span(0, 3, 0), span(0, 8, 1)]
    );
}

#[test]
fn boolean_queries_support_nested_logic_and_not_clauses() {
    let haystack = concat!(
        "2026 INFO service=auth status=200 message=handled\n",
        "2026 ERROR service=auth status=500 message=handled\n",
        "2026 WARN service=billing status=200 message=handled\n",
        "2026 WARN service=auth status=200 ignored\n",
    );
    let query = "((ERROR AND status=500) OR (WARN AND service=billing)) AND NOT ignored";
    let searcher = build_searcher(
        &[query],
        SearchConfig::builder().boolean_queries(true).build(),
    );

    let lines = searcher.find_lines(haystack);
    assert_eq!(
        lines.into_iter().map(|line| line.line).collect::<Vec<_>>(),
        vec![
            "2026 ERROR service=auth status=500 message=handled",
            "2026 WARN service=billing status=200 message=handled",
        ]
    );
}

#[test]
fn boolean_queries_support_both_quote_styles_with_whitespace() {
    let haystack = concat!(
        "clock date stamp event\n",
        "date stamp only\n",
        "clock only\n",
        "clock\n",
    );
    let searcher = build_searcher(
        &[r#""date stamp" AND clock OR 'clock only'"#],
        SearchConfig::builder().boolean_queries(true).build(),
    );

    assert_eq!(
        searcher
            .find_lines(haystack)
            .into_iter()
            .map(|line| line.line)
            .collect::<Vec<_>>(),
        vec!["clock date stamp event", "clock only"]
    );
}

#[test]
fn boolean_queries_respect_not_and_or_precedence() {
    let haystack = "alpha\nbeta\nbeta gamma\nalpha gamma\ngamma\n";
    let searcher = build_searcher(
        &["alpha OR beta AND NOT gamma"],
        SearchConfig::builder().boolean_queries(true).build(),
    );

    assert_eq!(
        searcher
            .find_lines(haystack)
            .into_iter()
            .map(|line| line.line)
            .collect::<Vec<_>>(),
        vec!["alpha", "beta", "alpha gamma"]
    );
}

#[test]
fn boolean_queries_reject_malformed_expressions() {
    let error = match Searcher::new(
        ["time AND (date OR"],
        SearchConfig::builder().boolean_queries(true).build(),
    ) {
        Ok(_) => panic!("malformed boolean query should fail"),
        Err(error) => error,
    };

    assert_eq!(
        error,
        SearchError::InvalidBooleanPattern {
            index: 0,
            message: "boolean query is missing a literal or parenthesized clause".to_owned(),
        }
    );
}

/// Reference evaluator for one query, given a line-local term-presence test.
type LineOracle = fn(&dyn Fn(&str) -> bool) -> bool;

#[test]
fn sampled_clause_planning_preserves_line_counts() {
    const WORDS: [&str; 6] = ["ERROR", "WARN", "status=500", "status=200", "auth", "TRACE"];
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut haystack = String::new();
    let mut lines = Vec::new();
    // Large enough (about 1 MB) for parallel line counting, whose chunks share one plan.
    for _ in 0..40_000 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let line = WORDS
            .iter()
            .enumerate()
            .filter(|(index, _)| (state >> (index * 3)) & 0b111 < 3)
            .map(|(_, word)| *word)
            .collect::<Vec<_>>()
            .join(" filler ");
        haystack.push_str(&line);
        haystack.push_str(if state.is_multiple_of(5) {
            "\r\n"
        } else {
            "\n"
        });
        lines.push(line);
    }
    let has = |line: &str, term: &str| line.contains(term);
    let queries: [(&str, LineOracle); 4] = [
        ("ERROR AND status=500", |t| t("ERROR") && t("status=500")),
        ("status=200 AND WARN AND NOT TRACE", |t| {
            t("status=200") && t("WARN") && !t("TRACE")
        }),
        (
            "((ERROR AND status=500) OR (WARN AND status=200)) AND auth AND NOT TRACE",
            |t| {
                ((t("ERROR") && t("status=500")) || (t("WARN") && t("status=200")))
                    && t("auth")
                    && !t("TRACE")
            },
        ),
        ("auth AND NOT auth", |t| t("auth") && !t("auth")),
    ];
    let config = SearchConfig::builder().boolean_queries(true).build();

    for (query, oracle) in queries {
        let expected = lines
            .iter()
            .filter(|line| oracle(&|term| has(line, term)))
            .count();
        let searcher = build_searcher(&[query], config);
        assert_eq!(
            searcher.count_matching_lines(&haystack),
            expected,
            "{query}"
        );
        assert_eq!(searcher.find_lines(&haystack).len(), expected, "{query}");
    }
}

#[test]
fn deep_and_wide_boolean_queries_stay_bounded() {
    let config = SearchConfig::builder().boolean_queries(true).build();
    let too_deep = [
        format!("{}a{}", "(".repeat(100_000), ")".repeat(100_000)),
        format!("{}a", "NOT ".repeat(100_000)),
        vec!["a"; 100_000].join(" OR "),
    ];
    for query in &too_deep {
        assert!(matches!(
            Searcher::new([query.as_str()], config),
            Err(SearchError::InvalidBooleanPattern { index: 0, .. })
        ));
    }
    let nested = format!("{}a{}", "(".repeat(100), ")".repeat(100));
    assert_eq!(
        build_searcher(&[&nested], config).count_matching_lines("a\nb\n"),
        1
    );

    // Sixteen million clauses if every conjunction were multiplied out.
    let wide = (0..24)
        .map(|index| format!("(a{index}x OR b{index}x)"))
        .collect::<Vec<_>>()
        .join(" AND ");
    let all_left = (0..24)
        .map(|index| format!("a{index}x"))
        .collect::<Vec<_>>()
        .join(" ");
    let haystack = format!("{all_left}\na0x b1x\n{all_left} tail\n");
    let searcher = build_searcher(&[&wide], config);

    assert_eq!(searcher.count_matching_lines(&haystack), 2);
    assert_eq!(searcher.find_lines(&haystack).len(), 2);
}

#[test]
fn quoted_boolean_literals_keep_text_beyond_ascii() {
    let config = SearchConfig::builder().boolean_queries(true).build();
    let searcher = build_searcher(&["\"café au lait\" AND NOT \"thé\\\"vert\""], config);
    let haystack = "un café au lait\ncafe au lait\ncafé au lait et thé\"vert\n";

    let lines = searcher
        .find_lines(haystack)
        .into_iter()
        .map(|line| line.line_number)
        .collect::<Vec<_>>();

    assert_eq!(lines, [1]);
    assert_eq!(searcher.count_matching_lines(haystack), 1);
}

#[test]
fn terms_that_share_bytes_are_each_found_where_they_overlap() {
    let config = SearchConfig::builder().boolean_queries(true).build();
    let cases = [
        ("cat AND category", "category\ncat\n", 1),
        ("abc AND bcd", "abcd\nabc bcd\nabc\n", 2),
        ("(cat AND category) OR NOT zzz", "category\nzzz\n", 1),
    ];

    for (query, haystack, matching_lines) in cases {
        let searcher = build_searcher(&[query], config);

        assert_eq!(
            searcher.find_lines(haystack).len(),
            matching_lines,
            "{query}"
        );
        assert_eq!(
            searcher.count_matching_lines(haystack),
            matching_lines,
            "{query}"
        );
        assert_eq!(searcher.contains(haystack), matching_lines > 0, "{query}");
    }
    // Where two terms of one query overlap, the leftmost is the match.
    let searcher = build_searcher(&["abc AND bcd"], config);
    assert_eq!(
        searcher
            .find("abcd\nabc bcd\nabc\n")
            .iter()
            .map(|found| (found.start, found.end))
            .collect::<Vec<_>>(),
        [(0, 3), (5, 8), (9, 12)]
    );
}

/// A small deterministic generator, so that failures reproduce.
struct Xorshift(u64);

impl Xorshift {
    fn below(&mut self, bound: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 >> 33).expect("31 bits fit") % bound
    }

    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len())]
    }
}

/// A query as the reference evaluates it, printed with its parentheses.
enum Query {
    Term(String),
    Not(Box<Query>),
    Binary(&'static str, Box<Query>, Box<Query>),
}

impl Query {
    fn random(random: &mut Xorshift, vocabulary: &[&str], depth: usize) -> Self {
        let operand = |random: &mut Xorshift| Box::new(Self::random(random, vocabulary, depth - 1));
        match random.below(if depth == 0 { 1 } else { 7 }) {
            0 => Self::Term(random.pick(vocabulary).to_owned()),
            1 | 2 => Self::Not(operand(random)),
            3 | 4 => Self::Binary("AND", operand(random), operand(random)),
            _ => Self::Binary("OR", operand(random), operand(random)),
        }
    }

    /// `(terms)` joined with `OR`, as word lists are written.
    fn any_of(random: &mut Xorshift, vocabulary: &[&str], count: usize) -> Self {
        (1..count).fold(Self::random(random, vocabulary, 0), |query, _| {
            let term = Self::random(random, vocabulary, 0);
            Self::Binary("OR", Box::new(query), Box::new(term))
        })
    }

    fn text(&self) -> String {
        match self {
            Self::Term(term) => format!("\"{term}\""),
            Self::Not(query) => format!("NOT ({})", query.text()),
            Self::Binary(operator, left, right) => {
                // A chain needs no parentheses, and long ones would nest too deeply.
                let left = match left.as_ref() {
                    Self::Binary(inner, ..) if inner == operator => left.text(),
                    _ => format!("({})", left.text()),
                };
                format!("{left} {operator} ({})", right.text())
            }
        }
    }

    fn holds(&self, has: &impl Fn(&str) -> bool) -> bool {
        match self {
            Self::Term(term) => has(term),
            Self::Not(query) => !query.holds(has),
            Self::Binary("AND", left, right) => left.holds(has) && right.holds(has),
            Self::Binary(_, left, right) => left.holds(has) || right.holds(has),
        }
    }

    /// Adds the terms under an even number of `NOT`s.
    fn positive_terms<'a>(&'a self, positive: bool, terms: &mut Vec<&'a str>) {
        match self {
            Self::Term(term) if positive => terms.push(term),
            Self::Term(_) => {}
            Self::Not(query) => query.positive_terms(!positive, terms),
            Self::Binary(_, left, right) => {
                left.positive_terms(positive, terms);
                right.positive_terms(positive, terms);
            }
        }
    }
}

/// The spans of `term` in `line`, trying every offset.
fn occurrences(line: &str, term: &str, config: SearchConfig) -> Vec<(usize, usize)> {
    let is_word =
        |byte: Option<&u8>| byte.is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'_');
    let bytes = line.as_bytes();
    (0..(bytes.len() + 1).saturating_sub(term.len()))
        .map(|start| (start, start + term.len()))
        .filter(|&(start, end)| {
            let same = match config.case_mode() {
                CaseMode::Sensitive => &bytes[start..end] == term.as_bytes(),
                CaseMode::AsciiInsensitive => {
                    bytes[start..end].eq_ignore_ascii_case(term.as_bytes())
                }
            };
            let bounded = !is_word(start.checked_sub(1).and_then(|before| bytes.get(before)))
                && !is_word(bytes.get(end));
            same && (bounded || !config.whole_word())
        })
        .collect()
}

/// The matches of each line of `haystack` some query holds on, by offset from the line.
fn reference_lines(
    queries: &[Query],
    haystack: &str,
    config: SearchConfig,
) -> Vec<(usize, Vec<Match>)> {
    let mut offset = 0;
    let mut lines = Vec::new();
    for raw_line in haystack.split_inclusive('\n') {
        let line = raw_line.trim_end_matches('\n');
        let line = line.strip_suffix('\r').unwrap_or(line);
        let holding = (0..queries.len())
            .filter(|&index| {
                queries[index].holds(&|term| !occurrences(line, term, config).is_empty())
            })
            .collect::<Vec<_>>();
        let mut found = Vec::new();
        for &pattern_index in &holding {
            let mut terms = Vec::new();
            queries[pattern_index].positive_terms(true, &mut terms);
            for (start, end) in terms
                .iter()
                .flat_map(|term| occurrences(line, term, config))
            {
                found.push(Match {
                    start,
                    end,
                    pattern_index,
                });
            }
        }
        found.sort_by_key(|matched| {
            (
                matched.start,
                matched.pattern_index,
                std::cmp::Reverse(matched.end),
            )
        });
        found.dedup();
        if !config.overlapping() {
            let mut last_end = 0;
            found.retain(|matched| {
                let kept = matched.start >= last_end;
                last_end = if kept { matched.end } else { last_end };
                kept
            });
        }
        if let (true, Some(&pattern_index)) = (found.is_empty(), holding.first()) {
            found.push(Match {
                start: 0,
                end: line.len(),
                pattern_index,
            });
        }
        if !found.is_empty() {
            lines.push((offset, found));
        }
        offset += raw_line.len();
    }
    lines
}

fn random_haystack(random: &mut Xorshift, vocabulary: &[&str], lines: usize) -> String {
    let mut haystack = String::new();
    for index in 0..lines {
        for _ in 0..random.below(7) {
            let word = random.pick(vocabulary);
            haystack.push_str(&match random.below(4) {
                0 => word.to_uppercase(),
                _ => word.to_owned(),
            });
            haystack.push_str(random.pick(&[" ", " ", ", ", "x", ""]));
        }
        let last = index + 1 == lines && random.below(2) == 0;
        haystack.push_str(if last {
            ""
        } else {
            random.pick(&["\n", "\n", "\r\n"])
        });
    }
    haystack
}

/// Compares every way to search with the reference.
fn assert_matches_reference(queries: &[Query], haystack: &str, builder: SearchConfigBuilder) {
    let config = builder.build();
    let texts = queries.iter().map(Query::text).collect::<Vec<_>>();
    let context = || format!("{texts:?} {config:?} {:.300?}", haystack);
    let searcher = Searcher::new(&texts, config).expect("random queries compile");
    let lines = reference_lines(queries, haystack, config);
    let expected = lines
        .iter()
        .flat_map(|(offset, found)| {
            found.iter().map(move |matched| Match {
                start: offset + matched.start,
                end: offset + matched.end,
                ..*matched
            })
        })
        .collect::<Vec<_>>();

    assert_eq!(searcher.find(haystack), expected, "{}", context());
    assert_eq!(searcher.count(haystack), expected.len(), "{}", context());
    assert_eq!(
        searcher.find_first(haystack),
        expected.first().copied(),
        "{}",
        context()
    );
    assert_eq!(
        searcher.contains(haystack),
        !expected.is_empty(),
        "{}",
        context()
    );
    assert_eq!(
        searcher.count_matching_lines(haystack),
        lines.len(),
        "{}",
        context()
    );
    for found in [
        searcher.find_lines(haystack),
        searcher.find_lines_parallel(haystack),
    ] {
        let found = found
            .iter()
            .map(|line| line.matches.to_vec())
            .collect::<Vec<_>>();
        let expected = lines.iter().map(|(_, found)| found.clone());
        assert_eq!(found, expected.collect::<Vec<_>>(), "{}", context());
    }
    for limit in [3, 300] {
        let limited = Searcher::new(&texts, builder.max_matches(Some(limit)).build())
            .expect("random queries compile");
        assert_eq!(
            limited.find(haystack),
            expected[..expected.len().min(limit)],
            "{}",
            context()
        );
    }
}

/// Every combination of case, whole-word and overlapping matching of boolean queries.
fn boolean_configs() -> impl Iterator<Item = SearchConfigBuilder> {
    (0..8).map(|flags| {
        SearchConfig::builder()
            .boolean_queries(true)
            .case_mode(if flags & 1 == 0 {
                CaseMode::Sensitive
            } else {
                CaseMode::AsciiInsensitive
            })
            .whole_word(flags & 2 != 0)
            .overlapping(flags & 4 != 0)
    })
}

#[test]
fn negated_negations_select_what_their_terms_do() {
    let config = SearchConfig::builder().boolean_queries(true).build();
    let haystack = "apple pie\ncherry tart\nplain\n";
    let cases = [
        ("NOT (NOT apple)", "apple", &[1][..]),
        ("cherry OR NOT (NOT apple)", "cherry OR apple", &[1, 2]),
        ("NOT (NOT apple AND NOT cherry)", "apple OR cherry", &[1, 2]),
        ("NOT (NOT apple OR NOT pie)", "apple AND pie", &[1]),
        ("NOT NOT NOT apple", "NOT apple", &[2, 3]),
    ];

    for (query, plain, expected) in cases {
        let searcher = build_searcher(&[query], config);
        let lines = searcher.find_lines(haystack);

        let numbers = lines.iter().map(|line| line.line_number);
        assert_eq!(numbers.collect::<Vec<_>>(), expected, "{query}");
        assert_eq!(
            lines,
            build_searcher(&[plain], config).find_lines(haystack),
            "{query}"
        );
    }
}

#[test]
fn random_queries_match_a_naive_evaluation() {
    // Terms hold, start, and continue one another, and differ only in case.
    const VOCABULARY: [&str; 12] = [
        "a", "ab", "aba", "bca", "cab", "cat", "category", "Dog", "dog", "do", "go", "zebra",
    ];
    let mut random = Xorshift(0x2545_f491_4f6c_dd1d);

    for builder in boolean_configs() {
        for round in 0..1_000 {
            let queries = (0..1 + random.below(3))
                .map(|_| {
                    let depth = random.below(5);
                    Query::random(&mut random, &VOCABULARY, depth)
                })
                .collect::<Vec<_>>();
            // Some texts are long enough for the search to plan by samples of them.
            let lines = if round % 200 == 0 {
                6_000
            } else {
                random.below(12)
            };
            let haystack = random_haystack(&mut random, &VOCABULARY, lines);

            assert_matches_reference(&queries, &haystack, builder);
        }
    }
}

#[test]
fn random_word_lists_match_a_naive_evaluation() {
    let syllables = ["ka", "ro", "mi", "tel", "su", "van", "de", "lor"];
    let words = (0..512)
        .map(|index| {
            let [first, second, third] =
                [index / 64, index / 8 % 8, index % 8].map(|syllable| syllables[syllable]);
            format!("{first}{second}{third}")
        })
        .collect::<Vec<_>>();
    let vocabulary = words.iter().map(String::as_str).collect::<Vec<_>>();
    let mut random = Xorshift(0x9e37_79b9_7f4a_7c15);

    for builder in boolean_configs() {
        // The last haystack is long enough to be searched in parallel.
        for (count, lines) in [
            (3, 40),
            (12, 200),
            (40, 200),
            (150, 200),
            (6, 6_000),
            (60, 30_000),
        ] {
            // Debug builds make the reference slow, so few configurations take the long text.
            if lines > 10_000 && builder.build().whole_word() {
                continue;
            }
            let wanted = Query::any_of(&mut random, &vocabulary, count);
            let unwanted = Query::Not(Box::new(Query::any_of(&mut random, &vocabulary, count)));
            let join =
                |operator, left, right| Query::Binary(operator, Box::new(left), Box::new(right));
            let queries = match random.below(3) {
                0 => vec![join("AND", wanted, unwanted)],
                1 => vec![join("OR", wanted, unwanted)],
                _ => vec![wanted, unwanted],
            };
            let haystack = random_haystack(&mut random, &vocabulary, lines);

            assert_matches_reference(&queries, &haystack, builder);
        }
    }
}
