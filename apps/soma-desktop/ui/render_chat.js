(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { API, MAX_DOM_CARDS, ALLOWED_IMAGE_TYPES, state, el, $, nowTime, shortHash, showToast, appendInlineRich, copyCardText, buildCodeBlock, renderPlainBlocks, renderRichText } = UI;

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

  function createThinkSparkleSvg() {
    const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
    svg.setAttribute("width", "14");
    svg.setAttribute("height", "14");
    svg.setAttribute("viewBox", "0 0 24 24");
    svg.setAttribute("fill", "none");
    svg.setAttribute("stroke", "currentColor");
    svg.setAttribute("stroke-width", "1.9");
    svg.setAttribute("stroke-linecap", "round");
    svg.setAttribute("stroke-linejoin", "round");
    svg.setAttribute("aria-hidden", "true");
    const p = document.createElementNS("http://www.w3.org/2000/svg", "path");
    p.setAttribute(
      "d",
      "M12 3l1.9 5.8a2 2 0 0 0 1.3 1.3L21 12l-5.8 1.9a2 2 0 0 0-1.3 1.3L12 21l-1.9-5.8a2 2 0 0 0-1.3-1.3L3 12l5.8-1.9a2 2 0 0 0 1.3-1.3Z"
    );
    svg.appendChild(p);
    return svg;
  }

  function extractThinkBlocks(rawText) {
    const src = String(rawText || "");
    if (!/<think(?:ing)?>/i.test(src)) {
      return { thinks: [], answer: src };
    }
    const thinks = [];
    const answerParts = [];
    const openRe = /<(think(?:ing)?)>/gi;
    let cursor = 0;
    let match = openRe.exec(src);
    while (match) {
      if (match.index > cursor) {
        answerParts.push(src.slice(cursor, match.index));
      }
      const tag = match[1].toLowerCase();
      const closeTag = `</${tag}>`;
      const contentStart = match.index + match[0].length;
      const lowerRest = src.slice(contentStart).toLowerCase();
      const relClose = lowerRest.indexOf(closeTag);
      if (relClose >= 0) {
        const inner = src.slice(contentStart, contentStart + relClose).trim();
        if (inner) thinks.push({ text: inner, closed: true });
        cursor = contentStart + relClose + closeTag.length;
        openRe.lastIndex = cursor;
        match = openRe.exec(src);
      } else {
        const inner = src.slice(contentStart).trim();
        thinks.push({ text: inner, closed: false });
        cursor = src.length;
        break;
      }
    }
    if (cursor < src.length) {
      answerParts.push(src.slice(cursor));
    }
    const answer = answerParts.join("\n").replace(/^\s*\n+/, "").trim();
    return { thinks, answer };
  }

  function stripThinkBlocks(rawText) {
    const { thinks, answer } = extractThinkBlocks(rawText);
    if (!thinks.length) return String(rawText || "");
    return answer;
  }

  function previewThinkLine(text) {
    const lines = String(text || "").split(/\r?\n/);
    for (let i = lines.length - 1; i >= 0; i -= 1) {
      const trimmed = lines[i].trim();
      if (trimmed) return trimmed.length > 64 ? `${trimmed.slice(0, 64)}…` : trimmed;
    }
    return "";
  }

  function renderAssistantBody(bodyNode, rawText, opts) {
    if (!bodyNode) return;
    const options = opts || {};
    const streaming = Boolean(options.streaming);
    const { thinks, answer } = extractThinkBlocks(rawText);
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
      if (node.dataset.userToggled === "true") {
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
        ? el("span", { className: "reasoning-fold-preview", text: previewThinkLine(t.text) })
        : null;
      const metaNode = el("span", {
        className: "reasoning-fold-meta mono",
        text: `${t.text.length} 字`,
      });
      const iconNode = el("span", { className: "reasoning-fold-icon", "aria-hidden": "true" }, [
        createThinkSparkleSvg(),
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
      details.addEventListener("toggle", () => {
        details.dataset.userToggled = "true";
      });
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
      const { thinks, answer } = extractThinkBlocks(rawBody);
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
    card.dataset.rawText = isRichAssistant ? stripThinkBlocks(rawBody) || rawBody : rawBody;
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
  const HYDRATE_CHUNK_SIZE = 20;
  const DEFERRED_KEEP_LIVE_CARDS = 6;

  function setUntilFoundHidden(node, collapsed) {
    if (!node) return;
    if (collapsed) {
      node.setAttribute("hidden", "until-found");
    } else {
      node.removeAttribute("hidden");
    }
  }

  function attachUntilFoundCollapsible(toggleBtn, bodyNode, opts) {
    const options = opts || {};
    let isOpen = Boolean(options.expanded);

    const sync = () => {
      setUntilFoundHidden(bodyNode, !isOpen);
      if (toggleBtn) {
        toggleBtn.setAttribute("aria-expanded", String(isOpen));
        toggleBtn.classList.toggle("is-expanded", isOpen);
      }
      if (typeof options.onToggle === "function") {
        options.onToggle(isOpen);
      }
    };

    if (toggleBtn) {
      toggleBtn.addEventListener("click", () => {
        isOpen = !isOpen;
        sync();
      });
    }

    if (bodyNode) {
      bodyNode.addEventListener("beforematch", () => {
        if (!isOpen) {
          isOpen = true;
          sync();
        }
      });
    }

    sync();
    return {
      isOpen: () => isOpen,
      setOpen(next) {
        isOpen = Boolean(next);
        sync();
      },
    };
  }

  function createCollapsibleCard(opts) {
    const options = opts || {};
    const title = String(options.title || options.summary || "展开详情");
    const expanded = Boolean(options.expanded);
    const toggleBtn = el("button", {
      type: "button",
      className: options.toggleClassName || "collapsible-process-toggle",
      text: title,
      "aria-expanded": String(expanded),
    });
    const bodyNode = el(
      "div",
      { className: options.bodyClassName || "collapsible-process-body" },
      Array.isArray(options.bodyChildren)
        ? options.bodyChildren
        : options.bodyNode
          ? [options.bodyNode]
          : []
    );
    const controller = attachUntilFoundCollapsible(toggleBtn, bodyNode, {
      expanded,
      onToggle(open) {
        if (typeof options.formatLabel === "function") {
          toggleBtn.textContent = options.formatLabel(open);
        }
        if (typeof options.onToggle === "function") {
          options.onToggle(open);
        }
      },
    });
    const card = el(
      "section",
      { className: options.className ? `collapsible-process-card ${options.className}` : "collapsible-process-card" },
      [toggleBtn, bodyNode]
    );
    return { card, toggleBtn, bodyNode, controller };
  }

  function isOlderTurnsBucket(node) {
    return Boolean(node && node.classList && node.classList.contains("older-turns-bucket"));
  }

  function getOlderTurnsBucket(stream) {
    if (!stream) return null;
    const first = stream.firstElementChild;
    return isOlderTurnsBucket(first) ? first : null;
  }

  function extractFeedItemSpec(node) {
    if (node && node._feedItem) {
      const src = node._feedItem;
      return {
        kind: src.kind,
        title: src.title,
        time: src.time,
        body: src.body,
        metaItems: Array.isArray(src.metaItems) ? src.metaItems.slice() : [],
        rich: src.rich !== false,
        isTechLog: Boolean(src.isTechLog),
      };
    }
    let kind = "system";
    if (node && node.classList) {
      for (const cls of node.classList) {
        if (cls.startsWith("kind-")) {
          kind = cls.slice(5);
          break;
        }
      }
    }
    const titleNode = node ? node.querySelector(".feed-title") : null;
    const timeNode = node ? node.querySelector(".feed-time") : null;
    const bodyNode = node ? node.querySelector(".feed-body") : null;
    const metaNodes = node ? node.querySelectorAll(".tech-details-body span") : [];
    const metaItems = [];
    for (let i = 0; i < metaNodes.length; i += 1) {
      const txt = metaNodes[i].textContent || "";
      if (txt) metaItems.push(txt);
    }
    const body =
      node && node.dataset && node.dataset.rawText !== undefined
        ? node.dataset.rawText
        : bodyNode
          ? bodyNode.textContent || ""
          : node
            ? node.textContent || ""
            : "";
    return {
      kind,
      title: titleNode ? titleNode.textContent || "" : "",
      time: timeNode ? timeNode.textContent || "" : nowTime(),
      body,
      metaItems,
      rich: kind === "turn" || kind === "plan",
      isTechLog: Boolean(node && node.classList && node.classList.contains("is-tech-log")),
    };
  }

  function updateOlderTurnsBucketLabel(bucket) {
    if (!bucket || !bucket._list) return;
    const detachedCount = Array.isArray(bucket._detachedItems) ? bucket._detachedItems.length : 0;
    const hydratedCount = bucket._list.children.length;
    const totalCount = detachedCount + hydratedCount;
    const isOpen = bucket._controller ? bucket._controller.isOpen() : false;

    bucket.dataset.detachedCount = String(detachedCount);
    bucket.dataset.foldedCount = String(totalCount);

    if (bucket._statusLabel) {
      if (detachedCount > 0) {
        bucket._statusLabel.textContent = `已折叠更早 ${detachedCount} 条消息（未挂载 DOM，按需加载）`;
      } else if (hydratedCount > 0) {
        bucket._statusLabel.textContent = `已展开更早 ${hydratedCount} 条历史消息`;
      } else {
        bucket._statusLabel.textContent = "暂无更早历史消息";
      }
    }

    if (bucket._loadMoreBtn) {
      const nextChunk = Math.min(HYDRATE_CHUNK_SIZE, detachedCount);
      bucket._loadMoreBtn.textContent = `加载更早 ${nextChunk} 条`;
      bucket._loadMoreBtn.classList.toggle("is-hidden", detachedCount === 0);
    }

    if (bucket._expandAllBtn) {
      bucket._expandAllBtn.textContent = "全部展开";
      bucket._expandAllBtn.classList.toggle("is-hidden", detachedCount === 0);
    }

    if (bucket._toggleBtn) {
      bucket._toggleBtn.classList.toggle("is-hidden", hydratedCount === 0);
      bucket._toggleBtn.textContent = isOpen
        ? `收起已加载 ${hydratedCount} 条`
        : `展开已加载 ${hydratedCount} 条`;
    }
  }

  function hydrateDetachedItems(stream, bucket, maxItems) {
    if (!stream || !bucket || !Array.isArray(bucket._detachedItems) || !bucket._list) return 0;
    const remaining = bucket._detachedItems.length;
    if (remaining === 0) return 0;
    const take = Math.min(maxItems, remaining);
    const prevScrollHeight = stream.scrollHeight;
    const items = bucket._detachedItems.splice(remaining - take, take);
    const frag = document.createDocumentFragment();
    for (const spec of items) {
      const card = buildFeedCard(spec);
      card.classList.add("is-deferred-render");
      frag.appendChild(card);
    }
    bucket._list.insertBefore(frag, bucket._list.firstElementChild);
    if (bucket._controller && !bucket._controller.isOpen()) {
      bucket._controller.setOpen(true);
    }
    updateOlderTurnsBucketLabel(bucket);
    const heightDelta = stream.scrollHeight - prevScrollHeight;
    if (heightDelta > 0) {
      stream.scrollTop += heightDelta;
    }
    UI.updateDomCap();
    return items.length;
  }

  function hydrateAllDetachedItems(stream, bucket) {
    if (!stream || !bucket || !Array.isArray(bucket._detachedItems) || !bucket._list) return 0;
    const total = bucket._detachedItems.length;
    if (total === 0) return 0;
    const prevScrollHeight = stream.scrollHeight;
    let hydrated = 0;
    while (bucket._detachedItems.length > 0) {
      const remaining = bucket._detachedItems.length;
      const take = Math.min(HYDRATE_CHUNK_SIZE, remaining);
      const items = bucket._detachedItems.splice(remaining - take, take);
      const frag = document.createDocumentFragment();
      for (const spec of items) {
        const card = buildFeedCard(spec);
        card.classList.add("is-deferred-render");
        frag.appendChild(card);
      }
      bucket._list.insertBefore(frag, bucket._list.firstElementChild);
      hydrated += items.length;
    }
    if (bucket._controller && !bucket._controller.isOpen()) {
      bucket._controller.setOpen(true);
    }
    updateOlderTurnsBucketLabel(bucket);
    const heightDelta = stream.scrollHeight - prevScrollHeight;
    if (heightDelta > 0) {
      stream.scrollTop += heightDelta;
    }
    UI.updateDomCap();
    return hydrated;
  }

  function ensureOlderTurnsBucket(stream) {
    const existing = getOlderTurnsBucket(stream);
    if (existing) {
      if (!Array.isArray(existing._detachedItems)) existing._detachedItems = [];
      return existing;
    }
    const statusLabel = el("span", {
      className: "older-turns-status",
      text: "已折叠更早 0 条消息（未挂载 DOM，按需加载）",
    });
    const loadMoreBtn = el("button", {
      type: "button",
      className: "older-turns-btn is-hidden",
      text: `加载更早 ${HYDRATE_CHUNK_SIZE} 条`,
    });
    const expandAllBtn = el("button", {
      type: "button",
      className: "older-turns-btn is-hidden",
      text: "全部展开",
    });
    const toggleBtn = el("button", {
      type: "button",
      className: "older-turns-toggle is-hidden",
      text: "展开已加载 0 条",
      "aria-expanded": "false",
    });
    const actionsRow = el("div", { className: "older-turns-actions" }, [
      loadMoreBtn,
      expandAllBtn,
    ]);
    const barNode = el("div", { className: "older-turns-bar" }, [
      statusLabel,
      actionsRow,
    ]);
    const listNode = el("div", { className: "older-turns-list" });
    const bucket = el(
      "section",
      {
        className: "older-turns-bucket",
        "data-older-turns-bucket": "true",
        "data-detached-count": "0",
        "data-folded-count": "0",
      },
      [barNode, toggleBtn, listNode]
    );
    const controller = attachUntilFoundCollapsible(toggleBtn, listNode, {
      expanded: false,
      onToggle() {
        updateOlderTurnsBucketLabel(bucket);
      },
    });
    bucket._detachedItems = [];
    bucket._statusLabel = statusLabel;
    bucket._loadMoreBtn = loadMoreBtn;
    bucket._expandAllBtn = expandAllBtn;
    bucket._toggleBtn = toggleBtn;
    bucket._list = listNode;
    bucket._controller = controller;

    loadMoreBtn.addEventListener("click", () => {
      hydrateDetachedItems(stream, bucket, HYDRATE_CHUNK_SIZE);
    });
    expandAllBtn.addEventListener("click", () => {
      hydrateAllDetachedItems(stream, bucket);
    });

    stream.insertBefore(bucket, stream.firstElementChild);
    return bucket;
  }

  function foldOverflowCards(stream) {
    if (!stream) return 0;
    const liveCap = Math.min(MAX_DOM_CARDS, HOT_WINDOW_CARDS);
    const existingBucket = getOlderTurnsBucket(stream);
    let activeCount = stream.children.length - (existingBucket ? 1 : 0);
    if (activeCount <= liveCap) return 0;

    const bucket = ensureOlderTurnsBucket(stream);
    let moved = 0;
    while (activeCount > liveCap) {
      let oldest = stream.firstElementChild;
      if (oldest === bucket) oldest = bucket.nextElementSibling;
      if (!oldest) break;
      const spec = extractFeedItemSpec(oldest);
      bucket._detachedItems.push(spec);
      oldest.remove();
      activeCount -= 1;
      moved += 1;
    }
    updateOlderTurnsBucketLabel(bucket);
    return moved;
  }

  function syncDeferredFeedCards(stream) {
    if (!stream) return;
    const activeCards = [];
    for (let i = 0; i < stream.children.length; i += 1) {
      const child = stream.children[i];
      if (!isOlderTurnsBucket(child)) activeCards.push(child);
    }
    const total = activeCards.length;
    for (let i = 0; i < total; i += 1) {
      const card = activeCards[i];
      const shouldDefer = i < total - DEFERRED_KEEP_LIVE_CARDS;
      card.classList.toggle("is-deferred-render", shouldDefer);
    }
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
    foldOverflowCards(stream);
    syncDeferredFeedCards(stream);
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
        const text = segs.map((s) => s.content || "").join("\n");
        if (!text.trim() && state.viewMode !== "geek_tui") {
          return null;
        }
        return {
          kind: "turn",
          title: state.viewMode === "geek_tui" ? `SEQ ${rec.seq} · TURN #${ev.turn_index}` : "Axon Soma",
          body: text,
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
    if (state.subagentFeedCards && typeof state.subagentFeedCards.clear === "function") {
      state.subagentFeedCards.clear();
    }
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
        const bucket = ensureOlderTurnsBucket(stream);
        bucket._detachedItems.push(...coldItems);
        updateOlderTurnsBucketLabel(bucket);
      }
      const frag = document.createDocumentFragment();
      for (const item of hotItems) {
        frag.appendChild(buildFeedCard(item));
      }
      stream.appendChild(frag);
      syncDeferredFeedCards(stream);
      UI.scrollStreamToBottom(true);
    }
    UI.updateDomCap();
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
      const olderItems = [];
      for (const rec of page.records || []) {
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
          const bucket = ensureOlderTurnsBucket(stream);
          bucket._detachedItems.unshift(...olderItems);
          updateOlderTurnsBucketLabel(bucket);
          syncDeferredFeedCards(stream);
        }
        UI.syncWelcomeVisibility(false);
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
        raw === "plan_only" ? "描述任务以生成只读规划方案…" : "问问 Axon Soma";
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

  function toggleArchiveSession(sessionId) {
    const set = loadStringSet(ARCHIVED_SESSIONS_KEY);
    if (set.has(sessionId)) {
      set.delete(sessionId);
      showToast("已恢复会话");
    } else {
      set.add(sessionId);
      showToast("已归档会话（可在筛选切换至「已归档」查看）");
    }
    saveStringSet(ARCHIVED_SESSIONS_KEY, set);
    renderSessions();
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
    if (!Number.isFinite(n) || n <= 0) {
      return turnCount > 0 ? `${turnCount}轮` : "";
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
          const primaryLabel = aliases[s.session_id] || s.title || (turnCount > 0 ? s.session_id : "新对话");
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

          const btn = el(
            "button",
            {
              type: "button",
              className: `session-item${active ? " is-active" : ""}${isPinned ? " is-pinned" : ""}`,
              title: `${primaryLabel} (${s.session_id}) · 权限：${permZh} · ${turnCount} 轮 · ${dotLabel}`,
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
                el("span", { className: "session-item-id", text: primaryLabel }),
                statusBadge,
                relTime ? el("span", { className: "session-rel-time", text: relTime }) : null,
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
            el("div", { className: `session-item-row${active ? " is-active-row" : ""}` }, [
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
    foldOverflowCards(stream);
    syncDeferredFeedCards(stream);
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
    foldOverflowCards(stream);
    syncDeferredFeedCards(stream);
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
    extractThinkBlocks,
    stripThinkBlocks,
    renderAssistantBody,
    buildFeedCard,
    appendFeed,
    attachUntilFoundCollapsible,
    createCollapsibleCard,
    foldOverflowCards,
    updatePagingBar,
    recordToFeedItem,
    resetFeed,
    loadOlderRecords,
    renderSessions,
    syncPermissionUi,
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
