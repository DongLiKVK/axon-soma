(() => {
  "use strict";

  const API = window.SomaAPI;
  const CLIENT_ID = "soma-desktop-ui";

  const state = {
    meta: null,
    sessions: [],
    activeSessionId: null,
    activeDetail: null,
    viewMode: "studio",
    composerTab: "turn",
    sse: null,
    lastAuditJson: "",
    feedItems: [],
    engineTimer: null,
    toastTimer: null,
  };

  function el(tag, attrs, children) {
    const node = document.createElement(tag);
    if (attrs) {
      for (const [k, v] of Object.entries(attrs)) {
        if (k === "className") node.className = v;
        else if (k === "text") node.textContent = String(v);
        else if (k.startsWith("data-")) node.setAttribute(k, String(v));
        else node[k] = v;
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
    bar.textContent = msg;
    bar.style.color = isError ? "var(--rose)" : "var(--cyan)";
    clearTimeout(state.toastTimer);
    state.toastTimer = setTimeout(() => {
      if (bar.textContent === msg) bar.textContent = "";
    }, 4500);
  }

  function appendFeed(kind, title, body, metaItems) {
    state.feedItems.push({ kind, title, body, metaItems: metaItems || [], time: nowTime() });
    if (state.feedItems.length > 250) state.feedItems.shift();
    renderFeedItem(state.feedItems[state.feedItems.length - 1]);
  }

  function renderFeedItem(item) {
    const stream = $("event-stream");
    const metaNodes = item.metaItems.map((m) => el("span", { text: m }));
    const card = el("article", { className: `feed-card kind-${item.kind}` }, [
      el("div", { className: "feed-head" }, [
        el("span", { className: "feed-title", text: item.title }),
        el("span", { className: "feed-time", text: item.time }),
      ]),
      el("div", { className: "feed-body", text: item.body }),
      metaNodes.length ? el("div", { className: "feed-meta" }, metaNodes) : null,
    ]);
    stream.appendChild(card);
    stream.scrollTop = stream.scrollHeight;
  }

  function resetFeed(detail) {
    state.feedItems = [];
    $("event-stream").replaceChildren();
    if (!detail) return;
    appendFeed(
      "system",
      "SESSION READY",
      `Connected to session '${detail.summary.session_id}' (${detail.summary.model_id} · ${detail.summary.provider_id}).`,
      [`mode=${detail.summary.mode}`, `seq=${detail.summary.last_seq}`, `turns=${detail.summary.turn_count}`]
    );
    const records = Array.isArray(detail.records) ? detail.records : [];
    for (const rec of records.slice(-20)) {
      const ev = rec.event || {};
      if (ev.type === "turn_appended") {
        const segText = (ev.segments || []).map((s) => `[${s.kind}] ${s.content}`).join("\n");
        appendFeed("turn", `SEQ ${rec.seq} · TURN #${ev.turn_index}`, segText, [
          `sha256=${shortHash(rec.record_sha256)}`,
        ]);
      } else if (ev.type === "watermark_confirmed" && ev.watermark) {
        appendFeed(
          "plan",
          `SEQ ${rec.seq} · WATERMARK`,
          `Confirmed watermark at turn #${ev.watermark.turn_index}`,
          [`prefix=${shortHash(ev.watermark.prefix_sha256)}`]
        );
      }
    }
  }

  function applyViewMode(mode, silent) {
    const normalized = mode === "geek_tui" ? "geek_tui" : "studio";
    state.viewMode = normalized;
    document.documentElement.setAttribute("data-mode", normalized);
    $("btn-mode-studio").classList.toggle("is-active", normalized === "studio");
    $("btn-mode-geek").classList.toggle("is-active", normalized === "geek_tui");
    $("ribbon-view-mode").textContent = mode;
    $("status-mode-badge").textContent = `[${normalized.toUpperCase()}]`;
    if (!silent) {
      if (normalized === "geek_tui") $("geek-input").focus();
      else $("studio-input").focus();
    }
  }

  async function switchViewModeRemote(targetMode) {
    if (!state.activeSessionId) {
      applyViewMode(targetMode, false);
      return;
    }
    try {
      const summary = await API.switchViewMode(state.activeSessionId, targetMode);
      applyViewMode(summary.view_mode, false);
      await refreshSessions();
      showToast(`已切换至 ${summary.view_mode}`);
    } catch (err) {
      showToast(`切换失败: ${err.message}`, true);
    }
  }

  function renderSessions() {
    const list = $("session-list");
    list.replaceChildren();
    if (!state.sessions.length) {
      list.appendChild(el("div", { className: "empty-hint", text: "暂无会话" }));
      return;
    }
    for (const s of state.sessions) {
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
      btn.addEventListener("click", () => selectSession(s.session_id));
      list.appendChild(btn);
    }
  }

  function renderHeaderAndRibbon(detail) {
    if (!detail) return;
    const s = detail.summary;
    $("pill-session-id").textContent = s.session_id;
    $("pill-model-id").textContent = s.model_id;
    $("pill-session-mode").textContent = s.mode;
    $("geek-prompt-prefix").textContent = `axon-soma [${s.session_id}] >`;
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

  function connectSse(sessionId) {
    if (state.sse) {
      state.sse.close();
      state.sse = null;
    }
    setSseIndicator("warn", "SSE…");
    state.sse = API.connectSessionEvents(sessionId, {
      onOpen: () => setSseIndicator("ok", "SSE Live"),
      onError: () => setSseIndicator("err", "SSE Retry"),
      onEvent: handleBridgeEvent,
    });
  }

  function setSseIndicator(level, label) {
    const dot = $("sse-dot");
    dot.className = `status-dot is-${level}`;
    $("sse-label").textContent = label;
  }

  function handleBridgeEvent(ev) {
    if (!ev || !ev.type) return;
    switch (ev.type) {
      case "view_mode_switched": {
        if (ev.view_mode === "studio" || ev.view_mode === "geek_tui") {
          applyViewMode(ev.view_mode, true);
        } else {
          $("ribbon-view-mode").textContent = ev.view_mode;
        }
        appendFeed("system", "VIEW MODE SWITCHED", `Session switched to ${ev.view_mode}.`, [
          `session=${ev.session_id}`,
        ]);
        refreshSessions();
        break;
      }
      case "client_attached":
        appendFeed("system", "CLIENT ATTACHED", `${ev.client.client_id} (${ev.client.surface})`);
        refreshActiveDetail();
        break;
      case "client_detached":
        appendFeed("system", "CLIENT DETACHED", ev.client_id);
        refreshActiveDetail();
        break;
      case "prompt_planned":
        appendFeed(
          "plan",
          `PROMPT PLAN · TURN #${ev.turn_index}`,
          `Prefix SHA-256: ${ev.prefix_sha256}`,
          [
            `bytes=${ev.prefix_bytes}`,
            `compacted=${ev.compacted}`,
            `folded=${ev.folded_segments}`,
          ]
        );
        if (ev.compacted) {
          $("ribbon-live-cut").textContent = `Compacted (${ev.folded_segments})`;
        }
        break;
      case "turn_completed":
        appendFeed("turn", `TURN COMPLETED #${ev.turn_index}`, ev.output_text || "(empty)", [
          `provenance=${ev.usage ? ev.usage.provenance : "unknown"}`,
        ]);
        refreshActiveDetail();
        break;
      case "turn_failed":
        appendFeed("error", `TURN FAILED #${ev.turn_index}`, ev.error || "unknown error");
        break;
      case "engine_dispatched":
        appendFeed(
          "dispatch",
          `4771 DISPATCHED · ${ev.job_id}`,
          `role=${ev.role} · max_cost_tier=${ev.max_cost_tier}`,
          [`session=${ev.session_id}`]
        );
        refreshEngine();
        break;
      case "session_created":
        refreshSessions();
        break;
      default:
        break;
    }
  }

  async function refreshSessions() {
    state.sessions = await API.listSessions();
    renderSessions();
  }

  async function refreshActiveDetail() {
    if (!state.activeSessionId) return;
    try {
      const detail = await API.resumeSession(state.activeSessionId);
      state.activeDetail = detail;
      renderHeaderAndRibbon(detail);
    } catch {
      // Keep last known UI state on transient error.
    }
  }

  async function selectSession(sessionId) {
    state.activeSessionId = sessionId;
    const detail = await API.attachClient(sessionId, {
      client_id: CLIENT_ID,
      surface: state.viewMode,
      attached_at_ms: Date.now(),
      switch_view_mode: false,
    });
    state.activeDetail = detail;
    renderHeaderAndRibbon(detail);
    resetFeed(detail);
    if (detail.summary.view_mode === "studio" || detail.summary.view_mode === "geek_tui") {
      applyViewMode(detail.summary.view_mode, true);
    }
    await refreshSessions();
    connectSse(sessionId);
  }

  async function refreshEngine() {
    try {
      const status = await API.getEngineStatus();
      $("engine-dot").className = `status-dot ${status.ok ? "is-ok" : "is-warn"}`;
      $("engine-label").textContent = status.ok
        ? `4771 · PID ${status.pid}`
        : "4771 · Degraded";
      $("eng-mode-pid").textContent = `${status.mode || "daemon"} · ${status.pid || 0}`;
      $("eng-writer").textContent = status.writerEnabled ? "enabled" : "disabled";
      $("eng-ro-idle").textContent = String(status.freeReadonlyIdle ?? 0);
      $("eng-wr-idle").textContent = String(status.freeWriterIdle ?? 0);
      $("eng-running").textContent = String(status.runningJobs ?? 0);
      $("eng-queued").textContent = String(status.queuedJobs ?? 0);
    } catch {
      $("engine-dot").className = "status-dot is-err";
      $("engine-label").textContent = "4771 · Offline";
      $("eng-mode-pid").textContent = "offline";
      $("eng-writer").textContent = "—";
    }

    try {
      const jobsPayload = await API.getEngineJobs();
      const jobs = Array.isArray(jobsPayload)
        ? jobsPayload
        : [
            ...(Array.isArray(jobsPayload && jobsPayload.active) ? jobsPayload.active : []),
            ...(Array.isArray(jobsPayload && jobsPayload.recent) ? jobsPayload.recent : []),
            ...(Array.isArray(jobsPayload && jobsPayload.jobs) ? jobsPayload.jobs : []),
          ];
      const container = $("engine-jobs-list");
      container.replaceChildren();
      if (!jobs.length) {
        container.appendChild(el("div", { className: "empty-hint", text: "当前无近期任务。" }));
        return;
      }
      for (const j of jobs.slice(0, 6)) {
        const id = j.jobId || j.job_id || j.id || "job";
        const st = j.status || j.state || "unknown";
        const badgeClass =
          st === "completed"
            ? "badge-emerald"
            : st === "failed"
              ? "badge-rose"
              : st === "running"
                ? "badge-cyan"
                : "badge-subtle";
        container.appendChild(
          el("div", { className: "job-item" }, [
            el("span", { className: "mono", text: id.slice(0, 18) }),
            el("span", { className: `badge ${badgeClass}`, text: st }),
          ])
        );
      }
    } catch {
      $("engine-jobs-list").replaceChildren(
        el("div", { className: "empty-hint", text: "无法读取任务列表" })
      );
    }
  }

  async function runDryTurn(content) {
    if (!state.activeSessionId || !content.trim()) return;
    const outcome = await API.submitTurn(state.activeSessionId, {
      content: content.trim(),
      requested_tool_names: [],
      memory_query: null,
      dry_run: true,
      timestamp_ms: Date.now(),
    });
    appendFeed(
      "plan",
      `DRY-RUN PLAN · TURN #${outcome.turn_index}`,
      content.trim(),
      [
        `prefix=${shortHash(outcome.plan.prefix_sha256)}`,
        `compacted=${outcome.compacted}`,
        `recalled=${(outcome.recalled_memory_ids || []).length}`,
        "provenance=dry_run",
      ]
    );
    await refreshActiveDetail();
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
    appendFeed("dispatch", `ENGINE DISPATCH (${role || "readonly"})`, JSON.stringify(res));
    showToast("已向 axon-rs :4771 派发任务");
    await refreshEngine();
  }

  async function runExportAudit() {
    if (!state.activeSessionId) return;
    const audit = await API.exportAudit(state.activeSessionId);
    const p = audit.provenance_audit || {};
    const summary = $("audit-summary");
    summary.replaceChildren(
      el("div", { className: "audit-row" }, [
        el("span", { text: "Records" }),
        el("span", { className: "mono", text: String(audit.record_count) }),
      ]),
      el("div", { className: "audit-row" }, [
        el("span", { text: "Real Provider Receipts" }),
        el("span", { className: "mono accent-emerald", text: String((p.real_provider && p.real_provider.receipt_count) || 0) }),
      ]),
      el("div", { className: "audit-row" }, [
        el("span", { text: "Simulated Mock Receipts" }),
        el("span", { className: "mono accent-amber", text: String((p.simulated_mock && p.simulated_mock.receipt_count) || 0) }),
      ]),
      el("div", { className: "audit-row" }, [
        el("span", { text: "Estimated Unavailable" }),
        el("span", { className: "mono", text: String((p.estimated_unavailable && p.estimated_unavailable.receipt_count) || 0) }),
      ]),
      el("div", { className: "audit-row" }, [
        el("span", { text: "Export SHA-256" }),
        el("span", { className: "mono", text: shortHash(audit.export_sha256) }),
      ])
    );
    state.lastAuditJson = JSON.stringify(audit, null, 2);
    const box = $("audit-json-box");
    box.textContent = state.lastAuditJson;
    box.classList.remove("is-hidden");
    $("btn-copy-audit").classList.remove("is-hidden");
    appendFeed(
      "system",
      "AUDIT EXPORTED",
      `records=${audit.record_count} · sha256=${shortHash(audit.export_sha256)}`
    );
  }

  async function runOpenNativeTui() {
    if (!state.activeSessionId) return;
    try {
      const res = await API.openNativeTui(state.activeSessionId);
      appendFeed(
        "system",
        "NATIVE TUI HANDOFF",
        res.spawned
          ? `Launched native soma-tui: ${res.command_preview}`
          : `Preview (not spawned): ${res.command_preview}`
      );
      showToast(res.spawned ? "已拉起原生 soma-tui 终端" : "已生成 TUI 启动命令");
    } catch (err) {
      appendFeed("error", "OPEN NATIVE TUI FAILED", err.message);
      showToast(`无法打开原生 TUI: ${err.message}`, true);
    }
  }

  async function executeSlashCommand(raw) {
    const trimmed = raw.trim();
    const parts = trimmed.split(/\s+/);
    const cmd = parts[0].toLowerCase();
    const rest = trimmed.slice(cmd.length).trim();

    try {
      switch (cmd) {
        case "/help":
          appendFeed(
            "system",
            "SLASH COMMANDS",
            "/new <id> · /mode <studio|geek_tui|native_tui> · /dispatch <prompt> · /engine · /mem <topic> <text> · /recall <query> · /audit · /tui · /help"
          );
          break;
        case "/engine":
          await refreshEngine();
          appendFeed("system", "ENGINE REFRESHED", $("engine-label").textContent);
          break;
        case "/mode":
          if (!rest) throw new Error("用法: /mode <studio|geek_tui|native_tui>");
          await switchViewModeRemote(rest);
          break;
        case "/tui":
          await runOpenNativeTui();
          break;
        case "/audit":
          await runExportAudit();
          break;
        case "/new":
          if (!rest) throw new Error("用法: /new <session_id>");
          await API.createSession({
            session_id: rest,
            model_id: "axon-default",
            provider_id: "axon-local",
            timestamp_ms: Date.now(),
          });
          await selectSession(rest);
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
          appendFeed("memory", `MEMORY WRITTEN · ${entry.topic}`, entry.content, [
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
          renderRecallHits(hits);
          const body = hits.length
            ? hits.map((h) => `[score:${h.score}] (${h.entry.topic}) ${h.entry.content}`).join("\n")
            : "(no hits)";
          appendFeed("memory", `MEMORY RECALL · ${hits.length} hits`, body);
          break;
        }
        default:
          appendFeed("error", "UNKNOWN COMMAND", `未知命令 ${cmd}，输入 /help 查看列表。`);
      }
    } catch (err) {
      appendFeed("error", `COMMAND ERROR (${cmd})`, err.message);
      showToast(err.message, true);
    }
  }

  function renderRecallHits(hits) {
    const box = $("recall-results");
    box.replaceChildren();
    if (!hits.length) {
      box.appendChild(el("div", { className: "empty-hint", text: "未命中记忆。" }));
      return;
    }
    for (const h of hits) {
      box.appendChild(
        el("div", { className: "recall-hit" }, [
          el("div", { className: "card-head-inline" }, [
            el("strong", { text: h.entry.topic }),
            el("span", { className: "badge badge-violet", text: `score:${h.score} · ${h.entry.provenance.trust_tier}` }),
          ]),
          el("div", { text: h.entry.content }),
        ])
      );
    }
  }

  function bindEvents() {
    $("btn-mode-studio").addEventListener("click", () => switchViewModeRemote("studio"));
    $("btn-mode-geek").addEventListener("click", () => switchViewModeRemote("geek_tui"));
    $("btn-open-tui").addEventListener("click", runOpenNativeTui);
    $("btn-refresh-engine").addEventListener("click", refreshEngine);

    $("btn-toggle-new-session").addEventListener("click", () => {
      $("new-session-form").classList.toggle("is-hidden");
    });
    $("btn-cancel-new-session").addEventListener("click", () => {
      $("new-session-form").classList.add("is-hidden");
    });
    $("new-session-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      try {
        const sid = $("new-session-id").value.trim();
        await API.createSession({
          session_id: sid,
          model_id: $("new-model-id").value.trim(),
          provider_id: $("new-provider-id").value.trim(),
          timestamp_ms: Date.now(),
        });
        $("new-session-id").value = "";
        $("new-session-form").classList.add("is-hidden");
        await selectSession(sid);
        showToast(`已创建会话 ${sid}`);
      } catch (err) {
        showToast(err.message, true);
      }
    });

    document.querySelectorAll("[data-composer-tab]").forEach((btn) => {
      btn.addEventListener("click", () => {
        state.composerTab = btn.dataset.composerTab;
        document.querySelectorAll("[data-composer-tab]").forEach((b) =>
          b.classList.toggle("is-active", b === btn)
        );
        const send = $("btn-studio-send");
        const input = $("studio-input");
        if (state.composerTab === "turn") {
          send.textContent = "执行规划";
          input.placeholder = "输入对话内容（Dry-Run 将生成真实 PromptPlan / 前缀 SHA-256 指纹与水位校验）…";
        } else if (state.composerTab === "dispatch") {
          send.textContent = "派发 4771";
          input.placeholder = "输入要派发给 axon-rs 4771 (free_pool, readonly) 的任务…";
        } else {
          send.textContent = "执行命令";
          input.placeholder = "输入斜杠命令，如 /engine、/audit、/recall <词>、/mode geek_tui…";
        }
      });
    });

    document.querySelectorAll("[data-quick]").forEach((btn) => {
      btn.addEventListener("click", () => executeSlashCommand(btn.dataset.quick));
    });

    $("studio-composer-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      const text = $("studio-input").value;
      if (!text.trim()) return;
      $("studio-input").value = "";
      try {
        if (state.composerTab === "slash" || text.trim().startsWith("/")) {
          await executeSlashCommand(text);
        } else if (state.composerTab === "dispatch") {
          await runDispatch(text, "readonly", null);
        } else {
          await runDryTurn(text);
        }
      } catch (err) {
        appendFeed("error", "SUBMIT FAILED", err.message);
        showToast(err.message, true);
      }
    });

    $("studio-input").addEventListener("keydown", (e) => {
      if (e.key === "Enter" && (e.ctrlKey || e.metaKey)) {
        e.preventDefault();
        $("studio-composer-form").requestSubmit();
      }
    });

    $("geek-prompt-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      const text = $("geek-input").value;
      if (!text.trim()) return;
      $("geek-input").value = "";
      try {
        if (text.trim().startsWith("/")) await executeSlashCommand(text);
        else await runDryTurn(text);
      } catch (err) {
        appendFeed("error", "ERR", err.message);
      }
    });

    document.querySelectorAll("[data-drawer-tab]").forEach((btn) => {
      btn.addEventListener("click", () => {
        const target = btn.dataset.drawerTab;
        document.querySelectorAll("[data-drawer-tab]").forEach((b) =>
          b.classList.toggle("is-active", b === btn)
        );
        document.querySelectorAll(".drawer-pane").forEach((p) =>
          p.classList.toggle("is-active", p.id === `pane-${target}`)
        );
      });
    });

    $("memory-write-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      try {
        const tags = $("mem-tags")
          .value.split(",")
          .map((t) => t.trim())
          .filter(Boolean);
        const entry = await API.writeMemory({
          entry_id: `mem-${Date.now()}`,
          topic: $("mem-topic").value.trim(),
          scope: $("mem-scope").value,
          content: $("mem-content").value.trim(),
          source: "soma-desktop",
          session_id: state.activeSessionId,
          recorded_at_ms: Date.now(),
          trust_tier: $("mem-trust").value,
          verified: true,
          tags,
        });
        $("mem-content").value = "";
        appendFeed("memory", `MEMORY SAVED · ${entry.topic}`, entry.content, [
          `scope=${entry.scope}`,
          `trust=${entry.provenance.trust_tier}`,
        ]);
        showToast("已写入持久化记忆");
      } catch (err) {
        showToast(err.message, true);
      }
    });

    $("memory-recall-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      try {
        const hits = await API.recallMemory({
          query: $("recall-query").value.trim(),
          scope: null,
          tags: [],
          min_trust: null,
          include_superseded: false,
          limit: 8,
          max_total_bytes: null,
        });
        renderRecallHits(hits);
        showToast(`召回 ${hits.length} 条记忆`);
      } catch (err) {
        showToast(err.message, true);
      }
    });

    $("btn-export-audit").addEventListener("click", () =>
      runExportAudit().catch((err) => showToast(err.message, true))
    );

    $("btn-copy-audit").addEventListener("click", async () => {
      if (!state.lastAuditJson) return;
      try {
        await navigator.clipboard.writeText(state.lastAuditJson);
        showToast("已复制审计 JSON");
      } catch {
        showToast("复制失败，请手动选取", true);
      }
    });

    $("inspector-dispatch-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      try {
        await runDispatch(
          $("disp-prompt").value,
          $("disp-role").value,
          $("disp-workspace").value.trim() || null
        );
      } catch (err) {
        $("dispatch-result-box").textContent = err.message;
        showToast(err.message, true);
      }
    });

    window.addEventListener("keydown", (e) => {
      if (e.ctrlKey && e.shiftKey && e.key.toLowerCase() === "t") {
        e.preventDefault();
        switchViewModeRemote(state.viewMode === "studio" ? "geek_tui" : "studio");
      } else if (e.ctrlKey && !e.shiftKey && e.key.toLowerCase() === "k") {
        e.preventDefault();
        if (state.viewMode === "geek_tui") $("geek-input").focus();
        else $("studio-input").focus();
      }
    });
  }

  async function bootstrap() {
    bindEvents();
    try {
      const meta = await API.getMeta();
      state.meta = meta;
      $("brand-meta").textContent = `v${meta.version} · ${meta.license}`;
      $("status-bridge-url").textContent = `bridge: ${meta.bridge_url} (${meta.mode})`;
      $("status-shell-info").textContent = `shell: ${meta.shell_kind}`;
    } catch (err) {
      showToast(`元信息读取失败: ${err.message}`, true);
    }

    try {
      await refreshSessions();
      if (!state.sessions.length) {
        await API.createSession({
          session_id: "default",
          model_id: "axon-default",
          provider_id: "axon-local",
          timestamp_ms: Date.now(),
        });
        await refreshSessions();
      }
      await selectSession(state.sessions[0].session_id);
    } catch (err) {
      appendFeed("error", "BOOTSTRAP FAILED", err.message);
      showToast(`初始化失败: ${err.message}`, true);
    }

    await refreshEngine();
    state.engineTimer = setInterval(refreshEngine, 10000);
  }

  document.addEventListener("DOMContentLoaded", bootstrap);
})();
