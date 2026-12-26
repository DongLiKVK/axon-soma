//! Swarm engine bridge: sandbox health, `:4771` proxy, subagent orchestration,
//! coprocessor pre-summarization, and Best-of-N worktree racing.

mod coprocessor;
mod engine_proxy;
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
pub use sandbox_health::{
    BridgeHealthSnapshot, ManagedSandboxAvailability, ManagedSandboxRouteStatus,
    SandboxHealthSummary, SessionHealthSnapshot, ThreePlatformSandboxSummary,
};
