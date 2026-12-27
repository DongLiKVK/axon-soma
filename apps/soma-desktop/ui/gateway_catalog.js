(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const LAST_ACTIVE_STORAGE_KEY = "soma.lastActiveModel.v1";
  const MODEL_PROFILE_STORAGE_KEY = "soma.modelProfiles.v1";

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

  const FORBIDDEN_EXTRA_HEADERS = new Set([
    "authorization",
    "host",
    "content-length",
    "cookie",
    "transfer-encoding",
    "x-api-key",
    "x-goog-api-key",
  ]);

  function ensureVaultState() {
    const state = UI.state;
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
    if (UI.state.allowUnauthenticatedGateway) return false;
    return !isLocalNoAuthEndpoint(gw.endpoint_url, gw.provider_id);
  }

  function normalizeVaultKeyId(raw) {
    return String(raw || "").trim().replace(/\s+/g, "-") || "custom";
  }

  function hasVaultKeyForProvider(providerId) {
    ensureVaultState();
    const raw = String(providerId || "").trim();
    if (!raw) return false;
    return UI.state.vaultProviders.has(raw) || UI.state.vaultProviders.has(normalizeVaultKeyId(raw));
  }

  function lookupRamKey(providerId, endpointUrl, model) {
    const ramMap = UI.state.inMemoryProfileKeys;
    if (!(ramMap instanceof Map)) return "";
    if (model) {
      const byProfile = ramMap.get(makeProfileId(providerId, endpointUrl, model));
      if (byProfile) return byProfile;
    }
    return ramMap.get(makeProviderKey(providerId, endpointUrl)) || "";
  }

  function syncTierRoutingDatalist() {
    const dl = UI.$("gw-enabled-models-datalist");
    if (!dl) return;
    const seen = new Set();
    const providers = typeof UI.loadProviders === "function" ? UI.loadProviders() : [];
    dl.replaceChildren();
    for (const prov of providers) {
      for (const modelId of prov.models) {
        if (!modelId || seen.has(modelId)) continue;
        seen.add(modelId);
        dl.appendChild(UI.el("option", { value: modelId, text: `${prov.name} · ${modelId}` }));
      }
    }
  }

  async function loadTierRoutingInputs() {
    syncTierRoutingDatalist();
    const $ = UI.$;
    try {
      const cfgResp = await UI.API.getConfig();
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
    const $ = UI.$;
    const btn = $("btn-gw-save-tiers");
    if (btn) btn.disabled = true;
    try {
      let baseCfg = {
        version: 1,
        sandbox_profile: "workspace_standard",
      };
      try {
        const currentCfg = await UI.API.getConfig();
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
      await UI.API.saveUserConfig(baseCfg);
      if (typeof UI.refreshModelTier === "function") {
        await UI.refreshModelTier();
      }
      UI.showToast("已保存 4 档模型路由配置");
    } catch (err) {
      UI.showToast(`保存分层路由失败：${err.message}`, true);
    } finally {
      if (btn) btn.disabled = false;
    }
  }

  async function scanLocalModelsIntoBar(manual) {
    const $ = UI.$;
    const bar = $("gw-local-discover-bar");
    const scanBtn = $("btn-gw-scan-local");
    if (!bar) return;
    if (scanBtn) scanBtn.disabled = true;
    try {
      const resp = await UI.API.discoverLocalModels();
      const found = Array.isArray(resp && resp.discovered) ? resp.discovered : [];
      bar.replaceChildren();
      if (!found.length) {
        bar.classList.add("is-hidden");
        if (manual) UI.showToast("未在本机检测到 Ollama / LM Studio / vLLM 服务");
        return;
      }
      bar.classList.remove("is-hidden");
      bar.appendChild(
        UI.el("span", { className: "gw-local-discover-label", text: "发现本地服务：" })
      );
      for (const svc of found) {
        const count = Array.isArray(svc.models) ? svc.models.length : 0;
        const btn = UI.el("button", {
          type: "button",
          className: "btn btn-secondary btn-xs",
          text: `一键导入 ${svc.label} (${count} 模型)`,
          title: `${svc.endpoint_url} · ${svc.latency_ms}ms`,
        });
        btn.addEventListener("click", () => importDiscoveredLocalService(svc));
        bar.appendChild(btn);
      }
    } catch (err) {
      if (manual) UI.showToast(`扫描本地模型失败：${err.message}`, true);
    } finally {
      if (scanBtn) scanBtn.disabled = false;
    }
  }

  async function importDiscoveredLocalService(svc) {
    const models = Array.isArray(svc.models) && svc.models.length ? svc.models : ["local-model"];
    const defaultModel = models[0];
    const prov = UI.upsertProvider(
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
    UI.fillGatewayFormFromProvider(prov);
    try {
      await UI.API.activateDesktopGateway({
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
      UI.state.gatewayReachable = true;
      UI.state.gatewayAuthError = false;
      UI.state.allowUnauthenticatedGateway = false;
      UI.state.gatewayBannerDismissed = false;
      await UI.refreshGatewayStatus();
      syncTierRoutingDatalist();
      UI.setGatewayTestStatus("ok", `已导入并连接 ${svc.label}（${models.length} 个模型）`);
      UI.showToast(`已导入 ${svc.label}，当前模型：${defaultModel}`);
    } catch (err) {
      UI.setGatewayTestStatus("warn", `已载入 ${svc.label}，但激活失败：${err.message}`);
    }
  }

  async function runGatewayProbe(opts) {
    const $ = UI.$;
    const endpoint = $("gw-endpoint-url").value.trim();
    if (!endpoint) {
      UI.setGatewayTestStatus("warn", "请先填写接口地址后再测试连通性或拉取模型。");
      $("gw-endpoint-url").focus();
      return null;
    }
    const btn = opts && opts.isFetch ? $("btn-gw-fetch-models") : $("btn-gw-test");
    if (btn) btn.disabled = true;
    UI.setEndpointFixSuggestion("");
    UI.setGatewayTestStatus(
      "",
      opts && opts.isFetch ? "正在拉取可用模型列表…" : "正在探测端点连通性…"
    );
    try {
      const apiKey = $("gw-api-key").value.trim();
      const apiKeyEnv = $("gw-api-key-env") ? $("gw-api-key-env").value.trim() : "";
      const providerId = $("gw-provider-id").value.trim() || "custom";
      const useVault = !apiKey && hasVaultKeyForProvider(providerId);
      const res = await UI.API.testDesktopGateway({
        api_format: $("gw-api-format").value,
        provider_id: providerId,
        endpoint_url: endpoint,
        default_model: $("gw-model").value.trim() || "default",
        api_key: apiKey || null,
        api_key_env: apiKeyEnv || null,
        use_vault: useVault,
        vault_key_id: normalizeVaultKeyId(providerId),
      });
      if (
        res &&
        Array.isArray(res.models) &&
        res.models.length > 0 &&
        typeof UI.mergeFetchedModels === "function"
      ) {
        UI.mergeFetchedModels(res.models);
      }
      if (res && res.suggested_endpoint) {
        UI.setEndpointFixSuggestion(res.suggested_endpoint);
      }
      if (res && res.ok) {
        UI.setGatewayTestStatus("ok", res.message || "连接成功");
      } else if (res && res.reachable) {
        UI.setGatewayTestStatus("warn", res.message || "端点可达，请检查参数");
      } else {
        UI.setGatewayTestStatus("err", (res && res.message) || "无法连接到端点");
      }
      return res;
    } catch (err) {
      UI.setGatewayTestStatus("err", `探测失败：${err.message}`);
      return null;
    } finally {
      if (btn) btn.disabled = false;
    }
  }

  async function autoRestoreGatewayIfPossible() {
    if (typeof UI.refreshVaultStatus === "function") {
      await UI.refreshVaultStatus();
    }
    const gw = UI.state.gateway;
    if (gw && gw.configured && !gatewayNeedsAuth(gw)) {
      return;
    }
    const last = readLastActiveModel();
    if (!last) return;
    const canUseVault = hasVaultKeyForProvider(last.provider_id);
    const noAuth = isLocalNoAuthEndpoint(last.endpoint_url, last.provider_id);
    if (!canUseVault && !noAuth) return;
    try {
      const res = await UI.API.activateDesktopGateway({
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
        UI.state.gatewayReachable = true;
        UI.state.gatewayAuthError = false;
        UI.state.allowUnauthenticatedGateway = false;
        UI.state.gatewayBannerDismissed = false;
        await UI.refreshGatewayStatus();
      }
    } catch {
      // Silent fallback: user can reconfigure manually if endpoint/key changed.
    }
  }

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
    } catch {
      // Ignore storage quota errors.
    }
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

  Object.assign(UI, {
    GATEWAY_PRESETS,
    ensureVaultState,
    makeProfileId,
    makeProviderKey,
    normalizeModelList,
    rememberLastActiveModel,
    readLastActiveModel,
    isLocalNoAuthEndpoint,
    gatewayNeedsAuth,
    normalizeVaultKeyId,
    hasVaultKeyForProvider,
    lookupRamKey,
    syncTierRoutingDatalist,
    loadTierRoutingInputs,
    saveTierRoutingConfig,
    scanLocalModelsIntoBar,
    importDiscoveredLocalService,
    runGatewayProbe,
    autoRestoreGatewayIfPossible,
    loadModelProfilesMap,
    saveModelProfileLocal,
    parseExtraHeadersText,
  });
})();
