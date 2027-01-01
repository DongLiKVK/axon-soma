(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { API, state, el, $, showToast } = UI;

  const FILE_TABS_STORAGE_KEY = "soma.companionFileTabs.v1";
  const MAX_TAB_SESSIONS = 30;
  const MAX_TABS_PER_SESSION = 12;

  let filesMode = "files";
  let previewPath = "";
  let cachedDiffFiles = [];
  let filesFilterTimer = null;
  let lastSubagentJobs = [];
  let expandedDirs = new Set([""]);
  let activeFileSessionId = "";
  let treeCacheEpoch = 0;
  let filesReqSeq = 0;
  let overviewReqSeq = 0;
  let subagentDetailReqSeq = 0;
  let selectedSubagentJobId = "";
  const dirTreeCache = new Map();
  const sessionFileTabs = new Map();
  const WORKTREES_DEFAULT_VISIBLE_LIMIT = 6;
  const WORKTREE_GROUP_ORDER = ["main", "swarm/", "feature/", "fix/", "release/", "other", "detached"];
  const WORKTREE_GROUP_LABELS = {
    main: "主工作树",
    "swarm/": "swarm/",
    "feature/": "feature/",
    "fix/": "fix/",
    "release/": "release/",
    other: "其他分支",
    detached: "游离 HEAD",
  };
  let worktreesState = {
    isGit: false,
    workspaceRoot: "",
    worktrees: [],
  };
  let worktreesExpandedAll = false;
  let worktreesGroupOpen = new Map();

  function currentFilesFilter() {
    return String(($("companion-files-filter") && $("companion-files-filter").value) || "").trim();
  }

  function isTreeViewActive() {
    return filesMode === "files" && !currentFilesFilter();
  }

  function loadPersistedFileTabs() {
    try {
      const raw = localStorage.getItem(FILE_TABS_STORAGE_KEY);
      if (!raw) return;
      const parsed = JSON.parse(raw);
      if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return;
      for (const [sid, entry] of Object.entries(parsed)) {
        if (!sid || !entry || typeof entry !== "object") continue;
        const tabs = Array.isArray(entry.tabs)
          ? entry.tabs
              .filter((t) => t && typeof t.path === "string" && t.path.trim())
              .slice(0, MAX_TABS_PER_SESSION)
              .map((t) => ({
                key: String(t.key || `${t.kind === "diff" ? "diff" : "file"}:${t.path}`),
                path: String(t.path),
                kind: t.kind === "diff" ? "diff" : "file",
                title: String(t.title || t.path),
                content: "",
                isDiff: Boolean(t.isDiff || t.kind === "diff"),
                line: null,
                loaded: false,
                loading: false,
                loadSeq: 0,
                isError: false,
              }))
          : [];
        sessionFileTabs.set(sid, {
          filesMode: entry.filesMode === "diff" ? "diff" : "files",
          tabs,
          activeKey: typeof entry.activeKey === "string" ? entry.activeKey : "",
          updatedAt: Number(entry.updatedAt || 0),
        });
      }
    } catch {
      // Ignore storage errors.
    }
  }

  function persistFileTabs() {
    try {
      const sorted = Array.from(sessionFileTabs.entries())
        .sort((a, b) => Number(b[1].updatedAt || 0) - Number(a[1].updatedAt || 0))
        .slice(0, MAX_TAB_SESSIONS);
      const out = {};
      for (const [sid, entry] of sorted) {
        out[sid] = {
          filesMode: entry.filesMode === "diff" ? "diff" : "files",
          activeKey: entry.activeKey || "",
          updatedAt: Number(entry.updatedAt || Date.now()),
          tabs: entry.tabs.slice(0, MAX_TABS_PER_SESSION).map((t) => ({
            key: t.key,
            path: t.path,
            kind: t.kind,
            title: t.title,
            isDiff: t.isDiff,
          })),
        };
      }
      localStorage.setItem(FILE_TABS_STORAGE_KEY, JSON.stringify(out));
    } catch {
      // Ignore storage errors.
    }
  }

  function getSessionTabsBucket(sidOverride) {
    const sid = String(sidOverride || activeFileSessionId || state.activeSessionId || "_global");
    let bucket = sessionFileTabs.get(sid);
    if (!bucket) {
      bucket = {
        filesMode: "files",
        tabs: [],
        activeKey: "",
        updatedAt: Date.now(),
      };
      sessionFileTabs.set(sid, bucket);
    }
    return bucket;
  }

  function normalizeWorkspaceFilePath(raw, opts) {
    const literal = Boolean(opts && opts.literal);
    let text = String(raw || "").trim();
    if (literal) {
      text = text.replace(/\\/g, "/").replace(/^(?:\.\/|\/)+/, "").trim();
      return { path: text, line: 0 };
    }
    text = text.replace(/^@+/, "");
    let line = 0;
    const hashMatch = /#L(\d+)(?:C\d+)?$/i.exec(text);
    if (hashMatch) {
      line = Number(hashMatch[1]) || 0;
      text = text.slice(0, hashMatch.index);
    } else {
      const colonMatch = /:(\d+)(?::\d+|-\d+)?$/.exec(text);
      if (colonMatch) {
        line = Number(colonMatch[1]) || 0;
        text = text.slice(0, colonMatch.index);
      }
    }
    text = text.replace(/\\/g, "/").replace(/^(?:\.\/|\/)+/, "").trim();
    return { path: text, line };
  }

  function tabBasename(relPath) {
    const clean = String(relPath || "").replace(/\\/g, "/");
    const parts = clean.split("/").filter(Boolean);
    return parts.length ? parts[parts.length - 1] : clean || "file";
  }

  function renderFileTabsBar() {
    const bar = $("companion-file-tabs-bar");
    const strip = $("companion-file-tabs");
    const clearAllBtn = $("btn-companion-file-close-all");
    if (!bar || !strip) return;
    const bucket = getSessionTabsBucket();
    strip.replaceChildren();
    if (!bucket.tabs.length) {
      bar.classList.add("is-hidden");
      if (clearAllBtn) clearAllBtn.classList.add("is-hidden");
      return;
    }
    bar.classList.remove("is-hidden");
    if (clearAllBtn) clearAllBtn.classList.toggle("is-hidden", bucket.tabs.length < 2);

    for (const tab of bucket.tabs) {
      const isActive = tab.key === bucket.activeKey;
      const selectBtn = el(
        "button",
        {
          type: "button",
          className: "companion-file-tab-btn",
          role: "tab",
          "aria-selected": String(isActive),
          title: tab.title || tab.path,
        },
        [
          el("span", { className: "mono truncate", text: tabBasename(tab.path) }),
          tab.kind === "diff"
            ? el("span", { className: "companion-file-tab-kind", text: "DIFF" })
            : null,
        ]
      );
      selectBtn.addEventListener("click", () => {
        activateFileTab(tab.key);
      });

      const closeBtn = el("button", {
        type: "button",
        className: "companion-file-tab-close",
        title: `关闭 ${tab.path}`,
        "aria-label": `关闭 ${tab.path}`,
        text: "×",
      });
      closeBtn.addEventListener("click", (e) => {
        e.stopPropagation();
        closeFileTab(tab.key);
      });

      strip.appendChild(
        el(
          "div",
          { className: `companion-file-tab${isActive ? " is-active" : ""}` },
          [selectBtn, closeBtn]
        )
      );
    }
  }

  function isToolErrorResponse(res) {
    if (!res || typeof res !== "object") return false;
    if (res.ok === false || res.is_error === true) return true;
    if (res.status === "error" || res.status === "failed" || res.status === "denied") return true;
    if (typeof res.error === "string" && res.error.trim()) return true;
    const inner = res.result;
    if (inner && typeof inner === "object") {
      if (inner.ok === false || inner.is_error === true) return true;
      if (typeof inner.error === "string" && inner.error.trim()) return true;
    }
    return false;
  }

  async function loadTabContent(tab) {
    if (!tab) return;
    const expectedSid = String(activeFileSessionId || state.activeSessionId || "_global");
    const seq = (tab.loadSeq = Number(tab.loadSeq || 0) + 1);
    tab.loading = true;
    tab.isError = false;
    const isStillCurrent = () => {
      if (tab.loadSeq !== seq) return false;
      const curSid = String(activeFileSessionId || state.activeSessionId || "_global");
      if (curSid !== expectedSid) return false;
      const bucket = getSessionTabsBucket(curSid);
      return bucket.tabs.includes(tab);
    };
    try {
      if (tab.kind === "diff") {
        const res = await API.getWorkspaceDiff();
        if (!isStillCurrent()) return;
        const files = extractDiffFiles(res);
        const match = files.find((f) => String(f.path || "") === tab.path);
        if (match) {
          const addCount = Number(match.additions ?? match.added ?? 0);
          const delCount = Number(match.deletions ?? match.removed ?? 0);
          tab.title = `${match.path} (+${addCount}/-${delCount})`;
          tab.content = renderDiffFileContent(match);
          tab.isError = false;
          tab.loaded = true;
        } else {
          tab.content = "（未找到该文件的当前工作区差异）";
          tab.isError = true;
          tab.loaded = false;
        }
        tab.isDiff = true;
      } else {
        if (!state.activeSessionId) {
          tab.content = "（当前无活跃会话，无法读取文件）";
          tab.isError = true;
          tab.loaded = false;
          return;
        }
        const res = await API.invokeTool(state.activeSessionId, {
          tool_name: "read_file",
          arguments: { path: tab.path },
          timestamp_ms: Date.now(),
        });
        if (!isStillCurrent()) return;
        if (res && res.status === "approval_required") {
          tab.content = "读取该文件需要审批，请在对话流中确认。";
          tab.isError = true;
          tab.loaded = false;
        } else if (isToolErrorResponse(res)) {
          tab.content = extractToolText(res) || "读取文件失败。";
          tab.isError = true;
          tab.loaded = false;
        } else {
          tab.content = extractToolText(res);
          tab.isError = false;
          tab.loaded = true;
        }
      }
    } catch (err) {
      if (!isStillCurrent()) return;
      tab.content = `读取失败：${err.message}`;
      tab.isError = true;
      tab.loaded = false;
    } finally {
      if (tab.loadSeq === seq) {
        tab.loading = false;
      }
      if (isStillCurrent()) {
        const bucket = getSessionTabsBucket(expectedSid);
        if (bucket.activeKey === tab.key) {
          showFilePreview(tab.title, tab.content, tab.path, {
            isDiff: tab.isDiff,
            line: tab.line || 0,
            isError: Boolean(tab.isError),
          });
        }
      }
    }
  }

  function activateFileTab(key) {
    const bucket = getSessionTabsBucket();
    const tab = bucket.tabs.find((t) => t.key === key);
    if (!tab) return;
    bucket.activeKey = tab.key;
    bucket.updatedAt = Date.now();
    renderFileTabsBar();
    persistFileTabs();
    if (tab.loaded) {
      showFilePreview(tab.title, tab.content, tab.path, {
        isDiff: tab.isDiff,
        line: tab.line || 0,
        isError: Boolean(tab.isError),
      });
    } else {
      showFilePreview(tab.title, "正在读取…", tab.path, {
        isDiff: tab.isDiff,
        line: tab.line || 0,
        isError: true,
      });
      loadTabContent(tab);
    }
  }

  function openFileTab(relPath, opts) {
    const literal = Boolean(opts && opts.literal);
    const normalized = normalizeWorkspaceFilePath(relPath, { literal });
    const cleanPath = normalized.path;
    if (!cleanPath) return;
    const kind = opts && opts.kind === "diff" ? "diff" : "file";
    const key = `${kind}:${cleanPath}`;
    const targetLine = literal ? null : normalized.line || (opts && opts.line) || null;
    const bucket = getSessionTabsBucket();
    let tab = bucket.tabs.find((t) => t.key === key);
    const hasProvidedContent = Boolean(opts && typeof opts.content === "string");
    if (!tab) {
      if (bucket.tabs.length >= MAX_TABS_PER_SESSION) {
        const evictIdx = bucket.tabs.findIndex((t) => t.key !== bucket.activeKey);
        const [evicted] = bucket.tabs.splice(evictIdx >= 0 ? evictIdx : 0, 1);
        if (evicted) {
          evicted.loadSeq = Number(evicted.loadSeq || 0) + 1;
          evicted.loading = false;
        }
      }
      tab = {
        key,
        path: cleanPath,
        kind,
        title: (opts && opts.title) || (kind === "diff" ? `${cleanPath} · Diff` : cleanPath),
        content: hasProvidedContent ? opts.content : "",
        isDiff: kind === "diff",
        line: targetLine,
        loaded: hasProvidedContent,
        loading: false,
        loadSeq: 0,
        isError: false,
      };
      bucket.tabs.push(tab);
    } else {
      tab.line = targetLine;
      if (opts && opts.title) tab.title = opts.title;
      if (hasProvidedContent) {
        tab.loadSeq = Number(tab.loadSeq || 0) + 1;
        tab.loading = false;
        tab.content = opts.content;
        tab.loaded = true;
        tab.isError = false;
      } else if (opts && opts.forceReload) {
        tab.loadSeq = Number(tab.loadSeq || 0) + 1;
        tab.loading = false;
        tab.loaded = false;
        tab.isError = false;
      }
    }
    bucket.activeKey = tab.key;
    bucket.updatedAt = Date.now();
    renderFileTabsBar();
    persistFileTabs();
    if (tab.loaded) {
      showFilePreview(tab.title, tab.content, tab.path, {
        isDiff: tab.isDiff,
        line: tab.line || 0,
        isError: Boolean(tab.isError),
      });
    } else {
      showFilePreview(tab.title, "正在读取…", tab.path, {
        isDiff: tab.isDiff,
        line: tab.line || 0,
        isError: true,
      });
      loadTabContent(tab);
    }
  }

  function closeFileTab(key) {
    const bucket = getSessionTabsBucket();
    const idx = bucket.tabs.findIndex((t) => t.key === key);
    if (idx < 0) return;
    const [removed] = bucket.tabs.splice(idx, 1);
    if (removed) {
      removed.loadSeq = Number(removed.loadSeq || 0) + 1;
      removed.loading = false;
    }
    if (bucket.activeKey === key) {
      const next = bucket.tabs[idx] || bucket.tabs[idx - 1] || null;
      bucket.activeKey = next ? next.key : "";
      bucket.updatedAt = Date.now();
      renderFileTabsBar();
      persistFileTabs();
      if (next) {
        if (next.loaded) {
          showFilePreview(next.title, next.content, next.path, {
            isDiff: next.isDiff,
            line: next.line || 0,
            isError: Boolean(next.isError),
          });
        } else {
          showFilePreview(next.title, "正在读取…", next.path, {
            isDiff: next.isDiff,
            line: next.line || 0,
            isError: true,
          });
          loadTabContent(next);
        }
      } else {
        closeFilePreview();
      }
    } else {
      bucket.updatedAt = Date.now();
      renderFileTabsBar();
      persistFileTabs();
    }
  }

  function closeAllFileTabs() {
    const bucket = getSessionTabsBucket();
    for (const tab of bucket.tabs) {
      tab.loadSeq = Number(tab.loadSeq || 0) + 1;
      tab.loading = false;
    }
    bucket.tabs = [];
    bucket.activeKey = "";
    bucket.updatedAt = Date.now();
    renderFileTabsBar();
    persistFileTabs();
    closeFilePreview();
  }

  function openFileInCompanion(rawPath, opts) {
    const literal = Boolean(opts && opts.literal);
    const parsed = normalizeWorkspaceFilePath(rawPath, { literal });
    if (!parsed.path) return;
    if (typeof UI.setInspectorOpen === "function") UI.setInspectorOpen(false);
    if (typeof UI.setCompanionOpen === "function") UI.setCompanionOpen(true, "files");
    openFileTab(parsed.path, {
      kind: (opts && opts.kind) || "file",
      content: opts && opts.diffText,
      title: opts && opts.title,
      line: literal ? null : parsed.line || (opts && opts.line) || null,
      literal,
      forceReload: Boolean(opts && opts.forceReload),
    });
  }

  function restoreCompanionWorkspaceForSession(sessionId) {
    activeFileSessionId = String(sessionId || state.activeSessionId || "_global");
    const bucket = getSessionTabsBucket(activeFileSessionId);
    filesMode = bucket.filesMode === "diff" ? "diff" : "files";
    syncFilesModeButtons();
    renderFileTabsBar();
    if (!bucket.tabs.length) {
      closeFilePreview();
      return;
    }
    const activeTabObj =
      bucket.tabs.find((t) => t.key === bucket.activeKey) || bucket.tabs[0];
    bucket.activeKey = activeTabObj.key;
    const cSide = $("companion-sidebar");
    const filesVisible =
      cSide &&
      !cSide.classList.contains("is-collapsed") &&
      cSide.getAttribute("data-companion-tab") === "files";
    if (activeTabObj.loaded) {
      showFilePreview(activeTabObj.title, activeTabObj.content, activeTabObj.path, {
        isDiff: activeTabObj.isDiff,
        line: activeTabObj.line || 0,
        isError: Boolean(activeTabObj.isError),
      });
    } else if (filesVisible) {
      showFilePreview(activeTabObj.title, "正在读取…", activeTabObj.path, {
        isDiff: activeTabObj.isDiff,
        line: activeTabObj.line || 0,
        isError: true,
      });
      loadTabContent(activeTabObj);
    } else {
      showFilePreview(
        activeTabObj.title,
        "切换到此标签或点击文件以载入内容。",
        activeTabObj.path,
        { isDiff: activeTabObj.isDiff, isError: true }
      );
    }
  }

  function resetCompanionFileTree() {
    treeCacheEpoch += 1;
    dirTreeCache.clear();
    expandedDirs = new Set([""]);
  }

  function langFromPath(relPath) {
    const base = String(relPath || "").split("/").pop() || "";
    const dot = base.lastIndexOf(".");
    if (dot < 0) return "";
    const ext = base.slice(dot + 1).toLowerCase();
    const map = {
      rs: "rust",
      js: "js",
      mjs: "js",
      cjs: "js",
      ts: "ts",
      tsx: "tsx",
      jsx: "jsx",
      py: "python",
      json: "json",
      css: "css",
      scss: "css",
      html: "html",
      xml: "xml",
      svg: "xml",
      toml: "toml",
      yaml: "yaml",
      yml: "yaml",
      sh: "bash",
      ps1: "pwsh",
      sql: "sql",
      go: "go",
      c: "c",
      h: "c",
      cpp: "cpp",
      hpp: "cpp",
    };
    return map[ext] || "";
  }

  function extBadgeText(name) {
    const dot = String(name || "").lastIndexOf(".");
    if (dot <= 0) return "";
    const ext = String(name).slice(dot + 1).toUpperCase();
    return ext.length <= 4 ? ext : "";
  }

  function isMarkdownPath(relPath) {
    return /\.(md|markdown|mdx)$/i.test(String(relPath || ""));
  }

  function isImagePath(relPath) {
    return /\.(png|jpe?g|webp|gif|bmp|svg)$/i.test(String(relPath || ""));
  }

  function showFilePreview(title, text, quotePath, opts) {
    const box = $("companion-file-preview");
    const titleEl = $("companion-file-preview-title");
    const bodyEl = $("companion-file-preview-body");
    const quoteBtn = $("btn-companion-file-quote");
    const copyPathBtn = $("btn-companion-file-copy-path");
    const revealBtn = $("btn-companion-file-reveal");
    const headActions = quoteBtn && quoteBtn.parentElement ? quoteBtn.parentElement : null;
    const prevMdBtn = $("btn-companion-file-md-toggle");
    if (prevMdBtn) prevMdBtn.remove();

    previewPath = quotePath || "";
    const content = String(text || "（空内容）");
    const targetLine = opts && Number(opts.line) > 0 ? Math.floor(Number(opts.line)) : 0;
    const isDiff = Boolean(opts && opts.isDiff);
    const isError = Boolean(opts && opts.isError);
    const mdAllowed = !isDiff && !isError && isMarkdownPath(quotePath) && typeof UI.renderRichText === "function";

    const renderCodeWithLineJump = (container, rawText, jumpLine) => {
      const lines = String(rawText || "").split("\n");
      const wrap = el("div", { className: "preview-code-lines" });
      let targetNode = null;
      for (let i = 0; i < lines.length; i += 1) {
        const lineNo = i + 1;
        const isHit = jumpLine > 0 && lineNo === jumpLine;
        const row = el(
          "div",
          {
            className: `preview-code-line${isHit ? " is-target-line" : ""}`,
            "data-line": String(lineNo),
          },
          [
            el("span", { className: "preview-line-num mono", text: String(lineNo) }),
            el("span", { className: "preview-line-text mono", text: lines[i] }),
          ]
        );
        if (isHit) targetNode = row;
        wrap.appendChild(row);
      }
      container.replaceChildren(wrap);
      if (targetNode && typeof targetNode.scrollIntoView === "function") {
        requestAnimationFrame(() => targetNode.scrollIntoView({ block: "center" }));
      }
    };

    let mdRenderMode = Boolean(opts && opts.renderMarkdown);
    const paintBody = () => {
      if (!bodyEl) return;
      bodyEl.replaceChildren();
      if (isDiff) {
        for (const line of content.split("\n")) {
          const cls =
            line.startsWith("+++ ") || line.startsWith("--- ")
              ? "diff-line"
              : line.startsWith("+")
                ? "diff-line diff-add"
                : line.startsWith("-")
                  ? "diff-line diff-del"
                  : line.startsWith("@@")
                    ? "diff-line diff-hunk"
                    : "diff-line";
          bodyEl.appendChild(el("span", { className: cls, text: line }));
        }
      } else if (isError) {
        bodyEl.textContent = content;
      } else if (!isDiff && isImagePath(quotePath)) {
        const ext = extBadgeText(quotePath) || "IMG";
        bodyEl.appendChild(
          el("div", { className: "preview-image-meta" }, [
            el("span", { className: "badge badge-cyan", text: ext }),
            el("div", { className: "mono", text: quotePath || title || "image" }),
            el("div", {
              className: "empty-hint",
              text: "图片文件已安全拦截原样文本倾倒；可点击「打开位置」在系统查看器中打开。",
            }),
          ])
        );
      } else if (mdAllowed && mdRenderMode) {
        const mdWrap = el("div", { className: "preview-md-rendered" });
        UI.renderRichText(mdWrap, content);
        bodyEl.appendChild(mdWrap);
      } else if (targetLine > 0) {
        renderCodeWithLineJump(bodyEl, content, targetLine);
      } else {
        const lang = langFromPath(quotePath);
        if (lang && typeof UI.appendHighlightedCode === "function" && content.length <= 24000) {
          UI.appendHighlightedCode(bodyEl, lang, content);
        } else {
          bodyEl.textContent = content;
        }
      }
    };

    if (mdAllowed && headActions) {
      const mdToggle = el("button", {
        type: "button",
        id: "btn-companion-file-md-toggle",
        className: "btn btn-ghost btn-xs",
        text: mdRenderMode ? "源码" : "渲染",
        title: "切换 Markdown 源码 / 安全渲染视图",
      });
      mdToggle.addEventListener("click", () => {
        mdRenderMode = !mdRenderMode;
        mdToggle.textContent = mdRenderMode ? "源码" : "渲染";
        paintBody();
      });
      headActions.insertBefore(mdToggle, quoteBtn);
    }

    if (titleEl) {
      titleEl.textContent = title || "预览";
      titleEl.title = quotePath || title || "";
    }
    paintBody();
    const hasPath = Boolean(previewPath);
    if (quoteBtn) quoteBtn.classList.toggle("is-hidden", !hasPath);
    if (copyPathBtn) copyPathBtn.classList.toggle("is-hidden", !hasPath);
    if (revealBtn) revealBtn.classList.toggle("is-hidden", !hasPath);
    if (box) box.classList.remove("is-hidden");
  }

  function closeFilePreview() {
    previewPath = "";
    const box = $("companion-file-preview");
    if (box) box.classList.add("is-hidden");
  }

  function extractToolText(res) {
    if (!res) return "";
    if (typeof res === "string") return res;
    if (typeof res.output === "string") return res.output;
    const inner = res.result;
    if (inner) {
      if (typeof inner === "string") return inner;
      if (typeof inner.content === "string") return inner.content;
      if (typeof inner.output === "string") return inner.output;
      if (typeof inner.diff === "string") return inner.diff;
    }
    if (typeof res.error === "string" && res.error) return `错误：${res.error}`;
    return JSON.stringify(res, null, 2);
  }

  async function ensureDirLoaded(dirPath) {
    const epoch = treeCacheEpoch;
    if (dirTreeCache.has(dirPath)) return dirTreeCache.get(dirPath);
    const res = await API.getWorkspaceTree(dirPath, false);
    const payload = {
      entries: Array.isArray(res && res.entries) ? res.entries : [],
      truncated: Boolean(res && res.truncated),
    };
    if (epoch === treeCacheEpoch) {
      dirTreeCache.set(dirPath, payload);
    }
    return payload;
  }

  function renderTreeBranch(container, dirPath, depth) {
    const cached = dirTreeCache.get(dirPath);
    if (!cached) {
      container.appendChild(
        el("div", { className: "empty-hint tree-loading", text: "加载中…" })
      );
      return;
    }
    if (!cached.entries.length && depth === 0) {
      container.appendChild(el("div", { className: "empty-hint", text: "当前目录为空。" }));
      return;
    }
    for (const entry of cached.entries) {
      const padLeft = 6 + depth * 14;
      if (entry.is_dir) {
        const isOpen = expandedDirs.has(entry.path);
        const dirBtn = el(
          "button",
          {
            type: "button",
            className: `companion-file-row tree-dir-row${isOpen ? " is-open" : ""}`,
            title: `展开/折叠 ${entry.path}`,
          },
          [
            el("span", { className: "tree-chevron", text: isOpen ? "▾" : "▸", "aria-hidden": "true" }),
            el("span", { className: "tree-dir-name truncate", text: entry.name }),
          ]
        );
        dirBtn.style.paddingLeft = `${padLeft}px`;
        dirBtn.addEventListener("click", async () => {
          const epoch = treeCacheEpoch;
          if (expandedDirs.has(entry.path)) {
            expandedDirs.delete(entry.path);
          } else {
            expandedDirs.add(entry.path);
            if (!dirTreeCache.has(entry.path)) {
              try {
                await ensureDirLoaded(entry.path);
              } catch (err) {
                if (epoch !== treeCacheEpoch) return;
                showToast(`读取目录失败: ${err.message}`, true);
                expandedDirs.delete(entry.path);
              }
            }
          }
          if (epoch !== treeCacheEpoch || !isTreeViewActive()) return;
          renderTreeFromCache();
        });
        const revealBtn = el("button", {
          type: "button",
          className: "icon-btn icon-btn-xs tree-row-act",
          title: `在资源管理器打开 ${entry.path}`,
          "aria-label": `打开 ${entry.path}`,
          text: "↗",
        });
        revealBtn.addEventListener("click", async (e) => {
          e.stopPropagation();
          try {
            await API.revealWorkspacePath(entry.path);
          } catch (err) {
            showToast(`打开位置失败: ${err.message}`, true);
          }
        });
        container.appendChild(el("div", { className: "companion-file-row-wrap tree-node-row" }, [dirBtn, revealBtn]));
        if (isOpen) {
          renderTreeBranch(container, entry.path, depth + 1);
        }
      } else {
        const badgeTxt = extBadgeText(entry.name);
        const fileBtn = el(
          "button",
          {
            type: "button",
            className: "companion-file-row",
            title: `预览 ${entry.path}`,
          },
          [
            el("span", { className: "mono companion-file-path", text: entry.name }),
            badgeTxt ? el("span", { className: "tree-ext-tag mono", text: badgeTxt }) : null,
          ]
        );
        fileBtn.style.paddingLeft = `${padLeft + 14}px`;
        fileBtn.addEventListener("click", () => previewWorkspaceFile(entry.path, { literal: true }));
        const quoteBtn = el("button", {
          type: "button",
          className: "btn btn-ghost btn-xs companion-file-quote-btn",
          title: `将 @${entry.path} 插入输入框`,
          text: "@",
        });
        quoteBtn.addEventListener("click", () => quotePathToComposer(entry.path));
        container.appendChild(el("div", { className: "companion-file-row-wrap tree-node-row" }, [fileBtn, quoteBtn]));
      }
    }
    if (cached.truncated) {
      container.appendChild(
        el("div", { className: "empty-hint", text: "目录条目较多，已截断前 300 项，可用上方搜索。" })
      );
    }
  }

  function renderTreeFromCache() {
    const list = $("companion-files-list");
    if (!list) return;
    list.replaceChildren();
    renderTreeBranch(list, "", 0);
  }

  function expandAncestorsAndFocusDir(relDir) {
    const clean = String(relDir || "").replace(/\\/g, "/").replace(/^\/+|\/+$/g, "");
    expandedDirs.add("");
    if (!clean) return;
    const parts = clean.split("/");
    let acc = "";
    for (const p of parts) {
      acc = acc ? `${acc}/${p}` : p;
      expandedDirs.add(acc);
    }
  }

  function quotePathToComposer(relPath) {
    const clean = String(relPath || "").trim();
    if (!clean) return;
    const input = $("studio-input");
    if (!input) return;
    const token = `@${clean} `;
    const cur = input.value || "";
    input.value = cur && !cur.endsWith(" ") && !cur.endsWith("\n") ? `${cur} ${token}` : `${cur}${token}`;
    if (typeof UI.saveSessionDraft === "function") {
      UI.saveSessionDraft(state.activeSessionId, input.value);
    }
    if (typeof UI.syncComposerSendState === "function") UI.syncComposerSendState();
    input.focus();
    input.setSelectionRange(input.value.length, input.value.length);
    showToast(`已插入引用：@${clean}`);
  }

  async function previewWorkspaceFile(relPath, opts) {
    if (!state.activeSessionId || !relPath) return;
    openFileTab(relPath, { kind: "file", ...(opts || {}) });
  }

  function extractDiffFiles(res) {
    if (!res || typeof res !== "object") return [];
    if (Array.isArray(res.parsed_files) && res.parsed_files.length) return res.parsed_files;
    if (Array.isArray(res.files) && res.files.length) return res.files;
    const rawDiff = String(res.diff_text || res.unified_diff || res.diff || "");
    const changed = Array.isArray(res.changed_files) ? res.changed_files : [];
    if (rawDiff && typeof UI.parseUnifiedDiff === "function") {
      const parsed = UI.parseUnifiedDiff(rawDiff, changed);
      if (Array.isArray(parsed) && parsed.length) return parsed;
    }
    return changed
      .map((entry) => {
        if (typeof entry === "string") return { path: entry };
        if (entry && typeof entry === "object" && entry.path) return entry;
        return null;
      })
      .filter(Boolean);
  }

  function renderDiffFileContent(fileObj) {
    if (!fileObj) return "";
    if (typeof fileObj.diff === "string" && fileObj.diff.trim()) return fileObj.diff;
    if (typeof fileObj.patch === "string" && fileObj.patch.trim()) return fileObj.patch;
    const hunks = Array.isArray(fileObj.hunks) ? fileObj.hunks : [];
    const lines = [];
    for (const h of hunks) {
      if (h.header) lines.push(h.header);
      const hLines = Array.isArray(h.lines) ? h.lines : [];
      for (const ln of hLines) {
        if (typeof ln === "string") lines.push(ln);
        else if (ln && typeof ln === "object") {
          const text =
            typeof ln.text === "string"
              ? ln.text
              : typeof ln.content === "string"
                ? ln.content
                : null;
          if (text !== null) {
            const prefix =
              ln.kind === "add" ? "+" : ln.kind === "del" || ln.kind === "remove" ? "-" : " ";
            lines.push(`${prefix}${text}`);
          }
        }
      }
    }
    return lines.length ? lines.join("\n") : "（无文本差异内容）";
  }

  function syncFilesModeButtons() {
    document.querySelectorAll("[data-files-mode]").forEach((btn) => {
      const active = btn.dataset.filesMode === filesMode;
      btn.classList.toggle("is-active", active);
      btn.setAttribute("aria-pressed", String(active));
    });
    const filterInput = $("companion-files-filter");
    if (filterInput) {
      filterInput.placeholder = filesMode === "diff" ? "筛选变更文件…" : "筛选文件路径…";
    }
  }

  async function refreshCompanionFiles(modeOverride, opts) {
    if (modeOverride === "files" || modeOverride === "diff") {
      filesMode = modeOverride;
      const bucket = getSessionTabsBucket();
      bucket.filesMode = filesMode;
      bucket.updatedAt = Date.now();
      persistFileTabs();
    }
    syncFilesModeButtons();
    renderFileTabsBar();
    const list = $("companion-files-list");
    if (!list) return;
    const reqSeq = ++filesReqSeq;
    const filterText = currentFilesFilter();

    if (filesMode === "diff") {
      try {
        const res = await API.getWorkspaceDiff();
        if (reqSeq !== filesReqSeq) return;
        const files = extractDiffFiles(res);
        cachedDiffFiles = files;
        const q = filterText.toLowerCase();
        const shown = q
          ? files.filter((f) => String(f.path || "").toLowerCase().includes(q))
          : files;
        list.replaceChildren();
        if (!shown.length) {
          list.appendChild(
            el("div", {
              className: "empty-hint",
              text: q ? "无匹配变更文件。" : "当前工作区无未提交变更。",
            })
          );
          return;
        }
        for (const f of shown) {
          const addCount = Number(f.additions ?? f.added ?? 0);
          const delCount = Number(f.deletions ?? f.removed ?? 0);
          const row = el(
            "button",
            {
              type: "button",
              className: "companion-file-row",
              title: String(f.path || ""),
            },
            [
              el("span", { className: "mono companion-file-path", text: String(f.path || "") }),
              el("span", { className: "companion-diff-stats" }, [
                el("span", { className: "accent-emerald", text: `+${addCount}` }),
                el("span", { className: "accent-rose", text: `-${delCount}` }),
              ]),
            ]
          );
          row.addEventListener("click", () => {
            openFileTab(f.path, {
              kind: "diff",
              literal: true,
              title: `${f.path} (+${addCount}/-${delCount})`,
              content: renderDiffFileContent(f),
            });
          });
          list.appendChild(row);
        }
      } catch (err) {
        if (reqSeq !== filesReqSeq) return;
        list.replaceChildren(
          el("div", { className: "empty-hint", text: `读取变更失败：${err.message}` })
        );
      }
      return;
    }

    if (!filterText) {
      const epoch = treeCacheEpoch;
      const shouldReloadExpanded = Boolean(opts && opts.reloadExpanded);
      try {
        await ensureDirLoaded("");
        if (reqSeq !== filesReqSeq || epoch !== treeCacheEpoch || !isTreeViewActive()) return;
        if (shouldReloadExpanded) {
          const subDirs = Array.from(expandedDirs).filter((d) => d !== "");
          if (subDirs.length) {
            const results = await Promise.allSettled(subDirs.map((d) => ensureDirLoaded(d)));
            if (reqSeq !== filesReqSeq || epoch !== treeCacheEpoch || !isTreeViewActive()) return;
            for (let i = 0; i < subDirs.length; i += 1) {
              if (results[i].status === "rejected") {
                expandedDirs.delete(subDirs[i]);
              }
            }
          }
        }
        renderTreeFromCache();
      } catch (err) {
        if (reqSeq !== filesReqSeq || epoch !== treeCacheEpoch) return;
        list.replaceChildren(
          el("div", { className: "empty-hint", text: `读取目录树失败：${err.message}` })
        );
      }
      return;
    }

    try {
      const res = await API.listWorkspaceFiles(filterText, 50);
      if (reqSeq !== filesReqSeq) return;
      const rawFiles = Array.isArray(res)
        ? res
        : Array.isArray(res && res.files)
          ? res.files
          : Array.isArray(res && res.paths)
            ? res.paths
            : [];
      list.replaceChildren();
      if (!rawFiles.length) {
        list.appendChild(
          el("div", {
            className: "empty-hint",
            text: "无匹配文件。",
          })
        );
        return;
      }
      for (const entry of rawFiles) {
        const isDir = typeof entry === "object" && Boolean(entry && entry.is_dir);
        const relPath = typeof entry === "string" ? entry : String((entry && entry.path) || "");
        if (!relPath) continue;
        const row = el(
          "div",
          { className: "companion-file-row-wrap" },
          [
            el(
              "button",
              {
                type: "button",
                className: `companion-file-row${isDir ? " tree-dir-row" : ""}`,
                title: isDir ? `展开目录 ${relPath}` : `预览 ${relPath}`,
              },
              [
                el("span", { className: "mono companion-file-path", text: relPath }),
                isDir ? el("span", { className: "tree-ext-tag mono", text: "DIR" }) : null,
              ]
            ),
            el(
              "button",
              {
                type: "button",
                className: "btn btn-ghost btn-xs companion-file-quote-btn",
                title: `将 @${relPath} 插入输入框`,
                text: "@",
              }
            ),
          ]
        );
        row.firstChild.addEventListener("click", async () => {
          if (isDir) {
            const filterInput = $("companion-files-filter");
            if (filterInput) filterInput.value = "";
            const clickSeq = ++filesReqSeq;
            const epoch = treeCacheEpoch;
            expandAncestorsAndFocusDir(relPath);
            for (const dirKey of Array.from(expandedDirs)) {
              if (!dirTreeCache.has(dirKey)) {
                try {
                  await ensureDirLoaded(dirKey);
                } catch {
                  if (epoch === treeCacheEpoch && dirKey !== "") {
                    expandedDirs.delete(dirKey);
                  }
                }
                if (clickSeq !== filesReqSeq || epoch !== treeCacheEpoch || !isTreeViewActive()) return;
              }
            }
            if (clickSeq !== filesReqSeq || epoch !== treeCacheEpoch || !isTreeViewActive()) return;
            renderTreeFromCache();
          } else {
            previewWorkspaceFile(relPath, { literal: true });
          }
        });
        row.lastChild.addEventListener("click", () => quotePathToComposer(relPath));
        list.appendChild(row);
      }
    } catch (err) {
      if (reqSeq !== filesReqSeq) return;
      list.replaceChildren(
        el("div", { className: "empty-hint", text: `读取文件列表失败：${err.message}` })
      );
    }
  }

  function updateSubagentsBadge(runningCount) {
    for (const id of ["companion-subagents-badge", "companion-start-subagents-badge"]) {
      const badge = $(id);
      if (!badge) continue;
      badge.textContent = String(runningCount);
      badge.classList.toggle("is-hidden", runningCount <= 0);
    }
  }

  function subagentStatusBadgeClass(status) {
    const st = String(status || "").toLowerCase();
    if (st.includes("fail") || st.includes("err")) return "badge-rose";
    if (st.includes("complete") || st.includes("done") || st === "ok" || st === "succeeded") {
      return "badge-emerald";
    }
    if (st.includes("wait") || st.includes("human") || st.includes("queue")) return "badge-amber";
    return "badge-cyan";
  }

  function showSubagentDetail(title, text) {
    const box = $("companion-subagent-detail");
    const titleEl = $("companion-subagent-detail-title");
    const bodyEl = $("companion-subagent-detail-body");
    if (titleEl) titleEl.textContent = title || "子任务详情";
    if (bodyEl) bodyEl.textContent = text || "（暂无输出）";
    if (box) box.classList.remove("is-hidden");
  }

  function closeSubagentDetail() {
    subagentDetailReqSeq += 1;
    selectedSubagentJobId = "";
    const box = $("companion-subagent-detail");
    if (box) box.classList.add("is-hidden");
  }

  async function inspectSubagentJob(job) {
    if (!job) return;
    const reqSeq = ++subagentDetailReqSeq;
    const jobId = String(job.job_id || job.jobId || job.id || "");
    selectedSubagentJobId = jobId;
    const parts = [];
    if (job.role) parts.push(`角色：${job.role}`);
    if (job.status) parts.push(`状态：${job.status}`);
    if (job.worktree_path) parts.push(`工作树：${job.worktree_path}`);
    if (job.error) parts.push(`\n错误：\n${job.error}`);
    if (job.output_text) parts.push(`\n输出：\n${job.output_text}`);
    showSubagentDetail(jobId || "子任务详情", parts.join("\n") || "正在读取…");

    const isStillSelected = () => {
      const box = $("companion-subagent-detail");
      const stillVisible = Boolean(box && !box.classList.contains("is-hidden"));
      return reqSeq === subagentDetailReqSeq && selectedSubagentJobId === jobId && stillVisible;
    };

    if (job.worktree_path && jobId && state.activeSessionId) {
      try {
        const res = await API.invokeTool(state.activeSessionId, {
          tool_name: "review_subagent_diff",
          arguments: { job_id: jobId },
          timestamp_ms: Date.now(),
        });
        if (!isStillSelected()) return;
        const diffText = extractToolText(res);
        if (diffText) {
          showSubagentDetail(
            `${jobId} · Diff`,
            `${parts.join("\n")}\n\n--- Worktree Diff ---\n${diffText}`
          );
        }
      } catch (err) {
        if (!isStillSelected()) return;
        showSubagentDetail(
          jobId,
          `${parts.join("\n")}\n\n（读取 Worktree Diff 失败：${err.message}）`
        );
      }
    }
  }

  function prefillFollowUpInComposer(jobId) {
    const input = $("studio-input");
    if (!input) return;
    const followUp = `请基于子任务 ${jobId} 的结果继续：`;
    const cur = input.value || "";
    const next = cur.trim()
      ? `${cur}${cur.endsWith("\n") ? "" : "\n"}${followUp}`
      : followUp;
    input.value = next;
    if (typeof UI.saveSessionDraft === "function") {
      UI.saveSessionDraft(state.activeSessionId, next);
    }
    if (typeof UI.syncComposerSendState === "function") UI.syncComposerSendState();
    input.focus();
    input.setSelectionRange(next.length, next.length);
  }

  async function refreshCompanionSubagents() {
    const list = $("companion-subagents-list");
    if (!list) return;
    const [subRes, engRes] = await Promise.allSettled([
      API.listSubagents(),
      API.getEngineOverview(),
    ]);
    const tracked =
      subRes.status === "fulfilled" && Array.isArray(subRes.value && subRes.value.jobs)
        ? subRes.value.jobs
        : [];
    const seenIds = new Set(tracked.map((j) => String(j.job_id || "")));
    const engineJobs = [];
    if (engRes.status === "fulfilled" && engRes.value && engRes.value.available) {
      const jp = engRes.value.jobs;
      const arr = Array.isArray(jp && jp.active)
        ? jp.active
        : Array.isArray(jp && jp.jobs)
          ? jp.jobs
          : [];
      for (const j of arr) {
        const id = String(j.jobId || j.job_id || j.id || "");
        if (!id || seenIds.has(id)) continue;
        seenIds.add(id);
        engineJobs.push({
          job_id: id,
          parent_session_id: "",
          role: j.role || "engine",
          status: j.status || j.state || "running",
          prompt_preview: j.summary || j.prompt || "",
          total_tokens: Number(j.total_tokens || 0),
          created_at_ms: Number(j.created_at_ms || 0),
        });
      }
    }

    const sortedTracked = [...tracked].sort((a, b) => {
      const aMine = a.parent_session_id === state.activeSessionId ? 0 : 1;
      const bMine = b.parent_session_id === state.activeSessionId ? 0 : 1;
      if (aMine !== bMine) return aMine - bMine;
      return Number(b.created_at_ms || 0) - Number(a.created_at_ms || 0);
    });
    const combined = [...sortedTracked, ...engineJobs];
    lastSubagentJobs = combined;

    const runningCount = combined.filter((j) => {
      const st = String(j.status || "").toLowerCase();
      return st === "running" || st === "queued" || st === "pending";
    }).length;
    updateSubagentsBadge(runningCount);

    list.replaceChildren();
    if (!combined.length) {
      list.appendChild(
        el("div", {
          className: "empty-hint",
          text: "当前无派发子任务。对话模型可通过 delegate_subagent 调度 :4771 算力池。",
        })
      );
      return;
    }

    for (const job of combined) {
      const jobId = String(job.job_id || "job");
      const status = String(job.status || "running");
      const role = String(job.role || "readonly");
      const tokens = Number(job.total_tokens || 0);
      const isActive = status === "running" || status === "queued" || status === "pending";
      const metaParts = [role];
      if (tokens > 0) metaParts.push(`${tokens} tok`);
      if (job.worktree_path) metaParts.push("worktree");
      if (job.parent_session_id && job.parent_session_id !== state.activeSessionId) {
        metaParts.push(`会话:${job.parent_session_id}`);
      }

      const inspectBtn = el("button", {
        type: "button",
        className: "btn btn-secondary btn-xs",
        text: job.worktree_path ? "查看输出 / Diff" : "查看输出",
      });
      inspectBtn.addEventListener("click", () => inspectSubagentJob(job));

      const followBtn = el("button", {
        type: "button",
        className: "btn btn-ghost btn-xs",
        text: "追问主对话",
      });
      followBtn.addEventListener("click", () => prefillFollowUpInComposer(jobId));

      list.appendChild(
        el("article", { className: `companion-card${isActive ? " is-waiting" : ""}` }, [
          el("div", { className: "companion-card-head" }, [
            el("span", { className: "companion-card-title mono truncate", text: jobId, title: jobId }),
            el("span", { className: `badge ${subagentStatusBadgeClass(status)}`, text: status }),
          ]),
          el("div", { className: "companion-card-meta", text: metaParts.join(" · ") }),
          job.prompt_preview
            ? el("div", { className: "companion-card-desc", text: String(job.prompt_preview) })
            : null,
          el("div", { className: "companion-card-actions" }, [inspectBtn, followBtn]),
        ])
      );
    }
  }

  async function focusSubagentJob(jobId) {
    await refreshCompanionSubagents();
    const target = lastSubagentJobs.find((j) => String(j.job_id || "") === String(jobId || ""));
    if (target) await inspectSubagentJob(target);
  }

  function upsertInlineSubagentCard(ev) {
    if (!ev || !ev.job_id) return;
    if (ev.session_id && ev.session_id !== state.activeSessionId) return;
    const stream = $("event-stream");
    if (!stream) return;
    const cards = state.subagentFeedCards || (state.subagentFeedCards = new Map());
    const jobId = String(ev.job_id);
    const status = String(ev.status || "updated");
    const statusLabelMap = {
      running: "运行中",
      completed: "已完成",
      failed: "执行失败",
      queued: "排队中",
      needs_human: "待处理",
      stopped: "已停止",
      cancelled: "已取消",
      updated: "已更新",
    };
    const statusText = statusLabelMap[status] || status;
    const summary = ev.summary ? String(ev.summary) : `状态：${statusText}`;
    const existing = cards.get(jobId);

    if (existing && existing.card.isConnected) {
      existing.badge.className = `badge ${subagentStatusBadgeClass(status)}`;
      existing.badge.textContent = statusText;
      existing.body.textContent = summary;
      if (typeof UI.syncCompanionLiveCapsule === "function") UI.syncCompanionLiveCapsule();
      return;
    }

    const badge = el("span", {
      className: `badge ${subagentStatusBadgeClass(status)}`,
      title: status,
      text: statusText,
    });
    const body = el("div", { className: "subagent-inline-body", text: summary });
    const openBtn = el("button", {
      type: "button",
      className: "btn btn-secondary btn-xs",
      text: "右侧查看 →",
    });
    openBtn.addEventListener("click", () => {
      if (typeof UI.openSubagentInCompanion === "function") {
        UI.openSubagentInCompanion(jobId);
      }
    });
    const card = el(
      "article",
      { className: "feed-card kind-subagent", "data-subagent-job": jobId, title: jobId },
      [
        el("div", { className: "subagent-inline-head" }, [
          el("span", { className: "subagent-inline-title truncate", text: ev.role ? `子任务 · ${ev.role}` : "子任务执行" }),
          badge,
        ]),
        body,
        el("div", { className: "subagent-inline-actions" }, [openBtn]),
      ]
    );
    stream.appendChild(card);
    cards.set(jobId, { card, badge, body });
    if (typeof UI.syncCompanionLiveCapsule === "function") UI.syncCompanionLiveCapsule();
    state.hasConversation = true;
    if (typeof UI.syncWelcomeVisibility === "function") UI.syncWelcomeVisibility(false);
    if (state.streamAutoScroll && typeof UI.scrollStreamToBottom === "function") {
      UI.scrollStreamToBottom();
    }
  }

  function normalizeWorktreePathForCompare(rawPath) {
    let p = String(rawPath || "").trim().replace(/\\/g, "/");
    if (/^\/\/\?\/unc\//i.test(p)) {
      p = `//${p.slice(8)}`;
    } else if (p.startsWith("//?/")) {
      p = p.slice(4);
    }
    if (/^\/\/[^/]/.test(p)) {
      p = `//${p.slice(2).replace(/\/+/g, "/")}`;
    } else {
      p = p.replace(/\/+/g, "/");
    }
    if (p.length > 1 && !/^[a-zA-Z]:\/$/.test(p)) {
      p = p.replace(/\/+$/, "");
    }
    const isWin =
      /^[a-zA-Z]:\//.test(p) ||
      p.startsWith("//") ||
      /windows/i.test(String((typeof navigator !== "undefined" && navigator.userAgent) || ""));
    return isWin ? p.toLowerCase() : p;
  }

  function resolveCurrentWorktreeIndex(worktrees, workspaceRoot) {
    if (!Array.isArray(worktrees) || worktrees.length === 0) return -1;
    const normRoot = normalizeWorktreePathForCompare(workspaceRoot);
    if (!normRoot) return -1;

    for (let i = 0; i < worktrees.length; i += 1) {
      const wt = worktrees[i];
      if (!wt || !wt.path) continue;
      if (normalizeWorktreePathForCompare(wt.path) === normRoot) {
        return i;
      }
    }

    let bestIdx = -1;
    let bestLen = -1;
    for (let i = 0; i < worktrees.length; i += 1) {
      const wt = worktrees[i];
      if (!wt || !wt.path) continue;
      const wtNorm = normalizeWorktreePathForCompare(wt.path);
      if (!wtNorm) continue;
      const boundaryPrefix = wtNorm.endsWith("/") ? wtNorm : `${wtNorm}/`;
      if (normRoot.startsWith(boundaryPrefix) && wtNorm.length > bestLen) {
        bestIdx = i;
        bestLen = wtNorm.length;
      }
    }

    return bestIdx;
  }

  function middleEllipsizePath(rawPath, maxLen = 52) {
    const text = String(rawPath || "");
    if (text.length <= maxLen) return text;
    const sep = text.includes("\\") ? "\\" : "/";
    const parts = text.split(/[\\/]/).filter(Boolean);
    if (parts.length >= 3) {
      const tail2 = `${parts[parts.length - 2]}${sep}${parts[parts.length - 1]}`;
      if (tail2.length + 14 < maxLen) {
        const headBudget = maxLen - tail2.length - 2;
        return `${text.slice(0, headBudget)}…${sep}${tail2}`;
      }
      const tail1 = parts[parts.length - 1];
      if (tail1.length + 14 < maxLen) {
        const headBudget = maxLen - tail1.length - 2;
        return `${text.slice(0, headBudget)}…${sep}${tail1}`;
      }
    }
    const headLen = Math.max(10, Math.floor((maxLen - 1) * 0.42));
    const tailLen = Math.max(10, maxLen - 1 - headLen);
    return `${text.slice(0, headLen)}…${text.slice(text.length - tailLen)}`;
  }

  function classifyWorktreeGroup(wt) {
    if (wt.is_main) return "main";
    const branch = String(wt.branch || "").trim();
    if (!branch) return "detached";
    if (branch.startsWith("swarm/")) return "swarm/";
    if (branch.startsWith("feature/")) return "feature/";
    if (branch.startsWith("fix/")) return "fix/";
    if (branch.startsWith("release/")) return "release/";
    return "other";
  }

  function buildWorktreeRow(wt) {
    const exactPath = String(wt.path || "");
    const branch = String(wt.branch || "").trim();
    const head = String(wt.head || "").trim();
    const shortHead = head.length > 12 ? head.slice(0, 12) : head;
    const isDetached = !branch && !wt.is_main;
    const label = branch || (wt.is_main ? "主工作区" : "游离 HEAD");
    const displayText = isDetached
      ? shortHead || "HEAD"
      : `${label}${shortHead ? ` · ${shortHead}` : ""}`;

    const badges = [];
    if (wt.isCurrent) {
      badges.push(el("span", { className: "badge badge-cyan", text: "当前" }));
    }
    if (wt.is_main) {
      badges.push(el("span", { className: "badge badge-subtle", text: "主工作树" }));
    } else if (!branch) {
      badges.push(el("span", { className: "badge badge-amber", text: "游离 HEAD" }));
    }

    const copyBtn = el("button", {
      type: "button",
      className: "btn btn-ghost btn-xs",
      text: "复制路径",
      title: `复制路径：${exactPath}`,
    });
    copyBtn.addEventListener("click", async () => {
      if (!exactPath) return;
      let ok = false;
      try {
        if (navigator.clipboard && typeof navigator.clipboard.writeText === "function") {
          await navigator.clipboard.writeText(exactPath);
          ok = true;
        } else if (typeof UI.copyTextWithFallback === "function") {
          ok = await UI.copyTextWithFallback(exactPath);
        }
      } catch {
        if (typeof UI.copyTextWithFallback === "function") {
          ok = await UI.copyTextWithFallback(exactPath);
        }
      }
      showToast(ok ? "已复制工作树路径" : "复制路径失败", !ok);
    });

    const fillBtn = el("button", {
      type: "button",
      className: "btn btn-secondary btn-xs",
      text: "填入合入",
      title: `填入合入：${exactPath}`,
    });
    fillBtn.addEventListener("click", () => {
      const wtInput = $("apply-wt-path");
      const wtDetails = $("ws-worktree-details");
      if (wtInput) wtInput.value = exactPath;
      if (wtDetails) wtDetails.open = true;
      if (wtInput) wtInput.focus();
      showToast("已填入 Worktree 路径");
    });

    const switchBtn = wt.isCurrent
      ? null
      : el("button", {
          type: "button",
          className: "btn btn-ghost btn-xs",
          text: "切换目录",
          title: `切换目录：${exactPath}`,
        });
    if (switchBtn) {
      switchBtn.addEventListener("click", () => {
        if (typeof UI.switchWorkspaceToPath === "function") {
          UI.switchWorkspaceToPath(exactPath, false);
        }
      });
    }

    const headTitle = shortHead ? `${label} · ${head}` : label;
    return el("div", { className: `ws-worktree-row${wt.isCurrent ? " is-current" : ""}` }, [
      el("div", { className: "ws-worktree-info" }, [
        el("span", { className: "ws-worktree-branch", title: headTitle }, [
          ...badges,
          el("span", {
            className: "truncate",
            text: `${badges.length ? " " : ""}${displayText}`,
          }),
        ]),
        el("span", {
          className: "mono ws-worktree-path truncate",
          text: middleEllipsizePath(exactPath),
          title: exactPath,
        }),
      ]),
      el("div", { className: "companion-card-actions" }, [copyBtn, fillBtn, switchBtn]),
    ]);
  }

  function renderWorktreesSection() {
    const wtList = $("ws-worktrees-list");
    const summaryEl = $("ws-worktrees-summary");
    const moreWrap = $("ws-worktrees-more-wrap");
    const searchEl = $("ws-worktrees-search");
    const groupEl = $("ws-worktrees-group");
    if (!wtList) return;

    wtList.replaceChildren();
    if (moreWrap) {
      moreWrap.replaceChildren();
      moreWrap.classList.add("is-hidden");
    }

    if (!worktreesState.isGit) {
      if (summaryEl) summaryEl.textContent = "0";
      if (searchEl) searchEl.disabled = true;
      if (groupEl) groupEl.disabled = true;
      wtList.appendChild(el("div", { className: "empty-hint", text: "当前目录不是 Git 仓库。" }));
      return;
    }

    const allRaw = Array.isArray(worktreesState.worktrees) ? worktreesState.worktrees : [];
    const total = allRaw.length;
    if (searchEl) searchEl.disabled = total === 0;
    if (groupEl) groupEl.disabled = total === 0;

    if (total === 0) {
      if (summaryEl) summaryEl.textContent = "共 0 个";
      wtList.appendChild(el("div", { className: "empty-hint", text: "暂无 Worktree 记录。" }));
      return;
    }

    const currentIdx = resolveCurrentWorktreeIndex(allRaw, worktreesState.workspaceRoot);

    const entries = allRaw.map((wt, idx) => ({
      path: String((wt && wt.path) || ""),
      head: String((wt && wt.head) || ""),
      branch: String((wt && wt.branch) || ""),
      is_main: Boolean(wt && wt.is_main),
      isCurrent: currentIdx >= 0 && idx === currentIdx,
    }));

    const query = String((searchEl && searchEl.value) || "").trim().toLowerCase();
    const groupFilter = String((groupEl && groupEl.value) || "all");
    const isFiltered = query.length > 0 || groupFilter !== "all";

    const matched = entries.filter((wt) => {
      if (groupFilter === "branch" && !wt.branch.trim()) return false;
      if (groupFilter === "detached" && Boolean(wt.branch.trim())) return false;
      if (groupFilter === "main" && !wt.is_main) return false;
      if (!query) return true;
      return (
        wt.branch.toLowerCase().includes(query) ||
        wt.path.toLowerCase().includes(query) ||
        wt.head.toLowerCase().includes(query)
      );
    });

    if (summaryEl) {
      summaryEl.textContent = isFiltered
        ? `共 ${total} 个 · 匹配 ${matched.length}`
        : `共 ${total} 个`;
    }

    if (currentIdx === -1) {
      wtList.appendChild(
        el("div", {
          className: "empty-hint ws-worktrees-unknown-hint",
          role: "status",
          text: "无法确定当前目录所属工作树，已保留全部切换入口。",
        })
      );
    }

    if (!matched.length) {
      wtList.appendChild(
        el("div", { className: "empty-hint", text: "没有匹配的工作树，可尝试调整搜索词或分组筛选。" })
      );
      return;
    }

    const pinned = matched.find((wt) => wt.isCurrent) || null;
    const rest = pinned ? matched.filter((wt) => wt !== pinned) : matched;

    if (pinned) {
      wtList.appendChild(buildWorktreeRow(pinned));
    }

    const showGrouped =
      rest.length > 0 && (worktreesExpandedAll || groupFilter === "branch" || query.length > 0);

    if (!showGrouped) {
      const restLimit = Math.max(0, WORKTREES_DEFAULT_VISIBLE_LIMIT - (pinned ? 1 : 0));
      const visibleRest = rest.slice(0, restLimit);
      for (const wt of visibleRest) {
        wtList.appendChild(buildWorktreeRow(wt));
      }
      if (moreWrap && matched.length > WORKTREES_DEFAULT_VISIBLE_LIMIT) {
        const hiddenCount = rest.length - visibleRest.length;
        const expandBtn = el("button", {
          type: "button",
          className: "btn btn-ghost btn-xs full-width",
          text: `查看全部（展开其余 ${hiddenCount} 个，按分组）`,
        });
        expandBtn.addEventListener("click", () => {
          worktreesExpandedAll = true;
          renderWorktreesSection();
        });
        moreWrap.appendChild(expandBtn);
        moreWrap.classList.remove("is-hidden");
      }
      return;
    }

    const buckets = new Map();
    for (const wt of rest) {
      const key = classifyWorktreeGroup(wt);
      if (!buckets.has(key)) buckets.set(key, []);
      buckets.get(key).push(wt);
    }
    const orderedKeys = WORKTREE_GROUP_ORDER.filter((k) => buckets.has(k));
    const autoOpenAll = query.length > 0 || rest.length <= 12;

    for (let i = 0; i < orderedKeys.length; i += 1) {
      const key = orderedKeys[i];
      const items = buckets.get(key);
      const label = WORKTREE_GROUP_LABELS[key] || key;
      const defaultOpen = autoOpenAll || i === 0;
      const isOpen = worktreesGroupOpen.has(key) ? worktreesGroupOpen.get(key) : defaultOpen;

      const details = el("details", { className: "ws-fold-details" });
      details.open = Boolean(isOpen);
      details.addEventListener("toggle", () => {
        worktreesGroupOpen.set(key, details.open);
      });

      const summary = el("summary", {}, [
        el("span", { text: `${label} ` }),
        el("span", { className: "badge badge-subtle mono", text: String(items.length) }),
      ]);
      const groupBody = el("div", { className: "ws-worktrees-list" });
      for (const wt of items) {
        groupBody.appendChild(buildWorktreeRow(wt));
      }
      details.appendChild(summary);
      details.appendChild(groupBody);
      wtList.appendChild(details);
    }

    if (moreWrap && groupFilter !== "branch" && !query && matched.length > WORKTREES_DEFAULT_VISIBLE_LIMIT) {
      const collapseBtn = el("button", {
        type: "button",
        className: "btn btn-ghost btn-xs full-width",
        text: `收起（仅显示前 ${WORKTREES_DEFAULT_VISIBLE_LIMIT} 个）`,
      });
      collapseBtn.addEventListener("click", () => {
        worktreesExpandedAll = false;
        renderWorktreesSection();
      });
      moreWrap.appendChild(collapseBtn);
      moreWrap.classList.remove("is-hidden");
    }
  }

  async function refreshWorkspaceOverview() {
    const ovName = $("ws-overview-name");
    const ovPath = $("ws-overview-path");
    const branchEl = $("ws-git-branch");
    const headEl = $("ws-git-head");
    const dirtyEl = $("ws-git-dirty");
    const wtCountEl = $("ws-git-worktrees-count");
    const wtList = $("ws-worktrees-list");
    if (!ovName && !wtList) return;

    if (typeof UI.renderRecentWorkspaces === "function") UI.renderRecentWorkspaces();
    const reqSeq = ++overviewReqSeq;
    try {
      const info = await API.getWorkspaceGitInfo();
      if (reqSeq !== overviewReqSeq) return;
      const wsRoot = (info && info.workspace_root) || state.workspaceRoot || "";
      if (normalizeWorktreePathForCompare(wsRoot) !== normalizeWorktreePathForCompare(worktreesState.workspaceRoot)) {
        worktreesExpandedAll = false;
        worktreesGroupOpen.clear();
      }
      if (ovName) {
        ovName.textContent =
          typeof UI.workspaceBasename === "function" ? UI.workspaceBasename(wsRoot) : wsRoot || "当前工作区";
      }
      if (ovPath) ovPath.textContent = wsRoot || "暂无";
      if (info && info.is_git) {
        if (branchEl) branchEl.textContent = info.branch || "游离提交";
        if (headEl) headEl.textContent = info.head_sha || "暂无";
        if (dirtyEl) {
          const total = Number(info.changed_count || 0);
          const staged = Number(info.staged_count || 0);
          dirtyEl.textContent = staged > 0 ? `${total}（暂存 ${staged}）` : String(total);
        }
        const worktrees = Array.isArray(info.worktrees) ? info.worktrees : [];
        if (wtCountEl) wtCountEl.textContent = String(worktrees.length);
        worktreesState = {
          isGit: true,
          workspaceRoot: wsRoot,
          worktrees,
        };
        renderWorktreesSection();
      } else {
        if (branchEl) branchEl.textContent = "非 Git";
        if (headEl) headEl.textContent = "—";
        if (dirtyEl) dirtyEl.textContent = "—";
        if (wtCountEl) wtCountEl.textContent = "0";
        worktreesState = {
          isGit: false,
          workspaceRoot: wsRoot,
          worktrees: [],
        };
        renderWorktreesSection();
      }
    } catch (err) {
      if (reqSeq !== overviewReqSeq) return;
      const wsRoot = state.workspaceRoot || "";
      if (ovName) {
        ovName.textContent = wsRoot
          ? typeof UI.workspaceBasename === "function"
            ? UI.workspaceBasename(wsRoot)
            : wsRoot
          : "当前工作区";
      }
      if (ovPath) ovPath.textContent = wsRoot || "—";
      if (branchEl) branchEl.textContent = "—";
      if (headEl) headEl.textContent = "—";
      if (dirtyEl) dirtyEl.textContent = "—";
      if (wtCountEl) wtCountEl.textContent = "—";
      worktreesState = {
        isGit: false,
        workspaceRoot: wsRoot,
        worktrees: [],
      };
      const summaryEl = $("ws-worktrees-summary");
      const moreWrap = $("ws-worktrees-more-wrap");
      if (summaryEl) summaryEl.textContent = "—";
      if (moreWrap) {
        moreWrap.replaceChildren();
        moreWrap.classList.add("is-hidden");
      }
      if (wtList) {
        wtList.replaceChildren(el("div", { className: "empty-hint", text: `读取 Git 状态失败：${err.message}` }));
      }
    }
  }

  function bindCompanionWorkspaceEvents() {
    loadPersistedFileTabs();
    document.querySelectorAll("[data-files-mode]").forEach((btn) => {
      btn.addEventListener("click", () => {
        refreshCompanionFiles(btn.dataset.filesMode);
      });
    });
    const filesRefresh = $("btn-companion-files-refresh");
    if (filesRefresh) {
      filesRefresh.addEventListener("click", () => {
        treeCacheEpoch += 1;
        dirTreeCache.clear();
        const bucket = getSessionTabsBucket();
        for (const tab of bucket.tabs) {
          tab.loadSeq = Number(tab.loadSeq || 0) + 1;
          tab.loading = false;
          tab.loaded = false;
          tab.isError = false;
        }
        const activeTab = bucket.tabs.find((t) => t.key === bucket.activeKey);
        if (activeTab) {
          if (activeTab.kind === "file") {
            const savedLine = activeTab.line;
            openFileTab(activeTab.path, {
              kind: "file",
              literal: true,
              forceReload: true,
            });
            if (savedLine) {
              activeTab.line = savedLine;
            }
          } else {
            showFilePreview(activeTab.title, "正在读取…", activeTab.path, {
              isDiff: activeTab.isDiff,
              line: activeTab.line || 0,
              isError: true,
            });
            loadTabContent(activeTab);
          }
        }
        refreshCompanionFiles(undefined, { reloadExpanded: true });
      });
    }
    const filesReview = $("btn-companion-files-review");
    if (filesReview) {
      filesReview.addEventListener("click", () => {
        if (typeof UI.openReviewWorkbench === "function") UI.openReviewWorkbench();
      });
    }
    const filesFilter = $("companion-files-filter");
    if (filesFilter) {
      filesFilter.addEventListener("input", () => {
        clearTimeout(filesFilterTimer);
        filesFilterTimer = setTimeout(() => refreshCompanionFiles(), 160);
      });
    }
    const quoteBtn = $("btn-companion-file-quote");
    if (quoteBtn) quoteBtn.addEventListener("click", () => quotePathToComposer(previewPath));
    const copyPathBtn = $("btn-companion-file-copy-path");
    if (copyPathBtn) {
      copyPathBtn.addEventListener("click", async () => {
        if (!previewPath) return;
        const ok =
          typeof UI.copyTextWithFallback === "function"
            ? await UI.copyTextWithFallback(previewPath)
            : false;
        showToast(ok ? `已复制路径：${previewPath}` : "复制失败", !ok);
      });
    }
    const revealBtn = $("btn-companion-file-reveal");
    if (revealBtn) {
      revealBtn.addEventListener("click", async () => {
        if (!previewPath) return;
        try {
          const res = await API.revealWorkspacePath(previewPath);
          if (!res || !res.ok) showToast((res && res.error) || "无法打开文件位置", true);
        } catch (err) {
          showToast(`打开位置失败: ${err.message}`, true);
        }
      });
    }
    const closePreviewBtn = $("btn-companion-file-close");
    if (closePreviewBtn) {
      closePreviewBtn.addEventListener("click", () => {
        const bucket = getSessionTabsBucket();
        if (bucket.activeKey) closeFileTab(bucket.activeKey);
        else closeFilePreview();
      });
    }
    const closeAllTabsBtn = $("btn-companion-file-close-all");
    if (closeAllTabsBtn) closeAllTabsBtn.addEventListener("click", closeAllFileTabs);

    const wsRevealRoot = $("btn-ws-reveal-root");
    if (wsRevealRoot) {
      wsRevealRoot.addEventListener("click", async () => {
        try {
          const res = await API.revealWorkspacePath("");
          if (!res || !res.ok) showToast((res && res.error) || "无法打开目录", true);
        } catch (err) {
          showToast(`打开目录失败: ${err.message}`, true);
        }
      });
    }
    const wsCopyPath = $("btn-ws-copy-path");
    if (wsCopyPath) {
      wsCopyPath.addEventListener("click", async () => {
        const p = state.workspaceRoot || "";
        if (!p) return;
        const ok = typeof UI.copyTextWithFallback === "function" ? await UI.copyTextWithFallback(p) : false;
        showToast(ok ? "已复制工作区路径" : "复制失败", !ok);
      });
    }
    const wsRefreshOv = $("btn-ws-refresh-overview");
    if (wsRefreshOv) wsRefreshOv.addEventListener("click", () => refreshWorkspaceOverview());
    const wtSearch = $("ws-worktrees-search");
    if (wtSearch) {
      wtSearch.addEventListener("input", () => renderWorktreesSection());
    }
    const wtGroup = $("ws-worktrees-group");
    if (wtGroup) {
      wtGroup.addEventListener("change", () => renderWorktreesSection());
    }
    const wsOpenFiles = $("btn-ws-open-files");
    if (wsOpenFiles) {
      wsOpenFiles.addEventListener("click", () => {
        if (typeof UI.setInspectorOpen === "function") UI.setInspectorOpen(false);
        if (typeof UI.openFilesInCompanion === "function") UI.openFilesInCompanion("files");
      });
    }
    const wsOpenReview = $("btn-ws-open-review");
    if (wsOpenReview) {
      wsOpenReview.addEventListener("click", () => {
        if (typeof UI.openReviewWorkbench === "function") UI.openReviewWorkbench();
      });
    }
    const wsOpenTerminal = $("btn-ws-open-terminal");
    if (wsOpenTerminal) {
      wsOpenTerminal.addEventListener("click", () => {
        if (typeof UI.setInspectorOpen === "function") UI.setInspectorOpen(false);
        if (typeof UI.setCompanionOpen === "function") UI.setCompanionOpen(true, "terminal");
      });
    }

    const subRefresh = $("btn-companion-subagents-refresh");
    if (subRefresh) subRefresh.addEventListener("click", () => refreshCompanionSubagents());
    const closeSubDetail = $("btn-companion-subagent-detail-close");
    if (closeSubDetail) closeSubDetail.addEventListener("click", closeSubagentDetail);
  }

  Object.assign(UI, {
    normalizeWorktreePathForCompare,
    resolveCurrentWorktreeIndex,
    resetCompanionFileTree,
    openFileInCompanion,
    openFileTab,
    closeFileTab,
    closeAllFileTabs,
    restoreCompanionWorkspaceForSession,
    refreshWorkspaceOverview,
    refreshCompanionFiles,
    refreshCompanionSubagents,
    focusSubagentJob,
    upsertInlineSubagentCard,
    bindCompanionWorkspaceEvents,
  });
})();
