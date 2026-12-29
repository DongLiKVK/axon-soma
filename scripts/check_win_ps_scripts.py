#!/usr/bin/env python3
"""Validate all embedded PowerShell (and optional C#) scripts under apps/soma-desktop/src/.

Stdlib-only (Python 3.10+). Designed to be invoked standalone or from
Step 6 of scripts/sweep_desktop.ps1:

    python -I -B -X utf8 scripts/check_win_ps_scripts.py

Checks:
  1. Discovers every Rust `const ..._SCRIPT: &str = r#"..."#;` literal under
     `apps/soma-desktop/src/` (including `win_scripts.rs`, `windows_icon_script.rs`,
     `windows_dpapi.rs`, and any future embedded PowerShell scripts).
  2. Verifies each embedded PowerShell script sets
     `$PSStyle.OutputRendering = 'PlainText'` so PS 7+ never leaks ANSI codes.
  3. Parses each script with `[System.Management.Automation.Language.Parser]::ParseInput`
     via every installed PowerShell host (`pwsh.exe` and `powershell.exe`),
     reading scripts as strict UTF-8 to avoid CP936/GBK misdecoding on Windows.
  4. Discovers embedded C# helpers (`windows_icon_cs.rs`, `win_capture_cs.rs`,
     `windows_dpapi_cs.rs`) and compiles them into a temp directory when `csc.exe`
     is available (pass `--skip-cs` to disable).
"""

from __future__ import annotations

import argparse
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile

SCRIPT_CONST_RE = re.compile(
    r'\bconst\s+([A-Z0-9_]+_(?:SCRIPT|CS))\s*:\s*&str\s*=\s*r(#*)"(.*?)"\2\s*;',
    re.DOTALL,
)

CS_REFERENCES: dict[str, list[str]] = {
    "WINDOWS_ICON_WATCHER_CS": ["/target:winexe", "/reference:System.Management.dll"],
    "WINDOWS_CAPTURE_HELPER_CS": [
        "/target:exe",
        "/reference:System.Windows.Forms.dll",
        "/reference:System.Drawing.dll",
    ],
    "WINDOWS_DPAPI_HELPER_CS": ["/target:exe", "/reference:System.Security.dll"],
}

CSC_CANDIDATES: tuple[str, ...] = (
    r"C:\Windows\Microsoft.NET\Framework64\v4.0.30319\csc.exe",
    r"C:\Windows\Microsoft.NET\Framework\v4.0.30319\csc.exe",
)

PS_PARSE_DRIVER = r"""
$ErrorActionPreference = 'Stop'
if ($PSStyle) { $PSStyle.OutputRendering = 'PlainText' }
$path = $env:SOMA_PS_CHECK_FILE
$code = [System.IO.File]::ReadAllText($path, [System.Text.Encoding]::UTF8)
$tokens = $null
$errors = $null
[void][System.Management.Automation.Language.Parser]::ParseInput($code, [ref]$tokens, [ref]$errors)
if ($errors -and $errors.Count -gt 0) {
    foreach ($e in $errors) {
        [Console]::Error.WriteLine("$($e.Extent.StartLineNumber):$($e.Extent.StartColumnNumber): $($e.Message)")
    }
    exit 1
}
exit 0
"""


def _creation_flags() -> int:
    if os.name == "nt":
        return getattr(subprocess, "CREATE_NO_WINDOW", 0x0800_0000)
    return 0


def find_powershell_hosts() -> list[tuple[str, str]]:
    hosts: list[tuple[str, str]] = []
    for label, name in (("pwsh", "pwsh.exe"), ("powershell", "powershell.exe")):
        found = shutil.which(name)
        if not found and label == "powershell":
            sys_ps = Path(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe")
            if sys_ps.is_file():
                found = str(sys_ps)
        if found:
            hosts.append((label, found))
    return hosts


def find_csc_exe() -> str | None:
    for candidate in CSC_CANDIDATES:
        if Path(candidate).is_file():
            return candidate
    return None


def discover_embedded_scripts(src_root: Path) -> tuple[list[tuple[str, str, str]], list[tuple[str, str, str]]]:
    ps_scripts: list[tuple[str, str, str]] = []
    cs_scripts: list[tuple[str, str, str]] = []
    for rs_file in sorted(src_root.rglob("*.rs")):
        rel = rs_file.relative_to(src_root).as_posix()
        text = rs_file.read_text(encoding="utf-8")
        for match in SCRIPT_CONST_RE.finditer(text):
            name = match.group(1)
            body = match.group(3)
            if name.endswith("_SCRIPT"):
                ps_scripts.append((rel, name, body))
            elif name.endswith("_CS"):
                cs_scripts.append((rel, name, body))
    return ps_scripts, cs_scripts


def validate_ps_scripts(
    ps_scripts: list[tuple[str, str, str]],
    hosts: list[tuple[str, str]],
) -> list[str]:
    failures: list[str] = []
    with tempfile.TemporaryDirectory(prefix="axon-ps-check-") as tmp_dir:
        tmp_path = Path(tmp_dir)
        for rel, name, body in ps_scripts:
            if "$PSStyle.OutputRendering = 'PlainText'" not in body:
                failures.append(
                    f"[ps-hygiene] {rel}::{name} missing `$PSStyle.OutputRendering = 'PlainText'`"
                )
            script_file = tmp_path / f"{name}.ps1"
            script_file.write_text(body, encoding="utf-8")
            env = os.environ.copy()
            env["SOMA_PS_CHECK_FILE"] = str(script_file)
            env["NO_COLOR"] = "1"
            for label, exe in hosts:
                proc = subprocess.run(
                    [exe, "-NoProfile", "-NonInteractive", "-Command", PS_PARSE_DRIVER],
                    env=env,
                    capture_output=True,
                    text=True,
                    encoding="utf-8",
                    errors="replace",
                    creationflags=_creation_flags(),
                    timeout=30,
                )
                if proc.returncode != 0:
                    detail = (proc.stderr or proc.stdout).strip() or f"exit {proc.returncode}"
                    failures.append(f"[ps-parse:{label}] {rel}::{name}: {detail}")
    return failures


def validate_cs_helpers(cs_scripts: list[tuple[str, str, str]], csc_exe: str) -> list[str]:
    failures: list[str] = []
    with tempfile.TemporaryDirectory(prefix="axon-cs-check-") as tmp_dir:
        tmp_path = Path(tmp_dir)
        for rel, name, body in cs_scripts:
            cs_file = tmp_path / f"{name}.cs"
            out_exe = tmp_path / f"{name}.exe"
            cs_file.write_text(body, encoding="utf-8")
            refs = CS_REFERENCES.get(name, ["/target:library"])
            cmd = [csc_exe, "/nologo", "/optimize+", *refs, f"/out:{out_exe}", str(cs_file)]
            proc = subprocess.run(
                cmd,
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
                creationflags=_creation_flags(),
                timeout=30,
            )
            if proc.returncode != 0 or not out_exe.is_file():
                detail = (proc.stdout + "\n" + proc.stderr).strip() or f"exit {proc.returncode}"
                failures.append(f"[cs-compile] {rel}::{name}: {detail}")
    return failures


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Validate embedded PowerShell and C# scripts under apps/soma-desktop/src/."
    )
    parser.add_argument(
        "--src-root",
        default="apps/soma-desktop/src",
        help="Path to soma-desktop src directory (default: apps/soma-desktop/src)",
    )
    parser.add_argument(
        "--skip-cs",
        action="store_true",
        help="Skip csc.exe syntax/compile verification for embedded C# helpers",
    )
    args = parser.parse_args()

    repo_root = Path(__file__).resolve().parent.parent
    src_root = Path(args.src_root)
    if not src_root.is_absolute():
        src_root = repo_root / src_root
    if not src_root.is_dir():
        print(f"ERROR: src root not found: {src_root}", file=sys.stderr)
        return 2

    ps_scripts, cs_scripts = discover_embedded_scripts(src_root)
    if not ps_scripts:
        print(f"ERROR: no embedded *_SCRIPT constants found under {src_root}", file=sys.stderr)
        return 1

    hosts = find_powershell_hosts()
    if os.name == "nt" and not hosts:
        print("ERROR: neither pwsh.exe nor powershell.exe found on Windows", file=sys.stderr)
        return 1

    failures: list[str] = []
    if hosts:
        failures.extend(validate_ps_scripts(ps_scripts, hosts))
        host_labels = ", ".join(label for label, _ in hosts)
    else:
        host_labels = "skipped (non-Windows)"

    cs_status = "skipped"
    if not args.skip_cs and cs_scripts:
        csc = find_csc_exe() if os.name == "nt" else None
        if csc:
            failures.extend(validate_cs_helpers(cs_scripts, csc))
            cs_status = f"{len(cs_scripts)} compiled via csc.exe"
        else:
            cs_status = f"{len(cs_scripts)} discovered (csc.exe unavailable)"

    if failures:
        print(f"FAILED: {len(failures)} error(s) in embedded Windows scripts:", file=sys.stderr)
        for item in failures:
            print(f"  - {item}", file=sys.stderr)
        return 1

    print(
        f"OK: {len(ps_scripts)} embedded PowerShell script(s) parsed cleanly "
        f"[{host_labels}]; C# helpers: {cs_status}."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
