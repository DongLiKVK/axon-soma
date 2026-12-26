use std::time::Duration;

use axon_memory::{
    CandidateLesson, MemoryEntry, MemoryQuery, MemoryRecallHit, PromotionReport, RollbackReport,
};
use axon_observability::RolloutAuditExport;
use http::header::{ACCEPT, CONTENT_TYPE, HOST};
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use serde::Serialize;
use serde::de::DeserializeOwned;
use soma_core::{
    AddDiffAnnotationRequest, ApplyWorktreeRequest, AttachClientRequest, AttachmentDetailView,
    AttachmentMetaView, AxonDispatchParams, AxonEngineStatus, BackgroundProcessInfo,
    BestOfNSelectionReport, BridgeEvent, ConfigResponseView, ConfigureGatewayRequest,
    CreateSessionRequest, CustomCommandEntry, DiffAnnotation, ExtensionRecordView,
    ExtensionsOverview, FeedAnnotationsRequest, FeedAnnotationsResponse, ForkSessionRequest,
    GatewayStatusView, GitCommitRequest, HealthySlotsResponse, InvokeToolRequest,
    InvokeToolResponse, LspStatusOverview, ModelTierView, PendingToolApproval, PermissionMode,
    PlanReviewItem, PrDraftRequest, PrDraftResponse, RaceWorktreeRequest, ResolveApprovalRequest,
    ResolvePlanReviewRequest, RewindSessionRequest, RewindSessionResponse, RolloutPage,
    SessionDetail, SessionReflectionReport, SessionSummary, SetModelTierRequest, SkillIndexEntry,
    SomaConfigV1, SubmitTurnRequest, SwarmProjection, SwitchPermissionModeRequest,
    SwitchViewModeRequest, ToggleExtensionRequest, ToolsOverview, TurnOutcome,
    UploadAttachmentRequest, UsageCallsResponse, ValidatePlanDagRequest, ValidatePlanDagResponse,
    ViewMode, WorkspaceActionResponse, WorkspaceCheckpoint, WorkspaceGitStatus,
    WorkspacePermissionRules, WriteMemoryRequest,
};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use url::Url;

use crate::TuiError;

const DEFAULT_TIMEOUT_MS: u64 = 60_000;

/// Loopback-only HTTP/1.1 + SSE client connecting `soma-tui` to `soma-core`.
#[derive(Debug, Clone)]
pub struct BridgeHttpClient {
    base_url: Url,
    timeout_ms: u64,
}

impl BridgeHttpClient {
    /// Validates that `base_url` uses `http` over a loopback host and constructs the client.
    pub fn new(base_url: &str) -> Result<Self, TuiError> {
        let parsed = Url::parse(base_url.trim())
            .map_err(|err| TuiError::InvalidUrl(format!("invalid URL '{base_url}': {err}")))?;
        if parsed.scheme() != "http" {
            return Err(TuiError::InvalidUrl(format!(
                "unsupported scheme '{}'; loopback http is required",
                parsed.scheme()
            )));
        }
        match parsed.host_str() {
            Some("127.0.0.1" | "::1" | "[::1]" | "localhost") => Ok(Self {
                base_url: parsed,
                timeout_ms: DEFAULT_TIMEOUT_MS,
            }),
            Some(host) => Err(TuiError::InvalidUrl(format!(
                "non-loopback bridge host forbidden: '{host}'"
            ))),
            None => Err(TuiError::InvalidUrl("bridge URL missing host".to_string())),
        }
    }

    /// Returns the normalized base URL string.
    #[must_use]
    pub fn base_url(&self) -> &str {
        self.base_url.as_str().trim_end_matches('/')
    }

    pub async fn health(&self) -> Result<serde_json::Value, TuiError> {
        self.get_json("/health").await
    }

    pub async fn engine_status(&self) -> Result<AxonEngineStatus, TuiError> {
        self.get_json("/v1/engine/status").await
    }

    pub async fn engine_jobs(&self) -> Result<serde_json::Value, TuiError> {
        self.get_json("/v1/engine/jobs").await
    }

    pub async fn gateway_status(&self) -> Result<GatewayStatusView, TuiError> {
        self.get_json("/v1/gateway").await
    }

    pub async fn configure_gateway(
        &self,
        req: &ConfigureGatewayRequest,
    ) -> Result<GatewayStatusView, TuiError> {
        self.post_json("/v1/gateway", req).await
    }

    pub async fn get_config(&self) -> Result<ConfigResponseView, TuiError> {
        self.get_json("/v1/config").await
    }

    pub async fn save_config(&self, config: &SomaConfigV1) -> Result<ConfigResponseView, TuiError> {
        self.post_json("/v1/config", config).await
    }

    pub async fn get_permission_rules(&self) -> Result<WorkspacePermissionRules, TuiError> {
        self.get_json("/v1/permissions/rules").await
    }

    pub async fn save_permission_rules(
        &self,
        rules: &WorkspacePermissionRules,
    ) -> Result<WorkspacePermissionRules, TuiError> {
        self.post_json("/v1/permissions/rules", rules).await
    }

    pub async fn list_skills(&self) -> Result<Vec<SkillIndexEntry>, TuiError> {
        self.get_json("/v1/skills").await
    }

    pub async fn list_commands(&self) -> Result<Vec<CustomCommandEntry>, TuiError> {
        self.get_json("/v1/commands").await
    }

    pub async fn list_attachments(&self) -> Result<Vec<AttachmentMetaView>, TuiError> {
        self.get_json("/v1/attachments").await
    }

    pub async fn upload_attachment(
        &self,
        req: &UploadAttachmentRequest,
    ) -> Result<AttachmentMetaView, TuiError> {
        self.post_json("/v1/attachments", req).await
    }

    pub async fn get_attachment(&self, id: &str) -> Result<AttachmentDetailView, TuiError> {
        self.get_json(&format!("/v1/attachments/{id}")).await
    }

    pub async fn usage_calls(&self, session_id: &str) -> Result<UsageCallsResponse, TuiError> {
        self.get_json(&format!("/v1/sessions/{session_id}/usage-calls"))
            .await
    }

    pub async fn list_checkpoints(
        &self,
        session_id: &str,
    ) -> Result<Vec<WorkspaceCheckpoint>, TuiError> {
        self.get_json(&format!("/v1/sessions/{session_id}/checkpoints"))
            .await
    }

    pub async fn rewind_session(
        &self,
        session_id: &str,
        req: &RewindSessionRequest,
    ) -> Result<RewindSessionResponse, TuiError> {
        self.post_json(&format!("/v1/sessions/{session_id}/rewind"), req)
            .await
    }

    pub async fn fork_session(
        &self,
        session_id: &str,
        req: &ForkSessionRequest,
    ) -> Result<SessionSummary, TuiError> {
        self.post_json(&format!("/v1/sessions/{session_id}/fork"), req)
            .await
    }

    pub async fn list_bg_processes(
        &self,
        session_id: &str,
    ) -> Result<Vec<BackgroundProcessInfo>, TuiError> {
        self.get_json(&format!("/v1/sessions/{session_id}/bg-processes"))
            .await
    }

    pub async fn stop_bg_process(
        &self,
        session_id: &str,
        proc_id: &str,
    ) -> Result<BackgroundProcessInfo, TuiError> {
        self.post_json(
            &format!("/v1/sessions/{session_id}/bg-processes/{proc_id}/stop"),
            &serde_json::json!({}),
        )
        .await
    }

    pub async fn list_records_page(
        &self,
        session_id: &str,
        limit: usize,
    ) -> Result<RolloutPage, TuiError> {
        self.get_json(&format!("/v1/sessions/{session_id}/records?limit={limit}"))
            .await
    }

    pub async fn tools_overview(&self) -> Result<ToolsOverview, TuiError> {
        self.get_json("/v1/tools").await
    }

    pub async fn list_extensions(&self) -> Result<ExtensionsOverview, TuiError> {
        self.get_json("/v1/extensions").await
    }

    pub async fn toggle_extension(
        &self,
        id: &str,
        req: &ToggleExtensionRequest,
    ) -> Result<ExtensionRecordView, TuiError> {
        self.post_json(&format!("/v1/extensions/{id}/toggle"), req)
            .await
    }

    pub async fn restart_extension(&self, id: &str) -> Result<ExtensionRecordView, TuiError> {
        self.post_json(
            &format!("/v1/extensions/{id}/restart"),
            &serde_json::json!({}),
        )
        .await
    }

    pub async fn invoke_tool(
        &self,
        session_id: &str,
        req: &InvokeToolRequest,
    ) -> Result<InvokeToolResponse, TuiError> {
        self.post_json(&format!("/v1/sessions/{session_id}/tools/invoke"), req)
            .await
    }

    pub async fn list_approvals(
        &self,
        session_id: &str,
    ) -> Result<Vec<PendingToolApproval>, TuiError> {
        self.get_json(&format!("/v1/sessions/{session_id}/approvals"))
            .await
    }

    pub async fn resolve_approval(
        &self,
        session_id: &str,
        approval_id: &str,
        req: &ResolveApprovalRequest,
    ) -> Result<InvokeToolResponse, TuiError> {
        self.post_json(
            &format!("/v1/sessions/{session_id}/approvals/{approval_id}"),
            req,
        )
        .await
    }

    pub async fn list_sessions(&self) -> Result<Vec<SessionSummary>, TuiError> {
        self.get_json("/v1/sessions").await
    }

    pub async fn create_session(
        &self,
        req: &CreateSessionRequest,
    ) -> Result<SessionSummary, TuiError> {
        self.post_json("/v1/sessions", req).await
    }

    pub async fn attach_client(
        &self,
        session_id: &str,
        req: &AttachClientRequest,
    ) -> Result<SessionDetail, TuiError> {
        self.post_json(&format!("/v1/sessions/{session_id}/attach"), req)
            .await
    }

    pub async fn switch_view_mode(
        &self,
        session_id: &str,
        view_mode: ViewMode,
    ) -> Result<SessionSummary, TuiError> {
        self.post_json(
            &format!("/v1/sessions/{session_id}/view-mode"),
            &SwitchViewModeRequest { view_mode },
        )
        .await
    }

    pub async fn set_permission_mode(
        &self,
        session_id: &str,
        permission_mode: PermissionMode,
    ) -> Result<SessionSummary, TuiError> {
        self.post_json(
            &format!("/v1/sessions/{session_id}/permission-mode"),
            &SwitchPermissionModeRequest { permission_mode },
        )
        .await
    }

    pub async fn submit_turn(
        &self,
        session_id: &str,
        req: &SubmitTurnRequest,
    ) -> Result<TurnOutcome, TuiError> {
        self.post_json(&format!("/v1/sessions/{session_id}/turns"), req)
            .await
    }

    pub async fn cancel_turn(&self, session_id: &str) -> Result<serde_json::Value, TuiError> {
        self.post_json(
            &format!("/v1/sessions/{session_id}/cancel"),
            &serde_json::json!({}),
        )
        .await
    }

    pub async fn dispatch_to_engine(
        &self,
        session_id: &str,
        params: &AxonDispatchParams,
    ) -> Result<serde_json::Value, TuiError> {
        self.post_json(&format!("/v1/sessions/{session_id}/dispatch"), params)
            .await
    }

    pub async fn write_memory(&self, req: &WriteMemoryRequest) -> Result<MemoryEntry, TuiError> {
        self.post_json("/v1/memory", req).await
    }

    pub async fn recall_memory(
        &self,
        query: &MemoryQuery,
    ) -> Result<Vec<MemoryRecallHit>, TuiError> {
        self.post_json("/v1/memory/recall", query).await
    }

    pub async fn export_audit(&self, session_id: &str) -> Result<RolloutAuditExport, TuiError> {
        self.get_json(&format!("/v1/sessions/{session_id}/audit"))
            .await
    }

    pub async fn compact_session(
        &self,
        session_id: &str,
        title: Option<String>,
        timestamp_ms: u64,
    ) -> Result<serde_json::Value, TuiError> {
        self.post_json(
            &format!("/v1/sessions/{session_id}/compact"),
            &serde_json::json!({
                "title": title,
                "summary": Option::<String>::None,
                "timestamp_ms": timestamp_ms,
            }),
        )
        .await
    }

    pub async fn cache_economics(&self, session_id: &str) -> Result<serde_json::Value, TuiError> {
        self.get_json(&format!("/v1/sessions/{session_id}/cache-economics"))
            .await
    }

    pub async fn list_annotations(
        &self,
        session_id: &str,
    ) -> Result<Vec<DiffAnnotation>, TuiError> {
        self.get_json(&format!("/v1/sessions/{session_id}/annotations"))
            .await
    }

    pub async fn add_annotation(
        &self,
        session_id: &str,
        req: &AddDiffAnnotationRequest,
    ) -> Result<DiffAnnotation, TuiError> {
        self.post_json(&format!("/v1/sessions/{session_id}/annotations"), req)
            .await
    }

    pub async fn clear_annotations(&self, session_id: &str) -> Result<serde_json::Value, TuiError> {
        self.delete_json(&format!("/v1/sessions/{session_id}/annotations"))
            .await
    }

    pub async fn feed_annotations(
        &self,
        session_id: &str,
        req: &FeedAnnotationsRequest,
    ) -> Result<FeedAnnotationsResponse, TuiError> {
        self.post_json(&format!("/v1/sessions/{session_id}/annotations/feed"), req)
            .await
    }

    pub async fn workspace_diff(&self) -> Result<WorkspaceGitStatus, TuiError> {
        self.get_json("/v1/workspace/diff").await
    }

    pub async fn workspace_apply(
        &self,
        req: &ApplyWorktreeRequest,
    ) -> Result<WorkspaceActionResponse, TuiError> {
        self.post_json("/v1/workspace/apply", req).await
    }

    pub async fn workspace_commit(
        &self,
        req: &GitCommitRequest,
    ) -> Result<WorkspaceActionResponse, TuiError> {
        self.post_json("/v1/workspace/commit", req).await
    }

    pub async fn workspace_pr_draft(
        &self,
        req: &PrDraftRequest,
    ) -> Result<PrDraftResponse, TuiError> {
        self.post_json("/v1/workspace/pr-draft", req).await
    }

    pub async fn swarm_projection(&self) -> Result<SwarmProjection, TuiError> {
        self.get_json("/v1/engine/swarm").await
    }

    pub async fn healthy_slots(&self) -> Result<HealthySlotsResponse, TuiError> {
        self.get_json("/v1/engine/healthy-slots").await
    }

    pub async fn validate_plan_dag(
        &self,
        session_id: &str,
        req: &ValidatePlanDagRequest,
    ) -> Result<ValidatePlanDagResponse, TuiError> {
        self.post_json(&format!("/v1/sessions/{session_id}/plan/validate-dag"), req)
            .await
    }

    pub async fn run_race(
        &self,
        session_id: &str,
        req: &RaceWorktreeRequest,
    ) -> Result<BestOfNSelectionReport, TuiError> {
        self.post_json(&format!("/v1/sessions/{session_id}/race"), req)
            .await
    }

    pub async fn latest_race_report(
        &self,
        session_id: &str,
    ) -> Result<Option<BestOfNSelectionReport>, TuiError> {
        self.get_json(&format!("/v1/sessions/{session_id}/race"))
            .await
    }

    pub async fn lsp_status(&self) -> Result<LspStatusOverview, TuiError> {
        self.get_json("/v1/lsp/status").await
    }

    pub async fn get_plan_review(
        &self,
        session_id: &str,
    ) -> Result<Option<PlanReviewItem>, TuiError> {
        self.get_json(&format!("/v1/sessions/{session_id}/plan-review"))
            .await
    }

    pub async fn resolve_plan_review(
        &self,
        session_id: &str,
        req: &ResolvePlanReviewRequest,
    ) -> Result<PlanReviewItem, TuiError> {
        self.post_json(
            &format!("/v1/sessions/{session_id}/plan-review/resolve"),
            req,
        )
        .await
    }

    pub async fn get_model_tier(&self, session_id: &str) -> Result<ModelTierView, TuiError> {
        self.get_json(&format!("/v1/sessions/{session_id}/model-tier"))
            .await
    }

    pub async fn set_model_tier(
        &self,
        session_id: &str,
        req: &SetModelTierRequest,
    ) -> Result<ModelTierView, TuiError> {
        self.post_json(&format!("/v1/sessions/{session_id}/model-tier"), req)
            .await
    }

    pub async fn reflect_session(
        &self,
        session_id: &str,
    ) -> Result<SessionReflectionReport, TuiError> {
        self.post_json(
            &format!("/v1/sessions/{session_id}/reflect"),
            &serde_json::json!({}),
        )
        .await
    }

    pub async fn list_evolved_candidates(&self) -> Result<Vec<CandidateLesson>, TuiError> {
        self.get_json("/v1/memory/candidates").await
    }

    pub async fn promote_candidate(&self, candidate_id: &str) -> Result<PromotionReport, TuiError> {
        self.post_json(
            &format!("/v1/memory/candidates/{candidate_id}/promote"),
            &serde_json::json!({}),
        )
        .await
    }

    pub async fn rollback_candidate(&self, candidate_id: &str) -> Result<RollbackReport, TuiError> {
        self.post_json(
            &format!("/v1/memory/candidates/{candidate_id}/rollback"),
            &serde_json::json!({}),
        )
        .await
    }

    /// Subscribes to `GET /v1/sessions/{id}/events` and forwards decoded [`BridgeEvent`] records.
    pub fn spawn_sse_listener(
        &self,
        session_id: String,
        tx: mpsc::UnboundedSender<BridgeEvent>,
    ) -> JoinHandle<()> {
        let base_url = self.base_url.clone();
        tokio::spawn(async move {
            let Ok((connect_host, port, host_header)) = host_parts(&base_url) else {
                return;
            };
            let Ok(tcp) = TcpStream::connect((connect_host.as_str(), port)).await else {
                return;
            };
            let Ok((mut sender, conn)) = http1::handshake(TokioIo::new(tcp)).await else {
                return;
            };
            tokio::spawn(async move {
                let _ = conn.await;
            });
            let Ok(req) = Request::builder()
                .method(Method::GET)
                .uri(format!("/v1/sessions/{session_id}/events"))
                .header(HOST, host_header)
                .header(ACCEPT, "text/event-stream")
                .body(Full::new(Bytes::new()))
            else {
                return;
            };
            let Ok(resp) = sender.send_request(req).await else {
                return;
            };
            if !resp.status().is_success() {
                return;
            }
            let mut body = resp.into_body();
            let mut line_buf = Vec::<u8>::new();
            while let Some(Ok(frame)) = body.frame().await {
                let Ok(data) = frame.into_data() else {
                    continue;
                };
                line_buf.extend_from_slice(&data);
                while let Some(pos) = line_buf.iter().position(|&b| b == b'\n') {
                    let raw_line: Vec<u8> = line_buf.drain(..=pos).collect();
                    let trimmed = raw_line
                        .strip_suffix(b"\n")
                        .unwrap_or(&raw_line)
                        .strip_suffix(b"\r")
                        .unwrap_or(raw_line.strip_suffix(b"\n").unwrap_or(&raw_line));
                    if let Ok(text) = std::str::from_utf8(trimmed)
                        && let Some(json) = text.strip_prefix("data: ")
                        && let Ok(event) = serde_json::from_str::<BridgeEvent>(json)
                        && tx.send(event).is_err()
                    {
                        return;
                    }
                }
            }
        })
    }

    async fn get_json<T: DeserializeOwned>(&self, path: &str) -> Result<T, TuiError> {
        let (status, bytes) = self.raw_request(Method::GET, path, None).await?;
        decode_json(status, &bytes, path)
    }

    async fn delete_json<T: DeserializeOwned>(&self, path: &str) -> Result<T, TuiError> {
        let (status, bytes) = self.raw_request(Method::DELETE, path, None).await?;
        decode_json(status, &bytes, path)
    }

    async fn post_json<B: Serialize, T: DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T, TuiError> {
        let payload = serde_json::to_vec(body).map_err(|err| TuiError::Decode(err.to_string()))?;
        let (status, bytes) = self.raw_request(Method::POST, path, Some(payload)).await?;
        decode_json(status, &bytes, path)
    }

    async fn raw_request(
        &self,
        method: Method,
        path: &str,
        json_body: Option<Vec<u8>>,
    ) -> Result<(StatusCode, Bytes), TuiError> {
        let (connect_host, port, host_header) = host_parts(&self.base_url)?;
        let deadline = Duration::from_millis(self.timeout_ms);

        let mut builder = Request::builder()
            .method(method)
            .uri(path)
            .header(HOST, host_header);
        if json_body.is_some() {
            builder = builder.header(CONTENT_TYPE, "application/json");
        }
        let req = builder
            .body(Full::new(json_body.map(Bytes::from).unwrap_or_default()))
            .map_err(|err| TuiError::Http(err.to_string()))?;

        timeout(deadline, async move {
            let tcp = TcpStream::connect((connect_host.as_str(), port))
                .await
                .map_err(|err| TuiError::Http(format!("connect {connect_host}:{port}: {err}")))?;
            let (mut sender, conn) = http1::handshake(TokioIo::new(tcp))
                .await
                .map_err(|err| TuiError::Http(err.to_string()))?;
            tokio::spawn(async move {
                let _ = conn.await;
            });
            let resp = sender
                .send_request(req)
                .await
                .map_err(|err| TuiError::Http(err.to_string()))?;
            let status = resp.status();
            let body = resp
                .into_body()
                .collect()
                .await
                .map_err(|err| TuiError::Http(err.to_string()))?
                .to_bytes();
            Ok((status, body))
        })
        .await
        .map_err(|_| TuiError::Http(format!("request to {path} timed out")))?
    }
}

fn host_parts(url: &Url) -> Result<(String, u16, String), TuiError> {
    let host = url
        .host_str()
        .ok_or_else(|| TuiError::InvalidUrl("missing host".to_string()))?;
    let port = url.port_or_known_default().unwrap_or(4780);
    let connect_host = host.trim_matches(['[', ']']).to_string();
    let host_header = format!("{host}:{port}");
    Ok((connect_host, port, host_header))
}

fn decode_json<T: DeserializeOwned>(
    status: StatusCode,
    bytes: &[u8],
    path: &str,
) -> Result<T, TuiError> {
    if !status.is_success() {
        return Err(TuiError::HttpStatus {
            status: status.as_u16(),
            body: String::from_utf8_lossy(bytes).into_owned(),
        });
    }
    serde_json::from_slice(bytes)
        .map_err(|err| TuiError::Decode(format!("decode {path} failed: {err}")))
}
