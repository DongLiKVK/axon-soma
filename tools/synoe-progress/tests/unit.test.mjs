import { describe, it, before, after } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import http from 'node:http';
import { fileURLToPath, pathToFileURL } from 'node:url';

import * as engine from '../src/progress_engine.mjs';
import {
  createDemoDataset,
  createLongListDataset,
  createDemoProjection,
} from '../fixtures/demo_fixture.mjs';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const TOOL_ROOT = path.resolve(__dirname, '..');

async function loadModuleFromCandidates(relCandidates, label) {
  for (const rel of relCandidates) {
    const abs = path.resolve(__dirname, rel);
    if (fs.existsSync(abs)) {
      return await import(pathToFileURL(abs).href);
    }
  }
  throw new Error(`Could not locate ${label} module. Tried: ${relCandidates.join(', ')}`);
}

function isTruthyValidation(res) {
  if (typeof res === 'boolean') return res;
  if (res && typeof res === 'object') {
    if (typeof res.valid === 'boolean') return res.valid;
    if (typeof res.ok === 'boolean') return res.ok;
    if (typeof res.allowed === 'boolean') return res.allowed;
    if (typeof res.accepted === 'boolean') return res.accepted;
  }
  return false;
}

function walkFiles(dir, exts) {
  const out = [];
  if (!fs.existsSync(dir)) return out;
  const entries = fs.readdirSync(dir, { withFileTypes: true });
  for (const entry of entries) {
    if (entry.name === 'node_modules' || entry.name === '.git') continue;
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      out.push(...walkFiles(full, exts));
    } else if (entry.isFile()) {
      const ext = path.extname(entry.name).toLowerCase();
      if (!exts || exts.has(ext)) {
        out.push(full);
      }
    }
  }
  return out;
}

function httpRequest(port, { method = 'GET', reqPath = '/', headers = {} } = {}) {
  return new Promise((resolve, reject) => {
    const req = http.request(
      {
        hostname: '127.0.0.1',
        port,
        path: reqPath,
        method,
        headers: {
          Host: `127.0.0.1:${port}`,
          ...headers,
        },
      },
      (res) => {
        const chunks = [];
        res.on('data', (chunk) => chunks.push(chunk));
        res.on('end', () => {
          resolve({
            status: res.statusCode,
            headers: res.headers,
            body: Buffer.concat(chunks).toString('utf8'),
          });
        });
      },
    );
    req.on('error', reject);
    req.end();
  });
}

function readSseChunk(port, { reqPath = '/api/events', headers = {}, timeoutMs = 1500 } = {}) {
  return new Promise((resolve, reject) => {
    let settled = false;
    let body = '';
    let status = 0;
    let resHeaders = {};

    const req = http.request(
      {
        hostname: '127.0.0.1',
        port,
        path: reqPath,
        method: 'GET',
        headers: {
          Host: `127.0.0.1:${port}`,
          Accept: 'text/event-stream',
          ...headers,
        },
      },
      (res) => {
        status = res.statusCode;
        resHeaders = res.headers;
        res.setEncoding('utf8');
        res.on('data', (chunk) => {
          body += chunk;
          if (body.includes('\n\n') && !settled) {
            settled = true;
            clearTimeout(timer);
            req.destroy();
            resolve({ status, headers: resHeaders, body });
          }
        });
        res.on('end', () => {
          if (!settled) {
            settled = true;
            clearTimeout(timer);
            resolve({ status, headers: resHeaders, body });
          }
        });
      },
    );

    const timer = setTimeout(() => {
      if (!settled) {
        settled = true;
        req.destroy();
        resolve({ status, headers: resHeaders, body });
      }
    }, timeoutMs);

    req.on('error', (err) => {
      if (!settled) {
        settled = true;
        clearTimeout(timer);
        reject(err);
      }
    });
    req.end();
  });
}

// ---------------------------------------------------------------------------
// 1. Manifest Structure
// ---------------------------------------------------------------------------
describe('Manifest structure', () => {
  const manifest = engine.loadManifest();

  it('defines exactly 7 phases with Phases 1-5 marked scope_to_be_refined', () => {
    assert.ok(manifest && typeof manifest === 'object', 'manifest must be an object');
    assert.ok(Array.isArray(manifest.phases), 'manifest.phases must be an array');
    assert.equal(manifest.phases.length, 7, 'manifest must define exactly 7 phases');

    const phases1to5 = manifest.phases.slice(2);
    assert.equal(phases1to5.length, 5, 'Phases 1-5 must be the last 5 phases');
    for (const phase of phases1to5) {
      const status =
        phase.status ?? phase.scopeStatus ?? phase.scope ?? phase.state ?? '';
      assert.equal(
        status,
        'scope_to_be_refined',
        `Phase ${phase.id ?? phase.name} must be scope_to_be_refined`,
      );
    }
  });

  it('defines subStages 0A through 0.5B', () => {
    const subStages =
      manifest.subStages ??
      manifest.substages ??
      manifest.phases.flatMap((p) => p.subStages ?? p.substages ?? []);
    const ids = new Set(subStages.map((s) => (typeof s === 'string' ? s : s.id ?? s.code)));
    for (const expected of ['0A', '0B', '0C', '0.5A', '0.5B']) {
      assert.ok(ids.has(expected), `Manifest must include subStage ${expected}`);
    }
  });

  it('defines M01-M10 with M09 split into defined_counterexample and real_concurrency_passed', () => {
    const metrics =
      manifest.metrics ??
      manifest.gates ??
      manifest.milestonesM ??
      manifest.mItems ??
      [];
    const list = Array.isArray(metrics) ? metrics : Object.values(metrics);
    const byId = new Map(list.map((m) => [m.id ?? m.code, m]));

    for (let i = 1; i <= 10; i += 1) {
      const id = `M${String(i).padStart(2, '0')}`;
      assert.ok(byId.has(id), `Manifest must include ${id}`);
    }

    const m09Text = JSON.stringify(byId.get('M09'));
    assert.ok(
      m09Text.includes('defined_counterexample'),
      'M09 must include defined_counterexample',
    );
    assert.ok(
      m09Text.includes('real_concurrency_passed'),
      'M09 must include real_concurrency_passed',
    );
  });

  it('encodes 1a legacy policy restricted to G-0C-STOP-NO-NEW-DISPATCH', () => {
    const policyText = JSON.stringify(
      manifest.legacyPolicy ?? manifest.legacyBindings ?? manifest.policies ?? manifest,
    );
    assert.ok(policyText.includes('1a'), 'Manifest must encode 1a legacy policy');
    assert.ok(
      policyText.includes('G-0C-STOP-NO-NEW-DISPATCH'),
      'Manifest 1a legacy policy must reference G-0C-STOP-NO-NEW-DISPATCH',
    );
  });
});

// ---------------------------------------------------------------------------
// 2. Progress Math & Filter Invariance
// ---------------------------------------------------------------------------
describe('Progress math', () => {
  const manifest = engine.loadManifest();

  it('dedups by condition ID and counts only independently verified applicable conditions', () => {
    const base = createDemoDataset();
    // Duplicate verified evidence/task for the same condition G-0C-STOP-NO-NEW-DISPATCH
    const duplicated = {
      ...base,
      tasks: [
        ...base.tasks,
        {
          ...base.tasks[0],
          taskId: 'task-0c-stop-dispatch-dup-condition',
          logicalTaskId: 'task-0c-stop-dispatch-dup-condition',
          jobId: 'job-0c-stop-dispatch-dup-condition',
        },
      ],
      evidence: [
        ...base.evidence,
        {
          ...base.evidence[0],
          id: 'ev-stop-dispatch-dup',
          evidenceId: 'ev-stop-dispatch-dup',
          taskId: 'task-0c-stop-dispatch-dup-condition',
        },
      ],
    };
    duplicated.jobs = duplicated.tasks;

    const projBase = engine.computeProjection(manifest, base);
    const projDup = engine.computeProjection(manifest, duplicated);

    const getPhase0Num = (p) => {
      const p0 = (p.phases ?? []).find((x) => /phase[-_ ]?0$/i.test(String(x.id ?? x.code ?? x.name)));
      return p0?.verifiedCount ?? p0?.numerator ?? p0?.progress?.verified ?? p0?.progress?.numerator;
    };

    assert.equal(
      getPhase0Num(projDup),
      getPhase0Num(projBase),
      'Duplicate verified records for the same condition ID must not double-count numerator',
    );
  });

  it('uses null or 未定义 denominator for Phases 1-5 and NEVER averages 7 phases into product total %', () => {
    const proj = createDemoProjection(manifest);
    assert.ok(Array.isArray(proj.phases), 'projection must expose phases array');
    assert.equal(proj.phases.length, 7, 'projection must contain all 7 phases');

    for (const phase of proj.phases.slice(2)) {
      const denom =
        phase.denominator ??
        phase.totalCount ??
        phase.definedCount ??
        phase.progress?.denominator ??
        phase.progress?.total ??
        null;
      const pct =
        phase.percent ?? phase.percentage ?? phase.progress?.percent ?? null;
      assert.ok(
        denom === null || denom === '未定义' || denom === undefined,
        `Phase ${phase.id} denominator must be null/未定义, got ${String(denom)}`,
      );
      assert.ok(
        pct === null || pct === '未定义' || pct === undefined,
        `Phase ${phase.id} percent must be null/未定义, got ${String(pct)}`,
      );
    }

    // Product total % must NEVER be an average across all 7 phases
    const productTotalPct =
      proj.productTotalPercent ??
      proj.overallPercent ??
      proj.summary?.productTotalPercent ??
      proj.summary?.overallPercent ??
      null;
    assert.ok(
      productTotalPct === null || productTotalPct === '未定义' || productTotalPct === undefined,
      `Product total % must not average 7 phases, got ${String(productTotalPct)}`,
    );
  });

  it('preserves project-level progress under session/run filters', () => {
    const dataset = createDemoDataset();
    const unfiltered = engine.computeProjection(manifest, dataset);
    const filteredBySession = engine.computeProjection(manifest, dataset, {
      sessionId: 'sess-alpha',
    });
    const filteredByRun = engine.computeProjection(manifest, dataset, {
      runId: 'run-beta-02',
    });

    const snapshotProjectProgress = (p) =>
      (p.phases ?? []).map((ph) => ({
        id: ph.id ?? ph.code,
        num: ph.verifiedCount ?? ph.numerator ?? ph.progress?.verified ?? ph.progress?.numerator ?? null,
        den: ph.denominator ?? ph.definedCount ?? ph.totalCount ?? ph.progress?.denominator ?? null,
      }));

    assert.deepEqual(
      snapshotProjectProgress(filteredBySession),
      snapshotProjectProgress(unfiltered),
      'Session filter must not alter project-level progress',
    );
    assert.deepEqual(
      snapshotProjectProgress(filteredByRun),
      snapshotProjectProgress(unfiltered),
      'Run filter must not alter project-level progress',
    );
  });
});

// ---------------------------------------------------------------------------
// 3. validateBinding
// ---------------------------------------------------------------------------
describe('validateBinding', () => {
  const manifest = engine.loadManifest();

  function callValidate(binding) {
    assert.equal(
      typeof engine.validateBinding,
      'function',
      'progress_engine.mjs must export validateBinding',
    );
    try {
      // Support both validateBinding(binding, manifest) and validateBinding(manifest, binding)
      return engine.validateBinding(binding, manifest);
    } catch {
      return { valid: false };
    }
  }

  it('accepts explicit 1a -> G-0C-STOP-NO-NEW-DISPATCH', () => {
    const res = callValidate({
      legacyId: '1a',
      conditionId: 'G-0C-STOP-NO-NEW-DISPATCH',
      explicit: true,
    });
    assert.equal(
      isTruthyValidation(res),
      true,
      '1a -> G-0C-STOP-NO-NEW-DISPATCH must be accepted',
    );
  });

  it('rejects 1a on other 0C conditions', () => {
    const disallowed0c = [
      'G-0C-DESKTOP-EXIT',
      'G-0C-FORCE-KILL',
      'G-0C-REOPEN-RECOVERY',
      'G-0C-INFLIGHT-RECONCILE',
    ];
    for (const conditionId of disallowed0c) {
      const res = callValidate({
        legacyId: '1a',
        conditionId,
        explicit: true,
      });
      assert.equal(
        isTruthyValidation(res),
        false,
        `1a must be rejected for ${conditionId}`,
      );
    }
  });

  it('rejects 1b and Phases 1-5 auto-mapping', () => {
    const rejectedCases = [
      { legacyId: '1b', conditionId: 'G-0C-STOP-NO-NEW-DISPATCH', explicit: false },
      { legacyId: '1b', conditionId: 'G-0C-DESKTOP-EXIT', explicit: true },
      { phaseId: 'phase-1', conditionId: 'G-1-AUTO', autoMapped: true },
      { phaseId: 'phase-2', conditionId: 'G-2-AUTO', autoMapped: true },
      { phaseId: 'phase-3', conditionId: 'G-3-AUTO', autoMapped: true },
      { phaseId: 'phase-4', conditionId: 'G-4-AUTO', autoMapped: true },
      { phaseId: 'phase-5', conditionId: 'G-5-AUTO', autoMapped: true },
    ];
    for (const c of rejectedCases) {
      const res = callValidate(c);
      assert.equal(
        isTruthyValidation(res),
        false,
        `Binding must be rejected: ${JSON.stringify(c)}`,
      );
    }
  });
});

// ---------------------------------------------------------------------------
// 4. Milestones & Evidence Lifecycle
// ---------------------------------------------------------------------------
describe('Milestones and evidence lifecycle', () => {
  const manifest = engine.loadManifest();

  it('recognizes 6 milestones and distinguishes artifact_exported vs merged_and_reverified', () => {
    const milestones =
      engine.MILESTONES ??
      manifest.milestones ??
      manifest.taskMilestones ??
      [];
    const list = Array.isArray(milestones) ? milestones : Object.keys(milestones);
    assert.equal(list.length, 6, 'Must define exactly 6 milestones');

    const proj = createDemoProjection(manifest);
    const serialized = JSON.stringify(proj);
    assert.ok(serialized.includes('artifact_exported'), 'Must preserve artifact_exported');
    assert.ok(serialized.includes('补丁已交付'), 'Must include 补丁已交付 label');
    assert.ok(serialized.includes('merged_and_reverified'), 'Must preserve merged_and_reverified');
    assert.ok(serialized.includes('已合入并复验'), 'Must include 已合入并复验 label');
  });

  it('caps verified=false tasks/evidence at execution_completed', () => {
    const proj = createDemoProjection(manifest);
    const items = proj.tasks ?? proj.jobs ?? proj.items ?? [];
    const forceKill = items.find(
      (t) =>
        t.taskId === 'task-0c-force-kill' ||
        t.conditionId === 'G-0C-FORCE-KILL',
    );
    assert.ok(forceKill, 'Expected task-0c-force-kill in projection');
    assert.equal(
      forceKill.milestone,
      'execution_completed',
      'verified=false must cap milestone at execution_completed',
    );
  });

  it('invalidates stale evidence to stale_needs_reverify on candidateDigest or baselineCommit change', () => {
    const dataset = createDemoDataset();
    // Mutate baselineCommit on an otherwise verified task
    const mutated = {
      ...dataset,
      tasks: dataset.tasks.map((t) =>
        t.taskId === 'task-0a-schema-lock'
          ? { ...t, baselineCommit: 'commit_base_changed_999' }
          : t,
      ),
    };
    mutated.jobs = mutated.tasks;

    const proj = engine.computeProjection(manifest, mutated);
    const items = proj.tasks ?? proj.jobs ?? proj.items ?? [];

    const reopenTask = items.find((t) => t.taskId === 'task-0c-reopen');
    assert.ok(reopenTask, 'Expected task-0c-reopen in projection');
    assert.equal(
      reopenTask.milestone,
      'stale_needs_reverify',
      'candidateDigest mismatch must yield stale_needs_reverify',
    );

    const schemaLock = items.find((t) => t.taskId === 'task-0a-schema-lock');
    assert.ok(schemaLock, 'Expected task-0a-schema-lock in projection');
    assert.equal(
      schemaLock.milestone,
      'stale_needs_reverify',
      'baselineCommit change must invalidate evidence to stale_needs_reverify',
    );
  });
});

// ---------------------------------------------------------------------------
// 5. Event Ordering, Multi-Worktree, Isolation, Usage & Needs-Me
// ---------------------------------------------------------------------------
describe('Event ordering, worktrees, isolation, usage, and Needs-Me', () => {
  const manifest = engine.loadManifest();
  const proj = createDemoProjection(manifest);

  it('ensures late older attempt never clobbers newer attempt', () => {
    const items = proj.tasks ?? proj.jobs ?? proj.items ?? [];
    const stopTask = items.find((t) => t.taskId === 'task-0c-stop-dispatch');
    assert.ok(stopTask, 'Expected task-0c-stop-dispatch in projection');
    assert.equal(stopTask.attempt, 3, 'Newer attempt 3 must win over late attempt 1');
    assert.equal(
      stopTask.milestone,
      'merged_and_reverified',
      'Late attempt 1 must not clobber merged_and_reverified milestone',
    );
  });

  it('keeps same-named file across two distinct worktrees separate', () => {
    const items = proj.tasks ?? proj.jobs ?? proj.items ?? [];
    const matching = items.filter((t) =>
      (t.changedFiles ?? t.files ?? []).includes('crates/soma-core/src/automation_runner.rs'),
    );
    const worktrees = new Set(matching.map((t) => t.worktreeId ?? t.worktreePath));
    assert.ok(
      worktrees.size >= 2,
      `Expected >=2 distinct worktrees editing automation_runner.rs, found ${worktrees.size}`,
    );
  });

  it('isolates unbound jobs into unboundJobs', () => {
    assert.ok(Array.isArray(proj.unboundJobs), 'projection.unboundJobs must be an array');
    assert.ok(proj.unboundJobs.length >= 2, 'Demo unbound jobs must be isolated into unboundJobs');
    const unboundIds = new Set(proj.unboundJobs.map((j) => j.taskId ?? j.jobId));
    assert.ok(unboundIds.has('job-unbound-lint-1'));
    assert.ok(unboundIds.has('job-unbound-legacy-1b'));
  });

  it('never renders unknown / free_pool usage as $0', () => {
    const items = proj.tasks ?? proj.jobs ?? proj.items ?? [];
    const permTask = items.find((t) => t.taskId === 'task-0c-inflight-reconcile');
    assert.ok(permTask, 'Expected permission-blocked task in projection');

    const usageDisplay = String(
      permTask.costDisplay ?? permTask.usageDisplay ?? permTask.usage?.display ?? '',
    );
    assert.notEqual(usageDisplay.trim(), '$0', 'Unknown/free_pool usage must NEVER be $0');
    assert.notEqual(usageDisplay.trim(), '$0.00', 'Unknown/free_pool usage must NEVER be $0.00');
    assert.notEqual(permTask.costUsd, 0, 'costKnown: false must not coerce costUsd to 0');
  });

  it('groups Needs-Me items into 5 categories with permission-blocked task in permission', () => {
    const needsMe = proj.needsMe ?? proj.needsMeGroups ?? {};
    const groups = needsMe.groups ?? needsMe.byCategory ?? needsMe;
    assert.ok(groups && typeof groups === 'object', 'projection must expose Needs-Me groups');

    const keys = Object.keys(groups);
    assert.equal(keys.length, 5, `Needs-Me must have 5 categories, got ${keys.length}: ${keys.join(', ')}`);

    const permItems = groups.permission ?? [];
    assert.ok(Array.isArray(permItems), 'Needs-Me permission group must be an array');
    assert.ok(
      permItems.some((i) => (i.taskId ?? i.jobId) === 'task-0c-inflight-reconcile'),
      'Permission-blocked task must be grouped under permission',
    );
  });

  it('createLongListDataset produces deterministic >=120 items', () => {
    const ds1 = createLongListDataset(120);
    const ds2 = createLongListDataset(120);
    assert.equal(ds1.tasks.length, 120);
    assert.deepEqual(ds1, ds2, 'createLongListDataset must be deterministic');
  });
});

// ---------------------------------------------------------------------------
// 6. Adapter Sanitization & Heartbeat Separation
// ---------------------------------------------------------------------------
describe('Adapter sanitization and heartbeat separation', () => {
  let adapter;

  before(async () => {
    adapter = await loadModuleFromCandidates(
      [
        '../src/axon_adapter.mjs',
        '../src/adapter.mjs',
        '../src/adapters.mjs',
        '../src/data_adapter.mjs',
        '../src/progress_engine.mjs',
      ],
      'adapter',
    );
  });

  it('sanitizeWorktreePath strips local user paths and traversal segments', () => {
    assert.equal(typeof adapter.sanitizeWorktreePath, 'function');
    const winSample = ['C:', 'Users', 'alice', '.axon-rs', 'worktrees', 'wt_demo_a1', 'repo'].join('\\');
    const unixSample = ['', 'home', 'alice', 'worktrees', 'wt_demo_b2'].join('/');
    const traversalSample = '../../etc/passwd';

    const cleanWin = adapter.sanitizeWorktreePath(winSample);
    const cleanUnix = adapter.sanitizeWorktreePath(unixSample);
    const cleanTrav = adapter.sanitizeWorktreePath(traversalSample);

    assert.ok(!cleanWin.includes('alice'), 'Must strip Windows username');
    assert.ok(!/^[A-Za-z]:/.test(cleanWin), 'Must strip Windows drive letter');
    assert.ok(!cleanUnix.includes('alice'), 'Must strip Unix username');
    assert.ok(!cleanTrav.includes('..'), 'Must strip path traversal');
  });

  it('sanitizeText neutralizes XSS payloads', () => {
    assert.equal(typeof adapter.sanitizeText, 'function');
    const xss1 = adapter.sanitizeText('Guard <img src=x onerror=alert(1)>');
    const xss2 = adapter.sanitizeText('Reason <script>window.__xss=1</script>');

    assert.ok(!xss1.includes('<img'), 'Must neutralize <img> tag');
    assert.ok(!xss2.includes('<script'), 'Must neutralize <script> tag');
  });

  it('sanitizeAxonJob sanitizes title, reason, worktreePath, and preserves unknown free_pool cost', () => {
    assert.equal(typeof adapter.sanitizeAxonJob, 'function');
    const rawWinPath = ['C:', 'Users', 'bob', '.axon-rs', 'worktrees', 'wt_demo_x9'].join('\\');
    const sanitized = adapter.sanitizeAxonJob({
      taskId: 'job-xss-1',
      title: 'Test <img src=x onerror=alert(1)>',
      reason: 'Blocked <script>window.__xss=1</script>',
      worktreePath: rawWinPath,
      costKnown: false,
      costTier: 'free_pool',
      costUsd: 0,
    });

    assert.ok(!String(sanitized.title).includes('<img'));
    assert.ok(!String(sanitized.reason).includes('<script'));
    assert.ok(!String(sanitized.worktreePath ?? '').includes('bob'));
    assert.notEqual(sanitized.costUsd, 0, 'costKnown:false free_pool must not stay 0 USD');
  });

  it('separates lastSyncAtMs from lastBusinessProgressAtMs on heartbeat polls', () => {
    const manifest = engine.loadManifest();
    const ds1 = createDemoDataset();
    const ds2 = {
      ...ds1,
      nowMs: ds1.nowMs + 30_000,
      lastSyncAtMs: ds1.lastSyncAtMs + 30_000,
      syncMeta: {
        ...ds1.syncMeta,
        lastSyncAtMs: ds1.lastSyncAtMs + 30_000,
        lastBusinessProgressAtMs: ds1.lastBusinessProgressAtMs,
      },
    };

    const p1 = engine.computeProjection(manifest, ds1);
    const p2 = engine.computeProjection(manifest, ds2);

    const sync1 = p1.lastSyncAtMs ?? p1.syncMeta?.lastSyncAtMs ?? p1.meta?.lastSyncAtMs;
    const sync2 = p2.lastSyncAtMs ?? p2.syncMeta?.lastSyncAtMs ?? p2.meta?.lastSyncAtMs;
    const biz1 =
      p1.lastBusinessProgressAtMs ??
      p1.syncMeta?.lastBusinessProgressAtMs ??
      p1.meta?.lastBusinessProgressAtMs;
    const biz2 =
      p2.lastBusinessProgressAtMs ??
      p2.syncMeta?.lastBusinessProgressAtMs ??
      p2.meta?.lastBusinessProgressAtMs;

    assert.ok(sync2 > sync1, 'Heartbeat sync must advance lastSyncAtMs');
    assert.equal(
      biz2,
      biz1,
      'No-op heartbeat poll must NOT advance lastBusinessProgressAtMs',
    );
  });
});

// ---------------------------------------------------------------------------
// 7. Server Security & SSE Replay
// ---------------------------------------------------------------------------
describe('Server security and SSE replay', () => {
  let serverMod;
  let httpServer;
  let port;

  before(async () => {
    serverMod = await loadModuleFromCandidates(
      ['../src/server.mjs', '../src/http_server.mjs'],
      'server',
    );
    const factory = serverMod.createServer ?? serverMod.createAppServer;
    assert.equal(typeof factory, 'function', 'server module must export createServer');
    const created = factory({ mode: 'demo', host: '127.0.0.1', port: 0 });
    httpServer = created?.server ?? created;
    await new Promise((resolve) => httpServer.listen(0, '127.0.0.1', resolve));
    port = httpServer.address().port;
  });

  after(async () => {
    if (httpServer) {
      await new Promise((resolve) => httpServer.close(resolve));
    }
  });

  it('isAllowedHost permits only loopback hosts', () => {
    assert.equal(typeof serverMod.isAllowedHost, 'function');
    assert.equal(serverMod.isAllowedHost('127.0.0.1:4772'), true);
    assert.equal(serverMod.isAllowedHost('localhost:4772'), true);
    assert.equal(serverMod.isAllowedHost('[::1]:4772'), true);

    assert.equal(serverMod.isAllowedHost('evil.com'), false);
    assert.equal(serverMod.isAllowedHost('localhost.evil.com:4772'), false);
    assert.equal(serverMod.isAllowedHost('0.0.0.0:4772'), false);
    assert.equal(serverMod.isAllowedHost('192.168.1.5:4772'), false);
  });

  it('isAllowedOrigin permits only same-origin/loopback origins', () => {
    assert.equal(typeof serverMod.isAllowedOrigin, 'function');
    assert.equal(serverMod.isAllowedOrigin(undefined), true);
    assert.equal(serverMod.isAllowedOrigin('http://127.0.0.1:4772'), true);
    assert.equal(serverMod.isAllowedOrigin('http://localhost:4772'), true);

    assert.equal(serverMod.isAllowedOrigin('https://evil.com'), false);
    assert.equal(serverMod.isAllowedOrigin('http://localhost.evil.com:4772'), false);
    assert.equal(serverMod.isAllowedOrigin('null'), false);
  });

  it('returns 405 Method Not Allowed on POST and DELETE', async () => {
    const postRes = await httpRequest(port, { method: 'POST', reqPath: '/api/state' });
    const delRes = await httpRequest(port, { method: 'DELETE', reqPath: '/api/state' });
    assert.equal(postRes.status, 405, 'POST must return 405');
    assert.equal(delRes.status, 405, 'DELETE must return 405');
  });

  it('rejects path traversal on /api/evidence/:id', async () => {
    const encoded = await httpRequest(port, { reqPath: '/api/evidence/..%2F..%2Fetc%2Fpasswd' });
    const raw = await httpRequest(port, { reqPath: '/api/evidence/../../etc/passwd' });
    assert.ok(
      [400, 403, 404].includes(encoded.status),
      `Encoded traversal must be rejected, got ${encoded.status}`,
    );
    assert.ok(
      [400, 403, 404].includes(raw.status),
      `Raw traversal must be rejected, got ${raw.status}`,
    );
  });

  it('sends a strict Content-Security-Policy header', async () => {
    const res = await httpRequest(port, { reqPath: '/' });
    const csp = String(res.headers['content-security-policy'] ?? '');
    assert.ok(csp.length > 0, 'Response must include Content-Security-Policy header');
    assert.ok(
      csp.includes("default-src 'self'") || csp.includes("default-src 'none'"),
      `CSP must restrict default-src, got: ${csp}`,
    );
    assert.ok(!csp.includes("'unsafe-eval'"), 'CSP must not allow unsafe-eval');
    assert.ok(!csp.includes('https://'), 'CSP must not reference external CDN hosts');
  });

  it('supports SSE Last-Event-ID / ?since= replay and resync fallback', async () => {
    const initial = await readSseChunk(port, { reqPath: '/api/events' });
    assert.equal(initial.status, 200, 'SSE endpoint must return 200');
    assert.ok(
      String(initial.headers['content-type'] ?? '').includes('text/event-stream'),
      'SSE endpoint must return text/event-stream',
    );

    const replayHeader = await readSseChunk(port, {
      reqPath: '/api/events',
      headers: { 'Last-Event-ID': '0' },
    });
    assert.equal(replayHeader.status, 200);
    assert.ok(replayHeader.body.length > 0, 'Last-Event-ID replay must emit events');

    const resyncFallback = await readSseChunk(port, {
      reqPath: '/api/events?since=999999999',
    });
    assert.equal(resyncFallback.status, 200);
    assert.ok(
      /resync|snapshot|state/i.test(resyncFallback.body),
      `Out-of-range ?since= must trigger resync/snapshot fallback, got: ${resyncFallback.body}`,
    );
  });
});

// ---------------------------------------------------------------------------
// 8. Static Hygiene Audit across tools/synoe-progress/
// ---------------------------------------------------------------------------
describe('Static hygiene audit', () => {
  const files = walkFiles(
    TOOL_ROOT,
    new Set(['.mjs', '.js', '.html', '.css', '.json']),
  );

  // Build regexes dynamically so this test file itself never contains literal forbidden patterns.
  const domSinkPatterns = [
    new RegExp('\\b' + 'inner' + 'HTML\\b'),
    new RegExp('\\b' + 'outer' + 'HTML\\b'),
    new RegExp('\\b' + 'insertAdjacent' + 'HTML\\b'),
    new RegExp('\\bdocument\\.' + 'write\\s*\\('),
    new RegExp('\\b' + 'ev' + 'al\\s*\\('),
    new RegExp('\\bnew\\s+' + 'Func' + 'tion\\s*\\('),
  ];

  const cdnPatterns = [
    new RegExp('https?://[^\\s"\']*\\b' + 'unpkg' + '\\.com', 'i'),
    new RegExp('https?://[^\\s"\']*\\b' + 'jsdelivr' + '\\.net', 'i'),
    new RegExp('https?://[^\\s"\']*\\b' + 'cdnjs' + '\\.cloudflare\\.com', 'i'),
    new RegExp('https?://[^\\s"\']*\\bfonts\\.' + 'googleapis' + '\\.com', 'i'),
    new RegExp('https?://[^\\s"\']*\\bfonts\\.' + 'gstatic' + '\\.com', 'i'),
    new RegExp('https?://[^\\s"\']*\\b' + 'esm' + '\\.sh', 'i'),
  ];

  const localPathPatterns = [
    new RegExp('[A-Za-z]:' + '[/\\\\]' + 'Us' + 'ers' + '[/\\\\]'),
    new RegExp('/' + 'Us' + 'ers' + '/[A-Za-z0-9._-]+/'),
    new RegExp('/' + 'ho' + 'me' + '/[A-Za-z0-9._-]+/'),
    new RegExp('/' + 'mn' + 't/[a-z]/' + 'Us' + 'ers/'),
  ];

  it('contains zero forbidden DOM sinks across tools/synoe-progress/', () => {
    const violations = [];
    for (const file of files) {
      const content = fs.readFileSync(file, 'utf8');
      for (const re of domSinkPatterns) {
        if (re.test(content)) {
          violations.push(`${path.relative(TOOL_ROOT, file)} matched ${re}`);
        }
      }
    }
    assert.deepEqual(violations, [], `Forbidden DOM sinks found:\n${violations.join('\n')}`);
  });

  it('contains zero CDN URLs across tools/synoe-progress/', () => {
    const violations = [];
    for (const file of files) {
      const content = fs.readFileSync(file, 'utf8');
      for (const re of cdnPatterns) {
        if (re.test(content)) {
          violations.push(`${path.relative(TOOL_ROOT, file)} matched ${re}`);
        }
      }
    }
    assert.deepEqual(violations, [], `CDN URLs found:\n${violations.join('\n')}`);
  });

  it('contains zero hardcoded local user paths across tools/synoe-progress/', () => {
    const violations = [];
    for (const file of files) {
      const content = fs.readFileSync(file, 'utf8');
      for (const re of localPathPatterns) {
        if (re.test(content)) {
          violations.push(`${path.relative(TOOL_ROOT, file)} matched ${re}`);
        }
      }
    }
    assert.deepEqual(
      violations,
      [],
      `Hardcoded local user paths found:\n${violations.join('\n')}`,
    );
  });
});
