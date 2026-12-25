//! Pure-Rust, pluggable operations adapter (`axon-ops-adapter`) for Axon.
//!
//! Defines sync capability/execution traits, legacy API rejection, JSON-RPC
//! transport contracts, deterministic mock/disabled providers, and runtime
//! provider hot-swapping so external ops backends (`dsh-ops`) stay replaceable.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fmt;
use std::sync::Arc;

use axon_protocol::{ExecDecision, ProtocolVersion, ToolAccessMode, ToolCallRequest, ToolSchema};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

/// Canonical ops-adapter wire protocol version.
pub const OPS_PROTOCOL_VERSION: &str = "1.0.0";
/// Pinned upstream `dsh-ops` semantic version.
pub const PINNED_DSH_OPS_VERSION: &str = "0.5.11";
/// Pinned upstream `dsh-ops` commit hash.
pub const PINNED_DSH_OPS_COMMIT: &str = "cf918fdebcc257ce77e09c0170d4c78740a92540";

/// Errors returned by `axon-ops-adapter` traits and contracts.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum OpsError {
    #[error("forbidden legacy ops API: '{0}'")]
    LegacyApiForbidden(String),
    #[error("incompatible ops protocol: expected {expected}, got {actual}")]
    IncompatibleProtocol { expected: String, actual: String },
    #[error("pinned dsh-ops version mismatch: expected {expected}, got {actual}")]
    PinnedVersionMismatch { expected: String, actual: String },
    #[error("execution policy denied tool '{tool}': {reason}")]
    PolicyDenied { tool: String, reason: String },
    #[error("ops provider is disabled")]
    ProviderDisabled,
    #[error("result handle not found: '{0}'")]
    ResultNotFound(String),
    #[error("unknown tool: '{0}'")]
    UnknownTool(String),
    #[error("invalid batch request: {0}")]
    InvalidBatch(String),
}

/// Rejects forbidden legacy ops APIs: `FastCtx` (case-insensitive), `background`, and `ops_job_*`.
pub fn reject_legacy_ops_api(name: &str) -> Result<(), OpsError> {
    let lower = name.trim().to_ascii_lowercase();
    let compact: String = lower.chars().filter(|c| *c != '_' && *c != '-').collect();
    if compact == "fastctx"
        || lower.contains("fastctx")
        || lower.contains("fast_ctx")
        || lower == "background"
        || lower.starts_with("ops_job_")
    {
        return Err(OpsError::LegacyApiForbidden(name.to_string()));
    }
    Ok(())
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn floor_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Compact directory listing entry (intentionally omits full JSON schema).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolDirectoryEntry {
    pub name: String,
    pub summary: String,
    pub access_mode: ToolAccessMode,
    #[serde(default)]
    pub tags: Vec<String>,
}

/// Canonical tool schema bundled with its SHA-256 content digest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LoadedToolSchema {
    pub schema: ToolSchema,
    pub schema_sha256: String,
}

impl LoadedToolSchema {
    /// Creates a [`LoadedToolSchema`] after validating against legacy APIs.
    pub fn from_schema(schema: ToolSchema) -> Result<Self, OpsError> {
        reject_legacy_ops_api(&schema.name)?;
        let raw = serde_json::to_vec(&schema)
            .map_err(|e| OpsError::InvalidBatch(format!("schema serialization failed: {e}")))?;
        Ok(Self {
            schema,
            schema_sha256: sha256_hex(&raw),
        })
    }
}

/// Content-addressed handle for offloaded tool results.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ResultHandle {
    pub id: String,
    pub byte_len: usize,
    pub sha256: String,
}

/// Single call item within a [`BatchRequest`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BatchCallItem {
    pub call: ToolCallRequest,
    #[serde(default)]
    pub depends_on: Vec<String>,
}

/// Batch execution request with dependency ordering, concurrency cap, and offload budget.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BatchRequest {
    pub batch_id: String,
    pub calls: Vec<BatchCallItem>,
    pub max_concurrency: usize,
    pub inline_byte_budget: usize,
}

/// Execution status of a single call inside a batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BatchCallStatus {
    Succeeded,
    Denied,
    PromptRequired,
    SkippedDependency,
    Failed,
}

/// Structured per-call outcome inside a [`BatchOutcome`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchCallOutcome {
    pub call_id: String,
    pub tool_name: String,
    pub status: BatchCallStatus,
    pub decision: ExecDecision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inline_output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offloaded_result: Option<ResultHandle>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Aggregate result of executing a [`BatchRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchOutcome {
    pub batch_id: String,
    pub execution_order: Vec<String>,
    pub effective_max_concurrency: usize,
    pub outcomes: Vec<BatchCallOutcome>,
}

/// Transport mode used to talk to an ops provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpsTransportKind {
    InProcessMock,
    Disabled,
    ExternalProcessStdio,
}

/// External stdio process specification for out-of-process ops providers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpsProcessSpec {
    pub executable: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub timeout_ms: u64,
}

/// JSON-RPC 2.0 request envelope for ops transports (validated against legacy APIs).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpsJsonRpcRequest {
    pub jsonrpc: String,
    pub id: serde_json::Value,
    pub method: String,
    pub params: serde_json::Value,
}

impl OpsJsonRpcRequest {
    /// Constructs and validates a JSON-RPC 2.0 request against forbidden legacy APIs.
    pub fn new(
        id: serde_json::Value,
        method: impl Into<String>,
        params: serde_json::Value,
    ) -> Result<Self, OpsError> {
        let req = Self {
            jsonrpc: "2.0".to_string(),
            id,
            method: method.into(),
            params,
        };
        req.validate()?;
        Ok(req)
    }

    /// Validates `method` and any nested `tool_name` parameter against legacy APIs.
    pub fn validate(&self) -> Result<(), OpsError> {
        reject_legacy_ops_api(&self.method)?;
        if let Some(tool) = self.params.get("tool_name").and_then(|v| v.as_str()) {
            reject_legacy_ops_api(tool)?;
        }
        Ok(())
    }
}

/// JSON-RPC 2.0 error object.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpsJsonRpcError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
}

/// JSON-RPC 2.0 response envelope for ops transports.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpsJsonRpcResponse {
    pub jsonrpc: String,
    pub id: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<OpsJsonRpcError>,
}

/// Capability report returned by [`CapabilityProbe::probe_capabilities`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpsCapabilities {
    pub provider_name: String,
    pub transport: OpsTransportKind,
    pub protocol_version: ProtocolVersion,
    pub dsh_ops_version: String,
    pub dsh_ops_commit: String,
    pub supports_batch: bool,
    pub supports_result_offload: bool,
    pub max_concurrency: usize,
}

/// Compatibility verification report against the pinned `dsh-ops` contract.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedCompatibilityReport {
    pub compatible: bool,
    pub negotiated_protocol: ProtocolVersion,
    pub expected_version: String,
    pub observed_version: String,
    pub expected_commit: String,
    pub observed_commit: String,
}

/// 1. Compact tool directory discovery without loading full schemas.
pub trait ToolDirectory: Send + Sync {
    fn list_directory(&self) -> Result<Vec<ToolDirectoryEntry>, OpsError>;
    fn search_tools(&self, query: &str) -> Result<Vec<ToolDirectoryEntry>, OpsError>;
}

/// 2. On-demand canonical schema loader with SHA-256 digests.
pub trait SchemaLoader: Send + Sync {
    fn load_schemas(&self, names: &[String]) -> Result<Vec<LoadedToolSchema>, OpsError>;
}

/// 3. Dependency-ordered, policy-checked batch tool executor.
pub trait BatchExecutor: Send + Sync {
    fn execute_batch(
        &self,
        req: BatchRequest,
        policy: &dyn ExecutorPolicy,
    ) -> Result<BatchOutcome, OpsError>;
}

/// 4. Out-of-band result store for offloading large tool outputs.
pub trait ResultStore: Send + Sync {
    fn put(&self, payload: String) -> Result<ResultHandle, OpsError>;
    fn read_range(
        &self,
        handle: &ResultHandle,
        offset: usize,
        limit: usize,
    ) -> Result<String, OpsError>;
    fn preview(&self, handle: &ResultHandle, max_bytes: usize) -> Result<String, OpsError>;
}

/// 5. Provider capability and pinned-version compatibility probe.
pub trait CapabilityProbe: Send + Sync {
    fn probe_capabilities(&self) -> Result<OpsCapabilities, OpsError>;
    fn verify_pinned_compatibility(&self) -> Result<PinnedCompatibilityReport, OpsError>;
}

/// 6. Execution policy evaluated before every tool invocation.
pub trait ExecutorPolicy: Send + Sync {
    fn evaluate(&self, call: &ToolCallRequest) -> ExecDecision;
}

/// Combined pluggable ops provider supertrait registered in [`OpsProviderRegistry`].
pub trait OpsProvider:
    ToolDirectory
    + SchemaLoader
    + BatchExecutor
    + ResultStore
    + CapabilityProbe
    + ExecutorPolicy
    + fmt::Debug
    + Send
    + Sync
{
}

impl<T> OpsProvider for T where
    T: ToolDirectory
        + SchemaLoader
        + BatchExecutor
        + ResultStore
        + CapabilityProbe
        + ExecutorPolicy
        + fmt::Debug
        + Send
        + Sync
{
}

/// Rule-based implementation of [`ExecutorPolicy`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleBasedExecutorPolicy {
    pub deny_tools: BTreeSet<String>,
    pub allow_tools: BTreeSet<String>,
    pub prompt_on_mutating: bool,
}

impl Default for RuleBasedExecutorPolicy {
    fn default() -> Self {
        Self {
            deny_tools: BTreeSet::new(),
            allow_tools: BTreeSet::new(),
            prompt_on_mutating: true,
        }
    }
}

impl ExecutorPolicy for RuleBasedExecutorPolicy {
    fn evaluate(&self, call: &ToolCallRequest) -> ExecDecision {
        if let Err(err) = reject_legacy_ops_api(&call.tool_name) {
            return ExecDecision::Deny {
                reason: err.to_string(),
            };
        }
        if self.deny_tools.contains(&call.tool_name) {
            return ExecDecision::Deny {
                reason: format!("tool '{}' is denied by policy", call.tool_name),
            };
        }
        if self.allow_tools.contains(&call.tool_name) {
            return ExecDecision::Allow {
                reason: format!("tool '{}' is explicitly allowed", call.tool_name),
            };
        }
        match call.access_mode {
            ToolAccessMode::ReadOnly => ExecDecision::Allow {
                reason: "read-only tool allowed by default".to_string(),
            },
            ToolAccessMode::Mutating if self.prompt_on_mutating => ExecDecision::PromptUser {
                reason: "mutating tool requires user confirmation".to_string(),
                summary: format!("{}({})", call.tool_name, call.arguments),
            },
            ToolAccessMode::Mutating => ExecDecision::Allow {
                reason: "mutating tool allowed by policy".to_string(),
            },
        }
    }
}

#[derive(Debug, Clone)]
struct MockToolEntry {
    entry: ToolDirectoryEntry,
    schema: LoadedToolSchema,
    output_template: String,
}

/// Deterministic in-process mock provider implementing all 6 traits.
#[derive(Debug)]
pub struct MockOpsProvider {
    provider_name: String,
    protocol_version: ProtocolVersion,
    dsh_ops_version: String,
    dsh_ops_commit: String,
    max_concurrency: usize,
    policy: RuleBasedExecutorPolicy,
    tools: RwLock<BTreeMap<String, MockToolEntry>>,
    store: RwLock<HashMap<String, String>>,
}

impl Default for MockOpsProvider {
    fn default() -> Self {
        Self::new("mock-ops")
    }
}

impl MockOpsProvider {
    /// Creates a deterministic mock provider pinned to [`PINNED_DSH_OPS_VERSION`].
    #[must_use]
    pub fn new(provider_name: impl Into<String>) -> Self {
        Self {
            provider_name: provider_name.into(),
            protocol_version: ProtocolVersion::CURRENT,
            dsh_ops_version: PINNED_DSH_OPS_VERSION.to_string(),
            dsh_ops_commit: PINNED_DSH_OPS_COMMIT.to_string(),
            max_concurrency: 4,
            policy: RuleBasedExecutorPolicy::default(),
            tools: RwLock::new(BTreeMap::new()),
            store: RwLock::new(HashMap::new()),
        }
    }

    /// Overrides the advertised protocol/version/commit (useful for compatibility testing).
    #[must_use]
    pub fn with_version_info(
        mut self,
        protocol_version: ProtocolVersion,
        dsh_ops_version: impl Into<String>,
        dsh_ops_commit: impl Into<String>,
    ) -> Self {
        self.protocol_version = protocol_version;
        self.dsh_ops_version = dsh_ops_version.into();
        self.dsh_ops_commit = dsh_ops_commit.into();
        self
    }

    /// Registers a mock tool with deterministic output. Rejects forbidden legacy names.
    pub fn register_tool(
        &self,
        schema: ToolSchema,
        tags: Vec<String>,
        output_template: impl Into<String>,
    ) -> Result<(), OpsError> {
        let loaded = LoadedToolSchema::from_schema(schema.clone())?;
        let entry = ToolDirectoryEntry {
            name: schema.name.clone(),
            summary: schema.description,
            access_mode: schema.access_mode,
            tags,
        };
        self.tools.write().insert(
            entry.name.clone(),
            MockToolEntry {
                entry,
                schema: loaded,
                output_template: output_template.into(),
            },
        );
        Ok(())
    }
}

impl ToolDirectory for MockOpsProvider {
    fn list_directory(&self) -> Result<Vec<ToolDirectoryEntry>, OpsError> {
        Ok(self
            .tools
            .read()
            .values()
            .map(|t| t.entry.clone())
            .collect())
    }

    fn search_tools(&self, query: &str) -> Result<Vec<ToolDirectoryEntry>, OpsError> {
        let q = query.trim().to_ascii_lowercase();
        Ok(self
            .tools
            .read()
            .values()
            .filter(|t| {
                q.is_empty()
                    || t.entry.name.to_ascii_lowercase().contains(&q)
                    || t.entry.summary.to_ascii_lowercase().contains(&q)
                    || t.entry
                        .tags
                        .iter()
                        .any(|tag| tag.to_ascii_lowercase().contains(&q))
            })
            .map(|t| t.entry.clone())
            .collect())
    }
}

impl SchemaLoader for MockOpsProvider {
    fn load_schemas(&self, names: &[String]) -> Result<Vec<LoadedToolSchema>, OpsError> {
        let tools = self.tools.read();
        let mut out = Vec::with_capacity(names.len());
        for name in names {
            reject_legacy_ops_api(name)?;
            let item = tools
                .get(name)
                .ok_or_else(|| OpsError::UnknownTool(name.clone()))?;
            out.push(item.schema.clone());
        }
        Ok(out)
    }
}

impl ResultStore for MockOpsProvider {
    fn put(&self, payload: String) -> Result<ResultHandle, OpsError> {
        let sha256 = sha256_hex(payload.as_bytes());
        let id = format!("res_{}", &sha256[..16]);
        let byte_len = payload.len();
        self.store.write().insert(id.clone(), payload);
        Ok(ResultHandle {
            id,
            byte_len,
            sha256,
        })
    }

    fn read_range(
        &self,
        handle: &ResultHandle,
        offset: usize,
        limit: usize,
    ) -> Result<String, OpsError> {
        let store = self.store.read();
        let payload = store
            .get(&handle.id)
            .ok_or_else(|| OpsError::ResultNotFound(handle.id.clone()))?;
        if offset >= payload.len() || limit == 0 {
            return Ok(String::new());
        }
        let start = floor_char_boundary(payload, offset);
        let end = floor_char_boundary(payload, offset.saturating_add(limit));
        Ok(payload[start..end].to_string())
    }

    fn preview(&self, handle: &ResultHandle, max_bytes: usize) -> Result<String, OpsError> {
        self.read_range(handle, 0, max_bytes)
    }
}

impl BatchExecutor for MockOpsProvider {
    fn execute_batch(
        &self,
        req: BatchRequest,
        policy: &dyn ExecutorPolicy,
    ) -> Result<BatchOutcome, OpsError> {
        if req.max_concurrency == 0 {
            return Err(OpsError::InvalidBatch(
                "max_concurrency must be >= 1".to_string(),
            ));
        }

        let mut by_id: HashMap<&str, usize> = HashMap::with_capacity(req.calls.len());
        for (idx, item) in req.calls.iter().enumerate() {
            reject_legacy_ops_api(&item.call.tool_name)?;
            if by_id.insert(item.call.call_id.as_str(), idx).is_some() {
                return Err(OpsError::InvalidBatch(format!(
                    "duplicate call_id '{}'",
                    item.call.call_id
                )));
            }
        }

        let mut indegree = vec![0usize; req.calls.len()];
        let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); req.calls.len()];
        for (idx, item) in req.calls.iter().enumerate() {
            for dep in &item.depends_on {
                let &dep_idx = by_id.get(dep.as_str()).ok_or_else(|| {
                    OpsError::InvalidBatch(format!(
                        "call '{}' depends on unknown call '{dep}'",
                        item.call.call_id
                    ))
                })?;
                indegree[idx] += 1;
                dependents[dep_idx].push(idx);
            }
        }

        let mut ready: VecDeque<usize> = indegree
            .iter()
            .enumerate()
            .filter_map(|(i, &deg)| (deg == 0).then_some(i))
            .collect();
        let mut order = Vec::with_capacity(req.calls.len());
        while let Some(idx) = ready.pop_front() {
            order.push(idx);
            for &next in &dependents[idx] {
                indegree[next] -= 1;
                if indegree[next] == 0 {
                    ready.push_back(next);
                }
            }
        }
        if order.len() != req.calls.len() {
            return Err(OpsError::InvalidBatch(
                "cyclic dependency detected in batch".to_string(),
            ));
        }

        let mut succeeded: HashMap<String, bool> = HashMap::with_capacity(req.calls.len());
        let mut execution_order = Vec::with_capacity(req.calls.len());
        let mut outcomes = Vec::with_capacity(req.calls.len());

        for idx in order {
            let item = &req.calls[idx];
            execution_order.push(item.call.call_id.clone());
            let dep_failed = item
                .depends_on
                .iter()
                .any(|d| !succeeded.get(d).copied().unwrap_or(false));
            if dep_failed {
                succeeded.insert(item.call.call_id.clone(), false);
                outcomes.push(BatchCallOutcome {
                    call_id: item.call.call_id.clone(),
                    tool_name: item.call.tool_name.clone(),
                    status: BatchCallStatus::SkippedDependency,
                    decision: ExecDecision::Deny {
                        reason: "upstream dependency did not succeed".to_string(),
                    },
                    inline_output: None,
                    offloaded_result: None,
                    error: Some("skipped due to failed dependency".to_string()),
                });
                continue;
            }

            let decision = policy.evaluate(&item.call);
            match &decision {
                ExecDecision::Deny { reason } => {
                    succeeded.insert(item.call.call_id.clone(), false);
                    outcomes.push(BatchCallOutcome {
                        call_id: item.call.call_id.clone(),
                        tool_name: item.call.tool_name.clone(),
                        status: BatchCallStatus::Denied,
                        decision: decision.clone(),
                        inline_output: None,
                        offloaded_result: None,
                        error: Some(reason.clone()),
                    });
                }
                ExecDecision::PromptUser { reason, .. } => {
                    succeeded.insert(item.call.call_id.clone(), false);
                    outcomes.push(BatchCallOutcome {
                        call_id: item.call.call_id.clone(),
                        tool_name: item.call.tool_name.clone(),
                        status: BatchCallStatus::PromptRequired,
                        decision: decision.clone(),
                        inline_output: None,
                        offloaded_result: None,
                        error: Some(reason.clone()),
                    });
                }
                ExecDecision::Allow { .. } => {
                    let output = {
                        let tools = self.tools.read();
                        tools
                            .get(&item.call.tool_name)
                            .map(|t| t.output_template.clone())
                    };
                    let Some(payload) = output else {
                        succeeded.insert(item.call.call_id.clone(), false);
                        outcomes.push(BatchCallOutcome {
                            call_id: item.call.call_id.clone(),
                            tool_name: item.call.tool_name.clone(),
                            status: BatchCallStatus::Failed,
                            decision,
                            inline_output: None,
                            offloaded_result: None,
                            error: Some(
                                OpsError::UnknownTool(item.call.tool_name.clone()).to_string(),
                            ),
                        });
                        continue;
                    };

                    succeeded.insert(item.call.call_id.clone(), true);
                    let (inline_output, offloaded_result) =
                        if payload.len() > req.inline_byte_budget {
                            let handle = self.put(payload)?;
                            (None, Some(handle))
                        } else {
                            (Some(payload), None)
                        };
                    outcomes.push(BatchCallOutcome {
                        call_id: item.call.call_id.clone(),
                        tool_name: item.call.tool_name.clone(),
                        status: BatchCallStatus::Succeeded,
                        decision,
                        inline_output,
                        offloaded_result,
                        error: None,
                    });
                }
            }
        }

        Ok(BatchOutcome {
            batch_id: req.batch_id,
            execution_order,
            effective_max_concurrency: req.max_concurrency.min(self.max_concurrency),
            outcomes,
        })
    }
}

impl CapabilityProbe for MockOpsProvider {
    fn probe_capabilities(&self) -> Result<OpsCapabilities, OpsError> {
        Ok(OpsCapabilities {
            provider_name: self.provider_name.clone(),
            transport: OpsTransportKind::InProcessMock,
            protocol_version: self.protocol_version,
            dsh_ops_version: self.dsh_ops_version.clone(),
            dsh_ops_commit: self.dsh_ops_commit.clone(),
            supports_batch: true,
            supports_result_offload: true,
            max_concurrency: self.max_concurrency,
        })
    }

    fn verify_pinned_compatibility(&self) -> Result<PinnedCompatibilityReport, OpsError> {
        let expected_proto = ProtocolVersion::parse(OPS_PROTOCOL_VERSION).map_err(|_| {
            OpsError::IncompatibleProtocol {
                expected: OPS_PROTOCOL_VERSION.to_string(),
                actual: self.protocol_version.to_string(),
            }
        })?;
        let negotiated = ProtocolVersion::negotiate(expected_proto, self.protocol_version)
            .map_err(|_| OpsError::IncompatibleProtocol {
                expected: expected_proto.to_string(),
                actual: self.protocol_version.to_string(),
            })?;
        if self.dsh_ops_version != PINNED_DSH_OPS_VERSION
            || self.dsh_ops_commit != PINNED_DSH_OPS_COMMIT
        {
            return Err(OpsError::PinnedVersionMismatch {
                expected: format!("{PINNED_DSH_OPS_VERSION}@{PINNED_DSH_OPS_COMMIT}"),
                actual: format!("{}@{}", self.dsh_ops_version, self.dsh_ops_commit),
            });
        }
        Ok(PinnedCompatibilityReport {
            compatible: true,
            negotiated_protocol: negotiated,
            expected_version: PINNED_DSH_OPS_VERSION.to_string(),
            observed_version: self.dsh_ops_version.clone(),
            expected_commit: PINNED_DSH_OPS_COMMIT.to_string(),
            observed_commit: self.dsh_ops_commit.clone(),
        })
    }
}

impl ExecutorPolicy for MockOpsProvider {
    fn evaluate(&self, call: &ToolCallRequest) -> ExecDecision {
        self.policy.evaluate(call)
    }
}

/// Clean fallback provider used when external ops execution is disabled.
#[derive(Debug, Default, Clone, Copy)]
pub struct DisabledOpsProvider;

impl ToolDirectory for DisabledOpsProvider {
    fn list_directory(&self) -> Result<Vec<ToolDirectoryEntry>, OpsError> {
        Err(OpsError::ProviderDisabled)
    }
    fn search_tools(&self, _query: &str) -> Result<Vec<ToolDirectoryEntry>, OpsError> {
        Err(OpsError::ProviderDisabled)
    }
}

impl SchemaLoader for DisabledOpsProvider {
    fn load_schemas(&self, _names: &[String]) -> Result<Vec<LoadedToolSchema>, OpsError> {
        Err(OpsError::ProviderDisabled)
    }
}

impl BatchExecutor for DisabledOpsProvider {
    fn execute_batch(
        &self,
        _req: BatchRequest,
        _policy: &dyn ExecutorPolicy,
    ) -> Result<BatchOutcome, OpsError> {
        Err(OpsError::ProviderDisabled)
    }
}

impl ResultStore for DisabledOpsProvider {
    fn put(&self, _payload: String) -> Result<ResultHandle, OpsError> {
        Err(OpsError::ProviderDisabled)
    }
    fn read_range(
        &self,
        _handle: &ResultHandle,
        _offset: usize,
        _limit: usize,
    ) -> Result<String, OpsError> {
        Err(OpsError::ProviderDisabled)
    }
    fn preview(&self, _handle: &ResultHandle, _max_bytes: usize) -> Result<String, OpsError> {
        Err(OpsError::ProviderDisabled)
    }
}

impl CapabilityProbe for DisabledOpsProvider {
    fn probe_capabilities(&self) -> Result<OpsCapabilities, OpsError> {
        Ok(OpsCapabilities {
            provider_name: "disabled".to_string(),
            transport: OpsTransportKind::Disabled,
            protocol_version: ProtocolVersion::CURRENT,
            dsh_ops_version: "disabled".to_string(),
            dsh_ops_commit: "none".to_string(),
            supports_batch: false,
            supports_result_offload: false,
            max_concurrency: 0,
        })
    }
    fn verify_pinned_compatibility(&self) -> Result<PinnedCompatibilityReport, OpsError> {
        Err(OpsError::ProviderDisabled)
    }
}

impl ExecutorPolicy for DisabledOpsProvider {
    fn evaluate(&self, _call: &ToolCallRequest) -> ExecDecision {
        ExecDecision::Deny {
            reason: OpsError::ProviderDisabled.to_string(),
        }
    }
}

/// Runtime registry supporting provider registration and live hot-swapping.
#[derive(Debug)]
pub struct OpsProviderRegistry {
    providers: RwLock<BTreeMap<String, Arc<dyn OpsProvider>>>,
    active: RwLock<String>,
}

impl Default for OpsProviderRegistry {
    fn default() -> Self {
        Self::new("disabled", Arc::new(DisabledOpsProvider))
    }
}

impl OpsProviderRegistry {
    /// Creates a registry initialized with a default active provider.
    #[must_use]
    pub fn new(default_name: impl Into<String>, provider: Arc<dyn OpsProvider>) -> Self {
        let name = default_name.into();
        let mut map = BTreeMap::new();
        map.insert(name.clone(), provider);
        Self {
            providers: RwLock::new(map),
            active: RwLock::new(name),
        }
    }

    /// Registers or replaces a named provider at runtime.
    pub fn register(&self, name: impl Into<String>, provider: Arc<dyn OpsProvider>) {
        self.providers.write().insert(name.into(), provider);
    }

    /// Hot-swaps the active provider by registered name, returning the previous active name.
    pub fn hot_swap(&self, name: &str) -> Result<String, OpsError> {
        if !self.providers.read().contains_key(name) {
            return Err(OpsError::UnknownTool(format!("ops provider '{name}'")));
        }
        let mut active = self.active.write();
        let prev = std::mem::replace(&mut *active, name.to_string());
        Ok(prev)
    }

    /// Returns the currently active provider handle.
    #[must_use]
    pub fn active(&self) -> Arc<dyn OpsProvider> {
        let name = self.active.read().clone();
        self.providers
            .read()
            .get(&name)
            .cloned()
            .unwrap_or_else(|| Arc::new(DisabledOpsProvider))
    }

    /// Returns the active provider's registered name.
    #[must_use]
    pub fn active_name(&self) -> String {
        self.active.read().clone()
    }

    /// Lists all registered provider names in deterministic order.
    #[must_use]
    pub fn list_providers(&self) -> Vec<String> {
        self.providers.read().keys().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_schema(name: &str, mode: ToolAccessMode) -> ToolSchema {
        ToolSchema {
            name: name.to_string(),
            description: format!("tool {name}"),
            access_mode: mode,
            input_schema: json!({"type": "object"}),
            idempotent: mode == ToolAccessMode::ReadOnly,
        }
    }

    #[test]
    fn legacy_api_and_jsonrpc_rejection() {
        for bad in [
            "FastCtx",
            "fast_ctx",
            "background",
            "ops_job_run",
            "OPS_JOB_1",
        ] {
            assert!(matches!(
                reject_legacy_ops_api(bad),
                Err(OpsError::LegacyApiForbidden(_))
            ));
            assert!(OpsJsonRpcRequest::new(json!(1), bad, json!({})).is_err());
        }
        assert!(
            OpsJsonRpcRequest::new(json!(2), "tools.call", json!({"tool_name": "FastCtx"}))
                .is_err()
        );
        assert!(
            OpsJsonRpcRequest::new(json!(3), "tools.call", json!({"tool_name": "read_file"}))
                .is_ok()
        );
    }

    #[test]
    fn mock_provider_directory_schema_batch_offload_and_compat() {
        let mock = MockOpsProvider::new("mock-a");
        mock.register_tool(
            sample_schema("read_file", ToolAccessMode::ReadOnly),
            vec!["fs".to_string()],
            "0123456789abcdefghij",
        )
        .unwrap();
        mock.register_tool(
            sample_schema("write_file", ToolAccessMode::Mutating),
            vec!["fs".to_string()],
            "written",
        )
        .unwrap();

        assert_eq!(mock.list_directory().unwrap().len(), 2);
        assert_eq!(mock.search_tools("read").unwrap().len(), 1);
        let schemas = mock.load_schemas(&["read_file".to_string()]).unwrap();
        assert_eq!(schemas[0].schema_sha256.len(), 64);

        let batch = BatchRequest {
            batch_id: "b1".to_string(),
            max_concurrency: 2,
            inline_byte_budget: 10,
            calls: vec![
                BatchCallItem {
                    call: ToolCallRequest {
                        call_id: "c2".to_string(),
                        tool_name: "write_file".to_string(),
                        arguments: json!({}),
                        access_mode: ToolAccessMode::Mutating,
                        timeout_ms: None,
                    },
                    depends_on: vec!["c1".to_string()],
                },
                BatchCallItem {
                    call: ToolCallRequest {
                        call_id: "c1".to_string(),
                        tool_name: "read_file".to_string(),
                        arguments: json!({}),
                        access_mode: ToolAccessMode::ReadOnly,
                        timeout_ms: None,
                    },
                    depends_on: vec![],
                },
            ],
        };
        let outcome = mock
            .execute_batch(batch, &RuleBasedExecutorPolicy::default())
            .unwrap();
        assert_eq!(outcome.execution_order, vec!["c1", "c2"]);
        assert_eq!(outcome.outcomes[0].status, BatchCallStatus::Succeeded);
        let handle = outcome.outcomes[0].offloaded_result.as_ref().unwrap();
        assert_eq!(mock.preview(handle, 5).unwrap(), "01234");
        assert_eq!(mock.read_range(handle, 5, 5).unwrap(), "56789");
        assert_eq!(outcome.outcomes[1].status, BatchCallStatus::PromptRequired);

        let compat = mock.verify_pinned_compatibility().unwrap();
        assert!(compat.compatible);
        assert_eq!(compat.expected_commit, PINNED_DSH_OPS_COMMIT);

        let bad_mock = MockOpsProvider::new("bad").with_version_info(
            ProtocolVersion::new(2, 0, 0),
            "0.5.11",
            PINNED_DSH_OPS_COMMIT,
        );
        assert!(matches!(
            bad_mock.verify_pinned_compatibility(),
            Err(OpsError::IncompatibleProtocol { .. })
        ));
    }

    #[test]
    fn registry_hot_swap_and_disabled_fallback() {
        let reg = OpsProviderRegistry::default();
        assert_eq!(reg.active_name(), "disabled");
        assert!(matches!(
            reg.active().list_directory(),
            Err(OpsError::ProviderDisabled)
        ));

        reg.register("mock", Arc::new(MockOpsProvider::new("mock")));
        assert_eq!(reg.hot_swap("mock").unwrap(), "disabled");
        assert_eq!(reg.active_name(), "mock");
        assert_eq!(
            reg.active().probe_capabilities().unwrap().transport,
            OpsTransportKind::InProcessMock
        );
        assert_eq!(reg.list_providers(), vec!["disabled", "mock"]);
    }
}
