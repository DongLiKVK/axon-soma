(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { API, PANEL_LABELS, state, el, $, shortHash, showToast, provenanceBadgeInfo, fmtPct } = UI;

  let usageReqSeq = 0;
  let checkpointReqSeq = 0;

  function matchesProvenanceFilter(call, filter) {
    if (!filter || filter === "all") return true;
    return provenanceBadgeInfo(call && call.provenance).text === filter;
  }

  const SVG_NS = "http://www.w3.org/2000/svg";

  function readFiniteNumber(val) {
    if (typeof val !== "number" || !Number.isFinite(val)) return null;
    return val;
  }

  function formatCompactNumber(n) {
    const val = Number(n || 0);
    if (!Number.isFinite(val) || val <= 0) return "0";
    if (val >= 1_000_000) return `${(val / 1_000_000).toFixed(2)}M`;
    if (val >= 10_000) return `${(val / 1_000).toFixed(1)}k`;
    return String(Math.round(val));
  }

  function formatMetricNumber(val) {
    const num = readFiniteNumber(val);
    if (num === null) return "暂无";
    return formatCompactNumber(num);
  }

  function formatMetricBadge(prefix, val) {
    const num = readFiniteNumber(val);
    return num === null ? `${prefix} 暂无` : `${prefix} ${formatCompactNumber(num)}`;
  }

  function renderMiniSparkline(host, values) {
    if (!host) return;
    host.replaceChildren();
    const nums = (Array.isArray(values) ? values : [])
      .map((v) => Number(v))
      .filter((v) => Number.isFinite(v) && v >= 0);
    if (nums.length < 2) return;
    const maxVal = Math.max(1, ...nums);
    const minVal = Math.min(...nums);
    const span = Math.max(1, maxVal - minVal);
    const points = nums.slice(-14).map((val, idx, arr) => {
      const x = arr.length === 1 ? 60 : 2 + (idx / (arr.length - 1)) * 116;
      const y = 19 - ((val - minVal) / span) * 15;
      return `${x.toFixed(1)},${y.toFixed(1)}`;
    });
    const svg = document.createElementNS(SVG_NS, "svg");
    svg.setAttribute("viewBox", "0 0 120 22");
    svg.setAttribute("preserveAspectRatio", "none");
    svg.setAttribute("width", "100%");
    svg.setAttribute("height", "22");
    const poly = document.createElementNS(SVG_NS, "polyline");
    poly.setAttribute("fill", "none");
    poly.setAttribute("stroke", "var(--accent)");
    poly.setAttribute("stroke-width", "1.6");
    poly.setAttribute("stroke-linecap", "round");
    poly.setAttribute("stroke-linejoin", "round");
    poly.setAttribute("points", points.join(" "));
    svg.appendChild(poly);
    host.appendChild(svg);
  }

  function renderUsageFilterBar(calls) {
    const list = Array.isArray(calls) ? calls : [];
    const realCount = list.filter((c) => provenanceBadgeInfo(c && c.provenance).text === "RealProviderReceipt").length;
    const mockCount = list.filter((c) => provenanceBadgeInfo(c && c.provenance).text === "SimulatedMockServer").length;
    const counts = {
      all: list.length,
      RealProviderReceipt: realCount,
      SimulatedMockServer: mockCount,
    };
    const labels = {
      all: `全部 ${counts.all}`,
      RealProviderReceipt: `真实计费 ${counts.RealProviderReceipt}`,
      SimulatedMockServer: `离线模拟 ${counts.SimulatedMockServer}`,
    };
    document.querySelectorAll("[data-usage-filter]").forEach((btn) => {
      const key = btn.dataset.usageFilter || "all";
      const active = key === state.usageProvenanceFilter;
      btn.classList.toggle("is-active", active);
      btn.setAttribute("aria-pressed", String(active));
      if (Object.prototype.hasOwnProperty.call(labels, key)) {
        btn.textContent = labels[key];
      }
    });
  }

  function renderUsageCallsList() {
    const callsBox = $("usage-calls-list");
    if (!callsBox) return;
    callsBox.replaceChildren();
    const allCalls = Array.isArray(state.usageCallsCache) ? state.usageCallsCache : [];
    if (!allCalls.length) {
      callsBox.appendChild(el("div", { className: "empty-hint", text: "暂无调用记录。" }));
      return;
    }
    const filtered = allCalls.filter((c) => matchesProvenanceFilter(c, state.usageProvenanceFilter));
    if (!filtered.length) {
      const label = state.usageProvenanceFilter === "RealProviderReceipt"
        ? "真实计费"
        : state.usageProvenanceFilter === "SimulatedMockServer"
          ? "离线模拟"
          : state.usageProvenanceFilter;
      callsBox.appendChild(
        el("div", { className: "empty-hint", text: `筛选「${label}」下暂无调用记录。` })
      );
      return;
    }
    for (const c of filtered.slice().reverse()) {
      const pBadge = provenanceBadgeInfo(c.provenance);
      const inTok = readFiniteNumber(c.input_tokens);
      const cachedTok = readFiniteNumber(c.cached_input_tokens);
      const hitStr =
        inTok !== null && inTok > 0 && cachedTok !== null
          ? ` · 命中 ${Math.round((cachedTok / inTok) * 100)}%`
          : "";
      const outTok = readFiniteNumber(c.output_tokens);
      const rsnTok = readFiniteNumber(c.reasoning_tokens);
      const rsnStr = rsnTok !== null && rsnTok > 0 ? `（含推理 ${formatCompactNumber(rsnTok)}）` : "";
      const ms = readFiniteNumber(c.latency_ms);
      const latStr =
        ms === null ? "暂无" : ms >= 1000 ? `${(ms / 1000).toFixed(1)}s` : `${Math.round(ms)}ms`;
      callsBox.appendChild(
        el("article", { className: "usage-call-card" }, [
          el("div", { className: "card-head-inline" }, [
            el("span", {
              className: "truncate",
              title: `${c.model_id || "model"} · ${c.purpose || "turn"}`,
              text: `${c.model_id || "默认模型"}`,
            }),
            el("span", { className: `badge ${pBadge.cls}`, title: pBadge.text, text: pBadge.label || pBadge.text }),
          ]),
          el("div", {
            className: "card-footer-bar",
            style: "border-top:0;padding-top:2px",
          }, [
            el("span", {
              className: "card-footer-meta",
              text: `输入 ${formatMetricNumber(inTok)}${hitStr} · 输出 ${formatMetricNumber(outTok)}${rsnStr}`,
            }),
            el("span", {
              className: "mono",
              style: "font-size:11px;color:var(--ink-dim);flex-shrink:0",
              text: latStr,
            }),
          ]),
        ])
      );
    }
  }

  function setUsageProvenanceFilter(filter) {
    const allowed = new Set(["all", "RealProviderReceipt", "SimulatedMockServer"]);
    state.usageProvenanceFilter = allowed.has(filter) ? filter : "all";
    renderUsageFilterBar(state.usageCallsCache);
    renderUsageCallsList();
  }

  async function refreshUsageCalls() {
    const sessionId = state.activeSessionId;
    if (!sessionId) return;
    const seq = ++usageReqSeq;
    const callsBox = $("usage-calls-list");
    const byModelBox = $("usage-by-model");
    const byPurposeBox = $("usage-by-purpose");
    try {
      const data = await API.getUsageCalls(sessionId);
      if (seq !== usageReqSeq || state.activeSessionId !== sessionId) return;
      const b = (data && data.breakdown) || {};
      const calls = Array.isArray(data && data.calls) ? data.calls : [];
      state.usageCallsCache = calls;
      state.usageBreakdownCache = b;

      const totalCalls = readFiniteNumber(b.total_calls);
      const realCalls = readFiniteNumber(b.real_billed_calls);
      const totalIn = readFiniteNumber(b.total_input_tokens);
      const totalCached = readFiniteNumber(b.total_cached_input_tokens);
      const totalOut = readFiniteNumber(b.total_output_tokens);
      const totalReason = readFiniteNumber(b.total_reasoning_tokens);
      const overallCacheRate = readFiniteNumber(b.overall_cache_hit_rate_pct);
      const cachePct = overallCacheRate !== null
        ? Math.max(0, Math.min(100, overallCacheRate))
        : totalIn !== null && totalIn > 0 && totalCached !== null
          ? Math.max(0, Math.min(100, (totalCached / totalIn) * 100))
          : 0;
      const reasonPct =
        totalOut !== null && totalOut > 0 && totalReason !== null
          ? Math.max(0, Math.min(100, (totalReason / totalOut) * 100))
          : 0;

      if ($("usage-total-calls")) $("usage-total-calls").textContent = formatMetricNumber(totalCalls);
      if ($("usage-total-badge")) $("usage-total-badge").textContent = formatMetricBadge("真实", realCalls);
      renderMiniSparkline($("usage-calls-spark"), calls.map((c) => readFiniteNumber(c && c.latency_ms)).filter((v) => v !== null));

      if ($("usage-cache-hit")) $("usage-cache-hit").textContent = fmtPct(b.overall_cache_hit_rate_pct);
      if ($("usage-cache-badge")) $("usage-cache-badge").textContent = `真实 ${fmtPct(b.real_cache_hit_rate_pct)}`;
      if ($("usage-cache-fill")) $("usage-cache-fill").style.width = `${cachePct.toFixed(1)}%`;

      const meta = UI.getSessionMeta(sessionId);
      if (typeof b.real_cache_hit_rate_pct === "number" && !Number.isNaN(b.real_cache_hit_rate_pct)) {
        meta.cacheHitRatePct = b.real_cache_hit_rate_pct;
      } else if (typeof b.overall_cache_hit_rate_pct === "number" && !Number.isNaN(b.overall_cache_hit_rate_pct)) {
        meta.cacheHitRatePct = b.overall_cache_hit_rate_pct;
      } else if (calls.length) {
        const last = calls[calls.length - 1];
        const lastIn = readFiniteNumber(last && last.input_tokens);
        const lastCached = readFiniteNumber(last && last.cached_input_tokens);
        if (lastIn !== null && lastIn > 0 && lastCached !== null) {
          meta.cacheHitRatePct = (lastCached / lastIn) * 100;
        }
      }
      UI.renderSessions();

      if ($("usage-in-cached")) $("usage-in-cached").textContent = formatMetricNumber(totalIn);
      if ($("usage-in-badge")) $("usage-in-badge").textContent = formatMetricBadge("命中", totalCached);
      if ($("usage-in-fill")) $("usage-in-fill").style.width = `${cachePct.toFixed(1)}%`;

      if ($("usage-out-reason")) $("usage-out-reason").textContent = formatMetricNumber(totalOut);
      if ($("usage-out-badge")) $("usage-out-badge").textContent = formatMetricBadge("推理", totalReason);
      if ($("usage-out-fill")) $("usage-out-fill").style.width = `${reasonPct.toFixed(1)}%`;

      if (byModelBox) {
        byModelBox.replaceChildren();
        const byModel = Array.isArray(b.by_model) ? b.by_model : [];
        if (!byModel.length) {
          byModelBox.appendChild(el("div", { className: "empty-hint", text: "暂无模型调用记录。" }));
        } else {
          for (const m of byModel) {
            const mCalls = readFiniteNumber(m.calls);
            const mIn = readFiniteNumber(m.input_tokens);
            const mCached = readFiniteNumber(m.cached_input_tokens);
            const mHit =
              mIn !== null && mIn > 0 && mCached !== null
                ? ` · 命中 ${Math.round((mCached / mIn) * 100)}%`
                : "";
            byModelBox.appendChild(
              el("div", { className: "audit-row" }, [
                el("span", { className: "truncate", text: m.model_id }),
                el("span", {
                  className: "mono",
                  style: "font-size:11.5px;color:var(--ink-muted);flex-shrink:0",
                  text: `${mCalls === null ? "暂无" : `${mCalls} 次`}${mHit}`,
                }),
              ])
            );
          }
        }
      }

      if (byPurposeBox) {
        byPurposeBox.replaceChildren();
        const byPurpose = Array.isArray(b.by_purpose) ? b.by_purpose : [];
        if (!byPurpose.length) {
          byPurposeBox.appendChild(el("div", { className: "empty-hint", text: "暂无用途分类记录。" }));
        } else {
          for (const p of byPurpose) {
            const pCalls = readFiniteNumber(p.calls);
            const pIn = readFiniteNumber(p.input_tokens);
            const pOut = readFiniteNumber(p.output_tokens);
            const pTotal = pIn === null && pOut === null ? null : (pIn || 0) + (pOut || 0);
            byPurposeBox.appendChild(
              el("div", { className: "audit-row" }, [
                el("span", { className: "truncate", text: p.purpose }),
                el("span", {
                  className: "mono",
                  style: "font-size:11.5px;color:var(--ink-muted);flex-shrink:0",
                  text: `${pCalls === null ? "暂无" : `${pCalls} 次`} · ${formatMetricNumber(pTotal)}`,
                }),
              ])
            );
          }
        }
      }

      renderUsageFilterBar(calls);
      renderUsageCallsList();
    } catch (err) {
      if (seq !== usageReqSeq || state.activeSessionId !== sessionId) return;
      state.usageCallsCache = [];
      state.usageBreakdownCache = null;
      if ($("usage-total-calls")) $("usage-total-calls").textContent = "暂无";
      if ($("usage-total-badge")) $("usage-total-badge").textContent = "真实 暂无";
      if ($("usage-cache-hit")) $("usage-cache-hit").textContent = "暂无";
      if ($("usage-cache-badge")) $("usage-cache-badge").textContent = "真实 暂无";
      if ($("usage-cache-fill")) $("usage-cache-fill").style.width = "0%";
      if ($("usage-in-cached")) $("usage-in-cached").textContent = "暂无";
      if ($("usage-in-badge")) $("usage-in-badge").textContent = "命中 暂无";
      if ($("usage-in-fill")) $("usage-in-fill").style.width = "0%";
      if ($("usage-out-reason")) $("usage-out-reason").textContent = "暂无";
      if ($("usage-out-badge")) $("usage-out-badge").textContent = "推理 暂无";
      if ($("usage-out-fill")) $("usage-out-fill").style.width = "0%";
      if ($("usage-calls-spark")) $("usage-calls-spark").replaceChildren();
      if (byModelBox) byModelBox.replaceChildren(el("div", { className: "empty-hint", text: "暂无统计数据。" }));
      if (byPurposeBox) byPurposeBox.replaceChildren(el("div", { className: "empty-hint", text: "暂无统计数据。" }));
      renderUsageFilterBar([]);
      if (callsBox) {
        callsBox.replaceChildren(
          el("div", { className: "empty-hint", text: `加载用量失败: ${err.message}` })
        );
      }
    }
  }

  async function refreshCheckpoints() {
    const sessionId = state.activeSessionId;
    if (!sessionId) return;
    const seq = ++checkpointReqSeq;
    const list = $("checkpoints-list");
    if (!list) return;
    try {
      const items = await API.listCheckpoints(sessionId);
      if (seq !== checkpointReqSeq || state.activeSessionId !== sessionId) return;
      const checkpoints = Array.isArray(items) ? items : [];
      list.replaceChildren();
      if (!checkpoints.length) {
        list.appendChild(el("div", { className: "empty-hint", text: "当前会话暂无 Checkpoint 快照。" }));
        return;
      }
      for (const cp of checkpoints) {
        const filesCount = Array.isArray(cp.files) ? cp.files.length : 0;
        const previewBtn = el("button", {
          type: "button",
          className: "btn btn-secondary btn-xs",
          text: "预览 Diff",
        });
        previewBtn.addEventListener("click", async () => {
          const ownerSessionId = sessionId;
          try {
            const res = await API.rewindSession(ownerSessionId, {
              checkpoint_id: cp.checkpoint_id,
              preview: true,
            });
            if (state.activeSessionId !== ownerSessionId) return;
            state.pendingRewindCheckpointId = cp.checkpoint_id;
            const wrap = $("rewind-preview-wrap");
            const title = $("rewind-preview-title");
            const box = $("rewind-preview-box");
            if (title) title.textContent = `Rewind 预览 · ${cp.checkpoint_id} (Turn #${cp.turn_index})`;
            if (box) box.textContent = JSON.stringify(res.restore_preview || res, null, 2);
            if (wrap) wrap.classList.remove("is-hidden");
            showToast(`已生成 ${cp.checkpoint_id} 恢复预览`);
          } catch (err) {
            showToast(`预览失败: ${err.message}`, true);
          }
        });

        const forkHereBtn = el("button", {
          type: "button",
          className: "btn btn-ghost btn-xs",
          text: "设为分叉点",
        });
        forkHereBtn.addEventListener("click", () => {
          if (state.activeSessionId !== sessionId) return;
          if ($("fork-target-turn")) $("fork-target-turn").value = String(cp.turn_index ?? 0);
          if ($("fork-new-session-id") && !$("fork-new-session-id").value.trim()) {
            $("fork-new-session-id").value = `${sessionId}-fork-t${cp.turn_index ?? 0}`;
          }
          showToast(`已填入分叉轮次 #${cp.turn_index ?? 0}`);
        });

        list.appendChild(
          el("article", { className: "checkpoint-card", title: cp.checkpoint_id }, [
            el("div", { className: "card-head-inline" }, [
              el("span", { className: "truncate", style: "font-weight:600", text: `第 ${cp.turn_index} 轮 · ${cp.label || "自动快照"}` }),
              el("span", { className: "badge badge-subtle", text: `${filesCount} 个文件` }),
            ]),
            el("div", { className: "card-footer-bar" }, [
              el("span", { className: "card-footer-meta mono", text: shortHash(cp.checkpoint_id) }),
              el("div", { className: "card-footer-acts" }, [forkHereBtn, previewBtn]),
            ]),
          ])
        );
      }
    } catch (err) {
      if (seq !== checkpointReqSeq || state.activeSessionId !== sessionId) return;
      state.pendingRewindCheckpointId = null;
      list.replaceChildren(
        el("div", { className: "empty-hint", text: `加载 Checkpoints 失败: ${err.message}` })
      );
    }
  }


  Object.assign(UI, {
    matchesProvenanceFilter,
    renderUsageFilterBar,
    renderUsageCallsList,
    setUsageProvenanceFilter,
    refreshUsageCalls,
    refreshCheckpoints,
  });
})();
