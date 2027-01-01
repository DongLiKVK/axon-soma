(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { API, PANEL_LABELS, state, el, $, shortHash, showToast, provenanceBadgeInfo, fmtPct } = UI;

  let extReqSeq = 0;

  async function refreshToolsOverview() {
    try {
      const ov = await API.getTools();
      state.workspaceRoot = ov.workspace_root || "";
      const input = $("ws-root-input");
      if (input) input.value = ov.workspace_root || "";
      const base = UI.workspaceBasename(ov.workspace_root);
      const wsLabel = $("composer-workspace-label");
      if (wsLabel) wsLabel.textContent = base;
      const emptyWsLabel = $("empty-workspace-path");
      if (emptyWsLabel) {
        emptyWsLabel.textContent = base;
        emptyWsLabel.title = ov.workspace_root || "";
      }
      const quickCur = $("quick-ws-current-path");
      if (quickCur) quickCur.textContent = ov.workspace_root || "—";
      const quickInput = $("quick-ws-root-input");
      if (quickInput) quickInput.value = ov.workspace_root || "";
      const ovName = $("ws-overview-name");
      if (ovName) ovName.textContent = base || "当前工作区";
      const ovPath = $("ws-overview-path");
      if (ovPath) ovPath.textContent = ov.workspace_root || "—";
      if (ov.workspace_root && typeof UI.recordRecentWorkspace === "function") {
        UI.recordRecentWorkspace(ov.workspace_root);
      }
      if (typeof UI.renderRecentWorkspaces === "function") {
        UI.renderRecentWorkspaces();
      }
      if (typeof UI.refreshWorkspaceOverview === "function") {
        UI.refreshWorkspaceOverview();
      }
    } catch {
      // ignore
    }
  }

  function extensionHealthMeta(health) {
    if (health === "active") return { text: "已启用", cls: "badge-emerald", isolated: false };
    if (health === "disabled") return { text: "已停用", cls: "badge-subtle", isolated: false };
    if (health === "incompatible") return { text: "不兼容", cls: "badge-rose", isolated: true };
    return { text: "已降级", cls: "badge-amber", isolated: true };
  }

  function mcpStatusMeta(status) {
    if (status === "running") return { text: "MCP 运行中", cls: "badge-emerald" };
    if (status === "degraded") return { text: "MCP 已降级", cls: "badge-amber" };
    return { text: "MCP 已停用", cls: "badge-subtle" };
  }

  function syncExtImportToggleUi() {
    const details = $("ext-import-details");
    const btn = $("ext-import-toggle-btn");
    if (!details || !btn) return;
    const isOpen = Boolean(details.open);
    btn.setAttribute("aria-expanded", String(isOpen));
    btn.textContent = isOpen ? "收起清单编辑器" : "展开清单编辑器";
  }

  function bindExtensionImportToggle() {
    const details = $("ext-import-details");
    const btn = $("ext-import-toggle-btn");
    if (!details || !btn || btn.dataset.bound === "1") return;
    btn.dataset.bound = "1";
    syncExtImportToggleUi();
    btn.addEventListener("click", () => {
      details.open = !details.open;
      syncExtImportToggleUi();
      if (details.open) {
        const input = $("ext-manifest-input");
        if (input && typeof input.focus === "function") input.focus();
      }
    });
    details.addEventListener("toggle", syncExtImportToggleUi);
  }

  async function refreshExtensions() {
    bindExtensionImportToggle();
    const list = $("extensions-list");
    if (!list) return;
    const seq = ++extReqSeq;
    try {
      const ov = await API.listExtensions();
      if (seq !== extReqSeq) return;
      const badge = $("ext-contract-badge");
      if (badge) badge.textContent = `Contract v${ov.contract_version || 1}`;
      state.activeThemeTokens =
        ov.active_theme_tokens && typeof ov.active_theme_tokens === "object"
          ? ov.active_theme_tokens
          : {};
      state.activeRoutingHints = Array.isArray(ov.active_routing_hints)
        ? ov.active_routing_hints
        : [];
      UI.applyExtensionThemeTokens();

      const items = Array.isArray(ov.extensions) ? ov.extensions : [];
      if (typeof UI.renderExtensionSlots === "function") UI.renderExtensionSlots(ov);
      list.replaceChildren();
      if (state.activeRoutingHints.length) {
        const hintLines = state.activeRoutingHints.map((h) => {
          const parts = [h.extension_id];
          if (h.preferred_model) parts.push(`model=${h.preferred_model}`);
          if (h.preferred_cost_tier) parts.push(`tier=${h.preferred_cost_tier}`);
          return parts.join(" · ");
        });
        list.appendChild(
          el("div", { className: "ext-routing-hint" }, [
            el("strong", { text: "路由建议（仅提示，不覆盖当前网关）" }),
            el("div", { className: "mono", text: hintLines.join(" | ") }),
          ])
        );
      }
      if (!items.length) {
        list.appendChild(
          el("div", {
            className: "empty-hint",
            text: "尚未安装扩展。",
          })
        );
        return;
      }
      for (const ext of items) {
        const meta = extensionHealthMeta(ext.health);
        const caps = Array.isArray(ext.required_capabilities) ? ext.required_capabilities : [];
        const hasMcp = Number(ext.mcp_servers_count || 0) > 0;
        const mcpTools = Array.isArray(ext.mcp_tools) ? ext.mcp_tools : [];
        const mcpToolsCount = Number(ext.mcp_tools_count ?? mcpTools.length);
        const badgeNodes = [];
        if (hasMcp) {
          const mMeta = mcpStatusMeta(ext.mcp_runtime_status || "stopped");
          badgeNodes.push(el("span", { className: `badge ${mMeta.cls}`, text: mMeta.text }));
        }
        badgeNodes.push(el("span", { className: `badge ${meta.cls}`, text: meta.text }));

        const cardChildren = [
          el("div", { className: "card-head-inline" }, [
            el("div", { className: "ext-title-group", style: "display:flex;align-items:center;gap:6px;min-width:0;flex:1 1 auto;" }, [
              el("span", { className: "ext-title truncate", text: String(ext.name || ext.id || "未命名扩展") }),
              el("span", { className: "badge badge-subtle mono", text: `v${ext.version || "?"}` }),
            ]),
            el("div", { className: "ext-badges" }, badgeNodes),
          ]),
        ];
        if (ext.description) {
          cardChildren.push(el("div", { className: "ext-desc", text: ext.description }));
        }
        const slotsCount = Number(ext.ui_slots_count || 0);
        const metaLine = hasMcp
          ? `id=${ext.id} · v${ext.manifest_version ?? "?"} · skills=${ext.skills_count} · mcp=${ext.mcp_servers_count} · tools=${mcpToolsCount} · slots=${slotsCount}`
          : `id=${ext.id} · v${ext.manifest_version ?? "?"} · skills=${ext.skills_count} · mcp=${ext.mcp_servers_count} · slots=${slotsCount}`;
        cardChildren.push(el("div", { className: "ext-desc mono", text: metaLine }));
        if (caps.length) {
          cardChildren.push(
            el(
              "div",
              { className: "ext-caps" },
              caps.map((cap) => el("span", { className: "ext-cap-chip", text: cap }))
            )
          );
        }
        if (mcpTools.length) {
          cardChildren.push(
            el("details", { className: "ext-tools-details" }, [
              el("summary", {
                className: "ext-tools-summary",
                text: `已发现外部工具 (${mcpTools.length})`,
              }),
              el(
                "ul",
                { className: "ext-tools-list" },
                mcpTools.map((t) => el("li", { className: "ext-tool-item mono", text: t }))
              ),
            ])
          );
        }
        if (ext.diagnostic) {
          cardChildren.push(el("div", { className: "ext-diag", text: ext.diagnostic }));
        }

        const actions = el("div", { className: "ext-actions" });
        if (hasMcp && ext.health !== "incompatible") {
          const restartBtn = el("button", {
            type: "button",
            className: "btn btn-secondary btn-xs",
            text: "重启",
          });
          restartBtn.addEventListener("click", async () => {
            restartBtn.disabled = true;
            try {
              const updated = await API.restartExtension(ext.id);
              await refreshExtensions();
              await refreshToolsOverview();
              if (updated && updated.health === "degraded") {
                showToast(`${ext.id} 重启后仍降级：${updated.diagnostic || "见诊断"}`, true);
              } else {
                showToast(`已重启扩展 ${ext.id}`);
              }
            } catch (err) {
              showToast(`重启失败: ${err.message}`, true);
            } finally {
              restartBtn.disabled = false;
            }
          });
          actions.appendChild(restartBtn);
        }
        const canDisable = Boolean(ext.enabled);
        const canEnable = !meta.isolated || (hasMcp && ext.health === "degraded");
        if (canDisable || canEnable) {
          const toggleBtn = el("button", {
            type: "button",
            className: ext.enabled ? "btn btn-secondary btn-xs" : "btn btn-primary btn-xs",
            text: ext.enabled ? "停用" : "启用",
          });
          toggleBtn.addEventListener("click", async () => {
            if (toggleBtn.disabled) return;
            toggleBtn.disabled = true;
            try {
              const updated = await API.toggleExtension(ext.id, {
                enabled: !ext.enabled,
                timestamp_ms: Date.now(),
              });
              await refreshExtensions();
              await refreshToolsOverview();
              showToast(`${ext.id} 已${updated.enabled ? "启用" : "停用"}`);
            } catch (err) {
              showToast(err.message, true);
            } finally {
              if (toggleBtn.isConnected) toggleBtn.disabled = false;
            }
          });
          actions.appendChild(toggleBtn);
        }
        const removeBtn = el("button", {
          type: "button",
          className: "btn btn-ghost btn-xs",
          text: "移除",
          style: "color:var(--err);",
        });
        const confirmRemoveBtn = el("button", {
          type: "button",
          className: "btn btn-secondary btn-xs is-hidden",
          text: "确认移除",
          style: "color:var(--err);border-color:var(--err);",
          "aria-label": `确认移除扩展 ${ext.name || ext.id}`,
        });
        const cancelRemoveBtn = el("button", {
          type: "button",
          className: "btn btn-ghost btn-xs is-hidden",
          text: "取消",
        });

        const setRemoveConfirmOpen = (open) => {
          removeBtn.classList.toggle("is-hidden", open);
          confirmRemoveBtn.classList.toggle("is-hidden", !open);
          cancelRemoveBtn.classList.toggle("is-hidden", !open);
          if (open && typeof cancelRemoveBtn.focus === "function") {
            cancelRemoveBtn.focus({ preventScroll: true });
          }
        };

        removeBtn.addEventListener("click", () => {
          setRemoveConfirmOpen(true);
        });
        cancelRemoveBtn.addEventListener("click", () => {
          setRemoveConfirmOpen(false);
          if (typeof removeBtn.focus === "function") {
            removeBtn.focus({ preventScroll: true });
          }
        });
        confirmRemoveBtn.addEventListener("click", async () => {
          if (confirmRemoveBtn.disabled) return;
          confirmRemoveBtn.disabled = true;
          cancelRemoveBtn.disabled = true;
          try {
            await API.removeExtension(ext.id);
            await refreshExtensions();
            await refreshToolsOverview();
            showToast(`已移除扩展 ${ext.id}`);
          } catch (err) {
            showToast(err.message, true);
            if (confirmRemoveBtn.isConnected) {
              confirmRemoveBtn.disabled = false;
              cancelRemoveBtn.disabled = false;
              setRemoveConfirmOpen(false);
            }
          }
        });
        actions.appendChild(removeBtn);
        actions.appendChild(confirmRemoveBtn);
        actions.appendChild(cancelRemoveBtn);
        cardChildren.push(actions);

        list.appendChild(
          el(
            "article",
            { className: `ext-card${meta.isolated ? " is-isolated" : ""}` },
            cardChildren
          )
        );
      }
    } catch (err) {
      if (seq !== extReqSeq) return;
      const retryBtn = el("button", {
        type: "button",
        className: "btn btn-secondary btn-xs",
        text: "重试",
      });
      retryBtn.addEventListener("click", () => {
        void refreshExtensions();
      });
      list.replaceChildren(
        el("div", { className: "empty-hint", style: "display:flex;align-items:center;justify-content:space-between;gap:8px;flex-wrap:wrap;" }, [
          el("span", { text: `加载扩展失败: ${err.message}` }),
          retryBtn,
        ])
      );
    }
  }

  async function installSampleExtension() {
    const manifest = {
      manifest_version: 1,
      id: "rust-review-helper",
      name: "Rust 审阅助手",
      version: "1.0.0",
      description: "声明式 Skill 包示例：提供克制、最小改动的代码审阅指引。",
      required_capabilities: ["skills.v1"],
      skills: [
        {
          id: "minimal-diff",
          title: "最小改动与回归意识",
          prompt_fragment: "优先给出最小修复差异，并补充一条针对根因的回归测试。",
          trigger_hint: "审阅或修复 Rust 代码",
        },
      ],
    };
    const res = await API.installExtension({
      manifest,
      enable: true,
      timestamp_ms: Date.now(),
    });
    await refreshExtensions();
    showToast(`示例扩展 ${res.id} 状态：${res.health}`);
  }

  function syncToolFormFields() {
    const name = $("tool-name-select").value;
    const isMut = name === "write_file" || name === "run_command";
    const badge = $("tool-mode-badge");
    badge.textContent = isMut ? "需确认" : "只读";
    badge.className = isMut ? "badge badge-amber" : "badge badge-cyan";
    $("tool-arg-path").classList.toggle("is-hidden", name === "run_command");
    $("tool-arg-query").classList.toggle("is-hidden", name !== "search_text" && name !== "run_command");
    $("tool-arg-query").placeholder = name === "run_command" ? "shell command (e.g. cargo --version)" : "search query";
    $("tool-arg-content").classList.toggle("is-hidden", name !== "write_file");
  }


  bindExtensionImportToggle();

  Object.assign(UI, {
    refreshToolsOverview,
    extensionHealthMeta,
    mcpStatusMeta,
    refreshExtensions,
    installSampleExtension,
    syncToolFormFields,
  });
})();
