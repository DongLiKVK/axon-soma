(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { API, PANEL_LABELS, state, el, $, shortHash, showToast, provenanceBadgeInfo, fmtPct } = UI;

  const CONTROL_TABS = new Set(["tokens", "checkpoints", "harness", "extensions", "audit"]);
  const PAGE_TITLES = {
    tools: "工作区与工具",
    dispatch: "算力与任务编排",
    memory: "记忆与知识",
    tokens: "运行控制台 · Token 用量",
    checkpoints: "运行控制台 · 快照与分叉",
    harness: "运行控制台 · 治理与规则",
    extensions: "运行控制台 · 扩展插件",
    audit: "运行控制台 · 账单审计",
    home: "运行控制台",
  };

  function syncRailNavActive(open, view) {
    const map = {
      "nav-chat": !open,
      "nav-tools": open && view === "tools",
      "nav-dispatch": open && view === "dispatch",
      "nav-memory": open && view === "memory",
      "nav-control": open && (CONTROL_TABS.has(view) || view === "home"),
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
    const view = PANEL_LABELS[viewName] ? viewName : "tokens";
    const group = CONTROL_TABS.has(view) ? "control" : view;
    state.lastDrawerView = view;
    const drawer = $("right-drawer");
    if (drawer) {
      drawer.setAttribute("data-panel-view", view);
      drawer.setAttribute("data-panel-group", group);
    }

    document.querySelectorAll("[data-drawer-tab]").forEach((b) =>
      b.classList.toggle("is-active", b.dataset.drawerTab === view)
    );
    document.querySelectorAll(".drawer-pane").forEach((p) =>
      p.classList.toggle("is-active", p.id === `pane-${view}`)
    );

    const homeLabel = $("drawer-home-label");
    const crumb = $("drawer-current-label");
    if (homeLabel) homeLabel.textContent = "← 返回对话";
    if (crumb) {
      crumb.textContent = PAGE_TITLES[view] || PANEL_LABELS[view] || "";
      crumb.classList.remove("is-hidden");
    }

    syncRailNavActive(true, view);

    if (view === "tools" && UI.refreshWorkspaceOverview) UI.refreshWorkspaceOverview();
    if (view === "dispatch" && UI.refreshEngine) UI.refreshEngine();
    if (view === "extensions" && UI.refreshExtensions) UI.refreshExtensions();
    if (view === "tokens" && UI.refreshUsageCalls) UI.refreshUsageCalls();
    if (view === "checkpoints" && UI.refreshCheckpoints) UI.refreshCheckpoints();
    if (view === "harness" && UI.refreshHarnessPanel) UI.refreshHarnessPanel();
    if (view === "memory" && UI.refreshEvolvedCandidates) UI.refreshEvolvedCandidates();
  }

  function setInspectorOpen(open, tabName) {
    const drawer = $("right-drawer");
    const wb = $("workbench");
    if (wb) wb.setAttribute("data-stage-view", open ? "panel" : "chat");
    if (!drawer) return;
    drawer.classList.toggle("is-collapsed", !open);
    drawer.inert = !open;
    if (open) {
      if (typeof UI.setCompanionFullscreen === "function") {
        UI.setCompanionFullscreen(false);
      }
      const target = tabName || (PANEL_LABELS[state.lastDrawerView] ? state.lastDrawerView : "tokens");
      setDrawerView(target);
    } else {
      syncRailNavActive(false, "chat");
    }
  }


  Object.assign(UI, {
    setDrawerView,
    setInspectorOpen,
  });
})();
