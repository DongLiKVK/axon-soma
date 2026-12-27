(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const ALLOWED_PROFILES = ["light", "balanced", "full"];
  const PROFILE_LABELS = {
    light: "轻载 (light)",
    balanced: "均衡 (balanced)",
    full: "全速 (full)",
  };

  let mounted = false;
  let estopArmed = false;

  function makeEl(tag, attrs, children) {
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

  function byId(id) {
    return document.getElementById(id);
  }

  function notify(msg, isError) {
    if (typeof UI.showToast === "function") {
      UI.showToast(msg, Boolean(isError));
    }
  }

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

  function formatCacheHit(pct) {
    if (typeof pct !== "number" || Number.isNaN(pct)) return "—";
    return `${pct.toFixed(1)}%`;
  }

  function formatLatency(avg, p95) {
    if (typeof avg !== "number" && typeof p95 !== "number") return "—";
    const avgStr = typeof avg === "number" ? `${avg}ms` : "—";
    const p95Str = typeof p95 === "number" ? `${p95}ms` : "—";
    return `${avgStr} / ${p95Str}`;
  }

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
    const tokensEl = byId("v022-usage-tokens");
    const cacheEl = byId("v022-usage-cache-hit");
    const latEl = byId("v022-usage-latency");
    const statusEl = byId("v022-usage-status");
    if (!data) {
      if (callsEl) callsEl.textContent = "0";
      if (tokensEl) tokensEl.textContent = "0";
      if (cacheEl) cacheEl.textContent = "—";
      if (latEl) latEl.textContent = "—";
      return;
    }
    if (callsEl) {
      callsEl.textContent = `${data.calls ?? 0} (ok:${data.completed ?? 0} err:${data.failed ?? 0})`;
    }
    if (tokensEl) {
      tokensEl.textContent = `${data.totalTokens ?? 0} (in:${data.promptTokens ?? 0} out:${data.completionTokens ?? 0})`;
    }
    if (cacheEl) cacheEl.textContent = formatCacheHit(data.cacheHitRatePct);
    if (latEl) latEl.textContent = formatLatency(data.avgLatencyMs, data.p95LatencyMs);
    if (statusEl) {
      statusEl.textContent = "已从 :4771 同步全局逐调用用量摘要。";
    }
  }

  function renderResourceProfile(snap) {
    const badge = byId("v022-profile-current");
    const slotsEl = byId("v022-profile-slots");
    if (!snap || !snap.profile) {
      if (badge) {
        badge.className = "badge badge-subtle";
        badge.textContent = "offline";
      }
      if (slotsEl) slotsEl.textContent = "算力池离线，无法读取当前档位。";
      setProfileButtonsState(null);
      return;
    }
    const mode = String(snap.profile);
    if (badge) {
      badge.className = mode === "full" ? "badge badge-emerald" : mode === "balanced" ? "badge badge-cyan" : "badge badge-amber";
      badge.textContent = mode;
    }
    setProfileButtonsState(mode);
    if (slotsEl) {
      const cfg = snap.configuredSlots || {};
      const run = snap.runnableConcurrency || {};
      slotsEl.textContent = `并发上限: global ${run.global ?? 0}/${cfg.global ?? 0} · writer ${run.writer ?? 0}/${cfg.writer ?? 0} · cli ${run.cli ?? 0}/${cfg.cli ?? 0}`;
    }
  }

  function renderFailureLineage(info) {
    const pathEl = byId("v022-lineage-path");
    const badgeEl = byId("v022-lineage-badge");
    const noteEl = byId("v022-lineage-note");
    if (!info) return;
    if (pathEl) pathEl.textContent = info.jsonlPath || "—";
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
    try {
      const snap = await requestV022("POST", "/desktop/v022/resource-profile", { profile: mode });
      renderResourceProfile(snap);
      notify(`已切换资源档位至 ${PROFILE_LABELS[mode] || mode}`);
    } catch (err) {
      notify(`切换资源档位失败: ${err.message}`, true);
    }
  }

  async function executeEmergencyStop() {
    const receiptBox = byId("v022-estop-receipt");
    const confirmBtn = byId("btn-v022-estop-confirm");
    const runIdInput = byId("v022-estop-run-id");
    const runId = runIdInput ? runIdInput.value.trim() : "";
    const payload = { confirmed: true };
    if (runId) payload.runId = runId;

    if (confirmBtn) confirmBtn.disabled = true;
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
        makeEl("h3", { text: "v0.2.2 全局用量摘要" }),
        refreshBtn,
      ]),
      makeEl("div", { className: "engine-grid" }, [
        makeEl("div", { className: "metric-card" }, [
          makeEl("span", { className: "metric-label", text: "调用总数" }),
          makeEl("span", { className: "metric-value mono", id: "v022-usage-calls", text: "0" }),
        ]),
        makeEl("div", { className: "metric-card" }, [
          makeEl("span", { className: "metric-label", text: "Token 总量" }),
          makeEl("span", { className: "metric-value mono", id: "v022-usage-tokens", text: "0" }),
        ]),
        makeEl("div", { className: "metric-card" }, [
          makeEl("span", { className: "metric-label", text: "缓存命中率" }),
          makeEl("span", { className: "metric-value mono", id: "v022-usage-cache-hit", text: "—" }),
        ]),
        makeEl("div", { className: "metric-card" }, [
          makeEl("span", { className: "metric-label", text: "延迟 (avg / p95)" }),
          makeEl("span", { className: "metric-value mono", id: "v022-usage-latency", text: "—" }),
        ]),
      ]),
      makeEl("div", {
        className: "empty-hint",
        id: "v022-usage-status",
        text: "等待拉取 :4771 用量摘要。",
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
        makeEl("h3", { text: "三档资源模式" }),
        makeEl("span", { className: "badge badge-subtle", id: "v022-profile-current", text: "offline" }),
      ]),
      makeEl("div", { className: "form-actions" }, profileBtns),
      makeEl("div", {
        className: "empty-hint mono",
        id: "v022-profile-slots",
        text: "尚未连接 :4771 资源档位接口。",
      }),
    ]);

    const armBtn = makeEl("button", {
      type: "button",
      id: "btn-v022-estop-arm",
      className: "btn btn-secondary btn-xs full-width",
      text: "独立强停 (需二次确认)",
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
        makeEl("h3", { text: "独立强停 (Emergency Stop)" }),
        makeEl("span", { className: "badge badge-amber", text: "守护进程无关" }),
      ]),
      makeEl("div", {
        className: "honesty-note",
        text: "直接调用独立 CLI 终止托管进程组；必须经过显式二次确认。",
      }),
      armBtn,
      makeEl("div", { className: "is-hidden", id: "v022-estop-confirm-bar" }, [
        makeEl("input", {
          type: "text",
          id: "v022-estop-run-id",
          placeholder: "可选 runId（留空表示强停全部）",
          "aria-label": "Emergency stop runId",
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
        makeEl("h3", { text: "故障谱系 JSONL 回灌" }),
        makeEl("span", { className: "badge badge-subtle", id: "v022-lineage-badge", text: "待加载" }),
      ]),
      makeEl("div", { className: "mono ext-desc", id: "v022-lineage-path", text: "—" }),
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
    const [usageRes, profileRes, lineageRes] = await Promise.allSettled([
      requestV022("GET", "/desktop/v022/usage-summary"),
      requestV022("GET", "/desktop/v022/resource-profile"),
      requestV022("GET", "/desktop/v022/failure-lineage"),
    ]);

    if (usageRes.status === "fulfilled") {
      renderUsageSummary(usageRes.value);
    } else {
      renderUsageSummary(null);
      const statusEl = byId("v022-usage-status");
      if (statusEl) {
        statusEl.textContent = `离线/未就绪: ${usageRes.reason ? usageRes.reason.message : "unknown"}`;
      }
    }

    if (profileRes.status === "fulfilled") {
      renderResourceProfile(profileRes.value);
    } else {
      renderResourceProfile(null);
    }

    if (lineageRes.status === "fulfilled") {
      renderFailureLineage(lineageRes.value);
    }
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
