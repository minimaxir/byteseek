//! Compare `Searcher::find_structured_values` with `serde-saphyr`, `serde_yaml_ng`, and
//! `serde_norway` on `github-openapi.yaml`, `openai-openapi.yaml`, and `ruff-ci.yaml`;
//! `BYTESEEK_JSON_DATA` selects their directory. Typed cases read only needed fields;
//! descriptions use ordered whole-document values. The serde rivals otherwise use defaults;
//! `serde-saphyr` uses last-key-wins/merge expansion, 10M event/node/replay limits,
//! 1M alias/anchor/per-anchor limits, depth 512 (replay 64), and a 128 MiB scalar budget.

use std::env;
use std::fmt;
use std::fs;
use std::hash::{Hash, Hasher};
use std::hint::black_box;
use std::path::Path;
use std::time::Duration;

use byteseek::{SearchConfig, Searcher, StructuredMode};
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use indexmap::IndexMap;
use rayon::ThreadPoolBuilder;
use serde::de::{DeserializeOwned, EnumAccess, IgnoredAny, MapAccess, VariantAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::Value as JsonValue;

#[derive(Clone, Debug)]
enum CommonValue {
    Null,
    Bool(bool),
    Signed(i128),
    Unsigned(u128),
    Float(f64),
    String(String),
    Sequence(Vec<CommonValue>),
    Mapping(IndexMap<CommonValue, CommonValue>),
    Tagged(String, Box<CommonValue>),
}

impl CommonValue {
    fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(value) => Some(value),
            _ => None,
        }
    }
}

impl PartialEq for CommonValue {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Null, Self::Null) => true,
            (Self::Bool(left), Self::Bool(right)) => left == right,
            (Self::Signed(left), Self::Signed(right)) => left == right,
            (Self::Unsigned(left), Self::Unsigned(right)) => left == right,
            (Self::Float(left), Self::Float(right)) => left.to_bits() == right.to_bits(),
            (Self::String(left), Self::String(right)) => left == right,
            (Self::Sequence(left), Self::Sequence(right)) => left == right,
            (Self::Mapping(left), Self::Mapping(right)) => {
                left.len() == right.len()
                    && left.iter().zip(right).all(
                        |((left_key, left_value), (right_key, right_value))| {
                            left_key == right_key && left_value == right_value
                        },
                    )
            }
            (Self::Tagged(left_tag, left), Self::Tagged(right_tag, right)) => {
                left_tag == right_tag && left == right
            }
            _ => false,
        }
    }
}

impl Eq for CommonValue {}

impl Hash for CommonValue {
    fn hash<H: Hasher>(&self, state: &mut H) {
        std::mem::discriminant(self).hash(state);
        match self {
            Self::Null => {}
            Self::Bool(value) => value.hash(state),
            Self::Signed(value) => value.hash(state),
            Self::Unsigned(value) => value.hash(state),
            Self::Float(value) => value.to_bits().hash(state),
            Self::String(value) => value.hash(state),
            Self::Sequence(values) => values.hash(state),
            Self::Mapping(mapping) => {
                mapping.len().hash(state);
                for (key, value) in mapping {
                    key.hash(state);
                    value.hash(state);
                }
            }
            Self::Tagged(tag, value) => {
                tag.hash(state);
                value.hash(state);
            }
        }
    }
}

impl<'de> Deserialize<'de> for CommonValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct CommonValueVisitor;

        impl<'de> Visitor<'de> for CommonValueVisitor {
            type Value = CommonValue;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("any YAML value")
            }

            fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
                Ok(CommonValue::Bool(value))
            }

            fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
                if value < 0 {
                    Ok(CommonValue::Signed(i128::from(value)))
                } else {
                    Ok(CommonValue::Unsigned(value as u128))
                }
            }

            fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
                Ok(CommonValue::Unsigned(u128::from(value)))
            }

            fn visit_i128<E>(self, value: i128) -> Result<Self::Value, E> {
                if value < 0 {
                    Ok(CommonValue::Signed(value))
                } else {
                    Ok(CommonValue::Unsigned(value as u128))
                }
            }

            fn visit_u128<E>(self, value: u128) -> Result<Self::Value, E> {
                Ok(CommonValue::Unsigned(value))
            }

            fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E> {
                Ok(CommonValue::Float(value))
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
                Ok(CommonValue::String(value.to_owned()))
            }

            fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
                Ok(CommonValue::String(value))
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(CommonValue::Null)
            }

            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(CommonValue::Null)
            }

            fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
            where
                D: Deserializer<'de>,
            {
                Deserialize::deserialize(deserializer)
            }

            fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                let mut values = Vec::with_capacity(sequence.size_hint().unwrap_or(0));
                while let Some(value) = sequence.next_element()? {
                    values.push(value);
                }
                Ok(CommonValue::Sequence(values))
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut mapping = IndexMap::with_capacity(map.size_hint().unwrap_or(0));
                while let Some((key, value)) = map.next_entry()? {
                    mapping.insert(key, value);
                }
                Ok(CommonValue::Mapping(mapping))
            }

            fn visit_enum<A>(self, data: A) -> Result<Self::Value, A::Error>
            where
                A: EnumAccess<'de>,
            {
                let (tag, variant) = data.variant::<String>()?;
                let value = variant.newtype_variant()?;
                Ok(CommonValue::Tagged(tag, Box::new(value)))
            }
        }

        deserializer.deserialize_any(CommonValueVisitor)
    }
}

#[derive(Deserialize)]
struct VersionDocument {
    info: Info,
}

#[derive(Deserialize)]
struct Info {
    version: String,
}

#[derive(Deserialize)]
struct OperationDocument {
    paths: IndexMap<String, PathItem>,
}

struct PathItem(IndexMap<String, Operation>);

#[derive(Deserialize)]
struct Operation {
    #[serde(rename = "operationId", default)]
    operation_id: Option<String>,
}

impl<'de> Deserialize<'de> for PathItem {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct PathItemVisitor;

        impl<'de> Visitor<'de> for PathItemVisitor {
            type Value = PathItem;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("an OpenAPI path item")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut operations = IndexMap::with_capacity(map.size_hint().unwrap_or(0));
                while let Some(key) = map.next_key::<String>()? {
                    if is_http_method(&key) {
                        operations.insert(key, map.next_value::<Operation>()?);
                    } else {
                        // Path-item metadata has values of unrelated types.
                        map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(PathItem(operations))
            }
        }

        deserializer.deserialize_map(PathItemVisitor)
    }
}

fn is_http_method(key: &str) -> bool {
    matches!(
        key,
        "get" | "put" | "post" | "delete" | "options" | "head" | "patch" | "trace"
    )
}

#[derive(Deserialize)]
struct RuffNameDocument {
    jobs: RuffNameJobs,
}

#[derive(Deserialize)]
struct RuffNameJobs {
    determine_changes: RuffNameJob,
}

#[derive(Deserialize)]
struct RuffNameJob {
    name: String,
}

#[derive(Deserialize)]
struct RuffRunDocument {
    jobs: RuffRunJobs,
}

#[derive(Deserialize)]
struct RuffRunJobs {
    determine_changes: RuffRunJob,
}

#[derive(Deserialize)]
struct RuffRunJob {
    steps: Vec<RuffStep>,
}

#[derive(Deserialize)]
struct RuffStep {
    run: Option<String>,
}

fn version(document: VersionDocument) -> Vec<String> {
    vec![document.info.version]
}

fn operation_ids(document: OperationDocument) -> Vec<String> {
    document
        .paths
        .into_values()
        .flat_map(|path| path.0.into_values())
        .filter_map(|operation| operation.operation_id)
        .collect()
}

fn ruff_name(document: RuffNameDocument) -> Vec<String> {
    vec![document.jobs.determine_changes.name]
}

fn ruff_runs(document: RuffRunDocument) -> Vec<String> {
    document
        .jobs
        .determine_changes
        .steps
        .into_iter()
        .filter_map(|step| step.run)
        .collect()
}

fn saphyr_options() -> serde_saphyr::Options {
    serde_saphyr::options! {
        duplicate_keys: serde_saphyr::DuplicateKeyPolicy::LastWins,
        merge_keys: serde_saphyr::MergeKeyPolicy::Merge,
        budget: serde_saphyr::budget! {
            max_events: 10_000_000,
            max_nodes: 10_000_000,
            max_aliases: 1_000_000,
            max_anchors: 1_000_000,
            max_depth: 512,
            max_total_scalar_bytes: 128 * 1024 * 1024,
        },
        alias_limits: serde_saphyr::alias_limits! {
            max_total_replayed_events: 10_000_000,
            max_replay_stack_depth: 64,
            max_alias_expansions_per_anchor: 1_000_000,
        },
    }
}

fn saphyr_typed<T: DeserializeOwned>(text: &str) -> Result<T, String> {
    serde_saphyr::from_str_with_options(text, saphyr_options()).map_err(|error| error.to_string())
}

fn ng_typed<T: DeserializeOwned>(text: &str) -> Result<T, String> {
    serde_yaml_ng::from_str(text).map_err(|error| error.to_string())
}

fn norway_typed<T: DeserializeOwned>(text: &str) -> Result<T, String> {
    serde_norway::from_str(text).map_err(|error| error.to_string())
}

macro_rules! typed_readers {
    ($read:ident, $version:ident, $operations:ident, $ruff_name:ident, $ruff_runs:ident) => {
        fn $version(text: &str) -> Result<Vec<String>, String> {
            let document: VersionDocument = $read(text)?;
            Ok(version(document))
        }

        fn $operations(text: &str) -> Result<Vec<String>, String> {
            let document: OperationDocument = $read(text)?;
            Ok(operation_ids(document))
        }

        fn $ruff_name(text: &str) -> Result<Vec<String>, String> {
            let document: RuffNameDocument = $read(text)?;
            Ok(ruff_name(document))
        }

        fn $ruff_runs(text: &str) -> Result<Vec<String>, String> {
            let document: RuffRunDocument = $read(text)?;
            Ok(ruff_runs(document))
        }
    };
}

typed_readers!(
    saphyr_typed,
    saphyr_version,
    saphyr_operation_ids,
    saphyr_ruff_name,
    saphyr_ruff_runs
);
typed_readers!(
    ng_typed,
    ng_version,
    ng_operation_ids,
    ng_ruff_name,
    ng_ruff_runs
);
typed_readers!(
    norway_typed,
    norway_version,
    norway_operation_ids,
    norway_ruff_name,
    norway_ruff_runs
);

fn yaml_to_json(value: &CommonValue) -> JsonValue {
    match value {
        CommonValue::Null => JsonValue::Null,
        CommonValue::Bool(value) => JsonValue::Bool(*value),
        CommonValue::Signed(value) => {
            i64::try_from(*value).map_or_else(|_| JsonValue::from(*value as f64), JsonValue::from)
        }
        CommonValue::Unsigned(value) => {
            u64::try_from(*value).map_or_else(|_| JsonValue::from(*value as f64), JsonValue::from)
        }
        CommonValue::Float(value) => JsonValue::from(*value),
        CommonValue::String(value) => JsonValue::String(value.clone()),
        CommonValue::Sequence(values) => {
            JsonValue::Array(values.iter().map(yaml_to_json).collect())
        }
        CommonValue::Mapping(mapping) => {
            let mut object = serde_json::Map::new();
            for (key, value) in mapping {
                let key = key.as_str().expect("description mapping keys are strings");
                object.insert(key.to_owned(), yaml_to_json(value));
            }
            JsonValue::Object(object)
        }
        CommonValue::Tagged(_, value) => yaml_to_json(value),
    }
}

fn walk_descriptions(value: &CommonValue, output: &mut Vec<JsonValue>) {
    match value {
        CommonValue::Mapping(mapping) => {
            for (key, value) in mapping {
                if key.as_str() == Some("description") {
                    output.push(yaml_to_json(value));
                }
                walk_descriptions(value, output);
            }
        }
        CommonValue::Sequence(sequence) => {
            for value in sequence {
                walk_descriptions(value, output);
            }
        }
        CommonValue::Tagged(_, value) => walk_descriptions(value, output),
        CommonValue::Null
        | CommonValue::Bool(_)
        | CommonValue::Signed(_)
        | CommonValue::Unsigned(_)
        | CommonValue::Float(_)
        | CommonValue::String(_) => {}
    }
}

fn descriptions(document: &CommonValue) -> Vec<JsonValue> {
    let mut output = Vec::new();
    walk_descriptions(document, &mut output);
    output
}

macro_rules! value_readers {
    ($read:ident, $descriptions:ident) => {
        fn $descriptions(text: &str) -> Result<Vec<JsonValue>, String> {
            let document: CommonValue = $read(text)?;
            Ok(descriptions(&document))
        }
    };
}

value_readers!(saphyr_typed, saphyr_descriptions);
value_readers!(ng_typed, ng_descriptions);
value_readers!(norway_typed, norway_descriptions);

type Read<T> = fn(&str) -> Result<Vec<T>, String>;
type Documents = Vec<(&'static str, String)>;

struct Case<T> {
    name: &'static str,
    pattern: &'static str,
    others: [(&'static str, Read<T>); 3],
}

fn version_case() -> Case<String> {
    Case {
        name: "version",
        pattern: "$.info.version",
        others: [
            ("serde_saphyr_typed", saphyr_version),
            ("serde_yaml_ng_typed", ng_version),
            ("serde_norway_typed", norway_version),
        ],
    }
}

fn operation_ids_case() -> Case<String> {
    Case {
        name: "operation_ids",
        pattern: "$.paths.*.*.operationId",
        others: [
            ("serde_saphyr_typed", saphyr_operation_ids),
            ("serde_yaml_ng_typed", ng_operation_ids),
            ("serde_norway_typed", norway_operation_ids),
        ],
    }
}

fn descriptions_case() -> Case<JsonValue> {
    Case {
        name: "descriptions",
        pattern: "$..description",
        others: [
            ("serde_saphyr_value", saphyr_descriptions),
            ("serde_yaml_ng_value", ng_descriptions),
            ("serde_norway_value", norway_descriptions),
        ],
    }
}

fn ruff_name_case() -> Case<String> {
    Case {
        name: "ruff_job_name",
        pattern: "$.jobs.determine_changes.name",
        others: [
            ("serde_saphyr_typed", saphyr_ruff_name),
            ("serde_yaml_ng_typed", ng_ruff_name),
            ("serde_norway_typed", norway_ruff_name),
        ],
    }
}

fn ruff_runs_case() -> Case<String> {
    Case {
        name: "ruff_step_runs",
        pattern: "$.jobs.determine_changes.steps[*].run",
        others: [
            ("serde_saphyr_typed", saphyr_ruff_runs),
            ("serde_yaml_ng_typed", ng_ruff_runs),
            ("serde_norway_typed", norway_ruff_runs),
        ],
    }
}

fn load_documents(directory: &Path, files: &[&'static str]) -> Documents {
    files
        .iter()
        .map(|file| {
            let text =
                fs::read_to_string(directory.join(file)).expect("benchmark document is readable");
            (*file, text)
        })
        .collect()
}

fn assert_case<T>(case: &Case<T>, documents: &Documents)
where
    T: DeserializeOwned + fmt::Debug + PartialEq + Send,
{
    let config = SearchConfig::builder()
        .structured_mode(Some(StructuredMode::Yaml))
        .build();
    let searcher = Searcher::new([case.pattern], config).expect("pattern compiles");
    for (file, text) in documents {
        let expected = searcher
            .find_structured_values(text)
            .unwrap_or_else(|error| panic!("byteseek cannot read {file}/{}: {error}", case.name));
        assert!(!expected.is_empty(), "{} finds values in {file}", case.name);
        for (name, read) in &case.others {
            let actual = read(text)
                .unwrap_or_else(|error| panic!("{name} cannot read {file}/{}: {error}", case.name));
            assert_eq!(
                actual, expected,
                "byteseek and {name} differ for {file}/{}",
                case.name
            );
        }
    }
}

fn benchmark_case<T>(c: &mut Criterion, case: &Case<T>, documents: &Documents)
where
    T: DeserializeOwned + fmt::Debug + PartialEq + Send,
{
    let config = SearchConfig::builder()
        .structured_mode(Some(StructuredMode::Yaml))
        .build();
    let searcher = Searcher::new([case.pattern], config).expect("pattern compiles");
    let read = |text: &str| -> Vec<T> {
        searcher
            .find_structured_values(text)
            .expect("values fit the type")
    };
    let one_thread = ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .expect("thread pool starts");

    let mut group = c.benchmark_group(format!("yaml_values/{}", case.name));
    for (file, text) in documents {
        let expected = read(text);
        assert!(!expected.is_empty(), "{} finds values", case.name);
        for (name, other) in &case.others {
            let actual = other(text)
                .unwrap_or_else(|error| panic!("{name} cannot read {file}/{}: {error}", case.name));
            assert_eq!(actual, expected, "{name} agrees for {file}/{}", case.name);
        }

        let size = format!("{:.1}MB", text.len() as f64 / 1e6);
        let id = format!("{file} {size}");
        group.throughput(Throughput::Bytes(text.len() as u64));
        group.bench_function(BenchmarkId::new("byteseek", &id), |b| {
            b.iter(|| read(black_box(text)));
        });
        group.bench_function(BenchmarkId::new("byteseek_1_thread", &id), |b| {
            one_thread.install(|| b.iter(|| read(black_box(text))));
        });
        for (name, other) in case.others {
            group.bench_function(BenchmarkId::new(name, &id), |b| {
                b.iter(|| other(black_box(text)).expect("rival reads the document"));
            });
        }
    }
    group.finish();
}

fn benchmark_yaml_values(c: &mut Criterion) {
    let Some(directory) = env::var_os("BYTESEEK_JSON_DATA") else {
        eprintln!("skipped: BYTESEEK_JSON_DATA is not set");
        return;
    };
    let directory = Path::new(&directory);
    let openapi = load_documents(directory, &["github-openapi.yaml", "openai-openapi.yaml"]);
    let ruff = load_documents(directory, &["ruff-ci.yaml"]);

    let version = version_case();
    let operations = operation_ids_case();
    let descriptions = descriptions_case();
    let ruff_name = ruff_name_case();
    let ruff_runs = ruff_runs_case();

    // Validate every result before any Criterion measurement.
    assert_case(&version, &openapi);
    assert_case(&operations, &openapi);
    assert_case(&descriptions, &openapi);
    assert_case(&ruff_name, &ruff);
    assert_case(&ruff_runs, &ruff);

    benchmark_case(c, &version, &openapi);
    benchmark_case(c, &operations, &openapi);
    benchmark_case(c, &descriptions, &openapi);
    benchmark_case(c, &ruff_name, &ruff);
    benchmark_case(c, &ruff_runs, &ruff);
}

criterion_group!(
    name = benches;
    config = Criterion::default()
        .warm_up_time(Duration::from_secs(1))
        .measurement_time(Duration::from_secs(2))
        .sample_size(20);
    targets = benchmark_yaml_values
);
criterion_main!(benches);
