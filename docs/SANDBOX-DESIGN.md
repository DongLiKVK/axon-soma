# Axon Soma OS Sandbox Design

This document describes the threat model, defense-in-depth architecture, honest capability
reporting contract, and residual boundaries of `soma-core`'s sandbox subsystem
(`crates/soma-core/src/sandbox/` and `crates/soma-core/src/process_manager.rs`).

## 1. Design Constraints

- **Zero `unsafe` code**: The entire workspace enforces `#![forbid(unsafe_code)]`, including avoiding
  process-global `std::env::set_var` / `std::env::remove_var` (which are `unsafe` in Rust 2024).
- **Zero new external dependencies**: All guards, policy builders, and process-tree watchdogs are
  built exclusively on `std` and existing workspace dependencies.
- **Backward compatibility**: `SandboxProfile`, `SandboxProbeReport` (exact fields `requested`,
  `active`, `backend`, `degraded_reason`), `probe_sandbox`, `build_sandboxed_command`,
  `BackgroundProcessInfo`, and `BackgroundProcessStatus` keep their existing public contracts.
- **Honest probe reporting**: Any backend that does not enforce OS kernel-level isolation **must**
  populate a non-empty `degraded_reason`. It is forbidden to advertise a userspace-only guard as
  kernel-isolated.

## 2. Three-Platform Threat Model & Capability Matrix

| Control | Linux (`bwrap` usable) | macOS (`sandbox-exec`) | Windows (local zero-unsafe) | Windows (`axon-rs :4771` LPAC+Job route) |
| :--- | :--- | :--- | :--- | :--- |
| Kernel filesystem isolation | **KernelEnforced** (minimal `--ro-bind` + `--bind <ws>`, no `/`) | **KernelEnforced** (SBPL `(deny default)` + workspace subpath) | **NotEnforced** | **KernelEnforced** (LPAC / AppContainer ACL) |
| Kernel network isolation (`WorkspaceStrict`) | **KernelEnforced** (`--unshare-net`) | **KernelEnforced** (`(deny network*)`) | **NotEnforced** | **KernelEnforced** (LPAC network capability deny) |
| Kernel process isolation | **KernelEnforced** (PID/IPC/UTS unshare + `--die-with-parent`) | **KernelEnforced** (Seatbelt process/signal rules) | **NotEnforced** | **KernelEnforced** (Windows Job Object) |
| Env allowlist sanitization | **UserspaceGuard** (`env_clear()` + allowlist + denylist) | **UserspaceGuard** | **UserspaceGuard** | **UserspaceGuard** |
| Path / symlink / NTFS junction guard | **UserspaceGuard** (canonical walk + reparse check) | **UserspaceGuard** | **UserspaceGuard** (incl. `FILE_ATTRIBUTE_REPARSE_POINT`, ADS, DOS devices) | **UserspaceGuard** |
| Command preflight policy | **UserspaceGuard** | **UserspaceGuard** | **UserspaceGuard** (PowerShell `-enc`/IEX cradle, dangerous paths, strict network cmds) | **UserspaceGuard** |
| Process-tree timeout & output cleanup | **UserspaceGuard** (watchdog + recursive `pgrep`/`kill`) | **UserspaceGuard** (watchdog + recursive `pgrep`/`kill`) | **UserspaceGuard** (watchdog + `taskkill /T /F` + `Drop`) | **KernelEnforced + UserspaceGuard** |
| Per-stream ring buffer cap | 128 KiB (`MAX_BG_LOG_BUFFER_BYTES`) | 128 KiB | 128 KiB | 128 KiB |

`SandboxCapabilityMatrix` (`crates/soma-core/src/sandbox/capability.rs`) exposes this contract as
pure serializable metadata, including `AxonManagedSandboxRouteSpec` (`http://127.0.0.1:4771`,
`LPAC + AppContainer + Job Object`, `requires_unsafe_in_soma_core: false`) so future `bridge.rs`
wiring can delegate Windows execution cleanly without adding `unsafe` to `soma-core`.

## 3. Defense-in-Depth Mechanics

### 3.1 Environment Allowlist Sanitization (`sandbox/env.rs`)
- Calls `Command::env_clear()` before repopulating variables.
- Under `WorkspaceStandard` and `WorkspaceStrict`, applies a strict OS-specific allowlist **and**
  a defense-in-depth sensitive denylist covering credential prefixes (`AXON_`, `AWS_`, `OPENAI_`,
  `ANTHROPIC_`, `GEMINI_`, `DEEPSEEK_`, `GITHUB_`, `GH_`, `SSH_`, `GPG_`, `LD_`, `DYLD_`, etc.),
  suffixes (`_API_KEY`, `_TOKEN`, `_SECRET`, `_PASSWORD`, `_PRIVATE_KEY`, `_ACCESS_KEY`, etc.),
  and exact secrets (`DATABASE_URL`, `REDIS_URL`, `NODE_OPTIONS`, `CARGO_REGISTRY_TOKEN`, etc.).
- `WorkspaceStrict` omits host `USERPROFILE`, `HOMEDRIVE`, `HOMEPATH`, `APPDATA`, `LOCALAPPDATA`
  on Windows, and sets `HOME` to `workspace_root` on Unix.
- Even `SandboxProfile::Off` strips sensitive keys.
- `apply_sandboxed_env_from_iter` / `build_sandboxed_command_with_env` enable deterministic
  live-subprocess secret-leak testing without global env mutation.

### 3.2 Path, Symlink & NTFS Junction Guard (`sandbox/guard.rs`)
- Rejects NUL bytes, UNC/device prefixes (`\\?\`, `\\.\`, `\\host\share`, `//./`, `//?/`), NTFS
  alternate data streams (`:`), Windows reserved DOS device names (`CON`, `PRN`, `AUX`, `NUL`,
  `COM1`–`COM9`, `LPT1`–`LPT9`), and `..` traversal components.
- Walks every path component from canonical `workspace_root` down to the target using
  `fs::symlink_metadata`:
  - Detects both POSIX/Windows symlinks (`file_type().is_symlink()`) and Windows NTFS junctions
    via `MetadataExt::file_attributes() & 0x0000_0400` (`FILE_ATTRIBUTE_REPARSE_POINT`).
  - Canonicalizes every existing component/reparse point and rejects dangling links or targets
    resolving outside canonical `workspace_root` with `SandboxViolationKind::SymlinkOrJunctionEscape`.

### 3.3 Command Preflight Policy (`sandbox/guard.rs`)
- Rejects empty commands and NUL bytes.
- Blocks PowerShell encoded invocations (`-e`, `-ec`, `-enc`, `-encodedcommand`,
  `-encodedarguments`, `/` variants), `FromBase64String`, and `IEX`/`Invoke-Expression` download
  cradles.
- Blocks high-risk LOTL utilities (`certutil -urlcache`, `bitsadmin /transfer`, `reg save/export`,
  `schtasks /create`, `mshta`).
- Blocks references to dangerous OS paths (`System32`, `SysWOW64`, `/etc/shadow`, `/etc/passwd`,
  `/etc/sudoers`, `/root/`, etc.) and credential stores (`.ssh/`, `id_rsa`, `id_ed25519`,
  `.aws/credentials`, `.gnupg/`, `.kube/config`, `.docker/config.json`, `.netrc`, `.npmrc`, etc.).
- Evaluates relative `..` path depth across `/` and `\` so escapes like `..\secret.txt` or
  `a/../../b` fail while in-workspace `sub/../ok.txt` passes.
- Under `WorkspaceStrict`, additionally blocks command-position network tools (`curl`, `wget`,
  `iwr`, `irm`, `ssh`, `scp`, `sftp`, `ftp`, `nc`, `ncat`) and external absolute paths.

### 3.4 Unix Kernel Backends (`sandbox/unix.rs`)
- **macOS Seatbelt (`sandbox-exec`)**: generates a dynamic SBPL policy with `(version 1)`,
  `(deny default)`, read-only system subpaths, workspace read/write subpath (with SBPL literal
  escaping), explicit regex denies for sensitive user dot-dirs and `Library/Keychains`, and
  `(deny network*)` under `WorkspaceStrict`.
- **Linux Bubblewrap (`bwrap`)**: verifies both binary presence and user namespace usability
  before claiming kernel enforcement. Mounts minimal read-only system paths (never `--ro-bind / /`),
  places `--tmpfs /tmp` before `--bind <workspace> <workspace>`, enables `--unshare-pid`,
  `--unshare-ipc`, `--unshare-uts`, `--die-with-parent`, and `--new-session`, and adds
  `--unshare-net` + `--clearenv` under `WorkspaceStrict`.

### 3.5 Process-Tree Timeout & Output Hardening (`process_manager.rs`)
- `BackgroundProcessManager::start` / `start_with_limits` enforce command preflight via
  `build_sandboxed_command_checked` before spawning.
- Each stream uses a ring-buffered `BoundedLogBuffer` capped at `MAX_BG_LOG_BUFFER_BYTES` (128 KiB),
  skipping orphaned UTF-8 continuation bytes after wrap-around so truncated tails stay valid and
  bounded.
- An event-driven watchdog thread (mutex + condvar, zero busy-wait polling) enforces `timeout_ms`
  and `max_total_output_bytes` hard kills. Lock ordering strictly keeps `watchdog` outside the
  `ManagedProcess` lock to prevent deadlocks.
- On Windows, `taskkill /PID <pid> /T /F` runs **before** `child.kill()` while descendants remain
  attached in the OS process table, with a follow-up sweep if drainers indicate inherited pipe
  holders. On Unix, descendant PIDs are collected recursively via `pgrep -P` and signaled with
  `SIGTERM` followed by `SIGKILL`.
- `Drop` terminates and reaps every tracked process tree to prevent orphan processes.

## 4. Red-Team Verification (`crates/soma-core/tests/sandbox_redteam_e2e.rs`)

15 integration tests verify real enforcement behaviors:
1. Live subprocess env secret exfiltration blocked (`WorkspaceStandard` & `WorkspaceStrict`)
2. `WorkspaceStrict` strips host profile vars; `Off` still strips secrets
3. Absolute path escapes outside workspace, UNC, and device paths blocked
4. Relative traversal, NUL bytes, NTFS ADS, and DOS reserved names blocked
5. Live symlink / NTFS junction escape blocked for both read and nested write
6. Dangerous OS paths and credential stores blocked in `validate_command_policy` & `start`
7. PowerShell encoded commands and `IEX`/Base64 cradles blocked
8. Command-line path traversal and `WorkspaceStrict` network commands blocked
9. Live timeout watchdog kills slow process and sets `timed_out`
10. Live grandchild process tree reaped on both `stop()` and `Drop` (zero orphans)
11. Live > 256 KiB output flood truncated to <= 128 KiB ring buffer preserving final sentinel
12. Live output-flood hard kill triggers early with `output_limit_exceeded`
13. Linux `bwrap` minimal mount, tmpfs ordering, and strict `--unshare-net`/`--clearenv` checks
14. macOS Seatbelt SBPL policy escaping, credential-store denies, and strict `(deny network*)`
15. Windows honest `degraded_reason` and `SandboxCapabilityMatrix` JSON contract checks

## 5. Residual Boundaries

- **Local zero-unsafe Windows mode is NOT a kernel security boundary**: Determined code executed
  inside `cmd.exe` or `pwsh` can still perform direct syscalls, obfuscated string assembly, or
  direct socket I/O not caught by static preflight checks. Full filesystem/network/process
  containment on Windows requires delegating execution to the `axon-rs :4771` daemon using
  **LPAC + AppContainer + Job Object**.
- **Linux without unprivileged user namespaces** (e.g., restricted container seccomp/AppArmor
  profiles) cannot run `bwrap`; `probe_sandbox` detects this via a live usability check and
  honestly degrades to `process_confined` with `degraded_reason`.
- **Static command preflight** is defense-in-depth only; it never substitutes for kernel isolation.
