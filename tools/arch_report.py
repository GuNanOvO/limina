#!/usr/bin/env python3
"""Read-only architecture size report and budget ratchet for Limina.

Usage:
    python3 tools/arch_report.py            # human-readable report
    python3 tools/arch_report.py --json     # machine-readable report
    python3 tools/arch_report.py --check    # exit non-zero if a budgeted metric exceeds its limit
    python3 tools/arch_report.py --check --budget path/to/budget.json
    python3 tools/arch_report.py --check --json

The budget path defaults to ``tools/arch-budget.json`` next to this script and
can also be overridden with the ``ARCH_BUDGET_PATH`` environment variable.

Scope
-----
Production Rust means every ``*.rs`` file under ``crates/*/src/``. Build
scripts, integration tests, benches, examples and generated output are not
scanned. Paths in reports are always repository-relative.

Heuristics (lexical, deterministic, deliberately not AST-accurate)
-------------------------------------------------------------------
The tool never compiles code and makes no attempt at full Rust parsing. It
masks comments and string/char literals with a small lexer, then uses brace
matching and regular expressions. Treat every number as a stable trend
indicator, not as an exact metric.

* Production lines: physical lines in the file minus every standalone
  ``#[cfg(test)] mod <name> { ... }`` block. The block is matched from the
  ``#[cfg(test)]`` attribute (optionally followed by further attributes and a
  ``pub`` qualifier) through the matching closing brace, including the
  attribute line. Adjacent standalone test modules separated only by
  whitespace or comments are merged into one excluded region, so separator
  lines between test modules are not counted as production either. Other
  test-only items (for example ``#[cfg(test)]`` fields) and test code in
  separate files remain counted. Not covered: modules gated by
  ``#[cfg(all(test, ...))]`` or other non-literal test predicates, and files
  named ``tests.rs`` that are not declared as standalone modules.
* Function span: the line of the ``fn`` keyword through the line holding the
  matching closing brace of the body. Signature attributes and doc comments
  are not included; functions without a body (trait declarations) are
  skipped. Function spans may overlap enclosing functions; nested items are
  reported separately.
* Struct fields: named fields are declarations at the top brace level of the
  struct body; tuple-struct fields are top-level comma-separated elements;
  unit structs have zero fields.
* Impl methods: ``fn`` tokens at the top brace level of an ``impl`` block.
  Multiple inherent impl blocks for the same type are summed for the
  ``impl_methods:<type>`` budget metric.
* Allow attributes: occurrences of ``allow(clippy::too_many_arguments)`` and
  outer ``allow(dead_code)`` attributes (including ``cfg_attr(...,
  allow(dead_code))``) in production sources. Inner ``#![allow(dead_code)]``
  module attributes are not counted. The same text inside a string, comment
  or build script is not counted either.
* Budget metrics whose selector matches more than one definition are
  reported as ambiguous and make ``--check`` fail instead of guessing.
* Macro invocations and macro_rules bodies are scanned as ordinary text.
  Items written inside a macro invocation are treated as code; there is no
  macro expansion and no feature/configuration awareness.

This tool never writes files, never touches the network, and never modifies
sources. The only side effects are stdout/stderr and the process exit code.
"""

from __future__ import annotations

import argparse
import bisect
import json
import os
import re
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import Dict, List, Optional, Sequence, Tuple

REPO_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_BUDGET = Path(__file__).resolve().parent / "arch-budget.json"
BUDGET_ENV = "ARCH_BUDGET_PATH"

TOP_FILES = 15
TOP_FUNCTIONS = 15
TOP_STRUCTS = 10
TOP_IMPLS = 10

EXIT_OK = 0
EXIT_BUDGET_EXCEEDED = 1
EXIT_INPUT_ERROR = 2

TEST_ATTRIBUTE_RE = re.compile(
    r"#\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]"
)
MODULE_OPEN_RE = re.compile(
    r"(?:pub(?:\s*\([^)]*\))?\s+)?"
    r"mod\s+[A-Za-z_][A-Za-z0-9_]*\s*\{"
)
FUNCTION_RE = re.compile(r"(?<![\w$])fn\s+(?:r#)?([A-Za-z_][A-Za-z0-9_]*)")
STRUCT_RE = re.compile(
    r"(?<![\w$])struct\s+(?:r#)?([A-Za-z_][A-Za-z0-9_]*)"
)
IMPL_RE = re.compile(r"(?<![\w$])impl\b")
FIELD_RE = re.compile(
    r"^(?:pub(?:\s*\([^)]*\))?\s+)?(?:r#)?[A-Za-z_][A-Za-z0-9_]*\s*:"
)
TOO_MANY_ARGUMENTS_RE = re.compile(
    r"allow\s*\(\s*clippy\s*::\s*too_many_arguments\s*\)"
)
DEAD_CODE_RE = re.compile(r"allow\s*\(\s*dead_code\s*\)")
CHAR_LITERAL_RE = re.compile(
    r"'(?:\\(?:x[0-9A-Fa-f]{2}|u\{[0-9A-Fa-f]{1,6}\}|.)|[^\\'\n])'"
)


class AnalysisError(Exception):
    """Raised when the tree cannot be analysed deterministically."""


@dataclass(frozen=True)
class FileStat:
    path: str
    lines: int


@dataclass(frozen=True)
class FunctionStat:
    name: str
    path: str
    line: int
    lines: int


@dataclass(frozen=True)
class StructStat:
    name: str
    path: str
    line: int
    fields: int


@dataclass(frozen=True)
class ImplStat:
    name: str
    path: str
    line: int
    methods: int
    inherent: bool


@dataclass
class Analysis:
    files: List[FileStat]
    functions: List[FunctionStat]
    structs: List[StructStat]
    impls: List[ImplStat]
    too_many_arguments: int
    dead_code: int
    metrics: Dict[str, int]
    ambiguous: Dict[str, List[str]]


class LineMap:
    """Map character offsets in the masked source to 1-based line numbers."""

    def __init__(self, text: str) -> None:
        self._starts = [0]
        self._starts.extend(i + 1 for i, char in enumerate(text) if char == "\n")

    def line_of(self, offset: int) -> int:
        return bisect.bisect_right(self._starts, offset)


def is_ident_char(char: str) -> bool:
    return char.isalnum() or char == "_"


def is_ident_start(char: str) -> bool:
    return char.isalpha() or char == "_"


def mask_source(text: str) -> str:
    """Blank out comments and string/char literals, preserving offsets and newlines."""
    out = list(text)
    size = len(text)

    def blank(start: int, end: int) -> None:
        for index in range(start, end):
            if out[index] != "\n":
                out[index] = " "

    def skip_quoted(start: int) -> int:
        index = start + 1
        while index < size:
            char = text[index]
            if char == "\\":
                index += 2
                continue
            if char == '"':
                return index + 1
            index += 1
        return size

    def raw_string_end(start: int) -> Optional[int]:
        index = start
        if text[index] == "b":
            index += 1
            if index >= size or text[index] != "r":
                return None
        if index >= size or text[index] != "r":
            return None
        index += 1
        hashes = 0
        while index < size and text[index] == "#":
            hashes += 1
            index += 1
        if index >= size or text[index] != '"':
            return None
        closing = '"' + "#" * hashes
        found = text.find(closing, index + 1)
        return size if found == -1 else found + len(closing)

    index = 0
    while index < size:
        char = text[index]
        if char == "/" and index + 1 < size and text[index + 1] == "/":
            end = text.find("\n", index)
            end = size if end == -1 else end
            blank(index, end)
            index = end
        elif char == "/" and index + 1 < size and text[index + 1] == "*":
            depth = 1
            end = index + 2
            while end < size and depth:
                if text.startswith("/*", end):
                    depth += 1
                    end += 2
                elif text.startswith("*/", end):
                    depth -= 1
                    end += 2
                else:
                    end += 1
            blank(index, end)
            index = end
        elif char == '"':
            end = skip_quoted(index)
            blank(index, end)
            index = end
        elif char == "'":
            match = CHAR_LITERAL_RE.match(text, index)
            if match:
                blank(index, match.end())
                index = match.end()
            else:
                index += 1
        elif (
            (char == "r" or char == "b")
            and (index == 0 or not is_ident_char(text[index - 1]))
        ):
            end = raw_string_end(index)
            if end is None and char == "b" and index + 1 < size and text[index + 1] == '"':
                end = skip_quoted(index + 1)
            if end is None:
                index += 1
            else:
                blank(index, end)
                index = end
        else:
            index += 1
    return "".join(out)


def find_matching(masked: str, open_index: int, open_char: str, close_char: str) -> int:
    """Return the index of the matching closing char, or -1 when unbalanced."""
    depth = 0
    for index in range(open_index, len(masked)):
        char = masked[index]
        if char == open_char:
            depth += 1
        elif char == close_char:
            depth -= 1
            if depth == 0:
                return index
    return -1


def word_at(text: str, index: int, word: str) -> bool:
    end = index + len(word)
    if not text.startswith(word, index):
        return False
    if index > 0 and is_ident_char(text[index - 1]):
        return False
    if end < len(text) and is_ident_char(text[end]):
        return False
    return True


def closes_angle(text: str, index: int) -> bool:
    """True when '>' closes a generic list; the '>' in '->' does not."""
    return index == 0 or text[index - 1] != "-"


def find_angle_close(text: str, open_index: int) -> int:
    depth = 0
    for index in range(open_index, len(text)):
        char = text[index]
        if char == "<":
            depth += 1
        elif char == ">" and closes_angle(text, index):
            depth -= 1
            if depth == 0:
                return index
    return -1


def module_open_after(masked: str, start: int) -> Optional[int]:
    """Return the '{' index of a module declared at ``start`` after attributes."""
    index = start
    size = len(masked)
    while True:
        while index < size and masked[index].isspace():
            index += 1
        if masked.startswith("#", index) and index + 1 < size and masked[index + 1] == "[":
            close = find_matching(masked, index + 1, "[", "]")
            if close == -1:
                return None
            index = close + 1
            continue
        break
    match = MODULE_OPEN_RE.match(masked, index)
    if match is None:
        return None
    return match.end() - 1


def test_module_ranges(masked: str) -> List[Tuple[int, int]]:
    """Character ranges covered by standalone ``#[cfg(test)] mod ... { ... }`` blocks.

    Blocks separated only by whitespace or comments are merged, because those
    separator lines belong to the test region rather than production code.
    """
    raw: List[Tuple[int, int]] = []
    position = 0
    while True:
        attribute = TEST_ATTRIBUTE_RE.search(masked, position)
        if attribute is None:
            break
        brace = module_open_after(masked, attribute.end())
        if brace is None:
            position = attribute.end()
            continue
        close = find_matching(masked, brace, "{", "}")
        if close == -1:
            raise AnalysisError(
                f"unterminated #[cfg(test)] module at offset {attribute.start()}"
            )
        raw.append((attribute.start(), close))
        position = close + 1

    merged: List[Tuple[int, int]] = []
    for start, end in raw:
        if merged and masked[merged[-1][1] + 1 : start].strip() == "":
            merged[-1] = (merged[-1][0], end)
        else:
            merged.append((start, end))
    return merged


def find_parameters_open(masked: str, start: int) -> Optional[int]:
    """Return the '(' opening a function's parameter list."""
    angle = 0
    index = start
    size = len(masked)
    while index < size:
        char = masked[index]
        if char == "<":
            angle += 1
        elif char == ">" and closes_angle(masked, index):
            if angle > 0:
                angle -= 1
        elif angle == 0:
            if char == "(":
                return index
            if char in "{;":
                return None
        index += 1
    return None


def function_body_open(masked: str, start: int) -> Optional[int]:
    """Return the '{' opening a function body, or None for body-less declarations."""
    square = 0
    index = start
    size = len(masked)
    while index < size:
        char = masked[index]
        if char == "[":
            square += 1
        elif char == "]":
            if square > 0:
                square -= 1
        elif square == 0:
            if char == "{":
                return index
            if char == ";":
                return None
        index += 1
    return None


def analyze_file(path: Path, relative: str) -> Tuple[FileStat, List[FunctionStat], List[StructStat], List[ImplStat], int, int]:
    try:
        text = path.read_text(encoding="utf-8")
    except OSError as error:
        raise AnalysisError(f"cannot read {relative}: {error}") from error

    masked = mask_source(text)
    line_map = LineMap(masked)
    ranges = test_module_ranges(masked)
    total_lines = 0 if not text else text.count("\n") + (0 if text.endswith("\n") else 1)
    test_lines = sum(line_map.line_of(end) - line_map.line_of(start) + 1 for start, end in ranges)
    production_lines = total_lines - test_lines

    def in_tests(offset: int) -> bool:
        return any(start <= offset <= end for start, end in ranges)

    functions: List[FunctionStat] = []
    for match in FUNCTION_RE.finditer(masked):
        if in_tests(match.start()):
            continue
        params_open = find_parameters_open(masked, match.end())
        if params_open is None:
            continue
        params_close = find_matching(masked, params_open, "(", ")")
        if params_close == -1:
            continue
        body_open = function_body_open(masked, params_close + 1)
        if body_open is None:
            continue
        body_close = find_matching(masked, body_open, "{", "}")
        if body_close == -1:
            continue
        start_line = line_map.line_of(match.start())
        end_line = line_map.line_of(body_close)
        functions.append(
            FunctionStat(
                name=match.group(1),
                path=relative,
                line=start_line,
                lines=end_line - start_line + 1,
            )
        )

    structs = analyze_structs(masked, line_map, relative, in_tests)
    impls = analyze_impls(masked, line_map, relative, in_tests)
    too_many = len(TOO_MANY_ARGUMENTS_RE.findall(masked))
    dead = sum(
        1
        for match in DEAD_CODE_RE.finditer(masked)
        if is_outer_attribute(masked, match.start())
    )
    return FileStat(relative, production_lines), functions, structs, impls, too_many, dead


def struct_delimiter(masked: str, start: int) -> Optional[Tuple[int, str]]:
    """Find the first top-level '{', '(' or ';' that delimits a struct body."""
    angle = 0
    seen_where = False
    index = start
    size = len(masked)
    while index < size:
        char = masked[index]
        if char == "<":
            angle += 1
        elif char == ">" and closes_angle(masked, index):
            if angle > 0:
                angle -= 1
        elif angle == 0:
            if word_at(masked, index, "where"):
                seen_where = True
                index += len("where")
                continue
            if char == "{" or char == ";":
                return index, char
            if char == "(" and not seen_where:
                return index, char
        index += 1
    return None


def count_named_fields(body: str) -> int:
    fields = 0
    depth = 0
    for line in body.split("\n"):
        if depth == 0 and FIELD_RE.match(line.strip()):
            fields += 1
        depth += line.count("{") - line.count("}")
        if depth < 0:
            depth = 0
    return fields


def count_tuple_fields(body: str) -> int:
    items = 0
    depth = 0
    has_content = False
    for char in body:
        if char in "([{<":
            depth += 1
        elif char in ")]}>":
            if depth > 0:
                depth -= 1
        elif char == "," and depth == 0:
            if has_content:
                items += 1
                has_content = False
        elif not char.isspace():
            has_content = True
    if has_content:
        items += 1
    return items


def analyze_structs(masked: str, line_map: LineMap, relative: str, in_tests) -> List[StructStat]:
    structs: List[StructStat] = []
    for match in STRUCT_RE.finditer(masked):
        if in_tests(match.start()):
            continue
        delimiter = struct_delimiter(masked, match.end())
        if delimiter is None:
            continue
        open_index, kind = delimiter
        if kind == "{":
            close = find_matching(masked, open_index, "{", "}")
            if close == -1:
                continue
            fields = count_named_fields(masked[open_index + 1 : close])
        elif kind == "(":
            close = find_matching(masked, open_index, "(", ")")
            if close == -1:
                continue
            fields = count_tuple_fields(masked[open_index + 1 : close])
        else:
            fields = 0
        structs.append(
            StructStat(
                name=match.group(1),
                path=relative,
                line=line_map.line_of(match.start()),
                fields=fields,
            )
        )
    return structs


def normalize_space(text: str) -> str:
    return " ".join(text.split())


def split_top_level_where(header: str) -> Tuple[str, str]:
    angle = 0
    index = 0
    size = len(header)
    while index < size:
        char = header[index]
        if char == "<":
            angle += 1
        elif char == ">" and closes_angle(header, index):
            if angle > 0:
                angle -= 1
        elif angle == 0 and word_at(header, index, "where"):
            return header[:index], header[index + len("where") :]
        index += 1
    return header, ""


def strip_leading_generics(header: str) -> str:
    text = header.lstrip()
    if not text.startswith("<"):
        return text
    close = find_angle_close(text, 0)
    if close == -1:
        return text
    return text[close + 1 :].lstrip()


def split_top_level_for(header: str) -> Optional[Tuple[str, str]]:
    angle = 0
    index = 0
    size = len(header)
    while index < size:
        char = header[index]
        if char == "<":
            angle += 1
        elif char == ">" and closes_angle(header, index):
            if angle > 0:
                angle -= 1
        elif angle == 0 and word_at(header, index, "for"):
            return header[:index], header[index + len("for") :]
        index += 1
    return None


def count_impl_methods(masked: str, open_index: int, close_index: int) -> int:
    depth = 0
    methods = 0
    index = open_index + 1
    while index < close_index:
        char = masked[index]
        if char == "{":
            depth += 1
        elif char == "}":
            if depth > 0:
                depth -= 1
        elif (
            char == "f"
            and depth == 0
            and (index == 0 or not is_ident_char(masked[index - 1]))
            and masked.startswith("fn", index)
        ):
            after = index + 2
            if after >= len(masked) or not is_ident_char(masked[after]):
                name_start = after
                while name_start < close_index and masked[name_start].isspace():
                    name_start += 1
                if (
                    name_start < close_index
                    and is_ident_start(masked[name_start])
                ):
                    methods += 1
                    index = name_start
                    continue
        index += 1
    return methods


def analyze_impls(masked: str, line_map: LineMap, relative: str, in_tests) -> List[ImplStat]:
    impls: List[ImplStat] = []
    for match in IMPL_RE.finditer(masked):
        if in_tests(match.start()):
            continue
        brace = masked.find("{", match.end())
        if brace == -1:
            continue
        close = find_matching(masked, brace, "{", "}")
        if close == -1:
            continue
        header = masked[match.end() : brace]
        base, _ = split_top_level_where(header)
        base = strip_leading_generics(base).strip()
        for_split = split_top_level_for(base)
        if for_split is not None:
            trait_part, type_part = for_split
            name = f"{normalize_space(trait_part)} for {normalize_space(type_part)}"
            inherent = False
        else:
            name = normalize_space(base)
            inherent = True
        impls.append(
            ImplStat(
                name=name,
                path=relative,
                line=line_map.line_of(match.start()),
                methods=count_impl_methods(masked, brace, close),
                inherent=inherent,
            )
        )
    return impls


def is_outer_attribute(masked: str, position: int) -> bool:
    marker = masked.rfind("#", 0, position)
    if marker == -1:
        return True
    index = marker + 1
    while index < len(masked) and masked[index].isspace():
        index += 1
    return not (index < len(masked) and masked[index] == "!")


def discover_sources(root: Path) -> List[Path]:
    crates = root / "crates"
    if not crates.is_dir():
        raise AnalysisError(f"missing crates directory: {crates}")
    paths = sorted(path for path in crates.glob("*/src/**/*.rs") if path.is_file())
    if not paths:
        raise AnalysisError("no Rust sources found under crates/*/src")
    return paths


def analyze(root: Path) -> Analysis:
    files: List[FileStat] = []
    functions: List[FunctionStat] = []
    structs: List[StructStat] = []
    impls: List[ImplStat] = []
    too_many = 0
    dead = 0
    for path in discover_sources(root):
        relative = path.relative_to(root).as_posix()
        file_stat, file_functions, file_structs, file_impls, file_too_many, file_dead = analyze_file(
            path, relative
        )
        files.append(file_stat)
        functions.extend(file_functions)
        structs.extend(file_structs)
        impls.extend(file_impls)
        too_many += file_too_many
        dead += file_dead

    metrics: Dict[str, int] = {}
    ambiguous: Dict[str, List[str]] = {}
    for file_stat in files:
        metrics[f"production_lines:{file_stat.path}"] = file_stat.lines

    by_struct: Dict[str, List[StructStat]] = {}
    for struct_stat in structs:
        by_struct.setdefault(struct_stat.name, []).append(struct_stat)
    for name, entries in by_struct.items():
        metric_id = f"struct_fields:{name}"
        if len(entries) == 1:
            metrics[metric_id] = entries[0].fields
        else:
            ambiguous[metric_id] = [f"{entry.path}:{entry.line}" for entry in entries]

    by_function: Dict[str, List[FunctionStat]] = {}
    for function in functions:
        by_function.setdefault(function.name, []).append(function)
    for name, entries in by_function.items():
        metric_id = f"function_lines:{name}"
        if len(entries) == 1:
            metrics[metric_id] = entries[0].lines
        else:
            ambiguous[metric_id] = [f"{entry.path}:{entry.line}" for entry in entries]

    by_impl: Dict[str, List[ImplStat]] = {}
    for impl_stat in impls:
        if impl_stat.inherent:
            by_impl.setdefault(impl_stat.name, []).append(impl_stat)
    for name, entries in by_impl.items():
        metrics[f"impl_methods:{name}"] = sum(entry.methods for entry in entries)

    metrics["allow_too_many_arguments"] = too_many
    metrics["allow_dead_code"] = dead

    return Analysis(
        files=files,
        functions=functions,
        structs=structs,
        impls=impls,
        too_many_arguments=too_many,
        dead_code=dead,
        metrics=metrics,
        ambiguous=ambiguous,
    )


def report_payload(analysis: Analysis) -> Dict[str, object]:
    top_files = sorted(analysis.files, key=lambda item: (-item.lines, item.path))[:TOP_FILES]
    top_functions = sorted(
        analysis.functions, key=lambda item: (-item.lines, item.name, item.path)
    )[:TOP_FUNCTIONS]
    top_structs = sorted(
        analysis.structs, key=lambda item: (-item.fields, item.name, item.path)
    )[:TOP_STRUCTS]
    top_impls = sorted(
        analysis.impls, key=lambda item: (-item.methods, item.name, item.path)
    )[:TOP_IMPLS]
    return {
        "scope": "crates/*/src/**/*.rs",
        "heuristics": "lexical; production lines exclude standalone #[cfg(test)] mod blocks",
        "counts": {
            "files": len(analysis.files),
            "functions": len(analysis.functions),
            "structs": len(analysis.structs),
            "impls": len(analysis.impls),
        },
        "top_files": [
            {"path": item.path, "production_lines": item.lines} for item in top_files
        ],
        "top_functions": [
            {
                "name": item.name,
                "path": item.path,
                "line": item.line,
                "lines": item.lines,
            }
            for item in top_functions
        ],
        "top_structs": [
            {"name": item.name, "path": item.path, "fields": item.fields}
            for item in top_structs
        ],
        "top_impls": [
            {"name": item.name, "path": item.path, "methods": item.methods}
            for item in top_impls
        ],
        "allow_attributes": {
            "too_many_arguments": analysis.too_many_arguments,
            "dead_code": analysis.dead_code,
        },
    }


def print_report(analysis: Analysis) -> None:
    payload = report_payload(analysis)
    counts = payload["counts"]
    print("Limina architecture report")
    print("Scope: production Rust under crates/*/src (build scripts and tests dirs excluded)")
    print(
        "Production lines exclude standalone #[cfg(test)] mod blocks; "
        "all metrics use lexical heuristics, not a full Rust AST."
    )
    print(
        f"Files: {counts['files']}  Functions: {counts['functions']}  "
        f"Structs: {counts['structs']}  Impls: {counts['impls']}"
    )

    print("\nLargest production files:")
    if payload["top_files"]:
        width = max(len(str(item["production_lines"])) for item in payload["top_files"])
        for item in payload["top_files"]:
            print(f"  {item['production_lines']:>{width}}  {item['path']}")
    else:
        print("  (none)")

    print("\nLargest production functions (signature line through closing brace):")
    if payload["top_functions"]:
        width = max(len(str(item["lines"])) for item in payload["top_functions"])
        for item in payload["top_functions"]:
            print(
                f"  {item['lines']:>{width}}  {item['name']}  "
                f"({item['path']}:{item['line']})"
            )
    else:
        print("  (none)")

    print("\nStructs by field count:")
    if payload["top_structs"]:
        width = max(len(str(item["fields"])) for item in payload["top_structs"])
        for item in payload["top_structs"]:
            print(f"  {item['fields']:>{width}}  {item['name']}  ({item['path']})")
    else:
        print("  (none)")

    print("\nImpls by method count:")
    if payload["top_impls"]:
        width = max(len(str(item["methods"])) for item in payload["top_impls"])
        for item in payload["top_impls"]:
            print(
                f"  {item['methods']:>{width}}  {item['name']}  ({item['path']})"
            )
    else:
        print("  (none)")

    print(
        "\nAllow attributes: "
        f"too_many_arguments={analysis.too_many_arguments} "
        f"dead_code={analysis.dead_code}"
    )


def load_budget(path: Path) -> Dict[str, int]:
    try:
        raw = json.loads(path.read_text(encoding="utf-8"))
    except OSError as error:
        raise AnalysisError(f"cannot read budget {path}: {error}") from error
    except json.JSONDecodeError as error:
        raise AnalysisError(f"invalid JSON in budget {path}: {error}") from error
    if not isinstance(raw, dict):
        raise AnalysisError("budget root must be a JSON object")
    version = raw.get("version", 1)
    if version != 1:
        raise AnalysisError(f"unsupported budget version: {version!r}")
    metrics = raw.get("metrics")
    if not isinstance(metrics, dict) or not metrics:
        raise AnalysisError("budget must contain a non-empty 'metrics' object")
    parsed: Dict[str, int] = {}
    for key, value in metrics.items():
        if not isinstance(key, str):
            raise AnalysisError("budget metric names must be strings")
        if isinstance(value, bool) or not isinstance(value, int) or value < 0:
            raise AnalysisError(f"budget for {key!r} must be a non-negative integer")
        parsed[key] = value
    return parsed


def check_budget(budget: Dict[str, int], analysis: Analysis) -> Tuple[bool, List[Dict[str, object]], List[str]]:
    results: List[Dict[str, object]] = []
    errors: List[str] = []
    for metric_id, limit in budget.items():
        if metric_id in analysis.ambiguous:
            errors.append(
                f"{metric_id}: ambiguous selector matches "
                + ", ".join(analysis.ambiguous[metric_id])
            )
            results.append(
                {"metric": metric_id, "actual": None, "budget": limit, "status": "ambiguous"}
            )
        elif metric_id not in analysis.metrics:
            errors.append(f"{metric_id}: no such metric in the current tree")
            results.append(
                {"metric": metric_id, "actual": None, "budget": limit, "status": "missing"}
            )
        else:
            actual = analysis.metrics[metric_id]
            status = "ok" if actual <= limit else "exceeded"
            if status == "exceeded":
                errors.append(f"{metric_id}: {actual} exceeds budget {limit}")
            results.append(
                {"metric": metric_id, "actual": actual, "budget": limit, "status": status}
            )
    passed = not errors
    return passed, results, errors


def display_path(path: Path, root: Path) -> str:
    try:
        return path.resolve().relative_to(root).as_posix()
    except (OSError, ValueError):
        return str(path)


def print_check(passed: bool, results: Sequence[Dict[str, object]], errors: Sequence[str], budget_path: str) -> None:
    label_width = max((len(str(item["metric"])) for item in results), default=0)
    actual_width = max(
        (len(str(item["actual"])) for item in results if item["actual"] is not None),
        default=1,
    )
    for item in results:
        actual = "?" if item["actual"] is None else str(item["actual"])
        print(
            f"  {item['status']:<10} {str(item['metric']):<{label_width}}  "
            f"{actual:>{actual_width}} <= {item['budget']}"
        )
    if passed:
        print(f"arch budget check PASS ({len(results)} metrics, {budget_path})")
    else:
        print(f"arch budget check FAIL ({len(errors)} problem(s), {budget_path})")
        for error in errors:
            print(f"  error: {error}")


def resolve_budget_path(argument: Optional[str]) -> Path:
    if argument:
        return Path(argument)
    environment = os.environ.get(BUDGET_ENV)
    if environment:
        return Path(environment)
    return DEFAULT_BUDGET


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Read-only architecture size report and only-down budget ratchet.",
        epilog=(
            "Exit codes: 0 success / budget within limits; 1 budget exceeded; "
            "2 invalid input, ambiguous metric selector, or missing metric. "
            f"Set {BUDGET_ENV} or pass --budget to check an alternative budget file."
        ),
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="print machine-readable JSON instead of the human-readable report",
    )
    parser.add_argument(
        "--check",
        action="store_true",
        help="check tracked metrics against the budget and exit non-zero on excess",
    )
    parser.add_argument(
        "--budget",
        metavar="PATH",
        help=f"budget JSON to use with --check (default: tools/arch-budget.json, env {BUDGET_ENV})",
    )
    return parser


def main(argv: Optional[Sequence[str]] = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    root = REPO_ROOT
    try:
        analysis = analyze(root)
    except AnalysisError as error:
        print(f"arch_report: error: {error}", file=sys.stderr)
        return EXIT_INPUT_ERROR

    if args.check:
        budget_path = resolve_budget_path(args.budget)
        try:
            budget = load_budget(budget_path)
        except AnalysisError as error:
            print(f"arch_report: error: {error}", file=sys.stderr)
            return EXIT_INPUT_ERROR
        passed, results, errors = check_budget(budget, analysis)
        if args.json:
            print(
                json.dumps(
                    {
                        "budget": display_path(budget_path, root),
                        "passed": passed,
                        "results": results,
                        "errors": list(errors),
                    },
                    indent=2,
                    sort_keys=True,
                )
            )
        else:
            print_check(passed, results, errors, display_path(budget_path, root))
        return EXIT_OK if passed else (
            EXIT_BUDGET_EXCEEDED if any(item["status"] == "exceeded" for item in results) else EXIT_INPUT_ERROR
        )

    if args.json:
        print(json.dumps(report_payload(analysis), indent=2, sort_keys=True))
    else:
        print_report(analysis)
    return EXIT_OK


if __name__ == "__main__":
    sys.exit(main())
