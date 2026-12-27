use std::path::Path;

use axon_protocol::SegmentKind;
use axon_session::{RolloutEvent, RolloutRecord};

const MAX_TITLE_CHARS: usize = 24;

/// Converts a workspace path to a display string without Windows verbatim (`\\?\`) prefixes.
#[must_use]
pub(super) fn normalize_workspace_display(path: &Path) -> String {
    strip_windows_verbatim(&path.display().to_string())
}

fn strip_windows_verbatim(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = trimmed.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        trimmed.to_string()
    }
}

fn compact_title(raw: &str) -> Option<String> {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    let mut chars = collapsed.chars();
    let head: String = chars.by_ref().take(MAX_TITLE_CHARS).collect();
    if chars.next().is_some() {
        Some(format!("{head}…"))
    } else {
        Some(head)
    }
}

fn parse_workspace_line(system_text: &str) -> Option<String> {
    for line in system_text.lines() {
        if let Some(rest) = line.trim().strip_prefix("- Workspace:") {
            let cleaned = strip_windows_verbatim(rest);
            if !cleaned.is_empty() {
                return Some(cleaned);
            }
        }
    }
    None
}

/// Extracts `(title, workspace_root)` from session rollout records.
/// - `title`: first non-empty user message, whitespace-collapsed and truncated to 24 chars + `…`.
/// - `workspace_root`: `- Workspace: <path>` line from the first system segment, verbatim-stripped.
pub(super) fn extract_session_metadata(
    records: &[RolloutRecord],
) -> (Option<String>, Option<String>) {
    let mut title: Option<String> = None;
    let mut workspace_root: Option<String> = None;

    for rec in records {
        if title.is_some() && workspace_root.is_some() {
            break;
        }
        if let RolloutEvent::TurnAppended { segments, .. } = &rec.event {
            for seg in segments {
                if title.is_none() && seg.kind == SegmentKind::UserMessage {
                    title = compact_title(&seg.content);
                } else if workspace_root.is_none() && seg.kind == SegmentKind::System {
                    workspace_root = parse_workspace_line(&seg.content);
                }
            }
        }
    }

    (title, workspace_root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axon_protocol::{CanonicalSegment, TrustTier};

    fn make_record(seq: u64, segments: Vec<CanonicalSegment>) -> RolloutRecord {
        RolloutRecord {
            seq,
            session_id: "chat-test".to_string(),
            timestamp_ms: 1_000,
            event: RolloutEvent::TurnAppended {
                turn_index: 1,
                segments,
            },
            record_sha256: "0".repeat(64),
        }
    }

    fn make_seg(id: &str, kind: SegmentKind, content: &str) -> CanonicalSegment {
        CanonicalSegment {
            segment_id: id.to_string(),
            kind,
            trust_tier: TrustTier::User,
            cacheable: false,
            content: content.to_string(),
            content_sha256: "0".repeat(64),
            tool_calls: Vec::new(),
            tool_call_id: None,
            tool_name: None,
            attachments: Vec::new(),
        }
    }

    #[test]
    fn extracts_cjk_title_with_truncation_and_workspace_root() {
        let records = vec![make_record(
            1,
            vec![
                make_seg(
                    "harness-system",
                    SegmentKind::System,
                    "You are Axon Soma.\nEnvironment:\n- OS: windows\n- Workspace: \\\\?\\D:\\DSH program\\axon-soma\n",
                ),
                make_seg(
                    "user-t1",
                    SegmentKind::UserMessage,
                    "  请帮我检查一下   \n  这个仓库的桌面端\t侧边栏为什么在窄屏下会出现截断和溢出问题呢  ",
                ),
            ],
        )];
        let (title, ws) = extract_session_metadata(&records);
        assert_eq!(ws.as_deref(), Some(r"D:\DSH program\axon-soma"));
        let t = title.expect("title");
        assert!(t.ends_with('…'), "expected ellipsis truncation: {t}");
        assert_eq!(t.chars().count(), MAX_TITLE_CHARS + 1);
        assert!(t.starts_with("请帮我检查一下 这个仓库的桌面端 侧边栏为什么在"));
    }

    #[test]
    fn short_title_keeps_full_text_and_normalizes_verbatim_path() {
        let records = vec![make_record(
            1,
            vec![make_seg(
                "user-t1",
                SegmentKind::UserMessage,
                "  你好  世界\n",
            )],
        )];
        let (title, ws) = extract_session_metadata(&records);
        assert_eq!(title.as_deref(), Some("你好 世界"));
        assert!(ws.is_none());
        assert_eq!(
            normalize_workspace_display(Path::new(r"\\?\D:\DSH program\axon-soma")),
            r"D:\DSH program\axon-soma"
        );
    }
}
