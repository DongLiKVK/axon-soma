import http from 'node:http';
import fs from 'node:fs/promises';
import path from 'node:path';
import { pathToFileURL } from 'node:url';
import { composeDashboardHtml, buildStandaloneHtmlFile } from './build_html.mjs';

export { buildStandaloneHtmlFile };

const PACKAGE_ROOT = path.resolve(import.meta.dirname, '..');
const DEFAULT_UI_DIR = path.join(PACKAGE_ROOT, 'ui');
const DEFAULT_DEMO_FIXTURE_PATH = path.join(PACKAGE_ROOT, 'fixtures', 'demo_fixture.mjs');
const DEFAULT_ADAPTER_PATH = path.join(import.meta.dirname, 'axon_adapter.mjs');

const ALLOWED_BIND_HOSTS = new Set(['127.0.0.1', '::1', 'localhost', '[::1]']);

export const SECURITY_HEADERS = Object.freeze({
  'Content-Security-Policy':
    "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'",
  'X-Content-Type-Options': 'nosniff',
  'Referrer-Policy': 'no-referrer',
  'Cache-Control': 'no-store',
});

function normalizePort(port) {
  const num = Number(port);
  if (Number.isInteger(num) && num > 0 && num <= 65535) {
    return num;
  }
  return null;
}

/**
 * Validate the HTTP Host header against strict loopback-only values.
 */
export function isAllowedHost(hostHeader, port) {
  if (typeof hostHeader !== 'string' || hostHeader.length === 0) {
    return false;
  }
  if (/[\s\r\n]/.test(hostHeader)) {
    return false;
  }
  const normalized = hostHeader.toLowerCase();
  const baseHosts = new Set(['127.0.0.1', 'localhost', '[::1]']);
  if (baseHosts.has(normalized)) {
    return true;
  }
  const p = normalizePort(port);
  if (p !== null) {
    return (
      normalized === `127.0.0.1:${p}` ||
      normalized === `localhost:${p}` ||
      normalized === `[::1]:${p}`
    );
  }
  if (port !== undefined && port !== null) {
    return false;
  }
  const m = normalized.match(/^(127\.0\.0\.1|localhost|\[::1\]):(\d+)$/);
  if (!m) return false;
  return normalizePort(m[2]) !== null;
}

/**
 * Validate the HTTP Origin header.
 * Missing Origin is allowed (same-origin GET/HEAD).
 * When present, must match exact loopback HTTP origin for the bound port. Never wildcard.
 */
export function isAllowedOrigin(originHeader, port) {
  if (originHeader === undefined || originHeader === null || originHeader === '') {
    return true;
  }
  if (typeof originHeader !== 'string' || /[\s\r\n]/.test(originHeader)) {
    return false;
  }
  const normalized = originHeader.toLowerCase();
  const p = normalizePort(port);
  if (p !== null) {
    const allowed = new Set([
      `http://127.0.0.1:${p}`,
      `http://localhost:${p}`,
      `http://[::1]:${p}`,
    ]);
    if (p === 80) {
      allowed.add('http://127.0.0.1');
      allowed.add('http://localhost');
      allowed.add('http://[::1]');
    }
    return allowed.has(normalized);
  }
  if (port !== undefined && port !== null) {
    return false;
  }
  const m = normalized.match(/^http:\/\/(127\.0\.0\.1|localhost|\[::1\])(?::(\d+))?$/);
  if (!m) return false;
  return m[2] === undefined ? true : normalizePort(m[2]) !== null;
}

function normalizeBindHost(host) {
  if (typeof host !== 'string' || !ALLOWED_BIND_HOSTS.has(host.toLowerCase())) {
    throw new Error(
      `Refusing to bind to non-loopback host "${String(host)}". Only 127.0.0.1, ::1, or localhost are allowed.`,
    );
  }
  const lower = host.toLowerCase();
  return lower === '[::1]' ? '::1' : lower;
}

function formatHostForUrl(host) {
  return host.includes(':') ? `[${host}]` : host;
}

function createFallbackAdapter() {
  const listeners = new Set();
  const baseSnapshot = {
    schemaVersion: 1,
    mode: 'live',
    connectionState: 'disconnected',
    seq: 0,
    lastSyncAtMs: null,
    lastBusinessProgressAtMs: null,
    chapters: [],
    sessions: [],
    runs: [],
  };
  return {
    connectionState: 'disconnected',
    seq: 0,
    lastSyncAtMs: null,
    lastBusinessProgressAtMs: null,
    getSnapshot() {
      return structuredClone(baseSnapshot);
    },
    getEventsSince(sinceSeq = 0) {
      return {
        resyncRequired: Number(sinceSeq) > 0,
        latestSeq: 0,
        events: [],
        snapshot: structuredClone(baseSnapshot),
      };
    },
    subscribe(fn) {
      listeners.add(fn);
      return () => {
        listeners.delete(fn);
      };
    },
    getEvidenceArtifact() {
      return null;
    },
  };
}

async function createDefaultAdapter({ axonBaseUrl, dataDir }) {
  try {
    const mod = await import(pathToFileURL(DEFAULT_ADAPTER_PATH).href);
    if (typeof mod.createAxonAdapter === 'function') {
      return mod.createAxonAdapter({ axonBaseUrl, dataDir });
    }
    if (typeof mod.AxonAdapter === 'function') {
      return new mod.AxonAdapter({ axonBaseUrl, dataDir });
    }
    if (typeof mod.default === 'function') {
      return mod.default({ axonBaseUrl, dataDir });
    }
  } catch {
    return createFallbackAdapter();
  }
  return createFallbackAdapter();
}

async function loadDemoSnapshotFromFixture() {
  try {
    const mod = await import(pathToFileURL(DEFAULT_DEMO_FIXTURE_PATH).href);
    if (typeof mod.createDemoProjection === 'function') {
      return structuredClone(await mod.createDemoProjection());
    }
    if (typeof mod.createDemoSnapshot === 'function') {
      return structuredClone(await mod.createDemoSnapshot());
    }
    if (typeof mod.getDemoSnapshot === 'function') {
      return structuredClone(await mod.getDemoSnapshot());
    }
    if (typeof mod.buildDemoSnapshot === 'function') {
      return structuredClone(await mod.buildDemoSnapshot());
    }
    if (mod.DEMO_SNAPSHOT && typeof mod.DEMO_SNAPSHOT === 'object') {
      return structuredClone(mod.DEMO_SNAPSHOT);
    }
    if (typeof mod.default === 'function') {
      return structuredClone(await mod.default());
    }
    if (mod.default && typeof mod.default === 'object') {
      return structuredClone(mod.default);
    }
  } catch {
    return {
      mode: 'demo',
      isolated: true,
      seq: 0,
      chapters: [],
      sessions: [],
      runs: [],
    };
  }
  return {
    mode: 'demo',
    isolated: true,
    seq: 0,
    chapters: [],
    sessions: [],
    runs: [],
  };
}

function parseEvidenceIdFromRawUrl(rawUrl) {
  const pathOnly = String(rawUrl || '').split('?')[0];
  const prefix = '/api/evidence/';
  if (!pathOnly.startsWith(prefix)) {
    return { matched: false, valid: false, id: '' };
  }
  const rawId = pathOnly.slice(prefix.length);
  if (!rawId) {
    return { matched: true, valid: false, id: '' };
  }
  // Reject traversal/separator encodings before decoding.
  if (
    rawId.includes('..') ||
    rawId.includes('/') ||
    rawId.includes('\\') ||
    rawId.includes('\0') ||
    /%2e/i.test(rawId) ||
    /%2f/i.test(rawId) ||
    /%5c/i.test(rawId) ||
    /%00/i.test(rawId)
  ) {
    return { matched: true, valid: false, id: '' };
  }
  let decoded;
  try {
    decoded = decodeURIComponent(rawId);
  } catch {
    return { matched: true, valid: false, id: '' };
  }
  if (
    !decoded ||
    decoded === '.' ||
    decoded === '..' ||
    decoded.includes('..') ||
    decoded.includes('/') ||
    decoded.includes('\\') ||
    decoded.includes('\0')
  ) {
    return { matched: true, valid: false, id: '' };
  }
  return { matched: true, valid: true, id: decoded };
}

async function atomicWriteJson(filePath, data) {
  const resolved = path.resolve(filePath);
  const dir = path.dirname(resolved);
  await fs.mkdir(dir, { recursive: true });
  const tmpPath = path.join(
    dir,
    `.${path.basename(resolved)}.tmp.${process.pid}.${Date.now()}.${Math.random().toString(16).slice(2, 8)}`,
  );
  try {
    await fs.writeFile(tmpPath, `${JSON.stringify(data, null, 2)}\n`, 'utf8');
    await fs.rename(tmpPath, resolved);
  } catch (err) {
    await fs.rm(tmpPath, { force: true }).catch(() => {});
    throw err;
  }
}

function buildResponseHeaders(extraHeaders = {}, originHeader = undefined) {
  const headers = {
    ...SECURITY_HEADERS,
    ...extraHeaders,
  };
  if (originHeader) {
    headers['Access-Control-Allow-Origin'] = originHeader;
    headers.Vary = 'Origin';
  }
  return headers;
}

function sendJson(req, res, statusCode, payload, extraHeaders = {}, originHeader = undefined) {
  const body = JSON.stringify(payload);
  const headers = buildResponseHeaders(
    {
      'Content-Type': 'application/json; charset=utf-8',
      'Content-Length': String(Buffer.byteLength(body, 'utf8')),
      ...extraHeaders,
    },
    originHeader,
  );
  res.writeHead(statusCode, headers);
  if (req.method === 'HEAD') {
    res.end();
    return;
  }
  res.end(body);
}

function sendText(req, res, statusCode, contentType, text, extraHeaders = {}, originHeader = undefined) {
  const body = Buffer.from(text, 'utf8');
  const headers = buildResponseHeaders(
    {
      'Content-Type': contentType,
      'Content-Length': String(body.byteLength),
      ...extraHeaders,
    },
    originHeader,
  );
  res.writeHead(statusCode, headers);
  if (req.method === 'HEAD') {
    res.end();
    return;
  }
  res.end(body);
}

function subscribeAdapter(adapter, listener) {
  if (!adapter) {
    return () => {};
  }
  if (typeof adapter.subscribe === 'function') {
    const unsub = adapter.subscribe(listener);
    return typeof unsub === 'function' ? unsub : () => {};
  }
  if (typeof adapter.on === 'function') {
    adapter.on('update', listener);
    return () => {
      if (typeof adapter.off === 'function') {
        adapter.off('update', listener);
      } else if (typeof adapter.removeListener === 'function') {
        adapter.removeListener('update', listener);
      }
    };
  }
  return () => {};
}

export function createDashboardServer({
  host = '127.0.0.1',
  port = 0,
  mode = 'live',
  dataDir = '',
  sourceHtmlPath = '',
  axonBaseUrl = 'http://127.0.0.1:4771',
  adapter = null,
  demoSnapshotProvider = null,
  heartbeatIntervalMs = 15000,
} = {}) {
  const bindHost = normalizeBindHost(host);
  const requestedPort = Number.isInteger(Number(port)) && Number(port) >= 0 ? Number(port) : 0;
  const heartbeatMs = Math.max(100, Number(heartbeatIntervalMs) || 15000);

  let activeAdapter = adapter;
  let ownsAdapter = false;
  let unsubscribeFromAdapter = null;
  let boundHost = bindHost;
  let boundPort = requestedPort;
  let cachedSourceHtml = null;
  let heartbeatTimer = null;
  let pidFilePath = '';
  let started = false;
  let stopping = false;

  const sseClients = new Set();

  async function ensureAdapter() {
    if (!activeAdapter) {
      if (mode === 'demo') {
        const snap =
          typeof demoSnapshotProvider === 'function'
            ? structuredClone(await demoSnapshotProvider())
            : await loadDemoSnapshotFromFixture();
        const listeners = new Set();
        activeAdapter = {
          connectionState: 'demo',
          seq: 1,
          lastSyncAtMs: snap?.lastSyncAtMs ?? null,
          lastBusinessProgressAtMs: snap?.lastBusinessProgressAtMs ?? null,
          getSnapshot() {
            return structuredClone(snap);
          },
          getEventsSince(sinceSeq = 0) {
            if (Number(sinceSeq) >= 1) {
              return { resyncRequired: true, latestSeq: 1, events: [], snapshot: structuredClone(snap) };
            }
            return {
              resyncRequired: false,
              latestSeq: 1,
              events: [{ seq: 1, type: 'snapshot', snapshot: structuredClone(snap) }],
            };
          },
          subscribe(fn) {
            listeners.add(fn);
            return () => listeners.delete(fn);
          },
          getEvidenceArtifact() {
            return null;
          },
        };
      } else {
        activeAdapter = await createDefaultAdapter({ axonBaseUrl, dataDir });
        ownsAdapter = true;
      }
    }
    if (!unsubscribeFromAdapter) {
      unsubscribeFromAdapter = subscribeAdapter(activeAdapter, (event) => {
        broadcastSseUpdate(event);
      });
    }
    return activeAdapter;
  }

  async function getCachedSourceHtml() {
    if (cachedSourceHtml !== null) {
      return cachedSourceHtml;
    }
    if (!sourceHtmlPath) {
      cachedSourceHtml = '';
      return cachedSourceHtml;
    }
    try {
      cachedSourceHtml = await fs.readFile(sourceHtmlPath, 'utf8');
    } catch (err) {
      if (err && err.code === 'ENOENT') {
        cachedSourceHtml = '';
      } else {
        throw err;
      }
    }
    return cachedSourceHtml;
  }

  function writeSseChunk(res, chunk) {
    if (res.writableEnded || res.destroyed) {
      sseClients.delete(res);
      return;
    }
    try {
      res.write(chunk);
    } catch {
      sseClients.delete(res);
    }
  }

  function broadcastSseUpdate(event) {
    if (sseClients.size === 0) {
      return;
    }
    const seq = event && (event.seq ?? event.id);
    const idLine = seq !== undefined && seq !== null ? `id: ${seq}\n` : '';
    const frame = `event: update\n${idLine}data: ${JSON.stringify(event)}\n\n`;
    for (const client of sseClients) {
      writeSseChunk(client, frame);
    }
  }

  function sendHeartbeats() {
    if (sseClients.size === 0) {
      return;
    }
    const frame = `: heartbeat ${Date.now()}\n\n`;
    for (const client of sseClients) {
      writeSseChunk(client, frame);
    }
  }

  async function readHealthSnapshot() {
    const currentAdapter = await ensureAdapter();
    let healthInfo = null;
    if (typeof currentAdapter.getHealth === 'function') {
      healthInfo = await currentAdapter.getHealth();
    }
    let snapshot = null;
    if (!healthInfo && typeof currentAdapter.getSnapshot === 'function') {
      snapshot = await currentAdapter.getSnapshot({});
    }
    const source = healthInfo || snapshot || currentAdapter || {};
    return {
      ok: true,
      pid: process.pid,
      host: boundHost,
      port: boundPort,
      connectionState:
        source.connectionState ?? currentAdapter.connectionState ?? 'unknown',
      seq: Number(source.seq ?? currentAdapter.seq ?? 0),
      lastSyncAtMs:
        source.lastSyncAtMs ?? currentAdapter.lastSyncAtMs ?? null,
      lastBusinessProgressAtMs:
        source.lastBusinessProgressAtMs ?? currentAdapter.lastBusinessProgressAtMs ?? null,
      subscriberCount: sseClients.size,
      mode: 'live',
    };
  }

  async function handleSseRequest(req, res, url, originHeader) {
    const currentAdapter = await ensureAdapter();
    const sseHeaders = buildResponseHeaders(
      {
        'Content-Type': 'text/event-stream; charset=utf-8',
        'Cache-Control': 'no-cache, no-store, no-transform',
        Connection: 'keep-alive',
        'X-Accel-Buffering': 'no',
      },
      originHeader,
    );

    res.writeHead(200, sseHeaders);
    if (req.method === 'HEAD') {
      res.end();
      return;
    }
    if (typeof res.flushHeaders === 'function') {
      res.flushHeaders();
    }

    const lastEventIdHeader = req.headers['last-event-id'];
    const querySince = url.searchParams.get('since');
    const rawSince =
      typeof lastEventIdHeader === 'string' && lastEventIdHeader.trim() !== ''
        ? lastEventIdHeader.trim()
        : querySince !== null && querySince.trim() !== ''
          ? querySince.trim()
          : null;

    sseClients.add(res);
    const cleanup = () => {
      sseClients.delete(res);
    };
    req.on('close', cleanup);
    res.on('close', cleanup);
    res.on('error', cleanup);

    if (rawSince !== null) {
      const sinceSeq = Number.parseInt(rawSince, 10);
      const safeSince = Number.isFinite(sinceSeq) && sinceSeq >= 0 ? sinceSeq : 0;
      const replay =
        typeof currentAdapter.getEventsSince === 'function'
          ? await currentAdapter.getEventsSince(safeSince)
          : { resyncRequired: true, latestSeq: 0, events: [] };

      if (replay && replay.resyncRequired) {
        const fullSnapshot =
          replay.snapshot ??
          (typeof currentAdapter.getSnapshot === 'function'
            ? await currentAdapter.getSnapshot({})
            : {});
        const latestSeq = replay.latestSeq ?? fullSnapshot?.seq ?? 0;
        writeSseChunk(
          res,
          `event: resync\nid: ${latestSeq}\ndata: ${JSON.stringify(fullSnapshot)}\n\n`,
        );
      } else {
        const events = Array.isArray(replay?.events) ? replay.events : [];
        for (const ev of events) {
          const seq = ev && (ev.seq ?? ev.id);
          const idLine = seq !== undefined && seq !== null ? `id: ${seq}\n` : '';
          writeSseChunk(res, `event: update\n${idLine}data: ${JSON.stringify(ev)}\n\n`);
        }
      }
    } else {
      const initialSnapshot =
        typeof currentAdapter.getSnapshot === 'function'
          ? await currentAdapter.getSnapshot({})
          : {};
      const seq = initialSnapshot?.seq ?? 0;
      writeSseChunk(
        res,
        `event: snapshot\nid: ${seq}\ndata: ${JSON.stringify(initialSnapshot)}\n\n`,
      );
    }
  }

  async function handleAssetRequest(req, res, filename, contentType, originHeader) {
    const assetPath = path.join(DEFAULT_UI_DIR, filename);
    try {
      const content = await fs.readFile(assetPath, 'utf8');
      sendText(req, res, 200, contentType, content, {}, originHeader);
    } catch (err) {
      if (err && err.code === 'ENOENT') {
        sendJson(req, res, 404, { error: 'asset_not_found' }, {}, originHeader);
        return;
      }
      throw err;
    }
  }

  async function handleRequest(req, res) {
    const addr = server.address();
    const listenedPort = addr && typeof addr === 'object' ? addr.port : 0;
    const activePort = boundPort || listenedPort || requestedPort;
    const hostHeader = req.headers.host;
    if (!isAllowedHost(hostHeader, activePort)) {
      sendJson(req, res, 403, { error: 'forbidden_host' });
      return;
    }

    const originHeader = typeof req.headers.origin === 'string' ? req.headers.origin : undefined;
    if (!isAllowedOrigin(originHeader, activePort)) {
      sendJson(req, res, 403, { error: 'forbidden_origin' });
      return;
    }

    const validOrigin = originHeader && isAllowedOrigin(originHeader, activePort) ? originHeader : undefined;

    if (req.method !== 'GET' && req.method !== 'HEAD') {
      sendJson(
        req,
        res,
        405,
        { error: 'method_not_allowed' },
        { Allow: 'GET, HEAD' },
        validOrigin,
      );
      return;
    }

    // Check raw /api/evidence/:id BEFORE URL normalization can collapse "..".
    const rawEvidence = parseEvidenceIdFromRawUrl(req.url);
    if (rawEvidence.matched) {
      if (!rawEvidence.valid) {
        sendJson(req, res, 400, { error: 'invalid_evidence_id' }, {}, validOrigin);
        return;
      }
      const currentAdapter = await ensureAdapter();
      const artifact =
        typeof currentAdapter.getEvidenceArtifact === 'function'
          ? await currentAdapter.getEvidenceArtifact(rawEvidence.id)
          : null;
      if (artifact === null || artifact === undefined) {
        sendJson(req, res, 404, { error: 'evidence_not_found' }, {}, validOrigin);
        return;
      }
      sendJson(req, res, 200, artifact, {}, validOrigin);
      return;
    }

    let url;
    try {
      url = new URL(req.url || '/', `http://127.0.0.1:${activePort || 80}`);
    } catch {
      sendJson(req, res, 400, { error: 'invalid_url' }, {}, validOrigin);
      return;
    }

    const pathname = url.pathname;

    if (pathname === '/') {
      const [sourceHtml, currentAdapter] = await Promise.all([
        getCachedSourceHtml(),
        ensureAdapter(),
      ]);
      const embeddedSnapshot =
        typeof currentAdapter.getSnapshot === 'function'
          ? await currentAdapter.getSnapshot({})
          : {};
      const html = composeDashboardHtml({
        sourceHtml,
        mode: 'live',
        embeddedSnapshot,
        demoSnapshot: null,
        cssText: '',
        jsText: '',
        apiBaseUrl: '',
      });
      sendText(req, res, 200, 'text/html; charset=utf-8', html, {}, validOrigin);
      return;
    }

    if (pathname === '/assets/dashboard.css') {
      await handleAssetRequest(req, res, 'dashboard.css', 'text/css; charset=utf-8', validOrigin);
      return;
    }

    if (pathname === '/assets/dashboard.js') {
      await handleAssetRequest(
        req,
        res,
        'dashboard.js',
        'text/javascript; charset=utf-8',
        validOrigin,
      );
      return;
    }

    if (pathname === '/api/health') {
      const health = await readHealthSnapshot();
      sendJson(req, res, 200, health, {}, validOrigin);
      return;
    }

    if (pathname === '/api/snapshot') {
      const currentAdapter = await ensureAdapter();
      const sessionId = url.searchParams.get('sessionId') || undefined;
      const runId = url.searchParams.get('runId') || undefined;
      const snapshot =
        typeof currentAdapter.getSnapshot === 'function'
          ? await currentAdapter.getSnapshot({ sessionId, runId })
          : {};
      sendJson(req, res, 200, snapshot, {}, validOrigin);
      return;
    }

    if (pathname === '/api/demo') {
      const demoSnapshot =
        typeof demoSnapshotProvider === 'function'
          ? structuredClone(await demoSnapshotProvider())
          : await loadDemoSnapshotFromFixture();
      sendJson(req, res, 200, demoSnapshot, {}, validOrigin);
      return;
    }

    if (pathname === '/api/events') {
      await handleSseRequest(req, res, url, validOrigin);
      return;
    }

    sendJson(req, res, 404, { error: 'not_found' }, {}, validOrigin);
  }

  const server = http.createServer((req, res) => {
    Promise.resolve(handleRequest(req, res)).catch((err) => {
      if (res.headersSent) {
        if (!res.writableEnded) {
          res.end();
        }
        return;
      }
      sendJson(req, res, 500, {
        error: 'internal_server_error',
        message: err instanceof Error ? err.message : 'Unexpected error',
      });
    });
  });

  const onSignal = () => {
    void stop();
  };

  async function start() {
    if (started) {
      return {
        host: boundHost,
        port: boundPort,
        url: `http://${formatHostForUrl(boundHost)}:${boundPort}`,
        pidFile: pidFilePath,
      };
    }

    const currentAdapter = await ensureAdapter();
    if (ownsAdapter && typeof currentAdapter.start === 'function') {
      await currentAdapter.start();
    }

    await new Promise((resolve, reject) => {
      const onError = (err) => {
        server.off('listening', onListening);
        reject(err);
      };
      const onListening = () => {
        server.off('error', onError);
        resolve();
      };
      server.once('error', onError);
      server.once('listening', onListening);
      server.listen(requestedPort, bindHost);
    });

    const address = server.address();
    if (address && typeof address === 'object') {
      boundHost = address.address || bindHost;
      boundPort = address.port;
    }
    started = true;
    stopping = false;

    heartbeatTimer = setInterval(sendHeartbeats, heartbeatMs);
    if (typeof heartbeatTimer.unref === 'function') {
      heartbeatTimer.unref();
    }

    if (dataDir) {
      pidFilePath = path.join(path.resolve(dataDir), 'server.pid');
      await atomicWriteJson(pidFilePath, {
        pid: process.pid,
        host: boundHost,
        port: boundPort,
        startedAtMs: Date.now(),
      });
    }

    process.on('SIGINT', onSignal);
    process.on('SIGTERM', onSignal);

    return {
      host: boundHost,
      port: boundPort,
      url: `http://${formatHostForUrl(boundHost)}:${boundPort}`,
      pidFile: pidFilePath,
    };
  }

  async function stop() {
    if (!started || stopping) {
      return;
    }
    stopping = true;

    process.off('SIGINT', onSignal);
    process.off('SIGTERM', onSignal);

    if (heartbeatTimer) {
      clearInterval(heartbeatTimer);
      heartbeatTimer = null;
    }

    if (unsubscribeFromAdapter) {
      try {
        unsubscribeFromAdapter();
      } catch {
        // Ignore unsubscribe errors during shutdown.
      }
      unsubscribeFromAdapter = null;
    }

    for (const client of sseClients) {
      try {
        client.end();
      } catch {
        // Ignore closed socket errors.
      }
    }
    sseClients.clear();

    await new Promise((resolve) => {
      server.close(() => resolve());
      if (typeof server.closeIdleConnections === 'function') {
        server.closeIdleConnections();
      }
      if (typeof server.closeAllConnections === 'function') {
        server.closeAllConnections();
      }
    });

    if (ownsAdapter && activeAdapter && typeof activeAdapter.stop === 'function') {
      await Promise.resolve(activeAdapter.stop()).catch(() => {});
    }

    if (pidFilePath) {
      await fs.rm(pidFilePath, { force: true }).catch(() => {});
      pidFilePath = '';
    }

    started = false;
    stopping = false;
  }

  return {
    server,
    start,
    stop,
    getAddress() {
      return {
        host: boundHost,
        port: boundPort,
        url: boundPort ? `http://${formatHostForUrl(boundHost)}:${boundPort}` : '',
      };
    },
    getHealth: readHealthSnapshot,
    getSubscriberCount() {
      return sseClients.size;
    },
  };
}

export const createServer = createDashboardServer;

function parseCliArgs(argv) {
  const args = {
    host: '127.0.0.1',
    port: 0,
    dataDir: '',
    sourceHtmlPath: '',
    axonBaseUrl: 'http://127.0.0.1:4771',
    help: false,
  };

  for (let i = 0; i < argv.length; i += 1) {
    const token = argv[i];
    if (token === '--help' || token === '-h') {
      args.help = true;
      continue;
    }
    const eqIdx = token.indexOf('=');
    const flag = eqIdx >= 0 ? token.slice(0, eqIdx) : token;
    const nextVal = () => {
      if (eqIdx >= 0) {
        return token.slice(eqIdx + 1);
      }
      i += 1;
      return argv[i] ?? '';
    };

    switch (flag) {
      case '--host':
        args.host = nextVal() || '127.0.0.1';
        break;
      case '--port':
        args.port = Number.parseInt(nextVal(), 10) || 0;
        break;
      case '--data-dir':
        args.dataDir = nextVal();
        break;
      case '--source-html':
        args.sourceHtmlPath = nextVal();
        break;
      case '--axon-url':
        args.axonBaseUrl = nextVal() || 'http://127.0.0.1:4771';
        break;
      default:
        break;
    }
  }

  return args;
}

const isDirectRun =
  typeof process.argv[1] === 'string' &&
  pathToFileURL(path.resolve(process.argv[1])).href === import.meta.url;

if (isDirectRun) {
  const cli = parseCliArgs(process.argv.slice(2));
  if (cli.help) {
    process.stderr.write(
      'Usage: node server.mjs [--host 127.0.0.1] [--port 0] [--data-dir <dir>] [--source-html <path>] [--axon-url http://127.0.0.1:4771]\n',
    );
    process.exitCode = 0;
  } else {
    const dashboard = createDashboardServer(cli);
    dashboard
      .start()
      .then((info) => {
        process.stdout.write(`${JSON.stringify({ ok: true, ...info, pid: process.pid })}\n`);
      })
      .catch((err) => {
        process.stderr.write(`server error: ${err instanceof Error ? err.message : String(err)}\n`);
        process.exitCode = 1;
      });
  }
}
