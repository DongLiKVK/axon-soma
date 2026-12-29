#!/usr/bin/env python3
"""Process-aware auto-reclaimer for ephemeral Cargo target directories.

Designed for unattended multi-round runs (e.g., Codex 24h validation loops)
under `<repo>/.local/runs/<run>/cargo-target*`. Defaults to read-only dry-run.
Uses only the Python 3.10+ standard library and suppresses console windows
when querying Windows processes.
"""

from __future__ import annotations

import argparse
import ctypes
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import time
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Callable

if os.name == "nt":
    import msvcrt
else:
    import fcntl

GIB = 1024**3
MIB = 1024**2
TARGET_NAME_RE = re.compile(r"^cargo-target(?:-[A-Za-z0-9._-]+)?$", re.IGNORECASE)
CACHEDIR_SIG = b"Signature: 8a477f597d28d172789f06886806bc55"
CARGO_SUBDIRS = ("debug", "release", "tmp")
REPO_TARGET_RECLAIM_ORDER = ("tmp", "debug", "release")
CARGO_MARKER_FILES = (".rustc_info.json", ".cargo-lock")
FILE_ATTRIBUTE_REPARSE_POINT = getattr(stat, "FILE_ATTRIBUTE_REPARSE_POINT", 0x0400)
MAX_LOG_BYTES = 2 * MIB
WIN_POWERSHELL_EXE = r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe"
TOAST_APP_ID = (
    r"{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\WindowsPowerShell\v1.0\powershell.exe"
)


def is_link_or_junction(path: Path) -> bool:
    """Return True if path is a symlink, Windows junction, or reparse point."""
    try:
        if path.is_symlink():
            return True
    except OSError:
        return True
    is_junction = getattr(path, "is_junction", None)
    if callable(is_junction):
        try:
            if is_junction():
                return True
        except OSError:
            return True
    try:
        st = os.lstat(path)
    except OSError:
        return False
    attrs = getattr(st, "st_file_attributes", 0)
    return bool(attrs & FILE_ATTRIBUTE_REPARSE_POINT)


def is_confined_path(path: Path, root: Path) -> bool:
    """Ensure path and every ancestor up to root are real entries inside root."""
    try:
        root_resolved = root.resolve(strict=True)
        path_abs = path if path.is_absolute() else (root / path)
        if not path_abs.exists() and not is_link_or_junction(path_abs):
            return False
        current = path_abs
        seen_root = False
        while True:
            if current.resolve(strict=False) == root_resolved:
                seen_root = True
                break
            if is_link_or_junction(current):
                return False
            parent = current.parent
            if parent == current:
                break
            current = parent
        if not seen_root:
            return False
        target_resolved = path_abs.resolve(strict=False)
    except OSError:
        return False
    return target_resolved != root_resolved and target_resolved.is_relative_to(
        root_resolved
    )


def looks_like_cargo_target(path: Path) -> bool:
    """Confirm a candidate directory actually holds Cargo build artifacts."""
    if not path.is_dir() or is_link_or_junction(path):
        return False
    tag = path / "CACHEDIR.TAG"
    try:
        if tag.is_file() and not is_link_or_junction(tag):
            with tag.open("rb") as fh:
                if fh.read(len(CACHEDIR_SIG)) == CACHEDIR_SIG:
                    return True
    except OSError:
        pass
    for marker in CARGO_MARKER_FILES:
        mp = path / marker
        try:
            if mp.is_file() and not is_link_or_junction(mp):
                return True
        except OSError:
            pass
    for sub in CARGO_SUBDIRS:
        sp = path / sub
        try:
            if sp.is_dir() and not is_link_or_junction(sp):
                return True
        except OSError:
            pass
    return False


def dir_stats(path: Path) -> tuple[int, float]:
    """Return (logical_bytes, newest_mtime) without following symlinks/junctions."""
    if is_link_or_junction(path):
        return 0, 0.0
    try:
        latest = os.lstat(path).st_mtime
    except OSError:
        return 0, 0.0
    total = 0
    stack = [path]
    while stack:
        current = stack.pop()
        try:
            with os.scandir(current) as it:
                for entry in it:
                    entry_path = Path(entry.path)
                    if is_link_or_junction(entry_path):
                        continue
                    try:
                        st = entry.stat(follow_symlinks=False)
                    except OSError:
                        continue
                    if st.st_mtime > latest:
                        latest = st.st_mtime
                    if stat.S_ISDIR(st.st_mode):
                        stack.append(entry_path)
                    elif stat.S_ISREG(st.st_mode):
                        total += st.st_size
        except OSError:
            continue
    return total, latest


def _find_powershell() -> str | None:
    for name in ("pwsh", "powershell"):
        found = shutil.which(name)
        if found:
            return found
    for candidate in (
        r"C:\Program Files\PowerShell\7\pwsh.exe",
        r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe",
    ):
        if os.path.isfile(candidate):
            return candidate
    return None


def _self_and_parent_pids() -> set[int]:
    pids = {os.getpid()}
    ppid = os.getppid()
    if ppid > 0:
        pids.add(ppid)
    return pids


def list_live_process_texts() -> tuple[bool, list[str], str]:
    """Return (scan_ok, texts_to_match, error_detail) for live OS processes.

    Excludes this process and its immediate parent so the GC command line
    never blocks itself. Fails closed (scan_ok=False) on inspection error.
    """
    excluded = _self_and_parent_pids()
    if os.name == "nt":
        ps_exe = _find_powershell()
        if not ps_exe:
            return False, [], "PowerShell executable not found"
        script = (
            "[Console]::OutputEncoding=[System.Text.Encoding]::UTF8;"
            "$ErrorActionPreference='Stop';"
            "$items=@(Get-CimInstance Win32_Process | ForEach-Object {"
            "  [PSCustomObject]@{"
            "    pid=[int]$_.ProcessId;"
            "    exe=[string]$_.ExecutablePath;"
            "    cmd=[string]$_.CommandLine"
            "  }"
            "});"
            "ConvertTo-Json -InputObject $items -Compress"
        )
        creationflags = getattr(subprocess, "CREATE_NO_WINDOW", 0)
        try:
            proc = subprocess.run(
                [
                    ps_exe,
                    "-NoLogo",
                    "-NoProfile",
                    "-NonInteractive",
                    "-WindowStyle",
                    "Hidden",
                    "-Command",
                    script,
                ],
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
                timeout=20,
                check=False,
                creationflags=creationflags,
            )
        except (OSError, subprocess.SubprocessError) as exc:
            return False, [], f"process query failed: {exc}"
        if proc.returncode != 0:
            err = (proc.stderr or proc.stdout or "").strip()[:300]
            return False, [], f"process query exited {proc.returncode}: {err}"
        raw = (proc.stdout or "").strip()
        if not raw:
            return False, [], "process query returned empty output"
        try:
            parsed = json.loads(raw)
        except json.JSONDecodeError as exc:
            return False, [], f"process query JSON error: {exc}"
        if isinstance(parsed, dict):
            parsed = [parsed]
        if not isinstance(parsed, list) or not parsed:
            return False, [], "process query returned no process entries"
        texts: list[str] = []
        for row in parsed:
            if not isinstance(row, dict):
                continue
            pid = row.get("pid")
            if isinstance(pid, int) and pid in excluded:
                continue
            exe = str(row.get("exe") or "")
            cmd = str(row.get("cmd") or "")
            if exe or cmd:
                texts.append(f"{exe}\n{cmd}")
        return True, texts, ""

    proc_root = Path("/proc")
    if not proc_root.is_dir():
        return False, [], "/proc unavailable"
    texts = []
    seen = 0
    try:
        for entry in proc_root.iterdir():
            if not entry.name.isdigit():
                continue
            pid = int(entry.name)
            if pid in excluded:
                continue
            seen += 1
            parts: list[str] = []
            try:
                raw_cmd = (entry / "cmdline").read_bytes()
                if raw_cmd:
                    parts.append(
                        raw_cmd.replace(b"\x00", b" ").decode("utf-8", "replace")
                    )
            except OSError:
                pass
            try:
                parts.append(os.readlink(entry / "exe"))
            except OSError:
                pass
            if parts:
                texts.append("\n".join(parts))
    except OSError as exc:
        return False, [], f"/proc scan failed: {exc}"
    if seen == 0:
        return False, [], "/proc returned zero processes"
    return True, texts, ""


def build_name_pattern(dir_name: str) -> re.Pattern[str]:
    """Boundary-exact regex so 'cargo-target' never matches 'cargo-target-R12'."""
    flags = re.IGNORECASE if os.name == "nt" else 0
    return re.compile(
        rf"(?<![A-Za-z0-9._-]){re.escape(dir_name)}(?![A-Za-z0-9._-])",
        flags,
    )


def find_matching_process_count(dir_name: str, proc_texts: list[str]) -> int:
    pattern = build_name_pattern(dir_name)
    return sum(1 for txt in proc_texts if pattern.search(txt))


def _clear_readonly_and_retry(func: Callable[[str], Any], path_str: str) -> None:
    try:
        os.chmod(path_str, stat.S_IWRITE | stat.S_IREAD)
    except OSError:
        pass
    func(path_str)


def _onexc_handler(
    func: Callable[[str], Any], path_str: str, _exc: BaseException
) -> None:
    _clear_readonly_and_retry(func, path_str)


def _onerror_handler(
    func: Callable[[str], Any], path_str: str, _exc_info: Any
) -> None:
    _clear_readonly_and_retry(func, path_str)


def safe_rmtree(path: Path, runs_root: Path) -> bool:
    """Delete a verified Cargo target directory strictly confined to runs_root."""
    return safe_rmtree_confined(path, runs_root, require_cargo_marker=True)


def safe_rmtree_confined(
    path: Path, root: Path, *, require_cargo_marker: bool = True
) -> bool:
    """Delete a real directory strictly confined inside root."""
    if not is_confined_path(path, root):
        return False
    if require_cargo_marker and not looks_like_cargo_target(path):
        return False
    if sys.version_info >= (3, 12):
        shutil.rmtree(path, onexc=_onexc_handler)
    else:
        shutil.rmtree(path, onerror=_onerror_handler)
    return not path.exists()


def is_repo_target_active(repo_target_dir: Path, proc_texts: list[str]) -> bool:
    """Return True if any live process references the main repo target directory."""
    parts = [re.escape(p) for p in repo_target_dir.parts if p and p != os.sep]
    if not parts:
        return True
    # Build separator-tolerant pattern matching both backslash and slash paths.
    parent_tail = repo_target_dir.parent.name
    name = repo_target_dir.name
    flags = re.IGNORECASE if os.name == "nt" else 0
    if parent_tail:
        pat = re.compile(
            rf"{re.escape(parent_tail)}[\\/]+{re.escape(name)}(?![A-Za-z0-9._-])",
            flags,
        )
    else:
        pat = build_name_pattern(name)
    return any(pat.search(txt) for txt in proc_texts)


def send_windows_toast(title: str, body: str) -> tuple[bool, str]:
    """Send a non-blocking Windows toast notification via PowerShell 5.1."""
    if os.name != "nt":
        return False, "toast unsupported on non-Windows"
    if not os.path.isfile(WIN_POWERSHELL_EXE):
        return False, "Windows PowerShell 5.1 not found"
    ps_script = (
        "$ErrorActionPreference='Stop';"
        "[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] | Out-Null;"
        "[Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType = WindowsRuntime] | Out-Null;"
        "$t=[System.Security.SecurityElement]::Escape($env:AXON_ALERT_TITLE);"
        "$b=[System.Security.SecurityElement]::Escape($env:AXON_ALERT_BODY);"
        "$xml=New-Object Windows.Data.Xml.Dom.XmlDocument;"
        "$xml.LoadXml(\"<toast><visual><binding template='ToastText02'><text id='1'>$t</text><text id='2'>$b</text></binding></visual></toast>\");"
        "$toast=[Windows.UI.Notifications.ToastNotification]::new($xml);"
        f"[Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('{TOAST_APP_ID}').Show($toast);"
        "Write-Output 'OK'"
    )
    env = os.environ.copy()
    env["AXON_ALERT_TITLE"] = title
    env["AXON_ALERT_BODY"] = body
    creationflags = getattr(subprocess, "CREATE_NO_WINDOW", 0)
    try:
        proc = subprocess.run(
            [
                WIN_POWERSHELL_EXE,
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-WindowStyle",
                "Hidden",
                "-Command",
                ps_script,
            ],
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=10,
            check=False,
            env=env,
            creationflags=creationflags,
        )
    except (OSError, subprocess.SubprocessError) as exc:
        return False, f"toast failed: {exc}"
    if proc.returncode != 0:
        detail = (proc.stderr or proc.stdout or "").strip()[:200]
        return False, f"toast exited {proc.returncode}: {detail}"
    return True, "sent"


def _write_json_atomic(path: Path, data: dict[str, Any]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp_path = path.with_suffix(path.suffix + f".{os.getpid()}.tmp")
    tmp_path.write_text(
        json.dumps(data, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
    )
    os.replace(tmp_path, path)


def _update_alert_breaker(
    *,
    alert_file: Path,
    apply: bool,
    reasons: list[str],
    now: float,
    cooldown_minutes: float,
    summary: dict[str, Any],
    notifier: Callable[[str, str], tuple[bool, str]],
) -> dict[str, Any]:
    state: dict[str, Any] = {
        "alert_file": alert_file.as_posix(),
        "active": bool(reasons),
        "reasons": reasons,
        "cleared": False,
        "notified": False,
        "notify_status": "skipped",
    }
    if not apply:
        return state

    if not reasons:
        if alert_file.exists():
            try:
                alert_file.unlink()
                state["cleared"] = True
            except OSError as exc:
                state["notify_status"] = f"clear_failed: {exc}"
        return state

    prev: dict[str, Any] = {}
    if alert_file.is_file():
        try:
            loaded = json.loads(alert_file.read_text(encoding="utf-8"))
            if isinstance(loaded, dict):
                prev = loaded
        except (OSError, json.JSONDecodeError):
            prev = {}

    now_iso = datetime.fromtimestamp(now, tz=timezone.utc).isoformat()
    first_ts = prev.get("first_triggered_ts") or now_iso
    last_notified_epoch = prev.get("last_notified_epoch")
    cooldown_sec = max(0.0, cooldown_minutes) * 60.0
    should_notify = (
        not isinstance(last_notified_epoch, (int, float))
        or (now - float(last_notified_epoch)) >= cooldown_sec
    )
    if should_notify:
        title = "Axon-Soma Disk Guard Alert"
        body = (
            f"Issues: {', '.join(reasons)} | "
            f"runs={summary['total_after_gib']:.1f}GiB, "
            f"target={summary['repo_target_after_gib']:.1f}GiB, "
            f"D: free={summary['disk_free_after_gib']:.1f}GiB"
        )
        ok, detail = notifier(title, body)
        state["notified"] = ok
        state["notify_status"] = detail
        if ok:
            last_notified_epoch = now
    else:
        state["notify_status"] = "cooldown"

    record = {
        "active": True,
        "reasons": reasons,
        "first_triggered_ts": first_ts,
        "updated_ts": now_iso,
        "last_notified_epoch": last_notified_epoch,
        "notify_status": state["notify_status"],
        **summary,
    }
    try:
        _write_json_atomic(alert_file, record)
    except OSError as exc:
        state["notify_status"] = f"{state['notify_status']}; write_failed: {exc}"
    return state


def discover_targets(runs_root: Path) -> list[Path]:
    """Return direct `<runs_root>/<run>/cargo-target*` Cargo target directories."""
    if not runs_root.is_dir() or is_link_or_junction(runs_root):
        return []
    found: list[Path] = []
    try:
        run_entries = sorted(runs_root.iterdir(), key=lambda p: p.name)
    except OSError:
        return []
    for run_dir in run_entries:
        if not run_dir.is_dir() or is_link_or_junction(run_dir):
            continue
        if not is_confined_path(run_dir, runs_root):
            continue
        try:
            children = sorted(run_dir.iterdir(), key=lambda p: p.name)
        except OSError:
            continue
        for child in children:
            if not TARGET_NAME_RE.match(child.name):
                continue
            if not is_confined_path(child, runs_root):
                continue
            if not looks_like_cargo_target(child):
                continue
            found.append(child)
    return found


def acquire_lock(lock_path: Path):
    """Acquire a non-blocking single-instance lock file, or return None if busy."""
    lock_path.parent.mkdir(parents=True, exist_ok=True)
    fh = lock_path.open("a+b")
    try:
        fh.seek(0)
        if os.name == "nt":
            if fh.tell() == 0 and lock_path.stat().st_size == 0:
                fh.write(b"0")
                fh.flush()
            fh.seek(0)
            msvcrt.locking(fh.fileno(), msvcrt.LK_NBLCK, 1)
        else:
            fcntl.flock(fh.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError:
        fh.close()
        return None
    return fh


def release_lock(fh) -> None:
    if fh is None:
        return
    try:
        fh.seek(0)
        if os.name == "nt":
            msvcrt.locking(fh.fileno(), msvcrt.LK_UNLCK, 1)
        else:
            fcntl.flock(fh.fileno(), fcntl.LOCK_UN)
    except OSError:
        pass
    finally:
        fh.close()


def disk_free_bytes(path: Path) -> int:
    probe = path if path.exists() else path.parent
    try:
        return shutil.disk_usage(probe).free
    except OSError:
        return 0


def append_audit_log(log_path: Path, record: dict[str, Any]) -> None:
    try:
        log_path.parent.mkdir(parents=True, exist_ok=True)
        if log_path.exists() and log_path.stat().st_size > MAX_LOG_BYTES:
            backup = log_path.with_suffix(log_path.suffix + ".1")
            if backup.exists():
                backup.unlink()
            log_path.replace(backup)
        with log_path.open("a", encoding="utf-8", newline="\n") as fh:
            fh.write(json.dumps(record, ensure_ascii=False) + "\n")
    except OSError:
        pass


def _fmt_size(num_bytes: int) -> str:
    if num_bytes >= GIB:
        return f"{num_bytes / GIB:.2f} GiB"
    return f"{num_bytes / MIB:.1f} MiB"


def _safe_print(text: str) -> None:
    if sys.stdout is None:
        return
    try:
        sys.stdout.write(text + "\n")
        sys.stdout.flush()
    except OSError:
        pass


def _hide_console_if_windows() -> None:
    # No-op unless running in a visible console is avoided via pythonw.exe.
    if os.name == "nt" and sys.stdout is None:
        try:
            ctypes.windll.kernel32.FreeConsole()
        except Exception:
            pass


def _reclaim_repo_target(
    *,
    repo_target_dir: Path,
    apply: bool,
    force: bool,
    scan_ok: bool,
    proc_texts: list[str],
    max_repo_target_gb: float,
    min_free_gb: float,
    disk_free_after_runs: int,
    min_age_minutes: float,
    low_disk_min_age_minutes: float,
    now: float,
    lister: Callable[[], tuple[bool, list[str], str]],
    now_fn: Callable[[], float] | None,
) -> tuple[int, int, list[str], list[str], list[str]]:
    """Monitor main repo target/ and reclaim subdirs only above cap or low disk."""
    if not looks_like_cargo_target(repo_target_dir):
        return 0, 0, [], [], []

    before_bytes, _ = dir_stats(repo_target_dir)
    max_bytes = max(0.0, max_repo_target_gb) * GIB
    min_free_bytes = max(0.0, min_free_gb) * GIB
    over_cap = max_repo_target_gb > 0 and before_bytes > max_bytes
    low_disk = min_free_gb > 0 and disk_free_after_runs < min_free_bytes
    if not (over_cap or low_disk):
        return before_bytes, before_bytes, [], [], []

    if not scan_ok and not force:
        return before_bytes, before_bytes, [], [], []
    if not force and is_repo_target_active(repo_target_dir, proc_texts):
        return before_bytes, before_bytes, [], [repo_target_dir.as_posix()], []

    needed_age = low_disk_min_age_minutes if low_disk else min_age_minutes
    subdirs: list[tuple[int, float, Path, int, float]] = []
    for sub_name in REPO_TARGET_RECLAIM_ORDER:
        sub_path = repo_target_dir / sub_name
        if not sub_path.is_dir() or is_link_or_junction(sub_path):
            continue
        if not is_confined_path(sub_path, repo_target_dir):
            continue
        sz, mt = dir_stats(sub_path)
        age_m = max(0.0, (now - mt) / 60.0) if mt > 0 else 999999.0
        prio = 0 if sub_name == "tmp" else 1
        subdirs.append((prio, mt, sub_path, sz, age_m))
    subdirs.sort(key=lambda t: (t[0], t[1]))

    rem_bytes = before_bytes
    rem_free = disk_free_after_runs
    deleted: list[str] = []
    kept_active: list[str] = []
    errors: list[str] = []
    reclaimed = 0

    for _prio, _mt, sub_path, sz, age_m in subdirs:
        still_over = max_repo_target_gb > 0 and rem_bytes > max_bytes
        still_low = min_free_gb > 0 and rem_free < min_free_bytes
        if not (still_over or still_low):
            break
        if age_m < needed_age:
            continue
        label = f"target/{sub_path.name}"
        if not apply:
            deleted.append(f"[DRYRUN] {label}")
            rem_bytes -= sz
            rem_free += sz
            continue
        if not force:
            cur_ok, cur_texts, cur_err = lister()
            if not cur_ok:
                errors.append(
                    f"{label}: aborted before delete (process scan failed: {cur_err})"
                )
                break
            if is_repo_target_active(repo_target_dir, cur_texts):
                kept_active.append(label)
                break
            _, cur_mt = dir_stats(sub_path)
            cur_age = (
                max(0.0, (time.time() - cur_mt) / 60.0)
                if (now_fn is None and cur_mt > 0)
                else age_m
            )
            if cur_age < needed_age:
                continue
        try:
            ok = safe_rmtree_confined(
                sub_path, repo_target_dir, require_cargo_marker=False
            )
        except OSError as exc:
            ok = False
            errors.append(f"{label}: {exc}")
        if ok:
            deleted.append(label)
            reclaimed += sz
            rem_bytes -= sz
            rem_free += sz
        elif not any(e.startswith(f"{label}:") for e in errors):
            errors.append(f"{label}: refused by safety guard")

    after_bytes = max(0, before_bytes - reclaimed)
    return before_bytes, after_bytes, deleted, kept_active, errors


def run_reclaim(
    *,
    runs_root: Path,
    apply: bool,
    min_age_minutes: float,
    max_total_gb: float,
    min_free_gb: float,
    pressure_min_age_minutes: float,
    force: bool,
    log_file: Path | None,
    repo_target_dir: Path | None = None,
    max_repo_target_gb: float = 0.0,
    repo_target_min_age_minutes: float = 60.0,
    repo_target_low_disk_min_age_minutes: float = 15.0,
    alert_file: Path | None = None,
    alert_cooldown_minutes: float = 60.0,
    process_lister: Callable[[], tuple[bool, list[str], str]] | None = None,
    disk_free_fn: Callable[[Path], int] | None = None,
    notifier: Callable[[str, str], tuple[bool, str]] | None = None,
    now_fn: Callable[[], float] | None = None,
) -> tuple[int, dict[str, Any]]:
    now = (now_fn or time.time)()
    runs_resolved = runs_root.resolve(strict=False)
    free_fn = disk_free_fn or disk_free_bytes
    free_before = free_fn(runs_resolved) if runs_resolved.exists() else 0

    lock_fh = None
    if apply and runs_resolved.exists():
        lock_fh = acquire_lock(runs_resolved / ".reclaim.lock")
        if lock_fh is None:
            payload = {
                "ts": datetime.now(timezone.utc).isoformat(),
                "mode": "apply",
                "runs_root": runs_resolved.as_posix(),
                "skipped_busy_lock": True,
                "process_scan_ok": False,
                "total_before_bytes": 0,
                "total_after_bytes": 0,
                "repo_target_before_bytes": 0,
                "repo_target_after_bytes": 0,
                "reclaimable_bytes": 0,
                "reclaimed_bytes": 0,
                "disk_free_before_bytes": free_before,
                "disk_free_after_bytes": free_before,
                "deleted": [],
                "repo_target_deleted": [],
                "candidates": [],
                "kept_active": [],
                "kept_recent": [],
                "alert": {"active": False, "reasons": [], "notified": False},
                "errors": [],
            }
            return 0, payload

    try:
        lister = process_lister or list_live_process_texts
        scan_ok, proc_texts, scan_err = lister()
        targets = discover_targets(runs_resolved)

        records: list[dict[str, Any]] = []
        for path in targets:
            size_bytes, newest_mt = dir_stats(path)
            age_min = max(0.0, (now - newest_mt) / 60.0) if newest_mt > 0 else 999999.0
            proc_hits = (
                find_matching_process_count(path.name, proc_texts) if scan_ok else 0
            )
            rel = path.relative_to(runs_resolved).as_posix()
            records.append(
                {
                    "path": rel,
                    "_abs": path,
                    "name": path.name,
                    "bytes": size_bytes,
                    "newest_mtime": newest_mt,
                    "idle_minutes": round(age_min, 2),
                    "active_proc_hits": proc_hits,
                    "reason": "",
                    "deleted": False,
                }
            )

        total_before = sum(r["bytes"] for r in records)
        remaining_bytes = total_before
        remaining_free = free_before
        max_total_bytes = max(0.0, max_total_gb) * GIB
        min_free_bytes = max(0.0, min_free_gb) * GIB

        selected: list[dict[str, Any]] = []
        kept_active: list[str] = []
        kept_recent: list[dict[str, Any]] = []

        # Pass 1: idle TTL sweep (never touch active dirs unless --force).
        ttl_leftovers: list[dict[str, Any]] = []
        for rec in sorted(records, key=lambda r: r["newest_mtime"]):
            if not scan_ok and not force:
                ttl_leftovers.append(rec)
                continue
            if rec["active_proc_hits"] > 0 and not force:
                kept_active.append(rec["path"])
                continue
            if rec["idle_minutes"] >= min_age_minutes:
                rec["reason"] = "idle_ttl"
                selected.append(rec)
                remaining_bytes -= rec["bytes"]
                remaining_free += rec["bytes"]
            else:
                ttl_leftovers.append(rec)

        # Pass 2: pressure LRU eviction if total cap or free-space floor is breached.
        if (scan_ok or force) and (
            (max_total_gb > 0 and remaining_bytes > max_total_bytes)
            or (min_free_gb > 0 and remaining_free < min_free_bytes)
        ):
            for rec in sorted(ttl_leftovers, key=lambda r: r["newest_mtime"]):
                still_over_cap = max_total_gb > 0 and remaining_bytes > max_total_bytes
                still_low_disk = min_free_gb > 0 and remaining_free < min_free_bytes
                if not (still_over_cap or still_low_disk):
                    break
                if rec["active_proc_hits"] > 0 and not force:
                    continue
                if rec["idle_minutes"] >= pressure_min_age_minutes:
                    rec["reason"] = "pressure_cap" if still_over_cap else "low_disk"
                    selected.append(rec)
                    remaining_bytes -= rec["bytes"]
                    remaining_free += rec["bytes"]

        selected_paths = {r["path"] for r in selected}
        for rec in sorted(records, key=lambda r: r["idle_minutes"]):
            if rec["path"] in selected_paths or rec["path"] in kept_active:
                continue
            kept_recent.append(
                {
                    "path": rec["path"],
                    "bytes": rec["bytes"],
                    "idle_minutes": rec["idle_minutes"],
                }
            )

        reclaimable = sum(r["bytes"] for r in selected)
        reclaimed = 0
        deleted_paths: list[str] = []
        errors: list[str] = []
        exit_code = 0

        if apply:
            if not scan_ok and not force:
                errors.append(f"process scan failed (fail-closed): {scan_err}")
                exit_code = 3
            else:
                for rec in selected:
                    target_path: Path = rec["_abs"]
                    # TOCTOU re-check immediately before deletion.
                    if not force:
                        cur_ok, cur_texts, cur_err = lister()
                        if not cur_ok:
                            errors.append(
                                f"{rec['path']}: aborted before delete (process scan failed: {cur_err})"
                            )
                            exit_code = 3
                            break
                        if find_matching_process_count(rec["name"], cur_texts) > 0:
                            kept_active.append(rec["path"])
                            continue
                        _, latest_mt = dir_stats(target_path)
                        cur_age = (
                            max(0.0, (time.time() - latest_mt) / 60.0)
                            if (now_fn is None and latest_mt > 0)
                            else rec["idle_minutes"]
                        )
                        needed_age = (
                            min_age_minutes
                            if rec["reason"] == "idle_ttl"
                            else pressure_min_age_minutes
                        )
                        if cur_age < needed_age:
                            continue
                    try:
                        ok = safe_rmtree(target_path, runs_resolved)
                    except OSError as exc:
                        ok = False
                        errors.append(f"{rec['path']}: {exc}")
                    rec["deleted"] = ok
                    if ok:
                        reclaimed += rec["bytes"]
                        deleted_paths.append(rec["path"])
                    elif not any(e.startswith(f"{rec['path']}:") for e in errors):
                        errors.append(f"{rec['path']}: refused by safety guard")
        elif not scan_ok:
            errors.append(f"process scan failed (dry-run only): {scan_err}")

        free_mid = free_fn(runs_resolved) if runs_resolved.exists() else free_before
        repo_target_before = 0
        repo_target_after = 0
        repo_target_deleted: list[str] = []
        if repo_target_dir is not None:
            rt_resolved = repo_target_dir.resolve(strict=False)
            (
                repo_target_before,
                repo_target_after,
                repo_target_deleted,
                rt_kept_active,
                rt_errors,
            ) = _reclaim_repo_target(
                repo_target_dir=rt_resolved,
                apply=apply,
                force=force,
                scan_ok=scan_ok,
                proc_texts=proc_texts,
                max_repo_target_gb=max_repo_target_gb,
                min_free_gb=min_free_gb,
                disk_free_after_runs=free_mid,
                min_age_minutes=repo_target_min_age_minutes,
                low_disk_min_age_minutes=repo_target_low_disk_min_age_minutes,
                now=now,
                lister=lister,
                now_fn=now_fn,
            )
            kept_active.extend(rt_kept_active)
            errors.extend(rt_errors)
            if apply:
                reclaimed += max(0, repo_target_before - repo_target_after)

        free_after = free_fn(runs_resolved) if runs_resolved.exists() else free_mid
        runs_reclaimed = sum(r["bytes"] for r in selected if r["deleted"])
        total_after = total_before - runs_reclaimed

        alert_reasons: list[str] = []
        if not scan_ok and not force:
            alert_reasons.append("process_scan_failed")
        if max_total_gb > 0 and total_after > max_total_bytes:
            alert_reasons.append("runs_cap_exceeded")
        if (
            repo_target_dir is not None
            and max_repo_target_gb > 0
            and repo_target_after > max(0.0, max_repo_target_gb) * GIB
        ):
            alert_reasons.append("repo_target_cap_exceeded")
        if min_free_gb > 0 and free_after < min_free_bytes:
            alert_reasons.append("low_disk_free")

        effective_alert_file = (
            alert_file
            if alert_file is not None
            else (runs_resolved / ".disk_pressure_alert.json")
        )
        alert_state = _update_alert_breaker(
            alert_file=effective_alert_file,
            apply=apply,
            reasons=alert_reasons,
            now=now,
            cooldown_minutes=alert_cooldown_minutes,
            summary={
                "total_after_gib": round(total_after / GIB, 3),
                "max_total_gib": round(max_total_gb, 2),
                "repo_target_after_gib": round(repo_target_after / GIB, 3),
                "max_repo_target_gib": round(max_repo_target_gb, 2),
                "disk_free_after_gib": round(free_after / GIB, 2),
                "min_free_gib": round(min_free_gb, 2),
                "kept_active": sorted(set(kept_active)),
            },
            notifier=notifier or send_windows_toast,
        )

        public_candidates = [
            {
                "path": r["path"],
                "bytes": r["bytes"],
                "idle_minutes": r["idle_minutes"],
                "active_proc_hits": r["active_proc_hits"],
                "reason": r["reason"],
                "deleted": r["deleted"],
            }
            for r in selected
        ]
        payload = {
            "ts": datetime.fromtimestamp(now, tz=timezone.utc).isoformat(),
            "mode": "apply" if apply else "dry-run",
            "runs_root": runs_resolved.as_posix(),
            "process_scan_ok": scan_ok,
            "total_before_bytes": total_before,
            "total_after_bytes": total_after,
            "repo_target_before_bytes": repo_target_before,
            "repo_target_after_bytes": repo_target_after,
            "reclaimable_bytes": reclaimable,
            "reclaimed_bytes": reclaimed,
            "disk_free_before_bytes": free_before,
            "disk_free_after_bytes": free_after,
            "deleted_count": len(deleted_paths),
            "deleted": deleted_paths,
            "repo_target_deleted": repo_target_deleted,
            "candidates": public_candidates,
            "kept_active": sorted(set(kept_active)),
            "kept_recent": kept_recent,
            "alert": alert_state,
            "errors": errors,
        }
        if apply and log_file is not None and (
            deleted_paths
            or repo_target_deleted
            or errors
            or not scan_ok
            or alert_reasons
            or total_before > 0
            or repo_target_before > 0
        ):
            append_audit_log(
                log_file,
                {
                    "ts": payload["ts"],
                    "mode": payload["mode"],
                    "process_scan_ok": scan_ok,
                    "total_before_gib": round(total_before / GIB, 3),
                    "total_after_gib": round(total_after / GIB, 3),
                    "repo_target_after_gib": round(repo_target_after / GIB, 3),
                    "reclaimed_gib": round(reclaimed / GIB, 3),
                    "disk_free_after_gib": round(free_after / GIB, 2),
                    "deleted": deleted_paths,
                    "repo_target_deleted": repo_target_deleted,
                    "kept_active": payload["kept_active"],
                    "alert_active": alert_state["active"],
                    "alert_reasons": alert_reasons,
                    "alert_notified": alert_state["notified"],
                    "errors": errors,
                },
            )
        return exit_code, payload
    finally:
        release_lock(lock_fh)


def _print_human(payload: dict[str, Any]) -> None:
    if payload.get("skipped_busy_lock"):
        _safe_print("Skipped: another reclaim instance holds .reclaim.lock")
        return
    _safe_print(f"Mode: {payload['mode']}")
    _safe_print(f"Runs root: {payload['runs_root']}")
    _safe_print(
        f"Targets total: {_fmt_size(payload['total_before_bytes'])} -> "
        f"{_fmt_size(payload['total_after_bytes'])} "
        f"(reclaimable: {_fmt_size(payload['reclaimable_bytes'])}, "
        f"reclaimed: {_fmt_size(payload['reclaimed_bytes'])})"
    )
    if payload.get("repo_target_before_bytes", 0) > 0:
        _safe_print(
            f"Repo target/: {_fmt_size(payload['repo_target_before_bytes'])} -> "
            f"{_fmt_size(payload['repo_target_after_bytes'])}"
        )
    if payload.get("repo_target_deleted"):
        _safe_print(
            "Repo target cleaned: " + ", ".join(payload["repo_target_deleted"])
        )
    alert = payload.get("alert") or {}
    if alert.get("active"):
        _safe_print(
            f"ALERT ACTIVE: {', '.join(alert.get('reasons', []))} "
            f"(notify={alert.get('notify_status', 'n/a')})"
        )
    elif alert.get("cleared"):
        _safe_print("ALERT CLEARED: disk pressure back within thresholds")
    _safe_print(
        f"Disk free: {_fmt_size(payload['disk_free_before_bytes'])} -> "
        f"{_fmt_size(payload['disk_free_after_bytes'])}"
    )
    if payload["kept_active"]:
        _safe_print(f"Kept active ({len(payload['kept_active'])}): " + ", ".join(payload["kept_active"]))
    if payload["kept_recent"]:
        _safe_print(f"Kept recent ({len(payload['kept_recent'])}):")
        for item in payload["kept_recent"]:
            _safe_print(
                f"  - {item['path']} ({_fmt_size(item['bytes'])}, idle {item['idle_minutes']}m)"
            )
    if payload["candidates"]:
        _safe_print(f"Candidates ({len(payload['candidates'])}):")
        for item in payload["candidates"]:
            flag = "DELETED" if item["deleted"] else "DRYRUN"
            _safe_print(
                f"  [{flag}] {item['path']} ({_fmt_size(item['bytes'])}, "
                f"idle {item['idle_minutes']}m, {item['reason']})"
            )
    if payload["errors"]:
        _safe_print(f"Errors ({len(payload['errors'])}):")
        for err in payload["errors"]:
            _safe_print(f"  - {err}")


def build_parser() -> argparse.ArgumentParser:
    default_repo = Path(__file__).resolve().parent.parent
    parser = argparse.ArgumentParser(
        description="Process-aware auto-reclaimer for .local/runs/*/cargo-target* directories."
    )
    parser.add_argument(
        "--runs-root",
        type=Path,
        default=default_repo / ".local" / "runs",
        help="Root directory containing run folders (default: <repo>/.local/runs).",
    )
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument(
        "--dry-run",
        action="store_true",
        help="Preview removable directories without deleting (default).",
    )
    mode.add_argument(
        "--apply",
        action="store_true",
        help="Delete eligible inactive Cargo target directories.",
    )
    parser.add_argument(
        "--min-age-minutes",
        type=float,
        default=10.0,
        help="Idle minutes before an inactive target dir is reclaimed (default: 10.0).",
    )
    parser.add_argument(
        "--max-total-gb",
        type=float,
        default=20.0,
        help="Hard LRU cap across all cargo-target* dirs in GiB (0 disables, default: 20.0).",
    )
    parser.add_argument(
        "--min-free-gb",
        type=float,
        default=100.0,
        help="Trigger pressure LRU eviction below this free disk space in GiB (0 disables, default: 100.0).",
    )
    parser.add_argument(
        "--pressure-min-age-minutes",
        type=float,
        default=2.0,
        help="Minimum idle minutes during cap/low-disk eviction (default: 2.0).",
    )
    parser.add_argument(
        "--repo-target-dir",
        type=Path,
        default=None,
        help="Optional main repo target/ dir to monitor and reclaim above --max-repo-target-gb or low disk.",
    )
    parser.add_argument(
        "--max-repo-target-gb",
        type=float,
        default=25.0,
        help="Main repo target/ cap in GiB (0 disables cap, default: 25.0).",
    )
    parser.add_argument(
        "--repo-target-min-age-minutes",
        type=float,
        default=60.0,
        help="Idle minutes required before cleaning repo target/ subdirs on cap breach (default: 60.0).",
    )
    parser.add_argument(
        "--repo-target-low-disk-min-age-minutes",
        type=float,
        default=15.0,
        help="Idle minutes required before cleaning repo target/ subdirs on low disk (default: 15.0).",
    )
    parser.add_argument(
        "--alert-file",
        type=Path,
        default=None,
        help="Circuit-breaker alert JSON flag path (default: <runs-root>/.disk_pressure_alert.json).",
    )
    parser.add_argument(
        "--alert-cooldown-minutes",
        type=float,
        default=60.0,
        help="Minimum minutes between toast notifications while alert remains active (default: 60.0).",
    )
    parser.add_argument(
        "--no-toast",
        action="store_true",
        help="Write circuit-breaker alert flag without sending Windows toast notifications.",
    )
    parser.add_argument(
        "--force",
        action="store_true",
        help="Override process-scan guard (do NOT use in scheduled tasks).",
    )
    parser.add_argument(
        "--log-file",
        type=Path,
        default=None,
        help="JSONL audit log path (default: <runs-root>/_reclaim_history.jsonl on --apply).",
    )
    parser.add_argument(
        "--no-log",
        action="store_true",
        help="Disable JSONL audit log writing.",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="Emit structured JSON to stdout.",
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    _hide_console_if_windows()
    args = build_parser().parse_args(argv)
    log_file: Path | None = None
    if args.apply and not args.no_log:
        log_file = (
            args.log_file
            if args.log_file is not None
            else (args.runs_root / "_reclaim_history.jsonl")
        )
    rc, payload = run_reclaim(
        runs_root=args.runs_root,
        apply=args.apply,
        min_age_minutes=args.min_age_minutes,
        max_total_gb=args.max_total_gb,
        min_free_gb=args.min_free_gb,
        pressure_min_age_minutes=args.pressure_min_age_minutes,
        force=args.force,
        log_file=log_file,
        repo_target_dir=args.repo_target_dir,
        max_repo_target_gb=args.max_repo_target_gb,
        repo_target_min_age_minutes=args.repo_target_min_age_minutes,
        repo_target_low_disk_min_age_minutes=args.repo_target_low_disk_min_age_minutes,
        alert_file=args.alert_file,
        alert_cooldown_minutes=args.alert_cooldown_minutes,
        notifier=(lambda _t, _b: (False, "disabled")) if args.no_toast else None,
    )
    if args.json:
        _safe_print(json.dumps(payload, ensure_ascii=False, indent=2))
    else:
        _print_human(payload)
    return rc


if __name__ == "__main__":
    raise SystemExit(main())
