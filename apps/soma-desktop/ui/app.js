(() => {
  "use strict";

  const API = window.SomaAPI;
  const CLIENT_ID = "soma-desktop-ui";
  const MAX_DOM_CARDS = 80;
  const ALLOWED_THEME_TOKENS = [
    "--accent",
    "--accent-soft",
    "--accent-ink",
    "--bg-canvas",
    "--bg-rail",
    "--bg-surface",
    "--bg-user-bubble",
  ];
  const WINDOW_ID =
    window.crypto && typeof window.crypto.randomUUID === "function"
      ? window.crypto.randomUUID()
      : `win-${Date.now()}-${Math.random().toString(16).slice(2, 10)}`;
  let windowClosedSent = false;

  function sendWindowHeartbeat() {
    fetch("/desktop/heartbeat", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ window_id: WINDOW_ID }),
      keepalive: true,
    }).catch(() => {});
  }

  function notifyWindowClosed() {
    if (windowClosedSent) return;
    windowClosedSent = true;
    const payload = JSON.stringify({ window_id: WINDOW_ID });
    if (navigator.sendBeacon) {
      const blob = new Blob([payload], { type: "application/json" });
      if (navigator.sendBeacon("/desktop/window-closed", blob)) return;
    }
    fetch("/desktop/window-closed", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: payload,
      keepalive: true,
    }).catch(() => {});
  }

  const state = {
    meta: null,
    gateway: null,
    sessions: [],
    activeSessionId: null,
    activeDetail: null,
    viewMode: "studio",
    studioIntent: "chat",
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
    pendingApprovals: new Map(),
    approvalCards: new Map(),
    hasConversation: false,
    activeThemeTokens: {},
    activeRoutingHints: [],
    stagedAttachments: [],
    pendingRewindCheckpointId: null,
    pendingFirstMessage: null,
    allowDryRunWithoutGateway: false,
    engineAvailable: false,
    engineTimer: null,
    toastTimer: null,
  };

  function el(tag, attrs, children) {
    const node = document.createElement(tag);
    if (attrs) {
      for (const [k, v] of Object.entries(attrs)) {
        if (k === "className") node.className = v;
        else if (k === "text") node.textContent = String(v);
        else if (k.startsWith("data-")) node.setAttribute(k, String(v));
        else node[k] = v;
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
    const count = $("event-stream").children.length;
    cap.textContent = `DOM: ${count}/${MAX_DOM_CARDS} · O(1)`;
  }

  function appendInlineRich(target, text) {
    const pattern = /(`[^`]+`|\*\*[^*]+\*\*)/g;
    let lastIdx = 0;
    let m;
    while ((m = pattern.exec(text)) !== null) {
      if (m.index > lastIdx) {
        target.appendChild(document.createTextNode(text.slice(lastIdx, m.index)));
      }
      const token = m[0];
      if (token.startsWith("`")) {
        target.appendChild(el("code", { className: "rich-inline-code", text: token.slice(1, -1) }));
      } else {
        target.appendChild(el("strong", { text: token.slice(2, -2) }));
      }
      lastIdx = pattern.lastIndex;
    }
    if (lastIdx < text.length) {
      target.appendChild(document.createTextNode(text.slice(lastIdx)));
    }
  }

  function buildCodeBlock(lang, codeText) {
    const copyBtn = el("button", { type: "button", className: "btn btn-ghost btn-xs", text: "Copy" });
    copyBtn.addEventListener("click", async () => {
      try {
        await navigator.clipboard.writeText(codeText);
        showToast("已复制代码块");
      } catch {
        showToast("复制失败", true);
      }
    });
    const isDiff =
      lang.toLowerCase() === "diff" ||
      codeText.split("\n").some((l) => l.startsWith("@@ ") || l.startsWith("+++ ") || l.startsWith("--- "));
    const pre = el("pre", { className: "code-block-pre" });
    if (isDiff) {
      for (const line of codeText.split("\n")) {
        const cls = line.startsWith("+")
          ? "diff-line diff-add"
          : line.startsWith("-")
            ? "diff-line diff-del"
            : line.startsWith("@@")
              ? "diff-line diff-hunk"
              : "diff-line";
        pre.appendChild(el("span", { className: cls, text: line }));
      }
    } else {
      pre.textContent = codeText;
    }
    return el("div", { className: "code-block-wrap" }, [
      el("div", { className: "code-block-head" }, [
        el("span", { text: lang || (isDiff ? "diff" : "code") }),
        copyBtn,
      ]),
      pre,
    ]);
  }

  function renderRichText(container, text) {
    container.replaceChildren();
    const raw = String(text || "");
    const fence = /```([a-zA-Z0-9_-]*)\n([\s\S]*?)```/g;
    let last = 0;
    let m;
    while ((m = fence.exec(raw)) !== null) {
      if (m.index > last) renderPlainBlocks(container, raw.slice(last, m.index));
      container.appendChild(buildCodeBlock(m[1] || "", m[2].replace(/\n$/, "")));
      last = fence.lastIndex;
    }
    if (last < raw.length) renderPlainBlocks(container, raw.slice(last));
  }

  function renderPlainBlocks(container, text) {
    for (const line of text.split("\n")) {
      if (!line.trim()) continue;
      if (line.startsWith("#")) {
        const cleaned = line.replace(/^#+\s*/, "");
        container.appendChild(el("div", { className: "rich-heading", text: cleaned }));
      } else {
        const p = el("p", { className: "rich-p" });
        appendInlineRich(p, line);
        container.appendChild(p);
      }
    }
  }

  function buildFeedCard(item) {
    const metaItems = item.metaItems || [];
    const bodyNode = el("div", { className: "feed-body" });
    if (item.rich !== false && state.viewMode !== "geek_tui") {
      renderRichText(bodyNode, item.body);
    } else {
      bodyNode.textContent = String(item.body || "");
    }
    const techNode = metaItems.length
      ? el("details", { className: "tech-details" }, [
          el("summary", { text: "查看技术详情" }),
          el(
            "div",
            { className: "tech-details-body" },
            metaItems.map((m) => el("span", { text: m }))
          ),
        ])
      : null;
    const classes = `feed-card kind-${item.kind}${item.isTechLog ? " is-tech-log" : ""}`;
    return el("article", { className: classes }, [
      el("div", { className: "feed-head" }, [
        el("span", { className: "feed-title", text: item.title }),
        el("span", { className: "feed-time", text: item.time }),
      ]),
      bodyNode,
      techNode,
    ]);
  }

  function appendFeed(kind, title, body, metaItems, rich, isTechLog) {
    const item = {
      kind,
      title,
      body,
      metaItems: metaItems || [],
      time: nowTime(),
      rich: rich !== false,
      isTechLog: Boolean(isTechLog),
    };
    if (!item.isTechLog) {
      const wasEmpty = !state.hasConversation;
      state.hasConversation = true;
      syncWelcomeVisibility(wasEmpty);
    }
    state.feedItems.push(item);
    const stream = $("event-stream");
    const card = buildFeedCard(item);
    stream.appendChild(card);
    while (stream.children.length > MAX_DOM_CARDS) {
      stream.removeChild(stream.firstElementChild);
      if (state.feedItems.length > MAX_DOM_CARDS) state.feedItems.shift();
    }
    stream.scrollTop = stream.scrollHeight;
    updateDomCap();
    return card;
  }

  function updatePagingBar() {
    const bar = $("stream-paging-bar");
    const info = $("paging-info");
    if (!bar || !info) return;
    if (state.hasMore) {
      bar.classList.remove("is-hidden");
      info.textContent = `total=${state.totalRecords} · oldest_seq=${state.oldestSeq ?? "-"}`;
    } else {
      bar.classList.add("is-hidden");
      info.textContent = "";
    }
  }

  function recordToFeedItem(rec) {
    const ev = rec.event || {};
    if (ev.type === "turn_appended") {
      const segText = (ev.segments || []).map((s) => `[${s.kind}] ${s.content}`).join("\n");
      return {
        kind: "turn",
        title: `SEQ ${rec.seq} · TURN #${ev.turn_index}`,
        body: segText,
        metaItems: [`sha256=${shortHash(rec.record_sha256)}`],
        time: nowTime(),
        rich: true,
      };
    }
    if (ev.type === "watermark_confirmed" && ev.watermark) {
      return {
        kind: "plan",
        title: `SEQ ${rec.seq} · WATERMARK`,
        body: `Confirmed watermark at turn #${ev.watermark.turn_index}`,
        metaItems: [`prefix=${shortHash(ev.watermark.prefix_sha256)}`],
        time: nowTime(),
        rich: false,
      };
    }
    return null;
  }

  function resetFeed(detail, page, animate) {
    state.feedItems = [];
    state.streamingCard = null;
    state.reasoningCard = null;
    state.toolOutputCard = null;
    state.hasConversation = false;
    $("event-stream").replaceChildren();
    if (!detail) {
      updateDomCap();
      syncWelcomeVisibility(animate);
      return;
    }
    appendFeed(
      "system",
      "SESSION READY",
      `Connected to session '${detail.summary.session_id}' (${detail.summary.model_id} · ${detail.summary.provider_id}).`,
      [`mode=${detail.summary.mode}`, `seq=${detail.summary.last_seq}`, `turns=${detail.summary.turn_count}`],
      false,
      true
    );
    const records = page && Array.isArray(page.records) ? page.records : [];
    state.hasMore = Boolean(page && page.has_more);
    state.oldestSeq = page ? page.oldest_seq : null;
    state.totalRecords = page ? page.total_records : records.length;
    updatePagingBar();
    for (const rec of records) {
      const item = recordToFeedItem(rec);
      if (item) {
        appendFeed(item.kind, item.title, item.body, item.metaItems, item.rich, false);
      }
    }
    syncWelcomeVisibility(animate);
  }

  async function loadOlderRecords() {
    if (!state.activeSessionId || !state.hasMore || state.oldestSeq === null) return;
    try {
      const page = await API.listSessionRecords(state.activeSessionId, {
        beforeSeq: state.oldestSeq,
        limit: 50,
      });
      state.hasMore = Boolean(page.has_more);
      state.oldestSeq = page.oldest_seq;
      state.totalRecords = page.total_records;
      updatePagingBar();
      const stream = $("event-stream");
      const anchor = stream.firstElementChild;
      for (const rec of page.records || []) {
        const item = recordToFeedItem(rec);
        if (!item) continue;
        const card = buildFeedCard(item);
        stream.insertBefore(card, anchor);
      }
      while (stream.children.length > MAX_DOM_CARDS) {
        stream.removeChild(stream.lastElementChild);
      }
      updateDomCap();
    } catch (err) {
      showToast(`加载历史失败: ${err.message}`, true);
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
    if ((target === "dark") === osDark) {
      try { localStorage.removeItem("color-scheme"); } catch {}
      if (meta) meta.content = "light dark";
      syncThemeControls("system", osDark);
    } else {
      try { localStorage.setItem("color-scheme", target); } catch {}
      if (meta) meta.content = target;
      syncThemeControls(target, osDark);
    }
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
  }

  function closeSettingsPopover() {
    const pop = $("settings-popover");
    if (pop && typeof pop.hidePopover === "function" && pop.matches(":popover-open")) {
      pop.hidePopover();
    }
  }

  function setGatewayTestStatus(level, message) {
    const box = $("gw-test-status");
    if (!box) return;
    if (!message) {
      box.textContent = "";
      box.className = "gw-test-status is-hidden";
      return;
    }
    const cls =
      level === "ok"
        ? "is-ok"
        : level === "warn"
          ? "is-warn"
          : level === "err"
            ? "is-err"
            : "";
    box.textContent = message;
    box.className = `gw-test-status${cls ? ` ${cls}` : ""}`;
  }

  function syncGatewayStorageUi() {
    const localRadio = $("gw-storage-local");
    const envRow = $("gw-env-row");
    const isLocal = Boolean(localRadio && localRadio.checked);
    if (envRow) envRow.classList.toggle("is-hidden", !isLocal);
  }

  function openGatewayDialog(opts) {
    closeSettingsPopover();
    const banner = $("gw-onboarding-banner");
    const fromFirst = Boolean(opts && opts.fromFirstMessage);
    if (banner) banner.classList.toggle("is-hidden", !fromFirst);
    setGatewayTestStatus("", "");
    syncGatewayStorageUi();
    const dlg = $("gateway-dialog");
    if (dlg && typeof dlg.showModal === "function" && !dlg.open) {
      dlg.showModal();
      const target = ($("gw-endpoint-url") && !$("gw-endpoint-url").value.trim())
        ? $("gw-endpoint-url")
        : $("gw-api-key");
      if (target && typeof target.focus === "function") target.focus();
    }
  }

  function redactClientDiagnostics(text) {
    let out = String(text || "");
    const secretPrefixes = [
      ["sk", "-"],
      ["sk", "_"],
      ["AI", "za"],
      ["gh", "p_"],
      ["gh", "o_"],
      ["gh", "u_"],
      ["gh", "s_"],
      ["gh", "r_"],
      ["github_", "pat_"],
      ["xo", "xb-"],
      ["AK", "IA"],
      ["AS", "IA"],
      ["md", "cg1."],
      ["tk", "_"],
    ].map(([a, b]) => `${a}${b}`);
    for (const prefix of secretPrefixes) {
      const re = new RegExp(`\\b${prefix.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}[A-Za-z0-9._+/=-]+`, "gi");
      out = out.replace(re, "[REDACTED_SECRET]");
    }
    out = out.replace(/\b(Bearer\s+)[A-Za-z0-9._+/=-]+/gi, "$1[REDACTED_SECRET]");
    out = out.replace(
      /\b(?:10\.\d{1,3}\.\d{1,3}\.\d{1,3}|192\.168\.\d{1,3}\.\d{1,3}|172\.(?:1[6-9]|2\d|3[0-1])\.\d{1,3}\.\d{1,3}|169\.254\.\d{1,3}\.\d{1,3}|100\.(?:6[4-9]|[7-9]\d|1[01]\d|12[0-7])\.\d{1,3}\.\d{1,3})\b/g,
      "[REDACTED_PRIVATE_IP]"
    );
    out = out.replace(/\b(?:fe80|fc00|fd[0-9a-f]{2}):[0-9a-f:]*/gi, "[REDACTED_PRIVATE_IP]");
    return out;
  }

  async function copyTextWithFallback(text) {
    if (navigator.clipboard && typeof navigator.clipboard.writeText === "function") {
      try {
        await navigator.clipboard.writeText(text);
        return true;
      } catch {
        // Fallback below for restricted webview clipboard permissions.
      }
    }
    const ta = document.createElement("textarea");
    ta.value = text;
    ta.setAttribute("readonly", "");
    ta.style.position = "fixed";
    ta.style.opacity = "0";
    document.body.appendChild(ta);
    ta.select();
    let ok = false;
    try {
      ok = document.execCommand("copy");
    } catch {
      ok = false;
    } finally {
      ta.remove();
    }
    return ok;
  }

  async function copyDiagnosticsReport() {
    closeSettingsPopover();
    try {
      const data = await API.getDiagnostics();
      const base = (data && data.report_markdown) || JSON.stringify(data, null, 2);
      const clientLines = [
        `- 视口尺寸：\`${window.innerWidth}x${window.innerHeight}\``,
        `- 外观主题：\`${currentThemeChoice()}\``,
      ].join("\n");
      const redacted = redactClientDiagnostics(`${base}\n\n${clientLines}`);
      const copied = await copyTextWithFallback(redacted);
      if (copied) {
        showToast("已复制脱敏诊断信息（可直接粘贴到 GitHub Issue）");
      } else {
        showToast("未能自动写入剪贴板，请手动复制", true);
      }
    } catch (err) {
      showToast(`获取诊断信息失败: ${err.message}`, true);
    }
  }

  const PANEL_LABELS = {
    tools: "工作区",
    tokens: "用量",
    checkpoints: "快照",
    harness: "治理",
    extensions: "扩展",
    dispatch: "算力",
    memory: "记忆",
    audit: "审计",
  };

  function setDrawerView(viewName) {
    const view = PANEL_LABELS[viewName] ? viewName : "home";
    const drawer = $("right-drawer");
    if (drawer) drawer.setAttribute("data-panel-view", view);

    document.querySelectorAll("[data-drawer-tab]").forEach((b) =>
      b.classList.toggle("is-active", b.dataset.drawerTab === view)
    );
    document.querySelectorAll(".drawer-pane").forEach((p) =>
      p.classList.toggle("is-active", p.id === `pane-${view}`)
    );

    const homeLabel = $("drawer-home-label");
    const crumb = $("drawer-current-label");
    if (view === "home") {
      if (homeLabel) homeLabel.textContent = "开始";
      if (crumb) {
        crumb.textContent = "";
        crumb.classList.add("is-hidden");
      }
    } else {
      if (homeLabel) homeLabel.textContent = "← 开始";
      if (crumb) {
        crumb.textContent = `· ${PANEL_LABELS[view]}`;
        crumb.classList.remove("is-hidden");
      }
    }

    if (view === "dispatch") refreshEngine();
    if (view === "extensions" && typeof refreshExtensions === "function") refreshExtensions();
    if (view === "tokens") refreshUsageCalls();
    if (view === "checkpoints") refreshCheckpoints();
    if (view === "harness") refreshHarnessPanel();
  }

  function setInspectorOpen(open, tabName) {
    const drawer = $("right-drawer");
    const toggle = $("btn-toggle-inspector");
    if (!drawer) return;
    drawer.classList.toggle("is-collapsed", !open);
    drawer.inert = !open;
    if (toggle) toggle.setAttribute("aria-expanded", String(open));
    if (open) {
      setDrawerView(tabName || "home");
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

  function setStudioIntent(intent) {
    state.studioIntent = intent === "task" ? "task" : "chat";
    document.querySelectorAll("[data-studio-intent]").forEach((b) => {
      b.classList.toggle("is-active", b.dataset.studioIntent === state.studioIntent);
    });
    const input = $("studio-input");
    if (input) {
      input.placeholder =
        state.studioIntent === "task"
          ? "描述要交给本地算力池处理的任务…"
          : "问问 Axon Soma";
    }
  }

  async function createQuickSession() {
    const sid = `chat-${String(Date.now()).slice(-6)}`;
    try {
      await API.createSession({
        session_id: sid,
        model_id: "axon-default",
        provider_id: "axon-local",
        timestamp_ms: Date.now(),
      });
      await selectSession(sid, true);
      const input = $("studio-input");
      if (input) input.focus();
    } catch (err) {
      showToast(`新建对话失败: ${err.message}`, true);
    }
  }

  function applyViewMode(mode, silent) {
    const normalized = "studio";
    const doUpdate = () => {
      state.viewMode = normalized;
      document.documentElement.setAttribute("data-mode", normalized);
      const btnStudio = $("btn-mode-studio");
      if (btnStudio) btnStudio.classList.toggle("is-active", true);
      const btnGeek = $("btn-mode-geek");
      if (btnGeek) btnGeek.classList.toggle("is-active", false);
      const ribbonMode = $("ribbon-view-mode");
      if (ribbonMode) ribbonMode.textContent = normalized;
      const statusBadge = $("status-mode-badge");
      if (statusBadge) statusBadge.textContent = `[${normalized.toUpperCase()}]`;
      applyExtensionThemeTokens();
      syncWelcomeVisibility();
    };
    const routeFocus = () => {
      if (silent) return;
      const studioInput = $("studio-input");
      if (studioInput) studioInput.focus();
    };
    if (!silent && document.startViewTransition) {
      const tx = document.startViewTransition(doUpdate);
      tx.finished.finally(routeFocus);
    } else {
      doUpdate();
      routeFocus();
    }
  }

  async function switchViewModeRemote(targetMode) {
    if (!state.activeSessionId) {
      applyViewMode(targetMode, false);
      return;
    }
    try {
      const summary = await API.switchViewMode(state.activeSessionId, targetMode);
      applyViewMode(summary.view_mode, false);
      await refreshSessions();
      showToast(`已切换至 ${summary.view_mode}`);
    } catch (err) {
      showToast(`切换失败: ${err.message}`, true);
    }
  }

  function renderSessions() {
    const list = $("session-list");
    list.replaceChildren();
    const filter = (state.sessionFilter || "").trim().toLowerCase();
    const filtered = filter
      ? state.sessions.filter((s) => String(s.session_id || "").toLowerCase().includes(filter))
      : state.sessions;
    if (!filtered.length) {
      list.appendChild(el("div", { className: "empty-hint", text: filter ? "无匹配对话" : "暂无会话" }));
      return;
    }
    for (const s of filtered) {
      const active = s.session_id === state.activeSessionId;
      const btn = el(
        "button",
        {
          type: "button",
          className: `session-item${active ? " is-active" : ""}`,
        },
        [
          el("div", { className: "session-item-top" }, [
            el("span", { className: "session-item-id", text: s.session_id }),
            el("span", {
              className: `badge ${s.view_mode === "geek_tui" ? "badge-emerald" : s.view_mode === "native_tui" ? "badge-violet" : "badge-cyan"}`,
              text: s.view_mode,
            }),
          ]),
          el("div", { className: "session-item-meta" }, [
            el("span", { text: s.model_id }),
            el("span", { text: `turns:${s.turn_count}` }),
          ]),
        ]
      );
      btn.addEventListener("click", () => selectSession(s.session_id));
      list.appendChild(btn);
    }
  }

  function renderHeaderAndRibbon(detail) {
    if (!detail) return;
    const s = detail.summary;
    $("pill-session-id").textContent = s.session_id;
    $("pill-model-id").textContent = s.model_id;
    $("pill-session-mode").textContent = s.mode;
    const geekPrefix = $("geek-prompt-prefix");
    if (geekPrefix) geekPrefix.textContent = `axon-soma [${s.session_id}] >`;
    $("ribbon-watermark").textContent = s.confirmed_watermark
      ? `#${s.confirmed_watermark.turn_index} · ${shortHash(s.confirmed_watermark.prefix_sha256)}`
      : "none";
    $("ribbon-real").textContent = String(detail.real_billed_receipts || 0);
    $("ribbon-sim").textContent = String(detail.simulated_receipts || 0);
    $("ribbon-view-mode").textContent = s.view_mode;

    const clients = Array.isArray(s.attached_clients) ? s.attached_clients : [];
    $("surfaces-count").textContent = String(clients.length);
    const list = $("surfaces-list");
    list.replaceChildren();
    if (!clients.length) {
      list.appendChild(el("div", { className: "empty-hint", text: "无在线端" }));
      return;
    }
    for (const c of clients) {
      const badgeClass =
        c.surface === "native_tui"
          ? "badge-violet"
          : c.surface === "geek_tui"
            ? "badge-emerald"
            : "badge-cyan";
      list.appendChild(
        el("div", { className: "surface-item" }, [
          el("span", { className: "mono", text: c.client_id }),
          el("span", { className: `badge ${badgeClass}`, text: c.surface }),
        ])
      );
    }
  }

  function connectSse(sessionId) {
    if (state.sse) {
      state.sse.close();
      state.sse = null;
    }
    setSseIndicator("warn", "SSE…");
    state.sse = API.connectSessionEvents(sessionId, {
      onOpen: () => setSseIndicator("ok", "SSE Live"),
      onError: () => setSseIndicator("err", "SSE Retry"),
      onEvent: handleBridgeEvent,
    });
  }

  function setSseIndicator(level, label) {
    const dot = $("sse-dot");
    dot.className = `status-dot is-${level}`;
    $("sse-label").textContent = label;
  }

  function setTurnRunning(running) {
    state.turnRunning = Boolean(running);
    const abortBtn = $("btn-studio-abort");
    const sendBtn = $("btn-studio-send");
    if (abortBtn) abortBtn.classList.toggle("is-hidden", !state.turnRunning);
    if (sendBtn) sendBtn.classList.toggle("is-hidden", state.turnRunning);
  }

  function hidePrefillHeartbeat() {
    const bar = $("prefill-heartbeat-bar");
    if (!bar) return;
    bar.textContent = "";
    bar.classList.add("is-hidden");
  }

  function showPrefillHeartbeat(elapsedSecs, estimatedTokens) {
    const bar = $("prefill-heartbeat-bar");
    if (!bar) return;
    bar.textContent = `Thinking... ${elapsedSecs ?? 0}s · ~${estimatedTokens ?? 0} tokens`;
    bar.classList.remove("is-hidden");
  }

  function handleBridgeEvent(ev) {
    if (!ev || !ev.type) return;
    switch (ev.type) {
      case "view_mode_switched": {
        if (ev.view_mode === "studio" || ev.view_mode === "geek_tui") {
          applyViewMode(ev.view_mode, true);
        } else {
          $("ribbon-view-mode").textContent = ev.view_mode;
        }
        appendFeed("system", "VIEW MODE SWITCHED", `Session switched to ${ev.view_mode}.`, [
          `session=${ev.session_id}`,
        ], false, true);
        refreshSessions();
        break;
      }
      case "client_attached":
        appendFeed("system", "CLIENT ATTACHED", `${ev.client.client_id} (${ev.client.surface})`, [], false, true);
        refreshActiveDetail();
        break;
      case "client_detached":
        appendFeed("system", "CLIENT DETACHED", ev.client_id, [], false, true);
        refreshActiveDetail();
        break;
      case "prompt_planned":
        appendFeed(
          "plan",
          `PROMPT PLAN · TURN #${ev.turn_index}`,
          `Prefix SHA-256: ${ev.prefix_sha256}`,
          [
            `bytes=${ev.prefix_bytes}`,
            `compacted=${ev.compacted}`,
            `folded=${ev.folded_segments}`,
          ],
          false,
          true
        );
        if (ev.compacted) {
          $("ribbon-live-cut").textContent = `Compacted (${ev.folded_segments})`;
        }
        break;
      case "prefill_heartbeat":
        showPrefillHeartbeat(ev.elapsed_secs, ev.estimated_context_tokens);
        break;
      case "turn_delta": {
        hidePrefillHeartbeat();
        if (!state.streamingCard || state.streamingCard.turnIndex !== ev.turn_index) {
          const card = appendFeed("turn", `STREAMING · TURN #${ev.turn_index}`, ev.delta || "", ["streaming=true"], false);
          card.classList.add("is-streaming");
          state.streamingCard = { turnIndex: ev.turn_index, card, text: ev.delta || "" };
        } else {
          state.streamingCard.text += ev.delta || "";
          const bodyNode = state.streamingCard.card.querySelector(".feed-body");
          if (bodyNode) bodyNode.textContent = state.streamingCard.text;
          $("event-stream").scrollTop = $("event-stream").scrollHeight;
        }
        break;
      }
      case "turn_completed":
        hidePrefillHeartbeat();
        if (state.streamingCard && state.streamingCard.turnIndex === ev.turn_index) {
          const card = state.streamingCard.card;
          card.classList.remove("is-streaming");
          const titleNode = card.querySelector(".feed-title");
          if (titleNode) titleNode.textContent = `TURN COMPLETED #${ev.turn_index}`;
          const bodyNode = card.querySelector(".feed-body");
          if (bodyNode) {
            if (state.viewMode !== "geek_tui") renderRichText(bodyNode, ev.output_text || "");
            else bodyNode.textContent = ev.output_text || "";
          }
          state.streamingCard = null;
        } else {
          appendFeed("turn", `TURN COMPLETED #${ev.turn_index}`, ev.output_text || "(empty)", [
            `provenance=${ev.usage ? ev.usage.provenance : "unknown"}`,
          ]);
        }
        state.reasoningCard = null;
        state.toolOutputCard = null;
        setTurnRunning(false);
        refreshActiveDetail();
        if ($("pane-tokens") && $("pane-tokens").classList.contains("is-active")) {
          refreshUsageCalls();
        }
        break;
      case "turn_failed":
        hidePrefillHeartbeat();
        if (state.streamingCard && state.streamingCard.turnIndex === ev.turn_index) {
          state.streamingCard.card.classList.remove("is-streaming");
          state.streamingCard = null;
        }
        state.reasoningCard = null;
        state.toolOutputCard = null;
        setTurnRunning(false);
        appendFeed("error", `TURN FAILED #${ev.turn_index}`, ev.error || "unknown error");
        break;
      case "turn_cancelled":
        hidePrefillHeartbeat();
        if (state.streamingCard && state.streamingCard.turnIndex === ev.turn_index) {
          state.streamingCard.card.classList.remove("is-streaming");
          const titleNode = state.streamingCard.card.querySelector(".feed-title");
          if (titleNode) titleNode.textContent = `TURN CANCELLED #${ev.turn_index}`;
          state.streamingCard = null;
        }
        state.reasoningCard = null;
        state.toolOutputCard = null;
        setTurnRunning(false);
        appendFeed(
          "system",
          `已停止生成 · #${ev.turn_index}`,
          ev.reason || "用户已取消",
          [`session=${ev.session_id}`],
          false,
          false
        );
        refreshActiveDetail();
        break;
      case "reasoning_delta": {
        if (!ev.delta) break;
        if (!state.reasoningCard || state.reasoningCard.turnIndex !== ev.turn_index) {
          const card = appendFeed(
            "plan",
            `THINKING · TURN #${ev.turn_index}`,
            ev.delta,
            ["reasoning=true"],
            false,
            true
          );
          state.reasoningCard = { turnIndex: ev.turn_index, card, text: ev.delta };
        } else {
          state.reasoningCard.text += ev.delta;
          const bodyNode = state.reasoningCard.card.querySelector(".feed-body");
          if (bodyNode) bodyNode.textContent = state.reasoningCard.text;
          $("event-stream").scrollTop = $("event-stream").scrollHeight;
        }
        break;
      }
      case "tool_output_delta": {
        if (!ev.chunk) break;
        const key = ev.call_id || ev.tool_name || "tool";
        if (!state.toolOutputCard || state.toolOutputCard.callId !== key) {
          const card = appendFeed(
            "tool",
            `RUNNING · ${ev.tool_name || "tool"}`,
            ev.chunk,
            [`stream=${ev.stream || "stdout"}`, `call=${String(key).slice(0, 14)}`],
            false,
            true
          );
          state.toolOutputCard = { callId: key, card, text: ev.chunk };
        } else {
          state.toolOutputCard.text += ev.chunk;
          const bodyNode = state.toolOutputCard.card.querySelector(".feed-body");
          if (bodyNode) bodyNode.textContent = state.toolOutputCard.text;
          $("event-stream").scrollTop = $("event-stream").scrollHeight;
        }
        break;
      }
      case "tool_call_proposed":
        appendFeed(
          "tool",
          `TOOL PROPOSED · ${ev.tool_name}`,
          ev.arguments_preview || "{}",
          [`mode=${ev.access_mode}`, `call=${ev.call_id.slice(0, 14)}`],
          false,
          true
        );
        break;
      case "approval_requested":
        renderApprovalCard(ev.approval);
        break;
      case "approval_resolved":
        markApprovalResolved(ev.approval_id, ev.approved, ev.reason);
        break;
      case "tool_call_finished": {
        if (state.toolOutputCard && state.toolOutputCard.callId === ev.call_id) {
          state.toolOutputCard = null;
        }
        const meta = [`ok=${ev.ok}`, `call=${ev.call_id.slice(0, 14)}`];
        if (ev.offloaded_handle) {
          meta.push(`offloaded=${ev.offloaded_handle.byte_len}B`);
        }
        let body = ev.output_preview || "(empty)";
        if (ev.unified_diff) {
          body += `\n\`\`\`diff\n${ev.unified_diff}\n\`\`\``;
        }
        const friendlyTitle = ev.ok
          ? `已执行：${ev.tool_name}`
          : `执行失败：${ev.tool_name}`;
        appendFeed(ev.ok ? "tool" : "error", friendlyTitle, body, meta, true, false);
        break;
      }
      case "engine_dispatched":
        appendFeed(
          "dispatch",
          `4771 DISPATCHED · ${ev.job_id}`,
          `role=${ev.role} · max_cost_tier=${ev.max_cost_tier}`,
          [`session=${ev.session_id}`]
        );
        refreshEngine();
        break;
      case "session_created":
        refreshSessions();
        break;
      case "extension_state_changed":
        refreshExtensions();
        refreshToolsOverview();
        if (ev.extension_id && ev.extension_id !== "*") {
          showToast(`扩展 ${ev.extension_id} 状态：${ev.status}`);
        }
        break;
      case "permission_mode_switched":
        appendFeed(
          "system",
          "PERMISSION MODE SWITCHED",
          `Session permission mode switched to ${ev.permission_mode}.`,
          [`session=${ev.session_id}`],
          false,
          true
        );
        showToast(`权限模式已切换：${ev.permission_mode}`);
        refreshActiveDetail();
        break;
      case "subagent_status_updated":
        appendFeed(
          "dispatch",
          `SUBAGENT · ${ev.job_id}`,
          ev.summary ? `${ev.status}: ${ev.summary}` : String(ev.status || "updated"),
          [`session=${ev.session_id}`],
          false,
          true
        );
        break;
      case "hook_executed": {
        const verdict = ev.allowed ? "allow" : "deny";
        const detail = ev.detail ? ` · ${ev.detail}` : "";
        appendFeed(
          ev.allowed ? "system" : "error",
          `HOOK · ${ev.extension_id}`,
          `${ev.event} (${verdict})${detail}`,
          [`session=${ev.session_id}`],
          false,
          true
        );
        break;
      }
      case "compaction_started":
        appendFeed(
          "system",
          "COMPACTION STARTED",
          `status=${ev.status || "running"}`,
          [`session=${ev.session_id}`],
          false,
          true
        );
        break;
      case "compaction_finished":
        appendFeed(
          "system",
          "COMPACTION FINISHED",
          `status=${ev.status || "completed"}`,
          [`session=${ev.session_id}`],
          false,
          true
        );
        break;
      case "diff_annotations_updated":
        refreshAnnotations();
        break;
      case "swarm_projected":
        renderSwarmProjection(ev.projection);
        break;
      default:
        break;
    }
  }

  async function refreshSessions() {
    state.sessions = await API.listSessions();
    renderSessions();
  }

  async function refreshActiveDetail() {
    if (!state.activeSessionId) return;
    try {
      const detail = await API.resumeSession(state.activeSessionId);
      state.activeDetail = detail;
      renderHeaderAndRibbon(detail);
    } catch {
      // Keep last known UI state on transient error.
    }
  }

  async function selectSession(sessionId, animate) {
    state.activeSessionId = sessionId;
    const detail = await API.attachClient(sessionId, {
      client_id: CLIENT_ID,
      surface: state.viewMode,
      attached_at_ms: Date.now(),
      switch_view_mode: false,
    });
    state.activeDetail = detail;
    renderHeaderAndRibbon(detail);
    let page = null;
    try {
      page = await API.listSessionRecords(sessionId, { limit: 50 });
    } catch {
      page = { records: (detail.records || []).slice(-50), has_more: false, oldest_seq: null, total_records: (detail.records || []).length };
    }
    resetFeed(detail, page, animate);
    state.pendingApprovals.clear();
    state.approvalCards.clear();
    updateApprovalsBadge();
    try {
      const approvals = await API.listApprovals(sessionId);
      for (const appr of approvals || []) renderApprovalCard(appr);
    } catch {
      // ignore
    }
    if (detail.summary.view_mode === "studio" || detail.summary.view_mode === "geek_tui") {
      applyViewMode(detail.summary.view_mode, true);
    }
    await refreshSessions();
    await refreshAnnotations();
    if ($("pane-tokens") && $("pane-tokens").classList.contains("is-active")) {
      refreshUsageCalls();
    }
    if ($("pane-checkpoints") && $("pane-checkpoints").classList.contains("is-active")) {
      refreshCheckpoints();
    }
    if ($("pane-harness") && $("pane-harness").classList.contains("is-active")) {
      refreshHarnessPanel();
    }
    connectSse(sessionId);
  }

  async function refreshEngine() {
    const standaloneLabel = "独立单机模式（可选接入 Axon 算力池）";
    const banner = $("engine-standalone-banner");
    const menuHint = $("menu-engine-hint");
    const dot = $("engine-dot");
    const label = $("engine-label");
    const jobsContainer = $("engine-jobs-list");

    const applyStandalone = () => {
      state.engineAvailable = false;
      if (dot) dot.className = "status-dot is-standalone";
      if (label) label.textContent = standaloneLabel;
      if (menuHint) menuHint.textContent = "独立单机模式";
      if (banner) banner.classList.remove("is-hidden");
      if ($("eng-mode-pid")) $("eng-mode-pid").textContent = "standalone";
      if ($("eng-writer")) $("eng-writer").textContent = "—";
      if ($("eng-ro-idle")) $("eng-ro-idle").textContent = "0";
      if ($("eng-wr-idle")) $("eng-wr-idle").textContent = "0";
      if ($("eng-running")) $("eng-running").textContent = "0";
      if ($("eng-queued")) $("eng-queued").textContent = "0";
      if (jobsContainer) {
        jobsContainer.replaceChildren(
          el("div", {
            className: "empty-hint",
            text: "独立单机模式 · 无需 :4771 即可正常对话与使用工作区工具。",
          })
        );
      }
      renderSwarmProjection({
        workers: [],
        needs_human_count: 0,
        stopped_count: 0,
      });
    };

    try {
      const ov = await API.getEngineOverview();
      if (!ov || !ov.available || !ov.status) {
        applyStandalone();
        return;
      }

      const status = ov.status;
      state.engineAvailable = true;
      if (banner) banner.classList.add("is-hidden");
      if (dot) dot.className = `status-dot ${status.ok ? "is-ok" : "is-standalone"}`;
      if (label) {
        label.textContent = ov.label || `算力引擎 · ${status.freeReadonlyIdle ?? 0} 空闲`;
      }
      if (menuHint) menuHint.textContent = "算力池在线";
      if ($("eng-mode-pid")) {
        $("eng-mode-pid").textContent = `${status.mode || "daemon"} · ${status.pid || 0}`;
      }
      if ($("eng-writer")) {
        $("eng-writer").textContent = status.writerEnabled ? "enabled" : "disabled";
      }
      if ($("eng-ro-idle")) $("eng-ro-idle").textContent = String(status.freeReadonlyIdle ?? 0);
      if ($("eng-wr-idle")) $("eng-wr-idle").textContent = String(status.freeWriterIdle ?? 0);
      if ($("eng-running")) $("eng-running").textContent = String(status.runningJobs ?? 0);
      if ($("eng-queued")) $("eng-queued").textContent = String(status.queuedJobs ?? 0);

      if (jobsContainer) {
        const jobsPayload = ov.jobs;
        const jobs = Array.isArray(jobsPayload)
          ? jobsPayload
          : [
              ...(Array.isArray(jobsPayload && jobsPayload.active) ? jobsPayload.active : []),
              ...(Array.isArray(jobsPayload && jobsPayload.recent) ? jobsPayload.recent : []),
              ...(Array.isArray(jobsPayload && jobsPayload.jobs) ? jobsPayload.jobs : []),
            ];
        jobsContainer.replaceChildren();
        if (!jobs.length) {
          jobsContainer.appendChild(el("div", { className: "empty-hint", text: "当前无近期任务。" }));
        } else {
          for (const j of jobs.slice(0, 6)) {
            const id = j.jobId || j.job_id || j.id || "job";
            const st = j.status || j.state || "unknown";
            const badgeClass =
              st === "completed"
                ? "badge-emerald"
                : st === "failed"
                  ? "badge-rose"
                  : st === "running"
                    ? "badge-cyan"
                    : "badge-subtle";
            jobsContainer.appendChild(
              el("div", { className: "job-item" }, [
                el("span", { className: "mono", text: id.slice(0, 18) }),
                el("span", { className: `badge ${badgeClass}`, text: st }),
              ])
            );
          }
        }
      }

      if (ov.swarm) {
        renderSwarmProjection(ov.swarm);
      }
    } catch {
      applyStandalone();
    }
  }

  async function refreshAnnotations() {
    if (!state.activeSessionId) return;
    try {
      const list = await API.listAnnotations(state.activeSessionId);
      renderAnnotations(Array.isArray(list) ? list : []);
    } catch {
      // ignore transient error
    }
  }

  function renderAnnotations(items) {
    const box = $("annotations-list");
    if (!box) return;
    box.replaceChildren();
    if (!items.length) {
      box.appendChild(el("div", { className: "empty-hint", text: "暂无暂存批注。" }));
      return;
    }
    for (const ann of items) {
      const range =
        ann.end_line && ann.end_line !== ann.start_line
          ? `${ann.start_line}-${ann.end_line}`
          : String(ann.start_line);
      const delBtn = el("button", {
        type: "button",
        className: "btn btn-ghost btn-xs",
        text: "删除",
      });
      delBtn.addEventListener("click", async () => {
        try {
          await API.deleteAnnotation(state.activeSessionId, ann.annotation_id);
          await refreshAnnotations();
        } catch (err) {
          showToast(err.message, true);
        }
      });
      box.appendChild(
        el("div", { className: "annotation-item" }, [
          el("div", { className: "card-head-inline" }, [
            el("span", { className: "mono", text: `${ann.file_path}:${range}` }),
            delBtn,
          ]),
          el("div", { text: ann.comment }),
        ])
      );
    }
  }

  async function refreshSwarmProjection() {
    try {
      const proj = await API.getSwarmProjection();
      renderSwarmProjection(proj);
    } catch {
      // ignore offline engine errors
    }
  }

  function renderSwarmProjection(projection) {
    const list = $("swarm-workers-list");
    if (!list) return;
    const workers =
      projection && Array.isArray(projection.workers) ? projection.workers : [];
    const needsHumanCount =
      projection && typeof projection.needs_human_count === "number"
        ? projection.needs_human_count
        : workers.filter((w) => w.state === "needs_human").length;
    const stoppedCount =
      projection && typeof projection.stopped_count === "number"
        ? projection.stopped_count
        : workers.filter((w) => w.state === "stopped").length;

    const nhEl = $("swarm-needs-human-count");
    if (nhEl) nhEl.textContent = `needs_human: ${needsHumanCount}`;
    const stEl = $("swarm-stopped-count");
    if (stEl) stEl.textContent = `stopped: ${stoppedCount}`;

    list.replaceChildren();
    if (!workers.length) {
      list.appendChild(el("div", { className: "empty-hint", text: "暂无 Swarm Worker 投影。" }));
      return;
    }
    for (const w of workers) {
      const isNeedsHuman = w.state === "needs_human";
      const isStopped = w.state === "stopped";
      const stateCls = isNeedsHuman
        ? "swarm-state-needs-human"
        : isStopped
          ? "swarm-state-stopped"
          : "";
      const badgeCls = isNeedsHuman
        ? "badge-amber"
        : isStopped
          ? "badge-subtle"
          : w.state === "running"
            ? "badge-cyan"
            : w.state === "completed"
              ? "badge-emerald"
              : "badge-rose";
      const badgeLabel = isNeedsHuman ? "needs_human" : isStopped ? "stopped" : String(w.state || "unknown");
      const children = [
        el("div", { className: "card-head-inline" }, [
          el("span", { className: "mono", text: `${w.job_id || "job"} · ${w.role || "worker"}` }),
          el("span", { className: `badge ${badgeCls}`, text: badgeLabel }),
        ]),
      ];
      if (w.slot_id) {
        children.push(el("div", { className: "mono", text: `slot: ${w.slot_id}` }));
      }
      if (w.worktree_path) {
        children.push(el("div", { className: "mono", text: `worktree: ${w.worktree_path}` }));
      }
      if (w.diff_summary) {
        children.push(el("div", { text: `diff: ${w.diff_summary}` }));
      }
      if (w.block_reason) {
        children.push(el("div", { className: "ext-diag", text: `reason: ${w.block_reason}` }));
      }
      list.appendChild(
        el("article", { className: `swarm-worker-card${stateCls ? ` ${stateCls}` : ""}` }, children)
      );
    }
  }

  function updateApprovalsBadge() {
    const badge = $("ribbon-approvals");
    if (!badge) return;
    const count = state.pendingApprovals.size;
    badge.textContent = String(count);
    badge.className = count > 0 ? "icon-dot" : "icon-dot is-hidden";
  }

  function friendlyApprovalTitle(approval) {
    const tool = approval.call.tool_name;
    const args = approval.call.arguments || {};
    if (tool === "write_file" && args.path) return `需要你确认：准备修改 ${args.path}`;
    if (tool === "run_command") return "需要你确认：准备运行命令";
    if (typeof tool === "string" && tool.startsWith("ext.")) {
      return `需要你确认：外部工具 ${tool}`;
    }
    return `需要你确认：${tool}`;
  }

  function renderApprovalCard(approval) {
    if (!approval || state.approvalCards.has(approval.approval_id)) return;
    state.hasConversation = true;
    syncWelcomeVisibility();
    state.pendingApprovals.set(approval.approval_id, approval);
    updateApprovalsBadge();

    const stream = $("event-stream");
    const statusBadge = el("span", { className: "badge badge-amber", text: "等待确认" });
    const body = el("div", { className: "feed-body" });
    const hint =
      approval.call.tool_name === "write_file"
        ? "以下是将要应用的改动对比，确认后才会写入文件。"
        : "请确认以下操作内容是否安全，同意后才会执行。";
    body.appendChild(el("p", { className: "rich-p", text: hint }));
    if (approval.unified_diff) {
      body.appendChild(buildCodeBlock("diff", approval.unified_diff));
    }

    const approveBtn = el("button", { type: "button", className: "btn btn-sm btn-approve", text: "确认并应用" });
    const rejectBtn = el("button", { type: "button", className: "btn btn-sm btn-reject", text: "取消" });
    const actions = el("div", { className: "approval-actions" }, [approveBtn, rejectBtn]);

    approveBtn.addEventListener("click", async () => {
      approveBtn.disabled = true;
      rejectBtn.disabled = true;
      try {
        const res = await API.resolveApproval(state.activeSessionId, approval.approval_id, {
          approve: true,
          timestamp_ms: Date.now(),
        });
        if (res && res.continuation) {
          showToast("已确认执行并完成后续回复");
        }
      } catch (err) {
        showToast(`确认失败: ${err.message}`, true);
        approveBtn.disabled = false;
        rejectBtn.disabled = false;
      }
    });

    rejectBtn.addEventListener("click", async () => {
      approveBtn.disabled = true;
      rejectBtn.disabled = true;
      try {
        const res = await API.resolveApproval(state.activeSessionId, approval.approval_id, {
          approve: false,
          reason: "已取消",
          timestamp_ms: Date.now(),
        });
        if (res && res.continuation) {
          showToast("已取消操作并同步后续回复");
        }
      } catch (err) {
        showToast(`取消失败: ${err.message}`, true);
        approveBtn.disabled = false;
        rejectBtn.disabled = false;
      }
    });

    const card = el("article", { className: "feed-card kind-approval" }, [
      el("div", { className: "feed-head" }, [
        el("span", { className: "feed-title", text: friendlyApprovalTitle(approval) }),
        statusBadge,
      ]),
      body,
      actions,
      el("details", { className: "tech-details" }, [
        el("summary", { text: "查看技术详情" }),
        el("div", { className: "tech-details-body" }, [
          el("span", { text: `id=${approval.approval_id}` }),
          el("span", { text: `tool=${approval.call.tool_name}` }),
        ]),
      ]),
    ]);
    state.approvalCards.set(approval.approval_id, { card, statusBadge, actions });
    stream.appendChild(card);
    while (stream.children.length > MAX_DOM_CARDS) {
      stream.removeChild(stream.firstElementChild);
    }
    stream.scrollTop = stream.scrollHeight;
    updateDomCap();
  }

  function markApprovalResolved(approvalId, approved, reason) {
    state.pendingApprovals.delete(approvalId);
    updateApprovalsBadge();
    const rec = state.approvalCards.get(approvalId);
    if (!rec) return;
    rec.statusBadge.textContent = approved ? "已应用" : `已取消${reason ? `（${reason}）` : ""}`;
    rec.statusBadge.className = approved ? "badge badge-emerald" : "badge badge-subtle";
    rec.actions.remove();
  }

  async function refreshToolsOverview() {
    try {
      const ov = await API.getTools();
      const input = $("ws-root-input");
      if (input && ov.workspace_root) input.value = ov.workspace_root;
      const wsLabel = $("composer-workspace-label");
      if (wsLabel) wsLabel.textContent = workspaceBasename(ov.workspace_root);
    } catch {
      // ignore
    }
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

  function extensionHealthMeta(health) {
    if (health === "active") return { text: "已启用", cls: "badge-emerald", isolated: false };
    if (health === "disabled") return { text: "已停用", cls: "badge-subtle", isolated: false };
    if (health === "incompatible") return { text: "不兼容", cls: "badge-rose", isolated: true };
    return { text: "已降级", cls: "badge-amber", isolated: true };
  }

  function mcpStatusMeta(status) {
    if (status === "running") return { text: "MCP 运行中", cls: "badge-emerald" };
    if (status === "degraded") return { text: "MCP 已降级", cls: "badge-amber" };
    return { text: "MCP 已停用", cls: "badge-subtle" };
  }

  async function refreshExtensions() {
    const list = $("extensions-list");
    if (!list) return;
    try {
      const ov = await API.listExtensions();
      const badge = $("ext-contract-badge");
      if (badge) badge.textContent = `Contract v${ov.contract_version || 1}`;
      state.activeThemeTokens =
        ov.active_theme_tokens && typeof ov.active_theme_tokens === "object"
          ? ov.active_theme_tokens
          : {};
      state.activeRoutingHints = Array.isArray(ov.active_routing_hints)
        ? ov.active_routing_hints
        : [];
      applyExtensionThemeTokens();

      const items = Array.isArray(ov.extensions) ? ov.extensions : [];
      list.replaceChildren();
      if (state.activeRoutingHints.length) {
        const hintLines = state.activeRoutingHints.map((h) => {
          const parts = [h.extension_id];
          if (h.preferred_model) parts.push(`model=${h.preferred_model}`);
          if (h.preferred_cost_tier) parts.push(`tier=${h.preferred_cost_tier}`);
          return parts.join(" · ");
        });
        list.appendChild(
          el("div", { className: "ext-routing-hint" }, [
            el("strong", { text: "路由建议（仅提示，不覆盖当前网关）" }),
            el("div", { className: "mono", text: hintLines.join(" | ") }),
          ])
        );
      }
      if (!items.length) {
        list.appendChild(
          el("div", {
            className: "empty-hint",
            text: "尚未安装扩展，点击“安装示例扩展”体验声明式 Skill 包。",
          })
        );
        return;
      }
      for (const ext of items) {
        const meta = extensionHealthMeta(ext.health);
        const caps = Array.isArray(ext.required_capabilities) ? ext.required_capabilities : [];
        const hasMcp = Number(ext.mcp_servers_count || 0) > 0;
        const mcpTools = Array.isArray(ext.mcp_tools) ? ext.mcp_tools : [];
        const mcpToolsCount = Number(ext.mcp_tools_count ?? mcpTools.length);
        const badgeNodes = [];
        if (hasMcp) {
          const mMeta = mcpStatusMeta(ext.mcp_runtime_status || "stopped");
          badgeNodes.push(el("span", { className: `badge ${mMeta.cls}`, text: mMeta.text }));
        }
        badgeNodes.push(el("span", { className: `badge ${meta.cls}`, text: meta.text }));

        const cardChildren = [
          el("div", { className: "card-head-inline" }, [
            el("span", { className: "ext-title", text: `${ext.name} (${ext.version})` }),
            el("div", { className: "ext-badges" }, badgeNodes),
          ]),
        ];
        if (ext.description) {
          cardChildren.push(el("div", { className: "ext-desc", text: ext.description }));
        }
        const metaLine = hasMcp
          ? `id=${ext.id} · v${ext.manifest_version ?? "?"} · skills=${ext.skills_count} · mcp=${ext.mcp_servers_count} · tools=${mcpToolsCount}`
          : `id=${ext.id} · v${ext.manifest_version ?? "?"} · skills=${ext.skills_count} · mcp=${ext.mcp_servers_count}`;
        cardChildren.push(el("div", { className: "ext-desc mono", text: metaLine }));
        if (caps.length) {
          cardChildren.push(
            el(
              "div",
              { className: "ext-caps" },
              caps.map((cap) => el("span", { className: "ext-cap-chip", text: cap }))
            )
          );
        }
        if (mcpTools.length) {
          cardChildren.push(
            el("details", { className: "ext-tools-details" }, [
              el("summary", {
                className: "ext-tools-summary",
                text: `已发现外部工具 (${mcpTools.length})`,
              }),
              el(
                "ul",
                { className: "ext-tools-list" },
                mcpTools.map((t) => el("li", { className: "ext-tool-item mono", text: t }))
              ),
            ])
          );
        }
        if (ext.diagnostic) {
          cardChildren.push(el("div", { className: "ext-diag", text: ext.diagnostic }));
        }

        const actions = el("div", { className: "ext-actions" });
        if (hasMcp && ext.health !== "incompatible") {
          const restartBtn = el("button", {
            type: "button",
            className: "btn btn-secondary btn-xs",
            text: "重启",
          });
          restartBtn.addEventListener("click", async () => {
            restartBtn.disabled = true;
            try {
              const updated = await API.restartExtension(ext.id);
              await refreshExtensions();
              await refreshToolsOverview();
              if (updated && updated.health === "degraded") {
                showToast(`${ext.id} 重启后仍降级：${updated.diagnostic || "见诊断"}`, true);
              } else {
                showToast(`已重启扩展 ${ext.id}`);
              }
            } catch (err) {
              showToast(`重启失败: ${err.message}`, true);
            } finally {
              restartBtn.disabled = false;
            }
          });
          actions.appendChild(restartBtn);
        }
        const canDisable = Boolean(ext.enabled);
        const canEnable = !meta.isolated || (hasMcp && ext.health === "degraded");
        if (canDisable || canEnable) {
          const toggleBtn = el("button", {
            type: "button",
            className: ext.enabled ? "btn btn-secondary btn-xs" : "btn btn-primary btn-xs",
            text: ext.enabled ? "停用" : "启用",
          });
          toggleBtn.addEventListener("click", async () => {
            try {
              const updated = await API.toggleExtension(ext.id, {
                enabled: !ext.enabled,
                timestamp_ms: Date.now(),
              });
              await refreshExtensions();
              await refreshToolsOverview();
              showToast(`${ext.id} 已${updated.enabled ? "启用" : "停用"}`);
            } catch (err) {
              showToast(err.message, true);
            }
          });
          actions.appendChild(toggleBtn);
        }
        const removeBtn = el("button", {
          type: "button",
          className: "btn btn-ghost btn-xs",
          text: "移除",
        });
        removeBtn.addEventListener("click", async () => {
          try {
            await API.removeExtension(ext.id);
            await refreshExtensions();
            await refreshToolsOverview();
            showToast(`已移除扩展 ${ext.id}`);
          } catch (err) {
            showToast(err.message, true);
          }
        });
        actions.appendChild(removeBtn);
        cardChildren.push(actions);

        list.appendChild(
          el(
            "article",
            { className: `ext-card${meta.isolated ? " is-isolated" : ""}` },
            cardChildren
          )
        );
      }
    } catch (err) {
      list.replaceChildren(
        el("div", { className: "empty-hint", text: `加载扩展失败: ${err.message}` })
      );
    }
  }

  async function installSampleExtension() {
    const manifest = {
      manifest_version: 1,
      id: "rust-review-helper",
      name: "Rust 审阅助手",
      version: "1.0.0",
      description: "声明式 Skill 包示例：提供克制、最小改动的代码审阅指引。",
      required_capabilities: ["skills.v1"],
      skills: [
        {
          id: "minimal-diff",
          title: "最小改动与回归意识",
          prompt_fragment: "优先给出最小修复差异，并补充一条针对根因的回归测试。",
          trigger_hint: "审阅或修复 Rust 代码",
        },
      ],
    };
    const res = await API.installExtension({
      manifest,
      enable: true,
      timestamp_ms: Date.now(),
    });
    await refreshExtensions();
    showToast(`示例扩展 ${res.id} 状态：${res.health}`);
  }

  function syncToolFormFields() {
    const name = $("tool-name-select").value;
    const isMut = name === "write_file" || name === "run_command";
    const badge = $("tool-mode-badge");
    badge.textContent = isMut ? "需确认" : "只读";
    badge.className = isMut ? "badge badge-amber" : "badge badge-cyan";
    $("tool-arg-path").classList.toggle("is-hidden", name === "run_command");
    $("tool-arg-query").classList.toggle("is-hidden", name !== "search_text" && name !== "run_command");
    $("tool-arg-query").placeholder = name === "run_command" ? "shell command (e.g. cargo --version)" : "search query";
    $("tool-arg-content").classList.toggle("is-hidden", name !== "write_file");
  }

  async function refreshGatewayStatus() {
    try {
      const gw = await API.getGateway();
      state.gateway = gw;
      const badge = $("gw-status-badge");
      const modelLabel = $("composer-model-label");
      const menuHint = $("menu-model-hint");
      if (gw.configured) {
        const displayModel = gw.default_model || gw.provider_id || "已连接";
        badge.textContent = `已连接 · ${gw.provider_id}`;
        badge.className = "badge badge-emerald";
        $("gw-api-format").value = gw.api_format || "openai_compat";
        $("gw-provider-id").value = gw.provider_id || "";
        $("gw-endpoint-url").value = gw.endpoint_url || "";
        $("gw-model").value = gw.default_model || "";
        if (modelLabel) modelLabel.textContent = displayModel;
        if (menuHint) menuHint.textContent = displayModel;
      } else {
        badge.textContent = "未配置";
        badge.className = "badge badge-subtle";
        if (modelLabel) modelLabel.textContent = "连接模型";
        if (menuHint) menuHint.textContent = "未配置";
      }
    } catch {
      // ignore transient error
    }
  }

  async function runLiveTurn(content) {
    if (!state.activeSessionId || !content.trim()) return;
    if (!state.gateway || !state.gateway.configured) {
      showToast("请先连接模型", true);
      openGatewayDialog();
      return;
    }
    const attachmentIds = state.stagedAttachments.map((a) => a.id);
    const attMeta = attachmentIds.length ? [`attachments=${attachmentIds.length}`] : [];
    appendFeed("user", "你", content.trim(), attMeta, false, false);
    clearStagedAttachments();
    setTurnRunning(true);
    try {
      await API.submitTurn(state.activeSessionId, {
        content: content.trim(),
        requested_tool_names: [],
        memory_query: null,
        dry_run: false,
        stream: true,
        timestamp_ms: Date.now(),
        attachment_ids: attachmentIds,
      });
      await refreshActiveDetail();
    } finally {
      setTurnRunning(false);
    }
  }

  async function runDryTurn(content) {
    if (!state.activeSessionId || !content.trim()) return;
    const attachmentIds = state.stagedAttachments.map((a) => a.id);
    const attMeta = attachmentIds.length ? [`attachments=${attachmentIds.length}`] : [];
    appendFeed("user", "你", content.trim(), attMeta, false, false);
    clearStagedAttachments();
    const outcome = await API.submitTurn(state.activeSessionId, {
      content: content.trim(),
      requested_tool_names: [],
      memory_query: null,
      dry_run: true,
      stream: false,
      timestamp_ms: Date.now(),
      attachment_ids: attachmentIds,
    });
    appendFeed(
      "plan",
      "Axon Soma · 规划预览",
      content.trim(),
      [
        `turn=#${outcome.turn_index}`,
        `prefix=${shortHash(outcome.plan.prefix_sha256)}`,
        `compacted=${outcome.compacted}`,
        `recalled=${(outcome.recalled_memory_ids || []).length}`,
        "provenance=dry_run",
      ],
      true,
      false
    );
    await refreshActiveDetail();
  }

  async function runDispatch(prompt, role, workspaceKey) {
    if (!state.activeSessionId || !prompt.trim()) return;
    const res = await API.dispatchToEngine(state.activeSessionId, {
      prompt: prompt.trim(),
      role: role || "readonly",
      max_cost_tier: "free_pool",
      workspace_key: workspaceKey || null,
      owned_files: [],
      async_mode: true,
    });
    $("dispatch-result-box").textContent = JSON.stringify(res, null, 2);
    appendFeed("dispatch", `ENGINE DISPATCH (${role || "readonly"})`, JSON.stringify(res));
    showToast("已向 axon-rs :4771 派发任务");
    await refreshEngine();
  }

  async function runExportAudit() {
    if (!state.activeSessionId) return;
    const audit = await API.exportAudit(state.activeSessionId);
    const p = audit.provenance_audit || {};
    const summary = $("audit-summary");
    summary.replaceChildren(
      el("div", { className: "audit-row" }, [
        el("span", { text: "Records" }),
        el("span", { className: "mono", text: String(audit.record_count) }),
      ]),
      el("div", { className: "audit-row" }, [
        el("span", { text: "Real Provider Receipts" }),
        el("span", { className: "mono accent-emerald", text: String((p.real_provider && p.real_provider.receipt_count) || 0) }),
      ]),
      el("div", { className: "audit-row" }, [
        el("span", { text: "Simulated Mock Receipts" }),
        el("span", { className: "mono accent-amber", text: String((p.simulated_mock && p.simulated_mock.receipt_count) || 0) }),
      ]),
      el("div", { className: "audit-row" }, [
        el("span", { text: "Estimated Unavailable" }),
        el("span", { className: "mono", text: String((p.estimated_unavailable && p.estimated_unavailable.receipt_count) || 0) }),
      ]),
      el("div", { className: "audit-row" }, [
        el("span", { text: "Export SHA-256" }),
        el("span", { className: "mono", text: shortHash(audit.export_sha256) }),
      ])
    );
    state.lastAuditJson = JSON.stringify(audit, null, 2);
    const box = $("audit-json-box");
    box.textContent = state.lastAuditJson;
    box.classList.remove("is-hidden");
    $("btn-copy-audit").classList.remove("is-hidden");
    appendFeed(
      "system",
      "AUDIT EXPORTED",
      `records=${audit.record_count} · sha256=${shortHash(audit.export_sha256)}`
    );
  }

  async function runOpenNativeTui() {
    if (!state.activeSessionId) return;
    try {
      const res = await API.openNativeTui(state.activeSessionId);
      appendFeed(
        "system",
        "NATIVE TUI HANDOFF",
        res.spawned
          ? `Launched native soma-tui: ${res.command_preview}`
          : `Preview (not spawned): ${res.command_preview}`
      );
      showToast(res.spawned ? "已拉起原生 soma-tui 终端" : "已生成 TUI 启动命令");
    } catch (err) {
      appendFeed("error", "OPEN NATIVE TUI FAILED", err.message);
      showToast(`无法打开原生 TUI: ${err.message}`, true);
    }
  }

  async function executeSlashCommand(raw) {
    const trimmed = raw.trim();
    const parts = trimmed.split(/\s+/);
    const cmd = parts[0].toLowerCase();
    const rest = trimmed.slice(cmd.length).trim();

    try {
      switch (cmd) {
        case "/help":
          appendFeed(
            "system",
            "SLASH COMMANDS",
            "/new <id> · /mode <studio|geek_tui|native_tui> · /live <msg> · /gateway · /tools · /ls [path] · /read <path> · /grep <q> · /approve <id> · /reject <id> · /dispatch <prompt> · /engine · /mem <topic> <text> · /recall <query> · /audit · /tui · /help",
            [],
            false
          );
          break;
        case "/tools": {
          const ov = await API.getTools();
          appendFeed(
            "system",
            `TOOLS · ${ov.workspace_root}`,
            (ov.tools || []).map((t) => `- ${t.name} (${t.access_mode}): ${t.summary}`).join("\n"),
            [],
            false
          );
          break;
        }
        case "/ls":
          await API.invokeTool(state.activeSessionId, {
            tool_name: "list_files",
            arguments: rest ? { path: rest } : {},
            timestamp_ms: Date.now(),
          });
          break;
        case "/read":
          if (!rest) throw new Error("用法: /read <path>");
          await API.invokeTool(state.activeSessionId, {
            tool_name: "read_file",
            arguments: { path: rest },
            timestamp_ms: Date.now(),
          });
          break;
        case "/grep":
          if (!rest) throw new Error("用法: /grep <query>");
          await API.invokeTool(state.activeSessionId, {
            tool_name: "search_text",
            arguments: { query: rest },
            timestamp_ms: Date.now(),
          });
          break;
        case "/approve": {
          const id = rest || Array.from(state.pendingApprovals.keys())[0];
          if (!id) throw new Error("无待审批项");
          await API.resolveApproval(state.activeSessionId, id, {
            approve: true,
            timestamp_ms: Date.now(),
          });
          break;
        }
        case "/reject": {
          const id = rest || Array.from(state.pendingApprovals.keys())[0];
          if (!id) throw new Error("无待审批项");
          await API.resolveApproval(state.activeSessionId, id, {
            approve: false,
            reason: "rejected via command",
            timestamp_ms: Date.now(),
          });
          break;
        }
        case "/gateway":
          await refreshGatewayStatus();
          appendFeed(
            "system",
            "GATEWAY STATUS",
            state.gateway && state.gateway.configured
              ? `${state.gateway.api_format} · ${state.gateway.provider_id} @ ${state.gateway.endpoint_url} (${state.gateway.default_model})`
              : "Not configured. Open the Gateway tab in Studio mode to set endpoint/key.",
            [],
            false
          );
          break;
        case "/live":
          if (!rest) throw new Error("用法: /live <prompt>");
          await runLiveTurn(rest);
          break;
        case "/engine":
          await refreshEngine();
          appendFeed("system", "ENGINE REFRESHED", $("engine-label").textContent);
          break;
        case "/mode":
          if (!rest) throw new Error("用法: /mode <studio|geek_tui|native_tui>");
          await switchViewModeRemote(rest);
          break;
        case "/tui":
          await runOpenNativeTui();
          break;
        case "/ext": {
          const ov = await API.listExtensions();
          const lines = (ov.extensions || []).map((e) => {
            const mcpInfo =
              e.mcp_servers_count > 0
                ? ` mcp=${e.mcp_runtime_status || "stopped"}(${e.mcp_tools_count || 0} tools)`
                : "";
            return `${e.id} [${e.health}]${mcpInfo} v${e.version}${e.diagnostic ? ` - ${e.diagnostic}` : ""}`;
          });
          appendFeed(
            "system",
            `EXTENSIONS (Contract v${ov.contract_version})`,
            lines.length ? lines.join("\n") : "(none installed)"
          );
          break;
        }
        case "/audit":
          await runExportAudit();
          break;
        case "/new":
          if (!rest) throw new Error("用法: /new <session_id>");
          await API.createSession({
            session_id: rest,
            model_id: "axon-default",
            provider_id: "axon-local",
            timestamp_ms: Date.now(),
          });
          await selectSession(rest);
          break;
        case "/dispatch":
          if (!rest) throw new Error("用法: /dispatch <prompt>");
          await runDispatch(rest, "readonly", null);
          break;
        case "/mem": {
          const idx = rest.indexOf(" ");
          if (idx <= 0) throw new Error("用法: /mem <topic> <content>");
          const topic = rest.slice(0, idx).trim();
          const content = rest.slice(idx + 1).trim();
          const entry = await API.writeMemory({
            entry_id: `mem-${Date.now()}`,
            topic,
            scope: "project",
            content,
            source: "soma-desktop",
            session_id: state.activeSessionId,
            recorded_at_ms: Date.now(),
            trust_tier: "user",
            verified: true,
            tags: ["desktop"],
          });
          appendFeed("memory", `MEMORY WRITTEN · ${entry.topic}`, entry.content, [
            `id=${entry.entry_id}`,
            `trust=${entry.provenance.trust_tier}`,
          ]);
          break;
        }
        case "/recall": {
          if (!rest) throw new Error("用法: /recall <query>");
          const hits = await API.recallMemory({
            query: rest,
            scope: null,
            tags: [],
            min_trust: null,
            include_superseded: false,
            limit: 8,
            max_total_bytes: null,
          });
          renderRecallHits(hits);
          const body = hits.length
            ? hits.map((h) => `[score:${h.score}] (${h.entry.topic}) ${h.entry.content}`).join("\n")
            : "(no hits)";
          appendFeed("memory", `MEMORY RECALL · ${hits.length} hits`, body);
          break;
        }
        default:
          appendFeed("error", "UNKNOWN COMMAND", `未知命令 ${cmd}，输入 /help 查看列表。`);
      }
    } catch (err) {
      appendFeed("error", `COMMAND ERROR (${cmd})`, err.message);
      showToast(err.message, true);
    }
  }

  const ALLOWED_IMAGE_TYPES = new Set(["image/png", "image/jpeg", "image/webp"]);

  function clearStagedAttachments() {
    state.stagedAttachments = [];
    renderStagedAttachments();
  }

  function renderStagedAttachments() {
    const strip = $("composer-attachments");
    if (!strip) return;
    strip.replaceChildren();
    if (!state.stagedAttachments.length) {
      strip.classList.add("is-hidden");
      return;
    }
    strip.classList.remove("is-hidden");
    for (const att of state.stagedAttachments) {
      const thumb = document.createElement("img");
      thumb.className = "attachment-thumb";
      thumb.setAttribute("src", att.data_url || "");
      thumb.setAttribute("alt", att.filename || "attachment");
      const removeBtn = el("button", {
        type: "button",
        className: "attachment-remove",
        text: "×",
      });
      removeBtn.setAttribute("aria-label", `移除 ${att.filename || "附件"}`);
      removeBtn.addEventListener("click", () => {
        state.stagedAttachments = state.stagedAttachments.filter((item) => item.id !== att.id);
        renderStagedAttachments();
      });
      strip.appendChild(
        el("div", { className: "attachment-chip" }, [
          thumb,
          el("span", { className: "attachment-name", text: att.filename || att.id }),
          removeBtn,
        ])
      );
    }
  }

  function readFileAsDataUrl(file) {
    return new Promise((resolve, reject) => {
      const reader = new FileReader();
      reader.onload = () => resolve(String(reader.result || ""));
      reader.onerror = () => reject(new Error("读取图片失败"));
      reader.readAsDataURL(file);
    });
  }

  async function uploadImageFile(file) {
    if (!file) return;
    const mediaType = file.type || "image/png";
    if (!ALLOWED_IMAGE_TYPES.has(mediaType)) {
      showToast(`不支持的图片格式: ${mediaType}（仅支持 PNG/JPEG/WebP）`, true);
      return;
    }
    try {
      const localDataUrl = await readFileAsDataUrl(file);
      const commaIdx = localDataUrl.indexOf(",");
      const dataBase64 = commaIdx >= 0 ? localDataUrl.slice(commaIdx + 1) : localDataUrl;
      const filename =
        file.name && file.name.trim()
          ? file.name.trim()
          : `paste-${Date.now()}.${mediaType.split("/")[1] || "png"}`;
      const meta = await API.uploadAttachment({
        filename,
        media_type: mediaType,
        data_base64: dataBase64,
      });
      let dataUrl = localDataUrl;
      try {
        const detail = await API.getAttachment(meta.id);
        if (detail && detail.data_url) dataUrl = detail.data_url;
      } catch {
        // Fallback to local data URL if detail fetch fails.
      }
      state.stagedAttachments.push({
        id: meta.id,
        filename: meta.filename || filename,
        media_type: meta.media_type || mediaType,
        data_url: dataUrl,
      });
      renderStagedAttachments();
      showToast(`已附加图片：${meta.filename || filename}`);
    } catch (err) {
      showToast(`上传图片失败: ${err.message}`, true);
    }
  }

  function provenanceBadgeInfo(prov) {
    const raw = String(prov || "EstimatedUnavailable");
    const norm = raw.toLowerCase();
    if (norm.includes("real")) {
      return { text: "RealProviderReceipt", cls: "badge-emerald" };
    }
    if (norm.includes("simulated") || norm.includes("mock")) {
      return { text: "SimulatedMockServer", cls: "badge-amber" };
    }
    return { text: "EstimatedUnavailable", cls: "badge-subtle" };
  }

  function fmtPct(val) {
    if (typeof val !== "number" || Number.isNaN(val)) return "—";
    return `${val.toFixed(1)}%`;
  }

  async function refreshUsageCalls() {
    if (!state.activeSessionId) return;
    const callsBox = $("usage-calls-list");
    const byModelBox = $("usage-by-model");
    const byPurposeBox = $("usage-by-purpose");
    try {
      const data = await API.getUsageCalls(state.activeSessionId);
      const b = (data && data.breakdown) || {};
      const calls = Array.isArray(data && data.calls) ? data.calls : [];

      if ($("usage-total-calls")) {
        $("usage-total-calls").textContent = `${b.total_calls || 0} / ${b.real_billed_calls || 0}`;
      }
      if ($("usage-cache-hit")) {
        $("usage-cache-hit").textContent = `${fmtPct(b.overall_cache_hit_rate_pct)} / ${fmtPct(b.real_cache_hit_rate_pct)}`;
      }
      if ($("usage-in-cached")) {
        $("usage-in-cached").textContent = `${b.total_input_tokens || 0} / ${b.total_cached_input_tokens || 0}`;
      }
      if ($("usage-out-reason")) {
        $("usage-out-reason").textContent = `${b.total_output_tokens || 0} / ${b.total_reasoning_tokens || 0}`;
      }

      if (byModelBox) {
        byModelBox.replaceChildren();
        const byModel = Array.isArray(b.by_model) ? b.by_model : [];
        if (!byModel.length) {
          byModelBox.appendChild(el("div", { className: "empty-hint", text: "暂无模型调用记录。" }));
        } else {
          for (const m of byModel) {
            byModelBox.appendChild(
              el("div", { className: "audit-row" }, [
                el("span", { className: "mono truncate", text: `${m.model_id} (${m.calls}x)` }),
                el("span", {
                  className: "mono",
                  text: `in:${m.input_tokens || 0} cached:${m.cached_input_tokens || 0} out:${m.output_tokens || 0}`,
                }),
              ])
            );
          }
        }
      }

      if (byPurposeBox) {
        byPurposeBox.replaceChildren();
        const byPurpose = Array.isArray(b.by_purpose) ? b.by_purpose : [];
        if (!byPurpose.length) {
          byPurposeBox.appendChild(el("div", { className: "empty-hint", text: "暂无用途分类记录。" }));
        } else {
          for (const p of byPurpose) {
            byPurposeBox.appendChild(
              el("div", { className: "audit-row" }, [
                el("span", { className: "mono truncate", text: `${p.purpose} (${p.calls}x)` }),
                el("span", {
                  className: "mono",
                  text: `in:${p.input_tokens || 0} out:${p.output_tokens || 0} rsn:${p.reasoning_tokens || 0}`,
                }),
              ])
            );
          }
        }
      }

      if (callsBox) {
        callsBox.replaceChildren();
        if (!calls.length) {
          callsBox.appendChild(el("div", { className: "empty-hint", text: "尚无 Token 调用记录。" }));
        } else {
          for (const c of calls.slice().reverse()) {
            const pBadge = provenanceBadgeInfo(c.provenance);
            callsBox.appendChild(
              el("article", { className: "usage-call-card" }, [
                el("div", { className: "card-head-inline" }, [
                  el("span", { className: "mono truncate", text: `${c.model_id || "model"} · ${c.purpose || "turn"}` }),
                  el("span", { className: `badge ${pBadge.cls}`, text: pBadge.text }),
                ]),
                el("div", {
                  className: "mono usage-call-meta",
                  text: `in:${c.input_tokens ?? "-"} · cached:${c.cached_input_tokens ?? 0} · out:${c.output_tokens ?? "-"} · rsn:${c.reasoning_tokens ?? 0} · ${c.latency_ms ?? 0}ms`,
                }),
              ])
            );
          }
        }
      }
    } catch (err) {
      if (callsBox) {
        callsBox.replaceChildren(
          el("div", { className: "empty-hint", text: `加载用量失败: ${err.message}` })
        );
      }
    }
  }

  async function refreshCheckpoints() {
    if (!state.activeSessionId) return;
    const list = $("checkpoints-list");
    if (!list) return;
    try {
      const items = await API.listCheckpoints(state.activeSessionId);
      const checkpoints = Array.isArray(items) ? items : [];
      list.replaceChildren();
      if (!checkpoints.length) {
        list.appendChild(el("div", { className: "empty-hint", text: "当前会话暂无 Checkpoint 快照。" }));
        return;
      }
      for (const cp of checkpoints) {
        const filesCount = Array.isArray(cp.files) ? cp.files.length : 0;
        const previewBtn = el("button", {
          type: "button",
          className: "btn btn-secondary btn-xs",
          text: "预览 Diff",
        });
        previewBtn.addEventListener("click", async () => {
          try {
            const res = await API.rewindSession(state.activeSessionId, {
              checkpoint_id: cp.checkpoint_id,
              preview: true,
            });
            state.pendingRewindCheckpointId = cp.checkpoint_id;
            const wrap = $("rewind-preview-wrap");
            const title = $("rewind-preview-title");
            const box = $("rewind-preview-box");
            if (title) title.textContent = `Rewind 预览 · ${cp.checkpoint_id} (Turn #${cp.turn_index})`;
            if (box) box.textContent = JSON.stringify(res.restore_preview || res, null, 2);
            if (wrap) wrap.classList.remove("is-hidden");
            showToast(`已生成 ${cp.checkpoint_id} 恢复预览`);
          } catch (err) {
            showToast(`预览失败: ${err.message}`, true);
          }
        });

        const forkHereBtn = el("button", {
          type: "button",
          className: "btn btn-ghost btn-xs",
          text: "设为分叉点",
        });
        forkHereBtn.addEventListener("click", () => {
          if ($("fork-target-turn")) $("fork-target-turn").value = String(cp.turn_index ?? 0);
          if ($("fork-new-session-id") && !$("fork-new-session-id").value.trim()) {
            $("fork-new-session-id").value = `${state.activeSessionId}-fork-t${cp.turn_index ?? 0}`;
          }
          showToast(`已填入分叉轮次 #${cp.turn_index ?? 0}`);
        });

        list.appendChild(
          el("article", { className: "checkpoint-card" }, [
            el("div", { className: "card-head-inline" }, [
              el("span", { className: "mono truncate", text: `Turn #${cp.turn_index} · ${cp.label || cp.checkpoint_id}` }),
              el("span", { className: "badge badge-subtle", text: `${filesCount} files` }),
            ]),
            el("div", { className: "ext-desc mono", text: `id=${cp.checkpoint_id}` }),
            el("div", { className: "ext-actions" }, [forkHereBtn, previewBtn]),
          ])
        );
      }
    } catch (err) {
      list.replaceChildren(
        el("div", { className: "empty-hint", text: `加载 Checkpoints 失败: ${err.message}` })
      );
    }
  }

  function parseRuleListInput(raw) {
    return String(raw || "")
      .split(/[\n,]/)
      .map((s) => s.trim())
      .filter(Boolean);
  }

  function renderConfigAndSandbox(cfgView) {
    const srcBox = $("config-source-report");
    const sbBox = $("sandbox-probe-box");
    if (srcBox) {
      srcBox.replaceChildren();
      const rep = cfgView && cfgView.source_report;
      if (!rep) {
        srcBox.appendChild(el("div", { className: "empty-hint", text: "无配置来源信息。" }));
      } else {
        const sources = Array.isArray(rep.loaded_sources)
          ? rep.loaded_sources
          : Array.isArray(rep.sources)
            ? rep.sources
            : [];
        const agents = Array.isArray(rep.instruction_files)
          ? rep.instruction_files
          : Array.isArray(rep.agents_files)
            ? rep.agents_files
            : [];
        if (sources.length) {
          for (const s of sources) {
            srcBox.appendChild(
              el("div", { className: "audit-row" }, [
                el("span", { text: "Config" }),
                el("span", { className: "mono truncate", text: typeof s === "string" ? s : JSON.stringify(s) }),
              ])
            );
          }
        }
        if (agents.length) {
          for (const a of agents) {
            srcBox.appendChild(
              el("div", { className: "audit-row" }, [
                el("span", { text: "AGENTS.md" }),
                el("span", { className: "mono truncate", text: typeof a === "string" ? a : JSON.stringify(a) }),
              ])
            );
          }
        }
        if (!sources.length && !agents.length) {
          srcBox.appendChild(
            el("div", { className: "audit-row" }, [
              el("span", { text: "Source Report" }),
              el("span", { className: "mono truncate", text: JSON.stringify(rep) }),
            ])
          );
        }
      }
    }
    if (sbBox) {
      sbBox.replaceChildren();
      const sb = cfgView && cfgView.sandbox_probe;
      if (!sb) {
        sbBox.appendChild(el("div", { className: "empty-hint", text: "无沙箱诊断信息。" }));
      } else {
        sbBox.appendChild(
          el("div", { className: "audit-row" }, [
            el("span", { text: "Profile (requested / active)" }),
            el("span", { className: "mono", text: `${sb.requested || "off"} / ${sb.active || "off"}` }),
          ])
        );
        sbBox.appendChild(
          el("div", { className: "audit-row" }, [
            el("span", { text: "Backend" }),
            el("span", { className: "mono", text: String(sb.backend || "none") }),
          ])
        );
        if (sb.degraded_reason) {
          sbBox.appendChild(el("div", { className: "ext-diag", text: sb.degraded_reason }));
        }
      }
    }
  }

  function renderSkillsAndCommands(skills, commands) {
    const skillsBox = $("skills-list");
    if (skillsBox) {
      skillsBox.replaceChildren();
      const arr = Array.isArray(skills) ? skills : [];
      if (!arr.length) {
        skillsBox.appendChild(el("div", { className: "empty-hint", text: "未发现本地 SKILL.md。" }));
      } else {
        for (const sk of arr) {
          skillsBox.appendChild(
            el("div", { className: "harness-item" }, [
              el("div", { className: "card-head-inline" }, [
                el("span", { className: "mono truncate", text: sk.name || "skill" }),
                el("span", { className: "badge badge-cyan", text: sk.scope || "local" }),
              ]),
              sk.description ? el("div", { className: "ext-desc", text: sk.description }) : null,
              sk.path ? el("div", { className: "ext-desc mono", text: sk.path }) : null,
            ])
          );
        }
      }
    }

    const cmdsBox = $("commands-list");
    if (cmdsBox) {
      cmdsBox.replaceChildren();
      const arr = Array.isArray(commands) ? commands : [];
      if (!arr.length) {
        cmdsBox.appendChild(el("div", { className: "empty-hint", text: "未发现自定义命令。" }));
      } else {
        for (const cmd of arr) {
          cmdsBox.appendChild(
            el("div", { className: "harness-item" }, [
              el("div", { className: "card-head-inline" }, [
                el("span", { className: "mono truncate", text: `/${cmd.name || "cmd"}` }),
                el("span", { className: "badge badge-subtle", text: cmd.scope || "local" }),
              ]),
              cmd.description ? el("div", { className: "ext-desc", text: cmd.description }) : null,
            ])
          );
        }
      }
    }
  }

  function populatePermissionRulesForm(rules) {
    if (!rules) return;
    if ($("rule-allow-tools")) $("rule-allow-tools").value = (rules.allow_tools || []).join(", ");
    if ($("rule-deny-tools")) $("rule-deny-tools").value = (rules.deny_tools || []).join(", ");
    if ($("rule-allow-cmd")) $("rule-allow-cmd").value = (rules.allow_command_prefixes || []).join(", ");
    if ($("rule-deny-cmd")) $("rule-deny-cmd").value = (rules.deny_command_prefixes || []).join(", ");
    if ($("rule-allow-globs")) $("rule-allow-globs").value = (rules.allow_write_globs || []).join(", ");
    if ($("rule-deny-globs")) $("rule-deny-globs").value = (rules.deny_write_globs || []).join(", ");
  }

  function renderBgProcesses(procs) {
    const box = $("bg-processes-list");
    if (!box) return;
    box.replaceChildren();
    const arr = Array.isArray(procs) ? procs : [];
    if (!arr.length) {
      box.appendChild(el("div", { className: "empty-hint", text: "当前会话无后台进程。" }));
      return;
    }
    for (const p of arr) {
      const running = Boolean(p.running);
      const statusBadge = el("span", {
        className: `badge ${running ? "badge-cyan" : "badge-subtle"}`,
        text: running ? "running" : `exited (${p.exit_code ?? "-"})`,
      });
      const actions = [];
      if (running) {
        const stopBtn = el("button", {
          type: "button",
          className: "btn btn-secondary btn-xs",
          text: "Stop",
        });
        stopBtn.addEventListener("click", async () => {
          stopBtn.disabled = true;
          try {
            await API.stopBgProcess(state.activeSessionId, p.proc_id);
            showToast(`已停止后台进程 ${p.proc_id}`);
            await refreshHarnessPanel();
          } catch (err) {
            showToast(`停止失败: ${err.message}`, true);
            stopBtn.disabled = false;
          }
        });
        actions.push(stopBtn);
      }
      box.appendChild(
        el("article", { className: "harness-item" }, [
          el("div", { className: "card-head-inline" }, [
            el("span", { className: "mono truncate", text: `${p.proc_id} · pid:${p.pid ?? "-"}` }),
            statusBadge,
          ]),
          el("div", { className: "ext-desc mono", text: p.command || "" }),
          p.sandbox_report
            ? el("div", {
                className: "ext-desc mono",
                text: `sandbox: ${p.sandbox_report.active || "off"} (${p.sandbox_report.backend || "none"})`,
              })
            : null,
          actions.length ? el("div", { className: "ext-actions" }, actions) : null,
        ])
      );
    }
  }

  async function refreshHarnessPanel() {
    const [cfgRes, skillsRes, cmdsRes, rulesRes, procsRes] = await Promise.allSettled([
      API.getConfig(),
      API.listSkills(),
      API.listCommands(),
      API.getPermissionRules(),
      state.activeSessionId ? API.listBgProcesses(state.activeSessionId) : Promise.resolve([]),
    ]);
    if (cfgRes.status === "fulfilled") renderConfigAndSandbox(cfgRes.value);
    renderSkillsAndCommands(
      skillsRes.status === "fulfilled" ? skillsRes.value : [],
      cmdsRes.status === "fulfilled" ? cmdsRes.value : []
    );
    if (rulesRes.status === "fulfilled") populatePermissionRulesForm(rulesRes.value);
    renderBgProcesses(procsRes.status === "fulfilled" ? procsRes.value : []);
  }

  function renderRecallHits(hits) {
    const box = $("recall-results");
    box.replaceChildren();
    if (!hits.length) {
      box.appendChild(el("div", { className: "empty-hint", text: "未命中记忆。" }));
      return;
    }
    for (const h of hits) {
      box.appendChild(
        el("div", { className: "recall-hit" }, [
          el("div", { className: "card-head-inline" }, [
            el("strong", { text: h.entry.topic }),
            el("span", { className: "badge badge-violet", text: `score:${h.score} · ${h.entry.provenance.trust_tier}` }),
          ]),
          el("div", { text: h.entry.content }),
        ])
      );
    }
  }

  function bindEvents() {
    const osDark = window.matchMedia ? window.matchMedia("(prefers-color-scheme: dark)").matches : true;
    syncThemeControls(currentThemeChoice(), osDark);

    $("btn-theme-toggle").addEventListener("click", toggleThemeComfort);
    document.querySelectorAll("[data-theme-choice]").forEach((btn) => {
      btn.addEventListener("click", () => setThemeOverride(btn.dataset.themeChoice));
    });
    window.addEventListener("storage", (e) => {
      if (e.key === "color-scheme") {
        const meta = document.querySelector('meta[name="color-scheme"]');
        const choice = currentThemeChoice();
        if (meta) meta.content = choice === "system" ? "light dark" : choice;
        syncThemeControls(choice, effectiveIsDark());
      }
    });

    const sidebarBtn = $("btn-toggle-sidebar");
    if (sidebarBtn) sidebarBtn.addEventListener("click", () => setSidebarCollapsed(true));
    const expandSidebarBtn = $("btn-expand-sidebar");
    if (expandSidebarBtn) expandSidebarBtn.addEventListener("click", () => setSidebarCollapsed(false));

    const quickNewBtn = $("btn-quick-new-chat");
    if (quickNewBtn) quickNewBtn.addEventListener("click", createQuickSession);
    const stageNewBtn = $("btn-stage-new-chat");
    if (stageNewBtn) stageNewBtn.addEventListener("click", createQuickSession);

    const navMemory = $("nav-memory");
    if (navMemory) navMemory.addEventListener("click", () => setInspectorOpen(true, "memory"));
    const navTools = $("nav-tools");
    if (navTools) navTools.addEventListener("click", () => setInspectorOpen(true, "tools"));
    const navDispatch = $("nav-dispatch");
    if (navDispatch) navDispatch.addEventListener("click", () => setInspectorOpen(true, "dispatch"));
    const navGeek = $("nav-geek");
    if (navGeek) navGeek.addEventListener("click", () => switchViewModeRemote("studio"));

    const composerAdd = $("btn-composer-add");
    if (composerAdd) composerAdd.addEventListener("click", () => setInspectorOpen(true, "tools"));
    const composerWs = $("btn-composer-workspace");
    if (composerWs) composerWs.addEventListener("click", () => setInspectorOpen(true, "tools"));
    const composerModel = $("btn-composer-model");
    if (composerModel) composerModel.addEventListener("click", openGatewayDialog);

    const abortBtn = $("btn-studio-abort");
    if (abortBtn) {
      abortBtn.addEventListener("click", async () => {
        if (!state.activeSessionId) return;
        abortBtn.disabled = true;
        try {
          await API.cancelTurn(state.activeSessionId);
          showToast("正在停止生成…");
        } catch (err) {
          showToast(`停止失败: ${err.message}`, true);
        } finally {
          abortBtn.disabled = false;
        }
      });
    }

    const menuGw = $("menu-open-gateway");
    if (menuGw) menuGw.addEventListener("click", openGatewayDialog);
    const menuTools = $("menu-open-tools");
    if (menuTools) menuTools.addEventListener("click", () => { closeSettingsPopover(); setInspectorOpen(true, "tools"); });
    const menuExtensions = $("menu-open-extensions");
    if (menuExtensions) menuExtensions.addEventListener("click", () => { closeSettingsPopover(); setInspectorOpen(true, "extensions"); refreshExtensions(); });
    const menuMemory = $("menu-open-memory");
    if (menuMemory) menuMemory.addEventListener("click", () => { closeSettingsPopover(); setInspectorOpen(true, "memory"); });
    const menuDispatch = $("menu-open-dispatch");
    if (menuDispatch) menuDispatch.addEventListener("click", () => { closeSettingsPopover(); setInspectorOpen(true, "dispatch"); });
    const menuTokens = $("menu-open-tokens");
    if (menuTokens) menuTokens.addEventListener("click", () => { closeSettingsPopover(); setInspectorOpen(true, "tokens"); });
    const menuCheckpoints = $("menu-open-checkpoints");
    if (menuCheckpoints) menuCheckpoints.addEventListener("click", () => { closeSettingsPopover(); setInspectorOpen(true, "checkpoints"); });
    const menuHarness = $("menu-open-harness");
    if (menuHarness) menuHarness.addEventListener("click", () => { closeSettingsPopover(); setInspectorOpen(true, "harness"); });
    const menuAudit = $("menu-open-audit");
    if (menuAudit) menuAudit.addEventListener("click", () => { closeSettingsPopover(); setInspectorOpen(true, "audit"); });
    const copyDiagBtn = $("btn-copy-diagnostics");
    if (copyDiagBtn) copyDiagBtn.addEventListener("click", copyDiagnosticsReport);

    const attachBtn = $("btn-composer-attach");
    const attachInput = $("composer-attachment-input");
    if (attachBtn && attachInput) {
      attachBtn.addEventListener("click", () => attachInput.click());
      attachInput.addEventListener("change", async () => {
        const files = Array.from(attachInput.files || []);
        attachInput.value = "";
        for (const file of files) {
          await uploadImageFile(file);
        }
      });
    }

    const studioInputEl = $("studio-input");
    if (studioInputEl) {
      studioInputEl.addEventListener("paste", async (e) => {
        const items = Array.from((e.clipboardData && e.clipboardData.items) || []);
        const imageItems = items.filter((item) => item.kind === "file" && ALLOWED_IMAGE_TYPES.has(item.type));
        if (!imageItems.length) return;
        e.preventDefault();
        for (const item of imageItems) {
          const file = item.getAsFile();
          if (file) await uploadImageFile(file);
        }
      });
    }

    const refreshUsageBtn = $("btn-refresh-usage-calls");
    if (refreshUsageBtn) refreshUsageBtn.addEventListener("click", () => refreshUsageCalls());

    const refreshCpBtn = $("btn-refresh-checkpoints");
    if (refreshCpBtn) refreshCpBtn.addEventListener("click", () => refreshCheckpoints());

    const confirmRewindBtn = $("btn-confirm-rewind");
    if (confirmRewindBtn) {
      confirmRewindBtn.addEventListener("click", async () => {
        if (!state.activeSessionId || !state.pendingRewindCheckpointId) return;
        confirmRewindBtn.disabled = true;
        try {
          const res = await API.rewindSession(state.activeSessionId, {
            checkpoint_id: state.pendingRewindCheckpointId,
            preview: false,
          });
          const box = $("rewind-preview-box");
          if (box) box.textContent = JSON.stringify(res.restore_report || res, null, 2);
          showToast(`已恢复到 ${state.pendingRewindCheckpointId}`);
          state.pendingRewindCheckpointId = null;
          await refreshCheckpoints();
          await refreshActiveDetail();
        } catch (err) {
          showToast(`恢复失败: ${err.message}`, true);
        } finally {
          confirmRewindBtn.disabled = false;
        }
      });
    }

    const forkForm = $("fork-session-form");
    if (forkForm) {
      forkForm.addEventListener("submit", async (e) => {
        e.preventDefault();
        if (!state.activeSessionId) return;
        const targetTurn = Number($("fork-target-turn").value || 0);
        const newSessionId = $("fork-new-session-id").value.trim();
        if (!newSessionId) return;
        try {
          const summary = await API.forkSession(state.activeSessionId, {
            target_turn: targetTurn,
            new_session_id: newSessionId,
            timestamp_ms: Date.now(),
          });
          $("fork-new-session-id").value = "";
          await refreshSessions();
          await selectSession(summary.session_id || newSessionId);
          showToast(`已分叉会话：${summary.session_id || newSessionId}`);
        } catch (err) {
          showToast(`分叉失败: ${err.message}`, true);
        }
      });
    }

    const refreshHarnessBtn = $("btn-refresh-harness");
    if (refreshHarnessBtn) refreshHarnessBtn.addEventListener("click", () => refreshHarnessPanel());

    const rulesForm = $("permission-rules-form");
    if (rulesForm) {
      rulesForm.addEventListener("submit", async (e) => {
        e.preventDefault();
        try {
          const saved = await API.savePermissionRules({
            allow_tools: parseRuleListInput($("rule-allow-tools").value),
            deny_tools: parseRuleListInput($("rule-deny-tools").value),
            allow_command_prefixes: parseRuleListInput($("rule-allow-cmd").value),
            deny_command_prefixes: parseRuleListInput($("rule-deny-cmd").value),
            allow_write_globs: parseRuleListInput($("rule-allow-globs").value),
            deny_write_globs: parseRuleListInput($("rule-deny-globs").value),
          });
          populatePermissionRulesForm(saved);
          showToast("已保存权限规则");
        } catch (err) {
          showToast(`保存规则失败: ${err.message}`, true);
        }
      });
    }

    const gatewayDialog = $("gateway-dialog");
    const closeGatewayBtn = $("btn-close-gateway-dialog");
    if (closeGatewayBtn && gatewayDialog) {
      closeGatewayBtn.addEventListener("click", () => gatewayDialog.close());
    }
    if (gatewayDialog && !("closedBy" in HTMLDialogElement.prototype)) {
      const outsideDialog = (event, dlg) => {
        const rect = dlg.getBoundingClientRect();
        return (
          event.clientX < rect.left ||
          event.clientX > rect.right ||
          event.clientY < rect.top ||
          event.clientY > rect.bottom
        );
      };
      let pressedOutside = false;
      gatewayDialog.addEventListener("pointerdown", (event) => {
        pressedOutside = outsideDialog(event, gatewayDialog);
      });
      gatewayDialog.addEventListener("pointerup", (event) => {
        if (pressedOutside && outsideDialog(event, gatewayDialog)) {
          gatewayDialog.close();
        }
        pressedOutside = false;
      });
    }

    const continueDryRunBtn = $("btn-gw-continue-dryrun");
    if (continueDryRunBtn) {
      continueDryRunBtn.addEventListener("click", async () => {
        state.allowDryRunWithoutGateway = true;
        const pending = state.pendingFirstMessage;
        state.pendingFirstMessage = null;
        if (gatewayDialog && gatewayDialog.open) gatewayDialog.close();
        if (pending) {
          const studioInput = $("studio-input");
          if (studioInput && studioInput.value.trim() === pending) {
            studioInput.value = "";
          }
          try {
            await runDryTurn(pending);
          } catch (err) {
            appendFeed("error", "SUBMIT FAILED", err.message);
            showToast(err.message, true);
          }
        }
      });
    }

    const toggleKeyBtn = $("btn-toggle-gw-key");
    if (toggleKeyBtn) {
      toggleKeyBtn.addEventListener("click", () => {
        const keyInput = $("gw-api-key");
        if (!keyInput) return;
        const reveal = keyInput.type === "password";
        keyInput.type = reveal ? "text" : "password";
        toggleKeyBtn.setAttribute("aria-pressed", String(reveal));
        toggleKeyBtn.textContent = reveal ? "隐藏" : "显示";
      });
    }

    document.querySelectorAll('input[name="gw-storage-mode"]').forEach((radio) => {
      radio.addEventListener("change", syncGatewayStorageUi);
    });

    document.querySelectorAll("[data-studio-intent]").forEach((btn) => {
      btn.addEventListener("click", () => setStudioIntent(btn.dataset.studioIntent));
    });

    const inspectorBtn = $("btn-toggle-inspector");
    if (inspectorBtn) {
      inspectorBtn.addEventListener("click", () => {
        const collapsed = $("right-drawer").classList.contains("is-collapsed");
        setInspectorOpen(collapsed);
      });
    }
    const closeInspectorBtn = $("btn-close-inspector");
    if (closeInspectorBtn) closeInspectorBtn.addEventListener("click", () => setInspectorOpen(false));
    const engineChip = $("engine-chip");
    if (engineChip) engineChip.addEventListener("click", () => setInspectorOpen(true, "dispatch"));
    const drawerGeekBtn = $("btn-drawer-geek-mode");
    if (drawerGeekBtn) {
      drawerGeekBtn.addEventListener("click", () => {
        closeSettingsPopover();
        switchViewModeRemote("studio");
      });
    }

    document.querySelectorAll("[data-starter]").forEach((btn) => {
      btn.addEventListener("click", async () => {
        const kind = btn.dataset.starter;
        if (!state.activeSessionId) return;
        if (kind === "files") {
          await API.invokeTool(state.activeSessionId, {
            tool_name: "list_files",
            arguments: {},
            timestamp_ms: Date.now(),
          });
        } else if (kind === "diff") {
          await runDryTurn(
            "### 示例改动预览\n```diff\n-const theme = \"stiff-dashboard\";\n+const theme = \"warm-approachable-studio\";\n```"
          );
        } else if (kind === "engine") {
          await refreshEngine();
          setInspectorOpen(true, "dispatch");
        } else if (kind === "gateway") {
          setInspectorOpen(true, "gateway");
        }
      });
    });

    const btnModeStudio = $("btn-mode-studio");
    if (btnModeStudio) btnModeStudio.addEventListener("click", () => switchViewModeRemote("studio"));
    const btnModeGeek = $("btn-mode-geek");
    if (btnModeGeek) btnModeGeek.addEventListener("click", () => switchViewModeRemote("studio"));
    const openTuiBtn = $("btn-open-tui");
    if (openTuiBtn) {
      openTuiBtn.addEventListener("click", () => {
        closeSettingsPopover();
        runOpenNativeTui();
      });
    }
    $("btn-refresh-engine").addEventListener("click", (e) => {
      e.preventDefault();
      e.stopPropagation();
      refreshEngine();
    });
    $("btn-load-older").addEventListener("click", loadOlderRecords);
    $("tool-name-select").addEventListener("change", syncToolFormFields);
    syncToolFormFields();

    const reloadExtBtn = $("btn-reload-extensions");
    if (reloadExtBtn) {
      reloadExtBtn.addEventListener("click", async () => {
        try {
          await API.reloadExtensions();
          await refreshExtensions();
          showToast("已重新加载扩展清单");
        } catch (err) {
          showToast(err.message, true);
        }
      });
    }
    const sampleExtBtn = $("btn-install-sample-ext");
    if (sampleExtBtn) {
      sampleExtBtn.addEventListener("click", () => {
        installSampleExtension().catch((err) => showToast(err.message, true));
      });
    }
    const extForm = $("extension-install-form");
    if (extForm) {
      extForm.addEventListener("submit", async (e) => {
        e.preventDefault();
        const raw = $("ext-manifest-input").value.trim();
        let parsed;
        try {
          parsed = JSON.parse(raw);
        } catch (err) {
          showToast(`JSON 格式错误: ${err.message}`, true);
          return;
        }
        try {
          const view = await API.installExtension({
            manifest: parsed,
            enable: true,
            timestamp_ms: Date.now(),
          });
          await refreshExtensions();
          if (view.health === "incompatible" || view.health === "degraded") {
            showToast(`已隔离扩展 ${view.id}：${view.diagnostic || view.health}`, true);
          } else {
            showToast(`已安装扩展 ${view.id}`);
          }
        } catch (err) {
          showToast(`安装失败: ${err.message}`, true);
        }
      });
    }

    $("workspace-root-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      try {
        const res = await API.setWorkspace($("ws-root-input").value.trim());
        $("ws-root-input").value = res.workspace_root;
        const wsLabel = $("composer-workspace-label");
        if (wsLabel) wsLabel.textContent = workspaceBasename(res.workspace_root);
        showToast("已切换工作区沙箱");
      } catch (err) {
        showToast(`切换工作区失败: ${err.message}`, true);
      }
    });

    $("tool-invoke-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      if (!state.activeSessionId) return;
      const toolName = $("tool-name-select").value;
      const args = {};
      const pathVal = $("tool-arg-path").value.trim();
      const queryVal = $("tool-arg-query").value.trim();
      const contentVal = $("tool-arg-content").value;
      if (toolName === "list_files") {
        if (pathVal) args.path = pathVal;
      } else if (toolName === "read_file") {
        args.path = pathVal;
      } else if (toolName === "search_text") {
        args.query = queryVal;
        if (pathVal) args.path = pathVal;
      } else if (toolName === "write_file") {
        args.path = pathVal;
        args.content = contentVal;
      } else if (toolName === "run_command") {
        args.command = queryVal;
      }
      try {
        const res = await API.invokeTool(state.activeSessionId, {
          tool_name: toolName,
          arguments: args,
          timestamp_ms: Date.now(),
        });
        if (res.status === "approval_required") {
          showToast("操作需审批，请在对话流中确认 Diff");
        } else {
          showToast(`工具 ${toolName} 执行完成`);
        }
      } catch (err) {
        showToast(`工具调用失败: ${err.message}`, true);
      }
    });

    const GATEWAY_PRESETS = {
      openai: {
        provider_id: "openai",
        endpoint_url: "https://api.openai.com/v1",
        default_model: "gpt-4o-mini",
        api_format: "openai_compat",
        env_var: "OPENAI_API_KEY",
      },
      anthropic: {
        provider_id: "anthropic",
        endpoint_url: "https://api.anthropic.com",
        default_model: "claude-sonnet-4-5",
        api_format: "anthropic_messages",
        env_var: "ANTHROPIC_API_KEY",
      },
      deepseek: {
        provider_id: "deepseek",
        endpoint_url: "https://api.deepseek.com/v1",
        default_model: "deepseek-chat",
        api_format: "openai_compat",
        env_var: "DEEPSEEK_API_KEY",
      },
      gemini: {
        provider_id: "gemini",
        endpoint_url: "https://generativelanguage.googleapis.com/v1beta/openai",
        default_model: "gemini-2.5-flash",
        api_format: "openai_compat",
        env_var: "GEMINI_API_KEY",
      },
      ollama: {
        provider_id: "ollama",
        endpoint_url: "http://127.0.0.1:11434/v1",
        default_model: "qwen3:8b",
        api_format: "openai_compat",
        env_var: "",
      },
      custom: {
        provider_id: "custom",
        endpoint_url: "https://",
        default_model: "",
        api_format: "openai_compat",
        env_var: "CUSTOM_API_KEY",
      },
    };

    document.querySelectorAll("[data-gw-preset]").forEach((btn) => {
      btn.addEventListener("click", () => {
        const preset = GATEWAY_PRESETS[btn.dataset.gwPreset];
        if (!preset) return;
        $("gw-api-format").value = preset.api_format;
        $("gw-provider-id").value = preset.provider_id;
        $("gw-endpoint-url").value = preset.endpoint_url;
        $("gw-model").value = preset.default_model;
        if ($("gw-api-key-env") && preset.env_var !== undefined) {
          $("gw-api-key-env").value = preset.env_var;
        }
        setGatewayTestStatus("", "");
        if (btn.dataset.gwPreset === "custom" && $("gw-endpoint-url")) {
          $("gw-endpoint-url").focus();
        }
      });
    });

    const testGwBtn = $("btn-gw-test");
    if (testGwBtn) {
      testGwBtn.addEventListener("click", async () => {
        const endpoint = $("gw-endpoint-url").value.trim();
        if (!endpoint) {
          setGatewayTestStatus("warn", "请先填写接口地址后再测试连通性。");
          $("gw-endpoint-url").focus();
          return;
        }
        testGwBtn.disabled = true;
        setGatewayTestStatus("", "正在探测端点连通性…");
        try {
          const apiKey = $("gw-api-key").value.trim();
          const apiKeyEnv = $("gw-api-key-env") ? $("gw-api-key-env").value.trim() : "";
          const res = await API.testGateway({
            api_format: $("gw-api-format").value,
            provider_id: $("gw-provider-id").value.trim() || "custom",
            endpoint_url: endpoint,
            default_model: $("gw-model").value.trim() || "default",
            api_key: apiKey || null,
            api_key_env: apiKeyEnv || null,
          });
          if (res && res.ok) {
            setGatewayTestStatus("ok", res.message || "连接成功");
          } else if (res && res.reachable) {
            setGatewayTestStatus("warn", res.message || "端点可达，请检查参数");
          } else {
            setGatewayTestStatus("err", (res && res.message) || "无法连接到端点");
          }
        } catch (err) {
          setGatewayTestStatus("err", `测试失败：${err.message}`);
        } finally {
          testGwBtn.disabled = false;
        }
      });
    }

    $("gateway-config-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      const saveBtn = $("btn-gw-save");
      if (saveBtn) saveBtn.disabled = true;
      try {
        const apiKey = $("gw-api-key").value.trim();
        const apiKeyEnv = $("gw-api-key-env") ? $("gw-api-key-env").value.trim() : "";
        const isLocalSafe = Boolean($("gw-storage-local") && $("gw-storage-local").checked);
        const providerId = $("gw-provider-id").value.trim();
        const endpointUrl = $("gw-endpoint-url").value.trim();
        const defaultModel = $("gw-model").value.trim();
        const apiFormat = $("gw-api-format").value;

        await API.configureGateway({
          clear: false,
          api_format: apiFormat,
          provider_id: providerId,
          endpoint_url: endpointUrl,
          default_model: defaultModel,
          api_key: apiKey || null,
          api_key_env: isLocalSafe && apiKeyEnv ? apiKeyEnv : null,
        });

        if (isLocalSafe) {
          let baseCfg = {
            version: 1,
            sandbox_profile: "workspace_standard",
          };
          try {
            const currentCfg = await API.getConfig();
            if (currentCfg && currentCfg.config) baseCfg = { ...currentCfg.config };
          } catch {
            // Fallback to default config wrapper.
          }
          baseCfg.gateway = {
            provider_id: providerId,
            endpoint_url: endpointUrl,
            default_model: defaultModel,
            api_format: apiFormat,
            api_key_env: apiKeyEnv || null,
          };
          await API.saveUserConfig(baseCfg);
        }

        $("gw-api-key").value = "";
        const keyInput = $("gw-api-key");
        if (keyInput && keyInput.type !== "password") keyInput.type = "password";
        const toggleBtn = $("btn-toggle-gw-key");
        if (toggleBtn) {
          toggleBtn.setAttribute("aria-pressed", "false");
          toggleBtn.textContent = "显示";
        }

        await refreshGatewayStatus();
        const dlg = $("gateway-dialog");
        if (dlg && dlg.open) dlg.close();
        showToast(isLocalSafe ? "已启用并安全保存非密钥配置" : "已保存内存网关配置");

        const pending = state.pendingFirstMessage;
        state.pendingFirstMessage = null;
        if (pending && state.gateway && state.gateway.configured) {
          const studioInput = $("studio-input");
          if (studioInput && studioInput.value.trim() === pending) {
            studioInput.value = "";
          }
          await runLiveTurn(pending);
        }
      } catch (err) {
        setGatewayTestStatus("err", `保存失败：${err.message}`);
        showToast(`网关配置失败: ${err.message}`, true);
      } finally {
        if (saveBtn) saveBtn.disabled = false;
      }
    });

    $("btn-gw-clear").addEventListener("click", async () => {
      try {
        await API.configureGateway({ clear: true });
        setGatewayTestStatus("", "");
        await refreshGatewayStatus();
        showToast("已清空网关配置");
      } catch (err) {
        showToast(err.message, true);
      }
    });

    $("btn-toggle-new-session").addEventListener("click", () => {
      $("new-session-form").classList.toggle("is-hidden");
    });
    $("btn-cancel-new-session").addEventListener("click", () => {
      $("new-session-form").classList.add("is-hidden");
    });
    $("new-session-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      try {
        const sid = $("new-session-id").value.trim();
        await API.createSession({
          session_id: sid,
          model_id: $("new-model-id").value.trim(),
          provider_id: $("new-provider-id").value.trim(),
          timestamp_ms: Date.now(),
        });
        $("new-session-id").value = "";
        $("new-session-form").classList.add("is-hidden");
        await selectSession(sid);
        showToast(`已创建会话 ${sid}`);
      } catch (err) {
        showToast(err.message, true);
      }
    });

    document.querySelectorAll("[data-composer-tab]").forEach((btn) => {
      btn.addEventListener("click", () => {
        state.composerTab = btn.dataset.composerTab;
        document.querySelectorAll("[data-composer-tab]").forEach((b) =>
          b.classList.toggle("is-active", b === btn)
        );
        const input = $("studio-input");
        if (state.composerTab === "turn") {
          input.placeholder = "问 Axon Soma，或描述你想做的修改…";
        } else if (state.composerTab === "live") {
          input.placeholder = "通过已连接的模型开始实时对话…";
        } else if (state.composerTab === "dispatch") {
          input.placeholder = "描述要交给本地算力池 (:4771) 的任务…";
        } else {
          input.placeholder = "输入命令，如 /tools、/ls、/read hello.txt…";
        }
      });
    });

    document.querySelectorAll("[data-quick]").forEach((btn) => {
      btn.addEventListener("click", () => executeSlashCommand(btn.dataset.quick));
    });

    $("studio-composer-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      const inputEl = $("studio-input");
      const text = inputEl.value;
      if (!text.trim()) return;
      const trimmed = text.trim();
      try {
        if (trimmed.startsWith("/")) {
          inputEl.value = "";
          await executeSlashCommand(trimmed);
        } else if (state.studioIntent === "task") {
          if (!state.engineAvailable) {
            showToast("当前为独立单机模式（可选接入 Axon 算力池），请切回「对话」或启动 :4771 后重试");
            return;
          }
          inputEl.value = "";
          await runDispatch(trimmed, "readonly", null);
        } else if (state.gateway && state.gateway.configured) {
          inputEl.value = "";
          await runLiveTurn(trimmed);
        } else if (state.allowDryRunWithoutGateway) {
          inputEl.value = "";
          await runDryTurn(trimmed);
        } else {
          state.pendingFirstMessage = trimmed;
          openGatewayDialog({ fromFirstMessage: true });
        }
      } catch (err) {
        appendFeed("error", "SUBMIT FAILED", err.message);
        showToast(err.message, true);
      }
    });

    $("studio-input").addEventListener("keydown", (e) => {
      if (e.key === "Enter" && !e.shiftKey && !e.ctrlKey && !e.metaKey) {
        e.preventDefault();
        if (e.isComposing || e.keyCode === 229) return;
        $("studio-composer-form").requestSubmit();
      } else if (e.key === "Enter" && (e.ctrlKey || e.metaKey)) {
        e.preventDefault();
        $("studio-composer-form").requestSubmit();
      }
    });

    const geekPromptForm = $("geek-prompt-form");
    if (geekPromptForm) {
      geekPromptForm.addEventListener("submit", async (e) => {
        e.preventDefault();
        const geekInput = $("geek-input");
        if (!geekInput) return;
        const text = geekInput.value;
        if (!text.trim()) return;
        geekInput.value = "";
        try {
          if (text.trim().startsWith("/")) await executeSlashCommand(text);
          else await runDryTurn(text);
        } catch (err) {
          appendFeed("error", "ERR", err.message);
        }
      });
    }

    const filterBtn = $("btn-filter-sessions");
    const filterInput = $("session-filter-input");
    if (filterBtn && filterInput) {
      filterBtn.addEventListener("click", () => {
        const hidden = filterInput.classList.toggle("is-hidden");
        filterBtn.setAttribute("aria-expanded", String(!hidden));
        if (!hidden) {
          filterInput.focus();
        } else {
          filterInput.value = "";
          state.sessionFilter = "";
          renderSessions();
        }
      });
      filterInput.addEventListener("input", () => {
        state.sessionFilter = filterInput.value;
        renderSessions();
      });
    }

    const drawerHomeBtn = $("btn-drawer-home");
    if (drawerHomeBtn) drawerHomeBtn.addEventListener("click", () => setDrawerView("home"));

    const expandDrawerBtn = $("btn-expand-drawer");
    if (expandDrawerBtn) {
      expandDrawerBtn.addEventListener("click", () => {
        const drawer = $("right-drawer");
        if (!drawer) return;
        const expanded = drawer.classList.toggle("is-expanded");
        expandDrawerBtn.setAttribute("aria-pressed", String(expanded));
      });
    }

    document.querySelectorAll("[data-panel-launch]").forEach((btn) => {
      btn.addEventListener("click", () => {
        const target = btn.dataset.panelLaunch;
        if (target === "tui") runOpenNativeTui();
        else if (target === "gateway") openGatewayDialog();
        else if (target !== "geek") setDrawerView(target);
      });
    });

    document.querySelectorAll("[data-drawer-tab]").forEach((btn) => {
      btn.addEventListener("click", () => {
        setDrawerView(btn.dataset.drawerTab);
      });
    });

    $("memory-write-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      try {
        const tags = $("mem-tags")
          .value.split(",")
          .map((t) => t.trim())
          .filter(Boolean);
        const entry = await API.writeMemory({
          entry_id: `mem-${Date.now()}`,
          topic: $("mem-topic").value.trim(),
          scope: $("mem-scope").value,
          content: $("mem-content").value.trim(),
          source: "soma-desktop",
          session_id: state.activeSessionId,
          recorded_at_ms: Date.now(),
          trust_tier: $("mem-trust").value,
          verified: true,
          tags,
        });
        $("mem-content").value = "";
        appendFeed("memory", `MEMORY SAVED · ${entry.topic}`, entry.content, [
          `scope=${entry.scope}`,
          `trust=${entry.provenance.trust_tier}`,
        ]);
        showToast("已写入持久化记忆");
      } catch (err) {
        showToast(err.message, true);
      }
    });

    $("memory-recall-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      try {
        const hits = await API.recallMemory({
          query: $("recall-query").value.trim(),
          scope: null,
          tags: [],
          min_trust: null,
          include_superseded: false,
          limit: 8,
          max_total_bytes: null,
        });
        renderRecallHits(hits);
        showToast(`召回 ${hits.length} 条记忆`);
      } catch (err) {
        showToast(err.message, true);
      }
    });

    $("btn-export-audit").addEventListener("click", () =>
      runExportAudit().catch((err) => showToast(err.message, true))
    );

    $("btn-copy-audit").addEventListener("click", async () => {
      if (!state.lastAuditJson) return;
      try {
        await navigator.clipboard.writeText(state.lastAuditJson);
        showToast("已复制审计 JSON");
      } catch {
        showToast("复制失败，请手动选取", true);
      }
    });

    $("inspector-dispatch-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      try {
        await runDispatch(
          $("disp-prompt").value,
          $("disp-role").value,
          $("disp-workspace").value.trim() || null
        );
      } catch (err) {
        $("dispatch-result-box").textContent = err.message;
        showToast(err.message, true);
      }
    });

    const annForm = $("diff-annotation-form");
    if (annForm) {
      annForm.addEventListener("submit", async (e) => {
        e.preventDefault();
        if (!state.activeSessionId) return;
        const startLine = Number($("ann-start-line").value);
        const endLineRaw = $("ann-end-line").value.trim();
        const endLine = endLineRaw ? Number(endLineRaw) : null;
        try {
          await API.addAnnotation(state.activeSessionId, {
            file_path: $("ann-file-path").value.trim(),
            start_line: startLine,
            end_line: endLine,
            comment: $("ann-comment").value.trim(),
            timestamp_ms: Date.now(),
          });
          $("ann-comment").value = "";
          await refreshAnnotations();
          showToast("已暂存行级批注");
        } catch (err) {
          showToast(err.message, true);
        }
      });
    }

    const feedAnnBtn = $("btn-feed-annotations");
    if (feedAnnBtn) {
      feedAnnBtn.addEventListener("click", async () => {
        if (!state.activeSessionId) return;
        try {
          const dryRun = !(state.gateway && state.gateway.configured);
          await API.feedAnnotations(state.activeSessionId, {
            dry_run: dryRun,
            stream: !dryRun,
            clear_after_feed: true,
            timestamp_ms: Date.now(),
          });
          await refreshAnnotations();
          showToast("已将批注回喂 Agent");
        } catch (err) {
          showToast(err.message, true);
        }
      });
    }

    const clearAnnBtn = $("btn-clear-annotations");
    if (clearAnnBtn) {
      clearAnnBtn.addEventListener("click", async () => {
        if (!state.activeSessionId) return;
        try {
          await API.clearAnnotations(state.activeSessionId);
          await refreshAnnotations();
          showToast("已清空暂存批注");
        } catch (err) {
          showToast(err.message, true);
        }
      });
    }

    const loadDiffBtn = $("btn-load-diff");
    if (loadDiffBtn) {
      loadDiffBtn.addEventListener("click", async () => {
        const box = $("workspace-diff-box");
        try {
          const res = await API.getWorkspaceDiff();
          if (box) {
            box.textContent = res.unified_diff || res.diff || JSON.stringify(res, null, 2);
            box.classList.remove("is-hidden");
          }
        } catch (err) {
          showToast(err.message, true);
        }
      });
    }

    const applyWtForm = $("apply-worktree-form");
    if (applyWtForm) {
      applyWtForm.addEventListener("submit", async (e) => {
        e.preventDefault();
        const box = $("delivery-result-box");
        const files = $("apply-wt-files")
          .value.split(",")
          .map((s) => s.trim())
          .filter(Boolean);
        try {
          const res = await API.applyWorktree({
            worktree_path: $("apply-wt-path").value.trim(),
            files,
            confirm: Boolean($("apply-wt-confirm").checked),
          });
          if (box) {
            box.textContent = JSON.stringify(res, null, 2);
            box.classList.remove("is-hidden");
          }
          showToast($("apply-wt-confirm").checked ? "已应用 Worktree 改动" : "已生成 Worktree 预览");
        } catch (err) {
          showToast(err.message, true);
        }
      });
    }

    const commitForm = $("git-commit-form");
    if (commitForm) {
      commitForm.addEventListener("submit", async (e) => {
        e.preventDefault();
        const box = $("delivery-result-box");
        try {
          const res = await API.commitWorkspace({
            message: $("commit-message").value.trim(),
            confirm: Boolean($("commit-confirm").checked),
          });
          if (box) {
            box.textContent = JSON.stringify(res, null, 2);
            box.classList.remove("is-hidden");
          }
          showToast($("commit-confirm").checked ? "已提交到本地仓库（未 push）" : "已生成提交预览");
        } catch (err) {
          showToast(err.message, true);
        }
      });
    }

    const prDraftBtn = $("btn-pr-draft");
    if (prDraftBtn) {
      prDraftBtn.addEventListener("click", async () => {
        const box = $("delivery-result-box");
        try {
          const res = await API.createPrDraft({});
          if (box) {
            box.textContent = JSON.stringify(res, null, 2);
            box.classList.remove("is-hidden");
          }
          showToast("已生成 PR 草稿");
        } catch (err) {
          showToast(err.message, true);
        }
      });
    }

    window.addEventListener("keydown", (e) => {
      if (e.key === "Escape") {
        const dlg = $("gateway-dialog");
        const pop = $("settings-popover");
        if ((dlg && dlg.open) || (pop && pop.matches(":popover-open"))) {
          return;
        }
        const drawer = $("right-drawer");
        if (drawer && !drawer.classList.contains("is-collapsed")) {
          e.preventDefault();
          setInspectorOpen(false);
          const trigger = $("btn-toggle-inspector") || $("studio-input");
          if (trigger) trigger.focus();
          return;
        }
      }
      if (e.ctrlKey && !e.shiftKey && e.key.toLowerCase() === "k") {
        e.preventDefault();
        const studioInput = $("studio-input");
        if (studioInput) studioInput.focus();
      } else if (e.ctrlKey && !e.shiftKey && e.key.toLowerCase() === "b") {
        e.preventDefault();
        toggleSidebar();
      }
    });
  }

  async function bootstrap() {
    bindEvents();
    sendWindowHeartbeat();
    setInterval(sendWindowHeartbeat, 3000);
    window.addEventListener("pagehide", notifyWindowClosed);
    window.addEventListener("beforeunload", notifyWindowClosed);
    setSidebarCollapsed(window.innerWidth < 900);
    setInspectorOpen(false);
    if (window.matchMedia) {
      const mql = window.matchMedia("(prefers-color-scheme: dark)");
      mql.addEventListener("change", (e) => {
        syncThemeControls(currentThemeChoice(), e.matches);
      });
    }
    try {
      const meta = await API.getMeta();
      state.meta = meta;
      $("brand-meta").textContent = `v${meta.version} · ${meta.license}`;
      $("status-bridge-url").textContent = `bridge: ${meta.bridge_url} (${meta.mode})`;
      $("status-shell-info").textContent = `shell: ${meta.shell_kind}`;
    } catch (err) {
      showToast(`元信息读取失败: ${err.message}`, true);
    }

    try {
      await refreshSessions();
      if (!state.sessions.length) {
        await API.createSession({
          session_id: "default",
          model_id: "axon-default",
          provider_id: "axon-local",
          timestamp_ms: Date.now(),
        });
        await refreshSessions();
      }
      await selectSession(state.sessions[0].session_id);
    } catch (err) {
      appendFeed("error", "BOOTSTRAP FAILED", err.message);
      showToast(`初始化失败: ${err.message}`, true);
    }

    await refreshGatewayStatus();
    await refreshToolsOverview();
    await refreshExtensions();
    await refreshEngine();
    state.engineTimer = setInterval(refreshEngine, 10000);
  }

  document.addEventListener("DOMContentLoaded", bootstrap);
})();
