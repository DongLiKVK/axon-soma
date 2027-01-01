(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  let sessionListReqSeq = 0;
  let draftOwnerSessionId = null;
  let workspaceSyncSeq = 0;

  async function refreshSessions() {
    const reqSeq = ++sessionListReqSeq;
    const prevIds = (UI.state.sessions || []).map((x) => x && x.session_id).filter(Boolean);
    const revision = UI.permissionRevision();
    const list = await UI.API.listSessions();
    if (reqSeq !== sessionListReqSeq) return;
    const nextIds = new Set((list || []).map((x) => x && x.session_id).filter(Boolean));
    UI.state.sessions = list;
    for (const oldId of prevIds) {
      if (!nextIds.has(oldId) && oldId !== UI.state.activeSessionId) purgeSessionState(oldId);
    }
    UI.reconcilePermissions(list, revision);
    UI.renderSessions();
  }

  async function refreshActiveDetail() {
    const state = UI.state;
    const targetSession = state.activeSessionId;
    if (!targetSession) return;
    const mySeq = state.selectionSeq;
    try {
      const revision = UI.permissionRevision();
      const detail = await UI.API.resumeSession(targetSession);
      if (mySeq !== state.selectionSeq || state.activeSessionId !== targetSession) return;
      UI.preserveNewerPermission(detail.summary, revision);
      state.activeDetail = detail;
      UI.renderHeaderAndRibbon(detail);
    } catch (err) {
      if (mySeq !== state.selectionSeq || state.activeSessionId !== targetSession) return;
      UI.recordRuntimeError("refreshActiveDetail", err);
    }
  }

  async function refreshAnnotationsGuarded(expectedSessionId, expectedSeq) {
    const state = UI.state;
    const targetSession = expectedSessionId || state.activeSessionId;
    if (!targetSession) return;
    const targetSeq = expectedSeq !== undefined ? expectedSeq : state.selectionSeq;
    try {
      const list = await UI.API.listAnnotations(targetSession);
      if (targetSeq !== state.selectionSeq || state.activeSessionId !== targetSession) return;
      UI.renderAnnotations(Array.isArray(list) ? list : []);
    } catch (err) {
      if (targetSeq !== state.selectionSeq || state.activeSessionId !== targetSession) return;
      UI.recordRuntimeError("refreshAnnotations", err);
    }
  }

  function isEmptyQuickSessionSummary(summary) {
    if (!summary || !summary.session_id || summary.permission_customized) return false;
    const id = String(summary.session_id);
    if (id === "default" || !id.startsWith("chat-")) return false;
    if (Number(summary.turn_count || 0) > 0) return false;
    const meta = typeof UI.getSessionMeta === "function" ? UI.getSessionMeta(id) : null;
    if (meta && (meta.running || Number(meta.pendingApprovals || 0) > 0)) return false;
    return true;
  }

  function hasSavedDraft(sessionId) {
    const state = UI.state;
    if (!sessionId || !state.sessionDrafts) return false;
    const draft = state.sessionDrafts.get(sessionId);
    return Boolean(draft && String(draft).trim().length > 0);
  }

  function purgeSessionState(sid) {
    const s = UI.state;
    if (!sid) return;
    if (s.deletedSessionIds && typeof s.deletedSessionIds.add === "function") s.deletedSessionIds.add(sid);
    if (typeof UI.invalidateAttachmentBatches === "function") UI.invalidateAttachmentBatches(sid); else if (typeof UI.bumpAttachmentEpoch === "function") UI.bumpAttachmentEpoch(sid);
    if (typeof UI.bumpTextAttachmentEpoch === "function") UI.bumpTextAttachmentEpoch(sid);
    for (const k of ["sessionMeta", "sessionDrafts", "sessionAttachments", "sessionTextAttachments", "queuedMessages", "pendingSteerBySession", "pendingUploadsBySession", "stashedDraftsBySession", "editingQueueItemBySession", "failedSubmissionsBySession", "sessionFailureNotices", "latestSubmitSeqBySession", "geekSessionDrafts", "geekDraftVersionBySession"]) if (s[k] && typeof s[k].delete === "function") s[k].delete(sid);
    if (s.pendingFirstMessage && s.pendingFirstMessage.sessionId === sid && typeof UI.clearPendingFirstMessageIntent === "function") UI.clearPendingFirstMessageIntent("session_deleted");
  }

  async function discardEmptySessionIfUnused(sessionId) {
    const state = UI.state;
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
      try {
        if (window.SomaUI?.state?.engineeringSessions?.has(sessionId)) return;
        if (typeof UI.API?.engineering !== 'function') return;
        const history = await UI.API.engineering({session:sessionId, action:'history', id:''});
        if (!Array.isArray(history) || history.length !== 0) return;
        if (state.switchingSession || state.activeSessionId === sessionId || hasSavedDraft(sessionId)) return;
        if (window.SomaUI?.state?.engineeringSessions?.has(sessionId)) return;
      } catch {
        return;
      }
      await UI.API.deleteSession(sessionId);
      state.sessions = state.sessions.filter((s) => s && s.session_id !== sessionId);
      purgeSessionState(sessionId);
      UI.renderSessions();
    } catch {
      // Ignore if session gained turns, is active, or was already removed.
    }
  }

  function clearPendingSwitchState() {
    UI.state.pendingSessionId = null;
    UI.state.switchingSession = false;
    if (document.documentElement && document.documentElement.dataset) {
      delete document.documentElement.dataset.pendingSession;
    }
  }

  function snapshotSessionUiState(sid) {
    if (!sid) return;
    if (typeof UI.saveChatReadingAnchor === "function") UI.saveChatReadingAnchor(sid, { respectSettle: true });
    if (typeof UI.saveSessionDraft === "function") UI.saveSessionDraft(sid);
    if (typeof UI.saveSessionAttachments === "function") UI.saveSessionAttachments(sid);
  }

  async function selectSession(sessionId, animate, opts) {
    const { API, state, $, showToast } = UI;
    const adoptSessionMode = Boolean(opts && opts.adoptSessionMode);
    const prevSessionId = state.activeSessionId;

    // Clicking displayed session A cancels any pending switch to B cleanly (A->B->A) without bumping selectionSeq.
    if (prevSessionId && sessionId === prevSessionId && state.switchingSession) {
      if (state.activeSessionAbort && typeof state.activeSessionAbort.abort === "function") {
        try { state.activeSessionAbort.abort(); } catch {}
      }
      state.activeSessionAbort = null;
      state.pendingAttachSeq = (state.pendingAttachSeq || 0) + 1;
      clearPendingSwitchState();
      if (typeof UI.renderSessions === "function") UI.renderSessions();
      return;
    }

    if (draftOwnerSessionId === null && prevSessionId) draftOwnerSessionId = prevSessionId;
    if (prevSessionId && prevSessionId !== sessionId) snapshotSessionUiState(prevSessionId);
    else if (!draftOwnerSessionId) draftOwnerSessionId = sessionId;

    const prevTurnCount =
      state.activeDetail && state.activeDetail.summary && state.activeDetail.summary.session_id === prevSessionId
        ? Number(state.activeDetail.summary.turn_count || 0)
        : null;
    if (state.activeSessionAbort && typeof state.activeSessionAbort.abort === "function") {
      try { state.activeSessionAbort.abort(); } catch {}
    }
    const abortCtrl = typeof AbortController === "function" ? new AbortController() : null;
    state.activeSessionAbort = abortCtrl;
    const myAttachSeq = (state.pendingAttachSeq = (state.pendingAttachSeq || 0) + 1);
    const isPendingStale = () => myAttachSeq !== state.pendingAttachSeq || Boolean(abortCtrl && abortCtrl.signal.aborted);

    // Two-state switch: keep state.activeSessionId on screen-confirmed A until B commits atomically.
    if (prevSessionId !== sessionId) {
      state.pendingSessionId = sessionId;
      state.switchingSession = true;
      if (document.documentElement && document.documentElement.dataset) {
        document.documentElement.dataset.pendingSession = sessionId;
      }
      if (typeof UI.renderSessions === "function") UI.renderSessions();
    }

    const revision = UI.permissionRevision();
    let detail = null;
    try {
      detail = await API.attachClient(sessionId, {
        client_id: UI.CLIENT_ID,
        surface: state.viewMode,
        attached_at_ms: Date.now(),
        switch_view_mode: !adoptSessionMode,
      });
    } catch (err) {
      if (isPendingStale()) return;
      clearPendingSwitchState();
      if (typeof UI.renderSessions === "function") UI.renderSessions();
      UI.recordRuntimeError("selectSession.attachClient", err, { toast: true, toastPrefix: "切换会话失败" });
      return;
    }
    if (isPendingStale()) return;

    let page = null;
    let recordsFetched = false;
    try {
      page = await API.listSessionRecords(sessionId, { limit: 50 });
      recordsFetched = true;
    } catch (err) {
      if (isPendingStale()) return;
      UI.recordRuntimeError("selectSession.listSessionRecords", err);
      page = {
        records: (detail.records || []).slice(-50),
        has_more: false,
        oldest_seq: null,
        total_records: (detail.records || []).length,
      };
    }
    if (isPendingStale()) return;

    // Atomic commit point: snapshot A once more, then bump selectionSeq & commit B.
    if (prevSessionId && prevSessionId !== sessionId) { snapshotSessionUiState(prevSessionId); if (typeof UI.clearPendingFirstMessageIntent === "function") UI.clearPendingFirstMessageIntent("session_switch"); }

    const myCommitSeq = ++state.selectionSeq;
    const isStale = () => myCommitSeq !== state.selectionSeq || state.activeSessionId !== sessionId;
    clearPendingSwitchState();
    state.activeSessionId = sessionId;
    if (state.deletedSessionIds && typeof state.deletedSessionIds.delete === "function") state.deletedSessionIds.delete(sessionId);
    state.lastRenderedSeq = 0;
    state.sseWasDisconnected = false;
    const savedTargetAnchor = state.chatReadingAnchors instanceof Map ? state.chatReadingAnchors.get(sessionId) : null;
    state.streamAutoScroll = savedTargetAnchor ? Boolean(savedTargetAnchor.atBottom) : true;
    state.streamHasUnread = false;
    UI.preserveNewerPermission(detail.summary, revision);
    state.activeDetail = detail;

    if (prevSessionId !== sessionId) {
      if (typeof UI.restoreSessionDraft === "function") UI.restoreSessionDraft(sessionId);
      else if ($("studio-input")) $("studio-input").value = "";
      if (typeof UI.restoreSessionAttachments === "function") UI.restoreSessionAttachments(sessionId);
      draftOwnerSessionId = sessionId;
    } else if (!draftOwnerSessionId) {
      draftOwnerSessionId = sessionId;
    }

    UI.renderHeaderAndRibbon(detail);

    const shouldRestoreReadingPos = Boolean(savedTargetAnchor && !savedTargetAnchor.atBottom);
    if (shouldRestoreReadingPos && typeof UI.setSuppressForcedBottomScroll === "function") UI.setSuppressForcedBottomScroll(true);
    try {
      UI.resetFeed(detail, page, animate);
    } finally {
      if (shouldRestoreReadingPos && typeof UI.setSuppressForcedBottomScroll === "function") UI.setSuppressForcedBottomScroll(false);
    }
    if (shouldRestoreReadingPos && typeof UI.restoreChatReadingAnchor === "function") {
      UI.restoreChatReadingAnchor(sessionId, { waitForRaf: true, doubleRaf: true });
    }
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
    if (typeof UI.renderSessions === "function") UI.renderSessions();
    if (typeof UI.updateChatTaskSummaryBar === "function") UI.updateChatTaskSummaryBar();
    if (typeof UI.pushBrandMotionState === "function") UI.pushBrandMotionState();

    // Cross-workspace session auto-sync: align sandbox workspace only after B has committed.
    const sessionWs =
      detail && detail.summary && detail.summary.workspace_root
        ? String(detail.summary.workspace_root).trim()
        : "";
    if (
      sessionWs &&
      typeof UI.normalizeWsPathKey === "function" &&
      UI.normalizeWsPathKey(sessionWs) !== UI.normalizeWsPathKey(state.workspaceRoot || "")
    ) {
      const wsSyncSeq = ++workspaceSyncSeq;
      try {
        const synced = await API.setWorkspace(sessionWs);
        const syncedRoot =
          synced && synced.workspace_root ? String(synced.workspace_root).trim() : "";
        if (
          !isStale() &&
          wsSyncSeq === workspaceSyncSeq &&
          syncedRoot &&
          typeof UI.onWorkspaceChanged === "function"
        ) {
          UI.onWorkspaceChanged(syncedRoot, { skipSessionRefresh: true });
          showToast(`已随会话切换工作区：${UI.workspaceBasename(syncedRoot)}`);
        } else if (wsSyncSeq === workspaceSyncSeq && syncedRoot) {
          const currentWs =
            (state.activeDetail &&
              state.activeDetail.summary &&
              state.activeDetail.summary.workspace_root &&
              String(state.activeDetail.summary.workspace_root).trim()) ||
            state.workspaceRoot ||
            "";
          if (
            currentWs &&
            UI.normalizeWsPathKey(syncedRoot) !== UI.normalizeWsPathKey(currentWs)
          ) {
            const compensateSeq = ++workspaceSyncSeq;
            API.setWorkspace(currentWs)
              .then((restored) => {
                if (
                  compensateSeq === workspaceSyncSeq &&
                  restored &&
                  restored.workspace_root &&
                  typeof UI.onWorkspaceChanged === "function"
                ) {
                  UI.onWorkspaceChanged(restored.workspace_root, { skipSessionRefresh: true });
                }
              })
              .catch(() => {});
          }
        }
      } catch {
        // Non-blocking: old session workspace might no longer exist on disk.
      }
    }
    if (isStale()) return;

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
    try {
      await refreshSessions();
    } catch {
      // Non-blocking: transient list failure must not abort SSE connection and draft restoration.
    }
    if (isStale()) return;
    if (
      prevSessionId &&
      prevSessionId !== sessionId &&
      (prevTurnCount === null || prevTurnCount === 0)
    ) {
      void discardEmptySessionIfUnused(prevSessionId);
    }
    await refreshAnnotationsGuarded(sessionId, myCommitSeq);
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
    if (draftOwnerSessionId !== sessionId && typeof UI.restoreSessionDraft === "function") {
      UI.restoreSessionDraft(sessionId);
      draftOwnerSessionId = sessionId;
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
    const state = UI.state;
    const $ = UI.$;
    const cur = Array.isArray(state.sessions)
      ? state.sessions.find((s) => s && s.session_id === state.activeSessionId)
      : null;
    if (
      cur &&
      isEmptyQuickSessionSummary(cur) &&
      (cur.permission_mode || "safe_auto") === (state.defaultPermissionMode || "safe_auto") &&
      (!state.activeDetail ||
        !state.activeDetail.summary ||
        state.activeDetail.summary.session_id !== cur.session_id ||
        Number(state.activeDetail.summary.turn_count || 0) === 0)
    ) {
      const input = state.viewMode === "geek_tui" ? $("geek-input") : $("studio-input");
      if (input) input.focus();
      return;
    }
    const sid = `chat-${window.crypto.randomUUID()}`;
    try {
      await UI.API.createSession({
        session_id: sid,
        model_id: "axon-default",
        provider_id: "axon-local",
        timestamp_ms: Date.now(),
      });
      await selectSession(sid, true);
      const input = state.viewMode === "geek_tui" ? $("geek-input") : $("studio-input");
      if (input) input.focus();
    } catch (err) {
      UI.showToast(`新建对话失败: ${err.message}`, true);
    }
  }

  async function refreshClientAndPlugins(opts) {
    const { API, state, $, showToast } = UI;
    if (opts && opts.hardReload) {
      try {
        await Promise.race([API.reloadExtensions(), new Promise((r) => setTimeout(r, 800))]);
      } catch {}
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
    const state = UI.state;
    const showToast = UI.showToast;
    if (!state.activeSessionId) {
      UI.applyViewMode(targetMode, false);
      if (targetMode === "studio" || targetMode === "geek_tui") {
        try { localStorage.setItem("soma.viewMode", targetMode); } catch {}
      }
      return;
    }
    const reqSessionId = state.activeSessionId;
    const reqSelSeq = state.selectionSeq;
    try {
      const summary = await UI.API.switchViewMode(reqSessionId, targetMode);
      if (reqSelSeq !== state.selectionSeq || reqSessionId !== state.activeSessionId) return;
      UI.applyViewMode(summary.view_mode, false);
      if (summary.view_mode === "studio" || summary.view_mode === "geek_tui") {
        try { localStorage.setItem("soma.viewMode", summary.view_mode); } catch {}
      }
      await refreshSessions();
      if (reqSelSeq !== state.selectionSeq || reqSessionId !== state.activeSessionId) return;
      showToast(`已切换至 ${summary.view_mode}`);
    } catch (err) {
      if (reqSelSeq !== state.selectionSeq || reqSessionId !== state.activeSessionId) return;
      showToast(`切换失败: ${err.message}`, true);
    }
  }

  Object.assign(UI, {
    refreshSessions,
    refreshActiveDetail,
    refreshAnnotationsGuarded,
    refreshAnnotations: refreshAnnotationsGuarded,
    isEmptyQuickSessionSummary,
    hasSavedDraft,
    discardEmptySessionIfUnused,
    purgeSessionState,
    selectSession,
    createQuickSession,
    refreshClientAndPlugins,
    switchViewModeRemote,
  });
})();
