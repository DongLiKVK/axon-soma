import { realpathSync } from 'node:fs';
import { mkdir } from 'node:fs/promises';
import path from 'node:path';
import { pathToFileURL } from 'node:url';

import { loadManifest, validateBinding, computeProjection } from './progress_engine.mjs';
import { atomicWriteJson, readJsonSafe, sanitizeAxonJob } from './axon_adapter.mjs';

const SCHEMA_VERSION = '1.0.0';
const DEFAULT_AXON_URL = 'http://127.0.0.1:4771';
const DEFAULT_FETCH_TIMEOUT_MS = 5000;

const SENSITIVE_KEY_RE =
  /(?:authorization|cookie|password|passwd|secret|token|api[-_]?key|access[-_]?key|private[-_]?key|credential)/i;

function resolveDataDir(dataDir) {
  if (typeof dataDir === 'string' && dataDir.trim().length > 0) {
    return path.resolve(dataDir.trim());
  }
  return path.resolve(process.cwd(), '.local', 'synoe-progress');
}

function normalizeConditions(value) {
  if (Array.isArray(value)) {
    const out = [];
    for (const item of value) {
      if (typeof item === 'string') {
        for (const part of item.split(',')) {
          const trimmed = part.trim();
          if (trimmed.length > 0 && !out.includes(trimmed)) {
            out.push(trimmed);
          }
        }
      }
    }
    return out;
  }
  if (typeof value === 'string') {
    const out = [];
    for (const part of value.split(',')) {
      const trimmed = part.trim();
      if (trimmed.length > 0 && !out.includes(trimmed)) {
        out.push(trimmed);
      }
    }
    return out;
  }
  return [];
}

function trimOptionalString(value) {
  if (value === undefined || value === null) return undefined;
  if (typeof value !== 'string') return undefined;
  const trimmed = value.trim();
  return trimmed.length > 0 ? trimmed : undefined;
}

function redactString(str) {
  return str
    .replace(/[A-Za-z]:\\Users\\[^\\/\s"']+/gi, '<USER_HOME>')
    .replace(/\/mnt\/[a-z]\/Users\/[^/\s"']+/gi, '<USER_HOME>')
    .replace(/\/(?:Users|home)\/[^/\s"']+/g, '<USER_HOME>')
    .replace(/\bBearer\s+[A-Za-z0-9._~+/=-]{8,}\b/gi, 'Bearer [REDACTED]');
}

function redactForSample(value, seen = new WeakSet()) {
  if (value === null || value === undefined) return value;
  if (typeof value === 'string') return redactString(value);
  if (typeof value !== 'object') return value;
  if (seen.has(value)) return '[CIRCULAR]';
  seen.add(value);
  try {
    if (Array.isArray(value)) {
      return value.map((item) => redactForSample(item, seen));
    }

    const out = {};
    for (const [k, v] of Object.entries(value)) {
      if (SENSITIVE_KEY_RE.test(k)) {
        out[k] = '[REDACTED]';
      } else {
        out[k] = redactForSample(v, seen);
      }
    }
    return out;
  } finally {
    seen.delete(value);
  }
}

export async function registerBinding(dataDir, opts = {}) {
  const resolvedDir = resolveDataDir(dataDir);
  const bindingsPath = path.join(resolvedDir, 'bindings.json');
  const existingDoc = await readJsonSafe(bindingsPath, null);
  const existingBindings = Array.isArray(existingDoc?.bindings)
    ? existingDoc.bindings.slice()
    : [];

  const nowMs = Date.now();
  const jobId = trimOptionalString(opts.jobId) ?? '';
  const conditions = normalizeConditions(opts.conditions ?? opts.conditionIds);
  const legacyBatch = Boolean(opts.legacyBatch);
  const sessionId = trimOptionalString(opts.sessionId);
  const runId = trimOptionalString(opts.runId);
  const candidateDigest = trimOptionalString(opts.candidateDigest);
  const baselineCommit = trimOptionalString(opts.baselineCommit);

  const candidate = {
    jobId,
    conditions,
    legacyBatch,
    ...(sessionId !== undefined ? { sessionId } : {}),
    ...(runId !== undefined ? { runId } : {}),
    ...(candidateDigest !== undefined ? { candidateDigest } : {}),
    ...(baselineCommit !== undefined ? { baselineCommit } : {}),
    updatedAtMs: nowMs,
  };

  let manifest = null;
  try {
    manifest = await loadManifest(opts.manifestPath);
  } catch (err) {
    return {
      ok: false,
      error: `Failed to load manifest: ${err instanceof Error ? err.message : String(err)}`,
      errors: [err instanceof Error ? err.message : String(err)],
      binding: null,
      bindingsCount: existingBindings.length,
    };
  }

  let validation;
  try {
    validation = await validateBinding(candidate, manifest);
  } catch (err) {
    const message = err instanceof Error ? err.message : String(err);
    return {
      ok: false,
      error: message,
      errors: [message],
      binding: null,
      bindingsCount: existingBindings.length,
    };
  }

  if (validation && typeof validation === 'object') {
    const failed =
      validation.ok === false ||
      validation.valid === false ||
      (Array.isArray(validation.errors) && validation.errors.length > 0);
    if (failed) {
      const errors = Array.isArray(validation.errors) && validation.errors.length > 0
        ? validation.errors.map(String)
        : [String(validation.error || 'Binding validation failed')];
      return {
        ok: false,
        error: errors[0],
        errors,
        binding: null,
        bindingsCount: existingBindings.length,
      };
    }
  } else if (validation === false) {
    return {
      ok: false,
      error: 'Binding validation failed',
      errors: ['Binding validation failed'],
      binding: null,
      bindingsCount: existingBindings.length,
    };
  }

  const validatedBinding =
    validation && typeof validation === 'object' && validation.binding && typeof validation.binding === 'object'
      ? { ...candidate, ...validation.binding, updatedAtMs: nowMs }
      : validation && typeof validation === 'object' && typeof validation.jobId === 'string'
        ? { ...candidate, ...validation, updatedAtMs: nowMs }
        : candidate;

  const existingIndex = existingBindings.findIndex(
    (item) => item && typeof item === 'object' && item.jobId === validatedBinding.jobId,
  );

  const finalBinding = {
    createdAtMs:
      existingIndex >= 0 && typeof existingBindings[existingIndex].createdAtMs === 'number'
        ? existingBindings[existingIndex].createdAtMs
        : nowMs,
    ...validatedBinding,
    updatedAtMs: nowMs,
  };

  if (existingIndex >= 0) {
    existingBindings[existingIndex] = finalBinding;
  } else {
    existingBindings.push(finalBinding);
  }

  await mkdir(resolvedDir, { recursive: true });
  await atomicWriteJson(bindingsPath, {
    schemaVersion: SCHEMA_VERSION,
    updatedAtMs: nowMs,
    bindings: existingBindings,
  });

  return {
    ok: true,
    binding: finalBinding,
    bindingsCount: existingBindings.length,
  };
}

export async function recordEvidence(dataDir, opts = {}) {
  const resolvedDir = resolveDataDir(dataDir);
  const evidencePath = path.join(resolvedDir, 'evidence.json');
  const existingDoc = await readJsonSafe(evidencePath, null);
  const existingRecords = Array.isArray(existingDoc?.records)
    ? existingDoc.records.slice()
    : [];

  const errors = [];
  const conditionId = trimOptionalString(opts.conditionId);
  const summary = trimOptionalString(opts.summary);

  if (!conditionId) {
    errors.push('conditionId is required and must be a non-empty string');
  }
  if (!summary) {
    errors.push('summary is required and must be a non-empty string');
  }

  if (opts.verified !== undefined && typeof opts.verified !== 'boolean') {
    errors.push('verified must be a boolean when provided');
  }
  if (opts.passed !== undefined && typeof opts.passed !== 'boolean') {
    errors.push('passed must be a boolean when provided');
  }

  const milestoneValue =
    opts.milestoneReached !== undefined ? opts.milestoneReached : opts.milestone;
  if (
    milestoneValue !== undefined &&
    typeof milestoneValue !== 'boolean' &&
    typeof milestoneValue !== 'string'
  ) {
    errors.push('milestoneReached must be a boolean or string when provided');
  }

  let attemptSeq;
  if (opts.attemptSeq !== undefined && opts.attemptSeq !== null && opts.attemptSeq !== '') {
    const parsed =
      typeof opts.attemptSeq === 'number' ? opts.attemptSeq : Number(opts.attemptSeq);
    if (!Number.isInteger(parsed) || parsed < 0) {
      errors.push('attemptSeq must be a non-negative integer when provided');
    } else {
      attemptSeq = parsed;
    }
  }

  const optionalStringFields = [
    ['matrixId', opts.matrixId],
    ['m09SubCheck', opts.m09SubCheck],
    ['deliveryMode', opts.deliveryMode],
    ['candidateDigest', opts.candidateDigest],
    ['baselineCommit', opts.baselineCommit],
    ['artifactPath', opts.artifactPath],
  ];
  const normalizedOptionals = {};
  for (const [field, val] of optionalStringFields) {
    if (val !== undefined && val !== null) {
      if (typeof val !== 'string') {
        errors.push(`${field} must be a string when provided`);
      } else {
        const trimmed = val.trim();
        if (trimmed.length > 0) {
          normalizedOptionals[field] = trimmed;
        }
      }
    }
  }

  if (errors.length > 0) {
    return {
      ok: false,
      error: errors[0],
      errors,
      record: null,
      recordsCount: existingRecords.length,
    };
  }

  const nowMs = Date.now();
  const recordKey =
    trimOptionalString(opts.id) ??
    [
      conditionId,
      normalizedOptionals.matrixId ?? '',
      normalizedOptionals.m09SubCheck ?? '',
      attemptSeq !== undefined ? String(attemptSeq) : '',
    ].join('::');

  const existingIndex = existingRecords.findIndex(
    (item) => item && typeof item === 'object' && item.id === recordKey,
  );

  const record = {
    id: recordKey,
    conditionId,
    summary,
    ...normalizedOptionals,
    ...(opts.verified !== undefined ? { verified: opts.verified } : {}),
    ...(opts.passed !== undefined ? { passed: opts.passed } : {}),
    ...(milestoneValue !== undefined
      ? {
          milestoneReached:
            typeof milestoneValue === 'string' ? milestoneValue.trim() : milestoneValue,
        }
      : {}),
    ...(attemptSeq !== undefined ? { attemptSeq } : {}),
    recordedAtMs:
      existingIndex >= 0 && typeof existingRecords[existingIndex].recordedAtMs === 'number'
        ? existingRecords[existingIndex].recordedAtMs
        : nowMs,
    updatedAtMs: nowMs,
  };

  if (existingIndex >= 0) {
    existingRecords[existingIndex] = record;
  } else {
    existingRecords.push(record);
  }

  await mkdir(resolvedDir, { recursive: true });
  await atomicWriteJson(evidencePath, {
    schemaVersion: SCHEMA_VERSION,
    updatedAtMs: nowMs,
    records: existingRecords,
  });

  return {
    ok: true,
    record,
    recordsCount: existingRecords.length,
  };
}

async function fetchAxonJobs(axonUrl, timeoutMs = DEFAULT_FETCH_TIMEOUT_MS) {
  const baseUrl = axonUrl.replace(/\/+$/, '');
  const endpoint = `${baseUrl}/api/jobs`;

  let parsedUrl;
  try {
    parsedUrl = new URL(endpoint);
  } catch {
    return {
      jobs: [],
      meta: {
        offline: false,
        url: endpoint,
        reachable: false,
        error: `Invalid axonUrl: ${axonUrl}`,
        fetchedCount: 0,
      },
    };
  }

  if (parsedUrl.protocol !== 'http:' && parsedUrl.protocol !== 'https:') {
    return {
      jobs: [],
      meta: {
        offline: false,
        url: endpoint,
        reachable: false,
        error: `Unsupported protocol: ${parsedUrl.protocol}`,
        fetchedCount: 0,
      },
    };
  }

  try {
    const response = await fetch(endpoint, {
      method: 'GET',
      headers: { Accept: 'application/json' },
      signal: AbortSignal.timeout(timeoutMs),
    });

    if (!response.ok) {
      return {
        jobs: [],
        meta: {
          offline: false,
          url: endpoint,
          reachable: false,
          error: `HTTP ${response.status}`,
          fetchedCount: 0,
        },
      };
    }

    const body = await response.json();
    let rawList = [];
    if (Array.isArray(body)) {
      rawList = body;
    } else if (Array.isArray(body?.active) || Array.isArray(body?.recent)) {
      const seen = new Set();
      for (const item of [...(body?.active ?? []), ...(body?.recent ?? [])]) {
        if (!item || typeof item !== 'object') continue;
        const id = item.jobId ?? item.job_id ?? item.id;
        if (id) {
          if (seen.has(id)) continue;
          seen.add(id);
        }
        rawList.push(item);
      }
    } else if (Array.isArray(body?.jobs)) {
      rawList = body.jobs;
    } else if (Array.isArray(body?.items)) {
      rawList = body.items;
    } else if (Array.isArray(body?.data)) {
      rawList = body.data;
    }

    const jobs = [];
    for (const item of rawList) {
      if (item && typeof item === 'object') {
        const sanitized = sanitizeAxonJob(item);
        if (sanitized) jobs.push(sanitized);
      }
    }

    return {
      jobs,
      meta: {
        offline: false,
        url: endpoint,
        reachable: true,
        error: null,
        fetchedCount: jobs.length,
      },
    };
  } catch (err) {
    return {
      jobs: [],
      meta: {
        offline: false,
        url: endpoint,
        reachable: false,
        error: err instanceof Error ? err.message : String(err),
        fetchedCount: 0,
      },
    };
  }
}

export async function generateSnapshot(dataDir, opts = {}) {
  const resolvedDir = resolveDataDir(dataDir);
  const bindingsPath = path.join(resolvedDir, 'bindings.json');
  const evidencePath = path.join(resolvedDir, 'evidence.json');
  const snapshotPath = path.join(resolvedDir, 'projection.json');

  const manifest = await loadManifest(opts.manifestPath);
  const bindingsDoc = await readJsonSafe(bindingsPath, null);
  const evidenceDoc = await readJsonSafe(evidencePath, null);

  const bindings = Array.isArray(bindingsDoc?.bindings) ? bindingsDoc.bindings : [];
  const evidence = Array.isArray(evidenceDoc?.records)
    ? evidenceDoc.records
    : Array.isArray(evidenceDoc?.evidence)
      ? evidenceDoc.evidence
      : [];

  const offline = Boolean(opts.offline);
  const axonUrl = trimOptionalString(opts.axonUrl) ?? DEFAULT_AXON_URL;

  let jobs = [];
  let axonMeta = {
    offline,
    url: offline ? null : `${axonUrl.replace(/\/+$/, '')}/api/jobs`,
    reachable: false,
    error: null,
    fetchedCount: 0,
  };

  if (Array.isArray(opts.jobs)) {
    for (const item of opts.jobs) {
      if (item && typeof item === 'object') {
        const sanitized = sanitizeAxonJob(item);
        if (sanitized) jobs.push(sanitized);
      }
    }
    axonMeta = {
      offline,
      url: null,
      reachable: true,
      error: null,
      fetchedCount: jobs.length,
    };
  } else if (!offline) {
    const fetched = await fetchAxonJobs(
      axonUrl,
      typeof opts.timeoutMs === 'number' && opts.timeoutMs > 0
        ? opts.timeoutMs
        : DEFAULT_FETCH_TIMEOUT_MS,
    );
    jobs = fetched.jobs;
    axonMeta = fetched.meta;
  }

  const nowMs = Date.now();
  const projection = await computeProjection({
    manifest,
    bindings,
    evidence,
    evidenceRecords: evidence,
    jobs,
    axonJobs: jobs,
    nowMs,
    generatedAtMs: nowMs,
    offline,
    axonSource: axonMeta,
  });

  await mkdir(resolvedDir, { recursive: true });
  await atomicWriteJson(snapshotPath, projection);

  let samplePath = null;
  const sampleOut = trimOptionalString(opts.sampleOut);
  if (sampleOut) {
    samplePath = path.resolve(sampleOut);
    await mkdir(path.dirname(samplePath), { recursive: true });
    const redactedSample = redactForSample(projection);
    await atomicWriteJson(samplePath, redactedSample);
  }

  return {
    ok: true,
    projection,
    snapshotPath,
    samplePath,
  };
}

export async function inspectState(dataDir, opts = {}) {
  const resolvedDir = resolveDataDir(dataDir);
  const bindingsPath = path.join(resolvedDir, 'bindings.json');
  const evidencePath = path.join(resolvedDir, 'evidence.json');
  const projectionPath = path.join(resolvedDir, 'projection.json');

  const [bindingsDoc, evidenceDoc, projectionDoc] = await Promise.all([
    readJsonSafe(bindingsPath, null),
    readJsonSafe(evidencePath, null),
    readJsonSafe(projectionPath, null),
  ]);

  const bindings = Array.isArray(bindingsDoc?.bindings) ? bindingsDoc.bindings : [];
  const records = Array.isArray(evidenceDoc?.records) ? evidenceDoc.records : [];

  const summary = {
    ok: true,
    dataDir: resolvedDir,
    files: {
      bindings: {
        exists: bindingsDoc !== null && bindingsDoc !== undefined,
        schemaVersion: bindingsDoc?.schemaVersion ?? null,
        updatedAtMs: bindingsDoc?.updatedAtMs ?? null,
        count: bindings.length,
        jobIds: bindings.map((b) => b?.jobId).filter((v) => typeof v === 'string'),
      },
      evidence: {
        exists: evidenceDoc !== null && evidenceDoc !== undefined,
        schemaVersion: evidenceDoc?.schemaVersion ?? null,
        updatedAtMs: evidenceDoc?.updatedAtMs ?? null,
        count: records.length,
        conditionIds: [
          ...new Set(records.map((r) => r?.conditionId).filter((v) => typeof v === 'string')),
        ],
      },
      projection: {
        exists: projectionDoc !== null && projectionDoc !== undefined,
        schemaVersion: projectionDoc?.schemaVersion ?? null,
        generatedAtMs: projectionDoc?.generatedAtMs ?? projectionDoc?.updatedAtMs ?? null,
        summary: projectionDoc?.summary ?? null,
      },
    },
    counts: {
      bindings: bindings.length,
      evidence: records.length,
    },
  };

  if (opts.verbose) {
    summary.bindings = bindings;
    summary.evidence = records;
    summary.projection = projectionDoc ?? null;
  }

  return summary;
}

const STRING_FLAGS = new Map([
  ['--data-dir', 'dataDir'],
  ['--job-id', 'jobId'],
  ['--session-id', 'sessionId'],
  ['--run-id', 'runId'],
  ['--candidate-digest', 'candidateDigest'],
  ['--baseline-commit', 'baselineCommit'],
  ['--condition-id', 'conditionId'],
  ['--matrix-id', 'matrixId'],
  ['--m09-subcheck', 'm09SubCheck'],
  ['--delivery-mode', 'deliveryMode'],
  ['--artifact-path', 'artifactPath'],
  ['--summary', 'summary'],
  ['--axon-url', 'axonUrl'],
  ['--sample-out', 'sampleOut'],
  ['--attempt-seq', 'attemptSeq'],
]);

const BOOLEAN_FLAGS = new Map([
  ['--legacy-batch', 'legacyBatch'],
  ['--verified', 'verified'],
  ['--passed', 'passed'],
  ['--offline', 'offline'],
]);

function parseBooleanLiteral(raw) {
  if (raw === 'true' || raw === '1') return { ok: true, value: true };
  if (raw === 'false' || raw === '0') return { ok: true, value: false };
  return { ok: false, value: false };
}

function parseCliArgs(argv) {
  const args = Array.isArray(argv) ? argv : [];
  let command = null;
  const opts = {};
  const conditions = [];

  for (let i = 0; i < args.length; i += 1) {
    const token = args[i];

    if (token === '--help' || token === '-h') {
      return { ok: true, help: true, command, opts };
    }

    if (!token.startsWith('--')) {
      if (command === null) {
        command = token;
        continue;
      }
      return {
        ok: false,
        error: `Unexpected positional argument: ${token}`,
      };
    }

    const eqIdx = token.indexOf('=');
    const flagName = eqIdx >= 0 ? token.slice(0, eqIdx) : token;
    const inlineVal = eqIdx >= 0 ? token.slice(eqIdx + 1) : undefined;

    if (flagName === '--conditions') {
      let val = inlineVal;
      if (val === undefined) {
        if (i + 1 >= args.length || args[i + 1].startsWith('--')) {
          return { ok: false, error: 'Missing value for --conditions' };
        }
        val = args[++i];
      }
      conditions.push(...normalizeConditions(val));
      continue;
    }

    if (flagName === '--milestone') {
      if (inlineVal !== undefined) {
        const asBool = parseBooleanLiteral(inlineVal);
        opts.milestoneReached = asBool.ok ? asBool.value : inlineVal;
      } else if (i + 1 < args.length && !args[i + 1].startsWith('--')) {
        const next = args[++i];
        const asBool = parseBooleanLiteral(next);
        opts.milestoneReached = asBool.ok ? asBool.value : next;
      } else {
        opts.milestoneReached = true;
      }
      continue;
    }

    if (STRING_FLAGS.has(flagName)) {
      const key = STRING_FLAGS.get(flagName);
      let val = inlineVal;
      if (val === undefined) {
        if (i + 1 >= args.length || args[i + 1].startsWith('--')) {
          return { ok: false, error: `Missing value for ${flagName}` };
        }
        val = args[++i];
      }
      opts[key] = val;
      continue;
    }

    if (BOOLEAN_FLAGS.has(flagName)) {
      const key = BOOLEAN_FLAGS.get(flagName);
      if (inlineVal !== undefined) {
        const parsed = parseBooleanLiteral(inlineVal);
        if (!parsed.ok) {
          return { ok: false, error: `Invalid boolean value for ${flagName}: ${inlineVal}` };
        }
        opts[key] = parsed.value;
      } else if (i + 1 < args.length && (args[i + 1] === 'true' || args[i + 1] === 'false')) {
        opts[key] = args[++i] === 'true';
      } else {
        opts[key] = true;
      }
      continue;
    }

    return { ok: false, error: `Unknown flag: ${flagName}` };
  }

  if (conditions.length > 0) {
    opts.conditions = conditions;
  }

  return { ok: true, help: false, command, opts };
}

function writeJsonOutput(payload) {
  process.stdout.write(`${JSON.stringify(payload, null, 2)}\n`);
}

export async function runCli(argv = []) {
  const parsed = parseCliArgs(argv);

  if (!parsed.ok) {
    const errPayload = { ok: false, error: parsed.error };
    writeJsonOutput(errPayload);
    return errPayload;
  }

  if (parsed.help) {
    const helpPayload = {
      ok: true,
      usage: 'cli_register.mjs <bind|evidence|snapshot|inspect> [flags]',
      commands: ['bind', 'evidence', 'snapshot', 'inspect'],
    };
    writeJsonOutput(helpPayload);
    return helpPayload;
  }

  const { command, opts } = parsed;
  const dataDir = opts.dataDir;

  let result;
  try {
    switch (command) {
      case 'bind':
        result = await registerBinding(dataDir, opts);
        break;
      case 'evidence':
        result = await recordEvidence(dataDir, opts);
        break;
      case 'snapshot':
        result = await generateSnapshot(dataDir, opts);
        break;
      case 'inspect':
        result = await inspectState(dataDir, opts);
        break;
      default:
        result = {
          ok: false,
          error: command
            ? `Unknown subcommand: ${command}. Expected one of: bind, evidence, snapshot, inspect`
            : 'Missing subcommand. Expected one of: bind, evidence, snapshot, inspect',
        };
        break;
    }
  } catch (err) {
    result = {
      ok: false,
      error: err instanceof Error ? err.message : String(err),
    };
  }

  writeJsonOutput(result);
  return result;
}

function isMainModule() {
  if (!process.argv[1]) return false;
  try {
    const resolved = path.resolve(process.argv[1]);
    if (pathToFileURL(resolved).href === import.meta.url) return true;
    const real = realpathSync(resolved);
    return pathToFileURL(real).href === import.meta.url;
  } catch {
    return false;
  }
}

if (isMainModule()) {
  const result = await runCli(process.argv.slice(2));
  if (!result?.ok) {
    process.exitCode = 1;
  }
}
