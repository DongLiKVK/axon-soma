use std::fs;
use std::path::Path;

use super::catalog::{contains_parent_dir_component, contains_traversal_token};
use super::directory_lint::check_nested_symlink_escapes;
use super::frontmatter::parse_frontmatter_with_presence;
use super::types::{
    MAX_SKILL_NAME_BYTES, SkillDiagnostic, SkillDiagnosticSeverity, SkillLintLimits,
    SkillValidationReport,
};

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
