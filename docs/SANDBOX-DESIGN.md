# Axon Soma OS Sandbox Design

This document describes the threat model, defense-in-depth architecture, Fail-Closed enforcement
gate, dual-channel Windows LPAC+Job delegation, L3 OCI container escape hatch, honest capability
reporting contract, and real-kernel red-team verification for `axon-soma`
(`crates/soma-core/src/sandbox/`, `crates/soma-core/src/workspace_ops.rs`, and
`crates/soma-core/src/process_manager.rs`).

## 1. Design Constraints

- **Zero `unsafe` code**: The entire `axon-soma` workspace enforces `#![forbid(unsafe_code)]`
  (including avoiding process-global `std::env::set_var` / `remove_var`).
- **Zero new external dependencies**: All guards, policy builders, loopback HTTP/1.1 client,
  sidecar CLI delegation, OCI container wrapper, and process-tree watchdogs use only `std` and
  existing workspace dependencies (`Cargo.lock` untouched).
- **Strict repo boundary**: `axon-soma` **never** links `axon-rs` Rust crates. Windows kernel
  isolation crosses strictly via loopback HTTP (`127.0.0.1:4771`) or the standalone sidecar CLI
  (`axon sandbox-exec`).
- **Honest probe reporting**: `degraded_reason = None` and `is_kernel_enforced() == true` are
  emitted **only** when execution actually runs inside an OS kernel boundary (`axon_lpac_job`,
  `bubblewrap`, `macos_seatbelt`, or `container_oci`).

## 2. Unified Execution Pipeline (Foreground + Background)

Both foreground `LocalWorkspaceOps::run_command` and background `BackgroundProcessManager` share
the same sandbox pipeline (the legacy bare `spawn_sanitized_shell_command` bypass has been removed):

1. Static command preflight guard (`sandbox::validate_command_policy`)
2. 4-channel runtime backend probe (`sandbox::probe_sandbox_with_config`)
3. Fail-Closed hard gate (`sandbox::enforce_fail_closed`)
   - When `profile` is `WorkspaceStrict` or `ContainerStrict`, `sandbox_fail_closed` is `true`
     (default; configurable via `.soma/config.json` or `SOMA_SANDBOX_FAIL_CLOSED`), and
     `!report.is_kernel_enforced()`, execution is **hard-rejected** with
     `SomaError::SandboxKernelRequired { backend, reason, remediation }`.
4. Execution inside the resolved backend with bounded output (128 KiB ring buffer for background;
   256 KiB per-stream cap for foreground), cancellation (`CancelToken`), timeout, and recursive
   process-tree teardown (Windows `taskkill /PID <pid> /T /F` or Job Object `TerminateJobObject`;
   Unix recursive `pgrep -P` + `kill -TERM/-KILL`).
5. Auditability: `ToolExecutionOutput`, `ToolCallResult.output["sandbox_probe"]`,
   `BridgeEvent::ToolCallFinished.sandbox_probe`, and headless JSONL events carry the exact
   `SandboxProbeReport` used for that command.

## 3. Four-Channel Backend Routing (`sandbox/managed.rs`)

For non-`Off` profiles, `resolve_managed_channel` selects the strongest available backend:

1. **Channel 1 — Windows `axon-rs :4771` Loopback HTTP (`axon_lpac_job`)**:
   - Probes `GET /api/sandbox/probe` -> executes via authenticated `POST /api/sandbox/exec`
     with cancel support via `POST /api/sandbox/cancel` (`degraded_reason = None`).
2. **Channel 2 — Windows Sidecar CLI (`axon_lpac_job`)**:
   - Probes `SOMA_SANDBOX_HELPER` (or sibling / `PATH` `axon.exe` / `axon-sandbox-helper.exe`)
     via `sandbox-probe --json` -> executes via `axon sandbox-exec --spec-stdin`
     (`degraded_reason = None`).
3. **Channel 3 — L3 OCI Container Escape Hatch (`container_oci`)**:
   - Used for `SandboxProfile::ContainerStrict` or when `SOMA_SANDBOX_CONTAINER_FALLBACK=1`.
   - Probes `docker` / `podman` and wraps with:
     `--rm --read-only --cap-drop=ALL --security-opt=no-new-privileges [--network=none] --pids-limit=64 --memory=1g --tmpfs /tmp:rw,noexec,nosuid -v <ws>:/workspace:rw -w /workspace <image> sh -c <cmd>`
     (`degraded_reason = None`).
4. **Channel 4 — Honest Userspace Fallback (`windows_process_confined` / `process_confined`)**:
   - Always populates a non-empty `degraded_reason`. Hard-blocked by Fail-Closed under
     `WorkspaceStrict` / `ContainerStrict` when `sandbox_fail_closed = true`.

## 4. Capability Matrix & UI Badges

| Control | Windows (`axon_lpac_job`) | Linux (`bubblewrap`) | macOS (`sandbox-exec`) | L3 Container (`container_oci`) | Local Windows fallback |
| :--- | :--- | :--- | :--- | :--- | :--- |
| Kernel filesystem isolation | **KernelEnforced** (LPAC ACL + revoke/verify) | **KernelEnforced** (minimal `--ro-bind` + `--bind <ws>`) | **KernelEnforced** (SBPL `(deny default)`) | **KernelEnforced** (`--read-only` + workspace bind) | NotEnforced |
| Kernel network isolation (strict) | **KernelEnforced** (zero network Capability SIDs) | **KernelEnforced** (`--unshare-net`) | **KernelEnforced** (`(deny network*)`) | **KernelEnforced** (`--network=none`) | NotEnforced |
| Kernel process & resource caps | **KernelEnforced** (Job Object: `KILL_ON_JOB_CLOSE`, `ActiveProcessLimit`, `JobMemoryLimit`, hard CPU cap) | **KernelEnforced** (PID/IPC/UTS unshare + `--die-with-parent` + `ulimit` wrapper) | **KernelEnforced** (Seatbelt process/signal rules) | **KernelEnforced** (`--pids-limit=64 --memory=1g`) | NotEnforced |
| Env allowlist sanitization | UserspaceGuard + minimal UTF-16 env block | UserspaceGuard + `--clearenv` | UserspaceGuard | UserspaceGuard | UserspaceGuard |
| Reparse/junction/path guard | UserspaceGuard + pre-ACL escaping-junction reject | UserspaceGuard | UserspaceGuard | UserspaceGuard | UserspaceGuard |
| Fail-Closed gate | Enforced | Enforced | Enforced | Enforced | **Rejects strict execution** |

Canonical UI badges shared across `soma-core` (`sandbox_badge_label`), `soma-tui` header/status
bar/`/doctor`, and `soma-desktop` pills/governance panel:
- `KERNEL ENFORCED (LPAC+Job)` / `KERNEL ENFORCED (bwrap)` / `KERNEL ENFORCED (Seatbelt)` (green)
- `CONTAINER (OCI)` (green)
- `DEGRADED (Userspace)` (amber)
- `FAIL-CLOSED` (red)
- `SANDBOX OFF` (muted)

## 5. Real-Kernel Red-Team Verification (`sandbox_kernel_redteam_e2e.rs`)

Unlike static regex checks, all 8 real-kernel tests bypass `validate_command_policy` string
patterns to prove the **OS kernel itself** enforces each boundary (plus 1 Phase 0 foreground
pipeline test; **0 ignored**):

1. **Obfuscated outside canary read**: dynamic env-concatenated path outside workspace → kernel
   Access Denied, canary absent from stdout/stderr, `cleanup_state == "clean"`.
2. **Dynamic outside parent write**: dynamic env-concatenated redirect outside workspace → kernel
   Access Denied, marker file does not exist.
3. **NTFS junction / symlink escape**: pre-existing escaping junction inside workspace → pre-ACL
   validator refuses ACL grant before `SetNamedSecurityInfoW` runs.
4. **`WorkspaceStrict` outbound TCP block (no `curl`)**: Node.js (`--preserve-symlinks
   --preserve-symlinks-main`) `net.connect` to live local `TcpListener` → kernel rejects with
   `EACCES`/`EPERM`, listener accepts 0 connections.
5. **Grandchild process tree zero-residue**: Node detached grandchild writes PID file → Job Object
   timeout kills entire tree (`timed_out=true`, `killed_by_job=true`), PID confirmed absent in
   `tasklist`.
6. **Resource bomb caps**: `ActiveProcessLimit=1` blocks nested `cmd.exe`; `JobMemoryLimit=64MiB`
   kills 160 MiB `Buffer.alloc` after `MEM_START` marker.
7. **Zero credential leak + zero ACL residue**: guest env contains no `OPENAI_API_KEY` /
   `AWS_SECRET_ACCESS_KEY` / `GITHUB_TOKEN` / etc.; `cleanup_state == "clean"`; `icacls <ws>`
   confirms zero leftover `S-1-15-2-` / `APPLICATION PACKAGE AUTHORITY` ACEs.
8. **Fail-Closed negative test**: `ManagedSandboxConfig::disabled()` + `WorkspaceStrict` +
   `sandbox_fail_closed=true` → foreground `run_command` hard-rejected with
   `SomaError::SandboxKernelRequired` and remediation guidance.

## 6. Residual Boundaries

- **macOS `sandbox-exec` runtime**: covered by unit policy tests and added `macos-latest` CI job;
  requires macOS hardware/CI run to verify live kernel execution.
- **Linux `bwrap` runtime**: `axon-lab` is reachable over SSH but currently does not have `bwrap`
  installed; `.github/workflows/ci.yml` installs `bubblewrap` and runs `sandbox_redteam_e2e` on
  `ubuntu-latest`.
- **L3 OCI container backend**: implemented and command-verified; live execution requires Docker or
  Podman installed on the host.
- **Windows `node.exe` / PowerShell notes**: PowerShell startup under strict LPAC may hit ETW
  logging denials (`PSEtwLog`) and Node.js requires `--preserve-symlinks --preserve-symlinks-main`
  to avoid `lstat 'C:\'` EPERM.
