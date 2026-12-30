"""Benchmark structured parsing and handwritten Python queries on real documents.

For meaningful pysimdjson timings, use an optimized source build:
`CFLAGS="-O3" CXXFLAGS="-O3" uv pip install --reinstall --no-binary pysimdjson pysimdjson`.
The CPython 3.13 macOS arm64 published wheel measured 15.4 ms where a build with -O3 takes 0.80 ms, so the benchmark uses the latter.
"""

from __future__ import annotations

import argparse
import hashlib
import io
import json
import os
import pickle
import statistics
import subprocess
import sys
import time
from collections.abc import Callable, Iterable
from dataclasses import dataclass
from datetime import date, datetime
from functools import partial
from importlib.metadata import version
from pathlib import Path
from typing import Any, NamedTuple

import byteseek
from byteseek import SearchConfig, Searcher, StructuredMode

Loads = Callable[[str | bytes], Any]
QueryFunction = Callable[[Any], list[object]]


class Query(NamedTuple):
    pattern: str
    python: QueryFunction
    limit: int | None = None


class Case(NamedTuple):
    name: str
    file: str
    format: str
    single: Query
    many: Query
    filtered: Query


HASHES = {
    "twitter.json": "30721e496a8d73cfc50658923c34eb2c0fbe15ee6835005e43ee624d8dedf200",
    "citm_catalog.json": "a73e7a883f6ea8de113dff59702975e60119b4b58d451d518a929f31c92e2059",
    "canada.json": "f83b3b354030d5dd58740c68ac4fecef64cb730a0d12a90362a7f23077f50d78",
    "github_events.json": "c9eebb2cf2d46649059e9d48700919bacb3e8e0fb58452065a1a9de7778fd22e",
    "package-lock.json": "ed78cdb1308d976abd0b1da4cb6989daa995b8eb6849f358de3a43f29493160e",
    "openapi.yaml": "c3cef63912d48acafb8ab1effc60f85d3ec9eb7879d86059587c37a2622319dc",
    "kubernetes.yaml": "982c807ee8c1e8409bbcad3ae2a82e9ef81a2746d8a0f1692d5c713c09b676fd",
    "workflow.yaml": "cc1cbdd36bae909c4f30f529505c860365156c3a9606b179729549631fc7d593",
    "docker-compose.yaml": "5888e2e8be53f74b7f290d0c2bf427511ee8f579319c0679ec9d919d9420aa9e",
    "Cargo.lock": "a1004c95462d9dcbc1fd33187a0b4a400586a61550e31690102d7a8e47796b21",
    "uv.lock": "77a7b43ace8a9dc4245458a369f90ca75d1c3b14af097a6830a00fd704bfefce",
    "pyproject.toml": "b90c120254a065ad7c8ee2639cf0aa0a7f53826ced438144e42ab1d29c995f9b",
    "workspace-Cargo.toml": "ddc1972f317054bee9f822eae35cc83e6348c26eec10f311ff71e6fd59916997",
}


def _objects_with_value(value: Any, key: str, expected: object) -> list[object]:
    """Return dictionaries containing a key with a value, in document order."""
    found: list[object] = []
    if isinstance(value, dict):
        if key in value and value[key] == expected:
            found.append(value)
        for child in value.values():
            found.extend(_objects_with_value(child, key, expected))
    elif isinstance(value, list):
        for child in value:
            found.extend(_objects_with_value(child, key, expected))
    return found


CASES: list[Case] = [
    Case(
        "twitter",
        "twitter.json",
        "json",
        Query("$.search_metadata.count", lambda d: [d["search_metadata"]["count"]]),
        Query(
            "$.statuses[*].user.screen_name",
            lambda d: [s["user"]["screen_name"] for s in d["statuses"]],
        ),
        Query(
            "$.retweeted_status.retweet_count > 100",
            lambda d: [
                s
                for s in d["statuses"]
                if s.get("retweeted_status", {}).get("retweet_count", 0) > 100
            ],
        ),
    ),
    Case(
        "citm_catalog",
        "citm_catalog.json",
        "json",
        Query(
            '$.events["138586341"].name', lambda d: [d["events"]["138586341"]["name"]]
        ),
        Query("$.events.*.name", lambda d: [e["name"] for e in d["events"].values()]),
        Query(
            '$.name =~ "Tour"',
            lambda d: [
                e
                for e in d["events"].values()
                if isinstance(e.get("name"), str) and "Tour" in e["name"]
            ],
        ),
    ),
    Case(
        "canada",
        "canada.json",
        "json",
        Query(
            "$.features[0].properties.name",
            lambda d: [d["features"][0]["properties"]["name"]],
        ),
        Query(
            "$.features[*].geometry.coordinates[*][*][0]",
            lambda d: [
                p[0]
                for f in d["features"]
                for r in f["geometry"]["coordinates"]
                for p in r
            ],
        ),
        Query(
            '$.geometry.type == "Polygon"',
            lambda d: [f for f in d["features"] if f["geometry"]["type"] == "Polygon"],
        ),
    ),
    Case(
        "github_events",
        "github_events.json",
        "json",
        Query("$[0].type", lambda d: [d[0]["type"]]),
        Query("$[*].type", lambda d: [e["type"] for e in d]),
        Query(
            "$.payload.size > 0",
            lambda d: [e for e in d if e.get("payload", {}).get("size", 0) > 0],
        ),
    ),
    Case(
        "package-lock",
        "package-lock.json",
        "json",
        Query(
            '$.packages["node_modules/@aashutoshrathi/word-wrap"].version',
            lambda d: [
                d["packages"]["node_modules/@aashutoshrathi/word-wrap"]["version"]
            ],
        ),
        Query(
            "$.packages.*.version",
            lambda d: [p["version"] for p in d["packages"].values() if "version" in p],
        ),
        Query(
            "$.dev == true",
            lambda d: [p for p in d["packages"].values() if p.get("dev") is True],
        ),
    ),
    Case(
        "github_events_jsonl_derived",
        "github_events.jsonl",
        "json",
        Query("$.type", lambda d: [d["type"]], limit=1),
        Query("$.type", lambda d: [d["type"]]),
        Query(
            "$.payload.size > 0",
            lambda d: [d] if d.get("payload", {}).get("size", 0) > 0 else [],
        ),
    ),
    Case(
        "openapi",
        "openapi.yaml",
        "yaml",
        Query("$.info.title", lambda d: [d["info"]["title"]]),
        Query(
            "$.components.schemas.*.title",
            lambda d: [
                s["title"] for s in d["components"]["schemas"].values() if "title" in s
            ],
        ),
        Query(
            '$.type == "object"',
            lambda d: _objects_with_value(d, "type", "object"),
        ),
    ),
    Case(
        "kubernetes",
        "kubernetes.yaml",
        "yaml",
        Query(
            "$.spec.template.spec.containers[0].image",
            lambda d: [d["spec"]["template"]["spec"]["containers"][0]["image"]],
        ),
        Query(
            "$.spec.template.spec.containers[*].image",
            lambda d: [c["image"] for c in d["spec"]["template"]["spec"]["containers"]],
        ),
        Query(
            '$.image =~ "metrics-server"',
            lambda d: [
                c
                for c in d["spec"]["template"]["spec"]["containers"]
                if isinstance(c.get("image"), str) and "metrics-server" in c["image"]
            ],
        ),
    ),
    Case(
        "workflow",
        "workflow.yaml",
        "yaml",
        Query(
            "$.jobs.build.steps[0].uses",
            lambda d: [d["jobs"]["build"]["steps"][0]["uses"]],
        ),
        Query(
            "$.jobs.*.steps[*].uses",
            lambda d: [
                s["uses"] for j in d["jobs"].values() for s in j["steps"] if "uses" in s
            ],
        ),
        Query(
            '$.uses =~ "actions/"',
            lambda d: [
                s
                for j in d["jobs"].values()
                for s in j["steps"]
                if isinstance(s.get("uses"), str) and "actions/" in s["uses"]
            ],
        ),
    ),
    Case(
        "docker_compose_anchors",
        "docker-compose.yaml",
        "yaml",
        Query(
            "$.services.web.build.context",
            lambda d: [d["services"]["web"]["build"]["context"]],
        ),
        Query(
            "$.services.*.image",
            lambda d: [s["image"] for s in d["services"].values() if "image" in s],
        ),
        Query(
            '$.image =~ "postgres"',
            lambda d: [
                s
                for s in d["services"].values()
                if isinstance(s.get("image"), str) and "postgres" in s["image"]
            ],
        ),
    ),
    Case(
        "cargo_lock",
        "Cargo.lock",
        "toml",
        Query("$.package[0].version", lambda d: [d["package"][0]["version"]]),
        Query("$.package[*].name", lambda d: [p["name"] for p in d["package"]]),
        Query(
            '$.name =~ "deno"',
            lambda d: [
                p
                for p in d["package"]
                if isinstance(p.get("name"), str) and "deno" in p["name"]
            ],
        ),
    ),
    Case(
        "uv_lock",
        "uv.lock",
        "toml",
        Query("$.package[0].name", lambda d: [d["package"][0]["name"]]),
        Query("$.package[*].name", lambda d: [p["name"] for p in d["package"]]),
        Query(
            '$.name =~ "uv"',
            lambda d: [
                p
                for p in d["package"]
                if isinstance(p.get("name"), str) and "uv" in p["name"]
            ],
        ),
    ),
    Case(
        "pydantic_pyproject",
        "pyproject.toml",
        "toml",
        Query("$.project.name", lambda d: [d["project"]["name"]]),
        Query("$.tool.*", lambda d: list(d["tool"].values())),
        Query(
            '$.requires-python == ">=3.11"',
            lambda d: (
                [d["project"]] if d["project"]["requires-python"] == ">=3.11" else []
            ),
        ),
    ),
    Case(
        "deno_workspace",
        "workspace-Cargo.toml",
        "toml",
        Query("$.workspace.members[0]", lambda d: [d["workspace"]["members"][0]]),
        Query("$.workspace.members[*]", lambda d: list(d["workspace"]["members"])),
        Query(
            '$.resolver == "2"',
            lambda d: [d["workspace"]] if d["workspace"]["resolver"] == "2" else [],
        ),
    ),
]


def _small_message() -> str:
    value = {
        "id": "msg_01J8K2",
        "type": "message.created",
        "user": {"id": 42, "name": "benchmark", "active": True},
        "items": [{"sku": f"item-{i}", "quantity": i + 1} for i in range(8)],
        "metadata": {"request_id": "01J8K2ABCDEF", "tags": ["web", "api", "json"]},
        "payload": "x" * 100,
    }
    text = json.dumps(value, separators=(",", ":"))
    if not 300 <= len(text.encode("utf-8")) <= 1000:
        raise ValueError("small message is outside the required size range")
    return text


SMALL_TEXT = _small_message()
SMALL_QUERY = Query("$", lambda d: [d])
SMALL_CASE = Case("small-message", "", "json", SMALL_QUERY, SMALL_QUERY, SMALL_QUERY)
CASE_BY_NAME = {case.name: case for case in [*CASES, SMALL_CASE]}


def _text_load(loader: Callable[[str], Any]) -> Loads:
    return lambda d: loader(d.decode() if isinstance(d, bytes) else d)


def _loaders(format_name: str) -> dict[str, Loads]:
    if format_name == "json":
        import msgspec
        import orjson
        import simdjson
        import ujson

        return {
            "json": json.loads,
            "orjson": orjson.loads,
            "msgspec": msgspec.json.decode,
            "ujson": ujson.loads,
            "pysimdjson": simdjson.loads,
        }
    if format_name == "yaml":
        import msgspec
        import ryaml
        import yaml
        from ruamel.yaml import YAML

        return {
            "pyyaml CSafeLoader": lambda data: yaml.load(data, Loader=yaml.CSafeLoader),
            "ruamel.yaml safe": YAML(typ="safe").load,
            "ryaml": ryaml.loads,
            "msgspec.yaml (PyYAML)": msgspec.yaml.decode,
        }
    if format_name == "toml":
        import tomllib

        import msgspec
        import rtoml
        import tomli

        return {
            "tomllib": _text_load(tomllib.loads),
            "rtoml": _text_load(rtoml.loads),
            "tomli": _text_load(tomli.loads),
            "msgspec.toml (tomllib)": _text_load(msgspec.toml.decode),
        }
    raise ValueError(f"unknown format: {format_name}")


def _semantic_equal(expected: Any, actual: Any, format_name: str) -> bool:
    if format_name == "yaml":
        if isinstance(expected, bool) and isinstance(actual, str):
            words = ("true", "yes", "on") if expected else ("false", "no", "off")
            return actual.lower() in words
        if isinstance(expected, str) and isinstance(actual, bool):
            return _semantic_equal(actual, expected, format_name)
        if isinstance(expected, (datetime, date)) and isinstance(actual, str):
            try:
                return datetime.fromisoformat(actual) == expected
            except ValueError:
                try:
                    return date.fromisoformat(actual) == expected
                except ValueError:
                    return False
        if isinstance(expected, str) and isinstance(actual, (datetime, date)):
            return _semantic_equal(actual, expected, format_name)
    return (
        isinstance(expected, (int, float))
        and not isinstance(expected, bool)
        and isinstance(actual, (int, float))
        and not isinstance(actual, bool)
        and expected == actual
        and type(expected) is not type(actual)
        and abs(int(expected)) > (1 << 63) - 1
        and format_name in ("json", "toml")
    )


def _equal(expected: Any, actual: Any, format_name: str) -> bool:
    if type(expected) is not type(actual):
        return _semantic_equal(expected, actual, format_name)
    if not isinstance(expected, (dict, list, tuple)) and expected == actual:
        return True
    if isinstance(expected, dict):
        if len(expected) != len(actual):
            return False
        remaining = list(actual)
        for key, value in expected.items():
            index = next(
                (
                    i
                    for i, candidate in enumerate(remaining)
                    if type(candidate) is type(key) and candidate == key
                ),
                None,
            )
            if index is None and format_name == "yaml":
                index = next(
                    (
                        i
                        for i, candidate in enumerate(remaining)
                        if _semantic_equal(key, candidate, "yaml")
                        or _semantic_equal(candidate, key, "yaml")
                    ),
                    None,
                )
            if index is None:
                return False
            matched = remaining.pop(index)
            if not _equal(value, actual[matched], format_name):
                return False
        return True
    if isinstance(expected, (list, tuple)):
        return len(expected) == len(actual) and all(
            _equal(left, right, format_name) for left, right in zip(expected, actual)
        )
    return False


def assert_equal(
    expected: Any, actual: Any, format_name: str, label: str, report: bool = True
) -> None:
    """Check results while allowing parser-specific scalar representations."""
    if not _equal(expected, actual, format_name):
        raise ValueError(f"{label}: values differ: {expected!r} != {actual!r}")
    if report and expected != actual:
        print(f"SEMANTIC {label}: {str(expected)[:160]} != {str(actual)[:160]}")


def _byteseek_load(format_name: str, data: str | bytes) -> Any:
    return byteseek.loads(data, StructuredMode(format_name))


def _jsonl_lines(data: str | bytes) -> Iterable[str | bytes]:
    """Iterate JSON Lines without materializing the complete input as a line list."""
    if isinstance(data, bytes):
        return io.BytesIO(data)
    return io.StringIO(data)


def _parse_with(load: Loads, case: Case, data: str | bytes) -> Any:
    if case.file.endswith(".jsonl"):
        return [load(line) for line in _jsonl_lines(data) if line.strip()]
    return load(data)


TASK_FIELD = {"one-value": "single", "many-values": "many", "filtered": "filtered"}


def _python_query(load: Loads, case: Case, query: Query, data: bytes) -> list[object]:
    if case.file.endswith(".jsonl"):
        found: list[object] = []
        for line in _jsonl_lines(data):
            if not line.strip():
                continue
            found.extend(query.python(load(line)))
            if query.limit is not None and len(found) >= query.limit:
                return found[: query.limit]
        return found
    found = query.python(load(data))
    return found[: query.limit] if query.limit is not None else found


_SEARCHERS: dict[tuple[str, tuple[str, ...], int | None], Searcher] = {}


def _searcher(
    format_name: str, patterns: tuple[str, ...], limit: int | None = None
) -> Searcher:
    key = (format_name, patterns, limit)
    if key not in _SEARCHERS:
        config = SearchConfig(
            structured_mode=StructuredMode(format_name), max_matches=limit
        )
        _SEARCHERS[key] = Searcher(patterns, config)
    return _SEARCHERS[key]


def _byteseek_query(
    case: Case, query: Query, data: bytes, objects: bool = False
) -> list[object]:
    searcher = _searcher(case.format, (query.pattern,), query.limit)
    found: list[object] = list(searcher.find_structured_values(data, objects=objects))
    return found[: query.limit] if query.limit is not None else found


def _byteseek_run(name: str, task: str, data: str | bytes) -> object:
    case = CASE_BY_NAME[name]
    if task == "parse":
        return _parse_with(partial(_byteseek_load, case.format), case, data)
    if not isinstance(data, bytes):
        raise TypeError("query input must be bytes")
    return _byteseek_query(
        case, getattr(case, TASK_FIELD[task]), data, objects=task == "filtered"
    )


def _python_run(load: Loads, case: Case, task: str, data: str | bytes) -> object:
    if task == "parse":
        return _parse_with(load, case, data)
    if not isinstance(data, bytes):
        raise TypeError("query input must be bytes")
    return _python_query(load, case, getattr(case, TASK_FIELD[task]), data)


def _timed(function: Callable[[], object], repeat: int = 1) -> tuple[object, int, int]:
    wall, cpu = time.perf_counter_ns(), time.process_time_ns()
    result: object = None
    for _ in range(repeat):
        result = function()
    return result, time.perf_counter_ns() - wall, time.process_time_ns() - cpu


@dataclass
class _Row:
    library: str
    input: str
    min_wall: int = 0
    median_wall: int = 0
    min_cpu: int = 0
    median_cpu: int = 0
    error: str = ""


@dataclass
class _CaseResult:
    case: str
    task: str
    size: int
    repeat: int
    rows: list[_Row]


class _Child:
    def __init__(
        self, name: str, task: str, data: str | bytes, repeat: int = 1
    ) -> None:
        self.name, self.task, self.data, self.repeat = name, task, data, repeat
        environment = os.environ.copy()
        environment["RAYON_NUM_THREADS"] = "1"
        self.process = subprocess.Popen(
            [sys.executable, "-I", str(Path(__file__).resolve()), "--worker"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            env=environment,
        )

    def __call__(self) -> tuple[object, int, int]:
        if self.process.stdin is None or self.process.stdout is None:
            raise RuntimeError("benchmark worker pipes are closed")
        self.process.stdin.write(
            pickle.dumps((self.name, self.task, self.data, self.repeat))
        )
        self.process.stdin.flush()
        response = pickle.load(self.process.stdout)
        if response[0] == "error":
            raise RuntimeError(response[1])
        return response[1], response[2], response[3]

    def close(self) -> None:
        if self.process.stdin is not None:
            self.process.stdin.close()
        self.process.wait()


def _print_table(label: str, rows: list[_Row], rounds: int, repeat: int = 1) -> None:
    print(f"\n## {label}")
    unit = "ms/round" if repeat == 1 else "us/call"
    scale = 1e6 if repeat == 1 else repeat * 1e3
    print(
        f"| Library | Input | Min wall {unit} | Median wall {unit} | Min CPU {unit} | Median CPU {unit} | Calls/round | Rounds |"
    )
    print("|---|---|---:|---:|---:|---:|---:|---:|")
    for row in rows:
        if row.error:
            print(
                f"| {row.library} | {row.input} | FAILED: {row.error} |  |  |  | {repeat} | {rounds} |"
            )
            continue
        print(
            f"| {row.library} | {row.input} | {row.min_wall / scale:.3f} | {row.median_wall / scale:.3f} | {row.min_cpu / scale:.3f} | {row.median_cpu / scale:.3f} | {repeat} | {rounds} |"
        )


def _data_size(data: str | bytes) -> int:
    return len(data.encode("utf-8")) if isinstance(data, str) else len(data)


def _format_median(row: _Row | None, repeat: int) -> str:
    if row is None:
        return "—"
    if row.error:
        return "FAILED"
    scale = 1e6 if repeat == 1 else repeat * 1e3
    unit = "ms/round" if repeat == 1 else "us/call"
    return f"{row.median_wall / scale:.3f} {unit}"


def _comparison(row: _Row | None, fastest: _Row | None) -> tuple[float, str]:
    if (
        row is None
        or row.error
        or fastest is None
        or row.median_wall <= 0
        or fastest.median_wall <= 0
    ):
        return float("inf"), "n/a"
    ratio = row.median_wall / fastest.median_wall
    return ratio, (f"{1 / ratio:.1f}x faster" if ratio < 1 else f"{ratio:.1f}x slower")


def _print_summary(results: list[_CaseResult]) -> None:
    """Print every case, including failures and cases where byteseek loses."""
    entries: list[
        tuple[_CaseResult, _Row | None, _Row | None, _Row | None, float, str, str]
    ] = []
    for result in results:
        rows = {row.library: row for row in result.rows}
        byteseek_row = rows.get("byteseek")
        one_thread_row = rows.get("byteseek-1thread")
        competitors = [
            row
            for row in result.rows
            if row.library not in {"byteseek", "byteseek-1thread"} and not row.error
        ]
        fastest = min(competitors, key=lambda row: row.median_wall, default=None)
        ratio, comparison = _comparison(byteseek_row, fastest)
        _, one_thread_comparison = _comparison(one_thread_row, fastest)
        entries.append(
            (
                result,
                byteseek_row,
                one_thread_row,
                fastest,
                ratio,
                comparison,
                one_thread_comparison,
            )
        )
    entries.sort(key=lambda entry: (entry[0].task, entry[4], entry[0].case))

    print("\n## Summary")
    print(
        "| Case | Task | Size | byteseek median | byteseek-1thread median | Fastest competitor | Competitor median | byteseek vs fastest | byteseek-1thread vs fastest |"
    )
    print("|---|---|---:|---:|---:|---|---:|---|---|")
    for (
        result,
        byteseek_row,
        one_thread_row,
        fastest,
        _,
        comparison,
        one_thread_comparison,
    ) in entries:
        print(
            f"| {result.case} | {result.task} | {result.size:,} B | "
            f"{_format_median(byteseek_row, result.repeat)} | "
            f"{_format_median(one_thread_row, result.repeat)} | "
            f"{fastest.library if fastest else 'none'} | "
            f"{_format_median(fastest, result.repeat)} | {comparison} | "
            f"{one_thread_comparison} |"
        )


def run_case(
    case: Case,
    task: str,
    data: str | bytes,
    input_kind: str,
    quick: bool,
    repeat: int = 1,
    label: str | None = None,
) -> _CaseResult:
    """Run one case, check every result, and print its alternating-round table."""
    if label is None:
        label = (
            f"{case.name}/full-parse-{input_kind}"
            if task == "parse"
            else f"{case.name}/{task}"
        )
    child = _Child(case.name, task, data, repeat)
    runners: list[tuple[str, Callable[[], tuple[object, int, int]]]] = [
        (
            "byteseek",
            partial(_timed, partial(_byteseek_run, case.name, task, data), repeat),
        ),
        ("byteseek-1thread", child),
    ]
    for name, load in _loaders(case.format).items():
        runners.append(
            (
                name,
                partial(_timed, partial(_python_run, load, case, task, data), repeat),
            )
        )
    rounds = 5 if quick else 20
    rows: list[_Row] = []
    try:
        try:
            expected, _, _ = runners[0][1]()
        except Exception as error:  # noqa: BLE001 - failures are benchmark rows
            rows = [
                _Row(name, input_kind, error=str(error) if i == 0 else "not timed")
                for i, (name, _) in enumerate(runners)
            ]
        else:
            active, failures = [runners[0]], {}
            for name, runner in runners[1:]:
                try:
                    result, _, _ = runner()
                    assert_equal(expected, result, case.format, f"{label}/{name}")
                except Exception as error:  # noqa: BLE001 - failures are benchmark rows
                    failures[name] = str(error)
                else:
                    active.append((name, runner))
            samples: dict[str, list[tuple[int, int]]] = {name: [] for name, _ in active}
            for round_index in range(rounds):
                shift = round_index % len(active)
                for name, runner in [*active[shift:], *active[:shift]]:
                    if name in failures:
                        continue
                    try:
                        result, wall, cpu = runner()
                        assert_equal(
                            expected,
                            result,
                            case.format,
                            f"{label}/{name}/round",
                            False,
                        )
                    except Exception as error:  # noqa: BLE001 - failures are benchmark rows
                        failures[name] = str(error)
                    else:
                        samples[name].append((wall, cpu))
            for name, _ in runners:
                if name in failures:
                    rows.append(_Row(name, input_kind, error=failures[name]))
                elif samples.get(name):
                    walls, cpus = zip(*samples[name])
                    rows.append(
                        _Row(
                            name,
                            input_kind,
                            min(walls),
                            int(statistics.median(walls)),
                            min(cpus),
                            int(statistics.median(cpus)),
                        )
                    )
                else:
                    rows.append(_Row(name, input_kind, error="not timed"))
    finally:
        child.close()
    _print_table(label, rows, rounds, repeat)
    task_name = label.removeprefix(f"{case.name}/")
    return _CaseResult(case.name, task_name, _data_size(data), repeat, rows)


def _worker_main() -> None:
    while True:
        try:
            name, task, data, repeat = pickle.load(sys.stdin.buffer)
        except EOFError:
            return
        wall, cpu = time.perf_counter_ns(), time.process_time_ns()
        response: tuple[object, ...]
        try:
            result: object = None
            for _ in range(repeat):
                result = _byteseek_run(name, task, data)
        except Exception as error:  # noqa: BLE001 - serialize worker failures
            response = ("error", f"{type(error).__name__}: {error}")
        else:
            response = (
                "ok",
                result,
                time.perf_counter_ns() - wall,
                time.process_time_ns() - cpu,
            )
        pickle.dump(response, sys.stdout.buffer)
        sys.stdout.buffer.flush()


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--data-dir", type=Path, default=Path("scratch/data"))
    parser.add_argument("--filter", default="")
    parser.add_argument("--quick", action="store_true")
    args = parser.parse_args()
    print(f"byteseek: {byteseek.__file__} ({version('byteseek')})")
    results: list[_CaseResult] = []
    for case in CASES:
        path = args.data_dir / case.file
        if not path.exists():
            print(f"SKIP {case.name}: missing {path}")
            continue
        raw = path.read_bytes()
        if case.file in HASHES and hashlib.sha256(raw).hexdigest() != HASHES[case.file]:
            raise ValueError(f"SHA-256 mismatch for {case.file}")
        for input_kind, data in (("bytes", raw), ("str", raw.decode("utf-8"))):
            label = f"full-parse-{input_kind}"
            if (
                not args.filter
                or args.filter.lower() in f"{label} {case.name} {case.format}".lower()
            ):
                results.append(run_case(case, "parse", data, input_kind, args.quick))
        for task in ("one-value", "many-values", "filtered"):
            if (
                not args.filter
                or args.filter.lower() in f"{task} {case.name} {case.format}".lower()
            ):
                results.append(run_case(case, task, raw, "bytes", args.quick))
    for input_kind, data in (
        ("bytes", SMALL_TEXT.encode("utf-8")),
        ("str", SMALL_TEXT),
    ):
        label = f"small-messages-{input_kind}"
        if (
            not args.filter
            or args.filter.lower() in f"{label} small-message json".lower()
        ):
            results.append(
                run_case(SMALL_CASE, "parse", data, input_kind, args.quick, 2000, label)
            )
    _print_summary(results)


if __name__ == "__main__":
    if "--worker" in sys.argv:
        _worker_main()
    else:
        main()
