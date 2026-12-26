//! Pure-Rust workspace LSP language detection, binary probing, and diagnostics store.

use std::path::Path;

use serde::{Deserialize, Serialize};

pub use crate::lsp_client::LspDiagnosticSeverity;

/// A single diagnostic reported for a workspace file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspDiagnosticItem {
    pub file: String,
    pub line: usize,
    pub severity: LspDiagnosticSeverity,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// Honest probe status of a single language server binary for a detected workspace language.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspServerProbe {
    pub language: String,
    pub server_name: String,
    pub binary: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_path: Option<String>,
}

/// Workspace LSP status overview returned by `GET /v1/lsp/status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspStatusOverview {
    pub workspace_root: String,
    #[serde(default)]
    pub detected_languages: Vec<String>,
    #[serde(default)]
    pub servers: Vec<LspServerProbe>,
    pub total_errors: usize,
    pub total_warnings: usize,
    #[serde(default)]
    pub diagnostics: Vec<LspDiagnosticItem>,
}

struct ServerCandidate {
    language: &'static str,
    server_name: &'static str,
    binaries: &'static [&'static str],
}

/// Detects workspace languages from marker files and probes matching LSP binaries on `PATH`.
#[must_use]
pub fn probe_workspace_lsp(
    workspace_root: &Path,
    diagnostics: &[LspDiagnosticItem],
) -> LspStatusOverview {
    let mut detected_languages = Vec::new();
    let mut candidates = Vec::new();

    if workspace_root.join("Cargo.toml").is_file() {
        detected_languages.push("rust".to_string());
        candidates.push(ServerCandidate {
            language: "rust",
            server_name: "rust-analyzer",
            binaries: &["rust-analyzer"],
        });
    }
    if workspace_root.join("package.json").is_file()
        || workspace_root.join("tsconfig.json").is_file()
    {
        detected_languages.push("typescript".to_string());
        candidates.push(ServerCandidate {
            language: "typescript",
            server_name: "typescript-language-server",
            binaries: &["typescript-language-server"],
        });
    }
    if workspace_root.join("pyproject.toml").is_file()
        || workspace_root.join("requirements.txt").is_file()
        || workspace_root.join("setup.py").is_file()
    {
        detected_languages.push("python".to_string());
        candidates.push(ServerCandidate {
            language: "python",
            server_name: "pyright/pylsp",
            binaries: &["pyright-langserver", "pylsp"],
        });
    }
    if workspace_root.join("go.mod").is_file() {
        detected_languages.push("go".to_string());
        candidates.push(ServerCandidate {
            language: "go",
            server_name: "gopls",
            binaries: &["gopls"],
        });
    }

    let path_var = std::env::var_os("PATH");
    let servers = candidates
        .into_iter()
        .map(|cand| {
            let found = path_var
                .as_deref()
                .and_then(|pv| find_first_binary_on_path(pv, cand.binaries));
            match found {
                Some((bin, resolved)) => LspServerProbe {
                    language: cand.language.to_string(),
                    server_name: cand.server_name.to_string(),
                    binary: bin.to_string(),
                    status: "available".to_string(),
                    resolved_path: Some(resolved),
                },
                None => LspServerProbe {
                    language: cand.language.to_string(),
                    server_name: cand.server_name.to_string(),
                    binary: cand.binaries[0].to_string(),
                    status: "missing_binary".to_string(),
                    resolved_path: None,
                },
            }
        })
        .collect();

    let total_errors = diagnostics
        .iter()
        .filter(|d| d.severity == LspDiagnosticSeverity::Error)
        .count();
    let total_warnings = diagnostics
        .iter()
        .filter(|d| d.severity == LspDiagnosticSeverity::Warning)
        .count();

    LspStatusOverview {
        workspace_root: workspace_root.display().to_string(),
        detected_languages,
        servers,
        total_errors,
        total_warnings,
        diagnostics: diagnostics.to_vec(),
    }
}

fn find_first_binary_on_path<'a>(
    path_os: &std::ffi::OsStr,
    binaries: &'a [&'a str],
) -> Option<(&'a str, String)> {
    let dirs: Vec<_> = std::env::split_paths(path_os).collect();
    for bin in binaries {
        for dir in &dirs {
            let direct = dir.join(bin);
            if direct.is_file() {
                return Some((bin, direct.display().to_string()));
            }
            #[cfg(windows)]
            {
                for ext in ["exe", "cmd", "bat"] {
                    let with_ext = dir.join(format!("{bin}.{ext}"));
                    if with_ext.is_file() {
                        return Some((bin, with_ext.display().to_string()));
                    }
                }
            }
        }
    }
    None
}
