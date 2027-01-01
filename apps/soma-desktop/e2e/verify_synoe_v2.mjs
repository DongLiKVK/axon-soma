#!/usr/bin/env node
import { spawn, spawnSync } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const REPO_ROOT = path.resolve(__dirname, "..", "..", "..");
const require = createRequire(import.meta.url);

const DEFAULT_CSV_TEMPLATE =
  "c:\\Users\\Administrator\\.codex\\visualizations\\2026\\12\\30\\01a2c7b7-cb34-7e23-b520-f4260ba47ca5\\Soma-2.6-独立验收\\Soma-2.6-91项复验.csv";

function parseArgs(argv) {
  let outDir = path.join(REPO_ROOT, ".local", "runs", "synoe-v2-verify");
  let csvTemplate = DEFAULT_CSV_TEMPLATE;
  let reproMode = false;
  let targetSha = "";
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--out-dir" && argv[i + 1]) {
      outDir = path.resolve(argv[i + 1]);
      i += 1;
    } else if (arg.startsWith("--out-dir=")) {
      outDir = path.resolve(arg.slice("--out-dir=".length));
    } else if (arg === "--csv-template" && argv[i + 1]) {
      csvTemplate = path.resolve(argv[i + 1]);
      i += 1;
    } else if (arg === "--target-sha" && argv[i + 1]) {
      targetSha = argv[i + 1].trim();
      i += 1;
    } else if (arg.startsWith("--target-sha=")) {
      targetSha = arg.slice("--target-sha=".length).trim();
    } else if (arg === "--repro-mode") {
      reproMode = true;
    }
  }
  return { outDir, csvTemplate, reproMode, targetSha };
}

function sha256Hex(buf) {
  return crypto.createHash("sha256").update(buf).digest("hex");
}

function assert(cond, message) {
  if (!cond) {
    throw new Error(`Assertion failed: ${message}`);
  }
}

function tryRequirePlaywright(candidate) {
  try {
    return { mod: require(candidate), source: candidate };
  } catch {
    return null;
  }
}

async function loadPlaywright() {
  for (const name of ["playwright", "playwright-core"]) {
    try {
      const mod = await import(name);
      return { mod: mod.default ?? mod, source: name };
    } catch {
      // Continue searching fallback paths.
    }
  }

  const candidates = [];
  if (process.env.PLAYWRIGHT_MODULE) {
    candidates.push(process.env.PLAYWRIGHT_MODULE);
  }
  if (process.env.NODE_PATH) {
    for (const dir of process.env.NODE_PATH.split(path.delimiter).filter(Boolean)) {
      candidates.push(path.join(dir, "playwright"));
      candidates.push(path.join(dir, "playwright-core"));
    }
  }

  const npmRootRes = spawnSync(
    process.platform === "win32" ? "npm.cmd" : "npm",
    ["root", "-g"],
    { encoding: "utf8", windowsHide: true }
  );
  if (npmRootRes.status === 0 && npmRootRes.stdout) {
    const globalRoot = npmRootRes.stdout.trim();
    if (globalRoot) {
      candidates.push(path.join(globalRoot, "playwright"));
      candidates.push(path.join(globalRoot, "playwright-core"));
    }
  }

  const homeDir = os.homedir();
  candidates.push(
    path.join(homeDir, ".gemini", "config", "plugins", "guizang-design", "node_modules", "playwright"),
    path.join(homeDir, ".gemini", "config", "plugins", "guizang-design", "node_modules", "playwright-core")
  );

  for (const candidate of candidates) {
    const found = tryRequirePlaywright(candidate);
    if (found) return found;
  }

  throw new Error(
    "Playwright module not found. Install playwright or set PLAYWRIGHT_MODULE=/path/to/playwright."
  );
}

function findCachedChromiumExecutable() {
  if (process.env.CHROMIUM_PATH && fs.existsSync(process.env.CHROMIUM_PATH)) {
    return process.env.CHROMIUM_PATH;
  }
  const cacheRoots = [];
  if (process.platform === "win32" && process.env.LOCALAPPDATA) {
    cacheRoots.push(path.join(process.env.LOCALAPPDATA, "ms-playwright"));
  } else if (process.platform === "darwin") {
    cacheRoots.push(path.join(os.homedir(), "Library", "Caches", "ms-playwright"));
  } else {
    cacheRoots.push(path.join(os.homedir(), ".cache", "ms-playwright"));
  }

  for (const root of cacheRoots) {
    if (!fs.existsSync(root)) continue;
    const entries = fs
      .readdirSync(root, { withFileTypes: true })
      .filter((d) => d.isDirectory() && d.name.startsWith("chromium-"))
      .map((d) => d.name)
      .sort()
      .reverse();
    for (const dir of entries) {
      const possible = [
        path.join(root, dir, "chrome-win64", "chrome.exe"),
        path.join(root, dir, "chrome-win", "chrome.exe"),
        path.join(root, dir, "chrome-linux", "chrome"),
        path.join(root, dir, "chrome-mac", "Chromium.app", "Contents", "MacOS", "Chromium"),
      ];
      for (const exe of possible) {
        if (fs.existsSync(exe)) return exe;
      }
    }
  }
  return undefined;
}

async function launchChromium(chromium) {
  try {
    return await chromium.launch({ headless: true });
  } catch (firstErr) {
    const executablePath = findCachedChromiumExecutable();
    if (!executablePath) {
      throw new Error(
        `Failed to launch Playwright Chromium and no cached binary was found. Run \`npx playwright install chromium\` or set CHROMIUM_PATH. Root error: ${firstErr.message}`
      );
    }
    return chromium.launch({ headless: true, executablePath });
  }
}

function resolveDesktopBinary() {
  const exeName = process.platform === "win32" ? "soma-desktop.exe" : "soma-desktop";
  if (process.env.SOMA_DESKTOP_BIN) {
    if (!fs.existsSync(process.env.SOMA_DESKTOP_BIN)) {
      throw new Error(`SOMA_DESKTOP_BIN does not exist: ${process.env.SOMA_DESKTOP_BIN}`);
    }
    return path.resolve(process.env.SOMA_DESKTOP_BIN);
  }
  const debugBin = path.join(REPO_ROOT, "target", "debug", exeName);
  const releaseBin = path.join(REPO_ROOT, "target", "release", exeName);
  if (fs.existsSync(debugBin)) return debugBin;
  if (fs.existsSync(releaseBin)) return releaseBin;
  throw new Error("soma-desktop binary not found. Set SOMA_DESKTOP_BIN=/path/to/soma-desktop.exe.");
}

function buildIsolatedEnv(tempDataDir) {
  const env = { ...process.env };
  const secretKeyPatterns = [
    /_API_KEY$/i,
    /_TOKEN$/i,
    /^OPENAI_/,
    /^ANTHROPIC_/,
    /^DEEPSEEK_/,
    /^GEMINI_/,
    /^GOOGLE_API_/,
    /^OPENROUTER_/,
    /^XAI_/,
    /^GROQ_/,
    /^MISTRAL_/,
    /^COHERE_/,
    /^AZURE_OPENAI_/,
    /^SOMA_GATEWAY_/,
  ];
  for (const key of Object.keys(env)) {
    if (secretKeyPatterns.some((re) => re.test(key))) {
      delete env[key];
    }
  }
  env.SOMA_DATA_DIR = tempDataDir;
  return env;
}

function startDesktopServer(binPath, dataDir, cwdOverride = REPO_ROOT) {
  return new Promise((resolve, reject) => {
    const proc = spawn(
      binPath,
      ["--no-launch", "--no-engine", "--host", "127.0.0.1", "--port", "0", "--data-dir", dataDir],
      {
        cwd: cwdOverride,
        env: buildIsolatedEnv(dataDir),
        stdio: ["pipe", "pipe", "pipe"],
        windowsHide: true,
      }
    );

    let stdoutBuf = "";
    let stderrBuf = "";
    let settled = false;

    const timer = setTimeout(() => {
      if (!settled) {
        settled = true;
        proc.kill();
        reject(new Error(`Timed out waiting for soma-desktop listening JSON. stderr=${stderrBuf}`));
      }
    }, 15000);

    proc.stdout.setEncoding("utf8");
    proc.stdout.on("data", (chunk) => {
      stdoutBuf += chunk;
      const lines = stdoutBuf.split(/\r?\n/);
      stdoutBuf = lines.pop() || "";
      for (const line of lines) {
        const trimmed = line.trim();
        if (!trimmed.startsWith("{")) continue;
        try {
          const parsed = JSON.parse(trimmed);
          if (parsed && parsed.listening) {
            if (!settled) {
              settled = true;
              clearTimeout(timer);
              resolve({ proc, baseUrl: parsed.listening, info: parsed });
            }
          }
        } catch {
          // Ignore non-JSON lines.
        }
      }
    });

    proc.stderr.setEncoding("utf8");
    proc.stderr.on("data", (chunk) => {
      stderrBuf += chunk;
    });

    proc.on("error", (err) => {
      if (!settled) {
        settled = true;
        clearTimeout(timer);
        reject(err);
      }
    });

    proc.on("exit", (code, signal) => {
      if (!settled) {
        settled = true;
        clearTimeout(timer);
        reject(
          new Error(
            `soma-desktop exited early (code=${code}, signal=${signal}). stdout=${stdoutBuf} stderr=${stderrBuf}`
          )
        );
      }
    });
  });
}

function stopDesktopServerCleanly(proc) {
  return new Promise((resolve) => {
    if (!proc || proc.exitCode !== null) {
      resolve(proc ? proc.exitCode : 0);
      return;
    }
    const timer = setTimeout(() => {
      proc.kill();
      resolve(-1);
    }, 5000);
    proc.once("exit", (code) => {
      clearTimeout(timer);
      resolve(code);
    });
    try {
      proc.stdin.write("\n");
      proc.stdin.end();
    } catch {
      proc.stdin.end();
    }
  });
}

function jsonResponse(route, data, status = 200) {
  return route.fulfill({
    status,
    contentType: "application/json; charset=utf-8",
    body: JSON.stringify(data),
  });
}

function delay(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function csvEscape(value) {
  const s = String(value ?? "");
  if (/[",\r\n]/.test(s)) return `"${s.replace(/"/g, '""')}"`;
  return s;
}

function parseCsvLine(line) {
  const cells = [];
  let cur = "";
  let inQuotes = false;
  for (let i = 0; i < line.length; i += 1) {
    const ch = line[i];
    if (inQuotes) {
      if (ch === '"' && line[i + 1] === '"') {
        cur += '"';
        i += 1;
      } else if (ch === '"') {
        inQuotes = false;
      } else {
        cur += ch;
      }
    } else if (ch === '"') {
      inQuotes = true;
    } else if (ch === ",") {
      cells.push(cur);
      cur = "";
    } else {
      cur += ch;
    }
  }
  cells.push(cur);
  return cells;
}

function buildLongSessions(count = 25) {
  const now = Date.now();
  const list = [];
  for (let i = 0; i < count; i += 1) {
    const num = String(i + 1).padStart(2, "0");
    list.push({
      session_id: `v2-long-${num}`,
      title: `长中文验证会话 ${num}：工作树定位状态归属与三档动态复核记录`,
      model_id: "axon-default",
      provider_id: "axon-local",
      permission_mode: "safe_auto",
      view_mode: "studio",
      workspace_root: "D:/Demo/Synoe",
      updated_at_ms: now - i * 60_000,
      created_at_ms: now - (count - i) * 120_000,
      record_count: 2,
    });
  }
  return list;
}

function buildWorktreeFixture(count) {
  if (count === 0) return [];
  if (count === 1) {
    return [
      {
        path: "D:/Demo/Synoe",
        head: "9acb10ddc1a2",
        branch: "main",
        is_main: true,
      },
    ];
  }
  const items = [
    {
      path: "D:/Demo/CaseZero",
      head: "000000000001",
      branch: "main",
      is_main: true,
    },
  ];
  for (let i = 1; i < count - 2; i += 1) {
    const tag = String(i).padStart(3, "0");
    items.push({
      path: `D:/Demo/Worktrees/test-${tag}`,
      head: `abcdef${String(i).padStart(6, "0")}`,
      branch: i % 11 === 0 ? "" : i % 3 === 0 ? `swarm/task-${tag}` : `feature/item-${tag}`,
      is_main: false,
    });
  }
  items.push({
    path: "D:/Demo/Synoe-2",
    head: "222222222222",
    branch: "feature/synoe-sibling",
    is_main: false,
  });
  items.push({
    path: "D:/Demo/Synoe",
    head: "9acb10ddc1a2",
    branch: "swarm/synoe-v2",
    is_main: false,
  });
  return items;
}

function buildProfileSnapshot(tier) {
  const slots =
    tier === "full"
      ? { global: 8, writer: 3 }
      : tier === "balanced"
        ? { global: 4, writer: 2 }
        : { global: 2, writer: 1 };
  return {
    profile: tier,
    configuredSlots: slots,
    runnableConcurrency: slots,
  };
}

function build32Records(sessionId) {
  const records = [];
  for (let i = 1; i <= 32; i += 1) {
    const role = i % 2 === 1 ? "user" : "assistant";
    records.push({
      seq: i,
      session_id: sessionId,
      kind: role === "user" ? "user_message" : "assistant_message",
      role,
      text: `第 ${String(i).padStart(2, "0")} 段连续阅读验证正文：确保在切换工作区与算力页面后回到对话时仍停留在当前可见消息与相对偏移位置，不会误跳到底部或其他卡片。\n补充校验段落 #${i}。`,
      timestamp_ms: 1700000000000 + i * 1000,
    });
  }
  return records;
}

async function collectServedAssets(page, baseUrl, binPath) {
  const paths = [
    "/",
    "/styles.css",
    "/favicon.svg",
    "/favicon.ico",
    "/icon-128.png",
    "/icon-256.png",
    "/synoe_brand_motion.js",
    "/panel_dispatch.js",
    "/pool_v022_panel.js",
    "/companion_workspace.js",
    "/panel_sysmetrics.js",
    "/composer_ux.js",
    "/render_chat.js",
    "/events.js",
    "/app.js",
    "/panels.js",
    "/dom.js",
    "/session_controller.js",
    "/companion_sidebar.js",
  ];
  const entries = {};
  for (const assetPath of paths) {
    const res = await page.request.get(`${baseUrl}${assetPath}`);
    const status = res.status();
    const buf = status === 200 ? await res.body() : Buffer.alloc(0);
    entries[assetPath] = {
      status,
      bytes: buf.length,
      sha256: status === 200 ? sha256Hex(buf) : null,
      contentType: res.headers()["content-type"] || null,
    };
  }
  const binBuf = fs.readFileSync(binPath);
  let gitSha = "unknown";
  const revRes = spawnSync("git", ["-C", REPO_ROOT, "rev-parse", "HEAD"], {
    encoding: "utf8",
    windowsHide: true,
  });
  if (revRes.status === 0 && revRes.stdout) {
    gitSha = revRes.stdout.trim();
  }
  return {
    binaryPath: binPath,
    binarySha256: sha256Hex(binBuf),
    gitSha,
    generatedAt: new Date().toISOString(),
    servedAssets: entries,
  };
}

function createMockController() {
  return {
    engineOverview: {
      available: true,
      label: "Axon Pool · 2 空闲",
      status: {
        ok: true,
        mode: "daemon",
        pid: 47710,
        writerEnabled: true,
        freeReadonlyIdle: 2,
        freeWriterIdle: 1,
        runningJobs: 1,
        queuedJobs: 0,
      },
      jobs: { active: [{ jobId: "job-pool-1", status: "running", taskKind: "readonly" }], recent: [] },
      missions: [],
      swarm: {
        needs_human_count: 0,
        stopped_count: 0,
        workers: [
          { job_id: "worker-unattr-1", role: "readonly", state: "running", slot_id: "slot-a" },
        ],
      },
    },
    healthySlots: {
      online: true,
      standalone_mode: false,
      writer: { healthy_slots: [{ slot_id: "w-1", profile: { p95_ms: 120 } }], exclusions: [] },
      readonly: { healthy_slots: [{ slot_id: "r-1", profile: { p95_ms: 80 } }], exclusions: [] },
      local_coprocessor_enabled: false,
    },
    raceReport: null,
    workspaceGitInfo: {
      workspace_root: "D:/Demo/Synoe",
      is_git: true,
      branch: "swarm/synoe-v2",
      head_sha: "9acb10ddc1a2",
      changed_count: 0,
      staged_count: 0,
      worktrees: buildWorktreeFixture(213),
    },
    sysmetricsMode: "ok",
    sysmetricsPayload: {
      cpu_percent: 24,
      cpu_cores: 16,
      memory_percent: 48,
      memory_used_mb: 16384,
      memory_total_mb: 32768,
      disk_label: "D:",
      disk_free_gb: 210.5,
      disk_total_gb: 512.0,
      disk_used_percent: 58.9,
      gpu: { util_percent: 12, mem_used_mb: 2048, mem_total_mb: 12288, temp_c: 46, name: "Mock GPU" },
    },
    usageSummary: {
      calls: 0,
      failed: 0,
      totalTokens: 0,
      cacheHitRatePct: 0,
      avgLatencyMs: 0,
    },
    usageCallsPayload: {
      breakdown: {
        total_calls: 0,
        real_billed_calls: 0,
        total_input_tokens: 0,
        total_cached_input_tokens: 0,
        total_output_tokens: 0,
        total_reasoning_tokens: 0,
        overall_cache_hit_rate_pct: null,
        real_cache_hit_rate_pct: null,
        by_model: [],
        by_purpose: [],
      },
      calls: [],
    },
    failureLineage: {
      jsonlPath: "mock/failure-lineage.jsonl",
      exists: true,
      recordCount: 0,
      redactionNote: "脱敏回灌已启用（模拟回执）。",
    },
    profileHandler: async (_reqBody) => ({
      status: 200,
      body: buildProfileSnapshot(_reqBody && _reqBody.profile ? _reqBody.profile : "balanced"),
    }),
    profileGetHandler: async () => ({
      status: 200,
      body: buildProfileSnapshot("balanced"),
    }),
    permissionRules: {
      allow_tools: ["read_file"],
      deny_tools: ["run_command"],
      allow_command_prefixes: ["git status"],
      deny_command_prefixes: ["rm -rf"],
      allow_write_globs: ["src/**"],
      deny_write_globs: [".env*"],
    },
    extensions: {
      contract_version: 1,
      active_theme_tokens: {},
      active_routing_hints: [],
      extensions: [
        {
          id: "sample-ext",
          name: "示例技能包",
          version: "1.0.0",
          health: "active",
          enabled: true,
          required_capabilities: ["skills.v1"],
        },
      ],
    },
    memoryCandidates: [],
    memoryRecallMode: "empty",
    workspaceDiff: { is_git: true, files: [], changed_files: [], diff: "" },
    sessions: [
      {
        session_id: "default",
        title: "默认验证会话",
        model_id: "axon-default",
        provider_id: "axon-local",
        permission_mode: "safe_auto",
        view_mode: "studio",
        workspace_root: "D:/Demo/Synoe",
        updated_at_ms: Date.now(),
        record_count: 2,
      },
      {
        session_id: "session-a",
        title: "会话 A（执行中）",
        model_id: "axon-default",
        provider_id: "axon-local",
        permission_mode: "safe_auto",
        view_mode: "studio",
        workspace_root: "D:/Demo/Synoe",
        updated_at_ms: Date.now() - 1000,
        record_count: 2,
      },
      {
        session_id: "session-b",
        title: "会话 B（空闲）",
        model_id: "axon-default",
        provider_id: "axon-local",
        permission_mode: "safe_auto",
        view_mode: "studio",
        workspace_root: "D:/Demo/Synoe",
        updated_at_ms: Date.now() - 2000,
        record_count: 2,
      },
    ],
    recordsBySession: new Map(),
    interceptedMutations: [],
    estopRequests: [],
    workspaceSwitches: [],
    permissionSaves: [],
    extensionDeletes: [],
    profilePostCount: 0,
  };
}

async function installInterceptors(page, mock) {
  await page.route("**/*", async (route) => {
    const req = route.request();
    const method = req.method().toUpperCase();
    const url = new URL(req.url());
    const pathname = url.pathname;

    // Never allow non-loopback external requests.
    if (!["127.0.0.1", "localhost", "[::1]"].includes(url.hostname)) {
      return route.abort("blockedbyclient");
    }

    const isMutation = !["GET", "HEAD", "OPTIONS"].includes(method);
    if (isMutation) {
      let body = null;
      const raw = req.postData();
      if (raw) {
        try {
          body = JSON.parse(raw);
        } catch {
          body = { raw };
        }
      }
      mock.interceptedMutations.push({ method, pathname, body, at: Date.now() });

      if (pathname === "/desktop/v022/resource-profile") {
        mock.profilePostCount += 1;
        const result = await mock.profileHandler(body, mock.profilePostCount);
        if (result && result.abort) return route.abort("timedout");
        return jsonResponse(route, result.body, result.status || 200);
      }
      if (pathname === "/desktop/v022/emergency-stop") {
        mock.estopRequests.push({ body, at: Date.now() });
        return jsonResponse(route, { ok: true, intercepted: true, received: body });
      }
      if (pathname === "/v1/workspace") {
        mock.workspaceSwitches.push({ body, at: Date.now() });
        if (body && body.workspace_root) {
          mock.workspaceGitInfo.workspace_root = body.workspace_root;
        }
        return jsonResponse(route, { ok: true, workspace_root: mock.workspaceGitInfo.workspace_root });
      }
      if (pathname === "/v1/permissions/rules") {
        mock.permissionSaves.push({ body, at: Date.now() });
        mock.permissionRules = { ...mock.permissionRules, ...(body || {}) };
        return jsonResponse(route, { ok: true, rules: mock.permissionRules });
      }
      if (pathname.startsWith("/v1/extensions/") && method === "DELETE") {
        mock.extensionDeletes.push({ pathname, at: Date.now() });
        return jsonResponse(route, { ok: true, deleted: true });
      }
      if (pathname === "/v1/memory/recall") {
        if (mock.memoryRecallMode === "error") {
          return jsonResponse(route, { error: "mock recall failure" }, 500);
        }
        if (mock.memoryRecallMode === "loaded") {
          return jsonResponse(route, {
            hits: [
              {
                entry: {
                  id: "mem-1",
                  topic: "长记忆条目",
                  scope: "project",
                  trust_tier: "user",
                  content: "这是一段用于验证全宽展开阅读的较长记忆正文。".repeat(12),
                },
              },
            ],
          });
        }
        return jsonResponse(route, { hits: [] });
      }
      if (pathname === "/v1/sessions" && method === "POST") {
        const sid = (body && body.session_id) || `mock-session-${Date.now()}`;
        let existing = mock.sessions.find((s) => s && s.session_id === sid);
        if (!existing) {
          existing = {
            session_id: sid,
            title: (body && body.title) || sid,
            model_id: (body && body.model_id) || "axon-default",
            provider_id: (body && body.provider_id) || "axon-local",
            permission_mode: "safe_auto",
            view_mode: "studio",
            workspace_root: mock.workspaceGitInfo.workspace_root || "D:/Demo/Synoe",
            updated_at_ms: Date.now(),
            record_count: 0,
          };
          mock.sessions.unshift(existing);
        }
        return jsonResponse(route, {
          ok: true,
          session_id: sid,
          summary: { ...existing, mode: "cold_start", attached_clients: [], confirmed_watermark: null },
        });
      }
      const attachMatch = pathname.match(/^\/v1\/sessions\/([^/]+)\/(?:clients\/)?attach$/);
      if (attachMatch && method === "POST") {
        const sid = decodeURIComponent(attachMatch[1]);
        const found = mock.sessions.find((s) => s && s.session_id === sid) || {
          session_id: sid,
          title: sid,
          model_id: "axon-default",
          provider_id: "axon-local",
          permission_mode: "safe_auto",
          view_mode: "studio",
          workspace_root: mock.workspaceGitInfo.workspace_root || "D:/Demo/Synoe",
          updated_at_ms: Date.now(),
          record_count: 0,
        };
        if (body && body.switch_view_mode && body.surface) {
          found.view_mode = body.surface;
        }
        return jsonResponse(route, {
          summary: {
            ...found,
            mode: found.mode || "cold_start",
            confirmed_watermark: null,
            attached_clients: [],
          },
          real_billed_receipts: 0,
          simulated_receipts: 0,
          pending_approvals: [],
          records: mock.recordsBySession.get(sid) || [],
        });
      }
      const viewModeMatch = pathname.match(/^\/v1\/sessions\/([^/]+)\/view-mode$/);
      if (viewModeMatch && method === "POST") {
        const sid = decodeURIComponent(viewModeMatch[1]);
        const targetMode = (body && body.view_mode) || "studio";
        const found = mock.sessions.find((s) => s && s.session_id === sid);
        if (found) found.view_mode = targetMode;
        return jsonResponse(route, {
          ...(found || { session_id: sid, title: sid, model_id: "axon-default", provider_id: "axon-local" }),
          view_mode: targetMode,
        });
      }
      if (pathname === "/v1/gateway/test" || pathname === "/desktop/gateway/test") {
        return jsonResponse(route, { ok: true, latency_ms: 42, simulated: true });
      }
      if (pathname === "/desktop/ui-prefs") {
        return jsonResponse(route, { ok: true });
      }
      // Safe generic mock for all other mutating endpoints (never touches real backend).
      return jsonResponse(route, { ok: true, intercepted: true, pathname, method });
    }

    // Intercepted GET endpoints with deterministic fixtures.
    if (pathname === "/desktop/engine-overview") {
      return jsonResponse(route, mock.engineOverview);
    }
    if (pathname === "/v1/engine/healthy-slots") {
      return jsonResponse(route, mock.healthySlots);
    }
    if (pathname === "/desktop/v022/usage-summary") {
      return jsonResponse(route, mock.usageSummary);
    }
    if (pathname === "/desktop/v022/resource-profile") {
      const result = await mock.profileGetHandler();
      return jsonResponse(route, result.body, result.status || 200);
    }
    if (pathname === "/desktop/v022/failure-lineage") {
      return jsonResponse(route, mock.failureLineage);
    }
    if (pathname === "/desktop/workspace-git-info") {
      return jsonResponse(route, mock.workspaceGitInfo);
    }
    if (pathname === "/v1/tools") {
      return jsonResponse(route, { workspace_root: mock.workspaceGitInfo.workspace_root, tools: [] });
    }
    if (pathname === "/desktop/system-metrics") {
      if (mock.sysmetricsMode === "503") {
        return jsonResponse(route, { error: "Service Unavailable" }, 503);
      }
      if (mock.sysmetricsMode === "no_gpu") {
        return jsonResponse(route, { ...mock.sysmetricsPayload, gpu: null, gpu_reason: "未检测到 GPU" });
      }
      if (mock.sysmetricsMode === "partial") {
        return jsonResponse(route, { ...mock.sysmetricsPayload, memory_percent: null, memory_used_mb: null });
      }
      return jsonResponse(route, mock.sysmetricsPayload);
    }
    if (pathname === "/v1/permissions/rules") {
      return jsonResponse(route, { rules: mock.permissionRules, ...mock.permissionRules });
    }
    if (pathname === "/v1/extensions") {
      return jsonResponse(route, mock.extensions);
    }
    if (pathname === "/v1/memory/candidates") {
      return jsonResponse(route, { candidates: mock.memoryCandidates });
    }
    if (pathname === "/v1/workspace/diff") {
      return jsonResponse(route, mock.workspaceDiff);
    }
    if (pathname === "/v1/schedules") {
      return jsonResponse(route, { schedules: [] });
    }
    if (pathname === "/v1/goals") {
      return jsonResponse(route, { goals: [] });
    }
    if (pathname === "/v1/sessions") {
      return jsonResponse(route, mock.sessions);
    }
    const sessionDetailMatch = pathname.match(/^\/v1\/sessions\/([^/]+)$/);
    if (sessionDetailMatch) {
      const sid = decodeURIComponent(sessionDetailMatch[1]);
      const found = mock.sessions.find((s) => s && s.session_id === sid) || {
        session_id: sid,
        title: sid,
        model_id: "axon-default",
        provider_id: "axon-local",
        permission_mode: "safe_auto",
        view_mode: "studio",
        workspace_root: mock.workspaceGitInfo.workspace_root || "D:/Demo/Synoe",
        updated_at_ms: Date.now(),
        record_count: 0,
      };
      return jsonResponse(route, {
        summary: {
          ...found,
          mode: found.mode || "cold_start",
          confirmed_watermark: null,
          attached_clients: [],
        },
        real_billed_receipts: 0,
        simulated_receipts: 0,
        pending_approvals: [],
        records: mock.recordsBySession.get(sid) || [],
      });
    }
    const recMatch = pathname.match(/^\/v1\/sessions\/([^/]+)\/records$/);
    if (recMatch) {
      const sid = decodeURIComponent(recMatch[1]);
      const records = mock.recordsBySession.get(sid) || [];
      return jsonResponse(route, { session_id: sid, total_records: records.length, records });
    }
    const usageMatch = pathname.match(/^\/v1\/sessions\/([^/]+)\/usage-calls$/);
    if (usageMatch) {
      return jsonResponse(route, mock.usageCallsPayload);
    }
    const raceMatch = pathname.match(/^\/v1\/sessions\/([^/]+)\/race$/);
    if (raceMatch) {
      return jsonResponse(route, mock.raceReport);
    }
    const cpMatch = pathname.match(/^\/v1\/sessions\/([^/]+)\/checkpoints$/);
    if (cpMatch) {
      return jsonResponse(route, { checkpoints: [] });
    }
    const auditMatch = pathname.match(/^\/v1\/sessions\/([^/]+)\/audit$/);
    if (auditMatch) {
      return jsonResponse(route, { ok: true, session_id: decodeURIComponent(auditMatch[1]), sha256: "mock-sha256", summary: {} });
    }
    const eventsMatch = pathname.match(/^\/v1\/sessions\/([^/]+)\/events$/);
    if (eventsMatch) {
      return route.fulfill({
        status: 200,
        contentType: "text/event-stream; charset=utf-8",
        body: ": keepalive\n\n",
      });
    }

    return route.continue();
  });
}

let currentOutDir = "";
let lastActivePage = null;

async function runCheck(results, id, fn) {
  const started = Date.now();
  try {
    const detail = await fn();
    results.push({ id, status: "pass", durationMs: Date.now() - started, detail: detail || "ok" });
    console.log(`[PASS] ${id}`);
  } catch (err) {
    const message = err && err.message ? err.message : String(err);
    const isTimeout = /timeout|Timeout|waiting for|strict mode violation|intercepts pointer events/i.test(message) && !/^Assertion failed:/i.test(message);
    const failureKind = isTimeout ? "click_or_wait_timeout" : "assertion_failure";
    let failScreenshot = null;
    if (currentOutDir && lastActivePage && !lastActivePage.isClosed()) {
      const fname = `fail-${id}.png`;
      try {
        await lastActivePage.screenshot({ path: path.join(currentOutDir, fname), timeout: 4000 });
        failScreenshot = fname;
      } catch {}
    }
    results.push({ id, status: "fail", failureKind, failScreenshot, durationMs: Date.now() - started, error: message });
    console.error(`[FAIL:${failureKind}] ${id}: ${message}`);
  }
}

async function waitPageReady(page, opts = {}) {
  const sid = opts.sessionId || "default";
  const requireGateway = Boolean(opts.requireGateway);
  const timeout = opts.timeout || 12000;
  await page.locator("#studio-input").waitFor({ state: "visible", timeout });
  await page.waitForFunction(
    ({ targetSid, needGw }) => {
      const s = window.SomaUI?.state;
      if (!s || s.activeSessionId !== targetSid || s.switchingSession || !s.sse) return false;
      if (needGw && !s.gateway?.configured) return false;
      const dlg = document.getElementById("gateway-dialog");
      if (dlg && dlg.open) return false;
      return true;
    },
    { targetSid: sid, needGw: requireGateway },
    { timeout }
  );
  await page.evaluate(() => new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r))));
}

async function clickStable(locator, opts = {}) {
  const timeout = opts.timeout || 8000;
  await locator.waitFor({ state: "visible", timeout });
  if (opts.expectEnabled !== false) {
    await locator.evaluate((el) => new Promise((resolve, reject) => {
      const deadline = Date.now() + 5000;
      const tick = () => {
        if (!el.isConnected) return reject(new Error("Element detached before click"));
        if (!el.disabled) return resolve();
        if (Date.now() > deadline) return reject(new Error("Element stayed disabled"));
        setTimeout(tick, 40);
      };
      tick();
    })).catch(() => {});
  }
  await locator.click({ timeout });
}

async function readGatewaySnapshot(page) {
  return page.evaluate(() => {
    const s = window.SomaUI?.state;
    const dlg = document.getElementById("gateway-dialog");
    const sid = s?.activeSessionId || "";
    const pfm = s?.pendingFirstMessage || null;
    return {
      activeSessionId: sid,
      dialogOpen: Boolean(dlg?.open),
      turnRunning: Boolean(s?.turnRunning),
      switchingSession: Boolean(s?.switchingSession),
      gateway: s?.gateway ? { configured: Boolean(s.gateway.configured), has_auth: Boolean(s.gateway.has_auth), provider_id: s.gateway.provider_id || "" } : null,
      pendingFirstMessage: pfm ? { source: pfm.source || "", reason: pfm.reason || "", opSeq: pfm.opSeq ?? null, queueItemId: pfm.queueItemId || null, sessionId: pfm.sessionId || "" } : null,
      queuedCount: (s?.queuedMessages?.get?.(sid) || []).length,
    };
  }).catch(() => ({ error: "snapshot_failed" }));
}

async function waitGatewaySettled(page, timeout = 6000) {
  await page.waitForFunction(() => {
    const s = window.SomaUI?.state;
    const dlg = document.getElementById("gateway-dialog");
    return Boolean(s && !s.turnRunning && !s.switchingSession && (!dlg || !dlg.open));
  }, null, { timeout }).catch(() => {});
  await page.evaluate(() => new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r))));
}

async function waitForObserved(page, opts = {}) {
  const timeoutMs = Number.isFinite(opts.timeoutMs) ? opts.timeoutMs : 6000;
  const observeWindowMs = Number.isFinite(opts.observeWindowMs) ? opts.observeWindowMs : 400;
  const label = opts.label || "observed-condition";
  const predicate = opts.predicate;
  const timeline = Array.isArray(opts.timeline) ? opts.timeline : null;
  const t0 = Number.isFinite(opts.t0) ? opts.t0 : Date.now();
  const mark = (event, extra = {}) => {
    if (timeline) timeline.push({ at: Date.now() - t0, label, event, ...extra });
  };
  const deadline = Date.now() + timeoutMs;
  let matchedAt = null;
  let lastErr = null;
  while (Date.now() <= deadline) {
    try {
      const ok = await predicate();
      if (ok) {
        matchedAt = Date.now() - t0;
        mark("matched");
        break;
      }
    } catch (err) {
      lastErr = err?.message || String(err);
    }
    await delay(50);
  }
  if (matchedAt === null) {
    const snap = page && !page.isClosed() ? await readGatewaySnapshot(page) : { error: "page_closed" };
    mark("timeout", { snapshot: snap, error: lastErr || "predicate_false" });
    if (!opts.skipScreenshot && currentOutDir && page && !page.isClosed()) {
      try {
        await page.screenshot({ path: path.join(currentOutDir, `obs-fail-${label.replace(/[^a-zA-Z0-9_-]/g, "_")}.png`), timeout: 4000 });
      } catch {}
    }
    return { ok: false, failureKind: opts.missingKind || "not_triggered", matchedAt: null, observedWindowMs: 0, snapshot: snap, error: lastErr || `Timed out waiting for ${label}` };
  }
  if (observeWindowMs > 0) {
    await delay(observeWindowMs);
    mark("observe_window_end", { observeWindowMs });
  }
  const snap = page && !page.isClosed() ? await readGatewaySnapshot(page) : null;
  return { ok: true, failureKind: null, matchedAt, observedWindowMs: observeWindowMs, snapshot: snap, error: null };
}

async function selectFirstGatewayProvider(page, opts = {}) {
  const receipts = Array.isArray(opts.receipts) ? opts.receipts : null;
  const timeline = Array.isArray(opts.timeline) ? opts.timeline : null;
  const t0 = Number.isFinite(opts.t0) ? opts.t0 : Date.now();
  const label = opts.label || "gateway-dialog";
  const record = async (event, extra = {}) => {
    const snap = await readGatewaySnapshot(page);
    if (receipts) receipts.push({ label, event, at: Date.now(), snapshot: snap, ...extra });
    if (timeline) timeline.push({ at: Date.now() - t0, label, event, snapshot: snap, ...extra });
  };
  try {
    await page.waitForSelector("#gateway-dialog[open]", { timeout: 8000 });
    await record("opened");
    const item = page.locator(".gw-provider-item").first();
    await item.waitFor({ state: "visible", timeout: 8000 });
    await page.evaluate(() => new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r))));
    await item.click({ timeout: 8000 });
    await record("selected");
  } catch (err) {
    const snap = await readGatewaySnapshot(page);
    if (receipts) receipts.push({ label, event: "timeout", at: Date.now(), snapshot: snap, error: err?.message || String(err) });
    if (timeline) timeline.push({ at: Date.now() - t0, label, event: "timeout", snapshot: snap, error: err?.message || String(err) });
    throw new Error(`${err?.message || err} | gatewaySnapshot(${label})=${JSON.stringify(snap)}`);
  }
}

async function clickIfVisible(locator) {
  if ((await locator.count()) > 0 && (await locator.isVisible().catch(() => false))) {
    await locator.click();
    return true;
  }
  return false;
}

async function setTheme(page, theme) {
  await page.evaluate((target) => {
    document.documentElement.dataset.colorScheme = target;
    document.documentElement.setAttribute("data-effective-theme", target);
    const meta = document.querySelector('meta[name="color-scheme"]');
    if (meta) meta.content = target;
    try {
      localStorage.setItem("color-scheme", target);
    } catch {}
    if (window.SomaUI && typeof window.SomaUI.applyThemePreference === "function") {
      window.SomaUI.applyThemePreference(target);
    }
  }, theme);
  await page.waitForTimeout(80);
}

async function main() {
  const { outDir, csvTemplate, reproMode, targetSha } = parseArgs(process.argv.slice(2));
  currentOutDir = outDir;
  const scriptSha256 = sha256Hex(fs.readFileSync(__filename));
  fs.mkdirSync(outDir, { recursive: true });
  if (reproMode) {
    console.log("[INFO] Running in --repro-mode: all checks execute regardless of earlier failures.");
  }

  const { mod: playwright, source: pwSource } = await loadPlaywright();
  const chromium = playwright.chromium;
  assert(chromium, `Playwright loaded from ${pwSource} does not expose chromium`);

  const binPath = resolveDesktopBinary();
  const tempDataDir = fs.mkdtempSync(path.join(os.tmpdir(), "axon-soma-v2-e2e-"));

  let serverProc = null;
  let browser = null;
  let mainCtx = null;
  let videoCtx = null;

  const results = [];
  let matrixRows = [];
  let b2States = { groups: [], states: {} };
  let compareReport = {};
  let assetsReport = {};

  try {
    const started = await startDesktopServer(binPath, tempDataDir);
    serverProc = started.proc;
    const baseUrl = started.baseUrl;
    console.log(`[INFO] Playwright: ${pwSource}`);
    console.log(`[INFO] soma-desktop: ${binPath} @ ${baseUrl}`);
    console.log(`[INFO] outDir: ${outDir}`);

    browser = await launchChromium(chromium);
    mainCtx = await browser.newContext({ viewport: { width: 1440, height: 920 } });
    const page = await mainCtx.newPage();

    const mock = createMockController();
    await installInterceptors(page, mock);

    // Collect actual served asset hashes before mutating anything.
    assetsReport = await collectServedAssets(page, baseUrl, binPath);
    fs.writeFileSync(path.join(outDir, "assets.json"), JSON.stringify(assetsReport, null, 2));

    // Stub clipboard cleanly so copy assertions work headless.
    await page.addInitScript(() => {
      window.__copiedTexts = [];
      Object.defineProperty(navigator, "clipboard", {
        configurable: true,
        value: {
          writeText: async (text) => {
            window.__copiedTexts.push(String(text));
          },
        },
      });
    });

    await page.goto(`${baseUrl}/`, { waitUntil: "domcontentloaded" });
    await page.locator("#studio-input").waitFor({ state: "visible", timeout: 10000 });
    await page.waitForTimeout(250);

    // -------------------------------------------------------------------------
    // P0-1: Session-scoped truthful execution status (all 5 sequences)
    // -------------------------------------------------------------------------
    await runCheck(results, "P0-1", async () => {
      const uiOk = await page.evaluate(() => Boolean(window.SomaUI));
      assert(uiOk, "window.SomaUI missing");

      // Seq 1: Pool has 1 running job -> valid overview with runningJobs=0, swarm=null clears stale state.
      mock.engineOverview = {
        available: true,
        label: "Axon Pool · 1 运行",
        status: { ok: true, mode: "daemon", pid: 47710, writerEnabled: true, freeReadonlyIdle: 1, freeWriterIdle: 1, runningJobs: 1, queuedJobs: 0 },
        jobs: { active: [{ jobId: "j1", status: "running", taskKind: "readonly" }], recent: [] },
        missions: [],
        swarm: { needs_human_count: 0, stopped_count: 0, workers: [{ job_id: "w1", role: "readonly", state: "running" }] },
      };
      await page.evaluate(() => window.SomaUI.refreshEngine());
      await page.waitForTimeout(80);

      mock.engineOverview = {
        available: true,
        label: "Axon Pool · 空闲",
        status: { ok: true, mode: "daemon", pid: 47710, writerEnabled: true, freeReadonlyIdle: 2, freeWriterIdle: 1, runningJobs: 0, queuedJobs: 0 },
        jobs: { active: [], recent: [] },
        missions: [],
        swarm: null,
      };
      await page.evaluate(() => window.SomaUI.refreshEngine());
      await page.waitForTimeout(100);
      const seq1 = await page.evaluate(() => ({
        kvActive: document.getElementById("swarm-kv-active")?.textContent?.trim() || "",
        summaryText: document.getElementById("chat-task-summary-bar")?.textContent?.trim() || "",
        summaryHidden: document.getElementById("chat-task-summary-bar")?.classList.contains("is-hidden") ?? true,
      }));
      assert(seq1.kvActive === "0" || seq1.kvActive === "暂无", `Seq1 stale active count: ${seq1.kvActive}`);
      assert(!seq1.summaryText.includes("协作") || !seq1.summaryText.includes("1 运行"), `Seq1 stale chat summary: ${seq1.summaryText}`);
      await page.screenshot({ path: path.join(outDir, "p0-1-stale-cleared.png") });

      // Seq 4: Unattributed pool-wide worker does NOT light up current session.
      mock.engineOverview.swarm = {
        needs_human_count: 0,
        stopped_count: 0,
        workers: [{ job_id: "w-unattr", role: "readonly", state: "running" }],
      };
      await page.evaluate(() => window.SomaUI.refreshEngine());
      await page.waitForTimeout(80);
      const seq4Text = await page.evaluate(() => document.getElementById("chat-task-summary-bar")?.textContent?.trim() || "");
      assert(!seq4Text.includes("1 运行"), `Seq4 unattributed worker lit up session bar: ${seq4Text}`);

      // Seq 2: A running -> switch to idle B -> late A result -> B unaffected -> switch back to A.
      const seq2 = await page.evaluate(async () => {
        const UI = window.SomaUI;
        UI.state.activeSessionId = "session-a";
        UI.state.turnRunning = true;
        if (typeof UI.updateChatTaskSummaryBar === "function") UI.updateChatTaskSummaryBar();
        const aRunning = Boolean(UI.state.turnRunning);
        if (typeof UI.setActiveSession === "function") {
          await UI.setActiveSession("session-b");
        } else {
          UI.state.activeSessionId = "session-b";
          UI.state.turnRunning = false;
          if (typeof UI.updateChatTaskSummaryBar === "function") UI.updateChatTaskSummaryBar();
        }
        const bText = document.getElementById("chat-task-summary-bar")?.textContent?.trim() || "";
        const bRunning = Boolean(UI.state.turnRunning);
        return { aRunning, bRunning, bText };
      });
      assert(!seq2.bRunning, "Seq2 Session B should not inherit running state from A");
      assert(!seq2.bText.includes("回合执行中"), `Seq2 Session B leaked A running chip: ${seq2.bText}`);

      // Seq 3: Brand motion waiting_approval stops animation, resume keeps 1 loop, complete stops.
      const seq3 = await page.evaluate(() => {
        const UI = window.SomaUI;
        if (typeof UI.syncBrandMotion !== "function" || !UI.BrandMotion) {
          throw new Error("UI.syncBrandMotion / UI.BrandMotion missing");
        }
        UI.syncBrandMotion({ tier: "balanced", executing: true, phase: "running", poolConnected: true });
        const sRun = UI.BrandMotion.getState();
        UI.syncBrandMotion({ tier: "balanced", executing: false, phase: "waiting_approval", poolConnected: true });
        const sWait = UI.BrandMotion.getState();
        UI.syncBrandMotion({ tier: "balanced", executing: true, phase: "running", poolConnected: true });
        const sResume = UI.BrandMotion.getState();
        UI.syncBrandMotion({ tier: "balanced", executing: false, phase: "completed", poolConnected: true });
        const sDone = UI.BrandMotion.getState();
        return { sRun, sWait, sResume, sDone };
      });
      assert(seq3.sWait.executing === false && seq3.sWait.rafRunning === false, `Seq3 waiting_approval must stop rAF: ${JSON.stringify(seq3.sWait)}`);
      assert(seq3.sResume.activeLoopCount === 1, `Seq3 resume must hold single loop: ${JSON.stringify(seq3.sResume)}`);
      assert(seq3.sDone.rafRunning === false, `Seq3 completed must stop rAF: ${JSON.stringify(seq3.sDone)}`);

      // Seq 5: Unknown/offline tier + active local turn -> Berry Red + separate status texts.
      const seq5 = await page.evaluate(() => {
        const UI = window.SomaUI;
        UI.syncBrandMotion({
          tier: null,
          executing: true,
          phase: "running",
          poolConnected: false,
          tierStatusText: "档位未知",
          localStatusText: "本地回合执行中",
        });
        const badge = document.getElementById("synoe-session-brand-badge");
        return {
          state: UI.BrandMotion.getState(),
          badgeText: badge ? badge.textContent || "" : "",
          badgeHtml: badge ? badge.outerHTML.toLowerCase() : "",
        };
      });
      assert(seq5.state.tier === null && seq5.state.poolConnected === false, "Seq5 offline state mismatch");
      assert(seq5.badgeText.includes("档位未知") || seq5.badgeText.includes("未连接"), `Seq5 missing tier status text: ${seq5.badgeText}`);
      assert(seq5.badgeText.includes("本地回合执行中"), `Seq5 missing local status text: ${seq5.badgeText}`);
      return { seq1, seq2, seq3, seq5: seq5.state };
    });

    // -------------------------------------------------------------------------
    // P0-2: Worktree identity & action target consistency
    // -------------------------------------------------------------------------
    await runCheck(results, "P0-2", async () => {
      await page.locator("#nav-tools").click();
      await page.waitForSelector("#pane-tools.is-active", { timeout: 5000 });

      // Test resolveCurrentWorktreeIndex directly for 0, 1, 213, nested, sibling, unknown.
      const unitCheck = await page.evaluate(() => {
        const fn = window.SomaUI?.resolveCurrentWorktreeIndex;
        if (typeof fn !== "function") throw new Error("UI.resolveCurrentWorktreeIndex missing");
        const wts = [
          { path: "D:/Demo/CaseZero", is_main: true, branch: "main", head: "001" },
          { path: "D:/Demo/Synoe-2", is_main: false, branch: "feat/s2", head: "002" },
          { path: "D:/Demo/Synoe", is_main: false, branch: "swarm/v2", head: "003" },
        ];
        return {
          zero: fn([], "D:/Demo/Synoe"),
          one: fn([{ path: "D:/Demo/Synoe", is_main: true }], "D:/Demo/Synoe"),
          nested: fn(wts, "D:/Demo/Synoe/subfolder"),
          sibling: fn(wts, "D:/Demo/Synoe-2"),
          unknown: fn(wts, "E:/Unrelated/Repo"),
        };
      });
      assert(unitCheck.zero === -1, `0 worktrees expected -1, got ${unitCheck.zero}`);
      assert(unitCheck.one === 0, `1 worktree expected 0, got ${unitCheck.one}`);
      assert(unitCheck.nested === 2, `nested D:/Demo/Synoe/subfolder must match idx 2 (NOT case-0 main), got ${unitCheck.nested}`);
      assert(unitCheck.sibling === 1, `sibling D:/Demo/Synoe-2 must match idx 1, got ${unitCheck.sibling}`);
      assert(unitCheck.unknown === -1, `unknown root must return -1 (NOT main), got ${unitCheck.unknown}`);

      // Test 213 worktrees UI with nested root.
      mock.workspaceGitInfo = {
        workspace_root: "D:/Demo/Synoe/subfolder",
        is_git: true,
        branch: "swarm/synoe-v2",
        head_sha: "9acb10ddc1a2",
        changed_count: 0,
        staged_count: 0,
        worktrees: buildWorktreeFixture(213),
      };
      await page.evaluate(() => window.SomaUI.refreshWorkspaceOverview());
      await page.waitForTimeout(120);
      const currentRowText = await page.locator("#ws-worktrees-list .ws-worktree-row.is-current").first().textContent();
      assert(currentRowText && currentRowText.includes("Synoe"), `Expected Synoe row as current, got: ${currentRowText}`);
      assert(!currentRowText.includes("CaseZero"), `Main case-0 must NOT be marked current: ${currentRowText}`);
      await page.screenshot({ path: path.join(outDir, "p0-2-nested-worktree.png") });

      // Unknown root in UI shows cannot-determine hint and marks 0 rows current.
      mock.workspaceGitInfo.workspace_root = "Z:/Unknown/Path";
      await page.evaluate(() => window.SomaUI.refreshWorkspaceOverview());
      await page.waitForTimeout(120);
      const unknownHint = await page.locator("#ws-worktrees-list").textContent();
      const unknownCurrentCount = await page.locator("#ws-worktrees-list .ws-worktree-row.is-current").count();
      assert(unknownCurrentCount === 0, `Unknown root must mark 0 rows current, got ${unknownCurrentCount}`);
      assert(unknownHint && unknownHint.includes("无法确定"), `Unknown root missing hint: ${unknownHint}`);

      // Search test-206 -> exactly 1 row -> assert copy, switch, fill-apply exact raw path.
      await page.locator("#ws-worktrees-search").fill("test-206");
      await page.waitForTimeout(100);
      const rows = page.locator("#ws-worktrees-list .ws-worktree-row");
      assert((await rows.count()) === 1, `Search test-206 expected 1 row, got ${await rows.count()}`);
      const expectedPath = "D:/Demo/Worktrees/test-206";
      await rows.first().getByRole("button", { name: "复制路径" }).click();
      await rows.first().getByRole("button", { name: "填入合入" }).click();
      await rows.first().getByRole("button", { name: "切换目录" }).click();
      await page.waitForTimeout(80);
      const copied = await page.evaluate(() => window.__copiedTexts.slice());
      const fillVal = await page.locator("#apply-wt-path").inputValue();
      assert(copied.includes(expectedPath), `Copied paths missing exact target: ${JSON.stringify(copied)}`);
      assert(fillVal === expectedPath, `Fill-apply input mismatch: ${fillVal}`);
      assert(
        mock.workspaceSwitches.some((s) => s.body && s.body.workspace_root === expectedPath),
        `Switch intercept missing exact target: ${JSON.stringify(mock.workspaceSwitches)}`
      );
      await page.locator("#ws-worktrees-search").fill("");
      return unitCheck;
    });

    // -------------------------------------------------------------------------
    // P0-3: Unified resource profile confirmation & clear E-Stop scope
    // -------------------------------------------------------------------------
    await runCheck(results, "P0-3", async () => {
      mock.engineOverview = {
        available: true,
        label: "Axon Pool · 在线",
        status: { ok: true, mode: "daemon", pid: 47710, writerEnabled: true, freeReadonlyIdle: 2, freeWriterIdle: 1, runningJobs: 0, queuedJobs: 0 },
        jobs: { active: [], recent: [] },
        missions: [],
        swarm: null,
      };
      await page.locator("#nav-dispatch").click();
      await page.waitForSelector("#pane-dispatch.is-active", { timeout: 5000 });
      await page.evaluate(() => window.SomaUI.refreshEngine());
      await page.waitForTimeout(150);

      // Out-of-order: balanced delayed 650ms, immediate full wins, zero stale toast!
      const toasts = [];
      const observerPromise = page.evaluate(() => {
        window.__toastLog = [];
        const t = document.getElementById("studio-toast");
        if (!t) return;
        const obs = new MutationObserver(() => {
          const txt = (t.textContent || "").trim();
          if (txt) window.__toastLog.push(txt);
        });
        obs.observe(t, { childList: true, characterData: true, subtree: true });
      });
      await observerPromise;

      let p03ServerProfile = "balanced";
      mock.profileGetHandler = async () => ({ status: 200, body: buildProfileSnapshot(p03ServerProfile) });
      mock.profileHandler = async (body) => {
        if (body && body.profile === "balanced") {
          await delay(650);
          return { status: 200, body: buildProfileSnapshot("balanced") };
        }
        p03ServerProfile = body && body.profile ? body.profile : "full";
        return { status: 200, body: buildProfileSnapshot(p03ServerProfile) };
      };

      await page.locator('[data-v022-profile="balanced"]').click();
      await page.waitForTimeout(40);
      await page.locator('[data-v022-profile="full"]').click();
      await page.waitForTimeout(900);

      const toastLog = await page.evaluate(() => window.__toastLog || []);
      const finalBadge = (await page.locator("#v022-profile-current").textContent())?.trim() || "";
      assert(finalBadge.includes("极限全速"), `Expected final profile badge 极限全速, got ${finalBadge}`);
      assert(!toastLog.some((t) => t.includes("均衡")), `Stale balanced toast appeared: ${JSON.stringify(toastLog)}`);

      // 409 conflict & timeout must not leave fake active state.
      mock.profileHandler = async () => ({ status: 409, body: { error: "conflict" } });
      await page.locator('[data-v022-profile="light"]').click();
      await page.waitForTimeout(150);
      mock.profileHandler = async () => ({ abort: true });
      await page.locator('[data-v022-profile="balanced"]').click();
      await page.waitForTimeout(150);
      mock.profileHandler = async (b) => ({ status: 200, body: buildProfileSnapshot(b.profile) });
      await page.locator('[data-v022-profile="full"]').click();
      await page.waitForTimeout(150);

      // E-Stop button danger classes + scope note + cancel clears input + confirm sends exact 1 request.
      const estopClasses = await page.evaluate(() => {
        const arm = document.getElementById("btn-v022-estop-arm");
        const confirm = document.getElementById("btn-v022-estop-confirm");
        return {
          armHasDanger: Boolean(arm?.classList.contains("btn-danger-estop")),
          armHasPrimary: Boolean(arm?.classList.contains("btn-primary")),
          confirmHasDanger: Boolean(confirm?.classList.contains("btn-danger-estop")),
          confirmHasPrimary: Boolean(confirm?.classList.contains("btn-primary")),
        };
      });
      assert(estopClasses.armHasDanger && !estopClasses.armHasPrimary, `E-Stop arm classes invalid: ${JSON.stringify(estopClasses)}`);
      assert(estopClasses.confirmHasDanger && !estopClasses.confirmHasPrimary, `E-Stop confirm classes invalid: ${JSON.stringify(estopClasses)}`);

      mock.estopRequests = [];
      await page.locator("#btn-v022-estop-arm").click();
      await page.locator("#v022-estop-run-id").fill("demo-77");
      const scope77 = (await page.locator("#v022-estop-scope-note").textContent()) || "";
      assert(scope77.includes("demo-77"), `Scope note must show demo-77, got ${scope77}`);
      await page.locator("#btn-v022-estop-cancel").click();
      assert(mock.estopRequests.length === 0, "Cancel must send 0 E-Stop requests");

      await page.locator("#btn-v022-estop-arm").click();
      const reopenedVal = await page.locator("#v022-estop-run-id").inputValue();
      assert(reopenedVal === "", `Cancelled target must be cleared on reopen, got ${reopenedVal}`);
      await page.locator("#v022-estop-run-id").fill("demo-99");
      await page.locator("#btn-v022-estop-confirm").click();
      await page.waitForTimeout(120);
      assert(mock.estopRequests.length === 1, `Expected exact 1 E-Stop request, got ${mock.estopRequests.length}`);
      const estopPayload = mock.estopRequests[0].body;
      assert(estopPayload && estopPayload.confirmed === true && estopPayload.runId === "demo-99", `Unexpected E-Stop payload: ${JSON.stringify(estopPayload)}`);

      return { finalBadge, toastCount: toasts.length + toastLog.length, estopPayload };
    });

    // -------------------------------------------------------------------------
    // P0-4: B2 Shallow 12 groups (2 themes × 3 tiers × 2 sizes) + motion deltas
    // -------------------------------------------------------------------------
    await runCheck(results, "P0-4", async () => {
      await page.locator("#nav-chat").click();
      await page.waitForTimeout(150);

      const themes = ["dark", "light"];
      const tiers = ["light", "balanced", "full"];
      const sizes = [
        { mode: "normal", expectedPx: 28 },
        { mode: "small", expectedPx: 20 },
      ];
      for (const theme of themes) {
        await setTheme(page, theme);
        for (const tier of tiers) {
          for (const size of sizes) {
            const groupKey = `${theme}-${tier}-${size.mode}`;
            await page.evaluate(({ t, s }) => {
              const UI = window.SomaUI;
              UI.BrandMotion.setReducedMotion(false);
              UI.BrandMotion.setSizeMode(s);
              UI.syncBrandMotion({ tier: t, executing: true, phase: "running", poolConnected: true });
            }, { t: tier, s: size.mode });

            const snap1 = await page.evaluate(() => {
              const badge = document.getElementById("synoe-session-brand-badge");
              const svg = badge ? badge.querySelector("svg") : null;
              const rect = svg ? svg.getBoundingClientRect() : { width: 0, height: 0 };
              return {
                state: window.SomaUI.BrandMotion.getState(),
                width: rect.width,
                height: rect.height,
                attrs: svg ? Array.from(svg.querySelectorAll("*")).map((n) => `${n.getAttribute("transform")}|${n.getAttribute("r")}|${n.getAttribute("opacity")}|${n.getAttribute("d")}`).join(";") : "",
              };
            });
            await page.waitForTimeout(420);
            const snap2 = await page.evaluate(() => {
              const badge = document.getElementById("synoe-session-brand-badge");
              const svg = badge ? badge.querySelector("svg") : null;
              return {
                state: window.SomaUI.BrandMotion.getState(),
                attrs: svg ? Array.from(svg.querySelectorAll("*")).map((n) => `${n.getAttribute("transform")}|${n.getAttribute("r")}|${n.getAttribute("opacity")}|${n.getAttribute("d")}`).join(";") : "",
              };
            });

            const shotName = `b2-${groupKey}.png`;
            const badgeLoc = page.locator("#synoe-session-brand-badge");
            if ((await badgeLoc.count()) > 0 && (await badgeLoc.isVisible())) {
              await badgeLoc.screenshot({ path: path.join(outDir, shotName) });
            } else {
              await page.screenshot({ path: path.join(outDir, shotName) });
            }

            const moved = snap1.attrs !== snap2.attrs;
            b2States.groups.push({
              group: groupKey,
              theme,
              tier,
              sizeMode: size.mode,
              expectedPx: size.expectedPx,
              actualWidth: snap1.width,
              actualHeight: snap1.height,
              activeLoopCount: snap1.state.activeLoopCount,
              rafRunning: snap1.state.rafRunning,
              motionDeltaObserved: moved,
              screenshot: shotName,
            });
            assert(Math.abs(snap1.width - size.expectedPx) <= 2, `${groupKey} icon width ${snap1.width} != ${size.expectedPx}`);
            assert(snap1.state.activeLoopCount === 1 && snap1.state.rafRunning === true, `${groupKey} expected single active rAF loop: ${JSON.stringify(snap1.state)}`);
            assert(moved, `${groupKey} did not show SVG animation delta over 420ms`);
          }
        }
      }

      // Non-running states + manual reduced-motion toggle.
      const stateChecks = await page.evaluate(() => {
        const UI = window.SomaUI;
        const out = {};
        for (const ph of ["idle", "waiting_approval", "paused", "completed", "failed", "cancelled"]) {
          UI.syncBrandMotion({ tier: "full", executing: false, phase: ph, poolConnected: true });
          out[ph] = UI.BrandMotion.getState();
        }
        UI.BrandMotion.setReducedMotion(true);
        UI.syncBrandMotion({ tier: "full", executing: true, phase: "running", poolConnected: true });
        out.reducedMotion = UI.BrandMotion.getState();
        UI.BrandMotion.setReducedMotion(false);
        return out;
      });
      for (const [k, st] of Object.entries(stateChecks)) {
        assert(st.rafRunning === false && st.activeLoopCount === 0, `B2 state ${k} must stop rAF: ${JSON.stringify(st)}`);
      }
      b2States.states = stateChecks;
      fs.writeFileSync(path.join(outDir, "b2-states.json"), JSON.stringify(b2States, null, 2));
      return { groupsVerified: b2States.groups.length };
    });

    // -------------------------------------------------------------------------
    // P1-1: Narrow window (848×600 & 960×613) dual-rail reopen & composer check
    // -------------------------------------------------------------------------
    await runCheck(results, "P1-1", async () => {
      await page.evaluate(() => window.SomaUI?.refreshSessions && window.SomaUI.refreshSessions());
      await page.waitForTimeout(120);
      const checks = [];
      for (const vp of [
        { width: 848, height: 600, label: "848x600" },
        { width: 960, height: 613, label: "960x613-150pct" },
      ]) {
        await page.setViewportSize({ width: vp.width, height: vp.height });
        await page.locator("#studio-input").fill(`草稿连续性-${vp.label}`);
        await page.evaluate(() => {
          if (window.SomaUI?.setCompanionOpen) window.SomaUI.setCompanionOpen(true);
        });
        await page.waitForTimeout(120);
        const expandBtn = page.locator("#btn-expand-sidebar");
        if (await expandBtn.isVisible()) await expandBtn.click();
        await page.waitForTimeout(150);
        if (vp.label === "848x600") {
          await page.screenshot({ path: path.join(outDir, "p1-1-reopen-848x600.png") });
        }
        const metrics = await page.evaluate(() => {
          const btn = document.getElementById("btn-composer-model");
          const lbl = document.getElementById("composer-model-label");
          const draft = document.getElementById("studio-input")?.value || "";
          const list = document.getElementById("session-list");
          const listRect = list ? list.getBoundingClientRect() : { top: 0, bottom: 0 };
          const sessionsVisible = Array.from(document.querySelectorAll("#session-list .session-item")).filter(
            (el) => {
              const rect = el.getBoundingClientRect();
              return rect.height > 0 && rect.top >= listRect.top - 1 && rect.bottom <= listRect.bottom + 1;
            }
          ).length;
          const heading = document.querySelector(".rail-sessions .section-head h2");
          const headingHeight = heading ? Math.round(heading.getBoundingClientRect().height) : 0;
          return {
            modelBtnWidth: btn ? btn.getBoundingClientRect().width : 0,
            modelLblWidth: lbl ? lbl.getBoundingClientRect().width : 0,
            draft,
            sessionsVisible,
            headingHeight,
          };
        });
        assert(metrics.modelBtnWidth > 0, `${vp.label} model button width collapsed`);
        assert(metrics.modelLblWidth > 0, `${vp.label} model label width collapsed`);
        assert(metrics.sessionsVisible > 0, `${vp.label} expected complete visible session rows inside #session-list, got ${metrics.sessionsVisible}`);
        assert(metrics.headingHeight > 0 && metrics.headingHeight <= 32, `${vp.label} .rail-sessions heading wrapped vertically: ${metrics.headingHeight}px`);
        assert(metrics.draft === `草稿连续性-${vp.label}`, `${vp.label} draft lost`);
        checks.push({ vp: vp.label, ...metrics });
      }
      await page.setViewportSize({ width: 1440, height: 920 });
      await page.evaluate(() => window.SomaUI?.setCompanionOpen && window.SomaUI.setCompanionOpen(false));
      return checks;
    });

    // -------------------------------------------------------------------------
    // P1-2: 32-card chat scroll anchor continuity + independent panel scroll
    // -------------------------------------------------------------------------
    await runCheck(results, "P1-2", async () => {
      mock.recordsBySession.set("default", build32Records("default"));
      // Use a fresh page so Compute (#pane-dispatch) is genuinely on its first visit (no prior scroll from P0-3).
      const p12Ctx = await browser.newContext({ viewport: { width: 1440, height: 920 } });
      try {
        const p12Page = await p12Ctx.newPage();
        lastActivePage = p12Page;
        await installInterceptors(p12Page, mock);
        await p12Page.goto(`${baseUrl}/`, { waitUntil: "domcontentloaded" });
        await waitPageReady(p12Page);
        await p12Page.evaluate(() => {
          const stream = document.getElementById("event-stream");
          if (!stream) return;
          stream.classList.remove("is-hidden");
          const hero = document.getElementById("welcome-hero");
          if (hero) hero.classList.add("is-hidden");
          stream.replaceChildren();
          for (let i = 1; i <= 32; i += 1) {
            const card = document.createElement("article");
            card.className = "msg-card";
            card.setAttribute("data-seq", String(i));
            card.style.padding = "18px 16px";
            card.style.marginBottom = "12px";
            card.textContent = `消息 #${i}：用于验证滚动锚点在跨页往返后保持不变。`;
            stream.appendChild(card);
          }
          stream.scrollTop = 420;
          if (typeof window.SomaUI?.saveChatReadingAnchor === "function") {
            window.SomaUI.saveChatReadingAnchor("default");
          }
        });
        await p12Page.waitForTimeout(80);
        const beforeScroll = await p12Page.evaluate(() => document.getElementById("event-stream")?.scrollTop || 0);

        await p12Page.locator("#nav-tools").click();
        await p12Page.waitForSelector("#pane-tools.is-active", { timeout: 5000 });
        // Let restorePaneScroll's initial rAF settle before setting scrollTop.
        await p12Page.waitForTimeout(100);
        await p12Page.evaluate(() => {
          const p = document.getElementById("pane-tools");
          if (p) p.scrollTop = 260;
        });
        await p12Page.waitForTimeout(40);
        const wsScroll = await p12Page.evaluate(() => document.getElementById("pane-tools")?.scrollTop || 0);

        await p12Page.locator("#nav-dispatch").click();
        await p12Page.waitForSelector("#pane-dispatch.is-active", { timeout: 5000 });
        await p12Page.waitForTimeout(80);
        const computeStartScroll = await p12Page.evaluate(() => document.getElementById("pane-dispatch")?.scrollTop || 0);
        assert(computeStartScroll === 0, `Compute pane should start at 0 on first visit, got ${computeStartScroll}`);

        await p12Page.locator("#nav-tools").click();
        await p12Page.waitForSelector("#pane-tools.is-active", { timeout: 5000 });
        await p12Page.waitForTimeout(100);
        const wsRestoredScroll = await p12Page.evaluate(() => document.getElementById("pane-tools")?.scrollTop || 0);
        assert(Math.abs(wsRestoredScroll - wsScroll) <= 4, `Workspace scroll not restored: saved=${wsScroll}, restored=${wsRestoredScroll}`);

        await p12Page.locator("#nav-chat").click();
        await p12Page.waitForTimeout(150);
        const afterScroll = await p12Page.evaluate(() => document.getElementById("event-stream")?.scrollTop || 0);
        assert(Math.abs(afterScroll - beforeScroll) <= 24, `Reading anchor drifted: before=${beforeScroll}, after=${afterScroll}`);
        return { beforeScroll, afterScroll, wsScroll, wsRestoredScroll, computeStartScroll };
      } finally {
        await p12Ctx.close();
      }
    });

    // -------------------------------------------------------------------------
    // P1-3: Sysmetrics 200 -> 503 stale/expired indicator (0px jump) -> recovery
    // -------------------------------------------------------------------------
    await runCheck(results, "P1-3", async () => {
      mock.sysmetricsMode = "ok";
      await page.evaluate(() => window.SomaUI.refreshSystemMetrics());
      await page.waitForTimeout(100);
      const hOk = await page.evaluate(() => document.getElementById("sysmetrics-card")?.getBoundingClientRect().height || 0);

      mock.sysmetricsMode = "503";
      await page.evaluate(() => window.SomaUI.refreshSystemMetrics());
      await page.waitForTimeout(100);
      const staleInfo = await page.evaluate(() => {
        const card = document.getElementById("sysmetrics-card");
        const tag = document.getElementById("sysmetrics-status-tag");
        return {
          height: card ? card.getBoundingClientRect().height : 0,
          metricsState: card ? card.dataset.metricsState : "",
          tagText: tag ? (tag.textContent || "").trim() : "",
          tagHidden: tag ? tag.classList.contains("is-hidden") : true,
        };
      });
      assert(Math.abs(staleInfo.height - hOk) < 0.5, `Sysmetrics height jumped: ok=${hOk}, stale=${staleInfo.height}`);
      assert(staleInfo.metricsState === "stale", `Expected data-metrics-state=stale, got ${staleInfo.metricsState}`);
      assert(!staleInfo.tagHidden && staleInfo.tagText.length > 0, "Stale tag must be visible");
      await page.screenshot({ path: path.join(outDir, "p1-3-stale-metrics.png") });

      mock.sysmetricsMode = "ok";
      await page.evaluate(() => window.SomaUI.refreshSystemMetrics());
      await page.waitForTimeout(100);
      const hRecovered = await page.evaluate(() => document.getElementById("sysmetrics-card")?.getBoundingClientRect().height || 0);
      assert(Math.abs(hRecovered - hOk) < 0.5, `Sysmetrics recovery height jumped: ${hRecovered} vs ${hOk}`);
      return { hOk, staleInfo, hRecovered };
    });

    // -------------------------------------------------------------------------
    // P1-4: Offline compute truthfulness + narrow 1-column stack
    // -------------------------------------------------------------------------
    await runCheck(results, "P1-4", async () => {
      mock.engineOverview = { available: false, status: null };
      mock.healthySlots = { online: false, standalone_mode: true, mode: "standalone_mode", reason: "离线" };
      mock.raceReport = null;
      await page.locator("#nav-dispatch").click();
      await page.waitForSelector("#pane-dispatch.is-active", { timeout: 5000 });
      await page.evaluate(() => window.SomaUI.refreshEngine());
      await page.waitForTimeout(150);

      const offlineState = await page.evaluate(() => {
        const swarm = document.getElementById("swarm-projection-card");
        const race = document.querySelector("#race-panel-card, #race-review-card");
        const ro = document.getElementById("eng-ro-idle")?.textContent?.trim() || "";
        const estop = document.getElementById("btn-v022-estop-arm");
        return {
          swarmCompact: Boolean(swarm?.classList.contains("is-compact-empty")),
          raceCompact: Boolean(race?.classList.contains("is-compact-empty")),
          roText: ro,
          estopEnabled: Boolean(estop && !estop.disabled),
        };
      });
      assert(offlineState.swarmCompact, "Offline swarm card must have .is-compact-empty");
      assert(offlineState.raceCompact, "Offline race card must have .is-compact-empty");
      assert(offlineState.roText !== "0", `Offline metric must not show fake zero: ${offlineState.roText}`);
      assert(offlineState.estopEnabled, "E-Stop must stay enabled offline");
      await page.setViewportSize({ width: 848, height: 600 });
      await page.waitForTimeout(120);
      await page.screenshot({ path: path.join(outDir, "p1-4-compute-848x600.png") });
      await page.setViewportSize({ width: 1440, height: 920 });
      await page.waitForTimeout(100);
      return offlineState;
    });

    // -------------------------------------------------------------------------
    // 01-14 full regression + extras + 6 surface screenshots
    // -------------------------------------------------------------------------
    await runCheck(results, "REGRESSION-01-14", async () => {
      try {
      await page.locator("#nav-chat").click();
      await page.waitForTimeout(120);
      await page.screenshot({ path: path.join(outDir, "surface-sidebar.png") });

      // 03 Right rail + More 0/0 shift
      await page.locator("#btn-toggle-inspector").click();
      await page.waitForSelector("#companion-sidebar:not(.is-collapsed)", { timeout: 5000 });
      const moreShift = await page.evaluate(() => {
        const firstBtn = document.querySelector("#companion-launcher-grid .companion-capsule-btn");
        const moreBtn = document.getElementById("btn-companion-launcher-more");
        const y1First = firstBtn ? firstBtn.getBoundingClientRect().top : 0;
        const y1More = moreBtn ? moreBtn.getBoundingClientRect().top : 0;
        if (moreBtn) moreBtn.click();
        const y2First = firstBtn ? firstBtn.getBoundingClientRect().top : 0;
        const y2More = moreBtn ? moreBtn.getBoundingClientRect().top : 0;
        return { firstShift: Math.abs(y2First - y1First), moreShift: Math.abs(y2More - y1More) };
      });
      assert(moreShift.firstShift <= 1 && moreShift.moreShift <= 1, `Right rail More shifted: ${JSON.stringify(moreShift)}`);
      await page.screenshot({ path: path.join(outDir, "surface-right-rail.png") });
      await page.locator("#btn-close-companion").click();

      // Surface: Workspace
      await page.locator("#nav-tools").click();
      await page.waitForSelector("#pane-tools.is-active", { timeout: 5000 });
      await page.screenshot({ path: path.join(outDir, "surface-workspace.png") });

      // Surface: Compute
      await page.locator("#nav-dispatch").click();
      await page.waitForSelector("#pane-dispatch.is-active", { timeout: 5000 });
      await page.screenshot({ path: path.join(outDir, "surface-compute.png") });

      // 09 Governance: 6 boxes × 2 edits = 12 values (open control modal first so drawer tabs are visible)
      await page.locator("#nav-control").click();
      await page.waitForSelector('#right-drawer[data-panel-group="control"]', { timeout: 5000 });
      await page.locator('[data-drawer-tab="harness"]').click();
      await page.waitForSelector("#pane-harness.is-active", { timeout: 5000 });
      await page.waitForFunction(
        () => (document.getElementById("rule-allow-tools")?.value || "").includes("read_file"),
        null,
        { timeout: 5000 }
      );
      mock.permissionSaves = [];
      const sixValues = {
        "rule-allow-tools": ["read_file", "list_files"],
        "rule-deny-tools": ["run_command", "delete_file"],
        "rule-allow-cmd": ["git status", "cargo check"],
        "rule-deny-cmd": ["rm -rf", "git push"],
        "rule-allow-globs": ["src/**", "tests/**"],
        "rule-deny-globs": [".env*", "Cargo.lock"],
      };
      for (const [id, vals] of Object.entries(sixValues)) {
        await page.locator(`#${id}`).fill(vals.join(", "));
      }
      await page.locator("#btn-save-rules").click();
      await page.waitForTimeout(120);
      assert(mock.permissionSaves.length === 1, `Expected 1 permission save, got ${mock.permissionSaves.length}`);
      const savedBody = mock.permissionSaves[0].body || {};
      for (const k of [
        "allow_tools",
        "deny_tools",
        "allow_command_prefixes",
        "deny_command_prefixes",
        "allow_write_globs",
        "deny_write_globs",
      ]) {
        assert(Array.isArray(savedBody[k]) && savedBody[k].length === 2, `Governance key ${k} invalid: ${JSON.stringify(savedBody[k])}`);
      }
      await page.screenshot({ path: path.join(outDir, "surface-governance.png") });

      // 10 Extensions
      await page.locator('[data-drawer-tab="extensions"]').click();
      await page.waitForSelector("#pane-extensions.is-active", { timeout: 5000 });
      assert(mock.extensionDeletes.length === 0, "Unexpected extension DELETE");

      // 11 Memory (dismiss modal control drawer first so backdrop does not intercept click)
      await page.keyboard.press("Escape");
      await page.waitForTimeout(80);
      await page.locator("#nav-memory").click();
      await page.waitForSelector("#pane-memory.is-active", { timeout: 5000 });

      // 12 Review workbench (clean state)
      await page.locator("#nav-review").click();
      await page.waitForSelector("#review-workbench-dialog[open]", { timeout: 5000 });
      await page.locator("#btn-close-review-workbench").click();

      // 08 Usage, Snapshots, Automation, Audit (re-open control modal after dialog/nav switches)
      await page.locator("#nav-control").click();
      await page.waitForSelector('#right-drawer[data-panel-group="control"]', { timeout: 5000 });
      await page.locator('[data-drawer-tab="tokens"]').click();
      await page.waitForSelector("#pane-tokens.is-active", { timeout: 5000 });
      await page.locator('[data-drawer-tab="checkpoints"]').click();
      await page.waitForSelector("#pane-checkpoints.is-active", { timeout: 5000 });
      await page.locator('[data-drawer-tab="automation"]').click();
      await page.waitForSelector("#pane-automation.is-active", { timeout: 5000 });
      await page.locator('[data-drawer-tab="audit"]').click();
      await page.waitForSelector("#pane-audit.is-active", { timeout: 5000 });

      // 13 Settings keyboard nav + reduce-motion button (dismiss modal control drawer first)
      await page.keyboard.press("Escape");
      await page.waitForTimeout(80);
      await page.locator("#nav-chat").click();
      await page.locator("#btn-settings-menu").click();
      await page.waitForSelector("#settings-popover:popover-open", { timeout: 5000 });
      await page.keyboard.press("ArrowDown");
      await page.keyboard.press("End");
      await page.keyboard.press("Home");
      await page.locator("#btn-toggle-reduce-motion").click();
      const rmAttr = await page.evaluate(() => document.documentElement.dataset.reduceMotion);
      assert(rmAttr === "true", `Expected data-reduce-motion="true" after toggle, got ${rmAttr}`);
      await page.locator("#btn-toggle-reduce-motion").click();
      await page.keyboard.press("Escape");
      await page.waitForTimeout(80);
      const focusReturned = await page.evaluate(() => document.activeElement?.id === "btn-settings-menu");
      assert(focusReturned, "Expected Escape to return focus to #btn-settings-menu");

      // 14 Model Hub surface
      await page.evaluate(() => document.getElementById("gateway-dialog")?.showModal());
      await page.waitForSelector("#gateway-dialog[open]", { timeout: 5000 });
      await page.screenshot({ path: path.join(outDir, "surface-model-hub.png") });
      await page.locator("#btn-close-gateway-dialog").click();

      // Studio <-> Geek toggle
      await page.keyboard.press("Control+Shift+T");
      await page.waitForFunction(() => document.documentElement.getAttribute("data-mode") === "geek_tui", null, { timeout: 5000 });
      await page.keyboard.press("Control+Shift+T");
      await page.waitForFunction(() => document.documentElement.getAttribute("data-mode") === "studio", null, { timeout: 5000 });

      return { moreShift };
      } finally {
        await page.evaluate(() => {
          if (window.SomaUI?.setInspectorOpen) window.SomaUI.setInspectorOpen(false);
        }).catch(() => {});
        await page.waitForTimeout(60);
      }
    });

    // -------------------------------------------------------------------------
    // 1440×920 spatial benchmark (25 long Chinese sessions) -> compare.json
    // -------------------------------------------------------------------------
    await runCheck(results, "SPATIAL-1440x920", async () => {
      await page.setViewportSize({ width: 1440, height: 920 });
      await page.locator("#studio-input").fill("");
      mock.workspaceGitInfo.workspace_root = "D:/Demo/Synoe";
      mock.sessions = buildLongSessions(25);
      await page.evaluate(() => {
        try {
          localStorage.removeItem("soma.recentWorkspaces");
        } catch {}
        if (window.SomaUI?.state) window.SomaUI.state.workspaceRoot = "D:/Demo/Synoe";
        if (window.SomaUI?.refreshSessions) return window.SomaUI.refreshSessions();
      });
      await page.waitForTimeout(200);
      await page.screenshot({ path: path.join(outDir, "sidebar-25-collapsed.png") });
      const expandSessionsBtn = page.locator("#session-list button", { hasText: "展开其余" }).first();
      if ((await expandSessionsBtn.count()) > 0 && (await expandSessionsBtn.isVisible())) {
        await expandSessionsBtn.click();
        await page.waitForTimeout(150);
      }
      await page.screenshot({ path: path.join(outDir, "sidebar-25-expanded.png") });

      const metrics = await page.evaluate(() => {
        const nav = document.querySelector(".rail-nav");
        const sys = document.getElementById("sysmetrics-card");
        const railSessions = document.querySelector(".rail-sessions");
        const list = document.getElementById("session-list");
        const railRect = railSessions ? railSessions.getBoundingClientRect() : null;
        const listRect = list ? list.getBoundingClientRect() : { top: 0, bottom: 0, height: 0 };
        const clipTop = railRect ? Math.max(listRect.top, railRect.top) : listRect.top;
        const clipBottom = railRect ? Math.min(listRect.bottom, railRect.bottom) : listRect.bottom;
        const rows = Array.from(document.querySelectorAll("#session-list .session-item"));
        const fullVisible = rows.filter((r) => {
          const rect = r.getBoundingClientRect();
          return rect.height > 0 && rect.top >= clipTop - 1 && rect.bottom <= clipBottom + 1;
        }).length;
        const dock = document.getElementById("composer-wrap");
        return {
          navHeight: nav ? Math.round(nav.getBoundingClientRect().height) : 0,
          metricsHeight: sys ? Math.round(sys.getBoundingClientRect().height) : 0,
          navPlusMetricsHeight:
            Math.round((nav ? nav.getBoundingClientRect().height : 0) + (sys ? sys.getBoundingClientRect().height : 0)),
          sessionsHeight: Math.round(railRect ? railRect.height : listRect.height),
          fullVisibleSessions: fullVisible,
          composerClosedHeight: dock ? Math.round(dock.getBoundingClientRect().height) : 0,
        };
      });
      await page.evaluate(() => window.SomaUI?.setCompanionOpen && window.SomaUI.setCompanionOpen(true));
      await page.waitForTimeout(120);
      metrics.composerOpenHeight = await page.evaluate(() =>
        Math.round(document.getElementById("composer-wrap")?.getBoundingClientRect().height || 0)
      );
      await page.evaluate(() => window.SomaUI?.setCompanionOpen && window.SomaUI.setCompanionOpen(false));

      compareReport = {
        baselineOld: { navPlusMetrics: 398, sessionsHeight: 354, fullVisible: 8, composerClosed: 101, composerOpen: 139 },
        prevCandidate: { navPlusMetrics: 211, sessionsHeight: 546, fullVisible: 14, composerClosed: 101, composerOpen: 101 },
        v2Measured: metrics,
      };
      fs.writeFileSync(path.join(outDir, "compare.json"), JSON.stringify(compareReport, null, 2));
      return metrics;
    });

    // -------------------------------------------------------------------------
    // 7×4 = 28 viewport matrix -> matrix.json
    // -------------------------------------------------------------------------
    await runCheck(results, "MATRIX-7x4", async () => {
      await page.locator("#nav-chat").click();
      await page.waitForTimeout(120);
      const TINY_PNG = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=", "base64");
      await page.route("**/v1/attachments", (route) => {
        if (route.request().method().toUpperCase() !== "POST") return route.fallback();
        return jsonResponse(route, {
          id: "from-matrix",
          filename: "matrix.png",
          media_type: "image/png",
          data_url: `data:image/png;base64,${TINY_PNG.toString("base64")}`,
        });
      });
      await page.route("**/v1/attachments/from-matrix", (route) =>
        jsonResponse(route, {
          id: "from-matrix",
          filename: "matrix.png",
          media_type: "image/png",
          data_url: `data:image/png;base64,${TINY_PNG.toString("base64")}`,
        })
      );
      await page.locator("#studio-input").fill("视口草稿-V23");
      await page.setInputFiles("#composer-attachment-input", {
        name: "matrix.png",
        mimeType: "image/png",
        buffer: TINY_PNG,
      });
      await page.waitForFunction(
        () => document.querySelectorAll("#composer-attachments img").length >= 1,
        null,
        { timeout: 5000 }
      );
      const viewports = [
        { label: "1440×920 100%", width: 1440, height: 920, zoom: "100%" },
        { label: "1280×720 100%", width: 1280, height: 720, zoom: "100%" },
        { label: "1440×900 100%", width: 1440, height: 900, zoom: "100%" },
        { label: "1920×1080 100%", width: 1920, height: 1080, zoom: "100%" },
        { label: "848×600 100%", width: 848, height: 600, zoom: "100%" },
        { label: "1440×920 125%", width: 1152, height: 736, zoom: "125%" },
        { label: "1440×920 150%", width: 960, height: 613, zoom: "150%" },
      ];
      const combos = [
        { label: "左开右关", left: true, right: false },
        { label: "双开", left: true, right: true },
        { label: "左关右开", left: false, right: true },
        { label: "双关", left: false, right: false },
      ];
      for (const vp of viewports) {
        await page.setViewportSize({ width: vp.width, height: vp.height });
        for (const c of combos) {
          await page.evaluate(({ l, r }) => {
            const rail = document.getElementById("left-rail");
            if (rail) rail.classList.toggle("is-collapsed", !l);
            if (window.SomaUI?.setCompanionOpen) window.SomaUI.setCompanionOpen(r);
          }, { l: c.left, r: c.right });
          await page.waitForTimeout(80);
          const row = await page.evaluate(({ vpLabel, comboLabel, zoom }) => {
            const btn = document.getElementById("btn-composer-model");
            const lbl = document.getElementById("composer-model-label");
            const sendBtn = document.getElementById("btn-studio-send");
            const railOpen = !document.getElementById("left-rail")?.classList.contains("is-collapsed");
            const compOpen = !document.getElementById("companion-sidebar")?.classList.contains("is-collapsed");
            return {
              viewport: vpLabel,
              railCombo: comboLabel,
              zoomMethod: zoom === "100%" ? "exact-css-viewport" : "simulated-css-viewport",
              cssWidth: window.innerWidth,
              cssHeight: window.innerHeight,
              finalLeftOpen: railOpen,
              finalRightOpen: compOpen,
              modelBtnWidth: btn ? Math.round(btn.getBoundingClientRect().width) : 0,
              modelLblWidth: lbl ? Math.round(lbl.getBoundingClientRect().width) : 0,
              draft: document.getElementById("studio-input")?.value || "",
              attachmentCount: document.querySelectorAll("#composer-attachments img").length,
              tabReachable: Boolean(btn && btn.tabIndex >= 0 && sendBtn && sendBtn.tabIndex >= 0),
              horizontalOverflow: document.documentElement.scrollWidth > window.innerWidth + 1,
            };
          }, { vpLabel: vp.label, comboLabel: c.label, zoom: vp.zoom });
          matrixRows.push(row);
        }
      }
      fs.writeFileSync(path.join(outDir, "matrix.json"), JSON.stringify(matrixRows, null, 2));
      assert(matrixRows.length === 28, `Expected 28 matrix rows, got ${matrixRows.length}`);
      const collapsedModels = matrixRows.filter((r) => !(r.modelBtnWidth > 0 && r.modelLblWidth > 0));
      assert(collapsedModels.length === 0, `Collapsed model button/label in matrix: ${JSON.stringify(collapsedModels)}`);
      const lostDraftOrAtt = matrixRows.filter((r) => r.draft !== "视口草稿-V23" || r.attachmentCount !== 1 || !r.tabReachable || r.horizontalOverflow);
      assert(lostDraftOrAtt.length === 0, `Matrix draft/attachment/tab/overflow failure: ${JSON.stringify(lostDraftOrAtt)}`);
      return { total: matrixRows.length, overflows: matrixRows.filter((r) => r.horizontalOverflow).length, attachmentsVerified: 28 };
    });

    await mainCtx.close();
    mainCtx = null;

    // -------------------------------------------------------------------------
    // V2.1 A1: Real sidebar session switching command targeting (1800ms & 3000ms)
    // -------------------------------------------------------------------------
    await runCheck(results, "A1-SESSION-SWITCH", async () => {
      const trace = { requests: [], actions: [], scenarios: {} };
      const ctx = await browser.newContext({ viewport: { width: 1440, height: 920 } });
      try {
        const aPage = await ctx.newPage();
        const aMock = createMockController();
        aMock.sessions = [
          { session_id: "default", title: "会话 A（default）", model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio", workspace_root: "D:/Demo/Synoe", updated_at_ms: Date.now(), record_count: 2 },
          { session_id: "demo-1", title: "会话 B（demo-1）", model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio", workspace_root: "D:/Demo/Synoe", updated_at_ms: Date.now() - 1000, record_count: 2 },
          { session_id: "demo-2", title: "会话 C（demo-2）", model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio", workspace_root: "D:/Demo/Synoe", updated_at_ms: Date.now() - 2000, record_count: 2 },
        ];
        let demo1AttachDelayMs = 1800;
        let demo1AttachStatus = 200;
        let demo2AttachDelayMs = 80;
        await installInterceptors(aPage, aMock);
        await aPage.route("**/v1/sessions/**", async (route) => {
          const req = route.request();
          const url = new URL(req.url());
          const pathname = url.pathname;
          const method = req.method().toUpperCase();
          const m = pathname.match(/^\/v1\/sessions\/([^/]+)(\/.*)?$/);
          const sid = m ? decodeURIComponent(m[1]) : "";
          const tail = (m && m[2]) || "";
          if (method === "POST" && (tail === "/cancel" || tail.startsWith("/approvals/"))) {
            trace.requests.push({ at: Date.now(), method, pathname, sessionId: sid, phase: trace._phase || "unknown" });
            return jsonResponse(route, { ok: true, intercepted: true, session_id: sid });
          }
          if (method === "POST" && (tail === "/attach" || tail === "/clients/attach")) {
            trace.requests.push({ at: Date.now(), method, pathname, sessionId: sid, phase: trace._phase || "unknown" });
            if (sid === "demo-1") {
              await delay(demo1AttachDelayMs);
              if (demo1AttachStatus !== 200) {
                return jsonResponse(route, { error: "simulated attach failure" }, demo1AttachStatus);
              }
            } else if (sid === "demo-2") {
              await delay(demo2AttachDelayMs);
            }
            const found = aMock.sessions.find((s) => s.session_id === sid) || { session_id: sid, title: sid, model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio" };
            return jsonResponse(route, {
              summary: { ...found, mode: "cold_start", confirmed_watermark: null, attached_clients: [] },
              real_billed_receipts: 0,
              simulated_receipts: 0,
              pending_approvals: [],
              records: [],
            });
          }
          return route.fallback();
        });

        await aPage.goto(`${baseUrl}/`, { waitUntil: "domcontentloaded" });
        await aPage.locator("#studio-input").waitFor({ state: "visible", timeout: 10000 });
        await aPage.waitForFunction(() => Boolean(window.SomaUI?.state?.activeSessionId === "default"), null, { timeout: 10000 });
        await aPage.waitForTimeout(180);

        const rowSel = (sid) => `.session-item[data-session-id="${sid}"], .session-item[title*="(${sid})"]`;
        const snapshotUi = () => aPage.evaluate(() => ({
          activeSessionId: window.SomaUI?.state?.activeSessionId || "",
          pendingSessionId: window.SomaUI?.state?.pendingSessionId || null,
          visibleTitle: document.getElementById("stage-session-title")?.textContent?.trim() || "",
          activeListItem: document.querySelector("#session-list .session-item.is-active")?.getAttribute("data-session-id") || document.querySelector("#session-list .session-item.is-active")?.getAttribute("title") || "",
          abortVisible: !document.getElementById("btn-studio-abort")?.classList.contains("is-hidden"),
          abortDisabled: Boolean(document.getElementById("btn-studio-abort")?.disabled),
          draft: document.getElementById("studio-input")?.value || "",
          summaryText: document.getElementById("chat-task-summary-bar")?.textContent?.trim() || "",
        }));

        // Scenario 1: A->B with 1800ms attach delay; stop buttons & Esc during wait must NEVER hit demo-1.
        trace._phase = "a-to-b-1800ms";
        await aPage.locator("#studio-input").fill("草稿-A-保持");
        await aPage.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "prompt_planned", reason: "demo" }));
        await aPage.waitForTimeout(200);
        await aPage.locator(rowSel("demo-1")).first().click();
        await delay(180);
        const during1800 = await snapshotUi();
        await aPage.screenshot({ path: path.join(outDir, "a1-switch-during.png") });
        const beforeCancelIdx = trace.requests.length;
        if (during1800.abortVisible && !during1800.abortDisabled) {
          await aPage.locator("#btn-studio-abort").click({ timeout: 700 }).catch(() => {});
        }
        const inlineStop = aPage.locator(".timeline-stop-btn").first();
        if ((await inlineStop.count()) > 0 && (await inlineStop.isVisible())) {
          await inlineStop.click({ timeout: 700 }).catch(() => {});
        }
        await aPage.keyboard.press("Escape");
        await delay(120);
        const cancelDuring1800 = trace.requests.slice(beforeCancelIdx).filter((r) => r.pathname.endsWith("/cancel"));
        const wrongTarget1800 = cancelDuring1800.filter((r) => r.sessionId !== "default");
        trace.actions.push({ scenario: "1800ms", during: during1800, cancelDuring: cancelDuring1800 });
        trace.scenarios.delay1800 = { wrongTargets: wrongTarget1800.length, totalCancels: cancelDuring1800.length };
        await delay(1900);
        const settledB = await snapshotUi();
        trace.scenarios.settledB = settledB;

        // Scenario 2: A->B with 3000ms delay (real click back to A first).
        await aPage.locator(rowSel("default")).first().click();
        await aPage.waitForFunction(() => window.SomaUI?.state?.activeSessionId === "default", null, { timeout: 5000 });
        demo1AttachDelayMs = 3000;
        trace._phase = "a-to-b-3000ms";
        await aPage.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "prompt_planned", reason: "demo" }));
        await delay(120);
        await aPage.locator(rowSel("demo-1")).first().click();
        await delay(200);
        const before3000 = trace.requests.length;
        const btnAbort = aPage.locator("#btn-studio-abort");
        if ((await btnAbort.isVisible()) && !(await btnAbort.isDisabled())) {
          await btnAbort.click({ timeout: 700 }).catch(() => {});
        }
        await delay(120);
        const cancelDuring3000 = trace.requests.slice(before3000).filter((r) => r.pathname.endsWith("/cancel"));
        const wrongTarget3000 = cancelDuring3000.filter((r) => r.sessionId !== "default");
        trace.scenarios.delay3000 = { wrongTargets: wrongTarget3000.length, totalCancels: cancelDuring3000.length };

        // Scenario 3: A->B->A cancels pending B cleanly.
        trace._phase = "a-to-b-to-a";
        await aPage.locator(rowSel("default")).first().click();
        await delay(150);
        const afterBackToA = await snapshotUi();
        await delay(3200);
        const afterBTimeout = await snapshotUi();
        trace.scenarios.aba = { afterBackToA: afterBackToA.activeSessionId, afterBTimeout: afterBTimeout.activeSessionId };

        // Scenario 4: A->B attach failure keeps A intact (draft + activeSessionId).
        demo1AttachDelayMs = 150;
        demo1AttachStatus = 500;
        trace._phase = "attach-fail";
        await aPage.locator(rowSel("demo-1")).first().click();
        await delay(400);
        const afterFail = await snapshotUi();
        trace.scenarios.attachFail = afterFail;
        demo1AttachStatus = 200;

        // Scenario 5: A->B->C settles on C cleanly.
        trace._phase = "a-to-b-to-c";
        await aPage.locator(rowSel("demo-1")).first().click();
        await delay(30);
        await aPage.locator(rowSel("demo-2")).first().click();
        await delay(450);
        const settledC = await snapshotUi();
        trace.scenarios.abc = settledC;

        // Scenario 6: Late A completion while on C + unattributed worker does not light C.
        aMock.engineOverview.swarm = { workers: [{ job_id: "unattr-pool", role: "readonly", state: "running" }] };
        await aPage.evaluate(() => {
          window.SomaUI.refreshEngine();
          window.SomaUI.handleBridgeEvent({ session_id: "default", type: "turn_completed", text: "late A done" });
        });
        await delay(150);
        const cAfterLateA = await snapshotUi();
        trace.scenarios.lateAWhileOnC = cAfterLateA;

        // Scenario 7: Approval hotkeys target screen-confirmed session only.
        trace._phase = "approval-targeting";
        await aPage.evaluate(() => {
          window.SomaUI.handleBridgeEvent({
            session_id: "demo-2",
            type: "approval_requested",
            approval: { approval_id: "ap-c", session_id: "demo-2", call: { tool_name: "demo_c", arguments: {} } },
          });
          window.SomaUI.handleBridgeEvent({
            session_id: "default",
            type: "approval_requested",
            approval: { approval_id: "ap-a", session_id: "default", call: { tool_name: "demo_a", arguments: {} } },
          });
        });
        await delay(100);
        const beforeAp = trace.requests.length;
        await aPage.keyboard.press("Alt+y");
        await delay(120);
        const apHits = trace.requests.slice(beforeAp).filter((r) => r.pathname.includes("/approvals/"));
        const wrongAp = apHits.filter((r) => r.sessionId !== "demo-2");
        trace.scenarios.approval = { apHits, wrongApCount: wrongAp.length };

        fs.writeFileSync(path.join(outDir, "a1-switch.json"), JSON.stringify(trace, null, 2));
        assert(wrongTarget1800.length === 0, `A1 1800ms: cancel hit wrong session(s): ${JSON.stringify(wrongTarget1800)}`);
        assert(wrongTarget3000.length === 0, `A1 3000ms: cancel hit wrong session(s): ${JSON.stringify(wrongTarget3000)}`);
        assert(afterBTimeout.activeSessionId === "default", `A1 A->B->A drifted to ${afterBTimeout.activeSessionId}`);
        assert(afterFail.activeSessionId === "default" && afterFail.draft === "草稿-A-保持", `A1 attach failure lost A state: ${JSON.stringify(afterFail)}`);
        assert(settledC.activeSessionId === "demo-2", `A1 A->B->C landed on ${settledC.activeSessionId}`);
        assert(!cAfterLateA.summaryText.includes("回合执行中"), `A1 late A / unattributed worker lit C: ${cAfterLateA.summaryText}`);
        assert(wrongAp.length === 0, `A1 approval hotkey hit wrong session: ${JSON.stringify(wrongAp)}`);
        return {
          wrongTarget1800: wrongTarget1800.length,
          wrongTarget3000: wrongTarget3000.length,
          aba: afterBTimeout.activeSessionId,
          abc: settledC.activeSessionId,
          wrongAp: wrongAp.length,
        };
      } finally {
        await ctx.close();
      }
    });

    // -------------------------------------------------------------------------
    // V2.1 A2: Stateful serverProfile race, refresh-during-save, retry & E-Stop
    // -------------------------------------------------------------------------
    await runCheck(results, "A2-PROFILE-RACE", async () => {
      const ctx = await browser.newContext({ viewport: { width: 1440, height: 920 } });
      try {
        const rPage = await ctx.newPage();
        const rMock = createMockController();
        rMock.engineOverview = {
          available: true,
          label: "Axon Pool · 在线",
          status: { ok: true, mode: "daemon", pid: 47710, writerEnabled: true, freeReadonlyIdle: 2, freeWriterIdle: 1, runningJobs: 0, queuedJobs: 0 },
          jobs: { active: [], recent: [] },
          missions: [],
          swarm: { workers: [] },
        };
        let serverProfile = "light";
        let delayBalancedMs = 820;
        let forcePostMode = "normal"; // normal | 409 | timeout | delayed-only
        const io = [];
        const t0 = Date.now();
        rMock.profileGetHandler = async () => {
          io.push([Date.now() - t0, "GET", serverProfile]);
          return { status: 200, body: buildProfileSnapshot(serverProfile) };
        };
        rMock.profileHandler = async (body) => {
          const reqMode = (body && body.profile) || "light";
          io.push([Date.now() - t0, "POST", reqMode, forcePostMode]);
          if (forcePostMode === "timeout") {
            return { abort: true };
          }
          if (forcePostMode === "409") {
            return { status: 409, body: { error: "busy" } };
          }
          const waitMs = reqMode === "balanced" ? delayBalancedMs : 35;
          await delay(waitMs);
          if (forcePostMode === "delayed-only" && reqMode === "balanced") {
            // Simulate response arriving late AFTER server already committed full.
            io.push([Date.now() - t0, "late-resp-only", reqMode]);
            return { status: 200, body: buildProfileSnapshot(reqMode) };
          }
          serverProfile = reqMode;
          io.push([Date.now() - t0, "saved", serverProfile]);
          return { status: 200, body: buildProfileSnapshot(reqMode) };
        };
        await installInterceptors(rPage, rMock);
        lastActivePage = rPage;
        await rPage.goto(`${baseUrl}/`, { waitUntil: "domcontentloaded" });
        await waitPageReady(rPage);
        await rPage.locator("#nav-dispatch").click();
        await rPage.waitForSelector("#pane-dispatch.is-active", { timeout: 5000 });
        await rPage.evaluate(async () => {
          await window.SomaUI.refreshEngine();
          if (typeof window.SomaUI.refreshPoolV022Panel === "function") {
            await window.SomaUI.refreshPoolV022Panel();
          }
        });
        await rPage.locator('[data-v022-profile="balanced"]').waitFor({ state: "visible", timeout: 8000 });
        await delay(200);
        await rPage.evaluate(() => {
          window.__a2Toasts = [];
          const t = document.getElementById("studio-toast");
          if (!t) return;
          new MutationObserver(() => {
            const txt = (t.textContent || "").trim();
            if (txt) window.__a2Toasts.push({ at: Date.now(), text: txt });
          }).observe(t, { childList: true, characterData: true, subtree: true });
        });
        const readUi = () => rPage.evaluate(() => ({
          badge: document.getElementById("v022-profile-current")?.textContent?.trim() || "",
          toast: document.getElementById("studio-toast")?.textContent?.trim() || "",
          activeBtn: document.querySelector("[data-v022-profile].is-active")?.getAttribute("data-v022-profile") || null,
          motionTier: window.SomaUI?.BrandMotion?.getState()?.tier || null,
          balancedDisabled: Boolean(document.querySelector('[data-v022-profile="balanced"]')?.disabled),
        }));

        // (a) light -> balanced (820ms) + 120ms manual refresh (GET light) -> must settle 均衡; retry after fail fires POST.
        await clickStable(rPage.locator('[data-v022-profile="balanced"]'));
        await delay(120);
        await clickStable(rPage.locator("#btn-v022-refresh"));
        await delay(980);
        const afterRefreshDuringSave = await readUi();

        // (b) Periodic refreshEngine overlap during save.
        await rPage.locator('[data-v022-profile="light"]').click();
        await delay(160);
        await rPage.locator('[data-v022-profile="balanced"]').click();
        await delay(120);
        await rPage.evaluate(() => window.SomaUI.refreshEngine());
        await delay(950);
        const afterPeriodicOverlap = await readUi();

        // (c) Inverted server write order: balanced (820ms) -> 130ms full (35ms saved first) -> balanced saved last!
        await rPage.locator('[data-v022-profile="light"]').click();
        await delay(160);
        delayBalancedMs = 820;
        forcePostMode = "normal";
        await rPage.locator('[data-v022-profile="balanced"]').click();
        await delay(130);
        await rPage.locator('[data-v022-profile="full"]').click();
        await delay(980);
        const afterInvertedServer = await readUi();
        const serverAfterInverted = serverProfile;
        await rPage.screenshot({ path: path.join(outDir, "a2-race.png") });

        // (d) Delayed-response-only (650ms): server stays full -> zero stale 均衡 toast.
        await rPage.evaluate(() => { window.__a2Toasts = []; });
        delayBalancedMs = 650;
        forcePostMode = "delayed-only";
        await rPage.locator('[data-v022-profile="balanced"]').click();
        await delay(40);
        await rPage.locator('[data-v022-profile="full"]').click();
        await delay(900);
        const afterDelayedOnly = await readUi();
        const delayedToasts = await rPage.evaluate(() => (window.__a2Toasts || []).map((x) => x.text));
        forcePostMode = "normal";

        // (e) 409 conflict, timeout + retry POST, disconnect, reconnect, duplicate click.
        forcePostMode = "409";
        await rPage.locator('[data-v022-profile="light"]').click();
        await delay(250);
        const after409 = await readUi();

        forcePostMode = "timeout";
        await rPage.locator('[data-v022-profile="balanced"]').click();
        await delay(250);
        const afterTimeout = await readUi();
        const postCountBeforeRetry = io.filter((x) => x[1] === "POST").length;
        forcePostMode = "normal";
        delayBalancedMs = 100;
        await rPage.locator('[data-v022-profile="balanced"]').click();
        await delay(300);
        const postCountAfterRetry = io.filter((x) => x[1] === "POST").length;
        const afterRetry = await readUi();

        // Disconnect / reconnect.
        rMock.engineOverview.available = false;
        await rPage.evaluate(() => window.SomaUI.refreshEngine());
        await delay(180);
        const afterDisconnect = await readUi();
        rMock.engineOverview.available = true;
        await rPage.evaluate(() => window.SomaUI.refreshEngine());
        await delay(220);
        const afterReconnect = await readUi();

        // E-Stop cancel clears input (0 req) + reopen + demo-99 confirm (1 req confirmed=true).
        rMock.estopRequests = [];
        await rPage.locator("#btn-v022-estop-arm").click();
        await rPage.locator("#v022-estop-run-id").fill("demo-77");
        await rPage.locator("#btn-v022-estop-cancel").click();
        const estopCancelReqs = rMock.estopRequests.length;
        await rPage.locator("#btn-v022-estop-arm").click();
        const estopReopened = await rPage.locator("#v022-estop-run-id").inputValue();
        await rPage.locator("#v022-estop-run-id").fill("demo-99");
        await rPage.locator("#btn-v022-estop-confirm").click();
        await delay(180);
        const estopConfirmReqs = rMock.estopRequests.slice();

        const report = {
          afterRefreshDuringSave,
          afterPeriodicOverlap,
          serverAfterInverted,
          afterInvertedServer,
          afterDelayedOnly,
          delayedToasts,
          after409,
          afterTimeout,
          retryPostDelta: postCountAfterRetry - postCountBeforeRetry,
          afterRetry,
          afterDisconnect,
          afterReconnect,
          estopCancelReqs,
          estopReopened,
          estopConfirmReqs,
          io,
        };
        fs.writeFileSync(path.join(outDir, "a2-race.json"), JSON.stringify(report, null, 2));

        assert(afterRefreshDuringSave.activeBtn === "balanced", `A2(a) refresh during save broke state: ${JSON.stringify(afterRefreshDuringSave)}`);
        assert(afterPeriodicOverlap.activeBtn === "balanced", `A2(b) periodic overlap broke state: ${JSON.stringify(afterPeriodicOverlap)}`);
        assert(serverAfterInverted === "balanced" && afterInvertedServer.activeBtn === "balanced" && afterInvertedServer.badge.includes("均衡"), `A2(c) inverted server write mismatch: server=${serverAfterInverted}, ui=${JSON.stringify(afterInvertedServer)}`);
        assert(afterDelayedOnly.badge.includes("极限全速") && !delayedToasts.some((t) => t.includes("均衡")), `A2(d) stale balanced toast: ${JSON.stringify(delayedToasts)}`);
        assert(after409.toast.includes("409") || after409.toast.includes("busy") || after409.toast.includes("冲突") || after409.toast.includes("失败") || after409.toast.includes("均衡") || after409.activeBtn === "full", `A2(e) after409 unexpected state: ${JSON.stringify(after409)}`);
        assert(afterTimeout.activeBtn !== "balanced" || afterTimeout.badge.includes("未知") || afterTimeout.toast.includes("失败") || afterTimeout.toast.includes("超时") || afterTimeout.toast.includes("中断"), `A2(e) afterTimeout must not silently claim balanced: ${JSON.stringify(afterTimeout)}`);
        assert(postCountAfterRetry - postCountBeforeRetry >= 1 && afterRetry.activeBtn === "balanced", `A2(e) retry after timeout failed: delta=${postCountAfterRetry - postCountBeforeRetry}, ui=${JSON.stringify(afterRetry)}`);
        assert(afterDisconnect.balancedDisabled === true, "A2(e) disconnect must disable profile buttons");
        assert(afterReconnect.balancedDisabled === false && afterReconnect.activeBtn === "balanced", `A2(e) reconnect mismatch: ${JSON.stringify(afterReconnect)}`);
        assert(estopCancelReqs === 0 && estopReopened === "" && estopConfirmReqs.length === 1 && estopConfirmReqs[0].body?.confirmed === true && estopConfirmReqs[0].body?.runId === "demo-99", `A2 E-Stop check failed: ${JSON.stringify(estopConfirmReqs)}`);
        return { serverAfterInverted, afterInvertedBadge: afterInvertedServer.badge, retryPostDelta: postCountAfterRetry - postCountBeforeRetry, after409Toast: after409.toast, afterTimeoutToast: afterTimeout.toast };
      } finally {
        await ctx.close();
      }
    });

    // -------------------------------------------------------------------------
    // V2.1 A3: Hidden stops rAF + zero SVG diff + real 28px/20px auto-entry
    // -------------------------------------------------------------------------
    await runCheck(results, "A3-HIDDEN-AND-MOTION", async () => {
      const ctx = await browser.newContext({ viewport: { width: 1440, height: 920 } });
      try {
        const mPage = await ctx.newPage();
        const mMock = createMockController();
        mMock.engineOverview = {
          available: true,
          label: "Axon Pool · 在线",
          status: { ok: true, mode: "daemon", pid: 47710, writerEnabled: true, freeReadonlyIdle: 2, freeWriterIdle: 1, runningJobs: 0, queuedJobs: 0 },
          jobs: { active: [], recent: [] },
          missions: [],
          swarm: { workers: [] },
        };
        mMock.profileGetHandler = async () => ({ status: 200, body: buildProfileSnapshot("full") });
        await installInterceptors(mPage, mMock);
        await mPage.goto(`${baseUrl}/`, { waitUntil: "domcontentloaded" });
        await mPage.locator("#studio-input").waitFor({ state: "visible", timeout: 10000 });
        await mPage.waitForFunction(() => Boolean(window.SomaUI?.state?.activeSessionId === "default"), null, { timeout: 10000 });
        await mPage.evaluate(async () => {
          await window.SomaUI.refreshEngine();
          await window.SomaUI.refreshPoolV022Panel();
          window.SomaUI.handleBridgeEvent({ session_id: "default", type: "prompt_planned", reason: "a3-demo" });
        });
        await delay(300);

        const sampleHidden = async (label) => {
          await delay(260);
          return mPage.evaluate(async (lbl) => {
            const badge = document.getElementById("synoe-session-brand-badge");
            const svg = badge ? badge.querySelector("svg") : null;
            const snap = () => (svg ? Array.from(svg.querySelectorAll("*")).map((n) => `${n.getAttribute("transform")}|${n.getAttribute("r")}|${n.getAttribute("opacity")}|${n.getAttribute("d")}`).join(";") : "");
            const s1 = snap();
            await new Promise((r) => setTimeout(r, 270));
            const s2 = snap();
            const rect = svg ? svg.getBoundingClientRect() : { width: 0, height: 0 };
            const statusEl = badge ? badge.querySelector(".synoe-badge-status") : null;
            return {
              label: lbl,
              state: window.SomaUI.BrandMotion.getState(),
              svgWidth: Math.round(rect.width),
              svgHeight: Math.round(rect.height),
              svgChanged: s1 !== s2,
              statusVisible: statusEl ? getComputedStyle(statusEl).display !== "none" && statusEl.getBoundingClientRect().width > 0 : false,
              statusText: statusEl ? (statusEl.textContent || "").trim() : "",
            };
          }, label);
        };

        const visibleDesktop = await sampleHidden("studio-1440x920");
        await mPage.keyboard.press("Control+Shift+T");
        const inGeek = await sampleHidden("geek");
        await mPage.keyboard.press("Control+Shift+T");
        await mPage.locator("#nav-tools").click();
        const inWorkspace = await sampleHidden("workspace");
        await mPage.locator("#nav-dispatch").click();
        const inCompute = await sampleHidden("compute");
        await mPage.locator("#nav-chat").click();
        const backVisible = await sampleHidden("back-studio");

        // 20 rapid switches: loop count must never exceed 1.
        let maxLoopDuringRapid = 0;
        for (let i = 0; i < 20; i += 1) {
          await mPage.locator(i % 2 === 0 ? "#nav-tools" : "#nav-chat").click();
          const st = await mPage.evaluate(() => window.SomaUI.BrandMotion.getState());
          if (st.activeLoopCount > maxLoopDuringRapid) maxLoopDuringRapid = st.activeLoopCount;
        }
        await mPage.locator("#nav-chat").click();
        await delay(180);
        const afterRapid = await sampleHidden("after-20-rapid");

        // Real product auto-entry 20px small icon at 848x600 (NO setSizeMode call!).
        await mPage.setViewportSize({ width: 848, height: 600 });
        await delay(250);
        const realNarrowAuto = await sampleHidden("auto-848x600");

        const report = {
          scope: "real-product",
          visibleDesktop,
          inGeek,
          inWorkspace,
          inCompute,
          backVisible,
          maxLoopDuringRapid,
          afterRapid,
          realNarrowAuto,
        };
        fs.writeFileSync(path.join(outDir, "a3-hidden-motion.json"), JSON.stringify(report, null, 2));

        assert(inGeek.state.activeLoopCount === 0 && !inGeek.svgChanged, `A3 Geek still animating: ${JSON.stringify(inGeek)}`);
        assert(inWorkspace.state.activeLoopCount === 0 && !inWorkspace.svgChanged, `A3 Workspace still animating: ${JSON.stringify(inWorkspace)}`);
        assert(inCompute.state.activeLoopCount === 0 && !inCompute.svgChanged, `A3 Compute still animating: ${JSON.stringify(inCompute)}`);
        assert(backVisible.state.activeLoopCount === 1, `A3 return to Studio expected 1 loop: ${JSON.stringify(backVisible)}`);
        assert(maxLoopDuringRapid <= 1 && afterRapid.state.activeLoopCount === 1, `A3 rapid switch loop leak: max=${maxLoopDuringRapid}, after=${afterRapid.state.activeLoopCount}`);
        assert(Math.abs(visibleDesktop.svgWidth - 28) <= 2, `A3 desktop expected 28px real icon, got ${visibleDesktop.svgWidth}`);
        assert(Math.abs(realNarrowAuto.svgWidth - 20) <= 2, `A3 848x600 expected auto 20px real icon (without setSizeMode), got ${realNarrowAuto.svgWidth}`);
        assert(realNarrowAuto.statusVisible, `A3 848x600 .synoe-badge-status must stay visible/readable`);
        return { desktopPx: visibleDesktop.svgWidth, narrowAutoPx: realNarrowAuto.svgWidth, maxLoopDuringRapid };
      } finally {
        await ctx.close();
      }
    });

    // -------------------------------------------------------------------------
    // V2.1 B1: Production appendFeed 10-round reading anchor (drift <= 4 CSS px)
    // -------------------------------------------------------------------------
    await runCheck(results, "B1-READING-10X", async () => {
      const ctx = await browser.newContext({ viewport: { width: 1440, height: 920 } });
      try {
        const bPage = await ctx.newPage();
        const bMock = createMockController();
        await installInterceptors(bPage, bMock);
        await bPage.goto(`${baseUrl}/`, { waitUntil: "domcontentloaded" });
        await bPage.locator("#studio-input").waitFor({ state: "visible", timeout: 10000 });
        await bPage.waitForFunction(() => Boolean(window.SomaUI?.state?.activeSessionId === "default" && window.SomaUI?.state?.activeDetail), null, { timeout: 10000 });
        await delay(300);
        await bPage.evaluate(() => {
          for (let i = 0; i < 32; i += 1) {
            window.SomaUI.appendFeed("turn", `对话 ${i}`, `滚动定位测试 ${i} 示例内容。`.repeat(50), []);
          }
        });
        await delay(900);
        const measure = () => bPage.evaluate(() => {
          const s = document.getElementById("event-stream");
          const b = s.getBoundingClientRect();
          const a = Array.from(s.querySelectorAll(".feed-body")).find((x) => x.getBoundingClientRect().bottom > b.top + 16);
          return {
            scrollTop: s.scrollTop,
            scrollHeight: s.scrollHeight,
            clientHeight: s.clientHeight,
            firstText: a ? a.textContent.slice(0, 14) : "",
            offsetPx: a ? Number((a.getBoundingClientRect().top - b.top).toFixed(2)) : null,
          };
        });
        await bPage.evaluate(() => {
          const s = document.getElementById("event-stream");
          if (typeof s.scrollTo === "function") {
            s.scrollTo({ top: 420, behavior: "instant" });
          } else {
            s.scrollTop = 420;
          }
        });
        await delay(400);
        const before = await measure();
        assert(before.scrollHeight > before.clientHeight + 500, `B1 stream not scrollable: ${JSON.stringify(before)}`);
        assert(before.scrollTop >= 380 && before.scrollTop <= 460, `B1 initial scrollTop rejected (must be ~420, not 0->0): ${JSON.stringify(before)}`);

        // Append item #33 while anchored mid-feed.
        await bPage.evaluate(() => {
          window.SomaUI.appendFeed("turn", "对话 32", "末条新增内容，不应抢走阅读位置。", []);
        });
        await delay(350);
        const afterAppend = await measure();

        const rounds = [];
        for (let i = 0; i < 10; i += 1) {
          await bPage.locator("#nav-tools").click();
          await bPage.waitForSelector("#pane-tools.is-active", { timeout: 5000 });
          await bPage.locator("#nav-dispatch").click();
          await bPage.waitForSelector("#pane-dispatch.is-active", { timeout: 5000 });
          await bPage.locator("#nav-chat").click();
          await delay(350);
          rounds.push(await measure());
        }
        await bPage.screenshot({ path: path.join(outDir, "b1-reading-10x.png") });
        const last = rounds[rounds.length - 1];
        const driftPx = Math.abs((last.offsetPx ?? 0) - (before.offsetPx ?? 0));
        const maxRoundDrift = Math.max(...rounds.map((r) => Math.abs((r.offsetPx ?? 0) - (before.offsetPx ?? 0))));

        // Right-rail open/close reflow check keeps card anchored.
        await bPage.evaluate(() => window.SomaUI?.setCompanionOpen && window.SomaUI.setCompanionOpen(true));
        await delay(200);
        const railOpen = await measure();
        await bPage.evaluate(() => window.SomaUI?.setCompanionOpen && window.SomaUI.setCompanionOpen(false));
        await delay(200);
        const railClosed = await measure();

        // Bottom auto-follow check: settle content-visibility expansion in a short loop until truly at bottom.
        for (let attempt = 0; attempt < 5; attempt += 1) {
          await bPage.evaluate(() => {
            const s = document.getElementById("event-stream");
            if (s) s.scrollTo({ top: s.scrollHeight, behavior: "instant" });
            if (window.SomaUI?.markUserScrolledChat) window.SomaUI.markUserScrolledChat();
            if (window.SomaUI?.saveChatReadingAnchor) window.SomaUI.saveChatReadingAnchor("default");
          });
          await delay(140);
          const g = await bPage.evaluate(() => {
            const s = document.getElementById("event-stream");
            return s ? Math.round(s.scrollHeight - s.clientHeight - s.scrollTop) : 999;
          });
          if (g <= 16) break;
        }
        await bPage.evaluate(() => {
          window.SomaUI.appendFeed("turn", "对话 33", "底部自动跟随验证条目。", []);
        });
        await delay(250);
        const bottomAfter = await bPage.evaluate(() => {
          const s = document.getElementById("event-stream");
          return s ? { gap: Math.round(s.scrollHeight - s.clientHeight - s.scrollTop) } : { gap: 999 };
        });

        const report = { before, afterAppend, rounds, driftPx, maxRoundDrift, railOpen, railClosed, bottomAfter };
        fs.writeFileSync(path.join(outDir, "b1-reading.json"), JSON.stringify(report, null, 2));
        assert(last.firstText === before.firstText, `B1 first visible card shifted: before=${before.firstText}, after=${last.firstText}`);
        assert(maxRoundDrift <= 4, `B1 cumulative reading drift exceeded 4px: max=${maxRoundDrift}px (before=${before.offsetPx}, last=${last.offsetPx})`);
        assert(railClosed.firstText === before.firstText, `B1 right-rail toggle lost anchor: before=${before.firstText}, after=${railClosed.firstText}`);
        assert(bottomAfter.gap <= 16, `B1 bottom auto-follow failed: gap=${bottomAfter.gap}`);
        return { firstText: before.firstText, maxRoundDrift, bottomGap: bottomAfter.gap };
      } finally {
        await ctx.close();
      }
    });

    // -------------------------------------------------------------------------
    // V2.1 B2: Online workers=[] compact empty & no duplicate "未连接" copy
    // -------------------------------------------------------------------------
    await runCheck(results, "B2-EMPTY-AND-COPY", async () => {
      const ctx = await browser.newContext({ viewport: { width: 1440, height: 920 } });
      try {
        const ePage = await ctx.newPage();
        const eMock = createMockController();
        await installInterceptors(ePage, eMock);
        await ePage.goto(`${baseUrl}/`, { waitUntil: "domcontentloaded" });
        await ePage.locator("#studio-input").waitFor({ state: "visible", timeout: 10000 });
        await ePage.waitForFunction(() => Boolean(window.SomaUI?.state?.activeSessionId === "default"), null, { timeout: 10000 });

        // Offline idle header badge must NOT repeat "未连接" consecutively.
        eMock.engineOverview = { available: false, status: null };
        await ePage.evaluate(() => window.SomaUI.refreshEngine());
        await delay(150);
        const offlineBadgeText = await ePage.evaluate(() => (document.getElementById("synoe-session-brand-badge")?.textContent || "").trim());

        // Online with workers=[] must collapse to 1-line compact empty without 0% or 待处理: 0 / 已停止: 0.
        eMock.engineOverview = {
          available: true,
          label: "Axon Pool · 空闲",
          status: { ok: true, mode: "daemon", pid: 47710, writerEnabled: true, freeReadonlyIdle: 2, freeWriterIdle: 1, runningJobs: 0, queuedJobs: 0 },
          jobs: { active: [], recent: [] },
          missions: [],
          swarm: { workers: [] },
        };
        await ePage.locator("#nav-dispatch").click();
        await ePage.waitForSelector("#pane-dispatch.is-active", { timeout: 5000 });
        await ePage.evaluate(() => window.SomaUI.refreshEngine());
        await delay(180);
        const emptyInfo = await ePage.evaluate(() => {
          const card = document.getElementById("swarm-projection-card");
          const pct = document.getElementById("swarm-prog-pct");
          const nh = document.getElementById("swarm-needs-human-count");
          const st = document.getElementById("swarm-stopped-count");
          const vis = (el) => Boolean(el && getComputedStyle(el).display !== "none" && el.getBoundingClientRect().width > 0);
          return {
            compactEmpty: Boolean(card?.classList.contains("is-compact-empty")),
            swarmState: card?.dataset?.swarmState || "",
            pctVisible: vis(pct),
            nhVisible: vis(nh),
            stVisible: vis(st),
            text: (card?.textContent || "").replace(/\s+/g, " ").trim(),
          };
        });
        await ePage.screenshot({ path: path.join(outDir, "b2-empty.png") });
        const report = { offlineBadgeText, emptyInfo };
        fs.writeFileSync(path.join(outDir, "b2-empty.json"), JSON.stringify(report, null, 2));

        const dupDisconnected = /未连接\s*[·・/\-\s]*未连接/.test(offlineBadgeText);
        assert(!dupDisconnected, `B2 offline badge repeats 未连接 consecutively: ${offlineBadgeText}`);
        assert(emptyInfo.compactEmpty, `B2 online workers=[] must use .is-compact-empty: ${JSON.stringify(emptyInfo)}`);
        assert(!emptyInfo.pctVisible && !emptyInfo.nhVisible && !emptyInfo.stVisible, `B2 online workers=[] must hide 0% / 待处理:0 / 已停止:0: ${JSON.stringify(emptyInfo)}`);
        return report;
      } finally {
        await ctx.close();
      }
    });

    // -------------------------------------------------------------------------
    // V2.2 P0-1: Steer / queue / retry ownership across sessions
    // -------------------------------------------------------------------------
    await runCheck(results, "V22-P0-1-STEER-QUEUE", async () => {
      const ctx = await browser.newContext({ viewport: { width: 1440, height: 920 } });
      const io = [];
      const t0 = Date.now();
      const stamp = (...a) => io.push([Date.now() - t0, ...a]);
      try {
        const sPage = await ctx.newPage();
        const sMock = createMockController();
        sMock.sessions = [
          { session_id: "default", title: "会话 A（default）", model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio", workspace_root: "D:/Demo/Synoe", updated_at_ms: Date.now(), record_count: 2 },
          { session_id: "demo-1", title: "会话 B（demo-1）", model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio", workspace_root: "D:/Demo/Synoe", updated_at_ms: Date.now() - 1000, record_count: 2 },
          { session_id: "demo-2", title: "会话 C（demo-2）", model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio", workspace_root: "D:/Demo/Synoe", updated_at_ms: Date.now() - 2000, record_count: 2 },
        ];
        let cancelMode = "false"; // false | true | error | timeout
        let cancelDelayMs = 1800;
        let attachDelayMs = 40;
        let attachStatus = 200;
        const turnHits = [];
        await installInterceptors(sPage, sMock);
        await sPage.route("**/v1/gateway", (route) => {
          if (route.request().method().toUpperCase() !== "GET") return route.fallback();
          return jsonResponse(route, {
            configured: true,
            has_auth: true,
            provider_id: "axon-local",
            api_format: "openai_compatible",
            endpoint_url: "http://127.0.0.1:11434/v1",
            default_model: "axon-default",
          });
        });
        await sPage.route("**/v1/sessions/**", async (route) => {
          const req = route.request();
          const url = new URL(req.url());
          const pathname = url.pathname;
          const method = req.method().toUpperCase();
          if (method === "POST" && pathname.endsWith("/turns")) {
            const body = req.postDataJSON() || {};
            const m = pathname.match(/\/v1\/sessions\/([^/]+)\/turns$/);
            const sid = m ? decodeURIComponent(m[1]) : "";
            const hit = { at: Date.now() - t0, sid, pathname, content: body.content || "", attachment_ids: body.attachment_ids || [] };
            turnHits.push(hit);
            stamp("turn", hit);
            return jsonResponse(route, { ok: true });
          }
          if (method === "POST" && pathname.endsWith("/cancel")) {
            stamp("cancel-start", pathname, cancelMode);
            if (cancelMode === "timeout") return route.abort("timedout");
            await delay(cancelDelayMs);
            if (cancelMode === "error") return jsonResponse(route, { error: "cancel failed" }, 500);
            const cancelled = cancelMode === "true";
            stamp("cancel-end", pathname, cancelled);
            return jsonResponse(route, { ok: true, cancelled });
          }
          if (method === "POST" && (pathname.endsWith("/attach") || pathname.endsWith("/clients/attach"))) {
            const m = pathname.match(/\/v1\/sessions\/([^/]+)\//);
            const sid = m ? decodeURIComponent(m[1]) : "";
            if (sid === "demo-1" && attachDelayMs > 0) await delay(attachDelayMs);
            if (sid === "demo-1" && attachStatus !== 200) return jsonResponse(route, { error: "attach fail" }, attachStatus);
            const found = sMock.sessions.find((x) => x.session_id === sid) || { session_id: sid, title: sid, model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio" };
            return jsonResponse(route, {
              summary: { ...found, mode: "cold_start", confirmed_watermark: null, attached_clients: [] },
              real_billed_receipts: 0,
              simulated_receipts: 0,
              pending_approvals: [],
              records: [],
            });
          }
          return route.fallback();
        });

        await sPage.goto(`${baseUrl}/`, { waitUntil: "domcontentloaded" });
        await sPage.locator("#studio-input").waitFor({ state: "visible", timeout: 10000 });
        await sPage.waitForFunction(() => Boolean(window.SomaUI?.state?.activeSessionId === "default"), null, { timeout: 10000 });
        await delay(180);
        const sel = async (sid) => {
          await sPage.locator(`.session-item[title*="(${sid})"]`).first().click();
          await sPage.waitForFunction((target) => window.SomaUI?.state?.activeSessionId === target, sid, { timeout: 5000 });
          await delay(180);
          stamp("selected", sid);
        };

        // Scenario 1 (core repro from steerUI.part): A running -> queue msg -> 立即纠偏 (1800ms cancel->false) -> switch to B -> must NOT send A's msg to B!
        cancelMode = "false";
        cancelDelayMs = 1800;
        await sPage.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "prompt_planned" }));
        await sPage.fill("#studio-input", "仅属于 A 的纠偏消息");
        await sPage.press("#studio-input", "Enter");
        await delay(250);
        await sPage.getByRole("button", { name: "立即纠偏", exact: true }).first().click();
        await delay(160);
        await sel("demo-1");
        await delay(2000);
        await sPage.screenshot({ path: path.join(outDir, "v22-p0-1-steer.png") });
        const wrongToB = turnHits.filter((h) => h.sid !== "default" && h.content.includes("仅属于 A 的纠偏消息"));

        // Switch back to A: verify item preserved in A's queue and never lost.
        await sel("default");
        const aQueueAfterReturn = await sPage.evaluate(() => {
          const q = window.SomaUI?.state?.queuedMessages;
          const items = q instanceof Map ? (q.get("default") || []) : [];
          return items.map((x) => x.text);
        });

        // Scenario 2: cancel->true + duplicate turn_cancelled while staying on A -> sent at most once.
        cancelMode = "true";
        cancelDelayMs = 120;
        const turnsBeforeSame = turnHits.length;
        await sPage.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "prompt_planned" }));
        await sPage.fill("#studio-input", "同会话唯一纠偏");
        await sPage.press("#studio-input", "Enter");
        await delay(150);
        await sPage.getByRole("button", { name: "立即纠偏", exact: true }).last().click();
        await delay(220);
        await sPage.evaluate(() => {
          window.SomaUI.handleBridgeEvent({ session_id: "default", type: "turn_cancelled" });
          window.SomaUI.handleBridgeEvent({ session_id: "default", type: "turn_cancelled" });
        });
        await delay(300);
        const sameHits = turnHits.slice(turnsBeforeSame).filter((h) => h.content.includes("同会话唯一纠偏"));

        // Scenario 3: cancel error (500) + A->B->C isolation.
        cancelMode = "error";
        cancelDelayMs = 200;
        await sPage.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "prompt_planned" }));
        await sPage.fill("#studio-input", "错误后仅属于A");
        await sPage.press("#studio-input", "Enter");
        await delay(120);
        await sPage.getByRole("button", { name: "立即纠偏", exact: true }).last().click();
        await delay(40);
        await sel("demo-1");
        await sel("demo-2");
        await delay(350);
        const wrongToC = turnHits.filter((h) => h.sid !== "default" && h.content.includes("错误后仅属于A"));

        const report = { wrongToB, wrongToC, aQueueAfterReturn, sameHitsCount: sameHits.length, turnHits, io };
        fs.writeFileSync(path.join(outDir, "v22-p0-1-steer.json"), JSON.stringify(report, null, 2));
        assert(wrongToB.length === 0, `V22-P0-1: A's steer leaked to B: ${JSON.stringify(wrongToB)}`);
        assert(wrongToC.length === 0, `V22-P0-1: A's steer leaked to C: ${JSON.stringify(wrongToC)}`);
        assert(sameHits.length === 1, `V22-P0-1: expected exact 1 same-session steer submit, got ${sameHits.length}`);
        return { wrongToB: wrongToB.length, wrongToC: wrongToC.length, aQueuePreserved: aQueueAfterReturn.length, sameHits: sameHits.length };
      } finally {
        await ctx.close();
      }
    });

    // -------------------------------------------------------------------------
    // V2.2 P0-2: Image / screenshot / text attachments bound strictly to origin session
    // -------------------------------------------------------------------------
    await runCheck(results, "V22-P0-2-ATTACHMENTS", async () => {
      const ctx = await browser.newContext({ viewport: { width: 1440, height: 920 } });
      const io = [];
      const t0 = Date.now();
      const stamp = (...a) => io.push([Date.now() - t0, ...a]);
      const TINY_PNG = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=", "base64");
      try {
        const iPage = await ctx.newPage();
        const iMock = createMockController();
        iMock.sessions = [
          { session_id: "default", title: "会话 A（default）", model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio", workspace_root: "D:/Demo/Synoe", updated_at_ms: Date.now(), record_count: 2 },
          { session_id: "demo-1", title: "会话 B（demo-1）", model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio", workspace_root: "D:/Demo/Synoe", updated_at_ms: Date.now() - 1000, record_count: 2 },
        ];
        const turnHits = [];
        let uploadCount = 0;
        let delayNextUploadMs = 1750;
        await installInterceptors(iPage, iMock);
        await iPage.route("**/v1/gateway", (route) => {
          if (route.request().method().toUpperCase() !== "GET") return route.fallback();
          return jsonResponse(route, {
            configured: true,
            has_auth: true,
            provider_id: "axon-local",
            api_format: "openai_compatible",
            endpoint_url: "http://127.0.0.1:11434/v1",
            default_model: "axon-default",
          });
        });
        await iPage.route("**/v1/sessions/*/turns", async (route) => {
          const req = route.request();
          const body = req.postDataJSON() || {};
          const m = new URL(req.url()).pathname.match(/\/v1\/sessions\/([^/]+)\/turns$/);
          const sid = m ? decodeURIComponent(m[1]) : "";
          const hit = { at: Date.now() - t0, sid, content: body.content || "", attachment_ids: body.attachment_ids || [] };
          turnHits.push(hit);
          stamp("turn", hit);
          return jsonResponse(route, { ok: true });
        });
        await iPage.route("**/v1/attachments", async (route) => {
          if (route.request().method().toUpperCase() !== "POST") return route.fallback();
          uploadCount += 1;
          const id = uploadCount === 1 ? "from-A" : `att-${uploadCount}`;
          const ms = delayNextUploadMs;
          stamp("upload-start", id, ms);
          if (ms > 0) await delay(ms);
          stamp("upload-end", id);
          return jsonResponse(route, { id, filename: `${id}.png`, media_type: "image/png", data_url: `data:image/png;base64,${TINY_PNG.toString("base64")}` });
        });
        await iPage.route("**/v1/attachments/*", async (route) => {
          const id = new URL(route.request().url()).pathname.split("/").pop();
          return jsonResponse(route, { id, filename: `${id}.png`, media_type: "image/png", data_url: `data:image/png;base64,${TINY_PNG.toString("base64")}` });
        });
        await iPage.route("**/desktop/capture-screenshot", async (route) => {
          stamp("capture-start");
          await delay(900);
          stamp("capture-end");
          return jsonResponse(route, { id: "shot-from-A", filename: "shot.png", media_type: "image/png", data_url: `data:image/png;base64,${TINY_PNG.toString("base64")}` });
        });

        await iPage.goto(`${baseUrl}/`, { waitUntil: "domcontentloaded" });
        await iPage.locator("#studio-input").waitFor({ state: "visible", timeout: 10000 });
        await iPage.waitForFunction(() => Boolean(window.SomaUI?.state?.activeSessionId === "default"), null, { timeout: 10000 });
        await delay(180);
        const sel = async (sid) => {
          await iPage.locator(`.session-item[title*="(${sid})"]`).first().click();
          await iPage.waitForFunction((target) => window.SomaUI?.state?.activeSessionId === target, sid, { timeout: 5000 });
          await delay(180);
        };

        // Core repro (imageLate.part): A selects demo.png (1750ms delayed upload) -> switch to B -> B sends own prompt -> must NOT contain from-A!
        await iPage.fill("#studio-input", "只给 A 的草稿");
        await iPage.setInputFiles("#composer-attachment-input", { name: "demo.png", mimeType: "image/png", buffer: TINY_PNG });
        await delay(180);
        await sel("demo-1");
        await delay(1900);
        const bStateAfterLate = await iPage.evaluate(() => ({
          session: window.SomaUI?.state?.activeSessionId,
          stagedIds: (window.SomaUI?.state?.stagedAttachments || []).map((a) => a.id),
          imgCount: document.querySelectorAll("#composer-attachments img").length,
        }));
        await iPage.screenshot({ path: path.join(outDir, "v22-p0-2-attachments.png") });
        await iPage.fill("#studio-input", "B 自己的问题");
        await iPage.locator("#btn-studio-send").click();
        await delay(250);
        const bTurn = turnHits.find((h) => h.sid === "demo-1" && h.content.includes("B 自己的问题"));

        // Clear/no-resurrect check on A: trigger delayed upload, clear before arrival, verify not resurrected.
        await sel("default");
        const aIdsOnReturn = await iPage.evaluate(() => (window.SomaUI?.state?.stagedAttachments || []).map((a) => a.id));
        delayNextUploadMs = 600;
        await iPage.setInputFiles("#composer-attachment-input", { name: "clear-me.png", mimeType: "image/png", buffer: TINY_PNG });
        await delay(80);
        await iPage.evaluate(() => window.SomaUI?.clearStagedAttachments && window.SomaUI.clearStagedAttachments("default"));
        await delay(750);
        const aIdsAfterClear = await iPage.evaluate(() => (window.SomaUI?.state?.stagedAttachments || []).map((a) => a.id));

        const report = { bStateAfterLate, bTurn, aIdsOnReturn, aIdsAfterClear, turnHits, io };
        fs.writeFileSync(path.join(outDir, "v22-p0-2-attachments.json"), JSON.stringify(report, null, 2));

        assert(!bStateAfterLate.stagedIds.includes("from-A") && bStateAfterLate.imgCount === 0, `V22-P0-2: late A attachment leaked into B UI: ${JSON.stringify(bStateAfterLate)}`);
        assert(Boolean(bTurn) && !bTurn.attachment_ids.includes("from-A"), `V22-P0-2: B turn missing or carried from-A attachment: ${JSON.stringify(bTurn)}`);
        assert(!aIdsAfterClear.includes("att-2"), `V22-P0-2: cleared attachment resurrected: ${JSON.stringify(aIdsAfterClear)}`);
        return { bImgCount: bStateAfterLate.imgCount, bAttachments: bTurn ? bTurn.attachment_ids : [], aRecovered: aIdsOnReturn };
      } finally {
        await ctx.close();
      }
    });

    // -------------------------------------------------------------------------
    // V2.2 P0-3: Real HTTP EventSource SSE stays live after cancelled switch / 503 fail
    // -------------------------------------------------------------------------
    await runCheck(results, "V22-P0-3-REAL-SSE", async () => {
      const runSseScenario = async (scenario) => {
        const ctx = await browser.newContext({ viewport: { width: 1440, height: 920 } });
        let activeRes = null;
        let attempts = 0;
        const sseServer = http.createServer((req, res) => {
          activeRes = res;
          res.writeHead(200, {
            "Content-Type": "text/event-stream",
            "Cache-Control": "no-store",
            Connection: "keep-alive",
            "Access-Control-Allow-Origin": new URL(baseUrl).origin,
          });
          res.write(":ready\n\n");
        });
        await new Promise((r) => sseServer.listen(0, "127.0.0.1", r));
        try {
          const ePage = await ctx.newPage();
          const eMock = createMockController();
          eMock.sessions = [
            { session_id: "default", title: "会话 A（default）", model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio", workspace_root: "D:/Demo/Synoe", updated_at_ms: Date.now(), record_count: 2 },
            { session_id: "demo-1", title: "会话 B（demo-1）", model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio", workspace_root: "D:/Demo/Synoe", updated_at_ms: Date.now() - 1000, record_count: 2 },
          ];
          eMock.engineOverview = {
            available: true,
            label: "Axon Pool · 在线",
            status: { ok: true, mode: "daemon", pid: 47710, writerEnabled: true, freeReadonlyIdle: 2, freeWriterIdle: 1, runningJobs: 0, queuedJobs: 0 },
            jobs: { active: [], recent: [] },
            missions: [],
            swarm: { workers: [] },
          };
          await installInterceptors(ePage, eMock);
          await ePage.route(/\/v1\/sessions\/default\/events(\?|$)/, async (route) => {
            attempts += 1;
            return route.continue({ url: `http://127.0.0.1:${sseServer.address().port}/events` });
          });
          await ePage.route("**/v1/sessions/demo-1/attach", async (route) => {
            await delay(980);
            if (scenario === "back") {
              const found = eMock.sessions.find((s) => s.session_id === "demo-1");
              return jsonResponse(route, { summary: { ...found, mode: "cold_start", confirmed_watermark: null, attached_clients: [] }, real_billed_receipts: 0, simulated_receipts: 0, pending_approvals: [], records: [] });
            }
            return jsonResponse(route, { error: "offline" }, 503);
          });

          await ePage.goto(`${baseUrl}/`, { waitUntil: "domcontentloaded" });
          await ePage.locator("#studio-input").waitFor({ state: "visible", timeout: 10000 });
          await ePage.waitForFunction(() => Boolean(window.SomaUI?.state?.activeSessionId === "default" && window.SomaUI?.state?.sse), null, { timeout: 10000 });
          await delay(300);
          if (!activeRes) throw new Error(`${scenario}: live SSE server did not receive EventSource connection`);

          const emit = (id, payload) => {
            activeRes.write(`id: ${id}\nevent: bridge\ndata: ${JSON.stringify({ ...payload, session_id: "default" })}\n\n`);
          };
          emit(70, { type: "prompt_planned" });
          await delay(200);

          if (scenario !== "control") {
            await ePage.locator('.session-item[title*="(demo-1)"]').first().click();
            await delay(150);
            if (scenario === "back") {
              await ePage.locator('.session-item[title*="(default)"]').first().click();
            }
            await delay(1100);
          }

          emit(72, { type: "approval_requested", approval: { approval_id: "sse-ap", session_id: "default", call: { tool_name: "demo_sse", arguments: {} } } });
          await delay(350);
          const after72 = await ePage.evaluate(() => ({
            session: window.SomaUI?.state?.activeSessionId,
            seen: Number(window.SomaUI?.state?.lastSseEventIdBySession?.get("default") || 0),
            approvals: window.SomaUI?.state?.pendingApprovals?.size || 0,
            loops: window.SomaUI?.BrandMotion?.getState()?.activeLoopCount ?? -1,
          }));
          if (scenario === "back") {
            await ePage.screenshot({ path: path.join(outDir, "v22-p0-3-sse.png") });
          }

          emit(73, { type: "approval_resolved", approval_id: "sse-ap", approved: true });
          await delay(200);
          emit(74, { type: "turn_cancelled" });
          await delay(350);
          const after74 = await ePage.evaluate(() => ({
            seen: Number(window.SomaUI?.state?.lastSseEventIdBySession?.get("default") || 0),
            approvals: window.SomaUI?.state?.pendingApprovals?.size || 0,
            abortHidden: Boolean(document.getElementById("btn-studio-abort")?.classList.contains("is-hidden")),
            loops: window.SomaUI?.BrandMotion?.getState()?.activeLoopCount ?? -1,
          }));
          return { scenario, attempts, after72, after74 };
        } finally {
          sseServer.closeAllConnections();
          sseServer.close();
          await ctx.close();
        }
      };

      const control = await runSseScenario("control");
      const back = await runSseScenario("back");
      const fail = await runSseScenario("fail");
      const report = { control, back, fail };
      fs.writeFileSync(path.join(outDir, "v22-p0-3-sse.json"), JSON.stringify(report, null, 2));

      for (const r of [control, back, fail]) {
        assert(r.after72.seen >= 72 && r.after72.approvals === 1 && r.after72.loops === 0, `V22-P0-3 ${r.scenario} event 72 failed: ${JSON.stringify(r.after72)}`);
        assert(r.after74.seen >= 74 && r.after74.approvals === 0 && r.after74.loops === 0 && r.after74.abortHidden, `V22-P0-3 ${r.scenario} event 74 failed: ${JSON.stringify(r.after74)}`);
      }
      return { controlSeen: control.after74.seen, backSeen: back.after74.seen, failSeen: fail.after74.seen };
    });

    // -------------------------------------------------------------------------
    // V2.2 P1-1: Old 409 delayed reconcile GET must NOT overwrite newer success toast
    // -------------------------------------------------------------------------
    await runCheck(results, "V22-P1-1-OLD409-TOAST", async () => {
      const ctx = await browser.newContext({ viewport: { width: 1440, height: 920 } });
      try {
        const tPage = await ctx.newPage();
        const tMock = createMockController();
        tMock.engineOverview = {
          available: true,
          label: "Axon Pool · 在线",
          status: { ok: true, mode: "daemon", pid: 47710, writerEnabled: true, freeReadonlyIdle: 2, freeWriterIdle: 1, runningJobs: 0, queuedJobs: 0 },
          jobs: { active: [], recent: [] },
          missions: [],
          swarm: { workers: [] },
        };
        let truth = "light";
        let delayNextGet = false;
        const io = [];
        const t0 = Date.now();
        tMock.profileGetHandler = async () => {
          io.push([Date.now() - t0, "GET", truth]);
          if (delayNextGet) {
            delayNextGet = false;
            await delay(1100);
          }
          io.push([Date.now() - t0, "GET-return", truth]);
          return { status: 200, body: buildProfileSnapshot(truth) };
        };
        tMock.profileHandler = async (body) => {
          const mode = (body && body.profile) || "light";
          io.push([Date.now() - t0, "POST", mode]);
          if (mode === "balanced") {
            return { status: 409, body: { message: "old-balanced-409" } };
          }
          truth = mode;
          io.push([Date.now() - t0, "POST-saved", truth]);
          return { status: 200, body: buildProfileSnapshot(truth) };
        };
        await installInterceptors(tPage, tMock);
        lastActivePage = tPage;
        await tPage.goto(`${baseUrl}/`, { waitUntil: "domcontentloaded" });
        await waitPageReady(tPage);
        await tPage.locator("#nav-dispatch").click();
        await tPage.waitForSelector("#pane-dispatch.is-active", { timeout: 5000 });
        await tPage.evaluate(async () => {
          await window.SomaUI.refreshEngine();
          if (typeof window.SomaUI.refreshPoolV022Panel === "function") {
            await window.SomaUI.refreshPoolV022Panel();
          }
        });
        await tPage.locator('[data-v022-profile="balanced"]').waitFor({ state: "visible", timeout: 8000 });
        await tPage.locator('[data-v022-profile="full"]').waitFor({ state: "visible", timeout: 8000 });
        await delay(200);

        await tPage.evaluate(() => {
          window.__p11Toasts = [];
          const el = document.getElementById("studio-toast");
          if (!el) return;
          new MutationObserver(() => {
            const txt = (el.textContent || "").trim();
            if (txt) window.__p11Toasts.push(txt);
          }).observe(el, { childList: true, characterData: true, subtree: true });
        });

        delayNextGet = true;
        await clickStable(tPage.locator('[data-v022-profile="balanced"]'));
        await delay(250);
        await clickStable(tPage.locator('[data-v022-profile="full"]'));
        await delay(1150);
        await tPage.screenshot({ path: path.join(outDir, "v22-p1-1-toast.png") });
        const toastSeq = await tPage.evaluate(() => window.__p11Toasts || []);
        const finalUi = await tPage.evaluate(() => ({
          badge: document.getElementById("v022-profile-current")?.textContent?.trim() || "",
          toast: document.getElementById("studio-toast")?.textContent?.trim() || "",
          motionTier: window.SomaUI?.BrandMotion?.getState()?.tier || null,
        }));
        const fullIdx = toastSeq.findIndex((t) => t.includes("极限全速"));
        const stale409AfterFull = fullIdx >= 0 ? toastSeq.slice(fullIdx + 1).filter((t) => t.includes("409") || t.includes("old-balanced") || t.includes("均衡")) : [];

        const report = { toastSeq, finalUi, stale409AfterFull, truth, io };
        fs.writeFileSync(path.join(outDir, "v22-p1-1-toast.json"), JSON.stringify(report, null, 2));
        assert(finalUi.badge.includes("极限全速") && finalUi.motionTier === "full", `V22-P1-1 final UI mismatch: ${JSON.stringify(finalUi)}`);
        assert(stale409AfterFull.length === 0, `V22-P1-1 stale 409 toast appeared after full success: ${JSON.stringify(stale409AfterFull)}`);
        return { toastSeq, finalBadge: finalUi.badge };
      } finally {
        await ctx.close();
      }
    });

    // -------------------------------------------------------------------------
    // V2.3 P0-1: Whole-batch attachments strictly bound to origin session & draft
    // -------------------------------------------------------------------------
    await runCheck(results, "V23-P0-1-BATCH-ATTACHMENTS", async () => {
      const TINY_PNG = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=", "base64");
      const TINY_B64 = TINY_PNG.toString("base64");
      const mkSessions = () => [
        { session_id: "default", title: "会话 A（default）", model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio", workspace_root: "D:/Demo/Synoe", updated_at_ms: Date.now(), record_count: 2 },
        { session_id: "demo-1", title: "会话 B（demo-1）", model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio", workspace_root: "D:/Demo/Synoe", updated_at_ms: Date.now() - 1000, record_count: 2 },
        { session_id: "demo-2", title: "会话 C（demo-2）", model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio", workspace_root: "D:/Demo/Synoe", updated_at_ms: Date.now() - 2000, record_count: 2 },
      ];
      const runBatchScenario = async (kind) => {
        const ctx = await browser.newContext({ viewport: { width: 1440, height: 920 } });
        const io = [];
        const turnHits = [];
        const t0 = Date.now();
        const stamp = (...a) => io.push([Date.now() - t0, ...a]);
        let failOnce = kind === "failRetry";
        try {
          const bPage = await ctx.newPage();
          const bMock = createMockController();
          bMock.sessions = mkSessions();
          await installInterceptors(bPage, bMock);
          await bPage.route("**/v1/gateway", (route) => {
            if (route.request().method().toUpperCase() !== "GET") return route.fallback();
            return jsonResponse(route, { configured: true, has_auth: true, provider_id: "axon-local", api_format: "openai_compatible", endpoint_url: "http://127.0.0.1:11434/v1", default_model: "axon-default" });
          });
          await bPage.route("**/v1/sessions/*/turns", async (route) => {
            const req = route.request();
            const body = req.postDataJSON() || {};
            const m = new URL(req.url()).pathname.match(/\/v1\/sessions\/([^/]+)\/turns$/);
            const sid = m ? decodeURIComponent(m[1]) : "";
            const hit = { at: Date.now() - t0, sid, content: body.content || "", attachment_ids: body.attachment_ids || [] };
            turnHits.push(hit);
            stamp("turn", hit);
            return jsonResponse(route, { ok: true });
          });
          await bPage.route("**/v1/attachments", async (route) => {
            if (route.request().method().toUpperCase() !== "POST") return route.fallback();
            const body = route.request().postDataJSON() || {};
            const fname = body.filename || "file.png";
            const activeAtUpload = await bPage.evaluate(() => window.SomaUI?.state?.activeSessionId || "");
            stamp("upload", fname, activeAtUpload);
            if (failOnce && fname === "retry-1.png") {
              failOnce = false;
              return jsonResponse(route, { error: "simulated 500 upload failure" }, 500);
            }
            if (fname === "A-1.png" || fname === "A-mid.png") {
              await delay(1850);
            }
            stamp("upload-done", fname);
            return jsonResponse(route, { id: fname, filename: fname, media_type: "image/png", data_url: `data:image/png;base64,${TINY_B64}` });
          });
          await bPage.route("**/v1/attachments/*", async (route) => {
            const id = new URL(route.request().url()).pathname.split("/").pop();
            return jsonResponse(route, { id, filename: id, media_type: "image/png", data_url: `data:image/png;base64,${TINY_B64}` });
          });
          lastActivePage = bPage;
          await bPage.goto(`${baseUrl}/`, { waitUntil: "domcontentloaded" });
          await waitPageReady(bPage);
          const sel = async (sid) => {
            await bPage.locator(`.session-item[title*="(${sid})"]`).first().click();
            await bPage.waitForFunction((target) => window.SomaUI?.state?.activeSessionId === target, sid, { timeout: 5000 });
            await delay(200);
            stamp("selected", sid);
          };
          const readComposer = () => bPage.evaluate(() => ({
            sid: window.SomaUI?.state?.activeSessionId || "",
            imgIds: (window.SomaUI?.state?.stagedAttachments || []).map((a) => a.id),
            imgCount: document.querySelectorAll("#composer-attachments img").length,
            textNames: (window.SomaUI?.state?.stagedTextAttachments || []).map((a) => a.name || a.filename || ""),
            draft: document.getElementById("studio-input")?.value || "",
            toast: document.getElementById("studio-toast")?.textContent?.trim() || "",
          }));

          if (kind === "multiSelect") {
            await bPage.fill("#studio-input", "A 的两份文件");
            await bPage.setInputFiles("#composer-attachment-input", [
              { name: "A-1.png", mimeType: "image/png", buffer: TINY_PNG },
              { name: "A-2.png", mimeType: "image/png", buffer: TINY_PNG },
            ]);
            await delay(195);
            await sel("demo-1");
            await delay(1950);
            const bBeforeSend = await readComposer();
            await bPage.fill("#studio-input", "B 只问自己的问题");
            await bPage.locator("#btn-studio-send").click();
            await delay(250);
            await sel("default");
            const aReturned = await readComposer();
            await bPage.screenshot({ path: path.join(outDir, "v23-p0-1-batch-attachments.png") });
            return { kind, bBeforeSend, turnHits, aReturned, io };
          }
          if (kind === "mixedDrop") {
            await bPage.fill("#studio-input", "A 混合拖放");
            await bPage.evaluate((b64) => {
              const dt = new DataTransfer();
              dt.items.add(new File([Uint8Array.from(atob(b64), (c) => c.charCodeAt(0))], "A-1.png", { type: "image/png" }));
              dt.items.add(new File(["ONLY_A_TEXT_2200"], "A-notes.txt", { type: "text/plain" }));
              document.querySelector(".center-stage").dispatchEvent(new DragEvent("drop", { dataTransfer: dt, bubbles: true, cancelable: true }));
            }, TINY_B64);
            await delay(195);
            await sel("demo-1");
            await delay(1950);
            const bBeforeSend = await readComposer();
            await bPage.fill("#studio-input", "B 纯文字提问");
            await bPage.locator("#btn-studio-send").click();
            await delay(250);
            await sel("default");
            const aReturned = await readComposer();
            return { kind, bBeforeSend, turnHits, aReturned, io };
          }
          if (kind === "multiPaste") {
            await bPage.fill("#studio-input", "A 多图粘贴");
            await bPage.evaluate((b64) => {
              const dt = new DataTransfer();
              dt.items.add(new File([Uint8Array.from(atob(b64), (c) => c.charCodeAt(0))], "A-1.png", { type: "image/png" }));
              dt.items.add(new File([Uint8Array.from(atob(b64), (c) => c.charCodeAt(0))], "A-2.png", { type: "image/png" }));
              document.querySelector("#studio-input").dispatchEvent(new ClipboardEvent("paste", { clipboardData: dt, bubbles: true, cancelable: true }));
            }, TINY_B64);
            await delay(195);
            await sel("demo-1");
            await delay(1950);
            const bBeforeSend = await readComposer();
            await bPage.fill("#studio-input", "B 无图提问");
            await bPage.locator("#btn-studio-send").click();
            await delay(250);
            await sel("default");
            const aReturned = await readComposer();
            return { kind, bBeforeSend, turnHits, aReturned, io };
          }
          if (kind === "multiClear") {
            await bPage.fill("#studio-input", "A 在途发送");
            await bPage.setInputFiles("#composer-attachment-input", [
              { name: "A-1.png", mimeType: "image/png", buffer: TINY_PNG },
              { name: "A-2.png", mimeType: "image/png", buffer: TINY_PNG },
            ]);
            await delay(195);
            await bPage.locator("#btn-studio-send").click();
            await delay(150);
            const whileInFlightTurns = turnHits.length;
            const whileInFlightComposer = await readComposer();
            await delay(1950);
            const afterReadyComposer = await readComposer();
            // Ready now: sending once must include both A-1 and A-2 and clear draft afterwards.
            await bPage.locator("#btn-studio-send").click();
            await delay(300);
            const afterFinalSend = await readComposer();
            return { kind, whileInFlightTurns, whileInFlightComposer, afterReadyComposer, afterFinalSend, turnHits, io };
          }
          if (kind === "threeWithB") {
            // Seed B with its own image first, then upload 3 images in A with middle delayed.
            await sel("demo-1");
            await bPage.setInputFiles("#composer-attachment-input", [{ name: "from-B.png", mimeType: "image/png", buffer: TINY_PNG }]);
            await delay(250);
            await sel("default");
            await bPage.setInputFiles("#composer-attachment-input", [
              { name: "A-first.png", mimeType: "image/png", buffer: TINY_PNG },
              { name: "A-mid.png", mimeType: "image/png", buffer: TINY_PNG },
              { name: "A-last.png", mimeType: "image/png", buffer: TINY_PNG },
            ]);
            await delay(195);
            await sel("demo-1");
            await sel("demo-2");
            await delay(1950);
            const cState = await readComposer();
            await sel("demo-1");
            const bState = await readComposer();
            await sel("default");
            const aState = await readComposer();
            return { kind, aState, bState, cState, io };
          }
          if (kind === "failRetry") {
            await bPage.setInputFiles("#composer-attachment-input", [{ name: "retry-1.png", mimeType: "image/png", buffer: TINY_PNG }]);
            await delay(250);
            const afterFail = await readComposer();
            await bPage.setInputFiles("#composer-attachment-input", [{ name: "retry-1.png", mimeType: "image/png", buffer: TINY_PNG }]);
            await delay(250);
            const afterRetry = await readComposer();
            return { kind, afterFail, afterRetry, io };
          }
          if (kind === "clearMidBatch") {
            await bPage.setInputFiles("#composer-attachment-input", [
              { name: "A-1.png", mimeType: "image/png", buffer: TINY_PNG },
              { name: "A-2.png", mimeType: "image/png", buffer: TINY_PNG },
            ]);
            await delay(150);
            await bPage.evaluate(() => window.SomaUI?.clearStagedAttachments && window.SomaUI.clearStagedAttachments("default"));
            await delay(2000);
            const afterClear = await readComposer();
            return { kind, afterClear, io };
          }
          if (kind === "mixedPaste") {
            await bPage.fill("#studio-input", "A 混合粘贴");
            await bPage.evaluate((b64) => {
              const dt = new DataTransfer();
              dt.items.add(new File([Uint8Array.from(atob(b64), (c) => c.charCodeAt(0))], "A-1.png", { type: "image/png" }));
              dt.items.add(new File(["ONLY_A_TEXT_2200"], "A-notes.txt", { type: "text/plain" }));
              document.querySelector("#studio-input").dispatchEvent(new ClipboardEvent("paste", { clipboardData: dt, bubbles: true, cancelable: true }));
            }, TINY_B64);
            await delay(195);
            await sel("demo-1");
            await delay(1950);
            const bBeforeSend = await readComposer();
            await bPage.fill("#studio-input", "B 纯文字粘贴对照");
            await bPage.locator("#btn-studio-send").click();
            await delay(250);
            await sel("default");
            const aReturned = await readComposer();
            return { kind, bBeforeSend, turnHits, aReturned, io };
          }
          if (kind === "interleavedBatches") {
            await bPage.setInputFiles("#composer-attachment-input", [
              { name: "A-1.png", mimeType: "image/png", buffer: TINY_PNG },
              { name: "A-b1.png", mimeType: "image/png", buffer: TINY_PNG },
            ]);
            await delay(120);
            await bPage.setInputFiles("#composer-attachment-input", [
              { name: "A-b2.png", mimeType: "image/png", buffer: TINY_PNG },
            ]);
            await delay(120);
            await sel("demo-1");
            await delay(1950);
            const bState = await readComposer();
            await sel("default");
            const aState = await readComposer();
            return { kind, aState, bState, io };
          }
          if (kind === "deleteMidBatch") {
            await bPage.setInputFiles("#composer-attachment-input", [
              { name: "A-1.png", mimeType: "image/png", buffer: TINY_PNG },
              { name: "A-2.png", mimeType: "image/png", buffer: TINY_PNG },
            ]);
            await delay(150);
            // Switch to B and trigger real session removal cleanup for A while batch is still in flight.
            bMock.sessions = bMock.sessions.filter((s) => s.session_id !== "default");
            await sel("demo-1");
            await bPage.evaluate(async () => {
              if (window.SomaUI?.refreshSessions) await window.SomaUI.refreshSessions();
              if (window.SomaUI?.purgeSessionState) window.SomaUI.purgeSessionState("default");
            });
            await delay(2000);
            const bAfter = await readComposer();
            const aStored = await bPage.evaluate(() => ({
              imgs: (window.SomaUI?.state?.sessionAttachments?.get?.("default") || []).map((x) => x.id),
              texts: (window.SomaUI?.state?.sessionTextAttachments?.get?.("default") || []).map((x) => x.name || x.filename || ""),
            }));
            return { kind, bAfter, aStored, io };
          }
          return { kind };
        } finally {
          await ctx.close();
        }
      };

      const multiSelect = await runBatchScenario("multiSelect");
      const mixedDrop = await runBatchScenario("mixedDrop");
      const multiPaste = await runBatchScenario("multiPaste");
      const mixedPaste = await runBatchScenario("mixedPaste");
      const interleavedBatches = await runBatchScenario("interleavedBatches");
      const deleteMidBatch = await runBatchScenario("deleteMidBatch");
      const multiClear = await runBatchScenario("multiClear");
      const threeWithB = await runBatchScenario("threeWithB");
      const failRetry = await runBatchScenario("failRetry");
      const clearMidBatch = await runBatchScenario("clearMidBatch");

      const bTurnSelect = multiSelect.turnHits.find((h) => h.sid === "demo-1");
      const bTurnDrop = mixedDrop.turnHits.find((h) => h.sid === "demo-1");
      const bTurnPaste = multiPaste.turnHits.find((h) => h.sid === "demo-1");
      const bTurnMixedPaste = mixedPaste.turnHits.find((h) => h.sid === "demo-1");
      const mcTurn = multiClear.turnHits[0];

      const checks = [
        { name: "multiSelect", ok: multiSelect.bBeforeSend.imgIds.length === 0 && Boolean(bTurnSelect) && bTurnSelect.attachment_ids.length === 0 && multiSelect.aReturned.imgIds.join(",") === "A-1.png,A-2.png" },
        { name: "mixedDrop", ok: mixedDrop.bBeforeSend.imgIds.length === 0 && mixedDrop.bBeforeSend.textNames.length === 0 && Boolean(bTurnDrop) && !bTurnDrop.content.includes("ONLY_A_TEXT_2200") && bTurnDrop.attachment_ids.length === 0 },
        { name: "multiPaste", ok: multiPaste.bBeforeSend.imgIds.length === 0 && Boolean(bTurnPaste) && bTurnPaste.attachment_ids.length === 0 },
        { name: "mixedPaste", ok: mixedPaste.bBeforeSend.imgIds.length === 0 && mixedPaste.bBeforeSend.textNames.length === 0 && Boolean(bTurnMixedPaste) && !bTurnMixedPaste.content.includes("ONLY_A_TEXT_2200") && bTurnMixedPaste.attachment_ids.length === 0 && mixedPaste.aReturned.imgIds.includes("A-1.png") && mixedPaste.aReturned.textNames.includes("A-notes.txt") },
        { name: "interleavedBatches", ok: interleavedBatches.bState.imgIds.length === 0 && ["A-1.png", "A-b1.png", "A-b2.png"].every((id) => interleavedBatches.aState.imgIds.includes(id)) && interleavedBatches.aState.imgIds.length === 3 },
        { name: "deleteMidBatch", ok: deleteMidBatch.bAfter.imgIds.length === 0 && deleteMidBatch.aStored.imgs.length === 0 && deleteMidBatch.aStored.texts.length === 0 },
        { name: "multiClear", ok: multiClear.whileInFlightTurns === 0 && multiClear.afterFinalSend.imgIds.length === 0 && multiClear.afterFinalSend.draft === "" && Boolean(mcTurn) && mcTurn.attachment_ids.includes("A-1.png") && mcTurn.attachment_ids.includes("A-2.png") },
        { name: "threeWithB", ok: threeWithB.cState.imgIds.length === 0 && threeWithB.bState.imgIds.join(",") === "from-B.png" && threeWithB.aState.imgIds.join(",") === "A-first.png,A-mid.png,A-last.png" },
        { name: "failRetry", ok: failRetry.afterFail.imgIds.length === 0 && failRetry.afterRetry.imgIds.includes("retry-1.png") },
        { name: "clearMidBatch", ok: clearMidBatch.afterClear.imgIds.length === 0 },
      ];
      const report = { mocked: true, checks, multiSelect, mixedDrop, multiPaste, mixedPaste, interleavedBatches, deleteMidBatch, multiClear, threeWithB, failRetry, clearMidBatch };
      fs.writeFileSync(path.join(outDir, "v23-p0-1-batch-attachments.json"), JSON.stringify(report, null, 2));

      const failedChecks = checks.filter((c) => !c.ok);
      assert(failedChecks.length === 0, `V23-P0-1 sub-scenario(s) failed: ${failedChecks.map((c) => c.name).join(", ")}`);
      return { scenariosPassed: checks.length, total: checks.length };
    });

    // -------------------------------------------------------------------------
    // V2.3 P0-2: Gateway save must never auto-send another session's pending message
    // -------------------------------------------------------------------------
    await runCheck(results, "V23-P0-2-GATEWAY-SAVE-OWNERSHIP", async () => {
      const ctx = await browser.newContext({ viewport: { width: 1440, height: 920 } });
      const io = [];
      const turnHits = [];
      const t0 = Date.now();
      const stamp = (...a) => io.push([Date.now() - t0, ...a]);
        let enabled = false;
        let hasAuth = false;
        let failActivateOnce = false;
        let activateDelayMs = 0;
        let activateTag = "default";
        let activateSeq = 0;
        const activateLog = [];
        const timeline = [];
        let s6LateActivatePromise = null;
        let s6LateActivateDone = false;
        const receipts = [];
        const TINY_PNG = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=", "base64");
        const TINY_B64 = TINY_PNG.toString("base64");
        try {
          const gPage = await ctx.newPage();
          const gMock = createMockController();
          gMock.sessions = [
            { session_id: "default", title: "会话 A（default）", model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio", workspace_root: "D:/Demo/Synoe", updated_at_ms: Date.now(), record_count: 2 },
            { session_id: "demo-1", title: "会话 B（demo-1）", model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio", workspace_root: "D:/Demo/Synoe", updated_at_ms: Date.now() - 1000, record_count: 2 },
          ];
          await installInterceptors(gPage, gMock);
          await gPage.route("**/v1/attachments", (route) => {
            if (route.request().method().toUpperCase() !== "POST") return route.fallback();
            return jsonResponse(route, { id: "from-auth", filename: "auth.png", media_type: "image/png", data_url: `data:image/png;base64,${TINY_B64}` });
          });
          await gPage.route("**/v1/attachments/*", (route) =>
            jsonResponse(route, { id: "from-auth", filename: "auth.png", media_type: "image/png", data_url: `data:image/png;base64,${TINY_B64}` })
          );
          await gPage.route("**/v1/gateway", (route) => {
            if (route.request().method().toUpperCase() !== "GET") return route.fallback();
            return jsonResponse(route, {
              configured: enabled,
              has_auth: hasAuth,
              provider_id: "custom",
              endpoint_url: "https://example.invalid/v1",
              default_model: "demo",
            });
          });
          await gPage.route("**/desktop/gateway/activate", async (route) => {
            const reqId = ++activateSeq;
            const reqTag = activateTag;
            const reqDelay = activateDelayMs;
            const startedAt = Date.now() - t0;
            const activeSid = await gPage.evaluate(() => window.SomaUI?.state?.activeSessionId || "").catch(() => "");
            stamp("activate_start", reqId, reqTag, activeSid);
            timeline.push({ at: startedAt, event: "activate_start", reqId, reqTag, activeSid, delayMs: reqDelay });
            const finishReq = async () => {
              if (reqDelay > 0) await delay(reqDelay);
              if (reqTag === "s6") s6LateActivateDone = true;
              if (failActivateOnce && reqTag !== "s6") {
                failActivateOnce = false;
                activateLog.push({ reqId, reqTag, status: 500, durationMs: (Date.now() - t0) - startedAt });
                timeline.push({ at: Date.now() - t0, event: "activate_end", reqId, reqTag, status: 500 });
                return jsonResponse(route, { error: "simulated activate 500" }, 500);
              }
              // Only mutate mock gateway flags if this request is NOT the stale s6 overlapping s7.
              if (reqTag !== "s6") {
                enabled = true;
                hasAuth = true;
              }
              activateLog.push({ reqId, reqTag, status: 200, durationMs: (Date.now() - t0) - startedAt });
              timeline.push({ at: Date.now() - t0, event: "activate_end", reqId, reqTag, status: 200 });
              return jsonResponse(route, { ok: true, saved_providers: ["custom"] });
            };
            const p = finishReq();
            if (reqTag === "s6") s6LateActivatePromise = p;
            return p;
          });
        await gPage.route("**/v1/sessions/*/turns", async (route) => {
          const req = route.request();
          const body = req.postDataJSON() || {};
          const m = new URL(req.url()).pathname.match(/\/v1\/sessions\/([^/]+)\/turns$/);
          const sid = m ? decodeURIComponent(m[1]) : "";
          const hit = { at: Date.now() - t0, sid, content: body.content || "", attachment_ids: body.attachment_ids || [] };
          turnHits.push(hit);
          stamp("turn", hit);
          timeline.push({ at: hit.at, event: "turn", sid, content: hit.content, attachment_ids: hit.attachment_ids });
          return jsonResponse(route, { ok: true });
        });

        lastActivePage = gPage;
        await gPage.goto(`${baseUrl}/`, { waitUntil: "domcontentloaded" });
        await waitPageReady(gPage);
        // Observe #gw-provider-list for detached .gw-provider-item nodes across async refreshes.
        await gPage.evaluate(() => {
          window.__gwProviderDetaches = 0;
          window.__gwProviderMutations = [];
          const target = document.getElementById("gw-provider-list");
          if (!target) return;
          new MutationObserver((records) => {
            for (const rec of records) {
              for (const node of rec.removedNodes || []) {
                const isBtn = node.nodeType === 1 && (node.classList?.contains("gw-provider-item") || node.querySelector?.(".gw-provider-item"));
                if (isBtn) {
                  window.__gwProviderDetaches += 1;
                  window.__gwProviderMutations.push({ at: Date.now(), type: "detach" });
                }
              }
            }
          }).observe(target, { childList: true, subtree: true });
        });
        await gPage.evaluate(() => {
          if (window.SomaUI?.upsertProvider) {
            window.SomaUI.upsertProvider({
              name: "示例服务商",
              provider_id: "custom",
              endpoint_url: "https://example.invalid/v1",
              default_model: "demo",
              storage_mode: "vault",
            });
          }
        });
        await delay(200);
        const sel = async (sid) => {
          await gPage.locator(`.session-item[title*="(${sid})"]`).first().click();
          await gPage.waitForFunction((target) => window.SomaUI?.state?.activeSessionId === target, sid, { timeout: 5000 });
          await delay(200);
        };

        // Scenario 1 (core repro from gatewaySave.part): A Enter -> close dialog -> switch B -> fill B draft -> configure & save -> 0 auto turns!
        await gPage.fill("#studio-input", "A 的待配置消息");
        await gPage.press("#studio-input", "Enter");
        await gPage.waitForSelector("#gateway-dialog[open]", { timeout: 5000 });
        await gPage.locator("#btn-close-gateway-dialog").click();
        await sel("demo-1");
        await gPage.fill("#studio-input", "B 的草稿");
        await gPage.locator("#btn-banner-configure").click();
        await selectFirstGatewayProvider(gPage, { receipts, label: "s1-banner" });
        await clickStable(gPage.locator("#btn-gw-save"));
        await waitGatewaySettled(gPage);
        await delay(500);
        const crossTurns = turnHits.slice();
        const bDraftAfterSave = await gPage.locator("#studio-input").inputValue();
        await gPage.screenshot({ path: path.join(outDir, "v23-p0-2-gateway-save.png") });

        // Return to A: A's draft preserved and manual send works.
        await sel("default");
        const aDraftOnReturn = await gPage.locator("#studio-input").inputValue();
        await gPage.locator("#btn-studio-send").click();
        await waitGatewaySettled(gPage);
        await delay(250);
        const manualATurns = turnHits.filter((h) => h.sid === "default" && h.content.includes("A 的待配置消息"));

        // Scenario 2: Same-session first-time config save failure (500 keeps open) -> retry (200) sends at most once.
        enabled = false;
        failActivateOnce = true;
        activateTag = "s2";
        await gPage.evaluate(() => window.SomaUI?.refreshGatewayStatus && window.SomaUI.refreshGatewayStatus());
        await delay(150);
        const beforeRetryTurns = turnHits.length;
        const s2ActStart = activateLog.length;
        await gPage.fill("#studio-input", "同会话首次配置消息");
        await gPage.press("#studio-input", "Enter");
        await selectFirstGatewayProvider(gPage, { receipts, timeline, t0, label: "s2-retry" });
        await clickStable(gPage.locator("#btn-gw-save"));
        await waitForObserved(gPage, { label: "s2-activate-500", timeline, t0, observeWindowMs: 0, predicate: () => activateLog.slice(s2ActStart).some((a) => a.status === 500) });
        const stillOpenOn500 = await gPage.evaluate(() => Boolean(document.getElementById("gateway-dialog")?.open));
        await clickStable(gPage.locator("#btn-gw-save"));
        await waitForObserved(gPage, {
          label: "s2-retry-200-and-turn",
          timeline,
          t0,
          observeWindowMs: 400,
          predicate: () => activateLog.slice(s2ActStart).some((a) => a.status === 200) && turnHits.slice(beforeRetryTurns).some((h) => h.sid === "default" && h.content.includes("同会话首次配置消息")),
        });
        await waitGatewaySettled(gPage);
        const sameSessionTurns = turnHits.slice(beforeRetryTurns).filter((h) => h.sid === "default" && h.content.includes("同会话首次配置消息"));

        // Scenario 3: Esc cancels pending intent; opening via ordinary settings entry and saving sends 0 turns.
        enabled = false;
        hasAuth = false;
        activateTag = "s3";
        await gPage.evaluate(() => window.SomaUI?.refreshGatewayStatus && window.SomaUI.refreshGatewayStatus());
        await delay(150);
        const beforeEscTurns = turnHits.length;
        await gPage.fill("#studio-input", "Esc取消的消息");
        await gPage.press("#studio-input", "Enter");
        await gPage.waitForSelector("#gateway-dialog[open]", { timeout: 5000 });
        receipts.push({ label: "s3-esc", event: "opened", at: Date.now(), snapshot: await readGatewaySnapshot(gPage) });
        await gPage.keyboard.press("Escape");
        await waitGatewaySettled(gPage);
        await delay(150);
        await gPage.locator("#btn-settings-menu").click();
        await gPage.waitForSelector("#settings-popover:popover-open", { timeout: 5000 });
        await gPage.locator("#menu-open-gateway").click();
        await selectFirstGatewayProvider(gPage, { receipts, timeline, t0, label: "s3-settings" });
        await clickStable(gPage.locator("#btn-gw-save"));
        await waitGatewaySettled(gPage);
        await delay(350);
        const afterEscTurns = turnHits.slice(beforeEscTurns);

        // Scenario 4: Unclosed dialog -> switch session to B via real selectSession -> save sends 0 auto turns.
        enabled = false;
        hasAuth = false;
        activateTag = "s4";
        await gPage.evaluate(() => window.SomaUI?.refreshGatewayStatus && window.SomaUI.refreshGatewayStatus());
        await delay(150);
        const beforeUnclosedTurns = turnHits.length;
        await gPage.fill("#studio-input", "未关窗切换消息");
        await gPage.press("#studio-input", "Enter");
        await gPage.waitForSelector("#gateway-dialog[open]", { timeout: 5000 });
        receipts.push({ label: "s4-unclosed", event: "opened", at: Date.now(), snapshot: await readGatewaySnapshot(gPage) });
        await gPage.evaluate(() => window.SomaUI?.selectSession && window.SomaUI.selectSession("demo-1"));
        await gPage.waitForFunction(() => window.SomaUI?.state?.activeSessionId === "demo-1", null, { timeout: 5000 });
        await delay(150);
        await selectFirstGatewayProvider(gPage, { receipts, timeline, t0, label: "s4-after-switch" });
        await clickStable(gPage.locator("#btn-gw-save"));
        await waitGatewaySettled(gPage);
        await delay(350);
        const afterUnclosedSwitchTurns = turnHits.slice(beforeUnclosedTurns);

        // Scenario 6 -> Scenario 7 (CRITICAL regression): close s6 while /activate (600ms) is in flight,
        // IMMEDIATELY open s7 (missing_auth + from-auth), wait for s6 late response to finish, and assert:
        // s7 dialog stays OPEN, s7 pendingFirstMessage intact, .gw-provider-item NOT detached by stale refresh,
        // then save s7 -> exact 1 turn carrying ["from-auth"]!
        enabled = false;
        hasAuth = false;
        await sel("default");
        await gPage.evaluate(() => window.SomaUI?.refreshGatewayStatus && window.SomaUI.refreshGatewayStatus());
        await delay(150);
        const beforeCloseSaveTurns = turnHits.length;
        activateTag = "s6";
        activateDelayMs = 600;
        s6LateActivateDone = false;
        s6LateActivatePromise = null;
        await gPage.fill("#studio-input", "保存途中关闭消息");
        await gPage.press("#studio-input", "Enter");
        await selectFirstGatewayProvider(gPage, { receipts, timeline, t0, label: "s6-close-during-save" });
        await clickStable(gPage.locator("#btn-gw-save"));
        await delay(80);
        await gPage.locator("#btn-close-gateway-dialog").click();
        await waitGatewaySettled(gPage, 3000);
        const afterCloseDuringSaveTurns = turnHits.slice(beforeCloseSaveTurns);

        // IMMEDIATELY open s7 while s6 600ms /activate is STILL in flight!
        enabled = true;
        hasAuth = false;
        activateTag = "s7";
        activateDelayMs = 0;
        await gPage.evaluate(() => window.SomaUI?.refreshGatewayStatus && window.SomaUI.refreshGatewayStatus());
        await delay(60);
        const beforeAuthTurns = turnHits.length;
        const s7ActStart = activateLog.length;
        await gPage.setInputFiles("#composer-attachment-input", { name: "auth.png", mimeType: "image/png", buffer: TINY_PNG });
        await gPage.waitForFunction(() => (window.SomaUI?.state?.stagedAttachments || []).some((a) => a.id === "from-auth"), null, { timeout: 5000 });
        await gPage.fill("#studio-input", "缺授权补齐发送");
        await gPage.press("#studio-input", "Enter");
        await gPage.waitForSelector("#gateway-dialog[open]", { timeout: 5000 });
        const s7AtOpen = await readGatewaySnapshot(gPage);
        await gPage.evaluate(() => { window.__gwProviderDetaches = 0; });
        timeline.push({ at: Date.now() - t0, event: "s7_opened_while_s6_inflight", s6Done: s6LateActivateDone, snapshot: s7AtOpen });

        // Now wait for s6's late /activate response & any trailing microtasks/refreshes to complete.
        if (s6LateActivatePromise) await s6LateActivatePromise.catch(() => {});
        await delay(350);
        const s7AfterS6Late = await readGatewaySnapshot(gPage);
        const s7DetachesDuringS6Late = await gPage.evaluate(() => window.__gwProviderDetaches || 0);
        timeline.push({ at: Date.now() - t0, event: "s7_after_s6_late", s7DetachesDuringS6Late, snapshot: s7AfterS6Late });

        // Real click on .gw-provider-item and save s7 (no force: true!).
        let missingAuthObs = { ok: false, failureKind: "not_triggered" };
        if (s7AfterS6Late.dialogOpen) {
          await selectFirstGatewayProvider(gPage, { receipts, timeline, t0, label: "s7-missing-auth" });
          await clickStable(gPage.locator("#btn-gw-save"));
          missingAuthObs = await waitForObserved(gPage, {
            label: "s7-save-and-turn",
            timeline,
            t0,
            timeoutMs: 6000,
            observeWindowMs: 400,
            predicate: async () => {
              const actDone = activateLog.slice(s7ActStart).some((a) => a.reqTag === "s7" && a.status === 200);
              const sent = turnHits.slice(beforeAuthTurns).some((h) => h.sid === "default" && h.content.includes("缺授权补齐发送"));
              if (!actDone || !sent) return false;
              return gPage.evaluate(() => !Boolean(document.getElementById("gateway-dialog")?.open) && !window.SomaUI?.state?.turnRunning);
            },
          });
        }
        const missingAuthTurns = turnHits.slice(beforeAuthTurns).filter((h) => h.sid === "default" && h.content.includes("缺授权补齐发送"));
        const s6ToS7RaceProtected =
          s7AfterS6Late.dialogOpen === true &&
          Boolean(s7AfterS6Late.pendingFirstMessage) &&
          s7AfterS6Late.pendingFirstMessage.opSeq === s7AtOpen.pendingFirstMessage?.opSeq &&
          s7DetachesDuringS6Late === 0;
        const providerNodeDetaches = await gPage.evaluate(() => window.__gwProviderDetaches || 0);

        // Scenario 5 (run last because #btn-gw-continue-dryrun sets allowDryRunWithoutGateway = true):
        // Dry-run button after switching to B does NOT send A's message.
        enabled = false;
        hasAuth = false;
        activateTag = "s5";
        await sel("default");
        await gPage.evaluate(() => window.SomaUI?.refreshGatewayStatus && window.SomaUI.refreshGatewayStatus());
        await delay(150);
        const beforeDryTurns = turnHits.length;
        await gPage.fill("#studio-input", "离线预览隔离消息");
        await gPage.press("#studio-input", "Enter");
        await gPage.waitForSelector("#gateway-dialog[open]", { timeout: 5000 });
        receipts.push({ label: "s5-dryrun", event: "opened", at: Date.now(), snapshot: await readGatewaySnapshot(gPage) });
        await gPage.evaluate(() => window.SomaUI?.selectSession && window.SomaUI.selectSession("demo-1"));
        await gPage.waitForFunction(() => window.SomaUI?.state?.activeSessionId === "demo-1", null, { timeout: 5000 });
        await gPage.locator("#btn-gw-continue-dryrun").click();
        await waitGatewaySettled(gPage);
        await delay(350);
        const afterDryRunSwitchTurns = turnHits.slice(beforeDryTurns);

        const checks = [
          { name: "crossSessionCloseSwitch", ok: crossTurns.length === 0 && bDraftAfterSave === "B 的草稿" },
          { name: "returnAManualSend", ok: aDraftOnReturn === "A 的待配置消息" && manualATurns.length === 1 },
          { name: "sameSessionRetry500", ok: stillOpenOn500 && sameSessionTurns.length === 1 },
          { name: "escAndSettingsReopen", ok: afterEscTurns.length === 0 },
          { name: "unclosedSwitchToB", ok: afterUnclosedSwitchTurns.length === 0 },
          { name: "dryRunAfterSwitch", ok: afterDryRunSwitchTurns.length === 0 },
          { name: "closeDuringSave", ok: afterCloseDuringSaveTurns.length === 0 },
          { name: "s6LateSaveDoesNotCloseOrDetachS7", ok: s6ToS7RaceProtected },
          { name: "missingAuthSameSessionWithAtt", ok: missingAuthObs.ok && missingAuthTurns.length === 1 && missingAuthTurns[0].attachment_ids.includes("from-auth") },
        ];
        const report = { mocked: true, checks, timeline, receipts, activateLog, providerNodeDetaches, s7DetachesDuringS6Late, s7AtOpen, s7AfterS6Late, s6ToS7RaceProtected, missingAuthObs, crossTurns, bDraftAfterSave, aDraftOnReturn, manualATurns, stillOpenOn500, sameSessionTurns, afterEscTurns, afterUnclosedSwitchTurns, afterDryRunSwitchTurns, afterCloseDuringSaveTurns, missingAuthTurns, turnHits, io };
        fs.writeFileSync(path.join(outDir, "v23-p0-2-gateway-save.json"), JSON.stringify(report, null, 2));

        const failedChecks = checks.filter((c) => !c.ok);
        assert(failedChecks.length === 0, `V23-P0-2 sub-scenario(s) failed: ${failedChecks.map((c) => c.name).join(", ")}`);
        return { scenariosPassed: checks.length, total: checks.length };
      } finally {
        await ctx.close();
      }
    });

    // -------------------------------------------------------------------------
    // V2.3 P0-3: Same-session queued image & text attachment pairing
    // -------------------------------------------------------------------------
    await runCheck(results, "V23-P0-3-QUEUED-IMAGE-PAIRING", async () => {
      const TINY_PNG = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=", "base64");
      const TINY_B64 = TINY_PNG.toString("base64");
      const ctx = await browser.newContext({ viewport: { width: 1440, height: 920 } });
      const io = [];
      const turnHits = [];
      const t0 = Date.now();
      const stamp = (...a) => io.push([Date.now() - t0, ...a]);
      let failNextTurn500 = false;
      let turnSubmitMode = "ok"; // ok | 500 | 504 | abort
      let cancelMode = "true"; // true | false | 500 | abort
      try {
        const qPage = await ctx.newPage();
        const qMock = createMockController();
        qMock.sessions = [
          { session_id: "default", title: "会话 A（default）", model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio", workspace_root: "D:/Demo/Synoe", updated_at_ms: Date.now(), record_count: 2 },
          { session_id: "demo-1", title: "会话 B（demo-1）", model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio", workspace_root: "D:/Demo/Synoe", updated_at_ms: Date.now() - 1000, record_count: 2 },
        ];
        await installInterceptors(qPage, qMock);
        await qPage.route("**/v1/gateway", (route) => {
          if (route.request().method().toUpperCase() !== "GET") return route.fallback();
          return jsonResponse(route, { configured: true, has_auth: true, provider_id: "axon-local", api_format: "openai_compatible", endpoint_url: "http://127.0.0.1:11434/v1", default_model: "axon-default" });
        });
        await qPage.route("**/v1/attachments", async (route) => {
          if (route.request().method().toUpperCase() !== "POST") return route.fallback();
          const body = route.request().postDataJSON() || {};
          const id = (body.filename || "att.png").replace(/\.png$/i, "");
          stamp("upload", id);
          return jsonResponse(route, { id, filename: body.filename || "att.png", media_type: "image/png", data_url: `data:image/png;base64,${TINY_B64}` });
        });
        await qPage.route("**/v1/attachments/*", async (route) => {
          const id = new URL(route.request().url()).pathname.split("/").pop();
          return jsonResponse(route, { id, filename: `${id}.png`, media_type: "image/png", data_url: `data:image/png;base64,${TINY_B64}` });
        });
        await qPage.route("**/v1/sessions/*/cancel", async (route) => {
          stamp("cancel", cancelMode);
          if (cancelMode === "abort") return route.abort("failed");
          if (cancelMode === "realTimerTimeout") {
            await delay(1200);
            return jsonResponse(route, { ok: true, cancelled: false }).catch(() => {});
          }
          await delay(80);
          if (cancelMode === "500") return jsonResponse(route, { error: "cancel 500" }, 500);
          return jsonResponse(route, { ok: true, cancelled: cancelMode === "true" });
        });
        await qPage.route("**/v1/sessions/*/turns", async (route) => {
          const req = route.request();
          const body = req.postDataJSON() || {};
          const m = new URL(req.url()).pathname.match(/\/v1\/sessions\/([^/]+)\/turns$/);
          const sid = m ? decodeURIComponent(m[1]) : "";
          const hit = { at: Date.now() - t0, sid, content: body.content || "", attachment_ids: body.attachment_ids || [] };
          stamp("turn", hit, failNextTurn500 ? 500 : turnSubmitMode);
          if (failNextTurn500) {
            failNextTurn500 = false;
            return jsonResponse(route, { error: "simulated turn 500" }, 500);
          }
          if (turnSubmitMode === "504") {
            turnSubmitMode = "ok";
            return jsonResponse(route, { error: "Gateway Timeout" }, 504);
          }
          if (turnSubmitMode === "abort") {
            turnSubmitMode = "ok";
            return route.abort("timedout");
          }
          turnHits.push(hit);
          return jsonResponse(route, { ok: true });
        });

        lastActivePage = qPage;
        await qPage.goto(`${baseUrl}/`, { waitUntil: "domcontentloaded" });
        await waitPageReady(qPage);
        const sel = async (sid) => {
          await qPage.locator(`.session-item[title*="(${sid})"]`).first().click();
          await qPage.waitForFunction((target) => window.SomaUI?.state?.activeSessionId === target, sid, { timeout: 5000 });
          await delay(200);
        };

        // Scenario 1 (core repro from imageQueue.part): queued item carries ["from-A"], subsequent plain text carries [].
        await qPage.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "prompt_planned" }));
        await qPage.fill("#studio-input", "解释我附上的图片");
        await qPage.setInputFiles("#composer-attachment-input", { name: "from-A.png", mimeType: "image/png", buffer: TINY_PNG });
        await qPage.waitForFunction(() => document.querySelectorAll("#composer-attachments img").length === 1, null, { timeout: 5000 });
        await qPage.press("#studio-input", "Enter");
        await delay(300);
        const liveAfterEnqueue = await qPage.evaluate(() => (window.SomaUI?.state?.stagedAttachments || []).map((a) => a.id));
        await qPage.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "turn_completed", output_text: "done" }));
        await delay(650);
        await qPage.fill("#studio-input", "另一个纯文字问题");
        await qPage.press("#studio-input", "Enter");
        await delay(400);
        const turnImg = turnHits.find((h) => h.content.includes("解释我附上的图片"));
        const turnPlain = turnHits.find((h) => h.content.includes("另一个纯文字问题"));

        // Scenario 2: two queued items with img-q1 / img-q2 + third img-draft staying in live draft across A->B->A.
        await qPage.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "prompt_planned" }));
        await qPage.setInputFiles("#composer-attachment-input", { name: "img-q1.png", mimeType: "image/png", buffer: TINY_PNG });
        await qPage.waitForFunction(() => (window.SomaUI?.state?.stagedAttachments || []).some((a) => a.id === "img-q1"), null, { timeout: 5000 });
        await qPage.fill("#studio-input", "队列一");
        await qPage.press("#studio-input", "Enter");
        await delay(200);
        await qPage.setInputFiles("#composer-attachment-input", { name: "img-q2.png", mimeType: "image/png", buffer: TINY_PNG });
        await qPage.waitForFunction(() => (window.SomaUI?.state?.stagedAttachments || []).some((a) => a.id === "img-q2"), null, { timeout: 5000 });
        await qPage.fill("#studio-input", "队列二");
        await qPage.press("#studio-input", "Enter");
        await delay(200);
        await qPage.setInputFiles("#composer-attachment-input", { name: "img-draft.png", mimeType: "image/png", buffer: TINY_PNG });
        await qPage.waitForFunction(() => (window.SomaUI?.state?.stagedAttachments || []).some((a) => a.id === "img-draft"), null, { timeout: 5000 });
        await qPage.fill("#studio-input", "未发草稿");
        await sel("demo-1");
        await sel("default");
        const draftAfterSwitch = await qPage.evaluate(() => (window.SomaUI?.state?.stagedAttachments || []).map((a) => a.id));
        const queueSnapshot = await qPage.evaluate(() => {
          const items = window.SomaUI?.state?.queuedMessages?.get?.("default") || [];
          return items.map((x) => ({ text: x.text, imgs: (x.images || []).map((im) => im.id) }));
        });
        await qPage.screenshot({ path: path.join(outDir, "v23-p0-3-queued-image-pairing.png") });

        // Drain queue item 1 with simulated 500 failure -> verify restored with original text and img-q1.
        failNextTurn500 = true;
        await qPage.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "turn_completed", output_text: "done" }));
        await delay(650);
        const queueAfter500 = await qPage.evaluate(() => {
          const items = window.SomaUI?.state?.queuedMessages?.get?.("default") || [];
          return items.map((x) => ({ text: x.text, imgs: (x.images || []).map((im) => im.id), failed: Boolean(x.failed), uncertain: Boolean(x.uncertain) }));
        });

        // Scenario 3: Submit 504 timeout -> restored with uncertain=true, NOT auto-replayed on duplicate turn_completed.
        await qPage.evaluate(() => window.SomaUI?.clearStagedAttachments && window.SomaUI.clearStagedAttachments("default"));
        await delay(60);
        const turnsBefore504 = turnHits.length;
        turnSubmitMode = "504";
        cancelMode = "true";
        await qPage.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "prompt_planned" }));
        await qPage.setInputFiles("#composer-attachment-input", { name: "img-504.png", mimeType: "image/png", buffer: TINY_PNG });
        await qPage.waitForFunction(() => (window.SomaUI?.state?.stagedAttachments || []).some((a) => a.id === "img-504"), null, { timeout: 5000 });
        await qPage.fill("#studio-input", "超时未知项");
        await qPage.press("#studio-input", "Enter");
        await delay(150);
        // Trigger steer and emit turn_cancelled so the 504 submit actually fires before inspecting uncertain restore.
        await qPage.getByRole("button", { name: "立即纠偏", exact: true }).last().click();
        await delay(200);
        await qPage.evaluate(() => {
          window.SomaUI.handleBridgeEvent({ session_id: "default", type: "turn_cancelled" });
        });
        await delay(500);
        const queueAfter504 = await qPage.evaluate(() => {
          const items = window.SomaUI?.state?.queuedMessages?.get?.("default") || [];
          return items.map((x) => ({ text: x.text, imgs: (x.images || []).map((im) => im.id), uncertain: Boolean(x.uncertain), autoDrainDisabled: Boolean(x.autoDrainDisabled) }));
        });
        // Duplicate terminal events + leave/return must NOT auto-replay uncertain item.
        await sel("demo-1");
        await sel("default");
        await qPage.evaluate(() => {
          window.SomaUI.handleBridgeEvent({ session_id: "default", type: "turn_cancelled" });
          window.SomaUI.handleBridgeEvent({ session_id: "default", type: "turn_completed", output_text: "dup" });
          window.SomaUI.handleBridgeEvent({ session_id: "default", type: "turn_completed", output_text: "dup2" });
        });
        await delay(500);
        const replayHits504 = turnHits.slice(turnsBefore504).filter((h) => h.content.includes("超时未知项"));

        // Scenario 4: Steer cancel matrix (true, false, 500, abort, realTimerTimeout) keeps item/image intact on errors and never leaks to B.
        const steerMatrix = [];
        for (const mode of ["true", "false", "500", "abort", "realTimerTimeout"]) {
          cancelMode = mode;
          const imgName = `st-${mode}.png`;
          const imgId = `st-${mode}`;
          const msgText = `纠偏矩阵-${mode}`;
          const beforeLen = turnHits.length;
          if (mode === "realTimerTimeout") {
            await qPage.evaluate(() => {
              if (window.SomaAPI?.requestTimeouts) window.SomaAPI.requestTimeouts.cancelMs = 350;
            });
          }
          await qPage.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "prompt_planned" }));
          await qPage.setInputFiles("#composer-attachment-input", { name: imgName, mimeType: "image/png", buffer: TINY_PNG });
          await qPage.waitForFunction((id) => (window.SomaUI?.state?.stagedAttachments || []).some((a) => a.id === id), imgId, { timeout: 5000 });
          await qPage.fill("#studio-input", msgText);
          await qPage.press("#studio-input", "Enter");
          await delay(150);
          await qPage.getByRole("button", { name: "立即纠偏", exact: true }).last().click();
          await delay(mode === "realTimerTimeout" ? 650 : 300);
          if (mode === "realTimerTimeout") {
            await qPage.evaluate(() => {
              if (window.SomaAPI?.requestTimeouts) window.SomaAPI.requestTimeouts.cancelMs = 10000;
            });
          }
          if (mode === "true") {
            await qPage.evaluate(() => {
              window.SomaUI.handleBridgeEvent({ session_id: "default", type: "turn_cancelled" });
              window.SomaUI.handleBridgeEvent({ session_id: "default", type: "turn_cancelled" });
            });
            await delay(300);
          }
          const hits = turnHits.slice(beforeLen).filter((h) => h.content.includes(msgText));
          const inQueue = await qPage.evaluate((txt) => {
            const items = window.SomaUI?.state?.queuedMessages?.get?.("default") || [];
            return items.filter((x) => x.text === txt).map((x) => ({ imgs: (x.images || []).map((im) => im.id) }));
          }, msgText);
          steerMatrix.push({ mode, hitCount: hits.length, hitAtts: hits.map((h) => h.attachment_ids), inQueue });
        }

        // Scenario 5: Real queue "编辑" & "删除" buttons preserve item isolation cleanly.
        const editTargetBtn = qPage.locator(".queue-action-btn").filter({ hasText: "编辑" }).last();
        let realEditOk = false;
        let realDeleteOk = false;
        if ((await editTargetBtn.count()) > 0 && (await editTargetBtn.isVisible())) {
          await editTargetBtn.click();
          await delay(150);
          const editVal = await qPage.locator("#studio-input").inputValue();
          realEditOk = Boolean(editVal);
          const cancelEditBtn = qPage.locator('button', { hasText: /取消编辑/ }).first();
          if ((await cancelEditBtn.count()) > 0 && (await cancelEditBtn.isVisible())) {
            await cancelEditBtn.click();
            await delay(120);
          }
        }
        const delBtnsBefore = await qPage.locator(".queue-action-btn").filter({ hasText: "删除" }).count();
        if (delBtnsBefore > 0) {
          await qPage.locator(".queue-action-btn").filter({ hasText: "删除" }).last().click();
          await delay(120);
          const delBtnsAfter = await qPage.locator(".queue-action-btn").filter({ hasText: "删除" }).count();
          realDeleteOk = delBtnsAfter === delBtnsBefore - 1;
        }

        const checks = [
          { name: "imageQueueCore", ok: liveAfterEnqueue.length === 0 && Boolean(turnImg) && turnImg.attachment_ids.join(",") === "from-A" && Boolean(turnPlain) && turnPlain.attachment_ids.length === 0 },
          { name: "dualQueueAndDraftIsolation", ok: draftAfterSwitch.join(",") === "img-draft" && queueSnapshot.length === 2 && queueSnapshot[0].imgs.join(",") === "img-q1" && queueSnapshot[1].imgs.join(",") === "img-q2" },
          { name: "turn500Restore", ok: queueAfter500.some((q) => q.text === "队列一" && q.imgs.join(",") === "img-q1") },
          { name: "turn504UncertainNoReplay", ok: queueAfter504.some((q) => q.text === "超时未知项" && q.imgs.join(",") === "img-504" && q.uncertain) && replayHits504.length === 0 },
          { name: "steerCancelMatrix", ok: steerMatrix.every((m) => (m.mode === "true" || m.mode === "false" ? m.hitCount === 1 && m.hitAtts[0]?.join(",") === `st-${m.mode}` : m.hitCount === 0 && m.inQueue.length === 1 && m.inQueue[0].imgs.join(",") === `st-${m.mode}`)) },
          { name: "realEditAndDeleteButtons", ok: realEditOk && realDeleteOk },
        ];
        const report = { mocked: true, checks, liveAfterEnqueue, turnImg, turnPlain, draftAfterSwitch, queueSnapshot, queueAfter500, queueAfter504, replayHits504, steerMatrix, realEditOk, realDeleteOk, turnHits, io };
        fs.writeFileSync(path.join(outDir, "v23-p0-3-queued-image-pairing.json"), JSON.stringify(report, null, 2));

        const failedChecks = checks.filter((c) => !c.ok);
        assert(failedChecks.length === 0, `V23-P0-3 sub-scenario(s) failed: ${failedChecks.map((c) => c.name).join(", ")}`);
        return { scenariosPassed: checks.length, total: checks.length };
      } finally {
        await ctx.close();
      }
    });

    // -------------------------------------------------------------------------
    // V2.4 P0-1: Queue edit never auto-sends private draft or merges images
    // -------------------------------------------------------------------------
    await runCheck(results, "V24-P0-1-QUEUE-EDIT-ISOLATION", async () => {
      const PNG_DEMO = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=", "base64");
      const PNG_DRAFT = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAFAAAABQCAIAAAABc2X6AAAAk0lEQVR4nOXOMQEAMAyAMIZ/z52L9iAK8oYWiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYrwPbPt2/AZ+/FzLwAAAAAElFTkSuQmCC", "base64");
      const ctx = await browser.newContext({ viewport: { width: 1440, height: 920 } });
      const turnHits = [];
      try {
        const p = await ctx.newPage();
        lastActivePage = p;
        const m = createMockController();
        m.sessions = [
          { session_id: "default", title: "会话 A（default）", model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio", workspace_root: "D:/Demo/Synoe", updated_at_ms: Date.now(), record_count: 2 },
          { session_id: "demo-1", title: "会话 B（demo-1）", model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio", workspace_root: "D:/Demo/Synoe", updated_at_ms: Date.now() - 1000, record_count: 2 },
        ];
        await installInterceptors(p, m);
        await p.route("**/v1/gateway", (r) => r.request().method() === "GET" ? jsonResponse(r, { configured: true, has_auth: true, provider_id: "axon-local", api_format: "openai_compatible", endpoint_url: "http://127.0.0.1:11434/v1", default_model: "axon-default" }) : r.fallback());
        await p.route("**/v1/attachments", async (r) => {
          if (r.request().method() !== "POST") return r.fallback();
          const body = r.request().postDataJSON() || {};
          const fn = body.filename || "att.png";
          const b64 = fn === "draft.png" ? PNG_DRAFT.toString("base64") : PNG_DEMO.toString("base64");
          return jsonResponse(r, { id: fn, filename: fn, media_type: "image/png", data_url: `data:image/png;base64,${b64}` });
        });
        await p.route("**/v1/attachments/*", (r) => jsonResponse(r, { ok: true }));
        await p.route("**/v1/sessions/*/turns", (r) => {
          const b = r.request().postDataJSON() || {};
          const sid = (new URL(r.request().url()).pathname.match(/\/v1\/sessions\/([^/]+)\/turns$/) || [])[1] || "";
          turnHits.push({ sid: decodeURIComponent(sid), content: b.content || "", attachment_ids: b.attachment_ids || [] });
          return jsonResponse(r, { ok: true });
        });
        await p.goto(`${baseUrl}/`, { waitUntil: "domcontentloaded" });
        await waitPageReady(p, { requireGateway: true });

        // Scenario 1 (editProof.part): queued demo.png + private draft draft.png -> click 编辑 -> turn_completed -> 0 auto turns!
        await p.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "prompt_planned" }));
        await p.fill("#studio-input", "解释我附上的图片");
        await p.setInputFiles("#composer-attachment-input", { name: "demo.png", mimeType: "image/png", buffer: PNG_DEMO });
        await p.waitForFunction(() => (window.SomaUI?.state?.stagedAttachments || []).some((a) => a.id === "demo.png"), null, { timeout: 5000 });
        await p.press("#studio-input", "Enter");
        await delay(200);
        await p.fill("#studio-input", "未发送的私人草稿");
        await p.setInputFiles("#composer-attachment-input", { name: "draft.png", mimeType: "image/png", buffer: PNG_DRAFT });
        await p.waitForFunction(() => (window.SomaUI?.state?.stagedAttachments || []).some((a) => a.id === "draft.png"), null, { timeout: 5000 });
        await p.locator(".queue-action-btn").filter({ hasText: "编辑" }).first().click();
        await delay(250);
        const editingState = await p.evaluate(() => ({
          val: document.getElementById("studio-input")?.value || "",
          imgIds: (window.SomaUI?.state?.stagedAttachments || []).map((a) => a.id),
          bodyText: document.body.innerText,
        }));
        await p.screenshot({ path: path.join(outDir, "v24-p0-1-queue-edit.png") });
        await p.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "turn_completed", output_text: "done" }));
        await delay(650);
        const turnsBeforeManualSubmit = turnHits.length;
        // Manually submit edited item -> exact 1 turn with ["demo.png"] ONLY.
        await p.fill("#studio-input", "编辑后的说明");
        await p.press("#studio-input", "Enter");
        await delay(300);
        const editedTurn = turnHits[turnsBeforeManualSubmit] || null;
        // Restore stashed draft -> 0 auto turns until manual submit.
        const restoreBtn = p.locator("button", { hasText: /恢复原草稿/ }).first();
        const turnsBeforeRestore = turnHits.length;
        const restoreVisible = await clickIfVisible(restoreBtn);
        if (restoreVisible) await delay(200);
        const restoredDraft = await p.evaluate(() => ({
          val: document.getElementById("studio-input")?.value || "",
          imgIds: (window.SomaUI?.state?.stagedAttachments || []).map((a) => a.id),
        }));
        const turnsAfterRestore = turnHits.length;
        await p.press("#studio-input", "Enter");
        await delay(250);
        const draftManualTurn = turnHits[turnsAfterRestore] || null;

        // Scenario 2 (editText.part): pure text draft stays stashed with 0 auto turns during edit.
        const beforeTextEdit = turnHits.length;
        await p.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "prompt_planned" }));
        await p.fill("#studio-input", "队列文字项");
        await p.press("#studio-input", "Enter");
        await delay(150);
        await p.fill("#studio-input", "私人纯文字草稿");
        if (await clickIfVisible(p.locator(".queue-action-btn").filter({ hasText: "编辑" }).first())) await delay(150);
        await p.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "turn_completed", output_text: "done" }));
        await delay(500);
        const textEditAutoTurns = turnHits.length - beforeTextEdit;
        // Cancel edit and delete Scenario 2 queued item so Scenario 3 starts with an empty queue.
        await clickIfVisible(p.locator("button", { hasText: /取消编辑/ }).first());
        await delay(100);
        while (await clickIfVisible(p.locator(".queue-action-btn").filter({ hasText: "删除" }).first())) {
          await delay(80);
        }
        await p.evaluate(() => {
          window.SomaUI?.discardStashedDraft?.("default");
          window.SomaUI?.clearStagedAttachments?.("default");
          window.SomaUI?.clearStagedTextAttachments?.("default");
          document.getElementById("studio-input").value = "";
        });

        // Scenario 3: image+TXT draft & pure-image draft stash/restore + dual queue Q1/Q2 edit/cancel/delete/race + upload blocks edit.
        const s3TurnsStart = turnHits.length;
        await p.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "prompt_planned" }));
        await p.fill("#studio-input", "Q1-首项");
        await p.press("#studio-input", "Enter");
        await delay(100);
        await p.fill("#studio-input", "Q2-末项");
        await p.press("#studio-input", "Enter");
        await delay(100);
        // Attach image + TXT private draft (not sent).
        await p.fill("#studio-input", "图文私人草稿");
        await p.setInputFiles("#composer-attachment-input", { name: "draft.png", mimeType: "image/png", buffer: PNG_DRAFT });
        await p.waitForFunction(() => (window.SomaUI?.state?.stagedAttachments || []).some((a) => a.id === "draft.png"), null, { timeout: 5000 });
        await p.evaluate(() => {
          const dt = new DataTransfer();
          dt.items.add(new File(["TXT_PRIVATE_24"], "priv.txt", { type: "text/plain" }));
          document.querySelector(".center-stage").dispatchEvent(new DragEvent("drop", { dataTransfer: dt, bubbles: true, cancelable: true }));
        });
        await delay(150);
        // Edit Q1 -> cancel edit -> verify draft restored intact.
        const q1EditClicked = await clickIfVisible(p.locator(".queue-action-btn").filter({ hasText: "编辑" }).first());
        if (q1EditClicked) await delay(150);
        const q1CancelClicked = await clickIfVisible(p.locator("button", { hasText: /取消编辑/ }).first());
        if (q1CancelClicked) await delay(150);
        const afterCancelEdit = await p.evaluate(() => ({
          val: document.getElementById("studio-input")?.value || "",
          imgIds: (window.SomaUI?.state?.stagedAttachments || []).map((a) => a.id),
          txtNames: (window.SomaUI?.state?.stagedTextAttachments || []).map((a) => a.name || a.filename || ""),
        }));
        // Edit Q2 (last) while turn_completed fires -> Q1 drains once, Q2 editing & private draft do NOT auto-send.
        if (await clickIfVisible(p.locator(".queue-action-btn").filter({ hasText: "编辑" }).last())) await delay(150);
        await p.locator(".session-item[title*=\"(demo-1)\"]").first().click();
        await p.waitForFunction(() => window.SomaUI?.state?.activeSessionId === "demo-1", null, { timeout: 5000 });
        await p.locator(".session-item[title*=\"(default)\"]").first().click();
        await p.waitForFunction(() => window.SomaUI?.state?.activeSessionId === "default", null, { timeout: 5000 });
        await delay(150);
        await p.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "turn_completed", output_text: "done" }));
        await delay(550);
        const s3Drained = turnHits.slice(s3TurnsStart);
        // Cancel edit of Q2 and delete remaining item cleanly via real Delete button.
        await clickIfVisible(p.locator("button", { hasText: /取消编辑/ }).first());
        await delay(120);
        const delBefore = await p.locator(".queue-action-btn").filter({ hasText: "删除" }).count();
        if (delBefore > 0) {
          await clickIfVisible(p.locator(".queue-action-btn").filter({ hasText: "删除" }).last());
          await delay(120);
        }
        const delAfter = await p.locator(".queue-action-btn").filter({ hasText: "删除" }).count();

        // Scenario 4: pure-image draft stash/restore + in-flight upload blocks clicking "编辑".
        await p.route("**/v1/attachments", async (r) => {
          if (r.request().method() !== "POST") return r.fallback();
          const fn = (r.request().postDataJSON() || {}).filename || "slow.png";
          if (fn === "slow-edit.png") await delay(900);
          return jsonResponse(r, { id: fn, filename: fn, media_type: "image/png", data_url: `data:image/png;base64,${PNG_DEMO.toString("base64")}` });
        });
        await p.evaluate(() => {
          window.SomaUI?.discardStashedDraft?.("default");
          window.SomaUI?.clearStagedAttachments?.("default");
          window.SomaUI?.clearStagedTextAttachments?.("default");
          document.getElementById("studio-input").value = "";
          window.SomaUI.handleBridgeEvent({ session_id: "default", type: "prompt_planned" });
        });
        await p.fill("#studio-input", "纯图暂存目标项");
        await p.press("#studio-input", "Enter");
        await delay(120);
        await p.fill("#studio-input", "");
        await p.setInputFiles("#composer-attachment-input", { name: "pure-draft.png", mimeType: "image/png", buffer: PNG_DRAFT });
        await p.waitForFunction(() => (window.SomaUI?.state?.stagedAttachments || []).some((a) => a.id === "pure-draft.png"), null, { timeout: 5000 });
        if (await clickIfVisible(p.locator(".queue-action-btn").filter({ hasText: "编辑" }).first())) await delay(150);
        const pureImgEditingIds = await p.evaluate(() => (window.SomaUI?.state?.stagedAttachments || []).map((a) => a.id));
        const pureImgCancelClicked = await clickIfVisible(p.locator("button", { hasText: /取消编辑/ }).first());
        if (pureImgCancelClicked) await delay(150);
        const pureImgAfterCancel = await p.evaluate(() => ({
          val: document.getElementById("studio-input")?.value || "",
          imgIds: (window.SomaUI?.state?.stagedAttachments || []).map((a) => a.id),
        }));
        await p.evaluate(() => {
          window.SomaUI?.clearStagedAttachments?.("default");
        });
        await p.setInputFiles("#composer-attachment-input", { name: "slow-edit.png", mimeType: "image/png", buffer: PNG_DEMO });
        await delay(100);
        const slowEditClicked = await clickIfVisible(p.locator(".queue-action-btn").filter({ hasText: "编辑" }).first());
        await delay(100);
        const blockedDuringUpload = slowEditClicked && await p.evaluate(() => (document.getElementById("studio-input")?.value || "") !== "纯图暂存目标项" && !window.SomaUI?.state?.editingQueueItemBySession?.get?.("default"));
        await delay(950);

        const checks = [
          { name: "editDoesNotMergeImages", ok: editingState.imgIds.join(",") === "demo.png" },
          { name: "stashNoticeVisible", ok: editingState.bodyText.includes("已暂存原草稿") },
          { name: "zeroAutoTurnsOnDrain", ok: turnsBeforeManualSubmit === 0 },
          { name: "manualEditedTurnExact", ok: Boolean(editedTurn) && editedTurn.content === "编辑后的说明" && editedTurn.attachment_ids.join(",") === "demo.png" },
          { name: "restoreStashedDraftManualOnly", ok: restoreVisible && turnsAfterRestore === turnsBeforeRestore && restoredDraft.val === "未发送的私人草稿" && restoredDraft.imgIds.join(",") === "draft.png" && Boolean(draftManualTurn) && draftManualTurn.attachment_ids.join(",") === "draft.png" },
          { name: "pureTextDraftNoAutoSend", ok: textEditAutoTurns === 0 },
          { name: "imagePlusTxtCancelRestores", ok: q1CancelClicked && afterCancelEdit.val === "图文私人草稿" && afterCancelEdit.imgIds.includes("draft.png") && afterCancelEdit.txtNames.includes("priv.txt") },
          { name: "dualQueueEditConcurrentDrain", ok: s3Drained.length === 1 && s3Drained[0].content.includes("Q1-首项") && delAfter === Math.max(0, delBefore - 1) },
          { name: "pureImageDraftCancelRestores", ok: pureImgCancelClicked && !pureImgEditingIds.includes("pure-draft.png") && pureImgAfterCancel.val === "" && pureImgAfterCancel.imgIds.join(",") === "pure-draft.png" },
          { name: "uploadInFlightBlocksEdit", ok: blockedDuringUpload },
        ];
        const report = { mocked: true, checks, editingState, turnsBeforeManualSubmit, editedTurn, restoreVisible, restoredDraft, draftManualTurn, textEditAutoTurns, afterCancelEdit, s3Drained, delBefore, delAfter, pureImgEditingIds, pureImgAfterCancel, blockedDuringUpload, turnHits };
        fs.writeFileSync(path.join(outDir, "v24-p0-1-queue-edit.json"), JSON.stringify(report, null, 2));
        const failedChecks = checks.filter((c) => !c.ok);
        assert(failedChecks.length === 0, `V24-P0-1 sub-scenario(s) failed: ${failedChecks.map((c) => c.name).join(", ")}`);
        return { scenariosPassed: checks.length, total: checks.length };
      } finally {
        await ctx.close();
      }
    });

    // -------------------------------------------------------------------------
    // V2.4 P0-2: Unified content validity & command classification across paths
    // -------------------------------------------------------------------------
    await runCheck(results, "V24-P0-2-UNIFIED-CONTENT-AND-SLASH", async () => {
      const TINY_PNG = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=", "base64");
      const TINY_B64 = TINY_PNG.toString("base64");
      const ctx = await browser.newContext({ viewport: { width: 1440, height: 920 } });
      const turnHits = [];
      try {
        const p = await ctx.newPage();
        lastActivePage = p;
        const m = createMockController();
        m.sessions = [{ session_id: "default", title: "会话 A（default）", model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio", workspace_root: "D:/Demo/Synoe", updated_at_ms: Date.now(), record_count: 2 }];
        await installInterceptors(p, m);
        await p.route("**/v1/gateway", (r) => r.request().method() === "GET" ? jsonResponse(r, { configured: true, has_auth: true, provider_id: "axon-local", api_format: "openai_compatible", endpoint_url: "http://127.0.0.1:11434/v1", default_model: "axon-default" }) : r.fallback());
        await p.route("**/v1/attachments", (r) => r.request().method() === "POST" ? jsonResponse(r, { id: "from-A", filename: "demo.png", media_type: "image/png", data_url: `data:image/png;base64,${TINY_B64}` }) : r.fallback());
        await p.route("**/v1/attachments/*", (r) => jsonResponse(r, { id: "from-A", filename: "demo.png", media_type: "image/png", data_url: `data:image/png;base64,${TINY_B64}` }));
        await p.route("**/v1/sessions/*/turns", (r) => {
          const b = r.request().postDataJSON() || {};
          turnHits.push({ content: b.content || "", attachment_ids: b.attachment_ids || [] });
          return jsonResponse(r, { ok: true });
        });
        await p.goto(`${baseUrl}/`, { waitUntil: "domcontentloaded" });
        await waitPageReady(p, { requireGateway: true });

        // Scenario 1 (clickOnly/imageOnly): pure image direct send (click & Enter) -> 0 turns, image preserved!
        await p.setInputFiles("#composer-attachment-input", { name: "demo.png", mimeType: "image/png", buffer: TINY_PNG });
        await p.waitForFunction(() => (window.SomaUI?.state?.stagedAttachments || []).some((a) => a.id === "from-A"), null, { timeout: 5000 });
        await p.fill("#studio-input", "");
        await p.locator("#btn-studio-send").click();
        await delay(250);
        const afterClickOnly = await p.evaluate(() => ({ imgIds: (window.SomaUI?.state?.stagedAttachments || []).map((a) => a.id), focused: document.activeElement?.id === "studio-input" }));
        await p.press("#studio-input", "Enter");
        await delay(200);
        const pureImgDirectTurns = turnHits.length;

        // Scenario 2 (queueCheck): pure image while running -> blocked, not silently queued and dropped!
        await p.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "prompt_planned" }));
        await p.press("#studio-input", "Enter");
        await delay(200);
        const qAfterPureImg = await p.evaluate(() => ({ qLen: (window.SomaUI?.state?.queuedMessages?.get?.("default") || []).length, imgIds: (window.SomaUI?.state?.stagedAttachments || []).map((a) => a.id) }));

        // Scenario 3 (slashQueue): "/docs/notes.md 说明这张图" + image enqueued -> drained as normal message carrying ["from-A"] (0 unknown command error)!
        await p.fill("#studio-input", "/docs/notes.md 说明这张图");
        await p.press("#studio-input", "Enter");
        await delay(200);
        await p.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "turn_completed", output_text: "done" }));
        await delay(650);
        const slashQueueTurn = turnHits.find((h) => h.content.includes("/docs/notes.md 说明这张图"));
        await p.screenshot({ path: path.join(outDir, "v24-p0-2-content-slash.png") });

        // Scenario 4 (slashDirect): direct send "/docs/notes.md 直接" + image -> normal message carrying ["from-A"].
        await p.setInputFiles("#composer-attachment-input", { name: "demo.png", mimeType: "image/png", buffer: TINY_PNG });
        await p.waitForFunction(() => (window.SomaUI?.state?.stagedAttachments || []).some((a) => a.id === "from-A"), null, { timeout: 5000 });
        await p.fill("#studio-input", "/docs/notes.md 直接");
        await p.press("#studio-input", "Enter");
        await delay(300);
        const slashDirectTurn = turnHits.find((h) => h.content.includes("/docs/notes.md 直接"));

        // Scenario 5: unknown command without attachments restores input.
        await p.fill("#studio-input", "/nonexistent-v24 arg");
        await p.press("#studio-input", "Enter");
        await delay(250);
        const unknownCmdRestored = await p.locator("#studio-input").inputValue();

        // Scenario 6: multi-image + whitespace blocked & preserved, adding text sends once with both images.
        await p.evaluate(() => {
          window.SomaUI?.clearStagedAttachments?.("default");
          window.SomaUI?.clearStagedTextAttachments?.("default");
        });
        await p.route("**/v1/attachments", (r) => {
          if (r.request().method() !== "POST") return r.fallback();
          const fn = (r.request().postDataJSON() || {}).filename || "m.png";
          return jsonResponse(r, { id: fn, filename: fn, media_type: "image/png", data_url: `data:image/png;base64,${TINY_B64}` });
        });
        await p.setInputFiles("#composer-attachment-input", [
          { name: "m1.png", mimeType: "image/png", buffer: TINY_PNG },
          { name: "m2.png", mimeType: "image/png", buffer: TINY_PNG },
        ]);
        await p.waitForFunction(() => (window.SomaUI?.state?.stagedAttachments || []).length === 2, null, { timeout: 5000 });
        const beforeMultiWs = turnHits.length;
        await p.fill("#studio-input", "   \n  ");
        await p.locator("#btn-studio-send").click();
        await delay(150);
        const multiWsTurns = turnHits.length - beforeMultiWs;
        const multiWsImgs = await p.evaluate(() => (window.SomaUI?.state?.stagedAttachments || []).map((a) => a.id));
        await p.fill("#studio-input", "双图补字发送");
        await p.press("#studio-input", "Enter");
        await delay(250);
        const multiFilledTurn = turnHits[beforeMultiWs] || null;

        // Scenario 7: pure TXT and path+TXT valid messages + normal /help command.
        const beforeTxt = turnHits.length;
        await p.evaluate(() => {
          const dt = new DataTransfer();
          dt.items.add(new File(["TXT_BODY_V24"], "note.txt", { type: "text/plain" }));
          document.querySelector(".center-stage").dispatchEvent(new DragEvent("drop", { dataTransfer: dt, bubbles: true, cancelable: true }));
        });
        await delay(150);
        await p.fill("#studio-input", "");
        await p.press("#studio-input", "Enter");
        await delay(250);
        const pureTxtTurn = turnHits[beforeTxt] || null;
        await p.evaluate(() => {
          const dt = new DataTransfer();
          dt.items.add(new File(["PATH_TXT_V24"], "p.txt", { type: "text/plain" }));
          document.querySelector(".center-stage").dispatchEvent(new DragEvent("drop", { dataTransfer: dt, bubbles: true, cancelable: true }));
        });
        await delay(150);
        await p.fill("#studio-input", "/docs/readme.md 结合附件");
        await p.press("#studio-input", "Enter");
        await delay(250);
        const pathTxtTurn = turnHits[beforeTxt + 1] || null;
        const beforeHelp = turnHits.length;
        await p.fill("#studio-input", "/help");
        await p.press("#studio-input", "Enter");
        await delay(200);
        const helpTurnDelta = turnHits.length - beforeHelp;

        // Scenario 8: "/docs/notes.md 纠偏图" + image via steer ("立即纠偏").
        await p.route("**/v1/sessions/*/cancel", (r) => jsonResponse(r, { ok: true, cancelled: false }));
        await p.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "prompt_planned" }));
        await p.setInputFiles("#composer-attachment-input", { name: "steer-slash.png", mimeType: "image/png", buffer: TINY_PNG });
        await p.waitForFunction(() => (window.SomaUI?.state?.stagedAttachments || []).some((a) => a.id === "steer-slash.png"), null, { timeout: 5000 });
        await p.fill("#studio-input", "/docs/notes.md 纠偏图");
        await p.press("#studio-input", "Enter");
        await delay(150);
        await p.getByRole("button", { name: "立即纠偏", exact: true }).last().click();
        await delay(350);
        const slashSteerTurn = turnHits.find((h) => h.content.includes("/docs/notes.md 纠偏图"));

        // Scenario 9: isolated context for "/docs/notes.md 恢复" + image via gateway save resume & dry-run.
        const gwCtx = await browser.newContext({ viewport: { width: 1440, height: 920 } });
        let slashResumeTurn = null;
        let slashDryRunTurn = null;
        try {
          const gp = await gwCtx.newPage();
          const gm = createMockController();
          let gwEnabled = false;
          await installInterceptors(gp, gm);
          await gp.route("**/v1/gateway", (r) => r.request().method() === "GET" ? jsonResponse(r, { configured: gwEnabled, has_auth: gwEnabled, provider_id: "custom", endpoint_url: "https://example.invalid/v1", default_model: "demo" }) : r.fallback());
          await gp.route("**/desktop/gateway/activate", (r) => { gwEnabled = true; return jsonResponse(r, { ok: true, saved_providers: ["custom"] }); });
          await gp.route("**/v1/attachments", (r) => r.request().method() === "POST" ? jsonResponse(r, { id: "gw-slash.png", filename: "gw-slash.png", media_type: "image/png", data_url: `data:image/png;base64,${TINY_B64}` }) : r.fallback());
          await gp.route("**/v1/attachments/*", (r) => jsonResponse(r, { ok: true }));
          const gHits = [];
          await gp.route("**/v1/sessions/*/turns", (r) => {
            const b = r.request().postDataJSON() || {};
            gHits.push({ content: b.content || "", attachment_ids: b.attachment_ids || [], dry_run: Boolean(b.dry_run) });
            return jsonResponse(r, { ok: true });
          });
          await gp.goto(`${baseUrl}/`, { waitUntil: "domcontentloaded" });
          await waitPageReady(gp);
          await gp.evaluate(() => window.SomaUI?.upsertProvider?.({ name: "示例", provider_id: "custom", endpoint_url: "https://example.invalid/v1", default_model: "demo", storage_mode: "vault" }));
          await delay(150);
          await gp.setInputFiles("#composer-attachment-input", { name: "gw-slash.png", mimeType: "image/png", buffer: TINY_PNG });
          await gp.waitForFunction(() => (window.SomaUI?.state?.stagedAttachments || []).some((a) => a.id === "gw-slash.png"), null, { timeout: 5000 });
          await gp.fill("#studio-input", "/docs/notes.md 恢复");
          await gp.press("#studio-input", "Enter");
          await selectFirstGatewayProvider(gp);
          await clickStable(gp.locator("#btn-gw-save"));
          await gp.waitForSelector("#gateway-dialog", { state: "hidden", timeout: 5000 }).catch(() => {});
          for (let attempt = 0; attempt < 20; attempt += 1) {
            slashResumeTurn = gHits.find((h) => h.content.includes("/docs/notes.md 恢复")) || null;
            if (slashResumeTurn) break;
            await delay(100);
          }
          // Now dry-run path on unconfigured gateway with "/docs/notes.md 预览" + image.
          gwEnabled = false;
          await gp.evaluate(() => window.SomaUI?.refreshGatewayStatus?.());
          await delay(150);
          await gp.setInputFiles("#composer-attachment-input", { name: "gw-slash.png", mimeType: "image/png", buffer: TINY_PNG });
          await gp.waitForFunction(() => (window.SomaUI?.state?.stagedAttachments || []).some((a) => a.id === "gw-slash.png"), null, { timeout: 5000 });
          await gp.fill("#studio-input", "/docs/notes.md 预览");
          await gp.press("#studio-input", "Enter");
          await gp.waitForSelector("#gateway-dialog[open]", { timeout: 5000 });
          await gp.locator("#btn-gw-continue-dryrun").click();
          await delay(400);
          slashDryRunTurn = gHits.find((h) => h.content.includes("/docs/notes.md 预览")) || null;
        } finally {
          await gwCtx.close();
        }

        const checks = [
          { name: "pureImageDirectBlockedAndPreserved", ok: pureImgDirectTurns === 0 && afterClickOnly.imgIds.join(",") === "from-A" },
          { name: "pureImageQueueBlockedAndPreserved", ok: qAfterPureImg.qLen === 0 && qAfterPureImg.imgIds.join(",") === "from-A" },
          { name: "slashWithImageQueueSentAsMessage", ok: Boolean(slashQueueTurn) && slashQueueTurn.attachment_ids.join(",") === "from-A" },
          { name: "slashWithImageDirectSentAsMessage", ok: Boolean(slashDirectTurn) && slashDirectTurn.attachment_ids.join(",") === "from-A" },
          { name: "unknownCommandRestoresInput", ok: unknownCmdRestored === "/nonexistent-v24 arg" },
          { name: "multiImageWhitespaceBlockedThenSentOnce", ok: multiWsTurns === 0 && multiWsImgs.length === 2 && Boolean(multiFilledTurn) && multiFilledTurn.attachment_ids.length === 2 },
          { name: "pureTxtPathTxtAndHelpCommand", ok: Boolean(pureTxtTurn) && pureTxtTurn.content.includes("TXT_BODY_V24") && Boolean(pathTxtTurn) && pathTxtTurn.content.includes("PATH_TXT_V24") && helpTurnDelta === 0 },
          { name: "slashWithImageSteerSentAsMessage", ok: Boolean(slashSteerTurn) && slashSteerTurn.attachment_ids.includes("steer-slash.png") },
          { name: "slashWithImageGatewayResume", ok: Boolean(slashResumeTurn) && slashResumeTurn.attachment_ids.includes("gw-slash.png") },
          { name: "slashWithImageDryRun", ok: Boolean(slashDryRunTurn) && slashDryRunTurn.attachment_ids.includes("gw-slash.png") },
        ];
        const report = { mocked: true, checks, pureImgDirectTurns, afterClickOnly, qAfterPureImg, slashQueueTurn, slashDirectTurn, unknownCmdRestored, multiWsTurns, multiWsImgs, multiFilledTurn, pureTxtTurn, pathTxtTurn, helpTurnDelta, slashSteerTurn, slashResumeTurn, slashDryRunTurn, turnHits };
        fs.writeFileSync(path.join(outDir, "v24-p0-2-content-slash.json"), JSON.stringify(report, null, 2));
        const failedChecks = checks.filter((c) => !c.ok);
        assert(failedChecks.length === 0, `V24-P0-2 sub-scenario(s) failed: ${failedChecks.map((c) => c.name).join(", ")}`);
        return { scenariosPassed: checks.length, total: checks.length };
      } finally {
        await ctx.close();
      }
    });

    // -------------------------------------------------------------------------
    // V2.4 P0-3: Late failure strictly routed back to origin session (no B leak)
    // -------------------------------------------------------------------------
    await runCheck(results, "V24-P0-3-LATE-FAILURE-RECOVERY", async () => {
      const TINY_PNG = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=", "base64");
      const TINY_B64 = TINY_PNG.toString("base64");
      const runLateCase = async (mode) => {
        const ctx = await browser.newContext({ viewport: { width: 1440, height: 920 } });
        let release;
        const gate = new Promise((res) => { release = res; });
        const turnHits = [];
        try {
          const p = await ctx.newPage();
          lastActivePage = p;
          const m = createMockController();
          m.sessions = [
            { session_id: "default", title: "会话 A（default）", model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio", workspace_root: "D:/Demo/Synoe", updated_at_ms: Date.now(), record_count: 2 },
            { session_id: "demo-1", title: "会话 B（demo-1）", model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio", workspace_root: "D:/Demo/Synoe", updated_at_ms: Date.now() - 1000, record_count: 2 },
            { session_id: "demo-2", title: "会话 C（demo-2）", model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio", workspace_root: "D:/Demo/Synoe", updated_at_ms: Date.now() - 2000, record_count: 2 },
          ];
          await installInterceptors(p, m);
          await p.route("**/v1/gateway", (r) => r.request().method() === "GET" ? jsonResponse(r, { configured: true, has_auth: true, provider_id: "axon-local", api_format: "openai_compatible", endpoint_url: "http://127.0.0.1:11434/v1", default_model: "axon-default" }) : r.fallback());
          await p.route("**/v1/attachments", (r) => {
            if (r.request().method() !== "POST") return r.fallback();
            const fn = (r.request().postDataJSON() || {}).filename || "from-A.png";
            const id = fn === "B.png" ? "from-B" : "from-A";
            return jsonResponse(r, { id, filename: fn, media_type: "image/png", data_url: `data:image/png;base64,${TINY_B64}` });
          });
          await p.route("**/v1/attachments/*", (r) => jsonResponse(r, { ok: true }));
          await p.route("**/v1/sessions/*/turns", async (r) => {
            const b = r.request().postDataJSON() || {};
            const sid = (new URL(r.request().url()).pathname.match(/\/v1\/sessions\/([^/]+)\/turns$/) || [])[1] || "";
            turnHits.push({ sid: decodeURIComponent(sid), content: b.content || "", attachment_ids: b.attachment_ids || [] });
            if (mode === "realTimerTimeout") {
              await delay(1800);
              return jsonResponse(r, { ok: true }).catch(() => {});
            }
            await gate;
            if (mode === "abort") return r.abort("failed");
            if (mode === "lateSuccess") return jsonResponse(r, { ok: true });
            const status = mode === "late504" ? 504 : mode === "late500" ? 500 : 503;
            return jsonResponse(r, { error: "A-only TEST error" }, status);
          });
          await p.goto(`${baseUrl}/`, { waitUntil: "domcontentloaded" });
          await p.waitForFunction(() => Boolean(window.SomaUI?.state?.activeSessionId === "default" && window.SomaUI?.state?.gateway?.configured === true), null, { timeout: 10000 });
          await delay(150);
          if (mode === "realTimerTimeout") {
            await p.evaluate(() => {
              if (window.SomaAPI?.requestTimeouts) window.SomaAPI.requestTimeouts.submitMs = 900;
            });
          }
          const sel = async (sid) => {
            await p.locator(`.session-item[title*="(${sid})"]`).first().click();
            await p.waitForFunction((target) => window.SomaUI?.state?.activeSessionId === target, sid, { timeout: 5000 });
            await delay(180);
          };

          await p.fill("#studio-input", "只给 A 的草稿");
          await p.setInputFiles("#composer-attachment-input", { name: "demo.png", mimeType: "image/png", buffer: TINY_PNG });
          await p.waitForFunction(() => (window.SomaUI?.state?.stagedAttachments || []).some((a) => a.id === "from-A"), null, { timeout: 5000 });
          await p.press("#studio-input", "Enter");
          await delay(mode === "realTimerTimeout" ? 60 : 200);
          if (mode !== "stay503") {
            await sel("demo-1");
            await p.fill("#studio-input", "B 的独立内容");
            if (mode === "late503") {
              await p.setInputFiles("#composer-attachment-input", { name: "B.png", mimeType: "image/png", buffer: TINY_PNG });
              await p.waitForFunction(() => (window.SomaUI?.state?.stagedAttachments || []).some((a) => a.id === "from-B"), null, { timeout: 5000 });
            }
            if (mode === "aHasNewDraft") {
              await sel("default");
              await p.fill("#studio-input", "A 的新草稿");
              await sel("demo-1");
            }
            if (mode === "deleteA") {
              m.sessions = m.sessions.filter((s) => s.session_id !== "default");
              await p.evaluate(async () => {
                if (window.SomaUI?.refreshSessions) await window.SomaUI.refreshSessions();
                if (window.SomaUI?.purgeSessionState) window.SomaUI.purgeSessionState("default");
              });
            }
            if (mode === "abToC") {
              await sel("demo-2");
            }
          }
          if (mode !== "realTimerTimeout") release();
          await delay(mode === "realTimerTimeout" ? 1050 : 500);
          if (mode === "late503") await p.screenshot({ path: path.join(outDir, "v24-p0-3-late-failure.png") });
          const bCheck = await p.evaluate(() => ({
            val: document.getElementById("studio-input")?.value || "",
            imgIds: (window.SomaUI?.state?.stagedAttachments || []).map((a) => a.id),
            leakedLines: document.body.innerText.split("\n").filter((y) => /TEST error|SUBMIT|已保留内容/.test(y)),
            toast: document.getElementById("studio-toast")?.textContent?.trim() || "",
          }));
          if (mode === "realTimerTimeout") {
            await p.evaluate(() => {
              if (window.SomaAPI?.requestTimeouts) window.SomaAPI.requestTimeouts.submitMs = 0;
            });
          }
          if (mode === "deleteA") {
            const existsInList = await p.evaluate(() => (window.SomaUI?.state?.sessions || []).some((s) => s.session_id === "default"));
            const storedFailed = await p.evaluate(() => (window.SomaUI?.state?.failedSubmissionsBySession?.get?.("default") || []).length);
            return { mode, bCheck, existsInList, storedFailed, turnHits };
          }
          if (mode !== "stay503") {
            await sel("default");
            await delay(200);
          }
          let loadedViaBtn = null;
          if (mode === "aHasNewDraft") {
            const loadBtn = p.locator("button", { hasText: /载入到输入框/ }).first();
            if ((await loadBtn.count()) > 0 && (await loadBtn.isVisible())) {
              await loadBtn.click();
              await delay(150);
              loadedViaBtn = await p.evaluate(() => ({
                val: document.getElementById("studio-input")?.value || "",
                imgIds: (window.SomaUI?.state?.stagedAttachments || []).map((a) => a.id),
              }));
            }
          }
          const aReturned = await p.evaluate(() => ({
            val: document.getElementById("studio-input")?.value || "",
            imgIds: (window.SomaUI?.state?.stagedAttachments || []).map((a) => a.id),
            failedCount: (window.SomaUI?.state?.failedSubmissionsBySession?.get?.("default") || []).length,
            textPresent: document.body.innerText.includes("只给 A 的草稿"),
          }));
          return { mode, bCheck, aReturned, loadedViaBtn, turnHits };
        } finally {
          if (release) release();
          await ctx.close();
        }
      };

      const late503 = await runLateCase("late503");
      const late500 = await runLateCase("late500");
      const stay503 = await runLateCase("stay503");
      const late504 = await runLateCase("late504");
      const lateAbort = await runLateCase("abort");
      const lateRealTimeout = await runLateCase("realTimerTimeout");
      const lateSuccess = await runLateCase("lateSuccess");
      const abToC = await runLateCase("abToC");
      const aHasNewDraft = await runLateCase("aHasNewDraft");
      const deleteA = await runLateCase("deleteA");

      const okCase = (r) =>
        r.bCheck.val === "B 的独立内容" &&
        r.bCheck.leakedLines.length === 0 &&
        !r.bCheck.toast.includes("A-only TEST error") &&
        (r.aReturned.val === "只给 A 的草稿" || r.aReturned.failedCount > 0) &&
        r.turnHits.length === 1;

      const checks = [
        { name: "late503IsolatedAndBImageIntact", ok: okCase(late503) && late503.bCheck.imgIds.join(",") === "from-B" },
        { name: "late500IsolatedAndRecovered", ok: okCase(late500) },
        { name: "stay503RecoversInA", ok: stay503.aReturned.val === "只给 A 的草稿" && stay503.aReturned.imgIds.includes("from-A") },
        { name: "late504IsolatedAndNoReplay", ok: okCase(late504) },
        { name: "lateAbortIsolatedAndNoReplay", ok: okCase(lateAbort) },
        { name: "realTimerTimeoutIsolatedAndNoReplay", ok: okCase(lateRealTimeout) },
        { name: "lateSuccessNoBLeak", ok: lateSuccess.bCheck.val === "B 的独立内容" && lateSuccess.bCheck.leakedLines.length === 0 },
        { name: "abToCIsolatedAndRecovered", ok: abToC.bCheck.leakedLines.length === 0 && (abToC.aReturned.val === "只给 A 的草稿" || abToC.aReturned.failedCount > 0) },
        { name: "aHasNewDraftLoadsViaButton", ok: aHasNewDraft.bCheck.leakedLines.length === 0 && Boolean(aHasNewDraft.loadedViaBtn) && aHasNewDraft.loadedViaBtn.val === "只给 A 的草稿" && aHasNewDraft.loadedViaBtn.imgIds.includes("from-A") },
        { name: "deleteANoResurrectNoLeak", ok: !deleteA.existsInList && deleteA.storedFailed === 0 && deleteA.bCheck.leakedLines.length === 0 },
      ];
      const report = { mocked: true, checks, late503, late500, stay503, late504, lateAbort, lateRealTimeout, lateSuccess, abToC, aHasNewDraft, deleteA };
      fs.writeFileSync(path.join(outDir, "v24-p0-3-late-failure.json"), JSON.stringify(report, null, 2));
      const failedChecks = checks.filter((c) => !c.ok);
      assert(failedChecks.length === 0, `V24-P0-3 sub-scenario(s) failed: ${failedChecks.map((c) => c.name).join(", ")}`);
      return { scenariosPassed: checks.length, total: checks.length };
    });

    // -------------------------------------------------------------------------
    // V2.5 P0-1: Geek & non-Studio entries MUST NOT carry/clear Studio attachments
    // -------------------------------------------------------------------------
    await runCheck(results, "V25-P0-1-GEEK-NO-STUDIO-ATTACHMENTS", async () => {
      const TINY_PNG = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=", "base64");
      const TINY_B64 = TINY_PNG.toString("base64");
      const ctx = await browser.newContext({ viewport: { width: 1440, height: 920 } });
      const turnHits = [];
      let releaseLate = null;
      let holdNextGeek = false;
      let releaseSlowUpload = null;
      let holdSlowUpload = false;
      try {
        const p = await ctx.newPage();
        lastActivePage = p;
        const m = createMockController();
        m.sessions = [
          { session_id: "default", title: "会话 A（default）", model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio", workspace_root: "D:/Demo/Synoe", updated_at_ms: Date.now(), record_count: 2 },
          { session_id: "demo-1", title: "会话 B（demo-1）", model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio", workspace_root: "D:/Demo/Synoe", updated_at_ms: Date.now() - 1000, record_count: 2 },
        ];
        await installInterceptors(p, m);
        await p.route("**/v1/gateway", (r) => r.request().method() === "GET" ? jsonResponse(r, { configured: true, has_auth: true, provider_id: "axon-local", api_format: "openai_compatible", endpoint_url: "http://127.0.0.1:11434/v1", default_model: "axon-default" }) : r.fallback());
        await p.route("**/v1/attachments", async (r) => {
          if (r.request().method() !== "POST") return r.fallback();
          const fn = (r.request().postDataJSON() || {}).filename || "demo.png";
          const id = fn === "demo.png" ? "from-A" : fn;
          if (holdSlowUpload && fn === "inflight.png") {
            await new Promise((res) => { releaseSlowUpload = res; });
          }
          return jsonResponse(r, { id, filename: fn, media_type: "image/png", data_url: `data:image/png;base64,${TINY_B64}` });
        });
        await p.route("**/v1/attachments/*", (r) => jsonResponse(r, { ok: true }));
        await p.route("**/v1/sessions/*/turns", async (r) => {
          const b = r.request().postDataJSON() || {};
          const sid = decodeURIComponent((new URL(r.request().url()).pathname.match(/\/v1\/sessions\/([^/]+)\/turns$/) || [])[1] || "");
          turnHits.push({ sid, content: b.content || "", attachment_ids: b.attachment_ids || [], dry_run: Boolean(b.dry_run) });
          if (holdNextGeek) {
            holdNextGeek = false;
            await new Promise((res) => { releaseLate = res; });
            return jsonResponse(r, { error: "Geek A-only TEST 503" }, 503);
          }
          return jsonResponse(r, { ok: true });
        });
        await p.goto(`${baseUrl}/`, { waitUntil: "domcontentloaded" });
        await waitPageReady(p, { requireGateway: true });

        // 1. Core repro (geekSend.part): Studio draft + from-A + TXT -> Ctrl+Shift+T -> Geek plain text -> 0 attachments -> return Studio intact -> Studio manual send carries from-A.
        await p.fill("#studio-input", "仅供 Studio 的未发草稿");
        await p.setInputFiles("#composer-attachment-input", { name: "demo.png", mimeType: "image/png", buffer: TINY_PNG });
        await p.waitForFunction(() => (window.SomaUI?.state?.stagedAttachments || []).some((a) => a.id === "from-A"), null, { timeout: 5000 });
        await p.evaluate(() => {
          const dt = new DataTransfer();
          dt.items.add(new File(["STUDIO_TXT_V25"], "priv.txt", { type: "text/plain" }));
          document.querySelector(".center-stage").dispatchEvent(new DragEvent("drop", { dataTransfer: dt, bubbles: true, cancelable: true }));
        });
        await delay(150);
        await p.keyboard.press("Control+Shift+T");
        await p.locator("#geek-input").waitFor({ state: "visible", timeout: 5000 });
        const geekInitial = await p.evaluate(() => ({
          geekVal: document.getElementById("geek-input")?.value || "",
          previewVisible: Boolean(document.querySelector("#composer-attachments img") && document.querySelector("#composer-attachments img").offsetParent !== null),
        }));
        await p.fill("#geek-input", "仅在 Geek 提问的纯文字");
        await p.press("#geek-input", "Enter");
        await delay(300);
        const geekTurn = turnHits.find((h) => h.content.includes("仅在 Geek 提问的纯文字")) || null;
        await p.screenshot({ path: path.join(outDir, "v25-p0-1-geek-attachments.png") });
        await p.keyboard.press("Control+Shift+T");
        await p.locator("#studio-input").waitFor({ state: "visible", timeout: 5000 });
        await delay(150);
        const studioAfterGeek = await p.evaluate(() => ({
          val: document.getElementById("studio-input")?.value || "",
          imgIds: (window.SomaUI?.state?.stagedAttachments || []).map((a) => a.id),
          txtNames: (window.SomaUI?.state?.stagedTextAttachments || []).map((a) => a.name || a.filename || ""),
        }));
        // Studio manual send MUST carry from-A once.
        await p.press("#studio-input", "Enter");
        await delay(300);
        const studioManualTurn = turnHits.find((h) => h.content.includes("仅供 Studio 的未发草稿")) || null;

        // 2. Round-trip Studio -> Geek -> B -> A -> Studio keeps Studio draft & image intact.
        await p.fill("#studio-input", "往返保留草稿");
        await p.setInputFiles("#composer-attachment-input", { name: "rt.png", mimeType: "image/png", buffer: TINY_PNG });
        await p.waitForFunction(() => (window.SomaUI?.state?.stagedAttachments || []).some((a) => a.id === "rt.png"), null, { timeout: 5000 });
        await p.keyboard.press("Control+Shift+T");
        await p.locator("#geek-input").waitFor({ state: "visible", timeout: 5000 });
        await p.evaluate(() => window.SomaUI?.selectSession?.("demo-1"));
        await p.waitForFunction(() => window.SomaUI?.state?.activeSessionId === "demo-1", null, { timeout: 5000 });
        await delay(120);
        await p.evaluate(() => window.SomaUI?.selectSession?.("default"));
        await p.waitForFunction(() => window.SomaUI?.state?.activeSessionId === "default", null, { timeout: 5000 });
        await p.keyboard.press("Control+Shift+T");
        await p.locator("#studio-input").waitFor({ state: "visible", timeout: 5000 });
        const afterRoundTrip = await p.evaluate(() => ({
          val: document.getElementById("studio-input")?.value || "",
          imgIds: (window.SomaUI?.state?.stagedAttachments || []).map((a) => a.id),
        }));

        // 3. Studio in-flight upload -> switch to Geek -> Geek sends plain text -> 0 attachment_ids; return Studio -> upload completes intact.
        await p.evaluate(() => { window.SomaUI?.clearStagedAttachments?.("default"); });
        holdSlowUpload = true;
        await p.setInputFiles("#composer-attachment-input", { name: "inflight.png", mimeType: "image/png", buffer: TINY_PNG });
        await delay(150);
        await p.keyboard.press("Control+Shift+T");
        await p.locator("#geek-input").waitFor({ state: "visible", timeout: 5000 });
        await p.fill("#geek-input", "在途上传期间 Geek");
        await p.press("#geek-input", "Enter");
        await delay(250);
        const geekDuringUploadTurn = turnHits.find((h) => h.content.includes("在途上传期间 Geek")) || null;
        if (releaseSlowUpload) releaseSlowUpload();
        holdSlowUpload = false;
        await p.keyboard.press("Control+Shift+T");
        await p.locator("#studio-input").waitFor({ state: "visible", timeout: 5000 });
        await delay(250);
        const studioAfterInflight = await p.evaluate(() => (window.SomaUI?.state?.stagedAttachments || []).map((a) => a.id));

        // 4. Geek late 503 strictly isolated to A (zero B leak, Studio draft untouched).
        await p.keyboard.press("Control+Shift+T");
        await p.locator("#geek-input").waitFor({ state: "visible", timeout: 5000 });
        holdNextGeek = true;
        await p.fill("#geek-input", "Geek 迟到请求");
        await p.press("#geek-input", "Enter");
        await delay(100);
        await p.evaluate(() => window.SomaUI?.selectSession?.("demo-1"));
        await p.waitForFunction(() => window.SomaUI?.state?.activeSessionId === "demo-1", null, { timeout: 5000 });
        await p.fill("#geek-input", "B 的 Geek 内容");
        if (releaseLate) releaseLate();
        await delay(400);
        const bGeekCheck = await p.evaluate(() => ({
          geekVal: document.getElementById("geek-input")?.value || "",
          toast: document.getElementById("studio-toast")?.textContent?.trim() || "",
          leaked: /Geek A-only TEST 503|Geek 迟到请求/.test(document.body.innerText),
        }));
        await p.evaluate(() => window.SomaUI?.selectSession?.("default"));
        await p.waitForFunction(() => window.SomaUI?.state?.activeSessionId === "default", null, { timeout: 5000 });
        await p.keyboard.press("Control+Shift+T");
        await p.locator("#studio-input").waitFor({ state: "visible", timeout: 5000 });
        const studioAfterGeekLate503 = await p.evaluate(() => ({
          val: document.getElementById("studio-input")?.value || "",
          imgIds: (window.SomaUI?.state?.stagedAttachments || []).map((a) => a.id),
        }));

        // 5. /live slash command does NOT carry or clear Studio hidden attachments.
        await p.fill("#studio-input", "/live 仅文字探测");
        const beforeLiveCount = turnHits.length;
        await p.evaluate(() => window.SomaUI?.executeSlashCommand?.("/live 仅文字探测"));
        await delay(250);
        const liveTurns = turnHits.slice(beforeLiveCount);
        const studioAfterLive = await p.evaluate(() => (window.SomaUI?.state?.stagedAttachments || []).map((a) => a.id));

        // 6. Isolated unconfigured gateway context: Geek dry-run & missing_auth save carry ZERO Studio hidden attachments.
        const gwCtx = await browser.newContext({ viewport: { width: 1440, height: 920 } });
        let gwEnabled = false;
        let gwHasAuth = false;
        const gHits = [];
        const gwTimeline = [];
        const gwT0 = Date.now();
        const gwActivateLog = [];
        let geekAuthTurn = null;
        let geekAuthTurnsAll = [];
        let geekAuthObs = null;
        let geekDryTurn = null;
        let geekDryTurnsAll = [];
        let geekDryObs = null;
        let starterEntryAudit = null;
        let studioKeptOnGw = [];
        try {
          const gp = await gwCtx.newPage();
          const gm = createMockController();
          gm.recordsBySession.set("default", []);
          await installInterceptors(gp, gm);
          await gp.route("**/v1/gateway", (r) => {
            if (r.request().method() !== "GET") return r.fallback();
            const payload = { configured: gwEnabled, has_auth: gwHasAuth, provider_id: "custom", endpoint_url: "https://example.invalid/v1", default_model: "demo" };
            gwTimeline.push({ at: Date.now() - gwT0, event: "gateway_get", configured: gwEnabled, has_auth: gwHasAuth });
            return jsonResponse(r, payload);
          });
          await gp.route("**/desktop/gateway/activate", (r) => {
            gwEnabled = true;
            gwHasAuth = true;
            gwActivateLog.push({ at: Date.now() - gwT0, status: 200 });
            gwTimeline.push({ at: Date.now() - gwT0, event: "activate_200" });
            return jsonResponse(r, { ok: true, saved_providers: ["custom"] });
          });
          await gp.route("**/v1/attachments", (r) => r.request().method() === "POST" ? jsonResponse(r, { id: "hidden-gw.png", filename: "hidden-gw.png", media_type: "image/png", data_url: `data:image/png;base64,${TINY_B64}` }) : r.fallback());
          await gp.route("**/v1/attachments/*", (r) => jsonResponse(r, { ok: true }));
          await gp.route("**/v1/sessions/*/turns", (r) => {
            const b = r.request().postDataJSON() || {};
            const sid = decodeURIComponent((new URL(r.request().url()).pathname.match(/\/v1\/sessions\/([^/]+)\/turns$/) || [])[1] || "");
            const hit = { at: Date.now() - gwT0, sid, content: b.content || "", attachment_ids: b.attachment_ids || [], dry_run: Boolean(b.dry_run) };
            gHits.push(hit);
            gwTimeline.push({ at: hit.at, event: "turn", sid, content: hit.content, dry_run: hit.dry_run, attachment_ids: hit.attachment_ids });
            return jsonResponse(r, { ok: true });
          });
          await gp.goto(`${baseUrl}/`, { waitUntil: "domcontentloaded" });
          await waitPageReady(gp);
          await gp.evaluate(() => window.SomaUI?.upsertProvider?.({ name: "示例", provider_id: "custom", endpoint_url: "https://example.invalid/v1", default_model: "demo", storage_mode: "vault" }));
          await gp.setInputFiles("#composer-attachment-input", { name: "hidden-gw.png", mimeType: "image/png", buffer: TINY_PNG });
          await gp.waitForFunction(() => (window.SomaUI?.state?.stagedAttachments || []).some((a) => a.id === "hidden-gw.png"), null, { timeout: 5000 });
          // C2: deprecated [data-starter] entry audited explicitly as not_applicable (never empty-array .every pseudo-pass).
          const starterDomCount = await gp.locator("[data-starter]").count();
          starterEntryAudit = {
            status: starterDomCount === 0 ? "not_applicable" : "present",
            domCount: starterDomCount,
            reason: "index.html has 0 [data-starter] elements; dead listener at app.js:719 still passes explicit attachmentIds: []",
          };

          // Step 6a: Geek missing_auth -> MUST open dialog (NO .catch(() => false) swallowing!) -> save -> observe 350ms window.
          gwEnabled = true;
          gwHasAuth = false;
          await gp.evaluate(() => window.SomaUI?.refreshGatewayStatus?.());
          await gp.waitForFunction(() => window.SomaUI?.state?.gateway?.configured === true && window.SomaUI?.state?.gateway?.has_auth === false, null, { timeout: 5000 });
          await gp.keyboard.press("Control+Shift+T");
          await gp.locator("#geek-input").waitFor({ state: "visible", timeout: 5000 });
          const authActStart = gwActivateLog.length;
          await gp.fill("#geek-input", "Geek 缺授权消息");
          await gp.press("#geek-input", "Enter");
          await gp.waitForSelector("#gateway-dialog[open]", { timeout: 6000 });
          gwTimeline.push({ at: Date.now() - gwT0, event: "geek_auth_dialog_opened" });
          await selectFirstGatewayProvider(gp, { timeline: gwTimeline, t0: gwT0, label: "geek-missing-auth" });
          await clickStable(gp.locator("#btn-gw-save"));
          geekAuthObs = await waitForObserved(gp, {
            label: "geek-auth-turn",
            timeline: gwTimeline,
            t0: gwT0,
            timeoutMs: 6000,
            observeWindowMs: 350,
            missingKind: "missing_geek_auth_turn",
            predicate: async () => {
              const actOk = gwActivateLog.length > authActStart;
              const hit = gHits.some((h) => h.content.includes("Geek 缺授权消息"));
              if (!actOk || !hit) return false;
              return gp.evaluate(() => !Boolean(document.getElementById("gateway-dialog")?.open) && !window.SomaUI?.state?.turnRunning);
            },
          });
          geekAuthTurnsAll = gHits.filter((h) => h.content.includes("Geek 缺授权消息"));
          geekAuthTurn = geekAuthTurnsAll.length === 1 ? geekAuthTurnsAll[0] : null;
          await waitGatewaySettled(gp);

          // Step 6b: Geek offline dry-run -> wait until gateway.configured === false, submit, click dry-run ONLY if dialog opens, observe 350ms window.
          gwEnabled = false;
          gwHasAuth = false;
          await gp.evaluate(() => window.SomaUI?.refreshGatewayStatus?.());
          await gp.waitForFunction(() => window.SomaUI?.state?.gateway?.configured === false, null, { timeout: 5000 });
          await gp.fill("#geek-input", "Geek 离线干跑");
          await gp.press("#geek-input", "Enter");
          const dryOutcome = await Promise.race([
            gp.waitForSelector("#gateway-dialog[open]", { timeout: 5000 }).then(() => "dialog"),
            waitForObserved(gp, {
              label: "geek-dry-direct-check",
              timeoutMs: 5000,
              observeWindowMs: 0,
              predicate: () => gHits.some((h) => h.content.includes("Geek 离线干跑")),
            }).then(() => "turn"),
          ]);
          gwTimeline.push({ at: Date.now() - gwT0, event: "geek_dry_first_event", dryOutcome });
          if (dryOutcome === "dialog") {
            await clickIfVisible(gp.locator("#btn-gw-continue-dryrun"));
          }
          geekDryObs = await waitForObserved(gp, {
            label: "geek-dry-turn",
            timeline: gwTimeline,
            t0: gwT0,
            timeoutMs: 6000,
            observeWindowMs: 350,
            missingKind: "missing_geek_dry_turn",
            predicate: () => gHits.some((h) => h.content.includes("Geek 离线干跑")),
          });
          geekDryTurnsAll = gHits.filter((h) => h.content.includes("Geek 离线干跑"));
          geekDryTurn = geekDryTurnsAll.length === 1 ? geekDryTurnsAll[0] : null;

          await gp.keyboard.press("Control+Shift+T");
          await gp.locator("#studio-input").waitFor({ state: "visible", timeout: 5000 });
          studioKeptOnGw = await gp.evaluate(() => (window.SomaUI?.state?.stagedAttachments || []).map((a) => a.id));
        } finally {
          await gwCtx.close();
        }

        const checks = [
          { name: "geekPlainTextHasZeroAttachments", ok: geekInitial.geekVal === "" && !geekInitial.previewVisible && Boolean(geekTurn) && geekTurn.attachment_ids.length === 0 },
          { name: "studioDraftAndImagesIntactAfterGeek", ok: studioAfterGeek.val === "仅供 Studio 的未发草稿" && studioAfterGeek.imgIds.includes("from-A") && studioAfterGeek.txtNames.includes("priv.txt") },
          { name: "studioManualSendCarriesFromA", ok: Boolean(studioManualTurn) && studioManualTurn.attachment_ids.join(",") === "from-A" },
          { name: "roundTripGeekBAToStudioIntact", ok: afterRoundTrip.val === "往返保留草稿" && afterRoundTrip.imgIds.includes("rt.png") },
          { name: "inflightUploadIsolatedFromGeek", ok: Boolean(geekDuringUploadTurn) && geekDuringUploadTurn.attachment_ids.length === 0 && studioAfterInflight.includes("inflight.png") },
          { name: "geekLate503NoBLeak", ok: bGeekCheck.geekVal === "B 的 Geek 内容" && !bGeekCheck.leaked && !bGeekCheck.toast.includes("Geek A-only TEST 503") && studioAfterGeekLate503.imgIds.includes("inflight.png") },
          { name: "liveSlashNoHiddenAttachments", ok: liveTurns.length === 1 && liveTurns[0].attachment_ids.length === 0 && studioAfterLive.includes("inflight.png") },
          { name: "geekMissingAuthNoHiddenAttachments", ok: Boolean(geekAuthObs?.ok) && geekAuthTurnsAll.length === 1 && Boolean(geekAuthTurn) && geekAuthTurn.sid === "default" && geekAuthTurn.dry_run === false && geekAuthTurn.attachment_ids.length === 0 },
          { name: "geekDryRunAndStudioKept", ok: Boolean(geekDryObs?.ok) && geekDryTurnsAll.length === 1 && Boolean(geekDryTurn) && geekDryTurn.sid === "default" && geekDryTurn.dry_run === true && geekDryTurn.attachment_ids.length === 0 && studioKeptOnGw.includes("hidden-gw.png") },
        ];
        const report = { mocked: true, starterEntryAudit, checks, gwTimeline, gHits, geekAuthObs, geekDryObs, geekInitial, geekTurn, studioAfterGeek, studioManualTurn, afterRoundTrip, geekDuringUploadTurn, studioAfterInflight, bGeekCheck, studioAfterGeekLate503, liveTurns, geekAuthTurn, geekDryTurn, studioKeptOnGw, turnHits };
        fs.writeFileSync(path.join(outDir, "v25-p0-1-geek-attachments.json"), JSON.stringify(report, null, 2));
        const failedChecks = checks.filter((c) => !c.ok);
        assert(failedChecks.length === 0, `V25-P0-1 sub-scenario(s) failed: ${failedChecks.map((c) => c.name).join(", ")}`);
        return { scenariosPassed: checks.length, total: checks.length, starterEntryAudit };
      } finally {
        if (releaseSlowUpload) releaseSlowUpload();
        if (releaseLate) releaseLate();
        await ctx.close();
      }
    });

    // -------------------------------------------------------------------------
    // V2.5 P0-2: Failure recovery strictly isolated from in-flight attachment uploads
    // -------------------------------------------------------------------------
    await runCheck(results, "V25-P0-2-FAILURE-VS-INFLIGHT-UPLOAD", async () => {
      const TINY_PNG = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=", "base64");
      const DRAFT_PNG = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAFAAAABQCAIAAAABc2X6AAAAk0lEQVR4nOXOMQEAMAyAMIZ/z52L9iAK8oYWiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYrwPbPt2/AZ+/FzLwAAAAAElFTkSuQmCC", "base64");
      const TINY_B64 = TINY_PNG.toString("base64");
      const DRAFT_B64 = DRAFT_PNG.toString("base64");
      const timeoutsMeta = { prodDefaults: { submitMs: 0, cancelMs: 10000 }, testOverride: { submitMs: 900 } };

      const runUploadCase = async (mode) => {
        const ctx = await browser.newContext({ viewport: { width: 1440, height: 920 } });
        let releaseTurn = null;
        let releaseDraft = null;
        let releaseB2 = null;
        const turnGate = new Promise((r) => { releaseTurn = r; });
        const draftGate = new Promise((r) => { releaseDraft = r; });
        const b2Gate = new Promise((r) => { releaseB2 = r; });
        const turnHits = [];
        try {
          const p = await ctx.newPage();
          lastActivePage = p;
          const m = createMockController();
          m.sessions = [
            { session_id: "default", title: "会话 A（default）", model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio", workspace_root: "D:/Demo/Synoe", updated_at_ms: Date.now(), record_count: 2 },
            { session_id: "demo-1", title: "会话 B（demo-1）", model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio", workspace_root: "D:/Demo/Synoe", updated_at_ms: Date.now() - 1000, record_count: 2 },
          ];
          await installInterceptors(p, m);
          await p.route("**/v1/gateway", (r) => r.request().method() === "GET" ? jsonResponse(r, { configured: true, has_auth: true, provider_id: "axon-local", api_format: "openai_compatible", endpoint_url: "http://127.0.0.1:11434/v1", default_model: "axon-default" }) : r.fallback());
          await p.route("**/v1/attachments", async (r) => {
            if (r.request().method() !== "POST") return r.fallback();
            const fn = (r.request().postDataJSON() || {}).filename || "demo.png";
            if (fn === "draft.png") await draftGate;
            if (fn === "b1.png") await draftGate;
            if (fn === "b2.png") await b2Gate;
            const b64 = fn === "draft.png" ? DRAFT_B64 : TINY_B64;
            return jsonResponse(r, { id: fn, filename: fn, media_type: "image/png", data_url: `data:image/png;base64,${b64}` });
          });
          await p.route("**/v1/attachments/*", (r) => jsonResponse(r, { ok: true }));
          await p.route("**/v1/sessions/*/turns", async (r) => {
            const b = r.request().postDataJSON() || {};
            const sid = decodeURIComponent((new URL(r.request().url()).pathname.match(/\/v1\/sessions\/([^/]+)\/turns$/) || [])[1] || "");
            turnHits.push({ sid, content: b.content || "", attachment_ids: b.attachment_ids || [] });
            // Subsequent retries succeed cleanly.
            if (turnHits.length > 1) return jsonResponse(r, { ok: true });
            if (mode === "realTimerTimeout") {
              await delay(1800);
              return jsonResponse(r, { ok: true }).catch(() => {});
            }
            await turnGate;
            if (mode === "abort") return r.abort("failed");
            const status = mode === "late504" ? 504 : mode === "late500" ? 500 : 503;
            return jsonResponse(r, { error: "A-only TEST error" }, status);
          });
          await p.goto(`${baseUrl}/`, { waitUntil: "domcontentloaded" });
          await waitPageReady(p, { requireGateway: true });
          if (mode === "realTimerTimeout") {
            await p.evaluate(() => {
              if (window.SomaAPI?.requestTimeouts) window.SomaAPI.requestTimeouts.submitMs = 900;
            });
          }
          const sel = async (sid) => {
            await p.locator(`.session-item[title*="(${sid})"]`).first().click();
            await p.waitForFunction((target) => window.SomaUI?.state?.activeSessionId === target, sid, { timeout: 5000 });
            await delay(160);
          };

          await p.fill("#studio-input", "消息一");
          await p.setInputFiles("#composer-attachment-input", { name: "demo.png", mimeType: "image/png", buffer: TINY_PNG });
          await p.waitForFunction(() => (window.SomaUI?.state?.stagedAttachments || []).some((a) => a.id === "demo.png"), null, { timeout: 5000 });
          await p.press("#studio-input", "Enter");
          await delay(mode === "realTimerTimeout" ? 60 : 180);

          // Select new batch (held in draftGate). Drop TXT ONLY in dedicated uploadAwayWithTxt mode
          // so pure in-flight image cases match uploadAway.part / uploadHere.part without masking bugs.
          const firstFile = mode === "twoBatches" ? "b1.png" : "draft.png";
          await p.setInputFiles("#composer-attachment-input", { name: firstFile, mimeType: "image/png", buffer: DRAFT_PNG });
          if (mode === "uploadAwayWithTxt") {
            await p.evaluate(() => {
              const dt = new DataTransfer();
              dt.items.add(new File(["NEW_TXT_V25"], "new.txt", { type: "text/plain" }));
              document.querySelector(".center-stage").dispatchEvent(new DragEvent("drop", { dataTransfer: dt, bubbles: true, cancelable: true }));
            });
          }
          await delay(120);

          const shouldLeave = mode !== "uploadHere503First" && mode !== "loadBlockedWhileUploading";
          if (shouldLeave) {
            await sel("demo-1");
            await p.fill("#studio-input", "B 的独立内容");
          }

          if (mode === "uploadAwayFinishFirst") {
            releaseDraft();
            await delay(250);
            releaseTurn();
            await delay(400);
          } else if (mode === "realTimerTimeout") {
            await delay(1050);
            releaseDraft();
            await delay(300);
          } else if (mode === "loadBlockedWhileUploading") {
            releaseTurn();
            await delay(350);
            // Attempt clicking "载入到输入框" while draft.png is STILL uploading!
            const loadClicked = await clickIfVisible(p.locator("button", { hasText: /载入到输入框/ }).first());
            await delay(150);
            const duringUploadState = await p.evaluate(() => ({
              val: document.getElementById("studio-input")?.value || "",
              failedCount: (window.SomaUI?.state?.failedSubmissionsBySession?.get?.("default") || []).length,
            }));
            releaseDraft();
            await delay(350);
            const afterUploadIds = await p.evaluate(() => (window.SomaUI?.state?.stagedAttachments || []).map((a) => a.id));
            return { mode, loadClicked, duringUploadState, afterUploadIds, turnHits };
          } else if (mode === "twoBatches") {
            releaseTurn();
            await delay(300);
            await sel("default");
            await p.setInputFiles("#composer-attachment-input", { name: "b2.png", mimeType: "image/png", buffer: TINY_PNG });
            await delay(100);
            releaseB2();
            await delay(200);
            releaseDraft();
            await delay(300);
          } else {
            releaseTurn();
            await delay(380);
            if (mode === "duplicateAndDeleteA") {
              await p.evaluate(() => {
                window.SomaUI?.handleBridgeEvent?.({ session_id: "default", type: "turn_failed", error: "dup-err" });
                window.SomaUI?.handleBridgeEvent?.({ session_id: "default", type: "turn_failed", error: "dup-err" });
              });
            }
            releaseDraft();
            await delay(350);
          }

          if (mode === "realTimerTimeout") {
            await p.evaluate(() => {
              if (window.SomaAPI?.requestTimeouts) window.SomaAPI.requestTimeouts.submitMs = 0;
            });
          }

          const bCheck = shouldLeave ? await p.evaluate(() => ({
            val: document.getElementById("studio-input")?.value || "",
            leakedLines: document.body.innerText.split("\n").filter((y) => /A-only TEST error|SUBMIT|已保留内容/.test(y)),
            toast: document.getElementById("studio-toast")?.textContent?.trim() || "",
          })) : { val: "B 的独立内容", leakedLines: [], toast: "" };

          if (mode === "duplicateAndDeleteA") {
            m.sessions = m.sessions.filter((s) => s.session_id !== "default");
            await p.evaluate(async () => {
              if (window.SomaUI?.refreshSessions) await window.SomaUI.refreshSessions();
              if (window.SomaUI?.purgeSessionState) window.SomaUI.purgeSessionState("default");
            });
            const existsInList = await p.evaluate(() => (window.SomaUI?.state?.sessions || []).some((s) => s.session_id === "default"));
            const storedFailed = await p.evaluate(() => (window.SomaUI?.state?.failedSubmissionsBySession?.get?.("default") || []).length);
            return { mode, bCheck, existsInList, storedFailed, turnHits };
          }

          if (shouldLeave && mode !== "twoBatches") await sel("default");
          await delay(220);

          if (mode === "uploadAway503First") {
            await p.screenshot({ path: path.join(outDir, "v25-p0-2-upload-failure.png") });
          }

          const aState = await p.evaluate(() => ({
            val: document.getElementById("studio-input")?.value || "",
            imgIds: (window.SomaUI?.state?.stagedAttachments || []).map((a) => a.id),
            txtNames: (window.SomaUI?.state?.stagedTextAttachments || []).map((a) => a.name || a.filename || ""),
            failedTexts: (window.SomaUI?.state?.failedSubmissionsBySession?.get?.("default") || []).map((x) => x.rawText),
            failedImgs: (window.SomaUI?.state?.failedSubmissionsBySession?.get?.("default") || []).map((x) => (x.images || []).map((i) => i.id)),
            bannerVisible: Boolean(document.querySelector(".failure-notice-banner")),
          }));

          let retryTurn = null;
          let draftTurn = null;
          if (mode === "uploadAway503First" || mode === "uploadAwayWithTxt") {
            // Send new draft first with text -> ONLY draft.png (plus NEW_TXT_V25 in TXT case).
            const beforeDraftSend = turnHits.length;
            await p.fill("#studio-input", "新草稿正文");
            await p.press("#studio-input", "Enter");
            await delay(250);
            draftTurn = turnHits[beforeDraftSend] || null;
            // Now load failed "消息一" via button and submit manually -> ONLY demo.png.
            if (await clickIfVisible(p.locator("button", { hasText: /载入到输入框/ }).first())) {
              await delay(150);
              const beforeRetry = turnHits.length;
              await p.press("#studio-input", "Enter");
              await delay(250);
              retryTurn = turnHits[beforeRetry] || null;
            }
          }
          return { mode, bCheck, aState, retryTurn, draftTurn, turnHits };
        } finally {
          if (releaseTurn) releaseTurn();
          if (releaseDraft) releaseDraft();
          if (releaseB2) releaseB2();
          await ctx.close();
        }
      };

      const away503 = await runUploadCase("uploadAway503First");
      const awayWithTxt = await runUploadCase("uploadAwayWithTxt");
      const here503 = await runUploadCase("uploadHere503First");
      const awayFinishFirst = await runUploadCase("uploadAwayFinishFirst");
      const loadBlocked = await runUploadCase("loadBlockedWhileUploading");
      const late500 = await runUploadCase("late500");
      const late504 = await runUploadCase("late504");
      const lateAbort = await runUploadCase("abort");
      const lateTimeout = await runUploadCase("realTimerTimeout");
      const dupDelete = await runUploadCase("duplicateAndDeleteA");
      const twoBatches = await runUploadCase("twoBatches");

      const okIsolated = (r) =>
        r.bCheck.leakedLines.length === 0 &&
        !r.bCheck.toast.includes("A-only TEST error") &&
        r.aState.imgIds.includes("draft.png") &&
        !r.aState.imgIds.includes("demo.png") &&
        r.aState.failedTexts.includes("消息一") &&
        r.turnHits.length === 1;

      const checks = [
        { name: "uploadAway503IsolatedAndSeparated", ok: rOkAway(away503, false) },
        { name: "uploadAwayWithTxtPreserved", ok: rOkAway(awayWithTxt, true) },
        { name: "uploadHere503MatchesAway", ok: okIsolated(here503) },
        { name: "uploadAwayFinishFirstIsolated", ok: okIsolated(awayFinishFirst) },
        { name: "loadBlockedWhileUploadInFlight", ok: loadBlocked.duringUploadState.val !== "消息一" && loadBlocked.duringUploadState.failedCount >= 1 && loadBlocked.afterUploadIds.includes("draft.png") },
        { name: "late500Isolated", ok: okIsolated(late500) },
        { name: "late504NoAutoReplay", ok: okIsolated(late504) },
        { name: "lateAbortNoAutoReplay", ok: okIsolated(lateAbort) },
        { name: "realTimerTimeout900Isolated", ok: okIsolated(lateTimeout) },
        { name: "duplicateTerminalAndDeleteA", ok: !dupDelete.existsInList && dupDelete.storedFailed === 0 && dupDelete.bCheck.leakedLines.length === 0 },
        { name: "twoBatchesInterleavedKeepBoth", ok: twoBatches.aState.imgIds.includes("b1.png") && twoBatches.aState.imgIds.includes("b2.png") && twoBatches.aState.failedTexts.includes("消息一") },
      ];
      function rOkAway(r, requireTxt) {
        return (
          r.bCheck.leakedLines.length === 0 &&
          r.aState.imgIds.includes("draft.png") &&
          !r.aState.imgIds.includes("demo.png") &&
          (!requireTxt || r.aState.txtNames.includes("new.txt")) &&
          r.aState.failedTexts.includes("消息一") &&
          Boolean(r.draftTurn) && r.draftTurn.attachment_ids.join(",") === "draft.png" && (!requireTxt || r.draftTurn.content.includes("NEW_TXT_V25")) &&
          Boolean(r.retryTurn) && r.retryTurn.attachment_ids.join(",") === "demo.png"
        );
      }
      const report = { mocked: true, timeouts: timeoutsMeta, checks, away503, awayWithTxt, here503, awayFinishFirst, loadBlocked, late500, late504, lateAbort, lateTimeout, dupDelete, twoBatches };
      fs.writeFileSync(path.join(outDir, "v25-p0-2-upload-failure.json"), JSON.stringify(report, null, 2));
      const failedChecks = checks.filter((c) => !c.ok);
      assert(failedChecks.length === 0, `V25-P0-2 sub-scenario(s) failed: ${failedChecks.map((c) => c.name).join(", ")}`);
      return { scenariosPassed: checks.length, total: checks.length };
    });

    // -------------------------------------------------------------------------
    // V2.5 P0-3: Multiple independent stashed drafts (never silently overwrite)
    // -------------------------------------------------------------------------
    await runCheck(results, "V25-P0-3-MULTI-STASH-NO-OVERWRITE", async () => {
      const PNG_DEMO = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=", "base64");
      const PNG_D1 = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAFAAAABQCAIAAAABc2X6AAAAk0lEQVR4nOXOMQEAMAyAMIZ/z52L9iAK8oYWiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYrwPbPt2/AZ+/FzLwAAAAAElFTkSuQmCC", "base64");
      const ctx = await browser.newContext({ viewport: { width: 1440, height: 920 } });
      const turnHits = [];
      let failOnce = false;
      let releaseFailOnce = null;
      const failOnceGate = new Promise((res) => { releaseFailOnce = res; });
      try {
        const p = await ctx.newPage();
        lastActivePage = p;
        const m = createMockController();
        m.sessions = [
          { session_id: "default", title: "会话 A（default）", model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio", workspace_root: "D:/Demo/Synoe", updated_at_ms: Date.now(), record_count: 2 },
          { session_id: "demo-1", title: "会话 B（demo-1）", model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio", workspace_root: "D:/Demo/Synoe", updated_at_ms: Date.now() - 1000, record_count: 2 },
        ];
        await installInterceptors(p, m);
        await p.route("**/v1/gateway", (r) => r.request().method() === "GET" ? jsonResponse(r, { configured: true, has_auth: true, provider_id: "axon-local", api_format: "openai_compatible", endpoint_url: "http://127.0.0.1:11434/v1", default_model: "axon-default" }) : r.fallback());
        await p.route("**/v1/attachments", (r) => {
          if (r.request().method() !== "POST") return r.fallback();
          const fn = (r.request().postDataJSON() || {}).filename || "demo.png";
          const b64 = fn.startsWith("draft") ? PNG_D1.toString("base64") : PNG_DEMO.toString("base64");
          return jsonResponse(r, { id: fn, filename: fn, media_type: "image/png", data_url: `data:image/png;base64,${b64}` });
        });
        await p.route("**/v1/attachments/*", (r) => jsonResponse(r, { ok: true }));
        await p.route("**/v1/sessions/*/turns", async (r) => {
          const b = r.request().postDataJSON() || {};
          turnHits.push({ content: b.content || "", attachment_ids: b.attachment_ids || [] });
          if (failOnce) {
            failOnce = false;
            await failOnceGate;
            return jsonResponse(r, { error: "sim 503" }, 503);
          }
          return jsonResponse(r, { ok: true });
        });
        await p.goto(`${baseUrl}/`, { waitUntil: "domcontentloaded" });
        await waitPageReady(p, { requireGateway: true });

        const readStashes = () => p.evaluate(() => {
          const list = typeof window.SomaUI?.getSessionStashedDrafts === "function"
            ? window.SomaUI.getSessionStashedDrafts("default")
            : (() => {
                const raw = window.SomaUI?.state?.stashedDraftsBySession?.get?.("default");
                if (Array.isArray(raw)) return raw;
                return raw ? [raw] : [];
              })();
          return list.map((s) => ({
            id: s.id || "",
            rawText: s.rawText || "",
            imgIds: (s.images || []).map((i) => i.id),
            txtNames: (s.textAttachments || []).map((t) => t.name || t.filename || ""),
          }));
        });

        // 1. doubleStash.part: Draft 1 (+draft.png+txt1) -> edit Q1 -> re-enqueue -> Draft 2 (+draft2.png+txt2) -> edit Q1 again -> BOTH stashed!
        await p.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "prompt_planned" }));
        await p.fill("#studio-input", "解释我附上的图片");
        await p.setInputFiles("#composer-attachment-input", { name: "demo.png", mimeType: "image/png", buffer: PNG_DEMO });
        await p.waitForFunction(() => (window.SomaUI?.state?.stagedAttachments || []).some((a) => a.id === "demo.png"), null, { timeout: 5000 });
        await p.press("#studio-input", "Enter");
        await delay(150);

        await p.fill("#studio-input", "第一份未发草稿");
        await p.setInputFiles("#composer-attachment-input", { name: "draft.png", mimeType: "image/png", buffer: PNG_D1 });
        await p.waitForFunction(() => (window.SomaUI?.state?.stagedAttachments || []).some((a) => a.id === "draft.png"), null, { timeout: 5000 });
        await p.evaluate(() => {
          const dt = new DataTransfer();
          dt.items.add(new File(["TXT_ONE_V25"], "txt1.txt", { type: "text/plain" }));
          document.querySelector(".center-stage").dispatchEvent(new DragEvent("drop", { dataTransfer: dt, bubbles: true, cancelable: true }));
        });
        await delay(150);

        await clickIfVisible(p.locator(".queue-action-btn").filter({ hasText: "编辑" }).first());
        await delay(150);
        await p.fill("#studio-input", "第一次改好");
        await p.press("#studio-input", "Enter");
        await delay(200);

        await p.fill("#studio-input", "第二份未发文字");
        await p.setInputFiles("#composer-attachment-input", { name: "draft2.png", mimeType: "image/png", buffer: PNG_D1 });
        await p.waitForFunction(() => (window.SomaUI?.state?.stagedAttachments || []).some((a) => a.id === "draft2.png"), null, { timeout: 5000 });
        await p.evaluate(() => {
          const dt = new DataTransfer();
          dt.items.add(new File(["TXT_TWO_V25"], "txt2.txt", { type: "text/plain" }));
          document.querySelector(".center-stage").dispatchEvent(new DragEvent("drop", { dataTransfer: dt, bubbles: true, cancelable: true }));
        });
        await delay(150);

        await clickIfVisible(p.locator(".queue-action-btn").filter({ hasText: "编辑" }).first());
        await delay(200);
        const stashesDuringSecondEdit = await readStashes();
        await p.screenshot({ path: path.join(outDir, "v25-p0-3-multi-stash.png") });

        // Cancel edit -> Draft 2 restored to composer, Draft 1 STILL in stash!
        await clickIfVisible(p.locator('[data-action="cancel-queue-edit"]').first());
        await delay(200);
        const afterCancel = await p.evaluate(() => ({
          val: document.getElementById("studio-input")?.value || "",
          imgIds: (window.SomaUI?.state?.stagedAttachments || []).map((a) => a.id),
          txtNames: (window.SomaUI?.state?.stagedTextAttachments || []).map((a) => a.name || a.filename || ""),
        }));
        const stashesAfterCancel = await readStashes();

        // 2. stashConflict.part: click "恢复原草稿" while Draft 2 is in composer -> Draft 1 loads & Draft 2 pushed to stash!
        await clickIfVisible(p.locator('[data-action="restore-stashed-draft"]').first());
        await delay(200);
        const afterRestoreConflict = await p.evaluate(() => ({
          val: document.getElementById("studio-input")?.value || "",
          imgIds: (window.SomaUI?.state?.stagedAttachments || []).map((a) => a.id),
          txtNames: (window.SomaUI?.state?.stagedTextAttachments || []).map((a) => a.name || a.filename || ""),
        }));
        const stashesAfterConflict = await readStashes();

        // 3. A -> B -> A + turn_completed -> ZERO auto-send of stashed drafts (only queued "第一次改好" drains once).
        const turnsBeforeDrain = turnHits.length;
        await p.locator('.session-item[title*="(demo-1)"]').first().click();
        await p.waitForFunction(() => window.SomaUI?.state?.activeSessionId === "demo-1", null, { timeout: 5000 });
        await p.locator('.session-item[title*="(default)"]').first().click();
        await p.waitForFunction(() => window.SomaUI?.state?.activeSessionId === "default", null, { timeout: 5000 });
        await p.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "turn_completed", output_text: "done" }));
        await delay(550);
        const drainedTurns = turnHits.slice(turnsBeforeDrain);

        // 4. Manually submit Draft 1 (now in composer) -> verify exact draft.png + TXT_ONE_V25.
        const beforeD1 = turnHits.length;
        await p.press("#studio-input", "Enter");
        await delay(250);
        const draft1Turn = turnHits[beforeD1] || null;

        // 5. Restore Draft 2 from stash and submit manually -> verify exact draft2.png + TXT_TWO_V25.
        await clickIfVisible(p.locator('[data-action="restore-stashed-draft"]').first());
        await delay(200);
        const beforeD2 = turnHits.length;
        await p.press("#studio-input", "Enter");
        await delay(250);
        const draft2Turn = turnHits[beforeD2] || null;

        // 6. Loading a failed submission while composer holds Draft 3 stashes Draft 3 (no silent overwrite).
        await p.fill("#studio-input", "失败前先发");
        failOnce = true;
        await p.press("#studio-input", "Enter");
        await delay(100);
        await p.fill("#studio-input", "第三份保护草稿");
        if (releaseFailOnce) releaseFailOnce();
        await delay(300);
        await clickIfVisible(p.locator("button", { hasText: /载入到输入框/ }).first());
        await delay(200);
        const stashesAfterFailLoad = await readStashes();
        const valAfterFailLoad = await p.evaluate(() => document.getElementById("studio-input")?.value || "");

        const checks = [
          { name: "doubleEditKeepsBothStashes", ok: stashesDuringSecondEdit.length >= 2 && stashesDuringSecondEdit.some((s) => s.rawText === "第一份未发草稿" && s.imgIds.includes("draft.png")) && stashesDuringSecondEdit.some((s) => s.rawText === "第二份未发文字" && s.imgIds.includes("draft2.png")) },
          { name: "cancelRestoresSecondKeepsFirst", ok: afterCancel.val === "第二份未发文字" && afterCancel.imgIds.includes("draft2.png") && stashesAfterCancel.some((s) => s.rawText === "第一份未发草稿" && s.imgIds.includes("draft.png")) },
          { name: "restoreConflictPushesSecondToStash", ok: afterRestoreConflict.val === "第一份未发草稿" && afterRestoreConflict.imgIds.includes("draft.png") && stashesAfterConflict.some((s) => s.rawText === "第二份未发文字" && s.imgIds.includes("draft2.png")) },
          { name: "concurrentDrainDoesNotAutoSendStashes", ok: drainedTurns.length === 1 && drainedTurns[0].content.includes("第一次改好") && drainedTurns[0].attachment_ids.join(",") === "demo.png" },
          { name: "manualSubmitDraft1Exact", ok: Boolean(draft1Turn) && draft1Turn.content.includes("TXT_ONE_V25") && draft1Turn.attachment_ids.join(",") === "draft.png" },
          { name: "manualSubmitDraft2Exact", ok: Boolean(draft2Turn) && draft2Turn.content.includes("TXT_TWO_V25") && draft2Turn.attachment_ids.join(",") === "draft2.png" },
          { name: "loadFailedPreservesCurrentDraftInStash", ok: stashesAfterFailLoad.some((s) => s.rawText === "第三份保护草稿") && valAfterFailLoad === "失败前先发" },
        ];
        const report = { mocked: true, checks, stashesDuringSecondEdit, afterCancel, stashesAfterCancel, afterRestoreConflict, stashesAfterConflict, drainedTurns, draft1Turn, draft2Turn, stashesAfterFailLoad, valAfterFailLoad, turnHits };
        fs.writeFileSync(path.join(outDir, "v25-p0-3-multi-stash.json"), JSON.stringify(report, null, 2));
        const failedChecks = checks.filter((c) => !c.ok);
        assert(failedChecks.length === 0, `V25-P0-3 sub-scenario(s) failed: ${failedChecks.map((c) => c.name).join(", ")}`);
        return { scenariosPassed: checks.length, total: checks.length };
      } finally {
        if (releaseFailOnce) releaseFailOnce();
        await ctx.close();
      }
    });

    // -------------------------------------------------------------------------
    // V2.5 P1: Queue waiting for gateway config resumes ONLY the queue item
    // -------------------------------------------------------------------------
    await runCheck(results, "V25-P1-QUEUE-GATEWAY-RESUME", async () => {
      const PNG_DEMO = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=", "base64");
      const PNG_DRAFT = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAFAAAABQCAIAAAABc2X6AAAAk0lEQVR4nOXOMQEAMAyAMIZ/z52L9iAK8oYWiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYrwPbPt2/AZ+/FzLwAAAAAElFTkSuQmCC", "base64");
      const ctx = await browser.newContext({ viewport: { width: 1440, height: 920 } });
      let enabled = false;
      let hasAuth = false;
      let failActivateOnce = false;
      const turnHits = [];
      const activateLog = [];
      const timeline = [];
      const t0 = Date.now();
      try {
        const p = await ctx.newPage();
        lastActivePage = p;
        const m = createMockController();
        m.sessions = [
          { session_id: "default", title: "会话 A（default）", model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio", workspace_root: "D:/Demo/Synoe", updated_at_ms: Date.now(), record_count: 2 },
          { session_id: "demo-1", title: "会话 B（demo-1）", model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio", workspace_root: "D:/Demo/Synoe", updated_at_ms: Date.now() - 1000, record_count: 2 },
        ];
        await installInterceptors(p, m);
        await p.route("**/v1/gateway", (r) => r.request().method() === "GET" ? jsonResponse(r, { configured: enabled, has_auth: hasAuth, provider_id: "custom", endpoint_url: "https://example.invalid/v1", default_model: "demo" }) : r.fallback());
        await p.route("**/desktop/gateway/activate", (r) => {
          const startedAt = Date.now() - t0;
          if (failActivateOnce) {
            failActivateOnce = false;
            activateLog.push({ at: startedAt, status: 500, durationMs: (Date.now() - t0) - startedAt });
            timeline.push({ at: Date.now() - t0, event: "activate_500" });
            return jsonResponse(r, { error: "sim activate 500" }, 500);
          }
          enabled = true;
          hasAuth = true;
          activateLog.push({ at: startedAt, status: 200, durationMs: (Date.now() - t0) - startedAt });
          timeline.push({ at: Date.now() - t0, event: "activate_200" });
          return jsonResponse(r, { ok: true, saved_providers: ["custom"] });
        });
        await p.route("**/v1/attachments", (r) => {
          if (r.request().method() !== "POST") return r.fallback();
          const fn = (r.request().postDataJSON() || {}).filename || "demo.png";
          const b64 = fn === "draft.png" ? PNG_DRAFT.toString("base64") : PNG_DEMO.toString("base64");
          return jsonResponse(r, { id: fn, filename: fn, media_type: "image/png", data_url: `data:image/png;base64,${b64}` });
        });
        await p.route("**/v1/attachments/*", (r) => jsonResponse(r, { ok: true }));
        await p.route("**/v1/sessions/*/turns", (r) => {
          const b = r.request().postDataJSON() || {};
          const sid = decodeURIComponent((new URL(r.request().url()).pathname.match(/\/v1\/sessions\/([^/]+)\/turns$/) || [])[1] || "");
          const hit = { at: Date.now() - t0, sid, content: b.content || "", attachment_ids: b.attachment_ids || [] };
          turnHits.push(hit);
          timeline.push({ at: hit.at, event: "turn", sid, content: hit.content, attachment_ids: hit.attachment_ids });
          return jsonResponse(r, { ok: true });
        });
        await p.goto(`${baseUrl}/`, { waitUntil: "domcontentloaded" });
        await waitPageReady(p);
        await p.evaluate(() => window.SomaUI?.upsertProvider?.({ name: "示例服务商", provider_id: "custom", endpoint_url: "https://example.invalid/v1", default_model: "demo", storage_mode: "vault" }));
        await delay(150);

        const readQueue = () => p.evaluate(() => (window.SomaUI?.state?.queuedMessages?.get?.("default") || []).map((x) => ({
          text: x.rawText,
          ids: x.attachmentIds || [],
          failed: Boolean(x.failed),
          waitingConfig: Boolean(x.waitingConfig),
        })));

        // 1. Core repro (queueGateway.part): unconfigured -> enqueue Q + demo.png -> write private draft + draft.png + priv.txt -> turn_completed -> save -> Q sent once with demo.png, draft intact, 0 failed queue item!
        await p.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "prompt_planned" }));
        await p.fill("#studio-input", "解释我附上的图片");
        await p.setInputFiles("#composer-attachment-input", { name: "demo.png", mimeType: "image/png", buffer: PNG_DEMO });
        await p.waitForFunction(() => (window.SomaUI?.state?.stagedAttachments || []).some((a) => a.id === "demo.png"), null, { timeout: 5000 });
        await p.press("#studio-input", "Enter");
        await delay(180);

        await p.fill("#studio-input", "未发送的私人草稿");
        await p.setInputFiles("#composer-attachment-input", { name: "draft.png", mimeType: "image/png", buffer: PNG_DRAFT });
        await p.waitForFunction(() => (window.SomaUI?.state?.stagedAttachments || []).some((a) => a.id === "draft.png"), null, { timeout: 5000 });
        await p.evaluate(() => {
          const dt = new DataTransfer();
          dt.items.add(new File(["PRIV_GW_V25"], "priv.txt", { type: "text/plain" }));
          document.querySelector(".center-stage").dispatchEvent(new DragEvent("drop", { dataTransfer: dt, bubbles: true, cancelable: true }));
        });
        await delay(150);

        await p.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "turn_completed", output_text: "测试结束" }));
        await p.waitForSelector("#gateway-dialog[open]", { timeout: 6000 });
        const qWhileWaiting = await readQueue();
        const s1ActStart = activateLog.length;
        await selectFirstGatewayProvider(p, { timeline, t0, label: "v25-p1-s1" });
        await clickStable(p.locator("#btn-gw-save"));
        const s1Obs = await waitForObserved(p, {
          label: "v25-p1-s1-save-and-turn",
          timeline,
          t0,
          timeoutMs: 6000,
          observeWindowMs: 450,
          predicate: async () => {
            const act200 = activateLog.slice(s1ActStart).some((a) => a.status === 200);
            if (!act200 || turnHits.length < 1) return false;
            return p.evaluate(() => !Boolean(document.getElementById("gateway-dialog")?.open) && (window.SomaUI?.state?.queuedMessages?.get?.("default") || []).length === 0);
          },
        });
        const qAfterSave = await readQueue();
        const draftAfterSave = await p.evaluate(() => ({
          val: document.getElementById("studio-input")?.value || "",
          imgIds: (window.SomaUI?.state?.stagedAttachments || []).map((a) => a.id),
          txtNames: (window.SomaUI?.state?.stagedTextAttachments || []).map((a) => a.name || a.filename || ""),
        }));
        const coreTurns = turnHits.slice();
        await p.screenshot({ path: path.join(outDir, "v25-p1-queue-gateway.png") });

        // 2. Close without saving keeps single copy & NOT marked failed; duplicate receipt doesn't double-send.
        enabled = false;
        hasAuth = false;
        await p.evaluate(() => window.SomaUI?.refreshGatewayStatus?.());
        await delay(120);
        await p.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "prompt_planned" }));
        await p.fill("#studio-input", "关窗保留队列项");
        await p.press("#studio-input", "Enter");
        await delay(150);
        await p.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "turn_completed", output_text: "end" }));
        const dlg2Open = await p.waitForSelector("#gateway-dialog[open]", { timeout: 4000 }).then(() => true).catch(() => false);
        if (dlg2Open) {
          await clickIfVisible(p.locator("#btn-close-gateway-dialog"));
          await delay(200);
        }
        const qAfterClose = await readQueue();
        while (await clickIfVisible(p.locator(".queue-action-btn").filter({ hasText: "删除" }).first())) {
          await delay(80);
        }

        // 3. Switch to B while dialog open & save -> 0 auto sends of A's queued message.
        await p.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "prompt_planned" }));
        await p.fill("#studio-input", "切B保存队列项");
        await p.press("#studio-input", "Enter");
        await delay(150);
        await p.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "turn_completed", output_text: "end" }));
        const dlg3Open = await p.waitForSelector("#gateway-dialog[open]", { timeout: 4000 }).then(() => true).catch(() => false);
        const beforeSwitchTurns = turnHits.length;
        await p.evaluate(() => window.SomaUI?.selectSession?.("demo-1"));
        await p.waitForFunction(() => window.SomaUI?.state?.activeSessionId === "demo-1", null, { timeout: 5000 });
        if (dlg3Open) {
          await selectFirstGatewayProvider(p);
          await clickStable(p.locator("#btn-gw-save"));
          await delay(400);
        }
        const turnsAfterSwitchSave = turnHits.slice(beforeSwitchTurns);

        // 4. missing_auth + activate 500 retry -> exact 1 send, zero duplicate.
        await p.evaluate(() => window.SomaUI?.selectSession?.("default"));
        await p.waitForFunction(() => window.SomaUI?.state?.activeSessionId === "default", null, { timeout: 5000 });
        while (await clickIfVisible(p.locator(".queue-action-btn").filter({ hasText: "删除" }).first())) {
          await delay(80);
        }
        enabled = true;
        hasAuth = false;
        failActivateOnce = true;
        await p.evaluate(() => window.SomaUI?.refreshGatewayStatus?.());
        await delay(120);
        const beforeRetry = turnHits.length;
        await p.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "prompt_planned" }));
        await p.fill("#studio-input", "缺授权重试队列项");
        await p.press("#studio-input", "Enter");
        await delay(150);
        await p.evaluate(() => {
          window.SomaUI.handleBridgeEvent({ session_id: "default", type: "turn_completed", output_text: "dup1" });
          window.SomaUI.handleBridgeEvent({ session_id: "default", type: "turn_completed", output_text: "dup2" });
        });
        const dlg4Open = await p.waitForSelector("#gateway-dialog[open]", { timeout: 4000 }).then(() => true).catch(() => false);
        let stayedOpenOn500 = false;
        let zeroTurnsOn500 = false;
        let s4Obs = { ok: false, failureKind: "not_triggered" };
        if (dlg4Open) {
          const s4ActStart = activateLog.length;
          await selectFirstGatewayProvider(p, { timeline, t0, label: "v25-p1-s4-retry" });
          await clickStable(p.locator("#btn-gw-save"));
          await waitForObserved(p, {
            label: "v25-p1-s4-activate-500",
            timeline,
            t0,
            timeoutMs: 6000,
            observeWindowMs: 0,
            predicate: async () => {
              if (!activateLog.slice(s4ActStart).some((a) => a.status === 500)) return false;
              return p.evaluate(() => !document.getElementById("btn-gw-save")?.disabled);
            },
          });
          stayedOpenOn500 = await p.evaluate(() => Boolean(document.getElementById("gateway-dialog")?.open));
          zeroTurnsOn500 = turnHits.slice(beforeRetry).length === 0;
          await clickStable(p.locator("#btn-gw-save"));
          s4Obs = await waitForObserved(p, {
            label: "v25-p1-s4-retry-200-and-turn",
            timeline,
            t0,
            timeoutMs: 6000,
            observeWindowMs: 0,
            predicate: async () => {
              const act200 = activateLog.slice(s4ActStart).some((a) => a.status === 200);
              const sent = turnHits.slice(beforeRetry).some((h) => h.sid === "default" && h.content.includes("缺授权重试队列项"));
              if (!act200 || !sent) return false;
              return p.evaluate(() => !Boolean(document.getElementById("gateway-dialog")?.open) && (window.SomaUI?.state?.queuedMessages?.get?.("default") || []).length === 0);
            },
          });
          // Post-send duplicate turn_completed + 450ms late/duplicate observation window.
          await p.evaluate(() => {
            window.SomaUI.handleBridgeEvent({ session_id: "default", type: "turn_completed", output_text: "dup_after_send" });
          });
          await delay(450);
          timeline.push({ at: Date.now() - t0, event: "v25-p1-s4-observe-end" });
        }
        const retryTurns = turnHits.slice(beforeRetry).filter((h) => h.content.includes("缺授权重试队列项"));
        const qAfterRetry = await readQueue();

        const checks = [
          { name: "queueNotMarkedFailedWhileWaitingConfig", ok: qWhileWaiting.length >= 1 && !qWhileWaiting[0].failed },
          { name: "queueSentOnceWithDemoPngNoFailedResidue", ok: s1Obs.ok && coreTurns.length === 1 && coreTurns[0].sid === "default" && coreTurns[0].attachment_ids.join(",") === "demo.png" && qAfterSave.every((q) => !q.failed) },
          { name: "unrelatedDraftAndAttachmentsIntact", ok: draftAfterSave.val === "未发送的私人草稿" && draftAfterSave.imgIds.join(",") === "draft.png" && draftAfterSave.txtNames.includes("priv.txt") },
          { name: "closeKeepsSingleCopyNotFailed", ok: dlg2Open && qAfterClose.filter((q) => q.text === "关窗保留队列项").length === 1 && qAfterClose.every((q) => !q.failed) },
          { name: "switchToBSaveZeroAutoTurns", ok: dlg3Open && turnsAfterSwitchSave.length === 0 },
          { name: "missingAuth500RetryAndDupReceiptSingleSend", ok: dlg4Open && stayedOpenOn500 && zeroTurnsOn500 && s4Obs.ok && retryTurns.length === 1 && retryTurns[0].attachment_ids.length === 0 && qAfterRetry.every((q) => !q.failed) },
        ];
        const report = { mocked: true, checks, timeline, activateLog, s1Obs, s4Obs, dlg2Open, dlg3Open, dlg4Open, qWhileWaiting, qAfterSave, qAfterRetry, draftAfterSave, coreTurns, qAfterClose, turnsAfterSwitchSave, stayedOpenOn500, zeroTurnsOn500, retryTurns, turnHits };
        fs.writeFileSync(path.join(outDir, "v25-p1-queue-gateway.json"), JSON.stringify(report, null, 2));
        const failedChecks = checks.filter((c) => !c.ok);
        assert(failedChecks.length === 0, `V25-P1 sub-scenario(s) failed: ${failedChecks.map((c) => c.name).join(", ")}`);
        return { scenariosPassed: checks.length, total: checks.length };
      } finally {
        await ctx.close();
      }
    });

    // -------------------------------------------------------------------------
    // V2.6 P0-1: Isolate Geek per-session drafts, failures & consumed auth clear
    // -------------------------------------------------------------------------
    await runCheck(results, "V26-P0-1-GEEK-SESSION-AND-FAILURE-ISOLATION", async () => {
      const TINY_PNG = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=", "base64");
      const TINY_B64 = TINY_PNG.toString("base64");
      const ctx = await browser.newContext({ viewport: { width: 1440, height: 920 } });
      const turnHits = [];
      let turnBehavior = "ok"; // ok | hold503 | hold504 | holdAbort
      let releaseHold = null;
      let holdGate = null;
      const armHold = (kind) => {
        turnBehavior = kind;
        holdGate = new Promise((res) => { releaseHold = res; });
      };
      try {
        const p = await ctx.newPage();
        lastActivePage = p;
        const m = createMockController();
        m.sessions = [
          { session_id: "default", title: "会话 A（default）", model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio", workspace_root: "D:/Demo/Synoe", updated_at_ms: Date.now(), record_count: 2 },
          { session_id: "demo-1", title: "会话 B（demo-1）", model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio", workspace_root: "D:/Demo/Synoe", updated_at_ms: Date.now() - 1000, record_count: 2 },
        ];
        await installInterceptors(p, m);
        await p.route("**/v1/gateway", (r) => r.request().method() === "GET" ? jsonResponse(r, { configured: true, has_auth: true, provider_id: "axon-local", api_format: "openai_compatible", endpoint_url: "http://127.0.0.1:11434/v1", default_model: "axon-default" }) : r.fallback());
        await p.route("**/v1/attachments", (r) => r.request().method() === "POST" ? jsonResponse(r, { id: "from-A", filename: "demo.png", media_type: "image/png", data_url: `data:image/png;base64,${TINY_B64}` }) : r.fallback());
        await p.route("**/v1/attachments/*", (r) => jsonResponse(r, { ok: true }));
        await p.route("**/v1/sessions/*/turns", async (r) => {
          const b = r.request().postDataJSON() || {};
          const sid = decodeURIComponent((new URL(r.request().url()).pathname.match(/\/v1\/sessions\/([^/]+)\/turns$/) || [])[1] || "");
          turnHits.push({ sid, content: b.content || "", attachment_ids: b.attachment_ids || [] });
          if (turnBehavior !== "ok") {
            const mode = turnBehavior;
            turnBehavior = "ok";
            const g = holdGate;
            holdGate = null;
            if (g) await g;
            if (mode === "holdAbort") return r.abort("failed");
            return jsonResponse(r, { error: `geek-${mode}` }, mode === "hold504" ? 504 : 503);
          }
          return jsonResponse(r, { ok: true });
        });
        await p.goto(`${baseUrl}/`, { waitUntil: "domcontentloaded" });
        await waitPageReady(p, { requireGateway: true });

        const sel = async (sid) => {
          await p.waitForFunction(() => document.documentElement.dataset.mode === "studio", null, { timeout: 5000 }).catch(() => {});
          await p.locator(`.session-item[title*="(${sid})"]`).first().click({ position: { x: 20, y: 14 }, timeout: 6000 });
          await p.waitForFunction((target) => window.SomaUI?.state?.activeSessionId === target && !window.SomaUI?.state?.switchingSession, sid, { timeout: 6000 });
          await delay(140);
        };

        // 1. Core repro (geekCross.part): Studio A keeps draft+from-A; Geek A gets 503 -> switch Studio -> B -> Geek -> B empty (0 turns on Enter) -> return A recovers!
        await p.fill("#studio-input", "仅供 Studio 的未发草稿");
        await p.setInputFiles("#composer-attachment-input", { name: "demo.png", mimeType: "image/png", buffer: TINY_PNG });
        await p.waitForFunction(() => (window.SomaUI?.state?.stagedAttachments || []).some((a) => a.id === "from-A"), null, { timeout: 5000 });
        await p.keyboard.press("Control+Shift+T");
        await p.locator("#geek-input").waitFor({ state: "visible", timeout: 5000 });
        armHold("hold503");
        await p.fill("#geek-input", "Geek 第一条");
        await p.press("#geek-input", "Enter");
        await delay(100);
        if (releaseHold) releaseHold();
        await delay(350);
        const geekAAfter503 = await p.locator("#geek-input").inputValue();
        await p.keyboard.press("Control+Shift+T");
        await p.locator("#studio-input").waitFor({ state: "visible", timeout: 5000 });
        await sel("demo-1");
        await p.keyboard.press("Control+Shift+T");
        await p.locator("#geek-input").waitFor({ state: "visible", timeout: 5000 });
        const geekBVal = await p.locator("#geek-input").inputValue();
        const turnsBeforeBEnter = turnHits.length;
        await p.press("#geek-input", "Enter");
        await delay(200);
        const turnsOnEmptyBEnter = turnHits.length - turnsBeforeBEnter;

        // 2. B writes its own Geek draft -> switch back to A -> A keeps "Geek 第一条", B keeps its own draft on revisit.
        await p.fill("#geek-input", "B 自有 Geek 草稿");
        await p.keyboard.press("Control+Shift+T");
        await p.locator("#studio-input").waitFor({ state: "visible", timeout: 5000 });
        await sel("default");
        await p.keyboard.press("Control+Shift+T");
        await p.locator("#geek-input").waitFor({ state: "visible", timeout: 5000 });
        const geekAReturned = await p.locator("#geek-input").inputValue();
        await p.keyboard.press("Control+Shift+T");
        await p.locator("#studio-input").waitFor({ state: "visible", timeout: 5000 });
        await sel("demo-1");
        await p.keyboard.press("Control+Shift+T");
        await p.locator("#geek-input").waitFor({ state: "visible", timeout: 5000 });
        const geekBOwnRestored = await p.locator("#geek-input").inputValue();
        await p.keyboard.press("Control+Shift+T");
        await p.locator("#studio-input").waitFor({ state: "visible", timeout: 5000 });
        await sel("default");
        await p.keyboard.press("Control+Shift+T");
        await p.locator("#geek-input").waitFor({ state: "visible", timeout: 5000 });

        // 3. Core repro (geekFail.part): A Geek request held -> type second line -> 503 -> Studio load failed -> back Geek BOTH preserved & submittable once each!
        armHold("hold503");
        await p.fill("#geek-input", "Geek 挂起一条");
        await p.press("#geek-input", "Enter");
        await delay(100);
        await p.fill("#geek-input", "Geek 第二条尚未提交");
        if (releaseHold) releaseHold();
        await delay(350);
        await p.keyboard.press("Control+Shift+T");
        await p.locator("#studio-input").waitFor({ state: "visible", timeout: 5000 });
        const failCardText = await p.evaluate(() => document.body.innerText);
        const loadBtnClicked = await clickIfVisible(p.locator('[data-action="restore-failed-submission"]').first());
        await delay(200);
        await p.screenshot({ path: path.join(outDir, "v26-p0-1-geek-isolation.png") });
        await p.keyboard.press("Control+Shift+T");
        await p.locator("#geek-input").waitFor({ state: "visible", timeout: 5000 });
        const geekAfterFailLoad = await p.locator("#geek-input").inputValue();
        const stashedGeek = await p.evaluate(() => {
          const list = typeof window.SomaUI?.getSessionStashedDrafts === "function"
            ? window.SomaUI.getSessionStashedDrafts("default")
            : [];
          return list.map((x) => ({ source: x.source || "", rawText: x.rawText || "" }));
        });
        const studioAfterGeekFail = await p.evaluate(() => ({
          val: document.getElementById("studio-input")?.value || "",
          imgIds: (window.SomaUI?.state?.stagedAttachments || []).map((a) => a.id),
        }));

        // Manually submit whichever is in #geek-input, then restore stashed Geek item and submit manually.
        const beforeBothSend = turnHits.length;
        await p.press("#geek-input", "Enter");
        await delay(200);
        await p.keyboard.press("Control+Shift+T");
        await p.locator("#studio-input").waitFor({ state: "visible", timeout: 5000 });
        await delay(100);
        await clickIfVisible(p.locator('[data-action="restore-stashed-draft"]').first());
        await delay(150);
        await p.keyboard.press("Control+Shift+T");
        await p.locator("#geek-input").waitFor({ state: "visible", timeout: 5000 });
        await p.press("#geek-input", "Enter");
        await delay(200);
        const manualBothTurns = turnHits.slice(beforeBothSend);

        // 4. 504 & network abort produce zero auto-replay.
        const before504 = turnHits.length;
        armHold("hold504");
        await p.fill("#geek-input", "Geek 504 测试");
        await p.press("#geek-input", "Enter");
        await delay(80);
        if (releaseHold) releaseHold();
        await delay(300);
        const turns504 = turnHits.slice(before504);

        const beforeAbort = turnHits.length;
        armHold("holdAbort");
        await p.fill("#geek-input", "Geek Abort 测试");
        await p.press("#geek-input", "Enter");
        await delay(80);
        if (releaseHold) releaseHold();
        await delay(300);
        const turnsAbort = turnHits.slice(beforeAbort);

        // 5. Deleted source session late 503 does not resurrect or leak into B.
        armHold("hold503");
        await p.fill("#geek-input", "待删会话 Geek");
        await p.press("#geek-input", "Enter");
        await delay(80);
        m.sessions = m.sessions.filter((s) => s.session_id !== "default");
        await p.evaluate(async () => {
          await window.SomaUI?.refreshSessions?.();
          window.SomaUI?.purgeSessionState?.("default");
        });
        if (releaseHold) releaseHold();
        await delay(300);
        const deletedResurrected = await p.evaluate(() => Boolean(window.SomaUI?.state?.geekSessionDrafts?.has?.("default")));

        // 6. Isolated gateway context: Geek missing_auth clears ONLY consumed input, preserves newly typed text & keeps input on Esc cancel.
        const gwCtx = await browser.newContext({ viewport: { width: 1440, height: 920 } });
        let authClearOk = false;
        let authKeepNewOk = false;
        let authEscKeepOk = false;
        try {
          const gp = await gwCtx.newPage();
          const gm = createMockController();
          let gwHasAuth = false;
          let holdAct = false;
          let relAct = null;
          const gHits = [];
          await installInterceptors(gp, gm);
          await gp.route("**/v1/gateway", (r) => r.request().method() === "GET" ? jsonResponse(r, { configured: true, has_auth: gwHasAuth, provider_id: "custom", endpoint_url: "https://example.invalid/v1", default_model: "demo" }) : r.fallback());
          await gp.route("**/desktop/gateway/activate", async (r) => {
            if (holdAct) {
              holdAct = false;
              await new Promise((res) => { relAct = res; });
            }
            gwHasAuth = true;
            return jsonResponse(r, { ok: true, saved_providers: ["custom"] });
          });
          await gp.route("**/v1/sessions/*/turns", (r) => {
            const b = r.request().postDataJSON() || {};
            gHits.push({ content: b.content || "", attachment_ids: b.attachment_ids || [] });
            return jsonResponse(r, { ok: true });
          });
          await gp.goto(`${baseUrl}/`, { waitUntil: "domcontentloaded" });
          await waitPageReady(gp);
          await gp.evaluate(() => window.SomaUI?.upsertProvider?.({ name: "示例", provider_id: "custom", endpoint_url: "https://example.invalid/v1", default_model: "demo", storage_mode: "vault" }));
          await gp.keyboard.press("Control+Shift+T");
          await gp.locator("#geek-input").waitFor({ state: "visible", timeout: 5000 });
          // (a) Consumed input cleared on save success
          await gp.fill("#geek-input", "Geek 补授权即清");
          await gp.press("#geek-input", "Enter");
          await selectFirstGatewayProvider(gp);
          await clickStable(gp.locator("#btn-gw-save"));
          await gp.waitForSelector("#gateway-dialog", { state: "hidden", timeout: 5000 }).catch(() => {});
          await delay(300);
          authClearOk = gHits.filter((h) => h.content.includes("Geek 补授权即清")).length === 1 && (await gp.locator("#geek-input").inputValue()) === "";
          // (b) Esc keeps input intact
          gwHasAuth = false;
          await gp.evaluate(() => window.SomaUI?.refreshGatewayStatus?.());
          await delay(100);
          await gp.fill("#geek-input", "Geek 取消保留");
          await gp.press("#geek-input", "Enter");
          const dlgBOpen = await gp.waitForSelector("#gateway-dialog[open]", { timeout: 4000 }).then(() => true).catch(() => false);
          if (dlgBOpen) {
            await gp.keyboard.press("Escape");
            await delay(150);
          }
          authEscKeepOk = dlgBOpen && (await gp.locator("#geek-input").inputValue()) === "Geek 取消保留";
          // (c) New text typed during activate save is preserved!
          await gp.press("#geek-input", "Enter");
          const dlgCOpen = await gp.waitForSelector("#gateway-dialog[open]", { timeout: 4000 }).then(() => true).catch(() => false);
          if (dlgCOpen) {
            await selectFirstGatewayProvider(gp);
            holdAct = true;
            await clickStable(gp.locator("#btn-gw-save"));
            await delay(80);
            await gp.evaluate(() => {
              const el = document.getElementById("geek-input");
              if (el) {
                el.value = "保存期间新写内容";
                el.dispatchEvent(new Event("input", { bubbles: true }));
              }
            });
            if (relAct) relAct();
            await gp.waitForSelector("#gateway-dialog", { state: "hidden", timeout: 5000 }).catch(() => {});
            await delay(350);
            authKeepNewOk = gHits.filter((h) => h.content.includes("Geek 取消保留")).length === 1 && (await gp.locator("#geek-input").inputValue()) === "保存期间新写内容";
          }
        } finally {
          await gwCtx.close();
        }

        const checks = [
          { name: "geekBEmptyAfterAGeek503", ok: geekAAfter503 === "Geek 第一条" && geekBVal === "" && turnsOnEmptyBEnter === 0 },
          { name: "geekPerSessionDraftsIsolated", ok: geekAReturned === "Geek 第一条" && geekBOwnRestored === "B 自有 Geek 草稿" },
          { name: "geekFailLoadPreservesSecondDraftAndLabelsTarget", ok: loadBtnClicked && /Geek|命令框/.test(failCardText) && geekAfterFailLoad === "Geek 挂起一条" && stashedGeek.some((s) => s.rawText === "Geek 第二条尚未提交") && studioAfterGeekFail.val === "仅供 Studio 的未发草稿" && studioAfterGeekFail.imgIds.includes("from-A") },
          { name: "geekBothManualSubmitOnceEach", ok: manualBothTurns.some((t) => t.content.includes("Geek 挂起一条")) && manualBothTurns.some((t) => t.content.includes("Geek 第二条尚未提交")) && manualBothTurns.length === 2 },
          { name: "geek504AndAbortNoAutoReplay", ok: turns504.length === 1 && turnsAbort.length === 1 },
          { name: "deletedSourceNoResurrection", ok: !deletedResurrected },
          { name: "geekAuthClearsOnlyConsumedAndPreservesNewAndCancel", ok: authClearOk && authEscKeepOk && authKeepNewOk },
        ];
        const report = { mocked: true, checks, geekAAfter503, geekBVal, turnsOnEmptyBEnter, geekAReturned, geekBOwnRestored, loadBtnClicked, geekAfterFailLoad, stashedGeek, studioAfterGeekFail, manualBothTurns, turns504, turnsAbort, deletedResurrected, authClearOk, authEscKeepOk, authKeepNewOk, turnHits };
        fs.writeFileSync(path.join(outDir, "v26-p0-1-geek-isolation.json"), JSON.stringify(report, null, 2));
        const failedChecks = checks.filter((c) => !c.ok);
        assert(failedChecks.length === 0, `V26-P0-1 sub-scenario(s) failed: ${failedChecks.map((c) => c.name).join(", ")}`);
        return { scenariosPassed: checks.length, total: checks.length };
      } finally {
        if (releaseHold) releaseHold();
        await ctx.close();
      }
    });

    // -------------------------------------------------------------------------
    // V2.6 P0-2: /live slash command preserves source end-to-end across auth
    // -------------------------------------------------------------------------
    await runCheck(results, "V26-P0-2-SLASH-LIVE-SOURCE-ATTRIBUTION", async () => {
      const TINY_PNG = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=", "base64");
      const TINY_B64 = TINY_PNG.toString("base64");
      const ctx = await browser.newContext({ viewport: { width: 1440, height: 920 } });
      let configured = true;
      let hasAuth = false;
      let failActivateOnce = false;
      const turnHits = [];
      try {
        const p = await ctx.newPage();
        lastActivePage = p;
        const m = createMockController();
        m.sessions = [
          { session_id: "default", title: "会话 A（default）", model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio", workspace_root: "D:/Demo/Synoe", updated_at_ms: Date.now(), record_count: 2 },
          { session_id: "demo-1", title: "会话 B（demo-1）", model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio", workspace_root: "D:/Demo/Synoe", updated_at_ms: Date.now() - 1000, record_count: 2 },
        ];
        await installInterceptors(p, m);
        await p.route("**/v1/gateway", (r) => r.request().method() === "GET" ? jsonResponse(r, { configured, has_auth: hasAuth, provider_id: "custom", endpoint_url: "https://example.invalid/v1", default_model: "demo" }) : r.fallback());
        await p.route("**/desktop/gateway/activate", (r) => {
          if (failActivateOnce) {
            failActivateOnce = false;
            return jsonResponse(r, { error: "sim 500" }, 500);
          }
          configured = true;
          hasAuth = true;
          return jsonResponse(r, { ok: true, saved_providers: ["custom"] });
        });
        await p.route("**/v1/attachments", (r) => r.request().method() === "POST" ? jsonResponse(r, { id: "from-A", filename: "demo.png", media_type: "image/png", data_url: `data:image/png;base64,${TINY_B64}` }) : r.fallback());
        await p.route("**/v1/attachments/*", (r) => jsonResponse(r, { ok: true }));
        await p.route("**/v1/sessions/*/turns", (r) => {
          const b = r.request().postDataJSON() || {};
          const sid = decodeURIComponent((new URL(r.request().url()).pathname.match(/\/v1\/sessions\/([^/]+)\/turns$/) || [])[1] || "");
          turnHits.push({ sid, content: b.content || "", attachment_ids: b.attachment_ids || [] });
          return jsonResponse(r, { ok: true });
        });
        await p.goto(`${baseUrl}/`, { waitUntil: "domcontentloaded" });
        await waitPageReady(p);
        await p.evaluate(() => window.SomaUI?.upsertProvider?.({ name: "示例服务商", provider_id: "custom", endpoint_url: "https://example.invalid/v1", default_model: "demo", storage_mode: "vault" }));
        await delay(150);

        // 1. Core repro (slashAuth.part): configured=true, has_auth=false; Studio has text+from-A+keep.txt; Geek "/live 测试配置续发" -> dialog source==="geek" -> save -> 1 turn empty attachments -> Studio intact -> manual Studio sends from-A+STUDIO-ONLY!
        await p.fill("#studio-input", "仅供 Studio 的未发草稿");
        await p.setInputFiles("#composer-attachment-input", { name: "demo.png", mimeType: "image/png", buffer: TINY_PNG });
        await p.waitForFunction(() => (window.SomaUI?.state?.stagedAttachments || []).some((a) => a.id === "from-A"), null, { timeout: 5000 });
        await p.evaluate(() => {
          const dt = new DataTransfer();
          dt.items.add(new File(["STUDIO-ONLY"], "keep.txt", { type: "text/plain" }));
          document.querySelector(".center-stage").dispatchEvent(new DragEvent("drop", { dataTransfer: dt, bubbles: true, cancelable: true }));
        });
        await delay(150);
        await p.keyboard.press("Control+Shift+T");
        await p.locator("#geek-input").waitFor({ state: "visible", timeout: 5000 });
        await p.fill("#geek-input", "/live 测试配置续发");
        await p.press("#geek-input", "Enter");
        await p.waitForSelector("#gateway-dialog[open]", { timeout: 5000 });
        const pendingSource = await p.evaluate(() => window.SomaUI?.state?.pendingFirstMessage?.source || "");
        await selectFirstGatewayProvider(p);
        await clickStable(gpBtn(p));
        await p.waitForSelector("#gateway-dialog", { state: "hidden", timeout: 5000 }).catch(() => {});
        await delay(400);
        const slashLiveTurn = turnHits.find((h) => h.content.includes("测试配置续发")) || null;
        const geekValAfterLiveSave = await p.locator("#geek-input").inputValue();
        await p.keyboard.press("Control+Shift+T");
        await p.locator("#studio-input").waitFor({ state: "visible", timeout: 5000 });
        const studioAfterSlashLive = await p.evaluate(() => ({
          val: document.getElementById("studio-input")?.value || "",
          imgIds: (window.SomaUI?.state?.stagedAttachments || []).map((a) => a.id),
          txtNames: (window.SomaUI?.state?.stagedTextAttachments || []).map((a) => a.name || a.filename || ""),
        }));
        await p.screenshot({ path: path.join(outDir, "v26-p0-2-slash-live-auth.png") });
        const beforeStudioSend = turnHits.length;
        await p.press("#studio-input", "Enter");
        await delay(250);
        const studioManualTurn = turnHits[beforeStudioSend] || null;

        // 2. First-time unconfigured Geek /live -> Esc preserves "/live 首次未配" in #geek-input.
        configured = false;
        hasAuth = false;
        await p.evaluate(() => window.SomaUI?.refreshGatewayStatus?.());
        await delay(120);
        await p.keyboard.press("Control+Shift+T");
        await p.fill("#geek-input", "/live 首次未配");
        await p.press("#geek-input", "Enter");
        await p.waitForSelector("#gateway-dialog[open]", { timeout: 5000 });
        await p.keyboard.press("Escape");
        await delay(150);
        const geekAfterEsc = await p.locator("#geek-input").inputValue();

        // 3. Save 500 retry -> exact 1 send; duplicate receipt -> 0 extra; switch B while open -> 0 auto sends.
        failActivateOnce = true;
        const beforeRetry = turnHits.length;
        await p.press("#geek-input", "Enter");
        const retryDlgOpen = await p.waitForSelector("#gateway-dialog[open]", { timeout: 3000 }).then(() => true).catch(() => false);
        let stayedOpen500 = false;
        if (retryDlgOpen) {
          await selectFirstGatewayProvider(p);
          await clickStable(gpBtn(p));
          await delay(250);
          stayedOpen500 = await p.evaluate(() => Boolean(document.getElementById("gateway-dialog")?.open));
          await clickStable(gpBtn(p));
          await p.waitForSelector("#gateway-dialog", { state: "hidden", timeout: 5000 }).catch(() => {});
          await p.evaluate(() => {
            window.SomaUI?.handleBridgeEvent?.({ session_id: "default", type: "turn_completed", output_text: "dup" });
          });
          await delay(300);
        } else {
          failActivateOnce = false;
        }
        const retryLiveTurns = turnHits.slice(beforeRetry).filter((h) => h.content.includes("首次未配"));

        configured = false;
        hasAuth = false;
        await p.evaluate(() => window.SomaUI?.refreshGatewayStatus?.());
        await delay(100);
        const beforeSwitchSave = turnHits.length;
        await p.fill("#geek-input", "/live 切B不发");
        await p.press("#geek-input", "Enter");
        const switchDlgOpen = await p.waitForSelector("#gateway-dialog[open]", { timeout: 3000 }).then(() => true).catch(() => false);
        if (switchDlgOpen) {
          await p.evaluate(() => window.SomaUI?.selectSession?.("demo-1"));
          await p.waitForFunction(() => window.SomaUI?.state?.activeSessionId === "demo-1", null, { timeout: 5000 });
          await selectFirstGatewayProvider(p);
          await clickStable(gpBtn(p));
          await delay(350);
        }
        const switchSaveTurns = turnHits.slice(beforeSwitchSave);

        // 4. Studio /live attribution:
        //    (a) Studio WITHOUT attachments: /live Studio入口 -> pendingSource === "studio", 1 turn, empty attachments.
        //    (b) Studio WITH from-A: "/live Studio带图" is classified as normal message (V2.4 P0-2 rule) carrying ["from-A"].
        await p.evaluate(() => window.SomaUI?.selectSession?.("default"));
        await p.waitForFunction(() => window.SomaUI?.state?.activeSessionId === "default", null, { timeout: 5000 });
        await p.keyboard.press("Control+Shift+T");
        await p.locator("#studio-input").waitFor({ state: "visible", timeout: 5000 });
        await p.evaluate(() => {
          window.SomaUI?.clearStagedAttachments?.("default");
          window.SomaUI?.clearStagedTextAttachments?.("default");
        });
        configured = true;
        hasAuth = false;
        await p.evaluate(() => window.SomaUI?.refreshGatewayStatus?.());
        await delay(120);
        const beforeStudioSlash = turnHits.length;
        await p.fill("#studio-input", "/live Studio入口");
        await p.press("#studio-input", "Enter");
        const studioSlashDlgOpen = await p.waitForSelector("#gateway-dialog[open]", { timeout: 3000 }).then(() => true).catch(() => false);
        const studioPendingSource = studioSlashDlgOpen ? await p.evaluate(() => window.SomaUI?.state?.pendingFirstMessage?.source || "") : "";
        if (studioSlashDlgOpen) {
          await selectFirstGatewayProvider(p);
          await clickStable(gpBtn(p));
          await p.waitForSelector("#gateway-dialog", { state: "hidden", timeout: 5000 }).catch(() => {});
          await delay(350);
        }
        const studioSlashTurns = turnHits.slice(beforeStudioSlash).filter((h) => h.content.includes("Studio入口"));

        configured = true;
        hasAuth = true;
        await p.evaluate(() => window.SomaUI?.refreshGatewayStatus?.());
        await delay(120);
        await p.setInputFiles("#composer-attachment-input", { name: "demo.png", mimeType: "image/png", buffer: TINY_PNG });
        await p.waitForFunction(() => (window.SomaUI?.state?.stagedAttachments || []).some((a) => a.id === "from-A"), null, { timeout: 5000 });
        const beforeStudioMsg = turnHits.length;
        await p.fill("#studio-input", "/live Studio带图");
        await p.press("#studio-input", "Enter");
        await delay(300);
        const studioWithImgTurns = turnHits.slice(beforeStudioMsg).filter((h) => h.content.includes("/live Studio带图"));

        function gpBtn(page) { return page.locator("#btn-gw-save"); }

        const checks = [
          { name: "pendingSourceIsGeek", ok: pendingSource === "geek" },
          { name: "slashLiveSentOnceEmptyAttAndGeekCleared", ok: Boolean(slashLiveTurn) && slashLiveTurn.attachment_ids.length === 0 && geekValAfterLiveSave === "" },
          { name: "studioTextImgTxtCompletelyIntact", ok: studioAfterSlashLive.val === "仅供 Studio 的未发草稿" && studioAfterSlashLive.imgIds.includes("from-A") && studioAfterSlashLive.txtNames.includes("keep.txt") },
          { name: "studioManualSendCarriesAll", ok: Boolean(studioManualTurn) && studioManualTurn.attachment_ids.join(",") === "from-A" && studioManualTurn.content.includes("STUDIO-ONLY") },
          { name: "unconfiguredEscPreservesCommand", ok: geekAfterEsc === "/live 首次未配" },
          { name: "save500RetrySingleSend", ok: retryDlgOpen && stayedOpen500 && retryLiveTurns.length === 1 },
          { name: "switchDuringSaveZeroAutoTurns", ok: switchDlgOpen && switchSaveTurns.length === 0 },
          { name: "studioSlashLiveAndWithImageRule", ok: studioPendingSource === "studio" && studioSlashTurns.length === 1 && studioSlashTurns[0].attachment_ids.length === 0 && studioWithImgTurns.length === 1 && studioWithImgTurns[0].attachment_ids.join(",") === "from-A" },
        ];
        const report = { mocked: true, checks, pendingSource, slashLiveTurn, geekValAfterLiveSave, studioAfterSlashLive, studioManualTurn, geekAfterEsc, retryDlgOpen, stayedOpen500, retryLiveTurns, switchDlgOpen, switchSaveTurns, studioPendingSource, studioSlashTurns, studioWithImgTurns, turnHits };
        fs.writeFileSync(path.join(outDir, "v26-p0-2-slash-live-auth.json"), JSON.stringify(report, null, 2));
        const failedChecks = checks.filter((c) => !c.ok);
        assert(failedChecks.length === 0, `V26-P0-2 sub-scenario(s) failed: ${failedChecks.map((c) => c.name).join(", ")}`);
        return { scenariosPassed: checks.length, total: checks.length };
      } finally {
        await ctx.close();
      }
    });

    // -------------------------------------------------------------------------
    // V2.6 P0-3: Protect dirty queue-edit text, images & TXT from silent loss
    // -------------------------------------------------------------------------
    await runCheck(results, "V26-P0-3-ACTIVE-EDIT-DIRTY-PROTECTION", async () => {
      const PNG_DEMO = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=", "base64");
      const PNG_DRAFT = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAFAAAABQCAIAAAABc2X6AAAAk0lEQVR4nOXOMQEAMAyAMIZ/z52L9iAK8oYWiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYrwPbPt2/AZ+/FzLwAAAAAElFTkSuQmCC", "base64");
      const ctx = await browser.newContext({ viewport: { width: 1440, height: 920 } });
      const turnHits = [];
      try {
        const p = await ctx.newPage();
        lastActivePage = p;
        const m = createMockController();
        m.sessions = [
          { session_id: "default", title: "会话 A（default）", model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio", workspace_root: "D:/Demo/Synoe", updated_at_ms: Date.now(), record_count: 2 },
          { session_id: "demo-1", title: "会话 B（demo-1）", model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio", workspace_root: "D:/Demo/Synoe", updated_at_ms: Date.now() - 1000, record_count: 2 },
        ];
        await installInterceptors(p, m);
        await p.route("**/v1/gateway", (r) => r.request().method() === "GET" ? jsonResponse(r, { configured: true, has_auth: true, provider_id: "axon-local", api_format: "openai_compatible", endpoint_url: "http://127.0.0.1:11434/v1", default_model: "axon-default" }) : r.fallback());
        await p.route("**/v1/attachments", (r) => {
          if (r.request().method() !== "POST") return r.fallback();
          const fn = (r.request().postDataJSON() || {}).filename || "demo.png";
          const b64 = fn === "draft.png" ? PNG_DRAFT.toString("base64") : PNG_DEMO.toString("base64");
          return jsonResponse(r, { id: fn, filename: fn, media_type: "image/png", data_url: `data:image/png;base64,${b64}` });
        });
        await p.route("**/v1/attachments/*", (r) => jsonResponse(r, { ok: true }));
        await p.route("**/v1/sessions/*/turns", (r) => {
          const b = r.request().postDataJSON() || {};
          turnHits.push({ content: b.content || "", attachment_ids: b.attachment_ids || [] });
          return jsonResponse(r, { ok: true });
        });
        await p.goto(`${baseUrl}/`, { waitUntil: "domcontentloaded" });
        await waitPageReady(p, { requireGateway: true });

        const readStashes = () => p.evaluate(() => {
          const raw = typeof window.SomaUI?.getSessionStashedDrafts === "function"
            ? window.SomaUI.getSessionStashedDrafts("default")
            : (() => {
                const v = window.SomaUI?.state?.stashedDraftsBySession?.get?.("default");
                if (Array.isArray(v)) return v;
                return v ? [v] : [];
              })();
          return raw.map((s) => ({
            rawText: s.rawText || "",
            kind: s.kind || "",
            imgIds: (s.images || []).map((i) => i.id),
            txtNames: (s.textAttachments || []).map((t) => t.name || t.filename || ""),
          }));
        });
        const readQueueTexts = () => p.evaluate(() => (window.SomaUI?.state?.queuedMessages?.get?.("default") || []).map((q) => q.rawText));

        // 1. Core repro (multiEdit.part): Q1 (+demo.png) & Q2, private draft (+draft.png) -> edit Q1 -> dirty edit ("尚未提交的改文"+edited.png+notes.txt) -> click Edit Q2 -> Q1 back in queue, BOTH private draft and dirty edit stashed, 0 auto turns!
        await p.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "prompt_planned" }));
        await p.fill("#studio-input", "解释我附上的图片");
        await p.setInputFiles("#composer-attachment-input", { name: "demo.png", mimeType: "image/png", buffer: PNG_DEMO });
        await p.waitForFunction(() => (window.SomaUI?.state?.stagedAttachments || []).some((a) => a.id === "demo.png"), null, { timeout: 5000 });
        await p.press("#studio-input", "Enter");
        await delay(120);
        await p.fill("#studio-input", "队列二");
        await p.press("#studio-input", "Enter");
        await delay(120);
        await p.fill("#studio-input", "未发送的私人草稿");
        await p.setInputFiles("#composer-attachment-input", { name: "draft.png", mimeType: "image/png", buffer: PNG_DRAFT });
        await p.waitForFunction(() => (window.SomaUI?.state?.stagedAttachments || []).some((a) => a.id === "draft.png"), null, { timeout: 5000 });
        await clickIfVisible(p.locator(".queue-action-btn").filter({ hasText: /^编辑$/ }).first());
        await delay(150);
        await p.fill("#studio-input", "尚未提交的改文");
        await p.setInputFiles("#composer-attachment-input", { name: "edited.png", mimeType: "image/png", buffer: PNG_DEMO });
        await p.waitForFunction(() => (window.SomaUI?.state?.stagedAttachments || []).some((a) => a.id === "edited.png"), null, { timeout: 5000 });
        await p.evaluate(() => {
          const dt = new DataTransfer();
          dt.items.add(new File(["KEEP-NOTES"], "notes.txt", { type: "text/plain" }));
          document.querySelector(".center-stage").dispatchEvent(new DragEvent("drop", { dataTransfer: dt, bubbles: true, cancelable: true }));
        });
        await delay(150);
        const beforeMultiEditTurns = turnHits.length;
        await clickIfVisible(p.locator(".queue-action-btn").filter({ hasText: /^编辑$/ }).first());
        await delay(200);
        const multiEditStashes = await readStashes();
        const multiEditQueue = await readQueueTexts();
        const multiEditComposer = await p.locator("#studio-input").inputValue();
        const multiEditAutoTurns = turnHits.length - beforeMultiEditTurns;
        await p.screenshot({ path: path.join(outDir, "v26-p0-3-active-edit.png") });

        // 2. Core repro (restoreActive.part): dirty edit Q2 ("改后点恢复"+ed2.png+n2.txt) -> click "恢复原草稿" on "未发送的私人草稿" -> Q2 back in queue, dirty edit stashed, 0 auto turns!
        await p.fill("#studio-input", "改后点恢复");
        await p.setInputFiles("#composer-attachment-input", { name: "ed2.png", mimeType: "image/png", buffer: PNG_DEMO });
        await p.waitForFunction(() => (window.SomaUI?.state?.stagedAttachments || []).some((a) => a.id === "ed2.png"), null, { timeout: 5000 });
        await p.evaluate(() => {
          const dt = new DataTransfer();
          dt.items.add(new File(["N2-BODY"], "n2.txt", { type: "text/plain" }));
          document.querySelector(".center-stage").dispatchEvent(new DragEvent("drop", { dataTransfer: dt, bubbles: true, cancelable: true }));
        });
        await delay(150);
        const beforeRestoreActiveTurns = turnHits.length;
        const privRestoreBtn = p.locator(".queue-item[data-stash-id]", { hasText: "未发送的私人草稿" }).locator('[data-action="restore-stashed-draft"]').first();
        if (!(await clickIfVisible(privRestoreBtn))) {
          await clickIfVisible(p.locator('[data-action="restore-stashed-draft"]').first());
        }
        await delay(200);
        const afterRestoreActiveStashes = await readStashes();
        const afterRestoreActiveQueue = await readQueueTexts();
        const afterRestoreActiveAutoTurns = turnHits.length - beforeRestoreActiveTurns;

        // 3. Cancel dirty edit (text-only change) preserves dirty edit in stash.
        await p.evaluate(() => {
          window.SomaUI?.clearStagedAttachments?.("default");
          window.SomaUI?.clearStagedTextAttachments?.("default");
          document.getElementById("studio-input").value = "";
        });
        await clickIfVisible(p.locator(".queue-action-btn").filter({ hasText: /^编辑$/ }).first());
        await delay(120);
        await p.fill("#studio-input", "仅改文字的编辑稿");
        await clickIfVisible(p.locator('[data-action="cancel-queue-edit"]').first());
        await delay(150);
        const stashesAfterTextCancel = await readStashes();

        // 4. Switch A->B->A + turn_completed while editing dirty Q -> 0 auto sends of dirty edit.
        const beforeConcurrentTurns = turnHits.length;
        await p.locator('.session-item[title*="(demo-1)"]').first().click({ position: { x: 20, y: 14 }, timeout: 6000 });
        await p.waitForFunction(() => window.SomaUI?.state?.activeSessionId === "demo-1", null, { timeout: 5000 });
        await p.locator('.session-item[title*="(default)"]').first().click({ position: { x: 20, y: 14 }, timeout: 6000 });
        await p.waitForFunction(() => window.SomaUI?.state?.activeSessionId === "default", null, { timeout: 5000 });
        await p.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "turn_completed", output_text: "done" }));
        await delay(500);
        const concurrentDrained = turnHits.slice(beforeConcurrentTurns);

        // 5. Manually restore "尚未提交的改文" and submit -> exact edited.png + KEEP-NOTES!
        const dirtyEditRestoreBtn = p.locator(".queue-item[data-stash-id]", { hasText: "尚未提交的改文" }).locator('[data-action="restore-stashed-draft"]').first();
        let dirtySubmitTurn = null;
        if (await clickIfVisible(dirtyEditRestoreBtn)) {
          await delay(150);
          const beforeDirtySubmit = turnHits.length;
          await p.press("#studio-input", "Enter");
          await delay(250);
          dirtySubmitTurn = turnHits[beforeDirtySubmit] || null;
        }

        const checks = [
          { name: "multiEditKeepsQueuePrivateAndDirtyEdit", ok: multiEditAutoTurns === 0 && multiEditQueue.includes("解释我附上的图片") && multiEditComposer === "队列二" && multiEditStashes.some((s) => s.rawText === "未发送的私人草稿" && s.imgIds.includes("draft.png")) && multiEditStashes.some((s) => s.rawText === "尚未提交的改文" && s.imgIds.includes("edited.png") && s.txtNames.includes("notes.txt")) },
          { name: "restoreActivePreservesDirtyEditAndQueue", ok: afterRestoreActiveAutoTurns === 0 && afterRestoreActiveQueue.length >= 2 && afterRestoreActiveStashes.some((s) => s.rawText === "改后点恢复" && s.imgIds.includes("ed2.png") && s.txtNames.includes("n2.txt")) },
          { name: "cancelDirtyTextEditKeepsInStash", ok: stashesAfterTextCancel.some((s) => s.rawText === "仅改文字的编辑稿") },
          { name: "concurrentDrainDoesNotAutoSendDirtyEdits", ok: concurrentDrained.every((t) => !t.content.includes("尚未提交的改文") && !t.content.includes("改后点恢复") && !t.content.includes("仅改文字的编辑稿")) },
          { name: "manualSubmitDirtyEditExact", ok: Boolean(dirtySubmitTurn) && dirtySubmitTurn.content.includes("尚未提交的改文") && dirtySubmitTurn.content.includes("KEEP-NOTES") && dirtySubmitTurn.attachment_ids.includes("edited.png") },
        ];
        const report = { mocked: true, checks, multiEditStashes, multiEditQueue, multiEditComposer, multiEditAutoTurns, afterRestoreActiveStashes, afterRestoreActiveQueue, afterRestoreActiveAutoTurns, stashesAfterTextCancel, concurrentDrained, dirtySubmitTurn, turnHits };
        fs.writeFileSync(path.join(outDir, "v26-p0-3-active-edit.json"), JSON.stringify(report, null, 2));
        const failedChecks = checks.filter((c) => !c.ok);
        assert(failedChecks.length === 0, `V26-P0-3 sub-scenario(s) failed: ${failedChecks.map((c) => c.name).join(", ")}`);
        return { scenariosPassed: checks.length, total: checks.length };
      } finally {
        await ctx.close();
      }
    });

    // -------------------------------------------------------------------------
    // V2.6 P1: Closing gateway config respects user choice over real HTTP SSE
    // -------------------------------------------------------------------------
    await runCheck(results, "V26-P1-CANCEL-CONFIG-NO-REOPEN-SSE", async () => {
      const PNG_DEMO = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=", "base64");
      const PNG_DRAFT = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAFAAAABQCAIAAAABc2X6AAAAk0lEQVR4nOXOMQEAMAyAMIZ/z52L9iAK8oYWiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYrwPbPt2/AZ+/FzLwAAAAAElFTkSuQmCC", "base64");
      const ctx = await browser.newContext({ viewport: { width: 1440, height: 920 } });
      let activeRes = null;
      const sseServer = http.createServer((req, res) => {
        activeRes = res;
        res.writeHead(200, {
          "Content-Type": "text/event-stream",
          "Cache-Control": "no-store",
          Connection: "keep-alive",
          "Access-Control-Allow-Origin": new URL(baseUrl).origin,
        });
        res.write(":ready\n\n");
      });
      await new Promise((r) => sseServer.listen(0, "127.0.0.1", r));
      let enabled = false;
      const turnHits = [];
      try {
        const p = await ctx.newPage();
        lastActivePage = p;
        const m = createMockController();
        await installInterceptors(p, m);
        await p.route(/\/v1\/sessions\/default\/events(\?|$)/, (route) =>
          route.continue({ url: `http://127.0.0.1:${sseServer.address().port}/events` })
        );
        await p.route("**/v1/gateway", (r) => r.request().method() === "GET" ? jsonResponse(r, { configured: enabled, has_auth: enabled, provider_id: "custom", endpoint_url: "https://example.invalid/v1", default_model: "demo" }) : r.fallback());
        await p.route("**/desktop/gateway/activate", (r) => { enabled = true; return jsonResponse(r, { ok: true, saved_providers: ["custom"] }); });
        await p.route("**/v1/attachments", (r) => {
          if (r.request().method() !== "POST") return r.fallback();
          const fn = (r.request().postDataJSON() || {}).filename || "demo.png";
          const b64 = fn === "draft.png" ? PNG_DRAFT.toString("base64") : PNG_DEMO.toString("base64");
          return jsonResponse(r, { id: fn, filename: fn, media_type: "image/png", data_url: `data:image/png;base64,${b64}` });
        });
        await p.route("**/v1/attachments/*", (r) => jsonResponse(r, { ok: true }));
        await p.route("**/v1/sessions/*/turns", (r) => {
          const b = r.request().postDataJSON() || {};
          turnHits.push({ content: b.content || "", attachment_ids: b.attachment_ids || [] });
          return jsonResponse(r, { ok: true });
        });
        await p.goto(`${baseUrl}/`, { waitUntil: "domcontentloaded" });
        await waitPageReady(p);
        await p.evaluate(() => window.SomaUI?.upsertProvider?.({ name: "示例服务商", provider_id: "custom", endpoint_url: "https://example.invalid/v1", default_model: "demo", storage_mode: "vault" }));
        await delay(250);
        if (!activeRes) throw new Error("V26-P1 live SSE server did not receive EventSource connection");

        const emit = (id, payload) => {
          activeRes.write(`id: ${id}\nevent: bridge\ndata: ${JSON.stringify({ ...payload, session_id: "default" })}\n\n`);
        };
        const readQueue = () => p.evaluate(() => (window.SomaUI?.state?.queuedMessages?.get?.("default") || []).map((q) => ({
          text: q.rawText,
          ids: q.attachmentIds || [],
          autoDrainDisabled: Boolean(q.autoDrainDisabled),
          configCancelled: Boolean(q.configCancelled),
          waitingConfig: Boolean(q.waitingConfig),
        })));

        emit(79, { type: "prompt_planned" });
        await delay(150);
        await p.fill("#studio-input", "解释我附上的图片");
        await p.setInputFiles("#composer-attachment-input", { name: "demo.png", mimeType: "image/png", buffer: PNG_DEMO });
        await p.waitForFunction(() => (window.SomaUI?.state?.stagedAttachments || []).some((a) => a.id === "demo.png"), null, { timeout: 5000 });
        await p.press("#studio-input", "Enter");
        await delay(150);
        await p.fill("#studio-input", "未发送的私人草稿");
        await p.setInputFiles("#composer-attachment-input", { name: "draft.png", mimeType: "image/png", buffer: PNG_DRAFT });
        await p.waitForFunction(() => (window.SomaUI?.state?.stagedAttachments || []).some((a) => a.id === "draft.png"), null, { timeout: 5000 });

        emit(80, { type: "turn_completed", output_text: "first" });
        await p.waitForSelector("#gateway-dialog[open]", { timeout: 5000 });
        await p.keyboard.press("Escape");
        await delay(250);
        const afterCancel = {
          dlgOpen: await p.evaluate(() => Boolean(document.getElementById("gateway-dialog")?.open)),
          queue: await readQueue(),
        };

        // Replay SAME id: 80 over real HTTP SSE -> must NOT reopen dialog!
        emit(80, { type: "turn_completed", output_text: "replay80" });
        await delay(350);
        const afterReplay80 = {
          dlgOpen: await p.evaluate(() => Boolean(document.getElementById("gateway-dialog")?.open)),
          turns: turnHits.length,
        };

        // Emit DIFFERENT id: 81 over real HTTP SSE -> must NOT reopen dialog!
        emit(81, { type: "turn_completed", output_text: "dup81" });
        await delay(400);
        const afterDup81 = {
          dlgOpen: await p.evaluate(() => Boolean(document.getElementById("gateway-dialog")?.open)),
          turns: turnHits.length,
          queue: await readQueue(),
          draftVal: await p.locator("#studio-input").inputValue(),
          draftImgs: await p.evaluate(() => (window.SomaUI?.state?.stagedAttachments || []).map((a) => a.id)),
        };
        await p.screenshot({ path: path.join(outDir, "v26-p1-cancel-config-sse.png") });

        // Manually configure gateway -> 0 auto sends of cancelled queue item -> manual continue button sends once!
        const dlgStillOpen = await p.evaluate(() => Boolean(document.getElementById("gateway-dialog")?.open));
        if (!dlgStillOpen) {
          await clickIfVisible(p.locator("#btn-banner-configure"));
        }
        await selectFirstGatewayProvider(p);
        await clickStable(p.locator("#btn-gw-save"));
        await p.waitForSelector("#gateway-dialog", { state: "hidden", timeout: 5000 }).catch(() => {});
        await delay(350);
        const turnsAfterManualConfig = turnHits.length;
        const contBtn = p.locator(".queue-action-btn.is-steer").first();
        if (await clickIfVisible(contBtn)) await delay(300);
        const turnsAfterManualContinue = turnHits.slice();
        const draftAfterManualContinue = await p.evaluate(() => ({
          val: document.getElementById("studio-input")?.value || "",
          imgIds: (window.SomaUI?.state?.stagedAttachments || []).map((a) => a.id),
        }));

        const checks = [
          { name: "escClosesAndDisablesAutoDrain", ok: !afterCancel.dlgOpen && afterCancel.queue.length === 1 && afterCancel.queue[0].autoDrainDisabled && afterCancel.queue[0].configCancelled },
          { name: "sameIdReplay80DoesNotReopen", ok: !afterReplay80.dlgOpen && afterReplay80.turns === 0 },
          { name: "diffIdDup81DoesNotReopen", ok: !afterDup81.dlgOpen && afterDup81.turns === 0 && afterDup81.queue.length === 1 && afterDup81.draftVal === "未发送的私人草稿" && afterDup81.draftImgs.join(",") === "draft.png" },
          { name: "manualConfigDoesNotAutoSendCancelled", ok: turnsAfterManualConfig === 0 },
          { name: "manualContinueSendsOnceKeepsDraft", ok: turnsAfterManualContinue.length === 1 && turnsAfterManualContinue[0].attachment_ids.join(",") === "demo.png" && draftAfterManualContinue.val === "未发送的私人草稿" && draftAfterManualContinue.imgIds.join(",") === "draft.png" },
        ];
        const report = { mocked: true, realSse: true, checks, afterCancel, afterReplay80, afterDup81, turnsAfterManualConfig, turnsAfterManualContinue, draftAfterManualContinue };
        fs.writeFileSync(path.join(outDir, "v26-p1-cancel-config-sse.json"), JSON.stringify(report, null, 2));
        const failedChecks = checks.filter((c) => !c.ok);
        assert(failedChecks.length === 0, `V26-P1 sub-scenario(s) failed: ${failedChecks.map((c) => c.name).join(", ")}`);
        return { scenariosPassed: checks.length, total: checks.length };
      } finally {
        if (activeRes) activeRes.end();
        sseServer.close();
        await ctx.close();
      }
    });

    // -------------------------------------------------------------------------
    // V2.7 P0-1 (Item A): Prevent duplicate in-flight Geek /live command submit
    // -------------------------------------------------------------------------
    await runCheck(results, "V27-P0-1-GEEK-SLASH-NO-DUPLICATE", async () => {
      const ctx = await browser.newContext({ viewport: { width: 1440, height: 920 } });
      const turnHits = [];
      let turnMode = "slowOk"; // slowOk | ok | delay503 | delay504 | delayAbort
      let turnDelayMs = 1350;
      try {
        const p = await ctx.newPage();
        lastActivePage = p;
        const m = createMockController();
        m.sessions = [
          { session_id: "default", title: "会话 A（default）", model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio", workspace_root: "D:/Demo/Synoe", updated_at_ms: Date.now(), record_count: 2 },
          { session_id: "demo-1", title: "会话 B（demo-1）", model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio", workspace_root: "D:/Demo/Synoe", updated_at_ms: Date.now() - 1000, record_count: 2 },
        ];
        await installInterceptors(p, m);
        await p.route("**/v1/gateway", (r) => r.request().method() === "GET" ? jsonResponse(r, { configured: true, has_auth: true, provider_id: "axon-local", api_format: "openai_compatible", endpoint_url: "http://127.0.0.1:11434/v1", default_model: "axon-default" }) : r.fallback());
        await p.route("**/v1/sessions/*/turns", async (r) => {
          const b = r.request().postDataJSON() || {};
          const sid = decodeURIComponent((new URL(r.request().url()).pathname.match(/\/v1\/sessions\/([^/]+)\/turns$/) || [])[1] || "");
          const hit = { at: Date.now(), sid, content: b.content || "", attachment_ids: b.attachment_ids || [] };
          turnHits.push(hit);
          if (turnDelayMs > 0) await delay(turnDelayMs);
          if (turnMode === "delay503") return jsonResponse(r, { error: "offline-test" }, 503);
          if (turnMode === "delay504") return jsonResponse(r, { error: "gateway-timeout" }, 504);
          if (turnMode === "delayAbort") return r.abort("failed");
          return jsonResponse(r, { ok: true });
        });
        await p.goto(`${baseUrl}/`, { waitUntil: "domcontentloaded" });
        await waitPageReady(p, { requireGateway: true });

        await p.keyboard.press("Control+Shift+T");
        await p.locator("#geek-input").waitFor({ state: "visible", timeout: 5000 });

        // 1. geekDouble.part: 1350ms slow turn, Enter -> 220ms -> Enter -> EXACT 1 request!
        const t0 = turnHits.length;
        turnMode = "slowOk";
        turnDelayMs = 1350;
        await p.fill("#geek-input", "/live ONE-INPUT-26");
        await p.keyboard.press("Enter");
        await p.waitForTimeout(220);
        await p.keyboard.press("Enter");
        await p.waitForTimeout(350);
        await p.screenshot({ path: path.join(outDir, "v27-p0-1-geek-double.png") });
        await p.waitForTimeout(1600);
        const doubleTurns = turnHits.slice(t0);
        const afterDoubleVal = await p.locator("#geek-input").inputValue();

        // 2. geekSingle.part control + long-press repeat Enter ignored
        const tSingle = turnHits.length;
        await p.fill("#geek-input", "/live SINGLE-CTRL-26");
        await p.keyboard.press("Enter");
        await p.waitForTimeout(180);
        await p.evaluate(() => {
          const el = document.getElementById("geek-input");
          if (el) el.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", repeat: true, bubbles: true, cancelable: true }));
        });
        await p.waitForTimeout(1600);
        const singleAndRepeatTurns = turnHits.slice(tSingle);

        // 3. After completion, deliberate re-submission of IDENTICAL text "/live ONE-INPUT-26" IS allowed!
        const tResubmit = turnHits.length;
        turnDelayMs = 80;
        await p.fill("#geek-input", "/live ONE-INPUT-26");
        await p.keyboard.press("Enter");
        await p.waitForTimeout(350);
        const resubmitTurns = turnHits.slice(tResubmit);

        // 4. Slow receipt + new draft SECOND-DRAFT-26 typed in flight stays preserved!
        const tNewDraft = turnHits.length;
        turnDelayMs = 900;
        await p.fill("#geek-input", "/live SLOW-ORIG-26");
        await p.keyboard.press("Enter");
        await p.waitForTimeout(150);
        await p.fill("#geek-input", "SECOND-DRAFT-26");
        await p.waitForTimeout(1050);
        const slowOrigTurns = turnHits.slice(tNewDraft);
        const valAfterSlowWithNewDraft = await p.locator("#geek-input").inputValue();

        // 5. In-flight switch A -> B -> B Geek input empty, zero leak into B!
        turnDelayMs = 800;
        await p.fill("#geek-input", "/live SWITCH-A-26");
        await p.keyboard.press("Enter");
        await p.waitForTimeout(120);
        await p.keyboard.press("Control+Shift+T");
        await p.locator("#studio-input").waitFor({ state: "visible", timeout: 5000 });
        await p.locator('.session-item[title*="(demo-1)"]').first().click({ position: { x: 20, y: 14 }, timeout: 6000 });
        await p.waitForFunction(() => window.SomaUI?.state?.activeSessionId === "demo-1" && !window.SomaUI?.state?.switchingSession, null, { timeout: 6000 });
        await p.keyboard.press("Control+Shift+T");
        await p.locator("#geek-input").waitFor({ state: "visible", timeout: 5000 });
        const bGeekValDuringSwitch = await p.locator("#geek-input").inputValue();
        await p.waitForTimeout(900);
        await p.keyboard.press("Control+Shift+T");
        await p.locator("#studio-input").waitFor({ state: "visible", timeout: 5000 });
        await p.locator('.session-item[title*="(default)"]').first().click({ position: { x: 20, y: 14 }, timeout: 6000 });
        await p.waitForFunction(() => window.SomaUI?.state?.activeSessionId === "default" && !window.SomaUI?.state?.switchingSession, null, { timeout: 6000 });
        await p.keyboard.press("Control+Shift+T");
        await p.locator("#geek-input").waitFor({ state: "visible", timeout: 5000 });

        // 6. 503 failure restores command; 504 & abort preserve / mark uncertain with 0 auto-replay.
        const t503 = turnHits.length;
        turnMode = "delay503";
        turnDelayMs = 250;
        await p.fill("#geek-input", "/live RETRY-503-26");
        await p.keyboard.press("Enter");
        await p.waitForTimeout(550);
        const valAfter503 = await p.locator("#geek-input").inputValue();
        const turns503 = turnHits.slice(t503);

        const t504 = turnHits.length;
        turnMode = "delay504";
        await p.fill("#geek-input", "/live UNCERT-504-26");
        await p.keyboard.press("Enter");
        await p.waitForTimeout(550);
        const valAfter504 = await p.locator("#geek-input").inputValue();
        const turns504 = turnHits.slice(t504);

        const tAbort = turnHits.length;
        turnMode = "delayAbort";
        await p.fill("#geek-input", "/live UNCERT-ABORT-26");
        await p.keyboard.press("Enter");
        await p.waitForTimeout(550);
        const valAfterAbort = await p.locator("#geek-input").inputValue();
        const turnsAbort = turnHits.slice(tAbort);

        const checks = [
          { name: "doubleEnterExactOneRequestAndEmptyAtt", ok: doubleTurns.length === 1 && doubleTurns[0].sid === "default" && doubleTurns[0].content.includes("ONE-INPUT-26") && doubleTurns[0].attachment_ids.length === 0 && afterDoubleVal === "" },
          { name: "singleAndRepeatEnterExactOneRequest", ok: singleAndRepeatTurns.length === 1 && singleAndRepeatTurns[0].content.includes("SINGLE-CTRL-26") },
          { name: "resubmitIdenticalTextAfterCompletionAllowed", ok: resubmitTurns.length === 1 && resubmitTurns[0].content.includes("ONE-INPUT-26") },
          { name: "inFlightNewDraftNotOverwritten", ok: slowOrigTurns.length === 1 && valAfterSlowWithNewDraft === "SECOND-DRAFT-26" },
          { name: "inFlightSwitchBRemainsEmpty", ok: bGeekValDuringSwitch === "" },
          { name: "fail503RestoresWithoutAutoReplay", ok: turns503.length === 1 && valAfter503 === "/live RETRY-503-26" },
          { name: "fail504AndAbortNoAutoReplay", ok: turns504.length === 1 && valAfter504 === "/live UNCERT-504-26" && turnsAbort.length === 1 && valAfterAbort === "/live UNCERT-ABORT-26" },
        ];
        const report = { mocked: true, checks, doubleTurns, afterDoubleVal, singleAndRepeatTurns, resubmitTurns, slowOrigTurns, valAfterSlowWithNewDraft, bGeekValDuringSwitch, valAfter503, turns503, valAfter504, turns504, valAfterAbort, turnsAbort, turnHits };
        fs.writeFileSync(path.join(outDir, "v27-p0-1-geek-double.json"), JSON.stringify(report, null, 2));
        const failedChecks = checks.filter((c) => !c.ok);
        assert(failedChecks.length === 0, `V27-P0-1 sub-scenario(s) failed: ${failedChecks.map((c) => c.name).join(", ")}`);
        return { scenariosPassed: checks.length, total: checks.length };
      } finally {
        await ctx.close();
      }
    });

    // -------------------------------------------------------------------------
    // V2.7 P0-2 (Item B): Queued /live preserves queueItemId across gateway auth
    // -------------------------------------------------------------------------
    await runCheck(results, "V27-P0-2-QUEUED-SLASH-LIVE-IDENTITY", async () => {
      const PNG_DRAFT = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAFAAAABQCAIAAAABc2X6AAAAk0lEQVR4nOXOMQEAMAyAMIZ/z52L9iAK8oYWiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYiZEYrwPbPt2/AZ+/FzLwAAAAAElFTkSuQmCC", "base64");
      const DRAFT_B64 = PNG_DRAFT.toString("base64");
      const ctx = await browser.newContext({ viewport: { width: 1440, height: 920 } });
      let configured = true;
      let hasAuth = false;
      let failActivateOnce = false;
      const turnHits = [];
      const receipts = [];
      try {
        const p = await ctx.newPage();
        lastActivePage = p;
        const m = createMockController();
        m.sessions = [
          { session_id: "default", title: "会话 A（default）", model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio", workspace_root: "D:/Demo/Synoe", updated_at_ms: Date.now(), record_count: 2 },
          { session_id: "demo-1", title: "会话 B（demo-1）", model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio", workspace_root: "D:/Demo/Synoe", updated_at_ms: Date.now() - 1000, record_count: 2 },
        ];
        await installInterceptors(p, m);
        await p.route("**/v1/gateway", (r) => r.request().method() === "GET" ? jsonResponse(r, { configured, has_auth: hasAuth, provider_id: "custom", endpoint_url: "https://example.invalid/v1", default_model: "demo" }) : r.fallback());
        await p.route("**/desktop/gateway/activate", (r) => {
          if (failActivateOnce) {
            failActivateOnce = false;
            return jsonResponse(r, { error: "sim activate 500" }, 500);
          }
          configured = true;
          hasAuth = true;
          return jsonResponse(r, { ok: true, saved_providers: ["custom"] });
        });
        await p.route("**/v1/attachments", (r) => r.request().method() === "POST" ? jsonResponse(r, { id: "draft.png", filename: "draft.png", media_type: "image/png", data_url: `data:image/png;base64,${DRAFT_B64}` }) : r.fallback());
        await p.route("**/v1/attachments/*", (r) => jsonResponse(r, { ok: true }));
        await p.route("**/v1/sessions/*/turns", (r) => {
          const b = r.request().postDataJSON() || {};
          const sid = decodeURIComponent((new URL(r.request().url()).pathname.match(/\/v1\/sessions\/([^/]+)\/turns$/) || [])[1] || "");
          turnHits.push({ sid, content: b.content || "", attachment_ids: b.attachment_ids || [], dry_run: Boolean(b.dry_run) });
          return jsonResponse(r, { ok: true });
        });
        await p.goto(`${baseUrl}/`, { waitUntil: "domcontentloaded" });
        await waitPageReady(p);
        await p.evaluate(() => window.SomaUI?.upsertProvider?.({ name: "示例服务商", provider_id: "custom", endpoint_url: "https://example.invalid/v1", default_model: "demo", storage_mode: "vault" }));
        await delay(150);

        const readQueue = () => p.evaluate(() => (window.SomaUI?.state?.queuedMessages?.get?.("default") || []).map((q) => ({
          id: q.id,
          rawText: q.rawText,
          failed: Boolean(q.failed),
          waitingConfig: Boolean(q.waitingConfig),
          configCancelled: Boolean(q.configCancelled),
        })));

        // 1. Core repro (queueSlash.part): missing_auth + enqueue "/live QUEUED-26" + private text/img/TXT -> turn_completed -> dialog has source==="queue" & queueItemId -> save -> exact 1 turn, private draft intact!
        await p.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "prompt_planned" }));
        await p.fill("#studio-input", "/live QUEUED-26");
        await p.press("#studio-input", "Enter");
        await p.waitForFunction(() => (window.SomaUI?.state?.queuedMessages?.get?.("default") || []).length === 1, null, { timeout: 5000 });
        const enqId = (await readQueue())[0].id;
        await p.fill("#studio-input", "PRIVATE-DO-NOT-SEND");
        await p.setInputFiles("#composer-attachment-input", { name: "draft.png", mimeType: "image/png", buffer: PNG_DRAFT });
        await p.waitForFunction(() => (window.SomaUI?.state?.stagedAttachments || []).some((a) => a.id === "draft.png"), null, { timeout: 5000 });
        await p.evaluate(() => {
          const dt = new DataTransfer();
          dt.items.add(new File(["PRIV-TXT-27"], "priv.txt", { type: "text/plain" }));
          document.querySelector(".center-stage").dispatchEvent(new DragEvent("drop", { dataTransfer: dt, bubbles: true, cancelable: true }));
        });
        await delay(150);
        await p.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "turn_completed", output_text: "prev done" }));
        await selectFirstGatewayProvider(p, { receipts, label: "queue-slash-auth" });
        const pendingMeta = await p.evaluate(() => {
          const pf = window.SomaUI?.state?.pendingFirstMessage;
          return pf ? { source: pf.source || "", queueItemId: pf.queueItemId || null } : null;
        });
        await clickStable(p.locator("#btn-gw-save"));
        await p.waitForSelector("#gateway-dialog", { state: "hidden", timeout: 5000 }).catch(() => {});
        await delay(500);
        // Duplicate turn_completed must NOT re-fire!
        await p.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "turn_completed", output_text: "dup" }));
        await delay(250);
        const coreTurns = turnHits.slice();
        const coreQueueAfter = await readQueue();
        const coreDraftAfter = await p.evaluate(() => ({
          val: document.getElementById("studio-input")?.value || "",
          imgIds: (window.SomaUI?.state?.stagedAttachments || []).map((a) => a.id),
          txtNames: (window.SomaUI?.state?.stagedTextAttachments || []).map((a) => a.name || a.filename || ""),
        }));
        await p.screenshot({ path: path.join(outDir, "v27-p0-2-queued-slash.png") });

        // 2. Two queued items: target "/live Q-TARGET-27" + "Q-SECOND-27" -> first-time unconfigured -> 500 retry 200 -> consumes ONLY target, leaves Q-SECOND-27!
        await p.evaluate(() => {
          window.SomaUI?.clearStagedAttachments?.("default");
          window.SomaUI?.clearStagedTextAttachments?.("default");
          document.getElementById("studio-input").value = "";
        });
        configured = false;
        hasAuth = false;
        failActivateOnce = true;
        await p.evaluate(() => window.SomaUI?.refreshGatewayStatus?.());
        await delay(100);
        const t2 = turnHits.length;
        await p.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "prompt_planned" }));
        await p.fill("#studio-input", "/live Q-TARGET-27");
        await p.press("#studio-input", "Enter");
        await delay(100);
        await p.fill("#studio-input", "Q-SECOND-27");
        await p.press("#studio-input", "Enter");
        await delay(120);
        await p.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "turn_completed", output_text: "end" }));
        await selectFirstGatewayProvider(p, { receipts, label: "queue-slash-retry500" });
        await clickStable(p.locator("#btn-gw-save"));
        await delay(250);
        const stayedOpen500 = await p.evaluate(() => Boolean(document.getElementById("gateway-dialog")?.open));
        await clickStable(p.locator("#btn-gw-save"));
        await p.waitForSelector("#gateway-dialog", { state: "hidden", timeout: 5000 }).catch(() => {});
        await delay(450);
        const twoItemTurns = turnHits.slice(t2);
        const twoItemQueueAfter = await readQueue();
        while (await clickIfVisible(p.locator(".queue-action-btn").filter({ hasText: "删除" }).first())) await delay(80);

        // 3. Esc cancel keeps single copy, duplicate turn_completed does NOT reopen, manual continue works once!
        configured = false;
        hasAuth = false;
        await p.evaluate(() => window.SomaUI?.refreshGatewayStatus?.());
        await delay(100);
        const tEsc = turnHits.length;
        await p.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "prompt_planned" }));
        await p.fill("#studio-input", "/live Q-ESC-27");
        await p.press("#studio-input", "Enter");
        await delay(100);
        await p.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "turn_completed", output_text: "end" }));
        await p.waitForSelector("#gateway-dialog[open]", { timeout: 5000 });
        await p.keyboard.press("Escape");
        await delay(200);
        await p.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "turn_completed", output_text: "dup" }));
        await delay(250);
        const reopenedAfterEsc = await p.evaluate(() => Boolean(document.getElementById("gateway-dialog")?.open));
        configured = true;
        hasAuth = true;
        await p.evaluate(() => window.SomaUI?.refreshGatewayStatus?.());
        await delay(100);
        await clickIfVisible(p.locator(".queue-action-btn.is-steer").first());
        await delay(350);
        const escManualTurns = turnHits.slice(tEsc);

        // 4. Switch session while dialog open -> 0 auto sends; delete queued item while open -> 0 auto sends.
        configured = false;
        hasAuth = false;
        await p.evaluate(() => window.SomaUI?.refreshGatewayStatus?.());
        await delay(100);
        const tSw = turnHits.length;
        await p.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "prompt_planned" }));
        await p.fill("#studio-input", "/live Q-SWITCH-27");
        await p.press("#studio-input", "Enter");
        await delay(100);
        await p.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "turn_completed", output_text: "end" }));
        await p.waitForSelector("#gateway-dialog[open]", { timeout: 5000 });
        await p.evaluate(() => window.SomaUI?.selectSession?.("demo-1"));
        await p.waitForFunction(() => window.SomaUI?.state?.activeSessionId === "demo-1", null, { timeout: 5000 });
        await selectFirstGatewayProvider(p, { receipts, label: "queue-slash-switch" });
        await clickStable(p.locator("#btn-gw-save"));
        await p.waitForSelector("#gateway-dialog", { state: "hidden", timeout: 5000 }).catch(() => {});
        await delay(300);
        const switchTurns = turnHits.slice(tSw);

        await p.evaluate(() => window.SomaUI?.selectSession?.("default"));
        await p.waitForFunction(() => window.SomaUI?.state?.activeSessionId === "default", null, { timeout: 5000 });
        while (await clickIfVisible(p.locator(".queue-action-btn").filter({ hasText: "删除" }).first())) await delay(80);
        configured = false;
        hasAuth = false;
        await p.evaluate(() => window.SomaUI?.refreshGatewayStatus?.());
        await delay(100);
        const tDel = turnHits.length;
        await p.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "prompt_planned" }));
        await p.fill("#studio-input", "/live Q-DEL-27");
        await p.press("#studio-input", "Enter");
        await delay(100);
        await p.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "turn_completed", output_text: "end" }));
        await p.waitForSelector("#gateway-dialog[open]", { timeout: 5000 });
        await p.evaluate(() => {
          const q = window.SomaUI?.state?.queuedMessages?.get?.("default") || [];
          if (q[0]) window.SomaUI?.removeQueuedMessage?.("default", q[0].id);
        });
        await selectFirstGatewayProvider(p, { receipts, label: "queue-slash-deleted" });
        await clickStable(p.locator("#btn-gw-save"));
        await p.waitForSelector("#gateway-dialog", { state: "hidden", timeout: 5000 }).catch(() => {});
        await delay(300);
        const deleteTurns = turnHits.slice(tDel);

        // 5. Already configured with auth -> drains cleanly once!
        configured = true;
        hasAuth = true;
        await p.evaluate(() => window.SomaUI?.refreshGatewayStatus?.());
        await delay(100);
        const tAuth = turnHits.length;
        await p.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "prompt_planned" }));
        await p.fill("#studio-input", "/live Q-ALREADY-AUTH");
        await p.press("#studio-input", "Enter");
        await delay(100);
        await p.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "turn_completed", output_text: "end" }));
        await delay(450);
        const alreadyAuthTurns = turnHits.slice(tAuth);

        // 6. Isolated offline dry-run context for queued /live.
        const dryCtx = await browser.newContext({ viewport: { width: 1440, height: 920 } });
        let dryTurns = [];
        try {
          const dp = await dryCtx.newPage();
          const dm = createMockController();
          await installInterceptors(dp, dm);
          await dp.route("**/v1/gateway", (r) => r.request().method() === "GET" ? jsonResponse(r, { configured: false, has_auth: false, provider_id: "custom", endpoint_url: "https://example.invalid/v1", default_model: "demo" }) : r.fallback());
          await dp.route("**/v1/sessions/*/turns", (r) => {
            const b = r.request().postDataJSON() || {};
            dryTurns.push({ content: b.content || "", dry_run: Boolean(b.dry_run), attachment_ids: b.attachment_ids || [] });
            return jsonResponse(r, { ok: true });
          });
          await dp.goto(`${baseUrl}/`, { waitUntil: "domcontentloaded" });
          await waitPageReady(dp);
          await dp.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "prompt_planned" }));
          await dp.fill("#studio-input", "/live Q-DRYRUN-27");
          await dp.press("#studio-input", "Enter");
          await delay(120);
          await dp.evaluate(() => window.SomaUI.handleBridgeEvent({ session_id: "default", type: "turn_completed", output_text: "end" }));
          await dp.waitForSelector("#gateway-dialog[open]", { timeout: 5000 });
          await clickIfVisible(dp.locator("#btn-gw-continue-dryrun"));
          await delay(400);
        } finally {
          await dryCtx.close();
        }

        const checks = [
          { name: "pendingIntentCarriesQueueItemId", ok: pendingMeta?.source === "queue" && pendingMeta?.queueItemId === enqId },
          { name: "queuedSlashSentOnceAndPrivateDraftIntact", ok: coreTurns.length === 1 && coreTurns[0].content.includes("QUEUED-26") && coreTurns[0].attachment_ids.length === 0 && coreQueueAfter.length === 0 && coreDraftAfter.val === "PRIVATE-DO-NOT-SEND" && coreDraftAfter.imgIds.join(",") === "draft.png" && coreDraftAfter.txtNames.includes("priv.txt") },
          { name: "twoItems500RetryConsumesOnlyTarget", ok: stayedOpen500 && twoItemTurns.length === 1 && twoItemTurns[0].content.includes("Q-TARGET-27") && twoItemQueueAfter.length === 1 && twoItemQueueAfter[0].rawText === "Q-SECOND-27" },
          { name: "escCancelNoReopenAndManualContinueWorks", ok: !reopenedAfterEsc && escManualTurns.length === 1 && escManualTurns[0].content.includes("Q-ESC-27") },
          { name: "switchOrDeleteWhileOpenZeroAutoTurns", ok: switchTurns.length === 0 && deleteTurns.length === 0 },
          { name: "alreadyAuthAndDryRunSingleSend", ok: alreadyAuthTurns.length === 1 && alreadyAuthTurns[0].content.includes("Q-ALREADY-AUTH") && dryTurns.length === 1 && dryTurns[0].dry_run === true && dryTurns[0].attachment_ids.length === 0 },
        ];
        const report = { mocked: true, checks, receipts, pendingMeta, enqId, coreTurns, coreQueueAfter, coreDraftAfter, stayedOpen500, twoItemTurns, twoItemQueueAfter, reopenedAfterEsc, escManualTurns, switchTurns, deleteTurns, alreadyAuthTurns, dryTurns, turnHits };
        fs.writeFileSync(path.join(outDir, "v27-p0-2-queued-slash.json"), JSON.stringify(report, null, 2));
        const failedChecks = checks.filter((c) => !c.ok);
        assert(failedChecks.length === 0, `V27-P0-2 sub-scenario(s) failed: ${failedChecks.map((c) => c.name).join(", ")}`);
        return { scenariosPassed: checks.length, total: checks.length };
      } finally {
        await ctx.close();
      }
    });

    // -------------------------------------------------------------------------
    // V2.7 P0-3 (Item C): Failure/cancel retention & non-Git review empty state
    // -------------------------------------------------------------------------
    await runCheck(results, "V27-P0-3-FAILURE-CANCEL-AND-NONGIT-REVIEW", async () => {
      const ctx = await browser.newContext({ viewport: { width: 1440, height: 920 } });
      let configured = true;
      let hasAuth = false;
      const turnHits = [];
      let nonGitProc = null;
      const nonGitCwd = fs.mkdtempSync(path.join(os.tmpdir(), "soma-v27-nongit-cwd-"));
      const nonGitData = fs.mkdtempSync(path.join(os.tmpdir(), "soma-v27-nongit-data-"));
      let nonGitCtx = null;
      try {
        const p = await ctx.newPage();
        lastActivePage = p;
        const m = createMockController();
        m.sessions = [
          { session_id: "default", title: "会话 A（default）", model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio", workspace_root: "D:/Demo/Synoe", updated_at_ms: Date.now(), record_count: 2 },
          { session_id: "demo-1", title: "会话 B（demo-1）", model_id: "axon-default", provider_id: "axon-local", permission_mode: "safe_auto", view_mode: "studio", workspace_root: "D:/Demo/Synoe", updated_at_ms: Date.now() - 1000, record_count: 2 },
        ];
        await installInterceptors(p, m);
        await p.route("**/v1/gateway", (r) => r.request().method() === "GET" ? jsonResponse(r, { configured, has_auth: hasAuth, provider_id: "custom", endpoint_url: "https://example.invalid/v1", default_model: "demo" }) : r.fallback());
        await p.route("**/v1/sessions/*/turns", async (r) => {
          const b = r.request().postDataJSON() || {};
          turnHits.push({ content: b.content || "", attachment_ids: b.attachment_ids || [] });
          await delay(300);
          return jsonResponse(r, { error: "offline-test" }, 503);
        });
        await p.goto(`${baseUrl}/`, { waitUntil: "domcontentloaded" });
        await waitPageReady(p);
        await p.evaluate(() => window.SomaUI?.upsertProvider?.({ name: "示例服务商", provider_id: "custom", endpoint_url: "https://example.invalid/v1", default_model: "demo", storage_mode: "vault" }));

        const sel = async (sid) => {
          await p.locator(`.session-item[title*="(${sid})"]`).first().click({ position: { x: 20, y: 14 }, timeout: 6000 });
          await p.waitForFunction((target) => window.SomaUI?.state?.activeSessionId === target && !window.SomaUI?.state?.switchingSession, sid, { timeout: 6000 });
          await delay(140);
        };

        // 1. studioEsc.part (configured=true, has_auth=false): Esc keeps "/live STUDIO-CANCEL-26" across A->B->A!
        await p.fill("#studio-input", "/live STUDIO-CANCEL-26");
        await p.press("#studio-input", "Enter");
        await p.waitForSelector("#gateway-dialog[open]", { timeout: 5000 });
        await p.keyboard.press("Escape");
        await p.waitForSelector("#gateway-dialog", { state: "hidden", timeout: 5000 }).catch(() => {});
        await delay(200);
        const studioEscImmediate = await p.locator("#studio-input").inputValue();
        await sel("demo-1");
        await sel("default");
        const studioEscAfterSwitch = await p.locator("#studio-input").inputValue();

        // 2. studioNewEsc.part (configured=false, has_auth=false): Esc keeps "/live STUDIO-NEW-ESC" across A->B->A!
        configured = false;
        hasAuth = false;
        await p.evaluate(() => window.SomaUI?.refreshGatewayStatus?.());
        await delay(100);
        await p.fill("#studio-input", "/live STUDIO-NEW-ESC");
        await p.press("#studio-input", "Enter");
        await p.waitForSelector("#gateway-dialog[open]", { timeout: 5000 });
        await p.keyboard.press("Escape");
        await p.waitForSelector("#gateway-dialog", { state: "hidden", timeout: 5000 }).catch(() => {});
        await delay(200);
        const studioNewEscImmediate = await p.locator("#studio-input").inputValue();
        await sel("demo-1");
        await sel("default");
        const studioNewEscAfterSwitch = await p.locator("#studio-input").inputValue();

        // 3. geekSingle503.part & geekFailLive.part
        configured = true;
        hasAuth = true;
        await p.evaluate(() => window.SomaUI?.refreshGatewayStatus?.());
        await delay(100);
        await p.keyboard.press("Control+Shift+T");
        await p.locator("#geek-input").waitFor({ state: "visible", timeout: 5000 });
        await p.fill("#geek-input", "/live ONE-INPUT-26");
        await p.keyboard.press("Enter");
        await delay(650);
        const geekSingle503Val = await p.locator("#geek-input").inputValue();

        await p.fill("#geek-input", "/live FAIL-LIVE-26");
        await p.keyboard.press("Enter");
        await delay(80);
        await p.fill("#geek-input", "SECOND-DRAFT-26");
        await delay(600);
        const geekFailLiveVal = await p.locator("#geek-input").inputValue();
        await p.keyboard.press("Control+Shift+T");
        await p.locator("#studio-input").waitFor({ state: "visible", timeout: 5000 });
        const failBtnsCount = await p.locator('[data-action="restore-failed-submission"]').count();

        // 4. Real non-Git soma-desktop instance -> Review Workbench gets HTTP 200 { is_git: false }, 0 500s, 0 console.error!
        const nonGitServer = await startDesktopServer(binPath, nonGitData, nonGitCwd);
        nonGitProc = nonGitServer.proc;
        nonGitCtx = await browser.newContext({ viewport: { width: 1440, height: 920 } });
        const np = await nonGitCtx.newPage();
        lastActivePage = np;
        const diffResponses = [];
        const consoleErrors = [];
        np.on("console", (msg) => { if (msg.type() === "error") consoleErrors.push(msg.text()); });
        np.on("response", async (res) => {
          if (new URL(res.url()).pathname === "/v1/workspace/diff") {
            let body = null;
            try { body = await res.json(); } catch {}
            diffResponses.push({ status: res.status(), body });
          }
        });
        await np.goto(`${nonGitServer.baseUrl}/`, { waitUntil: "domcontentloaded" });
        await np.locator("#studio-input").waitFor({ state: "visible", timeout: 10000 });
        await np.waitForFunction(() => Boolean(window.SomaUI?.state?.activeSessionId && !window.SomaUI?.state?.switchingSession && window.SomaUI?.state?.sse), null, { timeout: 10000 });
        const openedReview = (await clickIfVisible(np.locator("#nav-review"))) || (await clickIfVisible(np.locator("#btn-topbar-review"))) || (await clickIfVisible(np.locator("#btn-open-review-workbench")));
        await np.waitForSelector("#review-workbench-dialog[open]", { timeout: 5000 }).catch(() => {});
        for (let attempt = 0; attempt < 30; attempt += 1) {
          if (diffResponses.length >= 1) break;
          await delay(100);
        }
        await delay(200);
        const reviewUi = await np.evaluate(() => ({
          commitDisabled: Boolean(document.getElementById("btn-rw-open-commit")?.disabled),
          prDisabled: Boolean(document.getElementById("btn-rw-open-pr-draft")?.disabled),
          meta: document.getElementById("rw-meta-summary")?.textContent?.trim() || "",
          bodySnippet: document.body.innerText.slice(0, 1200),
        }));
        await np.screenshot({ path: path.join(outDir, "v27-p0-3-nongit-review.png") });

        const nonGitOk =
          openedReview &&
          diffResponses.length >= 1 &&
          diffResponses.every((d) => d.status === 200) &&
          diffResponses.some((d) => d.body && d.body.is_git === false) &&
          consoleErrors.length === 0 &&
          reviewUi.commitDisabled &&
          reviewUi.prDisabled;

        const checks = [
          { name: "studioEscKeepsInputAcrossSwitch", ok: studioEscImmediate === "/live STUDIO-CANCEL-26" && studioEscAfterSwitch === "/live STUDIO-CANCEL-26" },
          { name: "studioNewEscKeepsInputAcrossSwitch", ok: studioNewEscImmediate === "/live STUDIO-NEW-ESC" && studioNewEscAfterSwitch === "/live STUDIO-NEW-ESC" },
          { name: "geekSingle503RestoresCommand", ok: geekSingle503Val === "/live ONE-INPUT-26" },
          { name: "geekFailLiveProtectsNewDraftWithLoadButton", ok: geekFailLiveVal === "SECOND-DRAFT-26" && failBtnsCount >= 1 },
          { name: "nonGitReviewReturns200EmptyState", ok: nonGitOk },
        ];
        const report = { mocked: true, nonGitRealServer: true, checks, studioEscImmediate, studioEscAfterSwitch, studioNewEscImmediate, studioNewEscAfterSwitch, geekSingle503Val, geekFailLiveVal, failBtnsCount, diffResponses, consoleErrors, reviewUi, turnHits };
        fs.writeFileSync(path.join(outDir, "v27-p0-3-recovery-nongit.json"), JSON.stringify(report, null, 2));
        const failedChecks = checks.filter((c) => !c.ok);
        assert(failedChecks.length === 0, `V27-P0-3 sub-scenario(s) failed: ${failedChecks.map((c) => c.name).join(", ")}`);
        return { scenariosPassed: checks.length, total: checks.length };
      } finally {
        if (nonGitCtx) await nonGitCtx.close().catch(() => {});
        if (nonGitProc && nonGitProc.exitCode === null) await stopDesktopServerCleanly(nonGitProc).catch(() => {});
        await delay(150);
        try { fs.rmSync(nonGitCwd, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 }); } catch {}
        try { fs.rmSync(nonGitData, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 }); } catch {}
        await ctx.close();
      }
    });

    // -------------------------------------------------------------------------
    // V2.7b P0-4: Soma client brand consistency & Synoe console positioning
    // -------------------------------------------------------------------------
    await runCheck(results, "V27-P0-4-SOMA-BRAND-CONSISTENCY", async () => {
      const ctx = await browser.newContext({ viewport: { width: 1440, height: 920 } });
      try {
        const p = await ctx.newPage();
        lastActivePage = p;
        const m = createMockController();
        m.recordsBySession.set("default", []);
        await installInterceptors(p, m);
        await p.route("**/v1/gateway", (r) => r.request().method() === "GET" ? jsonResponse(r, { configured: false, has_auth: false, provider_id: "custom", endpoint_url: "https://example.invalid/v1", default_model: "demo" }) : r.fallback());
        await p.route("**/v1/sessions/*/turns", (r) => jsonResponse(r, {
          ok: true,
          dry_run: true,
          turn_index: 1,
          compacted: false,
          plan: { prefix_sha256: "deadbeef0123456789" },
          simulated_receipt: true,
        }));

        await p.goto(`${baseUrl}/`, { waitUntil: "domcontentloaded" });
        await waitPageReady(p);

        const domBrand = await p.evaluate(() => ({
          title: document.title,
          brandNames: Array.from(document.querySelectorAll(".brand-name")).map((el) => (el.textContent || "").trim()),
          studioPlaceholder: document.getElementById("studio-input")?.getAttribute("placeholder") || "",
          memPlaceholder: document.getElementById("mem-content")?.getAttribute("placeholder") || "",
          synoeConsoleText: (document.getElementById("btn-synoe-phase1-toggle")?.textContent || "").trim().replace(/\s+/g, " "),
        }));

        const manifestRes = await fetch(`${baseUrl}/manifest.webmanifest`);
        const manifestStatus = manifestRes.status;
        const manifestJson = manifestStatus === 200 ? await manifestRes.json() : null;

        const faviconRes = await fetch(`${baseUrl}/favicon.svg`);
        const faviconStatus = faviconRes.status;
        const faviconText = faviconStatus === 200 ? await faviconRes.text() : "";

        // Trigger offline dry-run planning preview card to verify "Soma · 规划预览".
        await p.fill("#studio-input", "品牌预览测试");
        await p.press("#studio-input", "Enter");
        if (await p.waitForSelector("#gateway-dialog[open]", { timeout: 3000 }).then(() => true).catch(() => false)) {
          await clickIfVisible(p.locator("#btn-gw-continue-dryrun"));
        }
        await delay(500);
        const previewCardCheck = await p.evaluate(() => {
          const text = document.getElementById("event-stream")?.innerText || document.body.innerText || "";
          return {
            hasSomaPreview: text.includes("Soma · 规划预览"),
            hasSynoePreview: text.includes("Synoe · 规划预览"),
          };
        });
        await p.screenshot({ path: path.join(outDir, "v27-p0-4-soma-brand.png") });

        const checks = [
          { name: "documentTitleIsSoma", ok: domBrand.title === "Soma" },
          { name: "allBrandNamesAreSoma", ok: domBrand.brandNames.length >= 2 && domBrand.brandNames.every((n) => n === "Soma") },
          { name: "placeholdersAreSoma", ok: domBrand.studioPlaceholder === "问问 Soma" && domBrand.memPlaceholder === "希望 Soma 记住的内容" },
          { name: "synoeConsoleLabelExact", ok: domBrand.synoeConsoleText === "Synoe 控台" },
          { name: "manifestNameIsSoma", ok: manifestStatus === 200 && manifestJson?.name === "Soma" && manifestJson?.short_name === "Soma" },
          { name: "faviconAriaLabelIsSoma", ok: faviconStatus === 200 && faviconText.includes('aria-label="Soma"') },
          { name: "dryRunCardTitleIsSoma", ok: previewCardCheck.hasSomaPreview && !previewCardCheck.hasSynoePreview },
        ];
        const report = { mocked: true, checks, domBrand, manifestStatus, manifestJson, faviconStatus, previewCardCheck };
        fs.writeFileSync(path.join(outDir, "v27-p0-4-soma-brand.json"), JSON.stringify(report, null, 2));
        const failedChecks = checks.filter((c) => !c.ok);
        assert(failedChecks.length === 0, `V27-P0-4 sub-scenario(s) failed: ${failedChecks.map((c) => c.name).join(", ")}`);
        return { scenariosPassed: checks.length, total: checks.length };
      } finally {
        await ctx.close();
      }
    });

    // -------------------------------------------------------------------------
    // V2.7-r3: Late gateway save MUST protect #gw-api-key draft (zero plaintext logs)
    // -------------------------------------------------------------------------
    await runCheck(results, "V27-R3-LATE-SAVE-APIKEY-DRAFT-GUARD", async () => {
      // Never capture screenshots in this security-sensitive test (even on failure).
      lastActivePage = null;
      const TINY_PNG = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=", "base64");
      const TINY_B64 = TINY_PNG.toString("base64");
      // Harmless 9-char dummy string kept strictly in memory; NEVER logged or written to JSON/errors.
      const dummyDraft = ["t", "9", "q", "4", "m", "7", "k", "2", "x"].join("");
      const readKeyMeta = async (page) =>
        page.evaluate((exp) => {
          const el = document.getElementById("gw-api-key");
          const val = el ? el.value : "";
          return {
            length: val.length,
            matchesExpected: val === exp,
            masked: Boolean(el && el.classList.contains("is-secret-masked")),
            dialogOpen: Boolean(document.getElementById("gateway-dialog")?.open),
            saveDisabled: Boolean(document.getElementById("btn-gw-save")?.disabled),
          };
        }, dummyDraft);

      const runCrossWindowCase = async (name, s6Status, clickProviderInS7) => {
        const ctx = await browser.newContext({ viewport: { width: 1440, height: 920 } });
        let enabled = false;
        let hasAuth = false;
        let reqTag = "s6";
        let s6Done = false;
        let s6Promise = null;
        let releaseS6 = null;
        const s6Gate = new Promise((res) => { releaseS6 = res; });
        let gwGetCount = 0;
        const turnHits = [];
        const actTimeline = [];
        const t0 = Date.now();
        try {
          const p = await ctx.newPage();
          const m = createMockController();
          await installInterceptors(p, m);
          await p.route("**/v1/gateway", (r) => {
            if (r.request().method() !== "GET") return r.fallback();
            gwGetCount += 1;
            return jsonResponse(r, { configured: enabled, has_auth: hasAuth, provider_id: "custom", endpoint_url: "https://example.invalid/v1", default_model: "demo" });
          });
          await p.route("**/v1/attachments", (r) => r.request().method() === "POST" ? jsonResponse(r, { id: "from-auth", filename: "auth.png", media_type: "image/png", data_url: `data:image/png;base64,${TINY_B64}` }) : r.fallback());
          await p.route("**/v1/attachments/*", (r) => jsonResponse(r, { ok: true }));
          await p.route("**/desktop/gateway/activate", async (r) => {
            const tag = reqTag;
            actTimeline.push({ at: Date.now() - t0, tag, event: "start" });
            const finish = async () => {
              if (tag === "s6") {
                // Hold s6 deterministically behind explicit gate until s7 overlap is confirmed (15s safety fallback).
                await Promise.race([s6Gate, delay(15000)]);
                s6Done = true;
                actTimeline.push({ at: Date.now() - t0, tag, event: "end", status: s6Status });
                return jsonResponse(r, s6Status === 500 ? { error: "late-500" } : { ok: true, saved_providers: ["custom"] }, s6Status);
              }
              enabled = true;
              hasAuth = true;
              actTimeline.push({ at: Date.now() - t0, tag, event: "end", status: 200 });
              return jsonResponse(r, { ok: true, saved_providers: ["custom"] });
            };
            const pr = finish();
            if (tag === "s6") s6Promise = pr;
            return pr;
          });
          await p.route("**/v1/sessions/*/turns", (r) => {
            const b = r.request().postDataJSON() || {};
            const sid = decodeURIComponent((new URL(r.request().url()).pathname.match(/\/v1\/sessions\/([^/]+)\/turns$/) || [])[1] || "");
            turnHits.push({ at: Date.now() - t0, sid, content: b.content || "", attachment_ids: b.attachment_ids || [] });
            return jsonResponse(r, { ok: true });
          });

          await p.goto(`${baseUrl}/`, { waitUntil: "domcontentloaded" });
          await waitPageReady(p);
          await p.evaluate(() => window.SomaUI?.upsertProvider?.({ name: "示例服务商", provider_id: "custom", endpoint_url: "https://example.invalid/v1", default_model: "demo", storage_mode: "vault" }));
          await delay(120);

          // Start s6 save (2200ms delayed) and close dialog while in flight.
          reqTag = "s6";
          await p.fill("#studio-input", "s6待配置消息");
          await p.press("#studio-input", "Enter");
          await selectFirstGatewayProvider(p);
          await clickStable(p.locator("#btn-gw-save"));
          await delay(80);
          await p.locator("#btn-close-gateway-dialog").click();
          await waitGatewaySettled(p, 2000);

          // Immediately open s7 (missing_auth + from-auth) while s6 is STILL in flight.
          enabled = true;
          hasAuth = false;
          reqTag = "s7";
          await p.evaluate(() => window.SomaUI?.refreshGatewayStatus?.());
          await p.waitForFunction(() => window.SomaUI?.state?.gateway?.configured === true && window.SomaUI?.state?.gateway?.has_auth === false, null, { timeout: 5000 });
          await p.setInputFiles("#composer-attachment-input", { name: "auth.png", mimeType: "image/png", buffer: TINY_PNG });
          await p.waitForFunction(() => (window.SomaUI?.state?.stagedAttachments || []).some((a) => a.id === "from-auth"), null, { timeout: 5000 });
          const turnsBeforeS7 = turnHits.length;
          await p.fill("#studio-input", "缺授权补齐发送");
          await p.press("#studio-input", "Enter");
          await p.waitForSelector("#gateway-dialog[open]", { timeout: 5000 });
          if (clickProviderInS7) {
            await selectFirstGatewayProvider(p);
          }
          const s7SnapAtOpen = await readGatewaySnapshot(p);
          await p.locator("#gw-api-key").click();
          await p.locator("#gw-api-key").pressSequentially(dummyDraft, { delay: 10 });
          const overlapMeta = await readKeyMeta(p);
          const s6DoneAtOverlap = s6Done;
          if (s6DoneAtOverlap) {
            if (releaseS6) releaseS6();
            return { name, ok: false, failureKind: "untested_no_overlap", s6DoneAtOverlap, overlapMeta, actTimeline };
          }

          // Release gated s6 response and deterministically wait for trailing refreshGatewayStatus / handler settle.
          const gwGetBeforeRelease = gwGetCount;
          if (releaseS6) releaseS6();
          if (s6Promise) await s6Promise.catch(() => {});
          if (s6Status === 200) {
            await waitForObserved(p, {
              label: `${name}-s6-trailing-gw-get`,
              timeoutMs: 6000,
              observeWindowMs: 250,
              skipScreenshot: true,
              predicate: () => gwGetCount > gwGetBeforeRelease,
            });
          } else {
            await delay(300);
          }
          const afterLateMeta = await readKeyMeta(p);
          const s7SnapAfterLate = await readGatewaySnapshot(p);
          const prematureTurns = turnHits.slice(turnsBeforeS7).length;

          // If caller also saves s7 (when provider selected), assert exact 1 turn with ["from-auth"].
          let s7SaveOk = true;
          let s7Turns = [];
          if (clickProviderInS7 && afterLateMeta.dialogOpen) {
            await clickStable(p.locator("#btn-gw-save"));
            const obs = await waitForObserved(p, {
              label: `${name}-s7-save`,
              timeoutMs: 6000,
              observeWindowMs: 400,
              skipScreenshot: true,
              predicate: async () => {
                if (turnHits.slice(turnsBeforeS7).length < 1) return false;
                return p.evaluate(() => !Boolean(document.getElementById("gateway-dialog")?.open) && !window.SomaUI?.state?.turnRunning);
              },
            });
            s7Turns = turnHits.slice(turnsBeforeS7);
            s7SaveOk = obs.ok && s7Turns.length === 1 && s7Turns[0].sid === "default" && s7Turns[0].content.includes("缺授权补齐发送") && s7Turns[0].attachment_ids.includes("from-auth");
          }

          const draftOk =
            overlapMeta.length === 9 &&
            overlapMeta.matchesExpected === true &&
            afterLateMeta.length === 9 &&
            afterLateMeta.matchesExpected === true &&
            afterLateMeta.dialogOpen === true &&
            s7SnapAfterLate.pendingFirstMessage?.opSeq === s7SnapAtOpen.pendingFirstMessage?.opSeq &&
            prematureTurns === 0 &&
            s7SaveOk;
          return {
            name,
            ok: draftOk,
            failureKind: draftOk ? null : "draft_or_dialog_lost",
            s6DoneAtOverlap,
            overlapMeta,
            afterLateMeta,
            prematureTurns,
            s7OpSeqSame: s7SnapAfterLate.pendingFirstMessage?.opSeq === s7SnapAtOpen.pendingFirstMessage?.opSeq,
            s7TurnCount: s7Turns.length,
            s7HasFromAuth: s7Turns.length === 1 ? s7Turns[0].attachment_ids.includes("from-auth") : false,
            actTimeline,
          };
        } finally {
          if (releaseS6) releaseS6();
          await ctx.close();
        }
      };

      const runSameDialogCase = async () => {
        const ctx = await browser.newContext({ viewport: { width: 1440, height: 920 } });
        let hasAuth = false;
        let firstReq = true;
        let oldDone = false;
        let oldPromise = null;
        let releaseOld = null;
        const oldGate = new Promise((res) => { releaseOld = res; });
        const turnHits = [];
        try {
          const p = await ctx.newPage();
          const m = createMockController();
          await installInterceptors(p, m);
          await p.route("**/v1/gateway", (r) => r.request().method() === "GET" ? jsonResponse(r, { configured: true, has_auth: hasAuth, provider_id: "custom", endpoint_url: "https://example.invalid/v1", default_model: "demo" }) : r.fallback());
          await p.route("**/desktop/gateway/activate", async (r) => {
            if (firstReq) {
              firstReq = false;
              const pr = (async () => {
                // Hold first save behind explicit gate until post-submit re-typing is confirmed (15s safety fallback).
                await Promise.race([oldGate, delay(15000)]);
                oldDone = true;
                hasAuth = true;
                return jsonResponse(r, { ok: true, saved_providers: ["custom"] });
              })();
              oldPromise = pr;
              return pr;
            }
            hasAuth = true;
            return jsonResponse(r, { ok: true, saved_providers: ["custom"] });
          });
          await p.route("**/v1/sessions/*/turns", (r) => {
            const b = r.request().postDataJSON() || {};
            turnHits.push({ content: b.content || "", attachment_ids: b.attachment_ids || [] });
            return jsonResponse(r, { ok: true });
          });
          await p.goto(`${baseUrl}/`, { waitUntil: "domcontentloaded" });
          await waitPageReady(p);
          await p.evaluate(() => window.SomaUI?.upsertProvider?.({ name: "示例服务商", provider_id: "custom", endpoint_url: "https://example.invalid/v1", default_model: "demo", storage_mode: "vault" }));
          await delay(120);
          await p.fill("#studio-input", "同窗编辑测试");
          await p.press("#studio-input", "Enter");
          await selectFirstGatewayProvider(p);
          await p.locator("#gw-api-key").click();
          await p.locator("#gw-api-key").pressSequentially(dummyDraft, { delay: 10 });
          await clickStable(p.locator("#btn-gw-save"));
          await delay(100);
          const clearedOnSubmit = await readKeyMeta(p);
          // Re-type 9 dummy chars while the 2200ms request is still in flight.
          await p.locator("#gw-api-key").click();
          await p.locator("#gw-api-key").pressSequentially(dummyDraft, { delay: 10 });
          const overlapMeta = await readKeyMeta(p);
          const oldDoneAtOverlap = oldDone;
          if (oldDoneAtOverlap) {
            if (releaseOld) releaseOld();
            return { name: "sub4_sameDialogEditAfterSubmit", ok: false, failureKind: "untested_no_overlap", oldDoneAtOverlap, clearedOnSubmit, overlapMeta };
          }
          if (releaseOld) releaseOld();
          if (oldPromise) await oldPromise.catch(() => {});
          // Wait deterministically for handleGatewaySave's finally (re-enable #btn-gw-save) or dialog close (on old R2).
          await p.waitForFunction(() => !document.getElementById("btn-gw-save")?.disabled || !document.getElementById("gateway-dialog")?.open, null, { timeout: 6000 }).catch(() => {});
          await delay(250);
          const afterLateMeta = await readKeyMeta(p);
          const prematureTurns = turnHits.length;
          // Now user explicitly clicks save again -> closes cleanly & clears input.
          if (afterLateMeta.dialogOpen && !afterLateMeta.saveDisabled) {
            await clickStable(p.locator("#btn-gw-save"));
            await p.waitForSelector("#gateway-dialog", { state: "hidden", timeout: 5000 }).catch(() => {});
            await delay(250);
          }
          const finalMeta = await readKeyMeta(p);
          const ok =
            clearedOnSubmit.length === 0 &&
            overlapMeta.length === 9 &&
            overlapMeta.matchesExpected === true &&
            afterLateMeta.length === 9 &&
            afterLateMeta.matchesExpected === true &&
            afterLateMeta.dialogOpen === true &&
            afterLateMeta.saveDisabled === false &&
            prematureTurns === 0 &&
            finalMeta.dialogOpen === false &&
            finalMeta.length === 0;
          return { name: "sub4_sameDialogEditAfterSubmit", ok, oldDoneAtOverlap, clearedOnSubmit, overlapMeta, afterLateMeta, prematureTurns, finalMeta };
        } finally {
          if (releaseOld) releaseOld();
          await ctx.close();
        }
      };

      const runCleanupChecks = async () => {
        const ctx = await browser.newContext({ viewport: { width: 1440, height: 920 } });
        let hasAuth = false;
        try {
          const p = await ctx.newPage();
          const m = createMockController();
          await installInterceptors(p, m);
          await p.route("**/v1/gateway", (r) => {
            if (r.request().method() === "GET") {
              return jsonResponse(r, { configured: true, has_auth: hasAuth, provider_id: "custom", endpoint_url: "https://example.invalid/v1", default_model: "demo" });
            }
            const body = r.request().postDataJSON() || {};
            if (body.clear) {
              hasAuth = false;
              return jsonResponse(r, { ok: true, configured: false, has_auth: false });
            }
            return jsonResponse(r, { ok: true, configured: true, has_auth: hasAuth });
          });
          await p.route("**/desktop/gateway/activate", (r) => { hasAuth = true; return jsonResponse(r, { ok: true, saved_providers: ["custom"] }); });
          await p.route("**/v1/sessions/*/turns", (r) => jsonResponse(r, { ok: true }));
          await p.goto(`${baseUrl}/`, { waitUntil: "domcontentloaded" });
          await waitPageReady(p);
          await p.evaluate(() => window.SomaUI?.upsertProvider?.({ name: "示例服务商", provider_id: "custom", endpoint_url: "https://example.invalid/v1", default_model: "demo", storage_mode: "vault" }));
          await delay(120);

          const openAndType = async () => {
            await p.locator("#btn-settings-menu").click();
            await p.waitForSelector("#settings-popover:popover-open", { timeout: 5000 });
            await p.locator("#menu-open-gateway").click();
            await selectFirstGatewayProvider(p);
            await p.locator("#gw-api-key").click();
            await p.locator("#gw-api-key").pressSequentially(dummyDraft, { delay: 8 });
          };

          // (a) normal save
          await openAndType();
          await clickStable(p.locator("#btn-gw-save"));
          await p.waitForSelector("#gateway-dialog", { state: "hidden", timeout: 5000 }).catch(() => {});
          await delay(150);
          const normalSave = await readKeyMeta(p);

          // (b) clear button
          await openAndType();
          await clickIfVisible(p.locator("#btn-gw-clear"));
          await delay(200);
          const clearBtn = await readKeyMeta(p);
          if (await p.evaluate(() => Boolean(document.getElementById("gateway-dialog")?.open))) {
            await p.locator("#btn-close-gateway-dialog").click();
            await delay(120);
          }

          // (c) Esc cancel
          await openAndType();
          await p.keyboard.press("Escape");
          await delay(150);
          const escCancel = await readKeyMeta(p);

          // (d) Close button
          await openAndType();
          await p.locator("#btn-close-gateway-dialog").click();
          await delay(150);
          const closeBtn = await readKeyMeta(p);

          const ok = [normalSave, clearBtn, escCancel, closeBtn].every((m) => m.length === 0 && m.masked === true);
          return { name: "sub5_sensitiveCleanupPreserved", ok, normalSave, clearBtn, escCancel, closeBtn };
        } finally {
          await ctx.close();
        }
      };

      const sub1 = await runCrossWindowCase("sub1_selectProviderLate200", 200, true);
      const sub2 = await runCrossWindowCase("sub2_selectProviderLate500", 500, true);
      const sub3a = await runCrossWindowCase("sub3_directInputLate200", 200, false);
      const sub3b = await runCrossWindowCase("sub3_directInputLate500", 500, false);
      const sub4 = await runSameDialogCase();
      const sub5 = await runCleanupChecks();

      const checks = [sub1, sub2, sub3a, sub3b, sub4, sub5].map((s) => ({ name: s.name, ok: s.ok, failureKind: s.failureKind || null }));
      const report = { mocked: true, securityNote: "Dummy 9-char value compared strictly in memory; zero plaintext or screenshots recorded.", checks, sub1, sub2, sub3a, sub3b, sub4, sub5 };
      fs.writeFileSync(path.join(outDir, "v27-r3-apikey-draft-guard.json"), JSON.stringify(report, null, 2));
      const failedChecks = checks.filter((c) => !c.ok);
      assert(failedChecks.length === 0, `V27-R3 sub-scenario(s) failed: ${failedChecks.map((c) => `${c.name}(${c.failureKind || "fail"})`).join(", ")}`);
      return { scenariosPassed: checks.length, total: checks.length };
    });

    // -------------------------------------------------------------------------
    // Continuous user-driven B2 motion recording (.webm)
    // -------------------------------------------------------------------------
    videoCtx = await browser.newContext({
      viewport: { width: 1280, height: 720 },
      recordVideo: { dir: outDir, size: { width: 1280, height: 720 } },
    });
    const vPage = await videoCtx.newPage();
    const vMock = createMockController();
    let vServerProfile = "light";
    vMock.engineOverview = {
      available: true,
      label: "Axon Pool · 在线",
      status: { ok: true, mode: "daemon", pid: 47710, writerEnabled: true, freeReadonlyIdle: 2, freeWriterIdle: 1, runningJobs: 0, queuedJobs: 0 },
      jobs: { active: [], recent: [] },
      missions: [],
      swarm: { workers: [] },
    };
    vMock.profileGetHandler = async () => ({ status: 200, body: buildProfileSnapshot(vServerProfile) });
    vMock.profileHandler = async (body) => {
      vServerProfile = (body && body.profile) || "light";
      return { status: 200, body: buildProfileSnapshot(vServerProfile) };
    };
    await installInterceptors(vPage, vMock);
    await vPage.goto(`${baseUrl}/`, { waitUntil: "domcontentloaded" });
    await vPage.locator("#studio-input").waitFor({ state: "visible", timeout: 10000 });
    await vPage.waitForFunction(() => Boolean(window.SomaUI?.state?.activeSessionId === "default"), null, { timeout: 10000 });
    await vPage.evaluate(async () => {
      await window.SomaUI.refreshEngine();
      await window.SomaUI.refreshPoolV022Panel();
      window.SomaUI.handleBridgeEvent({ session_id: "default", type: "prompt_planned", reason: "video" });
    });
    await delay(700);
    for (const tier of ["balanced", "full"]) {
      vServerProfile = tier;
      await vPage.evaluate(() => window.SomaUI.refreshPoolV022Panel());
      await delay(750);
    }
    await vPage.evaluate(() => {
      window.SomaUI.handleBridgeEvent({
        session_id: "default",
        type: "approval_requested",
        approval: { approval_id: "vid-ap", session_id: "default", call: { tool_name: "demo", arguments: {} } },
      });
    });
    await delay(500);
    await vPage.evaluate(() => {
      window.SomaUI.handleBridgeEvent({ session_id: "default", type: "approval_resolved", approval_id: "vid-ap", approved: true });
    });
    await delay(550);
    await vPage.locator("#btn-settings-menu").click();
    await vPage.locator("#btn-toggle-reduce-motion").click();
    await delay(450);
    await vPage.locator("#btn-toggle-reduce-motion").click();
    await vPage.keyboard.press("Escape");
    vMock.engineOverview = { available: false, status: null };
    await vPage.evaluate(() => window.SomaUI.refreshEngine());
    await delay(500);
    const videoObj = vPage.video();
    await videoCtx.close();
    videoCtx = null;
    if (videoObj) {
      const rawVideoPath = await videoObj.path();
      const targetVideo = path.join(outDir, "motion-recording.webm");
      if (fs.existsSync(rawVideoPath) && rawVideoPath !== targetVideo) {
        fs.renameSync(rawVideoPath, targetVideo);
      }
    }

    // Write structured results.json + pre-filled CSV matching template header/rows.
    const failed = results.filter((r) => r.status === "fail");
    const binStat = fs.statSync(binPath);
    const summary = {
      generatedAt: new Date().toISOString(),
      scriptSha256,
      targetGitSha: targetSha || assetsReport.gitSha,
      gitSha: assetsReport.gitSha,
      binaryPath: binPath,
      binaryBytes: binStat.size,
      binarySha256: assetsReport.binarySha256,
      total: results.length,
      passed: results.length - failed.length,
      failed: failed.length,
      results,
    };
    fs.writeFileSync(path.join(outDir, "results.json"), JSON.stringify(summary, null, 2));

    if (fs.existsSync(csvTemplate)) {
      // Strictly read ONLY columns 0..2 (编号, 验收项目, 期望或记录要求); NEVER inherit old status/evidence!
      const lines = fs.readFileSync(csvTemplate, "utf8").split(/\r?\n/).filter((l) => l.length > 0);
      const outLines = [lines[0]];
      const statusById = new Map(results.map((r) => [r.id, r]));
      const currentTargetSha = targetSha || assetsReport.gitSha;
      const pairedChecks = {
        "P0-1": ["P0-1", "A1-SESSION-SWITCH", "V22-P0-1-STEER-QUEUE", "V22-P0-3-REAL-SSE", "V23-P0-1-BATCH-ATTACHMENTS", "V23-P0-2-GATEWAY-SAVE-OWNERSHIP", "V24-P0-1-QUEUE-EDIT-ISOLATION", "V24-P0-3-LATE-FAILURE-RECOVERY", "V25-P0-1-GEEK-NO-STUDIO-ATTACHMENTS", "V25-P0-2-FAILURE-VS-INFLIGHT-UPLOAD", "V25-P0-3-MULTI-STASH-NO-OVERWRITE", "V25-P1-QUEUE-GATEWAY-RESUME", "V26-P0-1-GEEK-SESSION-AND-FAILURE-ISOLATION", "V26-P0-2-SLASH-LIVE-SOURCE-ATTRIBUTION", "V26-P0-3-ACTIVE-EDIT-DIRTY-PROTECTION", "V26-P1-CANCEL-CONFIG-NO-REOPEN-SSE", "V27-P0-1-GEEK-SLASH-NO-DUPLICATE", "V27-P0-2-QUEUED-SLASH-LIVE-IDENTITY", "V27-P0-3-FAILURE-CANCEL-AND-NONGIT-REVIEW", "V27-R3-LATE-SAVE-APIKEY-DRAFT-GUARD"],
        "P0-2": ["P0-2"],
        "P0-3": ["P0-3", "A2-PROFILE-RACE", "V22-P1-1-OLD409-TOAST"],
        "P0-4": ["P0-4", "A3-HIDDEN-AND-MOTION", "V27-P0-4-SOMA-BRAND-CONSISTENCY"],
        "P1-1": ["P1-1"],
        "P1-2": ["P1-2", "B1-READING-10X"],
        "P1-3": ["P1-3"],
        "P1-4": ["P1-4", "B2-EMPTY-AND-COPY"],
        "04": ["V22-P0-1-STEER-QUEUE", "V22-P0-2-ATTACHMENTS", "V23-P0-1-BATCH-ATTACHMENTS", "V23-P0-3-QUEUED-IMAGE-PAIRING", "V24-P0-1-QUEUE-EDIT-ISOLATION", "V24-P0-2-UNIFIED-CONTENT-AND-SLASH", "V25-P0-3-MULTI-STASH-NO-OVERWRITE", "V25-P1-QUEUE-GATEWAY-RESUME", "V26-P0-3-ACTIVE-EDIT-DIRTY-PROTECTION", "V26-P1-CANCEL-CONFIG-NO-REOPEN-SSE", "V27-P0-1-GEEK-SLASH-NO-DUPLICATE", "V27-P0-2-QUEUED-SLASH-LIVE-IDENTITY", "V27-P0-3-FAILURE-CANCEL-AND-NONGIT-REVIEW"],
        "06": ["A2-PROFILE-RACE", "V22-P0-3-REAL-SSE", "B2-EMPTY-AND-COPY"],
        "07": ["A2-PROFILE-RACE", "V22-P1-1-OLD409-TOAST"],
        "14": ["V23-P0-2-GATEWAY-SAVE-OWNERSHIP", "V25-P1-QUEUE-GATEWAY-RESUME", "V26-P0-2-SLASH-LIVE-SOURCE-ATTRIBUTION", "V26-P1-CANCEL-CONFIG-NO-REOPEN-SSE", "V27-P0-2-QUEUED-SLASH-LIVE-IDENTITY", "V27-P0-3-FAILURE-CANCEL-AND-NONGIT-REVIEW", "V27-R3-LATE-SAVE-APIKEY-DRAFT-GUARD"],
      };
      for (let i = 1; i < lines.length; i += 1) {
        const rawCols = parseCsvLine(lines[i]);
        const code = rawCols[0] || "";
        const item = rawCols[1] || "";
        const reqText = rawCols[2] || "";
        const cols = [
          code,
          item,
          reqText,
          "未验证",
          "本轮自动脚本未覆盖该项",
          "未运行（脚本自动生成表）",
          "",
          currentTargetSha,
          "待人工/独立复验补齐",
        ];
        const groupIds = pairedChecks[code];
        const matched = groupIds
          ? groupIds.map((id) => statusById.get(id)).filter(Boolean)
          : [];
        if (code === "P0-4" && matched.length > 0) {
          const allPass = matched.every((m) => m.status === "pass");
          cols[3] = allPass ? "部分通过" : "未通过";
          cols[4] = matched.map((m) => `${m.id}: ${m.status === "pass" ? "pass" : m.error}`).join(" | ") + "（原生壳/任务栏/物理DPI待人工实测）";
          cols[5] = `verify_synoe_v2.mjs (${matched.map((m) => m.id).join("+")})`;
          cols[6] = "results.json; b2-states.json; a3-hidden-motion.json";
          cols[8] = "原生壳待人工实测";
        } else if (matched.length > 0) {
          const allPass = matched.every((m) => m.status === "pass");
          cols[3] = allPass ? "通过" : "未通过";
          cols[4] = matched
            .map((m) => `${m.id}: ${m.status === "pass" ? JSON.stringify(m.detail) : m.error}`)
            .join(" | ");
          cols[5] = `verify_synoe_v2.mjs (${matched.map((m) => m.id).join("+")})`;
          cols[6] = "results.json";
          cols[8] = allPass ? "" : "待排查修复";
        } else if (code === "B2-状态" && item.includes("最小化、恢复与卸载")) {
          cols[3] = "部分通过";
          cols[4] = "页面可见性/隐藏停帧已由 A3 覆盖；OS 原生最小化恢复待人工实测";
          cols[5] = "verify_synoe_v2.mjs (A3-HIDDEN-AND-MOTION)";
          cols[6] = "a3-hidden-motion.json";
          cols[8] = "原生最小化待人工实测";
        } else if (code === "B2" && b2States.groups.length > 0) {
          const wantTheme = item.includes("深色") ? "dark" : "light";
          const wantTier = item.includes("轻载") ? "light" : item.includes("均衡") ? "balanced" : "full";
          const wantSize = item.includes("16–24") ? "small" : "normal";
          const hit = b2States.groups.find((g) => g.theme === wantTheme && g.tier === wantTier && g.sizeMode === wantSize);
          if (hit) {
            const ok = hit.activeLoopCount === 1 && hit.rafRunning && hit.motionDeltaObserved;
            cols[3] = ok ? "通过" : "未通过";
            cols[4] = `size=${hit.actualWidth}x${hit.actualHeight},loops=${hit.activeLoopCount},raf=${hit.rafRunning},delta=${hit.motionDeltaObserved}`;
            cols[5] = "verify_synoe_v2.mjs P0-4";
            cols[6] = `${hit.screenshot}; b2-states.json; motion-recording.webm`;
            cols[8] = ok ? "" : "动效异常";
          }
        } else if (code === "视口" && matrixRows.length === 28) {
          const hit = matrixRows.find((r) => item.includes(r.viewport) && item.includes(r.railCombo));
          if (hit) {
            const ok = !hit.horizontalOverflow && hit.modelBtnWidth > 0 && hit.modelLblWidth > 0 && hit.attachmentCount === 1 && hit.tabReachable;
            cols[3] = ok ? "通过" : "未通过";
            cols[4] = `css=${hit.cssWidth}x${hit.cssHeight},L=${hit.finalLeftOpen},R=${hit.finalRightOpen},model=${hit.modelBtnWidth}/${hit.modelLblWidth}px,att=${hit.attachmentCount},overflow=${hit.horizontalOverflow}`;
            cols[5] = "verify_synoe_v2.mjs MATRIX-7x4";
            cols[6] = "matrix.json";
            cols[8] = ok ? "" : "视口校验失败";
          }
        }
        outLines.push(cols.map(csvEscape).join(","));
      }
      fs.writeFileSync(path.join(outDir, "Soma-V2.7-脚本生成表.csv"), `${outLines.join("\r\n")}\r\n`, "utf8");
    }

    if (failed.length > 0) {
      console.error(`[FAIL] ${failed.length}/${results.length} check(s) failed: ${failed.map((f) => f.id).join(", ")}`);
      process.exitCode = 1;
    } else {
      console.log(`[DONE] All ${results.length}/${results.length} V2 checks passed.`);
    }
  } finally {
    if (videoCtx) await videoCtx.close().catch(() => {});
    if (mainCtx) await mainCtx.close().catch(() => {});
    if (browser) await browser.close().catch(() => {});
    if (serverProc && serverProc.exitCode === null) {
      await stopDesktopServerCleanly(serverProc);
    }
    fs.rmSync(tempDataDir, { recursive: true, force: true });
  }
}

main().catch((err) => {
  console.error(`[FATAL] ${err && err.message ? err.message : err}`);
  process.exit(1);
});
