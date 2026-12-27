#!/usr/bin/env node
import { spawn, spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(__dirname, "..", "..", "..");
const require = createRequire(import.meta.url);

function parseTurnsArg() {
  const idx = process.argv.indexOf("--turns");
  if (idx !== -1 && process.argv[idx + 1]) {
    const n = Number(process.argv[idx + 1]);
    if (Number.isFinite(n) && n >= 1) return Math.floor(n);
  }
  return 120;
}

async function loadPlaywright() {
  for (const name of ["playwright", "playwright-core"]) {
    try {
      const mod = await import(name);
      return mod.default ?? mod;
    } catch {}
  }
  const homeDir = os.homedir();
  const candidates = [
    process.env.PLAYWRIGHT_MODULE,
    path.join(homeDir, ".gemini", "config", "plugins", "guizang-design", "node_modules", "playwright"),
    path.join(homeDir, ".gemini", "config", "plugins", "guizang-design", "node_modules", "playwright-core"),
  ].filter(Boolean);
  for (const c of candidates) {
    try {
      return require(c);
    } catch {}
  }
  throw new Error("Playwright not found. Set PLAYWRIGHT_MODULE.");
}

function findCachedChromium() {
  if (process.env.CHROMIUM_PATH && fs.existsSync(process.env.CHROMIUM_PATH)) return process.env.CHROMIUM_PATH;
  const root =
    process.platform === "win32" && process.env.LOCALAPPDATA
      ? path.join(process.env.LOCALAPPDATA, "ms-playwright")
      : path.join(os.homedir(), process.platform === "darwin" ? "Library/Caches/ms-playwright" : ".cache/ms-playwright");
  if (!fs.existsSync(root)) return undefined;
  for (const dir of fs.readdirSync(root).filter((d) => d.startsWith("chromium-")).sort().reverse()) {
    for (const rel of ["chrome-win64/chrome.exe", "chrome-win/chrome.exe", "chrome-linux/chrome"]) {
      const p = path.join(root, dir, rel);
      if (fs.existsSync(p)) return p;
    }
  }
  return undefined;
}

function resolveBin() {
  if (process.env.SOMA_DESKTOP_BIN && fs.existsSync(process.env.SOMA_DESKTOP_BIN)) return process.env.SOMA_DESKTOP_BIN;
  const exe = process.platform === "win32" ? "soma-desktop.exe" : "soma-desktop";
  for (const dir of ["debug", "release"]) {
    const p = path.join(REPO_ROOT, "target", dir, exe);
    if (fs.existsSync(p)) return p;
  }
  spawnSync("cargo", ["build", "-p", "soma-desktop", "--bin", "soma-desktop", "--locked", "--offline"], {
    cwd: REPO_ROOT,
    stdio: "inherit",
  });
  return path.join(REPO_ROOT, "target", "debug", exe);
}

function startDesktop(binPath, dataDir) {
  const env = { ...process.env, SOMA_DATA_DIR: dataDir };
  for (const k of Object.keys(env)) {
    if (/_API_KEY$/i.test(k) || /_TOKEN$/i.test(k)) delete env[k];
  }
  return new Promise((resolve, reject) => {
    const proc = spawn(
      binPath,
      ["--no-launch", "--no-engine", "--host", "127.0.0.1", "--port", "0", "--data-dir", dataDir],
      { cwd: REPO_ROOT, env, stdio: ["pipe", "pipe", "pipe"], windowsHide: true }
    );
    let buf = "";
    const timer = setTimeout(() => { proc.kill(); reject(new Error("timeout starting soma-desktop")); }, 15000);
    proc.stdout.setEncoding("utf8");
    proc.stdout.on("data", (chunk) => {
      buf += chunk;
      const lines = buf.split(/\r?\n/);
      buf = lines.pop() || "";
      for (const l of lines) {
        if (!l.trim().startsWith("{")) continue;
        try {
          const parsed = JSON.parse(l.trim());
          if (parsed && parsed.listening) { clearTimeout(timer); resolve({ proc, baseUrl: parsed.listening }); }
        } catch {}
      }
    });
    proc.on("error", (e) => { clearTimeout(timer); reject(e); });
  });
}

function percentile(arr, p) {
  if (!arr.length) return 0;
  const s = arr.slice().sort((a, b) => a - b);
  return Number(s[Math.min(s.length - 1, Math.floor((s.length - 1) * p))].toFixed(2));
}

async function main() {
  const turns = parseTurnsArg();
  const dataDir = fs.mkdtempSync(path.join(os.tmpdir(), "soma-bench-long-"));
  const { proc, baseUrl } = await startDesktop(resolveBin(), dataDir);
  let browser;
  try {
    const pw = await loadPlaywright();
    browser = await pw.chromium.launch({ headless: true, executablePath: findCachedChromium() });
    const page = await browser.newPage({ viewport: { width: 1440, height: 920 } });
    await page.goto(baseUrl, { waitUntil: "domcontentloaded" });
    await page.waitForSelector("#studio-input", { timeout: 10000 });

    const seedRes = await page.evaluate(async (n) => {
      const sid = `bench-long-${Date.now()}`;
      await window.SomaAPI.createSession({
        session_id: sid,
        model_id: "dry-run",
        provider_id: "local",
        timestamp_ms: Date.now(),
      });
      const sampleBody =
        "### Benchmark Turn\n\n```rust\nfn fib(n: u64) -> u64 { if n < 2 { n } else { fib(n-1) + fib(n-2) } }\n```\n\n| ColA | ColB | ColC | ColD | ColE |\n|---|---|---|---|---|\n| 1 | 2 | 3 | 4 | 5 |\n| 6 | 7 | 8 | 9 | 10 |";
      const t0 = performance.now();
      for (let i = 0; i < n; i += 1) {
        await window.SomaAPI.submitTurn(sid, {
          content: `Turn ${i}\n\n${sampleBody}`,
          requested_tool_names: [],
          memory_query: null,
          dry_run: true,
          stream: false,
          timestamp_ms: Date.now(),
        });
      }
      const seedMs = performance.now() - t0;
      const tLoad0 = performance.now();
      if (window.SomaUI && typeof window.SomaUI.selectSession === "function") {
        await window.SomaUI.selectSession(sid, false);
      }
      await new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r)));
      const loadMs = performance.now() - tLoad0;
      const stream = document.getElementById("event-stream");
      const domNodes = stream ? stream.querySelectorAll("*").length : 0;
      const bucket = stream ? stream.querySelector(".older-turns-bucket") : null;
      const detachedCount =
        bucket && Array.isArray(bucket._detachedItems)
          ? bucket._detachedItems.length
          : Number(bucket?.dataset?.detachedCount || 0);
      const liveCards = stream ? stream.querySelectorAll(".feed-card").length : 0;
      const deltas = [];
      if (stream) {
        const maxScroll = Math.max(0, stream.scrollHeight - stream.clientHeight);
        let prev = performance.now();
        for (let i = 0; i < 20; i += 1) {
          stream.scrollTop = (maxScroll * i) / 19;
          await new Promise((r) => requestAnimationFrame(r));
          const now = performance.now();
          deltas.push(now - prev);
          prev = now;
        }
      }
      const heap = performance.memory ? performance.memory.usedJSHeapSize : null;
      return {
        sid,
        seedMs: Number(seedMs.toFixed(1)),
        loadMs: Number(loadMs.toFixed(1)),
        domNodes,
        detachedCount,
        liveCards,
        deltas,
        heap,
      };
    }, turns);

    const out = {
      bench: "long_session",
      turns,
      seedMs: seedRes.seedMs,
      loadMs: seedRes.loadMs,
      domNodes: seedRes.domNodes,
      detachedCount: seedRes.detachedCount,
      liveCards: seedRes.liveCards,
      p50Ms: percentile(seedRes.deltas, 0.5),
      p95Ms: percentile(seedRes.deltas, 0.95),
      maxMs: Number(Math.max(0, ...seedRes.deltas).toFixed(2)),
      longFramesOver33ms: seedRes.deltas.filter((d) => d > 33).length,
      usedJSHeapSize: seedRes.heap,
    };
    console.log(JSON.stringify(out, null, 2));
  } finally {
    if (browser) await browser.close();
    proc.kill();
    fs.rmSync(dataDir, { recursive: true, force: true });
  }
}

main().catch((err) => { console.error(err); process.exit(1); });
