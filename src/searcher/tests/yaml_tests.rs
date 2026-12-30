use super::{SearchConfig, Searcher};
use crate::{StructuredMode, StructuredPredicateHandling};

fn yaml_searcher(pattern: &str) -> Searcher {
    let config = SearchConfig::builder()
        .structured_mode(Some(StructuredMode::Yaml))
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
fn yaml_values_reject_invalid_documents_for_every_path_kind() {
    let invalid = [
        "a: 1\nb: [1, 2\n",
        "[a] ]\n",
        "--- >\nline1\nline2\n",
        "{x: :x}",
        "%FOO bar",
    ];
    for pattern in ["$.a", "$..a", "$.nowhere", "$"] {
        let searcher = yaml_searcher(pattern);
        for text in invalid {
            assert!(
                searcher.find_structured_values::<u64>(text).is_err(),
                "{pattern} accepted {text:?}"
            );
        }
    }
}

#[test]
fn yaml_values_read_scalars_collections_and_128_bit_integers() {
    let text = concat!(
        "mode: 0755\n",
        "octal: 0o755\n",
        "enabled: yes\n",
        "disabled: off\n",
        "nothing: ~\n",
        "quoted: '0755'\n",
        "large: 170141183460469231731687303715884105727\n",
        "unsigned: 340282366920938463463374607431768211455\n",
        "items: [1, 2]\n",
    );
    assert_eq!(
        yaml_searcher("$.mode").find_structured_values::<u16>(text),
        Ok(vec![755])
    );
    assert_eq!(
        yaml_searcher("$.octal").find_structured_values::<u16>(text),
        Ok(vec![493])
    );
    assert_eq!(
        yaml_searcher("$.enabled").find_structured_values::<bool>(text),
        Ok(vec![true])
    );
    assert_eq!(
        yaml_searcher("$.disabled").find_structured_values::<bool>(text),
        Ok(vec![false])
    );
    assert_eq!(
        yaml_searcher("$.nothing").find_structured_values::<Option<u8>>(text),
        Ok(vec![None])
    );
    assert_eq!(
        yaml_searcher("$.quoted").find_structured_values::<String>(text),
        Ok(vec!["0755".to_owned()])
    );
    assert_eq!(
        yaml_searcher("$.large").find_structured_values::<i128>(text),
        Ok(vec![i128::MAX])
    );
    assert_eq!(
        yaml_searcher("$.unsigned").find_structured_values::<u128>(text),
        Ok(vec![u128::MAX])
    );
    assert_eq!(
        yaml_searcher("$.items").find_structured_values::<Vec<u8>>(text),
        Ok(vec![vec![1, 2]])
    );
    assert_eq!(
        yaml_searcher("$.mode").find_structured_values::<String>(text),
        Ok(vec!["0755".to_owned()])
    );
}

#[test]
fn yaml_values_validate_repeated_keys_but_apply_merges() {
    for pattern in ["$.a", "$..a", "$.nowhere"] {
        assert!(
            yaml_searcher(pattern)
                .find_structured_values::<u64>("a: 1\na: 2\n")
                .is_err()
        );
    }
    let merged = "base: &base {x: 1, y: 2}\njob:\n  <<: *base\n  x: 3\n";
    let value: serde_json::Value = yaml_searcher("$.job")
        .find_structured_values::<serde_json::Value>(merged)
        .expect("merged mapping reads")[0]
        .clone();
    assert_eq!(value, serde_json::json!({"x": 3, "y": 2}));
}

#[test]
fn yaml_values_cover_aliases_streams_crlf_bom_and_limits() {
    let aliased = "a: &a {x: 1}\nb: *a\n";
    let value: serde_json::Value = yaml_searcher("$.b")
        .find_structured_values::<serde_json::Value>(aliased)
        .expect("alias reads")[0]
        .clone();
    assert_eq!(value, serde_json::json!({"x": 1}));

    let stream = "\u{feff}---\r\na: 1\r\n...\r\n---\r\n# empty\r\n---\r\na: 2\r\n";
    assert_eq!(
        yaml_searcher("$[0].a").find_structured_values::<u64>(stream),
        Ok(vec![1])
    );
    assert_eq!(
        yaml_searcher("$[2].a").find_structured_values::<u64>(stream),
        Ok(vec![2])
    );
    assert!(
        yaml_searcher("$")
            .find_structured_values::<u64>(stream)
            .is_ok()
    );

    let config = SearchConfig::builder()
        .structured_mode(Some(StructuredMode::Yaml))
        .max_matches(Some(1))
        .build();
    let searcher = Searcher::new(["$.a"], config).expect("pattern compiles");
    assert_eq!(
        searcher.find_structured_values::<u64>("a: 1\nb: 2\n"),
        Ok(vec![1])
    );
}

#[test]
fn yaml_values_cover_block_scalars_and_standard_tags() {
    let text = concat!(
        "a: |2\n    one\n   two\n",
        "b: >-2\n    one\n    two\n",
        "c: |+2\n    one\n\n",
        "d: !!str 1\n",
        "e: !!int '0x10'\n",
        "f: !!float 123\n",
        "g: !!bool 'yes'\n",
        "h: !!null anything\n",
        "i: !!binary SGVsbG8=\n",
        "j: !unknown 1\n",
    );
    assert_eq!(
        yaml_searcher("$.a").find_structured_values::<String>(text),
        Ok(vec!["  one\n two\n".to_owned()])
    );
    assert_eq!(
        yaml_searcher("$.b").find_structured_values::<String>(text),
        Ok(vec!["  one\n  two".to_owned()])
    );
    assert_eq!(
        yaml_searcher("$.c").find_structured_values::<String>(text),
        Ok(vec!["  one\n\n".to_owned()])
    );
    assert_eq!(
        yaml_searcher("$.d").find_structured_values::<String>(text),
        Ok(vec!["1".to_owned()])
    );
    assert_eq!(
        yaml_searcher("$.e").find_structured_values::<u8>(text),
        Ok(vec![16])
    );
    assert_eq!(
        yaml_searcher("$.f").find_structured_values::<f64>(text),
        Ok(vec![123.0])
    );
    assert_eq!(
        yaml_searcher("$.g").find_structured_values::<bool>(text),
        Ok(vec![true])
    );
    assert_eq!(
        yaml_searcher("$.h").find_structured_values::<Option<u8>>(text),
        Ok(vec![None])
    );
    assert_eq!(
        yaml_searcher("$.j").find_structured_values::<u8>(text),
        Ok(vec![1])
    );
    assert!(
        yaml_searcher("$.i")
            .find_structured_values::<String>(text)
            .is_err()
    );
}

#[test]
fn yaml_path_pruning_matches_the_collector() {
    let documents = [
        "info:\n  title: Example\npaths:\n  /a:\n    get:\n      operationId: first\n      description: text\n  /b:\n    post:\n      operationId: second\nitems:\n  - name: one\n  - name: two\n",
        "a:\n  b: [1, {c: 2}]\nother:\n  b: 3\n",
    ];
    let pattern_sets: &[&[&str]] = &[
        &["$.paths.*.*.operationId"],
        &["$..description"],
        &["$.info.title"],
        &["$.items[*].name"],
        &["$..b"],
        &["$.*"],
        &["$..*"],
        &["$.info.title", "$.items[*].name"],
    ];
    for document in documents {
        for patterns in pattern_sets {
            for limit in [None, Some(1), Some(3)] {
                let config = SearchConfig::builder()
                    .structured_mode(Some(StructuredMode::Yaml))
                    .max_matches(limit)
                    .build();
                let collector_config = SearchConfig::builder()
                    .structured_mode(Some(StructuredMode::Yaml))
                    .max_matches(limit)
                    .structured_predicate_handling(StructuredPredicateHandling::Error)
                    .build();
                let pruned = Searcher::new(patterns.iter().copied(), config)
                    .expect("patterns compile")
                    .find_structured_values::<serde_json::Value>(document);
                let collected = Searcher::new(patterns.iter().copied(), collector_config)
                    .expect("patterns compile")
                    .find_structured_values::<serde_json::Value>(document);
                assert_eq!(pruned, collected, "{patterns:?} {limit:?} {document}");
            }
        }
    }
}

#[test]
fn yaml_values_reject_exponential_aliases() {
    let mut text = String::from("l0: &l0 [x, x, x, x, x, x, x, x, x, x]\n");
    for level in 1..9 {
        let previous = format!("*l{}", level - 1);
        text.push_str(&format!(
            "l{level}: &l{level} [{}]\n",
            [previous.as_str(); 10].join(", ")
        ));
    }
    assert!(
        yaml_searcher("$.l8")
            .find_structured_values::<serde_json::Value>(&text)
            .is_err()
    );
}

#[test]
fn yaml_values_reject_integers_outside_128_bits() {
    let text = "n: 340282366920938463463374607431768211456\n";
    assert!(
        yaml_searcher("$.n")
            .find_structured_values::<u128>(text)
            .is_err()
    );
    assert!(
        yaml_searcher("$.n")
            .find_structured_values::<f64>(text)
            .is_err()
    );
}

#[test]
fn yaml_strings_accept_numbers_and_booleans_as_written() {
    #[derive(Debug, PartialEq, serde::Deserialize)]
    struct Service {
        version: String,
        restart: String,
        mode: Option<String>,
        image: Option<String>,
    }

    let text = "app:\n  version: 3.10\n  restart: no\n  mode: 0755\n  image:\n";
    assert_eq!(
        yaml_searcher("$.app").find_structured_values::<Service>(text),
        Ok(vec![Service {
            version: "3.10".to_owned(),
            restart: "no".to_owned(),
            mode: Some("0755".to_owned()),
            image: None,
        }])
    );
    assert_eq!(
        yaml_searcher("$.app.version").find_structured_values::<serde_json::Value>(text),
        Ok(vec![serde_json::json!(3.1)])
    );
    for text in ["a:\n", "a: [1]\n", "a: {b: 1}\n"] {
        assert!(
            yaml_searcher("$.a")
                .find_structured_values::<String>(text)
                .is_err(),
            "{text}"
        );
    }
}
