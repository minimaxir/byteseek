from __future__ import annotations

import json
import struct
import tomllib
from typing import Any

import pytest

from byteseek import SearchConfig, SearchError, Searcher, loads


def read(document: str | bytes, mode: str, api: str = "loads") -> Any:
    if api == "loads":
        return loads(document, mode)
    searcher = Searcher("$", SearchConfig(structured_mode=mode))
    values = searcher.find_structured_values(document)
    return values[0] if len(values) == 1 else values


def assert_same(actual: Any, expected: Any) -> None:
    assert type(actual) is type(expected)
    if isinstance(expected, float):
        assert struct.pack(">d", actual) == struct.pack(">d", expected)
    elif isinstance(expected, dict):
        assert list(actual) == list(expected)
        for key in expected:
            assert_same(actual[key], expected[key])
    elif isinstance(expected, list):
        assert len(actual) == len(expected)
        for left, right in zip(actual, expected, strict=True):
            assert_same(left, right)
    else:
        assert actual == expected


@pytest.mark.parametrize("api", ["loads", "values"])
@pytest.mark.parametrize(
    "document",
    [
        '{"z": [true, null, 2.5, "e\\u0041"], "a": 18446744073709551615}',
        '{"a\\u0062": 1, "": 2, "a": 3}',
        '{\r\n "emoji": "😀", "nul": "\\u0000"\r\n}',
        "-9223372036854775808",
        "9223372036854775807",
        "0.1",
        "1.2345678901234567",
    ],
)
def test_json_matches_stdlib(api: str, document: str) -> None:
    assert_same(read(document, "json", api), json.loads(document))


@pytest.mark.parametrize("api", ["loads", "values"])
@pytest.mark.parametrize(
    "document",
    [
        "a.b.c = 1\n",
        "a = {b = 1, c = [2, 3]}\n",
        "[[a]]\nb = 1\n[[a]]\nb = 2\n",
        "offset = 1979-05-27T07:32:00-07:00\nlocal = 1979-05-27T07:32:00\n",
        "day = 1979-05-27\nclock = 07:32:00.123456789\n",
        'text = """one\\\n  two"""\nhex = 0x10\noctal = 0o10\nbinary = 0b10\n',
        "positive = inf\nnegative = -inf\nnot_number = nan\n",
        'nul = "\\u0000"\nemoji = "😀"\n"" = 1\n',
    ],
)
def test_toml_matches_stdlib(api: str, document: str) -> None:
    assert_same(read(document, "toml", api), tomllib.loads(document))


@pytest.mark.parametrize("api", ["loads", "values"])
@pytest.mark.parametrize(
    ("document", "expected"),
    [
        ("a: |\n  one\n  two\n", {"a": "one\ntwo\n"}),
        ("a: >-\n  one\n  two\n", {"a": "one two"}),
        ("a: |2\n    one\n", {"a": "  one\n"}),
        ("a: one\n  two\nb: \"three\n  four\"\n", {"a": "one two", "b": "three four"}),
        ("a: &x [1, 2]\nb: *x\n", {"a": [1, 2], "b": [1, 2]}),
        ("a: [\n  1,\n  2\n]\n", {"a": [1, 2]}),
        ("a: !!str 1\nb: !!str\n", {"a": "1", "b": ""}),
        ("yes_value: yes\nno_value: off\nnumber: 0755\n", {"yes_value": True, "no_value": False, "number": 755}),
        ("1: one\ntrue: yes\n", {"1": "one", "true": True}),
    ],
)
def test_yaml_values(api: str, document: str, expected: object) -> None:
    assert_same(read(document, "yaml", api), expected)


@pytest.mark.parametrize("api", ["loads", "values"])
@pytest.mark.parametrize(
    ("document", "expected"),
    [
        ("a: !!float 123\n", {"a": 123.0}),
        ("a: !!int \"123\"\n", {"a": 123}),
        ("a: !!bool \"yes\"\n", {"a": True}),
        ("a: !!null 1\n", {"a": None}),
        ("a: !!null ''\n", {"a": None}),
        ("a: !!binary SGVsbG8=\n", {"a": b"Hello"}),
        ("a: !!binary |\n  SGVs\n  bG8=\n", {"a": b"Hello"}),
    ],
)
def test_yaml_standard_tags(api: str, document: str, expected: object) -> None:
    assert_same(read(document, "yaml", api), expected)


@pytest.mark.parametrize("api", ["loads", "values"])
def test_yaml_invalid_standard_tag_has_position(api: str) -> None:
    with pytest.raises(SearchError, match=r"line \d+ column \d+"):
        read("a: !!int abc\n", "yaml", api)


@pytest.mark.parametrize("api", ["loads", "values"])
@pytest.mark.xfail(strict=True, reason="pre-existing YAML root block-scalar context bug")
def test_yaml_root_block_scalar(api: str) -> None:
    assert_same(read("--- >\nline1\nline2\n", "yaml", api), "line1 line2\n")


@pytest.mark.parametrize("mode", ["json", "yaml", "toml"])
@pytest.mark.parametrize("api", ["loads", "values"])
def test_byte_inputs_and_leading_bom(mode: str, api: str) -> None:
    documents = {
        "json": (b"\xef\xbb\xbf{\"a\": 1}", {"a": 1}),
        "yaml": (b"\xef\xbb\xbfa: 1\n", {"a": 1}),
        "toml": (b"\xef\xbb\xbfa = 1\n", {"a": 1}),
    }
    document, expected = documents[mode]
    assert_same(read(document, mode, api), expected)
    assert_same(read(bytearray(document), mode, api), expected)
    assert_same(read(memoryview(document), mode, api), expected)
    with pytest.raises(ValueError):
        read(b"\xff", mode, api)


@pytest.mark.parametrize("api", ["loads", "values"])
def test_json_decimal_roundtrip(api: str) -> None:
    document = '{"x":43.474709000000132}'
    assert_same(read(document, "json", api), json.loads(document))


@pytest.mark.parametrize("api", ["loads", "values"])
def test_json_negative_zero_integer(api: str) -> None:
    assert_same(read("-0", "json", api), 0)


@pytest.mark.parametrize("api", ["loads", "values"])
def test_json_large_integer_conversion_is_documented(api: str) -> None:
    assert_same(read("18446744073709551616", "json", api), float(18446744073709551616))


@pytest.mark.parametrize("api", ["loads", "values"])
def test_yaml_large_integer_remains_integer(api: str) -> None:
    assert_same(read("18446744073709551615", "yaml", api), 18446744073709551615)


@pytest.mark.parametrize("api", ["loads", "values"])
def test_yaml_merge_key_order(api: str) -> None:
    document = "base: &b {x: 1}\njob:\n  <<: *b\n  y: 2\n"
    expected = {"base": {"x": 1}, "job": {"x": 1, "y": 2}}
    assert_same(read(document, "yaml", api), expected)


@pytest.mark.parametrize("api", ["loads", "values"])
@pytest.mark.parametrize(
    ("document", "expected"),
    [
        ("? ''\n: x\na: 1\n", {"": "x", "a": 1}),
        ("? ''\n: type: array\ndefault: 100\n", {"": {"type": "array"}, "default": 100}),
    ],
)
def test_yaml_complex_key_does_not_stringify_scalars(api: str, document: str, expected: object) -> None:
    assert_same(read(document, "yaml", api), expected)


@pytest.mark.xfail(strict=True, reason="a second leading TOML BOM is invalid")
def test_toml_rejects_double_bom() -> None:
    with pytest.raises(ValueError):
        loads(b"\xef\xbb\xbf\xef\xbb\xbfa = 1\n", "toml")


def test_find_structured_yaml_tag_handle() -> None:
    document = "%TAG !yaml! tag:yaml.org,2002:\n---\n!yaml!str \"foo\"\n"
    assert_same(read(document, "yaml", "values"), "foo")


def test_loads_rejects_multiple_yaml_documents() -> None:
    with pytest.raises(ValueError):
        loads("---\nscalar1\n...\nkey: value\n", "yaml")


@pytest.mark.xfail(strict=True, reason="document end without a following --- drops the next document")
def test_find_structured_yaml_document_end_without_marker() -> None:
    document = "---\nscalar1\n...\nkey: value\n"
    searcher = Searcher(["$[0]", "$[1]"], SearchConfig(structured_mode="yaml"))
    assert_same(searcher.find_structured_values(document), ["scalar1", {"key": "value"}])
