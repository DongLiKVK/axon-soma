use crate::runner::now_ms;
use crate::{
    AppState, BridgeHttpClient, FeedKind, SlashCommand, format_best_of_n_race_report,
    format_healthy_slots_report, parse_engine_jobs,
};
use soma_core::AxonDispatchParams;

pub(super) async fn execute(
    client: &BridgeHttpClient,
    state: &mut AppState,
    session_id: &str,
    cmd: SlashCommand,
) {
    match cmd {
        SlashCommand::JobsRefresh => match client.engine_jobs().await {
            Ok(val) => {
                let jobs = parse_engine_jobs(&val);
                let body = if jobs.is_empty() {
                    "(no jobs)".to_string()
                } else {
                    jobs.iter()
                        .map(|j| format!("{} [{}] ({})", j.job_id, j.status, j.role))
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                state.engine_jobs = jobs;
                state.push_feed(FeedKind::Engine, "4771 JOBS", body);
            }
            Err(err) => state.push_feed(FeedKind::Error, "JOBS ERROR", err.to_string()),
        },
        SlashCommand::EngineRefresh => {
            match client.engine_status().await {
                Ok(st) => {
                    state.push_feed(
                        FeedKind::Engine,
                        "ENGINE 4771",
                        format!(
                            "ok={} pid={} run={} queued={} free_wr={}",
                            st.ok, st.pid, st.running_jobs, st.queued_jobs, st.free_writer_idle
                        ),
                    );
                    state.engine_status = Some(st);
                }
                Err(err) => state.push_feed(FeedKind::Error, "ENGINE ERROR", err.to_string()),
            }
            if let Ok(val) = client.engine_jobs().await {
                state.engine_jobs = parse_engine_jobs(&val);
            }
        }
        SlashCommand::Dispatch(prompt) => {
            let params = AxonDispatchParams {
                prompt,
                ..AxonDispatchParams::default()
            };
            match client.dispatch_to_engine(session_id, &params).await {
                Ok(res) => state.push_feed(
                    FeedKind::Engine,
                    "DISPATCHED",
                    serde_json::to_string_pretty(&res).unwrap_or_default(),
                ),
                Err(err) => state.push_feed(FeedKind::Error, "DISPATCH ERROR", err.to_string()),
            }
        }
        SlashCommand::AddNote {
            file_path,
            start_line,
            end_line,
            comment,
        } => {
            match client
                .add_annotation(
                    session_id,
                    &soma_core::AddDiffAnnotationRequest {
                        file_path,
                        start_line,
                        end_line: Some(end_line),
                        comment,
                        side: Some("new".to_string()),
                        timestamp_ms: now_ms(),
                    },
                )
                .await
            {
                Ok(ann) => {
                    state.staged_annotations.push(ann.clone());
                    state.push_feed(
                        FeedKind::System,
                        "ANNOTATION STAGED",
                        format!(
                            "{} ({}:L{}-L{})",
                            ann.id, ann.file_path, ann.start_line, ann.end_line
                        ),
                    );
                }
                Err(err) => state.push_feed(FeedKind::Error, "NOTE ERROR", err.to_string()),
            }
        }
        SlashCommand::ListNotes => match client.list_annotations(session_id).await {
            Ok(list) => {
                let body = if list.is_empty() {
                    "(no staged annotations)".to_string()
                } else {
                    list.iter()
                        .map(|a| {
                            format!(
                                "{} {}:L{}-L{} {}",
                                a.id, a.file_path, a.start_line, a.end_line, a.comment
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                state.staged_annotations = list;
                state.push_feed(FeedKind::System, "STAGED NOTES", body);
            }
            Err(err) => state.push_feed(FeedKind::Error, "NOTES ERROR", err.to_string()),
        },
        SlashCommand::ClearNotes => match client.clear_annotations(session_id).await {
            Ok(_) => {
                state.staged_annotations.clear();
                state.push_feed(FeedKind::System, "STAGED NOTES", "Cleared all annotations.");
            }
            Err(err) => state.push_feed(FeedKind::Error, "NOTES ERROR", err.to_string()),
        },
        SlashCommand::FeedNotes(instruction) => {
            let dry_run = !state.gateway_status.as_ref().is_some_and(|g| g.configured);
            match client
                .feed_annotations(
                    session_id,
                    &soma_core::FeedAnnotationsRequest {
                        instruction,
                        dry_run,
                        stream: !dry_run,
                        clear_after_feed: false,
                        timestamp_ms: now_ms(),
                    },
                )
                .await
            {
                Ok(res) => state.push_feed(
                    FeedKind::Plan,
                    format!("ANNOTATIONS FED ({})", res.annotation_count),
                    res.formatted_prompt,
                ),
                Err(err) => state.push_feed(FeedKind::Error, "FEED NOTES ERROR", err.to_string()),
            }
        }
        SlashCommand::WorkspaceDiff => match client.workspace_diff().await {
            Ok(st) => state.push_feed_with_diff(
                FeedKind::Plan,
                format!("GIT DIFF · {} ({})", st.branch, st.head_sha),
                format!("clean={} changed={}", st.clean, st.changed_files.len()),
                if st.diff_text.is_empty() {
                    None
                } else {
                    Some(st.diff_text)
                },
            ),
            Err(err) => state.push_feed(FeedKind::Error, "DIFF ERROR", err.to_string()),
        },
        SlashCommand::ApplyWorktree {
            worktree_path,
            owned_files,
            confirmed,
        } => {
            match client
                .workspace_apply(&soma_core::ApplyWorktreeRequest {
                    worktree_path,
                    owned_files,
                    confirmed,
                })
                .await
            {
                Ok(res) => state.push_feed_with_diff(
                    FeedKind::System,
                    format!("APPLY [{}]", res.status),
                    res.message,
                    res.diff_preview,
                ),
                Err(err) => state.push_feed(FeedKind::Error, "APPLY ERROR", err.to_string()),
            }
        }
        SlashCommand::Commit { message, confirmed } => {
            match client
                .workspace_commit(&soma_core::GitCommitRequest {
                    message,
                    files: Vec::new(),
                    confirmed,
                })
                .await
            {
                Ok(res) => state.push_feed(
                    FeedKind::System,
                    format!("COMMIT [{}]", res.status),
                    format!(
                        "{}{}",
                        res.message,
                        res.commit_sha
                            .map(|s| format!(" ({s})"))
                            .unwrap_or_default()
                    ),
                ),
                Err(err) => state.push_feed(FeedKind::Error, "COMMIT ERROR", err.to_string()),
            }
        }
        SlashCommand::PrDraft(title) => {
            match client
                .workspace_pr_draft(&soma_core::PrDraftRequest {
                    base_branch: None,
                    title,
                    confirmed: false,
                })
                .await
            {
                Ok(res) => state.push_feed(
                    FeedKind::Plan,
                    format!("PR DRAFT · {} (push=false)", res.title),
                    res.body_markdown,
                ),
                Err(err) => state.push_feed(FeedKind::Error, "PR DRAFT ERROR", err.to_string()),
            }
        }
        SlashCommand::SwarmRefresh => match client.swarm_projection().await {
            Ok(sw) => {
                state.push_feed(
                    FeedKind::Engine,
                    "SWARM PROJECTION",
                    format!(
                        "online={} run={} wr_idle={} ro_idle={} needs_human={} stopped={}",
                        sw.online,
                        sw.running_jobs,
                        sw.free_writer_idle,
                        sw.free_readonly_idle,
                        sw.needs_human_count,
                        sw.stopped_count
                    ),
                );
                state.swarm_projection = Some(sw);
            }
            Err(err) => state.push_feed(FeedKind::Error, "SWARM ERROR", err.to_string()),
        },
        SlashCommand::Slots => match client.healthy_slots().await {
            Ok(resp) => {
                let body = format_healthy_slots_report(&resp);
                let title = if resp.standalone_mode || !resp.online {
                    "HEALTHY SLOTS · STANDALONE"
                } else {
                    "HEALTHY SLOTS"
                };
                state.status_line = if resp.standalone_mode {
                    "Slots: standalone_mode (:4771 offline)".to_string()
                } else {
                    let wr_n = resp.writer.as_ref().map_or(0, |w| w.healthy_slots.len());
                    let ex_n = resp.writer.as_ref().map_or(0, |w| w.exclude_slots.len());
                    format!("Slots: {wr_n} healthy writer(s), {ex_n} excluded")
                };
                state.healthy_slots = Some(resp);
                state.push_feed(FeedKind::Engine, title, body);
            }
            Err(err) => state.push_feed(FeedKind::Error, "SLOTS ERROR", err.to_string()),
        },
        SlashCommand::Race => {
            let fetched = match client.latest_race_report(session_id).await {
                Ok(Some(rep)) => {
                    state.last_race_report = Some(rep.clone());
                    Some(rep)
                }
                Ok(None) => state.last_race_report.clone(),
                Err(err) => {
                    if let Some(cached) = state.last_race_report.clone() {
                        Some(cached)
                    } else {
                        state.push_feed(FeedKind::Error, "RACE ERROR", err.to_string());
                        return;
                    }
                }
            };
            let body = format_best_of_n_race_report(fetched.as_ref());
            let diff = fetched
                .as_ref()
                .and_then(|r| r.winner_unified_diff.clone())
                .filter(|d| !d.is_empty());
            state.push_feed_with_diff(FeedKind::Plan, "BEST-OF-N RACE", body, diff);
        }
        _ => {}
    }
}
