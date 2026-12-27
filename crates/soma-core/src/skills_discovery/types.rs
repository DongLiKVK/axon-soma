use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Default warning threshold for a single `SKILL.md` body (16 KiB).
pub const DEFAULT_SKILL_BODY_WARN_BYTES: usize = 16 * 1024;

/// Default hard error threshold for a single `SKILL.md` body (64 KiB).
pub const DEFAULT_SKILL_BODY_ERROR_BYTES: usize = 64 * 1024;

/// Default warning threshold for a skill description in frontmatter (512 bytes).
pub const DEFAULT_SKILL_DESC_WARN_BYTES: usize = 512;

/// Default warning threshold for combined skill bodies across a directory (64 KiB).
pub const DEFAULT_SKILLS_TOTAL_WARN_BYTES: usize = 64 * 1024;

pub(super) const MAX_SKILL_NAME_BYTES: usize = 64;
pub(super) const MAX_SKILL_SYMLINK_CHECK_DEPTH: usize = 3;

/// Maximum subdirectory walk depth relative to `workspace_root` (depth 0).
pub(super) const MAX_INSTRUCTION_WALK_DEPTH: usize = 4;

/// Directory names skipped during recursive workspace instruction discovery.
pub(super) const SKIPPED_DIRS: &[&str] = &[".git", "target", "node_modules", ".soma"];

/// Instruction filenames checked in each directory, in precedence order.
pub(super) const INSTRUCTION_FILENAMES: &[&str] = &["AGENTS.md", "CLAUDE.md"];

/// Severity level for a static skill or extension prompt diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillDiagnosticSeverity {
    Error,
    Warning,
}

/// Structured static validation diagnostic for a `SKILL.md` package or extension manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillDiagnostic {
    pub code: String,
    pub severity: SkillDiagnosticSeverity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill_name: Option<String>,
    pub path: PathBuf,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub byte_count: Option<usize>,
}

/// Byte thresholds enforcing HarnessTax prompt-volume discipline on skills and extensions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillLintLimits {
    pub max_body_warn_bytes: usize,
    pub max_body_error_bytes: usize,
    pub max_description_warn_bytes: usize,
    pub max_total_warn_bytes: usize,
}

impl Default for SkillLintLimits {
    fn default() -> Self {
        Self {
            max_body_warn_bytes: DEFAULT_SKILL_BODY_WARN_BYTES,
            max_body_error_bytes: DEFAULT_SKILL_BODY_ERROR_BYTES,
            max_description_warn_bytes: DEFAULT_SKILL_DESC_WARN_BYTES,
            max_total_warn_bytes: DEFAULT_SKILLS_TOTAL_WARN_BYTES,
        }
    }
}

/// Static validation report for a single `SKILL.md` package directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillValidationReport {
    pub valid: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill_name: Option<String>,
    pub package_dir: PathBuf,
    pub body_bytes: usize,
    pub description_bytes: usize,
    #[serde(default)]
    pub diagnostics: Vec<SkillDiagnostic>,
}

impl SkillValidationReport {
    /// Returns `true` if any diagnostic has [`SkillDiagnosticSeverity::Error`].
    #[must_use]
    pub fn has_errors(&self) -> bool {
        self.diagnostics
            .iter()
            .any(|d| d.severity == SkillDiagnosticSeverity::Error)
    }

    /// Returns `true` if any diagnostic has [`SkillDiagnosticSeverity::Warning`].
    #[must_use]
    pub fn has_warnings(&self) -> bool {
        self.diagnostics
            .iter()
            .any(|d| d.severity == SkillDiagnosticSeverity::Warning)
    }
}

/// Aggregated static lint report across one or more skills directories.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillsDirectoryLintReport {
    pub valid: bool,
    #[serde(default)]
    pub scanned_dirs: Vec<PathBuf>,
    pub packages_checked: usize,
    pub total_body_bytes: usize,
    #[serde(default)]
    pub diagnostics: Vec<SkillDiagnostic>,
    #[serde(default)]
    pub packages: Vec<SkillValidationReport>,
}

impl SkillsDirectoryLintReport {
    /// Returns the total number of error diagnostics across the report.
    #[must_use]
    pub fn error_count(&self) -> usize {
        self.diagnostics
            .iter()
            .filter(|d| d.severity == SkillDiagnosticSeverity::Error)
            .count()
    }

    /// Returns the total number of warning diagnostics across the report.
    #[must_use]
    pub fn warning_count(&self) -> usize {
        self.diagnostics
            .iter()
            .filter(|d| d.severity == SkillDiagnosticSeverity::Warning)
            .count()
    }
}

/// Single discovered instruction file (`AGENTS.md` or `CLAUDE.md`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceInstructionEntry {
    pub source_path: String,
    /// Scope label: `"global"`, `"workspace"`, or `"subdir"`.
    pub scope: String,
    pub filename: String,
    pub content: String,
    pub truncated: bool,
}

/// Aggregated multi-level workspace instructions report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceInstructionsReport {
    pub entries: Vec<WorkspaceInstructionEntry>,
    pub combined_prompt: String,
    pub total_bytes: usize,
    pub truncated: bool,
}

/// Lightweight index entry for a discovered `SKILL.md`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillIndexEntry {
    pub name: String,
    pub description: String,
    /// Scope label: `"global"` or `"workspace"`.
    pub scope: String,
    pub path: PathBuf,
    pub base_dir: PathBuf,
}

/// Discovered custom slash command template (`.soma/commands/*.md` or `<global_dir>/commands/*.md`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomCommandEntry {
    pub name: String,
    pub description: String,
    /// Scope label: `"global"` or `"workspace"`.
    pub scope: String,
    pub template: String,
    pub source_path: PathBuf,
}
