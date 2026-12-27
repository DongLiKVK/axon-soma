//! Swarm engine bridge: sandbox health, `:4771` proxy, subagent orchestration,
//! coprocessor pre-summarization, and Best-of-N worktree racing.

mod coprocessor;
mod dispatch_enrichment;
mod engine_proxy;
mod mission_tool;
mod racing;
mod sandbox_health;
mod subagent_dispatch;
mod subagent_review;
mod subagent_status;
mod subagent_wait;

pub use super::local_subagent::{
    BestOfNSelectionReport, WorktreeCandidateEvaluation, WorktreeCandidateInput,
    evaluate_worktree_candidates,
};
pub(super) use coprocessor::{CoprocessorPresummaryTask, run_coprocessor_presummary};
pub(in crate::bridge) use mission_tool::{ASYNC_SUBAGENT_TOOL_NAMES, is_async_subagent_tool_name};
pub use sandbox_health::{
    BridgeHealthSnapshot, ManagedSandboxAvailability, ManagedSandboxRouteStatus,
    SandboxHealthSummary, SessionHealthSnapshot, ThreePlatformSandboxSummary,
};
