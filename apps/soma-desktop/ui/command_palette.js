(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { API, state, $, showToast } = UI;

  let paletteItems = [];
  let paletteActiveIdx = 0;

  async function switchPermissionModeRemote(mode) {
    const targetSid = state.activeSessionId;
    if (!targetSid) {
      showToast("请先新建或选择一个会话", true);
      return false;
    }
    try {
      const summary = await API.setPermissionMode(targetSid, mode);
      if (summary?.session_id !== targetSid || !summary.permission_mode) {
        throw new Error("服务未返回当前会话的权限状态");
      }
      mode = summary.permission_mode;
      UI.updateSessionPermission(targetSid, mode, summary.permission_customized);
      if (state.activeSessionId !== targetSid) return false;
      UI.renderSessions();
      await UI.refreshActiveDetail();
      if (state.activeSessionId !== targetSid) return false;
      const label =
        typeof UI.formatPermissionLabel === "function" ? UI.formatPermissionLabel(mode) : mode;
      showToast(`权限模式已切换：${label}`);
      return true;
    } catch (err) {
      if (state.activeSessionId !== targetSid) return false;
      showToast(`切换权限模式失败: ${err.message}`, true);
      return false;
    }
  }

  function buildPaletteCommands() {
    const nextViewMode = state.viewMode === "geek_tui" ? "studio" : "geek_tui";
    const items = [
      {
        group: "工作台",
        label: "打开代码评审台 (Split / Unified Diff)",
        hint: "Review Workbench",
        keywords: "review diff annotation 评审 批注",
        run: () => UI.openReviewWorkbench(),
      },
      {
        group: "工作台",
        label:
          state.viewMode === "geek_tui"
            ? "切换视图：Geek TUI → Studio"
            : "切换视图：Studio → Geek TUI",
        hint: "Ctrl+Shift+T",
        keywords: "view mode studio geek tui 视图",
        run: () => UI.switchViewModeRemote(nextViewMode),
      },
      {
        group: "工作台",
        label: "热交接：打开原生终端 (Open Native TUI)",
        hint: "ratatui",
        keywords: "native tui handoff 终端",
        run: () => {
          if (!state.activeSessionId) {
            showToast("请先新建或选择一个会话", true);
            return;
          }
          return UI.runOpenNativeTui();
        },
      },
      {
        group: "工作台",
        label: "打开内置命令终端 (Terminal)",
        hint: "Sandbox Shell",
        keywords: "terminal shell command 终端 命令",
        run: () => UI.setCompanionOpen(true, "terminal"),
      },
      {
        group: "工作台",
        label: "打开 / 收起右侧边栏（浏览器 / 插件 / 等待中）",
        hint: "Ctrl+.",
        keywords: "sidebar browser plugin waiting 侧边栏 浏览器 插件 等待",
        run: () => UI.toggleCompanionSidebar(),
      },
      {
        group: "工作台",
        label: "刷新客户端状态并重载扩展插件",
        hint: "Shift+点击可硬重载",
        keywords: "refresh reload plugin extension 卡死 刷新 重载 插件",
        run: () => UI.refreshClientAndPlugins(),
      },
      {
        group: "会话",
        label: "新建会话",
        hint: "New Session",
        keywords: "new chat session 新建 会话",
        run: () => UI.createQuickSession(),
      },
      {
        group: "会话",
        label: "导出审计账单",
        hint: "Audit JSON",
        keywords: "audit export 审计 账单",
        run: () => {
          if (!state.activeSessionId) {
            showToast("请先新建或选择一个会话", true);
            return;
          }
          UI.setInspectorOpen(true, "audit");
          return UI.runExportAudit();
        },
      },
      {
        group: "偏好",
        label: "切换浅色 / 深色主题",
        hint: "Theme",
        keywords: "theme dark light 主题 暗色 亮色",
        run: () => UI.toggleThemeComfort(),
      },
      {
        group: "偏好",
        label: "配置模型连接网关",
        hint: "Gateway",
        keywords: "gateway model api key 模型",
        run: () => UI.openGatewayDialog(),
      },
    ];

    const permModes = [
      ["plan_only", "仅规划（不修改文件）"],
      ["safe_auto", "安全自动（读自动 / 写审批）"],
      ["auto_edit", "自动编辑（复合命令需确认）"],
      ["full_auto", "沙箱全自动（本会话自动编辑和执行前台命令，越界阻断）"],
      ["ask_all", "全部询问（严格逐项确认）"],
    ];
    for (const [mode, desc] of permModes) {
      items.push({
        group: "权限模式",
        label: `切换权限：${mode} · ${desc}`,
        hint: mode,
        keywords: `permission mode 权限 ${mode}`,
        run: () => switchPermissionModeRemote(mode),
      });
    }

    for (const s of state.sessions || []) {
      const meta = UI.getSessionMeta(s.session_id);
      const cache =
        typeof meta.cacheHitRatePct === "number" && !Number.isNaN(meta.cacheHitRatePct)
          ? `缓存 ${meta.cacheHitRatePct.toFixed(0)}%`
          : "缓存 —";
      items.push({
        group: "切换会话",
        label: `${s.session_id}${s.session_id === state.activeSessionId ? " (当前)" : ""}`,
        hint: `${s.permission_mode || meta.permissionMode || "safe_auto"} · ${cache}`,
        keywords: `session switch 切换 会话 ${s.session_id}`,
        run: () => UI.selectSession(s.session_id),
      });
    }
    return items;
  }

  function executePaletteItem(item) {
    const dlg = $("command-palette-dialog");
    if (dlg && dlg.open) dlg.close();
    if (item && typeof item.run === "function") {
      Promise.resolve(item.run()).catch((err) => showToast(err.message, true));
    }
  }

  function renderCommandPalette(query) {
    const list = $("cmd-palette-list");
    if (!list) return;
    const q = String(query || "").trim().toLowerCase();
    const all = buildPaletteCommands();
    paletteItems = q
      ? all.filter((it) =>
          `${it.group} ${it.label} ${it.hint} ${it.keywords}`.toLowerCase().includes(q)
        )
      : all;
    if (paletteActiveIdx >= paletteItems.length) paletteActiveIdx = 0;
    if (paletteActiveIdx < 0) paletteActiveIdx = 0;

    list.replaceChildren();
    if (!paletteItems.length) {
      list.appendChild(UI.el("div", { className: "empty-hint cmd-palette-empty", text: "无匹配命令" }));
      return;
    }

    let lastGroup = null;
    paletteItems.forEach((item, idx) => {
      if (item.group !== lastGroup) {
        lastGroup = item.group;
        list.appendChild(UI.el("div", { className: "cmd-palette-group", text: item.group }));
      }
      const btn = UI.el(
        "button",
        {
          type: "button",
          className: `cmd-palette-item${idx === paletteActiveIdx ? " is-selected" : ""}`,
          role: "option",
          "aria-selected": String(idx === paletteActiveIdx),
        },
        [
          UI.el("span", { className: "cmd-palette-label truncate", text: item.label }),
          UI.el("span", { className: "cmd-palette-hint mono", text: item.hint }),
        ]
      );
      btn.addEventListener("mouseenter", () => {
        paletteActiveIdx = idx;
        list.querySelectorAll(".cmd-palette-item").forEach((n, i) => {
          n.classList.toggle("is-selected", i === idx);
          n.setAttribute("aria-selected", String(i === idx));
        });
      });
      btn.addEventListener("click", () => executePaletteItem(item));
      list.appendChild(btn);
    });

    const activeEl = list.querySelector(".cmd-palette-item.is-selected");
    if (activeEl && typeof activeEl.scrollIntoView === "function") {
      activeEl.scrollIntoView({ block: "nearest" });
    }
  }

  function openCommandPalette(initialQuery) {
    const dlg = $("command-palette-dialog");
    const input = $("cmd-palette-input");
    if (!dlg || typeof dlg.showModal !== "function") return;
    paletteActiveIdx = 0;
    if (input) input.value = initialQuery || "";
    renderCommandPalette(initialQuery || "");
    if (!dlg.open) dlg.showModal();
    if (input) {
      input.focus();
      input.select();
    }
  }

  function bindCommandPaletteEvents() {
    const dlg = $("command-palette-dialog");
    const input = $("cmd-palette-input");
    const closeBtn = $("btn-close-command-palette");
    if (closeBtn && dlg) closeBtn.addEventListener("click", () => dlg.close());
    if (dlg) {
      dlg.addEventListener("close", () => {
        dlg.returnValue = "";
      });
      UI.setupDialogLightDismiss(dlg);
    }
    if (input) {
      input.addEventListener("input", () => {
        paletteActiveIdx = 0;
        renderCommandPalette(input.value);
      });
      input.addEventListener("keydown", (e) => {
        if (e.key === "ArrowDown") {
          e.preventDefault();
          if (paletteItems.length) {
            paletteActiveIdx = (paletteActiveIdx + 1) % paletteItems.length;
            renderCommandPalette(input.value);
          }
        } else if (e.key === "ArrowUp") {
          e.preventDefault();
          if (paletteItems.length) {
            paletteActiveIdx = (paletteActiveIdx - 1 + paletteItems.length) % paletteItems.length;
            renderCommandPalette(input.value);
          }
        } else if (e.key === "Enter") {
          e.preventDefault();
          if (e.isComposing || e.keyCode === 229) return;
          if (paletteItems[paletteActiveIdx]) {
            executePaletteItem(paletteItems[paletteActiveIdx]);
          }
        }
      });
    }
  }


  Object.assign(UI, {
    switchPermissionModeRemote,
    openCommandPalette,
    bindCommandPaletteEvents,
  });
})();
