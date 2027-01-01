//! Unified `soma` CLI argument parser and routing logic.

use std::path::{Path, PathBuf};

use clap::{Args, Parser, Subcommand};

use crate::headless::{HeadlessOutputFormat, HeadlessRunArgs};
use crate::{DEFAULT_AXON_ENGINE_URL, DEFAULT_BRIDGE_HOST, DEFAULT_BRIDGE_PORT};

/// Unified command-line interface for Axon Soma (`soma`).
#[derive(Debug, Clone, Parser)]
#[command(
    name = "soma",
    about = "Axon Soma — unified pure-Rust coding agent CLI, TUI, and desktop launcher"
)]
pub struct SomaCli {
    #[command(subcommand)]
    pub command: Option<SomaSubcommand>,

    /// Execute a single non-interactive prompt (headless mode).
    #[arg(short = 'p', long = "prompt")]
    pub prompt: Option<String>,

    /// Path to a UTF-8 prompt file (`-` reads from stdin) for headless mode.
    #[arg(long)]
    pub prompt_file: Option<PathBuf>,

    /// Workspace root directory.
    #[arg(long)]
    pub workspace: Option<PathBuf>,

    /// Persistent data directory for sessions, traces, and extensions.
    #[arg(long, default_value = ".soma")]
    pub data_dir: PathBuf,

    /// Explicit session identifier.
    #[arg(long)]
    pub session: Option<String>,

    /// Automatically attach to / continue the most recent session.
    #[arg(short = 'c', long = "continue", conflicts_with = "resume")]
    pub continue_last: bool,

    /// Resume a specific session ID, or open the interactive picker when omitted (TUI only).
    #[arg(short = 'r', long = "resume", num_args = 0..=1, default_missing_value = "")]
    pub resume: Option<String>,

    /// Attach to an existing loopback `soma-core` bridge URL instead of running embedded.
    #[arg(long)]
    pub bridge_url: Option<String>,

    /// Optional `axon-rs` compute pool URL.
    #[arg(long, default_value = DEFAULT_AXON_ENGINE_URL)]
    pub engine_url: String,

    /// Disable connecting to the local `axon-rs` `:4771` compute pool.
    #[arg(long)]
    pub no_engine: bool,

    /// Run TUI in embedded mode (default when `--bridge-url` is omitted).
    #[arg(long)]
    pub embedded: bool,

    /// Run headless TUI frame verification and exit.
    #[arg(long)]
    pub check: bool,

    /// Headless permission mode (`plan_only`, `safe_auto`, `auto_edit`, `full_auto`, `ask_all`).
    #[arg(long)]
    pub permission_mode: Option<String>,

    /// Headless model override.
    #[arg(long)]
    pub model: Option<String>,

    /// Headless maximum automatic tool rounds.
    #[arg(long)]
    pub max_rounds: Option<usize>,

    /// Headless wall-clock timeout in seconds.
    #[arg(long)]
    pub timeout_secs: Option<u64>,

    /// Headless output format (`text`, `json`, or `jsonl`).
    #[arg(long, value_enum)]
    pub output_format: Option<HeadlessOutputFormat>,

    /// Headless isolated git worktree name (`soma-ci/<name>`).
    #[arg(long)]
    pub worktree: Option<String>,

    /// Headless comma-separated tool allowlist.
    #[arg(long, value_delimiter = ',')]
    pub allowed_tools: Vec<String>,

    /// Headless comma-separated tool denylist.
    #[arg(long, value_delimiter = ',')]
    pub disallowed_tools: Vec<String>,

    /// Headless hard spending cap in USD.
    #[arg(long)]
    pub max_budget_usd: Option<f64>,

    /// Headless JSON Schema output validation file.
    #[arg(long)]
    pub json_schema: Option<PathBuf>,
}

/// Subcommands supported by the unified `soma` binary.
#[derive(Debug, Clone, Subcommand)]
pub enum SomaSubcommand {
    /// Launch the `soma-desktop` workbench if installed alongside `soma`.
    Desktop(DesktopCliArgs),
    /// Start the loopback-only `:4780` local session bridge daemon.
    #[command(alias = "serve")]
    Daemon(DaemonCliArgs),
    /// Run offline-safe environment, sandbox, LSP, gateway, pool, and skills diagnostics.
    Doctor(DoctorCliArgs),
    /// Migrate settings, safe permissions, commands, skills, and MCP configs from Claude Code.
    Migrate(MigrateCliArgs),
    /// Execute a single non-interactive headless run (same as `soma -p ...`).
    Run(Box<HeadlessRunArgs>),
    /// Print unified version, protocol version, and license identity.
    Version(VersionCliArgs),
}

/// CLI args for `soma desktop`.
#[derive(Debug, Clone, Default, Args)]
pub struct DesktopCliArgs {
    /// Additional flags forwarded to `soma-desktop`.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub args: Vec<String>,
}

/// CLI args for `soma daemon` / `soma serve`.
#[derive(Debug, Clone, Args)]
pub struct DaemonCliArgs {
    #[arg(long, default_value = DEFAULT_BRIDGE_HOST)]
    pub host: String,
    #[arg(long, default_value_t = DEFAULT_BRIDGE_PORT)]
    pub port: u16,
    #[arg(long, default_value = ".soma")]
    pub data_dir: PathBuf,
    #[arg(long)]
    pub workspace: Option<PathBuf>,
    #[arg(long, default_value = DEFAULT_AXON_ENGINE_URL)]
    pub engine_url: String,
    #[arg(long)]
    pub no_engine: bool,
}

/// CLI args for `soma doctor`.
#[derive(Debug, Clone, Args)]
pub struct DoctorCliArgs {
    #[arg(long)]
    pub workspace: Option<PathBuf>,
    #[arg(long, default_value = ".soma")]
    pub data_dir: PathBuf,
    #[arg(long, default_value = DEFAULT_AXON_ENGINE_URL)]
    pub engine_url: String,
    #[arg(long)]
    pub no_engine: bool,
    /// Explicitly test HTTP reachability of the configured gateway (never invokes paid inference).
    #[arg(long)]
    pub probe_gateway: bool,
    /// Emit machine-readable JSON instead of text.
    #[arg(long)]
    pub json: bool,
}

/// CLI args for `soma migrate`.
#[derive(Debug, Clone, Args)]
pub struct MigrateCliArgs {
    /// Import from Claude Code project configuration (`.claude/`, `CLAUDE.md`, `.mcp.json`).
    #[arg(long)]
    pub from_claude: bool,
    /// Preview migration changes without writing files (default when `--apply` is omitted).
    #[arg(long)]
    pub dry_run: bool,
    /// Write migrated safe configs, permissions, commands, skills, and MCP manifests to `.soma/`.
    #[arg(long, conflicts_with = "dry_run")]
    pub apply: bool,
    /// Source project directory to scan (defaults to current working directory).
    #[arg(long)]
    pub source_dir: Option<PathBuf>,
    /// Target workspace receiving `.soma/` files (defaults to `--source-dir`).
    #[arg(long)]
    pub workspace: Option<PathBuf>,
    /// Optional data directory for migrated `extensions/` manifest.
    #[arg(long)]
    pub data_dir: Option<PathBuf>,
    /// Optional user-level `.claude` directory to inspect read-only for `CLAUDE.md`.
    #[arg(long)]
    pub user_claude_dir: Option<PathBuf>,
    /// Emit machine-readable JSON report.
    #[arg(long)]
    pub json: bool,
}

/// CLI args for `soma version`.
#[derive(Debug, Clone, Default, Args)]
pub struct VersionCliArgs {
    /// Emit machine-readable JSON output.
    #[arg(long)]
    pub json: bool,
}

/// Resolved launch options when routing `soma` into the native TUI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SomaTuiRoute {
    pub bridge_url: String,
    pub engine_url: String,
    pub no_engine: bool,
    pub data_dir: PathBuf,
    pub workspace: Option<PathBuf>,
    pub session: String,
    pub continue_last: bool,
    pub resume: Option<String>,
    pub embedded: bool,
    pub check: bool,
}

/// Deterministic routing decision produced by [`resolve_soma_route`].
#[derive(Debug, Clone)]
pub enum SomaRoute {
    Tui(SomaTuiRoute),
    Headless(Box<HeadlessRunArgs>),
    Desktop(DesktopCliArgs),
    Daemon(DaemonCliArgs),
    Doctor(DoctorCliArgs),
    Migrate(MigrateCliArgs),
    Version { json: bool },
}

/// Routes a parsed [`SomaCli`] into its concrete execution target.
pub fn resolve_soma_route(cli: SomaCli) -> Result<SomaRoute, String> {
    if let Some(sub) = cli.command {
        return match sub {
            SomaSubcommand::Desktop(args) => Ok(SomaRoute::Desktop(args)),
            SomaSubcommand::Daemon(args) => Ok(SomaRoute::Daemon(args)),
            SomaSubcommand::Doctor(args) => Ok(SomaRoute::Doctor(args)),
            SomaSubcommand::Migrate(args) => {
                if !args.from_claude {
                    return Err(
                        "missing migration source flag; currently supported: --from-claude"
                            .to_string(),
                    );
                }
                Ok(SomaRoute::Migrate(args))
            }
            SomaSubcommand::Run(args) => Ok(SomaRoute::Headless(args)),
            SomaSubcommand::Version(args) => Ok(SomaRoute::Version { json: args.json }),
        };
    }

    if cli.prompt.is_some() || cli.prompt_file.is_some() {
        if let Some(ref r) = cli.resume
            && r.trim().is_empty()
        {
            return Err(
                "headless --resume requires an explicit session ID (use TUI without -p for interactive picker)"
                    .to_string(),
            );
        }
        let args = HeadlessRunArgs {
            prompt: cli.prompt,
            prompt_file: cli.prompt_file,
            workspace: cli.workspace,
            data_dir: cli.data_dir,
            session: cli.session,
            permission_mode: cli.permission_mode,
            model: cli.model,
            max_rounds: cli.max_rounds,
            timeout_secs: cli
                .timeout_secs
                .or(Some(crate::headless::DEFAULT_TIMEOUT_SECS)),
            output_format: cli.output_format.unwrap_or(HeadlessOutputFormat::Text),
            no_engine: cli.no_engine,
            continue_latest: cli.continue_last,
            resume: cli.resume,
            worktree: cli.worktree,
            allowed_tools: cli.allowed_tools,
            disallowed_tools: cli.disallowed_tools,
            max_budget_usd: cli.max_budget_usd,
            json_schema: cli.json_schema,
        };
        return Ok(SomaRoute::Headless(Box::new(args)));
    }

    let embedded = cli.embedded || cli.bridge_url.is_none();
    let bridge_url = cli
        .bridge_url
        .unwrap_or_else(|| format!("http://{DEFAULT_BRIDGE_HOST}:{DEFAULT_BRIDGE_PORT}"));
    Ok(SomaRoute::Tui(SomaTuiRoute {
        bridge_url,
        engine_url: cli.engine_url,
        no_engine: cli.no_engine,
        data_dir: cli.data_dir,
        workspace: cli.workspace,
        session: cli.session.unwrap_or_else(|| "default".to_string()),
        continue_last: cli.continue_last,
        resume: cli.resume,
        embedded,
        check: cli.check,
    }))
}

/// Locates a sibling `soma-desktop` executable inside `exe_dir`.
#[must_use]
pub fn resolve_desktop_binary(exe_dir: Option<&Path>) -> Option<PathBuf> {
    let dir = exe_dir?;
    #[cfg(windows)]
    let candidates = ["soma-desktop.exe", "soma-desktop"];
    #[cfg(not(windows))]
    let candidates = ["soma-desktop"];

    for name in candidates {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}
