#!/usr/bin/env python3
"""Unit tests for `scripts/check-code-quality-gates.py`."""

from __future__ import annotations

import importlib.util
import pathlib
import sys
import tempfile
import unittest

SCRIPT_PATH = pathlib.Path(__file__).with_name("check-code-quality-gates.py")
SPEC = importlib.util.spec_from_file_location("check_code_quality_gates", SCRIPT_PATH)
assert SPEC is not None and SPEC.loader is not None
GATE = importlib.util.module_from_spec(SPEC)
# Register in sys.modules before exec_module so Python 3.14+ dataclasses can resolve cls.__module__.
sys.modules[SPEC.name] = GATE
SPEC.loader.exec_module(GATE)


class CodeQualityGateTests(unittest.TestCase):
    """Verify lexer accuracy, #[cfg(test)] stripping, ratchet rules, and anyhow bans."""

    def test_ignores_braces_inside_strings_and_comments(self) -> None:
        src = '\n'.join(
            [
                "pub fn demo() {",
                '    let a = "}}} not closing";',
                '    let b = r#"{{{ raw string"#;',
                "    /* nested /* comment } */ still comment */",
                "    // line comment }",
                "    let c = '}';",
                "}",
            ]
        )
        prod = GATE.extract_prod_lines(src)
        self.assertEqual(len(prod), 7)
        # Body is only 7 lines, well below 100.
        self.assertEqual(GATE.measure_functions("crates/x/src/lib.rs", prod), {})

    def test_strips_cfg_test_module_before_counting(self) -> None:
        body = ["    let x = 1;"] * 120
        src = "\n".join(
            [
                "pub fn short_prod() {",
                "    let ok = true;",
                "}",
                "#[cfg(test)]",
                "mod tests {",
                "    fn huge_test() {",
                *body,
                "    }",
                "}",
            ]
        )
        prod = GATE.extract_prod_lines(src)
        self.assertEqual(len(prod), 3)
        self.assertEqual(GATE.measure_functions("crates/x/src/lib.rs", prod), {})

    def test_strips_multiline_cfg_test_module_and_recognizes_tests_prefix(self) -> None:
        body = ["    let x = 1;"] * 120
        src = "\n".join(
            [
                "pub fn short_prod() {}",
                "#[cfg(all(",
                "    test,",
                '    feature = "native"',
                "))]",
                "#[allow(",
                "    clippy::unwrap_used",
                ")]",
                "mod tests {",
                "    fn huge_test() {",
                *body,
                "    }",
                "}",
            ]
        )
        prod = GATE.extract_prod_lines(src)
        self.assertEqual(len(prod), 1)
        self.assertTrue(
            GATE.is_test_or_vendor_path(pathlib.Path("crates/turn-service/src/tests_phase_b.rs"))
        )

    def test_preserves_cfg_not_test_production_items(self) -> None:
        src = "\n".join(
            [
                "#[cfg(not(test))]",
                "pub fn prod_only() {",
                "    let x = 1;",
                "}",
                "#[cfg(all(not(test), unix))]",
                "pub fn prod_unix() {}",
                "#[cfg(all(test, not(target_family = \"wasm\")))]",
                "mod native_tests {",
                "    fn helper() {}",
                "}",
            ]
        )
        prod = GATE.extract_prod_lines(src)
        self.assertEqual(len(prod), 6)
        self.assertTrue(any("prod_only" in raw for _, raw, _ in prod))
        self.assertTrue(any("prod_unix" in raw for _, raw, _ in prod))
        self.assertFalse(any("native_tests" in raw for _, raw, _ in prod))

    def test_detects_oversized_prod_function(self) -> None:
        body = ["    let x = 1;"] * 105
        src = "\n".join(["pub fn too_long() {", *body, "}"])
        prod = GATE.extract_prod_lines(src)
        measured = GATE.measure_functions("crates/x/src/lib.rs", prod)
        self.assertEqual(measured, {"crates/x/src/lib.rs::too_long": 107})

    def test_ratchet_rejects_new_growth_and_stale_entries(self) -> None:
        errors = GATE.evaluate_ratchet(
            current={"a.rs": 1200, "b.rs": 1050},
            baseline={"a.rs": 1100, "old.rs": 1020},
            kind="file",
            limit=1000,
        )
        self.assertTrue(any("GREW" in e and "a.rs" in e for e in errors))
        self.assertTrue(any("NEW" in e and "b.rs" in e for e in errors))
        self.assertTrue(any("STALE" in e and "old.rs" in e for e in errors))

    def test_forbids_anyhow_in_library_crate_but_allows_binary_crate(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            # Library crate with anyhow in Cargo.toml and src/lib.rs -> rejected
            lib_dir = root / "crates" / "mylib"
            (lib_dir / "src").mkdir(parents=True)
            (lib_dir / "Cargo.toml").write_text(
                '[package]\nname = "mylib"\n[dependencies]\nanyhow = "1"\n',
                encoding="utf-8",
            )
            (lib_dir / "src" / "lib.rs").write_text(
                "pub fn f() -> anyhow::Result<()> { Ok(()) }\n",
                encoding="utf-8",
            )
            # Binary-only crate with anyhow -> allowed
            bin_dir = root / "crates" / "mycli"
            (bin_dir / "src").mkdir(parents=True)
            (bin_dir / "Cargo.toml").write_text(
                '[package]\nname = "mycli"\n[dependencies]\nanyhow = "1"\n',
                encoding="utf-8",
            )
            (bin_dir / "src" / "main.rs").write_text(
                "fn main() -> anyhow::Result<()> { Ok(()) }\n",
                encoding="utf-8",
            )

            report = GATE.scan_workspace(root)
            self.assertEqual(len(report.library_anyhow_hits), 2)
            self.assertTrue(all("mylib" in h for h in report.library_anyhow_hits))


if __name__ == "__main__":
    unittest.main()
