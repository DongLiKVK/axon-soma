(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { API, state, el, $, showToast } = UI;

  const HISTORY_KEY = "soma.terminalHistory.v1";
  const MAX_HISTORY = 40;
  const MAX_ENTRIES = 200;

  const ANSI_FG_COLORS = {
    30: "#1e1e1e",
    31: "#e06c75",
    32: "#98c379",
    33: "#e5c07b",
    34: "#61afef",
    35: "#c678dd",
    36: "#56b6c2",
    37: "#dcdfe4",
    90: "#5c6370",
    91: "#ff7b86",
    92: "#b5e890",
    93: "#ffd68a",
    94: "#7cc4ff",
    95: "#de95f5",
    96: "#70d6e3",
    97: "#ffffff",
  };

  const ANSI_BG_COLORS = {
    40: "#1e1e1e",
    41: "#7a2630",
    42: "#2c5433",
    43: "#6b5423",
    44: "#214b70",
    45: "#5a2b69",
    46: "#1f5961",
    47: "#c8ccd4",
    100: "#4b5263",
    101: "#b83b48",
    102: "#46824f",
    103: "#9e7b2e",
    104: "#3271a8",
    105: "#87429c",
    106: "#2f8591",
    107: "#f0f2f5",
  };

  let history = [];
  let historyIdx = -1;
  let draftStash = "";
  let activeInteractiveController = null;

  function loadHistory() {
    try {
      const raw = localStorage.getItem(HISTORY_KEY);
      if (!raw) return;
      const parsed = JSON.parse(raw);
      if (Array.isArray(parsed)) {
        history = parsed.filter((x) => typeof x === "string" && x.trim()).slice(-MAX_HISTORY);
      }
    } catch {
      // Ignore storage errors.
    }
  }

  function hydrateTerminalHistory(list) {
    if (!Array.isArray(list)) return;
    const cleaned = list
      .filter((x) => typeof x === "string" && x.trim())
      .map((x) => x.trim())
      .slice(-MAX_HISTORY);
    if (!cleaned.length) {
      if (!history.length) loadHistory();
      return;
    }
    history = cleaned;
    historyIdx = -1;
    draftStash = "";
    try {
      localStorage.setItem(HISTORY_KEY, JSON.stringify(history));
    } catch {
      // Ignore storage quota errors.
    }
  }

  function pushHistory(cmd) {
    const clean = String(cmd || "").trim();
    if (!clean) return;
    if (history[history.length - 1] !== clean) history.push(clean);
    if (history.length > MAX_HISTORY) history = history.slice(-MAX_HISTORY);
    historyIdx = -1;
    draftStash = "";
    try {
      localStorage.setItem(HISTORY_KEY, JSON.stringify(history));
    } catch {
      // Ignore storage quota errors.
    }
    if (typeof UI.scheduleUiPrefsSync === "function") {
      UI.scheduleUiPrefsSync({ terminal_history: history.slice() });
    }
  }

  function trimOutputCap(output) {
    while (output.children.length > MAX_ENTRIES) {
      output.removeChild(output.firstElementChild);
    }
  }

  function clearPlaceholder(output) {
    const hint = output.querySelector(".empty-hint");
    if (hint) hint.remove();
  }

  function findLoopbackUrl(text) {
    const match = /https?:\/\/(?:127\.0\.0\.1|localhost|\[::1\])(?::\d+)?[^\s"'<>]*/i.exec(
      String(text || "")
    );
    if (!match) return "";
    const cleaned = match[0].replace(/[.,;:!?)]+$/, "");
    if (typeof UI.isLoopbackPreviewUrl === "function" && UI.isLoopbackPreviewUrl(cleaned)) {
      return cleaned;
    }
    return "";
  }

  function createPreviewButton(url) {
    const btn = el("button", {
      type: "button",
      className: "btn btn-secondary btn-xs",
      text: "预览 ↗",
      title: `在右侧浏览器预览 ${url}`,
    });
    btn.addEventListener("click", () => {
      if (typeof UI.openUrlInCompanion === "function") {
        UI.openUrlInCompanion(url);
      }
    });
    return btn;
  }

  function createAnsiState() {
    return {
      bold: false,
      dim: false,
      italic: false,
      underline: false,
      fg: null,
      bg: null,
    };
  }

  function applySgrCodes(st, paramStr) {
    const raw = paramStr ? paramStr.split(";") : ["0"];
    for (let i = 0; i < raw.length; i += 1) {
      const code = raw[i] === "" ? 0 : parseInt(raw[i], 10);
      if (Number.isNaN(code)) continue;
      if (code === 0) {
        st.bold = false;
        st.dim = false;
        st.italic = false;
        st.underline = false;
        st.fg = null;
        st.bg = null;
      } else if (code === 1) {
        st.bold = true;
      } else if (code === 2) {
        st.dim = true;
      } else if (code === 3) {
        st.italic = true;
      } else if (code === 4) {
        st.underline = true;
      } else if (code === 22) {
        st.bold = false;
        st.dim = false;
      } else if (code === 23) {
        st.italic = false;
      } else if (code === 24) {
        st.underline = false;
      } else if (code === 39) {
        st.fg = null;
      } else if (code === 49) {
        st.bg = null;
      } else if (ANSI_FG_COLORS[code]) {
        st.fg = code;
      } else if (ANSI_BG_COLORS[code]) {
        st.bg = code;
      }
    }
  }

  function appendStyledRun(container, text, st) {
    if (!text) return;
    const hasStyle = st.bold || st.dim || st.italic || st.underline || st.fg !== null || st.bg !== null;
    if (!hasStyle) {
      container.appendChild(document.createTextNode(text));
      return;
    }
    const span = document.createElement("span");
    const classes = [];
    if (st.bold) {
      classes.push("ansi-bold");
      span.style.fontWeight = "700";
    }
    if (st.dim) {
      classes.push("ansi-dim");
      span.style.opacity = "0.7";
    }
    if (st.italic) {
      classes.push("ansi-italic");
      span.style.fontStyle = "italic";
    }
    if (st.underline) {
      classes.push("ansi-underline");
      span.style.textDecoration = "underline";
    }
    if (st.fg !== null && ANSI_FG_COLORS[st.fg]) {
      classes.push(`ansi-fg-${st.fg}`);
      span.style.color = ANSI_FG_COLORS[st.fg];
    }
    if (st.bg !== null && ANSI_BG_COLORS[st.bg]) {
      classes.push(`ansi-bg-${st.bg}`);
      span.style.backgroundColor = ANSI_BG_COLORS[st.bg];
    }
    if (classes.length) span.className = classes.join(" ");
    span.textContent = text;
    container.appendChild(span);
  }

  /**
   * Pure safe-DOM ANSI SGR parser. Renders styled spans into `container`
   * while stripping unknown CSI/OSC escape sequences.
   */
  function renderAnsiRuns(container, text) {
    if (!container) return;
    const input = String(text || "");
    const st = createAnsiState();
    let i = 0;
    let plainStart = 0;

    while (i < input.length) {
      if (input.charCodeAt(i) !== 0x1b) {
        i += 1;
        continue;
      }
      if (i > plainStart) {
        appendStyledRun(container, input.slice(plainStart, i), st);
      }

      const next = i + 1 < input.length ? input[i + 1] : "";
      if (next === "[") {
        // CSI sequence: ESC [ params final-byte (0x40..0x7E)
        let j = i + 2;
        while (j < input.length) {
          const chCode = input.charCodeAt(j);
          if (chCode >= 0x40 && chCode <= 0x7e) break;
          j += 1;
        }
        if (j < input.length) {
          const finalByte = input[j];
          const params = input.slice(i + 2, j);
          if (finalByte === "m") {
            applySgrCodes(st, params);
          }
          i = j + 1;
        } else {
          i = input.length;
        }
      } else if (next === "]") {
        // OSC sequence: ESC ] ... (BEL or ESC \)
        let j = i + 2;
        while (j < input.length) {
          const chCode = input.charCodeAt(j);
          if (chCode === 0x07) {
            j += 1;
            break;
          }
          if (chCode === 0x1b && j + 1 < input.length && input[j + 1] === "\\") {
            j += 2;
            break;
          }
          j += 1;
        }
        i = j;
      } else {
        // Other 2-byte ESC sequence: strip cleanly.
        i = Math.min(i + 2, input.length);
      }
      plainStart = i;
    }

    if (plainStart < input.length) {
      appendStyledRun(container, input.slice(plainStart), st);
    }
  }

  function stripAnsiForScan(text) {
    return String(text || "")
      .replace(/\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)/g, "")
      .replace(/\x1b\[[0-?]*[ -/]*[@-~]/g, "");
  }

  function appendEntry(cls, text, actionBtn, outputOverride) {
    const output = outputOverride || $("companion-terminal-output");
    if (!output) return null;
    clearPlaceholder(output);
    const rawText = String(text || "");
    let effectiveAction = actionBtn;
    if (!effectiveAction && cls !== "is-cmd") {
      const url = findLoopbackUrl(stripAnsiForScan(rawText));
      if (url) {
        effectiveAction = createPreviewButton(url);
      }
    }
    const contentSpan = document.createElement("span");
    renderAnsiRuns(contentSpan, rawText);
    const children = [contentSpan];
    if (effectiveAction) children.push(effectiveAction);
    const node = el("div", { className: `terminal-entry${cls ? ` ${cls}` : ""}` }, children);
    output.appendChild(node);
    trimOutputCap(output);
    output.scrollTop = output.scrollHeight;
    return node;
  }

  function appendTerminalStreamChunk(chunk, outputOverride) {
    if (!chunk) return;
    const output = outputOverride || $("companion-terminal-output");
    if (!output) return;
    clearPlaceholder(output);
    const rawChunk = String(chunk);
    const last = output.lastElementChild;
    if (last && last.dataset && last.dataset.streaming === "true") {
      renderAnsiRuns(last, rawChunk);
      output.scrollTop = output.scrollHeight;
      return;
    }
    const node = el("div", { className: "terminal-entry" });
    node.dataset.streaming = "true";
    renderAnsiRuns(node, rawChunk);
    const url = findLoopbackUrl(stripAnsiForScan(rawChunk));
    if (url) {
      node.appendChild(createPreviewButton(url));
    }
    output.appendChild(node);
    trimOutputCap(output);
    output.scrollTop = output.scrollHeight;
  }

  function appendTerminalResult(ev) {
    const output = $("companion-terminal-output");
    if (!output) return;
    const last = output.lastElementChild;
    if (last && last.dataset && last.dataset.streaming === "true") {
      delete last.dataset.streaming;
    }
    if (ev && ev.is_error) {
      appendEntry("is-err", `[exit error] ${ev.summary || ev.output || "command failed"}`);
    }
  }

  function refreshCompanionTerminal(cwdOverride) {
    const cwd = cwdOverride || $("companion-terminal-cwd");
    if (cwd) {
      const base =
        typeof UI.workspaceBasename === "function"
          ? UI.workspaceBasename(state.workspaceRoot)
          : state.workspaceRoot || "workspace";
      cwd.textContent = base;
      cwd.title = state.workspaceRoot || "";
    }
  }

  function isNotFoundOrUnmountedError(err) {
    const msg = String((err && err.message) || "");
    return /404|not found|not implemented/i.test(msg);
  }

  async function runViaInvokeTool(command, outputEl, runBtnEl) {
    if (runBtnEl) runBtnEl.disabled = true;
    try {
      const res = await API.invokeTool(state.activeSessionId, {
        tool_name: "run_command",
        arguments: { command },
        timestamp_ms: Date.now(),
      });
      if (res && res.status === "approval_required") {
        const locateBtn = el("button", {
          type: "button",
          className: "btn btn-secondary btn-xs",
          text: "定位审批卡片",
        });
        locateBtn.addEventListener("click", () => {
          if (typeof UI.setInspectorOpen === "function") UI.setInspectorOpen(false);
          if (typeof UI.scrollToLatestApproval === "function") UI.scrollToLatestApproval();
        });
        appendEntry("is-warn", "需审批确认后才会执行该命令", locateBtn, outputEl);
        showToast("命令需确认审批，请在对话流中处理");
        return;
      }

      const payload = res && (res.output || res.result || res.stdout || res.content);
      if (payload && typeof payload === "object") {
        const stdout = payload.stdout ? String(payload.stdout) : "";
        const stderr = payload.stderr ? String(payload.stderr) : "";
        const combined =
          [stdout, stderr].filter(Boolean).join("\n") || JSON.stringify(payload, null, 2);
        appendEntry(payload.exit_code && payload.exit_code !== 0 ? "is-err" : "", combined, null, outputEl);
      } else if (payload !== undefined && payload !== null && String(payload).trim()) {
        appendEntry("", String(payload), null, outputEl);
      } else {
        appendEntry("", "（命令已执行，无文本输出）", null, outputEl);
      }
    } catch (err) {
      appendEntry("is-err", `执行失败: ${err.message}`, null, outputEl);
    } finally {
      if (runBtnEl) runBtnEl.disabled = false;
    }
  }

  function mountInteractiveTerminal(opts) {
    const options = opts || {};
    const outputEl = options.outputEl || $("companion-terminal-output");
    const cwdEl = options.cwdEl || $("companion-terminal-cwd");
    const runBtnEl = options.runBtnEl || $("btn-terminal-run");
    const pollIntervalMs = Number(options.pollIntervalMs) > 0 ? Number(options.pollIntervalMs) : 350;

    let interactiveAvailable =
      Boolean(API) &&
      typeof API.terminalWrite === "function" &&
      typeof API.terminalPoll === "function";
    let pollTimer = null;
    let pollInFlight = false;
    let pollOffset = 0;
    let polledSessionId = null;
    let destroyed = false;

    function stopPolling() {
      if (pollTimer !== null) {
        clearInterval(pollTimer);
        pollTimer = null;
      }
    }

    async function pollOnce() {
      if (destroyed || !interactiveAvailable || pollInFlight || !state.activeSessionId) return;
      if (polledSessionId !== state.activeSessionId) {
        polledSessionId = state.activeSessionId;
        pollOffset = 0;
      }
      pollInFlight = true;
      try {
        const chunk = await API.terminalPoll(state.activeSessionId, { offset: pollOffset });
        if (!chunk || destroyed) return;
        if (typeof chunk.next_offset === "number") {
          pollOffset = chunk.next_offset;
        }
        if (chunk.truncated) {
          appendEntry("is-warn", "[输出超出 64 KiB 缓冲区，较早内容已截断]", null, outputEl);
        }
        if (chunk.data) {
          appendEntry("", chunk.data, null, outputEl);
        }
        if (chunk.exited) {
          const codeLabel =
            chunk.exit_code !== null && chunk.exit_code !== undefined
              ? ` (code ${chunk.exit_code})`
              : "";
          appendEntry("is-warn", `[终端进程已退出${codeLabel}]`, null, outputEl);
        }
      } catch (err) {
        if (isNotFoundOrUnmountedError(err)) {
          interactiveAvailable = false;
          stopPolling();
        }
      } finally {
        pollInFlight = false;
      }
    }

    function ensurePolling() {
      if (!interactiveAvailable || pollTimer !== null || destroyed) return;
      pollTimer = setInterval(() => {
        void pollOnce();
      }, pollIntervalMs);
    }

    async function resize(cols, rows) {
      if (
        !interactiveAvailable ||
        !state.activeSessionId ||
        !API ||
        typeof API.terminalResize !== "function"
      ) {
        return;
      }
      try {
        await API.terminalResize(state.activeSessionId, {
          cols: Number(cols) || 120,
          rows: Number(rows) || 36,
        });
      } catch (err) {
        if (isNotFoundOrUnmountedError(err)) {
          interactiveAvailable = false;
          stopPolling();
        }
      }
    }

    async function sendCommand(rawCmd) {
      const command = String(rawCmd || "").trim();
      if (!command) return;
      if (!state.activeSessionId) {
        showToast("当前无活跃会话，无法执行命令", true);
        return;
      }
      pushHistory(command);
      appendEntry("is-cmd", `$ ${command}`, null, outputEl);
      refreshCompanionTerminal(cwdEl);

      if (interactiveAvailable) {
        if (runBtnEl) runBtnEl.disabled = true;
        try {
          await API.terminalWrite(state.activeSessionId, { data: `${command}\n` });
          ensurePolling();
          await pollOnce();
          return;
        } catch (err) {
          if (isNotFoundOrUnmountedError(err)) {
            interactiveAvailable = false;
            stopPolling();
            // Seamless fallback to existing run_command channel.
          } else {
            appendEntry("is-err", `执行失败: ${err.message}`, null, outputEl);
            return;
          }
        } finally {
          if (runBtnEl) runBtnEl.disabled = false;
        }
      }

      await runViaInvokeTool(command, outputEl, runBtnEl);
    }

    function clear() {
      if (!outputEl) return;
      outputEl.replaceChildren(
        el("div", {
          className: "empty-hint",
          text: "已清空。输入工作区命令并按 Enter 执行。",
        })
      );
    }

    function destroy() {
      destroyed = true;
      stopPolling();
    }

    if (interactiveAvailable && options.cols && options.rows) {
      void resize(options.cols, options.rows);
    }

    return {
      sendCommand,
      clear,
      resize,
      destroy,
      isInteractive: () => interactiveAvailable,
    };
  }

  async function runTerminalCommand(rawCmd) {
    if (!activeInteractiveController) {
      activeInteractiveController = mountInteractiveTerminal();
    }
    await activeInteractiveController.sendCommand(rawCmd);
  }

  function bindCompanionTerminalEvents() {
    loadHistory();
    refreshCompanionTerminal();
    if (activeInteractiveController) {
      activeInteractiveController.destroy();
    }
    activeInteractiveController = mountInteractiveTerminal();

    const form = $("companion-terminal-form");
    const input = $("companion-terminal-input");
    if (form && input) {
      form.addEventListener("submit", async (e) => {
        e.preventDefault();
        const cmd = input.value;
        input.value = "";
        await runTerminalCommand(cmd);
      });
      input.addEventListener("keydown", (e) => {
        if (e.key === "ArrowUp" && history.length) {
          e.preventDefault();
          if (historyIdx === -1) {
            draftStash = input.value;
            historyIdx = history.length - 1;
          } else if (historyIdx > 0) {
            historyIdx -= 1;
          }
          input.value = history[historyIdx] || "";
        } else if (e.key === "ArrowDown" && historyIdx !== -1) {
          e.preventDefault();
          if (historyIdx < history.length - 1) {
            historyIdx += 1;
            input.value = history[historyIdx] || "";
          } else {
            historyIdx = -1;
            input.value = draftStash;
          }
        }
      });
    }

    const clearBtn = $("btn-terminal-clear");
    if (clearBtn) {
      clearBtn.addEventListener("click", () => {
        if (activeInteractiveController) {
          activeInteractiveController.clear();
        }
      });
    }

    document.querySelectorAll("#companion-terminal-quick [data-term-cmd]").forEach((chip) => {
      chip.addEventListener("click", () => {
        const cmd = chip.dataset.termCmd;
        if (cmd) runTerminalCommand(cmd);
      });
    });
  }

  Object.assign(UI, {
    renderAnsiRuns,
    mountInteractiveTerminal,
    refreshCompanionTerminal,
    appendTerminalStreamChunk,
    appendTerminalResult,
    runTerminalCommand,
    bindCompanionTerminalEvents,
    hydrateTerminalHistory,
  });
})();
