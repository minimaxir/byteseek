from __future__ import annotations

import enum
import json
import math
import random
import re
import sys
import tomllib
from collections import OrderedDict
from dataclasses import dataclass
from datetime import date, datetime, time, timedelta, timezone
from decimal import Decimal
from pathlib import Path
from uuid import UUID

import orjson
import pytest
import yaml

import byteseek
from byteseek import StructuredMode, dumps, loads, pdumps

WRITERS = [dumps, pdumps]


@dataclass
class Holder:
    value: object
    _hidden: int = 0


class Level(enum.Enum):
    LOW = "low"
    PAIR = (1, 2)


SERVICE = {
    "name": "api",
    "port": 8080,
    "ratio": 0.5,
    "debug": False,
    "tags": ["web", "v2"],
    "env": {"PATH": "/bin", "empty": {}},
    "steps": [{"run": "make\nmake test\n"}, {"run": "true"}],
}
# Text that is easily read as something else, or that quotes and escapes have to protect.
TEXTS = [
    "", " ", "a", "a b", "a: b", "a:b", "a:", "a #b", "a#b", "#a", "- a", "-", "--flag", "---",
    "...", ".5", ".github", ".inf", "-.inf", ".nan", "?", "? a", "null", "Null", "~", "~/x", "yes",
    "No", "on", "OFF", "y", "N", "true", "TRUE", "1", "-1", "+1", "0755", "0o17", "0x1F", "1_000",
    "1e3", "1.5", "1:30", "22:22", "3.10", "2.4.1", "2026-12-29", "2026-12-29T10:00:00Z", "=",
    "<<", "*a", "&a", "!a", "!!str a", "|", ">", "%a", "@a", "`a", "'a'", '"a"', "a'b\"c", "[a]",
    "{a}", "a, b", "a]", "a\\b", "\\", "a\tb", "\ta", "a\n", "a\nb", "a\nb\n", "a\n\n", "\na",
    "\n", " a\nb", "a\n b\n", "a\n\tb", "a \nb", "a\n\nb\n\n\n", "a\r\nb", "\r", "\x00", "\x1b[0m",
    "\x7f", "\x85", "a\x85b", "\u2028", "a\u2029b\n", "\ufeff", "\ufeffa", "\xa0", "é", "日本語",
    "🎉", "a\n🎉\n", "\ufffe", "x" * 1100, "x: " * 400, "$HOME", "${{ a.b }}", "(a)", "a\n---\nb\n",
]  # fmt: skip


@pytest.mark.parametrize("write", WRITERS)
@pytest.mark.parametrize("mode", ["json", "yaml", "toml"])
def test_documents_read_back(write, mode: str) -> None:
    text = write(SERVICE, mode)
    assert loads(text, mode) == SERVICE
    assert write(SERVICE, StructuredMode(mode)) == text


def test_layouts() -> None:
    value = {"a": 1, "b": [1, 2.5, None], "c": {"d": "x", "e": []}, "f": [{"g": True, "h": "0755"}]}
    assert dumps(value, "json") == json.dumps(value, separators=(",", ":"))
    assert pdumps(value, "json") == (
        '{\n  "a": 1,\n  "b": [1, 2.5, null],\n  "c": {\n    "d": "x",\n    "e": []\n  },\n'
        '  "f": [\n    {\n      "g": true,\n      "h": "0755"\n    }\n  ]\n}'
    )
    assert dumps(value, "yaml") == (
        "a: 1\nb:\n  - 1\n  - 2.5\n  - null\nc:\n  d: x\n  e: []\nf:\n  - g: true\n"
        '    h: "0755"\n'
    )
    value["b"].pop()
    assert dumps(value, "toml") == (
        'a = 1\nb = [1, 2.5]\n\n[c]\nd = "x"\ne = []\n\n[[f]]\ng = true\nh = "0755"\n'
    )
    assert dumps({"run": "a\n  b\n"}, "yaml") == "run: |\n  a\n    b\n"
    for mode in ["yaml", "toml"]:
        assert pdumps(value, mode) + "\n" == dumps(value, mode)


def test_json_is_that_of_the_standard_library() -> None:
    source = random.Random(3)
    for _ in range(300):
        # Exponents are written `1e16` and not `1e+16`.
        value = json.loads(json.dumps(random_table(source)), parse_float=lambda text: 0.25)
        for sort_keys in [False, True]:
            options = {"sort_keys": sort_keys, "ensure_ascii": False}
            compact = json.dumps(value, separators=(",", ":"), **options)
            assert dumps(value, "json", sort_keys=sort_keys) == compact
            for indent in [0, 2, 4]:
                expected = json.dumps(value, indent=indent, **options)
                assert dumps(value, "json", indent=indent, sort_keys=sort_keys) == expected
    for mode in ["yaml", "toml"]:
        with pytest.raises(ValueError, match="indent"):
            dumps({}, mode, indent=2)


def test_json_is_that_of_orjson() -> None:
    zone = timezone(timedelta(hours=-3))
    known = [
        Holder(value=[Holder(1)]), Level.LOW, Level.PAIR, UUID(int=7), math.nan, -math.inf, 1e16,
        1e-7, -0.0, (1, 2), datetime(2026, 1, 2, 3, 4, 5, 6), datetime(2026, 1, 2, tzinfo=zone),
        date(2026, 1, 2), time(10, 30), "\x00\x1f\x7f/é\u2028🎉", {"a": {}, "b": []}, None, True,
    ]  # fmt: skip
    assert dumps(known, "json") == orjson.dumps(known).decode()
    assert dumps(known, "json", indent=2) == orjson.dumps(known, option=orjson.OPT_INDENT_2).decode()

    def convert(item: object) -> object:
        return {item.real} if isinstance(item, complex) else sorted(item)

    assert dumps([2j], "json", default=convert) == orjson.dumps([2j], default=convert).decode()
    source = random.Random(5)
    for _ in range(500):
        value = json.loads(json.dumps(random_table(source)), parse_int=lambda text: 7)
        assert dumps(value, "json") == orjson.dumps(value).decode()
        by_key = orjson.dumps(value, option=orjson.OPT_SORT_KEYS).decode()
        assert dumps(value, "json", sort_keys=True) == by_key
    for mode in ["yaml", "toml"]:
        found = loads(dumps({"a": [Holder(1), Level.LOW, UUID(int=7)]}, mode), mode)
        assert found == {"a": [{"value": 1}, "low", str(UUID(int=7))]}


@pytest.mark.parametrize("mode", ["json", "yaml", "toml"])
def test_sorted_keys_and_defaults(mode: str) -> None:
    value = {"b": {"z": Decimal("1.5"), "y": 1}, "a": [Path("x"), {"d": 1, "c": {3}}]}

    def convert(item: object) -> object:
        return sorted(item) if isinstance(item, set) else str(item)

    for write in WRITERS:
        text = write(value, mode, sort_keys=True, default=convert)
        found = loads(text, mode)
        assert found == {"a": ["x", {"c": [3], "d": 1}], "b": {"y": 1, "z": "1.5"}}
        assert list(found) == ["a", "b"] and list(found["b"]) == ["y", "z"]
        assert write({"a": 1j}, mode, default=lambda item: Path("x") if item == 1j else str(item))
        with pytest.raises(TypeError, match="(Decimal|Path) can't be written"):
            write(value, mode)
        with pytest.raises(TypeError, match="default keeps returning"):
            write({"a": 1j}, mode, default=lambda item: object())
        with pytest.raises(ZeroDivisionError):
            write({"a": 1j}, mode, default=lambda item: 1 / 0)
        with pytest.raises(ValueError, match="nested"):
            write({"a": 1j}, mode, default=lambda item: [item])


def test_long_lists_take_one_line_per_item() -> None:
    for mode in ["json", "toml"]:
        lines = pdumps({"a": ["word"] * 40}, mode).splitlines()
        assert len(lines) >= 42 and max(map(len, lines)) < 80
    assert "\n" not in dumps({"a": ["word"] * 40}, "json")


def test_toml_tables() -> None:
    value = {
        "tool": {"x": {"y": {"z": 1}}, "k": 1},
        "a b": {"é.": {}},
        "bin": [{"n": 1, "sub": {"m": 2}, "list": [{"o": 3}]}, {}],
        "mixed": [1, {"a": {"b": [1, {"c": 2}]}}, [[]]],
        "last": 1,
    }
    text = dumps(value, "toml")
    assert tomllib.loads(text) == loads(text, "toml") == value
    assert "[tool.x.y]" in text and "[tool.x]\n" not in text
    assert dumps({}, "toml") == ""


@pytest.mark.parametrize("write", WRITERS)
@pytest.mark.parametrize("text", TEXTS)
def test_text_reads_back_everywhere(write, text: str) -> None:
    value = {"v": text, text: [text, {text: text}], "last": [[text], text]}
    assert json.loads(write(value, "json")) == loads(write(value, "json"), "json") == value
    assert tomllib.loads(write(value, "toml")) == loads(write(value, "toml"), "toml") == value
    written = dumps(value, "yaml")
    assert loads(written, "yaml") == value
    assert yaml.safe_load(written) == value, written
    assert loads(dumps(text, "yaml"), "yaml") == yaml.safe_load(dumps(text, "yaml")) == text


def random_value(source: random.Random, depth: int = 0) -> object:
    kind = source.randrange(9 if depth < 4 else 6)
    if kind < 2:
        return source.choice(TEXTS)
    if kind == 2:
        return source.choice([0, -1, 2**63, -(2**63), 2**64, source.getrandbits(40)])
    if kind == 3:
        return source.choice([0.0, -0.5, 1e16, 1e-7, 1.5e300, 5e-324, source.random(), 100.0])
    if kind == 4:
        return source.random() < 0.5
    if kind == 5:
        return "".join(source.choices("ab \n:#-'\"\\\t,[]{}é🎉|>%@&*!?0.", k=source.randrange(12)))
    if kind < 7:
        return [random_value(source, depth + 1) for _ in range(source.randrange(4))]
    return random_table(source, depth + 1)


def random_table(source: random.Random, depth: int = 0) -> dict[str, object]:
    return {source.choice(TEXTS): random_value(source, depth) for _ in range(source.randrange(5))}


def test_random_values_read_back() -> None:
    source = random.Random(7)
    for _ in range(3_000):
        value = random_table(source)
        for write in WRITERS:
            assert json.loads(write(value, "json")) == value
            assert tomllib.loads(write(value, "toml")) == value
            assert loads(write(value, "toml"), "toml") == value
        written = dumps(value, "yaml")
        assert loads(written, "yaml") == yaml.safe_load(written) == value, written


def test_scalars() -> None:
    zone = timezone(timedelta(hours=5, minutes=30))
    dates = {
        "a": datetime(2026, 12, 29, 10, 0, 5, 120, zone),
        "b": datetime(2026, 1, 2, tzinfo=timezone.utc),
        "c": datetime(2026, 1, 2),
        "d": date(26, 1, 2),
        "e": time(10, 30),
    }
    assert loads(dumps(dates, "toml"), "toml") == dates
    as_text = {key: value.isoformat() for key, value in dates.items()}
    assert loads(dumps(dates, "json"), "json") == loads(dumps(dates, "yaml"), "yaml") == as_text
    assert yaml.safe_load(dumps({"c": dates["c"]}, "yaml")) == {"c": dates["c"]}

    assert loads(dumps({"a": b"\x00\xff"}, "yaml"), "yaml") == {"a": b"\x00\xff"}
    for mode in ["yaml", "toml"]:
        found = loads(dumps({"a": [math.inf, -math.inf, math.nan]}, mode), mode)["a"]
        assert found[:2] == [math.inf, -math.inf] and math.isnan(found[2])
    for number in [1e16, 1e-7, 1.5e300, 1.0, -0.0]:
        assert repr(yaml.safe_load(dumps(number, "yaml"))) == repr(number)
        assert repr(json.loads(dumps(number, "json"))) == repr(number)
    assert dumps(10**40, "json") == str(10**40)


def test_subclasses_tuples_and_keys_that_are_not_text() -> None:
    class Color(enum.IntEnum):
        RED = 2**70

    class Name(enum.StrEnum):
        ADA = "ada"

    value = OrderedDict(a=(1, (2,)), b=Color.RED, c=Name.ADA)
    assert dumps(value, "json") == f'{{"a":[1,[2]],"b":{2**70},"c":"ada"}}'
    keys = {200: 1, 1.5: 2, True: 3, None: 4}
    assert dumps(keys, "json") == json.dumps(keys, separators=(",", ":"))
    assert dumps(keys, "yaml") == "200: 1\n1.5: 2\ntrue: 3\nnull: 4\n"
    assert loads(dumps({200: 1}, "toml"), "toml") == {"200": 1}


@pytest.mark.parametrize("write", WRITERS)
def test_what_a_format_cannot_hold_is_an_error(write) -> None:
    for value, mode in [
        ({1, 2}, "json"), (object(), "yaml"), ([1], "toml"), ({(1,): 1}, "json"),
    ]:  # fmt: skip
        with pytest.raises(TypeError):
            write(value, mode)
    odd = timezone(timedelta(seconds=30))
    for value, mode in [
        (b"a", "json"), ({"a": b"a"}, "toml"),
        ({"a": None}, "toml"), ({"a": [None]}, "toml"), ({"a": time(1, tzinfo=odd)}, "toml"),
        ({"a": datetime(2026, 1, 1, tzinfo=odd)}, "toml"),
    ]:  # fmt: skip
        with pytest.raises(ValueError):
            write(value, mode)
    with pytest.raises(UnicodeEncodeError):
        write("\ud800", "json")
    with pytest.raises(ValueError):
        write({}, "xml")


@pytest.mark.parametrize("write", WRITERS)
@pytest.mark.parametrize("mode, most", [("json", 127), ("yaml", 512), ("toml", 256)])
def test_nesting_is_limited_to_what_loads_reads(write, mode: str, most: int) -> None:
    for child in [lambda value: {"a": value}, lambda value: {"a": [value]}]:
        value: dict[str, object] = {}
        depth = 1
        while depth < most - 1:
            value, depth = child(value), depth + (1 if child({})["a"] == {} else 2)
        assert loads(write(value, mode), mode) == value
        with pytest.raises(ValueError, match="nested"):
            write(child(child(child(value))), mode)
    itself: dict[str, object] = {}
    itself["a"] = [itself, itself]
    with pytest.raises(ValueError, match="contains itself"):
        write(itself, mode)


def test_pdumps_colors(monkeypatch: pytest.MonkeyPatch) -> None:
    for name in ["NO_COLOR", "FORCE_COLOR", "CLICOLOR", "CLICOLOR_FORCE", "COLORTERM"]:
        monkeypatch.delenv(name, raising=False)
    monkeypatch.setenv("TERM", "xterm")
    assert "\x1b" not in pdumps(SERVICE, "json")
    monkeypatch.setenv("FORCE_COLOR", "1")
    for mode in ["json", "yaml", "toml"]:
        painted = pdumps(SERVICE, mode)
        monkeypatch.delenv("FORCE_COLOR")
        assert re.sub("\x1b\\[[0-9;]*m", "", painted) == pdumps(SERVICE, mode)
        monkeypatch.setenv("FORCE_COLOR", "1")
        assert "\x1b[33m8080\x1b[0m" in painted and "\x1b[36mfalse\x1b[0m" in painted
        assert "\x1b" not in dumps(SERVICE, mode)
    monkeypatch.setenv("NO_COLOR", "1")
    assert "\x1b" not in pdumps(SERVICE, "json")
    monkeypatch.setattr(sys, "stdout", None)
    assert byteseek.pdumps({"a": 1}, "yaml") == "a: 1"
