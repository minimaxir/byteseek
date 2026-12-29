use std::collections::HashMap;

use crate::{SearchConfig, Searcher, StructuredMode};
use serde::Deserialize;
use serde::de::IgnoredAny;

fn toml_searcher(pattern: &str) -> Searcher {
    let config = SearchConfig::builder()
        .structured_mode(Some(StructuredMode::Toml))
        .build();
    Searcher::new([pattern], config).expect("TOML pattern compiles")
}

#[test]
fn toml_values_read_tables_arrays_and_dotted_keys_from_items() {
    #[derive(Debug, Deserialize, PartialEq)]
    struct Dependency {
        name: String,
    }
    #[derive(Debug, Deserialize, PartialEq)]
    struct Meta {
        enabled: bool,
    }
    #[derive(Debug, Deserialize, PartialEq)]
    struct Package {
        name: String,
        dependencies: Vec<Dependency>,
        meta: Option<Meta>,
    }
    #[derive(Debug, Deserialize, PartialEq)]
    struct Dotted {
        value: i64,
    }
    #[derive(Debug, Deserialize, PartialEq)]
    struct Inline {
        x: i64,
        y: Vec<i64>,
    }

    let text = r#"
root.dotted.value = 3
inline = {x = 4, y = [5, 6]}
[[package]]
name = "one"
dependencies = [{name = "alpha"}, {name = "beta"}]
[package.meta]
enabled = true
[[package]]
name = "two"
dependencies = []
"#;

    let packages: Vec<Package> = toml_searcher("$.package[*]")
        .find_structured_values(text)
        .expect("packages deserialize");
    assert_eq!(
        packages,
        [
            Package {
                name: "one".to_owned(),
                dependencies: vec![
                    Dependency {
                        name: "alpha".to_owned(),
                    },
                    Dependency {
                        name: "beta".to_owned(),
                    },
                ],
                meta: Some(Meta { enabled: true }),
            },
            Package {
                name: "two".to_owned(),
                dependencies: vec![],
                meta: None,
            },
        ]
    );
    let names: Vec<String> = toml_searcher("$.package[*].dependencies[*].name")
        .find_structured_values(text)
        .expect("dependency names deserialize");
    assert_eq!(names, ["alpha", "beta"]);
    let dotted: Vec<Dotted> = toml_searcher("$.root.dotted")
        .find_structured_values(text)
        .expect("dotted table deserializes");
    assert_eq!(dotted, [Dotted { value: 3 }]);
    let inline: Vec<Inline> = toml_searcher("$.inline")
        .find_structured_values(text)
        .expect("inline table deserializes");
    assert_eq!(
        inline,
        [Inline {
            x: 4,
            y: vec![5, 6]
        }]
    );
}

#[test]
fn toml_values_read_all_scalar_forms_and_source_datetimes() {
    #[derive(Debug, Deserialize)]
    struct Inline {
        x: i64,
    }
    #[derive(Debug, Deserialize)]
    struct Everything {
        text: String,
        integer: i64,
        float: f64,
        boolean: bool,
        array: Vec<i64>,
        table: Inline,
        offset: String,
        local_datetime: String,
        day: String,
        clock: String,
        multiline: String,
        positive: f64,
        negative: f64,
        not_number: f64,
    }

    let text = ("\u{feff}".to_owned()
        + r#"text = "hello"
integer = -12
float = 1.5
boolean = true
array = [1, 2]
table = {x = 3}
offset = 1979-05-27 07:32:00Z
local_datetime = 1979-05-27T07:32
day = 1979-05-27
clock = 07:32:00.1200
multiline = """one\
  two"""
positive = inf
negative = -inf
not_number = nan
"#)
    .replace('\n', "\r\n");

    let values: Vec<Everything> = toml_searcher("$")
        .find_structured_values(&text)
        .expect("all TOML scalar forms deserialize");
    let value = &values[0];
    assert_eq!(value.text, "hello");
    assert_eq!(value.integer, -12);
    assert_eq!(value.float, 1.5);
    assert!(value.boolean);
    assert_eq!(value.array, [1, 2]);
    assert_eq!(value.table.x, 3);
    assert_eq!(value.offset, "1979-05-27T07:32:00Z");
    assert_eq!(value.local_datetime, "1979-05-27T07:32:00");
    assert_eq!(value.day, "1979-05-27");
    assert_eq!(value.clock, "07:32:00.1200");
    assert_eq!(value.multiline, "onetwo");
    assert!(value.positive.is_infinite() && value.positive.is_sign_positive());
    assert!(value.negative.is_infinite() && value.negative.is_sign_negative());
    assert!(value.not_number.is_nan());
}

#[test]
fn toml_values_support_integer_limits_enums_newtypes_and_ignored_any() {
    #[derive(Debug, Deserialize)]
    struct Limits {
        min: i64,
        max: i64,
        wide: i128,
        negative_wide: i128,
    }
    #[derive(Debug, Deserialize, PartialEq)]
    enum Example {
        Unit,
        Newtype(String),
        Tuple(i64, i64),
        Struct { x: i64 },
    }
    #[derive(Debug, Deserialize)]
    struct Enums {
        unit: Example,
        newtype: Example,
        tuple: Example,
        structure: Example,
    }
    #[derive(Debug, Deserialize, PartialEq)]
    struct Newtype(i64);
    #[derive(Debug, Deserialize)]
    struct Ignored {
        known: i64,
        ignored: IgnoredAny,
    }

    let limits: Vec<Limits> = toml_searcher("$")
        .find_structured_values(
            "min = -9223372036854775808\nmax = 9223372036854775807\nwide = 9223372036854775808\nnegative_wide = -9223372036854775809\n",
        )
        .expect("integer limits deserialize");
    assert_eq!(limits[0].min, i64::MIN);
    assert_eq!(limits[0].max, i64::MAX);
    assert_eq!(limits[0].wide, i128::from(i64::MAX) + 1);
    assert_eq!(limits[0].negative_wide, i128::from(i64::MIN) - 1);

    let enums: Vec<Enums> = toml_searcher("$")
        .find_structured_values(
            "unit = \"Unit\"\nnewtype = {Newtype = \"hello\"}\ntuple = {Tuple = [1, 2]}\nstructure = {Struct = {x = 3}}\n",
        )
        .expect("enums deserialize");
    assert_eq!(enums[0].unit, Example::Unit);
    assert_eq!(enums[0].newtype, Example::Newtype("hello".to_owned()));
    assert_eq!(enums[0].tuple, Example::Tuple(1, 2));
    assert_eq!(enums[0].structure, Example::Struct { x: 3 });

    let newtypes: Vec<Newtype> = toml_searcher("$.value")
        .find_structured_values("value = 42\n")
        .expect("newtype struct deserializes");
    assert_eq!(newtypes, [Newtype(42)]);
    let ignored: Vec<Ignored> = toml_searcher("$")
        .find_structured_values("known = 1\nignored = {nested = [true, {x = 2}]}\n")
        .expect("ignored values deserialize");
    assert_eq!(ignored[0].known, 1);
    let _ = &ignored[0].ignored;
}

#[test]
fn toml_values_keep_predicate_items_limits_and_error_positions() {
    let text = "[[items]]\nn = 1\n[[items]]\nn = 2\n[[items]]\nn = 3\n";
    let predicates: Vec<u64> = toml_searcher("$.n > 1")
        .find_structured_values(text)
        .expect("predicate values deserialize");
    assert_eq!(predicates, [2, 3]);
    let paths: Vec<u64> = toml_searcher("$.items[*].n")
        .find_structured_values(text)
        .expect("path values deserialize");
    assert_eq!(paths, [1, 2, 3]);

    let config = SearchConfig::builder()
        .structured_mode(Some(StructuredMode::Toml))
        .max_matches(Some(2))
        .build();
    let limited = Searcher::new(["$.items[*].n"], config)
        .expect("pattern compiles")
        .find_structured_values::<u64>(text)
        .expect("limited values deserialize");
    assert_eq!(limited, [1, 2]);

    let invalid = "items = [{n = 1}, {n = \"bad\"}, {n = 3}]\n";
    let error = toml_searcher("$.items[*].n")
        .find_structured_values::<u64>(invalid)
        .expect_err("a string is not a u64");
    let start = invalid.find("\"bad\"").expect("bad value is present");
    assert!(
        error
            .to_string()
            .contains(&format!("bytes {start}..{}", start + 5)),
        "{error}"
    );
}

#[test]
fn toml_values_reject_invalid_documents_outside_the_match_path() {
    for document in [
        "a = 1\na = 2\n",
        "[a]\nx = 1\n[a]\ny = 2\n",
        "a = 1\nb = @\n",
    ] {
        for pattern in ["$.a", "$.missing"] {
            assert!(
                toml_searcher(pattern)
                    .find_structured_values::<u64>(document)
                    .is_err(),
                "{pattern} in {document:?}"
            );
        }
    }
}

#[test]
fn toml_values_cover_serde_integer_and_collection_types() {
    #[derive(Debug, Deserialize)]
    struct Numbers {
        small: u64,
        large: u64,
        wide: u128,
        huge: u128,
        signed: i128,
        float: f64,
    }
    #[derive(Debug, Deserialize)]
    struct Optional {
        present: Option<String>,
        missing: Option<String>,
    }
    #[derive(Debug, Deserialize)]
    struct Flat {
        a: i64,
        #[serde(flatten)]
        extra: HashMap<String, serde_json::Value>,
    }

    let numbers: Vec<Numbers> = toml_searcher("$")
        .find_structured_values(
            "small = 1\nlarge = 9223372036854775808\nwide = 18446744073709551615\nhuge = 18446744073709551616\nsigned = -9223372036854775809\nfloat = 1.5\n",
        )
        .expect("integer types deserialize");
    assert_eq!(numbers[0].small, 1);
    assert_eq!(numbers[0].large, i64::MAX as u64 + 1);
    assert_eq!(numbers[0].wide, u64::MAX as u128);
    assert_eq!(numbers[0].huge, u64::MAX as u128 + 1);
    assert_eq!(numbers[0].signed, i128::from(i64::MIN) - 1);
    assert_eq!(numbers[0].float, 1.5);

    let optional: Vec<Optional> = toml_searcher("$")
        .find_structured_values("present = \"yes\"\n")
        .expect("options deserialize");
    assert_eq!(optional[0].present.as_deref(), Some("yes"));
    assert_eq!(optional[0].missing, None);

    let character: Vec<char> = toml_searcher("$.letter")
        .find_structured_values("letter = \"x\"\n")
        .expect("char deserializes");
    assert_eq!(character, ['x']);
    let boxed: Vec<Box<str>> = toml_searcher("$.text")
        .find_structured_values("text = \"hello\"\n")
        .expect("boxed string deserializes");
    assert_eq!(boxed[0].as_ref(), "hello");

    let map: Vec<HashMap<String, serde_json::Value>> = toml_searcher("$")
        .find_structured_values("a = 1\nb = \"x\"\n")
        .expect("map deserializes");
    assert_eq!(map[0]["a"], 1);
    assert_eq!(map[0]["b"], "x");
    let flat: Vec<Flat> = toml_searcher("$")
        .find_structured_values("a = 1\nb = 2\n")
        .expect("flatten deserializes");
    assert_eq!(flat[0].a, 1);
    assert_eq!(flat[0].extra["b"], 2);

    let json: Vec<serde_json::Value> = toml_searcher("$")
        .find_structured_values("a = [1, true, \"x\"]\n")
        .expect("JSON value deserializes");
    assert_eq!(json[0]["a"][0], 1);
    assert_eq!(json[0]["a"][1], true);
    assert_eq!(json[0]["a"][2], "x");
}

#[test]
fn toml_values_cover_untagged_and_internally_tagged_enums() {
    #[derive(Debug, Deserialize, PartialEq)]
    #[serde(untagged)]
    enum Untagged {
        Integer(i64),
        Text(String),
        List(Vec<i64>),
    }
    #[derive(Debug, Deserialize, PartialEq)]
    #[serde(tag = "kind")]
    enum Internal {
        A { x: i64 },
        B { y: String },
    }

    for (text, expected) in [
        ("value = 1\n", Untagged::Integer(1)),
        ("value = \"x\"\n", Untagged::Text("x".to_owned())),
        ("value = [1, 2]\n", Untagged::List(vec![1, 2])),
    ] {
        let values: Vec<Untagged> = toml_searcher("$.value")
            .find_structured_values(text)
            .expect("untagged enum deserializes");
        assert_eq!(values, [expected]);
    }
    for (text, expected) in [
        ("value = {kind = \"A\", x = 1}\n", Internal::A { x: 1 }),
        (
            "value = {kind = \"B\", y = \"yes\"}\n",
            Internal::B {
                y: "yes".to_owned(),
            },
        ),
    ] {
        let values: Vec<Internal> = toml_searcher("$.value")
            .find_structured_values(text)
            .expect("internally tagged enum deserializes");
        assert_eq!(values, [expected]);
    }
}

#[test]
fn keys_of_every_format_deserialize_into_the_type_of_the_map() {
    use std::collections::BTreeMap;

    #[derive(Debug, PartialEq, Eq, PartialOrd, Ord, serde::Deserialize)]
    struct Status(u16);

    #[derive(Debug, PartialEq, Eq, PartialOrd, Ord, serde::Deserialize)]
    #[serde(rename_all = "lowercase")]
    enum Method {
        Get,
        Post,
    }

    for (mode, codes, flags, methods, invalid) in [
        (
            StructuredMode::Json,
            r#"{"a": {"200": "ok", "404": "gone"}}"#,
            r#"{"a": {"true": 1, "false": 0}}"#,
            r#"{"a": {"get": 1, "post": 2}}"#,
            r#"{"a": {"70000": "ok"}}"#,
        ),
        (
            StructuredMode::Yaml,
            "a:\n  200: ok\n  '404': gone\n",
            "a:\n  true: 1\n  false: 0\n",
            "a: {get: 1, post: 2}\n",
            "a:\n  70000: ok\n",
        ),
        (
            StructuredMode::Toml,
            "[a]\n200 = 'ok'\n'404' = 'gone'\n",
            "[a]\ntrue = 1\nfalse = 0\n",
            "[a]\nget = 1\npost = 2\n",
            "[a]\n70000 = 'ok'\n",
        ),
    ] {
        let config = SearchConfig::builder().structured_mode(Some(mode)).build();
        let searcher = Searcher::new(["$.a"], config).expect("pattern compiles");
        assert_eq!(
            searcher.find_structured_values(codes),
            Ok(vec![BTreeMap::from([
                (Status(200), "ok".to_owned()),
                (Status(404), "gone".to_owned()),
            ])]),
            "{mode:?}"
        );
        assert_eq!(
            searcher.find_structured_values(flags),
            Ok(vec![BTreeMap::from([(true, 1), (false, 0)])]),
            "{mode:?}"
        );
        assert_eq!(
            searcher.find_structured_values(methods),
            Ok(vec![BTreeMap::from([(Method::Get, 1), (Method::Post, 2)])]),
            "{mode:?}"
        );
        assert!(
            searcher
                .find_structured_values::<BTreeMap<u16, String>>(invalid)
                .is_err(),
            "{mode:?}"
        );
    }
}
