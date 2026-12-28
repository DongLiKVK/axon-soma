#!/usr/bin/env node
import fs from 'node:fs';
import fsp from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { createRequire } from 'node:module';
import { pathToFileURL } from 'node:url';
import { performance } from 'node:perf_hooks';

import * as serverMod from '../src/server.mjs';
import { createAxonAdapter } from '../src/axon_adapter.mjs';
import { createDemoDataset, createLongListDataset } from '../fixtures/demo_fixture.mjs';

function parseArgs(argv) {
  const opts = { sourceHtml: '', screenshotDir: '.local/synoe-progress/screenshots' };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (a === '--source-html' && argv[i + 1]) opts.sourceHtml = argv[++i];
    else if (a.startsWith('--source-html=')) opts.sourceHtml = a.slice('--source-html='.length);
    else if (a === '--screenshot-dir' && argv[i + 1]) opts.screenshotDir = argv[++i];
    else if (a.startsWith('--screenshot-dir=')) opts.screenshotDir = a.slice('--screenshot-dir='.length);
  }
  return opts;
}

async function loadPlaywright() {
  const req = createRequire(import.meta.url);
  const candidates = [];
  if (process.env.PLAYWRIGHT_MODULE) candidates.push(process.env.PLAYWRIGHT_MODULE);
  for (const entry of (process.env.NODE_PATH || '').split(path.delimiter).filter(Boolean)) {
    candidates.push(path.join(entry, 'playwright'), entry);
  }
  candidates.push(
    path.join(os.homedir(), '.gemini', 'config', 'plugins', 'guizang-design', 'node_modules', 'playwright'),
    'playwright',
    'playwright-core',
  );
  for (const candidate of candidates) {
    try {
      const mod = req(candidate);
      if (mod?.chromium) return mod;
    } catch {
      try {
        const url = path.isAbsolute(candidate) ? pathToFileURL(candidate).href : candidate;
        const mod = await import(url);
        if (mod?.chromium || mod?.default?.chromium) return mod.chromium ? mod : mod.default;
      } catch { /* try next */ }
    }
  }
  throw new Error('Playwright module not found via PLAYWRIGHT_MODULE, NODE_PATH, plugin path, or require');
}

function findFallbackChromeExe() {
  const base = path.join(process.env.LOCALAPPDATA || '', 'ms-playwright');
  if (!base || !fs.existsSync(base)) return undefined;
  const stack = [{ dir: base, depth: 0 }];
  while (stack.length) {
    const { dir, depth } = stack.pop();
    if (depth > 4) continue;
    let entries;
    try { entries = fs.readdirSync(dir, { withFileTypes: true }); } catch { continue; }
    for (const e of entries) {
      const full = path.join(dir, e.name);
      if (e.isFile() && e.name.toLowerCase() === 'chrome.exe') return full;
      if (e.isDirectory() && (depth > 0 || e.name.startsWith('chromium'))) {
        stack.push({ dir: full, depth: depth + 1 });
      }
    }
  }
  return undefined;
}

async function launchBrowser(playwright) {
  try {
    return await playwright.chromium.launch({ headless: true });
  } catch (err) {
    const executablePath = findFallbackChromeExe();
    if (!executablePath) throw err;
    return await playwright.chromium.launch({ headless: true, executablePath });
  }
}

async function resolveStandaloneBuilder() {
  if (typeof serverMod.buildStandaloneHtmlFile === 'function') return serverMod.buildStandaloneHtmlFile;
  for (const rel of ['../src/standalone.mjs', '../src/build_standalone.mjs', '../src/renderer.mjs']) {
    try {
      const m = await import(rel);
      if (typeof m.buildStandaloneHtmlFile === 'function') return m.buildStandaloneHtmlFile;
    } catch { /* try next */ }
  }
  throw new Error('buildStandaloneHtmlFile export not found');
}

function percentile(sorted, p) {
  if (!sorted.length) return 0;
  const idx = Math.min(sorted.length - 1, Math.max(0, Math.ceil((p / 100) * sorted.length) - 1));
  return Number(sorted[idx].toFixed(2));
}

function summarizeLatency(samples) {
  const sorted = [...samples].sort((a, b) => a - b);
  return {
    count: sorted.length,
    p50Ms: percentile(sorted, 50),
    p95Ms: percentile(sorted, 95),
    p99Ms: percentile(sorted, 99),
    maxMs: sorted.length ? Number(sorted[sorted.length - 1].toFixed(2)) : 0,
  };
}

function cloneDataset(ds) {
  return JSON.parse(JSON.stringify(ds));
}

function build120Dataset(base) {
  return createLongListDataset(120, base);
}

function injectXssPayload(base) {
  const ds = cloneDataset(base);
  const payload = `<img src=x onerror="window.__xss=1"><script>window.__xss=2</script>`;
  if (Array.isArray(ds.tasks) && ds.tasks.length) {
    ds.tasks[0].title = `XSS ${payload}`;
    ds.tasks[0].reason = payload;
  }
  if (Array.isArray(ds.jobs) && ds.jobs.length) {
    ds.jobs[0].title = `XSS ${payload}`;
  }
  return { ds, payload };
}

function seedLocalFiles(dataDir, ds) {
  fs.mkdirSync(dataDir, { recursive: true });
  const bindings = [];
  for (const t of [...(ds.tasks || [])]) {
    if (t && t.conditionId) {
      bindings.push({
        jobId: t.jobId || t.taskId,
        taskId: t.taskId,
        conditionId: t.conditionId,
        legacyId: t.legacyId || null,
        explicit: true,
        phaseId: t.phaseId || null,
        subStageId: t.subStageId || null,
      });
    }
  }
  for (const b of ds.bindings || []) {
    if (b && b.conditionId) bindings.push(b);
  }
  fs.writeFileSync(path.join(dataDir, 'bindings.json'), JSON.stringify({ bindings }, null, 2), 'utf8');
  fs.writeFileSync(
    path.join(dataDir, 'evidence.json'),
    JSON.stringify({ records: ds.evidence || [] }, null, 2),
    'utf8',
  );
}

function toUpstreamPayload(ds, rev = 1) {
  const allJobs = [
    ...(Array.isArray(ds.tasks) ? ds.tasks : []),
    ...(Array.isArray(ds.unboundJobs) ? ds.unboundJobs : []),
  ];
  const seen = new Set();
  const jobs = [];
  for (const j of allJobs) {
    if (!j || typeof j !== 'object') continue;
    const id = j.jobId || j.taskId;
    if (id) {
      if (seen.has(id)) continue;
      seen.add(id);
    }
    jobs.push({ ...j, jobId: id || `job-${jobs.length + 1}` });
  }
  return { health: { ok: true }, status: { ok: true, rev }, jobs };
}

async function ensureSourceHtml(sourceHtmlOpt, tempDir) {
  if (sourceHtmlOpt && fs.existsSync(sourceHtmlOpt)) return path.resolve(sourceHtmlOpt);
  const fallback = path.join(tempDir, 'source_arch.html');
  await fsp.writeFile(
    fallback,
    `<!doctype html><html lang="zh-CN"><head><meta charset="utf-8"><title>Synoe Arch</title></head><body>` +
      `<main><section id="sec01"><h1>架构总览</h1><a href="#sec19">跳转第19章</a></section>` +
      `<section id="sec19"><h2>第19章 进度与治理</h2><p>Architecture section 19 content.</p></section></main></body></html>`,
    'utf8',
  );
  return fallback;
}

async function main() {
  const opts = parseArgs(process.argv.slice(2));
  const screenshotDir = path.resolve(opts.screenshotDir);
  await fsp.mkdir(screenshotDir, { recursive: true });
  const tempDir = await fsp.mkdtemp(path.join(os.tmpdir(), 'synoe-progress-e2e-'));

  const checks = [];
  const record = (id, pass, details = {}) => checks.push({ id, pass: Boolean(pass), details });

  let browser;
  let server;
  let pollServer;
  let adapter;
  let pollAdapter;
  let sseLatency = { count: 0, p50Ms: 0, p95Ms: 0, p99Ms: 0, maxMs: 0, targetMs: 200, pass: false };
  let pollingMetrics = { intervalMs: 0, endToEndMs: 0, samples: 0, pass: false };

  try {
    const sourceHtmlPath = await ensureSourceHtml(opts.sourceHtml, tempDir);
    const baseDemo = createDemoDataset();
    // Ensure at least one bound task is non-terminal so adaptive polling never short-circuits during E2E
    if (Array.isArray(baseDemo.tasks) && !baseDemo.tasks.some((t) => t.status === 'running')) {
      baseDemo.tasks.push({
        taskId: 'task-e2e-live',
        logicalTaskId: 'task-e2e-live',
        jobId: 'job-e2e-live-1',
        attempt: 1,
        attemptId: 'att-1',
        phaseId: 'phase-0',
        subStageId: '0C',
        conditionId: 'G-0C-REOPEN-AWAITING-RESUME',
        title: 'Live E2E active task',
        status: 'running',
        milestone: 'in_progress',
        verified: false,
        costKnown: false,
        costTier: 'free_pool',
        worktreeId: 'wt_e2e_live',
        updatedAtMs: Date.now(),
      });
    }
    let currentDataset = cloneDataset(baseDemo);
    let rev = 1;
    const eventDataDir = path.join(tempDir, 'event-data');
    seedLocalFiles(eventDataDir, currentDataset);

    adapter = createAxonAdapter({
      dataDir: eventDataDir,
      activeIntervalMs: 60000,
      idleIntervalMs: 60000,
      upstreamOverride: async () => toUpstreamPayload(currentDataset, rev),
    });
    adapter.start();
    await adapter.pollOnce();

    const createDashboardServer = serverMod.createDashboardServer;
    server = await createDashboardServer({
      host: '127.0.0.1',
      port: 0,
      adapter,
      sourceHtmlPath,
      dataDir: eventDataDir,
    });
    const started = await server.start();
    const baseUrl = started?.url || server.getAddress?.()?.url || `http://127.0.0.1:${started?.port}`;

    const playwright = await loadPlaywright();
    browser = await launchBrowser(playwright);
    const context = await browser.newContext({ viewport: { width: 1440, height: 900 } });
    const page = await context.newPage();

    const dialogs = [];
    page.on('dialog', async (d) => { dialogs.push(d.message()); await d.dismiss(); });

    // P01: Dual-view toggle & #sec19 hash auto-switch
    await page.goto(baseUrl, { waitUntil: 'networkidle' });
    const defaultText = await page.locator('body').innerText();
    const defaultIsProgress = defaultText.includes('开发进度') &&
      (await page.locator('[data-view="progress"][aria-selected="true"], [data-view="progress"].active, button[aria-pressed="true"]:has-text("开发进度"), .tab.active:has-text("开发进度")').count()) > 0 ||
      (await page.locator('[data-panel="progress"]:visible, #progress-view:visible, #view-progress:visible').count()) > 0;

    await page.goto(`${baseUrl}/#sec19`, { waitUntil: 'networkidle' });
    await page.waitForTimeout(150);
    const sec19Visible = (await page.locator('#sec19').count()) > 0 && await page.locator('#sec19').first().isVisible().catch(() => false);
    const archActive = sec19Visible ||
      (await page.locator('[data-panel="architecture"]:visible, #architecture-view:visible, #view-doc:visible, iframe:visible').count()) > 0;
    await page.screenshot({ path: path.join(screenshotDir, 'architecture-doc.png'), fullPage: false });

    const progressTab = page.locator('button:has-text("开发进度"), a:has-text("开发进度"), [data-view="progress"]').first();
    if (await progressTab.count()) await progressTab.click();
    await page.waitForTimeout(150);
    const returnedToProgress = (await page.locator('body').innerText()).includes('已通过阶段数');
    record('P01', defaultIsProgress && archActive && returnedToProgress, { defaultIsProgress, archActive, returnedToProgress });

    // P02: Phase 0-5 roadmap, 0A-0.5B & M01-M10 (M09 split), 范围待细化, 已通过阶段数 / 7
    const expandBtns = page.locator('details:not([open]) > summary');
    let expandLoops = 0;
    while (expandLoops++ < 20 && (await expandBtns.count()) > 0) {
      await expandBtns.first().click().catch(() => {});
      await page.waitForTimeout(30);
    }
    await page.waitForTimeout(150);
    const p02Text = await page.locator('body').innerText();
    const hasPhases = ['Phase 0', 'Phase 1', 'Phase 2', 'Phase 3', 'Phase 4', 'Phase 5'].every((p) => p02Text.includes(p));
    const hasSubPhases = ['0A', '0B', '0C', '0D', '0.5A', '0.5B'].every((s) => p02Text.includes(s));
    const hasMilestones = ['M01', 'M02', 'M03', 'M04', 'M05', 'M06', 'M07', 'M08', 'M09', 'M10'].every((m) => p02Text.includes(m));
    const hasM09Split = /M09[aAbB]|M09-1|M09.*拆分|M09a/i.test(p02Text);
    const scopeBadges = await page.locator(':text("范围待细化")').count();
    const hasPassed7 = /已通过阶段数[\s\S]{0,20}\/\s*7/.test(p02Text);
    record('P02', hasPhases && hasSubPhases && hasMilestones && hasM09Split && scopeBadges >= 5 && hasPassed7, {
      hasPhases, hasSubPhases, hasMilestones, hasM09Split, scopeBadges, hasPassed7,
    });

    // P03: Legacy 1a mapped ONLY to G-0C-STOP-NO-NEW-DISPATCH
    const p03Res = await page.evaluate(() => {
      const nodes = [...document.querySelectorAll('tr, li, [data-gate-id], .gate-item, .condition-item')];
      const matches = nodes.filter((el) => /G-0C-/.test(el.textContent || ''));
      const with1a = matches.filter((el) => /\b1a\b/.test(el.textContent || ''));
      const stopHas1a = with1a.some((el) => (el.textContent || '').includes('G-0C-STOP-NO-NEW-DISPATCH'));
      const othersClean = with1a.every((el) => (el.textContent || '').includes('G-0C-STOP-NO-NEW-DISPATCH'));
      const separate0C = matches.length >= 2;
      return { matchCount: matches.length, with1aCount: with1a.length, stopHas1a, othersClean, separate0C };
    });
    record('P03', p03Res.stopHas1a && p03Res.othersClean && p03Res.separate0C, p03Res);

    // P04: 6-milestone chain (补丁已交付 vs 已合入并复验) & stale evidence warning
    const hasPatchDelivered = p02Text.includes('补丁已交付');
    const hasMergedVerified = p02Text.includes('已合入并复验');
    const hasStaleWarning = /证据过期|过期证据|stale/i.test(p02Text);
    const chainItems = await page.locator('[data-chain-step], .milestone-chain-step, .chain-node').count();
    record('P04', hasPatchDelivered && hasMergedVerified && hasStaleWarning && (chainItems === 0 || chainItems >= 6), {
      hasPatchDelivered, hasMergedVerified, hasStaleWarning, chainItems,
    });

    // P05: Needs-Me panel zero interactive action controls; unknown/free_pool never shows $0
    const p05Res = await page.evaluate(() => {
      const panel = document.querySelector('[data-panel="needs-me"], #needs-me, [data-section="needs-me"]') ||
        [...document.querySelectorAll('section, aside, div')].find((el) =>
          (el.querySelector('h2, h3, .panel-title')?.textContent || '').includes('需要我'),
        );
      const controls = panel ? panel.querySelectorAll('button, a, input').length : -1;
      const usageNodes = [...document.querySelectorAll('[data-cost], [data-usage], .cost-cell, .usage-badge, tr, li')]
        .filter((el) => /free_pool|unknown|未知|免费池/i.test(el.textContent || ''));
      const badDollarZero = usageNodes.some((el) => /\$0(?:\.00)?\b/.test(el.textContent || ''));
      return { panelFound: Boolean(panel), controls, usageCount: usageNodes.length, badDollarZero };
    });
    record('P05', p05Res.panelFound && p05Res.controls === 0 && !p05Res.badDollarZero, p05Res);

    // P10 (Wide 1440x900) + screenshot
    await page.setViewportSize({ width: 1440, height: 900 });
    await page.evaluate(() => window.scrollTo(0, 0));
    await page.waitForTimeout(100);
    const wideOverflow = await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth + 1);
    await page.screenshot({ path: path.join(screenshotDir, 'dashboard-wide.png'), fullPage: false });

    // P10 (Narrow 390x844) + screenshot
    await page.setViewportSize({ width: 390, height: 844 });
    await page.evaluate(() => window.scrollTo(0, 0));
    await page.waitForTimeout(150);
    const narrowOverflow = await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth + 1);
    await page.screenshot({ path: path.join(screenshotDir, 'dashboard-narrow.png'), fullPage: false });
    record('P10', wideOverflow && narrowOverflow, { wideOverflow, narrowOverflow });
    await page.setViewportSize({ width: 1440, height: 900 });

    // P06: XSS payloads render as inert text
    const { ds: xssDs, payload: xssPayload } = injectXssPayload(baseDemo);
    currentDataset = xssDs;
    seedLocalFiles(eventDataDir, currentDataset);
    rev++;
    adapter.reloadLocalFiles('xss_seed');
    await adapter.pollOnce();
    await page.reload({ waitUntil: 'networkidle' });
    const xssCheck = await page.evaluate(() => ({
      xssGlobal: typeof window.__xss === 'undefined',
      injectedImgs: document.querySelectorAll('img[src="x"]').length,
      text: document.body.innerText,
    }));
    const xssRenderedAsText = /(?:<|&lt;)img src=x onerror=/.test(xssCheck.text);
    record('P06', xssCheck.xssGlobal && xssCheck.injectedImgs === 0 && dialogs.length === 0 && xssRenderedAsText, {
      xssGlobal: xssCheck.xssGlobal, injectedImgs: xssCheck.injectedImgs, dialogCount: dialogs.length, xssRenderedAsText, payloadLength: xssPayload.length,
    });

    // P07: 120-item dataset pagination & unbound jobs isolation
    currentDataset = build120Dataset(baseDemo);
    seedLocalFiles(eventDataDir, currentDataset);
    rev++;
    adapter.reloadLocalFiles('bulk_seed');
    await adapter.pollOnce();
    await page.reload({ waitUntil: 'networkidle' });
    const nextBtn = page.locator('button:has-text("下一页"), button:has-text("Next"), [data-page="next"]').first();
    const hasPagination = (await nextBtn.count()) > 0;
    const beforePageText = await page.locator('body').innerText();
    if (hasPagination && await nextBtn.isEnabled().catch(() => false)) {
      await nextBtn.click();
      await page.waitForTimeout(120);
    }
    const afterPageText = await page.locator('body').innerText();
    const pageChanged = beforePageText !== afterPageText;
    const unboundIsolated = await page.evaluate(() => {
      const unboundSec = document.querySelector('[data-section="unbound"], #unbound-jobs, .unbound-jobs');
      const boundSec = document.querySelector('[data-section="roadmap"], #roadmap, .roadmap');
      const unboundText = unboundSec?.textContent || '';
      const boundText = boundSec?.textContent || '';
      return /Unbound synthetic job|Unbound orphan job|未绑定/.test(unboundText || document.body.innerText) &&
        !boundText.includes('Unbound synthetic job');
    });
    record('P07', hasPagination && pageChanged && unboundIsolated, { hasPagination, pageChanged, unboundIsolated });

    // P08: Dual-tab single collector & UI state preserved across SSE updates
    currentDataset = cloneDataset(baseDemo);
    seedLocalFiles(eventDataDir, currentDataset);
    rev++;
    adapter.reloadLocalFiles('restore_demo');
    await adapter.pollOnce();
    const page2 = await context.newPage();
    await page.goto(baseUrl, { waitUntil: 'networkidle' });
    await page2.goto(baseUrl, { waitUntil: 'networkidle' });
    await page.waitForTimeout(250);
    const healthRes = await fetch(`${baseUrl}/api/health`).then((r) => r.json());
    const subscriberCount = Number(healthRes.subscriberCount ?? healthRes.sseSubscribers ?? healthRes.subscribers ?? 0);

    const filterInput = page.locator('input[type="search"]').first();
    let filterSet = false;
    if (await filterInput.count()) {
      await filterInput.fill('Stop');
      filterSet = true;
    }
    const firstDetails = page.locator('details').first();
    if (await firstDetails.count()) await firstDetails.evaluate((el) => { el.open = true; });

    rev++;
    if (Array.isArray(currentDataset.tasks) && currentDataset.tasks.length) {
      const liveTask = currentDataset.tasks.find((t) => t.status === 'running') || currentDataset.tasks[0];
      liveTask.updatedAtMs = Date.now();
    }
    await adapter.pollOnce();
    await page.waitForTimeout(200);

    const filterPreserved = !filterSet || await filterInput.evaluate((el) => el.value === 'Stop');
    const expandedPreserved = (await firstDetails.count()) === 0 || await firstDetails.evaluate((el) => el.open === true);
    record('P08', subscriberCount >= 2 && filterPreserved && expandedPreserved, {
      subscriberCount, filterPreserved, expandedPreserved,
    });

    // SSE event-mode latency (>= 10 pushed updates vs 200ms target)
    await page.evaluate(() => {
      window.__sseMarks = [];
      const es = new EventSource('/api/events');
      es.onmessage = (ev) => window.__sseMarks.push({ at: performance.now(), data: ev.data });
      es.addEventListener('snapshot', (ev) => window.__sseMarks.push({ at: performance.now(), data: ev.data }));
      es.addEventListener('update', (ev) => window.__sseMarks.push({ at: performance.now(), data: ev.data }));
      window.__e2eEs = es;
    });
    await page.waitForTimeout(150);
    const sseSamples = [];
    for (let i = 0; i < 12; i++) {
      const prevCount = await page.evaluate(() => window.__sseMarks.length);
      const t0 = performance.now();
      rev++;
      const liveTask = currentDataset.tasks.find((t) => t.status === 'running') || currentDataset.tasks[0];
      liveTask.updatedAtMs = Date.now() + i;
      liveTask.reason = `sse-tick-${rev}`;
      await adapter.pollOnce();
      await page.waitForFunction((n) => window.__sseMarks.length > n, prevCount, { timeout: 2000 }).catch(() => {});
      sseSamples.push(performance.now() - t0);
    }
    await page.evaluate(() => window.__e2eEs?.close());
    await page2.close();
    const sseStats = summarizeLatency(sseSamples);
    sseLatency = { ...sseStats, targetMs: 200, pass: sseStats.count >= 10 && sseStats.p95Ms <= 200 };

    // Polling-mode interval + end-to-end latency
    const pollDataDir = path.join(tempDir, 'poll-data');
    seedLocalFiles(pollDataDir, currentDataset);
    let pollCalls = [];
    pollAdapter = createAxonAdapter({
      dataDir: pollDataDir,
      activeIntervalMs: 150,
      idleIntervalMs: 150,
      upstreamOverride: async () => {
        pollCalls.push(performance.now());
        rev++;
        const liveTask = currentDataset.tasks.find((t) => t.status === 'running') || currentDataset.tasks[0];
        liveTask.updatedAtMs = Date.now();
        return toUpstreamPayload(currentDataset, rev);
      },
    });
    pollAdapter.start();
    pollServer = await createDashboardServer({
      host: '127.0.0.1',
      port: 0,
      adapter: pollAdapter,
      sourceHtmlPath,
      dataDir: pollDataDir,
    });
    const pollStarted = await pollServer.start();
    const pollUrl = pollStarted?.url || pollServer.getAddress?.()?.url || `http://127.0.0.1:${pollStarted?.port}`;
    const tPollStart = performance.now();
    await page.goto(pollUrl, { waitUntil: 'networkidle' });
    await page.waitForTimeout(650);
    const endToEndMs = Number((performance.now() - tPollStart).toFixed(2));
    const intervals = [];
    for (let i = 1; i < pollCalls.length; i++) intervals.push(pollCalls[i] - pollCalls[i - 1]);
    const avgInterval = intervals.length ? Number((intervals.reduce((a, b) => a + b, 0) / intervals.length).toFixed(2)) : 0;
    pollingMetrics = { intervalMs: avgInterval, endToEndMs, samples: pollCalls.length, pass: pollCalls.length >= 2 };

    // P09: Offline file:// standalone HTML snapshot + isolated 演示模式 toggle
    const buildStandaloneHtmlFile = await resolveStandaloneBuilder();
    const standaloneSnapshotPath = path.join(tempDir, 'standalone_snapshot.json');
    await fsp.writeFile(standaloneSnapshotPath, JSON.stringify(adapter.getSnapshot(), null, 2), 'utf8');
    const standalonePath = path.join(tempDir, 'standalone_snapshot.html');
    await buildStandaloneHtmlFile({
      outputPath: standalonePath,
      sourceHtmlPath,
      snapshotPath: standaloneSnapshotPath,
    });
    await page.goto(pathToFileURL(standalonePath).href, { waitUntil: 'load' });
    await page.waitForTimeout(150);
    const offlineTextBefore = await page.locator('body').innerText();
    const hasOfflineBanner = /离线|offline/i.test(offlineTextBefore);
    const demoToggle = page.locator('button:has-text("演示模式"), input[type="checkbox"][data-demo], [data-action="toggle-demo"]').first();
    let demoToggled = false;
    let stateCleanAfterOff = false;
    if (await demoToggle.count()) {
      await demoToggle.click();
      await page.waitForTimeout(150);
      demoToggled = true;
      await page.screenshot({ path: path.join(screenshotDir, 'demo-mode.png'), fullPage: false });
      await demoToggle.click();
      await page.waitForTimeout(150);
      const offlineTextAfter = await page.locator('body').innerText();
      stateCleanAfterOff = !/演示数据已覆盖|demo-polluted/i.test(offlineTextAfter) &&
        offlineTextAfter.length > 0;
    }
    record('P09', hasOfflineBanner && demoToggled && stateCleanAfterOff, {
      hasOfflineBanner, demoToggled, stateCleanAfterOff, standalonePath,
    });
  } finally {
    if (browser) await browser.close().catch(() => {});
    if (pollServer) await (pollServer.close?.() || pollServer.stop?.());
    if (server) await (server.close?.() || server.stop?.());
    if (pollAdapter) pollAdapter.stop?.();
    if (adapter) adapter.stop?.();
    await fsp.rm(tempDir, { recursive: true, force: true }).catch(() => {});
  }

  const allChecksPass = checks.length === 10 && checks.every((c) => c.pass) && sseLatency.pass && pollingMetrics.pass;
  const report = {
    ok: allChecksPass,
    screenshotDir,
    checks,
    latency: { sseEventMode: sseLatency, pollingMode: pollingMetrics },
  };
  console.log(JSON.stringify(report, null, 2));
  process.exitCode = allChecksPass ? 0 : 1;
}

main().catch((err) => {
  console.error(JSON.stringify({ ok: false, error: err?.stack || String(err) }, null, 2));
  process.exitCode = 1;
});
