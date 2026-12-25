use std::collections::BTreeSet;

use soma_core::{
    AxonEngineStatus, ExtensionHealth, ExtensionsOverview, GatewayStatusView, McpRuntimeStatus,
    ToolsOverview,
};

/// Maximum `@file` references expanded for a single turn.
pub const MAX_AT_REFS_PER_TURN: usize = 3;

/// Maximum UTF-8 bytes included per expanded `@file` reference (4 KiB).
pub const MAX_AT_REF_BYTES: usize = 4 * 1024;

/// Parsed `@path` or `@path#L12-24` file reference extracted from user input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtFileRef {
    pub raw: String,
    pub path: String,
    pub start_line: Option<usize>,
    pub end_line: Option<usize>,
}

/// Extracts `@path` and `@path#L<start>[-L?<end>]` tokens from free-form prompt text.
///
/// Tokens embedded inside words (such as email addresses) or invalid ranges are ignored.
#[must_use]
pub fn parse_at_file_refs(input: &str) -> Vec<AtFileRef> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for raw_tok in input.split_whitespace() {
        let Some(after_at) = raw_tok.strip_prefix('@') else {
            continue;
        };
        let cleaned = after_at.trim_end_matches([',', ';', ')', ']', '}', ':']);
        if cleaned.is_empty() {
            continue;
        }
        let (path, start_line, end_line) = match cleaned.split_once('#') {
            Some((p, frag)) => {
                let Some((s, e)) = parse_line_range(frag) else {
                    continue;
                };
                (p, Some(s), Some(e))
            }
            None => (cleaned, None, None),
        };
        if path.is_empty() {
            continue;
        }
        let raw = format!("@{cleaned}");
        if seen.insert(raw.clone()) {
            out.push(AtFileRef {
                raw,
                path: path.to_string(),
                start_line,
                end_line,
            });
        }
    }
    out
}

fn parse_line_range(frag: &str) -> Option<(usize, usize)> {
    let body = frag.strip_prefix('L').or_else(|| frag.strip_prefix('l'))?;
    if let Some((a, b)) = body.split_once('-') {
        let b_clean = b
            .strip_prefix('L')
            .or_else(|| b.strip_prefix('l'))
            .unwrap_or(b);
        let start = a.parse::<usize>().ok()?;
        let end = b_clean.parse::<usize>().ok()?;
        if start == 0 || end < start {
            return None;
        }
        Some((start, end))
    } else {
        let line = body.parse::<usize>().ok()?;
        if line == 0 {
            return None;
        }
        Some((line, line))
    }
}

/// If `input` ends with an `@<fragment>` token (at start or after whitespace), returns `(at_byte_idx, fragment)`.
#[must_use]
pub fn extract_trailing_at_fragment(input: &str) -> Option<(usize, &str)> {
    let last_ws_end = input
        .char_indices()
        .rev()
        .find(|(_, ch)| ch.is_whitespace())
        .map_or(0, |(idx, ch)| idx + ch.len_utf8());
    let tail = &input[last_ws_end..];
    let frag = tail.strip_prefix('@')?;
    Some((last_ws_end, frag))
}

/// Filters workspace file paths for `@` Tab completion (prefix matches first, then substring).
#[must_use]
pub fn filter_workspace_completions(files: &[String], fragment: &str) -> Vec<String> {
    let q = fragment.trim().replace('\\', "/").to_ascii_lowercase();
    let mut prefix_matches = Vec::new();
    let mut sub_matches = Vec::new();
    let mut seen = BTreeSet::new();

    for raw in files {
        let norm = raw.replace('\\', "/");
        if norm.is_empty() || !seen.insert(norm.clone()) {
            continue;
        }
        let lower = norm.to_ascii_lowercase();
        if q.is_empty() || lower.starts_with(&q) {
            prefix_matches.push(norm);
        } else if lower.contains(&q) {
            sub_matches.push(norm);
        }
    }

    prefix_matches.sort();
    sub_matches.sort();
    prefix_matches.extend(sub_matches);
    prefix_matches
}

/// Truncates `s` to at most `max_bytes` on a valid UTF-8 character boundary.
#[must_use]
pub fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> (String, bool) {
    if s.len() <= max_bytes {
        return (s.to_string(), false);
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    (s[..end].to_string(), true)
}

/// Formats a compact one-screen `/doctor` health report from live bridge probes.
#[must_use]
pub fn format_doctor_report(
    health: Result<&serde_json::Value, &str>,
    engine: Result<&AxonEngineStatus, &str>,
    gateway: Result<&GatewayStatusView, &str>,
    tools: Result<&ToolsOverview, &str>,
    extensions: Result<&ExtensionsOverview, &str>,
) -> String {
    let mut lines = Vec::new();

    match health {
        Ok(h) => {
            let ok = h.get("ok").and_then(serde_json::Value::as_bool) == Some(true);
            let ver = h
                .get("version")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("?");
            let proto = h
                .get("protocol_version")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("?");
            let sess = h
                .get("active_sessions")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            lines.push(format!(
                "Bridge:   {} | v{ver} | proto {proto} | active_sessions={sess}",
                if ok { "OK" } else { "DEGRADED" }
            ));
        }
        Err(err) => lines.push(format!("Bridge:   ERR ({err})")),
    }

    match engine {
        Ok(st) => {
            let state = if st.ok { "ONLINE" } else { "DEGRADED" };
            lines.push(format!(
                "Engine:   {state} | :{} pid={} | run={} queued={} | free wr/ro={}/{}",
                st.port,
                st.pid,
                st.running_jobs,
                st.queued_jobs,
                st.free_writer_idle,
                st.free_readonly_idle
            ));
        }
        Err(err) => lines.push(format!("Engine:   OFFLINE ({err})")),
    }

    match gateway {
        Ok(gw) if gw.configured => {
            let fmt = gw
                .api_format
                .map_or_else(|| "unknown".to_string(), |f| format!("{f:?}"));
            lines.push(format!(
                "Gateway:  LIVE | {fmt} | {} | model={} | auth={}",
                gw.provider_id.as_deref().unwrap_or("-"),
                gw.default_model.as_deref().unwrap_or("-"),
                if gw.has_auth { "yes" } else { "none" }
            ));
        }
        Ok(_) => lines.push("Gateway:  DRY-RUN (unconfigured)".to_string()),
        Err(err) => lines.push(format!("Gateway:  ERR ({err})")),
    }

    match tools {
        Ok(ov) => {
            let mcp_count = ov
                .tools
                .iter()
                .filter(|t| t.name.starts_with("ext."))
                .count();
            let builtin_count = ov.tools.len().saturating_sub(mcp_count);
            lines.push(format!(
                "Sandbox:  {} | tools={} (builtin={builtin_count}, mcp={mcp_count})",
                ov.workspace_root,
                ov.tools.len()
            ));
        }
        Err(err) => lines.push(format!("Sandbox:  ERR ({err})")),
    }

    match extensions {
        Ok(ov) => {
            let (mut active, mut disabled, mut incompat, mut degraded) = (0usize, 0, 0, 0);
            for ext in &ov.extensions {
                match ext.health {
                    ExtensionHealth::Active => active += 1,
                    ExtensionHealth::Disabled => disabled += 1,
                    ExtensionHealth::Incompatible => incompat += 1,
                    ExtensionHealth::Degraded => degraded += 1,
                }
            }
            lines.push(format!(
                "Ext:      Contract v{} | total={} (active={active}, disabled={disabled}, incompat={incompat}, degraded={degraded})",
                ov.contract_version,
                ov.extensions.len()
            ));
            for ext in &ov.extensions {
                let mcp_note = if ext.mcp_servers_count > 0 {
                    let st = match ext.mcp_runtime_status {
                        Some(McpRuntimeStatus::Running) => "running",
                        Some(McpRuntimeStatus::Degraded) => "degraded",
                        Some(McpRuntimeStatus::Stopped) | None => "stopped",
                    };
                    format!(" mcp={st}({})", ext.mcp_tools_count)
                } else {
                    String::new()
                };
                if matches!(
                    ext.health,
                    ExtensionHealth::Degraded | ExtensionHealth::Incompatible
                ) {
                    let diag = ext.diagnostic.as_deref().unwrap_or("isolated");
                    lines.push(format!(
                        "  - {} [{:?}]{mcp_note}: {diag}",
                        ext.id, ext.health
                    ));
                }
            }
        }
        Err(err) => lines.push(format!("Ext:      ERR ({err})")),
    }

    lines.join("\n")
}
