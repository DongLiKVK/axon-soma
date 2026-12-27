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

async function loadPlaywright() {
  for (const name of ["playwright", "playwright-core"]) {
    try { const m = await import(name); return m.default ?? m; } catch {}
  }
  const h = os.homedir();
  for (const c of [
    process.env.PLAYWRIGHT_MODULE,
    path.join(h, ".gemini", "config", "plugins", "guizang-design", "node_modules", "playwright"),
    path.join(h, ".gemini", "config", "plugins", "guizang-design", "node_modules", "playwright-core"),
  ].filter(Boolean)) {
    try { return require(c); } catch {}
  }
  throw new Error("Playwright not found.");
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
  for (const k of Object.keys(env)) { if (/_API_KEY$/i.test(k) || /_TOKEN$/i.test(k)) delete env[k]; }
  return new Promise((resolve, reject) => {
    const proc = spawn(
      binPath,
      ["--no-launch", "--no-engine", "--host", "127.0.0.1", "--port", "0", "--data-dir", dataDir],
      { cwd: REPO_ROOT, env, stdio: ["pipe", "pipe", "pipe"], windowsHide: true }
    );
    let buf = "";
    const timer = setTimeout(() => { proc.kill(); reject(new Error("timeout")); }, 15000);
    proc.stdout.setEncoding("utf8");
    proc.stdout.on("data", (c) => {
      buf += c;
      const lines = buf.split(/\r?\n/);
      buf = lines.pop() || "";
      for (const l of lines) {
        if (!l.trim().startsWith("{")) continue;
        try { const p = JSON.parse(l.trim()); if (p && p.listening) { clearTimeout(timer); resolve({ proc, baseUrl: p.listening }); } } catch {}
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
  const dataDir = fs.mkdtempSync(path.join(os.tmpdir(), "soma-bench-drag-"));
  const { proc, baseUrl } = await startDesktop(resolveBin(), dataDir);
  let browser;
  try {
    const pw = await loadPlaywright();
    browser = await pw.chromium.launch({ headless: true, executablePath: findCachedChromium() });
    const page = await browser.newPage({ viewport: { width: 1440, height: 920 } });
    await page.goto(baseUrl, { waitUntil: "domcontentloaded" });
    await page.waitForSelector("#btn-toggle-inspector", { timeout: 10000 });
    await page.click("#btn-toggle-inspector");
    await page.waitForSelector("#companion-sidebar:not(.is-collapsed)", { timeout: 5000 });

    const widthStart = await page.evaluate(() => document.getElementById("companion-sidebar").getBoundingClientRect().width);
    const box = await page.locator("#companion-resizer").boundingBox();
    if (!box) throw new Error("#companion-resizer has no bounding box");

    await page.evaluate(() => {
      window.__dragFrames = [];
      window.__dragActive = true;
      let last = performance.now();
      const tick = (now) => {
        window.__dragFrames.push(now - last);
        last = now;
        if (window.__dragActive) requestAnimationFrame(tick);
      };
      requestAnimationFrame(tick);
    });

    const startX = box.x + box.width / 2;
    const startY = box.y + Math.min(box.height / 2, 120);
    await page.mouse.move(startX, startY);
    await page.mouse.down();
    for (let i = 1; i <= 40; i += 1) {
      await page.mouse.move(startX - i * 4, startY, { steps: 1 });
      await page.waitForTimeout(8);
    }
    await page.mouse.up();

    const result = await page.evaluate(() => {
      window.__dragActive = false;
      const frames = window.__dragFrames || [];
      const widthEnd = document.getElementById("companion-sidebar").getBoundingClientRect().width;
      return { frames, widthEnd };
    });

    const mean = result.frames.length
      ? Number((result.frames.reduce((a, b) => a + b, 0) / result.frames.length).toFixed(2))
      : 0;
    const jank = result.frames.length
      ? Number((result.frames.filter((f) => f > 33).length / result.frames.length).toFixed(3))
      : 0;
    console.log(
      JSON.stringify(
        {
          bench: "rightbar_drag",
          samples: result.frames.length,
          meanFrameMs: mean,
          p95FrameMs: percentile(result.frames, 0.95),
          jankRatioOver33ms: jank,
          widthStart: Number(widthStart.toFixed(1)),
          widthEnd: Number(result.widthEnd.toFixed(1)),
        },
        null,
        2
      )
    );
  } finally {
    if (browser) await browser.close();
    proc.kill();
    fs.rmSync(dataDir, { recursive: true, force: true });
  }
}

main().catch((err) => { console.error(err); process.exit(1); });
