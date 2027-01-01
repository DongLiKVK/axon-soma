(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { API, PANEL_LABELS, state, el, $, shortHash, showToast, provenanceBadgeInfo, fmtPct } = UI;

  let raceReqSeq = 0;
  let annReqSeq = 0;
  let engineReqSeq = 0;
  let slotsReqSeq = 0;
  let swarmReqSeq = 0;

  const fmtNum = (v, fallback = "暂无") =>
    typeof v === "number" && Number.isFinite(v) ? String(v) : fallback;
  const fmtText = (v, fallback = "未知") =>
    v === null || v === undefined || String(v).trim() === "" ? fallback : String(v);
  const errMsg = (err) => (err && err.message ? String(err.message) : "未知错误");

  function setDispatchSubmitAvailability(enabled, reason) {
    const form = $("inspector-dispatch-form");
    if (!form) return;
    const submitBtn = form.querySelector('button[type="submit"]');
    if (!submitBtn) return;
    submitBtn.disabled = !enabled;
    submitBtn.setAttribute("aria-disabled", String(!enabled));
    submitBtn.title = enabled ? "" : reason || "算力池未连接（:4771 离线），无法派发异步任务";
    form.dataset.poolOnline = enabled ? "true" : "false";
  }

  function syncBrandMotionSafe() {
    if (typeof UI.pushBrandMotionState === "function") {
      UI.pushBrandMotionState();
    }
  }

  function setComputeSrcPill(id, dotTone, text, title) {
    const node = $(id);
    if (!node) return;
    const dotCls = dotTone ? `compute-src-dot is-${dotTone}` : "compute-src-dot";
    node.title = title || "";
    node.replaceChildren(
      el("span", { className: dotCls, "aria-hidden": "true" }),
      el("span", { text })
    );
  }

  function renderComputeOfflineActions(offline) {
    const wrap = $("compute-offline-actions");
    if (!wrap) return;
    if (!offline) {
      wrap.replaceChildren();
      return;
    }
    const retryBtn = el("button", {
      type: "button",
      className: "btn btn-secondary btn-xs",
      text: "重试连接",
    });
    retryBtn.addEventListener("click", () => refreshEngine());
    wrap.replaceChildren(retryBtn);
  }

  function makeRacePreviewToken(sessionId, report) {
    const w = report && report.winner;
    if (!sessionId || !w) return null;
    return {
      sessionId,
      winnerId: w.candidate_id || "",
      worktreePath: w.worktree_path || "",
      diff: (report.winner_unified_diff && report.winner_unified_diff.trim()) || w.diff_preview || "",
    };
  }

  function racePreviewTokenMatches(token, sessionId, report) {
    const cur = makeRacePreviewToken(sessionId, report);
    return Boolean(
      token &&
      cur &&
      token.sessionId === cur.sessionId &&
      token.winnerId === cur.winnerId &&
      token.worktreePath === cur.worktreePath &&
      token.diff === cur.diff
    );
  }

  async function refreshEngine() {
    const seq = ++engineReqSeq;
    const standaloneLabel = "独立单机模式（可选接入 Axon 算力池）";
    const banner = $("engine-standalone-banner");
    const bannerTitle = $("engine-standalone-title");
    const bannerDesc = banner ? banner.querySelector(".standalone-banner-desc") : null;
    const metricsEl = $("engine-metrics");
    const menuHint = $("menu-engine-hint");
    const dot = $("engine-dot");
    const label = $("engine-label");
    const jobsContainer = $("engine-jobs-list");

    const applyStandalone = (reason) => {
      state.engineAvailable = false;
      ++slotsReqSeq;
      ++swarmReqSeq;
      if (dot) dot.className = "status-dot is-standalone";
      if (label) label.textContent = standaloneLabel;
      if (menuHint) menuHint.textContent = "单机";
      if (banner) banner.classList.remove("is-hidden");
      if (bannerTitle) bannerTitle.textContent = "当前未连接本地算力池";
      if (bannerDesc) {
        bannerDesc.textContent = "单机对话与本地工具桥接正常可用；启动本地 Axon 算力池（:4771）后点击刷新接入并发算力。";
      }
      if (metricsEl) metricsEl.classList.add("is-hidden");
      if ($("eng-mode-pid")) $("eng-mode-pid").textContent = "未连接";
      if ($("eng-writer")) $("eng-writer").textContent = "暂无";
      if ($("eng-ro-idle")) $("eng-ro-idle").textContent = "暂无";
      if ($("eng-wr-idle")) $("eng-wr-idle").textContent = "暂无";
      if ($("eng-running")) $("eng-running").textContent = "暂无";
      if ($("eng-queued")) $("eng-queued").textContent = "暂无";
      setDispatchSubmitAvailability(false, "未连接算力池（:4771 离线），启动后可派发异步任务");
      setComputeSrcPill("compute-src-local", "ok", "本机会话：单机可用", "本地对话与工具桥接独立运行，不依赖算力池");
      setComputeSrcPill("compute-src-pool", "", "算力池：未连接", reason || "未检测到 :4771 本地算力池");
      renderComputeOfflineActions(true);
      if (jobsContainer) {
        jobsContainer.replaceChildren(
          el("div", { className: "empty-hint", text: "算力池未连接（启动 :4771 后刷新同步）。" })
        );
      }
      renderEngineMissions([], false);
      renderSwarmProjection(null);
      renderHealthySlots({
        online: false,
        standalone_mode: true,
        mode: "standalone_mode",
        reason: reason || "单机模式（:4771 离线）",
        local_coprocessor_enabled: false,
      });
      syncBrandMotionSafe();
      if (typeof UI.refreshPoolV022Panel === "function") UI.refreshPoolV022Panel();
    };

    try {
      const ov = await API.getEngineOverview();
      if (seq !== engineReqSeq) return;
      if (!ov || !ov.available || !ov.status) {
        applyStandalone("未检测到 :4771 本地算力池");
        refreshHealthySlots();
        refreshLatestRace();
        return;
      }

      const status = ov.status;
      const poolOk = Boolean(status.ok);
      state.engineAvailable = true;
      ++swarmReqSeq;
      if (banner) banner.classList.add("is-hidden");
      if (metricsEl) metricsEl.classList.remove("is-hidden");
      setDispatchSubmitAvailability(
        poolOk,
        poolOk ? "" : "算力池状态异常，暂不可派发异步任务"
      );
      if (dot) dot.className = `status-dot ${poolOk ? "is-ok" : "is-standalone"}`;
      if (label) {
        label.textContent = ov.label
          ? String(ov.label)
          : `算力引擎 · ${fmtNum(status.freeReadonlyIdle, "暂无")} 空闲`;
      }
      if (menuHint) menuHint.textContent = poolOk ? "算力池在线" : "算力池异常";
      setComputeSrcPill("compute-src-local", "ok", "本机会话：可用", "本地对话与工具桥接正常运行");
      setComputeSrcPill(
        "compute-src-pool",
        poolOk ? "ok" : "warn",
        poolOk ? "算力池：在线" : "算力池：已连接但异常",
        `来源：/desktop/engine-overview · mode=${fmtText(status.mode, "daemon")}`
      );
      renderComputeOfflineActions(false);
      if ($("eng-mode-pid")) {
        $("eng-mode-pid").textContent = poolOk ? "在线" : "异常";
        const pidText = typeof status.pid === "number" && Number.isFinite(status.pid) ? String(status.pid) : "未知";
        $("eng-mode-pid").title = `${fmtText(status.mode, "daemon")} · pid=${pidText}`;
      }
      if ($("eng-writer")) {
        $("eng-writer").textContent =
          typeof status.writerEnabled === "boolean"
            ? status.writerEnabled
              ? "已开启"
              : "已关闭"
            : "暂无";
      }
      if ($("eng-ro-idle")) $("eng-ro-idle").textContent = fmtNum(status.freeReadonlyIdle);
      if ($("eng-wr-idle")) $("eng-wr-idle").textContent = fmtNum(status.freeWriterIdle);
      if ($("eng-running")) $("eng-running").textContent = fmtNum(status.runningJobs);
      if ($("eng-queued")) $("eng-queued").textContent = fmtNum(status.queuedJobs);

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
            const id = fmtText(j && (j.jobId || j.job_id || j.id), "未知任务");
            const st = fmtText(j && (j.status || j.state), "unknown");
            const stLabel =
              st === "completed"
                ? "已完成"
                : st === "failed"
                  ? "失败"
                  : st === "running"
                    ? "运行中"
                    : st === "queued"
                      ? "排队中"
                      : "待处理";
            const badgeClass =
              st === "completed"
                ? "badge-emerald"
                : st === "failed"
                  ? "badge-rose"
                  : st === "running"
                    ? "badge-cyan"
                    : "badge-subtle";
            const titleText = fmtText(j && (j.taskKind || j.task_kind || j.role), "异步任务");
            jobsContainer.appendChild(
              el("div", { className: "job-item", title: id }, [
                el("span", { className: "truncate", text: titleText }),
                el("span", { className: `badge ${badgeClass}`, text: stLabel }),
              ])
            );
          }
        }
      }

      renderEngineMissions(Array.isArray(ov.missions) ? ov.missions : [], true);
      const runningJobs =
        typeof status.runningJobs === "number" && Number.isFinite(status.runningJobs)
          ? status.runningJobs
          : null;
      const hasSwarmObj = Boolean(ov.swarm && typeof ov.swarm === "object");
      if (!hasSwarmObj || (runningJobs === 0 && !ov.swarm)) {
        renderSwarmProjection(null);
      } else {
        renderSwarmProjection(ov.swarm);
      }
      syncBrandMotionSafe();
      refreshHealthySlots();
      refreshLatestRace();
      if (typeof UI.refreshPoolV022Panel === "function") UI.refreshPoolV022Panel();
    } catch (err) {
      if (seq !== engineReqSeq) return;
      applyStandalone(`算力池状态获取失败：${errMsg(err)}`);
      refreshHealthySlots();
      refreshLatestRace();
    }
  }

  async function refreshHealthySlots() {
    const seq = ++slotsReqSeq;
    try {
      const data = await API.getHealthySlots("writer", "");
      if (seq !== slotsReqSeq) return;
      renderHealthySlots(data);
    } catch (err) {
      if (seq !== slotsReqSeq) return;
      renderHealthySlots({
        online: false,
        standalone_mode: true,
        mode: "standalone_mode",
        reason: `健康检测不可用（${errMsg(err)}）`,
        local_coprocessor_enabled: false,
      });
    }
  }

  function renderHealthySlots(data) {
    state.healthySlots = data || null;
    const bar = $("healthy-slots-bar");
    const strip = bar ? bar.querySelector(".healthy-slots-strip") : null;
    const modeBadge = $("healthy-slots-mode-badge");
    const onlineEl = $("healthy-slots-online");
    const degradedEl = $("healthy-slots-degraded");
    const cpEl = $("healthy-slots-coprocessor");
    const list = $("healthy-slots-detail-list");

    const isOnline = Boolean(data && data.online && !data.standalone_mode);
    if (!isOnline) {
      const poolUp = state.engineAvailable === true;
      setComputeSrcPill(
        "compute-src-health",
        poolUp ? "err" : "",
        poolUp ? "健康检测：不可用" : "健康检测：未连接",
        fmtText(data && data.reason, "来源：/v1/engine/healthy-slots（离线）")
      );
      if (strip) strip.classList.add("is-hidden");
      if (modeBadge) {
        modeBadge.className = poolUp ? "badge badge-rose" : "badge badge-subtle";
        modeBadge.textContent = poolUp ? "不可用" : "未连接";
      }
      if (onlineEl) onlineEl.textContent = "暂无";
      if (degradedEl) degradedEl.textContent = "暂无";
      if (cpEl) cpEl.textContent = poolUp ? "未知" : "未连接";
      if (list) {
        list.replaceChildren(
          el("div", {
            className: "empty-hint",
            text: poolUp ? "健康检测接口暂不可用，请稍后重试。" : "未连接算力池，暂无槽位健康数据。",
          })
        );
      }
      return;
    }

    if (strip) strip.classList.remove("is-hidden");
    const w = data.writer || {};
    const r = data.readonly || {};
    const healthyW = Array.isArray(w.healthy_slots) ? w.healthy_slots : [];
    const healthyR = Array.isArray(r.healthy_slots) ? r.healthy_slots : [];
    const healthyCount = healthyW.length + healthyR.length;
    const exclW = Array.isArray(w.exclusions) ? w.exclusions : [];
    const exclR = Array.isArray(r.exclusions) ? r.exclusions : [];
    const degradedTotal = exclW.length + exclR.length;
    const cp = data.local_coprocessor || null;
    const isDegraded = Boolean(w.all_degraded_fallback);
    const splitWarn = state.engineAvailable === false ? " · 与算力池总览状态不一致，请刷新" : "";

    setComputeSrcPill(
      "compute-src-health",
      isDegraded ? "warn" : "ok",
      isDegraded ? `健康检测：降级 (${healthyCount})` : `健康检测：在线 (${healthyCount})`,
      `来源：/v1/engine/healthy-slots${splitWarn}`
    );

    if (modeBadge) {
      modeBadge.className = isDegraded ? "badge badge-amber" : "badge badge-emerald";
      modeBadge.textContent = isDegraded ? "降级" : "在线";
    }
    if (onlineEl) onlineEl.textContent = String(healthyCount);
    if (degradedEl) degradedEl.textContent = String(degradedTotal);
    if (cpEl) {
      cpEl.textContent = cp
        ? `${fmtText(cp.slot_id, "未知协处理器")}${cp.is_lan_or_local ? " (局域网)" : ""}`
        : data.local_coprocessor_enabled
          ? "未就绪"
          : "已关闭";
    }
    if (!list) return;
    list.replaceChildren();
    if (isDegraded && w.diagnostic) {
      list.appendChild(el("div", { className: "ext-diag", text: String(w.diagnostic) }));
    }
    const allHealthy = [
      ...healthyW.map((s) => ({ ...(s || {}), role: "写" })),
      ...healthyR.map((s) => ({ ...(s || {}), role: "读" })),
    ];
    for (const s of allHealthy.slice(0, 6)) {
      const slotId = fmtText(s && s.slot_id, "未知槽位");
      const p95 =
        s && s.profile && typeof s.profile.p95_ms === "number" && Number.isFinite(s.profile.p95_ms)
          ? `${s.profile.p95_ms}ms`
          : "";
      list.appendChild(
        el("span", { className: "slot-chip", title: fmtText(s && s.reason, slotId) }, [
          el("span", { className: "slot-chip-dot is-ok", "aria-hidden": "true" }),
          el("span", { text: slotId }),
          p95 ? el("span", { className: "slot-chip-meta", text: p95 }) : null,
        ])
      );
    }
    for (const ex of [...exclW, ...exclR].slice(0, 6)) {
      const slotId = fmtText(ex && ex.slot_id, "未知槽位");
      list.appendChild(
        el("span", { className: "slot-chip", title: fmtText(ex && ex.reason, "已排除") }, [
          el("span", { className: "slot-chip-dot is-warn", "aria-hidden": "true" }),
          el("span", { text: slotId }),
          el("span", { className: "slot-chip-meta", text: "离线" }),
        ])
      );
    }
    if (!allHealthy.length && !degradedTotal) {
      list.appendChild(el("div", { className: "empty-hint", text: "暂未上报槽位健康画像。" }));
    }
  }

  async function refreshLatestRace() {
    const sessionId = state.activeSessionId;
    if (!sessionId) {
      renderRaceReport(null);
      return;
    }
    const seq = ++raceReqSeq;
    try {
      const report = await API.getLatestRace(sessionId);
      if (seq !== raceReqSeq || state.activeSessionId !== sessionId) return;
      renderRaceReport(report);
    } catch {
      if (seq !== raceReqSeq || state.activeSessionId !== sessionId) return;
      renderRaceReport(null);
    }
  }

  function renderRaceReport(report) {
    const sessionId = state.activeSessionId || "";
    const preservePreview = racePreviewTokenMatches(state.raceApplyPreviewToken, sessionId, report);
    state.latestRaceReport = report || null;
    if (!preservePreview) {
      state.raceApplyPreviewToken = null;
    }
    const card = $("race-review-card");
    const details = $("race-review-details");
    const badge = $("race-status-badge");
    const grid = $("race-candidates-grid");
    const diffBox = $("race-winner-diff-box");
    const actions = $("race-apply-actions");
    const confirmBtn = $("btn-race-confirm-apply");
    const resultBox = $("race-apply-result-box");

    if (confirmBtn) confirmBtn.disabled = !preservePreview;
    if (resultBox && !preservePreview) {
      resultBox.classList.add("is-hidden");
      resultBox.textContent = "";
    }

    if (!report) {
      if (card) card.classList.add("is-compact-empty");
      if (details) details.open = false;
      if (badge) {
        badge.className = "badge badge-subtle";
        badge.textContent = state.engineAvailable === false ? "未连接" : "空闲";
      }
      if (grid) {
        grid.replaceChildren(
          el("div", {
            className: "empty-hint",
            text:
              state.engineAvailable === false
                ? "未连接算力池（:4771），暂无竞速对比记录。"
                : "当前会话暂无竞速对比记录。",
          })
        );
      }
      if (diffBox) diffBox.textContent = "暂无获胜差异。";
      if (actions) actions.classList.add("is-hidden");
      return;
    }

    const winner = report.winner || null;
    const eliminated = Array.isArray(report.eliminated) ? report.eliminated : [];
    const hasRaceContent = Boolean(winner || eliminated.length > 0);
    if (card) card.classList.toggle("is-compact-empty", !hasRaceContent);
    if (details) details.open = hasRaceContent;
    if (badge) {
      badge.className = winner ? "badge badge-emerald" : "badge badge-rose";
      badge.textContent = winner
        ? `获胜: ${fmtText(winner.candidate_id, "未知候选")}`
        : "无获胜候选";
    }

    if (grid) {
      grid.replaceChildren();
      const cards = [];
      if (winner) cards.push({ item: winner, isWinner: true });
      for (const e of eliminated) cards.push({ item: e, isWinner: false });
      for (const entry of cards) {
        const c = entry.item || {};
        const cls = entry.isWinner
          ? "race-candidate-card is-winner"
          : "race-candidate-card is-eliminated";
        const tagCls = entry.isWinner ? "badge-emerald" : "badge-rose";
        const tagText = entry.isWinner ? "获胜" : "淘汰";
        const exitLabel =
          typeof c.exit_code === "number" && Number.isFinite(c.exit_code) ? String(c.exit_code) : "暂无";
        const body = [
          el("div", { className: "card-head-inline" }, [
            el("span", { className: "mono", text: fmtText(c.candidate_id, "未知候选") }),
            el("span", { className: `badge ${tagCls}`, text: tagText }),
          ]),
          el("div", {
            className: "mono race-candidate-meta",
            text: `+${fmtNum(c.added_lines)} -${fmtNum(c.removed_lines)} (${fmtNum(c.total_changed_lines)} 行) · exit=${exitLabel} · ${fmtNum(c.total_duration_ms)}ms`,
          }),
        ];
        if (c.slot_id) {
          body.push(
            el("div", {
              className: "mono race-candidate-meta",
              text: `节点: ${fmtText(c.slot_id, "未知槽位")}`,
            })
          );
        }
        if (!entry.isWinner && c.elimination_reason) {
          body.push(
            el("div", { className: "ext-diag", text: `淘汰原因: ${String(c.elimination_reason)}` })
          );
        }
        grid.appendChild(el("article", { className: cls }, body));
      }
      if (!cards.length) {
        grid.appendChild(el("div", { className: "empty-hint", text: "当前会话暂无竞速对比记录。" }));
      }
    }

    if (diffBox) {
      const unified =
        typeof report.winner_unified_diff === "string" ? report.winner_unified_diff.trim() : "";
      diffBox.textContent =
        unified || (winner && winner.diff_preview ? String(winner.diff_preview) : "暂无获胜差异。");
    }
    if (actions) {
      actions.classList.toggle("is-hidden", !winner);
    }
  }

  function winnerOwnedFiles(winner) {
    if (!winner) return [];
    const changed = Array.isArray(winner.changed_files) ? winner.changed_files : [];
    const untracked = Array.isArray(winner.untracked_files) ? winner.untracked_files : [];
    return Array.from(new Set([...changed, ...untracked]));
  }

  async function previewRaceWinnerApply() {
    const sessionId = state.activeSessionId;
    const report = state.latestRaceReport;
    const winner = report && report.winner;
    if (!sessionId || !winner) return;
    const token = makeRacePreviewToken(sessionId, report);
    const files = winnerOwnedFiles(winner);
    const resultBox = $("race-apply-result-box");
    const confirmBtn = $("btn-race-confirm-apply");
    try {
      const res = await API.applyWorktree({
        worktree_path: winner.worktree_path,
        owned_files: files,
        confirmed: false,
      });
      if (
        state.activeSessionId !== sessionId ||
        !racePreviewTokenMatches(token, state.activeSessionId, state.latestRaceReport)
      ) {
        return;
      }
      state.raceApplyPreviewToken = token;
      if (confirmBtn) confirmBtn.disabled = false;
      if (resultBox) {
        resultBox.classList.remove("is-hidden");
        const stText = fmtText(res && res.status, "未知状态");
        const msgText = fmtText(res && res.message, "暂无说明");
        const diffText = res && typeof res.diff_preview === "string" ? res.diff_preview : "";
        resultBox.textContent = `[${stText}] ${msgText}${diffText ? `\n${diffText}` : ""}`;
      }
      showToast("已生成合入预览，请核对后点击确认合入");
    } catch (err) {
      showToast(`预览合入失败: ${errMsg(err)}`, true);
    }
  }

  async function confirmRaceWinnerApply() {
    const sessionId = state.activeSessionId;
    const report = state.latestRaceReport;
    const winner = report && report.winner;
    if (
      !sessionId ||
      !winner ||
      !racePreviewTokenMatches(state.raceApplyPreviewToken, sessionId, report)
    ) {
      return;
    }
    const activeToken = state.raceApplyPreviewToken;
    const files = winnerOwnedFiles(winner);
    const resultBox = $("race-apply-result-box");
    const confirmBtn = $("btn-race-confirm-apply");
    if (confirmBtn) confirmBtn.disabled = true;
    try {
      const res = await API.applyWorktree({
        worktree_path: winner.worktree_path,
        owned_files: files,
        confirmed: true,
      });
      if (state.raceApplyPreviewToken === activeToken) {
        state.raceApplyPreviewToken = null;
      }
      if (state.activeSessionId === sessionId && resultBox) {
        resultBox.classList.remove("is-hidden");
        resultBox.textContent = `[${fmtText(res && res.status, "未知状态")}] ${fmtText(res && res.message, "暂无说明")}`;
      }
      showToast(`已显式合入获胜候选 ${fmtText(winner.candidate_id, "未知候选")}`);
    } catch (err) {
      if (
        confirmBtn &&
        state.activeSessionId === sessionId &&
        racePreviewTokenMatches(state.raceApplyPreviewToken, sessionId, state.latestRaceReport)
      ) {
        confirmBtn.disabled = false;
      }
      showToast(`确认合入失败: ${errMsg(err)}`, true);
    }
  }

  async function refreshAnnotations() {
    const sessionId = state.activeSessionId;
    if (!sessionId) return;
    const seq = ++annReqSeq;
    try {
      const list = await API.listAnnotations(sessionId);
      if (seq !== annReqSeq || state.activeSessionId !== sessionId) return;
      renderAnnotations(Array.isArray(list) ? list : [], sessionId);
    } catch {
      // ignore transient error
    }
  }

  function renderAnnotations(items, ownerSessionId) {
    const sessionId = ownerSessionId || state.activeSessionId;
    const arr = Array.isArray(items) ? items : [];
    state.annotations = arr;
    state.annotationsSessionId = sessionId || "";
    const isEmpty = !sessionId || arr.length === 0;
    const feedAnnBtn = $("btn-feed-annotations");
    if (feedAnnBtn) {
      feedAnnBtn.disabled = isEmpty;
      feedAnnBtn.title = isEmpty ? "当前无暂存批注" : "";
    }
    const clearAnnBtn = $("btn-clear-annotations");
    if (clearAnnBtn) {
      clearAnnBtn.disabled = isEmpty;
      clearAnnBtn.title = isEmpty ? "当前无暂存批注" : "";
    }
    if (typeof UI.syncReviewAnnotationsUi === "function") {
      UI.syncReviewAnnotationsUi(arr);
    }
    const box = $("annotations-list");
    if (!box) return;
    box.replaceChildren();
    if (!arr.length) {
      box.appendChild(el("div", { className: "empty-hint", text: "暂无暂存批注。" }));
      return;
    }
    for (const ann of arr) {
      const annId = ann && (ann.id || ann.annotation_id);
      const startLine = fmtNum(ann && ann.start_line, "?");
      const range =
        ann && ann.end_line && ann.end_line !== ann.start_line
          ? `${startLine}-${fmtNum(ann.end_line, "?")}`
          : startLine;
      const delBtn = el("button", {
        type: "button",
        className: "btn btn-ghost btn-xs",
        text: "删除",
      });
      delBtn.addEventListener("click", async () => {
        if (!sessionId) return;
        delBtn.disabled = true;
        try {
          await API.deleteAnnotation(sessionId, annId);
          if (state.activeSessionId === sessionId) {
            await (typeof UI.refreshAnnotations === "function"
              ? UI.refreshAnnotations()
              : refreshAnnotations());
          }
        } catch (err) {
          showToast(errMsg(err), true);
          if (delBtn.isConnected) delBtn.disabled = false;
        }
      });
      box.appendChild(
        el("div", { className: "annotation-item" }, [
          el("div", { className: "card-head-inline" }, [
            el("span", { className: "mono", text: `${fmtText(ann && ann.file_path, "未知文件")}:${range}` }),
            delBtn,
          ]),
          el("div", { text: fmtText(ann && ann.comment, "") }),
        ])
      );
    }
  }

  async function refreshSwarmProjection() {
    const seq = ++swarmReqSeq;
    try {
      const proj = await API.getSwarmProjection();
      if (seq !== swarmReqSeq) return;
      if (!proj || typeof proj !== "object") {
        renderSwarmProjection(null);
        return;
      }
      renderSwarmProjection(proj);
    } catch {
      if (seq !== swarmReqSeq) return;
      renderSwarmProjection(null);
    }
  }

  let swarmToggleBound = false;

  function bindSwarmCollapseToggle() {
    if (swarmToggleBound) return;
    const btn = $("btn-swarm-collapse-toggle");
    const card = $("swarm-projection-card");
    const hint = $("swarm-collapse-hint");
    if (!btn || !card) return;
    swarmToggleBound = true;
    btn.addEventListener("click", () => {
      const nextCollapsed = !card.classList.contains("is-collapsed");
      card.classList.toggle("is-collapsed", nextCollapsed);
      btn.setAttribute("aria-expanded", String(!nextCollapsed));
      if (hint) hint.textContent = nextCollapsed ? "展开" : "收起";
    });
  }

  function renderSwarmSwimlanes(workers) {
    const wrap = $("swarm-swimlane-wrap");
    if (!wrap) return;
    wrap.replaceChildren();
    if (!workers.length) {
      wrap.classList.add("is-hidden");
      return;
    }
    wrap.classList.remove("is-hidden");
    const lanes = [
      { key: "plan", label: "规划", match: (r) => /plan|orch|coord|arch/i.test(r) },
      { key: "exec", label: "执行", match: (r) => !/plan|orch|coord|arch|review|audit|verify/i.test(r) },
      { key: "review", label: "评审", match: (r) => /review|audit|verify/i.test(r) },
    ];
    const buckets = [0, 1, 2].map((idx) =>
      workers.filter((w) => lanes[idx].match(String(w.role || "worker")))
    );
    const labelCol = el("div", { className: "swarm-lane-labels" });
    buckets.forEach((items, idx) => {
      const hasWarn = items.some((w) => w.state === "needs_human");
      const hasRun = items.some((w) => w.state === "running");
      const allDone = items.length > 0 && items.every((w) => w.state === "completed");
      const dotCls = hasWarn ? "is-warn" : hasRun ? "is-active" : allDone ? "is-done" : "";
      labelCol.appendChild(
        el("div", { className: "swarm-lane-label" }, [
          el("span", { className: `swarm-lane-dot ${dotCls}`, "aria-hidden": "true" }),
          el("span", { text: lanes[idx].label }),
        ])
      );
    });

    const trackArea = el("div", { className: "swarm-track-area" });
    trackArea.appendChild(
      el("div", { className: "swarm-ruler", "aria-hidden": "true" }, [
        el("span", { style: "left:0%", text: "01" }),
        el("span", { style: "left:33%", text: "02" }),
        el("span", { style: "left:66%", text: "03" }),
      ])
    );

    const SVG_NS = "http://www.w3.org/2000/svg";
    const svg = document.createElementNS(SVG_NS, "svg");
    svg.setAttribute("class", "swarm-handoff-svg");
    svg.setAttribute("viewBox", "0 0 1000 108");
    svg.setAttribute("preserveAspectRatio", "none");
    svg.setAttribute("aria-hidden", "true");
    if (buckets[0].length && buckets[1].length) {
      const p = document.createElementNS(SVG_NS, "path");
      p.setAttribute("class", "swarm-handoff-path");
      p.setAttribute("d", "M 290 18 C 315 18, 295 54, 320 54");
      svg.appendChild(p);
    }
    if (buckets[1].length && buckets[2].length) {
      const p = document.createElementNS(SVG_NS, "path");
      p.setAttribute("class", "swarm-handoff-path");
      p.setAttribute("d", "M 640 54 C 665 54, 645 90, 670 90");
      svg.appendChild(p);
    }
    trackArea.appendChild(svg);

    const slotSpecs = [
      { left: 2, width: 27, top: 26 },
      { left: 32, width: 32, top: 62 },
      { left: 67, width: 26, top: 98 },
    ];
    buckets.forEach((items, laneIdx) => {
      if (!items.length) return;
      const spec = slotSpecs[laneIdx];
      const lead = items[0];
      const isWarn = items.some((w) => w.state === "needs_human");
      const isRun = items.some((w) => w.state === "running");
      const isDone = items.every((w) => w.state === "completed");
      const cls = isWarn ? "is-warn" : isRun ? "is-active" : isDone ? "is-done" : "";
      const txt = items.length > 1 ? `${lead.role || lanes[laneIdx].label} ×${items.length}` : (lead.role || lanes[laneIdx].label);
      const bar = el("div", {
        className: `swarm-bar ${cls}`,
        style: `left:${spec.left}%;width:${spec.width}%;top:${spec.top}px`,
        title: items.map((w) => w.job_id || w.role).join(", "),
        text: txt,
      });
      trackArea.appendChild(bar);
    });

    wrap.appendChild(labelCol);
    wrap.appendChild(trackArea);
  }

  function renderSwarmProjection(projection) {
    bindSwarmCollapseToggle();
    const list = $("swarm-workers-list");
    const card = $("swarm-projection-card");
    const hasProjection = Boolean(projection && typeof projection === "object");
    const poolOnline = state.engineAvailable !== false;
    const valid = hasProjection && poolOnline;
    const workers =
      valid && Array.isArray(projection.workers) ? projection.workers : [];

    state.swarmWorkers = valid ? workers : [];
    state.swarmProjectionValid = valid;

    const nhEl = $("swarm-needs-human-count");
    const stEl = $("swarm-stopped-count");
    const fillEl = $("swarm-prog-fill");
    const pctEl = $("swarm-prog-pct");

    if (!valid) {
      if (nhEl) nhEl.textContent = poolOnline ? "无快照" : "未连接";
      if (stEl) stEl.textContent = "";
      if ($("swarm-kv-active")) $("swarm-kv-active").textContent = "暂无";
      if ($("swarm-kv-pending")) $("swarm-kv-pending").textContent = "暂无";
      if ($("swarm-kv-done")) $("swarm-kv-done").textContent = "暂无";
      if ($("swarm-kv-stopped")) $("swarm-kv-stopped").textContent = "暂无";
      if (fillEl) fillEl.style.width = "0%";
      if (pctEl) pctEl.textContent = "";
      if (card) {
        card.classList.remove("is-complete");
        card.classList.add("is-compact-empty");
        card.dataset.swarmState = poolOnline ? "missing" : "offline";
      }
      renderSwarmSwimlanes([]);
      if (typeof UI.syncCompanionLiveCapsule === "function") {
        UI.syncCompanionLiveCapsule(null);
      }
      if (typeof UI.updateChatTaskSummaryBar === "function") {
        UI.updateChatTaskSummaryBar(null);
      }
      if (list) {
        list.replaceChildren(
          el("div", {
            className: "empty-hint",
            text: poolOnline
              ? "全池在线，但暂无实时协作快照（等待全池上报）。"
              : "未连接算力池（:4771），单机对话可用；启动 :4771 后刷新。",
          })
        );
      }
      return;
    }

    const needsHumanCount =
      typeof projection.needs_human_count === "number" && Number.isFinite(projection.needs_human_count)
        ? projection.needs_human_count
        : workers.filter((w) => w && w.state === "needs_human").length;
    const stoppedCount =
      typeof projection.stopped_count === "number" && Number.isFinite(projection.stopped_count)
        ? projection.stopped_count
        : workers.filter((w) => w && w.state === "stopped").length;
    const runningCount = workers.filter((w) => w && w.state === "running").length;
    const completedCount = workers.filter((w) => w && w.state === "completed").length;
    const pct = workers.length ? Math.round((completedCount / workers.length) * 100) : 0;

    if (workers.length === 0) {
      if (nhEl) nhEl.textContent = "";
      if (stEl) stEl.textContent = "";
      if ($("swarm-kv-active")) $("swarm-kv-active").textContent = "0";
      if ($("swarm-kv-pending")) $("swarm-kv-pending").textContent = "0";
      if ($("swarm-kv-done")) $("swarm-kv-done").textContent = "0";
      if ($("swarm-kv-stopped")) $("swarm-kv-stopped").textContent = "0";
      if (fillEl) fillEl.style.width = "0%";
      if (pctEl) pctEl.textContent = "";
      if (card) {
        card.classList.remove("is-complete");
        card.classList.add("is-compact-empty");
        card.dataset.swarmState = "empty";
      }
      renderSwarmSwimlanes([]);
      if (typeof UI.syncCompanionLiveCapsule === "function") {
        UI.syncCompanionLiveCapsule({
          workers: [],
          needsHumanCount: 0,
          runningCount: 0,
          completedCount: 0,
          valid: true,
          poolWide: true,
        });
      }
      if (list) {
        list.replaceChildren(
          el("div", { className: "empty-hint", text: "全池在线，当前无协作任务（0 个运行中）。" })
        );
      }
      return;
    }

    if (nhEl) nhEl.textContent = `待处理: ${needsHumanCount}`;
    if (stEl) stEl.textContent = `已停止: ${stoppedCount}`;
    if ($("swarm-kv-active")) $("swarm-kv-active").textContent = String(runningCount);
    if ($("swarm-kv-pending")) $("swarm-kv-pending").textContent = String(needsHumanCount);
    if ($("swarm-kv-done")) $("swarm-kv-done").textContent = String(completedCount);
    if ($("swarm-kv-stopped")) $("swarm-kv-stopped").textContent = String(stoppedCount);
    if (fillEl) fillEl.style.width = `${pct}%`;
    if (pctEl) pctEl.textContent = `${pct}%`;
    if (card) {
      card.classList.toggle("is-complete", workers.length > 0 && completedCount === workers.length);
      card.classList.remove("is-compact-empty");
      card.dataset.swarmState = "active";
    }

    renderSwarmSwimlanes(workers);
    if (typeof UI.syncCompanionLiveCapsule === "function") {
      UI.syncCompanionLiveCapsule({
        workers,
        needsHumanCount,
        runningCount,
        completedCount,
        valid: true,
        poolWide: true,
      });
    }

    if (!list) return;
    list.replaceChildren();
    if (!workers.length) {
      list.appendChild(el("div", { className: "empty-hint", text: "全池当前无并发协作任务。" }));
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
      const badgeLabel = isNeedsHuman
        ? "待处理"
        : isStopped
          ? "已停止"
          : w.state === "running"
            ? "运行中"
            : w.state === "completed"
              ? "已完成"
              : w.state === "failed"
                ? "失败"
                : String(w.state || "未知");
      const children = [
        el("div", { className: "card-head-inline" }, [
          el("span", { className: "truncate", style: "font-weight:600", title: w.job_id || "", text: String(w.role || "协作任务") }),
          el("span", { className: `badge ${badgeCls}`, title: String(w.state || ""), text: badgeLabel }),
        ]),
      ];
      if (w.slot_id) {
        children.push(el("div", { className: "mono", style: "font-size:11px;color:var(--ink-dim)", text: `节点：${fmtText(w.slot_id, "未知槽位")}` }));
      }
      if (w.diff_summary) {
        children.push(el("div", { style: "font-size:11.5px;color:var(--ink-muted)", text: w.diff_summary }));
      }
      if (w.block_reason) {
        children.push(el("div", { className: "ext-diag", text: `原因：${w.block_reason}` }));
      }
      list.appendChild(
        el("article", { className: `swarm-worker-card${stateCls ? ` ${stateCls}` : ""}` }, children)
      );
    }
  }


  function renderEngineMissions(missions, engineOnline) {
    const list = $("engine-missions-list");
    if (!list) return;
    list.replaceChildren();
    const items = Array.isArray(missions) ? missions : [];
    if (!engineOnline && !items.length) {
      list.appendChild(el("div", { className: "empty-hint", text: "算力池未连接。" }));
      return;
    }
    if (!items.length) {
      list.appendChild(el("div", { className: "empty-hint", text: "当前无活跃协作编排。" }));
      return;
    }
    for (const m of items.slice(0, 8)) {
      const id = fmtText(m && (m.mission_id || m.missionId), "未知编排");
      const st = fmtText(m && m.state, "unknown");
      const phase = m && m.phase ? String(m.phase) : "";
      const jobCount = Array.isArray(m && (m.job_ids || m.jobIds)) ? (m.job_ids || m.jobIds).length : 0;
      const reason = (m && (m.needs_action_reason || m.needsActionReason)) || "";
      const needsAction = st === "needs_action" || Boolean(reason);
      const badgeCls = needsAction
        ? "badge-amber"
        : st === "completed"
          ? "badge-emerald"
          : st === "failed" || st === "cancelled"
            ? "badge-rose"
            : st === "running"
              ? "badge-cyan"
              : "badge-subtle";
      const stLabel =
        st === "completed"
          ? "已完成"
          : st === "failed"
            ? "失败"
            : st === "cancelled"
              ? "已取消"
              : st === "running"
                ? "运行中"
                : st === "unknown"
                  ? "未知"
                  : st;
      const badgeText = needsAction ? "需要确认" : phase ? `${stLabel} · ${phase}` : stLabel;
      const children = [
        el("div", { className: "card-head-inline" }, [
          el("span", { className: "truncate", style: "font-weight:600", title: id, text: `协作任务 · ${jobCount} 项子任务` }),
          el("span", { className: `badge ${badgeCls}`, text: badgeText }),
        ]),
      ];
      if (reason) {
        children.push(el("div", { className: "ext-diag", text: `待处理：${String(reason)}` }));
      }
      list.appendChild(
        el(
          "article",
          { className: `swarm-worker-card${needsAction ? " swarm-state-needs-human" : ""}` },
          children
        )
      );
    }
  }

  Object.assign(UI, {
    refreshEngine,
    renderEngineMissions,
    refreshHealthySlots,
    renderHealthySlots,
    refreshLatestRace,
    renderRaceReport,
    previewRaceWinnerApply,
    confirmRaceWinnerApply,
    refreshAnnotations,
    renderAnnotations,
    refreshSwarmProjection,
    renderSwarmProjection,
    setDispatchSubmitAvailability,
  });
})();
