(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { API, ALLOWED_IMAGE_TYPES, state, el, $, showToast, buildCodeBlock } = UI;

  function countVisibleSessionApprovals() {
    const activeSid = state.activeSessionId ? String(state.activeSessionId).trim() : "";
    let count = 0;
    for (const appr of state.pendingApprovals.values()) {
      if (!appr || !appr.session_id || !activeSid || String(appr.session_id).trim() === activeSid) {
        count += 1;
      }
    }
    return count;
  }

  function updateApprovalsBadge() {
    const count = countVisibleSessionApprovals();
    const badge = $("ribbon-approvals");
    if (badge) {
      badge.textContent = String(count);
      badge.className = count > 0 ? "icon-dot" : "icon-dot is-hidden";
    }
    const bar = $("pending-approval-bar");
    const barLabel = $("pending-approval-label");
    if (bar) {
      bar.classList.toggle("is-hidden", count === 0);
    }
    if (barLabel) {
      barLabel.textContent = `有 ${count} 项操作等待确认 · 点击定位 (Alt+Y 批准 / Alt+N 拒绝)`;
    }
    if (typeof UI.refreshCompanionWaiting === "function") {
      UI.refreshCompanionWaiting();
    }
  }

  function scrollToLatestApproval() {
    let lastId = null;
    for (const id of state.pendingApprovals.keys()) lastId = id;
    if (!lastId) return false;
    const rec = state.approvalCards.get(lastId);
    if (!rec || !rec.card) return false;
    rec.card.scrollIntoView({ behavior: "smooth", block: "center" });
    rec.card.classList.add("is-hotkey-target");
    return true;
  }

  function truncateApprovalText(text, maxLen = 72) {
    const clean = String(text || "").replace(/\s+/g, " ").trim();
    if (clean.length <= maxLen) return clean;
    return `${clean.slice(0, maxLen)}…`;
  }

  function safeFormatApprovalJson(value) {
    if (value === undefined) return "";
    try {
      return JSON.stringify(value, null, 2);
    } catch {
      return String(value);
    }
  }

  function friendlyApprovalTitle(approval) {
    const tool = approval.call.tool_name;
    const args = approval.call.arguments || {};
    if (tool === "write_file" && args.path) return `需要你确认：准备修改 ${args.path}`;
    if (tool === "run_command") {
      const cmd = String(args.command || args.cmd || "").trim();
      return cmd
        ? `需要你确认：准备运行命令 ${truncateApprovalText(cmd, 60)}`
        : "需要你确认：准备运行命令";
    }
    if (typeof tool === "string" && tool.startsWith("ext.")) {
      return `需要你确认：外部工具 ${tool}`;
    }
    return `需要你确认：${tool}`;
  }

  function syncApprovalHotkeyTarget() {
    let lastId = null;
    for (const id of state.pendingApprovals.keys()) lastId = id;
    for (const [id, rec] of state.approvalCards.entries()) {
      if (rec && rec.card) {
        rec.card.classList.toggle("is-hotkey-target", id === lastId);
      }
    }
  }

  function resolveActiveApprovalByHotkey(approved) {
    const activeSid = state.activeSessionId ? String(state.activeSessionId).trim() : "";
    let targetId = null;
    for (const [id, appr] of state.pendingApprovals.entries()) {
      if (!appr || !appr.session_id || !activeSid || String(appr.session_id).trim() === activeSid) {
        targetId = id;
      }
    }
    if (!targetId) return false;
    const rec = state.approvalCards.get(targetId);
    if (!rec || typeof rec.resolve !== "function") return false;
    rec.resolve(Boolean(approved), "once");
    return true;
  }

  const APPROVAL_SCOPE_LABELS = {
    once: "允许一次",
    session: "本会话允许",
    always: "永久规则",
    always_rule: "永久规则",
  };

  const SHELL_META_RE = /[|&;><`$\n\r\0]/;
  const DANGEROUS_RULE_EXECUTABLES = new Set([
    "rm",
    "del",
    "erase",
    "rmdir",
    "rd",
    "sudo",
    "su",
    "doas",
    "chmod",
    "chown",
    "mkfs",
    "dd",
    "fdisk",
    "parted",
    "format",
    "shutdown",
    "reboot",
    "curl",
    "wget",
    "iwr",
    "irm",
    "invoke-webrequest",
    "invoke-restmethod",
    "ssh",
    "scp",
    "bash",
    "sh",
    "zsh",
    "dash",
    "cmd",
    "cmd.exe",
    "pwsh",
    "pwsh.exe",
    "powershell",
    "powershell.exe",
    "eval",
    "exec",
    "python",
    "python3",
    "node",
    "perl",
    "ruby",
  ]);
  const MUTATING_GIT_SUBCOMMANDS = new Set(["push", "reset", "clean", "rebase"]);

  function localizeApprovalRuleReason(rawMsg) {
    const raw = String(rawMsg || "").trim();
    const lower = raw.toLowerCase();
    if (lower.includes("chained or shell-interpolated command")) {
      return "含管道、串接或变量替换的复合命令无法保存为复用规则";
    }
    if (lower.includes("cannot derive approval rule from empty command")) {
      return "空命令无法保存为复用规则";
    }
    if (lower.includes("refusing to persist approval rule for unsafe command")) {
      return "命中沙箱高危命令策略，无法保存为复用规则";
    }
    if (lower.includes("broad or dangerous command rule")) {
      return "高危或通用解释器/Shell 命令无法保存为复用规则";
    }
    if (lower.includes("mutating git subcommand")) {
      return "会改写仓库状态的 Git 子命令无法保存为复用规则";
    }
    if (
      lower.includes("wildcard command rule") ||
      lower.includes("wildcard tool rule") ||
      lower.includes("overly broad write glob")
    ) {
      return "规则范围过宽，无法保存为复用规则";
    }
    if (
      lower.includes("overlaps a deny rule") ||
      lower.includes("matching deny_write_globs")
    ) {
      return "与现有拒绝规则冲突，无法保存为复用规则";
    }
    if (lower.includes("without target path")) {
      return "缺少目标文件路径，无法保存为复用规则";
    }
    return raw.replace(/^invalid bridge request:\s*/i, "").trim();
  }

  function resolveRulePersistState(approval) {
    const blocked =
      approval && typeof approval.persist_rule_blocked_reason === "string"
        ? approval.persist_rule_blocked_reason.trim()
        : "";
    if (blocked) {
      return {
        allowed: false,
        reason: localizeApprovalRuleReason(blocked),
        preview: "",
      };
    }
    const preview =
      approval && typeof approval.persist_rule_preview === "string"
        ? approval.persist_rule_preview.trim()
        : "";
    if (preview) {
      return { allowed: true, reason: "", preview };
    }
    const call = (approval && approval.call) || {};
    const tool = call.tool_name;
    if (tool === "run_command" || tool === "start_background_command") {
      const args = call.arguments || {};
      const cmd = String(args.command || args.cmd || "").trim();
      if (!cmd) {
        return { allowed: false, reason: "空命令无法保存为复用规则", preview: "" };
      }
      if (SHELL_META_RE.test(cmd)) {
        return {
          allowed: false,
          reason: "含管道、串接或变量替换的复合命令无法保存为复用规则",
          preview: "",
        };
      }
      const tokens = cmd.split(/\s+/);
      const first = (tokens[0] || "").toLowerCase();
      if (!first || first.includes("*") || DANGEROUS_RULE_EXECUTABLES.has(first)) {
        return {
          allowed: false,
          reason: "高危或通用解释器/Shell 命令无法保存为复用规则",
          preview: "",
        };
      }
      if (first === "git") {
        const sub = (tokens[1] || "").toLowerCase();
        if (MUTATING_GIT_SUBCOMMANDS.has(sub)) {
          return {
            allowed: false,
            reason: "会改写仓库状态的 Git 子命令无法保存为复用规则",
            preview: "",
          };
        }
      }
    }
    return { allowed: true, reason: "", preview: "" };
  }

  function renderApprovalCard(approval) {
    if (!approval || state.approvalCards.has(approval.approval_id)) return;
    const activeSid = state.activeSessionId ? String(state.activeSessionId).trim() : "";
    const approvalSessionId = approval.session_id ? String(approval.session_id).trim() : activeSid;
    if (approvalSessionId && activeSid && approvalSessionId !== activeSid) return;
    const callArgs = (approval.call && approval.call.arguments) || {};
    const formattedArgs = safeFormatApprovalJson(approval.call && approval.call.arguments);
    state.hasConversation = true;
    UI.syncWelcomeVisibility();
    state.pendingApprovals.set(approval.approval_id, approval);
    updateApprovalsBadge();

    const stream = $("event-stream");
    const sbInfo = UI.formatSandboxBadge(state.sandboxProbe, state.sandboxFailClosed);
    const sandboxBadge = el("span", {
      className: `badge ${sbInfo.cls}`,
      text: sbInfo.text,
      title: sbInfo.title,
    });
    const statusBadge = el("span", { className: "badge badge-amber", text: "等待确认" });
    const body = el("div", { className: "feed-body" });
    const hint =
      approval.call.tool_name === "write_file"
        ? "以下是将要应用的改动对比，确认后才会写入文件（Alt+Y 批准 / Alt+N 拒绝）。"
        : "请确认以下操作内容是否安全，同意后才会执行（Alt+Y 批准 / Alt+N 拒绝）。";
    body.appendChild(el("p", { className: "rich-p", text: hint }));

    if (approval.unified_diff) {
      let previewMode = "split";
      const diffHost = el("div", { className: "approval-diff-host" });
      const btnSplit = el("button", { type: "button", className: "btn btn-ghost btn-xs is-active", text: "Split" });
      const btnUnified = el("button", { type: "button", className: "btn btn-ghost btn-xs", text: "Unified" });
      const renderPreview = () => {
        btnSplit.classList.toggle("is-active", previewMode === "split");
        btnUnified.classList.toggle("is-active", previewMode === "unified");
        if (typeof UI.buildSplitDiffView === "function") {
          diffHost.replaceChildren(
            UI.buildSplitDiffView(approval.unified_diff, {
              mode: previewMode,
              maxLines: 200,
            })
          );
        } else {
          diffHost.replaceChildren(buildCodeBlock("diff", approval.unified_diff));
        }
      };
      btnSplit.addEventListener("click", () => {
        previewMode = "split";
        renderPreview();
      });
      btnUnified.addEventListener("click", () => {
        previewMode = "unified";
        renderPreview();
      });
      body.appendChild(
        el("div", { className: "approval-diff-toolbar" }, [
          el("span", { className: "mono", text: "改动预览" }),
          el("div", { className: "approval-diff-switch" }, [btnSplit, btnUnified]),
        ])
      );
      body.appendChild(diffHost);
      renderPreview();
    } else if (approval.call && approval.call.tool_name === "run_command") {
      const cmdText = String(callArgs.command || callArgs.cmd || "");
      const cwdText = callArgs.cwd ? String(callArgs.cwd).trim() : "";
      if (cwdText) {
        body.appendChild(el("div", { className: "mono approval-args-cwd", text: `工作目录：${cwdText}` }));
      }
      body.appendChild(
        el("pre", { className: "mono approval-args-pre" }, [
          el("code", { text: cmdText || "(empty command)" }),
        ])
      );
    } else if (formattedArgs && formattedArgs !== "{}") {
      const summaryArgs =
        formattedArgs.length > 400
          ? `${formattedArgs.slice(0, 400)}\n…（完整参数见下方技术详情）`
          : formattedArgs;
      body.appendChild(
        el("pre", { className: "mono approval-args-pre" }, [
          el("code", { text: summaryArgs }),
        ])
      );
    }

    const approveOnceBtn = el("button", {
      type: "button",
      className: "btn btn-sm btn-approve",
      text: "允许一次 (Alt+Y)",
    });
    const approveSessionBtn = el("button", {
      type: "button",
      className: "btn btn-sm btn-approve-scope",
      text: "本会话允许",
    });
    const approveAlwaysBtn = el("button", {
      type: "button",
      className: "btn btn-sm btn-approve-scope",
      text: "永久规则",
    });
    const rejectBtn = el("button", {
      type: "button",
      className: "btn btn-sm btn-reject",
      text: "拒绝 (Alt+N)",
    });
    const ruleState = resolveRulePersistState(approval);
    let ruleNote = null;
    if (!ruleState.allowed) {
      const blockedTitle = `仅支持允许一次：${ruleState.reason}`;
      for (const btn of [approveSessionBtn, approveAlwaysBtn]) {
        btn.disabled = true;
        btn.setAttribute("aria-disabled", "true");
        btn.classList.add("is-rule-blocked");
        btn.title = blockedTitle;
      }
      ruleNote = el("div", {
        className: "approval-rule-note",
        text: `仅支持「允许一次」：${ruleState.reason}`,
      });
    } else if (ruleState.preview) {
      approveSessionBtn.title = `本会话内自动允许匹配：${ruleState.preview}`;
      approveAlwaysBtn.title = `保存为永久允许规则：${ruleState.preview}`;
    }
    const allButtons = [approveOnceBtn, approveSessionBtn, approveAlwaysBtn, rejectBtn];
    const actionableButtons = ruleState.allowed
      ? [approveOnceBtn, approveSessionBtn, approveAlwaysBtn, rejectBtn]
      : [approveOnceBtn, rejectBtn];
    const actions = el("div", { className: "approval-actions" }, allButtons);

    let resolving = false;
    const doResolve = async (approved, scope) => {
      if (resolving) return;
      const curActiveSid = state.activeSessionId ? String(state.activeSessionId).trim() : "";
      if (approvalSessionId && curActiveSid && approvalSessionId !== curActiveSid) return;
      const chosenScope = scope === "session" || scope === "always" ? scope : "once";
      if (!ruleState.allowed && chosenScope !== "once") return;
      resolving = true;
      for (const b of actionableButtons) b.disabled = true;
      try {
        const res = await API.resolveApproval(approvalSessionId, approval.approval_id, {
          approve: Boolean(approved),
          scope: chosenScope,
          reason: approved ? undefined : "已拒绝",
          timestamp_ms: Date.now(),
        });
        if (res && res.continuation) {
          showToast(approved ? "已确认执行并完成后续回复" : "已拒绝操作并同步后续回复");
        }
      } catch (err) {
        const rawErr = err && err.message ? err.message : String(err);
        showToast(`${approved ? "确认" : "拒绝"}失败: ${localizeApprovalRuleReason(rawErr)}`, true);
        resolving = false;
        for (const b of actionableButtons) b.disabled = false;
      }
    };

    approveOnceBtn.addEventListener("click", () => doResolve(true, "once"));
    approveSessionBtn.addEventListener("click", () => doResolve(true, "session"));
    approveAlwaysBtn.addEventListener("click", () => doResolve(true, "always"));
    rejectBtn.addEventListener("click", () => doResolve(false, "once"));

    const card = el("article", { className: "feed-card kind-approval" }, [
      el("div", { className: "feed-head approval-head" }, [
        el("span", { className: "feed-title", text: friendlyApprovalTitle(approval) }),
        el("div", { className: "approval-head-badges" }, [sandboxBadge, statusBadge]),
      ]),
      body,
      actions,
      ruleNote,
      el("details", { className: "tech-details" }, [
        el("summary", { text: "查看技术详情" }),
        el("div", { className: "tech-details-body" }, [
          el("span", { text: `id=${approval.approval_id}` }),
          el("span", { text: `tool=${approval.call.tool_name}` }),
          el("span", { text: sbInfo.text }),
          formattedArgs
            ? el("pre", { className: "mono approval-tech-json" }, [
                el("code", { text: formattedArgs }),
              ])
            : null,
        ]),
      ]),
    ]);
    state.approvalCards.set(approval.approval_id, {
      card,
      statusBadge,
      actions,
      ruleNote,
      resolve: doResolve,
    });
    syncApprovalHotkeyTarget();
    stream.appendChild(card);
    UI.foldOverflowCards(stream);
    UI.syncDeferredFeedCards(stream);
    UI.scrollStreamToBottom(false);
    UI.updateDomCap();
  }

  function markApprovalResolved(approvalId, approved, reason, scope) {
    state.pendingApprovals.delete(approvalId);
    updateApprovalsBadge();
    const rec = state.approvalCards.get(approvalId);
    if (!rec) {
      syncApprovalHotkeyTarget();
      return;
    }
    rec.card.classList.remove("is-hotkey-target");
    const scopeLabel = scope && APPROVAL_SCOPE_LABELS[scope] ? `（${APPROVAL_SCOPE_LABELS[scope]}）` : "";
    rec.statusBadge.textContent = approved
      ? `已允许${scopeLabel}`
      : `已拒绝${reason ? `（${reason}）` : ""}`;
    rec.statusBadge.className = approved ? "badge badge-emerald" : "badge badge-subtle";
    if (rec.actions) {
      rec.actions.remove();
      rec.actions = null;
    }
    if (rec.ruleNote) {
      rec.ruleNote.remove();
      rec.ruleNote = null;
    }
    rec.resolve = null;
    syncApprovalHotkeyTarget();
  }

  function renderPlanReviewCard(plan) {
    if (!plan || !plan.plan_id || state.planReviewCards.has(plan.plan_id)) return;
    state.hasConversation = true;
    UI.syncWelcomeVisibility();

    const stream = $("event-stream");
    const isPending = !plan.status || plan.status === "pending";
    const statusBadge = el("span", {
      className: isPending
        ? "badge badge-amber"
        : plan.status === "approved"
          ? "badge badge-emerald"
          : "badge badge-subtle",
      text: isPending ? "待审计划" : plan.status === "approved" ? "已批准" : "已驳回",
    });

    const body = el("div", { className: "feed-body" });
    if (plan.summary) {
      body.appendChild(el("p", { className: "rich-p", text: plan.summary }));
    }
    const steps = Array.isArray(plan.steps) ? plan.steps : [];
    if (steps.length) {
      body.appendChild(
        el(
          "ol",
          { className: "plan-review-steps" },
          steps.map((step) => el("li", { text: String(step) }))
        )
      );
    }
    const feedbackNode = el("div", {
      className: plan.feedback ? "plan-review-feedback" : "plan-review-feedback is-hidden",
      text: plan.feedback ? `反馈：${plan.feedback}` : "",
    });
    body.appendChild(feedbackNode);

    const approveBtn = el("button", {
      type: "button",
      className: "btn btn-sm btn-approve",
      text: "批准并执行",
    });
    const rejectBtn = el("button", {
      type: "button",
      className: "btn btn-sm btn-reject",
      text: "驳回计划",
    });
    const actions = el("div", { className: "approval-actions" }, [approveBtn, rejectBtn]);

    const doResolvePlan = async (approve) => {
      if (approveBtn.disabled || rejectBtn.disabled) return;
      approveBtn.disabled = true;
      rejectBtn.disabled = true;
      try {
        const res = await API.resolvePlanReview(state.activeSessionId, {
          approve: Boolean(approve),
          switch_to_mode: approve ? "safe_auto" : undefined,
          timestamp_ms: Date.now(),
        });
        showToast(approve ? "已批准计划并切换至执行模式" : "已驳回计划");
        markPlanReviewResolved(
          plan.plan_id,
          Boolean(approve),
          approve ? "safe_auto" : undefined,
          res && res.feedback
        );
      } catch (err) {
        showToast(`${approve ? "批准" : "驳回"}计划失败: ${err.message}`, true);
        approveBtn.disabled = false;
        rejectBtn.disabled = false;
      }
    };

    approveBtn.addEventListener("click", () => doResolvePlan(true));
    rejectBtn.addEventListener("click", () => doResolvePlan(false));

    const card = el("article", { className: "feed-card kind-plan-review" }, [
      el("div", { className: "feed-head approval-head" }, [
        el("span", { className: "feed-title", text: `计划评审：${plan.title || plan.plan_id}` }),
        statusBadge,
      ]),
      body,
      isPending ? actions : null,
      el("details", { className: "tech-details" }, [
        el("summary", { text: "查看技术详情" }),
        el("div", { className: "tech-details-body" }, [
          el("span", { text: `plan_id=${plan.plan_id}` }),
          el("span", { text: `steps=${steps.length}` }),
        ]),
      ]),
    ]);
    state.planReviewCards.set(plan.plan_id, {
      card,
      statusBadge,
      actions: isPending ? actions : null,
      feedbackNode,
    });
    stream.appendChild(card);
    UI.foldOverflowCards(stream);
    UI.syncDeferredFeedCards(stream);
    UI.scrollStreamToBottom(false);
    UI.updateDomCap();
  }

  function markPlanReviewResolved(planId, approved, permissionMode, feedback) {
    const rec = state.planReviewCards.get(planId);
    if (!rec) return;
    const modeNote = approved && permissionMode ? ` · ${permissionMode}` : "";
    rec.statusBadge.textContent = approved ? `已批准${modeNote}` : "已驳回";
    rec.statusBadge.className = approved ? "badge badge-emerald" : "badge badge-subtle";
    if (rec.actions) {
      rec.actions.remove();
      rec.actions = null;
    }
    if (feedback && rec.feedbackNode) {
      rec.feedbackNode.textContent = `反馈：${feedback}`;
      rec.feedbackNode.classList.remove("is-hidden");
    }
  }

  let nextUploadToken = 0;
  let nextBatchSeq = 0;

  function ensureAttachmentEpochMap() {
    if (!(state.attachmentEpochBySession instanceof Map)) {
      state.attachmentEpochBySession = new Map();
    }
    return state.attachmentEpochBySession;
  }

  function ensurePendingUploadsMap() {
    if (!(state.pendingUploadsBySession instanceof Map)) {
      state.pendingUploadsBySession = new Map();
    }
    return state.pendingUploadsBySession;
  }

  function ensureSessionAttachmentsMap() {
    if (!(state.sessionAttachments instanceof Map)) {
      state.sessionAttachments = new Map();
    }
    return state.sessionAttachments;
  }

  function ensureActiveBatchesMap() {
    if (!(state.activeAttachmentBatchesBySession instanceof Map)) {
      state.activeAttachmentBatchesBySession = new Map();
    }
    return state.activeAttachmentBatchesBySession;
  }

  function getAttachmentEpoch(sessionId) {
    if (!sessionId) return 0;
    return Number(ensureAttachmentEpochMap().get(sessionId) || 0);
  }

  function bumpAttachmentEpoch(sessionId) {
    if (!sessionId) return 0;
    const epochs = ensureAttachmentEpochMap();
    const next = Number(epochs.get(sessionId) || 0) + 1;
    epochs.set(sessionId, next);
    const pendings = ensurePendingUploadsMap();
    const bucket = pendings.get(sessionId);
    if (bucket instanceof Map) {
      for (const rec of bucket.values()) {
        if (rec) rec.cancelled = true;
      }
      pendings.delete(sessionId);
    }
    return next;
  }

  function createAttachmentBatchContext(originSid, source, totalCount) {
    const sid = originSid || state.activeSessionId || "";
    const batchSeq = ++nextBatchSeq;
    const batchCtx = {
      batchId: `batch-${batchSeq}`,
      batchSeq,
      originSessionId: sid,
      source: source || "picker",
      totalCount: Number(totalCount || 0),
      imageEpoch: getAttachmentEpoch(sid),
      textEpoch:
        typeof UI.getTextAttachmentEpoch === "function" ? UI.getTextAttachmentEpoch(sid) : 0,
      cancelled: false,
    };
    if (sid) {
      const batches = ensureActiveBatchesMap();
      let bucket = batches.get(sid);
      if (!(bucket instanceof Map)) {
        bucket = new Map();
        batches.set(sid, bucket);
      }
      bucket.set(batchCtx.batchId, batchCtx);
    }
    return batchCtx;
  }

  function releaseAttachmentBatch(batchCtx) {
    if (!batchCtx || !batchCtx.originSessionId) return;
    const batches = ensureActiveBatchesMap();
    const bucket = batches.get(batchCtx.originSessionId);
    if (bucket instanceof Map) {
      bucket.delete(batchCtx.batchId);
      if (bucket.size === 0) batches.delete(batchCtx.originSessionId);
    }
  }

  function isAttachmentBatchValid(batchCtx) {
    if (!batchCtx || batchCtx.cancelled || !batchCtx.originSessionId) return false;
    const sid = batchCtx.originSessionId;
    if (getAttachmentEpoch(sid) !== batchCtx.imageEpoch) return false;
    if (
      typeof UI.getTextAttachmentEpoch === "function" &&
      UI.getTextAttachmentEpoch(sid) !== batchCtx.textEpoch
    ) {
      return false;
    }
    const bucket = ensureActiveBatchesMap().get(sid);
    return Boolean(bucket instanceof Map && bucket.get(batchCtx.batchId) === batchCtx);
  }

  function invalidateAttachmentBatches(sessionId) {
    if (!sessionId) return;
    const batches = ensureActiveBatchesMap();
    const bucket = batches.get(sessionId);
    if (bucket instanceof Map) {
      for (const ctx of bucket.values()) {
        if (ctx) ctx.cancelled = true;
      }
      batches.delete(sessionId);
    }
    bumpAttachmentEpoch(sessionId);
    if (typeof UI.bumpTextAttachmentEpoch === "function") {
      UI.bumpTextAttachmentEpoch(sessionId);
    }
  }

  function hasPendingAttachmentBatch(sessionId) {
    const sid = sessionId || state.activeSessionId;
    if (!sid) return false;
    const batches = ensureActiveBatchesMap().get(sid);
    if (batches instanceof Map && batches.size > 0) return true;
    const pendings = ensurePendingUploadsMap().get(sid);
    return Boolean(pendings instanceof Map && pendings.size > 0);
  }

  function insertAttachmentSorted(list, tagged) {
    const out = Array.isArray(list) ? list.filter((x) => x && x.id !== tagged.id) : [];
    out.push(tagged);
    out.sort((a, b) => Number(a._batchOrder ?? 0) - Number(b._batchOrder ?? 0));
    return out;
  }

  function commitSessionImageAttachment(originSid, originEpoch, uploadToken, item) {
    if (!originSid || !item || !item.id) return false;
    if (getAttachmentEpoch(originSid) !== originEpoch) return false;
    if (uploadToken !== null && uploadToken !== undefined) {
      const pendings = ensurePendingUploadsMap();
      const bucket = pendings.get(originSid);
      const rec = bucket instanceof Map ? bucket.get(uploadToken) : null;
      if (!rec || rec.cancelled || rec.epoch !== originEpoch) return false;
      bucket.delete(uploadToken);
      if (bucket.size === 0) pendings.delete(originSid);
    }
    const tagged = { ...item, sessionId: originSid, draftEpoch: originEpoch };
    const store = ensureSessionAttachmentsMap();
    if (state.activeSessionId === originSid) {
      state.stagedAttachments = insertAttachmentSorted(state.stagedAttachments, tagged);
      store.set(originSid, state.stagedAttachments.slice());
      renderStagedAttachments();
    } else {
      const next = insertAttachmentSorted(store.get(originSid), tagged);
      store.set(originSid, next);
    }
    return true;
  }

  function restoreStagedImages(sessionId, images, opts) {
    const sid = sessionId || state.activeSessionId;
    if (!sid) return;
    const replace = Boolean(opts && opts.replace === true);
    const list = Array.isArray(images) ? images : [];
    if (!replace && !list.length) return;
    const store = ensureSessionAttachmentsMap();
    const epoch = replace ? bumpAttachmentEpoch(sid) : getAttachmentEpoch(sid);
    let target = replace
      ? []
      : state.activeSessionId === sid
        ? Array.isArray(state.stagedAttachments)
          ? state.stagedAttachments.slice()
          : []
        : Array.isArray(store.get(sid))
          ? store.get(sid).slice()
          : [];
    for (const img of list) {
      if (!img || !img.id) continue;
      target = insertAttachmentSorted(target, { ...img, sessionId: sid, draftEpoch: epoch });
    }
    if (target.length) {
      store.set(sid, target.slice());
    } else if (replace) {
      store.delete(sid);
    }
    if (state.activeSessionId === sid) {
      state.stagedAttachments = target;
      renderStagedAttachments();
    }
  }

  function replaceStagedImages(sessionId, images) {
    return restoreStagedImages(sessionId, images, { replace: true });
  }

  function clearStagedAttachments(sessionIdOverride) {
    const targetSid = sessionIdOverride || state.activeSessionId;
    if (targetSid) {
      invalidateAttachmentBatches(targetSid);
      ensureSessionAttachmentsMap().delete(targetSid);
      if (typeof UI.bumpSessionDraftVersion === "function") {
        UI.bumpSessionDraftVersion(targetSid);
      }
      if (
        state.pendingFirstMessage &&
        state.pendingFirstMessage.sessionId === targetSid &&
        typeof UI.clearPendingFirstMessageIntent === "function"
      ) {
        UI.clearPendingFirstMessageIntent("attachments_cleared");
      }
    }
    if (!sessionIdOverride || targetSid === state.activeSessionId) {
      state.stagedAttachments = [];
      renderStagedAttachments();
    }
  }

  function renderStagedAttachments() {
    const strip = $("composer-attachments");
    if (!strip) {
      if (typeof UI.syncComposerSendState === "function") UI.syncComposerSendState();
      return;
    }
    strip.replaceChildren();
    if (!state.stagedAttachments.length) {
      strip.classList.add("is-hidden");
      if (typeof UI.syncComposerSendState === "function") UI.syncComposerSendState();
      return;
    }
    strip.classList.remove("is-hidden");
    for (const att of state.stagedAttachments) {
      const thumb = document.createElement("img");
      thumb.className = "attachment-thumb";
      thumb.setAttribute("src", att.data_url || "");
      thumb.setAttribute("alt", att.filename || "attachment");
      const removeBtn = el("button", {
        type: "button",
        className: "attachment-remove",
        text: "×",
      });
      removeBtn.setAttribute("aria-label", `移除 ${att.filename || "附件"}`);
      removeBtn.addEventListener("click", () => {
        const ownerSid = (att && att.sessionId) || state.activeSessionId;
        state.stagedAttachments = state.stagedAttachments.filter((item) => item.id !== att.id);
        if (ownerSid) {
          const store = ensureSessionAttachmentsMap();
          const owned = state.stagedAttachments.filter(
            (item) => item && (!item.sessionId || item.sessionId === ownerSid)
          );
          if (owned.length) store.set(ownerSid, owned.slice());
          else store.delete(ownerSid);
          if (typeof UI.bumpSessionDraftVersion === "function") {
            UI.bumpSessionDraftVersion(ownerSid);
          }
        }
        renderStagedAttachments();
      });
      strip.appendChild(
        el("div", { className: "attachment-chip" }, [
          thumb,
          el("span", { className: "attachment-name", text: att.filename || att.id }),
          removeBtn,
        ])
      );
    }
    if (typeof UI.syncComposerSendState === "function") UI.syncComposerSendState();
  }

  function readFileAsDataUrl(file) {
    return new Promise((resolve, reject) => {
      const reader = new FileReader();
      reader.onload = () => resolve(String(reader.result || ""));
      reader.onerror = () => reject(new Error("读取图片失败"));
      reader.readAsDataURL(file);
    });
  }

  async function uploadImageFile(file, batchCtx, orderKey) {
    if (!file) return false;
    const ownBatch = !batchCtx;
    const ctx = batchCtx || createAttachmentBatchContext(state.activeSessionId, "single", 1);
    const originSid = ctx.originSessionId;
    const originEpoch = ctx.imageEpoch;
    const mediaType = file.type || "image/png";
    const batchOrder = orderKey !== undefined ? Number(orderKey) : ctx.batchSeq * 10000;
    const noteSuffix = state.activeSessionId !== originSid ? `（原会话 ${originSid}）` : "";
    if (!originSid) {
      if (ownBatch) releaseAttachmentBatch(ctx);
      return false;
    }
    if (!ALLOWED_IMAGE_TYPES.has(mediaType)) {
      if (isAttachmentBatchValid(ctx)) {
        showToast(`不支持的图片格式: ${file.name || mediaType}${noteSuffix}`, true);
      }
      if (ownBatch) {
        releaseAttachmentBatch(ctx);
        if (typeof UI.syncComposerSendState === "function") UI.syncComposerSendState();
      }
      return false;
    }
    const uploadToken = ++nextUploadToken;
    const pendings = ensurePendingUploadsMap();
    let bucket = pendings.get(originSid);
    if (!(bucket instanceof Map)) {
      bucket = new Map();
      pendings.set(originSid, bucket);
    }
    const rec = {
      filename: file.name || "",
      mediaType,
      epoch: originEpoch,
      cancelled: false,
    };
    bucket.set(uploadToken, rec);
    const isStillValid = () => !rec.cancelled && isAttachmentBatchValid(ctx);

    try {
      if (!isStillValid()) return false;
      const localDataUrl = await readFileAsDataUrl(file);
      if (!isStillValid()) return false;
      const commaIdx = localDataUrl.indexOf(",");
      const dataBase64 = commaIdx >= 0 ? localDataUrl.slice(commaIdx + 1) : localDataUrl;
      const filename =
        file.name && file.name.trim()
          ? file.name.trim()
          : `paste-${Date.now()}.${mediaType.split("/")[1] || "png"}`;
      const meta = await API.uploadAttachment({
        filename,
        media_type: mediaType,
        data_base64: dataBase64,
      });
      if (!isStillValid()) return false;
      let dataUrl = localDataUrl;
      try {
        const detail = await API.getAttachment(meta.id);
        if (!isStillValid()) return false;
        if (detail && detail.data_url) dataUrl = detail.data_url;
      } catch {
        // Fallback to local data URL if detail fetch fails.
      }
      if (!isStillValid()) return false;
      const committed = commitSessionImageAttachment(originSid, originEpoch, uploadToken, {
        id: meta.id,
        filename: meta.filename || filename,
        media_type: meta.media_type || mediaType,
        data_url: dataUrl,
        _batchOrder: batchOrder,
      });
      if (committed && state.activeSessionId === originSid) {
        showToast(`已附加图片：${meta.filename || filename}`);
      }
      return committed;
    } catch (err) {
      if (isStillValid()) {
        const failSuffix = state.activeSessionId !== originSid ? `（原会话 ${originSid}）` : "";
        showToast(`上传图片失败（${file.name || mediaType}）${failSuffix}: ${err.message}`, true);
      }
      return false;
    } finally {
      const curBucket = pendings.get(originSid);
      if (curBucket instanceof Map) {
        curBucket.delete(uploadToken);
        if (curBucket.size === 0) pendings.delete(originSid);
      }
      if (ownBatch) {
        releaseAttachmentBatch(ctx);
        if (typeof UI.syncComposerSendState === "function") UI.syncComposerSendState();
      }
    }
  }

  async function handleAttachmentFilesBatch(files, opts) {
    const list = Array.from(files || []).filter(Boolean);
    const originSid = (opts && opts.sessionId) || state.activeSessionId;
    if (!originSid || !list.length) return { added: 0, failed: 0, aborted: !originSid };
    const ctx = createAttachmentBatchContext(originSid, opts && opts.source, list.length);
    let added = 0;
    let failed = 0;
    let aborted = false;
    try {
      for (let idx = 0; idx < list.length; idx += 1) {
        if (!isAttachmentBatchValid(ctx)) {
          aborted = true;
          break;
        }
        const file = list[idx];
        const orderKey = ctx.batchSeq * 10000 + idx;
        if (ALLOWED_IMAGE_TYPES.has(file.type)) {
          const ok = await uploadImageFile(file, ctx, orderKey);
          if (ok) added += 1;
          else if (!isAttachmentBatchValid(ctx)) {
            aborted = true;
            break;
          } else {
            failed += 1;
          }
        } else if (typeof UI.isSupportedTextFile === "function" && UI.isSupportedTextFile(file)) {
          const ok = await UI.addStagedTextAttachment(file, ctx, orderKey);
          if (ok) added += 1;
          else if (!isAttachmentBatchValid(ctx)) {
            aborted = true;
            break;
          } else {
            failed += 1;
          }
        } else {
          if (isAttachmentBatchValid(ctx)) {
            const failSuffix = state.activeSessionId !== originSid ? `（原会话 ${originSid}）` : "";
            showToast(`不支持的文件格式：${file.name || file.type || "未知"}${failSuffix}`, true);
          }
          failed += 1;
        }
      }
      return { added, failed, aborted };
    } finally {
      releaseAttachmentBatch(ctx);
      if (typeof UI.syncComposerSendState === "function") UI.syncComposerSendState();
    }
  }

  Object.assign(UI, {
    updateApprovalsBadge,
    scrollToLatestApproval,
    friendlyApprovalTitle,
    syncApprovalHotkeyTarget,
    resolveActiveApprovalByHotkey,
    renderApprovalCard,
    markApprovalResolved,
    renderPlanReviewCard,
    markPlanReviewResolved,
    getAttachmentEpoch,
    bumpAttachmentEpoch,
    createAttachmentBatchContext,
    isAttachmentBatchValid,
    invalidateAttachmentBatches,
    hasPendingAttachmentBatch,
    commitSessionImageAttachment,
    restoreStagedImages,
    replaceStagedImages,
    clearStagedAttachments,
    renderStagedAttachments,
    readFileAsDataUrl,
    uploadImageFile,
    handleAttachmentFilesBatch,
  });
})();
