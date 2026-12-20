#!/usr/bin/env python3
"""Workspace CI quality gates:
1. Strictly forbid `anyhow` in all workspace library crates (Cargo.toml, including
   renamed dependencies / target-specific tables, and production src/).
2. Enforce production source file size (<= 1000 lines) and function size (<= 100 lines)
   with a strictly monotonic ratchet baseline (`scripts/size-gate-baseline.json`).
"""

from __future__ import annotations

import argparse
import glob
import json
import pathlib
import re
import sys
import tomllib
from collections import Counter
from dataclasses import dataclass

MAX_PROD_FILE_LINES = 1000
MAX_PROD_FN_LINES = 100
DEFAULT_BASELINE = pathlib.Path("scripts/size-gate-baseline.json")

FN_DECL_RE = re.compile(
    r"^\s*(?:pub(?:\([^)]*\))?\s+)?"
    r"(?:default\s+)?"
    r"(?:const\s+)?"
    r"(?:async\s+)?"
    r"(?:unsafe\s+)?"
    r'(?:extern\s+(?:"[^"]+"\s+)?)?'
    r"fn\s+([A-Za-z_][A-Za-z0-9_]*)\b"
)
MOD_DECL_RE = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+([A-Za-z_][A-Za-z0-9_]*)\s*;")


@dataclass(frozen=True)
class GateReport:
    """Measured violations and library-anyhow hits across a workspace root."""

    oversized_files: dict[str, int]
    oversized_functions: dict[str, int]
    library_anyhow_hits: list[str]


def is_test_or_vendor_path(rel_path: pathlib.Path) -> bool:
    """Return True for vendored, benchmark, or test-only Rust source paths."""
    parts = rel_path.parts
    if any(p in {"vendor", "tests", "benches", "test-support"} for p in parts):
        return True
    name = rel_path.name
    if (
        name.startswith("test_")
        or name.startswith("tests_")
        or name.endswith("_test.rs")
        or name.endswith("_tests.rs")
        or name == "tests.rs"
    ):
        return True
    return any(p.startswith("test_") or p.endswith("_tests") for p in parts[:-1])


# ---------------------------------------------------------------------------
# 3-valued `#[cfg(...)]` evaluator under `test = false`
# ---------------------------------------------------------------------------

def _split_top_level_args(expr: str) -> list[str]:
    """Split a comma-separated cfg argument list at top-level parenthesis depth."""
    args: list[str] = []
    depth = 0
    start = 0
    for i, ch in enumerate(expr):
        if ch == "(":
            depth += 1
        elif ch == ")":
            depth = max(0, depth - 1)
        elif ch == "," and depth == 0:
            part = expr[start:i].strip()
            if part:
                args.append(part)
            start = i + 1
    tail = expr[start:].strip()
    if tail:
        args.append(tail)
    return args


def _eval_cfg_with_test_false(expr: str) -> bool | None:
    """Evaluate a Rust `cfg(...)` predicate assuming `test = false` and all other
    predicates are unknown (`None`). Returns `False` iff the item cannot compile
    in any non-test build.
    """
    s = expr.strip()
    if s == "test":
        return False
    for op in ("not", "all", "any"):
        if s.startswith(f"{op}(") and s.endswith(")"):
            # Verify the opening `(` matches the final `)`.
            depth = 0
            matched_end = False
            for idx in range(len(op), len(s)):
                if s[idx] == "(":
                    depth += 1
                elif s[idx] == ")":
                    depth -= 1
                    if depth == 0:
                        matched_end = idx == len(s) - 1
                        break
            if not matched_end:
                continue
            inner = s[len(op) + 1 : -1].strip()
            if op == "not":
                val = _eval_cfg_with_test_false(inner)
                return None if val is None else (not val)
            vals = [_eval_cfg_with_test_false(arg) for arg in _split_top_level_args(inner)]
            if op == "all":
                if any(v is False for v in vals):
                    return False
                if vals and all(v is True for v in vals):
                    return True
                return None
            # op == "any"
            if any(v is True for v in vals):
                return True
            if vals and all(v is False for v in vals):
                return False
            return None
    return None


def is_test_only_cfg_attr(attr_text: str) -> bool:
    """Return True iff `#[cfg(...)]` cannot be enabled when `test = false`."""
    stripped = attr_text.strip()
    if not (stripped.startswith("#[cfg(") and stripped.endswith(")]")):
        return False
    inner = stripped[len("#[cfg(") : -2]
    return _eval_cfg_with_test_false(inner) is False


# ---------------------------------------------------------------------------
# Rust comment & string blanking (line-preserving)
# ---------------------------------------------------------------------------

def strip_rust_comments_and_strings(text: str) -> list[str]:
    """Return line-aligned code with string/char literals and comments blanked out.

    Preserves line count and newlines so brace/semicolon/comma scanning never sees
    punctuation inside comments or string literals.
    """
    out: list[str] = []
    n = len(text)
    i = 0
    block_comment_depth = 0

    while i < n:
        ch = text[i]
        nxt = text[i + 1] if i + 1 < n else ""

        if block_comment_depth > 0:
            if ch == "/" and nxt == "*":
                block_comment_depth += 1
                out.append("  ")
                i += 2
            elif ch == "*" and nxt == "/":
                block_comment_depth -= 1
                out.append("  ")
                i += 2
            elif ch == "\n":
                out.append("\n")
                i += 1
            else:
                out.append(" ")
                i += 1
            continue

        if ch == "/" and nxt == "/":
            while i < n and text[i] != "\n":
                out.append(" ")
                i += 1
            continue

        if ch == "/" and nxt == "*":
            block_comment_depth = 1
            out.append("  ")
            i += 2
            continue

        # Raw string literal: r#"..."#, br#"..."#, cr#"..."#
        if ch in {"r", "b", "c"}:
            raw_start = i
            j = i
            if ch in {"b", "c"} and j + 1 < n and text[j + 1] == "r":
                j += 1
            if text[j] == "r":
                k = j + 1
                while k < n and text[k] == "#":
                    k += 1
                if k < n and text[k] == '"':
                    hashes = k - (j + 1)
                    out.append(" " * (k - raw_start + 1))
                    i = k + 1
                    closing = '"' + ("#" * hashes)
                    while i < n:
                        if text.startswith(closing, i):
                            out.append(" " * len(closing))
                            i += len(closing)
                            break
                        out.append("\n" if text[i] == "\n" else " ")
                        i += 1
                    continue

        if ch == '"':
            out.append(" ")
            i += 1
            while i < n:
                if text[i] == "\\" and i + 1 < n:
                    out.append(" ")
                    out.append("\n" if text[i + 1] == "\n" else " ")
                    i += 2
                    continue
                if text[i] == '"':
                    out.append(" ")
                    i += 1
                    break
                out.append("\n" if text[i] == "\n" else " ")
                i += 1
            continue

        if ch == "'":
            if i + 2 < n and text[i + 1] == "\\":
                k = i + 2
                while k < n and text[k] != "'" and text[k] != "\n" and k - i <= 12:
                    k += 1
                if k < n and text[k] == "'":
                    out.append(" " * (k - i + 1))
                    i = k + 1
                    continue
            elif i + 2 < n and text[i + 2] == "'" and text[i + 1] != "\n":
                out.append("   ")
                i += 3
                continue

        out.append(ch)
        i += 1

    return "".join(out).splitlines()


# ---------------------------------------------------------------------------
# Test-only item & external test-module stripping
# ---------------------------------------------------------------------------

def cfg_test_attr_end(clean_lines: list[str], start: int) -> int | None:
    """If `clean_lines[start]` begins a test-only `#[cfg(...)]` attribute,
    return the 0-based index of its closing line; otherwise return None.
    """
    first = clean_lines[start].lstrip()
    if not first.startswith("#[cfg("):
        return None
    buf = []
    bracket_depth = 0
    for j in range(start, len(clean_lines)):
        line = clean_lines[j]
        buf.append(line)
        bracket_depth += line.count("[") - line.count("]")
        if bracket_depth <= 0:
            joined = " ".join(buf)
            return j if is_test_only_cfg_attr(joined) else None
    return None


def _skip_attached_attrs(clean_lines: list[str], start: int) -> int:
    """Advance past blank lines and additional outer attributes attached to an item."""
    j = start
    n = len(clean_lines)
    while j < n:
        s = clean_lines[j].strip()
        if s == "":
            j += 1
            continue
        if s.startswith("#["):
            depth = s.count("[") - s.count("]")
            j += 1
            while j < n and depth > 0:
                depth += clean_lines[j].count("[") - clean_lines[j].count("]")
                j += 1
            continue
        break
    return j


def _skip_test_item(clean_lines: list[str], start: int) -> tuple[int, str | None]:
    """Skip one Rust item/statement/field guarded by a test-only `#[cfg(...)]`.

    Handles:
    - External module declarations (`mod foo;`) -> returns module name for recursive exclusion.
    - Semicolon-terminated items/statements.
    - Comma-terminated struct/enum/initializer fields without consuming enclosing `}`.
    - Brace-delimited items (`mod tests { ... }`, `fn foo() { ... }`, `impl ... { ... }`).
    """
    n = len(clean_lines)
    if start >= n:
        return n, None

    mod_match = MOD_DECL_RE.match(clean_lines[start])
    if mod_match:
        return start + 1, mod_match.group(1)

    brace_depth = 0
    paren_depth = 0
    bracket_depth = 0
    started_brace = False

    for j in range(start, n):
        line = clean_lines[j]
        for ch in line:
            if ch == "{":
                brace_depth += 1
                started_brace = True
            elif ch == "}":
                brace_depth -= 1
                if started_brace and brace_depth == 0:
                    return j + 1, None
                if brace_depth < 0:
                    # Hit enclosing block's closing brace (e.g. last field without trailing comma).
                    return j, None
            elif ch == "(":
                paren_depth += 1
            elif ch == ")":
                paren_depth = max(0, paren_depth - 1)
            elif ch == "[":
                bracket_depth += 1
            elif ch == "]":
                bracket_depth = max(0, bracket_depth - 1)
            elif ch in {";", ","} and not started_brace and brace_depth == 0 and paren_depth == 0 and bracket_depth == 0:
                return j + 1, None

    return n, None


def extract_prod_lines_and_test_mods(
    raw_text: str,
) -> tuple[list[tuple[int, str, str]], list[str]]:
    """Return `(prod_lines, excluded_external_mod_names)`.

    `prod_lines` is a list of `(1-based lineno, raw_line, clean_line)` excluding
    items whose `#[cfg(...)]` cannot be enabled when `test = false`.
    """
    raw_lines = raw_text.splitlines()
    clean_lines = strip_rust_comments_and_strings(raw_text)
    if len(clean_lines) < len(raw_lines):
        clean_lines.extend([""] * (len(raw_lines) - len(clean_lines)))

    result: list[tuple[int, str, str]] = []
    excluded_mods: list[str] = []
    i = 0
    n = len(raw_lines)

    while i < n:
        attr_end = cfg_test_attr_end(clean_lines, i)
        if attr_end is not None:
            item_start = _skip_attached_attrs(clean_lines, attr_end + 1)
            next_i, mod_name = _skip_test_item(clean_lines, item_start)
            if mod_name is not None:
                excluded_mods.append(mod_name)
            i = next_i
            continue
        result.append((i + 1, raw_lines[i], clean_lines[i]))
        i += 1

    return result, excluded_mods


def extract_prod_lines(raw_text: str) -> list[tuple[int, str, str]]:
    """Convenience wrapper returning only retained production lines."""
    prod_lines, _ = extract_prod_lines_and_test_mods(raw_text)
    return prod_lines


# ---------------------------------------------------------------------------
# Function size measurement (retained production lines, delimiter-aware)
# ---------------------------------------------------------------------------

def measure_functions(
    rel_posix: str, prod_lines: list[tuple[int, str, str]]
) -> dict[str, int]:
    """Measure production function line spans for one file using retained production lines.

    Ignores semicolons nested inside `[T; N]` array types or parentheses in the signature.
    Returns `{ "<path>::<fn_name>" (or `#2`, `#3` on duplicate names): retained_line_span }`
    for every function strictly exceeding `MAX_PROD_FN_LINES`.
    """
    oversized: dict[str, int] = {}
    name_counts: Counter[str] = Counter()
    idx = 0
    total = len(prod_lines)

    while idx < total:
        _lineno, _raw, clean = prod_lines[idx]
        match = FN_DECL_RE.match(clean)
        if not match:
            idx += 1
            continue

        fn_name = match.group(1)
        j = idx
        brace_depth = 0
        paren_depth = 0
        bracket_depth = 0
        started_body = False
        ended_semi = False

        while j < total:
            _, _, cur = prod_lines[j]
            for ch in cur:
                if ch == "{":
                    brace_depth += 1
                    started_body = True
                elif ch == "}":
                    brace_depth -= 1
                    if started_body and brace_depth == 0:
                        break
                elif ch == "(":
                    paren_depth += 1
                elif ch == ")":
                    paren_depth = max(0, paren_depth - 1)
                elif ch == "[":
                    bracket_depth += 1
                elif ch == "]":
                    bracket_depth = max(0, bracket_depth - 1)
                elif (
                    ch == ";"
                    and not started_body
                    and brace_depth == 0
                    and paren_depth == 0
                    and bracket_depth == 0
                ):
                    ended_semi = True
                    break
            if ended_semi or (started_body and brace_depth == 0):
                break
            j += 1

        if started_body and not ended_semi and brace_depth == 0:
            # Count retained production lines so stripped #[cfg(test)] blocks do not inflate span.
            span = j - idx + 1
            name_counts[fn_name] += 1
            if span > MAX_PROD_FN_LINES:
                suffix = f"#{name_counts[fn_name]}" if name_counts[fn_name] > 1 else ""
                oversized[f"{rel_posix}::{fn_name}{suffix}"] = span
            idx = j + 1
        else:
            idx += 1

    return oversized


# ---------------------------------------------------------------------------
# Workspace & library discovery + TOML-based anyhow ban
# ---------------------------------------------------------------------------

def discover_workspace_crates(root: pathlib.Path) -> list[pathlib.Path]:
    """Discover all Cargo workspace member directories from root `Cargo.toml`."""
    root_manifest = root / "Cargo.toml"
    if not root_manifest.is_file():
        crates_dir = root / "crates"
        if crates_dir.is_dir():
            return sorted(p for p in crates_dir.iterdir() if p.is_dir() and (p / "Cargo.toml").is_file())
        return []

    data = tomllib.loads(root_manifest.read_text(encoding="utf-8"))
    ws = data.get("workspace")
    if not isinstance(ws, dict):
        return [root]

    excluded: set[pathlib.Path] = set()
    for pat in ws.get("exclude", []):
        for matched in glob.glob(str(root / pat)):
            excluded.add(pathlib.Path(matched).resolve())

    members: list[pathlib.Path] = []
    seen: set[pathlib.Path] = set()
    for pat in ws.get("members", []):
        for matched in sorted(glob.glob(str(root / pat))):
            p = pathlib.Path(matched).resolve()
            if p.is_dir() and (p / "Cargo.toml").is_file() and p not in excluded and p not in seen:
                seen.add(p)
                members.append(p)
    return members


def parse_manifest(crate_dir: pathlib.Path) -> dict:
    """Parse a crate's `Cargo.toml` with stdlib `tomllib`."""
    manifest = crate_dir / "Cargo.toml"
    if not manifest.is_file():
        return {}
    return tomllib.loads(manifest.read_text(encoding="utf-8"))


def is_library_crate(crate_dir: pathlib.Path, manifest_data: dict) -> bool:
    """Return True if the crate defines a Rust library target."""
    if "lib" in manifest_data:
        return True
    return (crate_dir / "src" / "lib.rs").is_file()


def check_library_manifest_anyhow(
    crate_dir: pathlib.Path, root: pathlib.Path, manifest_data: dict
) -> list[str]:
    """Flag any non-dev `anyhow` dependency (including renamed aliases and target-specific
    dependency tables) in a library crate's `Cargo.toml`.
    """
    hits: list[str] = []
    rel = (crate_dir / "Cargo.toml").relative_to(root).as_posix()

    def inspect_dep_table(table_name: str, deps: object) -> None:
        if not isinstance(deps, dict):
            return
        for dep_key, spec in deps.items():
            pkg_name = dep_key
            if isinstance(spec, dict) and isinstance(spec.get("package"), str):
                pkg_name = spec["package"]
            if pkg_name == "anyhow":
                hits.append(
                    f"{rel}: [{table_name}] depends on `anyhow` (as `{dep_key}`); "
                    "library crates must not depend on `anyhow`"
                )

    inspect_dep_table("dependencies", manifest_data.get("dependencies"))
    targets = manifest_data.get("target")
    if isinstance(targets, dict):
        for cfg_key, cfg_table in targets.items():
            if isinstance(cfg_table, dict):
                inspect_dep_table(
                    f"target.{cfg_key}.dependencies", cfg_table.get("dependencies")
                )

    return hits


def _excluded_child_paths(rs_path: pathlib.Path, mod_name: str) -> list[pathlib.Path]:
    """Resolve child file/directory paths for an external `mod <mod_name>;` declaration."""
    if rs_path.name in {"lib.rs", "main.rs", "mod.rs"}:
        base_dir = rs_path.parent
    else:
        base_dir = rs_path.parent / rs_path.stem
    return [base_dir / f"{mod_name}.rs", base_dir / mod_name]


def _is_under_any(path: pathlib.Path, excluded_paths: list[pathlib.Path]) -> bool:
    """Return True if `path` equals or is a descendant of any path in `excluded_paths`."""
    for ex in excluded_paths:
        if path == ex or ex in path.parents:
            return True
    return False


def scan_workspace(root: pathlib.Path) -> GateReport:
    """Scan all workspace crates for size-gate violations and library `anyhow` usage."""
    root = root.resolve()
    oversized_files: dict[str, int] = {}
    oversized_functions: dict[str, int] = {}
    library_anyhow_hits: list[str] = []

    for crate_dir in discover_workspace_crates(root):
        manifest_data = parse_manifest(crate_dir)
        lib_crate = is_library_crate(crate_dir, manifest_data)
        if lib_crate:
            library_anyhow_hits.extend(
                check_library_manifest_anyhow(crate_dir, root, manifest_data)
            )

        src_dir = crate_dir / "src"
        if not src_dir.is_dir():
            continue

        # Sort shallowest-first so parent module files (e.g. lib.rs, mod.rs) register
        # test-only child modules before those child files are scanned.
        rs_files = sorted(
            src_dir.rglob("*.rs"),
            key=lambda p: (len(p.parts), p.name not in {"lib.rs", "main.rs", "mod.rs"}, p.as_posix()),
        )
        excluded_mod_paths: list[pathlib.Path] = []

        for rs_path in rs_files:
            rel = rs_path.relative_to(root)
            if is_test_or_vendor_path(rel) or _is_under_any(rs_path, excluded_mod_paths):
                continue

            rel_posix = rel.as_posix()
            raw_text = rs_path.read_text(encoding="utf-8", errors="ignore")
            prod_lines, test_mods = extract_prod_lines_and_test_mods(raw_text)
            for mod_name in test_mods:
                excluded_mod_paths.extend(_excluded_child_paths(rs_path, mod_name))

            if lib_crate:
                for lineno, _raw, clean in prod_lines:
                    if re.search(r"\banyhow\b", clean):
                        library_anyhow_hits.append(
                            f"{rel_posix}:{lineno}: library crate production code must not use `anyhow`"
                        )

            if len(prod_lines) > MAX_PROD_FILE_LINES:
                oversized_files[rel_posix] = len(prod_lines)

            oversized_functions.update(measure_functions(rel_posix, prod_lines))

    return GateReport(
        oversized_files=dict(sorted(oversized_files.items())),
        oversized_functions=dict(sorted(oversized_functions.items())),
        library_anyhow_hits=library_anyhow_hits,
    )


# ---------------------------------------------------------------------------
# Strictly monotonic ratchet evaluation & safe baseline updates
# ---------------------------------------------------------------------------

def evaluate_ratchet(
    current: dict[str, int],
    baseline: dict[str, int],
    kind: str,
    limit: int,
) -> list[str]:
    """Compare current oversized items against the strictly monotonic ratchet baseline."""
    errors: list[str] = []

    for key, count in sorted(current.items()):
        if key not in baseline:
            errors.append(f"NEW oversized {kind} ({count} > {limit} lines): {key}")
        elif count > baseline[key]:
            errors.append(
                f"GREW oversized {kind} ({baseline[key]} -> {count} lines): {key}"
            )
        elif count < baseline[key]:
            errors.append(
                f"SHRUNK oversized {kind} ({baseline[key]} -> {count} lines; "
                f"run --update-baseline to tighten): {key}"
            )

    for key, allowed in sorted(baseline.items()):
        if key not in current:
            errors.append(
                f"STALE baseline {kind} entry (now <= {limit} lines or removed; "
                f"run --update-baseline): {key} (was {allowed})"
            )

    return errors


def check_baseline_regressions(
    current: dict[str, int],
    existing: dict[str, int],
    kind: str,
    limit: int,
) -> list[str]:
    """Return any new or grown entries that `--update-baseline` must refuse to approve."""
    regressions: list[str] = []
    for key, count in sorted(current.items()):
        if key not in existing:
            regressions.append(f"NEW oversized {kind} ({count} > {limit} lines): {key}")
        elif count > existing[key]:
            regressions.append(
                f"GREW oversized {kind} ({existing[key]} -> {count} lines): {key}"
            )
    return regressions


def write_baseline(baseline_path: pathlib.Path, report: GateReport) -> None:
    """Persist the sorted ratchet baseline JSON."""
    payload = {
        "max_prod_file_lines": MAX_PROD_FILE_LINES,
        "max_prod_fn_lines": MAX_PROD_FN_LINES,
        "files": report.oversized_files,
        "functions": report.oversized_functions,
    }
    baseline_path.write_text(
        json.dumps(payload, indent=2, sort_keys=False) + "\n",
        encoding="utf-8",
    )


def main(argv: list[str] | None = None) -> int:
    """CLI entrypoint for workspace quality gates."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--root",
        type=pathlib.Path,
        default=pathlib.Path("."),
        help="Repository root directory.",
    )
    parser.add_argument(
        "--baseline",
        type=pathlib.Path,
        default=DEFAULT_BASELINE,
        help="Path to the ratchet baseline JSON file (relative to --root unless absolute).",
    )
    parser.add_argument(
        "--update-baseline",
        action="store_true",
        help="Tighten the baseline file after shrinking or removing oversized items (rejects regressions).",
    )
    parser.add_argument(
        "--reset-baseline",
        action="store_true",
        help="Bootstrap or overwrite the baseline file without checking against previous allowances.",
    )
    args = parser.parse_args(argv)

    root = args.root.resolve()
    baseline_path = args.baseline if args.baseline.is_absolute() else (root / args.baseline)
    report = scan_workspace(root)

    if args.reset_baseline:
        write_baseline(baseline_path, report)
        print(
            f"Reset {baseline_path}: "
            f"{len(report.oversized_files)} grandfathered files, "
            f"{len(report.oversized_functions)} grandfathered functions."
        )
        return 0

    if args.update_baseline:
        if baseline_path.is_file():
            existing = json.loads(baseline_path.read_text(encoding="utf-8"))
            regressions = check_baseline_regressions(
                report.oversized_files,
                existing.get("files", {}),
                "file",
                MAX_PROD_FILE_LINES,
            ) + check_baseline_regressions(
                report.oversized_functions,
                existing.get("functions", {}),
                "function",
                MAX_PROD_FN_LINES,
            )
            if regressions:
                print(
                    "Refusing to update baseline because new or grown oversized items exist:",
                    file=sys.stderr,
                )
                for item in regressions:
                    print(f"  - {item}", file=sys.stderr)
                return 1
        write_baseline(baseline_path, report)
        print(
            f"Tightened {baseline_path}: "
            f"{len(report.oversized_files)} grandfathered files, "
            f"{len(report.oversized_functions)} grandfathered functions."
        )
        return 0

    failures: list[str] = []
    failures.extend(report.library_anyhow_hits)

    if not baseline_path.is_file():
        failures.append(
            f"Missing baseline file {baseline_path}; run with --reset-baseline to generate it."
        )
    else:
        baseline = json.loads(baseline_path.read_text(encoding="utf-8"))
        failures.extend(
            evaluate_ratchet(
                report.oversized_files,
                baseline.get("files", {}),
                "file",
                MAX_PROD_FILE_LINES,
            )
        )
        failures.extend(
            evaluate_ratchet(
                report.oversized_functions,
                baseline.get("functions", {}),
                "function",
                MAX_PROD_FN_LINES,
            )
        )

    if failures:
        print("Code quality gate failed:", file=sys.stderr)
        for item in failures:
            print(f"  - {item}", file=sys.stderr)
        return 1

    print(
        f"Code quality gate passed: 0 library anyhow usages, "
        f"{len(report.oversized_files)} grandfathered files (<= {MAX_PROD_FILE_LINES} limit), "
        f"{len(report.oversized_functions)} grandfathered functions (<= {MAX_PROD_FN_LINES} limit)."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
