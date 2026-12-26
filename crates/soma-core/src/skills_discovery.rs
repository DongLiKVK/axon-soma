//! Multi-level instructions, `SKILL.md` progressive discovery, and custom `/commands` expansion
//! for Harness v3.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::SomaError;

/// Default warning threshold for a single `SKILL.md` body (16 KiB).
pub const DEFAULT_SKILL_BODY_WARN_BYTES: usize = 16 * 1024;

/// Default hard error threshold for a single `SKILL.md` body (64 KiB).
pub const DEFAULT_SKILL_BODY_ERROR_BYTES: usize = 64 * 1024;

/// Default warning threshold for a skill description in frontmatter (512 bytes).
pub const DEFAULT_SKILL_DESC_WARN_BYTES: usize = 512;

/// Default warning threshold for combined skill bodies across a directory (64 KiB).
pub const DEFAULT_SKILLS_TOTAL_WARN_BYTES: usize = 64 * 1024;

const MAX_SKILL_NAME_BYTES: usize = 64;
const MAX_SKILL_SYMLINK_CHECK_DEPTH: usize = 3;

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

/// Maximum subdirectory walk depth relative to `workspace_root` (depth 0).
const MAX_INSTRUCTION_WALK_DEPTH: usize = 4;

/// Directory names skipped during recursive workspace instruction discovery.
const SKIPPED_DIRS: &[&str] = &[".git", "target", "node_modules", ".soma"];

/// Instruction filenames checked in each directory, in precedence order.
const INSTRUCTION_FILENAMES: &[&str] = &["AGENTS.md", "CLAUDE.md"];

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

/// Discovers multi-level `AGENTS.md` / `CLAUDE.md` instructions in deterministic order:
/// `global_dir` -> `workspace_root` -> subdirectories (sorted walk, max depth 4, skipping
/// `.git`, `target`, `node_modules`, and `.soma`).
///
/// In each directory, `AGENTS.md` takes precedence over `CLAUDE.md`. Total content bytes across
/// all returned entries are capped at `max_bytes` using UTF-8-safe truncation.
#[must_use]
pub fn discover_workspace_instructions(
    workspace_root: &Path,
    global_dir: Option<&Path>,
    max_bytes: usize,
) -> WorkspaceInstructionsReport {
    let mut candidates: Vec<(String, PathBuf)> = Vec::new();

    if let Some(global) = global_dir
        && global.is_dir()
    {
        candidates.push(("global".to_string(), global.to_path_buf()));
    }

    if workspace_root.is_dir() {
        candidates.push(("workspace".to_string(), workspace_root.to_path_buf()));
        collect_sorted_subdirs(workspace_root, 0, &mut candidates);
    }

    let mut entries = Vec::new();
    let mut total_bytes = 0usize;
    let mut report_truncated = false;

    for (scope, dir) in candidates {
        let Some((filename, file_path)) = find_instruction_file(&dir) else {
            continue;
        };
        let Ok(raw_content) = fs::read_to_string(&file_path) else {
            continue;
        };

        let remaining = max_bytes.saturating_sub(total_bytes);
        if remaining == 0 {
            if !raw_content.is_empty() {
                report_truncated = true;
            }
            break;
        }

        let (slice, was_truncated) = truncate_utf8(&raw_content, remaining);
        if was_truncated {
            report_truncated = true;
            if slice.is_empty() {
                break;
            }
        }

        let content = slice.to_string();
        total_bytes += content.len();
        entries.push(WorkspaceInstructionEntry {
            source_path: file_path.display().to_string(),
            scope,
            filename,
            content,
            truncated: was_truncated,
        });

        if was_truncated {
            break;
        }
    }

    let combined_prompt = format_combined_instructions(&entries);

    WorkspaceInstructionsReport {
        entries,
        combined_prompt,
        total_bytes,
        truncated: report_truncated,
    }
}

/// Discovers `SKILL.md` files across global and workspace skill directories:
/// 1. `<global_dir>/skills/*/SKILL.md` (`"global"`)
/// 2. `<workspace_root>/.agents/skills/*/SKILL.md` (`"workspace"`)
/// 3. `<workspace_root>/.soma/skills/*/SKILL.md` (`"workspace"`)
///
/// Later scopes override earlier ones with the same skill `name`.
#[must_use]
pub fn discover_skills(workspace_root: &Path, global_dir: Option<&Path>) -> Vec<SkillIndexEntry> {
    let mut by_name: BTreeMap<String, SkillIndexEntry> = BTreeMap::new();

    if let Some(global) = global_dir {
        scan_skills_root(&global.join("skills"), "global", &mut by_name);
    }
    scan_skills_root(
        &workspace_root.join(".agents").join("skills"),
        "workspace",
        &mut by_name,
    );
    scan_skills_root(
        &workspace_root.join(".soma").join("skills"),
        "workspace",
        &mut by_name,
    );

    by_name.into_values().collect()
}

/// Renders a compact lightweight catalog prompt listing discovered skills and instructing the
/// model to invoke `load_skill` to load full skill instructions on demand.
#[must_use]
pub fn render_skills_catalog_prompt(skills: &[SkillIndexEntry]) -> String {
    if skills.is_empty() {
        return String::new();
    }

    let mut lines = Vec::with_capacity(skills.len() + 1);
    lines.push(
        "Available skills (call `load_skill` with the skill name to load full instructions):"
            .to_string(),
    );
    for skill in skills {
        let desc = skill.description.trim();
        if desc.is_empty() {
            lines.push(format!("- {}", skill.name));
        } else {
            lines.push(format!("- {}: {}", skill.name, desc));
        }
    }
    lines.join("\n")
}

/// Reads the body of a discovered skill by exact `name`, enforcing strict path traversal defense
/// by canonicalizing `path` and verifying it remains inside its canonical `base_dir`.
///
/// Frontmatter is stripped and the body is truncated to `max_bytes` on a valid UTF-8 boundary.
pub fn read_skill_body(
    skills: &[SkillIndexEntry],
    name: &str,
    max_bytes: usize,
) -> Result<String, SomaError> {
    let entry = skills
        .iter()
        .find(|skill| skill.name == name)
        .ok_or_else(|| SomaError::InvalidRequest(format!("skill not found: {name}")))?;

    let canonical_base = fs::canonicalize(&entry.base_dir).map_err(|err| {
        SomaError::Io(format!(
            "failed to canonicalize skill base_dir '{}': {err}",
            entry.base_dir.display()
        ))
    })?;
    let canonical_path = fs::canonicalize(&entry.path).map_err(|err| {
        SomaError::Io(format!(
            "failed to canonicalize skill path '{}': {err}",
            entry.path.display()
        ))
    })?;

    if !canonical_path.starts_with(&canonical_base) {
        return Err(SomaError::InvalidRequest(format!(
            "skill path escapes base_dir: {}",
            entry.path.display()
        )));
    }
    if !canonical_path.is_file() {
        return Err(SomaError::InvalidRequest(format!(
            "skill path is not a regular file: {}",
            entry.path.display()
        )));
    }

    let raw = fs::read_to_string(&canonical_path).map_err(|err| {
        SomaError::Io(format!(
            "failed to read skill '{}': {err}",
            canonical_path.display()
        ))
    })?;
    let (_, body) = parse_frontmatter(&raw);
    let (truncated, _) = truncate_utf8(body, max_bytes);
    Ok(truncated.to_string())
}

/// Statically validates a single skill package directory using [`SkillLintLimits::default`].
#[must_use]
pub fn validate_skill_package(package_dir: &Path) -> SkillValidationReport {
    validate_skill_package_with_limits(package_dir, &SkillLintLimits::default())
}

/// Statically validates a single skill package directory against custom prompt-volume limits.
#[must_use]
pub fn validate_skill_package_with_limits(
    package_dir: &Path,
    limits: &SkillLintLimits,
) -> SkillValidationReport {
    let mut diagnostics = Vec::new();
    let mut skill_name = None;
    let mut body_bytes = 0usize;
    let mut description_bytes = 0usize;

    if contains_parent_dir_component(package_dir) {
        diagnostics.push(SkillDiagnostic {
            code: "path_traversal".to_string(),
            severity: SkillDiagnosticSeverity::Error,
            skill_name: None,
            path: package_dir.to_path_buf(),
            message: format!(
                "skill package path contains parent directory traversal ('..'): {}",
                package_dir.display()
            ),
            byte_count: None,
        });
        return SkillValidationReport {
            valid: false,
            skill_name,
            package_dir: package_dir.to_path_buf(),
            body_bytes,
            description_bytes,
            diagnostics,
        };
    }

    let skill_file = package_dir.join("SKILL.md");
    let canonical_pkg = match fs::canonicalize(package_dir) {
        Ok(path) if path.is_dir() => path,
        Ok(_) => {
            diagnostics.push(SkillDiagnostic {
                code: "missing_skill_file".to_string(),
                severity: SkillDiagnosticSeverity::Error,
                skill_name: None,
                path: package_dir.to_path_buf(),
                message: format!(
                    "skill package path is not a directory: {}",
                    package_dir.display()
                ),
                byte_count: None,
            });
            return SkillValidationReport {
                valid: false,
                skill_name,
                package_dir: package_dir.to_path_buf(),
                body_bytes,
                description_bytes,
                diagnostics,
            };
        }
        Err(err) => {
            diagnostics.push(SkillDiagnostic {
                code: "missing_skill_file".to_string(),
                severity: SkillDiagnosticSeverity::Error,
                skill_name: None,
                path: package_dir.to_path_buf(),
                message: format!(
                    "skill package directory cannot be accessed '{}': {err}",
                    package_dir.display()
                ),
                byte_count: None,
            });
            return SkillValidationReport {
                valid: false,
                skill_name,
                package_dir: package_dir.to_path_buf(),
                body_bytes,
                description_bytes,
                diagnostics,
            };
        }
    };

    check_nested_symlink_escapes(&canonical_pkg, &canonical_pkg, 0, &mut diagnostics);

    let skill_meta = match fs::symlink_metadata(&skill_file) {
        Ok(meta) => meta,
        Err(err) => {
            diagnostics.push(SkillDiagnostic {
                code: "missing_skill_file".to_string(),
                severity: SkillDiagnosticSeverity::Error,
                skill_name: None,
                path: skill_file,
                message: format!("missing or unreadable SKILL.md: {err}"),
                byte_count: None,
            });
            return SkillValidationReport {
                valid: false,
                skill_name,
                package_dir: package_dir.to_path_buf(),
                body_bytes,
                description_bytes,
                diagnostics,
            };
        }
    };

    let canonical_skill = match fs::canonicalize(&skill_file) {
        Ok(path) => path,
        Err(err) => {
            let code = if skill_meta.file_type().is_symlink() {
                "path_traversal"
            } else {
                "missing_skill_file"
            };
            diagnostics.push(SkillDiagnostic {
                code: code.to_string(),
                severity: SkillDiagnosticSeverity::Error,
                skill_name: None,
                path: skill_file,
                message: format!("failed to resolve SKILL.md target: {err}"),
                byte_count: None,
            });
            return SkillValidationReport {
                valid: false,
                skill_name,
                package_dir: package_dir.to_path_buf(),
                body_bytes,
                description_bytes,
                diagnostics,
            };
        }
    };

    if !canonical_skill.starts_with(&canonical_pkg) {
        diagnostics.push(SkillDiagnostic {
            code: "path_traversal".to_string(),
            severity: SkillDiagnosticSeverity::Error,
            skill_name: None,
            path: skill_file,
            message: format!(
                "SKILL.md resolves outside package directory '{}': {}",
                canonical_pkg.display(),
                canonical_skill.display()
            ),
            byte_count: None,
        });
        return SkillValidationReport {
            valid: false,
            skill_name,
            package_dir: package_dir.to_path_buf(),
            body_bytes,
            description_bytes,
            diagnostics,
        };
    }

    if !canonical_skill.is_file() {
        diagnostics.push(SkillDiagnostic {
            code: "missing_skill_file".to_string(),
            severity: SkillDiagnosticSeverity::Error,
            skill_name: None,
            path: skill_file,
            message: "SKILL.md is not a regular file".to_string(),
            byte_count: None,
        });
        return SkillValidationReport {
            valid: false,
            skill_name,
            package_dir: package_dir.to_path_buf(),
            body_bytes,
            description_bytes,
            diagnostics,
        };
    }

    let raw = match fs::read_to_string(&canonical_skill) {
        Ok(content) => content,
        Err(err) => {
            diagnostics.push(SkillDiagnostic {
                code: "missing_skill_file".to_string(),
                severity: SkillDiagnosticSeverity::Error,
                skill_name: None,
                path: skill_file,
                message: format!("failed to read SKILL.md as UTF-8: {err}"),
                byte_count: None,
            });
            return SkillValidationReport {
                valid: false,
                skill_name,
                package_dir: package_dir.to_path_buf(),
                body_bytes,
                description_bytes,
                diagnostics,
            };
        }
    };

    let (has_frontmatter, meta, body) = parse_frontmatter_with_presence(&raw);
    body_bytes = body.len();

    if !has_frontmatter {
        diagnostics.push(SkillDiagnostic {
            code: "missing_frontmatter".to_string(),
            severity: SkillDiagnosticSeverity::Error,
            skill_name: None,
            path: skill_file.clone(),
            message: "SKILL.md is missing YAML frontmatter delimited by '---'".to_string(),
            byte_count: None,
        });
    } else {
        let parsed_name = meta
            .name
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty());
        if let Some(name) = parsed_name {
            skill_name = Some(name.to_string());
            if contains_traversal_token(name) {
                diagnostics.push(SkillDiagnostic {
                    code: "path_traversal".to_string(),
                    severity: SkillDiagnosticSeverity::Error,
                    skill_name: skill_name.clone(),
                    path: skill_file.clone(),
                    message: format!("skill name '{name}' contains forbidden path traversal token"),
                    byte_count: None,
                });
            } else if name.len() > MAX_SKILL_NAME_BYTES || name.chars().any(char::is_control) {
                diagnostics.push(SkillDiagnostic {
                    code: "invalid_skill_name".to_string(),
                    severity: SkillDiagnosticSeverity::Error,
                    skill_name: skill_name.clone(),
                    path: skill_file.clone(),
                    message: format!(
                        "skill name '{name}' must be 1..={MAX_SKILL_NAME_BYTES} bytes without control characters"
                    ),
                    byte_count: None,
                });
            }
        } else {
            diagnostics.push(SkillDiagnostic {
                code: "missing_frontmatter_name".to_string(),
                severity: SkillDiagnosticSeverity::Error,
                skill_name: None,
                path: skill_file.clone(),
                message: "SKILL.md frontmatter is missing required non-empty 'name' field"
                    .to_string(),
                byte_count: None,
            });
        }

        let parsed_desc = meta
            .description
            .as_deref()
            .map(str::trim)
            .filter(|d| !d.is_empty());
        if let Some(desc) = parsed_desc {
            description_bytes = desc.len();
            if description_bytes > limits.max_description_warn_bytes {
                diagnostics.push(SkillDiagnostic {
                    code: "prompt_description_oversize".to_string(),
                    severity: SkillDiagnosticSeverity::Warning,
                    skill_name: skill_name.clone(),
                    path: skill_file.clone(),
                    message: format!(
                        "skill description is {description_bytes} bytes (warning threshold: {} bytes)",
                        limits.max_description_warn_bytes
                    ),
                    byte_count: Some(description_bytes),
                });
            }
        } else {
            diagnostics.push(SkillDiagnostic {
                code: "missing_frontmatter_description".to_string(),
                severity: SkillDiagnosticSeverity::Error,
                skill_name: skill_name.clone(),
                path: skill_file.clone(),
                message: "SKILL.md frontmatter is missing required non-empty 'description' field"
                    .to_string(),
                byte_count: None,
            });
        }
    }

    if body.trim().is_empty() {
        diagnostics.push(SkillDiagnostic {
            code: "empty_skill_body".to_string(),
            severity: SkillDiagnosticSeverity::Warning,
            skill_name: skill_name.clone(),
            path: skill_file.clone(),
            message: "SKILL.md body is empty".to_string(),
            byte_count: Some(body_bytes),
        });
    }

    if body_bytes > limits.max_body_error_bytes {
        diagnostics.push(SkillDiagnostic {
            code: "prompt_body_oversize_error".to_string(),
            severity: SkillDiagnosticSeverity::Error,
            skill_name: skill_name.clone(),
            path: skill_file,
            message: format!(
                "SKILL.md body is {body_bytes} bytes (hard limit: {} bytes); reduces HarnessTax budget",
                limits.max_body_error_bytes
            ),
            byte_count: Some(body_bytes),
        });
    } else if body_bytes > limits.max_body_warn_bytes {
        diagnostics.push(SkillDiagnostic {
            code: "prompt_body_oversize_warn".to_string(),
            severity: SkillDiagnosticSeverity::Warning,
            skill_name: skill_name.clone(),
            path: skill_file,
            message: format!(
                "SKILL.md body is {body_bytes} bytes (warning threshold: {} bytes); review HarnessTax impact",
                limits.max_body_warn_bytes
            ),
            byte_count: Some(body_bytes),
        });
    }

    let valid = !diagnostics
        .iter()
        .any(|d| d.severity == SkillDiagnosticSeverity::Error);

    SkillValidationReport {
        valid,
        skill_name,
        package_dir: package_dir.to_path_buf(),
        body_bytes,
        description_bytes,
        diagnostics,
    }
}

/// Statically lints a single skills root directory using [`SkillLintLimits::default`].
#[must_use]
pub fn lint_skills_directory(skills_root: &Path) -> SkillsDirectoryLintReport {
    lint_skills_directory_with_limits(skills_root, &SkillLintLimits::default())
}

/// Statically lints a single skills root directory against custom prompt-volume limits.
#[must_use]
pub fn lint_skills_directory_with_limits(
    skills_root: &Path,
    limits: &SkillLintLimits,
) -> SkillsDirectoryLintReport {
    let mut report = SkillsDirectoryLintReport {
        valid: true,
        scanned_dirs: vec![skills_root.to_path_buf()],
        packages_checked: 0,
        total_body_bytes: 0,
        diagnostics: Vec::new(),
        packages: Vec::new(),
    };
    let mut seen_names: BTreeMap<String, PathBuf> = BTreeMap::new();
    lint_single_skills_root(skills_root, limits, &mut seen_names, &mut report);
    finalize_directory_lint_report(&mut report, skills_root, limits);
    report
}

/// Statically lints all global and workspace skills directories (`<global>/skills`,
/// `<workspace>/.agents/skills`, `<workspace>/.soma/skills`) and flags cross-directory name collisions.
#[must_use]
pub fn lint_workspace_skills(
    workspace_root: &Path,
    global_dir: Option<&Path>,
    limits: &SkillLintLimits,
) -> SkillsDirectoryLintReport {
    let mut roots = Vec::new();
    if let Some(global) = global_dir {
        roots.push(global.join("skills"));
    }
    roots.push(workspace_root.join(".agents").join("skills"));
    roots.push(workspace_root.join(".soma").join("skills"));

    let mut report = SkillsDirectoryLintReport {
        valid: true,
        scanned_dirs: roots.clone(),
        packages_checked: 0,
        total_body_bytes: 0,
        diagnostics: Vec::new(),
        packages: Vec::new(),
    };
    let mut seen_names: BTreeMap<String, PathBuf> = BTreeMap::new();
    for root in &roots {
        if root.exists() {
            lint_single_skills_root(root, limits, &mut seen_names, &mut report);
        }
    }
    finalize_directory_lint_report(&mut report, workspace_root, limits);
    report
}

/// Discovers custom slash commands from `<global_dir>/commands/*.md` and
/// `<workspace_root>/.soma/commands/*.md`. Workspace commands override global commands with the
/// same name.
#[must_use]
pub fn discover_custom_commands(
    workspace_root: &Path,
    global_dir: Option<&Path>,
) -> Vec<CustomCommandEntry> {
    let mut by_name: BTreeMap<String, CustomCommandEntry> = BTreeMap::new();

    if let Some(global) = global_dir {
        scan_commands_dir(&global.join("commands"), "global", &mut by_name);
    }
    scan_commands_dir(
        &workspace_root.join(".soma").join("commands"),
        "workspace",
        &mut by_name,
    );

    by_name.into_values().collect()
}

/// Expands a custom command template with the provided `arguments`.
///
/// Replaces `$ARGUMENTS` with `arguments.trim()`. If the template does not contain `$ARGUMENTS`
/// and `arguments` is non-empty, appends `\n\n<arguments>`.
#[must_use]
pub fn expand_custom_command(entry: &CustomCommandEntry, arguments: &str) -> String {
    let trimmed_args = arguments.trim();
    if entry.template.contains("$ARGUMENTS") {
        entry.template.replace("$ARGUMENTS", trimmed_args)
    } else if !trimmed_args.is_empty() {
        format!(
            "{}\n\n{trimmed_args}",
            entry.template.trim_end_matches(['\r', '\n'])
        )
    } else {
        entry.template.clone()
    }
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

fn collect_sorted_subdirs(dir: &Path, depth: usize, out: &mut Vec<(String, PathBuf)>) {
    if depth >= MAX_INSTRUCTION_WALK_DEPTH {
        return;
    }

    let Ok(read_dir) = fs::read_dir(dir) else {
        return;
    };

    let mut children: Vec<(String, PathBuf)> = read_dir
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let file_type = entry.file_type().ok()?;
            if file_type.is_symlink() || !file_type.is_dir() {
                return None;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if SKIPPED_DIRS.contains(&name.as_str()) {
                return None;
            }
            Some((name, entry.path()))
        })
        .collect();

    children.sort_by(|a, b| a.0.cmp(&b.0));

    for (_, child_path) in children {
        out.push(("subdir".to_string(), child_path.clone()));
        collect_sorted_subdirs(&child_path, depth + 1, out);
    }
}

fn find_instruction_file(dir: &Path) -> Option<(String, PathBuf)> {
    for &filename in INSTRUCTION_FILENAMES {
        let candidate = dir.join(filename);
        if candidate.is_file() {
            return Some((filename.to_string(), candidate));
        }
    }
    None
}

fn format_combined_instructions(entries: &[WorkspaceInstructionEntry]) -> String {
    if entries.is_empty() {
        return String::new();
    }

    entries
        .iter()
        .map(|entry| {
            format!(
                "<!-- instructions: {} ({}) -->\n{}",
                entry.scope, entry.source_path, entry.content
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn scan_skills_root(
    skills_root: &Path,
    scope: &str,
    by_name: &mut BTreeMap<String, SkillIndexEntry>,
) {
    let Ok(read_dir) = fs::read_dir(skills_root) else {
        return;
    };

    let mut skill_dirs: Vec<(String, PathBuf)> = read_dir
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_dir() {
                return None;
            }
            let dir_name = entry.file_name().to_string_lossy().into_owned();
            Some((dir_name, path))
        })
        .collect();

    skill_dirs.sort_by(|a, b| a.0.cmp(&b.0));

    for (dir_name, skill_dir) in skill_dirs {
        let skill_file = skill_dir.join("SKILL.md");
        if !skill_file.is_file() {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&skill_file) else {
            continue;
        };
        let (meta, _) = parse_frontmatter(&raw);
        let name = meta
            .name
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty())
            .unwrap_or(dir_name);
        let description = meta
            .description
            .map(|d| d.trim().to_string())
            .unwrap_or_default();

        by_name.insert(
            name.clone(),
            SkillIndexEntry {
                name,
                description,
                scope: scope.to_string(),
                path: skill_file,
                base_dir: skill_dir,
            },
        );
    }
}

fn scan_commands_dir(
    commands_dir: &Path,
    scope: &str,
    by_name: &mut BTreeMap<String, CustomCommandEntry>,
) {
    let Ok(read_dir) = fs::read_dir(commands_dir) else {
        return;
    };

    let mut files: Vec<(String, PathBuf)> = read_dir
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_file() {
                return None;
            }
            let is_md = path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("md"));
            if !is_md {
                return None;
            }
            let stem = path.file_stem()?.to_string_lossy().into_owned();
            if stem.is_empty() {
                return None;
            }
            Some((stem, path))
        })
        .collect();

    files.sort_by(|a, b| a.0.cmp(&b.0));

    for (name, path) in files {
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let (meta, body) = parse_frontmatter(&raw);
        let description = meta
            .description
            .map(|d| d.trim().to_string())
            .unwrap_or_default();

        by_name.insert(
            name.clone(),
            CustomCommandEntry {
                name,
                description,
                scope: scope.to_string(),
                template: body.to_string(),
                source_path: path,
            },
        );
    }
}

/// Truncates `s` to at most `max_bytes` on a valid UTF-8 character boundary.
/// Returns `(truncated_slice, was_truncated)`.
fn truncate_utf8(s: &str, max_bytes: usize) -> (&str, bool) {
    if s.len() <= max_bytes {
        return (s, false);
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    (&s[..end], true)
}

fn contains_parent_dir_component(path: &Path) -> bool {
    path.components().any(|c| matches!(c, Component::ParentDir))
}

pub(crate) fn contains_traversal_token(value: &str) -> bool {
    value.contains("..") || value.contains('/') || value.contains('\\') || value.contains('\0')
}

fn check_nested_symlink_escapes(
    dir: &Path,
    canonical_pkg: &Path,
    depth: usize,
    diagnostics: &mut Vec<SkillDiagnostic>,
) {
    if depth >= MAX_SKILL_SYMLINK_CHECK_DEPTH {
        return;
    }
    let Ok(read_dir) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<(String, PathBuf)> = read_dir
        .filter_map(Result::ok)
        .map(|entry| {
            (
                entry.file_name().to_string_lossy().into_owned(),
                entry.path(),
            )
        })
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let mut seen_paths = BTreeSet::new();
    for (name, path) in entries {
        if !seen_paths.insert(path.clone()) {
            continue;
        }
        if SKIPPED_DIRS.contains(&name.as_str()) {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            match fs::canonicalize(&path) {
                Ok(target) if target.starts_with(canonical_pkg) => {}
                Ok(target) => {
                    diagnostics.push(SkillDiagnostic {
                        code: "path_traversal".to_string(),
                        severity: SkillDiagnosticSeverity::Error,
                        skill_name: None,
                        path,
                        message: format!(
                            "nested symlink escapes skill package root '{}': {}",
                            canonical_pkg.display(),
                            target.display()
                        ),
                        byte_count: None,
                    });
                }
                Err(err) => {
                    diagnostics.push(SkillDiagnostic {
                        code: "path_traversal".to_string(),
                        severity: SkillDiagnosticSeverity::Error,
                        skill_name: None,
                        path,
                        message: format!("unresolvable symlink inside skill package: {err}"),
                        byte_count: None,
                    });
                }
            }
        } else if meta.is_dir() {
            check_nested_symlink_escapes(&path, canonical_pkg, depth + 1, diagnostics);
        }
    }
}

fn lint_single_skills_root(
    skills_root: &Path,
    limits: &SkillLintLimits,
    seen_names: &mut BTreeMap<String, PathBuf>,
    report: &mut SkillsDirectoryLintReport,
) {
    if contains_parent_dir_component(skills_root) {
        report.diagnostics.push(SkillDiagnostic {
            code: "path_traversal".to_string(),
            severity: SkillDiagnosticSeverity::Error,
            skill_name: None,
            path: skills_root.to_path_buf(),
            message: format!(
                "skills directory path contains parent traversal ('..'): {}",
                skills_root.display()
            ),
            byte_count: None,
        });
        return;
    }

    let Ok(canonical_root) = fs::canonicalize(skills_root) else {
        return;
    };
    if !canonical_root.is_dir() {
        return;
    }
    let Ok(read_dir) = fs::read_dir(skills_root) else {
        return;
    };

    let mut children: Vec<(String, PathBuf)> = read_dir
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            let meta = fs::symlink_metadata(&path).ok()?;
            if meta.is_dir() || meta.file_type().is_symlink() {
                let dir_name = entry.file_name().to_string_lossy().into_owned();
                Some((dir_name, path))
            } else {
                None
            }
        })
        .collect();
    children.sort_by(|a, b| a.0.cmp(&b.0));

    for (_, child_path) in children {
        let canonical_child = match fs::canonicalize(&child_path) {
            Ok(p) => p,
            Err(err) => {
                report.diagnostics.push(SkillDiagnostic {
                    code: "path_traversal".to_string(),
                    severity: SkillDiagnosticSeverity::Error,
                    skill_name: None,
                    path: child_path,
                    message: format!("unresolvable skill directory entry: {err}"),
                    byte_count: None,
                });
                continue;
            }
        };
        if !canonical_child.starts_with(&canonical_root) {
            report.diagnostics.push(SkillDiagnostic {
                code: "path_traversal".to_string(),
                severity: SkillDiagnosticSeverity::Error,
                skill_name: None,
                path: child_path,
                message: format!(
                    "skill directory escapes skills root '{}': {}",
                    canonical_root.display(),
                    canonical_child.display()
                ),
                byte_count: None,
            });
            continue;
        }
        if !canonical_child.is_dir() {
            continue;
        }

        let pkg_report = validate_skill_package_with_limits(&child_path, limits);
        report.packages_checked += 1;
        report.total_body_bytes = report
            .total_body_bytes
            .saturating_add(pkg_report.body_bytes);
        report
            .diagnostics
            .extend(pkg_report.diagnostics.iter().cloned());

        if let Some(ref name) = pkg_report.skill_name {
            if let Some(existing_path) = seen_names.get(name) {
                report.diagnostics.push(SkillDiagnostic {
                    code: "duplicate_skill_name".to_string(),
                    severity: SkillDiagnosticSeverity::Error,
                    skill_name: Some(name.clone()),
                    path: child_path.clone(),
                    message: format!(
                        "duplicate skill name '{name}' conflicts between '{}' and '{}'",
                        existing_path.display(),
                        child_path.display()
                    ),
                    byte_count: None,
                });
            } else {
                seen_names.insert(name.clone(), child_path);
            }
        }
        report.packages.push(pkg_report);
    }
}

fn finalize_directory_lint_report(
    report: &mut SkillsDirectoryLintReport,
    root_path: &Path,
    limits: &SkillLintLimits,
) {
    if report.total_body_bytes > limits.max_total_warn_bytes {
        report.diagnostics.push(SkillDiagnostic {
            code: "total_prompt_budget_exceeded".to_string(),
            severity: SkillDiagnosticSeverity::Warning,
            skill_name: None,
            path: root_path.to_path_buf(),
            message: format!(
                "combined skill bodies total {} bytes (warning budget: {} bytes)",
                report.total_body_bytes, limits.max_total_warn_bytes
            ),
            byte_count: Some(report.total_body_bytes),
        });
    }
    report.valid = !report
        .diagnostics
        .iter()
        .any(|d| d.severity == SkillDiagnosticSeverity::Error);
}

#[derive(Debug, Default)]
struct FrontmatterMeta {
    name: Option<String>,
    description: Option<String>,
}

/// Zero-dependency YAML frontmatter parser handling `---\n...\n---` blocks with `name:` and
/// `description:` (single/double quotes, folded `>` / literal `|` blocks, and indented
/// multiline continuations).
fn parse_frontmatter(raw: &str) -> (FrontmatterMeta, &str) {
    let (_, meta, body) = parse_frontmatter_with_presence(raw);
    (meta, body)
}

fn parse_frontmatter_with_presence(raw: &str) -> (bool, FrontmatterMeta, &str) {
    let input = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let mut offset = 0usize;

    let Some((first_line, next_offset)) = next_line_with_offset(input, offset) else {
        return (false, FrontmatterMeta::default(), input);
    };
    if first_line.trim_end_matches('\r').trim() != "---" {
        return (false, FrontmatterMeta::default(), input);
    }
    offset = next_offset;

    let fm_start = offset;
    let mut fm_end = None;
    let mut body_start = input.len();

    while let Some((line, after_line)) = next_line_with_offset(input, offset) {
        let trimmed = line.trim_end_matches('\r').trim();
        if trimmed == "---" || trimmed == "..." {
            fm_end = Some(offset);
            body_start = after_line;
            break;
        }
        offset = after_line;
    }

    let Some(fm_end) = fm_end else {
        return (false, FrontmatterMeta::default(), input);
    };

    let fm_block = &input[fm_start..fm_end];
    let meta = parse_frontmatter_fields(fm_block);
    let body = input[body_start..].trim_start_matches(['\r', '\n']);
    (true, meta, body)
}

fn next_line_with_offset(s: &str, start: usize) -> Option<(&str, usize)> {
    if start >= s.len() {
        return None;
    }
    match s[start..].find('\n') {
        Some(rel_nl) => {
            let line = &s[start..start + rel_nl];
            Some((line, start + rel_nl + 1))
        }
        None => Some((&s[start..], s.len())),
    }
}

fn parse_frontmatter_fields(block: &str) -> FrontmatterMeta {
    let lines: Vec<&str> = block.lines().map(|l| l.trim_end_matches('\r')).collect();
    let mut meta = FrontmatterMeta::default();
    let mut idx = 0usize;

    while idx < lines.len() {
        let line = lines[idx];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            idx += 1;
            continue;
        }

        // Ignore indented lines that don't belong to a recognized key.
        if line.starts_with(' ') || line.starts_with('\t') {
            idx += 1;
            continue;
        }

        let Some((raw_key, raw_val)) = line.split_once(':') else {
            idx += 1;
            continue;
        };
        let key = raw_key.trim();
        let val = raw_val.trim();
        idx += 1;

        let parsed_value = if is_block_scalar_indicator(val) {
            let folded = val.starts_with('>');
            let mut block_lines = Vec::new();
            while idx < lines.len() {
                let next = lines[idx];
                if next.trim().is_empty() {
                    block_lines.push("");
                    idx += 1;
                } else if next.starts_with(' ') || next.starts_with('\t') {
                    block_lines.push(next);
                    idx += 1;
                } else {
                    break;
                }
            }
            join_block_scalar(&block_lines, folded)
        } else {
            let mut parts = Vec::new();
            if !val.is_empty() {
                parts.push(unquote_yaml_scalar(val));
            }
            while idx < lines.len() {
                let next = lines[idx];
                if next.starts_with(' ') || next.starts_with('\t') {
                    let cont = next.trim();
                    if !cont.is_empty() && !cont.starts_with('#') {
                        parts.push(unquote_yaml_scalar(cont));
                    }
                    idx += 1;
                } else {
                    break;
                }
            }
            parts.join(" ")
        };

        match key {
            "name" => meta.name = Some(parsed_value),
            "description" => meta.description = Some(parsed_value),
            _ => {}
        }
    }

    meta
}

fn is_block_scalar_indicator(val: &str) -> bool {
    matches!(val, ">" | ">-" | ">+" | "|" | "|-" | "|+")
}

fn join_block_scalar(lines: &[&str], folded: bool) -> String {
    let min_indent = lines
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.len() - l.trim_start_matches([' ', '\t']).len())
        .min()
        .unwrap_or(0);

    let stripped: Vec<&str> = lines
        .iter()
        .map(|l| {
            if l.trim().is_empty() {
                ""
            } else {
                &l[min_indent.min(l.len())..]
            }
        })
        .collect();

    if !folded {
        return stripped.join("\n").trim().to_string();
    }

    let mut out = String::new();
    let mut prev_was_blank = false;
    for line in stripped {
        if line.is_empty() {
            if !out.is_empty() {
                prev_was_blank = true;
            }
            continue;
        }
        if !out.is_empty() {
            if prev_was_blank {
                out.push('\n');
            } else {
                out.push(' ');
            }
        }
        out.push_str(line.trim());
        prev_was_blank = false;
    }
    out
}

fn unquote_yaml_scalar(val: &str) -> String {
    if val.len() >= 2 && val.starts_with('"') && val.ends_with('"') {
        let inner = &val[1..val.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('r') => out.push('\r'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(ch);
            }
        }
        out
    } else if val.len() >= 2 && val.starts_with('\'') && val.ends_with('\'') {
        val[1..val.len() - 1].replace("''", "'")
    } else {
        val.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn instructions_ordering_and_agents_precedence_over_claude() {
        let global_dir = tempdir().expect("global tempdir");
        let workspace = tempdir().expect("workspace tempdir");

        // Global: only CLAUDE.md
        fs::write(global_dir.path().join("CLAUDE.md"), "global claude rules").unwrap();

        // Workspace root: both AGENTS.md and CLAUDE.md -> AGENTS.md wins
        fs::write(workspace.path().join("AGENTS.md"), "root agents rules").unwrap();
        fs::write(workspace.path().join("CLAUDE.md"), "root claude ignored").unwrap();

        // Subdirs: deterministic sorted order (alpha before beta), skipped dirs ignored, depth > 4 ignored
        let alpha = workspace.path().join("alpha");
        let beta = workspace.path().join("beta");
        fs::create_dir_all(&alpha).unwrap();
        fs::create_dir_all(&beta).unwrap();
        fs::write(alpha.join("CLAUDE.md"), "alpha claude").unwrap();
        fs::write(beta.join("AGENTS.md"), "beta agents").unwrap();

        // Skipped directories
        for skipped in SKIPPED_DIRS {
            let skip_dir = workspace.path().join(skipped);
            fs::create_dir_all(&skip_dir).unwrap();
            fs::write(skip_dir.join("AGENTS.md"), "should be skipped").unwrap();
        }

        // Depth 4 included, depth 5 skipped
        let depth4 = workspace.path().join("d1").join("d2").join("d3").join("d4");
        let depth5 = depth4.join("d5");
        fs::create_dir_all(&depth5).unwrap();
        fs::write(depth4.join("AGENTS.md"), "depth 4 included").unwrap();
        fs::write(depth5.join("AGENTS.md"), "depth 5 ignored").unwrap();

        let report =
            discover_workspace_instructions(workspace.path(), Some(global_dir.path()), 64 * 1024);

        assert!(!report.truncated);
        let summary: Vec<(&str, &str, &str)> = report
            .entries
            .iter()
            .map(|e| (e.scope.as_str(), e.filename.as_str(), e.content.as_str()))
            .collect();

        assert_eq!(
            summary,
            vec![
                ("global", "CLAUDE.md", "global claude rules"),
                ("workspace", "AGENTS.md", "root agents rules"),
                ("subdir", "CLAUDE.md", "alpha claude"),
                ("subdir", "AGENTS.md", "beta agents"),
                ("subdir", "AGENTS.md", "depth 4 included"),
            ]
        );
        assert!(report.combined_prompt.contains("global claude rules"));
        assert!(report.combined_prompt.contains("root agents rules"));
        assert!(!report.combined_prompt.contains("root claude ignored"));
        assert!(!report.combined_prompt.contains("should be skipped"));
        assert!(!report.combined_prompt.contains("depth 5 ignored"));
    }

    #[test]
    fn instructions_utf8_safe_truncation() {
        let workspace = tempdir().expect("workspace tempdir");
        // Each Chinese character is 3 UTF-8 bytes: "你好世界测试" = 18 bytes.
        fs::write(workspace.path().join("AGENTS.md"), "你好世界测试").unwrap();

        // 10 bytes falls inside the 4th character ("界"), so it must truncate cleanly to 9 bytes ("你好世").
        let report = discover_workspace_instructions(workspace.path(), None, 10);

        assert!(report.truncated);
        assert_eq!(report.entries.len(), 1);
        assert!(report.entries[0].truncated);
        assert_eq!(report.entries[0].content, "你好世");
        assert_eq!(report.total_bytes, 9);
        assert!(report.total_bytes <= 10);
    }

    #[test]
    fn skills_frontmatter_override_catalog_and_body_read() {
        let global_dir = tempdir().expect("global tempdir");
        let workspace = tempdir().expect("workspace tempdir");

        // Global skill with single-quoted description
        let global_skill_dir = global_dir.path().join("skills").join("deploy");
        fs::create_dir_all(&global_skill_dir).unwrap();
        fs::write(
            global_skill_dir.join("SKILL.md"),
            "---\nname: deploy\ndescription: 'Global ''deploy'' helper'\n---\n\nGlobal body",
        )
        .unwrap();

        // Global-only skill with folded multiline description and fallback directory name
        let global_lint_dir = global_dir.path().join("skills").join("lint-check");
        fs::create_dir_all(&global_lint_dir).unwrap();
        fs::write(
            global_lint_dir.join("SKILL.md"),
            "---\ndescription: >\n  Run clippy and\n  formatting checks.\n---\n\nLint body 内容测试",
        )
        .unwrap();

        // Workspace .agents/skills overrides global `deploy`
        let agents_deploy_dir = workspace
            .path()
            .join(".agents")
            .join("skills")
            .join("deploy");
        fs::create_dir_all(&agents_deploy_dir).unwrap();
        fs::write(
            agents_deploy_dir.join("SKILL.md"),
            "---\nname: \"deploy\"\ndescription: \"Agents deploy override\"\n---\n\nAgents body",
        )
        .unwrap();

        // Workspace .soma/skills overrides .agents/skills `deploy`
        let soma_deploy_dir = workspace.path().join(".soma").join("skills").join("deploy");
        fs::create_dir_all(&soma_deploy_dir).unwrap();
        fs::write(
            soma_deploy_dir.join("SKILL.md"),
            "---\nname: deploy\ndescription: \"Soma \\\"final\\\" override\"\n---\n\nSoma final body",
        )
        .unwrap();

        let skills = discover_skills(workspace.path(), Some(global_dir.path()));
        assert_eq!(skills.len(), 2);

        let deploy = skills.iter().find(|s| s.name == "deploy").unwrap();
        assert_eq!(deploy.scope, "workspace");
        assert_eq!(deploy.description, "Soma \"final\" override");
        assert_eq!(deploy.path, soma_deploy_dir.join("SKILL.md"));

        let lint = skills.iter().find(|s| s.name == "lint-check").unwrap();
        assert_eq!(lint.scope, "global");
        assert_eq!(lint.description, "Run clippy and formatting checks.");

        let catalog = render_skills_catalog_prompt(&skills);
        assert!(catalog.contains("load_skill"));
        assert!(catalog.contains("- deploy: Soma \"final\" override"));
        assert!(catalog.contains("- lint-check: Run clippy and formatting checks."));

        // Read skill body cleanly with frontmatter stripped
        let body = read_skill_body(&skills, "deploy", 1024).unwrap();
        assert_eq!(body, "Soma final body");

        // UTF-8 safe truncation on read_skill_body ("Lint body 内容测试" -> "Lint body " is 10 bytes, "内" is 3 bytes)
        let truncated_body = read_skill_body(&skills, "lint-check", 12).unwrap();
        assert_eq!(truncated_body, "Lint body ");

        // Unknown skill returns error
        assert!(read_skill_body(&skills, "missing", 1024).is_err());
    }

    #[test]
    fn read_skill_body_rejects_path_traversal() {
        let temp = tempdir().expect("tempdir");
        let skills_base = temp.path().join("skills").join("safe-skill");
        fs::create_dir_all(&skills_base).unwrap();

        let outside_secret = temp.path().join("secret.md");
        fs::write(&outside_secret, "TOP SECRET").unwrap();

        let malicious_entry = SkillIndexEntry {
            name: "evil".to_string(),
            description: "traversal test".to_string(),
            scope: "workspace".to_string(),
            path: skills_base.join("..").join("..").join("secret.md"),
            base_dir: skills_base,
        };

        let err = read_skill_body(&[malicious_entry], "evil", 1024)
            .expect_err("path traversal must be rejected");
        assert!(
            err.to_string().contains("escapes base_dir"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn custom_commands_discovery_override_and_expansion() {
        let global_dir = tempdir().expect("global tempdir");
        let workspace = tempdir().expect("workspace tempdir");

        let global_cmds = global_dir.path().join("commands");
        let ws_cmds = workspace.path().join(".soma").join("commands");
        fs::create_dir_all(&global_cmds).unwrap();
        fs::create_dir_all(&ws_cmds).unwrap();

        fs::write(
            global_cmds.join("review.md"),
            "---\ndescription: Global review\n---\n\nReview globally: $ARGUMENTS",
        )
        .unwrap();
        fs::write(
            global_cmds.join("summary.md"),
            "Summarize the recent changes.",
        )
        .unwrap();
        fs::write(
            ws_cmds.join("review.md"),
            "---\ndescription: Workspace review\n---\n\nReview workspace: $ARGUMENTS",
        )
        .unwrap();
        // Non-.md files should be ignored
        fs::write(ws_cmds.join("ignore.txt"), "ignored").unwrap();

        let commands = discover_custom_commands(workspace.path(), Some(global_dir.path()));
        assert_eq!(commands.len(), 2);

        let review = commands.iter().find(|c| c.name == "review").unwrap();
        assert_eq!(review.scope, "workspace");
        assert_eq!(review.description, "Workspace review");
        assert_eq!(
            expand_custom_command(review, "  crates/soma-core  "),
            "Review workspace: crates/soma-core"
        );

        let summary = commands.iter().find(|c| c.name == "summary").unwrap();
        assert_eq!(summary.scope, "global");
        assert_eq!(summary.description, "");
        assert_eq!(
            expand_custom_command(summary, "  focus on tests "),
            "Summarize the recent changes.\n\nfocus on tests"
        );
        assert_eq!(
            expand_custom_command(summary, "   "),
            "Summarize the recent changes."
        );
    }
}
