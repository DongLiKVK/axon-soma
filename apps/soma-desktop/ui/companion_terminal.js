(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { API, state, el, $, showToast } = UI;

  const HISTORY_KEY = "soma.terminalHistory.v1";
  const MAX_HISTORY = 40;
  const MAX_ENTRIES = 200;

  let history = [];
  let historyIdx = -1;
  let draftStash = "";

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

  function appendEntry(cls, text, actionBtn) {
    const output = $("companion-terminal-output");
    if (!output) return null;
    clearPlaceholder(output);
    let effectiveAction = actionBtn;
    if (!effectiveAction && cls !== "is-cmd") {
      const url = findLoopbackUrl(text);
      if (url) {
        effectiveAction = el("button", {
          type: "button",
          className: "btn btn-secondary btn-xs",
          text: "预览 ↗",
          title: `在右侧浏览器预览 ${url}`,
        });
        effectiveAction.addEventListener("click", () => {
          if (typeof UI.openUrlInCompanion === "function") {
            UI.openUrlInCompanion(url);
          }
        });
      }
    }
    const children = [el("span", { text: String(text || "") })];
    if (effectiveAction) children.push(effectiveAction);
    const node = el("div", { className: `terminal-entry${cls ? ` ${cls}` : ""}` }, children);
    output.appendChild(node);
    trimOutputCap(output);
    output.scrollTop = output.scrollHeight;
    return node;
  }

  function appendTerminalStreamChunk(chunk) {
    if (!chunk) return;
    const output = $("companion-terminal-output");
    if (!output) return;
    clearPlaceholder(output);
    const last = output.lastElementChild;
    if (last && last.dataset && last.dataset.streaming === "true") {
      last.textContent += String(chunk);
      output.scrollTop = output.scrollHeight;
      return;
    }
    const node = el("div", { className: "terminal-entry", text: String(chunk) });
    node.dataset.streaming = "true";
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

  function refreshCompanionTerminal() {
    const cwd = $("companion-terminal-cwd");
    if (cwd) {
      const base =
        typeof UI.workspaceBasename === "function"
          ? UI.workspaceBasename(state.workspaceRoot)
          : state.workspaceRoot || "workspace";
      cwd.textContent = base;
      cwd.title = state.workspaceRoot || "";
    }
  }

  async function runTerminalCommand(rawCmd) {
    const command = String(rawCmd || "").trim();
    if (!command) return;
    if (!state.activeSessionId) {
      showToast("当前无活跃会话，无法执行命令", true);
      return;
    }
    pushHistory(command);
    appendEntry("is-cmd", `$ ${command}`);
    refreshCompanionTerminal();

    const runBtn = $("btn-terminal-run");
    if (runBtn) runBtn.disabled = true;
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
        appendEntry("is-warn", "需审批确认后才会执行该命令", locateBtn);
        showToast("命令需确认审批，请在对话流中处理");
        return;
      }

      const payload = res && (res.output || res.result || res.stdout || res.content);
      if (payload && typeof payload === "object") {
        const stdout = payload.stdout ? String(payload.stdout) : "";
        const stderr = payload.stderr ? String(payload.stderr) : "";
        const combined = [stdout, stderr].filter(Boolean).join("\n") || JSON.stringify(payload, null, 2);
        appendEntry(payload.exit_code && payload.exit_code !== 0 ? "is-err" : "", combined);
      } else if (payload !== undefined && payload !== null && String(payload).trim()) {
        appendEntry("", String(payload));
      } else {
        appendEntry("", "（命令已执行，无文本输出）");
      }
    } catch (err) {
      appendEntry("is-err", `执行失败: ${err.message}`);
    } finally {
      if (runBtn) runBtn.disabled = false;
    }
  }

  function bindCompanionTerminalEvents() {
    loadHistory();
    refreshCompanionTerminal();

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
        const output = $("companion-terminal-output");
        if (output) {
          output.replaceChildren(
            el("div", {
              className: "empty-hint",
              text: "已清空。输入工作区命令并按 Enter 执行。",
            })
          );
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
    refreshCompanionTerminal,
    appendTerminalStreamChunk,
    appendTerminalResult,
    runTerminalCommand,
    bindCompanionTerminalEvents,
  });
})();
