use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use super::catalog::contains_parent_dir_component;
use super::package_lint::validate_skill_package_with_limits;
use super::types::{
    MAX_SKILL_SYMLINK_CHECK_DEPTH, SKIPPED_DIRS, SkillDiagnostic, SkillDiagnosticSeverity,
    SkillLintLimits, SkillsDirectoryLintReport,
};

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

pub(super) fn check_nested_symlink_escapes(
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
