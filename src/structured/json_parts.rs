//! Searches a large JSON document in parts, each read into a small tree of its own.

use super::collector::MatchCollector;
use super::json_marks::select::{Selector, Spans, Walk, make_walk, prepare};
use super::json_parser::JsonReader;
use super::{StructuredEngine, span_matches, with_stack_room};
use crate::json_scanner::{JSON_PARALLEL_SCAN_LEN, PathSegment, SplitScan, split_array};
use crate::{SearchConfig, SearchError, StructuredMatch, profiles};

/// A search of a document by parts: the elements of a large array and the values beside it.
struct PartsSearch<'a, 't> {
    engine: &'a StructuredEngine,
    haystack: &'t str,
    config: SearchConfig,
    limit: usize,
    selector: Option<Selector>,
}

/// A run of parts and what was found in them.
struct Run<'a, 't> {
    reader: JsonReader<'t>,
    collector: MatchCollector<'a, 't>,
    walk: Option<Walk<'t>>,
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
            walk: self.selector.as_ref().map(|_| {
                let selector =
                    Selector::new(self.engine.select_paths().expect("prepared")).expect("prepared");
                make_walk(selector, self.haystack)
            }),
            outcome: Some(Ok(())),
        }
    }

    fn scan(&self, run: &mut Run<'a, 't>, pos: usize, depth: usize, path: &mut Vec<u8>) -> usize {
        if let Some(selector) = &self.selector {
            let result = (|| {
                let _ = run.outcome.as_ref()?;
                let walk = run.walk.as_mut().expect("span runs have walks");
                let (state, accepted) = selector.path_state(path)?;
                if !walk.scanner.seek_value(pos) {
                    return None;
                }
                let end = with_stack_room(|| walk.value(&mut Spans, pos, depth, state, accepted))?;
                walk.matches.truncate(self.limit);
                (!walk.scanner.marks.invalid).then_some(end)
            })();
            let Some(end) = result else {
                run.outcome = None;
                return self.haystack.len();
            };
            return end;
        }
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
    /// Searches a large JSON document for spans, splitting arrays without reading their trees.
    pub(super) fn search_json_parts_spans<'t>(
        &self,
        input: &'t str,
        config: SearchConfig,
        limit: usize,
    ) -> Option<Result<Vec<StructuredMatch<'t>>, SearchError>> {
        let (selector, document, offset) = prepare(self, input, config, limit)?;
        self.search_json_parts(document, config, limit, Some(selector))
            .map(|result| {
                result.map(|mut found| {
                    super::shift_matches(&mut found, offset);
                    found
                })
            })
    }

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
        selector: Option<Selector>,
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
            selector,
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
                    if let Some(selector) = &search.selector {
                        if let Some((_, accepted)) = selector.path_state(path) {
                            let walk = runs[before].walk.as_mut().expect("span runs have walks");
                            let first = walk.matches.len();
                            walk.record(pos, accepted, &mut Vec::new());
                            for matched in &mut walk.matches[first..] {
                                matched.end = end;
                            }
                            walk.matches.truncate(limit);
                        } else {
                            runs[before].outcome = None;
                        }
                    } else {
                        runs[before]
                            .collector
                            .visit_container_part((pos, end), path);
                    }
                }
                end
            },
            |key| search.selector.is_none() && compared.contains(&key),
        )?;
        if search.selector.is_some() {
            let mut matches = Vec::new();
            for run in runs {
                let _ = run.outcome.as_ref()?;
                matches.extend(run.walk.expect("span runs have walks").matches);
            }
            matches.truncate(limit);
            return Some(Ok(span_matches(haystack, matches)));
        }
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

        let in_parts = engine.search_json_parts(&document, config, usize::MAX, None);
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
        let in_parts = engine.search_json_parts(document, config, limit, None);
        let in_parts = in_parts.unwrap_or_else(|| read_json(document).map(|_| Vec::new()));

        static PARTS_POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();
        let parts_pool = PARTS_POOL.get_or_init(|| {
            rayon::ThreadPoolBuilder::new()
                .num_threads(8)
                .build()
                .expect("the parts pool builds")
        });
        let (find, count, span_parts) = parts_pool.install(|| {
            let find = searcher
                .try_find(document)
                .map_err(|error| error.to_string());
            let count = searcher
                .try_count(document)
                .map_err(|error| error.to_string());
            let span_parts =
                engine
                    .search_json_parts_spans(document, config, limit)
                    .map(|result| {
                        result
                            .map(|found| {
                                found
                                    .into_iter()
                                    .map(|matched| {
                                        (matched.start, matched.end, matched.pattern_index)
                                    })
                                    .collect::<Vec<_>>()
                            })
                            .map_err(|error| error.to_string())
                    });
            (find, count, span_parts)
        });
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
        let whole_spans = whole_find
            .as_ref()
            .map(|found| {
                found
                    .iter()
                    .map(|matched| (matched.start, matched.end, matched.pattern_index))
                    .collect::<Vec<_>>()
            })
            .map_err(Clone::clone);
        if let Some(span_parts) = span_parts {
            assert_eq!(span_parts, whole_spans, "span parts: {patterns:?} {limit}");
        }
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
            format!("{{\"items\": [{plain}], \"a\": 1, \"a\": 2}}"),
            format!(
                "{{\"items\": [{}]}}",
                items(4000, |id| (id == 2500).then_some("{\"id\": 1, \"id\": 2}"))
            ),
            format!(
                "[{}]",
                items(4000, |id| match id {
                    1 => Some(r#""bracket ] , [ \"quoted\" \\ slash \u005d""#),
                    3999 => Some(r#""last ] , [ \"quoted\" \\ slash \u005d""#),
                    _ => None,
                })
            ),
        ];
        let mut count = 0;
        for document in &documents {
            for patterns in PATTERNS {
                for limit in [usize::MAX, 2, 50, 1] {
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
        let mut documents: Vec<String> = [0, 2000, 3999]
            .into_iter()
            .enumerate()
            .map(|(index, position)| {
                let broken = broken[index];
                format!("[{}]", items(4000, |id| (id == position).then_some(broken)))
            })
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
            for limit in [2, 50] {
                let [in_parts, whole] = search_both(document, &["$..name"], limit);
                assert!(whole.is_err(), "{}", &document[document.len() - 60..]);
                assert_eq!(in_parts, whole);
            }
        }
        for depth in 126..=129 {
            let mut nested = "{\"name\": \"deep\"}".to_owned();
            for _ in 0..depth {
                nested = format!("[{nested}]");
            }
            let nested: &'static str = nested.leak();
            let document = format!(
                "{{\"items\": [{}]}}",
                items(4000, |id| (id == 2500).then_some(nested))
            );
            for limit in [2, 50] {
                let [in_parts, whole] = search_both(&document, &["$..name"], limit);
                assert_eq!(in_parts, whole, "depth {depth} limit {limit}");
            }
        }
    }
}
