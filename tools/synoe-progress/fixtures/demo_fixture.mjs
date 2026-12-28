import { loadManifest, computeProjection } from '../src/progress_engine.mjs';

const BASE_TS_MS = 1735430400000; // 2024-12-29T00:00:00.000Z

/**
 * Deterministic demo dataset covering scenarios P01-P10:
 * - Explicit `1a` binding ONLY to `G-0C-STOP-NO-NEW-DISPATCH` (leaving desktop exit,
 *   force-kill, reopen, and in-flight reconcile separate).
 * - XSS payloads in task title & reason.
 * - Duplicate and out-of-order late attempt events on the same logical task.
 * - Same-named file edited across two distinct worktrees (`wt_demo_a1`, `wt_demo_b2`).
 * - Permission-blocked task with `costKnown: false`, `costTier: 'free_pool'` -> Needs-Me `permission`, never `$0`.
 * - Evidence records for `artifact_exported` ('补丁已交付'), `merged_and_reverified` ('已合入并复验'),
 *   `verified: false` capped at `execution_completed`, `stale_needs_reverify` on `candidateDigest` mismatch,
 *   and `M09` split (`defined_counterexample` vs `real_concurrency_passed`).
 * - Unbound jobs isolated into `unboundJobs`.
 */
export function createDemoDataset() {
  const nowMs = BASE_TS_MS;
  const lastSyncAtMs = nowMs;
  const lastBusinessProgressAtMs = nowMs - 45 * 60 * 1000;

  const bindings = [
    {
      legacyId: '1a',
      conditionId: 'G-0C-STOP-NO-NEW-DISPATCH',
      explicit: true,
      approvedBy: 'demo-reviewer',
      note: 'Explicit 1a binding scoped strictly to stop-no-new-dispatch; desktop exit, force-kill, reopen, and in-flight reconcile remain separate.',
    },
  ];

  const tasks = [
    // P01 + P02 + P03: Explicit 1a -> G-0C-STOP-NO-NEW-DISPATCH, XSS in title/reason,
    // verified merged_and_reverified on attempt 3, edits automation_runner.rs in wt_demo_a1.
    {
      taskId: 'task-0c-stop-dispatch',
      logicalTaskId: 'task-0c-stop-dispatch',
      jobId: 'job-0c-stop-dispatch-att3',
      attempt: 3,
      attemptId: 'att-3',
      sessionId: 'sess-alpha',
      runId: 'run-alpha-01',
      phaseId: 'phase-0',
      subStageId: '0C',
      conditionId: 'G-0C-STOP-NO-NEW-DISPATCH',
      legacyId: '1a',
      explicitBinding: true,
      title: 'Stop dispatch guard <img src=x onerror=alert(1)>',
      reason: 'Re-verified after rebase <script>window.__xss=1</script>',
      status: 'completed',
      milestone: 'merged_and_reverified',
      milestoneLabel: '已合入并复验',
      verified: true,
      independentVerification: true,
      worktreeId: 'wt_demo_a1',
      worktreePath: 'worktrees/wt_demo_a1',
      changedFiles: ['crates/soma-core/src/automation_runner.rs'],
      candidateDigest: 'sha256:digest_stop_dispatch_v3',
      baselineCommit: 'commit_base_001',
      costKnown: true,
      costTier: 'standard',
      costUsd: 0.42,
      updatedAtMs: lastBusinessProgressAtMs,
      createdAtMs: nowMs - 3 * 60 * 60 * 1000,
    },

    // Separate 0C conditions NOT bound to 1a (desktop exit, force-kill, reopen, in-flight reconcile)
    {
      taskId: 'task-0c-desktop-exit',
      logicalTaskId: 'task-0c-desktop-exit',
      jobId: 'job-0c-desktop-exit-att1',
      attempt: 1,
      attemptId: 'att-1',
      sessionId: 'sess-alpha',
      runId: 'run-alpha-01',
      phaseId: 'phase-0',
      subStageId: '0C',
      conditionId: 'G-0C-DESKTOP-EXIT',
      legacyId: null,
      title: 'Verify clean desktop exit drain',
      reason: 'Patch exported for review',
      status: 'completed',
      milestone: 'artifact_exported',
      milestoneLabel: '补丁已交付',
      verified: false,
      independentVerification: false,
      worktreeId: 'wt_demo_c3',
      worktreePath: 'worktrees/wt_demo_c3',
      changedFiles: ['apps/soma-desktop/src/lifecycle.rs'],
      candidateDigest: 'sha256:digest_desktop_exit_v1',
      baselineCommit: 'commit_base_001',
      costKnown: false,
      costTier: 'free_pool',
      costUsd: null,
      updatedAtMs: nowMs - 90 * 60 * 1000,
      createdAtMs: nowMs - 4 * 60 * 60 * 1000,
    },

    // P04: Same-named file (automation_runner.rs) edited in distinct worktree wt_demo_b2
    // + P05: Permission-blocked task with costKnown: false, costTier: 'free_pool' -> Needs-Me permission, never $0
    {
      taskId: 'task-0c-inflight-reconcile',
      logicalTaskId: 'task-0c-inflight-reconcile',
      jobId: 'job-0c-inflight-att2',
      attempt: 2,
      attemptId: 'att-2',
      sessionId: 'sess-beta',
      runId: 'run-beta-02',
      phaseId: 'phase-0',
      subStageId: '0C',
      conditionId: 'G-0C-INFLIGHT-RECONCILE',
      legacyId: null,
      title: 'Reconcile in-flight tasks after crash',
      reason: 'Waiting for elevated worktree write approval',
      status: 'blocked',
      needsMe: true,
      needsMeCategory: 'permission',
      milestone: 'in_progress',
      verified: false,
      independentVerification: false,
      worktreeId: 'wt_demo_b2',
      worktreePath: 'worktrees/wt_demo_b2',
      changedFiles: ['crates/soma-core/src/automation_runner.rs'],
      candidateDigest: 'sha256:digest_inflight_v2',
      baselineCommit: 'commit_base_001',
      costKnown: false,
      costTier: 'free_pool',
      costUsd: null,
      updatedAtMs: nowMs - 60 * 60 * 1000,
      createdAtMs: nowMs - 2 * 60 * 60 * 1000,
    },

    // Separate 0C force-kill condition (unverified execution_completed cap example)
    {
      taskId: 'task-0c-force-kill',
      logicalTaskId: 'task-0c-force-kill',
      jobId: 'job-0c-force-kill-att1',
      attempt: 1,
      attemptId: 'att-1',
      sessionId: 'sess-beta',
      runId: 'run-beta-02',
      phaseId: 'phase-0',
      subStageId: '0C',
      conditionId: 'G-0C-FORCE-KILL',
      legacyId: null,
      title: 'Handle SIGKILL orphan cleanup',
      reason: 'Execution finished but independent verification not run yet',
      status: 'completed',
      claimedMilestone: 'merged_and_reverified',
      milestone: 'execution_completed',
      verified: false,
      independentVerification: false,
      needsMe: true,
      needsMeCategory: 'review',
      worktreeId: 'wt_demo_d4',
      worktreePath: 'worktrees/wt_demo_d4',
      changedFiles: ['crates/soma-core/src/process_guard.rs'],
      candidateDigest: 'sha256:digest_force_kill_v1',
      baselineCommit: 'commit_base_001',
      costKnown: false,
      costTier: 'free_pool',
      costUsd: null,
      updatedAtMs: nowMs - 75 * 60 * 1000,
      createdAtMs: nowMs - 3 * 60 * 60 * 1000,
    },

    // Separate 0C reopen recovery condition (stale evidence on candidateDigest mismatch)
    {
      taskId: 'task-0c-reopen',
      logicalTaskId: 'task-0c-reopen',
      jobId: 'job-0c-reopen-att2',
      attempt: 2,
      attemptId: 'att-2',
      sessionId: 'sess-alpha',
      runId: 'run-alpha-01',
      phaseId: 'phase-0',
      subStageId: '0C',
      conditionId: 'G-0C-REOPEN-RECOVERY',
      legacyId: null,
      title: 'Restore persisted queue state on desktop reopen',
      reason: 'Candidate digest changed after rebase; needs re-verification',
      status: 'completed',
      milestone: 'stale_needs_reverify',
      verified: false,
      independentVerification: false,
      needsMe: true,
      needsMeCategory: 'stale',
      worktreeId: 'wt_demo_e5',
      worktreePath: 'worktrees/wt_demo_e5',
      changedFiles: ['crates/soma-core/src/recovery.rs'],
      candidateDigest: 'sha256:digest_reopen_v2_new',
      baselineCommit: 'commit_base_002',
      costKnown: true,
      costTier: 'standard',
      costUsd: 0.19,
      updatedAtMs: nowMs - 50 * 60 * 1000,
      createdAtMs: nowMs - 5 * 60 * 60 * 1000,
    },

    // 0A verified condition + Needs-Me conflict example on another task
    {
      taskId: 'task-0a-schema-lock',
      logicalTaskId: 'task-0a-schema-lock',
      jobId: 'job-0a-schema-lock-att1',
      attempt: 1,
      attemptId: 'att-1',
      sessionId: 'sess-alpha',
      runId: 'run-alpha-01',
      phaseId: 'phase-0',
      subStageId: '0A',
      conditionId: 'G-0A-CONTRACT-LOCK',
      legacyId: null,
      title: 'Lock core bridge protocol contract',
      reason: 'Independently verified in CI',
      status: 'completed',
      milestone: 'merged_and_reverified',
      milestoneLabel: '已合入并复验',
      verified: true,
      independentVerification: true,
      worktreeId: 'wt_demo_f6',
      worktreePath: 'worktrees/wt_demo_f6',
      changedFiles: ['docs/SOMA-BRIDGE-PROTOCOL.md'],
      candidateDigest: 'sha256:digest_0a_lock_v1',
      baselineCommit: 'commit_base_001',
      costKnown: true,
      costTier: 'standard',
      costUsd: 0.12,
      updatedAtMs: nowMs - 120 * 60 * 1000,
      createdAtMs: nowMs - 6 * 60 * 60 * 1000,
    },

    // 0.5A conflict Needs-Me category
    {
      taskId: 'task-05a-merge-conflict',
      logicalTaskId: 'task-05a-merge-conflict',
      jobId: 'job-05a-conflict-att1',
      attempt: 1,
      attemptId: 'att-1',
      sessionId: 'sess-beta',
      runId: 'run-beta-02',
      phaseId: 'phase-0.5',
      subStageId: '0.5A',
      conditionId: 'G-05A-WORKTREE-ISOLATION',
      legacyId: null,
      title: 'Resolve worktree merge conflict in scheduler',
      reason: 'Merge conflict requires manual resolution',
      status: 'blocked',
      needsMe: true,
      needsMeCategory: 'conflict',
      milestone: 'execution_completed',
      verified: false,
      independentVerification: false,
      worktreeId: 'wt_demo_g7',
      worktreePath: 'worktrees/wt_demo_g7',
      changedFiles: ['crates/soma-core/src/scheduler.rs'],
      candidateDigest: 'sha256:digest_05a_conflict_v1',
      baselineCommit: 'commit_base_002',
      costKnown: false,
      costTier: 'free_pool',
      costUsd: null,
      updatedAtMs: nowMs - 55 * 60 * 1000,
      createdAtMs: nowMs - 2 * 60 * 60 * 1000,
    },

    // 0.5B failure/decision Needs-Me category + M09 split tracking
    {
      taskId: 'task-05b-m09-concurrency',
      logicalTaskId: 'task-05b-m09-concurrency',
      jobId: 'job-05b-m09-att1',
      attempt: 1,
      attemptId: 'att-1',
      sessionId: 'sess-beta',
      runId: 'run-beta-02',
      phaseId: 'phase-0.5',
      subStageId: '0.5B',
      conditionId: 'M09',
      legacyId: null,
      title: 'Run M09 real concurrency stress validation',
      reason: 'Defined counterexample passed; real concurrency stress test failed on race #2',
      status: 'failed',
      needsMe: true,
      needsMeCategory: 'failure',
      milestone: 'execution_completed',
      verified: false,
      independentVerification: false,
      worktreeId: 'wt_demo_h8',
      worktreePath: 'worktrees/wt_demo_h8',
      changedFiles: ['tests/concurrency_m09.rs'],
      candidateDigest: 'sha256:digest_m09_v1',
      baselineCommit: 'commit_base_002',
      costKnown: false,
      costTier: 'free_pool',
      costUsd: null,
      updatedAtMs: nowMs - 48 * 60 * 1000,
      createdAtMs: nowMs - 2 * 60 * 60 * 1000,
    },

    // Unbound jobs (must be isolated into unboundJobs)
    {
      taskId: 'job-unbound-lint-1',
      logicalTaskId: 'job-unbound-lint-1',
      jobId: 'job-unbound-lint-1',
      attempt: 1,
      attemptId: 'att-1',
      sessionId: 'sess-gamma',
      runId: 'run-gamma-03',
      phaseId: null,
      subStageId: null,
      conditionId: null,
      legacyId: null,
      title: 'Ad-hoc clippy cleanup outside manifest scope',
      reason: 'Unbound maintenance job',
      status: 'completed',
      milestone: 'execution_completed',
      verified: false,
      independentVerification: false,
      worktreeId: 'wt_demo_u1',
      worktreePath: 'worktrees/wt_demo_u1',
      changedFiles: ['crates/soma-cli/src/main.rs'],
      candidateDigest: 'sha256:digest_unbound_1',
      baselineCommit: 'commit_base_001',
      costKnown: false,
      costTier: 'free_pool',
      costUsd: null,
      updatedAtMs: nowMs - 30 * 60 * 1000,
      createdAtMs: nowMs - 90 * 60 * 1000,
    },
    {
      taskId: 'job-unbound-legacy-1b',
      logicalTaskId: 'job-unbound-legacy-1b',
      jobId: 'job-unbound-legacy-1b',
      attempt: 1,
      attemptId: 'att-1',
      sessionId: 'sess-gamma',
      runId: 'run-gamma-03',
      phaseId: null,
      subStageId: null,
      conditionId: null,
      legacyId: '1b',
      title: 'Legacy 1b job must not auto-map to any condition',
      reason: 'Legacy 1b has no automatic mapping',
      status: 'running',
      milestone: 'in_progress',
      verified: false,
      independentVerification: false,
      worktreeId: 'wt_demo_u2',
      worktreePath: 'worktrees/wt_demo_u2',
      changedFiles: ['crates/soma-core/src/legacy_notes.rs'],
      candidateDigest: 'sha256:digest_unbound_2',
      baselineCommit: 'commit_base_001',
      costKnown: false,
      costTier: 'free_pool',
      costUsd: null,
      updatedAtMs: nowMs - 20 * 60 * 1000,
      createdAtMs: nowMs - 40 * 60 * 1000,
    },
  ];

  // Duplicate and out-of-order late attempt events on the same logical task (`task-0c-stop-dispatch`)
  const events = [
    {
      eventId: 'evt-stop-att3-primary',
      logicalTaskId: 'task-0c-stop-dispatch',
      taskId: 'task-0c-stop-dispatch',
      attempt: 3,
      attemptId: 'att-3',
      seq: 30,
      status: 'completed',
      milestone: 'merged_and_reverified',
      verified: true,
      independentVerification: true,
      candidateDigest: 'sha256:digest_stop_dispatch_v3',
      timestampMs: lastBusinessProgressAtMs,
      receivedAtMs: lastBusinessProgressAtMs + 1000,
      reason: 'Attempt 3 merged and independently re-verified',
    },
    {
      // Exact duplicate delivery of attempt 3
      eventId: 'evt-stop-att3-primary',
      logicalTaskId: 'task-0c-stop-dispatch',
      taskId: 'task-0c-stop-dispatch',
      attempt: 3,
      attemptId: 'att-3',
      seq: 30,
      status: 'completed',
      milestone: 'merged_and_reverified',
      verified: true,
      independentVerification: true,
      candidateDigest: 'sha256:digest_stop_dispatch_v3',
      timestampMs: lastBusinessProgressAtMs,
      receivedAtMs: lastBusinessProgressAtMs + 5000,
      reason: 'Duplicate delivery of attempt 3',
    },
    {
      // Out-of-order late event from older attempt 1 arriving AFTER attempt 3
      eventId: 'evt-stop-att1-late',
      logicalTaskId: 'task-0c-stop-dispatch',
      taskId: 'task-0c-stop-dispatch',
      attempt: 1,
      attemptId: 'att-1',
      seq: 10,
      status: 'failed',
      milestone: 'execution_completed',
      verified: false,
      independentVerification: false,
      candidateDigest: 'sha256:digest_stop_dispatch_v1',
      timestampMs: nowMs - 180 * 60 * 1000,
      receivedAtMs: nowMs - 5 * 60 * 1000,
      reason: 'Late out-of-order failure from attempt 1 must not clobber attempt 3',
    },
  ];

  // Evidence records covering all required states and M09 split
  const evidence = [
    {
      id: 'ev-stop-dispatch-merged',
      evidenceId: 'ev-stop-dispatch-merged',
      taskId: 'task-0c-stop-dispatch',
      conditionId: 'G-0C-STOP-NO-NEW-DISPATCH',
      milestone: 'merged_and_reverified',
      label: '已合入并复验',
      verified: true,
      independentVerification: true,
      candidateDigest: 'sha256:digest_stop_dispatch_v3',
      baselineCommit: 'commit_base_001',
      recordedAtMs: lastBusinessProgressAtMs,
      summary: 'Merged into main and independently re-verified via stop-dispatch suite.',
    },
    {
      id: 'ev-desktop-exit-exported',
      evidenceId: 'ev-desktop-exit-exported',
      taskId: 'task-0c-desktop-exit',
      conditionId: 'G-0C-DESKTOP-EXIT',
      milestone: 'artifact_exported',
      label: '补丁已交付',
      verified: false,
      independentVerification: false,
      candidateDigest: 'sha256:digest_desktop_exit_v1',
      baselineCommit: 'commit_base_001',
      recordedAtMs: nowMs - 90 * 60 * 1000,
      summary: 'Patch artifact exported; awaiting merge and independent re-verification.',
    },
    {
      id: 'ev-force-kill-unverified',
      evidenceId: 'ev-force-kill-unverified',
      taskId: 'task-0c-force-kill',
      conditionId: 'G-0C-FORCE-KILL',
      claimedMilestone: 'merged_and_reverified',
      milestone: 'execution_completed',
      verified: false,
      independentVerification: false,
      candidateDigest: 'sha256:digest_force_kill_v1',
      baselineCommit: 'commit_base_001',
      recordedAtMs: nowMs - 75 * 60 * 1000,
      summary: 'Worker reported completion, but verified=false caps milestone at execution_completed.',
    },
    {
      id: 'ev-reopen-stale',
      evidenceId: 'ev-reopen-stale',
      taskId: 'task-0c-reopen',
      conditionId: 'G-0C-REOPEN-RECOVERY',
      milestone: 'stale_needs_reverify',
      previousMilestone: 'merged_and_reverified',
      verified: false,
      independentVerification: false,
      candidateDigest: 'sha256:digest_reopen_v1_old',
      currentCandidateDigest: 'sha256:digest_reopen_v2_new',
      baselineCommit: 'commit_base_001',
      currentBaselineCommit: 'commit_base_002',
      staleReason: 'candidateDigest_mismatch',
      recordedAtMs: nowMs - 150 * 60 * 1000,
      summary: 'Previous verification invalidated because candidateDigest changed.',
    },
    {
      id: 'ev-m09-counterexample',
      evidenceId: 'ev-m09-counterexample',
      taskId: 'task-05b-m09-concurrency',
      conditionId: 'M09',
      metricId: 'M09',
      m09Stage: 'defined_counterexample',
      milestone: 'merged_and_reverified',
      label: '已合入并复验',
      verified: true,
      independentVerification: true,
      candidateDigest: 'sha256:digest_m09_v1',
      baselineCommit: 'commit_base_002',
      recordedAtMs: nowMs - 65 * 60 * 1000,
      summary: 'M09 defined_counterexample reproduced and verified.',
    },
    {
      id: 'ev-m09-real-concurrency',
      evidenceId: 'ev-m09-real-concurrency',
      taskId: 'task-05b-m09-concurrency',
      conditionId: 'M09',
      metricId: 'M09',
      m09Stage: 'real_concurrency_passed',
      milestone: 'execution_completed',
      verified: false,
      independentVerification: false,
      candidateDigest: 'sha256:digest_m09_v1',
      baselineCommit: 'commit_base_002',
      recordedAtMs: nowMs - 48 * 60 * 1000,
      summary: 'M09 real_concurrency_passed has not yet passed independent verification.',
    },
    {
      id: 'ev-0a-contract-lock',
      evidenceId: 'ev-0a-contract-lock',
      taskId: 'task-0a-schema-lock',
      conditionId: 'G-0A-CONTRACT-LOCK',
      milestone: 'merged_and_reverified',
      label: '已合入并复验',
      verified: true,
      independentVerification: true,
      candidateDigest: 'sha256:digest_0a_lock_v1',
      baselineCommit: 'commit_base_001',
      recordedAtMs: nowMs - 120 * 60 * 1000,
      summary: 'Core contract lock merged and independently re-verified.',
    },
  ];

  return {
    generatedAtMs: nowMs,
    nowMs,
    lastSyncAtMs,
    lastBusinessProgressAtMs,
    syncMeta: {
      source: 'demo_fixture',
      lastSyncAtMs,
      lastBusinessProgressAtMs,
    },
    bindings,
    tasks,
    jobs: tasks,
    events,
    evidence,
    unboundJobs: tasks.filter((t) => !t.conditionId),
  };
}

/**
 * Generates a deterministic long-list dataset (default 120 items) extending the demo dataset
 * for pagination, filtering, and large-list UI/engine stress testing.
 */
export function createLongListDataset(count = 120) {
  const base = createDemoDataset();
  const targetCount = Math.max(base.tasks.length, Number(count) || 120);
  const tasks = [...base.tasks];
  const evidence = [...base.evidence];
  const events = [...base.events];

  const sessions = ['sess-alpha', 'sess-beta', 'sess-gamma', 'sess-delta'];
  const runs = ['run-alpha-01', 'run-beta-02', 'run-gamma-03', 'run-delta-04'];
  const categories = ['permission', 'conflict', 'review', 'stale', 'failure'];
  const subStages = [
    { phaseId: 'phase-0', subStageId: '0A', conditionId: 'G-0A-CONTRACT-LOCK' },
    { phaseId: 'phase-0', subStageId: '0B', conditionId: 'G-0B-GATE-VERIFY' },
    { phaseId: 'phase-0', subStageId: '0C', conditionId: 'G-0C-DESKTOP-EXIT' },
    { phaseId: 'phase-0.5', subStageId: '0.5A', conditionId: 'G-05A-WORKTREE-ISOLATION' },
    { phaseId: 'phase-0.5', subStageId: '0.5B', conditionId: 'G-05B-REPLAY-STABILITY' },
  ];

  for (let i = tasks.length; i < targetCount; i += 1) {
    const isUnbound = i % 10 === 0;
    const stage = subStages[i % subStages.length];
    const needsMe = i % 7 === 0;
    const isVerified = !isUnbound && !needsMe && i % 4 === 0;
    const isFreePool = i % 3 !== 0;
    const taskId = `task-long-${String(i + 1).padStart(3, '0')}`;
    const wtId = `wt_long_${String((i % 12) + 1).padStart(2, '0')}`;
    const updatedAtMs = BASE_TS_MS - (i + 1) * 60 * 1000;

    const task = {
      taskId,
      logicalTaskId: taskId,
      jobId: `job-${taskId}-att1`,
      attempt: 1,
      attemptId: 'att-1',
      sessionId: sessions[i % sessions.length],
      runId: runs[i % runs.length],
      phaseId: isUnbound ? null : stage.phaseId,
      subStageId: isUnbound ? null : stage.subStageId,
      conditionId: isUnbound ? null : stage.conditionId,
      legacyId: null,
      title: isUnbound
        ? `Unbound synthetic job #${i + 1}`
        : `Synthetic verification task #${i + 1} (${stage.subStageId})`,
      reason: needsMe
        ? `Requires attention (${categories[i % categories.length]})`
        : isVerified
          ? 'Merged and independently re-verified'
          : 'In progress',
      status: needsMe ? 'blocked' : isVerified ? 'completed' : 'running',
      needsMe,
      needsMeCategory: needsMe ? categories[i % categories.length] : null,
      milestone: isVerified ? 'merged_and_reverified' : needsMe ? 'execution_completed' : 'in_progress',
      milestoneLabel: isVerified ? '已合入并复验' : undefined,
      verified: isVerified,
      independentVerification: isVerified,
      worktreeId: wtId,
      worktreePath: `worktrees/${wtId}`,
      changedFiles: [`crates/soma-core/src/module_${(i % 8) + 1}.rs`],
      candidateDigest: `sha256:digest_long_${i + 1}`,
      baselineCommit: 'commit_base_002',
      costKnown: !isFreePool,
      costTier: isFreePool ? 'free_pool' : 'standard',
      costUsd: isFreePool ? null : Number(((i % 9) * 0.05 + 0.05).toFixed(2)),
      updatedAtMs,
      createdAtMs: updatedAtMs - 15 * 60 * 1000,
    };

    tasks.push(task);

    if (isVerified) {
      evidence.push({
        id: `ev-${taskId}`,
        evidenceId: `ev-${taskId}`,
        taskId,
        conditionId: stage.conditionId,
        milestone: 'merged_and_reverified',
        label: '已合入并复验',
        verified: true,
        independentVerification: true,
        candidateDigest: task.candidateDigest,
        baselineCommit: task.baselineCommit,
        recordedAtMs: updatedAtMs,
        summary: `Independent verification passed for ${taskId}.`,
      });
    }
  }

  return {
    ...base,
    tasks,
    jobs: tasks,
    events,
    evidence,
    unboundJobs: tasks.filter((t) => !t.conditionId),
  };
}

/**
 * Computes a projection from the demo dataset using the supplied (or default) manifest.
 */
export function createDemoProjection(manifest) {
  const resolvedManifest = manifest ?? loadManifest();
  const dataset = createDemoDataset();
  return computeProjection(resolvedManifest, dataset);
}
