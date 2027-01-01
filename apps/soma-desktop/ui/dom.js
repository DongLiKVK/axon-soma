(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const API = window.SomaAPI;
  const CLIENT_ID = "soma-desktop-ui";
  const MAX_DOM_CARDS = 80;
  const MAX_RUNTIME_ERRORS = 20;
  const ERROR_TOAST_MIN_INTERVAL_MS = 4000;
  const ALLOWED_THEME_TOKENS = [
    "--accent",
    "--accent-soft",
    "--accent-ink",
    "--bg-canvas",
    "--bg-rail",
    "--bg-surface",
    "--bg-user-bubble",
  ];
  const ALLOWED_IMAGE_TYPES = new Set(["image/png", "image/jpeg", "image/webp"]);
  const PANEL_LABELS = {
    tools: "工作区",
    tokens: "用量",
    checkpoints: "快照",
    harness: "治理",
    extensions: "扩展",
    automation: "自动化",
    dispatch: "算力",
    memory: "记忆",
    audit: "审计",
  };

  const WINDOW_ID =
    window.crypto && typeof window.crypto.randomUUID === "function"
      ? window.crypto.randomUUID()
      : `win-${Date.now()}-${Math.random().toString(16).slice(2, 10)}`;
  let windowClosedSent = false;
  let heartbeatFailCount = 0;
  let pendingUiPrefsPatch = null;
  let uiPrefsSyncTimer = null;

  const state = {
    meta: null,
    gateway: null,
    sessions: [],
    sessionMeta: new Map(),
    activeSessionId: null,
    pendingSessionId: null,
    switchingSession: false,
    selectionSeq: 0,
    pendingAttachSeq: 0,
    sseGen: 0,
    activeSessionAbort: null,
    activeDetail: null,
    lastRenderedSeq: 0,
    sseWasDisconnected: false,
    runtimeErrors: [],
    lastErrorToastAt: 0,
    viewMode: "studio",
    sessionFilter: "",
    composerTab: "turn",
    sse: null,
    lastAuditJson: "",
    feedItems: [],
    oldestSeq: null,
    hasMore: false,
    totalRecords: 0,
    turnRunning: false,
    streamingCard: null,
    reasoningCard: null,
    toolOutputCard: null,
    activeTurnTimeline: null,
    annotations: [],
    reviewDiffMode: "split",
    reviewDiffData: null,
    reviewSelectedFile: null,
    reviewInlineEditor: null,
    pendingApprovals: new Map(),
    approvalCards: new Map(),
    planReviewCards: new Map(),
    subagentFeedCards: new Map(),
    collapsedWorkspaceGroups: new Set(),
    expandedWorkspaceSessionGroups: new Set(),
    sidebarSessionFilterMode: "active",
    sidebarWorkspaceSort: "recent",
    lastNonPlanPermissionMode: "safe_auto",
    lspStatus: null,
    modelTier: "executor",
    evolvedCandidates: [],
    hasConversation: false,
    activeThemeTokens: {},
    activeRoutingHints: [],
    stagedAttachments: [],
    pendingRewindCheckpointId: null,
    pendingFirstMessage: null,
    allowDryRunWithoutGateway: false,
    gatewayBannerDismissed: false,
    gatewayReachable: null,
    allowUnauthenticatedGateway: false,
    gatewayAuthError: false,
    lastTurnFailure: null,
    toolLoadingMode: "progressive",
    workspaceRoot: "",
    engineAvailable: false,
    healthySlots: null,
    latestRaceReport: null,
    raceApplyPreviewed: false,
    sandboxProbe: null,
    sandboxFailClosed: true,
    usageCallsCache: [],
    usageBreakdownCache: null,
    usageProvenanceFilter: "all",
    streamAutoScroll: true,
    streamHasUnread: false,
    chatReadingAnchors: new Map(),
    sessionDrafts: new Map(),
    geekSessionDrafts: new Map(),
    sessionAttachments: new Map(),
    sessionTextAttachments: new Map(),
    pendingSteerBySession: new Map(),
    attachmentEpochBySession: new Map(),
    pendingUploadsBySession: new Map(),
    textAttachmentEpochBySession: new Map(),
    activeAttachmentBatchesBySession: new Map(),
    draftVersionBySession: new Map(),
    geekDraftVersionBySession: new Map(),
    stashedDraftsBySession: new Map(),
    editingQueueItemBySession: new Map(),
    failedSubmissionsBySession: new Map(),
    sessionFailureNotices: new Map(),
    deletedSessionIds: new Set(),
    latestSubmitSeqBySession: new Map(),
    inFlightCommandSubmissions: new Map(),
    promptHistory: [],
    inMemoryProfileKeys: new Map(),
    desktopNotifyEnabled: true,
    lastDrawerView: "home",
    engineTimer: null,
    toastTimer: null,
  };

  let suppressForcedBottomScroll = false;
  let restoringAnchorGuard = 0;
  let anchorRafId = null;
  let anchorSettleTimer = null;
  let anchorRestoreInFlight = false;
  let userScrolledSinceRestore = false;

  function setInstantScrollTop(stream, nextTop) {
    if (!stream) return;
    const safeTop = Math.max(0, Number(nextTop) || 0);
    if (typeof stream.scrollTo === "function") {
      try {
        stream.scrollTo({ top: safeTop, behavior: "instant" });
        return;
      } catch {
        // Fall through for older WebViews / minimal test mocks.
      }
    }
    stream.scrollTop = safeTop;
  }

  function clearAnchorTimers() {
    if (anchorRafId !== null && typeof cancelAnimationFrame === "function") {
      cancelAnimationFrame(anchorRafId);
      anchorRafId = null;
    }
    if (anchorSettleTimer !== null) {
      clearTimeout(anchorSettleTimer);
      anchorSettleTimer = null;
    }
  }

  function finishAnchorRestore() {
    clearAnchorTimers();
    if (anchorRestoreInFlight) {
      anchorRestoreInFlight = false;
      restoringAnchorGuard = Math.max(0, restoringAnchorGuard - 1);
    }
  }

  function markUserScrolledChat() {
    finishAnchorRestore();
    userScrolledSinceRestore = true;
  }

  function isStreamVisible() {
    const stream = $("event-stream");
    if (!stream || stream.classList.contains("is-hidden")) return false;
    const wb = $("workbench");
    if (wb && wb.getAttribute("data-stage-view") === "panel") return false;
    return stream.clientHeight > 0 && stream.scrollHeight > 0;
  }

  function isStreamNearBottom(threshold = 96) {
    const stream = $("event-stream");
    if (!stream) return true;
    const distance = stream.scrollHeight - stream.scrollTop - stream.clientHeight;
    return distance <= threshold;
  }

  function getStreamAnchorKey(node) {
    if (!node || node.nodeType !== 1) return null;
    if (node.dataset) {
      if (node.dataset.recordSeq) return `seq:${node.dataset.recordSeq}`;
      if (node.dataset.cardKey) return `key:${node.dataset.cardKey}`;
      if (node.dataset.approvalId) return `appr:${node.dataset.approvalId}`;
    }
    if (node.id) return `id:${node.id}`;
    const kindCls = Array.from(node.classList || [])
      .filter((c) => c.startsWith("kind-"))
      .join(",");
    const titleEl = node.querySelector && node.querySelector(".feed-title");
    const bodyEl = node.querySelector && node.querySelector(".feed-body");
    const titleText = titleEl ? String(titleEl.textContent || "").trim().slice(0, 40) : "";
    const bodyText = bodyEl
      ? String(bodyEl.textContent || "").replace(/\s+/g, " ").trim().slice(0, 64)
      : "";
    if (!kindCls && !titleText && !bodyText) return null;
    return `card:${kindCls}|${titleText}|${bodyText}`;
  }

  function findStreamAnchorElement(stream, anchor) {
    if (!stream || !anchor || !stream.children || !stream.children.length) return null;
    const children = stream.children;
    const idx = typeof anchor.anchorIdx === "number" ? anchor.anchorIdx : -1;
    if (idx >= 0 && idx < children.length) {
      const candidate = children[idx];
      if (!anchor.anchorKey || getStreamAnchorKey(candidate) === anchor.anchorKey) {
        return { el: candidate, idx, exact: true };
      }
    }
    if (anchor.anchorKey) {
      let best = null;
      let bestIdx = -1;
      let bestDist = Infinity;
      for (let i = 0; i < children.length; i += 1) {
        if (getStreamAnchorKey(children[i]) === anchor.anchorKey) {
          const dist = idx >= 0 ? Math.abs(i - idx) : i;
          if (dist < bestDist) {
            bestDist = dist;
            best = children[i];
            bestIdx = i;
          }
        }
      }
      if (best) return { el: best, idx: bestIdx, exact: true };
    }
    // Anchored card was evicted (e.g. folded into olderTurnsBucket); pick nearest non-bucket card.
    const startIdx = idx >= 0 ? Math.max(0, Math.min(idx, children.length - 1)) : 0;
    const fallbackEl = children[startIdx];
    if (fallbackEl && fallbackEl.classList && fallbackEl.classList.contains("older-turns-bucket") && startIdx + 1 < children.length) {
      return { el: children[startIdx + 1], idx: startIdx + 1, exact: false };
    }
    return { el: fallbackEl, idx: startIdx, exact: false };
  }

  function saveChatReadingAnchor(sessionIdOverride, opts) {
    const sid = sessionIdOverride || state.activeSessionId;
    if (!sid) return null;
    if (!(state.chatReadingAnchors instanceof Map)) {
      state.chatReadingAnchors = new Map();
    }
    const existing = state.chatReadingAnchors.get(sid) || null;
    const force = Boolean(opts && opts.force);
    const respectSettle = Boolean(opts && opts.respectSettle);
    if (respectSettle && existing && !userScrolledSinceRestore && !force) {
      return existing;
    }
    if ((restoringAnchorGuard > 0 || anchorRestoreInFlight) && !force) {
      return existing;
    }
    if (!isStreamVisible()) {
      return existing;
    }
    const stream = $("event-stream");
    const forceAtBottom = Boolean(opts && opts.forceAtBottom);
    const atBottom = forceAtBottom ? true : isStreamNearBottom(96);
    const streamRect = stream.getBoundingClientRect();
    const children = stream.children;
    let anchorIdx = -1;
    let anchorKey = null;
    let offsetPx = 0;

    if (!forceAtBottom) {
      for (let i = 0; i < children.length; i += 1) {
        const child = children[i];
        if (!child || typeof child.getBoundingClientRect !== "function") continue;
        const rect = child.getBoundingClientRect();
        if (rect.height === 0 && rect.width === 0) continue;
        const bodyEl = child.querySelector && child.querySelector(".feed-body");
        const refRect = bodyEl && typeof bodyEl.getBoundingClientRect === "function"
          ? bodyEl.getBoundingClientRect()
          : rect;
        const refBottom = refRect.height > 0 ? refRect.bottom : rect.bottom;
        if (refBottom > streamRect.top + 16) {
          anchorIdx = i;
          anchorKey = getStreamAnchorKey(child);
          offsetPx = Math.round((rect.top - streamRect.top) * 100) / 100;
          break;
        }
      }
    }
    if (anchorIdx < 0 && children.length > 0) {
      const lastIdx = children.length - 1;
      const rect = children[lastIdx].getBoundingClientRect();
      anchorIdx = lastIdx;
      anchorKey = getStreamAnchorKey(children[lastIdx]);
      offsetPx = forceAtBottom ? 0 : Math.round((rect.top - streamRect.top) * 100) / 100;
    }

    const anchor = {
      atBottom,
      anchorIdx,
      anchorKey,
      offsetPx,
      scrollTop: Math.round(
        (forceAtBottom ? Math.max(0, stream.scrollHeight - stream.clientHeight) : stream.scrollTop) * 100
      ) / 100,
    };
    state.chatReadingAnchors.set(sid, anchor);
    if (sid === state.activeSessionId) {
      state.streamAutoScroll = atBottom;
      if (atBottom) state.streamHasUnread = false;
    }
    return anchor;
  }

  function applyReadingAnchorNow(sid) {
    const stream = $("event-stream");
    if (!stream || !isStreamVisible()) return false;
    const anchor = state.chatReadingAnchors instanceof Map ? state.chatReadingAnchors.get(sid) : null;
    if (!anchor) return false;

    let didScroll = false;
    restoringAnchorGuard += 1;
    try {
      if (anchor.atBottom) {
        state.streamAutoScroll = true;
        state.streamHasUnread = false;
        const maxTop = Math.max(0, stream.scrollHeight - stream.clientHeight);
        if (Math.abs(maxTop - stream.scrollTop) > 0.5) {
          setInstantScrollTop(stream, stream.scrollHeight);
          didScroll = true;
        }
      } else {
        state.streamAutoScroll = false;
        const found = findStreamAnchorElement(stream, anchor);
        if (found && found.el && typeof found.el.getBoundingClientRect === "function") {
          const streamRect = stream.getBoundingClientRect();
          const elRect = found.el.getBoundingClientRect();
          // Never apply an evicted card's negative offset to a different fallback card.
          const targetOffset = !found.exact && anchor.anchorKey
            ? Math.max(0, anchor.offsetPx)
            : anchor.offsetPx;
          const delta = (elRect.top - streamRect.top) - targetOffset;
          const nextTop = Math.max(0, stream.scrollTop + delta);
          if (Math.abs(delta) > 0.25 && Math.abs(nextTop - stream.scrollTop) > 0.25) {
            setInstantScrollTop(stream, nextTop);
            didScroll = true;
          }
          if (!found.exact && anchor.anchorKey) {
            state.chatReadingAnchors.set(sid, {
              atBottom: false,
              anchorIdx: found.idx,
              anchorKey: getStreamAnchorKey(found.el),
              offsetPx: Math.round(targetOffset * 100) / 100,
              scrollTop: Math.round(nextTop * 100) / 100,
            });
          }
        } else if (typeof anchor.scrollTop === "number" && Number.isFinite(anchor.scrollTop)) {
          const nextTop = Math.max(0, anchor.scrollTop);
          if (Math.abs(nextTop - stream.scrollTop) > 0.25) {
            setInstantScrollTop(stream, nextTop);
            didScroll = true;
          }
        }
      }
      updateScrollBottomButton();
      return true;
    } finally {
      // Hold guard past the browser's async scroll event only if we mutated scrollTop.
      if (didScroll && typeof requestAnimationFrame === "function") {
        requestAnimationFrame(() => {
          restoringAnchorGuard = Math.max(0, restoringAnchorGuard - 1);
        });
      } else {
        restoringAnchorGuard = Math.max(0, restoringAnchorGuard - 1);
      }
    }
  }

  function repinChatReadingAnchor(sessionIdOverride) {
    const sid = sessionIdOverride || state.activeSessionId;
    if (!sid || !isStreamVisible()) return false;
    const anchor = state.chatReadingAnchors instanceof Map ? state.chatReadingAnchors.get(sid) : null;
    if (!anchor || anchor.atBottom) return false;
    return applyReadingAnchorNow(sid);
  }

  function restoreChatReadingAnchor(sessionIdOverride, opts) {
    const sid = sessionIdOverride || state.activeSessionId;
    if (!sid) return false;
    if (!(state.chatReadingAnchors instanceof Map)) {
      state.chatReadingAnchors = new Map();
    }
    const anchor = state.chatReadingAnchors.get(sid);
    if (!anchor) {
      if (opts && opts.defaultToBottom) {
        scrollStreamToBottom(true);
      }
      return false;
    }
    state.streamAutoScroll = Boolean(anchor.atBottom);
    if (anchor.atBottom) state.streamHasUnread = false;

    const waitForRaf = opts ? opts.waitForRaf !== false : true;
    const doubleRaf = Boolean(opts && opts.doubleRaf);
    const settleMs = opts && typeof opts.settleMs === "number" ? opts.settleMs : 120;
    finishAnchorRestore();
    userScrolledSinceRestore = false;

    anchorRestoreInFlight = true;
    restoringAnchorGuard += 1;

    const appliedNow = applyReadingAnchorNow(sid);
    const scheduleSettle = () => {
      if (!anchorRestoreInFlight) return;
      anchorSettleTimer = setTimeout(() => {
        anchorSettleTimer = null;
        if (state.activeSessionId === sid && isStreamVisible()) {
          applyReadingAnchorNow(sid);
        }
        finishAnchorRestore();
      }, settleMs);
    };

    if (waitForRaf && typeof requestAnimationFrame === "function") {
      anchorRafId = requestAnimationFrame(() => {
        anchorRafId = null;
        if (!anchorRestoreInFlight || state.activeSessionId !== sid) {
          finishAnchorRestore();
          return;
        }
        applyReadingAnchorNow(sid);
        if (doubleRaf) {
          anchorRafId = requestAnimationFrame(() => {
            anchorRafId = null;
            if (!anchorRestoreInFlight || state.activeSessionId !== sid) {
              finishAnchorRestore();
              return;
            }
            applyReadingAnchorNow(sid);
            scheduleSettle();
          });
        } else {
          scheduleSettle();
        }
      });
    } else if (settleMs > 0) {
      scheduleSettle();
    } else {
      finishAnchorRestore();
    }
    return appliedNow || Boolean(anchor);
  }

  function setSuppressForcedBottomScroll(flag) {
    suppressForcedBottomScroll = Boolean(flag);
  }

  function isRestoringChatAnchor() {
    return restoringAnchorGuard > 0 || anchorRestoreInFlight;
  }

  function updateScrollBottomButton() {
    const btn = $("btn-scroll-bottom");
    const label = $("scroll-bottom-label");
    if (!btn) return;
    const shouldShow = state.viewMode === "studio" && state.hasConversation && !isStreamNearBottom(96);
    btn.classList.toggle("is-hidden", !shouldShow);
    btn.classList.toggle("is-has-new", Boolean(state.streamHasUnread));
    if (label) {
      label.textContent = state.streamHasUnread ? "有新输出 · 回到底部" : "回到底部";
    }
  }

  function followStreamBottom(stream, sid) {
    finishAnchorRestore();
    userScrolledSinceRestore = false;
    state.streamAutoScroll = true;
    state.streamHasUnread = false;

    const pinBottomNow = () => {
      if (!stream || state.activeSessionId !== sid || !state.streamAutoScroll) return;
      if (isStreamVisible()) {
        setInstantScrollTop(stream, stream.scrollHeight);
      }
      updateScrollBottomButton();
    };

    anchorRestoreInFlight = true;
    restoringAnchorGuard += 1;
    pinBottomNow();
    saveChatReadingAnchor(sid, { force: true, forceAtBottom: true });

    const scheduleSettle = () => {
      if (!anchorRestoreInFlight) return;
      anchorSettleTimer = setTimeout(() => {
        anchorSettleTimer = null;
        if (anchorRestoreInFlight && !userScrolledSinceRestore && state.streamAutoScroll) {
          pinBottomNow();
          saveChatReadingAnchor(sid, { force: true, forceAtBottom: true });
        }
        finishAnchorRestore();
      }, 80);
    };

    if (typeof requestAnimationFrame === "function") {
      anchorRafId = requestAnimationFrame(() => {
        anchorRafId = null;
        if (!anchorRestoreInFlight || userScrolledSinceRestore || !state.streamAutoScroll || state.activeSessionId !== sid) {
          finishAnchorRestore();
          return;
        }
        pinBottomNow();
        anchorRafId = requestAnimationFrame(() => {
          anchorRafId = null;
          if (!anchorRestoreInFlight || userScrolledSinceRestore || !state.streamAutoScroll || state.activeSessionId !== sid) {
            finishAnchorRestore();
            return;
          }
          pinBottomNow();
          scheduleSettle();
        });
      });
    } else {
      finishAnchorRestore();
    }
  }

  function scrollStreamToBottom(force = false, smooth = false) {
    const stream = $("event-stream");
    if (!stream) return;
    if (force && suppressForcedBottomScroll) {
      state.streamAutoScroll = false;
      updateScrollBottomButton();
      return;
    }
    const sid = state.activeSessionId;
    if (force) {
      if (smooth && typeof stream.scrollTo === "function") {
        finishAnchorRestore();
        userScrolledSinceRestore = false;
        state.streamAutoScroll = true;
        state.streamHasUnread = false;
        stream.scrollTo({ top: stream.scrollHeight, behavior: "smooth" });
        saveChatReadingAnchor(sid, { force: true, forceAtBottom: true });
        updateScrollBottomButton();
      } else {
        followStreamBottom(stream, sid);
      }
      return;
    }
    if (state.streamAutoScroll) {
      followStreamBottom(stream, sid);
    } else {
      repinChatReadingAnchor(sid);
      state.streamHasUnread = true;
      updateScrollBottomButton();
    }
  }

  function getSessionDraftVersion(sessionId) {
    if (!sessionId) return 0;
    if (!(state.draftVersionBySession instanceof Map)) state.draftVersionBySession = new Map();
    return Number(state.draftVersionBySession.get(sessionId) || 0);
  }

  function bumpSessionDraftVersion(sessionId) {
    if (!sessionId) return 0;
    if (!(state.draftVersionBySession instanceof Map)) state.draftVersionBySession = new Map();
    const next = getSessionDraftVersion(sessionId) + 1;
    state.draftVersionBySession.set(sessionId, next);
    return next;
  }

  function getGeekDraftVersion(sessionId) {
    if (!sessionId) return 0;
    if (!(state.geekDraftVersionBySession instanceof Map)) state.geekDraftVersionBySession = new Map();
    return Number(state.geekDraftVersionBySession.get(sessionId) || 0);
  }

  function bumpGeekDraftVersion(sessionId) {
    if (!sessionId) return 0;
    if (!(state.geekDraftVersionBySession instanceof Map)) state.geekDraftVersionBySession = new Map();
    const next = getGeekDraftVersion(sessionId) + 1;
    state.geekDraftVersionBySession.set(sessionId, next);
    return next;
  }

  function isSessionDeleted(sessionId) {
    if (!sessionId) return false;
    return state.deletedSessionIds instanceof Set && state.deletedSessionIds.has(sessionId);
  }

  function nextSubmissionSeq(sessionId) {
    if (!sessionId) return 0;
    if (!(state.latestSubmitSeqBySession instanceof Map)) {
      state.latestSubmitSeqBySession = new Map();
    }
    const next = Number(state.latestSubmitSeqBySession.get(sessionId) || 0) + 1;
    state.latestSubmitSeqBySession.set(sessionId, next);
    return next;
  }

  function getSessionMeta(sessionId) {
    if (!sessionId) {
      return {
        running: false,
        pendingApprovals: 0,
        permissionMode: "safe_auto",
        cacheHitRatePct: null,
      };
    }
    let entry = state.sessionMeta.get(sessionId);
    if (!entry) {
      entry = {
        running: false,
        pendingApprovals: 0,
        permissionMode: "safe_auto",
        cacheHitRatePct: null,
      };
      state.sessionMeta.set(sessionId, entry);
    }
    return entry;
  }

  function resetWindowClosedFlag() {
    windowClosedSent = false;
  }

  function sendWindowHeartbeat() {
    fetch("/desktop/heartbeat", {
      method: "POST",
      credentials: "same-origin",
      headers: {
        "Content-Type": "application/json",
        "X-Soma-Client": "desktop-ui",
      },
      body: JSON.stringify({ window_id: WINDOW_ID }),
      keepalive: true,
    })
      .then((res) => {
        if (res && res.ok) {
          heartbeatFailCount = 0;
          state.desktopDisconnected = false;
        }
      })
      .catch(() => {
        heartbeatFailCount += 1;
        if (heartbeatFailCount >= 2 && !state.desktopDisconnected) {
          state.desktopDisconnected = true;
          showToast("本地 Soma 桌面服务已断开，请关闭窗口后重新启动应用", true);
        }
      });
  }

  function notifyWindowClosed(ev) {
    if (ev && ev.persisted) return;
    if (windowClosedSent) return;
    windowClosedSent = true;
    const payload = JSON.stringify({ window_id: WINDOW_ID });
    if (navigator.sendBeacon) {
      const blob = new Blob([payload], { type: "application/json" });
      if (navigator.sendBeacon("/desktop/window-closed", blob)) return;
    }
    fetch("/desktop/window-closed", {
      method: "POST",
      credentials: "same-origin",
      headers: {
        "Content-Type": "application/json",
        "X-Soma-Client": "desktop-ui",
      },
      body: payload,
      keepalive: true,
    }).catch(() => {});
  }

  function el(tag, attrs, children) {
    const node = document.createElement(tag);
    if (attrs) {
      for (const [k, v] of Object.entries(attrs)) {
        if (v === null || v === undefined) continue;
        if (k === "className") node.className = v;
        else if (k === "text") node.textContent = String(v);
        else if (k.startsWith("data-") || k.startsWith("aria-") || k === "role") {
          node.setAttribute(k, String(v));
        } else {
          node[k] = v;
        }
      }
    }
    if (children) {
      for (const child of children) {
        if (child === null || child === undefined) continue;
        node.appendChild(typeof child === "string" ? document.createTextNode(child) : child);
      }
    }
    return node;
  }

  function $(id) {
    return document.getElementById(id);
  }

  function nowTime() {
    const d = new Date();
    return d.toTimeString().slice(0, 8);
  }

  function shortHash(h) {
    if (!h) return "none";
    return h.length > 14 ? `${h.slice(0, 12)}…` : h;
  }

  function showToast(msg, isError) {
    const bar = $("toast-bar");
    if (bar) {
      bar.textContent = msg;
      bar.style.color = isError ? "var(--err)" : "var(--ink)";
    }
    const studioToast = $("studio-toast");
    if (studioToast) {
      studioToast.textContent = msg;
      studioToast.classList.remove("is-hidden");
      studioToast.classList.add("is-shown");
      studioToast.style.background = isError ? "var(--err)" : "var(--ink)";
      studioToast.style.color = isError ? "#ffffff" : "var(--bg-canvas)";
    }
    clearTimeout(state.toastTimer);
    state.toastTimer = setTimeout(() => {
      if (bar && bar.textContent === msg) bar.textContent = "";
      if (studioToast && studioToast.textContent === msg) {
        studioToast.classList.remove("is-shown");
      }
    }, 3200);
  }

  function recordRuntimeError(source, err, opts) {
    let message = "未知错误";
    let stack = null;
    if (err instanceof Error) {
      message = err.message || err.name || "Error";
      if (typeof err.stack === "string" && err.stack) {
        stack = err.stack.split("\n").slice(0, 3).join("\n");
      }
    } else if (typeof err === "string" && err.trim()) {
      message = err.trim();
    } else if (err && typeof err === "object") {
      if (typeof err.message === "string" && err.message.trim()) {
        message = err.message.trim();
      } else {
        try {
          message = JSON.stringify(err);
        } catch {
          message = String(err);
        }
      }
    } else if (err !== null && err !== undefined) {
      message = String(err);
    }

    const entry = {
      time: new Date().toISOString(),
      source: String(source || "runtime"),
      message,
      sessionId: state.activeSessionId || null,
      stack,
    };
    state.runtimeErrors.push(entry);
    while (state.runtimeErrors.length > MAX_RUNTIME_ERRORS) {
      state.runtimeErrors.shift();
    }
    if (typeof console !== "undefined" && typeof console.error === "function") {
      console.error("[SomaUI]", entry.source, entry.message);
    }
    if (opts && opts.toast) {
      const now = Date.now();
      if (now - (state.lastErrorToastAt || 0) >= ERROR_TOAST_MIN_INTERVAL_MS) {
        state.lastErrorToastAt = now;
        const text = opts.toastPrefix ? `${opts.toastPrefix}: ${message}` : message;
        showToast(text, true);
      }
    }
    return entry;
  }

  function getRuntimeErrors() {
    return state.runtimeErrors.slice();
  }

  function syncWelcomeVisibility(animate) {
    const hero = $("welcome-hero");
    const stream = $("event-stream");
    const prevEmpty = document.documentElement.getAttribute("data-empty");
    const nextEmpty = String(!state.hasConversation);
    const apply = () => {
      document.documentElement.setAttribute("data-empty", nextEmpty);
      if (!hero || !stream) return;
      const showHero = state.viewMode === "studio" && !state.hasConversation;
      hero.classList.toggle("is-hidden", !showHero);
      stream.classList.toggle("is-hidden", showHero);
    };
    const prefersReduced =
      window.matchMedia && window.matchMedia("(prefers-reduced-motion: reduce)").matches;
    if (
      animate &&
      prevEmpty !== null &&
      prevEmpty !== nextEmpty &&
      state.viewMode === "studio" &&
      document.startViewTransition &&
      !prefersReduced
    ) {
      document.startViewTransition(apply);
    } else {
      apply();
    }
  }

  function updateDomCap() {
    const cap = $("status-dom-cap");
    if (!cap) return;
    const stream = $("event-stream");
    const count = stream ? stream.children.length : 0;
    cap.textContent = `DOM: ${count}/${MAX_DOM_CARDS} · O(1)`;
  }

  function scheduleUiPrefsSync(patch) {
    if (!patch || typeof patch !== "object") return;
    if (!pendingUiPrefsPatch) pendingUiPrefsPatch = {};
    if (Object.prototype.hasOwnProperty.call(patch, "color_scheme")) {
      const cs = patch.color_scheme;
      if (cs === "light" || cs === "dark" || cs === null) {
        pendingUiPrefsPatch.color_scheme = cs;
      }
    }
    if (Array.isArray(patch.terminal_history)) {
      pendingUiPrefsPatch.terminal_history = patch.terminal_history
        .filter((x) => typeof x === "string" && x.trim())
        .slice(-40);
    }
    if (
      patch.extension_settings &&
      typeof patch.extension_settings === "object" &&
      !Array.isArray(patch.extension_settings)
    ) {
      if (!pendingUiPrefsPatch.extension_settings) pendingUiPrefsPatch.extension_settings = {};
      for (const [extId, extSettings] of Object.entries(patch.extension_settings)) {
        if (!extId || !extSettings || typeof extSettings !== "object" || Array.isArray(extSettings)) {
          continue;
        }
        pendingUiPrefsPatch.extension_settings[extId] = {
          ...(pendingUiPrefsPatch.extension_settings[extId] || {}),
          ...extSettings,
        };
      }
    }
    if (Object.keys(pendingUiPrefsPatch).length === 0) return;
    if (uiPrefsSyncTimer !== null) clearTimeout(uiPrefsSyncTimer);
    uiPrefsSyncTimer = setTimeout(() => {
      uiPrefsSyncTimer = null;
      const merged = pendingUiPrefsPatch;
      pendingUiPrefsPatch = null;
      if (merged && API && typeof API.saveUiPrefs === "function") {
        Promise.resolve(API.saveUiPrefs(merged)).catch(() => {});
      }
    }, 250);
  }

  function hydrateUiPrefs(prefs) {
    if (!prefs || typeof prefs !== "object") return;
    if (UI.renderDefaultPermission) UI.renderDefaultPermission(prefs.default_permission_mode || "safe_auto");
    const osDark = window.matchMedia ? window.matchMedia("(prefers-color-scheme: dark)").matches : true;
    if (prefs.color_scheme === "light" || prefs.color_scheme === "dark") {
      try { localStorage.setItem("color-scheme", prefs.color_scheme); } catch {}
      const meta = document.querySelector('meta[name="color-scheme"]');
      if (meta) meta.content = prefs.color_scheme;
      syncThemeControls(prefs.color_scheme, osDark);
    }
    if (Array.isArray(prefs.terminal_history) && typeof UI.hydrateTerminalHistory === "function") {
      UI.hydrateTerminalHistory(prefs.terminal_history);
    }
    if (
      prefs.extension_settings &&
      typeof prefs.extension_settings === "object" &&
      !Array.isArray(prefs.extension_settings) &&
      typeof UI.hydrateExtensionSettings === "function"
    ) {
      UI.hydrateExtensionSettings(prefs.extension_settings);
    }
  }

  function setThemeOverride(choice) {
    const meta = document.querySelector('meta[name="color-scheme"]');
    if (!meta) return;
    const osDark = window.matchMedia && window.matchMedia("(prefers-color-scheme: dark)").matches;
    if (choice === "system") {
      try { localStorage.removeItem("color-scheme"); } catch {}
      meta.content = "light dark";
    } else if (choice === "light" || choice === "dark") {
      try { localStorage.setItem("color-scheme", choice); } catch {}
      meta.content = choice;
    }
    syncThemeControls(choice, osDark);
    if (choice === "system" || choice === "light" || choice === "dark") {
      scheduleUiPrefsSync({ color_scheme: choice === "system" ? null : choice });
    }
  }

  function currentThemeChoice() {
    let saved = null;
    try { saved = localStorage.getItem("color-scheme"); } catch {}
    return saved === "light" || saved === "dark" ? saved : "system";
  }

  function effectiveIsDark() {
    const choice = currentThemeChoice();
    if (choice === "dark") return true;
    if (choice === "light") return false;
    return window.matchMedia ? window.matchMedia("(prefers-color-scheme: dark)").matches : true;
  }

  function toggleThemeComfort() {
    const osDark = window.matchMedia ? window.matchMedia("(prefers-color-scheme: dark)").matches : true;
    const target = effectiveIsDark() ? "light" : "dark";
    const meta = document.querySelector('meta[name="color-scheme"]');
    const effectiveChoice = (target === "dark") === osDark ? "system" : target;
    if (effectiveChoice === "system") {
      try { localStorage.removeItem("color-scheme"); } catch {}
      if (meta) meta.content = "light dark";
    } else {
      try { localStorage.setItem("color-scheme", effectiveChoice); } catch {}
      if (meta) meta.content = effectiveChoice;
    }
    syncThemeControls(effectiveChoice, osDark);
    scheduleUiPrefsSync({ color_scheme: effectiveChoice === "system" ? null : effectiveChoice });
  }

  let lastNativeThemeSent = null;

  function syncNativeWindowTheme() {
    const nativeWin = window.__SOMA_NATIVE_WINDOW__;
    if (
      !nativeWin ||
      !nativeWin.customTitlebar ||
      !window.ipc ||
      typeof window.ipc.postMessage !== "function"
    ) {
      return;
    }
    const theme = state.viewMode === "geek_tui" ? "dark" : effectiveIsDark() ? "dark" : "light";
    if (theme === lastNativeThemeSent) return;
    lastNativeThemeSent = theme;
    try {
      window.ipc.postMessage(JSON.stringify({ type: "window_theme", theme }));
    } catch {}
  }

  function syncThemeControls(choice, osDark) {
    const active = choice || currentThemeChoice();
    document.querySelectorAll("[data-theme-choice]").forEach((btn) => {
      btn.classList.toggle("is-active", btn.dataset.themeChoice === active);
    });
    const dark = active === "dark" || (active === "system" && osDark);
    document.documentElement.setAttribute("data-effective-theme", dark ? "dark" : "light");
    const glyph = $("theme-glyph");
    if (glyph) glyph.textContent = dark ? "☾" : "☀";
    const label = $("theme-label");
    if (label) label.textContent = dark ? "深色" : "浅色";
    syncNativeWindowTheme();
  }

  function closeSettingsPopover() {
    const pop = $("settings-popover");
    if (pop && typeof pop.hidePopover === "function" && pop.matches(":popover-open")) {
      pop.hidePopover();
    }
  }

  function setSidebarCollapsed(collapsed) {
    const rail = $("left-rail");
    const toggleBtn = $("btn-toggle-sidebar");
    const expandBtn = $("btn-expand-sidebar");
    if (!rail) return;
    rail.classList.toggle("is-collapsed", collapsed);
    rail.inert = collapsed;
    if (toggleBtn) toggleBtn.setAttribute("aria-expanded", String(!collapsed));
    if (expandBtn) {
      expandBtn.classList.toggle("is-hidden", !collapsed);
      expandBtn.setAttribute("aria-expanded", String(!collapsed));
    }
  }

  function toggleSidebar() {
    const rail = $("left-rail");
    if (!rail) return;
    setSidebarCollapsed(!rail.classList.contains("is-collapsed"));
  }

  function workspaceBasename(fullPath) {
    if (!fullPath) return "工作区";
    const parts = String(fullPath).replace(/[\\/]+$/, "").split(/[\\/]/);
    const last = parts[parts.length - 1];
    return last || "工作区";
  }

  function applyExtensionThemeTokens() {
    const rootStyle = document.documentElement.style;
    const tokens =
      state.viewMode === "studio" && state.activeThemeTokens && typeof state.activeThemeTokens === "object"
        ? state.activeThemeTokens
        : {};
    for (const key of ALLOWED_THEME_TOKENS) {
      if (Object.prototype.hasOwnProperty.call(tokens, key) && typeof tokens[key] === "string" && tokens[key].trim()) {
        rootStyle.setProperty(key, tokens[key].trim());
      } else {
        rootStyle.removeProperty(key);
      }
    }
  }

  function applyViewMode(mode, silent) {
    const normalized = mode === "geek_tui" ? "geek_tui" : "studio";
    const doUpdate = () => {
      state.viewMode = normalized;
      document.documentElement.setAttribute("data-mode", normalized);
      const btnStudio = $("btn-mode-studio");
      if (btnStudio) btnStudio.classList.toggle("is-active", normalized === "studio");
      const btnGeek = $("btn-mode-geek");
      if (btnGeek) btnGeek.classList.toggle("is-active", normalized === "geek_tui");
      const ribbonMode = $("ribbon-view-mode");
      if (ribbonMode) ribbonMode.textContent = normalized;
      const statusBadge = $("status-mode-badge");
      if (statusBadge) statusBadge.textContent = `[${normalized.toUpperCase()}]`;
      applyExtensionThemeTokens();
      syncNativeWindowTheme();
      if (normalized === "geek_tui") {
        closeSettingsPopover();
        if (typeof UI.setInspectorOpen === "function") UI.setInspectorOpen(false);
        if (typeof UI.setCompanionOpen === "function") UI.setCompanionOpen(false);
      }
      if (typeof UI.syncTerminalPolling === "function") UI.syncTerminalPolling();
      syncWelcomeVisibility();
    };
    const routeFocus = () => {
      if (silent) return;
      const target = normalized === "geek_tui" ? $("geek-input") : $("studio-input");
      if (target) target.focus();
    };
    if (!silent && document.startViewTransition) {
      const tx = document.startViewTransition(doUpdate);
      tx.finished.finally(routeFocus);
    } else {
      doUpdate();
      routeFocus();
    }
  }

  function provenanceBadgeInfo(prov) {
    const raw = String(prov || "EstimatedUnavailable");
    const norm = raw.toLowerCase();
    if (norm.includes("real")) {
      return { text: "RealProviderReceipt", label: "真实计费", cls: "badge-emerald" };
    }
    if (norm.includes("simulated") || norm.includes("mock")) {
      return { text: "SimulatedMockServer", label: "离线模拟", cls: "badge-amber" };
    }
    return { text: "EstimatedUnavailable", label: "估算", cls: "badge-subtle" };
  }

  function fmtPct(val) {
    if (typeof val !== "number" || Number.isNaN(val)) return "暂无";
    return `${val.toFixed(1)}%`;
  }

  function applySandboxPillState(pill, labelNode, degradedNode, sandboxProbe, failClosed) {
    if (!pill || !labelNode) return;
    pill.classList.remove("is-enforced", "is-degraded", "is-fail-closed", "is-off");

    if (!sandboxProbe) {
      pill.classList.add("is-off");
      labelNode.textContent = "沙箱检测中";
      if (degradedNode) degradedNode.classList.add("is-hidden");
      pill.title = "OS 沙箱能力检测中（点击打开治理面板）";
      pill.setAttribute("aria-label", "OS 沙箱状态：检测中");
      return;
    }

    const backend = String(sandboxProbe.backend || "none");
    const active = String(sandboxProbe.active || "off");
    const reason = sandboxProbe.degraded_reason ? String(sandboxProbe.degraded_reason) : "";
    const isStrict = active === "workspace_strict" || active === "container_strict";
    const kernelBackends = {
      axon_lpac_job: "LPAC+Job",
      bubblewrap: "bwrap",
      macos_seatbelt: "Seatbelt",
      container_oci: "OCI",
    };

    if (active === "off" || backend === "none") {
      pill.classList.add("is-off");
      labelNode.textContent = "沙箱关闭";
      if (degradedNode) degradedNode.classList.add("is-hidden");
      pill.title = "OS 沙箱当前已关闭（点击查看治理面板）";
      pill.setAttribute("aria-label", "OS 沙箱状态：已关闭");
    } else if (!reason && kernelBackends[backend]) {
      pill.classList.add("is-enforced");
      labelNode.textContent = kernelBackends[backend];
      if (degradedNode) degradedNode.classList.add("is-hidden");
      const desc = `OS 内核沙箱已启用：${kernelBackends[backend]} · ${active}`;
      pill.title = desc;
      pill.setAttribute("aria-label", desc);
    } else if (failClosed && isStrict) {
      pill.classList.add("is-fail-closed");
      labelNode.textContent = "沙箱阻断";
      if (degradedNode) {
        degradedNode.textContent = "阻断";
        degradedNode.classList.remove("is-hidden");
      }
      const desc = `OS 沙箱已阻断：${backend} (${active})：${reason || "未检测到内核隔离后端"}`;
      pill.title = desc;
      pill.setAttribute("aria-label", desc);
    } else {
      pill.classList.add("is-degraded");
      labelNode.textContent = "沙箱降级";
      if (degradedNode) {
        degradedNode.textContent = "降级";
        degradedNode.classList.remove("is-hidden");
      }
      const desc = `OS 沙箱降级：${backend} (${active})：${reason}`;
      pill.title = desc;
      pill.setAttribute("aria-label", desc);
    }
  }

  function formatSandboxBadge(sandboxProbe, failClosed = true) {
    if (!sandboxProbe) {
      return {
        text: "沙箱: 检测中",
        cls: "badge-subtle",
        title: "OS 沙箱能力检测中",
      };
    }
    const backend = String(sandboxProbe.backend || "none");
    const active = String(sandboxProbe.active || "off");
    const reason = sandboxProbe.degraded_reason ? String(sandboxProbe.degraded_reason) : "";
    const isStrict = active === "workspace_strict" || active === "container_strict";
    const kernelBackends = {
      axon_lpac_job: "LPAC+Job",
      bubblewrap: "bwrap",
      macos_seatbelt: "Seatbelt",
      container_oci: "OCI",
    };

    if (active === "off" || backend === "none") {
      return {
        text: "沙箱: off",
        cls: "badge-subtle",
        title: "OS 沙箱当前已关闭",
      };
    }
    if (!reason && kernelBackends[backend]) {
      return {
        text: `内核沙箱: ${kernelBackends[backend]}`,
        cls: "badge-emerald",
        title: `OS 内核沙箱已启用：${kernelBackends[backend]} · ${active}`,
      };
    }
    if (failClosed && isStrict) {
      return {
        text: "严格阻断",
        cls: "badge-rose",
        title: `OS 沙箱严格阻断：${backend} (${active})：${reason || "未检测到内核隔离后端"}`,
      };
    }
    return {
      text: `已降级 (${active})`,
      cls: "badge-amber",
      title: `OS 沙箱降级：${backend} (${active})：${reason || "用户态隔离"}`,
    };
  }

  function renderSandboxPill(sandboxProbe, failClosed = true) {
    state.sandboxProbe = sandboxProbe || null;
    state.sandboxFailClosed = Boolean(failClosed);
    applySandboxPillState(
      $("sandbox-boundary-pill"),
      $("sandbox-pill-label"),
      $("sandbox-pill-degraded"),
      state.sandboxProbe,
      failClosed
    );
    applySandboxPillState(
      $("geek-sandbox-pill"),
      $("geek-sandbox-pill-label"),
      $("geek-sandbox-pill-degraded"),
      state.sandboxProbe,
      failClosed
    );
  }

  Object.assign(UI, {
    API,
    CLIENT_ID,
    MAX_DOM_CARDS,
    MAX_RUNTIME_ERRORS,
    ALLOWED_THEME_TOKENS,
    ALLOWED_IMAGE_TYPES,
    PANEL_LABELS,
    state,
    getSessionDraftVersion,
    bumpSessionDraftVersion,
    getGeekDraftVersion,
    bumpGeekDraftVersion,
    isSessionDeleted,
    nextSubmissionSeq,
    getSessionMeta,
    sendWindowHeartbeat,
    notifyWindowClosed,
    resetWindowClosedFlag,
    el,
    $,
    nowTime,
    shortHash,
    showToast,
    recordRuntimeError,
    getRuntimeErrors,
    syncWelcomeVisibility,
    updateDomCap,
    isStreamVisible,
    isStreamNearBottom,
    markUserScrolledChat,
    saveChatReadingAnchor,
    restoreChatReadingAnchor,
    repinChatReadingAnchor,
    isRestoringChatAnchor,
    setSuppressForcedBottomScroll,
    updateScrollBottomButton,
    scrollStreamToBottom,
    setThemeOverride,
    currentThemeChoice,
    effectiveIsDark,
    toggleThemeComfort,
    syncThemeControls,
    syncNativeWindowTheme,
    scheduleUiPrefsSync,
    hydrateUiPrefs,
    closeSettingsPopover,
    setSidebarCollapsed,
    toggleSidebar,
    workspaceBasename,
    applyExtensionThemeTokens,
    applyViewMode,
    provenanceBadgeInfo,
    fmtPct,
    formatSandboxBadge,
    renderSandboxPill,
  });
})();
