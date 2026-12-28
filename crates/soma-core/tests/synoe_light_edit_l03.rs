#![forbid(unsafe_code)]

#[path = "../src/synoe_light_edit.rs"]
mod synoe_light_edit;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use axon_protocol::sha256_hex;
use synoe_light_edit::{
    BatchItemStatus, EditAuthorization, ExternalState, ExternalWriteStatus, FaultHook, FaultPoint,
    FileEditRequest, FileState, GitExpectedPostState, GitOpOutcome, GitOpsAdapter,
    InMemoryIntentSink, LightEditError, LightEditOutcome, NoopFaultHook, ObservedStatus,
    OperationContext, OperationIntent, OperationIntentSink, OperationKind, OperationObserved,
    OperationRecord, OperationState, OperationTarget, UndoOutcome, VerificationClass,
    VerificationContext, VerificationScope, apply_file_batch, apply_file_delete, apply_file_edit,
    can_safely_retry, canonicalize_workspace_path, guard_replay, undo_file_edit,
    verify_unclosed_operations,
};
use tempfile::TempDir;

/// File-backed test fixture simulating persistent control-store intent logs across restarts.
#[derive(Debug)]
struct FileBackedIntentSink {
    path: PathBuf,
    guard: Mutex<()>,
}

impl FileBackedIntentSink {
    fn open(path: PathBuf) -> Self {
        Self {
            path,
            guard: Mutex::new(()),
        }
    }

    fn load_map(&self) -> Result<BTreeMap<String, OperationRecord>, String> {
        if !self.path.exists() {
            return Ok(BTreeMap::new());
        }
        let raw = fs::read_to_string(&self.path).map_err(|e| e.to_string())?;
        serde_json::from_str(&raw).map_err(|e| e.to_string())
    }

    fn save_map(&self, map: &BTreeMap<String, OperationRecord>) -> Result<(), String> {
        let raw = serde_json::to_string_pretty(map).map_err(|e| e.to_string())?;
        fs::write(&self.path, raw).map_err(|e| e.to_string())
    }
}

impl OperationIntentSink for FileBackedIntentSink {
    fn submit_intent(&self, intent: &OperationIntent) -> Result<(), String> {
        let _lock = self.guard.lock().expect("lock");
        let mut map = self.load_map()?;
        if map.contains_key(&intent.op_id) {
            return Err(format!("duplicate op_id `{}`", intent.op_id));
        }
        map.insert(
            intent.op_id.clone(),
            OperationRecord {
                intent: intent.clone(),
                observed: None,
            },
        );
        self.save_map(&map)
    }

    fn record_observed(&self, observed: &OperationObserved) -> Result<(), String> {
        let _lock = self.guard.lock().expect("lock");
        let mut map = self.load_map()?;
        let rec = map
            .get_mut(&observed.op_id)
            .ok_or_else(|| format!("unknown op_id `{}`", observed.op_id))?;
        rec.observed = Some(observed.clone());
        self.save_map(&map)
    }

    fn list_unclosed_intents(
        &self,
        scope: &VerificationScope,
    ) -> Result<Vec<OperationIntent>, String> {
        let _lock = self.guard.lock().expect("lock");
        let map = self.load_map()?;
        let mut out: Vec<OperationIntent> = map
            .values()
            .filter(|r| r.observed.is_none() && scope.matches(&r.intent.context))
            .map(|r| r.intent.clone())
            .collect();
        out.sort_by_key(|i| i.seq);
        Ok(out)
    }

    fn get_record(&self, op_id: &str) -> Result<Option<OperationRecord>, String> {
        let _lock = self.guard.lock().expect("lock");
        Ok(self.load_map()?.get(op_id).cloned())
    }
}

#[derive(Debug)]
struct FailingSubmitSink;

impl OperationIntentSink for FailingSubmitSink {
    fn submit_intent(&self, _intent: &OperationIntent) -> Result<(), String> {
        Err("simulated control store write failure".to_string())
    }

    fn record_observed(&self, _observed: &OperationObserved) -> Result<(), String> {
        Err("simulated control store write failure".to_string())
    }

    fn list_unclosed_intents(
        &self,
        _scope: &VerificationScope,
    ) -> Result<Vec<OperationIntent>, String> {
        Err("simulated control store read failure".to_string())
    }

    fn get_record(&self, _op_id: &str) -> Result<Option<OperationRecord>, String> {
        Err("simulated control store read failure".to_string())
    }
}

type IntentHookFn = Box<dyn Fn(&OperationIntent) -> Result<(), String> + Send + Sync>;
type TempHookFn = Box<dyn Fn(&OperationIntent, &Path) -> Result<(), String> + Send + Sync>;

#[derive(Default)]
struct ClosureFaultHook {
    before_write: Option<IntentHookFn>,
    after_temp_write: Option<TempHookFn>,
    after_write_before_receipt: Option<IntentHookFn>,
}

impl FaultHook for ClosureFaultHook {
    fn before_write(&self, intent: &OperationIntent) -> Result<(), String> {
        if let Some(ref f) = self.before_write {
            f(intent)
        } else {
            Ok(())
        }
    }

    fn after_temp_write(&self, intent: &OperationIntent, temp_path: &Path) -> Result<(), String> {
        if let Some(ref f) = self.after_temp_write {
            f(intent, temp_path)
        } else {
            Ok(())
        }
    }

    fn after_write_before_receipt(&self, intent: &OperationIntent) -> Result<(), String> {
        if let Some(ref f) = self.after_write_before_receipt {
            f(intent)
        } else {
            Ok(())
        }
    }
}

fn sample_ctx(auth_version: u64) -> OperationContext {
    OperationContext {
        project_id: "proj-synoe".to_string(),
        worktree_id: "wt-s03".to_string(),
        task_id: "task-l03".to_string(),
        attempt_id: "att-1".to_string(),
        epoch: 7,
        auth_version,
    }
}

fn init_temp_git_repo() -> (TempDir, String) {
    let dir = TempDir::new().expect("tempdir");
    let root = dir.path();
    git_ok(root, &["init", "-b", "main"]);
    git_ok(root, &["config", "user.name", "Synoe Test"]);
    git_ok(
        root,
        &["config", "user.email", "synoe-test@example.invalid"],
    );
    fs::write(root.join("button.txt"), b"Save\n").expect("write");
    git_ok(root, &["add", "button.txt"]);
    git_ok(root, &["commit", "-m", "chore: initial"]);
    let head = git_ok(root, &["rev-parse", "HEAD"]);
    (dir, head)
}

fn git_ok(root: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
fn preview_only_never_writes_or_submits_intent() {
    let dir = TempDir::new().expect("tempdir");
    let target = dir.path().join("button.rs");
    let original = b"const LABEL: &str = \"Save\";\n";
    let updated = b"const LABEL: &str = \"Save Draft\";\n";
    fs::write(&target, original).expect("seed");

    let sink = InMemoryIntentSink::new();
    let req = FileEditRequest {
        context: sample_ctx(1),
        workspace_root: dir.path().to_path_buf(),
        rel_path: "button.rs".to_string(),
        new_bytes: updated.to_vec(),
        expected_pre_sha256: Some(sha256_hex(original)),
        authorization: EditAuthorization::PreviewOnly,
        op_id: None,
        seq: 1,
        batch_id: None,
        batch_index: 0,
        batch_total: 1,
    };

    let outcome = apply_file_edit(&sink, &req, &NoopFaultHook).expect("preview");
    match outcome {
        LightEditOutcome::PatchPresented {
            rel_path,
            pre_sha256,
            expected_post_sha256,
            unified_diff,
            written,
        } => {
            assert_eq!(rel_path, "button.rs");
            assert_eq!(pre_sha256, Some(sha256_hex(original)));
            assert_eq!(expected_post_sha256, sha256_hex(updated));
            assert!(unified_diff.contains("-const LABEL: &str = \"Save\";"));
            assert!(unified_diff.contains("+const LABEL: &str = \"Save Draft\";"));
            assert!(!written);
        }
        other => panic!("expected PatchPresented, got {other:?}"),
    }
    assert_eq!(fs::read(&target).expect("read"), original);
    assert!(sink.all_records().is_empty());

    // Preview-only delete also must not write or submit intents.
    let del_outcome = apply_file_delete(
        &sink,
        &sample_ctx(1),
        dir.path(),
        "button.rs",
        &sha256_hex(original),
        EditAuthorization::PreviewOnly,
        2,
        &NoopFaultHook,
    )
    .expect("preview delete");
    assert!(matches!(
        del_outcome,
        LightEditOutcome::PatchPresented { written: false, .. }
    ));
    assert!(target.exists());
    assert!(sink.all_records().is_empty());

    // Auth version mismatch must fail closed.
    let mut bad_auth_req = req;
    bad_auth_req.authorization = EditAuthorization::DirectEdit { auth_version: 99 };
    let err = apply_file_edit(&sink, &bad_auth_req, &NoopFaultHook).expect_err("auth mismatch");
    assert!(matches!(err, LightEditError::AuthorizationRequired { .. }));
    assert_eq!(fs::read(&target).expect("read"), original);
    assert!(sink.all_records().is_empty());
}

#[test]
fn path_escape_and_git_metadata_rejections() {
    let ws = TempDir::new().expect("ws");
    let outside = TempDir::new().expect("outside");
    fs::create_dir_all(ws.path().join(".git")).expect("mkdir .git");
    fs::create_dir_all(ws.path().join("src/ui")).expect("mkdir src/ui");
    fs::write(outside.path().join("secret.txt"), b"nope").expect("secret");
    fs::write(ws.path().join(".git/config"), b"[core]\n").expect("git config");

    // Valid nested path normalizes to forward slashes.
    let ok = canonicalize_workspace_path(ws.path(), r"src\ui\button.rs").expect("valid path");
    assert_eq!(ok.rel_path, "src/ui/button.rs");

    let escape_cases = [
        "../outside.txt",
        "src/../../outside.txt",
        "/etc/passwd",
        r"\Windows\System32\cmd.exe",
        r"\\server\share\file.txt",
        r"//server/share/file.txt",
        r"\??\C:\temp\a.txt",
    ];
    for case in escape_cases {
        let err = canonicalize_workspace_path(ws.path(), case)
            .expect_err(&format!("expected escape error for `{case}`"));
        assert!(
            matches!(err, LightEditError::PathEscapesWorkspace { .. }),
            "case `{case}` returned {err:?}"
        );
    }

    let invalid_cases = [
        "",
        ".",
        "src/a\0b.rs",
        "foo.txt:ads_stream",
        r"C:\abs\file.txt",
        "CON",
        "src/nul.txt",
        "src/CON .txt",
        "src/trailing.",
        "src/trailing ",
    ];
    for case in invalid_cases {
        let err = canonicalize_workspace_path(ws.path(), case)
            .expect_err(&format!("expected invalid path error for `{case}`"));
        assert!(
            matches!(err, LightEditError::InvalidPath { .. }),
            "case `{case}` returned {err:?}"
        );
    }

    for git_case in [
        ".git/config",
        ".GIT/HEAD",
        r".git\hooks\pre-commit",
        "sub/.git/config",
        "vendor/mod/.GIT/HEAD",
    ] {
        let err = canonicalize_workspace_path(ws.path(), git_case)
            .expect_err(&format!("expected .git forbidden for `{git_case}`"));
        assert!(
            matches!(err, LightEditError::GitMetadataPathForbidden { .. }),
            "case `{git_case}` returned {err:?}"
        );
    }

    #[cfg(windows)]
    {
        fs::create_dir_all(ws.path().join("sub/.git")).expect("mkdir sub/.git");
        fs::write(ws.path().join("sub/.git/config"), b"[core]\n").expect("sub git config");

        // Directory junction escaping outside workspace must be rejected.
        let escape_link = ws.path().join("link_out");
        let status = Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &escape_link.display().to_string(),
                &outside.path().display().to_string(),
            ])
            .status()
            .expect("spawn mklink");
        if status.success() {
            let err = canonicalize_workspace_path(ws.path(), "link_out/secret.txt")
                .expect_err("junction escape must fail");
            assert!(
                matches!(err, LightEditError::PathEscapesWorkspace { .. }),
                "unexpected error for junction escape: {err:?}"
            );
        }

        // Directory junction pointing inside .git must also be rejected.
        let git_link = ws.path().join("link_git");
        let git_status = Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &git_link.display().to_string(),
                &ws.path().join(".git").display().to_string(),
            ])
            .status()
            .expect("spawn mklink git");
        if git_status.success() {
            let err = canonicalize_workspace_path(ws.path(), "link_git/config")
                .expect_err("junction to .git must fail");
            assert!(
                matches!(err, LightEditError::GitMetadataPathForbidden { .. }),
                "unexpected error for .git junction: {err:?}"
            );
        }

        // Directory junction pointing inside nested sub/.git must also be rejected.
        let sub_git_link = ws.path().join("link_sub_git");
        let sub_git_target = ws.path().join("sub").join(".git");
        let sub_git_status = Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &sub_git_link.display().to_string(),
                &sub_git_target.display().to_string(),
            ])
            .status()
            .expect("spawn mklink sub git");
        assert!(
            sub_git_status.success(),
            "expected mklink /J for sub\\.git to succeed"
        );
        let err = canonicalize_workspace_path(ws.path(), "link_sub_git/config")
            .expect_err("junction to sub/.git must fail");
        assert!(
            matches!(err, LightEditError::GitMetadataPathForbidden { .. }),
            "unexpected error for sub/.git junction: {err:?}"
        );
    }
}

#[test]
fn concurrent_modifications_at_all_stages_preserve_external_changes() {
    let dir = TempDir::new().expect("tempdir");
    let target = dir.path().join("ui.txt");
    let base = b"v1 base\n";
    let external = b"v2 external user edit\n";
    let ai_new = b"v2 ai edit\n";
    fs::write(&target, external).expect("seed external");

    // Stage A: pre-intent conflict.
    let sink = InMemoryIntentSink::new();
    let req = FileEditRequest {
        context: sample_ctx(1),
        workspace_root: dir.path().to_path_buf(),
        rel_path: "ui.txt".to_string(),
        new_bytes: ai_new.to_vec(),
        expected_pre_sha256: Some(sha256_hex(base)),
        authorization: EditAuthorization::DirectEdit { auth_version: 1 },
        op_id: None,
        seq: 1,
        batch_id: None,
        batch_index: 0,
        batch_total: 1,
    };
    let outcome = apply_file_edit(&sink, &req, &NoopFaultHook).expect("conflict outcome");
    assert!(matches!(
        outcome,
        LightEditOutcome::EditConflict {
            op_id: None,
            external_preserved: true,
            ref stopped_stage,
            ..
        } if stopped_stage == "pre_intent_check"
    ));
    assert_eq!(fs::read(&target).expect("read"), external);
    assert!(sink.all_records().is_empty());

    // Stage B: concurrent edit after intent submit, before write.
    fs::write(&target, base).expect("reset base");
    let target_clone = target.clone();
    let hook_b = ClosureFaultHook {
        before_write: Some(Box::new(move |_| {
            fs::write(&target_clone, external).expect("external race");
            Ok(())
        })),
        ..Default::default()
    };
    let outcome_b = apply_file_edit(&sink, &req, &hook_b).expect("recheck conflict");
    match outcome_b {
        LightEditOutcome::EditConflict {
            op_id: Some(ref op_id),
            stopped_stage,
            external_preserved,
            ..
        } => {
            assert_eq!(stopped_stage, "pre_write_recheck");
            assert!(external_preserved);
            let rec = sink.get_record(op_id).expect("get").expect("present");
            assert_eq!(
                rec.observed.expect("observed").status,
                ObservedStatus::Conflict
            );
        }
        other => panic!("expected pre_write_recheck conflict, got {other:?}"),
    }
    assert_eq!(fs::read(&target).expect("read"), external);

    // Stage C: concurrent edit after temp write, before rename. Temp file must be cleaned up.
    fs::write(&target, base).expect("reset base");
    let target_clone = target.clone();
    let hook_c = ClosureFaultHook {
        after_temp_write: Some(Box::new(move |_, tmp| {
            assert!(tmp.exists());
            fs::write(&target_clone, external).expect("external race after temp");
            Ok(())
        })),
        ..Default::default()
    };
    let outcome_c = apply_file_edit(&sink, &req, &hook_c).expect("pre-rename conflict");
    assert!(matches!(
        outcome_c,
        LightEditOutcome::EditConflict {
            op_id: Some(_),
            ref stopped_stage,
            external_preserved: true,
            ..
        } if stopped_stage == "pre_rename_recheck"
    ));
    assert_eq!(fs::read(&target).expect("read"), external);
    let leftovers: Vec<_> = fs::read_dir(dir.path())
        .expect("readdir")
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().contains(".synoe."))
        .collect();
    assert!(
        leftovers.is_empty(),
        "temp files should be cleaned on conflict"
    );
}

#[test]
fn fault_injection_and_four_class_verification_across_restart() {
    let dir = TempDir::new().expect("tempdir");
    let store_path = dir.path().join("intents.json");
    let scope = VerificationScope {
        project_id: Some("proj-synoe".to_string()),
        worktree_id: Some("wt-s03".to_string()),
        task_id: None,
        attempt_id: None,
    };

    // 1) Crash before write -> NotExecuted when old executor dead, Unknown when alive.
    let f1 = dir.path().join("f1.txt");
    let pre1 = b"before-1\n";
    let post1 = b"after-1\n";
    fs::write(&f1, pre1).expect("seed f1");
    {
        let sink = FileBackedIntentSink::open(store_path.clone());
        let hook = ClosureFaultHook {
            before_write: Some(Box::new(|_| Err("crash before write".to_string()))),
            ..Default::default()
        };
        let err = apply_file_edit(
            &sink,
            &FileEditRequest {
                context: sample_ctx(1),
                workspace_root: dir.path().to_path_buf(),
                rel_path: "f1.txt".to_string(),
                new_bytes: post1.to_vec(),
                expected_pre_sha256: Some(sha256_hex(pre1)),
                authorization: EditAuthorization::DirectEdit { auth_version: 1 },
                op_id: Some("op-before".to_string()),
                seq: 1,
                batch_id: None,
                batch_index: 0,
                batch_total: 1,
            },
            &hook,
        )
        .expect_err("fault");
        assert!(matches!(
            err,
            LightEditError::FaultInjected {
                point: FaultPoint::BeforeWrite,
                ..
            }
        ));
    }

    // Restart sink while old_executor_dead = false -> must be Unknown & forbid replay.
    {
        let sink = FileBackedIntentSink::open(store_path.clone());
        let outcomes = verify_unclosed_operations(
            &sink,
            &scope,
            VerificationContext {
                old_executor_dead: false,
                now_ms: 1000,
            },
        )
        .expect("verify live");
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].classification, VerificationClass::Unknown);
        assert!(!outcomes[0].retry_allowed);
        assert!(outcomes[0].requires_manual_reconciliation);
        assert!(!can_safely_retry(&outcomes[0], false));
        assert!(matches!(
            guard_replay(&outcomes[0], false),
            Err(LightEditError::BlindReplayForbidden { .. })
        ));
    }

    // Restart sink with old_executor_dead = true -> NotExecuted & replay allowed.
    {
        let sink = FileBackedIntentSink::open(store_path.clone());
        let outcomes = verify_unclosed_operations(
            &sink,
            &scope,
            VerificationContext {
                old_executor_dead: true,
                now_ms: 1001,
            },
        )
        .expect("verify dead");
        assert_eq!(outcomes[0].classification, VerificationClass::NotExecuted);
        assert!(outcomes[0].retry_allowed);
        assert!(can_safely_retry(&outcomes[0], true));
        guard_replay(&outcomes[0], true).expect("safe retry permitted");
        // Guard still rejects if caller claims old executor might be alive.
        assert!(guard_replay(&outcomes[0], false).is_err());
        // Mark resolved so subsequent cases focus on their own op.
        sink.record_observed(&OperationObserved {
            op_id: "op-before".to_string(),
            status: ObservedStatus::AbortedBeforeWrite,
            actual_post_state: None,
            detail: "closed by test".to_string(),
            observed_at_ms: 1002,
        })
        .expect("close op-before");
    }

    // 2) Crash after temp write before rename -> target unchanged -> NotExecuted.
    let f2 = dir.path().join("f2.txt");
    let pre2 = b"before-2\n";
    let post2 = b"after-2\n";
    fs::write(&f2, pre2).expect("seed f2");
    {
        let sink = FileBackedIntentSink::open(store_path.clone());
        let hook = ClosureFaultHook {
            after_temp_write: Some(Box::new(|_, tmp| {
                assert!(tmp.exists());
                Err("power loss before rename".to_string())
            })),
            ..Default::default()
        };
        let err = apply_file_edit(
            &sink,
            &FileEditRequest {
                context: sample_ctx(1),
                workspace_root: dir.path().to_path_buf(),
                rel_path: "f2.txt".to_string(),
                new_bytes: post2.to_vec(),
                expected_pre_sha256: Some(sha256_hex(pre2)),
                authorization: EditAuthorization::DirectEdit { auth_version: 1 },
                op_id: Some("op-after-temp".to_string()),
                seq: 2,
                batch_id: None,
                batch_index: 0,
                batch_total: 1,
            },
            &hook,
        )
        .expect_err("fault after temp");
        assert!(matches!(
            err,
            LightEditError::FaultInjected {
                point: FaultPoint::AfterTempWrite,
                ..
            }
        ));
        assert_eq!(fs::read(&f2).expect("read"), pre2);
    }
    {
        let sink = FileBackedIntentSink::open(store_path.clone());
        let outcomes = verify_unclosed_operations(
            &sink,
            &scope,
            VerificationContext {
                old_executor_dead: true,
                now_ms: 2000,
            },
        )
        .expect("verify after temp");
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].classification, VerificationClass::NotExecuted);
        guard_replay(&outcomes[0], true).expect("safe retry");
        sink.record_observed(&OperationObserved {
            op_id: "op-after-temp".to_string(),
            status: ObservedStatus::AbortedBeforeWrite,
            actual_post_state: None,
            detail: "closed by test".to_string(),
            observed_at_ms: 2001,
        })
        .expect("close");
    }

    // 3) Crash after rename before receipt -> Executed & backfilled Completed; replay forbidden.
    let f3 = dir.path().join("f3.txt");
    let pre3 = b"before-3\n";
    let post3 = b"after-3\n";
    fs::write(&f3, pre3).expect("seed f3");
    {
        let sink = FileBackedIntentSink::open(store_path.clone());
        let hook = ClosureFaultHook {
            after_write_before_receipt: Some(Box::new(|_| Err("crash before receipt".to_string()))),
            ..Default::default()
        };
        let err = apply_file_edit(
            &sink,
            &FileEditRequest {
                context: sample_ctx(1),
                workspace_root: dir.path().to_path_buf(),
                rel_path: "f3.txt".to_string(),
                new_bytes: post3.to_vec(),
                expected_pre_sha256: Some(sha256_hex(pre3)),
                authorization: EditAuthorization::DirectEdit { auth_version: 1 },
                op_id: Some("op-after-write".to_string()),
                seq: 3,
                batch_id: None,
                batch_index: 0,
                batch_total: 1,
            },
            &hook,
        )
        .expect_err("fault after write");
        assert!(matches!(
            err,
            LightEditError::FaultInjected {
                point: FaultPoint::AfterWriteBeforeReceipt,
                ..
            }
        ));
        assert_eq!(fs::read(&f3).expect("read"), post3);
    }
    {
        let sink = FileBackedIntentSink::open(store_path.clone());
        let outcomes = verify_unclosed_operations(
            &sink,
            &scope,
            VerificationContext {
                old_executor_dead: true,
                now_ms: 3000,
            },
        )
        .expect("verify executed");
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].classification, VerificationClass::Executed);
        assert!(outcomes[0].backfilled_observed);
        assert!(!outcomes[0].retry_allowed);
        assert!(matches!(
            guard_replay(&outcomes[0], true),
            Err(LightEditError::BlindReplayForbidden {
                classification: VerificationClass::Executed,
                ..
            })
        ));
        let rec = sink
            .get_record("op-after-write")
            .expect("get")
            .expect("exists");
        assert_eq!(
            rec.observed.expect("backfilled").status,
            ObservedStatus::BackfilledCompleted
        );
    }

    // 4) Conflict after crash (target modified to third content) -> Conflict, replay forbidden.
    let f4 = dir.path().join("f4.txt");
    let pre4 = b"before-4\n";
    let post4 = b"after-4\n";
    let third4 = b"external-4\n";
    fs::write(&f4, pre4).expect("seed f4");
    {
        let sink = FileBackedIntentSink::open(store_path.clone());
        let hook = ClosureFaultHook {
            before_write: Some(Box::new(|_| Err("crash".to_string()))),
            ..Default::default()
        };
        let _ = apply_file_edit(
            &sink,
            &FileEditRequest {
                context: sample_ctx(1),
                workspace_root: dir.path().to_path_buf(),
                rel_path: "f4.txt".to_string(),
                new_bytes: post4.to_vec(),
                expected_pre_sha256: Some(sha256_hex(pre4)),
                authorization: EditAuthorization::DirectEdit { auth_version: 1 },
                op_id: Some("op-conflict".to_string()),
                seq: 4,
                batch_id: None,
                batch_index: 0,
                batch_total: 1,
            },
            &hook,
        );
        fs::write(&f4, third4).expect("external write");
    }
    {
        let sink = FileBackedIntentSink::open(store_path.clone());
        let outcomes = verify_unclosed_operations(
            &sink,
            &scope,
            VerificationContext {
                old_executor_dead: true,
                now_ms: 4000,
            },
        )
        .expect("verify conflict");
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].classification, VerificationClass::Conflict);
        assert!(!outcomes[0].retry_allowed);
        assert!(outcomes[0].requires_manual_reconciliation);
        assert_eq!(fs::read(&f4).expect("read"), third4);
        assert!(matches!(
            guard_replay(&outcomes[0], true),
            Err(LightEditError::BlindReplayForbidden {
                classification: VerificationClass::Conflict,
                ..
            })
        ));
    }

    // 5) Missing expected digest -> Unknown, replay forbidden.
    {
        let sink = InMemoryIntentSink::new();
        sink.submit_intent(&OperationIntent {
            op_id: "op-missing-digest".to_string(),
            context: sample_ctx(1),
            seq: 5,
            batch_id: None,
            batch_index: 0,
            batch_total: 1,
            kind: OperationKind::FileWrite,
            target: OperationTarget::File {
                workspace_root: dir.path().display().to_string(),
                rel_path: "f4.txt".to_string(),
            },
            pre_state: OperationState::File(FileState::absent()),
            expected_post_state: OperationState::File(FileState {
                existed: true,
                sha256: None,
                len: None,
                readonly: None,
                snapshot_bytes: None,
            }),
            created_at_ms: 5000,
        })
        .expect("submit");
        let outcomes = verify_unclosed_operations(
            &sink,
            &scope,
            VerificationContext {
                old_executor_dead: true,
                now_ms: 5001,
            },
        )
        .expect("verify missing digest");
        assert_eq!(outcomes[0].classification, VerificationClass::Unknown);
        assert!(guard_replay(&outcomes[0], true).is_err());
    }
}

#[test]
fn undo_normal_created_deleted_and_conflict_reverse_diff() {
    let dir = TempDir::new().expect("tempdir");
    let sink = InMemoryIntentSink::new();
    let ctx = sample_ctx(3);

    // 1) Normal modify + preview undo + direct undo.
    let f = dir.path().join("form.rs");
    let orig = b"fn label() -> &'static str { \"Save\" }\n";
    let edited = b"fn label() -> &'static str { \"Save Draft\" }\n";
    fs::write(&f, orig).expect("seed");
    let applied = apply_file_edit(
        &sink,
        &FileEditRequest {
            context: ctx.clone(),
            workspace_root: dir.path().to_path_buf(),
            rel_path: "form.rs".to_string(),
            new_bytes: edited.to_vec(),
            expected_pre_sha256: Some(sha256_hex(orig)),
            authorization: EditAuthorization::DirectEdit { auth_version: 3 },
            op_id: Some("op-edit-1".to_string()),
            seq: 1,
            batch_id: None,
            batch_index: 0,
            batch_total: 1,
        },
        &NoopFaultHook,
    )
    .expect("apply");
    assert!(matches!(applied, LightEditOutcome::EditApplied { .. }));

    let preview_undo = undo_file_edit(
        &sink,
        &ctx,
        dir.path(),
        "op-edit-1",
        EditAuthorization::PreviewOnly,
        2,
        &NoopFaultHook,
    )
    .expect("preview undo");
    assert!(matches!(
        preview_undo,
        UndoOutcome::PreviewOnly { ref reverse_unified_diff, .. }
            if reverse_unified_diff.contains("-fn label() -> &'static str { \"Save Draft\" }")
    ));
    assert_eq!(fs::read(&f).expect("still edited"), edited);

    let undone = undo_file_edit(
        &sink,
        &ctx,
        dir.path(),
        "op-edit-1",
        EditAuthorization::DirectEdit { auth_version: 3 },
        2,
        &NoopFaultHook,
    )
    .expect("undo");
    assert!(matches!(
        undone,
        UndoOutcome::Undone {
            restored_existed: true,
            ref restored_sha256,
            ..
        } if restored_sha256.as_deref() == Some(sha256_hex(orig).as_str())
    ));
    assert_eq!(fs::read(&f).expect("restored"), orig);

    // 2) Undo of newly created file removes it.
    let created = dir.path().join("new_note.md");
    apply_file_edit(
        &sink,
        &FileEditRequest {
            context: ctx.clone(),
            workspace_root: dir.path().to_path_buf(),
            rel_path: "new_note.md".to_string(),
            new_bytes: b"hello\n".to_vec(),
            expected_pre_sha256: None,
            authorization: EditAuthorization::DirectEdit { auth_version: 3 },
            op_id: Some("op-create-1".to_string()),
            seq: 3,
            batch_id: None,
            batch_index: 0,
            batch_total: 1,
        },
        &NoopFaultHook,
    )
    .expect("create");
    assert!(created.exists());
    let undone_create = undo_file_edit(
        &sink,
        &ctx,
        dir.path(),
        "op-create-1",
        EditAuthorization::DirectEdit { auth_version: 3 },
        4,
        &NoopFaultHook,
    )
    .expect("undo create");
    assert!(matches!(
        undone_create,
        UndoOutcome::Undone {
            restored_existed: false,
            restored_sha256: None,
            ..
        }
    ));
    assert!(!created.exists());

    // 3) Undo conflict when external user edited after AI write -> preserve external + reverse diff.
    apply_file_edit(
        &sink,
        &FileEditRequest {
            context: ctx.clone(),
            workspace_root: dir.path().to_path_buf(),
            rel_path: "form.rs".to_string(),
            new_bytes: edited.to_vec(),
            expected_pre_sha256: Some(sha256_hex(orig)),
            authorization: EditAuthorization::DirectEdit { auth_version: 3 },
            op_id: Some("op-edit-2".to_string()),
            seq: 5,
            batch_id: None,
            batch_index: 0,
            batch_total: 1,
        },
        &NoopFaultHook,
    )
    .expect("apply 2");
    let external = b"fn label() -> &'static str { \"User Custom\" }\n";
    fs::write(&f, external).expect("external modify");
    let conflict = undo_file_edit(
        &sink,
        &ctx,
        dir.path(),
        "op-edit-2",
        EditAuthorization::DirectEdit { auth_version: 3 },
        6,
        &NoopFaultHook,
    )
    .expect("undo conflict");
    match conflict {
        UndoOutcome::Conflict {
            reverse_unified_diff,
            external_preserved,
            ..
        } => {
            assert!(external_preserved);
            assert!(reverse_unified_diff.contains("User Custom"));
            assert!(reverse_unified_diff.contains("\"Save\""));
        }
        other => panic!("expected UndoOutcome::Conflict, got {other:?}"),
    }
    assert_eq!(fs::read(&f).expect("preserved"), external);

    // 4) Delete + undo restores deleted file.
    let del_res = apply_file_delete(
        &sink,
        &ctx,
        dir.path(),
        "form.rs",
        &sha256_hex(external),
        EditAuthorization::DirectEdit { auth_version: 3 },
        7,
        &NoopFaultHook,
    )
    .expect("delete");
    let del_op_id = match del_res {
        LightEditOutcome::EditApplied { op_id, .. } => op_id,
        other => panic!("expected EditApplied delete, got {other:?}"),
    };
    assert!(!f.exists());
    let undo_del = undo_file_edit(
        &sink,
        &ctx,
        dir.path(),
        &del_op_id,
        EditAuthorization::DirectEdit { auth_version: 3 },
        8,
        &NoopFaultHook,
    )
    .expect("undo delete");
    assert!(matches!(undo_del, UndoOutcome::Undone { .. }));
    assert_eq!(fs::read(&f).expect("restored deleted"), external);
}

#[test]
fn multi_file_batch_stops_on_conflict_without_rollback() {
    let dir = TempDir::new().expect("tempdir");
    fs::write(dir.path().join("a.txt"), b"a0\n").expect("a");
    fs::write(dir.path().join("b.txt"), b"b-external\n").expect("b");
    fs::write(dir.path().join("c.txt"), b"c0\n").expect("c");

    let sink = InMemoryIntentSink::new();
    let ctx = sample_ctx(1);
    let requests = vec![
        FileEditRequest {
            context: ctx.clone(),
            workspace_root: dir.path().to_path_buf(),
            rel_path: "a.txt".to_string(),
            new_bytes: b"a1\n".to_vec(),
            expected_pre_sha256: Some(sha256_hex(b"a0\n")),
            authorization: EditAuthorization::DirectEdit { auth_version: 1 },
            op_id: None,
            seq: 0,
            batch_id: None,
            batch_index: 0,
            batch_total: 0,
        },
        FileEditRequest {
            context: ctx.clone(),
            workspace_root: dir.path().to_path_buf(),
            rel_path: "b.txt".to_string(),
            new_bytes: b"b1\n".to_vec(),
            expected_pre_sha256: Some(sha256_hex(b"b0\n")), // stale!
            authorization: EditAuthorization::DirectEdit { auth_version: 1 },
            op_id: None,
            seq: 0,
            batch_id: None,
            batch_index: 0,
            batch_total: 0,
        },
        FileEditRequest {
            context: ctx,
            workspace_root: dir.path().to_path_buf(),
            rel_path: "c.txt".to_string(),
            new_bytes: b"c1\n".to_vec(),
            expected_pre_sha256: Some(sha256_hex(b"c0\n")),
            authorization: EditAuthorization::DirectEdit { auth_version: 1 },
            op_id: None,
            seq: 0,
            batch_id: None,
            batch_index: 0,
            batch_total: 0,
        },
    ];

    let batch = apply_file_batch(&sink, "batch-l03", 10, &requests, &NoopFaultHook);
    assert_eq!(batch.batch_id, "batch-l03");
    assert_eq!(batch.stopped_at_index, Some(1));
    assert_eq!(batch.items.len(), 3);
    assert_eq!(batch.items[0].status, BatchItemStatus::Applied);
    assert_eq!(batch.items[0].seq, 10);
    assert_eq!(batch.items[1].status, BatchItemStatus::Conflict);
    assert_eq!(batch.items[1].seq, 11);
    assert_eq!(batch.items[2].status, BatchItemStatus::NotStarted);
    assert_eq!(batch.items[2].seq, 12);

    // Completed item stays applied (no silent rollback), conflicted external preserved, c untouched.
    assert_eq!(fs::read(dir.path().join("a.txt")).expect("a"), b"a1\n");
    assert_eq!(
        fs::read(dir.path().join("b.txt")).expect("b"),
        b"b-external\n"
    );
    assert_eq!(fs::read(dir.path().join("c.txt")).expect("c"), b"c0\n");

    let op0 = batch.items[0].op_id.as_ref().expect("op0");
    let rec0 = sink.get_record(op0).expect("get").expect("exists");
    assert_eq!(rec0.intent.batch_id.as_deref(), Some("batch-l03"));
    assert_eq!(rec0.intent.batch_index, 0);
    assert_eq!(rec0.intent.batch_total, 3);
}

#[test]
fn fail_closed_when_intent_submit_fails() {
    let dir = TempDir::new().expect("tempdir");
    let f = dir.path().join("safe.txt");
    fs::write(&f, b"keep\n").expect("seed");

    let sink = FailingSubmitSink;
    let err = apply_file_edit(
        &sink,
        &FileEditRequest {
            context: sample_ctx(1),
            workspace_root: dir.path().to_path_buf(),
            rel_path: "safe.txt".to_string(),
            new_bytes: b"overwrite\n".to_vec(),
            expected_pre_sha256: Some(sha256_hex(b"keep\n")),
            authorization: EditAuthorization::DirectEdit { auth_version: 1 },
            op_id: Some("op-fail-closed".to_string()),
            seq: 1,
            batch_id: None,
            batch_index: 0,
            batch_total: 1,
        },
        &NoopFaultHook,
    )
    .expect_err("must fail closed");
    assert!(matches!(err, LightEditError::IntentSubmitFailed { .. }));
    assert_eq!(fs::read(&f).expect("unchanged"), b"keep\n");

    let del_err = apply_file_delete(
        &sink,
        &sample_ctx(1),
        dir.path(),
        "safe.txt",
        &sha256_hex(b"keep\n"),
        EditAuthorization::DirectEdit { auth_version: 1 },
        2,
        &NoopFaultHook,
    )
    .expect_err("delete must fail closed");
    assert!(matches!(del_err, LightEditError::IntentSubmitFailed { .. }));
    assert!(f.exists());

    // Git adapter also fails closed when intent store is unavailable.
    let (repo, head) = init_temp_git_repo();
    let adapter = GitOpsAdapter::new();
    let git_err = adapter
        .update_ref_checked(
            &sink,
            &sample_ctx(1),
            repo.path(),
            "refs/heads/main",
            &head,
            &head,
            3,
            &NoopFaultHook,
        )
        .expect_err("git ref update fail closed");
    assert!(matches!(git_err, LightEditError::IntentSubmitFailed { .. }));
}

#[test]
fn git_adapter_cas_commit_and_same_message_different_tree_counterexample() {
    let (repo, base_oid) = init_temp_git_repo();
    let adapter = GitOpsAdapter::new();
    let sink = InMemoryIntentSink::new();
    let ctx = sample_ctx(1);

    // Capture initial state.
    let init_snap = adapter
        .capture_state(repo.path(), &ctx.worktree_id, "refs/heads/main")
        .expect("capture");
    assert_eq!(init_snap.ref_oid, base_oid);
    assert!(init_snap.dirty_files.is_empty());

    // Create a second commit on a side branch and a non-checked-out target ref for CAS updates.
    git_ok(repo.path(), &["branch", "target", &base_oid]);
    git_ok(repo.path(), &["checkout", "-b", "side"]);
    fs::write(repo.path().join("button.txt"), b"Save Draft\n").expect("write");
    git_ok(repo.path(), &["add", "button.txt"]);
    git_ok(repo.path(), &["commit", "-m", "feat: side change"]);
    let side_oid = git_ok(repo.path(), &["rev-parse", "HEAD"]);
    git_ok(repo.path(), &["checkout", "main"]);

    // CAS failure when old_oid drifted.
    let stale_oid = "0".repeat(40);
    let conflict = adapter
        .update_ref_checked(
            &sink,
            &ctx,
            repo.path(),
            "refs/heads/target",
            &stale_oid,
            &side_oid,
            1,
            &NoopFaultHook,
        )
        .expect("cas conflict");
    assert!(matches!(conflict, GitOpOutcome::Conflict { .. }));
    assert_eq!(
        git_ok(repo.path(), &["rev-parse", "refs/heads/target"]),
        base_oid
    );

    // CAS fault before write -> verification classifies NotExecuted and permits safe retry.
    let before_hook = ClosureFaultHook {
        before_write: Some(Box::new(|_| Err("crash before update-ref".to_string()))),
        ..Default::default()
    };
    let err_before = adapter
        .update_ref_checked(
            &sink,
            &ctx,
            repo.path(),
            "refs/heads/target",
            &base_oid,
            &side_oid,
            2,
            &before_hook,
        )
        .expect_err("fault before update-ref");
    assert!(matches!(
        err_before,
        LightEditError::FaultInjected {
            point: FaultPoint::BeforeWrite,
            ..
        }
    ));
    let scope = VerificationScope {
        project_id: Some("proj-synoe".to_string()),
        ..Default::default()
    };
    let verified_before = verify_unclosed_operations(
        &sink,
        &scope,
        VerificationContext {
            old_executor_dead: true,
            now_ms: 90,
        },
    )
    .expect("verify git ref before write");
    assert_eq!(verified_before.len(), 1);
    assert_eq!(
        verified_before[0].classification,
        VerificationClass::NotExecuted
    );
    guard_replay(&verified_before[0], true).expect("safe retry permitted for NotExecuted git ref");
    sink.record_observed(&OperationObserved {
        op_id: verified_before[0].op_id.clone(),
        status: ObservedStatus::AbortedBeforeWrite,
        actual_post_state: None,
        detail: "closed before retry".to_string(),
        observed_at_ms: 91,
    })
    .expect("close before-write ref intent");

    // CAS success with fault after write -> verification classifies Executed & backfills.
    let hook = ClosureFaultHook {
        after_write_before_receipt: Some(Box::new(|_| Err("crash after update-ref".to_string()))),
        ..Default::default()
    };
    let err = adapter
        .update_ref_checked(
            &sink,
            &ctx,
            repo.path(),
            "refs/heads/target",
            &base_oid,
            &side_oid,
            3,
            &hook,
        )
        .expect_err("fault after update-ref");
    assert!(matches!(err, LightEditError::FaultInjected { .. }));

    let verified = verify_unclosed_operations(
        &sink,
        &scope,
        VerificationContext {
            old_executor_dead: true,
            now_ms: 100,
        },
    )
    .expect("verify git ref update");
    assert_eq!(verified.len(), 1);
    assert_eq!(verified[0].classification, VerificationClass::Executed);
    assert!(verified[0].backfilled_observed);
    assert!(guard_replay(&verified[0], true).is_err());

    // Normal commit_staged_checked with an unrelated untracked file preserved.
    git_ok(repo.path(), &["reset", "--hard", &side_oid]);
    fs::write(repo.path().join("button.txt"), b"Save Draft v2\n").expect("stage");
    fs::write(repo.path().join("notes.tmp"), b"untracked\n").expect("untracked");
    git_ok(repo.path(), &["add", "button.txt"]);
    let expected_tree = adapter.write_tree(repo.path()).expect("write-tree");
    let pre_commit_snap = adapter
        .capture_state(repo.path(), &ctx.worktree_id, "refs/heads/main")
        .expect("pre commit");
    assert_eq!(
        pre_commit_snap.dirty_files,
        vec!["button.txt".to_string(), "notes.tmp".to_string()]
    );

    // Wrong expected_dirty triggers conflict before committing.
    let bad_commit = adapter
        .commit_staged_checked(
            &sink,
            &ctx,
            repo.path(),
            "refs/heads/main",
            &side_oid,
            &expected_tree,
            &["button.txt".to_string()],
            "feat: button v2",
            3,
            &NoopFaultHook,
        )
        .expect("commit mismatch");
    assert!(matches!(bad_commit, GitOpOutcome::Conflict { .. }));

    // Matching preconditions commits cleanly.
    let good_commit = adapter
        .commit_staged_checked(
            &sink,
            &ctx,
            repo.path(),
            "refs/heads/main",
            &side_oid,
            &expected_tree,
            &pre_commit_snap.dirty_files,
            "feat: button v2",
            4,
            &NoopFaultHook,
        )
        .expect("commit ok");
    let committed_oid = match good_commit {
        GitOpOutcome::Applied { ref after, .. } => {
            assert_eq!(after.tree_oid, expected_tree);
            assert_eq!(after.dirty_files, vec!["notes.tmp".to_string()]);
            after.ref_oid.clone()
        }
        other => panic!("expected Applied commit, got {other:?}"),
    };

    // Crash after commit before receipt -> Executed & backfilled.
    fs::write(repo.path().join("button.txt"), b"Save Draft v3\n").expect("v3");
    git_ok(repo.path(), &["add", "button.txt"]);
    let tree_v3 = adapter.write_tree(repo.path()).expect("tree v3");
    let snap_v3 = adapter
        .capture_state(repo.path(), &ctx.worktree_id, "refs/heads/main")
        .expect("snap v3");
    let err_v3 = adapter
        .commit_staged_checked(
            &sink,
            &ctx,
            repo.path(),
            "refs/heads/main",
            &committed_oid,
            &tree_v3,
            &snap_v3.dirty_files,
            "feat: update button",
            5,
            &hook,
        )
        .expect_err("fault after commit");
    assert!(matches!(err_v3, LightEditError::FaultInjected { .. }));
    let verified_v3 = verify_unclosed_operations(
        &sink,
        &scope,
        VerificationContext {
            old_executor_dead: true,
            now_ms: 200,
        },
    )
    .expect("verify commit");
    assert_eq!(verified_v3.len(), 1);
    assert_eq!(verified_v3[0].classification, VerificationClass::Executed);
    assert!(verified_v3[0].backfilled_observed);

    // Anti-spoofing counterexample: SAME commit message, DIFFERENT tree must classify Conflict!
    let v3_oid = git_ok(repo.path(), &["rev-parse", "HEAD"]);
    fs::write(repo.path().join("button.txt"), b"DIFFERENT TREE\n").expect("spoof");
    git_ok(repo.path(), &["add", "button.txt"]);
    git_ok(repo.path(), &["commit", "-m", "feat: update button"]); // same message!
    let spoof_snap = adapter
        .capture_state(repo.path(), &ctx.worktree_id, "refs/heads/main")
        .expect("spoof snap");
    assert_ne!(spoof_snap.tree_oid, tree_v3);

    sink.submit_intent(&OperationIntent {
        op_id: "op-spoof-check".to_string(),
        context: ctx.clone(),
        seq: 6,
        batch_id: None,
        batch_index: 0,
        batch_total: 1,
        kind: OperationKind::GitCommit,
        target: OperationTarget::Git {
            repo_root: repo
                .path()
                .canonicalize()
                .expect("canon")
                .display()
                .to_string(),
            worktree_id: ctx.worktree_id.clone(),
            target_ref: "refs/heads/main".to_string(),
        },
        pre_state: OperationState::Git(snap_v3),
        expected_post_state: OperationState::GitExpectation(GitExpectedPostState {
            repo_root: repo
                .path()
                .canonicalize()
                .expect("canon")
                .display()
                .to_string(),
            worktree_id: ctx.worktree_id,
            target_ref: "refs/heads/main".to_string(),
            expected_ref_oid: None,
            parent_ref_oid: Some(v3_oid),
            expected_tree_oid: tree_v3,
            expected_dirty_files: vec!["notes.tmp".to_string()],
            expected_index_digest: None,
        }),
        created_at_ms: 201,
    })
    .expect("submit spoof intent");
    let spoof_res = verify_unclosed_operations(
        &sink,
        &scope,
        VerificationContext {
            old_executor_dead: true,
            now_ms: 202,
        },
    )
    .expect("verify spoof");
    assert_eq!(spoof_res.len(), 1);
    assert_eq!(spoof_res[0].classification, VerificationClass::Conflict);
    assert!(!spoof_res[0].retry_allowed);
    assert!(spoof_res[0].requires_manual_reconciliation);
    assert!(guard_replay(&spoof_res[0], true).is_err());

    // Unreachable git repo -> Unknown.
    let bad_sink = InMemoryIntentSink::new();
    bad_sink
        .submit_intent(&OperationIntent {
            op_id: "op-missing-repo".to_string(),
            context: sample_ctx(1),
            seq: 1,
            batch_id: None,
            batch_index: 0,
            batch_total: 1,
            kind: OperationKind::GitRefUpdate,
            target: OperationTarget::Git {
                repo_root: repo.path().join("does-not-exist").display().to_string(),
                worktree_id: "wt-s03".to_string(),
                target_ref: "refs/heads/main".to_string(),
            },
            pre_state: OperationState::Git(init_snap.clone()),
            expected_post_state: OperationState::Git(init_snap),
            created_at_ms: 300,
        })
        .expect("submit missing repo");
    let missing_res = verify_unclosed_operations(
        &bad_sink,
        &scope,
        VerificationContext {
            old_executor_dead: true,
            now_ms: 301,
        },
    )
    .expect("verify missing repo");
    assert_eq!(missing_res[0].classification, VerificationClass::Unknown);
    assert!(guard_replay(&missing_res[0], true).is_err());
}

#[test]
fn external_write_always_verifies_unknown_and_blocks_blind_replay() {
    let sink = InMemoryIntentSink::new();
    for (idx, queryable, status) in [
        (1u64, false, ExternalWriteStatus::Unknown),
        (2u64, true, ExternalWriteStatus::Pending),
        (3u64, true, ExternalWriteStatus::ConfirmedApplied),
        (4u64, true, ExternalWriteStatus::ConfirmedNotApplied),
    ] {
        sink.submit_intent(&OperationIntent {
            op_id: format!("op-ext-{idx}"),
            context: sample_ctx(1),
            seq: idx,
            batch_id: None,
            batch_index: 0,
            batch_total: 1,
            kind: OperationKind::ExternalWrite,
            target: OperationTarget::External {
                provider: "mock-provider".to_string(),
                request_id: format!("req-{idx}"),
                idempotency_key: format!("idem-{idx}"),
            },
            pre_state: OperationState::External(ExternalState {
                provider: "mock-provider".to_string(),
                request_id: format!("req-{idx}"),
                idempotency_key: format!("idem-{idx}"),
                queryable,
                status: ExternalWriteStatus::Pending,
                receipt_digest: None,
            }),
            expected_post_state: OperationState::External(ExternalState {
                provider: "mock-provider".to_string(),
                request_id: format!("req-{idx}"),
                idempotency_key: format!("idem-{idx}"),
                queryable,
                status,
                receipt_digest: Some(sha256_hex(b"receipt")),
            }),
            created_at_ms: idx,
        })
        .expect("submit external");
    }

    let outcomes = verify_unclosed_operations(
        &sink,
        &VerificationScope::default(),
        VerificationContext {
            old_executor_dead: true,
            now_ms: 50,
        },
    )
    .expect("verify external");
    assert_eq!(outcomes.len(), 4);
    for out in outcomes {
        assert_eq!(out.classification, VerificationClass::Unknown);
        assert!(!out.retry_allowed);
        assert!(out.requires_manual_reconciliation);
        assert!(matches!(
            guard_replay(&out, true),
            Err(LightEditError::BlindReplayForbidden {
                classification: VerificationClass::Unknown,
                ..
            })
        ));
    }
}

#[test]
fn in_memory_sink_invariants_and_serde_roundtrip() {
    let sink = InMemoryIntentSink::new();
    let intent = OperationIntent {
        op_id: "op-dup".to_string(),
        context: sample_ctx(2),
        seq: 1,
        batch_id: Some("b-1".to_string()),
        batch_index: 0,
        batch_total: 1,
        kind: OperationKind::FileWrite,
        target: OperationTarget::File {
            workspace_root: "/ws".to_string(),
            rel_path: "a.rs".to_string(),
        },
        pre_state: OperationState::File(FileState::absent()),
        expected_post_state: OperationState::File(FileState {
            existed: true,
            sha256: Some(sha256_hex(b"x")),
            len: Some(1),
            readonly: Some(false),
            snapshot_bytes: None,
        }),
        created_at_ms: 42,
    };

    let json = serde_json::to_string(&intent).expect("serialize intent");
    let decoded: OperationIntent = serde_json::from_str(&json).expect("deserialize intent");
    assert_eq!(decoded, intent);

    sink.submit_intent(&intent).expect("first submit");
    assert!(sink.submit_intent(&intent).is_err(), "duplicate op_id");
    assert!(
        sink.record_observed(&OperationObserved {
            op_id: "non-existent".to_string(),
            status: ObservedStatus::Unknown,
            actual_post_state: None,
            detail: "missing".to_string(),
            observed_at_ms: 43,
        })
        .is_err()
    );

    let other_scope = VerificationScope {
        task_id: Some("different-task".to_string()),
        ..Default::default()
    };
    assert!(
        sink.list_unclosed_intents(&other_scope)
            .expect("list")
            .is_empty()
    );
    assert_eq!(sink.all_records().len(), 1);
}

#[test]
fn git_commit_rejects_mismatched_head_and_post_intent_drift() {
    let (repo, base_oid) = init_temp_git_repo();
    let adapter = GitOpsAdapter::new();
    let sink = InMemoryIntentSink::new();
    let ctx = sample_ctx(1);

    // Create a second ref pointing to the same base_oid while HEAD stays on refs/heads/main.
    git_ok(repo.path(), &["branch", "target", &base_oid]);
    fs::write(repo.path().join("button.txt"), b"Save Draft\n").expect("write");
    git_ok(repo.path(), &["add", "button.txt"]);
    let tree = adapter.write_tree(repo.path()).expect("tree");
    let dirty = vec!["button.txt".to_string()];

    // Case A: HEAD is main, target_ref is target -> must reject without committing to main.
    let mismatch = adapter
        .commit_staged_checked(
            &sink,
            &ctx,
            repo.path(),
            "refs/heads/target",
            &base_oid,
            &tree,
            &dirty,
            "feat: wrong ref",
            1,
            &NoopFaultHook,
        )
        .expect("mismatch outcome");
    assert!(matches!(
        mismatch,
        GitOpOutcome::Conflict { op_id: None, .. }
    ));
    assert_eq!(
        git_ok(repo.path(), &["rev-parse", "refs/heads/main"]),
        base_oid
    );
    assert_eq!(
        git_ok(repo.path(), &["rev-parse", "refs/heads/target"]),
        base_oid
    );
    assert!(sink.all_records().is_empty());

    // Case B: detached HEAD, target_ref is refs/heads/main -> must reject without committing.
    git_ok(repo.path(), &["checkout", "--detach", &base_oid]);
    let detached = adapter
        .commit_staged_checked(
            &sink,
            &ctx,
            repo.path(),
            "refs/heads/main",
            &base_oid,
            &tree,
            &dirty,
            "feat: detached",
            2,
            &NoopFaultHook,
        )
        .expect("detached outcome");
    assert!(matches!(
        detached,
        GitOpOutcome::Conflict { op_id: None, .. }
    ));
    assert_eq!(
        git_ok(repo.path(), &["rev-parse", "refs/heads/main"]),
        base_oid
    );

    // Case C: HEAD matches main, but index drifts during before_write hook -> Conflict recorded.
    git_ok(repo.path(), &["checkout", "main"]);
    fs::write(repo.path().join("button.txt"), b"Save Draft\n").expect("write again");
    git_ok(repo.path(), &["add", "button.txt"]);
    let repo_path = repo.path().to_path_buf();
    let drift_hook = ClosureFaultHook {
        before_write: Some(Box::new(move |_| {
            fs::write(repo_path.join("extra.txt"), b"sneaky\n").expect("extra");
            git_ok(&repo_path, &["add", "extra.txt"]);
            Ok(())
        })),
        ..Default::default()
    };
    let drift_res = adapter
        .commit_staged_checked(
            &sink,
            &ctx,
            repo.path(),
            "refs/heads/main",
            &base_oid,
            &tree,
            &dirty,
            "feat: index drifted",
            3,
            &drift_hook,
        )
        .expect("drift outcome");
    match drift_res {
        GitOpOutcome::Conflict {
            op_id: Some(ref op_id),
            ..
        } => {
            let rec = sink.get_record(op_id).expect("get").expect("exists");
            assert_eq!(
                rec.observed.expect("observed").status,
                ObservedStatus::Conflict
            );
        }
        other => panic!("expected post-intent Conflict, got {other:?}"),
    }
    assert_eq!(
        git_ok(repo.path(), &["rev-parse", "refs/heads/main"]),
        base_oid
    );
}

#[test]
fn undo_rejects_uncompleted_or_non_completed_operations() {
    let dir = TempDir::new().expect("tempdir");
    let target = dir.path().join("item.txt");
    let orig = b"orig\n";
    let expected_post = b"post\n";
    fs::write(&target, expected_post).expect("seed disk with expected post bytes");

    let ctx = sample_ctx(2);
    let sink = InMemoryIntentSink::new();
    let make_intent = |op_id: &str, seq: u64| OperationIntent {
        op_id: op_id.to_string(),
        context: ctx.clone(),
        seq,
        batch_id: None,
        batch_index: 0,
        batch_total: 1,
        kind: OperationKind::FileWrite,
        target: OperationTarget::File {
            workspace_root: dir
                .path()
                .canonicalize()
                .expect("canon")
                .display()
                .to_string(),
            rel_path: "item.txt".to_string(),
        },
        pre_state: OperationState::File(FileState {
            existed: true,
            sha256: Some(sha256_hex(orig)),
            len: Some(orig.len() as u64),
            readonly: Some(false),
            snapshot_bytes: Some(orig.to_vec()),
        }),
        expected_post_state: OperationState::File(FileState {
            existed: true,
            sha256: Some(sha256_hex(expected_post)),
            len: Some(expected_post.len() as u64),
            readonly: Some(false),
            snapshot_bytes: None,
        }),
        created_at_ms: seq,
    };

    // Unclosed (observed == None)
    sink.submit_intent(&make_intent("op-unclosed", 1))
        .expect("submit");
    let err = undo_file_edit(
        &sink,
        &ctx,
        dir.path(),
        "op-unclosed",
        EditAuthorization::DirectEdit { auth_version: 2 },
        10,
        &NoopFaultHook,
    )
    .expect_err("unclosed undo must fail");
    assert!(matches!(err, LightEditError::InvalidInput { .. }));
    assert_eq!(fs::read(&target).expect("preserved"), expected_post);

    // AbortedBeforeWrite / Conflict / Unknown must all reject undo even if bytes match.
    for (idx, status) in [
        (2u64, ObservedStatus::AbortedBeforeWrite),
        (3u64, ObservedStatus::Conflict),
        (4u64, ObservedStatus::Unknown),
    ] {
        let op_id = format!("op-non-done-{idx}");
        sink.submit_intent(&make_intent(&op_id, idx))
            .expect("submit");
        sink.record_observed(&OperationObserved {
            op_id: op_id.clone(),
            status,
            actual_post_state: None,
            detail: "not completed".to_string(),
            observed_at_ms: idx,
        })
        .expect("record");
        let err = undo_file_edit(
            &sink,
            &ctx,
            dir.path(),
            &op_id,
            EditAuthorization::DirectEdit { auth_version: 2 },
            20 + idx,
            &NoopFaultHook,
        )
        .expect_err("non-completed undo must fail");
        assert!(matches!(err, LightEditError::InvalidInput { .. }));
        assert_eq!(fs::read(&target).expect("preserved"), expected_post);
    }

    // BackfilledCompleted IS undoable.
    sink.submit_intent(&make_intent("op-backfilled", 5))
        .expect("submit");
    sink.record_observed(&OperationObserved {
        op_id: "op-backfilled".to_string(),
        status: ObservedStatus::BackfilledCompleted,
        actual_post_state: None,
        detail: "verified after restart".to_string(),
        observed_at_ms: 5,
    })
    .expect("record");
    let undone = undo_file_edit(
        &sink,
        &ctx,
        dir.path(),
        "op-backfilled",
        EditAuthorization::DirectEdit { auth_version: 2 },
        30,
        &NoopFaultHook,
    )
    .expect("backfilled undo ok");
    assert!(matches!(undone, UndoOutcome::Undone { .. }));
    assert_eq!(fs::read(&target).expect("restored"), orig);
}

#[test]
fn batch_fault_injection_halts_with_failed_and_not_started() {
    let dir = TempDir::new().expect("tempdir");
    fs::write(dir.path().join("x.txt"), b"x0\n").expect("x");
    fs::write(dir.path().join("y.txt"), b"y0\n").expect("y");
    fs::write(dir.path().join("z.txt"), b"z0\n").expect("z");

    let sink = InMemoryIntentSink::new();
    let ctx = sample_ctx(1);
    let requests = vec![
        FileEditRequest {
            context: ctx.clone(),
            workspace_root: dir.path().to_path_buf(),
            rel_path: "x.txt".to_string(),
            new_bytes: b"x1\n".to_vec(),
            expected_pre_sha256: Some(sha256_hex(b"x0\n")),
            authorization: EditAuthorization::DirectEdit { auth_version: 1 },
            op_id: None,
            seq: 0,
            batch_id: None,
            batch_index: 0,
            batch_total: 0,
        },
        FileEditRequest {
            context: ctx.clone(),
            workspace_root: dir.path().to_path_buf(),
            rel_path: "y.txt".to_string(),
            new_bytes: b"y1\n".to_vec(),
            expected_pre_sha256: Some(sha256_hex(b"y0\n")),
            authorization: EditAuthorization::DirectEdit { auth_version: 1 },
            op_id: None,
            seq: 0,
            batch_id: None,
            batch_index: 0,
            batch_total: 0,
        },
        FileEditRequest {
            context: ctx,
            workspace_root: dir.path().to_path_buf(),
            rel_path: "z.txt".to_string(),
            new_bytes: b"z1\n".to_vec(),
            expected_pre_sha256: Some(sha256_hex(b"z0\n")),
            authorization: EditAuthorization::DirectEdit { auth_version: 1 },
            op_id: None,
            seq: 0,
            batch_id: None,
            batch_index: 0,
            batch_total: 0,
        },
    ];

    let fault_on_second = ClosureFaultHook {
        before_write: Some(Box::new(|intent| {
            if intent.batch_index == 1 {
                Err("injected crash on item 1".to_string())
            } else {
                Ok(())
            }
        })),
        ..Default::default()
    };

    let batch = apply_file_batch(&sink, "batch-fault", 20, &requests, &fault_on_second);
    assert_eq!(batch.stopped_at_index, Some(1));
    assert!(
        batch
            .halted_error
            .as_deref()
            .is_some_and(|e| e.contains("injected crash on item 1"))
    );
    assert_eq!(batch.items[0].status, BatchItemStatus::Applied);
    assert_eq!(batch.items[1].status, BatchItemStatus::Failed);
    assert_eq!(batch.items[2].status, BatchItemStatus::NotStarted);

    assert_eq!(fs::read(dir.path().join("x.txt")).expect("x"), b"x1\n");
    assert_eq!(fs::read(dir.path().join("y.txt")).expect("y"), b"y0\n");
    assert_eq!(fs::read(dir.path().join("z.txt")).expect("z"), b"z0\n");
}

#[cfg(windows)]
#[test]
fn verify_and_recheck_reject_in_workspace_junction_redirection() {
    let dir = TempDir::new().expect("tempdir");
    let sub = dir.path().join("sub");
    let other = dir.path().join("other");
    fs::create_dir_all(&sub).expect("mkdir sub");
    fs::create_dir_all(&other).expect("mkdir other");
    fs::write(sub.join("a.txt"), b"pre\n").expect("seed sub/a.txt");
    fs::write(other.join("a.txt"), b"post\n").expect("seed other/a.txt");

    // 1) verify_file_intent must classify junction-redirected path as Unknown (NOT Executed).
    let sink = InMemoryIntentSink::new();
    let ctx = sample_ctx(1);
    sink.submit_intent(&OperationIntent {
        op_id: "op-junction-verify".to_string(),
        context: ctx.clone(),
        seq: 1,
        batch_id: None,
        batch_index: 0,
        batch_total: 1,
        kind: OperationKind::FileWrite,
        target: OperationTarget::File {
            workspace_root: dir
                .path()
                .canonicalize()
                .expect("canon")
                .display()
                .to_string(),
            rel_path: "sub/a.txt".to_string(),
        },
        pre_state: OperationState::File(FileState {
            existed: true,
            sha256: Some(sha256_hex(b"pre\n")),
            len: Some(4),
            readonly: Some(false),
            snapshot_bytes: Some(b"pre\n".to_vec()),
        }),
        expected_post_state: OperationState::File(FileState {
            existed: true,
            sha256: Some(sha256_hex(b"post\n")),
            len: Some(5),
            readonly: Some(false),
            snapshot_bytes: None,
        }),
        created_at_ms: 1,
    })
    .expect("submit");

    // Swap `sub` with a junction pointing at `other` inside the same workspace.
    fs::remove_dir_all(&sub).expect("rm sub");
    let mk = Command::new("cmd")
        .args([
            "/C",
            "mklink",
            "/J",
            &sub.display().to_string(),
            &other.display().to_string(),
        ])
        .status()
        .expect("mklink");
    assert!(mk.success(), "mklink /J must succeed");

    let outcomes = verify_unclosed_operations(
        &sink,
        &VerificationScope::default(),
        VerificationContext {
            old_executor_dead: true,
            now_ms: 2,
        },
    )
    .expect("verify junction");
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].classification, VerificationClass::Unknown);
    assert!(!outcomes[0].retry_allowed);
    assert!(guard_replay(&outcomes[0], true).is_err());

    // 2) apply_file_edit & apply_file_delete must abort if ancestor is swapped to a junction
    //    between intent submission and execution.
    let dir2 = TempDir::new().expect("tempdir2");
    let sub2 = dir2.path().join("sub");
    let other2 = dir2.path().join("other");
    fs::create_dir_all(&sub2).expect("mkdir sub2");
    fs::create_dir_all(&other2).expect("mkdir other2");
    fs::write(sub2.join("a.txt"), b"pre\n").expect("seed sub2/a.txt");
    fs::write(other2.join("a.txt"), b"pre\n").expect("seed other2/a.txt");

    let sink2 = InMemoryIntentSink::new();
    let sub2_swap = sub2.clone();
    let other2_swap = other2.clone();
    let swap_hook = ClosureFaultHook {
        before_write: Some(Box::new(move |_| {
            fs::remove_dir_all(&sub2_swap).expect("rm sub2");
            let status = Command::new("cmd")
                .args([
                    "/C",
                    "mklink",
                    "/J",
                    &sub2_swap.display().to_string(),
                    &other2_swap.display().to_string(),
                ])
                .status()
                .expect("mklink");
            assert!(status.success());
            Ok(())
        })),
        ..Default::default()
    };

    let err_del = apply_file_delete(
        &sink2,
        &ctx,
        dir2.path(),
        "sub/a.txt",
        &sha256_hex(b"pre\n"),
        EditAuthorization::DirectEdit { auth_version: 1 },
        1,
        &swap_hook,
    )
    .expect_err("delete must reject junction swap");
    assert!(matches!(
        err_del,
        LightEditError::PathEscapesWorkspace { .. }
    ));
    assert_eq!(fs::read(other2.join("a.txt")).expect("untouched"), b"pre\n");
    let rec = sink2.all_records().into_iter().next().expect("recorded");
    assert_eq!(
        rec.observed.expect("conflict").status,
        ObservedStatus::Conflict
    );
}
