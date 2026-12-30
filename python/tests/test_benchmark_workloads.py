from __future__ import annotations

import json
import sys
import threading
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import Any

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "benchmarks"))
workloads = pytest.importorskip("structured_workloads")


def test_map_files_runs_on_the_calling_thread_without_an_executor() -> None:
    files = ["a.log", "b.log"]
    threads = list(workloads.map_files(lambda _: threading.get_ident(), files, None))
    assert threads == [threading.get_ident()] * len(files)


def test_map_files_keeps_file_order_with_and_without_an_executor() -> None:
    files = ["a.log", "b.log", "c.log"]
    with ThreadPoolExecutor(max_workers=2) as executor:
        pooled = list(workloads.map_files(str.upper, files, executor))
    inline = list(workloads.map_files(str.upper, files, None))
    assert pooled == inline == ["A.LOG", "B.LOG", "C.LOG"]


comparison = pytest.importorskip("compare_benchmarks")
parsing = pytest.importorskip("parsing_benchmarks")


def test_median_interval_narrows_as_samples_are_added() -> None:
    few = list(range(1, 6))
    many = list(range(1, 32))
    assert comparison.median_interval(few) == (1, 5)
    assert comparison.median_interval(many) == (10, 22)
    assert comparison.median_interval([7]) == (7, 7)


def test_benchmark_case_times_every_runner_with_bounds_around_its_median() -> None:
    baselines = (("first", lambda: 1), ("second", lambda: 1))
    case = comparison.BenchmarkCase("same", lambda: 1, baselines)
    timings = comparison.benchmark_case(
        case, comparison.BenchConfig(warmups=1, iterations=9)
    )
    assert len(timings) == 3
    assert all(
        timing.lower_ns <= timing.median_ns <= timing.upper_ns for timing in timings
    )


def test_csv_rows_end_with_the_bounds_of_both_timings(tmp_path: Path) -> None:
    row = comparison.ResultRow(
        "case",
        "re",
        comparison.Timing(2_000_000, 1_500_000, 2_500_000),
        comparison.Timing(8_000_000, 7_000_000, 9_000_000),
    )
    path = tmp_path / "results.csv"
    comparison.write_csv(path, [row], workers=1)
    header, line = path.read_text(encoding="utf-8").splitlines()
    assert header.split(",")[4:] == [
        "byteseek_ms",
        "python_ms",
        "speedup_byteseek_over_python",
        "byteseek_ms_ci_lower",
        "byteseek_ms_ci_upper",
        "python_ms_ci_lower",
        "python_ms_ci_upper",
        "confidence_level",
    ]
    assert line.split(",")[4:] == [
        "2.00000",
        "8.00000",
        "4.00",
        "1.50000",
        "2.50000",
        "7.00000",
        "9.00000",
        "0.95",
    ]


JSON_INLINE: dict[str, Any] = {
    "twitter": {
        "search_metadata": {"count": 2},
        "statuses": [
            {
                "user": {"screen_name": "alice"},
                "retweet_count": 200,
                "retweeted_status": {"retweet_count": 999},
            },
            {"user": {"screen_name": "bob"}, "retweet_count": 1},
        ],
    },
    "citm_catalog": {
        "events": {"138586341": {"name": "Tour"}, "other": {"name": "Other"}}
    },
    "canada": {
        "features": [
            {
                "properties": {"name": "x"},
                "geometry": {"type": "Polygon", "coordinates": [[[1, 2], [3, 4]]]},
            }
        ]
    },
    "github_events": [
        {"type": "PushEvent", "payload": {"size": 2}},
        {"type": "WatchEvent", "payload": {}},
        {"type": "Other"},
    ],
    "package-lock": {
        "packages": {
            "node_modules/@aashutoshrathi/word-wrap": {"version": "1.0.0", "dev": True},
            "node_modules/other": {"version": "2.0.0"},
            "node_modules/no-version": {},
        }
    },
}
INLINE_DOCUMENTS = {
    name: json.dumps(value, separators=(",", ":"))
    for name, value in JSON_INLINE.items()
}
INLINE_DOCUMENTS.update(
    {
        "github_events_jsonl_derived": "\n".join(
            json.dumps(event) for event in JSON_INLINE["github_events"][:2]
        )
        + "\n",
        "openapi": """info:
  title: Demo
components:
  schemas:
    First:
      type: object
      title: First
      properties:
        nested:
          type: object
    Second:
      type: string
      title: Second
""",
        "kubernetes": """spec:
  template:
    spec:
      containers:
        - image: metrics-server:latest
        - image: other:latest
""",
        "workflow": """jobs:
  build:
    steps:
      - uses: actions/checkout@v7
      - run: echo hi
  test:
    steps:
      - uses: actions/setup-node@v7
""",
        "docker_compose_anchors": """services:
  web:
    build:
      context: ./web
  db:
    image: postgres:19-alpine
  other:
    image: nginx
""",
        "cargo_lock": """[[package]]
name = "deno"
version = "1.0.0"
[[package]]
name = "other"
version = "2.0.0"
""",
        "uv_lock": """[[package]]
name = "uv"
version = "1.0.0"
[[package]]
name = "other"
version = "2.0.0"
""",
        "pydantic_pyproject": """[project]
name = "demo"
requires-python = ">=3.11"
[tool.example]
enabled = true
""",
        "deno_workspace": """[workspace]
members = ["crates/a"]
resolver = "2"
""",
    }
)


@pytest.mark.parametrize("case", parsing.CASES, ids=lambda case: case.name)
def test_inline_full_parse_and_queries_agree(case: Any) -> None:
    packages = {
        "json": ("msgspec", "orjson", "simdjson", "ujson"),
        "yaml": ("msgspec", "yaml", "ruamel.yaml", "ryaml"),
        "toml": ("msgspec", "rtoml", "tomli"),
    }[case.format]
    for package in packages:
        pytest.importorskip(package)

    text = INLINE_DOCUMENTS[case.name]
    raw = text.encode("utf-8")
    for data in (text, raw):
        expected = parsing._byteseek_run(case.name, "parse", data)
        for load in parsing._loaders(case.format).values():
            actual = parsing._python_run(load, case, "parse", data)
            parsing.assert_equal(expected, actual, case.format, f"{case.name}/full")
    for task in ("one-value", "many-values", "filtered"):
        expected = parsing._byteseek_run(case.name, task, raw)
        for load in parsing._loaders(case.format).values():
            actual = parsing._python_run(load, case, task, raw)
            parsing.assert_equal(expected, actual, case.format, f"{case.name}/{task}")


def test_jsonl_one_value_stops_after_the_first_match() -> None:
    case = parsing.CASE_BY_NAME["github_events_jsonl_derived"]
    data = INLINE_DOCUMENTS[case.name].encode("utf-8")
    lines: list[bytes] = []

    def load(line: bytes) -> Any:
        lines.append(line)
        return json.loads(line)

    assert parsing._python_run(load, case, "one-value", data) == ["PushEvent"]
    assert len(lines) == 1
    assert lines[0].endswith(b"\n")


def test_jsonl_full_parse_uses_a_byte_stream() -> None:
    case = parsing.CASE_BY_NAME["github_events_jsonl_derived"]
    data = INLINE_DOCUMENTS[case.name].encode("utf-8")
    lines: list[bytes] = []

    def load(line: bytes) -> Any:
        lines.append(line)
        return json.loads(line)

    parsing._python_run(load, case, "parse", data)
    assert len(lines) == 2
    assert lines[0].endswith(b"\n")


def test_summary_keeps_slower_and_failed_cases(
    capsys: pytest.CaptureFixture[str],
) -> None:
    faster = parsing._CaseResult(
        "faster",
        "filtered",
        100,
        1,
        [
            parsing._Row("byteseek", "bytes", median_wall=1_000_000),
            parsing._Row("byteseek-1thread", "bytes", median_wall=2_000_000),
            parsing._Row("competitor", "bytes", median_wall=4_000_000),
        ],
    )
    slower = parsing._CaseResult(
        "slower",
        "filtered",
        100,
        1,
        [
            parsing._Row("byteseek", "bytes", median_wall=8_000_000),
            parsing._Row("byteseek-1thread", "bytes", median_wall=9_000_000),
            parsing._Row("competitor", "bytes", median_wall=2_000_000),
        ],
    )
    failed = parsing._CaseResult(
        "failed",
        "filtered",
        100,
        1,
        [parsing._Row("byteseek", "bytes", error="boom")],
    )

    parsing._print_summary([failed, slower, faster])
    output = capsys.readouterr().out

    assert "4.0x faster" in output
    assert "2.0x faster" in output
    assert "4.0x slower" in output
    assert "4.5x slower" in output
    assert "FAILED" in output
    assert output.index("| faster |") < output.index("| slower |")
    assert output.index("| slower |") < output.index("| failed |")
