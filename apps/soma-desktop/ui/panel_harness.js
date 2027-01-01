(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { API, state, el, $, shortHash, showToast } = UI;

  const LONG_MEMORY_THRESHOLD = 160;
  const PERMISSION_RULE_FIELDS = [
    ["rule-allow-tools", "allow_tools"],
    ["rule-deny-tools", "deny_tools"],
    ["rule-allow-cmd", "allow_command_prefixes"],
    ["rule-deny-cmd", "deny_command_prefixes"],
    ["rule-allow-globs", "allow_write_globs"],
    ["rule-deny-globs", "deny_write_globs"],
  ];

  function parseRuleListInput(raw) {
    return String(raw || "").split(/[\n,]/).map((s) => s.trim()).filter(Boolean);
  }

  function auditRow(label, value, valCls = "mono") {
    return el("div", { className: "audit-row" }, [
      el("span", { text: label }),
      el("span", { className: valCls, text: String(value) }),
    ]);
  }

  function setEmptyHint(target, text) {
    const box = typeof target === "string" ? $(target) : target;
    if (box) box.replaceChildren(el("div", { className: "empty-hint", text }));
  }

  function setErrorWithRetry(box, message, onRetry) {
    if (!box) return;
    const retryBtn = el("button", { type: "button", className: "btn btn-secondary btn-xs", text: "重试" });
    retryBtn.addEventListener("click", onRetry);
    box.replaceChildren(
      el(
        "div",
        { className: "empty-hint", style: "display:flex;align-items:center;justify-content:space-between;gap:8px;flex-wrap:wrap;" },
        [el("span", { text: message }), retryBtn]
      )
    );
  }

  function renderConfigAndSandbox(cfgView) {
    const cfg = (cfgView && cfgView.config) || {};
    const failClosed = typeof cfg.sandbox_fail_closed === "boolean" ? cfg.sandbox_fail_closed : true;
    const loadingMode = typeof cfg.tool_loading_mode === "string" ? cfg.tool_loading_mode : "progressive";
    state.toolLoadingMode = loadingMode;
    const loadingBadge = $("empty-loading-mode-badge");
    if (loadingBadge) loadingBadge.textContent = loadingMode;
    UI.renderSandboxPill(cfgView && cfgView.sandbox_probe, failClosed);

    const srcBox = $("config-source-report");
    if (srcBox) {
      srcBox.replaceChildren();
      const rep = cfgView && cfgView.source_report;
      if (!rep) {
        setEmptyHint(srcBox, "无配置来源。");
      } else {
        const files = Array.isArray(rep.loaded_files) ? rep.loaded_files : [];
        const overrides = Array.isArray(rep.env_overrides_applied) ? rep.env_overrides_applied : [];
        for (const f of files) srcBox.appendChild(auditRow("Config File", f, "mono truncate"));
        if (overrides.length) srcBox.appendChild(auditRow("环境变量覆盖", overrides.join(", "), "mono truncate"));
        if (!files.length && !overrides.length) {
          srcBox.appendChild(auditRow("配置来源", rep.auto_detected_provider || "默认配置", "mono truncate"));
        }
      }
    }

    const sbBox = $("sandbox-probe-box");
    if (sbBox) {
      sbBox.replaceChildren();
      const sb = cfgView && cfgView.sandbox_probe;
      if (!sb) {
        setEmptyHint(sbBox, "无沙箱诊断。");
      } else {
        sbBox.appendChild(auditRow("沙箱策略（请求 / 生效）", `${sb.requested || "off"} / ${sb.active || "off"}`));
        sbBox.appendChild(auditRow("隔离后端", sb.backend || "none"));
        sbBox.appendChild(auditRow("严格阻断门禁", failClosed ? "已开启" : "允许降级", ""));
        if (sb.degraded_reason) sbBox.appendChild(el("div", { className: "ext-diag", text: sb.degraded_reason }));
      }
    }
  }

  function renderSkillsAndCommands(skills, commands) {
    const skillsBox = $("skills-list");
    if (skillsBox) {
      skillsBox.replaceChildren();
      const arr = Array.isArray(skills) ? skills : [];
      if (!arr.length) {
        setEmptyHint(skillsBox, "未发现本地技能。");
      } else {
        for (const sk of arr) {
          skillsBox.appendChild(
            el("div", { className: "harness-item" }, [
              el("div", { className: "card-head-inline" }, [
                el("span", { className: "mono truncate", text: sk.name || "skill" }),
                el("span", { className: "badge badge-cyan", text: sk.scope || "local" }),
              ]),
              sk.description ? el("div", { className: "ext-desc", text: sk.description }) : null,
              sk.path ? el("div", { className: "ext-desc mono", text: sk.path }) : null,
            ])
          );
        }
      }
    }

    const cmdsBox = $("commands-list");
    if (cmdsBox) {
      cmdsBox.replaceChildren();
      const arr = Array.isArray(commands) ? commands : [];
      if (!arr.length) {
        setEmptyHint(cmdsBox, "未发现自定义命令。");
      } else {
        for (const cmd of arr) {
          cmdsBox.appendChild(
            el("div", { className: "harness-item" }, [
              el("div", { className: "card-head-inline" }, [
                el("span", { className: "mono truncate", text: `/${cmd.name || "cmd"}` }),
                el("span", { className: "badge badge-subtle", text: cmd.scope || "local" }),
              ]),
              cmd.description ? el("div", { className: "ext-desc", text: cmd.description }) : null,
            ])
          );
        }
      }
    }
  }

  function populatePermissionRulesForm(rules, opts) {
    if (!rules) return;
    const preserveDirty = Boolean(opts && opts.preserveDirty);
    for (const [id, key] of PERMISSION_RULE_FIELDS) {
      const node = $(id);
      if (!node) continue;
      if (node.dataset.dirtyBound !== "1") {
        node.dataset.dirtyBound = "1";
        node.addEventListener("input", () => {
          node.dataset.dirty = "1";
        });
      }
      if (preserveDirty && (node.dataset.dirty === "1" || document.activeElement === node)) continue;
      node.value = (rules[key] || []).join(", ");
      delete node.dataset.dirty;
    }
  }

  function renderBgProcesses(procs, ownerSessionId) {
    const sessionId = ownerSessionId || state.activeSessionId;
    const box = $("bg-processes-list");
    if (!box) return;
    box.replaceChildren();
    const arr = Array.isArray(procs) ? procs : [];
    if (!arr.length) {
      setEmptyHint(box, "当前无后台进程。");
      return;
    }
    for (const p of arr) {
      const running = Boolean(p.running);
      const actions = [];
      if (running) {
        const stopBtn = el("button", { type: "button", className: "btn btn-secondary btn-xs", text: "Stop" });
        stopBtn.addEventListener("click", async () => {
          if (!sessionId) return;
          stopBtn.disabled = true;
          try {
            await API.stopBgProcess(sessionId, p.proc_id);
            showToast(`已停止后台进程 ${p.proc_id}`);
            if (state.activeSessionId === sessionId) await refreshHarnessPanel();
          } catch (err) {
            showToast(`停止失败: ${err.message}`, true);
            if (stopBtn.isConnected) stopBtn.disabled = false;
          }
        });
        actions.push(stopBtn);
      }
      box.appendChild(
        el("article", { className: "harness-item" }, [
          el("div", { className: "card-head-inline" }, [
            el("span", { className: "mono truncate", text: `${p.proc_id} · pid:${p.pid ?? "-"}` }),
            el("span", {
              className: `badge ${running ? "badge-cyan" : "badge-subtle"}`,
              text: running ? "running" : `exited (${p.exit_code ?? "-"})`,
            }),
          ]),
          el("div", { className: "ext-desc mono", text: p.command || "" }),
          p.sandbox_report
            ? el("div", {
                className: "ext-desc mono",
                text: `sandbox: ${p.sandbox_report.active || "off"} (${p.sandbox_report.backend || "none"})`,
              })
            : null,
          actions.length ? el("div", { className: "ext-actions" }, actions) : null,
        ])
      );
    }
  }

  function showLoadFailure(res, ids) {
    const msg = `加载失败：${(res.reason && res.reason.message) || "读取失败"}`;
    for (const id of ids) setEmptyHint(id, msg);
  }

  async function refreshHarnessPanel() {
    const sessionId = state.activeSessionId;
    const [cfgRes, skillsRes, cmdsRes, rulesRes, procsRes] = await Promise.allSettled([
      API.getConfig(),
      API.listSkills(),
      API.listCommands(),
      API.getPermissionRules(),
      sessionId ? API.listBgProcesses(sessionId) : Promise.resolve([]),
    ]);
    if (cfgRes.status === "fulfilled") renderConfigAndSandbox(cfgRes.value);
    else showLoadFailure(cfgRes, ["config-source-report", "sandbox-probe-box"]);

    renderSkillsAndCommands(
      skillsRes.status === "fulfilled" ? skillsRes.value : [],
      cmdsRes.status === "fulfilled" ? cmdsRes.value : []
    );
    if (skillsRes.status === "rejected") showLoadFailure(skillsRes, ["skills-list"]);
    if (cmdsRes.status === "rejected") showLoadFailure(cmdsRes, ["commands-list"]);
    if (rulesRes.status === "fulfilled") populatePermissionRulesForm(rulesRes.value, { preserveDirty: true });
    if (state.activeSessionId === sessionId) {
      if (procsRes.status === "fulfilled") renderBgProcesses(procsRes.value, sessionId);
      else showLoadFailure(procsRes, ["bg-processes-list"]);
    }
  }

  function closeMemoryWideReader() {
    const reader = $("memory-wide-reader");
    if (!reader) return;
    reader.replaceChildren();
    reader.classList.add("is-hidden");
    delete reader.dataset.readerKey;
  }

  function openMemoryWideReader(opts) {
    const reader = $("memory-wide-reader");
    if (!reader) return;
    const title = String((opts && opts.title) || "记忆详情");
    const meta = String((opts && opts.meta) || "");
    const content = String((opts && opts.content) || "");
    reader.replaceChildren();
    reader.dataset.readerKey = String((opts && opts.key) || title);
    const closeBtn = el("button", {
      type: "button",
      className: "btn btn-ghost btn-xs",
      text: "收起",
      "aria-label": "收起展开阅读",
    });
    closeBtn.addEventListener("click", closeMemoryWideReader);
    reader.appendChild(
      el("div", { className: "card-head-inline" }, [
        el("strong", { className: "truncate", text: title }),
        el("div", { className: "ext-badges" }, [
          meta ? el("span", { className: "badge badge-subtle", text: meta }) : null,
          closeBtn,
        ]),
      ])
    );
    reader.appendChild(
      el("div", {
        className: "memory-wide-reader-body",
        style: "white-space:pre-wrap;line-height:1.6;margin-top:8px;",
        text: content,
      })
    );
    reader.classList.remove("is-hidden");
    if (typeof reader.scrollIntoView === "function") reader.scrollIntoView({ behavior: "smooth", block: "nearest" });
    closeBtn.focus({ preventScroll: true });
  }

  function makeExpandReaderBtn(opts) {
    const btn = el("button", { type: "button", className: "btn btn-ghost btn-xs", text: "展开阅读" });
    btn.addEventListener("click", () => openMemoryWideReader(opts));
    return btn;
  }

  function renderRecallIdle() {
    const box = $("recall-results");
    if (!box) return;
    box.dataset.recallState = "idle";
    setEmptyHint(box, "未查询：输入关键词检索已保存的记忆。");
  }

  function renderRecallError(message) {
    const box = $("recall-results");
    if (!box) return;
    box.dataset.recallState = "error";
    setErrorWithRetry(box, `加载失败：${String(message || "记忆检索失败")}`, () => {
      const form = $("memory-recall-form");
      if (form && typeof form.requestSubmit === "function") form.requestSubmit();
    });
  }

  function renderRecallHits(hits) {
    const box = $("recall-results");
    if (!box) return;
    if (!Array.isArray(hits)) return renderRecallIdle();
    box.replaceChildren();
    if (!hits.length) {
      box.dataset.recallState = "empty";
      setEmptyHint(box, "无匹配：未找到符合当前关键词的记忆。");
      return;
    }
    box.dataset.recallState = "loaded";
    for (const h of hits) {
      const entry = (h && h.entry) || {};
      const fullContent = String(entry.content || "");
      const isLong = fullContent.length > LONG_MEMORY_THRESHOLD;
      const preview = isLong ? `${fullContent.slice(0, LONG_MEMORY_THRESHOLD)}…` : fullContent;
      const topic = entry.topic || "记忆";
      const metaLabel = `score:${h.score} · ${(entry.provenance && entry.provenance.trust_tier) || "-"}`;
      const expandBtn = isLong
        ? makeExpandReaderBtn({ key: `recall:${entry.entry_id || topic}`, title: topic, meta: metaLabel, content: fullContent })
        : null;
      box.appendChild(
        el("div", { className: "recall-hit" }, [
          el("div", { className: "card-head-inline" }, [
            el("strong", { text: topic }),
            el("span", { className: "badge badge-violet", text: metaLabel }),
          ]),
          el("div", { text: preview }),
          expandBtn ? el("div", { className: "ext-actions", style: "margin-top:4px;" }, [expandBtn]) : null,
        ])
      );
    }
  }

  async function runExportAudit() {
    if (!state.activeSessionId) return;
    const audit = await API.exportAudit(state.activeSessionId);
    const p = audit.provenance_audit || {};
    $("audit-summary").replaceChildren(
      auditRow("记录总数", audit.record_count),
      auditRow("真实计费回执", (p.real_provider && p.real_provider.receipt_count) || 0, "mono accent-emerald"),
      auditRow("离线模拟回执", (p.simulated_mock && p.simulated_mock.receipt_count) || 0, "mono accent-amber"),
      auditRow("估算记录", (p.estimated_unavailable && p.estimated_unavailable.receipt_count) || 0),
      auditRow("Export SHA-256", shortHash(audit.export_sha256))
    );
    state.lastAuditJson = JSON.stringify(audit, null, 2);
    const box = $("audit-json-box");
    box.textContent = state.lastAuditJson;
    box.classList.remove("is-hidden");
    $("btn-copy-audit").classList.remove("is-hidden");
    UI.appendFeed("system", "AUDIT EXPORTED", `records=${audit.record_count} · sha256=${shortHash(audit.export_sha256)}`);
  }

  async function refreshLspStatus() {
    const pill = $("lsp-status-pill");
    const label = $("lsp-status-label");
    const dot = $("lsp-status-dot");
    if (!pill || !label) return;
    try {
      const ov = await API.getLspStatus();
      state.lspStatus = ov || null;
      const servers = Array.isArray(ov && ov.servers) ? ov.servers : [];
      const errors = Number((ov && ov.total_errors) || 0);
      const warnings = Number((ov && ov.total_warnings) || 0);
      const activeNames = servers
        .filter((s) => s && (s.status === "available" || s.status === "ready" || s.status === "running" || s.resolved_path))
        .map((s) => s.server_name || s.binary || s.language);
      const summaryNames = activeNames.length
        ? activeNames.slice(0, 2).join("+") + (activeNames.length > 2 ? `+${activeNames.length - 2}` : "")
        : servers.length ? `${servers.length} 未就绪` : "无";
      label.textContent = `LSP: ${summaryNames} · ${errors}/${warnings}`;
      if (dot) dot.className = `lsp-dot ${errors > 0 ? "is-err" : warnings > 0 ? "is-warn" : activeNames.length ? "is-ok" : ""}`;
      const details = servers.length
        ? servers.map((s) => `${s.language}:${s.server_name} (${s.status})`).join("\n")
        : "未检测到已配置的语言服务器";
      pill.title = `工作区 LSP 诊断 (${errors} err / ${warnings} warn)\n${details}`;
    } catch (err) {
      label.textContent = "LSP · 离线";
      if (dot) dot.className = "lsp-dot";
      pill.title = `无法读取 LSP 状态: ${err.message}`;
    }
  }

  async function refreshModelTier() {
    const sel = $("composer-tier-select");
    if (!sel || !state.activeSessionId) return;
    try {
      const view = await API.getModelTier(state.activeSessionId);
      const tier = view && view.tier ? String(view.tier) : "executor";
      state.modelTier = tier;
      sel.value = tier;
      sel.title = `模型路由档位: ${tier}${view && view.effective_model ? ` · ${view.effective_model}` : ""}`;
    } catch {
      // keep previous selection on transient error
    }
  }

  function candidateStatusBadge(status) {
    const raw = String(status || "candidate").toLowerCase();
    if (raw === "promoted") return { text: "已晋升", cls: "badge-emerald" };
    if (raw === "rolled_back" || raw === "rolledback") return { text: "已回滚", cls: "badge-amber" };
    if (raw === "rejected") return { text: "已拒绝", cls: "badge-rose" };
    if (raw === "evicted_duplicate" || raw === "evictedduplicate") return { text: "重复淘汰", cls: "badge-subtle" };
    return { text: "候选", cls: "badge-cyan" };
  }

  function buildEvolveCandidateCard(c) {
    const badge = candidateStatusBadge(c.status);
    const pct = (Number(c.confidence_bps || 0) / 100).toFixed(1);
    const evCount = Array.isArray(c.evidence) ? c.evidence.length : 0;
    const lesson = String(c.lesson_content || "");
    const isLongLesson = lesson.length > 220;
    const preview = isLongLesson ? `${lesson.slice(0, 220)}…` : lesson;
    const rawStatus = String(c.status || "candidate").toLowerCase();
    const isCandidate = rawStatus === "candidate";
    const isPromoted = rawStatus === "promoted";

    const expandLessonBtn = isLongLesson
      ? makeExpandReaderBtn({
          key: `evolve:${c.candidate_id}`,
          title: c.topic || c.candidate_id,
          meta: `${badge.text} · 置信度 ${pct}%`,
          content: lesson,
        })
      : null;
    const gateBtn = el("button", {
      type: "button", className: "btn btn-secondary btn-xs", text: "回归门禁",
      disabled: !isCandidate, title: isCandidate ? "" : "仅候选状态可执行回归门禁",
    });
    const promoteBtn = el("button", {
      type: "button", className: "btn btn-primary btn-xs", text: "晋升",
      disabled: !isCandidate, title: isCandidate ? "" : "仅候选状态可执行晋升",
    });
    const rollbackBtn = el("button", {
      type: "button", className: "btn btn-ghost btn-xs", text: "回滚",
      disabled: !isPromoted, title: isPromoted ? "" : "仅已晋升状态支持回滚",
    });
    const diagNode = el("div", { className: "ext-diag is-hidden" });

    gateBtn.addEventListener("click", async () => {
      if (!isCandidate || gateBtn.disabled) return;
      gateBtn.disabled = true;
      try {
        const verdict = await API.gateEvolvedCandidate(c.candidate_id, {});
        if (verdict && verdict.passed) {
          diagNode.classList.add("is-hidden");
          diagNode.textContent = "";
          showToast(`门禁通过：${c.topic}`);
        } else {
          const failures = Array.isArray(verdict && verdict.failures) ? verdict.failures : [];
          diagNode.textContent = `门禁未通过（${failures.length} 项）: ${failures.map((f) => (typeof f === "string" ? f : JSON.stringify(f))).join("; ")}`;
          diagNode.classList.remove("is-hidden");
          showToast(`门禁未通过：${failures.length} 项失败`, true);
        }
      } catch (err) {
        showToast(`门禁执行失败: ${err.message}`, true);
      } finally {
        if (gateBtn.isConnected && isCandidate) gateBtn.disabled = false;
      }
    });

    promoteBtn.addEventListener("click", async () => {
      if (!isCandidate || promoteBtn.disabled) return;
      promoteBtn.disabled = true;
      try {
        await API.promoteEvolvedCandidate(c.candidate_id, {});
        showToast(`已晋升候选记忆：${c.topic}`);
        await refreshEvolvedCandidates();
      } catch (err) {
        showToast(`晋升失败: ${err.message}`, true);
        if (promoteBtn.isConnected && isCandidate) promoteBtn.disabled = false;
      }
    });

    rollbackBtn.addEventListener("click", async () => {
      if (!isPromoted || rollbackBtn.disabled) return;
      rollbackBtn.disabled = true;
      try {
        await API.rollbackEvolvedCandidate(c.candidate_id, { reason: "rolled back from desktop UI" });
        showToast(`已回滚候选记忆：${c.topic}`);
        await refreshEvolvedCandidates();
      } catch (err) {
        showToast(`回滚失败: ${err.message}`, true);
        if (rollbackBtn.isConnected && isPromoted) rollbackBtn.disabled = false;
      }
    });

    return el("article", { className: "evolve-candidate-card" }, [
      el("div", { className: "card-head-inline" }, [
        el("strong", { className: "truncate", text: c.topic || c.candidate_id }),
        el("span", { className: `badge ${badge.cls}`, text: badge.text }),
      ]),
      el("div", { className: "evolve-candidate-lesson", text: preview }),
      el("div", { className: "evolve-candidate-meta mono" }, [
        el("span", { text: `置信度 ${pct}%` }),
        el("span", { text: `证据 ${evCount}` }),
        el("span", { text: `id=${shortHash(c.candidate_id)}` }),
      ]),
      diagNode,
      el("div", { className: "evolve-candidate-actions" }, [expandLessonBtn, gateBtn, promoteBtn, rollbackBtn]),
    ]);
  }

  async function refreshEvolvedCandidates() {
    const box = $("evolve-candidates-list");
    if (!box) return;
    try {
      const items = await API.listEvolvedCandidates();
      const list = Array.isArray(items) ? items : [];
      state.evolvedCandidates = list;
      box.replaceChildren();
      if (!list.length) {
        box.dataset.evolveState = "empty";
        setEmptyHint(box, "无待审核：当前没有待审核的自进化候选记忆。");
        return;
      }
      box.dataset.evolveState = "loaded";
      for (const c of list) box.appendChild(buildEvolveCandidateCard(c));
    } catch (err) {
      box.dataset.evolveState = "error";
      setErrorWithRetry(box, `加载失败：无法获取候选记忆 (${err.message})`, () => {
        void refreshEvolvedCandidates();
      });
    }
  }

  async function runSessionReflection() {
    if (!state.activeSessionId) return;
    const btn = $("btn-run-reflect");
    if (btn) btn.disabled = true;
    try {
      const report = await API.reflectSession(state.activeSessionId, {});
      const count = Array.isArray(report && report.candidates) ? report.candidates.length : 0;
      showToast(`反思完成：提取 ${count} 条候选教训`);
      await refreshEvolvedCandidates();
    } catch (err) {
      showToast(`运行反思失败: ${err.message}`, true);
    } finally {
      if (btn) btn.disabled = false;
    }
  }

  const recallBox = $("recall-results");
  if (recallBox && !recallBox.dataset.recallState) renderRecallIdle();

  Object.assign(UI, {
    parseRuleListInput,
    renderConfigAndSandbox,
    renderSkillsAndCommands,
    populatePermissionRulesForm,
    renderBgProcesses,
    refreshHarnessPanel,
    renderRecallIdle,
    renderRecallError,
    renderRecallHits,
    openMemoryWideReader,
    closeMemoryWideReader,
    runExportAudit,
    refreshLspStatus,
    refreshModelTier,
    refreshEvolvedCandidates,
    runSessionReflection,
  });
})();
