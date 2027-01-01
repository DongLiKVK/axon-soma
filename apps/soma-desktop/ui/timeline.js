(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { MAX_DOM_CARDS, state, el, $, nowTime, shortHash } = UI;

  const MAX_TIMELINE_STEPS = 40;
  const EMPTY_TURN_SETTLE_MS = 1500;
  const SVG_NS = "http://www.w3.org/2000/svg";
  const textEncoder = typeof TextEncoder === "function" ? new TextEncoder() : null;

  function utf8ByteLength(text) {
    const s = text === undefined || text === null ? "" : String(text);
    if (!s) return 0;
    if (textEncoder) return textEncoder.encode(s).length;
    return s.length;
  }

  function createSparkleIcon() {
    const svg = document.createElementNS(SVG_NS, "svg");
    svg.setAttribute("width", "14");
    svg.setAttribute("height", "14");
    svg.setAttribute("viewBox", "0 0 24 24");
    svg.setAttribute("fill", "none");
    svg.setAttribute("stroke", "currentColor");
    svg.setAttribute("stroke-width", "1.9");
    svg.setAttribute("stroke-linecap", "round");
    svg.setAttribute("stroke-linejoin", "round");
    svg.setAttribute("aria-hidden", "true");
    const p1 = document.createElementNS(SVG_NS, "path");
    p1.setAttribute(
      "d",
      "M12 3l1.9 5.8a2 2 0 0 0 1.3 1.3L21 12l-5.8 1.9a2 2 0 0 0-1.3 1.3L12 21l-1.9-5.8a2 2 0 0 0-1.3-1.3L3 12l5.8-1.9a2 2 0 0 0 1.3-1.3Z"
    );
    svg.appendChild(p1);
    return svg;
  }

  function clearEmptyCompleteTimer(tl) {
    if (tl && tl.emptyCompleteTimer !== null && tl.emptyCompleteTimer !== undefined) {
      clearTimeout(tl.emptyCompleteTimer);
      tl.emptyCompleteTimer = null;
    }
  }

  function resetTimelineState() {
    if (state.activeTurnTimeline) {
      clearEmptyCompleteTimer(state.activeTurnTimeline);
    }
    state.activeTurnTimeline = null;
    state.activeReasoningFold = null;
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

  function formatDurationLabel(startedAtMs) {
    const now = typeof performance !== "undefined" ? performance.now() : Date.now();
    const elapsedSec = Math.max(0, (now - startedAtMs) / 1000);
    if (elapsedSec < 0.05) return "";
    return `${elapsedSec.toFixed(1)}s`;
  }

  function formatToolPreviewNames(toolNames) {
    const uniq = [];
    for (const raw of toolNames || []) {
      const cleaned = String(raw || "").split(/[|<]/)[0].trim();
      const name = cleaned.length > 28 ? `${cleaned.slice(0, 26)}…` : cleaned;
      if (name && !uniq.includes(name)) uniq.push(name);
    }
    if (!uniq.length) return "";
    if (uniq.length <= 2) return uniq.join("、");
    return `${uniq.slice(0, 2).join("、")} 等`;
  }

  function buildTimelineSummaryText(tl) {
    const toolCount = tl.toolSteps ? tl.toolSteps.size : 0;
    let doneTools = 0;
    if (tl.toolSteps) {
      for (const step of tl.toolSteps.values()) {
        if (step.done) doneTools += 1;
      }
    }
    const planCount = tl.planSteps ? tl.planSteps.size : 0;
    const thinkCount = Number(tl.reasoningCount || 0) + (state.activeReasoningFold ? 1 : 0);
    const totalCount = tl.stepsCount || 0;
    const toolPreview = formatToolPreviewNames(tl.toolNames);

    const processParts = [];
    if (thinkCount > 0) processParts.push(`思考 ${thinkCount} 次`);
    if (toolCount > 0) {
      processParts.push(
        toolPreview ? `${toolCount} 次工具调用（${toolPreview}）` : `${toolCount} 次工具调用`
      );
    }

    if (tl.status === "completed") {
      if (processParts.length > 0) return `已完成 · ${processParts.join(" · ")}`;
      if (planCount > 0) return "已完成 · 上下文规划";
      return `已完成 · ${totalCount} 步执行`;
    }
    if (tl.status === "failed") {
      return `执行失败 · ${processParts.join(" · ") || `${totalCount} 步`}`;
    }
    if (tl.status === "cancelled") {
      return `已停止 · ${processParts.join(" · ") || `${totalCount} 步`}`;
    }
    if (state.activeReasoningFold) {
      return toolCount > 0 ? `正在思考…（已执行 ${doneTools}/${toolCount} 步）` : "正在思考…";
    }
    if (tl.lastActiveTool) {
      const cleanTool = String(tl.lastActiveTool).split(/[|<]/)[0].trim() || "tool";
      return `正在执行 · ${cleanTool}…`;
    }
    if (toolCount > 0) {
      return `执行中 · 已完成 ${doneTools}/${toolCount} 步…`;
    }
    if (planCount > 0) {
      return "正在规划上下文…";
    }
    return "正在执行…";
  }

  function absorbInterimAssistantCard(tl) {
    if (!tl || !tl.pendingInterimCard) return;
    const card = tl.pendingInterimCard;
    tl.pendingInterimCard = null;
    if (!card || !card.isConnected) return;
    const raw =
      (card.dataset && card.dataset.rawText) ||
      (card.querySelector(".feed-body") && card.querySelector(".feed-body").textContent) ||
      "";
    const text = String(raw || "").trim();
    if (!text) return;
    const preview = text.replace(/\s+/g, " ").trim();
    const shortPreview = preview.length > 64 ? `${preview.slice(0, 64)}…` : preview;
    const noteNode = el("details", { className: "timeline-step step-note" }, [
      el("summary", { className: "timeline-step-summary" }, [
        el("span", { className: "timeline-step-tag badge badge-subtle", text: "说明" }),
        el("span", { className: "timeline-step-label truncate", text: shortPreview }),
      ]),
      el("div", { className: "timeline-step-body" }, [
        el("div", { className: "timeline-note-text", text }),
      ]),
    ]);
    noteNode.dataset.stepKind = "note";
    if (card.parentElement) {
      card.parentElement.removeChild(card);
    }
    appendStepNode(tl, noteNode);
  }

  function registerInterimAssistantCard(card) {
    const tl = state.activeTurnTimeline;
    if (!tl || !card) return;
    tl.pendingInterimCard = card;
  }

  function updateTimelineHeader(tl) {
    if (!tl) return;
    if (tl.summaryLabel) {
      tl.summaryLabel.textContent = buildTimelineSummaryText(tl);
    }
    if (tl.metaNode) {
      const parts = [];
      if (tl.elapsedLabel) parts.push(tl.elapsedLabel);
      if (tl.usageSummary) parts.push(tl.usageSummary);
      tl.metaNode.textContent = parts.join(" · ");
      tl.metaNode.classList.toggle("is-hidden", parts.length === 0);
    }
    if (tl.footMetrics) {
      const toolCount = tl.toolSteps ? tl.toolSteps.size : 0;
      let doneTools = 0;
      if (tl.toolSteps) {
        for (const step of tl.toolSteps.values()) {
          if (step.done) doneTools += 1;
        }
      }
      if (tl.footStepsVal) {
        tl.footStepsVal.textContent = toolCount > 0 ? `${doneTools}/${toolCount}` : String(tl.stepsCount || 0);
      }
      if (tl.footTimeVal) {
        tl.footTimeVal.textContent = tl.elapsedLabel || formatDurationLabel(tl.startedAt) || "0.0s";
      }
      if (tl.footCacheVal) {
        tl.footCacheVal.textContent = tl.usageSummary || "暂无";
      }
      tl.footMetrics.classList.toggle("is-hidden", tl.stepsCount === 0 && tl.status === "running");
    }
    if (tl.card) {
      tl.card.classList.toggle("is-running", tl.status === "running");
      tl.card.classList.toggle("is-completed", tl.status === "completed");
      tl.card.classList.toggle("is-failed", tl.status === "failed");
      tl.card.classList.toggle("is-cancelled", tl.status === "cancelled");
    }
    if (tl.stopBtn) {
      tl.stopBtn.classList.toggle("is-hidden", tl.status !== "running");
    }
  }

  function setFoldOpen(tl, nextOpen) {
    if (!tl || !tl.fold) return;
    tl.programmaticToggle = true;
    tl.fold.open = Boolean(nextOpen);
    setTimeout(() => {
      tl.programmaticToggle = false;
    }, 0);
  }

  function ensureTurnTimeline(turnIndex) {
    const idx = turnIndex !== undefined && turnIndex !== null ? turnIndex : "active";
    if (state.activeTurnTimeline) {
      const activeTl = state.activeTurnTimeline;
      if (activeTl.turnIndex === "active" && idx !== "active") {
        activeTl.turnIndex = idx;
        clearEmptyCompleteTimer(activeTl);
        return activeTl;
      }
      if (idx === "active" || String(activeTl.turnIndex) === String(idx)) {
        clearEmptyCompleteTimer(activeTl);
        return activeTl;
      }
      if (state.liveTurnInFlight || state.turnRunning) {
        activeTl.turnIndex = idx;
        clearEmptyCompleteTimer(activeTl);
        absorbInterimAssistantCard(activeTl);
        return activeTl;
      }
      completeTurnTimeline(activeTl.turnIndex, "completed", activeTl.lastUsage);
    }

    const wasEmpty = !state.hasConversation;
    state.hasConversation = true;
    UI.syncWelcomeVisibility(wasEmpty);

    const statusDot = el("span", { className: "timeline-fold-dot", "aria-hidden": "true" });
    const summaryLabel = el("span", { className: "timeline-fold-label", text: "正在执行…" });
    const metaNode = el("span", { className: "timeline-fold-meta mono is-hidden", text: "" });
    const stopSid = state.activeSessionId;
    const stopBtn = el("button", {
      type: "button",
      className: "timeline-stop-btn",
      text: "停止",
      title: "停止当前执行",
      "aria-label": "停止当前执行",
    });
    stopBtn.addEventListener("click", (e) => {
      e.preventDefault();
      e.stopPropagation();
      const targetSid = stopSid || state.activeSessionId;
      if (!targetSid) return;
      const abortBtn = $("btn-studio-abort");
      if (targetSid === state.activeSessionId && abortBtn && !abortBtn.classList.contains("is-hidden")) {
        abortBtn.click();
      } else if (UI.API && typeof UI.API.cancelTurn === "function") {
        Promise.resolve(UI.API.cancelTurn(targetSid)).catch(() => {});
      }
      stopBtn.disabled = true;
    });
    const stepsWrap = el("div", { className: "timeline-steps" });
    const footStepsVal = el("span", { className: "mono", text: "0" });
    const footTimeVal = el("span", { className: "mono", text: "0.0s" });
    const footCacheVal = el("span", { className: "mono", text: "暂无" });
    const footMetrics = el("div", { className: "timeline-foot-metrics is-hidden" }, [
      el("span", {}, ["步骤 ", footStepsVal]),
      el("span", {}, ["耗时 ", footTimeVal]),
      el("span", {}, ["缓存 ", footCacheVal]),
    ]);

    const fold = el("details", { className: "timeline-fold" }, [
      el("summary", { className: "timeline-fold-summary" }, [
        statusDot,
        summaryLabel,
        metaNode,
        stopBtn,
      ]),
      stepsWrap,
      footMetrics,
    ]);

    if (state.viewMode === "geek_tui") {
      fold.open = true;
    }

    const titleText =
      idx === "active" ? "执行过程" : `执行过程 · Turn #${idx}`;
    const card = el("article", { className: "feed-card kind-timeline is-running" }, [fold]);

    const tl = {
      turnIndex: idx,
      card,
      fold,
      statusDot,
      summaryLabel,
      metaNode,
      stopBtn,
      footMetrics,
      footStepsVal,
      footTimeVal,
      footCacheVal,
      stepsWrap,
      status: "running",
      stepsCount: 0,
      startedAt: typeof performance !== "undefined" ? performance.now() : Date.now(),
      elapsedLabel: "",
      usageSummary: "",
      lastUsage: null,
      planSteps: new Map(),
      toolSteps: new Map(),
      toolNames: [],
      reasoningCount: 0,
      reasoningChars: 0,
      pendingInterimCard: null,
      lastActiveTool: "",
      userToggled: false,
      programmaticToggle: false,
      emptyCompleteTimer: null,
    };

    fold.addEventListener("toggle", () => {
      if (!tl.programmaticToggle) {
        tl.userToggled = true;
      }
    });

    const stream = $("event-stream");
    if (stream) {
      stream.appendChild(card);
      UI.scrollStreamToBottom(false);
    }
    state.feedItems.push({ kind: "timeline", title: titleText, time: nowTime(), isTechLog: false });
    enforceStreamCap();

    state.activeTurnTimeline = tl;
    return tl;
  }

  function evictOneStep(tl) {
    const children = tl.stepsWrap.children;
    let victim = null;
    for (let i = 0; i < children.length; i += 1) {
      const child = children[i];
      const kind = child.dataset && child.dataset.stepKind;
      const key = child.dataset && child.dataset.stepKey;
      if (kind === "tool" && key && tl.toolSteps.has(key)) {
        const step = tl.toolSteps.get(key);
        if (step && !step.done) continue;
      }
      victim = child;
      break;
    }
    if (!victim) victim = tl.stepsWrap.firstElementChild;
    if (!victim) return;
    tl.stepsWrap.removeChild(victim);
    const kind = victim.dataset && victim.dataset.stepKind;
    const key = victim.dataset && victim.dataset.stepKey;
    if (kind === "tool" && key) {
      tl.toolSteps.delete(key);
    } else if (kind === "plan" && key) {
      tl.planSteps.delete(key);
    }
  }

  function appendStepNode(tl, node) {
    if (!tl || !tl.stepsWrap) return;
    tl.stepsWrap.appendChild(node);
    while (tl.stepsWrap.children.length > MAX_TIMELINE_STEPS) {
      evictOneStep(tl);
    }
    tl.stepsCount += 1;
    updateTimelineHeader(tl);
    UI.scrollStreamToBottom(false);
  }

  function recordPromptPlanned(ev) {
    if (!ev) return;
    const tl = ensureTurnTimeline(ev.turn_index);
    const planKey = ev.turn_index !== undefined && ev.turn_index !== null ? String(ev.turn_index) : "active";
    const hashText = shortHash(ev.prefix_sha256);
    const metaItems = [
      `prefix=${hashText}`,
      `bytes=${ev.prefix_bytes ?? 0}`,
      `compacted=${Boolean(ev.compacted)}`,
      `folded=${ev.folded_segments ?? 0}`,
    ];
    const prefix = planKey !== "active" ? `Turn #${planKey} · ` : "";
    const summaryLabel = ev.compacted
      ? `${prefix}Prompt Planned · 已压缩 (${ev.folded_segments ?? 0} 段)`
      : `${prefix}Prompt Planned · ${ev.prefix_bytes ?? 0}B`;

    const existing = tl.planSteps.get(planKey);
    if (existing) {
      existing.label.textContent = summaryLabel;
      if (existing.meta) existing.meta.textContent = hashText;
      existing.body.textContent = `Prefix SHA-256: ${ev.prefix_sha256 || "none"}\n${metaItems.join(" · ")}`;
      updateTimelineHeader(tl);
      return;
    }

    const label = el("span", { className: "timeline-step-label", text: summaryLabel });
    const meta = el("span", { className: "timeline-step-meta mono", text: hashText });
    const body = el("pre", {
      className: "timeline-step-pre mono",
      text: `Prefix SHA-256: ${ev.prefix_sha256 || "none"}\n${metaItems.join(" · ")}`,
    });
    const details = el("details", { className: "timeline-step step-plan" }, [
      el("summary", { className: "timeline-step-summary" }, [
        el("span", { className: "timeline-step-tag badge badge-subtle", text: "PLAN" }),
        label,
        meta,
      ]),
      el("div", { className: "timeline-step-body" }, [body]),
    ]);
    details.dataset.stepKind = "plan";
    details.dataset.stepKey = planKey;
    tl.planSteps.set(planKey, { details, label, meta, body });
    appendStepNode(tl, details);
  }

  function extractReasoningPreview(text) {
    const lines = String(text || "").split(/\r?\n/);
    for (let i = lines.length - 1; i >= 0; i -= 1) {
      const trimmed = lines[i].trim();
      if (trimmed) {
        return trimmed.length > 72 ? `${trimmed.slice(0, 72)}…` : trimmed;
      }
    }
    return "";
  }

  function ensureReasoningFold(turnIndex) {
    if (state.activeReasoningFold) return state.activeReasoningFold;

    const tl = ensureTurnTimeline(turnIndex);
    absorbInterimAssistantCard(tl);

    const iconNode = el("span", { className: "reasoning-fold-icon", "aria-hidden": "true" }, [
      createSparkleIcon(),
    ]);
    const titleNode = el("span", { className: "reasoning-fold-title timeline-step-label", text: "正在思考…" });
    const previewNode = el("span", { className: "reasoning-fold-preview", text: "" });
    const metaNode = el("span", { className: "reasoning-fold-meta mono timeline-step-meta", text: "" });
    const textNode = el("div", { className: "reasoning-fold-text" });

    const details = el("details", { className: "timeline-step step-reasoning reasoning-fold is-thinking" }, [
      el("summary", { className: "timeline-step-summary reasoning-fold-summary" }, [
        iconNode,
        titleNode,
        previewNode,
        metaNode,
      ]),
      el("div", { className: "timeline-step-body reasoning-fold-body" }, [textNode]),
    ]);
    details.dataset.stepKind = "reasoning";

    const rf = {
      turnIndex: turnIndex !== undefined && turnIndex !== null ? turnIndex : "active",
      tl,
      card: details,
      details,
      titleNode,
      previewNode,
      metaNode,
      textNode,
      text: "",
      startedAt: typeof performance !== "undefined" ? performance.now() : Date.now(),
      userToggled: false,
      programmaticToggle: false,
    };

    details.addEventListener("toggle", () => {
      if (!rf.programmaticToggle) {
        rf.userToggled = true;
      }
    });

    state.activeReasoningFold = rf;
    appendStepNode(tl, details);
    return rf;
  }

  function appendReasoningDelta(ev) {
    if (!ev || !ev.delta) return;
    if (state.activeTurnTimeline) {
      clearEmptyCompleteTimer(state.activeTurnTimeline);
    }
    const rf = ensureReasoningFold(ev.turn_index);
    rf.text += ev.delta;
    rf.textNode.textContent = rf.text;
    rf.previewNode.textContent = extractReasoningPreview(rf.text);
    const dur = formatDurationLabel(rf.startedAt);
    rf.metaNode.textContent = dur || `${rf.text.length} 字`;
    if (rf.tl) updateTimelineHeader(rf.tl);
    UI.scrollStreamToBottom(false);
  }

  function finalizeReasoningFold(status) {
    const rf = state.activeReasoningFold;
    if (!rf) return;
    const now = typeof performance !== "undefined" ? performance.now() : Date.now();
    const secs = Math.max(0, (now - rf.startedAt) / 1000);
    rf.card.classList.remove("is-thinking");
    rf.card.classList.add("is-done");
    if (status === "failed") {
      rf.titleNode.textContent = "思考已中断";
    } else if (status === "cancelled") {
      rf.titleNode.textContent = "已停止思考";
    } else if (secs >= 0.1) {
      rf.titleNode.textContent = `思考 · ${secs.toFixed(1)}s`;
    } else {
      rf.titleNode.textContent = "思考过程";
    }
    rf.previewNode.textContent = "";
    rf.metaNode.textContent = `${rf.text.length} 字`;
    if (rf.tl) {
      rf.tl.reasoningCount = Number(rf.tl.reasoningCount || 0) + 1;
      rf.tl.reasoningChars = Number(rf.tl.reasoningChars || 0) + rf.text.length;
    }
    if (!rf.userToggled && state.viewMode !== "geek_tui") {
      rf.programmaticToggle = true;
      rf.details.open = false;
      setTimeout(() => {
        rf.programmaticToggle = false;
      }, 0);
    }
    state.activeReasoningFold = null;
    if (rf.tl) updateTimelineHeader(rf.tl);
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
    details.dataset.stepKind = "tool";
    details.dataset.stepKey = key;

    const step = {
      key,
      toolName: toolName || "tool",
      done: false,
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
    if (toolName) tl.toolNames.push(toolName);
    appendStepNode(tl, details);
    return step;
  }

  function recordToolStarted(ev) {
    if (!ev) return;
    const tl = ensureTurnTimeline(ev.turn_index);
    absorbInterimAssistantCard(tl);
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
    step.done = false;
    step.details.classList.add("is-active");
    step.statusBadge.textContent = "执行中";
    step.statusBadge.className = "badge badge-cyan";
    tl.lastActiveTool = ev.tool_name || "tool";
    updateTimelineHeader(tl);
  }

  function appendToolOutputDelta(ev) {
    if (!ev || !ev.chunk) return;
    const tl = ensureTurnTimeline(ev.turn_index);
    const step = ensureToolStep(tl, ev.call_id, ev.tool_name, "", "");
    step.outputText += ev.chunk;
    step.outputNode.textContent = step.outputText;
    step.outputNode.classList.remove("is-hidden");
    step.sizeMeta.textContent = `${utf8ByteLength(step.outputText)}B`;
  }

  function recordToolFinished(ev) {
    if (!ev) return;
    const tl = ensureTurnTimeline(ev.turn_index);
    const step = ensureToolStep(tl, ev.call_id, ev.tool_name, "", "");
    step.done = true;
    step.details.classList.remove("is-active");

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

    const incomingPreview = ev.output_preview ? String(ev.output_preview) : "";
    const existingOutput = step.outputText || "";
    const incomingBytes = utf8ByteLength(incomingPreview);
    const existingBytes = utf8ByteLength(existingOutput);
    const finalOutput =
      existingOutput && existingBytes >= incomingBytes
        ? existingOutput
        : incomingPreview || existingOutput;
    step.outputText = finalOutput;
    step.outputNode.textContent = finalOutput || "(empty)";
    step.outputNode.classList.remove("is-hidden");
    step.sizeMeta.textContent = `${utf8ByteLength(finalOutput)}B`;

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

    if (tl.lastActiveTool === (ev.tool_name || step.toolName)) {
      tl.lastActiveTool = "";
    }
    updateTimelineHeader(tl);
  }

  function formatUsageSummary(meta) {
    if (!meta || typeof meta !== "object") return "";
    const inputTok = Number(meta.input_tokens || 0);
    const cachedTok = Number(meta.cached_input_tokens || 0);
    if (inputTok > 0) {
      return `缓存 ${((cachedTok / inputTok) * 100).toFixed(0)}%`;
    }
    return "";
  }

  function completeTurnTimeline(turnIndex, status, meta) {
    const finalStatus = status || "completed";
    const tl = state.activeTurnTimeline;
    if (tl && (tl.turnIndex !== "active" && turnIndex !== undefined && turnIndex !== null && String(tl.turnIndex) !== String(turnIndex) && !state.liveTurnInFlight)) {
      return;
    }
    finalizeReasoningFold(finalStatus);
    if (!tl) return;
    clearEmptyCompleteTimer(tl);
    tl.pendingInterimCard = null;
    tl.status = finalStatus;
    tl.lastActiveTool = "";
    tl.elapsedLabel = formatDurationLabel(tl.startedAt);
    if (finalStatus === "completed" && meta && typeof meta === "object") {
      tl.usageSummary = formatUsageSummary(meta);
    } else if (finalStatus === "completed" && tl.lastUsage) {
      tl.usageSummary = formatUsageSummary(tl.lastUsage);
    }
    if (tl.toolSteps) {
      for (const step of tl.toolSteps.values()) {
        if (step.details) step.details.classList.remove("is-active");
        if (!step.done) {
          step.done = true;
          if (finalStatus === "failed") {
            step.statusBadge.textContent = "✕ 失败";
            step.statusBadge.className = "badge badge-rose";
            step.details.classList.add("is-error");
          } else if (finalStatus === "cancelled") {
            step.statusBadge.textContent = "■ 已停止";
            step.statusBadge.className = "badge badge-amber";
          } else {
            step.statusBadge.textContent = "✓ 完成";
            step.statusBadge.className = "badge badge-emerald";
          }
        }
      }
    }
    updateTimelineHeader(tl);
    if (!tl.userToggled && state.viewMode !== "geek_tui") {
      setFoldOpen(tl, false);
    }
    state.activeTurnTimeline = null;
  }

  function markTimelineTurnEmptyComplete(usage) {
    finalizeReasoningFold("completed");
    const tl = state.activeTurnTimeline;
    if (!tl) return;
    if (usage && typeof usage === "object") {
      tl.lastUsage = usage;
    }
    clearEmptyCompleteTimer(tl);
    tl.emptyCompleteTimer = setTimeout(() => {
      tl.emptyCompleteTimer = null;
      if (state.activeTurnTimeline === tl) {
        completeTurnTimeline(undefined, "completed", tl.lastUsage);
      }
    }, EMPTY_TURN_SETTLE_MS);
  }

  function finalizePendingTimeline() {
    finalizeReasoningFold("completed");
    if (state.activeTurnTimeline) {
      completeTurnTimeline(undefined, "completed", state.activeTurnTimeline.lastUsage);
    }
  }

  Object.assign(UI, {
    resetTimelineState,
    ensureTurnTimeline,
    recordPromptPlanned,
    appendReasoningDelta,
    finalizeReasoningFold,
    recordToolStarted,
    appendToolOutputDelta,
    recordToolFinished,
    completeTurnTimeline,
    markTimelineTurnEmptyComplete,
    finalizePendingTimeline,
    registerInterimAssistantCard,
  });
})();
