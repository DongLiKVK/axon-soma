(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { MAX_DOM_CARDS, state, el, $, nowTime, shortHash } = UI;

  const MAX_TIMELINE_STEPS = 40;

  function resetTimelineState() {
    state.activeTurnTimeline = null;
  }

  function updateTimelineHeader(tl) {
    if (!tl) return;
    const count = tl.stepsCount || 0;
    if (tl.stepCountBadge) {
      tl.stepCountBadge.textContent = `${count} 步`;
    }
    if (tl.status === "completed") {
      tl.statusBadge.textContent = "✓ 已完成";
      tl.statusBadge.className = "badge badge-emerald";
      tl.card.classList.remove("is-running", "is-failed", "is-cancelled");
      tl.card.classList.add("is-completed");
    } else if (tl.status === "failed") {
      tl.statusBadge.textContent = "✕ 已失败";
      tl.statusBadge.className = "badge badge-rose";
      tl.card.classList.remove("is-running", "is-completed", "is-cancelled");
      tl.card.classList.add("is-failed");
    } else if (tl.status === "cancelled") {
      tl.statusBadge.textContent = "■ 已取消";
      tl.statusBadge.className = "badge badge-subtle";
      tl.card.classList.remove("is-running", "is-completed", "is-failed");
      tl.card.classList.add("is-cancelled");
    } else {
      tl.statusBadge.textContent = "● 运行中";
      tl.statusBadge.className = "badge badge-cyan";
      tl.card.classList.add("is-running");
    }
  }

  function enforceStreamCap() {
    const stream = $("event-stream");
    if (!stream) return;
    while (stream.children.length > MAX_DOM_CARDS) {
      stream.removeChild(stream.firstElementChild);
      if (state.feedItems.length > MAX_DOM_CARDS) state.feedItems.shift();
    }
    UI.updateDomCap();
  }

  function ensureTurnTimeline(turnIndex) {
    const idx = turnIndex !== undefined && turnIndex !== null ? turnIndex : "active";
    if (
      state.activeTurnTimeline &&
      (state.activeTurnTimeline.turnIndex === idx || idx === "active")
    ) {
      return state.activeTurnTimeline;
    }

    const wasEmpty = !state.hasConversation;
    state.hasConversation = true;
    UI.syncWelcomeVisibility(wasEmpty);

    const statusBadge = el("span", { className: "badge badge-cyan", text: "● 运行中" });
    const stepCountBadge = el("span", { className: "badge badge-subtle", text: "0 步" });
    const usageBadge = el("span", { className: "badge badge-subtle is-hidden", text: "" });
    const titleText =
      idx === "active" ? "执行时间轴 · 当前轮次" : `执行时间轴 · Turn #${idx}`;
    const stepsWrap = el("div", { className: "timeline-steps" });

    const card = el("article", { className: "feed-card kind-timeline is-running" }, [
      el("div", { className: "feed-head timeline-head" }, [
        el("span", { className: "feed-title", text: titleText }),
        el("div", { className: "timeline-head-badges" }, [
          stepCountBadge,
          usageBadge,
          statusBadge,
          el("span", { className: "feed-time", text: nowTime() }),
        ]),
      ]),
      stepsWrap,
    ]);

    const stream = $("event-stream");
    if (stream) {
      stream.appendChild(card);
      UI.scrollStreamToBottom(false);
    }
    state.feedItems.push({ kind: "timeline", title: titleText, time: nowTime(), isTechLog: false });
    enforceStreamCap();

    const tl = {
      turnIndex: idx,
      card,
      stepsWrap,
      statusBadge,
      stepCountBadge,
      usageBadge,
      status: "running",
      stepsCount: 0,
      planStep: null,
      reasoningStep: null,
      toolSteps: new Map(),
    };
    state.activeTurnTimeline = tl;
    return tl;
  }

  function appendStepNode(tl, node) {
    if (!tl || !tl.stepsWrap) return;
    tl.stepsWrap.appendChild(node);
    while (tl.stepsWrap.children.length > MAX_TIMELINE_STEPS) {
      tl.stepsWrap.removeChild(tl.stepsWrap.firstElementChild);
    }
    tl.stepsCount += 1;
    updateTimelineHeader(tl);
    UI.scrollStreamToBottom(false);
  }

  function recordPromptPlanned(ev) {
    if (!ev) return;
    const tl = ensureTurnTimeline(ev.turn_index);
    const metaItems = [
      `prefix=${shortHash(ev.prefix_sha256)}`,
      `bytes=${ev.prefix_bytes ?? 0}`,
      `compacted=${Boolean(ev.compacted)}`,
      `folded=${ev.folded_segments ?? 0}`,
    ];
    const summaryLabel = ev.compacted
      ? `Prompt Planned · 已压缩 (${ev.folded_segments ?? 0} 段)`
      : `Prompt Planned · ${ev.prefix_bytes ?? 0}B`;

    if (tl.planStep) {
      tl.planStep.label.textContent = summaryLabel;
      tl.planStep.body.textContent = `Prefix SHA-256: ${ev.prefix_sha256 || "none"}\n${metaItems.join(" · ")}`;
      return;
    }

    const label = el("span", { className: "timeline-step-label", text: summaryLabel });
    const body = el("pre", {
      className: "timeline-step-pre mono",
      text: `Prefix SHA-256: ${ev.prefix_sha256 || "none"}\n${metaItems.join(" · ")}`,
    });
    const details = el("details", { className: "timeline-step step-plan" }, [
      el("summary", { className: "timeline-step-summary" }, [
        el("span", { className: "timeline-step-tag badge badge-subtle", text: "PLAN" }),
        label,
        el("span", { className: "timeline-step-meta mono", text: shortHash(ev.prefix_sha256) }),
      ]),
      el("div", { className: "timeline-step-body" }, [body]),
    ]);
    tl.planStep = { details, label, body };
    appendStepNode(tl, details);
  }

  function appendReasoningDelta(ev) {
    if (!ev || !ev.delta) return;
    const tl = ensureTurnTimeline(ev.turn_index);
    if (!tl.reasoningStep) {
      const label = el("span", { className: "timeline-step-label", text: "思考过程" });
      const meta = el("span", { className: "timeline-step-meta mono", text: "0 chars" });
      const body = el("pre", { className: "timeline-step-pre", text: "" });
      const details = el("details", { className: "timeline-step step-reasoning" }, [
        el("summary", { className: "timeline-step-summary" }, [
          el("span", { className: "timeline-step-tag badge badge-violet", text: "THINK" }),
          label,
          meta,
        ]),
        el("div", { className: "timeline-step-body" }, [body]),
      ]);
      tl.reasoningStep = { details, label, meta, body, text: "" };
      appendStepNode(tl, details);
    }
    tl.reasoningStep.text += ev.delta;
    tl.reasoningStep.body.textContent = tl.reasoningStep.text;
    tl.reasoningStep.meta.textContent = `${tl.reasoningStep.text.length} chars`;
  }

  const FILE_TOOLS = new Set([
    "read_file",
    "edit_file",
    "write_file",
    "multi_replace",
    "delete_file",
  ]);

  function extractToolFilePath(toolName, argsPreview, unifiedDiff) {
    const tn = String(toolName || "").trim().toLowerCase();
    if (unifiedDiff) {
      const dm = /^\+\+\+\s+(?:b\/)?([^\t\r\n]+)/m.exec(String(unifiedDiff));
      if (dm && dm[1] && dm[1] !== "/dev/null") {
        return dm[1].trim();
      }
    }
    if (FILE_TOOLS.has(tn) && argsPreview) {
      const text = String(argsPreview).trim();
      try {
        const parsed = JSON.parse(text);
        if (parsed && typeof parsed.path === "string" && parsed.path.trim()) {
          return parsed.path.trim();
        }
      } catch {
        // Fall through to regex extraction for truncated previews.
      }
      const pm = /"path"\s*:\s*"([^"]+)"/.exec(text);
      if (pm && pm[1]) return pm[1].trim();
    }
    return "";
  }

  function syncStepActions(step) {
    if (!step || !step.actionsWrap) return;
    step.actionsWrap.replaceChildren();
    const hasFile = Boolean(step.filePath);
    const hasDiff = Boolean(step.unifiedDiff);
    if (!hasFile && !hasDiff) {
      step.actionsWrap.classList.add("is-hidden");
      return;
    }
    if (hasFile) {
      const openFileBtn = el("button", {
        type: "button",
        className: "btn btn-ghost btn-xs",
        text: "右侧打开文件",
        title: `在右侧工作台打开 ${step.filePath}`,
      });
      openFileBtn.addEventListener("click", () => {
        if (typeof UI.openFileInCompanion === "function") {
          UI.openFileInCompanion(step.filePath, { kind: "file" });
        }
      });
      step.actionsWrap.appendChild(openFileBtn);
    }
    if (hasDiff) {
      const openDiffBtn = el("button", {
        type: "button",
        className: "btn btn-secondary btn-xs",
        text: "右侧查看 Diff",
      });
      openDiffBtn.addEventListener("click", () => {
        if (typeof UI.openFileInCompanion === "function") {
          UI.openFileInCompanion(step.filePath || "diff.patch", {
            kind: "diff",
            diffText: step.unifiedDiff,
          });
        }
      });
      step.actionsWrap.appendChild(openDiffBtn);
    }
    step.actionsWrap.classList.remove("is-hidden");
  }

  function ensureToolStep(tl, callId, toolName, accessMode, argsPreview) {
    const key = String(callId || toolName || "tool");
    if (tl.toolSteps.has(key)) return tl.toolSteps.get(key);

    const statusBadge = el("span", { className: "badge badge-cyan", text: "执行中" });
    const sandboxBadge = el("span", { className: "badge badge-subtle is-hidden", text: "" });
    const offloadBadge = el("span", { className: "badge badge-subtle is-hidden", text: "" });
    const sizeMeta = el("span", { className: "timeline-step-meta mono", text: "" });

    const argsNode = el("pre", {
      className: `timeline-step-pre mono${argsPreview ? "" : " is-hidden"}`,
      text: argsPreview ? `args: ${argsPreview}` : "",
    });
    const outputNode = el("pre", {
      className: "timeline-step-pre mono is-hidden",
      text: "",
    });
    const offloadNode = el("div", { className: "timeline-offload-note mono is-hidden", text: "" });
    const actionsWrap = el("div", { className: "timeline-step-actions is-hidden" });
    const diffWrap = el("div", { className: "timeline-diff-wrap is-hidden" });

    const badgesWrap = el("span", { className: "timeline-step-badges" }, [
      accessMode
        ? el("span", { className: "badge badge-subtle", text: String(accessMode) })
        : null,
      sandboxBadge,
      offloadBadge,
      sizeMeta,
      statusBadge,
    ]);

    const summary = el("summary", { className: "timeline-step-summary" }, [
      el("span", { className: "timeline-step-tag badge badge-subtle", text: "TOOL" }),
      el("span", { className: "timeline-step-label mono", text: toolName || "tool" }),
      badgesWrap,
    ]);

    const details = el("details", { className: "timeline-step step-tool" }, [
      summary,
      el("div", { className: "timeline-step-body" }, [actionsWrap, argsNode, outputNode, offloadNode, diffWrap]),
    ]);

    const step = {
      key,
      toolName: toolName || "tool",
      details,
      statusBadge,
      sandboxBadge,
      offloadBadge,
      sizeMeta,
      actionsWrap,
      argsNode,
      outputNode,
      offloadNode,
      diffWrap,
      filePath: "",
      unifiedDiff: "",
      outputText: "",
    };
    tl.toolSteps.set(key, step);
    appendStepNode(tl, details);
    return step;
  }

  function recordToolStarted(ev) {
    if (!ev) return;
    const tl = ensureTurnTimeline(ev.turn_index);
    const step = ensureToolStep(
      tl,
      ev.call_id,
      ev.tool_name,
      ev.access_mode,
      ev.arguments_preview || ""
    );
    if (ev.arguments_preview && step.argsNode) {
      step.argsNode.textContent = `args: ${ev.arguments_preview}`;
      step.argsNode.classList.remove("is-hidden");
    }
    const inferredPath = extractToolFilePath(ev.tool_name, ev.arguments_preview || "", "");
    if (inferredPath) {
      step.filePath = inferredPath;
      syncStepActions(step);
    }
    step.statusBadge.textContent = "执行中";
    step.statusBadge.className = "badge badge-cyan";
  }

  function appendToolOutputDelta(ev) {
    if (!ev || !ev.chunk) return;
    const tl = ensureTurnTimeline(ev.turn_index);
    const step = ensureToolStep(tl, ev.call_id, ev.tool_name, "", "");
    step.outputText += ev.chunk;
    step.outputNode.textContent = step.outputText;
    step.outputNode.classList.remove("is-hidden");
    step.sizeMeta.textContent = `${step.outputText.length}B`;
  }

  function recordToolFinished(ev) {
    if (!ev) return;
    const tl = ensureTurnTimeline(ev.turn_index);
    const step = ensureToolStep(tl, ev.call_id, ev.tool_name, "", "");

    step.statusBadge.textContent = ev.ok ? "✓ 完成" : "✕ 失败";
    step.statusBadge.className = ev.ok ? "badge badge-emerald" : "badge badge-rose";
    step.details.classList.toggle("is-error", !ev.ok);

    if (ev.sandbox_probe) {
      const sbInfo = UI.formatSandboxBadge(ev.sandbox_probe, state.sandboxFailClosed);
      step.sandboxBadge.textContent = sbInfo.text;
      step.sandboxBadge.className = `badge ${sbInfo.cls}`;
      step.sandboxBadge.title = sbInfo.title;
    }

    if (ev.offloaded_handle) {
      const byteLen = ev.offloaded_handle.byte_len ?? 0;
      const handleId = ev.offloaded_handle.handle_id || ev.offloaded_handle.id || "handle";
      step.offloadBadge.textContent = `offloaded ${byteLen}B`;
      step.offloadBadge.className = "badge badge-amber";
      step.offloadNode.textContent = `已卸载结果句柄：${handleId} (${byteLen}B${ev.offloaded_handle.sha256 ? ` · sha256=${shortHash(ev.offloaded_handle.sha256)}` : ""})`;
      step.offloadNode.classList.remove("is-hidden");
    }

    const preview = ev.output_preview || step.outputText || "(empty)";
    step.outputText = preview;
    step.outputNode.textContent = preview;
    step.outputNode.classList.remove("is-hidden");
    step.sizeMeta.textContent = `${preview.length}B`;

    if (ev.unified_diff && typeof UI.buildSplitDiffView === "function") {
      step.diffWrap.replaceChildren(
        UI.buildSplitDiffView(ev.unified_diff, {
          mode: "unified",
          maxLines: 200,
        })
      );
      step.diffWrap.classList.remove("is-hidden");
    }
    if (ev.unified_diff) {
      step.unifiedDiff = ev.unified_diff;
    }
    const diffPath = extractToolFilePath(step.toolName, "", ev.unified_diff || "");
    if (diffPath) step.filePath = diffPath;
    syncStepActions(step);
  }

  function completeTurnTimeline(turnIndex, status, meta) {
    const tl =
      state.activeTurnTimeline &&
      (turnIndex === undefined ||
        turnIndex === null ||
        state.activeTurnTimeline.turnIndex === turnIndex ||
        state.activeTurnTimeline.turnIndex === "active")
        ? state.activeTurnTimeline
        : null;
    if (!tl) return;
    tl.status = status || "completed";
    if (status === "completed" && meta && typeof meta === "object") {
      const parts = [];
      if (meta.provenance) parts.push(UI.provenanceBadgeInfo(meta.provenance).text);
      const inputTok = Number(meta.input_tokens || 0);
      const cachedTok = Number(meta.cached_input_tokens || 0);
      if (inputTok > 0) {
        parts.push(`缓存 ${((cachedTok / inputTok) * 100).toFixed(1)}%`);
      }
      if (parts.length) {
        tl.usageBadge.textContent = parts.join(" · ");
        tl.usageBadge.className = "badge badge-subtle";
      }
    }
    updateTimelineHeader(tl);
    state.activeTurnTimeline = null;
  }

  Object.assign(UI, {
    resetTimelineState,
    ensureTurnTimeline,
    recordPromptPlanned,
    appendReasoningDelta,
    recordToolStarted,
    appendToolOutputDelta,
    recordToolFinished,
    completeTurnTimeline,
  });
})();
