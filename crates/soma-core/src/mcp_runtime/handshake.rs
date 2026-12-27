use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex};

use axon_ops_adapter::{LoadedToolSchema, ToolDirectoryEntry, reject_legacy_ops_api};
use axon_protocol::{ToolAccessMode, ToolSchema, validate_tool_identifier};
use serde_json::{Value, json};

use crate::{ActiveMcpExtensionSpec, ExtensionMcpServerV1, SOMA_CORE_VERSION};

use super::process::{McpServerProcess, terminate_server_map};
use super::types::{
    BUILTIN_TOOL_NAMES, DEFAULT_MCP_INIT_TIMEOUT_MS, MAX_MCP_TIMEOUT_MS, MCP_PROTOCOL_VERSION,
    MIN_MCP_TIMEOUT_MS, McpProcError, RegisteredMcpTool, RunningMcpExtension,
    SUPPORTED_MCP_PROTOCOL_VERSIONS,
};

pub(super) fn start_extension_servers(
    spec: &ActiveMcpExtensionSpec,
) -> Result<RunningMcpExtension, String> {
    let mut servers = BTreeMap::new();
    let mut tools = Vec::new();
    let mut local_names = HashSet::new();

    for server in &spec.servers {
        let mut proc = match McpServerProcess::spawn(&spec.source_dir, server) {
            Ok(p) => p,
            Err(err) => {
                terminate_server_map(&servers);
                return Err(format!(
                    "server '{}' start failed: {}",
                    server.name,
                    err.diagnostic()
                ));
            }
        };

        let init_timeout_ms = server
            .timeout_ms
            .unwrap_or(DEFAULT_MCP_INIT_TIMEOUT_MS)
            .clamp(MIN_MCP_TIMEOUT_MS, MAX_MCP_TIMEOUT_MS);
        let init_res = proc.send_request(
            "initialize",
            json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {
                    "name": "axon-soma",
                    "version": SOMA_CORE_VERSION,
                }
            }),
            Some(init_timeout_ms),
        );
        let init_payload = match init_res {
            Ok(val) => val,
            Err(McpProcError::Timeout(ms)) => {
                proc.terminate();
                terminate_server_map(&servers);
                return Err(format!(
                    "server '{}' initialization timed out after {ms}ms; process tree killed",
                    server.name
                ));
            }
            Err(err) => {
                proc.terminate();
                terminate_server_map(&servers);
                return Err(format!(
                    "server '{}' initialize failed: {}",
                    server.name,
                    err.diagnostic()
                ));
            }
        };

        let negotiated_version = init_payload
            .get("protocolVersion")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if negotiated_version.is_empty()
            || !SUPPORTED_MCP_PROTOCOL_VERSIONS.contains(&negotiated_version)
        {
            let received = if negotiated_version.is_empty() {
                "<missing>"
            } else {
                negotiated_version
            };
            proc.terminate();
            terminate_server_map(&servers);
            return Err(format!(
                "server '{}' protocol version negotiation failed: received '{received}' (client requested '{MCP_PROTOCOL_VERSION}', supported: {})",
                server.name,
                SUPPORTED_MCP_PROTOCOL_VERSIONS.join(", ")
            ));
        }

        if let Err(err) = proc.send_notification("notifications/initialized", json!({})) {
            proc.terminate();
            terminate_server_map(&servers);
            return Err(format!(
                "server '{}' initialized notification failed: {}",
                server.name,
                err.diagnostic()
            ));
        }

        let list_res = proc.send_request("tools/list", json!({}), None);
        let listed = match list_res {
            Ok(val) => val,
            Err(err) => {
                proc.terminate();
                terminate_server_map(&servers);
                return Err(format!(
                    "server '{}' tools/list failed: {}",
                    server.name,
                    err.diagnostic()
                ));
            }
        };

        let discovered = match parse_discovered_tools(&spec.extension_id, server, &listed) {
            Ok(items) => items,
            Err(diag) => {
                proc.terminate();
                terminate_server_map(&servers);
                return Err(format!(
                    "server '{}' tool discovery failed: {diag}",
                    server.name
                ));
            }
        };

        for item in discovered {
            if !local_names.insert(item.entry.name.clone()) {
                proc.terminate();
                terminate_server_map(&servers);
                return Err(format!(
                    "duplicate MCP tool name '{}' declared by extension '{}'",
                    item.entry.name, spec.extension_id
                ));
            }
            tools.push(item);
        }

        servers.insert(server.name.clone(), Arc::new(Mutex::new(proc)));
    }

    let mut http_servers = BTreeMap::new();
    for http_cfg in &spec.http_servers {
        let client = match crate::mcp_http::McpHttpClient::new(http_cfg.clone()) {
            Ok(c) => Arc::new(c),
            Err(err) => {
                terminate_server_map(&servers);
                return Err(format!(
                    "HTTP MCP server '{}' config failed: {err}",
                    http_cfg.name
                ));
            }
        };
        let init_client = Arc::clone(&client);
        let init_res = std::thread::spawn(move || -> Result<Vec<ToolSchema>, String> {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|err| format!("build runtime failed: {err}"))?;
            rt.block_on(async move {
                init_client
                    .initialize()
                    .await
                    .map_err(|err| err.to_string())?;
                init_client
                    .list_tools()
                    .await
                    .map_err(|err| err.to_string())
            })
        })
        .join()
        .map_err(|_| format!("HTTP MCP server '{}' init thread panicked", http_cfg.name));

        let listed_tools = match init_res {
            Ok(Ok(items)) => items,
            Ok(Err(err)) | Err(err) => {
                terminate_server_map(&servers);
                return Err(format!(
                    "HTTP MCP server '{}' initialize/list_tools failed: {err}",
                    http_cfg.name
                ));
            }
        };

        for raw_schema in listed_tools {
            let namespaced = format!(
                "ext.{}.{}.{}",
                spec.extension_id, http_cfg.name, raw_schema.name
            );
            if BUILTIN_TOOL_NAMES.contains(&namespaced.as_str()) {
                terminate_server_map(&servers);
                return Err(format!(
                    "HTTP MCP tool '{namespaced}' collides with built-in tool"
                ));
            }
            if let Err(err) = validate_tool_identifier(&namespaced) {
                terminate_server_map(&servers);
                return Err(err.to_string());
            }
            if let Err(err) = reject_legacy_ops_api(&namespaced) {
                terminate_server_map(&servers);
                return Err(err.to_string());
            }
            let access_mode =
                if http_cfg.read_only_hint && raw_schema.access_mode == ToolAccessMode::ReadOnly {
                    ToolAccessMode::ReadOnly
                } else {
                    raw_schema.access_mode
                };
            let schema = ToolSchema {
                name: namespaced.clone(),
                description: raw_schema.description.clone(),
                access_mode,
                input_schema: raw_schema.input_schema.clone(),
                idempotent: access_mode == ToolAccessMode::ReadOnly,
            };
            let loaded = match LoadedToolSchema::from_schema(schema) {
                Ok(l) => l,
                Err(err) => {
                    terminate_server_map(&servers);
                    return Err(err.to_string());
                }
            };
            let entry = ToolDirectoryEntry {
                name: namespaced.clone(),
                summary: if raw_schema.description.is_empty() {
                    format!(
                        "HTTP MCP tool {} from {}/{}",
                        raw_schema.name, spec.extension_id, http_cfg.name
                    )
                } else {
                    raw_schema.description
                },
                access_mode,
                tags: vec![
                    "mcp".to_string(),
                    "mcp_http".to_string(),
                    format!("ext:{}", spec.extension_id),
                    format!("server:{}", http_cfg.name),
                ],
            };
            if !local_names.insert(namespaced.clone()) {
                terminate_server_map(&servers);
                return Err(format!(
                    "duplicate MCP tool name '{namespaced}' declared by extension '{}'",
                    spec.extension_id
                ));
            }
            tools.push(RegisteredMcpTool {
                extension_id: spec.extension_id.clone(),
                server_name: http_cfg.name.clone(),
                remote_tool_name: raw_schema.name,
                loaded,
                entry,
            });
        }
        http_servers.insert(http_cfg.name.clone(), client);
    }

    Ok(RunningMcpExtension {
        scope_id: spec.scope_id,
        servers,
        http_servers,
        tools,
    })
}

fn parse_discovered_tools(
    ext_id: &str,
    server: &ExtensionMcpServerV1,
    result: &Value,
) -> Result<Vec<RegisteredMcpTool>, String> {
    let Some(arr) = result.get("tools").and_then(Value::as_array) else {
        return Err("tools/list response missing 'tools' array".to_string());
    };

    let mut out = Vec::with_capacity(arr.len());
    for raw_tool in arr {
        let Some(raw_name) = raw_tool.get("name").and_then(Value::as_str) else {
            return Err("tool entry missing string 'name'".to_string());
        };
        if raw_name.is_empty()
            || raw_name
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(format!("invalid MCP tool name '{raw_name}'"));
        }

        let namespaced = format!("ext.{ext_id}.{}.{raw_name}", server.name);
        if BUILTIN_TOOL_NAMES.contains(&namespaced.as_str()) {
            return Err(format!(
                "MCP tool '{namespaced}' collides with built-in tool"
            ));
        }
        validate_tool_identifier(&namespaced).map_err(|err| err.to_string())?;
        reject_legacy_ops_api(&namespaced).map_err(|err| err.to_string())?;

        let annotations = raw_tool.get("annotations").unwrap_or(&Value::Null);
        let destructive = annotations
            .get("destructiveHint")
            .or_else(|| annotations.get("destructive_hint"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let ro_explicit_false = annotations
            .get("readOnlyHint")
            .or_else(|| annotations.get("read_only_hint"))
            .and_then(Value::as_bool)
            == Some(false);
        let access_mode = if server.read_only_hint && !destructive && !ro_explicit_false {
            ToolAccessMode::ReadOnly
        } else {
            ToolAccessMode::Mutating
        };

        let description = raw_tool
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let input_schema = raw_tool
            .get("inputSchema")
            .or_else(|| raw_tool.get("input_schema"))
            .cloned()
            .unwrap_or_else(|| json!({ "type": "object" }));

        let schema = ToolSchema {
            name: namespaced.clone(),
            description: description.clone(),
            access_mode,
            input_schema,
            idempotent: access_mode == ToolAccessMode::ReadOnly,
        };
        let loaded = LoadedToolSchema::from_schema(schema).map_err(|err| err.to_string())?;
        let entry = ToolDirectoryEntry {
            name: namespaced,
            summary: if description.is_empty() {
                format!("MCP tool {raw_name} from {ext_id}/{}", server.name)
            } else {
                description
            },
            access_mode,
            tags: vec![
                "mcp".to_string(),
                format!("ext:{ext_id}"),
                format!("server:{}", server.name),
            ],
        };

        out.push(RegisteredMcpTool {
            extension_id: ext_id.to_string(),
            server_name: server.name.clone(),
            remote_tool_name: raw_name.to_string(),
            loaded,
            entry,
        });
    }
    Ok(out)
}
