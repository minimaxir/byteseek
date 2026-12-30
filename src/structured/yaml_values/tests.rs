use super::*;
use crate::Searcher;

fn config(limit: Option<usize>) -> SearchConfig {
    SearchConfig::builder()
        .structured_mode(Some(StructuredMode::Yaml))
        .max_matches(limit)
        .build()
}

fn engine(patterns: &[&str], limit: Option<usize>) -> StructuredEngine {
    let patterns = patterns
        .iter()
        .map(|pattern| pattern.as_bytes().to_vec())
        .collect::<Vec<_>>();
    StructuredEngine::new(&patterns, config(limit)).expect("patterns compile")
}

fn try_values(
    text: &str,
    patterns: &[&str],
    limit: Option<usize>,
) -> Result<Vec<(usize, usize)>, YamlValuesError<SearchError>> {
    let engine = engine(patterns, limit);
    let mut found = Vec::new();
    yaml_values(
        &engine,
        text,
        config(limit),
        limit.unwrap_or(usize::MAX),
        |node, _| {
            found.push(node.span());
            Ok(())
        },
    )?;
    Ok(found)
}

fn values(text: &str, patterns: &[&str], limit: Option<usize>) -> Vec<(usize, usize)> {
    try_values(text, patterns, limit).expect("YAML values read")
}

fn found(text: &str, patterns: &[&str], limit: Option<usize>) -> Vec<(usize, usize)> {
    Searcher::new(patterns.iter().copied(), config(limit))
        .expect("patterns compile")
        .find_structured(text)
        .expect("YAML search reads")
        .into_iter()
        .map(|matched| (matched.start, matched.end))
        .collect()
}

#[test]
fn values_match_the_collector_for_paths_aliases_merges_and_streams() {
    let documents = [
        "info:\n  title: Example\npaths:\n  /a:\n    get:\n      operationId: first\n      description: text\n  /b:\n    post:\n      operationId: second\nitems:\n  - name: one\n  - name: two\n",
        "base: &base {x: 1}\njob:\n  <<: *base\n  x: 3\n",
        "---\na: 1\n---\na: 2\n",
    ];
    let patterns = [
        &[
            "$.paths.*.*.operationId",
            "$..description",
            "$.items[*].name",
        ][..],
        &["$.job", "$..x"][..],
        &["$[0].a", "$[1].a", "$"][..],
    ];
    for (document, patterns) in documents.into_iter().zip(patterns) {
        for limit in [None, Some(1), Some(3)] {
            assert_eq!(
                values(document, patterns, limit),
                found(document, patterns, limit)
            );
        }
    }
}

#[test]
fn validation_reads_past_the_limit_and_rejects_repeated_keys() {
    for pattern in ["$.a", "$..a", "$.nowhere"] {
        assert!(try_values("a: 1\nb: [1, 2\n", &[pattern], Some(1)).is_err());
        assert!(try_values("a: 1\na: 2\n", &[pattern], Some(1)).is_err());
    }
    let repeated = (0..20)
        .map(|index| format!("k{index}: {index}\n"))
        .collect::<String>()
        + "k0: duplicate\n";
    assert!(try_values(&repeated, &["$.nowhere"], None).is_err());
}
