#!/usr/bin/env python3
"""Read-only architecture size report and budget ratchet for Limina.

Usage: python3 tools/arch_report.py [--json] [--check [--budget PATH]].
Production scope: every ``*.rs`` file under ``crates/*/src/``; paths are
repository-relative and no source file is modified.

Heuristics are lexical, deterministic, and not AST-accurate. Comments and
string/char literals are blanked before scanning; brace matching then drives
the numbers, which are trend indicators rather than exact metrics.

- Production lines: physical lines minus inline modules gated by a test-only
  ``cfg`` predicate (``#[cfg(test)]``, ``#[cfg(all(test, ...))]``, and nested
  ``all``/``any`` combinations of those). The attribute through the closing
  brace is excluded; adjacent blocks sharing only whitespace are merged.
  Test-only field attributes and test-only items that are not inline modules
  still count; ``#[cfg(any(test, feature = "..."))]`` is production because the
  feature can enable it outside tests.
- Function span: ``fn`` line through the body's closing brace; body-less
  declarations are skipped and nested items are counted separately.
- Struct fields: braced-body fields including inline attributes and multiple
  fields per line; tuple structs count elements; unit structs zero.
- Impl methods: ``fn`` tokens at the top brace depth of an ``impl`` body;
  inherent impl blocks with the same type are summed.
- Allows: comma-separated tokens count per matching lint in both outer
  ``#[allow(...)]`` and inner ``#![allow(...)]`` attributes; text in
  strings/comments is ignored. Build scripts are outside scope. Block comments
  are matched with nesting.
- Ratchets: ``function_lines_max`` is the longest production function span;
  ``runtime_production_lines`` sums production lines under
  ``crates/limina-node/src/runtime/`` (all ``*.rs``); ``lock_expects`` counts
  ``.lock()`` followed by optional whitespace/newlines and ``.expect(``, and
  ``unbounded_channels`` counts literal ``unbounded_channel`` occurrences,
  both outside excluded test modules.
- Ambiguous selectors fail ``--check``; macros are scanned as ordinary text.

Exit codes: 0 success, 1 budget exceeded, 2 invalid/missing/ambiguous input.
Read-only: no writes, no network.
"""

import argparse
import bisect
import json
import os
import re
import sys
from collections import namedtuple
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_BUDGET = Path(__file__).resolve().parent / "arch-budget.json"
BUDGET_ENV = "ARCH_BUDGET_PATH"
REQUIRED_METRICS = (
    "production_lines:crates/limina-node/src/runtime.rs", "struct_fields:Runtime",
    "impl_methods:Runtime",
    "allow_too_many_arguments", "allow_dead_code",
    "function_lines_max", "runtime_production_lines", "lock_expects",
    "unbounded_channels",
)
File = namedtuple("File", "path lines")
Function = namedtuple("Function", "name path line lines")
Struct = namedtuple("Struct", "name path line fields")
Impl = namedtuple("Impl", "name path line methods inherent")

TOKEN = re.compile(r'//[^\n]*|/\*|b?r(#*)".*?"\1|b?"(?:\\.|[^"\\])*"'
                   r"|'(?:\\(?:x[0-9A-Fa-f]{2}|u\{[0-9A-Fa-f]+\}|.)|[^\\'\n])'", re.S)
CFG_ATTRIBUTE = re.compile(r"#\s*\[\s*cfg\s*\(")
ATTR_OPEN = re.compile(r"#\s*\[")
MODULE = re.compile(r"(?:pub(?:\s*\([^)]*\))?\s+)?mod\s+[A-Za-z_]\w*\s*\{")
FUNCTION = re.compile(r"(?<![\w$])fn\s+(?:r#)?([A-Za-z_]\w*)")
STRUCT = re.compile(r"(?<![\w$])struct\s+(?:r#)?([A-Za-z_]\w*)")
IMPL = re.compile(r"(?<![\w$])impl\b")
ATTR_START = re.compile(r"#\s*\[[^\]]*\]")
FIELD_COUNT = re.compile(r"(?:^|,)\s*(?:pub(?:\s*\([^)]*\))?\s+)?(?:r#)?[A-Za-z_]\w*\s*:", re.M)
ALLOW = re.compile(r"(?<![A-Za-z0-9_])allow\s*\(")
RUNTIME_PREFIX = "crates/limina-node/src/runtime/"
LOCK_EXPECT = re.compile(r"\.lock\(\)\s*\.expect\(")
UNBOUNDED_CHANNEL = "unbounded_channel"

class ReportError(Exception):
    """Invalid tree, selector, or budget."""

def is_ident(char):
    return char.isalnum() or char == "_"

def mask(text):
    out, position = list(text), 0
    while (match := TOKEN.search(text, position)) is not None:
        start = match.start()
        if text.startswith("/*", start):
            end, depth = start + 2, 1
            while end < len(text) and depth:
                if text.startswith("/*", end): depth, end = depth + 1, end + 2
                elif text.startswith("*/", end): depth, end = depth - 1, end + 2
                else: end += 1
        else:
            end = match.end()
        out[start:end] = ["\n" if char == "\n" else " " for char in text[start:end]]
        position = end
    return "".join(out)

def find_close(text, index, opening, closing):
    depth = 0
    for position in range(index, len(text)):
        if text[position] == opening: depth += 1
        elif text[position] == closing:
            depth -= 1
            if depth == 0: return position
    return -1

def line_lookup(text):
    starts = [0] + [index + 1 for index, char in enumerate(text) if char == "\n"]
    return lambda position: bisect.bisect_right(starts, position)

def strip_attributes(body):
    return ATTR_START.sub(lambda match: "".join(
        "\n" if char == "\n" else " " for char in match.group()), body)

def skip_space(text, index):
    while index < len(text) and text[index].isspace(): index += 1
    return index

def split_top_level(text):
    parts, depth, start = [], 0, 0
    for index, char in enumerate(text):
        if char == "(": depth += 1
        elif char == ")" and depth > 0: depth -= 1
        elif char == "," and depth == 0:
            parts.append(text[start:index])
            start = index + 1
    parts.append(text[start:])
    return parts

def cfg_implies_test(expression):
    """True when the cfg predicate holds only while ``cfg(test)`` holds."""
    text = expression.strip()
    match = re.match(r"([A-Za-z_]\w*)\s*", text)
    if match is None: return False
    name, index = match.group(1), match.end()
    if index < len(text) and text[index] == "(":
        close = find_close(text, index, "(", ")")
        if close < 0 or text[close + 1:].strip(): return False
        arguments = [part for part in split_top_level(text[index + 1:close]) if part.strip()]
        # all() is test-only if any conjunct is; any() only if every alternative
        # is test-only, so `any(test, feature = ...)` remains production code.
        if name == "all": return any(cfg_implies_test(part) for part in arguments)
        if name == "any":
            return bool(arguments) and all(cfg_implies_test(part) for part in arguments)
        return False
    return name == "test" and not text[index:].strip()

def test_ranges(masked):
    found = []
    for match in CFG_ATTRIBUTE.finditer(masked):
        opening = match.end() - 1
        close = find_close(masked, opening, "(", ")")
        if close < 0: continue
        bracket = skip_space(masked, close + 1)
        if bracket >= len(masked) or masked[bracket] != "]": continue
        if not cfg_implies_test(masked[opening + 1:close]): continue
        index = skip_space(masked, bracket + 1)
        while (attribute := ATTR_OPEN.match(masked, index)) is not None:
            close = find_close(masked, attribute.end() - 1, "[", "]")
            if close < 0: break
            index = skip_space(masked, close + 1)
        module = MODULE.match(masked, index)
        if module is None: continue
        close = find_close(masked, module.end() - 1, "{", "}")
        if close < 0: raise ReportError("unterminated test-only cfg module")
        found.append((match.start(), close))
    merged = []
    for start, end in sorted(found):
        if merged and (start <= merged[-1][1] or not masked[merged[-1][1] + 1:start].strip()):
            merged[-1] = (merged[-1][0], max(merged[-1][1], end))
        else:
            merged.append((start, end))
    return merged

def function_stats(masked, relative, line_of, in_tests):
    result = []
    for match in FUNCTION.finditer(masked):
        if in_tests(match.start()): continue
        params = masked.find("(", match.end())
        params_end = find_close(masked, params, "(", ")") if params >= 0 else -1
        body = body_open(masked, params_end + 1) if params_end >= 0 else None
        end = find_close(masked, body, "{", "}") if body is not None else -1
        if end < 0: continue
        start = line_of(match.start())
        result.append(Function(match.group(1), relative, start, line_of(end) - start + 1))
    return result

def body_open(masked, index):
    square = 0
    while index < len(masked):
        char = masked[index]
        if char == "[": square += 1
        elif char == "]" and square > 0: square -= 1
        elif square == 0:
            if char == "{": return index
            if char == ";": return None
        index += 1
    return None

def tuple_field_count(body):
    depth, count, content = 0, 0, False
    for index, char in enumerate(body):
        if char in "([{<": depth += 1
        elif char in ")]}>" and depth > 0:
            if not (char == ">" and index > 0 and body[index - 1] == "-"): depth -= 1
        elif char == "," and depth == 0: count, content = count + content, False
        elif not char.isspace(): content = True
    return count + content

def struct_delimiter(masked, start):
    index, angle, seen_where = start, 0, False
    while index < len(masked):
        char = masked[index]
        if char == "<": angle += 1
        elif char == ">" and masked[index - 1] != "-": angle = max(0, angle - 1)
        elif angle == 0:
            if masked.startswith("where", index) and not is_ident(masked[index - 1]) and (
                index + 5 == len(masked) or not is_ident(masked[index + 5])
            ):
                seen_where, index = True, index + 5
                continue
            if char in "{;" or (char == "(" and not seen_where):
                return index, char
        index += 1
    return -1, ""

def struct_stats(masked, relative, line_of, in_tests):
    result = []
    for match in STRUCT.finditer(masked):
        if in_tests(match.start()): continue
        opening, kind = struct_delimiter(masked, match.end())
        if opening < 0: continue
        if kind == "{":
            close = find_close(masked, opening, "{", "}")
            fields = len(FIELD_COUNT.findall(strip_attributes(masked[opening + 1:close]))) if close >= 0 else -1
        elif kind == "(":
            close = find_close(masked, opening, "(", ")")
            fields = tuple_field_count(masked[opening + 1:close]) if close >= 0 else -1
        else:
            fields = 0
        if fields >= 0: result.append(Struct(match.group(1), relative, line_of(match.start()), fields))
    return result

def strip_leading_generics(header):
    text = header.strip()
    if not text.startswith("<"):
        return text
    depth = 0
    for index, char in enumerate(text):
        if char == "<":
            depth += 1
        elif char == ">" and text[index - 1] != "-":
            depth -= 1
            if depth == 0:
                return text[index + 1:].strip()
    return text

def method_count(masked, opening, closing):
    depth = count = 0
    index = opening + 1
    while index < closing:
        char = masked[index]
        if char == "{": depth += 1
        elif char == "}": depth = max(0, depth - 1)
        elif depth == 0 and masked.startswith("fn", index) and not is_ident(masked[index - 1]):
            after = index + 2
            while after < closing and masked[after].isspace(): after += 1
            if after < closing and (masked[after].isalpha() or masked[after] == "_"):
                count += 1
                while after < closing and is_ident(masked[after]): after += 1
                index = after
                continue
        index += 1
    return count

def impl_stats(masked, relative, line_of, in_tests):
    result = []
    for match in IMPL.finditer(masked):
        if in_tests(match.start()): continue
        opening = masked.find("{", match.end())
        close = find_close(masked, opening, "{", "}") if opening >= 0 else -1
        if close < 0: continue
        header = " ".join(masked[match.end():opening].split())
        header = strip_leading_generics(header).split(" where ", 1)[0]
        result.append(Impl(header, relative, line_of(match.start()),
                           method_count(masked, opening, close), " for " not in header))
    return result

def allow_counts(masked, in_tests):
    too_many = dead = 0
    for match in ALLOW.finditer(masked):
        if in_tests(match.start()): continue
        opening = match.end() - 1
        close = find_close(masked, opening, "(", ")")
        if close < 0: continue
        depth, start, tokens = 0, opening + 1, []
        for index in range(opening + 1, close):
            if masked[index] == "(": depth += 1
            elif masked[index] == ")": depth -= 1
            elif masked[index] == "," and depth == 0:
                tokens.append(masked[start:index])
                start = index + 1
        tokens.append(masked[start:close])
        names = {"".join(token.split()) for token in tokens}
        too_many += "clippy::too_many_arguments" in names
        dead += "dead_code" in names
    return too_many, dead

def production_count(masked, needle, in_tests):
    pattern = re.compile(re.escape(needle)) if isinstance(needle, str) else needle
    return sum(1 for match in pattern.finditer(masked) if not in_tests(match.start()))

def analyze(root):
    paths = sorted(path for path in (Path(root) / "crates").glob("*/src/**/*.rs") if path.is_file())
    if not paths: raise ReportError("no Rust sources found under crates/*/src")
    files, functions, structs, impls = [], [], [], []
    too_many = dead = lock_expects = unbounded_channels = 0
    for path in paths:
        relative = path.relative_to(root).as_posix()
        try:
            text = path.read_text(encoding="utf-8")
        except OSError as error:
            raise ReportError(f"cannot read {relative}: {error}") from error
        masked = mask(text)
        line_of = line_lookup(masked)
        ranges = test_ranges(masked)
        total = 0 if not text else text.count("\n") + int(not text.endswith("\n"))
        excluded = sum(line_of(end) - line_of(start) + 1 for start, end in ranges)
        files.append(File(relative, total - excluded))

        def in_tests(position):
            return any(start <= position <= end for start, end in ranges)

        functions += function_stats(masked, relative, line_of, in_tests)
        structs += struct_stats(masked, relative, line_of, in_tests)
        impls += impl_stats(masked, relative, line_of, in_tests)
        file_too_many, file_dead = allow_counts(masked, in_tests)
        too_many, dead = too_many + file_too_many, dead + file_dead
        lock_expects += production_count(masked, LOCK_EXPECT, in_tests)
        unbounded_channels += production_count(masked, UNBOUNDED_CHANNEL, in_tests)
    metrics, ambiguous = build_metrics(files, functions, structs, impls, too_many, dead,
                                        lock_expects, unbounded_channels)
    return {"files": files, "functions": functions, "structs": structs, "impls": impls,
            "too_many_arguments": too_many, "dead_code": dead,
            "lock_expects": lock_expects, "unbounded_channels": unbounded_channels,
            "metrics": metrics, "ambiguous": ambiguous}

def build_metrics(files, functions, structs, impls, too_many, dead,
                  lock_expects, unbounded_channels):
    metrics = {"production_lines:" + item.path: item.lines for item in files}
    ambiguous = {}

    def add(items, prefix, key):
        grouped = {}
        for item in items:
            grouped.setdefault(item.name, []).append(item)
        for name, group in grouped.items():
            if len(group) == 1:
                metrics[f"{prefix}:{name}"] = getattr(group[0], key)
            else:
                ambiguous[f"{prefix}:{name}"] = [f"{item.path}:{item.line}" for item in group]

    add(structs, "struct_fields", "fields")
    add(functions, "function_lines", "lines")
    inherent = {}
    for item in impls:
        if item.inherent:
            inherent.setdefault(item.name, []).append(item)
    for name, group in inherent.items():
        metrics[f"impl_methods:{name}"] = sum(item.methods for item in group)
    metrics["allow_too_many_arguments"], metrics["allow_dead_code"] = too_many, dead
    metrics["function_lines_max"] = max((item.lines for item in functions), default=0)
    metrics["runtime_production_lines"] = sum(
        item.lines for item in files if item.path.startswith(RUNTIME_PREFIX))
    metrics["lock_expects"] = lock_expects
    metrics["unbounded_channels"] = unbounded_channels
    return metrics, ambiguous

def load_budget(path):
    try:
        raw = json.loads(Path(path).read_text(encoding="utf-8"))
    except OSError as error:
        raise ReportError(f"cannot read budget {path}: {error}") from error
    except json.JSONDecodeError as error:
        raise ReportError(f"invalid JSON in budget {path}: {error}") from error
    if not isinstance(raw, dict): raise ReportError("budget root must be a JSON object")
    if raw.get("version", 1) != 1:
        raise ReportError(f"unsupported budget version: {raw.get('version')!r}")
    metrics = raw.get("metrics")
    if not isinstance(metrics, dict): raise ReportError("budget must contain a 'metrics' object")
    budget = {}
    for key, value in metrics.items():
        if not isinstance(key, str) or isinstance(value, bool) or not isinstance(value, int) or value < 0:
            raise ReportError(f"budget for {key!r} must be a non-negative integer")
        budget[key] = value
    missing = [metric for metric in REQUIRED_METRICS if metric not in budget]
    if missing:
        raise ReportError("budget is missing required metric(s): " + ", ".join(missing))
    return budget

def check_budget(budget, metrics, ambiguous):
    results, errors, invalid, exceeded = [], [], False, False
    for metric, limit in budget.items():
        if metric in ambiguous:
            status, actual, invalid = "ambiguous", None, True
            errors.append(f"{metric}: ambiguous ({', '.join(ambiguous[metric])})")
        elif metric not in metrics:
            status, actual, invalid = "missing", None, True
            errors.append(f"{metric}: no such metric")
        else:
            actual = metrics[metric]
            status = "ok" if actual <= limit else "exceeded"
            if status == "exceeded":
                exceeded = True
                errors.append(f"{metric}: {actual} exceeds budget {limit}")
        results.append({"metric": metric, "actual": actual, "budget": limit, "status": status})
    return results, errors, 2 if invalid else (1 if exceeded else 0)

def payload(data):
    def rows(items, key, limit):
        return [item._asdict() for item in sorted(items, key=key)[:limit]]

    return {
        "scope": "crates/*/src/**/*.rs",
        "heuristics": "lexical; production lines exclude inline modules gated by a test-only cfg predicate",
        "counts": {"files": len(data["files"]), "functions": len(data["functions"]),
                   "structs": len(data["structs"]), "impls": len(data["impls"])},
        "top_files": [{"path": item.path, "production_lines": item.lines} for item in
                      sorted(data["files"], key=lambda item: (-item.lines, item.path))[:15]],
        "top_functions": rows(data["functions"], lambda item: (-item.lines, item.name, item.path), 15),
        "top_structs": rows(data["structs"], lambda item: (-item.fields, item.name, item.path), 10),
        "top_impls": rows(data["impls"], lambda item: (-item.methods, item.name, item.path), 10),
        "allow_attributes": {"too_many_arguments": data["too_many_arguments"],
                             "dead_code": data["dead_code"]},
        "ratchet": {"function_lines_max": data["metrics"]["function_lines_max"],
                    "runtime_production_lines": data["metrics"]["runtime_production_lines"],
                    "lock_expects": data["lock_expects"],
                    "unbounded_channels": data["unbounded_channels"]},
    }

def print_report(data):
    counts = (report := payload(data))["counts"]
    lines = ["Limina architecture report",
             "Scope: production Rust under crates/*/src; lexical heuristics, not AST metrics.",
             f"Files: {counts['files']}  Functions: {counts['functions']}  "
             f"Structs: {counts['structs']}  Impls: {counts['impls']}", "", "Largest production files:"]
    lines += [f"  {item['production_lines']:>6}  {item['path']}" for item in report["top_files"]]
    lines += ["", "Largest production functions:"]
    lines += [f"  {item['lines']:>5}  {item['name']}  ({item['path']}:{item['line']})"
              for item in report["top_functions"]]
    lines += ["", "Structs by field count:"]
    lines += [f"  {item['fields']:>5}  {item['name']}  ({item['path']})"
              for item in report["top_structs"]]
    lines += ["", "Impls by method count:"]
    lines += [f"  {item['methods']:>5}  {item['name']}  ({item['path']})"
              for item in report["top_impls"]]
    ratchet = report["ratchet"]
    lines += ["", f"Allow attributes: too_many_arguments={data['too_many_arguments']} "
                  f"dead_code={data['dead_code']}",
              f"Ratchet metrics: function_lines_max={ratchet['function_lines_max']} "
              f"runtime_production_lines={ratchet['runtime_production_lines']} "
              f"lock_expects={ratchet['lock_expects']} "
              f"unbounded_channels={ratchet['unbounded_channels']}"]
    print("\n".join(lines))

def shown(path):
    try: return Path(path).resolve().relative_to(ROOT).as_posix()
    except (OSError, ValueError): return str(path)

def main(argv=None):
    parser = argparse.ArgumentParser(description="Read-only architecture report and budget ratchet.")
    parser.add_argument("--json", action="store_true", help="machine-readable report")
    parser.add_argument("--check", action="store_true", help="check the budget ratchet")
    parser.add_argument("--budget", metavar="PATH", help="budget JSON used with --check")
    args = parser.parse_args(argv)
    try:
        data = analyze(ROOT)
    except ReportError as error:
        print(f"arch_report: error: {error}", file=sys.stderr)
        return 2
    if args.check:
        path = Path(args.budget or os.environ.get(BUDGET_ENV) or DEFAULT_BUDGET)
        try:
            budget = load_budget(path)
            results, errors, code = check_budget(budget, data["metrics"], data["ambiguous"])
        except ReportError as error:
            print(f"arch_report: error: {error}", file=sys.stderr); return 2
        if args.json:
            print(json.dumps({"budget": shown(path), "passed": code == 0,
                              "results": results, "errors": errors}, indent=2, sort_keys=True))
        else:
            for item in results:
                actual = "?" if item["actual"] is None else item["actual"]
                print(f"  {item['status']:<9} {item['metric']}  {actual} <= {item['budget']}")
            for error in errors:
                print(f"  error: {error}")
            print(f"arch budget check {'PASS' if code == 0 else 'FAIL'} ({shown(path)})")
        return code
    if args.json: print(json.dumps(payload(data), indent=2, sort_keys=True))
    else: print_report(data)
    return 0

if __name__ == "__main__":
    sys.exit(main())
