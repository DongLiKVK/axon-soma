//! Multi-level instructions, `SKILL.md` progressive discovery, and custom `/commands` expansion
//! for Harness v3.

mod catalog;
mod directory_lint;
mod frontmatter;
mod instructions;
mod package_lint;
mod types;

#[cfg(test)]
mod tests;

pub(crate) use catalog::contains_traversal_token;
pub use catalog::{
    discover_custom_commands, discover_skills, expand_custom_command, read_skill_body,
    render_skills_catalog_prompt,
};
pub use directory_lint::{
    lint_skills_directory, lint_skills_directory_with_limits, lint_workspace_skills,
};
pub use instructions::discover_workspace_instructions;
pub use package_lint::{validate_skill_package, validate_skill_package_with_limits};
pub use types::{
    CustomCommandEntry, DEFAULT_SKILL_BODY_ERROR_BYTES, DEFAULT_SKILL_BODY_WARN_BYTES,
    DEFAULT_SKILL_DESC_WARN_BYTES, DEFAULT_SKILLS_TOTAL_WARN_BYTES, SkillDiagnostic,
    SkillDiagnosticSeverity, SkillIndexEntry, SkillLintLimits, SkillValidationReport,
    SkillsDirectoryLintReport, WorkspaceInstructionEntry, WorkspaceInstructionsReport,
};
