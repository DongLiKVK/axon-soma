use std::fs;

use super::types::SKIPPED_DIRS;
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
