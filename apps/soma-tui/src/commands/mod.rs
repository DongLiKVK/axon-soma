mod harness;
pub mod pool_v022;
mod session;
mod tools;
mod workspace;

use crate::runner::now_ms;
use crate::{
    AppState, BridgeHttpClient, FeedKind, MAX_AT_REF_BYTES, MAX_AT_REFS_PER_TURN, SlashCommand,
    parse_at_file_refs, truncate_utf8_bytes,
};
use soma_core::{InvokeToolRequest, PermissionMode};

pub(crate) async fn refresh_workspace_files_cache(client: &BridgeHttpClient, state: &mut AppState) {
    let session_id = state
        .active_session
        .as_ref()
        .map(|s| s.session_id.clone())
        .unwrap_or_else(|| "default".to_string());
    if let Ok(res) = client
        .invoke_tool(
            &session_id,
            &InvokeToolRequest {
                tool_name: "list_files".to_string(),
                arguments: serde_json::json!({}),
                timestamp_ms: now_ms(),
            },
        )
        .await
        && let Some(r) = res.result
        && r.ok
        && let Some(preview) = r.output.get("preview").and_then(serde_json::Value::as_str)
    {
        let files: Vec<String> = preview
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && *l != "(empty)")
            .map(ToString::to_string)
            .collect();
        state.workspace_files_cache = Some(files);
    }
}

pub(crate) async fn expand_at_file_refs(
    client: &BridgeHttpClient,
    state: &mut AppState,
    session_id: &str,
    content: &str,
) -> String {
    let refs = parse_at_file_refs(content);
    if refs.is_empty() {
        return content.to_string();
    }

    let mut sections = Vec::new();
    for file_ref in refs.iter().take(MAX_AT_REFS_PER_TURN) {
        let mut args = serde_json::json!({ "path": file_ref.path });
        if let Some(s) = file_ref.start_line {
            args["start_line"] = serde_json::json!(s);
        }
        if let Some(e) = file_ref.end_line {
            args["end_line"] = serde_json::json!(e);
        }
        match client
            .invoke_tool(
                session_id,
                &InvokeToolRequest {
                    tool_name: "read_file".to_string(),
                    arguments: args,
                    timestamp_ms: now_ms(),
                },
            )
            .await
        {
            Ok(res) if res.result.as_ref().is_some_and(|r| r.ok) => {
                let raw = res
                    .result
                    .as_ref()
                    .and_then(|r| r.output.get("preview"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let (snippet, truncated) = truncate_utf8_bytes(raw, MAX_AT_REF_BYTES);
                let note = if truncated {
                    " [truncated at 4 KiB]"
                } else {
                    ""
                };
                sections.push(format!("[ref {}{note}]\n{snippet}", file_ref.raw));
            }
            Ok(res) => {
                let err = res
                    .result
                    .and_then(|r| r.error)
                    .unwrap_or_else(|| "read_file failed".to_string());
                state.push_feed(FeedKind::Error, format!("REF {}", file_ref.raw), err);
            }
            Err(err) => {
                state.push_feed(
                    FeedKind::Error,
                    format!("REF {}", file_ref.raw),
                    err.to_string(),
                );
            }
        }
    }
    if refs.len() > MAX_AT_REFS_PER_TURN {
        let skipped = refs.len() - MAX_AT_REFS_PER_TURN;
        state.push_feed(
            FeedKind::System,
            "REF LIMIT",
            format!("Expanded first {MAX_AT_REFS_PER_TURN} @file refs ({skipped} skipped)."),
        );
    }

    if sections.is_empty() {
        content.to_string()
    } else {
        format!("{content}\n\n{}", sections.join("\n\n"))
    }
}

pub(crate) async fn execute_command(
    client: &BridgeHttpClient,
    state: &mut AppState,
    cmd: SlashCommand,
) -> bool {
    let session_id = state
        .active_session
        .as_ref()
        .map(|s| s.session_id.clone())
        .unwrap_or_else(|| "default".to_string());

    match cmd {
        cmd @ (SlashCommand::Quit
        | SlashCommand::Help
        | SlashCommand::Setup
        | SlashCommand::Keys
        | SlashCommand::Doctor
        | SlashCommand::ExtensionsList
        | SlashCommand::ExtensionToggle { .. }
        | SlashCommand::ExtensionRestart(_)
        | SlashCommand::WriteMemory { .. }
        | SlashCommand::RecallMemory(_)
        | SlashCommand::Skills
        | SlashCommand::Rules
        | SlashCommand::ModelTier(_)
        | SlashCommand::PlanApprove
        | SlashCommand::PlanReject(_)
        | SlashCommand::Reflect
        | SlashCommand::ReflectPromote(_)
        | SlashCommand::ReflectRollback(_)
        | SlashCommand::BgList
        | SlashCommand::BgStop(_)) => {
            harness::execute(client, state, &session_id, cmd).await;
            false
        }
        cmd @ (SlashCommand::RunCommand(_)
        | SlashCommand::ToolsList
        | SlashCommand::ListFiles(_)
        | SlashCommand::ReadFile(_)
        | SlashCommand::SearchText(_)
        | SlashCommand::Approve(_)
        | SlashCommand::Reject(_)) => {
            tools::execute(client, state, &session_id, cmd).await;
            false
        }
        cmd @ (SlashCommand::AddNote { .. }
        | SlashCommand::ListNotes
        | SlashCommand::ClearNotes
        | SlashCommand::FeedNotes(_)
        | SlashCommand::WorkspaceDiff
        | SlashCommand::ApplyWorktree { .. }
        | SlashCommand::Commit { .. }
        | SlashCommand::PrDraft(_)
        | SlashCommand::Dispatch(_)
        | SlashCommand::EngineRefresh
        | SlashCommand::JobsRefresh
        | SlashCommand::SwarmRefresh
        | SlashCommand::Slots
        | SlashCommand::Race) => {
            workspace::execute(client, state, &session_id, cmd).await;
            false
        }
        other => session::execute(client, state, &session_id, other).await,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PermCommand {
    Show,
    Set(PermissionMode),
    Invalid(String),
}

pub(crate) fn parse_perm_command(input: &str) -> Option<PermCommand> {
    let trimmed = input.trim();
    if !trimmed.starts_with('/') {
        return None;
    }
    let (cmd, rest) = match trimmed.split_once(char::is_whitespace) {
        Some((c, r)) => (c, r.trim()),
        None => (trimmed, ""),
    };
    if cmd != "/perm" {
        return None;
    }
    if rest.is_empty() {
        return Some(PermCommand::Show);
    }
    match PermissionMode::parse_str(rest) {
        Some(mode) => Some(PermCommand::Set(mode)),
        None => Some(PermCommand::Invalid(rest.to_string())),
    }
}

pub(crate) async fn execute_perm_command(
    client: &BridgeHttpClient,
    state: &mut AppState,
    cmd: PermCommand,
) {
    let session_id = state
        .active_session
        .as_ref()
        .map(|s| s.session_id.clone())
        .unwrap_or_else(|| "default".to_string());

    match cmd {
        PermCommand::Show => {
            let current = state
                .active_session
                .as_ref()
                .map(|s| s.permission_mode.as_str())
                .unwrap_or("unknown");
            state.push_feed(
                FeedKind::System,
                "PERMISSION MODE",
                format!(
                    "Current: {current} | Usage: /perm <plan|safe|auto_edit|full_auto|ask_all>"
                ),
            );
        }
        PermCommand::Set(mode) => match client.set_permission_mode(&session_id, mode).await {
            Ok(sum) => {
                let label = sum.permission_mode.as_str();
                state.active_session = Some(sum);
                state.status_line = format!("Permission -> {label}");
                state.push_feed(
                    FeedKind::System,
                    "PERMISSION MODE",
                    format!("Switched {session_id} to {label}"),
                );
            }
            Err(err) => state.push_feed(FeedKind::Error, "PERM ERROR", err.to_string()),
        },
        PermCommand::Invalid(raw) => {
            state.push_feed(
                FeedKind::Error,
                "PERM ERROR",
                format!(
                    "Unknown permission mode '{raw}'. Usage: /perm <plan|safe|auto_edit|full_auto|ask_all>"
                ),
            );
        }
    }
}

pub(crate) async fn try_execute_ext_slash(
    client: &BridgeHttpClient,
    state: &mut AppState,
    raw: &str,
) -> bool {
    if let Some(perm_cmd) = parse_perm_command(raw) {
        execute_perm_command(client, state, perm_cmd).await;
        return true;
    }
    if let Some(v022_cmd) = pool_v022::parse_pool_v022_command(raw) {
        let port = state.engine_status.as_ref().map(|s| s.port);
        let cfg = pool_v022::PoolV022Config::from_env_or_port(port);
        pool_v022::execute_pool_v022_command(state, &cfg, v022_cmd).await;
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_perm_slash_command_variants() {
        assert_eq!(parse_perm_command("/perm"), Some(PermCommand::Show));
        assert_eq!(parse_perm_command("  /perm  "), Some(PermCommand::Show));
        assert_eq!(
            parse_perm_command("/perm plan"),
            Some(PermCommand::Set(PermissionMode::PlanOnly))
        );
        assert_eq!(
            parse_perm_command("/perm safe"),
            Some(PermCommand::Set(PermissionMode::SafeAuto))
        );
        assert_eq!(
            parse_perm_command("/perm auto_edit"),
            Some(PermCommand::Set(PermissionMode::AutoEdit))
        );
        assert_eq!(
            parse_perm_command("/perm ask_all"),
            Some(PermCommand::Set(PermissionMode::AskAll))
        );
        assert_eq!(
            parse_perm_command("/perm invalid_mode"),
            Some(PermCommand::Invalid("invalid_mode".to_string()))
        );
        assert_eq!(parse_perm_command("/help"), None);
        assert_eq!(parse_perm_command("plain text"), None);
    }
}
