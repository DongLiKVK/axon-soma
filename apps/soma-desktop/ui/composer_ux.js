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
  if (state.pendingSteer === undefined) {
    state.pendingSteer = null;
  }
  if (!Array.isArray(state.stagedTextAttachments)) {
    state.stagedTextAttachments = [];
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

  function saveSessionDraft(sessionId, textOverride) {
    if (!sessionId) return;
    const input = $("studio-input");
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
    persistDrafts();
  }

  function restoreSessionDraft(sessionId) {
    loadPersistedDrafts();
    const input = $("studio-input");
    if (!input) return;
    const draft = sessionId ? state.sessionDrafts.get(sessionId) || "" : "";
    input.value = draft;
    historyCursor = -1;
    historyDraftStash = "";
    syncComposerSendState();
    renderQueueDock();
  }

  function clearSessionDraft(sessionId) {
    if (!sessionId) return;
    state.sessionDrafts.delete(sessionId);
    persistDrafts();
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

  function enqueueMessage(sessionId, text) {
    const clean = String(text || "").trim();
    if (!sessionId || !clean) return null;
    if (!(state.queuedMessages instanceof Map)) {
      state.queuedMessages = new Map();
    }
    let list = state.queuedMessages.get(sessionId);
    if (!Array.isArray(list)) {
      list = [];
      state.queuedMessages.set(sessionId, list);
    }
    const item = {
      id: `q-${Date.now()}-${++queueIdSeq}`,
      text: clean,
      createdAt: Date.now(),
      steer: false,
    };
    list.push(item);
    renderQueueDock();
    return item;
  }

  function dequeueNextMessage(sessionId) {
    if (!sessionId || !(state.queuedMessages instanceof Map)) return null;
    const list = state.queuedMessages.get(sessionId);
    if (!Array.isArray(list) || !list.length) return null;
    const next = list.shift();
    if (list.length === 0) state.queuedMessages.delete(sessionId);
    if (state.pendingSteer && state.pendingSteer.item && state.pendingSteer.item.id === next.id) {
      state.pendingSteer = null;
    }
    renderQueueDock();
    return next;
  }

  function removeQueuedMessage(sessionId, itemId) {
    if (!sessionId || !(state.queuedMessages instanceof Map)) return null;
    const list = state.queuedMessages.get(sessionId);
    if (!Array.isArray(list)) return null;
    const idx = list.findIndex((it) => it && it.id === itemId);
    if (idx < 0) return null;
    const [removed] = list.splice(idx, 1);
    if (list.length === 0) state.queuedMessages.delete(sessionId);
    if (state.pendingSteer && state.pendingSteer.item && state.pendingSteer.item.id === itemId) {
      state.pendingSteer = null;
    }
    renderQueueDock();
    return removed;
  }

  function consumePendingSteer(sessionId) {
    const pending = state.pendingSteer;
    if (!pending) return null;
    if (sessionId && pending.sessionId && pending.sessionId !== sessionId) return null;
    state.pendingSteer = null;
    if (pending.item && pending.sessionId) {
      removeQueuedMessage(pending.sessionId, pending.item.id);
    } else {
      renderQueueDock();
    }
    return pending;
  }

  async function steerQueuedMessage(sessionId, itemId) {
    if (!sessionId || !itemId) return;
    const list = getSessionQueue(sessionId);
    const item = list.find((it) => it && it.id === itemId);
    if (!item) return;
    item.steer = true;
    state.pendingSteer = { sessionId, item };
    renderQueueDock();
    if (!state.turnRunning) {
      const pending = consumePendingSteer(sessionId);
      if (pending && pending.item && typeof UI.submitQueuedMessage === "function") {
        try {
          await UI.submitQueuedMessage(pending.item.text);
        } catch (err) {
          enqueueMessage(sessionId, pending.item.text);
          showToast(`立即纠偏发送失败，已放回队列: ${err.message}`, true);
        }
      }
      return;
    }
    try {
      const cancelRes = await API.cancelTurn(sessionId);
      if (!cancelRes || cancelRes.cancelled === false) {
        state.turnRunning = false;
        const pending = consumePendingSteer(sessionId);
        if (pending && pending.item && typeof UI.submitQueuedMessage === "function") {
          try {
            await UI.submitQueuedMessage(pending.item.text);
          } catch (sendErr) {
            enqueueMessage(sessionId, pending.item.text);
            showToast(`立即纠偏发送失败，已放回队列: ${sendErr.message}`, true);
          }
        }
        return;
      }
      showToast("正在停止当前回合以立即纠偏…");
    } catch (err) {
      item.steer = false;
      if (state.pendingSteer && state.pendingSteer.item && state.pendingSteer.item.id === itemId) {
        state.pendingSteer = null;
      }
      renderQueueDock();
      showToast(`纠偏取消失败: ${err.message}`, true);
    }
  }

  async function addStagedTextAttachment(file) {
    if (!file) return false;
    const name = String(file.name || "attachment.txt").trim() || "attachment.txt";
    const size = Number(file.size || 0);
    if (size > MAX_TEXT_ATTACHMENT_BYTES) {
      showToast(`文件过大（超过 512 KiB 上限）：${name}`, true);
      return false;
    }
    if (!isSupportedTextFile(file)) {
      showToast(`暂不支持该文件类型：${name}`, true);
      return false;
    }
    const attachSessionId = state.activeSessionId;
    const attachGen = textAttGen;
    try {
      const content = await readFileAsText(file);
      if (attachGen !== textAttGen || state.activeSessionId !== attachSessionId) {
        return false;
      }
      if (content.includes("\0")) {
        showToast(`检测到二进制内容，已跳过：${name}`, true);
        return false;
      }
      if (!Array.isArray(state.stagedTextAttachments)) {
        state.stagedTextAttachments = [];
      }
      state.stagedTextAttachments.push({
        id: `txt-${Date.now()}-${++textAttSeq}`,
        name,
        size: size || content.length,
        ext: fileExtensionOf(name),
        content,
      });
      renderQueueDock();
      syncComposerSendState();
      showToast(`已附加文件：${name}`);
      return true;
    } catch (err) {
      showToast(`读取文件失败: ${err.message}`, true);
      return false;
    }
  }

  function removeStagedTextAttachment(id) {
    if (!Array.isArray(state.stagedTextAttachments)) return;
    state.stagedTextAttachments = state.stagedTextAttachments.filter((a) => a && a.id !== id);
    renderQueueDock();
    syncComposerSendState();
  }

  function clearStagedTextAttachments() {
    textAttGen += 1;
    state.stagedTextAttachments = [];
    renderQueueDock();
    syncComposerSendState();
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

  function consumeStagedTextAttachments(userText) {
    const cleanText = String(userText || "").trim();
    const list = Array.isArray(state.stagedTextAttachments) ? state.stagedTextAttachments.slice() : [];
    if (!list.length) return cleanText;
    const blocks = list.map((att) => {
      const fence = safeCodeFenceFor(att.content);
      const lang = att.ext ? att.ext.replace(/[^a-z0-9_+-]/gi, "") : "";
      return `[Attached file: ${att.name}]\n${fence}${lang}\n${att.content}\n${fence}`;
    });
    textAttGen += 1;
    state.stagedTextAttachments = [];
    renderQueueDock();
    syncComposerSendState();
    return cleanText ? `${blocks.join("\n\n")}\n\n${cleanText}` : blocks.join("\n\n");
  }

  function renderQueueDock() {
    const dock = ensureQueueDockElement();
    if (!dock) return;
    const sid = state.activeSessionId;
    const queue = getSessionQueue(sid);
    const textAtts = Array.isArray(state.stagedTextAttachments) ? state.stagedTextAttachments : [];
    dock.replaceChildren();
    if (!queue.length && !textAtts.length) {
      dock.classList.add("is-hidden");
      return;
    }
    dock.classList.remove("is-hidden");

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
      for (const item of queue) {
        const isSteering = Boolean(
          item.steer ||
            (state.pendingSteer && state.pendingSteer.item && state.pendingSteer.item.id === item.id)
        );
        const editBtn = el("button", {
          type: "button",
          className: "queue-action-btn",
          text: "编辑",
        });
        editBtn.addEventListener("click", () => {
          removeQueuedMessage(sid, item.id);
          const input = $("studio-input");
          if (input) {
            const existing = input.value;
            if (existing.trim().length > 0 && existing.trim() !== item.text.trim()) {
              enqueueMessage(sid, existing);
              showToast("原草稿已暂存到待发送队列");
            }
            input.value = item.text;
            saveSessionDraft(sid, item.text);
            syncComposerSendState();
            input.focus();
            input.setSelectionRange(input.value.length, input.value.length);
          }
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
          disabled: isSteering,
        });
        steerBtn.addEventListener("click", () => {
          steerQueuedMessage(sid, item.id);
        });

        const previewText = item.text.replace(/\s+/g, " ").trim();
        itemsWrap.appendChild(
          el("div", { className: `queue-item${isSteering ? " is-steering" : ""}` }, [
            el("span", { className: "queue-item-text", title: item.text, text: previewText }),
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

  function bindComposerUxEvents() {
    loadPersistedDrafts();
    loadPromptHistory();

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
        for (const file of files) {
          if (ALLOWED_IMAGE_TYPES.has(file.type)) {
            if (typeof UI.uploadImageFile === "function") {
              await UI.uploadImageFile(file);
            }
          } else {
            await addStagedTextAttachment(file);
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
    recordPromptHistory,
    syncComposerSendState,
    isComposerSuggestOpen,
    closeComposerSuggest,
    refreshComposerSuggestions,
    bindComposerUxEvents,
    getSessionQueue,
    enqueueMessage,
    dequeueNextMessage,
    removeQueuedMessage,
    steerQueuedMessage,
    consumePendingSteer,
    renderQueueDock,
    addStagedTextAttachment,
    removeStagedTextAttachment,
    clearStagedTextAttachments,
    consumeStagedTextAttachments,
  });
})();
