(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { API, ALLOWED_IMAGE_TYPES, state, $, showToast } = UI;

  let globalErrorBoundaryInstalled = false;

  const NARROW_EXCLUSION_WIDTH = 1040;
  const REDUCE_MOTION_KEY = "synoe.reduce_motion";
  let enforcingNarrowExcl = false;
  let narrowExclObserver = null;
  let streamAnchorObserver = null;

  function isNarrowViewport() {
    return window.innerWidth <= NARROW_EXCLUSION_WIDTH;
  }

  function isLeftRailOpen() {
    const rail = $("left-rail");
    return Boolean(rail && !rail.classList.contains("is-collapsed"));
  }

  function isCompanionSidebarOpen() {
    const side = $("companion-sidebar");
    return Boolean(side && !side.classList.contains("is-collapsed"));
  }

  function enforceNarrowExclusion(preferred) {
    if (enforcingNarrowExcl || !isNarrowViewport() || state.viewMode === "geek_tui") return;
    if (!isLeftRailOpen() || !isCompanionSidebarOpen()) return;
    enforcingNarrowExcl = true;
    try {
      if (preferred === "companion") {
        if (typeof UI.setSidebarCollapsed === "function") UI.setSidebarCollapsed(true);
      } else {
        if (typeof UI.setCompanionOpen === "function") UI.setCompanionOpen(false);
      }
    } finally {
      enforcingNarrowExcl = false;
    }
  }

  function installNarrowExclusionObserver() {
    if (narrowExclObserver || typeof MutationObserver !== "function") return;
    const rail = $("left-rail");
    const side = $("companion-sidebar");
    if (!rail && !side) return;
    let lastLeftOpen = isLeftRailOpen();
    let lastCompOpen = isCompanionSidebarOpen();
    narrowExclObserver = new MutationObserver(() => {
      const leftOpen = isLeftRailOpen();
      const compOpen = isCompanionSidebarOpen();
      if (!enforcingNarrowExcl && isNarrowViewport() && state.viewMode !== "geek_tui") {
        if (leftOpen && !lastLeftOpen && compOpen) {
          enforceNarrowExclusion("left");
        } else if (compOpen && !lastCompOpen && leftOpen) {
          enforceNarrowExclusion("companion");
        }
      }
      lastLeftOpen = isLeftRailOpen();
      lastCompOpen = isCompanionSidebarOpen();
    });
    if (rail) {
      narrowExclObserver.observe(rail, { attributes: true, attributeFilter: ["class"] });
    }
    if (side) {
      narrowExclObserver.observe(side, { attributes: true, attributeFilter: ["class"] });
    }
  }

  function readStoredReduceMotion() {
    try {
      const val = localStorage.getItem(REDUCE_MOTION_KEY);
      if (val === "true") return true;
      if (val === "false") return false;
    } catch {}
    return null;
  }

  function getSystemReduceMotion() {
    return Boolean(
      window.matchMedia && window.matchMedia("(prefers-reduced-motion: reduce)").matches
    );
  }

  function getEffectiveReduceMotion() {
    const stored = readStoredReduceMotion();
    return stored !== null ? stored : getSystemReduceMotion();
  }

  function applyReduceMotionPreference(reduced, opts) {
    const flag = Boolean(reduced);
    if (opts && opts.persist) {
      try {
        localStorage.setItem(REDUCE_MOTION_KEY, flag ? "true" : "false");
      } catch {}
    }
    document.documentElement.dataset.reduceMotion = flag ? "true" : "false";
    const btn = $("btn-toggle-reduce-motion");
    if (btn) btn.setAttribute("aria-checked", String(flag));
    const hint = $("menu-reduce-motion-hint");
    if (hint) hint.textContent = flag ? "开" : "关";
    window.dispatchEvent(new CustomEvent("synoe:motion-pref-change", { detail: { reduced: flag } }));
    if (UI.BrandMotion && typeof UI.BrandMotion.setReducedMotion === "function") {
      UI.BrandMotion.setReducedMotion(flag);
    }
  }

  function bindReduceMotionToggle() {
    applyReduceMotionPreference(getEffectiveReduceMotion(), { persist: false });
    const btn = $("btn-toggle-reduce-motion");
    if (btn) {
      btn.addEventListener("click", () => {
        const next = !getEffectiveReduceMotion();
        applyReduceMotionPreference(next, { persist: true });
      });
    }
    if (window.matchMedia) {
      const rmMql = window.matchMedia("(prefers-reduced-motion: reduce)");
      rmMql.addEventListener("change", (e) => {
        if (readStoredReduceMotion() === null) {
          applyReduceMotionPreference(Boolean(e.matches), { persist: false });
        }
      });
    }
    window.addEventListener("storage", (e) => {
      if (e.key === REDUCE_MOTION_KEY) {
        applyReduceMotionPreference(getEffectiveReduceMotion(), { persist: false });
      }
    });
  }

  function openLeftRailRespectingNarrow() {
    if (isNarrowViewport() && isCompanionSidebarOpen()) {
      enforcingNarrowExcl = true;
      try {
        if (typeof UI.setCompanionOpen === "function") UI.setCompanionOpen(false);
      } finally {
        enforcingNarrowExcl = false;
      }
    }
    UI.setSidebarCollapsed(false);
  }

  function toggleCompanionRespectingNarrow() {
    const willOpen = !isCompanionSidebarOpen();
    if (willOpen && isNarrowViewport() && isLeftRailOpen()) {
      enforcingNarrowExcl = true;
      try {
        UI.setSidebarCollapsed(true);
      } finally {
        enforcingNarrowExcl = false;
      }
    }
    if (typeof UI.toggleCompanionSidebar === "function") UI.toggleCompanionSidebar();
  }

  function postNativeWindowControl(action) {
    if (!window.ipc || typeof window.ipc.postMessage !== "function") return;
    try {
      window.ipc.postMessage(JSON.stringify({ type: "window_control", action }));
    } catch {}
  }

  function initNativeWindowChrome() {
    const nativeWin = window.__SOMA_NATIVE_WINDOW__;
    if (
      !nativeWin ||
      !nativeWin.customTitlebar ||
      !window.ipc ||
      typeof window.ipc.postMessage !== "function"
    ) {
      return;
    }
    document.documentElement.dataset.nativeWindow = "true";

    const maxBtn = $("btn-win-maximize");
    const applyMaximizedUi = (maximized) => {
      const flag = Boolean(maximized);
      document.documentElement.dataset.windowMaximized = String(flag);
      if (maxBtn) {
        const label = flag ? "还原" : "最大化";
        maxBtn.title = label;
        maxBtn.setAttribute("aria-label", label);
        maxBtn.setAttribute("aria-pressed", String(flag));
      }
    };

    applyMaximizedUi(Boolean(nativeWin.maximized));
    window.addEventListener("soma:window-state", (e) => {
      applyMaximizedUi(Boolean(e && e.detail && e.detail.maximized));
    });

    const minBtn = $("btn-win-minimize");
    if (minBtn) minBtn.addEventListener("click", () => postNativeWindowControl("minimize"));
    if (maxBtn) maxBtn.addEventListener("click", () => postNativeWindowControl("toggle_maximize"));
    const closeBtn = $("btn-win-close");
    if (closeBtn) closeBtn.addEventListener("click", () => postNativeWindowControl("close"));

    document.addEventListener("mousedown", (e) => {
      if (e.button !== 0) return;
      const target = e.target;
      if (!target || typeof target.closest !== "function") return;
      const dragRegion = target.closest("[data-win-drag='true']");
      if (!dragRegion) return;
      if (
        target.closest(
          "button, a, input, select, textarea, summary, [role='button'], [role='tab'], [contenteditable], .win-controls, .drawer-resizer, .companion-resizer"
        )
      ) {
        return;
      }
      if (e.detail >= 2) {
        e.preventDefault();
        postNativeWindowControl("toggle_maximize");
      } else if (e.detail === 1) {
        postNativeWindowControl("drag");
      }
    });

    if (typeof UI.syncNativeWindowTheme === "function") {
      UI.syncNativeWindowTheme();
    }
  }

  function bindEvents() {
    UI.bindDefaultPermissionDrawer();
    initNativeWindowChrome();
    const osDark = window.matchMedia ? window.matchMedia("(prefers-color-scheme: dark)").matches : true;
    UI.syncThemeControls(UI.currentThemeChoice(), osDark);

    $("btn-theme-toggle").addEventListener("click", UI.toggleThemeComfort);
    document.querySelectorAll("[data-theme-choice]").forEach((btn) => {
      btn.addEventListener("click", () => UI.setThemeOverride(btn.dataset.themeChoice));
    });
    window.addEventListener("storage", (e) => {
      if (e.key === "color-scheme") {
        const meta = document.querySelector('meta[name="color-scheme"]');
        const choice = UI.currentThemeChoice();
        if (meta) meta.content = choice === "system" ? "light dark" : choice;
        UI.syncThemeControls(choice, UI.effectiveIsDark());
      }
    });

    const brandStudioBtn = $("btn-brand-mode-studio");
    if (brandStudioBtn) {
      brandStudioBtn.addEventListener("click", () => UI.switchViewModeRemote("geek_tui"));
    }
    const brandGeekBtn = $("btn-brand-mode-geek");
    if (brandGeekBtn) {
      brandGeekBtn.addEventListener("click", () => UI.switchViewModeRemote("studio"));
    }
    const railRefreshBtn = $("btn-rail-refresh");
    if (railRefreshBtn) {
      railRefreshBtn.addEventListener("click", (e) => {
        UI.refreshClientAndPlugins({ hardReload: Boolean(e.shiftKey) });
      });
    }
    const sidebarBtn = $("btn-toggle-sidebar");
    if (sidebarBtn) sidebarBtn.addEventListener("click", () => UI.setSidebarCollapsed(true));
    const expandSidebarBtn = $("btn-expand-sidebar");
    if (expandSidebarBtn) expandSidebarBtn.addEventListener("click", openLeftRailRespectingNarrow);
    installNarrowExclusionObserver();
    window.addEventListener("resize", () => {
      enforceNarrowExclusion("left");
    });

    const quickNewBtn = $("btn-quick-new-chat");
    if (quickNewBtn) quickNewBtn.addEventListener("click", () => UI.createQuickSession());
    const stageNewBtn = $("btn-stage-new-chat");
    if (stageNewBtn) stageNewBtn.addEventListener("click", () => UI.createQuickSession());

    const sandboxPill = $("sandbox-boundary-pill");
    if (sandboxPill) {
      sandboxPill.addEventListener("click", () => {
        UI.setInspectorOpen(true, "harness");
        UI.refreshHarnessPanel();
      });
    }
    const geekSandboxPill = $("geek-sandbox-pill");
    if (geekSandboxPill) {
      geekSandboxPill.addEventListener("click", async () => {
        if (state.viewMode === "geek_tui" && typeof UI.switchViewModeRemote === "function") {
          await UI.switchViewModeRemote("studio");
          if (state.viewMode !== "studio") return;
        }
        UI.setInspectorOpen(true, "harness");
      });
    }

    document.querySelectorAll("[data-usage-filter]").forEach((btn) => {
      btn.addEventListener("click", () => {
        UI.setUsageProvenanceFilter(btn.dataset.usageFilter || "all");
      });
    });

    const navChat = $("nav-chat");
    if (navChat) {
      navChat.addEventListener("click", () => {
        UI.setInspectorOpen(false);
        const input = $("studio-input");
        if (input && typeof input.focus === "function") input.focus();
      });
    }
    const navControl = $("nav-control");
    if (navControl) navControl.addEventListener("click", () => UI.setInspectorOpen(true, "tokens"));
    const navMemory = $("nav-memory");
    if (navMemory) navMemory.addEventListener("click", () => UI.setInspectorOpen(true, "memory"));
    const navTools = $("nav-tools");
    if (navTools) navTools.addEventListener("click", () => UI.setInspectorOpen(true, "tools"));
    const navDispatch = $("nav-dispatch");
    if (navDispatch) navDispatch.addEventListener("click", () => UI.setInspectorOpen(true, "dispatch"));
    const navGeek = $("nav-geek");
    if (navGeek) navGeek.addEventListener("click", () => UI.switchViewModeRemote("geek_tui"));

    const hideComposerAddPopover = () => {
      const pop = $("composer-add-popover");
      if (pop && typeof pop.hidePopover === "function" && pop.matches(":popover-open")) {
        pop.hidePopover();
      }
    };

    const captureAndAttach = async (mode) => {
      hideComposerAddPopover();
      const originSid = state.activeSessionId;
      const originEpoch = typeof UI.getAttachmentEpoch === "function"
        ? UI.getAttachmentEpoch(originSid)
        : 0;
      const isEpochStale = () =>
        Boolean(
          originSid &&
            typeof UI.getAttachmentEpoch === "function" &&
            UI.getAttachmentEpoch(originSid) !== originEpoch
        );
      showToast(mode === "fullscreen" ? "正在截取全屏…" : "正在启动框选截图…（按 Esc 取消）");
      try {
        const res = await API.captureScreenshot(mode);
        if (isEpochStale()) return;
        if (!res || res.cancelled) {
          if (state.activeSessionId === originSid) showToast("已取消截图");
          return;
        }
        if (!res.ok || !res.data_base64) {
          if (state.activeSessionId === originSid) {
            showToast((res && res.error) || "截图失败", true);
          }
          return;
        }
        const mediaType = res.media_type || "image/png";
        const filename = res.filename || `screenshot-${Date.now()}.png`;
        const meta = await API.uploadAttachment({
          filename,
          media_type: mediaType,
          data_base64: res.data_base64,
        });
        if (isEpochStale()) return;
        const dataUrl = `data:${mediaType};base64,${res.data_base64}`;
        const item = {
          id: meta.id,
          filename: meta.filename || filename,
          media_type: meta.media_type || mediaType,
          data_url: dataUrl,
        };
        let committed = false;
        if (typeof UI.commitSessionImageAttachment === "function") {
          committed = Boolean(UI.commitSessionImageAttachment(originSid, originEpoch, null, item));
        } else if (state.activeSessionId === originSid) {
          state.stagedAttachments.push({ ...item, sessionId: originSid, draftEpoch: originEpoch });
          if (typeof UI.renderStagedAttachments === "function") UI.renderStagedAttachments();
          if (typeof UI.syncComposerSendState === "function") UI.syncComposerSendState();
          committed = true;
        }
        if (committed) {
          showToast(
            state.activeSessionId === originSid
              ? `已附加截图：${item.filename}`
              : `截图已存入原会话 ${originSid}：${item.filename}`
          );
        }
      } catch (err) {
        if (state.activeSessionId === originSid) {
          showToast(`截图附加失败: ${err.message}`, true);
        }
      }
    };

    const capRegionBtn = $("btn-composer-capture-region");
    if (capRegionBtn) capRegionBtn.addEventListener("click", () => captureAndAttach("region"));
    const capFullBtn = $("btn-composer-capture-full");
    if (capFullBtn) capFullBtn.addEventListener("click", () => captureAndAttach("fullscreen"));
    const addImgBtn = $("btn-composer-add-image");
    if (addImgBtn) {
      addImgBtn.addEventListener("click", () => {
        hideComposerAddPopover();
        const attachInput = $("composer-attachment-input");
        if (attachInput) attachInput.click();
      });
    }
    const addTermBtn = $("btn-composer-add-terminal");
    if (addTermBtn) {
      addTermBtn.addEventListener("click", () => {
        hideComposerAddPopover();
        if (typeof UI.setCompanionOpen === "function") UI.setCompanionOpen(true, "terminal");
      });
    }
    const addToolsBtn = $("btn-composer-add-tools");
    if (addToolsBtn) {
      addToolsBtn.addEventListener("click", () => {
        hideComposerAddPopover();
        UI.setInspectorOpen(true, "tools");
      });
    }

    const notifyToggle = $("toggle-desktop-notify");
    if (notifyToggle) {
      try {
        const saved = localStorage.getItem("soma.desktopNotify");
        state.desktopNotifyEnabled = saved === null ? true : saved === "true";
      } catch {
        state.desktopNotifyEnabled = true;
      }
      notifyToggle.checked = Boolean(state.desktopNotifyEnabled);
      notifyToggle.addEventListener("change", () => {
        state.desktopNotifyEnabled = Boolean(notifyToggle.checked);
        try {
          localStorage.setItem("soma.desktopNotify", String(state.desktopNotifyEnabled));
        } catch {}
        showToast(state.desktopNotifyEnabled ? "已开启系统通知" : "已关闭系统通知");
      });
    }

    const abortBtn = $("btn-studio-abort");
    if (abortBtn) {
      abortBtn.addEventListener("click", async () => {
        const targetSid = state.activeSessionId;
        if (!targetSid) return;
        abortBtn.disabled = true;
        try {
          await API.cancelTurn(targetSid);
          showToast("正在停止生成…");
        } catch (err) {
          showToast(`停止失败: ${err.message}`, true);
        } finally {
          abortBtn.disabled = false;
        }
      });
    }

    const menuTools = $("menu-open-tools");
    if (menuTools) menuTools.addEventListener("click", () => { UI.closeSettingsPopover(); UI.setInspectorOpen(true, "tools"); });
    const menuExtensions = $("menu-open-extensions");
    if (menuExtensions) menuExtensions.addEventListener("click", () => { UI.closeSettingsPopover(); UI.setInspectorOpen(true, "extensions"); UI.refreshExtensions(); });
    const menuMemory = $("menu-open-memory");
    if (menuMemory) menuMemory.addEventListener("click", () => { UI.closeSettingsPopover(); UI.setInspectorOpen(true, "memory"); });
    const menuDispatch = $("menu-open-dispatch");
    if (menuDispatch) menuDispatch.addEventListener("click", () => { UI.closeSettingsPopover(); UI.setInspectorOpen(true, "dispatch"); });
    const menuTokens = $("menu-open-tokens");
    if (menuTokens) menuTokens.addEventListener("click", () => { UI.closeSettingsPopover(); UI.setInspectorOpen(true, "tokens"); });
    const menuCheckpoints = $("menu-open-checkpoints");
    if (menuCheckpoints) menuCheckpoints.addEventListener("click", () => { UI.closeSettingsPopover(); UI.setInspectorOpen(true, "checkpoints"); });
    const menuHarness = $("menu-open-harness");
    if (menuHarness) menuHarness.addEventListener("click", () => { UI.closeSettingsPopover(); UI.setInspectorOpen(true, "harness"); });
    const menuAudit = $("menu-open-audit");
    if (menuAudit) menuAudit.addEventListener("click", () => { UI.closeSettingsPopover(); UI.setInspectorOpen(true, "audit"); });
    const copyDiagBtn = $("btn-copy-diagnostics");
    if (copyDiagBtn) copyDiagBtn.addEventListener("click", UI.copyDiagnosticsReport);

    bindReduceMotionToggle();

    const settingsTrigger = $("btn-settings-menu");
    const settingsPop = $("settings-popover");
    if (settingsPop) {
      const getSettingsMenuItems = () =>
        Array.from(
          settingsPop.querySelectorAll(
            ':is([role="menuitem"], [role="menuitemcheckbox"]):not([disabled]):not([hidden]):not(.is-hidden)'
          )
        );
      settingsPop.addEventListener("toggle", (e) => {
        if (settingsTrigger) {
          settingsTrigger.setAttribute("aria-expanded", String(e.newState === "open"));
        }
      });
      settingsPop.addEventListener("keydown", (e) => {
        if (e.key === "Escape") {
          e.preventDefault();
          e.stopPropagation();
          UI.closeSettingsPopover();
          if (settingsTrigger && typeof settingsTrigger.focus === "function") {
            settingsTrigger.focus();
          }
          return;
        }
        if (!["ArrowDown", "ArrowUp", "Home", "End"].includes(e.key)) return;
        const items = getSettingsMenuItems();
        if (!items.length) return;
        e.preventDefault();
        const curIdx = items.indexOf(document.activeElement);
        let nextIdx = 0;
        if (e.key === "ArrowDown") nextIdx = curIdx < 0 ? 0 : (curIdx + 1) % items.length;
        else if (e.key === "ArrowUp") nextIdx = curIdx < 0 ? items.length - 1 : (curIdx - 1 + items.length) % items.length;
        else if (e.key === "Home") nextIdx = 0;
        else if (e.key === "End") nextIdx = items.length - 1;
        items[nextIdx].focus();
      });
      if (settingsTrigger) {
        settingsTrigger.addEventListener("keydown", (e) => {
          if (e.key !== "ArrowDown" && e.key !== "ArrowUp") return;
          e.preventDefault();
          if (!settingsPop.matches(":popover-open") && typeof settingsPop.showPopover === "function") {
            try { settingsPop.showPopover(); } catch {}
          }
          const items = getSettingsMenuItems();
          if (!items.length) return;
          const target = e.key === "ArrowUp" ? items[items.length - 1] : items[0];
          if (target) target.focus();
        });
      }
    }

    UI.bindGatewayDrawerEvents();

    const attachBtn = $("btn-composer-attach");
    const attachInput = $("composer-attachment-input");
    if (attachBtn && attachInput) {
      attachBtn.addEventListener("click", () => attachInput.click());
      attachInput.addEventListener("change", async () => {
        const files = Array.from(attachInput.files || []);
        attachInput.value = "";
        if (!files.length) return;
        if (typeof UI.handleAttachmentFilesBatch === "function") {
          await UI.handleAttachmentFilesBatch(files, { source: "picker" });
        } else {
          for (const file of files) await UI.uploadImageFile(file);
        }
      });
    }

    const studioInputEl = $("studio-input");
    if (studioInputEl) {
      studioInputEl.addEventListener("paste", async (e) => {
        const items = Array.from((e.clipboardData && e.clipboardData.items) || []);
        const fileItems = items.filter((item) => {
          if (!item || item.kind !== "file") return false;
          if (ALLOWED_IMAGE_TYPES.has(item.type)) return true;
          const f = item.getAsFile && item.getAsFile();
          return Boolean(f && typeof UI.isSupportedTextFile === "function" && UI.isSupportedTextFile(f));
        });
        if (!fileItems.length) return;
        const files = fileItems.map((it) => it.getAsFile()).filter(Boolean);
        if (!files.length) return;
        e.preventDefault();
        if (typeof UI.handleAttachmentFilesBatch === "function") {
          await UI.handleAttachmentFilesBatch(files, { source: "paste" });
        } else {
          for (const file of files) {
            if (ALLOWED_IMAGE_TYPES.has(file.type)) await UI.uploadImageFile(file);
            else if (typeof UI.addStagedTextAttachment === "function") await UI.addStagedTextAttachment(file);
          }
        }
      });
    }

    const refreshUsageBtn = $("btn-refresh-usage-calls");
    if (refreshUsageBtn) refreshUsageBtn.addEventListener("click", () => UI.refreshUsageCalls());

    const refreshCpBtn = $("btn-refresh-checkpoints");
    if (refreshCpBtn) refreshCpBtn.addEventListener("click", () => UI.refreshCheckpoints());

    const confirmRewindBtn = $("btn-confirm-rewind");
    if (confirmRewindBtn) {
      confirmRewindBtn.addEventListener("click", async () => {
        if (!state.activeSessionId || !state.pendingRewindCheckpointId) return;
        confirmRewindBtn.disabled = true;
        try {
          const res = await API.rewindSession(state.activeSessionId, {
            checkpoint_id: state.pendingRewindCheckpointId,
            preview: false,
          });
          const box = $("rewind-preview-box");
          if (box) box.textContent = JSON.stringify(res.restore_report || res, null, 2);
          showToast(`已恢复到 ${state.pendingRewindCheckpointId}`);
          state.pendingRewindCheckpointId = null;
          await UI.refreshCheckpoints();
          await UI.refreshActiveDetail();
        } catch (err) {
          showToast(`恢复失败: ${err.message}`, true);
        } finally {
          confirmRewindBtn.disabled = !state.pendingRewindCheckpointId;
        }
      });
    }

    const forkForm = $("fork-session-form");
    if (forkForm) {
      forkForm.addEventListener("submit", async (e) => {
        e.preventDefault();
        if (!state.activeSessionId) return;
        const targetTurn = Number($("fork-target-turn").value || 0);
        const newSessionId = $("fork-new-session-id").value.trim();
        if (!newSessionId) return;
        try {
          const summary = await API.forkSession(state.activeSessionId, {
            target_turn: targetTurn,
            new_session_id: newSessionId,
            timestamp_ms: Date.now(),
          });
          $("fork-new-session-id").value = "";
          await UI.refreshSessions();
          await UI.selectSession(summary.session_id || newSessionId);
          showToast(`已分叉会话：${summary.session_id || newSessionId}`);
        } catch (err) {
          showToast(`分叉失败: ${err.message}`, true);
        }
      });
    }

    const refreshHarnessBtn = $("btn-refresh-harness");
    if (refreshHarnessBtn) refreshHarnessBtn.addEventListener("click", () => UI.refreshHarnessPanel());

    const lspPill = $("lsp-status-pill");
    if (lspPill) lspPill.addEventListener("click", () => UI.refreshLspStatus());

    const tierSelect = $("composer-tier-select");
    if (tierSelect) {
      let tierReqSeq = 0;
      tierSelect.addEventListener("change", async () => {
        if (!state.activeSessionId) return;
        const reqSeq = ++tierReqSeq;
        const reqSessionId = state.activeSessionId;
        const prev = state.modelTier || "executor";
        const nextTier = tierSelect.value;
        try {
          const view = await API.setModelTier(reqSessionId, nextTier);
          if (reqSeq !== tierReqSeq || state.activeSessionId !== reqSessionId) return;
          state.modelTier = (view && view.tier) || nextTier;
          tierSelect.value = state.modelTier;
          const eff = view && view.effective_model ? ` · ${view.effective_model}` : "";
          tierSelect.title = `模型路由档位: ${state.modelTier}${eff}`;
          showToast(`已切换模型档位：${state.modelTier}${eff}`);
        } catch (err) {
          if (reqSeq !== tierReqSeq || state.activeSessionId !== reqSessionId) return;
          tierSelect.value = prev;
          showToast(`切换模型档位失败: ${err.message}`, true);
        }
      });
    }

    const reflectBtn = $("btn-run-reflect");
    if (reflectBtn) reflectBtn.addEventListener("click", () => UI.runSessionReflection());

    const refreshCandidatesBtn = $("btn-refresh-candidates");
    if (refreshCandidatesBtn) {
      refreshCandidatesBtn.addEventListener("click", () => UI.refreshEvolvedCandidates());
    }

    const rulesForm = $("permission-rules-form");
    if (rulesForm) {
      rulesForm.addEventListener("submit", async (e) => {
        e.preventDefault();
        try {
          const saved = await API.savePermissionRules({
            allow_tools: UI.parseRuleListInput($("rule-allow-tools").value),
            deny_tools: UI.parseRuleListInput($("rule-deny-tools").value),
            allow_command_prefixes: UI.parseRuleListInput($("rule-allow-cmd").value),
            deny_command_prefixes: UI.parseRuleListInput($("rule-deny-cmd").value),
            allow_write_globs: UI.parseRuleListInput($("rule-allow-globs").value),
            deny_write_globs: UI.parseRuleListInput($("rule-deny-globs").value),
          });
          UI.populatePermissionRulesForm(saved);
          showToast("已保存权限规则");
        } catch (err) {
          showToast(`保存规则失败: ${err.message}`, true);
        }
      });
    }

    const inspectorBtn = $("btn-toggle-inspector");
    if (inspectorBtn) {
      inspectorBtn.addEventListener("click", toggleCompanionRespectingNarrow);
    }
    const companionBtn = $("btn-toggle-companion");
    if (companionBtn) {
      companionBtn.addEventListener("click", toggleCompanionRespectingNarrow);
    }
    const subpageCompanionBtn = $("btn-subpage-toggle-companion");
    if (subpageCompanionBtn) {
      subpageCompanionBtn.addEventListener("click", toggleCompanionRespectingNarrow);
    }
    if (typeof UI.bindCompanionSidebarEvents === "function") {
      UI.bindCompanionSidebarEvents();
    }
    const closeInspectorBtn = $("btn-close-inspector");
    if (closeInspectorBtn) {
      closeInspectorBtn.addEventListener("click", () => {
        UI.setInspectorOpen(false);
        const input = $("studio-input");
        if (state.viewMode === "studio" && input && typeof input.focus === "function") input.focus();
      });
    }
    const engineChip = $("engine-chip");
    if (engineChip) {
      engineChip.addEventListener("click", async () => {
        if (state.viewMode === "geek_tui" && typeof UI.switchViewModeRemote === "function") {
          await UI.switchViewModeRemote("studio");
          if (state.viewMode !== "studio") return;
        }
        UI.setInspectorOpen(true, "dispatch");
      });
    }
    const drawerGeekBtn = $("btn-drawer-geek-mode");
    if (drawerGeekBtn) {
      drawerGeekBtn.addEventListener("click", () => {
        UI.closeSettingsPopover();
        UI.switchViewModeRemote("geek_tui");
      });
    }

    document.querySelectorAll("[data-starter]").forEach((btn) => {
      btn.addEventListener("click", async () => {
        const kind = btn.dataset.starter;
        if (!state.activeSessionId) return;
        if (kind === "files") {
          await API.invokeTool(state.activeSessionId, {
            tool_name: "list_files",
            arguments: {},
            timestamp_ms: Date.now(),
          });
        } else if (kind === "diff") {
          await UI.runDryTurn(
            "### 示例改动预览\n```diff\n-const theme = \"stiff-dashboard\";\n+const theme = \"warm-approachable-studio\";\n```",
            { sessionId: state.activeSessionId, attachmentIds: [], useStagedAttachments: false }
          );
        } else if (kind === "engine") {
          await UI.refreshEngine();
          UI.setInspectorOpen(true, "dispatch");
        } else if (kind === "gateway") {
          UI.setInspectorOpen(true, "gateway");
        }
      });
    });

    const btnModeStudio = $("btn-mode-studio");
    if (btnModeStudio) btnModeStudio.addEventListener("click", () => UI.switchViewModeRemote("studio"));
    const btnModeGeek = $("btn-mode-geek");
    if (btnModeGeek) btnModeGeek.addEventListener("click", () => UI.switchViewModeRemote("geek_tui"));
    $("btn-refresh-engine").addEventListener("click", (e) => {
      e.preventDefault();
      e.stopPropagation();
      UI.refreshEngine();
    });
    const refreshSlotsBtn = $("btn-refresh-healthy-slots");
    if (refreshSlotsBtn) {
      refreshSlotsBtn.addEventListener("click", () => UI.refreshHealthySlots());
    }
    const refreshRaceBtn = $("btn-refresh-race");
    if (refreshRaceBtn) {
      refreshRaceBtn.addEventListener("click", () => UI.refreshLatestRace());
    }
    const racePreviewBtn = $("btn-race-preview-apply");
    if (racePreviewBtn) {
      racePreviewBtn.addEventListener("click", () => UI.previewRaceWinnerApply());
    }
    const raceConfirmBtn = $("btn-race-confirm-apply");
    if (raceConfirmBtn) {
      raceConfirmBtn.addEventListener("click", () => UI.confirmRaceWinnerApply());
    }
    $("btn-load-older").addEventListener("click", UI.loadOlderRecords);
    $("tool-name-select").addEventListener("change", UI.syncToolFormFields);
    UI.syncToolFormFields();

    const reloadExtBtn = $("btn-reload-extensions");
    if (reloadExtBtn) {
      reloadExtBtn.addEventListener("click", async () => {
        try {
          await API.reloadExtensions();
          await UI.refreshExtensions();
          showToast("已重新加载扩展清单");
        } catch (err) {
          showToast(err.message, true);
        }
      });
    }
    const sampleExtBtn = $("btn-install-sample-ext");
    if (sampleExtBtn) {
      sampleExtBtn.addEventListener("click", () => {
        UI.installSampleExtension().catch((err) => showToast(err.message, true));
      });
    }
    const extForm = $("extension-install-form");
    if (extForm) {
      extForm.addEventListener("submit", async (e) => {
        e.preventDefault();
        const raw = $("ext-manifest-input").value.trim();
        let parsed;
        try {
          parsed = JSON.parse(raw);
        } catch (err) {
          showToast(`JSON 格式错误: ${err.message}`, true);
          return;
        }
        try {
          const view = await API.installExtension({
            manifest: parsed,
            enable: true,
            timestamp_ms: Date.now(),
          });
          await UI.refreshExtensions();
          if (view.health === "incompatible" || view.health === "degraded") {
            showToast(`已隔离扩展 ${view.id}：${view.diagnostic || view.health}`, true);
          } else {
            showToast(`已安装扩展 ${view.id}`);
          }
        } catch (err) {
          showToast(`安装失败: ${err.message}`, true);
        }
      });
    }

    const addWsBtn = $("btn-add-workspace");
    if (addWsBtn) {
      addWsBtn.addEventListener("click", async () => {
        try {
          const res = await API.pickFolder(state.workspaceRoot || "");
          if (!res || res.cancelled) return;
          if (!res.ok || !res.path) {
            showToast((res && res.error) || "无法打开系统文件夹选择器", true);
            return;
          }
          UI.addPinnedWorkspace(res.path);
          await UI.switchWorkspaceToPath(res.path, false);
          if (typeof UI.renderSessions === "function") UI.renderSessions();
        } catch (err) {
          showToast(`添加工作区失败: ${err.message}`, true);
        }
      });
    }

    const hideAddPathPop = () => {
      const pop = $("ws-add-path-popover");
      if (pop && typeof pop.hidePopover === "function" && pop.matches(":popover-open")) {
        pop.hidePopover();
      }
    };
    const wsAddPathForm = $("ws-add-path-form");
    if (wsAddPathForm) {
      wsAddPathForm.addEventListener("submit", async (e) => {
        e.preventDefault();
        const input = $("ws-add-path-input");
        const val = input ? input.value.trim() : "";
        if (!val) return;
        try {
          const res = await API.setWorkspace(val);
          UI.addPinnedWorkspace(res.workspace_root);
          UI.onWorkspaceChanged(res.workspace_root);
          if (input) input.value = "";
          hideAddPathPop();
          showToast(`已添加工作区：${UI.workspaceBasename(res.workspace_root)}`);
        } catch (err) {
          showToast(`添加工作区失败: ${err.message}`, true);
        }
      });
    }
    const wsAddNativeBtn = $("btn-ws-add-pick-native");
    if (wsAddNativeBtn) {
      wsAddNativeBtn.addEventListener("click", async () => {
        hideAddPathPop();
        if (addWsBtn) addWsBtn.click();
      });
    }
    const wsAddOpenPanel = $("btn-ws-add-open-panel");
    if (wsAddOpenPanel) {
      wsAddOpenPanel.addEventListener("click", () => {
        hideAddPathPop();
        UI.setInspectorOpen(true, "tools");
      });
    }

    const wsOptsPop = $("ws-sidebar-options-popover");
    if (wsOptsPop) {
      const syncOptButtons = () => {
        wsOptsPop.querySelectorAll("[data-ws-filter]").forEach((b) => {
          b.classList.toggle("is-active", b.dataset.wsFilter === state.sidebarSessionFilterMode);
        });
        wsOptsPop.querySelectorAll("[data-ws-sort]").forEach((b) => {
          b.classList.toggle("is-active", b.dataset.wsSort === state.sidebarWorkspaceSort);
        });
      };
      wsOptsPop.querySelectorAll("[data-ws-filter]").forEach((b) => {
        b.addEventListener("click", () => {
          state.sidebarSessionFilterMode = b.dataset.wsFilter || "active";
          syncOptButtons();
          if (typeof UI.renderSessions === "function") UI.renderSessions();
          if (typeof wsOptsPop.hidePopover === "function" && wsOptsPop.matches(":popover-open")) {
            wsOptsPop.hidePopover();
          }
        });
      });
      wsOptsPop.querySelectorAll("[data-ws-sort]").forEach((b) => {
        b.addEventListener("click", () => {
          state.sidebarWorkspaceSort = b.dataset.wsSort || "recent";
          syncOptButtons();
          if (typeof UI.renderSessions === "function") UI.renderSessions();
          if (typeof wsOptsPop.hidePopover === "function" && wsOptsPop.matches(":popover-open")) {
            wsOptsPop.hidePopover();
          }
        });
      });
      syncOptButtons();
    }

    const sessMorePop = $("session-more-popover");
    if (sessMorePop) {
      const hideMore = () => {
        if (typeof sessMorePop.hidePopover === "function" && sessMorePop.matches(":popover-open")) {
          sessMorePop.hidePopover();
        }
      };
      const renameForm = $("session-rename-form");
      if (renameForm) {
        renameForm.addEventListener("submit", (e) => {
          e.preventDefault();
          const sid = sessMorePop.dataset.sessionId;
          const val = ($("session-rename-input") && $("session-rename-input").value.trim()) || "";
          if (sid && typeof UI.setSessionAlias === "function") {
            UI.setSessionAlias(sid, val);
            showToast(val ? "已更新会话名称" : "已恢复默认名称");
          }
          hideMore();
        });
      }
      const resetRenameBtn = $("btn-session-rename-reset");
      if (resetRenameBtn) {
        resetRenameBtn.addEventListener("click", () => {
          const sid = sessMorePop.dataset.sessionId;
          if (sid && typeof UI.setSessionAlias === "function") {
            UI.setSessionAlias(sid, "");
            if ($("session-rename-input")) $("session-rename-input").value = "";
            showToast("已恢复默认名称");
          }
          hideMore();
        });
      }
      const morePin = $("btn-session-more-pin");
      if (morePin) {
        morePin.addEventListener("click", () => {
          const sid = sessMorePop.dataset.sessionId;
          if (sid && typeof UI.togglePinSession === "function") UI.togglePinSession(sid);
          hideMore();
        });
      }
      const moreCopy = $("btn-session-more-copy-id");
      if (moreCopy) {
        moreCopy.addEventListener("click", async () => {
          const sid = sessMorePop.dataset.sessionId || "";
          if (!sid) return;
          const ok =
            typeof UI.copyTextWithFallback === "function"
              ? await UI.copyTextWithFallback(sid)
              : false;
          showToast(ok ? `已复制会话 ID: ${sid}` : "复制失败", !ok);
          hideMore();
        });
      }
      const moreArch = $("btn-session-more-archive");
      if (moreArch) {
        moreArch.addEventListener("click", () => {
          const sid = sessMorePop.dataset.sessionId;
          if (sid && typeof UI.toggleArchiveSession === "function") UI.toggleArchiveSession(sid);
          hideMore();
        });
      }
    }

    const quickWsPop = $("workspace-quick-popover");
    if (quickWsPop) {
      quickWsPop.addEventListener("toggle", () => {
        if (quickWsPop.matches(":popover-open")) UI.renderRecentWorkspaces();
      });
    }

    $("workspace-root-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      await UI.switchWorkspaceToPath($("ws-root-input").value.trim(), false);
    });

    const quickWsForm = $("quick-workspace-form");
    if (quickWsForm) {
      quickWsForm.addEventListener("submit", async (e) => {
        e.preventDefault();
        await UI.switchWorkspaceToPath($("quick-ws-root-input").value.trim(), true);
      });
    }

    const pickWorkspaceFolder = async (closeQuickPopover) => {
      try {
        const res = await API.pickFolder(state.workspaceRoot || "");
        if (!res || res.cancelled) return;
        if (!res.ok || !res.path) {
          showToast((res && res.error) || "无法打开系统文件夹选择器", true);
          return;
        }
        await UI.switchWorkspaceToPath(res.path, closeQuickPopover);
      } catch (err) {
        showToast(`选择文件夹失败: ${err.message}`, true);
      }
    };

    const quickPickBtn = $("btn-quick-pick-folder");
    if (quickPickBtn) quickPickBtn.addEventListener("click", () => pickWorkspaceFolder(true));
    const wsPickBtn = $("btn-ws-pick-folder");
    if (wsPickBtn) wsPickBtn.addEventListener("click", () => pickWorkspaceFolder(false));

    const quickOpenTools = $("btn-quick-open-tools");
    if (quickOpenTools) {
      quickOpenTools.addEventListener("click", () => {
        const pop = $("workspace-quick-popover");
        if (pop && typeof pop.hidePopover === "function" && pop.matches(":popover-open")) {
          pop.hidePopover();
        }
        UI.setInspectorOpen(true, "tools");
      });
    }

    $("tool-invoke-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      if (!state.activeSessionId) return;
      const toolName = $("tool-name-select").value;
      const args = {};
      const pathVal = $("tool-arg-path").value.trim();
      const queryVal = $("tool-arg-query").value.trim();
      const contentVal = $("tool-arg-content").value;
      if (toolName === "list_files") {
        if (pathVal) args.path = pathVal;
      } else if (toolName === "read_file") {
        args.path = pathVal;
      } else if (toolName === "search_text") {
        args.query = queryVal;
        if (pathVal) args.path = pathVal;
      } else if (toolName === "write_file") {
        args.path = pathVal;
        args.content = contentVal;
      } else if (toolName === "run_command") {
        args.command = queryVal;
      }
      try {
        const res = await API.invokeTool(state.activeSessionId, {
          tool_name: toolName,
          arguments: args,
          timestamp_ms: Date.now(),
        });
        if (res.status === "approval_required") {
          showToast("操作需审批，请在对话流中确认 Diff");
        } else {
          showToast(`工具 ${toolName} 执行完成`);
        }
      } catch (err) {
        showToast(`工具调用失败: ${err.message}`, true);
      }
    });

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
        await UI.selectSession(sid);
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
        const input = $("studio-input");
        if (state.composerTab === "turn") {
          input.placeholder = "问 Soma，或描述你想做的修改…";
        } else if (state.composerTab === "live") {
          input.placeholder = "通过已连接的模型开始实时对话…";
        } else if (state.composerTab === "dispatch") {
          input.placeholder = "描述要交给本地算力池 (:4771) 的任务…";
        } else {
          input.placeholder = "输入命令，如 /tools、/ls、/read hello.txt…";
        }
      });
    });

    document.querySelectorAll("[data-quick]").forEach((btn) => {
      btn.addEventListener("click", () =>
        UI.executeSlashCommand(btn.dataset.quick, {
          sessionId: state.activeSessionId,
          source: "quick",
          originalInputText: btn.dataset.quick,
        })
      );
    });

    $("studio-composer-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      const inputEl = $("studio-input");
      const submitSessionId = state.activeSessionId;
      const text = inputEl.value;
      const capturedImages = Array.isArray(state.stagedAttachments)
        ? state.stagedAttachments
            .filter((a) => a && a.id && (!a.sessionId || a.sessionId === submitSessionId))
            .map((a) => ({ ...a, sessionId: submitSessionId }))
        : [];
      const capturedTextAtts = Array.isArray(state.stagedTextAttachments)
        ? state.stagedTextAttachments
            .filter((a) => a && (!a.sessionId || a.sessionId === submitSessionId))
            .map((a) => ({ ...a, sessionId: submitSessionId }))
        : [];
      if (typeof UI.hasPendingAttachmentBatch === "function" && UI.hasPendingAttachmentBatch(submitSessionId)) {
        showToast("附件仍在上传中，请稍候完成后再发送", true);
        return;
      }
      const cls = typeof UI.classifyComposerSubmission === "function"
        ? UI.classifyComposerSubmission({
            rawText: text,
            images: capturedImages,
            textAttachments: capturedTextAtts,
            sessionId: submitSessionId,
          })
        : {
            ok: Boolean(text.trim() || capturedTextAtts.length),
            reason: !text.trim() && capturedImages.length ? "image_requires_text" : "empty",
            kind: capturedImages.length === 0 && capturedTextAtts.length === 0 && text.trim().startsWith("/") ? "command" : "message",
            rawText: text.trim(),
            content: text.trim(),
            images: capturedImages,
            attachmentIds: capturedImages.map((a) => a.id),
            textAttachments: capturedTextAtts,
          };
      if (!cls.ok) {
        if (cls.reason === "image_requires_text") {
          showToast("图片消息需要补充文字说明后再发送", true);
          if (inputEl && typeof inputEl.focus === "function") inputEl.focus();
        }
        return;
      }

      const clearCurrentComposer = () => {
        inputEl.value = "";
        if (typeof UI.clearSessionDraft === "function") UI.clearSessionDraft(submitSessionId);
        if (typeof UI.clearStagedAttachments === "function") UI.clearStagedAttachments(submitSessionId);
        if (typeof UI.clearStagedTextAttachments === "function") UI.clearStagedTextAttachments(submitSessionId);
        if (typeof UI.syncComposerSendState === "function") UI.syncComposerSendState();
      };
      const makePendingIntent = (triggerReason) => ({
        sessionId: submitSessionId,
        kind: cls.kind,
        rawText: cls.rawText,
        content: cls.content,
        images: cls.images.slice(),
        attachmentIds: cls.attachmentIds.slice(),
        textAttachments: cls.textAttachments.slice(),
        draftVersion: typeof UI.getSessionDraftVersion === "function" ? UI.getSessionDraftVersion(submitSessionId) : 0,
        imageEpoch: typeof UI.getAttachmentEpoch === "function" ? UI.getAttachmentEpoch(submitSessionId) : 0,
        textEpoch: typeof UI.getTextAttachmentEpoch === "function" ? UI.getTextAttachmentEpoch(submitSessionId) : 0,
        triggerReason,
      });

      if (typeof UI.closeComposerSuggest === "function") UI.closeComposerSuggest();
      if (state.turnRunning && submitSessionId && typeof UI.enqueueMessage === "function") {
        if (typeof UI.finishQueueItemEdit === "function") UI.finishQueueItemEdit(submitSessionId);
        if (typeof UI.recordPromptHistory === "function") UI.recordPromptHistory(cls.rawText || cls.content);
        const enqueued = UI.enqueueMessage(submitSessionId, cls.rawText, {
          kind: cls.kind,
          images: cls.images,
          textAttachments: cls.textAttachments,
        });
        if (!enqueued) return;
        clearCurrentComposer();
        showToast("已加入待发送队列（可编辑或立即纠偏）");
        return;
      }
      if (cls.kind === "command") {
        const rawInputText = text;
        if (typeof UI.saveSessionDraft === "function") UI.saveSessionDraft(submitSessionId, rawInputText);
        const inputVersion = typeof UI.getSessionDraftVersion === "function"
          ? UI.getSessionDraftVersion(submitSessionId)
          : 0;
        if (!(state.inFlightCommandSubmissions instanceof Map)) {
          state.inFlightCommandSubmissions = new Map();
        }
        const inFlightKey = `${submitSessionId}|studio`;
        const existingInFlight = state.inFlightCommandSubmissions.get(inFlightKey);
        if (existingInFlight && existingInFlight.inputVersion === inputVersion) {
          return;
        }
        const submitSeq = typeof UI.nextSubmissionSeq === "function" ? UI.nextSubmissionSeq(submitSessionId) : 0;
        const token = `${Date.now()}-${submitSeq}-${Math.random().toString(16).slice(2, 8)}`;
        const submission = {
          id: `cmd-${Date.now()}-${submitSeq}`,
          sessionId: submitSessionId,
          submitSeq,
          source: "studio",
          kind: "command",
          rawText: cls.rawText,
          originalInputText: rawInputText,
          content: cls.rawText,
          images: [],
          attachmentIds: [],
          textAttachments: [],
        };
        let dispatched = false;
        const clearStudioIfUnchanged = () => {
          if (
            state.activeSessionId === submitSessionId &&
            (typeof UI.getSessionDraftVersion !== "function" || UI.getSessionDraftVersion(submitSessionId) === inputVersion) &&
            inputEl.value === rawInputText
          ) {
            inputEl.value = "";
            if (typeof UI.clearSessionDraft === "function") UI.clearSessionDraft(submitSessionId);
            if (typeof UI.syncComposerSendState === "function") UI.syncComposerSendState();
          } else if (state.activeSessionId !== submitSessionId) {
            const saved = state.sessionDrafts instanceof Map ? state.sessionDrafts.get(submitSessionId) : null;
            if (
              saved === rawInputText &&
              (typeof UI.getSessionDraftVersion !== "function" || UI.getSessionDraftVersion(submitSessionId) === inputVersion) &&
              typeof UI.clearSessionDraft === "function"
            ) {
              UI.clearSessionDraft(submitSessionId);
            }
          }
        };
        state.inFlightCommandSubmissions.set(inFlightKey, {
          sessionId: submitSessionId,
          mode: "studio",
          inputVersion,
          token,
          rawText: cls.rawText,
          startedAt: Date.now(),
        });
        try {
          const cmdRes = await UI.executeSlashCommand(cls.rawText, {
            sessionId: submitSessionId,
            source: "studio",
            originalInputText: rawInputText,
            submitSeq,
            deferFailureHandling: true,
            onDispatched: () => {
              dispatched = true;
              if (typeof UI.finishQueueItemEdit === "function") UI.finishQueueItemEdit(submitSessionId);
              if (typeof UI.recordPromptHistory === "function") UI.recordPromptHistory(cls.rawText);
              clearStudioIfUnchanged();
            },
          });
          if (cmdRes && cmdRes.deferredToGateway) {
            if (typeof UI.saveSessionDraft === "function") {
              const keepText = state.activeSessionId === submitSessionId ? inputEl.value : rawInputText;
              UI.saveSessionDraft(submitSessionId, keepText);
            }
          } else if (cmdRes && cmdRes.unknownCommand) {
            if (state.activeSessionId === submitSessionId) {
              if (!inputEl.value.trim()) {
                inputEl.value = rawInputText;
                if (typeof UI.saveSessionDraft === "function") UI.saveSessionDraft(submitSessionId, rawInputText);
                if (typeof UI.syncComposerSendState === "function") UI.syncComposerSendState();
              }
              if (typeof inputEl.focus === "function") inputEl.focus();
              showToast(`未知命令 ${cmdRes.cmd || cls.rawText}，已恢复输入`, true);
            }
          } else if (cmdRes && cmdRes.ok === false) {
            submission.uncertain = Boolean(cmdRes.uncertain);
            if (typeof UI.handleTurnSubmissionFailure === "function") {
              UI.handleTurnSubmissionFailure(
                submission,
                cmdRes.err || new Error(cmdRes.error || "命令执行失败")
              );
            }
          } else if (!dispatched) {
            if (typeof UI.finishQueueItemEdit === "function") UI.finishQueueItemEdit(submitSessionId);
            if (typeof UI.recordPromptHistory === "function") UI.recordPromptHistory(cls.rawText);
            clearStudioIfUnchanged();
          }
        } catch (err) {
          if (typeof UI.handleTurnSubmissionFailure === "function") {
            UI.handleTurnSubmissionFailure(submission, err);
          }
        } finally {
          const cur = state.inFlightCommandSubmissions.get(inFlightKey);
          if (cur && cur.token === token) {
            state.inFlightCommandSubmissions.delete(inFlightKey);
          }
        }
        return;
      }
      if (state.gateway && state.gateway.configured) {
        if (typeof UI.gatewayNeedsAuth === "function" && UI.gatewayNeedsAuth(state.gateway)) {
          UI.openGatewayDialog({ reason: "missing_auth", pendingIntent: makePendingIntent("missing_auth") });
          return;
        }
      } else if (!state.allowDryRunWithoutGateway) {
        UI.openGatewayDialog({ fromFirstMessage: true, pendingIntent: makePendingIntent("from_first_message") });
        return;
      }

      const mode = state.gateway && state.gateway.configured ? "live" : "dry";
      const submitSeq = typeof UI.nextSubmissionSeq === "function" ? UI.nextSubmissionSeq(submitSessionId) : 0;
      const submission = {
        id: `sub-${Date.now()}-${submitSeq}`,
        sessionId: submitSessionId,
        submitSeq,
        kind: cls.kind,
        mode,
        rawText: cls.rawText,
        content: cls.content,
        images: cls.images.slice(),
        attachmentIds: cls.attachmentIds.slice(),
        textAttachments: cls.textAttachments.slice(),
      };
      if (typeof UI.finishQueueItemEdit === "function") UI.finishQueueItemEdit(submitSessionId);
      if (typeof UI.recordPromptHistory === "function") UI.recordPromptHistory(cls.rawText || cls.content);
      clearCurrentComposer();
      try {
        const turnOpts = {
          sessionId: submitSessionId,
          attachmentIds: cls.attachmentIds,
          useStagedAttachments: false,
          submitSeq,
        };
        if (mode === "live") {
          await UI.runLiveTurn(cls.content, turnOpts);
        } else {
          await UI.runDryTurn(cls.content, turnOpts);
        }
      } catch (err) {
        if (typeof UI.handleTurnSubmissionFailure === "function") {
          UI.handleTurnSubmissionFailure(submission, err);
        }
      }
    });

    $("studio-input").addEventListener("keydown", (e) => {
      if (e.key === "Enter" && e.repeat) {
        e.preventDefault();
        return;
      }
      if (e.key === "Enter" && !e.shiftKey && !e.ctrlKey && !e.metaKey) {
        e.preventDefault();
        if (e.isComposing || e.keyCode === 229) return;
        $("studio-composer-form").requestSubmit();
      } else if (e.key === "Enter" && (e.ctrlKey || e.metaKey)) {
        e.preventDefault();
        if (e.isComposing || e.keyCode === 229) return;
        $("studio-composer-form").requestSubmit();
      }
    });

    const geekInputEl = $("geek-input");
    if (geekInputEl) {
      geekInputEl.addEventListener("input", () => {
        if (typeof UI.saveGeekDraft === "function") {
          UI.saveGeekDraft(state.activeSessionId, geekInputEl.value);
        }
      });
      geekInputEl.addEventListener("keydown", (e) => {
        if (e.key === "Enter" && e.repeat) {
          e.preventDefault();
        }
      });
    }

    const geekPromptForm = $("geek-prompt-form");
    if (geekPromptForm) {
      geekPromptForm.addEventListener("submit", async (e) => {
        e.preventDefault();
        const geekInput = $("geek-input");
        if (!geekInput) return;
        const text = geekInput.value;
        const trimmed = text.trim();
        if (!trimmed) return;
        const submitSessionId = state.activeSessionId;
        const isCmd = trimmed.startsWith("/");
        const mode = state.gateway && state.gateway.configured ? "live" : "dry";
        const submitSeq = typeof UI.nextSubmissionSeq === "function" ? UI.nextSubmissionSeq(submitSessionId) : 0;
        const submission = {
          id: `geek-${Date.now()}-${submitSeq}`,
          sessionId: submitSessionId,
          submitSeq,
          source: "geek",
          kind: isCmd ? "command" : "message",
          mode,
          rawText: trimmed,
          originalInputText: text,
          content: trimmed,
          images: [],
          attachmentIds: [],
          textAttachments: [],
          createdAt: Date.now(),
        };
        if (!isCmd && mode === "live" && typeof UI.gatewayNeedsAuth === "function" && UI.gatewayNeedsAuth(state.gateway)) {
          if (typeof UI.saveGeekDraft === "function") UI.saveGeekDraft(submitSessionId, text);
          const geekDraftVersion = typeof UI.getGeekDraftVersion === "function"
            ? UI.getGeekDraftVersion(submitSessionId)
            : 0;
          UI.openGatewayDialog({
            reason: "missing_auth",
            pendingIntent: {
              sessionId: submitSessionId,
              source: "geek",
              kind: "message",
              rawText: trimmed,
              originalInputText: text,
              content: trimmed,
              images: [],
              attachmentIds: [],
              textAttachments: [],
              draftVersion: geekDraftVersion,
              geekDraftVersion,
              imageEpoch: 0,
              textEpoch: 0,
              triggerReason: "missing_auth",
            },
          });
          return;
        }
        if (isCmd) {
          if (typeof UI.saveGeekDraft === "function") UI.saveGeekDraft(submitSessionId, text);
          const inputVersion = typeof UI.getGeekDraftVersion === "function"
            ? UI.getGeekDraftVersion(submitSessionId)
            : 0;
          if (!(state.inFlightCommandSubmissions instanceof Map)) {
            state.inFlightCommandSubmissions = new Map();
          }
          const inFlightKey = `${submitSessionId}|geek`;
          const existingInFlight = state.inFlightCommandSubmissions.get(inFlightKey);
          if (existingInFlight && existingInFlight.inputVersion === inputVersion) {
            return;
          }
          const token = `${Date.now()}-${submitSeq}-${Math.random().toString(16).slice(2, 8)}`;
          let dispatched = false;
          const clearGeekIfUnchanged = () => {
            if (
              state.activeSessionId === submitSessionId &&
              (typeof UI.getGeekDraftVersion !== "function" || UI.getGeekDraftVersion(submitSessionId) === inputVersion) &&
              geekInput.value === text
            ) {
              geekInput.value = "";
              if (typeof UI.clearGeekDraft === "function") UI.clearGeekDraft(submitSessionId);
            } else if (state.activeSessionId !== submitSessionId) {
              const saved = state.geekSessionDrafts instanceof Map ? state.geekSessionDrafts.get(submitSessionId) : null;
              if (
                saved === text &&
                (typeof UI.getGeekDraftVersion !== "function" || UI.getGeekDraftVersion(submitSessionId) === inputVersion) &&
                typeof UI.clearGeekDraft === "function"
              ) {
                UI.clearGeekDraft(submitSessionId);
              }
            }
          };
          state.inFlightCommandSubmissions.set(inFlightKey, {
            sessionId: submitSessionId,
            mode: "geek",
            inputVersion,
            token,
            rawText: trimmed,
            startedAt: Date.now(),
          });
          try {
            const cmdRes = await UI.executeSlashCommand(trimmed, {
              sessionId: submitSessionId,
              source: "geek",
              originalInputText: text,
              submitSeq,
              deferFailureHandling: true,
              onDispatched: () => {
                dispatched = true;
                clearGeekIfUnchanged();
              },
            });
            if (cmdRes && cmdRes.deferredToGateway) {
              if (typeof UI.saveGeekDraft === "function") {
                const keepText = state.activeSessionId === submitSessionId ? geekInput.value : text;
                UI.saveGeekDraft(submitSessionId, keepText);
              }
            } else if (cmdRes && cmdRes.unknownCommand) {
              if (state.activeSessionId === submitSessionId) {
                if (geekInput.value === text) {
                  if (typeof UI.saveGeekDraft === "function") UI.saveGeekDraft(submitSessionId, text);
                  if (typeof geekInput.focus === "function") geekInput.focus();
                } else if (!geekInput.value.trim()) {
                  geekInput.value = text;
                  if (typeof UI.saveGeekDraft === "function") UI.saveGeekDraft(submitSessionId, text);
                  if (typeof geekInput.focus === "function") geekInput.focus();
                }
                showToast(`未知命令 ${cmdRes.cmd || trimmed}，已恢复输入`, true);
              }
            } else if (cmdRes && cmdRes.ok === false) {
              submission.uncertain = Boolean(cmdRes.uncertain);
              if (typeof UI.handleTurnSubmissionFailure === "function") {
                UI.handleTurnSubmissionFailure(
                  submission,
                  cmdRes.err || new Error(cmdRes.error || "命令执行失败")
                );
              }
            } else if (!dispatched) {
              clearGeekIfUnchanged();
            }
          } catch (err) {
            if (typeof UI.handleTurnSubmissionFailure === "function") {
              UI.handleTurnSubmissionFailure(submission, err);
            }
          } finally {
            const cur = state.inFlightCommandSubmissions.get(inFlightKey);
            if (cur && cur.token === token) {
              state.inFlightCommandSubmissions.delete(inFlightKey);
            }
          }
          return;
        }
        geekInput.value = "";
        if (typeof UI.clearGeekDraft === "function") UI.clearGeekDraft(submitSessionId);
        try {
          const turnOpts = {
            sessionId: submitSessionId,
            attachmentIds: [],
            useStagedAttachments: false,
            submitSeq,
            source: "geek",
          };
          if (mode === "live") await UI.runLiveTurn(trimmed, turnOpts);
          else await UI.runDryTurn(trimmed, turnOpts);
        } catch (err) {
          if (typeof UI.handleTurnSubmissionFailure === "function") {
            UI.handleTurnSubmissionFailure(submission, err);
          }
        }
      });
    }

    const filterBtn = $("btn-filter-sessions");
    const filterInput = $("session-filter-input");
    if (filterBtn && filterInput) {
      let filterDebounceTimer = null;
      const cancelFilterDebounce = () => {
        if (filterDebounceTimer !== null) {
          clearTimeout(filterDebounceTimer);
          filterDebounceTimer = null;
        }
      };
      filterBtn.addEventListener("click", () => {
        const hidden = filterInput.classList.toggle("is-hidden");
        filterBtn.setAttribute("aria-expanded", String(!hidden));
        if (!hidden) {
          filterInput.focus();
        } else {
          cancelFilterDebounce();
          filterInput.value = "";
          state.sessionFilter = "";
          UI.renderSessions();
        }
      });
      filterInput.addEventListener("input", () => {
        cancelFilterDebounce();
        filterDebounceTimer = setTimeout(() => {
          filterDebounceTimer = null;
          state.sessionFilter = filterInput.value;
          UI.renderSessions();
        }, 250);
      });
      filterInput.addEventListener("keydown", (e) => {
        if (e.key === "Escape") {
          if (e.isComposing || e.keyCode === 229) return;
          e.preventDefault();
          e.stopPropagation();
          cancelFilterDebounce();
          filterInput.value = "";
          state.sessionFilter = "";
          filterInput.classList.add("is-hidden");
          filterBtn.setAttribute("aria-expanded", "false");
          UI.renderSessions();
          const input = $("studio-input");
          if (input) input.focus();
        }
      });
    }

    const streamEl = $("event-stream");
    if (streamEl) {
      let scrollAnchorSettleRaf = null;
      let scrollAnchorSettleTimer = null;
      const cancelScrollAnchorSettle = () => {
        if (scrollAnchorSettleRaf !== null && typeof cancelAnimationFrame === "function") {
          cancelAnimationFrame(scrollAnchorSettleRaf);
          scrollAnchorSettleRaf = null;
        }
        if (scrollAnchorSettleTimer !== null) {
          clearTimeout(scrollAnchorSettleTimer);
          scrollAnchorSettleTimer = null;
        }
      };
      const resampleAnchorIfSettled = (settleSid) => {
        if (state.activeSessionId !== settleSid) return;
        if (typeof UI.isRestoringChatAnchor === "function" && UI.isRestoringChatAnchor()) return;
        if (typeof UI.isStreamVisible === "function" && !UI.isStreamVisible()) return;
        const nearBottom = UI.isStreamNearBottom(96);
        state.streamAutoScroll = nearBottom;
        if (nearBottom) state.streamHasUnread = false;
        if (typeof UI.saveChatReadingAnchor === "function") {
          UI.saveChatReadingAnchor(settleSid);
        }
        UI.updateScrollBottomButton();
      };
      const scheduleScrollAnchorSettle = (settleSid) => {
        cancelScrollAnchorSettle();
        if (typeof requestAnimationFrame === "function") {
          scrollAnchorSettleRaf = requestAnimationFrame(() => {
            scrollAnchorSettleRaf = requestAnimationFrame(() => {
              scrollAnchorSettleRaf = null;
              resampleAnchorIfSettled(settleSid);
              // One extra delayed pass for deferred content-visibility:auto expansions.
              scrollAnchorSettleTimer = setTimeout(() => {
                scrollAnchorSettleTimer = null;
                resampleAnchorIfSettled(settleSid);
              }, 80);
            });
          });
        }
      };
      const onUserScrollIntent = () => {
        if (typeof UI.markUserScrolledChat === "function") {
          UI.markUserScrolledChat();
        }
      };
      streamEl.addEventListener("wheel", onUserScrollIntent, { passive: true });
      streamEl.addEventListener("touchstart", onUserScrollIntent, { passive: true });
      streamEl.addEventListener("pointerdown", onUserScrollIntent, { passive: true });
      streamEl.addEventListener("keydown", (e) => {
        if (["ArrowUp", "ArrowDown", "PageUp", "PageDown", "Home", "End", " "].includes(e.key)) {
          onUserScrollIntent();
        }
      });
      streamEl.addEventListener(
        "scroll",
        () => {
          if (typeof UI.isRestoringChatAnchor === "function" && UI.isRestoringChatAnchor()) {
            return;
          }
          onUserScrollIntent();
          const sid = state.activeSessionId;
          const nearBottom = UI.isStreamNearBottom(96);
          state.streamAutoScroll = nearBottom;
          if (nearBottom) state.streamHasUnread = false;
          if (typeof UI.saveChatReadingAnchor === "function") {
            UI.saveChatReadingAnchor(sid);
          }
          scheduleScrollAnchorSettle(sid);
          UI.updateScrollBottomButton();
        },
        { passive: true }
      );
      if (!streamAnchorObserver && typeof MutationObserver === "function") {
        streamAnchorObserver = new MutationObserver(() => {
          cancelScrollAnchorSettle();
          if (state.streamAutoScroll) return;
          if (typeof UI.isStreamVisible === "function" && !UI.isStreamVisible()) return;
          if (typeof UI.repinChatReadingAnchor === "function") {
            UI.repinChatReadingAnchor(state.activeSessionId);
          }
        });
        streamAnchorObserver.observe(streamEl, { childList: true });
      }
    }

    const scrollBottomBtn = $("btn-scroll-bottom");
    if (scrollBottomBtn) {
      scrollBottomBtn.addEventListener("click", () => {
        UI.scrollStreamToBottom(true, true);
      });
    }

    const pendingApprovalBar = $("pending-approval-bar");
    if (pendingApprovalBar) {
      pendingApprovalBar.addEventListener("click", () => {
        if (typeof UI.scrollToLatestApproval === "function") UI.scrollToLatestApproval();
      });
    }

    const composerDock = document.querySelector(".composer-dock");
    if (composerDock) {
      composerDock.addEventListener("click", (e) => {
        if (e.target.closest("button, select, input, textarea, option, a, .composer-suggest")) return;
        const input = $("studio-input");
        if (input && typeof input.focus === "function") input.focus();
      });
    }

    const centerStage = document.querySelector(".center-stage");
    if (centerStage) {
      centerStage.addEventListener("click", (e) => {
        if (window.innerWidth > 1100) return;
        const drawer = $("right-drawer");
        if (!drawer || drawer.classList.contains("is-collapsed")) return;
        if (e.target.closest("#btn-toggle-inspector, #btn-topbar-review, dialog, [popover]")) return;
        UI.setInspectorOpen(false);
      });
    }

    document.querySelectorAll("#welcome-starters .starter-chip").forEach((chip) => {
      chip.addEventListener("click", async () => {
        if (chip.dataset.starterAction === "review") {
          if (typeof UI.openReviewWorkbench === "function") UI.openReviewWorkbench();
          return;
        }
        const prompt = chip.dataset.starterPrompt || "";
        if (!prompt) return;
        if (prompt.startsWith("/")) {
          await UI.executeSlashCommand(prompt, {
            sessionId: state.activeSessionId,
            source: "quick",
            originalInputText: prompt,
          });
          return;
        }
        const input = $("studio-input");
        if (!input) return;
        input.value = prompt;
        if (typeof UI.saveSessionDraft === "function") UI.saveSessionDraft(state.activeSessionId, prompt);
        if (typeof UI.syncComposerSendState === "function") UI.syncComposerSendState();
        input.focus();
        input.setSelectionRange(prompt.length, prompt.length);
      });
    });

    document.querySelectorAll("#permission-quick-popover [data-perm-mode]").forEach((btn) => {
      btn.addEventListener("click", () => {
        const mode = btn.dataset.permMode;
        const pop = $("permission-quick-popover");
        if (pop && typeof pop.hidePopover === "function" && pop.matches(":popover-open")) {
          pop.hidePopover();
        }
        if (mode) UI.switchPermissionModeRemote(mode);
      });
    });

    const planChip = $("composer-plan-chip");
    if (planChip) {
      planChip.addEventListener("click", () => {
        const fallback =
          state.lastNonPlanPermissionMode && state.lastNonPlanPermissionMode !== "plan_only"
            ? state.lastNonPlanPermissionMode
            : "safe_auto";
        if (typeof UI.switchPermissionModeRemote === "function") {
          UI.switchPermissionModeRemote(fallback);
        }
      });
    }

    const drawerEl = $("right-drawer");
    const resizerEl = $("right-drawer-resizer");
    if (drawerEl && resizerEl) {
      const applyDrawerWidth = (px) => {
        const minW = 340;
        const maxW = Math.max(minW, Math.floor(window.innerWidth * 0.72));
        const clamped = Math.max(minW, Math.min(maxW, Math.round(px)));
        drawerEl.classList.remove("is-expanded");
        drawerEl.style.setProperty("--drawer-w", `${clamped}px`);
        return clamped;
      };
      try {
        const savedWidth = Number(localStorage.getItem("soma.drawerWidth"));
        if (Number.isFinite(savedWidth) && savedWidth >= 340) {
          applyDrawerWidth(savedWidth);
        }
      } catch {
        // ignore storage errors
      }
      let dragging = false;
      resizerEl.addEventListener("pointerdown", (e) => {
        dragging = true;
        drawerEl.classList.add("is-resizing");
        if (resizerEl.setPointerCapture) resizerEl.setPointerCapture(e.pointerId);
        e.preventDefault();
      });
      resizerEl.addEventListener("pointermove", (e) => {
        if (!dragging) return;
        const nextW = window.innerWidth - e.clientX;
        applyDrawerWidth(nextW);
      });
      const finishResize = (e) => {
        if (!dragging) return;
        dragging = false;
        drawerEl.classList.remove("is-resizing");
        if (resizerEl.releasePointerCapture && e && e.pointerId !== undefined) {
          try { resizerEl.releasePointerCapture(e.pointerId); } catch {}
        }
        const width = drawerEl.getBoundingClientRect().width;
        try { localStorage.setItem("soma.drawerWidth", String(Math.round(width))); } catch {}
      };
      resizerEl.addEventListener("pointerup", finishResize);
      resizerEl.addEventListener("pointercancel", finishResize);
      resizerEl.addEventListener("keydown", (e) => {
        if (e.key === "ArrowLeft" || e.key === "ArrowRight") {
          e.preventDefault();
          const cur = drawerEl.getBoundingClientRect().width;
          const next = applyDrawerWidth(cur + (e.key === "ArrowLeft" ? 28 : -28));
          try { localStorage.setItem("soma.drawerWidth", String(next)); } catch {}
        }
      });
    }

    if (typeof UI.bindComposerUxEvents === "function") {
      UI.bindComposerUxEvents();
    }

    const drawerHomeBtn = $("btn-drawer-home");
    if (drawerHomeBtn) {
      drawerHomeBtn.addEventListener("click", () => {
        UI.setInspectorOpen(false);
        const input = $("studio-input");
        if (input && typeof input.focus === "function") input.focus();
      });
    }

    const expandDrawerBtn = $("btn-expand-drawer");
    if (expandDrawerBtn) {
      expandDrawerBtn.addEventListener("click", () => {
        const drawer = $("right-drawer");
        if (!drawer) return;
        drawer.style.removeProperty("--drawer-w");
        const expanded = drawer.classList.toggle("is-expanded");
        expandDrawerBtn.setAttribute("aria-pressed", String(expanded));
      });
    }

    document.querySelectorAll("[data-panel-launch]").forEach((btn) => {
      btn.addEventListener("click", () => {
        const target = btn.dataset.panelLaunch;
        if (target === "tui") UI.runOpenNativeTui();
        else if (target === "gateway") UI.openGatewayDialog();
        else if (target === "review") UI.openReviewWorkbench();
        else if (target !== "geek") UI.setDrawerView(target);
      });
    });

    document.querySelectorAll("[data-drawer-tab]").forEach((btn) => {
      btn.addEventListener("click", () => {
        UI.setDrawerView(btn.dataset.drawerTab);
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
        UI.appendFeed("memory", `MEMORY SAVED · ${entry.topic}`, entry.content, [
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
        UI.renderRecallHits(hits);
        showToast(`召回 ${hits.length} 条记忆`);
      } catch (err) {
        if (typeof UI.renderRecallError === "function") UI.renderRecallError(err.message);
        showToast(err.message, true);
      }
    });

    $("btn-export-audit").addEventListener("click", () =>
      UI.runExportAudit().catch((err) => showToast(err.message, true))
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
        await UI.runDispatch(
          $("disp-prompt").value,
          $("disp-role").value,
          $("disp-workspace").value.trim() || null
        );
      } catch (err) {
        $("dispatch-result-box").textContent = err.message;
        showToast(err.message, true);
      }
    });

    const annForm = $("diff-annotation-form");
    if (annForm) {
      annForm.addEventListener("submit", async (e) => {
        e.preventDefault();
        if (!state.activeSessionId) return;
        const startLine = Number($("ann-start-line").value);
        const endLineRaw = $("ann-end-line").value.trim();
        const endLine = endLineRaw ? Number(endLineRaw) : null;
        try {
          await API.addAnnotation(state.activeSessionId, {
            file_path: $("ann-file-path").value.trim(),
            start_line: startLine,
            end_line: endLine,
            comment: $("ann-comment").value.trim(),
            timestamp_ms: Date.now(),
          });
          $("ann-comment").value = "";
          await UI.refreshAnnotations();
          if (typeof UI.updateChatTaskSummaryBar === "function") UI.updateChatTaskSummaryBar();
          showToast("已暂存行级批注");
        } catch (err) {
          showToast(err.message, true);
        }
      });
    }

    const feedAnnBtn = $("btn-feed-annotations");
    if (feedAnnBtn) {
      feedAnnBtn.addEventListener("click", async () => {
        if (feedAnnBtn.disabled) return;
        if (!state.activeSessionId || !Array.isArray(state.annotations) || !state.annotations.length) {
          showToast("暂无暂存批注", true);
          return;
        }
        feedAnnBtn.disabled = true;
        try {
          const dryRun = !(state.gateway && state.gateway.configured);
          await API.feedAnnotations(state.activeSessionId, {
            dry_run: dryRun,
            stream: !dryRun,
            clear_after_feed: true,
            timestamp_ms: Date.now(),
          });
          await UI.refreshAnnotations();
          if (typeof UI.updateChatTaskSummaryBar === "function") UI.updateChatTaskSummaryBar();
          showToast("已将批注回喂 Agent");
        } catch (err) {
          showToast(err.message, true);
        } finally {
          const stillHas = Boolean(
            state.activeSessionId && Array.isArray(state.annotations) && state.annotations.length
          );
          feedAnnBtn.disabled = !stillHas;
        }
      });
    }

    const clearAnnBtn = $("btn-clear-annotations");
    if (clearAnnBtn) {
      clearAnnBtn.addEventListener("click", async () => {
        if (clearAnnBtn.disabled) return;
        if (!state.activeSessionId || !Array.isArray(state.annotations) || !state.annotations.length) {
          showToast("暂无暂存批注", true);
          return;
        }
        clearAnnBtn.disabled = true;
        try {
          await API.clearAnnotations(state.activeSessionId);
          await UI.refreshAnnotations();
          if (typeof UI.updateChatTaskSummaryBar === "function") UI.updateChatTaskSummaryBar();
          showToast("已清空暂存批注");
        } catch (err) {
          showToast(err.message, true);
        } finally {
          const stillHas = Boolean(
            state.activeSessionId && Array.isArray(state.annotations) && state.annotations.length
          );
          clearAnnBtn.disabled = !stillHas;
        }
      });
    }

    const loadDiffBtn = $("btn-load-diff");
    if (loadDiffBtn) {
      loadDiffBtn.addEventListener("click", async () => {
        const box = $("workspace-diff-box");
        try {
          const res = await API.getWorkspaceDiff();
          if (box) {
            box.textContent = res.unified_diff || res.diff || JSON.stringify(res, null, 2);
            box.classList.remove("is-hidden");
          }
        } catch (err) {
          showToast(err.message, true);
        }
      });
    }

    const applyWtForm = $("apply-worktree-form");
    if (applyWtForm) {
      applyWtForm.addEventListener("submit", async (e) => {
        e.preventDefault();
        const box = $("delivery-result-box");
        const files = $("apply-wt-files")
          .value.split(",")
          .map((s) => s.trim())
          .filter(Boolean);
        try {
          const res = await API.applyWorktree({
            worktree_path: $("apply-wt-path").value.trim(),
            owned_files: files,
            confirmed: Boolean($("apply-wt-confirm").checked),
          });
          if (box) {
            box.textContent = JSON.stringify(res, null, 2);
            box.classList.remove("is-hidden");
          }
          showToast($("apply-wt-confirm").checked ? "已应用 Worktree 改动" : "已生成 Worktree 预览");
        } catch (err) {
          showToast(err.message, true);
        }
      });
    }

    const commitForm = $("git-commit-form");
    if (commitForm) {
      commitForm.addEventListener("submit", async (e) => {
        e.preventDefault();
        const box = $("delivery-result-box");
        try {
          const res = await API.commitWorkspace({
            message: $("commit-message").value.trim(),
            confirmed: Boolean($("commit-confirm").checked),
          });
          if (box) {
            box.textContent = JSON.stringify(res, null, 2);
            box.classList.remove("is-hidden");
          }
          showToast($("commit-confirm").checked ? "已提交到本地仓库（未 push）" : "已生成提交预览");
        } catch (err) {
          showToast(err.message, true);
        }
      });
    }

    const prDraftBtn = $("btn-pr-draft");
    if (prDraftBtn) {
      prDraftBtn.addEventListener("click", async () => {
        const box = $("delivery-result-box");
        try {
          const res = await API.createPrDraft({});
          if (box) {
            box.textContent = JSON.stringify(res, null, 2);
            box.classList.remove("is-hidden");
          }
          showToast("已生成 PR 草稿");
        } catch (err) {
          showToast(err.message, true);
        }
      });
    }

    if (typeof UI.bindReviewWorkbenchEvents === "function") {
      UI.bindReviewWorkbenchEvents();
    }

    const geekPermBtn = $("geek-permission-pill");
    if (geekPermBtn) geekPermBtn.addEventListener("click", () => UI.openCommandPalette("权限"));
    const paletteTrigger = $("btn-open-command-palette");
    if (paletteTrigger) paletteTrigger.addEventListener("click", () => UI.openCommandPalette(""));
    UI.bindCommandPaletteEvents();

    // Full auto requires explicit selection, never a shortcut cycle.
    const PERM_CYCLE = ["plan_only", "safe_auto", "auto_edit", "ask_all"];

    window.addEventListener("keydown", (e) => {
      const hasOpenModal = Boolean(document.querySelector("dialog[open]"));
      if (e.key === "Escape") {
        if (typeof UI.isComposerSuggestOpen === "function" && UI.isComposerSuggestOpen()) {
          e.preventDefault();
          UI.closeComposerSuggest();
          return;
        }
        const filterIn = $("session-filter-input");
        if (filterIn && document.activeElement === filterIn) {
          return;
        }
        const pop = $("settings-popover");
        const permPop = $("permission-quick-popover");
        const wsPop = $("workspace-quick-popover");
        const morePop = $("composer-more-popover");
        if (
          hasOpenModal ||
          (pop && pop.matches(":popover-open")) ||
          (permPop && permPop.matches(":popover-open")) ||
          (wsPop && wsPop.matches(":popover-open")) ||
          (morePop && morePop.matches(":popover-open"))
        ) {
          return;
        }
        if (state.viewMode === "studio") {
          if (typeof UI.isCompanionOpen === "function" && UI.isCompanionOpen()) {
            e.preventDefault();
            if (typeof UI.isCompanionFullscreen === "function" && UI.isCompanionFullscreen()) {
              UI.setCompanionFullscreen(false);
            } else {
              UI.setCompanionOpen(false);
              const trigger = $("btn-toggle-inspector") || $("studio-input");
              if (trigger) trigger.focus();
            }
            return;
          }
          const drawer = $("right-drawer");
          if (drawer && !drawer.classList.contains("is-collapsed")) {
            e.preventDefault();
            UI.setInspectorOpen(false);
            const trigger = $("btn-toggle-inspector") || $("studio-input");
            if (trigger) trigger.focus();
            return;
          }
        }
        if (state.turnRunning && state.activeSessionId) {
          const targetSid = state.activeSessionId;
          e.preventDefault();
          API.cancelTurn(targetSid)
            .then(() => showToast("正在停止生成… (Esc)"))
            .catch((err) => showToast(`停止失败: ${err.message}`, true));
          return;
        }
      }
      if (
        e.key === "Tab" && e.shiftKey &&
        !e.ctrlKey &&
        !e.metaKey &&
        !e.altKey &&
        !hasOpenModal &&
        (e.target === $("studio-input") || e.target === document.body)
      ) {
        const cur =
          (state.activeSessionId && UI.getSessionMeta(state.activeSessionId).permissionMode) ||
          "safe_auto";
        const idx = PERM_CYCLE.indexOf(cur);
        const next = idx < 0 ? "safe_auto" : PERM_CYCLE[(idx + 1) % PERM_CYCLE.length];
        e.preventDefault();
        UI.switchPermissionModeRemote(next);
        return;
      }
      if ((e.ctrlKey || e.metaKey) && e.shiftKey && e.key.toLowerCase() === "t") {
        e.preventDefault();
        UI.switchViewModeRemote(state.viewMode === "geek_tui" ? "studio" : "geek_tui");
      } else if ((e.ctrlKey || e.metaKey) && !e.shiftKey && e.key.toLowerCase() === "k") {
        e.preventDefault();
        const dlg = $("command-palette-dialog");
        if (dlg && dlg.open) dlg.close();
        else UI.openCommandPalette("");
      } else if ((e.ctrlKey || e.metaKey) && !e.shiftKey && e.key.toLowerCase() === "n" && !hasOpenModal) {
        e.preventDefault();
        UI.createQuickSession();
      } else if ((e.ctrlKey || e.metaKey) && !e.shiftKey && e.key === "." && !hasOpenModal) {
        e.preventDefault();
        toggleCompanionRespectingNarrow();
      } else if ((e.ctrlKey || e.metaKey) && !e.shiftKey && e.key.toLowerCase() === "b") {
        e.preventDefault();
        if (isLeftRailOpen()) {
          UI.setSidebarCollapsed(true);
        } else {
          openLeftRailRespectingNarrow();
        }
      } else if (e.altKey && !e.ctrlKey && !e.metaKey && !e.shiftKey && !hasOpenModal) {
        const k = e.key.toLowerCase();
        if (k === "y" && state.pendingApprovals.size > 0) {
          e.preventDefault();
          UI.resolveActiveApprovalByHotkey(true);
        } else if (k === "n" && state.pendingApprovals.size > 0) {
          e.preventDefault();
          UI.resolveActiveApprovalByHotkey(false);
        }
      }
    });
  }

  function installGlobalErrorBoundary() {
    if (globalErrorBoundaryInstalled) return;
    globalErrorBoundaryInstalled = true;
    window.addEventListener("error", (event) => {
      UI.recordRuntimeError(
        "window.error",
        (event && (event.error || event.message)) || "未知页面错误",
        { toast: true, toastPrefix: "页面运行异常" }
      );
    });
    window.addEventListener("unhandledrejection", (event) => {
      UI.recordRuntimeError(
        "window.unhandledrejection",
        (event && event.reason) || "未处理的异步异常",
        { toast: true, toastPrefix: "异步任务异常" }
      );
    });
  }

  async function bootstrap() {
    installGlobalErrorBoundary();
    bindEvents();
    if (typeof API.getUiPrefs === "function" && typeof UI.hydrateUiPrefs === "function") {
      await API.getUiPrefs().then(UI.hydrateUiPrefs).catch(() => {});
    }
    UI.sendWindowHeartbeat();
    setInterval(UI.sendWindowHeartbeat, 3000);
    document.addEventListener("visibilitychange", () => {
      if (!document.hidden) UI.sendWindowHeartbeat();
    });
    window.addEventListener("focus", UI.sendWindowHeartbeat);
    window.addEventListener("pageshow", () => {
      if (typeof UI.resetWindowClosedFlag === "function") UI.resetWindowClosedFlag();
      UI.sendWindowHeartbeat();
    });
    window.addEventListener("pagehide", UI.notifyWindowClosed);
    window.addEventListener("beforeunload", UI.notifyWindowClosed);
    UI.setSidebarCollapsed(window.innerWidth < 900);
    UI.setInspectorOpen(false);
    enforceNarrowExclusion("left");
    if (window.matchMedia) {
      const mql = window.matchMedia("(prefers-color-scheme: dark)");
      mql.addEventListener("change", (e) => {
        UI.syncThemeControls(UI.currentThemeChoice(), e.matches);
      });
    }
    try {
      const meta = await API.getMeta();
      state.meta = meta;
      $("brand-meta").textContent = `v${meta.version} · ${meta.license}`;
      $("status-bridge-url").textContent = `bridge: ${meta.bridge_url} (${meta.mode})`;
      $("status-shell-info").textContent = `shell: ${meta.shell_kind}`;
    } catch (err) {
      showToast(`元信息读取失败: ${err.message}`, true);
    }

    API.getConfig()
      .then((cfg) => UI.renderConfigAndSandbox(cfg))
      .catch((err) => {
        UI.recordRuntimeError("bootstrap.getConfig", err);
        UI.renderSandboxPill(null);
      });

    try {
      state.sessions = await API.listSessions();
      if (!state.sessions.length) {
        await API.createSession({
          session_id: "default",
          model_id: "axon-default",
          provider_id: "axon-local",
          timestamp_ms: Date.now(),
        });
        state.sessions = await API.listSessions();
      }
      const isArchived = (s) =>
        Boolean(s && typeof UI.isSessionArchived === "function" && UI.isSessionArchived(s.session_id));
      // An empty chat from another project may regain a higher mode when its root is restored.
      const currentRoot = state.workspaceRoot || (await API.getTools().catch(() => null))?.workspace_root;
      const isReusableEmpty = (s) =>
        Boolean(
          s &&
          !isArchived(s) &&
          !s.permission_customized &&
          (!s.workspace_root || (currentRoot &&
            UI.normalizeWsPathKey(s.workspace_root) === UI.normalizeWsPathKey(currentRoot))) &&
          (s.permission_mode || "safe_auto") === (state.defaultPermissionMode || "safe_auto") &&
          Number(s.turn_count || 0) === 0 &&
          !UI.hasSavedDraft(s.session_id)
        );
      let preferred =
        state.sessions.find((s) => isReusableEmpty(s) && s.session_id === "default") ||
        state.sessions.find((s) => isReusableEmpty(s));
      if (!preferred) {
        const newSid = `chat-${window.crypto.randomUUID()}`;
        await API.createSession({
          session_id: newSid,
          model_id: "axon-default",
          provider_id: "axon-local",
          timestamp_ms: Date.now(),
        });
        state.sessions = await API.listSessions();
        preferred =
          state.sessions.find((s) => s && s.session_id === newSid) || { session_id: newSid };
      }
      const staleEmpty = state.sessions.filter(
        (s) =>
          s &&
          s.session_id !== preferred.session_id &&
          UI.isEmptyQuickSessionSummary(s) &&
          !isArchived(s) &&
          !UI.hasSavedDraft(s.session_id)
      );
      let savedViewMode = null;
      try {
        const raw = localStorage.getItem("soma.viewMode");
        if (raw === "studio" || raw === "geek_tui") savedViewMode = raw;
      } catch {}
      if (savedViewMode) {
        UI.applyViewMode(savedViewMode, true);
        await UI.selectSession(preferred.session_id, false);
      } else {
        await UI.selectSession(preferred.session_id, false, { adoptSessionMode: true });
      }
      if (staleEmpty.length) {
        await Promise.allSettled(
          staleEmpty.map((s) =>
            UI.discardEmptySessionIfUnused(s.session_id)
          )
        );
        await UI.refreshSessions();
      }
    } catch (err) {
      UI.appendFeed("error", "BOOTSTRAP FAILED", err.message);
      showToast(`初始化失败: ${err.message}`, true);
    }

    await UI.refreshGatewayStatus();
    if (typeof UI.autoRestoreGatewayIfPossible === "function") {
      await UI.autoRestoreGatewayIfPossible();
    }
    if (typeof UI.syncGatewayBanner === "function") UI.syncGatewayBanner();
    await UI.refreshToolsOverview();
    await UI.refreshLspStatus();
    await UI.refreshExtensions();
    await UI.refreshEngine();
    if (typeof UI.initExtensionSlots === "function") UI.initExtensionSlots();
    if (typeof UI.initAutomationPanel === "function") UI.initAutomationPanel();
    if (typeof UI.initOnboarding === "function") UI.initOnboarding();
    if (typeof UI.initSystemMetricsCard === "function") UI.initSystemMetricsCard();
    if (typeof UI.updateChatTaskSummaryBar === "function") UI.updateChatTaskSummaryBar();
    state.engineTimer = setInterval(UI.refreshEngine, 10000);
  }

  function notifyDesktopIfBackground(title, body, tag) {
    if (!state.desktopNotifyEnabled) return;
    if (!document.hidden && typeof document.hasFocus === "function" && document.hasFocus()) return;
    const cleanTitle = String(title || "Soma").trim().slice(0, 120);
    const cleanBody = String(body || "").replace(/\s+/g, " ").trim().slice(0, 180);
    if (!cleanTitle) return;
    API.sendDesktopNotification({
      title: cleanTitle,
      body: cleanBody,
      tag: tag || "synoe",
    }).catch(() => {});
  }

  Object.assign(UI, {
    notifyDesktopIfBackground,
    installGlobalErrorBoundary,
    bindEvents,
    bootstrap,
  });

  document.addEventListener("DOMContentLoaded", bootstrap);
})();
