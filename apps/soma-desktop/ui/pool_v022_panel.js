(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const ALLOWED_PROFILES = ["light", "balanced", "full"];
  const PROFILE_LABELS = { light: "轻载", balanced: "均衡", full: "极限全速" };
  const REQUEST_TIMEOUT_MS = 10000;

  let mounted = false, estopArmed = false, estopInFlight = false;
  let writeEpoch = 0, readEpoch = 0, activeWriteCount = 0, nextWriteToken = 0;
  let desiredProfile = null, sawConcurrentOverlap = false;
  const inFlightWrites = new Map();
  const confirmedProfile = { tier: null, snap: null, status: "disconnected" };

  const isValidProfile = (m) => typeof m === "string" && ALLOWED_PROFILES.includes(m);
  const isPoolOnline = () => !(UI.state && UI.state.engineAvailable === false);
  const hasInFlightMode = (m) => { for (const v of inFlightWrites.values()) if (v === m) return true; return false; };
  const isDisconnectError = (err) => {
    if (!err) return false;
    if ([502, 503, 504].includes(Number(err.status || 0))) return true;
    const code = String(err.errorCode || "").toLowerCase();
    if (["network_error", "offline", "econnrefused"].includes(code)) return true;
    return /failed to fetch|networkerror|connection refused|econnrefused|offline/.test(String(err.message || "").toLowerCase());
  };

  const makeEl = (tag, attrs, children) => UI.el(tag, attrs, children);
  const byId = (id) => document.getElementById(id);
  const notify = (msg, isError) => { if (typeof UI.showToast === "function") UI.showToast(msg, Boolean(isError)); };
  const errText = (err) => (err && err.message ? String(err.message) : "未知错误");
  const getConfirmedProfile = () => ({ tier: confirmedProfile.tier, snap: confirmedProfile.snap, status: confirmedProfile.status });

  function makeEstopIconSvg() {
    const existing = typeof document.querySelector === "function" ? document.querySelector("svg") : null;
    const ns = UI.SVG_NS || (existing && existing.namespaceURI) || "";
    if (!ns || typeof document.createElementNS !== "function") return null;
    const svg = document.createElementNS(ns, "svg");
    for (const [k, v] of [["width", "14"], ["height", "14"], ["viewBox", "0 0 24 24"], ["fill", "none"], ["stroke", "currentColor"], ["stroke-width", "2"], ["stroke-linecap", "round"], ["stroke-linejoin", "round"], ["aria-hidden", "true"]]) svg.setAttribute(k, v);
    const poly = document.createElementNS(ns, "polygon");
    poly.setAttribute("points", "7.86 2 16.14 2 22 7.86 22 16.14 16.14 22 7.86 22 2 16.14 2 7.86 7.86 2");
    svg.appendChild(poly);
    for (const [x1, y1, x2, y2] of [["12", "8", "12", "12"], ["12", "16", "12.01", "16"]]) {
      const l = document.createElementNS(ns, "line");
      l.setAttribute("x1", x1); l.setAttribute("y1", y1); l.setAttribute("x2", x2); l.setAttribute("y2", y2);
      svg.appendChild(l);
    }
    return svg;
  }

  function syncConfirmedProfileToStateAndMotion() {
    if (UI.state) UI.state.confirmedProfile = getConfirmedProfile();
    if (typeof UI.pushBrandMotionState === "function") return UI.pushBrandMotionState();
    if (typeof UI.syncBrandMotion !== "function") return;
    const poolConnected = isPoolOnline() && confirmedProfile.status !== "disconnected";
    const tier = poolConnected && confirmedProfile.status === "confirmed" && isValidProfile(confirmedProfile.tier) ? confirmedProfile.tier : null;
    const tierStatusText = tier ? PROFILE_LABELS[tier] : confirmedProfile.status === "unknown" ? "档位未知" : "单机模式";
    const hasPending = Boolean(UI.state && UI.state.pendingApprovals && UI.state.pendingApprovals.size > 0);
    const executing = Boolean(UI.state && UI.state.turnRunning && !hasPending);
    const phase = hasPending ? "waiting_approval" : executing ? "running" : "idle";
    const localStatusText = phase === "waiting_approval" ? "等待审批" : executing ? "本地回合执行中" : "本地就绪";
    UI.syncBrandMotion({ tier, executing, phase, poolConnected, localStatusText, tierStatusText });
  }

  function setConfirmedProfile(tier, snap, status) {
    confirmedProfile.tier = isValidProfile(tier) ? tier : null;
    confirmedProfile.snap = snap && typeof snap === "object" ? snap : null;
    confirmedProfile.status = status || (confirmedProfile.tier ? "confirmed" : "unknown");
    renderConfirmedProfile();
  }

  async function requestV022(method, path, body, timeoutMs = REQUEST_TIMEOUT_MS) {
    const opts = { method, headers: { Accept: "application/json" } };
    if (body !== undefined) { opts.headers["Content-Type"] = "application/json"; opts.body = JSON.stringify(body); }
    let timer = null;
    if (typeof AbortController === "function" && timeoutMs > 0) {
      const ctrl = new AbortController();
      opts.signal = ctrl.signal;
      timer = setTimeout(() => { try { ctrl.abort(); } catch {} }, timeoutMs);
    }
    let res;
    try { res = await fetch(path, opts); }
    catch (fetchErr) {
      const isAbort = fetchErr && fetchErr.name === "AbortError";
      const err = new Error(isAbort ? "请求超时" : errText(fetchErr || { message: "网络异常" }));
      err.errorCode = isAbort ? "timeout" : "network_error"; err.status = 0;
      throw err;
    } finally { if (timer !== null) clearTimeout(timer); }
    const text = await res.text();
    let data = null;
    if (text) { try { data = JSON.parse(text); } catch { data = { raw: text }; } }
    if (!res.ok) {
      const err = new Error((data && (data.message || data.error)) || `HTTP ${res.status}`);
      err.errorCode = data && data.errorCode ? String(data.errorCode) : `http_${res.status}`;
      err.status = res.status; err.payload = data;
      throw err;
    }
    return data;
  }

  const formatCacheHit = (p) => (typeof p === "number" && Number.isFinite(p) ? `${p.toFixed(1)}%` : "暂无");
  const formatLatency = (ms) => (typeof ms === "number" && Number.isFinite(ms) ? `${ms}ms` : "暂无");
  const formatSlotNum = (v) => (typeof v === "number" && Number.isFinite(v) ? String(v) : "暂无");
  const formatCompactTok = (n) => {
    if (n === null || n === undefined || n === "") return "暂无";
    const v = Number(n);
    if (!Number.isFinite(v)) return "暂无";
    return v <= 0 ? "0" : v >= 1_000_000 ? `${(v / 1_000_000).toFixed(2)}M` : v >= 10_000 ? `${(v / 1_000).toFixed(1)}k` : String(Math.round(v));
  };

  function setProfileButtonsState(activeMode, poolOnline) {
    const online = poolOnline !== undefined ? Boolean(poolOnline) : isPoolOnline();
    document.querySelectorAll("[data-v022-profile]").forEach((btn) => {
      const mode = btn.getAttribute("data-v022-profile");
      const active = Boolean(online && activeMode && mode === activeMode);
      btn.classList.toggle("is-active", active);
      btn.classList.toggle("btn-primary", active);
      btn.classList.toggle("btn-secondary", !active);
      btn.setAttribute("aria-pressed", String(active));
      btn.disabled = !online;
      btn.setAttribute("aria-disabled", String(!online));
      btn.title = online ? `切换资源档位至 ${PROFILE_LABELS[mode] || mode}` : "算力池未连接（:4771 离线），启动后可切换资源档位";
    });
  }

  function updateEstopScopeNote() {
    const note = byId("v022-estop-scope-note"), input = byId("v022-estop-run-id");
    if (!note) return;
    const runId = input ? input.value.trim() : "";
    note.textContent = runId ? `停止指定任务 ${runId}` : "停止全部托管任务";
    note.dataset.estopScope = runId ? "single" : "all";
  }

  function setEstopArmed(armed) {
    estopArmed = Boolean(armed);
    const bar = byId("v022-estop-confirm-bar"), armBtn = byId("btn-v022-estop-arm"), input = byId("v022-estop-run-id");
    if (!estopArmed && input) input.value = "";
    if (bar) bar.classList.toggle("is-hidden", !estopArmed);
    if (armBtn) armBtn.classList.toggle("is-hidden", estopArmed);
    updateEstopScopeNote();
  }

  function renderUsageSummary(data) {
    const callsEl = byId("v022-usage-calls"), errBadge = byId("v022-usage-err-badge");
    const tokensEl = byId("v022-usage-tokens"), cacheEl = byId("v022-usage-cache-hit");
    const latEl = byId("v022-usage-latency"), p95Badge = byId("v022-usage-p95-badge"), statusEl = byId("v022-usage-status");
    if (!data || typeof data !== "object" || !Object.keys(data).length) {
      for (const n of [callsEl, tokensEl, cacheEl, latEl]) if (n) n.textContent = "暂无";
      if (errBadge) errBadge.classList.add("is-hidden");
      if (p95Badge) p95Badge.classList.add("is-hidden");
      if (statusEl) statusEl.textContent = "暂无用量数据。";
      return;
    }
    const rawFailed = Number(data.failed);
    const failedCount = Number.isFinite(rawFailed) && rawFailed > 0 ? Math.trunc(rawFailed) : 0;
    if (callsEl) callsEl.textContent = formatCompactTok(data.calls);
    if (errBadge) { errBadge.textContent = `${failedCount} 异常`; errBadge.classList.toggle("is-hidden", failedCount <= 0); }
    if (tokensEl) tokensEl.textContent = formatCompactTok(data.totalTokens);
    if (cacheEl) cacheEl.textContent = formatCacheHit(data.cacheHitRatePct);
    if (latEl) latEl.textContent = formatLatency(data.avgLatencyMs);
    if (p95Badge) {
      const hasP95 = typeof data.p95LatencyMs === "number" && Number.isFinite(data.p95LatencyMs);
      if (hasP95) p95Badge.textContent = `P95 ${data.p95LatencyMs}ms`;
      p95Badge.classList.toggle("is-hidden", !hasP95);
    }
    if (statusEl) statusEl.textContent = "已同步全局调用摘要。";
  }

  function renderConfirmedProfile() {
    const card = byId("v022-profile-card"), badge = byId("v022-profile-current"), slotsEl = byId("v022-profile-slots");
    const online = isPoolOnline(), { tier, snap, status } = confirmedProfile;
    const isOff = !online || status === "disconnected";
    const isUnk = !isOff && (status !== "confirmed" || !tier);
    const stateKey = isOff ? "disconnected" : isUnk ? "unknown" : tier;
    if (card) { card.dataset.profileTier = stateKey; card.dataset.profileStatus = isOff ? "disconnected" : isUnk ? "unknown" : "confirmed"; }
    if (badge) {
      badge.className = isOff ? "badge badge-subtle" : isUnk || tier === "light" ? "badge badge-amber" : tier === "full" ? "badge badge-violet" : "badge badge-cyan";
      badge.textContent = isOff ? "未连接" : isUnk ? "档位未知" : PROFILE_LABELS[tier] || tier;
      badge.dataset.profileTier = stateKey;
    }
    setProfileButtonsState(isOff || isUnk ? null : tier, !isOff);
    if (slotsEl) {
      if (isOff) slotsEl.textContent = "未连接算力池（:4771），启动后可切换档位并查看并发上限。";
      else if (isUnk) slotsEl.textContent = "未能确认当前资源档位，请点击刷新核实。";
      else {
        const cfg = (snap && snap.configuredSlots) || {}, run = (snap && snap.runnableConcurrency) || {};
        slotsEl.textContent = `并发上限：全局 ${formatSlotNum(run.global)}/${formatSlotNum(cfg.global)} · 写入 ${formatSlotNum(run.writer)}/${formatSlotNum(cfg.writer)}`;
      }
    }
    syncConfirmedProfileToStateAndMotion();
  }

  function renderResourceProfile(snap) {
    if (!isPoolOnline()) return setConfirmedProfile(null, null, "disconnected");
    const mode = snap && typeof snap === "object" && snap.profile ? String(snap.profile) : "";
    return isValidProfile(mode) ? setConfirmedProfile(mode, snap, "confirmed") : setConfirmedProfile(null, null, "unknown");
  }

  async function reconcileResourceProfile(toastOnDiff) {
    const rSeq = ++readEpoch, wSnap = writeEpoch;
    const prevTier = confirmedProfile.status === "confirmed" ? confirmedProfile.tier : null;
    try {
      const snap = await requestV022("GET", "/desktop/v022/resource-profile");
      if (rSeq !== readEpoch || wSnap !== writeEpoch || activeWriteCount > 0) return { ok: false, tier: null, status: "unknown", stale: true };
      const mode = snap && typeof snap === "object" && snap.profile ? String(snap.profile) : "";
      if (!isValidProfile(mode)) { setConfirmedProfile(null, null, "unknown"); return { ok: false, tier: null, status: "unknown", stale: false }; }
      const changed = mode !== prevTier;
      setConfirmedProfile(mode, snap, "confirmed");
      if (toastOnDiff && changed) notify(`已核实当前资源档位为 ${PROFILE_LABELS[mode]}`);
      return { ok: true, tier: mode, status: "confirmed", stale: false };
    } catch (err) {
      if (rSeq !== readEpoch || wSnap !== writeEpoch || activeWriteCount > 0) return { ok: false, tier: null, status: "unknown", stale: true };
      const status = isDisconnectError(err) ? "disconnected" : "unknown";
      setConfirmedProfile(null, null, status);
      return { ok: false, tier: null, status, stale: false };
    }
  }

  function renderFailureLineage(info) {
    const pathEl = byId("v022-lineage-path"), badgeEl = byId("v022-lineage-badge"), noteEl = byId("v022-lineage-note");
    if (!info) {
      if (pathEl) pathEl.textContent = "暂无";
      if (badgeEl) { badgeEl.className = "badge badge-subtle"; badgeEl.textContent = "不可用"; }
      if (noteEl) noteEl.textContent = "无法读取故障记录状态。";
      return;
    }
    if (pathEl) pathEl.textContent = info.jsonlPath ? String(info.jsonlPath) : "暂无";
    if (badgeEl) {
      const hasCount = typeof info.recordCount === "number" && Number.isFinite(info.recordCount);
      badgeEl.className = info.exists ? "badge badge-emerald" : "badge badge-subtle";
      badgeEl.textContent = info.exists ? (hasCount ? `${info.recordCount} 条` : "数量未知") : "待创建";
    }
    if (noteEl) noteEl.textContent = info.redactionNote ? String(info.redactionNote) : "脱敏回灌已启用。";
  }

  async function switchResourceProfile(mode) {
    if (!isValidProfile(mode)) return notify(`非法资源档位: ${mode}`, true);
    if (!isPoolOnline()) return notify("算力池未连接（:4771 离线），启动后可切换资源档位", true);
    if (hasInFlightMode(mode) && desiredProfile === mode) return;
    desiredProfile = mode;
    const wSeq = ++writeEpoch, token = ++nextWriteToken;
    inFlightWrites.set(token, mode);
    activeWriteCount += 1;
    if (activeWriteCount > 1) sawConcurrentOverlap = true;
    let finished = false;
    const finishWrite = () => { if (!finished) { finished = true; inFlightWrites.delete(token); activeWriteCount = Math.max(0, activeWriteCount - 1); } };
    const isLatest = () => wSeq === writeEpoch;
    try {
      const snap = await requestV022("POST", "/desktop/v022/resource-profile", { profile: mode });
      finishWrite();
      const confirmedMode = snap && typeof snap === "object" && snap.profile ? String(snap.profile) : "";
      if (isLatest() && activeWriteCount === 0 && !sawConcurrentOverlap) {
        if (isValidProfile(confirmedMode)) { setConfirmedProfile(confirmedMode, snap, "confirmed"); return notify(`已切换资源档位至 ${PROFILE_LABELS[confirmedProfile.tier]}`); }
        const rec = await reconcileResourceProfile(false);
        if (!isLatest() || activeWriteCount > 0 || rec.stale) return;
        return notify(rec.ok ? `已确认资源档位为 ${PROFILE_LABELS[rec.tier]}` : "切换回执不明确，未能确认当前资源档位", !rec.ok);
      }
      if (isLatest() && activeWriteCount > 0) {
        sawConcurrentOverlap = true;
        if (isValidProfile(confirmedMode)) { setConfirmedProfile(confirmedMode, snap, "confirmed"); notify(`已切换资源档位至 ${PROFILE_LABELS[confirmedMode]}`); }
        return;
      }
      sawConcurrentOverlap = true;
      if (activeWriteCount === 0) { sawConcurrentOverlap = false; await reconcileResourceProfile(true); }
    } catch (err) {
      finishWrite();
      const needReconcile = activeWriteCount === 0 && sawConcurrentOverlap;
      if (needReconcile) sawConcurrentOverlap = false;
      if (!isLatest()) { if (needReconcile) await reconcileResourceProfile(true); return; }
      if (activeWriteCount > 0) { sawConcurrentOverlap = true; return; }
      if (Number(err && err.status) === 409) {
        const rec = await reconcileResourceProfile(false);
        if (!isLatest() || activeWriteCount > 0 || rec.stale) return;
        return notify(rec.ok ? `资源档位切换冲突（409），已重新核实为 ${PROFILE_LABELS[rec.tier]}：${errText(err)}` : `资源档位切换冲突（409），未能确认当前档位：${errText(err)}`, true);
      }
      if (isDisconnectError(err)) { setConfirmedProfile(null, null, "disconnected"); return notify(`算力池连接中断，切换未确认：${errText(err)}`, true); }
      const rec = await reconcileResourceProfile(needReconcile);
      if (!isLatest() || activeWriteCount > 0 || rec.stale) return;
      notify(rec.ok ? `切换资源档位失败，当前已核实为 ${PROFILE_LABELS[rec.tier]}：${errText(err)}` : `切换资源档位失败，当前档位未知：${errText(err)}`, true);
    } finally { finishWrite(); }
  }

  async function executeEmergencyStop() {
    if (estopInFlight) return;
    estopInFlight = true;
    const receiptBox = byId("v022-estop-receipt"), confirmBtn = byId("btn-v022-estop-confirm");
    const cancelBtn = byId("btn-v022-estop-cancel"), runIdInput = byId("v022-estop-run-id");
    const runId = runIdInput ? runIdInput.value.trim() : "";
    const payload = runId ? { confirmed: true, runId } : { confirmed: true };
    for (const n of [confirmBtn, cancelBtn, runIdInput]) if (n) n.disabled = true;
    try {
      const receipt = await requestV022("POST", "/desktop/v022/emergency-stop", payload);
      if (receiptBox) { receiptBox.classList.remove("is-hidden"); receiptBox.textContent = JSON.stringify(receipt, null, 2); }
      setEstopArmed(false);
      notify(runId ? `已发送停止指定任务 ${runId} 指令，回执已返回。` : "已发送停止全部托管任务指令，回执已返回。");
    } catch (err) {
      if (receiptBox) {
        receiptBox.classList.remove("is-hidden");
        receiptBox.textContent = JSON.stringify({ ok: false, errorCode: (err && err.errorCode) || "error", message: errText(err) }, null, 2);
      }
      notify(`独立强停未完成: ${errText(err)}`, true);
    } finally {
      estopInFlight = false;
      for (const n of [confirmBtn, cancelBtn, runIdInput]) if (n) n.disabled = false;
    }
  }

  function mountPoolV022Panel() {
    const root = byId("pool-v022-panel-root");
    if (!root || mounted) return;
    mounted = true;

    const refreshBtn = makeEl("button", { type: "button", id: "btn-v022-refresh", className: "btn btn-ghost btn-xs", text: "刷新" });
    refreshBtn.addEventListener("click", () => refreshPoolV022Panel());
    const metric = (label, id, extra) => makeEl("div", { className: "metric-card" }, [
      extra ? makeEl("div", { className: "metric-head" }, [makeEl("span", { className: "metric-label", text: label }), extra]) : makeEl("span", { className: "metric-label", text: label }),
      makeEl("span", { className: "metric-value mono", id, text: "暂无" }),
    ]);
    const usageCard = makeEl("div", { className: "inspector-card", id: "v022-usage-card" }, [
      makeEl("div", { className: "card-head-inline" }, [makeEl("h3", { text: "全局用量" }), refreshBtn]),
      makeEl("div", { className: "engine-grid" }, [
        metric("调用总数", "v022-usage-calls", makeEl("span", { className: "badge badge-rose is-hidden", id: "v022-usage-err-badge", text: "0 异常" })),
        metric("Token 总量", "v022-usage-tokens"),
        metric("缓存命中率", "v022-usage-cache-hit"),
        metric("平均延迟", "v022-usage-latency", makeEl("span", { className: "badge badge-subtle is-hidden", id: "v022-usage-p95-badge", text: "" })),
      ]),
      makeEl("div", { className: "empty-hint", id: "v022-usage-status", text: "待同步。" }),
    ]);
    const profileBtns = ALLOWED_PROFILES.map((mode) => {
      const btn = makeEl("button", { type: "button", className: "btn btn-secondary btn-xs", "data-v022-profile": mode, "aria-pressed": "false", text: PROFILE_LABELS[mode] });
      btn.addEventListener("click", () => switchResourceProfile(mode));
      return btn;
    });
    const profileCard = makeEl("div", { className: "inspector-card", id: "v022-profile-card" }, [
      makeEl("div", { className: "card-head-inline" }, [makeEl("h3", { text: "资源档位" }), makeEl("span", { className: "badge badge-subtle", id: "v022-profile-current", text: "未连接" })]),
      makeEl("div", { className: "seg-profile-group" }, profileBtns),
      makeEl("div", { className: "empty-hint", id: "v022-profile-slots", text: "未连接算力池，暂无并发上限。" }),
    ]);
    const armBtn = makeEl("button", { type: "button", id: "btn-v022-estop-arm", className: "btn btn-danger-estop btn-xs full-width" }, [makeEstopIconSvg(), makeEl("span", { text: "发起紧急停止（需确认）" })]);
    armBtn.addEventListener("click", () => setEstopArmed(true));
    const confirmBtn = makeEl("button", { type: "button", id: "btn-v022-estop-confirm", className: "btn btn-danger-estop btn-xs" }, [makeEstopIconSvg(), makeEl("span", { text: "确认强停" })]);
    confirmBtn.addEventListener("click", () => executeEmergencyStop());
    const cancelBtn = makeEl("button", { type: "button", id: "btn-v022-estop-cancel", className: "btn btn-ghost btn-xs", text: "取消" });
    cancelBtn.addEventListener("click", () => setEstopArmed(false));
    const runIdInput = makeEl("input", { type: "text", id: "v022-estop-run-id", placeholder: "可选任务 ID（留空表示强停全部）", "aria-label": "紧急停止任务 ID" });
    runIdInput.addEventListener("input", () => updateEstopScopeNote());
    const scopeNote = makeEl("div", { id: "v022-estop-scope-note", className: "honesty-note estop-scope-note", "data-estop-scope": "all", "aria-live": "polite", text: "停止全部托管任务" });
    const estopCard = makeEl("div", { className: "inspector-card", id: "v022-estop-card" }, [
      makeEl("div", { className: "card-head-inline" }, [makeEl("h3", { text: "紧急停止" }), makeEl("span", { className: "badge badge-rose", text: "危险控制" })]),
      makeEl("div", { className: "honesty-note", text: "直接终止托管进程组，需二次确认；离线时仍可独立下发。" }),
      armBtn,
      makeEl("div", { className: "is-hidden", id: "v022-estop-confirm-bar" }, [scopeNote, runIdInput, makeEl("div", { className: "form-actions" }, [cancelBtn, confirmBtn])]),
      makeEl("pre", { className: "code-box is-hidden", id: "v022-estop-receipt", text: "" }),
    ]);
    const lineageCard = makeEl("div", { className: "inspector-card", id: "v022-lineage-card" }, [
      makeEl("div", { className: "card-head-inline" }, [makeEl("h3", { text: "故障记录" }), makeEl("span", { className: "badge badge-subtle", id: "v022-lineage-badge", text: "待加载" })]),
      makeEl("div", { className: "mono ext-desc", id: "v022-lineage-path", text: "暂无" }),
      makeEl("div", { className: "honesty-note", id: "v022-lineage-note", text: "写入前自动脱敏。" }),
    ]);
    root.replaceChildren(
      makeEl("div", { className: "pool-v022-col" }, [usageCard, lineageCard]),
      makeEl("div", { className: "pool-v022-col" }, [profileCard, estopCard])
    );
    renderConfirmedProfile();
  }

  async function refreshPoolV022Panel() {
    mountPoolV022Panel();
    const rSeq = ++readEpoch, wSnap = writeEpoch, online = isPoolOnline();
    const usageJob = online
      ? requestV022("GET", "/desktop/v022/usage-summary").then(renderUsageSummary, (err) => {
          renderUsageSummary(null);
          const s = byId("v022-usage-status"); if (s) s.textContent = `未就绪: ${errText(err)}`;
        })
      : (renderUsageSummary(null), ((s) => s && (s.textContent = "未连接算力池，启动 :4771 后点击刷新同步。"))(byId("v022-usage-status")));
    const profileJob = online
      ? requestV022("GET", "/desktop/v022/resource-profile").then(
          (snap) => { if (rSeq === readEpoch && wSnap === writeEpoch && activeWriteCount === 0) renderResourceProfile(snap); },
          (err) => { if (rSeq === readEpoch && wSnap === writeEpoch && activeWriteCount === 0) setConfirmedProfile(null, null, isDisconnectError(err) ? "disconnected" : "unknown"); }
        )
      : (activeWriteCount === 0 ? setConfirmedProfile(null, null, "disconnected") : undefined, Promise.resolve());
    const lineageJob = requestV022("GET", "/desktop/v022/failure-lineage").then(renderFailureLineage, (err) => {
      renderFailureLineage(null);
      const n = byId("v022-lineage-note"); if (n) n.textContent = `读取失败: ${errText(err)}`;
    });
    await Promise.allSettled([usageJob, profileJob, lineageJob]);
  }

  Object.assign(UI, { mountPoolV022Panel, refreshPoolV022Panel, getConfirmedProfile, switchResourceProfile, setEstopArmed, PROFILE_LABELS });
  if (document.readyState === "loading") document.addEventListener("DOMContentLoaded", mountPoolV022Panel);
  else mountPoolV022Panel();
})();
