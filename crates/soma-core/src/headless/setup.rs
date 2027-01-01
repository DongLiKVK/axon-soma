use std::path::Path;
use std::time::Instant;

use axon_budget::BudgetLimits;
use axon_gateway::ProviderAuth;
use axon_ops_adapter::PermissionMode;

use crate::config::load_effective_config_with_env;
use crate::{
    AxonEngineConfig, BridgeConfig, ConfigureGatewayRequest, CreateSessionRequest,
    DEFAULT_AXON_ENGINE_URL, GatewayApiFormat, SessionBridge, SomaError,
};

use super::telemetry::{
    build_error_report, empty_error_harness_tax, enforce_honest_provenance, make_event, now_ms,
    provenance_label,
};
use super::types::{
    EXIT_CONFIG_ERROR, EXIT_GATEWAY_ERROR, HeadlessRunArgs, HeadlessRunReport,
    PreparedHeadlessSession, ValidatedHeadlessInputs,
};
use super::validation::validate_worktree_name;

pub(super) fn prepare_headless_session<F>(
    args: &HeadlessRunArgs,
    inputs: ValidatedHeadlessInputs,
    user_config_path: Option<&Path>,
    env_lookup: &F,
    started: Instant,
) -> Result<PreparedHeadlessSession, Box<HeadlessRunReport>>
where
    F: Fn(&str) -> Option<String>,
{
    let ValidatedHeadlessInputs {
        session_id,
        fallback_model,
        cli_permission_mode,
        timeout_secs,
        json_schema,
        mut prompt,
    } = inputs;

    let resolved = match load_effective_config_with_env(
        args.workspace.as_deref(),
        user_config_path,
        env_lookup,
    ) {
        Ok(cfg) => cfg,
        Err(err) => {
            return Err(Box::new(build_error_report(
                EXIT_CONFIG_ERROR,
                session_id,
                fallback_model,
                cli_permission_mode
                    .unwrap_or(PermissionMode::SafeAuto)
                    .as_str()
                    .to_string(),
                format!("configuration error: {err}"),
                Vec::new(),
                empty_error_harness_tax(started.elapsed().as_millis() as u64, "none"),
            )));
        }
    };

    let permission_mode = cli_permission_mode
        .or(resolved.config.default_permission_mode)
        .unwrap_or(PermissionMode::SafeAuto);
    let permission_mode_str = permission_mode.as_str().to_string();

    let mut gateway_config = resolved.gateway_config.clone();
    if let Some(ref mut gw) = gateway_config {
        if let Some(model_override) = args
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            gw.default_model = model_override.to_string();
        }
        enforce_honest_provenance(gw, env_lookup);
    }

    let fallback_provenance = gateway_config.as_ref().map(|gw| gw.expected_provenance);
    let (model_id, provider_id) = match gateway_config.as_ref() {
        Some(gw) => (gw.default_model.clone(), gw.provider_id.clone()),
        None => (fallback_model, "none".to_string()),
    };

    let dry_run = if gateway_config.is_none() {
        if permission_mode == PermissionMode::PlanOnly {
            true
        } else {
            return Err(Box::new(build_error_report(
                EXIT_GATEWAY_ERROR,
                session_id,
                model_id,
                permission_mode_str,
                "no LLM gateway configured; set a provider API key or .soma/config.json, or use --permission-mode plan_only for dry-run planning".to_string(),
                Vec::new(),
                empty_error_harness_tax(started.elapsed().as_millis() as u64, "none"),
            )));
        }
    } else {
        false
    };
    let error_provenance_label = if dry_run {
        "plan_only"
    } else {
        fallback_provenance.map_or("none", provenance_label)
    };

    let created_worktree = if let Some(ref raw_wt_name) = args.worktree {
        let wt_name = match validate_worktree_name(raw_wt_name) {
            Ok(n) => n,
            Err(err) => {
                return Err(Box::new(build_error_report(
                    EXIT_CONFIG_ERROR,
                    session_id,
                    model_id,
                    permission_mode_str,
                    err,
                    Vec::new(),
                    empty_error_harness_tax(
                        started.elapsed().as_millis() as u64,
                        error_provenance_label,
                    ),
                )));
            }
        };
        let base_ws = args
            .workspace
            .clone()
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| args.data_dir.clone());
        let safe_dir = wt_name.replace('/', "__");
        let target_dir = args.data_dir.join("worktrees").join(safe_dir);
        let branch_name = format!("soma-ci/{wt_name}");
        match crate::create_isolated_git_worktree(&base_ws, &target_dir, &branch_name) {
            Ok(wt) => Some((wt_name, wt)),
            Err(err) => {
                return Err(Box::new(build_error_report(
                    EXIT_CONFIG_ERROR,
                    session_id,
                    model_id,
                    permission_mode_str,
                    err.to_string(),
                    Vec::new(),
                    empty_error_harness_tax(
                        started.elapsed().as_millis() as u64,
                        error_provenance_label,
                    ),
                )));
            }
        }
    } else {
        None
    };

    let effective_workspace = created_worktree
        .as_ref()
        .map(|(_, wt)| wt.worktree_path.clone())
        .or_else(|| args.workspace.clone());

    let budget_limits = BudgetLimits {
        hard_cost_micros_limit: args
            .max_budget_usd
            .and_then(axon_budget::usd_to_micros_ceil),
        ..BudgetLimits::default()
    };

    let engine = if args.no_engine {
        None
    } else {
        Some(AxonEngineConfig {
            base_url: DEFAULT_AXON_ENGINE_URL.to_string(),
            mcp_token: env_lookup("AXON_MCP_TOKEN"),
            ..AxonEngineConfig::default()
        })
    };

    let bridge = match SessionBridge::open(BridgeConfig {
        data_dir: args.data_dir.clone(),
        workspace_root: effective_workspace,
        gateway: gateway_config.clone(),
        engine,
        budget_limits,
    }) {
        Ok(bridge) => bridge,
        Err(err) => {
            return Err(Box::new(build_error_report(
                EXIT_CONFIG_ERROR,
                session_id,
                model_id,
                permission_mode_str,
                format!("failed to open session bridge: {err}"),
                Vec::new(),
                empty_error_harness_tax(
                    started.elapsed().as_millis() as u64,
                    error_provenance_label,
                ),
            )));
        }
    };
    if args.no_engine {
        bridge.disable_daemon_sandbox();
    }

    let reasoning_effort = resolved
        .config
        .gateway
        .as_ref()
        .and_then(|g| g.reasoning_effort.clone());
    let thinking_budget_tokens = resolved
        .config
        .gateway
        .as_ref()
        .and_then(|g| g.thinking_budget_tokens);
    let api_format = resolved
        .gateway_api_format
        .unwrap_or(GatewayApiFormat::OpenaiCompat);
    if let Some(gw) = &gateway_config
        && (api_format != GatewayApiFormat::OpenaiCompat
            || reasoning_effort.is_some()
            || thinking_budget_tokens.is_some())
    {
        let api_key = match &gw.auth {
            ProviderAuth::Bearer(secret) => Some(secret.clone()),
            ProviderAuth::None => None,
        };
        if let Err(err) = bridge.configure_gateway(ConfigureGatewayRequest {
            clear: false,
            provider_id: Some(gw.provider_id.clone()),
            endpoint_url: Some(gw.endpoint_url.clone()),
            default_model: Some(gw.default_model.clone()),
            api_format,
            api_key,
            api_key_env: None,
            timeout_ms: Some(gw.timeout_ms),
            expected_provenance: Some(gw.expected_provenance),
            reasoning_effort,
            thinking_budget_tokens,
        }) {
            return Err(Box::new(build_error_report(
                EXIT_CONFIG_ERROR,
                session_id,
                model_id,
                permission_mode_str,
                format!("failed to configure gateway format: {err}"),
                Vec::new(),
                empty_error_harness_tax(
                    started.elapsed().as_millis() as u64,
                    error_provenance_label,
                ),
            )));
        }
    }

    let effective_max_rounds = args.max_rounds.or(resolved.config.max_auto_tool_rounds);
    if let Some(rounds) = effective_max_rounds {
        bridge.set_max_auto_tool_rounds(rounds);
    }
    bridge.set_tool_loading_mode(resolved.config.tool_loading_mode);

    // Apply --allowed-tools / --disallowed-tools strictly through WorkspacePermissionRules.
    let allowed_set: Vec<String> = args
        .allowed_tools
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let disallowed_set: Vec<String> = args
        .disallowed_tools
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if !allowed_set.is_empty() || !disallowed_set.is_empty() {
        let mut rules = bridge.permission_rules();
        for t in &disallowed_set {
            if !rules.deny_tools.iter().any(|d| d == t) {
                rules.deny_tools.push(t.clone());
            }
        }
        if !allowed_set.is_empty()
            && let Ok(overview) = bridge.tools_overview()
        {
            for tool in overview.tools {
                if !allowed_set.iter().any(|a| a == &tool.name)
                    && !rules.deny_tools.iter().any(|d| d == &tool.name)
                {
                    rules.deny_tools.push(tool.name);
                }
            }
        }
        bridge.apply_runtime_permission_rules(rules);
    }

    if let Some(ref schema) = json_schema
        && !dry_run
    {
        let schema_str = serde_json::to_string(schema).unwrap_or_default();
        prompt.push_str(&format!(
            "\n\nRespond with ONLY valid JSON matching this JSON Schema:\n{schema_str}"
        ));
    }

    let create_res = bridge.create_session(CreateSessionRequest {
        session_id: session_id.clone(),
        model_id: model_id.clone(),
        provider_id,
        timestamp_ms: now_ms(),
    });
    match create_res {
        Ok(_) => {}
        Err(SomaError::SessionAlreadyExists(_)) => {
            if let Err(err) = bridge.resume_session(&session_id) {
                return Err(Box::new(build_error_report(
                    EXIT_CONFIG_ERROR,
                    session_id,
                    model_id,
                    permission_mode_str,
                    format!("failed to resume existing session: {err}"),
                    Vec::new(),
                    empty_error_harness_tax(
                        started.elapsed().as_millis() as u64,
                        error_provenance_label,
                    ),
                )));
            }
        }
        Err(err) => {
            return Err(Box::new(build_error_report(
                EXIT_CONFIG_ERROR,
                session_id,
                model_id,
                permission_mode_str,
                format!("failed to create session: {err}"),
                Vec::new(),
                empty_error_harness_tax(
                    started.elapsed().as_millis() as u64,
                    error_provenance_label,
                ),
            )));
        }
    }

    if let Err(err) = bridge.set_runtime_permission_mode(&session_id, permission_mode) {
        return Err(Box::new(build_error_report(
            EXIT_CONFIG_ERROR,
            session_id,
            model_id,
            permission_mode_str,
            format!("failed to set permission mode: {err}"),
            Vec::new(),
            empty_error_harness_tax(started.elapsed().as_millis() as u64, error_provenance_label),
        )));
    }

    let baseline_usage_calls = bridge
        .usage_calls(&session_id)
        .map(|u| u.calls.len())
        .unwrap_or(0);
    let prompt_bytes = prompt.len();
    let events = vec![make_event(
        &session_id,
        "turn_start",
        serde_json::json!({
            "dry_run": dry_run,
            "model_id": model_id,
            "permission_mode": permission_mode_str,
            "prompt_bytes": prompt_bytes,
        }),
    )];

    Ok(PreparedHeadlessSession {
        bridge,
        session_id,
        model_id,
        permission_mode_str,
        dry_run,
        fallback_provenance,
        effective_max_rounds,
        allowed_set,
        created_worktree,
        prompt,
        prompt_bytes,
        baseline_usage_calls,
        events,
        json_schema,
        timeout_secs,
        max_budget_usd: args.max_budget_usd,
    })
}
