//! Aggregated engine overview, redacted diagnostics snapshot, and unified slash command catalog.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::time::timeout;

use crate::{SessionBridge, redact_diagnostics_text, redact_endpoint_url};

/// Calm standalone label shown when the optional `:4771` Axon compute pool is not running.
pub const STANDALONE_POOL_LABEL: &str = "独立单机模式（可选接入 Axon 算力池）";

const ENGINE_PROBE_TIMEOUT_MS: u64 = 1_200;

/// Calm HTTP-200 overview returned by `GET /v1/engine/overview`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EngineOverviewResponse {
    pub available: bool,
    pub mode: String,
    pub label: String,
    pub engine_configured: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jobs: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swarm: Option<serde_json::Value>,
    #[serde(default)]
    pub require_axon_engine_for_subagents: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missions: Vec<crate::AxonMissionSnapshot>,
}

/// Redacted core diagnostics snapshot returned by `GET /v1/diagnostics`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CoreDiagnosticsSnapshot {
    pub os: String,
    pub arch: String,
    pub engine: serde_json::Value,
    pub gateway: serde_json::Value,
    pub config: serde_json::Value,
    pub active_sessions: usize,
    pub extensions: serde_json::Value,
}

/// Unified slash command entry exposed by `GET /v1/commands/catalog`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlashCommandCatalogItem {
    pub cmd: String,
    #[serde(default)]
    pub args: String,
    pub desc: String,
    pub has_args: bool,
    pub source: String,
}

const BUILTIN_SLASH_COMMANDS: &[(&str, &str, &str, bool)] = &[
    ("/help", "", "查看所有可用斜杠命令", false),
    ("/new", "<session_id>", "创建并切换到新会话", true),
    (
        "/mode",
        "<studio|geek_tui|native_tui>",
        "切换界面视图模式",
        true,
    ),
    ("/live", "<prompt>", "强制走已连接网关发送实时对话", true),
    ("/gateway", "", "查看当前模型网关状态", false),
    ("/tools", "", "列出当前工作区可用工具", false),
    ("/ls", "[path]", "浏览工作区目录文件", true),
    ("/read", "<path>", "读取指定文件内容", true),
    ("/grep", "<query>", "在工作区搜索文本", true),
    ("/approve", "[id]", "批准当前或指定的待审批操作", false),
    ("/reject", "[id]", "拒绝当前或指定的待审批操作", false),
    (
        "/dispatch",
        "<prompt>",
        "向本机算力池 (:4771) 派发任务",
        true,
    ),
    ("/engine", "", "刷新本地算力池状态", false),
    ("/slots", "", "查看算力池健康槽位画像", false),
    ("/race", "", "查看最新 Best-of-N 竞速报告", false),
    ("/ext", "", "查看已安装扩展与 MCP 状态", false),
    ("/mem", "<topic> <content>", "写入持久化长期记忆", true),
    ("/recall", "<query>", "按关键词召回相关记忆", true),
    ("/audit", "", "导出 SHA-256 账单审计报告", false),
    ("/tui", "", "热切换到原生 ratatui 终端窗口", false),
];

/// Returns the canonical built-in slash command definitions.
#[must_use]
pub fn builtin_slash_commands() -> Vec<SlashCommandCatalogItem> {
    BUILTIN_SLASH_COMMANDS
        .iter()
        .map(|(cmd, args, desc, has_args)| SlashCommandCatalogItem {
            cmd: (*cmd).to_string(),
            args: (*args).to_string(),
            desc: (*desc).to_string(),
            has_args: *has_args,
            source: "builtin".to_string(),
        })
        .collect()
}

impl SessionBridge {
    /// Collects a calm, never-failing overview of the optional Axon compute pool.
    pub async fn engine_overview(&self) -> EngineOverviewResponse {
        let require_axon = self.require_axon_engine_for_subagents();
        let missions = self.list_tracked_missions();
        let standalone = |engine_configured: bool| EngineOverviewResponse {
            available: false,
            mode: "standalone".to_string(),
            label: STANDALONE_POOL_LABEL.to_string(),
            engine_configured,
            status: None,
            jobs: None,
            swarm: None,
            require_axon_engine_for_subagents: require_axon,
            missions: missions.clone(),
        };
        if !self.has_engine() {
            return standalone(false);
        }
        let status_res = timeout(
            Duration::from_millis(ENGINE_PROBE_TIMEOUT_MS),
            self.engine_status(),
        )
        .await;
        let Ok(Ok(status)) = status_res else {
            return standalone(true);
        };
        let jobs = timeout(
            Duration::from_millis(ENGINE_PROBE_TIMEOUT_MS),
            self.engine_jobs(),
        )
        .await
        .ok()
        .and_then(Result::ok);
        let swarm = timeout(
            Duration::from_millis(ENGINE_PROBE_TIMEOUT_MS),
            self.swarm_projection(),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .and_then(|s| serde_json::to_value(s).ok());
        EngineOverviewResponse {
            available: status.ok,
            mode: if status.ok {
                "pool_connected".to_string()
            } else {
                "standalone".to_string()
            },
            label: if status.ok {
                format!("Axon 算力池在线 · {} 空闲", status.free_readonly_idle)
            } else {
                STANDALONE_POOL_LABEL.to_string()
            },
            engine_configured: true,
            status: serde_json::to_value(status).ok(),
            jobs,
            swarm,
            require_axon_engine_for_subagents: require_axon,
            missions,
        }
    }

    /// Collects a redacted core diagnostics snapshot safe to display or share.
    pub async fn diagnostics_snapshot(&self) -> CoreDiagnosticsSnapshot {
        let engine_ov = self.engine_overview().await;
        let gw = self.gateway_status();
        let cfg = self.config_view();
        let ext_ov = self.extensions_overview();
        let session_count = self.active_session_count();

        let ext_summary: Vec<serde_json::Value> = ext_ov
            .extensions
            .iter()
            .map(|e| {
                serde_json::json!({
                    "id": e.id,
                    "version": e.version,
                    "enabled": e.enabled,
                    "health": e.health,
                })
            })
            .collect();
        let gw_redacted = serde_json::json!({
            "configured": gw.configured,
            "provider_id": gw.provider_id,
            "api_format": gw.api_format,
            "default_model": gw.default_model,
            "endpoint": gw.endpoint_url.as_deref().map(redact_endpoint_url),
            "has_auth": gw.has_auth,
        });
        let loaded_files_redacted: Vec<String> = cfg
            .source_report
            .loaded_files
            .iter()
            .map(|f| redact_diagnostics_text(f))
            .collect();
        let cfg_redacted = serde_json::json!({
            "sandbox_profile": cfg.config.sandbox_profile,
            "sandbox_probe": {
                "requested": cfg.sandbox_probe.requested,
                "active": cfg.sandbox_probe.active,
                "backend": cfg.sandbox_probe.backend,
                "degraded_reason": cfg.sandbox_probe.degraded_reason.as_deref().map(redact_diagnostics_text),
            },
            "source_report": {
                "loaded_files": loaded_files_redacted,
                "env_overrides_applied": cfg.source_report.env_overrides_applied,
                "auto_detected_provider": cfg.source_report.auto_detected_provider,
                "has_resolved_auth": cfg.source_report.has_resolved_auth,
            },
        });
        let raw_engine = serde_json::json!({
            "mode": engine_ov.mode,
            "available": engine_ov.available,
            "configured": engine_ov.engine_configured,
        });
        let sanitize_value = |val: serde_json::Value| -> serde_json::Value {
            let s = serde_json::to_string(&val).unwrap_or_else(|_| "{}".to_string());
            let clean = redact_diagnostics_text(&s);
            serde_json::from_str(&clean).unwrap_or(val)
        };
        CoreDiagnosticsSnapshot {
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            engine: sanitize_value(raw_engine),
            gateway: sanitize_value(gw_redacted),
            config: sanitize_value(cfg_redacted),
            active_sessions: session_count,
            extensions: sanitize_value(serde_json::Value::Array(ext_summary)),
        }
    }

    /// Lists unified built-in and discovered custom slash commands.
    #[must_use]
    pub fn commands_catalog(&self) -> Vec<SlashCommandCatalogItem> {
        let mut items = builtin_slash_commands();
        for custom in self.list_commands() {
            let cmd = if custom.name.starts_with('/') {
                custom.name.clone()
            } else {
                format!("/{}", custom.name)
            };
            let has_args = custom.template.contains("$ARGUMENTS");
            items.push(SlashCommandCatalogItem {
                cmd,
                args: if has_args {
                    "<args>".to_string()
                } else {
                    String::new()
                },
                desc: if custom.description.trim().is_empty() {
                    format!("自定义命令 ({})", custom.scope)
                } else {
                    custom.description
                },
                has_args,
                source: custom.scope,
            });
        }
        items
    }
}
