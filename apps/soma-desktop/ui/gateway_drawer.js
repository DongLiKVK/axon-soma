(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { API, state, $, showToast } = UI;

  const GATEWAY_PRESETS = {
    openai: {
      provider_id: "openai",
      endpoint_url: "https://api.openai.com/v1",
      default_model: "gpt-4o-mini",
      api_format: "openai_compat",
      env_var: "OPENAI_API_KEY",
    },
    anthropic: {
      provider_id: "anthropic",
      endpoint_url: "https://api.anthropic.com",
      default_model: "claude-sonnet-4-5",
      api_format: "anthropic_messages",
      env_var: "ANTHROPIC_API_KEY",
    },
    deepseek: {
      provider_id: "deepseek",
      endpoint_url: "https://api.deepseek.com/v1",
      default_model: "deepseek-chat",
      api_format: "openai_compat",
      env_var: "DEEPSEEK_API_KEY",
    },
    gemini: {
      provider_id: "gemini",
      endpoint_url: "https://generativelanguage.googleapis.com/v1beta/openai",
      default_model: "gemini-2.5-flash",
      api_format: "openai_compat",
      env_var: "GEMINI_API_KEY",
    },
    ollama: {
      provider_id: "ollama",
      endpoint_url: "http://127.0.0.1:11434/v1",
      default_model: "qwen3:8b",
      api_format: "openai_compat",
      env_var: "",
    },
    custom: {
      provider_id: "custom",
      endpoint_url: "https://",
      default_model: "",
      api_format: "openai_compat",
      env_var: "CUSTOM_API_KEY",
    },
  };

  function setGatewayTestStatus(level, message) {
    const box = $("gw-test-status");
    if (!box) return;
    if (!message) {
      box.textContent = "";
      box.className = "gw-test-status is-hidden";
      return;
    }
    const cls =
      level === "ok"
        ? "is-ok"
        : level === "warn"
          ? "is-warn"
          : level === "err"
            ? "is-err"
            : "";
    box.textContent = message;
    box.className = `gw-test-status${cls ? ` ${cls}` : ""}`;
  }

  function syncGatewayStorageUi() {
    const localRadio = $("gw-storage-local");
    const envRow = $("gw-env-row");
    const isLocal = Boolean(localRadio && localRadio.checked);
    if (envRow) envRow.classList.toggle("is-hidden", !isLocal);
  }

  function openGatewayDialog(opts) {
    UI.closeSettingsPopover();
    const banner = $("gw-onboarding-banner");
    const fromFirst = Boolean(opts && opts.fromFirstMessage);
    if (banner) banner.classList.toggle("is-hidden", !fromFirst);
    setGatewayTestStatus("", "");
    syncGatewayStorageUi();
    const dlg = $("gateway-dialog");
    if (dlg && typeof dlg.showModal === "function" && !dlg.open) {
      dlg.showModal();
      const target =
        $("gw-endpoint-url") && !$("gw-endpoint-url").value.trim()
          ? $("gw-endpoint-url")
          : $("gw-api-key");
      if (target && typeof target.focus === "function") target.focus();
    }
  }

  function redactClientDiagnostics(text) {
    let out = String(text || "");
    const secretPrefixes = [
      ["sk", "-"],
      ["sk", "_"],
      ["AI", "za"],
      ["gh", "p_"],
      ["gh", "o_"],
      ["gh", "u_"],
      ["gh", "s_"],
      ["gh", "r_"],
      ["github_", "pat_"],
      ["xo", "xb-"],
      ["AK", "IA"],
      ["AS", "IA"],
      ["md", "cg1."],
      ["tk", "_"],
    ].map(([a, b]) => `${a}${b}`);
    for (const prefix of secretPrefixes) {
      const re = new RegExp(
        `\\b${prefix.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}[A-Za-z0-9._+/=-]+`,
        "gi"
      );
      out = out.replace(re, "[REDACTED_SECRET]");
    }
    out = out.replace(/\b(Bearer\s+)[A-Za-z0-9._+/=-]+/gi, "$1[REDACTED_SECRET]");
    out = out.replace(
      /\b(?:10\.\d{1,3}\.\d{1,3}\.\d{1,3}|192\.168\.\d{1,3}\.\d{1,3}|172\.(?:1[6-9]|2\d|3[0-1])\.\d{1,3}\.\d{1,3}|169\.254\.\d{1,3}\.\d{1,3}|100\.(?:6[4-9]|[7-9]\d|1[01]\d|12[0-7])\.\d{1,3}\.\d{1,3})\b/g,
      "[REDACTED_PRIVATE_IP]"
    );
    out = out.replace(/\b(?:fe80|fc00|fd[0-9a-f]{2}):[0-9a-f:]*/gi, "[REDACTED_PRIVATE_IP]");
    return out;
  }

  async function copyTextWithFallback(text) {
    if (navigator.clipboard && typeof navigator.clipboard.writeText === "function") {
      try {
        await navigator.clipboard.writeText(text);
        return true;
      } catch {
        // Fallback below for restricted webview clipboard permissions.
      }
    }
    const ta = document.createElement("textarea");
    ta.value = text;
    ta.setAttribute("readonly", "");
    ta.style.position = "fixed";
    ta.style.opacity = "0";
    document.body.appendChild(ta);
    ta.select();
    let ok = false;
    try {
      ok = document.execCommand("copy");
    } catch {
      ok = false;
    } finally {
      ta.remove();
    }
    return ok;
  }

  async function copyDiagnosticsReport() {
    UI.closeSettingsPopover();
    try {
      const data = await API.getDiagnostics();
      const base = (data && data.report_markdown) || JSON.stringify(data, null, 2);
      const themeChoice =
        typeof UI.currentThemeChoice === "function" ? UI.currentThemeChoice() : "system";
      const clientLines = [
        `- 视口尺寸：\`${window.innerWidth}x${window.innerHeight}\``,
        `- 外观主题：\`${themeChoice}\``,
      ].join("\n");
      const redacted = redactClientDiagnostics(`${base}\n\n${clientLines}`);
      const copied = await copyTextWithFallback(redacted);
      if (copied) {
        showToast("已复制脱敏诊断信息（可直接粘贴到 GitHub Issue）");
      } else {
        showToast("未能自动写入剪贴板，请手动复制", true);
      }
    } catch (err) {
      showToast(`获取诊断信息失败: ${err.message}`, true);
    }
  }

  function syncGatewayBanner() {
    const banner = $("gateway-status-banner");
    const bannerText = $("gateway-banner-text");
    const retryBtn = $("btn-banner-retry");
    const dryrunBtn = $("btn-banner-dryrun");
    const modelDot = $("empty-model-dot");
    const modelLabel = $("empty-model-label");
    const modeBadge = $("empty-loading-mode-badge");

    if (modeBadge) {
      modeBadge.textContent = state.toolLoadingMode || "progressive";
    }

    const gw = state.gateway;
    const configured = Boolean(gw && gw.configured);
    const offline = configured && state.gatewayReachable === false;
    const dryrun = !configured && Boolean(state.allowDryRunWithoutGateway);

    if (modelDot) {
      modelDot.classList.remove("is-ok", "is-offline", "is-dryrun");
      if (offline) modelDot.classList.add("is-offline");
      else if (configured) modelDot.classList.add("is-ok");
      else if (dryrun) modelDot.classList.add("is-dryrun");
    }

    if (modelLabel) {
      if (offline) {
        modelLabel.textContent = `${gw.default_model || gw.provider_id || "模型"} · 离线`;
      } else if (configured) {
        modelLabel.textContent = gw.default_model || gw.provider_id || "已连接";
      } else if (dryrun) {
        modelLabel.textContent = "离线预览 (Dry-Run)";
      } else {
        modelLabel.textContent = "未连接模型";
      }
    }

    if (!banner) return;
    banner.classList.remove("is-offline");
    if (offline && !state.gatewayBannerDismissed) {
      banner.classList.add("is-offline");
      banner.classList.remove("is-hidden");
      if (bannerText) {
        bannerText.textContent = `主网关不可达（${gw.provider_id || "gateway"} · ${gw.default_model || "未命名"}），可重试连通、调整配置或切换到离线预览。`;
      }
      if (retryBtn) retryBtn.classList.remove("is-hidden");
      if (dryrunBtn) dryrunBtn.classList.remove("is-hidden");
    } else if (!configured && !dryrun && !state.gatewayBannerDismissed) {
      banner.classList.remove("is-hidden");
      if (bannerText) {
        bannerText.textContent = "尚未配置模型网关。你可以随时点击配置模型，或先切换到离线预览体验完整工作台。";
      }
      if (retryBtn) retryBtn.classList.remove("is-hidden");
      if (dryrunBtn) dryrunBtn.classList.remove("is-hidden");
    } else {
      banner.classList.add("is-hidden");
    }
  }

  async function retryGatewayConnection() {
    const retryBtn = $("btn-banner-retry");
    if (retryBtn) retryBtn.disabled = true;
    try {
      const gw = await API.getGateway();
      state.gateway = gw;
      if (!gw || !gw.configured) {
        state.gatewayReachable = null;
        state.gatewayBannerDismissed = false;
        syncGatewayBanner();
        showToast("尚未配置模型网关，请先点击「配置模型」或切换到离线预览。");
        return;
      }
      const res = await API.testGateway({
        api_format: gw.api_format || "openai_compat",
        provider_id: gw.provider_id || "custom",
        endpoint_url: gw.endpoint_url || "",
        default_model: gw.default_model || "default",
        api_key: null,
        api_key_env: gw.api_key_env || null,
      });
      if (res && res.ok) {
        state.gatewayReachable = true;
        state.gatewayBannerDismissed = false;
        showToast("模型网关已恢复连通");
      } else {
        state.gatewayReachable = false;
        state.gatewayBannerDismissed = false;
        showToast((res && res.message) || "网关仍不可达，请检查端点或密钥", true);
      }
      syncGatewayBanner();
    } catch (err) {
      state.gatewayReachable = false;
      state.gatewayBannerDismissed = false;
      syncGatewayBanner();
      showToast(`重试连通失败：${err.message}`, true);
    } finally {
      if (retryBtn) retryBtn.disabled = false;
    }
  }

  async function refreshGatewayStatus() {
    try {
      const gw = await API.getGateway();
      state.gateway = gw;
      if (gw && gw.configured && state.gatewayReachable === null) {
        state.gatewayReachable = true;
      } else if (!gw || !gw.configured) {
        state.gatewayReachable = null;
      }
      const badge = $("gw-status-badge");
      const modelLabel = $("composer-model-label");
      const menuHint = $("menu-model-hint");
      if (gw.configured) {
        const displayModel = gw.default_model || gw.provider_id || "已连接";
        badge.textContent = `已连接 · ${gw.provider_id}`;
        badge.className = "badge badge-emerald";
        $("gw-api-format").value = gw.api_format || "openai_compat";
        $("gw-provider-id").value = gw.provider_id || "";
        $("gw-endpoint-url").value = gw.endpoint_url || "";
        $("gw-model").value = gw.default_model || "";
        if (modelLabel) modelLabel.textContent = displayModel;
        if (menuHint) menuHint.textContent = displayModel;
      } else {
        badge.textContent = "未配置";
        badge.className = "badge badge-subtle";
        if (modelLabel) modelLabel.textContent = "连接模型";
        if (menuHint) menuHint.textContent = "未配置";
      }
      syncGatewayBanner();
    } catch {
      if (state.gateway && state.gateway.configured) {
        state.gatewayReachable = false;
      }
      syncGatewayBanner();
    }
  }

  async function runOpenNativeTui() {
    if (!state.activeSessionId) return;
    try {
      const res = await API.openNativeTui(state.activeSessionId);
      UI.appendFeed(
        "system",
        "NATIVE TUI HANDOFF",
        res.spawned
          ? `Launched native soma-tui: ${res.command_preview}`
          : `Preview (not spawned): ${res.command_preview}`
      );
      showToast(res.spawned ? "已拉起原生 soma-tui 终端" : "已生成 TUI 启动命令");
    } catch (err) {
      UI.appendFeed("error", "OPEN NATIVE TUI FAILED", err.message);
      showToast(`无法打开原生 TUI: ${err.message}`, true);
    }
  }

  function bindGatewayDrawerEvents() {
    const gatewayDialog = $("gateway-dialog");
    const closeGatewayBtn = $("btn-close-gateway-dialog");
    if (closeGatewayBtn && gatewayDialog) {
      closeGatewayBtn.addEventListener("click", () => gatewayDialog.close());
    }
    if (gatewayDialog && !("closedBy" in HTMLDialogElement.prototype)) {
      const outsideDialog = (event, dlg) => {
        const rect = dlg.getBoundingClientRect();
        return (
          event.clientX < rect.left ||
          event.clientX > rect.right ||
          event.clientY < rect.top ||
          event.clientY > rect.bottom
        );
      };
      let pressedOutside = false;
      gatewayDialog.addEventListener("pointerdown", (event) => {
        pressedOutside = outsideDialog(event, gatewayDialog);
      });
      gatewayDialog.addEventListener("pointerup", (event) => {
        if (pressedOutside && outsideDialog(event, gatewayDialog)) {
          gatewayDialog.close();
        }
        pressedOutside = false;
      });
    }

    const continueDryRunBtn = $("btn-gw-continue-dryrun");
    if (continueDryRunBtn) {
      continueDryRunBtn.addEventListener("click", async () => {
        state.allowDryRunWithoutGateway = true;
        const pending = state.pendingFirstMessage;
        state.pendingFirstMessage = null;
        if (gatewayDialog && gatewayDialog.open) gatewayDialog.close();
        if (pending) {
          const studioInput = $("studio-input");
          if (studioInput && studioInput.value.trim() === pending) {
            studioInput.value = "";
          }
          try {
            await UI.runDryTurn(pending);
          } catch (err) {
            UI.appendFeed("error", "SUBMIT FAILED", err.message);
            showToast(err.message, true);
          }
        }
      });
    }

    const toggleKeyBtn = $("btn-toggle-gw-key");
    if (toggleKeyBtn) {
      toggleKeyBtn.addEventListener("click", () => {
        const keyInput = $("gw-api-key");
        if (!keyInput) return;
        const reveal = keyInput.type === "password";
        keyInput.type = reveal ? "text" : "password";
        toggleKeyBtn.setAttribute("aria-pressed", String(reveal));
        toggleKeyBtn.textContent = reveal ? "隐藏" : "显示";
      });
    }

    document.querySelectorAll('input[name="gw-storage-mode"]').forEach((radio) => {
      radio.addEventListener("change", syncGatewayStorageUi);
    });

    document.querySelectorAll("[data-gw-preset]").forEach((btn) => {
      btn.addEventListener("click", () => {
        const preset = GATEWAY_PRESETS[btn.dataset.gwPreset];
        if (!preset) return;
        $("gw-api-format").value = preset.api_format;
        $("gw-provider-id").value = preset.provider_id;
        $("gw-endpoint-url").value = preset.endpoint_url;
        $("gw-model").value = preset.default_model;
        if ($("gw-api-key-env") && preset.env_var !== undefined) {
          $("gw-api-key-env").value = preset.env_var;
        }
        setGatewayTestStatus("", "");
        if (btn.dataset.gwPreset === "custom" && $("gw-endpoint-url")) {
          $("gw-endpoint-url").focus();
        }
      });
    });

    const testGwBtn = $("btn-gw-test");
    if (testGwBtn) {
      testGwBtn.addEventListener("click", async () => {
        const endpoint = $("gw-endpoint-url").value.trim();
        if (!endpoint) {
          setGatewayTestStatus("warn", "请先填写接口地址后再测试连通性。");
          $("gw-endpoint-url").focus();
          return;
        }
        testGwBtn.disabled = true;
        setGatewayTestStatus("", "正在探测端点连通性…");
        try {
          const apiKey = $("gw-api-key").value.trim();
          const apiKeyEnv = $("gw-api-key-env") ? $("gw-api-key-env").value.trim() : "";
          const res = await API.testGateway({
            api_format: $("gw-api-format").value,
            provider_id: $("gw-provider-id").value.trim() || "custom",
            endpoint_url: endpoint,
            default_model: $("gw-model").value.trim() || "default",
            api_key: apiKey || null,
            api_key_env: apiKeyEnv || null,
          });
          if (res && res.ok) {
            setGatewayTestStatus("ok", res.message || "连接成功");
          } else if (res && res.reachable) {
            setGatewayTestStatus("warn", res.message || "端点可达，请检查参数");
          } else {
            setGatewayTestStatus("err", (res && res.message) || "无法连接到端点");
          }
        } catch (err) {
          setGatewayTestStatus("err", `测试失败：${err.message}`);
        } finally {
          testGwBtn.disabled = false;
        }
      });
    }

    const gwForm = $("gateway-config-form");
    if (gwForm) {
      gwForm.addEventListener("submit", async (e) => {
        e.preventDefault();
        const saveBtn = $("btn-gw-save");
        if (saveBtn) saveBtn.disabled = true;
        try {
          const apiKey = $("gw-api-key").value.trim();
          const apiKeyEnv = $("gw-api-key-env") ? $("gw-api-key-env").value.trim() : "";
          const isLocalSafe = Boolean($("gw-storage-local") && $("gw-storage-local").checked);
          const providerId = $("gw-provider-id").value.trim();
          const endpointUrl = $("gw-endpoint-url").value.trim();
          const defaultModel = $("gw-model").value.trim();
          const apiFormat = $("gw-api-format").value;

          await API.configureGateway({
            clear: false,
            api_format: apiFormat,
            provider_id: providerId,
            endpoint_url: endpointUrl,
            default_model: defaultModel,
            api_key: apiKey || null,
            api_key_env: isLocalSafe && apiKeyEnv ? apiKeyEnv : null,
          });

          if (isLocalSafe) {
            let baseCfg = {
              version: 1,
              sandbox_profile: "workspace_standard",
            };
            try {
              const currentCfg = await API.getConfig();
              if (currentCfg && currentCfg.config) baseCfg = { ...currentCfg.config };
            } catch {
              // Fallback to default config wrapper.
            }
            baseCfg.gateway = {
              provider_id: providerId,
              endpoint_url: endpointUrl,
              default_model: defaultModel,
              api_format: apiFormat,
              api_key_env: apiKeyEnv || null,
            };
            await API.saveUserConfig(baseCfg);
          }

          $("gw-api-key").value = "";
          const keyInput = $("gw-api-key");
          if (keyInput && keyInput.type !== "password") keyInput.type = "password";
          const toggleBtn = $("btn-toggle-gw-key");
          if (toggleBtn) {
            toggleBtn.setAttribute("aria-pressed", "false");
            toggleBtn.textContent = "显示";
          }

          state.gatewayReachable = true;
          state.gatewayBannerDismissed = false;
          await refreshGatewayStatus();
          const dlg = $("gateway-dialog");
          if (dlg && dlg.open) dlg.close();
          showToast(isLocalSafe ? "已启用并安全保存非密钥配置" : "已保存内存网关配置");

          const pending = state.pendingFirstMessage;
          state.pendingFirstMessage = null;
          if (pending && state.gateway && state.gateway.configured) {
            const studioInput = $("studio-input");
            if (studioInput && studioInput.value.trim() === pending) {
              studioInput.value = "";
            }
            await UI.runLiveTurn(pending);
          }
        } catch (err) {
          setGatewayTestStatus("err", `保存失败：${err.message}`);
          showToast(`网关配置失败: ${err.message}`, true);
        } finally {
          if (saveBtn) saveBtn.disabled = false;
        }
      });
    }

    const clearBtn = $("btn-gw-clear");
    if (clearBtn) {
      clearBtn.addEventListener("click", async () => {
        try {
          await API.configureGateway({ clear: true });
          setGatewayTestStatus("", "");
          state.gatewayReachable = null;
          state.gatewayBannerDismissed = false;
          await refreshGatewayStatus();
          showToast("已清空网关配置");
        } catch (err) {
          showToast(err.message, true);
        }
      });
    }

    const openTuiBtn = $("btn-open-tui");
    if (openTuiBtn) {
      openTuiBtn.addEventListener("click", () => {
        UI.closeSettingsPopover();
        runOpenNativeTui();
      });
    }

    const composerModel = $("btn-composer-model");
    if (composerModel) composerModel.addEventListener("click", () => openGatewayDialog());
    const emptyModelCapsule = $("btn-empty-model-capsule");
    if (emptyModelCapsule) emptyModelCapsule.addEventListener("click", () => openGatewayDialog());
    const menuGw = $("menu-open-gateway");
    if (menuGw) menuGw.addEventListener("click", () => openGatewayDialog());

    const bannerCfgBtn = $("btn-banner-configure");
    if (bannerCfgBtn) bannerCfgBtn.addEventListener("click", () => openGatewayDialog());
    const bannerRetryBtn = $("btn-banner-retry");
    if (bannerRetryBtn) bannerRetryBtn.addEventListener("click", () => retryGatewayConnection());
    const bannerDryrunBtn = $("btn-banner-dryrun");
    if (bannerDryrunBtn) {
      bannerDryrunBtn.addEventListener("click", () => {
        state.allowDryRunWithoutGateway = true;
        state.gatewayBannerDismissed = true;
        syncGatewayBanner();
        showToast("已切换到离线预览模式（Dry-Run）");
      });
    }
    const bannerDismissBtn = $("btn-banner-dismiss");
    if (bannerDismissBtn) {
      bannerDismissBtn.addEventListener("click", () => {
        state.gatewayBannerDismissed = true;
        syncGatewayBanner();
      });
    }
  }

  Object.assign(UI, {
    GATEWAY_PRESETS,
    setGatewayTestStatus,
    syncGatewayStorageUi,
    syncGatewayBanner,
    retryGatewayConnection,
    openGatewayDialog,
    copyTextWithFallback,
    copyDiagnosticsReport,
    refreshGatewayStatus,
    runOpenNativeTui,
    bindGatewayDrawerEvents,
  });
})();
