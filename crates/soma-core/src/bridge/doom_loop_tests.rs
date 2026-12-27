use super::*;

fn mk_rec(tool: &str, path: Option<&str>, tag: usize) -> RoundCallRecord {
    RoundCallRecord {
        tool_name: tool.to_string(),
        args_hash: format!("{tool}:{tag}"),
        ok: true,
        err_sig: None,
        edit_path: path.map(str::to_string),
    }
}

#[test]
fn alternating_spin_skips_short_tasks_and_respects_cadence() {
    let mut g = DoomLoopGuard::default();
    for i in 0..8 {
        let (t, p) = if i % 2 == 0 {
            ("edit_file", Some("a.rs"))
        } else {
            ("run_command", None)
        };
        assert!(g.record_round(&[mk_rec(t, p, i)]).is_none());
        assert!(g.round_hint(40, 40 - i).is_none());
    }
    let mut mf = DoomLoopGuard::default();
    assert!(
        mf.record_round(&[mk_rec("edit_file", Some("f0.rs"), 0)])
            .is_none()
    );
    let mut triggered = Vec::new();
    for r in 1..=26 {
        let path = format!("f{}.rs", r % 7);
        let rec = if r % 2 == 0 {
            mk_rec("edit_file", Some(&path), r)
        } else {
            mk_rec("run_command", None, r)
        };
        assert!(mf.record_round(&[rec]).is_none());
        if let Some(h) = mf.round_hint(50, 50 - r) {
            triggered.push((r, h));
        }
    }
    assert_eq!(
        triggered.iter().map(|(r, _)| *r).collect::<Vec<_>>(),
        vec![18, 26]
    );
    assert!(triggered[0].1.contains("wrong expectations"));
}

#[test]
fn edit_target_path_normalizes_separators_and_multi_replace() {
    assert_eq!(
        edit_target_path(
            "edit_file",
            &serde_json::json!({ "path": ".\\src\\lib.rs" })
        ),
        Some("src/lib.rs".to_string())
    );
    assert_eq!(
        edit_target_path(
            "multi_replace",
            &serde_json::json!({ "files": [{ "path": "./a/b.py" }] })
        ),
        Some("a/b.py".to_string())
    );
    assert_eq!(
        edit_target_path("run_command", &serde_json::json!({ "path": "x.rs" })),
        None
    );
}

#[test]
fn escalated_warning_at_14_and_hard_breaker_at_24_edits() {
    // 17 edits across 38 post-edit rounds: Tier 2 warning fires, no hard break.
    let mut g1 = DoomLoopGuard::default();
    assert!(
        g1.record_round(&[mk_rec("edit_file", Some("src/lib.rs"), 0)])
            .is_none()
    );
    let mut warnings = Vec::new();
    for r in 1..=38 {
        let rec = if r <= 16 {
            mk_rec("edit_file", Some("src/lib.rs"), r)
        } else {
            mk_rec("run_command", None, r)
        };
        assert!(
            g1.record_round(&[rec]).is_none(),
            "must not hard-break at 17 edits / {r}r"
        );
        if let Some(h) = g1.round_hint(100, 100 - r)
            && h.starts_with("[Warning]")
        {
            warnings.push((r, h));
        }
    }
    assert!(
        !warnings.is_empty(),
        "expected Tier 2 [Warning] at >=14 edits"
    );
    assert!(warnings[0].1.contains("src/lib.rs"));

    // 16 edits across 50 post-edit rounds: must NOT hard-break.
    let mut g2 = DoomLoopGuard::default();
    assert!(
        g2.record_round(&[mk_rec("edit_file", Some("skiplist.py"), 0)])
            .is_none()
    );
    for r in 1..=50 {
        let rec = if r <= 15 {
            mk_rec("edit_file", Some("skiplist.py"), r)
        } else {
            mk_rec("run_command", None, r)
        };
        assert!(
            g2.record_round(&[rec]).is_none(),
            "must not hard-break at 16 edits / {r}r"
        );
    }

    // 24 edits on same path across >=45 post-edit rounds: MUST trigger runaway churn breaker.
    let mut g3 = DoomLoopGuard::default();
    assert!(
        g3.record_round(&[mk_rec("edit_file", Some("mixer.rs"), 0)])
            .is_none()
    );
    let mut tripped = None;
    for r in 1..=50 {
        let rec = if r <= 23 {
            mk_rec("edit_file", Some("mixer.rs"), r)
        } else {
            mk_rec("run_command", None, r)
        };
        if let Some(reason) = g3.record_round(&[rec]) {
            tripped = Some((r, reason));
            break;
        }
    }
    let (round, msg) =
        tripped.expect("expected runaway churn breaker at 24 edits / 45 post-edit rounds");
    assert_eq!(round, 45);
    assert!(msg.contains("runaway single-file churn"), "msg={msg}");
    assert!(msg.contains("mixer.rs"), "msg={msg}");
}
