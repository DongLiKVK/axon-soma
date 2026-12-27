//! Read-only Claude Code workspace migrator (`soma migrate --from-claude`).
//!
//! Scans `CLAUDE.md`, `.claude/settings.json`, `.claude/settings.local.json`, `.mcp.json`,
//! `.claude/commands/*.md`, and `.claude/skills/**/SKILL.md` without ever modifying the source
//! directory. Writes safe equivalents into `.soma/` only when `apply == true`, strictly blocking
//! sandbox-bypass or dangerous wildcard rules and never persisting plaintext secrets.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::config::{
    PersistedGatewayConfig, SomaConfigV1, load_effective_config_with_env, save_workspace_config,
    validate_api_key_env_name,
};
use crate::extensions::{
    EXTENSION_CONTRACT_VERSION, ExtensionManifestV1, ExtensionMcpServerV1, SHELL_METACHARS,
};
use crate::mcp_http::McpHttpConfig;
use crate::skills_discovery::{
    SkillDiagnosticSeverity, SkillsDirectoryLintReport, discover_workspace_instructions,
    lint_skills_directory,
};
use crate::{GatewayApiFormat, SomaError, WorkspacePermissionRules};

const MAX_INSTRUCTION_SCAN_BYTES: usize = 32 * 1024;
const MIGRATED_MCP_EXTENSION_ID: &str = "claude-migrated-mcp";
const MANIFEST_FILE_NAME: &str = "soma-extension.json";

/// Dangerous command prefixes refused during automated allow-rule migration.
const DANGEROUS_COMMAND_PREFIXES: &[&str] = &[
    "rm -rf",
    "rm -fr",
    "sudo",
    "su",
    "chmod 777",
    "chown",
    "curl",
    "wget",
    "bash",
    "sh",
    "zsh",
    "pwsh",
    "powershell",
    "cmd",
    "eval",
    "dd",
    "mkfs",
    "format",
    "shutdown",
    "reboot",
    "kill -9",
    "git push --force",
    "git push -f",
    "git reset --hard",
    "del /f",
    "rd /s",
];

/// Sensitive key fragments treated as credential fields for redaction.
const SECRET_KEY_FRAGMENTS: &[&str] = &[
    "KEY",
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "AUTH",
    "AUTHORIZATION",
    "X-API-KEY",
    "CREDENTIAL",
];

/// Secret value prefixes that must never be persisted in plaintext.
const SECRET_VALUE_PREFIXES: &[&str] = &[
    "sk-",
    "sk_",
    "sk-ant-",
    "aiza",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "xoxb-",
    "xoxp-",
    "akia",
    "asia",
    "bearer ",
    "eyj",
];

/// Options for running [`migrate_from_claude`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeMigrationOptions {
    pub source_dir: PathBuf,
    pub target_workspace: PathBuf,
    pub target_data_dir: Option<PathBuf>,
    pub user_claude_dir: Option<PathBuf>,
    pub apply: bool,
}

/// One item discovered and imported (or planned for import in dry-run mode).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationItem {
    pub kind: String,
    pub source: String,
    pub destination: String,
    pub summary: String,
}

/// One rule, setting, or server rejected for safety or sandbox-integrity reasons.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationSkippedItem {
    pub source: String,
    pub item: String,
    pub reason: String,
}

/// Audit record for a detected credential that was stripped and replaced by an env reference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationRedactedSecret {
    pub source: String,
    pub key: String,
    pub env_var: String,
    pub preview: String,
}

/// Structured audit report emitted by [`migrate_from_claude`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeMigrationReport {
    pub applied: bool,
    pub source_dir: String,
    pub target_workspace: String,
    pub imported: Vec<MigrationItem>,
    pub skipped_unsafe: Vec<MigrationSkippedItem>,
    pub redacted_secrets: Vec<MigrationRedactedSecret>,
    pub manual_actions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills_lint: Option<SkillsDirectoryLintReport>,
}

/// Scans a Claude Code project (and optional user `.claude` dir) and optionally applies safe
/// migrations into `<target_workspace>/.soma/` without modifying any source file.
pub fn migrate_from_claude(
    opts: &ClaudeMigrationOptions,
) -> Result<ClaudeMigrationReport, SomaError> {
    if !opts.source_dir.is_dir() {
        return Err(SomaError::InvalidRequest(format!(
            "migration source directory does not exist: {}",
            opts.source_dir.display()
        )));
    }
    let canon_source = fs::canonicalize(&opts.source_dir).map_err(|err| {
        SomaError::Io(format!(
            "failed to canonicalize source dir '{}': {err}",
            opts.source_dir.display()
        ))
    })?;
    if opts.apply {
        fs::create_dir_all(&opts.target_workspace).map_err(|err| {
            SomaError::Io(format!(
                "failed to create target workspace '{}': {err}",
                opts.target_workspace.display()
            ))
        })?;
    }

    let mut report = ClaudeMigrationReport {
        applied: opts.apply,
        source_dir: opts.source_dir.display().to_string(),
        target_workspace: opts.target_workspace.display().to_string(),
        imported: Vec::new(),
        skipped_unsafe: Vec::new(),
        redacted_secrets: Vec::new(),
        manual_actions: Vec::new(),
        skills_lint: None,
    };

    // 1. Discover CLAUDE.md instructions (natively read by Axon Soma's skills_discovery).
    migrate_instructions(
        &opts.source_dir,
        opts.user_claude_dir.as_deref(),
        &mut report,
    );

    // 2. Parse settings.json + settings.local.json (permissions, gateway hints, mcpServers).
    let mut perm_rules = load_existing_permissions(&opts.target_workspace);
    let mut perm_changed = false;
    let mut gateway_hint: Option<PersistedGatewayConfig> = None;
    let mut stdio_mcps: BTreeMap<String, ExtensionMcpServerV1> = BTreeMap::new();
    let mut http_mcps: BTreeMap<String, McpHttpConfig> = BTreeMap::new();

    for rel in [".claude/settings.json", ".claude/settings.local.json"] {
        let path = opts.source_dir.join(rel);
        if !path.is_file() || is_symlink(&path) {
            continue;
        }
        let raw = fs::read_to_string(&path)
            .map_err(|err| SomaError::Io(format!("failed to read '{}': {err}", path.display())))?;
        let val: Value = serde_json::from_str(&raw).map_err(|err| {
            SomaError::Serialization(format!("failed to parse '{}': {err}", path.display()))
        })?;
        process_settings_json(
            rel,
            &val,
            &mut perm_rules,
            &mut perm_changed,
            &mut gateway_hint,
            &mut stdio_mcps,
            &mut http_mcps,
            &mut report,
        );
    }

    // 3. Parse project-level .mcp.json (stdio and HTTP/SSE MCP servers).
    let mcp_json_path = opts.source_dir.join(".mcp.json");
    if mcp_json_path.is_file() && !is_symlink(&mcp_json_path) {
        let raw = fs::read_to_string(&mcp_json_path).map_err(|err| {
            SomaError::Io(format!(
                "failed to read '{}': {err}",
                mcp_json_path.display()
            ))
        })?;
        let val: Value = serde_json::from_str(&raw).map_err(|err| {
            SomaError::Serialization(format!(
                "failed to parse '{}': {err}",
                mcp_json_path.display()
            ))
        })?;
        if let Some(servers) = val.get("mcpServers").and_then(Value::as_object) {
            process_mcp_servers(
                ".mcp.json",
                servers,
                &mut stdio_mcps,
                &mut http_mcps,
                &mut report,
            );
        }
    }

    // Persist safe gateway config (ONLY api_key_env, never raw keys).
    if let Some(gw) = gateway_hint {
        let config_path = opts.target_workspace.join(".soma").join("config.json");
        let summary = format!(
            "provider={} endpoint={} model={} api_key_env={}",
            gw.provider_id,
            gw.endpoint_url,
            gw.default_model,
            gw.api_key_env.as_deref().unwrap_or("(none)")
        );
        if opts.apply {
            let mut existing = load_existing_workspace_config(&opts.target_workspace)?;
            existing.gateway = Some(gw);
            save_workspace_config(&opts.target_workspace, &existing)?;
        }
        report.imported.push(MigrationItem {
            kind: "config".to_string(),
            source: ".claude/settings.json".to_string(),
            destination: config_path.display().to_string(),
            summary,
        });
    }

    // Persist merged safe permissions.json.
    if perm_changed {
        dedup_sort_permissions(&mut perm_rules);
        let perm_path = opts.target_workspace.join(".soma").join("permissions.json");
        if opts.apply {
            write_json_atomic(&perm_path, &perm_rules)?;
        }
        report.imported.push(MigrationItem {
            kind: "permissions".to_string(),
            source: ".claude/settings.json".to_string(),
            destination: perm_path.display().to_string(),
            summary: format!(
                "allow_tools={} allow_cmd_prefixes={} allow_write_globs={} deny_tools={} deny_cmd_prefixes={} deny_write_globs={}",
                perm_rules.allow_tools.len(),
                perm_rules.allow_command_prefixes.len(),
                perm_rules.allow_write_globs.len(),
                perm_rules.deny_tools.len(),
                perm_rules.deny_command_prefixes.len(),
                perm_rules.deny_write_globs.len(),
            ),
        });
    }

    // Persist MCP servers as a compatible ExtensionManifestV1.
    if !stdio_mcps.is_empty() || !http_mcps.is_empty() {
        let mut required_capabilities = Vec::new();
        if !stdio_mcps.is_empty() {
            required_capabilities.push("mcp.stdio.v1".to_string());
        }
        if !http_mcps.is_empty() {
            required_capabilities.push("mcp.http.v1".to_string());
        }
        let manifest = ExtensionManifestV1 {
            manifest_version: EXTENSION_CONTRACT_VERSION,
            id: MIGRATED_MCP_EXTENSION_ID.to_string(),
            name: "Migrated Claude Code MCP Servers".to_string(),
            version: "0.1.0".to_string(),
            description:
                "Imported read-only from Claude Code settings/.mcp.json without raw secrets.".into(),
            required_capabilities,
            skills: Vec::new(),
            mcp_servers: stdio_mcps.into_values().collect(),
            http_mcp_servers: http_mcps.into_values().collect(),
            hooks: Vec::new(),
            policy_hints: None,
            theme_tokens: BTreeMap::new(),
            ui_slots: Vec::new(),
        };
        let ext_base = opts.target_data_dir.as_deref().map_or_else(
            || opts.target_workspace.join(".soma").join("extensions"),
            |d| d.join("extensions"),
        );
        let manifest_path = ext_base
            .join(MIGRATED_MCP_EXTENSION_ID)
            .join(MANIFEST_FILE_NAME);
        if opts.apply {
            write_json_atomic(&manifest_path, &manifest)?;
        }
        report.imported.push(MigrationItem {
            kind: "mcp_extension".to_string(),
            source: ".mcp.json / .claude/settings.json".to_string(),
            destination: manifest_path.display().to_string(),
            summary: format!(
                "stdio_servers={} http_servers={}",
                manifest.mcp_servers.len(),
                manifest.http_mcp_servers.len()
            ),
        });
    }

    // 4. Commands: .claude/commands/*.md -> .soma/commands/*.md
    migrate_commands(
        &opts.source_dir,
        &canon_source,
        &opts.target_workspace,
        opts.apply,
        &mut report,
    )?;

    // 5. Skills: .claude/skills/**/SKILL.md -> .soma/skills/<pkg>/... + lint_skills_directory
    migrate_skills(
        &opts.source_dir,
        &canon_source,
        &opts.target_workspace,
        opts.apply,
        &mut report,
    )?;

    Ok(report)
}

/// Renders a concise human-readable audit report for `soma migrate`.
#[must_use]
pub fn format_migration_report_text(report: &ClaudeMigrationReport) -> String {
    let mode = if report.applied {
        "APPLIED"
    } else {
        "DRY-RUN PREVIEW (pass --apply to write into .soma/)"
    };
    let mut lines = vec![
        format!("Axon Soma Claude Code Migration [{mode}]"),
        format!("Source: {}", report.source_dir),
        format!("Target: {}", report.target_workspace),
        String::new(),
        format!("Imported ({}):", report.imported.len()),
    ];
    if report.imported.is_empty() {
        lines.push("  (none)".to_string());
    } else {
        for item in &report.imported {
            lines.push(format!(
                "  - [{}] {} -> {} ({})",
                item.kind, item.source, item.destination, item.summary
            ));
        }
    }

    lines.push(String::new());
    lines.push(format!("Skipped Unsafe ({}):", report.skipped_unsafe.len()));
    if report.skipped_unsafe.is_empty() {
        lines.push("  (none)".to_string());
    } else {
        for sk in &report.skipped_unsafe {
            lines.push(format!("  - [{}] {} — {}", sk.source, sk.item, sk.reason));
        }
    }

    lines.push(String::new());
    lines.push(format!(
        "Redacted Secrets ({}):",
        report.redacted_secrets.len()
    ));
    if report.redacted_secrets.is_empty() {
        lines.push("  (none)".to_string());
    } else {
        for sec in &report.redacted_secrets {
            lines.push(format!(
                "  - [{}] {} ({}) -> env '{}' (never persisted)",
                sec.source, sec.key, sec.preview, sec.env_var
            ));
        }
    }

    if let Some(ref lint) = report.skills_lint {
        lines.push(String::new());
        lines.push(format!(
            "Skills Lint: packages={} total_body_bytes={} errors={} warnings={} valid={}",
            lint.packages_checked,
            lint.total_body_bytes,
            lint.error_count(),
            lint.warning_count(),
            lint.valid
        ));
        for diag in &lint.diagnostics {
            let sev = match diag.severity {
                SkillDiagnosticSeverity::Error => "ERROR",
                SkillDiagnosticSeverity::Warning => "WARN",
            };
            lines.push(format!("  - [{sev}] {}: {}", diag.code, diag.message));
        }
    }

    lines.push(String::new());
    lines.push(format!("Manual Actions ({}):", report.manual_actions.len()));
    if report.manual_actions.is_empty() {
        lines.push("  (none)".to_string());
    } else {
        for act in &report.manual_actions {
            lines.push(format!("  - {act}"));
        }
    }
    lines.join("\n")
}

fn migrate_instructions(
    source_dir: &Path,
    user_claude_dir: Option<&Path>,
    report: &mut ClaudeMigrationReport,
) {
    let discovered =
        discover_workspace_instructions(source_dir, user_claude_dir, MAX_INSTRUCTION_SCAN_BYTES);
    let root_claude = source_dir.join("CLAUDE.md");
    let root_agents = source_dir.join("AGENTS.md");
    if root_claude.is_file() {
        if root_agents.is_file() {
            report.manual_actions.push(
                "Both AGENTS.md and CLAUDE.md exist at workspace root; Axon Soma loads AGENTS.md first — merge any unique instructions from CLAUDE.md if needed.".to_string(),
            );
        } else {
            let matched = discovered
                .entries
                .iter()
                .any(|e| e.scope == "workspace" && e.filename == "CLAUDE.md");
            if matched {
                report.imported.push(MigrationItem {
                    kind: "instructions".to_string(),
                    source: root_claude.display().to_string(),
                    destination: "(natively discovered in-place)".to_string(),
                    summary: "CLAUDE.md verified readable by skills_discovery".to_string(),
                });
            }
        }
    }

    let dot_claude_md = source_dir.join(".claude").join("CLAUDE.md");
    if dot_claude_md.is_file() {
        report.manual_actions.push(format!(
            "Found '{}'; Axon Soma discovers root CLAUDE.md/AGENTS.md directly — copy or link rules you want active into root AGENTS.md.",
            dot_claude_md.display()
        ));
    }

    if let Some(user_dir) = user_claude_dir {
        let user_claude_md = user_dir.join("CLAUDE.md");
        if user_claude_md.is_file() {
            report.imported.push(MigrationItem {
                kind: "instructions".to_string(),
                source: user_claude_md.display().to_string(),
                destination: "(global user CLAUDE.md discovered)".to_string(),
                summary: "Global CLAUDE.md recognized; place in ~/.config/axon-soma/ (or %APPDATA%\\axon-soma\\) for automatic loading.".to_string(),
            });
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn process_settings_json(
    source_label: &str,
    val: &Value,
    perm_rules: &mut WorkspacePermissionRules,
    perm_changed: &mut bool,
    gateway_hint: &mut Option<PersistedGatewayConfig>,
    stdio_mcps: &mut BTreeMap<String, ExtensionMcpServerV1>,
    http_mcps: &mut BTreeMap<String, McpHttpConfig>,
    report: &mut ClaudeMigrationReport,
) {
    if val
        .get("dangerouslySkipPermissions")
        .and_then(Value::as_bool)
        == Some(true)
    {
        report.skipped_unsafe.push(MigrationSkippedItem {
            source: source_label.to_string(),
            item: "dangerouslySkipPermissions: true".to_string(),
            reason: "sandbox and approval bypass flags are strictly forbidden in Axon Soma"
                .to_string(),
        });
    }

    if let Some(perms) = val.get("permissions").and_then(Value::as_object) {
        if let Some(mode) = perms.get("defaultMode").and_then(Value::as_str)
            && matches!(
                mode.trim(),
                "bypassPermissions" | "dontAsk" | "dangerouslySkipPermissions"
            )
        {
            report.skipped_unsafe.push(MigrationSkippedItem {
                source: source_label.to_string(),
                item: format!("permissions.defaultMode={mode}"),
                reason: "sandbox-bypass defaultMode is strictly refused".to_string(),
            });
        }

        if let Some(allow_arr) = perms.get("allow").and_then(Value::as_array) {
            for rule in allow_arr.iter().filter_map(Value::as_str) {
                if apply_claude_allow_rule(source_label, rule, perm_rules, report) {
                    *perm_changed = true;
                }
            }
        }
        if let Some(deny_arr) = perms.get("deny").and_then(Value::as_array) {
            for rule in deny_arr.iter().filter_map(Value::as_str) {
                if apply_claude_deny_rule(rule, perm_rules) {
                    *perm_changed = true;
                }
            }
        }
    }

    // Extract safe gateway hints using env var references ONLY (zero plaintext secret persistence).
    let top_model = val
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let mut env_base_url: Option<String> = None;
    let mut env_model: Option<String> = None;
    let mut env_api_key_ref: Option<String> = None;

    if let Some(env_map) = val.get("env").and_then(Value::as_object) {
        for (k, raw_v) in env_map {
            let Some(v) = raw_v.as_str() else {
                continue;
            };
            let trimmed = v.trim();
            if trimmed.is_empty() {
                continue;
            }
            let key_upper = k.trim().to_ascii_uppercase();
            if key_upper == "ANTHROPIC_BASE_URL" {
                env_base_url = Some(trimmed.to_string());
                continue;
            }
            if key_upper == "ANTHROPIC_MODEL" {
                env_model = Some(trimmed.to_string());
                continue;
            }
            if let Some(env_ref) = extract_env_placeholder(trimmed) {
                if matches!(
                    key_upper.as_str(),
                    "ANTHROPIC_API_KEY" | "ANTHROPIC_AUTH_TOKEN"
                ) {
                    env_api_key_ref = Some(env_ref);
                }
                continue;
            }
            if is_secret_key(&key_upper) || looks_like_secret_value(trimmed) {
                let target_env = derive_safe_env_var(&key_upper, "CLAUDE_MIGRATED_SECRET");
                report.redacted_secrets.push(MigrationRedactedSecret {
                    source: source_label.to_string(),
                    key: format!("env.{k}"),
                    env_var: target_env.clone(),
                    preview: redact_secret_preview(trimmed),
                });
                report.manual_actions.push(format!(
                    "Set environment variable '{target_env}' in your shell instead of keeping plaintext 'env.{k}' in {source_label}."
                ));
                if matches!(
                    key_upper.as_str(),
                    "ANTHROPIC_API_KEY" | "ANTHROPIC_AUTH_TOKEN"
                ) {
                    env_api_key_ref = Some(target_env);
                }
            }
        }
    }

    if env_base_url.is_some()
        || env_model.is_some()
        || env_api_key_ref.is_some()
        || top_model.is_some()
    {
        let endpoint = env_base_url.unwrap_or_else(|| "https://api.anthropic.com".to_string());
        let model = env_model
            .or_else(|| top_model.map(ToString::to_string))
            .unwrap_or_else(|| "claude-sonnet-4-20250514".to_string());
        let api_key_env = env_api_key_ref.filter(|name| validate_api_key_env_name(name).is_ok());
        *gateway_hint = Some(PersistedGatewayConfig {
            provider_id: "anthropic".to_string(),
            endpoint_url: endpoint,
            default_model: model,
            api_format: GatewayApiFormat::AnthropicMessages,
            api_key_env,
            timeout_ms: None,
            reasoning_effort: None,
            thinking_budget_tokens: None,
        });
    }

    if let Some(servers) = val.get("mcpServers").and_then(Value::as_object) {
        process_mcp_servers(source_label, servers, stdio_mcps, http_mcps, report);
    }
}

fn process_mcp_servers(
    source_label: &str,
    servers: &serde_json::Map<String, Value>,
    stdio_mcps: &mut BTreeMap<String, ExtensionMcpServerV1>,
    http_mcps: &mut BTreeMap<String, McpHttpConfig>,
    report: &mut ClaudeMigrationReport,
) {
    for (name, spec) in servers {
        let Some(obj) = spec.as_object() else {
            continue;
        };
        if let Some(url) = obj
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let mut auth_env: Option<String> = None;
            if let Some(headers) = obj.get("headers").and_then(Value::as_object) {
                for (hk, hv) in headers {
                    let Some(raw_val) = hv.as_str() else {
                        continue;
                    };
                    let val_trim = raw_val.trim();
                    if let Some(env_ref) = extract_env_placeholder(val_trim) {
                        if hk.eq_ignore_ascii_case("authorization")
                            || hk.eq_ignore_ascii_case("x-api-key")
                        {
                            auth_env = Some(env_ref);
                        }
                        continue;
                    }
                    if is_secret_key(&hk.to_ascii_uppercase()) || looks_like_secret_value(val_trim)
                    {
                        let derived = derive_safe_env_var(
                            &format!("CLAUDE_MCP_{name}_TOKEN"),
                            "CLAUDE_MCP_TOKEN",
                        );
                        report.redacted_secrets.push(MigrationRedactedSecret {
                            source: format!("{source_label}:mcpServers.{name}"),
                            key: format!("headers.{hk}"),
                            env_var: derived.clone(),
                            preview: redact_secret_preview(val_trim),
                        });
                        report.manual_actions.push(format!(
                            "Export '{derived}' for MCP HTTP server '{name}' (plaintext header '{hk}' was stripped)."
                        ));
                        auth_env = Some(derived);
                    }
                }
            }
            http_mcps.insert(
                name.clone(),
                McpHttpConfig {
                    name: name.clone(),
                    url: url.to_string(),
                    auth_env,
                    timeout_ms: None,
                    read_only_hint: false,
                },
            );
            continue;
        }

        let Some(command) = obj
            .get("command")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if command.chars().any(|c| SHELL_METACHARS.contains(&c)) {
            report.skipped_unsafe.push(MigrationSkippedItem {
                source: format!("{source_label}:mcpServers.{name}"),
                item: format!("command={command}"),
                reason: "MCP stdio command contains forbidden shell metacharacters".to_string(),
            });
            continue;
        }
        let args: Vec<String> = obj
            .get("args")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default();

        let mut env_keys = Vec::new();
        if let Some(env_map) = obj.get("env").and_then(Value::as_object) {
            for (ek, ev) in env_map {
                let raw_val = ev.as_str().unwrap_or("").trim();
                let key_upper = ek.trim().to_ascii_uppercase();
                if let Some(env_ref) = extract_env_placeholder(raw_val) {
                    env_keys.push(env_ref);
                    continue;
                }
                if !raw_val.is_empty()
                    && (is_secret_key(&key_upper) || looks_like_secret_value(raw_val))
                {
                    let target_env = derive_safe_env_var(&key_upper, "CLAUDE_MCP_ENV");
                    report.redacted_secrets.push(MigrationRedactedSecret {
                        source: format!("{source_label}:mcpServers.{name}"),
                        key: format!("env.{ek}"),
                        env_var: target_env.clone(),
                        preview: redact_secret_preview(raw_val),
                    });
                    report.manual_actions.push(format!(
                        "Export '{target_env}' for MCP stdio server '{name}' (plaintext 'env.{ek}' was stripped)."
                    ));
                    env_keys.push(target_env);
                } else if validate_api_key_env_name(ek.trim()).is_ok() {
                    env_keys.push(ek.trim().to_string());
                }
            }
        }
        env_keys.sort();
        env_keys.dedup();
        stdio_mcps.insert(
            name.clone(),
            ExtensionMcpServerV1 {
                name: name.clone(),
                command: command.to_string(),
                args,
                env_keys,
                read_only_hint: false,
                timeout_ms: None,
            },
        );
    }
}

fn apply_claude_allow_rule(
    source_label: &str,
    raw_rule: &str,
    rules: &mut WorkspacePermissionRules,
    report: &mut ClaudeMigrationReport,
) -> bool {
    let rule = raw_rule.trim();
    if rule.is_empty() {
        return false;
    }
    if rule == "*"
        || rule.eq_ignore_ascii_case("bash")
        || rule.eq_ignore_ascii_case("shell")
        || rule.eq_ignore_ascii_case("bash(*)")
        || rule.eq_ignore_ascii_case("bash(**)")
        || rule.eq_ignore_ascii_case("bash(:*)")
        || rule.eq_ignore_ascii_case("bash(*:*)")
        || rule.eq_ignore_ascii_case("shell(*)")
    {
        report.skipped_unsafe.push(MigrationSkippedItem {
            source: source_label.to_string(),
            item: rule.to_string(),
            reason: "unbounded wildcard shell allow rule is forbidden".to_string(),
        });
        return false;
    }

    match rule {
        "Read" => {
            rules.allow_tools.push("read_file".to_string());
            return true;
        }
        "Grep" => {
            rules.allow_tools.push("search_text".to_string());
            return true;
        }
        "Glob" => {
            rules.allow_tools.push("glob_files".to_string());
            return true;
        }
        _ => {}
    }

    if let Some(inner) = strip_rule_call(rule, "Bash") {
        let cleaned = strip_claude_wildcard_suffix(inner);
        if let Some(reason) = unsafe_command_prefix_reason(&cleaned) {
            report.skipped_unsafe.push(MigrationSkippedItem {
                source: source_label.to_string(),
                item: rule.to_string(),
                reason,
            });
            return false;
        }
        rules.allow_command_prefixes.push(cleaned);
        return true;
    }

    if let Some(glob) = strip_rule_call(rule, "Edit").or_else(|| strip_rule_call(rule, "Write")) {
        let trimmed = glob.trim();
        if is_unsafe_write_glob(trimmed) {
            report.skipped_unsafe.push(MigrationSkippedItem {
                source: source_label.to_string(),
                item: rule.to_string(),
                reason: "overly broad, traversal, or protected-path write glob is forbidden"
                    .to_string(),
            });
            return false;
        }
        rules.allow_write_globs.push(trimmed.to_string());
        return true;
    }

    report.manual_actions.push(format!(
        "Review Claude permission allow rule '{rule}' from {source_label} (not auto-mapped)."
    ));
    false
}

fn apply_claude_deny_rule(raw_rule: &str, rules: &mut WorkspacePermissionRules) -> bool {
    let rule = raw_rule.trim();
    if rule.is_empty() {
        return false;
    }
    match rule {
        "Read" => {
            rules.deny_tools.push("read_file".to_string());
            return true;
        }
        "Grep" => {
            rules.deny_tools.push("search_text".to_string());
            return true;
        }
        "Glob" => {
            rules.deny_tools.push("glob_files".to_string());
            return true;
        }
        _ => {}
    }
    if let Some(inner) = strip_rule_call(rule, "Bash") {
        let cleaned = strip_claude_wildcard_suffix(inner);
        if !cleaned.is_empty() {
            rules.deny_command_prefixes.push(cleaned);
            return true;
        }
    }
    if let Some(glob) = strip_rule_call(rule, "Edit")
        .or_else(|| strip_rule_call(rule, "Write"))
        .or_else(|| strip_rule_call(rule, "Read"))
    {
        let trimmed = glob.trim();
        if !trimmed.is_empty() {
            rules.deny_write_globs.push(trimmed.to_string());
            return true;
        }
    }
    false
}

fn strip_rule_call<'a>(rule: &'a str, tool: &str) -> Option<&'a str> {
    let rest = rule.strip_prefix(tool)?;
    let inner = rest.strip_prefix('(')?.strip_suffix(')')?;
    Some(inner)
}

fn strip_claude_wildcard_suffix(inner: &str) -> String {
    let mut s = inner.trim();
    if let Some(prefix) = s.strip_suffix(":*") {
        s = prefix.trim();
    } else if let Some(prefix) = s.strip_suffix(" *") {
        s = prefix.trim();
    }
    s.to_string()
}

fn unsafe_command_prefix_reason(prefix: &str) -> Option<String> {
    if prefix.is_empty() || prefix == "*" || prefix == "**" {
        return Some("unbounded wildcard command prefix is forbidden".to_string());
    }
    if prefix.contains(['|', '&', ';', '>', '<', '`', '\n', '\r']) || prefix.contains("$(") {
        return Some(
            "shell chaining/redirection metacharacters are forbidden in allow rules".to_string(),
        );
    }
    let lower = prefix.to_ascii_lowercase();
    for danger in DANGEROUS_COMMAND_PREFIXES {
        if lower == *danger || lower.starts_with(&format!("{danger} ")) {
            return Some(format!(
                "dangerous command prefix '{danger}' cannot be auto-approved"
            ));
        }
    }
    if prefix.contains('*') {
        return Some("wildcard characters inside allowed command prefix are refused".to_string());
    }
    None
}

fn is_unsafe_write_glob(glob: &str) -> bool {
    let lower = glob.to_ascii_lowercase().replace('\\', "/");
    if lower.is_empty()
        || matches!(
            lower.as_str(),
            "*" | "**" | "**/*" | "/*" | "." | "./" | "./**"
        )
        || lower.starts_with('/')
        || lower.contains("..")
    {
        return true;
    }
    let stripped = lower.trim_start_matches("./");
    stripped.starts_with(".git")
        || stripped.starts_with(".soma")
        || stripped.starts_with(".env")
        || stripped.contains("/.env")
}

fn migrate_commands(
    source_dir: &Path,
    canon_source: &Path,
    target_workspace: &Path,
    apply: bool,
    report: &mut ClaudeMigrationReport,
) -> Result<(), SomaError> {
    let cmd_dir = source_dir.join(".claude").join("commands");
    if !cmd_dir.is_dir() || is_symlink(&cmd_dir) {
        return Ok(());
    }
    let mut entries: Vec<PathBuf> = fs::read_dir(&cmd_dir)
        .map_err(|err| SomaError::Io(err.to_string()))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("md"))
        .collect();
    entries.sort();

    for path in entries {
        if is_symlink(&path) {
            report.skipped_unsafe.push(MigrationSkippedItem {
                source: path.display().to_string(),
                item: "symlink command".to_string(),
                reason: "symlinks are skipped during migration to prevent traversal".to_string(),
            });
            continue;
        }
        let Ok(canon) = fs::canonicalize(&path) else {
            continue;
        };
        if !canon.starts_with(canon_source) {
            report.skipped_unsafe.push(MigrationSkippedItem {
                source: path.display().to_string(),
                item: "escaping command".to_string(),
                reason: "command file resolves outside source directory".to_string(),
            });
            continue;
        }
        let Some(file_name) = path.file_name() else {
            continue;
        };
        let dest = target_workspace
            .join(".soma")
            .join("commands")
            .join(file_name);
        if apply {
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent).map_err(|err| SomaError::Io(err.to_string()))?;
            }
            fs::copy(&canon, &dest).map_err(|err| SomaError::Io(err.to_string()))?;
        }
        report.imported.push(MigrationItem {
            kind: "command".to_string(),
            source: path.display().to_string(),
            destination: dest.display().to_string(),
            summary: "slash command migrated".to_string(),
        });
    }
    Ok(())
}

fn migrate_skills(
    source_dir: &Path,
    canon_source: &Path,
    target_workspace: &Path,
    apply: bool,
    report: &mut ClaudeMigrationReport,
) -> Result<(), SomaError> {
    let skills_src = source_dir.join(".claude").join("skills");
    if !skills_src.is_dir() || is_symlink(&skills_src) {
        return Ok(());
    }
    let mut skill_dirs = Vec::new();
    collect_skill_packages(
        &skills_src,
        &skills_src,
        canon_source,
        0,
        &mut skill_dirs,
        report,
    );
    skill_dirs.sort();

    let dest_root = target_workspace.join(".soma").join("skills");
    for (pkg_name, pkg_src) in &skill_dirs {
        let dest_dir = dest_root.join(pkg_name);
        if apply {
            copy_dir_no_symlinks(pkg_src, &dest_dir, canon_source)?;
        }
        report.imported.push(MigrationItem {
            kind: "skill".to_string(),
            source: pkg_src.display().to_string(),
            destination: dest_dir.display().to_string(),
            summary: format!("skill package '{pkg_name}' migrated"),
        });
    }

    let lint_target = if apply && dest_root.is_dir() {
        &dest_root
    } else {
        &skills_src
    };
    let lint = lint_skills_directory(lint_target);
    if lint.warning_count() > 0 || lint.error_count() > 0 {
        report.manual_actions.push(format!(
            "Skills lint reported {} error(s) and {} warning(s) — trim oversized SKILL.md bodies to reduce HarnessTax.",
            lint.error_count(),
            lint.warning_count()
        ));
    }
    report.skills_lint = Some(lint);
    Ok(())
}

fn collect_skill_packages(
    root: &Path,
    dir: &Path,
    canon_source: &Path,
    depth: usize,
    out: &mut Vec<(String, PathBuf)>,
    report: &mut ClaudeMigrationReport,
) {
    if depth > 4 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();

    for path in paths {
        if is_symlink(&path) {
            report.skipped_unsafe.push(MigrationSkippedItem {
                source: path.display().to_string(),
                item: "symlink skill path".to_string(),
                reason: "symlinks are skipped during migration to prevent traversal".to_string(),
            });
            continue;
        }
        if !path.is_dir() {
            continue;
        }
        let Ok(canon) = fs::canonicalize(&path) else {
            continue;
        };
        if !canon.starts_with(canon_source) {
            report.skipped_unsafe.push(MigrationSkippedItem {
                source: path.display().to_string(),
                item: "escaping skill dir".to_string(),
                reason: "skill directory resolves outside source directory".to_string(),
            });
            continue;
        }
        let skill_md = path.join("SKILL.md");
        if skill_md.is_file() && !is_symlink(&skill_md) {
            let rel = path.strip_prefix(root).unwrap_or(&path);
            let pkg_name = rel
                .components()
                .filter_map(|c| match c {
                    Component::Normal(n) => Some(n.to_string_lossy().to_string()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("-");
            if !pkg_name.is_empty() {
                out.push((pkg_name, path));
            }
        } else {
            collect_skill_packages(root, &path, canon_source, depth + 1, out, report);
        }
    }
}

fn copy_dir_no_symlinks(src: &Path, dst: &Path, canon_source: &Path) -> Result<(), SomaError> {
    fs::create_dir_all(dst).map_err(|err| SomaError::Io(err.to_string()))?;
    for entry in fs::read_dir(src).map_err(|err| SomaError::Io(err.to_string()))? {
        let entry = entry.map_err(|err| SomaError::Io(err.to_string()))?;
        let path = entry.path();
        if is_symlink(&path) {
            continue;
        }
        let Ok(canon) = fs::canonicalize(&path) else {
            continue;
        };
        if !canon.starts_with(canon_source) {
            continue;
        }
        let target = dst.join(entry.file_name());
        if path.is_dir() {
            copy_dir_no_symlinks(&path, &target, canon_source)?;
        } else if path.is_file() {
            fs::copy(&canon, &target).map_err(|err| SomaError::Io(err.to_string()))?;
        }
    }
    Ok(())
}

fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
}

fn extract_env_placeholder(value: &str) -> Option<String> {
    let trimmed = value.trim();
    let candidate = if let Some(rest) = trimmed
        .strip_prefix("Bearer ")
        .or_else(|| trimmed.strip_prefix("bearer "))
    {
        rest.trim()
    } else {
        trimmed
    };
    let inner = candidate.strip_prefix("${")?.strip_suffix('}')?.trim();
    if validate_api_key_env_name(inner).is_ok() {
        Some(inner.to_string())
    } else {
        None
    }
}

fn is_secret_key(key_upper: &str) -> bool {
    SECRET_KEY_FRAGMENTS.iter().any(|f| key_upper.contains(f))
}

fn looks_like_secret_value(val: &str) -> bool {
    let lower = val.trim().to_ascii_lowercase();
    if SECRET_VALUE_PREFIXES.iter().any(|p| lower.starts_with(p)) {
        return true;
    }
    val.len() >= 32 && !val.contains(' ') && !val.contains('/') && !val.contains('.')
}

fn redact_secret_preview(val: &str) -> String {
    let trimmed = val.trim();
    if trimmed.len() <= 8 {
        "[REDACTED]".to_string()
    } else {
        let prefix: String = trimmed.chars().take(4).collect();
        format!("{prefix}...[REDACTED]")
    }
}

fn derive_safe_env_var(raw: &str, fallback: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_uppercase());
        } else if !out.ends_with('_') && !out.is_empty() {
            out.push('_');
        }
    }
    let cleaned = out.trim_matches('_').to_string();
    if !cleaned.is_empty() && validate_api_key_env_name(&cleaned).is_ok() {
        cleaned
    } else {
        fallback.to_string()
    }
}

fn load_existing_permissions(target_workspace: &Path) -> WorkspacePermissionRules {
    let path = target_workspace.join(".soma").join("permissions.json");
    fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<WorkspacePermissionRules>(&raw).ok())
        .unwrap_or_default()
}

fn load_existing_workspace_config(target_workspace: &Path) -> Result<SomaConfigV1, SomaError> {
    let ws_cfg_path = target_workspace.join(".soma").join("config.json");
    if !ws_cfg_path.is_file() {
        return Ok(SomaConfigV1::default());
    }
    let resolved = load_effective_config_with_env(Some(target_workspace), None, |_| None)?;
    Ok(resolved.config)
}

fn dedup_sort_permissions(rules: &mut WorkspacePermissionRules) {
    for list in [
        &mut rules.allow_tools,
        &mut rules.deny_tools,
        &mut rules.allow_command_prefixes,
        &mut rules.deny_command_prefixes,
        &mut rules.allow_write_globs,
        &mut rules.deny_write_globs,
    ] {
        let set: BTreeSet<String> = list
            .drain(..)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        list.extend(set);
    }
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<(), SomaError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| SomaError::Io(err.to_string()))?;
    }
    let mut payload = serde_json::to_string_pretty(value)
        .map_err(|err| SomaError::Serialization(err.to_string()))?;
    payload.push('\n');
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("out.json");
    let tmp = parent.join(format!(".{file_name}.tmp.{}", Uuid::new_v4()));
    fs::write(&tmp, payload.as_bytes()).map_err(|err| SomaError::Io(err.to_string()))?;
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(SomaError::Io(err.to_string()));
    }
    Ok(())
}
