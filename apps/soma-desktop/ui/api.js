(() => {
  "use strict";

  async function requestJson(method, path, body) {
    const opts = {
      method,
      credentials: "same-origin",
      headers: {
        Accept: "application/json",
        "X-Soma-Client": "desktop-ui",
      },
    };
    if (body !== undefined) {
      opts.headers["Content-Type"] = "application/json";
      opts.body = JSON.stringify(body);
    }
    let res;
    try {
      res = await fetch(path, opts);
    } catch (err) {
      if (err instanceof TypeError) {
        const rawMsg = err.message || "Failed to fetch";
        throw new Error(
          `本地 Synoe 桌面服务已断开或未启动，请关闭当前窗口并重新启动 soma-desktop（原始错误：${rawMsg}）`
        );
      }
      throw err;
    }
    const text = await res.text();
    let data = null;
    if (text) {
      try {
        data = JSON.parse(text);
      } catch {
        data = { raw: text };
      }
    }
    if (!res.ok) {
      const msg = (data && data.error) || `HTTP ${res.status} ${res.statusText}`;
      throw new Error(msg);
    }
    return data;
  }

  window.SomaAPI = {
    getMeta: () => requestJson("GET", "/desktop/meta"),
    getEngineOverview: () => requestJson("GET", "/desktop/engine-overview"),
    getDiagnostics: () => requestJson("GET", "/desktop/diagnostics"),
    getSystemMetrics: () => requestJson("GET", "/desktop/system-metrics"),
    getUiPrefs: () => requestJson("GET", "/desktop/ui-prefs"),
    saveUiPrefs: (payload) => requestJson("POST", "/desktop/ui-prefs", payload),
    listWorkspaceFiles: (query, limit) => {
      const params = new URLSearchParams();
      if (query) params.set("q", String(query));
      if (limit) params.set("limit", String(limit));
      const qs = params.toString();
      return requestJson("GET", `/desktop/workspace-files${qs ? `?${qs}` : ""}`);
    },
    getWorkspaceTree: (dir, showHidden) => {
      const params = new URLSearchParams();
      if (dir) params.set("dir", String(dir));
      if (showHidden) params.set("show_hidden", "1");
      const qs = params.toString();
      return requestJson("GET", `/desktop/workspace-tree${qs ? `?${qs}` : ""}`);
    },
    getWorkspaceGitInfo: () => requestJson("GET", "/desktop/workspace-git-info"),
    revealWorkspacePath: (relPath) =>
      requestJson("POST", "/desktop/reveal-path", relPath ? { rel_path: String(relPath) } : {}),
    openNativeTui: (sessionId) =>
      requestJson("POST", "/desktop/open-tui", { session_id: sessionId }),
    pickFolder: (initialDir) =>
      requestJson("POST", "/desktop/pick-folder", initialDir ? { initial_dir: initialDir } : {}),
    captureScreenshot: (mode) =>
      requestJson("POST", "/desktop/capture-screenshot", { mode: mode || "region" }),
    sendDesktopNotification: (payload) =>
      requestJson("POST", "/desktop/notify", payload),

    getHealth: () => requestJson("GET", "/health"),
    getEngineStatus: () => requestJson("GET", "/v1/engine/status"),
    getEngineJobs: () => requestJson("GET", "/v1/engine/jobs"),
    getSwarmProjection: () => requestJson("GET", "/v1/engine/swarm"),
    listEngineMissions: () => requestJson("GET", "/v1/engine/missions"),
    controlEngineMission: (payload) => requestJson("POST", "/v1/engine/mission", payload),
    watchEngineMission: (missionId, sessionId, timeoutMs) => {
      const params = new URLSearchParams();
      if (sessionId) params.set("session_id", String(sessionId));
      if (timeoutMs !== undefined && timeoutMs !== null) {
        params.set("timeout_ms", String(timeoutMs));
      }
      const qs = params.toString();
      return requestJson(
        "GET",
        `/v1/engine/mission/${encodeURIComponent(missionId)}${qs ? `?${qs}` : ""}`
      );
    },
    listSubagents: () => requestJson("GET", "/v1/subagents"),
    getHealthySlots: (role, taskProfile) => {
      const params = new URLSearchParams();
      if (role) params.set("role", String(role));
      if (taskProfile) params.set("task_profile", String(taskProfile));
      const qs = params.toString();
      return requestJson("GET", `/v1/engine/healthy-slots${qs ? `?${qs}` : ""}`);
    },
    validatePlanDag: (sessionId, payload) =>
      requestJson(
        "POST",
        `/v1/sessions/${encodeURIComponent(sessionId)}/plan/validate-dag`,
        payload
      ),
    runSessionRace: (sessionId, payload) =>
      requestJson(
        "POST",
        `/v1/sessions/${encodeURIComponent(sessionId)}/race`,
        payload
      ),
    getLatestRace: (sessionId) =>
      requestJson("GET", `/v1/sessions/${encodeURIComponent(sessionId)}/race`),

    getGateway: () => requestJson("GET", "/v1/gateway"),
    configureGateway: (payload) => requestJson("POST", "/v1/gateway", payload),
    testGateway: (payload) => requestJson("POST", "/v1/gateway/test", payload),
    getVaultStatus: () => requestJson("GET", "/desktop/vault/status"),
    deleteVaultKey: (providerId) =>
      requestJson("POST", "/desktop/vault/delete", { provider_id: String(providerId || "") }),
    activateDesktopGateway: (payload) => requestJson("POST", "/desktop/gateway/activate", payload),
    testDesktopGateway: (payload) => requestJson("POST", "/desktop/gateway/test", payload),
    discoverLocalModels: () => requestJson("GET", "/desktop/discover-local-models"),

    getTools: () => requestJson("GET", "/v1/tools"),
    getConfig: () => requestJson("GET", "/v1/config"),
    saveConfig: (payload) => requestJson("POST", "/v1/config", payload),
    saveUserConfig: (payload) => requestJson("POST", "/v1/config/user", payload),
    getPermissionRules: () => requestJson("GET", "/v1/permissions/rules"),
    savePermissionRules: (payload) => requestJson("POST", "/v1/permissions/rules", payload),
    listSkills: () => requestJson("GET", "/v1/skills"),
    listCommands: () => requestJson("GET", "/v1/commands"),
    getCommandsCatalog: () => requestJson("GET", "/v1/commands/catalog"),
    listAttachments: () => requestJson("GET", "/v1/attachments"),
    uploadAttachment: (payload) => requestJson("POST", "/v1/attachments", payload),
    getAttachment: (id) => requestJson("GET", `/v1/attachments/${encodeURIComponent(id)}`),
    setWorkspace: (workspaceRoot) =>
      requestJson("POST", "/v1/workspace", { workspace_root: workspaceRoot }),
    getWorkspaceDiff: () => requestJson("GET", "/v1/workspace/diff"),
    applyWorktree: (payload) => requestJson("POST", "/v1/workspace/apply", payload),
    commitWorkspace: (payload) => requestJson("POST", "/v1/workspace/commit", payload),
    createPrDraft: (payload) => requestJson("POST", "/v1/workspace/pr-draft", payload),
    listExtensions: () => requestJson("GET", "/v1/extensions"),
    installExtension: (payload) =>
      requestJson("POST", "/v1/extensions/install", payload),
    reloadExtensions: () => requestJson("POST", "/v1/extensions/reload"),
    toggleExtension: (id, payload) =>
      requestJson("POST", `/v1/extensions/${encodeURIComponent(id)}/toggle`, payload),
    restartExtension: (id) =>
      requestJson("POST", `/v1/extensions/${encodeURIComponent(id)}/restart`),
    removeExtension: (id) =>
      requestJson("DELETE", `/v1/extensions/${encodeURIComponent(id)}`),
    invokeTool: (sessionId, payload) =>
      requestJson("POST", `/v1/sessions/${encodeURIComponent(sessionId)}/tools/invoke`, payload),
    listApprovals: (sessionId) =>
      requestJson("GET", `/v1/sessions/${encodeURIComponent(sessionId)}/approvals`),
    resolveApproval: (sessionId, approvalId, payload) =>
      requestJson(
        "POST",
        `/v1/sessions/${encodeURIComponent(sessionId)}/approvals/${encodeURIComponent(approvalId)}`,
        payload
      ),

    listSessions: () => requestJson("GET", "/v1/sessions"),
    createSession: (payload) => requestJson("POST", "/v1/sessions", payload),
    deleteSession: (sessionId) =>
      requestJson("DELETE", `/v1/sessions/${encodeURIComponent(sessionId)}`),
    resumeSession: (sessionId) =>
      requestJson("GET", `/v1/sessions/${encodeURIComponent(sessionId)}`),
    listSessionRecords: (sessionId, opts) => {
      const params = new URLSearchParams();
      if (opts && opts.limit) params.set("limit", String(opts.limit));
      if (opts && opts.beforeSeq !== null && opts.beforeSeq !== undefined) {
        params.set("before_seq", String(opts.beforeSeq));
      }
      const qs = params.toString();
      return requestJson(
        "GET",
        `/v1/sessions/${encodeURIComponent(sessionId)}/records${qs ? `?${qs}` : ""}`
      );
    },
    attachClient: (sessionId, payload) =>
      requestJson("POST", `/v1/sessions/${encodeURIComponent(sessionId)}/attach`, payload),
    switchViewMode: (sessionId, viewMode) =>
      requestJson("POST", `/v1/sessions/${encodeURIComponent(sessionId)}/view-mode`, {
        view_mode: viewMode,
      }),
    setPermissionMode: (sessionId, permissionMode) =>
      requestJson("POST", `/v1/sessions/${encodeURIComponent(sessionId)}/permission-mode`, {
        permission_mode: permissionMode,
      }),
    submitTurn: (sessionId, payload) => {
      const body = payload ? { ...payload } : {};
      if (Array.isArray(body.attachment_ids) && body.attachment_ids.length === 0) {
        delete body.attachment_ids;
      }
      return requestJson("POST", `/v1/sessions/${encodeURIComponent(sessionId)}/turns`, body);
    },
    cancelTurn: (sessionId) =>
      requestJson("POST", `/v1/sessions/${encodeURIComponent(sessionId)}/cancel`, {}),
    dispatchToEngine: (sessionId, payload) =>
      requestJson("POST", `/v1/sessions/${encodeURIComponent(sessionId)}/dispatch`, payload),

    getUsageCalls: (sessionId) =>
      requestJson("GET", `/v1/sessions/${encodeURIComponent(sessionId)}/usage-calls`),
    listCheckpoints: (sessionId) =>
      requestJson("GET", `/v1/sessions/${encodeURIComponent(sessionId)}/checkpoints`),
    rewindSession: (sessionId, payload) =>
      requestJson("POST", `/v1/sessions/${encodeURIComponent(sessionId)}/rewind`, payload),
    forkSession: (sessionId, payload) =>
      requestJson("POST", `/v1/sessions/${encodeURIComponent(sessionId)}/fork`, payload),
    listBgProcesses: (sessionId) =>
      requestJson("GET", `/v1/sessions/${encodeURIComponent(sessionId)}/bg-processes`),
    stopBgProcess: (sessionId, procId) =>
      requestJson(
        "POST",
        `/v1/sessions/${encodeURIComponent(sessionId)}/bg-processes/${encodeURIComponent(procId)}/stop`,
        {}
      ),

    writeMemory: (payload) => requestJson("POST", "/v1/memory", payload),
    recallMemory: (payload) => requestJson("POST", "/v1/memory/recall", payload),
    getLspStatus: () => requestJson("GET", "/v1/lsp/status"),
    getPlanReview: (sessionId) =>
      requestJson("GET", `/v1/sessions/${encodeURIComponent(sessionId)}/plan-review`),
    resolvePlanReview: (sessionId, payload) =>
      requestJson(
        "POST",
        `/v1/sessions/${encodeURIComponent(sessionId)}/plan-review/resolve`,
        payload
      ),
    getModelTier: (sessionId) =>
      requestJson("GET", `/v1/sessions/${encodeURIComponent(sessionId)}/model-tier`),
    setModelTier: (sessionId, tier) =>
      requestJson("POST", `/v1/sessions/${encodeURIComponent(sessionId)}/model-tier`, { tier }),
    reflectSession: (sessionId, payload) =>
      requestJson(
        "POST",
        `/v1/sessions/${encodeURIComponent(sessionId)}/reflect`,
        payload || {}
      ),
    listEvolvedCandidates: () => requestJson("GET", "/v1/memory/candidates"),
    gateEvolvedCandidate: (candidateId, payload) =>
      requestJson(
        "POST",
        `/v1/memory/candidates/${encodeURIComponent(candidateId)}/gate`,
        payload || {}
      ),
    promoteEvolvedCandidate: (candidateId, payload) =>
      requestJson(
        "POST",
        `/v1/memory/candidates/${encodeURIComponent(candidateId)}/promote`,
        payload || {}
      ),
    rollbackEvolvedCandidate: (candidateId, payload) =>
      requestJson(
        "POST",
        `/v1/memory/candidates/${encodeURIComponent(candidateId)}/rollback`,
        payload || {}
      ),
    exportAudit: (sessionId) =>
      requestJson("GET", `/v1/sessions/${encodeURIComponent(sessionId)}/audit`),

    listAnnotations: (sessionId) =>
      requestJson("GET", `/v1/sessions/${encodeURIComponent(sessionId)}/annotations`),
    addAnnotation: (sessionId, payload) =>
      requestJson("POST", `/v1/sessions/${encodeURIComponent(sessionId)}/annotations`, payload),
    deleteAnnotation: (sessionId, annId) =>
      requestJson(
        "DELETE",
        `/v1/sessions/${encodeURIComponent(sessionId)}/annotations/${encodeURIComponent(annId)}`
      ),
    clearAnnotations: (sessionId) =>
      requestJson("DELETE", `/v1/sessions/${encodeURIComponent(sessionId)}/annotations`),
    feedAnnotations: (sessionId, payload) =>
      requestJson("POST", `/v1/sessions/${encodeURIComponent(sessionId)}/annotations/feed`, payload),

    listTodos: (sessionId) =>
      requestJson("GET", `/v1/sessions/${encodeURIComponent(sessionId)}/todos`),
    getPendingQuestion: (sessionId) =>
      requestJson("GET", `/v1/sessions/${encodeURIComponent(sessionId)}/ask-user`),
    answerQuestion: (sessionId, payload) =>
      requestJson(
        "POST",
        `/v1/sessions/${encodeURIComponent(sessionId)}/ask-user/answer`,
        payload
      ),
    compactSession: (sessionId, payload) =>
      requestJson(
        "POST",
        `/v1/sessions/${encodeURIComponent(sessionId)}/compact`,
        payload || {}
      ),
    getContextMeter: (sessionId) =>
      requestJson("GET", `/v1/sessions/${encodeURIComponent(sessionId)}/context-meter`),
    terminalWrite: (sessionId, payload) =>
      requestJson(
        "POST",
        `/v1/sessions/${encodeURIComponent(sessionId)}/terminal/write`,
        payload
      ),
    terminalPoll: (sessionId, offset) =>
      requestJson(
        "GET",
        `/v1/sessions/${encodeURIComponent(sessionId)}/terminal/poll?offset=${encodeURIComponent(String(offset || 0))}`
      ),
    terminalResize: (sessionId, payload) =>
      requestJson(
        "POST",
        `/v1/sessions/${encodeURIComponent(sessionId)}/terminal/resize`,
        payload
      ),
    terminalClose: (sessionId) =>
      requestJson(
        "POST",
        `/v1/sessions/${encodeURIComponent(sessionId)}/terminal/close`,
        {}
      ),

    listSchedules: () => requestJson("GET", "/v1/schedules"),
    createSchedule: (payload) => requestJson("POST", "/v1/schedules", payload),
    toggleSchedule: (id, payload) =>
      requestJson("POST", `/v1/schedules/${encodeURIComponent(id)}/toggle`, payload || {}),
    runSchedule: (id) =>
      requestJson("POST", `/v1/schedules/${encodeURIComponent(id)}/run`, {}),
    deleteSchedule: (id) =>
      requestJson("DELETE", `/v1/schedules/${encodeURIComponent(id)}`),

    listGoals: () => requestJson("GET", "/v1/goals"),
    createGoal: (payload) => requestJson("POST", "/v1/goals", payload),
    pauseGoal: (id) =>
      requestJson("POST", `/v1/goals/${encodeURIComponent(id)}/pause`, {}),
    resumeGoal: (id) =>
      requestJson("POST", `/v1/goals/${encodeURIComponent(id)}/resume`, {}),
    stopGoal: (id) =>
      requestJson("POST", `/v1/goals/${encodeURIComponent(id)}/stop`, {}),

    getSynoeOverview: () => requestJson("GET", "/v1/synoe/overview"),
    getSynoeEvents: (sinceSeq) => {
      const n = Number(sinceSeq || 0);
      const safe = Number.isFinite(n) && n > 0 ? Math.floor(n) : 0;
      return requestJson("GET", `/v1/synoe/events?since_seq=${encodeURIComponent(String(safe))}`);
    },
    controlSynoeTask: (taskId, payload) =>
      requestJson(
        "POST",
        `/v1/synoe/tasks/${encodeURIComponent(taskId)}/control`,
        payload
      ),
    confirmSynoeRecovery: (payload) =>
      requestJson("POST", "/v1/synoe/recovery/confirm", payload),
    getSynoeAcceptance: () => requestJson("GET", "/v1/synoe/acceptance"),

    connectSessionEvents: (sessionId, handlers) => {
      const cursor = handlers && Number(handlers.lastEventId || 0);
      const qs = cursor > 0 ? `?last_event_id=${encodeURIComponent(String(Math.floor(cursor)))}` : "";
      const url = `/v1/sessions/${encodeURIComponent(sessionId)}/events${qs}`;
      const es = new EventSource(url);
      es.addEventListener("open", () => {
        if (handlers.onOpen) handlers.onOpen();
      });
      es.addEventListener("error", (err) => {
        if (handlers.onError) handlers.onError(err);
      });
      es.addEventListener("bridge", (ev) => {
        try {
          const parsed = JSON.parse(ev.data);
          if (handlers.onEvent) handlers.onEvent(parsed, ev.lastEventId || "");
        } catch (err) {
          if (handlers.onError) handlers.onError(err);
        }
      });
      return es;
    },
  };
})();
