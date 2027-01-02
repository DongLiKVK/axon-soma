(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { el, $ } = UI;

  const CONTROL_LABELS = {
    accepted: "已受理", plan_previewed: "已预览计划", queued_local: "本地排队",
    claimed: "已认领", dispatch_unknown: "派发未知", running: "运行中",
    completed_unverified: "执行完成待核验", candidate_pending_check: "候选待检",
    awaiting_preaccept: "待预验收", awaiting_independent_review: "待独立复核",
    awaiting_master_decision: "待主控决策", remediating: "返修中",
    paused_reconciliation: "暂停待对账", stopped: "已停止", blocked: "受阻",
  };
  const EXEC_LABELS = {
    idle: "空闲", queued_local: "本地排队", dispatch_unknown: "派发未知",
    running: "运行中", execution_terminal: "执行终态", stopped: "已停止", failed: "失败",
  };
  const REVIEW_LABELS = {
    not_started: "未开始", candidate_unbound: "候选未绑定", preaccept_pending: "待预验收",
    preaccept_insufficient_evidence: "预验收证据不足", preaccept_remediation_recommended: "建议返修",
    awaiting_independent_review: "待独立复核", independent_approved: "独立复核通过",
    independent_rejected: "独立复核驳回", invalidated_by_candidate_change: "候选变更已失效",
  };
  const DECISION_LABELS = {
    pending: "待定", awaiting_master_decision: "待主控决策", blocked: "受阻", user_stopped: "用户已停止",
  };
  const SOURCE_LABELS = {
    external: { text: "external · 外部收件", cls: "badge-amber" },
    fixture: { text: "fixture · 本地夹具", cls: "badge-subtle" },
    synoe_live: { text: "synoe_live · 实机", cls: "badge-cyan" },
  };

  const state = {
    mounted: false,
    busy: false,
    busyRunIds: new Set(),
    status: null,
    runs: [],
    notifications: [],
    eventsByRun: new Map(),
    intakeDraft: {
      project: "Soma", goal_id: "", run_id: "", baseline_commit: "", scope_ref: "",
      max_total_tokens: "", max_cost_micros: "", expires_at_sec: "",
      goal_summary: "", acceptance_lines: "",
    },
  };
  const refs = {};

  const api = () => window.SomaAPI || null;
  const toast = (msg, isErr) => { if (typeof UI.showToast === "function") UI.showToast(msg, Boolean(isErr)); };
  const clearNode = (node) => { while (node && node.firstChild) node.removeChild(node.firstChild); };
  const runBinding = (run) => (run && run.binding) || {};
  const runKey = (run) => String((run && (run.run_id || (run.binding && run.binding.run_id))) || "");

  function safeEnumLabel(table, raw) {
    if (!raw) return "—";
    const key = String(raw).trim().toLowerCase().replace(/[^a-z0-9_]/g, "_");
    return Object.prototype.hasOwnProperty.call(table, key) ? table[key] : "未知状态";
  }

  function fmtOptNum(val, unit) {
    if (val === null || val === undefined || val === "") return "未知";
    const n = Number(val);
    return Number.isFinite(n) ? (unit ? `${n} ${unit}` : String(n)) : "未知";
  }

  function fmtSha(sha) {
    if (!sha) return "未绑定";
    const s = String(sha);
    return s.length > 16 ? `${s.slice(0, 10)}…${s.slice(-6)}` : s;
  }

  function fmtList(items, fallback) {
    return Array.isArray(items) && items.length > 0 ? items.map(String).join("；") : (fallback || "无");
  }

  function parseOptionalInt(raw) {
    const t = String(raw || "").trim();
    if (!t) return null;
    const n = Number(t);
    return Number.isFinite(n) && n >= 0 ? Math.floor(n) : null;
  }

  function setMsg(errText, noticeText) {
    if (!refs.msgBar) return;
    if (errText) { refs.msgBar.className = "synoe-error-bar"; refs.msgBar.textContent = String(errText); }
    else if (noticeText) { refs.msgBar.className = "synoe-policy-note"; refs.msgBar.textContent = String(noticeText); }
    else { refs.msgBar.className = "synoe-error-bar is-hidden"; refs.msgBar.textContent = ""; }
  }

  function mkBtn(text, cls, handler, id, disabled) {
    const props = { type: "button", className: `btn ${cls} btn-xs`, text, disabled: Boolean(disabled) };
    if (id) props.id = id;
    const btn = el("button", props);
    btn.addEventListener("click", handler);
    return btn;
  }

  function renderHeader() {
    clearNode(refs.headerWrap);
    const st = state.status || {};
    const rtNote = st.realtime_notifications_supported === true ? "已报告支持实时通知" : "不支持实时通知/离线推送";
    const badges = [
      el("span", { id: "synoe-master-delivery-badge", className: "badge badge-amber", text: `补读模式（下次打开补读）· ${rtNote}` }),
    ];
    const qCount = Number(st.quarantined_inbox_count || 0);
    if (qCount > 0) badges.push(el("span", { id: "synoe-master-quarantine-badge", className: "badge badge-rose", text: `隔离收件: ${qCount}` }));
    refs.headerWrap.appendChild(el("div", { className: "synoe-master-head" }, [
      el("div", { className: "synoe-master-head-left" }, [el("h2", { text: "Synoe 05 主控宿主" }), ...badges]),
      el("div", { className: "synoe-master-head-actions" }, [
        mkBtn("拉取外部收件", "btn-secondary", handlePollInbox, "btn-synoe-master-poll-inbox", state.busy),
        mkBtn("刷新主控", "btn-secondary", () => refreshSynoeMaster(), "btn-synoe-master-refresh", state.busy),
      ]),
    ]));
  }

  function renderRecoveryBanner() {
    clearNode(refs.recoveryBox);
    if (!(state.status && state.status.reopen_readonly)) {
      refs.recoveryBox.className = "synoe-recovery-banner is-hidden";
      return;
    }
    refs.recoveryBox.className = "synoe-recovery-banner";
    const whoInput = el("input", {
      type: "text", id: "synoe-master-recovery-by", className: "synoe-recovery-input",
      value: "desktop-operator", placeholder: "确认人", "aria-label": "主控重开确认人",
    });
    const noteInput = el("input", {
      type: "text", id: "synoe-master-recovery-note", className: "synoe-recovery-input",
      placeholder: "只读核验备注（可选）", "aria-label": "主控重开核验备注",
    });
    const btn = mkBtn("确认解除只读", "btn-primary", async () => {
      const a = api();
      if (!a || !a.confirmSynoeMasterRecovery) return;
      const confirmedBy = whoInput.value.trim() || "desktop-operator";
      state.busy = true;
      renderHeader();
      try {
        await a.confirmSynoeMasterRecovery({
          confirmed_by: confirmedBy,
          note: noteInput.value.trim() || undefined,
        });
        setMsg("", `主控已确认重开（${confirmedBy}），已解除只读保护。`);
        toast("主控重开只读已确认");
        await refreshSynoeMaster();
      } catch (err) {
        setMsg(`主控恢复确认失败: ${err.message}`, "");
        toast(`恢复确认失败: ${err.message}`, true);
      } finally {
        state.busy = false;
        renderHeader();
      }
    }, "btn-synoe-master-recovery-confirm", state.busy);

    refs.recoveryBox.appendChild(el("div", { className: "synoe-recovery-head" }, [
      el("h3", { className: "synoe-recovery-title", text: "宿主重开只读保护（需人工确认）" }),
      el("span", { className: "badge badge-amber", text: "reopen_readonly" }),
    ]));
    refs.recoveryBox.appendChild(el("p", {
      className: "synoe-recovery-desc",
      text: "检测到重启或未核验状态，主控禁止自动派发与恢复；请核对在途记录与凭据后确认。",
    }));
    refs.recoveryBox.appendChild(el("div", { className: "synoe-recovery-actions" }, [whoInput, noteInput, btn]));
  }

  function renderCapabilities() {
    clearNode(refs.capsWrap);
    const st = state.status || {};
    const connected = Array.isArray(st.connected_services) ? st.connected_services : (Array.isArray(st.services) ? st.services : []);
    const missing = Array.isArray(st.missing_integrations) ? st.missing_integrations : (Array.isArray(st.missing_services) ? st.missing_services : []);
    const cursors = st.inbox_cursors && typeof st.inbox_cursors === "object" && !Array.isArray(st.inbox_cursors) ? Object.entries(st.inbox_cursors) : [];
    if (connected.length === 0 && missing.length === 0 && cursors.length === 0) {
      refs.capsWrap.appendChild(el("span", { className: "synoe-master-cap-chip", text: "服务能力: 待后端回报" }));
      return;
    }
    for (const svc of connected) {
      const name = typeof svc === "string" ? svc : ((svc && svc.name) || "service");
      refs.capsWrap.appendChild(el("span", { className: "synoe-master-cap-chip is-connected", text: `已接入: ${name}` }));
    }
    for (const miss of missing) {
      const label = typeof miss === "string" ? miss : ((miss && (miss.service || miss.capability || miss.name)) || "unknown");
      const reason = miss && typeof miss === "object" && miss.reason ? ` (${miss.reason})` : "";
      refs.capsWrap.appendChild(el("span", { className: "synoe-master-cap-chip is-missing", text: `缺失: ${label}${reason}` }));
    }
    for (const [proj, cur] of cursors) {
      refs.capsWrap.appendChild(el("span", { className: "synoe-master-cap-chip", text: `游标 ${proj}: ${cur}` }));
    }
  }

  function fieldEl(id, label, placeholder, draftKey, cls, multiline) {
    const attrs = { id, placeholder, value: state.intakeDraft[draftKey] || "", "aria-label": label };
    const input = multiline ? el("textarea", Object.assign(attrs, { rows: 2 })) : el("input", Object.assign(attrs, { type: "text" }));
    input.addEventListener("input", () => { state.intakeDraft[draftKey] = input.value; });
    return el("div", { className: `synoe-master-field ${cls || ""}`.trim() }, [el("label", { for: id, text: label }), input]);
  }

  function renderIntakeForm() {
    if (refs.intakeBuilt) return;
    refs.intakeBuilt = true;
    const grid = el("div", { className: "synoe-master-intake-grid" }, [
      fieldEl("sm-project", "项目 (project)", "Soma", "project"),
      fieldEl("sm-goal-id", "目标 ID (goal_id)", "goal-demo-01", "goal_id"),
      fieldEl("sm-run-id", "运行 ID (run_id)", "留空自动生成 run_...", "run_id"),
      fieldEl("sm-baseline", "基线提交 (baseline_commit)", "HEAD / commit sha", "baseline_commit"),
      fieldEl("sm-scope-ref", "范围引用 (scope_ref)", "host-locked ref", "scope_ref"),
      fieldEl("sm-max-tokens", "Token 上限", "留空表示未知", "max_total_tokens"),
      fieldEl("sm-max-cost", "成本上限 (micros)", "留空表示未知", "max_cost_micros"),
      fieldEl("sm-expires", "过期时间 (unix sec)", "留空默认 +24h", "expires_at_sec"),
      fieldEl("sm-summary", "目标摘要 (goal_summary)", "描述单目标验收意图", "goal_summary", "is-full"),
      fieldEl("sm-criteria", "验收准则（每行一条）", "每行填写一条可验证验收标准", "acceptance_lines", "is-full", true),
    ]);
    const submitBtn = el("button", { type: "submit", id: "btn-synoe-master-intake", className: "btn btn-primary btn-xs", text: "受理目标" });
    const form = el("form", { id: "synoe-master-intake-form", className: "synoe-list" }, [
      grid,
      el("div", { className: "synoe-master-actions" }, [
        submitBtn,
        el("span", { className: "synoe-section-meta", text: "说明：留空预算不会伪造为 0，后端将标记未知成本阻断。" }),
      ]),
    ]);
    form.addEventListener("submit", async (ev) => {
      ev.preventDefault();
      const a = api();
      if (!a || !a.intakeSynoeMasterGoal) return;
      const d = state.intakeDraft;
      const slug = d.goal_id.trim().replace(/[^A-Za-z0-9_-]/g, "_").slice(0, 32) || "demo";
      const runId = d.run_id.trim() || `run_${slug}_${Date.now().toString(36)}`;
      const criteria = String(d.acceptance_lines || "").split(/\r?\n/).map((s) => s.trim()).filter(Boolean);
      const maxTok = parseOptionalInt(d.max_total_tokens);
      const maxCost = parseOptionalInt(d.max_cost_micros);
      const expInput = parseOptionalInt(d.expires_at_sec);
      const expiresAt = expInput !== null && expInput > 0 ? expInput : Math.floor(Date.now() / 1000) + 86400;
      const payload = {
        project: d.project.trim(), goal_id: d.goal_id.trim(), run_id: runId,
        baseline_commit: d.baseline_commit.trim(), source: "synoe_live",
        goal_summary: d.goal_summary.trim(), acceptance_criteria: criteria,
        budget: {
          max_total_tokens: maxTok, max_cost_micros: maxCost, max_remediations: 2,
          expires_at_sec: expiresAt, free_pool_only: true, unknown_cost_present: maxTok === null,
          spent_tokens: 0, spent_cost_micros: 0, reserved_tokens: 0,
          unknown_items: maxTok === null ? ["max_total_tokens_unspecified"] : [],
        },
        worktree_isolated: true,
      };
      if (!payload.project || !payload.goal_id) {
        setMsg("请填写 project 与 goal_id 后再受理目标。", "");
        return;
      }
      submitBtn.disabled = true;
      try {
        const res = await a.intakeSynoeMasterGoal(payload);
        const rid = runKey(res) || runKey(res && res.run) || payload.goal_id;
        setMsg("", `目标已受理: ${rid}`);
        toast(`目标已受理: ${rid}`);
        await refreshSynoeMaster();
      } catch (err) {
        setMsg(`受理目标失败: ${err.message}`, "");
        toast(`受理失败: ${err.message}`, true);
      } finally {
        submitBtn.disabled = false;
      }
    });
    refs.intakeWrap.appendChild(el("details", { className: "ws-fold-details", open: "" }, [
      el("summary", { text: "目标受理表单 (Intake)" }),
      form,
    ]));
  }

  async function runAction(runId, label, fn) {
    if (!runId || state.busyRunIds.has(runId)) return;
    state.busyRunIds.add(runId);
    renderRuns();
    try {
      await fn();
      setMsg("", `${runId} · ${label}已完成`);
      toast(`${label}完成: ${runId}`);
      await refreshSynoeMaster();
    } catch (err) {
      setMsg(`${runId} · ${label}失败: ${err.message}`, "");
      toast(`${label}失败: ${err.message}`, true);
    } finally {
      state.busyRunIds.delete(runId);
      renderRuns();
    }
  }

  async function handlePollInbox() {
    const a = api();
    if (!a || !a.pollSynoeMasterInbox) return;
    state.busy = true;
    renderHeader();
    try {
      const res = await a.pollSynoeMasterInbox({ limit: 50 });
      const count = res && res.items_received !== undefined ? Number(res.items_received)
        : (Array.isArray(res && res.items) ? res.items.length : Number((res && res.ingested_count) || 0));
      setMsg("", `外部收件补读完成：本次处理 ${count} 条。`);
      toast(`外部收件补读完成 (${count})`);
      await refreshSynoeMaster();
    } catch (err) {
      setMsg(`拉取外部收件失败: ${err.message}`, "");
      toast(`拉取收件失败: ${err.message}`, true);
    } finally {
      state.busy = false;
      renderHeader();
    }
  }

  function renderDecisionPacket(packet) {
    if (!packet || typeof packet !== "object") return null;
    const cleanText = packet.main_repo_clean === true ? "干净" : packet.main_repo_clean === false ? "有改动" : "未知";
    const costText = (packet.known_cost_tokens !== undefined || packet.known_cost_micros !== undefined)
      ? `${fmtOptNum(packet.known_cost_tokens, "tokens")} / ${fmtOptNum(packet.known_cost_micros, "micros")}`
      : (packet.known_cost ? JSON.stringify(packet.known_cost) : "未知");
    return el("div", { className: "synoe-master-packet" }, [
      el("div", { className: "synoe-task-top" }, [
        el("strong", { text: "主控决策包" }),
        el("span", { className: "badge badge-rose", text: "禁止自动合入" }),
      ]),
      el("div", { text: `差异摘要: ${packet.diff_summary || "暂无"}` }),
      el("div", { text: `主仓库状态: ${cleanText} · 回滚引用: ${packet.rollback_ref || "无"}` }),
      el("div", { text: `未验证边界: ${fmtList(packet.unverified_boundaries, "无")}` }),
      el("div", { text: `成本: ${costText} · 未知项: ${fmtList(packet.unknown_cost_items, "无")}` }),
      el("div", { text: `缺失接入: ${fmtList(packet.missing_integrations, "无")}` }),
    ]);
  }

  function stateCell(label, table, raw) {
    return el("div", { className: "synoe-master-state-cell" }, [
      el("span", { className: "synoe-master-state-label", text: label }),
      el("span", { className: "synoe-master-state-val", text: safeEnumLabel(table, raw) }),
    ]);
  }

  function buildSubmitPayload(run, mode) {
    const b = runBinding(run);
    const scope = state.intakeDraft.scope_ref.trim() || "soma_default";
    const criteria = Array.isArray(run.acceptance_criteria) && run.acceptance_criteria.length > 0 ? run.acceptance_criteria : ["verify target output"];
    const p = {
      mode, project: b.project || "Soma", goal_id: b.goal_id || "goal_default",
      idempotency_key: `${b.run_id || "run"}-${b.attempt_id || "att_01"}-e${b.epoch ?? 1}`,
      goal: run.goal_summary || b.goal_id || "synoe master goal",
      acceptance_criteria: criteria, context_ids: [scope], write_ids: [],
      expected_head: String(b.baseline_commit || "").trim(),
    };
    const maxTok = run.budget && run.budget.max_total_tokens;
    if (typeof maxTok === "number" && maxTok > 0) p.max_total_tokens = maxTok;
    return p;
  }

  function buildPlanPreviewPayload(run) {
    const b = runBinding(run);
    const scope = state.intakeDraft.scope_ref.trim() || "soma_default";
    return {
      source_ref: "ui_source", scope_ref: scope, budget_ref: "budget_default",
      pool_ref: "free_pool", cohort_ref: "cohort_default", model_lock: null,
      query: run.goal_summary || b.goal_id || runKey(run),
      submit_preview: buildSubmitPayload(run, "preview"),
    };
  }

  function buildSubmitAndDispatchPayload(run) {
    const b = runBinding(run);
    const criteria = Array.isArray(run.acceptance_criteria) && run.acceptance_criteria.length > 0 ? run.acceptance_criteria : ["verify target output"];
    const maxTok = run.budget && typeof run.budget.max_total_tokens === "number" && run.budget.max_total_tokens > 0 ? run.budget.max_total_tokens : 0;
    return {
      submit_commit: buildSubmitPayload(run, "commit"), policy_ref: "policy_default",
      axon_phase_intent: {
        mode: "plan", goal: run.goal_summary || b.goal_id || "synoe master goal",
        acceptanceCriteria: criteria, contextFiles: [], writableFiles: [],
        maxCostTier: "free_pool", isolation: "worktree",
        hardBudget: { maxTotalTokens: maxTok }, stopConditions: ["budget_exhausted", "revoked"],
        forbidRecursion: true,
      },
      estimated_tokens: 0,
    };
  }

  function buildPreacceptPayload() {
    const scope = state.intakeDraft.scope_ref.trim() || "soma_default";
    return {
      manifest_ref: "manifest_ref_default", criteria_ref: "criteria_ref_default",
      evidence_refs: ["evidence_ref_default"], previous_findings_ref: null,
      plan_ref: "plan_ref_default", findings_ref: "findings_ref_default",
      history_ref: null, scope_ref: scope, budget_ref: "budget_ref_default",
    };
  }

  function renderRuns() {
    clearNode(refs.runsWrap);
    refs.runsMeta.textContent = `${state.runs.length} 条运行`;
    if (state.runs.length === 0) {
      refs.runsWrap.appendChild(el("div", { className: "empty-hint", text: "暂无主控运行记录。" }));
      return;
    }
    const a = api();
    for (const run of state.runs) {
      const rid = runKey(run);
      const b = runBinding(run);
      const busy = state.busyRunIds.has(rid);
      const srcKey = String(run.source || "synoe_live").toLowerCase();
      const srcInfo = SOURCE_LABELS[srcKey] || { text: srcKey, cls: "badge-subtle" };
      const budget = run.budget || {};
      const unknownCost = Boolean(budget.unknown_cost_present || (Array.isArray(budget.unknown_items) && budget.unknown_items.length > 0));

      const cardChildren = [
        el("div", { className: "synoe-task-top" }, [
          el("span", { className: "synoe-task-title", text: `${b.goal_id || rid} · ${rid}` }),
          el("div", { className: "synoe-master-badges" }, [
            el("span", { className: `badge ${srcInfo.cls}`, text: srcInfo.text }),
            el("span", { className: `badge ${unknownCost ? "badge-rose" : "badge-emerald"}`, text: unknownCost ? "未知成本" : "成本已知" }),
          ]),
        ]),
        el("div", {
          className: "synoe-task-meta",
          text: `项目 ${b.project || "—"} · attempt ${b.attempt_id || "—"} · epoch ${b.epoch ?? "—"} · 候选 ${fmtSha(b.candidate_sha256)}`,
        }),
        el("div", {
          className: "synoe-task-meta",
          text: `预算: tokens ${fmtOptNum(budget.spent_tokens)}/${fmtOptNum(budget.max_total_tokens)} · cost ${fmtOptNum(budget.spent_cost_micros)}/${fmtOptNum(budget.max_cost_micros)} micros · 返修上限 ${budget.max_remediations ?? 2}`,
        }),
        el("div", { className: "synoe-master-state-grid" }, [
          stateCell("控制", CONTROL_LABELS, run.control_state),
          stateCell("执行", EXEC_LABELS, run.execution_state),
          stateCell("复核", REVIEW_LABELS, run.review_state),
          stateCell("决策", DECISION_LABELS, run.decision_state),
        ]),
        el("div", { className: "synoe-master-actions" }, [
          mkBtn("预览计划", "btn-secondary", () => runAction(rid, "预览计划", () => a.previewSynoeMasterPlan(rid, buildPlanPreviewPayload(run))), null, busy),
          mkBtn("受控提交", "btn-primary", () => runAction(rid, "受控提交", () => a.submitSynoeMasterRun(rid, buildSubmitAndDispatchPayload(run))), null, busy),
          mkBtn("补读事件", "btn-secondary", () => runAction(rid, "补读事件", async () => {
            await a.pollSynoeMasterRun(rid, {});
            const evRes = await a.getSynoeMasterEvents(rid, 0);
            state.eventsByRun.set(rid, Array.isArray(evRes && evRes.events) ? evRes.events : []);
          }), null, busy),
          mkBtn("预验收", "btn-secondary", () => runAction(rid, "预验收", () => a.preacceptSynoeMasterRun(rid, buildPreacceptPayload())), null, busy),
          mkBtn("撤权", "btn-ghost", () => runAction(rid, "撤权", () => a.revokeSynoeMasterRun(rid, { reason: "desktop_operator_revoke" })), null, busy),
        ]),
      ];

      const openQs = Array.isArray(run.open_questions) ? run.open_questions
        : (run.latest_plan && Array.isArray(run.latest_plan.open_questions) ? run.latest_plan.open_questions
          : (run.plan && Array.isArray(run.plan.open_questions) ? run.plan.open_questions : []));
      if (openQs.length > 0) {
        cardChildren.push(el("div", { className: "synoe-block-reason", text: `待确认问题 (open_questions): ${fmtList(openQs)}` }));
      }
      if (run.blocked_reason) {
        cardChildren.push(el("div", { className: "synoe-block-reason", text: `阻塞原因: ${run.blocked_reason}` }));
      }
      const orders = Array.isArray(run.remediation_orders) ? run.remediation_orders : [];
      if (orders.length > 0) {
        const lines = orders.map((o) => (typeof o === "string" ? o : `${o.order_id || o.id || "order"}: ${o.reason || o.summary || "待本地返修"}${o.waiting_for_external ? " [待外部]" : ""}`));
        cardChildren.push(el("div", { className: "synoe-policy-note", text: `本地返修单: ${fmtList(lines)}` }));
      }
      const packetNode = renderDecisionPacket(run.decision_packet);
      if (packetNode) cardChildren.push(packetNode);
      const evs = state.eventsByRun.get(rid);
      if (Array.isArray(evs) && evs.length > 0) {
        cardChildren.push(el("div", { className: "synoe-digest-line", text: `最近补读事件: ${evs.length} 条 (末条 seq=${evs[evs.length - 1].seq ?? "—"})` }));
      }
      refs.runsWrap.appendChild(el("article", { className: "synoe-master-run-card", "data-run-id": rid }, cardChildren));
    }
  }

  function renderNotifications() {
    clearNode(refs.notifsWrap);
    const seen = new Set();
    const deduped = [];
    for (const n of state.notifications) {
      if (!n || typeof n !== "object") continue;
      const nRunId = n.run_id || (n.binding && n.binding.run_id) || "";
      const key = n.notification_id || n.dedup_key || n.dedupe_key || `${nRunId}|${n.candidate_sha256 || ""}|${n.kind || ""}|${n.event_id || ""}`;
      if (seen.has(key)) continue;
      seen.add(key);
      deduped.push(n);
    }
    refs.notifsMeta.textContent = `${deduped.length} 条（已去重）`;
    if (deduped.length === 0) {
      refs.notifsWrap.appendChild(el("div", { className: "empty-hint", text: "暂无通知记录。" }));
      return;
    }
    const stageMap = {
      received: ["已收件", "badge-subtle"],
      needs_evidence: ["待补证", "badge-rose"],
      checked: ["已核查", "badge-cyan"],
      awaiting_independent_review: ["待独验", "badge-amber"],
      independent_verdict_present: ["有独立凭据", "badge-emerald"],
    };
    for (const n of deduped) {
      const nRunId = n.run_id || (n.binding && n.binding.run_id) || "—";
      const s = n.review_stage && Object.prototype.hasOwnProperty.call(stageMap, n.review_stage) ? stageMap[n.review_stage] : ["待核实", "badge-subtle"];
      const gaps = Array.isArray(n.evidence_gaps) && n.evidence_gaps.length > 0 ? n.evidence_gaps : n.missing_evidence;
      const refText = n.review_ref ? ` · 复核引用: ${n.review_ref}` : "";
      refs.notifsWrap.appendChild(el("div", { className: "synoe-master-notif-row" }, [
        el("div", { className: "synoe-task-top" }, [
          el("span", { className: "synoe-task-title", text: n.title || n.kind || "主控通知" }),
          el("div", { className: "synoe-master-badges" }, [el("span", { className: `badge ${s[1]}`, text: s[0] }), el("span", { className: "badge badge-subtle", text: nRunId })]),
        ]),
        el("div", { className: "synoe-digest-line", text: `候选: ${fmtSha(n.candidate_sha256)} · 差异: ${n.diff_summary || "暂无"}${refText}` }),
        el("div", { text: `缺失证据: ${fmtList(gaps, "无")} · 下一步: ${n.next_step || "待人工核验"}` }),
      ]));
    }
  }

  function ensureMounted() {
    const mount = $("synoe-master-host-section");
    if (!mount) return false;
    if (state.mounted && mount.contains(refs.root)) return true;
    clearNode(mount);
    refs.headerWrap = el("div");
    refs.msgBar = el("div", { className: "synoe-error-bar is-hidden", role: "alert" });
    refs.recoveryBox = el("div", { className: "synoe-recovery-banner is-hidden" });
    refs.capsWrap = el("div", { className: "synoe-master-caps" });
    refs.intakeWrap = el("div");
    refs.intakeBuilt = false;
    refs.runsMeta = el("span", { className: "synoe-section-meta", text: "0 条运行" });
    refs.runsWrap = el("div", { id: "synoe-master-runs-list", className: "synoe-list" });
    refs.notifsMeta = el("span", { className: "synoe-section-meta", text: "0 条（已去重）" });
    refs.notifsWrap = el("div", { id: "synoe-master-notifications-list", className: "synoe-list" });
    refs.root = el("div", { className: "synoe-list" }, [
      refs.headerWrap, refs.msgBar, refs.recoveryBox, refs.capsWrap, refs.intakeWrap,
      el("div", { className: "synoe-section-head" }, [el("h3", { text: "运行列表" }), refs.runsMeta]), refs.runsWrap,
      el("div", { className: "synoe-section-head" }, [el("h3", { text: "通知（下次打开补读）" }), refs.notifsMeta]), refs.notifsWrap,
    ]);
    mount.appendChild(refs.root);
    state.mounted = true;
    renderHeader(); renderRecoveryBanner(); renderCapabilities(); renderIntakeForm(); renderRuns(); renderNotifications();
    return true;
  }

  async function refreshSynoeMaster() {
    if (!ensureMounted()) return;
    const a = api();
    if (!a || !a.getSynoeMasterStatus) return;
    try {
      const [status, runsRes, notifRes] = await Promise.all([
        a.getSynoeMasterStatus(), a.listSynoeMasterRuns(), a.listSynoeMasterNotifications(),
      ]);
      state.status = status || {};
      state.runs = Array.isArray(runsRes) ? runsRes : (Array.isArray(runsRes && runsRes.runs) ? runsRes.runs : []);
      state.notifications = Array.isArray(notifRes) ? notifRes : (Array.isArray(notifRes && notifRes.notifications) ? notifRes.notifications : []);
      renderHeader(); renderRecoveryBanner(); renderCapabilities(); renderRuns(); renderNotifications();
    } catch (err) {
      setMsg(`加载主控宿主状态失败: ${err.message}`, "");
    }
  }

  Object.assign(UI, { refreshSynoeMaster });
})();
