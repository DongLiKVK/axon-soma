(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { API, MAX_DOM_CARDS, ALLOWED_IMAGE_TYPES, state, el, $, nowTime, shortHash, showToast } = UI;

  function appendInlineRich(target, text) {
    const pattern = /(`[^`]+`|\*\*[^*]+\*\*)/g;
    let lastIdx = 0;
    let m;
    while ((m = pattern.exec(text)) !== null) {
      if (m.index > lastIdx) {
        target.appendChild(document.createTextNode(text.slice(lastIdx, m.index)));
      }
      const token = m[0];
      if (token.startsWith("`")) {
        target.appendChild(el("code", { className: "rich-inline-code", text: token.slice(1, -1) }));
      } else {
        target.appendChild(el("strong", { text: token.slice(2, -2) }));
      }
      lastIdx = pattern.lastIndex;
    }
    if (lastIdx < text.length) {
      target.appendChild(document.createTextNode(text.slice(lastIdx)));
    }
  }

  function buildCodeBlock(lang, codeText) {
    const copyBtn = el("button", { type: "button", className: "btn btn-ghost btn-xs", text: "Copy" });
    copyBtn.addEventListener("click", async () => {
      try {
        await navigator.clipboard.writeText(codeText);
        showToast("已复制代码块");
      } catch {
        showToast("复制失败", true);
      }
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
    for (const line of text.split("\n")) {
      if (!line.trim()) continue;
      if (line.startsWith("#")) {
        const cleaned = line.replace(/^#+\s*/, "");
        container.appendChild(el("div", { className: "rich-heading", text: cleaned }));
      } else {
        const p = el("p", { className: "rich-p" });
        appendInlineRich(p, line);
        container.appendChild(p);
      }
    }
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
    return el("article", { className: classes }, [
      el("div", { className: "feed-head" }, [
        el("span", { className: "feed-title", text: item.title }),
        el("span", { className: "feed-time", text: item.time }),
      ]),
      bodyNode,
      techNode,
    ]);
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
    stream.scrollTop = stream.scrollHeight;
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
      const segText = (ev.segments || []).map((s) => `[${s.kind}] ${s.content}`).join("\n");
      return {
        kind: "turn",
        title: `SEQ ${rec.seq} · TURN #${ev.turn_index}`,
        body: segText,
        metaItems: [`sha256=${shortHash(rec.record_sha256)}`],
        time: nowTime(),
        rich: true,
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
      };
    }
    return null;
  }

  function resetFeed(detail, page, animate) {
    state.feedItems = [];
    state.streamingCard = null;
    state.reasoningCard = null;
    state.toolOutputCard = null;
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
        appendFeed(item.kind, item.title, item.body, item.metaItems, item.rich, false);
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

  function renderSessions() {
    const list = $("session-list");
    list.replaceChildren();
    const filter = (state.sessionFilter || "").trim().toLowerCase();
    const filtered = filter
      ? state.sessions.filter((s) => String(s.session_id || "").toLowerCase().includes(filter))
      : state.sessions;
    if (!filtered.length) {
      list.appendChild(el("div", { className: "empty-hint", text: filter ? "无匹配对话" : "暂无会话" }));
      return;
    }
    for (const s of filtered) {
      const active = s.session_id === state.activeSessionId;
      const btn = el(
        "button",
        {
          type: "button",
          className: `session-item${active ? " is-active" : ""}`,
        },
        [
          el("div", { className: "session-item-top" }, [
            el("span", { className: "session-item-id", text: s.session_id }),
            el("span", {
              className: `badge ${s.view_mode === "geek_tui" ? "badge-emerald" : s.view_mode === "native_tui" ? "badge-violet" : "badge-cyan"}`,
              text: s.view_mode,
            }),
          ]),
          el("div", { className: "session-item-meta" }, [
            el("span", { text: s.model_id }),
            el("span", { text: `turns:${s.turn_count}` }),
          ]),
        ]
      );
      btn.addEventListener("click", () => UI.selectSession(s.session_id));
      list.appendChild(btn);
    }
  }

  function renderHeaderAndRibbon(detail) {
    if (!detail) return;
    const s = detail.summary;
    $("pill-session-id").textContent = s.session_id;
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
    const badge = $("ribbon-approvals");
    if (!badge) return;
    const count = state.pendingApprovals.size;
    badge.textContent = String(count);
    badge.className = count > 0 ? "icon-dot" : "icon-dot is-hidden";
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

  function renderApprovalCard(approval) {
    if (!approval || state.approvalCards.has(approval.approval_id)) return;
    state.hasConversation = true;
    UI.syncWelcomeVisibility();
    state.pendingApprovals.set(approval.approval_id, approval);
    updateApprovalsBadge();

    const stream = $("event-stream");
    const statusBadge = el("span", { className: "badge badge-amber", text: "等待确认" });
    const body = el("div", { className: "feed-body" });
    const hint =
      approval.call.tool_name === "write_file"
        ? "以下是将要应用的改动对比，确认后才会写入文件。"
        : "请确认以下操作内容是否安全，同意后才会执行。";
    body.appendChild(el("p", { className: "rich-p", text: hint }));
    if (approval.unified_diff) {
      body.appendChild(buildCodeBlock("diff", approval.unified_diff));
    }

    const approveBtn = el("button", { type: "button", className: "btn btn-sm btn-approve", text: "确认并应用" });
    const rejectBtn = el("button", { type: "button", className: "btn btn-sm btn-reject", text: "取消" });
    const actions = el("div", { className: "approval-actions" }, [approveBtn, rejectBtn]);

    approveBtn.addEventListener("click", async () => {
      approveBtn.disabled = true;
      rejectBtn.disabled = true;
      try {
        const res = await API.resolveApproval(state.activeSessionId, approval.approval_id, {
          approve: true,
          timestamp_ms: Date.now(),
        });
        if (res && res.continuation) {
          showToast("已确认执行并完成后续回复");
        }
      } catch (err) {
        showToast(`确认失败: ${err.message}`, true);
        approveBtn.disabled = false;
        rejectBtn.disabled = false;
      }
    });

    rejectBtn.addEventListener("click", async () => {
      approveBtn.disabled = true;
      rejectBtn.disabled = true;
      try {
        const res = await API.resolveApproval(state.activeSessionId, approval.approval_id, {
          approve: false,
          reason: "已取消",
          timestamp_ms: Date.now(),
        });
        if (res && res.continuation) {
          showToast("已取消操作并同步后续回复");
        }
      } catch (err) {
        showToast(`取消失败: ${err.message}`, true);
        approveBtn.disabled = false;
        rejectBtn.disabled = false;
      }
    });

    const card = el("article", { className: "feed-card kind-approval" }, [
      el("div", { className: "feed-head" }, [
        el("span", { className: "feed-title", text: friendlyApprovalTitle(approval) }),
        statusBadge,
      ]),
      body,
      actions,
      el("details", { className: "tech-details" }, [
        el("summary", { text: "查看技术详情" }),
        el("div", { className: "tech-details-body" }, [
          el("span", { text: `id=${approval.approval_id}` }),
          el("span", { text: `tool=${approval.call.tool_name}` }),
        ]),
      ]),
    ]);
    state.approvalCards.set(approval.approval_id, { card, statusBadge, actions });
    stream.appendChild(card);
    while (stream.children.length > MAX_DOM_CARDS) {
      stream.removeChild(stream.firstElementChild);
    }
    stream.scrollTop = stream.scrollHeight;
    UI.updateDomCap();
  }

  function markApprovalResolved(approvalId, approved, reason) {
    state.pendingApprovals.delete(approvalId);
    updateApprovalsBadge();
    const rec = state.approvalCards.get(approvalId);
    if (!rec) return;
    rec.statusBadge.textContent = approved ? "已应用" : `已取消${reason ? `（${reason}）` : ""}`;
    rec.statusBadge.className = approved ? "badge badge-emerald" : "badge badge-subtle";
    rec.actions.remove();
  }

  function clearStagedAttachments() {
    state.stagedAttachments = [];
    renderStagedAttachments();
  }

  function renderStagedAttachments() {
    const strip = $("composer-attachments");
    if (!strip) return;
    strip.replaceChildren();
    if (!state.stagedAttachments.length) {
      strip.classList.add("is-hidden");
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
    friendlyApprovalTitle,
    renderApprovalCard,
    markApprovalResolved,
    clearStagedAttachments,
    renderStagedAttachments,
    readFileAsDataUrl,
    uploadImageFile,
  });
})();
