(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const {
    API,
    state,
    el,
    $,
    showToast,
    copyTextWithFallback,
    setupDialogLightDismiss,
    GATEWAY_PRESETS,
    ensureVaultState,
    makeProfileId,
    makeProviderKey,
    normalizeModelList,
    rememberLastActiveModel,
    isLocalNoAuthEndpoint,
    gatewayNeedsAuth,
    normalizeVaultKeyId,
    hasVaultKeyForProvider,
    lookupRamKey,
    syncTierRoutingDatalist,
    loadTierRoutingInputs,
    saveTierRoutingConfig,
    scanLocalModelsIntoBar,
    runGatewayProbe,
    loadModelProfilesMap,
    saveModelProfileLocal,
    lookupProbedContextWindow,
    syncModelProfileToBackend,
    syncLocalProfilesToBackendOnStartup,
    parseExtraHeadersText,
  } = UI;

  const PROFILES_STORAGE_KEY = "soma.gatewayProfiles.v1";
  const PROVIDERS_STORAGE_KEY = "soma.gatewayProviders.v1";
  const MAX_PROFILES = 40;
  const MAX_PROVIDERS = 24;

  let editingProviderId = null;
  let candidateFetchedModels = [];
  let enabledDraftModels = new Set();
  let suggestedEndpointUrl = "";
  let lastProvidersSaveOk = true;
  let lastProviderSidebarSig = null;

  function loadLegacyProfiles() {
    try {
      const raw = localStorage.getItem(PROFILES_STORAGE_KEY);
      if (!raw) return [];
      const parsed = JSON.parse(raw);
      if (!Array.isArray(parsed)) return [];
      return parsed
        .filter((p) => p && typeof p.endpoint_url === "string" && typeof p.default_model === "string")
        .map((p) => ({
          id: String(p.id || makeProfileId(p.provider_id, p.endpoint_url, p.default_model)),
          name: String(p.name || p.default_model || p.provider_id || "未命名配置"),
          provider_id: String(p.provider_id || "custom"),
          api_format: String(p.api_format || "openai_compat"),
          endpoint_url: String(p.endpoint_url),
          default_model: String(p.default_model),
          api_key_env: p.api_key_env ? String(p.api_key_env) : "",
          storage_mode: p.storage_mode ? String(p.storage_mode) : "",
          updated_at: Number(p.updated_at || 0),
        }))
        .slice(0, MAX_PROFILES);
    } catch {
      return [];
    }
  }

  function loadProviders() {
    try {
      const raw = localStorage.getItem(PROVIDERS_STORAGE_KEY);
      if (raw) {
        const parsed = JSON.parse(raw);
        if (Array.isArray(parsed)) {
          return parsed
            .filter((p) => p && typeof p.endpoint_url === "string" && p.provider_id)
            .map((p) => {
              const defaultModel = String(p.default_model || "").trim();
              const models = normalizeModelList(p.models, defaultModel);
              const mode =
                p.storage_mode === "vault" || p.storage_mode === "local_safe" || p.storage_mode === "memory"
                  ? p.storage_mode
                  : p.api_key_env
                    ? "local_safe"
                    : "memory";
              return {
                id: String(p.id || makeProviderKey(p.provider_id, p.endpoint_url)),
                name: String(p.name || p.provider_id),
                provider_id: String(p.provider_id).trim(),
                api_format: String(p.api_format || "openai_compat"),
                endpoint_url: String(p.endpoint_url).trim(),
                default_model: defaultModel || models[0] || "",
                models,
                storage_mode: mode,
                api_key_env: p.api_key_env ? String(p.api_key_env).trim() : "",
                updated_at: Number(p.updated_at || 0),
              };
            })
            .slice(0, MAX_PROVIDERS);
        }
      }
    } catch {
      // Fall back to migrating legacy flat profiles.
    }

    // One-time seamless migration from legacy soma.gatewayProfiles.v1.
    const legacy = loadLegacyProfiles();
    if (!legacy.length) return [];
    const byKey = new Map();
    for (const lp of legacy) {
      const key = makeProviderKey(lp.provider_id, lp.endpoint_url);
      const existing = byKey.get(key);
      if (existing) {
        existing.models = normalizeModelList(
          existing.models.concat([lp.default_model]),
          existing.default_model
        );
        if (lp.updated_at > existing.updated_at) {
          existing.updated_at = lp.updated_at;
        }
      } else {
        byKey.set(key, {
          id: key,
          name: lp.provider_id,
          provider_id: lp.provider_id,
          api_format: lp.api_format,
          endpoint_url: lp.endpoint_url,
          default_model: lp.default_model,
          models: normalizeModelList([lp.default_model], lp.default_model),
          storage_mode: lp.api_key_env ? "local_safe" : "memory",
          api_key_env: lp.api_key_env || "",
          updated_at: lp.updated_at || Date.now(),
        });
      }
    }
    const migrated = Array.from(byKey.values()).slice(0, MAX_PROVIDERS);
    saveProviders(migrated);
    return migrated;
  }

  function saveProviders(providers) {
    try {
      const sanitized = providers.slice(0, MAX_PROVIDERS).map((p) => {
        const defaultModel = String(p.default_model || "").trim();
        const models = normalizeModelList(p.models, defaultModel);
        return {
          id: String(p.id || makeProviderKey(p.provider_id, p.endpoint_url)),
          name: String(p.name || p.provider_id || "未命名服务商"),
          provider_id: String(p.provider_id || "custom").trim(),
          api_format: String(p.api_format || "openai_compat"),
          endpoint_url: String(p.endpoint_url || "").trim(),
          default_model: defaultModel || models[0] || "",
          models,
          storage_mode:
            p.storage_mode === "vault" || p.storage_mode === "local_safe" || p.storage_mode === "memory"
              ? p.storage_mode
              : "memory",
          api_key_env: p.api_key_env ? String(p.api_key_env).trim() : "",
          updated_at: Number(p.updated_at || Date.now()),
        };
      });
      localStorage.setItem(PROVIDERS_STORAGE_KEY, JSON.stringify(sanitized));

      // Mirror non-secret flat profile metadata into soma.gatewayProfiles.v1 for compatibility.
      const flat = [];
      for (const prov of sanitized) {
        for (const model of prov.models) {
          flat.push({
            id: makeProfileId(prov.provider_id, prov.endpoint_url, model),
            name: `${prov.name} · ${model}`,
            provider_id: prov.provider_id,
            api_format: prov.api_format,
            endpoint_url: prov.endpoint_url,
            default_model: model,
            api_key_env: prov.storage_mode === "local_safe" ? prov.api_key_env : "",
            storage_mode: prov.storage_mode,
            updated_at: prov.updated_at,
          });
          if (flat.length >= MAX_PROFILES) break;
        }
        if (flat.length >= MAX_PROFILES) break;
      }
      localStorage.setItem(PROFILES_STORAGE_KEY, JSON.stringify(flat));
      lastProvidersSaveOk = true;
      return true;
    } catch {
      lastProvidersSaveOk = false;
      return false;
    }
  }

  function loadSavedProfiles() {
    const providers = loadProviders();
    const flat = [];
    for (const prov of providers) {
      for (const model of prov.models) {
        flat.push({
          id: makeProfileId(prov.provider_id, prov.endpoint_url, model),
          providerKey: prov.id,
          providerName: prov.name,
          name: `${prov.name} · ${model}`,
          provider_id: prov.provider_id,
          api_format: prov.api_format,
          endpoint_url: prov.endpoint_url,
          default_model: model,
          api_key_env: prov.storage_mode === "local_safe" ? prov.api_key_env : "",
          storage_mode: prov.storage_mode,
          updated_at: prov.updated_at,
        });
      }
    }
    return flat;
  }

  function upsertProvider(entry, rawApiKey) {
    const key = entry.id || makeProviderKey(entry.provider_id, entry.endpoint_url);
    const providers = loadProviders().filter((p) => p.id !== key);
    const defaultModel = String(entry.default_model || "").trim();
    const models = normalizeModelList(entry.models, defaultModel);
    const next = {
      id: key,
      name: String(entry.name || "").trim() || String(entry.provider_id || "custom").trim(),
      provider_id: String(entry.provider_id || "custom").trim(),
      api_format: String(entry.api_format || "openai_compat"),
      endpoint_url: String(entry.endpoint_url || "").trim(),
      default_model: defaultModel || models[0] || "",
      models,
      storage_mode:
        entry.storage_mode === "vault" || entry.storage_mode === "local_safe" || entry.storage_mode === "memory"
          ? entry.storage_mode
          : "memory",
      api_key_env: String(entry.api_key_env || "").trim(),
      updated_at: Date.now(),
    };
    providers.unshift(next);
    saveProviders(providers);
    if (rawApiKey && state.inMemoryProfileKeys instanceof Map) {
      state.inMemoryProfileKeys.set(key, String(rawApiKey));
      for (const m of next.models) {
        state.inMemoryProfileKeys.set(
          makeProfileId(next.provider_id, next.endpoint_url, m),
          String(rawApiKey)
        );
      }
    }
    return next;
  }

  function removeProviderRamKeys(providerKey, providerObj) {
    const ramMap = state.inMemoryProfileKeys;
    if (!(ramMap instanceof Map)) return;
    const keysToDelete = new Set();
    if (providerKey) keysToDelete.add(providerKey);
    const prefixes = [];
    if (providerKey) prefixes.push(`${providerKey}|`);
    if (providerObj) {
      const normKey = makeProviderKey(providerObj.provider_id, providerObj.endpoint_url);
      if (normKey) {
        keysToDelete.add(normKey);
        prefixes.push(`${normKey}|`);
      }
      for (const m of providerObj.models || []) {
        keysToDelete.add(makeProfileId(providerObj.provider_id, providerObj.endpoint_url, m));
      }
    }
    for (const k of keysToDelete) {
      ramMap.delete(k);
    }
    for (const k of Array.from(ramMap.keys())) {
      if (typeof k === "string" && prefixes.some((pref) => k.startsWith(pref))) {
        ramMap.delete(k);
      }
    }
  }

  function deleteProvider(providerKey) {
    const providers = loadProviders();
    const target = providers.find((p) => p.id === providerKey);
    const next = providers.filter((p) => p.id !== providerKey);
    const saved = saveProviders(next);
    removeProviderRamKeys(providerKey, target);
    if (editingProviderId === providerKey) {
      editingProviderId = null;
      syncGatewayModeHeader("add");
    }
    if (!saved) {
      showToast("本地存储写入失败，服务商移除可能未持久化", true);
    }
    renderProviderSidebar();
    renderModelProfilesList();
    syncTierRoutingDatalist();
  }

  async function refreshVaultStatus() {
    ensureVaultState();
    try {
      const status = await API.getVaultStatus();
      state.vaultSupported = Boolean(status && status.supported);
      state.vaultProviders = new Set(
        Array.isArray(status && status.saved_providers) ? status.saved_providers : []
      );
    } catch {
      // Keep previous vault status on transient error.
    }
    syncVaultKeyHint();
    renderProviderSidebar();
    renderModelProfilesList();
  }

  function syncVaultKeyHint() {
    const hint = $("gw-vault-key-hint");
    const vaultRadio = $("gw-storage-vault");
    if (vaultRadio) {
      vaultRadio.disabled = !state.vaultSupported;
      if (!state.vaultSupported && vaultRadio.checked && $("gw-storage-memory")) {
        $("gw-storage-memory").checked = true;
        if (typeof syncGatewayStorageUi === "function") syncGatewayStorageUi();
      }
      const optLabel = vaultRadio.closest("label");
      if (optLabel) {
        optLabel.title = state.vaultSupported
          ? "使用 Windows DPAPI 对当前用户加密保存"
          : "当前操作系统不支持 DPAPI，请使用环境变量模式";
      }
    }
    if (!hint) return;
    const pid = $("gw-provider-id") ? $("gw-provider-id").value.trim() : "";
    const show = Boolean(pid && hasVaultKeyForProvider(pid));
    hint.classList.toggle("is-hidden", !show);
  }

  function setEndpointFixSuggestion(url) {
    suggestedEndpointUrl = String(url || "").trim();
    const bar = $("gw-endpoint-fix-bar");
    const text = $("gw-endpoint-fix-text");
    if (!bar || !text) return;
    if (!suggestedEndpointUrl) {
      bar.classList.add("is-hidden");
      text.textContent = "";
      return;
    }
    text.textContent = `检测到可能需要补全 /v1：${suggestedEndpointUrl}`;
    bar.classList.remove("is-hidden");
  }

  function renderFetchedModelsBox() {
    const box = $("gw-fetched-models-box");
    const list = $("gw-fetched-models-list");
    const title = $("gw-fetched-models-title");
    const filterInput = $("gw-model-filter");
    if (!box || !list) return;

    const merged = normalizeModelList(
      candidateFetchedModels.concat(Array.from(enabledDraftModels)),
      $("gw-model") ? $("gw-model").value.trim() : ""
    );
    if (!merged.length) {
      box.classList.add("is-hidden");
      list.replaceChildren();
      return;
    }
    box.classList.remove("is-hidden");
    const query = filterInput ? filterInput.value.trim().toLowerCase() : "";
    const filtered = query
      ? merged.filter((m) => m.toLowerCase().includes(query))
      : merged;
    const currentDefault = $("gw-model") ? $("gw-model").value.trim() : "";

    if (title) {
      title.textContent = `可用模型（已选 ${enabledDraftModels.size} / 共 ${merged.length}）`;
    }

    list.replaceChildren();
    if (!filtered.length) {
      list.appendChild(el("div", { className: "empty-hint", text: "没有匹配的模型" }));
      return;
    }

    for (const modelId of filtered) {
      const checked = enabledDraftModels.has(modelId) || modelId === currentDefault;
      const isDefault = modelId === currentDefault;
      const cb = el("input", { type: "checkbox" });
      cb.checked = checked;
      cb.addEventListener("change", () => {
        if (cb.checked) {
          enabledDraftModels.add(modelId);
        } else {
          enabledDraftModels.delete(modelId);
        }
        renderFetchedModelsBox();
      });

      const nameBtn = el("button", {
        type: "button",
        className: `gw-model-pick-btn mono truncate${isDefault ? " is-default" : ""}`,
        text: modelId,
        title: `设为默认模型：${modelId}`,
      });
      nameBtn.addEventListener("click", () => {
        if ($("gw-model")) $("gw-model").value = modelId;
        enabledDraftModels.add(modelId);
        renderFetchedModelsBox();
        syncAdvancedProfileInputsForCurrentModel();
      });

      const row = el("div", { className: `gw-model-chip-row${checked ? " is-checked" : ""}` }, [
        cb,
        nameBtn,
        isDefault
          ? el("span", { className: "badge badge-emerald", text: "默认" })
          : el("span", { className: "gw-model-set-hint", text: "设为默认" }),
      ]);
      list.appendChild(row);
    }
  }

  function updateContextWindowPlaceholder(
    providerIdOverride,
    modelIdOverride,
    endpointOverride
  ) {
    const input = $("gw-context-window");
    if (!input) return;
    const pid =
      providerIdOverride !== undefined
        ? String(providerIdOverride || "").trim()
        : $("gw-provider-id")
          ? $("gw-provider-id").value.trim()
          : "";
    const mid =
      modelIdOverride !== undefined
        ? String(modelIdOverride || "").trim()
        : $("gw-model")
          ? $("gw-model").value.trim()
          : "";
    const endpoint =
      endpointOverride !== undefined
        ? String(endpointOverride || "").trim()
        : $("gw-endpoint-url")
          ? $("gw-endpoint-url").value.trim()
          : "";
    const probed =
      typeof lookupProbedContextWindow === "function"
        ? lookupProbedContextWindow(pid, mid, endpoint)
        : null;
    input.placeholder = probed
      ? `留空自动识别（已探测：${probed}）`
      : "留空自动识别（按模型自动匹配，未知默认 128000）";
  }

  function syncAdvancedProfileInputsForCurrentModel(
    providerIdOverride,
    modelIdOverride,
    endpointOverride
  ) {
    ensureAdvancedModelProfileFields();
    const pid =
      providerIdOverride !== undefined
        ? String(providerIdOverride || "").trim()
        : $("gw-provider-id")
          ? $("gw-provider-id").value.trim()
          : "";
    const mid =
      modelIdOverride !== undefined
        ? String(modelIdOverride || "").trim()
        : $("gw-model")
          ? $("gw-model").value.trim()
          : "";
    const profKey = `${pid}|${mid}`.toLowerCase();
    const prof = loadModelProfilesMap()[profKey] || {};
    if ($("gw-reasoning-effort")) $("gw-reasoning-effort").value = prof.reasoning_effort || "";
    if ($("gw-context-window")) {
      $("gw-context-window").value = prof.context_window_tokens
        ? String(prof.context_window_tokens)
        : "";
    }
    if ($("gw-extra-headers")) {
      const hdrs = prof.extra_headers && typeof prof.extra_headers === "object" ? prof.extra_headers : {};
      $("gw-extra-headers").value = Object.entries(hdrs)
        .map(([k, v]) => `${k}: ${v}`)
        .join("\n");
    }
    updateContextWindowPlaceholder(pid, mid, endpointOverride);
  }

  function syncGatewayModeHeader(mode, prov) {
    const badge = $("gw-mode-badge");
    const subtitle = $("gw-mode-subtitle");
    const presets = $("gw-presets-section");
    const isEdit = mode === "edit" && Boolean(prov);
    if (badge) {
      badge.textContent = isEdit ? "编辑连接" : "新增连接";
      badge.className = isEdit ? "badge badge-cyan" : "badge badge-subtle";
    }
    if (subtitle) {
      if (isEdit) {
        const pid = String(prov.provider_id || prov.name || "custom").trim();
        const ep = String(prov.endpoint_url || "").trim();
        subtitle.textContent = ep ? `${pid} · ${ep}` : pid;
        subtitle.title = ep || pid;
      } else {
        subtitle.textContent = "选择服务商预设或填写兼容端点与密钥。";
        subtitle.title = "";
      }
    }
    if (presets) {
      presets.open = !isEdit;
    }
  }

  function fillGatewayFormFromProvider(prov, opts) {
    if (!prov) return;
    ensureVaultState();
    editingProviderId = prov.id;
    syncGatewayModeHeader("edit", prov);
    if ($("gw-profile-name")) $("gw-profile-name").value = prov.name || "";
    if ($("gw-api-format")) $("gw-api-format").value = prov.api_format || "openai_compat";
    if ($("gw-provider-id")) $("gw-provider-id").value = prov.provider_id || "";
    if ($("gw-endpoint-url")) $("gw-endpoint-url").value = prov.endpoint_url || "";
    if ($("gw-model")) $("gw-model").value = prov.default_model || "";
    if ($("gw-api-key-env")) $("gw-api-key-env").value = prov.api_key_env || "";
    resetApiKeyField();

    const vaultAvailable = state.vaultSupported !== false;
    const hasVault = hasVaultKeyForProvider(prov.provider_id);
    const preferVault = Boolean(opts && opts.preferVault);
    const brokenLocalSafe =
      prov.storage_mode === "local_safe" &&
      !hasVault &&
      (!prov.api_key_env || (state.gateway && !state.gateway.has_auth));
    const effectiveMode =
      prov.storage_mode === "vault" ||
      hasVault ||
      ((preferVault || brokenLocalSafe) && vaultAvailable)
        ? "vault"
        : prov.storage_mode === "local_safe"
          ? "local_safe"
          : "memory";
    if ($("gw-storage-vault") && effectiveMode === "vault" && vaultAvailable) {
      $("gw-storage-vault").checked = true;
    } else if ($("gw-storage-local") && effectiveMode === "local_safe") {
      $("gw-storage-local").checked = true;
    } else if ($("gw-storage-memory")) {
      $("gw-storage-memory").checked = true;
    }

    candidateFetchedModels = normalizeModelList(prov.models, prov.default_model);
    enabledDraftModels = new Set(candidateFetchedModels);
    syncAdvancedProfileInputsForCurrentModel(prov.provider_id, prov.default_model);
    setEndpointFixSuggestion("");
    syncGatewayStorageUi();
    syncVaultKeyHint();
    renderFetchedModelsBox();
    renderProviderSidebar();
  }

  function resetGatewayFormForNewProvider() {
    ensureVaultState();
    editingProviderId = null;
    syncGatewayModeHeader("add");
    if ($("gw-profile-name")) $("gw-profile-name").value = "";
    if ($("gw-provider-id")) $("gw-provider-id").value = "";
    if ($("gw-endpoint-url")) $("gw-endpoint-url").value = "";
    if ($("gw-model")) $("gw-model").value = "";
    resetApiKeyField();
    if ($("gw-api-key-env")) $("gw-api-key-env").value = "";
    ensureAdvancedModelProfileFields();
    if ($("gw-reasoning-effort")) $("gw-reasoning-effort").value = "";
    if ($("gw-context-window")) $("gw-context-window").value = "";
    if ($("gw-extra-headers")) $("gw-extra-headers").value = "";
    updateContextWindowPlaceholder("", "");
    candidateFetchedModels = [];
    enabledDraftModels = new Set();
    if ($("gw-storage-vault") && state.vaultSupported !== false) {
      $("gw-storage-vault").checked = true;
    } else if ($("gw-storage-memory")) {
      $("gw-storage-memory").checked = true;
    }
    syncGatewayStorageUi();
    setEndpointFixSuggestion("");
    setGatewayTestStatus("", "");
    syncVaultKeyHint();
    renderFetchedModelsBox();
    renderProviderSidebar();
    if ($("gw-endpoint-url")) $("gw-endpoint-url").focus();
  }

  function computeProviderRowInfo(prov, activeKey) {
    const isSelected = editingProviderId === prov.id;
    const isActive = Boolean(activeKey && activeKey === prov.id);
    const hasVault = hasVaultKeyForProvider(prov.provider_id);
    const hasRam = Boolean(lookupRamKey(prov.provider_id, prov.endpoint_url, prov.default_model));
    const keyBadge = hasVault
      ? "DPAPI"
      : prov.storage_mode === "local_safe" && prov.api_key_env
        ? "ENV"
        : hasRam
          ? "内存"
          : isLocalNoAuthEndpoint(prov.endpoint_url, prov.provider_id)
            ? "本地"
            : "需密钥";
    return {
      btnClass: `gw-provider-item${isSelected ? " is-selected" : ""}${isActive ? " is-active" : ""}`,
      dotClass: `gw-provider-dot${isActive ? " is-ok" : ""}`,
      subText: `${prov.models.length || 1} 模型 · ${keyBadge}`,
      delTitle: `移除服务商 ${prov.name}`,
    };
  }

  function renderProviderSidebar() {
    const list = $("gw-provider-list");
    if (!list) return;
    const providers = loadProviders();
    const activeGw = state.gateway;
    const activeKey =
      activeGw && activeGw.configured
        ? makeProviderKey(activeGw.provider_id, activeGw.endpoint_url)
        : "";
    const vaultKey =
      state.vaultProviders instanceof Set
        ? Array.from(state.vaultProviders).sort().join(",")
        : "";
    const ramKey =
      state.inMemoryProfileKeys instanceof Map
        ? Array.from(state.inMemoryProfileKeys.keys()).sort().join(",")
        : "";
    const sig = JSON.stringify({
      editingProviderId,
      activeKey,
      vaultKey,
      ramKey,
      providers: providers.map((p) => [
        p.id,
        p.name,
        p.provider_id,
        p.endpoint_url,
        p.storage_mode,
        p.api_key_env,
        Array.isArray(p.models) ? p.models.length : 0,
      ]),
    });
    const existingRows = Array.from(list.children || []);
    if (sig === lastProviderSidebarSig && existingRows.length > 0) {
      return;
    }
    lastProviderSidebarSig = sig;
    if (!providers.length) {
      list.replaceChildren(
        el("div", { className: "empty-hint", text: "暂无服务商，点击右侧预设快速添加。" })
      );
      return;
    }

    const canReuseInPlace =
      existingRows.length === providers.length &&
      providers.every(
        (p, idx) =>
          existingRows[idx] &&
          typeof existingRows[idx].getAttribute === "function" &&
          existingRows[idx].getAttribute("data-provider-id") === p.id
      );

    if (canReuseInPlace) {
      for (let i = 0; i < providers.length; i += 1) {
        const prov = providers[i];
        const row = existingRows[i];
        const info = computeProviderRowInfo(prov, activeKey);
        const pickBtn = row.querySelector(".gw-provider-item");
        const dot = row.querySelector(".gw-provider-dot");
        const nameEl = row.querySelector(".gw-provider-name");
        const subEl = row.querySelector(".gw-provider-sub");
        const delBtn = row.querySelector(".gw-provider-del");
        if (pickBtn && pickBtn.className !== info.btnClass) pickBtn.className = info.btnClass;
        if (dot && dot.className !== info.dotClass) dot.className = info.dotClass;
        if (nameEl && nameEl.textContent !== prov.name) nameEl.textContent = prov.name;
        if (subEl && subEl.textContent !== info.subText) subEl.textContent = info.subText;
        if (delBtn) {
          if (delBtn.title !== info.delTitle) delBtn.title = info.delTitle;
          delBtn.setAttribute("aria-label", info.delTitle);
        }
      }
      return;
    }

    list.replaceChildren();
    for (const prov of providers) {
      const provId = prov.id;
      const info = computeProviderRowInfo(prov, activeKey);

      const pickBtn = el(
        "button",
        {
          type: "button",
          className: info.btnClass,
        },
        [
          el("span", { className: info.dotClass }),
          el("div", { className: "gw-provider-meta" }, [
            el("span", { className: "gw-provider-name truncate", text: prov.name }),
            el("span", {
              className: "gw-provider-sub truncate",
              text: info.subText,
            }),
          ]),
        ]
      );
      pickBtn.addEventListener("click", () => {
        const latest = loadProviders().find((p) => p.id === provId);
        if (!latest) return;
        setGatewayTestStatus("", "");
        fillGatewayFormFromProvider(latest);
      });

      const delBtn = el("button", {
        type: "button",
        className: "icon-btn icon-btn-xs gw-provider-del",
        text: "×",
        title: info.delTitle,
        "aria-label": info.delTitle,
      });
      delBtn.addEventListener("click", (e) => {
        e.stopPropagation();
        deleteProvider(provId);
      });

      list.appendChild(
        el("div", { className: "gw-provider-row", "data-provider-id": provId }, [pickBtn, delBtn])
      );
    }
  }

  function hideModelQuickPopover() {
    const pop = $("model-quick-popover");
    if (pop && typeof pop.hidePopover === "function" && pop.matches(":popover-open")) {
      pop.hidePopover();
    }
  }

  async function switchToSavedProfile(profile) {
    if (!profile) return;
    hideModelQuickPopover();
    const cachedKey = lookupRamKey(
      profile.provider_id,
      profile.endpoint_url,
      profile.default_model
    );
    const hasVault = hasVaultKeyForProvider(profile.provider_id);
    const noAuthNeeded = isLocalNoAuthEndpoint(profile.endpoint_url, profile.provider_id);

    if (!cachedKey && !hasVault && !profile.api_key_env && !noAuthNeeded) {
      const prov = loadProviders().find(
        (p) => p.id === makeProviderKey(profile.provider_id, profile.endpoint_url)
      );
      if (prov) fillGatewayFormFromProvider(prov);
      if ($("gw-model")) $("gw-model").value = profile.default_model || "";
      syncAdvancedProfileInputsForCurrentModel();
      openGatewayDialog();
      setGatewayTestStatus(
        "warn",
        "已载入配置。请选择「系统加密保存 (DPAPI)」填入密钥，或绑定环境变量名后启用。"
      );
      if ($("gw-api-key")) $("gw-api-key").focus();
      return;
    }

    try {
      const res = await API.activateDesktopGateway({
        api_format: profile.api_format,
        provider_id: profile.provider_id,
        endpoint_url: profile.endpoint_url,
        default_model: profile.default_model,
        api_key: cachedKey || null,
        api_key_env: profile.api_key_env || null,
        save_to_vault: false,
        use_vault: hasVault && !cachedKey,
        vault_key_id: normalizeVaultKeyId(profile.provider_id),
      });
      if (res && Array.isArray(res.saved_providers)) {
        ensureVaultState();
        state.vaultProviders = new Set(res.saved_providers);
      }
      const prov = loadProviders().find(
        (p) => p.id === makeProviderKey(profile.provider_id, profile.endpoint_url)
      );
      if (prov) rememberLastActiveModel(prov, profile.default_model);
      if (prov && (prov.storage_mode === "vault" || prov.storage_mode === "local_safe")) {
        try {
          const profKey = `${profile.provider_id}|${profile.default_model}`.toLowerCase();
          const prof = loadModelProfilesMap()[profKey] || {};
          await syncModelProfileToBackend(
            profile.provider_id,
            profile.default_model,
            prof,
            {
              provider_id: profile.provider_id,
              endpoint_url: profile.endpoint_url,
              default_model: profile.default_model,
              api_format: profile.api_format || "openai_compat",
              api_key_env: prov.storage_mode === "local_safe" ? (profile.api_key_env || null) : null,
            }
          );
        } catch {
          // Non-fatal: activation already succeeded.
        }
      }
      state.gatewayReachable = true;
      state.gatewayAuthError = false;
      state.allowUnauthenticatedGateway = false;
      state.gatewayBannerDismissed = false;
      await refreshGatewayStatus();
      if (typeof UI.refreshContextMeter === "function" && state.activeSessionId) {
        try {
          await UI.refreshContextMeter(state.activeSessionId);
        } catch {
          // Non-fatal: context meter refresh must not surface as an auth/switch error.
        }
      }
      showToast(`已切换模型：${profile.provider_id} · ${profile.default_model}`);
    } catch (err) {
      const prov = loadProviders().find(
        (p) => p.id === makeProviderKey(profile.provider_id, profile.endpoint_url)
      );
      if (prov) fillGatewayFormFromProvider(prov);
      if ($("gw-model")) $("gw-model").value = profile.default_model || "";
      syncAdvancedProfileInputsForCurrentModel();
      openGatewayDialog();
      setGatewayTestStatus("warn", `快捷切换需要重新验证密钥：${err.message}`);
      if ($("gw-api-key")) $("gw-api-key").focus();
    }
  }

  function renderModelProfilesList() {
    const list = $("model-profiles-list");
    const searchInput = $("model-popover-search");
    if (!list) return;
    const providers = loadProviders();
    const totalModels = providers.reduce((acc, p) => acc + Math.max(1, p.models.length), 0);

    if (searchInput) {
      searchInput.classList.toggle("is-hidden", totalModels <= 6);
    }
    const query = searchInput ? searchInput.value.trim().toLowerCase() : "";

    list.replaceChildren();
    if (!providers.length) {
      list.appendChild(el("div", { className: "empty-hint", text: "暂无已保存配置，点击下方按钮新增。" }));
      return;
    }

    const activeGw = state.gateway;
    const activeProviderKey =
      activeGw && activeGw.configured
        ? makeProviderKey(activeGw.provider_id, activeGw.endpoint_url)
        : "";
    const activeModelId = activeGw && activeGw.configured ? String(activeGw.default_model || "") : "";

    let renderedCount = 0;
    for (const prov of providers) {
      const modelIds = prov.models.length ? prov.models : [prov.default_model].filter(Boolean);
      const filteredModels = query
        ? modelIds.filter(
            (m) =>
              m.toLowerCase().includes(query) ||
              prov.name.toLowerCase().includes(query) ||
              prov.provider_id.toLowerCase().includes(query)
          )
        : modelIds;
      if (!filteredModels.length) continue;

      const hasVault = hasVaultKeyForProvider(prov.provider_id);
      const hasRam = Boolean(lookupRamKey(prov.provider_id, prov.endpoint_url, prov.default_model));
      const storageBadge = hasVault
        ? "DPAPI"
        : prov.storage_mode === "local_safe" && prov.api_key_env
          ? "ENV"
          : hasRam
            ? "内存"
            : isLocalNoAuthEndpoint(prov.endpoint_url, prov.provider_id)
              ? "本地"
              : "需密钥";

      list.appendChild(
        el("div", { className: "model-popover-group-title" }, [
          el("span", { className: "truncate", text: prov.name }),
          el("span", { className: "badge badge-subtle", text: storageBadge }),
        ])
      );

      for (const modelId of filteredModels) {
        renderedCount += 1;
        const isActive = Boolean(activeProviderKey === prov.id && activeModelId === modelId);
        const profile = {
          id: makeProfileId(prov.provider_id, prov.endpoint_url, modelId),
          name: `${prov.name} · ${modelId}`,
          provider_id: prov.provider_id,
          api_format: prov.api_format,
          endpoint_url: prov.endpoint_url,
          default_model: modelId,
          api_key_env: prov.storage_mode === "local_safe" ? prov.api_key_env : "",
          storage_mode: prov.storage_mode,
        };
        const pickBtn = el(
          "button",
          {
            type: "button",
            className: `model-profile-item${isActive ? " is-active" : ""}`,
          },
          [
            el("div", { className: "model-profile-main" }, [
              el("span", { className: "model-profile-name mono truncate", text: modelId }),
              el("span", { className: "model-profile-sub truncate", text: prov.provider_id }),
            ]),
            isActive
              ? el("span", { className: "badge badge-emerald", text: "当前" })
              : el("span", { className: "model-profile-switch-hint", text: "切换" }),
          ]
        );
        pickBtn.addEventListener("click", () => switchToSavedProfile(profile));

        const editBtn = el("button", {
          type: "button",
          className: "icon-btn icon-btn-xs",
          text: "✎",
          title: `管理服务商 ${prov.name}`,
          "aria-label": `管理服务商 ${prov.name}`,
        });
        editBtn.addEventListener("click", (e) => {
          e.stopPropagation();
          hideModelQuickPopover();
          fillGatewayFormFromProvider(prov);
          openGatewayDialog();
        });

        list.appendChild(el("div", { className: "model-profile-row" }, [pickBtn, editBtn]));
      }
    }

    if (!renderedCount) {
      list.appendChild(el("div", { className: "empty-hint", text: "未找到匹配的模型。" }));
    }
  }

  function resetApiKeyField() {
    const keyInput = $("gw-api-key");
    if (keyInput) {
      keyInput.value = "";
      keyInput.classList.add("is-secret-masked");
    }
    const toggleBtn = $("btn-toggle-gw-key");
    if (toggleBtn) {
      toggleBtn.setAttribute("aria-pressed", "false");
      toggleBtn.textContent = "显示";
    }
  }

  function mergeFetchedModels(models) {
    if (!Array.isArray(models) || models.length === 0) return;
    candidateFetchedModels = normalizeModelList(
      models.concat(candidateFetchedModels),
      $("gw-model").value.trim()
    );
    let autoSelectedModel = false;
    if (enabledDraftModels.size === 0) {
      const cur = $("gw-model").value.trim();
      if (cur && candidateFetchedModels.includes(cur)) {
        enabledDraftModels.add(cur);
      } else {
        enabledDraftModels.add(models[0]);
        if (!cur && $("gw-model")) {
          $("gw-model").value = models[0];
          autoSelectedModel = true;
        }
      }
    }
    renderFetchedModelsBox();
    if (autoSelectedModel) {
      syncAdvancedProfileInputsForCurrentModel();
    } else {
      updateContextWindowPlaceholder();
    }
  }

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

  let gatewayDialogOpSeq = 0;
  let closedDialogOpSeq = 0;
  let closingForProgrammaticResume = false;
  let gatewaySaveSeq = 0;
  let activeSaveSeq = 0;
  let activeSaveDialogOpSeq = 0;
  let apiKeyEditSeq = 0;

  function clearPendingFirstMessageIntent(_reason) {
    const intent = state.pendingFirstMessage;
    state.pendingFirstMessage = null;
    if (
      intent &&
      intent.source === "queue" &&
      typeof UI.clearQueueWaitingConfig === "function"
    ) {
      UI.clearQueueWaitingConfig(intent.sessionId, intent.queueItemId, { cancelled: true });
    }
  }

  function isPendingFirstMessageValidForResume(intent, opSeq, opts) {
    if (!intent || typeof intent !== "object" || !intent.sessionId) return false;
    if (typeof UI.isSessionDeleted === "function" && UI.isSessionDeleted(intent.sessionId)) {
      return false;
    }
    if (state.pendingFirstMessage !== intent) return false;
    if (intent.dialogOpSeq !== opSeq || closedDialogOpSeq === opSeq || gatewayDialogOpSeq !== opSeq) {
      return false;
    }
    if (state.activeSessionId !== intent.sessionId || state.switchingSession) return false;
    if (intent.source === "queue") {
      if (!intent.queueItemId) return false;
      const qList =
        state.queuedMessages instanceof Map ? state.queuedMessages.get(intent.sessionId) : null;
      const stillQueued =
        Array.isArray(qList) &&
        qList.some((x) => x && String(x.id) === String(intent.queueItemId));
      if (!stillQueued) return false;
    } else if (intent.source === "geek") {
      // Geek submissions do not bind to Studio live draft/attachment epochs.
    } else if (intent.fromSlashLive) {
      // Studio /live commands do not bind to Studio image/text attachment epochs.
      if (
        typeof UI.getSessionDraftVersion === "function" &&
        UI.getSessionDraftVersion(intent.sessionId) !== intent.draftVersion
      ) {
        return false;
      }
    } else {
      if (
        typeof UI.getSessionDraftVersion === "function" &&
        UI.getSessionDraftVersion(intent.sessionId) !== intent.draftVersion
      ) {
        return false;
      }
      if (
        typeof UI.getAttachmentEpoch === "function" &&
        UI.getAttachmentEpoch(intent.sessionId) !== intent.imageEpoch
      ) {
        return false;
      }
      if (
        typeof UI.getTextAttachmentEpoch === "function" &&
        UI.getTextAttachmentEpoch(intent.sessionId) !== intent.textEpoch
      ) {
        return false;
      }
    }
    if (opts && opts.requireConfiguredGateway && !(state.gateway && state.gateway.configured)) {
      return false;
    }
    return true;
  }

  function restorePendingIntentDraft(intent) {
    if (!intent || state.activeSessionId !== intent.sessionId) return;
    const studioInput = $("studio-input");
    if (studioInput && !studioInput.value.trim()) {
      studioInput.value = intent.rawText || "";
      if (typeof UI.saveSessionDraft === "function") {
        UI.saveSessionDraft(intent.sessionId, studioInput.value);
      }
    }
    if (Array.isArray(intent.images) && intent.images.length && typeof UI.restoreStagedImages === "function") {
      UI.restoreStagedImages(intent.sessionId, intent.images);
    }
    if (
      Array.isArray(intent.textAttachments) &&
      intent.textAttachments.length &&
      typeof UI.restoreStagedTextAttachments === "function"
    ) {
      UI.restoreStagedTextAttachments(intent.sessionId, intent.textAttachments);
    }
    if (typeof UI.syncComposerSendState === "function") UI.syncComposerSendState();
  }

  function classifyPendingIntent(intent) {
    const rawText = String(intent.rawText !== undefined ? intent.rawText : intent.content || "");
    const rawImages = Array.isArray(intent.images) ? intent.images.slice() : [];
    const fallbackIds = Array.isArray(intent.attachmentIds)
      ? intent.attachmentIds.filter(Boolean)
      : [];
    const imagesForClassify = rawImages.length
      ? rawImages
      : fallbackIds.map((id) => ({ id }));
    const textAttachments = Array.isArray(intent.textAttachments)
      ? intent.textAttachments.slice()
      : [];
    if (typeof UI.classifyComposerSubmission === "function") {
      return UI.classifyComposerSubmission({
        rawText,
        images: imagesForClassify,
        textAttachments,
        sessionId: intent.sessionId,
        kindOverride: intent.kind || undefined,
      });
    }
    const content = String(intent.content !== undefined ? intent.content : rawText).trim();
    const attachmentIds = fallbackIds.length
      ? fallbackIds
      : imagesForClassify.map((a) => (typeof a === "string" ? a : a && a.id)).filter(Boolean);
    const hasImgs = imagesForClassify.length > 0 || attachmentIds.length > 0;
    const kind =
      intent.kind || (!hasImgs && !textAttachments.length && rawText.trim().startsWith("/") ? "command" : "message");
    if (!content) {
      return {
        ok: false,
        reason: hasImgs ? "image_requires_text" : "empty",
        kind,
        rawText,
        content: "",
        images: rawImages,
        attachmentIds,
        textAttachments,
      };
    }
    return {
      ok: true,
      reason: "",
      kind,
      rawText,
      content,
      images: rawImages,
      attachmentIds,
      textAttachments,
    };
  }

  async function resumePendingIntentTurn(intentAtStart, mode) {
    if (!intentAtStart || !intentAtStart.sessionId) return;
    const originSid = intentAtStart.sessionId;
    const source = intentAtStart.source || "studio";
    if (typeof UI.isSessionDeleted === "function" && UI.isSessionDeleted(originSid)) return;
    const cls = classifyPendingIntent(intentAtStart);
    if (!cls || !cls.ok) {
      if (source === "queue" && typeof UI.clearQueueWaitingConfig === "function") {
        UI.clearQueueWaitingConfig(originSid, intentAtStart.queueItemId, { cancelled: true });
      } else if (
        source === "studio" &&
        cls &&
        cls.reason === "image_requires_text" &&
        state.activeSessionId === originSid
      ) {
        showToast("图片消息需要补充文字说明后再发送，已保留附件", true);
        const input = $("studio-input");
        if (input && typeof input.focus === "function") input.focus();
      }
      return;
    }
    if (source === "queue") {
      const qid = String(intentAtStart.queueItemId || "").trim();
      if (!qid || typeof UI.removeQueuedMessage !== "function") return;
      const removed = UI.removeQueuedMessage(originSid, qid);
      if (!removed) return;
      if (
        typeof UI.markQueueItemSubmittedOnce === "function" &&
        !UI.markQueueItemSubmittedOnce(qid)
      ) {
        return;
      }
      const submitSeq =
        typeof UI.nextSubmissionSeq === "function" ? UI.nextSubmissionSeq(originSid) : 0;
      const attIds = Array.isArray(cls.attachmentIds) ? cls.attachmentIds.filter(Boolean) : [];
      const content = String(cls.content || cls.rawText || "").trim();
      try {
        const turnOpts = {
          sessionId: originSid,
          submitSeq,
          source: "queue",
          kind: cls.kind,
          attachmentIds: attIds,
          useStagedAttachments: false,
        };
        if (mode === "dry") {
          await UI.runDryTurn(content, turnOpts);
        } else {
          await UI.runLiveTurn(content, turnOpts);
        }
      } catch (turnErr) {
        const uncertain =
          typeof UI.isUncertainSubmitError === "function"
            ? UI.isUncertainSubmitError(turnErr)
            : false;
        if (!uncertain && typeof UI.unmarkQueueItemSubmitted === "function") {
          UI.unmarkQueueItemSubmitted(qid);
        }
        if (typeof UI.isSessionDeleted === "function" && UI.isSessionDeleted(originSid)) return;
        const errMsg = turnErr && turnErr.message ? String(turnErr.message) : String(turnErr);
        if (typeof UI.restoreQueuedMessageFront === "function") {
          UI.restoreQueuedMessageFront(originSid, removed, {
            failed: true,
            uncertain,
            waitingConfig: false,
            autoDrainDisabled: true,
            error: errMsg,
          });
        }
        if (state.activeSessionId === originSid) {
          if (uncertain) {
            showToast("请求超时或结果未知，已保留队列项供核对，未自动重发", true);
          } else {
            const toastMsg =
              typeof UI.formatFailureToast === "function"
                ? UI.formatFailureToast(errMsg)
                : errMsg;
            UI.appendFeed("error", "SUBMIT FAILED", errMsg);
            showToast(toastMsg, true);
          }
        }
      }
      return;
    }

    const submitSeq =
      typeof UI.nextSubmissionSeq === "function" ? UI.nextSubmissionSeq(originSid) : 0;
    const isGeek = source === "geek";
    const isSlashLive = Boolean(intentAtStart.fromSlashLive);
    const matchesConsumedText = (val) => {
      const cur = String(val || "").trim();
      if (!cur) return false;
      const orig = String(
        intentAtStart.originalInputText !== undefined ? intentAtStart.originalInputText : ""
      ).trim();
      const raw = String(intentAtStart.rawText !== undefined ? intentAtStart.rawText : "").trim();
      return Boolean((orig && cur === orig) || (raw && cur === raw));
    };
    const submission = {
      sessionId: originSid,
      submitSeq,
      source,
      kind: cls.kind,
      mode: mode === "dry" ? "dry" : "live",
      rawText:
        isSlashLive && intentAtStart.originalInputText !== undefined
          ? String(intentAtStart.originalInputText)
          : cls.rawText,
      content: String(cls.content || cls.rawText || "").trim(),
      images:
        isGeek || isSlashLive
          ? []
          : Array.isArray(intentAtStart.images)
            ? intentAtStart.images.slice()
            : cls.images || [],
      attachmentIds:
        isGeek || isSlashLive
          ? []
          : Array.isArray(cls.attachmentIds)
            ? cls.attachmentIds.filter(Boolean)
            : [],
      textAttachments:
        isGeek || isSlashLive
          ? []
          : Array.isArray(intentAtStart.textAttachments)
            ? intentAtStart.textAttachments.slice()
            : cls.textAttachments || [],
    };
    if (isGeek) {
      const geekInput = $("geek-input");
      if (state.activeSessionId === originSid && geekInput && matchesConsumedText(geekInput.value)) {
        geekInput.value = "";
        if (typeof UI.clearGeekDraft === "function") UI.clearGeekDraft(originSid);
      }
    } else if (isSlashLive) {
      const studioInput = $("studio-input");
      if (
        state.activeSessionId === originSid &&
        studioInput &&
        matchesConsumedText(studioInput.value)
      ) {
        studioInput.value = "";
        if (typeof UI.clearSessionDraft === "function") UI.clearSessionDraft(originSid);
        if (typeof UI.syncComposerSendState === "function") UI.syncComposerSendState();
      }
    } else {
      const studioInput = $("studio-input");
      if (studioInput && state.activeSessionId === originSid) studioInput.value = "";
      if (typeof UI.clearSessionDraft === "function") UI.clearSessionDraft(originSid);
      if (typeof UI.clearStagedAttachments === "function") UI.clearStagedAttachments(originSid);
      if (typeof UI.clearStagedTextAttachments === "function") UI.clearStagedTextAttachments(originSid);
    }
    try {
      const turnOpts = {
        sessionId: originSid,
        submitSeq,
        source,
        kind: cls.kind,
        fromSlashLive: isSlashLive,
        originalInputText: intentAtStart.originalInputText,
        attachmentIds: submission.attachmentIds,
        useStagedAttachments: false,
      };
      if (mode === "dry") {
        await UI.runDryTurn(submission.content, turnOpts);
      } else {
        await UI.runLiveTurn(submission.content, turnOpts);
      }
    } catch (turnErr) {
      if (typeof UI.handleTurnSubmissionFailure === "function") {
        UI.handleTurnSubmissionFailure(submission, turnErr);
      } else {
        if (typeof UI.isSessionDeleted === "function" && UI.isSessionDeleted(originSid)) return;
        if (!isGeek && !isSlashLive) restorePendingIntentDraft(intentAtStart);
        if (state.activeSessionId === originSid) {
          const msg = turnErr && turnErr.message ? String(turnErr.message) : String(turnErr);
          UI.appendFeed("error", "SUBMIT FAILED", msg);
          showToast(msg, true);
        }
      }
    }
  }

  function openGatewayDialog(opts) {
    const opSeq = ++gatewayDialogOpSeq;
    const saveBtn = $("btn-gw-save");
    if (saveBtn) saveBtn.disabled = false;
    if (opts && opts.pendingIntent && typeof opts.pendingIntent === "object" && opts.pendingIntent.sessionId) {
      state.pendingFirstMessage = { ...opts.pendingIntent, dialogOpSeq: opSeq };
    } else {
      state.pendingFirstMessage = null;
    }
    UI.closeSettingsPopover();
    hideModelQuickPopover();
    ensureAdvancedModelProfileFields();
    const banner = $("gw-onboarding-banner");
    const fromFirst = Boolean(opts && opts.fromFirstMessage);
    if (banner) banner.classList.toggle("is-hidden", !fromFirst);
    setGatewayTestStatus("", "");
    setEndpointFixSuggestion("");
    if (opts && opts.reason === "missing_auth") {
      setGatewayTestStatus(
        "warn",
        "当前模型缺少 API Key，请填入密钥并选择「系统加密保存 (DPAPI)」以实现重启自动恢复。"
      );
    } else if (opts && opts.reason === "auth_failed") {
      setGatewayTestStatus(
        "err",
        "上游返回 401 鉴权失败，请检查或重新填入有效的 API Key。"
      );
    }
    ensureVaultState();
    resetApiKeyField();
    const preferVault = Boolean(
      opts && (opts.reason === "missing_auth" || opts.reason === "auth_failed")
    );
    if (state.gateway && state.gateway.configured) {
      const existingProv = loadProviders().find(
        (p) => p.id === makeProviderKey(state.gateway.provider_id, state.gateway.endpoint_url)
      );
      if (existingProv && !editingProviderId) {
        fillGatewayFormFromProvider(existingProv, { preferVault });
      } else {
        if (!editingProviderId) {
          syncGatewayModeHeader("add");
        }
        if ($("gw-api-format") && !$("gw-api-format").value) {
          $("gw-api-format").value = state.gateway.api_format || "openai_compat";
        }
        if ($("gw-provider-id") && !$("gw-provider-id").value.trim()) {
          $("gw-provider-id").value = state.gateway.provider_id || "";
        }
        if ($("gw-endpoint-url") && !$("gw-endpoint-url").value.trim()) {
          $("gw-endpoint-url").value = state.gateway.endpoint_url || "";
        }
        if ($("gw-model") && !$("gw-model").value.trim()) {
          $("gw-model").value = state.gateway.default_model || "";
        }
        if (preferVault && state.vaultSupported !== false && $("gw-storage-vault")) {
          $("gw-storage-vault").checked = true;
        }
      }
    } else {
      if (!editingProviderId) {
        syncGatewayModeHeader("add");
      }
      if (preferVault && state.vaultSupported !== false && $("gw-storage-vault")) {
        $("gw-storage-vault").checked = true;
      }
    }
    syncGatewayStorageUi();
    renderProviderSidebar();
    renderFetchedModelsBox();
    void refreshVaultStatus();
    void loadTierRoutingInputs();
    void scanLocalModelsIntoBar(false);

    const dlg = $("gateway-dialog");
    if (dlg && typeof dlg.showModal === "function" && !dlg.open) {
      dlg.showModal();
      const forceKeyFocus =
        Boolean(opts && (opts.reason === "missing_auth" || opts.reason === "auth_failed"));
      const target = forceKeyFocus
        ? $("gw-api-key")
        : $("gw-endpoint-url") && !$("gw-endpoint-url").value.trim()
          ? $("gw-endpoint-url")
          : $("gw-api-key");
      if (target && typeof target.focus === "function") target.focus();
    }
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
      const copied = await copyTextWithFallback(`${base}\n\n${clientLines}`);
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
    const needsAuth = gatewayNeedsAuth(gw);
    const authFailed = configured && Boolean(state.gatewayAuthError);
    const offline = configured && state.gatewayReachable === false;
    const dryrun = !configured && Boolean(state.allowDryRunWithoutGateway);

    if (modelDot) {
      modelDot.classList.remove("is-ok", "is-offline", "is-dryrun");
      if (offline || needsAuth || authFailed) modelDot.classList.add("is-offline");
      else if (configured) modelDot.classList.add("is-ok");
      else if (dryrun) modelDot.classList.add("is-dryrun");
    }

    if (modelLabel) {
      if (authFailed) {
        modelLabel.textContent = `${gw.default_model || gw.provider_id || "模型"} · 密钥无效`;
      } else if (needsAuth) {
        modelLabel.textContent = `${gw.default_model || gw.provider_id || "模型"} · 需密钥`;
      } else if (offline) {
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
    if ((needsAuth || authFailed) && !state.gatewayBannerDismissed) {
      banner.classList.add("is-offline");
      banner.classList.remove("is-hidden");
      if (bannerText) {
        bannerText.textContent = authFailed
          ? "模型鉴权失败 (401)：当前 API Key 无效或缺失，请点击「配置模型」重新填入密钥。"
          : `当前模型（${gw.provider_id || "gateway"} · ${gw.default_model || "未命名"}）缺少 API Key，可在模型中心启用 Windows DPAPI 加密保存。`;
      }
      if (retryBtn) retryBtn.classList.add("is-hidden");
      if (dryrunBtn) dryrunBtn.classList.remove("is-hidden");
    } else if (offline && !state.gatewayBannerDismissed) {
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
      if (gatewayNeedsAuth(gw)) {
        openGatewayDialog({ reason: "missing_auth" });
        return;
      }
      const hasVaultKey = hasVaultKeyForProvider(gw.provider_id);
      let resolvedApiKeyEnv = gw.api_key_env || null;
      if (!resolvedApiKeyEnv && !hasVaultKey) {
        const savedProviders = loadProviders();
        const matchProv = savedProviders.find(
          (p) =>
            p &&
            p.api_key_env &&
            ((gw.provider_id && p.provider_id === gw.provider_id) ||
              (gw.endpoint_url && p.endpoint_url === gw.endpoint_url))
        );
        if (matchProv && matchProv.api_key_env) {
          resolvedApiKeyEnv = String(matchProv.api_key_env).trim() || null;
        }
      }
      const res = await API.testDesktopGateway({
        api_format: gw.api_format || "openai_compat",
        provider_id: gw.provider_id || "custom",
        endpoint_url: gw.endpoint_url || "",
        default_model: gw.default_model || "default",
        api_key: null,
        api_key_env: resolvedApiKeyEnv,
        use_vault: hasVaultKey,
        vault_key_id: normalizeVaultKeyId(gw.provider_id),
      });
      if (res && res.ok) {
        state.gatewayReachable = true;
        state.gatewayAuthError = false;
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
      const prevHasAuth = Boolean(state.gateway && state.gateway.has_auth);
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
        if (gw.has_auth && !prevHasAuth) {
          state.gatewayAuthError = false;
        }
        const needsAuth = gatewayNeedsAuth(gw);
        const authFailed = Boolean(state.gatewayAuthError);
        const displayModel = gw.default_model || gw.provider_id || "已连接";
        const labelText = authFailed
          ? `${displayModel} · 密钥无效`
          : needsAuth
            ? `${displayModel} · 需密钥`
            : displayModel;
        if (authFailed) {
          badge.textContent = `密钥无效 · ${gw.provider_id}`;
          badge.className = "badge badge-rose";
        } else if (needsAuth) {
          badge.textContent = `需密钥 · ${gw.provider_id}`;
          badge.className = "badge badge-amber";
        } else {
          badge.textContent = `已连接 · ${gw.provider_id}`;
          badge.className = "badge badge-emerald";
        }
        const gwDlg = $("gateway-dialog");
        if (!gwDlg || !gwDlg.open) {
          $("gw-api-format").value = gw.api_format || "openai_compat";
          $("gw-provider-id").value = gw.provider_id || "";
          $("gw-endpoint-url").value = gw.endpoint_url || "";
          $("gw-model").value = gw.default_model || "";
        }
        if (modelLabel) modelLabel.textContent = labelText;
        if (menuHint) menuHint.textContent = labelText;
      } else {
        badge.textContent = "未配置";
        badge.className = "badge badge-subtle";
        if (modelLabel) modelLabel.textContent = "连接模型";
        if (menuHint) menuHint.textContent = "未配置";
      }
      renderProviderSidebar();
      renderModelProfilesList();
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
    ensureAdvancedModelProfileFields();
    const gatewayDialog = $("gateway-dialog");
    const closeGatewayBtn = $("btn-close-gateway-dialog");
    if (closeGatewayBtn && gatewayDialog) {
      closeGatewayBtn.addEventListener("click", () => gatewayDialog.close());
    }
    if (gatewayDialog) {
      const resetEditingState = () => {
        editingProviderId = null;
        if (!closingForProgrammaticResume) {
          closedDialogOpSeq = gatewayDialogOpSeq;
          clearPendingFirstMessageIntent("dialog_closed");
          resetApiKeyField();
        }
      };
      gatewayDialog.addEventListener("close", resetEditingState);
      gatewayDialog.addEventListener("cancel", resetEditingState);
    }
    setupDialogLightDismiss(gatewayDialog);

    const modelPopover = $("model-quick-popover");
    if (modelPopover) {
      modelPopover.addEventListener("toggle", () => {
        if (modelPopover.matches(":popover-open")) {
          renderModelProfilesList();
          const search = $("model-popover-search");
          if (search && !search.classList.contains("is-hidden")) search.focus();
        }
      });
    }
    const popSearch = $("model-popover-search");
    if (popSearch) {
      popSearch.addEventListener("input", () => renderModelProfilesList());
    }

    const manageBtn = $("btn-model-popover-manage");
    if (manageBtn) {
      manageBtn.addEventListener("click", () => openGatewayDialog());
    }

    const newProvBtn = $("btn-gw-new-provider");
    if (newProvBtn) {
      newProvBtn.addEventListener("click", () => resetGatewayFormForNewProvider());
    }

    const scanLocalBtn = $("btn-gw-scan-local");
    if (scanLocalBtn) {
      scanLocalBtn.addEventListener("click", () => scanLocalModelsIntoBar(true));
    }

    const continueDryRunBtn = $("btn-gw-continue-dryrun");
    if (continueDryRunBtn) {
      continueDryRunBtn.addEventListener("click", async () => {
        const intentAtStart = state.pendingFirstMessage;
        const opSeqAtStart = intentAtStart ? intentAtStart.dialogOpSeq : gatewayDialogOpSeq;
        const canResume = isPendingFirstMessageValidForResume(intentAtStart, opSeqAtStart, {
          requireConfiguredGateway: false,
        });
        state.allowDryRunWithoutGateway = true;
        state.pendingFirstMessage = null;
        if (gatewayDialog && gatewayDialog.open) {
          closingForProgrammaticResume = true;
          try {
            gatewayDialog.close();
          } finally {
            closingForProgrammaticResume = false;
          }
        }
        if (canResume) {
          await resumePendingIntentTurn(intentAtStart, "dry");
        } else if (
          intentAtStart &&
          intentAtStart.source === "queue" &&
          typeof UI.clearQueueWaitingConfig === "function"
        ) {
          UI.clearQueueWaitingConfig(intentAtStart.sessionId, intentAtStart.queueItemId, {
            cancelled: true,
          });
        }
      });
    }

    const toggleKeyBtn = $("btn-toggle-gw-key");
    if (toggleKeyBtn) {
      toggleKeyBtn.addEventListener("click", () => {
        const keyInput = $("gw-api-key");
        if (!keyInput) return;
        const reveal = keyInput.classList.contains("is-secret-masked");
        keyInput.classList.toggle("is-secret-masked", !reveal);
        toggleKeyBtn.setAttribute("aria-pressed", String(reveal));
        toggleKeyBtn.textContent = reveal ? "隐藏" : "显示";
      });
    }

    const providerIdInput = $("gw-provider-id");
    if (providerIdInput) {
      providerIdInput.addEventListener("input", () => {
        syncVaultKeyHint();
        syncAdvancedProfileInputsForCurrentModel();
        updateContextWindowPlaceholder();
      });
    }

    const modelFilterInput = $("gw-model-filter");
    if (modelFilterInput) {
      modelFilterInput.addEventListener("input", () => renderFetchedModelsBox());
    }

    const modelInput = $("gw-model");
    if (modelInput) {
      modelInput.addEventListener("input", () => {
        renderFetchedModelsBox();
        updateContextWindowPlaceholder();
      });
      modelInput.addEventListener("change", () => {
        const val = modelInput.value.trim();
        if (val) enabledDraftModels.add(val);
        renderFetchedModelsBox();
        syncAdvancedProfileInputsForCurrentModel();
      });
    }

    const deleteVaultBtn = $("btn-gw-delete-vault-key");
    if (deleteVaultBtn) {
      deleteVaultBtn.addEventListener("click", async () => {
        const pid = $("gw-provider-id") ? $("gw-provider-id").value.trim() : "";
        if (!pid) return;
        try {
          const resp = await API.deleteVaultKey(pid);
          ensureVaultState();
          state.vaultProviders = new Set(
            Array.isArray(resp && resp.saved_providers) ? resp.saved_providers : []
          );
          syncVaultKeyHint();
          renderProviderSidebar();
          renderModelProfilesList();
          showToast(`已删除 ${pid} 的系统加密密钥`);
        } catch (err) {
          showToast(`删除加密密钥失败：${err.message}`, true);
        }
      });
    }

    const fixEndpointBtn = $("btn-gw-fix-endpoint");
    if (fixEndpointBtn) {
      fixEndpointBtn.addEventListener("click", async () => {
        if (!suggestedEndpointUrl || !$("gw-endpoint-url")) return;
        $("gw-endpoint-url").value = suggestedEndpointUrl;
        setEndpointFixSuggestion("");
        await runGatewayProbe({ isFetch: true });
      });
    }

    document.querySelectorAll('input[name="gw-storage-mode"]').forEach((radio) => {
      radio.addEventListener("change", syncGatewayStorageUi);
    });

    document.querySelectorAll("[data-gw-preset]").forEach((btn) => {
      btn.addEventListener("click", () => {
        const preset = GATEWAY_PRESETS[btn.dataset.gwPreset];
        if (!preset) return;
        editingProviderId = null;
        syncGatewayModeHeader("add");
        $("gw-api-format").value = preset.api_format;
        $("gw-provider-id").value = preset.provider_id;
        $("gw-endpoint-url").value = preset.endpoint_url;
        $("gw-model").value = preset.default_model;
        if ($("gw-profile-name")) {
          $("gw-profile-name").value = preset.name || preset.provider_id;
        }
        if ($("gw-api-key-env") && preset.env_var !== undefined) {
          $("gw-api-key-env").value = preset.env_var;
        }
        ensureVaultState();
        resetApiKeyField();
        if ($("gw-storage-vault") && state.vaultSupported !== false) {
          $("gw-storage-vault").checked = true;
        } else if ($("gw-storage-memory")) {
          $("gw-storage-memory").checked = true;
        }
        syncGatewayStorageUi();
        candidateFetchedModels = preset.default_model ? [preset.default_model] : [];
        enabledDraftModels = new Set(candidateFetchedModels);
        setEndpointFixSuggestion("");
        setGatewayTestStatus("", "");
        syncVaultKeyHint();
        syncAdvancedProfileInputsForCurrentModel();
        updateContextWindowPlaceholder();
        renderFetchedModelsBox();
        renderProviderSidebar();
        if (btn.dataset.gwPreset === "custom" && $("gw-endpoint-url")) {
          $("gw-endpoint-url").focus();
        }
      });
    });

    const testGwBtn = $("btn-gw-test");
    if (testGwBtn) {
      testGwBtn.addEventListener("click", () => runGatewayProbe({ isFetch: false }));
    }

    const fetchModelsBtn = $("btn-gw-fetch-models");
    if (fetchModelsBtn) {
      fetchModelsBtn.addEventListener("click", () => runGatewayProbe({ isFetch: true }));
    }

    const saveTiersBtn = $("btn-gw-save-tiers");
    if (saveTiersBtn) {
      saveTiersBtn.addEventListener("click", () => saveTierRoutingConfig());
    }

    const gwForm = $("gateway-config-form");
    if (gwForm) {
      let savingGateway = false;
      const handleGatewaySave = async (e) => {
        if (e && typeof e.preventDefault === "function") e.preventDefault();
        const intentAtStart = state.pendingFirstMessage;
        const opSeqAtStart = intentAtStart ? intentAtStart.dialogOpSeq : gatewayDialogOpSeq;
        if (savingGateway && activeSaveDialogOpSeq === opSeqAtStart) return;
        if (typeof gwForm.reportValidity === "function" && !gwForm.reportValidity()) {
          return;
        }
        const mySaveSeq = ++gatewaySaveSeq;
        activeSaveSeq = mySaveSeq;
        activeSaveDialogOpSeq = opSeqAtStart;
        savingGateway = true;
        const isSameOpenDialog = () =>
          gatewayDialogOpSeq === opSeqAtStart && closedDialogOpSeq !== opSeqAtStart;
        const saveBtn = $("btn-gw-save");
        if (saveBtn) saveBtn.disabled = true;
        try {
          ensureVaultState();
          const targetEditingId = editingProviderId;
          const draftModelsSnapshot = Array.from(enabledDraftModels);
          const keyInput = $("gw-api-key");
          const apiKey = keyInput ? keyInput.value.trim() : "";
          if (keyInput) keyInput.value = "";
          const apiKeySeqAtSubmit = apiKeyEditSeq;
          const hasNewApiKeyEdit = () =>
            apiKeyEditSeq !== apiKeySeqAtSubmit || Boolean(keyInput && keyInput.value.length > 0);
          const apiKeyEnv = $("gw-api-key-env") ? $("gw-api-key-env").value.trim() : "";
          const profileName = $("gw-profile-name") ? $("gw-profile-name").value.trim() : "";
          const vaultAvailable = state.vaultSupported !== false;
          const isVault = Boolean($("gw-storage-vault") && $("gw-storage-vault").checked);
          const isLocalSafe = Boolean($("gw-storage-local") && $("gw-storage-local").checked);
          const autoUpgradeVault = isLocalSafe && Boolean(apiKey) && vaultAvailable;
          const effectiveVault = isVault || autoUpgradeVault;
          const effectiveLocalSafe = isLocalSafe && !autoUpgradeVault;
          const providerId = $("gw-provider-id").value.trim();
          const endpointUrl = $("gw-endpoint-url").value.trim();
          const defaultModel = $("gw-model").value.trim();
          const apiFormat = $("gw-api-format").value;
          const extraHdrRaw = $("gw-extra-headers") ? $("gw-extra-headers").value : "";
          const hdrParsed = parseExtraHeadersText(extraHdrRaw);
          if (hdrParsed.error) {
            throw new Error(hdrParsed.error);
          }
          const reasoningEffort = $("gw-reasoning-effort") ? $("gw-reasoning-effort").value.trim() : "";
          const ctxRaw = $("gw-context-window") ? $("gw-context-window").value.trim() : "";
          const ctxTokens = ctxRaw ? Number(ctxRaw) : null;
          if (ctxRaw && (!Number.isFinite(ctxTokens) || ctxTokens < 1)) {
            throw new Error("上下文窗口 Tokens 必须为正整数");
          }

          const res = await API.activateDesktopGateway({
            api_format: apiFormat,
            provider_id: providerId,
            endpoint_url: endpointUrl,
            default_model: defaultModel,
            api_key: apiKey || null,
            api_key_env: effectiveLocalSafe && apiKeyEnv ? apiKeyEnv : null,
            save_to_vault: effectiveVault && Boolean(apiKey),
            use_vault: effectiveVault && !apiKey,
            vault_key_id: normalizeVaultKeyId(providerId),
          });
          if (res && Array.isArray(res.saved_providers)) {
            ensureVaultState();
            state.vaultProviders = new Set(res.saved_providers);
          }

          state.gatewayAuthError = false;
          state.allowUnauthenticatedGateway =
            !apiKey &&
            !(effectiveLocalSafe && apiKeyEnv) &&
            !(effectiveVault && hasVaultKeyForProvider(providerId)) &&
            !isLocalNoAuthEndpoint(endpointUrl, providerId);

          const profilePayload = {
            reasoning_effort: reasoningEffort || null,
            context_window_tokens: ctxTokens ? Math.floor(ctxTokens) : null,
            extra_headers: hdrParsed.headers || {},
          };
          const gatewayOverride =
            effectiveVault || effectiveLocalSafe
              ? {
                  provider_id: providerId,
                  endpoint_url: endpointUrl,
                  default_model: defaultModel,
                  api_format: apiFormat,
                  api_key_env: effectiveLocalSafe ? apiKeyEnv || null : null,
                }
              : null;
          let profileSyncError = null;
          try {
            await syncModelProfileToBackend(
              providerId,
              defaultModel,
              profilePayload,
              gatewayOverride
            );
          } catch (syncErr) {
            profileSyncError = syncErr;
          }

          const nextId = makeProviderKey(providerId, endpointUrl);
          if (targetEditingId && targetEditingId !== nextId) {
            const prevProviders = loadProviders();
            const oldProv = prevProviders.find((p) => p.id === targetEditingId);
            const remaining = prevProviders.filter((p) => p.id !== targetEditingId);
            saveProviders(remaining);
            removeProviderRamKeys(targetEditingId, oldProv);
          }

          const finalModels = normalizeModelList(draftModelsSnapshot, defaultModel);
          const storageMode = effectiveVault ? "vault" : effectiveLocalSafe ? "local_safe" : "memory";
          const savedProv = upsertProvider(
            {
              id: nextId,
              name: profileName || providerId,
              provider_id: providerId,
              api_format: apiFormat,
              endpoint_url: endpointUrl,
              default_model: defaultModel,
              models: finalModels,
              storage_mode: storageMode,
              api_key_env: effectiveLocalSafe ? apiKeyEnv : "",
            },
            apiKey || ""
          );
          const providersSaved = lastProvidersSaveOk;
          rememberLastActiveModel(savedProv, defaultModel);
          saveModelProfileLocal(providerId, defaultModel, profilePayload);

          if (isSameOpenDialog() && !hasNewApiKeyEdit()) resetApiKeyField();

          state.gatewayReachable = true;
          state.gatewayBannerDismissed = false;
          syncVaultKeyHint();
          syncTierRoutingDatalist();
          await refreshGatewayStatus();
          if (typeof UI.refreshContextMeter === "function" && state.activeSessionId) {
            void Promise.resolve(UI.refreshContextMeter(state.activeSessionId)).catch(() => {});
          }
          if (profileSyncError) {
            const syncMsg = profileSyncError.message || String(profileSyncError);
            const warnMsg = providersSaved
              ? `网关已启用，但模型画像同步失败：${syncMsg}`
              : `网关已启用，但本地保存及模型画像同步均失败：${syncMsg}`;
            if (isSameOpenDialog()) setGatewayTestStatus("warn", warnMsg);
            showToast(warnMsg, true);
            return;
          }
          if (!providersSaved) {
            const warnMsg = "网关已启用，但本地服务商列表保存失败（可能超出存储配额）";
            if (isSameOpenDialog()) setGatewayTestStatus("warn", warnMsg);
            showToast(warnMsg, true);
            return;
          }
          const stillSameDialog = isSameOpenDialog();
          const canCloseAndResume = stillSameDialog && !hasNewApiKeyEdit();
          const canResume =
            canCloseAndResume &&
            isPendingFirstMessageValidForResume(intentAtStart, opSeqAtStart, {
              requireConfiguredGateway: true,
            });
          if (canCloseAndResume && state.pendingFirstMessage === intentAtStart) {
            state.pendingFirstMessage = null;
          }
          if (canCloseAndResume) {
            const dlg = $("gateway-dialog");
            if (dlg && dlg.open) {
              closingForProgrammaticResume = true;
              try {
                dlg.close();
              } finally {
                closingForProgrammaticResume = false;
              }
            }
          }
          showToast(
            effectiveVault && res && res.vault_saved
              ? `已通过系统加密保存并启用（${finalModels.length} 个模型）`
              : effectiveLocalSafe
                ? "已启用并安全保存非密钥配置"
                : `已启用网关（${finalModels.length} 个模型）`
          );

          if (canResume) {
            await resumePendingIntentTurn(intentAtStart, "live");
          } else if (
            !(stillSameDialog && hasNewApiKeyEdit()) &&
            intentAtStart &&
            intentAtStart.source === "queue" &&
            typeof UI.clearQueueWaitingConfig === "function"
          ) {
            UI.clearQueueWaitingConfig(intentAtStart.sessionId, intentAtStart.queueItemId, {
              cancelled: true,
            });
          }
        } catch (err) {
          if (isSameOpenDialog()) {
            setGatewayTestStatus("err", `保存失败：${err.message}`);
          }
          showToast(`网关配置失败: ${err.message}`, true);
        } finally {
          if (activeSaveSeq === mySaveSeq) {
            savingGateway = false;
            activeSaveDialogOpSeq = 0;
            if (saveBtn) saveBtn.disabled = false;
          }
        }
      };

      gwForm.addEventListener("submit", handleGatewaySave);
      const saveGwBtn = $("btn-gw-save");
      if (saveGwBtn) {
        saveGwBtn.addEventListener("click", handleGatewaySave);
      }
      const keyInputEl = $("gw-api-key");
      if (keyInputEl) {
        keyInputEl.addEventListener("input", () => {
          apiKeyEditSeq += 1;
        });
        keyInputEl.addEventListener("keydown", (e) => {
          if (e.key === "Enter") {
            e.preventDefault();
            void handleGatewaySave(e);
          }
        });
      }
    }

    const clearBtn = $("btn-gw-clear");
    if (clearBtn) {
      clearBtn.addEventListener("click", async () => {
        try {
          await API.configureGateway({ clear: true });
          resetApiKeyField();
          setGatewayTestStatus("", "");
          setEndpointFixSuggestion("");
          state.gatewayReachable = null;
          state.gatewayAuthError = false;
          state.allowUnauthenticatedGateway = false;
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

    if (typeof syncLocalProfilesToBackendOnStartup === "function") {
      void syncLocalProfilesToBackendOnStartup()
        .then(() => {
          if (typeof UI.refreshContextMeter === "function" && state.activeSessionId) {
            return UI.refreshContextMeter(state.activeSessionId);
          }
          return null;
        })
        .catch(() => {});
    }
  }

  function ensureAdvancedModelProfileFields() {
    const form = $("gateway-config-form") || $("gateway-form");
    if (!form || $("gw-adv-model-profile")) return;
    const anchor = form.querySelector(".form-actions") || $("btn-gw-save")?.parentElement;
    const details = el("details", { id: "gw-adv-model-profile", className: "ws-fold-details" }, [
      el("summary", { text: "高级模型画像（推理强度 / 上下文窗口 / 自定义 Header）" }),
      el("label", { className: "field-label", for: "gw-reasoning-effort", text: "默认推理强度" }),
      el("select", { id: "gw-reasoning-effort", "aria-label": "默认推理强度" }, [
        el("option", { value: "", text: "自动（模型默认）" }),
        el("option", { value: "none", text: "关闭 (none)" }),
        el("option", { value: "low", text: "Low" }),
        el("option", { value: "medium", text: "Medium" }),
        el("option", { value: "high", text: "High" }),
        el("option", { value: "xhigh", text: "XHigh" }),
      ]),
      el("label", { className: "field-label", for: "gw-context-window", text: "上下文窗口 Tokens（可选）" }),
      el("input", {
        type: "number",
        id: "gw-context-window",
        min: "1024",
        step: "1",
        placeholder: "留空自动识别（按模型自动匹配，未知默认 128000）",
        "aria-label": "上下文窗口 Tokens",
      }),
      el("label", { className: "field-label", for: "gw-extra-headers", text: "自定义 Header（每行 Key: Value）" }),
      el("textarea", {
        id: "gw-extra-headers",
        className: "mono",
        rows: "3",
        placeholder: "X-Title: Soma",
        "aria-label": "自定义 Header",
      }),
    ]);
    if (anchor && anchor.parentNode === form) {
      form.insertBefore(details, anchor);
    } else {
      form.appendChild(details);
    }
  }

  Object.assign(UI, {
    loadSavedProfiles,
    loadProviders,
    upsertProvider,
    fillGatewayFormFromProvider,
    setEndpointFixSuggestion,
    mergeFetchedModels,
    refreshVaultStatus,
    renderModelProfilesList,
    renderProviderSidebar,
    switchToSavedProfile,
    setGatewayTestStatus,
    syncGatewayStorageUi,
    syncGatewayBanner,
    retryGatewayConnection,
    openGatewayDialog,
    clearPendingFirstMessageIntent,
    copyDiagnosticsReport,
    refreshGatewayStatus,
    runOpenNativeTui,
    bindGatewayDrawerEvents,
    ensureAdvancedModelProfileFields,
    updateContextWindowPlaceholder,
    syncAdvancedProfileInputsForCurrentModel,
  });
})();
