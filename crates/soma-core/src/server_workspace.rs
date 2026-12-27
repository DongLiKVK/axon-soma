//! Workspace HTTP route handlers extracted from `soma-core/src/server.rs` (W4-B3).

use std::sync::Arc;

use http::{Method, Request, Response, StatusCode};
use hyper::body::Incoming;

use crate::server::{error_response, json_response, now_ms, read_json};
use crate::{
    AddDiffAnnotationRequest, ApplyWorktreeRequest, BridgeBody, FeedAnnotationsRequest,
    GitCommitRequest, InstallExtensionRequest, PrDraftRequest, SessionBridge, SomaError,
    ToggleExtensionRequest, WorkspaceConfigRequest,
};

/// Returns `true` when `segments` belongs to workspace, tools, extensions, or annotation routes.
#[must_use]
pub(crate) fn handles_path(segments: &[&str]) -> bool {
    matches!(
        segments,
        ["v1", "tools"]
            | ["v1", "workspace", ..]
            | ["v1", "extensions", ..]
            | ["v1", "sessions", _, "annotations", ..]
    )
}

/// Dispatches `/v1/tools`, `/v1/workspace/*`, `/v1/extensions/*`, and `/v1/sessions/{id}/annotations*`.
pub(crate) async fn try_route(
    bridge: &Arc<SessionBridge>,
    method: &Method,
    segments: &[&str],
    query_str: &str,
    req: Request<Incoming>,
) -> Option<Response<BridgeBody>> {
    match (method, segments) {
        (&Method::GET, ["v1", "tools"]) => Some(match bridge.tools_overview() {
            Ok(overview) => json_response(StatusCode::OK, &overview),
            Err(err) => error_response(err),
        }),
        (&Method::GET, ["v1", "workspace"]) => {
            Some(json_response(StatusCode::OK, &bridge.workspace_view()))
        }
        (&Method::POST, ["v1", "workspace"]) => {
            Some(match read_json::<WorkspaceConfigRequest>(req).await {
                Ok(body) => match bridge.set_workspace_root(body.workspace_root.into()) {
                    Ok(view) => json_response(StatusCode::OK, &view),
                    Err(err) => error_response(err),
                },
                Err(err) => error_response(err),
            })
        }
        (&Method::GET, ["v1", "workspace", "diff"]) => {
            let bridge_bg = Arc::clone(bridge);
            Some(
                match tokio::task::spawn_blocking(move || bridge_bg.workspace_diff()).await {
                    Ok(Ok(diff)) => json_response(StatusCode::OK, &diff),
                    Ok(Err(err)) => error_response(err),
                    Err(_) => {
                        error_response(SomaError::Io("workspace diff task failed".to_string()))
                    }
                },
            )
        }
        (&Method::GET, ["v1", "workspace", "files"]) => {
            let (q, limit) = parse_workspace_files_query(query_str);
            let bridge_bg = Arc::clone(bridge);
            Some(
                match tokio::task::spawn_blocking(move || bridge_bg.workspace_files(&q, limit))
                    .await
                {
                    Ok(Ok(payload)) => json_response(StatusCode::OK, &payload),
                    Ok(Err(err)) => error_response(err),
                    Err(_) => error_response(SomaError::Io(
                        "workspace file indexing task failed".to_string(),
                    )),
                },
            )
        }
        (&Method::POST, ["v1", "workspace", "apply"]) => {
            Some(match read_json::<ApplyWorktreeRequest>(req).await {
                Ok(body) => match bridge.workspace_apply(&body) {
                    Ok(res) => json_response(StatusCode::OK, &res),
                    Err(err) => error_response(err),
                },
                Err(err) => error_response(err),
            })
        }
        (&Method::POST, ["v1", "workspace", "commit"]) => {
            Some(match read_json::<GitCommitRequest>(req).await {
                Ok(body) => match bridge.workspace_commit(&body) {
                    Ok(res) => json_response(StatusCode::OK, &res),
                    Err(err) => error_response(err),
                },
                Err(err) => error_response(err),
            })
        }
        (&Method::POST, ["v1", "workspace", "pr-draft"]) => {
            Some(match read_json::<PrDraftRequest>(req).await {
                Ok(body) => match bridge.workspace_pr_draft(&body) {
                    Ok(res) => json_response(StatusCode::OK, &res),
                    Err(err) => error_response(err),
                },
                Err(err) => error_response(err),
            })
        }
        (&Method::GET, ["v1", "extensions"]) => {
            Some(json_response(StatusCode::OK, &bridge.extensions_overview()))
        }
        (&Method::POST, ["v1", "extensions", "install"]) => {
            Some(match read_json::<InstallExtensionRequest>(req).await {
                Ok(body) => {
                    let b = Arc::clone(bridge);
                    match tokio::task::spawn_blocking(move || b.install_extension(body)).await {
                        Ok(Ok(view)) => json_response(StatusCode::CREATED, &view),
                        Ok(Err(err)) => error_response(err),
                        Err(err) => {
                            error_response(SomaError::Io(format!("extension task failed: {err}")))
                        }
                    }
                }
                Err(err) => error_response(err),
            })
        }
        (&Method::POST, ["v1", "extensions", "reload"]) => {
            let b = Arc::clone(bridge);
            Some(
                match tokio::task::spawn_blocking(move || b.reload_extensions()).await {
                    Ok(overview) => json_response(StatusCode::OK, &overview),
                    Err(err) => {
                        error_response(SomaError::Io(format!("extension reload failed: {err}")))
                    }
                },
            )
        }
        (&Method::POST, ["v1", "extensions", id, "toggle"]) => {
            let id = (*id).to_string();
            Some(match read_json::<ToggleExtensionRequest>(req).await {
                Ok(body) => {
                    let b = Arc::clone(bridge);
                    match tokio::task::spawn_blocking(move || b.toggle_extension(&id, body)).await {
                        Ok(Ok(view)) => json_response(StatusCode::OK, &view),
                        Ok(Err(err)) => error_response(err),
                        Err(err) => {
                            error_response(SomaError::Io(format!("extension toggle failed: {err}")))
                        }
                    }
                }
                Err(err) => error_response(err),
            })
        }
        (&Method::POST, ["v1", "extensions", id, "restart"]) => {
            let id = (*id).to_string();
            let b = Arc::clone(bridge);
            let ts = now_ms();
            Some(
                match tokio::task::spawn_blocking(move || b.restart_extension(&id, ts)).await {
                    Ok(Ok(view)) => json_response(StatusCode::OK, &view),
                    Ok(Err(err)) => error_response(err),
                    Err(err) => {
                        error_response(SomaError::Io(format!("extension restart failed: {err}")))
                    }
                },
            )
        }
        (&Method::DELETE, ["v1", "extensions", id]) => {
            let id = (*id).to_string();
            let b = Arc::clone(bridge);
            Some(
                match tokio::task::spawn_blocking(move || b.remove_extension(&id)).await {
                    Ok(Ok(view)) => json_response(StatusCode::OK, &view),
                    Ok(Err(err)) => error_response(err),
                    Err(err) => {
                        error_response(SomaError::Io(format!("extension remove failed: {err}")))
                    }
                },
            )
        }
        (&Method::GET, ["v1", "sessions", id, "annotations"]) => {
            Some(match bridge.list_annotations(id) {
                Ok(list) => json_response(StatusCode::OK, &list),
                Err(err) => error_response(err),
            })
        }
        (&Method::POST, ["v1", "sessions", id, "annotations"]) => {
            let id = (*id).to_string();
            Some(match read_json::<AddDiffAnnotationRequest>(req).await {
                Ok(body) => match bridge.add_annotation(&id, body) {
                    Ok(ann) => json_response(StatusCode::CREATED, &ann),
                    Err(err) => error_response(err),
                },
                Err(err) => error_response(err),
            })
        }
        (&Method::DELETE, ["v1", "sessions", id, "annotations"]) => {
            Some(match bridge.clear_annotations(id) {
                Ok(cleared) => json_response(
                    StatusCode::OK,
                    &serde_json::json!({ "ok": true, "cleared": cleared }),
                ),
                Err(err) => error_response(err),
            })
        }
        (&Method::DELETE, ["v1", "sessions", id, "annotations", ann_id]) => {
            Some(match bridge.delete_annotation(id, ann_id) {
                Ok(removed) => json_response(
                    StatusCode::OK,
                    &serde_json::json!({ "ok": true, "removed": removed }),
                ),
                Err(err) => error_response(err),
            })
        }
        (&Method::POST, ["v1", "sessions", id, "annotations", "feed"]) => {
            let id = (*id).to_string();
            Some(match read_json::<FeedAnnotationsRequest>(req).await {
                Ok(body) => match bridge.feed_annotations(&id, body).await {
                    Ok(res) => json_response(StatusCode::OK, &res),
                    Err(err) => error_response(err),
                },
                Err(err) => error_response(err),
            })
        }
        _ => None,
    }
}

pub(super) fn parse_records_query(query: &str) -> (Option<u64>, usize) {
    let mut before_seq = None;
    let mut limit = 50usize;
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        if let Some((k, v)) = pair.split_once('=') {
            match k {
                "before_seq" => before_seq = v.parse::<u64>().ok(),
                "limit" => {
                    if let Ok(parsed) = v.parse::<usize>() {
                        limit = parsed;
                    }
                }
                _ => {}
            }
        }
    }
    (before_seq, limit)
}

fn decode_query_component(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hi = (bytes[i + 1] as char).to_digit(16);
                let lo = (bytes[i + 2] as char).to_digit(16);
                if let (Some(h), Some(l)) = (hi, lo) {
                    #[allow(clippy::cast_possible_truncation)]
                    out.push(((h << 4) | l) as u8);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_workspace_files_query(query: &str) -> (String, usize) {
    let mut q = String::new();
    let mut limit: usize = 24;
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        match k {
            "q" => q = decode_query_component(v).trim().to_string(),
            "limit" => {
                if let Ok(parsed) = decode_query_component(v).trim().parse::<usize>() {
                    limit = parsed.clamp(1, 50);
                }
            }
            _ => {}
        }
    }
    (q, limit)
}

pub(super) fn parse_healthy_slots_query(query: &str) -> (Option<String>, Option<String>) {
    let mut role = None;
    let mut task_profile = None;
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        if let Some((k, v)) = pair.split_once('=') {
            let val = v.trim();
            if val.is_empty() {
                continue;
            }
            match k {
                "role" => role = Some(val.to_string()),
                "task_profile" => task_profile = Some(val.to_string()),
                _ => {}
            }
        }
    }
    (role, task_profile)
}
