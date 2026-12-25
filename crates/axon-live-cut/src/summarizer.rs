use std::fmt;

use axon_protocol::CanonicalSegment;
use serde::{Deserialize, Serialize};

use crate::LiveCutError;

const MAX_KEY_POINTS: usize = 12;
const MAX_KEY_POINT_CHARS: usize = 160;
const MIN_SUMMARY_BYTES: usize = 128;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FoldSummaryRequest {
    pub session_id: String,
    pub turn_index: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_hint: Option<String>,
    pub segments: Vec<CanonicalSegment>,
    pub max_summary_bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FoldSummaryResult {
    pub title: String,
    pub summary: String,
    #[serde(default)]
    pub key_points: Vec<String>,
}

pub trait CancelSignal: fmt::Debug + Send + Sync {
    fn is_cancelled(&self) -> bool;
}

#[derive(Debug, Clone, Default)]
pub struct AtomicCancelSignal(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl AtomicCancelSignal {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, std::sync::atomic::Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::Acquire)
    }
}

impl CancelSignal for AtomicCancelSignal {
    fn is_cancelled(&self) -> bool {
        self.is_cancelled()
    }
}

pub(crate) fn check_cancel(cancel: Option<&dyn CancelSignal>) -> Result<(), LiveCutError> {
    if cancel.is_some_and(CancelSignal::is_cancelled) {
        return Err(LiveCutError::CancelledByUser);
    }
    Ok(())
}

pub trait FoldSummarizer: fmt::Debug + Send + Sync {
    fn summarize_fold_cancellable(
        &self,
        req: &FoldSummaryRequest,
        cancel: Option<&dyn CancelSignal>,
    ) -> Result<FoldSummaryResult, LiveCutError> {
        check_cancel(cancel)?;
        self.summarize_fold(req)
    }

    fn summarize_fold(&self, req: &FoldSummaryRequest) -> Result<FoldSummaryResult, LiveCutError>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct DeterministicLocalSummarizer;

impl FoldSummarizer for DeterministicLocalSummarizer {
    fn summarize_fold(&self, req: &FoldSummaryRequest) -> Result<FoldSummaryResult, LiveCutError> {
        self.summarize_fold_cancellable(req, None)
    }

    fn summarize_fold_cancellable(
        &self,
        req: &FoldSummaryRequest,
        cancel: Option<&dyn CancelSignal>,
    ) -> Result<FoldSummaryResult, LiveCutError> {
        check_cancel(cancel)?;
        let title = req
            .title_hint
            .as_deref()
            .map(normalize_single_line)
            .filter(|hint| !hint.is_empty())
            .unwrap_or_else(|| format!("folded-turn-{}", req.turn_index));

        let key_points: Vec<String> = req
            .segments
            .iter()
            .take(MAX_KEY_POINTS)
            .map(|seg| {
                check_cancel(cancel)?;
                let excerpt = normalize_single_line(&seg.content);
                let raw_point = if excerpt.is_empty() {
                    format!("[{:?}:{}]", seg.kind, seg.segment_id)
                } else {
                    format!("[{:?}:{}] {excerpt}", seg.kind, seg.segment_id)
                };
                Ok(truncate_chars(&raw_point, MAX_KEY_POINT_CHARS))
            })
            .collect::<Result<_, LiveCutError>>()?;
        check_cancel(cancel)?;

        let max_bytes = req.max_summary_bytes.max(MIN_SUMMARY_BYTES);
        let mut raw_summary = format!(
            "[fold-summary title={title} turn={} segments={}]",
            req.turn_index,
            req.segments.len()
        );
        for point in &key_points {
            raw_summary.push('\n');
            raw_summary.push_str("- ");
            raw_summary.push_str(point);
        }
        let summary = truncate_utf8_bytes(&raw_summary, max_bytes);

        Ok(FoldSummaryResult {
            title,
            summary,
            key_points,
        })
    }
}

fn normalize_single_line(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(input: &str, max_chars: usize) -> String {
    match input.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => input[..byte_idx].to_string(),
        None => input.to_string(),
    }
}

fn truncate_utf8_bytes(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    input[..end].to_string()
}

#[cfg(test)]
mod tests {
    use axon_protocol::{CanonicalSegment, SegmentKind, TrustTier};

    use super::{
        DeterministicLocalSummarizer, FoldSummarizer, FoldSummaryRequest, FoldSummaryResult,
    };

    fn make_seg(id: &str, kind: SegmentKind, content: &str) -> CanonicalSegment {
        CanonicalSegment::new(id, kind, TrustTier::User, false, content, Vec::new())
    }

    #[test]
    fn deterministic_summarizer_title_and_key_points_cap() {
        let segments: Vec<CanonicalSegment> = (0..15)
            .map(|i| {
                make_seg(
                    &format!("seg-{i}"),
                    SegmentKind::UserMessage,
                    &format!("line1\nline2\titem {i} {}", "x".repeat(200)),
                )
            })
            .collect();

        let req = FoldSummaryRequest {
            session_id: "sess-1".to_string(),
            turn_index: 7,
            title_hint: None,
            segments,
            max_summary_bytes: 4096,
        };

        let summarizer: Box<dyn FoldSummarizer> = Box::new(DeterministicLocalSummarizer);
        let result = summarizer.summarize_fold(&req).expect("summarize");

        assert_eq!(result.title, "folded-turn-7");
        assert_eq!(result.key_points.len(), 12);
        for (i, kp) in result.key_points.iter().enumerate() {
            assert!(kp.starts_with(&format!("[UserMessage:seg-{i}] ")));
            assert!(!kp.contains('\n'));
            assert!(!kp.contains('\r'));
            assert!(kp.chars().count() <= 160);
        }
        assert!(result.summary.len() <= 4096);
    }

    #[test]
    fn deterministic_summarizer_utf8_safe_and_min_bytes_floor() {
        let segments = vec![
            make_seg("zh-1", SegmentKind::ToolOutput, &"汉字测试🚀".repeat(80)),
            make_seg(
                "zh-2",
                SegmentKind::AssistantMessage,
                &"摘要内容✨".repeat(80),
            ),
        ];

        let req = FoldSummaryRequest {
            session_id: "sess-utf8".to_string(),
            turn_index: 3,
            title_hint: Some("  custom\ntitle  ".to_string()),
            segments,
            max_summary_bytes: 16,
        };

        let result = DeterministicLocalSummarizer
            .summarize_fold(&req)
            .expect("summarize");

        assert_eq!(result.title, "custom title");
        assert_eq!(result.key_points.len(), 2);
        for kp in &result.key_points {
            assert!(kp.chars().count() <= 160);
            assert!(!kp.contains('\n'));
        }
        assert!(result.summary.len() <= 128);
        assert!(!result.summary.is_empty());
    }

    #[test]
    fn serde_roundtrip_respects_title_hint_skip() {
        let req = FoldSummaryRequest {
            session_id: "sess-serde".to_string(),
            turn_index: 1,
            title_hint: None,
            segments: Vec::new(),
            max_summary_bytes: 256,
        };
        let json = serde_json::to_string(&req).expect("serialize req");
        assert!(!json.contains("title_hint"));
        let decoded: FoldSummaryRequest = serde_json::from_str(&json).expect("deserialize req");
        assert_eq!(decoded, req);

        let res = FoldSummaryResult {
            title: "t".to_string(),
            summary: "s".to_string(),
            key_points: vec!["kp".to_string()],
        };
        let res_json = serde_json::to_string(&res).expect("serialize res");
        let res_decoded: FoldSummaryResult =
            serde_json::from_str(&res_json).expect("deserialize res");
        assert_eq!(res_decoded, res);
    }
}
