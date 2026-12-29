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
  let terminalEventsController = null;
  const streamNodeStates = new WeakMap();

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

  function createAnsiStreamState() {
    return {
      style: createAnsiState(),
      tail: "",
    };
  }

  /**
   * Pure safe-DOM ANSI SGR parser. Renders styled spans into `container`
   * while stripping unknown CSI/OSC escape sequences.
   * When `streamState` is provided, retains SGR attributes and incomplete
   * escape sequence tails across chunks.
   */
  function renderAnsiRuns(container, text, streamState) {
    if (!container) return;
    const st = streamState
      ? streamState.style || (streamState.style = createAnsiState())
      : createAnsiState();
    const input = (streamState && streamState.tail ? streamState.tail : "") + String(text || "");
    if (streamState) {
      streamState.tail = "";
    }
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

      if (i + 1 >= input.length) {
        if (streamState) {
          streamState.tail = input.slice(i);
          plainStart = input.length;
        } else {
          plainStart = input.length;
        }
        break;
      }

      const next = input[i + 1];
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
          if (streamState && input.length - i <= 1024) {
            streamState.tail = input.slice(i);
          }
          plainStart = input.length;
          break;
        }
      } else if (next === "]") {
        // OSC sequence: ESC ] ... (BEL or ESC \)
        let j = i + 2;
        let terminated = false;
        while (j < input.length) {
          const chCode = input.charCodeAt(j);
          if (chCode === 0x07) {
            j += 1;
            terminated = true;
            break;
          }
          if (chCode === 0x1b) {
            if (j + 1 >= input.length) {
              break;
            }
            if (input[j + 1] === "\\") {
              j += 2;
              terminated = true;
              break;
            }
          }
          j += 1;
        }
        if (terminated) {
          i = j;
        } else {
          if (streamState && input.length - i <= 1024) {
            streamState.tail = input.slice(i);
          }
          plainStart = input.length;
          break;
        }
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

  function appendEntry(cls, text, actionBtn, outputOverride, ansiStreamState) {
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
    renderAnsiRuns(contentSpan, rawText, ansiStreamState);
    if (ansiStreamState && contentSpan.childNodes.length === 0 && !effectiveAction) {
      return null;
    }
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
      let nodeState = streamNodeStates.get(last);
      if (!nodeState) {
        nodeState = {
          ansi: createAnsiStreamState(),
          scanTail: "",
          hasPreviewUrl: false,
          contentSpan: last,
        };
        streamNodeStates.set(last, nodeState);
      }
      renderAnsiRuns(nodeState.contentSpan, rawChunk, nodeState.ansi);
      const scanTarget = stripAnsiForScan(nodeState.scanTail + rawChunk);
      nodeState.scanTail = (nodeState.scanTail + rawChunk).slice(-512);
      if (!nodeState.hasPreviewUrl) {
        const url = findLoopbackUrl(scanTarget);
        if (url) {
          nodeState.hasPreviewUrl = true;
          last.appendChild(createPreviewButton(url));
        }
      }
      output.scrollTop = output.scrollHeight;
      return;
    }
    const contentSpan = document.createElement("span");
    const nodeState = {
      ansi: createAnsiStreamState(),
      scanTail: rawChunk.slice(-512),
      hasPreviewUrl: false,
      contentSpan,
    };
    renderAnsiRuns(contentSpan, rawChunk, nodeState.ansi);
    const node = el("div", { className: "terminal-entry" }, [contentSpan]);
    node.dataset.streaming = "true";
    const url = findLoopbackUrl(stripAnsiForScan(rawChunk));
    if (url) {
      nodeState.hasPreviewUrl = true;
      node.appendChild(createPreviewButton(url));
    }
    streamNodeStates.set(node, nodeState);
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
      streamNodeStates.delete(last);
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
    if (err && (err.status === 404 || err.status === 501)) return true;
    const msg = `${(err && err.rawMessage) || ""} ${(err && err.message) || ""}`;
    return /404|not found|not implemented/i.test(msg);
  }

  function estimateTerminalGrid(targetEl) {
    if (!targetEl) return null;
    const w = targetEl.clientWidth || 0;
    const h = targetEl.clientHeight || 0;
    if (w < 40 || h < 40) return null;
    const cols = Math.max(40, Math.min(300, Math.floor(w / 8)));
    const rows = Math.max(10, Math.min(120, Math.floor(h / 18)));
    return { cols, rows };
  }

  async function runViaInvokeTool(command, outputEl, runBtnEl, sessionId, opts) {
    const reqSid = sessionId !== undefined ? sessionId : state.activeSessionId;
    const isDestroyed =
      opts && typeof opts.isDestroyed === "function" ? opts.isDestroyed : () => false;
    const managedPending = Boolean(opts && opts.managedPending);
    if (!managedPending && runBtnEl) runBtnEl.disabled = true;
    try {
      const res = await API.invokeTool(reqSid, {
        tool_name: "run_command",
        arguments: { command },
        timestamp_ms: Date.now(),
      });
      if (isDestroyed() || state.activeSessionId !== reqSid) return;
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

      const payload = res && (res.result || res.output || res.stdout || res.content);
      if (payload && typeof payload === "object") {
        if ("output" in payload) {
          const outText = payload.output !== null && payload.output !== undefined ? String(payload.output) : "";
          appendEntry(
            payload.ok === false ? "is-err" : "",
            outText.trim() ? outText : "（命令已执行，无文本输出）",
            null,
            outputEl
          );
        } else {
          const stdout = payload.stdout ? String(payload.stdout) : "";
          const stderr = payload.stderr ? String(payload.stderr) : "";
          const combined =
            [stdout, stderr].filter(Boolean).join("\n") || JSON.stringify(payload, null, 2);
          appendEntry(payload.exit_code && payload.exit_code !== 0 ? "is-err" : "", combined, null, outputEl);
        }
      } else if (payload !== undefined && payload !== null && String(payload).trim()) {
        appendEntry("", String(payload), null, outputEl);
      } else {
        appendEntry("", "（命令已执行，无文本输出）", null, outputEl);
      }
    } catch (err) {
      if (isDestroyed() || state.activeSessionId !== reqSid) return;
      appendEntry("is-err", `执行失败: ${err.message}`, null, outputEl);
    } finally {
      if (!managedPending && runBtnEl && !isDestroyed()) runBtnEl.disabled = false;
    }
  }

  function isTerminalVisibleForPolling() {
    if (document.hidden) return false;
    if (state.viewMode !== "studio") return false;
    if (typeof UI.isCompanionOpen === "function") {
      if (!UI.isCompanionOpen()) return false;
    } else {
      const side = $("companion-sidebar");
      if (!side || side.classList.contains("is-collapsed")) return false;
    }
    if (typeof UI.isCompanionTabVisible === "function") {
      return Boolean(UI.isCompanionTabVisible("terminal"));
    }
    const pane = $("companion-pane-terminal");
    return Boolean(
      pane &&
        (pane.classList.contains("is-active") || pane.classList.contains("is-secondary-active"))
    );
  }

  function mountInteractiveTerminal(opts) {
    const options = opts || {};
    const outputEl = options.outputEl || $("companion-terminal-output");
    const cwdEl = options.cwdEl || $("companion-terminal-cwd");
    const runBtnEl = options.runBtnEl || $("btn-terminal-run");
    const pollIntervalMs = Number(options.pollIntervalMs) > 0 ? Number(options.pollIntervalMs) : 350;

    const hasInteractiveApi = () =>
      Boolean(API) &&
      typeof API.terminalWrite === "function" &&
      typeof API.terminalPoll === "function";

    let interactiveAvailable = hasInteractiveApi();
    let terminalStarted = false;
    let terminalExited = false;
    let pollTimer = null;
    let pollInFlight = false;
    let pollOffset = 0;
    let polledSessionId = state.activeSessionId || null;
    let pollAnsiState = createAnsiStreamState();
    let pendingCmdCount = 0;
    let destroyed = false;
    let resizeObserver = null;
    let resizeTimer = null;
    let lastCols = 0;
    let lastRows = 0;

    function stopPolling() {
      if (pollTimer !== null) {
        clearInterval(pollTimer);
        pollTimer = null;
      }
    }

    function shouldPoll() {
      if (destroyed) return false;
      if (!interactiveAvailable || !terminalStarted || terminalExited) return false;
      if (!state.activeSessionId) return false;
      return isTerminalVisibleForPolling();
    }

    function syncSessionState() {
      const curSid = state.activeSessionId || null;
      if (curSid !== polledSessionId) {
        polledSessionId = curSid;
        pollOffset = 0;
        pollAnsiState = createAnsiStreamState();
        interactiveAvailable = hasInteractiveApi();
        terminalStarted = false;
        terminalExited = false;
        lastCols = 0;
        lastRows = 0;
        stopPolling();
      }
    }

    function beginPendingCmd() {
      pendingCmdCount += 1;
      if (runBtnEl) runBtnEl.disabled = true;
    }

    function endPendingCmd() {
      pendingCmdCount = Math.max(0, pendingCmdCount - 1);
      if (runBtnEl && !destroyed) {
        runBtnEl.disabled = pendingCmdCount > 0;
      }
    }

    async function pollOnce() {
      if (destroyed) return;
      syncSessionState();
      if (!shouldPoll()) {
        stopPolling();
        return;
      }
      if (pollInFlight) return;
      const reqSid = state.activeSessionId;
      pollInFlight = true;
      try {
        const chunk = await API.terminalPoll(reqSid, pollOffset);
        if (!chunk || destroyed || state.activeSessionId !== reqSid) return;
        if (typeof chunk.next_offset === "number") {
          pollOffset = chunk.next_offset;
        }
        if (chunk.truncated) {
          pollAnsiState = createAnsiStreamState();
          appendEntry("is-warn", "[输出超出 64 KiB 缓冲区，较早内容已截断]", null, outputEl);
        }
        if (chunk.data) {
          appendEntry("", chunk.data, null, outputEl, pollAnsiState);
        }
        if (chunk.exited) {
          terminalExited = true;
          stopPolling();
          const codeLabel =
            chunk.exit_code !== null && chunk.exit_code !== undefined
              ? ` (code ${chunk.exit_code})`
              : "";
          appendEntry("is-warn", `[终端进程已退出${codeLabel}]`, null, outputEl);
        }
      } catch (err) {
        if (destroyed || state.activeSessionId !== reqSid) return;
        if (isNotFoundOrUnmountedError(err)) {
          interactiveAvailable = false;
          stopPolling();
        }
      } finally {
        pollInFlight = false;
      }
    }

    function ensurePolling() {
      if (!shouldPoll() || pollTimer !== null) return;
      pollTimer = setInterval(() => {
        void pollOnce();
      }, pollIntervalMs);
    }

    function syncPolling() {
      if (destroyed) {
        stopPolling();
        return;
      }
      syncSessionState();
      if (!shouldPoll()) {
        stopPolling();
        return;
      }
      if (pollTimer === null) {
        ensurePolling();
        void pollOnce();
      }
    }

    async function resize(cols, rows) {
      if (destroyed) return;
      syncSessionState();
      if (
        !interactiveAvailable ||
        !terminalStarted ||
        terminalExited ||
        !state.activeSessionId ||
        !API ||
        typeof API.terminalResize !== "function"
      ) {
        return;
      }
      const nextCols = Number(cols) || 120;
      const nextRows = Number(rows) || 36;
      const reqSid = state.activeSessionId;
      try {
        await API.terminalResize(reqSid, {
          cols: nextCols,
          rows: nextRows,
        });
        if (destroyed || state.activeSessionId !== reqSid) return;
        lastCols = nextCols;
        lastRows = nextRows;
      } catch (err) {
        if (destroyed || state.activeSessionId !== reqSid) return;
        if (isNotFoundOrUnmountedError(err)) {
          interactiveAvailable = false;
          stopPolling();
        }
      }
    }

    async function sendCommand(rawCmd) {
      if (destroyed) return;
      syncSessionState();
      const command = String(rawCmd || "").trim();
      if (!command) return;
      const reqSid = state.activeSessionId;
      if (!reqSid) {
        showToast("当前无活跃会话，无法执行命令", true);
        return;
      }
      pushHistory(command);
      appendEntry("is-cmd", `$ ${command}`, null, outputEl);
      refreshCompanionTerminal(cwdEl);

      beginPendingCmd();
      try {
        if (interactiveAvailable) {
          let fallback = false;
          if (terminalExited) {
            try {
              if (typeof API.terminalClose === "function") {
                await API.terminalClose(reqSid);
              }
            } catch {
              // Ignore cleanup error before spawning a fresh PTY.
            }
            if (destroyed || state.activeSessionId !== reqSid) return;
            terminalStarted = false;
            terminalExited = false;
          }
          try {
            await API.terminalWrite(reqSid, { data: `${command}\n` });
            if (destroyed || state.activeSessionId !== reqSid) return;
            terminalStarted = true;
            terminalExited = false;
            ensurePolling();
            await pollOnce();
            return;
          } catch (err) {
            if (destroyed || state.activeSessionId !== reqSid) return;
            if (isNotFoundOrUnmountedError(err)) {
              interactiveAvailable = false;
              terminalStarted = false;
              stopPolling();
              // Seamless fallback to existing run_command channel.
              fallback = true;
            } else {
              appendEntry("is-err", `执行失败: ${err.message}`, null, outputEl);
              return;
            }
          }
          if (!fallback || destroyed || state.activeSessionId !== reqSid) return;
        }

        if (destroyed || state.activeSessionId !== reqSid) return;
        await runViaInvokeTool(command, outputEl, runBtnEl, reqSid, {
          managedPending: true,
          isDestroyed: () => destroyed,
        });
      } finally {
        endPendingCmd();
      }
    }

    function clear() {
      pollAnsiState = createAnsiStreamState();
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
      if (resizeTimer !== null) {
        clearTimeout(resizeTimer);
        resizeTimer = null;
      }
      if (resizeObserver) {
        resizeObserver.disconnect();
        resizeObserver = null;
      }
    }

    if (options.observeResize !== false && outputEl && typeof ResizeObserver === "function") {
      resizeObserver = new ResizeObserver(() => {
        if (destroyed) return;
        if (resizeTimer !== null) clearTimeout(resizeTimer);
        resizeTimer = setTimeout(() => {
          resizeTimer = null;
          if (destroyed) return;
          const grid = estimateTerminalGrid(outputEl);
          if (!grid) return;
          if (grid.cols === lastCols && grid.rows === lastRows) return;
          void resize(grid.cols, grid.rows);
        }, 120);
      });
      resizeObserver.observe(outputEl);
    }

    if (interactiveAvailable && options.cols && options.rows) {
      void resize(options.cols, options.rows);
    }

    return {
      sendCommand,
      clear,
      resize,
      syncPolling,
      destroy,
      isInteractive: () => interactiveAvailable,
    };
  }

  function syncTerminalPolling() {
    if (activeInteractiveController && typeof activeInteractiveController.syncPolling === "function") {
      activeInteractiveController.syncPolling();
    }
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
    if (terminalEventsController) {
      terminalEventsController.abort();
    }
    terminalEventsController = new AbortController();
    const { signal } = terminalEventsController;

    if (activeInteractiveController) {
      activeInteractiveController.destroy();
    }
    activeInteractiveController = mountInteractiveTerminal();

    document.addEventListener(
      "visibilitychange",
      () => {
        syncTerminalPolling();
      },
      { signal }
    );

    const form = $("companion-terminal-form");
    const input = $("companion-terminal-input");
    if (form && input) {
      form.addEventListener(
        "submit",
        async (e) => {
          e.preventDefault();
          const cmd = input.value;
          input.value = "";
          await runTerminalCommand(cmd);
        },
        { signal }
      );
      input.addEventListener(
        "keydown",
        (e) => {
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
        },
        { signal }
      );
    }

    const clearBtn = $("btn-terminal-clear");
    if (clearBtn) {
      clearBtn.addEventListener(
        "click",
        () => {
          if (activeInteractiveController) {
            activeInteractiveController.clear();
          }
        },
        { signal }
      );
    }

    document.querySelectorAll("#companion-terminal-quick [data-term-cmd]").forEach((chip) => {
      chip.addEventListener(
        "click",
        () => {
          const cmd = chip.dataset.termCmd;
          if (cmd) runTerminalCommand(cmd);
        },
        { signal }
      );
    });
  }

  Object.assign(UI, {
    renderAnsiRuns,
    mountInteractiveTerminal,
    syncTerminalPolling,
    refreshCompanionTerminal,
    appendTerminalStreamChunk,
    appendTerminalResult,
    runTerminalCommand,
    bindCompanionTerminalEvents,
    hydrateTerminalHistory,
  });
})();
