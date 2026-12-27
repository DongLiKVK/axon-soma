//! Per-session bounded SSE event replay ring buffer and monotonic event IDs.

use std::collections::{HashMap, VecDeque};

use parking_lot::Mutex;

use crate::BridgeEvent;

/// Default maximum number of retained events per session ring buffer.
pub const DEFAULT_MAX_EVENTS_PER_SESSION: usize = 512;

/// Default maximum serialized byte size retained per session ring buffer (2 MiB).
pub const DEFAULT_MAX_BYTES_PER_SESSION: usize = 2 * 1024 * 1024;

/// Result of replaying buffered session events after a client cursor (`last_event_id`).
#[derive(Debug, Clone, PartialEq)]
pub struct ReplayOutcome {
    pub events: Vec<(u64, BridgeEvent)>,
    pub truncated: bool,
    pub oldest_event_id: Option<u64>,
    pub latest_event_id: Option<u64>,
}

#[derive(Debug, Clone)]
struct ReplayEntry {
    event_id: u64,
    bytes: usize,
    event: BridgeEvent,
}

#[derive(Debug, Default)]
struct SessionRing {
    entries: VecDeque<ReplayEntry>,
    total_bytes: usize,
    evicted_through_id: Option<u64>,
    latest_event_id: Option<u64>,
}

impl SessionRing {
    fn push(
        &mut self,
        event_id: u64,
        bytes: usize,
        event: BridgeEvent,
        max_events: usize,
        max_bytes: usize,
    ) {
        self.latest_event_id = Some(event_id);

        if max_events == 0 || bytes > max_bytes {
            while let Some(old) = self.entries.pop_front() {
                self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
            }
            self.evicted_through_id = Some(event_id);
            return;
        }

        while !self.entries.is_empty()
            && (self.entries.len() >= max_events
                || self.total_bytes.saturating_add(bytes) > max_bytes)
        {
            if let Some(old) = self.entries.pop_front() {
                self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
                self.evicted_through_id = Some(old.event_id);
            }
        }

        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.entries.push_back(ReplayEntry {
            event_id,
            bytes,
            event,
        });
    }

    fn enforce_limits(&mut self, max_events: usize, max_bytes: usize) {
        while !self.entries.is_empty()
            && (self.entries.len() > max_events || self.total_bytes > max_bytes)
        {
            if let Some(old) = self.entries.pop_front() {
                self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
                self.evicted_through_id = Some(old.event_id);
            }
        }
    }

    fn oldest_event_id(&self) -> Option<u64> {
        self.entries.front().map(|e| e.event_id)
    }
}

#[derive(Debug)]
struct ReplayState {
    next_id: u64,
    max_events: usize,
    max_bytes: usize,
    sessions: HashMap<String, SessionRing>,
    global: SessionRing,
}

/// Thread-safe per-session bounded ring buffer assigning monotonic `u64` IDs to [`BridgeEvent`]s.
#[derive(Debug)]
pub struct SessionEventReplay {
    state: Mutex<ReplayState>,
}

impl Default for SessionEventReplay {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionEventReplay {
    /// Creates a replay store with default limits (512 events / 2 MiB per session).
    #[must_use]
    pub fn new() -> Self {
        Self::with_limits(
            DEFAULT_MAX_EVENTS_PER_SESSION,
            DEFAULT_MAX_BYTES_PER_SESSION,
        )
    }

    /// Creates a replay store with custom per-session event count and serialized byte caps.
    #[must_use]
    pub fn with_limits(max_events: usize, max_bytes: usize) -> Self {
        Self {
            state: Mutex::new(ReplayState {
                next_id: 1,
                max_events,
                max_bytes,
                sessions: HashMap::new(),
                global: SessionRing::default(),
            }),
        }
    }

    /// Updates per-session ring limits and trims any existing buffers exceeding the new caps.
    pub fn set_limits(&self, max_events: usize, max_bytes: usize) {
        let mut guard = self.state.lock();
        guard.max_events = max_events;
        guard.max_bytes = max_bytes;
        guard.global.enforce_limits(max_events, max_bytes);
        for ring in guard.sessions.values_mut() {
            ring.enforce_limits(max_events, max_bytes);
        }
    }

    /// Records `event` into its session ring (or the global ring for `"*"`) and returns its monotonic ID.
    pub fn record(&self, event: BridgeEvent) -> u64 {
        let serialized_bytes = serde_json::to_vec(&event).map_or(0, |buf| buf.len());
        let mut guard = self.state.lock();
        let event_id = guard.next_id;
        guard.next_id = guard.next_id.saturating_add(1);
        let max_events = guard.max_events;
        let max_bytes = guard.max_bytes;

        let sid = event.session_id();
        if sid == "*" {
            guard
                .global
                .push(event_id, serialized_bytes, event, max_events, max_bytes);
        } else {
            let sid_owned = sid.to_string();
            guard.sessions.entry(sid_owned).or_default().push(
                event_id,
                serialized_bytes,
                event,
                max_events,
                max_bytes,
            );
        }
        event_id
    }

    /// Replays all retained events for `session_id` (plus global `"*"` events) with `event_id > last_event_id`.
    #[must_use]
    pub fn replay_since(&self, session_id: &str, last_event_id: u64) -> ReplayOutcome {
        let guard = self.state.lock();
        let session_ring = guard.sessions.get(session_id);
        let global_ring = &guard.global;

        let oldest_event_id = merge_min(
            session_ring.and_then(SessionRing::oldest_event_id),
            global_ring.oldest_event_id(),
        );
        let latest_event_id = merge_max(
            session_ring.and_then(|r| r.latest_event_id),
            global_ring.latest_event_id,
        );

        let truncated = last_event_id > 0
            && (session_ring
                .and_then(|r| r.evicted_through_id)
                .is_some_and(|ev| ev > last_event_id)
                || session_ring.is_some_and(|r| {
                    r.evicted_through_id.is_some()
                        && r.oldest_event_id()
                            .is_some_and(|oldest| oldest > last_event_id.saturating_add(1))
                }));

        let mut events = Vec::new();
        if let Some(ring) = session_ring {
            for entry in &ring.entries {
                if entry.event_id > last_event_id {
                    events.push((entry.event_id, entry.event.clone()));
                }
            }
        }
        for entry in &global_ring.entries {
            if entry.event_id > last_event_id {
                events.push((entry.event_id, entry.event.clone()));
            }
        }
        events.sort_by_key(|(eid, _)| *eid);

        ReplayOutcome {
            events,
            truncated,
            oldest_event_id,
            latest_event_id,
        }
    }

    /// Returns `(oldest_event_id, latest_event_id)` currently tracked for `session_id`.
    #[must_use]
    pub fn session_bounds(&self, session_id: &str) -> (Option<u64>, Option<u64>) {
        let guard = self.state.lock();
        let session_ring = guard.sessions.get(session_id);
        let global_ring = &guard.global;
        let oldest = merge_min(
            session_ring.and_then(SessionRing::oldest_event_id),
            global_ring.oldest_event_id(),
        );
        let latest = merge_max(
            session_ring.and_then(|r| r.latest_event_id),
            global_ring.latest_event_id,
        );
        (oldest, latest)
    }
}

fn merge_min(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

fn merge_max(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.max(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

/// Formats a [`BridgeEvent`] with its monotonic `event_id` as an SSE frame.
#[must_use]
pub fn format_sse_frame(event_id: u64, event: &BridgeEvent) -> Option<String> {
    let json = serde_json::to_string(event).ok()?;
    Some(format!("id: {event_id}\nevent: bridge\ndata: {json}\n\n"))
}

/// Formats a `stream_resync_required` SSE notification frame when replay cannot cover a client cursor.
#[must_use]
pub fn format_resync_sse_frame(
    session_id: &str,
    oldest_event_id: Option<u64>,
    latest_event_id: Option<u64>,
) -> String {
    let payload = serde_json::json!({
        "type": "stream_resync_required",
        "session_id": session_id,
        "oldest_event_id": oldest_event_id,
        "latest_event_id": latest_event_id,
    });
    format!("event: bridge\ndata: {payload}\n\n")
}

/// Cloneable publisher routing every event through the replay ring and both broadcast channels.
#[derive(Debug, Clone)]
pub struct EventPublisher {
    replay: std::sync::Arc<SessionEventReplay>,
    id_tx: tokio::sync::broadcast::Sender<(u64, BridgeEvent)>,
    legacy_tx: tokio::sync::broadcast::Sender<BridgeEvent>,
}

impl EventPublisher {
    /// Creates a publisher backed by `replay`, `id_tx`, and `legacy_tx`.
    #[must_use]
    pub fn new(
        replay: std::sync::Arc<SessionEventReplay>,
        id_tx: tokio::sync::broadcast::Sender<(u64, BridgeEvent)>,
        legacy_tx: tokio::sync::broadcast::Sender<BridgeEvent>,
    ) -> Self {
        Self {
            replay,
            id_tx,
            legacy_tx,
        }
    }

    /// Assigns a monotonic ID, records `event` in the replay ring, and fans out to subscribers.
    pub fn send(&self, event: BridgeEvent) -> u64 {
        let id = self.replay.record(event.clone());
        let _ = self.id_tx.send((id, event.clone()));
        let _ = self.legacy_tx.send(event);
        id
    }
}

/// Parses a client resume cursor from the `Last-Event-ID` header first, falling back to `?last_event_id=<u64>`.
#[must_use]
pub fn parse_last_event_id(header_val: Option<&str>, query_str: &str) -> Option<u64> {
    if let Some(id) = header_val
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse::<u64>().ok())
    {
        return Some(id);
    }
    let query = query_str.strip_prefix('?').unwrap_or(query_str);
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        if let Some((k, v)) = pair.split_once('=')
            && k == "last_event_id"
            && let Ok(id) = v.trim().parse::<u64>()
        {
            return Some(id);
        }
    }
    None
}
