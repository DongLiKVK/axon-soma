//! Public types and capacity defaults for session replay.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Default bounded capacity for each subscriber's event channel.
pub const DEFAULT_SUBSCRIBER_CAPACITY: usize = 32;

/// Default bounded capacity for the independent stop notification channel.
pub const DEFAULT_STOP_CHANNEL_CAPACITY: usize = 16;

/// Storage health indicator driving execution admission (U04).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StorageHealth {
    Healthy,
    Unavailable { reason: String },
}

impl StorageHealth {
    /// Returns `true` when durable storage is accepting writes.
    #[must_use]
    pub const fn is_healthy(&self) -> bool {
        matches!(self, Self::Healthy)
    }
}

/// Sequenced event distributed by [`SessionReplayHub`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionReplayEvent {
    pub seq: u64,
    pub session_id: String,
    pub generation: u64,
    pub kind: String,
    pub payload: serde_json::Value,
    pub emitted_at_ms: u64,
}

/// Independent stop confirmation record emitted without waiting for disk flush or subscribers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopConfirmation {
    pub session_id: String,
    pub generation: u64,
    pub stop_confirmed_at_ms: u64,
    pub reason: String,
}

/// Errors returned by [`SessionReplayHub`] operations.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ReplayHubError {
    #[error("storage unavailable: {reason}")]
    StorageUnavailable { reason: String },

    #[error("execution halted: stop confirmed at {stop_confirmed_at_ms} ({reason})")]
    SessionStopped {
        stop_confirmed_at_ms: u64,
        reason: String,
    },

    #[error("invalid generation {actual}: active generation is {active}")]
    InvalidGeneration { active: u64, actual: u64 },

    #[error("sequence number overflow")]
    SequenceOverflow,
}

/// Hook for durably appending replay events before they are exposed to subscribers.
pub trait DurableEventSink: Send + fmt::Debug {
    /// Persists `event`. Returning `Err` transitions hub storage health to `Unavailable`.
    fn append(&mut self, event: &SessionReplayEvent) -> Result<(), String>;
}

/// Fault-injectable in-memory durable sink for deterministic tests and simulations.
#[derive(Debug, Clone)]
pub struct InMemoryDurableSink {
    events: Vec<SessionReplayEvent>,
    health: StorageHealth,
}

impl Default for InMemoryDurableSink {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryDurableSink {
    /// Creates a healthy in-memory sink.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            events: Vec::new(),
            health: StorageHealth::Healthy,
        }
    }

    /// Injects or clears a storage availability fault.
    pub fn set_health(&mut self, health: StorageHealth) {
        self.health = health;
    }

    /// Returns all events persisted so far in sequence order.
    #[must_use]
    pub fn persisted_events(&self) -> &[SessionReplayEvent] {
        &self.events
    }
}

impl DurableEventSink for InMemoryDurableSink {
    fn append(&mut self, event: &SessionReplayEvent) -> Result<(), String> {
        match &self.health {
            StorageHealth::Healthy => {
                self.events.push(event.clone());
                Ok(())
            }
            StorageHealth::Unavailable { reason } => Err(reason.clone()),
        }
    }
}

/// Handle for a bounded event subscriber.
///
/// If the hub overflows this subscriber's buffer, events are dropped rather than blocking
/// the publisher or stop channel, and [`EventSubscription::dropped_count`] is incremented so
/// the subscriber knows to call [`SessionReplayHub::catch_up_since`](super::SessionReplayHub::catch_up_since).
#[derive(Debug)]
pub struct EventSubscription {
    pub(super) subscriber_id: u64,
    pub(super) receiver: Receiver<SessionReplayEvent>,
    pub(super) dropped: Arc<AtomicU64>,
}

impl EventSubscription {
    /// Returns this subscriber's unique ID.
    #[must_use]
    pub const fn id(&self) -> u64 {
        self.subscriber_id
    }

    /// Attempts to receive the next event without blocking.
    pub fn try_recv(&self) -> Result<SessionReplayEvent, mpsc::TryRecvError> {
        self.receiver.try_recv()
    }

    /// Number of events dropped because this subscriber's bounded queue was full.
    #[must_use]
    pub fn dropped_count(&self) -> u64 {
        self.dropped.load(Ordering::Acquire)
    }

    /// Returns the underlying receiver for blocking reads in tests or UI loops.
    #[must_use]
    pub const fn receiver(&self) -> &Receiver<SessionReplayEvent> {
        &self.receiver
    }
}
