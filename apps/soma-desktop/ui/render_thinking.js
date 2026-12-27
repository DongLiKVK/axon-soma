(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { MAX_DOM_CARDS, el, nowTime } = UI;

  const HOT_WINDOW_CARDS = 24;
  const HYDRATE_CHUNK_SIZE = 20;
  const DEFERRED_KEEP_LIVE_CARDS = 6;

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
      const card = UI.buildFeedCard(spec);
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
        const card = UI.buildFeedCard(spec);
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

  Object.assign(UI, {
    createThinkSparkleSvg,
    extractThinkBlocks,
    stripThinkBlocks,
    previewThinkLine,
    setUntilFoundHidden,
    attachUntilFoundCollapsible,
    createCollapsibleCard,
    isOlderTurnsBucket,
    getOlderTurnsBucket,
    extractFeedItemSpec,
    updateOlderTurnsBucketLabel,
    hydrateDetachedItems,
    hydrateAllDetachedItems,
    ensureOlderTurnsBucket,
    foldOverflowCards,
    syncDeferredFeedCards,
  });
})();
