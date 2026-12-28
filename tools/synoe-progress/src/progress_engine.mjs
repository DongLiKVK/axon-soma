import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const DEFAULT_MANIFEST_PATH = path.resolve(__dirname, '../data/v1_1_plan_manifest.json');

export const MILESTONES = Object.freeze([
  'execution_completed',
  'candidate_produced',
  'tests_passed',
  'review_passed',
  'acceptance_passed',
  'delivered',
]);

export const MILESTONE_LABELS = Object.freeze({
  in_progress: '进行中',
  execution_completed: '执行已完成',
  candidate_produced: '候选产物已生成',
  tests_passed: '测试已通过',
  review_passed: '复核已通过',
  acceptance_passed: '独立验收已通过',
  delivered: '已交付',
  artifact_exported: '补丁已交付',
  merged_and_reverified: '已合入并复验',
  stale_needs_reverify: '历史 / 待复验',
});

export const NEEDS_ME_CATEGORIES = Object.freeze([
  'permission',
  'resource',
  'unknown_write',
  'acceptance_failed',
  'pending_merge_auth',
]);

export const NEEDS_ME_LABELS = Object.freeze({
  permission: '权限',
  resource: '资源',
  unknown_write: '未知写入',
  acceptance_failed: '验收失败',
  pending_merge_auth: '待合入授权',
});

const NEEDS_ME_ALIAS_MAP = Object.freeze({
  permission: 'permission',
  permissions: 'permission',
  auth: 'permission',
  resource: 'resource',
  quota: 'resource',
  capacity: 'resource',
  unknown_write: 'unknown_write',
  unknown: 'unknown_write',
  conflict: 'unknown_write',
  stale: 'unknown_write',
  acceptance_failed: 'acceptance_failed',
  failure: 'acceptance_failed',
  failed: 'acceptance_failed',
  test_failed: 'acceptance_failed',
  pending_merge_auth: 'pending_merge_auth',
  merge: 'pending_merge_auth',
  review: 'pending_merge_auth',
  approval: 'pending_merge_auth',
});

const DELIVERY_MILESTONES = new Set([
  'delivered',
  'artifact_exported',
  'merged_and_reverified',
]);

const KNOWN_MILESTONE_ORDER = new Map([
  ['in_progress', 0],
  ['execution_completed', 1],
  ['candidate_produced', 2],
  ['tests_passed', 3],
  ['review_passed', 4],
  ['acceptance_passed', 5],
  ['artifact_exported', 6],
  ['delivered', 6],
  ['merged_and_reverified', 7],
]);

const TERMINAL_STATUSES = new Set([
  'completed',
  'succeeded',
  'success',
  'done',
  'failed',
  'error',
  'cancelled',
  'canceled',
  'aborted',
  'timed_out',
  'timeout',
  'blocked',
]);

const REFINED_SCOPE_STATUS = 'scope_to_be_refined';

function toNonEmptyString(val) {
  if (typeof val !== 'string') return null;
  const trimmed = val.trim();
  return trimmed.length > 0 ? trimmed : null;
}

function toFiniteNumber(val, fallback = 0) {
  if (val == null || val === '') return fallback;
  const n = Number(val);
  return Number.isFinite(n) ? n : fallback;
}

function parseAttemptNumber(item) {
  if (!item || typeof item !== 'object') return 0;
  if (Number.isFinite(Number(item.attempt)) && item.attempt !== '' && item.attempt != null) {
    return Number(item.attempt);
  }
  if (Number.isFinite(Number(item.attemptSeq)) && item.attemptSeq !== '' && item.attemptSeq != null) {
    return Number(item.attemptSeq);
  }
  const attId = toNonEmptyString(item.attemptId);
  if (attId) {
    const m = attId.match(/(\d+)$/);
    if (m) return Number(m[1]);
  }
  return 0;
}

function getLegacyAllowedMap(manifest) {
  const policy = manifest?.legacyMappingPolicy ?? manifest?.legacyPolicy ?? {};
  const allowed = policy?.allowedExplicit ?? {};
  const out = new Map();
  for (const [legacyId, list] of Object.entries(allowed)) {
    out.set(String(legacyId), new Set(Array.isArray(list) ? list.map(String) : []));
  }
  return out;
}

function getLegacyForbiddenSet(manifest) {
  const policy = manifest?.legacyMappingPolicy ?? manifest?.legacyPolicy ?? {};
  const forbid = Array.isArray(policy?.forbidAutoMap) ? policy.forbidAutoMap : [];
  return new Set(forbid.map(String));
}

function normalizePhaseId(rawPhaseId) {
  if (rawPhaseId == null) return null;
  const s = String(rawPhaseId).trim();
  if (!s) return null;
  return s.replace(/^phase[-_ ]?/i, '');
}

function isUnrefinedPhase(phase) {
  if (!phase) return false;
  return (
    phase.scopeStatus === REFINED_SCOPE_STATUS ||
    phase.status === REFINED_SCOPE_STATUS
  );
}

/**
 * Load and validate the V1.1 plan manifest JSON.
 * Preserves all canonical fields from `v1_1_plan_manifest.json` and exposes
 * normalized aliases (`metrics`, `gates`, `legacyPolicy`) for downstream consumers.
 */
export function loadManifest(manifestPath) {
  const target = manifestPath ? path.resolve(manifestPath) : DEFAULT_MANIFEST_PATH;
  const rawText = fs.readFileSync(target, 'utf8');
  const raw = JSON.parse(rawText);

  if (!raw || typeof raw !== 'object') {
    throw new Error('Manifest must be a JSON object');
  }
  if (!Array.isArray(raw.phases) || raw.phases.length === 0) {
    throw new Error('Manifest must define a non-empty phases array');
  }

  const acceptanceMatrix = Array.isArray(raw.acceptanceMatrix)
    ? raw.acceptanceMatrix
    : Array.isArray(raw.metrics)
      ? raw.metrics
      : [];

  const legacyMappingPolicy =
    raw.legacyMappingPolicy && typeof raw.legacyMappingPolicy === 'object'
      ? raw.legacyMappingPolicy
      : raw.legacyPolicy && typeof raw.legacyPolicy === 'object'
        ? raw.legacyPolicy
        : { allowedExplicit: {}, forbidAutoMap: [] };

  const conditions = [];
  const seenConditionIds = new Set();
  for (const cond of Array.isArray(raw.conditions) ? raw.conditions : []) {
    if (!cond || typeof cond !== 'object' || !cond.id) continue;
    if (seenConditionIds.has(cond.id)) continue;
    seenConditionIds.add(cond.id);
    conditions.push(cond);
  }

  return {
    ...raw,
    milestones: Array.isArray(raw.milestones) && raw.milestones.length === 6
      ? raw.milestones
      : [...MILESTONES],
    conditions,
    acceptanceMatrix,
    metrics: acceptanceMatrix,
    gates: acceptanceMatrix,
    legacyMappingPolicy,
    legacyPolicy: legacyMappingPolicy,
  };
}

/**
 * Validate a binding record against the V1.1 manifest policy.
 * Accepts both `(binding, manifest)` and `(manifest, binding)`.
 * Supports both single-condition legacy binding objects and `cli_register.mjs`
 * multi-condition job binding objects.
 */
export function validateBinding(arg1, arg2) {
  let binding = arg1;
  let manifest = arg2;

  // Allow (manifest, binding) argument order defensively.
  if (
    arg1 &&
    typeof arg1 === 'object' &&
    Array.isArray(arg1.phases) &&
    arg1.schemaVersion &&
    !(arg2 && Array.isArray(arg2.phases) && arg2.schemaVersion)
  ) {
    manifest = arg1;
    binding = arg2;
  }

  const resolvedManifest = manifest ?? loadManifest();
  const errors = [];

  if (!binding || typeof binding !== 'object') {
    return {
      ok: false,
      valid: false,
      errors: ['binding must be an object'],
      binding: null,
    };
  }

  const allowedLegacyMap = getLegacyAllowedMap(resolvedManifest);
  const forbidSet = getLegacyForbiddenSet(resolvedManifest);
  const conditionsList = Array.isArray(resolvedManifest.conditions) ? resolvedManifest.conditions : [];
  const validConditionIds = new Set(conditionsList.map((c) => String(c.id)));
  const phasesById = new Map(
    (resolvedManifest.phases ?? []).map((p) => [normalizePhaseId(p.id), p]),
  );

  const normalizedPhaseId = normalizePhaseId(binding.phaseId);
  if (binding.autoMapped === true) {
    errors.push('autoMapped bindings are forbidden');
  }
  if (normalizedPhaseId) {
    if (forbidSet.has(normalizedPhaseId)) {
      errors.push(`Phase ${normalizedPhaseId} forbids automatic mapping`);
    }
    const phase = phasesById.get(normalizedPhaseId);
    if (phase && isUnrefinedPhase(phase)) {
      errors.push(`Phase ${normalizedPhaseId} is scope_to_be_refined and cannot accept auto/unrefined bindings`);
    }
  }

  // Shape A: cli_register.mjs binding ({ jobId, conditions: [...], legacyBatch })
  const hasConditionsArray = Array.isArray(binding.conditions);
  if (hasConditionsArray || (typeof binding.jobId === 'string' && !binding.conditionId && !binding.legacyId)) {
    const jobId = toNonEmptyString(binding.jobId);
    if (!jobId) {
      errors.push('jobId is required and must be a non-empty string');
    }

    const rawConditions = Array.isArray(binding.conditions) ? binding.conditions : [];
    const dedupedConditions = [];
    for (const c of rawConditions) {
      const id = toNonEmptyString(c);
      if (id && !dedupedConditions.includes(id)) dedupedConditions.push(id);
    }

    if (dedupedConditions.length === 0) {
      errors.push('conditions must be a non-empty array of manifest condition IDs');
    }

    const isLegacy1a = Boolean(binding.legacyBatch) || binding.legacyId === '1a';
    const allowed1a = allowedLegacyMap.get('1a') ?? new Set(['G-0C-STOP-NO-NEW-DISPATCH']);

    for (const condId of dedupedConditions) {
      if (!validConditionIds.has(condId)) {
        errors.push(`Unknown conditionId: ${condId}`);
        continue;
      }
      if (isLegacy1a && !allowed1a.has(condId)) {
        errors.push(`Legacy batch 1a may ONLY map to ${[...allowed1a].join(', ')}; rejected ${condId}`);
      }
    }

    if (binding.legacyId && binding.legacyId !== '1a') {
      errors.push(`Legacy ID "${binding.legacyId}" is forbidden from mapping`);
    }

    const ok = errors.length === 0;
    return {
      ok,
      valid: ok,
      errors,
      binding: ok ? { ...binding, jobId, conditions: dedupedConditions } : null,
    };
  }

  // Shape B: single-condition / legacy binding ({ legacyId?, conditionId?, explicit? })
  const legacyId = toNonEmptyString(binding.legacyId);
  const conditionId = toNonEmptyString(binding.conditionId);

  if (legacyId) {
    if (forbidSet.has(legacyId) && !allowedLegacyMap.has(legacyId)) {
      errors.push(`Legacy ID "${legacyId}" is forbidden from mapping`);
    } else if (!allowedLegacyMap.has(legacyId)) {
      errors.push(`Legacy ID "${legacyId}" has no explicit mapping rule`);
    } else {
      const allowedTargets = allowedLegacyMap.get(legacyId);
      if (binding.explicit === false) {
        errors.push(`Legacy ID "${legacyId}" requires explicit=true binding`);
      }
      if (!conditionId) {
        errors.push(`Legacy ID "${legacyId}" requires an explicit conditionId`);
      } else if (!allowedTargets.has(conditionId)) {
        errors.push(
          `Legacy ID "${legacyId}" may ONLY map to ${[...allowedTargets].join(', ')}; rejected ${conditionId}`,
        );
      }
    }
  } else if (!conditionId) {
    errors.push('Binding must specify conditionId or conditions');
  } else if (!validConditionIds.has(conditionId)) {
    errors.push(`Unknown conditionId: ${conditionId}`);
  }

  const ok = errors.length === 0;
  return {
    ok,
    valid: ok,
    errors,
    binding: ok ? { ...binding } : null,
  };
}

/**
 * Normalize cost/usage data so unknown or free_pool usage is NEVER coerced to $0.
 */
export function normalizeUsage(item) {
  const usage = item?.usage && typeof item.usage === 'object' ? item.usage : {};
  const costTier = toNonEmptyString(item?.costTier ?? usage.costTier) ?? 'unknown';
  const rawCost = item?.costUsd ?? usage.costUsd;
  const parsedCost = rawCost == null || rawCost === '' ? null : Number(rawCost);
  const hasExplicitKnownFlag =
    typeof item?.costKnown === 'boolean' || typeof usage.costKnown === 'boolean';
  const costKnownFlag =
    typeof item?.costKnown === 'boolean'
      ? item.costKnown
      : typeof usage.costKnown === 'boolean'
        ? usage.costKnown
        : parsedCost !== null && Number.isFinite(parsedCost);

  const isUnknown = !costKnownFlag || (costTier === 'free_pool' && !hasExplicitKnownFlag && (parsedCost === null || parsedCost === 0));
  const finalCostKnown = !isUnknown && parsedCost !== null && Number.isFinite(parsedCost);
  const finalCostUsd = finalCostKnown ? parsedCost : null;

  const display = finalCostKnown
    ? `$${finalCostUsd.toFixed(2)}`
    : costTier === 'free_pool'
      ? '未知账（free_pool）'
      : '未提供';

  return {
    promptTokens: toFiniteNumber(usage.promptTokens, 0),
    completionTokens: toFiniteNumber(usage.completionTokens, 0),
    cachedPromptTokens: toFiniteNumber(usage.cachedPromptTokens, 0),
    totalTokens: toFiniteNumber(usage.totalTokens, 0),
    costTier,
    costKnown: finalCostKnown,
    costUsd: finalCostUsd,
    display,
  };
}

function normalizeNeedsMeCategory(rawCategory, reason = '') {
  const key = toNonEmptyString(rawCategory)?.toLowerCase();
  if (key && NEEDS_ME_ALIAS_MAP[key]) {
    return NEEDS_ME_ALIAS_MAP[key];
  }
  const text = `${key ?? ''} ${String(reason ?? '')}`.toLowerCase();
  if (/permission|auth|approval|elevated|权限/.test(text)) return 'permission';
  if (/resource|quota|capacity|limit|资源|配额/.test(text)) return 'resource';
  if (/conflict|stale|digest|unknown|write|冲突|未知写入|过期/.test(text)) return 'unknown_write';
  if (/fail|error|race|验收失败|失败/.test(text)) return 'acceptance_failed';
  if (/merge|review|合入|待复核/.test(text)) return 'pending_merge_auth';
  return 'pending_merge_auth';
}

function dedupeAndOrderEvents(rawEvents) {
  const seenKeys = new Set();
  const deduped = [];

  for (const ev of Array.isArray(rawEvents) ? rawEvents : []) {
    if (!ev || typeof ev !== 'object') continue;
    const key =
      toNonEmptyString(ev.eventId) ??
      [
        ev.logicalTaskId ?? ev.taskId ?? ev.jobId ?? '',
        parseAttemptNumber(ev),
        ev.seq ?? '',
        ev.status ?? '',
        ev.milestone ?? '',
      ].join('::');
    if (seenKeys.has(key)) continue;
    seenKeys.add(key);
    deduped.push(ev);
  }

  const latestByLogicalTask = new Map();
  const timelineByLogicalTask = new Map();

  for (const ev of deduped) {
    const logicalId = toNonEmptyString(ev.logicalTaskId ?? ev.taskId ?? ev.jobId);
    if (!logicalId) continue;

    if (!timelineByLogicalTask.has(logicalId)) {
      timelineByLogicalTask.set(logicalId, []);
    }
    timelineByLogicalTask.get(logicalId).push(ev);

    const prev = latestByLogicalTask.get(logicalId);
    if (!prev || compareAttemptOrder(ev, prev) > 0) {
      latestByLogicalTask.set(logicalId, ev);
    }
  }

  for (const list of timelineByLogicalTask.values()) {
    list.sort((a, b) => compareAttemptOrder(b, a));
  }

  return { deduped, latestByLogicalTask, timelineByLogicalTask };
}

function compareAttemptOrder(a, b) {
  const attDiff = parseAttemptNumber(a) - parseAttemptNumber(b);
  if (attDiff !== 0) return attDiff;
  const seqDiff = toFiniteNumber(a?.seq, 0) - toFiniteNumber(b?.seq, 0);
  if (seqDiff !== 0) return seqDiff;
  const tsA = toFiniteNumber(a?.timestampMs ?? a?.updatedAtMs ?? a?.recordedAtMs, 0);
  const tsB = toFiniteNumber(b?.timestampMs ?? b?.updatedAtMs ?? b?.recordedAtMs, 0);
  return tsA - tsB;
}

function isEvidenceStale(evRecord, task) {
  if (!evRecord || typeof evRecord !== 'object') return { stale: false, reason: null };

  if (evRecord.milestone === 'stale_needs_reverify' || evRecord.milestoneReached === 'stale_needs_reverify') {
    return {
      stale: true,
      reason: evRecord.staleReason ?? 'marked_stale_needs_reverify',
    };
  }

  const currentDigest = toNonEmptyString(task?.candidateDigest ?? evRecord.currentCandidateDigest);
  const evidenceDigest = toNonEmptyString(evRecord.candidateDigest);
  if (currentDigest && evidenceDigest && currentDigest !== evidenceDigest) {
    return { stale: true, reason: 'candidateDigest_mismatch' };
  }

  const currentBase = toNonEmptyString(task?.baselineCommit ?? evRecord.currentBaselineCommit);
  const evidenceBase = toNonEmptyString(evRecord.baselineCommit);
  if (currentBase && evidenceBase && currentBase !== evidenceBase) {
    return { stale: true, reason: 'baselineCommit_mismatch' };
  }

  return { stale: false, reason: null };
}

function buildMilestoneChain(effectiveMilestone, { stale = false, capped = false } = {}) {
  const reachedRank = stale
    ? 1
    : (KNOWN_MILESTONE_ORDER.get(effectiveMilestone) ?? 0);

  return MILESTONES.map((stepId, idx) => {
    const stepRank = idx + 1;
    const reached = !stale && reachedRank >= stepRank;
    const active =
      (!stale && reachedRank === stepRank) ||
      (stale && stepId === 'execution_completed');
    return {
      id: stepId,
      label: MILESTONE_LABELS[stepId] ?? stepId,
      reached,
      active,
      stale: stale && stepId === 'execution_completed',
      capped: capped && stepId === 'execution_completed',
    };
  });
}

function evaluateTaskMilestone(task, matchedEvidence) {
  const statusLower = String(task?.status ?? '').toLowerCase();
  const rawTaskMilestone = toNonEmptyString(task?.milestone);
  const rawEvMilestone = toNonEmptyString(
    matchedEvidence?.milestone ?? matchedEvidence?.milestoneReached,
  );

  // Explicit stale evidence or digest/baseline mismatch takes precedence.
  const staleCheck = isEvidenceStale(matchedEvidence, task);
  if (staleCheck.stale || rawTaskMilestone === 'stale_needs_reverify') {
    const reason = staleCheck.reason ?? 'evidence_invalidated';
    return {
      milestone: 'stale_needs_reverify',
      milestoneLabel: MILESTONE_LABELS.stale_needs_reverify,
      stale: true,
      staleReason: reason,
      verified: false,
      independentVerification: false,
      capped: false,
      deliveryMode: null,
      deliveryLabel: null,
      milestoneChain: buildMilestoneChain('stale_needs_reverify', { stale: true }),
    };
  }

  const evidenceVerified =
    matchedEvidence != null &&
    matchedEvidence.verified === true &&
    matchedEvidence.independentVerification !== false;
  const taskVerified =
    task?.verified === true &&
    task?.independentVerification !== false;
  const verified = evidenceVerified || (matchedEvidence == null && taskVerified);

  const deliveryMode =
    toNonEmptyString(matchedEvidence?.deliveryMode ?? task?.deliveryMode) ??
    (rawEvMilestone === 'artifact_exported' || rawTaskMilestone === 'artifact_exported'
      ? 'artifact_exported'
      : rawEvMilestone === 'merged_and_reverified' || rawTaskMilestone === 'merged_and_reverified'
        ? 'merged_and_reverified'
        : null);

  const deliveryLabel = deliveryMode ? (MILESTONE_LABELS[deliveryMode] ?? deliveryMode) : null;

  if (!verified) {
    const isInProgress =
      !TERMINAL_STATUSES.has(statusLower) &&
      (statusLower === 'running' ||
        statusLower === 'queued' ||
        statusLower === 'pending' ||
        rawTaskMilestone === 'in_progress');
    const isArtifactExported =
      deliveryMode === 'artifact_exported' || rawTaskMilestone === 'artifact_exported';
    const claimedHigher =
      KNOWN_MILESTONE_ORDER.get(toNonEmptyString(task?.claimedMilestone ?? rawTaskMilestone)) > 1;
    const effective = isInProgress ? 'in_progress' : 'execution_completed';
    return {
      milestone: effective,
      milestoneLabel: isArtifactExported
        ? MILESTONE_LABELS.artifact_exported
        : MILESTONE_LABELS[effective] ?? effective,
      stale: false,
      staleReason: null,
      verified: false,
      independentVerification: false,
      capped: !isInProgress && claimedHigher,
      deliveryMode,
      deliveryLabel,
      milestoneChain: buildMilestoneChain(effective, { capped: !isInProgress && claimedHigher }),
    };
  }

  const chosen =
    DELIVERY_MILESTONES.has(rawEvMilestone)
      ? rawEvMilestone
      : DELIVERY_MILESTONES.has(rawTaskMilestone)
        ? rawTaskMilestone
        : rawEvMilestone ?? rawTaskMilestone ?? 'acceptance_passed';

  return {
    milestone: chosen,
    milestoneLabel: MILESTONE_LABELS[chosen] ?? chosen,
    stale: false,
    staleReason: null,
    verified: true,
    independentVerification: true,
    capped: false,
    deliveryMode,
    deliveryLabel,
    milestoneChain: buildMilestoneChain(chosen),
  };
}

function buildConditionBindingIndex(bindings, manifest) {
  const byJobId = new Map();
  const allowedLegacyMap = getLegacyAllowedMap(manifest);
  const validConditionIds = new Set((manifest.conditions ?? []).map((c) => String(c.id)));

  for (const b of Array.isArray(bindings) ? bindings : []) {
    if (!b || typeof b !== 'object') continue;
    const check = validateBinding(b, manifest);
    if (!check.ok) continue;

    if (toNonEmptyString(b.jobId)) {
      const jobId = b.jobId.trim();
      const conds = Array.isArray(b.conditions)
        ? b.conditions
        : b.conditionId
          ? [b.conditionId]
          : [];
      byJobId.set(jobId, {
        ...b,
        conditions: conds.filter((id) => validConditionIds.has(String(id))),
      });
    }

    if (b.legacyId && allowedLegacyMap.has(String(b.legacyId)) && b.explicit !== false) {
      const allowed = allowedLegacyMap.get(String(b.legacyId));
      if (b.conditionId && allowed.has(String(b.conditionId))) {
        byJobId.set(`legacy::${b.legacyId}`, {
          ...b,
          conditions: [String(b.conditionId)],
        });
      }
    }
  }

  return byJobId;
}

function resolveTaskConditionId(task, bindingIndex, manifest) {
  const jobId = toNonEmptyString(task?.jobId ?? task?.taskId);
  const directBinding = jobId ? bindingIndex.get(jobId) : null;
  if (directBinding && directBinding.conditions.length > 0) {
    return {
      conditionId: directBinding.conditions[0],
      conditionIds: directBinding.conditions,
      bound: true,
      bindingSource: 'explicit_job_binding',
    };
  }

  const legacyId = toNonEmptyString(task?.legacyId);
  if (legacyId) {
    const allowedMap = getLegacyAllowedMap(manifest);
    const allowed = allowedMap.get(legacyId);
    const explicitCond = toNonEmptyString(task?.conditionId);
    if (allowed && task?.explicitBinding !== false && explicitCond && allowed.has(explicitCond)) {
      return {
        conditionId: explicitCond,
        conditionIds: [explicitCond],
        bound: true,
        bindingSource: 'explicit_legacy_binding',
      };
    }
    // Never auto-map 1b or disallowed legacy bindings.
    if (!allowed || !explicitCond || !allowed.has(explicitCond)) {
      return {
        conditionId: null,
        conditionIds: [],
        bound: false,
        bindingSource: 'legacy_rejected',
      };
    }
  }

  const directCond = toNonEmptyString(task?.conditionId);
  if (directCond) {
    return {
      conditionId: directCond,
      conditionIds: [directCond],
      bound: true,
      bindingSource: 'task_condition',
    };
  }

  return {
    conditionId: null,
    conditionIds: [],
    bound: false,
    bindingSource: 'unbound',
  };
}

function pickPrimaryEvidence(evidenceRecords, task) {
  const taskId = toNonEmptyString(task?.taskId ?? task?.logicalTaskId);
  const condId = toNonEmptyString(task?.conditionId);
  const matches = evidenceRecords.filter((ev) => {
    if (!ev || typeof ev !== 'object') return false;
    if (taskId && ev.taskId && ev.taskId === taskId) return true;
    if (!ev.taskId && condId && ev.conditionId === condId) return true;
    return false;
  });

  if (matches.length === 0) return null;
  // Prefer most recent evidence record by recordedAtMs/updatedAtMs.
  matches.sort((a, b) => {
    const ta = toFiniteNumber(a.updatedAtMs ?? a.recordedAtMs, 0);
    const tb = toFiniteNumber(b.updatedAtMs ?? b.recordedAtMs, 0);
    return tb - ta;
  });
  return matches[0];
}

function normalizeInputArgs(arg1, arg2, arg3) {
  if (
    arg1 &&
    typeof arg1 === 'object' &&
    !Array.isArray(arg1) &&
    (Object.hasOwn(arg1, 'manifest') ||
      Object.hasOwn(arg1, 'bindings') ||
      Object.hasOwn(arg1, 'evidence') ||
      Object.hasOwn(arg1, 'evidenceRecords') ||
      Object.hasOwn(arg1, 'jobs') ||
      Object.hasOwn(arg1, 'axonJobs'))
  ) {
    return {
      manifest: arg1.manifest ?? loadManifest(),
      bindings: Array.isArray(arg1.bindings) ? arg1.bindings : [],
      evidence: Array.isArray(arg1.evidence)
        ? arg1.evidence
        : Array.isArray(arg1.evidenceRecords)
          ? arg1.evidenceRecords
          : [],
      rawTasks: Array.isArray(arg1.tasks)
        ? arg1.tasks
        : Array.isArray(arg1.jobs)
          ? arg1.jobs
          : Array.isArray(arg1.axonJobs)
            ? arg1.axonJobs
            : [],
      events: Array.isArray(arg1.events) ? arg1.events : [],
      filters: arg1.filters ?? arg2 ?? null,
      nowMs: arg1.nowMs ?? arg1.generatedAtMs ?? Date.now(),
      lastSyncAtMs: arg1.lastSyncAtMs ?? arg1.syncMeta?.lastSyncAtMs ?? null,
      lastBusinessProgressAtMs:
        arg1.lastBusinessProgressAtMs ?? arg1.syncMeta?.lastBusinessProgressAtMs ?? null,
      connectionState: arg1.connectionState ?? 'unknown',
      offline: Boolean(arg1.offline),
      axonSource: arg1.axonSource ?? null,
      status: arg1.status ?? arg1.axonStatus ?? null,
      health: arg1.health ?? null,
    };
  }

  const manifest = arg1 ?? loadManifest();
  const dataset = arg2 && typeof arg2 === 'object' ? arg2 : {};
  return {
    manifest,
    bindings: Array.isArray(dataset.bindings) ? dataset.bindings : [],
    evidence: Array.isArray(dataset.evidence)
      ? dataset.evidence
      : Array.isArray(dataset.evidenceRecords)
        ? dataset.evidenceRecords
        : [],
    rawTasks: Array.isArray(dataset.tasks)
      ? dataset.tasks
      : Array.isArray(dataset.jobs)
        ? dataset.jobs
        : [],
    events: Array.isArray(dataset.events) ? dataset.events : [],
    filters: arg3 ?? dataset.filters ?? null,
    nowMs: dataset.nowMs ?? dataset.generatedAtMs ?? Date.now(),
    lastSyncAtMs: dataset.lastSyncAtMs ?? dataset.syncMeta?.lastSyncAtMs ?? null,
    lastBusinessProgressAtMs:
      dataset.lastBusinessProgressAtMs ?? dataset.syncMeta?.lastBusinessProgressAtMs ?? null,
    connectionState: dataset.connectionState ?? (dataset.syncMeta?.source === 'demo_fixture' ? 'demo' : 'unknown'),
    offline: Boolean(dataset.offline),
    axonSource: dataset.axonSource ?? null,
    status: dataset.status ?? null,
    health: dataset.health ?? null,
  };
}

function buildNeedsMeGroups(tasks) {
  const groups = {
    permission: [],
    resource: [],
    unknown_write: [],
    acceptance_failed: [],
    pending_merge_auth: [],
  };

  for (const task of tasks) {
    const needsAttention =
      task.needsMe === true ||
      task.status === 'blocked' ||
      task.status === 'failed' ||
      task.milestone === 'stale_needs_reverify';
    if (!needsAttention) continue;

    const category = normalizeNeedsMeCategory(
      task.needsMeCategory ?? (task.milestone === 'stale_needs_reverify' ? 'unknown_write' : task.status),
      task.reason,
    );

    groups[category].push({
      id: task.taskId ?? task.jobId,
      taskId: task.taskId ?? task.jobId,
      jobId: task.jobId,
      conditionId: task.conditionId,
      title: task.title,
      reason: task.reason,
      status: task.status,
      milestone: task.milestone,
      category,
      categoryLabel: NEEDS_ME_LABELS[category],
      rawCategory: task.needsMeCategory ?? null,
      worktreeId: task.worktreeId ?? null,
      costDisplay: task.costDisplay,
      costTier: task.costTier,
      costKnown: task.costKnown,
      readOnly: true,
    });
  }

  const totalCount = NEEDS_ME_CATEGORIES.reduce((sum, key) => sum + groups[key].length, 0);
  return {
    totalCount,
    readOnly: true,
    labels: NEEDS_ME_LABELS,
    groups,
    byCategory: groups,
  };
}

function evaluateM09Split(matrixEntry, evidenceRecords) {
  const subChecks = Array.isArray(matrixEntry.subChecks) && matrixEntry.subChecks.length > 0
    ? matrixEntry.subChecks
    : ['defined_counterexample', 'real_concurrency_passed'];

  const result = {};
  for (const checkName of subChecks) {
    const matched = evidenceRecords.filter(
      (ev) =>
        ev &&
        (ev.matrixId === 'M09' || ev.metricId === 'M09' || ev.conditionId === 'M09') &&
        (ev.m09SubCheck === checkName || ev.m09Stage === checkName),
    );
    const verifiedPassed = matched.some(
      (ev) =>
        ev.verified === true &&
        ev.independentVerification !== false &&
        ev.passed !== false &&
        ev.milestone !== 'stale_needs_reverify',
    );
    result[checkName] = {
      id: checkName,
      verified: verifiedPassed,
      status: verifiedPassed ? 'passed' : matched.length > 0 ? 'pending_verification' : 'not_started',
      evidenceIds: matched.map((ev) => ev.id ?? ev.evidenceId).filter(Boolean),
    };
  }
  return result;
}

function filterTasks(tasks, filters) {
  if (!filters || typeof filters !== 'object') return tasks;
  const sessionId = toNonEmptyString(filters.sessionId);
  const runId = toNonEmptyString(filters.runId);
  const status = toNonEmptyString(filters.status);
  const phaseId = normalizePhaseId(filters.phaseId ?? filters.phase);
  const search = toNonEmptyString(filters.search)?.toLowerCase();

  return tasks.filter((t) => {
    if (sessionId && t.sessionId !== sessionId) return false;
    if (runId && t.runId !== runId) return false;
    if (status && status !== 'all' && t.status !== status) return false;
    if (phaseId && normalizePhaseId(t.phaseId) !== phaseId) return false;
    if (search) {
      const hay = `${t.taskId ?? ''} ${t.jobId ?? ''} ${t.title ?? ''} ${t.conditionId ?? ''} ${t.reason ?? ''}`.toLowerCase();
      if (!hay.includes(search)) return false;
    }
    return true;
  });
}

/**
 * Compute the full V1.1 progress projection separating Plan, Live Execution,
 * and Independent Acceptance.
 *
 * Project-level progress (`phases`, `subStages`, `acceptanceMatrix`, `summary`)
 * is strictly invariant under session/run filters.
 */
export function computeProjection(arg1, arg2, arg3) {
  const input = normalizeInputArgs(arg1, arg2, arg3);
  const { manifest, bindings, evidence, rawTasks, events, filters } = input;

  const { latestByLogicalTask, timelineByLogicalTask } = dedupeAndOrderEvents(events);
  const bindingIndex = buildConditionBindingIndex(bindings, manifest);

  // Deduplicate logical tasks by logicalTaskId/taskId/jobId, preferring highest attempt.
  const latestTasksMap = new Map();
  for (const rawTask of rawTasks) {
    if (!rawTask || typeof rawTask !== 'object') continue;
    const logicalId = toNonEmptyString(rawTask.logicalTaskId ?? rawTask.taskId ?? rawTask.jobId);
    if (!logicalId) continue;
    const prev = latestTasksMap.get(logicalId);
    if (!prev || compareAttemptOrder(rawTask, prev) > 0) {
      latestTasksMap.set(logicalId, rawTask);
    }
  }

  const allTasks = [];
  const boundTasks = [];
  const unboundJobs = [];
  const worktreeFileMap = new Map();

  for (const [logicalId, rawTask] of latestTasksMap.entries()) {
    const latestEvent = latestByLogicalTask.get(logicalId);
    const useEvent = latestEvent && compareAttemptOrder(latestEvent, rawTask) >= 0;
    const mergedTask = useEvent
      ? {
          ...rawTask,
          attempt: Math.max(parseAttemptNumber(rawTask), parseAttemptNumber(latestEvent)),
          attemptId: latestEvent.attemptId ?? rawTask.attemptId,
          status: latestEvent.status ?? rawTask.status,
          milestone: latestEvent.milestone ?? rawTask.milestone,
          verified: latestEvent.verified ?? rawTask.verified,
          independentVerification:
            latestEvent.independentVerification ?? rawTask.independentVerification,
          candidateDigest: latestEvent.candidateDigest ?? rawTask.candidateDigest,
          reason: latestEvent.reason ?? rawTask.reason,
          updatedAtMs: Math.max(
            toFiniteNumber(rawTask.updatedAtMs, 0),
            toFiniteNumber(latestEvent.timestampMs, 0),
          ),
        }
      : { ...rawTask };

    const bindingResolution = resolveTaskConditionId(mergedTask, bindingIndex, manifest);
    const effectiveCondId = bindingResolution.conditionId;
    const matchedEvidence = pickPrimaryEvidence(evidence, {
      ...mergedTask,
      conditionId: effectiveCondId,
    });

    const milestoneInfo = evaluateTaskMilestone(mergedTask, matchedEvidence);
    const usage = normalizeUsage(mergedTask);
    const worktreeId = toNonEmptyString(mergedTask.worktreeId) ?? 'wt_unknown';
    const changedFiles = Array.isArray(mergedTask.changedFiles) ? mergedTask.changedFiles : [];

    for (const filePath of changedFiles) {
      const compositeKey = `${worktreeId}::${filePath}`;
      if (!worktreeFileMap.has(compositeKey)) {
        worktreeFileMap.set(compositeKey, {
          key: compositeKey,
          worktreeId,
          filePath,
          taskIds: [],
        });
      }
      worktreeFileMap.get(compositeKey).taskIds.push(logicalId);
    }

    const projected = {
      ...mergedTask,
      taskId: toNonEmptyString(mergedTask.taskId) ?? logicalId,
      logicalTaskId: logicalId,
      jobId: toNonEmptyString(mergedTask.jobId) ?? logicalId,
      attempt: parseAttemptNumber(mergedTask),
      conditionId: effectiveCondId,
      bound: bindingResolution.bound,
      bindingSource: bindingResolution.bindingSource,
      worktreeId,
      changedFiles,
      milestone: milestoneInfo.milestone,
      milestoneLabel: milestoneInfo.milestoneLabel,
      stale: milestoneInfo.stale,
      staleReason: milestoneInfo.staleReason,
      verified: milestoneInfo.verified,
      independentVerification: milestoneInfo.independentVerification,
      capped: milestoneInfo.capped,
      deliveryMode: milestoneInfo.deliveryMode,
      deliveryLabel: milestoneInfo.deliveryLabel,
      milestoneChain: milestoneInfo.milestoneChain,
      usage,
      costKnown: usage.costKnown,
      costTier: usage.costTier,
      costUsd: usage.costUsd,
      costDisplay: usage.display,
      usageDisplay: usage.display,
      evidenceId: matchedEvidence?.id ?? matchedEvidence?.evidenceId ?? null,
      evidenceSummary: matchedEvidence?.summary ?? null,
      attemptTimeline: (timelineByLogicalTask.get(logicalId) ?? []).map((e) => ({
        eventId: e.eventId ?? null,
        attempt: parseAttemptNumber(e),
        attemptId: e.attemptId ?? null,
        seq: toFiniteNumber(e.seq, 0),
        status: e.status ?? null,
        milestone: e.milestone ?? null,
        verified: Boolean(e.verified),
        candidateDigest: e.candidateDigest ?? null,
        timestampMs: toFiniteNumber(e.timestampMs, null),
        reason: e.reason ?? null,
      })),
    };

    allTasks.push(projected);
    if (bindingResolution.bound) {
      boundTasks.push(projected);
    } else {
      unboundJobs.push(projected);
    }
  }

  // Independent Acceptance: deduplicated strictly by manifest condition ID.
  const tasksByCondition = new Map();
  for (const t of boundTasks) {
    if (!t.conditionId) continue;
    if (!tasksByCondition.has(t.conditionId)) {
      tasksByCondition.set(t.conditionId, []);
    }
    tasksByCondition.get(t.conditionId).push(t);
  }

  const evidenceByCondition = new Map();
  for (const ev of evidence) {
    if (!ev || typeof ev !== 'object') continue;
    const condId = toNonEmptyString(ev.conditionId);
    if (!condId) continue;
    if (!evidenceByCondition.has(condId)) {
      evidenceByCondition.set(condId, []);
    }
    evidenceByCondition.get(condId).push(ev);
  }

  const verifiedConditionSet = new Set();
  const projectedConditions = (manifest.conditions ?? []).map((cond) => {
    const condTasks = tasksByCondition.get(cond.id) ?? [];
    const condEvs = evidenceByCondition.get(cond.id) ?? [];

    const hasValidTaskVerification = condTasks.some(
      (t) => t.verified === true && t.independentVerification !== false && !t.stale,
    );
    const hasStaleTask = condTasks.some((t) => t.stale === true);
    const hasValidStandaloneEvidence =
      condTasks.length === 0 &&
      condEvs.some(
        (ev) =>
          ev.verified === true &&
          ev.independentVerification !== false &&
          ev.passed !== false &&
          !isEvidenceStale(ev, null).stale,
      );

    const passed = Boolean(cond.applicable !== false) && (hasValidTaskVerification || hasValidStandaloneEvidence);
    if (passed) {
      verifiedConditionSet.add(cond.id);
    }

    const legacy1aAllowed =
      (manifest.legacyMappingPolicy?.allowedExplicit?.['1a'] ?? []).includes(cond.id);

    return {
      ...cond,
      passed,
      verified: passed,
      stale: hasStaleTask && !passed,
      status: passed ? 'passed' : hasStaleTask ? 'stale_needs_reverify' : condTasks.length > 0 ? 'in_progress' : 'not_started',
      legacy1aAllowed,
      boundTaskIds: condTasks.map((t) => t.taskId),
      evidenceCount: condEvs.length,
    };
  });

  // Also include extra verified conditions referenced by tasks/evidence? NO — only manifest applicable conditions count in numerator/denominator.
  const conditionById = new Map(projectedConditions.map((c) => [c.id, c]));

  const projectedSubStages = (manifest.subStages ?? []).map((ss) => {
    const ssConds = projectedConditions.filter(
      (c) => c.subStageId === ss.id && c.applicable !== false,
    );
    const verifiedCount = ssConds.filter((c) => c.passed).length;
    const totalCount = ssConds.length;
    return {
      ...ss,
      verifiedCount,
      numerator: verifiedCount,
      denominator: totalCount,
      totalCount,
      percent: totalCount > 0 ? Math.round((verifiedCount / totalCount) * 100) : null,
      conditions: ssConds,
    };
  });

  let passedPhasesCount = 0;
  const projectedPhases = (manifest.phases ?? []).map((phase) => {
    const unrefined = isUnrefinedPhase(phase);
    const phaseIdNorm = normalizePhaseId(phase.id);
    const phaseConds = projectedConditions.filter(
      (c) => normalizePhaseId(c.phaseId) === phaseIdNorm && c.applicable !== false,
    );

    if (unrefined || phaseConds.length === 0) {
      return {
        ...phase,
        code: `phase-${phase.id}`,
        status: phase.scopeStatus ?? REFINED_SCOPE_STATUS,
        scopeStatus: phase.scopeStatus ?? REFINED_SCOPE_STATUS,
        scopeLabel: unrefined ? '范围待细化' : '已定义',
        verifiedCount: 0,
        numerator: 0,
        denominator: null,
        totalCount: null,
        definedCount: null,
        denominatorLabel: '未定义',
        percent: null,
        percentLabel: '未定义',
        passed: false,
        progress: {
          verified: 0,
          numerator: 0,
          denominator: null,
          total: null,
          percent: null,
          label: '未定义',
        },
        subStages: [],
      };
    }

    const verifiedCount = phaseConds.filter((c) => c.passed).length;
    const totalCount = phaseConds.length;
    const depsSatisfied = phaseConds.every((c) =>
      (Array.isArray(c.dependsOn) ? c.dependsOn : []).every((depId) => {
        const dep = conditionById.get(depId);
        return dep ? dep.passed : false;
      }),
    );
    const realIntegrationPassed = phaseConds
      .filter((c) => c.requiresRealIntegration === true)
      .every((c) => c.passed);

    const passed = verifiedCount === totalCount && depsSatisfied && realIntegrationPassed;
    if (passed) passedPhasesCount += 1;

    const percent = Math.round((verifiedCount / totalCount) * 100);
    return {
      ...phase,
      code: `phase-${phase.id}`,
      status: passed ? 'passed' : 'in_progress',
      scopeStatus: phase.scopeStatus ?? 'defined',
      scopeLabel: '已定义',
      verifiedCount,
      numerator: verifiedCount,
      denominator: totalCount,
      totalCount,
      definedCount: totalCount,
      denominatorLabel: String(totalCount),
      percent,
      percentLabel: `${percent}%`,
      passed,
      depsSatisfied,
      realIntegrationPassed,
      progress: {
        verified: verifiedCount,
        numerator: verifiedCount,
        denominator: totalCount,
        total: totalCount,
        percent,
        label: `${verifiedCount} / ${totalCount}`,
      },
      subStages: projectedSubStages.filter((ss) => normalizePhaseId(ss.phaseId) === phaseIdNorm),
    };
  });

  const totalPhases = Number(manifest.totalPhases ?? projectedPhases.length ?? 7);
  const projectedMatrix = (manifest.acceptanceMatrix ?? []).map((entry) => {
    const condIds = Array.isArray(entry.conditionIds) ? entry.conditionIds : [];
    const passedCount = condIds.filter((id) => verifiedConditionSet.has(id)).length;
    const isM09 = entry.id === 'M09' || entry.concurrencySplit === true;
    const m09Split = isM09 ? evaluateM09Split(entry, evidence) : null;
    const m09AllPassed = m09Split
      ? Object.values(m09Split).every((s) => s.verified === true)
      : true;
    const passed = condIds.length > 0 && passedCount === condIds.length && m09AllPassed;

    return {
      ...entry,
      passedCount,
      totalCount: condIds.length,
      passed,
      status: passed ? 'passed' : passedCount > 0 ? 'partial' : 'not_started',
      ...(m09Split ? { subCheckStates: m09Split } : {}),
    };
  });

  const needsMe = buildNeedsMeGroups(allTasks);
  const filteredTasks = filterTasks(boundTasks, filters);

  const sessions = [...new Set(allTasks.map((t) => t.sessionId).filter(Boolean))].sort();
  const runs = [...new Set(allTasks.map((t) => t.runId).filter(Boolean))].sort();

  const effectiveLastSyncAtMs = input.lastSyncAtMs ?? input.nowMs;
  const effectiveLastBizProgressAtMs = input.lastBusinessProgressAtMs ?? null;

  return {
    schemaVersion: manifest.schemaVersion ?? '1.1.0',
    planId: manifest.planId ?? 'synoe-v1.1',
    projectName: manifest.projectName ?? 'Synoe V1.1',
    generatedAtMs: input.nowMs,
    lastSyncAtMs: effectiveLastSyncAtMs,
    lastBusinessProgressAtMs: effectiveLastBizProgressAtMs,
    connectionState: input.connectionState,
    offline: input.offline,
    syncMeta: {
      lastSyncAtMs: effectiveLastSyncAtMs,
      lastBusinessProgressAtMs: effectiveLastBizProgressAtMs,
      connectionState: input.connectionState,
      offline: input.offline,
      axonSource: input.axonSource,
    },
    milestones: [...MILESTONES],
    milestoneLabels: MILESTONE_LABELS,
    legacyMappingPolicy: manifest.legacyMappingPolicy,
    filters: filters ?? null,
    // Project-level progress (ALWAYS invariant under session/run filters)
    totalPhases,
    passedPhasesCount,
    passedPhasesLabel: `${passedPhasesCount} / ${totalPhases}`,
    productTotalPercent: null,
    overallPercent: null,
    summary: {
      totalPhases,
      passedPhasesCount,
      passedPhasesLabel: `${passedPhasesCount} / ${totalPhases}`,
      productTotalPercent: null,
      overallPercent: null,
      definedApplicableConditions: projectedConditions.filter((c) => c.applicable !== false).length,
      verifiedApplicableConditions: verifiedConditionSet.size,
      boundTaskCount: boundTasks.length,
      unboundJobCount: unboundJobs.length,
      needsMeCount: needsMe.totalCount,
      staleEvidenceCount: allTasks.filter((t) => t.stale === true).length,
    },
    phases: projectedPhases,
    subStages: projectedSubStages,
    conditions: projectedConditions,
    acceptanceMatrix: projectedMatrix,
    // Live Execution
    tasks: allTasks,
    boundTasks,
    filteredTasks,
    jobs: allTasks,
    unboundJobs,
    worktreeFiles: [...worktreeFileMap.values()],
    needsMe,
    needsMeGroups: needsMe.groups,
    evidence,
    sessions,
    runs,
  };
}
