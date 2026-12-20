#!/usr/bin/env python3
"""Unit tests for `scripts/check-code-quality-gates.py`."""

from __future__ import annotations

import importlib.util
import json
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
    """Verify lexer, cfg evaluator, ratchet monotonicity, workspace discovery, and anyhow ban."""

    def test_ignores_braces_inside_strings_and_comments(self) -> None:
        src = "\n".join(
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
        self.assertEqual(GATE.measure_functions("crates/x/src/lib.rs", prod), {})

    def test_cfg_three_valued_logic_under_test_false(self) -> None:
        self.assertTrue(GATE.is_test_only_cfg_attr("#[cfg(test)]"))
        self.assertTrue(GATE.is_test_only_cfg_attr('#[cfg(all(test, feature = "native"))]'))
        self.assertTrue(
            GATE.is_test_only_cfg_attr('#[cfg(all(test, not(target_family = "wasm")))]')
        )
        # Production-reachable cfgs must NOT be treated as test-only.
        self.assertFalse(GATE.is_test_only_cfg_attr("#[cfg(not(test))]"))
        self.assertFalse(GATE.is_test_only_cfg_attr("#[cfg(all(not(test), unix))]"))
        self.assertFalse(GATE.is_test_only_cfg_attr('#[cfg(any(test, feature = "exit"))]'))

    def test_strips_comma_delimited_test_struct_field_without_consuming_enclosing_block(self) -> None:
        body = ["    let x = 1;"] * 105
        src = "\n".join(
            [
                "pub fn builder() -> Foo {",
                "    Foo {",
                "        a: 1,",
                "        #[cfg(test)]",
                "        b: 2,",
                "    }",
                "}",
                "pub fn separate_long_fn() {",
                *body,
                "}",
            ]
        )
        prod = GATE.extract_prod_lines(src)
        measured = GATE.measure_functions("crates/x/src/lib.rs", prod)
        self.assertEqual(measured, {"crates/x/src/lib.rs::separate_long_fn": 107})

    def test_ignores_array_type_semicolon_in_fn_signature(self) -> None:
        body = ["    let _ = prefix[0];"] * 102
        src = "\n".join(
            [
                "pub fn read_frame(",
                "    prefix: [u8; 4],",
                ") -> [u8; 4] {",
                *body,
                "    prefix",
                "}",
            ]
        )
        prod = GATE.extract_prod_lines(src)
        measured = GATE.measure_functions("crates/x/src/lib.rs", prod)
        self.assertEqual(measured, {"crates/x/src/lib.rs::read_frame": 107})

    def test_measures_retained_production_lines_excluding_inline_test_blocks(self) -> None:
        # 96 prod lines + 10 test-only lines = 106 raw lines, but only 96 prod lines (<= 100).
        prod_body = ["    let x = 1;"] * 94
        test_block = ["    #[cfg(test)]", "    {", *(["        let t = 0;"] * 7), "    }"]
        src = "\n".join(["pub fn f() {", *prod_body, *test_block, "}"])
        prod = GATE.extract_prod_lines(src)
        self.assertEqual(GATE.measure_functions("crates/x/src/lib.rs", prod), {})

    def test_propagates_test_only_external_mod_exclusions(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            (root / "Cargo.toml").write_text(
                '[workspace]\nmembers = ["crates/*"]\n', encoding="utf-8"
            )
            cdir = root / "crates" / "core" / "src"
            (cdir / "simulation").mkdir(parents=True)
            (root / "crates" / "core" / "Cargo.toml").write_text(
                '[package]\nname = "core"\n', encoding="utf-8"
            )
            (cdir / "lib.rs").write_text("#[cfg(test)]\nmod simulation;\n", encoding="utf-8")
            (cdir / "simulation" / "mod.rs").write_text(
                "pub fn huge() {\n" + "    let x = 1;\n" * 120 + "}\n", encoding="utf-8"
            )
            report = GATE.scan_workspace(root)
            self.assertEqual(report.oversized_functions, {})

    def test_ratchet_is_strictly_monotonic_and_update_refuses_regressions(self) -> None:
        errors = GATE.evaluate_ratchet(
            current={"grew.rs": 1200, "new.rs": 1050, "shrunk.rs": 1010},
            baseline={"grew.rs": 1100, "shrunk.rs": 1050, "old.rs": 1020},
            kind="file",
            limit=1000,
        )
        self.assertTrue(any("GREW" in e and "grew.rs" in e for e in errors))
        self.assertTrue(any("NEW" in e and "new.rs" in e for e in errors))
        self.assertTrue(any("SHRUNK" in e and "shrunk.rs" in e for e in errors))
        self.assertTrue(any("STALE" in e and "old.rs" in e for e in errors))

        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            (root / "Cargo.toml").write_text(
                '[workspace]\nmembers = ["crates/*"]\n', encoding="utf-8"
            )
            cdir = root / "crates" / "demo"
            (cdir / "src").mkdir(parents=True)
            (cdir / "Cargo.toml").write_text('[package]\nname = "demo"\n', encoding="utf-8")
            (cdir / "src" / "lib.rs").write_text(
                "pub fn regressed() {\n" + "    let x = 1;\n" * 110 + "}\n",
                encoding="utf-8",
            )
            baseline = root / "baseline.json"
            baseline.write_text(
                json.dumps(
                    {
                        "max_prod_file_lines": 1000,
                        "max_prod_fn_lines": 100,
                        "files": {},
                        "functions": {"crates/demo/src/lib.rs::old_fn": 120},
                    }
                ),
                encoding="utf-8",
            )
            # Removing old_fn while adding regressed() must be rejected by --update-baseline.
            rc = GATE.main(["--root", str(root), "--baseline", str(baseline), "--update-baseline"])
            self.assertEqual(rc, 1)

    def test_forbids_aliased_anyhow_across_all_workspace_libraries(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            (root / "Cargo.toml").write_text(
                '[workspace]\nmembers = ["crates/*", "examples/demo"]\n', encoding="utf-8"
            )
            # Library in examples/ using renamed package = "anyhow"
            ex_dir = root / "examples" / "demo"
            (ex_dir / "src").mkdir(parents=True)
            (ex_dir / "Cargo.toml").write_text(
                '[package]\nname = "demo"\n'
                '[dependencies]\nreports = { package = "anyhow", version = "1" }\n',
                encoding="utf-8",
            )
            (ex_dir / "src" / "lib.rs").write_text("pub fn ok() {}\n", encoding="utf-8")

            # Binary-only crate with anyhow -> allowed
            bin_dir = root / "crates" / "mycli"
            (bin_dir / "src").mkdir(parents=True)
            (bin_dir / "Cargo.toml").write_text(
                '[package]\nname = "mycli"\n[dependencies]\nanyhow = "1"\n',
                encoding="utf-8",
            )
            (bin_dir / "src" / "main.rs").write_text(
                "fn main() -> anyhow::Result<()> { Ok(()) }\n", encoding="utf-8"
            )

            report = GATE.scan_workspace(root)
            self.assertEqual(len(report.library_anyhow_hits), 1)
            self.assertIn("examples/demo/Cargo.toml", report.library_anyhow_hits[0])


if __name__ == "__main__":
    unittest.main()
