//! First-class `Plan -> Review -> Execute` session state machine and plan file storage.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use axon_ops_adapter::PermissionMode;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{SomaError, TurnOutcome, resolve_safe_path, validate_session_id};

/// Structured lifecycle state for a session's planning workflow.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum PlanSessionState {
    #[default]
    Idle,
    Drafting {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_permission_mode: Option<PermissionMode>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        revision_feedback: Option<String>,
        #[serde(default)]
        revision_count: u32,
    },
    AwaitingApproval {
        plan_id: String,
        path: String,
        summary: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_permission_mode: Option<PermissionMode>,
    },
    Approved {
        plan_id: String,
        path: String,
    },
}

impl PlanSessionState {
    /// Returns `true` when the session must be restricted to read-only exploration tools.
    #[must_use]
    pub fn restricts_mutations(&self) -> bool {
        matches!(self, Self::Drafting { .. } | Self::AwaitingApproval { .. })
    }

    /// Returns the active plan ID, if one has been submitted or approved.
    #[must_use]
    pub fn plan_id(&self) -> Option<&str> {
        match self {
            Self::AwaitingApproval { plan_id, .. } | Self::Approved { plan_id, .. } => {
                Some(plan_id.as_str())
            }
            Self::Idle | Self::Drafting { .. } => None,
        }
    }
}

/// User decision applied to a plan awaiting review.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanDecisionAction {
    Approve,
    Revise,
    Reject,
}

/// Request payload for `POST /v1/sessions/{id}/plan/decision`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanDecisionRequest {
    pub action: PlanDecisionAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feedback: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_permission_mode: Option<PermissionMode>,
    #[serde(default)]
    pub continue_turn: bool,
    #[serde(default)]
    pub timestamp_ms: u64,
}

/// Response returned by `POST /v1/sessions/{id}/plan/decision`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanDecisionResponse {
    pub action: PlanDecisionAction,
    pub plan_state: PlanSessionState,
    pub permission_mode: PermissionMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continuation: Option<TurnOutcome>,
}

/// Atomically persists a structured plan markdown document at
/// `<workspace_root>/.soma/plans/<session_id>-<turn_index>.md`.
///
/// Returns `(workspace_relative_path, canonical_or_joined_abs_path)`.
pub fn write_plan_markdown(
    workspace_root: &Path,
    session_id: &str,
    turn_index: u64,
    title: &str,
    summary: &str,
    markdown: &str,
) -> Result<(String, PathBuf), SomaError> {
    validate_session_id(session_id)?;
    let rel = format!(".soma/plans/{session_id}-{turn_index}.md");
    let target = resolve_safe_path(workspace_root, &rel, true)?;
    let parent = target
        .parent()
        .ok_or_else(|| SomaError::InvalidRequest("invalid plan target path".to_string()))?;
    fs::create_dir_all(parent).map_err(|err| SomaError::Io(err.to_string()))?;

    let mut body = String::new();
    let trimmed_title = title.trim();
    if !trimmed_title.is_empty() && !markdown.trim_start().starts_with("# ") {
        body.push_str("# ");
        body.push_str(trimmed_title);
        body.push_str("\n\n");
    }
    let trimmed_summary = summary.trim();
    if !trimmed_summary.is_empty() {
        body.push_str("## Summary\n\n");
        body.push_str(trimmed_summary);
        body.push_str("\n\n");
    }
    body.push_str(markdown.trim());
    body.push('\n');

    let tmp_name = format!(
        ".{session_id}-{turn_index}.md.tmp.{}",
        Uuid::new_v4().simple()
    );
    let tmp_path = parent.join(tmp_name);
    fs::write(&tmp_path, body.as_bytes()).map_err(|err| {
        SomaError::Io(format!(
            "failed writing temp plan file '{}': {err}",
            tmp_path.display()
        ))
    })?;
    if let Err(err) = fs::rename(&tmp_path, &target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(SomaError::Io(format!(
            "failed committing plan file '{}': {err}",
            target.display()
        )));
    }
    Ok((rel, target))
}

/// A single planned parallel execution slice with exclusive file ownership and dependencies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanParallelSlice {
    pub slice_id: String,
    pub title: String,
    #[serde(default)]
    pub owned_files: Vec<String>,
    #[serde(default)]
    pub depends_on: Vec<String>,
}

/// Structured validation failure returned by [`validate_plan_dag`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PlanDagError {
    EmptyPlan,
    EmptySliceId {
        index: usize,
    },
    DuplicateSliceId {
        slice_id: String,
    },
    EmptyOwnedFiles {
        slice_id: String,
    },
    InvalidOwnedFilePath {
        slice_id: String,
        raw_path: String,
        reason: String,
    },
    SelfDependency {
        slice_id: String,
    },
    MissingDependency {
        slice_id: String,
        missing_dependency: String,
    },
    CycleDetected {
        cycle_slice_ids: Vec<String>,
    },
    WaveFileConflict {
        wave_index: usize,
        slice_a: String,
        slice_b: String,
        path_a: String,
        path_b: String,
        reason: String,
    },
}

impl fmt::Display for PlanDagError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyPlan => write!(f, "plan DAG must contain at least one slice"),
            Self::EmptySliceId { index } => {
                write!(f, "plan slice at index {index} has an empty slice_id")
            }
            Self::DuplicateSliceId { slice_id } => {
                write!(f, "duplicate slice_id '{slice_id}' in plan DAG")
            }
            Self::EmptyOwnedFiles { slice_id } => {
                write!(
                    f,
                    "plan slice '{slice_id}' must declare at least one owned_files entry"
                )
            }
            Self::InvalidOwnedFilePath {
                slice_id,
                raw_path,
                reason,
            } => write!(
                f,
                "plan slice '{slice_id}' has invalid owned_file '{raw_path}': {reason}"
            ),
            Self::SelfDependency { slice_id } => {
                write!(f, "plan slice '{slice_id}' must not depend on itself")
            }
            Self::MissingDependency {
                slice_id,
                missing_dependency,
            } => write!(
                f,
                "plan slice '{slice_id}' depends on missing slice '{missing_dependency}'"
            ),
            Self::CycleDetected { cycle_slice_ids } => {
                write!(
                    f,
                    "dependency cycle detected in plan DAG: {}",
                    cycle_slice_ids.join(" -> ")
                )
            }
            Self::WaveFileConflict {
                wave_index,
                slice_a,
                slice_b,
                path_a,
                path_b,
                reason,
            } => write!(
                f,
                "owned_files conflict in parallel wave {wave_index} between '{slice_a}' ('{path_a}') and '{slice_b}' ('{path_b}'): {reason}"
            ),
        }
    }
}

impl std::error::Error for PlanDagError {}

impl From<PlanDagError> for SomaError {
    fn from(value: PlanDagError) -> Self {
        Self::InvalidRequest(value.to_string())
    }
}

/// A single conflict-free wave of slices eligible to run concurrently.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanExecutionWave {
    pub wave_index: usize,
    pub slices: Vec<PlanParallelSlice>,
}

/// Deterministic topologically layered parallel execution plan produced by [`validate_plan_dag`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidatedPlanDag {
    pub total_slices: usize,
    pub waves: Vec<PlanExecutionWave>,
    pub topological_order: Vec<String>,
}

#[derive(Debug, Clone)]
struct NormalizedOwnedPattern {
    raw: String,
    normalized: String,
    cmp: String,
    is_explicit_dir: bool,
}

fn has_windows_drive_prefix_dag(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes.len() == 2 || bytes[2] == b'\\' || bytes[2] == b'/')
}

#[allow(clippy::result_large_err)]
fn normalize_plan_owned_path(
    slice_id: &str,
    raw: &str,
) -> Result<NormalizedOwnedPattern, PlanDagError> {
    let invalid = |reason: &str| PlanDagError::InvalidOwnedFilePath {
        slice_id: slice_id.to_string(),
        raw_path: raw.to_string(),
        reason: reason.to_string(),
    };
    if raw.contains('\0') {
        return Err(invalid("path contains NUL byte"));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(invalid("path must not be blank"));
    }
    if trimmed.starts_with(r"\\")
        || trimmed.starts_with("//?/")
        || trimmed.starts_with("//./")
        || trimmed.starts_with('/')
        || trimmed.starts_with('\\')
        || has_windows_drive_prefix_dag(trimmed)
    {
        return Err(invalid(
            "absolute, UNC, or drive-prefixed paths are forbidden",
        ));
    }
    let slashed = trimmed.replace('\\', "/");
    let is_explicit_dir = slashed.ends_with('/');
    let mut parts = Vec::new();
    for seg in slashed.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(invalid("parent directory traversal ('..') is forbidden"));
        }
        if seg.contains(':') {
            return Err(invalid("colon / alternate data stream syntax is forbidden"));
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        return Err(invalid("path resolves to empty root"));
    }
    let normalized = parts.join("/");
    let cmp = normalized.to_ascii_lowercase();
    Ok(NormalizedOwnedPattern {
        raw: raw.to_string(),
        normalized,
        cmp,
        is_explicit_dir,
    })
}

fn contains_glob_meta(s: &str) -> bool {
    s.contains('*') || s.contains('?') || s.contains('[')
}

fn static_dir_prefix(cmp: &str) -> Option<&str> {
    let mut parts: Vec<&str> = Vec::new();
    for seg in cmp.split('/') {
        if contains_glob_meta(seg) {
            break;
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        None
    } else {
        let len: usize = parts.iter().map(|p| p.len()).sum::<usize>() + parts.len() - 1;
        Some(&cmp[..len])
    }
}

fn strip_dir_glob_suffix(cmp: &str) -> &str {
    cmp.strip_suffix("/**")
        .or_else(|| cmp.strip_suffix("/*"))
        .unwrap_or(cmp)
}

fn owned_patterns_conflict(
    a: &NormalizedOwnedPattern,
    b: &NormalizedOwnedPattern,
) -> Option<String> {
    if a.cmp == b.cmp {
        return Some(format!("duplicate normalized path '{}'", a.normalized));
    }

    let a_glob = contains_glob_meta(&a.cmp);
    let b_glob = contains_glob_meta(&b.cmp);

    let a_base = strip_dir_glob_suffix(&a.cmp);
    let b_base = strip_dir_glob_suffix(&b.cmp);

    if a_base == b_base && (a.is_explicit_dir || b.is_explicit_dir || a_glob || b_glob) {
        return Some(format!("overlapping directory scope '{a_base}'"));
    }

    if b.cmp.starts_with(&format!("{a_base}/")) {
        return Some(format!(
            "directory prefix '{}' contains '{}'",
            a_base, b.normalized
        ));
    }
    if a.cmp.starts_with(&format!("{b_base}/")) {
        return Some(format!(
            "directory prefix '{}' contains '{}'",
            b_base, a.normalized
        ));
    }

    if crate::text_match::glob_matches(&a.cmp, &b.cmp)
        || crate::text_match::glob_matches(&b.cmp, &a.cmp)
    {
        return Some(format!(
            "glob pattern overlap between '{}' and '{}'",
            a.normalized, b.normalized
        ));
    }

    if a_glob && b_glob {
        match (static_dir_prefix(&a.cmp), static_dir_prefix(&b.cmp)) {
            (Some(pa), Some(pb))
                if pa == pb
                    || pb.starts_with(&format!("{pa}/"))
                    || pa.starts_with(&format!("{pb}/")) =>
            {
                return Some(format!("overlapping wildcard prefixes '{pa}' and '{pb}'"));
            }
            (None, _) | (_, None) => {
                return Some("overlapping root-level wildcard patterns".to_string());
            }
            _ => {}
        }
    }

    None
}

fn find_cycle_deterministic(
    remaining: &BTreeSet<String>,
    deps_map: &BTreeMap<String, Vec<String>>,
) -> Vec<String> {
    fn dfs(
        node: &str,
        remaining: &BTreeSet<String>,
        deps_map: &BTreeMap<String, Vec<String>>,
        path: &mut Vec<String>,
        visiting: &mut BTreeSet<String>,
        visited: &mut BTreeSet<String>,
    ) -> Option<Vec<String>> {
        visiting.insert(node.to_string());
        path.push(node.to_string());
        if let Some(deps) = deps_map.get(node) {
            for dep in deps {
                if !remaining.contains(dep) {
                    continue;
                }
                if visiting.contains(dep) {
                    let start = path.iter().position(|p| p == dep).unwrap_or(0);
                    let mut cycle = path[start..].to_vec();
                    cycle.push(dep.clone());
                    return Some(cycle);
                }
                if !visited.contains(dep)
                    && let Some(cycle) = dfs(dep, remaining, deps_map, path, visiting, visited)
                {
                    return Some(cycle);
                }
            }
        }
        path.pop();
        visiting.remove(node);
        visited.insert(node.to_string());
        None
    }

    let mut visited = BTreeSet::new();
    for node in remaining {
        if visited.contains(node) {
            continue;
        }
        let mut path = Vec::new();
        let mut visiting = BTreeSet::new();
        if let Some(cycle) = dfs(
            node,
            remaining,
            deps_map,
            &mut path,
            &mut visiting,
            &mut visited,
        ) {
            return cycle;
        }
    }
    remaining.iter().cloned().collect()
}

/// Validates a parallel execution DAG for missing dependencies, cycles, path traversal, and
/// intra-wave `owned_files` overlap, returning a deterministic wave-layered execution plan.
#[allow(clippy::result_large_err)]
pub fn validate_plan_dag(slices: &[PlanParallelSlice]) -> Result<ValidatedPlanDag, PlanDagError> {
    if slices.is_empty() {
        return Err(PlanDagError::EmptyPlan);
    }

    let mut by_id: BTreeMap<String, PlanParallelSlice> = BTreeMap::new();
    let mut normalized_files: BTreeMap<String, Vec<NormalizedOwnedPattern>> = BTreeMap::new();

    for (index, raw_slice) in slices.iter().enumerate() {
        let id = raw_slice.slice_id.trim();
        if id.is_empty() {
            return Err(PlanDagError::EmptySliceId { index });
        }
        if by_id.contains_key(id) {
            return Err(PlanDagError::DuplicateSliceId {
                slice_id: id.to_string(),
            });
        }
        if raw_slice.owned_files.is_empty() {
            return Err(PlanDagError::EmptyOwnedFiles {
                slice_id: id.to_string(),
            });
        }
        let mut norm_list = Vec::with_capacity(raw_slice.owned_files.len());
        for f in &raw_slice.owned_files {
            norm_list.push(normalize_plan_owned_path(id, f)?);
        }
        let mut clean_deps = BTreeSet::new();
        for dep in &raw_slice.depends_on {
            let trimmed_dep = dep.trim();
            if !trimmed_dep.is_empty() {
                clean_deps.insert(trimmed_dep.to_string());
            }
        }
        let cleaned = PlanParallelSlice {
            slice_id: id.to_string(),
            title: raw_slice.title.trim().to_string(),
            owned_files: norm_list.iter().map(|p| p.normalized.clone()).collect(),
            depends_on: clean_deps.into_iter().collect(),
        };
        by_id.insert(id.to_string(), cleaned);
        normalized_files.insert(id.to_string(), norm_list);
    }

    let mut deps_map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut dependents: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut in_degree: BTreeMap<String, usize> = BTreeMap::new();

    for id in by_id.keys() {
        dependents.insert(id.clone(), Vec::new());
        in_degree.insert(id.clone(), 0);
    }

    for (id, slice) in &by_id {
        for dep in &slice.depends_on {
            if dep == id {
                return Err(PlanDagError::SelfDependency {
                    slice_id: id.clone(),
                });
            }
            if !by_id.contains_key(dep) {
                return Err(PlanDagError::MissingDependency {
                    slice_id: id.clone(),
                    missing_dependency: dep.clone(),
                });
            }
            dependents.entry(dep.clone()).or_default().push(id.clone());
            *in_degree.entry(id.clone()).or_insert(0) += 1;
        }
        deps_map.insert(id.clone(), slice.depends_on.clone());
    }

    let mut remaining: BTreeSet<String> = by_id.keys().cloned().collect();
    let mut waves: Vec<PlanExecutionWave> = Vec::new();
    let mut topological_order: Vec<String> = Vec::with_capacity(by_id.len());

    while !remaining.is_empty() {
        let ready: Vec<String> = remaining
            .iter()
            .filter(|id| in_degree.get(*id).copied().unwrap_or(0) == 0)
            .cloned()
            .collect();
        if ready.is_empty() {
            let cycle_slice_ids = find_cycle_deterministic(&remaining, &deps_map);
            return Err(PlanDagError::CycleDetected { cycle_slice_ids });
        }

        let wave_index = waves.len();
        for i in 0..ready.len() {
            for j in (i + 1)..ready.len() {
                let id_a = &ready[i];
                let id_b = &ready[j];
                let files_a = &normalized_files[id_a];
                let files_b = &normalized_files[id_b];
                for pa in files_a {
                    for pb in files_b {
                        if let Some(reason) = owned_patterns_conflict(pa, pb) {
                            return Err(PlanDagError::WaveFileConflict {
                                wave_index,
                                slice_a: id_a.clone(),
                                slice_b: id_b.clone(),
                                path_a: pa.raw.clone(),
                                path_b: pb.raw.clone(),
                                reason,
                            });
                        }
                    }
                }
            }
        }

        let mut wave_slices = Vec::with_capacity(ready.len());
        for id in ready {
            remaining.remove(&id);
            topological_order.push(id.clone());
            if let Some(children) = dependents.get(&id) {
                for child in children {
                    if let Some(deg) = in_degree.get_mut(child) {
                        *deg = deg.saturating_sub(1);
                    }
                }
            }
            if let Some(slice) = by_id.get(&id) {
                wave_slices.push(slice.clone());
            }
        }

        waves.push(PlanExecutionWave {
            wave_index,
            slices: wave_slices,
        });
    }

    Ok(ValidatedPlanDag {
        total_slices: by_id.len(),
        waves,
        topological_order,
    })
}
