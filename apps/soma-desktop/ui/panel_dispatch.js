(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { API, PANEL_LABELS, state, el, $, shortHash, showToast, provenanceBadgeInfo, fmtPct } = UI;

  let raceReqSeq = 0;
  let annReqSeq = 0;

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
    const standaloneLabel = "独立单机模式（可选接入 Axon 算力池）";
    const banner = $("engine-standalone-banner");
    const menuHint = $("menu-engine-hint");
    const dot = $("engine-dot");
    const label = $("engine-label");
    const jobsContainer = $("engine-jobs-list");

    const applyStandalone = () => {
      state.engineAvailable = false;
      state.healthySlots = null;
      if (dot) dot.className = "status-dot is-standalone";
      if (label) label.textContent = standaloneLabel;
      if (menuHint) menuHint.textContent = "单机";
      if (banner) banner.classList.remove("is-hidden");
      if ($("eng-mode-pid")) $("eng-mode-pid").textContent = "单机";
      if ($("eng-writer")) $("eng-writer").textContent = "暂无";
      if ($("eng-ro-idle")) $("eng-ro-idle").textContent = "0";
      if ($("eng-wr-idle")) $("eng-wr-idle").textContent = "0";
      if ($("eng-running")) $("eng-running").textContent = "0";
      if ($("eng-queued")) $("eng-queued").textContent = "0";
      if (jobsContainer) {
        jobsContainer.replaceChildren(
          el("div", {
            className: "empty-hint",
            text: "连接后显示。",
          })
        );
      }
      renderEngineMissions([], false);
      renderSwarmProjection({
        workers: [],
        needs_human_count: 0,
        stopped_count: 0,
      });
      if (typeof UI.refreshPoolV022Panel === "function") UI.refreshPoolV022Panel();
    };

    try {
      const ov = await API.getEngineOverview();
      if (!ov || !ov.available || !ov.status) {
        applyStandalone();
        return;
      }

      const status = ov.status;
      state.engineAvailable = true;
      if (banner) banner.classList.add("is-hidden");
      if (dot) dot.className = `status-dot ${status.ok ? "is-ok" : "is-standalone"}`;
      if (label) {
        label.textContent = ov.label || `算力引擎 · ${status.freeReadonlyIdle ?? 0} 空闲`;
      }
      if (menuHint) menuHint.textContent = "算力池在线";
      if ($("eng-mode-pid")) {
        $("eng-mode-pid").textContent = status.ok ? "在线" : "单机";
        $("eng-mode-pid").title = `${status.mode || "daemon"} · pid=${status.pid || 0}`;
      }
      if ($("eng-writer")) {
        $("eng-writer").textContent = status.writerEnabled ? "已开启" : "已关闭";
      }
      if ($("eng-ro-idle")) $("eng-ro-idle").textContent = String(status.freeReadonlyIdle ?? 0);
      if ($("eng-wr-idle")) $("eng-wr-idle").textContent = String(status.freeWriterIdle ?? 0);
      if ($("eng-running")) $("eng-running").textContent = String(status.runningJobs ?? 0);
      if ($("eng-queued")) $("eng-queued").textContent = String(status.queuedJobs ?? 0);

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
            const id = j.jobId || j.job_id || j.id || "job";
            const st = j.status || j.state || "unknown";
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
            const titleText = j.taskKind || j.task_kind || j.role || "异步任务";
            jobsContainer.appendChild(
              el("div", { className: "job-item", title: id }, [
                el("span", { className: "truncate", text: String(titleText) }),
                el("span", { className: `badge ${badgeClass}`, text: stLabel }),
              ])
            );
          }
        }
      }

      renderEngineMissions(Array.isArray(ov.missions) ? ov.missions : [], true);
      if (ov.swarm) {
        renderSwarmProjection(ov.swarm);
      }
      refreshHealthySlots();
      refreshLatestRace();
      if (typeof UI.refreshPoolV022Panel === "function") UI.refreshPoolV022Panel();
    } catch {
      applyStandalone();
      refreshHealthySlots();
      refreshLatestRace();
    }
  }

  async function refreshHealthySlots() {
    try {
      const data = await API.getHealthySlots("writer", "");
      renderHealthySlots(data);
    } catch {
      renderHealthySlots({
        online: false,
        standalone_mode: true,
        mode: "standalone_mode",
        reason: "单机模式（:4771 离线）",
        local_coprocessor_enabled: false,
      });
    }
  }

  function renderHealthySlots(data) {
    state.healthySlots = data || null;
    const modeBadge = $("healthy-slots-mode-badge");
    const onlineEl = $("healthy-slots-online");
    const degradedEl = $("healthy-slots-degraded");
    const cpEl = $("healthy-slots-coprocessor");
    const list = $("healthy-slots-detail-list");

    const isOnline = Boolean(data && data.online && !data.standalone_mode);
    if (!isOnline) {
      if (modeBadge) {
        modeBadge.className = "badge badge-subtle";
        modeBadge.textContent = "单机";
      }
      if (onlineEl) onlineEl.textContent = "0";
      if (degradedEl) degradedEl.textContent = "0";
      if (cpEl) cpEl.textContent = "单机";
      if (list) {
        list.replaceChildren(
          el("div", {
            className: "empty-hint",
            text: "连接后显示槽位健康状态。",
          })
        );
      }
      return;
    }

    const w = data.writer || {};
    const r = data.readonly || {};
    const healthyCount =
      (Array.isArray(w.healthy_slots) ? w.healthy_slots.length : 0) +
      (Array.isArray(r.healthy_slots) ? r.healthy_slots.length : 0);
    const exclW = Array.isArray(w.exclusions) ? w.exclusions : [];
    const exclR = Array.isArray(r.exclusions) ? r.exclusions : [];
    const degradedTotal = exclW.length + exclR.length;
    const cp = data.local_coprocessor || null;

    if (modeBadge) {
      modeBadge.className = w.all_degraded_fallback ? "badge badge-amber" : "badge badge-emerald";
      modeBadge.textContent = w.all_degraded_fallback ? "降级" : "在线";
    }
    if (onlineEl) onlineEl.textContent = String(healthyCount);
    if (degradedEl) degradedEl.textContent = String(degradedTotal);
    if (cpEl) {
      cpEl.textContent = cp
        ? `${cp.slot_id}${cp.is_lan_or_local ? " (局域网)" : ""}`
        : data.local_coprocessor_enabled
          ? "未就绪"
          : "已关闭";
    }
    if (!list) return;
    list.replaceChildren();
    if (w.all_degraded_fallback && w.diagnostic) {
      list.appendChild(el("div", { className: "ext-diag", text: w.diagnostic }));
    }
    const allHealthy = [
      ...(Array.isArray(w.healthy_slots) ? w.healthy_slots.map((s) => ({ ...s, role: "写" })) : []),
      ...(Array.isArray(r.healthy_slots) ? r.healthy_slots.map((s) => ({ ...s, role: "读" })) : []),
    ];
    for (const s of allHealthy.slice(0, 6)) {
      const p95 = s.profile && typeof s.profile.p95_ms === "number" ? `${s.profile.p95_ms}ms` : "";
      list.appendChild(
        el("span", { className: "slot-chip", title: s.reason || s.slot_id }, [
          el("span", { className: "slot-chip-dot is-ok", "aria-hidden": "true" }),
          el("span", { text: String(s.slot_id) }),
          p95 ? el("span", { className: "slot-chip-meta", text: p95 }) : null,
        ])
      );
    }
    for (const ex of [...exclW, ...exclR].slice(0, 6)) {
      list.appendChild(
        el("span", { className: "slot-chip", title: ex.reason || "已排除" }, [
          el("span", { className: "slot-chip-dot is-warn", "aria-hidden": "true" }),
          el("span", { text: String(ex.slot_id) }),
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
    if (!sessionId) return;
    const seq = ++raceReqSeq;
    try {
      const report = await API.getLatestRace(sessionId);
      if (seq !== raceReqSeq || state.activeSessionId !== sessionId) return;
      renderRaceReport(report);
    } catch {
      // ignore transient error
    }
  }

  function renderRaceReport(report) {
    const sessionId = state.activeSessionId || "";
    const preservePreview = racePreviewTokenMatches(state.raceApplyPreviewToken, sessionId, report);
    state.latestRaceReport = report || null;
    if (!preservePreview) {
      state.raceApplyPreviewToken = null;
    }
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
      if (badge) {
        badge.className = "badge badge-subtle";
        badge.textContent = "idle";
      }
      if (grid) {
        grid.replaceChildren(
          el("div", { className: "empty-hint", text: "当前会话尚无 Best-of-N 竞速记录。" })
        );
      }
      if (diffBox) diffBox.textContent = "暂无获胜 Diff。";
      if (actions) actions.classList.add("is-hidden");
      return;
    }

    const winner = report.winner || null;
    const eliminated = Array.isArray(report.eliminated) ? report.eliminated : [];
    if (badge) {
      badge.className = winner ? "badge badge-emerald" : "badge badge-rose";
      badge.textContent = winner ? `winner: ${winner.candidate_id}` : "no winner";
    }

    if (grid) {
      grid.replaceChildren();
      const cards = [];
      if (winner) cards.push({ item: winner, isWinner: true });
      for (const e of eliminated) cards.push({ item: e, isWinner: false });
      for (const entry of cards) {
        const c = entry.item;
        const cls = entry.isWinner
          ? "race-candidate-card is-winner"
          : "race-candidate-card is-eliminated";
        const tagCls = entry.isWinner ? "badge-emerald" : "badge-rose";
        const tagText = entry.isWinner ? "获胜" : "淘汰";
        const exitLabel = c.exit_code === null || c.exit_code === undefined ? "none" : String(c.exit_code);
        const body = [
          el("div", { className: "card-head-inline" }, [
            el("span", { className: "mono", text: c.candidate_id || "cand" }),
            el("span", { className: `badge ${tagCls}`, text: tagText }),
          ]),
          el("div", {
            className: "mono race-candidate-meta",
            text: `+${c.added_lines ?? 0} -${c.removed_lines ?? 0} (${c.total_changed_lines ?? 0} 行) · exit=${exitLabel} · ${c.total_duration_ms ?? 0}ms`,
          }),
        ];
        if (c.slot_id) {
          body.push(el("div", { className: "mono race-candidate-meta", text: `slot: ${c.slot_id}` }));
        }
        if (!entry.isWinner && c.elimination_reason) {
          body.push(
            el("div", { className: "ext-diag", text: `淘汰原因: ${c.elimination_reason}` })
          );
        }
        grid.appendChild(el("article", { className: cls }, body));
      }
    }

    if (diffBox) {
      diffBox.textContent =
        (report.winner_unified_diff && report.winner_unified_diff.trim()) ||
        (winner && winner.diff_preview) ||
        "无可用 Unified Diff。";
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
        resultBox.textContent = `[${res.status}] ${res.message}\n${res.diff_preview || ""}`;
      }
      showToast("已生成合入预览，请核对后点击确认合入");
    } catch (err) {
      showToast(`预览合入失败: ${err.message}`, true);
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
        resultBox.textContent = `[${res.status}] ${res.message}`;
      }
      showToast(`已显式合入获胜候选 ${winner.candidate_id}`);
    } catch (err) {
      if (
        confirmBtn &&
        state.activeSessionId === sessionId &&
        racePreviewTokenMatches(state.raceApplyPreviewToken, sessionId, state.latestRaceReport)
      ) {
        confirmBtn.disabled = false;
      }
      showToast(`确认合入失败: ${err.message}`, true);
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
      const annId = ann.id || ann.annotation_id;
      const range =
        ann.end_line && ann.end_line !== ann.start_line
          ? `${ann.start_line}-${ann.end_line}`
          : String(ann.start_line);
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
          showToast(err.message, true);
          if (delBtn.isConnected) delBtn.disabled = false;
        }
      });
      box.appendChild(
        el("div", { className: "annotation-item" }, [
          el("div", { className: "card-head-inline" }, [
            el("span", { className: "mono", text: `${ann.file_path}:${range}` }),
            delBtn,
          ]),
          el("div", { text: ann.comment }),
        ])
      );
    }
  }

  async function refreshSwarmProjection() {
    try {
      const proj = await API.getSwarmProjection();
      renderSwarmProjection(proj);
    } catch {
      // ignore offline engine errors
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
    if (!list) return;
    const workers =
      projection && Array.isArray(projection.workers) ? projection.workers : [];
    const needsHumanCount =
      projection && typeof projection.needs_human_count === "number"
        ? projection.needs_human_count
        : workers.filter((w) => w.state === "needs_human").length;
    const stoppedCount =
      projection && typeof projection.stopped_count === "number"
        ? projection.stopped_count
        : workers.filter((w) => w.state === "stopped").length;
    const runningCount = workers.filter((w) => w.state === "running").length;
    const completedCount = workers.filter((w) => w.state === "completed").length;
    const pct = workers.length ? Math.round((completedCount / workers.length) * 100) : 0;

    const nhEl = $("swarm-needs-human-count");
    if (nhEl) nhEl.textContent = `待处理: ${needsHumanCount}`;
    const stEl = $("swarm-stopped-count");
    if (stEl) stEl.textContent = `已停止: ${stoppedCount}`;
    if ($("swarm-kv-active")) $("swarm-kv-active").textContent = String(runningCount);
    if ($("swarm-kv-pending")) $("swarm-kv-pending").textContent = String(needsHumanCount);
    if ($("swarm-kv-done")) $("swarm-kv-done").textContent = String(completedCount);
    if ($("swarm-kv-stopped")) $("swarm-kv-stopped").textContent = String(stoppedCount);
    if ($("swarm-prog-fill")) $("swarm-prog-fill").style.width = `${pct}%`;
    if ($("swarm-prog-pct")) $("swarm-prog-pct").textContent = `${pct}%`;
    if (card) card.classList.toggle("is-complete", workers.length > 0 && completedCount === workers.length);

    renderSwarmSwimlanes(workers);
    if (typeof UI.syncCompanionLiveCapsule === "function") {
      UI.syncCompanionLiveCapsule({ workers, needsHumanCount, runningCount, completedCount });
    }

    list.replaceChildren();
    if (!workers.length) {
      list.appendChild(el("div", { className: "empty-hint", text: "暂无并发协作任务。" }));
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
        children.push(el("div", { className: "mono", style: "font-size:11px;color:var(--ink-dim)", text: `节点：${w.slot_id}` }));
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
      list.appendChild(el("div", { className: "empty-hint", text: "连接后显示。" }));
      return;
    }
    if (!items.length) {
      list.appendChild(el("div", { className: "empty-hint", text: "当前无活跃协作编排。" }));
      return;
    }
    for (const m of items.slice(0, 8)) {
      const id = String(m.mission_id || m.missionId || "mission");
      const st = String(m.state || "unknown");
      const phase = m.phase ? String(m.phase) : "";
      const jobCount = Array.isArray(m.job_ids || m.jobIds) ? (m.job_ids || m.jobIds).length : 0;
      const reason = m.needs_action_reason || m.needsActionReason || "";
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
  });
})();
