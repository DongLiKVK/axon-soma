(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { API, PANEL_LABELS, state, el, $, shortHash, showToast, provenanceBadgeInfo, fmtPct } = UI;

  async function refreshEngine() {
    const standaloneLabel = "独立单机模式（可选接入 Axon 算力池）";
    const banner = $("engine-standalone-banner");
    const menuHint = $("menu-engine-hint");
    const dot = $("engine-dot");
    const label = $("engine-label");
    const jobsContainer = $("engine-jobs-list");

    const applyStandalone = () => {
      state.engineAvailable = false;
      if (dot) dot.className = "status-dot is-standalone";
      if (label) label.textContent = standaloneLabel;
      if (menuHint) menuHint.textContent = "独立单机模式";
      if (banner) banner.classList.remove("is-hidden");
      if ($("eng-mode-pid")) $("eng-mode-pid").textContent = "standalone";
      if ($("eng-writer")) $("eng-writer").textContent = "—";
      if ($("eng-ro-idle")) $("eng-ro-idle").textContent = "0";
      if ($("eng-wr-idle")) $("eng-wr-idle").textContent = "0";
      if ($("eng-running")) $("eng-running").textContent = "0";
      if ($("eng-queued")) $("eng-queued").textContent = "0";
      if (jobsContainer) {
        jobsContainer.replaceChildren(
          el("div", {
            className: "empty-hint",
            text: "子智能体与 Mission 编排强制依赖 Axon 算力池 (:4771)，已禁用本地回退；请启动 :4771 后再派发。",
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
        $("eng-mode-pid").textContent = `${status.mode || "daemon"} · ${status.pid || 0}`;
      }
      if ($("eng-writer")) {
        $("eng-writer").textContent = status.writerEnabled ? "enabled" : "disabled";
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
            const badgeClass =
              st === "completed"
                ? "badge-emerald"
                : st === "failed"
                  ? "badge-rose"
                  : st === "running"
                    ? "badge-cyan"
                    : "badge-subtle";
            jobsContainer.appendChild(
              el("div", { className: "job-item" }, [
                el("span", { className: "mono", text: id.slice(0, 18) }),
                el("span", { className: `badge ${badgeClass}`, text: st }),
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
        modeBadge.textContent = "standalone";
      }
      if (onlineEl) onlineEl.textContent = "0";
      if (degradedEl) degradedEl.textContent = "0";
      if (cpEl) cpEl.textContent = "单机模式";
      if (list) {
        list.replaceChildren(
          el("div", {
            className: "empty-hint",
            text: (data && data.reason) || "单机模式 · 未检测到 :4771，不影响本地对话与工具执行。",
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
      modeBadge.textContent = w.all_degraded_fallback ? "degraded" : "online";
    }
    if (onlineEl) onlineEl.textContent = String(healthyCount);
    if (degradedEl) degradedEl.textContent = String(degradedTotal);
    if (cpEl) {
      cpEl.textContent = cp
        ? `${cp.slot_id}${cp.is_lan_or_local ? " (LAN)" : ""}`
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
      ...(Array.isArray(w.healthy_slots) ? w.healthy_slots.map((s) => ({ ...s, role: "W" })) : []),
      ...(Array.isArray(r.healthy_slots) ? r.healthy_slots.map((s) => ({ ...s, role: "R" })) : []),
    ];
    for (const s of allHealthy.slice(0, 6)) {
      const p95 = s.profile && typeof s.profile.p95_ms === "number" ? ` · ${s.profile.p95_ms}ms` : "";
      list.appendChild(
        el("span", {
          className: "badge badge-emerald mono",
          text: `${s.role}:${s.slot_id}${p95}`,
          title: s.reason || "",
        })
      );
    }
    for (const ex of [...exclW, ...exclR].slice(0, 6)) {
      list.appendChild(
        el("span", {
          className: "badge badge-amber mono",
          text: `✕ ${ex.slot_id}`,
          title: ex.reason || "degraded",
        })
      );
    }
    if (!allHealthy.length && !degradedTotal) {
      list.appendChild(el("div", { className: "empty-hint", text: "暂未上报槽位健康画像。" }));
    }
  }

  async function refreshLatestRace() {
    if (!state.activeSessionId) return;
    try {
      const report = await API.getLatestRace(state.activeSessionId);
      renderRaceReport(report);
    } catch {
      // ignore transient error
    }
  }

  function renderRaceReport(report) {
    state.latestRaceReport = report || null;
    state.raceApplyPreviewed = false;
    const badge = $("race-status-badge");
    const grid = $("race-candidates-grid");
    const diffBox = $("race-winner-diff-box");
    const actions = $("race-apply-actions");
    const confirmBtn = $("btn-race-confirm-apply");
    const resultBox = $("race-apply-result-box");

    if (confirmBtn) confirmBtn.disabled = true;
    if (resultBox) {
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
    const winner = state.latestRaceReport && state.latestRaceReport.winner;
    if (!winner) return;
    const files = winnerOwnedFiles(winner);
    const resultBox = $("race-apply-result-box");
    const confirmBtn = $("btn-race-confirm-apply");
    try {
      const res = await API.applyWorktree({
        worktree_path: winner.worktree_path,
        owned_files: files,
        confirmed: false,
      });
      state.raceApplyPreviewed = true;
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
    const winner = state.latestRaceReport && state.latestRaceReport.winner;
    if (!winner || !state.raceApplyPreviewed) return;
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
      if (resultBox) {
        resultBox.classList.remove("is-hidden");
        resultBox.textContent = `[${res.status}] ${res.message}`;
      }
      showToast(`已显式合入获胜候选 ${winner.candidate_id}`);
      state.raceApplyPreviewed = false;
    } catch (err) {
      if (confirmBtn) confirmBtn.disabled = false;
      showToast(`确认合入失败: ${err.message}`, true);
    }
  }

  async function refreshAnnotations() {
    if (!state.activeSessionId) return;
    try {
      const list = await API.listAnnotations(state.activeSessionId);
      renderAnnotations(Array.isArray(list) ? list : []);
    } catch {
      // ignore transient error
    }
  }

  function renderAnnotations(items) {
    const arr = Array.isArray(items) ? items : [];
    state.annotations = arr;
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
        try {
          await API.deleteAnnotation(state.activeSessionId, annId);
          await (typeof UI.refreshAnnotations === "function"
            ? UI.refreshAnnotations()
            : refreshAnnotations());
        } catch (err) {
          showToast(err.message, true);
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

  function renderSwarmProjection(projection) {
    const list = $("swarm-workers-list");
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

    const nhEl = $("swarm-needs-human-count");
    if (nhEl) nhEl.textContent = `needs_human: ${needsHumanCount}`;
    const stEl = $("swarm-stopped-count");
    if (stEl) stEl.textContent = `stopped: ${stoppedCount}`;

    list.replaceChildren();
    if (!workers.length) {
      list.appendChild(el("div", { className: "empty-hint", text: "暂无 Swarm Worker 投影。" }));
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
      const badgeLabel = isNeedsHuman ? "needs_human" : isStopped ? "stopped" : String(w.state || "unknown");
      const children = [
        el("div", { className: "card-head-inline" }, [
          el("span", { className: "mono", text: `${w.job_id || "job"} · ${w.role || "worker"}` }),
          el("span", { className: `badge ${badgeCls}`, text: badgeLabel }),
        ]),
      ];
      if (w.slot_id) {
        children.push(el("div", { className: "mono", text: `slot: ${w.slot_id}` }));
      }
      if (w.worktree_path) {
        children.push(el("div", { className: "mono", text: `worktree: ${w.worktree_path}` }));
      }
      if (w.diff_summary) {
        children.push(el("div", { text: `diff: ${w.diff_summary}` }));
      }
      if (w.block_reason) {
        children.push(el("div", { className: "ext-diag", text: `reason: ${w.block_reason}` }));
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
      list.appendChild(
        el("div", {
          className: "empty-hint",
          text: "子智能体与 Mission 编排强制依赖 Axon 算力池 (:4771)，已禁用本地回退；请启动 :4771 后再派发。",
        })
      );
      return;
    }
    if (!items.length) {
      list.appendChild(el("div", { className: "empty-hint", text: "当前无活跃 Mission 编排。" }));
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
      const badgeText = needsAction ? "需要澄清/确认" : phase ? `${st} · ${phase}` : st;
      const children = [
        el("div", { className: "card-head-inline" }, [
          el("span", { className: "mono", text: id.slice(0, 22) }),
          el("span", { className: `badge ${badgeCls}`, text: badgeText }),
        ]),
        el("div", { className: "mono", text: `subtasks: ${jobCount}` }),
      ];
      if (reason) {
        children.push(el("div", { className: "ext-diag", text: `待处理: ${String(reason)}` }));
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
