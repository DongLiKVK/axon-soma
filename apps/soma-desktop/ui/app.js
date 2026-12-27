(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { API, CLIENT_ID, ALLOWED_IMAGE_TYPES, state, $, showToast } = UI;

  async function refreshSessions() {
    state.sessions = await API.listSessions();
    UI.renderSessions();
  }

  let globalErrorBoundaryInstalled = false;

  async function refreshActiveDetail() {
    const targetSession = state.activeSessionId;
    if (!targetSession) return;
    const mySeq = state.selectionSeq;
    try {
      const detail = await API.resumeSession(targetSession);
      if (mySeq !== state.selectionSeq || state.activeSessionId !== targetSession) return;
      state.activeDetail = detail;
      UI.renderHeaderAndRibbon(detail);
      if (!state.sseWasDisconnected && !state.turnRunning) {
        const summarySeq = Number(detail && detail.summary && detail.summary.last_seq);
        if (Number.isFinite(summarySeq) && summarySeq > (state.lastRenderedSeq || 0)) {
          state.lastRenderedSeq = summarySeq;
        }
      }
    } catch (err) {
      if (mySeq !== state.selectionSeq || state.activeSessionId !== targetSession) return;
      UI.recordRuntimeError("refreshActiveDetail", err);
    }
  }

  async function refreshAnnotationsGuarded(expectedSessionId, expectedSeq) {
    const targetSession = expectedSessionId || state.activeSessionId;
    if (!targetSession) return;
    const targetSeq = expectedSeq !== undefined ? expectedSeq : state.selectionSeq;
    try {
      const list = await API.listAnnotations(targetSession);
      if (targetSeq !== state.selectionSeq || state.activeSessionId !== targetSession) return;
      UI.renderAnnotations(Array.isArray(list) ? list : []);
    } catch (err) {
      if (targetSeq !== state.selectionSeq || state.activeSessionId !== targetSession) return;
      UI.recordRuntimeError("refreshAnnotations", err);
    }
  }

  function isEmptyQuickSessionSummary(summary) {
    if (!summary || !summary.session_id) return false;
    const id = String(summary.session_id);
    if (id === "default" || !id.startsWith("chat-")) return false;
    if (Number(summary.turn_count || 0) > 0) return false;
    const meta = typeof UI.getSessionMeta === "function" ? UI.getSessionMeta(id) : null;
    if (meta && (meta.running || Number(meta.pendingApprovals || 0) > 0)) return false;
    return true;
  }

  function hasSavedDraft(sessionId) {
    if (!sessionId || !state.sessionDrafts) return false;
    const draft = state.sessionDrafts.get(sessionId);
    return Boolean(draft && String(draft).trim().length > 0);
  }

  async function discardEmptySessionIfUnused(sessionId) {
    if (!sessionId || sessionId === state.activeSessionId) return;
    if (hasSavedDraft(sessionId)) return;
    const summary = Array.isArray(state.sessions)
      ? state.sessions.find((s) => s && s.session_id === sessionId)
      : null;
    if (!isEmptyQuickSessionSummary(summary)) return;
    if (
      state.activeDetail &&
      state.activeDetail.summary &&
      state.activeDetail.summary.session_id === sessionId &&
      Number(state.activeDetail.summary.turn_count || 0) > 0
    ) {
      return;
    }
    try {
      await API.deleteSession(sessionId);
      state.sessions = state.sessions.filter((s) => s && s.session_id !== sessionId);
      if (state.sessionMeta && typeof state.sessionMeta.delete === "function") {
        state.sessionMeta.delete(sessionId);
      }
      UI.renderSessions();
    } catch {
      // Ignore if session gained turns, is active, or was already removed.
    }
  }

  async function selectSession(sessionId, animate, opts) {
    const adoptSessionMode = Boolean(opts && opts.adoptSessionMode);
    const prevSessionId = state.activeSessionId;
    if (prevSessionId && prevSessionId !== sessionId && typeof UI.saveSessionDraft === "function") {
      UI.saveSessionDraft(prevSessionId);
    }
    const prevTurnCount =
      state.activeDetail &&
      state.activeDetail.summary &&
      state.activeDetail.summary.session_id === prevSessionId
        ? Number(state.activeDetail.summary.turn_count || 0)
        : null;
    if (state.activeSessionAbort && typeof state.activeSessionAbort.abort === "function") {
      try { state.activeSessionAbort.abort(); } catch {}
    }
    const abortCtrl = typeof AbortController === "function" ? new AbortController() : null;
    state.activeSessionAbort = abortCtrl;
    const mySeq = ++state.selectionSeq;
    const isStale = () =>
      mySeq !== state.selectionSeq ||
      state.activeSessionId !== sessionId ||
      Boolean(abortCtrl && abortCtrl.signal.aborted);

    state.activeSessionId = sessionId;
    state.lastRenderedSeq = 0;
    state.sseWasDisconnected = false;
    state.streamAutoScroll = true;
    state.streamHasUnread = false;

    let detail = null;
    try {
      detail = await API.attachClient(sessionId, {
        client_id: CLIENT_ID,
        surface: state.viewMode,
        attached_at_ms: Date.now(),
        switch_view_mode: !adoptSessionMode,
      });
    } catch (err) {
      if (isStale()) return;
      UI.recordRuntimeError("selectSession.attachClient", err, {
        toast: true,
        toastPrefix: "切换会话失败",
      });
      return;
    }
    if (isStale()) return;
    state.activeDetail = detail;
    UI.renderHeaderAndRibbon(detail);

    // Cross-workspace session auto-sync: align sandbox workspace when switching projects.
    const sessionWs =
      detail && detail.summary && detail.summary.workspace_root
        ? String(detail.summary.workspace_root).trim()
        : "";
    if (
      sessionWs &&
      typeof UI.normalizeWsPathKey === "function" &&
      UI.normalizeWsPathKey(sessionWs) !== UI.normalizeWsPathKey(state.workspaceRoot || "")
    ) {
      try {
        const synced = await API.setWorkspace(sessionWs);
        if (!isStale() && synced && synced.workspace_root && typeof UI.onWorkspaceChanged === "function") {
          UI.onWorkspaceChanged(synced.workspace_root, { skipSessionRefresh: true });
          showToast(`已随会话切换工作区：${UI.workspaceBasename(synced.workspace_root)}`);
        }
      } catch {
        // Non-blocking: old session workspace might no longer exist on disk.
      }
    }

    let page = null;
    let recordsFetched = false;
    try {
      page = await API.listSessionRecords(sessionId, { limit: 50 });
      recordsFetched = true;
    } catch (err) {
      if (isStale()) return;
      UI.recordRuntimeError("selectSession.listSessionRecords", err);
      page = {
        records: (detail.records || []).slice(-50),
        has_more: false,
        oldest_seq: null,
        total_records: (detail.records || []).length,
      };
    }
    if (isStale()) return;
    UI.resetFeed(detail, page, animate);
    {
      const recs = page && Array.isArray(page.records) ? page.records : [];
      let maxSeq = 0;
      for (const rec of recs) {
        const s = Number(rec && rec.seq);
        if (Number.isFinite(s) && s > maxSeq) maxSeq = s;
      }
      if (recordsFetched && recs.length === 0) {
        const summarySeq = Number(detail && detail.summary && detail.summary.last_seq);
        if (Number.isFinite(summarySeq) && summarySeq > maxSeq) maxSeq = summarySeq;
      }
      state.lastRenderedSeq = maxSeq;
    }

    state.pendingApprovals.clear();
    state.approvalCards.clear();
    state.planReviewCards.clear();
    UI.updateApprovalsBadge();
    try {
      const approvals = await API.listApprovals(sessionId);
      if (isStale()) return;
      const list = Array.isArray(approvals) ? approvals : [];
      UI.getSessionMeta(sessionId).pendingApprovals = list.length;
      for (const appr of list) UI.renderApprovalCard(appr);
    } catch (err) {
      if (isStale()) return;
      UI.recordRuntimeError("selectSession.listApprovals", err);
    }
    API.getUsageCalls(sessionId)
      .then((data) => {
        if (isStale()) return;
        const b = (data && data.breakdown) || {};
        const calls = Array.isArray(data && data.calls) ? data.calls : [];
        const meta = UI.getSessionMeta(sessionId);
        if (typeof b.real_cache_hit_rate_pct === "number" && !Number.isNaN(b.real_cache_hit_rate_pct)) {
          meta.cacheHitRatePct = b.real_cache_hit_rate_pct;
        } else if (typeof b.overall_cache_hit_rate_pct === "number" && !Number.isNaN(b.overall_cache_hit_rate_pct)) {
          meta.cacheHitRatePct = b.overall_cache_hit_rate_pct;
        } else if (calls.length) {
          const last = calls[calls.length - 1];
          if (last && Number(last.input_tokens || 0) > 0) {
            meta.cacheHitRatePct =
              (Number(last.cached_input_tokens || 0) / Number(last.input_tokens)) * 100;
          }
        }
        UI.renderSessions();
      })
      .catch((err) => {
        if (isStale()) return;
        UI.recordRuntimeError("selectSession.getUsageCalls", err);
      });
    if (
      adoptSessionMode &&
      (detail.summary.view_mode === "studio" || detail.summary.view_mode === "geek_tui")
    ) {
      UI.applyViewMode(detail.summary.view_mode, true);
    }
    await refreshSessions();
    if (isStale()) return;
    if (
      prevSessionId &&
      prevSessionId !== sessionId &&
      (prevTurnCount === null || prevTurnCount === 0)
    ) {
      void discardEmptySessionIfUnused(prevSessionId);
    }
    await refreshAnnotationsGuarded(sessionId, mySeq);
    if (isStale()) return;
    if ($("pane-tokens") && $("pane-tokens").classList.contains("is-active")) {
      UI.refreshUsageCalls();
    }
    if ($("pane-checkpoints") && $("pane-checkpoints").classList.contains("is-active")) {
      UI.refreshCheckpoints();
    }
    if ($("pane-harness") && $("pane-harness").classList.contains("is-active")) {
      UI.refreshHarnessPanel();
    }
    if ($("pane-memory") && $("pane-memory").classList.contains("is-active")) {
      UI.refreshEvolvedCandidates();
    }
    UI.refreshLspStatus();
    UI.refreshModelTier();
    if (typeof UI.refreshLatestRace === "function") UI.refreshLatestRace();
    if (typeof UI.refreshTodoPanel === "function") {
      Promise.resolve(UI.refreshTodoPanel(sessionId)).catch(() => {});
    }
    if (typeof UI.refreshPendingQuestion === "function") {
      Promise.resolve(UI.refreshPendingQuestion(sessionId)).catch(() => {});
    }
    if (typeof UI.refreshContextMeter === "function") {
      Promise.resolve(UI.refreshContextMeter(sessionId)).catch(() => {});
    }
    API.getPlanReview(sessionId)
      .then((plan) => {
        if (isStale()) return;
        if (plan && plan.status === "pending") {
          UI.renderPlanReviewCard(plan);
        }
      })
      .catch((err) => {
        if (isStale()) return;
        UI.recordRuntimeError("selectSession.getPlanReview", err);
      });
    if (isStale()) return;
    UI.connectSse(sessionId);
    if (typeof UI.restoreSessionDraft === "function") {
      UI.restoreSessionDraft(sessionId);
    }
    if (typeof UI.renderQueueDock === "function") {
      UI.renderQueueDock();
    }
    if (typeof UI.updateScrollBottomButton === "function") {
      UI.updateScrollBottomButton();
    }
    if (typeof UI.syncCompanionForSession === "function") {
      UI.syncCompanionForSession(sessionId);
    }
    if (typeof UI.isCompanionOpen === "function" && UI.isCompanionOpen()) {
      UI.refreshCompanionWaiting();
      if (typeof UI.refreshCompanionSubagents === "function") {
        UI.refreshCompanionSubagents();
      }
      const cSide = $("companion-sidebar");
      if (
        cSide &&
        cSide.getAttribute("data-companion-tab") === "files" &&
        typeof UI.refreshCompanionFiles === "function"
      ) {
        UI.refreshCompanionFiles();
      }
    }
    if (state.viewMode === "studio" && !document.querySelector("dialog[open]")) {
      UI.setInspectorOpen(false);
      const input = $("studio-input");
      if (input && typeof input.focus === "function") input.focus();
    } else if (state.viewMode === "geek_tui" && !document.querySelector("dialog[open]")) {
      const geekInput = $("geek-input");
      if (geekInput && typeof geekInput.focus === "function") geekInput.focus();
    }
  }

  async function createQuickSession() {
    const cur = Array.isArray(state.sessions)
      ? state.sessions.find((s) => s && s.session_id === state.activeSessionId)
      : null;
    if (
      cur &&
      isEmptyQuickSessionSummary(cur) &&
      (!state.activeDetail ||
        !state.activeDetail.summary ||
        state.activeDetail.summary.session_id !== cur.session_id ||
        Number(state.activeDetail.summary.turn_count || 0) === 0)
    ) {
      const input = state.viewMode === "geek_tui" ? $("geek-input") : $("studio-input");
      if (input) input.focus();
      return;
    }
    const sid = `chat-${String(Date.now()).slice(-6)}`;
    try {
      await API.createSession({
        session_id: sid,
        model_id: "axon-default",
        provider_id: "axon-local",
        timestamp_ms: Date.now(),
      });
      await selectSession(sid, true);
      const input = state.viewMode === "geek_tui" ? $("geek-input") : $("studio-input");
      if (input) input.focus();
    } catch (err) {
      showToast(`新建对话失败: ${err.message}`, true);
    }
  }

  async function refreshClientAndPlugins(opts) {
    if (opts && opts.hardReload) {
      try {
        await Promise.race([
          API.reloadExtensions(),
          new Promise((resolve) => setTimeout(resolve, 800)),
        ]);
      } catch {
        // Reload page anyway to recover from a stuck UI.
      }
      window.location.reload();
      return;
    }

    const btn = $("btn-rail-refresh");
    if (btn) {
      if (btn.disabled) return;
      btn.disabled = true;
      btn.classList.add("is-spinning");
    }

    try {
      const preserveStream = Boolean(state.turnRunning);
      if (!preserveStream) {
        UI.setTurnRunning(false);
        UI.hidePrefillHeartbeat();
        state.streamingCard = null;
        state.reasoningCard = null;
        state.toolOutputCard = null;
      }
      if (typeof UI.closeComposerSuggest === "function") UI.closeComposerSuggest();

      let reloadError = null;
      try {
        await API.reloadExtensions();
      } catch (err) {
        reloadError = err;
      }

      await Promise.allSettled([
        refreshSessions(),
        preserveStream ? Promise.resolve() : refreshActiveDetail(),
        UI.refreshExtensions(),
        UI.refreshToolsOverview(),
        UI.refreshGatewayStatus(),
        UI.refreshLspStatus(),
        UI.refreshEngine(),
        API.getConfig()
          .then((cfg) => UI.renderConfigAndSandbox(cfg))
          .catch((err) => UI.recordRuntimeError("refreshClientAndPlugins.getConfig", err)),
      ]);

      if (!preserveStream && state.activeSessionId) {
        UI.connectSse(state.activeSessionId);
      }

      if (reloadError) {
        showToast(`状态已刷新，但插件重载失败: ${reloadError.message}`, true);
      } else if (preserveStream) {
        showToast("已热刷新扩展与状态（当前流式输出不受影响）");
      } else {
        showToast("已刷新客户端状态并重载扩展插件（Shift+点击可硬重载）");
      }
    } finally {
      if (btn) {
        btn.classList.remove("is-spinning");
        btn.disabled = false;
      }
    }
  }

  async function switchViewModeRemote(targetMode) {
    if (!state.activeSessionId) {
      UI.applyViewMode(targetMode, false);
      if (targetMode === "studio" || targetMode === "geek_tui") {
        try { localStorage.setItem("soma.viewMode", targetMode); } catch {}
      }
      return;
    }
    try {
      const summary = await API.switchViewMode(state.activeSessionId, targetMode);
      UI.applyViewMode(summary.view_mode, false);
      if (summary.view_mode === "studio" || summary.view_mode === "geek_tui") {
        try { localStorage.setItem("soma.viewMode", summary.view_mode); } catch {}
      }
      await refreshSessions();
      showToast(`已切换至 ${summary.view_mode}`);
    } catch (err) {
      showToast(`切换失败: ${err.message}`, true);
    }
  }

  function bindEvents() {
    const osDark = window.matchMedia ? window.matchMedia("(prefers-color-scheme: dark)").matches : true;
    UI.syncThemeControls(UI.currentThemeChoice(), osDark);

    $("btn-theme-toggle").addEventListener("click", UI.toggleThemeComfort);
    document.querySelectorAll("[data-theme-choice]").forEach((btn) => {
      btn.addEventListener("click", () => UI.setThemeOverride(btn.dataset.themeChoice));
    });
    window.addEventListener("storage", (e) => {
      if (e.key === "color-scheme") {
        const meta = document.querySelector('meta[name="color-scheme"]');
        const choice = UI.currentThemeChoice();
        if (meta) meta.content = choice === "system" ? "light dark" : choice;
        UI.syncThemeControls(choice, UI.effectiveIsDark());
      }
    });

    const brandStudioBtn = $("btn-brand-mode-studio");
    if (brandStudioBtn) {
      brandStudioBtn.addEventListener("click", () => switchViewModeRemote("geek_tui"));
    }
    const brandGeekBtn = $("btn-brand-mode-geek");
    if (brandGeekBtn) {
      brandGeekBtn.addEventListener("click", () => switchViewModeRemote("studio"));
    }
    const railRefreshBtn = $("btn-rail-refresh");
    if (railRefreshBtn) {
      railRefreshBtn.addEventListener("click", (e) => {
        refreshClientAndPlugins({ hardReload: Boolean(e.shiftKey) });
      });
    }
    const sidebarBtn = $("btn-toggle-sidebar");
    if (sidebarBtn) sidebarBtn.addEventListener("click", () => UI.setSidebarCollapsed(true));
    const expandSidebarBtn = $("btn-expand-sidebar");
    if (expandSidebarBtn) expandSidebarBtn.addEventListener("click", () => UI.setSidebarCollapsed(false));

    const quickNewBtn = $("btn-quick-new-chat");
    if (quickNewBtn) quickNewBtn.addEventListener("click", createQuickSession);
    const stageNewBtn = $("btn-stage-new-chat");
    if (stageNewBtn) stageNewBtn.addEventListener("click", createQuickSession);

    const sandboxPill = $("sandbox-boundary-pill");
    if (sandboxPill) {
      sandboxPill.addEventListener("click", () => {
        UI.setInspectorOpen(true, "harness");
        UI.refreshHarnessPanel();
      });
    }
    const geekSandboxPill = $("geek-sandbox-pill");
    if (geekSandboxPill) {
      geekSandboxPill.addEventListener("click", () => {
        UI.setInspectorOpen(true, "harness");
        UI.refreshHarnessPanel();
      });
    }

    document.querySelectorAll("[data-usage-filter]").forEach((btn) => {
      btn.addEventListener("click", () => {
        UI.setUsageProvenanceFilter(btn.dataset.usageFilter || "all");
      });
    });

    const navChat = $("nav-chat");
    if (navChat) {
      navChat.addEventListener("click", () => {
        UI.setInspectorOpen(false);
        const input = $("studio-input");
        if (input && typeof input.focus === "function") input.focus();
      });
    }
    const navControl = $("nav-control");
    if (navControl) navControl.addEventListener("click", () => UI.setInspectorOpen(true, "tokens"));
    const navMemory = $("nav-memory");
    if (navMemory) navMemory.addEventListener("click", () => UI.setInspectorOpen(true, "memory"));
    const navTools = $("nav-tools");
    if (navTools) navTools.addEventListener("click", () => UI.setInspectorOpen(true, "tools"));
    const navDispatch = $("nav-dispatch");
    if (navDispatch) navDispatch.addEventListener("click", () => UI.setInspectorOpen(true, "dispatch"));
    const navGeek = $("nav-geek");
    if (navGeek) navGeek.addEventListener("click", () => switchViewModeRemote("geek_tui"));

    const hideComposerAddPopover = () => {
      const pop = $("composer-add-popover");
      if (pop && typeof pop.hidePopover === "function" && pop.matches(":popover-open")) {
        pop.hidePopover();
      }
    };

    const captureAndAttach = async (mode) => {
      hideComposerAddPopover();
      showToast(mode === "fullscreen" ? "正在截取全屏…" : "正在启动框选截图…（按 Esc 取消）");
      try {
        const res = await API.captureScreenshot(mode);
        if (!res || res.cancelled) {
          showToast("已取消截图");
          return;
        }
        if (!res.ok || !res.data_base64) {
          showToast((res && res.error) || "截图失败", true);
          return;
        }
        const mediaType = res.media_type || "image/png";
        const filename = res.filename || `screenshot-${Date.now()}.png`;
        const meta = await API.uploadAttachment({
          filename,
          media_type: mediaType,
          data_base64: res.data_base64,
        });
        const dataUrl = `data:${mediaType};base64,${res.data_base64}`;
        state.stagedAttachments.push({
          id: meta.id,
          filename: meta.filename || filename,
          media_type: meta.media_type || mediaType,
          data_url: dataUrl,
        });
        if (typeof UI.renderStagedAttachments === "function") UI.renderStagedAttachments();
        if (typeof UI.syncComposerSendState === "function") UI.syncComposerSendState();
        showToast(`已附加截图：${meta.filename || filename}`);
      } catch (err) {
        showToast(`截图附加失败: ${err.message}`, true);
      }
    };

    const capRegionBtn = $("btn-composer-capture-region");
    if (capRegionBtn) capRegionBtn.addEventListener("click", () => captureAndAttach("region"));
    const capFullBtn = $("btn-composer-capture-full");
    if (capFullBtn) capFullBtn.addEventListener("click", () => captureAndAttach("fullscreen"));
    const addImgBtn = $("btn-composer-add-image");
    if (addImgBtn) {
      addImgBtn.addEventListener("click", () => {
        hideComposerAddPopover();
        const attachInput = $("composer-attachment-input");
        if (attachInput) attachInput.click();
      });
    }
    const addTermBtn = $("btn-composer-add-terminal");
    if (addTermBtn) {
      addTermBtn.addEventListener("click", () => {
        hideComposerAddPopover();
        if (typeof UI.setCompanionOpen === "function") UI.setCompanionOpen(true, "terminal");
      });
    }
    const addToolsBtn = $("btn-composer-add-tools");
    if (addToolsBtn) {
      addToolsBtn.addEventListener("click", () => {
        hideComposerAddPopover();
        UI.setInspectorOpen(true, "tools");
      });
    }

    const notifyToggle = $("toggle-desktop-notify");
    if (notifyToggle) {
      try {
        const saved = localStorage.getItem("soma.desktopNotify");
        state.desktopNotifyEnabled = saved === null ? true : saved === "true";
      } catch {
        state.desktopNotifyEnabled = true;
      }
      notifyToggle.checked = Boolean(state.desktopNotifyEnabled);
      notifyToggle.addEventListener("change", () => {
        state.desktopNotifyEnabled = Boolean(notifyToggle.checked);
        try {
          localStorage.setItem("soma.desktopNotify", String(state.desktopNotifyEnabled));
        } catch {}
        showToast(state.desktopNotifyEnabled ? "已开启系统通知" : "已关闭系统通知");
      });
    }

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

    const menuTools = $("menu-open-tools");
    if (menuTools) menuTools.addEventListener("click", () => { UI.closeSettingsPopover(); UI.setInspectorOpen(true, "tools"); });
    const menuExtensions = $("menu-open-extensions");
    if (menuExtensions) menuExtensions.addEventListener("click", () => { UI.closeSettingsPopover(); UI.setInspectorOpen(true, "extensions"); UI.refreshExtensions(); });
    const menuMemory = $("menu-open-memory");
    if (menuMemory) menuMemory.addEventListener("click", () => { UI.closeSettingsPopover(); UI.setInspectorOpen(true, "memory"); });
    const menuDispatch = $("menu-open-dispatch");
    if (menuDispatch) menuDispatch.addEventListener("click", () => { UI.closeSettingsPopover(); UI.setInspectorOpen(true, "dispatch"); });
    const menuTokens = $("menu-open-tokens");
    if (menuTokens) menuTokens.addEventListener("click", () => { UI.closeSettingsPopover(); UI.setInspectorOpen(true, "tokens"); });
    const menuCheckpoints = $("menu-open-checkpoints");
    if (menuCheckpoints) menuCheckpoints.addEventListener("click", () => { UI.closeSettingsPopover(); UI.setInspectorOpen(true, "checkpoints"); });
    const menuHarness = $("menu-open-harness");
    if (menuHarness) menuHarness.addEventListener("click", () => { UI.closeSettingsPopover(); UI.setInspectorOpen(true, "harness"); });
    const menuAudit = $("menu-open-audit");
    if (menuAudit) menuAudit.addEventListener("click", () => { UI.closeSettingsPopover(); UI.setInspectorOpen(true, "audit"); });
    const copyDiagBtn = $("btn-copy-diagnostics");
    if (copyDiagBtn) copyDiagBtn.addEventListener("click", UI.copyDiagnosticsReport);

    UI.bindGatewayDrawerEvents();

    const attachBtn = $("btn-composer-attach");
    const attachInput = $("composer-attachment-input");
    if (attachBtn && attachInput) {
      attachBtn.addEventListener("click", () => attachInput.click());
      attachInput.addEventListener("change", async () => {
        const files = Array.from(attachInput.files || []);
        attachInput.value = "";
        for (const file of files) {
          await UI.uploadImageFile(file);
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
          if (file) await UI.uploadImageFile(file);
        }
      });
    }

    const refreshUsageBtn = $("btn-refresh-usage-calls");
    if (refreshUsageBtn) refreshUsageBtn.addEventListener("click", () => UI.refreshUsageCalls());

    const refreshCpBtn = $("btn-refresh-checkpoints");
    if (refreshCpBtn) refreshCpBtn.addEventListener("click", () => UI.refreshCheckpoints());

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
          await UI.refreshCheckpoints();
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
    if (refreshHarnessBtn) refreshHarnessBtn.addEventListener("click", () => UI.refreshHarnessPanel());

    const lspPill = $("lsp-status-pill");
    if (lspPill) lspPill.addEventListener("click", () => UI.refreshLspStatus());

    const tierSelect = $("composer-tier-select");
    if (tierSelect) {
      tierSelect.addEventListener("change", async () => {
        if (!state.activeSessionId) return;
        const prev = state.modelTier || "executor";
        const nextTier = tierSelect.value;
        try {
          const view = await API.setModelTier(state.activeSessionId, nextTier);
          state.modelTier = (view && view.tier) || nextTier;
          tierSelect.value = state.modelTier;
          const eff = view && view.effective_model ? ` · ${view.effective_model}` : "";
          tierSelect.title = `模型路由档位: ${state.modelTier}${eff}`;
          showToast(`已切换模型档位：${state.modelTier}${eff}`);
        } catch (err) {
          tierSelect.value = prev;
          showToast(`切换模型档位失败: ${err.message}`, true);
        }
      });
    }

    const reflectBtn = $("btn-run-reflect");
    if (reflectBtn) reflectBtn.addEventListener("click", () => UI.runSessionReflection());

    const refreshCandidatesBtn = $("btn-refresh-candidates");
    if (refreshCandidatesBtn) {
      refreshCandidatesBtn.addEventListener("click", () => UI.refreshEvolvedCandidates());
    }

    const rulesForm = $("permission-rules-form");
    if (rulesForm) {
      rulesForm.addEventListener("submit", async (e) => {
        e.preventDefault();
        try {
          const saved = await API.savePermissionRules({
            allow_tools: UI.parseRuleListInput($("rule-allow-tools").value),
            deny_tools: UI.parseRuleListInput($("rule-deny-tools").value),
            allow_command_prefixes: UI.parseRuleListInput($("rule-allow-cmd").value),
            deny_command_prefixes: UI.parseRuleListInput($("rule-deny-cmd").value),
            allow_write_globs: UI.parseRuleListInput($("rule-allow-globs").value),
            deny_write_globs: UI.parseRuleListInput($("rule-deny-globs").value),
          });
          UI.populatePermissionRulesForm(saved);
          showToast("已保存权限规则");
        } catch (err) {
          showToast(`保存规则失败: ${err.message}`, true);
        }
      });
    }

    const inspectorBtn = $("btn-toggle-inspector");
    if (inspectorBtn) {
      inspectorBtn.addEventListener("click", () => {
        if (typeof UI.toggleCompanionSidebar === "function") UI.toggleCompanionSidebar();
      });
    }
    const subpageCompanionBtn = $("btn-subpage-toggle-companion");
    if (subpageCompanionBtn) {
      subpageCompanionBtn.addEventListener("click", () => {
        if (typeof UI.toggleCompanionSidebar === "function") UI.toggleCompanionSidebar();
      });
    }
    if (typeof UI.bindCompanionSidebarEvents === "function") {
      UI.bindCompanionSidebarEvents();
    }
    const closeInspectorBtn = $("btn-close-inspector");
    if (closeInspectorBtn) closeInspectorBtn.addEventListener("click", () => UI.setInspectorOpen(false));
    const engineChip = $("engine-chip");
    if (engineChip) engineChip.addEventListener("click", () => UI.setInspectorOpen(true, "dispatch"));
    const drawerGeekBtn = $("btn-drawer-geek-mode");
    if (drawerGeekBtn) {
      drawerGeekBtn.addEventListener("click", () => {
        UI.closeSettingsPopover();
        switchViewModeRemote("geek_tui");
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
          await UI.runDryTurn(
            "### 示例改动预览\n```diff\n-const theme = \"stiff-dashboard\";\n+const theme = \"warm-approachable-studio\";\n```"
          );
        } else if (kind === "engine") {
          await UI.refreshEngine();
          UI.setInspectorOpen(true, "dispatch");
        } else if (kind === "gateway") {
          UI.setInspectorOpen(true, "gateway");
        }
      });
    });

    const btnModeStudio = $("btn-mode-studio");
    if (btnModeStudio) btnModeStudio.addEventListener("click", () => switchViewModeRemote("studio"));
    const btnModeGeek = $("btn-mode-geek");
    if (btnModeGeek) btnModeGeek.addEventListener("click", () => switchViewModeRemote("geek_tui"));
    $("btn-refresh-engine").addEventListener("click", (e) => {
      e.preventDefault();
      e.stopPropagation();
      UI.refreshEngine();
    });
    const refreshSlotsBtn = $("btn-refresh-healthy-slots");
    if (refreshSlotsBtn) {
      refreshSlotsBtn.addEventListener("click", () => UI.refreshHealthySlots());
    }
    const refreshRaceBtn = $("btn-refresh-race");
    if (refreshRaceBtn) {
      refreshRaceBtn.addEventListener("click", () => UI.refreshLatestRace());
    }
    const racePreviewBtn = $("btn-race-preview-apply");
    if (racePreviewBtn) {
      racePreviewBtn.addEventListener("click", () => UI.previewRaceWinnerApply());
    }
    const raceConfirmBtn = $("btn-race-confirm-apply");
    if (raceConfirmBtn) {
      raceConfirmBtn.addEventListener("click", () => UI.confirmRaceWinnerApply());
    }
    $("btn-load-older").addEventListener("click", UI.loadOlderRecords);
    $("tool-name-select").addEventListener("change", UI.syncToolFormFields);
    UI.syncToolFormFields();

    const reloadExtBtn = $("btn-reload-extensions");
    if (reloadExtBtn) {
      reloadExtBtn.addEventListener("click", async () => {
        try {
          await API.reloadExtensions();
          await UI.refreshExtensions();
          showToast("已重新加载扩展清单");
        } catch (err) {
          showToast(err.message, true);
        }
      });
    }
    const sampleExtBtn = $("btn-install-sample-ext");
    if (sampleExtBtn) {
      sampleExtBtn.addEventListener("click", () => {
        UI.installSampleExtension().catch((err) => showToast(err.message, true));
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
          await UI.refreshExtensions();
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

    const RECENT_WS_KEY = "soma.recentWorkspaces.v1";
    const PINNED_WS_KEY = "soma.pinnedWorkspaces.v1";
    const MAX_RECENT_WS = 10;
    const MAX_PINNED_WS = 30;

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
      const target = String(targetWorkspacePath || "").trim();
      if (target && normalizeWsPathKey(target) !== normalizeWsPathKey(state.workspaceRoot || "")) {
        try {
          const switched = await API.setWorkspace(target);
          onWorkspaceChanged(switched.workspace_root, { skipSessionRefresh: true });
        } catch (err) {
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
        await selectSession(sid, true);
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
      const clean = String(targetPath || "").trim();
      if (!clean) return;
      try {
        const res = await API.setWorkspace(clean);
        onWorkspaceChanged(res.workspace_root);
        if (closeQuickPopover) {
          const pop = $("workspace-quick-popover");
          if (pop && typeof pop.hidePopover === "function" && pop.matches(":popover-open")) {
            pop.hidePopover();
          }
        }
        showToast(`已切换工作区：${UI.workspaceBasename(res.workspace_root)}`);
      } catch (err) {
        showToast(`切换工作区失败: ${err.message}`, true);
      }
    }

    function renderRecentWorkspacesInto(containerId, closeQuickPopover) {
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

    function applyWorkspaceUiSync(rootPath) {
      state.workspaceRoot = rootPath || "";
      const base = UI.workspaceBasename(rootPath);
      if ($("ws-root-input") && rootPath) $("ws-root-input").value = rootPath;
      const wsLabel = $("composer-workspace-label");
      if (wsLabel) wsLabel.textContent = base;
      const emptyWsLabel = $("empty-workspace-path");
      if (emptyWsLabel) {
        emptyWsLabel.textContent = base;
        if (rootPath) emptyWsLabel.title = rootPath;
      }
      const quickCur = $("quick-ws-current-path");
      if (quickCur) quickCur.textContent = rootPath || "—";
      const quickInput = $("quick-ws-root-input");
      if (quickInput && rootPath) quickInput.value = rootPath;
      const ovName = $("ws-overview-name");
      if (ovName) ovName.textContent = base || "当前工作区";
      const ovPath = $("ws-overview-path");
      if (ovPath) ovPath.textContent = rootPath || "—";
    }

    function onWorkspaceChanged(rootPath, opts) {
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
      if ($("pane-harness") && $("pane-harness").classList.contains("is-active") && typeof UI.refreshHarnessPanel === "function") {
        UI.refreshHarnessPanel();
      }
    }

    Object.assign(UI, {
      normalizeWsPathKey,
      loadPinnedWorkspaces,
      addPinnedWorkspace,
      removePinnedWorkspace,
      createQuickSessionInWorkspace,
      loadRecentWorkspaces,
      recordRecentWorkspace,
      renderRecentWorkspaces,
      switchWorkspaceToPath,
      onWorkspaceChanged,
    });

    const addWsBtn = $("btn-add-workspace");
    if (addWsBtn) {
      addWsBtn.addEventListener("click", async () => {
        try {
          const res = await API.pickFolder(state.workspaceRoot || "");
          if (!res || res.cancelled) return;
          if (!res.ok || !res.path) {
            showToast((res && res.error) || "无法打开系统文件夹选择器", true);
            return;
          }
          addPinnedWorkspace(res.path);
          await switchWorkspaceToPath(res.path, false);
          if (typeof UI.renderSessions === "function") UI.renderSessions();
        } catch (err) {
          showToast(`添加工作区失败: ${err.message}`, true);
        }
      });
    }

    const hideAddPathPop = () => {
      const pop = $("ws-add-path-popover");
      if (pop && typeof pop.hidePopover === "function" && pop.matches(":popover-open")) {
        pop.hidePopover();
      }
    };
    const wsAddPathForm = $("ws-add-path-form");
    if (wsAddPathForm) {
      wsAddPathForm.addEventListener("submit", async (e) => {
        e.preventDefault();
        const input = $("ws-add-path-input");
        const val = input ? input.value.trim() : "";
        if (!val) return;
        try {
          const res = await API.setWorkspace(val);
          addPinnedWorkspace(res.workspace_root);
          onWorkspaceChanged(res.workspace_root);
          if (input) input.value = "";
          hideAddPathPop();
          showToast(`已添加工作区：${UI.workspaceBasename(res.workspace_root)}`);
        } catch (err) {
          showToast(`添加工作区失败: ${err.message}`, true);
        }
      });
    }
    const wsAddNativeBtn = $("btn-ws-add-pick-native");
    if (wsAddNativeBtn) {
      wsAddNativeBtn.addEventListener("click", async () => {
        hideAddPathPop();
        if (addWsBtn) addWsBtn.click();
      });
    }
    const wsAddOpenPanel = $("btn-ws-add-open-panel");
    if (wsAddOpenPanel) {
      wsAddOpenPanel.addEventListener("click", () => {
        hideAddPathPop();
        UI.setInspectorOpen(true, "tools");
      });
    }

    const wsOptsPop = $("ws-sidebar-options-popover");
    if (wsOptsPop) {
      const syncOptButtons = () => {
        wsOptsPop.querySelectorAll("[data-ws-filter]").forEach((b) => {
          b.classList.toggle("is-active", b.dataset.wsFilter === state.sidebarSessionFilterMode);
        });
        wsOptsPop.querySelectorAll("[data-ws-sort]").forEach((b) => {
          b.classList.toggle("is-active", b.dataset.wsSort === state.sidebarWorkspaceSort);
        });
      };
      wsOptsPop.querySelectorAll("[data-ws-filter]").forEach((b) => {
        b.addEventListener("click", () => {
          state.sidebarSessionFilterMode = b.dataset.wsFilter || "active";
          syncOptButtons();
          if (typeof UI.renderSessions === "function") UI.renderSessions();
          if (typeof wsOptsPop.hidePopover === "function" && wsOptsPop.matches(":popover-open")) {
            wsOptsPop.hidePopover();
          }
        });
      });
      wsOptsPop.querySelectorAll("[data-ws-sort]").forEach((b) => {
        b.addEventListener("click", () => {
          state.sidebarWorkspaceSort = b.dataset.wsSort || "recent";
          syncOptButtons();
          if (typeof UI.renderSessions === "function") UI.renderSessions();
          if (typeof wsOptsPop.hidePopover === "function" && wsOptsPop.matches(":popover-open")) {
            wsOptsPop.hidePopover();
          }
        });
      });
      syncOptButtons();
    }

    const sessMorePop = $("session-more-popover");
    if (sessMorePop) {
      const hideMore = () => {
        if (typeof sessMorePop.hidePopover === "function" && sessMorePop.matches(":popover-open")) {
          sessMorePop.hidePopover();
        }
      };
      const renameForm = $("session-rename-form");
      if (renameForm) {
        renameForm.addEventListener("submit", (e) => {
          e.preventDefault();
          const sid = sessMorePop.dataset.sessionId;
          const val = ($("session-rename-input") && $("session-rename-input").value.trim()) || "";
          if (sid && typeof UI.setSessionAlias === "function") {
            UI.setSessionAlias(sid, val);
            showToast(val ? "已更新会话名称" : "已恢复默认名称");
          }
          hideMore();
        });
      }
      const resetRenameBtn = $("btn-session-rename-reset");
      if (resetRenameBtn) {
        resetRenameBtn.addEventListener("click", () => {
          const sid = sessMorePop.dataset.sessionId;
          if (sid && typeof UI.setSessionAlias === "function") {
            UI.setSessionAlias(sid, "");
            if ($("session-rename-input")) $("session-rename-input").value = "";
            showToast("已恢复默认名称");
          }
          hideMore();
        });
      }
      const morePin = $("btn-session-more-pin");
      if (morePin) {
        morePin.addEventListener("click", () => {
          const sid = sessMorePop.dataset.sessionId;
          if (sid && typeof UI.togglePinSession === "function") UI.togglePinSession(sid);
          hideMore();
        });
      }
      const moreCopy = $("btn-session-more-copy-id");
      if (moreCopy) {
        moreCopy.addEventListener("click", async () => {
          const sid = sessMorePop.dataset.sessionId || "";
          if (!sid) return;
          const ok =
            typeof UI.copyTextWithFallback === "function"
              ? await UI.copyTextWithFallback(sid)
              : false;
          showToast(ok ? `已复制会话 ID: ${sid}` : "复制失败", !ok);
          hideMore();
        });
      }
      const moreArch = $("btn-session-more-archive");
      if (moreArch) {
        moreArch.addEventListener("click", () => {
          const sid = sessMorePop.dataset.sessionId;
          if (sid && typeof UI.toggleArchiveSession === "function") UI.toggleArchiveSession(sid);
          hideMore();
        });
      }
    }

    const quickWsPop = $("workspace-quick-popover");
    if (quickWsPop) {
      quickWsPop.addEventListener("toggle", () => {
        if (quickWsPop.matches(":popover-open")) renderRecentWorkspaces();
      });
    }

    $("workspace-root-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      await switchWorkspaceToPath($("ws-root-input").value.trim(), false);
    });

    const quickWsForm = $("quick-workspace-form");
    if (quickWsForm) {
      quickWsForm.addEventListener("submit", async (e) => {
        e.preventDefault();
        await switchWorkspaceToPath($("quick-ws-root-input").value.trim(), true);
      });
    }

    const pickWorkspaceFolder = async (closeQuickPopover) => {
      try {
        const res = await API.pickFolder(state.workspaceRoot || "");
        if (!res || res.cancelled) return;
        if (!res.ok || !res.path) {
          showToast((res && res.error) || "无法打开系统文件夹选择器", true);
          return;
        }
        await switchWorkspaceToPath(res.path, closeQuickPopover);
      } catch (err) {
        showToast(`选择文件夹失败: ${err.message}`, true);
      }
    };

    const quickPickBtn = $("btn-quick-pick-folder");
    if (quickPickBtn) quickPickBtn.addEventListener("click", () => pickWorkspaceFolder(true));
    const wsPickBtn = $("btn-ws-pick-folder");
    if (wsPickBtn) wsPickBtn.addEventListener("click", () => pickWorkspaceFolder(false));

    const quickOpenTools = $("btn-quick-open-tools");
    if (quickOpenTools) {
      quickOpenTools.addEventListener("click", () => {
        const pop = $("workspace-quick-popover");
        if (pop && typeof pop.hidePopover === "function" && pop.matches(":popover-open")) {
          pop.hidePopover();
        }
        UI.setInspectorOpen(true, "tools");
      });
    }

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
      btn.addEventListener("click", () => UI.executeSlashCommand(btn.dataset.quick));
    });

    $("studio-composer-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      const inputEl = $("studio-input");
      const text = inputEl.value;
      const hasTextAtt = Boolean(
        Array.isArray(state.stagedTextAttachments) && state.stagedTextAttachments.length > 0
      );
      if (!text.trim() && !hasTextAtt) return;
      const rawTrimmed = text.trim();
      const isSlash = rawTrimmed.startsWith("/") && !hasTextAtt;
      const trimmed =
        !isSlash && typeof UI.consumeStagedTextAttachments === "function"
          ? UI.consumeStagedTextAttachments(rawTrimmed)
          : rawTrimmed;
      if (!trimmed) return;
      try {
        if (typeof UI.closeComposerSuggest === "function") UI.closeComposerSuggest();
        if (state.turnRunning && state.activeSessionId && typeof UI.enqueueMessage === "function") {
          if (typeof UI.recordPromptHistory === "function") UI.recordPromptHistory(rawTrimmed || trimmed);
          inputEl.value = "";
          if (typeof UI.clearSessionDraft === "function") UI.clearSessionDraft(state.activeSessionId);
          if (typeof UI.syncComposerSendState === "function") UI.syncComposerSendState();
          UI.enqueueMessage(state.activeSessionId, trimmed);
          showToast("已加入待发送队列（可编辑或立即纠偏）");
          return;
        }
        if (isSlash) {
          if (typeof UI.recordPromptHistory === "function") UI.recordPromptHistory(trimmed);
          inputEl.value = "";
          if (typeof UI.clearSessionDraft === "function") UI.clearSessionDraft(state.activeSessionId);
          if (typeof UI.syncComposerSendState === "function") UI.syncComposerSendState();
          await UI.executeSlashCommand(trimmed);
        } else if (state.gateway && state.gateway.configured) {
          if (typeof UI.gatewayNeedsAuth === "function" && UI.gatewayNeedsAuth(state.gateway)) {
            state.pendingFirstMessage = trimmed;
            UI.openGatewayDialog({ reason: "missing_auth" });
            return;
          }
          if (typeof UI.recordPromptHistory === "function") UI.recordPromptHistory(rawTrimmed || trimmed);
          inputEl.value = "";
          if (typeof UI.clearSessionDraft === "function") UI.clearSessionDraft(state.activeSessionId);
          if (typeof UI.syncComposerSendState === "function") UI.syncComposerSendState();
          await UI.runLiveTurn(trimmed);
        } else if (state.allowDryRunWithoutGateway) {
          if (typeof UI.recordPromptHistory === "function") UI.recordPromptHistory(rawTrimmed || trimmed);
          inputEl.value = "";
          if (typeof UI.clearSessionDraft === "function") UI.clearSessionDraft(state.activeSessionId);
          if (typeof UI.syncComposerSendState === "function") UI.syncComposerSendState();
          await UI.runDryTurn(trimmed);
        } else {
          state.pendingFirstMessage = trimmed;
          UI.openGatewayDialog({ fromFirstMessage: true });
        }
      } catch (err) {
        if (
          typeof UI.isDuplicateTurnFailure === "function" &&
          UI.isDuplicateTurnFailure(state.activeSessionId, err.message)
        ) {
          return;
        }
        if (typeof UI.recordTurnFailure === "function") {
          UI.recordTurnFailure(state.activeSessionId, err.message);
        }
        UI.appendFeed("error", "SUBMIT FAILED", err.message);
        const toastMsg =
          typeof UI.formatFailureToast === "function"
            ? UI.formatFailureToast(err.message)
            : err.message;
        showToast(toastMsg, true);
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
          if (text.trim().startsWith("/")) await UI.executeSlashCommand(text);
          else if (state.gateway && state.gateway.configured) await UI.runLiveTurn(text);
          else await UI.runDryTurn(text);
        } catch (err) {
          if (
            typeof UI.isDuplicateTurnFailure === "function" &&
            UI.isDuplicateTurnFailure(state.activeSessionId, err.message)
          ) {
            return;
          }
          if (typeof UI.recordTurnFailure === "function") {
            UI.recordTurnFailure(state.activeSessionId, err.message);
          }
          UI.appendFeed("error", "ERR", err.message);
        }
      });
    }

    const filterBtn = $("btn-filter-sessions");
    const filterInput = $("session-filter-input");
    if (filterBtn && filterInput) {
      let filterDebounceTimer = null;
      const cancelFilterDebounce = () => {
        if (filterDebounceTimer !== null) {
          clearTimeout(filterDebounceTimer);
          filterDebounceTimer = null;
        }
      };
      filterBtn.addEventListener("click", () => {
        const hidden = filterInput.classList.toggle("is-hidden");
        filterBtn.setAttribute("aria-expanded", String(!hidden));
        if (!hidden) {
          filterInput.focus();
        } else {
          cancelFilterDebounce();
          filterInput.value = "";
          state.sessionFilter = "";
          UI.renderSessions();
        }
      });
      filterInput.addEventListener("input", () => {
        cancelFilterDebounce();
        filterDebounceTimer = setTimeout(() => {
          filterDebounceTimer = null;
          state.sessionFilter = filterInput.value;
          UI.renderSessions();
        }, 250);
      });
      filterInput.addEventListener("keydown", (e) => {
        if (e.key === "Escape") {
          if (e.isComposing || e.keyCode === 229) return;
          e.preventDefault();
          e.stopPropagation();
          cancelFilterDebounce();
          filterInput.value = "";
          state.sessionFilter = "";
          filterInput.classList.add("is-hidden");
          filterBtn.setAttribute("aria-expanded", "false");
          UI.renderSessions();
          const input = $("studio-input");
          if (input) input.focus();
        }
      });
    }

    const streamEl = $("event-stream");
    if (streamEl) {
      streamEl.addEventListener(
        "scroll",
        () => {
          const nearBottom = UI.isStreamNearBottom(96);
          state.streamAutoScroll = nearBottom;
          if (nearBottom) state.streamHasUnread = false;
          UI.updateScrollBottomButton();
        },
        { passive: true }
      );
    }

    const scrollBottomBtn = $("btn-scroll-bottom");
    if (scrollBottomBtn) {
      scrollBottomBtn.addEventListener("click", () => {
        UI.scrollStreamToBottom(true, true);
      });
    }

    const pendingApprovalBar = $("pending-approval-bar");
    if (pendingApprovalBar) {
      pendingApprovalBar.addEventListener("click", () => {
        if (typeof UI.scrollToLatestApproval === "function") UI.scrollToLatestApproval();
      });
    }

    const composerDock = document.querySelector(".composer-dock");
    if (composerDock) {
      composerDock.addEventListener("click", (e) => {
        if (e.target.closest("button, select, input, textarea, option, a, .composer-suggest")) return;
        const input = $("studio-input");
        if (input && typeof input.focus === "function") input.focus();
      });
    }

    const centerStage = document.querySelector(".center-stage");
    if (centerStage) {
      centerStage.addEventListener("click", (e) => {
        if (window.innerWidth > 1100) return;
        const drawer = $("right-drawer");
        if (!drawer || drawer.classList.contains("is-collapsed")) return;
        if (e.target.closest("#btn-toggle-inspector, #btn-topbar-review, dialog, [popover]")) return;
        UI.setInspectorOpen(false);
      });
    }

    document.querySelectorAll("#welcome-starters .starter-chip").forEach((chip) => {
      chip.addEventListener("click", async () => {
        if (chip.dataset.starterAction === "review") {
          if (typeof UI.openReviewWorkbench === "function") UI.openReviewWorkbench();
          return;
        }
        const prompt = chip.dataset.starterPrompt || "";
        if (!prompt) return;
        if (prompt.startsWith("/")) {
          await UI.executeSlashCommand(prompt);
          return;
        }
        const input = $("studio-input");
        if (!input) return;
        input.value = prompt;
        if (typeof UI.saveSessionDraft === "function") UI.saveSessionDraft(state.activeSessionId, prompt);
        if (typeof UI.syncComposerSendState === "function") UI.syncComposerSendState();
        input.focus();
        input.setSelectionRange(prompt.length, prompt.length);
      });
    });

    document.querySelectorAll("#permission-quick-popover [data-perm-mode]").forEach((btn) => {
      btn.addEventListener("click", () => {
        const mode = btn.dataset.permMode;
        const pop = $("permission-quick-popover");
        if (pop && typeof pop.hidePopover === "function" && pop.matches(":popover-open")) {
          pop.hidePopover();
        }
        if (mode) UI.switchPermissionModeRemote(mode);
      });
    });

    const planChip = $("composer-plan-chip");
    if (planChip) {
      planChip.addEventListener("click", () => {
        const fallback =
          state.lastNonPlanPermissionMode && state.lastNonPlanPermissionMode !== "plan_only"
            ? state.lastNonPlanPermissionMode
            : "safe_auto";
        if (typeof UI.switchPermissionModeRemote === "function") {
          UI.switchPermissionModeRemote(fallback);
        }
      });
    }

    const drawerEl = $("right-drawer");
    const resizerEl = $("right-drawer-resizer");
    if (drawerEl && resizerEl) {
      const applyDrawerWidth = (px) => {
        const minW = 340;
        const maxW = Math.max(minW, Math.floor(window.innerWidth * 0.72));
        const clamped = Math.max(minW, Math.min(maxW, Math.round(px)));
        drawerEl.classList.remove("is-expanded");
        drawerEl.style.setProperty("--drawer-w", `${clamped}px`);
        return clamped;
      };
      try {
        const savedWidth = Number(localStorage.getItem("soma.drawerWidth"));
        if (Number.isFinite(savedWidth) && savedWidth >= 340) {
          applyDrawerWidth(savedWidth);
        }
      } catch {
        // ignore storage errors
      }
      let dragging = false;
      resizerEl.addEventListener("pointerdown", (e) => {
        dragging = true;
        drawerEl.classList.add("is-resizing");
        if (resizerEl.setPointerCapture) resizerEl.setPointerCapture(e.pointerId);
        e.preventDefault();
      });
      resizerEl.addEventListener("pointermove", (e) => {
        if (!dragging) return;
        const nextW = window.innerWidth - e.clientX;
        applyDrawerWidth(nextW);
      });
      const finishResize = (e) => {
        if (!dragging) return;
        dragging = false;
        drawerEl.classList.remove("is-resizing");
        if (resizerEl.releasePointerCapture && e && e.pointerId !== undefined) {
          try { resizerEl.releasePointerCapture(e.pointerId); } catch {}
        }
        const width = drawerEl.getBoundingClientRect().width;
        try { localStorage.setItem("soma.drawerWidth", String(Math.round(width))); } catch {}
      };
      resizerEl.addEventListener("pointerup", finishResize);
      resizerEl.addEventListener("pointercancel", finishResize);
      resizerEl.addEventListener("keydown", (e) => {
        if (e.key === "ArrowLeft" || e.key === "ArrowRight") {
          e.preventDefault();
          const cur = drawerEl.getBoundingClientRect().width;
          const next = applyDrawerWidth(cur + (e.key === "ArrowLeft" ? 28 : -28));
          try { localStorage.setItem("soma.drawerWidth", String(next)); } catch {}
        }
      });
    }

    if (typeof UI.bindComposerUxEvents === "function") {
      UI.bindComposerUxEvents();
    }

    const drawerHomeBtn = $("btn-drawer-home");
    if (drawerHomeBtn) {
      drawerHomeBtn.addEventListener("click", () => {
        UI.setInspectorOpen(false);
        const input = $("studio-input");
        if (input && typeof input.focus === "function") input.focus();
      });
    }

    const expandDrawerBtn = $("btn-expand-drawer");
    if (expandDrawerBtn) {
      expandDrawerBtn.addEventListener("click", () => {
        const drawer = $("right-drawer");
        if (!drawer) return;
        drawer.style.removeProperty("--drawer-w");
        const expanded = drawer.classList.toggle("is-expanded");
        expandDrawerBtn.setAttribute("aria-pressed", String(expanded));
      });
    }

    document.querySelectorAll("[data-panel-launch]").forEach((btn) => {
      btn.addEventListener("click", () => {
        const target = btn.dataset.panelLaunch;
        if (target === "tui") UI.runOpenNativeTui();
        else if (target === "gateway") UI.openGatewayDialog();
        else if (target === "review") UI.openReviewWorkbench();
        else if (target !== "geek") UI.setDrawerView(target);
      });
    });

    document.querySelectorAll("[data-drawer-tab]").forEach((btn) => {
      btn.addEventListener("click", () => {
        UI.setDrawerView(btn.dataset.drawerTab);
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
        UI.appendFeed("memory", `MEMORY SAVED · ${entry.topic}`, entry.content, [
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
        UI.renderRecallHits(hits);
        showToast(`召回 ${hits.length} 条记忆`);
      } catch (err) {
        showToast(err.message, true);
      }
    });

    $("btn-export-audit").addEventListener("click", () =>
      UI.runExportAudit().catch((err) => showToast(err.message, true))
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
        await UI.runDispatch(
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
          await UI.refreshAnnotations();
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
          await UI.refreshAnnotations();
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
          await UI.refreshAnnotations();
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
            owned_files: files,
            confirmed: Boolean($("apply-wt-confirm").checked),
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
            confirmed: Boolean($("commit-confirm").checked),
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

    if (typeof UI.bindReviewWorkbenchEvents === "function") {
      UI.bindReviewWorkbenchEvents();
    }

    const geekPermBtn = $("geek-permission-pill");
    if (geekPermBtn) geekPermBtn.addEventListener("click", () => UI.openCommandPalette("权限"));
    const paletteTrigger = $("btn-open-command-palette");
    if (paletteTrigger) paletteTrigger.addEventListener("click", () => UI.openCommandPalette(""));
    UI.bindCommandPaletteEvents();

    const PERM_CYCLE = ["plan_only", "safe_auto", "auto_edit", "ask_all"];

    window.addEventListener("keydown", (e) => {
      const hasOpenModal = Boolean(document.querySelector("dialog[open]"));
      if (e.key === "Escape") {
        if (typeof UI.isComposerSuggestOpen === "function" && UI.isComposerSuggestOpen()) {
          e.preventDefault();
          UI.closeComposerSuggest();
          return;
        }
        const filterIn = $("session-filter-input");
        if (filterIn && document.activeElement === filterIn) {
          return;
        }
        const pop = $("settings-popover");
        const permPop = $("permission-quick-popover");
        const wsPop = $("workspace-quick-popover");
        if (
          hasOpenModal ||
          (pop && pop.matches(":popover-open")) ||
          (permPop && permPop.matches(":popover-open")) ||
          (wsPop && wsPop.matches(":popover-open"))
        ) {
          return;
        }
        if (typeof UI.isCompanionOpen === "function" && UI.isCompanionOpen()) {
          e.preventDefault();
          if (typeof UI.isCompanionFullscreen === "function" && UI.isCompanionFullscreen()) {
            UI.setCompanionFullscreen(false);
          } else {
            UI.setCompanionOpen(false);
            const trigger = $("btn-toggle-inspector") || $("studio-input");
            if (trigger) trigger.focus();
          }
          return;
        }
        const drawer = $("right-drawer");
        if (drawer && !drawer.classList.contains("is-collapsed")) {
          e.preventDefault();
          UI.setInspectorOpen(false);
          const trigger = $("btn-toggle-inspector") || $("studio-input");
          if (trigger) trigger.focus();
          return;
        }
        if (state.turnRunning && state.activeSessionId) {
          e.preventDefault();
          API.cancelTurn(state.activeSessionId)
            .then(() => showToast("正在停止生成… (Esc)"))
            .catch((err) => showToast(`停止失败: ${err.message}`, true));
          return;
        }
      }
      if (e.key === "Tab" && e.shiftKey && !e.ctrlKey && !e.metaKey && !e.altKey && !hasOpenModal) {
        const cur =
          (state.activeSessionId && UI.getSessionMeta(state.activeSessionId).permissionMode) ||
          "safe_auto";
        const idx = PERM_CYCLE.indexOf(cur);
        const next = PERM_CYCLE[(idx + 1) % PERM_CYCLE.length];
        e.preventDefault();
        UI.switchPermissionModeRemote(next);
        return;
      }
      if ((e.ctrlKey || e.metaKey) && e.shiftKey && e.key.toLowerCase() === "t") {
        e.preventDefault();
        switchViewModeRemote(state.viewMode === "geek_tui" ? "studio" : "geek_tui");
      } else if ((e.ctrlKey || e.metaKey) && !e.shiftKey && e.key.toLowerCase() === "k") {
        e.preventDefault();
        const dlg = $("command-palette-dialog");
        if (dlg && dlg.open) dlg.close();
        else UI.openCommandPalette("");
      } else if ((e.ctrlKey || e.metaKey) && !e.shiftKey && e.key.toLowerCase() === "n" && !hasOpenModal) {
        e.preventDefault();
        createQuickSession();
      } else if ((e.ctrlKey || e.metaKey) && !e.shiftKey && e.key === "." && !hasOpenModal) {
        e.preventDefault();
        if (typeof UI.toggleCompanionSidebar === "function") UI.toggleCompanionSidebar();
      } else if ((e.ctrlKey || e.metaKey) && !e.shiftKey && e.key.toLowerCase() === "b") {
        e.preventDefault();
        UI.toggleSidebar();
      } else if (e.altKey && !e.ctrlKey && !e.metaKey && !e.shiftKey && !hasOpenModal) {
        const k = e.key.toLowerCase();
        if (k === "y" && state.pendingApprovals.size > 0) {
          e.preventDefault();
          UI.resolveActiveApprovalByHotkey(true);
        } else if (k === "n" && state.pendingApprovals.size > 0) {
          e.preventDefault();
          UI.resolveActiveApprovalByHotkey(false);
        }
      }
    });
  }

  function installGlobalErrorBoundary() {
    if (globalErrorBoundaryInstalled) return;
    globalErrorBoundaryInstalled = true;
    window.addEventListener("error", (event) => {
      UI.recordRuntimeError(
        "window.error",
        (event && (event.error || event.message)) || "未知页面错误",
        { toast: true, toastPrefix: "页面运行异常" }
      );
    });
    window.addEventListener("unhandledrejection", (event) => {
      UI.recordRuntimeError(
        "window.unhandledrejection",
        (event && event.reason) || "未处理的异步异常",
        { toast: true, toastPrefix: "异步任务异常" }
      );
    });
  }

  async function bootstrap() {
    installGlobalErrorBoundary();
    bindEvents();
    UI.sendWindowHeartbeat();
    setInterval(UI.sendWindowHeartbeat, 3000);
    document.addEventListener("visibilitychange", () => {
      if (!document.hidden) UI.sendWindowHeartbeat();
    });
    window.addEventListener("focus", UI.sendWindowHeartbeat);
    window.addEventListener("pageshow", () => {
      if (typeof UI.resetWindowClosedFlag === "function") UI.resetWindowClosedFlag();
      UI.sendWindowHeartbeat();
    });
    window.addEventListener("pagehide", UI.notifyWindowClosed);
    window.addEventListener("beforeunload", UI.notifyWindowClosed);
    UI.setSidebarCollapsed(window.innerWidth < 900);
    UI.setInspectorOpen(false);
    if (window.matchMedia) {
      const mql = window.matchMedia("(prefers-color-scheme: dark)");
      mql.addEventListener("change", (e) => {
        UI.syncThemeControls(UI.currentThemeChoice(), e.matches);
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

    API.getConfig()
      .then((cfg) => UI.renderConfigAndSandbox(cfg))
      .catch((err) => {
        UI.recordRuntimeError("bootstrap.getConfig", err);
        UI.renderSandboxPill(null);
      });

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
      const preferred =
        state.sessions.find((s) => s && !isEmptyQuickSessionSummary(s)) || state.sessions[0];
      const staleEmpty = state.sessions.filter(
        (s) =>
          s &&
          s.session_id !== preferred.session_id &&
          isEmptyQuickSessionSummary(s) &&
          !hasSavedDraft(s.session_id)
      );
      let savedViewMode = null;
      try {
        const raw = localStorage.getItem("soma.viewMode");
        if (raw === "studio" || raw === "geek_tui") savedViewMode = raw;
      } catch {}
      if (savedViewMode) {
        UI.applyViewMode(savedViewMode, true);
        await selectSession(preferred.session_id, false);
      } else {
        await selectSession(preferred.session_id, false, { adoptSessionMode: true });
      }
      if (staleEmpty.length) {
        await Promise.allSettled(staleEmpty.map((s) => API.deleteSession(s.session_id)));
        await refreshSessions();
      }
    } catch (err) {
      UI.appendFeed("error", "BOOTSTRAP FAILED", err.message);
      showToast(`初始化失败: ${err.message}`, true);
    }

    await UI.refreshGatewayStatus();
    if (typeof UI.autoRestoreGatewayIfPossible === "function") {
      await UI.autoRestoreGatewayIfPossible();
    }
    if (typeof UI.syncGatewayBanner === "function") UI.syncGatewayBanner();
    await UI.refreshToolsOverview();
    await UI.refreshLspStatus();
    await UI.refreshExtensions();
    await UI.refreshEngine();
    if (typeof UI.initExtensionSlots === "function") UI.initExtensionSlots();
    if (typeof UI.initAutomationPanel === "function") UI.initAutomationPanel();
    if (typeof UI.initOnboarding === "function") UI.initOnboarding();
    state.engineTimer = setInterval(UI.refreshEngine, 10000);
  }

  function notifyDesktopIfBackground(title, body, tag) {
    if (!state.desktopNotifyEnabled) return;
    if (!document.hidden && typeof document.hasFocus === "function" && document.hasFocus()) return;
    const cleanTitle = String(title || "Axon Soma").trim().slice(0, 120);
    const cleanBody = String(body || "").replace(/\s+/g, " ").trim().slice(0, 180);
    if (!cleanTitle) return;
    API.sendDesktopNotification({
      title: cleanTitle,
      body: cleanBody,
      tag: tag || "axon-soma",
    }).catch(() => {});
  }

  Object.assign(UI, {
    notifyDesktopIfBackground,
    refreshSessions,
    refreshActiveDetail,
    refreshAnnotations: refreshAnnotationsGuarded,
    selectSession,
    createQuickSession,
    refreshClientAndPlugins,
    switchViewModeRemote,
    installGlobalErrorBoundary,
    bindEvents,
    bootstrap,
  });

  document.addEventListener("DOMContentLoaded", bootstrap);
})();
