from __future__ import annotations

import copy
import json
import pickle
import random
import struct
import threading
import tomllib
from collections.abc import Callable
from datetime import date, datetime, time, timedelta, timezone
from enum import StrEnum
from pathlib import Path
from typing import Any

import pytest
import yaml

from byteseek import (
    CaseMode,
    FileMatchResult,
    Match,
    PathOrder,
    SearchConfig,
    Searcher,
    SearchError,
    StructuredFileMatchResult,
    StructuredMatch,
    StructuredMatchKind,
    StructuredMode,
    StructuredPredicateHandling,
    loads,
)


def test_search_config_defaults() -> None:
    config = SearchConfig()

    assert config.case_mode == CaseMode.SENSITIVE
    assert config.boolean_queries is False
    assert config.whole_word is False
    assert config.overlapping is False
    assert config.ignore_gitignore is False
    assert config.regex is False
    assert config.hidden is False
    assert config.path_order == PathOrder.DISCOVERY
    assert config.max_matches is None
    assert config.max_edit_distance is None
    assert config.structured_mode is None
    assert config.structured_predicate_handling == StructuredPredicateHandling.IGNORE


def test_search_config_sets_every_option() -> None:
    config = SearchConfig(
        case_mode=CaseMode.ASCII_INSENSITIVE,
        boolean_queries=True,
        whole_word=True,
        overlapping=True,
        ignore_gitignore=True,
        path_order=PathOrder.PATH,
        max_matches=4,
        max_edit_distance=1,
        structured_mode=StructuredMode.JSON,
        structured_predicate_handling=StructuredPredicateHandling.ERROR,
    )

    assert config.case_mode is CaseMode.ASCII_INSENSITIVE
    assert config.boolean_queries is True
    assert config.whole_word is True
    assert config.overlapping is True
    assert config.ignore_gitignore is True
    assert config.path_order is PathOrder.PATH
    assert config.max_matches == 4
    assert config.max_edit_distance == 1
    assert config.structured_mode is StructuredMode.JSON
    assert config.structured_predicate_handling is StructuredPredicateHandling.ERROR


@pytest.mark.parametrize(
    ("option", "enum"),
    [
        ("case_mode", CaseMode),
        ("path_order", PathOrder),
        ("structured_mode", StructuredMode),
        ("structured_predicate_handling", StructuredPredicateHandling),
    ],
)
def test_enum_options_round_trip_members_and_their_values(option: str, enum: type[StrEnum]) -> None:
    def configured(value: object) -> object:
        options: dict[str, Any] = {option: value}
        return getattr(SearchConfig(**options), option)

    for member in enum:
        assert configured(member) is member
        assert configured(member.value) is member

    with pytest.raises(ValueError, match="is not a valid"):
        configured("bogus")


def test_negative_limits_raise_value_error() -> None:
    with pytest.raises(ValueError, match="max_matches must be at least 0, not -1"):
        SearchConfig(max_matches=-1)
    with pytest.raises(ValueError, match="max_edit_distance"):
        SearchConfig(max_edit_distance=-2)


def test_search_config_compares_hashes_pickles_and_reprs_by_options() -> None:
    config = SearchConfig(case_mode="ascii_insensitive", max_matches=3)
    same = SearchConfig(max_matches=3, case_mode=CaseMode.ASCII_INSENSITIVE)

    assert config == same and hash(config) == hash(same)
    assert config != SearchConfig()
    assert pickle.loads(pickle.dumps(config)) == config
    assert repr(SearchConfig()) == "SearchConfig()"
    assert repr(config) == "SearchConfig(case_mode=CaseMode.ASCII_INSENSITIVE, max_matches=3)"


def test_searcher_accepts_a_string_or_any_iterable_of_strings() -> None:
    assert Searcher("needle").patterns == ("needle",)
    assert Searcher(pattern for pattern in ["a", "b"]).patterns == ("a", "b")
    assert len(Searcher({"x"}).patterns) == 1
    with pytest.raises(TypeError):
        Searcher([1])  # type: ignore[list-item]


def test_searcher_reprs_and_pickles_as_its_patterns_and_options() -> None:
    config = SearchConfig(whole_word=True)
    searcher = Searcher(("error", "timeout"), config)

    assert repr(Searcher(["error"])) == "Searcher(['error'])"
    assert repr(searcher) == "Searcher(['error', 'timeout'], SearchConfig(whole_word=True))"
    restored = pickle.loads(pickle.dumps(searcher))
    assert restored.patterns == searcher.patterns
    assert restored.config == config
    assert restored.find("error: timeout") == searcher.find("error: timeout")


def test_invalid_pattern_inputs_raise() -> None:
    with pytest.raises(SearchError):
        Searcher([])

    with pytest.raises(SearchError):
        Searcher(["abc", ""])


def test_boolean_queries_match_lines_regardless_of_term_order() -> None:
    config = SearchConfig(boolean_queries=True)
    searcher = Searcher(["time AND date"], config)
    lines = searcher.find_lines("time before date\ndate before time\ntime only")

    assert [line.line for line in lines] == ["time before date", "date before time"]


def test_case_sensitive_single_pattern() -> None:
    searcher = Searcher(["cat"])
    matches = searcher.find("cat scatter catalog")

    assert [(match.start, match.end, match.pattern_index) for match in matches] == [
        (0, 3, 0),
        (5, 8, 0),
        (12, 15, 0),
    ]
    first = searcher.find_first("zzz cat zzz")
    assert first is not None and first.start == 4
    assert searcher.contains("catalog")
    assert searcher.count("cat cat cat") == 3


def test_case_insensitive_single_pattern() -> None:
    config = SearchConfig(case_mode=CaseMode.ASCII_INSENSITIVE)
    searcher = Searcher(["warn"], config)
    matches = searcher.find("WARN Warn warning wArN")

    assert len(matches) == 4
    assert matches[0].start == 0
    assert matches[1].start == 5
    assert matches[2].start == 10
    assert matches[3].start == 18


def test_case_insensitive_tail_anchor_does_not_panic() -> None:
    config = SearchConfig(case_mode=CaseMode.ASCII_INSENSITIVE)
    searcher = Searcher(["warn"], config)
    haystack = ("x" * 5_000) + "W"

    assert searcher.find(haystack) == []


def test_overlapping_and_whole_word() -> None:
    overlapping = Searcher(["ana"], SearchConfig(overlapping=True))
    overlaps = overlapping.find("bananana")
    assert [match.start for match in overlaps] == [1, 3, 5]

    whole_word = Searcher(["cat"], SearchConfig(whole_word=True))
    words = whole_word.find("cat scatter cat catalog")
    assert [match.start for match in words] == [0, 12]


def test_max_matches_is_honored() -> None:
    searcher = Searcher(["a"], SearchConfig(max_matches=2))
    matches = searcher.find("aaaa")

    assert len(matches) == 2
    assert searcher.count("aaaa") == 2


def test_approximate_matching_finds_typos() -> None:
    config = SearchConfig(max_edit_distance=1)
    searcher = Searcher(["ERROR"], config)
    matches = searcher.find("EROR\nERROR\nERRPR")

    assert [(match.start, match.end) for match in matches] == [(0, 4), (5, 10), (11, 16)]
    first = searcher.find_first("xx EROR yy")
    assert first is not None and first.start == 3
    assert searcher.contains("ERRPR")


def test_approximate_matching_respects_case_and_whole_word() -> None:
    config = SearchConfig(
        case_mode=CaseMode.ASCII_INSENSITIVE,
        whole_word=True,
        max_edit_distance=1,
    )
    searcher = Searcher(["warn"], config)
    matches = searcher.find("WARN worn warning swarn")

    assert [(match.start, match.end) for match in matches] == [(0, 4), (5, 9)]


def test_approximate_matching_respects_overlapping_and_line_boundaries() -> None:
    overlap_searcher = Searcher(
        ["anna"], SearchConfig(overlapping=True, max_edit_distance=1)
    )
    overlap_matches = overlap_searcher.find("bananana")
    assert [match.start for match in overlap_matches] == [1, 3, 5]

    line_searcher = Searcher(["ERROR"], SearchConfig(max_edit_distance=1))
    lines = line_searcher.find_lines("ER\nROR\nEROR\n")
    assert [line.line for line in lines] == ["EROR"]


def test_multi_pattern_indexes_follow_patterns() -> None:
    searcher = Searcher(
        ["he", "she", "his", "hers"], SearchConfig(overlapping=True)
    )
    matches = searcher.find("ushers and his")

    assert searcher.patterns == ("he", "she", "his", "hers")
    assert [match.pattern_index for match in matches] == [1, 0, 3, 2]


def test_sensitive_non_overlapping_multi_pattern_ties_and_limits() -> None:
    searcher = Searcher(["a", "ab", "ab"])
    haystack = "ab ab"

    matches = searcher.find(haystack)

    assert [(match.start, match.end, match.pattern_index) for match in matches] == [
        (0, 2, 1),
        (3, 5, 1),
    ]
    first = searcher.find_first(haystack)
    assert first is not None
    assert (first.start, first.end, first.pattern_index) == (0, 2, 1)
    assert searcher.contains(haystack)
    assert searcher.count(haystack) == 2
    assert Searcher(["a", "ab", "ab"], SearchConfig(max_matches=1)).count(
        haystack
    ) == 1


def test_ascii_insensitive_non_overlapping_multi_pattern_apis() -> None:
    config = SearchConfig(case_mode=CaseMode.ASCII_INSENSITIVE)
    searcher = Searcher(["ab", "AB", "abc"], config)
    haystack = ("x" * 10) + "ABC" + ("x" * 577) + "ab" + ("x" * 3_504)

    matches = searcher.find(haystack)

    assert [(match.start, match.end, match.pattern_index) for match in matches] == [
        (10, 13, 2),
        (590, 592, 0),
    ]
    first = searcher.find_first(haystack)
    assert first is not None
    assert (first.start, first.end, first.pattern_index) == (10, 13, 2)
    assert searcher.contains(haystack)
    assert searcher.count(haystack) == 2
    assert Searcher(["ab", "AB", "abc"], SearchConfig(
        case_mode=CaseMode.ASCII_INSENSITIVE,
        max_matches=1,
    )).count(haystack) == 1
    assert Searcher(["aab", "xyz"], config).find("a") == []


def test_large_parallel_lines_preserve_python_order_and_offsets() -> None:
    searcher = Searcher(["alpha", "beta"])
    haystack = "alpha beta\nnone\n" * 60_000

    lines = searcher.find_lines(haystack, parallel=True)

    assert len(lines) == 60_000
    assert lines[0].line_number == 1
    assert [(match.start, match.end, match.pattern_index) for match in lines[0].matches] == [
        (0, 5, 0),
        (6, 10, 1),
    ]
    assert lines[-1].line_number == 119_999
    assert [(match.start, match.end) for match in lines[-1].matches] == [(0, 5), (6, 10)]


def test_python_result_objects_preserve_repr_and_immutability() -> None:
    line_match = Searcher(["error"]).find_lines("error found")[0]

    assert repr(line_match) == "LineMatch(line_number=1, line='error found', matches=<1 match>)"
    with pytest.raises(AttributeError):
        line_match.line_number = 2  # type: ignore[misc]

    matches = line_match.matches
    assert isinstance(matches, tuple)
    assert [(match.start, match.end, match.pattern_index) for match in matches] == [(0, 5, 0)]
    assert len(line_match.matches) == 1


def test_search_config_options_are_keyword_only() -> None:
    with pytest.raises(TypeError):
        SearchConfig(CaseMode.ASCII_INSENSITIVE)  # type: ignore[call-arg]

    config = SearchConfig(
        case_mode=CaseMode.ASCII_INSENSITIVE,
        whole_word=True,
        ignore_gitignore=True,
        max_matches=4,
        max_edit_distance=1,
    )

    assert config.case_mode == CaseMode.ASCII_INSENSITIVE
    assert config.whole_word is True
    assert config.ignore_gitignore is True
    assert config.max_matches == 4
    assert config.max_edit_distance == 1
    assert config.path_order == PathOrder.DISCOVERY


def test_matches_of_one_pattern_share_its_index_object() -> None:
    # Python itself shares the small integers, so the pattern must come after those.
    patterns = [f"pattern{index:03}" for index in range(300)]
    first, second = Searcher(patterns).find("pattern299 pattern299")

    assert first.pattern_index == 299
    assert first.pattern_index is second.pattern_index


def test_file_result_types_are_exported() -> None:
    assert FileMatchResult.__name__ == "FileMatchResult"
    assert StructuredFileMatchResult.__name__ == "StructuredFileMatchResult"
    assert StructuredMatch.__name__ == "StructuredMatch"


def test_line_search_methods_are_equivalent() -> None:
    config = SearchConfig(case_mode=CaseMode.ASCII_INSENSITIVE)
    searcher = Searcher(["error", "panic"], config)

    haystack = "ok\nERROR found\nnope\npanic: bad\n"
    sequential = searcher.find_lines(haystack)
    parallel = searcher.find_lines(haystack, parallel=True)

    assert len(sequential) == 2
    assert sequential[0].line_number == 2
    assert sequential[1].line_number == 4

    seq_projection = [
        (
            line_match.line_number,
            line_match.line,
            [(match.start, match.end, match.pattern_index) for match in line_match.matches],
        )
        for line_match in sequential
    ]
    par_projection = [
        (
            line_match.line_number,
            line_match.line,
            [(match.start, match.end, match.pattern_index) for match in line_match.matches],
        )
        for line_match in parallel
    ]
    assert seq_projection == par_projection


def test_streaming_json_predicates_filter_unrelated_fields() -> None:
    searcher = Searcher(
        ["$.latency_ms > 500"], SearchConfig(structured_mode=StructuredMode.JSON)
    )
    document = ('{"events":[{"unused":"not a timestamp","latency_ms":10},'
                '{"unused":null,"latency_ms":900},'
                '{"unused":false,"latency_ms":"slow"}]}')
    matches = searcher.find_structured(document)
    assert [(match.path, match.node_text, match.match_kind) for match in matches] == [
        ("$.events[1].latency_ms", "900", StructuredMatchKind.PREDICATE)
    ]


@pytest.mark.parametrize("limit", [None, 0, 1, 7, 8, 9, 12])
def test_batched_structured_paths_preserve_order_and_limits(
    tmp_path: Path, limit: int | None
) -> None:
    indexes = [9, 0, 4, 2, 20, 8, 1, 5, 3, 6, 7, 9]
    patterns = [f"$.rows[{index}].v" for index in indexes]
    document = '{"rows":[' + ",".join(f'{{"v":{index}}}' for index in range(10)) + "]}"
    searcher = Searcher(patterns, SearchConfig(
        structured_mode=StructuredMode.JSON, max_matches=limit
    ))
    expected = [(pattern_index, patterns[pattern_index], str(index))
                for pattern_index, index in enumerate(indexes) if index < 10]
    if limit is not None:
        expected = expected[:limit]
    matches = searcher.find_structured(document)
    assert [(match.pattern_index, match.path, match.node_text) for match in matches] == expected
    assert all(document[match.start:match.end] == match.node_text for match in matches)
    (tmp_path / "input.json").write_text(document, encoding="utf-8")
    files = searcher.find_structured_path(str(tmp_path))
    assert [(match.pattern_index, match.path, match.node_text)
            for file in files for match in file.matches] == expected


def test_structured_search_exposes_rich_matches(tmp_path: Path) -> None:
    config = SearchConfig(
        structured_mode=StructuredMode.JSON,
        path_order=PathOrder.PATH,
    )
    searcher = Searcher(["$.user.name"], config)
    document = '{"user":{"name":"Alice"}}'

    matches = searcher.find_structured(document)
    assert len(matches) == 1
    assert matches[0].path == "$.user.name"
    assert matches[0].node_text == '"Alice"'
    assert matches[0].match_kind == StructuredMatchKind.PATH

    (tmp_path / "z.json").write_text(document, encoding="utf-8")
    (tmp_path / "a.json").write_text(document, encoding="utf-8")
    file_results = searcher.find_structured_path(str(tmp_path))
    assert [result.path.rsplit("/", 1)[-1] for result in file_results] == [
        "a.json",
        "z.json",
    ]
    assert file_results[0].matches[0].path == "$.user.name"

    malformed = '{"user":'
    for search in (searcher.find, searcher.find_first, searcher.contains, searcher.count):
        with pytest.raises(SearchError, match="not valid JSON"):
            search(malformed)


def values_at(mode: StructuredMode, document: str, paths: list[str]) -> dict[str, object]:
    """Searches `document` for `paths` and returns each match's value by path."""
    searcher = Searcher(paths, SearchConfig(structured_mode=mode))
    return {match.path: match.value() for match in searcher.find_structured(document)}


def test_yaml_values_keep_nulls_and_indentation() -> None:
    document = "p:\n  a: |2\n      x\n     y\n  b:\n    c:\n    d: \"\"\n  e: !!str |1\n    z\n"

    values = values_at(StructuredMode.YAML, document, ["$.p.a", "$.p.b", "$.p.e"])

    assert values == {"$.p.a": "  x\n y\n", "$.p.b": {"c": None, "d": ""}, "$.p.e": " z\n"}


def test_structured_values_read_json_in_document_order() -> None:
    document = '{"z": {"b": [true, null, 2.5, "e\\u0041"], "a": 18446744073709551615}}'

    values = values_at(StructuredMode.JSON, document, ["$.z", "$.z.b[3]"])

    assert values == {
        "$.z": {"b": [True, None, 2.5, "eA"], "a": 18446744073709551615},
        "$.z.b[3]": "eA",
    }
    keys = values["$.z"]
    assert isinstance(keys, dict)
    assert list(keys) == ["b", "a"]


def test_structured_values_read_yaml_as_predicates_do() -> None:
    document = (
        "spec:\n"
        "  mode: 0755\n"
        "  python: 3.10\n"
        "  enabled: yes\n"
        "  timeout: 1:30\n"
        "  owner: ~\n"
        "  quoted: '0755'\n"
        "  items:\n"
        "    - ключ: a\n"
        "      nested:\n"
        "        deep: 1\n"
        "  script: |\n"
        "    echo hi\n"
    )

    values = values_at(
        StructuredMode.YAML, document, ["$.spec.items[0]", "$.spec.script", "$.spec"]
    )
    predicate = Searcher(["$.mode > 700"], SearchConfig(structured_mode=StructuredMode.YAML))

    assert values["$.spec.items[0]"] == {"ключ": "a", "nested": {"deep": 1}}
    assert values["$.spec.script"] == "echo hi\n"
    spec = values["$.spec"]
    assert isinstance(spec, dict)
    assert {key: spec[key] for key in ["mode", "python", "enabled", "timeout", "owner"]} == {
        "mode": 755,
        "python": 3.1,
        "enabled": True,
        "timeout": 90,
        "owner": None,
    }
    assert spec["quoted"] == "0755"
    assert [match.value() for match in predicate.find_structured(document)] == [755]


def test_structured_values_read_toml_tables_and_datetimes() -> None:
    document = (
        'when = 1979-05-27T07:32:00-07:00\n'
        "day = 2024-05-01\n"
        "clock = 07:32:00.123456789\n"
        'features = ["full"]\n'
        "a.b.c = 1\n"
        "a.d = 2\n"
        "\n"
        "[server]\n"
        'host = "h"\n'
        "\n"
        "[other]\n"
        "k = 1\n"
        "\n"
        "[server.tls]\n"
        "on = true\n"
        "\n"
        "[[jobs]]\n"
        'name = "one"\n'
        "\n"
        "[[jobs]]\n"
        'name = "two"\n'
        "[jobs.step]\n"
        'run = "x"\n'
    )

    values = values_at(
        StructuredMode.TOML,
        document,
        ["$.when", "$.day", "$.clock", "$.features", "$.a.b", "$.server", "$.jobs", "$.jobs[1]"],
    )

    assert values == {
        "$.when": datetime(1979, 5, 27, 7, 32, tzinfo=timezone(timedelta(hours=-7))),
        "$.day": date(2024, 5, 1),
        "$.clock": time(7, 32, 0, 123456),
        "$.features": ["full"],
        "$.a.b": {"c": 1},
        "$.server": {"host": "h", "tls": {"on": True}},
        "$.jobs": [{"name": "one"}, {"name": "two", "step": {"run": "x"}}],
        "$.jobs[1]": {"name": "two", "step": {"run": "x"}},
    }


def test_structured_values_of_file_matches_keep_their_indentation(tmp_path: Path) -> None:
    (tmp_path / "deploy.yaml").write_text(
        "spec:\n  replicas: 2\n  template:\n    image: web:1.4\n", encoding="utf-8"
    )
    searcher = Searcher(["$.spec"], SearchConfig(structured_mode=StructuredMode.YAML))

    (result,) = searcher.find_structured_path(tmp_path)

    assert [match.value() for match in result.matches] == [
        {"replicas": 2, "template": {"image": "web:1.4"}}
    ]


def test_structured_values_are_whole_after_a_byte_order_mark() -> None:
    searcher = Searcher("$[0]", SearchConfig(structured_mode="yaml"))

    matches = searcher.find_structured("\ufeff- a: 1\n  b: 2\n- c: 3\n")

    assert [match.value() for match in matches] == [{"a": 1, "b": 2}]


def test_structured_values_read_yaml_aliases_from_their_document() -> None:
    document = "base: &base\n  retries: 3\njob:\n  <<: *base\n  name: build\n"
    searcher = Searcher(["$.job"], SearchConfig(structured_mode=StructuredMode.YAML))

    (match,) = searcher.find_structured(document)

    assert match.value() == {"retries": 3, "name": "build"}
    assert searcher.find_structured_values(document) == [match.value()]


def test_yaml_alias_values_use_the_searched_document() -> None:
    document = (
        "x-env: &env {A: '1'}\n"
        "services:\n"
        "  web:\n"
        "    image: postgres\n"
        "    environment: *env\n"
        "  api:\n"
        "    <<: *env\n"
        "    image: redis\n"
    )
    searcher = Searcher("$.services.*", SearchConfig(structured_mode="yaml"))
    expected = [
        {"image": "postgres", "environment": {"A": "1"}},
        {"A": "1", "image": "redis"},
    ]

    assert searcher.find_structured_values(document) == expected
    assert [match.value() for match in searcher.find_structured(document)] == expected


@pytest.mark.parametrize(
    ("document", "path", "expected"),
    [
        (
            "base: &base [1, 2]\nroot:\n  copy: *base\n",
            "$.root",
            {"copy": [1, 2]},
        ),
        (
            "base: &base [1, 2]\nnested: &nested [*base]\nroot:\n  copy: *nested\n",
            "$.root",
            {"copy": [[1, 2]]},
        ),
        (
            "a: &a {x: 1}\nb: &b {y: 2}\nc:\n  <<: [*a, *b]\n  z: 3\n",
            "$.c",
            {"x": 1, "y": 2, "z": 3},
        ),
    ],
)
def test_yaml_alias_values_cover_sequences_nested_aliases_and_merge_lists(
    document: str, path: str, expected: object
) -> None:
    searcher = Searcher(path, SearchConfig(structured_mode="yaml"))

    assert searcher.find_structured_values(document) == [expected]
    assert [match.value() for match in searcher.find_structured(document)] == [expected]


@pytest.mark.parametrize(
    ("document", "path", "expected"),
    [
        ("a: &x 5\nb: *x\n", "$.b", 5),
        ("a: &x [1]\nb: *x\n", "$.b", [1]),
        ("a: &x {k: 1}\nb: *x\n", "$.b", {"k": 1}),
        ("a: &x [1]\nr:\n  - *x\n", "$.r[0]", [1]),
        ("a: &x {k: 1}\nr:\n  <<: *x\n", "$.r.k", 1),
        ("a: &x 1\nb: *x\nc: &x 2\nd: *x\n", "$.d", 2),
        (
            "? [complex]\n: ignored\na: &a {x: 1}\nb: &b {y: *a}\nroot: [*b]\n",
            "$.root[0]",
            {"y": {"x": 1}},
        ),
    ],
)
def test_yaml_alias_match_values_follow_alias_occurrences(
    document: str, path: str, expected: object
) -> None:
    searcher = Searcher(path, SearchConfig(structured_mode="yaml"))

    assert searcher.find_structured_values(document) == [expected]
    assert [match.value() for match in searcher.find_structured(document)] == [expected]


def test_yaml_alias_match_value_in_second_document() -> None:
    document = "---\na: &x 1\n---\na: &x 2\nb: *x\n"
    searcher = Searcher("$[1].b", SearchConfig(structured_mode="yaml"))

    assert searcher.find_structured_values(document) == [2]
    assert [match.value() for match in searcher.find_structured(document)] == [2]


def test_yaml_deep_flow_nesting_is_rejected_in_loads_and_search() -> None:
    document = "[" * 1001 + "]" * 1001

    with pytest.raises(SearchError, match="nested too deeply"):
        loads(document, "yaml")
    with pytest.raises(SearchError, match="nested too deeply"):
        Searcher("$", SearchConfig(structured_mode="yaml")).find_structured(document)


def test_yaml_deep_block_nesting_is_rejected_in_loads_and_search() -> None:
    document = "\n".join("  " * level + "a:" for level in range(1001))

    with pytest.raises(SearchError, match="nested too deeply"):
        loads(document, "yaml")
    with pytest.raises(SearchError, match="nested too deeply"):
        Searcher("$.a", SearchConfig(structured_mode="yaml")).find_structured(document)


def test_yaml_deep_compact_block_nesting_is_rejected_in_loads_and_search() -> None:
    document = "- " * 1001 + "x"

    with pytest.raises(SearchError, match="nested too deeply"):
        loads(document, "yaml")
    with pytest.raises(SearchError, match="nested too deeply"):
        Searcher("$", SearchConfig(structured_mode="yaml")).find_structured(document)


def test_yaml_alias_match_pickles_with_its_document() -> None:
    document = "base: &base {x: 1}\nroot:\n  copy: *base\n"
    searcher = Searcher("$.root", SearchConfig(structured_mode="yaml"))
    (match,) = searcher.find_structured(document)

    restored = pickle.loads(pickle.dumps(match))

    assert restored.value() == match.value() == {"copy": {"x": 1}}


def test_yaml_alias_values_in_multiple_documents() -> None:
    document = (
        "---\na: &a {x: 1}\nservices:\n  web:\n    environment: *a\n"
        "---\na: &a {y: 2}\nservices:\n  web:\n    environment: *a\n"
    )
    searcher = Searcher(
        ["$[0].services.web", "$[1].services.web"],
        SearchConfig(structured_mode="yaml"),
    )
    expected = [{"environment": {"x": 1}}, {"environment": {"y": 2}}]

    assert searcher.find_structured_values(document) == expected
    assert [match.value() for match in searcher.find_structured(document)] == expected


@pytest.mark.parametrize("api", ["loads", "values"])
def test_yaml_undefined_alias_still_raises(api: str) -> None:
    document = "a: *missing\n"
    with pytest.raises(ValueError, match="undefined alias"):
        if api == "loads":
            loads(document, "yaml")
        else:
            Searcher("$.a", SearchConfig(structured_mode="yaml")).find_structured_values(document)


@pytest.mark.parametrize(
    ("document", "path", "expected"),
    [
        # Dotted keys name a table from the table holding it, which can repeat its keys.
        ("[a.x]\na.k = 1\na.x.a.z = 2\n", "$.a.x.a", {"k": 1, "x": {"a": {"z": 2}}}),
        ("[a]\na.k = 1\n", "$.a.a", {"k": 1}),
        ("a.a.k = 1\n", "$.a.a", {"k": 1}),
        # Text starting its line with `[` is a header or an array element.
        ('x = [ # c\n[["x"]]\n]\n', "$.x[0]", [["x"]]),
        ('x = [\n  ["x"],\n]\n', "$.x[0]", ["x"]),
        ("[[x]]\n", "$.x[0]", {}),
        ('["x"]\n', "$.x", {}),
        ("t = { a.b = 1, c = [\n  [2],\n] }\n", "$.t.a", {"b": 1}),
    ],
)
def test_structured_values_read_toml_text_that_reads_two_ways_by_its_path(
    document: str, path: str, expected: object
) -> None:
    assert values_at(StructuredMode.TOML, document, [path]) == {path: expected}


def test_toml_values_validate_the_whole_document_and_honor_the_limit() -> None:
    document = "[[items]]\nn = 1\n[[items]]\nn = 2\n[[items]]\nn = 3\n"
    searcher = Searcher(
        "$.items[*].n", SearchConfig(structured_mode="toml", max_matches=2)
    )
    assert searcher.find_structured_values(document) == [1, 2]

    for invalid in ["a = 1\na = 2\n", "[a]\nx = 1\n[a]\ny = 2\n", "a = 1\nb = @\n"]:
        with pytest.raises(SearchError):
            Searcher("$.missing", SearchConfig(structured_mode="toml")).find_structured_values(
                invalid
            )


def test_structured_values_refuse_what_python_cannot_hold() -> None:
    laughs = "root:\n  a: &a [x,x,x,x,x,x,x,x,x]\n" + "".join(
        f"  {name}: &{name} [{', '.join([f'*{previous}'] * 9)}]\n"
        for previous, name in zip("abcdefgh", "bcdefghi")
    )
    (expansion,) = Searcher(
        ["$.root"], SearchConfig(structured_mode=StructuredMode.YAML)
    ).find_structured(laughs)
    times = Searcher(
        ["$.a", "$.b"], SearchConfig(structured_mode=StructuredMode.TOML)
    ).find_structured("a = 0000-01-01\nb = 1990-12-31T23:59:60Z\n")

    with pytest.raises(ValueError, match="too many"):
        expansion.value()
    for match in times:
        with pytest.raises(ValueError):
            match.value()


def run_with_small_stack(work: Callable[[], object]) -> object:
    """Runs `work` on a thread with a 64 KiB stack and returns its result."""
    results: list[object] = []
    previous = threading.stack_size(64 * 1024)
    try:
        thread = threading.Thread(target=lambda: results.append(work()))
        thread.start()
        thread.join()
    finally:
        threading.stack_size(previous)
    return results[0]


@pytest.mark.parametrize(
    ("mode", "document", "pattern"),
    [
        (
            StructuredMode.YAML,
            "".join("  " * level + "a:\n" for level in range(510)) + " " * 1020 + "b: 1\n",
            "$",
        ),
        (StructuredMode.YAML, "a: " + "[" * 510 + "]" * 510 + "\n", "$.a"),
        (StructuredMode.TOML, "a = " + "{b = " * 255 + "1" + "}" * 255 + "\n", "$.a"),
        (StructuredMode.TOML, ".".join(["a"] * 3000) + " = 1\n", "$.a"),
        (StructuredMode.JSON, '{"a": ' + "[" * 126 + "]" * 126 + "}", "$.a"),
    ],
)
def test_deep_documents_search_and_read_on_small_thread_stacks(
    mode: StructuredMode, document: str, pattern: str
) -> None:
    # The second pattern takes the parser instead of the byte scanner.
    searcher = Searcher([pattern, "never"], SearchConfig(structured_mode=mode))

    def search_and_read() -> object:
        (match,) = searcher.find_structured(document)
        return match.value()

    assert run_with_small_stack(search_and_read) is not None


def test_find_path_respects_gitignore_by_default(tmp_path: Path) -> None:
    (tmp_path / ".gitignore").write_text("ignored.txt\n", encoding="utf-8")
    (tmp_path / "visible.txt").write_text("needle here", encoding="utf-8")
    (tmp_path / "ignored.txt").write_text("needle hidden", encoding="utf-8")

    searcher = Searcher(["needle"])
    results = searcher.find_path(str(tmp_path))

    assert [result.path.rsplit("/", 1)[-1] for result in results] == ["visible.txt"]
    assert isinstance(results[0].matches, tuple)
    assert [(match.start, match.end) for match in results[0].matches] == [(0, 6)]


def test_find_path_can_ignore_gitignore_rules(tmp_path: Path) -> None:
    (tmp_path / ".gitignore").write_text("ignored.txt\n", encoding="utf-8")
    (tmp_path / "visible.txt").write_text("needle here", encoding="utf-8")
    (tmp_path / "ignored.txt").write_text("needle hidden", encoding="utf-8")

    config = SearchConfig(ignore_gitignore=True)
    searcher = Searcher(["needle"], config)
    results = searcher.find_path(str(tmp_path))

    assert sorted(result.path.rsplit("/", 1)[-1] for result in results) == [
        "ignored.txt",
        "visible.txt",
    ]


def test_find_path_passes_over_files_that_are_not_utf8(tmp_path: Path) -> None:
    (tmp_path / "notes.txt").write_text("needle here", encoding="utf-8")
    (tmp_path / "image.bin").write_bytes(b"needle \xff\xfe")
    searcher = Searcher(["needle"])

    results = searcher.find_path(tmp_path)

    assert [Path(result.path).name for result in results] == ["notes.txt"]


def test_find_path_rejects_a_named_file_that_is_not_utf8(tmp_path: Path) -> None:
    (tmp_path / "image.bin").write_bytes(b"needle \xff\xfe")
    searcher = Searcher(["needle"])

    with pytest.raises(SearchError):
        searcher.find_path(tmp_path / "image.bin")


def test_search_error_is_named_for_the_package_and_survives_pickling() -> None:
    with pytest.raises(SearchError) as raised:
        Searcher([])

    assert SearchError.__module__ == "byteseek"
    assert Searcher.__module__ == "byteseek"
    assert Match.__module__ == "byteseek"
    restored = pickle.loads(pickle.dumps(raised.value))
    assert type(restored) is SearchError
    assert str(restored) == str(raised.value)


def test_paths_may_be_path_objects_and_structured_fields_are_shared(tmp_path: Path) -> None:
    (tmp_path / "data.json").write_text('{"name": "alice"}', encoding="utf-8")
    (tmp_path / "notes.txt").write_text("alice was here\n", encoding="utf-8")

    by_path = Searcher(["alice"]).find_path(tmp_path)
    by_text = Searcher(["alice"]).find_path(str(tmp_path))
    config = SearchConfig(structured_mode=StructuredMode.JSON)
    structured = Searcher(["$.name"], config).find_structured_path(tmp_path / "data.json")

    assert sorted(result.path for result in by_path) == sorted(result.path for result in by_text)
    assert len(by_path) == 2
    assert [result.path for result in structured] == [str(tmp_path / "data.json")]
    matched = structured[0].matches[0]
    assert (matched.path, matched.node_text) == ("$.name", '"alice"')
    # Fields are built once, so reading one twice gives the same object.
    assert matched.node_text is matched.node_text
    assert repr(matched).startswith("StructuredMatch(start=9, end=16, pattern_index=0")



def test_results_compare_and_hash_by_their_fields(tmp_path: Path) -> None:
    searcher = Searcher(["error"])
    (tmp_path / "log.txt").write_text("an error\n", encoding="utf-8")
    (tmp_path / "data").mkdir()
    (tmp_path / "data" / "a.json").write_text('{"a": 1}', encoding="utf-8")
    structured = Searcher(["$.a"], SearchConfig(structured_mode="json"))

    for search in (
        lambda: searcher.find("an error"),
        lambda: searcher.find_lines("an error"),
        lambda: searcher.find_path(tmp_path),
        lambda: structured.find_structured('{"a": 1}'),
        lambda: structured.find_structured_path(tmp_path / "data"),
    ):
        first, again = search(), search()
        assert first == again
        assert {hash(result) for result in first} == {hash(result) for result in again}
    assert searcher.find("an error") != Searcher(["an"]).find("an error")
    assert searcher.find("an error")[0] != (3, 8, 0)  # type: ignore[comparison-overlap]


def test_results_support_match_statements() -> None:
    match Searcher(["error"]).find_first("an error"):
        case Match(start, end, pattern_index):
            assert (start, end, pattern_index) == (3, 8, 0)
        case _:
            pytest.fail("Match did not destructure")

    structured = Searcher(["$.a"], SearchConfig(structured_mode="json"))
    match structured.find_structured('{"a": 1}'):
        case [StructuredMatch(path="$.a", match_kind=StructuredMatchKind.PATH) as found]:
            assert found.value() == 1
        case _:
            pytest.fail("StructuredMatch did not destructure")


def test_missing_paths_raise_file_not_found(tmp_path: Path) -> None:
    missing = tmp_path / "missing"
    structured = Searcher(["$.a"], SearchConfig(structured_mode=StructuredMode.JSON))

    with pytest.raises(FileNotFoundError) as raised:
        Searcher(["x"]).find_path(missing)
    assert raised.value.filename == str(missing)
    with pytest.raises(FileNotFoundError):
        structured.find_structured_path(missing)


def test_search_error_is_a_value_error() -> None:
    assert issubclass(SearchError, ValueError)


def test_public_methods_have_docstrings() -> None:
    for owner in (Searcher, SearchConfig, Match, StructuredMatch):
        assert owner.__doc__
    for method in ("find", "find_first", "contains", "count", "find_lines", "find_path",
                   "find_structured", "find_structured_values", "find_structured_path",
                   "patterns", "config"):
        assert getattr(Searcher, method).__doc__, method


def test_results_survive_pickling(tmp_path: Path) -> None:
    (tmp_path / "a.toml").write_text('[a]\nb = 1\n[a.c]\nd = "x"\n', encoding="utf-8")
    yaml = "list:\n  - a: 1\n    b: [2,\n      3]\n"
    searcher = Searcher(["x", "b"])
    toml = Searcher(["$.a", "$.a.b"], SearchConfig(structured_mode="toml"))
    results: list[Any] = [
        *searcher.find("a b x"),
        *searcher.find_lines("one b\r\nand x\n"),
        *searcher.find_path(tmp_path),
        *Searcher("$.list[0]", SearchConfig(structured_mode="yaml")).find_structured(yaml),
        *toml.find_structured("[a]\nb = 1\n"),
        *toml.find_structured_path(tmp_path),
    ]

    restored = pickle.loads(pickle.dumps(results))

    assert restored == results
    assert [type(result) for result in restored] == [type(result) for result in results]
    for before, after in zip(results, restored, strict=True):
        if isinstance(before, StructuredMatch):
            assert after.value() == before.value()
        if isinstance(before, StructuredFileMatchResult):
            values = [match.value() for match in before.matches]
            assert values == [{"b": 1, "c": {"d": "x"}}, 1]
            assert [match.value() for match in after.matches] == values
    assert copy.deepcopy(results) == results


def test_searchers_compare_and_hash_by_patterns_and_options() -> None:
    searcher = Searcher(["a", "b"], SearchConfig(whole_word=True))

    assert pickle.loads(pickle.dumps(searcher)) == searcher
    assert len({searcher, Searcher(("a", "b"), SearchConfig(whole_word=True))}) == 1
    assert searcher != Searcher(["a", "b"])
    assert searcher != Searcher(["b", "a"], SearchConfig(whole_word=True))
    assert searcher != "a"  # type: ignore[comparison-overlap]


def test_regex_patterns_match_within_lines() -> None:
    searcher = Searcher([r"^\w+ = \d+$", "o"], SearchConfig(regex=True))

    lines = searcher.find_lines("x = 1\nfoo\ny = z\n")

    assert [(line.line, len(line.matches)) for line in lines] == [("x = 1", 1), ("foo", 2)]
    with pytest.raises(SearchError, match="a[(]"):
        Searcher("a(", SearchConfig(regex=True))
    with pytest.raises(SearchError):
        Searcher("a", SearchConfig(regex=True, overlapping=True))


def test_directory_searches_skip_hidden_and_binary_files(tmp_path: Path) -> None:
    (tmp_path / ".git").mkdir()
    (tmp_path / ".git" / "config").write_text("needle\n", encoding="utf-8")
    (tmp_path / ".env").write_text("needle\n", encoding="utf-8")
    (tmp_path / "data.bin").write_bytes(b"needle\x00")
    (tmp_path / "seen.txt").write_text("needle\n", encoding="utf-8")

    def names(config: SearchConfig) -> set[str]:
        return {Path(result.path).name for result in Searcher("needle", config).find_path(tmp_path)}

    assert names(SearchConfig()) == {"seen.txt"}
    assert names(SearchConfig(hidden=True)) == {"seen.txt", ".env", "config"}
    assert len(Searcher("needle").find_path(tmp_path / ".env")) == 1


def test_structured_directory_searches_parse_files_of_their_format(tmp_path: Path) -> None:
    (tmp_path / "a.JSON").write_text('{"a": 1}', encoding="utf-8")
    (tmp_path / "b.jsonl").write_text('{"a": 2}\n{"a": 3}\n', encoding="utf-8")
    (tmp_path / "README.md").write_text("# not JSON\n", encoding="utf-8")
    (tmp_path / "data").write_text('{"a": 4}', encoding="utf-8")
    searcher = Searcher("$.a", SearchConfig(structured_mode="json", path_order="path"))

    results = searcher.find_structured_path(tmp_path)

    assert [[match.value() for match in result.matches] for result in results] == [[1], [2, 3]]
    assert len(searcher.find_structured_path(tmp_path / "data")) == 1
    (tmp_path / "cut.json").write_text('{"a":', encoding="utf-8")
    with pytest.raises(SearchError, match=r"not valid JSON: .*, in .*cut\.json"):
        searcher.find_structured_path(tmp_path)


def test_structured_line_searches_find_every_line_and_reject_bad_input() -> None:
    searcher = Searcher(["failed", "$.latency > 1000"], SearchConfig(structured_mode="json"))

    lines = searcher.find_lines('{\n  "status": "failed",\n  "latency": 3011\n}')

    assert [line.line_number for line in lines] == [2, 3]
    for search in (searcher.find_lines, searcher.find, searcher.count, searcher.contains):
        with pytest.raises(SearchError, match="not valid JSON"):
            search("{oops")


def input_variants(document: str) -> list[object]:
    raw = document.encode("utf-8")
    return [document, raw, bytearray(raw), memoryview(raw)]


@pytest.mark.parametrize(
    ("mode", "document", "expected"),
    [
        ("json", '{"a": 1, "b": [true, null]}', {"a": 1, "b": [True, None]}),
        ("yaml", "a: 1\nb: [true, null]\n", {"a": 1, "b": [True, None]}),
        ("toml", "a = 1\nb = [true]\n", {"a": 1, "b": [True]}),
    ],
)
def test_loads_accepts_every_text_input_type(
    mode: str, document: str, expected: object
) -> None:
    for value in input_variants(document):
        assert loads(value, mode) == expected
        assert loads(data=value, mode=mode) == expected


@pytest.mark.parametrize(
    ("mode", "document"),
    [
        ("json", '{"a": [1, 2]}'),
        ("yaml", "a: [1, 2]\n"),
        ("toml", "a = [1, 2]\n"),
    ],
)
def test_loads_equals_root_match_value(mode: str, document: str) -> None:
    searcher = Searcher("$", SearchConfig(structured_mode=mode))
    (match,) = searcher.find_structured(document)

    assert loads(document, mode) == match.value()


def test_json_floats_match_python_json_bit_for_bit() -> None:
    rng = random.Random(1)
    values = [
        43.474709000000132,
        0.1,
        5e-324,
        1.7976931348623157e308,
        -0.0,
        123456789.12345678,
    ] + [rng.uniform(-180, 180) for _ in range(1000)]
    document = json.dumps(values)
    expected = json.loads(document)
    (match,) = Searcher("$", SearchConfig(structured_mode="json")).find_structured(document)

    for actual in (loads(document, "json"), match.value()):
        assert [struct.pack("<d", value) for value in actual] == [
            struct.pack("<d", value) for value in expected
        ]


@pytest.mark.parametrize(
    ("mode", "document", "expected"),
    [
        (
            "json",
            '{"text": "café 中", "escaped": "\\u0041\\n"}',
            {"text": "café 中", "escaped": "A\n"},
        ),
        (
            "yaml",
            'text: "café 中"\nescaped: "\\u0041\\n"\n',
            {"text": "café 中", "escaped": "A\n"},
        ),
        (
            "toml",
            'text = "café 中"\nescaped = "\\u0041\\n"\n',
            {"text": "café 中", "escaped": "A\n"},
        ),
    ],
)
def test_loads_reads_non_ascii_text_and_escapes(
    mode: str, document: str, expected: object
) -> None:
    assert loads(document, mode) == expected


def test_loads_empty_documents() -> None:
    assert loads("", "yaml") is None
    assert loads("", "toml") == {}
    with pytest.raises(SearchError, match=r"line \d+ column \d+"):
        loads("", "json")


@pytest.mark.parametrize(
    ("mode", "document"),
    [
        ("json", ""),
        ("json", "NaN"),
        ("json", "Infinity"),
        ("json", '{"a": 1,}'),
        ("json", "1 2"),
        ("yaml", "a: [\n"),
        ("yaml", "\x00"),
        ("toml", "a = [\n"),
    ],
)
def test_loads_invalid_documents_have_locations(mode: str, document: str) -> None:
    with pytest.raises(SearchError, match=r"line \d+ column \d+"):
        loads(document, mode)


@pytest.mark.parametrize(
    ("mode", "document", "column"),
    [
        ("json", '{"é": 1} x', 11),
        ("yaml", 'a: "é" "x"\n', 8),
        ("toml", '"é" = @\n', 8),
    ],
)
def test_loads_error_column_matches_find_structured_after_non_ascii(
    mode: str, document: str, column: int
) -> None:
    searcher = Searcher("$", SearchConfig(structured_mode=mode))
    with pytest.raises(SearchError) as found:
        searcher.find_structured(document)
    with pytest.raises(SearchError) as loaded:
        loads(document, mode)

    location = f"line 1 column {column}"
    assert location in str(found.value)
    assert location in str(loaded.value)


def test_loads_json_is_one_strict_value_with_last_duplicate_key() -> None:
    assert loads('{"a": 1, "a": 2}', "json") == {"a": 2}


def test_loads_rejects_multiple_yaml_documents() -> None:
    with pytest.raises(SearchError, match="multiple YAML documents"):
        loads("a: 1\n---\nb: 2\n", "yaml")


@pytest.mark.parametrize("value", [b"\xff", bytearray(b"\xff"), memoryview(b"\xff")])
def test_loads_rejects_invalid_utf8(value: object) -> None:
    with pytest.raises(SearchError, match="byte offset 0"):
        loads(value, "json")


@pytest.mark.parametrize("value", [1, None, object()])
def test_structured_text_rejects_wrong_types(value: object) -> None:
    with pytest.raises(TypeError, match="str, bytes, bytearray, or memoryview"):
        loads(value, "json")
    with pytest.raises(TypeError, match="str, bytes, bytearray, or memoryview"):
        Searcher("$", SearchConfig(structured_mode="json")).find_structured(value)


def test_loads_honors_explicit_yaml_strings() -> None:
    assert loads("a: !!str 1\n", "yaml") == {"a": "1"}
    assert loads("- !!str\n", "yaml") == [""]
    assert loads("? ''\n: x\na: 1\n", "yaml") == {"": "x", "a": 1}
    assert loads("? ''\n: type: array\ndefault: 100\n", "yaml") == {
        "": {"type": "array"},
        "default": 100,
    }


@pytest.mark.parametrize(
    "document",
    ["a: &x !!str 1\n", "a: !!str &x 1\n", "a: !!str 1\n"],
)
def test_explicit_yaml_string_tag_with_anchor_order(document: str) -> None:
    for source in (document, f"%YAML 1.2\n---\n{document}"):
        searcher = Searcher("$.a", SearchConfig(structured_mode="yaml"))
        (match,) = searcher.find_structured(source)

        assert loads(source, "yaml") == {"a": "1"}
        assert match.value() == "1"


@pytest.mark.parametrize(
    ("mode", "document", "expected"),
    [
        ("json", '{"a": 1}', {"a": 1}),
        ("yaml", "a: 1\n", {"a": 1}),
        ("toml", "a = 1\n", {"a": 1}),
    ],
)
def test_loads_ignores_a_leading_byte_order_mark(
    mode: str, document: str, expected: object
) -> None:
    assert loads("\ufeff" + document, mode) == expected


@pytest.mark.parametrize("document", ["\ufeff\ufeff", "\ufeff\ufeffa = 1\n"])
def test_loads_rejects_repeated_toml_byte_order_marks(document: str) -> None:
    with pytest.raises(SearchError, match="repeated byte order mark"):
        loads(document, "toml")


def test_find_structured_values_equals_match_values_for_all_pattern_kinds() -> None:
    cases = [
        (
            "json",
            '{"a":{"b":[1,2,{"b":3}]},"text":"hello"}',
        ),
        (
            "yaml",
            "a:\n  b:\n    - 1\n    - 2\n    - b: 3\ntext: hello\n",
        ),
        (
            "toml",
            '[a]\nb = [1, 2]\ntext = "hello"\n[[a.items]]\nb = 3\n',
        ),
    ]
    patterns = [
        "$",
        "$.a.b[*]",
        "$..b",
        "$.a.b[1] = 2",
        "$.a.b[0] > 0",
        "hello",
    ]
    for mode, document in cases:
        for pattern in patterns:
            searcher = Searcher(pattern, SearchConfig(structured_mode=mode))
            expected = [match.value() for match in searcher.find_structured(document)]
            for value in input_variants(document):
                assert searcher.find_structured_values(value) == expected, (
                    mode,
                    pattern,
                    type(value),
                )


def structured_object_values(
    mode: str, pattern: str | list[str], document: str, **config: Any
) -> list[Any]:
    searcher = Searcher(pattern, SearchConfig(structured_mode=mode, **config))
    return searcher.find_structured_values(document, objects=True)


def object_values(
    pattern: str | list[str], document: str, **config: Any
) -> list[Any]:
    return structured_object_values("json", pattern, document, **config)


def test_json_predicate_objects_match_probe_cases() -> None:
    document = json.dumps([
        {"a": 1, "b": {"c": 5}},
        {"a": 2, "b": {"c": 9}},
        {"a": 3, "né": 7, "x y": 1},
    ])
    first = {"a": 1, "b": {"c": 5}}
    second = {"a": 2, "b": {"c": 9}}
    third = {"a": 3, "né": 7, "x y": 1}
    cases = [
        ("$.a > 1", document, [second, third]),
        ("$.a > 1 AND $.b.c > 5", document, [second]),
        ("$.b.c > 5", document, [second]),
        (["$.a > 1", "$.b.c > 5"], document, [second, third]),
        ("$.a > 1", document.replace('"a"', '"\\u0061"'), [second, third]),
        ("$.né > 1", document, [third]),
        ("$.a > 1", "", []),
        ("$.a > 1", '{"a": 2}', [{"a": 2}]),
        ("$.a > 1", '{"a": [1, 2, 3]}', []),
        ("$.a = \"x\"", '[{"a":"x"},{"a":"\\u0078"}]', [{"a": "x"}, {"a": "x"}]),
    ]
    for pattern, source, expected in cases:
        assert object_values(pattern, source) == expected

    for repeated in ('{"a": 2, "a": 0}', '{"k": {"a": 5}, "k": {"a": 0}}'):
        with pytest.raises(SearchError):
            object_values("$.a > 1", repeated)

    assert object_values("$.a > 0", document, max_matches=1) == [first]
    assert object_values("$.a > 0", document, max_matches=0) == []
    assert object_values(
        ["$.a > 1", "$.b.c > 5"], '[{"a":2,"b":{"c":9}},{"a":3}]', max_matches=1
    ) == [{"a": 2, "b": {"c": 9}}]
    assert object_values(
        "$.a > 0", '{"a":1}\n{"a":2}\n{"a":3}\n', max_matches=2
    ) == [{"a": 1}, {"a": 2}]
    assert object_values("$.a > 0", '{"outer":{"a":1,"inner":{"a":2}}}') == [
        {"a": 1, "inner": {"a": 2}},
        {"a": 2},
    ]
    assert object_values(
        ["$.a > 1", "$.b.c > 5"], '{"a":2,"b":{"c":9}}'
    ) == [{"a": 2, "b": {"c": 9}}]


@pytest.mark.parametrize(
    ("pattern", "index"),
    [("$[*].a", 0), (["$.a > 1", "$[*].b"], 1), ("5", 0), ("$[0].a=1", 0)],
)
def test_json_predicate_objects_require_comparisons(pattern: str | list[str], index: int) -> None:
    with pytest.raises(SearchError) as error:
        object_values(pattern, "not JSON")
    assert str(error.value) == (
        "objects=True returns the objects that comparisons hold in, "
        f"but pattern {index} isn't a comparison"
    )


def test_json_predicate_objects_reject_strict_predicate_errors() -> None:
    searcher = Searcher(
        "$.a > 1",
        SearchConfig(
            structured_mode="json",
            structured_predicate_handling=StructuredPredicateHandling.ERROR,
        ),
    )
    with pytest.raises(SearchError, match="structured predicate ERROR handling"):
        searcher.find_structured_values('{"a": 2}', objects=True)


@pytest.mark.parametrize("document", ["[{\"a\":1}", "[{\"a\":1}] x"])
def test_json_predicate_objects_report_invalid_json_like_ordinary_search(document: str) -> None:
    pattern = "$.a > 0"
    with pytest.raises(SearchError) as object_error:
        object_values(pattern, document)
    with pytest.raises(SearchError) as ordinary_error:
        Searcher(pattern, SearchConfig(structured_mode="json")).find_structured_values(document)
    assert str(object_error.value) == str(ordinary_error.value)


def test_json_predicate_objects_reject_malformed_returned_object() -> None:
    document = json.dumps([
        {"a": 1, "b": {"c": 5}},
        {"a": 2, "b": {"c": 9}},
        {"a": 3, "né": 7, "x y": 1},
    ]).replace('"b"', "b")
    with pytest.raises(SearchError, match="not valid JSON"):
        object_values("$.a > 1", document)


def test_json_predicate_objects_json_lines_broken_line_matches_ordinary_error() -> None:
    document = '{"a":1}\n{"a":2}\n{"a":'
    pattern = "$.a > 0"
    with pytest.raises(SearchError) as object_error:
        object_values(pattern, document)
    with pytest.raises(SearchError) as ordinary_error:
        Searcher(pattern, SearchConfig(structured_mode="json")).find_structured_values(document)
    assert str(object_error.value) == str(ordinary_error.value)


def test_json_predicate_objects_parallel_json_lines_order_limit_and_error() -> None:
    rows = [{"a": index, "pad": "x" * 64} for index in range(2_500)]
    document = "\n".join(json.dumps(row, separators=(",", ":")) for row in rows) + "\n"
    pattern = "$.a >= 0"

    assert object_values(pattern, document) == rows
    assert object_values(pattern, document, max_matches=17) == rows[:17]

    with pytest.raises(SearchError) as object_error:
        object_values(pattern, document + '{"a":')
    with pytest.raises(SearchError) as ordinary_error:
        Searcher(pattern, SearchConfig(structured_mode="json")).find_structured_values(
            document + '{"a":'
        )
    assert str(object_error.value) == str(ordinary_error.value)


def test_yaml_predicate_objects_match_csafe_loader() -> None:
    document = """root:
  a: 1
  inner:
    a: 2
items:
  - a: 3
    b:
      c: 9
  - a: 4
    b:
      c: 1
"""
    loaded = yaml.load(document, Loader=yaml.CSafeLoader)
    objects = [loaded["root"], loaded["root"]["inner"], *loaded["items"]]

    assert structured_object_values("yaml", "$.a > 0", document) == objects
    assert structured_object_values(
        "yaml", "$.a > 2 AND $.b.c > 5", document
    ) == [loaded["items"][0]]
    assert structured_object_values(
        "yaml", ["$.a > 3", "$.b.c > 5"], document
    ) == loaded["items"]
    assert structured_object_values("yaml", "$.a > 0", document, max_matches=2) == objects[:2]


def test_yaml_predicate_objects_preserve_alias_occurrences_and_merges() -> None:
    document = """a: &a {x: 1, y: 2}
b: *a
c:
  <<: *a
  z: 3
"""
    loaded = yaml.load(document, Loader=yaml.CSafeLoader)
    objects = [loaded["a"], loaded["b"], loaded["c"]]

    assert structured_object_values("yaml", "$.x > 0", document) == objects
    assert structured_object_values("yaml", "$.y > 0", document) == objects
    assert structured_object_values("yaml", "$.z > 0", document) == [loaded["c"]]


def test_yaml_predicate_objects_match_every_csafe_loader_document() -> None:
    document = """---
- a: 1
- a: 2
---
- a: 3
"""
    documents = list(yaml.load_all(document, Loader=yaml.CSafeLoader))
    expected = [item for document in documents for item in document if item["a"] > 1]

    assert structured_object_values("yaml", "$.a > 1", document) == expected
    assert structured_object_values("yaml", "$.a > 1", document, max_matches=1) == expected[:1]


@pytest.mark.parametrize(
    "document",
    [
        """[[items]]
a = 2
[items.b]
c = 9
[[items]]
a = 3
[items.b]
c = 1
[[items]]
a = 4
""",
        "items = [{a = 2, b.c = 9}, {a = 3, b.c = 1}]\n",
        "items = [{a = 2, b = {c = 9}}, {a = 3, b = {c = 1}}]\n",
    ],
)
def test_toml_predicate_objects_match_tomllib(document: str) -> None:
    loaded = tomllib.loads(document)
    items = loaded["items"]
    expected = [
        item
        for item in items
        if item["a"] > 1 and item.get("b", {}).get("c", 0) > 5
    ]
    expected_multiple = [
        item
        for item in items
        if item["a"] > 3 or item.get("b", {}).get("c", 0) > 5
    ]

    assert structured_object_values(
        "toml", "$.a > 1 AND $.b.c > 5", document
    ) == expected
    assert structured_object_values(
        "toml", ["$.a > 3", "$.b.c > 5"], document
    ) == expected_multiple


@pytest.mark.parametrize(
    ("mode", "document"), [("yaml", "a: [\n"), ("toml", "a = [\n")]
)
def test_tree_predicate_objects_report_invalid_documents_like_ordinary(
    mode: str, document: str
) -> None:
    pattern = "$.a > 0"
    with pytest.raises(SearchError) as object_error:
        structured_object_values(mode, pattern, document)
    with pytest.raises(SearchError) as ordinary_error:
        Searcher(pattern, SearchConfig(structured_mode=mode)).find_structured_values(document)

    assert str(object_error.value) == str(ordinary_error.value)


@pytest.mark.parametrize("mode", ["yaml", "toml"])
def test_tree_predicate_objects_require_comparisons_and_ignore_mode(mode: str) -> None:
    with pytest.raises(SearchError, match="pattern 0 isn't a comparison"):
        structured_object_values(mode, "$.a", "not a document")

    searcher = Searcher(
        "$.a > 1",
        SearchConfig(
            structured_mode=mode,
            structured_predicate_handling=StructuredPredicateHandling.ERROR,
        ),
    )
    with pytest.raises(SearchError, match="structured predicate ERROR handling"):
        searcher.find_structured_values("a: 1\n" if mode == "yaml" else "a = 1\n", objects=True)


@pytest.mark.parametrize(
    ("mode", "document", "path"),
    [
        ("json", '{"a": {"b": 1}}', "$.a"),
        ("yaml", "a:\n  b: 1\n", "$.a"),
        ("toml", "[a]\nb = 1\n", "$.a"),
    ],
)
def test_structured_match_from_bytes_pickles_with_its_document(
    mode: str, document: str, path: str
) -> None:
    searcher = Searcher(path, SearchConfig(structured_mode=mode))
    (match,) = searcher.find_structured(document.encode("utf-8"))

    restored = pickle.loads(pickle.dumps(match))

    assert restored.value() == match.value()


def test_structured_match_from_bytearray_keeps_its_original_text() -> None:
    document = bytearray(b"[a]\nb = 1\n")
    searcher = Searcher("$.a", SearchConfig(structured_mode="toml"))
    (match,) = searcher.find_structured(document)

    document[:] = b"[a]\nb = 2\n"

    assert match.value() == {"b": 1}


def test_loads_requires_mode_and_supports_keyword_arguments() -> None:
    assert loads(data="{}", mode="json") == {}
    with pytest.raises(TypeError):
        loads("{}")  # type: ignore[call-arg]


@pytest.mark.parametrize("path", ["$.items[*].name", "$.items[*]", "$.items[*].list", "$..deep"])
def test_structured_values_of_large_documents(path: str) -> None:
    items = [
        {
            "name": f'caf\u00e9 "{index}"\n' if index % 3 else f"plain {index}",
            "list": [index, -1.5, None, [], {}, "]", "}"],
            "deep": {"deep": index, "text": "x" * 60},
        }
        for index in range(30_000)
    ]
    text = json.dumps({"items": items}, ensure_ascii=False)
    assert len(text) > 4 << 20
    searcher = Searcher(path, SearchConfig(structured_mode="json"))

    values = searcher.find_structured_values(text)

    assert values == [match.value() for match in searcher.find_structured(text)]
    assert len(values) == (60_000 if path == "$..deep" else 30_000)


@pytest.mark.parametrize(
    "value",
    ["[1 2]", "[1,]", '{"b":1,}', '{"b":1,"b":2}', "01", "1.", "1e400", "tru", "NaN", '"\\x"',
     '"\\ud800"', '"\x01"', "\ufeff1", "]", "[" * 127 + "]" * 127],
)  # fmt: skip
def test_structured_values_come_from_valid_json_only(value: str) -> None:
    filler = '{"a":1,"text":"\\"\u00e9\\"]"},' * 200_000
    config = SearchConfig(structured_mode="json")
    texts = [
        f'{{"b":{value},"a":1}}',
        f'{{"a":1,"b":{value}}}',
        f'{{"a":1}}\n{{"a":1,"b":{value}}}',
        f'{{"b":[{filler}{value}],"a":1}}',
    ]
    assert len(texts[-1]) > 4 << 20

    for text in texts:
        for path in ("$.a", "$..a", "$.a > 0"):
            with pytest.raises(SearchError):
                Searcher(path, config).find_structured_values(text)
        with pytest.raises(SearchError):
            Searcher("$.a > 0", config).find_structured_values(text, objects=True)


def test_json_nesting_limit_is_the_same_everywhere() -> None:
    searcher = Searcher("$..a", SearchConfig(structured_mode="json"))
    deepest, too_deep = ("[" * depth + "]" * depth for depth in (127, 128))

    assert searcher.find_structured_values(deepest) == []
    assert str(loads(deepest, "json")) == deepest
    with pytest.raises(SearchError):
        searcher.find_structured_values(too_deep)
    with pytest.raises(SearchError):
        loads(too_deep, "json")
