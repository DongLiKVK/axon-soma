(() => {
  "use strict";

  async function requestJson(method, path, body) {
    const opts = {
      method,
      headers: { Accept: "application/json" },
    };
    if (body !== undefined) {
      opts.headers["Content-Type"] = "application/json";
      opts.body = JSON.stringify(body);
    }
    const res = await fetch(path, opts);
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
    openNativeTui: (sessionId) =>
      requestJson("POST", "/desktop/open-tui", { session_id: sessionId }),

    getHealth: () => requestJson("GET", "/health"),
    getEngineStatus: () => requestJson("GET", "/v1/engine/status"),
    getEngineJobs: () => requestJson("GET", "/v1/engine/jobs"),

    getGateway: () => requestJson("GET", "/v1/gateway"),
    configureGateway: (payload) => requestJson("POST", "/v1/gateway", payload),

    getTools: () => requestJson("GET", "/v1/tools"),
    setWorkspace: (workspaceRoot) =>
      requestJson("POST", "/v1/workspace", { workspace_root: workspaceRoot }),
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
    submitTurn: (sessionId, payload) =>
      requestJson("POST", `/v1/sessions/${encodeURIComponent(sessionId)}/turns`, payload),
    cancelTurn: (sessionId) =>
      requestJson("POST", `/v1/sessions/${encodeURIComponent(sessionId)}/cancel`, {}),
    dispatchToEngine: (sessionId, payload) =>
      requestJson("POST", `/v1/sessions/${encodeURIComponent(sessionId)}/dispatch`, payload),

    writeMemory: (payload) => requestJson("POST", "/v1/memory", payload),
    recallMemory: (payload) => requestJson("POST", "/v1/memory/recall", payload),
    exportAudit: (sessionId) =>
      requestJson("GET", `/v1/sessions/${encodeURIComponent(sessionId)}/audit`),

    connectSessionEvents: (sessionId, handlers) => {
      const url = `/v1/sessions/${encodeURIComponent(sessionId)}/events`;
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
          if (handlers.onEvent) handlers.onEvent(parsed);
        } catch (err) {
          if (handlers.onError) handlers.onError(err);
        }
      });
      return es;
    },
  };
})();
