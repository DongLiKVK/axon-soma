(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { API, PANEL_LABELS, state, el, $, shortHash, showToast, provenanceBadgeInfo, fmtPct } = UI;

  const CONTROL_TABS = new Set(["tokens", "checkpoints", "harness", "extensions", "audit"]);
  const PAGE_TITLES = {
    tools: "工作区与工具",
    dispatch: "算力与任务编排",
    memory: "记忆与知识",
    tokens: "运行控制台 · Token 用量",
    checkpoints: "运行控制台 · 快照与分叉",
    harness: "运行控制台 · 治理与规则",
    extensions: "运行控制台 · 扩展插件",
    audit: "运行控制台 · 账单审计",
    home: "运行控制台",
  };

  function syncRailNavActive(open, view) {
    const map = {
      "nav-chat": !open,
      "nav-tools": open && view === "tools",
      "nav-dispatch": open && view === "dispatch",
      "nav-memory": open && view === "memory",
      "nav-control": open && (CONTROL_TABS.has(view) || view === "home"),
    };
    for (const [id, active] of Object.entries(map)) {
      const node = $(id);
      if (node) {
        node.classList.toggle("is-active", active);
        node.setAttribute("aria-current", active ? "page" : "false");
      }
    }
  }

  function setDrawerView(viewName) {
    const view = PANEL_LABELS[viewName] ? viewName : "tokens";
    const group = CONTROL_TABS.has(view) ? "control" : view;
    state.lastDrawerView = view;
    const drawer = $("right-drawer");
    if (drawer) {
      drawer.setAttribute("data-panel-view", view);
      drawer.setAttribute("data-panel-group", group);
    }

    document.querySelectorAll("[data-drawer-tab]").forEach((b) =>
      b.classList.toggle("is-active", b.dataset.drawerTab === view)
    );
    document.querySelectorAll(".drawer-pane").forEach((p) =>
      p.classList.toggle("is-active", p.id === `pane-${view}`)
    );

    const homeLabel = $("drawer-home-label");
    const crumb = $("drawer-current-label");
    if (homeLabel) homeLabel.textContent = "← 返回对话";
    if (crumb) {
      crumb.textContent = PAGE_TITLES[view] || PANEL_LABELS[view] || "";
      crumb.classList.remove("is-hidden");
    }

    syncRailNavActive(true, view);

    if (view === "dispatch") refreshEngine();
    if (view === "extensions") refreshExtensions();
    if (view === "tokens") refreshUsageCalls();
    if (view === "checkpoints") refreshCheckpoints();
    if (view === "harness") refreshHarnessPanel();
    if (view === "memory") refreshEvolvedCandidates();
  }

  function setInspectorOpen(open, tabName) {
    const drawer = $("right-drawer");
    const wb = $("workbench");
    const toggle = $("btn-toggle-inspector");
    if (wb) wb.setAttribute("data-stage-view", open ? "panel" : "chat");
    if (!drawer) return;
    drawer.classList.toggle("is-collapsed", !open);
    drawer.inert = !open;
    if (toggle) toggle.setAttribute("aria-expanded", String(open));
    if (open) {
      const target = tabName || (PANEL_LABELS[state.lastDrawerView] ? state.lastDrawerView : "tokens");
      setDrawerView(target);
    } else {
      syncRailNavActive(false, "chat");
    }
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
            text: "独立单机模式 · 无需 :4771 即可正常对话与使用工作区工具。",
          })
        );
      }
      renderSwarmProjection({
        workers: [],
        needs_human_count: 0,
        stopped_count: 0,
      });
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

      if (ov.swarm) {
        renderSwarmProjection(ov.swarm);
      }
      refreshHealthySlots();
      refreshLatestRace();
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
          await refreshAnnotations();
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

  async function refreshToolsOverview() {
    try {
      const ov = await API.getTools();
      state.workspaceRoot = ov.workspace_root || "";
      const input = $("ws-root-input");
      if (input && ov.workspace_root) input.value = ov.workspace_root;
      const base = UI.workspaceBasename(ov.workspace_root);
      const wsLabel = $("composer-workspace-label");
      if (wsLabel) wsLabel.textContent = base;
      const emptyWsLabel = $("empty-workspace-path");
      if (emptyWsLabel) {
        emptyWsLabel.textContent = base;
        if (ov.workspace_root) emptyWsLabel.title = ov.workspace_root;
      }
      const quickCur = $("quick-ws-current-path");
      if (quickCur) quickCur.textContent = ov.workspace_root || "—";
      const quickInput = $("quick-ws-root-input");
      if (quickInput && ov.workspace_root) quickInput.value = ov.workspace_root;
    } catch {
      // ignore
    }
  }

  function extensionHealthMeta(health) {
    if (health === "active") return { text: "已启用", cls: "badge-emerald", isolated: false };
    if (health === "disabled") return { text: "已停用", cls: "badge-subtle", isolated: false };
    if (health === "incompatible") return { text: "不兼容", cls: "badge-rose", isolated: true };
    return { text: "已降级", cls: "badge-amber", isolated: true };
  }

  function mcpStatusMeta(status) {
    if (status === "running") return { text: "MCP 运行中", cls: "badge-emerald" };
    if (status === "degraded") return { text: "MCP 已降级", cls: "badge-amber" };
    return { text: "MCP 已停用", cls: "badge-subtle" };
  }

  async function refreshExtensions() {
    const list = $("extensions-list");
    if (!list) return;
    try {
      const ov = await API.listExtensions();
      const badge = $("ext-contract-badge");
      if (badge) badge.textContent = `Contract v${ov.contract_version || 1}`;
      state.activeThemeTokens =
        ov.active_theme_tokens && typeof ov.active_theme_tokens === "object"
          ? ov.active_theme_tokens
          : {};
      state.activeRoutingHints = Array.isArray(ov.active_routing_hints)
        ? ov.active_routing_hints
        : [];
      UI.applyExtensionThemeTokens();

      const items = Array.isArray(ov.extensions) ? ov.extensions : [];
      list.replaceChildren();
      if (state.activeRoutingHints.length) {
        const hintLines = state.activeRoutingHints.map((h) => {
          const parts = [h.extension_id];
          if (h.preferred_model) parts.push(`model=${h.preferred_model}`);
          if (h.preferred_cost_tier) parts.push(`tier=${h.preferred_cost_tier}`);
          return parts.join(" · ");
        });
        list.appendChild(
          el("div", { className: "ext-routing-hint" }, [
            el("strong", { text: "路由建议（仅提示，不覆盖当前网关）" }),
            el("div", { className: "mono", text: hintLines.join(" | ") }),
          ])
        );
      }
      if (!items.length) {
        list.appendChild(
          el("div", {
            className: "empty-hint",
            text: "尚未安装扩展，点击“安装示例扩展”体验声明式 Skill 包。",
          })
        );
        return;
      }
      for (const ext of items) {
        const meta = extensionHealthMeta(ext.health);
        const caps = Array.isArray(ext.required_capabilities) ? ext.required_capabilities : [];
        const hasMcp = Number(ext.mcp_servers_count || 0) > 0;
        const mcpTools = Array.isArray(ext.mcp_tools) ? ext.mcp_tools : [];
        const mcpToolsCount = Number(ext.mcp_tools_count ?? mcpTools.length);
        const badgeNodes = [];
        if (hasMcp) {
          const mMeta = mcpStatusMeta(ext.mcp_runtime_status || "stopped");
          badgeNodes.push(el("span", { className: `badge ${mMeta.cls}`, text: mMeta.text }));
        }
        badgeNodes.push(el("span", { className: `badge ${meta.cls}`, text: meta.text }));

        const cardChildren = [
          el("div", { className: "card-head-inline" }, [
            el("span", { className: "ext-title", text: `${ext.name} (${ext.version})` }),
            el("div", { className: "ext-badges" }, badgeNodes),
          ]),
        ];
        if (ext.description) {
          cardChildren.push(el("div", { className: "ext-desc", text: ext.description }));
        }
        const metaLine = hasMcp
          ? `id=${ext.id} · v${ext.manifest_version ?? "?"} · skills=${ext.skills_count} · mcp=${ext.mcp_servers_count} · tools=${mcpToolsCount}`
          : `id=${ext.id} · v${ext.manifest_version ?? "?"} · skills=${ext.skills_count} · mcp=${ext.mcp_servers_count}`;
        cardChildren.push(el("div", { className: "ext-desc mono", text: metaLine }));
        if (caps.length) {
          cardChildren.push(
            el(
              "div",
              { className: "ext-caps" },
              caps.map((cap) => el("span", { className: "ext-cap-chip", text: cap }))
            )
          );
        }
        if (mcpTools.length) {
          cardChildren.push(
            el("details", { className: "ext-tools-details" }, [
              el("summary", {
                className: "ext-tools-summary",
                text: `已发现外部工具 (${mcpTools.length})`,
              }),
              el(
                "ul",
                { className: "ext-tools-list" },
                mcpTools.map((t) => el("li", { className: "ext-tool-item mono", text: t }))
              ),
            ])
          );
        }
        if (ext.diagnostic) {
          cardChildren.push(el("div", { className: "ext-diag", text: ext.diagnostic }));
        }

        const actions = el("div", { className: "ext-actions" });
        if (hasMcp && ext.health !== "incompatible") {
          const restartBtn = el("button", {
            type: "button",
            className: "btn btn-secondary btn-xs",
            text: "重启",
          });
          restartBtn.addEventListener("click", async () => {
            restartBtn.disabled = true;
            try {
              const updated = await API.restartExtension(ext.id);
              await refreshExtensions();
              await refreshToolsOverview();
              if (updated && updated.health === "degraded") {
                showToast(`${ext.id} 重启后仍降级：${updated.diagnostic || "见诊断"}`, true);
              } else {
                showToast(`已重启扩展 ${ext.id}`);
              }
            } catch (err) {
              showToast(`重启失败: ${err.message}`, true);
            } finally {
              restartBtn.disabled = false;
            }
          });
          actions.appendChild(restartBtn);
        }
        const canDisable = Boolean(ext.enabled);
        const canEnable = !meta.isolated || (hasMcp && ext.health === "degraded");
        if (canDisable || canEnable) {
          const toggleBtn = el("button", {
            type: "button",
            className: ext.enabled ? "btn btn-secondary btn-xs" : "btn btn-primary btn-xs",
            text: ext.enabled ? "停用" : "启用",
          });
          toggleBtn.addEventListener("click", async () => {
            try {
              const updated = await API.toggleExtension(ext.id, {
                enabled: !ext.enabled,
                timestamp_ms: Date.now(),
              });
              await refreshExtensions();
              await refreshToolsOverview();
              showToast(`${ext.id} 已${updated.enabled ? "启用" : "停用"}`);
            } catch (err) {
              showToast(err.message, true);
            }
          });
          actions.appendChild(toggleBtn);
        }
        const removeBtn = el("button", {
          type: "button",
          className: "btn btn-ghost btn-xs",
          text: "移除",
        });
        removeBtn.addEventListener("click", async () => {
          try {
            await API.removeExtension(ext.id);
            await refreshExtensions();
            await refreshToolsOverview();
            showToast(`已移除扩展 ${ext.id}`);
          } catch (err) {
            showToast(err.message, true);
          }
        });
        actions.appendChild(removeBtn);
        cardChildren.push(actions);

        list.appendChild(
          el(
            "article",
            { className: `ext-card${meta.isolated ? " is-isolated" : ""}` },
            cardChildren
          )
        );
      }
    } catch (err) {
      list.replaceChildren(
        el("div", { className: "empty-hint", text: `加载扩展失败: ${err.message}` })
      );
    }
  }

  async function installSampleExtension() {
    const manifest = {
      manifest_version: 1,
      id: "rust-review-helper",
      name: "Rust 审阅助手",
      version: "1.0.0",
      description: "声明式 Skill 包示例：提供克制、最小改动的代码审阅指引。",
      required_capabilities: ["skills.v1"],
      skills: [
        {
          id: "minimal-diff",
          title: "最小改动与回归意识",
          prompt_fragment: "优先给出最小修复差异，并补充一条针对根因的回归测试。",
          trigger_hint: "审阅或修复 Rust 代码",
        },
      ],
    };
    const res = await API.installExtension({
      manifest,
      enable: true,
      timestamp_ms: Date.now(),
    });
    await refreshExtensions();
    showToast(`示例扩展 ${res.id} 状态：${res.health}`);
  }

  function syncToolFormFields() {
    const name = $("tool-name-select").value;
    const isMut = name === "write_file" || name === "run_command";
    const badge = $("tool-mode-badge");
    badge.textContent = isMut ? "需确认" : "只读";
    badge.className = isMut ? "badge badge-amber" : "badge badge-cyan";
    $("tool-arg-path").classList.toggle("is-hidden", name === "run_command");
    $("tool-arg-query").classList.toggle("is-hidden", name !== "search_text" && name !== "run_command");
    $("tool-arg-query").placeholder = name === "run_command" ? "shell command (e.g. cargo --version)" : "search query";
    $("tool-arg-content").classList.toggle("is-hidden", name !== "write_file");
  }

  function matchesProvenanceFilter(call, filter) {
    if (!filter || filter === "all") return true;
    return provenanceBadgeInfo(call && call.provenance).text === filter;
  }

  function renderUsageFilterBar(calls) {
    const list = Array.isArray(calls) ? calls : [];
    const realCount = list.filter((c) => provenanceBadgeInfo(c && c.provenance).text === "RealProviderReceipt").length;
    const mockCount = list.filter((c) => provenanceBadgeInfo(c && c.provenance).text === "SimulatedMockServer").length;
    const counts = {
      all: list.length,
      RealProviderReceipt: realCount,
      SimulatedMockServer: mockCount,
    };
    const labels = {
      all: `全部 (${counts.all})`,
      RealProviderReceipt: `Real (${counts.RealProviderReceipt})`,
      SimulatedMockServer: `Mock (${counts.SimulatedMockServer})`,
    };
    document.querySelectorAll("[data-usage-filter]").forEach((btn) => {
      const key = btn.dataset.usageFilter || "all";
      const active = key === state.usageProvenanceFilter;
      btn.classList.toggle("is-active", active);
      btn.setAttribute("aria-pressed", String(active));
      if (Object.prototype.hasOwnProperty.call(labels, key)) {
        btn.textContent = labels[key];
      }
    });
  }

  function renderUsageCallsList() {
    const callsBox = $("usage-calls-list");
    if (!callsBox) return;
    callsBox.replaceChildren();
    const allCalls = Array.isArray(state.usageCallsCache) ? state.usageCallsCache : [];
    if (!allCalls.length) {
      callsBox.appendChild(el("div", { className: "empty-hint", text: "尚无 Token 调用记录。" }));
      return;
    }
    const filtered = allCalls.filter((c) => matchesProvenanceFilter(c, state.usageProvenanceFilter));
    if (!filtered.length) {
      const label = state.usageProvenanceFilter === "RealProviderReceipt"
        ? "RealProviderReceipt"
        : state.usageProvenanceFilter === "SimulatedMockServer"
          ? "SimulatedMockServer"
          : state.usageProvenanceFilter;
      callsBox.appendChild(
        el("div", { className: "empty-hint", text: `筛选「${label}」下暂无调用记录。` })
      );
      return;
    }
    for (const c of filtered.slice().reverse()) {
      const pBadge = provenanceBadgeInfo(c.provenance);
      callsBox.appendChild(
        el("article", { className: "usage-call-card" }, [
          el("div", { className: "card-head-inline" }, [
            el("span", { className: "mono truncate", text: `${c.model_id || "model"} · ${c.purpose || "turn"}` }),
            el("span", { className: `badge ${pBadge.cls}`, text: pBadge.text }),
          ]),
          el("div", {
            className: "mono usage-call-meta",
            text: `in:${c.input_tokens ?? "-"} · cached:${c.cached_input_tokens ?? 0} · out:${c.output_tokens ?? "-"} · rsn:${c.reasoning_tokens ?? 0} · ${c.latency_ms ?? 0}ms`,
          }),
        ])
      );
    }
  }

  function setUsageProvenanceFilter(filter) {
    const allowed = new Set(["all", "RealProviderReceipt", "SimulatedMockServer"]);
    state.usageProvenanceFilter = allowed.has(filter) ? filter : "all";
    renderUsageFilterBar(state.usageCallsCache);
    renderUsageCallsList();
  }

  async function refreshUsageCalls() {
    if (!state.activeSessionId) return;
    const callsBox = $("usage-calls-list");
    const byModelBox = $("usage-by-model");
    const byPurposeBox = $("usage-by-purpose");
    try {
      const data = await API.getUsageCalls(state.activeSessionId);
      const b = (data && data.breakdown) || {};
      const calls = Array.isArray(data && data.calls) ? data.calls : [];
      state.usageCallsCache = calls;
      state.usageBreakdownCache = b;

      if ($("usage-total-calls")) {
        $("usage-total-calls").textContent = `${b.total_calls || 0} / ${b.real_billed_calls || 0}`;
      }
      if ($("usage-cache-hit")) {
        $("usage-cache-hit").textContent = `${fmtPct(b.overall_cache_hit_rate_pct)} / ${fmtPct(b.real_cache_hit_rate_pct)}`;
      }
      const meta = UI.getSessionMeta(state.activeSessionId);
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
      if ($("usage-in-cached")) {
        $("usage-in-cached").textContent = `${b.total_input_tokens || 0} / ${b.total_cached_input_tokens || 0}`;
      }
      if ($("usage-out-reason")) {
        $("usage-out-reason").textContent = `${b.total_output_tokens || 0} / ${b.total_reasoning_tokens || 0}`;
      }

      if (byModelBox) {
        byModelBox.replaceChildren();
        const byModel = Array.isArray(b.by_model) ? b.by_model : [];
        if (!byModel.length) {
          byModelBox.appendChild(el("div", { className: "empty-hint", text: "暂无模型调用记录。" }));
        } else {
          for (const m of byModel) {
            byModelBox.appendChild(
              el("div", { className: "audit-row" }, [
                el("span", { className: "mono truncate", text: `${m.model_id} (${m.calls}x)` }),
                el("span", {
                  className: "mono",
                  text: `in:${m.input_tokens || 0} cached:${m.cached_input_tokens || 0} out:${m.output_tokens || 0}`,
                }),
              ])
            );
          }
        }
      }

      if (byPurposeBox) {
        byPurposeBox.replaceChildren();
        const byPurpose = Array.isArray(b.by_purpose) ? b.by_purpose : [];
        if (!byPurpose.length) {
          byPurposeBox.appendChild(el("div", { className: "empty-hint", text: "暂无用途分类记录。" }));
        } else {
          for (const p of byPurpose) {
            byPurposeBox.appendChild(
              el("div", { className: "audit-row" }, [
                el("span", { className: "mono truncate", text: `${p.purpose} (${p.calls}x)` }),
                el("span", {
                  className: "mono",
                  text: `in:${p.input_tokens || 0} out:${p.output_tokens || 0} rsn:${p.reasoning_tokens || 0}`,
                }),
              ])
            );
          }
        }
      }

      renderUsageFilterBar(calls);
      renderUsageCallsList();
    } catch (err) {
      if (callsBox) {
        callsBox.replaceChildren(
          el("div", { className: "empty-hint", text: `加载用量失败: ${err.message}` })
        );
      }
    }
  }

  async function refreshCheckpoints() {
    if (!state.activeSessionId) return;
    const list = $("checkpoints-list");
    if (!list) return;
    try {
      const items = await API.listCheckpoints(state.activeSessionId);
      const checkpoints = Array.isArray(items) ? items : [];
      list.replaceChildren();
      if (!checkpoints.length) {
        list.appendChild(el("div", { className: "empty-hint", text: "当前会话暂无 Checkpoint 快照。" }));
        return;
      }
      for (const cp of checkpoints) {
        const filesCount = Array.isArray(cp.files) ? cp.files.length : 0;
        const previewBtn = el("button", {
          type: "button",
          className: "btn btn-secondary btn-xs",
          text: "预览 Diff",
        });
        previewBtn.addEventListener("click", async () => {
          try {
            const res = await API.rewindSession(state.activeSessionId, {
              checkpoint_id: cp.checkpoint_id,
              preview: true,
            });
            state.pendingRewindCheckpointId = cp.checkpoint_id;
            const wrap = $("rewind-preview-wrap");
            const title = $("rewind-preview-title");
            const box = $("rewind-preview-box");
            if (title) title.textContent = `Rewind 预览 · ${cp.checkpoint_id} (Turn #${cp.turn_index})`;
            if (box) box.textContent = JSON.stringify(res.restore_preview || res, null, 2);
            if (wrap) wrap.classList.remove("is-hidden");
            showToast(`已生成 ${cp.checkpoint_id} 恢复预览`);
          } catch (err) {
            showToast(`预览失败: ${err.message}`, true);
          }
        });

        const forkHereBtn = el("button", {
          type: "button",
          className: "btn btn-ghost btn-xs",
          text: "设为分叉点",
        });
        forkHereBtn.addEventListener("click", () => {
          if ($("fork-target-turn")) $("fork-target-turn").value = String(cp.turn_index ?? 0);
          if ($("fork-new-session-id") && !$("fork-new-session-id").value.trim()) {
            $("fork-new-session-id").value = `${state.activeSessionId}-fork-t${cp.turn_index ?? 0}`;
          }
          showToast(`已填入分叉轮次 #${cp.turn_index ?? 0}`);
        });

        list.appendChild(
          el("article", { className: "checkpoint-card" }, [
            el("div", { className: "card-head-inline" }, [
              el("span", { className: "mono truncate", text: `Turn #${cp.turn_index} · ${cp.label || cp.checkpoint_id}` }),
              el("span", { className: "badge badge-subtle", text: `${filesCount} files` }),
            ]),
            el("div", { className: "ext-desc mono", text: `id=${cp.checkpoint_id}` }),
            el("div", { className: "ext-actions" }, [forkHereBtn, previewBtn]),
          ])
        );
      }
    } catch (err) {
      list.replaceChildren(
        el("div", { className: "empty-hint", text: `加载 Checkpoints 失败: ${err.message}` })
      );
    }
  }

  function parseRuleListInput(raw) {
    return String(raw || "")
      .split(/[\n,]/)
      .map((s) => s.trim())
      .filter(Boolean);
  }

  function renderConfigAndSandbox(cfgView) {
    const failClosed =
      cfgView && cfgView.config && typeof cfgView.config.sandbox_fail_closed === "boolean"
        ? cfgView.config.sandbox_fail_closed
        : true;
    const loadingMode =
      cfgView && cfgView.config && typeof cfgView.config.tool_loading_mode === "string"
        ? cfgView.config.tool_loading_mode
        : "progressive";
    state.toolLoadingMode = loadingMode;
    const loadingBadge = $("empty-loading-mode-badge");
    if (loadingBadge) loadingBadge.textContent = loadingMode;
    UI.renderSandboxPill(cfgView && cfgView.sandbox_probe, failClosed);

    const srcBox = $("config-source-report");
    const sbBox = $("sandbox-probe-box");
    if (srcBox) {
      srcBox.replaceChildren();
      const rep = cfgView && cfgView.source_report;
      if (!rep) {
        srcBox.appendChild(el("div", { className: "empty-hint", text: "无配置来源信息。" }));
      } else {
        const files = Array.isArray(rep.loaded_files) ? rep.loaded_files : [];
        const overrides = Array.isArray(rep.env_overrides_applied) ? rep.env_overrides_applied : [];
        for (const f of files) {
          srcBox.appendChild(
            el("div", { className: "audit-row" }, [
              el("span", { text: "Config File" }),
              el("span", { className: "mono truncate", text: String(f) }),
            ])
          );
        }
        if (overrides.length) {
          srcBox.appendChild(
            el("div", { className: "audit-row" }, [
              el("span", { text: "Env Overrides" }),
              el("span", { className: "mono truncate", text: overrides.join(", ") }),
            ])
          );
        }
        if (!files.length && !overrides.length) {
          srcBox.appendChild(
            el("div", { className: "audit-row" }, [
              el("span", { text: "Source Report" }),
              el("span", { className: "mono truncate", text: rep.auto_detected_provider || "defaults" }),
            ])
          );
        }
      }
    }
    if (sbBox) {
      sbBox.replaceChildren();
      const sb = cfgView && cfgView.sandbox_probe;
      if (!sb) {
        sbBox.appendChild(el("div", { className: "empty-hint", text: "无沙箱诊断信息。" }));
      } else {
        sbBox.appendChild(
          el("div", { className: "audit-row" }, [
            el("span", { text: "Profile (requested / active)" }),
            el("span", { className: "mono", text: `${sb.requested || "off"} / ${sb.active || "off"}` }),
          ])
        );
        sbBox.appendChild(
          el("div", { className: "audit-row" }, [
            el("span", { text: "Backend" }),
            el("span", { className: "mono", text: String(sb.backend || "none") }),
          ])
        );
        sbBox.appendChild(
          el("div", { className: "audit-row" }, [
            el("span", { text: "Fail-Closed Gate" }),
            el("span", { className: "mono", text: failClosed ? "enabled (strict)" : "disabled (allow degrade)" }),
          ])
        );
        if (sb.degraded_reason) {
          sbBox.appendChild(el("div", { className: "ext-diag", text: sb.degraded_reason }));
        }
      }
    }
  }

  function renderSkillsAndCommands(skills, commands) {
    const skillsBox = $("skills-list");
    if (skillsBox) {
      skillsBox.replaceChildren();
      const arr = Array.isArray(skills) ? skills : [];
      if (!arr.length) {
        skillsBox.appendChild(el("div", { className: "empty-hint", text: "未发现本地 SKILL.md。" }));
      } else {
        for (const sk of arr) {
          skillsBox.appendChild(
            el("div", { className: "harness-item" }, [
              el("div", { className: "card-head-inline" }, [
                el("span", { className: "mono truncate", text: sk.name || "skill" }),
                el("span", { className: "badge badge-cyan", text: sk.scope || "local" }),
              ]),
              sk.description ? el("div", { className: "ext-desc", text: sk.description }) : null,
              sk.path ? el("div", { className: "ext-desc mono", text: sk.path }) : null,
            ])
          );
        }
      }
    }

    const cmdsBox = $("commands-list");
    if (cmdsBox) {
      cmdsBox.replaceChildren();
      const arr = Array.isArray(commands) ? commands : [];
      if (!arr.length) {
        cmdsBox.appendChild(el("div", { className: "empty-hint", text: "未发现自定义命令。" }));
      } else {
        for (const cmd of arr) {
          cmdsBox.appendChild(
            el("div", { className: "harness-item" }, [
              el("div", { className: "card-head-inline" }, [
                el("span", { className: "mono truncate", text: `/${cmd.name || "cmd"}` }),
                el("span", { className: "badge badge-subtle", text: cmd.scope || "local" }),
              ]),
              cmd.description ? el("div", { className: "ext-desc", text: cmd.description }) : null,
            ])
          );
        }
      }
    }
  }

  function populatePermissionRulesForm(rules) {
    if (!rules) return;
    if ($("rule-allow-tools")) $("rule-allow-tools").value = (rules.allow_tools || []).join(", ");
    if ($("rule-deny-tools")) $("rule-deny-tools").value = (rules.deny_tools || []).join(", ");
    if ($("rule-allow-cmd")) $("rule-allow-cmd").value = (rules.allow_command_prefixes || []).join(", ");
    if ($("rule-deny-cmd")) $("rule-deny-cmd").value = (rules.deny_command_prefixes || []).join(", ");
    if ($("rule-allow-globs")) $("rule-allow-globs").value = (rules.allow_write_globs || []).join(", ");
    if ($("rule-deny-globs")) $("rule-deny-globs").value = (rules.deny_write_globs || []).join(", ");
  }

  function renderBgProcesses(procs) {
    const box = $("bg-processes-list");
    if (!box) return;
    box.replaceChildren();
    const arr = Array.isArray(procs) ? procs : [];
    if (!arr.length) {
      box.appendChild(el("div", { className: "empty-hint", text: "当前会话无后台进程。" }));
      return;
    }
    for (const p of arr) {
      const running = Boolean(p.running);
      const statusBadge = el("span", {
        className: `badge ${running ? "badge-cyan" : "badge-subtle"}`,
        text: running ? "running" : `exited (${p.exit_code ?? "-"})`,
      });
      const actions = [];
      if (running) {
        const stopBtn = el("button", {
          type: "button",
          className: "btn btn-secondary btn-xs",
          text: "Stop",
        });
        stopBtn.addEventListener("click", async () => {
          stopBtn.disabled = true;
          try {
            await API.stopBgProcess(state.activeSessionId, p.proc_id);
            showToast(`已停止后台进程 ${p.proc_id}`);
            await refreshHarnessPanel();
          } catch (err) {
            showToast(`停止失败: ${err.message}`, true);
            stopBtn.disabled = false;
          }
        });
        actions.push(stopBtn);
      }
      box.appendChild(
        el("article", { className: "harness-item" }, [
          el("div", { className: "card-head-inline" }, [
            el("span", { className: "mono truncate", text: `${p.proc_id} · pid:${p.pid ?? "-"}` }),
            statusBadge,
          ]),
          el("div", { className: "ext-desc mono", text: p.command || "" }),
          p.sandbox_report
            ? el("div", {
                className: "ext-desc mono",
                text: `sandbox: ${p.sandbox_report.active || "off"} (${p.sandbox_report.backend || "none"})`,
              })
            : null,
          actions.length ? el("div", { className: "ext-actions" }, actions) : null,
        ])
      );
    }
  }

  async function refreshHarnessPanel() {
    const [cfgRes, skillsRes, cmdsRes, rulesRes, procsRes] = await Promise.allSettled([
      API.getConfig(),
      API.listSkills(),
      API.listCommands(),
      API.getPermissionRules(),
      state.activeSessionId ? API.listBgProcesses(state.activeSessionId) : Promise.resolve([]),
    ]);
    if (cfgRes.status === "fulfilled") renderConfigAndSandbox(cfgRes.value);
    renderSkillsAndCommands(
      skillsRes.status === "fulfilled" ? skillsRes.value : [],
      cmdsRes.status === "fulfilled" ? cmdsRes.value : []
    );
    if (rulesRes.status === "fulfilled") populatePermissionRulesForm(rulesRes.value);
    renderBgProcesses(procsRes.status === "fulfilled" ? procsRes.value : []);
  }

  function renderRecallHits(hits) {
    const box = $("recall-results");
    box.replaceChildren();
    if (!hits.length) {
      box.appendChild(el("div", { className: "empty-hint", text: "未命中记忆。" }));
      return;
    }
    for (const h of hits) {
      box.appendChild(
        el("div", { className: "recall-hit" }, [
          el("div", { className: "card-head-inline" }, [
            el("strong", { text: h.entry.topic }),
            el("span", { className: "badge badge-violet", text: `score:${h.score} · ${h.entry.provenance.trust_tier}` }),
          ]),
          el("div", { text: h.entry.content }),
        ])
      );
    }
  }

  async function runExportAudit() {
    if (!state.activeSessionId) return;
    const audit = await API.exportAudit(state.activeSessionId);
    const p = audit.provenance_audit || {};
    const summary = $("audit-summary");
    summary.replaceChildren(
      el("div", { className: "audit-row" }, [
        el("span", { text: "Records" }),
        el("span", { className: "mono", text: String(audit.record_count) }),
      ]),
      el("div", { className: "audit-row" }, [
        el("span", { text: "Real Provider Receipts" }),
        el("span", { className: "mono accent-emerald", text: String((p.real_provider && p.real_provider.receipt_count) || 0) }),
      ]),
      el("div", { className: "audit-row" }, [
        el("span", { text: "Simulated Mock Receipts" }),
        el("span", { className: "mono accent-amber", text: String((p.simulated_mock && p.simulated_mock.receipt_count) || 0) }),
      ]),
      el("div", { className: "audit-row" }, [
        el("span", { text: "Estimated Unavailable" }),
        el("span", { className: "mono", text: String((p.estimated_unavailable && p.estimated_unavailable.receipt_count) || 0) }),
      ]),
      el("div", { className: "audit-row" }, [
        el("span", { text: "Export SHA-256" }),
        el("span", { className: "mono", text: shortHash(audit.export_sha256) }),
      ])
    );
    state.lastAuditJson = JSON.stringify(audit, null, 2);
    const box = $("audit-json-box");
    box.textContent = state.lastAuditJson;
    box.classList.remove("is-hidden");
    $("btn-copy-audit").classList.remove("is-hidden");
    UI.appendFeed(
      "system",
      "AUDIT EXPORTED",
      `records=${audit.record_count} · sha256=${shortHash(audit.export_sha256)}`
    );
  }

  async function refreshLspStatus() {
    const pill = $("lsp-status-pill");
    const label = $("lsp-status-label");
    const dot = $("lsp-status-dot");
    if (!pill || !label) return;
    try {
      const ov = await API.getLspStatus();
      state.lspStatus = ov || null;
      const servers = Array.isArray(ov && ov.servers) ? ov.servers : [];
      const errors = Number((ov && ov.total_errors) || 0);
      const warnings = Number((ov && ov.total_warnings) || 0);
      const activeNames = servers
        .filter((s) => s && (s.status === "available" || s.status === "ready" || s.status === "running" || s.resolved_path))
        .map((s) => s.server_name || s.binary || s.language);
      const summaryNames = activeNames.length
        ? activeNames.slice(0, 2).join("+") + (activeNames.length > 2 ? `+${activeNames.length - 2}` : "")
        : servers.length
          ? `${servers.length} 未就绪`
          : "无";
      label.textContent = `LSP: ${summaryNames} · ${errors}/${warnings}`;
      if (dot) {
        dot.className = `lsp-dot ${
          errors > 0 ? "is-err" : warnings > 0 ? "is-warn" : activeNames.length ? "is-ok" : ""
        }`;
      }
      const details = servers.length
        ? servers.map((s) => `${s.language}:${s.server_name} (${s.status})`).join("\n")
        : "未检测到已配置的语言服务器";
      pill.title = `工作区 LSP 诊断 (${errors} err / ${warnings} warn)\n${details}`;
    } catch (err) {
      label.textContent = "LSP · 离线";
      if (dot) dot.className = "lsp-dot";
      pill.title = `无法读取 LSP 状态: ${err.message}`;
    }
  }

  async function refreshModelTier() {
    const sel = $("composer-tier-select");
    if (!sel || !state.activeSessionId) return;
    try {
      const view = await API.getModelTier(state.activeSessionId);
      const tier = view && view.tier ? String(view.tier) : "executor";
      state.modelTier = tier;
      sel.value = tier;
      const eff = view && view.effective_model ? ` · ${view.effective_model}` : "";
      sel.title = `模型路由档位: ${tier}${eff}`;
    } catch {
      // keep previous selection on transient error
    }
  }

  function candidateStatusBadge(status) {
    const raw = String(status || "candidate").toLowerCase();
    if (raw === "promoted") return { text: "已晋升", cls: "badge-emerald" };
    if (raw === "rolled_back" || raw === "rolledback") return { text: "已回滚", cls: "badge-amber" };
    if (raw === "rejected") return { text: "已拒绝", cls: "badge-rose" };
    if (raw === "evicted_duplicate" || raw === "evictedduplicate") {
      return { text: "重复淘汰", cls: "badge-subtle" };
    }
    return { text: "候选", cls: "badge-cyan" };
  }

  async function refreshEvolvedCandidates() {
    const box = $("evolve-candidates-list");
    if (!box) return;
    try {
      const items = await API.listEvolvedCandidates();
      const list = Array.isArray(items) ? items : [];
      state.evolvedCandidates = list;
      box.replaceChildren();
      if (!list.length) {
        box.appendChild(el("div", { className: "empty-hint", text: "暂无待审核的自进化候选记忆。" }));
        return;
      }
      for (const c of list) {
        const badge = candidateStatusBadge(c.status);
        const pct = (Number(c.confidence_bps || 0) / 100).toFixed(1);
        const evCount = Array.isArray(c.evidence) ? c.evidence.length : 0;
        const lesson = String(c.lesson_content || "");
        const preview = lesson.length > 220 ? `${lesson.slice(0, 220)}…` : lesson;

        const gateBtn = el("button", {
          type: "button",
          className: "btn btn-secondary btn-xs",
          text: "回归门禁",
        });
        const promoteBtn = el("button", {
          type: "button",
          className: "btn btn-primary btn-xs",
          text: "晋升",
        });
        const rollbackBtn = el("button", {
          type: "button",
          className: "btn btn-ghost btn-xs",
          text: "回滚",
        });
        const diagNode = el("div", { className: "ext-diag is-hidden" });

        gateBtn.addEventListener("click", async () => {
          gateBtn.disabled = true;
          try {
            const verdict = await API.gateEvolvedCandidate(c.candidate_id, {});
            if (verdict && verdict.passed) {
              diagNode.classList.add("is-hidden");
              diagNode.textContent = "";
              showToast(`门禁通过：${c.topic}`);
            } else {
              const failures = Array.isArray(verdict && verdict.failures) ? verdict.failures : [];
              diagNode.textContent = `门禁未通过（${failures.length} 项）: ${failures
                .map((f) => (typeof f === "string" ? f : JSON.stringify(f)))
                .join("; ")}`;
              diagNode.classList.remove("is-hidden");
              showToast(`门禁未通过：${failures.length} 项失败`, true);
            }
          } catch (err) {
            showToast(`门禁执行失败: ${err.message}`, true);
          } finally {
            gateBtn.disabled = false;
          }
        });

        promoteBtn.addEventListener("click", async () => {
          promoteBtn.disabled = true;
          try {
            await API.promoteEvolvedCandidate(c.candidate_id, {});
            showToast(`已晋升候选记忆：${c.topic}`);
            await refreshEvolvedCandidates();
          } catch (err) {
            showToast(`晋升失败: ${err.message}`, true);
            promoteBtn.disabled = false;
          }
        });

        rollbackBtn.addEventListener("click", async () => {
          rollbackBtn.disabled = true;
          try {
            await API.rollbackEvolvedCandidate(c.candidate_id, {
              reason: "rolled back from desktop UI",
            });
            showToast(`已回滚候选记忆：${c.topic}`);
            await refreshEvolvedCandidates();
          } catch (err) {
            showToast(`回滚失败: ${err.message}`, true);
            rollbackBtn.disabled = false;
          }
        });

        box.appendChild(
          el("article", { className: "evolve-candidate-card" }, [
            el("div", { className: "card-head-inline" }, [
              el("strong", { className: "truncate", text: c.topic || c.candidate_id }),
              el("span", { className: `badge ${badge.cls}`, text: badge.text }),
            ]),
            el("div", { className: "evolve-candidate-lesson", text: preview }),
            el("div", { className: "evolve-candidate-meta mono" }, [
              el("span", { text: `置信度 ${pct}%` }),
              el("span", { text: `证据 ${evCount}` }),
              el("span", { text: `id=${shortHash(c.candidate_id)}` }),
            ]),
            diagNode,
            el("div", { className: "evolve-candidate-actions" }, [
              gateBtn,
              promoteBtn,
              rollbackBtn,
            ]),
          ])
        );
      }
    } catch (err) {
      box.replaceChildren(
        el("div", { className: "empty-hint", text: `加载候选记忆失败: ${err.message}` })
      );
    }
  }

  async function runSessionReflection() {
    if (!state.activeSessionId) return;
    const btn = $("btn-run-reflect");
    if (btn) btn.disabled = true;
    try {
      const report = await API.reflectSession(state.activeSessionId, {});
      const count = Array.isArray(report && report.candidates) ? report.candidates.length : 0;
      showToast(`反思完成：提取 ${count} 条候选教训`);
      await refreshEvolvedCandidates();
    } catch (err) {
      showToast(`运行反思失败: ${err.message}`, true);
    } finally {
      if (btn) btn.disabled = false;
    }
  }

  Object.assign(UI, {
    setDrawerView,
    setInspectorOpen,
    refreshEngine,
    refreshHealthySlots,
    renderHealthySlots,
    refreshLatestRace,
    renderRaceReport,
    previewRaceWinnerApply,
    confirmRaceWinnerApply,
    refreshLspStatus,
    refreshModelTier,
    refreshEvolvedCandidates,
    runSessionReflection,
    refreshAnnotations,
    renderAnnotations,
    refreshSwarmProjection,
    renderSwarmProjection,
    refreshToolsOverview,
    extensionHealthMeta,
    mcpStatusMeta,
    refreshExtensions,
    installSampleExtension,
    syncToolFormFields,
    matchesProvenanceFilter,
    renderUsageFilterBar,
    renderUsageCallsList,
    setUsageProvenanceFilter,
    refreshUsageCalls,
    refreshCheckpoints,
    parseRuleListInput,
    renderConfigAndSandbox,
    renderSkillsAndCommands,
    populatePermissionRulesForm,
    renderBgProcesses,
    refreshHarnessPanel,
    renderRecallHits,
    runExportAudit,
  });
})();
