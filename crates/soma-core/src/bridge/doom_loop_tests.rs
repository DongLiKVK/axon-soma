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
