use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::SomaError;

use super::frontmatter::parse_frontmatter;
use super::types::{CustomCommandEntry, SkillIndexEntry};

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
pub(super) fn truncate_utf8(s: &str, max_bytes: usize) -> (&str, bool) {
    if s.len() <= max_bytes {
        return (s, false);
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    (&s[..end], true)
}

pub(super) fn contains_parent_dir_component(path: &Path) -> bool {
    path.components().any(|c| matches!(c, Component::ParentDir))
}

pub(crate) fn contains_traversal_token(value: &str) -> bool {
    value.contains("..") || value.contains('/') || value.contains('\\') || value.contains('\0')
}
