(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { API, ALLOWED_IMAGE_TYPES, state, el, $, showToast } = UI;

  const DRAFTS_STORAGE_KEY = "soma.drafts.v1";
  const HISTORY_STORAGE_KEY = "soma.promptHistory.v1";
  const MAX_DRAFTS = 30;
  const MAX_HISTORY = 50;

  const BUILTIN_SLASH_COMMANDS = [
    { cmd: "/help", args: "", desc: "查看所有可用斜杠命令", hasArgs: false },
    { cmd: "/new", args: "<session_id>", desc: "创建并切换到新会话", hasArgs: true },
    { cmd: "/mode", args: "<studio|geek_tui|native_tui>", desc: "切换界面视图模式", hasArgs: true },
    { cmd: "/live", args: "<prompt>", desc: "强制走已连接网关发送实时对话", hasArgs: true },
    { cmd: "/gateway", args: "", desc: "查看当前模型网关状态", hasArgs: false },
    { cmd: "/tools", args: "", desc: "列出当前工作区可用工具", hasArgs: false },
    { cmd: "/ls", args: "[path]", desc: "浏览工作区目录文件", hasArgs: true },
    { cmd: "/read", args: "<path>", desc: "读取指定文件内容", hasArgs: true },
    { cmd: "/grep", args: "<query>", desc: "在工作区搜索文本", hasArgs: true },
    { cmd: "/approve", args: "[id]", desc: "批准当前或指定的待审批操作", hasArgs: false },
    { cmd: "/reject", args: "[id]", desc: "拒绝当前或指定的待审批操作", hasArgs: false },
    { cmd: "/dispatch", args: "<prompt>", desc: "向本机算力池 (:4771) 派发任务", hasArgs: true },
    { cmd: "/engine", args: "", desc: "刷新本地算力池状态", hasArgs: false },
    { cmd: "/slots", args: "", desc: "查看算力池健康槽位画像", hasArgs: false },
    { cmd: "/race", args: "", desc: "查看最新 Best-of-N 竞速报告", hasArgs: false },
    { cmd: "/ext", args: "", desc: "查看已安装扩展与 MCP 状态", hasArgs: false },
    { cmd: "/mem", args: "<topic> <content>", desc: "写入持久化长期记忆", hasArgs: true },
    { cmd: "/recall", args: "<query>", desc: "按关键词召回相关记忆", hasArgs: true },
    { cmd: "/audit", args: "", desc: "导出 SHA-256 账单审计报告", hasArgs: false },
    { cmd: "/tui", args: "", desc: "热切换到原生 ratatui 终端窗口", hasArgs: false },
  ];

  let dynamicSlashCache = [];
  let dynamicSlashLoadedFor = null;
  let suggestItems = [];
  let suggestActiveIdx = 0;
  let suggestContext = null; // { kind: "slash"|"file", start: number, end: number, query: string }
  let fileFetchTimer = null;
  let fileFetchSeq = 0;
  let historyCursor = -1;
  let historyDraftStash = "";
  let dragDepth = 0;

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
    const ready = hasText || hasAtt;
    sendBtn.classList.toggle("is-ready", ready);
    sendBtn.disabled = !ready;
  }

  async function ensureDynamicSlashCommands() {
    const cacheKey = `${state.workspaceRoot || ""}|${state.activeSessionId || ""}`;
    if (dynamicSlashLoadedFor === cacheKey) return;
    dynamicSlashLoadedFor = cacheKey;
    const extras = [];
    try {
      const cmds = await API.listCommands();
      const list = Array.isArray(cmds) ? cmds : Array.isArray(cmds && cmds.commands) ? cmds.commands : [];
      for (const c of list) {
        const name = String((c && (c.name || c.id || c.command)) || "").trim();
        if (!name) continue;
        const slash = name.startsWith("/") ? name : `/${name}`;
        extras.push({
          cmd: slash,
          args: String((c && c.args_hint) || ""),
          desc: String((c && (c.description || c.summary)) || "自定义命令"),
          hasArgs: Boolean(c && c.args_hint),
          badge: "CMD",
        });
      }
    } catch {
      // Optional endpoint.
    }
    try {
      const skills = await API.listSkills();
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
    dynamicSlashCache = extras;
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
    for (const item of [...BUILTIN_SLASH_COMMANDS, ...dynamicSlashCache]) {
      const key = item.cmd.toLowerCase();
      if (seen.has(key)) continue;
      seen.add(key);
      merged.push(item);
    }
    const filtered = q
      ? merged.filter(
          (it) =>
            it.cmd.toLowerCase().includes(q) ||
            String(it.desc || "").toLowerCase().includes(q)
        )
      : merged;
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
      ensureDynamicSlashCommands().then(() => {
        if (suggestContext && suggestContext.kind === "slash") {
          const cur = detectSuggestContext(input);
          if (cur && cur.kind === "slash") updateSlashSuggestions(cur);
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

    if (dock) {
      dock.addEventListener("dragenter", (e) => {
        if (!e.dataTransfer || !Array.from(e.dataTransfer.types || []).includes("Files")) return;
        e.preventDefault();
        dragDepth += 1;
        dock.classList.add("is-drag-over");
      });
      dock.addEventListener("dragover", (e) => {
        if (!e.dataTransfer || !Array.from(e.dataTransfer.types || []).includes("Files")) return;
        e.preventDefault();
        e.dataTransfer.dropEffect = "copy";
        dock.classList.add("is-drag-over");
      });
      dock.addEventListener("dragleave", () => {
        dragDepth = Math.max(0, dragDepth - 1);
        if (dragDepth === 0) dock.classList.remove("is-drag-over");
      });
      dock.addEventListener("drop", async (e) => {
        e.preventDefault();
        dragDepth = 0;
        dock.classList.remove("is-drag-over");
        const files = Array.from((e.dataTransfer && e.dataTransfer.files) || []);
        if (!files.length) return;
        const insertedNames = [];
        for (const file of files) {
          if (ALLOWED_IMAGE_TYPES.has(file.type)) {
            await UI.uploadImageFile(file);
          } else if (file.name && input) {
            insertedNames.push(`@${file.name}`);
          }
        }
        if (insertedNames.length && input) {
          insertTextAtCaret(input, `${insertedNames.join(" ")} `);
          showToast(`已引用文件：${insertedNames.join(" ")}`);
        }
        syncComposerSendState();
      });
    }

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
  });
})();
