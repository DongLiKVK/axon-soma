use super::git_ops::workspace_git;
use super::*;
use crate::SomaError;
use std::fs;

fn workspace(name: &str) -> LocalWorkspaceOps {
    let path = std::env::temp_dir().join(format!("soma-w2-{name}-{}", std::process::id()));
    fs::create_dir(&path).unwrap();
    LocalWorkspaceOps::new(path).unwrap()
}

#[test]
fn apply_only_confirmed_owned_files() {
    let ops = workspace("apply");
    let root = ops.workspace_root();
    let source = root.join("source");
    fs::create_dir_all(source.join("src")).unwrap();
    fs::write(source.join("src/new.rs"), "new").unwrap();
    fs::write(source.join("other"), "ignored").unwrap();
    fs::write(root.join("file"), "before").unwrap();
    fs::write(source.join("file"), "after").unwrap();
    let mut req = ApplyWorktreeRequest {
        worktree_path: source.display().to_string(),
        owned_files: vec!["file".into(), "src/new.rs".into()],
        confirmed: false,
    };
    let preview = ops.apply_worktree_files(&req).unwrap();
    assert_eq!(preview.status, "preview");
    assert!(preview.diff_preview.unwrap().contains("after"));
    assert_eq!(fs::read_to_string(root.join("file")).unwrap(), "before");
    assert!(!root.join("src").exists());
    req.confirmed = true;
    req.owned_files.push("../evil.rs".into());
    assert!(ops.apply_worktree_files(&req).is_err());
    assert!(!root.join("src").exists());
    req.owned_files.pop();
    assert_eq!(ops.apply_worktree_files(&req).unwrap().status, "applied");
    assert_eq!(fs::read_to_string(root.join("file")).unwrap(), "after");
    assert_eq!(fs::read_to_string(root.join("src/new.rs")).unwrap(), "new");
    assert!(!root.join("other").exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn commit_requires_confirmation() {
    let ops = workspace("commit");
    let root = ops.workspace_root();
    workspace_git(&root, &["init"]).unwrap();
    workspace_git(&root, &["config", "user.name", "Test"]).unwrap();
    workspace_git(&root, &["config", "user.email", "test@example.org"]).unwrap();
    assert!(ops.git_review_diff().unwrap().clean);
    workspace_git(&root, &["commit", "--allow-empty", "-m", "initial"]).unwrap();
    let before = ops.git_review_diff().unwrap().head_sha;
    fs::write(root.join("file"), "first").unwrap();
    let mut req = GitCommitRequest {
        message: "add file".into(),
        files: vec!["file".into()],
        confirmed: false,
    };
    assert_eq!(ops.git_commit_confirmed(&req).unwrap().status, "preview");
    assert_eq!(ops.git_review_diff().unwrap().head_sha, before);
    assert!(
        workspace_git(&root, &["diff", "--cached"])
            .unwrap()
            .is_empty()
    );
    req.confirmed = true;
    let result = ops.git_commit_confirmed(&req).unwrap();
    let after = ops.git_review_diff().unwrap().head_sha;
    assert_ne!(before, after);
    assert_eq!(result.status, "committed");
    assert_eq!(result.commit_sha, Some(after));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn draft_is_local_even_when_confirmed() {
    let ops = workspace("draft");
    let root = ops.workspace_root();
    workspace_git(&root, &["init"]).unwrap();
    fs::write(root.join("changed file.rs"), "change").unwrap();
    let draft = ops
        .build_pr_draft(&PrDraftRequest {
            base_branch: None,
            title: None,
            confirmed: true,
        })
        .unwrap();
    assert!(!draft.push_executed);
    assert_eq!(draft.base_branch, "main");
    assert!(draft.body_markdown.contains("changed file.rs"));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn git_review_diff_non_git_workspace_returns_clean_not_git() {
    let ops = workspace("non-git");
    let root = ops.workspace_root();
    let status = ops.git_review_diff().unwrap();
    assert!(!status.is_git);
    assert!(status.clean);
    assert!(status.branch.is_empty());
    assert!(status.head_sha.is_empty());
    assert!(status.changed_files.is_empty());
    assert!(status.diff_text.is_empty());
    assert!(status.parsed_files.is_empty());
    let err_status = ops.exec_git_status().unwrap_err().to_string();
    assert!(err_status.contains("not a git repository"));
    let err_diff = ops
        .exec_git_diff(&serde_json::json!({}))
        .unwrap_err()
        .to_string();
    assert!(err_diff.contains("not a git repository"));
    let err_commit = ops
        .git_commit_confirmed(&GitCommitRequest {
            message: "msg".into(),
            files: vec![],
            confirmed: false,
        })
        .unwrap_err();
    assert!(matches!(err_commit, SomaError::InvalidRequest(_)));
    let err_pr = ops
        .build_pr_draft(&PrDraftRequest {
            base_branch: None,
            title: None,
            confirmed: false,
        })
        .unwrap_err();
    assert!(matches!(err_pr, SomaError::InvalidRequest(_)));
    fs::remove_dir_all(root).unwrap();
}
