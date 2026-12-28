import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import { loadManifest, computeProjection } from './progress_engine.mjs';

const DEFAULT_DATA_DIR = path.resolve(process.cwd(), '.local', 'synoe-progress');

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
  'terminal',
]);

const VOLATILE_FINGERPRINT_KEYS = new Set([
  'heartbeatCount',
  'elapsedMs',
  'lastSyncAtMs',
  'seq',
  'generatedAtMs',
]);

const LOOPBACK_HOSTS = new Set(['127.0.0.1', 'localhost', '::1', '[::1]']);

export function sanitizeWorktreePath(rawPath) {
  if (rawPath == null) return null;
  const trimmed = String(rawPath).trim();
  if (!trimmed) return null;
  if (/^wt_[a-f0-9]{8}$/.test(trimmed)) return trimmed;
  const digest = crypto.createHash('sha256').update(trimmed).digest('hex').slice(0, 8);
  return `wt_${digest}`;
}

export function sanitizeText(text, maxLen = 240) {
  if (text == null) return '';
  let out = String(text);
  if (!out) return '';

  // Redact HTTP auth headers and bearer/basic tokens
  out = out.replace(
    /\b(Authorization\s*:\s*)(?:Bearer|Basic|Token)\s+[A-Za-z0-9._~+/=-]{6,}/gi,
    '$1[REDACTED]',
  );
  out = out.replace(/\b(Bearer|Basic)\s+[A-Za-z0-9._~+/=-]{8,}/gi, '$1 [REDACTED]');

  // Redact common API key prefixes and PATs
  out = out.replace(
    /\b(?:sk-[A-Za-z0-9_-]{8,}|pk_[A-Za-z0-9_-]{8,}|ghp_[A-Za-z0-9]{10,}|github_pat_[A-Za-z0-9_]{10,}|glpat-[A-Za-z0-9_-]{10,}|AIza[A-Za-z0-9_-]{16,}|AKIA[0-9A-Z]{16}|xox[baprs]-[A-Za-z0-9-]{8,}|npm_[A-Za-z0-9]{10,})\b/g,
    '[REDACTED]',
  );

  // Redact key=value / key: value secret assignments
  out = out.replace(
    /\b(password|passwd|secret|token|api[_-]?key|access[_-]?key|private[_-]?key|client[_-]?secret)(\s*[:=]\s*)(['"]?)[^\s'",;]{4,}\3/gi,
    '$1$2[REDACTED]',
  );

  // Redact Windows drive-letter and user-home prefixes
  out = out.replace(/\b[A-Za-z]:[\\/]+(?:Users[\\/]+[^\\/\s"'`]+[\\/]*)?/gi, '[PATH]/');

  // Redact POSIX user-home absolute path prefixes (/home/<user>, /Users/<user>, /root)
  out = out.replace(/(?:\/(?:home|Users)\/[^/\s"'`]+|\/root)(?=[/\s"'`]|$)/g, '[PATH]');

  // Neutralize HTML/script tag delimiters so untrusted text cannot carry raw markup
  out = out.replace(/</g, '&lt;').replace(/>/g, '&gt;');

  // Normalize control characters and trim
  out = out.replace(/[\r\n\t]+/g, ' ').replace(/\s{2,}/g, ' ').trim();

  const limit = Number.isFinite(maxLen) && maxLen > 0 ? Math.floor(maxLen) : 240;
  if (out.length > limit) {
    out = limit > 1 ? `${out.slice(0, limit - 1)}…` : out.slice(0, limit);
  }
  return out;
}

function toFiniteNumber(value, fallback = null) {
  if (value == null || value === '') return fallback;
  const n = Number(value);
  return Number.isFinite(n) ? n : fallback;
}

function toSafeString(value, maxLen = 160) {
  if (value == null) return null;
  const s = sanitizeText(value, maxLen);
  return s || null;
}

function toSafeFileList(value) {
  if (!Array.isArray(value)) return [];
  const result = [];
  for (let i = 0; i < value.length && result.length < 200; i += 1) {
    const item = sanitizeText(value[i], 240);
    if (item) result.push(item);
  }
  return result;
}

export function sanitizeAxonJob(rawJob) {
  if (!rawJob || typeof rawJob !== 'object') return null;

  const rawUsage = rawJob.usage && typeof rawJob.usage === 'object' ? rawJob.usage : {};
  const promptTokens = toFiniteNumber(rawUsage.promptTokens ?? rawUsage.prompt_tokens, 0);
  const completionTokens = toFiniteNumber(rawUsage.completionTokens ?? rawUsage.completion_tokens, 0);
  const cachedPromptTokens = toFiniteNumber(
    rawUsage.cachedPromptTokens ?? rawUsage.cached_prompt_tokens,
    0,
  );
  const totalTokens = toFiniteNumber(
    rawUsage.totalTokens ?? rawUsage.total_tokens,
    promptTokens + completionTokens,
  );
  const rawCostUsd = toFiniteNumber(
    rawUsage.costUsd ?? rawUsage.cost_usd ?? rawJob.costUsd ?? rawJob.cost_usd,
    null,
  );
  const costTier = toSafeString(rawJob.costTier ?? rawJob.cost_tier ?? rawUsage.costTier, 64);
  const explicitCostKnown =
    typeof rawUsage.costKnown === 'boolean'
      ? rawUsage.costKnown
      : typeof rawUsage.cost_known === 'boolean'
        ? rawUsage.cost_known
        : typeof rawJob.costKnown === 'boolean'
          ? rawJob.costKnown
          : typeof rawJob.cost_known === 'boolean'
            ? rawJob.cost_known
            : null;
  const costKnown =
    explicitCostKnown !== null
      ? explicitCostKnown && rawCostUsd !== null
      : costTier === 'free_pool'
        ? false
        : rawCostUsd !== null;
  const safeReason = toSafeString(
    rawJob.blockingReason ?? rawJob.blocking_reason ?? rawJob.reason,
    240,
  );

  const worktreeSource =
    rawJob.worktreeId ?? rawJob.worktree_id ?? rawJob.worktreePath ?? rawJob.worktree_path ?? null;

  return {
    jobId: toSafeString(rawJob.jobId ?? rawJob.job_id ?? rawJob.id, 128),
    logicalTaskId: toSafeString(rawJob.logicalTaskId ?? rawJob.logical_task_id, 128),
    attemptId: toSafeString(rawJob.attemptId ?? rawJob.attempt_id, 128),
    attemptSeq: toFiniteNumber(rawJob.attemptSeq ?? rawJob.attempt_seq, 0),
    status: toSafeString(rawJob.status, 64) ?? 'unknown',
    stage: toSafeString(rawJob.stage, 64),
    stageLabel: toSafeString(rawJob.stageLabel ?? rawJob.stage_label, 120),
    role: toSafeString(rawJob.role, 64),
    model: toSafeString(rawJob.model, 120),
    slotId: toSafeString(rawJob.slotId ?? rawJob.slot_id, 120),
    slotDisplayName: toSafeString(rawJob.slotDisplayName ?? rawJob.slot_display_name, 120),
    costTier,
    ownedFiles: toSafeFileList(rawJob.ownedFiles ?? rawJob.owned_files),
    changedFiles: toSafeFileList(rawJob.changedFiles ?? rawJob.changed_files),
    elapsedMs: toFiniteNumber(rawJob.elapsedMs ?? rawJob.elapsed_ms ?? rawJob.latencyMs ?? rawJob.latency_ms, 0),
    enqueuedAtMs: toFiniteNumber(rawJob.enqueuedAtMs ?? rawJob.enqueued_at_ms, null),
    startedAtMs: toFiniteNumber(rawJob.startedAtMs ?? rawJob.started_at_ms, null),
    lastActivityAtMs: toFiniteNumber(rawJob.lastActivityAtMs ?? rawJob.last_activity_at_ms, null),
    finishedAtMs: toFiniteNumber(rawJob.finishedAtMs ?? rawJob.finished_at_ms, null),
    blockingState: toSafeString(rawJob.blockingState ?? rawJob.blocking_state, 64),
    blockingReason: safeReason,
    reason: safeReason,
    heartbeatCount: toFiniteNumber(rawJob.heartbeatCount ?? rawJob.heartbeat_count, 0),
    lastEvent: toSafeString(rawJob.lastEvent ?? rawJob.last_event, 240),
    lastToolName: toSafeString(rawJob.lastToolName ?? rawJob.last_tool_name, 120),
    toolCalls: toFiniteNumber(rawJob.toolCalls ?? rawJob.tool_calls, 0),
    usage: {
      promptTokens,
      completionTokens,
      cachedPromptTokens,
      totalTokens,
      costKnown,
      costUsd: costKnown ? rawCostUsd : null,
    },
    costKnown,
    costUsd: costKnown ? rawCostUsd : null,
    worktreeId: sanitizeWorktreePath(worktreeSource),
    baselineCommit: toSafeString(rawJob.baselineCommit ?? rawJob.baseline_commit, 64),
    candidateDigest: toSafeString(rawJob.candidateDigest ?? rawJob.candidate_digest, 128),
    verified: Boolean(rawJob.verified),
    title: toSafeString(rawJob.title, 200),
    sessionId: toSafeString(rawJob.sessionId ?? rawJob.session_id, 128),
    runId: toSafeString(rawJob.runId ?? rawJob.run_id, 128),
  };
}

export function atomicWriteJson(filePath, data) {
  const target = path.resolve(filePath);
  const dir = path.dirname(target);
  fs.mkdirSync(dir, { recursive: true });
  const tmpName = `.${path.basename(target)}.${process.pid}.${Date.now()}.${crypto.randomBytes(4).toString('hex')}.tmp`;
  const tmpPath = path.join(dir, tmpName);
  try {
    fs.writeFileSync(tmpPath, `${JSON.stringify(data, null, 2)}\n`, 'utf8');
    fs.renameSync(tmpPath, target);
  } catch (err) {
    try {
      if (fs.existsSync(tmpPath)) fs.unlinkSync(tmpPath);
    } catch {
      // ignore cleanup error
    }
    throw err;
  }
}

export function readJsonSafe(filePath, fallback) {
  try {
    const raw = fs.readFileSync(filePath, 'utf8');
    return JSON.parse(raw);
  } catch {
    return fallback;
  }
}

function isStrictlyInside(baseDir, candidatePath) {
  const rel = path.relative(baseDir, candidatePath);
  return rel !== '' && !rel.startsWith('..') && !path.isAbsolute(rel);
}

export function resolveWhitelistedEvidencePath(dataDir, evidenceRecords, evidenceId) {
  if (!evidenceId || typeof evidenceId !== 'string') {
    return { ok: false, filePath: null, record: null, reason: 'invalid_evidence_id' };
  }

  let record = null;
  if (Array.isArray(evidenceRecords)) {
    record = evidenceRecords.find(
      (r) => r && (r.id === evidenceId || r.evidenceId === evidenceId),
    ) ?? null;
  } else if (evidenceRecords && typeof evidenceRecords === 'object') {
    record = evidenceRecords[evidenceId] ?? null;
  }

  if (!record || typeof record !== 'object') {
    return { ok: false, filePath: null, record: null, reason: 'evidence_not_found' };
  }

  const artifactPath = record.artifactPath;
  if (typeof artifactPath !== 'string' || !artifactPath.trim()) {
    return { ok: false, filePath: null, record, reason: 'missing_artifact_path' };
  }
  if (artifactPath.includes('\0') || /^[a-zA-Z]:/.test(artifactPath) || path.isAbsolute(artifactPath)) {
    return { ok: false, filePath: null, record, reason: 'absolute_or_invalid_path' };
  }

  const segments = artifactPath.split(/[\\/]+/);
  if (segments.some((seg) => seg === '..')) {
    return { ok: false, filePath: null, record, reason: 'path_traversal_denied' };
  }

  const baseDir = path.resolve(dataDir);
  const resolved = path.resolve(baseDir, artifactPath);
  if (!isStrictlyInside(baseDir, resolved)) {
    return { ok: false, filePath: null, record, reason: 'outside_data_dir' };
  }

  if (fs.existsSync(baseDir) && fs.existsSync(resolved)) {
    try {
      const realBase = fs.realpathSync(baseDir);
      const realResolved = fs.realpathSync(resolved);
      if (!isStrictlyInside(realBase, realResolved)) {
        return { ok: false, filePath: null, record, reason: 'symlink_escape_denied' };
      }
    } catch {
      return { ok: false, filePath: null, record, reason: 'realpath_check_failed' };
    }
  }

  return { ok: true, filePath: resolved, record, reason: null };
}

function canonicalizeForFingerprint(value) {
  if (value === null || typeof value !== 'object') return value;
  if (Array.isArray(value)) return value.map(canonicalizeForFingerprint);
  const out = {};
  const keys = Object.keys(value).sort();
  for (const key of keys) {
    if (VOLATILE_FINGERPRINT_KEYS.has(key)) continue;
    out[key] = canonicalizeForFingerprint(value[key]);
  }
  return out;
}

function computeBusinessFingerprint(payload) {
  const canonical = canonicalizeForFingerprint(payload);
  return crypto.createHash('sha256').update(JSON.stringify(canonical)).digest('hex');
}

function assertLoopbackUrl(baseUrl) {
  const parsed = new URL(baseUrl);
  if (!LOOPBACK_HOSTS.has(parsed.hostname)) {
    throw new Error(`Refusing non-loopback Axon URL host: ${parsed.hostname}`);
  }
  return parsed.origin;
}

function getFileMtimeMs(filePath) {
  try {
    return fs.statSync(filePath).mtimeMs;
  } catch {
    return 0;
  }
}

function extractRecordsArray(raw, key) {
  if (Array.isArray(raw)) return raw;
  if (raw && typeof raw === 'object' && Array.isArray(raw[key])) return raw[key];
  return [];
}

function extractBoundJobIds(bindingsData) {
  const list = extractRecordsArray(bindingsData, 'bindings');
  const ids = new Set();
  for (const item of list) {
    if (!item || typeof item !== 'object') continue;
    const id = item.jobId ?? item.job_id ?? item.attemptId;
    if (typeof id === 'string' && id.trim()) ids.add(id.trim());
    if (Array.isArray(item.jobIds)) {
      for (const jid of item.jobIds) {
        if (typeof jid === 'string' && jid.trim()) ids.add(jid.trim());
      }
    }
  }
  return ids;
}

function isTerminalStatus(status) {
  return typeof status === 'string' && TERMINAL_STATUSES.has(status.toLowerCase());
}

export function createAxonAdapter(options = {}) {
  const {
    axonBaseUrl = 'http://127.0.0.1:4771',
    dataDir = DEFAULT_DATA_DIR,
    manifestPath,
    activeIntervalMs = 2500,
    idleIntervalMs = 10000,
    maxBackoffMs = 30000,
    ringBufferSize = 100,
    fetcher = globalThis.fetch,
    upstreamOverride = null,
  } = options;

  const resolvedDataDir = path.resolve(dataDir);
  const bindingsPath = path.join(resolvedDataDir, 'bindings.json');
  const evidencePath = path.join(resolvedDataDir, 'evidence.json');
  const projectionPath = path.join(resolvedDataDir, 'projection.json');
  const origin = upstreamOverride ? axonBaseUrl : assertLoopbackUrl(axonBaseUrl);

  let running = false;
  let pollTimer = null;
  let fsWatcher = null;
  let inFlightPoll = null;

  let seq = 0;
  const ringBuffer = [];
  const subscribers = new Set();

  let manifest = null;
  let bindings = { bindings: [] };
  let evidence = { records: [] };
  let lastBindingsMtime = 0;
  let lastEvidenceMtime = 0;

  let upstreamHealth = null;
  let upstreamStatus = null;
  let sanitizedJobs = [];
  let projection = null;

  let connectionState = 'polling';
  let consecutiveErrors = 0;
  let lastError = null;
  let lastSyncAtMs = null;
  let lastBusinessProgressAtMs = null;
  let lastBusinessFingerprint = null;
  let currentIntervalMs = activeIntervalMs;
  let allBoundJobsTerminal = false;

  function emitEvent(type, reason) {
    seq += 1;
    const event = {
      seq,
      type,
      reason,
      timestampMs: Date.now(),
      connectionState,
      lastSyncAtMs,
      lastBusinessProgressAtMs,
      snapshot: projection,
    };
    ringBuffer.push(event);
    const maxBuf = Math.max(1, Number(ringBufferSize) || 100);
    while (ringBuffer.length > maxBuf) ringBuffer.shift();
    for (const fn of subscribers) {
      try {
        fn(event);
      } catch {
        // Isolate subscriber errors
      }
    }
    return event;
  }

  function evaluateTerminalBoundJobs() {
    const boundIds = extractBoundJobIds(bindings);
    if (boundIds.size === 0) {
      allBoundJobsTerminal = false;
      return false;
    }
    const jobMap = new Map(sanitizedJobs.map((j) => [j.jobId, j]));
    for (const id of boundIds) {
      const job = jobMap.get(id);
      if (!job || !isTerminalStatus(job.status)) {
        allBoundJobsTerminal = false;
        return false;
      }
    }
    allBoundJobsTerminal = true;
    return true;
  }

  function loadLocalData(force = false) {
    const bMtime = getFileMtimeMs(bindingsPath);
    const eMtime = getFileMtimeMs(evidencePath);
    const changed = force || bMtime !== lastBindingsMtime || eMtime !== lastEvidenceMtime || !manifest;
    if (!changed) return false;

    manifest = loadManifest(manifestPath);
    bindings = readJsonSafe(bindingsPath, { bindings: [] });
    evidence = readJsonSafe(evidencePath, { records: [] });
    lastBindingsMtime = bMtime;
    lastEvidenceMtime = eMtime;
    evaluateTerminalBoundJobs();
    return true;
  }

  function rebuildProjection(reason, { markSync = false } = {}) {
    const nowMs = Date.now();
    if (markSync) lastSyncAtMs = nowMs;

    const evidenceList = extractRecordsArray(evidence, 'records').length
      ? extractRecordsArray(evidence, 'records')
      : extractRecordsArray(evidence, 'evidence');
    const bindingsList = extractRecordsArray(bindings, 'bindings');

    const computed = computeProjection({
      manifest,
      bindings: bindingsList,
      evidence: evidenceList,
      jobs: sanitizedJobs,
      status: upstreamStatus,
      axonStatus: upstreamStatus,
      health: upstreamHealth,
      nowMs,
      lastSyncAtMs,
      lastBusinessProgressAtMs,
      connectionState,
    });

    const fingerprint = computeBusinessFingerprint({
      projection: computed,
      jobs: sanitizedJobs,
      bindings: bindingsList,
      evidence: evidenceList,
    });

    const businessChanged = fingerprint !== lastBusinessFingerprint;
    if (businessChanged) {
      lastBusinessFingerprint = fingerprint;
      lastBusinessProgressAtMs = nowMs;
    }

    projection = {
      ...(computed && typeof computed === 'object' ? computed : { data: computed }),
      meta: {
        ...(computed?.meta && typeof computed.meta === 'object' ? computed.meta : {}),
        seq: seq + 1,
        connectionState,
        lastSyncAtMs,
        lastBusinessProgressAtMs,
        lastError,
        pollingIntervalMs: currentIntervalMs,
        allBoundJobsTerminal,
        generatedAtMs: nowMs,
      },
    };

    try {
      atomicWriteJson(projectionPath, projection);
    } catch {
      // Do not crash collector if disk write is momentarily unavailable
    }

    emitEvent(businessChanged ? 'progress' : 'sync', reason);
    return projection;
  }

  async function fetchJsonReadOnly(endpoint) {
    if (typeof fetcher !== 'function') {
      throw new Error('No fetch implementation available');
    }
    const signal = typeof AbortSignal?.timeout === 'function' ? AbortSignal.timeout(5000) : undefined;
    const res = await fetcher(`${origin}${endpoint}`, {
      method: 'GET',
      headers: { accept: 'application/json' },
      signal,
    });
    if (!res.ok) {
      throw new Error(`HTTP ${res.status} from ${endpoint}`);
    }
    return res.json();
  }

  async function fetchUpstream() {
    if (typeof upstreamOverride === 'function') {
      return upstreamOverride({ origin, bindings, evidence });
    }
    if (upstreamOverride && typeof upstreamOverride === 'object') {
      const health = typeof upstreamOverride.health === 'function'
        ? await upstreamOverride.health()
        : upstreamOverride.health ?? { ok: true };
      const status = typeof upstreamOverride.status === 'function'
        ? await upstreamOverride.status()
        : upstreamOverride.status ?? {};
      const jobs = typeof upstreamOverride.jobs === 'function'
        ? await upstreamOverride.jobs()
        : upstreamOverride.jobs ?? [];
      return { health, status, jobs };
    }
    const [health, status, jobsPayload] = await Promise.all([
      fetchJsonReadOnly('/health'),
      fetchJsonReadOnly('/api/status'),
      fetchJsonReadOnly('/api/jobs'),
    ]);
    const jobs = extractAxonJobsList(jobsPayload);
    return { health, status, jobs };
  }

  function extractAxonJobsList(payload) {
    if (Array.isArray(payload)) return payload;
    if (!payload || typeof payload !== 'object') return [];
    if (Array.isArray(payload.active) || Array.isArray(payload.recent)) {
      const seen = new Set();
      const merged = [];
      for (const item of [...(payload.active ?? []), ...(payload.recent ?? [])]) {
        if (!item || typeof item !== 'object') continue;
        const id = item.jobId ?? item.job_id ?? item.id;
        if (id) {
          if (seen.has(id)) continue;
          seen.add(id);
        }
        merged.push(item);
      }
      return merged;
    }
    if (Array.isArray(payload.jobs)) return payload.jobs;
    return [];
  }

  function computeNextInterval() {
    if (consecutiveErrors > 0) {
      const exp = Math.min(consecutiveErrors - 1, 10);
      return Math.min(maxBackoffMs, activeIntervalMs * (2 ** exp));
    }
    const hasActiveJob = sanitizedJobs.some((j) => !isTerminalStatus(j.status));
    if (allBoundJobsTerminal || !hasActiveJob) return idleIntervalMs;
    return activeIntervalMs;
  }

  function scheduleNextPoll() {
    if (!running) return;
    if (pollTimer) clearTimeout(pollTimer);
    currentIntervalMs = computeNextInterval();
    pollTimer = setTimeout(() => {
      pollOnce().finally(() => scheduleNextPoll());
    }, currentIntervalMs);
    if (typeof pollTimer.unref === 'function') pollTimer.unref();
  }

  async function pollOnce() {
    if (inFlightPoll) return inFlightPoll;
    inFlightPoll = (async () => {
      const localChanged = loadLocalData(false);

      // Stop polling execution status once all bound jobs are terminal; keep watching evidence/bindings
      if (allBoundJobsTerminal && !localChanged) {
        currentIntervalMs = idleIntervalMs;
        return getSnapshot();
      }

      try {
        const upstream = await fetchUpstream();
        upstreamHealth = upstream?.health ?? { ok: true };
        upstreamStatus = upstream?.status ?? {};
        const rawJobs = extractAxonJobsList(upstream?.jobs);
        sanitizedJobs = rawJobs.map(sanitizeAxonJob).filter(Boolean);

        consecutiveErrors = 0;
        lastError = null;
        connectionState = 'live';
        evaluateTerminalBoundJobs();
        currentIntervalMs = computeNextInterval();
        return rebuildProjection('poll', { markSync: true });
      } catch (err) {
        consecutiveErrors += 1;
        lastError = sanitizeText(err?.message ?? String(err), 200);
        connectionState = consecutiveErrors >= 3 ? 'disconnected' : 'stale';
        currentIntervalMs = computeNextInterval();
        return rebuildProjection('poll_error', { markSync: false });
      } finally {
        inFlightPoll = null;
      }
    })();
    return inFlightPoll;
  }

  function reloadLocalFiles(reason = 'local_reload') {
    loadLocalData(true);
    return rebuildProjection(reason, { markSync: false });
  }

  function startWatcher() {
    if (fsWatcher) return;
    try {
      fs.mkdirSync(resolvedDataDir, { recursive: true });
      fsWatcher = fs.watch(resolvedDataDir, (_eventType, filename) => {
        if (!filename || filename === 'bindings.json' || filename === 'evidence.json') {
          if (loadLocalData(false)) {
            rebuildProjection(`watch:${filename || 'dataDir'}`, { markSync: false });
          }
        }
      });
      if (typeof fsWatcher.unref === 'function') fsWatcher.unref();
      fsWatcher.on('error', () => {
        // Keep mtime fallback active if fs.watch errors
      });
    } catch {
      fsWatcher = null;
    }
  }

  function start() {
    if (running) return;
    running = true;
    loadLocalData(true);
    startWatcher();
    pollOnce().finally(() => scheduleNextPoll());
  }

  function stop() {
    running = false;
    if (pollTimer) {
      clearTimeout(pollTimer);
      pollTimer = null;
    }
    if (fsWatcher) {
      try {
        fsWatcher.close();
      } catch {
        // ignore close error
      }
      fsWatcher = null;
    }
  }

  function subscribe(fn) {
    if (typeof fn !== 'function') throw new TypeError('Subscriber must be a function');
    subscribers.add(fn);
    return () => {
      subscribers.delete(fn);
    };
  }

  function getEventsSince(sinceSeq = 0) {
    const requested = Number.isFinite(Number(sinceSeq)) ? Number(sinceSeq) : 0;
    if (requested >= seq) {
      return { resyncRequired: false, events: [], latestSeq: seq };
    }
    if (ringBuffer.length === 0) {
      return { resyncRequired: seq > 0, events: [], latestSeq: seq };
    }
    const oldestSeq = ringBuffer[0].seq;
    if (requested < oldestSeq - 1) {
      return { resyncRequired: true, events: [], latestSeq: seq };
    }
    const events = ringBuffer.filter((evt) => evt.seq > requested);
    return { resyncRequired: false, events, latestSeq: seq };
  }

  function getSnapshot(filters = null) {
    if (!projection) {
      loadLocalData(true);
      rebuildProjection('init', { markSync: false });
    }
    if (!filters || typeof filters !== 'object') return projection;

    const filtered = { ...projection };
    if (Array.isArray(projection.tasks)) {
      filtered.tasks = projection.tasks.filter((t) => {
        if (filters.phase && t.phase !== filters.phase && t.phaseId !== filters.phase) return false;
        if (filters.status && t.status !== filters.status) return false;
        if (filters.taskId && t.id !== filters.taskId && t.taskId !== filters.taskId) return false;
        if (filters.sessionId && t.sessionId !== filters.sessionId) return false;
        if (filters.runId && t.runId !== filters.runId) return false;
        return true;
      });
    }
    if (Array.isArray(projection.filteredTasks)) {
      filtered.filteredTasks = projection.filteredTasks.filter((t) => {
        if (filters.phase && t.phase !== filters.phase && t.phaseId !== filters.phase) return false;
        if (filters.status && t.status !== filters.status) return false;
        if (filters.taskId && t.id !== filters.taskId && t.taskId !== filters.taskId) return false;
        if (filters.sessionId && t.sessionId !== filters.sessionId) return false;
        if (filters.runId && t.runId !== filters.runId) return false;
        return true;
      });
    }
    if (Array.isArray(projection.jobs)) {
      filtered.jobs = projection.jobs.filter((j) => {
        if (filters.status && j.status !== filters.status) return false;
        if (filters.role && j.role !== filters.role) return false;
        if (filters.jobId && j.jobId !== filters.jobId) return false;
        if (filters.sessionId && j.sessionId !== filters.sessionId) return false;
        if (filters.runId && j.runId !== filters.runId) return false;
        return true;
      });
    }
    return filtered;
  }

  function getHealth() {
    return {
      ok: connectionState === 'live',
      connectionState,
      axonBaseUrl: origin,
      running,
      seq,
      lastSyncAtMs,
      lastBusinessProgressAtMs,
      consecutiveErrors,
      lastError,
      pollingIntervalMs: currentIntervalMs,
      subscriberCount: subscribers.size,
      allBoundJobsTerminal,
      dataDir: resolvedDataDir,
    };
  }

  function getEvidenceArtifact(evidenceId) {
    loadLocalData(false);
    const records = extractRecordsArray(evidence, 'records').length
      ? extractRecordsArray(evidence, 'records')
      : extractRecordsArray(evidence, 'evidence');
    const resolved = resolveWhitelistedEvidencePath(resolvedDataDir, records, evidenceId);
    if (!resolved.ok) return { ...resolved, exists: false };
    const exists = fs.existsSync(resolved.filePath);
    return { ...resolved, exists };
  }

  function pushExternalUpdate(reason = 'external') {
    return reloadLocalFiles(reason);
  }

  return {
    start,
    stop,
    pollOnce,
    reloadLocalFiles,
    subscribe,
    getEventsSince,
    getSnapshot,
    getHealth,
    getEvidenceArtifact,
    pushExternalUpdate,
  };
}
