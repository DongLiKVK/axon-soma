(() => {
  "use strict";
  const UI = (window.SomaUI = window.SomaUI || {});
  const { el, $ } = UI;

  let initialized = false;
  let schedListEl = null;
  let goalListEl = null;

  function toast(msg, isError) {
    if (typeof UI.showToast === "function") UI.showToast(msg, isError);
  }

  function fmtTime(ms) {
    if (!ms) return "暂无";
    try {
      return new Date(Number(ms)).toLocaleString();
    } catch {
      return String(ms);
    }
  }

  function fmtPermLabel(mode) {
    const map = {
      plan_only: "只读",
      safe_auto: "智能护栏",
      auto_edit: "自动放行",
      ask_all: "每次确认",
      bypass: "免确认",
    };
    return map[String(mode || "")] || String(mode || "默认");
  }

  function fmtCostTier(tier) {
    const map = { free_pool: "免费池", paid_low: "低价档", paid_mid: "标准档", paid_high: "旗舰档" };
    return map[String(tier || "")] || String(tier || "免费池");
  }

  function goalBadgeInfo(status) {
    switch (status) {
      case "running":
        return { text: "运行中", cls: "badge-emerald" };
      case "verifying":
        return { text: "验证中", cls: "badge-emerald" };
      case "completed":
        return { text: "已完成", cls: "badge-emerald" };
      case "paused":
        return { text: "已暂停", cls: "badge-amber" };
      case "halted":
        return { text: "已熔断", cls: "badge-rose" };
      default:
        return { text: "待启动", cls: "badge-subtle" };
    }
  }

  function clearNode(node) {
    if (!node) return;
    while (node.firstChild) node.removeChild(node.firstChild);
  }

  function renderSchedules(items) {
    clearNode(schedListEl);
    if (!items.length) {
      schedListEl.appendChild(el("div", { className: "empty-hint", text: "暂无定时任务。" }));
      return;
    }
    for (const s of items) {
      const badgeCls = s.enabled ? "badge-emerald" : "badge-subtle";
      const badgeText = s.enabled ? "已启用" : "已停用";
      const exprText = s.cron_expr ? `Cron: ${s.cron_expr}` : `一次性: ${fmtTime(s.run_at_ms)}`;
      const capText = s.max_runs ? `${s.run_count}/${s.max_runs}` : `${s.run_count}/∞`;

      const toggleBtn = el("button", {
        type: "button",
        className: "btn btn-ghost btn-xs",
        text: s.enabled ? "停用" : "启用",
      });
      toggleBtn.addEventListener("click", async () => {
        try {
          await window.SomaAPI.toggleSchedule(s.id, { enabled: !s.enabled });
          await refreshAutomationPanel();
        } catch (err) {
          toast(`切换失败: ${err.message}`, true);
        }
      });

      const runBtn = el("button", {
        type: "button",
        className: "btn btn-ghost btn-xs",
        text: "立即执行",
      });
      runBtn.addEventListener("click", async () => {
        try {
          await window.SomaAPI.runSchedule(s.id);
          toast(`已触发: ${s.name}`);
          await refreshAutomationPanel();
        } catch (err) {
          toast(`执行失败: ${err.message}`, true);
        }
      });

      const delBtn = el("button", {
        type: "button",
        className: "btn btn-ghost btn-xs auto-btn-danger",
        text: "删除",
      });
      delBtn.addEventListener("click", async () => {
        try {
          await window.SomaAPI.deleteSchedule(s.id);
          toast(`已删除: ${s.name}`);
          await refreshAutomationPanel();
        } catch (err) {
          toast(`删除失败: ${err.message}`, true);
        }
      });

      const card = el("div", { className: "auto-item" }, [
        el("div", { className: "card-head-inline" }, [
          el("span", { className: "auto-item-title truncate", text: s.name }),
          el("span", { className: `badge ${badgeCls}`, text: badgeText }),
        ]),
        el("div", { className: "auto-item-meta", text: `${exprText} · 次数 ${capText} · ${fmtPermLabel(s.permission_mode)}` }),
        el("div", { className: "auto-item-prompt", text: s.prompt }),
        el("div", { className: "auto-item-meta", text: `下次触发: ${fmtTime(s.next_run_ms)} · 上次: ${fmtTime(s.last_run_ms)}` }),
        el("div", { className: "auto-item-actions" }, [toggleBtn, runBtn, delBtn]),
      ]);
      schedListEl.appendChild(card);
    }
  }

  function renderGoals(items) {
    clearNode(goalListEl);
    if (!items.length) {
      goalListEl.appendChild(el("div", { className: "empty-hint", text: "暂无目标循环。" }));
      return;
    }
    for (const g of items) {
      const info = goalBadgeInfo(g.status);
      const isTerminal = g.status === "completed" || g.status === "halted";
      const budgetText = g.budget_cap_tokens ? `${g.tokens_used}/${g.budget_cap_tokens}` : `${g.tokens_used}/∞`;

      const actions = [];
      if (g.status === "pending" || g.status === "paused") {
        const btn = el("button", { type: "button", className: "btn btn-ghost btn-xs", text: g.status === "pending" ? "启动" : "恢复" });
        btn.addEventListener("click", async () => {
          try {
            await window.SomaAPI.resumeGoal(g.id);
            await refreshAutomationPanel();
          } catch (err) {
            toast(`操作失败: ${err.message}`, true);
          }
        });
        actions.push(btn);
      }
      if (!isTerminal && g.status !== "paused") {
        const btn = el("button", { type: "button", className: "btn btn-ghost btn-xs", text: "暂停" });
        btn.addEventListener("click", async () => {
          try {
            await window.SomaAPI.pauseGoal(g.id);
            await refreshAutomationPanel();
          } catch (err) {
            toast(`暂停失败: ${err.message}`, true);
          }
        });
        actions.push(btn);
      }
      if (!isTerminal) {
        const btn = el("button", { type: "button", className: "btn btn-ghost btn-xs auto-btn-danger", text: "停止" });
        btn.addEventListener("click", async () => {
          try {
            await window.SomaAPI.stopGoal(g.id);
            await refreshAutomationPanel();
          } catch (err) {
            toast(`停止失败: ${err.message}`, true);
          }
        });
        actions.push(btn);
      }

      const children = [
        el("div", { className: "card-head-inline" }, [
          el("span", { className: "auto-item-title truncate", text: g.title }),
          el("span", { className: `badge ${info.cls}`, text: info.text }),
        ]),
        el("div", { className: "auto-item-prompt", text: g.objective }),
        el("div", {
          className: "auto-item-meta",
          text: `迭代 ${g.iteration}/${g.max_iterations} · 失败 ${g.consecutive_failures}/${g.max_consecutive_failures} · 用量 ${budgetText} · ${fmtCostTier(g.cost_tier)}`,
        }),
      ];
      if (g.verify_command) {
        children.push(el("div", { className: "auto-item-meta mono", text: `验证: ${g.verify_command}` }));
      }
      if (g.halt_reason) {
        children.push(el("div", { className: "auto-halt-note", text: `停止原因: ${g.halt_reason}` }));
      }
      if (actions.length) {
        children.push(el("div", { className: "auto-item-actions" }, actions));
      }
      goalListEl.appendChild(el("div", { className: "auto-item" }, children));
    }
  }

  function buildScheduleCard() {
    const refreshBtn = el("button", { type: "button", className: "btn btn-ghost btn-xs", text: "刷新" });
    refreshBtn.addEventListener("click", () => refreshAutomationPanel());

    const nameIn = el("input", { type: "text", id: "auto-sched-name", placeholder: "任务名称", required: true });
    const cronIn = el("input", { type: "text", id: "auto-sched-cron", className: "mono", placeholder: "Cron 如 */15 * * * *" });
    const runAtIn = el("input", { type: "datetime-local", id: "auto-sched-run-at" });
    const maxRunsIn = el("input", { type: "number", id: "auto-sched-max-runs", min: "1", placeholder: "最大次数(可选)" });
    const modeSel = el("select", { id: "auto-sched-mode" }, [
      el("option", { value: "safe_auto", text: "safe_auto（默认）" }),
      el("option", { value: "plan_only", text: "plan_only" }),
    ]);
    const promptIn = el("textarea", { id: "auto-sched-prompt", rows: "2", placeholder: "触发时发送的指令提示词", required: true });
    const submitBtn = el("button", { type: "submit", className: "btn btn-primary btn-xs", text: "创建定时任务" });

    const form = el("form", { className: "dialog-form auto-form" }, [
      el("div", { className: "gw-field" }, [el("label", { htmlFor: "auto-sched-name", text: "名称" }), nameIn]),
      el("div", { className: "auto-form-grid" }, [
        el("div", { className: "gw-field" }, [el("label", { htmlFor: "auto-sched-cron", text: "Cron（5 字段 UTC）" }), cronIn]),
        el("div", { className: "gw-field" }, [el("label", { htmlFor: "auto-sched-run-at", text: "或一次性时间" }), runAtIn]),
        el("div", { className: "gw-field" }, [el("label", { htmlFor: "auto-sched-max-runs", text: "最大次数" }), maxRunsIn]),
        el("div", { className: "gw-field" }, [el("label", { htmlFor: "auto-sched-mode", text: "权限模式" }), modeSel]),
      ]),
      el("div", { className: "gw-field" }, [el("label", { htmlFor: "auto-sched-prompt", text: "指令" }), promptIn]),
      submitBtn,
    ]);

    form.addEventListener("submit", async (ev) => {
      ev.preventDefault();
      const cronVal = cronIn.value.trim();
      const runAtVal = runAtIn.value ? Date.parse(runAtIn.value) : null;
      const maxRunsVal = maxRunsIn.value ? Number.parseInt(maxRunsIn.value, 10) : null;
      const payload = {
        name: nameIn.value.trim(),
        prompt: promptIn.value.trim(),
        cron_expr: cronVal || null,
        run_at_ms: Number.isFinite(runAtVal) ? runAtVal : null,
        max_runs: Number.isFinite(maxRunsVal) && maxRunsVal > 0 ? maxRunsVal : null,
        permission_mode: modeSel.value,
      };
      if (submitBtn.disabled) return;
      submitBtn.disabled = true;
      try {
        await window.SomaAPI.createSchedule(payload);
        form.reset();
        toast("定时任务已创建");
        await refreshAutomationPanel();
      } catch (err) {
        toast(`创建失败: ${err.message}`, true);
      } finally {
        submitBtn.disabled = false;
      }
    });

    schedListEl = el("div", { className: "auto-list", id: "auto-schedules-list" });
    return el("div", { className: "inspector-card" }, [
      el("div", { className: "card-head-inline" }, [el("h3", { text: "定时任务 (Cron / One-Shot)" }), refreshBtn]),
      form,
      el("div", { className: "subhead", text: "已登记任务" }),
      schedListEl,
    ]);
  }

  function buildGoalCard() {
    const titleIn = el("input", { type: "text", id: "auto-goal-title", placeholder: "目标标题", required: true });
    const objIn = el("textarea", { id: "auto-goal-objective", rows: "2", placeholder: "期望达成的可验证目标", required: true });
    const cmdIn = el("input", { type: "text", id: "auto-goal-verify", className: "mono", placeholder: "验证命令(可选)" });
    const maxIterIn = el("input", { type: "number", id: "auto-goal-max-iter", min: "1", value: "10" });
    const maxFailIn = el("input", { type: "number", id: "auto-goal-max-fail", min: "1", value: "3" });
    const budgetIn = el("input", { type: "number", id: "auto-goal-budget", min: "1", placeholder: "Token 上限(可选)" });
    const submitBtn = el("button", { type: "submit", className: "btn btn-primary btn-xs", text: "创建目标循环" });

    const form = el("form", { className: "dialog-form auto-form" }, [
      el("div", { className: "gw-field" }, [el("label", { htmlFor: "auto-goal-title", text: "标题" }), titleIn]),
      el("div", { className: "gw-field" }, [el("label", { htmlFor: "auto-goal-objective", text: "目标描述" }), objIn]),
      el("div", { className: "auto-form-grid" }, [
        el("div", { className: "gw-field" }, [el("label", { htmlFor: "auto-goal-verify", text: "验证命令" }), cmdIn]),
        el("div", { className: "gw-field" }, [el("label", { htmlFor: "auto-goal-budget", text: "Token 上限" }), budgetIn]),
        el("div", { className: "gw-field" }, [el("label", { htmlFor: "auto-goal-max-iter", text: "最大迭代" }), maxIterIn]),
        el("div", { className: "gw-field" }, [el("label", { htmlFor: "auto-goal-max-fail", text: "连续失败熔断" }), maxFailIn]),
      ]),
      el("div", { className: "auto-item-meta", text: "固定算力档位: free_pool · 禁止 bypass 权限" }),
      submitBtn,
    ]);

    form.addEventListener("submit", async (ev) => {
      ev.preventDefault();
      const maxIter = Number.parseInt(maxIterIn.value, 10);
      const maxFail = Number.parseInt(maxFailIn.value, 10);
      const budget = budgetIn.value ? Number.parseInt(budgetIn.value, 10) : null;
      const payload = {
        title: titleIn.value.trim(),
        objective: objIn.value.trim(),
        verify_command: cmdIn.value.trim() || null,
        max_iterations: Number.isFinite(maxIter) && maxIter > 0 ? maxIter : 10,
        max_consecutive_failures: Number.isFinite(maxFail) && maxFail > 0 ? maxFail : 3,
        budget_cap_tokens: Number.isFinite(budget) && budget > 0 ? budget : null,
      };
      if (submitBtn.disabled) return;
      submitBtn.disabled = true;
      try {
        await window.SomaAPI.createGoal(payload);
        form.reset();
        maxIterIn.value = "10";
        maxFailIn.value = "3";
        toast("目标循环已创建");
        await refreshAutomationPanel();
      } catch (err) {
        toast(`创建失败: ${err.message}`, true);
      } finally {
        submitBtn.disabled = false;
      }
    });

    goalListEl = el("div", { className: "auto-list", id: "auto-goals-list" });
    return el("div", { className: "inspector-card" }, [
      el("div", { className: "card-head-inline" }, [el("h3", { text: "持续目标循环 (Goal Loop)" })]),
      form,
      el("div", { className: "subhead", text: "目标队列" }),
      goalListEl,
    ]);
  }

  function initAutomationPanel() {
    if (initialized) return;
    const pane = $("pane-automation");
    if (!pane) return;
    clearNode(pane);
    pane.appendChild(buildScheduleCard());
    pane.appendChild(buildGoalCard());
    initialized = true;
  }

  async function refreshAutomationPanel() {
    if (!initialized) initAutomationPanel();
    if (!schedListEl || !goalListEl || !window.SomaAPI) return;
    const [schedRes, goalRes] = await Promise.allSettled([
      window.SomaAPI.listSchedules(),
      window.SomaAPI.listGoals(),
    ]);
    const errors = [];
    if (schedRes.status === "fulfilled") {
      renderSchedules((schedRes.value && schedRes.value.schedules) || []);
    } else {
      errors.push(`定时任务: ${schedRes.reason ? schedRes.reason.message : "unknown"}`);
    }
    if (goalRes.status === "fulfilled") {
      renderGoals((goalRes.value && goalRes.value.goals) || []);
    } else {
      errors.push(`目标循环: ${goalRes.reason ? goalRes.reason.message : "unknown"}`);
    }
    if (errors.length) {
      toast(`加载自动化列表部分失败: ${errors.join("；")}`, true);
    }
  }

  Object.assign(UI, {
    initAutomationPanel,
    refreshAutomationPanel,
  });
})();
