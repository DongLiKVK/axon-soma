(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const RECENT_WS_KEY = "soma.recentWorkspaces.v1";
  const PINNED_WS_KEY = "soma.pinnedWorkspaces.v1";
  const MAX_RECENT_WS = 10;
  const MAX_PINNED_WS = 30;
  let wsSwitchSeq = 0;

  function normalizeWsPathKey(raw) {
    let s = String(raw || "").trim();
    if (s.startsWith("\\\\?\\UNC\\")) s = `\\\\${s.slice(8)}`;
    else if (s.startsWith("\\\\?\\")) s = s.slice(4);
    s = s.replace(/\\/g, "/").replace(/\/+$/, "");
    if (/^[a-zA-Z]:(\/|$)/.test(s)) s = s.toLowerCase();
    return s;
  }

  function loadPinnedWorkspaces() {
    try {
      const raw = localStorage.getItem(PINNED_WS_KEY);
      if (!raw) return [];
      const parsed = JSON.parse(raw);
      if (!Array.isArray(parsed)) return [];
      return parsed
        .filter((x) => x && typeof x.path === "string" && x.path.trim())
        .slice(0, MAX_PINNED_WS);
    } catch {
      return [];
    }
  }

  function savePinnedWorkspaces(list) {
    try {
      localStorage.setItem(PINNED_WS_KEY, JSON.stringify(list.slice(0, MAX_PINNED_WS)));
    } catch {
      // Ignore storage errors.
    }
  }

  function addPinnedWorkspace(rootPath) {
    const clean = String(rootPath || "").trim();
    if (!clean) return;
    const key = normalizeWsPathKey(clean);
    const list = loadPinnedWorkspaces();
    if (list.some((x) => normalizeWsPathKey(x.path) === key)) return;
    list.push({
      path: clean,
      name: UI.workspaceBasename(clean),
      added_at_ms: Date.now(),
    });
    savePinnedWorkspaces(list);
  }

  function removePinnedWorkspace(rootPath) {
    const key = normalizeWsPathKey(rootPath);
    savePinnedWorkspaces(loadPinnedWorkspaces().filter((x) => normalizeWsPathKey(x.path) !== key));
    if (typeof UI.renderSessions === "function") UI.renderSessions();
  }

  async function createQuickSessionInWorkspace(targetWorkspacePath) {
    const API = UI.API;
    const state = UI.state;
    const $ = UI.$;
    const showToast = UI.showToast;
    const target = String(targetWorkspacePath || "").trim();
    if (target && normalizeWsPathKey(target) !== normalizeWsPathKey(state.workspaceRoot || "")) {
      const mySeq = ++wsSwitchSeq;
      try {
        const switched = await API.setWorkspace(target);
        if (mySeq !== wsSwitchSeq) return;
        onWorkspaceChanged(switched.workspace_root, { skipSessionRefresh: true });
      } catch (err) {
        if (mySeq !== wsSwitchSeq) return;
        showToast(`切换工作区失败: ${err.message}`, true);
        return;
      }
    }
    const sid = `chat-${String(Date.now()).slice(-6)}`;
    try {
      await API.createSession({
        session_id: sid,
        model_id: "axon-default",
        provider_id: "axon-local",
        timestamp_ms: Date.now(),
      });
      await UI.selectSession(sid, true);
      if (state.expandedWorkspaceSessionGroups && state.workspaceRoot) {
        state.expandedWorkspaceSessionGroups.add(normalizeWsPathKey(state.workspaceRoot));
      }
      if (state.collapsedWorkspaceGroups && state.workspaceRoot) {
        state.collapsedWorkspaceGroups.delete(normalizeWsPathKey(state.workspaceRoot));
      }
      const input = state.viewMode === "geek_tui" ? $("geek-input") : $("studio-input");
      if (input) input.focus();
    } catch (err) {
      showToast(`新建对话失败: ${err.message}`, true);
    }
  }

  function loadRecentWorkspaces() {
    try {
      const raw = localStorage.getItem(RECENT_WS_KEY);
      if (!raw) return [];
      const parsed = JSON.parse(raw);
      if (!Array.isArray(parsed)) return [];
      return parsed
        .filter((x) => x && typeof x.path === "string" && x.path.trim())
        .slice(0, MAX_RECENT_WS);
    } catch {
      return [];
    }
  }

  function saveRecentWorkspaces(list) {
    try {
      localStorage.setItem(RECENT_WS_KEY, JSON.stringify(list.slice(0, MAX_RECENT_WS)));
    } catch {
      // Ignore storage errors.
    }
  }

  function recordRecentWorkspace(rootPath) {
    const clean = String(rootPath || "").trim();
    if (!clean) return;
    const key = normalizeWsPathKey(clean);
    const list = loadRecentWorkspaces().filter((x) => normalizeWsPathKey(x.path) !== key);
    list.unshift({
      path: clean,
      name: UI.workspaceBasename(clean),
      last_used_ms: Date.now(),
    });
    saveRecentWorkspaces(list);
    addPinnedWorkspace(clean);
  }

  function removeRecentWorkspace(rootPath) {
    const key = normalizeWsPathKey(rootPath);
    saveRecentWorkspaces(loadRecentWorkspaces().filter((x) => normalizeWsPathKey(x.path) !== key));
    renderRecentWorkspaces();
  }

  async function switchWorkspaceToPath(targetPath, closeQuickPopover) {
    const API = UI.API;
    const $ = UI.$;
    const showToast = UI.showToast;
    const clean = String(targetPath || "").trim();
    if (!clean) return;
    const mySeq = ++wsSwitchSeq;
    try {
      const res = await API.setWorkspace(clean);
      if (mySeq !== wsSwitchSeq) return;
      onWorkspaceChanged(res.workspace_root);
      if (closeQuickPopover) {
        const pop = $("workspace-quick-popover");
        if (pop && typeof pop.hidePopover === "function" && pop.matches(":popover-open")) {
          pop.hidePopover();
        }
      }
      showToast(`已切换工作区：${UI.workspaceBasename(res.workspace_root)}`);
    } catch (err) {
      if (mySeq !== wsSwitchSeq) return;
      showToast(`切换工作区失败: ${err.message}`, true);
    }
  }

  function renderRecentWorkspacesInto(containerId, closeQuickPopover) {
    const $ = UI.$;
    const state = UI.state;
    const box = $(containerId);
    if (!box) return;
    const items = loadRecentWorkspaces();
    const activeKey = normalizeWsPathKey(state.workspaceRoot || "");
    box.replaceChildren();
    if (!items.length) {
      if (containerId === "ws-recent-list") {
        box.appendChild(UI.el("div", { className: "empty-hint", text: "切换过的目录会出现在这里，支持一键直达。" }));
      }
      return;
    }
    for (const item of items) {
      const isCurrent = activeKey && normalizeWsPathKey(item.path) === activeKey;
      const pickBtn = UI.el("button", {
        type: "button",
        className: `ws-recent-chip${isCurrent ? " is-active" : ""}`,
        title: item.path,
        text: item.name || UI.workspaceBasename(item.path),
      });
      pickBtn.addEventListener("click", () => switchWorkspaceToPath(item.path, closeQuickPopover));

      const delBtn = UI.el("button", {
        type: "button",
        className: "ws-recent-del",
        title: "从最近列表移除",
        "aria-label": `移除 ${item.name || item.path}`,
        text: "×",
      });
      delBtn.addEventListener("click", (e) => {
        e.stopPropagation();
        removeRecentWorkspace(item.path);
      });
      box.appendChild(UI.el("span", { className: "ws-recent-pill" }, [pickBtn, delBtn]));
    }
  }

  function renderRecentWorkspaces() {
    renderRecentWorkspacesInto("quick-ws-recent-list", true);
    renderRecentWorkspacesInto("ws-recent-list", false);
  }

  function cleanWsDisplayPath(raw) {
    let s = String(raw || "").trim();
    if (/^[\\/]{2}\?[\\/]UNC[\\/]/i.test(s)) s = `\\\\${s.slice(8)}`;
    else if (/^[\\/]{2}\?[\\/]/.test(s)) s = s.slice(4);
    return s;
  }

  function applyWorkspaceUiSync(rootPath) {
    const $ = UI.$;
    const state = UI.state;
    const displayPath = cleanWsDisplayPath(rootPath);
    state.workspaceRoot = rootPath || "";
    const base = UI.workspaceBasename(displayPath || rootPath);
    if ($("ws-root-input") && displayPath) $("ws-root-input").value = displayPath;
    const wsLabel = $("composer-workspace-label");
    if (wsLabel) wsLabel.textContent = base;
    const emptyWsLabel = $("empty-workspace-path");
    if (emptyWsLabel) {
      emptyWsLabel.textContent = base;
      if (displayPath) emptyWsLabel.title = displayPath;
    }
    const quickCur = $("quick-ws-current-path");
    if (quickCur) quickCur.textContent = displayPath || "—";
    const quickInput = $("quick-ws-root-input");
    if (quickInput && displayPath) quickInput.value = displayPath;
    const ovName = $("ws-overview-name");
    if (ovName) ovName.textContent = base || "当前工作区";
    const ovPath = $("ws-overview-path");
    if (ovPath) ovPath.textContent = displayPath || "—";
  }

  function onWorkspaceChanged(rootPath, opts) {
    const $ = UI.$;
    applyWorkspaceUiSync(rootPath);
    if (rootPath) recordRecentWorkspace(rootPath);
    renderRecentWorkspaces();
    if (!(opts && opts.skipSessionRefresh) && typeof UI.renderSessions === "function") {
      UI.renderSessions();
    }
    if (typeof UI.refreshLspStatus === "function") UI.refreshLspStatus();
    if (typeof UI.refreshCompanionTerminal === "function") UI.refreshCompanionTerminal();
    if (typeof UI.resetCompanionFileTree === "function") UI.resetCompanionFileTree();
    if (
      typeof UI.isCompanionOpen === "function" &&
      UI.isCompanionOpen() &&
      $("companion-sidebar") &&
      $("companion-sidebar").getAttribute("data-companion-tab") === "files" &&
      typeof UI.refreshCompanionFiles === "function"
    ) {
      UI.refreshCompanionFiles();
    }
    if (typeof UI.refreshWorkspaceOverview === "function") {
      UI.refreshWorkspaceOverview();
    }
    if (
      $("pane-harness") &&
      $("pane-harness").classList.contains("is-active") &&
      typeof UI.refreshHarnessPanel === "function"
    ) {
      UI.refreshHarnessPanel();
    }
  }

  Object.assign(UI, {
    normalizeWsPathKey,
    loadPinnedWorkspaces,
    savePinnedWorkspaces,
    addPinnedWorkspace,
    removePinnedWorkspace,
    createQuickSessionInWorkspace,
    loadRecentWorkspaces,
    saveRecentWorkspaces,
    recordRecentWorkspace,
    removeRecentWorkspace,
    switchWorkspaceToPath,
    renderRecentWorkspacesInto,
    renderRecentWorkspaces,
    applyWorkspaceUiSync,
    onWorkspaceChanged,
  });
})();
