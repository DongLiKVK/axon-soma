(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const API = window.SomaAPI;
  const CLIENT_ID = "soma-desktop-ui";
  const MAX_DOM_CARDS = 80;
  const MAX_RUNTIME_ERRORS = 20;
  const ERROR_TOAST_MIN_INTERVAL_MS = 4000;
  const ALLOWED_THEME_TOKENS = [
    "--accent",
    "--accent-soft",
    "--accent-ink",
    "--bg-canvas",
    "--bg-rail",
    "--bg-surface",
    "--bg-user-bubble",
  ];
  const ALLOWED_IMAGE_TYPES = new Set(["image/png", "image/jpeg", "image/webp"]);
  const PANEL_LABELS = {
    tools: "工作区",
    tokens: "用量",
    checkpoints: "快照",
    harness: "治理",
    extensions: "扩展",
    automation: "自动化",
    dispatch: "算力",
    memory: "记忆",
    audit: "审计",
  };

  const WINDOW_ID =
    window.crypto && typeof window.crypto.randomUUID === "function"
      ? window.crypto.randomUUID()
      : `win-${Date.now()}-${Math.random().toString(16).slice(2, 10)}`;
  let windowClosedSent = false;
  let heartbeatFailCount = 0;
  let pendingUiPrefsPatch = null;
  let uiPrefsSyncTimer = null;

  const state = {
    meta: null,
    gateway: null,
    sessions: [],
    sessionMeta: new Map(),
    activeSessionId: null,
    selectionSeq: 0,
    activeSessionAbort: null,
    activeDetail: null,
    lastRenderedSeq: 0,
    sseWasDisconnected: false,
    runtimeErrors: [],
    lastErrorToastAt: 0,
    viewMode: "studio",
    sessionFilter: "",
    composerTab: "turn",
    sse: null,
    lastAuditJson: "",
    feedItems: [],
    oldestSeq: null,
    hasMore: false,
    totalRecords: 0,
    turnRunning: false,
    streamingCard: null,
    reasoningCard: null,
    toolOutputCard: null,
    activeTurnTimeline: null,
    annotations: [],
    reviewDiffMode: "split",
    reviewDiffData: null,
    reviewSelectedFile: null,
    reviewInlineEditor: null,
    pendingApprovals: new Map(),
    approvalCards: new Map(),
    planReviewCards: new Map(),
    subagentFeedCards: new Map(),
    collapsedWorkspaceGroups: new Set(),
    expandedWorkspaceSessionGroups: new Set(),
    sidebarSessionFilterMode: "active",
    sidebarWorkspaceSort: "recent",
    lastNonPlanPermissionMode: "safe_auto",
    lspStatus: null,
    modelTier: "executor",
    evolvedCandidates: [],
    hasConversation: false,
    activeThemeTokens: {},
    activeRoutingHints: [],
    stagedAttachments: [],
    pendingRewindCheckpointId: null,
    pendingFirstMessage: null,
    allowDryRunWithoutGateway: false,
    gatewayBannerDismissed: false,
    gatewayReachable: null,
    allowUnauthenticatedGateway: false,
    gatewayAuthError: false,
    lastTurnFailure: null,
    toolLoadingMode: "progressive",
    workspaceRoot: "",
    engineAvailable: false,
    healthySlots: null,
    latestRaceReport: null,
    raceApplyPreviewed: false,
    sandboxProbe: null,
    sandboxFailClosed: true,
    usageCallsCache: [],
    usageBreakdownCache: null,
    usageProvenanceFilter: "all",
    streamAutoScroll: true,
    streamHasUnread: false,
    sessionDrafts: new Map(),
    promptHistory: [],
    inMemoryProfileKeys: new Map(),
    desktopNotifyEnabled: true,
    lastDrawerView: "home",
    engineTimer: null,
    toastTimer: null,
  };

  function isStreamNearBottom(threshold = 72) {
    const stream = $("event-stream");
    if (!stream) return true;
    const distance = stream.scrollHeight - stream.scrollTop - stream.clientHeight;
    return distance <= threshold;
  }

  function updateScrollBottomButton() {
    const btn = $("btn-scroll-bottom");
    const label = $("scroll-bottom-label");
    if (!btn) return;
    const shouldShow = state.viewMode === "studio" && state.hasConversation && !isStreamNearBottom(96);
    btn.classList.toggle("is-hidden", !shouldShow);
    btn.classList.toggle("is-has-new", Boolean(state.streamHasUnread));
    if (label) {
      label.textContent = state.streamHasUnread ? "有新输出 · 回到底部" : "回到底部";
    }
  }

  function scrollStreamToBottom(force = false, smooth = false) {
    const stream = $("event-stream");
    if (!stream) return;
    if (force) {
      state.streamAutoScroll = true;
      state.streamHasUnread = false;
      if (smooth && typeof stream.scrollTo === "function") {
        stream.scrollTo({ top: stream.scrollHeight, behavior: "smooth" });
      } else {
        stream.scrollTop = stream.scrollHeight;
      }
      updateScrollBottomButton();
      return;
    }
    if (state.streamAutoScroll) {
      stream.scrollTop = stream.scrollHeight;
      state.streamHasUnread = false;
      updateScrollBottomButton();
    } else {
      state.streamHasUnread = true;
      updateScrollBottomButton();
    }
  }

  function getSessionMeta(sessionId) {
    if (!sessionId) {
      return {
        running: false,
        pendingApprovals: 0,
        permissionMode: "safe_auto",
        cacheHitRatePct: null,
      };
    }
    let entry = state.sessionMeta.get(sessionId);
    if (!entry) {
      entry = {
        running: false,
        pendingApprovals: 0,
        permissionMode: "safe_auto",
        cacheHitRatePct: null,
      };
      state.sessionMeta.set(sessionId, entry);
    }
    return entry;
  }

  function resetWindowClosedFlag() {
    windowClosedSent = false;
  }

  function sendWindowHeartbeat() {
    fetch("/desktop/heartbeat", {
      method: "POST",
      credentials: "same-origin",
      headers: {
        "Content-Type": "application/json",
        "X-Soma-Client": "desktop-ui",
      },
      body: JSON.stringify({ window_id: WINDOW_ID }),
      keepalive: true,
    })
      .then((res) => {
        if (res && res.ok) {
          heartbeatFailCount = 0;
          state.desktopDisconnected = false;
        }
      })
      .catch(() => {
        heartbeatFailCount += 1;
        if (heartbeatFailCount >= 2 && !state.desktopDisconnected) {
          state.desktopDisconnected = true;
          showToast("本地 Synoe 桌面服务已断开，请关闭窗口后重新启动应用", true);
        }
      });
  }

  function notifyWindowClosed(ev) {
    if (ev && ev.persisted) return;
    if (windowClosedSent) return;
    windowClosedSent = true;
    const payload = JSON.stringify({ window_id: WINDOW_ID });
    if (navigator.sendBeacon) {
      const blob = new Blob([payload], { type: "application/json" });
      if (navigator.sendBeacon("/desktop/window-closed", blob)) return;
    }
    fetch("/desktop/window-closed", {
      method: "POST",
      credentials: "same-origin",
      headers: {
        "Content-Type": "application/json",
        "X-Soma-Client": "desktop-ui",
      },
      body: payload,
      keepalive: true,
    }).catch(() => {});
  }

  function el(tag, attrs, children) {
    const node = document.createElement(tag);
    if (attrs) {
      for (const [k, v] of Object.entries(attrs)) {
        if (v === null || v === undefined) continue;
        if (k === "className") node.className = v;
        else if (k === "text") node.textContent = String(v);
        else if (k.startsWith("data-") || k.startsWith("aria-") || k === "role") {
          node.setAttribute(k, String(v));
        } else {
          node[k] = v;
        }
      }
    }
    if (children) {
      for (const child of children) {
        if (child === null || child === undefined) continue;
        node.appendChild(typeof child === "string" ? document.createTextNode(child) : child);
      }
    }
    return node;
  }

  function $(id) {
    return document.getElementById(id);
  }

  function nowTime() {
    const d = new Date();
    return d.toTimeString().slice(0, 8);
  }

  function shortHash(h) {
    if (!h) return "none";
    return h.length > 14 ? `${h.slice(0, 12)}…` : h;
  }

  function showToast(msg, isError) {
    const bar = $("toast-bar");
    if (bar) {
      bar.textContent = msg;
      bar.style.color = isError ? "var(--err)" : "var(--ink)";
    }
    const studioToast = $("studio-toast");
    if (studioToast) {
      studioToast.textContent = msg;
      studioToast.classList.remove("is-hidden");
      studioToast.classList.add("is-shown");
      studioToast.style.background = isError ? "var(--err)" : "var(--ink)";
      studioToast.style.color = isError ? "#ffffff" : "var(--bg-canvas)";
    }
    clearTimeout(state.toastTimer);
    state.toastTimer = setTimeout(() => {
      if (bar && bar.textContent === msg) bar.textContent = "";
      if (studioToast && studioToast.textContent === msg) {
        studioToast.classList.remove("is-shown");
      }
    }, 3200);
  }

  function recordRuntimeError(source, err, opts) {
    let message = "未知错误";
    let stack = null;
    if (err instanceof Error) {
      message = err.message || err.name || "Error";
      if (typeof err.stack === "string" && err.stack) {
        stack = err.stack.split("\n").slice(0, 3).join("\n");
      }
    } else if (typeof err === "string" && err.trim()) {
      message = err.trim();
    } else if (err && typeof err === "object") {
      if (typeof err.message === "string" && err.message.trim()) {
        message = err.message.trim();
      } else {
        try {
          message = JSON.stringify(err);
        } catch {
          message = String(err);
        }
      }
    } else if (err !== null && err !== undefined) {
      message = String(err);
    }

    const entry = {
      time: new Date().toISOString(),
      source: String(source || "runtime"),
      message,
      sessionId: state.activeSessionId || null,
      stack,
    };
    state.runtimeErrors.push(entry);
    while (state.runtimeErrors.length > MAX_RUNTIME_ERRORS) {
      state.runtimeErrors.shift();
    }
    if (typeof console !== "undefined" && typeof console.error === "function") {
      console.error("[SomaUI]", entry.source, entry.message);
    }
    if (opts && opts.toast) {
      const now = Date.now();
      if (now - (state.lastErrorToastAt || 0) >= ERROR_TOAST_MIN_INTERVAL_MS) {
        state.lastErrorToastAt = now;
        const text = opts.toastPrefix ? `${opts.toastPrefix}: ${message}` : message;
        showToast(text, true);
      }
    }
    return entry;
  }

  function getRuntimeErrors() {
    return state.runtimeErrors.slice();
  }

  function syncWelcomeVisibility(animate) {
    const hero = $("welcome-hero");
    const stream = $("event-stream");
    const prevEmpty = document.documentElement.getAttribute("data-empty");
    const nextEmpty = String(!state.hasConversation);
    const apply = () => {
      document.documentElement.setAttribute("data-empty", nextEmpty);
      if (!hero || !stream) return;
      const showHero = state.viewMode === "studio" && !state.hasConversation;
      hero.classList.toggle("is-hidden", !showHero);
      stream.classList.toggle("is-hidden", showHero);
    };
    const prefersReduced =
      window.matchMedia && window.matchMedia("(prefers-reduced-motion: reduce)").matches;
    if (
      animate &&
      prevEmpty !== null &&
      prevEmpty !== nextEmpty &&
      state.viewMode === "studio" &&
      document.startViewTransition &&
      !prefersReduced
    ) {
      document.startViewTransition(apply);
    } else {
      apply();
    }
  }

  function updateDomCap() {
    const cap = $("status-dom-cap");
    if (!cap) return;
    const stream = $("event-stream");
    const count = stream ? stream.children.length : 0;
    cap.textContent = `DOM: ${count}/${MAX_DOM_CARDS} · O(1)`;
  }

  function scheduleUiPrefsSync(patch) {
    if (!patch || typeof patch !== "object") return;
    if (!pendingUiPrefsPatch) pendingUiPrefsPatch = {};
    if (Object.prototype.hasOwnProperty.call(patch, "color_scheme")) {
      const cs = patch.color_scheme;
      if (cs === "light" || cs === "dark" || cs === null) {
        pendingUiPrefsPatch.color_scheme = cs;
      }
    }
    if (Array.isArray(patch.terminal_history)) {
      pendingUiPrefsPatch.terminal_history = patch.terminal_history
        .filter((x) => typeof x === "string" && x.trim())
        .slice(-40);
    }
    if (
      patch.extension_settings &&
      typeof patch.extension_settings === "object" &&
      !Array.isArray(patch.extension_settings)
    ) {
      if (!pendingUiPrefsPatch.extension_settings) pendingUiPrefsPatch.extension_settings = {};
      for (const [extId, extSettings] of Object.entries(patch.extension_settings)) {
        if (!extId || !extSettings || typeof extSettings !== "object" || Array.isArray(extSettings)) {
          continue;
        }
        pendingUiPrefsPatch.extension_settings[extId] = {
          ...(pendingUiPrefsPatch.extension_settings[extId] || {}),
          ...extSettings,
        };
      }
    }
    if (Object.keys(pendingUiPrefsPatch).length === 0) return;
    if (uiPrefsSyncTimer !== null) clearTimeout(uiPrefsSyncTimer);
    uiPrefsSyncTimer = setTimeout(() => {
      uiPrefsSyncTimer = null;
      const merged = pendingUiPrefsPatch;
      pendingUiPrefsPatch = null;
      if (merged && API && typeof API.saveUiPrefs === "function") {
        Promise.resolve(API.saveUiPrefs(merged)).catch(() => {});
      }
    }, 250);
  }

  function hydrateUiPrefs(prefs) {
    if (!prefs || typeof prefs !== "object") return;
    const osDark = window.matchMedia ? window.matchMedia("(prefers-color-scheme: dark)").matches : true;
    if (prefs.color_scheme === "light" || prefs.color_scheme === "dark") {
      try { localStorage.setItem("color-scheme", prefs.color_scheme); } catch {}
      const meta = document.querySelector('meta[name="color-scheme"]');
      if (meta) meta.content = prefs.color_scheme;
      syncThemeControls(prefs.color_scheme, osDark);
    }
    if (Array.isArray(prefs.terminal_history) && typeof UI.hydrateTerminalHistory === "function") {
      UI.hydrateTerminalHistory(prefs.terminal_history);
    }
    if (
      prefs.extension_settings &&
      typeof prefs.extension_settings === "object" &&
      !Array.isArray(prefs.extension_settings) &&
      typeof UI.hydrateExtensionSettings === "function"
    ) {
      UI.hydrateExtensionSettings(prefs.extension_settings);
    }
  }

  function setThemeOverride(choice) {
    const meta = document.querySelector('meta[name="color-scheme"]');
    if (!meta) return;
    const osDark = window.matchMedia && window.matchMedia("(prefers-color-scheme: dark)").matches;
    if (choice === "system") {
      try { localStorage.removeItem("color-scheme"); } catch {}
      meta.content = "light dark";
    } else if (choice === "light" || choice === "dark") {
      try { localStorage.setItem("color-scheme", choice); } catch {}
      meta.content = choice;
    }
    syncThemeControls(choice, osDark);
    if (choice === "system" || choice === "light" || choice === "dark") {
      scheduleUiPrefsSync({ color_scheme: choice === "system" ? null : choice });
    }
  }

  function currentThemeChoice() {
    let saved = null;
    try { saved = localStorage.getItem("color-scheme"); } catch {}
    return saved === "light" || saved === "dark" ? saved : "system";
  }

  function effectiveIsDark() {
    const choice = currentThemeChoice();
    if (choice === "dark") return true;
    if (choice === "light") return false;
    return window.matchMedia ? window.matchMedia("(prefers-color-scheme: dark)").matches : true;
  }

  function toggleThemeComfort() {
    const osDark = window.matchMedia ? window.matchMedia("(prefers-color-scheme: dark)").matches : true;
    const target = effectiveIsDark() ? "light" : "dark";
    const meta = document.querySelector('meta[name="color-scheme"]');
    const effectiveChoice = (target === "dark") === osDark ? "system" : target;
    if (effectiveChoice === "system") {
      try { localStorage.removeItem("color-scheme"); } catch {}
      if (meta) meta.content = "light dark";
    } else {
      try { localStorage.setItem("color-scheme", effectiveChoice); } catch {}
      if (meta) meta.content = effectiveChoice;
    }
    syncThemeControls(effectiveChoice, osDark);
    scheduleUiPrefsSync({ color_scheme: effectiveChoice === "system" ? null : effectiveChoice });
  }

  let lastNativeThemeSent = null;

  function syncNativeWindowTheme() {
    const nativeWin = window.__SOMA_NATIVE_WINDOW__;
    if (
      !nativeWin ||
      !nativeWin.customTitlebar ||
      !window.ipc ||
      typeof window.ipc.postMessage !== "function"
    ) {
      return;
    }
    const theme = state.viewMode === "geek_tui" ? "dark" : effectiveIsDark() ? "dark" : "light";
    if (theme === lastNativeThemeSent) return;
    lastNativeThemeSent = theme;
    try {
      window.ipc.postMessage(JSON.stringify({ type: "window_theme", theme }));
    } catch {}
  }

  function syncThemeControls(choice, osDark) {
    const active = choice || currentThemeChoice();
    document.querySelectorAll("[data-theme-choice]").forEach((btn) => {
      btn.classList.toggle("is-active", btn.dataset.themeChoice === active);
    });
    const dark = active === "dark" || (active === "system" && osDark);
    document.documentElement.setAttribute("data-effective-theme", dark ? "dark" : "light");
    const glyph = $("theme-glyph");
    if (glyph) glyph.textContent = dark ? "☾" : "☀";
    const label = $("theme-label");
    if (label) label.textContent = dark ? "深色" : "浅色";
    syncNativeWindowTheme();
  }

  function closeSettingsPopover() {
    const pop = $("settings-popover");
    if (pop && typeof pop.hidePopover === "function" && pop.matches(":popover-open")) {
      pop.hidePopover();
    }
  }

  function setSidebarCollapsed(collapsed) {
    const rail = $("left-rail");
    const toggleBtn = $("btn-toggle-sidebar");
    const expandBtn = $("btn-expand-sidebar");
    if (!rail) return;
    rail.classList.toggle("is-collapsed", collapsed);
    rail.inert = collapsed;
    if (toggleBtn) toggleBtn.setAttribute("aria-expanded", String(!collapsed));
    if (expandBtn) {
      expandBtn.classList.toggle("is-hidden", !collapsed);
      expandBtn.setAttribute("aria-expanded", String(!collapsed));
    }
  }

  function toggleSidebar() {
    const rail = $("left-rail");
    if (!rail) return;
    setSidebarCollapsed(!rail.classList.contains("is-collapsed"));
  }

  function workspaceBasename(fullPath) {
    if (!fullPath) return "工作区";
    const parts = String(fullPath).replace(/[\\/]+$/, "").split(/[\\/]/);
    const last = parts[parts.length - 1];
    return last || "工作区";
  }

  function applyExtensionThemeTokens() {
    const rootStyle = document.documentElement.style;
    const tokens =
      state.viewMode === "studio" && state.activeThemeTokens && typeof state.activeThemeTokens === "object"
        ? state.activeThemeTokens
        : {};
    for (const key of ALLOWED_THEME_TOKENS) {
      if (Object.prototype.hasOwnProperty.call(tokens, key) && typeof tokens[key] === "string" && tokens[key].trim()) {
        rootStyle.setProperty(key, tokens[key].trim());
      } else {
        rootStyle.removeProperty(key);
      }
    }
  }

  function applyViewMode(mode, silent) {
    const normalized = mode === "geek_tui" ? "geek_tui" : "studio";
    const doUpdate = () => {
      state.viewMode = normalized;
      document.documentElement.setAttribute("data-mode", normalized);
      const btnStudio = $("btn-mode-studio");
      if (btnStudio) btnStudio.classList.toggle("is-active", normalized === "studio");
      const btnGeek = $("btn-mode-geek");
      if (btnGeek) btnGeek.classList.toggle("is-active", normalized === "geek_tui");
      const ribbonMode = $("ribbon-view-mode");
      if (ribbonMode) ribbonMode.textContent = normalized;
      const statusBadge = $("status-mode-badge");
      if (statusBadge) statusBadge.textContent = `[${normalized.toUpperCase()}]`;
      applyExtensionThemeTokens();
      syncNativeWindowTheme();
      if (normalized === "geek_tui") {
        closeSettingsPopover();
        if (typeof UI.setInspectorOpen === "function") UI.setInspectorOpen(false);
        if (typeof UI.setCompanionOpen === "function") UI.setCompanionOpen(false);
      }
      if (typeof UI.syncTerminalPolling === "function") UI.syncTerminalPolling();
      syncWelcomeVisibility();
    };
    const routeFocus = () => {
      if (silent) return;
      const target = normalized === "geek_tui" ? $("geek-input") : $("studio-input");
      if (target) target.focus();
    };
    if (!silent && document.startViewTransition) {
      const tx = document.startViewTransition(doUpdate);
      tx.finished.finally(routeFocus);
    } else {
      doUpdate();
      routeFocus();
    }
  }

  function provenanceBadgeInfo(prov) {
    const raw = String(prov || "EstimatedUnavailable");
    const norm = raw.toLowerCase();
    if (norm.includes("real")) {
      return { text: "RealProviderReceipt", label: "真实计费", cls: "badge-emerald" };
    }
    if (norm.includes("simulated") || norm.includes("mock")) {
      return { text: "SimulatedMockServer", label: "离线模拟", cls: "badge-amber" };
    }
    return { text: "EstimatedUnavailable", label: "估算", cls: "badge-subtle" };
  }

  function fmtPct(val) {
    if (typeof val !== "number" || Number.isNaN(val)) return "暂无";
    return `${val.toFixed(1)}%`;
  }

  function applySandboxPillState(pill, labelNode, degradedNode, sandboxProbe, failClosed) {
    if (!pill || !labelNode) return;
    pill.classList.remove("is-enforced", "is-degraded", "is-fail-closed", "is-off");

    if (!sandboxProbe) {
      pill.classList.add("is-off");
      labelNode.textContent = "沙箱检测中";
      if (degradedNode) degradedNode.classList.add("is-hidden");
      pill.title = "OS 沙箱能力检测中（点击打开治理面板）";
      pill.setAttribute("aria-label", "OS 沙箱状态：检测中");
      return;
    }

    const backend = String(sandboxProbe.backend || "none");
    const active = String(sandboxProbe.active || "off");
    const reason = sandboxProbe.degraded_reason ? String(sandboxProbe.degraded_reason) : "";
    const isStrict = active === "workspace_strict" || active === "container_strict";
    const kernelBackends = {
      axon_lpac_job: "LPAC+Job",
      bubblewrap: "bwrap",
      macos_seatbelt: "Seatbelt",
      container_oci: "OCI",
    };

    if (active === "off" || backend === "none") {
      pill.classList.add("is-off");
      labelNode.textContent = "沙箱关闭";
      if (degradedNode) degradedNode.classList.add("is-hidden");
      pill.title = "OS 沙箱当前已关闭（点击查看治理面板）";
      pill.setAttribute("aria-label", "OS 沙箱状态：已关闭");
    } else if (!reason && kernelBackends[backend]) {
      pill.classList.add("is-enforced");
      labelNode.textContent = kernelBackends[backend];
      if (degradedNode) degradedNode.classList.add("is-hidden");
      const desc = `OS 内核沙箱已启用：${kernelBackends[backend]} · ${active}`;
      pill.title = desc;
      pill.setAttribute("aria-label", desc);
    } else if (failClosed && isStrict) {
      pill.classList.add("is-fail-closed");
      labelNode.textContent = "沙箱阻断";
      if (degradedNode) {
        degradedNode.textContent = "阻断";
        degradedNode.classList.remove("is-hidden");
      }
      const desc = `OS 沙箱已阻断：${backend} (${active})：${reason || "未检测到内核隔离后端"}`;
      pill.title = desc;
      pill.setAttribute("aria-label", desc);
    } else {
      pill.classList.add("is-degraded");
      labelNode.textContent = "沙箱降级";
      if (degradedNode) {
        degradedNode.textContent = "降级";
        degradedNode.classList.remove("is-hidden");
      }
      const desc = `OS 沙箱降级：${backend} (${active})：${reason}`;
      pill.title = desc;
      pill.setAttribute("aria-label", desc);
    }
  }

  function formatSandboxBadge(sandboxProbe, failClosed = true) {
    if (!sandboxProbe) {
      return {
        text: "沙箱: 检测中",
        cls: "badge-subtle",
        title: "OS 沙箱能力检测中",
      };
    }
    const backend = String(sandboxProbe.backend || "none");
    const active = String(sandboxProbe.active || "off");
    const reason = sandboxProbe.degraded_reason ? String(sandboxProbe.degraded_reason) : "";
    const isStrict = active === "workspace_strict" || active === "container_strict";
    const kernelBackends = {
      axon_lpac_job: "LPAC+Job",
      bubblewrap: "bwrap",
      macos_seatbelt: "Seatbelt",
      container_oci: "OCI",
    };

    if (active === "off" || backend === "none") {
      return {
        text: "沙箱: off",
        cls: "badge-subtle",
        title: "OS 沙箱当前已关闭",
      };
    }
    if (!reason && kernelBackends[backend]) {
      return {
        text: `内核沙箱: ${kernelBackends[backend]}`,
        cls: "badge-emerald",
        title: `OS 内核沙箱已启用：${kernelBackends[backend]} · ${active}`,
      };
    }
    if (failClosed && isStrict) {
      return {
        text: "严格阻断",
        cls: "badge-rose",
        title: `OS 沙箱严格阻断：${backend} (${active})：${reason || "未检测到内核隔离后端"}`,
      };
    }
    return {
      text: `已降级 (${active})`,
      cls: "badge-amber",
      title: `OS 沙箱降级：${backend} (${active})：${reason || "用户态隔离"}`,
    };
  }

  function renderSandboxPill(sandboxProbe, failClosed = true) {
    state.sandboxProbe = sandboxProbe || null;
    state.sandboxFailClosed = Boolean(failClosed);
    applySandboxPillState(
      $("sandbox-boundary-pill"),
      $("sandbox-pill-label"),
      $("sandbox-pill-degraded"),
      state.sandboxProbe,
      failClosed
    );
    applySandboxPillState(
      $("geek-sandbox-pill"),
      $("geek-sandbox-pill-label"),
      $("geek-sandbox-pill-degraded"),
      state.sandboxProbe,
      failClosed
    );
  }

  Object.assign(UI, {
    API,
    CLIENT_ID,
    MAX_DOM_CARDS,
    MAX_RUNTIME_ERRORS,
    ALLOWED_THEME_TOKENS,
    ALLOWED_IMAGE_TYPES,
    PANEL_LABELS,
    state,
    getSessionMeta,
    sendWindowHeartbeat,
    notifyWindowClosed,
    resetWindowClosedFlag,
    el,
    $,
    nowTime,
    shortHash,
    showToast,
    recordRuntimeError,
    getRuntimeErrors,
    syncWelcomeVisibility,
    updateDomCap,
    isStreamNearBottom,
    updateScrollBottomButton,
    scrollStreamToBottom,
    setThemeOverride,
    currentThemeChoice,
    effectiveIsDark,
    toggleThemeComfort,
    syncThemeControls,
    syncNativeWindowTheme,
    scheduleUiPrefsSync,
    hydrateUiPrefs,
    closeSettingsPopover,
    setSidebarCollapsed,
    toggleSidebar,
    workspaceBasename,
    applyExtensionThemeTokens,
    applyViewMode,
    provenanceBadgeInfo,
    fmtPct,
    formatSandboxBadge,
    renderSandboxPill,
  });
})();
