from __future__ import annotations

import pytest

from byteseek import SearchConfig, SearchError, Searcher, loads


def values(document: str, path: str, **config: object) -> list[object]:
    searcher = Searcher([path], SearchConfig(structured_mode="yaml", **config))
    return searcher.find_structured_values(document)


@pytest.mark.parametrize("path", ["$.a", "$..a", "$.nowhere"])
@pytest.mark.parametrize(
    "document",
    ["a: 1\nb: [1, 2\n", "[a] ]\n", "--- >\nline1\nline2\n", "{x: :x}", "%FOO bar"],
)
def test_invalid_yaml_is_an_error_for_every_values_path(path: str, document: str) -> None:
    with pytest.raises(SearchError):
        values(document, path)


def test_root_invalid_documents_are_errors() -> None:
    for document in ["[a] ]\n", "--- >\nline1\nline2\n"]:
        with pytest.raises(SearchError):
            values(document, "$")


def test_repeated_keys_are_values_errors_but_loads_keeps_the_last() -> None:
    for path in ["$.a", "$..a", "$.nowhere"]:
        with pytest.raises(SearchError):
            values("a: 1\na: 2\n", path)
    assert loads("a: 1\na: 2\n", "yaml") == {"a": 2}


def test_merge_override_is_not_a_repeated_key() -> None:
    document = "base: &base {x: 1, y: 2}\njob:\n  <<: *base\n  x: 3\n"
    assert values(document, "$.job") == [{"x": 3, "y": 2}]


def test_empty_and_stream_document_paths() -> None:
    assert values("--- ''\n", "$") == [""]
    assert values("--- null\n", "$") == [None]
    stream = "---\na: 1\n---\n# empty\n"
    assert values(stream, "$") == []
    assert values(stream, "$[0]") == [{"a": 1}]
    assert values("--- |\n  line1\n", "$") == ["line1\n"]
    assert values("a:\tb\n", "$.a") == ["b"]
    assert values("? a\n: 1\n", "$.a") == [1]


def test_exponential_aliases_are_rejected() -> None:
    document = "l0: &l0 [x, x, x, x, x, x, x, x, x, x]\n"
    for level in range(1, 9):
        previous = f"*l{level - 1}"
        document += f"l{level}: &l{level} [{', '.join([previous] * 10)}]\n"
    with pytest.raises(ValueError):
        values(document, "$.l8")


def test_max_matches_still_reads_the_selected_values() -> None:
    assert values("a: 1\nb: 2\n", "$.a", max_matches=1) == [1]
    assert values("a: 1\nb: 2\n", "$.a", max_matches=0) == []


def test_objects_use_the_same_validation_and_stream_rules() -> None:
    def objects(document: str, max_matches: int | None = None) -> list[object]:
        config = SearchConfig(structured_mode="yaml", max_matches=max_matches)
        return Searcher(["$.id > 5"], config).find_structured_values(
            document, objects=True
        )

    assert objects("id: 6\nname: x\n") == [{"id": 6, "name": "x"}]
    for document in (
        "id: 1\nid: 2\n",
        "id: 6\nbroken: [\n",
        "---\nid: 6\n---\nid: 1\nid: 2\n",
    ):
        for limit in (None, 1, 0):
            with pytest.raises(SearchError):
                objects(document, limit)
    assert loads("id: 1\nid: 2\n", "yaml") == {"id": 2}
