#!/usr/bin/env node
import { spawn, spawnSync } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const REPO_ROOT = path.resolve(__dirname, "..", "..", "..");
const FAIL_SHOT_DIR = path.join(REPO_ROOT, ".local", "runs", "sweep-ui");
const require = createRequire(import.meta.url);

const VIEWPORTS = [
  { name: "wide-1440x900", width: 1440, height: 900 },
  { name: "narrow-1024x720", width: 1024, height: 720 },
];

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function assert(cond, message) {
  if (!cond) throw new Error(`Assertion failed: ${message}`);
}

function ensureDir(dir) {
  fs.mkdirSync(dir, { recursive: true });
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
  if (process.env.PLAYWRIGHT_MODULE) candidates.push(process.env.PLAYWRIGHT_MODULE);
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
        `Failed to launch Playwright Chromium and no cached binary was found. Root error: ${firstErr.message}`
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
    return process.env.SOMA_DESKTOP_BIN;
  }
  const debugBin = path.join(REPO_ROOT, "target", "debug", exeName);
  const releaseBin = path.join(REPO_ROOT, "target", "release", exeName);
  if (fs.existsSync(debugBin)) return debugBin;
  if (fs.existsSync(releaseBin)) return releaseBin;
  console.log("[INFO] soma-desktop binary not found; running cargo build...");
  const build = spawnSync(
    "cargo",
    ["build", "-p", "soma-desktop", "--bin", "soma-desktop", "--locked", "--offline"],
    { cwd: REPO_ROOT, stdio: "inherit" }
  );
  if (build.status !== 0 || !fs.existsSync(debugBin)) {
    throw new Error(`Failed to build soma-desktop binary (status=${build.status}).`);
  }
  return debugBin;
}

function copyBinaryToTemp(srcBin, tempDir) {
  const srcDir = path.dirname(srcBin);
  const dstBin = path.join(tempDir, path.basename(srcBin));
  fs.copyFileSync(srcBin, dstBin);
  if (process.platform === "win32") {
    for (const entry of fs.readdirSync(srcDir)) {
      if (entry.toLowerCase().endsWith(".dll")) {
        fs.copyFileSync(path.join(srcDir, entry), path.join(tempDir, entry));
      }
    }
  } else {
    fs.chmodSync(dstBin, 0o755);
  }
  return dstBin;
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
    if (secretKeyPatterns.some((re) => re.test(key))) delete env[key];
  }
  env.SOMA_DATA_DIR = tempDataDir;
  return env;
}

function startPreviewServer() {
  return new Promise((resolve, reject) => {
    const server = http.createServer((req, res) => {
      if (req.url === "/favicon.ico") {
        res.writeHead(204);
        res.end();
        return;
      }
      res.writeHead(200, { "Content-Type": "text/html; charset=utf-8" });
      res.end('<!doctype html><html lang="zh-CN"><head><meta charset="utf-8"><title>Sweep Preview</title></head><body><h1>Local Preview OK</h1></body></html>');
    });
    server.on("error", reject);
    server.listen(0, "127.0.0.1", () => {
      const addr = server.address();
      resolve({ server, url: `http://127.0.0.1:${addr.port}/` });
    });
  });
}

function startDesktopServer(binPath, dataDir) {
  return new Promise((resolve, reject) => {
    const proc = spawn(
      binPath,
      ["--no-launch", "--no-engine", "--host", "127.0.0.1", "--port", "0", "--data-dir", dataDir],
      {
        cwd: REPO_ROOT,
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
          if (parsed && parsed.listening && !settled) {
            settled = true;
            clearTimeout(timer);
            resolve({ proc, baseUrl: parsed.listening, info: parsed });
          }
        } catch {
          // Ignore non-JSON lines.
        }
      }
    });
    proc.stderr.setEncoding("utf8");
    proc.stderr.on("data", (chunk) => { stderrBuf += chunk; });
    proc.on("error", (err) => {
      if (!settled) { settled = true; clearTimeout(timer); reject(err); }
    });
    proc.on("exit", (code, signal) => {
      if (!settled) {
        settled = true;
        clearTimeout(timer);
        reject(new Error(`soma-desktop exited early (code=${code}, signal=${signal}). stderr=${stderrBuf}`));
      }
    });
  });
}

function stopDesktopServerCleanly(proc) {
  return new Promise((resolve, reject) => {
    if (proc.exitCode !== null) {
      resolve(proc.exitCode);
      return;
    }
    const timer = setTimeout(() => {
      proc.kill();
      reject(new Error("Timed out waiting for soma-desktop to exit cleanly."));
    }, 5000);
    proc.once("exit", (code) => { clearTimeout(timer); resolve(code); });
    try { proc.stdin.write("\n"); proc.stdin.end(); } catch { proc.stdin.end(); }
  });
}

// Lightweight same-origin HTTP reverse proxy used ONLY for the multi-turn SSE replay scenario
// so the browser uses the 100% real native EventSource with chunked incremental SSE delivery.
function startSseReplayProxy(targetBaseUrl, replaySessionId) {
  const target = new URL(targetBaseUrl);
  const sseClients = new Set();
  const mockRecords = [];
  let nextEventId = 1;
  let nextSeq = 1;
  let turnCounter = 0;

  function emitSse(payload) {
    const id = nextEventId++;
    const frame = `event: bridge\nid: ${id}\ndata: ${JSON.stringify(payload)}\n\n`;
    for (const res of sseClients) {
      try { res.write(frame); } catch { sseClients.delete(res); }
    }
  }

  function readBody(req) {
    return new Promise((resolve) => {
      const chunks = [];
      req.on("data", (c) => chunks.push(c));
      req.on("end", () => resolve(Buffer.concat(chunks).toString("utf8")));
    });
  }

  function sendJson(res, status, obj) {
    const body = JSON.stringify(obj);
    res.writeHead(status, { "Content-Type": "application/json; charset=utf-8" });
    res.end(body);
  }

  async function runMockAgentTurn(sid, content) {
    const t = ++turnCounter;
    const stepA = `call-${t}-a`;
    const stepB = `call-${t}-b`;
    const nowMs = Date.now();
    mockRecords.push({
      seq: nextSeq++,
      record_sha256: `sha-user-${t}`,
      event: {
        type: "turn_appended",
        turn_index: t,
        segments: [{ kind: "user_message", content }],
      },
    });

    const send = async (ev, delayMs = 45) => {
      emitSse({ ...ev, session_id: sid, seq: nextSeq++, timestamp_ms: Date.now() });
      await sleep(delayMs);
    };

    // Sub-step 1: plan + reasoning + tool + intermediate narration
    await send({
      type: "prompt_planned",
      turn_index: t,
      prefix_sha256: `abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456${t}`,
      prefix_bytes: 1200 + t * 240,
      compacted: t > 2,
      folded_segments: t > 2 ? t - 1 : 0,
    }, 60);
    await send({ type: "reasoning_delta", turn_index: t, delta: `第 ${t} 轮：先分析请求并规划检索路径。` }, 50);
    await send({ type: "reasoning_delta", turn_index: t, delta: " 确认目标文件与验证步骤。" }, 50);
    await send({
      type: "tool_call_started",
      turn_index: t,
      call_id: stepA,
      tool_name: "read_file",
      access_mode: "read_only",
      arguments_preview: JSON.stringify({ path: `src/module_${t}.rs` }),
    }, 55);
    await send({
      type: "tool_output_delta",
      turn_index: t,
      call_id: stepA,
      tool_name: "read_file",
      chunk: `pub fn step_${t}() -> usize { ${t} }\n`,
    }, 45);
    await send({
      type: "tool_call_finished",
      turn_index: t,
      call_id: stepA,
      tool_name: "read_file",
      ok: true,
      output_preview: `pub fn step_${t}() -> usize { ${t} }\n`,
    }, 55);

    // Intermediate narration (should be absorbed inside the single .timeline-fold on next step)
    await send({ type: "turn_delta", turn_index: t, delta: `中间说明 #${t}：` }, 40);
    await send({ type: "turn_delta", turn_index: t, delta: "已读取目标模块，继续检查依赖。" }, 45);
    await send({
      type: "turn_completed",
      turn_index: t,
      output_text: `中间说明 #${t}：已读取目标模块，继续检查依赖。`,
      usage: { input_tokens: 1200, cached_input_tokens: 900, output_tokens: 24, provenance: "live" },
    }, 60);

    // Sub-step 2: second plan + reasoning + tool (must absorb intermediate narration into same fold!)
    await send({
      type: "prompt_planned",
      turn_index: t,
      prefix_sha256: `fedcba9876543210fedcba9876543210fedcba9876543210fedcba987654321${t}`,
      prefix_bytes: 1600 + t * 240,
      compacted: false,
      folded_segments: 0,
    }, 55);
    await send({ type: "reasoning_delta", turn_index: t, delta: "结合模块内容做交叉核对，准备输出最终回复。" }, 50);
    await send({
      type: "tool_call_started",
      turn_index: t,
      call_id: stepB,
      tool_name: "search_text",
      access_mode: "read_only",
      arguments_preview: JSON.stringify({ query: `step_${t}` }),
    }, 55);
    await send({
      type: "tool_call_finished",
      turn_index: t,
      call_id: stepB,
      tool_name: "search_text",
      ok: true,
      output_preview: `src/module_${t}.rs:1: pub fn step_${t}()`,
    }, 55);

    // Final reply for this turn
    const finalReply = `第 ${t} 轮最终回复：已完成检查与交叉核对（耗时 ${Math.max(10, Date.now() - nowMs)}ms）。`;
    await send({ type: "turn_delta", turn_index: t, delta: `第 ${t} 轮最终回复：` }, 40);
    await send({ type: "turn_delta", turn_index: t, delta: finalReply.slice(`第 ${t} 轮最终回复：`.length) }, 45);
    mockRecords.push({
      seq: nextSeq++,
      record_sha256: `sha-asst-${t}`,
      event: {
        type: "turn_appended",
        turn_index: t,
        segments: [{ kind: "assistant_message", content: finalReply }],
      },
    });
    emitSse({
      type: "turn_completed",
      session_id: sid,
      seq: nextSeq++,
      turn_index: t,
      output_text: finalReply,
      usage: { input_tokens: 1800, cached_input_tokens: 1350, output_tokens: 48, provenance: "live" },
    });
    return {
      turn_index: t,
      compacted: t > 2,
      recalled_memory_ids: [],
      output_text: finalReply,
    };
  }

  const server = http.createServer(async (req, res) => {
    const parsedUrl = new URL(req.url || "/", `http://${req.headers.host || "127.0.0.1"}`);
    const pathname = parsedUrl.pathname;

    if (req.method === "GET" && pathname === "/v1/gateway") {
      return sendJson(res, 200, {
        configured: true,
        api_format: "openai_compatible",
        provider_id: "mock-sse-replay",
        endpoint_url: "http://127.0.0.1:1/v1",
        default_model: "mock-replay-model",
        has_auth: true,
      });
    }

    const encodedSid = encodeURIComponent(replaySessionId);
    if (req.method === "GET" && pathname === `/v1/sessions/${encodedSid}/events`) {
      res.writeHead(200, {
        "Content-Type": "text/event-stream; charset=utf-8",
        "Cache-Control": "no-cache",
        Connection: "keep-alive",
      });
      res.write(": replay-sse-open\n\n");
      sseClients.add(res);
      req.on("close", () => sseClients.delete(res));
      return;
    }

    if (req.method === "POST" && pathname === `/v1/sessions/${encodedSid}/turns`) {
      const raw = await readBody(req);
      let body = {};
      try { body = JSON.parse(raw || "{}"); } catch {}
      const result = await runMockAgentTurn(replaySessionId, String(body.content || ""));
      return sendJson(res, 200, result);
    }

    if (req.method === "POST" && pathname === `/v1/sessions/${encodedSid}/cancel`) {
      await readBody(req);
      return sendJson(res, 200, { ok: true });
    }

    if (req.method === "GET" && pathname === `/v1/sessions/${encodedSid}/records`) {
      return sendJson(res, 200, {
        records: mockRecords,
        total_records: mockRecords.length,
        has_more: false,
        oldest_seq: mockRecords.length ? mockRecords[0].seq : null,
      });
    }

    if (req.method === "GET" && pathname === `/v1/sessions/${encodedSid}`) {
      return sendJson(res, 200, {
        summary: {
          session_id: replaySessionId,
          model_id: "mock-replay-model",
          provider_id: "mock-sse-replay",
          mode: "live",
          permission_mode: "safe_auto",
          view_mode: "studio",
          last_seq: nextSeq,
          turn_count: turnCounter,
        },
        clients: [],
        pending_approvals: [],
      });
    }

    // Forward all other requests to the real soma-desktop server, rewriting Host/Origin/Referer
    // so CSRF origin guards see the real loopback target.
    const fwdHeaders = { ...req.headers, host: target.host };
    if (fwdHeaders.origin) fwdHeaders.origin = target.origin;
    if (fwdHeaders.referer) {
      try {
        const ref = new URL(fwdHeaders.referer);
        fwdHeaders.referer = `${target.origin}${ref.pathname}${ref.search}`;
      } catch {
        delete fwdHeaders.referer;
      }
    }
    const proxyReq = http.request(
      {
        hostname: target.hostname,
        port: target.port,
        path: req.url,
        method: req.method,
        headers: fwdHeaders,
      },
      (proxyRes) => {
        res.writeHead(proxyRes.statusCode || 502, proxyRes.headers);
        proxyRes.pipe(res);
      }
    );
    proxyReq.on("error", (err) => {
      if (!res.headersSent) {
        sendJson(res, 502, { error: `Proxy error: ${err.message}` });
      }
    });
    req.pipe(proxyReq);
  });

  return new Promise((resolve, reject) => {
    server.on("error", reject);
    server.listen(0, "127.0.0.1", () => {
      const addr = server.address();
      resolve({
        server,
        url: `http://127.0.0.1:${addr.port}`,
        close: () => {
          for (const res of sseClients) {
            try { res.end(); } catch {}
          }
          sseClients.clear();
          return new Promise((r) => server.close(() => r()));
        },
      });
    });
  });
}

function createTracker(page, viewportName) {
  const pageErrors = [];
  const consoleErrors = [];
  const httpErrors = [];
  const errorToasts = [];
  const layoutIssues = [];
  const textLeaks = [];
  const allowedHttpPatterns = [];
  const allowedConsolePatterns = [];
  const allowedToastSubstrings = [];

  page.on("pageerror", (err) => {
    pageErrors.push(`[${viewportName}] ${err.message || String(err)}`);
  });
  page.on("console", (msg) => {
    if (msg.type() === "error") {
      const txt = msg.text();
      if (allowedConsolePatterns.some((re) => re.test(txt))) return;
      consoleErrors.push(`[${viewportName}] ${txt}`);
    }
  });
  page.on("response", (res) => {
    const status = res.status();
    if (status < 400) return;
    const url = res.url();
    if (url.endsWith("/favicon.ico")) return;
    const allowed = allowedHttpPatterns.some((re) => re.test(url));
    if (!allowed) {
      httpErrors.push(`[${viewportName}] HTTP ${status} ${res.request().method()} ${url}`);
    }
  });

  async function installToastObserver() {
    await page.addInitScript(() => {
      const captured = (window.__SWEEP_ERROR_TOASTS__ = []);
      const lastSeen = new WeakMap();
      const record = (text, source) => {
        const clean = String(text || "").trim();
        if (!clean) return;
        const key = `${source}:${clean}`;
        if (captured.length && captured[captured.length - 1].key === key) return;
        captured.push({ key, text: clean, source, time: Date.now() });
      };
      const isErrColor = (el) => {
        if (!el) return false;
        const inlineBg = (el.style && el.style.background) || "";
        const inlineColor = (el.style && el.style.color) || "";
        if (inlineBg.includes("--err") || inlineColor.includes("--err")) return true;
        const cs = getComputedStyle(el);
        const bg = cs.backgroundColor || "";
        // Heuristic fallback for computed RGB matching error reds (r > 180, g < 110, b < 110)
        const m = bg.match(/rgba?\((\d+),\s*(\d+),\s*(\d+)/);
        if (m) {
          const [r, g, b] = [Number(m[1]), Number(m[2]), Number(m[3])];
          if (r >= 170 && g <= 115 && b <= 115) return true;
        }
        return false;
      };
      const inspectToast = () => {
        const st = document.getElementById("studio-toast");
        if (st && st.classList.contains("is-shown") && !st.classList.contains("is-hidden")) {
          if (isErrColor(st)) {
            const msg = st.textContent || "";
            if (lastSeen.get(st) !== msg) {
              lastSeen.set(st, msg);
              record(msg, "studio-toast");
            }
          }
        }
      };
      const start = () => {
        const mo = new MutationObserver(inspectToast);
        mo.observe(document.documentElement, {
          subtree: true,
          childList: true,
          attributes: true,
          attributeFilter: ["class", "style"],
        });
      };
      if (document.documentElement) start();
      else document.addEventListener("DOMContentLoaded", start);
    });
  }

  async function drainToasts(contextLabel) {
    const captured = await page.evaluate(() => {
      const list = window.__SWEEP_ERROR_TOASTS__ || [];
      window.__SWEEP_ERROR_TOASTS__ = [];
      return list;
    });
    for (const item of captured) {
      const allowed = allowedToastSubstrings.some((needle) => item.text.includes(needle));
      if (!allowed) {
        errorToasts.push(`[${viewportName}][${contextLabel}] ${item.source}: ${item.text}`);
      }
    }
  }

  async function checkTextLeaks(stateLabel) {
    const leaks = await page.evaluate(() => {
      const findings = [];
      const ansiRe = /\u001b\[|\x1b\[|\^\[\[\d/;
      const badTokenRe = /(?:^|[\s:：,，;；(（\[【])(undefined|NaN)(?:$|[\s:：,，;；)）\]】])/;
      const describe = (node) => {
        if (!node) return "unknown";
        if (node.id) return `#${node.id}`;
        const cls = typeof node.className === "string" && node.className.trim()
          ? `.${node.className.trim().split(/\s+/).slice(0, 2).join(".")}`
          : "";
        return `${node.tagName.toLowerCase()}${cls}`;
      };
      const isVisible = (el) => {
        if (!el || el.nodeType !== 1) return false;
        if (el.closest("[hidden], .is-hidden, script, style, template, dialog:not([open]), [popover]:not(:popover-open)")) {
          return false;
        }
        const cs = getComputedStyle(el);
        if (cs.display === "none" || cs.visibility === "hidden" || Number(cs.opacity) === 0) return false;
        const r = el.getBoundingClientRect();
        return r.width > 0 && r.height > 0;
      };
      const walker = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT);
      let n;
      while ((n = walker.nextNode())) {
        const text = n.nodeValue || "";
        if (!text.trim()) continue;
        const parent = n.parentElement;
        if (!parent || !isVisible(parent)) continue;
        if (ansiRe.test(text)) {
          findings.push({ type: "ansi", selector: describe(parent), sample: text.trim().slice(0, 80) });
        } else if (badTokenRe.test(text)) {
          findings.push({ type: "undef_nan", selector: describe(parent), sample: text.trim().slice(0, 80) });
        }
        if (findings.length >= 12) break;
      }
      return findings;
    });
    if (leaks.length > 0) {
      for (const l of leaks) {
        textLeaks.push(`[${viewportName}][${stateLabel}] ${l.type} @ ${l.selector}: "${l.sample}"`);
      }
      await saveFailureShot(`${viewportName}-${stateLabel}-textleak`);
    }
  }

  async function saveFailureShot(name) {
    ensureDir(FAIL_SHOT_DIR);
    const safe = name.replace(/[^a-zA-Z0-9._-]+/g, "_");
    const file = path.join(FAIL_SHOT_DIR, `${safe}.png`);
    await page.screenshot({ path: file, fullPage: true }).catch(() => {});
    return file;
  }

  async function checkLayout(stateLabel) {
    const result = await page.evaluate(() => {
      const issues = [];
      const describe = (el) => {
        if (!el) return "unknown";
        const tag = el.tagName.toLowerCase();
        const id = el.id ? `#${el.id}` : "";
        const cls = typeof el.className === "string" && el.className.trim()
          ? `.${el.className.trim().split(/\s+/).slice(0, 2).join(".")}`
          : "";
        const txt = (el.textContent || "").replace(/\s+/g, " ").trim().slice(0, 24);
        return `${tag}${id}${cls}${txt ? `("${txt}")` : ""}`;
      };
      const isVisible = (el) => {
        if (!el || el.nodeType !== 1) return false;
        if (el.closest("[hidden], .is-hidden, .is-collapsed, dialog:not([open]), [popover]:not(:popover-open)")) {
          return false;
        }
        const cs = getComputedStyle(el);
        if (cs.display === "none" || cs.visibility === "hidden" || Number(cs.opacity) === 0) return false;
        const r = el.getBoundingClientRect();
        return r.width > 1 && r.height > 1;
      };

      const vw = window.innerWidth;
      const vh = window.innerHeight;
      if (document.documentElement.scrollWidth > vw + 2) {
        issues.push({
          kind: "page_overflow_x",
          selector: "html",
          detail: `scrollWidth=${document.documentElement.scrollWidth} > innerWidth=${vw}`,
        });
      }

      // Check key containers for unexpected horizontal overflow.
      const containerSelectors = [
        "header.topbar",
        ".stage-topbar",
        ".left-rail",
        ".composer-wrap",
        ".composer-form",
        ".composer-bar",
        ".right-drawer",
        ".companion-sidebar",
        ".companion-header",
        "dialog[open]",
        "dialog[open] .dialog-header",
        "[popover]:popover-open",
        ".timeline-fold-summary",
        ".gateway-status-banner",
      ];
      for (const sel of containerSelectors) {
        for (const el of document.querySelectorAll(sel)) {
          if (!isVisible(el)) continue;
          const cs = getComputedStyle(el);
          const ox = cs.overflowX;
          // Skip containers explicitly designed to scroll horizontally unless grossly broken.
          if (ox === "auto" || ox === "scroll") continue;
          if (el.scrollWidth > el.clientWidth + 3) {
            const er = el.getBoundingClientRect();
            let culprit = "";
            for (const ch of el.querySelectorAll("*")) {
              const cr = ch.getBoundingClientRect();
              if (cr.width > 0 && cr.right > er.right + 2) {
                culprit = ` culprit=${describe(ch)}(+${(cr.right - er.right).toFixed(1)}px)`;
                break;
              }
            }
            issues.push({
              kind: "container_overflow_x",
              selector: describe(el),
              detail: `scrollWidth=${el.scrollWidth} > clientWidth=${el.clientWidth} (overflow-x=${ox})${culprit}`,
            });
          }
          const r = el.getBoundingClientRect();
          if (r.right > vw + 3 || r.left < -3) {
            issues.push({
              kind: "container_out_of_viewport",
              selector: describe(el),
              detail: `left=${r.left.toFixed(1)}, right=${r.right.toFixed(1)}, vw=${vw}`,
            });
          }
        }
      }

      // Check visible buttons, selects, and summary bars for out-of-bounds or clipped text.
      const controls = document.querySelectorAll("button, select, summary");
      for (const el of controls) {
        if (!isVisible(el)) continue;
        // Skip hidden offscreen accessible elements or inner elements of horizontally scrolled tab strips.
        const scrollParent = (() => {
          let p = el.parentElement;
          while (p && p !== document.body) {
            const pcs = getComputedStyle(p);
            if (pcs.overflowX === "auto" || pcs.overflowX === "scroll") return p;
            if (pcs.overflowX === "hidden" || pcs.overflowX === "clip") return p;
            p = p.parentElement;
          }
          return null;
        })();
        const r = el.getBoundingClientRect();
        if (r.right > vw + 3 || r.left < -3) {
          // If inside a scrollable horizontal tab strip or vertical container that intentionally scrolls, check parent bounds.
          if (!scrollParent || getComputedStyle(scrollParent).overflowX === "hidden" || getComputedStyle(scrollParent).overflowX === "clip") {
            issues.push({
              kind: "control_out_of_viewport",
              selector: describe(el),
              detail: `left=${r.left.toFixed(1)}, right=${r.right.toFixed(1)}, vw=${vw}, vh=${vh}`,
            });
          }
        }
        if (scrollParent) {
          const pcs = getComputedStyle(scrollParent);
          if (pcs.overflowX === "hidden" || pcs.overflowX === "clip") {
            const pr = scrollParent.getBoundingClientRect();
            if (r.width > 12 && (r.right > pr.right + 4 || r.left < pr.left - 4)) {
              issues.push({
                kind: "control_clipped_by_parent",
                selector: `${describe(el)} inside ${describe(scrollParent)}`,
                detail: `child=[${r.left.toFixed(1)},${r.right.toFixed(1)}] parent=[${pr.left.toFixed(1)},${pr.right.toFixed(1)}]`,
              });
            }
          }
        }
        // Check button self text overflow (skip elements with intentional ellipsis).
        if (el.tagName === "BUTTON" && el.clientWidth > 0) {
          const cs = getComputedStyle(el);
          if (cs.textOverflow !== "ellipsis" && el.scrollWidth > el.clientWidth + 4 && !el.querySelector(".truncate")) {
            issues.push({
              kind: "button_text_clip",
              selector: describe(el),
              detail: `scrollWidth=${el.scrollWidth} > clientWidth=${el.clientWidth}`,
            });
          }
        }
      }
      // Check visible buttons/selects inside .composer-bar do not overlap each other.
      const composerBar = document.querySelector(".composer-bar");
      if (composerBar && isVisible(composerBar)) {
        const items = Array.from(composerBar.querySelectorAll("button, select")).filter(isVisible);
        for (let i = 0; i < items.length; i++) {
          const a = items[i].getBoundingClientRect();
          for (let j = i + 1; j < items.length; j++) {
            const b = items[j].getBoundingClientRect();
            const ox = Math.min(a.right, b.right) - Math.max(a.left, b.left);
            const oy = Math.min(a.bottom, b.bottom) - Math.max(a.top, b.top);
            if (ox > 2 && oy > 2) {
              issues.push({
                kind: "composer_control_overlap",
                selector: `${describe(items[i])} overlaps ${describe(items[j])}`,
                detail: `overlap=${ox.toFixed(1)}x${oy.toFixed(1)}px`,
              });
            }
          }
        }
      }
      return issues;
    });

    if (result.length > 0) {
      const shot = await saveFailureShot(`${viewportName}-${stateLabel}`);
      for (const issue of result) {
        layoutIssues.push(
          `[${viewportName}][${stateLabel}] ${issue.kind}: ${issue.selector} (${issue.detail}) [shot=${path.basename(shot)}]`
        );
      }
    }
    return result;
  }

  async function auditState(stateLabel) {
    await drainToasts(stateLabel);
    await checkTextLeaks(stateLabel);
    await checkLayout(stateLabel);
  }

  function summary() {
    return { pageErrors, consoleErrors, httpErrors, errorToasts, textLeaks, layoutIssues };
  }

  return {
    pageErrors,
    consoleErrors,
    httpErrors,
    errorToasts,
    textLeaks,
    layoutIssues,
    allowedHttpPatterns,
    allowedConsolePatterns,
    allowedToastSubstrings,
    installToastObserver,
    drainToasts,
    checkTextLeaks,
    checkLayout,
    auditState,
    saveFailureShot,
    summary,
  };
}

async function closeAnyOpenPopoversOrDialogs(page) {
  await page.evaluate(() => {
    for (const pop of document.querySelectorAll("[popover]:popover-open")) {
      try { pop.hidePopover(); } catch {}
    }
    for (const dlg of document.querySelectorAll("dialog[open]")) {
      try { dlg.close(); } catch {}
    }
  });
  await page.waitForTimeout(80);
}

async function crawlViewport(browser, baseUrl, previewUrl, vp, finalShotDir) {
  console.log(`\n=== [CRAWL] ${vp.name} (${vp.width}x${vp.height}) ===`);
  const context = await browser.newContext({ viewport: { width: vp.width, height: vp.height } });
  const page = await context.newPage();
  const tracker = createTracker(page, vp.name);
  await tracker.installToastObserver();

  try {
    await page.goto(`${baseUrl}/`, { waitUntil: "domcontentloaded" });
    await page.locator("#welcome-hero").waitFor({ state: "visible", timeout: 10000 });
    await page.locator("#studio-input").waitFor({ state: "visible", timeout: 10000 });
    await page.waitForFunction(
      () => document.querySelectorAll("#session-list .session-item").length >= 1,
      null,
      { timeout: 10000 }
    );
    await page.waitForTimeout(200);
    await tracker.auditState("01-initial");

    // 1. Left navigation & right drawer tabs
    await page.locator("#nav-tools").click();
    await page.waitForSelector("#pane-tools.is-active", { timeout: 5000 });
    await page.waitForTimeout(380);
    await tracker.auditState("02-nav-tools");

    const drawerTabs = ["tokens", "checkpoints", "harness", "extensions", "automation", "dispatch", "memory", "audit"];
    for (const tab of drawerTabs) {
      const btn = page.locator(`[data-drawer-tab="${tab}"]`).first();
      if ((await btn.count()) > 0 && (await btn.isVisible())) {
        await btn.click();
        await page.waitForSelector(`#pane-${tab}.is-active`, { timeout: 5000 });
        await page.waitForTimeout(120);
        await tracker.auditState(`03-drawer-${tab}`);
      }
    }

    await page.locator("#nav-review").click();
    await page.waitForSelector("#review-workbench-dialog[open]", { timeout: 5000 });
    await page.waitForTimeout(180);
    await tracker.auditState("04-review-workbench");
    await page.locator("#btn-close-review-workbench").click();
    await page.waitForFunction(() => !document.getElementById("review-workbench-dialog")?.open, null, { timeout: 5000 });

    await page.locator("#nav-dispatch").click();
    await page.waitForSelector("#pane-dispatch.is-active", { timeout: 5000 });
    await page.waitForTimeout(280);
    await tracker.auditState("05-nav-dispatch");

    await page.locator("#nav-memory").click();
    await page.waitForSelector("#pane-memory.is-active", { timeout: 5000 });
    await page.waitForTimeout(280);
    await tracker.auditState("06-nav-memory");

    await page.locator("#nav-control").click();
    await page.waitForSelector("#right-drawer[data-panel-group=\"control\"]", { timeout: 5000 });
    await page.waitForTimeout(150);
    await tracker.auditState("07-nav-control");
    await closeAnyOpenPopoversOrDialogs(page);
    const controlIsModal = await page
      .locator("#right-drawer")
      .evaluate((el) => el.classList.contains("is-modal-sheet"));
    if (controlIsModal) {
      await page.keyboard.press("Escape");
      await page.waitForSelector("#right-drawer.is-collapsed", { state: "attached", timeout: 5000 });
      await page.waitForTimeout(120);
    }

    await page.locator("#nav-chat").click();
    await page.waitForSelector("#right-drawer.is-collapsed", { state: "attached", timeout: 5000 });
    await page.waitForTimeout(150);
    await tracker.auditState("08-back-to-chat");

    // 2. Workspace switcher & sidebar popovers (skip blocking native OS folder pickers)
    await page.locator("#btn-composer-workspace").click();
    await page.waitForSelector("#workspace-quick-popover:popover-open", { timeout: 4000 });
    await tracker.auditState("09-workspace-quick-popover");

    // Negative test: invalid workspace path returns 4xx + error toast (explicitly allowlisted).
    tracker.allowedHttpPatterns.push(/\/v1\/workspace$/);
    tracker.allowedConsolePatterns.push(/status of 400 \(Bad Request\)/);
    tracker.allowedToastSubstrings.push("切换工作区失败");
    await page.locator("#quick-ws-root-input").fill("Z:\\__soma_nonexistent_sweep_dir__");
    await page.locator("#quick-workspace-form button[type=\"submit\"]").click();
    await page.waitForTimeout(300);
    await tracker.drainToasts("09-ws-negative");
    tracker.allowedHttpPatterns.pop();
    tracker.allowedConsolePatterns.pop();
    tracker.allowedToastSubstrings.pop();
    await closeAnyOpenPopoversOrDialogs(page);

    await page.locator("#btn-filter-sessions").click();
    await page.waitForSelector("#session-filter-input:not(.is-hidden)", { timeout: 4000 });
    await tracker.auditState("10-session-filter");
    await page.locator("#btn-filter-sessions").click();

    await page.locator("#btn-ws-sidebar-options").click();
    await page.waitForSelector("#ws-sidebar-options-popover:popover-open", { timeout: 4000 });
    await tracker.auditState("11-ws-sidebar-options");
    await closeAnyOpenPopoversOrDialogs(page);

    await page.locator("#btn-add-workspace-path").click();
    await page.waitForSelector("#ws-add-path-popover:popover-open", { timeout: 4000 });
    await tracker.auditState("12-ws-add-path-popover");
    await closeAnyOpenPopoversOrDialogs(page);

    // 3. Composer popovers
    await page.locator("#btn-composer-add").click();
    await page.waitForSelector("#composer-add-popover:popover-open", { timeout: 4000 });
    await tracker.auditState("13-composer-add-popover");
    await closeAnyOpenPopoversOrDialogs(page);

    await page.locator("#topbar-permission-pill").click();
    await page.waitForSelector("#permission-quick-popover:popover-open", { timeout: 4000 });
    await tracker.auditState("14-permission-popover");
    await closeAnyOpenPopoversOrDialogs(page);

    await page.locator("#btn-composer-model").click();
    await page.waitForSelector("#model-quick-popover:popover-open", { timeout: 4000 });
    await tracker.auditState("15-model-quick-popover");
    await closeAnyOpenPopoversOrDialogs(page);

    // 4. Right companion sidebar & tabs
    await page.locator("#btn-toggle-inspector").click();
    await page.waitForSelector("#companion-sidebar:not(.is-collapsed)", { timeout: 5000 });
    await page.waitForTimeout(380);
    await tracker.auditState("16-companion-start");

    await page.locator("#btn-companion-launcher-more").click();
    await page.waitForTimeout(120);
    await tracker.auditState("16b-companion-more");

    const launchers = [
      ["#btn-launcher-files", "#companion-pane-files.is-active", "files"],
      ["#btn-launcher-subagents", "#companion-pane-subagents.is-active", "subagents"],
      ["#btn-launcher-waiting", "#companion-pane-waiting.is-active", "waiting"],
      ["#btn-launcher-terminal", "#companion-pane-terminal.is-active", "terminal"],
      ["#btn-launcher-plugins", "#companion-pane-plugins.is-active", "plugins"],
      ["#btn-launcher-browser", "#companion-pane-browser.is-active", "browser"],
    ];
    for (const [btnSel, paneSel, name] of launchers) {
      await page.locator("#tab-companion-start").click();
      await page.waitForSelector("#companion-pane-start.is-active", { timeout: 4000 });
      await page.locator(btnSel).click();
      await page.waitForSelector(paneSel, { timeout: 5000 });
      await page.waitForTimeout(150);
      await tracker.auditState(`17-companion-${name}`);
    }

    // Companion browser: allowlisted negative same-origin guard + valid loopback preview
    tracker.allowedToastSubstrings.push("禁止嵌套 Soma 自身页面");
    await page.locator("#companion-browser-url").fill(`${baseUrl}/health`);
    await page.locator('#companion-browser-form button[type="submit"]').click();
    await page.waitForTimeout(250);
    await tracker.drainToasts("17b-companion-sameorigin-guard");
    tracker.allowedToastSubstrings.pop();

    await page.locator("#companion-browser-url").fill(previewUrl);
    await page.locator('#companion-browser-form button[type="submit"]').click();
    await page.waitForFunction(
      (expected) => document.getElementById("companion-browser-frame")?.getAttribute("src") === expected,
      previewUrl,
      { timeout: 5000 }
    );
    await tracker.auditState("17c-companion-browser-preview");

    await page.locator("#btn-companion-fullscreen").click();
    await page.waitForTimeout(150);
    await tracker.auditState("17d-companion-fullscreen");
    await page.locator("#btn-companion-fullscreen").click();
    await page.waitForTimeout(150);

    await page.locator("#btn-close-companion").click();
    await page.waitForSelector("#companion-sidebar.is-collapsed", { state: "attached", timeout: 5000 });
    await page.waitForTimeout(120);

    // 5. Settings popover, Model Hub dialog, Onboarding dialog, Command Palette
    // At narrow viewports, opening the companion sidebar may auto-collapse the left rail.
    const railCollapsed = await page
      .locator("#left-rail")
      .evaluate((el) => el.classList.contains("is-collapsed"));
    if (railCollapsed) {
      const expandBtn = page.locator("#btn-expand-sidebar");
      if ((await expandBtn.count()) > 0 && (await expandBtn.isVisible())) {
        await expandBtn.click();
        await page.waitForSelector("#left-rail:not(.is-collapsed)", { timeout: 4000 });
        await page.waitForTimeout(150);
      }
    }
    await page.locator("#btn-settings-menu").click();
    await page.waitForSelector("#settings-popover:popover-open", { timeout: 4000 });
    await tracker.auditState("18-settings-popover");

    await page.locator("#menu-open-gateway").click();
    await page.waitForSelector("#gateway-dialog[open]", { timeout: 5000 });
    await page.waitForTimeout(200);
    await tracker.auditState("19-gateway-dialog");
    await page.locator("#btn-close-gateway-dialog").click();
    await page.waitForFunction(() => !document.getElementById("gateway-dialog")?.open, null, { timeout: 5000 });

    await page.locator("#btn-settings-menu").click();
    await page.waitForSelector("#settings-popover:popover-open", { timeout: 4000 });
    await page.locator("#btn-open-onboarding").click();
    await page.waitForSelector("dialog[open]", { timeout: 5000 });
    await page.waitForTimeout(180);
    await tracker.auditState("20-onboarding-step1");
    const obSteps = page.locator("dialog[open] .onboarding-step-pill");
    const obCount = await obSteps.count();
    for (let i = 1; i < obCount; i++) {
      await obSteps.nth(i).click();
      await page.waitForTimeout(120);
      await tracker.auditState(`20-onboarding-step${i + 1}`);
    }
    await page.keyboard.press("Escape");
    await page.waitForTimeout(120);
    await closeAnyOpenPopoversOrDialogs(page);

    await page.locator("#btn-open-command-palette").click();
    await page.waitForSelector("#command-palette-dialog[open]", { timeout: 5000 });
    await page.locator("#cmd-palette-input").fill("主题");
    await page.waitForTimeout(120);
    await tracker.auditState("21-command-palette");
    await page.keyboard.press("Escape");
    await page.waitForFunction(() => !document.getElementById("command-palette-dialog")?.open, null, { timeout: 5000 });

    // 6. Theme toggle (test layout in alternate theme!)
    const initialTheme = await page.evaluate(() => document.documentElement.getAttribute("data-effective-theme"));
    await page.locator("#btn-theme-toggle").click();
    await page.waitForTimeout(150);
    const flippedTheme = await page.evaluate(() => document.documentElement.getAttribute("data-effective-theme"));
    assert(flippedTheme !== initialTheme, `theme failed to toggle from ${initialTheme}`);
    await tracker.auditState(`22-theme-${flippedTheme}`);
    await page.locator("#btn-theme-toggle").click();
    await page.waitForTimeout(120);

    // 7. Studio <-> Geek TUI toggle
    await page.locator("#btn-brand-mode-studio").click();
    await page.waitForFunction(() => document.documentElement.getAttribute("data-mode") === "geek_tui", null, { timeout: 5000 });
    await page.locator("#geek-input").waitFor({ state: "visible", timeout: 5000 });
    await page.waitForTimeout(150);
    await tracker.auditState("23-geek-tui");

    await page.locator("#btn-brand-mode-geek").click();
    await page.waitForFunction(() => document.documentElement.getAttribute("data-mode") === "studio", null, { timeout: 5000 });
    await page.locator("#studio-input").waitFor({ state: "visible", timeout: 5000 });
    await page.waitForTimeout(150);
    await tracker.auditState("24-back-studio");

    // Wait until any earlier negative-test toast fades out before saving final crawl shot.
    if (finalShotDir) {
      ensureDir(finalShotDir);
      await page.locator("#btn-toggle-inspector").click();
      await page.waitForSelector("#companion-sidebar:not(.is-collapsed)", { timeout: 5000 });
      await page.waitForTimeout(420);
      await page.screenshot({ path: path.join(finalShotDir, `${vp.name}-companion.png`), fullPage: true });
      await page.locator("#btn-close-companion").click();
      await page.waitForTimeout(380);
    }
  } finally {
    await context.close();
  }
  return tracker.summary();
}

async function runSseReplayViewport(browser, baseUrl, vp, finalShotDir) {
  console.log(`\n=== [SSE REPLAY 4-TURN] ${vp.name} (${vp.width}x${vp.height}) ===`);
  const replaySessionId = `sse-replay-${vp.name}`;
  const proxy = await startSseReplayProxy(baseUrl, replaySessionId);
  const context = await browser.newContext({ viewport: { width: vp.width, height: vp.height } });
  const page = await context.newPage();
  const tracker = createTracker(page, `${vp.name}-sse`);
  await tracker.installToastObserver();
  const replayIssues = [];

  try {
    // Create the replay session via API first so it appears cleanly in session list & DB.
    await page.goto(`${proxy.url}/`, { waitUntil: "domcontentloaded" });
    await page.locator("#studio-input").waitFor({ state: "visible", timeout: 10000 });
    await page.evaluate(async (sid) => {
      await fetch("/v1/sessions", {
        method: "POST",
        headers: { "Content-Type": "application/json", "X-Soma-Client": "desktop-ui" },
        body: JSON.stringify({
          session_id: sid,
          model_id: "mock-replay-model",
          provider_id: "mock-sse-replay",
          timestamp_ms: Date.now(),
        }),
      });
      await window.SomaUI.refreshGatewayStatus();
      await window.SomaUI.refreshSessions();
      await window.SomaUI.selectSession(sid, true);
    }, replaySessionId);
    await page.waitForFunction(
      (sid) => window.SomaUI?.state?.activeSessionId === sid,
      replaySessionId,
      { timeout: 5000 }
    );
    await page.waitForTimeout(200);

    // Install MutationObserver + rAF sampler for .timeline-stop-btn jitter tracking.
    await page.evaluate(() => {
      window.__STOP_SAMPLES__ = [];
      const sample = (reason) => {
        const folds = document.querySelectorAll(".feed-card.kind-timeline.is-running .timeline-stop-btn");
        for (const btn of folds) {
          const cs = getComputedStyle(btn);
          if (cs.display === "none" || cs.visibility === "hidden" || btn.classList.contains("is-hidden")) continue;
          const r = btn.getBoundingClientRect();
          if (r.width === 0 || r.height === 0) continue;
          const foldEl = btn.closest(".feed-card.kind-timeline");
          const sumEl = btn.closest(".timeline-fold-summary");
          const sr = sumEl ? sumEl.getBoundingClientRect() : r;
          const allFolds = Array.from(document.querySelectorAll(".feed-card.kind-timeline"));
          const turnOrdinal = allFolds.indexOf(foldEl);
          const label = foldEl?.querySelector(".timeline-fold-label")?.textContent || "";
          const metaHidden = foldEl?.querySelector(".timeline-fold-meta")?.classList.contains("is-hidden");
          window.__STOP_SAMPLES__.push({
            turnOrdinal,
            left: Math.round(r.left * 10) / 10,
            right: Math.round(r.right * 10) / 10,
            top: Math.round(r.top * 10) / 10,
            relTop: Math.round((r.top - sr.top) * 10) / 10,
            width: Math.round(r.width * 10) / 10,
            height: Math.round(r.height * 10) / 10,
            label,
            metaHidden: Boolean(metaHidden),
            reason,
          });
        }
      };
      const mo = new MutationObserver(() => sample("mutation"));
      mo.observe(document.getElementById("event-stream"), {
        subtree: true,
        childList: true,
        characterData: true,
        attributes: true,
        attributeFilter: ["class", "open"],
      });
      window.__STOP_SAMPLE_OBSERVER__ = mo;
      window.__STOP_SAMPLE_FN__ = sample;
    });

    const totalTurns = 4;
    for (let t = 1; t <= totalTurns; t++) {
      await page.locator("#studio-input").fill(`请执行第 ${t} 轮多步分析`);
      await page.locator("#studio-input").press("Enter");
      await page.waitForFunction(
        (needle) => {
          const stream = document.getElementById("event-stream");
          return Boolean(stream && (stream.textContent || "").includes(needle));
        },
        `第 ${t} 轮最终回复`,
        { timeout: 15000 }
      );
      await page.waitForFunction(
        (expectedCount) => {
          const running = document.querySelectorAll(".feed-card.kind-timeline.is-running").length;
          const total = document.querySelectorAll(".timeline-fold").length;
          return running === 0 && total === expectedCount;
        },
        t,
        { timeout: 8000 }
      );
      await tracker.auditState(`sse-turn-${t}`);
    }

    // Verify fold structure, contents (plan + reasoning + 2 tools + absorbed interim note), and toggle behavior.
    const foldCheck = await page.evaluate(() => {
      const folds = Array.from(document.querySelectorAll(".timeline-fold"));
      return folds.map((f, i) => ({
        index: i + 1,
        initialOpen: Boolean(f.open),
        planSteps: f.querySelectorAll(".timeline-step.step-plan").length,
        reasoningSteps: f.querySelectorAll(".timeline-step.step-reasoning").length,
        toolSteps: f.querySelectorAll(".timeline-step.step-tool").length,
        noteSteps: f.querySelectorAll(".timeline-step.step-note").length,
        summaryText: f.querySelector(".timeline-fold-label")?.textContent || "",
      }));
    });
    if (foldCheck.length !== totalTurns) {
      replayIssues.push(`[${vp.name}] Expected ${totalTurns} .timeline-fold elements, got ${foldCheck.length}`);
    }
    for (const fc of foldCheck) {
      if (fc.initialOpen) {
        replayIssues.push(`[${vp.name}] Turn ${fc.index} .timeline-fold should be collapsed by default`);
      }
      if (fc.planSteps < 1 || fc.reasoningSteps < 1 || fc.toolSteps < 2 || fc.noteSteps < 1) {
        replayIssues.push(
          `[${vp.name}] Turn ${fc.index} fold missing steps: ${JSON.stringify(fc)}`
        );
      }
    }

    // Verify no leaked standalone interim narration cards exist outside .timeline-fold
    const strayInterim = await page.evaluate(() => {
      return Array.from(document.querySelectorAll("#event-stream > .feed-card.kind-turn"))
        .map((c) => (c.textContent || "").trim())
        .filter((txt) => txt.includes("中间说明 #"));
    });
    if (strayInterim.length > 0) {
      replayIssues.push(`[${vp.name}] Interim narration leaked outside .timeline-fold: ${strayInterim.length} card(s)`);
    }

    // Test expand/collapse toggle cleanly on every fold
    const foldLoc = page.locator(".timeline-fold");
    for (let i = 0; i < Math.min(totalTurns, await foldLoc.count()); i++) {
      const f = foldLoc.nth(i);
      const summary = f.locator(".timeline-fold-summary");
      await summary.click();
      await page.waitForTimeout(80);
      const opened = await f.evaluate((el) => Boolean(el.open));
      if (!opened) replayIssues.push(`[${vp.name}] Fold #${i + 1} failed to expand on click`);
      if (i === totalTurns - 1) {
        await tracker.auditState("sse-last-fold-expanded");
      }
      await summary.click();
      await page.waitForTimeout(80);
      const closed = await f.evaluate((el) => !el.open);
      if (!closed) replayIssues.push(`[${vp.name}] Fold #${i + 1} failed to collapse on click`);
    }

    // Check .timeline-stop-btn jitter within each turn
    const samples = await page.evaluate(() => window.__STOP_SAMPLES__ || []);
    if (samples.length < 4) {
      replayIssues.push(`[${vp.name}] Too few .timeline-stop-btn samples collected (${samples.length})`);
    } else {
      const byTurn = new Map();
      for (const s of samples) {
        if (!byTurn.has(s.turnOrdinal)) byTurn.set(s.turnOrdinal, []);
        byTurn.get(s.turnOrdinal).push(s);
      }
      for (const [turnOrd, list] of byTurn.entries()) {
        if (list.length < 2) continue;
        const lefts = list.map((x) => x.left);
        const rights = list.map((x) => x.right);
        const relTops = list.map((x) => x.relTop);
        const widths = list.map((x) => x.width);
        const heights = list.map((x) => x.height);
        const span = (arr) => Math.max(...arr) - Math.min(...arr);
        const dLeft = span(lefts);
        const dRight = span(rights);
        const dRelTop = span(relTops);
        const dW = span(widths);
        const dH = span(heights);
        if (dLeft > 2 || dRight > 2 || dRelTop > 2 || dW > 2 || dH > 2) {
          const shot = await tracker.saveFailureShot(`${vp.name}-sse-stop-jitter-turn${turnOrd + 1}`);
          const uniqPositions = Array.from(
            new Set(list.map((s) => `(l=${s.left},r=${s.right},rt=${s.relTop},metaHidden=${s.metaHidden},lbl="${s.label}")`))
          ).slice(0, 6);
          replayIssues.push(
            `[${vp.name}] .timeline-stop-btn jitter on turn #${turnOrd + 1}: dLeft=${dLeft.toFixed(1)} dRight=${dRight.toFixed(1)} dRelTop=${dRelTop.toFixed(1)} dW=${dW.toFixed(1)} dH=${dH.toFixed(1)} samples=${uniqPositions.join(" -> ")} [shot=${path.basename(shot)}]`
          );
        }
      }
    }

    if (finalShotDir) {
      ensureDir(finalShotDir);
      await page.locator(".timeline-fold").last().locator(".timeline-fold-summary").click();
      await page.waitForTimeout(120);
      await page.screenshot({ path: path.join(finalShotDir, `${vp.name}.png`), fullPage: true });
    }
  } finally {
    await context.close();
    await proxy.close();
  }
  return { ...tracker.summary(), replayIssues };
}

async function main() {
  const { mod: playwright, source: pwSource } = await loadPlaywright();
  const chromium = playwright.chromium;
  assert(chromium, `Playwright from ${pwSource} does not expose chromium`);

  const srcBin = resolveDesktopBinary();
  const tempDir = fs.mkdtempSync(path.join(os.tmpdir(), "axon-soma-sweep-"));
  const binCopy = copyBinaryToTemp(srcBin, tempDir);
  const dataDir = path.join(tempDir, "data");
  fs.mkdirSync(dataDir, { recursive: true });
  const finalShotDir = process.env.SWEEP_SHOT_DIR || "";

  const { server: previewServer, url: previewUrl } = await startPreviewServer();
  let serverProc = null;
  let browser = null;

  try {
    const started = await startDesktopServer(binCopy, dataDir);
    serverProc = started.proc;
    const baseUrl = started.baseUrl;
    console.log(`[INFO] Playwright: ${pwSource}`);
    console.log(`[INFO] soma-desktop copy: ${binCopy} (from ${srcBin}) @ ${baseUrl}`);

    browser = await launchChromium(chromium);

    const allResults = {
      pageErrors: [],
      consoleErrors: [],
      httpErrors: [],
      errorToasts: [],
      textLeaks: [],
      layoutIssues: [],
      replayIssues: [],
    };

    const merge = (res) => {
      for (const k of Object.keys(allResults)) {
        if (Array.isArray(res[k])) allResults[k].push(...res[k]);
      }
    };

    for (const vp of VIEWPORTS) {
      merge(await crawlViewport(browser, baseUrl, previewUrl, vp, finalShotDir));
      merge(await runSseReplayViewport(browser, baseUrl, vp, finalShotDir));
    }

    await browser.close();
    browser = null;

    const exitCode = await stopDesktopServerCleanly(serverProc);
    serverProc = null;
    assert(exitCode === 0, `expected soma-desktop clean exit code 0, got ${exitCode}`);

    console.log("\n=== [SWEEP SUMMARY] ===");
    let failed = false;
    for (const [k, items] of Object.entries(allResults)) {
      console.log(`  ${k}: ${items.length}`);
      if (items.length > 0) {
        failed = true;
        for (const msg of items) console.log(`    - ${msg}`);
      }
    }
    if (failed) {
      process.exitCode = 1;
      console.log("[FAIL] UI sweep detected issue(s). Screenshots saved in .local/runs/sweep-ui/");
    } else {
      console.log("[PASS] UI sweep passed all 6-zero + 4-turn SSE replay checks in both viewports!");
    }
  } finally {
    if (browser) await browser.close().catch(() => {});
    if (serverProc && serverProc.exitCode === null) {
      await stopDesktopServerCleanly(serverProc).catch(() => serverProc.kill());
    }
    previewServer.close();
    fs.rmSync(tempDir, { recursive: true, force: true });
  }
}

main().catch((err) => {
  console.error(`[FAIL] ${err.stack || err.message || err}`);
  process.exit(1);
});
