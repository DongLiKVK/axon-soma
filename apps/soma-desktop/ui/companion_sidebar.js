(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { API, state, el, $, showToast } = UI;

  const TAB_STORAGE_KEY = "soma.companionTab.v2";
  const OPENED_TABS_STORAGE_KEY = "soma.companionOpenedTabs.v1";
  const SPLIT_STORAGE_KEY = "soma.companionSplit";
  const SECONDARY_TAB_STORAGE_KEY = "soma.companionSecondaryTab";
  const WIDTH_STORAGE_KEY = "soma.companionWidth";
  const URL_STORAGE_KEY = "soma.companionUrl";
  const SESSION_STATE_KEY = "soma.companionSessions.v1";
  const MAX_SESSION_STATES = 30;
  const VALID_TABS = new Set(["start", "files", "terminal", "subagents", "browser", "plugins", "waiting"]);
  const SUBPAGE_TABS = new Set(["files", "terminal", "subagents", "browser", "waiting", "plugins"]);
  const TAB_ORDER = ["files", "terminal", "subagents", "browser", "waiting", "plugins"];
  const TAB_LABELS = {
    start: "开始",
    files: "文件",
    terminal: "终端",
    subagents: "子任务",
    browser: "浏览器",
    waiting: "等待",
    plugins: "插件",
  };
  const MIN_WIDTH = 320;
  const BROWSER_LOAD_TIMEOUT_MS = 6000;

  let activeTab = "start";
  let openedTabs = [];
  let splitMode = false;
  let secondaryTab = "files";
  let currentBrowserUrl = "";
  let currentSessionId = "";
  let browserLoadSeq = 0;
  let browserLoadTimer = null;
  let lastNormalizeError = null;
  let browserBannerDismissed = false;
  let restoringSession = false;
  let pluginsLoadSeq = 0;
  let waitingLoadSeq = 0;
  let sessionStates = loadSessionStates();

  function defaultSecondaryTab(primary) {
    return primary === "files" ? "terminal" : "files";
  }

  function normalizeSecondaryTab(primary, candidate) {
    if (VALID_TABS.has(candidate) && candidate !== primary) return candidate;
    return defaultSecondaryTab(primary);
  }

  function loadSessionStates() {
    try {
      const raw = localStorage.getItem(SESSION_STATE_KEY);
      if (!raw) return {};
      const parsed = JSON.parse(raw);
      return parsed && typeof parsed === "object" && !Array.isArray(parsed) ? parsed : {};
    } catch {
      return {};
    }
  }

  function persistSessionStates() {
    try {
      const entries = Object.entries(sessionStates)
        .filter(([k, v]) => k && v && typeof v === "object")
        .sort((a, b) => Number(b[1].updatedAt || 0) - Number(a[1].updatedAt || 0))
        .slice(0, MAX_SESSION_STATES);
      sessionStates = Object.fromEntries(entries);
      localStorage.setItem(SESSION_STATE_KEY, JSON.stringify(sessionStates));
    } catch {
      // Ignore storage errors.
    }
  }

  function normalizeOpenedTabs(raw) {
    if (!Array.isArray(raw)) return [];
    const seen = new Set();
    const result = [];
    for (const entry of raw) {
      let tab = "";
      let source = "user";
      if (typeof entry === "string") {
        tab = entry.trim();
      } else if (entry && typeof entry === "object") {
        tab = String(entry.tab || "").trim();
        source = entry.source === "ai" ? "ai" : "user";
      }
      if (!SUBPAGE_TABS.has(tab) || seen.has(tab)) continue;
      seen.add(tab);
      result.push({ tab, source });
    }
    return result;
  }

  function hasOpenedTab(tabName) {
    return openedTabs.some((entry) => entry.tab === tabName);
  }

  function getOpenedCompanionTabs() {
    return openedTabs.map((entry) => ({ tab: entry.tab, source: entry.source }));
  }

  function ensureCompanionTabOpened(tabName, source = "user") {
    if (!SUBPAGE_TABS.has(tabName)) return false;
    if (hasOpenedTab(tabName)) return false;
    openedTabs.push({ tab: tabName, source: source === "ai" ? "ai" : "user" });
    persistSplitPrefs();
    return true;
  }

  function renderOpenedTabsBar() {
    const side = $("companion-sidebar");
    const tablist = $("companion-tabs");
    const sep = $("companion-start-sep");
    const hasOpened = openedTabs.length > 0;
    if (side) {
      side.setAttribute("data-has-opened-tabs", hasOpened ? "true" : "false");
    }
    if (sep) {
      sep.classList.toggle("is-hidden", !hasOpened);
    }

    const entryMap = new Map(openedTabs.map((entry) => [entry.tab, entry]));
    const itemByTab = new Map();
    document.querySelectorAll(".companion-tab-item[data-companion-tab-item]").forEach((item) => {
      const tab = item.dataset.companionTabItem;
      itemByTab.set(tab, item);
      const entry = entryMap.get(tab);
      const btn = item.querySelector(".companion-tab[data-companion-tab]");
      if (entry) {
        item.classList.remove("is-hidden");
        item.hidden = false;
        item.dataset.tabSource = entry.source;
        const isPrimary = tab === activeTab;
        const isSec = splitMode && tab === secondaryTab && tab !== activeTab;
        item.classList.toggle("is-active", isPrimary);
        item.classList.toggle("is-secondary-active", isSec);
        if (btn) {
          const baseTitle = btn.dataset.defaultTitle || "";
          if (entry.source === "ai") {
            const label = TAB_LABELS[tab] || tab;
            btn.title = `${label} · 由 AI 打开`;
          } else if (baseTitle) {
            btn.title = baseTitle;
          } else {
            btn.removeAttribute("title");
          }
        }
      } else {
        item.classList.add("is-hidden");
        item.hidden = true;
        item.removeAttribute("data-tab-source");
        item.classList.remove("is-active", "is-secondary-active");
        if (btn) {
          const baseTitle = btn.dataset.defaultTitle || "";
          if (baseTitle) btn.title = baseTitle;
          else btn.removeAttribute("title");
        }
      }
    });

    if (tablist && sep) {
      let anchor = sep;
      for (const entry of openedTabs) {
        const item = itemByTab.get(entry.tab);
        if (!item) continue;
        if (anchor.nextElementSibling !== item) {
          anchor.after(item);
        }
        anchor = item;
      }
    }
  }

  function saveCurrentSessionState() {
    if (restoringSession) return;
    const sid = String(currentSessionId || state.activeSessionId || "").trim();
    if (!sid) return;
    const primary = VALID_TABS.has(activeTab) ? activeTab : "start";
    sessionStates[sid] = {
      tab: primary,
      openedTabs: getOpenedCompanionTabs(),
      split: Boolean(splitMode),
      secondaryTab: normalizeSecondaryTab(primary, secondaryTab),
      open: isCompanionOpen(),
      fullscreen: isCompanionFullscreen(),
      browserUrl: currentBrowserUrl || "",
      updatedAt: Date.now(),
    };
    persistSessionStates();
  }

  function isCompanionOpen() {
    if (state.viewMode === "geek_tui") return false;
    const elSide = $("companion-sidebar");
    return Boolean(elSide && !elSide.classList.contains("is-collapsed"));
  }

  function isCompanionSplit() {
    return Boolean(splitMode);
  }

  function isCompanionTabVisible(tabName) {
    if (!isCompanionOpen()) return false;
    return activeTab === tabName || (splitMode && secondaryTab === tabName);
  }

  function isCompanionFullscreen() {
    const elSide = $("companion-sidebar");
    return Boolean(elSide && elSide.classList.contains("is-fullscreen"));
  }

  function syncFullscreenButton(fs) {
    const btn = $("btn-companion-fullscreen");
    if (!btn) return;
    btn.setAttribute("aria-pressed", String(fs));
    btn.textContent = fs ? "⤡" : "⤢";
    btn.title = fs ? "还原右侧工作台" : "全屏展开或还原右侧工作台";
    btn.setAttribute("aria-label", fs ? "还原右侧工作台" : "全屏展开右侧工作台");
  }

  function setCompanionFullscreen(enabled) {
    const elSide = $("companion-sidebar");
    if (!elSide) return;
    const next = Boolean(enabled);
    if (next && !isCompanionOpen()) {
      setCompanionOpen(true);
    }
    elSide.classList.toggle("is-fullscreen", next);
    syncFullscreenButton(next);
    saveCurrentSessionState();
  }

  function toggleCompanionFullscreen() {
    setCompanionFullscreen(!isCompanionFullscreen());
  }

  function isLoopbackPreviewUrl(rawUrl) {
    try {
      const parsed = new URL(String(rawUrl || "").trim());
      if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return false;
      if (!isLoopbackHost(parsed.hostname)) return false;
      return !isSomaSelfOrigin(parsed);
    } catch {
      return false;
    }
  }

  function syncToggleButtons(open) {
    for (const id of ["btn-toggle-inspector", "btn-subpage-toggle-companion"]) {
      const btn = $(id);
      if (btn) {
        btn.setAttribute("aria-expanded", String(open));
        btn.classList.toggle("is-active", open);
      }
    }
  }

  function effectivePort(parsed) {
    if (parsed.port) return parsed.port;
    return parsed.protocol === "https:" ? "443" : "80";
  }

  function isLoopbackHost(hostname) {
    const h = String(hostname || "").toLowerCase();
    return h === "127.0.0.1" || h === "localhost" || h === "[::1]" || h === "::1";
  }

  function isSomaSelfOrigin(parsed) {
    try {
      const selfUrl = new URL(window.location.href);
      if (parsed.origin === window.location.origin || parsed.origin === selfUrl.origin) {
        return true;
      }
      if (
        parsed.protocol === selfUrl.protocol &&
        effectivePort(parsed) === effectivePort(selfUrl) &&
        isLoopbackHost(parsed.hostname) &&
        isLoopbackHost(selfUrl.hostname)
      ) {
        return true;
      }
    } catch {
      if (parsed.origin === window.location.origin) return true;
    }
    return false;
  }

  function normalizePreviewUrl(raw, opts) {
    const text = String(raw || "").trim();
    if (!text) {
      lastNormalizeError = "empty";
      return null;
    }
    const isBareHostPort = /^[a-zA-Z0-9.-]+:\d+(?:\/|\?|#|$)/.test(text);
    const hasScheme = /^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(text);
    if (!isBareHostPort && hasScheme && !/^https?:\/\//i.test(text)) {
      lastNormalizeError = "scheme";
      return null;
    }
    const candidate = /^https?:\/\//i.test(text) ? text : `http://${text}`;
    try {
      const parsed = new URL(candidate);
      if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
        lastNormalizeError = "scheme";
        return null;
      }
      if (isSomaSelfOrigin(parsed)) {
        lastNormalizeError = "same_origin";
        if (!(opts && opts.silent)) {
          showToast("禁止嵌套 Soma 自身页面", true);
        }
        return null;
      }
      lastNormalizeError = null;
      return parsed.href;
    } catch {
      lastNormalizeError = "invalid";
      return null;
    }
  }

  function clearBrowserLoadTimer() {
    if (browserLoadTimer !== null) {
      clearTimeout(browserLoadTimer);
      browserLoadTimer = null;
    }
  }

  function ensureBrowserStatusBanner() {
    let banner = $("companion-browser-status");
    if (banner) return banner;
    const pane = $("companion-pane-browser");
    const stage = $("companion-browser-stage");
    if (!pane || !stage) return null;

    const textNode = el("span", {
      id: "companion-browser-status-text",
      className: "companion-card-desc",
      text: "",
    });
    const extBtn = el("button", {
      type: "button",
      id: "btn-browser-banner-external",
      className: "btn btn-primary btn-xs",
      text: "外部打开 ↗",
    });
    extBtn.addEventListener("click", () => {
      const urlInput = $("companion-browser-url");
      const target = currentBrowserUrl || normalizePreviewUrl(urlInput && urlInput.value);
      if (!target) {
        if (lastNormalizeError !== "same_origin") {
          showToast("请先输入有效的预览网址", true);
        }
        return;
      }
      window.open(target, "_blank", "noopener,noreferrer");
    });

    const retryBtn = el("button", {
      type: "button",
      id: "btn-browser-banner-retry",
      className: "btn btn-ghost btn-xs",
      text: "重试",
    });
    retryBtn.addEventListener("click", () => {
      const urlInput = $("companion-browser-url");
      if (currentBrowserUrl) loadBrowserUrl(currentBrowserUrl);
      else if (urlInput && urlInput.value.trim()) loadBrowserUrl(urlInput.value);
    });

    const dismissBtn = el("button", {
      type: "button",
      id: "btn-browser-banner-dismiss",
      className: "icon-btn icon-btn-xs",
      text: "×",
      "aria-label": "关闭提示",
      title: "关闭提示",
    });
    dismissBtn.addEventListener("click", () => {
      browserBannerDismissed = true;
      clearBrowserLoadTimer();
      banner.classList.add("is-hidden");
    });

    banner = el("div", {
      id: "companion-browser-status",
      className: "companion-card is-hidden",
      role: "status",
      "aria-live": "polite",
    }, [
      textNode,
      el("div", { className: "companion-card-actions" }, [extBtn, retryBtn, dismissBtn]),
    ]);
    banner.style.gap = "6px";
    banner.style.marginBottom = "8px";
    pane.insertBefore(banner, stage);
    return banner;
  }

  function showBrowserBanner(kind, message) {
    const banner = ensureBrowserStatusBanner();
    if (!banner) return;
    const textNode = $("companion-browser-status-text");
    const extBtn = $("btn-browser-banner-external");
    const retryBtn = $("btn-browser-banner-retry");
    if (textNode) textNode.textContent = message;
    if (extBtn) {
      extBtn.textContent =
        kind === "warn" || kind === "error" ? "在外部浏览器打开 ↗" : "外部打开 ↗";
    }
    if (retryBtn) {
      retryBtn.classList.toggle("is-hidden", kind === "loading");
    }
    banner.style.borderColor =
      kind === "error"
        ? "var(--err)"
        : kind === "warn"
          ? "var(--accent)"
          : "";
    banner.classList.remove("is-hidden");
  }

  function loadBrowserUrl(rawUrl) {
    const normalized = normalizePreviewUrl(rawUrl);
    if (!normalized) {
      if (lastNormalizeError !== "same_origin") {
        showToast("仅支持 http:// 或 https:// 地址", true);
      }
      return false;
    }
    const input = $("companion-browser-url");
    const frame = $("companion-browser-frame");
    const empty = $("companion-browser-empty");
    const myLoadSeq = ++browserLoadSeq;
    clearBrowserLoadTimer();
    browserBannerDismissed = false;
    currentBrowserUrl = normalized;
    if (input) input.value = normalized;
    try {
      localStorage.setItem(URL_STORAGE_KEY, normalized);
    } catch {
      // Ignore storage errors.
    }
    saveCurrentSessionState();
    showBrowserBanner(
      "loading",
      "正在加载预览… 若目标站点设置了 X-Frame-Options / CSP 禁止嵌入或加载缓慢，可点击右侧外部打开。"
    );
    if (frame) {
      frame.setAttribute("src", normalized);
      frame.classList.remove("is-hidden");
    }
    if (empty) empty.classList.add("is-hidden");
    browserLoadTimer = setTimeout(() => {
      browserLoadTimer = null;
      if (myLoadSeq !== browserLoadSeq || browserBannerDismissed) return;
      showBrowserBanner(
        "warn",
        "页面加载超时或外站禁止内嵌（X-Frame-Options / CSP），请确认服务已启动或直接外部打开。"
      );
    }, BROWSER_LOAD_TIMEOUT_MS);
    return true;
  }

  function notifyTerminalVisibility() {
    if (typeof UI.syncTerminalPolling === "function") {
      UI.syncTerminalPolling();
    }
  }

  function refreshCompanionTabIfVisible(tabName) {
    if (!isCompanionTabVisible(tabName)) return;
    if (tabName === "start") {
      refreshCompanionWaiting();
      if (typeof UI.refreshCompanionSubagents === "function") {
        UI.refreshCompanionSubagents();
      }
    } else if (tabName === "files" && typeof UI.refreshCompanionFiles === "function") {
      UI.refreshCompanionFiles();
    } else if (tabName === "terminal" && typeof UI.refreshCompanionTerminal === "function") {
      UI.refreshCompanionTerminal();
    } else if (tabName === "subagents" && typeof UI.refreshCompanionSubagents === "function") {
      UI.refreshCompanionSubagents();
    } else if (tabName === "plugins") {
      refreshCompanionPlugins();
    } else if (tabName === "waiting") {
      refreshCompanionWaiting();
    } else if (tabName === "browser") {
      const frame = $("companion-browser-frame");
      if (currentBrowserUrl && frame && !frame.getAttribute("src")) {
        loadBrowserUrl(currentBrowserUrl);
      }
    }
  }

  function syncSplitUi() {
    const side = $("companion-sidebar");
    const splitBtn = $("btn-companion-split");
    const splitBar = $("companion-split-bar");
    secondaryTab = normalizeSecondaryTab(activeTab, secondaryTab);

    if (side) {
      side.classList.toggle("is-split", splitMode);
      side.setAttribute("data-companion-tab", activeTab);
      side.setAttribute("data-companion-secondary-tab", secondaryTab);
    }
    if (splitBtn) {
      splitBtn.setAttribute("aria-pressed", String(splitMode));
      splitBtn.classList.toggle("is-active", splitMode);
      splitBtn.title = splitMode ? "关闭双栏分屏视图" : "开启双栏分屏视图";
      splitBtn.setAttribute("aria-label", splitMode ? "关闭双栏分屏视图" : "开启双栏分屏视图");
    }
    if (splitBar) {
      splitBar.classList.toggle("is-hidden", !splitMode);
    }

    document.querySelectorAll(".companion-tab[data-companion-tab]").forEach((btn) => {
      const active = btn.dataset.companionTab === activeTab;
      btn.classList.toggle("is-active", active);
      btn.setAttribute("aria-selected", String(active));
    });

    document.querySelectorAll("[data-secondary-tab]").forEach((btn) => {
      const t = btn.dataset.secondaryTab;
      const isSec = splitMode && t === secondaryTab;
      btn.classList.toggle("is-active", isSec);
      btn.classList.toggle("is-primary-tab", t === activeTab);
      btn.setAttribute("aria-pressed", String(isSec));
    });

    document.querySelectorAll(".companion-pane").forEach((pane) => {
      const isPrimary = pane.id === `companion-pane-${activeTab}`;
      const isSecondary = splitMode && secondaryTab !== activeTab && pane.id === `companion-pane-${secondaryTab}`;
      pane.classList.toggle("is-active", isPrimary);
      pane.classList.toggle("is-secondary-active", isSecondary);
    });

    renderOpenedTabsBar();
  }

  function ensureSplitControls() {
    const side = $("companion-sidebar");
    if (!side) return;

    const actions = side.querySelector(".companion-header-actions");
    if (actions && !$("btn-companion-split")) {
      const splitBtn = el("button", {
        type: "button",
        id: "btn-companion-split",
        className: "icon-btn icon-btn-xs",
        title: "开启双栏分屏视图",
        "aria-label": "开启双栏分屏视图",
        "aria-pressed": "false",
        text: "◫",
      });
      splitBtn.addEventListener("click", () => {
        setCompanionSplit(!splitMode);
      });
      const fsBtn = $("btn-companion-fullscreen");
      if (fsBtn && fsBtn.parentNode === actions) {
        actions.insertBefore(splitBtn, fsBtn);
      } else {
        actions.insertBefore(splitBtn, actions.firstChild);
      }
    }

    let stage = $("companion-panes-stage");
    if (!stage) {
      stage = el("div", {
        id: "companion-panes-stage",
        className: "companion-panes-stage",
      });
      const panes = Array.from(side.querySelectorAll(":scope > .companion-pane"));
      if (panes.length) {
        side.insertBefore(stage, panes[0]);
        for (const p of panes) {
          stage.appendChild(p);
        }
      } else {
        side.appendChild(stage);
      }
    }

    if (!$("companion-split-bar")) {
      const switcherBtns = TAB_ORDER.map((t) => {
        const btn = el("button", {
          type: "button",
          className: "companion-split-pill",
          "data-secondary-tab": t,
          "aria-pressed": "false",
          text: TAB_LABELS[t] || t,
        });
        btn.addEventListener("click", () => {
          setCompanionSecondaryTab(t);
        });
        return btn;
      });

      const swapBtn = el("button", {
        type: "button",
        id: "btn-companion-split-swap",
        className: "icon-btn icon-btn-xs companion-split-swap",
        title: "交换左右分屏面板",
        "aria-label": "交换左右分屏面板",
        text: "⇄",
      });
      swapBtn.addEventListener("click", () => {
        if (!splitMode) return;
        const prevPrimary = activeTab;
        activeTab = secondaryTab;
        secondaryTab = prevPrimary;
        persistSplitPrefs();
        syncSplitUi();
        saveCurrentSessionState();
        refreshCompanionTabIfVisible(activeTab);
        refreshCompanionTabIfVisible(secondaryTab);
        notifyTerminalVisibility();
      });

      const splitBar = el(
        "div",
        {
          id: "companion-split-bar",
          className: "companion-split-bar is-hidden",
          role: "toolbar",
          "aria-label": "右侧分屏视图切换",
        },
        [
          el("span", { className: "companion-split-label", text: "右栏" }),
          el("div", { className: "companion-split-pills" }, switcherBtns),
          swapBtn,
        ]
      );
      side.insertBefore(splitBar, stage);
    }
  }

  function persistSplitPrefs() {
    try {
      localStorage.setItem(TAB_STORAGE_KEY, activeTab);
      localStorage.setItem(OPENED_TABS_STORAGE_KEY, JSON.stringify(openedTabs));
      localStorage.setItem(SPLIT_STORAGE_KEY, splitMode ? "1" : "0");
      localStorage.setItem(SECONDARY_TAB_STORAGE_KEY, secondaryTab);
    } catch {
      // Ignore storage errors.
    }
  }

  function registerAiCompanionTab(tabName, opts) {
    if (!SUBPAGE_TABS.has(tabName)) return false;
    const targetSid = opts && opts.sessionId ? String(opts.sessionId).trim() : "";
    const activeSid = String(currentSessionId || state.activeSessionId || "").trim();
    if (targetSid && activeSid && targetSid !== activeSid) {
      const existingState =
        sessionStates[targetSid] && typeof sessionStates[targetSid] === "object"
          ? { ...sessionStates[targetSid] }
          : {
              tab: "start",
              openedTabs: [],
              split: false,
              secondaryTab: "files",
              open: false,
              fullscreen: false,
              browserUrl: "",
            };
      const nextOpened = normalizeOpenedTabs(existingState.openedTabs);
      const already = nextOpened.some((entry) => entry.tab === tabName);
      if (!already) {
        nextOpened.push({ tab: tabName, source: "ai" });
      }
      existingState.openedTabs = nextOpened;
      existingState.updatedAt = Date.now();
      sessionStates[targetSid] = existingState;
      persistSessionStates();
      return !already;
    }

    const added = ensureCompanionTabOpened(tabName, "ai");
    if (opts && opts.activate === true) {
      setCompanionTab(tabName, { source: "ai" });
    } else {
      persistSplitPrefs();
      saveCurrentSessionState();
      syncSplitUi();
    }
    return added;
  }

  function closeCompanionTab(tabName) {
    if (!SUBPAGE_TABS.has(tabName)) return;
    const idx = openedTabs.findIndex((entry) => entry.tab === tabName);
    if (idx < 0) return;
    openedTabs.splice(idx, 1);

    if (activeTab === tabName) {
      const fallback =
        (openedTabs[idx] && openedTabs[idx].tab) ||
        (openedTabs[idx - 1] && openedTabs[idx - 1].tab) ||
        "start";
      activeTab = fallback;
    }

    const pickOtherOpened = () => {
      const other = openedTabs.find((entry) => entry.tab !== activeTab);
      return other ? other.tab : "";
    };

    if (splitMode && (secondaryTab === tabName || secondaryTab === activeTab)) {
      const nextSec = pickOtherOpened();
      if (nextSec) {
        secondaryTab = nextSec;
      } else {
        splitMode = false;
        secondaryTab = defaultSecondaryTab(activeTab);
      }
    } else if (secondaryTab === tabName || secondaryTab === activeTab) {
      secondaryTab = pickOtherOpened() || defaultSecondaryTab(activeTab);
    }

    persistSplitPrefs();
    saveCurrentSessionState();
    syncSplitUi();
    if (isCompanionOpen()) {
      refreshCompanionTabIfVisible(activeTab);
      if (splitMode) refreshCompanionTabIfVisible(secondaryTab);
    }
    notifyTerminalVisibility();
  }

  function setCompanionSplit(enabled, secTabOverride) {
    const next = Boolean(enabled);
    splitMode = next;
    if (secTabOverride && VALID_TABS.has(secTabOverride) && secTabOverride !== activeTab) {
      secondaryTab = secTabOverride;
    } else {
      secondaryTab = normalizeSecondaryTab(activeTab, secondaryTab);
    }
    if (next && SUBPAGE_TABS.has(secondaryTab)) {
      ensureCompanionTabOpened(secondaryTab, "user");
    }
    persistSplitPrefs();
    syncSplitUi();
    saveCurrentSessionState();
    if (next && isCompanionOpen()) {
      refreshCompanionTabIfVisible(secondaryTab);
    }
    notifyTerminalVisibility();
  }

  function setCompanionSecondaryTab(tabName) {
    if (!VALID_TABS.has(tabName)) return;
    if (tabName === activeTab) {
      const prevSec = secondaryTab;
      activeTab = normalizeSecondaryTab(tabName, prevSec);
      secondaryTab = tabName;
    } else {
      secondaryTab = tabName;
    }
    if (SUBPAGE_TABS.has(tabName)) {
      ensureCompanionTabOpened(tabName, "user");
    }
    if (SUBPAGE_TABS.has(activeTab)) {
      ensureCompanionTabOpened(activeTab, "user");
    }
    if (!splitMode) splitMode = true;
    persistSplitPrefs();
    syncSplitUi();
    saveCurrentSessionState();
    if (isCompanionOpen()) {
      refreshCompanionTabIfVisible(activeTab);
      refreshCompanionTabIfVisible(secondaryTab);
    }
    notifyTerminalVisibility();
  }

  function setCompanionTab(tabName, opts) {
    const tab = VALID_TABS.has(tabName) ? tabName : "start";
    const source = opts && opts.source === "ai" ? "ai" : "user";
    if (SUBPAGE_TABS.has(tab)) {
      ensureCompanionTabOpened(tab, source);
    }
    const prevPrimary = activeTab;
    activeTab = tab;
    let secondaryChanged = false;
    if (splitMode && secondaryTab === tab) {
      secondaryTab = normalizeSecondaryTab(tab, prevPrimary);
      if (SUBPAGE_TABS.has(secondaryTab)) {
        ensureCompanionTabOpened(secondaryTab, "user");
      }
      secondaryChanged = true;
    } else if (!VALID_TABS.has(secondaryTab) || secondaryTab === tab) {
      secondaryTab = defaultSecondaryTab(tab);
    }
    persistSplitPrefs();
    saveCurrentSessionState();
    syncSplitUi();

    const activeBtn = document.querySelector(`.companion-tab[data-companion-tab="${tab}"]`);
    if (activeBtn && typeof activeBtn.scrollIntoView === "function") {
      try {
        activeBtn.scrollIntoView({ block: "nearest", inline: "nearest" });
      } catch {
        // Ignore environments without scrollIntoView options support.
      }
    }

    if (isCompanionOpen()) {
      refreshCompanionTabIfVisible(activeTab);
      if (splitMode && secondaryChanged) {
        refreshCompanionTabIfVisible(secondaryTab);
      }
    }
    notifyTerminalVisibility();
  }

  function handleLauncherAction(action) {
    const key = String(action || "").trim();
    if (!key) return;
    if (key === "files") {
      setCompanionTab("files");
      if (typeof UI.refreshCompanionFiles === "function") {
        UI.refreshCompanionFiles("files");
      }
      return;
    }
    if (key === "diff") {
      setCompanionTab("files");
      if (typeof UI.refreshCompanionFiles === "function") {
        UI.refreshCompanionFiles("diff");
      }
      return;
    }
    if (key === "subagents") {
      setCompanionTab("subagents");
      return;
    }
    if (key === "waiting") {
      setCompanionTab("waiting");
      return;
    }
    if (key === "terminal") {
      setCompanionTab("terminal");
      const input = $("companion-terminal-input");
      if (input) input.focus();
      return;
    }
    if (key === "browser") {
      setCompanionTab("browser");
      if (!currentBrowserUrl) {
        const input = $("companion-browser-url");
        if (input) input.focus();
      }
      return;
    }
    if (key === "plugins") {
      setCompanionTab("plugins");
      return;
    }
    if (key === "tokens" || key === "memory" || key === "checkpoints" || key === "dispatch" || key === "harness") {
      if (isCompanionFullscreen()) setCompanionFullscreen(false);
      if (typeof UI.setInspectorOpen === "function") UI.setInspectorOpen(true, key);
      return;
    }
    if (key === "review") {
      if (isCompanionFullscreen()) setCompanionFullscreen(false);
      if (typeof UI.openReviewWorkbench === "function") UI.openReviewWorkbench();
      return;
    }
    if (key === "gateway") {
      if (typeof UI.openGatewayDialog === "function") UI.openGatewayDialog();
    }
  }

  function openSubagentInCompanion(jobId) {
    if (typeof UI.setInspectorOpen === "function") UI.setInspectorOpen(false);
    setCompanionOpen(true, "subagents");
    if (jobId && typeof UI.focusSubagentJob === "function") {
      UI.focusSubagentJob(jobId);
    }
  }

  function openFilesInCompanion(mode) {
    if (typeof UI.setInspectorOpen === "function") UI.setInspectorOpen(false);
    setCompanionOpen(true, "files");
    if (typeof UI.refreshCompanionFiles === "function") {
      UI.refreshCompanionFiles(mode || "files");
    }
  }

  function openUrlInCompanion(rawUrl) {
    const normalized = normalizePreviewUrl(rawUrl);
    if (!normalized) return false;
    if (typeof UI.setInspectorOpen === "function") UI.setInspectorOpen(false);
    setCompanionOpen(true, "browser");
    return loadBrowserUrl(normalized);
  }

  function syncCompanionForSession(sessionId) {
    const nextSid = String(sessionId || "").trim();
    if (currentSessionId && currentSessionId !== nextSid) {
      saveCurrentSessionState();
    }
    currentSessionId = nextSid;
    const saved = nextSid ? sessionStates[nextSid] : null;
    const side = $("companion-sidebar");
    const urlInput = $("companion-browser-url");
    const frame = $("companion-browser-frame");
    const empty = $("companion-browser-empty");
    const currentIframeSrc = frame ? String(frame.getAttribute("src") || "") : "";

    const resetBrowserIframe = () => {
      clearBrowserLoadTimer();
      browserLoadSeq += 1;
      browserBannerDismissed = false;
      currentBrowserUrl = "";
      if (urlInput) urlInput.value = "";
      if (frame) {
        frame.removeAttribute("src");
        frame.classList.add("is-hidden");
      }
      if (empty) empty.classList.remove("is-hidden");
      const banner = $("companion-browser-status");
      if (banner) banner.classList.add("is-hidden");
    };

    restoringSession = true;
    try {
      if (saved) {
        if (saved.tab && VALID_TABS.has(saved.tab)) {
          activeTab = saved.tab;
        } else {
          activeTab = "start";
        }
        openedTabs = normalizeOpenedTabs(saved.openedTabs);
        if (SUBPAGE_TABS.has(activeTab) && !hasOpenedTab(activeTab)) {
          openedTabs.push({ tab: activeTab, source: "user" });
        }
        if (typeof saved.split === "boolean") {
          splitMode = saved.split;
        } else {
          splitMode = false;
        }
        if (saved.secondaryTab && VALID_TABS.has(saved.secondaryTab)) {
          secondaryTab = normalizeSecondaryTab(activeTab, saved.secondaryTab);
        } else {
          secondaryTab = defaultSecondaryTab(activeTab);
        }
        if (splitMode && SUBPAGE_TABS.has(secondaryTab) && !hasOpenedTab(secondaryTab)) {
          openedTabs.push({ tab: secondaryTab, source: "user" });
        }

        if (typeof saved.open === "boolean" && side) {
          const nextOpen = state.viewMode !== "geek_tui" && saved.open;
          side.classList.toggle("is-collapsed", !nextOpen);
          side.inert = !nextOpen;
          syncToggleButtons(nextOpen);
        }
        if (typeof saved.fullscreen === "boolean" && side) {
          const nextFs = saved.open === false || state.viewMode === "geek_tui" ? false : saved.fullscreen;
          side.classList.toggle("is-fullscreen", nextFs);
          syncFullscreenButton(nextFs);
        } else if ((saved.open === false || state.viewMode === "geek_tui") && side) {
          side.classList.remove("is-fullscreen");
          syncFullscreenButton(false);
        }

        syncSplitUi();

        const savedUrl = saved.browserUrl ? normalizePreviewUrl(saved.browserUrl, { silent: true }) : "";
        if (savedUrl) {
          currentBrowserUrl = savedUrl;
          if (urlInput) urlInput.value = savedUrl;
          if (isCompanionTabVisible("browser") && savedUrl !== currentIframeSrc) {
            loadBrowserUrl(savedUrl);
          } else if (savedUrl !== currentIframeSrc && frame) {
            clearBrowserLoadTimer();
            browserLoadSeq += 1;
            browserBannerDismissed = false;
            frame.removeAttribute("src");
            frame.classList.add("is-hidden");
            if (empty) empty.classList.remove("is-hidden");
            const banner = $("companion-browser-status");
            if (banner) banner.classList.add("is-hidden");
          }
        } else {
          resetBrowserIframe();
        }

        if (isCompanionOpen()) {
          refreshCompanionTabIfVisible(activeTab);
          if (splitMode) refreshCompanionTabIfVisible(secondaryTab);
        }
        notifyTerminalVisibility();
      } else if (nextSid) {
        openedTabs = [];
        activeTab = "start";
        splitMode = false;
        secondaryTab = "files";
        resetBrowserIframe();
        syncSplitUi();
        if (isCompanionOpen()) {
          refreshCompanionTabIfVisible(activeTab);
        }
        notifyTerminalVisibility();
      }
    } finally {
      restoringSession = false;
    }
    if (typeof UI.restoreCompanionWorkspaceForSession === "function") {
      UI.restoreCompanionWorkspaceForSession(nextSid);
    }
  }

  function setCompanionOpen(open, tabName, opts) {
    const side = $("companion-sidebar");
    if (!side) return;
    const isOpen = Boolean(open);
    side.classList.toggle("is-collapsed", !isOpen);
    side.inert = !isOpen;
    if (!isOpen) {
      side.classList.remove("is-fullscreen");
      syncFullscreenButton(false);
    }
    syncToggleButtons(isOpen);
    if (isOpen) {
      if (window.innerWidth <= 1160 && typeof UI.setSidebarCollapsed === "function") {
        UI.setSidebarCollapsed(true);
      }
      if (tabName) {
        setCompanionTab(tabName, opts);
      } else {
        if (activeTab !== "start" && !hasOpenedTab(activeTab)) {
          activeTab = "start";
        }
        setCompanionTab(activeTab);
      }
      if (splitMode) {
        refreshCompanionTabIfVisible(secondaryTab);
      }
    } else {
      saveCurrentSessionState();
      notifyTerminalVisibility();
    }
  }

  function toggleCompanionSidebar(tabName) {
    if (tabName && isCompanionOpen() && activeTab !== tabName) {
      setCompanionTab(tabName);
      return;
    }
    setCompanionOpen(!isCompanionOpen(), tabName);
  }

  async function refreshCompanionPlugins() {
    const list = $("companion-plugins-list");
    if (!list) return;
    const mySeq = ++pluginsLoadSeq;
    try {
      const ov = await API.listExtensions();
      if (mySeq !== pluginsLoadSeq) return;
      const exts = Array.isArray(ov && ov.extensions) ? ov.extensions : [];
      list.replaceChildren();
      if (!exts.length) {
        list.appendChild(
          el("div", {
            className: "empty-hint",
            text: "暂未安装扩展插件，可点上方「安装示例」或打开「完整管理」。",
          })
        );
        return;
      }

      for (const ext of exts) {
        const isIsolated = ext.health === "incompatible" || ext.health === "degraded";
        const healthCls =
          ext.health === "healthy" || ext.health === "ok"
            ? "badge-emerald"
            : isIsolated
              ? "badge-rose"
              : "badge-subtle";
        const mcpBadge =
          ext.mcp_servers_count > 0
            ? el("span", {
                className: `badge ${ext.mcp_runtime_status === "running" ? "badge-emerald" : "badge-amber"}`,
                text: `MCP ${ext.mcp_runtime_status || "stopped"} (${ext.mcp_tools_count || 0})`,
              })
            : null;

        const toggleBtn = el("button", {
          type: "button",
          className: "btn btn-ghost btn-xs",
          text: ext.enabled ? "停用" : "启用",
        });
        toggleBtn.addEventListener("click", async () => {
          toggleBtn.disabled = true;
          try {
            await API.toggleExtension(ext.id, {
              enabled: !ext.enabled,
              timestamp_ms: Date.now(),
            });
            await refreshCompanionPlugins();
            if (typeof UI.refreshExtensions === "function") UI.refreshExtensions();
            showToast(`已${ext.enabled ? "停用" : "启用"}插件 ${ext.name || ext.id}`);
          } catch (err) {
            showToast(`切换插件失败: ${err.message}`, true);
            toggleBtn.disabled = false;
          }
        });

        const restartBtn = el("button", {
          type: "button",
          className: "btn btn-ghost btn-xs",
          text: "重启",
        });
        restartBtn.addEventListener("click", async () => {
          restartBtn.disabled = true;
          try {
            await API.restartExtension(ext.id);
            await refreshCompanionPlugins();
            showToast(`已重启插件 ${ext.name || ext.id}`);
          } catch (err) {
            showToast(`重启失败: ${err.message}`, true);
            restartBtn.disabled = false;
          }
        });

        const tools = Array.isArray(ext.tools) ? ext.tools : [];
        const skills = Array.isArray(ext.skills) ? ext.skills : [];
        const detailItems = [
          ...tools.map((t) => `tool: ${t.name || t}`),
          ...skills.map((s) => `skill: ${s.name || s}`),
        ];

        const detailsNode = detailItems.length
          ? el("details", { className: "companion-ext-details" }, [
              el("summary", { text: `能力 (${detailItems.length})` }),
              el(
                "div",
                { className: "companion-ext-caps mono" },
                detailItems.map((d) => el("div", { text: d }))
              ),
            ])
          : null;

        list.appendChild(
          el("article", { className: `companion-card${isIsolated ? " is-isolated" : ""}` }, [
            el("div", { className: "companion-card-head" }, [
              el("span", { className: "companion-card-title truncate", text: ext.name || ext.id }),
              el("span", { className: `badge ${healthCls}`, text: ext.health || "unknown" }),
            ]),
            el("div", { className: "companion-card-meta mono" }, [
              el("span", { text: `v${ext.version || "0.0.0"}` }),
              mcpBadge,
            ]),
            ext.diagnostic
              ? el("div", { className: "companion-card-desc", text: String(ext.diagnostic) })
              : null,
            detailsNode,
            el("div", { className: "companion-card-actions" }, [toggleBtn, restartBtn]),
          ])
        );
      }
    } catch (err) {
      if (mySeq !== pluginsLoadSeq) return;
      list.replaceChildren(
        el("div", { className: "empty-hint", text: `读取插件失败: ${err.message}` })
      );
    }
  }

  function updateWaitingBadge(totalCount) {
    for (const id of ["companion-waiting-badge", "companion-start-waiting-badge"]) {
      const badge = $(id);
      if (!badge) continue;
      badge.textContent = String(totalCount);
      badge.classList.toggle("is-hidden", totalCount <= 0);
    }
  }

  function renderWaitingApprovals(container) {
    if (!container) return 0;
    const entries = Array.from(state.pendingApprovals.values());
    container.replaceChildren();
    if (!entries.length) {
      container.appendChild(el("div", { className: "empty-hint", text: "暂无待确认操作。" }));
      return 0;
    }
    for (const appr of entries) {
      const title =
        typeof UI.friendlyApprovalTitle === "function"
          ? UI.friendlyApprovalTitle(appr)
          : appr.call.tool_name;
      const locateBtn = el("button", { type: "button", className: "btn btn-ghost btn-xs", text: "定位" });
      locateBtn.addEventListener("click", () => {
        if (typeof UI.setInspectorOpen === "function") UI.setInspectorOpen(false);
        const rec = state.approvalCards.get(appr.approval_id);
        if (rec && rec.card) {
          rec.card.scrollIntoView({ behavior: "smooth", block: "center" });
          rec.card.classList.add("is-hotkey-target");
        }
      });
      const allowBtn = el("button", { type: "button", className: "btn btn-primary btn-xs", text: "允许一次" });
      allowBtn.addEventListener("click", () => {
        const rec = state.approvalCards.get(appr.approval_id);
        if (rec && typeof rec.resolve === "function") rec.resolve(true, "once");
      });
      const denyBtn = el("button", { type: "button", className: "btn btn-ghost btn-xs", text: "拒绝" });
      denyBtn.addEventListener("click", () => {
        const rec = state.approvalCards.get(appr.approval_id);
        if (rec && typeof rec.resolve === "function") rec.resolve(false, "once");
      });
      container.appendChild(
        el("article", { className: "companion-card is-waiting" }, [
          el("div", { className: "companion-card-head" }, [
            el("span", { className: "companion-card-title", text: title }),
            el("span", { className: "badge badge-amber", text: "待审" }),
          ]),
          el("div", { className: "companion-card-actions" }, [locateBtn, allowBtn, denyBtn]),
        ])
      );
    }
    return entries.length;
  }

  async function renderWaitingBgProcesses(container, isStale) {
    if (!container) return 0;
    const reqSid = state.activeSessionId;
    if (!reqSid) {
      container.replaceChildren(el("div", { className: "empty-hint", text: "当前无活跃会话。" }));
      return 0;
    }
    try {
      const procs = await API.listBgProcesses(reqSid);
      if (typeof isStale === "function" && isStale()) return 0;
      if (state.activeSessionId !== reqSid) return 0;
      const list = Array.isArray(procs) ? procs : Array.isArray(procs && procs.processes) ? procs.processes : [];
      container.replaceChildren();
      if (!list.length) {
        container.appendChild(el("div", { className: "empty-hint", text: "当前会话无运行中的后台进程。" }));
        return 0;
      }
      let activeCount = 0;
      for (const p of list) {
        const id = p.proc_id || p.id || "proc";
        const status = String(p.status || p.state || "running");
        const isRunning = status === "running" || status === "starting";
        if (isRunning) activeCount += 1;
        const stopBtn = isRunning
          ? el("button", { type: "button", className: "btn btn-ghost btn-xs", text: "停止" })
          : null;
        if (stopBtn) {
          stopBtn.addEventListener("click", async () => {
            stopBtn.disabled = true;
            try {
              await API.stopBgProcess(reqSid, id);
              showToast(`已停止后台进程 ${id}`);
              await refreshCompanionWaiting();
            } catch (err) {
              showToast(`停止进程失败: ${err.message}`, true);
              stopBtn.disabled = false;
            }
          });
        }
        container.appendChild(
          el("article", { className: "companion-card" }, [
            el("div", { className: "companion-card-head" }, [
              el("span", { className: "companion-card-title mono truncate", text: p.command || id }),
              el("span", {
                className: `badge ${isRunning ? "badge-cyan" : "badge-subtle"}`,
                text: status,
              }),
            ]),
            stopBtn ? el("div", { className: "companion-card-actions" }, [stopBtn]) : null,
          ])
        );
      }
      return activeCount;
    } catch {
      if (typeof isStale === "function" && isStale()) return 0;
      if (state.activeSessionId !== reqSid) return 0;
      container.replaceChildren(el("div", { className: "empty-hint", text: "当前会话无运行中的后台进程。" }));
      return 0;
    }
  }

  async function renderWaitingEngineJobs(container, isStale) {
    if (!container) return 0;
    try {
      const ov = await API.getEngineOverview();
      if (typeof isStale === "function" && isStale()) return 0;
      container.replaceChildren();
      if (!ov || !ov.available || !ov.status) {
        container.appendChild(
          el("div", {
            className: "empty-hint",
            text: "未连接算力池（:4771）；单机对话与本地工具可用，启动 :4771 后自动同步全池子智能体与异步任务。",
          })
        );
        return 0;
      }
      const jobsPayload = ov.jobs;
      const activeJobs = Array.isArray(jobsPayload && jobsPayload.active)
        ? jobsPayload.active
        : Array.isArray(jobsPayload && jobsPayload.jobs)
          ? jobsPayload.jobs.filter((j) => j.status === "running" || j.status === "queued")
          : [];
      const missions = Array.isArray(ov.missions) ? ov.missions : [];
      const activeMissions = missions.filter(
        (m) =>
          m.state === "running" ||
          m.state === "queued" ||
          m.state === "needs_action" ||
          Boolean(m.needs_action_reason)
      );
      const workers = Array.isArray(ov.swarm && ov.swarm.workers) ? ov.swarm.workers : [];
      const needsHumanWorkers = workers.filter((w) => w.state === "needs_human");

      if (!activeJobs.length && !needsHumanWorkers.length && !activeMissions.length) {
        container.appendChild(
          el("div", { className: "empty-hint", text: "当前无排队或等待人工的异步任务。" })
        );
        return 0;
      }
      for (const m of activeMissions) {
        const needsAction = m.state === "needs_action" || Boolean(m.needs_action_reason);
        const ownerSid = m && m.session_id ? String(m.session_id).trim() : "";
        const scopeTag = ownerSid && ownerSid === state.activeSessionId ? "本会话" : "全池";
        container.appendChild(
          el("article", { className: `companion-card${needsAction ? " is-waiting" : ""}` }, [
            el("div", { className: "companion-card-head" }, [
              el("span", {
                className: "companion-card-title mono truncate",
                text: `[${scopeTag}] mission:${m.mission_id || "unknown"}`,
              }),
              el("span", {
                className: `badge ${needsAction ? "badge-amber" : "badge-cyan"}`,
                text: needsAction ? "需要澄清/确认" : String(m.state || "running"),
              }),
            ]),
            m.needs_action_reason
              ? el("div", { className: "companion-card-desc", text: String(m.needs_action_reason) })
              : null,
          ])
        );
      }
      for (const w of needsHumanWorkers) {
        const ownerSid = w && w.session_id ? String(w.session_id).trim() : "";
        const scopeTag = ownerSid && ownerSid === state.activeSessionId ? "本会话" : "全池";
        container.appendChild(
          el("article", { className: "companion-card is-waiting" }, [
            el("div", { className: "companion-card-head" }, [
              el("span", {
                className: "companion-card-title mono truncate",
                text: `[${scopeTag}] ${w.worker_id || w.id || "worker"}`,
              }),
              el("span", { className: "badge badge-amber", text: "待人工" }),
            ]),
            w.reason ? el("div", { className: "companion-card-desc", text: String(w.reason) }) : null,
          ])
        );
      }
      for (const j of activeJobs.slice(0, 8)) {
        const id = j.jobId || j.job_id || j.id || "job";
        const st = String(j.status || j.state || "running");
        const ownerSid = j && (j.session_id || j.sessionId) ? String(j.session_id || j.sessionId).trim() : "";
        const scopeTag = ownerSid && ownerSid === state.activeSessionId ? "本会话" : "全池";
        container.appendChild(
          el("article", { className: "companion-card" }, [
            el("div", { className: "companion-card-head" }, [
              el("span", { className: "companion-card-title mono truncate", text: `[${scopeTag}] ${id}` }),
              el("span", { className: "badge badge-cyan", text: st }),
            ]),
          ])
        );
      }
      return activeJobs.length + needsHumanWorkers.length + activeMissions.length;
    } catch {
      if (typeof isStale === "function" && isStale()) return 0;
      container.replaceChildren(
        el("div", { className: "empty-hint", text: "独立单机模式（未连接 :4771 算力池）。" })
      );
      return 0;
    }
  }

  async function refreshCompanionWaiting() {
    const mySeq = ++waitingLoadSeq;
    const isStale = () => mySeq !== waitingLoadSeq;
    const apprCount = renderWaitingApprovals($("companion-waiting-approvals"));
    const [bgCount, jobCount] = await Promise.all([
      renderWaitingBgProcesses($("companion-waiting-bg"), isStale),
      renderWaitingEngineJobs($("companion-waiting-jobs"), isStale),
    ]);
    if (isStale()) return;
    updateWaitingBadge(apprCount + bgCount + jobCount);
  }

  function bindCompanionSidebarEvents() {
    try {
      const savedOpenedRaw = localStorage.getItem(OPENED_TABS_STORAGE_KEY);
      if (savedOpenedRaw) {
        openedTabs = normalizeOpenedTabs(JSON.parse(savedOpenedRaw));
      }
      const savedTab = localStorage.getItem(TAB_STORAGE_KEY);
      if (savedTab && VALID_TABS.has(savedTab)) {
        activeTab = savedTab === "start" || hasOpenedTab(savedTab) ? savedTab : "start";
      }
      const savedSplit = localStorage.getItem(SPLIT_STORAGE_KEY);
      if (savedSplit === "1") splitMode = true;
      const savedSec = localStorage.getItem(SECONDARY_TAB_STORAGE_KEY);
      secondaryTab = normalizeSecondaryTab(activeTab, savedSec);
      if (splitMode && secondaryTab !== "start" && !hasOpenedTab(secondaryTab)) {
        splitMode = false;
      }
    } catch {
      // Ignore storage errors.
    }

    document.querySelectorAll(".companion-tab[data-companion-tab]").forEach((btn) => {
      if (btn.title) btn.dataset.defaultTitle = btn.title;
    });

    ensureSplitControls();
    syncSplitUi();

    const side = $("companion-sidebar");
    const resizer = $("companion-resizer");
    if (side && resizer) {
      const applyWidth = (px) => {
        const maxW = Math.max(MIN_WIDTH, Math.floor(window.innerWidth * 0.68));
        const clamped = Math.max(MIN_WIDTH, Math.min(maxW, Math.round(px)));
        side.style.setProperty("--companion-w", `${clamped}px`);
        return clamped;
      };
      try {
        const savedW = Number(localStorage.getItem(WIDTH_STORAGE_KEY));
        if (Number.isFinite(savedW) && savedW >= MIN_WIDTH) applyWidth(savedW);
      } catch {
        // Ignore storage errors.
      }
      let dragging = false;
      resizer.addEventListener("pointerdown", (e) => {
        dragging = true;
        side.classList.add("is-resizing");
        if (resizer.setPointerCapture) resizer.setPointerCapture(e.pointerId);
        e.preventDefault();
      });
      resizer.addEventListener("pointermove", (e) => {
        if (!dragging) return;
        applyWidth(window.innerWidth - e.clientX);
      });
      const stopDrag = (e) => {
        if (!dragging) return;
        dragging = false;
        side.classList.remove("is-resizing");
        if (resizer.releasePointerCapture && e && e.pointerId !== undefined) {
          try { resizer.releasePointerCapture(e.pointerId); } catch {}
        }
        try {
          localStorage.setItem(WIDTH_STORAGE_KEY, String(Math.round(side.getBoundingClientRect().width)));
        } catch {}
      };
      resizer.addEventListener("pointerup", stopDrag);
      resizer.addEventListener("pointercancel", stopDrag);
      resizer.addEventListener("keydown", (e) => {
        if (e.key === "ArrowLeft" || e.key === "ArrowRight") {
          e.preventDefault();
          const cur = side.getBoundingClientRect().width;
          const next = applyWidth(cur + (e.key === "ArrowLeft" ? 28 : -28));
          try { localStorage.setItem(WIDTH_STORAGE_KEY, String(next)); } catch {}
        }
      });
    }

    document.querySelectorAll(".companion-tab[data-companion-tab]").forEach((btn) => {
      btn.addEventListener("click", () => setCompanionTab(btn.dataset.companionTab));
      btn.addEventListener("auxclick", (e) => {
        if (e.button === 1 && SUBPAGE_TABS.has(btn.dataset.companionTab)) {
          e.preventDefault();
          closeCompanionTab(btn.dataset.companionTab);
        }
      });
    });

    document.querySelectorAll("[data-close-companion-tab]").forEach((btn) => {
      btn.addEventListener("click", (e) => {
        e.stopPropagation();
        closeCompanionTab(btn.dataset.closeCompanionTab);
      });
    });

    const tablist = $("companion-tabs");
    if (tablist) {
      tablist.addEventListener("keydown", (e) => {
        if (!["ArrowLeft", "ArrowRight", "Home", "End"].includes(e.key)) return;
        const visibleTabs = Array.from(
          tablist.querySelectorAll('.companion-tab[role="tab"]')
        ).filter((btn) => {
          const item = btn.closest(".companion-tab-item");
          return !item || (!item.hidden && !item.classList.contains("is-hidden"));
        });
        if (visibleTabs.length < 2) return;
        const curIdx = visibleTabs.indexOf(document.activeElement);
        if (curIdx < 0) return;
        e.preventDefault();
        let nextIdx = curIdx;
        if (e.key === "ArrowRight") nextIdx = (curIdx + 1) % visibleTabs.length;
        else if (e.key === "ArrowLeft") nextIdx = (curIdx - 1 + visibleTabs.length) % visibleTabs.length;
        else if (e.key === "Home") nextIdx = 0;
        else if (e.key === "End") nextIdx = visibleTabs.length - 1;
        visibleTabs[nextIdx].focus();
      });
    }

    document.querySelectorAll("#companion-pane-start [data-launcher-action]").forEach((btn) => {
      btn.addEventListener("click", () => handleLauncherAction(btn.dataset.launcherAction));
    });

    const moreToggleBtn = $("btn-companion-launcher-more");
    const moreGrid = $("companion-launcher-more-grid");
    const moreLabel = $("companion-launcher-more-label");
    if (moreToggleBtn && moreGrid) {
      const LAUNCHER_MORE_STORAGE_KEY = "soma.companionLauncherMoreExpanded";
      const applyLauncherMoreExpanded = (expanded) => {
        const flag = Boolean(expanded);
        moreGrid.classList.toggle("is-hidden", !flag);
        moreGrid.hidden = !flag;
        moreToggleBtn.setAttribute("aria-expanded", String(flag));
        if (moreLabel) moreLabel.textContent = flag ? "收起更多" : "更多";
      };
      let savedMoreExpanded = false;
      try {
        savedMoreExpanded = localStorage.getItem(LAUNCHER_MORE_STORAGE_KEY) === "true";
      } catch {}
      applyLauncherMoreExpanded(savedMoreExpanded);
      moreToggleBtn.addEventListener("click", () => {
        const nextExpanded = moreGrid.classList.contains("is-hidden");
        applyLauncherMoreExpanded(nextExpanded);
        try {
          localStorage.setItem(LAUNCHER_MORE_STORAGE_KEY, String(nextExpanded));
        } catch {}
      });
    }

    const closeBtn = $("btn-close-companion");
    if (closeBtn) closeBtn.addEventListener("click", () => setCompanionOpen(false));

    const fullscreenBtn = $("btn-companion-fullscreen");
    if (fullscreenBtn) fullscreenBtn.addEventListener("click", toggleCompanionFullscreen);

    const headerEl = side ? side.querySelector(".companion-header") : null;
    if (headerEl) {
      headerEl.addEventListener("dblclick", (e) => {
        if (e.target && e.target.closest("button, input, a")) return;
        toggleCompanionFullscreen();
      });
    }

    const urlInput = $("companion-browser-url");
    if (urlInput) {
      try {
        const lastUrl = localStorage.getItem(URL_STORAGE_KEY);
        if (lastUrl) {
          const validated = normalizePreviewUrl(lastUrl, { silent: true });
          if (validated) {
            currentBrowserUrl = validated;
            urlInput.value = validated;
          } else {
            localStorage.removeItem(URL_STORAGE_KEY);
          }
        }
      } catch {}
    }

    const previewFrame = $("companion-browser-frame");
    if (previewFrame) {
      previewFrame.addEventListener("load", () => {
        if (!currentBrowserUrl) return;
        clearBrowserLoadTimer();
        if (!browserBannerDismissed) {
          showBrowserBanner(
            "info",
            "若页面显示空白或提示拒绝连接，通常因目标站点禁止 iframe 嵌入，可一键外部打开。"
          );
        }
      });
      previewFrame.addEventListener("error", () => {
        if (!currentBrowserUrl) return;
        clearBrowserLoadTimer();
        browserBannerDismissed = false;
        showBrowserBanner(
          "error",
          "无法内嵌加载该页面（可能服务未启动或外站禁止嵌入）。"
        );
        showToast("页面无法内嵌加载，可点右上角 ↗ 在外部浏览器打开", true);
      });
    }

    const browserForm = $("companion-browser-form");
    if (browserForm && urlInput) {
      browserForm.addEventListener("submit", (e) => {
        e.preventDefault();
        loadBrowserUrl(urlInput.value);
      });
    }

    document.querySelectorAll("#companion-quick-urls [data-browser-url]").forEach((chip) => {
      chip.addEventListener("click", () => loadBrowserUrl(chip.dataset.browserUrl));
    });

    const reloadBtn = $("btn-browser-reload");
    if (reloadBtn) {
      reloadBtn.addEventListener("click", () => {
        if (currentBrowserUrl) loadBrowserUrl(currentBrowserUrl);
        else if (urlInput && urlInput.value.trim()) loadBrowserUrl(urlInput.value);
      });
    }

    const extBtn = $("btn-browser-external");
    if (extBtn) {
      extBtn.addEventListener("click", () => {
        const target = currentBrowserUrl || normalizePreviewUrl(urlInput && urlInput.value);
        if (!target) {
          if (lastNormalizeError !== "same_origin") {
            showToast("请先输入有效的预览网址", true);
          }
          return;
        }
        window.open(target, "_blank", "noopener,noreferrer");
      });
    }

    const reloadPluginsBtn = $("btn-companion-reload-plugins");
    if (reloadPluginsBtn) {
      reloadPluginsBtn.addEventListener("click", async () => {
        reloadPluginsBtn.disabled = true;
        try {
          await API.reloadExtensions();
          await refreshCompanionPlugins();
          if (typeof UI.refreshExtensions === "function") UI.refreshExtensions();
          showToast("已重载插件清单");
        } catch (err) {
          showToast(`重载插件失败: ${err.message}`, true);
        } finally {
          reloadPluginsBtn.disabled = false;
        }
      });
    }

    const samplePluginBtn = $("btn-companion-sample-plugin");
    if (samplePluginBtn) {
      samplePluginBtn.addEventListener("click", async () => {
        try {
          await UI.installSampleExtension();
          await refreshCompanionPlugins();
        } catch (err) {
          showToast(err.message, true);
        }
      });
    }

    const managePluginsBtn = $("btn-companion-manage-plugins");
    if (managePluginsBtn) {
      managePluginsBtn.addEventListener("click", () => {
        if (typeof UI.setInspectorOpen === "function") UI.setInspectorOpen(true, "extensions");
      });
    }

    const refreshWaitBtn = $("btn-companion-refresh-waiting");
    if (refreshWaitBtn) refreshWaitBtn.addEventListener("click", () => refreshCompanionWaiting());

    const liveCapsuleBtn = $("companion-live-capsule");
    if (liveCapsuleBtn) {
      liveCapsuleBtn.addEventListener("click", () => {
        const target = liveCapsuleBtn.dataset.targetTab || "subagents";
        setCompanionOpen(true);
        setCompanionTab(target, { source: "user" });
      });
    }

    if (typeof UI.bindCompanionWorkspaceEvents === "function") {
      UI.bindCompanionWorkspaceEvents();
    }
    if (typeof UI.bindCompanionTerminalEvents === "function") {
      UI.bindCompanionTerminalEvents();
    }

    // Keep sidebar closed initially without stealing focus.
    setCompanionOpen(false);
  }

  function syncCompanionLiveCapsule(snapshot) {
    const wrap = $("companion-live-wrap");
    const btn = $("companion-live-capsule");
    const titleEl = $("companion-live-title");
    const fillEl = $("companion-live-fill");
    const badgeEl = $("companion-live-badge");
    const roleEl = $("companion-live-role");
    if (!wrap || !btn) return;

    const activeSid = String(state.activeSessionId || "").trim();
    const pendingCount = state.pendingApprovals
      ? Array.from(state.pendingApprovals.values()).filter(
          (a) => !a || !a.session_id || String(a.session_id).trim() === activeSid
        ).length
      : 0;
    const poolValid =
      Boolean(snapshot && typeof snapshot === "object" && snapshot.valid !== false) &&
      state.engineAvailable !== false;
    const workers = poolValid && Array.isArray(snapshot.workers) ? snapshot.workers : [];
    const runningCount = poolValid
      ? typeof snapshot.runningCount === "number"
        ? snapshot.runningCount
        : workers.filter((w) => w && w.state === "running").length
      : 0;
    const completedCount = poolValid
      ? typeof snapshot.completedCount === "number"
        ? snapshot.completedCount
        : workers.filter((w) => w && w.state === "completed").length
      : 0;
    const needsHuman = poolValid
      ? typeof snapshot.needsHumanCount === "number"
        ? snapshot.needsHumanCount
        : workers.filter((w) => w && w.state === "needs_human").length
      : 0;

    const totalActive = runningCount + pendingCount + needsHuman;
    if (typeof UI.updateChatTaskSummaryBar === "function") {
      UI.updateChatTaskSummaryBar(poolValid ? snapshot : null);
    }
    if (totalActive <= 0 && !state.turnRunning) {
      wrap.classList.add("is-hidden");
      return;
    }

    wrap.classList.remove("is-hidden");
    btn.classList.toggle("is-warn", pendingCount > 0 || needsHuman > 0);
    btn.classList.toggle("is-ok", totalActive === 0 && !state.turnRunning);

    if (pendingCount > 0) {
      btn.dataset.targetTab = "waiting";
      if (titleEl) titleEl.textContent = "等待你确认（当前会话）";
      if (badgeEl) badgeEl.textContent = String(pendingCount);
      if (roleEl) roleEl.textContent = `${pendingCount} 项待审批`;
      if (fillEl) fillEl.style.width = "100%";
    } else if (needsHuman > 0) {
      btn.dataset.targetTab = "waiting";
      if (titleEl) titleEl.textContent = "全池等待人工确认";
      if (badgeEl) badgeEl.textContent = String(needsHuman);
      if (roleEl) roleEl.textContent = `全池 ${needsHuman} 项待处理`;
      if (fillEl) fillEl.style.width = "100%";
    } else if (state.turnRunning) {
      btn.dataset.targetTab = "waiting";
      if (titleEl) titleEl.textContent = "当前会话执行中";
      if (badgeEl) badgeEl.textContent = "…";
      if (roleEl) roleEl.textContent = "本地回合正在生成回复";
      if (fillEl) fillEl.style.width = "65%";
    } else if (runningCount > 0) {
      const denom = Math.max(1, workers.length || runningCount);
      const pct = Math.max(12, Math.round((completedCount / denom) * 100));
      btn.dataset.targetTab = "subagents";
      if (titleEl) titleEl.textContent = "全池并行协作中";
      if (badgeEl) badgeEl.textContent = `${pct}%`;
      if (roleEl) roleEl.textContent = `全池 ${runningCount} 个运行中`;
      if (fillEl) fillEl.style.width = `${pct}%`;
    }
  }

  Object.assign(UI, {
    isCompanionOpen,
    isCompanionFullscreen,
    isCompanionSplit,
    isCompanionTabVisible,
    setCompanionFullscreen,
    toggleCompanionFullscreen,
    setCompanionSplit,
    setCompanionSecondaryTab,
    isLoopbackPreviewUrl,
    setCompanionTab,
    registerAiCompanionTab,
    closeCompanionTab,
    getOpenedCompanionTabs,
    handleLauncherAction,
    setCompanionOpen,
    toggleCompanionSidebar,
    openSubagentInCompanion,
    openFilesInCompanion,
    openUrlInCompanion,
    syncCompanionForSession,
    syncCompanionLiveCapsule,
    refreshCompanionPlugins,
    refreshCompanionWaiting,
    bindCompanionSidebarEvents,
  });
})();
