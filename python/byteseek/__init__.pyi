from __future__ import annotations

from collections.abc import Callable, Iterable
from datetime import date, datetime, time
from os import PathLike
from typing import Any, ClassVar, Literal, TypeAlias, final

from ._enums import CaseMode as CaseMode
from ._enums import PathOrder as PathOrder
from ._enums import StructuredMatchKind as StructuredMatchKind
from ._enums import StructuredMode as StructuredMode
from ._enums import StructuredPredicateHandling as StructuredPredicateHandling

# What `StructuredMatch.value()` returns. Only TOML has dates and times; JSON and YAML
# timestamps stay strings.
_StructuredValue: TypeAlias = (
    None
    | bool
    | int
    | float
    | str
    | bytes
    | datetime
    | date
    | time
    | list[_StructuredValue]
    | dict[str, _StructuredValue]
)

# Enum options also take their members' string values.
_CaseMode: TypeAlias = CaseMode | Literal["sensitive", "ascii_insensitive"]
_PathOrder: TypeAlias = PathOrder | Literal["discovery", "path"]
_StructuredMode: TypeAlias = StructuredMode | Literal["json", "yaml", "toml"]
_StructuredPredicateHandling: TypeAlias = StructuredPredicateHandling | Literal["ignore", "error"]
_TextInput: TypeAlias = str | bytes | bytearray | memoryview

# Result objects are created by `Searcher` only; direct construction raises `TypeError`. They are
# read-only, pickle, compare and hash by their fields, and support `match` statements by those
# fields in order.

@final
class Match:
    """One match. `start` and `end` are UTF-8 byte offsets into the searched text, not
    `str` indices: slice `text.encode()[match.start:match.end]` for non-ASCII text."""

    __match_args__ = ("start", "end", "pattern_index")
    @property
    def start(self) -> int:
        """Byte offset where the match starts."""
    @property
    def end(self) -> int:
        """Byte offset just past the match's end."""
    @property
    def pattern_index(self) -> int:
        """Position in `Searcher.patterns` of the pattern that matched."""
    def __hash__(self) -> int: ...

@final
class LineMatch:
    """A line holding at least one match. Offsets in `matches` are UTF-8 byte offsets
    into `line`."""

    __match_args__ = ("line_number", "line", "matches")
    @property
    def line_number(self) -> int:
        """The line's 1-based number."""
    @property
    def line(self) -> str:
        """The line without its line ending."""
    @property
    def matches(self) -> tuple[Match, ...]:
        """The matches, in the order they were found."""
    def __hash__(self) -> int: ...

@final
class FileMatchResult:
    """The matches in one file. Offsets in `matches` are UTF-8 byte offsets into the file."""

    __match_args__ = ("path", "matches")
    @property
    def path(self) -> str:
        """The file's path, decoded as `os.fsdecode` does."""
    @property
    def matches(self) -> tuple[Match, ...]:
        """The matches, in the order they were found."""
    def __hash__(self) -> int: ...

@final
class StructuredMatch:
    """A structured match. `start` and `end` are UTF-8 byte offsets of `node_text` within
    the searched text or file."""

    __match_args__ = ("start", "end", "pattern_index", "path", "node_text", "match_kind")
    @property
    def start(self) -> int:
        """Byte offset where `node_text` starts."""
    @property
    def end(self) -> int:
        """Byte offset just past the end of `node_text`."""
    @property
    def pattern_index(self) -> int:
        """Position in `Searcher.patterns` of the pattern that matched."""
    @property
    def path(self) -> str:
        """The jq-style path of the matched value, such as `$.events[1].status`."""
    @property
    def node_text(self) -> str:
        """The matched value exactly as the document writes it; `value()` reads it."""
    @property
    def match_kind(self) -> StructuredMatchKind:
        """How the pattern matched."""
    def __hash__(self) -> int: ...
    def value(self) -> _StructuredValue:
        """Reads `node_text` into the Python value it means, as byteseek's predicates read it.

        Objects, mappings, and tables become `dict`s with `str` keys in document order,
        and arrays and sequences become `list`s. YAML plain scalars follow byteseek's
        reading: `yes` and `on` are `True`, `~` is `None`, `0755` is the integer 755, and
        `1:30` is 90. TOML datetimes become `datetime`, `date`, or `time`, truncated to
        microseconds. JSON integers that fit in the signed or unsigned 64-bit ranges remain `int`;
        integers outside both ranges become `float` when representable, and out-of-range numbers
        are unreadable.

        Raises `ValueError` when the value cannot be read or its alias expansion is too large,
        JSON is nested more than 128 levels deep, or a TOML date or time Python can't hold,
        such as a leap second."""

@final
class StructuredFileMatchResult:
    """The structured matches in one file. Offsets in `matches` are UTF-8 byte offsets
    into the file."""

    __match_args__ = ("path", "matches")
    @property
    def path(self) -> str:
        """The file's path, decoded as `os.fsdecode` does."""
    @property
    def matches(self) -> tuple[StructuredMatch, ...]:
        """The matches, in the order they were found."""
    def __hash__(self) -> int: ...

@final
class SearchConfig:
    """Search options. Configs are immutable, and compare and hash by their options."""

    def __init__(
        self,
        *,
        case_mode: _CaseMode = CaseMode.SENSITIVE,
        regex: bool = False,
        boolean_queries: bool = False,
        whole_word: bool = False,
        overlapping: bool = False,
        ignore_gitignore: bool = False,
        hidden: bool = False,
        max_matches: int | None = None,
        max_edit_distance: int | None = None,
        structured_mode: _StructuredMode | None = None,
        structured_predicate_handling: _StructuredPredicateHandling = (
            StructuredPredicateHandling.IGNORE
        ),
        path_order: _PathOrder = PathOrder.DISCOVERY,
    ) -> None:
        """Creates a search configuration.

        * `case_mode` - How letter case matches.
        * `regex` - Read each pattern as a regular expression in the syntax of Rust's `regex`
          crate, which has no lookaround or backreferences. Matches stay within a line.
        * `boolean_queries` - Read each pattern as a query of terms joined with `AND`,
          `OR`, and `NOT`, which selects whole lines.
        * `whole_word` - Match only where a pattern isn't joined to word characters.
        * `overlapping` - Report matches that overlap one another.
        * `ignore_gitignore` - Search files that `.gitignore` rules exclude.
        * `hidden` - Search hidden files and directories too.
        * `max_matches` - Limit returned matches in each text or file. `find_lines` counts
          each line's matches apart, except for boolean queries and structured patterns.
        * `max_edit_distance` - Also match text within this many insertions, deletions,
          or substitutions of a pattern.
        * `structured_mode` - Parse texts and files as this format for structured search.
        * `structured_predicate_handling` - What predicates do with mistyped values.
        * `path_order` - The order directory searches return files in.

        Raises `ValueError` for an unknown enum value or a negative limit."""
    @property
    def case_mode(self) -> CaseMode:
        """How letter case matches."""
    @property
    def regex(self) -> bool:
        """Whether each pattern is a regular expression."""
    @property
    def boolean_queries(self) -> bool:
        """Whether each pattern is a boolean query that selects whole lines."""
    @property
    def whole_word(self) -> bool:
        """Whether matches must not be joined to word characters."""
    @property
    def overlapping(self) -> bool:
        """Whether matches may overlap one another."""
    @property
    def ignore_gitignore(self) -> bool:
        """Whether directory searches include files that `.gitignore` rules exclude."""
    @property
    def hidden(self) -> bool:
        """Whether directory searches include hidden files and directories."""
    @property
    def max_matches(self) -> int | None:
        """The most matches found in each text or file, or `None` for no limit."""
    @property
    def max_edit_distance(self) -> int | None:
        """The edits in UTF-8 bytes that fuzzy matching allows, or `None` for exact matching."""
    @property
    def structured_mode(self) -> StructuredMode | None:
        """The format structured searches parse, or `None` when they are off."""
    @property
    def structured_predicate_handling(self) -> StructuredPredicateHandling:
        """What structured predicates do with values of the wrong type."""
    @property
    def path_order(self) -> PathOrder:
        """The order directory searches return files in."""
    def __hash__(self) -> int: ...
    def __getnewargs_ex__(self) -> tuple[tuple[()], dict[str, Any]]: ...

class SearchError(ValueError):
    """Raised for invalid search patterns, unreadable searched input, or structured parse
    errors."""

def loads(data: _TextInput, mode: _StructuredMode) -> _StructuredValue:
    """Parses one complete document and returns its root value.

    Objects, mappings, tables, arrays, sequences, and scalars become their Python values. YAML
    plain scalars use the reading rules described by `StructuredMatch.value()`. A leading UTF-8
    byte order mark is ignored.

    To load small JSON documents quickly, byteseek remembers up to 1,024 object keys of at
    most 64 bytes until the process ends, also from invalid documents; values are never kept.
    (orjson does the same with 2,048.)

    Raises `SearchError` when byte input is not valid UTF-8, the document cannot be parsed, or a
    JSON number is out of range. YAML input must contain one document; TOML input returns a `dict`. Value conversion can
    raise `ValueError`. A Python `str` containing a lone surrogate raises `UnicodeEncodeError`."""

def dumps(
    value: Any,
    mode: _StructuredMode,
    *,
    indent: int | None = None,
    sort_keys: bool = False,
    default: Callable[[Any], Any] | None = None,
) -> str:
    """Writes a value as a JSON, YAML, or TOML document, which `loads` reads back.

    The options are those of `json.dumps`: `indent` puts each JSON entry on a line of its own,
    `sort_keys` writes keys in order, and `default` is called with a value of a type that isn't
    supported and returns one to write instead, such as `default=str`. As in orjson, JSON
    without `indent` has no spaces, text is not escaped to ASCII, and NaN becomes `null`.

    YAML quotes text that some parser could take for something else, and keeps the lines of
    text that has several. TOML puts tables after the other values of their table.

    Tuples become lists, and keys that are numbers, booleans, or `None` become text. Dates and
    times become text in JSON, dataclasses become their public fields, enum members their
    values, and UUIDs text. `bytes` can only be written as YAML. Raises `TypeError` for other
    types, and `ValueError` for what a format can't hold, such as `None` in TOML, and for
    values that contain themselves or are nested deeper than `loads` reads."""

def pdumps(
    value: Any,
    mode: _StructuredMode,
    *,
    sort_keys: bool = False,
    default: Callable[[Any], Any] | None = None,
) -> str:
    """Like `dumps`, but laid out for `print`: JSON is indented, short lists stay on one line,
    and there is no line break at the end.

    If `sys.stdout` is a terminal, keys, numbers, and words such as `true` get the look that
    the command line's `--pretty` has there, fitted to the terminal's background, so use
    `dumps` for files. `NO_COLOR` and `FORCE_COLOR` are respected. Raises the same errors as
    `dumps`."""

@final
class Searcher:
    """Compiled search patterns, reused for every search of strings, files, or directories.
    Searchers compare by their patterns and options, and hash by their patterns.

    Searches release the GIL, so threads can search at once. Search methods raise
    `SearchError` for structured parse errors; reading a match value can raise `ValueError`.
    Python `str` input containing a lone surrogate raises `UnicodeEncodeError`."""

    def __init__(self, patterns: str | Iterable[str], config: SearchConfig | None = None) -> None:
        """Compiles `patterns`, a string or an iterable of strings, with `config`.

        Raises `SearchError` when there are no patterns, a pattern is empty, or a pattern
        isn't valid for the configured mode. A pattern containing a lone surrogate raises
        `UnicodeEncodeError`."""
    @property
    def patterns(self) -> tuple[str, ...]:
        """The patterns as a tuple, in the order `pattern_index` counts them."""
    @property
    def config(self) -> SearchConfig:
        """The options the patterns were compiled with."""
    def __hash__(self) -> int: ...
    def __getnewargs__(self) -> tuple[tuple[str, ...], SearchConfig]: ...
    def find(self, text: str) -> list[Match]:
        """Returns matches in `text`, in order, up to `max_matches`."""
    def find_first(self, text: str) -> Match | None:
        """Returns the first match in `text`, or `None`."""
    def contains(self, text: str) -> bool:
        """Returns whether any pattern matches in `text`."""
    def count(self, text: str) -> int:
        """Returns the number of matches in `text`."""
    def find_lines(self, text: str, *, parallel: bool = False) -> list[LineMatch]:
        """Returns each line of `text` that holds a match, with its matches.

        With `parallel`, large texts are searched on several threads; the lines are the
        same either way."""
    def find_path(self, path: str | PathLike[str]) -> list[FileMatchResult]:
        """Searches a file, or every file under a directory. During directory traversal, skips
        hidden, non-UTF-8, NUL-containing, and `.gitignore`-excluded files by default. A directly
        named file bypasses directory filtering. Returns one result per file with a match.

        Files under a directory that are not valid UTF-8 count as binary; a path naming such
        a file raises `SearchError`, as does any file without read permission. Raises
        `FileNotFoundError` when `path` doesn't exist."""
    def find_structured(self, text: _TextInput) -> list[StructuredMatch]:
        """Parses `text` in the configured structured format and returns matches in document
        order, up to `max_matches`.

        Raises `SearchError` when structured mode is off or a structured parse error occurs."""
    def find_structured_values(self, text: _TextInput, *, objects: bool = False) -> list[_StructuredValue]:
        """Returns the Python values of the structured matches, up to `max_matches`.

        With `objects=True`, every pattern must be a comparison and strict predicate errors are
        unsupported. Each containing object or array is returned once in document order for JSON,
        YAML, and TOML, up to `max_matches`. YAML streams are parsed completely before the limit
        applies, and JSON Lines can be read beyond it, so later errors may be raised; a zero JSON
        Lines limit can return before parsing. Raises the same errors as `find_structured` and
        `StructuredMatch.value()`."""
    def find_structured_path(self, path: str | PathLike[str]) -> list[StructuredFileMatchResult]:
        """Parses a file in the configured structured format, or every file under a directory
        whose extension names that format, and returns one result per file with a match.

        During directory traversal, files are skipped as `find_path` skips them. Raises
        `SearchError` for a structured parse error or a file that can't be read, and
        `FileNotFoundError` when `path` doesn't exist."""
