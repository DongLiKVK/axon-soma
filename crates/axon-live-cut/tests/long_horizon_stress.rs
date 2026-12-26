use std::fs;
use std::path::{Path, PathBuf};

use axon_cache::{CacheBreakpointPolicy, compute_prefix_fingerprint, verify_watermark_continuity};
use axon_live_cut::{
    AtomicCancelSignal, CompactionCircuitBreaker, CompactionLock, CompactionRequest, CutPhase,
    CutRuntimeState, DEFAULT_SHADOW_MAX_BYTES, DeterministicLocalSummarizer, IngressPolicy,
    LiveCutPolicy, ShadowVault, compact_prompt_with_shadow, execute_stage_fold,
    maybe_build_stage_fold_notice, offload_tool_output, run_compaction_with_guaranteed_closure,
};
use axon_protocol::{
    CanonicalSegment, ConfirmedWatermark, ProviderCapabilities, SegmentKind, SessionMode,
    ToolCallMeta, TrustTier,
};
use axon_session::CompactionTerminalStatus;
use uuid::Uuid;

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "axon-live-cut-stress-{label}-{}",
            Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn seg(
    id: &str,
    kind: SegmentKind,
    tier: TrustTier,
    cacheable: bool,
    content: &str,
) -> CanonicalSegment {
    CanonicalSegment::new(id, kind, tier, cacheable, content, Vec::new())
}

fn dir_size_bytes(dir: &Path) -> u64 {
    let mut total = 0u64;
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file()
                && let Ok(meta) = fs::metadata(&path)
            {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

fn assert_atomic_tool_pairs(segments: &[CanonicalSegment]) {
    let mut expected_call_ids = std::collections::HashSet::new();
    for s in segments {
        if s.kind == SegmentKind::AssistantMessage {
            for tc in &s.tool_calls {
                expected_call_ids.insert(tc.call_id.as_str());
            }
        }
    }
    for s in segments {
        if s.kind == SegmentKind::ToolOutput
            && let Some(cid) = s.tool_call_id.as_deref()
        {
            assert!(
                expected_call_ids.contains(cid),
                "orphaned ToolOutput segment '{}' referencing missing tool_call_id '{cid}'",
                s.segment_id
            );
        }
    }
}

#[test]
fn long_horizon_160_turn_multi_tool_compaction_watermark_and_shadow_recall() {
    let tmp = TempDirGuard::new("160");
    let vault =
        ShadowVault::open(tmp.path(), "stress-160", DEFAULT_SHADOW_MAX_BYTES).expect("open vault");
    let ingress_policy = IngressPolicy {
        default_offload_tokens: 180,
        read_file_offload_tokens: 180,
        failed_tool_offload_tokens: 300,
        preview_head_bytes: 120,
        preview_tail_bytes: 120,
        failed_preview_max_bytes: 512,
        chars_per_token: 4,
    };
    let live_policy = LiveCutPolicy {
        trigger_total_tokens: 1_800,
        target_total_tokens: 1_100,
        mid_turn_trigger_tokens: 2_600,
        preserve_recent_tail_segments: 3,
        preserve_recent_tool_rounds: 2,
        mid_turn_cooldown_steps: 1,
        min_net_savings_tokens: 200,
        max_mid_turn_rewrite_budget_tokens: 200_000,
        expected_remaining_steps: 6,
        max_summary_bytes: 1_024,
        context_window_tokens: 4_000,
        stage_fold_notice_ratio_pct: 55,
        hard_cap_ratio_pct: 85,
        preserve_confirmed_prefix: true,
        ..LiveCutPolicy::default()
    };
    let bp_policy = CacheBreakpointPolicy::default();
    let caps = Some(ProviderCapabilities {
        supports_prefix_cache: Some(true),
        min_cacheable_prefix_tokens: Some(4),
        ..ProviderCapabilities::default()
    });

    let mut segments = vec![
        seg(
            "sys-0",
            SegmentKind::System,
            TrustTier::User,
            true,
            "You are Axon Soma running a 160-turn verification harness.",
        ),
        seg(
            "dev-0",
            SegmentKind::Developer,
            TrustTier::User,
            true,
            "Preserve confirmed prefix and keep atomic tool-call pairs intact.",
        ),
    ];
    let anchor_fp = compute_prefix_fingerprint(&segments);
    let mut watermark = ConfirmedWatermark {
        turn_index: 0,
        prefix_sha256: anchor_fp.prefix_sha256.clone(),
        confirmed_segment_count: segments.len(),
    };
    let mut state = CutRuntimeState::default();
    let mut prev_plan_id = Some(Uuid::from_u128(1));
    let mut raw_ingested_bytes = 0usize;
    let mut peak_active_bytes = 0usize;
    let mut cut_count = 0usize;
    let mut fold_count = 0usize;
    let mut offload_count = 0usize;
    let mut planted_canaries = Vec::new();
    let mut step = 0u64;

    for turn in 1..=160u64 {
        let user_msg = seg(
            &format!("user-t{turn:03}"),
            SegmentKind::UserMessage,
            TrustTier::User,
            false,
            &format!("Turn {turn}: execute diagnostics and inspect source files."),
        );
        raw_ingested_bytes += user_msg.content.len();
        segments.push(user_msg);

        // Two or three tool call/output pairs per turn.
        let rounds = if turn % 3 == 0 { 3 } else { 2 };
        for r in 0..rounds {
            step += 1;
            let call_id = format!("tc-t{turn:03}-r{r}");
            let mut asst = seg(
                &format!("asst-t{turn:03}-r{r}"),
                SegmentKind::AssistantMessage,
                TrustTier::Agent,
                false,
                &format!("Invoking tool round {r} on turn {turn}"),
            );
            asst.tool_calls = vec![ToolCallMeta {
                call_id: call_id.clone(),
                tool_name: if r == 0 {
                    "read_file".to_string()
                } else {
                    "run_command".to_string()
                },
                arguments_json: format!(r#"{{"turn":{turn},"round":{r}}}"#),
            }];
            raw_ingested_bytes += asst.content.len();
            segments.push(asst);

            let canary = format!("CANARY_KEY_T{turn:03}_R{r}_V1");
            planted_canaries.push(canary.clone());
            let is_failure = turn % 17 == 0 && r == 1;
            let raw_body = if is_failure {
                format!(
                    "[stderr]\nerror[E0308]: mismatched types at {canary}\nexit_code=101\n{}",
                    "diag line payload\n".repeat(40)
                )
            } else {
                format!(
                    "begin {canary}\n{}\nend {canary}",
                    "source code line for stress test verification\n".repeat(36)
                )
            };
            raw_ingested_bytes += raw_body.len();

            let off = offload_tool_output(
                Some(&vault),
                &call_id,
                if r == 0 { "read_file" } else { "run_command" },
                !is_failure,
                is_failure.then_some("compile failed"),
                &raw_body,
                &ingress_policy,
                turn * 1_000 + r as u64,
            );
            if off.offloaded {
                offload_count += 1;
            }
            let mut tool_out = seg(
                &format!("tool-t{turn:03}-r{r}"),
                SegmentKind::ToolOutput,
                TrustTier::Tool,
                false,
                &off.content,
            );
            tool_out.tool_call_id = Some(call_id);
            tool_out.tool_name = Some(if r == 0 {
                "read_file".to_string()
            } else {
                "run_command".to_string()
            });
            segments.push(tool_out);
        }

        // MidTurn pass every odd turn.
        let phase = if turn % 2 == 1 {
            CutPhase::MidTurn
        } else {
            CutPhase::TurnEnd
        };
        let req = CompactionRequest {
            session_id: "stress-160".to_string(),
            session_mode: SessionMode::WarmSession,
            model_id: "claude-sonnet-4".to_string(),
            provider_id: "anthropic".to_string(),
            turn_index: turn,
            segments: segments.clone(),
            active_tools: Vec::new(),
            confirmed_watermark: Some(watermark.clone()),
            capabilities: caps.clone(),
            previous_plan_id: prev_plan_id,
            calibrated_tokens_override: None,
            dehydrate_on_checkpoint: false,
        };
        let out = compact_prompt_with_shadow(
            &req,
            &live_policy,
            &bp_policy,
            phase,
            step,
            &mut state,
            Some(&vault),
            turn * 1_000 + 500,
        )
        .expect("compaction must succeed");

        assert!(
            out.report.prefix_preserved,
            "confirmed prefix not preserved at turn {turn}"
        );
        if out.report.folded_segment_count > 0 {
            cut_count += 1;
            assert!(out.report.shadow_ref.is_some());
        }

        let mut next_segments = out.plan.stable_prefix_segments;
        next_segments.extend(out.plan.dynamic_suffix_segments);
        assert_atomic_tool_pairs(&next_segments);
        let fp = verify_watermark_continuity(&watermark, &next_segments)
            .expect("watermark must never regress");
        assert_eq!(fp.prefix_sha256, anchor_fp.prefix_sha256);

        // Execute stage fold whenever notice fires and a safe pre-tail range exists.
        if maybe_build_stage_fold_notice(&next_segments, &live_policy).is_some() {
            let fold_start = watermark.confirmed_segment_count;
            let last_user = next_segments
                .iter()
                .rposition(|s| s.kind == SegmentKind::UserMessage)
                .unwrap_or(next_segments.len());
            let fold_end = next_segments
                .len()
                .saturating_sub(live_policy.preserve_recent_tail_segments)
                .min(last_user);
            if fold_end > fold_start + 1 {
                let to_fold = next_segments[fold_start..fold_end].to_vec();
                let fold = execute_stage_fold(
                    &vault,
                    "stress-160",
                    turn,
                    &format!("stage-turn-{turn}"),
                    &to_fold,
                    None,
                    &DeterministicLocalSummarizer,
                    live_policy.max_summary_bytes,
                    turn * 1_000 + 900,
                )
                .expect("stage fold must succeed");
                let mut folded_active = next_segments[..fold_start].to_vec();
                folded_active.push(fold.summary_segment);
                folded_active.extend_from_slice(&next_segments[fold_end..]);
                next_segments = folded_active;
                fold_count += 1;
                assert_atomic_tool_pairs(&next_segments);
                verify_watermark_continuity(&watermark, &next_segments).unwrap();
            }
        }

        let active_bytes: usize = next_segments.iter().map(|s| s.content.len()).sum();
        peak_active_bytes = peak_active_bytes.max(active_bytes);
        prev_plan_id = Some(out.plan.plan_id);
        segments = next_segments;
        // Advance watermark turn monotonically without ever shrinking confirmed_segment_count.
        watermark.turn_index = turn;
        assert_eq!(watermark.confirmed_segment_count, 2);
    }

    assert!(offload_count > 100);
    assert!(cut_count > 5);
    assert!(fold_count >= 1);
    // Active prompt remains heavily compressed compared to raw ingested history.
    assert!(
        peak_active_bytes * 5 < raw_ingested_bytes,
        "expected strong compression: peak_active_bytes={peak_active_bytes}, raw_ingested_bytes={raw_ingested_bytes}"
    );

    // 100% Shadow Vault recall check for every planted canary key.
    let mut recalled = 0usize;
    for canary in &planted_canaries {
        let hits = vault
            .find(canary, true, 1, 1)
            .expect("shadow find must succeed");
        if !hits.is_empty() {
            let excerpt = vault
                .read(
                    &hits[0].ref_id,
                    Some(hits[0].line_number),
                    Some(hits[0].line_number),
                    2_048,
                )
                .expect("shadow read must succeed");
            assert!(excerpt.contains(canary));
            recalled += 1;
        }
    }
    assert_eq!(
        recalled,
        planted_canaries.len(),
        "expected 100% Shadow Vault canary recall across 160 turns"
    );

    let fold_index = vault.read("fold:index", None, None, 8_192).unwrap();
    assert!(fold_index.contains("fold:index count="));
}

#[test]
fn long_horizon_200_turn_bounded_vault_volume_and_closure_stability() {
    let tmp = TempDirGuard::new("200-bounded");
    let max_vault_bytes: u64 = 256 * 1024;
    let vault =
        ShadowVault::open(tmp.path(), "stress-200", max_vault_bytes).expect("open bounded vault");
    let ingress_policy = IngressPolicy {
        default_offload_tokens: 150,
        read_file_offload_tokens: 150,
        failed_tool_offload_tokens: 150,
        preview_head_bytes: 100,
        preview_tail_bytes: 100,
        failed_preview_max_bytes: 256,
        chars_per_token: 4,
    };
    let live_policy = LiveCutPolicy {
        trigger_total_tokens: 1_500,
        target_total_tokens: 900,
        mid_turn_trigger_tokens: 1_500,
        preserve_recent_tail_segments: 2,
        preserve_recent_tool_rounds: 1,
        max_summary_bytes: 768,
        context_window_tokens: 4_000,
        stage_fold_notice_ratio_pct: 55,
        preserve_confirmed_prefix: true,
        ..LiveCutPolicy::default()
    };
    let bp_policy = CacheBreakpointPolicy::default();
    let lock = CompactionLock::new();
    let mut breaker = CompactionCircuitBreaker::new(3, 3);
    let cancel = AtomicCancelSignal::new();
    let mut state = CutRuntimeState::default();

    let mut segments = vec![seg(
        "sys-fixed",
        SegmentKind::System,
        TrustTier::User,
        true,
        "Fixed system prefix for 200-turn bounded vault test.",
    )];
    let anchor_fp = compute_prefix_fingerprint(&segments);
    let watermark = ConfirmedWatermark {
        turn_index: 0,
        prefix_sha256: anchor_fp.prefix_sha256.clone(),
        confirmed_segment_count: 1,
    };

    let mut last_refs = Vec::new();
    let mut peak_vault_bytes = 0u64;
    let mut peak_active_bytes = 0usize;

    for turn in 1..=200u64 {
        let call_id = format!("b-t{turn:03}");
        let marker = format!("RECENT_MARKER_T{turn:03}");
        let raw_output = format!(
            "{marker}\n{}\n",
            "bounded shadow vault payload line for eviction check\n".repeat(48)
        );
        let off = offload_tool_output(
            Some(&vault),
            &call_id,
            "run_command",
            true,
            None,
            &raw_output,
            &ingress_policy,
            turn * 100,
        );
        assert!(off.offloaded);
        if turn >= 195 {
            last_refs.push((off.shadow_ref.clone().unwrap(), marker));
        }

        segments.push(seg(
            &format!("u-{turn:03}"),
            SegmentKind::UserMessage,
            TrustTier::User,
            false,
            &format!("Turn {turn}"),
        ));
        let mut asst = seg(
            &format!("a-{turn:03}"),
            SegmentKind::AssistantMessage,
            TrustTier::Agent,
            false,
            "calling tool",
        );
        asst.tool_calls = vec![ToolCallMeta {
            call_id: call_id.clone(),
            tool_name: "run_command".to_string(),
            arguments_json: "{}".to_string(),
        }];
        segments.push(asst);
        let mut out_seg = seg(
            &format!("o-{turn:03}"),
            SegmentKind::ToolOutput,
            TrustTier::Tool,
            false,
            &off.content,
        );
        out_seg.tool_call_id = Some(call_id);
        out_seg.tool_name = Some("run_command".to_string());
        segments.push(out_seg);

        let req = CompactionRequest {
            session_id: "stress-200".to_string(),
            session_mode: SessionMode::WarmSession,
            model_id: "claude-sonnet-4".to_string(),
            provider_id: "anthropic".to_string(),
            turn_index: turn,
            segments: segments.clone(),
            active_tools: Vec::new(),
            confirmed_watermark: Some(watermark.clone()),
            capabilities: None,
            previous_plan_id: None,
            calibrated_tokens_override: None,
            dehydrate_on_checkpoint: false,
        };

        let closure = run_compaction_with_guaranteed_closure(
            &lock,
            &mut breaker,
            format!("cmp-{turn}"),
            Some(&cancel),
            || {
                compact_prompt_with_shadow(
                    &req,
                    &live_policy,
                    &bp_policy,
                    CutPhase::TurnEnd,
                    turn,
                    &mut state,
                    Some(&vault),
                    turn * 100 + 50,
                )
            },
            |_status| Ok(()),
        )
        .expect("closure must succeed");

        assert_eq!(closure.status, CompactionTerminalStatus::Succeeded);
        assert!(closure.lock_released);
        assert!(!lock.is_locked());
        assert!(!breaker.is_open());

        let outcome = closure.result.expect("compaction ok");
        assert!(outcome.report.prefix_preserved);
        let mut next = outcome.plan.stable_prefix_segments;
        next.extend(outcome.plan.dynamic_suffix_segments);
        verify_watermark_continuity(&watermark, &next).unwrap();
        if maybe_build_stage_fold_notice(&next, &live_policy).is_some() {
            let fold_start = watermark.confirmed_segment_count;
            let last_user = next
                .iter()
                .rposition(|s| s.kind == SegmentKind::UserMessage)
                .unwrap_or(next.len());
            let fold_end = next
                .len()
                .saturating_sub(live_policy.preserve_recent_tail_segments)
                .min(last_user);
            if fold_end > fold_start + 1 {
                let fold = execute_stage_fold(
                    &vault,
                    "stress-200",
                    turn,
                    &format!("stage-200-{turn}"),
                    &next[fold_start..fold_end],
                    None,
                    &DeterministicLocalSummarizer,
                    live_policy.max_summary_bytes,
                    turn * 100 + 80,
                )
                .expect("stage fold must succeed");
                let mut folded = next[..fold_start].to_vec();
                folded.push(fold.summary_segment);
                folded.extend_from_slice(&next[fold_end..]);
                next = folded;
                verify_watermark_continuity(&watermark, &next).unwrap();
            }
        }
        let active_bytes: usize = next.iter().map(|s| s.content.len()).sum();
        peak_active_bytes = peak_active_bytes.max(active_bytes);
        segments = next;

        peak_vault_bytes = peak_vault_bytes.max(dir_size_bytes(vault.session_dir()));
    }

    assert!(
        peak_vault_bytes <= max_vault_bytes,
        "vault exceeded cap: peak={peak_vault_bytes}, cap={max_vault_bytes}"
    );
    assert!(peak_active_bytes < 16 * 1024);

    // The newest records must remain 100% readable and SHA-256 intact after eviction.
    for (ref_id, marker) in last_refs {
        let body = vault.read(&ref_id, Some(1), Some(2), 1_024).unwrap();
        assert!(body.contains(&marker));
    }
}
