(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { API, state, el, $, showToast } = UI;

  const TAB_STORAGE_KEY = "soma.companionTab";
  const WIDTH_STORAGE_KEY = "soma.companionWidth";
  const URL_STORAGE_KEY = "soma.companionUrl";
  const SESSION_STATE_KEY = "soma.companionSessions.v1";
  const MAX_SESSION_STATES = 30;
  const VALID_TABS = new Set(["files", "terminal", "subagents", "browser", "plugins", "waiting"]);
  const MIN_WIDTH = 320;
  const BROWSER_LOAD_TIMEOUT_MS = 6000;

  let activeTab = "browser";
  let currentBrowserUrl = "";
  let currentSessionId = "";
  let browserLoadSeq = 0;
  let browserLoadTimer = null;
  let lastNormalizeError = null;
  let browserBannerDismissed = false;
  let sessionStates = loadSessionStates();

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

  function saveCurrentSessionState() {
    const sid = String(currentSessionId || state.activeSessionId || "").trim();
    if (!sid) return;
    sessionStates[sid] = {
      tab: VALID_TABS.has(activeTab) ? activeTab : "browser",
      open: isCompanionOpen(),
      fullscreen: isCompanionFullscreen(),
      browserUrl: currentBrowserUrl || "",
      updatedAt: Date.now(),
    };
    persistSessionStates();
  }

  function isCompanionOpen() {
    const elSide = $("companion-sidebar");
    return Boolean(elSide && !elSide.classList.contains("is-collapsed"));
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
    const hasScheme = /^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(text);
    if (hasScheme && !/^https?:\/\//i.test(text)) {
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
      if (myLoadSeq !== browserLoadSeq) return;
      showBrowserBanner(
        "warn",
        "页面加载超时或外站禁止内嵌（X-Frame-Options / CSP），请确认服务已启动或直接外部打开。"
      );
    }, BROWSER_LOAD_TIMEOUT_MS);
    return true;
  }

  function setCompanionTab(tabName) {
    const tab = VALID_TABS.has(tabName) ? tabName : "browser";
    activeTab = tab;
    try {
      localStorage.setItem(TAB_STORAGE_KEY, tab);
    } catch {
      // Ignore storage errors.
    }
    saveCurrentSessionState();
    const side = $("companion-sidebar");
    if (side) side.setAttribute("data-companion-tab", tab);

    document.querySelectorAll(".companion-tab[data-companion-tab]").forEach((btn) => {
      const active = btn.dataset.companionTab === tab;
      btn.classList.toggle("is-active", active);
      btn.setAttribute("aria-selected", String(active));
    });
    document.querySelectorAll(".companion-pane").forEach((pane) => {
      pane.classList.toggle("is-active", pane.id === `companion-pane-${tab}`);
    });

    if (tab === "files" && typeof UI.refreshCompanionFiles === "function") {
      UI.refreshCompanionFiles();
    }
    if (tab === "terminal" && typeof UI.refreshCompanionTerminal === "function") {
      UI.refreshCompanionTerminal();
    }
    if (tab === "subagents" && typeof UI.refreshCompanionSubagents === "function") {
      UI.refreshCompanionSubagents();
    }
    if (tab === "plugins") refreshCompanionPlugins();
    if (tab === "waiting") refreshCompanionWaiting();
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
    if (saved) {
      const savedUrl = saved.browserUrl ? normalizePreviewUrl(saved.browserUrl, { silent: true }) : "";
      const urlInput = $("companion-browser-url");
      if (savedUrl && savedUrl !== currentBrowserUrl) {
        currentBrowserUrl = savedUrl;
        if (urlInput) urlInput.value = savedUrl;
        if (isCompanionOpen() && activeTab === "browser") {
          loadBrowserUrl(savedUrl);
        }
      } else if (!savedUrl && urlInput && saved.browserUrl === "") {
        currentBrowserUrl = "";
        urlInput.value = "";
      }
      if (saved.tab && VALID_TABS.has(saved.tab)) {
        activeTab = saved.tab;
        if (isCompanionOpen()) {
          setCompanionTab(saved.tab);
        }
      }
    }
    if (typeof UI.restoreCompanionWorkspaceForSession === "function") {
      UI.restoreCompanionWorkspaceForSession(nextSid);
    }
  }

  function setCompanionOpen(open, tabName) {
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
      setCompanionTab(tabName || activeTab || "browser");
    } else {
      saveCurrentSessionState();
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
    try {
      const ov = await API.listExtensions();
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
      list.replaceChildren(
        el("div", { className: "empty-hint", text: `读取插件失败: ${err.message}` })
      );
    }
  }

  function updateWaitingBadge(totalCount) {
    const badge = $("companion-waiting-badge");
    if (!badge) return;
    badge.textContent = String(totalCount);
    badge.classList.toggle("is-hidden", totalCount <= 0);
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

  async function renderWaitingBgProcesses(container) {
    if (!container) return 0;
    if (!state.activeSessionId) {
      container.replaceChildren(el("div", { className: "empty-hint", text: "当前无活跃会话。" }));
      return 0;
    }
    try {
      const procs = await API.listBgProcesses(state.activeSessionId);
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
              await API.stopBgProcess(state.activeSessionId, id);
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
      container.replaceChildren(el("div", { className: "empty-hint", text: "当前会话无运行中的后台进程。" }));
      return 0;
    }
  }

  async function renderWaitingEngineJobs(container) {
    if (!container) return 0;
    try {
      const ov = await API.getEngineOverview();
      container.replaceChildren();
      if (!ov || !ov.available) {
        container.appendChild(
          el("div", { className: "empty-hint", text: "独立单机模式（未连接 :4771 算力池）。" })
        );
        return 0;
      }
      const jobsPayload = ov.jobs;
      const activeJobs = Array.isArray(jobsPayload && jobsPayload.active)
        ? jobsPayload.active
        : Array.isArray(jobsPayload && jobsPayload.jobs)
          ? jobsPayload.jobs.filter((j) => j.status === "running" || j.status === "queued")
          : [];
      const workers = Array.isArray(ov.swarm && ov.swarm.workers) ? ov.swarm.workers : [];
      const needsHumanWorkers = workers.filter((w) => w.state === "needs_human");

      if (!activeJobs.length && !needsHumanWorkers.length) {
        container.appendChild(
          el("div", { className: "empty-hint", text: "当前无排队或等待人工的异步任务。" })
        );
        return 0;
      }
      for (const w of needsHumanWorkers) {
        container.appendChild(
          el("article", { className: "companion-card is-waiting" }, [
            el("div", { className: "companion-card-head" }, [
              el("span", { className: "companion-card-title mono truncate", text: w.worker_id || w.id || "worker" }),
              el("span", { className: "badge badge-amber", text: "待人工" }),
            ]),
            w.reason ? el("div", { className: "companion-card-desc", text: String(w.reason) }) : null,
          ])
        );
      }
      for (const j of activeJobs.slice(0, 8)) {
        const id = j.jobId || j.job_id || j.id || "job";
        const st = String(j.status || j.state || "running");
        container.appendChild(
          el("article", { className: "companion-card" }, [
            el("div", { className: "companion-card-head" }, [
              el("span", { className: "companion-card-title mono truncate", text: id }),
              el("span", { className: "badge badge-cyan", text: st }),
            ]),
          ])
        );
      }
      return activeJobs.length + needsHumanWorkers.length;
    } catch {
      container.replaceChildren(
        el("div", { className: "empty-hint", text: "独立单机模式（未连接 :4771 算力池）。" })
      );
      return 0;
    }
  }

  async function refreshCompanionWaiting() {
    const apprCount = renderWaitingApprovals($("companion-waiting-approvals"));
    const [bgCount, jobCount] = await Promise.all([
      renderWaitingBgProcesses($("companion-waiting-bg")),
      renderWaitingEngineJobs($("companion-waiting-jobs")),
    ]);
    updateWaitingBadge(apprCount + bgCount + jobCount);
  }

  function bindCompanionSidebarEvents() {
    try {
      const savedTab = localStorage.getItem(TAB_STORAGE_KEY);
      if (savedTab && VALID_TABS.has(savedTab)) activeTab = savedTab;
    } catch {
      // Ignore storage errors.
    }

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
    });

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

    if (typeof UI.bindCompanionWorkspaceEvents === "function") {
      UI.bindCompanionWorkspaceEvents();
    }
    if (typeof UI.bindCompanionTerminalEvents === "function") {
      UI.bindCompanionTerminalEvents();
    }

    // Keep sidebar closed initially without stealing focus.
    setCompanionOpen(false);
  }

  Object.assign(UI, {
    isCompanionOpen,
    isCompanionFullscreen,
    setCompanionFullscreen,
    toggleCompanionFullscreen,
    isLoopbackPreviewUrl,
    setCompanionTab,
    setCompanionOpen,
    toggleCompanionSidebar,
    openSubagentInCompanion,
    openFilesInCompanion,
    openUrlInCompanion,
    syncCompanionForSession,
    refreshCompanionPlugins,
    refreshCompanionWaiting,
    bindCompanionSidebarEvents,
  });
})();
