//! Reading values from JSON documents with `Searcher::find_structured_values`, `serde_json`, and
//! `sonic-rs`.
//!
//! Set `BYTESEEK_JSON_DATA` to a directory with `twitter.json` and `citm_catalog.json` from
//! <https://github.com/simdjson/simdjson/tree/master/jsonexamples>. Their lists are repeated for
//! larger documents.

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
use serde_json::{Value, json};
use sonic_rs::JsonValueTrait;

const REPEATS: [usize; 4] = [1, 3, 10, 40];

#[derive(Deserialize)]
struct Tweets<T> {
    statuses: Vec<T>,
}

#[derive(Deserialize)]
struct Text {
    text: String,
}

#[derive(Deserialize)]
struct Author<T> {
    user: T,
}

#[derive(Deserialize)]
struct Name {
    screen_name: String,
}

#[derive(Debug, Deserialize, PartialEq)]
struct User {
    id: u64,
    name: String,
    screen_name: String,
}

#[derive(Deserialize)]
struct Catalog {
    performances: Vec<Performance>,
}

#[derive(Deserialize)]
struct Performance {
    prices: Vec<Price>,
}

#[derive(Deserialize)]
struct Price {
    amount: u64,
}

type Read<T> = fn(&str) -> Vec<T>;

/// One query with the ways to answer it besides byteseek.
struct Case<T> {
    name: &'static str,
    pattern: &'static str,
    others: [(&'static str, Read<T>); 4],
}

/// Repeats the list `key` of the document at `path`, without its other keys.
fn repeated(path: &Path, key: &str, repeats: usize) -> String {
    let text = fs::read_to_string(path).expect("benchmark document is readable");
    let document: Value = serde_json::from_str(&text).expect("benchmark document is JSON");
    let items = document[key].as_array().expect("key has a list");
    let items: Vec<&Value> = (0..repeats).flat_map(|_| items).collect();
    json!({ key: items }).to_string()
}

fn tree(text: &str) -> Value {
    serde_json::from_str(text).expect("document is JSON")
}

fn typed<T: DeserializeOwned>(text: &str) -> T {
    serde_json::from_str(text).expect("document fits the type")
}

fn sonic<T: DeserializeOwned>(text: &str) -> T {
    sonic_rs::from_str(text).expect("document fits the type")
}

/// Reads the value at `path` in each tweet, skipping everything else unparsed.
fn sonic_lazy<T: DeserializeOwned>(text: &str, path: &[&str]) -> Vec<T> {
    let tweets = sonic_rs::get(text, ["statuses"]).expect("document has tweets");
    sonic_rs::to_array_iter(tweets.as_raw_str())
        .map(|tweet| {
            let tweet = tweet.expect("tweet is JSON");
            let value = tweet.pointer(path).expect("tweet has the path");
            sonic_rs::from_str(value.as_raw_str()).expect("value fits the type")
        })
        .collect()
}

fn texts(tweets: Tweets<Text>) -> Vec<String> {
    tweets
        .statuses
        .into_iter()
        .map(|tweet| tweet.text)
        .collect()
}

fn names(tweets: Tweets<Author<Name>>) -> Vec<String> {
    let users = tweets.statuses.into_iter().map(|tweet| tweet.user);
    users.map(|user| user.screen_name).collect()
}

fn users(tweets: Tweets<Author<User>>) -> Vec<User> {
    tweets
        .statuses
        .into_iter()
        .map(|tweet| tweet.user)
        .collect()
}

fn amounts(catalog: Catalog) -> Vec<u64> {
    let prices = catalog
        .performances
        .into_iter()
        .flat_map(|item| item.prices);
    prices.map(|price| price.amount).collect()
}

fn lazy_amounts(text: &str) -> Vec<u64> {
    let performances = sonic_rs::get(text, ["performances"]).expect("document has performances");
    let mut amounts = Vec::new();
    for performance in sonic_rs::to_array_iter(performances.as_raw_str()) {
        let performance = performance.expect("performance is JSON");
        let prices = performance.get("prices").expect("performance has prices");
        amounts.extend(sonic_rs::to_array_iter(prices.as_raw_str()).map(|price| {
            let price = price.expect("price is JSON");
            let amount = price.get("amount").and_then(|amount| amount.as_u64());
            amount.expect("amount is a number")
        }));
    }
    amounts
}

fn tree_strings(text: &str, path: &str) -> Vec<String> {
    let tweets = tree(text);
    let tweets = tweets["statuses"].as_array().expect("tweets are a list");
    let values = tweets.iter().map(|tweet| tweet.pointer(path));
    values
        .map(|value| {
            value
                .and_then(Value::as_str)
                .expect("value is text")
                .to_owned()
        })
        .collect()
}

fn tree_users(text: &str) -> Vec<User> {
    let mut tweets = tree(text);
    let tweets = tweets["statuses"]
        .as_array_mut()
        .expect("tweets are a list");
    let users = tweets.iter_mut().map(|tweet| tweet["user"].take());
    users
        .map(|user| serde_json::from_value(user).expect("user fits the type"))
        .collect()
}

fn tree_amounts(text: &str) -> Vec<u64> {
    let catalog = tree(text);
    let performances = catalog["performances"].as_array().expect("a list");
    let prices = performances.iter().map(|item| item["prices"].as_array());
    prices
        .flat_map(|prices| prices.expect("prices are a list"))
        .map(|price| price["amount"].as_u64().expect("amount is a number"))
        .collect()
}

fn benchmark_case<T>(c: &mut Criterion, case: &Case<T>, documents: &[String])
where
    T: DeserializeOwned + Debug + PartialEq + Send,
{
    let config = SearchConfig::builder()
        .structured_mode(Some(StructuredMode::Json))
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

    let mut group = c.benchmark_group(format!("json_values/{}", case.name));
    for text in documents {
        let size = format!("{:.1}MB", text.len() as f64 / 1e6);
        let expected = read(text);
        assert!(!expected.is_empty(), "{} finds values", case.name);
        group.throughput(Throughput::Bytes(text.len() as u64));
        group.bench_function(BenchmarkId::new("byteseek", &size), |b| {
            b.iter(|| read(black_box(text)));
        });
        group.bench_function(BenchmarkId::new("byteseek_1_thread", &size), |b| {
            one_thread.install(|| b.iter(|| read(black_box(text))));
        });
        for (name, other) in case.others {
            assert_eq!(other(text), expected, "{name} finds the same values");
            group.bench_function(BenchmarkId::new(name, &size), |b| {
                b.iter(|| other(black_box(text)));
            });
        }
    }
    group.finish();
}

fn benchmark_json_values(c: &mut Criterion) {
    let Some(directory) = env::var_os("BYTESEEK_JSON_DATA") else {
        eprintln!("skipped: BYTESEEK_JSON_DATA is not set");
        return;
    };
    let directory = Path::new(&directory);
    let documents = |file: &str, key: &str| -> Vec<String> {
        let path = directory.join(file);
        REPEATS.map(|repeats| repeated(&path, key, repeats)).into()
    };
    let tweets = documents("twitter.json", "statuses");
    let catalogs = documents("citm_catalog.json", "performances");

    benchmark_case(
        c,
        &Case {
            name: "tweet_text",
            pattern: "$.statuses[*].text",
            others: [
                ("serde_json_typed", |text| texts(typed(text))),
                ("sonic_rs_typed", |text| texts(sonic(text))),
                ("sonic_rs_lazy", |text| sonic_lazy(text, &["text"])),
                ("serde_json_value", |text| tree_strings(text, "/text")),
            ],
        },
        &tweets,
    );
    benchmark_case(
        c,
        &Case {
            name: "screen_name",
            pattern: "$.statuses[*].user.screen_name",
            others: [
                ("serde_json_typed", |text| names(typed(text))),
                ("sonic_rs_typed", |text| names(sonic(text))),
                ("sonic_rs_lazy", |text| {
                    sonic_lazy(text, &["user", "screen_name"])
                }),
                ("serde_json_value", |text| {
                    tree_strings(text, "/user/screen_name")
                }),
            ],
        },
        &tweets,
    );
    benchmark_case(
        c,
        &Case {
            name: "user",
            pattern: "$.statuses[*].user",
            others: [
                ("serde_json_typed", |text| users(typed(text))),
                ("sonic_rs_typed", |text| users(sonic(text))),
                ("sonic_rs_lazy", |text| sonic_lazy(text, &["user"])),
                ("serde_json_value", tree_users),
            ],
        },
        &tweets,
    );
    benchmark_case(
        c,
        &Case {
            name: "price_amount",
            pattern: "$.performances[*].prices[*].amount",
            others: [
                ("serde_json_typed", |text| amounts(typed(text))),
                ("sonic_rs_typed", |text| amounts(sonic(text))),
                ("sonic_rs_lazy", lazy_amounts),
                ("serde_json_value", tree_amounts),
            ],
        },
        &catalogs,
    );
}

criterion_group!(
    name = benches;
    config = Criterion::default()
        .warm_up_time(Duration::from_secs(1))
        .measurement_time(Duration::from_secs(2))
        .sample_size(20);
    targets = benchmark_json_values
);
criterion_main!(benches);
