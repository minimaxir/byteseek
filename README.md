# byteseek

> [!WARNING]
> This project is being open-sourced earlier than typical in order to transparently demonstrate the power of Opus 5.5/Fable 5.2 in creating software which is faster than state-of-the-art implementations. It has not been fully tested on robust real-world data...yet.

byteseek is modern reimplementation of `grep` for logs, code, and structured data, with a command-line tool that is a drop-in replacement for most of [ripgrep](https://github.com/BurntSushi/ripgrep) at faster speeds with a few more fancy tools.

![](docs/default.png)

`byteseek` can also parse JSON, YAML, and TOML files and search them by [jq](https://jqlang.org)-style path, by value, or with predicates such as `$.payload.latency_ms > 1000`.

![](docs/json.png)

For humans, byteseek has `-p/--pretty` output options which provide more semantic context and accessible coloring to the output, making it much easier to process at-a-glance.

![](docs/pretty.png)

![](docs/predicates.png)

More useful features of `byteseek`:

- **Fuzzy matching** with `-k/--max-errors`, which finds text within N typos (insertions, deletions, or substitutions) of a pattern. For example, searching for `timeout` at `-k 1` also catches `timout`.
- **Boolean queries** with `--query`, which select lines that contain every required term in any order such as `'ERROR AND payments AND NOT retrying'`.
- **Python bindings** with full type hints that release the GIL while searching which allows searches from multiple threads run in parallel. See the [Jupyter Notebook](notebooks/byteseek_demo.ipynb) for more demos.
- **Strong performance** at a low memory footprint: on ripgrep's own benchmark corpora, the `byteseek` CLI is 1.1x to 7.5x faster than `rg` end to end with about half of its peak memory, and the Python bindings significantly surpassing optimized packages in this domain such as [pyahocorasick](https://github.com/WojciechMula/pyahocorasick) and [orjson](https://github.com/ijl/orjson). ([Benchmarks](#performance))

## Installation

The CLI installs [from crates.io](https://crates.io/crates/byteseek) with Cargo (Rust 1.96+):

```sh
cargo install byteseek
```

In Python, [from PyPI](https://pypi.org/project/byteseek/):

```sh
pip3 install byteseek
```

```sh
uv pip install byteseek
```

The Python package also installs the full `byteseek` command line, compiled into the package itself, so `byteseek` (or `python -m byteseek`) works without Cargo and takes the same flags as the native binary.

Precompiled CLI binaries are also available for each platform [under their corresponding Release](https://github.com/minimaxir/byteseek/releases).

## Usage

Run `byteseek` with a pattern to search every file under the current directory, skipping hidden files, binary files, and anything matched by a `.gitignore`. Patterns are regular expressions, as in `ripgrep`, and `-F` searches for them literally. Most `ripgrep` commands work unchanged, including `-e/-f` for multiple patterns, `-i/-S` for case, `-w/-x` for whole words and lines, `-A/-B/-C` for context, `-c/-l/-o` for counts, files, and matches, `-g/-t` for globs and file types, `-U` for matches that span lines, `-r` for replacements, `--files` to list what would be searched, and `--column/--vimgrep/--json/-0` for editors and scripts. UTF-16 files are decoded, `-E` names any other encoding, and `-z` searches compressed files. PCRE2 patterns (`-P`) and preprocessors (`--pre`) are not supported. `--sort recent` orders plain output by the file's last Git commit/last modified and `--sort path` orders it by path, as in `rg`.

```sh
byteseek -e Claude src
```

```sh
byteseek -i -e Claude -e GPT src
```

```sh
byteseek -n "fn \w+_path" src
```

The output is similar to `ripgrep/rg`'s.

For a large repository that you search often, `--index` remembers which text its files hold, so later searches only open the files that may match or have changed. The output stays the same. In the Linux kernel source, a search for `mutex_lock` takes 0.2 seconds instead of 1 second for both `byteseek` without it and `rg`:

```sh
byteseek --index mutex_lock
```

The first search with `--index` reads every file and takes two to three times as long. `--index` has no effect on Windows.

### Where the Index Is Kept

Searches without `--index` neither read nor write an index, and nothing runs between searches. With it, each Git repository, or each searched directory outside of one, has one index file in your cache directory:

- macOS: `~/Library/Caches/byteseek`
- Linux: `~/.cache/byteseek`
- `$XDG_CACHE_HOME/byteseek` on both, if that variable is set

An index takes about 7% of the size of the files. It holds a fingerprint of the three-byte sequences in each file instead of its text, and only your user can read it.

- **Changes:** every search compares each file's size and timestamps with the index, and searches new and changed files as usual. Text that a program writes through a memory map is only noticed once the system updates the file's modification time, which can take a while.
- **Updates:** the index is written again once more than 1 in 64 files are new or changed. A file edited in place, such as an active log, first has to stay unchanged for 10 minutes. Files over 64 MB are never indexed.
- **Cleanup:** when an index is written, those that no search has used for 30 days are deleted, such as those of repositories that you deleted or moved. You can delete any index at any time: the next search with `--index` builds it again.

## Structured Search

A pattern starting with `$.` or `$[` parses each file as a document in the format its extension names: `.json`, `.jsonl`, or `.ndjson` for JSON, `.yaml` or `.yml` for YAML, and `.toml` for TOML. `--parse json`, `--parse yaml`, or `--parse toml` picks the format instead. Stdin and files given by name need no `--parse` when they hold JSON, so `kubectl get pods -o json | byteseek '$.items[*].metadata.name'` works.

![](docs/json.png)

Every pattern then matches one of three ways:

- Plain text matches inside scalar values, such as `failed`.
- A pattern starting with `$` matches a path from the document's root, such as `$.replicas`, or a path with the value written after an `=` without spaces, such as `$.service=payments`. `[*]` stands for any index, `.*` for any key, and `..` for any depth, as in `$.items[*].name` or `$..image`.
- A predicate compares values with `==` (or `=` with spaces around it), `!=`, `>`, `>=`, `<`, `<=`, `BETWEEN 100 AND 1000`, or the regular expression operators `=~` and `!~`, and clauses join with `AND` and `OR`, where `AND` binds first. A predicate's path matches at any depth and its clauses must hold within the same object, so `$.payload.latency_ms > 1000` checks every event's `payload`.

Predicates compare numbers, strings, booleans, dates, and RFC 3339 timestamps, and skip values that are null or of another type; `--strict` makes those an error instead. A quoted literal is always a string or a timestamp, so `== "2018"` matches the string `"2018"` and not the number `2018`.

JSON Lines are searched like `jq` reads them: each value, on one line or several, is its own document whose paths start at `$` so a log with one event per line can be filtered with `'$.level == "error" AND $.latency_ms > 1000'`. Lines that aren't valid JSON are reported and the rest are still searched, even if the first line is cut or isn't JSON. In YAML files with several documents, paths start at each document and are printed with its index, such as `$[1].kind`.

## Pretty Output

`-p/--pretty` is opt-in as its layout differs from `ripgrep`'s and it is optimized for better human readability. Matches are marked in a color per pattern, and in JSON/YAML/TOML searches the part that matched is marked: the key for a path, and the value for a value or predicate.

The colors are fitted to the terminal: byteseek asks it for its background and text colors, then keeps text readable on them. Terminals that don't answer get their own palette, and `NO_COLOR` leaves bold and inverse video. A bar runs beside each line that matched, in the color of its first match, so lines that wrap stay together and context can be told apart without color too.

On a terminal, lines that are too long wrap. Only those of more than 640 columns are cut, as in minified files: they keep their start, their end, and the first match of each pattern with what is around it, and `-M 0` shows them whole. Escapes that color a log are left out, so that they don't mix with the colors of matches. With several patterns, each is counted wherever it matches, also inside another's match.

In structured searches, values of the same object make a row of a table, so a predicate such as `'$.level == "error" AND $.latency_ms > 1000'` shows every field it compares.

#### JSON

![](docs/json-pretty.png)

#### YAML

![](docs/yaml-pretty.png)

#### TOML

![](docs/toml-pretty.png)

## Reports

`--report` sums up a search in tables instead of printing its matches, such as which files could panic, or why pods keep failing:

![](docs/report.png)

By default it lists the files with the most matches, and the patterns if there are several:

```sh
byteseek --report -e ERROR -e WARN logs
```

`--report=` chooses the tables, separated by commas:

| Table | Shows |
|---|---|
| `files` | Files with the most matches |
| `dirs` | Directories with the most matches |
| `patterns` | Matches of each pattern, and how many files have them |
| `compare` | Matches of each pattern in the top files |
| `cooccur` | How many files each pair of patterns shares |
| `paths` | Paths in JSON/YAML/TOML with the most matches |
| `values=PATH` | The most frequent values at a path in JSON/YAML/TOML |

`--top` sets how many rows each table has. `values=` groups equal values whether or not their files quote them, and takes the value that a YAML alias stands for:

```sh
byteseek '--report=values=$.spec.replicas' '$.spec.replicas' k8s
```

## Fuzzy and Boolean Predicate Search

`-k N` also matches text within N edits of each pattern which catches typos and OCR errors that an exact search misses. Edits are counted in UTF-8 bytes, so another letter in place of `é` or `ж` can take 2 and another character in place of `日` up to 3. `--query` treats each pattern as a boolean query over the terms in a line, in any order, and highlights the terms that made the line match:

![](docs/fuzzy.png)

## Searcher APIs

### Python

A `Searcher` compiles its patterns once and searches strings, files, or whole directories. Match offsets are UTF-8 byte offsets, and `pattern_index` says which pattern matched.

```py3
from pathlib import Path

from byteseek import CaseMode, SearchConfig, Searcher

searcher = Searcher(["error", "timeout"], SearchConfig(case_mode=CaseMode.ASCII_INSENSITIVE))

text = Path("logs/worker.log").read_text()
for line in searcher.find_lines(text):
    print(line.line_number, line.line)

searcher.count(text)  # 3
searcher.contains("all good")  # False

for result in searcher.find_path("src"):
    print(result.path, len(result.matches))
```

In a directory, `find_path` skips hidden, binary, and `.gitignore`d files unless `SearchConfig` says otherwise. Patterns are literal text unless you set `regex=True` or `boolean_queries=True`. Other options include `whole_word`, `max_matches`, and `max_edit_distance` for fuzzy matching. Enum options also accept their string values, such as `structured_mode="json"`. For structured search, set `structured_mode`:

```py3
from byteseek import SearchConfig, Searcher, StructuredMode

events = Searcher(
    ["failed", "$.payload.latency_ms > 1000"],
    SearchConfig(structured_mode=StructuredMode.JSON),
)
for result in events.find_structured_path("data"):
    for match in result.matches:
        print(match.path, match.node_text)
```

```
$.events[1].payload.latency_ms 3011
$.events[1].payload.status "failed"
$.events[4].payload.latency_ms 2200
$.events[4].payload.status "failed"
```

#### Loading and reading structured values

`byteseek.loads(data, mode)` parses one complete JSON, YAML, or TOML document; `mode` is `json`, `yaml`, or `toml`. `data` can be `str`, `bytes`, `bytearray`, or `memoryview`; byte input must be UTF-8. It returns the root value: objects and tables become `dict`s, arrays become `list`s, and scalars become their Python values. TOML input returns a `dict`; YAML input must contain one document.

Values can be nested 127 levels deep in JSON, 512 in YAML, and 256 in TOML. Deeper documents raise `SearchError`.

```py3
import byteseek

documents = [
    ("json", b'{"count": 2}'),
    ("yaml", b"count: 2\n"),
    ("toml", b"count = 2\n"),
]
for mode, data in documents:
    assert byteseek.loads(data, mode) == {"count": 2}

raw = b'{"count": 2}'
assert byteseek.loads(raw.decode(), "json") == {"count": 2}
assert byteseek.loads(bytearray(raw), "json") == {"count": 2}
assert byteseek.loads(memoryview(raw), "json") == {"count": 2}
```

Searches with `structured_mode="json"` also read JSON Lines; `loads` reads one document only.

If a JSON object repeats a key, `loads` keeps the last value, as Python's `json` does. JSON strings with half of a surrogate pair, such as `"\ud800"`, are rejected. To load small JSON, YAML, and TOML documents quickly, byteseek remembers up to 1,024 object or mapping keys of at most 64 bytes until the process ends, also from invalid documents; values are never kept. (orjson does the same with 2,048.)

`Searcher.find_structured_values(data)` accepts the same `str`, `bytes`, `bytearray`, and `memoryview` inputs and returns a list of values rather than match objects:

```py3
from byteseek import SearchConfig, Searcher

searcher = Searcher("$.count > 0", SearchConfig(structured_mode="json"))
assert searcher.find_structured_values(b'{"count": 2}') == [2]
```

Invalid JSON raises `SearchError` wherever it is in the document, and so do JSON objects that repeat a key, unlike in `loads`. In JSON Lines, documents after `max_matches` is reached may not be read. `find_structured`, `find`, and `count` don't check the parts of a JSON document that a path without wildcards skips.

With `objects=True`, comparison patterns return the objects that contain a match, each once and in document order, up to `max_matches`. Every pattern must be a comparison, and strict predicate-error handling is not supported. YAML streams are always read completely, so an error in a later document is raised even after `max_matches` is reached.

```py3
from byteseek import SearchConfig, Searcher

documents = [
    ("json", b'{"count": 2}'),
    ("yaml", b"count: 2\n"),
    ("toml", b"count = 2\n"),
]
for mode, data in documents:
    searcher = Searcher("$.count > 0", SearchConfig(structured_mode=mode))
    assert searcher.find_structured_values(data, objects=True) == [{"count": 2}]
```

Invalid UTF-8 and invalid documents raise `byteseek.SearchError`, a `ValueError` with location information. Invalid patterns or options raise `ValueError`. JSON integers beyond 64 bits become floats, and JSON and YAML timestamps remain strings. YAML aliases are independent copies, unknown tags are ignored, `!!binary` becomes `bytes`, merges are applied, and integers retain arbitrary precision. In YAML, `0755` is `755`, while `0o755` is `493`; `yes`, `no`, `on`, and `off` are booleans, and keys are always text. TOML dates and times become `datetime`, `date`, or `time` objects, truncated to microseconds.

#### Writing structured values

`byteseek.dumps(value, mode)` writes a value as a JSON, YAML, or TOML document and returns it as a `str`, like `json.dumps`. It has the same `indent`, `sort_keys`, and `default` options, and like `orjson.dumps` it also writes dataclasses, enum members, UUIDs, dates, and times:

```py3
from decimal import Decimal
from pathlib import Path

import byteseek

config = byteseek.loads('name = "api"\nports = [80, 443]\n', "toml")
assert byteseek.dumps(config, "json") == '{"name":"api","ports":[80,443]}'
assert byteseek.dumps(config, "yaml") == "name: api\nports:\n  - 80\n  - 443\n"

with open("config.json", "w", encoding="utf-8") as file:
    file.write(byteseek.dumps(config, "json", indent=2, sort_keys=True))

# `default` turns other types into ones that can be written.
byteseek.dumps({"path": Path("a.txt"), "price": Decimal("1.50")}, "yaml", default=str)
```

`loads` reads back what `dumps` writes, except that tuples become lists, keys become text, and dates and times become text in JSON and YAML. As with orjson, JSON has no spaces unless it is indented, text is not escaped to ASCII, and NaN becomes `null`. YAML quotes text that a parser could take for something else, such as `"no"` or `"0755"`, and keeps text of several lines as such. `indent` is only for JSON. What a format can't hold is an error, such as `None` in TOML.

`byteseek.pdumps(value, mode)` does the same for `print`. On a terminal, it has the look of the command line's `--pretty`; elsewhere, it has no colors:

```py3
print(byteseek.pdumps(config, "json"))
```

View the [Jupyter Notebook](notebooks/byteseek_demo.ipynb) for more examples.

### Rust

The same `Searcher` is available as a Rust library. Turning off the default `cli` feature leaves out the command-line tool's dependencies:

```toml
[dependencies]
byteseek = { version = "0.1", default-features = false }
```

```rust
use byteseek::{CaseMode, SearchConfig, Searcher};

let config = SearchConfig::builder()
    .case_mode(CaseMode::AsciiInsensitive)
    .build();
let searcher = Searcher::new(["error", "timeout"], config)?;

for line in searcher.find_lines(&text) {
    println!("{}: {}", line.line_number, line.line);
}

let report = searcher.report_path("logs")?;
println!("{}", report.render_top_files_table(10));
```

`find_structured_values` reads the JSON, YAML, or TOML values that a pattern matches into any type that implements serde's `Deserialize`:

```rust
use byteseek::{SearchConfig, Searcher, StructuredMode};

let config = SearchConfig::builder()
    .structured_mode(Some(StructuredMode::Json))
    .build();
let searcher = Searcher::new(["$.users[*].name"], config)?;

let names: Vec<String> = searcher.find_structured_values(r#"{"users": [{"name": "Ada"}]}"#)?;
```

It searches documents of about 1 MiB and more on several threads. For smaller ones, deserializing the whole document with `serde_json` into a type that names only the needed fields is often faster.

Invalid JSON, YAML, and TOML is an error wherever it is in the document, and so are repeated mapping keys. In YAML, a `String` also accepts unquoted numbers and booleans as they are written, so `version: 3.10` gives `"3.10"`. YAML aliases are copied within the document's expansion limit; integers outside `i128`/`u128` are errors. `find` and `count` don't check the parts of a document that a path without wildcards skips.

## Performance

These results are for ripgrep's own [benchsuite](https://github.com/BurntSushi/ripgrep/tree/master/benchsuite) searches on its English subtitles corpus, comparing the `byteseek` and `rg` (16.0.0) command-line tools end to end on an Apple M3 Pro: each run starts a process, reads the file, and writes a count of matching lines.

![](docs/cli_speedup-light.min.svg)

See [BENCHMARKS.md](BENCHMARKS.md) for absolute timings and Python comparisons.

## AI Disclosure

`byteseek` was mostly made using Claude Opus 5.5 and Fable 5.2 with quality checks and balances as an experiment into how far an agent can push a search engine's performance against `ripgrep`, one of the most heavily optimized command-line tools there is.

For any Issues and Pull Requests that are submitted to this repo (particularly by agents), please manually review the output and ensure any suggestions and changes are high signal and precisely scoped: both a) low-effort PRs that cause more problems than they solve and b) nontechnical discussions about the use of agentic development may be closed without comment.

## Miscellaneous Notes

- The terminal screenshots were made using [vhs](https://github.com/charmbracelet/vhs) with an additional postprocessing step that crops each screenshot to only its text. The tapes are available in the [demo folder](/demo).

## To Be Added

- More tests with real-world data
- More feature parity with ripgrep (still deciding on which important features are NYI)

## Maintainer/Creator

Max Woolf ([@minimaxir](https://minimaxir.com))

_Max's open-source projects are supported by his [Patreon](https://www.patreon.com/minimaxir) and [GitHub Sponsors](https://github.com/sponsors/minimaxir). If you found this project helpful, any monetary contributions to the Patreon are appreciated and will be put to good creative use._

## License

MIT

The MIT LICENSE for ripgrep is also included as its base design and benchmarking suite were used for calibration: no library code from ripgrep is intentionally implemented.
