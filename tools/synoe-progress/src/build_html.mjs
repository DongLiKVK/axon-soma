import fs from 'node:fs/promises';
import path from 'node:path';
import { pathToFileURL } from 'node:url';

const PACKAGE_ROOT = path.resolve(import.meta.dirname, '..');
const DEFAULT_UI_DIR = path.join(PACKAGE_ROOT, 'ui');
const DEFAULT_DEMO_FIXTURE_PATH = path.join(PACKAGE_ROOT, 'fixtures', 'demo_fixture.mjs');

const FALLBACK_CHAPTER_TITLES = [
  '版本总览',
  '架构目标与边界',
  '核心运行时设计',
  '调度与任务编排',
  '状态机与一致性',
  '存储与持久化模型',
  '事件总线与流式同步',
  '插件与扩展机制',
  '协议与接口契约',
  '可观测性与遥测',
  '错误处理与恢复',
  '性能与容量规划',
  '安全模型与隔离',
  '权限与访问控制',
  '测试与验证矩阵',
  '部署与运维规范',
  '升级与兼容性策略',
  '客户端与交互层',
  '数据治理与审计',
  '风险清单与缓解',
  '实施路线图',
  '附录与验收标准',
];

const FALLBACK_V11_STYLE = `
:root {
  --v11-bg: #07191d;
  --v11-surface: #0c262c;
  --v11-border: #16444e;
  --v11-accent: #1ea896;
  --v11-text: #e4f3f2;
  --v11-muted: #8fb8b5;
}
.v11-doc-shell {
  display: grid;
  grid-template-columns: 260px minmax(0, 1fr);
  gap: 24px;
  color: var(--v11-text);
  background: var(--v11-bg);
}
.v11-doc-shell nav {
  background: var(--v11-surface);
  border: 1px solid var(--v11-border);
  border-radius: 10px;
  padding: 16px;
}
.v11-doc-shell nav ul {
  list-style: none;
  margin: 0;
  padding: 0;
}
.v11-doc-shell nav a {
  color: var(--v11-accent);
  text-decoration: none;
}
.v11-doc-shell article {
  background: var(--v11-surface);
  border: 1px solid var(--v11-border);
  border-radius: 10px;
  padding: 24px;
}
`.trim();

function buildFallbackV11Document() {
  const navItems = FALLBACK_CHAPTER_TITLES.map(
    (label, idx) => `<li><a href="#sec${idx}">第 ${idx} 章 · ${label}</a></li>`,
  ).join('\n');

  const sections = FALLBACK_CHAPTER_TITLES.map((label, idx) => {
    if (idx === 0) {
      return [
        `<section id="sec0">`,
        `<h1>Synoe V1.1 · ${label}</h1>`,
        `<p>Synoe V1.1 方案设计文档默认占位骨架（未提供原始 V1.1 HTML 时自动生成）。</p>`,
        `</section>`,
      ].join('\n');
    }
    return [
      `<section id="sec${idx}">`,
      `<h2>第 ${idx} 章 · ${label}</h2>`,
      `<p>章节 #sec${idx} 内容占位。</p>`,
      `</section>`,
    ].join('\n');
  }).join('\n');

  return {
    title: 'Synoe V1.1 方案设计文档',
    originalStyle: FALLBACK_V11_STYLE,
    navHtml: `<nav class="v11-nav" aria-label="Synoe V1.1 目录">\n<h2>Synoe V1.1 目录</h2>\n<ul>\n${navItems}\n</ul>\n</nav>`,
    articleHtml: `<article class="v11-article">\n${sections}\n</article>`,
  };
}

/**
 * Extract the first balanced HTML element matching `tagName` (case-insensitive).
 * Returns the full matched element string or `''` if not found.
 */
function extractBalancedTag(html, tagName) {
  const openRe = new RegExp(`<${tagName}\\b[^>]*>`, 'ig');
  const firstOpen = openRe.exec(html);
  if (!firstOpen) {
    return '';
  }

  const startIndex = firstOpen.index;
  const tokenRe = new RegExp(`<(\\/)?${tagName}\\b[^>]*>`, 'ig');
  tokenRe.lastIndex = startIndex;

  let depth = 0;
  let match;
  while ((match = tokenRe.exec(html)) !== null) {
    const isClosing = Boolean(match[1]);
    const isSelfClosing = !isClosing && match[0].endsWith('/>');
    if (isSelfClosing) {
      if (depth === 0) {
        return html.slice(startIndex, tokenRe.lastIndex);
      }
      continue;
    }
    if (isClosing) {
      depth -= 1;
      if (depth <= 0) {
        return html.slice(startIndex, tokenRe.lastIndex);
      }
    } else {
      depth += 1;
    }
  }

  return html.slice(startIndex);
}

function stripScriptTags(html) {
  return html.replace(/<script\b[^>]*>[\s\S]*?<\/script>/gi, '');
}

function escapeHtmlAttr(value) {
  return String(value ?? '')
    .replace(/&/g, '&amp;')
    .replace(/"/g, '&quot;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;');
}

function escapeStyleContent(cssText) {
  return String(cssText ?? '').replace(/<\/(style)/gi, '<\\/$1');
}

function escapeScriptContent(jsText) {
  return String(jsText ?? '').replace(/<\/(script)/gi, '<\\/$1');
}

/**
 * Extract V1.1 document parts from the original V1.1 HTML string.
 * Falls back to a minimal V1.1 skeleton containing #sec0..#sec21 when empty/missing.
 */
export function extractV11Document(sourceHtml) {
  if (typeof sourceHtml !== 'string' || sourceHtml.trim().length === 0) {
    return buildFallbackV11Document();
  }

  const fallback = buildFallbackV11Document();

  const titleMatch = sourceHtml.match(/<title\b[^>]*>([\s\S]*?)<\/title>/i);
  const title = titleMatch
    ? titleMatch[1].replace(/<[^>]+>/g, '').replace(/\s+/g, ' ').trim() || fallback.title
    : fallback.title;

  const styleChunks = [];
  const styleRe = /<style\b[^>]*>([\s\S]*?)<\/style>/gi;
  let styleMatch;
  while ((styleMatch = styleRe.exec(sourceHtml)) !== null) {
    const css = styleMatch[1].trim();
    if (css) {
      styleChunks.push(css);
    }
  }
  const originalStyle = styleChunks.length > 0 ? styleChunks.join('\n\n') : fallback.originalStyle;

  const rawNav = extractBalancedTag(sourceHtml, 'nav');
  const navHtml = rawNav ? stripScriptTags(rawNav).trim() : fallback.navHtml;

  let rawArticle = extractBalancedTag(sourceHtml, 'article');
  if (!rawArticle) {
    const rawMain = extractBalancedTag(sourceHtml, 'main');
    if (rawMain) {
      rawArticle = `<article class="v11-article">${rawMain}</article>`;
    } else {
      const bodyMatch = sourceHtml.match(/<body\b[^>]*>([\s\S]*?)<\/body>/i);
      if (bodyMatch) {
        let bodyInner = stripScriptTags(bodyMatch[1]);
        if (rawNav) {
          bodyInner = bodyInner.replace(rawNav, '');
        }
        bodyInner = bodyInner.trim();
        if (bodyInner) {
          rawArticle = `<article class="v11-article">${bodyInner}</article>`;
        }
      }
    }
  }
  const articleHtml = rawArticle ? stripScriptTags(rawArticle).trim() : fallback.articleHtml;

  return {
    title,
    originalStyle,
    navHtml,
    articleHtml,
  };
}

/**
 * Safely serialize JSON for embedding inside a <script type="application/json"> tag.
 */
export function escapeJsonForScriptTag(obj) {
  const json = JSON.stringify(obj === undefined ? null : obj);
  return json
    .replace(/</g, '\\u003c')
    .replace(/>/g, '\\u003e')
    .replace(/&/g, '\\u0026')
    .replace(/\u2028/g, '\\u2028')
    .replace(/\u2029/g, '\\u2029');
}

/**
 * Compose a complete HTML5 dashboard document embedding the V1.1 reference view,
 * initial/demo JSON snapshots, CSS, and JS for either live or offline mode.
 */
export function composeDashboardHtml({
  sourceHtml = '',
  mode = 'live',
  embeddedSnapshot = null,
  demoSnapshot = null,
  cssText = '',
  jsText = '',
  apiBaseUrl = '',
} = {}) {
  const safeMode = mode === 'offline' ? 'offline' : 'live';
  const normalizedApiBase = typeof apiBaseUrl === 'string' ? apiBaseUrl.replace(/\/+$/, '') : '';
  const { originalStyle, navHtml, articleHtml } = extractV11Document(sourceHtml);

  const dashboardStyleTag =
    safeMode === 'offline' || Boolean(cssText)
      ? `<style id="synoe-dashboard-style">\n${escapeStyleContent(cssText)}\n</style>`
      : `<link rel="stylesheet" href="${escapeHtmlAttr(`${normalizedApiBase}/assets/dashboard.css`)}">`;

  const initialSnapshotPayload =
    embeddedSnapshot && typeof embeddedSnapshot === 'object' ? embeddedSnapshot : {};
  const demoSnapshotPayload =
    demoSnapshot && typeof demoSnapshot === 'object' ? demoSnapshot : null;

  const scriptTag =
    safeMode === 'offline' && Boolean(jsText)
      ? `<script type="module">\n${escapeScriptContent(jsText)}\n</script>`
      : `<script type="module" src="${escapeHtmlAttr(`${normalizedApiBase}/assets/dashboard.js`)}"></script>`;

  return [
    '<!doctype html>',
    '<html lang="zh-CN">',
    '<head>',
    '<meta charset="utf-8">',
    '<meta name="viewport" content="width=device-width,initial-scale=1">',
    '<title>Synoe V1.1 · 实时开发进度看板</title>',
    `<style id="v11-original-style">\n${escapeStyleContent(originalStyle)}\n</style>`,
    dashboardStyleTag,
    '</head>',
    '<body>',
    `<div id="synoe-app" data-mode="${escapeHtmlAttr(safeMode)}" data-api-base="${escapeHtmlAttr(normalizedApiBase)}">`,
    '<header id="synoe-topbar"></header>',
    '<section id="synoe-progress-view" class="synoe-view"></section>',
    `<section id="synoe-doc-view" class="synoe-view synoe-hidden"><div class="v11-doc-shell">${navHtml}<main class="v11-doc-main">${articleHtml}</main></div></section>`,
    '</div>',
    `<script type="application/json" id="synoe-initial-snapshot">${escapeJsonForScriptTag(initialSnapshotPayload)}</script>`,
    `<script type="application/json" id="synoe-demo-snapshot">${escapeJsonForScriptTag(demoSnapshotPayload)}</script>`,
    scriptTag,
    '</body>',
    '</html>',
    '',
  ].join('\n');
}

async function readTextIfExists(filePath) {
  if (!filePath) {
    return '';
  }
  try {
    return await fs.readFile(filePath, 'utf8');
  } catch (err) {
    if (err && (err.code === 'ENOENT' || err.code === 'ENOTDIR')) {
      return '';
    }
    throw err;
  }
}

async function readJsonIfExists(filePath) {
  const raw = await readTextIfExists(filePath);
  if (!raw.trim()) {
    return null;
  }
  return JSON.parse(raw);
}

async function loadOptionalDemoSnapshot() {
  try {
    const mod = await import(pathToFileURL(DEFAULT_DEMO_FIXTURE_PATH).href);
    if (typeof mod.createDemoProjection === 'function') {
      return await mod.createDemoProjection();
    }
    if (typeof mod.createDemoSnapshot === 'function') {
      return await mod.createDemoSnapshot();
    }
    if (typeof mod.getDemoSnapshot === 'function') {
      return await mod.getDemoSnapshot();
    }
    if (typeof mod.buildDemoSnapshot === 'function') {
      return await mod.buildDemoSnapshot();
    }
    if (mod.DEMO_SNAPSHOT && typeof mod.DEMO_SNAPSHOT === 'object') {
      return structuredClone(mod.DEMO_SNAPSHOT);
    }
    if (mod.default && typeof mod.default === 'function') {
      return await mod.default();
    }
    if (mod.default && typeof mod.default === 'object') {
      return structuredClone(mod.default);
    }
  } catch {
    return null;
  }
  return null;
}

async function atomicWriteFile(filePath, content) {
  const resolved = path.resolve(filePath);
  const dir = path.dirname(resolved);
  await fs.mkdir(dir, { recursive: true });
  const tmpPath = path.join(
    dir,
    `.${path.basename(resolved)}.tmp.${process.pid}.${Date.now()}.${Math.random().toString(16).slice(2, 10)}`,
  );
  try {
    await fs.writeFile(tmpPath, content, 'utf8');
    await fs.rename(tmpPath, resolved);
  } catch (err) {
    await fs.rm(tmpPath, { force: true }).catch(() => {});
    throw err;
  }
  return resolved;
}

/**
 * Build and atomically write a standalone HTML file (default offline mode).
 * Never modifies `sourceHtmlPath`.
 */
export async function buildStandaloneHtmlFile({
  sourceHtmlPath = '',
  outputPath,
  snapshotPath = '',
  dataDir = '',
  mode = 'offline',
} = {}) {
  if (!outputPath || typeof outputPath !== 'string') {
    throw new Error('outputPath is required');
  }

  const [sourceHtml, cssText, jsText] = await Promise.all([
    readTextIfExists(sourceHtmlPath),
    readTextIfExists(path.join(DEFAULT_UI_DIR, 'dashboard.css')),
    readTextIfExists(path.join(DEFAULT_UI_DIR, 'dashboard.js')),
  ]);

  let embeddedSnapshot = null;
  if (snapshotPath) {
    embeddedSnapshot = await readJsonIfExists(snapshotPath);
  } else if (dataDir) {
    embeddedSnapshot =
      (await readJsonIfExists(path.join(dataDir, 'projection.json'))) ??
      (await readJsonIfExists(path.join(dataDir, 'snapshot.json')));
  }

  const demoSnapshot = await loadOptionalDemoSnapshot();

  const html = composeDashboardHtml({
    sourceHtml,
    mode,
    embeddedSnapshot,
    demoSnapshot,
    cssText,
    jsText,
  });

  const writtenPath = await atomicWriteFile(outputPath, html);
  return {
    outputPath: writtenPath,
    bytes: Buffer.byteLength(html, 'utf8'),
    mode: mode === 'offline' ? 'offline' : 'live',
    hasSourceHtml: sourceHtml.length > 0,
    hasSnapshot: embeddedSnapshot !== null,
    hasDemoSnapshot: demoSnapshot !== null,
  };
}

function parseCliArgs(argv) {
  const args = {
    sourceHtmlPath: '',
    outputPath: '',
    snapshotPath: '',
    dataDir: '',
    mode: 'offline',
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
      case '--source-html':
        args.sourceHtmlPath = nextVal();
        break;
      case '--output':
        args.outputPath = nextVal();
        break;
      case '--snapshot':
        args.snapshotPath = nextVal();
        break;
      case '--data-dir':
        args.dataDir = nextVal();
        break;
      case '--mode':
        args.mode = nextVal() || 'offline';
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
  if (cli.help || !cli.outputPath) {
    process.stderr.write(
      'Usage: node build_html.mjs --output <path> [--source-html <path>] [--snapshot <path>] [--data-dir <dir>] [--mode offline|live]\n',
    );
    process.exitCode = cli.help ? 0 : 1;
  } else {
    buildStandaloneHtmlFile(cli)
      .then((result) => {
        process.stdout.write(`${JSON.stringify(result)}\n`);
      })
      .catch((err) => {
        process.stderr.write(`build_html error: ${err instanceof Error ? err.message : String(err)}\n`);
        process.exitCode = 1;
      });
  }
}
