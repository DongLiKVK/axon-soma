(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const { API, state, el, $, showToast, copyTextWithFallback, setupDialogLightDismiss } = UI;

  const PROFILES_STORAGE_KEY = "soma.gatewayProfiles.v1";
  const PROVIDERS_STORAGE_KEY = "soma.gatewayProviders.v1";
  const LAST_ACTIVE_STORAGE_KEY = "soma.lastActiveModel.v1";
  const MAX_PROFILES = 40;
  const MAX_PROVIDERS = 24;

  const GATEWAY_PRESETS = {
    openai: {
      provider_id: "openai",
      name: "OpenAI",
      endpoint_url: "https://api.openai.com/v1",
      default_model: "gpt-4o-mini",
      api_format: "openai_compat",
      env_var: "OPENAI_API_KEY",
    },
    anthropic: {
      provider_id: "anthropic",
      name: "Anthropic",
      endpoint_url: "https://api.anthropic.com",
      default_model: "claude-sonnet-4-5",
      api_format: "anthropic_messages",
      env_var: "ANTHROPIC_API_KEY",
    },
    deepseek: {
      provider_id: "deepseek",
      name: "DeepSeek",
      endpoint_url: "https://api.deepseek.com/v1",
      default_model: "deepseek-chat",
      api_format: "openai_compat",
      env_var: "DEEPSEEK_API_KEY",
    },
    gemini: {
      provider_id: "gemini",
      name: "Gemini",
      endpoint_url: "https://generativelanguage.googleapis.com/v1beta/openai",
      default_model: "gemini-2.5-flash",
      api_format: "openai_compat",
      env_var: "GEMINI_API_KEY",
    },
    openrouter: {
      provider_id: "openrouter",
      name: "OpenRouter",
      endpoint_url: "https://openrouter.ai/api/v1",
      default_model: "anthropic/claude-sonnet-4",
      api_format: "openai_compat",
      env_var: "OPENROUTER_API_KEY",
    },
    siliconflow: {
      provider_id: "siliconflow",
      name: "硅基流动",
      endpoint_url: "https://api.siliconflow.cn/v1",
      default_model: "deepseek-ai/DeepSeek-V3",
      api_format: "openai_compat",
      env_var: "SILICONFLOW_API_KEY",
    },
    zhipu: {
      provider_id: "zhipu",
      name: "智谱 GLM",
      endpoint_url: "https://open.bigmodel.cn/api/paas/v4",
      default_model: "glm-4-plus",
      api_format: "openai_compat",
      env_var: "ZHIPU_API_KEY",
    },
    kimi: {
      provider_id: "kimi",
      name: "Kimi",
      endpoint_url: "https://api.moonshot.cn/v1",
      default_model: "moonshot-v1-auto",
      api_format: "openai_compat",
      env_var: "MOONSHOT_API_KEY",
    },
    qwen: {
      provider_id: "qwen",
      name: "通义千问",
      endpoint_url: "https://dashscope.aliyuncs.com/compatible-mode/v1",
      default_model: "qwen-plus",
      api_format: "openai_compat",
      env_var: "DASHSCOPE_API_KEY",
    },
    ollama: {
      provider_id: "ollama",
      name: "本地 Ollama",
      endpoint_url: "http://127.0.0.1:11434/v1",
      default_model: "qwen3:8b",
      api_format: "openai_compat",
      env_var: "",
    },
    lmstudio: {
      provider_id: "lmstudio",
      name: "本地 LM Studio",
      endpoint_url: "http://127.0.0.1:1234/v1",
      default_model: "local-model",
      api_format: "openai_compat",
      env_var: "",
    },
    custom: {
      provider_id: "custom",
      name: "自定义端点",
      endpoint_url: "https://",
      default_model: "",
      api_format: "openai_compat",
      env_var: "CUSTOM_API_KEY",
    },
  };

  let editingProviderId = null;
  let candidateFetchedModels = [];
  let enabledDraftModels = new Set();
  let suggestedEndpointUrl = "";

  function ensureVaultState() {
    if (!(state.vaultProviders instanceof Set)) {
      state.vaultProviders = new Set();
    }
    if (typeof state.vaultSupported !== "boolean") {
      state.vaultSupported = true;
    }
  }

  function makeProfileId(providerId, endpointUrl, defaultModel) {
    return `${String(providerId || "custom").trim()}|${String(endpointUrl || "").trim()}|${String(defaultModel || "").trim()}`.toLowerCase();
  }

  function makeProviderKey(providerId, endpointUrl) {
    const pid = String(providerId || "custom").trim().toLowerCase();
    const url = String(endpointUrl || "").trim().replace(/\/+$/, "").toLowerCase();
    return `${pid}|${url}`;
  }

  function normalizeModelList(rawList, defaultModel) {
    const seen = new Set();
    const out = [];
    const pushOne = (m) => {
      const clean = String(m || "").trim();
      if (!clean || seen.has(clean)) return;
      seen.add(clean);
      out.push(clean);
    };
    if (defaultModel) pushOne(defaultModel);
    if (Array.isArray(rawList)) {
      for (const item of rawList) pushOne(item);
    }
    return out.slice(0, 200);
  }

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
    } catch {
      // Ignore storage quota errors.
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

  function deleteProvider(providerKey) {
    const next = loadProviders().filter((p) => p.id !== providerKey);
    saveProviders(next);
    if (state.inMemoryProfileKeys instanceof Map) {
      state.inMemoryProfileKeys.delete(providerKey);
    }
    if (editingProviderId === providerKey) {
      editingProviderId = null;
    }
    renderProviderSidebar();
    renderModelProfilesList();
    syncTierRoutingDatalist();
  }

  function rememberLastActiveModel(provider, model) {
    if (!provider || !model) return;
    try {
      localStorage.setItem(
        LAST_ACTIVE_STORAGE_KEY,
        JSON.stringify({
          provider_key: provider.id,
          provider_id: provider.provider_id,
          api_format: provider.api_format,
          endpoint_url: provider.endpoint_url,
          default_model: model,
          storage_mode: provider.storage_mode,
          api_key_env: provider.storage_mode === "local_safe" ? provider.api_key_env : "",
          updated_at: Date.now(),
        })
      );
    } catch {
      // Ignore storage errors.
    }
  }

  function readLastActiveModel() {
    try {
      const raw = localStorage.getItem(LAST_ACTIVE_STORAGE_KEY);
      if (!raw) return null;
      const parsed = JSON.parse(raw);
      if (!parsed || !parsed.provider_id || !parsed.endpoint_url || !parsed.default_model) {
        return null;
      }
      return parsed;
    } catch {
      return null;
    }
  }

  function isLocalNoAuthEndpoint(endpointUrl, providerId) {
    const p = String(providerId || "").toLowerCase();
    const u = String(endpointUrl || "").toLowerCase();
    return (
      p === "ollama" ||
      p === "lmstudio" ||
      u.includes("127.0.0.1:11434") ||
      u.includes("localhost:11434") ||
      u.includes("127.0.0.1:1234") ||
      u.includes("localhost:1234") ||
      u.includes("127.0.0.1:8000") ||
      u.includes("localhost:8000") ||
      u.includes("127.0.0.1:8080") ||
      u.includes("localhost:8080")
    );
  }

  function gatewayNeedsAuth(gw) {
    if (!gw || !gw.configured) return false;
    if (gw.has_auth) return false;
    if (state.allowUnauthenticatedGateway) return false;
    return !isLocalNoAuthEndpoint(gw.endpoint_url, gw.provider_id);
  }

  function normalizeVaultKeyId(raw) {
    return String(raw || "").trim().replace(/\s+/g, "-") || "custom";
  }

  function hasVaultKeyForProvider(providerId) {
    ensureVaultState();
    const raw = String(providerId || "").trim();
    if (!raw) return false;
    return state.vaultProviders.has(raw) || state.vaultProviders.has(normalizeVaultKeyId(raw));
  }

  function lookupRamKey(providerId, endpointUrl, model) {
    if (!(state.inMemoryProfileKeys instanceof Map)) return "";
    if (model) {
      const byProfile = state.inMemoryProfileKeys.get(
        makeProfileId(providerId, endpointUrl, model)
      );
      if (byProfile) return byProfile;
    }
    return state.inMemoryProfileKeys.get(makeProviderKey(providerId, endpointUrl)) || "";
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

  function fillGatewayFormFromProvider(prov) {
    if (!prov) return;
    editingProviderId = prov.id;
    if ($("gw-profile-name")) $("gw-profile-name").value = prov.name || "";
    if ($("gw-api-format")) $("gw-api-format").value = prov.api_format || "openai_compat";
    if ($("gw-provider-id")) $("gw-provider-id").value = prov.provider_id || "";
    if ($("gw-endpoint-url")) $("gw-endpoint-url").value = prov.endpoint_url || "";
    if ($("gw-model")) $("gw-model").value = prov.default_model || "";
    if ($("gw-api-key-env")) $("gw-api-key-env").value = prov.api_key_env || "";
    if ($("gw-api-key")) $("gw-api-key").value = "";

    const effectiveMode =
      prov.storage_mode === "vault" || hasVaultKeyForProvider(prov.provider_id)
        ? "vault"
        : prov.storage_mode === "local_safe"
          ? "local_safe"
          : "memory";
    if ($("gw-storage-vault") && effectiveMode === "vault" && state.vaultSupported) {
      $("gw-storage-vault").checked = true;
    } else if ($("gw-storage-local") && effectiveMode === "local_safe") {
      $("gw-storage-local").checked = true;
    } else if ($("gw-storage-memory")) {
      $("gw-storage-memory").checked = true;
    }

    candidateFetchedModels = normalizeModelList(prov.models, prov.default_model);
    enabledDraftModels = new Set(candidateFetchedModels);
    ensureAdvancedModelProfileFields();
    const profKey = `${String(prov.provider_id || "").trim()}|${String(prov.default_model || "").trim()}`.toLowerCase();
    const prof = loadModelProfilesMap()[profKey] || {};
    if ($("gw-reasoning-effort")) $("gw-reasoning-effort").value = prof.reasoning_effort || "";
    if ($("gw-context-window")) $("gw-context-window").value = prof.context_window_tokens ? String(prof.context_window_tokens) : "";
    if ($("gw-extra-headers")) {
      const hdrs = prof.extra_headers && typeof prof.extra_headers === "object" ? prof.extra_headers : {};
      $("gw-extra-headers").value = Object.entries(hdrs).map(([k, v]) => `${k}: ${v}`).join("\n");
    }
    setEndpointFixSuggestion("");
    syncGatewayStorageUi();
    syncVaultKeyHint();
    renderFetchedModelsBox();
    renderProviderSidebar();
  }

  function resetGatewayFormForNewProvider() {
    editingProviderId = null;
    if ($("gw-profile-name")) $("gw-profile-name").value = "";
    if ($("gw-provider-id")) $("gw-provider-id").value = "";
    if ($("gw-endpoint-url")) $("gw-endpoint-url").value = "";
    if ($("gw-model")) $("gw-model").value = "";
    if ($("gw-api-key")) $("gw-api-key").value = "";
    if ($("gw-api-key-env")) $("gw-api-key-env").value = "";
    ensureAdvancedModelProfileFields();
    if ($("gw-reasoning-effort")) $("gw-reasoning-effort").value = "";
    if ($("gw-context-window")) $("gw-context-window").value = "";
    if ($("gw-extra-headers")) $("gw-extra-headers").value = "";
    candidateFetchedModels = [];
    enabledDraftModels = new Set();
    setEndpointFixSuggestion("");
    setGatewayTestStatus("", "");
    syncVaultKeyHint();
    renderFetchedModelsBox();
    renderProviderSidebar();
    if ($("gw-endpoint-url")) $("gw-endpoint-url").focus();
  }

  function renderProviderSidebar() {
    const list = $("gw-provider-list");
    if (!list) return;
    const providers = loadProviders();
    list.replaceChildren();
    if (!providers.length) {
      list.appendChild(
        el("div", { className: "empty-hint", text: "暂无服务商，点击右侧预设快速添加。" })
      );
      return;
    }
    const activeGw = state.gateway;
    const activeKey =
      activeGw && activeGw.configured
        ? makeProviderKey(activeGw.provider_id, activeGw.endpoint_url)
        : "";

    for (const prov of providers) {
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

      const pickBtn = el(
        "button",
        {
          type: "button",
          className: `gw-provider-item${isSelected ? " is-selected" : ""}${isActive ? " is-active" : ""}`,
        },
        [
          el("span", { className: `gw-provider-dot${isActive ? " is-ok" : ""}` }),
          el("div", { className: "gw-provider-meta" }, [
            el("span", { className: "gw-provider-name truncate", text: prov.name }),
            el("span", {
              className: "gw-provider-sub truncate",
              text: `${prov.models.length || 1} 模型 · ${keyBadge}`,
            }),
          ]),
        ]
      );
      pickBtn.addEventListener("click", () => {
        setGatewayTestStatus("", "");
        fillGatewayFormFromProvider(prov);
      });

      const delBtn = el("button", {
        type: "button",
        className: "icon-btn icon-btn-xs gw-provider-del",
        text: "×",
        title: `移除服务商 ${prov.name}`,
        "aria-label": `移除服务商 ${prov.name}`,
      });
      delBtn.addEventListener("click", (e) => {
        e.stopPropagation();
        deleteProvider(prov.id);
      });

      list.appendChild(el("div", { className: "gw-provider-row" }, [pickBtn, delBtn]));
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
      state.gatewayReachable = true;
      state.gatewayAuthError = false;
      state.allowUnauthenticatedGateway = false;
      state.gatewayBannerDismissed = false;
      await refreshGatewayStatus();
      showToast(`已切换模型：${profile.provider_id} · ${profile.default_model}`);
    } catch (err) {
      const prov = loadProviders().find(
        (p) => p.id === makeProviderKey(profile.provider_id, profile.endpoint_url)
      );
      if (prov) fillGatewayFormFromProvider(prov);
      if ($("gw-model")) $("gw-model").value = profile.default_model || "";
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

  function syncTierRoutingDatalist() {
    const dl = $("gw-enabled-models-datalist");
    if (!dl) return;
    const seen = new Set();
    const providers = loadProviders();
    dl.replaceChildren();
    for (const prov of providers) {
      for (const modelId of prov.models) {
        if (!modelId || seen.has(modelId)) continue;
        seen.add(modelId);
        dl.appendChild(el("option", { value: modelId, text: `${prov.name} · ${modelId}` }));
      }
    }
  }

  async function loadTierRoutingInputs() {
    syncTierRoutingDatalist();
    try {
      const cfgResp = await API.getConfig();
      const tiers = (cfgResp && cfgResp.config && cfgResp.config.model_tiers) || {};
      if ($("gw-tier-planner")) $("gw-tier-planner").value = tiers.planner || "";
      if ($("gw-tier-executor")) $("gw-tier-executor").value = tiers.executor || "";
      if ($("gw-tier-fast")) $("gw-tier-fast").value = tiers.fast || "";
      if ($("gw-tier-fallback")) $("gw-tier-fallback").value = tiers.fallback || "";
    } catch {
      // Ignore transient config read error.
    }
  }

  async function saveTierRoutingConfig() {
    const btn = $("btn-gw-save-tiers");
    if (btn) btn.disabled = true;
    try {
      let baseCfg = {
        version: 1,
        sandbox_profile: "workspace_standard",
      };
      try {
        const currentCfg = await API.getConfig();
        if (currentCfg && currentCfg.config) baseCfg = { ...currentCfg.config };
      } catch {
        // Fallback to default wrapper.
      }
      const nextTiers = {};
      const readVal = (id) => ($(id) ? $(id).value.trim() : "");
      const planner = readVal("gw-tier-planner");
      const executor = readVal("gw-tier-executor");
      const fast = readVal("gw-tier-fast");
      const fallback = readVal("gw-tier-fallback");
      if (planner) nextTiers.planner = planner;
      if (executor) nextTiers.executor = executor;
      if (fast) nextTiers.fast = fast;
      if (fallback) nextTiers.fallback = fallback;
      baseCfg.model_tiers = nextTiers;
      await API.saveUserConfig(baseCfg);
      if (typeof UI.refreshModelTier === "function") {
        await UI.refreshModelTier();
      }
      showToast("已保存 4 档模型路由配置");
    } catch (err) {
      showToast(`保存分层路由失败：${err.message}`, true);
    } finally {
      if (btn) btn.disabled = false;
    }
  }

  async function scanLocalModelsIntoBar(manual) {
    const bar = $("gw-local-discover-bar");
    const scanBtn = $("btn-gw-scan-local");
    if (!bar) return;
    if (scanBtn) scanBtn.disabled = true;
    try {
      const resp = await API.discoverLocalModels();
      const found = Array.isArray(resp && resp.discovered) ? resp.discovered : [];
      bar.replaceChildren();
      if (!found.length) {
        bar.classList.add("is-hidden");
        if (manual) showToast("未在本机检测到 Ollama / LM Studio / vLLM 服务");
        return;
      }
      bar.classList.remove("is-hidden");
      bar.appendChild(
        el("span", { className: "gw-local-discover-label", text: "发现本地服务：" })
      );
      for (const svc of found) {
        const count = Array.isArray(svc.models) ? svc.models.length : 0;
        const btn = el("button", {
          type: "button",
          className: "btn btn-secondary btn-xs",
          text: `一键导入 ${svc.label} (${count} 模型)`,
          title: `${svc.endpoint_url} · ${svc.latency_ms}ms`,
        });
        btn.addEventListener("click", () => importDiscoveredLocalService(svc));
        bar.appendChild(btn);
      }
    } catch (err) {
      if (manual) showToast(`扫描本地模型失败：${err.message}`, true);
    } finally {
      if (scanBtn) scanBtn.disabled = false;
    }
  }

  async function importDiscoveredLocalService(svc) {
    const models = Array.isArray(svc.models) && svc.models.length ? svc.models : ["local-model"];
    const defaultModel = models[0];
    const prov = upsertProvider(
      {
        id: makeProviderKey(svc.provider_id, svc.endpoint_url),
        name: svc.label || svc.provider_id,
        provider_id: svc.provider_id,
        api_format: svc.api_format || "openai_compat",
        endpoint_url: svc.endpoint_url,
        default_model: defaultModel,
        models,
        storage_mode: "memory",
        api_key_env: "",
      },
      ""
    );
    fillGatewayFormFromProvider(prov);
    try {
      await API.activateDesktopGateway({
        provider_id: prov.provider_id,
        api_format: prov.api_format,
        endpoint_url: prov.endpoint_url,
        default_model: defaultModel,
        api_key: null,
        api_key_env: null,
        save_to_vault: false,
        use_vault: false,
      });
      rememberLastActiveModel(prov, defaultModel);
      state.gatewayReachable = true;
      state.gatewayAuthError = false;
      state.allowUnauthenticatedGateway = false;
      state.gatewayBannerDismissed = false;
      await refreshGatewayStatus();
      syncTierRoutingDatalist();
      setGatewayTestStatus("ok", `已导入并连接 ${svc.label}（${models.length} 个模型）`);
      showToast(`已导入 ${svc.label}，当前模型：${defaultModel}`);
    } catch (err) {
      setGatewayTestStatus("warn", `已载入 ${svc.label}，但激活失败：${err.message}`);
    }
  }

  async function runGatewayProbe(opts) {
    const endpoint = $("gw-endpoint-url").value.trim();
    if (!endpoint) {
      setGatewayTestStatus("warn", "请先填写接口地址后再测试连通性或拉取模型。");
      $("gw-endpoint-url").focus();
      return null;
    }
    const btn = opts && opts.isFetch ? $("btn-gw-fetch-models") : $("btn-gw-test");
    if (btn) btn.disabled = true;
    setEndpointFixSuggestion("");
    setGatewayTestStatus(
      "",
      opts && opts.isFetch ? "正在拉取可用模型列表…" : "正在探测端点连通性…"
    );
    try {
      const apiKey = $("gw-api-key").value.trim();
      const apiKeyEnv = $("gw-api-key-env") ? $("gw-api-key-env").value.trim() : "";
      const providerId = $("gw-provider-id").value.trim() || "custom";
      const useVault = !apiKey && hasVaultKeyForProvider(providerId);
      const res = await API.testDesktopGateway({
        api_format: $("gw-api-format").value,
        provider_id: providerId,
        endpoint_url: endpoint,
        default_model: $("gw-model").value.trim() || "default",
        api_key: apiKey || null,
        api_key_env: apiKeyEnv || null,
        use_vault: useVault,
        vault_key_id: normalizeVaultKeyId(providerId),
      });
      if (res && Array.isArray(res.models) && res.models.length > 0) {
        candidateFetchedModels = normalizeModelList(
          res.models.concat(candidateFetchedModels),
          $("gw-model").value.trim()
        );
        if (enabledDraftModels.size === 0) {
          const cur = $("gw-model").value.trim();
          if (cur && candidateFetchedModels.includes(cur)) {
            enabledDraftModels.add(cur);
          } else {
            enabledDraftModels.add(res.models[0]);
            if (!cur && $("gw-model")) $("gw-model").value = res.models[0];
          }
        }
        renderFetchedModelsBox();
      }
      if (res && res.suggested_endpoint) {
        setEndpointFixSuggestion(res.suggested_endpoint);
      }
      if (res && res.ok) {
        setGatewayTestStatus("ok", res.message || "连接成功");
      } else if (res && res.reachable) {
        setGatewayTestStatus("warn", res.message || "端点可达，请检查参数");
      } else {
        setGatewayTestStatus("err", (res && res.message) || "无法连接到端点");
      }
      return res;
    } catch (err) {
      setGatewayTestStatus("err", `探测失败：${err.message}`);
      return null;
    } finally {
      if (btn) btn.disabled = false;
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

  function openGatewayDialog(opts) {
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
    if (state.gateway && state.gateway.configured) {
      const existingProv = loadProviders().find(
        (p) => p.id === makeProviderKey(state.gateway.provider_id, state.gateway.endpoint_url)
      );
      if (existingProv && !editingProviderId) {
        fillGatewayFormFromProvider(existingProv);
      } else {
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

  async function autoRestoreGatewayIfPossible() {
    await refreshVaultStatus();
    if (state.gateway && state.gateway.configured && !gatewayNeedsAuth(state.gateway)) {
      return;
    }
    const last = readLastActiveModel();
    if (!last) return;
    const canUseVault = hasVaultKeyForProvider(last.provider_id);
    const noAuth = isLocalNoAuthEndpoint(last.endpoint_url, last.provider_id);
    if (!canUseVault && !noAuth) return;
    try {
      const res = await API.activateDesktopGateway({
        provider_id: last.provider_id,
        api_format: last.api_format || "openai_compat",
        endpoint_url: last.endpoint_url,
        default_model: last.default_model,
        api_key: null,
        api_key_env: last.api_key_env || null,
        save_to_vault: false,
        use_vault: canUseVault,
        vault_key_id: normalizeVaultKeyId(last.provider_id),
      });
      if (res && res.ok) {
        state.gatewayReachable = true;
        state.gatewayAuthError = false;
        state.allowUnauthenticatedGateway = false;
        state.gatewayBannerDismissed = false;
        await refreshGatewayStatus();
      }
    } catch {
      // Silent fallback: user can reconfigure manually if endpoint/key changed.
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
      const res = await API.testDesktopGateway({
        api_format: gw.api_format || "openai_compat",
        provider_id: gw.provider_id || "custom",
        endpoint_url: gw.endpoint_url || "",
        default_model: gw.default_model || "default",
        api_key: null,
        api_key_env: gw.api_key_env || null,
        use_vault: hasVaultKeyForProvider(gw.provider_id),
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

    const providerIdInput = $("gw-provider-id");
    if (providerIdInput) {
      providerIdInput.addEventListener("input", () => syncVaultKeyHint());
    }

    const modelFilterInput = $("gw-model-filter");
    if (modelFilterInput) {
      modelFilterInput.addEventListener("input", () => renderFetchedModelsBox());
    }

    const modelInput = $("gw-model");
    if (modelInput) {
      modelInput.addEventListener("input", () => {
        const val = modelInput.value.trim();
        if (val) enabledDraftModels.add(val);
        renderFetchedModelsBox();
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
        candidateFetchedModels = preset.default_model ? [preset.default_model] : [];
        enabledDraftModels = new Set(candidateFetchedModels);
        setEndpointFixSuggestion("");
        setGatewayTestStatus("", "");
        syncVaultKeyHint();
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
      gwForm.addEventListener("submit", async (e) => {
        e.preventDefault();
        const saveBtn = $("btn-gw-save");
        if (saveBtn) saveBtn.disabled = true;
        try {
          const apiKey = $("gw-api-key").value.trim();
          const apiKeyEnv = $("gw-api-key-env") ? $("gw-api-key-env").value.trim() : "";
          const profileName = $("gw-profile-name") ? $("gw-profile-name").value.trim() : "";
          const isVault = Boolean($("gw-storage-vault") && $("gw-storage-vault").checked);
          const isLocalSafe = Boolean($("gw-storage-local") && $("gw-storage-local").checked);
          const providerId = $("gw-provider-id").value.trim();
          const endpointUrl = $("gw-endpoint-url").value.trim();
          const defaultModel = $("gw-model").value.trim();
          const apiFormat = $("gw-api-format").value;
          const hasVault = hasVaultKeyForProvider(providerId);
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
            api_key_env: isLocalSafe && apiKeyEnv ? apiKeyEnv : null,
            save_to_vault: isVault && Boolean(apiKey),
            use_vault: (isVault || hasVault) && !apiKey,
            vault_key_id: normalizeVaultKeyId(providerId),
          });
          if (res && Array.isArray(res.saved_providers)) {
            ensureVaultState();
            state.vaultProviders = new Set(res.saved_providers);
          }

          state.gatewayAuthError = false;
          state.allowUnauthenticatedGateway =
            !apiKey &&
            !(isLocalSafe && apiKeyEnv) &&
            !hasVaultKeyForProvider(providerId) &&
            !isLocalNoAuthEndpoint(endpointUrl, providerId);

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

          const finalModels = normalizeModelList(
            Array.from(enabledDraftModels),
            defaultModel
          );
          const storageMode = isVault ? "vault" : isLocalSafe ? "local_safe" : "memory";
          const savedProv = upsertProvider(
            {
              id: editingProviderId || makeProviderKey(providerId, endpointUrl),
              name: profileName || providerId,
              provider_id: providerId,
              api_format: apiFormat,
              endpoint_url: endpointUrl,
              default_model: defaultModel,
              models: finalModels,
              storage_mode: storageMode,
              api_key_env: isLocalSafe ? apiKeyEnv : "",
            },
            apiKey || ""
          );
          rememberLastActiveModel(savedProv, defaultModel);
          saveModelProfileLocal(providerId, defaultModel, {
            reasoning_effort: reasoningEffort || null,
            context_window_tokens: ctxTokens ? Math.floor(ctxTokens) : null,
            extra_headers: hdrParsed.headers || {},
          });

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
          syncVaultKeyHint();
          syncTierRoutingDatalist();
          await refreshGatewayStatus();
          const dlg = $("gateway-dialog");
          if (dlg && dlg.open) dlg.close();
          showToast(
            isVault && res && res.vault_saved
              ? `已通过系统加密保存并启用（${finalModels.length} 个模型）`
              : isLocalSafe
                ? "已启用并安全保存非密钥配置"
                : `已启用网关（${finalModels.length} 个模型）`
          );

          const pending = state.pendingFirstMessage;
          state.pendingFirstMessage = null;
          if (pending && state.gateway && state.gateway.configured) {
            const studioInput = $("studio-input");
            if (studioInput && studioInput.value.trim() === pending) {
              studioInput.value = "";
            }
            try {
              await UI.runLiveTurn(pending);
            } catch (turnErr) {
              if (
                !(
                  typeof UI.isDuplicateTurnFailure === "function" &&
                  UI.isDuplicateTurnFailure(state.activeSessionId, turnErr.message)
                )
              ) {
                if (typeof UI.recordTurnFailure === "function") {
                  UI.recordTurnFailure(state.activeSessionId, turnErr.message);
                }
                UI.appendFeed("error", "SUBMIT FAILED", turnErr.message);
                const toastMsg =
                  typeof UI.formatFailureToast === "function"
                    ? UI.formatFailureToast(turnErr.message)
                    : turnErr.message;
                showToast(toastMsg, true);
              }
            }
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
  }

  const FORBIDDEN_EXTRA_HEADERS = new Set([
    "authorization",
    "host",
    "content-length",
    "cookie",
    "transfer-encoding",
    "x-api-key",
    "x-goog-api-key",
  ]);
  const MODEL_PROFILE_STORAGE_KEY = "soma.modelProfiles.v1";

  function loadModelProfilesMap() {
    try {
      const raw = localStorage.getItem(MODEL_PROFILE_STORAGE_KEY);
      const parsed = raw ? JSON.parse(raw) : {};
      return parsed && typeof parsed === "object" && !Array.isArray(parsed) ? parsed : {};
    } catch {
      return {};
    }
  }

  function saveModelProfileLocal(providerId, modelId, profile) {
    const key = `${String(providerId || "").trim()}|${String(modelId || "").trim()}`.toLowerCase();
    if (!key || key === "|") return;
    const map = loadModelProfilesMap();
    map[key] = profile;
    try {
      localStorage.setItem(MODEL_PROFILE_STORAGE_KEY, JSON.stringify(map));
    } catch {}
  }

  function parseExtraHeadersText(raw) {
    const headers = {};
    const lines = String(raw || "").split(/\r?\n/);
    for (const line of lines) {
      const trimmed = line.trim();
      if (!trimmed) continue;
      const idx = trimmed.indexOf(":");
      if (idx <= 0) {
        return { error: `无效 Header 行（需要 Key: Value）：${trimmed}` };
      }
      const name = trimmed.slice(0, idx).trim();
      const val = trimmed.slice(idx + 1).trim();
      if (FORBIDDEN_EXTRA_HEADERS.has(name.toLowerCase())) {
        return { error: `禁止覆盖敏感 Header：${name}` };
      }
      if (!/^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/.test(name)) {
        return { error: `无效 Header 名称：${name}` };
      }
      headers[name] = val;
    }
    return { headers };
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
        step: "1024",
        placeholder: "例如：128000",
        "aria-label": "上下文窗口 Tokens",
      }),
      el("label", { className: "field-label", for: "gw-extra-headers", text: "自定义 Header（每行 Key: Value）" }),
      el("textarea", {
        id: "gw-extra-headers",
        className: "mono",
        rows: "3",
        placeholder: "X-Title: Axon Soma",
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
    GATEWAY_PRESETS,
    isLocalNoAuthEndpoint,
    gatewayNeedsAuth,
    loadSavedProfiles,
    loadProviders,
    renderModelProfilesList,
    renderProviderSidebar,
    switchToSavedProfile,
    setGatewayTestStatus,
    syncGatewayStorageUi,
    syncGatewayBanner,
    retryGatewayConnection,
    openGatewayDialog,
    autoRestoreGatewayIfPossible,
    copyDiagnosticsReport,
    refreshGatewayStatus,
    runOpenNativeTui,
    bindGatewayDrawerEvents,
    parseExtraHeadersText,
    ensureAdvancedModelProfileFields,
    loadModelProfilesMap,
    saveModelProfileLocal,
  });
})();
