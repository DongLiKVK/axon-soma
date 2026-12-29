(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { API, ALLOWED_IMAGE_TYPES, state, el, $, showToast, buildCodeBlock } = UI;

  function updateApprovalsBadge() {
    const count = state.pendingApprovals.size;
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
    let targetId = null;
    for (const id of state.pendingApprovals.keys()) targetId = id;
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

  function renderApprovalCard(approval) {
    if (!approval || state.approvalCards.has(approval.approval_id)) return;
    const approvalSessionId = approval.session_id || state.activeSessionId;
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
    const allButtons = [approveOnceBtn, approveSessionBtn, approveAlwaysBtn, rejectBtn];
    const actions = el("div", { className: "approval-actions" }, allButtons);

    const doResolve = async (approved, scope) => {
      if (allButtons.some((b) => b.disabled)) return;
      const chosenScope = scope === "session" || scope === "always" ? scope : "once";
      for (const b of allButtons) b.disabled = true;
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
        showToast(`${approved ? "确认" : "拒绝"}失败: ${err.message}`, true);
        for (const b of allButtons) b.disabled = false;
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
    state.approvalCards.set(approval.approval_id, { card, statusBadge, actions, resolve: doResolve });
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

  function clearStagedAttachments() {
    state.stagedAttachments = [];
    renderStagedAttachments();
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
        state.stagedAttachments = state.stagedAttachments.filter((item) => item.id !== att.id);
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

  async function uploadImageFile(file) {
    if (!file) return;
    const mediaType = file.type || "image/png";
    if (!ALLOWED_IMAGE_TYPES.has(mediaType)) {
      showToast(`不支持的图片格式: ${mediaType}（仅支持 PNG/JPEG/WebP）`, true);
      return;
    }
    try {
      const localDataUrl = await readFileAsDataUrl(file);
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
      let dataUrl = localDataUrl;
      try {
        const detail = await API.getAttachment(meta.id);
        if (detail && detail.data_url) dataUrl = detail.data_url;
      } catch {
        // Fallback to local data URL if detail fetch fails.
      }
      state.stagedAttachments.push({
        id: meta.id,
        filename: meta.filename || filename,
        media_type: meta.media_type || mediaType,
        data_url: dataUrl,
      });
      renderStagedAttachments();
      showToast(`已附加图片：${meta.filename || filename}`);
    } catch (err) {
      showToast(`上传图片失败: ${err.message}`, true);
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
    clearStagedAttachments,
    renderStagedAttachments,
    readFileAsDataUrl,
    uploadImageFile,
  });
})();
