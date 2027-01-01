(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { API, state, $, shortHash, showToast } = UI;

  const SSE_COALESCE_MS = 400;
  const TURN_FAILURE_DEDUPE_MS = 4000;
  const sseCoalesceMap = new Map();
  let backfillInFlight = false;
  let backfillSelSeq = null;
  let backfillPending = null;

  function cancelStreamingRaf(sc) {
    if (sc && sc.rafId !== null && sc.rafId !== undefined) {
      if (typeof cancelAnimationFrame === "function") {
        cancelAnimationFrame(sc.rafId);
      }
      sc.rafId = null;
      sc.rafPending = false;
    }
  }

  const AI_FILE_TOOLS = new Set([
    "read_file",
    "edit_file",
    "write_file",
    "multi_replace",
    "delete_file",
    "list_files",
    "search_text",
    "git_diff",
  ]);
  const AI_SUBAGENT_TOOLS = new Set(["delegate_subagent", "review_subagent_diff"]);

  function companionTabForAiTool(toolName) {
    const tn = String(toolName || "").trim().toLowerCase();
    if (!tn) return "";
    if (tn === "run_command") return "terminal";
    if (AI_FILE_TOOLS.has(tn)) return "files";
    if (AI_SUBAGENT_TOOLS.has(tn)) return "subagents";
    if (
      tn === "open_url" ||
      tn === "preview_url" ||
      tn === "web_fetch" ||
      tn.startsWith("browser_")
    ) {
      return "browser";
    }
    if (tn.includes("background") || tn.includes("bg_process")) return "waiting";
    if (tn.startsWith("mcp_") || tn.startsWith("extension_") || tn.startsWith("plugin_")) {
      return "plugins";
    }
    return "";
  }

  function registerAiCompanionTabSafe(tabName, sessionId) {
    if (!tabName || typeof UI.registerAiCompanionTab !== "function") return;
    UI.registerAiCompanionTab(tabName, { sessionId });
  }

  if (!(state.lastSseEventIdBySession instanceof Map)) {
    state.lastSseEventIdBySession = new Map();
  }

  function isAuthErrorMessage(msg) {
    const lower = String(msg || "").toLowerCase();
    return (
      lower.includes("401") ||
      lower.includes("invalid_api_key") ||
      lower.includes("authentication_error") ||
      lower.includes("unauthorized")
    );
  }

  function normalizeFailureText(msg) {
    return String(msg || "").replace(/\s+/g, " ").trim().toLowerCase();
  }

  function recordTurnFailure(sessionId, message) {
    state.lastTurnFailure = {
      sessionId: String(sessionId || ""),
      message: String(message || "").trim(),
      at: Date.now(),
    };
  }

  function isDuplicateTurnFailure(sessionId, message) {
    const prev = state.lastTurnFailure;
    if (!prev) return false;
    if (Date.now() - prev.at > TURN_FAILURE_DEDUPE_MS) return false;
    const sid = String(sessionId || "");
    if (prev.sessionId && sid && prev.sessionId !== sid) return false;
    const a = normalizeFailureText(prev.message);
    const b = normalizeFailureText(message);
    if (!a || !b) return false;
    return a === b || a.includes(b) || b.includes(a);
  }

  function formatFailureToast(message) {
    if (isAuthErrorMessage(message)) {
      return "模型鉴权失败 (401)：请点击模型配置重新填入 API Key";
    }
    const singleLine = String(message || "").replace(/\s+/g, " ").trim();
    if (singleLine.length <= 140) return singleLine;
    return `${singleLine.slice(0, 140)}…`;
  }

  function scheduleCoalesced(key, fn, delayMs = SSE_COALESCE_MS) {
    let entry = sseCoalesceMap.get(key);
    if (!entry) {
      entry = { timer: null, fn };
      sseCoalesceMap.set(key, entry);
    } else {
      entry.fn = fn;
    }
    if (entry.timer !== null) return;
    entry.timer = setTimeout(() => {
      entry.timer = null;
      const run = entry.fn;
      try {
        const res = run();
        if (res && typeof res.then === "function") {
          res.catch((err) => {
            if (typeof UI.recordRuntimeError === "function") {
              UI.recordRuntimeError(`sse.coalesce.${key}`, err);
            }
          });
        }
      } catch (err) {
        if (typeof UI.recordRuntimeError === "function") {
          UI.recordRuntimeError(`sse.coalesce.${key}`, err);
        }
      }
    }, delayMs);
  }

  function cancelCoalesced(key) {
    const entry = sseCoalesceMap.get(key);
    if (!entry) return;
    if (entry.timer !== null) {
      clearTimeout(entry.timer);
      entry.timer = null;
    }
  }

  function scheduleRefreshSessions() {
    scheduleCoalesced("refreshSessions", () => UI.refreshSessions(), SSE_COALESCE_MS);
  }

  function scheduleRenderSessions() {
    scheduleCoalesced("renderSessions", () => UI.renderSessions(), SSE_COALESCE_MS);
  }

  function scheduleRefreshEngine() {
    scheduleCoalesced("refreshEngine", () => UI.refreshEngine(), SSE_COALESCE_MS);
  }

  function scheduleRefreshCompanionWaiting() {
    scheduleCoalesced(
      "refreshCompanionWaiting",
      () => {
        if (typeof UI.isCompanionOpen === "function" && UI.isCompanionOpen()) {
          return UI.refreshCompanionWaiting();
        }
      },
      SSE_COALESCE_MS
    );
  }

  function advanceLastRenderedSeq(seq) {
    const n = Number(seq);
    if (Number.isFinite(n) && n > (state.lastRenderedSeq || 0)) {
      state.lastRenderedSeq = n;
    }
  }

  async function backfillSessionAfterReconnect(sessionId, expectedSeq) {
    const isStale = () =>
      expectedSeq !== state.selectionSeq || state.activeSessionId !== sessionId;
    if (isStale()) return;
    if (backfillInFlight) {
      if (
        !backfillPending ||
        expectedSeq >= backfillPending.expectedSeq ||
        backfillSelSeq !== expectedSeq
      ) {
        backfillPending = { sessionId, expectedSeq };
      }
      return;
    }
    backfillInFlight = true;
    backfillSelSeq = expectedSeq;
    const sinceSeq = state.lastRenderedSeq || 0;
    try {
      const BACKFILL_PAGE_LIMIT = 50;
      const BACKFILL_MAX_PAGES = 10;
      const BACKFILL_MAX_RECORDS = 500;
      const collectedBySeq = new Map();
      let oldestFetchedSeq = null;

      const addPageRecords = (pg) => {
        const recs = pg && Array.isArray(pg.records) ? pg.records : [];
        for (const rec of recs) {
          const s = Number(rec && rec.seq);
          if (Number.isFinite(s) && !collectedBySeq.has(s)) {
            collectedBySeq.set(s, rec);
          }
        }
        const o =
          pg && pg.oldest_seq !== undefined && pg.oldest_seq !== null
            ? Number(pg.oldest_seq)
            : NaN;
        if (Number.isFinite(o)) {
          oldestFetchedSeq = oldestFetchedSeq === null ? o : Math.min(oldestFetchedSeq, o);
        }
      };

      let page = await API.listSessionRecords(sessionId, { limit: BACKFILL_PAGE_LIMIT });
      if (isStale()) return;
      const firstPage = page;
      let pagesFetched = 1;
      addPageRecords(page);

      while (
        page &&
        page.has_more &&
        Number.isFinite(Number(page.oldest_seq)) &&
        Number(page.oldest_seq) > sinceSeq + 1 &&
        pagesFetched < BACKFILL_MAX_PAGES &&
        collectedBySeq.size < BACKFILL_MAX_RECORDS
      ) {
        const nextBefore = Number(page.oldest_seq);
        const nextPage = await API.listSessionRecords(sessionId, {
          beforeSeq: nextBefore,
          limit: BACKFILL_PAGE_LIMIT,
        });
        if (isStale()) return;
        pagesFetched += 1;
        const nextOldest =
          nextPage && nextPage.oldest_seq !== undefined && nextPage.oldest_seq !== null
            ? Number(nextPage.oldest_seq)
            : NaN;
        addPageRecords(nextPage);
        if (!Number.isFinite(nextOldest) || nextOldest >= nextBefore) {
          page = nextPage;
          break;
        }
        page = nextPage;
      }

      const missed = Array.from(collectedBySeq.values())
        .filter((rec) => {
          const s = Number(rec && rec.seq);
          return Number.isFinite(s) && s > sinceSeq;
        })
        .sort((a, b) => Number(a.seq) - Number(b.seq));

      let appendedCount = 0;
      for (const rec of missed) {
        const item = UI.recordToFeedItem(rec);
        if (item) {
          UI.appendFeed(
            item.kind,
            item.title,
            item.body,
            item.metaItems,
            item.rich,
            Boolean(item.isTechLog)
          );
          appendedCount += 1;
        }
        advanceLastRenderedSeq(rec.seq);
      }

      if (firstPage && typeof firstPage.total_records === "number") {
        state.totalRecords = firstPage.total_records;
      }
      if (state.oldestSeq === null) {
        if (page && typeof page.has_more === "boolean") {
          state.hasMore = page.has_more;
        }
        if (oldestFetchedSeq !== null) {
          state.oldestSeq = oldestFetchedSeq;
        } else if (firstPage && firstPage.oldest_seq !== undefined) {
          state.oldestSeq = firstPage.oldest_seq;
        }
      }
      if (typeof UI.updatePagingBar === "function") {
        UI.updatePagingBar();
      }

      try {
        const approvals = await API.listApprovals(sessionId);
        if (isStale()) return;
        const list = Array.isArray(approvals) ? approvals : [];
        const serverIds = new Set(list.map((a) => a && a.approval_id).filter(Boolean));
        for (const appr of list) {
          if (appr && appr.approval_id && !state.approvalCards.has(appr.approval_id)) {
            UI.renderApprovalCard(appr);
          }
        }
        for (const [existingId] of Array.from(state.pendingApprovals.entries())) {
          if (!serverIds.has(existingId)) {
            state.pendingApprovals.delete(existingId);
            const rec = state.approvalCards.get(existingId);
            if (rec) {
              if (rec.card) rec.card.classList.remove("is-hotkey-target");
              if (rec.statusBadge) {
                rec.statusBadge.textContent = "已同步";
                rec.statusBadge.className = "badge badge-subtle";
              }
              if (rec.actions) {
                rec.actions.remove();
                rec.actions = null;
              }
            }
          }
        }
        UI.getSessionMeta(sessionId).pendingApprovals = list.length;
        UI.updateApprovalsBadge();
      } catch (err) {
        if (isStale()) return;
        if (typeof UI.recordRuntimeError === "function") {
          UI.recordRuntimeError("sse.reconnectBackfill.approvals", err);
        }
      }

      try {
        const plan = await API.getPlanReview(sessionId);
        if (isStale()) return;
        if (plan && plan.status === "pending") {
          UI.renderPlanReviewCard(plan);
        }
      } catch (err) {
        if (isStale()) return;
        if (typeof UI.recordRuntimeError === "function") {
          UI.recordRuntimeError("sse.reconnectBackfill.planReview", err);
        }
      }

      UI.refreshActiveDetail();
      scheduleRenderSessions();
      scheduleRefreshCompanionWaiting();
      showToast(
        appendedCount > 0
          ? `连接已恢复，已补齐 ${appendedCount} 条缺失记录`
          : "连接已恢复"
      );
    } catch (err) {
      if (isStale()) return;
      if (typeof UI.recordRuntimeError === "function") {
        UI.recordRuntimeError("sse.reconnectBackfill", err, {
          toast: true,
          toastPrefix: "连接已恢复，但补拉失败",
        });
      } else {
        showToast(`连接已恢复，但补拉失败: ${err.message}`, true);
      }
    } finally {
      backfillInFlight = false;
      backfillSelSeq = null;
      const pending = backfillPending;
      backfillPending = null;
      if (
        pending &&
        pending.expectedSeq === state.selectionSeq &&
        pending.sessionId === state.activeSessionId
      ) {
        void backfillSessionAfterReconnect(pending.sessionId, pending.expectedSeq);
      }
    }
  }

  const submittedQueueItemIds = new Set();

  function markQueueItemSubmitted(queueItemId) {
    const id = queueItemId ? String(queueItemId).trim() : "";
    if (!id) return true;
    if (submittedQueueItemIds.has(id)) return false;
    submittedQueueItemIds.add(id);
    if (submittedQueueItemIds.size > 500) {
      const oldest = submittedQueueItemIds.values().next().value;
      submittedQueueItemIds.delete(oldest);
    }
    return true;
  }

  function clearBgPendingSteer(sessionId) {
    if (!(state.pendingSteerBySession instanceof Map) || !sessionId) return;
    const entry = state.pendingSteerBySession.get(sessionId);
    if (entry && entry.item) entry.item.steer = false;
    state.pendingSteerBySession.delete(sessionId);
  }

  function connectSse(sessionId) {
    if (state.sse) {
      state.sse.close();
      state.sse = null;
    }
    cancelCoalesced("refreshCompanionWaiting");
    state.sseWasDisconnected = false;
    const mySeq = state.selectionSeq;
    const mySseGen = (state.sseGen = (Number(state.sseGen) || 0) + 1);
    const lastEventId =
      state.lastSseEventIdBySession instanceof Map
        ? state.lastSseEventIdBySession.get(sessionId) || 0
        : 0;
    UI.setSseIndicator("warn", "SSE…");
    const isSubStale = (es) =>
      state.sse !== es ||
      mySseGen !== state.sseGen ||
      mySeq !== state.selectionSeq ||
      state.activeSessionId !== sessionId;
    const es = API.connectSessionEvents(sessionId, {
      lastEventId,
      onOpen: () => {
        if (isSubStale(es)) return;
        const wasDisconnected = Boolean(state.sseWasDisconnected);
        state.sseWasDisconnected = false;
        if (wasDisconnected) {
          UI.setSseIndicator("ok", "连接已恢复");
          backfillSessionAfterReconnect(sessionId, mySeq);
        } else {
          UI.setSseIndicator("ok", "SSE Live");
        }
      },
      onError: (err) => {
        if (isSubStale(es)) return;
        if (err instanceof Error) {
          if (typeof UI.recordRuntimeError === "function") {
            UI.recordRuntimeError("sse.parse", err);
          }
        }
        if (!(err instanceof Error) || es.readyState !== EventSource.OPEN) {
          state.sseWasDisconnected = true;
          UI.setSseIndicator("err", "SSE Retry");
        }
      },
      onEvent: (ev, eventId) => {
        if (isSubStale(es)) return;
        const parsedId = Number(eventId);
        if (Number.isFinite(parsedId) && parsedId > 0) {
          if (!(state.lastSseEventIdBySession instanceof Map)) {
            state.lastSseEventIdBySession = new Map();
          }
          const prevId = state.lastSseEventIdBySession.get(sessionId) || 0;
          if (parsedId <= prevId) return;
          state.lastSseEventIdBySession.set(sessionId, parsedId);
        }
        handleBridgeEvent(ev, mySeq);
      },
    });
    state.sse = es;
  }

  function isUncertainSubmitError(err) {
    if (!err) return false;
    if (err.isTimeout || err.isRealTimerTimeout) return true;
    const status = Number(err.status || 0);
    if (status === 408 || status === 504) return true;
    const name = String(err.name || "").toLowerCase();
    if (name === "aborterror" || name === "timeouterror") return true;
    const msg = String(err.message || err || "").toLowerCase();
    return /timeout|timed out|failed to fetch|network|已断开|econnreset|err_connection|http\s*0\b/.test(msg);
  }

  function buildPendingIntent(sid, rawText, content, images, textAtts, triggerReason, kind, meta) {
    const imgs = Array.isArray(images) ? images.slice() : [];
    const texts = Array.isArray(textAtts) ? textAtts.slice() : [];
    const extra = meta && typeof meta === "object" ? meta : {};
    const intent = {
      sessionId: sid,
      source: extra.source || "studio",
      kind: kind || "message",
      rawText: String(rawText || ""),
      content: String(content || rawText || ""),
      images: imgs,
      attachmentIds: imgs.map((a) => (typeof a === "string" ? a : a && a.id)).filter(Boolean),
      textAttachments: texts,
      draftVersion:
        typeof UI.getSessionDraftVersion === "function" ? UI.getSessionDraftVersion(sid) : 0,
      imageEpoch:
        typeof UI.getAttachmentEpoch === "function" ? UI.getAttachmentEpoch(sid) : 0,
      textEpoch:
        typeof UI.getTextAttachmentEpoch === "function" ? UI.getTextAttachmentEpoch(sid) : 0,
      triggerReason: triggerReason || "unconfigured",
    };
    if (extra.queueItemId) intent.queueItemId = String(extra.queueItemId);
    if (extra.queueItem) intent.queueItem = extra.queueItem;
    if (extra.originalInputText !== undefined) {
      intent.originalInputText = String(extra.originalInputText);
    }
    if (extra.fromSlashLive) intent.fromSlashLive = true;
    if (extra.geekDraftVersion !== undefined && extra.geekDraftVersion !== null) {
      intent.geekDraftVersion = Number(extra.geekDraftVersion);
    }
    return intent;
  }

  async function submitQueuedMessage(itemOrText, opts) {
    const options = opts && typeof opts === "object" ? opts : {};
    const item =
      itemOrText && typeof itemOrText === "object" ? itemOrText : options.queueItem || null;
    const targetSid = options.sessionId || (item && item.sessionId) || state.activeSessionId;
    if (!targetSid || (typeof UI.isSessionDeleted === "function" && UI.isSessionDeleted(targetSid))) {
      return { ok: false, restored: false, dropped: true };
    }
    if (targetSid !== state.activeSessionId) {
      return { ok: false, restored: false };
    }
    const queueItemId = String(options.queueItemId || (item && item.id) || "").trim();
    if (queueItemId && submittedQueueItemIds.has(queueItemId)) {
      return { ok: false, restored: false };
    }
    const rawText = item
      ? String(item.rawText !== undefined ? item.rawText : item.text ?? "")
      : String(itemOrText ?? "");
    const rawImages = Array.isArray(options.images)
      ? options.images.slice()
      : item && Array.isArray(item.images)
        ? item.images.slice()
        : [];
    const fallbackIds = Array.isArray(options.attachmentIds)
      ? options.attachmentIds.filter(Boolean)
      : item && Array.isArray(item.attachmentIds)
        ? item.attachmentIds.filter(Boolean)
        : [];
    const imagesForClassify = rawImages.length
      ? rawImages
      : fallbackIds.map((id) => ({ id }));
    const rawTextAtts = Array.isArray(options.textAttachments)
      ? options.textAttachments.slice()
      : item && Array.isArray(item.textAttachments)
        ? item.textAttachments.slice()
        : [];
    const kindOverride = options.kind || (item && item.kind) || undefined;

    let cls;
    if (typeof UI.classifyComposerSubmission === "function") {
      cls = UI.classifyComposerSubmission({
        rawText,
        images: imagesForClassify,
        textAttachments: rawTextAtts,
        sessionId: targetSid,
        kindOverride,
      });
    } else {
      const assembled =
        item && typeof UI.assembleQueueItemContent === "function"
          ? UI.assembleQueueItemContent(item)
          : item
            ? String(item.text ?? item.rawText ?? "")
            : rawText;
      const trimmedFb = String(assembled || rawText || "").trim();
      const hasImgs = imagesForClassify.length > 0;
      const hasTxts = rawTextAtts.length > 0;
      const kindFb =
        kindOverride || (!hasImgs && !hasTxts && rawText.trim().startsWith("/") ? "command" : "message");
      const attIdsFb = imagesForClassify
        .map((a) => (typeof a === "string" ? a : a && a.id))
        .filter(Boolean);
      cls = trimmedFb
        ? {
            ok: true,
            reason: "",
            kind: kindFb,
            rawText,
            content: trimmedFb,
            images: imagesForClassify,
            attachmentIds: attIdsFb,
            textAttachments: rawTextAtts,
          }
        : {
            ok: false,
            reason: hasImgs ? "image_requires_text" : "empty",
            kind: kindFb,
            rawText,
            content: "",
            images: imagesForClassify,
            attachmentIds: attIdsFb,
            textAttachments: rawTextAtts,
          };
    }

    const restoreItem = (extra) => {
      if (typeof UI.isSessionDeleted === "function" && UI.isSessionDeleted(targetSid)) {
        return false;
      }
      if (item && typeof UI.restoreQueuedMessageFront === "function") {
        UI.restoreQueuedMessageFront(targetSid, item, extra);
        return true;
      }
      return false;
    };

    if (!cls || !cls.ok) {
      if (cls && cls.reason === "image_requires_text") {
        const restored = restoreItem({
          failed: true,
          uncertain: false,
          autoDrainDisabled: true,
          error: "图片消息需要补充文字说明",
        });
        if (state.activeSessionId === targetSid) {
          showToast("图片消息需要补充文字说明后再发送，已保留在队列", true);
        }
        return { ok: false, restored, reason: "image_requires_text" };
      }
      return { ok: false, restored: false, reason: (cls && cls.reason) || "empty" };
    }

    const content = String(cls.content || cls.rawText || "").trim();
    const attachmentIds = Array.isArray(cls.attachmentIds)
      ? cls.attachmentIds.filter(Boolean)
      : fallbackIds;
    const submitSeq =
      typeof UI.nextSubmissionSeq === "function" ? UI.nextSubmissionSeq(targetSid) : 0;
    const submission = {
      sessionId: targetSid,
      submitSeq,
      kind: cls.kind,
      mode: "queue",
      rawText: cls.rawText,
      content,
      images: rawImages.length ? rawImages : cls.images || [],
      attachmentIds,
      textAttachments: rawTextAtts,
    };
    const turnOpts = {
      sessionId: targetSid,
      submitSeq,
      kind: cls.kind,
      attachmentIds,
      useStagedAttachments: false,
    };
    try {
      if (cls.kind === "command") {
        if (!markQueueItemSubmitted(queueItemId)) return { ok: false, restored: false };
        const cmdRes = await executeSlashCommand(cls.rawText || content, {
          sessionId: targetSid,
          source: "queue",
          queueItemId,
          queueItem: item,
          submitSeq,
          originalInputText: cls.rawText || content,
          deferFailureHandling: true,
        });
        if (cmdRes && cmdRes.deferredToGateway) {
          if (queueItemId) submittedQueueItemIds.delete(queueItemId);
          const restored = restoreItem({
            failed: false,
            uncertain: false,
            waitingConfig: true,
            autoDrainDisabled: true,
            error: "",
          });
          return { ok: false, restored, deferredToGateway: true };
        }
        if (cmdRes && cmdRes.unknownCommand) {
          if (queueItemId) submittedQueueItemIds.delete(queueItemId);
          const restored = restoreItem({
            failed: true,
            uncertain: false,
            autoDrainDisabled: true,
            error: `未知命令：${cmdRes.cmd || cls.rawText || content}`,
          });
          return { ok: false, restored, unknownCommand: true, cmd: cmdRes.cmd };
        }
        if (cmdRes && cmdRes.ok === false) {
          const uncertain = Boolean(
            cmdRes.uncertain || (cmdRes.err && isUncertainSubmitError(cmdRes.err))
          );
          if (!uncertain && queueItemId) submittedQueueItemIds.delete(queueItemId);
          if (typeof UI.isSessionDeleted === "function" && UI.isSessionDeleted(targetSid)) {
            return { ok: false, restored: false, uncertain, dropped: true };
          }
          const errMsg = cmdRes.error || "命令执行失败";
          const restored = restoreItem({
            failed: true,
            uncertain,
            waitingConfig: false,
            autoDrainDisabled: true,
            error: errMsg,
          });
          if (state.activeSessionId === targetSid) {
            if (uncertain) {
              showToast("请求超时或结果未知，已保留队列项供核对，未自动重发", true);
            } else if (!isDuplicateTurnFailure(targetSid, errMsg)) {
              recordTurnFailure(targetSid, errMsg);
              UI.appendFeed("error", "SUBMIT FAILED", errMsg);
              showToast(`发送失败，已保留队列项供核对/编辑重试：${formatFailureToast(errMsg)}`, true);
            }
          }
          return { ok: false, restored, uncertain, error: errMsg };
        }
        return { ok: true, kind: "command" };
      } else if (state.gateway && state.gateway.configured) {
        if (typeof UI.gatewayNeedsAuth === "function" && UI.gatewayNeedsAuth(state.gateway)) {
          const restored = restoreItem({
            failed: false,
            uncertain: false,
            waitingConfig: true,
            autoDrainDisabled: true,
            error: "",
          });
          const pendingIntent = buildPendingIntent(
            targetSid,
            cls.rawText,
            content,
            rawImages.length ? rawImages : cls.images,
            rawTextAtts,
            "missing_auth",
            cls.kind,
            { source: "queue", queueItemId, queueItem: item }
          );
          UI.openGatewayDialog({ reason: "missing_auth", pendingIntent });
          return { ok: false, restored };
        }
        if (!markQueueItemSubmitted(queueItemId)) return { ok: false, restored: false };
        submission.mode = "live";
        await runLiveTurn(content, turnOpts);
        return { ok: true, kind: "message" };
      } else if (state.allowDryRunWithoutGateway) {
        if (!markQueueItemSubmitted(queueItemId)) return { ok: false, restored: false };
        submission.mode = "dry";
        await runDryTurn(content, turnOpts);
        return { ok: true, kind: "message" };
      } else {
        const restored = restoreItem({
          failed: false,
          uncertain: false,
          waitingConfig: true,
          autoDrainDisabled: true,
          error: "",
        });
        const pendingIntent = buildPendingIntent(
          targetSid,
          cls.rawText,
          content,
          rawImages.length ? rawImages : cls.images,
          rawTextAtts,
          "fromFirstMessage",
          cls.kind,
          { source: "queue", queueItemId, queueItem: item }
        );
        UI.openGatewayDialog({ fromFirstMessage: true, pendingIntent });
        return { ok: false, restored };
      }
    } catch (err) {
      const uncertain = isUncertainSubmitError(err);
      if (!uncertain && queueItemId) {
        submittedQueueItemIds.delete(queueItemId);
      }
      if (typeof UI.isSessionDeleted === "function" && UI.isSessionDeleted(targetSid)) {
        return { ok: false, restored: false, uncertain, dropped: true };
      }
      const errMsg = err && err.message ? String(err.message) : String(err);
      const restored = restoreItem({
        failed: true,
        uncertain,
        waitingConfig: false,
        autoDrainDisabled: uncertain ? true : undefined,
        error: errMsg,
      });
      if (!restored && typeof UI.handleTurnSubmissionFailure === "function") {
        UI.handleTurnSubmissionFailure(submission, err);
        return { ok: false, restored: false, uncertain };
      }
      if (state.activeSessionId === targetSid) {
        if (uncertain) {
          showToast("请求超时或结果未知，已保留队列项供核对，未自动重发", true);
        } else if (!isDuplicateTurnFailure(targetSid, errMsg)) {
          recordTurnFailure(targetSid, errMsg);
          UI.appendFeed("error", "SUBMIT FAILED", errMsg);
          showToast(`发送失败，已保留队列项供核对/编辑重试：${formatFailureToast(errMsg)}`, true);
        }
      }
      return { ok: false, restored, uncertain };
    }
  }

  function isQueueGatewayDialogBlocking(sid) {
    const gwDlg = typeof document !== "undefined" ? $("gateway-dialog") : null;
    return Boolean(
      gwDlg &&
        gwDlg.open &&
        state.pendingFirstMessage &&
        state.pendingFirstMessage.source === "queue" &&
        state.pendingFirstMessage.sessionId === sid
    );
  }

  function scheduleQueueDrainAfterTurn(sessionId, allowNormalFifo) {
    const sid = sessionId || state.activeSessionId;
    if (!sid || sid !== state.activeSessionId) return;
    if (typeof UI.isSessionDeleted === "function" && UI.isSessionDeleted(sid)) return;
    if (isQueueGatewayDialogBlocking(sid)) return;
    setTimeout(() => {
      if (state.activeSessionId !== sid || state.turnRunning) return;
      if (typeof UI.isSessionDeleted === "function" && UI.isSessionDeleted(sid)) return;
      if (isQueueGatewayDialogBlocking(sid)) return;
      if (typeof UI.consumePendingSteer === "function") {
        const steer = UI.consumePendingSteer(sid);
        if (steer && steer.item && (steer.item.text || steer.item.rawText || (steer.item.attachmentIds && steer.item.attachmentIds.length))) {
          if (steer.sessionId && steer.sessionId !== sid) return;
          void submitQueuedMessage(steer.item, {
            sessionId: sid,
            queueItem: steer.item,
            queueItemId: steer.item.id,
            attachmentIds: steer.item.attachmentIds,
            useStagedAttachments: false,
          });
          return;
        }
      }
      if (allowNormalFifo && typeof UI.dequeueNextMessage === "function") {
        const next = UI.dequeueNextMessage(sid);
        if (next && next.autoDrainDisabled) {
          if (typeof UI.restoreQueuedMessageFront === "function") {
            UI.restoreQueuedMessageFront(sid, next);
          }
          return;
        }
        if (next && (next.text || next.rawText || (next.attachmentIds && next.attachmentIds.length))) {
          void submitQueuedMessage(next, {
            sessionId: sid,
            queueItem: next,
            queueItemId: next.id,
            attachmentIds: next.attachmentIds,
            useStagedAttachments: false,
          });
        }
      }
    }, 0);
  }

  function handleBridgeEvent(ev, expectedSeq) {
    if (!ev || !ev.type) return;
    const evSid = ev.session_id ? String(ev.session_id).trim() : "";
    if (evSid && typeof UI.isSessionDeleted === "function" && UI.isSessionDeleted(evSid)) {
      return;
    }
    const activeSid = state.activeSessionId ? String(state.activeSessionId).trim() : "";
    const isBgSession = Boolean(evSid && activeSid && evSid !== activeSid);
    const getExecMeta = (sid) =>
      typeof UI.ensureSessionExecMeta === "function"
        ? UI.ensureSessionExecMeta(sid)
        : UI.getSessionMeta(sid);
    const setPhase = (sid, phase, opts) => {
      if (typeof UI.setSessionPhase === "function") {
        return UI.setSessionPhase(sid, phase, opts);
      }
      const m = getExecMeta(sid);
      m.phase = phase;
      m.running = phase === "running";
      return m;
    };

    if (ev.seq !== undefined && !isBgSession) {
      advanceLastRenderedSeq(ev.seq);
    }
    switch (ev.type) {
      case "view_mode_switched": {
        if (ev.session_id && ev.session_id !== state.activeSessionId) break;
        if (ev.view_mode === "studio" || ev.view_mode === "geek_tui") {
          UI.applyViewMode(ev.view_mode, true);
        } else {
          $("ribbon-view-mode").textContent = ev.view_mode;
        }
        UI.appendFeed("system", "VIEW MODE SWITCHED", `Session switched to ${ev.view_mode}.`, [
          `session=${ev.session_id}`,
        ], false, true);
        scheduleRefreshSessions();
        break;
      }
      case "client_attached":
        UI.appendFeed("system", "CLIENT ATTACHED", `${ev.client.client_id} (${ev.client.surface})`, [], false, true);
        UI.refreshActiveDetail();
        break;
      case "client_detached":
        UI.appendFeed("system", "CLIENT DETACHED", ev.client_id, [], false, true);
        UI.refreshActiveDetail();
        break;
      case "stream_resync_required": {
        const targetSid = ev.session_id || state.activeSessionId;
        if (targetSid && targetSid === state.activeSessionId) {
          backfillSessionAfterReconnect(
            targetSid,
            expectedSeq !== undefined ? expectedSeq : state.selectionSeq
          );
        }
        break;
      }
      case "todo_updated":
        if (typeof UI.renderTodoPanel === "function") {
          UI.renderTodoPanel(ev.todos);
        }
        break;
      case "user_question_asked":
        if (typeof UI.renderUserQuestionCard === "function") {
          UI.renderUserQuestionCard(ev.question);
        }
        break;
      case "prompt_planned": {
        const targetSid = evSid || activeSid;
        if (targetSid) {
          const meta = getExecMeta(targetSid);
          const pendingCount =
            isBgSession ? Number(meta.pendingApprovals || 0) : state.pendingApprovals.size;
          if (pendingCount > 0 || meta.phase === "waiting_approval") {
            meta.wasRunningBeforeApproval = true;
            setPhase(targetSid, "waiting_approval");
          } else {
            setPhase(targetSid, "running");
          }
          scheduleRenderSessions();
        }
        if (isBgSession) break;
        if (typeof UI.recordPromptPlanned === "function") {
          UI.recordPromptPlanned(ev);
        }
        if (ev.compacted) {
          const cutEl = $("ribbon-live-cut");
          if (cutEl) cutEl.textContent = `Compacted (${ev.folded_segments})`;
        }
        if (typeof UI.refreshContextMeter === "function") {
          UI.refreshContextMeter(state.activeSessionId);
        }
        break;
      }
      case "prefill_heartbeat":
        if (isBgSession) break;
        UI.showPrefillHeartbeat(ev.elapsed_secs, ev.estimated_context_tokens);
        break;
      case "turn_delta": {
        if (isBgSession) {
          const meta = getExecMeta(evSid);
          if (Number(meta.pendingApprovals || 0) === 0 && meta.phase !== "running") {
            setPhase(evSid, "running");
            scheduleRenderSessions();
          }
          break;
        }
        if (state.pendingApprovals.size === 0) {
          setPhase(activeSid, "running");
        }
        UI.hidePrefillHeartbeat();
        if (typeof UI.finalizeReasoningFold === "function") {
          UI.finalizeReasoningFold("completed");
        }
        if (!state.streamingCard || state.streamingCard.turnIndex !== ev.turn_index) {
          cancelStreamingRaf(state.streamingCard);
          const streamTitle =
            state.viewMode === "geek_tui"
              ? `STREAMING · TURN #${ev.turn_index}`
              : "Soma · 生成中";
          const card = UI.appendFeed("turn", streamTitle, ev.delta || "", ["streaming=true"], false);
          card.classList.add("is-streaming");
          card.dataset.rawText = ev.delta || "";
          state.streamingCard = {
            turnIndex: ev.turn_index,
            card,
            text: ev.delta || "",
            rafPending: false,
            rafId: null,
          };
          if (state.viewMode !== "geek_tui" && typeof UI.renderAssistantBody === "function") {
            const firstBody = card.querySelector(".feed-body");
            if (firstBody) {
              UI.renderAssistantBody(firstBody, state.streamingCard.text, { streaming: true });
            }
          }
        } else {
          state.streamingCard.text += ev.delta || "";
          state.streamingCard.card.dataset.rawText = state.streamingCard.text;
          if (!state.streamingCard.rafPending) {
            state.streamingCard.rafPending = true;
            const sc = state.streamingCard;
            sc.rafId = requestAnimationFrame(() => {
              sc.rafId = null;
              sc.rafPending = false;
              if (state.streamingCard !== sc) return;
              const bodyNode = sc.card.querySelector(".feed-body");
              if (bodyNode) {
                if (state.viewMode !== "geek_tui") {
                  if (typeof UI.renderAssistantBody === "function") {
                    UI.renderAssistantBody(bodyNode, sc.text, { streaming: true });
                  } else if (typeof UI.renderRichTextIncremental === "function") {
                    UI.renderRichTextIncremental(bodyNode, sc.text);
                  } else {
                    UI.renderRichText(bodyNode, sc.text);
                  }
                } else {
                  bodyNode.textContent = sc.text;
                }
              }
              UI.scrollStreamToBottom(false);
            });
          }
        }
        break;
      }
      case "turn_completed": {
        if (isBgSession) {
          clearBgPendingSteer(evSid);
          const bgRawOut = String(ev.output_text || "");
          const bgHasOut = bgRawOut.trim().length > 0;
          const bgMeta = getExecMeta(evSid);
          bgMeta.wasRunningBeforeApproval = false;
          if (ev.usage && Number(ev.usage.input_tokens || 0) > 0) {
            bgMeta.cacheHitRatePct =
              (Number(ev.usage.cached_input_tokens || 0) / Number(ev.usage.input_tokens)) * 100;
          }
          const bgNextPhase = bgMeta.liveTurnInFlight ? "running" : "completed";
          setPhase(evSid, bgNextPhase, {
            hasRealResult: bgHasOut,
            turnIndex: ev.turn_index,
            resultSummary: bgHasOut ? bgRawOut.slice(0, 120) : "",
          });
          scheduleRenderSessions();
          break;
        }
        UI.hidePrefillHeartbeat();
        const hasStreamingForTurn =
          Boolean(state.streamingCard && state.streamingCard.turnIndex === ev.turn_index);
        const rawOut = String(
          ev.output_text || (hasStreamingForTurn ? state.streamingCard.text : "") || ""
        );
        const hasVisibleOutput = rawOut.trim().length > 0;
        if (!hasVisibleOutput && !hasStreamingForTurn) {
          if (typeof UI.markTimelineTurnEmptyComplete === "function") {
            UI.markTimelineTurnEmptyComplete(ev.usage);
          }
          const meta = getExecMeta(activeSid);
          meta.wasRunningBeforeApproval = false;
          if (ev.usage && Number(ev.usage.input_tokens || 0) > 0) {
            meta.cacheHitRatePct =
              (Number(ev.usage.cached_input_tokens || 0) / Number(ev.usage.input_tokens)) * 100;
          }
          state.reasoningCard = null;
          state.toolOutputCard = null;
          if (!state.liveTurnInFlight) {
            setPhase(activeSid, "completed", {
              hasRealResult: false,
              turnIndex: ev.turn_index,
              resultSummary: "",
            });
            UI.setTurnRunning(false, activeSid);
          }
          scheduleRenderSessions();
          if (typeof UI.refreshContextMeter === "function") {
            UI.refreshContextMeter(state.activeSessionId);
          }
          if ($("pane-tokens") && $("pane-tokens").classList.contains("is-active")) {
            UI.refreshUsageCalls();
          }
          scheduleQueueDrainAfterTurn(ev.session_id, true);
          break;
        }
        if (state.liveTurnInFlight) {
          if (typeof UI.finalizeReasoningFold === "function") {
            UI.finalizeReasoningFold("completed");
          }
          if (state.activeTurnTimeline && ev.usage && typeof ev.usage === "object") {
            state.activeTurnTimeline.lastUsage = ev.usage;
          }
        } else if (typeof UI.completeTurnTimeline === "function") {
          UI.completeTurnTimeline(ev.turn_index, "completed", ev.usage);
        }
        const hasThinkMarkup = /<think(?:ing)?>/i.test(rawOut);
        const strippedOut =
          typeof UI.stripThinkBlocks === "function" ? UI.stripThinkBlocks(rawOut) : rawOut;
        const cleanCopyText = hasThinkMarkup ? strippedOut : strippedOut || rawOut;
        let finishedCard = null;
        if (hasStreamingForTurn) {
          cancelStreamingRaf(state.streamingCard);
          const card = state.streamingCard.card;
          finishedCard = card;
          const finalText = rawOut;
          card.classList.remove("is-streaming");
          card.dataset.rawText = cleanCopyText;
          const titleNode = card.querySelector(".feed-title");
          if (titleNode) {
            titleNode.textContent =
              state.viewMode === "geek_tui"
                ? `TURN COMPLETED #${ev.turn_index}`
                : "Soma";
          }
          const bodyNode = card.querySelector(".feed-body");
          if (bodyNode) {
            if (state.viewMode !== "geek_tui") {
              if (typeof UI.renderAssistantBody === "function") {
                UI.renderAssistantBody(bodyNode, finalText, { streaming: false });
              } else {
                UI.renderRichText(bodyNode, finalText);
              }
            } else {
              bodyNode.textContent = finalText;
            }
          }
          state.streamingCard = null;
          UI.scrollStreamToBottom(false);
        } else {
          const doneTitle =
            state.viewMode === "geek_tui"
              ? `TURN COMPLETED #${ev.turn_index}`
              : "Soma";
          const doneCard = UI.appendFeed("turn", doneTitle, rawOut, [
            `provenance=${ev.usage ? ev.usage.provenance : "unknown"}`,
          ]);
          finishedCard = doneCard;
          if (doneCard) {
            doneCard.dataset.rawText = cleanCopyText;
          }
        }
        if (state.liveTurnInFlight && finishedCard && typeof UI.registerInterimAssistantCard === "function") {
          UI.registerInterimAssistantCard(finishedCard);
        }
        if (activeSid) {
          const meta = getExecMeta(activeSid);
          meta.wasRunningBeforeApproval = false;
          meta.hasRealResult = hasVisibleOutput;
          meta.lastTurnIndex = ev.turn_index;
          meta.lastResultSummary = hasVisibleOutput
            ? String(cleanCopyText || "").replace(/\s+/g, " ").trim().slice(0, 120)
            : "";
          if (ev.usage && Number(ev.usage.input_tokens || 0) > 0) {
            meta.cacheHitRatePct =
              (Number(ev.usage.cached_input_tokens || 0) / Number(ev.usage.input_tokens)) * 100;
          }
        }
        state.reasoningCard = null;
        state.toolOutputCard = null;
        if (!state.liveTurnInFlight) {
          setPhase(activeSid, "completed", {
            hasRealResult: hasVisibleOutput,
            turnIndex: ev.turn_index,
          });
          UI.setTurnRunning(false, activeSid);
        }
        if (typeof UI.notifyDesktopIfBackground === "function") {
          const snippet = String(cleanCopyText || "").replace(/\s+/g, " ").trim().slice(0, 120);
          UI.notifyDesktopIfBackground("Soma 回复完成", snippet || "当前回合已完成", "turn_completed");
        }
        if (state.gateway && state.gateway.configured) {
          state.gatewayReachable = true;
          state.gatewayAuthError = false;
          if (typeof UI.syncGatewayBanner === "function") UI.syncGatewayBanner();
        }
        scheduleRenderSessions();
        UI.refreshActiveDetail();
        if (typeof UI.refreshContextMeter === "function") {
          UI.refreshContextMeter(state.activeSessionId);
        }
        if ($("pane-tokens") && $("pane-tokens").classList.contains("is-active")) {
          UI.refreshUsageCalls();
        }
        scheduleQueueDrainAfterTurn(ev.session_id, true);
        break;
      }
      case "turn_failed": {
        const rawErr = String(ev.error || "unknown error");
        if (isBgSession) {
          clearBgPendingSteer(evSid);
          const bgMeta = getExecMeta(evSid);
          bgMeta.wasRunningBeforeApproval = false;
          setPhase(evSid, "failed", {
            hasRealResult: false,
            turnIndex: ev.turn_index,
            resultSummary: "",
          });
          scheduleRenderSessions();
          break;
        }
        const authErr = isAuthErrorMessage(rawErr);
        if (authErr) {
          state.gatewayAuthError = true;
          state.allowUnauthenticatedGateway = false;
        }
        UI.hidePrefillHeartbeat();
        if (typeof UI.completeTurnTimeline === "function") {
          UI.completeTurnTimeline(ev.turn_index, "failed", { error: rawErr });
        }
        if (state.streamingCard && state.streamingCard.turnIndex === ev.turn_index) {
          cancelStreamingRaf(state.streamingCard);
          state.streamingCard.card.classList.remove("is-streaming");
          state.streamingCard = null;
        }
        if (activeSid) {
          const meta = getExecMeta(activeSid);
          meta.wasRunningBeforeApproval = false;
          setPhase(activeSid, "failed", {
            hasRealResult: false,
            turnIndex: ev.turn_index,
            resultSummary: "",
          });
          scheduleRenderSessions();
        }
        state.reasoningCard = null;
        state.toolOutputCard = null;
        UI.setTurnRunning(false, activeSid);
        {
          const errStr = rawErr.toLowerCase();
          const looksLikeGatewayError =
            errStr.includes("gateway") ||
            errStr.includes("connect") ||
            errStr.includes("timeout") ||
            errStr.includes("refused") ||
            errStr.includes("network") ||
            errStr.includes("http") ||
            errStr.includes("502") ||
            errStr.includes("503") ||
            errStr.includes("401");
          if (looksLikeGatewayError) {
            state.gatewayReachable = false;
            state.gatewayBannerDismissed = false;
            if (typeof UI.syncGatewayBanner === "function") UI.syncGatewayBanner();
          }
        }
        if (!isDuplicateTurnFailure(ev.session_id, rawErr)) {
          recordTurnFailure(ev.session_id, rawErr);
          UI.appendFeed("error", `TURN FAILED #${ev.turn_index}`, rawErr);
          if (authErr) {
            showToast(formatFailureToast(rawErr), true);
          }
        }
        if (authErr && typeof UI.refreshGatewayStatus === "function") {
          UI.refreshGatewayStatus();
        }
        if (typeof UI.notifyDesktopIfBackground === "function") {
          UI.notifyDesktopIfBackground(
            "Soma 执行失败",
            rawErr.slice(0, 120),
            "turn_failed"
          );
        }
        scheduleQueueDrainAfterTurn(ev.session_id, false);
        break;
      }
      case "turn_cancelled":
        if (isBgSession) {
          clearBgPendingSteer(evSid);
          const bgMeta = getExecMeta(evSid);
          bgMeta.wasRunningBeforeApproval = false;
          setPhase(evSid, "cancelled", {
            hasRealResult: false,
            turnIndex: ev.turn_index,
            resultSummary: "",
          });
          scheduleRenderSessions();
          break;
        }
        UI.hidePrefillHeartbeat();
        if (typeof UI.completeTurnTimeline === "function") {
          UI.completeTurnTimeline(ev.turn_index, "cancelled", { reason: ev.reason });
        }
        if (state.streamingCard && state.streamingCard.turnIndex === ev.turn_index) {
          cancelStreamingRaf(state.streamingCard);
          state.streamingCard.card.classList.remove("is-streaming");
          const titleNode = state.streamingCard.card.querySelector(".feed-title");
          if (titleNode) titleNode.textContent = `TURN CANCELLED #${ev.turn_index}`;
          state.streamingCard = null;
        }
        if (activeSid) {
          const meta = getExecMeta(activeSid);
          meta.wasRunningBeforeApproval = false;
          setPhase(activeSid, "cancelled", {
            hasRealResult: false,
            turnIndex: ev.turn_index,
            resultSummary: "",
          });
          scheduleRenderSessions();
        }
        state.reasoningCard = null;
        state.toolOutputCard = null;
        UI.setTurnRunning(false, activeSid);
        UI.appendFeed(
          "system",
          `已停止生成 · #${ev.turn_index}`,
          ev.reason || "用户已取消",
          [`session=${ev.session_id}`],
          false,
          false
        );
        UI.refreshActiveDetail();
        scheduleQueueDrainAfterTurn(ev.session_id, false);
        break;
      case "reasoning_delta": {
        if (isBgSession || !ev.delta) break;
        if (typeof UI.appendReasoningDelta === "function") {
          UI.appendReasoningDelta(ev);
        }
        break;
      }
      case "tool_output_delta": {
        if (isBgSession || !ev.chunk) break;
        if (typeof UI.appendToolOutputDelta === "function") {
          UI.appendToolOutputDelta(ev);
        }
        if (ev.tool_name === "run_command") {
          registerAiCompanionTabSafe("terminal", ev.session_id);
          if (typeof UI.appendTerminalStreamChunk === "function") {
            UI.appendTerminalStreamChunk(ev.chunk);
          }
        }
        break;
      }
      case "tool_call_proposed":
      case "tool_call_started": {
        registerAiCompanionTabSafe(companionTabForAiTool(ev.tool_name), ev.session_id);
        const targetSid = evSid || activeSid;
        if (targetSid) {
          const meta = getExecMeta(targetSid);
          const pendingCount = isBgSession ? Number(meta.pendingApprovals || 0) : state.pendingApprovals.size;
          if (pendingCount > 0 || meta.phase === "waiting_approval") {
            meta.wasRunningBeforeApproval = true;
            setPhase(targetSid, "waiting_approval");
          } else {
            setPhase(targetSid, "running");
          }
          scheduleRenderSessions();
        }
        if (isBgSession) break;
        if (typeof UI.recordToolStarted === "function") {
          UI.recordToolStarted(ev);
        }
        break;
      }
      case "approval_requested": {
        registerAiCompanionTabSafe("waiting", ev.session_id);
        const targetSid = evSid || activeSid;
        if (targetSid) {
          const meta = getExecMeta(targetSid);
          meta.wasRunningBeforeApproval =
            meta.phase === "running" ||
            meta.running ||
            Boolean(meta.liveTurnInFlight) ||
            (!isBgSession && Boolean(state.liveTurnInFlight));
          meta.pendingApprovals = isBgSession
            ? Number(meta.pendingApprovals || 0) + 1
            : Math.max(Number(meta.pendingApprovals || 0) + 1, state.pendingApprovals.size + 1);
          setPhase(targetSid, "waiting_approval");
        }
        if (!isBgSession) {
          UI.renderApprovalCard(ev.approval);
        }
        if (typeof UI.notifyDesktopIfBackground === "function") {
          const t =
            typeof UI.friendlyApprovalTitle === "function" && ev.approval
              ? UI.friendlyApprovalTitle(ev.approval)
              : "有操作等待你的确认";
          UI.notifyDesktopIfBackground("Soma 等待你的审批", t, "approval_requested");
        }
        scheduleRenderSessions();
        break;
      }
      case "approval_resolved": {
        if (isBgSession) {
          const meta = getExecMeta(evSid);
          meta.pendingApprovals = Math.max(0, Number(meta.pendingApprovals || 0) - 1);
          if (meta.pendingApprovals === 0 && meta.phase === "waiting_approval") {
            const shouldResume = Boolean(meta.wasRunningBeforeApproval || meta.liveTurnInFlight);
            meta.wasRunningBeforeApproval = false;
            setPhase(evSid, shouldResume ? "running" : "idle");
          }
          scheduleRenderSessions();
          break;
        }
        UI.markApprovalResolved(ev.approval_id, ev.approved, ev.reason, ev.scope);
        if (activeSid) {
          const meta = getExecMeta(activeSid);
          meta.pendingApprovals = state.pendingApprovals.size;
          if (meta.pendingApprovals === 0 && meta.phase === "waiting_approval") {
            const shouldResume = Boolean(
              meta.wasRunningBeforeApproval || meta.liveTurnInFlight || state.liveTurnInFlight
            );
            meta.wasRunningBeforeApproval = false;
            setPhase(activeSid, shouldResume ? "running" : "idle");
          }
        }
        scheduleRenderSessions();
        break;
      }
      case "model_tier_switched": {
        if (ev.session_id === state.activeSessionId) {
          state.modelTier = String(ev.tier || "executor");
          const sel = $("composer-tier-select");
          if (sel) {
            sel.value = state.modelTier;
            sel.title = `模型路由档位: ${state.modelTier}${ev.model_id ? ` · ${ev.model_id}` : ""}`;
          }
        }
        UI.appendFeed(
          "system",
          "MODEL TIER SWITCHED",
          `${ev.tier} (${ev.model_id || "default"})`,
          [`session=${ev.session_id}`],
          false,
          true
        );
        showToast(`模型档位已切换：${ev.tier}`);
        break;
      }
      case "plan_review_proposed":
        UI.renderPlanReviewCard(ev.plan);
        showToast("收到新的待审计划");
        break;
      case "plan_review_resolved": {
        UI.markPlanReviewResolved(
          ev.plan_id,
          ev.approved,
          ev.permission_mode,
          ev.feedback
        );
        if (ev.session_id) {
          UI.getSessionMeta(ev.session_id).permissionMode = ev.permission_mode;
        }
        if (ev.session_id === state.activeSessionId && ev.permission_mode) {
          if (typeof UI.syncPermissionUi === "function") {
            UI.syncPermissionUi(ev.permission_mode);
          }
        }
        UI.refreshActiveDetail();
        break;
      }
      case "reflection_completed":
        UI.appendFeed(
          "memory",
          "REFLECTION COMPLETED",
          `候选教训总数: ${ev.candidate_count ?? 0}（新增 ${ev.new_candidates ?? 0}）`,
          [`session=${ev.session_id}`],
          false,
          true
        );
        showToast(`反思完成：新增 ${ev.new_candidates ?? 0} 条候选记忆`);
        if ($("pane-memory") && $("pane-memory").classList.contains("is-active")) {
          UI.refreshEvolvedCandidates();
        }
        break;
      case "memory_candidate_updated":
        UI.appendFeed(
          "memory",
          "MEMORY CANDIDATE UPDATED",
          `${ev.candidate_id} -> ${ev.status}`,
          [`session=${ev.session_id}`],
          false,
          true
        );
        if ($("pane-memory") && $("pane-memory").classList.contains("is-active")) {
          UI.refreshEvolvedCandidates();
        }
        break;
      case "notification": {
        const isErr = ev.kind === "error" || ev.kind === "warning";
        showToast(String(ev.message || ev.kind || "通知"), isErr);
        UI.appendFeed(
          ev.kind === "error" ? "error" : "system",
          `NOTIFICATION · ${ev.kind || "info"}`,
          String(ev.message || ""),
          [`session=${ev.session_id}`],
          false,
          true
        );
        break;
      }
      case "tool_call_finished": {
        if (isBgSession) break;
        if (state.toolOutputCard && state.toolOutputCard.callId === ev.call_id) {
          state.toolOutputCard = null;
        }
        if (typeof UI.recordToolFinished === "function") {
          UI.recordToolFinished(ev);
        }
        if (ev.tool_name === "run_command") {
          registerAiCompanionTabSafe("terminal", ev.session_id);
          if (typeof UI.appendTerminalResult === "function") {
            UI.appendTerminalResult(ev);
          }
        }
        break;
      }
      case "engine_dispatched":
        registerAiCompanionTabSafe("subagents", ev.session_id);
        UI.appendFeed(
          "dispatch",
          `4771 DISPATCHED · ${ev.job_id}`,
          `role=${ev.role} · max_cost_tier=${ev.max_cost_tier}`,
          [`session=${ev.session_id}`]
        );
        scheduleRefreshEngine();
        scheduleRefreshCompanionWaiting();
        break;
      case "engine_mission_updated":
        if (
          ev.needs_action ||
          ev.state === "running" ||
          ev.state === "queued" ||
          ev.state === "needs_action"
        ) {
          registerAiCompanionTabSafe("waiting", ev.session_id);
        }
        UI.appendFeed(
          "dispatch",
          `MISSION ${String(ev.action || "update").toUpperCase()} · ${ev.mission_id || "mission"}`,
          `state=${ev.state || "unknown"}${ev.phase ? ` · phase=${ev.phase}` : ""}`,
          [`session=${ev.session_id}`]
        );
        scheduleRefreshEngine();
        scheduleRefreshCompanionWaiting();
        if (ev.needs_action) {
          showToast(`Mission ${ev.mission_id || ""} 需要澄清或确认`);
        }
        break;
      case "session_created":
        scheduleRefreshSessions();
        break;
      case "extension_state_changed":
        UI.refreshExtensions();
        UI.refreshToolsOverview();
        if (typeof UI.isCompanionOpen === "function" && UI.isCompanionOpen()) {
          UI.refreshCompanionPlugins();
        }
        if (ev.extension_id && ev.extension_id !== "*") {
          showToast(`扩展 ${ev.extension_id} 状态：${ev.status}`);
        }
        break;
      case "permission_mode_switched": {
        if (ev.session_id) {
          UI.getSessionMeta(ev.session_id).permissionMode = ev.permission_mode;
        }
        if (ev.session_id === state.activeSessionId && typeof UI.syncPermissionUi === "function") {
          UI.syncPermissionUi(ev.permission_mode);
        }
        UI.appendFeed(
          "system",
          "PERMISSION MODE SWITCHED",
          `Session permission mode switched to ${ev.permission_mode}.`,
          [`session=${ev.session_id}`],
          false,
          true
        );
        const permLabel =
          typeof UI.formatPermissionLabel === "function"
            ? UI.formatPermissionLabel(ev.permission_mode)
            : String(ev.permission_mode);
        showToast(`权限模式已切换：${permLabel}`);
        scheduleRenderSessions();
        UI.refreshActiveDetail();
        break;
      }
      case "subagent_status_updated":
        registerAiCompanionTabSafe("subagents", ev.session_id);
        if (typeof UI.upsertInlineSubagentCard === "function") {
          UI.upsertInlineSubagentCard(ev);
        }
        UI.appendFeed(
          "dispatch",
          `SUBAGENT · ${ev.job_id}`,
          ev.summary ? `${ev.status}: ${ev.summary}` : String(ev.status || "updated"),
          [`session=${ev.session_id}`],
          false,
          true
        );
        if (typeof UI.refreshCompanionSubagents === "function" && typeof UI.isCompanionOpen === "function" && UI.isCompanionOpen()) {
          scheduleCoalesced("refreshCompanionSubagents", () => UI.refreshCompanionSubagents(), SSE_COALESCE_MS);
        }
        scheduleRefreshCompanionWaiting();
        break;
      case "hook_executed": {
        const verdict = ev.allowed ? "allow" : "deny";
        const detail = ev.detail ? ` · ${ev.detail}` : "";
        UI.appendFeed(
          ev.allowed ? "system" : "error",
          `HOOK · ${ev.extension_id}`,
          `${ev.event} (${verdict})${detail}`,
          [`session=${ev.session_id}`],
          false,
          true
        );
        break;
      }
      case "compaction_started":
        UI.appendFeed(
          "system",
          "COMPACTION STARTED",
          `status=${ev.status || "running"}`,
          [`session=${ev.session_id}`],
          false,
          true
        );
        break;
      case "compaction_finished":
        UI.appendFeed(
          "system",
          "COMPACTION FINISHED",
          `status=${ev.status || "completed"}`,
          [`session=${ev.session_id}`],
          false,
          true
        );
        if (typeof UI.refreshContextMeter === "function") {
          UI.refreshContextMeter(state.activeSessionId);
        }
        break;
      case "diff_annotations_updated":
        if (!isBgSession) UI.refreshAnnotations();
        break;
      case "swarm_projected":
        UI.renderSwarmProjection(ev.projection || null);
        break;
      case "best_of_n_race_completed":
        if (isBgSession) break;
        if (ev.report) {
          if (typeof UI.renderRaceReport === "function") UI.renderRaceReport(ev.report);
          const wId = ev.report.winner ? ev.report.winner.candidate_id : "none";
          UI.appendFeed(
            "plan",
            `BEST-OF-N RACE · winner=${wId}`,
            `evaluated=${ev.report.evaluated_count} · auto_merged=${ev.report.auto_merged}`,
            [`session=${ev.session_id}`],
            false,
            true
          );
          showToast(`Best-of-N 竞速完成：winner=${wId}`);
        }
        break;
      case "coprocessor_summary_ready":
        UI.appendFeed(
          "dispatch",
          `COPROCESSOR · ${ev.slot_id}`,
          `[${ev.tool_name} · ${ev.archive_ref}]\n${ev.summary || ""}`,
          [`session=${ev.session_id}`],
          false,
          true
        );
        break;
      case "call_usage_recorded":
        if (ev.record) {
          state.usageCallsCache.push(ev.record);
          const inputTok = Number(ev.record.input_tokens || 0);
          const cachedTok = Number(ev.record.cached_input_tokens || 0);
          if (ev.session_id && inputTok > 0) {
            UI.getSessionMeta(ev.session_id).cacheHitRatePct = (cachedTok / inputTok) * 100;
            scheduleRenderSessions();
          }
          UI.renderUsageFilterBar(state.usageCallsCache);
          UI.renderUsageCallsList();
        }
        if ($("pane-tokens") && $("pane-tokens").classList.contains("is-active")) {
          UI.refreshUsageCalls();
        }
        break;
      default:
        break;
    }
  }

  async function runLiveTurn(content, opts) {
    const options = opts && typeof opts === "object" ? opts : {};
    const reqSessionId = options.sessionId || state.activeSessionId;
    if (!reqSessionId) {
      throw new Error("当前没有活跃会话，请先新建或选择一个会话");
    }
    if (typeof UI.isSessionDeleted === "function" && UI.isSessionDeleted(reqSessionId)) {
      return;
    }
    const hasExplicitIds = Array.isArray(options.attachmentIds);
    const useStaged = !hasExplicitIds && options.useStagedAttachments === true;
    const captureImgs = () =>
      hasExplicitIds
        ? options.attachmentIds.filter(Boolean)
        : useStaged && Array.isArray(state.stagedAttachments)
          ? state.stagedAttachments.filter((a) => a && (!a.sessionId || a.sessionId === reqSessionId))
          : [];
    const trimmedContent = String(content ?? "").trim();
    if (!trimmedContent) {
      const hasImgs = captureImgs().length > 0;
      throw new Error(hasImgs ? "图片消息需要补充文字说明后再发送" : "消息内容不能为空");
    }
    if (reqSessionId !== state.activeSessionId) return;
    if (!state.gateway || !state.gateway.configured) {
      showToast("请先连接模型", true);
      const pendingIntent = buildPendingIntent(
        reqSessionId,
        trimmedContent,
        trimmedContent,
        captureImgs(),
        [],
        "fromFirstMessage",
        options.kind || "message",
        {
          source: options.source || "studio",
          originalInputText:
            options.originalInputText !== undefined ? options.originalInputText : trimmedContent,
          fromSlashLive: Boolean(options.fromSlashLive),
          geekDraftVersion: options.geekDraftVersion,
          queueItemId: options.queueItemId,
          queueItem: options.queueItem,
        }
      );
      UI.openGatewayDialog({ fromFirstMessage: true, pendingIntent });
      return { ok: false, deferredToGateway: true };
    }
    if (typeof UI.gatewayNeedsAuth === "function" && UI.gatewayNeedsAuth(state.gateway)) {
      const pendingIntent = buildPendingIntent(
        reqSessionId,
        trimmedContent,
        trimmedContent,
        captureImgs(),
        [],
        "missing_auth",
        options.kind || "message",
        {
          source: options.source || "studio",
          originalInputText:
            options.originalInputText !== undefined ? options.originalInputText : trimmedContent,
          fromSlashLive: Boolean(options.fromSlashLive),
          geekDraftVersion: options.geekDraftVersion,
          queueItemId: options.queueItemId,
          queueItem: options.queueItem,
        }
      );
      UI.openGatewayDialog({ reason: "missing_auth", pendingIntent });
      return { ok: false, deferredToGateway: true };
    }
    const reqSelSeq = state.selectionSeq;
    const reqSubmitSeq =
      options.submitSeq !== undefined && options.submitSeq !== null
        ? Number(options.submitSeq)
        : typeof UI.nextSubmissionSeq === "function"
          ? UI.nextSubmissionSeq(reqSessionId)
          : 0;
    const isLatestSubmit = () => {
      if (!reqSubmitSeq || !(state.latestSubmitSeqBySession instanceof Map)) return true;
      const latest = Number(state.latestSubmitSeqBySession.get(reqSessionId) || 0);
      return reqSubmitSeq >= latest;
    };
    const meta =
      typeof UI.ensureSessionExecMeta === "function"
        ? UI.ensureSessionExecMeta(reqSessionId)
        : UI.getSessionMeta(reqSessionId);
    const attachmentIds = hasExplicitIds
      ? options.attachmentIds.filter(Boolean)
      : useStaged
        ? (Array.isArray(state.stagedAttachments)
            ? state.stagedAttachments
                .filter((a) => a && (!a.sessionId || a.sessionId === reqSessionId))
                .map((a) => a.id)
            : [])
        : [];
    const attMeta = attachmentIds.length ? [`attachments=${attachmentIds.length}`] : [];
    UI.appendFeed("user", "你", trimmedContent, attMeta, false, false);
    if (typeof UI.resetTimelineState === "function") {
      UI.resetTimelineState();
    }
    UI.scrollStreamToBottom(true);
    if (useStaged) {
      UI.clearStagedAttachments(reqSessionId);
    }
    meta.liveTurnInFlight = true;
    state.liveTurnInFlight = true;
    UI.setTurnRunning(true, reqSessionId);
    if (typeof options.onDispatched === "function") {
      options.onDispatched();
    }
    try {
      await API.submitTurn(reqSessionId, {
        content: trimmedContent,
        requested_tool_names: [],
        memory_query: null,
        dry_run: false,
        stream: true,
        timestamp_ms: Date.now(),
        attachment_ids: attachmentIds,
      });
      if (
        !(typeof UI.isSessionDeleted === "function" && UI.isSessionDeleted(reqSessionId)) &&
        state.activeSessionId === reqSessionId &&
        state.selectionSeq === reqSelSeq
      ) {
        await UI.refreshActiveDetail();
      }
    } finally {
      const deleted =
        typeof UI.isSessionDeleted === "function" && UI.isSessionDeleted(reqSessionId);
      if (!deleted) {
        const curMeta =
          typeof UI.ensureSessionExecMeta === "function"
            ? UI.ensureSessionExecMeta(reqSessionId)
            : UI.getSessionMeta(reqSessionId);
        const latest = isLatestSubmit();
        if (latest) {
          curMeta.liveTurnInFlight = false;
        }
        const stillActive =
          state.activeSessionId === reqSessionId && state.selectionSeq === reqSelSeq;
        if (stillActive) {
          if (latest) {
            state.liveTurnInFlight = false;
            if (typeof UI.finalizePendingTimeline === "function") {
              UI.finalizePendingTimeline();
            }
            UI.setTurnRunning(false, reqSessionId);
          }
        } else {
          if (latest && curMeta.phase === "running") {
            if (typeof UI.setSessionPhase === "function") {
              UI.setSessionPhase(reqSessionId, curMeta.hasRealResult ? "completed" : "idle");
            } else {
              curMeta.running = false;
            }
          }
          scheduleRenderSessions();
        }
      }
    }
  }

  async function runDryTurn(content, opts) {
    const options = opts && typeof opts === "object" ? opts : {};
    const reqSessionId = options.sessionId || state.activeSessionId;
    if (!reqSessionId) {
      throw new Error("当前没有活跃会话，请先新建或选择一个会话");
    }
    if (typeof UI.isSessionDeleted === "function" && UI.isSessionDeleted(reqSessionId)) {
      return;
    }
    const hasExplicitIds = Array.isArray(options.attachmentIds);
    const useStaged = !hasExplicitIds && options.useStagedAttachments === true;
    const attachmentIds = hasExplicitIds
      ? options.attachmentIds.filter(Boolean)
      : useStaged
        ? (Array.isArray(state.stagedAttachments)
            ? state.stagedAttachments
                .filter((a) => a && (!a.sessionId || a.sessionId === reqSessionId))
                .map((a) => a.id)
            : [])
        : [];
    const trimmedContent = String(content ?? "").trim();
    if (!trimmedContent) {
      throw new Error(attachmentIds.length > 0 ? "图片消息需要补充文字说明后再发送" : "消息内容不能为空");
    }
    if (reqSessionId !== state.activeSessionId) return;
    const reqSelSeq = state.selectionSeq;
    const attMeta = attachmentIds.length ? [`attachments=${attachmentIds.length}`] : [];
    UI.appendFeed("user", "你", trimmedContent, attMeta, false, false);
    UI.scrollStreamToBottom(true);
    if (useStaged) {
      UI.clearStagedAttachments(reqSessionId);
    }
    const outcome = await API.submitTurn(reqSessionId, {
      content: trimmedContent,
      requested_tool_names: [],
      memory_query: null,
      dry_run: true,
      stream: false,
      timestamp_ms: Date.now(),
      attachment_ids: attachmentIds,
    });
    if (
      (typeof UI.isSessionDeleted === "function" && UI.isSessionDeleted(reqSessionId)) ||
      state.activeSessionId !== reqSessionId ||
      state.selectionSeq !== reqSelSeq
    ) {
      return;
    }
    UI.appendFeed(
      "plan",
      "Soma · 规划预览",
      trimmedContent,
      [
        `turn=#${outcome.turn_index}`,
        `prefix=${shortHash(outcome.plan.prefix_sha256)}`,
        `compacted=${outcome.compacted}`,
        `recalled=${(outcome.recalled_memory_ids || []).length}`,
        "provenance=dry_run",
      ],
      true,
      false
    );
    await UI.refreshActiveDetail();
  }

  async function runDispatch(prompt, role, workspaceKey) {
    if (!state.activeSessionId || !prompt.trim()) return;
    const res = await API.dispatchToEngine(state.activeSessionId, {
      prompt: prompt.trim(),
      role: role || "readonly",
      max_cost_tier: "free_pool",
      workspace_key: workspaceKey || null,
      owned_files: [],
      async_mode: true,
    });
    $("dispatch-result-box").textContent = JSON.stringify(res, null, 2);
    UI.appendFeed("dispatch", `ENGINE DISPATCH (${role || "readonly"})`, JSON.stringify(res));
    showToast("已向 axon-rs :4771 派发任务");
    await UI.refreshEngine();
  }

  async function executeSlashCommand(raw, opts) {
    const options = opts && typeof opts === "object" ? opts : {};
    const trimmed = raw.trim();
    const parts = trimmed.split(/\s+/);
    const cmd = parts[0].toLowerCase();
    const rest = trimmed.slice(cmd.length).trim();

    const requireActiveSession = () => {
      if (!state.activeSessionId) {
        throw new Error("当前没有活跃会话，请先新建或选择一个会话");
      }
      return state.activeSessionId;
    };

    try {
      switch (cmd) {
        case "/help":
          UI.appendFeed(
            "system",
            "SLASH COMMANDS",
            "/new <id> · /mode <studio|geek_tui|native_tui> · /live <msg> · /gateway · /tools · /ls [path] · /read <path> · /grep <q> · /approve <id> · /reject <id> · /dispatch <prompt> · /engine · /mem <topic> <text> · /recall <query> · /audit · /tui · /help",
            [],
            false
          );
          break;
        case "/tools": {
          const ov = await API.getTools();
          UI.appendFeed(
            "system",
            `TOOLS · ${ov.workspace_root}`,
            (ov.tools || []).map((t) => `- ${t.name} (${t.access_mode}): ${t.summary}`).join("\n"),
            [],
            false
          );
          break;
        }
        case "/ls":
          await API.invokeTool(requireActiveSession(), {
            tool_name: "list_files",
            arguments: rest ? { path: rest } : {},
            timestamp_ms: Date.now(),
          });
          break;
        case "/read":
          if (!rest) throw new Error("用法: /read <path>");
          await API.invokeTool(requireActiveSession(), {
            tool_name: "read_file",
            arguments: { path: rest },
            timestamp_ms: Date.now(),
          });
          break;
        case "/grep":
          if (!rest) throw new Error("用法: /grep <query>");
          await API.invokeTool(requireActiveSession(), {
            tool_name: "search_text",
            arguments: { query: rest },
            timestamp_ms: Date.now(),
          });
          break;
        case "/approve": {
          const sid = requireActiveSession();
          const id =
            rest ||
            Array.from(state.pendingApprovals.entries())
              .filter(([, a]) => !a || !a.session_id || String(a.session_id).trim() === String(sid).trim())
              .map(([k]) => k)[0];
          if (!id) throw new Error("无待审批项");
          await API.resolveApproval(sid, id, {
            approve: true,
            timestamp_ms: Date.now(),
          });
          break;
        }
        case "/reject": {
          const sid = requireActiveSession();
          const id =
            rest ||
            Array.from(state.pendingApprovals.entries())
              .filter(([, a]) => !a || !a.session_id || String(a.session_id).trim() === String(sid).trim())
              .map(([k]) => k)[0];
          if (!id) throw new Error("无待审批项");
          await API.resolveApproval(sid, id, {
            approve: false,
            reason: "rejected via command",
            timestamp_ms: Date.now(),
          });
          break;
        }
        case "/gateway":
          await UI.refreshGatewayStatus();
          UI.appendFeed(
            "system",
            "GATEWAY STATUS",
            state.gateway && state.gateway.configured
              ? `${state.gateway.api_format} · ${state.gateway.provider_id} @ ${state.gateway.endpoint_url} (${state.gateway.default_model})${state.gateway.has_auth ? " · auth=ok" : " · auth=none"}`
              : "Not configured. Open the Gateway tab in Studio mode to set endpoint/key.",
            [],
            false
          );
          break;
        case "/live": {
          if (!rest) throw new Error("用法: /live <prompt>");
          const targetSid = options.sessionId || requireActiveSession();
          const source = options.source || (state.viewMode === "geek_tui" ? "geek" : "studio");
          const originalInputText =
            options.originalInputText !== undefined ? String(options.originalInputText) : raw;
          const liveRes = await runLiveTurn(rest, {
            sessionId: targetSid,
            source,
            originalInputText,
            fromSlashLive: true,
            kind: "message",
            queueItemId: options.queueItemId,
            queueItem: options.queueItem,
            submitSeq: options.submitSeq,
            onDispatched: options.onDispatched,
            geekDraftVersion:
              source === "geek" && typeof UI.getGeekDraftVersion === "function"
                ? UI.getGeekDraftVersion(targetSid)
                : undefined,
            attachmentIds: [],
            useStagedAttachments: false,
          });
          if (liveRes && liveRes.deferredToGateway) {
            return { ok: false, deferredToGateway: true, cmd: "/live" };
          }
          break;
        }
        case "/engine":
          await UI.refreshEngine();
          UI.appendFeed("system", "ENGINE REFRESHED", $("engine-label").textContent);
          break;
        case "/slots": {
          const hs = await API.getHealthySlots("writer", "");
          if (typeof UI.renderHealthySlots === "function") UI.renderHealthySlots(hs);
          const summary = hs.standalone_mode
            ? `standalone_mode (${hs.reason || ":4771 offline"})`
            : `online | writer_healthy=${(hs.writer && hs.writer.healthy_slots ? hs.writer.healthy_slots.length : 0)} | excluded=${(hs.writer && hs.writer.exclude_slots ? hs.writer.exclude_slots.length : 0)} | coprocessor=${hs.local_coprocessor ? hs.local_coprocessor.slot_id : "none"}`;
          UI.appendFeed("dispatch", "HEALTHY SLOTS", summary, [], false);
          break;
        }
        case "/race": {
          const rep = await API.getLatestRace(requireActiveSession());
          if (typeof UI.renderRaceReport === "function") UI.renderRaceReport(rep);
          if (!rep) {
            UI.appendFeed("system", "BEST-OF-N RACE", "(no race recorded in this session yet)", [], false);
          } else {
            const w = rep.winner;
            const text = w
              ? `winner=${w.candidate_id} (${w.total_changed_lines} lines, exit=${w.exit_code}) · eliminated=${(rep.eliminated || []).length} · auto_merged=${rep.auto_merged}`
              : `no winner · eliminated=${(rep.eliminated || []).length} · auto_merged=${rep.auto_merged}`;
            UI.appendFeed("plan", "BEST-OF-N RACE", text, [], false);
          }
          break;
        }
        case "/mode":
          if (!rest) throw new Error("用法: /mode <studio|geek_tui|native_tui>");
          await UI.switchViewModeRemote(rest);
          break;
        case "/tui":
          await UI.runOpenNativeTui();
          break;
        case "/ext": {
          const ov = await API.listExtensions();
          const lines = (ov.extensions || []).map((e) => {
            const mcpInfo =
              e.mcp_servers_count > 0
                ? ` mcp=${e.mcp_runtime_status || "stopped"}(${e.mcp_tools_count || 0} tools)`
                : "";
            return `${e.id} [${e.health}]${mcpInfo} v${e.version}${e.diagnostic ? ` - ${e.diagnostic}` : ""}`;
          });
          UI.appendFeed(
            "system",
            `EXTENSIONS (Contract v${ov.contract_version})`,
            lines.length ? lines.join("\n") : "(none installed)"
          );
          break;
        }
        case "/audit":
          requireActiveSession();
          await UI.runExportAudit();
          break;
        case "/new":
          if (!rest) throw new Error("用法: /new <session_id>");
          await API.createSession({
            session_id: rest,
            model_id: "axon-default",
            provider_id: "axon-local",
            timestamp_ms: Date.now(),
          });
          await UI.selectSession(rest);
          break;
        case "/dispatch":
          if (!rest) throw new Error("用法: /dispatch <prompt>");
          requireActiveSession();
          await runDispatch(rest, "readonly", null);
          break;
        case "/mem": {
          const idx = rest.indexOf(" ");
          if (idx <= 0) throw new Error("用法: /mem <topic> <content>");
          const topic = rest.slice(0, idx).trim();
          const content = rest.slice(idx + 1).trim();
          const entry = await API.writeMemory({
            entry_id: `mem-${Date.now()}`,
            topic,
            scope: "project",
            content,
            source: "soma-desktop",
            session_id: state.activeSessionId,
            recorded_at_ms: Date.now(),
            trust_tier: "user",
            verified: true,
            tags: ["desktop"],
          });
          UI.appendFeed("memory", `MEMORY WRITTEN · ${entry.topic}`, entry.content, [
            `id=${entry.entry_id}`,
            `trust=${entry.provenance.trust_tier}`,
          ]);
          break;
        }
        case "/recall": {
          if (!rest) throw new Error("用法: /recall <query>");
          const hits = await API.recallMemory({
            query: rest,
            scope: null,
            tags: [],
            min_trust: null,
            include_superseded: false,
            limit: 8,
            max_total_bytes: null,
          });
          UI.renderRecallHits(hits);
          const body = hits.length
            ? hits.map((h) => `[score:${h.score}] (${h.entry.topic}) ${h.entry.content}`).join("\n")
            : "(no hits)";
          UI.appendFeed("memory", `MEMORY RECALL · ${hits.length} hits`, body);
          break;
        }
        default:
          UI.appendFeed("error", "UNKNOWN COMMAND", `未知命令 ${cmd}，输入 /help 查看列表。`);
          return { ok: false, unknownCommand: true, cmd };
      }
      return { ok: true, cmd };
    } catch (err) {
      const errMsg = err && err.message ? String(err.message) : String(err);
      const uncertain = isUncertainSubmitError(err);
      if (!options.deferFailureHandling) {
        if (!options.sessionId || options.sessionId === state.activeSessionId) {
          UI.appendFeed("error", `COMMAND ERROR (${cmd})`, errMsg);
          showToast(errMsg, true);
        }
      }
      return { ok: false, unknownCommand: false, cmd, error: errMsg, err, uncertain };
    }
  }

  function markQueueItemSubmittedOnce(queueItemId) {
    return markQueueItemSubmitted(queueItemId);
  }

  function unmarkQueueItemSubmitted(queueItemId) {
    const id = queueItemId ? String(queueItemId).trim() : "";
    if (!id) return;
    submittedQueueItemIds.delete(id);
  }

  Object.assign(UI, {
    SSE_COALESCE_MS,
    isAuthErrorMessage,
    isUncertainSubmitError,
    recordTurnFailure,
    isDuplicateTurnFailure,
    formatFailureToast,
    connectSse,
    backfillSessionAfterReconnect,
    handleBridgeEvent,
    runLiveTurn,
    runDryTurn,
    submitQueuedMessage,
    markQueueItemSubmittedOnce,
    unmarkQueueItemSubmitted,
    runDispatch,
    executeSlashCommand,
  });
})();
