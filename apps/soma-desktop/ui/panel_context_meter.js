(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const API = UI.API || window.SomaAPI;

  let latestBreakdown = null;
  let latestSessionId = null;
  let popoverOpen = false;
  let compactInFlight = false;
  let outsideBound = false;
  let meterReqSeq = 0;

  function getState() {
    return UI.state || {};
  }

  function makeNode(tag, className, text) {
    const node = document.createElement(tag);
    if (className) node.className = className;
    if (text !== undefined && text !== null) node.textContent = String(text);
    return node;
  }

  function toast(msg, isError) {
    if (typeof UI.showToast === "function") {
      UI.showToast(msg, Boolean(isError));
    }
  }

  function formatTokens(n) {
    const val = Number(n || 0);
    if (!Number.isFinite(val) || val <= 0) return "0";
    if (val >= 1_000_000) return `${(val / 1_000_000).toFixed(2)}M`;
    if (val >= 1_000) return `${(val / 1_000).toFixed(1)}k`;
    return String(Math.round(val));
  }

  function clampPct(raw) {
    const n = Number(raw || 0);
    if (!Number.isFinite(n)) return 0;
    return Math.max(0, Math.min(100, n));
  }

  function getOrCreatePopover() {
    let pop = document.getElementById("context-meter-popover");
    if (pop) return pop;
    pop = makeNode("div", "context-meter-popover is-hidden");
    pop.id = "context-meter-popover";
    pop.setAttribute("role", "dialog");
    pop.setAttribute("aria-label", "上下文窗口占用详情");
    document.body.appendChild(pop);
    return pop;
  }

  function closePopover() {
    popoverOpen = false;
    const pop = document.getElementById("context-meter-popover");
    if (pop) pop.classList.add("is-hidden");
    const pill = document.getElementById("context-meter-pill");
    if (pill) pill.setAttribute("aria-expanded", "false");
  }

  function positionPopover(pill, pop) {
    if (!pill || !pop) return;
    const rect = pill.getBoundingClientRect();
    const popWidth = 280;
    const left = Math.max(
      12,
      Math.min(window.innerWidth - popWidth - 12, rect.right - popWidth)
    );
    const spaceAbove = rect.top;
    pop.style.left = `${Math.round(left)}px`;
    if (spaceAbove > 240) {
      pop.style.top = "auto";
      pop.style.bottom = `${Math.round(window.innerHeight - rect.top + 8)}px`;
    } else {
      pop.style.bottom = "auto";
      pop.style.top = `${Math.round(rect.bottom + 8)}px`;
    }
  }

  function bindGlobalDismiss() {
    if (outsideBound) return;
    outsideBound = true;
    document.addEventListener("pointerdown", (ev) => {
      if (!popoverOpen) return;
      const pop = document.getElementById("context-meter-popover");
      const pill = document.getElementById("context-meter-pill");
      const target = ev.target;
      if (pop && pop.contains(target)) return;
      if (pill && pill.contains(target)) return;
      closePopover();
    });
    document.addEventListener("keydown", (ev) => {
      if (ev.key === "Escape" && popoverOpen) {
        closePopover();
      }
    });
  }

  function renderPopoverContent(pop, breakdown) {
    const hasData = Boolean(breakdown);
    const data = breakdown || {
      context_window_tokens: 128000,
      used_tokens: 0,
      occupancy_pct: 0,
      system_tokens: 0,
      tools_tokens: 0,
      messages_tokens: 0,
      memory_tokens: 0,
      compaction_recommended: false,
    };

    const pct = clampPct(data.occupancy_pct);
    const win = Math.max(1, Number(data.context_window_tokens || 128000));

    const header = makeNode("div", "cm-pop-head");
    header.appendChild(makeNode("span", "cm-pop-title", "上下文占用"));
    header.appendChild(
      makeNode(
        "span",
        "cm-pop-total mono",
        hasData
          ? `${formatTokens(data.used_tokens)} / ${formatTokens(win)} (${pct.toFixed(1)}%)`
          : "不可用"
      )
    );

    const rows = [
      { key: "system", label: "System", tokens: Number(data.system_tokens || 0) },
      { key: "tools", label: "Tools", tokens: Number(data.tools_tokens || 0) },
      { key: "messages", label: "Messages", tokens: Number(data.messages_tokens || 0) },
      { key: "memory", label: "Memory", tokens: Number(data.memory_tokens || 0) },
    ];

    const list = makeNode("div", "cm-pop-rows");
    for (const row of rows) {
      const rowPct = clampPct((row.tokens / win) * 100);
      const item = makeNode("div", "cm-pop-row");

      const top = makeNode("div", "cm-pop-row-top");
      top.appendChild(makeNode("span", "cm-pop-row-label", row.label));
      top.appendChild(makeNode("span", "cm-pop-row-val mono", `${formatTokens(row.tokens)} tok`));

      const track = makeNode("div", "cm-pop-track");
      const fill = makeNode("div", `cm-pop-fill is-${row.key}`);
      fill.style.setProperty("--cm-row-pct", `${rowPct.toFixed(2)}%`);
      track.appendChild(fill);

      item.appendChild(top);
      item.appendChild(track);
      list.appendChild(item);
    }

    const footer = makeNode("div", "cm-pop-footer");
    if (data.compaction_recommended) {
      footer.appendChild(
        makeNode("div", "cm-pop-recommend", "上下文接近阈值，建议立即压缩释放窗口。")
      );
    }

    const compactBtn = makeNode(
      "button",
      "btn btn-primary btn-xs context-meter-compact-btn",
      compactInFlight ? "压缩中…" : "立即压缩"
    );
    compactBtn.type = "button";
    compactBtn.disabled = compactInFlight;
    compactBtn.addEventListener("click", () => {
      void handleCompactNow(compactBtn);
    });
    footer.appendChild(compactBtn);

    pop.replaceChildren(header, list, footer);
  }

  async function handleCompactNow(btn) {
    if (compactInFlight) return;
    const sid = getState().activeSessionId || latestSessionId;
    if (!sid || !API || typeof API.compactSession !== "function") {
      toast("当前无活动会话，无法压缩", true);
      return;
    }
    compactInFlight = true;
    if (btn) {
      btn.disabled = true;
      btn.textContent = "压缩中…";
    }
    try {
      await API.compactSession(sid, { timestamp_ms: Date.now() });
      toast("上下文压缩完成");
      await refreshContextMeter(sid);
    } catch (err) {
      const msg = err && err.message ? err.message : "压缩失败";
      toast(`上下文压缩失败: ${msg}`, true);
    } finally {
      compactInFlight = false;
      const pop = document.getElementById("context-meter-popover");
      if (pop && popoverOpen) {
        renderPopoverContent(pop, latestBreakdown);
      }
    }
  }

  function ensurePill() {
    let pill = document.getElementById("context-meter-pill");
    if (pill) return pill;

    const host =
      document.querySelector(".composer-bar-right") ||
      document.getElementById("topbar-actions") ||
      document.querySelector(".stage-topbar-right");
    if (!host) return null;

    pill = makeNode("button", "context-meter-pill");
    pill.id = "context-meter-pill";
    pill.type = "button";
    pill.setAttribute("aria-haspopup", "dialog");
    pill.setAttribute("aria-expanded", "false");
    pill.setAttribute("aria-label", "上下文窗口占用");

    const bar = makeNode("span", "context-meter-bar");
    bar.setAttribute("aria-hidden", "true");
    const fill = makeNode("span", "context-meter-bar-fill");
    fill.id = "context-meter-bar-fill";
    bar.appendChild(fill);

    const label = makeNode("span", "context-meter-label mono", "0%");
    label.id = "context-meter-label";

    pill.appendChild(bar);
    pill.appendChild(label);

    pill.addEventListener("click", (ev) => {
      ev.stopPropagation();
      const pop = getOrCreatePopover();
      if (popoverOpen) {
        closePopover();
        return;
      }
      popoverOpen = true;
      renderPopoverContent(pop, latestBreakdown);
      pop.classList.remove("is-hidden");
      positionPopover(pill, pop);
      pill.setAttribute("aria-expanded", "true");
      const sid = getState().activeSessionId || latestSessionId;
      if (sid) {
        void refreshContextMeter(sid);
      }
    });

    bindGlobalDismiss();
    host.insertBefore(pill, host.firstChild);
    return pill;
  }

  function renderContextMeter(breakdown) {
    latestBreakdown = breakdown || null;
    const pill = ensurePill();
    if (!pill) return null;

    const pct = clampPct(breakdown && breakdown.occupancy_pct);
    const used = Number((breakdown && breakdown.used_tokens) || 0);
    const win = Number((breakdown && breakdown.context_window_tokens) || 128000);
    const recommend = Boolean(breakdown && breakdown.compaction_recommended);

    pill.style.setProperty("--cm-pct", `${pct.toFixed(1)}%`);
    pill.classList.toggle("is-warn", !recommend && pct >= 60);
    pill.classList.toggle("is-danger", recommend || pct >= 80);
    pill.title = `上下文占用 ${pct.toFixed(1)}% (${formatTokens(used)} / ${formatTokens(win)} tokens)`;

    const label = document.getElementById("context-meter-label");
    if (label) {
      label.textContent = `${Math.round(pct)}%`;
    }

    const pop = document.getElementById("context-meter-popover");
    if (pop && popoverOpen) {
      renderPopoverContent(pop, latestBreakdown);
      positionPopover(pill, pop);
    }
    return pill;
  }

  function clearContextMeter() {
    latestBreakdown = null;
    const pill = document.getElementById("context-meter-pill");
    if (pill) {
      pill.style.setProperty("--cm-pct", "0%");
      pill.classList.remove("is-warn", "is-danger");
      pill.title = "上下文占用不可用";
    }
    const label = document.getElementById("context-meter-label");
    if (label) {
      label.textContent = "—";
    }
    const pop = document.getElementById("context-meter-popover");
    if (pop && popoverOpen) {
      renderPopoverContent(pop, null);
      if (pill) positionPopover(pill, pop);
    }
  }

  async function refreshContextMeter(sessionId) {
    const reqSeq = ++meterReqSeq;
    const st = getState();
    const sid = sessionId || st.activeSessionId;
    if (!sid || !API || typeof API.getContextMeter !== "function") {
      latestSessionId = null;
      clearContextMeter();
      return null;
    }
    try {
      const breakdown = await API.getContextMeter(sid);
      if (reqSeq !== meterReqSeq || sid !== getState().activeSessionId) {
        return null;
      }
      latestSessionId = sid;
      renderContextMeter(breakdown);
      return breakdown;
    } catch {
      if (reqSeq !== meterReqSeq || sid !== getState().activeSessionId) {
        return null;
      }
      latestSessionId = null;
      clearContextMeter();
      return null;
    }
  }

  Object.assign(UI, {
    renderContextMeter,
    refreshContextMeter,
  });
})();
