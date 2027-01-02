(() => {
  "use strict";

  function localizeApiError(status, rawMsg) {
    const raw = String(rawMsg || "").trim();
    const cleaned = raw.replace(/^invalid bridge request:\s*/i, "").trim();
    const lower = cleaned.toLowerCase();

    if (lower.includes("chained or shell-interpolated command")) {
      return "含管道、串接或变量替换的复合命令无法保存为复用规则";
    }
    if (lower.includes("axon-rs engine is not configured")) {
      return "尚未配置 Axon 算力引擎（:4771）";
    }
    if (lower.includes("provider_id is required")) {
      return "请填写服务商 ID（provider_id）";
    }
    if (lower.includes("endpoint_url is required")) {
      return "请填写网关端点地址（endpoint_url）";
    }
    if (lower.includes("default_model is required")) {
      return "请填写默认模型名称（default_model）";
    }
    if (lower.includes("cron_expr") && lower.includes("run_at")) {
      return "请至少填写 Cron 表达式或一次性执行时间";
    }
    if (lower.includes("no annotations") || lower.includes("annotations is empty")) {
      return "当前没有可回喂的暂存批注";
    }
    if (lower.includes("nothing to commit") || lower.includes("clean working tree")) {
      return "当前工作区无未提交变更";
    }
    if (lower.includes("not a git repository")) {
      return "当前目录不是 Git 仓库";
    }
    if (lower.includes("approval not found")) {
      return "未找到该待审批项，可能已处理或过期 (404)";
    }
    if (lower.includes("extension not found")) {
      return "未找到指定扩展插件 (404)";
    }
    if (lower.includes("candidate not found")) {
      return "未找到该候选记忆 (404)";
    }
    if (lower.includes("session not found")) {
      return "未找到指定会话，可能已被删除或尚未创建 (404)";
    }
    if (status === 401) {
      return cleaned ? `鉴权失败 (401)：${cleaned}` : "鉴权失败 (401)：请检查密钥配置";
    }
    if (status === 403) {
      return cleaned ? `无权限执行该操作 (403)：${cleaned}` : "无权限执行该操作 (403)";
    }
    if (status === 404) {
      return cleaned ? `资源不存在或接口未就绪 (404)：${cleaned}` : "资源不存在或接口未就绪 (404)";
    }
    if (status === 409) {
      return cleaned ? `状态冲突 (409)：${cleaned}` : "当前状态冲突，请刷新后重试 (409)";
    }
    if (status === 429) {
      return cleaned ? `请求过于频繁 (429)：${cleaned}` : "请求过于频繁，请稍后重试 (429)";
    }
    if (status === 502 || status === 503 || status === 504) {
      return cleaned
        ? `上游服务暂时不可用 (${status})：${cleaned}`
        : `上游服务暂时不可用 (${status})`;
    }
    if (status >= 500) {
      return cleaned ? `服务内部错误 (${status})：${cleaned}` : `服务内部错误 (${status})`;
    }
    return cleaned || `请求失败 (HTTP ${status})`;
  }

  const requestTimeouts = {
    submitMs: 0,
    cancelMs: 10000,
  };

  async function requestJson(method, path, body, reqOpts) {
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
    const rawTimeout = reqOpts && reqOpts.timeoutMs !== undefined ? Number(reqOpts.timeoutMs) : 0;
    const timeoutMs = Number.isFinite(rawTimeout) && rawTimeout > 0 ? Math.floor(rawTimeout) : 0;
    let timer = null;
    let timedOut = false;
    const controller =
      timeoutMs > 0 && typeof AbortController === "function" ? new AbortController() : null;
    if (controller) {
      opts.signal = controller.signal;
    }
    let res;
    let text;
    try {
      if (controller) {
        let onTimeoutReject = null;
        const timeoutPromise = new Promise((_, reject) => {
          onTimeoutReject = reject;
        });
        timer = setTimeout(() => {
          timedOut = true;
          try {
            controller.abort();
          } catch {
            // Ignore abort errors on already-settled fetches.
          }
          const timeoutErr = new Error(`请求超时 (${timeoutMs}ms)：${method} ${path}`);
          timeoutErr.name = "TimeoutError";
          timeoutErr.isTimeout = true;
          timeoutErr.isRealTimerTimeout = true;
          timeoutErr.timeoutMs = timeoutMs;
          onTimeoutReject(timeoutErr);
        }, timeoutMs);
        const runFetch = async () => {
          const r = await fetch(path, opts);
          const t = await r.text();
          return { r, t };
        };
        const fetchPromise = runFetch();
        fetchPromise.catch(() => {});
        const out = await Promise.race([fetchPromise, timeoutPromise]);
        res = out.r;
        text = out.t;
      } else {
        res = await fetch(path, opts);
        text = await res.text();
      }
    } catch (err) {
      if (timedOut && (!err || !err.isRealTimerTimeout)) {
        const timeoutErr = new Error(`请求超时 (${timeoutMs}ms)：${method} ${path}`);
        timeoutErr.name = "TimeoutError";
        timeoutErr.isTimeout = true;
        timeoutErr.isRealTimerTimeout = true;
        timeoutErr.timeoutMs = timeoutMs;
        timeoutErr.cause = err;
        throw timeoutErr;
      }
      if (err instanceof TypeError) {
        const rawMsg = err.message || "Failed to fetch";
        throw new Error(
          `本地 Soma 桌面服务已断开或未启动，请关闭当前窗口并重新启动 soma-desktop（原始错误：${rawMsg}）`
        );
      }
      throw err;
    } finally {
      if (timer !== null) {
        clearTimeout(timer);
        timer = null;
      }
    }
    let data = null;
    if (text) {
      try {
        data = JSON.parse(text);
      } catch {
        data = { raw: text };
      }
    }
    if (!res.ok) {
      const rawMsg = (data && data.error) || `HTTP ${res.status} ${res.statusText}`;
      const err = new Error(localizeApiError(res.status, rawMsg));
      err.status = res.status;
      err.rawMessage = rawMsg;
      throw err;
    }
    return data;
  }

  let pendingDefaultSave = null;

  async function readDefaultPermission() {
    if (pendingDefaultSave) await pendingDefaultSave;
    const prefs = await window.SomaAPI.getUiPrefs();
    return prefs.default_permission_mode || "safe_auto";
  }

  window.SomaAPI = {
    engineering: (payload)=>requestJson("POST","/desktop/engineering",payload),
    requestTimeouts,
    readDefaultPermission,
    saveDefaultPermission: async mode => {
      const save = window.SomaAPI.saveUiPrefs({ default_permission_mode: mode });
      pendingDefaultSave = save;
      try {
        const prefs = await save;
        if (prefs.default_permission_mode !== mode) throw new Error("桌面服务未确认保存");
        return mode;
      } finally {
        if (pendingDefaultSave === save) pendingDefaultSave = null;
      }
    },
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
    createSession: async (payload) => {
      const mode = await readDefaultPermission();
      const summary = await requestJson("POST", "/v1/sessions", {
        ...payload, initial_permission_mode: mode,
      });
      if (summary.permission_mode !== mode) {
        throw new Error("当前服务未应用默认权限，请检查服务版本和会话权限");
      }
      return summary;
    },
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
    submitTurn: (sessionId, payload, reqOpts) => {
      const body = payload ? { ...payload } : {};
      if (Array.isArray(body.attachment_ids) && body.attachment_ids.length === 0) {
        delete body.attachment_ids;
      }
      const cfgMs =
        window.SomaAPI && window.SomaAPI.requestTimeouts
          ? window.SomaAPI.requestTimeouts.submitMs
          : requestTimeouts.submitMs;
      const timeoutMs = reqOpts && reqOpts.timeoutMs !== undefined ? reqOpts.timeoutMs : cfgMs;
      return requestJson(
        "POST",
        `/v1/sessions/${encodeURIComponent(sessionId)}/turns`,
        body,
        { timeoutMs }
      );
    },
    cancelTurn: (sessionId, reqOpts) => {
      const cfgMs =
        window.SomaAPI && window.SomaAPI.requestTimeouts
          ? window.SomaAPI.requestTimeouts.cancelMs
          : requestTimeouts.cancelMs;
      const timeoutMs = reqOpts && reqOpts.timeoutMs !== undefined ? reqOpts.timeoutMs : cfgMs;
      return requestJson(
        "POST",
        `/v1/sessions/${encodeURIComponent(sessionId)}/cancel`,
        {},
        { timeoutMs }
      );
    },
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
    terminalPoll: (sessionId, offset) => {
      const raw = offset && typeof offset === "object" ? offset.offset : offset;
      const n = Number(raw);
      const safeOffset = Number.isFinite(n) && n >= 0 ? Math.floor(n) : 0;
      return requestJson(
        "GET",
        `/v1/sessions/${encodeURIComponent(sessionId)}/terminal/poll?offset=${encodeURIComponent(String(safeOffset))}`
      );
    },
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
    getSynoeMasterStatus: () => requestJson("GET", "/v1/synoe/master/status"),
    listSynoeMasterRuns: () => requestJson("GET", "/v1/synoe/master/runs"),
    intakeSynoeMasterGoal: (payload) => requestJson("POST", "/v1/synoe/master/runs/intake", payload),
    getSynoeMasterRun: (runId) => requestJson("GET", `/v1/synoe/master/runs/${encodeURIComponent(runId)}`),
    previewSynoeMasterPlan: (runId, payload) => requestJson("POST", `/v1/synoe/master/runs/${encodeURIComponent(runId)}/plan-preview`, payload || {}),
    submitSynoeMasterRun: (runId, payload) => requestJson("POST", `/v1/synoe/master/runs/${encodeURIComponent(runId)}/submit`, payload || {}),
    pollSynoeMasterRun: (runId, payload) => requestJson("POST", `/v1/synoe/master/runs/${encodeURIComponent(runId)}/poll`, payload || {}),
    preacceptSynoeMasterRun: (runId, payload) => requestJson("POST", `/v1/synoe/master/runs/${encodeURIComponent(runId)}/preaccept`, payload || {}),
    recordSynoeMasterVerdict: (runId, payload) => requestJson("POST", `/v1/synoe/master/runs/${encodeURIComponent(runId)}/verdict`, payload || {}),
    revokeSynoeMasterRun: (runId, payload) => requestJson("POST", `/v1/synoe/master/runs/${encodeURIComponent(runId)}/revoke`, payload || {}),
    pollSynoeMasterInbox: (payload) => requestJson("POST", "/v1/synoe/master/inbox/poll", payload || {}),
    listSynoeMasterNotifications: () => requestJson("GET", "/v1/synoe/master/notifications"),
    confirmSynoeMasterRecovery: (payload) => requestJson("POST", "/v1/synoe/master/recovery/confirm", payload || {}),
    getSynoeMasterEvents: (runId, sinceSeq) => {
      const qs = new URLSearchParams();
      if (runId) qs.set("run_id", String(runId));
      const n = Number(sinceSeq || 0);
      qs.set("since_seq", String(Number.isFinite(n) && n > 0 ? Math.floor(n) : 0));
      return requestJson("GET", `/v1/synoe/master/events?${qs.toString()}`);
    },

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
