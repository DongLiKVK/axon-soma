use super::*;

impl SessionBridge {
    pub(super) fn exec_enter_plan_mode(
        &self,
        session_id: &str,
        args: &serde_json::Value,
    ) -> Result<ToolExecutionOutput, SomaError> {
        let requested_target = args
            .get("target_permission_mode")
            .and_then(serde_json::Value::as_str)
            .and_then(PermissionMode::parse_str)
            .filter(|m| *m != PermissionMode::FullAuto);
        let reason = args
            .get("reason")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let (mode_changed, target_mode) = {
            let mut sessions = self.sessions.write();
            let active = sessions
                .get_mut(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
            let saved_target = requested_target.or_else(|| {
                (!matches!(
                    active.permission_mode,
                    PermissionMode::PlanOnly | PermissionMode::FullAuto
                ))
                .then_some(active.permission_mode)
            });
            let changed = active.permission_mode != PermissionMode::PlanOnly;
            self.save_permission(active, PermissionMode::PlanOnly, true)?;
            active.plan_state = PlanSessionState::Drafting {
                target_permission_mode: saved_target,
                revision_feedback: None,
                revision_count: 0,
            };
            (changed, saved_target)
        };
        if mode_changed {
            self.emit(BridgeEvent::PermissionModeSwitched {
                session_id: session_id.to_string(),
                permission_mode: PermissionMode::PlanOnly,
            });
        }
        Ok(ToolExecutionOutput {
            ok: true,
            output_preview: serde_json::to_string_pretty(&serde_json::json!({
                "status": "drafting_plan",
                "permission_mode": "plan_only",
                "target_permission_mode": target_mode,
                "reason": reason,
            }))
            .unwrap_or_default(),
            offloaded_handle: None,
            unified_diff: None,
            error: None,
            duration_ms: 0,
            sandbox_probe: None,
        })
    }

    pub(super) fn exec_submit_plan(
        &self,
        session_id: &str,
        args: &serde_json::Value,
    ) -> Result<ToolExecutionOutput, SomaError> {
        let summary = args
            .get("summary")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                SomaError::InvalidRequest("submit_plan requires non-empty 'summary'".to_string())
            })?
            .to_string();
        let markdown = args
            .get("markdown")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                SomaError::InvalidRequest("submit_plan requires non-empty 'markdown'".to_string())
            })?
            .to_string();
        let title = args
            .get("title")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("Implementation Plan")
            .trim()
            .to_string();

        let (turn_index, target_permission_mode) = {
            let sessions = self.sessions.read();
            let active = sessions
                .get(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
            let turn = active.turn_count().max(1);
            let target = match &active.plan_state {
                PlanSessionState::Drafting {
                    target_permission_mode,
                    ..
                }
                | PlanSessionState::AwaitingApproval {
                    target_permission_mode,
                    ..
                } => *target_permission_mode,
                _ => (!matches!(
                    active.permission_mode,
                    PermissionMode::PlanOnly | PermissionMode::FullAuto
                ))
                .then_some(active.permission_mode),
            };
            (turn, target)
        };

        let (rel_path, _abs_path) = write_plan_markdown(
            &self.ops.workspace_root(),
            session_id,
            turn_index,
            &title,
            &summary,
            &markdown,
        )?;
        let plan_id = format!("plan_{}", &Uuid::new_v4().simple().to_string()[..12]);
        let steps: Vec<String> = markdown
            .lines()
            .map(str::trim)
            .filter(|line| {
                line.starts_with("- ")
                    || line.starts_with("* ")
                    || line.chars().next().is_some_and(|c| c.is_ascii_digit())
                        && line.contains(". ")
            })
            .take(12)
            .map(str::to_string)
            .collect();
        let review_item = crate::PlanReviewItem {
            plan_id: plan_id.clone(),
            session_id: session_id.to_string(),
            title: title.clone(),
            summary: summary.clone(),
            steps,
            status: crate::PlanReviewStatus::Pending,
            created_at_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as u64),
            feedback: None,
        };
        let mode_changed = {
            let mut sessions = self.sessions.write();
            let active = sessions
                .get_mut(session_id)
                .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))?;
            let changed = active.permission_mode != PermissionMode::PlanOnly;
            self.save_permission(active, PermissionMode::PlanOnly, true)?;
            active.plan_state = PlanSessionState::AwaitingApproval {
                plan_id: plan_id.clone(),
                path: rel_path.clone(),
                summary: summary.clone(),
                target_permission_mode,
            };
            active.pending_plan_review = Some(review_item.clone());
            changed
        };
        if mode_changed {
            self.emit(BridgeEvent::PermissionModeSwitched {
                session_id: session_id.to_string(),
                permission_mode: PermissionMode::PlanOnly,
            });
        }
        self.emit(BridgeEvent::PlanReviewProposed {
            session_id: session_id.to_string(),
            plan: review_item,
        });
        self.emit(BridgeEvent::PlanReadyForReview {
            session_id: session_id.to_string(),
            plan_id: plan_id.clone(),
            path: rel_path.clone(),
            summary: summary.clone(),
        });
        Ok(ToolExecutionOutput {
            ok: true,
            output_preview: serde_json::to_string_pretty(&serde_json::json!({
                "status": "awaiting_approval",
                "plan_id": plan_id,
                "path": rel_path,
                "summary": summary,
            }))
            .unwrap_or_default(),
            offloaded_handle: None,
            unified_diff: None,
            error: None,
            duration_ms: 0,
            sandbox_probe: None,
        })
    }
}
