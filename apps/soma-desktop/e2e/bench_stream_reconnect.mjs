#!/usr/bin/env node
import { spawn, spawnSync } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(__dirname, "..", "..", "..");
const STRICT = process.argv.includes("--strict");
const ATTACHED = process.argv.includes("--attached");
const TOTAL_CHUNKS = 25;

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

function resolveCoreBin() {
  if (process.env.SOMA_CORE_BIN && fs.existsSync(process.env.SOMA_CORE_BIN)) return process.env.SOMA_CORE_BIN;
  const exe = process.platform === "win32" ? "soma-core.exe" : "soma-core";
  for (const dir of ["debug", "release"]) {
    const p = path.join(REPO_ROOT, "target", dir, exe);
    if (fs.existsSync(p)) return p;
  }
  spawnSync("cargo", ["build", "-p", "soma-core", "--bin", "soma-core", "--locked", "--offline"], {
    cwd: REPO_ROOT,
    stdio: "inherit",
  });
  return path.join(REPO_ROOT, "target", "debug", exe);
}

function startCoreBridge(coreBin, dataDir) {
  const env = { ...process.env, SOMA_DATA_DIR: dataDir };
  for (const k of Object.keys(env)) { if (/_API_KEY$/i.test(k) || /_TOKEN$/i.test(k)) delete env[k]; }
  return new Promise((resolve, reject) => {
    const proc = spawn(
      coreBin,
      ["serve", "--host", "127.0.0.1", "--port", "0", "--no-engine", "--data-dir", dataDir],
      { cwd: REPO_ROOT, env, stdio: ["pipe", "pipe", "pipe"], windowsHide: true }
    );
    let buf = "";
    const timer = setTimeout(() => { proc.kill(); reject(new Error("soma-core startup timeout")); }, 15000);
    proc.stdout.setEncoding("utf8");
    proc.stdout.on("data", (c) => {
      buf += c;
      const lines = buf.split(/\r?\n/);
      buf = lines.pop() || "";
      for (const l of lines) {
        if (!l.trim().startsWith("{")) continue;
        try {
          const p = JSON.parse(l.trim());
          if (p && p.listening) { clearTimeout(timer); resolve({ proc, baseUrl: p.listening }); }
        } catch {}
      }
    });
    proc.on("error", (e) => { clearTimeout(timer); reject(e); });
  });
}

function startDesktop(binPath, dataDir, bridgeUrl) {
  const env = { ...process.env, SOMA_DATA_DIR: dataDir };
  for (const k of Object.keys(env)) { if (/_API_KEY$/i.test(k) || /_TOKEN$/i.test(k)) delete env[k]; }
  const args = ["--no-launch", "--no-engine", "--host", "127.0.0.1", "--port", "0", "--data-dir", dataDir];
  if (bridgeUrl) args.push("--bridge-url", bridgeUrl);
  return new Promise((resolve, reject) => {
    const proc = spawn(
      binPath,
      args,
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
        try {
          const p = JSON.parse(l.trim());
          if (p && p.listening) { clearTimeout(timer); resolve({ proc, baseUrl: p.listening, token: p.auth_token || "" }); }
        } catch {}
      }
    });
    proc.on("error", (e) => { clearTimeout(timer); reject(e); });
  });
}

function startMockOpenAiSse() {
  return new Promise((resolve, reject) => {
    const server = http.createServer((req, res) => {
      if (req.method === "GET" && req.url && req.url.endsWith("/models")) {
        res.writeHead(200, { "Content-Type": "application/json" });
        res.end(JSON.stringify({ object: "list", data: [{ id: "bench-sse-model" }] }));
        return;
      }
      if (req.method === "POST" && req.url && req.url.includes("/chat/completions")) {
        let body = "";
        req.on("data", (c) => (body += c));
        req.on("end", () => {
          res.writeHead(200, {
            "Content-Type": "text/event-stream",
            "Cache-Control": "no-cache",
            Connection: "keep-alive",
          });
          let i = 0;
          const timer = setInterval(() => {
            if (i < TOTAL_CHUNKS) {
              const delta = `chunk-${String(i).padStart(2, "0")} `;
              const chunk = {
                id: "chatcmpl-bench-1",
                object: "chat.completion.chunk",
                model: "bench-sse-model",
                choices: [{ index: 0, delta: { content: delta }, finish_reason: null }],
              };
              res.write(`data: ${JSON.stringify(chunk)}\n\n`);
              i += 1;
            } else {
              clearInterval(timer);
              const done = {
                id: "chatcmpl-bench-1",
                object: "chat.completion.chunk",
                model: "bench-sse-model",
                choices: [{ index: 0, delta: {}, finish_reason: "stop" }],
                usage: { prompt_tokens: 10, completion_tokens: TOTAL_CHUNKS, total_tokens: 10 + TOTAL_CHUNKS },
              };
              res.write(`data: ${JSON.stringify(done)}\n\ndata: [DONE]\n\n`);
              res.end();
            }
          }, 40);
          res.on("close", () => clearInterval(timer));
        });
        return;
      }
      res.writeHead(404);
      res.end();
    });
    server.on("error", reject);
    server.listen(0, "127.0.0.1", () => {
      resolve({ server, url: `http://127.0.0.1:${server.address().port}/v1` });
    });
  });
}

async function readSse(url, cookie, lastEventId, maxEvents) {
  const ctrl = new AbortController();
  const headers = { Cookie: cookie };
  if (lastEventId !== null) headers["Last-Event-ID"] = String(lastEventId);
  const res = await fetch(url, { headers, signal: ctrl.signal });
  const reader = res.body.getReader();
  const dec = new TextDecoder();
  let buf = "";
  const events = [];
  const timeout = setTimeout(() => ctrl.abort(), 5000);
  try {
    while (events.length < maxEvents) {
      const { value, done } = await reader.read();
      if (done) break;
      buf += dec.decode(value, { stream: true });
      let idx;
      while ((idx = buf.indexOf("\n\n")) !== -1) {
        const block = buf.slice(0, idx);
        buf = buf.slice(idx + 2);
        let id = null;
        let data = null;
        for (const line of block.split("\n")) {
          if (line.startsWith("id:")) id = Number(line.slice(3).trim());
          else if (line.startsWith("data:")) data = line.slice(5).trim();
        }
        if (data !== null) {
          events.push({ id, data });
          if (events.length >= maxEvents) break;
        }
      }
    }
  } catch {}
  clearTimeout(timeout);
  ctrl.abort();
  return events;
}

async function main() {
  const dataDir = fs.mkdtempSync(path.join(os.tmpdir(), "soma-bench-sse-"));
  const mock = await startMockOpenAiSse();
  let coreBridge = null;
  let proc = null;
  try {
    coreBridge = ATTACHED ? await startCoreBridge(resolveCoreBin(), dataDir) : null;
    const desktop = await startDesktop(resolveBin(), dataDir, coreBridge ? coreBridge.baseUrl : null);
    proc = desktop.proc;
    const { baseUrl } = desktop;
    const bootRes = await fetch(`${baseUrl}/`);
    const cookie = (bootRes.headers.get("set-cookie") || "").split(";")[0];
    const reqJson = async (method, p, body) => {
      const r = await fetch(`${baseUrl}${p}`, {
        method,
        headers: { "Content-Type": "application/json", Cookie: cookie },
        body: body ? JSON.stringify(body) : undefined,
      });
      const json = await r.json().catch(() => ({}));
      if (!r.ok) throw new Error(`${method} ${p} failed HTTP ${r.status}: ${JSON.stringify(json)}`);
      return json;
    };
    const sid = `bench-sse-${Date.now()}`;
    await reqJson("POST", "/v1/sessions", {
      session_id: sid,
      model_id: "bench-sse-model",
      provider_id: "local-bench-sse",
      timestamp_ms: Date.now(),
    });
    await reqJson("POST", "/v1/gateway", {
      api_format: "openai_compat",
      provider_id: "local-bench-sse",
      endpoint_url: mock.url,
      default_model: "bench-sse-model",
      api_key: "bench-key-01",
    });

    const sseUrl = `${baseUrl}/v1/sessions/${encodeURIComponent(sid)}/events`;
    const firstLegPromise = readSse(sseUrl, cookie, null, 8);
    const turnPromise = reqJson("POST", `/v1/sessions/${encodeURIComponent(sid)}/turns`, {
      content: "stream reconnect benchmark",
      requested_tool_names: [],
      memory_query: null,
      dry_run: false,
      stream: true,
      timestamp_ms: Date.now(),
    });

    const firstLeg = await firstLegPromise;
    const lastId = firstLeg.reduce((m, e) => (e.id && e.id > m ? e.id : m), 0);
    // Simulate brief disconnect then resume via Last-Event-ID.
    await new Promise((r) => setTimeout(r, 120));
    const secondLegPromise = readSse(sseUrl, cookie, lastId, 60);
    await turnPromise;
    const secondLeg = await secondLegPromise;

    const all = firstLeg.concat(secondLeg);
    let resyncSeen = false;
    const seenIds = new Set();
    let duplicateCount = 0;
    const chunks = [];
    for (const ev of all) {
      if (ev.id !== null) {
        if (seenIds.has(ev.id)) duplicateCount += 1;
        seenIds.add(ev.id);
      }
      try {
        const parsed = JSON.parse(ev.data);
        if (parsed.type === "stream_resync_required") resyncSeen = true;
        if (parsed.type === "turn_delta" && typeof parsed.delta === "string") chunks.push(parsed.delta);
      } catch {}
    }
    const finalText = chunks.join("");
    let missingCount = 0;
    for (let i = 0; i < TOTAL_CHUNKS; i += 1) {
      if (!finalText.includes(`chunk-${String(i).padStart(2, "0")}`)) missingCount += 1;
    }
    const report = {
      bench: "stream_reconnect",
      mode: ATTACHED ? "attached" : "embedded",
      strict: STRICT,
      firstLegEvents: firstLeg.length,
      secondLegEvents: secondLeg.length,
      resumeCursorId: lastId,
      receivedAllChunks: missingCount === 0,
      duplicateCount,
      missingCount,
      finalTextLength: finalText.length,
      resyncSeen,
    };
    console.log(JSON.stringify(report, null, 2));
    if (STRICT && (missingCount > 0 || duplicateCount > 0)) process.exit(1);
  } finally {
    if (proc) proc.kill();
    if (coreBridge) {
      await new Promise((resolve) => {
        const killTimer = setTimeout(() => {
          try { coreBridge.proc.kill(); } catch {}
          resolve();
        }, 500);
        killTimer.unref();
        coreBridge.proc.once("exit", () => {
          clearTimeout(killTimer);
          resolve();
        });
        try { coreBridge.proc.stdin.end(); } catch {
          try { coreBridge.proc.kill(); } catch {}
          clearTimeout(killTimer);
          resolve();
        }
      });
    }
    mock.server.close();
    fs.rmSync(dataDir, { recursive: true, force: true });
  }
}

main().catch((err) => { console.error(err); process.exit(1); });
