(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { API, ALLOWED_IMAGE_TYPES, state, el, $, showToast } = UI;

  const DRAFTS_STORAGE_KEY = "soma.drafts.v1";
  const HISTORY_STORAGE_KEY = "soma.promptHistory.v1";
  const MAX_DRAFTS = 30;
  const MAX_HISTORY = 50;
  const MAX_TEXT_ATTACHMENT_BYTES = 512 * 1024;

  const TEXT_MIME_EXACT = new Set([
    "application/json",
    "application/ld+json",
    "application/javascript",
    "application/x-javascript",
    "application/typescript",
    "application/xml",
    "application/xhtml+xml",
    "application/yaml",
    "application/x-yaml",
    "application/toml",
    "application/x-sh",
    "application/x-shellscript",
    "application/sql",
    "application/graphql",
  ]);

  const TEXT_FILE_EXTS = new Set([
    "txt", "md", "markdown", "mdx", "json", "jsonl", "jsonc", "json5",
    "js", "mjs", "cjs", "jsx", "ts", "mts", "cts", "tsx",
    "rs", "py", "pyi", "go", "java", "kt", "kts", "scala", "swift",
    "c", "h", "cc", "cpp", "cxx", "hpp", "hh", "cs", "rb", "php", "lua", "r",
    "sh", "bash", "zsh", "fish", "ps1", "bat", "cmd",
    "html", "htm", "css", "scss", "sass", "less", "svg", "xml",
    "yaml", "yml", "toml", "ini", "cfg", "conf", "env", "properties",
    "sql", "graphql", "gql", "proto", "csv", "tsv", "log", "diff", "patch",
    "dockerfile", "makefile", "cmake", "gitignore", "gitattributes", "editorconfig",
  ]);

  const TEXT_BASENAMES = new Set([
    "dockerfile", "makefile", "rakefile", "gemfile", "procfile",
    "cmakelists.txt", "license", "readme", "changelog",
  ]);

  if (!(state.queuedMessages instanceof Map)) {
    state.queuedMessages = new Map();
  }
  if (!(state.pendingSteerBySession instanceof Map)) {
    state.pendingSteerBySession = new Map();
  }
  if (!(state.textAttachmentEpochBySession instanceof Map)) {
    state.textAttachmentEpochBySession = new Map();
  }
  if (!(state.geekSessionDrafts instanceof Map)) {
    state.geekSessionDrafts = new Map();
  }
  if (!(state.geekDraftVersionBySession instanceof Map)) {
    state.geekDraftVersionBySession = new Map();
  }
  if (!Array.isArray(state.stagedTextAttachments)) {
    state.stagedTextAttachments = [];
  }

  let steerOpSeq = 0;

  function getPendingSteerMap() {
    if (!(state.pendingSteerBySession instanceof Map)) {
      state.pendingSteerBySession = new Map();
    }
    return state.pendingSteerBySession;
  }

  function getTextAttEpoch(sessionId) {
    if (!(state.textAttachmentEpochBySession instanceof Map)) {
      state.textAttachmentEpochBySession = new Map();
    }
    return sessionId ? Number(state.textAttachmentEpochBySession.get(sessionId) || 0) : 0;
  }

  function bumpTextAttEpoch(sessionId) {
    if (!sessionId) return 0;
    const next = getTextAttEpoch(sessionId) + 1;
    state.textAttachmentEpochBySession.set(sessionId, next);
    return next;
  }

  let slashCatalog = [];
  let dynamicSlashLoadedFor = null;
  let slashCatalogSeq = 0;
  let suggestItems = [];
  let suggestActiveIdx = 0;
  let suggestContext = null; // { kind: "slash"|"file", start: number, end: number, query: string }
  let fileFetchTimer = null;
  let fileFetchSeq = 0;
  let historyCursor = -1;
  let historyDraftStash = "";
  let stageDragDepth = 0;
  let queueIdSeq = 0;
  let textAttSeq = 0;
  let textAttGen = 0;

  function loadPersistedDrafts() {
    if (state.sessionDrafts && state.sessionDrafts.size > 0) return;
    try {
      const raw = localStorage.getItem(DRAFTS_STORAGE_KEY);
      if (!raw) return;
      const parsed = JSON.parse(raw);
      if (!parsed || typeof parsed !== "object") return;
      for (const [k, v] of Object.entries(parsed)) {
        if (typeof v === "string" && v.length > 0) {
          state.sessionDrafts.set(k, v);
        }
      }
    } catch {
      // Ignore storage errors.
    }
  }

  function persistDrafts() {
    try {
      const entries = Array.from(state.sessionDrafts.entries()).slice(-MAX_DRAFTS);
      const obj = {};
      for (const [k, v] of entries) {
        if (v && v.length > 0) obj[k] = v;
      }
      localStorage.setItem(DRAFTS_STORAGE_KEY, JSON.stringify(obj));
    } catch {
      // Ignore storage quota errors.
    }
  }

  function notifyDraftMutated(sessionId, reason) {
    if (!sessionId) return;
    if (typeof UI.bumpSessionDraftVersion === "function") {
      UI.bumpSessionDraftVersion(sessionId);
    }
    if (
      state.pendingFirstMessage &&
      typeof state.pendingFirstMessage === "object" &&
      state.pendingFirstMessage.sessionId === sessionId &&
      typeof UI.clearPendingFirstMessageIntent === "function"
    ) {
      UI.clearPendingFirstMessageIntent(reason || "draft_changed");
    }
  }

  function getGeekDraftMap() {
    if (!(state.geekSessionDrafts instanceof Map)) {
      state.geekSessionDrafts = new Map();
    }
    return state.geekSessionDrafts;
  }

  function saveGeekDraft(sessionId, textOverride) {
    if (!sessionId) return;
    const geekInput = $("geek-input");
    let text;
    if (textOverride !== undefined) {
      text = String(textOverride);
    } else if (state.activeSessionId === sessionId && geekInput) {
      text = geekInput.value;
    } else {
      return;
    }
    const map = getGeekDraftMap();
    const prev = map.get(sessionId) || "";
    if (text && text.length > 0) {
      if (map.has(sessionId)) map.delete(sessionId);
      map.set(sessionId, text);
      while (map.size > MAX_DRAFTS) {
        const firstKey = map.keys().next().value;
        map.delete(firstKey);
      }
    } else {
      map.delete(sessionId);
    }
    if (text !== prev && typeof UI.bumpGeekDraftVersion === "function") {
      UI.bumpGeekDraftVersion(sessionId);
    }
  }

  function restoreGeekDraft(sessionId) {
    const geekInput = $("geek-input");
    if (!geekInput) return;
    const draft = sessionId ? (getGeekDraftMap().get(sessionId) || "") : "";
    geekInput.value = draft;
  }

  function clearGeekDraft(sessionId) {
    if (!sessionId) return;
    const map = getGeekDraftMap();
    const had = map.has(sessionId);
    map.delete(sessionId);
    if (had && typeof UI.bumpGeekDraftVersion === "function") {
      UI.bumpGeekDraftVersion(sessionId);
    }
    if (state.activeSessionId === sessionId) {
      const geekInput = $("geek-input");
      if (geekInput) geekInput.value = "";
    }
  }

  function saveSessionDraft(sessionId, textOverride) {
    if (!sessionId) return;
    const input = $("studio-input");
    const prev = state.sessionDrafts.get(sessionId) || "";
    const text = textOverride !== undefined ? String(textOverride) : input ? input.value : "";
    if (text && text.length > 0) {
      if (state.sessionDrafts.has(sessionId)) state.sessionDrafts.delete(sessionId);
      state.sessionDrafts.set(sessionId, text);
      while (state.sessionDrafts.size > MAX_DRAFTS) {
        const firstKey = state.sessionDrafts.keys().next().value;
        state.sessionDrafts.delete(firstKey);
      }
    } else {
      state.sessionDrafts.delete(sessionId);
    }
    if (text !== prev) {
      notifyDraftMutated(sessionId, "draft_changed");
    }
    if (textOverride === undefined && state.activeSessionId === sessionId) {
      saveGeekDraft(sessionId);
    }
    persistDrafts();
  }

  function restoreSessionDraft(sessionId) {
    loadPersistedDrafts();
    const input = $("studio-input");
    if (input) {
      const draft = sessionId ? state.sessionDrafts.get(sessionId) || "" : "";
      input.value = draft;
    }
    restoreGeekDraft(sessionId);
    historyCursor = -1;
    historyDraftStash = "";
    syncComposerSendState();
    renderQueueDock();
  }

  function clearSessionDraft(sessionId) {
    if (!sessionId) return;
    state.sessionDrafts.delete(sessionId);
    notifyDraftMutated(sessionId, "draft_cleared");
    persistDrafts();
  }

  function saveSessionAttachments(sessionId) {
    if (!sessionId) return;
    if (!(state.sessionAttachments instanceof Map)) state.sessionAttachments = new Map();
    if (!(state.sessionTextAttachments instanceof Map)) state.sessionTextAttachments = new Map();
    const imgList = Array.isArray(state.stagedAttachments)
      ? state.stagedAttachments
          .filter((a) => a && (!a.sessionId || a.sessionId === sessionId))
          .map((a) => (a.sessionId ? a : { ...a, sessionId }))
      : [];
    const txtList = Array.isArray(state.stagedTextAttachments)
      ? state.stagedTextAttachments
          .filter((a) => a && (!a.sessionId || a.sessionId === sessionId))
          .map((a) => (a.sessionId ? a : { ...a, sessionId }))
      : [];
    if (imgList.length > 0) state.sessionAttachments.set(sessionId, imgList);
    else state.sessionAttachments.delete(sessionId);
    if (txtList.length > 0) state.sessionTextAttachments.set(sessionId, txtList);
    else state.sessionTextAttachments.delete(sessionId);
  }

  function restoreSessionAttachments(sessionId) {
    if (!(state.sessionAttachments instanceof Map)) state.sessionAttachments = new Map();
    if (!(state.sessionTextAttachments instanceof Map)) state.sessionTextAttachments = new Map();
    state.stagedAttachments = sessionId && state.sessionAttachments.has(sessionId)
      ? state.sessionAttachments.get(sessionId)
          .filter((a) => a && (!a.sessionId || a.sessionId === sessionId))
          .map((a) => (a.sessionId ? a : { ...a, sessionId }))
      : [];
    state.stagedTextAttachments = sessionId && state.sessionTextAttachments.has(sessionId)
      ? state.sessionTextAttachments.get(sessionId)
          .filter((a) => a && (!a.sessionId || a.sessionId === sessionId))
          .map((a) => (a.sessionId ? a : { ...a, sessionId }))
      : [];
    if (typeof UI.renderStagedAttachments === "function") {
      UI.renderStagedAttachments();
    }
    renderQueueDock();
    syncComposerSendState();
  }

  function loadPromptHistory() {
    if (Array.isArray(state.promptHistory) && state.promptHistory.length > 0) return;
    try {
      const raw = localStorage.getItem(HISTORY_STORAGE_KEY);
      if (!raw) return;
      const parsed = JSON.parse(raw);
      if (Array.isArray(parsed)) {
        state.promptHistory = parsed.filter((x) => typeof x === "string" && x.trim().length > 0).slice(-MAX_HISTORY);
      }
    } catch {
      // Ignore storage errors.
    }
  }

  function recordPromptHistory(text) {
    const clean = String(text || "").trim();
    if (!clean) return;
    loadPromptHistory();
    const arr = Array.isArray(state.promptHistory) ? state.promptHistory : [];
    if (arr[arr.length - 1] !== clean) {
      arr.push(clean);
    }
    state.promptHistory = arr.slice(-MAX_HISTORY);
    historyCursor = -1;
    historyDraftStash = "";
    try {
      localStorage.setItem(HISTORY_STORAGE_KEY, JSON.stringify(state.promptHistory));
    } catch {
      // Ignore storage errors.
    }
  }

  function syncComposerSendState() {
    const input = $("studio-input");
    const sendBtn = $("btn-studio-send");
    if (!sendBtn) return;
    const hasText = Boolean(input && input.value.trim().length > 0);
    const hasAtt = Boolean(state.stagedAttachments && state.stagedAttachments.length > 0);
    const hasTextAtt = Boolean(state.stagedTextAttachments && state.stagedTextAttachments.length > 0);
    const ready = hasText || hasAtt || hasTextAtt;
    sendBtn.classList.toggle("is-ready", ready);
    sendBtn.disabled = !ready;
  }

  function formatByteSize(bytes) {
    const n = Number(bytes || 0);
    if (!Number.isFinite(n) || n < 1024) return `${Math.max(0, Math.round(n))} B`;
    if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KiB`;
    return `${(n / (1024 * 1024)).toFixed(1)} MiB`;
  }

  function fileExtensionOf(name) {
    const base = String(name || "").trim();
    const dot = base.lastIndexOf(".");
    if (dot <= 0 || dot === base.length - 1) return "";
    return base.slice(dot + 1).toLowerCase();
  }

  function isSupportedTextFile(file) {
    if (!file) return false;
    const mime = String(file.type || "").toLowerCase().trim();
    if (mime.startsWith("text/") || TEXT_MIME_EXACT.has(mime)) return true;
    const name = String(file.name || "").trim();
    const ext = fileExtensionOf(name);
    if (ext && TEXT_FILE_EXTS.has(ext)) return true;
    if (TEXT_BASENAMES.has(name.toLowerCase())) return true;
    return false;
  }

  function readFileAsText(file) {
    if (typeof file.text === "function") {
      return file.text();
    }
    return new Promise((resolve, reject) => {
      const reader = new FileReader();
      reader.onload = () => resolve(String(reader.result || ""));
      reader.onerror = () => reject(new Error("读取文本文件失败"));
      reader.readAsText(file);
    });
  }

  function getSessionQueue(sessionId) {
    if (!(state.queuedMessages instanceof Map)) {
      state.queuedMessages = new Map();
    }
    if (!sessionId) return [];
    const list = state.queuedMessages.get(sessionId);
    return Array.isArray(list) ? list : [];
  }

  function ensureQueueDockElement() {
    let dock = $("composer-queue-dock");
    if (dock) return dock;
    const composerWrap = $("composer-wrap") || document.querySelector(".composer-wrap");
    if (!composerWrap || !composerWrap.parentNode) return null;
    dock = el("div", {
      id: "composer-queue-dock",
      className: "composer-queue-dock studio-only is-hidden",
      role: "region",
      "aria-label": "待发送队列与文本附件",
    });
    composerWrap.parentNode.insertBefore(dock, composerWrap);
    return dock;
  }

  function ensureStageDropOverlay() {
    let overlay = $("stage-drop-overlay");
    if (overlay) return overlay;
    const stage = document.querySelector(".center-stage");
    if (!stage) return null;
    overlay = el(
      "div",
      {
        id: "stage-drop-overlay",
        className: "stage-drop-overlay studio-only is-hidden",
        "aria-hidden": "true",
      },
      [
        el("div", { className: "stage-drop-card" }, [
          el("div", { className: "stage-drop-title", text: "释放以上传图片或附加文本/代码文件" }),
          el("div", {
            className: "stage-drop-sub",
            text: "支持 PNG/JPEG/WebP 图片，以及 ≤ 512 KiB 的文本、代码、Markdown、JSON 文件",
          }),
        ]),
      ]
    );
    stage.appendChild(overlay);
    return overlay;
  }

  function setStageDropOverlayVisible(visible) {
    const overlay = ensureStageDropOverlay();
    if (!overlay) return;
    overlay.classList.toggle("is-hidden", !visible);
    overlay.setAttribute("aria-hidden", String(!visible));
  }

  function insertOrderedUniqueText(list, att) {
    const out = Array.isArray(list) ? list.filter((x) => x && x.id !== att.id) : [];
    out.push(att);
    out.sort((a, b) => (Number(a._batchOrder) || 0) - (Number(b._batchOrder) || 0));
    return out;
  }

  function restoreStagedTextAttachments(sessionId, list) {
    const sid = sessionId || state.activeSessionId;
    if (!sid) return;
    if (!(state.sessionTextAttachments instanceof Map)) state.sessionTextAttachments = new Map();
    const epoch = getTextAttEpoch(sid);
    const clean = Array.isArray(list)
      ? list
          .filter((a) => a && a.name && (!a.sessionId || a.sessionId === sid))
          .map((a, idx) => ({
            ...a,
            sessionId: sid,
            draftEpoch: epoch,
            _batchOrder: Number(a._batchOrder !== undefined ? a._batchOrder : idx),
          }))
      : [];
    if (clean.length > 0) state.sessionTextAttachments.set(sid, clean.slice());
    else state.sessionTextAttachments.delete(sid);
    if (state.activeSessionId === sid) {
      state.stagedTextAttachments = clean.slice();
      renderQueueDock();
      syncComposerSendState();
    }
  }

  function cloneTaggedImages(sessionId, images) {
    if (!Array.isArray(images)) return [];
    return images
      .filter((a) => a && a.id && (!a.sessionId || a.sessionId === sessionId))
      .map((a) => ({ ...a, sessionId }));
  }

  function cloneTaggedTexts(sessionId, texts) {
    if (!Array.isArray(texts)) return [];
    return texts
      .filter((a) => a && (!a.sessionId || a.sessionId === sessionId))
      .map((a) => ({ ...a, sessionId }));
  }

  function getStashedDraftMap() {
    if (!(state.stashedDraftsBySession instanceof Map)) state.stashedDraftsBySession = new Map();
    return state.stashedDraftsBySession;
  }

  function getEditingQueueMap() {
    if (!(state.editingQueueItemBySession instanceof Map)) state.editingQueueItemBySession = new Map();
    return state.editingQueueItemBySession;
  }

  function getFailedSubmissionsMap() {
    if (!(state.failedSubmissionsBySession instanceof Map)) state.failedSubmissionsBySession = new Map();
    return state.failedSubmissionsBySession;
  }

  function getFailureNoticesMap() {
    if (!(state.sessionFailureNotices instanceof Map)) state.sessionFailureNotices = new Map();
    return state.sessionFailureNotices;
  }

  function classifyComposerSubmission(opts) {
    const opt = opts && typeof opts === "object" ? opts : {};
    const sid = opt.sessionId || state.activeSessionId;
    const raw = String(opt.rawText || "").trim();
    const images = cloneTaggedImages(sid, opt.images);
    const textAttachments = cloneTaggedTexts(sid, opt.textAttachments);
    const attachmentIds = images.map((a) => a.id);
    const kind = opt.kindOverride === "command" || opt.kindOverride === "message"
      ? opt.kindOverride
      : images.length === 0 && textAttachments.length === 0 && raw.startsWith("/")
        ? "command"
        : "message";
    const content = kind === "message" && textAttachments.length > 0
      ? buildMessageWithTextAttachments(raw, sid, textAttachments)
      : raw;
    if (!content.trim() && images.length > 0) {
      return {
        ok: false,
        reason: "image_requires_text",
        kind: "message",
        rawText: raw,
        content: "",
        images,
        attachmentIds,
        textAttachments,
      };
    }
    if (!content.trim() && images.length === 0 && textAttachments.length === 0) {
      return {
        ok: false,
        reason: "empty",
        kind,
        rawText: raw,
        content: "",
        images,
        attachmentIds,
        textAttachments,
      };
    }
    return {
      ok: true,
      reason: "",
      kind,
      rawText: raw,
      content,
      images,
      attachmentIds,
      textAttachments,
    };
  }

  function replaceSessionComposer(sid, payload) {
    const p = payload && typeof payload === "object" ? payload : {};
    const nextRaw = p.rawText !== undefined ? String(p.rawText) : "";
    const nextImgs = cloneTaggedImages(sid, p.images);
    const nextTxts = cloneTaggedTexts(sid, p.textAttachments);
    if (typeof UI.replaceStagedImages === "function") {
      UI.replaceStagedImages(sid, nextImgs);
    } else if (typeof UI.restoreStagedImages === "function") {
      UI.restoreStagedImages(sid, nextImgs, { replace: true });
    } else {
      if (!(state.sessionAttachments instanceof Map)) state.sessionAttachments = new Map();
      if (nextImgs.length > 0) state.sessionAttachments.set(sid, nextImgs.slice());
      else state.sessionAttachments.delete(sid);
      if (state.activeSessionId === sid) {
        state.stagedAttachments = nextImgs.slice();
        if (typeof UI.renderStagedAttachments === "function") UI.renderStagedAttachments();
      }
    }
    restoreStagedTextAttachments(sid, nextTxts);
    saveSessionDraft(sid, nextRaw);
    if (state.activeSessionId === sid) {
      const input = $("studio-input");
      if (input) {
        input.value = nextRaw;
        if (typeof input.focus === "function") input.focus();
        if (typeof input.setSelectionRange === "function") {
          input.setSelectionRange(input.value.length, input.value.length);
        }
      }
      syncComposerSendState();
      renderQueueDock();
    }
  }

  function insertItemAtQueueIndex(sid, item, index) {
    if (!sid || !item) return;
    if (!(state.queuedMessages instanceof Map)) state.queuedMessages = new Map();
    let list = state.queuedMessages.get(sid);
    if (!Array.isArray(list)) {
      list = [];
      state.queuedMessages.set(sid, list);
    }
    const filtered = list.filter((it) => it && it.id !== item.id);
    const safeIdx = Math.max(0, Math.min(typeof index === "number" ? index : filtered.length, filtered.length));
    filtered.splice(safeIdx, 0, item);
    state.queuedMessages.set(sid, filtered);
  }

  function getSessionStashedDrafts(sid) {
    if (!sid) return [];
    const map = getStashedDraftMap();
    const cur = map.get(sid);
    if (!cur) return [];
    if (Array.isArray(cur)) return cur;
    // Compat: normalize legacy single-object stash into array.
    const arr = [cur];
    map.set(sid, arr);
    return arr;
  }

  function setSessionStashedDrafts(sid, arr) {
    if (!sid) return;
    const map = getStashedDraftMap();
    if (Array.isArray(arr) && arr.length > 0) map.set(sid, arr);
    else map.delete(sid);
  }

  function isSameStashContent(a, b) {
    if (!a || !b) return false;
    if (String(a.source || "studio") !== String(b.source || "studio")) return false;
    if (String(a.kind || "draft") !== String(b.kind || "draft")) return false;
    if (String(a.originQueueItemId || "") !== String(b.originQueueItemId || "")) return false;
    if (String(a.rawText || "") !== String(b.rawText || "")) return false;
    const aImgs = Array.isArray(a.images) ? a.images.map((x) => x && x.id).join(",") : "";
    const bImgs = Array.isArray(b.images) ? b.images.map((x) => x && x.id).join(",") : "";
    if (aImgs !== bImgs) return false;
    const aTxts = Array.isArray(a.textAttachments) ? a.textAttachments.map((x) => `${x.name}:${x.content}`).join("|") : "";
    const bTxts = Array.isArray(b.textAttachments) ? b.textAttachments.map((x) => `${x.name}:${x.content}`).join("|") : "";
    return aTxts === bTxts;
  }

  function pushStashedDraft(sid, payload) {
    if (!sid || !payload) return null;
    const source = payload.source === "geek" ? "geek" : "studio";
    const kind = payload.kind === "edit_draft" ? "edit_draft" : "draft";
    const rawText = payload.rawText !== undefined ? String(payload.rawText) : "";
    const images = source === "geek" ? [] : cloneTaggedImages(sid, payload.images);
    const textAttachments = source === "geek" ? [] : cloneTaggedTexts(sid, payload.textAttachments);
    if (!rawText.trim() && !images.length && !textAttachments.length) return null;
    const entry = {
      id: payload.id || `stash-${Date.now()}-${++queueIdSeq}`,
      sessionId: sid,
      source,
      kind,
      originQueueItemId: payload.originQueueItemId || null,
      rawText,
      images,
      textAttachments,
      createdAt: Number(payload.createdAt || Date.now()),
    };
    const arr = getSessionStashedDrafts(sid).slice();
    if (arr.length > 0 && isSameStashContent(arr[0], entry)) {
      return arr[0];
    }
    arr.unshift(entry);
    setSessionStashedDrafts(sid, arr);
    return entry;
  }

  function readLiveStudioComposer(sid) {
    const input = $("studio-input");
    const isActive = state.activeSessionId === sid;
    const rawText = isActive && input ? input.value : (state.sessionDrafts.get(sid) || "");
    const images = cloneTaggedImages(
      sid,
      isActive ? state.stagedAttachments : (state.sessionAttachments instanceof Map ? state.sessionAttachments.get(sid) : [])
    );
    const textAttachments = cloneTaggedTexts(
      sid,
      isActive ? state.stagedTextAttachments : (state.sessionTextAttachments instanceof Map ? state.sessionTextAttachments.get(sid) : [])
    );
    return { rawText, images, textAttachments };
  }

  function isEditedComposerDirty(sid, edit) {
    const live = readLiveStudioComposer(sid);
    if (!edit || !edit.originalItem) {
      return {
        dirty: live.rawText.trim().length > 0 || live.images.length > 0 || live.textAttachments.length > 0,
        live,
      };
    }
    const orig = edit.originalItem;
    const origRaw = orig.rawText !== undefined ? String(orig.rawText) : String(orig.text || "");
    const origImgs = Array.isArray(orig.images) ? orig.images.map((x) => x && x.id).join(",") : "";
    const liveImgs = live.images.map((x) => x && x.id).join(",");
    const origTxts = Array.isArray(orig.textAttachments) ? orig.textAttachments.map((x) => `${x.name}:${x.content}`).join("|") : "";
    const liveTxts = live.textAttachments.map((x) => `${x.name}:${x.content}`).join("|");
    const dirty = String(live.rawText || "") !== origRaw || liveImgs !== origImgs || liveTxts !== origTxts;
    return { dirty, live };
  }

  function preserveActiveEditIfDirty(sid, edit) {
    if (!sid || !edit) return null;
    const editMap = getEditingQueueMap();
    if (edit.originalItem) {
      insertItemAtQueueIndex(sid, edit.originalItem, edit.originalIndex);
    }
    const { dirty, live } = isEditedComposerDirty(sid, edit);
    let stashedEdit = null;
    if (dirty) {
      stashedEdit = pushStashedDraft(sid, {
        source: "studio",
        kind: "edit_draft",
        rawText: live.rawText,
        images: live.images,
        textAttachments: live.textAttachments,
        originQueueItemId: edit.originalItem ? edit.originalItem.id : null,
      });
    }
    editMap.delete(sid);
    return stashedEdit;
  }

  function startQueueItemEdit(sid, itemId) {
    if (!sid || !itemId) return false;
    if (typeof UI.hasPendingAttachmentBatch === "function" && UI.hasPendingAttachmentBatch(sid)) {
      showToast("附件仍在上传中，请稍候完成后再编辑队列项", true);
      return false;
    }
    const editMap = getEditingQueueMap();
    const prevEdit = editMap.get(sid);
    const isReentry = Boolean(prevEdit && prevEdit.originalItem && prevEdit.originalItem.id === itemId);
    const queue = getSessionQueue(sid);
    const idx = queue.findIndex((it) => it && it.id === itemId);
    if (idx < 0 && !isReentry) return false;
    const item = idx >= 0 ? queue[idx] : prevEdit.originalItem;
    const live = readLiveStudioComposer(sid);
    const hasLiveContent = live.rawText.trim().length > 0 || live.images.length > 0 || live.textAttachments.length > 0;
    let stashedDraftId = null;
    let stashedEdit = null;

    if (prevEdit && prevEdit.originalItem) {
      // P0-3: return previous item AND preserve any uncommitted edits before switching edits.
      stashedEdit = preserveActiveEditIfDirty(sid, prevEdit);
      stashedDraftId = prevEdit.stashedDraftId || null;
    } else if (hasLiveContent) {
      // P0-3: push into per-session stash array — NEVER overwrite earlier stashed drafts!
      const stashed = pushStashedDraft(sid, {
        source: "studio",
        kind: "draft",
        rawText: live.rawText,
        images: live.images,
        textAttachments: live.textAttachments,
      });
      stashedDraftId = stashed ? stashed.id : null;
    }

    const updatedQueue = getSessionQueue(sid);
    const actualIdx = updatedQueue.findIndex((it) => it && it.id === itemId);
    if (actualIdx >= 0) updatedQueue.splice(actualIdx, 1);
    if (updatedQueue.length === 0 && state.queuedMessages instanceof Map) {
      state.queuedMessages.delete(sid);
    }
    const steerMap = getPendingSteerMap();
    const pending = steerMap.get(sid);
    if (pending && pending.item && pending.item.id === itemId) steerMap.delete(sid);

    editMap.set(sid, {
      originalItem: item,
      originalIndex: actualIdx >= 0 ? actualIdx : idx,
      sessionId: sid,
      stashedDraftId,
    });

    const nextText = item.rawText !== undefined ? item.rawText : item.text;
    replaceSessionComposer(sid, {
      rawText: nextText,
      images: item.images || [],
      textAttachments: item.textAttachments || [],
    });
    if (state.activeSessionId === sid) {
      if (stashedEdit) {
        showToast("已暂存编辑中未提交改稿（不会自动发送），原队列项已放回队列");
      } else {
        showToast(stashedDraftId ? "已暂存原草稿（不会自动发送），可随时恢复" : "正在编辑队列消息（不会自动发送）");
      }
    }
    return true;
  }

  function cancelQueueItemEdit(sid) {
    const targetSid = sid || state.activeSessionId;
    if (!targetSid) return false;
    const editMap = getEditingQueueMap();
    const edit = editMap.get(targetSid);
    if (!edit) return false;
    const stashedEdit = preserveActiveEditIfDirty(targetSid, edit);
    const arr = getSessionStashedDrafts(targetSid).slice();
    const stashIdx = edit.stashedDraftId ? arr.findIndex((x) => x && x.id === edit.stashedDraftId) : -1;
    if (stashIdx >= 0) {
      const [stash] = arr.splice(stashIdx, 1);
      setSessionStashedDrafts(targetSid, arr);
      replaceSessionComposer(targetSid, {
        rawText: stash.rawText,
        images: stash.images,
        textAttachments: stash.textAttachments,
      });
    } else {
      replaceSessionComposer(targetSid, { rawText: "", images: [], textAttachments: [] });
    }
    if (state.activeSessionId === targetSid) {
      showToast(stashedEdit ? "已取消编辑，未提交改稿已暂存（不会自动发送），原消息已放回队列" : "已取消编辑，原消息已放回队列");
    }
    return true;
  }

  function finishQueueItemEdit(sid) {
    const targetSid = sid || state.activeSessionId;
    if (!targetSid) return false;
    const editMap = getEditingQueueMap();
    if (!editMap.has(targetSid)) return false;
    editMap.delete(targetSid);
    if (state.activeSessionId === targetSid) renderQueueDock();
    return true;
  }

  function restoreStashedDraft(sid, stashId) {
    const targetSid = sid || state.activeSessionId;
    if (!targetSid) return false;
    const arr = getSessionStashedDrafts(targetSid).slice();
    if (!arr.length) return false;
    const idx = stashId ? arr.findIndex((x) => x && x.id === stashId) : 0;
    if (idx < 0) return false;
    const candidate = arr[idx];

    if (candidate && candidate.source === "geek") {
      const [stash] = arr.splice(idx, 1);
      setSessionStashedDrafts(targetSid, arr);
      const geekInput = $("geek-input");
      const isActive = state.activeSessionId === targetSid;
      const liveGeek = isActive && geekInput ? geekInput.value : (getGeekDraftMap().get(targetSid) || "");
      if (liveGeek.trim().length > 0) {
        pushStashedDraft(targetSid, {
          source: "geek",
          kind: "draft",
          rawText: liveGeek,
          images: [],
          textAttachments: [],
        });
      }
      saveGeekDraft(targetSid, stash.rawText || "");
      if (isActive && geekInput) {
        geekInput.value = stash.rawText || "";
        if (typeof geekInput.focus === "function") geekInput.focus();
      }
      if (isActive) {
        renderQueueDock();
        showToast(`已恢复 Geek 草稿到会话 ${targetSid} 的 Geek 命令框（不会自动发送）`);
      }
      return true;
    }

    if (typeof UI.hasPendingAttachmentBatch === "function" && UI.hasPendingAttachmentBatch(targetSid)) {
      showToast("附件仍在上传中，请稍候完成后再恢复草稿", true);
      return false;
    }
    const [stash] = arr.splice(idx, 1);
    setSessionStashedDrafts(targetSid, arr);

    const editMap = getEditingQueueMap();
    const edit = editMap.get(targetSid);
    let stashedEdit = null;
    if (edit) {
      stashedEdit = preserveActiveEditIfDirty(targetSid, edit);
    } else {
      const live = readLiveStudioComposer(targetSid);
      if (live.rawText.trim().length > 0 || live.images.length > 0 || live.textAttachments.length > 0) {
        pushStashedDraft(targetSid, {
          source: "studio",
          kind: "draft",
          rawText: live.rawText,
          images: live.images,
          textAttachments: live.textAttachments,
        });
      }
    }

    replaceSessionComposer(targetSid, {
      rawText: stash.rawText,
      images: stash.images,
      textAttachments: stash.textAttachments,
    });
    if (state.activeSessionId === targetSid) {
      if (stashedEdit) {
        showToast("已暂存编辑中未提交改稿并恢复原草稿（均不会自动发送）");
      } else if (stash.kind === "edit_draft") {
        showToast("已恢复编辑中未提交改稿（不会自动发送）");
      } else {
        showToast("已恢复原草稿（不会自动发送）");
      }
    }
    return true;
  }

  function discardStashedDraft(sid, stashId) {
    const targetSid = sid || state.activeSessionId;
    if (!targetSid) return false;
    const arr = getSessionStashedDrafts(targetSid).slice();
    if (!arr.length) return false;
    const idx = stashId ? arr.findIndex((x) => x && x.id === stashId) : 0;
    if (idx < 0) return false;
    arr.splice(idx, 1);
    setSessionStashedDrafts(targetSid, arr);
    if (state.activeSessionId === targetSid) {
      renderQueueDock();
      showToast("已丢弃暂存草稿");
    }
    return true;
  }

  function clearSessionFailureNotice(sid) {
    const targetSid = sid || state.activeSessionId;
    if (!targetSid) return;
    getFailureNoticesMap().delete(targetSid);
    if (state.activeSessionId === targetSid) renderQueueDock();
  }

  function restoreFailedSubmission(sid, failId) {
    const targetSid = sid || state.activeSessionId;
    if (!targetSid) return false;
    const map = getFailedSubmissionsMap();
    const list = map.get(targetSid);
    if (!Array.isArray(list)) return false;
    const idx = list.findIndex((it) => it && it.id === failId);
    if (idx < 0) return false;
    const item = list[idx];
    if (item.source === "geek") {
      list.splice(idx, 1);
      if (list.length === 0) map.delete(targetSid);
      const geekInput = $("geek-input");
      const isActive = state.activeSessionId === targetSid;
      const liveGeek = isActive && geekInput ? geekInput.value : (getGeekDraftMap().get(targetSid) || "");
      if (liveGeek.trim().length > 0) {
        pushStashedDraft(targetSid, {
          source: "geek",
          kind: "draft",
          rawText: liveGeek,
          images: [],
          textAttachments: [],
        });
      }
      saveGeekDraft(targetSid, item.rawText || "");
      if (isActive && geekInput) {
        geekInput.value = item.rawText || "";
        if (typeof geekInput.focus === "function") geekInput.focus();
      }
      if (isActive) {
        renderQueueDock();
        showToast(
          liveGeek.trim().length > 0
            ? `已暂存原 Geek 草稿，并载入失败内容到会话 ${targetSid} 的 Geek 命令框（未自动发送）`
            : `已载入失败内容到会话 ${targetSid} 的 Geek 命令框（未自动发送）`
        );
      }
      return true;
    }
    if (typeof UI.hasPendingAttachmentBatch === "function" && UI.hasPendingAttachmentBatch(targetSid)) {
      showToast("附件仍在上传中，请稍候完成后再载入失败消息", true);
      return false;
    }
    list.splice(idx, 1);
    if (list.length === 0) map.delete(targetSid);
    const edit = getEditingQueueMap().get(targetSid);
    let stashedEdit = null;
    if (edit) {
      stashedEdit = preserveActiveEditIfDirty(targetSid, edit);
    } else {
      const live = readLiveStudioComposer(targetSid);
      if (live.rawText.trim().length > 0 || live.images.length > 0 || live.textAttachments.length > 0) {
        pushStashedDraft(targetSid, {
          source: "studio",
          kind: "draft",
          rawText: live.rawText,
          images: live.images,
          textAttachments: live.textAttachments,
        });
      }
    }
    replaceSessionComposer(targetSid, {
      rawText: item.rawText,
      images: item.images,
      textAttachments: item.textAttachments,
    });
    if (state.activeSessionId === targetSid) {
      showToast(stashedEdit ? "已暂存编辑中未提交改稿，并载入失败内容到输入框（未自动发送）" : "已载入失败内容到输入框（未自动发送）");
    }
    return true;
  }

  function dismissFailedSubmission(sid, failId) {
    const targetSid = sid || state.activeSessionId;
    if (!targetSid) return false;
    const map = getFailedSubmissionsMap();
    const list = map.get(targetSid);
    if (!Array.isArray(list)) return false;
    const next = list.filter((it) => it && it.id !== failId);
    if (next.length > 0) map.set(targetSid, next);
    else map.delete(targetSid);
    if (state.activeSessionId === targetSid) renderQueueDock();
    return true;
  }

  function handleTurnSubmissionFailure(submission, err) {
    const originSid = submission && submission.sessionId;
    const isGeek = Boolean(submission && submission.source === "geek");
    const uncertain = Boolean(
      (submission && submission.uncertain) ||
      (typeof UI.isUncertainSubmitError === "function" && UI.isUncertainSubmitError(err))
    );
    const errMsg = err && err.message ? String(err.message) : String(err || "提交失败");
    if (!originSid || (typeof UI.isSessionDeleted === "function" && UI.isSessionDeleted(originSid))) {
      return { recovered: false, destination: "dropped_deleted", uncertain };
    }

    const rawText = submission.rawText !== undefined ? String(submission.rawText) : String(submission.content || "");
    const images = isGeek ? [] : cloneTaggedImages(originSid, submission.images);
    const textAttachments = isGeek ? [] : cloneTaggedTexts(originSid, submission.textAttachments);
    const isOriginActive = state.activeSessionId === originSid;
    const hasContent = rawText.trim().length > 0 || images.length > 0 || textAttachments.length > 0;

    let recovered = false;
    let destination = "notice_only";

    if (isGeek) {
      const geekInput = $("geek-input");
      const curGeekRaw = isOriginActive && geekInput
        ? geekInput.value
        : (getGeekDraftMap().get(originSid) || "");
      const canRestoreGeek = !curGeekRaw.trim();
      if (hasContent && canRestoreGeek) {
        saveGeekDraft(originSid, rawText);
        if (isOriginActive && geekInput) {
          geekInput.value = rawText;
        }
        recovered = true;
        destination = "geek_input";
      } else if (hasContent) {
        const map = getFailedSubmissionsMap();
        const list = Array.isArray(map.get(originSid)) ? map.get(originSid).slice() : [];
        list.unshift({
          id: submission.id || `fail-${Date.now()}-${++queueIdSeq}`,
          sessionId: originSid,
          source: "geek",
          submitSeq: Number(submission.submitSeq || 0),
          kind: submission.kind || "message",
          rawText,
          content: submission.content || rawText,
          images: [],
          attachmentIds: [],
          textAttachments: [],
          uncertain,
          error: errMsg,
          createdAt: Date.now(),
        });
        map.set(originSid, list);
        recovered = true;
        destination = "failed_list";
      }
    } else {
      const curRaw = isOriginActive
        ? ($("studio-input") ? $("studio-input").value : (state.sessionDrafts.get(originSid) || ""))
        : (state.sessionDrafts.get(originSid) || "");
      const curImgs = cloneTaggedImages(
        originSid,
        isOriginActive ? state.stagedAttachments : (state.sessionAttachments instanceof Map ? state.sessionAttachments.get(originSid) : [])
      );
      const curTxts = cloneTaggedTexts(
        originSid,
        isOriginActive ? state.stagedTextAttachments : (state.sessionTextAttachments instanceof Map ? state.sessionTextAttachments.get(originSid) : [])
      );
      // P0-2: in-flight uploads or active queue edit count as an existing new draft!
      const hasPendingUpload = Boolean(typeof UI.hasPendingAttachmentBatch === "function" && UI.hasPendingAttachmentBatch(originSid));
      const isEditingQueue = getEditingQueueMap().has(originSid);
      const originHasNewDraft =
        curRaw.trim().length > 0 || curImgs.length > 0 || curTxts.length > 0 || hasPendingUpload || isEditingQueue;

      if (hasContent && !originHasNewDraft) {
        if (isOriginActive) {
          replaceSessionComposer(originSid, { rawText, images, textAttachments });
        } else {
          if (rawText.length > 0) state.sessionDrafts.set(originSid, rawText);
          else state.sessionDrafts.delete(originSid);
          if (images.length > 0) {
            if (!(state.sessionAttachments instanceof Map)) state.sessionAttachments = new Map();
            state.sessionAttachments.set(originSid, images.slice());
          }
          if (textAttachments.length > 0) {
            if (!(state.sessionTextAttachments instanceof Map)) state.sessionTextAttachments = new Map();
            state.sessionTextAttachments.set(originSid, textAttachments.slice());
          }
          persistDrafts();
        }
        recovered = true;
        destination = "composer";
      } else if (hasContent) {
        const map = getFailedSubmissionsMap();
        const list = Array.isArray(map.get(originSid)) ? map.get(originSid).slice() : [];
        list.unshift({
          id: submission.id || `fail-${Date.now()}-${++queueIdSeq}`,
          sessionId: originSid,
          source: submission.source || "studio",
          submitSeq: Number(submission.submitSeq || 0),
          kind: submission.kind || "message",
          rawText,
          content: submission.content || rawText,
          images,
          attachmentIds: images.map((a) => a.id),
          textAttachments,
          uncertain,
          error: errMsg,
          createdAt: Date.now(),
        });
        map.set(originSid, list);
        recovered = true;
        destination = "failed_list";
      }
    }

    const noticeText = uncertain
      ? (recovered
          ? `请求超时，提交结果未知；${destination === "failed_list" ? "原内容已独立保留供核对" : "已保留内容供核对"}，未自动重发`
          : "请求超时，提交结果未知，未自动重发")
      : (recovered
          ? `提交失败：${errMsg}（${destination === "failed_list" ? "原内容已独立保留" : "已恢复到输入框"}）`
          : `提交失败：${errMsg}`);
    getFailureNoticesMap().set(originSid, {
      sessionId: originSid,
      submitSeq: Number(submission.submitSeq || 0),
      error: errMsg,
      uncertain,
      recovered,
      destination,
      text: noticeText,
      createdAt: Date.now(),
    });

    const latestSeq = state.latestSubmitSeqBySession instanceof Map
      ? Number(state.latestSubmitSeqBySession.get(originSid) || 0)
      : 0;
    const isLatest = !submission.submitSeq || Number(submission.submitSeq) >= latestSeq;
    if (!isOriginActive && isLatest && typeof UI.getSessionMeta === "function") {
      const meta = UI.getSessionMeta(originSid);
      if (meta) {
        meta.phase = "failed";
        meta.running = false;
      }
      if (typeof UI.renderSessions === "function") UI.renderSessions();
    }

    // Strictly ONLY emit feed card / toast when user is currently viewing originSid!
    if (isOriginActive) {
      renderQueueDock();
      if (!uncertain && typeof UI.appendFeed === "function") {
        const isDup = typeof UI.isDuplicateTurnFailure === "function" && UI.isDuplicateTurnFailure(originSid, errMsg);
        if (!isDup) {
          if (typeof UI.recordTurnFailure === "function") UI.recordTurnFailure(originSid, errMsg);
          UI.appendFeed("error", "SUBMIT FAILED", errMsg);
        }
      }
      showToast(noticeText, true);
    }
    return { recovered, destination, uncertain };
  }

  function enqueueMessage(sessionId, rawText, opts) {
    const opt = opts && typeof opts === "object" ? opts : {};
    if (!sessionId) return null;
    const cls = classifyComposerSubmission({
      rawText,
      images: opt.images,
      textAttachments: opt.textAttachments,
      sessionId,
      kindOverride: opt.kind,
    });
    if (!cls.ok) return null;
    if (!(state.queuedMessages instanceof Map)) {
      state.queuedMessages = new Map();
    }
    let list = state.queuedMessages.get(sessionId);
    if (!Array.isArray(list)) {
      list = [];
      state.queuedMessages.set(sessionId, list);
    }
    const failed = Boolean(opt.failed);
    const uncertain = Boolean(opt.uncertain);
    const item = {
      id: opt.id || `q-${Date.now()}-${++queueIdSeq}`,
      sessionId,
      kind: cls.kind,
      text: cls.content,
      rawText: cls.rawText,
      images: cls.images,
      attachmentIds: cls.attachmentIds,
      textAttachments: cls.textAttachments,
      createdAt: Number(opt.createdAt || Date.now()),
      steer: false,
      failed,
      uncertain,
      autoDrainDisabled: Boolean(opt.autoDrainDisabled || failed || uncertain),
      error: opt.error ? String(opt.error) : "",
    };
    list.push(item);
    renderQueueDock();
    return item;
  }

  function dequeueNextMessage(sessionId) {
    if (!sessionId || !(state.queuedMessages instanceof Map)) return null;
    const list = state.queuedMessages.get(sessionId);
    if (!Array.isArray(list) || !list.length) return null;
    const head = list[0];
    if (!head || head.waitingConfig || head.configCancelled || head.autoDrainDisabled || head.failed || head.uncertain) {
      return null;
    }
    const [next] = list.splice(0, 1);
    if (list.length === 0) state.queuedMessages.delete(sessionId);
    const steerMap = getPendingSteerMap();
    const pending = steerMap.get(sessionId);
    if (pending && pending.item && pending.item.id === next.id) {
      steerMap.delete(sessionId);
    }
    renderQueueDock();
    return next;
  }

  function restoreQueuedMessageFront(sessionId, item, opts) {
    if (!sessionId || !item) return null;
    const opt = opts && typeof opts === "object" ? opts : {};
    if (!(state.queuedMessages instanceof Map)) {
      state.queuedMessages = new Map();
    }
    let list = state.queuedMessages.get(sessionId);
    if (!Array.isArray(list)) {
      list = [];
      state.queuedMessages.set(sessionId, list);
    }
    const existingIdx = list.findIndex((it) => it && it.id === item.id);
    if (existingIdx >= 0) list.splice(existingIdx, 1);
    const images = cloneTaggedImages(sessionId, item.images);
    const textAttachments = cloneTaggedTexts(sessionId, item.textAttachments);
    const raw = item.rawText !== undefined ? String(item.rawText) : String(item.text || "");
    const failed = opt.failed !== undefined ? Boolean(opt.failed) : true;
    const uncertain = Boolean(opt.uncertain);
    const waitingConfig = Boolean(opt.waitingConfig);
    const autoDrainDisabled = opt.autoDrainDisabled !== undefined
      ? Boolean(opt.autoDrainDisabled)
      : Boolean(failed || uncertain || waitingConfig);
    const restored = {
      ...item,
      sessionId,
      rawText: raw,
      text: item.text !== undefined ? String(item.text) : (textAttachments.length ? buildMessageWithTextAttachments(raw, sessionId, textAttachments) : raw),
      images,
      attachmentIds: Array.isArray(item.attachmentIds) ? item.attachmentIds.slice() : images.map((a) => a.id),
      textAttachments,
      steer: false,
      failed,
      uncertain,
      waitingConfig,
      autoDrainDisabled,
      error: opt.error !== undefined ? String(opt.error || "") : String(item.error || ""),
    };
    list.unshift(restored);
    const steerMap = getPendingSteerMap();
    const pending = steerMap.get(sessionId);
    if (pending && pending.item && pending.item.id === item.id) {
      steerMap.delete(sessionId);
    }
    renderQueueDock();
    return restored;
  }

  function clearQueueWaitingConfig(sid, queueItemId, opts) {
    if (!sid || !(state.queuedMessages instanceof Map)) return;
    const list = state.queuedMessages.get(sid);
    if (!Array.isArray(list) || !list.length) return;
    const opt = opts && typeof opts === "object" ? opts : {};
    const resumeAutoDrain = opt.resumeAutoDrain === true;
    let changed = false;
    for (const it of list) {
      if (!it || !it.waitingConfig) continue;
      if (queueItemId && it.id !== queueItemId) continue;
      it.waitingConfig = false;
      if (resumeAutoDrain && !it.failed && !it.uncertain) {
        it.configCancelled = false;
        it.autoDrainDisabled = false;
      } else {
        it.configCancelled = true;
        it.autoDrainDisabled = true;
      }
      changed = true;
    }
    if (changed && state.activeSessionId === sid) renderQueueDock();
  }

  function removeQueuedMessage(sessionId, itemId) {
    if (!sessionId || !(state.queuedMessages instanceof Map)) return null;
    const list = state.queuedMessages.get(sessionId);
    if (!Array.isArray(list)) return null;
    const idx = list.findIndex((it) => it && it.id === itemId);
    if (idx < 0) return null;
    const [removed] = list.splice(idx, 1);
    if (list.length === 0) state.queuedMessages.delete(sessionId);
    const steerMap = getPendingSteerMap();
    const pending = steerMap.get(sessionId);
    if (pending && pending.item && pending.item.id === itemId) {
      steerMap.delete(sessionId);
    }
    renderQueueDock();
    return removed;
  }

  function consumePendingSteer(sessionId) {
    if (!sessionId) return null;
    const steerMap = getPendingSteerMap();
    const pending = steerMap.get(sessionId);
    if (!pending) return null;
    steerMap.delete(sessionId);
    if (pending.item && pending.sessionId === sessionId) {
      removeQueuedMessage(sessionId, pending.item.id);
    } else {
      renderQueueDock();
    }
    return pending;
  }

  async function steerQueuedMessage(sessionId, itemId) {
    const originSid = state.activeSessionId;
    if (!sessionId || !itemId || !originSid || sessionId !== originSid) return;
    const list = getSessionQueue(originSid);
    const item = list.find((it) => it && it.id === itemId);
    if (!item || item.uncertain) return;
    const opToken = ++steerOpSeq;
    const steerMap = getPendingSteerMap();
    item.steer = true;
    steerMap.set(originSid, { sessionId: originSid, item, opToken });
    renderQueueDock();

    const clearIfOwned = () => {
      item.steer = false;
      const cur = steerMap.get(originSid);
      if (cur && cur.opToken === opToken) steerMap.delete(originSid);
      renderQueueDock();
    };

    const dispatchPendingSteer = async (pending) => {
      if (!pending || !pending.item || typeof UI.submitQueuedMessage !== "function") return;
      try {
        const res = await UI.submitQueuedMessage(pending.item, {
          sessionId: originSid,
          queueItem: pending.item,
          queueItemId: pending.item.id,
          attachmentIds: pending.item.attachmentIds,
          useStagedAttachments: false,
        });
        if (res && res.ok === false && !res.restored) {
          restoreQueuedMessageFront(originSid, pending.item, {
            failed: true,
            uncertain: Boolean(res.uncertain),
            error: res.error || "",
          });
        }
      } catch (err) {
        const uncertain = Boolean(typeof UI.isUncertainSubmitError === "function" && UI.isUncertainSubmitError(err));
        restoreQueuedMessageFront(originSid, pending.item, {
          failed: true,
          uncertain,
          error: (err && err.message) || String(err || ""),
        });
        if (state.activeSessionId === originSid) {
          showToast(
            uncertain
              ? "请求超时，提交结果未知；已保留内容供核对，未自动重放"
              : `立即纠偏发送失败，已放回队首: ${(err && err.message) || err}`,
            true
          );
        }
      }
    };

    if (!state.turnRunning) {
      if (state.activeSessionId !== originSid) {
        clearIfOwned();
        return;
      }
      const pending = consumePendingSteer(originSid);
      await dispatchPendingSteer(pending);
      return;
    }

    try {
      const cancelRes = await API.cancelTurn(originSid);
      // After await, if user switched away from originSid, keep item safely in originSid's queue.
      if (state.activeSessionId !== originSid) {
        clearIfOwned();
        return;
      }
      if (!cancelRes || cancelRes.cancelled === false) {
        state.turnRunning = false;
        const pending = consumePendingSteer(originSid);
        await dispatchPendingSteer(pending);
        return;
      }
      if (state.activeSessionId === originSid) {
        showToast("正在停止当前回合以立即纠偏…");
      }
    } catch (err) {
      clearIfOwned();
      if (state.activeSessionId === originSid) {
        showToast(`纠偏取消失败: ${err.message}`, true);
      }
    }
  }

  async function addStagedTextAttachment(file, batchCtx, orderKey) {
    if (!file) return false;
    const originSid = (batchCtx && batchCtx.originSessionId) || state.activeSessionId;
    const originEpoch = batchCtx && typeof batchCtx.textEpoch === "number"
      ? batchCtx.textEpoch
      : getTextAttEpoch(originSid);
    const isValid = () =>
      batchCtx && typeof UI.isAttachmentBatchValid === "function"
        ? UI.isAttachmentBatchValid(batchCtx)
        : Boolean(originSid && getTextAttEpoch(originSid) === originEpoch);
    if (!isValid()) return false;

    const name = String(file.name || "attachment.txt").trim() || "attachment.txt";
    const size = Number(file.size || 0);
    const ownerSuffix = state.activeSessionId === originSid ? "" : `（原会话 ${originSid}）`;
    if (size > MAX_TEXT_ATTACHMENT_BYTES) {
      if (isValid()) showToast(`文件过大（超过 512 KiB 上限）：${name}${ownerSuffix}`, true);
      return false;
    }
    if (!isSupportedTextFile(file)) {
      if (isValid()) showToast(`暂不支持该文件类型：${name}${ownerSuffix}`, true);
      return false;
    }
    try {
      const content = await readFileAsText(file);
      if (!isValid()) return false;
      if (content.includes("\0")) {
        showToast(`检测到二进制内容，已跳过：${name}${ownerSuffix}`, true);
        return false;
      }
      const att = {
        id: `txt-${Date.now()}-${++textAttSeq}`,
        name,
        size: size || content.length,
        ext: fileExtensionOf(name),
        content,
        sessionId: originSid,
        draftEpoch: originEpoch,
        _batchOrder: Number(orderKey || 0),
      };
      if (!(state.sessionTextAttachments instanceof Map)) {
        state.sessionTextAttachments = new Map();
      }
      if (state.activeSessionId === originSid) {
        state.stagedTextAttachments = insertOrderedUniqueText(state.stagedTextAttachments, att);
        state.sessionTextAttachments.set(originSid, state.stagedTextAttachments.slice());
        renderQueueDock();
        syncComposerSendState();
        showToast(`已附加文件：${name}`);
      } else {
        const list = insertOrderedUniqueText(state.sessionTextAttachments.get(originSid), att);
        state.sessionTextAttachments.set(originSid, list);
        showToast(`已为原会话 ${originSid} 附加文件：${name}`);
      }
      return true;
    } catch (err) {
      if (isValid()) showToast(`读取文件失败：${name} (${err.message})${ownerSuffix}`, true);
      return false;
    }
  }

  function removeStagedTextAttachment(id) {
    if (!Array.isArray(state.stagedTextAttachments)) return;
    const sid = state.activeSessionId;
    state.stagedTextAttachments = state.stagedTextAttachments.filter((a) => a && a.id !== id);
    if (sid && state.sessionTextAttachments instanceof Map) {
      if (state.stagedTextAttachments.length > 0) {
        state.sessionTextAttachments.set(sid, state.stagedTextAttachments.slice());
      } else {
        state.sessionTextAttachments.delete(sid);
      }
    }
    notifyDraftMutated(sid, "attachments_changed");
    renderQueueDock();
    syncComposerSendState();
  }

  function clearStagedTextAttachments(sessionIdOverride) {
    const sid = sessionIdOverride || state.activeSessionId;
    if (sid) {
      if (typeof UI.invalidateAttachmentBatches === "function") {
        UI.invalidateAttachmentBatches(sid);
      }
      bumpTextAttEpoch(sid);
      if (state.sessionTextAttachments instanceof Map) {
        state.sessionTextAttachments.delete(sid);
      }
      notifyDraftMutated(sid, "attachments_cleared");
    }
    textAttGen += 1;
    if (!sid || sid === state.activeSessionId) {
      state.stagedTextAttachments = [];
      renderQueueDock();
      syncComposerSendState();
    }
  }

  function safeCodeFenceFor(content) {
    const matches = String(content || "").match(/`{3,}/g);
    let maxLen = 2;
    if (matches) {
      for (const m of matches) {
        if (m.length > maxLen) maxLen = m.length;
      }
    }
    return "`".repeat(maxLen + 1);
  }

  function buildMessageWithTextAttachments(userText, sessionIdOverride, textListOverride) {
    const sid = sessionIdOverride || state.activeSessionId;
    const cleanText = String(userText || "").trim();
    const rawList = Array.isArray(textListOverride)
      ? textListOverride
      : Array.isArray(state.stagedTextAttachments)
        ? state.stagedTextAttachments
        : [];
    const list = rawList.filter((att) => att && (!sid || !att.sessionId || att.sessionId === sid));
    if (!list.length) return cleanText;
    const blocks = list.map((att) => {
      const fence = safeCodeFenceFor(att.content);
      const lang = att.ext ? att.ext.replace(/[^a-z0-9_+-]/gi, "") : "";
      return `[Attached file: ${att.name}]\n${fence}${lang}\n${att.content}\n${fence}`;
    });
    return cleanText ? `${blocks.join("\n\n")}\n\n${cleanText}` : blocks.join("\n\n");
  }

  function assembleQueueItemContent(item) {
    if (!item) return "";
    if (typeof item === "string") return item.trim();
    const raw = String(item.rawText !== undefined ? item.rawText : item.text || "").trim();
    const txts = Array.isArray(item.textAttachments) ? item.textAttachments : [];
    if (txts.length > 0) return buildMessageWithTextAttachments(raw, item.sessionId, txts);
    return String(item.text !== undefined ? item.text : raw).trim();
  }

  function consumeStagedTextAttachments(userText, sessionIdOverride) {
    const sid = sessionIdOverride || state.activeSessionId;
    const out = buildMessageWithTextAttachments(userText, sid);
    if (Array.isArray(state.stagedTextAttachments) && state.stagedTextAttachments.length > 0) {
      clearStagedTextAttachments(sid);
    }
    return out;
  }

  function renderQueueDock() {
    const dock = ensureQueueDockElement();
    if (!dock) return;
    const sid = state.activeSessionId;
    const queue = getSessionQueue(sid);
    const textAtts = Array.isArray(state.stagedTextAttachments) ? state.stagedTextAttachments : [];
    const activeEdit = sid ? getEditingQueueMap().get(sid) || null : null;
    const stashedDrafts = sid ? getSessionStashedDrafts(sid) : [];
    const failedList = sid && Array.isArray(getFailedSubmissionsMap().get(sid)) ? getFailedSubmissionsMap().get(sid) : [];
    const notice = sid ? getFailureNoticesMap().get(sid) || null : null;
    dock.replaceChildren();
    if (!queue.length && !textAtts.length && !activeEdit && !stashedDrafts.length && !failedList.length && !notice) {
      dock.classList.add("is-hidden");
      return;
    }
    dock.classList.remove("is-hidden");

    if (activeEdit) {
      const cancelEditBtn = el("button", {
        type: "button",
        className: "queue-action-btn",
        text: "取消编辑",
        "data-action": "cancel-queue-edit",
      });
      cancelEditBtn.addEventListener("click", () => cancelQueueItemEdit(sid));
      dock.appendChild(
        el("div", { className: "queue-dock-section queue-edit-banner" }, [
          el("span", { className: "queue-dock-title", text: "正在编辑队列消息（不会自动发送）" }),
          el("div", { className: "queue-item-actions" }, [cancelEditBtn]),
        ])
      );
    }

    if (stashedDrafts.length) {
      const sWrap = el("div", { className: "queue-dock-list" });
      for (const stashedDraft of stashedDrafts) {
        const sImgs = Array.isArray(stashedDraft.images) ? stashedDraft.images : [];
        const sTxts = Array.isArray(stashedDraft.textAttachments) ? stashedDraft.textAttachments : [];
        const sIsGeek = stashedDraft.source === "geek";
        const sIsEditDraft = stashedDraft.kind === "edit_draft";
        const sBadges = [];
        if (sIsGeek) {
          const ownerSid = stashedDraft.sessionId || sid;
          sBadges.push(
            el("span", {
              className: "badge badge-subtle queue-status-badge mono",
              text: `Geek · 会话 ${ownerSid} · 命令框`,
              title: `将恢复到会话 ${ownerSid} 的 Geek 命令框`,
            })
          );
        }
        if (sIsEditDraft) {
          sBadges.push(
            el("span", {
              className: "badge badge-amber queue-status-badge",
              text: "编辑中未提交改稿（不会自动发送）",
              title: "编辑队列消息时保留的未提交改动，不会自动发送",
            })
          );
        }
        if (sImgs.length) {
          sBadges.push(
            el("span", {
              className: "badge badge-subtle queue-att-badge mono",
              text: `图×${sImgs.length}`,
              title: sImgs.map((a) => a.filename || a.id).join("、"),
              "data-attachment-ids": sImgs.map((a) => a.id).join(","),
            })
          );
        }
        if (sTxts.length) {
          sBadges.push(
            el("span", {
              className: "badge badge-subtle queue-att-badge mono",
              text: `文×${sTxts.length}`,
              title: sTxts.map((a) => a.name || a.id).join("、"),
            })
          );
        }
        const restoreBtn = el("button", {
          type: "button",
          className: "queue-action-btn",
          text: sIsGeek ? "恢复到 Geek 命令框" : (sIsEditDraft ? "恢复改稿" : "恢复原草稿"),
          "data-action": "restore-stashed-draft",
          "data-stash-id": stashedDraft.id,
        });
        restoreBtn.addEventListener("click", () => restoreStashedDraft(sid, stashedDraft.id));
        const discardBtn = el("button", {
          type: "button",
          className: "queue-action-btn is-danger",
          text: "丢弃草稿",
          "data-action": "discard-stashed-draft",
          "data-stash-id": stashedDraft.id,
        });
        discardBtn.addEventListener("click", () => discardStashedDraft(sid, stashedDraft.id));
        const stashPreview = String(stashedDraft.rawText || "").replace(/\s+/g, " ").trim() || "(附件草稿)";
        sWrap.appendChild(
          el("div", { className: "queue-item", "data-stash-id": stashedDraft.id }, [
            el("span", { className: "queue-item-text", title: stashedDraft.rawText || stashPreview, text: stashPreview }),
            ...sBadges,
            el("div", { className: "queue-item-actions" }, [restoreBtn, discardBtn]),
          ])
        );
      }
      dock.appendChild(
        el("div", { className: "queue-dock-section stashed-draft-banner" }, [
          el("div", { className: "queue-dock-header" }, [
            el("span", { className: "queue-dock-title", text: `已暂存原草稿 (${stashedDrafts.length} · 均不会自动发送)` }),
          ]),
          sWrap,
        ])
      );
    }

    if (notice) {
      const ackBtn = el("button", {
        type: "button",
        className: "queue-action-btn",
        text: "知道了",
        "data-action": "dismiss-failure-notice",
      });
      ackBtn.addEventListener("click", () => clearSessionFailureNotice(sid));
      dock.appendChild(
        el("div", { className: `queue-dock-section failure-notice-banner${notice.uncertain ? " is-uncertain" : " is-failed"}` }, [
          el("span", { className: "queue-item-text", text: notice.text }),
          el("div", { className: "queue-item-actions" }, [ackBtn]),
        ])
      );
    }

    if (failedList.length) {
      const fWrap = el("div", { className: "queue-dock-list" });
      for (const fItem of failedList) {
        const fImgs = Array.isArray(fItem.images) ? fItem.images : [];
        const fTxts = Array.isArray(fItem.textAttachments) ? fItem.textAttachments : [];
        const fIsGeek = fItem.source === "geek";
        const fBadges = [];
        if (fIsGeek) {
          const ownerSid = fItem.sessionId || sid;
          fBadges.push(
            el("span", {
              className: "badge badge-subtle queue-status-badge mono",
              text: `Geek · 会话 ${ownerSid} · 命令框`,
              title: `将载入到会话 ${ownerSid} 的 Geek 命令框`,
            })
          );
        }
        if (fImgs.length) {
          fBadges.push(el("span", { className: "badge badge-subtle queue-att-badge mono", text: `图×${fImgs.length}`, title: fImgs.map((a) => a.filename || a.id).join("、"), "data-attachment-ids": fImgs.map((a) => a.id).join(",") }));
        }
        if (fTxts.length) {
          fBadges.push(el("span", { className: "badge badge-subtle queue-att-badge mono", text: `文×${fTxts.length}`, title: fTxts.map((a) => a.name || a.id).join("、") }));
        }
        fBadges.push(
          el("span", {
            className: `badge ${fItem.uncertain ? "badge-amber" : "badge-rose"} queue-status-badge`,
            text: fItem.uncertain ? "结果未知·未重放" : "发送失败·待核对",
            title: fItem.error || "",
          })
        );
        const loadBtn = el("button", {
          type: "button",
          className: "queue-action-btn",
          text: fIsGeek ? "载入到 Geek 命令框" : "载入到输入框",
          "data-action": "restore-failed-submission",
        });
        loadBtn.addEventListener("click", () => restoreFailedSubmission(sid, fItem.id));
        const rmBtn = el("button", {
          type: "button",
          className: "queue-action-btn is-danger",
          text: "移除",
          "data-action": "dismiss-failed-submission",
        });
        rmBtn.addEventListener("click", () => dismissFailedSubmission(sid, fItem.id));
        const fPreview = String(fItem.rawText || "").replace(/\s+/g, " ").trim() || "(附件消息)";
        fWrap.appendChild(
          el("div", { className: "queue-item is-failed" }, [
            el("span", { className: "queue-item-text", title: fItem.error || fPreview, text: fPreview }),
            ...fBadges,
            el("div", { className: "queue-item-actions" }, [loadBtn, rmBtn]),
          ])
        );
      }
      dock.appendChild(
        el("div", { className: "queue-dock-section failed-submissions-section" }, [
          el("div", { className: "queue-dock-header" }, [
            el("span", { className: "queue-dock-title", text: `待核对的失败提交 (${failedList.length})` }),
          ]),
          fWrap,
        ])
      );
    }

    if (textAtts.length) {
      const chips = textAtts.map((att) => {
        const removeBtn = el("button", {
          type: "button",
          className: "text-att-remove",
          text: "×",
          title: `移除 ${att.name}`,
          "aria-label": `移除 ${att.name}`,
        });
        removeBtn.addEventListener("click", () => removeStagedTextAttachment(att.id));
        return el("span", { className: "text-att-chip" }, [
          el("span", { className: "text-att-name mono", text: att.name }),
          el("span", { className: "text-att-size mono", text: formatByteSize(att.size) }),
          removeBtn,
        ]);
      });
      dock.appendChild(
        el("div", { className: "queue-dock-section text-att-strip", "aria-label": "已附加文本文件" }, chips)
      );
    }

    if (queue.length) {
      const header = el("div", { className: "queue-dock-header" }, [
        el("span", { className: "queue-dock-title", text: `待发送队列 (${queue.length})` }),
        el("span", {
          className: "queue-dock-hint",
          text: "当前回合结束后自动按序发送，或点击“立即纠偏”打断发送",
        }),
      ]);
      const itemsWrap = el("div", { className: "queue-dock-list" });
      const activePending = getPendingSteerMap().get(sid);
      for (const item of queue) {
        const isSteering = Boolean(
          item.steer ||
            (activePending && activePending.item && activePending.item.id === item.id)
        );
        const editBtn = el("button", {
          type: "button",
          className: "queue-action-btn",
          text: "编辑",
        });
        editBtn.addEventListener("click", () => {
          startQueueItemEdit(sid, item.id);
        });

        const delBtn = el("button", {
          type: "button",
          className: "queue-action-btn is-danger",
          text: "删除",
        });
        delBtn.addEventListener("click", () => {
          removeQueuedMessage(sid, item.id);
        });

        const steerBtn = el("button", {
          type: "button",
          className: "queue-action-btn is-steer",
          text: isSteering ? "纠偏中…" : "立即纠偏",
          disabled: Boolean(isSteering || item.uncertain),
        });
        steerBtn.addEventListener("click", () => {
          steerQueuedMessage(sid, item.id);
        });

        const itemImgs = Array.isArray(item.images) ? item.images : [];
        const itemTxts = Array.isArray(item.textAttachments) ? item.textAttachments : [];
        const displayRaw = item.rawText !== undefined ? item.rawText : item.text;
        const previewText = String(displayRaw || "").replace(/\s+/g, " ").trim() || "(附件消息)";
        const metaBadges = [];
        if (itemImgs.length > 0) {
          metaBadges.push(
            el("span", {
              className: "badge badge-subtle queue-att-badge mono",
              text: `图×${itemImgs.length}`,
              title: itemImgs.map((a) => a.filename || a.id).join("、"),
              "data-attachment-ids": itemImgs.map((a) => a.id).join(","),
            })
          );
        }
        if (itemTxts.length > 0) {
          metaBadges.push(
            el("span", {
              className: "badge badge-subtle queue-att-badge mono",
              text: `文×${itemTxts.length}`,
              title: itemTxts.map((a) => a.name || a.id).join("、"),
            })
          );
        }
        if (item.waitingConfig) {
          metaBadges.push(
            el("span", {
              className: "badge badge-amber queue-status-badge",
              text: "等待配置模型",
              title: "请先完成模型配置后再继续发送",
            })
          );
        } else if (item.configCancelled) {
          metaBadges.push(
            el("span", {
              className: "badge badge-amber queue-status-badge",
              text: "已取消配置·待手动继续",
              title: "已取消模型配置，不会自动续发或重开弹窗；可手动编辑、删除或立即纠偏",
            })
          );
        } else if (item.uncertain) {
          metaBadges.push(
            el("span", {
              className: "badge badge-amber queue-status-badge",
              text: "结果未知·未重放",
              title: item.error || "请求超时，提交结果未知，请手动核对",
            })
          );
        } else if (item.failed) {
          metaBadges.push(
            el("span", {
              className: "badge badge-rose queue-status-badge",
              text: "发送失败·待核对",
              title: item.error || "发送失败，可编辑或重试",
            })
          );
        }
        itemsWrap.appendChild(
          el("div", { className: `queue-item${isSteering ? " is-steering" : ""}${item.failed ? " is-failed" : ""}` }, [
            el("span", { className: "queue-item-text", title: item.text || previewText, text: previewText }),
            ...metaBadges,
            el("div", { className: "queue-item-actions" }, [editBtn, delBtn, steerBtn]),
          ])
        );
      }
      dock.appendChild(el("div", { className: "queue-dock-section" }, [header, itemsWrap]));
    }
  }

  async function ensureDynamicSlashCommands() {
    const cacheKey = `${state.workspaceRoot || ""}|${state.activeSessionId || ""}`;
    if (dynamicSlashLoadedFor === cacheKey) return false;
    dynamicSlashLoadedFor = cacheKey;
    const mySeq = ++slashCatalogSeq;
    const extras = [];
    try {
      const catalog = await API.getCommandsCatalog();
      if (mySeq !== slashCatalogSeq) return false;
      if (Array.isArray(catalog)) {
        for (const c of catalog) {
          const cmd = String((c && c.cmd) || "").trim();
          if (!cmd) continue;
          extras.push({
            cmd,
            args: String((c && c.args) || ""),
            desc: String((c && c.desc) || "命令"),
            hasArgs: Boolean(c && c.has_args),
            badge: c && c.source === "builtin" ? "/" : "CMD",
          });
        }
      }
    } catch {
      // Optional endpoint.
    }
    try {
      const skills = await API.listSkills();
      if (mySeq !== slashCatalogSeq) return false;
      const list = Array.isArray(skills) ? skills : Array.isArray(skills && skills.skills) ? skills.skills : [];
      for (const s of list) {
        const name = String((s && (s.name || s.id)) || "").trim();
        if (!name) continue;
        extras.push({
          cmd: `/${name}`,
          args: "",
          desc: String((s && (s.description || s.summary)) || "本地 Skill"),
          hasArgs: false,
          badge: "SKILL",
        });
      }
    } catch {
      // Optional endpoint.
    }
    if (mySeq !== slashCatalogSeq) return false;
    slashCatalog = extras;
    return true;
  }

  function isComposerSuggestOpen() {
    const pop = $("composer-suggest-popover");
    return Boolean(pop && !pop.classList.contains("is-hidden"));
  }

  function closeComposerSuggest() {
    const pop = $("composer-suggest-popover");
    if (pop) {
      pop.classList.add("is-hidden");
      pop.replaceChildren();
    }
    suggestItems = [];
    suggestActiveIdx = 0;
    suggestContext = null;
    if (fileFetchTimer) {
      clearTimeout(fileFetchTimer);
      fileFetchTimer = null;
    }
    const input = $("studio-input");
    if (input) input.removeAttribute("aria-activedescendant");
  }

  function renderSuggestPopover(headerText) {
    const pop = $("composer-suggest-popover");
    const input = $("studio-input");
    if (!pop) return;
    pop.replaceChildren();
    if (!suggestItems.length) {
      if (suggestContext && suggestContext.kind === "file") {
        pop.appendChild(
          el("div", { className: "composer-suggest-head", text: headerText || "工作区文件" })
        );
        pop.appendChild(
          el("div", { className: "composer-suggest-empty", text: "未找到匹配的文件" })
        );
        pop.classList.remove("is-hidden");
      } else {
        closeComposerSuggest();
      }
      return;
    }
    if (suggestActiveIdx >= suggestItems.length) suggestActiveIdx = 0;
    if (suggestActiveIdx < 0) suggestActiveIdx = 0;

    pop.appendChild(
      el("div", { className: "composer-suggest-head" }, [
        el("span", { text: headerText || (suggestContext && suggestContext.kind === "file" ? "引用工作区文件 (@)" : "斜杠命令 (/)") }),
        el("span", { className: "composer-suggest-kbd", text: "↑↓ 选择 · Tab/Enter 填入 · Esc 关闭" }),
      ])
    );

    suggestItems.forEach((item, idx) => {
      const id = `composer-suggest-opt-${idx}`;
      const selected = idx === suggestActiveIdx;
      const btn = el(
        "button",
        {
          type: "button",
          id,
          className: `composer-suggest-item${selected ? " is-selected" : ""}`,
          role: "option",
          "aria-selected": String(selected),
        },
        [
          el("span", { className: "composer-suggest-main" }, [
            el("span", { className: `composer-suggest-badge${item.isDir ? " is-dir" : ""}`, text: item.badge }),
            el("span", { className: "composer-suggest-label mono", text: item.label }),
            item.args
              ? el("span", { className: "composer-suggest-args mono", text: item.args })
              : null,
          ]),
          item.desc
            ? el("span", { className: "composer-suggest-desc", text: item.desc })
            : null,
        ]
      );
      btn.addEventListener("mouseenter", () => {
        suggestActiveIdx = idx;
        pop.querySelectorAll(".composer-suggest-item").forEach((n, i) => {
          n.classList.toggle("is-selected", i === idx);
          n.setAttribute("aria-selected", String(i === idx));
        });
        if (input) input.setAttribute("aria-activedescendant", id);
      });
      btn.addEventListener("mousedown", (e) => {
        // Keep focus on textarea when clicking suggestion.
        e.preventDefault();
      });
      btn.addEventListener("click", () => acceptSuggestItem(item, false));
      pop.appendChild(btn);
    });

    if (input) input.setAttribute("aria-activedescendant", `composer-suggest-opt-${suggestActiveIdx}`);
    pop.classList.remove("is-hidden");
    const activeEl = pop.querySelector(".composer-suggest-item.is-selected");
    if (activeEl && typeof activeEl.scrollIntoView === "function") {
      activeEl.scrollIntoView({ block: "nearest" });
    }
  }

  function acceptSuggestItem(item, fromEnter) {
    const input = $("studio-input");
    const ctx = suggestContext;
    if (!input || !item || !ctx) return;

    const val = input.value;
    if (ctx.kind === "slash") {
      const insertText = item.hasArgs ? `${item.cmd} ` : item.cmd;
      const before = val.slice(0, ctx.start);
      const after = val.slice(ctx.end);
      input.value = `${before}${insertText}${after}`;
      const caret = before.length + insertText.length;
      input.setSelectionRange(caret, caret);
      closeComposerSuggest();
      saveSessionDraft(state.activeSessionId, input.value);
      syncComposerSendState();
      if (fromEnter && !item.hasArgs && before.trim() === "" && after.trim() === "") {
        const form = $("studio-composer-form");
        if (form) form.requestSubmit();
        return;
      }
      input.focus();
      return;
    }

    if (ctx.kind === "file") {
      const insertText = `@${item.path} `;
      const before = val.slice(0, ctx.start);
      const after = val.slice(ctx.end);
      input.value = `${before}${insertText}${after}`;
      const caret = before.length + insertText.length;
      input.setSelectionRange(caret, caret);
      closeComposerSuggest();
      saveSessionDraft(state.activeSessionId, input.value);
      syncComposerSendState();
      input.focus();
    }
  }

  function detectSuggestContext(input) {
    if (!input) return null;
    const caret = input.selectionStart;
    if (caret === null || caret === undefined || caret !== input.selectionEnd) return null;
    const val = input.value;
    const before = val.slice(0, caret);

    // Slash command: starts input at index 0, single token with no whitespace/newline.
    const slashMatch = /^\/([^\s/]*)$/.exec(before);
    if (slashMatch) {
      return { kind: "slash", start: 0, end: caret, query: slashMatch[1] || "" };
    }

    // @file mention: preceded by start-of-string or whitespace, no spaces in query.
    const atMatch = /(^|\s)@([^\s@]*)$/.exec(before);
    if (atMatch) {
      const prefixLen = atMatch[1].length;
      return {
        kind: "file",
        start: caret - atMatch[0].length + prefixLen,
        end: caret,
        query: atMatch[2] || "",
      };
    }
    return null;
  }

  function updateSlashSuggestions(ctx) {
    const q = ctx.query.toLowerCase();
    const seen = new Set();
    const merged = [];
    for (const item of slashCatalog) {
      const key = item.cmd.toLowerCase();
      if (seen.has(key)) continue;
      seen.add(key);
      merged.push(item);
    }
    let filtered;
    if (q) {
      const ranked = [];
      for (let i = 0; i < merged.length; i += 1) {
        const it = merged[i];
        const cmdLower = it.cmd.toLowerCase();
        const cmdNoSlash = cmdLower.startsWith("/") ? cmdLower.slice(1) : cmdLower;
        const descLower = String(it.desc || "").toLowerCase();
        let rank = -1;
        if (cmdNoSlash === q || cmdLower === q) {
          rank = 0;
        } else if (cmdNoSlash.startsWith(q) || cmdLower.startsWith(`/${q}`)) {
          rank = 1;
        } else if (cmdNoSlash.includes(q) || cmdLower.includes(q)) {
          rank = 2;
        } else if (descLower.includes(q)) {
          rank = 3;
        }
        if (rank >= 0) ranked.push({ it, rank, idx: i });
      }
      ranked.sort((a, b) => a.rank - b.rank || a.idx - b.idx);
      filtered = ranked.map((r) => r.it);
    } else {
      filtered = merged;
    }
    suggestContext = ctx;
    suggestActiveIdx = 0;
    suggestItems = filtered.slice(0, 14).map((it) => ({
      kind: "slash",
      cmd: it.cmd,
      label: it.cmd,
      args: it.args || "",
      desc: it.desc || "",
      hasArgs: Boolean(it.hasArgs),
      badge: it.badge || "/",
    }));
    renderSuggestPopover("斜杠命令 (/)");
  }

  function scheduleFileSuggestions(ctx) {
    suggestContext = ctx;
    if (fileFetchTimer) clearTimeout(fileFetchTimer);
    fileFetchTimer = setTimeout(async () => {
      const mySeq = ++fileFetchSeq;
      try {
        const res = await API.listWorkspaceFiles(ctx.query, 20);
        if (mySeq !== fileFetchSeq || !suggestContext || suggestContext.kind !== "file") return;
        const files = Array.isArray(res && res.files) ? res.files : [];
        suggestActiveIdx = 0;
        suggestItems = files.map((f) => ({
          kind: "file",
          path: String(f.path || ""),
          label: String(f.path || ""),
          args: "",
          desc: f.is_dir ? "目录" : "文件",
          badge: f.is_dir ? "DIR" : "FILE",
          isDir: Boolean(f.is_dir),
        }));
        const label = res && res.truncated ? "引用工作区文件 (@ · 已截断)" : "引用工作区文件 (@)";
        renderSuggestPopover(label);
      } catch {
        if (mySeq === fileFetchSeq) closeComposerSuggest();
      }
    }, 100);
  }

  function refreshComposerSuggestions() {
    const input = $("studio-input");
    if (!input || state.viewMode === "geek_tui") {
      closeComposerSuggest();
      return;
    }
    const ctx = detectSuggestContext(input);
    if (!ctx) {
      closeComposerSuggest();
      return;
    }
    if (ctx.kind === "slash") {
      if (fileFetchTimer) {
        clearTimeout(fileFetchTimer);
        fileFetchTimer = null;
      }
      updateSlashSuggestions(ctx);
      ensureDynamicSlashCommands().then((updated) => {
        if (!updated || state.viewMode === "geek_tui") return;
        const cur = detectSuggestContext(input);
        if (!cur || cur.kind !== "slash") return;
        if (isComposerSuggestOpen() || (input.value.startsWith("/") && document.activeElement === input)) {
          updateSlashSuggestions(cur);
        }
      });
    } else if (ctx.kind === "file") {
      scheduleFileSuggestions(ctx);
    }
  }

  function insertTextAtCaret(input, text) {
    const start = input.selectionStart ?? input.value.length;
    const end = input.selectionEnd ?? input.value.length;
    const before = input.value.slice(0, start);
    const after = input.value.slice(end);
    input.value = `${before}${text}${after}`;
    const caret = before.length + text.length;
    input.setSelectionRange(caret, caret);
    saveSessionDraft(state.activeSessionId, input.value);
    syncComposerSendState();
    input.focus();
  }

  function hideComposerMorePopover() {
    const pop = $("composer-more-popover");
    if (pop && typeof pop.hidePopover === "function" && pop.matches(":popover-open")) {
      pop.hidePopover();
    }
  }

  let tierRevealOverride = false;
  let composerFoldObserver = null;
  let composerFoldRaf = null;
  let lastFoldLevel = 0;

  function applyComposerFoldLevel(level) {
    const bar = document.querySelector(".composer-bar");
    const attachBtn = $("btn-composer-attach");
    const wsBtn = $("btn-composer-workspace");
    const tierSel = $("composer-tier-select");
    const moreBtn = $("btn-composer-more");
    const modelBtn = $("btn-composer-model");
    const modelLabel = $("composer-model-label");
    if (!bar) return;

    const foldAttach = level >= 1;
    const foldTier = level >= 2 && !tierRevealOverride;
    const foldWs = level >= 3;

    if (attachBtn) {
      attachBtn.style.display = foldAttach ? "none" : "";
      attachBtn.dataset.composerFolded = foldAttach ? "true" : "false";
    }
    if (tierSel) {
      tierSel.style.display = foldTier ? "none" : "";
      tierSel.dataset.composerFolded = foldTier ? "true" : "false";
    }
    if (wsBtn) {
      wsBtn.style.display = foldWs ? "none" : "";
      wsBtn.dataset.composerFolded = foldWs ? "true" : "false";
    }
    if (moreBtn) {
      moreBtn.style.display = level > 0 ? "inline-flex" : "";
    }
    if (modelBtn) {
      modelBtn.style.flexShrink = "0";
      modelBtn.style.minWidth = level > 0 ? "92px" : "";
    }
    if (modelLabel) {
      modelLabel.style.minWidth = "0";
      modelLabel.style.overflow = "hidden";
      modelLabel.style.textOverflow = "ellipsis";
      modelLabel.style.whiteSpace = "nowrap";
    }
    bar.dataset.composerFoldLevel = String(level);
    lastFoldLevel = level;
  }

  function syncComposerResponsiveLayout() {
    const bar = document.querySelector(".composer-bar");
    if (!bar || state.viewMode === "geek_tui") return;
    const barWidth = bar.getBoundingClientRect().width;
    if (!barWidth || barWidth <= 0) return;

    let level = 0;
    if (barWidth < 455) level = 3;
    else if (barWidth < 535) level = 2;
    else if (barWidth < 600) level = 1;
    else level = 0;

    applyComposerFoldLevel(level);

    // Guarantee #composer-model-label stays legible (never 0px width).
    const modelLabel = $("composer-model-label");
    const modelBtn = $("btn-composer-model");
    if (modelLabel && modelBtn && (modelLabel.textContent || "").trim().length > 0) {
      while (level < 3) {
        const labelW = modelLabel.getBoundingClientRect().width;
        const btnW = modelBtn.getBoundingClientRect().width;
        if (labelW >= 48 && btnW >= 72) break;
        level += 1;
        applyComposerFoldLevel(level);
      }
    }
  }

  function scheduleComposerResponsiveLayout() {
    if (composerFoldRaf !== null) return;
    if (typeof requestAnimationFrame === "function") {
      composerFoldRaf = requestAnimationFrame(() => {
        composerFoldRaf = null;
        syncComposerResponsiveLayout();
      });
    } else {
      syncComposerResponsiveLayout();
    }
  }

  function installModelButtonTooltipObserver() {
    const btn = $("btn-composer-model");
    const label = $("composer-model-label");
    if (!btn || !label) return;
    const sync = () => {
      const text = (label.textContent || "").trim();
      const tip = text ? `${text} · 快捷切换或配置模型` : "快捷切换或配置模型";
      btn.title = tip;
      btn.setAttribute("aria-label", text ? `当前模型：${text}，点击切换或配置模型` : "快捷切换或配置模型");
      if (text) label.title = text;
      else label.removeAttribute("title");
      scheduleComposerResponsiveLayout();
    };
    sync();
    if (typeof MutationObserver === "function" && !label.dataset.tooltipObserved) {
      label.dataset.tooltipObserved = "true";
      const mo = new MutationObserver(sync);
      mo.observe(label, { characterData: true, childList: true, subtree: true });
    }
  }

  function bindComposerMorePopover() {
    const moreBtn = $("btn-composer-more");
    const morePop = $("composer-more-popover");
    if (!morePop) return;

    const getMenuItems = () =>
      Array.from(morePop.querySelectorAll("button.popover-item:not([disabled]):not([hidden]):not(.is-hidden)"));

    morePop.addEventListener("toggle", (e) => {
      if (moreBtn) {
        moreBtn.setAttribute("aria-expanded", String(e.newState === "open"));
      }
    });

    morePop.addEventListener("keydown", (e) => {
      if (e.key === "Escape") {
        e.preventDefault();
        e.stopPropagation();
        hideComposerMorePopover();
        if (moreBtn && typeof moreBtn.focus === "function") moreBtn.focus();
        return;
      }
      if (!["ArrowDown", "ArrowUp", "Home", "End"].includes(e.key)) return;
      const items = getMenuItems();
      if (!items.length) return;
      e.preventDefault();
      const idx = items.indexOf(document.activeElement);
      let nextIdx = 0;
      if (e.key === "ArrowDown") nextIdx = idx < 0 ? 0 : (idx + 1) % items.length;
      else if (e.key === "ArrowUp") nextIdx = idx < 0 ? items.length - 1 : (idx - 1 + items.length) % items.length;
      else if (e.key === "Home") nextIdx = 0;
      else if (e.key === "End") nextIdx = items.length - 1;
      items[nextIdx].focus();
    });

    const moreAttach = $("btn-composer-more-attach");
    if (moreAttach) {
      moreAttach.addEventListener("click", () => {
        hideComposerMorePopover();
        const fileInput = $("composer-attachment-input");
        if (fileInput) fileInput.click();
        else if ($("btn-composer-attach")) $("btn-composer-attach").click();
      });
    }

    const moreWorkspace = $("btn-composer-more-workspace");
    if (moreWorkspace) {
      moreWorkspace.addEventListener("click", () => {
        hideComposerMorePopover();
        const wsPop = $("workspace-quick-popover");
        if (wsPop && typeof wsPop.showPopover === "function") {
          try {
            wsPop.showPopover();
            return;
          } catch {}
        }
        if (typeof UI.setInspectorOpen === "function") UI.setInspectorOpen(true, "tools");
      });
    }

    const morePerm = $("btn-composer-more-permission");
    if (morePerm) {
      morePerm.addEventListener("click", () => {
        hideComposerMorePopover();
        const permPop = $("permission-quick-popover");
        if (permPop && typeof permPop.showPopover === "function") {
          try {
            permPop.showPopover();
            return;
          } catch {}
        }
        const permBtn = $("topbar-permission-pill");
        if (permBtn) permBtn.click();
      });
    }

    const moreTier = $("btn-composer-more-tier");
    if (moreTier) {
      moreTier.addEventListener("click", () => {
        hideComposerMorePopover();
        const tierSel = $("composer-tier-select");
        if (!tierSel) return;
        if (tierSel.dataset.composerFolded === "true" || getComputedStyle(tierSel).display === "none") {
          tierRevealOverride = true;
          applyComposerFoldLevel(lastFoldLevel);
          const restoreAfterUse = () => {
            tierRevealOverride = false;
            syncComposerResponsiveLayout();
          };
          tierSel.addEventListener("blur", restoreAfterUse, { once: true });
          tierSel.addEventListener("change", restoreAfterUse, { once: true });
        }
        if (typeof tierSel.focus === "function") tierSel.focus();
      });
    }

    const bar = document.querySelector(".composer-bar");
    if (bar && typeof ResizeObserver === "function" && !composerFoldObserver) {
      composerFoldObserver = new ResizeObserver(() => {
        scheduleComposerResponsiveLayout();
      });
      composerFoldObserver.observe(bar);
      const stage = document.querySelector(".center-stage");
      if (stage) composerFoldObserver.observe(stage);
    }

    window.addEventListener("resize", () => {
      syncComposerResponsiveLayout();
      if (moreBtn && getComputedStyle(moreBtn).display === "none") {
        hideComposerMorePopover();
      }
    });
    syncComposerResponsiveLayout();
  }

  function bindComposerUxEvents() {
    loadPersistedDrafts();
    loadPromptHistory();
    installModelButtonTooltipObserver();
    bindComposerMorePopover();

    const input = $("studio-input");
    const dock = document.querySelector(".composer-dock");
    if (input) {
      input.setAttribute("role", "combobox");
      input.setAttribute("aria-autocomplete", "list");
      input.setAttribute("aria-controls", "composer-suggest-popover");

      input.addEventListener("input", () => {
        historyCursor = -1;
        saveSessionDraft(state.activeSessionId, input.value);
        syncComposerSendState();
        refreshComposerSuggestions();
      });

      input.addEventListener("click", () => {
        refreshComposerSuggestions();
      });

      input.addEventListener("blur", () => {
        // Delay slightly so clicks on suggestions register before closing.
        setTimeout(() => {
          const pop = $("composer-suggest-popover");
          if (pop && !pop.contains(document.activeElement)) {
            closeComposerSuggest();
          }
        }, 120);
      });

      // Capture-phase keydown handler so autocomplete & prompt history run before submit.
      input.addEventListener(
        "keydown",
        (e) => {
          if (isComposerSuggestOpen()) {
            if (e.key === "ArrowDown") {
              e.preventDefault();
              e.stopImmediatePropagation();
              if (suggestItems.length) {
                suggestActiveIdx = (suggestActiveIdx + 1) % suggestItems.length;
                renderSuggestPopover();
              }
              return;
            }
            if (e.key === "ArrowUp") {
              e.preventDefault();
              e.stopImmediatePropagation();
              if (suggestItems.length) {
                suggestActiveIdx = (suggestActiveIdx - 1 + suggestItems.length) % suggestItems.length;
                renderSuggestPopover();
              }
              return;
            }
            if (e.key === "Tab" || (e.key === "Enter" && !e.shiftKey && !e.ctrlKey && !e.metaKey)) {
              if (e.isComposing || e.keyCode === 229) return;
              if (suggestItems[suggestActiveIdx]) {
                e.preventDefault();
                e.stopImmediatePropagation();
                acceptSuggestItem(suggestItems[suggestActiveIdx], e.key === "Enter");
                return;
              }
            }
            if (e.key === "Escape") {
              e.preventDefault();
              e.stopImmediatePropagation();
              closeComposerSuggest();
              return;
            }
          }

          // Prompt history recall with Up/Down when autocomplete is closed.
          if (e.key === "ArrowUp" && !e.shiftKey && !e.altKey && !e.ctrlKey && !e.metaKey) {
            if (e.isComposing || e.keyCode === 229) return;
            const atStart = input.selectionStart === 0 && input.selectionEnd === 0;
            const isSingleLine = !input.value.includes("\n");
            const arr = Array.isArray(state.promptHistory) ? state.promptHistory : [];
            if ((atStart || (isSingleLine && input.value.length === 0)) && arr.length > 0) {
              e.preventDefault();
              if (historyCursor === -1) {
                historyDraftStash = input.value;
                historyCursor = arr.length - 1;
              } else if (historyCursor > 0) {
                historyCursor -= 1;
              }
              input.value = arr[historyCursor] || "";
              input.setSelectionRange(input.value.length, input.value.length);
              saveSessionDraft(state.activeSessionId, input.value);
              syncComposerSendState();
              return;
            }
          }
          if (e.key === "ArrowDown" && !e.shiftKey && !e.altKey && !e.ctrlKey && !e.metaKey && historyCursor !== -1) {
            if (e.isComposing || e.keyCode === 229) return;
            const atEnd = input.selectionStart === input.value.length && input.selectionEnd === input.value.length;
            const arr = Array.isArray(state.promptHistory) ? state.promptHistory : [];
            if (atEnd) {
              e.preventDefault();
              if (historyCursor < arr.length - 1) {
                historyCursor += 1;
                input.value = arr[historyCursor] || "";
              } else {
                historyCursor = -1;
                input.value = historyDraftStash;
              }
              input.setSelectionRange(input.value.length, input.value.length);
              saveSessionDraft(state.activeSessionId, input.value);
              syncComposerSendState();
            }
          }
        },
        true
      );
    }

    ensureQueueDockElement();
    ensureStageDropOverlay();

    const stage = document.querySelector(".center-stage");
    const hasFileTransfer = (e) =>
      Boolean(e && e.dataTransfer && Array.from(e.dataTransfer.types || []).includes("Files"));

    if (stage) {
      stage.addEventListener("dragenter", (e) => {
        if (state.viewMode === "geek_tui" || !hasFileTransfer(e)) return;
        e.preventDefault();
        stageDragDepth += 1;
        setStageDropOverlayVisible(true);
        if (dock) dock.classList.add("is-drag-over");
      });
      stage.addEventListener("dragover", (e) => {
        if (state.viewMode === "geek_tui" || !hasFileTransfer(e)) return;
        e.preventDefault();
        e.dataTransfer.dropEffect = "copy";
        setStageDropOverlayVisible(true);
        if (dock) dock.classList.add("is-drag-over");
      });
      stage.addEventListener("dragleave", (e) => {
        if (!hasFileTransfer(e)) return;
        stageDragDepth = Math.max(0, stageDragDepth - 1);
        if (stageDragDepth === 0) {
          setStageDropOverlayVisible(false);
          if (dock) dock.classList.remove("is-drag-over");
        }
      });
      stage.addEventListener("drop", async (e) => {
        if (state.viewMode === "geek_tui" || !hasFileTransfer(e)) return;
        e.preventDefault();
        stageDragDepth = 0;
        setStageDropOverlayVisible(false);
        if (dock) dock.classList.remove("is-drag-over");
        const files = Array.from((e.dataTransfer && e.dataTransfer.files) || []);
        if (!files.length) return;
        if (typeof UI.handleAttachmentFilesBatch === "function") {
          await UI.handleAttachmentFilesBatch(files, { source: "drop" });
        } else {
          for (const file of files) {
            if (ALLOWED_IMAGE_TYPES.has(file.type)) {
              if (typeof UI.uploadImageFile === "function") await UI.uploadImageFile(file);
            } else {
              await addStagedTextAttachment(file);
            }
          }
        }
        syncComposerSendState();
      });
    }

    renderQueueDock();
    syncComposerSendState();
  }

  Object.assign(UI, {
    saveSessionDraft,
    restoreSessionDraft,
    clearSessionDraft,
    saveGeekDraft,
    restoreGeekDraft,
    clearGeekDraft,
    isEditedComposerDirty,
    preserveActiveEditIfDirty,
    saveSessionAttachments,
    restoreSessionAttachments,
    recordPromptHistory,
    syncComposerSendState,
    isComposerSuggestOpen,
    closeComposerSuggest,
    refreshComposerSuggestions,
    syncComposerResponsiveLayout,
    bindComposerUxEvents,
    getSessionQueue,
    classifyComposerSubmission,
    handleTurnSubmissionFailure,
    clearSessionFailureNotice,
    restoreFailedSubmission,
    dismissFailedSubmission,
    startQueueItemEdit,
    cancelQueueItemEdit,
    finishQueueItemEdit,
    getSessionStashedDrafts,
    pushStashedDraft,
    restoreStashedDraft,
    discardStashedDraft,
    enqueueMessage,
    dequeueNextMessage,
    restoreQueuedMessageFront,
    clearQueueWaitingConfig,
    removeQueuedMessage,
    steerQueuedMessage,
    consumePendingSteer,
    renderQueueDock,
    isSupportedTextFile,
    addStagedTextAttachment,
    removeStagedTextAttachment,
    clearStagedTextAttachments,
    restoreStagedTextAttachments,
    buildMessageWithTextAttachments,
    assembleQueueItemContent,
    consumeStagedTextAttachments,
    getTextAttachmentEpoch: getTextAttEpoch,
    bumpTextAttachmentEpoch: bumpTextAttEpoch,
  });
})();
