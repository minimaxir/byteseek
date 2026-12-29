//! Searches a large JSON document in parts, each read into a small tree of its own.

use super::StructuredEngine;
use super::collector::MatchCollector;
use super::json_parser::JsonReader;
use crate::json_scanner::{JSON_PARALLEL_SCAN_LEN, PathSegment, SplitScan, split_array};
use crate::{SearchConfig, SearchError, StructuredMatch, profiles};

/// A search of a document by parts: the elements of a large array and the values beside it.
struct PartsSearch<'a, 't> {
    engine: &'a StructuredEngine,
    haystack: &'t str,
    config: SearchConfig,
    limit: usize,
}

/// A run of parts and what was found in them.
struct Run<'a, 't> {
    reader: JsonReader<'t>,
    collector: MatchCollector<'a, 't>,
    /// How the search went, or `None` if a part is not valid JSON.
    outcome: Option<Result<(), SearchError>>,
}

impl<'a, 't> SplitScan for PartsSearch<'a, 't> {
    type State = Run<'a, 't>;

    fn new_state(&self) -> Run<'a, 't> {
        let document = (self.haystack, 0..0);
        Run {
            reader: JsonReader::new(self.haystack),
            collector: MatchCollector::new(self.engine, document, self.config, self.limit),
            outcome: Some(Ok(())),
        }
    }

    fn scan(&self, run: &mut Run<'a, 't>, pos: usize, depth: usize, path: &mut Vec<u8>) -> usize {
        run.reader.clear();
        let Some(end) = run.reader.read_value(pos, depth) else {
            run.outcome = None;
            return self.haystack.len();
        };
        // Parts after an error are still read, since invalid JSON is the error to report.
        if let Some(outcome @ Ok(())) = &mut run.outcome {
            *outcome = run.collector.visit_part(run.reader.tree(), path);
        }
        end
    }
}

impl StructuredEngine {
    /// Searches the large JSON document `haystack` in parts, those of an array in parallel.
    ///
    /// # Returns
    ///
    /// `None` if the document is better read whole: because it is small, for predicates that
    /// index arrays, or to tell what is wrong with it.
    pub(super) fn search_json_parts<'t>(
        &self,
        haystack: &'t str,
        config: SearchConfig,
        limit: usize,
    ) -> Option<Result<Vec<StructuredMatch<'t>>, SearchError>> {
        let predicates = &self.compiled_predicates;
        // Arrays that are split are not there for predicates to index.
        if haystack.len() < JSON_PARALLEL_SCAN_LEN
            || !profiles::has_parallel_workers()
            || predicates.iter().any(|each| each.starts_with_index())
        {
            return None;
        }
        let search = PartsSearch {
            engine: self,
            haystack,
            config,
            limit: self.most(limit),
        };
        let clauses = predicates.iter().flat_map(|each| &each.clauses);
        let compared: Vec<&str> = clauses
            .filter_map(|clause| match clause.segments.first()? {
                PathSegment::Key(key) => Some(key.as_str()),
                PathSegment::Index(_) => None,
            })
            .collect();

        let mut root = search.new_state();
        let mut runs = vec![search.new_state()];
        root.reader.read_root(
            |pos, depth, path| {
                let before = runs.len() - 1;
                if haystack.as_bytes().get(pos) != Some(&b'[') {
                    return search.scan(&mut runs[before], pos, depth, path);
                }
                let end = split_array(haystack.as_bytes(), &search, pos, depth, path, &mut runs);
                // The items are in runs of their own, without the array.
                if runs.len() > before + 1 {
                    runs[before]
                        .collector
                        .visit_container_part((pos, end), path);
                }
                end
            },
            |key| compared.contains(&key),
        )?;
        let mut outcome = root.collector.visit_root_object(root.reader.tree());
        for run in runs {
            outcome = outcome.and(run.outcome?);
            root.collector.append(run.collector);
        }
        if !root.collector.is_within_budget() {
            return None;
        }
        Some(outcome.map(|()| root.collector.finish(limit)))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::OnceLock;

    use super::super::json_parser::read_json;
    use super::*;
    use crate::{Searcher, StructuredMode, StructuredPredicateHandling};

    const PATTERNS: &[&[&str]] = &[
        &["$..name"],
        &["$.*"],
        &["$.items[*].tags[0]", "$"],
        &["$", "$.items", "$.after.name", "$.items[7].name"],
        &["name 1", "caf\u{e9}"],
        &["$.items[*].name=name 12", "name 3"],
        &["$.kind == \"list\"", "$..id"],
        &["$.id >= 5", "$.kind != \"list\""],
        &["$.items[3].id == 3"],
        &["$.name == null"],
    ];

    #[test]
    fn documents_are_read_whole_for_predicates_that_index_arrays() {
        let document = format!("{{\"items\": [{}]}}", items(4000, |_| None));
        let config = SearchConfig::builder()
            .structured_mode(Some(StructuredMode::Json))
            .build();
        let patterns = ["$[7].id == 7", "$.items"].map(|pattern| pattern.into());
        let engine = StructuredEngine::new(&patterns, config).expect("the patterns parse");

        let in_parts = engine.search_json_parts(&document, config, usize::MAX);
        let found = engine.search(&document, config, usize::MAX);

        assert!(in_parts.is_none());
        let found = found.expect("valid JSON").into_iter();
        let paths: Vec<_> = found.map(|matched| matched.path).collect();
        assert_eq!(paths, ["$.items", "$.items[7].id"]);
    }

    /// Searches `document` in parts and whole.
    fn search_both(
        document: &str,
        patterns: &[&str],
        limit: usize,
    ) -> [Result<Vec<StructuredMatch<'static>>, String>; 2] {
        let document: &'static str = document.to_owned().leak();
        let config = SearchConfig::builder()
            .structured_mode(Some(StructuredMode::Json))
            .structured_predicate_handling(StructuredPredicateHandling::Error)
            .max_matches(Some(limit))
            .build();
        let searcher = Searcher::new(patterns.iter().copied(), config).expect("the patterns parse");
        let patterns: Vec<Vec<u8>> = patterns.iter().map(|&text| text.into()).collect();
        let engine: &'static StructuredEngine = Box::leak(Box::new(
            StructuredEngine::new(&patterns, config).expect("the patterns parse"),
        ));
        let whole = read_json(document).and_then(|tree| {
            let span = (document, 0..document.len());
            let mut collector = MatchCollector::new(engine, span, config, engine.most(limit));
            collector.visit_document(&tree, None)?;
            Ok(collector.finish(limit))
        });
        let in_parts = engine.search_json_parts(document, config, limit);
        let in_parts = in_parts.unwrap_or_else(|| read_json(document).map(|_| Vec::new()));

        let find = searcher
            .try_find(document)
            .map_err(|error| error.to_string());
        let count = searcher
            .try_count(document)
            .map_err(|error| error.to_string());
        static WHOLE_DOCUMENT_POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();
        let pool = WHOLE_DOCUMENT_POOL.get_or_init(|| {
            rayon::ThreadPoolBuilder::new()
                .num_threads(1)
                .build()
                .expect("the whole-document pool builds")
        });
        let whole_find = pool
            .install(|| searcher.try_find(document))
            .map_err(|error| error.to_string());
        let whole_count = pool
            .install(|| searcher.try_count(document))
            .map_err(|error| error.to_string());
        assert_eq!(find, whole_find, "find: {patterns:?} {limit}");
        assert_eq!(count, whole_count, "count: {patterns:?} {limit}");

        [in_parts, whole].map(|found| found.map_err(|error| error.to_string()))
    }

    fn items(count: usize, odd: impl Fn(usize) -> Option<&'static str>) -> String {
        let items = (0..count).map(|id| {
            odd(id).map_or_else(
                || {
                    let tags = ["\"a\\\"]\"", "{\"id\": 1, \"name\": \"in\"}", "[]"][id % 3];
                    format!(
                        "{{\"id\": {id}, \"name\": \"name {id} caf\\u00e9\", \"tags\": [{tags}]}}"
                    )
                },
                str::to_owned,
            )
        });
        items.collect::<Vec<_>>().join(",\n ")
    }

    #[test]
    fn a_search_in_parts_finds_what_one_of_the_whole_document_does() {
        let plain = items(4000, |_| None);
        let mixed = items(4000, |id| match id % 97 {
            5 => Some("{\"other\": [1, 2, {\"id\": 3, \"name\": null}]}"),
            6 => Some("17"),
            _ => None,
        });
        let documents = [
            format!("[{plain}]"),
            format!(" {{\"kind\": \"list\", \"items\": [{plain}], \"after\": {{\"name\": 1}}}}\n"),
            format!("{{\"id\": 9, \"items\": [{mixed}], \"kind\": \"list\", \"more\": [{mixed}]}}"),
            format!("{{\"items\": {{\"items\": [{plain}]}}}}"),
            format!("[[{plain}], [{plain}]]"),
        ];
        let mut count = 0;
        for document in &documents {
            for patterns in PATTERNS {
                for limit in [usize::MAX, 3, 1] {
                    let [in_parts, whole] = search_both(document, patterns, limit);

                    assert!(
                        in_parts == whole,
                        "{patterns:?} {limit} {}",
                        &document[..60]
                    );
                    count += whole.map_or(0, |found| found.len());
                }
            }
        }
        assert!(count > 50_000, "{count}");
    }

    #[test]
    fn invalid_documents_are_left_to_be_read_whole() {
        let broken = [
            "{\"id\": 1, \"id\": 2}",
            "{\"id\": 01}",
            "{\"id\": 1,}",
            "",
            "{\"id\" 1}",
            "nul",
        ];
        let mut documents: Vec<String> = broken
            .into_iter()
            .map(|broken| format!("[{}]", items(4000, |id| (id == 2500).then_some(broken))))
            .collect();
        let plain = items(4000, |_| None);
        documents.extend([
            format!("[{plain},]"),
            format!("[{plain}"),
            format!("[{plain}] 1"),
            format!("{{\"a\": [{plain}], \"a\": 1}}"),
            format!("{{\"a\": [{plain}], b: 1}}"),
            format!("{{\"a\": [{plain}] \"b\": 1}}"),
        ]);
        for document in &documents {
            let [in_parts, whole] = search_both(document, &["$..name"], usize::MAX);

            assert!(whole.is_err(), "{}", &document[document.len() - 60..]);
            assert_eq!(in_parts, whole);
        }
    }
}
