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
const require = createRequire(import.meta.url);

function assert(cond, message) {
  if (!cond) {
    throw new Error(`Assertion failed: ${message}`);
  }
}

function logPass(index, message) {
  console.log(`[PASS ${index}/5] ${message}`);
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

function startPreviewServer() {
  return new Promise((resolve, reject) => {
    const server = http.createServer((req, res) => {
      if (req.url === "/favicon.ico") {
        res.writeHead(204);
        res.end();
        return;
      }
      res.writeHead(200, { "Content-Type": "text/html; charset=utf-8" });
      res.end("<!doctype html><html lang=\"zh-CN\"><head><meta charset=\"utf-8\"><title>E2E Preview</title></head><body><h1>Local Preview OK</h1></body></html>");
    });
    server.on("error", reject);
    server.listen(0, "127.0.0.1", () => {
      const addr = server.address();
      resolve({ server, url: `http://127.0.0.1:${addr.port}/` });
    });
  });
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
          if (parsed && parsed.listening) {
            if (!settled) {
              settled = true;
              clearTimeout(timer);
              resolve({ proc, baseUrl: parsed.listening, info: parsed });
            }
          }
        } catch {
          // Ignore non-JSON stdout lines.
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
  return new Promise((resolve, reject) => {
    if (proc.exitCode !== null) {
      resolve(proc.exitCode);
      return;
    }
    const timer = setTimeout(() => {
      proc.kill();
      reject(new Error("Timed out waiting for soma-desktop to exit cleanly after closing stdin."));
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

function listFilesRecursive(dir) {
  const results = [];
  if (!fs.existsSync(dir)) return results;
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      results.push(...listFilesRecursive(full));
    } else {
      results.push(full);
    }
  }
  return results;
}

async function readActiveSessionId(page) {
  return page.evaluate(() => {
    const fromState = window.SomaUI?.state?.activeSessionId;
    if (fromState) return String(fromState).trim();
    const activeRow = document.querySelector("#session-list .session-item.is-active");
    const fromAttr = activeRow?.getAttribute("data-session-id");
    if (fromAttr) return fromAttr.trim();
    const pill = document.getElementById("pill-session-id");
    return pill && pill.textContent ? pill.textContent.trim() : "";
  });
}

function sessionRowLocator(page, sid) {
  const escaped = sid.replace(/\\/g, "\\\\").replace(/"/g, '\\"');
  return page
    .locator(
      `#session-list .session-item[data-session-id="${escaped}"], #session-list .session-item[title*="(${escaped})"]`
    )
    .first();
}

async function waitForZeroErrors(pageErrors, consoleErrors, stepLabel) {
  assert(
    pageErrors.length === 0,
    `${stepLabel}: unexpected pageerror(s): ${pageErrors.join(" | ")}`
  );
  assert(
    consoleErrors.length === 0,
    `${stepLabel}: unexpected console.error(s): ${consoleErrors.join(" | ")}`
  );
}

async function main() {
  const { mod: playwright, source: pwSource } = await loadPlaywright();
  const chromium = playwright.chromium;
  assert(chromium, `Playwright loaded from ${pwSource} does not expose chromium`);

  const binPath = resolveDesktopBinary();
  const tempDataDir = fs.mkdtempSync(path.join(os.tmpdir(), "axon-soma-e2e-"));
  const { server: previewServer, url: previewUrl } = await startPreviewServer();

  let serverProc = null;
  let browser = null;
  let context = null;

  try {
    const started = await startDesktopServer(binPath, tempDataDir);
    serverProc = started.proc;
    const baseUrl = started.baseUrl;
    console.log(`[INFO] Playwright: ${pwSource}`);
    console.log(`[INFO] soma-desktop: ${binPath} @ ${baseUrl}`);
    console.log(`[INFO] preview loopback server @ ${previewUrl}`);

    browser = await launchChromium(chromium);
    context = await browser.newContext({ viewport: { width: 1440, height: 920 } });
    const page = await context.newPage();

    const pageErrors = [];
    const consoleErrors = [];
    page.on("pageerror", (err) => pageErrors.push(err.message || String(err)));
    page.on("console", (msg) => {
      if (msg.type() === "error") {
        consoleErrors.push(msg.text());
      }
    });

    // Check 1: Initial load (compatible with GET / SameSite=Strict cookie auth).
    await page.goto(`${baseUrl}/`, { waitUntil: "domcontentloaded" });
    await page.locator("#welcome-hero").waitFor({ state: "visible", timeout: 10000 });
    await page.locator("#studio-input").waitFor({ state: "visible", timeout: 10000 });
    await page.waitForFunction(
      () => document.querySelectorAll("#session-list .session-item").length >= 1,
      null,
      { timeout: 10000 }
    );
    await waitForZeroErrors(pageErrors, consoleErrors, "Check 1");
    logPass(1, "首屏加载零报错，#welcome-hero、#studio-input 与默认会话可见");

    // Check 2: Left navigation switching.
    const hasNavControl = (await page.locator("#nav-control").count()) > 0;
    const hasNavChat = (await page.locator("#nav-chat").count()) > 0;

    await page.locator("#nav-tools").click();
    await page.waitForSelector("#pane-tools.is-active", { timeout: 5000 });

    await page.locator("#nav-review").click();
    await page.waitForSelector("#review-workbench-dialog[open]", { timeout: 5000 });
    await page.locator("#btn-close-review-workbench").click();
    await page.waitForFunction(
      () => !document.getElementById("review-workbench-dialog")?.open,
      null,
      { timeout: 5000 }
    );

    await page.locator("#nav-dispatch").click();
    await page.waitForSelector("#pane-dispatch.is-active", { timeout: 5000 });

    await page.locator("#nav-memory").click();
    await page.waitForSelector("#pane-memory.is-active", { timeout: 5000 });

    if (hasNavControl) {
      await page.locator("#nav-control").click();
      await page.waitForSelector("#right-drawer[data-panel-group=\"control\"]", { timeout: 5000 });
      await page.waitForSelector("#pane-tokens.is-active", { timeout: 5000 });
      const isModalSheet = await page
        .locator("#right-drawer")
        .evaluate((el) => el.classList.contains("is-modal-sheet"));
      const stageView = await page.locator("#workbench").getAttribute("data-stage-view");
      if (isModalSheet) {
        assert(stageView === "chat", `expected data-stage-view=chat for modal control sheet, got ${stageView}`);
        await page.waitForSelector("#control-drawer-backdrop", { state: "visible", timeout: 5000 });
        await page.keyboard.press("Escape");
        await page.waitForSelector("#right-drawer.is-collapsed", { state: "attached", timeout: 5000 });
      } else {
        assert(stageView === "panel", `expected data-stage-view=panel, got ${stageView}`);
      }
    } else {
      await page.locator("[data-drawer-tab=\"tokens\"]").click();
      await page.waitForSelector("#pane-tokens.is-active", { timeout: 5000 });
    }

    if (hasNavChat) {
      await page.locator("#nav-chat").click();
      await page.waitForSelector("#right-drawer.is-collapsed", { state: "attached", timeout: 5000 });
      const stageView = await page.locator("#workbench").getAttribute("data-stage-view");
      assert(stageView === "chat", `expected data-stage-view=chat, got ${stageView}`);
    } else {
      await page.locator("#btn-close-inspector").click();
      await page.waitForSelector("#right-drawer.is-collapsed", { state: "attached", timeout: 5000 });
    }
    await waitForZeroErrors(pageErrors, consoleErrors, "Check 2");
    logPass(
      2,
      `左侧导航切换正常 (variant=${hasNavControl && hasNavChat ? "full-stage" : "legacy-drawer"})`
    );

    // Check 3: Right companion sidebar (Browser / Plugins / Waiting).
    const hasCompanion = (await page.locator("#companion-sidebar").count()) > 0;
    await page.locator("#btn-toggle-inspector").click();

    if (hasCompanion) {
      await page.waitForSelector("#companion-sidebar:not(.is-collapsed)", { timeout: 5000 });
      const browserLauncher = page.locator("#btn-launcher-browser");
      const browserTab = page.locator("#tab-companion-browser");
      if ((await browserLauncher.count()) > 0 && (await browserLauncher.isVisible())) {
        await browserLauncher.click();
        await page.waitForSelector("#companion-pane-browser.is-active", { timeout: 5000 });
      } else if ((await browserTab.count()) > 0 && (await browserTab.isVisible())) {
        await browserTab.click();
        await page.waitForSelector("#companion-pane-browser.is-active", { timeout: 5000 });
      }
      await page.waitForSelector("#tab-companion-browser", { state: "visible", timeout: 5000 });
      assert(
        !(await page.locator("#tab-companion-plugins").isVisible()),
        "unopened plugins tab should stay hidden"
      );
      assert(
        !(await page.locator("#tab-companion-waiting").isVisible()),
        "unopened waiting tab should stay hidden"
      );
      const urlInput = page.locator("#companion-browser-url");
      const goBtn = page.locator("#companion-browser-form button[type=\"submit\"]");

      // Same-origin URL must be blocked by self-origin guard (T2) + X-Frame-Options (T1).
      await urlInput.fill(`${baseUrl}/health`);
      await goBtn.click();
      await page.waitForFunction(
        () => {
          const toast = document.getElementById("studio-toast");
          const frame = document.getElementById("companion-browser-frame");
          const src = frame ? frame.getAttribute("src") || "" : "";
          return (
            Boolean(toast && (toast.textContent || "").includes("禁止嵌套 Soma 自身页面")) &&
            !src.includes("/health")
          );
        },
        null,
        { timeout: 5000 }
      );

      // Valid cross-port loopback URL check.
      await urlInput.fill(previewUrl);
      await goBtn.click();
      await page.waitForFunction(
        (expected) => {
          const frame = document.getElementById("companion-browser-frame");
          return Boolean(frame && frame.getAttribute("src") === expected);
        },
        previewUrl,
        { timeout: 5000 }
      );
      const frameHandle = await page.locator("#companion-browser-frame").elementHandle();
      const frame = await frameHandle.contentFrame();
      assert(frame, "companion preview iframe did not produce a contentFrame");
      await frame.locator("h1").waitFor({ state: "visible", timeout: 5000 });
      const frameText = await frame.locator("h1").textContent();
      assert(
        frameText && frameText.includes("Local Preview OK"),
        `unexpected iframe heading: ${frameText}`
      );

      await page.locator("#tab-companion-start").click();
      await page.waitForSelector("#companion-pane-start.is-active", { timeout: 5000 });
      assert(
        await page.locator("#tab-companion-browser").isVisible(),
        "opened browser tab should remain visible on start row"
      );

      await page.locator("#btn-launcher-plugins").click();
      await page.waitForSelector("#companion-pane-plugins.is-active", { timeout: 5000 });
      await page.waitForSelector("#tab-companion-plugins", { state: "visible", timeout: 5000 });

      await page.locator("#tab-companion-start").click();
      await page.waitForSelector("#companion-pane-start.is-active", { timeout: 5000 });
      await page.locator("#btn-launcher-waiting").click();
      await page.waitForSelector("#companion-pane-waiting.is-active", { timeout: 5000 });
      await page.waitForSelector("#tab-companion-waiting", { state: "visible", timeout: 5000 });

      await page.locator("[data-close-companion-tab=\"waiting\"]").click();
      await page.waitForSelector("#tab-companion-waiting", { state: "hidden", timeout: 5000 });
      assert(
        await page.locator("#tab-companion-browser").isVisible(),
        "browser tab should remain visible after closing waiting"
      );
      assert(
        await page.locator("#tab-companion-plugins").isVisible(),
        "plugins tab should remain visible after closing waiting"
      );

      await page.locator("#btn-close-companion").click();
      await page.waitForSelector("#companion-sidebar.is-collapsed", { state: "attached", timeout: 5000 });
      await waitForZeroErrors(pageErrors, consoleErrors, "Check 3");
      logPass(3, "右侧辅助栏（浏览器/插件/等待中）展开、同源拦截与合法 loopback 预览均正常");
    } else {
      await page.waitForSelector("#right-drawer:not(.is-collapsed)", { timeout: 5000 });
      await page.locator("[data-drawer-tab=\"extensions\"]").click();
      await page.waitForSelector("#pane-extensions.is-active", { timeout: 5000 });
      await page.locator("[data-drawer-tab=\"audit\"]").click();
      await page.waitForSelector("#pane-audit.is-active", { timeout: 5000 });
      await page.locator("#btn-close-inspector").click();
      await page.waitForSelector("#right-drawer.is-collapsed", { state: "attached", timeout: 5000 });
      await waitForZeroErrors(pageErrors, consoleErrors, "Check 3");
      logPass(3, "右侧栏（legacy #right-drawer，当前提交未含 #companion-sidebar）切换正常");
    }

    // Check 4: Theme toggle + Studio / Geek TUI mode switching.
    const initialTheme = await page.evaluate(() =>
      document.documentElement.getAttribute("data-effective-theme")
    );
    await page.locator("#btn-theme-toggle").click();
    const toggledTheme = await page.evaluate(() =>
      document.documentElement.getAttribute("data-effective-theme")
    );
    assert(
      toggledTheme !== initialTheme,
      `expected theme toggle to flip from ${initialTheme}, got ${toggledTheme}`
    );
    await page.locator("#btn-theme-toggle").click();
    const restoredTheme = await page.evaluate(() =>
      document.documentElement.getAttribute("data-effective-theme")
    );
    assert(
      restoredTheme === initialTheme,
      `expected second theme toggle to restore ${initialTheme}, got ${restoredTheme}`
    );

    const initialMode = await page.evaluate(() =>
      document.documentElement.getAttribute("data-mode")
    );
    assert(initialMode === "studio", `expected initial data-mode=studio, got ${initialMode}`);

    const brandStudio = page.locator("#btn-brand-mode-studio");
    if ((await brandStudio.count()) > 0 && (await brandStudio.isVisible())) {
      await brandStudio.click();
    } else {
      await page.keyboard.press("Control+Shift+T");
    }
    await page.waitForFunction(
      () => document.documentElement.getAttribute("data-mode") === "geek_tui",
      null,
      { timeout: 5000 }
    );
    await page.locator("#geek-input").waitFor({ state: "visible", timeout: 5000 });

    const brandGeek = page.locator("#btn-brand-mode-geek");
    if ((await brandGeek.count()) > 0 && (await brandGeek.isVisible())) {
      await brandGeek.click();
    } else {
      await page.keyboard.press("Control+Shift+T");
    }
    await page.waitForFunction(
      () => document.documentElement.getAttribute("data-mode") === "studio",
      null,
      { timeout: 5000 }
    );
    await page.locator("#studio-input").waitFor({ state: "visible", timeout: 5000 });
    await waitForZeroErrors(pageErrors, consoleErrors, "Check 4");
    logPass(4, "浅色/深色主题与 Studio / Geek TUI 模式双向切换无报错");

    // Check 5: Create/switch 2 sessions, send offline dry-run preview message, verify persistence & clean exit.
    const initialSession = await readActiveSessionId(page);
    await page.locator("#btn-quick-new-chat").click();
    await page.waitForFunction(
      () => {
        const id = String(window.SomaUI?.state?.activeSessionId || "").trim();
        if (!id.startsWith("chat-")) return false;
        const activeRow = document.querySelector("#session-list .session-item.is-active");
        if (!activeRow) return false;
        const attrId = activeRow.getAttribute("data-session-id");
        const title = activeRow.getAttribute("title") || "";
        return attrId === id || title.includes(`(${id})`);
      },
      null,
      { timeout: 5000 }
    );
    const sessionA = await readActiveSessionId(page);
    // Keep a draft on sessionA so switching away does not auto-discard the empty quick session.
    await page.locator("#studio-input").fill("draft-keep-a");
    if (initialSession && initialSession !== sessionA) {
      await sessionRowLocator(page, initialSession).click();
      await page.waitForFunction(
        (expected) => String(window.SomaUI?.state?.activeSessionId || "").trim() === expected,
        initialSession,
        { timeout: 5000 }
      );
    }
    await page.waitForTimeout(40);

    await page.locator("#btn-quick-new-chat").click();
    await page.waitForFunction(
      (prev) => {
        const id = String(window.SomaUI?.state?.activeSessionId || "").trim();
        if (!id.startsWith("chat-") || id === prev) return false;
        const activeRow = document.querySelector("#session-list .session-item.is-active");
        if (!activeRow) return false;
        const attrId = activeRow.getAttribute("data-session-id");
        const title = activeRow.getAttribute("title") || "";
        return attrId === id || title.includes(`(${id})`);
      },
      sessionA,
      { timeout: 5000 }
    );
    const sessionB = await readActiveSessionId(page);
    assert(sessionA && sessionB && sessionA !== sessionB, `expected distinct sessions, got ${sessionA} / ${sessionB}`);
    await page.locator("#studio-input").fill("draft-keep-b");

    // Rapidly switch A -> B -> A.
    const itemA = sessionRowLocator(page, sessionA);
    const itemB = sessionRowLocator(page, sessionB);
    const waitActiveSession = (expected) =>
      page.waitForFunction(
        (exp) => {
          const id = String(window.SomaUI?.state?.activeSessionId || "").trim();
          if (id !== exp) return false;
          const activeRow = document.querySelector("#session-list .session-item.is-active");
          if (!activeRow) return false;
          const attrId = activeRow.getAttribute("data-session-id");
          const title = activeRow.getAttribute("title") || "";
          return attrId === exp || title.includes(`(${exp})`);
        },
        expected,
        { timeout: 5000 }
      );
    await itemA.click();
    await waitActiveSession(sessionA);
    await itemB.click();
    await waitActiveSession(sessionB);
    await itemA.click();
    await waitActiveSession(sessionA);

    // Ensure offline dry-run preview mode (never spend real API credits during E2E smoke).
    const gwInfo = await page.evaluate(async () => {
      const configuredBefore = Boolean(window.SomaUI?.state?.gateway?.configured);
      if (configuredBefore && window.SomaUI?.API?.configureGateway) {
        await window.SomaUI.API.configureGateway({ clear: true });
        if (window.SomaUI.refreshGatewayStatus) {
          await window.SomaUI.refreshGatewayStatus();
        }
      }
      return {
        configuredBefore,
        configuredAfter: Boolean(window.SomaUI?.state?.gateway?.configured),
        provider: window.SomaUI?.state?.gateway?.provider_id || null,
        allowDryRun: Boolean(window.SomaUI?.state?.allowDryRunWithoutGateway),
        bannerVisible: Boolean(
          document.getElementById("gateway-status-banner") &&
            !document.getElementById("gateway-status-banner").classList.contains("is-hidden")
        ),
      };
    });
    const bannerDryRun = page.locator("#btn-banner-dryrun");
    if ((await bannerDryRun.count()) > 0 && (await bannerDryRun.isVisible())) {
      await bannerDryRun.click();
    }
    const testMsg = "E2E smoke check message";
    await page.locator("#studio-input").fill(testMsg);
    await page.locator("#studio-input").press("Enter");

    const gwDryRun = page.locator("#btn-gw-continue-dryrun");
    if ((await gwDryRun.count()) > 0 && (await gwDryRun.isVisible())) {
      await gwDryRun.click();
    }

    try {
      await page.waitForFunction(
        (needle) => {
          const stream = document.getElementById("event-stream");
          if (!stream) return false;
          const text = stream.textContent || "";
          return text.includes(needle) && (text.includes("规划预览") || text.includes("dry_run"));
        },
        testMsg,
        { timeout: 10000 }
      );
    } catch (waitErr) {
      const diag = await page.evaluate(() => ({
        gw: window.SomaUI?.state?.gateway || null,
        allowDryRun: Boolean(window.SomaUI?.state?.allowDryRunWithoutGateway),
        activeSessionId: window.SomaUI?.state?.activeSessionId || null,
        inputVal: document.getElementById("studio-input")?.value || "",
        streamText: (document.getElementById("event-stream")?.textContent || "").slice(0, 600),
        toast: document.getElementById("studio-toast")?.textContent || "",
        dialogOpen: Boolean(document.querySelector("dialog[open]")),
      }));
      throw new Error(
        `Check 5 preview wait failed: ${waitErr.message}; initGw=${JSON.stringify(gwInfo)}; diag=${JSON.stringify(diag)}`
      );
    }

    const apiCheck = await page.evaluate(
      async ({ sid, needle }) => {
        const res = await fetch(`/v1/sessions/${encodeURIComponent(sid)}/records?limit=20`);
        if (!res.ok) return { ok: false, status: res.status };
        const data = await res.json();
        const serialized = JSON.stringify(data);
        return {
          ok: serialized.includes(needle),
          status: res.status,
          total: data.total_records ?? (Array.isArray(data.records) ? data.records.length : 0),
        };
      },
      { sid: sessionA, needle: testMsg }
    );
    assert(apiCheck.ok, `session ${sessionA} records API did not persist message: ${JSON.stringify(apiCheck)}`);

    const persistedFiles = listFilesRecursive(tempDataDir);
    assert(persistedFiles.length > 0, `expected persisted files inside ${tempDataDir}`);
    const diskMatch = persistedFiles.some((f) => {
      try {
        return fs.readFileSync(f, "utf8").includes(testMsg);
      } catch {
        return false;
      }
    });
    assert(diskMatch, `expected message persisted to disk inside ${tempDataDir}`);

    await waitForZeroErrors(pageErrors, consoleErrors, "Check 5");

    await context.close();
    context = null;
    await browser.close();
    browser = null;

    const exitCode = await stopDesktopServerCleanly(serverProc);
    serverProc = null;
    assert(exitCode === 0, `expected soma-desktop clean exit code 0, got ${exitCode}`);
    logPass(
      5,
      `多会话(${sessionA}/${sessionB})快速切换、离线预览渲染落盘(records=${apiCheck.total})及服务干净退出(code=0)`
    );
    console.log("[DONE] E2E smoke suite passed: 5/5 checks");
  } finally {
    if (context) await context.close().catch(() => {});
    if (browser) await browser.close().catch(() => {});
    if (serverProc && serverProc.exitCode === null) {
      await stopDesktopServerCleanly(serverProc).catch(() => {
        serverProc.kill();
      });
    }
    previewServer.close();
    fs.rmSync(tempDataDir, { recursive: true, force: true });
  }
}

main().catch((err) => {
  console.error(`[FAIL] ${err.message || err}`);
  process.exit(1);
});
