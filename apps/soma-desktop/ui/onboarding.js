(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const DISMISS_KEY = "soma.onboarding.dismissed.v1";
  const BACKEND_LABELS = {
    windows_dpapi: "Windows DPAPI",
    macos_keychain: "macOS Keychain",
    linux_secret_service: "Linux Secret Service",
    unavailable: "不可用",
  };
  const PRESET_ORDER = ["deepseek", "openai", "anthropic", "gemini", "openrouter", "siliconflow"];
  const PERM_OPTIONS = [
    { id: "safe_auto", title: "智能护栏（推荐）", desc: "读取自动放行，修改文件与运行命令前先请你确认。" },
    { id: "plan_only", title: "只读规划", desc: "仅分析与制定方案，不修改文件或执行命令。" },
    { id: "auto_edit", title: "自动编辑", desc: "文件修改自动执行，仅高风险命令需要确认。" },
  ];

  const wizard = {
    step: 1,
    workspacePath: "",
    wsDirty: false,
    apiKey: "",
    saveVault: null,
    selectedPreset: "deepseek",
    selectedLocal: null,
    selectedPerm: "safe_auto",
    vaultStatus: { supported: false, backend: "unavailable", diagnostic: null, saved_providers: [] },
    discovered: [],
  };
  let dialogEl = null;
  let finishing = false;
  let initSeq = 0;

  const api = () => UI.API || window.SomaAPI;
  const el = (tag, attrs, children) => UI.el(tag, attrs, children);
  const presetOf = (key) => (UI.GATEWAY_PRESETS && UI.GATEWAY_PRESETS[key]) || null;
  const toast = (msg, isError) => { if (typeof UI.showToast === "function") UI.showToast(msg, isError); };
  const persistDismissed = () => { try { localStorage.setItem(DISMISS_KEY, "1"); } catch {} };

  function setStatus(id, text, isError) {
    const node = document.getElementById(id);
    if (!node) return;
    node.textContent = text || "";
    node.classList.toggle("is-error", Boolean(isError));
    node.classList.toggle("is-hidden", !text);
  }

  function buildStepIndicator() {
    const labels = ["1. 工作区", "2. 模型与密钥", "3. 权限模式"];
    return el("div", { className: "onboarding-steps", role: "tablist", "aria-label": "配置步骤" }, labels.map((label, idx) => {
      const n = idx + 1;
      const cls = `onboarding-step-pill${wizard.step === n ? " is-active" : wizard.step > n ? " is-done" : ""}`;
      const btn = el("button", { type: "button", className: cls, role: "tab", "aria-selected": wizard.step === n ? "true" : "false", text: label });
      btn.addEventListener("click", () => { wizard.step = n; renderWizardBody(); });
      return btn;
    }));
  }

  function renderWorkspaceStep() {
    const input = el("input", { type: "text", id: "ob-workspace-input", className: "mono", value: wizard.workspacePath, placeholder: "输入项目目录绝对路径", "aria-label": "工作区路径" });
    input.addEventListener("input", () => { wizard.workspacePath = input.value; wizard.wsDirty = true; });

    const pickBtn = el("button", { type: "button", className: "btn btn-secondary btn-xs", text: "浏览文件夹…" });
    pickBtn.addEventListener("click", async () => {
      try {
        const res = await api().pickFolder(wizard.workspacePath || undefined);
        const picked = res && (res.path || res.selected_path || res.folder);
        if (picked) {
          wizard.workspacePath = picked;
          wizard.wsDirty = true;
          input.value = picked;
          setStatus("ob-ws-status", `已选择：${picked}`, false);
        }
      } catch (err) {
        setStatus("ob-ws-status", `无法打开选择器：${err.message}`, true);
      }
    });

    const applyBtn = el("button", { type: "button", className: "btn btn-primary btn-xs", text: "应用目录" });
    applyBtn.addEventListener("click", async () => {
      const clean = String(input.value || "").trim();
      if (!clean) return setStatus("ob-ws-status", "请先填写工作区目录路径。", true);
      try {
        const res = await api().setWorkspace(clean);
        wizard.workspacePath = (res && res.workspace_root) || clean;
        wizard.wsDirty = true;
        input.value = wizard.workspacePath;
        if (typeof UI.onWorkspaceChanged === "function") UI.onWorkspaceChanged(wizard.workspacePath);
        setStatus("ob-ws-status", `工作区已切换：${wizard.workspacePath}`, false);
      } catch (err) {
        setStatus("ob-ws-status", `切换失败：${err.message}`, true);
      }
    });

    return el("div", { className: "onboarding-pane" }, [
      el("h2", { className: "onboarding-section-title", text: "确认默认工作区目录" }),
      el("p", { className: "onboarding-desc", text: "Axon Soma 仅在你授权的工作区内读取文件、查看改动和运行命令。" }),
      input,
      el("div", { className: "onboarding-inline-actions" }, [pickBtn, applyBtn]),
      el("div", { id: "ob-ws-status", className: "onboarding-status is-hidden", role: "status" }),
    ]);
  }

  function renderLocalResults(container) {
    container.replaceChildren();
    if (!wizard.discovered.length) {
      container.appendChild(el("div", { className: "empty-hint", text: "未检测到运行中的本地服务，可扫描或填写下方云端密钥。" }));
      return;
    }
    for (const svc of wizard.discovered) {
      const firstModel = Array.isArray(svc.models) && svc.models.length ? svc.models[0] : "";
      const selected = wizard.selectedLocal && wizard.selectedLocal.provider_id === svc.provider_id;
      const card = el("button", { type: "button", className: `onboarding-option-card${selected ? " is-selected" : ""}` }, [
        el("span", { className: "onboarding-option-title", text: `${svc.label} (${svc.latency_ms} ms)` }),
        el("span", { className: "onboarding-option-desc mono", text: firstModel ? `${svc.endpoint_url} · ${firstModel}` : svc.endpoint_url }),
      ]);
      card.addEventListener("click", () => {
        wizard.selectedLocal = { provider_id: svc.provider_id, endpoint_url: svc.endpoint_url, api_format: svc.api_format || "openai_compat", default_model: firstModel || "local-model" };
        renderWizardBody();
      });
      container.appendChild(card);
    }
  }

  function renderModelStep() {
    const backendId = wizard.vaultStatus.backend || "unavailable";
    const backendLabel = BACKEND_LABELS[backendId] || backendId;
    const badgeClass = wizard.vaultStatus.supported ? "badge badge-emerald" : "badge badge-amber";
    const diagNode = wizard.vaultStatus.diagnostic
      ? el("div", { id: "ob-vault-diagnostic", className: "onboarding-status is-error", text: wizard.vaultStatus.diagnostic })
      : null;

    const localList = el("div", { id: "ob-local-list", className: "onboarding-local-list" });
    renderLocalResults(localList);

    const scanBtn = el("button", { type: "button", className: "btn btn-secondary btn-xs", text: "扫描本地模型" });
    scanBtn.addEventListener("click", async () => {
      scanBtn.disabled = true;
      setStatus("ob-model-status", "正在扫描本机 Ollama / LM Studio / 推理端口…", false);
      try {
        const res = await api().discoverLocalModels();
        wizard.discovered = Array.isArray(res && res.discovered) ? res.discovered : [];
        if (wizard.selectedLocal && !wizard.discovered.some((s) => s.provider_id === wizard.selectedLocal.provider_id)) {
          wizard.selectedLocal = null;
          keyInput.placeholder = "填入云端 API Key";
        }
        renderLocalResults(localList);
        setStatus("ob-model-status", `扫描完成：发现 ${wizard.discovered.length} 个本地服务。`, false);
      } catch (err) {
        setStatus("ob-model-status", `扫描失败：${err.message}`, true);
      } finally {
        scanBtn.disabled = false;
      }
    });

    const presetSelect = el("select", { id: "ob-preset-select", "aria-label": "云端服务商" });
    for (const key of PRESET_ORDER) {
      const cfg = presetOf(key);
      if (cfg) presetSelect.appendChild(el("option", { value: key, text: `${cfg.name} (${cfg.default_model})` }));
    }
    presetSelect.value = wizard.selectedPreset;
    presetSelect.addEventListener("change", () => {
      wizard.selectedPreset = presetSelect.value;
      wizard.selectedLocal = null;
      renderWizardBody();
    });

    const keyInput = el("input", {
      type: "text", id: "ob-api-key", className: "gw-secret-input is-secret-masked", value: wizard.apiKey,
      autocomplete: "off", spellcheck: "false", autocapitalize: "off",
      "data-lpignore": "true", "data-1p-ignore": "true", "data-bwignore": "true", "data-form-type": "other",
      placeholder: wizard.selectedLocal ? `已选中 ${wizard.selectedLocal.provider_id}，可留空` : "填入云端 API Key", "aria-label": "API Key",
    });
    keyInput.addEventListener("input", () => { wizard.apiKey = keyInput.value; });
    const canVault = Boolean(wizard.vaultStatus.supported);
    const saveVaultCheck = el("input", { type: "checkbox", id: "ob-save-vault", checked: canVault && (wizard.saveVault === null ? true : wizard.saveVault), disabled: !canVault });
    saveVaultCheck.addEventListener("change", () => { wizard.saveVault = saveVaultCheck.checked; });

    const applyBtn = el("button", { type: "button", className: "btn btn-primary btn-xs", text: "保存并启用模型" });
    applyBtn.addEventListener("click", async () => {
      const apiKey = keyInput.value.trim();
      const saveToVault = Boolean(saveVaultCheck.checked && wizard.vaultStatus.supported && apiKey);
      const preset = presetOf(wizard.selectedPreset);
      const isLocal = Boolean(wizard.selectedLocal && !apiKey);
      const payload = isLocal
        ? { ...wizard.selectedLocal, save_to_vault: false, use_vault: false }
        : preset && apiKey
          ? {
              provider_id: preset.provider_id, endpoint_url: preset.endpoint_url, default_model: preset.default_model,
              api_format: preset.api_format, api_key: apiKey, save_to_vault: saveToVault, use_vault: false, vault_key_id: preset.provider_id,
            }
          : null;
      if (!payload) return setStatus("ob-model-status", "请选择本地服务或填写云端 API Key。", true);
      applyBtn.disabled = true;
      keyInput.value = "";
      wizard.apiKey = "";
      try {
        const res = await api().activateDesktopGateway(payload);
        const storageMode = saveToVault ? "vault" : "memory";
        if (typeof UI.upsertProvider === "function") {
          const prov = UI.upsertProvider({
            name: (!isLocal && preset && preset.name) || payload.provider_id, provider_id: payload.provider_id,
            api_format: payload.api_format || "openai_compat", endpoint_url: payload.endpoint_url,
            default_model: payload.default_model, models: [payload.default_model], storage_mode: storageMode, api_key_env: "",
          }, apiKey || "");
          if (typeof UI.rememberLastActiveModel === "function") UI.rememberLastActiveModel(prov, payload.default_model);
        }
        if ((saveToVault || isLocal) && typeof UI.syncModelProfileToBackend === "function") {
          try {
            await UI.syncModelProfileToBackend(payload.provider_id, payload.default_model, {}, {
              provider_id: payload.provider_id, endpoint_url: payload.endpoint_url, default_model: payload.default_model,
              api_format: payload.api_format || "openai_compat", api_key_env: null,
            });
          } catch {}
        }
        if (res && Array.isArray(res.saved_providers)) wizard.vaultStatus.saved_providers = res.saved_providers;
        if (typeof UI.refreshVaultStatus === "function") await UI.refreshVaultStatus();
        if (typeof UI.refreshGatewayStatus === "function") await UI.refreshGatewayStatus();
        setStatus("ob-model-status", saveToVault ? "已启用模型并加密保存至凭据库。" : "已启用模型（内存有效）。", false);
      } catch (err) {
        setStatus("ob-model-status", `保存失败：${err.message}`, true);
      } finally {
        applyBtn.disabled = false;
      }
    });

    return el("div", { className: "onboarding-pane" }, [
      el("h2", { className: "onboarding-section-title", text: "连接本地或云端模型" }),
      el("div", { className: "onboarding-vault-row" }, [
        el("span", { className: "onboarding-vault-label", text: "系统凭据库：" }),
        el("span", { id: "ob-vault-backend-badge", className: badgeClass, "data-backend": backendId, text: `${backendId} (${backendLabel})` }),
      ]),
      diagNode,
      el("div", { className: "onboarding-inline-actions" }, [el("span", { className: "onboarding-subhead", text: "本地推理服务" }), scanBtn]),
      localList,
      el("div", { className: "onboarding-divider", text: "或填写云端 API Key" }),
      presetSelect,
      keyInput,
      el("label", { className: "checkbox-row", for: "ob-save-vault" }, [saveVaultCheck, el("span", { text: "加密保存到系统凭据库（不明文落盘）" })]),
      el("div", { className: "onboarding-inline-actions" }, [applyBtn]),
      el("div", { id: "ob-model-status", className: "onboarding-status is-hidden", role: "status" }),
    ]);
  }

  function renderPermissionStep() {
    const list = el("div", { className: "onboarding-perm-list", role: "radiogroup", "aria-label": "默认权限模式" });
    for (const opt of PERM_OPTIONS) {
      const selected = wizard.selectedPerm === opt.id;
      const card = el("button", { type: "button", role: "radio", "aria-checked": selected ? "true" : "false", className: `onboarding-option-card${selected ? " is-selected" : ""}`, "data-perm-mode": opt.id }, [el("span", { className: "onboarding-option-title", text: opt.title }), el("span", { className: "onboarding-option-desc", text: opt.desc })]);
      card.addEventListener("click", () => { wizard.selectedPerm = opt.id; renderWizardBody(); });
      list.appendChild(card);
    }
    return el("div", { className: "onboarding-pane" }, [
      el("h2", { className: "onboarding-section-title", text: "选择默认权限模式" }),
      el("p", { className: "onboarding-desc", text: "后续随时可以在输入框下方或按 Shift+Tab 切换。" }),
      list,
    ]);
  }

  function renderWizardBody() {
    if (!dialogEl) return;
    const body = dialogEl.querySelector(".onboarding-body");
    const foot = dialogEl.querySelector(".onboarding-footer");
    if (!body || !foot) return;

    const stepNode = wizard.step === 1 ? renderWorkspaceStep() : wizard.step === 2 ? renderModelStep() : renderPermissionStep();
    body.replaceChildren(buildStepIndicator(), stepNode);

    const skipBtn = el("button", { type: "button", className: "btn btn-ghost btn-xs", text: "跳过引导" });
    skipBtn.addEventListener("click", () => { persistDismissed(); dialogEl.close(); });
    const right = el("div", { className: "onboarding-nav-right" });
    if (wizard.step > 1) {
      const backBtn = el("button", { type: "button", className: "btn btn-secondary btn-xs", text: "上一步" });
      backBtn.addEventListener("click", () => { wizard.step -= 1; renderWizardBody(); });
      right.appendChild(backBtn);
    }
    if (wizard.step < 3) {
      const nextBtn = el("button", { type: "button", className: "btn btn-primary btn-xs", text: "下一步" });
      nextBtn.addEventListener("click", () => { wizard.step += 1; renderWizardBody(); });
      right.appendChild(nextBtn);
    } else {
      const finishBtn = el("button", { type: "button", id: "btn-ob-finish", className: "btn btn-primary btn-xs", text: "完成并开始使用", disabled: finishing });
      finishBtn.addEventListener("click", async () => {
        if (finishing) return;
        finishing = true;
        finishBtn.disabled = true;
        try {
          if (typeof UI.switchPermissionModeRemote === "function") {
            await UI.switchPermissionModeRemote(wizard.selectedPerm);
          } else if (UI.state && UI.state.activeSessionId && typeof api().setPermissionMode === "function") {
            await api().setPermissionMode(UI.state.activeSessionId, wizard.selectedPerm);
          }
          persistDismissed();
          dialogEl.close();
          toast("已完成初始化配置。");
        } catch (err) {
          toast(`应用权限模式失败：${err.message}`, true);
        } finally {
          finishing = false;
          if (finishBtn.isConnected) finishBtn.disabled = false;
        }
      });
      right.appendChild(finishBtn);
    }
    foot.replaceChildren(skipBtn, right);
  }

  function ensureDialog() {
    if (dialogEl) return dialogEl;
    const closeBtn = el("button", { type: "button", className: "icon-btn", "aria-label": "关闭", title: "关闭", text: "×" });
    closeBtn.addEventListener("click", () => { persistDismissed(); dialogEl.close(); });
    dialogEl = el("dialog", { id: "onboarding-dialog", className: "soma-dialog onboarding-dialog", "aria-labelledby": "onboarding-title" }, [
      el("div", { className: "dialog-header" }, [el("h1", { id: "onboarding-title", text: "首次配置向导" }), closeBtn]),
      el("div", { className: "dialog-body onboarding-body" }),
      el("div", { className: "onboarding-footer" }),
    ]);
    dialogEl.setAttribute("closedby", "any");
    dialogEl.addEventListener("cancel", persistDismissed);
    dialogEl.addEventListener("close", persistDismissed);
    document.body.appendChild(dialogEl);
    return dialogEl;
  }

  async function openOnboardingWizard() {
    const dlg = ensureDialog();
    const seq = ++initSeq;
    wizard.step = 1;
    wizard.wsDirty = false;
    wizard.workspacePath = (UI.state && UI.state.workspaceRoot) || "";
    renderWizardBody();
    if (!dlg.open) dlg.showModal();
    try {
      const tools = await api().getTools();
      if (seq === initSeq && tools && tools.workspace_root && !wizard.wsDirty) wizard.workspacePath = tools.workspace_root;
    } catch {}
    try {
      const status = await api().getVaultStatus();
      if (seq === initSeq && status) {
        wizard.vaultStatus = {
          supported: Boolean(status.supported),
          backend: status.backend || "unavailable",
          diagnostic: status.diagnostic || null,
          saved_providers: Array.isArray(status.saved_providers) ? status.saved_providers : [],
        };
      }
    } catch {}
    if (seq === initSeq && dlg.open && !(wizard.step === 1 && wizard.wsDirty) && !(wizard.step === 2 && document.activeElement && document.activeElement.id === "ob-api-key")) {
      renderWizardBody();
    }
  }

  function initOnboarding() {
    const btn = document.getElementById("btn-open-onboarding");
    if (btn && btn.dataset.onboardingBound !== "1") {
      btn.dataset.onboardingBound = "1";
      btn.addEventListener("click", () => {
        if (typeof UI.closeSettingsPopover === "function") UI.closeSettingsPopover();
        openOnboardingWizard();
      });
    }
  }

  Object.assign(UI, { initOnboarding, openOnboardingWizard });
})();
