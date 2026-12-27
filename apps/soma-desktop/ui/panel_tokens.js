(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { API, PANEL_LABELS, state, el, $, shortHash, showToast, provenanceBadgeInfo, fmtPct } = UI;

  function matchesProvenanceFilter(call, filter) {
    if (!filter || filter === "all") return true;
    return provenanceBadgeInfo(call && call.provenance).text === filter;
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
      all: `全部 (${counts.all})`,
      RealProviderReceipt: `Real (${counts.RealProviderReceipt})`,
      SimulatedMockServer: `Mock (${counts.SimulatedMockServer})`,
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
      callsBox.appendChild(el("div", { className: "empty-hint", text: "尚无 Token 调用记录。" }));
      return;
    }
    const filtered = allCalls.filter((c) => matchesProvenanceFilter(c, state.usageProvenanceFilter));
    if (!filtered.length) {
      const label = state.usageProvenanceFilter === "RealProviderReceipt"
        ? "RealProviderReceipt"
        : state.usageProvenanceFilter === "SimulatedMockServer"
          ? "SimulatedMockServer"
          : state.usageProvenanceFilter;
      callsBox.appendChild(
        el("div", { className: "empty-hint", text: `筛选「${label}」下暂无调用记录。` })
      );
      return;
    }
    for (const c of filtered.slice().reverse()) {
      const pBadge = provenanceBadgeInfo(c.provenance);
      callsBox.appendChild(
        el("article", { className: "usage-call-card" }, [
          el("div", { className: "card-head-inline" }, [
            el("span", { className: "mono truncate", text: `${c.model_id || "model"} · ${c.purpose || "turn"}` }),
            el("span", { className: `badge ${pBadge.cls}`, text: pBadge.text }),
          ]),
          el("div", {
            className: "mono usage-call-meta",
            text: `in:${c.input_tokens ?? "-"} · cached:${c.cached_input_tokens ?? 0} · out:${c.output_tokens ?? "-"} · rsn:${c.reasoning_tokens ?? 0} · ${c.latency_ms ?? 0}ms`,
          }),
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
    if (!state.activeSessionId) return;
    const callsBox = $("usage-calls-list");
    const byModelBox = $("usage-by-model");
    const byPurposeBox = $("usage-by-purpose");
    try {
      const data = await API.getUsageCalls(state.activeSessionId);
      const b = (data && data.breakdown) || {};
      const calls = Array.isArray(data && data.calls) ? data.calls : [];
      state.usageCallsCache = calls;
      state.usageBreakdownCache = b;

      if ($("usage-total-calls")) {
        $("usage-total-calls").textContent = `${b.total_calls || 0} / ${b.real_billed_calls || 0}`;
      }
      if ($("usage-cache-hit")) {
        $("usage-cache-hit").textContent = `${fmtPct(b.overall_cache_hit_rate_pct)} / ${fmtPct(b.real_cache_hit_rate_pct)}`;
      }
      const meta = UI.getSessionMeta(state.activeSessionId);
      if (typeof b.real_cache_hit_rate_pct === "number" && !Number.isNaN(b.real_cache_hit_rate_pct)) {
        meta.cacheHitRatePct = b.real_cache_hit_rate_pct;
      } else if (typeof b.overall_cache_hit_rate_pct === "number" && !Number.isNaN(b.overall_cache_hit_rate_pct)) {
        meta.cacheHitRatePct = b.overall_cache_hit_rate_pct;
      } else if (calls.length) {
        const last = calls[calls.length - 1];
        if (last && Number(last.input_tokens || 0) > 0) {
          meta.cacheHitRatePct =
            (Number(last.cached_input_tokens || 0) / Number(last.input_tokens)) * 100;
        }
      }
      UI.renderSessions();
      if ($("usage-in-cached")) {
        $("usage-in-cached").textContent = `${b.total_input_tokens || 0} / ${b.total_cached_input_tokens || 0}`;
      }
      if ($("usage-out-reason")) {
        $("usage-out-reason").textContent = `${b.total_output_tokens || 0} / ${b.total_reasoning_tokens || 0}`;
      }

      if (byModelBox) {
        byModelBox.replaceChildren();
        const byModel = Array.isArray(b.by_model) ? b.by_model : [];
        if (!byModel.length) {
          byModelBox.appendChild(el("div", { className: "empty-hint", text: "暂无模型调用记录。" }));
        } else {
          for (const m of byModel) {
            byModelBox.appendChild(
              el("div", { className: "audit-row" }, [
                el("span", { className: "mono truncate", text: `${m.model_id} (${m.calls}x)` }),
                el("span", {
                  className: "mono",
                  text: `in:${m.input_tokens || 0} cached:${m.cached_input_tokens || 0} out:${m.output_tokens || 0}`,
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
            byPurposeBox.appendChild(
              el("div", { className: "audit-row" }, [
                el("span", { className: "mono truncate", text: `${p.purpose} (${p.calls}x)` }),
                el("span", {
                  className: "mono",
                  text: `in:${p.input_tokens || 0} out:${p.output_tokens || 0} rsn:${p.reasoning_tokens || 0}`,
                }),
              ])
            );
          }
        }
      }

      renderUsageFilterBar(calls);
      renderUsageCallsList();
    } catch (err) {
      if (callsBox) {
        callsBox.replaceChildren(
          el("div", { className: "empty-hint", text: `加载用量失败: ${err.message}` })
        );
      }
    }
  }

  async function refreshCheckpoints() {
    if (!state.activeSessionId) return;
    const list = $("checkpoints-list");
    if (!list) return;
    try {
      const items = await API.listCheckpoints(state.activeSessionId);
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
          try {
            const res = await API.rewindSession(state.activeSessionId, {
              checkpoint_id: cp.checkpoint_id,
              preview: true,
            });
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
          if ($("fork-target-turn")) $("fork-target-turn").value = String(cp.turn_index ?? 0);
          if ($("fork-new-session-id") && !$("fork-new-session-id").value.trim()) {
            $("fork-new-session-id").value = `${state.activeSessionId}-fork-t${cp.turn_index ?? 0}`;
          }
          showToast(`已填入分叉轮次 #${cp.turn_index ?? 0}`);
        });

        list.appendChild(
          el("article", { className: "checkpoint-card" }, [
            el("div", { className: "card-head-inline" }, [
              el("span", { className: "mono truncate", text: `Turn #${cp.turn_index} · ${cp.label || cp.checkpoint_id}` }),
              el("span", { className: "badge badge-subtle", text: `${filesCount} files` }),
            ]),
            el("div", { className: "ext-desc mono", text: `id=${cp.checkpoint_id}` }),
            el("div", { className: "ext-actions" }, [forkHereBtn, previewBtn]),
          ])
        );
      }
    } catch (err) {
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
