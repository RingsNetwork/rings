#!/usr/bin/env python3
"""Workspace CI quality gates:
1. Strictly forbid `anyhow` in all library crates (Cargo.toml and production src/).
2. Enforce production source file size (<= 1000 lines) and function size (<= 100 lines)
   with a monotonic ratchet baseline (`scripts/size-gate-baseline.json`).
"""

from __future__ import annotations

import argparse
import json
import pathlib
import re
import sys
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
CFG_TEST_RE = re.compile(r"^\s*#\[cfg\((.*)\)\]\s*$", re.DOTALL)


def is_positive_cfg_test(attr_text: str) -> bool:
    """Return True if a `#[cfg(...)]` attribute enables a test-only item.

    Strips `not(...)` clauses before checking for `test` so production-only
    guards like `#[cfg(not(test))]` or `#[cfg(all(not(test), ...))]` are never
    treated as test-only code.
    """
    match = CFG_TEST_RE.match(attr_text.strip())
    if not match:
        return False
    positive = re.sub(r"\bnot\s*\([^)]*\)", "", match.group(1))
    return re.search(r"\btest\b", positive) is not None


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
    # Exclude test_model / test_* subdirectories under src/
    return any(p.startswith("test_") or p.endswith("_tests") for p in parts[:-1])


def strip_rust_comments_and_strings(text: str) -> list[str]:
    """Return line-aligned code with string/char literals and comments blanked out.

    Preserves line count and newlines so brace/semicolon scanning never sees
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

        # Line comment
        if ch == "/" and nxt == "/":
            while i < n and text[i] != "\n":
                out.append(" ")
                i += 1
            continue

        # Nested block comment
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

        # Normal string literal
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

        # Char literal (distinguished from lifetime `'a`)
        if ch == "'":
            if i + 2 < n and text[i + 1] == "\\":
                # Escaped char literal like `'\n'`, `'\''`, `'\x7f'`, `'\u{1234}'`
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


def cfg_test_attr_end(clean_lines: list[str], start: int) -> int | None:
    """If `clean_lines[start]` begins a `#[cfg(...test...)]` attribute (single- or multi-line),
    return the 0-based index of the closing line; otherwise return None.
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
            return j if is_positive_cfg_test(joined) else None
    return None


def extract_prod_lines(raw_text: str) -> list[tuple[int, str, str]]:
    """Return `(1-based lineno, raw_line, clean_line)` excluding `#[cfg(...test...)]` items."""
    raw_lines = raw_text.splitlines()
    clean_lines = strip_rust_comments_and_strings(raw_text)
    if len(clean_lines) < len(raw_lines):
        clean_lines.extend([""] * (len(raw_lines) - len(clean_lines)))

    result: list[tuple[int, str, str]] = []
    i = 0
    n = len(raw_lines)

    while i < n:
        attr_end = cfg_test_attr_end(clean_lines, i)
        if attr_end is not None:
            # Skip attributes/blank lines attached to the #[cfg(test)] item.
            j = attr_end + 1
            while j < n:
                s = clean_lines[j].strip()
                if s == "" or s.startswith("#["):
                    # Advance across multi-line attributes attached to the same test item.
                    if s.startswith("#[") and s.count("[") > s.count("]"):
                        depth_attr = s.count("[") - s.count("]")
                        j += 1
                        while j < n and depth_attr > 0:
                            depth_attr += clean_lines[j].count("[") - clean_lines[j].count("]")
                            j += 1
                        continue
                    j += 1
                    continue
                break
            if j < n:
                # Single-statement item (e.g. `#[cfg(test)] mod tests;`)
                if "{" not in clean_lines[j] and clean_lines[j].rstrip().endswith(";"):
                    i = j + 1
                    continue
                depth = 0
                started = False
                while j < n:
                    c = clean_lines[j]
                    depth += c.count("{") - c.count("}")
                    if "{" in c:
                        started = True
                    j += 1
                    if started and depth <= 0:
                        break
                    if not started and ";" in c:
                        break
                i = j
                continue
        result.append((i + 1, raw_lines[i], clean_lines[i]))
        i += 1

    return result


def measure_functions(
    rel_posix: str, prod_lines: list[tuple[int, str, str]]
) -> dict[str, int]:
    """Measure production function line spans for one file.

    Returns `{ "<path>::<fn_name>" (or `#2`, `#3` on duplicate names): line_span }`
    for every function strictly exceeding `MAX_PROD_FN_LINES`.
    """
    oversized: dict[str, int] = {}
    name_counts: Counter[str] = Counter()
    idx = 0
    total = len(prod_lines)

    while idx < total:
        lineno, _raw, clean = prod_lines[idx]
        match = FN_DECL_RE.match(clean)
        if not match:
            idx += 1
            continue

        fn_name = match.group(1)
        j = idx
        depth = 0
        started = False
        ended_semi = False

        while j < total:
            _, _, cur = prod_lines[j]
            if not started and "{" not in cur and ";" in cur:
                ended_semi = True
                break
            depth += cur.count("{") - cur.count("}")
            if "{" in cur:
                started = True
            if started and depth <= 0:
                break
            j += 1

        if started and not ended_semi:
            end_lineno = prod_lines[min(j, total - 1)][0]
            span = end_lineno - lineno + 1
            name_counts[fn_name] += 1
            if span > MAX_PROD_FN_LINES:
                suffix = f"#{name_counts[fn_name]}" if name_counts[fn_name] > 1 else ""
                oversized[f"{rel_posix}::{fn_name}{suffix}"] = span
            idx = j + 1
        else:
            idx += 1

    return oversized


def is_library_crate(crate_dir: pathlib.Path) -> bool:
    """Return True if the crate defines a Rust library target."""
    if (crate_dir / "src" / "lib.rs").is_file():
        return True
    manifest = crate_dir / "Cargo.toml"
    if manifest.is_file():
        text = manifest.read_text(encoding="utf-8", errors="ignore")
        if re.search(r"^\s*\[lib\]\s*$", text, re.MULTILINE):
            return True
    return False


def check_library_manifest_anyhow(crate_dir: pathlib.Path, root: pathlib.Path) -> list[str]:
    """Flag any non-dev `anyhow` dependency in a library crate's Cargo.toml."""
    manifest = crate_dir / "Cargo.toml"
    if not manifest.is_file():
        return []
    hits: list[str] = []
    section = ""
    rel = manifest.relative_to(root).as_posix()
    for lineno, line in enumerate(manifest.read_text(encoding="utf-8").splitlines(), 1):
        stripped = line.strip()
        if stripped.startswith("#"):
            continue
        if stripped.startswith("[") and stripped.endswith("]"):
            section = stripped
            continue
        if "dev-dependencies" in section:
            continue
        if re.match(r"^anyhow(?:\s*=|\.)", stripped) or re.search(r'"dep:anyhow"', stripped):
            hits.append(f"{rel}:{lineno}: library crate must not depend on `anyhow`")
    return hits


def scan_workspace(root: pathlib.Path) -> GateReport:
    """Scan all workspace crates for size-gate violations and library `anyhow` usage."""
    crates_dir = root / "crates"
    oversized_files: dict[str, int] = {}
    oversized_functions: dict[str, int] = {}
    library_anyhow_hits: list[str] = []

    for crate_dir in sorted(p for p in crates_dir.iterdir() if p.is_dir()):
        lib_crate = is_library_crate(crate_dir)
        if lib_crate:
            library_anyhow_hits.extend(check_library_manifest_anyhow(crate_dir, root))

        src_dir = crate_dir / "src"
        if not src_dir.is_dir():
            continue

        for rs_path in sorted(src_dir.rglob("*.rs")):
            rel = rs_path.relative_to(root)
            if is_test_or_vendor_path(rel):
                continue
            rel_posix = rel.as_posix()
            raw_text = rs_path.read_text(encoding="utf-8", errors="ignore")
            prod_lines = extract_prod_lines(raw_text)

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


def evaluate_ratchet(
    current: dict[str, int],
    baseline: dict[str, int],
    kind: str,
    limit: int,
) -> list[str]:
    """Compare current oversized items against the ratchet baseline."""
    errors: list[str] = []

    for key, count in sorted(current.items()):
        if key not in baseline:
            errors.append(
                f"NEW oversized {kind} ({count} > {limit} lines): {key}"
            )
        elif count > baseline[key]:
            errors.append(
                f"GREW oversized {kind} ({baseline[key]} -> {count} lines): {key}"
            )

    for key, allowed in sorted(baseline.items()):
        if key not in current:
            errors.append(
                f"STALE baseline {kind} entry (now <= {limit} lines or removed; "
                f"run --update-baseline): {key} (was {allowed})"
            )

    return errors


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
        help="Write the current oversized file/function counts to the baseline file.",
    )
    args = parser.parse_args(argv)

    root = args.root.resolve()
    baseline_path = args.baseline if args.baseline.is_absolute() else (root / args.baseline)
    report = scan_workspace(root)

    if args.update_baseline:
        write_baseline(baseline_path, report)
        print(
            f"Updated {baseline_path}: "
            f"{len(report.oversized_files)} grandfathered files, "
            f"{len(report.oversized_functions)} grandfathered functions."
        )
        return 0

    failures: list[str] = []
    failures.extend(report.library_anyhow_hits)

    if not baseline_path.is_file():
        failures.append(
            f"Missing baseline file {baseline_path}; run with --update-baseline to generate it."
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
        f"{len(report.oversized_files)}/{len(report.oversized_files)} grandfathered files (<= {MAX_PROD_FILE_LINES} limit), "
        f"{len(report.oversized_functions)}/{len(report.oversized_functions)} grandfathered functions (<= {MAX_PROD_FN_LINES} limit)."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
