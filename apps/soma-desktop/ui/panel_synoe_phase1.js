(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { el, $ } = UI;

  const MAX_EVENT_ROWS = 40;
  const PATCH_STAGES = [
    { key: "patch_preview", label: "补丁预览" },
    { key: "applied_in_candidate", label: "已应用" },
    { key: "targeted_check_passed", label: "定向检查" },
    { key: "full_acceptance_passed", label: "完整验收" },
    { key: "pending_delivery", label: "待交付" },
  ];
  const ALLOWED_STAGE_KEYS = new Set(PATCH_STAGES.map((s) => s.key));

  const TASK_STATUS_INFO = {
    pending: { text: "待执行", cls: "badge-subtle", cardCls: "" },
    running: { text: "运行中", cls: "badge-cyan", cardCls: "is-running" },
    paused: { text: "已暂停", cls: "badge-amber", cardCls: "is-paused" },
    stopped: { text: "已停止", cls: "badge-subtle", cardCls: "" },
    blocked: { text: "受阻", cls: "badge-rose", cardCls: "is-blocked" },
    pending_acceptance: {
      text: "待验收",
      cls: "badge-emerald",
      cardCls: "is-pending-acceptance",
    },
    pending_delivery: {
      text: "待交付",
      cls: "badge-emerald",
      cardCls: "is-pending-acceptance",
    },
    completed: { text: "已完成", cls: "badge-emerald", cardCls: "" },
    failed: { text: "失败", cls: "badge-rose", cardCls: "is-blocked" },
  };

  const TAMPER_LABELS = [
    ["deleted_assertion", "删除断言"],
    ["added_ignore", "新增 ignore"],
    ["zero_tests", "零测试运行"],
    ["empty_or_forged_receipt", "空/伪造回执"],
    ["lock_or_referee_modified", "锁/裁判篡改"],
    ["stale_evidence", "过期证据"],
    ["protected_test_failed", "受保护测试失败"],
  ];

  const synoeState = {
    initialized: false,
    dialog: null,
    overview: null,
    acceptance: null,
    events: [],
    lastSeq: 0,
    lastCatchUpCount: 0,
    syncStatus: "idle",
    commandSeq: 0,
    busyTaskIds: new Set(),
    busyRecovery: false,
    lastError: "",
  };

  const refs = {};

  function toast(msg, isError) {
    if (typeof UI.showToast === "function") {
      UI.showToast(msg, isError);
    }
  }

  function clearNode(node) {
    if (!node) return;
    while (node.firstChild) node.removeChild(node.firstChild);
  }

  function fmtTime(ms) {
    if (ms === null || ms === undefined || ms === "") return "—";
    const num = Number(ms);
    if (!Number.isFinite(num) || num <= 0) return "—";
    try {
      return new Date(num).toLocaleString();
    } catch {
      return String(ms);
    }
  }

  function fmtDigest(digest) {
    if (!digest) return "暂无证据摘要";
    const s = String(digest);
    return s.length > 22 ? `${s.slice(0, 12)}…${s.slice(-8)}` : s;
  }

  function fmtOptionalMs(val) {
    if (val === null || val === undefined || Number.isNaN(Number(val))) {
      return "待测";
    }
    return `${Number(val).toFixed(1)} ms`;
  }

  function nextCommandId(taskId, action) {
    synoeState.commandSeq += 1;
    const slug = String(taskId || "task")
      .replace(/[^a-zA-Z0-9_-]/g, "-")
      .slice(0, 24);
    return `ui-${slug}-${action}-${Date.now()}-${synoeState.commandSeq}`;
  }

  function taskStatusInfo(status) {
    return (
      TASK_STATUS_INFO[String(status || "pending")] || {
        text: String(status || "未知"),
        cls: "badge-subtle",
        cardCls: "",
      }
    );
  }

  function stageIndex(stage) {
    const key = String(stage || "");
    if (!ALLOWED_STAGE_KEYS.has(key)) return -1;
    return PATCH_STAGES.findIndex((s) => s.key === key);
  }

  function computeTaskDepths(tasks) {
    const byId = new Map();
    for (const t of tasks) byId.set(t.task_id, t);
    const memo = new Map();
    const visiting = new Set();

    function depthOf(id) {
      if (memo.has(id)) return memo.get(id);
      if (visiting.has(id)) return 0;
      visiting.add(id);
      const task = byId.get(id);
      let maxDep = -1;
      if (task && Array.isArray(task.depends_on)) {
        for (const dep of task.depends_on) {
          if (byId.has(dep)) {
            maxDep = Math.max(maxDep, depthOf(dep));
          }
        }
      }
      visiting.delete(id);
      const d = maxDep + 1;
      memo.set(id, d);
      return d;
    }

    for (const t of tasks) depthOf(t.task_id);
    return memo;
  }

  function setError(msg) {
    synoeState.lastError = msg ? String(msg) : "";
    if (!refs.errorBar) return;
    if (!synoeState.lastError) {
      refs.errorBar.textContent = "";
      refs.errorBar.classList.add("is-hidden");
      return;
    }
    refs.errorBar.textContent = synoeState.lastError;
    refs.errorBar.classList.remove("is-hidden");
  }

  function renderSyncPill() {
    if (!refs.syncPill || !refs.syncLabel) return;
    refs.syncPill.classList.remove("is-synced", "is-catching-up", "is-disconnected");
    if (synoeState.syncStatus === "synced") {
      refs.syncPill.classList.add("is-synced");
      refs.syncLabel.textContent = `已同步 · seq ${synoeState.lastSeq}`;
    } else if (synoeState.syncStatus === "catching_up") {
      refs.syncPill.classList.add("is-catching-up");
      refs.syncLabel.textContent = `补读中 · since ${synoeState.lastSeq}`;
    } else if (synoeState.syncStatus === "disconnected") {
      refs.syncPill.classList.add("is-disconnected");
      refs.syncLabel.textContent = `断连待补读 · seq ${synoeState.lastSeq}`;
    } else {
      refs.syncLabel.textContent = `seq ${synoeState.lastSeq}`;
    }
  }

  function renderRecoveryBanner(recovery) {
    clearNode(refs.recoveryBanner);
    if (!recovery) {
      refs.recoveryBanner.classList.add("is-hidden");
      return;
    }
    refs.recoveryBanner.classList.remove("is-hidden", "is-confirmed", "is-conflict");

    const needsConfirm = Boolean(recovery.needs_confirmation);
    const pendingIntents = Number(recovery.pending_write_intents || 0);
    const autoResumed = Boolean(recovery.auto_resumed);
    if (!needsConfirm) {
      refs.recoveryBanner.classList.add("is-confirmed");
    }

    const titleText = needsConfirm
      ? "重开写核验待确认（禁止自动恢复）"
      : "重开写核验已确认";
    const statusBadge = needsConfirm
      ? el("span", { className: "badge badge-amber", text: "待确认恢复" })
      : el("span", { className: "badge badge-emerald", text: "已确认" });

    const head = el("div", { className: "synoe-recovery-head" }, [
      el("h3", { className: "synoe-recovery-title", text: titleText }),
      statusBadge,
    ]);

    const descParts = [
      `待核验写意图: ${pendingIntents}`,
      `自动恢复: ${autoResumed ? "是" : "否"}`,
    ];
    if (recovery.confirmed_by) {
      descParts.push(`确认人: ${recovery.confirmed_by}`);
    }
    if (recovery.confirmed_at_ms) {
      descParts.push(`确认时间: ${fmtTime(recovery.confirmed_at_ms)}`);
    }
    if (recovery.note) {
      descParts.push(`说明: ${recovery.note}`);
    }

    refs.recoveryBanner.appendChild(head);
    refs.recoveryBanner.appendChild(
      el("p", { className: "synoe-recovery-desc", text: descParts.join(" · ") })
    );

    if (Array.isArray(recovery.findings) && recovery.findings.length > 0) {
      const list = el("div", { className: "synoe-recovery-findings" });
      for (const f of recovery.findings) {
        list.appendChild(
          el("div", { className: "synoe-finding-row" }, [
            el("span", {
              className: "mono",
              text: `${f.intent_id || "intent"} · ${f.target_path || "—"}`,
            }),
            el("span", {
              className: "badge badge-amber",
              text: String(f.classification || "pending"),
            }),
          ])
        );
      }
      refs.recoveryBanner.appendChild(list);
    }

    if (needsConfirm) {
      const whoInput = el("input", {
        type: "text",
        id: "synoe-recovery-confirmed-by",
        className: "synoe-recovery-input",
        value: "desktop-operator",
        placeholder: "确认人标识",
        "aria-label": "确认人标识",
      });
      const noteInput = el("input", {
        type: "text",
        id: "synoe-recovery-note",
        className: "synoe-recovery-input",
        placeholder: "核验备注（可选）",
        "aria-label": "核验备注",
      });
      const confirmBtn = el("button", {
        type: "button",
        id: "btn-synoe-confirm-recovery",
        className: "btn btn-primary btn-xs",
        text: synoeState.busyRecovery ? "确认中…" : "确认恢复",
        disabled: synoeState.busyRecovery,
      });
      confirmBtn.addEventListener("click", async () => {
        const confirmedBy = whoInput.value.trim();
        if (!confirmedBy) {
          toast("请填写确认人标识", true);
          return;
        }
        synoeState.busyRecovery = true;
        confirmBtn.disabled = true;
        try {
          const payload = { confirmed_by: confirmedBy };
          const noteVal = noteInput.value.trim();
          if (noteVal) payload.note = noteVal;
          const res = await window.SomaAPI.confirmSynoeRecovery(payload);
          toast(`已确认重开恢复（${res.recovery ? res.recovery.confirmed_by : confirmedBy}）`);
          await refreshSynoePhase1();
        } catch (err) {
          setError(`确认恢复失败: ${err.message}`);
          toast(`确认恢复失败: ${err.message}`, true);
        } finally {
          synoeState.busyRecovery = false;
          confirmBtn.disabled = false;
        }
      });

      refs.recoveryBanner.appendChild(
        el("div", { className: "synoe-recovery-actions" }, [
          whoInput,
          noteInput,
          confirmBtn,
        ])
      );
    }
  }

  function renderKpis(overview, acceptance) {
    clearNode(refs.kpiStrip);
    const summary = (overview && overview.concurrent_summary) || {};
    const vStats = (acceptance && acceptance.verifier_stats) || {};
    const total = Number(summary.total || 0);
    const running = Number(summary.running || 0);
    const blocked = Number(summary.blocked || 0);
    const paused = Number(summary.paused || 0);
    const stopped = Number(summary.stopped || 0);
    const pendingAcc = Number(summary.pending_acceptance || 0);
    const pendingDel = Number(summary.pending_delivery || 0);
    const rejected = Number(vStats.rejected_count || 0);
    const accepted = Number(vStats.accepted_count || 0);
    const conflicts = Number((acceptance && acceptance.integration_conflicts) || 0);

    const cards = [
      {
        label: "并发进度",
        value: `${running} / ${total}`,
        sub: `暂停 ${paused} · 停止 ${stopped}`,
      },
      {
        label: "受阻项",
        value: String(blocked),
        sub: blocked > 0 ? "见下方精确原因" : "无阻塞",
      },
      {
        label: "待验收",
        value: String(pendingAcc),
        sub: `待交付 ${pendingDel}`,
      },
      {
        label: "篡改拦截",
        value: String(rejected),
        sub: `通过 ${accepted} · 冲突 ${conflicts}`,
      },
      {
        label: "事件游标",
        value: `seq ${synoeState.lastSeq}`,
        sub: `最近补读 ${synoeState.lastCatchUpCount} 条`,
      },
    ];

    for (const c of cards) {
      refs.kpiStrip.appendChild(
        el("div", { className: "synoe-kpi-card" }, [
          el("span", { className: "synoe-kpi-label", text: c.label }),
          el("span", { className: "synoe-kpi-value", text: c.value }),
          el("span", { className: "synoe-kpi-sub", text: c.sub }),
        ])
      );
    }
  }

  async function sendTaskControl(task, action) {
    if (!task || !task.task_id) return;
    if (synoeState.busyTaskIds.has(task.task_id)) return;
    synoeState.busyTaskIds.add(task.task_id);
    renderTasks(synoeState.overview);

    const commandId = nextCommandId(task.task_id, action);
    const generation = Math.max(
      Number((synoeState.overview && synoeState.overview.generation) || 1),
      Number(task.generation || 1)
    );
    try {
      const res = await window.SomaAPI.controlSynoeTask(task.task_id, {
        action,
        command_id: commandId,
        generation,
      });
      const stopNote = res.stop_confirmed_at_ms
        ? ` · 停止确认 ${fmtTime(res.stop_confirmed_at_ms)}`
        : "";
      toast(
        `${task.task_id} [${action}] gen=${res.generation} (${res.idempotency})${stopNote}`
      );
      setError("");
      await refreshSynoePhase1();
    } catch (err) {
      setError(`控制指令失败 (${task.task_id}/${action}): ${err.message}`);
      toast(`控制指令失败: ${err.message}`, true);
    } finally {
      synoeState.busyTaskIds.delete(task.task_id);
      renderTasks(synoeState.overview);
    }
  }

  function renderTasks(overview) {
    clearNode(refs.dagList);
    clearNode(refs.blockedList);

    const tasks = Array.isArray(overview && overview.tasks) ? overview.tasks : [];
    refs.dagMeta.textContent = `共 ${tasks.length} 项 · gen ${overview ? overview.generation : "—"}`;

    if (tasks.length === 0) {
      refs.progressBar.value = 0;
      refs.progressLabel.textContent = "平均进度: 0%";
      refs.dagList.appendChild(
        el("div", { className: "empty-hint", text: "暂无 DAG 任务。" })
      );
      refs.blockedList.appendChild(
        el("div", { className: "empty-hint", text: "暂无受阻项。" })
      );
      refs.blockedMeta.textContent = "0 项";
      return;
    }

    const avgPct = Math.round(
      tasks.reduce((sum, t) => sum + Math.max(0, Math.min(100, Number(t.progress_pct || 0))), 0) /
        tasks.length
    );
    refs.progressLabel.textContent = `并发平均进度: ${avgPct}%`;
    refs.progressBar.value = avgPct;

    const depths = computeTaskDepths(tasks);
    const ordered = tasks.slice().sort((a, b) => {
      const da = depths.get(a.task_id) || 0;
      const db = depths.get(b.task_id) || 0;
      if (da !== db) return da - db;
      return String(a.task_id).localeCompare(String(b.task_id));
    });

    const blockedTasks = [];
    for (const task of ordered) {
      const info = taskStatusInfo(task.status);
      const depth = depths.get(task.task_id) || 0;
      const busy = synoeState.busyTaskIds.has(task.task_id);
      const isBlocked = task.status === "blocked" || Boolean(task.blocked_reason);
      if (isBlocked) blockedTasks.push(task);

      const metaParts = [
        `gen ${task.generation}`,
        `进度 ${Number(task.progress_pct || 0)}%`,
      ];
      if (task.writer_slot) metaParts.push(`写者槽 ${task.writer_slot}`);
      if (task.patch_id) metaParts.push(`补丁 ${task.patch_id}`);
      if (task.stop_confirmed_at_ms) {
        metaParts.push(`停止确认 ${fmtTime(task.stop_confirmed_at_ms)}`);
      }

      const depsRow = el("div", { className: "synoe-deps-row" });
      if (Array.isArray(task.depends_on) && task.depends_on.length > 0) {
        depsRow.appendChild(document.createTextNode("依赖: "));
        for (const dep of task.depends_on) {
          depsRow.appendChild(el("span", { className: "synoe-dep-chip", text: dep }));
        }
      } else {
        depsRow.appendChild(document.createTextNode("依赖: 无前置任务"));
      }

      const st = String(task.status || "").toLowerCase();
      const isTerminal = st === "completed" || st === "failed" || st === "stopped";
      const canPause =
        !busy &&
        !isTerminal &&
        (st === "running" ||
          st === "blocked" ||
          st === "pending_acceptance" ||
          st === "pending_delivery");
      const canStop = !busy && !isTerminal;
      const canResume =
        !busy && !isTerminal && (st === "paused" || st === "pending" || st === "blocked");
      const disabledTip = isTerminal ? "终态任务不可操作" : busy ? "操作执行中" : "当前状态不支持此操作";

      const pauseBtn = el("button", {
        type: "button",
        className: "btn btn-secondary btn-xs",
        text: "暂停",
        disabled: !canPause,
        title: canPause ? "" : disabledTip,
      });
      pauseBtn.addEventListener("click", () => {
        if (canPause) sendTaskControl(task, "pause");
      });

      const stopBtn = el("button", {
        type: "button",
        className: "btn btn-ghost btn-xs",
        text: "停止",
        disabled: !canStop,
        title: canStop ? "" : disabledTip,
      });
      stopBtn.addEventListener("click", () => {
        if (canStop) sendTaskControl(task, "stop");
      });

      const resumeBtn = el("button", {
        type: "button",
        className: "btn btn-primary btn-xs",
        text: "恢复",
        disabled: !canResume,
        title: canResume ? "" : disabledTip,
      });
      resumeBtn.addEventListener("click", () => {
        if (canResume) sendTaskControl(task, "resume");
      });

      const cardChildren = [
        el("div", { className: "synoe-task-top" }, [
          el("div", { className: "synoe-task-id-group" }, [
            el("span", { className: "synoe-depth-chip", text: `L${depth}` }),
            el("span", { className: "synoe-task-title", text: task.title || task.task_id }),
          ]),
          el("span", { className: `badge ${info.cls}`, text: info.text }),
        ]),
        el("div", { className: "synoe-task-meta", text: `${task.task_id} · ${metaParts.join(" · ")}` }),
        depsRow,
      ];

      if (task.blocked_reason) {
        cardChildren.push(
          el("div", {
            className: "synoe-block-reason",
            text: `阻塞原因: ${task.blocked_reason}`,
          })
        );
      }

      cardChildren.push(
        el("div", { className: "synoe-task-actions" }, [pauseBtn, stopBtn, resumeBtn])
      );

      refs.dagList.appendChild(
        el("article", { className: `synoe-task-card ${info.cardCls}`.trim(), "data-task-id": task.task_id }, cardChildren)
      );
    }

    refs.blockedMeta.textContent = `${blockedTasks.length} 项`;
    if (blockedTasks.length === 0) {
      refs.blockedList.appendChild(
        el("div", { className: "empty-hint", text: "当前无受阻任务。" })
      );
    } else {
      for (const bt of blockedTasks) {
        refs.blockedList.appendChild(
          el("div", { className: "synoe-task-card is-blocked" }, [
            el("div", { className: "synoe-task-top" }, [
              el("span", { className: "synoe-task-title", text: `${bt.title || bt.task_id}` }),
              el("span", { className: "badge badge-rose", text: "受阻" }),
            ]),
            el("div", { className: "synoe-task-meta", text: bt.task_id }),
            el("div", {
              className: "synoe-block-reason",
              text: bt.blocked_reason || "等待前置依赖解除",
            }),
          ])
        );
      }
    }
  }

  function renderPendingAcceptance(overview) {
    clearNode(refs.pendingAcceptanceList);
    const items = Array.isArray(overview && overview.pending_acceptance)
      ? overview.pending_acceptance
      : [];
    refs.pendingAcceptanceMeta.textContent = `${items.length} 项`;
    if (items.length === 0) {
      refs.pendingAcceptanceList.appendChild(
        el("div", { className: "empty-hint", text: "当前无待验收条目。" })
      );
      return;
    }
    for (const item of items) {
      refs.pendingAcceptanceList.appendChild(
        el("div", { className: "synoe-task-card is-pending-acceptance" }, [
          el("div", { className: "synoe-task-top" }, [
            el("span", { className: "synoe-task-title", text: item.title || item.patch_id }),
            el("span", {
              className: "badge badge-emerald",
              text: item.stage_label || "待验收",
            }),
          ]),
          el("div", {
            className: "synoe-task-meta",
            text: `${item.patch_id} · 任务 ${item.task_id}`,
          }),
          el("div", {
            className: "synoe-digest-line",
            title: item.evidence_digest || "",
            text: `证据摘要: ${fmtDigest(item.evidence_digest)}`,
          }),
        ])
      );
    }
  }

  function renderPatches(overview) {
    clearNode(refs.patchesList);
    const patches = Array.isArray(overview && overview.patches) ? overview.patches : [];
    refs.patchesMeta.textContent = `${patches.length} 个候选补丁`;

    if (patches.length === 0) {
      refs.patchesList.appendChild(
        el("div", { className: "empty-hint", text: "暂无候选补丁。" })
      );
      return;
    }

    for (const patch of patches) {
      const idx = stageIndex(patch.stage);
      const safeLabel = idx >= 0 ? PATCH_STAGES[idx].label : "未知阶段";
      const rail = el("div", { className: "synoe-stage-rail" });
      for (let i = 0; i < PATCH_STAGES.length; i += 1) {
        const s = PATCH_STAGES[i];
        let cls = "synoe-stage-step";
        if (idx >= 0 && i < idx) cls += " is-reached";
        else if (idx >= 0 && i === idx) cls += " is-current";
        rail.appendChild(el("span", { className: cls, text: s.label }));
      }

      const cardChildren = [
        el("div", { className: "synoe-task-top" }, [
          el("span", { className: "synoe-task-title", text: patch.title || patch.patch_id }),
          el("span", { className: "badge badge-cyan", text: safeLabel }),
        ]),
        el("div", {
          className: "synoe-task-meta",
          text: `${patch.patch_id} · ${patch.task_id} · 通过 ${Number(patch.tests_passed || 0)} / 失败 ${Number(patch.tests_failed || 0)} / 跳过 ${Number(patch.tests_ignored || 0)}`,
        }),
        rail,
        el("div", {
          className: "synoe-digest-line",
          title: patch.evidence_digest || "",
          text: `证据摘要: ${fmtDigest(patch.evidence_digest)} · 隔离工作树: ${patch.candidate_worktree || "—"}`,
        }),
      ];

      if (patch.unified_diff_preview) {
        cardChildren.push(
          el("details", { className: "ws-fold-details" }, [
            el("summary", { text: "查看补丁差异预览" }),
            el("pre", { className: "code-box", text: patch.unified_diff_preview }),
          ])
        );
      }

      refs.patchesList.appendChild(el("article", { className: "synoe-patch-card" }, cardChildren));
    }
  }

  function renderAcceptance(overview, acceptance) {
    clearNode(refs.acceptanceBox);
    if (!acceptance) {
      refs.acceptanceMeta.textContent = "未加载";
      refs.acceptanceBox.appendChild(
        el("div", { className: "empty-hint", text: "尚未获取只读验收摘要。" })
      );
      return;
    }

    refs.acceptanceMeta.textContent = `契约 ${acceptance.contract_version || "V1.1.2"} · 只读`;
    const vStats = acceptance.verifier_stats || {};
    const tamper = vStats.tamper_rejections || {};

    const tamperGrid = el("div", { className: "synoe-kv-grid" });
    for (const [key, label] of TAMPER_LABELS) {
      tamperGrid.appendChild(
        el("div", { className: "synoe-kv-item" }, [
          el("span", { className: "synoe-kv-label", text: label }),
          el("span", { className: "synoe-kv-val", text: String(Number(tamper[key] || 0)) }),
        ])
      );
    }

    refs.acceptanceBox.appendChild(
      el("div", { className: "synoe-kv-grid" }, [
        el("div", { className: "synoe-kv-item" }, [
          el("span", { className: "synoe-kv-label", text: "独立验真通过" }),
          el("span", { className: "synoe-kv-val", text: String(Number(vStats.accepted_count || 0)) }),
        ]),
        el("div", { className: "synoe-kv-item" }, [
          el("span", { className: "synoe-kv-label", text: "集成冲突拦截" }),
          el("span", {
            className: "synoe-kv-val",
            text: String(Number(acceptance.integration_conflicts || 0)),
          }),
        ]),
      ])
    );

    refs.acceptanceBox.appendChild(el("div", { className: "subhead", text: "篡改拦截明细" }));
    refs.acceptanceBox.appendChild(tamperGrid);

    const matrix = Array.isArray(acceptance.acceptance_matrix)
      ? acceptance.acceptance_matrix
      : [];
    if (matrix.length > 0) {
      refs.acceptanceBox.appendChild(el("div", { className: "subhead", text: "验收矩阵" }));
      const list = el("div", { className: "synoe-list" });
      for (const row of matrix) {
        const badgeCls =
          row.status === "passed" || row.status === "已验证"
            ? "badge-emerald"
            : row.status === "rejected" || row.status === "failed"
              ? "badge-rose"
              : "badge-amber";
        list.appendChild(
          el("div", { className: "synoe-kv-item" }, [
            el("span", {
              className: "synoe-kv-label",
              text: `${row.id || "item"} · ${row.title || ""}`,
            }),
            el("span", {
              className: `badge ${badgeCls}`,
              text: `${row.status || "待验证"} (${Number(row.evidence_count || 0)})`,
            }),
          ])
        );
      }
      refs.acceptanceBox.appendChild(list);
    }

    const telemetry = overview && overview.telemetry;
    if (telemetry) {
      refs.acceptanceBox.appendChild(el("div", { className: "subhead", text: "配对基准遥测（模拟端点）" }));
      refs.acceptanceBox.appendChild(
        el("div", { className: "synoe-kv-grid" }, [
          el("div", { className: "synoe-kv-item" }, [
            el("span", { className: "synoe-kv-label", text: "配对样本数" }),
            el("span", { className: "synoe-kv-val", text: String(Number(telemetry.paired_samples || 0)) }),
          ]),
          el("div", { className: "synoe-kv-item" }, [
            el("span", { className: "synoe-kv-label", text: "缺失计时记录" }),
            el("span", { className: "synoe-kv-val", text: String(Number(telemetry.missing_timing_count || 0)) }),
          ]),
          el("div", { className: "synoe-kv-item" }, [
            el("span", { className: "synoe-kv-label", text: "本地准备 ΔP95" }),
            el("span", { className: "synoe-kv-val", text: fmtOptionalMs(telemetry.local_prep_delta_p95_ms) }),
          ]),
          el("div", { className: "synoe-kv-item" }, [
            el("span", { className: "synoe-kv-label", text: "首字 ΔP95" }),
            el("span", { className: "synoe-kv-val", text: fmtOptionalMs(telemetry.first_token_delta_p95_ms) }),
          ]),
        ])
      );
      refs.acceptanceBox.appendChild(
        el("div", {
          className: "synoe-policy-note",
          text: `外部真实 CLI 对照: 待验证（${telemetry.external_cli_status || "unverified_external_cli"}） · 正文/凭据隔离: ${telemetry.contains_payload_or_secret ? "异常" : "不包含正文或凭据"}`,
        })
      );
    }
  }

  function renderUnverified(overview, acceptance) {
    clearNode(refs.unverifiedList);
    const items = Array.isArray(overview && overview.unverified_items)
      ? overview.unverified_items
      : Array.isArray(acceptance && acceptance.unverified_items)
        ? acceptance.unverified_items
        : [];
    refs.unverifiedMeta.textContent = `${items.length} 项待验证`;
    if (items.length === 0) {
      refs.unverifiedList.appendChild(
        el("div", { className: "empty-hint", text: "无待验证项。" })
      );
      return;
    }

    for (const item of items) {
      const statusText = String(item.status || "待验证");
      const rawText = `${item.id || ""} ${item.label || ""} ${statusText} ${item.owner || ""} ${item.detail || ""}`;
      const isExternalHandoff =
        statusText.includes("外部分流") ||
        item.owner === "external_session" ||
        rawText.includes("S02") ||
        rawText.includes("S03");
      const badgeText =
        statusText.includes("外部分流")
          ? statusText
          : isExternalHandoff
            ? "待验证（外部分流）"
            : statusText || "待验证";

      refs.unverifiedList.appendChild(
        el("div", {
          className: `synoe-unverified-row${isExternalHandoff ? " is-external-handoff" : ""}`,
        }, [
          el("div", { className: "synoe-unverified-top" }, [
            el("span", {
              className: "synoe-unverified-title",
              text: `${item.label || item.id}`,
            }),
            el("span", { className: "badge badge-amber", text: badgeText }),
          ]),
          el("div", {
            className: "synoe-unverified-reason",
            text: `${item.id || ""}${item.owner ? ` · 负责: ${item.owner}` : ""}${item.detail ? ` · ${item.detail}` : ""}`,
          }),
        ])
      );
    }
  }

  function renderEventsLog() {
    clearNode(refs.eventsLog);
    refs.eventsMeta.textContent = `游标 seq=${synoeState.lastSeq} · 最近补读 ${synoeState.lastCatchUpCount}`;
    if (synoeState.events.length === 0) {
      refs.eventsLog.appendChild(
        el("div", { className: "empty-hint", text: "尚未补读到事件记录。" })
      );
      return;
    }
    const slice = synoeState.events.slice(-MAX_EVENT_ROWS).reverse();
    for (const ev of slice) {
      const payloadTask =
        ev && ev.payload && ev.payload.task_id ? ` · ${ev.payload.task_id}` : "";
      refs.eventsLog.appendChild(
        el("div", { className: "synoe-event-row" }, [
          el("span", { className: "synoe-event-seq", text: `#${ev.seq}` }),
          el("span", { text: `${ev.kind || "event"}${payloadTask}` }),
          el("span", { text: `gen=${ev.generation}` }),
          el("span", { text: fmtTime(ev.emitted_at_ms) }),
        ])
      );
    }
  }

  function renderAll() {
    renderSyncPill();
    renderRecoveryBanner(synoeState.overview && synoeState.overview.recovery);
    renderKpis(synoeState.overview, synoeState.acceptance);
    renderTasks(synoeState.overview);
    renderPendingAcceptance(synoeState.overview);
    renderPatches(synoeState.overview);
    renderAcceptance(synoeState.overview, synoeState.acceptance);
    renderUnverified(synoeState.overview, synoeState.acceptance);
    renderEventsLog();
  }

  async function catchUpSynoeEvents() {
    if (!window.SomaAPI || typeof window.SomaAPI.getSynoeEvents !== "function") return;
    synoeState.syncStatus = "catching_up";
    renderSyncPill();
    try {
      const res = await window.SomaAPI.getSynoeEvents(synoeState.lastSeq);
      const batch = Array.isArray(res && res.events) ? res.events : [];
      const seen = new Set(synoeState.events.map((e) => e.seq));
      for (const ev of batch) {
        if (!seen.has(ev.seq)) {
          synoeState.events.push(ev);
          seen.add(ev.seq);
        }
        if (Number(ev.seq) > synoeState.lastSeq) {
          synoeState.lastSeq = Number(ev.seq);
        }
      }
      if (synoeState.events.length > MAX_EVENT_ROWS * 2) {
        synoeState.events = synoeState.events.slice(-MAX_EVENT_ROWS * 2);
      }
      if (res && Number(res.latest_seq || 0) > synoeState.lastSeq) {
        synoeState.lastSeq = Number(res.latest_seq);
      }
      synoeState.lastCatchUpCount = batch.length;
      synoeState.syncStatus = "synced";
      renderEventsLog();
      renderKpis(synoeState.overview, synoeState.acceptance);
      renderSyncPill();
    } catch (err) {
      synoeState.syncStatus = "disconnected";
      renderSyncPill();
      setError(`事件补读失败: ${err.message}`);
    }
  }

  async function refreshSynoePhase1() {
    if (!synoeState.initialized) initSynoePhase1Panel();
    if (!window.SomaAPI) return;
    try {
      const [overview, acceptance] = await Promise.all([
        window.SomaAPI.getSynoeOverview(),
        window.SomaAPI.getSynoeAcceptance(),
      ]);
      synoeState.overview = overview;
      synoeState.acceptance = acceptance;
      setError("");
      renderAll();
      await catchUpSynoeEvents();
      if (typeof UI.refreshSynoeMaster === "function") {
        await UI.refreshSynoeMaster();
      }
    } catch (err) {
      synoeState.syncStatus = "disconnected";
      renderSyncPill();
      setError(`加载 Synoe Phase 1 状态失败: ${err.message}`);
    }
  }

  function openSynoePhase1Panel() {
    if (!synoeState.initialized) initSynoePhase1Panel();
    if (synoeState.dialog && !synoeState.dialog.open) {
      if (typeof synoeState.dialog.showModal === "function") {
        synoeState.dialog.showModal();
      } else {
        synoeState.dialog.setAttribute("open", "");
      }
    }
    refreshSynoePhase1();
  }

  function closeSynoePhase1Panel() {
    if (synoeState.dialog && synoeState.dialog.open) {
      if (typeof synoeState.dialog.close === "function") {
        synoeState.dialog.close();
      } else {
        synoeState.dialog.removeAttribute("open");
      }
    }
  }

  function buildDialog() {
    refs.syncLabel = el("span", { text: "seq 0" });
    refs.syncPill = el("span", {
      className: "synoe-sync-pill",
      id: "synoe-sync-pill",
    }, [el("span", { className: "synoe-sync-dot", "aria-hidden": "true" }), refs.syncLabel]);

    const catchUpBtn = el("button", {
      type: "button",
      id: "btn-synoe-catch-up",
      className: "btn btn-secondary btn-xs",
      text: "补读事件",
    });
    catchUpBtn.addEventListener("click", () => catchUpSynoeEvents());

    const refreshBtn = el("button", {
      type: "button",
      id: "btn-synoe-refresh",
      className: "btn btn-secondary btn-xs",
      text: "刷新",
    });
    refreshBtn.addEventListener("click", () => refreshSynoePhase1());

    const closeBtn = el("button", {
      type: "button",
      id: "btn-synoe-close",
      className: "icon-btn",
      text: "×",
      title: "关闭 (Esc)",
      "aria-label": "关闭 Synoe 控台",
    });
    closeBtn.addEventListener("click", () => closeSynoePhase1Panel());

    const header = el("header", { className: "synoe-dialog-head" }, [
      el("div", { className: "synoe-head-title" }, [
        el("span", { className: "synoe-brand-mark", text: "Synoe" }),
        el("h1", { id: "synoe-phase1-title", text: "Phase 1 编排与验收控台" }),
      ]),
      el("div", { className: "synoe-head-controls" }, [
        refs.syncPill,
        catchUpBtn,
        refreshBtn,
        closeBtn,
      ]),
    ]);

    refs.errorBar = el("div", {
      id: "synoe-error-bar",
      className: "synoe-error-bar is-hidden",
      role: "alert",
    });
    refs.recoveryBanner = el("section", {
      id: "synoe-recovery-banner",
      className: "synoe-recovery-banner is-hidden",
      "aria-label": "重开写核验恢复确认",
    });
    refs.kpiStrip = el("section", {
      id: "synoe-kpi-strip",
      className: "synoe-kpi-strip",
      "aria-label": "关键运行指标",
    });

    refs.dagMeta = el("span", { className: "synoe-section-meta", text: "—" });
    refs.progressLabel = el("span", { className: "synoe-section-meta", text: "并发平均进度: 0%" });
    refs.progressBar = el("progress", {
      className: "synoe-progress-bar",
      max: 100,
      value: 0,
      "aria-label": "并发平均进度",
    });
    refs.dagList = el("div", { id: "synoe-dag-list", className: "synoe-dag-list" });
    const dagSection = el("section", { className: "synoe-section" }, [
      el("div", { className: "synoe-section-head" }, [
        el("h2", { text: "任务依赖图 (DAG) 与并发控制" }),
        refs.dagMeta,
      ]),
      el("div", { className: "synoe-progress-wrap" }, [
        refs.progressLabel,
        refs.progressBar,
      ]),
      refs.dagList,
    ]);

    refs.blockedMeta = el("span", { className: "synoe-section-meta", text: "0 项" });
    refs.blockedList = el("div", { id: "synoe-blocked-list", className: "synoe-list" });
    const blockedSection = el("section", { className: "synoe-section" }, [
      el("div", { className: "synoe-section-head" }, [
        el("h2", { text: "受阻项与阻塞原因" }),
        refs.blockedMeta,
      ]),
      refs.blockedList,
    ]);

    refs.pendingAcceptanceMeta = el("span", { className: "synoe-section-meta", text: "0 项" });
    refs.pendingAcceptanceList = el("div", {
      id: "synoe-pending-acceptance-list",
      className: "synoe-list",
    });
    const pendingAcceptanceSection = el("section", { className: "synoe-section" }, [
      el("div", { className: "synoe-section-head" }, [
        el("h2", { text: "待验收" }),
        refs.pendingAcceptanceMeta,
      ]),
      refs.pendingAcceptanceList,
    ]);

    refs.patchesMeta = el("span", { className: "synoe-section-meta", text: "0 个候选补丁" });
    refs.patchesList = el("div", { id: "synoe-patches-list", className: "synoe-list" });
    const patchesSection = el("section", { className: "synoe-section" }, [
      el("div", { className: "synoe-section-head" }, [
        el("h2", { text: "补丁生命周期（严格分离）" }),
        refs.patchesMeta,
      ]),
      el("div", {
        className: "synoe-policy-note",
        text: "阶段依次为：补丁预览 / 已应用 / 定向检查 / 完整验收 / 待交付。主工作区保持未修改。",
      }),
      refs.patchesList,
    ]);

    refs.acceptanceMeta = el("span", { className: "synoe-section-meta", text: "只读" });
    refs.acceptanceBox = el("div", { id: "synoe-acceptance-box", className: "synoe-list" });
    const acceptanceSection = el("section", { className: "synoe-section" }, [
      el("div", { className: "synoe-section-head" }, [
        el("h2", { text: "只读验收摘要" }),
        refs.acceptanceMeta,
      ]),
      refs.acceptanceBox,
    ]);

    refs.unverifiedMeta = el("span", { className: "synoe-section-meta", text: "0 项待验证" });
    refs.unverifiedList = el("div", {
      id: "synoe-unverified-list",
      className: "synoe-list",
    });
    const unverifiedSection = el("section", { className: "synoe-section" }, [
      el("div", { className: "synoe-section-head" }, [
        el("h2", { text: "待验证与外部分流" }),
        refs.unverifiedMeta,
      ]),
      refs.unverifiedList,
    ]);

    refs.eventsMeta = el("span", { className: "synoe-section-meta", text: "游标 seq=0" });
    refs.eventsLog = el("div", { id: "synoe-events-log", className: "synoe-events-log" });
    const eventsSection = el("section", { className: "synoe-section" }, [
      el("div", { className: "synoe-section-head" }, [
        el("h2", { text: "断连事件补读" }),
        refs.eventsMeta,
      ]),
      refs.eventsLog,
    ]);

    const masterSection = el("section", {
      id: "synoe-master-host-section",
      className: "synoe-section synoe-master-host-section",
      "aria-label": "Synoe 主控宿主",
    });

    const body = el("div", { className: "synoe-dialog-body" }, [
      refs.errorBar,
      refs.recoveryBanner,
      refs.kpiStrip,
      masterSection,
      el("div", { className: "synoe-grid" }, [
        el("div", { className: "synoe-col" }, [
          dagSection,
          blockedSection,
          pendingAcceptanceSection,
        ]),
        el("div", { className: "synoe-col" }, [
          patchesSection,
          acceptanceSection,
          unverifiedSection,
          eventsSection,
        ]),
      ]),
    ]);

    const dialog = el("dialog", {
      id: "synoe-phase1-dialog",
      className: "soma-dialog synoe-dialog",
      closedby: "any",
      "aria-labelledby": "synoe-phase1-title",
    }, [header, body]);

    return dialog;
  }

  function initSynoePhase1Panel() {
    if (synoeState.initialized) return;
    const mount = $("synoe-phase1-mount");
    if (!mount) return;
    synoeState.dialog = buildDialog();
    clearNode(mount);
    mount.appendChild(synoeState.dialog);

    const trigger = $("btn-synoe-phase1-toggle");
    if (trigger) {
      trigger.addEventListener("click", () => openSynoePhase1Panel());
    }
    synoeState.initialized = true;
    renderAll();
  }

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", initSynoePhase1Panel);
  } else {
    initSynoePhase1Panel();
  }

  Object.assign(UI, {
    initSynoePhase1Panel,
    openSynoePhase1Panel,
    closeSynoePhase1Panel,
    refreshSynoePhase1,
    catchUpSynoeEvents,
  });
})();
