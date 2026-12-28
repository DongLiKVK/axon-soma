//! Synoe session replay hub with bounded subscriber isolation and stop-before-flush.
//!
//! # Module Governance (§20.3)
//! - **Responsibility**: Wraps [`SessionSnapshot`] with monotonic event sequence numbering,
//!   a pluggable durable append hook, `catch_up_since(last_seq)` disconnect recovery, bounded
//!   per-subscriber channels, an independent non-blocking stop channel (`confirm_stop`), and
//!   storage-health fault injection (U04).
//! - **Single owner**: `crates/axon-session` (`synoe_replay`).
//! - **Allowed callers**: `soma-core`, `soma-desktop`, `axon-gateway` control adapters, and
//!   session replay test harnesses.
//! - **Failure modes**: Storage unavailable (halts new execution via `admit_execution`),
//!   slow/full subscriber (event dropped with lag counter; never blocks stop channel),
//!   stopped session (rejects new execution until explicit generation reset), sequence overflow.
//! - **Recovery command**: `cargo test -p axon-session --locked --offline --test synoe_replay_e2e`
//! - **Tests**: `crates/axon-session/tests/synoe_replay_e2e.rs`.

use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::SessionSnapshot;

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
/// the subscriber knows to call [`SessionReplayHub::catch_up_since`].
#[derive(Debug)]
pub struct EventSubscription {
    subscriber_id: u64,
    receiver: Receiver<SessionReplayEvent>,
    dropped: Arc<AtomicU64>,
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

#[derive(Debug)]
struct SubscriberEntry {
    sender: SyncSender<SessionReplayEvent>,
    dropped: Arc<AtomicU64>,
}

#[derive(Debug)]
struct StopState {
    session_id: String,
    generation: u64,
    confirmation: Option<StopConfirmation>,
    listeners: Vec<SyncSender<StopConfirmation>>,
}

#[derive(Debug)]
struct HubData {
    snapshot: SessionSnapshot,
    generation: u64,
    committed: VecDeque<SessionReplayEvent>,
    subscribers: Vec<SubscriberEntry>,
    next_subscriber_id: u64,
    sink: Box<dyn DurableEventSink>,
}

/// Thread-safe session replay coordinator reusing [`SessionSnapshot`].
///
/// Stop signaling (`stop_flag` + `stop_state`) lives behind locks completely independent from
/// `data` (which owns the durable append hook), guaranteeing [`SessionReplayHub::confirm_stop`]
/// never waits on disk flushes or slow subscribers (U04).
#[derive(Debug)]
pub struct SessionReplayHub {
    stop_flag: AtomicBool,
    storage_available: AtomicBool,
    storage_reason: Mutex<Option<String>>,
    stop_state: Mutex<StopState>,
    data: Mutex<HubData>,
}

impl SessionReplayHub {
    /// Creates a new replay hub initialized from an existing [`SessionSnapshot`].
    #[must_use]
    pub fn new(
        snapshot: SessionSnapshot,
        initial_generation: u64,
        sink: Box<dyn DurableEventSink>,
    ) -> Self {
        let generation = initial_generation.max(1);
        let session_id = snapshot.session_id.clone();
        Self {
            stop_flag: AtomicBool::new(false),
            storage_available: AtomicBool::new(true),
            storage_reason: Mutex::new(None),
            stop_state: Mutex::new(StopState {
                session_id,
                generation,
                confirmation: None,
                listeners: Vec::new(),
            }),
            data: Mutex::new(HubData {
                snapshot,
                generation,
                committed: VecDeque::new(),
                subscribers: Vec::new(),
                next_subscriber_id: 1,
                sink,
            }),
        }
    }

    /// Returns a clone of the current [`SessionSnapshot`].
    #[must_use]
    pub fn snapshot(&self) -> SessionSnapshot {
        let data = self.data.lock().expect("replay hub data mutex poisoned");
        data.snapshot.clone()
    }

    /// Returns the active generation without blocking on the durable sink.
    #[must_use]
    pub fn active_generation(&self) -> u64 {
        let stop = self
            .stop_state
            .lock()
            .expect("replay hub stop mutex poisoned");
        stop.generation
    }

    /// Returns the current [`StorageHealth`] without blocking on the durable sink.
    #[must_use]
    pub fn storage_health(&self) -> StorageHealth {
        if self.storage_available.load(Ordering::Acquire) {
            StorageHealth::Healthy
        } else {
            let reason = self
                .storage_reason
                .lock()
                .expect("storage reason mutex poisoned")
                .clone()
                .unwrap_or_else(|| "storage unavailable".to_string());
            StorageHealth::Unavailable { reason }
        }
    }

    /// Injects or updates storage health. Setting [`StorageHealth::Unavailable`] immediately
    /// blocks new execution admissions while leaving [`Self::confirm_stop`] unaffected.
    pub fn set_storage_health(&self, health: StorageHealth) {
        match health {
            StorageHealth::Healthy => {
                *self
                    .storage_reason
                    .lock()
                    .expect("storage reason mutex poisoned") = None;
                self.storage_available.store(true, Ordering::Release);
            }
            StorageHealth::Unavailable { reason } => {
                *self
                    .storage_reason
                    .lock()
                    .expect("storage reason mutex poisoned") = Some(reason);
                self.storage_available.store(false, Ordering::Release);
            }
        }
    }

    /// Returns `true` once [`Self::confirm_stop`] has been called for the active generation.
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        self.stop_flag.load(Ordering::Acquire)
    }

    /// Returns the active stop confirmation, if any.
    #[must_use]
    pub fn stop_confirmation(&self) -> Option<StopConfirmation> {
        let stop = self
            .stop_state
            .lock()
            .expect("replay hub stop mutex poisoned");
        stop.confirmation.clone()
    }

    /// Subscribes to the independent stop channel.
    #[must_use]
    pub fn subscribe_stop(&self, capacity: usize) -> Receiver<StopConfirmation> {
        let cap = capacity.max(1);
        let (tx, rx) = mpsc::sync_channel(cap);
        let mut stop = self
            .stop_state
            .lock()
            .expect("replay hub stop mutex poisoned");
        if let Some(ref existing) = stop.confirmation {
            let _ = tx.try_send(existing.clone());
        }
        stop.listeners.push(tx);
        rx
    }

    /// Subscribes to sequenced events with a bounded buffer.
    #[must_use]
    pub fn subscribe(&self, capacity: usize) -> EventSubscription {
        let cap = capacity.max(1);
        let (tx, rx) = mpsc::sync_channel(cap);
        let dropped = Arc::new(AtomicU64::new(0));
        let mut data = self.data.lock().expect("replay hub data mutex poisoned");
        let id = data.next_subscriber_id;
        data.next_subscriber_id += 1;
        data.subscribers.push(SubscriberEntry {
            sender: tx,
            dropped: Arc::clone(&dropped),
        });
        EventSubscription {
            subscriber_id: id,
            receiver: rx,
            dropped,
        }
    }

    /// Checks whether new execution may be admitted for `generation`.
    ///
    /// Does not block on the durable append sink.
    pub fn admit_execution(&self, generation: u64) -> Result<(), ReplayHubError> {
        if !self.storage_available.load(Ordering::Acquire) {
            let reason = self
                .storage_reason
                .lock()
                .expect("storage reason mutex poisoned")
                .clone()
                .unwrap_or_else(|| "storage unavailable".to_string());
            return Err(ReplayHubError::StorageUnavailable { reason });
        }

        let stop = self
            .stop_state
            .lock()
            .expect("replay hub stop mutex poisoned");
        if let Some(ref confirmed) = stop.confirmation {
            return Err(ReplayHubError::SessionStopped {
                stop_confirmed_at_ms: confirmed.stop_confirmed_at_ms,
                reason: confirmed.reason.clone(),
            });
        }
        if generation != stop.generation {
            return Err(ReplayHubError::InvalidGeneration {
                active: stop.generation,
                actual: generation,
            });
        }
        Ok(())
    }

    /// Immediately confirms stop on the independent stop channel WITHOUT waiting for disk flush
    /// or bounded event subscribers (U04).
    ///
    /// Calling `confirm_stop` more than once for the same generation returns the first
    /// confirmation idempotently.
    pub fn confirm_stop(&self, reason: impl Into<String>, timestamp_ms: u64) -> StopConfirmation {
        self.stop_flag.store(true, Ordering::Release);
        let mut stop = self
            .stop_state
            .lock()
            .expect("replay hub stop mutex poisoned");
        if let Some(ref existing) = stop.confirmation {
            return existing.clone();
        }
        let confirmation = StopConfirmation {
            session_id: stop.session_id.clone(),
            generation: stop.generation,
            stop_confirmed_at_ms: timestamp_ms,
            reason: reason.into(),
        };
        stop.confirmation = Some(confirmation.clone());
        stop.listeners.retain(|tx| {
            !matches!(
                tx.try_send(confirmation.clone()),
                Err(TrySendError::Disconnected(_))
            )
        });
        confirmation
    }

    /// Advances to a strictly higher generation after recovery, clearing any prior stop flag
    /// only when storage is healthy.
    pub fn advance_generation(&self, new_generation: u64) -> Result<u64, ReplayHubError> {
        if !self.storage_available.load(Ordering::Acquire) {
            let reason = self
                .storage_reason
                .lock()
                .expect("storage reason mutex poisoned")
                .clone()
                .unwrap_or_else(|| "storage unavailable".to_string());
            return Err(ReplayHubError::StorageUnavailable { reason });
        }

        let mut stop = self
            .stop_state
            .lock()
            .expect("replay hub stop mutex poisoned");
        if new_generation <= stop.generation {
            return Err(ReplayHubError::InvalidGeneration {
                active: stop.generation,
                actual: new_generation,
            });
        }

        let mut data = self.data.lock().expect("replay hub data mutex poisoned");
        stop.generation = new_generation;
        stop.confirmation = None;
        data.generation = new_generation;
        self.stop_flag.store(false, Ordering::Release);
        Ok(new_generation)
    }

    /// Assigns the next sequence number, appends to the durable sink, updates the snapshot,
    /// and fan-outs non-blockingly to all bounded subscribers.
    ///
    /// If storage is unavailable or the sink fails, storage health transitions to
    /// [`StorageHealth::Unavailable`], sequence state is unchanged, and an error is returned.
    pub fn publish_event(
        &self,
        kind: impl Into<String>,
        payload: serde_json::Value,
        emitted_at_ms: u64,
    ) -> Result<SessionReplayEvent, ReplayHubError> {
        if !self.storage_available.load(Ordering::Acquire) {
            let reason = self
                .storage_reason
                .lock()
                .expect("storage reason mutex poisoned")
                .clone()
                .unwrap_or_else(|| "storage unavailable".to_string());
            return Err(ReplayHubError::StorageUnavailable { reason });
        }

        let mut data = self.data.lock().expect("replay hub data mutex poisoned");
        let next_seq = data
            .snapshot
            .last_seq
            .checked_add(1)
            .ok_or(ReplayHubError::SequenceOverflow)?;

        let event = SessionReplayEvent {
            seq: next_seq,
            session_id: data.snapshot.session_id.clone(),
            generation: data.generation,
            kind: kind.into(),
            payload,
            emitted_at_ms,
        };

        if let Err(reason) = data.sink.append(&event) {
            drop(data);
            self.set_storage_health(StorageHealth::Unavailable {
                reason: reason.clone(),
            });
            return Err(ReplayHubError::StorageUnavailable { reason });
        }

        data.snapshot.last_seq = next_seq;
        data.snapshot.record_count = data.snapshot.record_count.saturating_add(1);
        data.committed.push_back(event.clone());

        data.subscribers
            .retain(|sub| match sub.sender.try_send(event.clone()) {
                Ok(()) => true,
                Err(TrySendError::Full(_)) => {
                    sub.dropped.fetch_add(1, Ordering::Release);
                    true
                }
                Err(TrySendError::Disconnected(_)) => false,
            });

        Ok(event)
    }

    /// Returns every committed event with `seq > last_seq` in ascending sequence order.
    #[must_use]
    pub fn catch_up_since(&self, last_seq: u64) -> Vec<SessionReplayEvent> {
        let data = self.data.lock().expect("replay hub data mutex poisoned");
        data.committed
            .iter()
            .filter(|ev| ev.seq > last_seq)
            .cloned()
            .collect()
    }
}
