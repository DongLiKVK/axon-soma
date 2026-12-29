(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { API, PANEL_LABELS, state, el, $, shortHash, showToast, provenanceBadgeInfo, fmtPct } = UI;

  function parseRuleListInput(raw) {
    return String(raw || "")
      .split(/[\n,]/)
      .map((s) => s.trim())
      .filter(Boolean);
  }

  function renderConfigAndSandbox(cfgView) {
    const failClosed =
      cfgView && cfgView.config && typeof cfgView.config.sandbox_fail_closed === "boolean"
        ? cfgView.config.sandbox_fail_closed
        : true;
    const loadingMode =
      cfgView && cfgView.config && typeof cfgView.config.tool_loading_mode === "string"
        ? cfgView.config.tool_loading_mode
        : "progressive";
    state.toolLoadingMode = loadingMode;
    const loadingBadge = $("empty-loading-mode-badge");
    if (loadingBadge) loadingBadge.textContent = loadingMode;
    UI.renderSandboxPill(cfgView && cfgView.sandbox_probe, failClosed);

    const srcBox = $("config-source-report");
    const sbBox = $("sandbox-probe-box");
    if (srcBox) {
      srcBox.replaceChildren();
      const rep = cfgView && cfgView.source_report;
      if (!rep) {
        srcBox.appendChild(el("div", { className: "empty-hint", text: "无配置来源信息。" }));
      } else {
        const files = Array.isArray(rep.loaded_files) ? rep.loaded_files : [];
        const overrides = Array.isArray(rep.env_overrides_applied) ? rep.env_overrides_applied : [];
        for (const f of files) {
          srcBox.appendChild(
            el("div", { className: "audit-row" }, [
              el("span", { text: "Config File" }),
              el("span", { className: "mono truncate", text: String(f) }),
            ])
          );
        }
        if (overrides.length) {
          srcBox.appendChild(
            el("div", { className: "audit-row" }, [
              el("span", { text: "环境变量覆盖" }),
              el("span", { className: "mono truncate", text: overrides.join(", ") }),
            ])
          );
        }
        if (!files.length && !overrides.length) {
          srcBox.appendChild(
            el("div", { className: "audit-row" }, [
              el("span", { text: "配置来源" }),
              el("span", { className: "mono truncate", text: rep.auto_detected_provider || "默认配置" }),
            ])
          );
        }
      }
    }
    if (sbBox) {
      sbBox.replaceChildren();
      const sb = cfgView && cfgView.sandbox_probe;
      if (!sb) {
        sbBox.appendChild(el("div", { className: "empty-hint", text: "无沙箱诊断信息。" }));
      } else {
        sbBox.appendChild(
          el("div", { className: "audit-row" }, [
            el("span", { text: "沙箱策略（请求 / 生效）" }),
            el("span", { className: "mono", text: `${sb.requested || "off"} / ${sb.active || "off"}` }),
          ])
        );
        sbBox.appendChild(
          el("div", { className: "audit-row" }, [
            el("span", { text: "隔离后端" }),
            el("span", { className: "mono", text: String(sb.backend || "none") }),
          ])
        );
        sbBox.appendChild(
          el("div", { className: "audit-row" }, [
            el("span", { text: "严格阻断门禁" }),
            el("span", { text: failClosed ? "已开启" : "允许降级" }),
          ])
        );
        if (sb.degraded_reason) {
          sbBox.appendChild(el("div", { className: "ext-diag", text: sb.degraded_reason }));
        }
      }
    }
  }

  function renderSkillsAndCommands(skills, commands) {
    const skillsBox = $("skills-list");
    if (skillsBox) {
      skillsBox.replaceChildren();
      const arr = Array.isArray(skills) ? skills : [];
      if (!arr.length) {
        skillsBox.appendChild(el("div", { className: "empty-hint", text: "未发现本地 SKILL.md。" }));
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
        cmdsBox.appendChild(el("div", { className: "empty-hint", text: "未发现自定义命令。" }));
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

  const PERMISSION_RULE_FIELDS = [
    ["rule-allow-tools", "allow_tools"],
    ["rule-deny-tools", "deny_tools"],
    ["rule-allow-cmd", "allow_command_prefixes"],
    ["rule-deny-cmd", "deny_command_prefixes"],
    ["rule-allow-globs", "allow_write_globs"],
    ["rule-deny-globs", "deny_write_globs"],
  ];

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
      if (preserveDirty && (node.dataset.dirty === "1" || document.activeElement === node)) {
        continue;
      }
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
      box.appendChild(el("div", { className: "empty-hint", text: "当前会话无后台进程。" }));
      return;
    }
    for (const p of arr) {
      const running = Boolean(p.running);
      const statusBadge = el("span", {
        className: `badge ${running ? "badge-cyan" : "badge-subtle"}`,
        text: running ? "running" : `exited (${p.exit_code ?? "-"})`,
      });
      const actions = [];
      if (running) {
        const stopBtn = el("button", {
          type: "button",
          className: "btn btn-secondary btn-xs",
          text: "Stop",
        });
        stopBtn.addEventListener("click", async () => {
          if (!sessionId) return;
          stopBtn.disabled = true;
          try {
            await API.stopBgProcess(sessionId, p.proc_id);
            showToast(`已停止后台进程 ${p.proc_id}`);
            if (state.activeSessionId === sessionId) {
              await refreshHarnessPanel();
            }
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
            statusBadge,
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
    renderSkillsAndCommands(
      skillsRes.status === "fulfilled" ? skillsRes.value : [],
      cmdsRes.status === "fulfilled" ? cmdsRes.value : []
    );
    if (rulesRes.status === "fulfilled") {
      populatePermissionRulesForm(rulesRes.value, { preserveDirty: true });
    }
    if (state.activeSessionId === sessionId) {
      renderBgProcesses(procsRes.status === "fulfilled" ? procsRes.value : [], sessionId);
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

  async function runExportAudit() {
    if (!state.activeSessionId) return;
    const audit = await API.exportAudit(state.activeSessionId);
    const p = audit.provenance_audit || {};
    const summary = $("audit-summary");
    summary.replaceChildren(
      el("div", { className: "audit-row" }, [
        el("span", { text: "记录总数" }),
        el("span", { className: "mono", text: String(audit.record_count) }),
      ]),
      el("div", { className: "audit-row" }, [
        el("span", { text: "真实计费回执" }),
        el("span", { className: "mono accent-emerald", text: String((p.real_provider && p.real_provider.receipt_count) || 0) }),
      ]),
      el("div", { className: "audit-row" }, [
        el("span", { text: "离线模拟回执" }),
        el("span", { className: "mono accent-amber", text: String((p.simulated_mock && p.simulated_mock.receipt_count) || 0) }),
      ]),
      el("div", { className: "audit-row" }, [
        el("span", { text: "估算记录" }),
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
    UI.appendFeed(
      "system",
      "AUDIT EXPORTED",
      `records=${audit.record_count} · sha256=${shortHash(audit.export_sha256)}`
    );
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
        : servers.length
          ? `${servers.length} 未就绪`
          : "无";
      label.textContent = `LSP: ${summaryNames} · ${errors}/${warnings}`;
      if (dot) {
        dot.className = `lsp-dot ${
          errors > 0 ? "is-err" : warnings > 0 ? "is-warn" : activeNames.length ? "is-ok" : ""
        }`;
      }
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
      const eff = view && view.effective_model ? ` · ${view.effective_model}` : "";
      sel.title = `模型路由档位: ${tier}${eff}`;
    } catch {
      // keep previous selection on transient error
    }
  }

  function candidateStatusBadge(status) {
    const raw = String(status || "candidate").toLowerCase();
    if (raw === "promoted") return { text: "已晋升", cls: "badge-emerald" };
    if (raw === "rolled_back" || raw === "rolledback") return { text: "已回滚", cls: "badge-amber" };
    if (raw === "rejected") return { text: "已拒绝", cls: "badge-rose" };
    if (raw === "evicted_duplicate" || raw === "evictedduplicate") {
      return { text: "重复淘汰", cls: "badge-subtle" };
    }
    return { text: "候选", cls: "badge-cyan" };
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
        box.appendChild(el("div", { className: "empty-hint", text: "暂无待审核的自进化候选记忆。" }));
        return;
      }
      for (const c of list) {
        const badge = candidateStatusBadge(c.status);
        const pct = (Number(c.confidence_bps || 0) / 100).toFixed(1);
        const evCount = Array.isArray(c.evidence) ? c.evidence.length : 0;
        const lesson = String(c.lesson_content || "");
        const preview = lesson.length > 220 ? `${lesson.slice(0, 220)}…` : lesson;

        const rawStatus = String(c.status || "candidate").toLowerCase();
        const isCandidate = rawStatus === "candidate";
        const isPromoted = rawStatus === "promoted";

        const gateBtn = el("button", {
          type: "button",
          className: "btn btn-secondary btn-xs",
          text: "回归门禁",
          disabled: !isCandidate,
          title: isCandidate ? "" : "仅候选状态可执行回归门禁",
        });
        const promoteBtn = el("button", {
          type: "button",
          className: "btn btn-primary btn-xs",
          text: "晋升",
          disabled: !isCandidate,
          title: isCandidate ? "" : "仅候选状态可执行晋升",
        });
        const rollbackBtn = el("button", {
          type: "button",
          className: "btn btn-ghost btn-xs",
          text: "回滚",
          disabled: !isPromoted,
          title: isPromoted ? "" : "仅已晋升状态支持回滚",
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
              diagNode.textContent = `门禁未通过（${failures.length} 项）: ${failures
                .map((f) => (typeof f === "string" ? f : JSON.stringify(f)))
                .join("; ")}`;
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
            await API.rollbackEvolvedCandidate(c.candidate_id, {
              reason: "rolled back from desktop UI",
            });
            showToast(`已回滚候选记忆：${c.topic}`);
            await refreshEvolvedCandidates();
          } catch (err) {
            showToast(`回滚失败: ${err.message}`, true);
            if (rollbackBtn.isConnected && isPromoted) rollbackBtn.disabled = false;
          }
        });

        box.appendChild(
          el("article", { className: "evolve-candidate-card" }, [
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
            el("div", { className: "evolve-candidate-actions" }, [
              gateBtn,
              promoteBtn,
              rollbackBtn,
            ]),
          ])
        );
      }
    } catch (err) {
      box.replaceChildren(
        el("div", { className: "empty-hint", text: `加载候选记忆失败: ${err.message}` })
      );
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

  Object.assign(UI, {
    parseRuleListInput,
    renderConfigAndSandbox,
    renderSkillsAndCommands,
    populatePermissionRulesForm,
    renderBgProcesses,
    refreshHarnessPanel,
    renderRecallHits,
    runExportAudit,
    refreshLspStatus,
    refreshModelTier,
    refreshEvolvedCandidates,
    runSessionReflection,
  });
})();
