(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const ALLOWED_PROFILES = ["light", "balanced", "full"];
  const PROFILE_LABELS = { light: "轻载", balanced: "均衡", full: "全速" };

  let mounted = false;
  let estopArmed = false;
  let profileReqSeq = 0;

  const makeEl = (tag, attrs, children) => UI.el(tag, attrs, children);
  const byId = (id) => document.getElementById(id);
  const notify = (msg, isError) => {
    if (typeof UI.showToast === "function") UI.showToast(msg, Boolean(isError));
  };

  async function requestV022(method, path, body) {
    const opts = { method, headers: { Accept: "application/json" } };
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
      const code = data && data.errorCode ? String(data.errorCode) : `http_${res.status}`;
      const msg = (data && (data.message || data.error)) || `HTTP ${res.status}`;
      const err = new Error(msg);
      err.errorCode = code;
      err.payload = data;
      throw err;
    }
    return data;
  }

  const formatCacheHit = (pct) => (typeof pct === "number" && !Number.isNaN(pct) ? `${pct.toFixed(1)}%` : "暂无");
  const formatLatency = (avg) => (typeof avg === "number" ? `${avg}ms` : "暂无");
  const formatCompactTok = (n) => {
    const v = Number(n || 0);
    if (!Number.isFinite(v) || v <= 0) return "0";
    if (v >= 1_000_000) return `${(v / 1_000_000).toFixed(2)}M`;
    return v >= 10_000 ? `${(v / 1_000).toFixed(1)}k` : String(Math.round(v));
  };

  function setProfileButtonsState(activeMode) {
    document.querySelectorAll("[data-v022-profile]").forEach((btn) => {
      const mode = btn.getAttribute("data-v022-profile");
      const active = Boolean(activeMode && mode === activeMode);
      btn.classList.toggle("is-active", active);
      btn.classList.toggle("btn-primary", active);
      btn.classList.toggle("btn-secondary", !active);
      btn.setAttribute("aria-pressed", String(active));
    });
  }

  function setEstopArmed(armed) {
    estopArmed = Boolean(armed);
    const bar = byId("v022-estop-confirm-bar");
    const armBtn = byId("btn-v022-estop-arm");
    if (bar) bar.classList.toggle("is-hidden", !estopArmed);
    if (armBtn) armBtn.classList.toggle("is-hidden", estopArmed);
  }

  function renderUsageSummary(data) {
    const callsEl = byId("v022-usage-calls");
    const errBadge = byId("v022-usage-err-badge");
    const tokensEl = byId("v022-usage-tokens");
    const cacheEl = byId("v022-usage-cache-hit");
    const latEl = byId("v022-usage-latency");
    const p95Badge = byId("v022-usage-p95-badge");
    const statusEl = byId("v022-usage-status");
    if (!data || typeof data !== "object" || !Object.keys(data).length) {
      if (callsEl) callsEl.textContent = "0";
      if (errBadge) errBadge.classList.add("is-hidden");
      if (tokensEl) tokensEl.textContent = "0";
      if (cacheEl) cacheEl.textContent = "暂无";
      if (latEl) latEl.textContent = "暂无";
      if (p95Badge) p95Badge.classList.add("is-hidden");
      if (statusEl) statusEl.textContent = "暂无用量数据。";
      return;
    }
    const failedCount = Number(data.failed || 0);
    if (callsEl) callsEl.textContent = formatCompactTok(data.calls ?? 0);
    if (errBadge) {
      errBadge.textContent = `${failedCount} 异常`;
      errBadge.classList.toggle("is-hidden", failedCount <= 0);
    }
    if (tokensEl) tokensEl.textContent = formatCompactTok(data.totalTokens ?? 0);
    if (cacheEl) cacheEl.textContent = formatCacheHit(data.cacheHitRatePct);
    if (latEl) latEl.textContent = formatLatency(data.avgLatencyMs, data.p95LatencyMs);
    if (p95Badge) {
      if (typeof data.p95LatencyMs === "number") {
        p95Badge.textContent = `P95 ${data.p95LatencyMs}ms`;
        p95Badge.classList.remove("is-hidden");
      } else {
        p95Badge.classList.add("is-hidden");
      }
    }
    if (statusEl) {
      statusEl.textContent = "已同步全局调用摘要。";
    }
  }

  function renderResourceProfile(snap) {
    const badge = byId("v022-profile-current");
    const slotsEl = byId("v022-profile-slots");
    if (!snap || !snap.profile) {
      if (badge) {
        badge.className = "badge badge-subtle";
        badge.textContent = "离线";
      }
      if (slotsEl) slotsEl.textContent = "连接后显示当前档位并发上限。";
      setProfileButtonsState(null);
      return;
    }
    const mode = String(snap.profile);
    if (badge) {
      badge.className = mode === "full" ? "badge badge-emerald" : mode === "balanced" ? "badge badge-cyan" : "badge badge-amber";
      badge.textContent = PROFILE_LABELS[mode] || mode;
    }
    setProfileButtonsState(mode);
    if (slotsEl) {
      const cfg = snap.configuredSlots || {};
      const run = snap.runnableConcurrency || {};
      slotsEl.textContent = `并发上限：全局 ${run.global ?? 0}/${cfg.global ?? 0} · 写入 ${run.writer ?? 0}/${cfg.writer ?? 0}`;
    }
  }

  function renderFailureLineage(info) {
    const pathEl = byId("v022-lineage-path");
    const badgeEl = byId("v022-lineage-badge");
    const noteEl = byId("v022-lineage-note");
    if (!info) {
      if (pathEl) pathEl.textContent = "暂无";
      if (badgeEl) { badgeEl.className = "badge badge-subtle"; badgeEl.textContent = "离线"; }
      if (noteEl) noteEl.textContent = "无法读取故障记录状态。";
      return;
    }
    if (pathEl) pathEl.textContent = info.jsonlPath || "暂无";
    if (badgeEl) {
      badgeEl.className = info.exists ? "badge badge-emerald" : "badge badge-subtle";
      badgeEl.textContent = info.exists ? `${info.recordCount ?? 0} 条` : "待创建";
    }
    if (noteEl) {
      noteEl.textContent = info.redactionNote || "脱敏回灌已启用。";
    }
  }

  async function switchResourceProfile(mode) {
    if (!ALLOWED_PROFILES.includes(mode)) {
      notify(`非法资源档位: ${mode}`, true);
      return;
    }
    const seq = ++profileReqSeq;
    try {
      const snap = await requestV022("POST", "/desktop/v022/resource-profile", { profile: mode });
      if (seq === profileReqSeq) renderResourceProfile(snap);
      notify(`已切换资源档位至 ${PROFILE_LABELS[mode] || mode}`);
    } catch (err) {
      notify(`切换资源档位失败: ${err.message}`, true);
    }
  }

  async function executeEmergencyStop() {
    const receiptBox = byId("v022-estop-receipt");
    const confirmBtn = byId("btn-v022-estop-confirm");
    const cancelBtn = byId("btn-v022-estop-cancel");
    const runIdInput = byId("v022-estop-run-id");
    const runId = runIdInput ? runIdInput.value.trim() : "";
    const payload = { confirmed: true };
    if (runId) payload.runId = runId;

    if (confirmBtn) confirmBtn.disabled = true;
    if (cancelBtn) cancelBtn.disabled = true;
    try {
      const receipt = await requestV022("POST", "/desktop/v022/emergency-stop", payload);
      if (receiptBox) {
        receiptBox.classList.remove("is-hidden");
        receiptBox.textContent = JSON.stringify(receipt, null, 2);
      }
      setEstopArmed(false);
      notify("独立强停回执已返回。");
    } catch (err) {
      if (receiptBox) {
        receiptBox.classList.remove("is-hidden");
        receiptBox.textContent = JSON.stringify(
          { ok: false, errorCode: err.errorCode || "error", message: err.message },
          null,
          2
        );
      }
      notify(`独立强停未完成: ${err.message}`, true);
    } finally {
      if (confirmBtn) confirmBtn.disabled = false;
      if (cancelBtn) cancelBtn.disabled = false;
    }
  }

  function mountPoolV022Panel() {
    const root = byId("pool-v022-panel-root");
    if (!root || mounted) return;
    mounted = true;

    const refreshBtn = makeEl("button", {
      type: "button",
      id: "btn-v022-refresh",
      className: "btn btn-ghost btn-xs",
      text: "刷新",
    });
    refreshBtn.addEventListener("click", () => {
      refreshPoolV022Panel();
    });

    const usageCard = makeEl("div", { className: "inspector-card", id: "v022-usage-card" }, [
      makeEl("div", { className: "card-head-inline" }, [
        makeEl("h3", { text: "全局用量" }),
        refreshBtn,
      ]),
      makeEl("div", { className: "engine-grid" }, [
        makeEl("div", { className: "metric-card" }, [
          makeEl("div", { className: "metric-head" }, [
            makeEl("span", { className: "metric-label", text: "调用总数" }),
            makeEl("span", { className: "badge badge-rose is-hidden", id: "v022-usage-err-badge", text: "0 异常" }),
          ]),
          makeEl("span", { className: "metric-value mono", id: "v022-usage-calls", text: "0" }),
        ]),
        makeEl("div", { className: "metric-card" }, [
          makeEl("span", { className: "metric-label", text: "Token 总量" }),
          makeEl("span", { className: "metric-value mono", id: "v022-usage-tokens", text: "0" }),
        ]),
        makeEl("div", { className: "metric-card" }, [
          makeEl("span", { className: "metric-label", text: "缓存命中率" }),
          makeEl("span", { className: "metric-value mono", id: "v022-usage-cache-hit", text: "暂无" }),
        ]),
        makeEl("div", { className: "metric-card" }, [
          makeEl("div", { className: "metric-head" }, [
            makeEl("span", { className: "metric-label", text: "平均延迟" }),
            makeEl("span", { className: "badge badge-subtle is-hidden", id: "v022-usage-p95-badge", text: "" }),
          ]),
          makeEl("span", { className: "metric-value mono", id: "v022-usage-latency", text: "暂无" }),
        ]),
      ]),
      makeEl("div", {
        className: "empty-hint",
        id: "v022-usage-status",
        text: "连接后同步。",
      }),
    ]);

    const profileBtns = ALLOWED_PROFILES.map((mode) => {
      const btn = makeEl("button", {
        type: "button",
        className: "btn btn-secondary btn-xs",
        "data-v022-profile": mode,
        "aria-pressed": "false",
        text: PROFILE_LABELS[mode],
      });
      btn.addEventListener("click", () => switchResourceProfile(mode));
      return btn;
    });

    const profileCard = makeEl("div", { className: "inspector-card", id: "v022-profile-card" }, [
      makeEl("div", { className: "card-head-inline" }, [
        makeEl("h3", { text: "资源档位" }),
        makeEl("span", { className: "badge badge-subtle", id: "v022-profile-current", text: "离线" }),
      ]),
      makeEl("div", { className: "seg-profile-group" }, profileBtns),
      makeEl("div", {
        className: "empty-hint",
        id: "v022-profile-slots",
        text: "连接后显示并发上限。",
      }),
    ]);

    const armBtn = makeEl("button", {
      type: "button",
      id: "btn-v022-estop-arm",
      className: "btn btn-secondary btn-xs full-width",
      text: "发起紧急停止（需确认）",
    });
    armBtn.addEventListener("click", () => setEstopArmed(true));

    const confirmBtn = makeEl("button", {
      type: "button",
      id: "btn-v022-estop-confirm",
      className: "btn btn-primary btn-xs",
      text: "确认强停",
    });
    confirmBtn.addEventListener("click", () => executeEmergencyStop());

    const cancelBtn = makeEl("button", {
      type: "button",
      id: "btn-v022-estop-cancel",
      className: "btn btn-ghost btn-xs",
      text: "取消",
    });
    cancelBtn.addEventListener("click", () => setEstopArmed(false));

    const estopCard = makeEl("div", { className: "inspector-card", id: "v022-estop-card" }, [
      makeEl("div", { className: "card-head-inline" }, [
        makeEl("h3", { text: "紧急停止" }),
        makeEl("span", { className: "badge badge-amber", text: "独立控制" }),
      ]),
      makeEl("div", {
        className: "honesty-note",
        text: "直接终止托管进程组，需二次确认。",
      }),
      armBtn,
      makeEl("div", { className: "is-hidden", id: "v022-estop-confirm-bar" }, [
        makeEl("input", {
          type: "text",
          id: "v022-estop-run-id",
          placeholder: "可选任务 ID（留空表示强停全部）",
          "aria-label": "紧急停止任务 ID",
        }),
        makeEl("div", { className: "form-actions" }, [cancelBtn, confirmBtn]),
      ]),
      makeEl("pre", {
        className: "code-box is-hidden",
        id: "v022-estop-receipt",
        text: "",
      }),
    ]);

    const lineageCard = makeEl("div", { className: "inspector-card", id: "v022-lineage-card" }, [
      makeEl("div", { className: "card-head-inline" }, [
        makeEl("h3", { text: "故障记录" }),
        makeEl("span", { className: "badge badge-subtle", id: "v022-lineage-badge", text: "待加载" }),
      ]),
      makeEl("div", { className: "mono ext-desc", id: "v022-lineage-path", text: "暂无" }),
      makeEl("div", {
        className: "honesty-note",
        id: "v022-lineage-note",
        text: "写入前自动脱敏。",
      }),
    ]);

    root.replaceChildren(usageCard, profileCard, estopCard, lineageCard);
  }

  async function refreshPoolV022Panel() {
    mountPoolV022Panel();
    const pSeq = ++profileReqSeq;
    const online = !(UI.state && UI.state.engineAvailable === false);
    const usageJob = online
      ? requestV022("GET", "/desktop/v022/usage-summary").then(renderUsageSummary, (err) => {
          renderUsageSummary(null);
          const s = byId("v022-usage-status"); if (s) s.textContent = `离线/未就绪: ${err ? err.message : "unknown"}`;
        })
      : (renderUsageSummary(null), ((s) => s && (s.textContent = "单机模式，连接算力池后自动同步。"))(byId("v022-usage-status")));
    const profileJob = online
      ? requestV022("GET", "/desktop/v022/resource-profile").then(
          (snap) => pSeq === profileReqSeq && renderResourceProfile(snap),
          () => pSeq === profileReqSeq && renderResourceProfile(null)
        )
      : renderResourceProfile(null);
    const lineageJob = requestV022("GET", "/desktop/v022/failure-lineage").then(renderFailureLineage, (err) => {
      renderFailureLineage(null);
      const n = byId("v022-lineage-note"); if (n) n.textContent = `读取失败: ${err ? err.message : "unknown"}`;
    });
    await Promise.allSettled([usageJob, profileJob, lineageJob]);
  }

  Object.assign(UI, {
    mountPoolV022Panel,
    refreshPoolV022Panel,
  });

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", mountPoolV022Panel);
  } else {
    mountPoolV022Panel();
  }
})();
