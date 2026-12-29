//! Reading TOML values with `Searcher::find_structured_values`, two serde parsers, and
//! toml-spanner by hand, which is the parser byteseek uses and so its lower limit.
//!
//! Set `BYTESEEK_JSON_DATA` to a directory containing `fastapi-uv.lock`,
//! `ruff-Cargo.lock`, and `ruff-Cargo.toml`.

use std::env;
use std::fmt::Debug;
use std::fs;
use std::hint::black_box;
use std::path::Path;
use std::time::Duration;

use byteseek::{SearchConfig, Searcher, StructuredMode};
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use rayon::ThreadPoolBuilder;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use toml_spanner::{Arena, parse};

#[derive(Deserialize)]
struct PackageNames {
    #[serde(default)]
    package: Vec<PackageName>,
}

#[derive(Deserialize)]
struct PackageName {
    name: String,
}

#[derive(Deserialize)]
struct Version {
    version: Option<u64>,
}

#[derive(Deserialize)]
struct DependencyNames {
    #[serde(default)]
    package: Vec<PackageDependencies>,
}

#[derive(Deserialize)]
struct PackageDependencies {
    #[serde(default)]
    dependencies: Vec<Dependency>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Dependency {
    Named(NamedDependency),
    #[allow(dead_code)]
    Name(String),
}

#[derive(Deserialize)]
struct NamedDependency {
    name: String,
}

fn package_names(document: PackageNames) -> Vec<String> {
    document
        .package
        .into_iter()
        .map(|package| package.name)
        .collect()
}

fn version(document: Version) -> Vec<u64> {
    document.version.into_iter().collect()
}

fn dependency_names(document: DependencyNames) -> Vec<String> {
    document
        .package
        .into_iter()
        .flat_map(|package| package.dependencies)
        .filter_map(|dependency| match dependency {
            Dependency::Named(dependency) => Some(dependency.name),
            Dependency::Name(_) => None,
        })
        .collect()
}

macro_rules! typed_readers {
    ($module:ident, $names:ident, $version:ident, $dependencies:ident) => {
        fn $names(text: &str) -> Result<Vec<String>, String> {
            let document: PackageNames =
                $module::from_str(text).map_err(|error| error.to_string())?;
            Ok(package_names(document))
        }

        fn $version(text: &str) -> Result<Vec<u64>, String> {
            let document: Version = $module::from_str(text).map_err(|error| error.to_string())?;
            Ok(version(document))
        }

        fn $dependencies(text: &str) -> Result<Vec<String>, String> {
            let document: DependencyNames =
                $module::from_str(text).map_err(|error| error.to_string())?;
            Ok(dependency_names(document))
        }
    };
}

typed_readers!(toml, toml_names, toml_version, toml_dependencies);
typed_readers!(basic_toml, basic_names, basic_version, basic_dependencies);

fn spanner_names(text: &str) -> Result<Vec<String>, String> {
    let arena = Arena::new();
    let document = parse(text, &arena).map_err(|error| error.to_string())?;
    let Some(packages) = document["package"].as_array() else {
        return Ok(Vec::new());
    };
    Ok(packages
        .iter()
        .map(|package| {
            package["name"]
                .as_str()
                .expect("package name is a string")
                .to_owned()
        })
        .collect())
}

fn spanner_version(text: &str) -> Result<Vec<u64>, String> {
    let arena = Arena::new();
    let document = parse(text, &arena).map_err(|error| error.to_string())?;
    let Some(version) = document["version"].as_u64() else {
        return Ok(Vec::new());
    };
    Ok(vec![version])
}

fn spanner_dependencies(text: &str) -> Result<Vec<String>, String> {
    let arena = Arena::new();
    let document = parse(text, &arena).map_err(|error| error.to_string())?;
    let Some(packages) = document["package"].as_array() else {
        return Ok(Vec::new());
    };
    let mut names = Vec::new();
    for package in packages.iter() {
        if let Some(dependencies) = package["dependencies"].as_array() {
            for dependency in dependencies.iter() {
                if let Some(name) = dependency["name"].as_str() {
                    names.push(name.to_owned());
                }
            }
        }
    }
    Ok(names)
}

type Read<T> = fn(&str) -> Result<Vec<T>, String>;

struct Case<T> {
    name: &'static str,
    pattern: &'static str,
    others: [(&'static str, Read<T>); 3],
}

fn benchmark_case<T>(c: &mut Criterion, case: &Case<T>, documents: &[(&str, String)])
where
    T: DeserializeOwned + Debug + PartialEq + Send,
{
    let config = SearchConfig::builder()
        .structured_mode(Some(StructuredMode::Toml))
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

    let mut group = c.benchmark_group(format!("toml_values/{}", case.name));
    for (file, text) in documents {
        let expected = read(text);
        let mut available = Vec::new();
        for (name, other) in &case.others {
            match other(text) {
                Ok(actual) => {
                    assert_eq!(actual, expected, "{name} finds the same values");
                    available.push((*name, *other));
                }
                Err(error) => eprintln!("skipped {name} for {file}/{}: {error}", case.name),
            }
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
        for (name, other) in available {
            group.bench_function(BenchmarkId::new(name, &id), |b| {
                b.iter(|| other(black_box(text)).expect("rival reads the document"));
            });
        }
    }
    group.finish();
}

fn benchmark_toml_values(c: &mut Criterion) {
    let Some(directory) = env::var_os("BYTESEEK_JSON_DATA") else {
        eprintln!("skipped: BYTESEEK_JSON_DATA is not set");
        return;
    };
    let directory = Path::new(&directory);
    let documents: Vec<(&str, String)> = ["fastapi-uv.lock", "ruff-Cargo.lock", "ruff-Cargo.toml"]
        .map(|file| {
            let text =
                fs::read_to_string(directory.join(file)).expect("benchmark document is readable");
            (file, text)
        })
        .into();

    benchmark_case(
        c,
        &Case {
            name: "package_names",
            pattern: "$.package[*].name",
            others: [
                ("toml_typed", toml_names),
                ("basic_toml_typed", basic_names),
                ("toml_spanner_manual", spanner_names),
            ],
        },
        &documents,
    );
    benchmark_case(
        c,
        &Case {
            name: "version",
            pattern: "$.version",
            others: [
                ("toml_typed", toml_version),
                ("basic_toml_typed", basic_version),
                ("toml_spanner_manual", spanner_version),
            ],
        },
        &documents,
    );
    benchmark_case(
        c,
        &Case {
            name: "dependency_names",
            pattern: "$.package[*].dependencies[*].name",
            others: [
                ("toml_typed", toml_dependencies),
                ("basic_toml_typed", basic_dependencies),
                ("toml_spanner_manual", spanner_dependencies),
            ],
        },
        &documents,
    );
}

criterion_group!(
    name = benches;
    config = Criterion::default()
        .warm_up_time(Duration::from_secs(1))
        .measurement_time(Duration::from_secs(2))
        .sample_size(20);
    targets = benchmark_toml_values
);
criterion_main!(benches);
