(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { API, MAX_DOM_CARDS, ALLOWED_IMAGE_TYPES, state, el, $, nowTime, shortHash, showToast } = UI;

  function appendInlineRich(target, text) {
    const pattern = /(`[^`]+`|\*\*[^*]+\*\*|\*[^*\s][^*]*\*|https?:\/\/[^\s<>()]+[^\s<>().,;:!?'"])/g;
    let lastIdx = 0;
    let m;
    while ((m = pattern.exec(text)) !== null) {
      if (m.index > lastIdx) {
        target.appendChild(document.createTextNode(text.slice(lastIdx, m.index)));
      }
      const token = m[0];
      if (token.startsWith("`")) {
        target.appendChild(el("code", { className: "rich-inline-code", text: token.slice(1, -1) }));
      } else if (token.startsWith("**")) {
        target.appendChild(el("strong", { text: token.slice(2, -2) }));
      } else if (token.startsWith("*")) {
        target.appendChild(el("em", { text: token.slice(1, -1) }));
      } else if (token.startsWith("http://") || token.startsWith("https://")) {
        const a = el("a", {
          className: "rich-link",
          text: token,
          href: token,
          target: "_blank",
          rel: "noopener noreferrer",
        });
        target.appendChild(a);
      } else {
        target.appendChild(document.createTextNode(token));
      }
      lastIdx = pattern.lastIndex;
    }
    if (lastIdx < text.length) {
      target.appendChild(document.createTextNode(text.slice(lastIdx)));
    }
  }

  function flashCopyButton(btn, originalLabel) {
    if (!btn) return;
    btn.textContent = "✓ 已复制";
    btn.classList.add("is-copied");
    clearTimeout(btn._copyResetTimer);
    btn._copyResetTimer = setTimeout(() => {
      btn.textContent = originalLabel;
      btn.classList.remove("is-copied");
    }, 1600);
  }

  async function copyCardText(text, btn, originalLabel, toastMsg) {
    const ok =
      typeof UI.copyTextWithFallback === "function"
        ? await UI.copyTextWithFallback(text)
        : await navigator.clipboard.writeText(text).then(() => true).catch(() => false);
    if (ok) {
      flashCopyButton(btn, originalLabel);
      if (toastMsg) showToast(toastMsg);
    } else {
      showToast("复制失败", true);
    }
  }

  function buildCodeBlock(lang, codeText) {
    const copyBtn = el("button", { type: "button", className: "btn btn-ghost btn-xs code-copy-btn", text: "Copy" });
    copyBtn.addEventListener("click", () => {
      copyCardText(codeText, copyBtn, "Copy", "已复制代码块");
    });
    const isDiff =
      lang.toLowerCase() === "diff" ||
      codeText.split("\n").some((l) => l.startsWith("@@ ") || l.startsWith("+++ ") || l.startsWith("--- "));
    const pre = el("pre", { className: "code-block-pre" });
    if (isDiff) {
      for (const line of codeText.split("\n")) {
        const cls = line.startsWith("+")
          ? "diff-line diff-add"
          : line.startsWith("-")
            ? "diff-line diff-del"
            : line.startsWith("@@")
              ? "diff-line diff-hunk"
              : "diff-line";
        pre.appendChild(el("span", { className: cls, text: line }));
      }
    } else {
      pre.textContent = codeText;
    }
    return el("div", { className: "code-block-wrap" }, [
      el("div", { className: "code-block-head" }, [
        el("span", { text: lang || (isDiff ? "diff" : "code") }),
        copyBtn,
      ]),
      pre,
    ]);
  }

  function renderPlainBlocks(container, text) {
    const lines = text.split("\n");
    let listEl = null;
    let listTag = null;
    const flushList = () => {
      if (listEl) {
        container.appendChild(listEl);
        listEl = null;
        listTag = null;
      }
    };

    for (const rawLine of lines) {
      const line = rawLine.trimEnd();
      if (!line.trim()) {
        flushList();
        continue;
      }
      if (/^\s*(?:---|\*\*\*|___)\s*$/.test(line)) {
        flushList();
        container.appendChild(el("hr", { className: "rich-hr" }));
        continue;
      }
      const ulMatch = /^\s*[-*]\s+(.*)$/.exec(line);
      if (ulMatch) {
        if (listTag !== "ul") {
          flushList();
          listEl = el("ul", { className: "rich-list" });
          listTag = "ul";
        }
        const li = el("li");
        appendInlineRich(li, ulMatch[1]);
        listEl.appendChild(li);
        continue;
      }
      const olMatch = /^\s*\d+\.\s+(.*)$/.exec(line);
      if (olMatch) {
        if (listTag !== "ol") {
          flushList();
          listEl = el("ol", { className: "rich-list rich-ol" });
          listTag = "ol";
        }
        const li = el("li");
        appendInlineRich(li, olMatch[1]);
        listEl.appendChild(li);
        continue;
      }
      flushList();
      if (line.startsWith("#")) {
        const cleaned = line.replace(/^#+\s*/, "");
        container.appendChild(el("div", { className: "rich-heading", text: cleaned }));
      } else if (line.startsWith(">")) {
        const q = el("blockquote", { className: "rich-quote" });
        appendInlineRich(q, line.replace(/^>\s?/, ""));
        container.appendChild(q);
      } else {
        const p = el("p", { className: "rich-p" });
        appendInlineRich(p, line);
        container.appendChild(p);
      }
    }
    flushList();
  }

  function renderRichText(container, text) {
    container.replaceChildren();
    const raw = String(text || "");
    const fence = /```([a-zA-Z0-9_-]*)\n([\s\S]*?)```/g;
    let last = 0;
    let m;
    while ((m = fence.exec(raw)) !== null) {
      if (m.index > last) renderPlainBlocks(container, raw.slice(last, m.index));
      container.appendChild(buildCodeBlock(m[1] || "", m[2].replace(/\n$/, "")));
      last = fence.lastIndex;
    }
    if (last < raw.length) renderPlainBlocks(container, raw.slice(last));
  }

  function buildFeedActions(card, item) {
    const isAssistant = item.kind === "turn" || item.kind === "plan";
    const isUser = item.kind === "user";
    if (!isAssistant && !isUser) return null;

    const getRaw = () =>
      card.dataset.rawText !== undefined ? card.dataset.rawText : String(item.body || "");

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

  function buildFeedCard(item) {
    const metaItems = item.metaItems || [];
    const bodyNode = el("div", { className: "feed-body" });
    if (item.rich !== false && state.viewMode !== "geek_tui") {
      renderRichText(bodyNode, item.body);
    } else {
      bodyNode.textContent = String(item.body || "");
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
    card.dataset.rawText = String(item.body || "");
    const actionsNode = buildFeedActions(card, item);
    if (actionsNode) card.appendChild(actionsNode);
    return card;
  }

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
    while (stream.children.length > MAX_DOM_CARDS) {
      stream.removeChild(stream.firstElementChild);
      if (state.feedItems.length > MAX_DOM_CARDS) state.feedItems.shift();
    }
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
      const metaItems = [
        `seq=${rec.seq}`,
        `turn=#${ev.turn_index}`,
        `sha256=${shortHash(rec.record_sha256)}`,
      ];
      if (segs.length > 0 && segs.every((s) => isUserKind(s.kind))) {
        return {
          kind: "user",
          title: "你",
          body: segs.map((s) => s.content).join("\n"),
          metaItems,
          time: nowTime(),
          rich: false,
          isTechLog: false,
        };
      }
      if (segs.length > 0 && segs.every((s) => isAssistantKind(s.kind))) {
        return {
          kind: "turn",
          title: state.viewMode === "geek_tui" ? `SEQ ${rec.seq} · TURN #${ev.turn_index}` : "Axon Soma",
          body: segs.map((s) => s.content).join("\n"),
          metaItems,
          time: nowTime(),
          rich: true,
          isTechLog: false,
        };
      }
      const segText = segs
        .map((s) =>
          isUserKind(s.kind) || isAssistantKind(s.kind)
            ? String(s.content || "")
            : `[${s.kind}] ${s.content}`
        )
        .join("\n");
      return {
        kind: "turn",
        title:
          state.viewMode === "geek_tui"
            ? `SEQ ${rec.seq} · TURN #${ev.turn_index}`
            : `Axon Soma · Turn #${ev.turn_index}`,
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
    if (typeof UI.resetTimelineState === "function") UI.resetTimelineState();
    state.hasConversation = false;
    $("event-stream").replaceChildren();
    if (!detail) {
      UI.updateDomCap();
      UI.syncWelcomeVisibility(animate);
      return;
    }
    appendFeed(
      "system",
      "SESSION READY",
      `Connected to session '${detail.summary.session_id}' (${detail.summary.model_id} · ${detail.summary.provider_id}).`,
      [`mode=${detail.summary.mode}`, `seq=${detail.summary.last_seq}`, `turns=${detail.summary.turn_count}`],
      false,
      true
    );
    const records = page && Array.isArray(page.records) ? page.records : [];
    state.hasMore = Boolean(page && page.has_more);
    state.oldestSeq = page ? page.oldest_seq : null;
    state.totalRecords = page ? page.total_records : records.length;
    updatePagingBar();
    for (const rec of records) {
      const item = recordToFeedItem(rec);
      if (item) {
        appendFeed(item.kind, item.title, item.body, item.metaItems, item.rich, Boolean(item.isTechLog));
      }
    }
    UI.syncWelcomeVisibility(animate);
  }

  async function loadOlderRecords() {
    if (!state.activeSessionId || !state.hasMore || state.oldestSeq === null) return;
    try {
      const page = await API.listSessionRecords(state.activeSessionId, {
        beforeSeq: state.oldestSeq,
        limit: 50,
      });
      state.hasMore = Boolean(page.has_more);
      state.oldestSeq = page.oldest_seq;
      state.totalRecords = page.total_records;
      updatePagingBar();
      const stream = $("event-stream");
      const anchor = stream.firstElementChild;
      for (const rec of page.records || []) {
        const item = recordToFeedItem(rec);
        if (!item) continue;
        const card = buildFeedCard(item);
        stream.insertBefore(card, anchor);
      }
      while (stream.children.length > MAX_DOM_CARDS) {
        stream.removeChild(stream.lastElementChild);
      }
      UI.updateDomCap();
    } catch (err) {
      showToast(`加载历史失败: ${err.message}`, true);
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
    if (attached > 0) studioLabelObserversInstalled = true;
  }

  function renderSessions() {
    const list = $("session-list");
    if (!list) return;
    list.replaceChildren();
    const filter = (state.sessionFilter || "").trim().toLowerCase();
    const filtered = filter
      ? state.sessions.filter((s) => String(s.session_id || "").toLowerCase().includes(filter))
      : state.sessions;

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

    if (!filtered.length) {
      list.appendChild(el("div", { className: "empty-hint", text: filter ? "无匹配对话" : "暂无会话" }));
      return;
    }
    for (const s of filtered) {
      const active = s.session_id === state.activeSessionId;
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
      const cacheLabel =
        typeof meta.cacheHitRatePct === "number" && !Number.isNaN(meta.cacheHitRatePct)
          ? `缓存 ${meta.cacheHitRatePct.toFixed(0)}%`
          : "缓存 —";
      const statusBadge =
        pendingApprovals > 0
          ? el("span", {
              className: "badge badge-amber session-approval-badge",
              text: `${pendingApprovals} 待审`,
            })
          : isRunning
            ? el("span", {
                className: "badge badge-cyan session-running-badge",
                text: "运行中",
              })
            : null;
      const secondaryMetaText =
        permMode !== "safe_auto"
          ? permZh
          : turnCount > 0
            ? `${turnCount} 轮`
            : "新对话";

      const btn = el(
        "button",
        {
          type: "button",
          className: `session-item${active ? " is-active" : ""}`,
          title: `${s.session_id} · 权限：${permZh} (${permMode}) · ${turnCount} 轮 · ${cacheLabel} · ${dotLabel}`,
        },
        [
          el("div", { className: "session-item-top" }, [
            el("span", {
              className: `session-live-dot ${dotCls}`,
              title: dotLabel,
              "aria-hidden": statusBadge ? "true" : null,
              "aria-label": statusBadge ? null : dotLabel,
            }),
            el("span", { className: "session-item-id", text: s.session_id }),
            statusBadge,
          ]),
          el("div", { className: "session-item-meta" }, [
            el("span", { className: "session-meta-single", text: secondaryMetaText }),
          ]),
        ]
      );
      btn.addEventListener("click", () => UI.selectSession(s.session_id));
      list.appendChild(btn);
    }
  }

  function renderHeaderAndRibbon(detail) {
    if (!detail) return;
    installStudioLabelObservers();
    const s = detail.summary;
    const meta = UI.getSessionMeta(s.session_id);
    if (s.permission_mode) meta.permissionMode = s.permission_mode;
    const permText = String(s.permission_mode || meta.permissionMode || "safe_auto");
    const permZh = formatPermissionLabel(permText);
    const topPerm = $("topbar-permission-pill-label");
    if (topPerm) topPerm.textContent = permZh;
    const topPermBtn = $("topbar-permission-pill");
    if (topPermBtn) {
      topPermBtn.title = `当前权限：${permZh}（${permText}）· 点击切换或按 Shift+Tab`;
    }
    const geekPerm = $("geek-permission-pill-label");
    if (geekPerm) geekPerm.textContent = permText;
    document.querySelectorAll("[data-perm-mode]").forEach((btn) => {
      const isActive = btn.dataset.permMode === permText;
      btn.classList.toggle("is-active", isActive);
      btn.setAttribute("aria-pressed", String(isActive));
    });

    $("pill-session-id").textContent = s.session_id;
    const stageSessionTitle = $("stage-session-title");
    if (stageSessionTitle) stageSessionTitle.textContent = s.session_id;
    $("pill-model-id").textContent = s.model_id;
    $("pill-session-mode").textContent = s.mode;
    const geekPrefix = $("geek-prompt-prefix");
    if (geekPrefix) geekPrefix.textContent = `axon-soma [${s.session_id}] >`;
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

  function setTurnRunning(running) {
    state.turnRunning = Boolean(running);
    const abortBtn = $("btn-studio-abort");
    const sendBtn = $("btn-studio-send");
    if (abortBtn) abortBtn.classList.toggle("is-hidden", !state.turnRunning);
    if (sendBtn) sendBtn.classList.toggle("is-hidden", state.turnRunning);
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

  function friendlyApprovalTitle(approval) {
    const tool = approval.call.tool_name;
    const args = approval.call.arguments || {};
    if (tool === "write_file" && args.path) return `需要你确认：准备修改 ${args.path}`;
    if (tool === "run_command") return "需要你确认：准备运行命令";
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
        const res = await API.resolveApproval(state.activeSessionId, approval.approval_id, {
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
        ]),
      ]),
    ]);
    state.approvalCards.set(approval.approval_id, { card, statusBadge, actions, resolve: doResolve });
    syncApprovalHotkeyTarget();
    stream.appendChild(card);
    while (stream.children.length > MAX_DOM_CARDS) {
      stream.removeChild(stream.firstElementChild);
    }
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
    rec.actions.remove();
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
    while (stream.children.length > MAX_DOM_CARDS) {
      stream.removeChild(stream.firstElementChild);
    }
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
    PERMISSION_LABELS_ZH,
    formatPermissionLabel,
    formatStudioSandboxLabel,
    formatStudioLspLabel,
    installStudioLabelObservers,
    appendInlineRich,
    buildCodeBlock,
    renderRichText,
    renderPlainBlocks,
    buildFeedCard,
    appendFeed,
    updatePagingBar,
    recordToFeedItem,
    resetFeed,
    loadOlderRecords,
    renderSessions,
    renderHeaderAndRibbon,
    setSseIndicator,
    setTurnRunning,
    hidePrefillHeartbeat,
    showPrefillHeartbeat,
    updateApprovalsBadge,
    scrollToLatestApproval,
    friendlyApprovalTitle,
    renderApprovalCard,
    markApprovalResolved,
    renderPlanReviewCard,
    markPlanReviewResolved,
    resolveActiveApprovalByHotkey,
    clearStagedAttachments,
    renderStagedAttachments,
    readFileAsDataUrl,
    uploadImageFile,
  });

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", installStudioLabelObservers, { once: true });
  } else {
    installStudioLabelObservers();
  }
})();
