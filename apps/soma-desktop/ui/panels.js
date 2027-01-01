(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { API, PANEL_LABELS, state, el, $, shortHash, showToast, provenanceBadgeInfo, fmtPct } = UI;

  const CONTROL_TABS = new Set(["tokens", "checkpoints", "harness", "extensions", "automation", "audit", "home"]);
  const paneScrollPositions = new Map();
  let lastFocusBeforeModal = null;

  function saveActivePaneScroll() {
    const drawer = $("right-drawer");
    if (!drawer || drawer.classList.contains("is-collapsed")) return;
    const active = document.querySelector(".drawer-pane.is-active");
    if (!active || !active.id || !active.id.startsWith("pane-")) return;
    const key = active.id.slice("pane-".length);
    paneScrollPositions.set(key, active.scrollTop || 0);
  }

  function restorePaneScroll(paneView) {
    const drawer = $("right-drawer");
    if (drawer) drawer.scrollTop = 0;
    const nextPane = $(`pane-${paneView}`);
    if (!nextPane) return;
    const saved = paneScrollPositions.get(paneView) ?? 0;
    nextPane.scrollTop = saved;
    requestAnimationFrame(() => {
      if (drawer) drawer.scrollTop = 0;
      if (nextPane.classList.contains("is-active")) {
        nextPane.scrollTop = saved;
      }
    });
  }

  function captureModalTriggerFocus() {
    const ae = document.activeElement;
    if (ae && ae.nodeType === 1 && ae !== document.body && ae !== document.documentElement) {
      lastFocusBeforeModal = ae;
    } else {
      lastFocusBeforeModal = null;
    }
  }

  function restoreModalTriggerFocus() {
    const target = lastFocusBeforeModal;
    lastFocusBeforeModal = null;
    if (
      target &&
      target.isConnected &&
      typeof target.focus === "function" &&
      target.getClientRects &&
      target.getClientRects().length > 0
    ) {
      target.focus({ preventScroll: true });
    }
  }
  const PAGE_TITLES = {
    tools: "工作区与工具",
    dispatch: "算力与任务编排",
    memory: "记忆与知识",
    tokens: "运行控制台 · Token 用量",
    checkpoints: "运行控制台 · 快照与分叉",
    harness: "运行控制台 · 治理与规则",
    extensions: "运行控制台 · 扩展插件",
    automation: "运行控制台 · 自动化",
    audit: "运行控制台 · 账单审计",
    home: "运行控制台",
  };

  function ensureControlBackdrop() {
    let backdrop = $("control-drawer-backdrop");
    if (backdrop) {
      backdrop.classList.add("studio-only");
      return backdrop;
    }
    backdrop = el("div", {
      id: "control-drawer-backdrop",
      className: "control-drawer-backdrop studio-only is-hidden",
      "aria-hidden": "true",
    });
    backdrop.addEventListener("click", () => {
      setInspectorOpen(false);
    });
    const host = document.body;
    if (host) host.appendChild(backdrop);
    return backdrop;
  }

  function setBackdropVisible(visible) {
    const show = Boolean(visible && state.viewMode !== "geek_tui");
    const backdrop = show ? ensureControlBackdrop() : $("control-drawer-backdrop");
    if (!backdrop) return;
    backdrop.classList.add("studio-only");
    backdrop.classList.toggle("is-hidden", !show);
    backdrop.setAttribute("aria-hidden", String(!show));
  }

  function isControlModalOpen() {
    if (state.viewMode === "geek_tui") return false;
    const drawer = $("right-drawer");
    return Boolean(
      drawer &&
        !drawer.classList.contains("is-collapsed") &&
        drawer.classList.contains("is-modal-sheet")
    );
  }

  function isEditableElement(target) {
    if (!target || target.nodeType !== 1) return false;
    const tag = String(target.tagName || "").toUpperCase();
    if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT") return true;
    if (target.isContentEditable) return true;
    return Boolean(target.closest && target.closest("[contenteditable='true']"));
  }

  function syncRailNavActive(open, view) {
    const map = {
      "nav-chat": !open,
      "nav-tools": open && view === "tools",
      "nav-dispatch": open && view === "dispatch",
      "nav-memory": open && view === "memory",
      "nav-control": open && CONTROL_TABS.has(view),
    };
    for (const [id, active] of Object.entries(map)) {
      const node = $(id);
      if (node) {
        node.classList.toggle("is-active", active);
        node.setAttribute("aria-current", active ? "page" : "false");
      }
    }
  }

  function setDrawerView(viewName) {
    const isHome = viewName === "home";
    const view = isHome ? "home" : PANEL_LABELS[viewName] ? viewName : "tokens";
    const paneView = isHome ? "tokens" : view;
    const isControl = CONTROL_TABS.has(view);
    const group = isControl ? "control" : view;
    state.lastDrawerView = view;
    saveActivePaneScroll();
    const drawer = $("right-drawer");
    const wb = $("workbench");
    const wasPanelStage = Boolean(wb && wb.getAttribute("data-stage-view") === "panel");
    const wasModalOpen = isControlModalOpen();
    if (!isControl && !wasPanelStage && typeof UI.saveChatReadingAnchor === "function") {
      UI.saveChatReadingAnchor(state.activeSessionId, { respectSettle: true });
    }
    if (isControl && !wasModalOpen) {
      captureModalTriggerFocus();
    }
    if (drawer) {
      drawer.setAttribute("data-panel-view", paneView);
      drawer.setAttribute("data-panel-group", group);
      drawer.classList.toggle("is-modal-sheet", isControl);
    }
    if (wb) {
      wb.setAttribute("data-stage-view", isControl ? "chat" : "panel");
    }
    if (isControl && wasPanelStage && typeof UI.restoreChatReadingAnchor === "function") {
      UI.restoreChatReadingAnchor(state.activeSessionId, { waitForRaf: true, doubleRaf: true });
    }
    setBackdropVisible(
      Boolean(
        state.viewMode !== "geek_tui" &&
          drawer &&
          !drawer.classList.contains("is-collapsed") &&
          isControl
      )
    );

    document.querySelectorAll("[data-drawer-tab]").forEach((b) =>
      b.classList.toggle("is-active", b.dataset.drawerTab === paneView)
    );
    document.querySelectorAll(".drawer-pane").forEach((p) =>
      p.classList.toggle("is-active", p.id === `pane-${paneView}`)
    );
    restorePaneScroll(paneView);

    const homeLabel = $("drawer-home-label");
    const crumb = $("drawer-current-label");
    if (homeLabel) homeLabel.textContent = isControl ? "关闭控制台" : "← 返回对话";
    if (crumb) {
      crumb.textContent = PAGE_TITLES[view] || PANEL_LABELS[paneView] || "";
      crumb.classList.remove("is-hidden");
    }

    syncRailNavActive(true, view);

    if (paneView === "tools" && UI.refreshWorkspaceOverview) UI.refreshWorkspaceOverview();
    if (paneView === "dispatch" && UI.refreshEngine) UI.refreshEngine();
    if (paneView === "extensions" && UI.refreshExtensions) UI.refreshExtensions();
    if (paneView === "automation" && UI.refreshAutomationPanel) UI.refreshAutomationPanel();
    if (paneView === "tokens" && UI.refreshUsageCalls) UI.refreshUsageCalls();
    if (paneView === "checkpoints" && UI.refreshCheckpoints) UI.refreshCheckpoints();
    if (paneView === "harness" && UI.refreshHarnessPanel) UI.refreshHarnessPanel();
    if (paneView === "memory" && UI.refreshEvolvedCandidates) UI.refreshEvolvedCandidates();
  }

  function setInspectorOpen(open, tabName) {
    const drawer = $("right-drawer");
    const wb = $("workbench");
    if (!drawer) {
      if (wb) wb.setAttribute("data-stage-view", open ? "panel" : "chat");
      return;
    }
    if (open) {
      if (state.viewMode === "geek_tui") {
        if (typeof UI.switchViewModeRemote === "function") {
          Promise.resolve(UI.switchViewModeRemote("studio")).then(() => {
            if (state.viewMode === "studio") setInspectorOpen(true, tabName);
          });
        }
        return;
      }
      const target =
        tabName ||
        (state.lastDrawerView && (PANEL_LABELS[state.lastDrawerView] || CONTROL_TABS.has(state.lastDrawerView))
          ? state.lastDrawerView
          : "tokens");
      const isControl = CONTROL_TABS.has(target);
      const wasPanelStage = Boolean(wb && wb.getAttribute("data-stage-view") === "panel");
      if (!isControl && !wasPanelStage && typeof UI.saveChatReadingAnchor === "function") {
        UI.saveChatReadingAnchor(state.activeSessionId, { respectSettle: true });
      }
      if (!drawer.classList.contains("is-collapsed")) {
        saveActivePaneScroll();
      }
      if (isControl && !isControlModalOpen()) {
        captureModalTriggerFocus();
      }
      if (wb) wb.setAttribute("data-stage-view", isControl ? "chat" : "panel");
      drawer.classList.toggle("is-modal-sheet", isControl);
      drawer.classList.remove("is-collapsed");
      drawer.inert = false;
      if (!isControl && typeof UI.setCompanionFullscreen === "function") {
        UI.setCompanionFullscreen(false);
      }
      setDrawerView(target);
    } else {
      const wasModal = isControlModalOpen();
      const wasPanelStage = Boolean(wb && wb.getAttribute("data-stage-view") === "panel");
      saveActivePaneScroll();
      drawer.classList.add("is-collapsed");
      drawer.inert = true;
      setBackdropVisible(false);
      if (wb) wb.setAttribute("data-stage-view", "chat");
      syncRailNavActive(false, "chat");
      if (wasPanelStage && typeof UI.restoreChatReadingAnchor === "function") {
        UI.restoreChatReadingAnchor(state.activeSessionId, { waitForRaf: true, doubleRaf: true });
      }
      if (wasModal) {
        restoreModalTriggerFocus();
      }
    }
  }

  function toggleControlModal(tabName) {
    if (isControlModalOpen()) {
      setInspectorOpen(false);
      return;
    }
    const target =
      tabName && CONTROL_TABS.has(tabName)
        ? tabName
        : CONTROL_TABS.has(state.lastDrawerView)
          ? state.lastDrawerView
          : "tokens";
    setInspectorOpen(true, target);
  }

  window.addEventListener(
    "keydown",
    (e) => {
      const hasOpenDialog = Boolean(document.querySelector("dialog[open]"));
      if (e.key === "Escape" && !hasOpenDialog && isControlModalOpen()) {
        e.preventDefault();
        e.stopImmediatePropagation();
        setInspectorOpen(false);
        return;
      }
      if (
        (e.ctrlKey || e.metaKey) &&
        !e.altKey &&
        !e.shiftKey &&
        e.key === "," &&
        !hasOpenDialog &&
        !isEditableElement(e.target) &&
        !isEditableElement(document.activeElement)
      ) {
        e.preventDefault();
        toggleControlModal();
      }
    },
    true
  );

  Object.assign(UI, {
    setDrawerView,
    setInspectorOpen,
    toggleControlModal,
    isControlModalOpen,
  });
})();
