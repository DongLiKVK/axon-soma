(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { API, state, $, shortHash, showToast } = UI;

  function connectSse(sessionId) {
    if (state.sse) {
      state.sse.close();
      state.sse = null;
    }
    UI.setSseIndicator("warn", "SSE…");
    state.sse = API.connectSessionEvents(sessionId, {
      onOpen: () => UI.setSseIndicator("ok", "SSE Live"),
      onError: () => UI.setSseIndicator("err", "SSE Retry"),
      onEvent: handleBridgeEvent,
    });
  }

  function handleBridgeEvent(ev) {
    if (!ev || !ev.type) return;
    switch (ev.type) {
      case "view_mode_switched": {
        if (ev.view_mode === "studio" || ev.view_mode === "geek_tui") {
          UI.applyViewMode(ev.view_mode, true);
        } else {
          $("ribbon-view-mode").textContent = ev.view_mode;
        }
        UI.appendFeed("system", "VIEW MODE SWITCHED", `Session switched to ${ev.view_mode}.`, [
          `session=${ev.session_id}`,
        ], false, true);
        UI.refreshSessions();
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
      case "prompt_planned":
        UI.appendFeed(
          "plan",
          `PROMPT PLAN · TURN #${ev.turn_index}`,
          `Prefix SHA-256: ${ev.prefix_sha256}`,
          [
            `bytes=${ev.prefix_bytes}`,
            `compacted=${ev.compacted}`,
            `folded=${ev.folded_segments}`,
          ],
          false,
          true
        );
        if (ev.compacted) {
          $("ribbon-live-cut").textContent = `Compacted (${ev.folded_segments})`;
        }
        break;
      case "prefill_heartbeat":
        UI.showPrefillHeartbeat(ev.elapsed_secs, ev.estimated_context_tokens);
        break;
      case "turn_delta": {
        UI.hidePrefillHeartbeat();
        if (!state.streamingCard || state.streamingCard.turnIndex !== ev.turn_index) {
          const card = UI.appendFeed("turn", `STREAMING · TURN #${ev.turn_index}`, ev.delta || "", ["streaming=true"], false);
          card.classList.add("is-streaming");
          state.streamingCard = { turnIndex: ev.turn_index, card, text: ev.delta || "" };
        } else {
          state.streamingCard.text += ev.delta || "";
          const bodyNode = state.streamingCard.card.querySelector(".feed-body");
          if (bodyNode) bodyNode.textContent = state.streamingCard.text;
          $("event-stream").scrollTop = $("event-stream").scrollHeight;
        }
        break;
      }
      case "turn_completed":
        UI.hidePrefillHeartbeat();
        if (state.streamingCard && state.streamingCard.turnIndex === ev.turn_index) {
          const card = state.streamingCard.card;
          card.classList.remove("is-streaming");
          const titleNode = card.querySelector(".feed-title");
          if (titleNode) titleNode.textContent = `TURN COMPLETED #${ev.turn_index}`;
          const bodyNode = card.querySelector(".feed-body");
          if (bodyNode) {
            if (state.viewMode !== "geek_tui") UI.renderRichText(bodyNode, ev.output_text || "");
            else bodyNode.textContent = ev.output_text || "";
          }
          state.streamingCard = null;
        } else {
          UI.appendFeed("turn", `TURN COMPLETED #${ev.turn_index}`, ev.output_text || "(empty)", [
            `provenance=${ev.usage ? ev.usage.provenance : "unknown"}`,
          ]);
        }
        state.reasoningCard = null;
        state.toolOutputCard = null;
        UI.setTurnRunning(false);
        UI.refreshActiveDetail();
        if ($("pane-tokens") && $("pane-tokens").classList.contains("is-active")) {
          UI.refreshUsageCalls();
        }
        break;
      case "turn_failed":
        UI.hidePrefillHeartbeat();
        if (state.streamingCard && state.streamingCard.turnIndex === ev.turn_index) {
          state.streamingCard.card.classList.remove("is-streaming");
          state.streamingCard = null;
        }
        state.reasoningCard = null;
        state.toolOutputCard = null;
        UI.setTurnRunning(false);
        UI.appendFeed("error", `TURN FAILED #${ev.turn_index}`, ev.error || "unknown error");
        break;
      case "turn_cancelled":
        UI.hidePrefillHeartbeat();
        if (state.streamingCard && state.streamingCard.turnIndex === ev.turn_index) {
          state.streamingCard.card.classList.remove("is-streaming");
          const titleNode = state.streamingCard.card.querySelector(".feed-title");
          if (titleNode) titleNode.textContent = `TURN CANCELLED #${ev.turn_index}`;
          state.streamingCard = null;
        }
        state.reasoningCard = null;
        state.toolOutputCard = null;
        UI.setTurnRunning(false);
        UI.appendFeed(
          "system",
          `已停止生成 · #${ev.turn_index}`,
          ev.reason || "用户已取消",
          [`session=${ev.session_id}`],
          false,
          false
        );
        UI.refreshActiveDetail();
        break;
      case "reasoning_delta": {
        if (!ev.delta) break;
        if (!state.reasoningCard || state.reasoningCard.turnIndex !== ev.turn_index) {
          const card = UI.appendFeed(
            "plan",
            `THINKING · TURN #${ev.turn_index}`,
            ev.delta,
            ["reasoning=true"],
            false,
            true
          );
          state.reasoningCard = { turnIndex: ev.turn_index, card, text: ev.delta };
        } else {
          state.reasoningCard.text += ev.delta;
          const bodyNode = state.reasoningCard.card.querySelector(".feed-body");
          if (bodyNode) bodyNode.textContent = state.reasoningCard.text;
          $("event-stream").scrollTop = $("event-stream").scrollHeight;
        }
        break;
      }
      case "tool_output_delta": {
        if (!ev.chunk) break;
        const key = ev.call_id || ev.tool_name || "tool";
        if (!state.toolOutputCard || state.toolOutputCard.callId !== key) {
          const card = UI.appendFeed(
            "tool",
            `RUNNING · ${ev.tool_name || "tool"}`,
            ev.chunk,
            [`stream=${ev.stream || "stdout"}`, `call=${String(key).slice(0, 14)}`],
            false,
            true
          );
          state.toolOutputCard = { callId: key, card, text: ev.chunk };
        } else {
          state.toolOutputCard.text += ev.chunk;
          const bodyNode = state.toolOutputCard.card.querySelector(".feed-body");
          if (bodyNode) bodyNode.textContent = state.toolOutputCard.text;
          $("event-stream").scrollTop = $("event-stream").scrollHeight;
        }
        break;
      }
      case "tool_call_proposed":
        UI.appendFeed(
          "tool",
          `TOOL PROPOSED · ${ev.tool_name}`,
          ev.arguments_preview || "{}",
          [`mode=${ev.access_mode}`, `call=${ev.call_id.slice(0, 14)}`],
          false,
          true
        );
        break;
      case "approval_requested":
        UI.renderApprovalCard(ev.approval);
        break;
      case "approval_resolved":
        UI.markApprovalResolved(ev.approval_id, ev.approved, ev.reason);
        break;
      case "tool_call_finished": {
        if (state.toolOutputCard && state.toolOutputCard.callId === ev.call_id) {
          state.toolOutputCard = null;
        }
        const meta = [`ok=${ev.ok}`, `call=${ev.call_id.slice(0, 14)}`];
        if (ev.offloaded_handle) {
          meta.push(`offloaded=${ev.offloaded_handle.byte_len}B`);
        }
        let body = ev.output_preview || "(empty)";
        if (ev.unified_diff) {
          body += `\n\`\`\`diff\n${ev.unified_diff}\n\`\`\``;
        }
        const friendlyTitle = ev.ok
          ? `已执行：${ev.tool_name}`
          : `执行失败：${ev.tool_name}`;
        UI.appendFeed(ev.ok ? "tool" : "error", friendlyTitle, body, meta, true, false);
        break;
      }
      case "engine_dispatched":
        UI.appendFeed(
          "dispatch",
          `4771 DISPATCHED · ${ev.job_id}`,
          `role=${ev.role} · max_cost_tier=${ev.max_cost_tier}`,
          [`session=${ev.session_id}`]
        );
        UI.refreshEngine();
        break;
      case "session_created":
        UI.refreshSessions();
        break;
      case "extension_state_changed":
        UI.refreshExtensions();
        UI.refreshToolsOverview();
        if (ev.extension_id && ev.extension_id !== "*") {
          showToast(`扩展 ${ev.extension_id} 状态：${ev.status}`);
        }
        break;
      case "permission_mode_switched":
        UI.appendFeed(
          "system",
          "PERMISSION MODE SWITCHED",
          `Session permission mode switched to ${ev.permission_mode}.`,
          [`session=${ev.session_id}`],
          false,
          true
        );
        showToast(`权限模式已切换：${ev.permission_mode}`);
        UI.refreshActiveDetail();
        break;
      case "subagent_status_updated":
        UI.appendFeed(
          "dispatch",
          `SUBAGENT · ${ev.job_id}`,
          ev.summary ? `${ev.status}: ${ev.summary}` : String(ev.status || "updated"),
          [`session=${ev.session_id}`],
          false,
          true
        );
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
        break;
      case "diff_annotations_updated":
        UI.refreshAnnotations();
        break;
      case "swarm_projected":
        UI.renderSwarmProjection(ev.projection);
        break;
      case "call_usage_recorded":
        if (ev.record) {
          state.usageCallsCache.push(ev.record);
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

  async function runLiveTurn(content) {
    if (!state.activeSessionId || !content.trim()) return;
    if (!state.gateway || !state.gateway.configured) {
      showToast("请先连接模型", true);
      UI.openGatewayDialog();
      return;
    }
    const attachmentIds = state.stagedAttachments.map((a) => a.id);
    const attMeta = attachmentIds.length ? [`attachments=${attachmentIds.length}`] : [];
    UI.appendFeed("user", "你", content.trim(), attMeta, false, false);
    UI.clearStagedAttachments();
    UI.setTurnRunning(true);
    try {
      await API.submitTurn(state.activeSessionId, {
        content: content.trim(),
        requested_tool_names: [],
        memory_query: null,
        dry_run: false,
        stream: true,
        timestamp_ms: Date.now(),
        attachment_ids: attachmentIds,
      });
      await UI.refreshActiveDetail();
    } finally {
      UI.setTurnRunning(false);
    }
  }

  async function runDryTurn(content) {
    if (!state.activeSessionId || !content.trim()) return;
    const attachmentIds = state.stagedAttachments.map((a) => a.id);
    const attMeta = attachmentIds.length ? [`attachments=${attachmentIds.length}`] : [];
    UI.appendFeed("user", "你", content.trim(), attMeta, false, false);
    UI.clearStagedAttachments();
    const outcome = await API.submitTurn(state.activeSessionId, {
      content: content.trim(),
      requested_tool_names: [],
      memory_query: null,
      dry_run: true,
      stream: false,
      timestamp_ms: Date.now(),
      attachment_ids: attachmentIds,
    });
    UI.appendFeed(
      "plan",
      "Axon Soma · 规划预览",
      content.trim(),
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

  async function executeSlashCommand(raw) {
    const trimmed = raw.trim();
    const parts = trimmed.split(/\s+/);
    const cmd = parts[0].toLowerCase();
    const rest = trimmed.slice(cmd.length).trim();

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
          await API.invokeTool(state.activeSessionId, {
            tool_name: "list_files",
            arguments: rest ? { path: rest } : {},
            timestamp_ms: Date.now(),
          });
          break;
        case "/read":
          if (!rest) throw new Error("用法: /read <path>");
          await API.invokeTool(state.activeSessionId, {
            tool_name: "read_file",
            arguments: { path: rest },
            timestamp_ms: Date.now(),
          });
          break;
        case "/grep":
          if (!rest) throw new Error("用法: /grep <query>");
          await API.invokeTool(state.activeSessionId, {
            tool_name: "search_text",
            arguments: { query: rest },
            timestamp_ms: Date.now(),
          });
          break;
        case "/approve": {
          const id = rest || Array.from(state.pendingApprovals.keys())[0];
          if (!id) throw new Error("无待审批项");
          await API.resolveApproval(state.activeSessionId, id, {
            approve: true,
            timestamp_ms: Date.now(),
          });
          break;
        }
        case "/reject": {
          const id = rest || Array.from(state.pendingApprovals.keys())[0];
          if (!id) throw new Error("无待审批项");
          await API.resolveApproval(state.activeSessionId, id, {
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
              ? `${state.gateway.api_format} · ${state.gateway.provider_id} @ ${state.gateway.endpoint_url} (${state.gateway.default_model})`
              : "Not configured. Open the Gateway tab in Studio mode to set endpoint/key.",
            [],
            false
          );
          break;
        case "/live":
          if (!rest) throw new Error("用法: /live <prompt>");
          await runLiveTurn(rest);
          break;
        case "/engine":
          await UI.refreshEngine();
          UI.appendFeed("system", "ENGINE REFRESHED", $("engine-label").textContent);
          break;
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
      }
    } catch (err) {
      UI.appendFeed("error", `COMMAND ERROR (${cmd})`, err.message);
      showToast(err.message, true);
    }
  }

  Object.assign(UI, {
    connectSse,
    handleBridgeEvent,
    runLiveTurn,
    runDryTurn,
    runDispatch,
    executeSlashCommand,
  });
})();
