(() => {
  "use strict";

  const UI = (window.SomaUI = window.SomaUI || {});
  const LAST_ACTIVE_STORAGE_KEY = "soma.lastActiveModel.v1";
  const MODEL_PROFILE_STORAGE_KEY = "soma.modelProfiles.v1";
  const PROBED_CTX_STORAGE_KEY = "soma.probedContextWindows.v1";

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
  const LOCAL_NO_AUTH_PORTS = new Set(["11434", "1234", "8000", "8080"]);
  const LOCAL_NO_AUTH_HOSTS = new Set(["127.0.0.1", "localhost", "::1", "[::1]"]);

  let probeSeq = 0;
  let probeActiveTest = 0;
  let probeActiveFetch = 0;

  function ensureVaultState() {
    const state = UI.state;
    if (!(state.vaultProviders instanceof Set)) {
      state.vaultProviders = new Set();
    }
    if (typeof state.vaultSupported !== "boolean") {
      state.vaultSupported = true;
    }
  }

  function normalizeEndpointUrl(endpointUrl) {
    const raw = String(endpointUrl || "").trim();
    if (!raw) return "";
    try {
      const parsed = new URL(raw);
      const origin = `${parsed.protocol.toLowerCase()}//${parsed.host.toLowerCase()}`;
      const path = parsed.pathname.replace(/\/+$/, "");
      return `${origin}${path}${parsed.search}${parsed.hash}`;
    } catch {
      const match = raw.match(/^([a-zA-Z][a-zA-Z0-9+.-]*:\/\/)([^/?#]+)(.*)$/);
      if (match) {
        return `${match[1].toLowerCase()}${match[2].toLowerCase()}${match[3].replace(/\/+$/, "")}`;
      }
      return raw.replace(/\/+$/, "");
    }
  }

  function makeProfileId(providerId, endpointUrl, defaultModel) {
    const pid = String(providerId || "custom").trim().toLowerCase();
    const url = normalizeEndpointUrl(endpointUrl);
    const model = String(defaultModel || "").trim();
    return `${pid}|${url}|${model}`;
  }

  function makeProviderKey(providerId, endpointUrl) {
    const pid = String(providerId || "custom").trim().toLowerCase();
    const url = normalizeEndpointUrl(endpointUrl);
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
    const p = String(providerId || "").trim().toLowerCase();
    if (p === "ollama" || p === "lmstudio") return true;
    const raw = String(endpointUrl || "").trim();
    if (!raw) return false;
    try {
      const parsed = new URL(raw);
      if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return false;
      const host = parsed.hostname.toLowerCase();
      return LOCAL_NO_AUTH_HOSTS.has(host) && LOCAL_NO_AUTH_PORTS.has(parsed.port);
    } catch {
      return false;
    }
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
      const currentCfg = await UI.API.getConfig();
      if (!currentCfg || !currentCfg.config || typeof currentCfg.config !== "object") {
        throw new Error("未能读取当前用户配置，已取消保存以防止覆盖现有设置");
      }
      const baseCfg = { ...currentCfg.config };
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
      const res = await UI.API.activateDesktopGateway({
        provider_id: prov.provider_id,
        api_format: prov.api_format,
        endpoint_url: prov.endpoint_url,
        default_model: defaultModel,
        api_key: null,
        api_key_env: null,
        save_to_vault: false,
        use_vault: false,
      });
      if (!res || res.ok === false) {
        throw new Error((res && (res.message || res.error)) || "本地服务激活返回失败");
      }
      rememberLastActiveModel(prov, defaultModel);
      UI.state.gatewayReachable = true;
      UI.state.gatewayAuthError = false;
      UI.state.allowUnauthenticatedGateway = false;
      UI.state.gatewayBannerDismissed = false;
      await UI.refreshGatewayStatus();
      if (typeof UI.refreshContextMeter === "function" && UI.state.activeSessionId) {
        void UI.refreshContextMeter(UI.state.activeSessionId);
      }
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
    const seq = ++probeSeq;
    const isFetch = Boolean(opts && opts.isFetch);
    const btn = isFetch ? $("btn-gw-fetch-models") : $("btn-gw-test");
    if (isFetch) {
      probeActiveFetch += 1;
    } else {
      probeActiveTest += 1;
    }
    if (btn) btn.disabled = true;
    UI.setEndpointFixSuggestion("");
    UI.setGatewayTestStatus(
      "",
      isFetch ? "正在拉取可用模型列表…" : "正在探测端点连通性…"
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
      if (seq !== probeSeq) return null;
      if (
        res &&
        res.model_context_windows &&
        typeof res.model_context_windows === "object" &&
        !Array.isArray(res.model_context_windows)
      ) {
        saveProbedContextWindows(providerId, res.model_context_windows, endpoint);
      }
      if (
        res &&
        Array.isArray(res.models) &&
        res.models.length > 0 &&
        typeof UI.mergeFetchedModels === "function"
      ) {
        UI.mergeFetchedModels(res.models, res.model_context_windows);
      } else if (typeof UI.updateContextWindowPlaceholder === "function") {
        UI.updateContextWindowPlaceholder();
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
      if (seq !== probeSeq) return null;
      UI.setGatewayTestStatus("err", `探测失败：${err.message}`);
      return null;
    } finally {
      if (isFetch) {
        probeActiveFetch = Math.max(0, probeActiveFetch - 1);
        if (btn && probeActiveFetch === 0) btn.disabled = false;
      } else {
        probeActiveTest = Math.max(0, probeActiveTest - 1);
        if (btn && probeActiveTest === 0) btn.disabled = false;
      }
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
    const hasEnvKey = Boolean(last.api_key_env && String(last.api_key_env).trim());
    const canUseVault =
      hasVaultKeyForProvider(last.provider_id) &&
      last.storage_mode !== "memory";
    const noAuth = isLocalNoAuthEndpoint(last.endpoint_url, last.provider_id);
    if (!canUseVault && !noAuth && !hasEnvKey) return;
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
        if (typeof UI.refreshContextMeter === "function" && UI.state.activeSessionId) {
          void UI.refreshContextMeter(UI.state.activeSessionId);
        }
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

  function loadProbedContextWindowsMap() {
    try {
      const raw = localStorage.getItem(PROBED_CTX_STORAGE_KEY);
      const parsed = raw ? JSON.parse(raw) : {};
      return parsed && typeof parsed === "object" && !Array.isArray(parsed) ? parsed : {};
    } catch {
      return {};
    }
  }

  function saveProbedContextWindows(providerId, windowsMap, endpointUrl) {
    const pid = String(providerId || "").trim().toLowerCase();
    const normEndpoint = normalizeEndpointUrl(endpointUrl);
    if (!pid || !windowsMap || typeof windowsMap !== "object") return;
    const map = loadProbedContextWindowsMap();
    let changed = false;
    for (const [modelId, rawVal] of Object.entries(windowsMap)) {
      const mid = String(modelId || "").trim();
      const tokens = Math.floor(Number(rawVal));
      if (!mid || !Number.isFinite(tokens) || tokens < 1024) continue;
      const key = normEndpoint ? `${normEndpoint}|${pid}|${mid}` : `${pid}|${mid.toLowerCase()}`;
      if (map[key] !== tokens) {
        map[key] = tokens;
        changed = true;
      }
    }
    if (!changed) return;
    try {
      localStorage.setItem(PROBED_CTX_STORAGE_KEY, JSON.stringify(map));
    } catch {
      // Ignore storage quota errors.
    }
  }

  function lookupProbedContextWindow(providerId, modelId, endpointUrl) {
    const pid = String(providerId || "").trim().toLowerCase();
    const mid = String(modelId || "").trim();
    if (!pid || !mid) return null;
    const map = loadProbedContextWindowsMap();
    const normEndpoint = normalizeEndpointUrl(endpointUrl);
    if (normEndpoint) {
      const scopedVal = Number(map[`${normEndpoint}|${pid}|${mid}`]);
      if (Number.isFinite(scopedVal) && scopedVal >= 1024) return Math.floor(scopedVal);
    }
    const legacyVal = Number(map[`${pid}|${mid.toLowerCase()}`]);
    return Number.isFinite(legacyVal) && legacyVal >= 1024 ? Math.floor(legacyVal) : null;
  }

  function hasNonEmptyProfileFields(profile) {
    if (!profile || typeof profile !== "object") return false;
    if (profile.reasoning_effort) return true;
    if (Number(profile.context_window_tokens) > 0) return true;
    if (profile.proxy_url && String(profile.proxy_url).trim()) return true;
    const hdrs = profile.extra_headers;
    return Boolean(hdrs && typeof hdrs === "object" && Object.keys(hdrs).length > 0);
  }

  function upsertModelProfileInArray(list, providerId, modelId, profile) {
    const pid = String(providerId || "").trim();
    const mid = String(modelId || "").trim();
    const arr = Array.isArray(list) ? list.slice() : [];
    if (!pid || !mid) return arr;

    const pidLow = pid.toLowerCase();
    const midLow = mid.toLowerCase();
    const idx = arr.findIndex(
      (item) =>
        item &&
        String(item.provider_id || "").trim().toLowerCase() === pidLow &&
        String(item.model_id || "").trim().toLowerCase() === midLow
    );
    const existing = idx >= 0 ? arr[idx] : null;
    const existingProxy =
      existing && typeof existing.proxy_url === "string" && existing.proxy_url.trim()
        ? existing.proxy_url.trim()
        : null;
    const incomingProxy =
      profile && typeof profile.proxy_url === "string" && profile.proxy_url.trim()
        ? profile.proxy_url.trim()
        : null;
    const proxyUrl =
      profile && profile.proxy_url !== undefined ? incomingProxy : existingProxy;
    const rawCtx = Number(profile && profile.context_window_tokens);
    const ctxVal = Number.isFinite(rawCtx) && rawCtx >= 1 ? Math.floor(rawCtx) : null;
    const effort =
      profile && typeof profile.reasoning_effort === "string" && profile.reasoning_effort.trim()
        ? profile.reasoning_effort.trim()
        : null;
    const extraHeaders =
      profile && profile.extra_headers && typeof profile.extra_headers === "object"
        ? profile.extra_headers
        : {};
    const entry = {
      provider_id: pid,
      model_id: mid,
      reasoning_effort: effort,
      context_window_tokens: ctxVal,
      extra_headers: extraHeaders,
    };
    if (proxyUrl) {
      entry.proxy_url = proxyUrl;
    }

    if (!hasNonEmptyProfileFields(entry)) {
      if (idx >= 0) arr.splice(idx, 1);
    } else if (idx >= 0) {
      arr[idx] = entry;
    } else {
      arr.push(entry);
    }
    return arr;
  }

  async function syncModelProfileToBackend(providerId, modelId, profile, gatewayOverride) {
    if (!UI.API || typeof UI.API.saveUserConfig !== "function") return null;
    if (typeof UI.API.getConfig !== "function") {
      throw new Error("无法读取当前用户配置，已中止同步模型画像");
    }
    const currentCfg = await UI.API.getConfig();
    if (!currentCfg || !currentCfg.config || typeof currentCfg.config !== "object") {
      throw new Error("未能读取当前用户配置，已中止同步模型画像以防止覆盖现有设置");
    }
    const baseCfg = { ...currentCfg.config };
    baseCfg.model_profiles = upsertModelProfileInArray(
      baseCfg.model_profiles,
      providerId,
      modelId,
      profile
    );
    if (gatewayOverride) {
      baseCfg.gateway = gatewayOverride;
    }
    return UI.API.saveUserConfig(baseCfg);
  }

  async function syncLocalProfilesToBackendOnStartup() {
    if (
      !UI.API ||
      typeof UI.API.getConfig !== "function" ||
      typeof UI.API.saveUserConfig !== "function"
    ) {
      return false;
    }
    const localMap = loadModelProfilesMap();
    const entries = Object.entries(localMap);
    if (!entries.length) return false;
    let baseCfg = null;
    try {
      const currentCfg = await UI.API.getConfig();
      baseCfg = currentCfg && currentCfg.config ? { ...currentCfg.config } : null;
    } catch {
      return false;
    }
    if (!baseCfg) return false;

    const existingList = Array.isArray(baseCfg.model_profiles)
      ? baseCfg.model_profiles.slice()
      : [];
    const existingKeys = new Set(
      existingList
        .filter((p) => p && p.provider_id && p.model_id)
        .map(
          (p) =>
            `${String(p.provider_id).trim()}|${String(p.model_id).trim()}`.toLowerCase()
        )
    );
    let nextList = existingList;
    let changed = false;
    for (const [key, prof] of entries) {
      if (!hasNonEmptyProfileFields(prof)) continue;
      const sep = key.indexOf("|");
      if (sep <= 0 || sep >= key.length - 1) continue;
      const normKey = key.toLowerCase();
      if (existingKeys.has(normKey)) continue;
      const pid = key.slice(0, sep).trim();
      const mid = key.slice(sep + 1).trim();
      if (!pid || !mid) continue;
      nextList = upsertModelProfileInArray(nextList, pid, mid, prof);
      existingKeys.add(normKey);
      changed = true;
    }
    if (!changed) return false;
    baseCfg.model_profiles = nextList;
    try {
      await UI.API.saveUserConfig(baseCfg);
      return true;
    } catch {
      return false;
    }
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
    lookupProbedContextWindow,
    syncModelProfileToBackend,
    syncLocalProfilesToBackendOnStartup,
    parseExtraHeadersText,
  });
})();
