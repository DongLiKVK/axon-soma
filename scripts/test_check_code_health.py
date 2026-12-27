#!/usr/bin/env python3
"""Unit tests for scripts/check_code_health.py (stdlib unittest only)."""

from __future__ import annotations

import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import check_code_health as health  # noqa: E402


def _write(path: Path, content: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8", newline="\n")


def _git(repo: Path, *args: str) -> None:
    subprocess.run(
        ["git", "-C", str(repo), *args],
        check=True,
        capture_output=True,
    )


def _make_mini_repo(root: Path, *, init_git: bool = False) -> Path:
    """Create a valid minimal Axon Soma-shaped repo with 3 prod crates + tests."""
    _write(
        root / "Cargo.toml",
        (
            "[workspace]\n"
            'members = ["crates/axon-protocol", "crates/axon-session", "apps/soma-tui", "tests"]\n'
            "\n[workspace.lints.rust]\n"
            'unsafe_code = "forbid"\n'
        ),
    )
    _write(
        root / "crates" / "axon-protocol" / "Cargo.toml",
        '[package]\nname = "axon-protocol"\nversion = "0.1.0"\n\n[dependencies]\n',
    )
    _write(
        root / "crates" / "axon-protocol" / "src" / "lib.rs",
        "pub const VER: u8 = 1;\n\n#[test]\nfn proto_ok() {\n    assert_eq!(VER, 1);\n}\n",
    )
    _write(
        root / "crates" / "axon-session" / "Cargo.toml",
        (
            '[package]\nname = "axon-session"\nversion = "0.1.0"\n\n'
            '[dependencies]\naxon-protocol = { path = "../axon-protocol" }\n'
        ),
    )
    _write(
        root / "crates" / "axon-session" / "src" / "lib.rs",
        "pub fn ok() -> bool {\n    true\n}\n\n#[test]\nfn sess_ok() {\n    assert!(ok());\n}\n",
    )
    _write(
        root / "apps" / "soma-tui" / "Cargo.toml",
        (
            '[package]\nname = "soma-tui"\nversion = "0.1.0"\n\n'
            '[dependencies]\naxon-protocol = { path = "../axon-protocol" }\n'
            'axon-session = { path = "../axon-session" }\n'
        ),
    )
    _write(
        root / "apps" / "soma-tui" / "src" / "main.rs",
        "fn main() {}\n",
    )
    _write(
        root / "tests" / "Cargo.toml",
        (
            '[package]\nname = "axon-client-tests"\nversion = "0.1.0"\n\n'
            '[dependencies]\naxon-protocol = { path = "../crates/axon-protocol" }\n'
        ),
    )
    _write(
        root / "tests" / "tests" / "e2e.rs",
        "#[tokio::test]\nasync fn e2e_ok() {\n    assert_eq!(1, 1);\n}\n",
    )

    budget_path = root / "scripts" / "file_budget.json"
    budget = {
        "schema_version": 1,
        "limits": {
            "max_prod_crates": 3,
            "new_prod_file_hard_lines": 400,
        },
        "scan_roots": ["crates", "apps"],
        "test_harness_dir": "tests",
        "test_harness_crate": "axon-client-tests",
        "test_harness_allowed_deps": ["axon-protocol", "axon-session"],
        "forbidden_filenames": list(health.DEFAULT_FORBIDDEN_FILENAMES),
        "crate_layers": {
            "axon-protocol": 0,
            "axon-session": 1,
            "soma-tui": 5,
        },
        "crate_dependency_rules": {
            "axon-protocol": [],
            "axon-session": ["axon-protocol"],
            "soma-tui": ["axon-protocol", "axon-session"],
        },
        "file_line_ceilings": {},
    }
    _write(budget_path, health.format_budget_json(budget))

    if init_git:
        _git(root, "init")
        _git(root, "config", "user.email", "test@example.com")
        _git(root, "config", "user.name", "Test")
        _git(root, "add", ".")
        _git(root, "commit", "-m", "chore: baseline")
    return budget_path


class TestCheckCodeHealth(unittest.TestCase):
    def test_baseline_passes(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            budget_path = _make_mini_repo(root)
            self.assertEqual(
                health.main(["--repo", str(root), "--budget", str(budget_path)]), 0
            )

    def test_crate_cap_rejects_extra_prod_crate(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            budget_path = _make_mini_repo(root)
            _write(
                root / "crates" / "axon-extra" / "Cargo.toml",
                '[package]\nname = "axon-extra"\nversion = "0.1.0"\n\n[dependencies]\n',
            )
            _write(root / "crates" / "axon-extra" / "src" / "lib.rs", "pub fn x() {}\n")
            res = health.evaluate_repo(root, health.load_budget(budget_path))
            self.assertFalse(res["ok"])
            self.assertTrue(any("crate_cap:" in v for v in res["violations"]))

    def test_dag_rejects_reverse_cycle_and_external_axon_rs(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            budget_path = _make_mini_repo(root)
            # Reverse dependency + cycle: axon-protocol -> axon-session
            _write(
                root / "crates" / "axon-protocol" / "Cargo.toml",
                (
                    '[package]\nname = "axon-protocol"\nversion = "0.1.0"\n\n'
                    '[dependencies]\naxon-session = { path = "../axon-session" }\n'
                ),
            )
            res = health.evaluate_repo(root, health.load_budget(budget_path))
            self.assertFalse(res["ok"])
            self.assertTrue(any("non-decreasing layer edge" in v for v in res["violations"]))
            self.assertTrue(any("dependency cycle" in v for v in res["violations"]))

            # External ../axon-rs dependency
            _write(
                root / "crates" / "axon-protocol" / "Cargo.toml",
                (
                    '[package]\nname = "axon-protocol"\nversion = "0.1.0"\n\n'
                    '[dependencies]\naxon-core = { path = "../../../axon-rs/crates/axon-core" }\n'
                ),
            )
            res2 = health.evaluate_repo(root, health.load_budget(budget_path))
            self.assertFalse(res2["ok"])
            self.assertTrue(any("external_path_dep:" in v for v in res2["violations"]))

    def test_new_file_400_passes_401_fails_and_ratchet_tightens(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            budget_path = _make_mini_repo(root)
            new_file = root / "crates" / "axon-session" / "src" / "extra_mod.rs"
            _write(new_file, "\n".join(f"pub const A{i}: u32 = {i};" for i in range(400)) + "\n")
            self.assertTrue(health.evaluate_repo(root, health.load_budget(budget_path))["ok"])

            _write(new_file, "\n".join(f"pub const A{i}: u32 = {i};" for i in range(401)) + "\n")
            res = health.evaluate_repo(root, health.load_budget(budget_path))
            self.assertFalse(res["ok"])
            self.assertTrue(any("file_lines (new_file):" in v for v in res["violations"]))

            # Register a legacy ceiling at 500, verify +1 fails, shrink tightens, <=400 drops.
            budget = health.load_budget(budget_path)
            budget["file_line_ceilings"]["crates/axon-session/src/extra_mod.rs"] = 500
            _write(budget_path, health.format_budget_json(budget))

            _write(new_file, "\n".join(f"pub const A{i}: u32 = {i};" for i in range(501)) + "\n")
            self.assertFalse(health.evaluate_repo(root, health.load_budget(budget_path))["ok"])

            _write(new_file, "\n".join(f"pub const A{i}: u32 = {i};" for i in range(450)) + "\n")
            tight, changes = health.tighten_budget(root, health.load_budget(budget_path))
            self.assertEqual(
                tight["file_line_ceilings"]["crates/axon-session/src/extra_mod.rs"], 450
            )
            self.assertTrue(any("500 -> 450" in c for c in changes))

            _write(new_file, "\n".join(f"pub const A{i}: u32 = {i};" for i in range(380)) + "\n")
            dropped, changes2 = health.tighten_budget(root, tight)
            self.assertNotIn(
                "crates/axon-session/src/extra_mod.rs", dropped["file_line_ceilings"]
            )
            self.assertTrue(any("drop file_line_ceilings" in c for c in changes2))

    def test_forbidden_filenames_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            budget_path = _make_mini_repo(root)
            for name in ("utils.rs", "part1.rs"):
                _write(root / "crates" / "axon-session" / "src" / name, "pub fn f() {}\n")
            res = health.evaluate_repo(root, health.load_budget(budget_path))
            self.assertFalse(res["ok"])
            self.assertTrue(any("utils.rs" in v for v in res["violations"]))
            self.assertTrue(any("part1.rs" in v for v in res["violations"]))

    def test_unsafe_detection_ignores_strings_and_comments(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            budget_path = _make_mini_repo(root)
            safe_doc = (
                "// unsafe is mentioned in a comment\n"
                'pub const SAMPLE: &str = "pub unsafe async fn run() {}";\n'
                'pub const RAW: &str = r#"unsafe { let x = 1; }"#;\n'
                "pub const UNSAFE_CODE_OK: bool = true;\n"
            )
            target = root / "crates" / "axon-session" / "src" / "sample.rs"
            _write(target, safe_doc)
            self.assertTrue(health.evaluate_repo(root, health.load_budget(budget_path))["ok"])

            _write(target, safe_doc + "pub fn boom() { unsafe { let _ = 1; } }\n")
            res = health.evaluate_repo(root, health.load_budget(budget_path))
            self.assertFalse(res["ok"])
            self.assertTrue(any("unsafe_code:" in v for v in res["violations"]))

    def test_missing_workspace_forbid_unsafe_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            budget_path = _make_mini_repo(root)
            _write(
                root / "Cargo.toml",
                '[workspace]\nmembers = ["crates/axon-protocol", "crates/axon-session", "apps/soma-tui", "tests"]\n',
            )
            res = health.evaluate_repo(root, health.load_budget(budget_path))
            self.assertFalse(res["ok"])
            self.assertTrue(any("unsafe_code = \"forbid\"" in v for v in res["violations"]))

    def test_diff_base_catches_deleted_test_ignore_commented_assert_and_raised_budget(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            budget_path = _make_mini_repo(root, init_git=True)

            # Moving test to another file within the same crate passes.
            _write(
                root / "crates" / "axon-session" / "src" / "lib.rs",
                "pub fn ok() -> bool {\n    true\n}\n",
            )
            _write(
                root / "crates" / "axon-session" / "src" / "sub.rs",
                "#[test]\nfn sess_ok() {\n    assert!(crate::ok());\n}\n",
            )
            res_move = health.evaluate_repo(
                root, health.load_budget(budget_path), diff_base="HEAD"
            )
            self.assertTrue(res_move["ok"], f"unexpected: {res_move['violations']}")

            # Deleting a test fails.
            _write(
                root / "crates" / "axon-session" / "src" / "sub.rs",
                "pub fn placeholder() {}\n",
            )
            res_del = health.evaluate_repo(
                root, health.load_budget(budget_path), diff_base="HEAD"
            )
            self.assertFalse(res_del["ok"])
            self.assertTrue(any("test_regression:" in v for v in res_del["violations"]))
            self.assertTrue(any("test_deleted:" in v for v in res_del["violations"]))

            # Adding #[ignore] and commenting an assert fails (both untracked & tracked).
            _write(
                root / "crates" / "axon-session" / "src" / "sub.rs",
                (
                    "#[test]\n#[ignore]\nfn sess_ok() {\n"
                    "    // assert!(crate::ok());\n"
                    "}\n"
                ),
            )
            res_weak = health.evaluate_repo(
                root, health.load_budget(budget_path), diff_base="HEAD"
            )
            self.assertFalse(res_weak["ok"])
            self.assertTrue(any("test_ignored:" in v for v in res_weak["violations"]))
            self.assertTrue(any("assertion_commented:" in v for v in res_weak["violations"]))

            # Tracked file weakening also fails.
            _write(
                root / "crates" / "axon-protocol" / "src" / "lib.rs",
                "pub const VER: u8 = 1;\n\n#[test]\n#[ignore = \"flaky\"]\nfn proto_ok() {\n    // assert_eq!(VER, 1);\n}\n",
            )
            res_tracked = health.evaluate_repo(
                root, health.load_budget(budget_path), diff_base="HEAD"
            )
            self.assertFalse(res_tracked["ok"])
            self.assertTrue(
                any("test_ignored:" in v and "axon-protocol" in v for v in res_tracked["violations"])
            )
            self.assertTrue(
                any("assertion_commented:" in v and "axon-protocol" in v for v in res_tracked["violations"])
            )

            # Raising file_budget.json fails.
            b = json.loads(budget_path.read_text(encoding="utf-8"))
            b["limits"]["new_prod_file_hard_lines"] = 450
            b["file_line_ceilings"]["crates/axon-session/src/lib.rs"] = 500
            _write(budget_path, health.format_budget_json(b))
            res_budget = health.evaluate_repo(
                root, health.load_budget(budget_path), diff_base="HEAD"
            )
            self.assertFalse(res_budget["ok"])
            self.assertTrue(any("budget_raised:" in v for v in res_budget["violations"]))
            self.assertTrue(any("budget_expanded:" in v for v in res_budget["violations"]))

    def test_ui_file_line_ratchet_and_tighten(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            budget_path = _make_mini_repo(root)
            ui_js = root / "apps" / "soma-desktop" / "ui" / "feature.js"
            _write(ui_js, "\n".join(f"const x{i} = {i};" for i in range(600)) + "\n")
            self.assertTrue(health.evaluate_repo(root, health.load_budget(budget_path))["ok"])

            _write(ui_js, "\n".join(f"const x{i} = {i};" for i in range(601)) + "\n")
            res = health.evaluate_repo(root, health.load_budget(budget_path))
            self.assertFalse(res["ok"])
            self.assertTrue(any("ui_file_lines (new_file):" in v for v in res["violations"]))

            budget = health.load_budget(budget_path)
            budget["limits"]["new_ui_file_hard_lines"] = 600
            budget["ui_file_line_ceilings"] = {"apps/soma-desktop/ui/feature.js": 700}
            _write(budget_path, health.format_budget_json(budget))

            _write(ui_js, "\n".join(f"const x{i} = {i};" for i in range(701)) + "\n")
            res_over = health.evaluate_repo(root, health.load_budget(budget_path))
            self.assertFalse(res_over["ok"])
            self.assertTrue(any("ui_file_lines (ratcheted):" in v for v in res_over["violations"]))

            _write(ui_js, "\n".join(f"const x{i} = {i};" for i in range(650)) + "\n")
            tight, changes = health.tighten_budget(root, health.load_budget(budget_path))
            self.assertEqual(
                tight["ui_file_line_ceilings"]["apps/soma-desktop/ui/feature.js"], 650
            )
            self.assertTrue(any("700 -> 650" in c for c in changes))

            _write(ui_js, "\n".join(f"const x{i} = {i};" for i in range(590)) + "\n")
            dropped, changes2 = health.tighten_budget(root, tight)
            self.assertNotIn("apps/soma-desktop/ui/feature.js", dropped["ui_file_line_ceilings"])
            self.assertTrue(any("drop ui_file_line_ceilings" in c for c in changes2))

    def test_ui_diff_base_allows_initial_introduction_then_ratchets(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            budget_path = _make_mini_repo(root, init_git=True)
            _write(root / "apps" / "soma-desktop" / "ui" / "legacy.js", "const a = 1;\n")

            # First introduction when absent in base commit succeeds.
            b = json.loads(budget_path.read_text(encoding="utf-8"))
            b["limits"]["new_ui_file_hard_lines"] = 600
            b["ui_file_line_ceilings"] = {"apps/soma-desktop/ui/legacy.js": 650}
            _write(budget_path, health.format_budget_json(b))
            res_intro = health.evaluate_repo(
                root, health.load_budget(budget_path), diff_base="HEAD"
            )
            self.assertTrue(res_intro["ok"], f"unexpected: {res_intro['violations']}")

            # Commit UI budget, then verify raising or expanding fails.
            _git(root, "add", ".")
            _git(root, "commit", "-m", "chore: add ui ceilings")

            b["limits"]["new_ui_file_hard_lines"] = 700
            b["ui_file_line_ceilings"]["apps/soma-desktop/ui/legacy.js"] = 660
            b["ui_file_line_ceilings"]["apps/soma-desktop/ui/new_one.js"] = 700
            _write(budget_path, health.format_budget_json(b))
            res_raise = health.evaluate_repo(
                root, health.load_budget(budget_path), diff_base="HEAD"
            )
            self.assertFalse(res_raise["ok"])
            self.assertTrue(
                any("limits.new_ui_file_hard_lines" in v for v in res_raise["violations"])
            )
            self.assertTrue(
                any("ui_file_line_ceilings[apps/soma-desktop/ui/legacy.js]" in v for v in res_raise["violations"])
            )
            self.assertTrue(
                any("budget_expanded: new UI ceiling" in v for v in res_raise["violations"])
            )

    def test_ui_static_redline_scanner(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            budget_path = _make_mini_repo(root)
            ui_dir = root / "apps" / "soma-desktop" / "ui"
            _write(ui_dir / "safe.js", "node.textContent = 'ok';\n")
            _write(ui_dir / "safe.html", '<script src="/api.js"></script>\n')
            self.assertTrue(health.evaluate_repo(root, health.load_budget(budget_path))["ok"])

            _write(
                ui_dir / "bad.js",
                "a.innerHTML = 'x';\nb.outerHTML = 'y';\nc.insertAdjacentHTML('beforeend', 'z');\n",
            )
            _write(
                ui_dir / "bad.html",
                '<script src="https://cdn.example/a.js"></script>\n<link href="http://cdn.example/a.css" rel="stylesheet">\n',
            )
            res = health.evaluate_repo(root, health.load_budget(budget_path))
            self.assertFalse(res["ok"])
            redlines = [v for v in res["violations"] if v.startswith("ui_static_redline:")]
            self.assertEqual(len(redlines), 5, f"got: {redlines}")


if __name__ == "__main__":
    unittest.main()
