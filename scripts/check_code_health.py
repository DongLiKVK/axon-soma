#!/usr/bin/env python3
"""Axon Soma architecture, budget ratchet, and anti-weakening gate.

Stdlib-only (Python 3.10+). Enforces:
  1. Production crate cap (frozen at 13) and strict acyclic L0->L5 DAG with no
     escaping path dependencies (e.g. ../axon-rs).
  2. Production .rs file line ceilings (shrink-only ratchet; new files <= 400L).
  3. Forbidden catch-all basenames (utils.rs, helpers.rs, part1.rs, etc.).
  4. Zero `unsafe` keyword tokens in Rust code and `[workspace.lints.rust]`
     `unsafe_code = "forbid"` in root Cargo.toml.
  5. `--diff-base <rev>` anti-weakening checks: test count monotonicity, no
     vanished test function names per crate, no added `#[ignore]`, no newly
     commented-out assertions, and shrink-only `scripts/file_budget.json`.
"""

from __future__ import annotations

import argparse
from collections import Counter
from dataclasses import dataclass
import json
from pathlib import Path
import re
import subprocess
import sys
from typing import Any

try:
    import tomllib  # type: ignore[import-not-found]
except ModuleNotFoundError:  # pragma: no cover - Python 3.10 fallback
    tomllib = None  # type: ignore[assignment]


DEFAULT_LIMITS: dict[str, int] = {
    "max_prod_crates": 13,
    "new_prod_file_hard_lines": 400,
}

DEFAULT_SCAN_ROOTS: list[str] = ["crates", "apps"]
DEFAULT_TEST_HARNESS_DIR = "tests"
DEFAULT_UI_DIR = "apps/soma-desktop/ui"
DEFAULT_NEW_UI_FILE_HARD_LINES = 600
UI_LINE_EXTS: tuple[str, ...] = (".js", ".css", ".html")
UI_SCAN_EXTS: tuple[str, ...] = (".js", ".html")
UI_DOM_SINK_RE = re.compile(r"\.(?:innerHTML|outerHTML|insertAdjacentHTML)\b")
UI_EXTERNAL_TAG_RE = re.compile(
    r"""<(?:script|link)\b[^>]*(?:src|href)\s*=\s*["']https?://""",
    re.IGNORECASE,
)

DEFAULT_FORBIDDEN_FILENAMES: list[str] = [
    "utils.rs",
    "helpers.rs",
    "misc.rs",
    "common.rs",
    "extra.rs",
    "part1.rs",
    "part2.rs",
    "part3.rs",
    "part4.rs",
    "part5.rs",
    "part6.rs",
    "part7.rs",
    "part8.rs",
    "part9.rs",
]

DEFAULT_CRATE_LAYERS: dict[str, float] = {
    "axon-protocol": 0,
    "axon-ops-adapter": 1,
    "axon-cache": 1,
    "axon-session": 1,
    "axon-budget": 1,
    "axon-memory": 1,
    "axon-observability": 1,
    "axon-live-cut": 2,
    "axon-client-context": 3,
    "axon-gateway": 4,
    "soma-core": 4.5,
    "soma-tui": 5,
    "soma-desktop": 5,
}

_L1_DEPS = ["axon-protocol"]
_L4_5_DEPS = [
    "axon-budget",
    "axon-cache",
    "axon-client-context",
    "axon-gateway",
    "axon-live-cut",
    "axon-memory",
    "axon-observability",
    "axon-ops-adapter",
    "axon-protocol",
    "axon-session",
]

DEFAULT_CRATE_DEPENDENCY_RULES: dict[str, list[str]] = {
    "axon-protocol": [],
    "axon-ops-adapter": list(_L1_DEPS),
    "axon-cache": list(_L1_DEPS),
    "axon-session": list(_L1_DEPS),
    "axon-budget": list(_L1_DEPS),
    "axon-memory": list(_L1_DEPS),
    "axon-observability": list(_L1_DEPS),
    "axon-live-cut": ["axon-cache", "axon-protocol", "axon-session"],
    "axon-client-context": [
        "axon-budget",
        "axon-cache",
        "axon-live-cut",
        "axon-memory",
        "axon-ops-adapter",
        "axon-protocol",
        "axon-session",
    ],
    "axon-gateway": [
        "axon-budget",
        "axon-cache",
        "axon-client-context",
        "axon-observability",
        "axon-protocol",
    ],
    "soma-core": list(_L4_5_DEPS),
    "soma-tui": [
        "axon-budget",
        "axon-memory",
        "axon-observability",
        "axon-protocol",
        "soma-core",
    ],
    "soma-desktop": [
        "axon-budget",
        "axon-protocol",
        "soma-core",
    ],
}

DEFAULT_TEST_HARNESS_CRATE = "axon-client-tests"
DEFAULT_TEST_HARNESS_ALLOWED_DEPS: list[str] = list(_L4_5_DEPS)

SKIP_DIRS: frozenset[str] = frozenset({"target", ".git"})
TEST_FILE_RE = re.compile(r"^(?:tests|tests_.+)\.rs$")
UNSAFE_TOKEN_RE = re.compile(r"(?<![A-Za-z0-9_])unsafe(?![A-Za-z0-9_])")
TEST_ATTR_RE = re.compile(
    r"#\[\s*(?:core::prelude::v1::test|tokio::test|async_std::test|test)\b"
)
IGNORE_ATTR_RE = re.compile(r"#\[\s*ignore(?:\s*=\s*\"[^\"]*\")?\s*\]")
COMMENTED_ASSERT_RE = re.compile(
    r"^\s*//.*\b(?:assert|assert_eq|assert_ne|debug_assert|debug_assert_eq|debug_assert_ne)!"
)
FN_NAME_RE = re.compile(r"\bfn\s+([A-Za-z_][A-Za-z0-9_]*)\s*[<(]")
PATH_DEP_RE = re.compile(r'\bpath\s*=\s*"([^"]+)"')
WORKSPACE_DEP_SECTION_NAMES = ("dependencies", "dev-dependencies", "build-dependencies")


@dataclass(frozen=True)
class LexedLine:
    code: str
    depth_before: int
    depth_after: int
    in_multiline_before: bool


@dataclass(frozen=True)
class CrateInfo:
    scan_root: str
    dir_name: str
    package_name: str
    crate_dir: Path
    cargo_toml: Path


def _is_ident_char(ch: str) -> bool:
    return ch.isalnum() or ch == "_"


def lex_rust_lines(lines: list[str]) -> list[LexedLine]:
    """Lex Rust source lines into code-only text and brace depths.

    Strips // comments, nested /* ... */ block comments, regular/byte/C strings,
    raw strings (r#"..."#, br#"..."#, cr#"..."#), and char literals without
    misclassifying Rust lifetimes.
    """
    result: list[LexedLine] = []
    brace_depth = 0
    block_comment_depth = 0
    in_string = False
    raw_string_hashes: int | None = None

    for line in lines:
        depth_before = brace_depth
        in_multiline_before = (
            block_comment_depth > 0 or in_string or raw_string_hashes is not None
        )
        out: list[str] = []
        i = 0
        n = len(line)

        while i < n:
            if block_comment_depth > 0:
                if i + 1 < n and line[i] == "/" and line[i + 1] == "*":
                    block_comment_depth += 1
                    out.append("  ")
                    i += 2
                elif i + 1 < n and line[i] == "*" and line[i + 1] == "/":
                    block_comment_depth -= 1
                    out.append("  ")
                    i += 2
                else:
                    out.append(" ")
                    i += 1
                continue

            if raw_string_hashes is not None:
                if line[i] == '"':
                    hashes = 0
                    j = i + 1
                    while j < n and hashes < raw_string_hashes and line[j] == "#":
                        hashes += 1
                        j += 1
                    if hashes == raw_string_hashes:
                        out.append(" " * (1 + hashes))
                        raw_string_hashes = None
                        i = j
                        continue
                out.append(" ")
                i += 1
                continue

            if in_string:
                if line[i] == "\\" and i + 1 < n:
                    out.append("  ")
                    i += 2
                elif line[i] == '"':
                    in_string = False
                    out.append(" ")
                    i += 1
                else:
                    out.append(" ")
                    i += 1
                continue

            ch = line[i]

            if ch == "/" and i + 1 < n and line[i + 1] == "/":
                out.append(" " * (n - i))
                break

            if ch == "/" and i + 1 < n and line[i + 1] == "*":
                block_comment_depth = 1
                out.append("  ")
                i += 2
                continue

            if ch in ("r", "b", "c") and (i == 0 or not _is_ident_char(line[i - 1])):
                prefix_end = -1
                if ch in ("b", "c") and i + 1 < n and line[i + 1] == "r":
                    prefix_end = i + 1
                elif ch == "r":
                    prefix_end = i

                if prefix_end != -1:
                    j = prefix_end + 1
                    while j < n and line[j] == "#":
                        j += 1
                    if j < n and line[j] == '"':
                        raw_string_hashes = j - (prefix_end + 1)
                        out.append(" " * (j - i + 1))
                        i = j + 1
                        continue

                if ch in ("b", "c") and i + 1 < n and line[i + 1] == '"':
                    in_string = True
                    out.append("  ")
                    i += 2
                    continue

            if ch == '"':
                in_string = True
                out.append(" ")
                i += 1
                continue

            if ch == "'":
                if i + 1 < n and line[i + 1] == "\\":
                    j = i + 2
                    if j < n:
                        j += 1
                    while j < n and line[j] != "'":
                        j += 1
                    if j < n and line[j] == "'":
                        out.append(" " * (j - i + 1))
                        i = j + 1
                        continue
                elif i + 2 < n and line[i + 1] != "'" and line[i + 2] == "'":
                    out.append("   ")
                    i += 3
                    continue
                out.append("'")
                i += 1
                continue

            if ch == "{":
                brace_depth += 1
            elif ch == "}":
                brace_depth = max(0, brace_depth - 1)

            out.append(ch)
            i += 1

        result.append(
            LexedLine(
                code="".join(out),
                depth_before=depth_before,
                depth_after=brace_depth,
                in_multiline_before=in_multiline_before,
            )
        )

    return result


def _is_standalone_test_file(path: Path) -> bool:
    return TEST_FILE_RE.match(path.name) is not None


def _parse_toml_fallback_sections(text: str) -> dict[str, dict[str, Any]]:
    """Minimal TOML fallback parser for Python 3.10 without tomllib."""
    sections: dict[str, dict[str, Any]] = {}
    current = ""
    sections[current] = {}
    section_re = re.compile(r"^\s*\[([^\]]+)\]\s*$")
    kv_re = re.compile(r"^\s*([A-Za-z0-9_.-]+)\s*=\s*(.+)$")
    pkg_re = re.compile(r'package\s*=\s*"([^"]+)"')
    path_re = re.compile(r'path\s*=\s*"([^"]+)"')
    str_re = re.compile(r'^"([^"]*)"$')

    for raw in text.splitlines():
        line = raw.split("#", 1)[0].strip()
        if not line:
            continue
        sm = section_re.match(line)
        if sm:
            current = sm.group(1).strip()
            sections.setdefault(current, {})
            continue
        km = kv_re.match(line)
        if not km:
            continue
        key, rhs = km.group(1).strip(), km.group(2).strip()
        sm_val = str_re.match(rhs)
        if sm_val:
            sections[current][key] = sm_val.group(1)
        elif rhs.startswith("{"):
            entry: dict[str, str] = {}
            pm = pkg_re.search(rhs)
            if pm:
                entry["package"] = pm.group(1)
            pathm = path_re.search(rhs)
            if pathm:
                entry["path"] = pathm.group(1)
            sections[current][key] = entry
        else:
            sections[current][key] = rhs
    return sections


def parse_cargo_toml(cargo_toml: Path) -> dict[str, Any]:
    """Parse Cargo.toml into package name, deps, path deps, and lint flags."""
    text = cargo_toml.read_text(encoding="utf-8")
    deps: set[str] = set()
    dev_deps: set[str] = set()
    build_deps: set[str] = set()
    path_deps: list[tuple[str, str]] = []
    package_name = ""
    unsafe_forbid = False
    workspace_members: list[str] = []

    if tomllib is not None:
        data = tomllib.loads(text)
        pkg = data.get("package")
        if isinstance(pkg, dict) and isinstance(pkg.get("name"), str):
            package_name = pkg["name"]

        ws = data.get("workspace")
        if isinstance(ws, dict):
            members = ws.get("members")
            if isinstance(members, list):
                workspace_members = [str(m) for m in members]
            ws_lints = ws.get("lints")
            if isinstance(ws_lints, dict):
                rust_lints = ws_lints.get("rust")
                if isinstance(rust_lints, dict):
                    uc = rust_lints.get("unsafe_code")
                    if uc == "forbid" or (
                        isinstance(uc, dict) and uc.get("level") == "forbid"
                    ):
                        unsafe_forbid = True
            ws_deps = ws.get("dependencies")
            if isinstance(ws_deps, dict):
                for key, val in ws_deps.items():
                    if isinstance(val, dict) and isinstance(val.get("path"), str):
                        path_deps.append((f"workspace.dependencies.{key}", val["path"]))

        def collect(table: Any, target: set[str], prefix: str) -> None:
            if not isinstance(table, dict):
                return
            for key, val in table.items():
                if isinstance(val, dict):
                    dep_name = (
                        val["package"]
                        if isinstance(val.get("package"), str)
                        else str(key)
                    )
                    target.add(dep_name)
                    if isinstance(val.get("path"), str):
                        path_deps.append((f"{prefix}.{key}", val["path"]))
                else:
                    target.add(str(key))

        collect(data.get("dependencies"), deps, "dependencies")
        collect(data.get("dev-dependencies"), dev_deps, "dev-dependencies")
        collect(data.get("build-dependencies"), build_deps, "build-dependencies")

        targets = data.get("target")
        if isinstance(targets, dict):
            for t_name, t_cfg in targets.items():
                if isinstance(t_cfg, dict):
                    collect(t_cfg.get("dependencies"), deps, f"target.{t_name}.dependencies")
                    collect(
                        t_cfg.get("dev-dependencies"),
                        dev_deps,
                        f"target.{t_name}.dev-dependencies",
                    )
                    collect(
                        t_cfg.get("build-dependencies"),
                        build_deps,
                        f"target.{t_name}.build-dependencies",
                    )
    else:  # pragma: no cover - Python 3.10 fallback
        sections = _parse_toml_fallback_sections(text)
        pkg_sec = sections.get("package", {})
        if isinstance(pkg_sec.get("name"), str):
            package_name = pkg_sec["name"]
        ws_rust = sections.get("workspace.lints.rust", {})
        if ws_rust.get("unsafe_code") == "forbid":
            unsafe_forbid = True
        for sec_name, sec_vals in sections.items():
            if sec_name in WORKSPACE_DEP_SECTION_NAMES or sec_name.endswith(
                (".dependencies", ".dev-dependencies", ".build-dependencies")
            ):
                if sec_name.endswith("dev-dependencies"):
                    target = dev_deps
                elif sec_name.endswith("build-dependencies"):
                    target = build_deps
                else:
                    target = deps
                for k, v in sec_vals.items():
                    if isinstance(v, dict):
                        target.add(v.get("package", k))
                        if "path" in v:
                            path_deps.append((f"{sec_name}.{k}", v["path"]))
                    else:
                        target.add(k)
            elif sec_name.startswith("dependencies."):
                dep_key = sec_name.split(".", 1)[1]
                deps.add(sec_vals.get("package", dep_key))
                if isinstance(sec_vals.get("path"), str):
                    path_deps.append((sec_name, sec_vals["path"]))
        # Also catch any raw path = "..." inside fallback mode.
        for m in PATH_DEP_RE.finditer(text):
            pair = ("raw", m.group(1))
            if pair not in path_deps:
                path_deps.append(pair)

    return {
        "package_name": package_name,
        "deps": deps,
        "dev_deps": dev_deps,
        "build_deps": build_deps,
        "path_deps": path_deps,
        "unsafe_forbid": unsafe_forbid,
        "workspace_members": workspace_members,
    }


def discover_crates(repo: Path, scan_roots: list[str]) -> list[CrateInfo]:
    """Return sorted production CrateInfo entries under scan_roots."""
    found: list[CrateInfo] = []
    for root_rel in scan_roots:
        root_dir = repo / root_rel
        if not root_dir.is_dir():
            continue
        for entry in sorted(root_dir.iterdir(), key=lambda p: p.name):
            if not entry.is_dir() or entry.name in SKIP_DIRS:
                continue
            cargo_toml = entry / "Cargo.toml"
            if cargo_toml.is_file():
                parsed = parse_cargo_toml(cargo_toml)
                pkg_name = parsed["package_name"] or entry.name
                found.append(
                    CrateInfo(
                        scan_root=root_rel,
                        dir_name=entry.name,
                        package_name=pkg_name,
                        crate_dir=entry,
                        cargo_toml=cargo_toml,
                    )
                )
    found.sort(key=lambda c: (c.scan_root, c.dir_name))
    return found


def discover_prod_src_files(
    repo: Path, crates: list[CrateInfo]
) -> list[tuple[str, Path]]:
    """Return sorted (rel_posix, abs_path) for production src/**/*.rs files."""
    files: list[tuple[str, Path]] = []
    for crate in crates:
        src_dir = crate.crate_dir / "src"
        if not src_dir.is_dir():
            continue
        for rs_path in src_dir.rglob("*.rs"):
            if any(part in SKIP_DIRS for part in rs_path.relative_to(src_dir).parts):
                continue
            if _is_standalone_test_file(rs_path):
                continue
            files.append((rs_path.relative_to(repo).as_posix(), rs_path))
    files.sort(key=lambda item: item[0])
    return files


def discover_all_rs_files(
    repo: Path, scan_roots: list[str], test_harness_dir: str
) -> list[tuple[str, Path]]:
    """Return all .rs files under scan_roots and test_harness_dir (skip target/)."""
    files: list[tuple[str, Path]] = []
    roots = list(scan_roots)
    if test_harness_dir and test_harness_dir not in roots:
        roots.append(test_harness_dir)
    for root_rel in roots:
        root_dir = repo / root_rel
        if not root_dir.is_dir():
            continue
        for rs_path in root_dir.rglob("*.rs"):
            if any(part in SKIP_DIRS for part in rs_path.relative_to(repo).parts):
                continue
            files.append((rs_path.relative_to(repo).as_posix(), rs_path))
    files.sort(key=lambda item: item[0])
    return files


def discover_ui_files(
    repo: Path, ui_dir_rel: str = DEFAULT_UI_DIR
) -> list[tuple[str, Path]]:
    """Return sorted (rel_posix, abs_path) for UI .js/.css/.html files."""
    ui_dir = repo / ui_dir_rel
    if not ui_dir.is_dir():
        return []
    files: list[tuple[str, Path]] = []
    for path in ui_dir.rglob("*"):
        if not path.is_file():
            continue
        if any(part in SKIP_DIRS for part in path.relative_to(ui_dir).parts):
            continue
        if path.suffix.lower() in UI_LINE_EXTS:
            files.append((path.relative_to(repo).as_posix(), path))
    files.sort(key=lambda item: item[0])
    return files


def count_lines(text: str) -> int:
    return len(text.splitlines())


def find_unsafe_occurrences(text: str) -> list[tuple[int, str]]:
    """Return (1-based line, stripped snippet) for real `unsafe` tokens in code."""
    lexed = lex_rust_lines(text.splitlines())
    hits: list[tuple[int, str]] = []
    for idx, item in enumerate(lexed, 1):
        if UNSAFE_TOKEN_RE.search(item.code):
            hits.append((idx, item.code.strip()))
    return hits


def find_dependency_cycles(graph: dict[str, list[str]]) -> list[list[str]]:
    """DFS cycle detection across the internal crate dependency graph."""
    state: dict[str, int] = {}
    stack: list[str] = []
    cycles: list[list[str]] = []

    def dfs(node: str) -> None:
        state[node] = 1
        stack.append(node)
        for nxt in sorted(graph.get(node, [])):
            nxt_state = state.get(nxt, 0)
            if nxt_state == 1:
                idx = stack.index(nxt)
                cycles.append(stack[idx:] + [nxt])
            elif nxt_state == 0 and nxt in graph:
                dfs(nxt)
        stack.pop()
        state[node] = 2

    for node in sorted(graph):
        if state.get(node, 0) == 0:
            dfs(node)
    return cycles


def _check_path_dep_stays_in_repo(
    repo: Path, cargo_toml: Path, path_deps: list[tuple[str, str]]
) -> list[str]:
    violations: list[str] = []
    repo_resolved = repo.resolve()
    rel_cargo = cargo_toml.relative_to(repo).as_posix()
    for label, raw_path in path_deps:
        norm = raw_path.replace("\\", "/")
        if "axon-rs" in norm.lower().split("/"):
            violations.append(
                f"external_path_dep: {rel_cargo} ({label}) must not depend on axon-rs: '{raw_path}'"
            )
            continue
        candidate = (cargo_toml.parent / raw_path).resolve()
        try:
            candidate.relative_to(repo_resolved)
        except ValueError:
            violations.append(
                f"external_path_dep: {rel_cargo} ({label}) escapes repository root: '{raw_path}'"
            )
    return violations


def crate_key_from_rel_path(rel_path: str) -> str:
    parts = rel_path.replace("\\", "/").split("/")
    if len(parts) >= 2 and parts[0] in ("crates", "apps"):
        return f"{parts[0]}/{parts[1]}"
    if parts and parts[0] == "tests":
        return "tests"
    return parts[0] if parts else "<root>"


def extract_tests_from_rust(text: str) -> list[str]:
    """Return list of test function names annotated with #[test] / #[tokio::test]."""
    lexed = lex_rust_lines(text.splitlines())
    found: list[str] = []
    pending_test_attr = False

    for item in lexed:
        code = item.code.strip()
        if not code:
            continue

        if TEST_ATTR_RE.search(code):
            pending_test_attr = True
            # Check if fn declaration appears on the same line after attributes.
            attr_end = code.rfind("]")
            tail = code[attr_end + 1 :] if attr_end != -1 else ""
            fm = FN_NAME_RE.search(tail)
            if fm:
                found.append(fm.group(1))
                pending_test_attr = False
            continue

        if pending_test_attr:
            if code.startswith("#[") or code.startswith("]"):
                attr_end = code.rfind("]")
                tail = code[attr_end + 1 :] if attr_end != -1 else ""
                fm = FN_NAME_RE.search(tail)
                if fm:
                    found.append(fm.group(1))
                    pending_test_attr = False
                continue
            fm = FN_NAME_RE.search(code)
            if fm:
                found.append(fm.group(1))
                pending_test_attr = False
            elif code.endswith(";") or code.startswith("mod ") or code.startswith("struct "):
                pending_test_attr = False

    return found


def _git_run(repo: Path, args: list[str], *, check: bool = True) -> subprocess.CompletedProcess[bytes]:
    return subprocess.run(
        ["git", "-C", str(repo), *args],
        capture_output=True,
        check=check,
    )


def _git_read_files_at_rev(repo: Path, rev: str, paths: list[str]) -> dict[str, str]:
    if not paths:
        return {}
    batch_input = "".join(f"{rev}:{p}\n" for p in paths).encode("utf-8")
    proc = subprocess.run(
        ["git", "-C", str(repo), "cat-file", "--batch"],
        input=batch_input,
        capture_output=True,
        check=True,
    )
    buf = proc.stdout
    out: dict[str, str] = {}
    pos = 0
    for rel_path in paths:
        nl = buf.find(b"\n", pos)
        if nl == -1:
            break
        header = buf[pos:nl].decode("utf-8", errors="replace")
        pos = nl + 1
        parts = header.split()
        if len(parts) >= 3 and parts[1] == "blob":
            size = int(parts[2])
            blob = buf[pos : pos + size]
            pos += size + 1  # skip trailing newline
            out[rel_path] = blob.decode("utf-8", errors="replace")
    return out


def _collect_test_inventory(
    file_texts: dict[str, str],
) -> tuple[int, dict[str, Counter[str]]]:
    by_crate: dict[str, Counter[str]] = {}
    total = 0
    for rel, text in file_texts.items():
        ckey = crate_key_from_rel_path(rel)
        names = extract_tests_from_rust(text)
        if names:
            counter = by_crate.setdefault(ckey, Counter())
            counter.update(names)
            total += len(names)
    return total, by_crate


def check_diff_base(
    repo: Path,
    rev: str,
    budget: dict[str, Any],
    rs_files: list[tuple[str, Path]],
) -> tuple[list[str], dict[str, Any]]:
    """Verify anti-weakening and shrink-only file_budget.json against <rev>."""
    violations: list[str] = []

    verify = _git_run(repo, ["rev-parse", "--verify", f"{rev}^{{commit}}"], check=False)
    if verify.returncode != 0:
        err = verify.stderr.decode("utf-8", errors="replace").strip()
        return [f"diff_base: invalid git revision '{rev}': {err}"], {}

    ls_proc = _git_run(repo, ["ls-tree", "-r", "--name-only", rev])
    base_rs_paths = [
        p
        for p in ls_proc.stdout.decode("utf-8", errors="replace").splitlines()
        if p.endswith(".rs")
        and p.split("/", 1)[0] in ("crates", "apps", "tests")
        and "target" not in p.split("/")
    ]
    base_texts = _git_read_files_at_rev(repo, rev, base_rs_paths)
    cur_texts = {
        rel: path.read_text(encoding="utf-8") for rel, path in rs_files
    }

    base_total, base_by_crate = _collect_test_inventory(base_texts)
    cur_total, cur_by_crate = _collect_test_inventory(cur_texts)

    if cur_total < base_total:
        violations.append(
            f"test_regression: total test count dropped from {base_total} ({rev}) to {cur_total}"
        )

    for ckey in sorted(base_by_crate):
        base_c = base_by_crate[ckey]
        cur_c = cur_by_crate.get(ckey, Counter())
        b_sum = sum(base_c.values())
        c_sum = sum(cur_c.values())
        if c_sum < b_sum:
            violations.append(
                f"test_regression: crate '{ckey}' test count dropped from {b_sum} ({rev}) to {c_sum}"
            )
        missing = sorted(
            name for name, cnt in base_c.items() if cur_c.get(name, 0) < cnt
        )
        if missing:
            sample = ", ".join(missing[:10])
            suffix = f" (+{len(missing) - 10} more)" if len(missing) > 10 else ""
            violations.append(
                f"test_deleted: crate '{ckey}' lost test(s) vs {rev}: {sample}{suffix}"
            )

    # Scan added lines in git diff (tracked) AND untracked .rs files for #[ignore]
    # and commented-out assertions.
    diff_proc = _git_run(
        repo,
        ["diff", "-U0", rev, "--", "*.rs"],
        check=True,
    )
    current_file = ""
    for raw_line in diff_proc.stdout.decode("utf-8", errors="replace").splitlines():
        if raw_line.startswith("+++ b/"):
            current_file = raw_line[6:]
            continue
        if raw_line.startswith("+++ "):
            current_file = ""
            continue
        if not raw_line.startswith("+") or raw_line.startswith("+++"):
            continue
        added = raw_line[1:]
        if IGNORE_ATTR_RE.search(added):
            violations.append(
                f"test_ignored: added #[ignore] in {current_file}: {added.strip()}"
            )
        if COMMENTED_ASSERT_RE.match(added):
            violations.append(
                f"assertion_commented: commented-out assertion in {current_file}: {added.strip()}"
            )

    untracked_proc = _git_run(
        repo,
        ["ls-files", "--others", "--exclude-standard", "--", "*.rs"],
        check=True,
    )
    for rel_untracked in untracked_proc.stdout.decode("utf-8", errors="replace").splitlines():
        full_path = repo / rel_untracked
        if not full_path.is_file() or any(p in SKIP_DIRS for p in Path(rel_untracked).parts):
            continue
        for line_no, added in enumerate(full_path.read_text(encoding="utf-8", errors="replace").splitlines(), 1):
            if IGNORE_ATTR_RE.search(added):
                violations.append(
                    f"test_ignored: added #[ignore] in {rel_untracked}:{line_no}: {added.strip()}"
                )
            if COMMENTED_ASSERT_RE.match(added):
                violations.append(
                    f"assertion_commented: commented-out assertion in {rel_untracked}:{line_no}: {added.strip()}"
                )

    # Verify scripts/file_budget.json is strictly shrink-only if present at <rev>.
    base_budget_raw = _git_read_files_at_rev(repo, rev, ["scripts/file_budget.json"])
    if "scripts/file_budget.json" in base_budget_raw:
        base_budget = json.loads(base_budget_raw["scripts/file_budget.json"])
        base_limits = base_budget.get("limits", {})
        cur_limits = budget.get("limits", {})
        for key in ("new_prod_file_hard_lines", "max_prod_crates"):
            if key in base_limits and cur_limits.get(key, 0) > base_limits[key]:
                violations.append(
                    f"budget_raised: limits.{key} increased {base_limits[key]} -> {cur_limits.get(key)}"
                )
        base_ceil = base_budget.get("file_line_ceilings", {})
        cur_ceil = budget.get("file_line_ceilings", {})
        for rel, ceil_val in sorted(cur_ceil.items()):
            if rel not in base_ceil:
                violations.append(
                    f"budget_expanded: new ceiling added for '{rel}' ({ceil_val})"
                )
            elif ceil_val > base_ceil[rel]:
                violations.append(
                    f"budget_raised: file_line_ceilings[{rel}] increased {base_ceil[rel]} -> {ceil_val}"
                )
        if "new_ui_file_hard_lines" in base_limits:
            base_ui_hard = base_limits["new_ui_file_hard_lines"]
            cur_ui_hard = cur_limits.get("new_ui_file_hard_lines", 0)
            if cur_ui_hard > base_ui_hard:
                violations.append(
                    f"budget_raised: limits.new_ui_file_hard_lines increased {base_ui_hard} -> {cur_ui_hard}"
                )
        if "ui_file_line_ceilings" in base_budget:
            base_ui_ceil = base_budget.get("ui_file_line_ceilings", {})
            cur_ui_ceil = budget.get("ui_file_line_ceilings", {})
            for rel, ceil_val in sorted(cur_ui_ceil.items()):
                if rel not in base_ui_ceil:
                    violations.append(
                        f"budget_expanded: new UI ceiling added for '{rel}' ({ceil_val})"
                    )
                elif ceil_val > base_ui_ceil[rel]:
                    violations.append(
                        f"budget_raised: ui_file_line_ceilings[{rel}] increased {base_ui_ceil[rel]} -> {ceil_val}"
                    )

    info = {
        "base_rev": rev,
        "base_test_count": base_total,
        "current_test_count": cur_total,
        "base_budget_present": "scripts/file_budget.json" in base_budget_raw,
    }
    return violations, info


def format_budget_json(budget: dict[str, Any]) -> str:
    return json.dumps(budget, indent=2, sort_keys=True) + "\n"


def load_budget(budget_path: Path) -> dict[str, Any]:
    return json.loads(budget_path.read_text(encoding="utf-8"))


def build_init_budget(
    repo: Path, existing_budget: dict[str, Any] | None = None
) -> dict[str, Any]:
    limits = dict(DEFAULT_LIMITS)
    scan_roots = list(DEFAULT_SCAN_ROOTS)
    test_harness_dir = DEFAULT_TEST_HARNESS_DIR
    forbidden_filenames = list(DEFAULT_FORBIDDEN_FILENAMES)
    crate_layers = dict(DEFAULT_CRATE_LAYERS)
    crate_rules = json.loads(json.dumps(DEFAULT_CRATE_DEPENDENCY_RULES))
    test_harness_crate = DEFAULT_TEST_HARNESS_CRATE
    test_harness_allowed = list(DEFAULT_TEST_HARNESS_ALLOWED_DEPS)

    if existing_budget:
        if isinstance(existing_budget.get("limits"), dict):
            limits.update(existing_budget["limits"])
        if isinstance(existing_budget.get("scan_roots"), list):
            scan_roots = list(existing_budget["scan_roots"])
        if isinstance(existing_budget.get("forbidden_filenames"), list):
            forbidden_filenames = list(existing_budget["forbidden_filenames"])
        if isinstance(existing_budget.get("crate_layers"), dict):
            crate_layers = dict(existing_budget["crate_layers"])
        if isinstance(existing_budget.get("crate_dependency_rules"), dict):
            crate_rules = existing_budget["crate_dependency_rules"]
        if isinstance(existing_budget.get("test_harness_dir"), str):
            test_harness_dir = existing_budget["test_harness_dir"]
        if isinstance(existing_budget.get("test_harness_crate"), str):
            test_harness_crate = existing_budget["test_harness_crate"]
        if isinstance(existing_budget.get("test_harness_allowed_deps"), list):
            test_harness_allowed = list(existing_budget["test_harness_allowed_deps"])

    crates = discover_crates(repo, scan_roots)
    prod_files = discover_prod_src_files(repo, crates)
    hard_limit = int(limits["new_prod_file_hard_lines"])
    ceilings: dict[str, int] = {}
    for rel, path in prod_files:
        lines = count_lines(path.read_text(encoding="utf-8"))
        if lines > hard_limit:
            ceilings[rel] = lines

    return {
        "schema_version": 1,
        "limits": limits,
        "scan_roots": scan_roots,
        "test_harness_dir": test_harness_dir,
        "test_harness_crate": test_harness_crate,
        "test_harness_allowed_deps": sorted(test_harness_allowed),
        "forbidden_filenames": forbidden_filenames,
        "crate_layers": dict(sorted(crate_layers.items())),
        "crate_dependency_rules": dict(sorted(crate_rules.items())),
        "file_line_ceilings": dict(sorted(ceilings.items())),
    }


def tighten_budget(repo: Path, budget: dict[str, Any]) -> tuple[dict[str, Any], list[str]]:
    """Lower or drop file_line_ceilings when files shrink or split; never raise/add."""
    limits = budget["limits"]
    hard_limit = int(limits["new_prod_file_hard_lines"])
    crates = discover_crates(repo, budget["scan_roots"])
    prod_files = discover_prod_src_files(repo, crates)
    lines_by_rel = {
        rel: count_lines(path.read_text(encoding="utf-8")) for rel, path in prod_files
    }

    changes: list[str] = []
    updated = json.loads(json.dumps(budget))
    new_ceilings: dict[str, int] = {}
    for rel, ceiling in sorted(budget.get("file_line_ceilings", {}).items()):
        actual = lines_by_rel.get(rel)
        if actual is None:
            changes.append(f"drop file_line_ceilings[{rel}] (was {ceiling}, file removed/split)")
        elif actual <= hard_limit:
            changes.append(
                f"drop file_line_ceilings[{rel}] (was {ceiling}, now {actual} <= {hard_limit})"
            )
        elif actual < ceiling:
            new_ceilings[rel] = actual
            changes.append(f"lower file_line_ceilings[{rel}]: {ceiling} -> {actual}")
        else:
            new_ceilings[rel] = ceiling
    updated["file_line_ceilings"] = new_ceilings

    if "ui_file_line_ceilings" in budget:
        ui_hard = int(limits.get("new_ui_file_hard_lines", DEFAULT_NEW_UI_FILE_HARD_LINES))
        ui_files = discover_ui_files(repo)
        ui_lines_by_rel = {
            rel: count_lines(path.read_text(encoding="utf-8")) for rel, path in ui_files
        }
        new_ui_ceilings: dict[str, int] = {}
        for rel, ceiling in sorted(budget.get("ui_file_line_ceilings", {}).items()):
            actual = ui_lines_by_rel.get(rel)
            if actual is None:
                changes.append(
                    f"drop ui_file_line_ceilings[{rel}] (was {ceiling}, file removed/split)"
                )
            elif actual <= ui_hard:
                changes.append(
                    f"drop ui_file_line_ceilings[{rel}] (was {ceiling}, now {actual} <= {ui_hard})"
                )
            elif actual < ceiling:
                new_ui_ceilings[rel] = actual
                changes.append(f"lower ui_file_line_ceilings[{rel}]: {ceiling} -> {actual}")
            else:
                new_ui_ceilings[rel] = ceiling
        updated["ui_file_line_ceilings"] = new_ui_ceilings

    return updated, changes


def evaluate_repo(
    repo: Path,
    budget: dict[str, Any],
    *,
    diff_base: str | None = None,
) -> dict[str, Any]:
    limits = budget["limits"]
    scan_roots: list[str] = budget["scan_roots"]
    test_harness_dir: str = budget.get("test_harness_dir", DEFAULT_TEST_HARNESS_DIR)
    test_harness_crate: str = budget.get("test_harness_crate", DEFAULT_TEST_HARNESS_CRATE)
    test_harness_allowed = set(
        budget.get("test_harness_allowed_deps", DEFAULT_TEST_HARNESS_ALLOWED_DEPS)
    )
    forbidden_set = set(budget.get("forbidden_filenames", []))
    crate_layers: dict[str, float] = budget.get("crate_layers", {})
    crate_rules: dict[str, list[str]] = budget.get("crate_dependency_rules", {})
    ceilings: dict[str, int] = budget.get("file_line_ceilings", {})
    max_prod_crates = int(limits["max_prod_crates"])
    new_file_hard = int(limits["new_prod_file_hard_lines"])

    violations: list[str] = []
    ratchet_warnings: list[str] = []

    # 1. Root Cargo.toml checks: unsafe_code = "forbid" & workspace path deps.
    root_cargo = repo / "Cargo.toml"
    if root_cargo.is_file():
        root_parsed = parse_cargo_toml(root_cargo)
        if not root_parsed["unsafe_forbid"]:
            violations.append(
                'security: root Cargo.toml missing [workspace.lints.rust] unsafe_code = "forbid"'
            )
        violations.extend(
            _check_path_dep_stays_in_repo(repo, root_cargo, root_parsed["path_deps"])
        )
    else:
        violations.append("missing root Cargo.toml")

    # 2. Crate cap & acyclic L0->L5 DAG checks.
    crates = discover_crates(repo, scan_roots)
    if len(crates) > max_prod_crates:
        violations.append(
            f"crate_cap: found {len(crates)} production crates (max {max_prod_crates})"
        )

    prod_pkg_names = {c.package_name for c in crates}
    known_internal_names = prod_pkg_names | set(crate_layers.keys()) | {test_harness_crate}
    dep_graph: dict[str, list[str]] = {}

    for crate in crates:
        name = crate.package_name
        parsed = parse_cargo_toml(crate.cargo_toml)
        violations.extend(
            _check_path_dep_stays_in_repo(repo, crate.cargo_toml, parsed["path_deps"])
        )

        if name not in crate_layers:
            violations.append(
                f"crate_cap: undeclared production crate '{name}' at {crate.scan_root}/{crate.dir_name}"
            )
        if name not in crate_rules:
            violations.append(f"crate_dag: missing dependency rule for '{name}'")

        allowed = set(crate_rules.get(name, []))
        internal_deps = sorted(
            d for d in (parsed["deps"] | parsed["build_deps"]) if d in known_internal_names
        )
        dep_graph[name] = internal_deps

        for dep in internal_deps:
            if dep == test_harness_crate:
                violations.append(
                    f"crate_dag: production crate '{name}' must not depend on test harness '{dep}'"
                )
            elif name in crate_rules and dep not in allowed:
                violations.append(
                    f"crate_dag: disallowed dependency {name} -> {dep} (allowed: {sorted(allowed)})"
                )
            if name in crate_layers and dep in crate_layers:
                if crate_layers[name] <= crate_layers[dep]:
                    violations.append(
                        f"crate_dag: non-decreasing layer edge {name} (L{crate_layers[name]}) "
                        f"-> {dep} (L{crate_layers[dep]})"
                    )

    for cycle in find_dependency_cycles(dep_graph):
        violations.append(f"crate_dag: dependency cycle detected: {' -> '.join(cycle)}")

    # Check test harness Cargo.toml boundaries (if present).
    harness_cargo = repo / test_harness_dir / "Cargo.toml"
    if harness_cargo.is_file():
        hp = parse_cargo_toml(harness_cargo)
        violations.extend(
            _check_path_dep_stays_in_repo(repo, harness_cargo, hp["path_deps"])
        )
        for dep in sorted((hp["deps"] | hp["build_deps"]) & known_internal_names):
            if dep not in test_harness_allowed:
                violations.append(
                    f"crate_dag: test harness '{hp['package_name'] or test_harness_dir}' "
                    f"has disallowed dependency -> {dep}"
                )

    # 3. Production file line ceilings & forbidden basenames.
    prod_files = discover_prod_src_files(repo, crates)
    file_metrics: list[dict[str, Any]] = []
    lines_by_rel: dict[str, int] = {}

    for rel, path in prod_files:
        lines = count_lines(path.read_text(encoding="utf-8"))
        lines_by_rel[rel] = lines
        ceiling = int(ceilings.get(rel, new_file_hard))
        file_metrics.append({"path": rel, "lines": lines, "ceiling": ceiling})

        if lines > ceiling:
            kind = "ratcheted" if rel in ceilings else "new_file"
            violations.append(
                f"file_lines ({kind}): {rel} has {lines} lines (ceiling {ceiling})"
            )
        if path.name in forbidden_set:
            violations.append(
                f"forbidden_filename: {rel} uses forbidden basename '{path.name}'"
            )

    for rel, ceiling in sorted(ceilings.items()):
        actual = lines_by_rel.get(rel)
        if actual is None:
            ratchet_warnings.append(
                f"stale file_line_ceilings[{rel}]={ceiling} (file removed/split; run --tighten)"
            )
        elif actual < ceiling:
            ratchet_warnings.append(
                f"shrunk file_line_ceilings[{rel}]: {actual} < {ceiling} (run --tighten)"
            )

    # 4. Zero unsafe token scan across all .rs files (crates/, apps/, tests/).
    all_rs = discover_all_rs_files(repo, scan_roots, test_harness_dir)
    for rel, path in all_rs:
        text = path.read_text(encoding="utf-8")
        for line_no, snippet in find_unsafe_occurrences(text):
            violations.append(f"unsafe_code: {rel}:{line_no}: {snippet}")

    # 4b. UI file line ratchet and zero-DOM-sink / zero-CDN static scan.
    ui_files = discover_ui_files(repo)
    ui_ceilings: dict[str, int] = budget.get("ui_file_line_ceilings", {})
    if ui_files:
        new_ui_hard = int(limits.get("new_ui_file_hard_lines", DEFAULT_NEW_UI_FILE_HARD_LINES))
        ui_lines_by_rel: dict[str, int] = {}
        for rel, path in ui_files:
            text = path.read_text(encoding="utf-8")
            lines = count_lines(text)
            ui_lines_by_rel[rel] = lines
            ceiling = int(ui_ceilings.get(rel, new_ui_hard))
            if lines > ceiling:
                kind = "ratcheted" if rel in ui_ceilings else "new_file"
                violations.append(
                    f"ui_file_lines ({kind}): {rel} has {lines} lines (ceiling {ceiling})"
                )
            if path.suffix.lower() in UI_SCAN_EXTS:
                for line_no, raw_line in enumerate(text.splitlines(), 1):
                    if UI_DOM_SINK_RE.search(raw_line):
                        violations.append(
                            f"ui_static_redline: {rel}:{line_no}: forbidden DOM HTML sink"
                        )
                    if UI_EXTERNAL_TAG_RE.search(raw_line):
                        violations.append(
                            f"ui_static_redline: {rel}:{line_no}: forbidden external script/link URL"
                        )
        for rel, ceiling in sorted(ui_ceilings.items()):
            actual = ui_lines_by_rel.get(rel)
            if actual is None:
                ratchet_warnings.append(
                    f"stale ui_file_line_ceilings[{rel}]={ceiling} (file removed/split; run --tighten)"
                )
            elif actual < ceiling:
                ratchet_warnings.append(
                    f"shrunk ui_file_line_ceilings[{rel}]: {actual} < {ceiling} (run --tighten)"
                )

    # 5. Optional --diff-base anti-weakening checks.
    diff_info: dict[str, Any] = {}
    if diff_base:
        diff_violations, diff_info = check_diff_base(repo, diff_base, budget, all_rs)
        violations.extend(diff_violations)

    return {
        "ok": len(violations) == 0,
        "summary": {
            "prod_crates_scanned": len(crates),
            "prod_crates_max": max_prod_crates,
            "prod_rs_files_scanned": len(prod_files),
            "all_rs_files_scanned": len(all_rs),
            "ceilings_count": len(ceilings),
            "ui_files_scanned": len(ui_files),
            "ui_ceilings_count": len(ui_ceilings),
            "violations_count": len(violations),
            "ratchet_warnings_count": len(ratchet_warnings),
            **diff_info,
        },
        "violations": violations,
        "ratchet_warnings": ratchet_warnings,
        "files": file_metrics,
    }


def print_human_report(result: dict[str, Any], verbose: bool) -> None:
    s = result["summary"]
    status = "PASS" if result["ok"] else "FAIL"
    extra = ""
    if "base_rev" in s:
        extra = (
            f" | diff-base={s['base_rev']} "
            f"(tests {s['base_test_count']} -> {s['current_test_count']})"
        )
    print(
        f"[{status}] Code health check: {s['prod_rs_files_scanned']} prod .rs files "
        f"({s['all_rs_files_scanned']} total .rs) across {s['prod_crates_scanned']}/{s['prod_crates_max']} "
        f"prod crates | ceilings={s['ceilings_count']} | "
        f"violations={s['violations_count']}, ratchet_warns={s['ratchet_warnings_count']}{extra}"
    )

    if result["violations"]:
        print("\nViolations:")
        for v in result["violations"]:
            print(f"  - {v}")

    if verbose:
        if result["ratchet_warnings"]:
            print("\nRatchet Tightening Opportunities:")
            for w in result["ratchet_warnings"]:
                print(f"  - {w}")
        top = sorted(result["files"], key=lambda x: x["lines"], reverse=True)[:12]
        if top:
            print("\nTop 12 Largest Production Files:")
            for item in top:
                print(
                    f"  - {item['path']}: {item['lines']}L (ceiling {item['ceiling']}L)"
                )


def main(argv: list[str] | None = None) -> int:
    default_repo = Path(__file__).resolve().parent.parent
    parser = argparse.ArgumentParser(
        description="Axon Soma architecture, budget ratchet, and anti-weakening gate."
    )
    parser.add_argument("--repo", type=Path, default=default_repo)
    parser.add_argument("--budget", type=Path, default=None)
    parser.add_argument("--check", action="store_true")
    parser.add_argument("--report", action="store_true")
    parser.add_argument("--json", action="store_true")
    parser.add_argument("--init", action="store_true")
    parser.add_argument("--tighten", action="store_true")
    parser.add_argument("--diff-base", type=str, default=None)
    args = parser.parse_args(argv)

    repo = args.repo.resolve()
    budget_path = (
        args.budget.resolve()
        if args.budget is not None
        else (repo / "scripts" / "file_budget.json")
    )

    if args.init:
        existing = load_budget(budget_path) if budget_path.is_file() else None
        budget = build_init_budget(repo, existing_budget=existing)
        budget_path.parent.mkdir(parents=True, exist_ok=True)
        budget_path.write_text(
            format_budget_json(budget), encoding="utf-8", newline="\n"
        )
        print(
            f"Initialized {budget_path.name}: "
            f"prod_crates_max={budget['limits']['max_prod_crates']}, "
            f"new_prod_file_hard_lines={budget['limits']['new_prod_file_hard_lines']}, "
            f"file_line_ceilings={len(budget['file_line_ceilings'])}"
        )
        return 0

    if not budget_path.is_file():
        print(f"ERROR: budget file not found: {budget_path}", file=sys.stderr)
        return 1

    budget = load_budget(budget_path)

    if args.tighten:
        updated, changes = tighten_budget(repo, budget)
        budget_path.write_text(
            format_budget_json(updated), encoding="utf-8", newline="\n"
        )
        if changes:
            print(f"Tightened {len(changes)} ratchet entr(y/ies):")
            for c in changes:
                print(f"  - {c}")
        else:
            print("No ratchet entries could be tightened.")
        return 0

    result = evaluate_repo(repo, budget, diff_base=args.diff_base)
    if args.json:
        print(json.dumps(result, indent=2, sort_keys=True))
    else:
        print_human_report(result, verbose=args.report)
    return 0 if result["ok"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
