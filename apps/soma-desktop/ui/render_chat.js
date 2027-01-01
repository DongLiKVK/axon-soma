(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { API, MAX_DOM_CARDS, state, el, $, nowTime, shortHash, showToast, appendInlineRich, copyCardText, buildCodeBlock, renderPlainBlocks, renderRichText } = UI;

  function buildFeedActions(card, item) {
    const isAssistant = item.kind === "turn" || item.kind === "plan";
    const isUser = item.kind === "user";
    if (!isAssistant && !isUser) return null;

    const getRaw = () => {
      if (card.dataset.rawText !== undefined) return card.dataset.rawText;
      const fallbackBody = String(item.body || "");
      const isRich =
        item.rich !== false &&
        state.viewMode !== "geek_tui" &&
        (item.kind === "turn" || item.kind === "plan");
      if (isRich && typeof UI.stripThinkBlocks === "function" && /<think(?:ing)?>/i.test(fallbackBody)) {
        return UI.stripThinkBlocks(fallbackBody);
      }
      return fallbackBody;
    };

    const copyBtn = el("button", {
      type: "button",
      className: "feed-action-btn",
      text: "复制",
      "aria-label": "复制消息内容",
    });
    copyBtn.addEventListener("click", () => {
      copyCardText(getRaw(), copyBtn, "复制", "已复制消息");
    });

    const buttons = [copyBtn];
    if (isAssistant) {
      const quoteBtn = el("button", {
        type: "button",
        className: "feed-action-btn",
        text: "引用追问",
        "aria-label": "引用此消息追问",
      });
      quoteBtn.addEventListener("click", () => {
        const input = $("studio-input");
        if (!input) return;
        const snippet = getRaw().trim().split("\n").slice(0, 6).map((l) => `> ${l}`).join("\n");
        input.value = snippet ? `${snippet}\n\n` : "";
        if (typeof UI.saveSessionDraft === "function") UI.saveSessionDraft(state.activeSessionId, input.value);
        if (typeof UI.syncComposerSendState === "function") UI.syncComposerSendState();
        input.focus();
        input.setSelectionRange(input.value.length, input.value.length);
      });
      buttons.push(quoteBtn);
    } else if (isUser) {
      const editBtn = el("button", {
        type: "button",
        className: "feed-action-btn",
        text: "编辑重发",
        "aria-label": "载入到输入框重新编辑发送",
      });
      editBtn.addEventListener("click", () => {
        const input = $("studio-input");
        if (!input) return;
        input.value = getRaw();
        if (typeof UI.saveSessionDraft === "function") UI.saveSessionDraft(state.activeSessionId, input.value);
        if (typeof UI.syncComposerSendState === "function") UI.syncComposerSendState();
        input.focus();
        input.setSelectionRange(input.value.length, input.value.length);
      });
      buttons.push(editBtn);
    }
    return el("div", { className: "feed-actions studio-only" }, buttons);
  }

  const LARGE_CARD_COLLAPSE_CHARS = 4000;
  const LARGE_CARD_PREVIEW_CHARS = 1200;

  function makeCollapsedPreviewText(rawBody) {
    let cutoff = LARGE_CARD_PREVIEW_CHARS;
    const nl = rawBody.lastIndexOf("\n", LARGE_CARD_PREVIEW_CHARS);
    if (nl >= Math.floor(LARGE_CARD_PREVIEW_CHARS * 0.5)) {
      cutoff = nl;
    }
    let preview = rawBody.slice(0, cutoff);
    const fenceMatches = preview.match(/```/g);
    if (fenceMatches && fenceMatches.length % 2 === 1) {
      preview += "\n```";
    }
    return preview;
  }

  function renderAssistantBody(bodyNode, rawText, opts) {
    if (!bodyNode) return;
    const options = opts || {};
    const streaming = Boolean(options.streaming);
    const { thinks, answer } = UI.extractThinkBlocks(rawText);
    if (!thinks.length) {
      if (streaming && typeof UI.renderRichTextIncremental === "function") {
        UI.renderRichTextIncremental(bodyNode, rawText);
      } else {
        renderRichText(bodyNode, rawText);
      }
      return;
    }

    const preservedState = new Map();
    const existingFolds = bodyNode.querySelectorAll("details.reasoning-fold[data-think-idx]");
    for (let i = 0; i < existingFolds.length; i += 1) {
      const node = existingFolds[i];
      if (node.dataset.userToggled === "true" || node.open) {
        preservedState.set(node.dataset.thinkIdx, Boolean(node.open));
      }
    }

    const frag = document.createDocumentFragment();
    for (let i = 0; i < thinks.length; i += 1) {
      const t = thinks[i];
      const idxKey = String(i);
      const isLive = streaming && !t.closed;
      const details = el("details", {
        className: `reasoning-fold is-inline-think${isLive ? " is-thinking" : " is-done"}`,
        "data-think-idx": idxKey,
      });
      if (preservedState.has(idxKey)) {
        details.open = preservedState.get(idxKey);
        details.dataset.userToggled = "true";
      }
      const titleNode = el("span", {
        className: "reasoning-fold-title",
        text: isLive ? "正在思考…" : "已深度思考",
      });
      const previewNode = isLive
        ? el("span", { className: "reasoning-fold-preview", text: UI.previewThinkLine(t.text) })
        : null;
      const metaNode = el("span", {
        className: "reasoning-fold-meta mono",
        text: `${t.text.length} 字`,
      });
      const iconNode = el("span", { className: "reasoning-fold-icon", "aria-hidden": "true" }, [
        UI.createThinkSparkleSvg(),
      ]);
      const summary = el("summary", { className: "reasoning-fold-summary" }, [
        iconNode,
        titleNode,
        previewNode,
        metaNode,
      ]);
      const body = el("div", { className: "reasoning-fold-body" }, [
        el("div", { className: "reasoning-fold-text", text: t.text || "…" }),
      ]);
      details.appendChild(summary);
      details.appendChild(body);
      summary.addEventListener("click", () => {
        details.dataset.userToggled = "true";
      });
      details.addEventListener("toggle", () => {
        if (details.dataset.skipInitialToggle === "true") {
          delete details.dataset.skipInitialToggle;
          return;
        }
        details.dataset.userToggled = "true";
      });
      if (preservedState.has(idxKey) && details.open) {
        details.dataset.skipInitialToggle = "true";
      }
      frag.appendChild(details);
    }

    if (answer) {
      const answerNode = el("div", { className: "assistant-answer-content" });
      if (!streaming && answer.length > LARGE_CARD_COLLAPSE_CHARS) {
        renderRichText(answerNode, makeCollapsedPreviewText(answer));
        const expandBtn = el("button", {
          type: "button",
          className: "feed-expand-full-btn",
          text: `展开完整内容（共 ${answer.length} 字符）`,
        });
        expandBtn.addEventListener("click", () => {
          answerNode.replaceChildren();
          renderRichText(answerNode, answer);
          expandBtn.remove();
        });
        answerNode.appendChild(expandBtn);
      } else {
        renderRichText(answerNode, answer);
      }
      frag.appendChild(answerNode);
    }

    bodyNode.replaceChildren(frag);
  }

  function buildFeedCard(item) {
    const metaItems = item.metaItems || [];
    const rawBody = String(item.body || "");
    const bodyNode = el("div", { className: "feed-body" });
    const isRichAssistant =
      item.rich !== false &&
      state.viewMode !== "geek_tui" &&
      (item.kind === "turn" || item.kind === "plan");
    if (isRichAssistant) {
      const { thinks, answer } = UI.extractThinkBlocks(rawBody);
      if (thinks.length > 0) {
        renderAssistantBody(bodyNode, rawBody, { streaming: false });
      } else if (answer.length > LARGE_CARD_COLLAPSE_CHARS) {
        renderRichText(bodyNode, makeCollapsedPreviewText(answer));
        const expandBtn = el("button", {
          type: "button",
          className: "feed-expand-full-btn",
          text: `展开完整内容（共 ${answer.length} 字符）`,
        });
        expandBtn.addEventListener("click", () => {
          bodyNode.replaceChildren();
          renderRichText(bodyNode, answer);
          expandBtn.remove();
        });
        bodyNode.appendChild(expandBtn);
      } else {
        renderRichText(bodyNode, answer);
      }
    } else if (item.rich !== false && state.viewMode !== "geek_tui") {
      if (rawBody.length > LARGE_CARD_COLLAPSE_CHARS) {
        renderRichText(bodyNode, makeCollapsedPreviewText(rawBody));
        const expandBtn = el("button", {
          type: "button",
          className: "feed-expand-full-btn",
          text: `展开完整内容（共 ${rawBody.length} 字符）`,
        });
        expandBtn.addEventListener("click", () => {
          bodyNode.replaceChildren();
          renderRichText(bodyNode, rawBody);
          expandBtn.remove();
        });
        bodyNode.appendChild(expandBtn);
      } else {
        renderRichText(bodyNode, rawBody);
      }
    } else {
      bodyNode.textContent = rawBody;
    }
    const techNode = metaItems.length
      ? el("details", { className: "tech-details" }, [
          el("summary", { text: "查看技术详情" }),
          el(
            "div",
            { className: "tech-details-body" },
            metaItems.map((m) => el("span", { text: m }))
          ),
        ])
      : null;
    const classes = `feed-card kind-${item.kind}${item.isTechLog ? " is-tech-log" : ""}`;
    const card = el("article", { className: classes }, [
      el("div", { className: "feed-head" }, [
        el("span", { className: "feed-title", text: item.title }),
        el("span", { className: "feed-time", text: item.time }),
      ]),
      bodyNode,
      techNode,
    ]);
    const hasThinkMarkup = /<think(?:ing)?>/i.test(rawBody);
    card.dataset.rawText = isRichAssistant
      ? hasThinkMarkup
        ? UI.stripThinkBlocks(rawBody)
        : UI.stripThinkBlocks(rawBody) || rawBody
      : rawBody;
    card._feedItem = {
      kind: item.kind,
      title: item.title,
      time: item.time,
      body: item.body,
      metaItems: Array.isArray(item.metaItems) ? item.metaItems.slice() : [],
      rich: item.rich !== false,
      isTechLog: Boolean(item.isTechLog),
    };
    const actionsNode = buildFeedActions(card, item);
    if (actionsNode) card.appendChild(actionsNode);
    return card;
  }

  const HOT_WINDOW_CARDS = 24;

  function appendFeed(kind, title, body, metaItems, rich, isTechLog) {
    const item = {
      kind,
      title,
      body,
      metaItems: metaItems || [],
      time: nowTime(),
      rich: rich !== false,
      isTechLog: Boolean(isTechLog),
    };
    if (!item.isTechLog) {
      const wasEmpty = !state.hasConversation;
      state.hasConversation = true;
      UI.syncWelcomeVisibility(wasEmpty);
    }
    state.feedItems.push(item);
    const stream = $("event-stream");
    const card = buildFeedCard(item);
    stream.appendChild(card);
    UI.foldOverflowCards(stream);
    UI.syncDeferredFeedCards(stream);
    UI.scrollStreamToBottom(kind === "user");
    UI.updateDomCap();
    return card;
  }

  function updatePagingBar() {
    const bar = $("stream-paging-bar");
    const info = $("paging-info");
    if (!bar || !info) return;
    if (state.hasMore) {
      bar.classList.remove("is-hidden");
      info.textContent = `total=${state.totalRecords} · oldest_seq=${state.oldestSeq ?? "-"}`;
    } else {
      bar.classList.add("is-hidden");
      info.textContent = "";
    }
  }

  function recordToFeedItem(rec) {
    const ev = rec.event || {};
    if (ev.type === "turn_appended") {
      const segs = Array.isArray(ev.segments) ? ev.segments : [];
      const isUserKind = (k) => k === "user_message" || k === "user";
      const isAssistantKind = (k) => k === "assistant_message" || k === "assistant";
      const visibleSegs = segs.filter(
        (s) => s && (isUserKind(s.kind) || isAssistantKind(s.kind))
      );
      if (visibleSegs.length === 0) {
        return null;
      }
      const metaItems = [
        `seq=${rec.seq}`,
        `turn=#${ev.turn_index}`,
        `sha256=${shortHash(rec.record_sha256)}`,
      ];
      if (visibleSegs.every((s) => isUserKind(s.kind))) {
        const body = visibleSegs.map((s) => String(s.content || "")).join("\n");
        if (!body.trim()) {
          return null;
        }
        return {
          kind: "user",
          title: "你",
          body,
          metaItems,
          time: nowTime(),
          rich: false,
          isTechLog: false,
        };
      }
      if (visibleSegs.every((s) => isAssistantKind(s.kind))) {
        const text = visibleSegs.map((s) => String(s.content || "")).join("\n");
        if (!text.trim() && state.viewMode !== "geek_tui") {
          return null;
        }
        return {
          kind: "turn",
          title: state.viewMode === "geek_tui" ? `SEQ ${rec.seq} · TURN #${ev.turn_index}` : "Soma",
          body: text,
          metaItems,
          time: nowTime(),
          rich: true,
          isTechLog: false,
        };
      }
      const segText = visibleSegs
        .map((s) => String(s.content || ""))
        .filter((part) => part.trim().length > 0)
        .join("\n");
      if (!segText.trim()) {
        return null;
      }
      return {
        kind: "turn",
        title:
          state.viewMode === "geek_tui"
            ? `SEQ ${rec.seq} · TURN #${ev.turn_index}`
            : `Soma · Turn #${ev.turn_index}`,
        body: segText,
        metaItems,
        time: nowTime(),
        rich: true,
        isTechLog: false,
      };
    }
    if (ev.type === "watermark_confirmed" && ev.watermark) {
      return {
        kind: "plan",
        title: `SEQ ${rec.seq} · WATERMARK`,
        body: `Confirmed watermark at turn #${ev.watermark.turn_index}`,
        metaItems: [`prefix=${shortHash(ev.watermark.prefix_sha256)}`],
        time: nowTime(),
        rich: false,
        isTechLog: true,
      };
    }
    return null;
  }

  function resetFeed(detail, page, animate) {
    state.feedItems = [];
    state.streamingCard = null;
    state.reasoningCard = null;
    state.toolOutputCard = null;
    if (state.subagentFeedCards && typeof state.subagentFeedCards.clear === "function") {
      state.subagentFeedCards.clear();
    }
    if (state.approvalCards && typeof state.approvalCards.clear === "function") {
      state.approvalCards.clear();
    }
    if (state.pendingApprovals && typeof state.pendingApprovals.clear === "function") {
      state.pendingApprovals.clear();
    }
    if (state.planReviewCards && typeof state.planReviewCards.clear === "function") {
      state.planReviewCards.clear();
    }
    if (typeof UI.updateApprovalsBadge === "function") UI.updateApprovalsBadge();
    if (typeof UI.updateChatTaskSummaryBar === "function") UI.updateChatTaskSummaryBar();
    {
      const nextSid = (detail && detail.summary && detail.summary.session_id) || state.activeSessionId || "";
      const nextMeta = ensureSessionExecMeta(nextSid);
      const isRun = nextMeta.phase === "running";
      state.turnRunning = isRun;
      state.liveTurnInFlight = Boolean(nextMeta.liveTurnInFlight);
      const abortBtn = $("btn-studio-abort");
      const sendBtn = $("btn-studio-send");
      if (abortBtn) abortBtn.classList.toggle("is-hidden", !isRun);
      if (sendBtn) sendBtn.classList.toggle("is-hidden", isRun);
      pushBrandMotionState();
    }
    state.hasMore = false;
    state.oldestSeq = null;
    state.totalRecords = 0;
    updatePagingBar();
    if (typeof UI.resetTimelineState === "function") UI.resetTimelineState();
    state.hasConversation = false;
    const stream = $("event-stream");
    if (stream) stream.replaceChildren();
    if (!detail) {
      UI.updateDomCap();
      UI.syncWelcomeVisibility(animate);
      return;
    }
    const items = [
      {
        kind: "system",
        title: "SESSION READY",
        body: `Connected to session '${detail.summary.session_id}' (${detail.summary.model_id} · ${detail.summary.provider_id}).`,
        metaItems: [`mode=${detail.summary.mode}`, `seq=${detail.summary.last_seq}`, `turns=${detail.summary.turn_count}`],
        time: nowTime(),
        rich: false,
        isTechLog: true,
      },
    ];
    const records = page && Array.isArray(page.records) ? page.records : [];
    state.hasMore = Boolean(page && page.has_more);
    state.oldestSeq = page ? page.oldest_seq : null;
    state.totalRecords = page ? page.total_records : records.length;
    updatePagingBar();
    for (const rec of records) {
      const item = recordToFeedItem(rec);
      if (item) {
        items.push(item);
      }
    }
    for (const item of items) {
      state.feedItems.push(item);
      if (!item.isTechLog) {
        state.hasConversation = true;
      }
    }
    const liveCap = Math.min(MAX_DOM_CARDS, HOT_WINDOW_CARDS);
    const splitIdx = Math.max(0, items.length - liveCap);
    const coldItems = splitIdx > 0 ? items.slice(0, splitIdx) : [];
    const hotItems = items.slice(splitIdx);

    if (stream) {
      if (coldItems.length > 0) {
        const bucket = UI.ensureOlderTurnsBucket(stream);
        bucket._detachedItems.push(...coldItems);
        UI.updateOlderTurnsBucketLabel(bucket);
      }
      const frag = document.createDocumentFragment();
      for (const item of hotItems) {
        frag.appendChild(buildFeedCard(item));
      }
      stream.appendChild(frag);
      UI.syncDeferredFeedCards(stream);
      UI.scrollStreamToBottom(true);
    }
    UI.updateDomCap();
    UI.syncWelcomeVisibility(animate);
  }

  let olderLoadInFlight = false;

  async function loadOlderRecords() {
    if (olderLoadInFlight || !state.activeSessionId || !state.hasMore || state.oldestSeq === null) {
      return;
    }
    const reqSessionId = state.activeSessionId;
    const reqSelSeq = state.selectionSeq;
    olderLoadInFlight = true;
    try {
      const page = await API.listSessionRecords(reqSessionId, {
        beforeSeq: state.oldestSeq,
        limit: 50,
      });
      if (reqSelSeq !== state.selectionSeq || reqSessionId !== state.activeSessionId) return;
      state.hasMore = Boolean(page.has_more);
      state.oldestSeq = page.oldest_seq;
      state.totalRecords = page.total_records;
      updatePagingBar();
      const existingSeqs = new Set();
      for (const existing of state.feedItems) {
        if (!existing || !Array.isArray(existing.metaItems)) continue;
        for (const m of existing.metaItems) {
          const match = /^seq=(\d+)$/.exec(String(m));
          if (match) existingSeqs.add(Number(match[1]));
        }
      }
      const stream = $("event-stream");
      const olderItems = [];
      for (const rec of page.records || []) {
        const recSeq = Number(rec && rec.seq);
        if (Number.isFinite(recSeq)) {
          if (existingSeqs.has(recSeq)) continue;
          existingSeqs.add(recSeq);
        }
        const item = recordToFeedItem(rec);
        if (!item) continue;
        olderItems.push(item);
        if (!item.isTechLog) {
          state.hasConversation = true;
        }
      }
      if (olderItems.length > 0) {
        state.feedItems.unshift(...olderItems);
        if (stream) {
          const bucket = UI.ensureOlderTurnsBucket(stream);
          bucket._detachedItems.unshift(...olderItems);
          UI.updateOlderTurnsBucketLabel(bucket);
          UI.syncDeferredFeedCards(stream);
        }
        UI.syncWelcomeVisibility(false);
      }
      UI.updateDomCap();
    } catch (err) {
      if (reqSelSeq !== state.selectionSeq || reqSessionId !== state.activeSessionId) return;
      showToast(`加载历史失败: ${err.message}`, true);
    } finally {
      olderLoadInFlight = false;
    }
  }

  const PERMISSION_LABELS_ZH = {
    plan_only: "只读",
    safe_auto: "智能护栏",
    auto_edit: "自动放行",
    ask_all: "每次确认",
  };

  function formatPermissionLabel(mode) {
    const raw = String(mode || "safe_auto").trim();
    return PERMISSION_LABELS_ZH[raw] || raw;
  }

  function formatStudioSandboxLabel(raw) {
    const text = String(raw || "").trim();
    if (!text) return "沙箱检测中";
    if (
      text === "LPAC+Job" ||
      text === "bwrap" ||
      text === "Seatbelt" ||
      text === "OCI"
    ) {
      return "沙箱正常";
    }
    if (text === "沙箱 · 检测中") return "沙箱检测中";
    if (text === "沙箱关闭") return "沙箱未开启";
    return text;
  }

  function formatStudioLspLabel(raw) {
    const text = String(raw || "").trim();
    if (!text || text === "LSP · 0/0") return "代码检查";
    if (text === "LSP · 离线") return "检查离线";
    const match = /^LSP:\s*(.+?)\s*·\s*(\d+)\/(\d+)$/.exec(text);
    if (!match) return text;
    const names = match[1].trim();
    const errors = Number(match[2] || 0);
    const warnings = Number(match[3] || 0);
    if (errors > 0 && warnings > 0) return `代码 ${errors} 错 ${warnings} 警`;
    if (errors > 0) return `代码错误 ${errors}`;
    if (warnings > 0) return `代码警告 ${warnings}`;
    if (!names || names === "无" || names.endsWith("未就绪")) return "代码检查";
    return "代码检查正常";
  }

  let studioLabelObserversInstalled = false;
  let lastPoolWorkersSnapshot = [];

  const VALID_SESSION_PHASES = new Set([
    "idle",
    "running",
    "waiting_approval",
    "paused",
    "completed",
    "failed",
    "cancelled",
  ]);
  const PROFILE_DISPLAY_LABELS = {
    light: "轻载",
    balanced: "均衡",
    full: "极限全速",
  };

  function ensureSessionExecMeta(sessionId) {
    const meta = UI.getSessionMeta(sessionId);
    if (!VALID_SESSION_PHASES.has(meta.phase)) {
      meta.phase = meta.running ? "running" : "idle";
    }
    if (typeof meta.hasRealResult !== "boolean") meta.hasRealResult = false;
    if (typeof meta.lastResultSummary !== "string") meta.lastResultSummary = "";
    if (meta.lastTurnIndex === undefined) meta.lastTurnIndex = null;
    if (typeof meta.wasRunningBeforeApproval !== "boolean") meta.wasRunningBeforeApproval = false;
    if (typeof meta.liveTurnInFlight !== "boolean") meta.liveTurnInFlight = false;
    return meta;
  }

  function countActiveSessionPendingApprovals(activeSid) {
    if (!(state.pendingApprovals instanceof Map) || !activeSid) return 0;
    let count = 0;
    for (const appr of state.pendingApprovals.values()) {
      if (!appr || !appr.session_id || String(appr.session_id).trim() === activeSid) {
        count += 1;
      }
    }
    return count;
  }

  function resolveActiveSessionPhase() {
    const activeSid = String(state.activeSessionId || "").trim();
    const meta = ensureSessionExecMeta(activeSid);
    const pendingCount = countActiveSessionPendingApprovals(activeSid);
    if (pendingCount > 0) return { phase: "waiting_approval", pendingCount, meta };
    if (meta.phase === "waiting_approval" && (meta.running || state.turnRunning || meta.liveTurnInFlight)) {
      return { phase: "running", pendingCount: 0, meta };
    }
    if (VALID_SESSION_PHASES.has(meta.phase)) {
      return { phase: meta.phase, pendingCount: 0, meta };
    }
    return { phase: state.turnRunning ? "running" : "idle", pendingCount: 0, meta };
  }

  function pushBrandMotionState() {
    if (typeof UI.syncBrandMotion !== "function") return;
    const confirmed =
      typeof UI.getConfirmedProfile === "function"
        ? UI.getConfirmedProfile()
        : state.confirmedProfile || null;
    const poolConnected =
      state.engineAvailable === true &&
      Boolean(!confirmed || confirmed.status !== "disconnected");
    const confirmedTier =
      poolConnected &&
      confirmed &&
      confirmed.status === "confirmed" &&
      (confirmed.tier === "light" || confirmed.tier === "balanced" || confirmed.tier === "full")
        ? confirmed.tier
        : null;
    const tierStatusText = confirmedTier
      ? PROFILE_DISPLAY_LABELS[confirmedTier] || confirmedTier
      : !poolConnected || (confirmed && confirmed.status === "disconnected")
        ? "单机模式"
        : "档位未知";

    const { phase, pendingCount, meta } = resolveActiveSessionPhase();
    const executing =
      phase === "running" &&
      pendingCount === 0 &&
      Boolean(meta.running || state.turnRunning || meta.liveTurnInFlight);

    let localStatusText = "本地就绪";
    if (phase === "running") localStatusText = "本地回合执行中";
    else if (phase === "waiting_approval") {
      localStatusText = pendingCount > 0 ? `等待审批（${pendingCount} 项）` : "等待审批";
    } else if (phase === "paused") localStatusText = "本地回合已暂停";
    else if (phase === "completed") {
      localStatusText = meta.hasRealResult ? "本地回合已完成" : "本地回合结束";
    } else if (phase === "failed") localStatusText = "本地回合失败";
    else if (phase === "cancelled") localStatusText = "本地回合已取消";

    UI.syncBrandMotion({
      tier: confirmedTier,
      executing,
      phase,
      poolConnected,
      localStatusText,
      tierStatusText,
    });
  }

  function setSessionPhase(sessionId, nextPhase, opts) {
    const sid = String(sessionId || state.activeSessionId || "").trim();
    const phase = VALID_SESSION_PHASES.has(nextPhase) ? nextPhase : "idle";
    const meta = ensureSessionExecMeta(sid);
    meta.phase = phase;
    meta.running = phase === "running";
    if (opts && typeof opts === "object") {
      if (Object.prototype.hasOwnProperty.call(opts, "hasRealResult")) {
        meta.hasRealResult = Boolean(opts.hasRealResult);
      }
      if (opts.resultSummary !== undefined) {
        meta.lastResultSummary = String(opts.resultSummary || "");
      }
      if (opts.turnIndex !== undefined) {
        meta.lastTurnIndex = opts.turnIndex;
      }
    }
    if (sid && sid === state.activeSessionId) {
      const isRun = phase === "running";
      state.turnRunning = isRun;
      const abortBtn = $("btn-studio-abort");
      const sendBtn = $("btn-studio-send");
      if (abortBtn) abortBtn.classList.toggle("is-hidden", !isRun);
      if (sendBtn) sendBtn.classList.toggle("is-hidden", isRun);
      updateChatTaskSummaryBar();
      pushBrandMotionState();
    }
    return meta;
  }

  function scrollToLatestSessionResult() {
    const stream = $("event-stream");
    if (!stream) return false;
    const cards = stream.querySelectorAll(".feed-card.kind-turn:not(.is-tech-log)");
    if (!cards.length) return false;
    const last = cards[cards.length - 1];
    if (last && typeof last.scrollIntoView === "function") {
      last.scrollIntoView({ behavior: "smooth", block: "center" });
      return true;
    }
    return false;
  }

  function updateChatTaskSummaryBar(swarmSnapshot) {
    if (swarmSnapshot === null) {
      lastPoolWorkersSnapshot = [];
    } else if (swarmSnapshot && typeof swarmSnapshot === "object") {
      lastPoolWorkersSnapshot =
        swarmSnapshot.valid !== false && Array.isArray(swarmSnapshot.workers)
          ? swarmSnapshot.workers
          : [];
    }
    const bar = $("chat-task-summary-bar");
    if (!bar) return;
    if (state.viewMode === "geek_tui") {
      bar.replaceChildren();
      bar.classList.add("is-hidden");
      return;
    }

    const activeSid = String(state.activeSessionId || "").trim();
    const { phase, pendingCount, meta } = resolveActiveSessionPhase();

    // Only include workers that have a PROVEN session_id matching activeSid.
    // Pool-wide workers without verified session_id MUST NEVER appear here.
    const verifiedSessionWorkers =
      activeSid && state.engineAvailable !== false && state.swarmProjectionValid !== false
        ? lastPoolWorkersSnapshot.filter(
            (w) => w && w.session_id && String(w.session_id).trim() === activeSid
          )
        : [];
    const runningWorkers = verifiedSessionWorkers.filter((w) => w.state === "running").length;
    const needsHumanWorkers = verifiedSessionWorkers.filter((w) => w.state === "needs_human").length;

    const annOwnedByCurrent =
      !state.annotationsSessionId || state.annotationsSessionId === activeSid;
    const annCount =
      annOwnedByCurrent && Array.isArray(state.annotations) ? state.annotations.length : 0;

    const reviewOwnedByCurrent =
      !state.reviewDiffSessionId || state.reviewDiffSessionId === activeSid;
    const reviewFiles =
      reviewOwnedByCurrent && state.reviewDiffData
        ? Array.isArray(state.reviewDiffData.files)
          ? state.reviewDiffData.files
          : Array.isArray(state.reviewDiffData.changed_files)
            ? state.reviewDiffData.changed_files
            : []
        : [];
    const changedFilesCount = reviewFiles.length;

    const chips = [];
    const actions = [];

    // Summary bar only surfaces actionable, session-proven entries so it never
    // redundantly repeats "回合执行中" right below #synoe-session-brand-badge.
    if (phase === "completed" && meta.hasRealResult) {
      chips.push(el("span", { className: "badge badge-emerald", text: "已完成" }));
      const resBtn = el("button", {
        type: "button",
        className: "btn btn-ghost btn-xs",
        text: "查看结果",
      });
      resBtn.addEventListener("click", () => {
        scrollToLatestSessionResult();
      });
      actions.push(resBtn);
    }

    if (pendingCount > 0 || phase === "waiting_approval") {
      chips.push(
        el("span", {
          className: "badge badge-amber",
          text: pendingCount > 0 ? `待审 ${pendingCount} 项` : "等待审批",
        })
      );
      const btn = el("button", {
        type: "button",
        className: "btn btn-ghost btn-xs",
        text: "查看审批",
      });
      btn.addEventListener("click", () => {
        if (typeof UI.scrollToLatestApproval === "function") {
          if (typeof UI.setInspectorOpen === "function") UI.setInspectorOpen(false);
          UI.scrollToLatestApproval();
        } else if (typeof UI.setCompanionOpen === "function") {
          UI.setCompanionOpen(true, "waiting");
        }
      });
      actions.push(btn);
    }

    if (runningWorkers > 0 || needsHumanWorkers > 0) {
      const swarmParts = [];
      if (runningWorkers > 0) swarmParts.push(`${runningWorkers} 运行`);
      if (needsHumanWorkers > 0) swarmParts.push(`${needsHumanWorkers} 待人工`);
      chips.push(
        el("span", {
          className: `badge ${needsHumanWorkers > 0 ? "badge-amber" : "badge-subtle"}`,
          text: `协作 ${swarmParts.join(" · ")}`,
        })
      );
      const btn = el("button", {
        type: "button",
        className: "btn btn-ghost btn-xs",
        text: "算力",
      });
      btn.addEventListener("click", () => {
        if (typeof UI.setInspectorOpen === "function") UI.setInspectorOpen(true, "dispatch");
      });
      actions.push(btn);
    }
    if (annCount > 0 || changedFilesCount > 0) {
      const revParts = [];
      if (changedFilesCount > 0) revParts.push(`${changedFilesCount} 变更`);
      if (annCount > 0) revParts.push(`${annCount} 批注`);
      chips.push(el("span", { className: "badge badge-subtle", text: revParts.join(" · ") }));
      const btn = el("button", {
        type: "button",
        className: "btn btn-ghost btn-xs",
        text: "评审",
      });
      btn.addEventListener("click", () => {
        if (typeof UI.openReviewWorkbench === "function") UI.openReviewWorkbench();
        else if (typeof UI.setInspectorOpen === "function") UI.setInspectorOpen(true, "tools");
      });
      actions.push(btn);
    }

    if (!chips.length) {
      bar.replaceChildren();
      bar.classList.add("is-hidden");
      return;
    }

    const itemsWrap = el("div", { className: "chat-task-summary-items" }, chips);
    itemsWrap.style.display = "flex";
    itemsWrap.style.alignItems = "center";
    itemsWrap.style.gap = "6px";
    itemsWrap.style.flexWrap = "wrap";
    itemsWrap.style.minWidth = "0";

    const actionsWrap = actions.length
      ? el("div", { className: "chat-task-summary-actions" }, actions)
      : null;
    if (actionsWrap) {
      actionsWrap.style.display = "flex";
      actionsWrap.style.alignItems = "center";
      actionsWrap.style.gap = "4px";
      actionsWrap.style.flexShrink = "0";
    }

    bar.replaceChildren(itemsWrap, ...(actionsWrap ? [actionsWrap] : []));
    bar.classList.remove("is-hidden");
  }

  function installStudioLabelObservers() {
    if (studioLabelObserversInstalled || typeof MutationObserver !== "function") return;
    const bindings = [
      ["topbar-permission-pill-label", formatPermissionLabel],
      ["sandbox-pill-label", formatStudioSandboxLabel],
      ["lsp-status-label", formatStudioLspLabel],
    ];
    let attached = 0;
    for (const [id, formatter] of bindings) {
      const node = $(id);
      if (!node) continue;
      attached += 1;
      const sync = () => {
        const next = formatter(node.textContent);
        if (node.textContent !== next) node.textContent = next;
      };
      sync();
      const observer = new MutationObserver(sync);
      observer.observe(node, { characterData: true, childList: true, subtree: true });
    }
    for (const badgeId of ["ribbon-approvals", "nav-review-badge"]) {
      const node = $(badgeId);
      if (!node) continue;
      const summaryObs = new MutationObserver(() => updateChatTaskSummaryBar());
      summaryObs.observe(node, {
        characterData: true,
        childList: true,
        subtree: true,
        attributes: true,
        attributeFilter: ["class"],
      });
    }
    if (attached > 0) studioLabelObserversInstalled = true;
  }

  function normalizeWorkspaceKey(raw) {
    let s = String(raw || "").trim();
    if (s.startsWith("\\\\?\\UNC\\")) s = `\\\\${s.slice(8)}`;
    else if (s.startsWith("\\\\?\\")) s = s.slice(4);
    s = s.replace(/\\/g, "/").replace(/\/+$/, "");
    if (/^[a-zA-Z]:\//.test(s) || /^[a-zA-Z]:$/.test(s)) s = s.toLowerCase();
    return s;
  }

  function cleanWorkspaceDisplay(raw) {
    let s = String(raw || "").trim();
    if (s.startsWith("\\\\?\\UNC\\")) s = `\\\\${s.slice(8)}`;
    else if (s.startsWith("\\\\?\\")) s = s.slice(4);
    return s;
  }

  function syncPermissionUi(mode) {
    const raw = String(mode || "safe_auto").trim();
    if (raw !== "plan_only") {
      state.lastNonPlanPermissionMode = raw;
    }
    const permZh = formatPermissionLabel(raw);
    const topPerm = $("topbar-permission-pill-label");
    if (topPerm) topPerm.textContent = permZh;
    const topPermBtn = $("topbar-permission-pill");
    if (topPermBtn) {
      topPermBtn.title = `当前权限：${permZh}（${raw}）· 点击切换或按 Shift+Tab`;
      topPermBtn.classList.toggle("is-plan-active", raw === "plan_only");
    }
    const geekPerm = $("geek-permission-pill-label");
    if (geekPerm) geekPerm.textContent = raw;
    const geekMetaPerm = $("geek-meta-perm");
    if (geekMetaPerm) geekMetaPerm.textContent = raw;
    document.querySelectorAll("[data-perm-mode]").forEach((btn) => {
      const isActive = btn.dataset.permMode === raw;
      btn.classList.toggle("is-active", isActive);
      btn.setAttribute("aria-pressed", String(isActive));
    });
    const planChip = $("composer-plan-chip");
    if (planChip) {
      planChip.classList.toggle("is-hidden", raw !== "plan_only");
    }
    const studioInput = $("studio-input");
    if (studioInput) {
      studioInput.placeholder =
        raw === "plan_only" ? "描述任务以生成只读规划方案…" : "问问 Soma";
    }
  }

  const PINNED_SESSIONS_KEY = "soma.pinnedSessions.v1";
  const ARCHIVED_SESSIONS_KEY = "soma.archivedSessions.v1";
  const SESSION_ALIASES_KEY = "soma.sessionAliases.v1";
  const MAX_VISIBLE_PER_WS = 5;
  const SVG_NS = "http://www.w3.org/2000/svg";

  function loadStringSet(key) {
    try {
      const raw = localStorage.getItem(key);
      if (!raw) return new Set();
      const parsed = JSON.parse(raw);
      return Array.isArray(parsed) ? new Set(parsed.map(String)) : new Set();
    } catch {
      return new Set();
    }
  }

  function saveStringSet(key, set) {
    try {
      localStorage.setItem(key, JSON.stringify(Array.from(set)));
    } catch {}
  }

  function loadSessionAliases() {
    try {
      const raw = localStorage.getItem(SESSION_ALIASES_KEY);
      if (!raw) return {};
      const parsed = JSON.parse(raw);
      return parsed && typeof parsed === "object" ? parsed : {};
    } catch {
      return {};
    }
  }

  function setSessionAlias(sessionId, title) {
    const aliases = loadSessionAliases();
    const clean = String(title || "").trim();
    if (clean) aliases[sessionId] = clean;
    else delete aliases[sessionId];
    try {
      localStorage.setItem(SESSION_ALIASES_KEY, JSON.stringify(aliases));
    } catch {}
    renderSessions();
  }

  function togglePinSession(sessionId) {
    const set = loadStringSet(PINNED_SESSIONS_KEY);
    if (set.has(sessionId)) set.delete(sessionId);
    else set.add(sessionId);
    saveStringSet(PINNED_SESSIONS_KEY, set);
    showToast(set.has(sessionId) ? "已置顶会话" : "已取消置顶");
    renderSessions();
  }

  function isSessionArchived(sessionId) {
    return Boolean(sessionId && loadStringSet(ARCHIVED_SESSIONS_KEY).has(sessionId));
  }

  function toggleArchiveSession(sessionId) {
    const set = loadStringSet(ARCHIVED_SESSIONS_KEY);
    const archiving = !set.has(sessionId);
    if (!archiving) {
      set.delete(sessionId);
      showToast("已恢复会话");
    } else {
      set.add(sessionId);
      showToast("已归档会话（可在筛选切换至「已归档」查看）");
    }
    saveStringSet(ARCHIVED_SESSIONS_KEY, set);
    renderSessions();
    if (archiving && sessionId === state.activeSessionId && typeof UI.createQuickSession === "function") {
      void UI.createQuickSession();
    }
  }

  function openSessionMorePopover(sessionId, currentTitle, anchorBtn) {
    const pop = $("session-more-popover");
    if (!pop) return;
    pop.dataset.sessionId = sessionId;
    const titleEl = $("session-more-title");
    if (titleEl) titleEl.textContent = currentTitle || sessionId;
    const renameIn = $("session-rename-input");
    if (renameIn) renameIn.value = loadSessionAliases()[sessionId] || "";
    const pinBtn = $("btn-session-more-pin");
    if (pinBtn) {
      const pinned = loadStringSet(PINNED_SESSIONS_KEY).has(sessionId);
      const lbl = pinBtn.querySelector(".popover-item-label");
      if (lbl) lbl.textContent = pinned ? "取消置顶" : "置顶会话";
    }
    const archBtn = $("btn-session-more-archive");
    if (archBtn) {
      const archived = loadStringSet(ARCHIVED_SESSIONS_KEY).has(sessionId);
      const lbl = archBtn.querySelector(".popover-item-label");
      if (lbl) lbl.textContent = archived ? "恢复会话" : "归档会话";
    }
    if (anchorBtn && typeof anchorBtn.getBoundingClientRect === "function") {
      const r = anchorBtn.getBoundingClientRect();
      pop.style.left = `${Math.min(window.innerWidth - 260, Math.max(12, r.left))}px`;
      pop.style.top = `${Math.min(window.innerHeight - 230, Math.max(12, r.bottom + 4))}px`;
    }
    if (typeof pop.showPopover === "function") {
      pop.showPopover();
    }
    if (renameIn) renameIn.focus();
  }

  function makeMiniSvg(paths, viewBox = "0 0 24 24", cls = "") {
    const svg = document.createElementNS(SVG_NS, "svg");
    svg.setAttribute("width", "14");
    svg.setAttribute("height", "14");
    svg.setAttribute("viewBox", viewBox);
    svg.setAttribute("fill", "none");
    svg.setAttribute("stroke", "currentColor");
    svg.setAttribute("stroke-width", "1.8");
    svg.setAttribute("stroke-linecap", "round");
    svg.setAttribute("stroke-linejoin", "round");
    svg.setAttribute("aria-hidden", "true");
    if (cls) svg.setAttribute("class", cls);
    for (const def of paths) {
      const node = document.createElementNS(SVG_NS, def.tag || "path");
      for (const [k, v] of Object.entries(def)) {
        if (k !== "tag") node.setAttribute(k, String(v));
      }
      svg.appendChild(node);
    }
    return svg;
  }

  function folderIconSvg(isCurrentWs) {
    return makeMiniSvg(
      [{ tag: "path", d: "M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2Z" }],
      "0 0 24 24",
      `ws-folder-icon${isCurrentWs ? " is-current-ws" : ""}`
    );
  }

  function pinIconSvg() {
    return makeMiniSvg([
      { tag: "path", d: "M12 17v5" },
      { tag: "path", d: "M9 10.76a2 2 0 0 1-1.11 1.79l-1.78.9A2 2 0 0 0 5 15.24V16a1 1 0 0 0 1 1h12a1 1 0 0 0 1-1v-.76a2 2 0 0 0-1.11-1.79l-1.78-.9A2 2 0 0 1 15 10.76V7a1 1 0 0 1 1-1 1 1 0 0 0 1-1V4a1 1 0 0 0-1-1H8a1 1 0 0 0-1 1v1a1 1 0 0 0 1 1 1 1 0 0 1 1 1z" },
    ]);
  }

  function archiveIconSvg() {
    return makeMiniSvg([
      { tag: "rect", x: "2", y: "4", width: "20", height: "5", rx: "1" },
      { tag: "path", d: "M4 9v9a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V9" },
      { tag: "line", x1: "10", y1: "13", x2: "14", y2: "13" },
    ]);
  }

  function formatRelativeTime(tsMs, turnCount) {
    const n = Number(tsMs || 0);
    const safeTurns = Number.isFinite(Number(turnCount)) ? Math.max(0, Math.round(Number(turnCount))) : 0;
    if (!Number.isFinite(n) || n <= 0) {
      return safeTurns > 0 ? `${safeTurns}轮` : "";
    }
    const diffSec = Math.max(0, Math.floor((Date.now() - n) / 1000));
    if (diffSec < 60) return "刚刚";
    const diffMin = Math.floor(diffSec / 60);
    if (diffMin < 60) return `${diffMin}分`;
    const diffHr = Math.floor(diffMin / 60);
    if (diffHr < 24) return `${diffHr}时`;
    const diffDay = Math.floor(diffHr / 24);
    if (diffDay < 365) return `${diffDay}天`;
    return `${Math.floor(diffDay / 365)}年`;
  }

  Object.assign(UI, {
    setSessionAlias,
    togglePinSession,
    toggleArchiveSession,
    isSessionArchived,
  });

  function renderSessions() {
    const list = $("session-list");
    if (!list) return;
    list.replaceChildren();

    const pinnedSet = loadStringSet(PINNED_SESSIONS_KEY);
    const archivedSet = loadStringSet(ARCHIVED_SESSIONS_KEY);
    const aliases = loadSessionAliases();
    const filterMode = state.sidebarSessionFilterMode || "active";
    const sortMode = state.sidebarWorkspaceSort || "recent";
    const filter = (state.sessionFilter || "").trim().toLowerCase();

    const overviewChip = $("sessions-overview-summary");
    if (overviewChip) {
      let runningCount = 0;
      let pendingCount = 0;
      for (const s of state.sessions) {
        const meta = UI.getSessionMeta(s.session_id);
        if (meta.running || (s.session_id === state.activeSessionId && state.turnRunning)) {
          runningCount += 1;
        }
        pendingCount +=
          s.session_id === state.activeSessionId
            ? state.pendingApprovals.size
            : meta.pendingApprovals || 0;
      }
      const parts = [`${state.sessions.length} 会话`];
      if (runningCount > 0) parts.push(`${runningCount} 运行`);
      if (pendingCount > 0) parts.push(`${pendingCount} 待审`);
      overviewChip.textContent = parts.join(" · ");
    }

    const activeWsKey = normalizeWorkspaceKey(state.workspaceRoot || "");
    const groupsMap = new Map();
    const ensureGroup = (rawWs, isPinnedWs) => {
      const displayWs = cleanWorkspaceDisplay(rawWs || "");
      const key = normalizeWorkspaceKey(displayWs) || "__default__";
      let group = groupsMap.get(key);
      if (!group) {
        const label = displayWs
          ? (typeof UI.workspaceBasename === "function" ? UI.workspaceBasename(displayWs) : displayWs)
          : "当前工作区";
        group = { key, displayWs, label, items: [], hasActive: false, isPinnedWs: Boolean(isPinnedWs) };
        groupsMap.set(key, group);
      } else if (isPinnedWs) {
        group.isPinnedWs = true;
      }
      return group;
    };

    // 1. Seed user-added/pinned workspaces (so 0-session folders stay visible!)
    const pinnedWsList = typeof UI.loadPinnedWorkspaces === "function" ? UI.loadPinnedWorkspaces() : [];
    for (const pw of pinnedWsList) {
      if (pw && pw.path) ensureGroup(pw.path, true);
    }
    // 2. Ensure active workspace always appears.
    if (state.workspaceRoot) ensureGroup(state.workspaceRoot, true);

    // 3. Distribute sessions into their workspace group after filterMode & search.
    for (const s of state.sessions) {
      const isArchived = archivedSet.has(s.session_id);
      const isPinned = pinnedSet.has(s.session_id);
      if (filterMode === "active" && isArchived) continue;
      if (filterMode === "pinned" && (!isPinned || isArchived)) continue;
      if (filterMode === "archived" && !isArchived) continue;

      const displayWs = cleanWorkspaceDisplay(s.workspace_root || state.workspaceRoot || "");
      const wsName = displayWs ? UI.workspaceBasename(displayWs) : "";
      const alias = aliases[s.session_id] || "";
      if (filter) {
        const hay = [s.session_id, s.title, alias, displayWs, wsName]
          .filter(Boolean)
          .join(" ")
          .toLowerCase();
        if (!hay.includes(filter)) continue;
      }
      const group = ensureGroup(displayWs, false);
      if (s.session_id === state.activeSessionId) group.hasActive = true;
      group.items.push(s);
    }

    let groups = Array.from(groupsMap.values());
    if (filter) {
      groups = groups.filter((g) => {
        if (g.items.length > 0) return true;
        return `${g.label} ${g.displayWs}`.toLowerCase().includes(filter);
      });
    } else if (filterMode === "pinned" || filterMode === "archived") {
      groups = groups.filter((g) => g.items.length > 0);
    }

    if (!groups.length) {
      const msg = filter
        ? "无匹配工作区或对话"
        : filterMode === "pinned"
          ? "暂无置顶会话"
          : filterMode === "archived"
            ? "暂无归档会话"
            : "点击上方 + 添加本地工作区";
      list.appendChild(el("div", { className: "empty-hint", text: msg }));
      return;
    }

    groups.sort((a, b) => {
      if (sortMode === "name") return a.label.localeCompare(b.label);
      const aPri = activeWsKey && a.key === activeWsKey ? 0 : a.hasActive ? 1 : a.items.length > 0 ? 2 : 3;
      const bPri = activeWsKey && b.key === activeWsKey ? 0 : b.hasActive ? 1 : b.items.length > 0 ? 2 : 3;
      if (aPri !== bPri) return aPri - bPri;
      return a.label.localeCompare(b.label);
    });

    const collapsedSet = state.collapsedWorkspaceGroups || (state.collapsedWorkspaceGroups = new Set());
    const expandedSet =
      state.expandedWorkspaceSessionGroups || (state.expandedWorkspaceSessionGroups = new Set());

    for (const group of groups) {
      const isCurrentWs = Boolean(activeWsKey && group.key === activeWsKey);
      const isCollapsed = !filter && collapsedSet.has(group.key);

      const groupWrap = el("div", {
        className: `session-group${isCurrentWs ? " is-current-ws" : ""}${isCollapsed ? " is-collapsed" : ""}`,
      });

      const headBtn = el(
        "button",
        {
          type: "button",
          className: "session-group-header",
          title: group.displayWs || group.label,
          "aria-expanded": String(!isCollapsed),
        },
        [
          folderIconSvg(isCurrentWs),
          el("span", { className: "session-group-name", text: group.label }),
        ]
      );
      headBtn.addEventListener("click", () => {
        if (!isCurrentWs && group.displayWs && typeof UI.switchWorkspaceToPath === "function") {
          collapsedSet.delete(group.key);
          UI.switchWorkspaceToPath(group.displayWs, false);
          return;
        }
        if (collapsedSet.has(group.key)) collapsedSet.delete(group.key);
        else collapsedSet.add(group.key);
        renderSessions();
      });

      const addChatBtn = el("button", {
        type: "button",
        className: "icon-btn icon-btn-xs ws-group-act-btn",
        text: "+",
        title: `在「${group.label}」新建对话`,
        "aria-label": `在 ${group.label} 新建对话`,
      });
      addChatBtn.addEventListener("click", (e) => {
        e.stopPropagation();
        if (typeof UI.createQuickSessionInWorkspace === "function") {
          UI.createQuickSessionInWorkspace(group.displayWs);
        }
      });

      const canRemoveWs = group.displayWs && (groups.length > 1) && (!isCurrentWs || group.items.length === 0);
      const removeWsBtn = canRemoveWs
        ? el("button", {
            type: "button",
            className: "icon-btn icon-btn-xs ws-group-act-btn ws-group-remove-btn",
            text: "×",
            title: `从工作区列表移除「${group.label}」（不删除本地文件）`,
            "aria-label": `移除工作区 ${group.label}`,
          })
        : null;
      if (removeWsBtn) {
        removeWsBtn.addEventListener("click", (e) => {
          e.stopPropagation();
          if (typeof UI.removePinnedWorkspace === "function") {
            UI.removePinnedWorkspace(group.displayWs);
            showToast(`已从列表移除 ${group.label}（本地文件未删除）`);
          }
        });
      }

      const headWrap = el("div", { className: "session-group-header-wrap" }, [
        headBtn,
        el("div", { className: "ws-group-hover-actions" }, [addChatBtn, removeWsBtn]),
      ]);
      groupWrap.appendChild(headWrap);

      if (!isCollapsed && group.items.length > 0) {
        const sortedItems = [...group.items].sort((a, b) => {
          const ap = pinnedSet.has(a.session_id) ? 0 : 1;
          const bp = pinnedSet.has(b.session_id) ? 0 : 1;
          if (ap !== bp) return ap - bp;
          const at = Number(a.updated_at_ms || a.last_activity_ms || a.created_at_ms || 0);
          const bt = Number(b.updated_at_ms || b.last_activity_ms || b.created_at_ms || 0);
          if (bt !== at) return bt - at;
          return Number(b.turn_count || 0) - Number(a.turn_count || 0);
        });

        const shouldFold = !filter && sortedItems.length > MAX_VISIBLE_PER_WS && !expandedSet.has(group.key);
        let visibleItems = sortedItems;
        if (shouldFold) {
          visibleItems = sortedItems.slice(0, MAX_VISIBLE_PER_WS);
          const activeItem = sortedItems.find((x) => x.session_id === state.activeSessionId);
          if (activeItem && !visibleItems.includes(activeItem)) {
            visibleItems[MAX_VISIBLE_PER_WS - 1] = activeItem;
          }
        }

        const itemsBox = el("div", { className: "session-group-items" });
        for (const s of visibleItems) {
          const active = s.session_id === state.activeSessionId;
          const pendingSwitch = Boolean(
            state.pendingSessionId && s.session_id === state.pendingSessionId && !active
          );
          const isPinned = pinnedSet.has(s.session_id);
          const isArchived = archivedSet.has(s.session_id);
          const meta = UI.getSessionMeta(s.session_id);
          if (s.permission_mode) meta.permissionMode = s.permission_mode;
          const isRunning = Boolean(meta.running || (active && state.turnRunning));
          const pendingApprovals = active
            ? state.pendingApprovals.size
            : Number(meta.pendingApprovals || 0);
          const dotCls =
            pendingApprovals > 0 ? "is-pending" : isRunning ? "is-busy" : "is-idle";
          const dotLabel = pendingApprovals > 0
            ? `待审批 ${pendingApprovals}`
            : isRunning
              ? "运行中"
              : "空闲就绪";
          const permMode = String(s.permission_mode || meta.permissionMode || "safe_auto");
          const permZh = formatPermissionLabel(permMode);
          const turnCount = Number(s.turn_count || 0);
          const primaryLabel = aliases[s.session_id] || s.title || (window.SomaUI.state.engineeringSessions?.has(s.session_id) ? "协议验证 · " + (s.session_id === "default" ? "默认" : s.session_id.slice(-6)) : turnCount > 0 ? s.session_id : "新对话 · " + (s.session_id === "default" ? "默认" : s.session_id.slice(-6)));
          const relTime = formatRelativeTime(
            s.updated_at_ms || s.last_activity_ms || s.created_at_ms || 0,
            turnCount
          );

          const statusBadge =
            pendingApprovals > 0
              ? el("span", {
                  className: "badge badge-amber session-approval-badge",
                  text: `${pendingApprovals}待审`,
                })
              : isRunning
                ? el("span", {
                    className: "badge badge-cyan session-running-badge",
                    text: "运行",
                  })
                : null;

          const metaNodes = [];
          if (statusBadge) metaNodes.push(statusBadge);
          else if (relTime) metaNodes.push(el("span", { className: "session-rel-time", text: relTime }));
          const metaWrap = metaNodes.length
            ? el("span", { className: "session-item-meta" }, metaNodes)
            : null;
          const timeHint = relTime ? ` · ${relTime}` : "";

          const btn = el(
            "button",
            {
              type: "button",
              className: `session-item${active ? " is-active" : ""}${pendingSwitch ? " is-pending-switch" : ""}${isPinned ? " is-pinned" : ""}`,
              "aria-current": active ? "page" : null,
              "aria-busy": pendingSwitch ? "true" : null,
              title: `${primaryLabel} (${s.session_id}) · 权限：${permZh} · ${turnCount} 轮${timeHint} · ${dotLabel}`,
            },
            [
              el("div", { className: "session-item-top" }, [
                isRunning || pendingApprovals > 0
                  ? el("span", {
                      className: `session-live-dot ${dotCls}`,
                      title: dotLabel,
                      "aria-hidden": statusBadge ? "true" : null,
                    })
                  : null,
                el("span", { className: "session-item-id", text: primaryLabel, title: primaryLabel }),
                metaWrap,
              ]),
            ]
          );
          btn.addEventListener("click", () => UI.selectSession(s.session_id));

          const moreBtn = el("button", {
            type: "button",
            className: "icon-btn icon-btn-xs session-act-btn",
            text: "···",
            title: "更多操作（重命名 / 复制 ID / 置顶 / 归档）",
            "aria-label": `更多操作 ${primaryLabel}`,
          });
          moreBtn.addEventListener("click", (e) => {
            e.stopPropagation();
            openSessionMorePopover(s.session_id, primaryLabel, moreBtn);
          });

          const archiveBtn = el(
            "button",
            {
              type: "button",
              className: "icon-btn icon-btn-xs session-act-btn",
              title: isArchived
                ? "恢复会话"
                : !active && turnCount === 0 && s.session_id !== "default" && String(s.session_id).startsWith("chat-")
                  ? "清理空会话"
                  : "归档会话",
              "aria-label": isArchived ? `恢复 ${primaryLabel}` : `归档 ${primaryLabel}`,
            },
            [archiveIconSvg()]
          );
          archiveBtn.addEventListener("click", async (e) => {
            e.stopPropagation();
            if (!isArchived && !active && turnCount === 0 && s.session_id !== "default" && String(s.session_id).startsWith("chat-")) {
              try {
                await API.deleteSession(s.session_id);
                if (typeof UI.purgeSessionState === "function") UI.purgeSessionState(s.session_id);
                state.sessions = state.sessions.filter((x) => x && x.session_id !== s.session_id);
                renderSessions();
                showToast(`已清理空会话 ${s.session_id}`);
                return;
              } catch (err) {
                showToast(`清理失败: ${err.message}`, true);
                return;
              }
            }
            toggleArchiveSession(s.session_id);
          });

          const pinBtn = el(
            "button",
            {
              type: "button",
              className: `icon-btn icon-btn-xs session-act-btn${isPinned ? " is-pinned-on" : ""}`,
              title: isPinned ? "取消置顶" : "置顶会话",
              "aria-label": isPinned ? `取消置顶 ${primaryLabel}` : `置顶 ${primaryLabel}`,
            },
            [pinIconSvg()]
          );
          pinBtn.addEventListener("click", (e) => {
            e.stopPropagation();
            togglePinSession(s.session_id);
          });

          itemsBox.appendChild(
            el("div", { className: `session-item-row${active ? " is-active-row" : ""}${pendingSwitch ? " is-pending-switch-row" : ""}` }, [
              btn,
              el("div", { className: "session-hover-actions" }, [moreBtn, archiveBtn, pinBtn]),
            ])
          );
        }

        if (shouldFold) {
          const hiddenCount = sortedItems.length - visibleItems.length;
          const expandBtn = el("button", {
            type: "button",
            className: "session-group-more-btn",
            text: `展开其余 ${hiddenCount} 个会话`,
          });
          expandBtn.addEventListener("click", () => {
            expandedSet.add(group.key);
            renderSessions();
          });
          itemsBox.appendChild(expandBtn);
        } else if (!filter && sortedItems.length > MAX_VISIBLE_PER_WS && expandedSet.has(group.key)) {
          const collapseBtn = el("button", {
            type: "button",
            className: "session-group-more-btn",
            text: "收起多余会话",
          });
          collapseBtn.addEventListener("click", () => {
            expandedSet.delete(group.key);
            renderSessions();
          });
          itemsBox.appendChild(collapseBtn);
        }
        groupWrap.appendChild(itemsBox);
      }
      list.appendChild(groupWrap);
    }
  }

  function renderHeaderAndRibbon(detail) {
    if (!detail) return;
    installStudioLabelObservers();
    const s = detail.summary;
    const meta = UI.getSessionMeta(s.session_id);
    if (s.permission_mode) meta.permissionMode = s.permission_mode;
    const permText = String(s.permission_mode || meta.permissionMode || "safe_auto");
    syncPermissionUi(permText);

    $("pill-session-id").textContent = s.session_id;
    const stageSessionTitle = $("stage-session-title");
    if (stageSessionTitle) {
      stageSessionTitle.textContent = s.title || s.session_id;
      stageSessionTitle.title = s.title ? `${s.title} (${s.session_id})` : s.session_id;
    }
    $("pill-model-id").textContent = s.model_id;
    $("pill-session-mode").textContent = s.mode;
    const geekPrefix = $("geek-prompt-prefix");
    if (geekPrefix) geekPrefix.textContent = `soma [${s.session_id}] >`;
    $("ribbon-watermark").textContent = s.confirmed_watermark
      ? `#${s.confirmed_watermark.turn_index} · ${shortHash(s.confirmed_watermark.prefix_sha256)}`
      : "none";
    $("ribbon-real").textContent = String(detail.real_billed_receipts || 0);
    $("ribbon-sim").textContent = String(detail.simulated_receipts || 0);
    $("ribbon-view-mode").textContent = s.view_mode;

    const clients = Array.isArray(s.attached_clients) ? s.attached_clients : [];
    $("surfaces-count").textContent = String(clients.length);
    const list = $("surfaces-list");
    list.replaceChildren();
    if (!clients.length) {
      list.appendChild(el("div", { className: "empty-hint", text: "无在线端" }));
      return;
    }
    for (const c of clients) {
      const badgeClass =
        c.surface === "native_tui"
          ? "badge-violet"
          : c.surface === "geek_tui"
            ? "badge-emerald"
            : "badge-cyan";
      list.appendChild(
        el("div", { className: "surface-item" }, [
          el("span", { className: "mono", text: c.client_id }),
          el("span", { className: `badge ${badgeClass}`, text: c.surface }),
        ])
      );
    }
  }

  function setSseIndicator(level, label) {
    const dot = $("sse-dot");
    if (dot) dot.className = `status-dot is-${level}`;
    const lbl = $("sse-label");
    if (lbl) lbl.textContent = label;
  }

  function setTurnRunning(running, targetSessionId) {
    const sid = String(targetSessionId || state.activeSessionId || "").trim();
    const activeSid = String(state.activeSessionId || "").trim();
    const meta = ensureSessionExecMeta(sid);
    if (sid && activeSid && sid !== activeSid) {
      if (running) {
        if (Number(meta.pendingApprovals || 0) > 0 || meta.phase === "waiting_approval") {
          meta.wasRunningBeforeApproval = true;
          meta.running = false;
        } else {
          meta.phase = "running";
          meta.running = true;
        }
      } else if (meta.phase === "running") {
        meta.phase = "idle";
        meta.running = false;
      } else {
        meta.running = false;
      }
      return;
    }

    state.turnRunning = Boolean(running);
    const pendingCount = countActiveSessionPendingApprovals(activeSid);
    if (running) {
      if (pendingCount > 0 || meta.phase === "waiting_approval") {
        meta.wasRunningBeforeApproval = true;
        meta.phase = "waiting_approval";
        meta.running = false;
      } else {
        meta.phase = "running";
        meta.running = true;
      }
    } else if (meta.phase === "running") {
      meta.phase = "idle";
      meta.running = false;
    } else {
      meta.running = false;
    }

    const abortBtn = $("btn-studio-abort");
    const sendBtn = $("btn-studio-send");
    if (abortBtn) abortBtn.classList.toggle("is-hidden", !state.turnRunning);
    if (sendBtn) sendBtn.classList.toggle("is-hidden", state.turnRunning);
    updateChatTaskSummaryBar();
    pushBrandMotionState();
  }

  function hidePrefillHeartbeat() {
    const bar = $("prefill-heartbeat-bar");
    if (!bar) return;
    bar.textContent = "";
    bar.classList.add("is-hidden");
  }

  function showPrefillHeartbeat(elapsedSecs, estimatedTokens) {
    const bar = $("prefill-heartbeat-bar");
    if (!bar) return;
    bar.textContent = `Thinking... ${elapsedSecs ?? 0}s · ~${estimatedTokens ?? 0} tokens`;
    bar.classList.remove("is-hidden");
  }

  Object.assign(UI, {
    SVG_NS,
    PERMISSION_LABELS_ZH,
    formatPermissionLabel,
    formatStudioSandboxLabel,
    formatStudioLspLabel,
    installStudioLabelObservers,
    appendInlineRich,
    buildCodeBlock,
    renderRichText,
    renderPlainBlocks,
    renderAssistantBody,
    buildFeedCard,
    appendFeed,
    updatePagingBar,
    recordToFeedItem,
    resetFeed,
    loadOlderRecords,
    renderSessions,
    syncPermissionUi,
    ensureSessionExecMeta,
    setSessionPhase,
    pushBrandMotionState,
    updateChatTaskSummaryBar,
    renderHeaderAndRibbon,
    setSseIndicator,
    setTurnRunning,
    hidePrefillHeartbeat,
    showPrefillHeartbeat,
  });

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", installStudioLabelObservers, { once: true });
  } else {
    installStudioLabelObservers();
  }
})();
