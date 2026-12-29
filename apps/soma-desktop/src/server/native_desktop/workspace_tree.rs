use std::path::{Path, PathBuf};

use http::{Request, Response, StatusCode};
use hyper::body::Incoming;
use serde::{Deserialize, Serialize};

use crate::DesktopError;
use crate::security::WINDOW_EVENT_MAX_BODY_BYTES;

use super::super::{DesktopBody, error_response, json_response, read_body_with_limit};
use super::clean_display_path;

const MAX_TREE_ENTRIES: usize = 300;
const MAX_TREE_SCAN_ENTRIES: usize = 2_000;
const SKIP_TREE_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    ".venv",
    "__pycache__",
    ".next",
    ".turbo",
];

#[derive(Debug, Serialize)]
struct WorkspaceTreeEntry {
    name: String,
    path: String,
    is_dir: bool,
    size_bytes: u64,
}

#[derive(Debug, Serialize)]
struct WorkspaceTreeResponse {
    ok: bool,
    workspace_root: String,
    dir: String,
    entries: Vec<WorkspaceTreeEntry>,
    truncated: bool,
}

#[derive(Debug, Default, Deserialize)]
struct RevealPathRequest {
    #[serde(default)]
    rel_path: Option<String>,
    #[serde(default)]
    dry_run: bool,
}

#[derive(Debug, Serialize)]
struct RevealPathResponse {
    ok: bool,
    revealed: bool,
    supported: bool,
    path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

fn validate_and_resolve_rel_path(
    workspace_root: &Path,
    rel: &str,
) -> Result<(PathBuf, String), DesktopError> {
    if rel.contains('\0') {
        return Err(DesktopError::InvalidRequest(
            "path must not contain NUL bytes".to_string(),
        ));
    }
    let canon_root = std::fs::canonicalize(workspace_root)
        .map_err(|err| DesktopError::Io(format!("cannot resolve workspace root: {err}")))?;
    let raw_trimmed = rel.trim();
    if raw_trimmed.starts_with('/') || raw_trimmed.starts_with('\\') {
        return Err(DesktopError::InvalidRequest(
            "absolute path is not allowed; pass a workspace-relative path".to_string(),
        ));
    }
    #[cfg(windows)]
    let normalized = raw_trimmed.replace('\\', "/");
    #[cfg(not(windows))]
    let normalized = raw_trimmed.to_string();
    let after_dot_slash = normalized.trim_start_matches("./");
    if after_dot_slash.starts_with('/')
        || (after_dot_slash.len() >= 2 && after_dot_slash.as_bytes()[1] == b':')
    {
        return Err(DesktopError::InvalidRequest(
            "absolute path is not allowed; pass a workspace-relative path".to_string(),
        ));
    }
    let stripped = after_dot_slash.trim_matches('/');
    if stripped.is_empty() {
        return Ok((canon_root, String::new()));
    }
    for part in stripped.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            return Err(DesktopError::InvalidRequest(
                "parent directory traversal ('..') is forbidden".to_string(),
            ));
        }
    }
    let mut joined = canon_root.clone();
    for part in stripped.split('/') {
        if !part.is_empty() && part != "." {
            joined.push(part);
        }
    }
    let canon_target = std::fs::canonicalize(&joined)
        .map_err(|_| DesktopError::InvalidRequest(format!("path does not exist: {stripped}")))?;
    if !canon_target.starts_with(&canon_root) {
        return Err(DesktopError::InvalidRequest(
            "path escapes workspace root".to_string(),
        ));
    }
    let rel_norm = canon_target
        .strip_prefix(&canon_root)
        .map(|p| {
            p.components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/")
        })
        .unwrap_or_else(|_| stripped.to_string());
    Ok((canon_target, rel_norm))
}

fn parse_tree_query(query: &str) -> (String, bool) {
    let mut dir = String::new();
    let mut show_hidden = false;
    for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
        match k.as_ref() {
            "dir" => dir = v.into_owned(),
            "show_hidden" => {
                show_hidden = v == "1" || v.eq_ignore_ascii_case("true");
            }
            _ => {}
        }
    }
    (dir, show_hidden)
}

pub(in crate::server) async fn handle_workspace_tree(
    workspace_root: PathBuf,
    query: &str,
) -> Response<DesktopBody> {
    let (raw_dir, show_hidden) = parse_tree_query(query);
    let (target_dir, norm_dir) = match validate_and_resolve_rel_path(&workspace_root, &raw_dir) {
        Ok(pair) => pair,
        Err(err) => return error_response(err),
    };

    let ws_display = clean_display_path(&workspace_root);
    match tokio::task::spawn_blocking(move || {
        read_workspace_tree_blocking(
            &workspace_root,
            &target_dir,
            &norm_dir,
            show_hidden,
            ws_display,
        )
    })
    .await
    {
        Ok(Ok(resp)) => json_response(StatusCode::OK, &resp),
        Ok(Err(err)) => error_response(err),
        Err(_) => error_response(DesktopError::Io("workspace tree task failed".to_string())),
    }
}

fn read_workspace_tree_blocking(
    workspace_root: &Path,
    target_dir: &Path,
    norm_dir: &str,
    show_hidden: bool,
    ws_display: String,
) -> Result<WorkspaceTreeResponse, DesktopError> {
    let canon_root = std::fs::canonicalize(workspace_root)
        .map_err(|err| DesktopError::Io(format!("cannot resolve workspace root: {err}")))?;
    let canon_target = std::fs::canonicalize(target_dir)
        .map_err(|_| DesktopError::InvalidRequest(format!("path does not exist: {norm_dir}")))?;
    if !canon_target.starts_with(&canon_root) {
        return Err(DesktopError::InvalidRequest(
            "path escapes workspace root".to_string(),
        ));
    }
    if !canon_target.is_dir() {
        return Err(DesktopError::InvalidRequest(format!(
            "target is not a directory: {norm_dir}"
        )));
    }

    let read_dir = std::fs::read_dir(&canon_target)
        .map_err(|err| DesktopError::Io(format!("read_dir failed: {err}")))?;

    let mut entries = Vec::with_capacity(MAX_TREE_ENTRIES.min(64));
    let mut scan_truncated = false;
    for entry_res in read_dir {
        if entries.len() >= MAX_TREE_SCAN_ENTRIES {
            scan_truncated = true;
            break;
        }
        let Ok(entry) = entry_res else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let entry_path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&entry_path) else {
            continue;
        };
        let is_dir = if meta.file_type().is_symlink() {
            std::fs::canonicalize(&entry_path)
                .ok()
                .filter(|c| c.starts_with(&canon_root))
                .is_some_and(|c| c.is_dir())
        } else {
            meta.is_dir()
        };
        if !show_hidden && is_dir && SKIP_TREE_DIRS.contains(&name.as_str()) {
            continue;
        }
        if meta.file_type().is_symlink() {
            let Ok(canon_entry) = std::fs::canonicalize(&entry_path) else {
                continue;
            };
            if !canon_entry.starts_with(&canon_root) {
                continue;
            }
        }
        let rel_path = if norm_dir.is_empty() {
            name.clone()
        } else {
            format!("{norm_dir}/{name}")
        };
        let size_bytes = if is_dir { 0 } else { meta.len() };
        entries.push(WorkspaceTreeEntry {
            name,
            path: rel_path,
            is_dir,
            size_bytes,
        });
    }

    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
    });

    let truncated = scan_truncated || entries.len() > MAX_TREE_ENTRIES;
    entries.truncate(MAX_TREE_ENTRIES);

    Ok(WorkspaceTreeResponse {
        ok: true,
        workspace_root: ws_display,
        dir: norm_dir.to_string(),
        entries,
        truncated,
    })
}

pub(in crate::server) async fn handle_reveal_path(
    workspace_root: PathBuf,
    req: Request<Incoming>,
) -> Response<DesktopBody> {
    let bytes = match read_body_with_limit(req.into_body(), WINDOW_EVENT_MAX_BODY_BYTES).await {
        Ok(b) => b,
        Err(err) => return error_response(err),
    };
    let parsed: RevealPathRequest = if bytes.is_empty() {
        RevealPathRequest::default()
    } else {
        match serde_json::from_slice(&bytes) {
            Ok(val) => val,
            Err(err) => {
                return error_response(DesktopError::InvalidRequest(format!(
                    "invalid JSON body: {err}"
                )));
            }
        }
    };

    let rel = parsed.rel_path.unwrap_or_default();
    let (target, _) = match validate_and_resolve_rel_path(&workspace_root, &rel) {
        Ok(pair) => pair,
        Err(err) => return error_response(err),
    };
    let target_display = clean_display_path(&target);

    if parsed.dry_run {
        return json_response(
            StatusCode::OK,
            &RevealPathResponse {
                ok: true,
                revealed: false,
                supported: cfg!(any(
                    target_os = "windows",
                    target_os = "macos",
                    target_os = "linux"
                )),
                path: target_display,
                error: None,
            },
        );
    }

    match tokio::task::spawn_blocking(move || reveal_path_blocking(&target, target_display)).await {
        Ok(resp) => json_response(StatusCode::OK, &resp),
        Err(_) => error_response(DesktopError::Io("reveal path task failed".to_string())),
    }
}

#[cfg(target_os = "windows")]
fn reveal_path_blocking(target: &Path, display: String) -> RevealPathResponse {
    let mut cmd = std::process::Command::new("explorer.exe");
    let clean = clean_display_path(target);
    if target.is_file() {
        cmd.arg(format!("/select,{clean}"));
    } else {
        cmd.arg(clean);
    }
    match cmd.spawn() {
        Ok(_) => RevealPathResponse {
            ok: true,
            revealed: true,
            supported: true,
            path: display,
            error: None,
        },
        Err(err) => RevealPathResponse {
            ok: false,
            revealed: false,
            supported: true,
            path: display,
            error: Some(err.to_string()),
        },
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn reveal_path_blocking(target: &Path, display: String) -> RevealPathResponse {
    let (ok, revealed, supported, error) =
        super::unix_dialogs::reveal_path_unix(target, display.clone());
    RevealPathResponse {
        ok,
        revealed,
        supported,
        path: display,
        error,
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
fn reveal_path_blocking(_target: &Path, display: String) -> RevealPathResponse {
    RevealPathResponse {
        ok: false,
        revealed: false,
        supported: false,
        path: display,
        error: Some("reveal in file manager unavailable on this platform".to_string()),
    }
}
