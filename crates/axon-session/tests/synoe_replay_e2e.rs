#![forbid(unsafe_code)]

use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use axon_protocol::{ProtocolVersion, SessionMode};
use axon_session::{
    DurableEventSink, InMemoryDurableSink, ReplayHubError, SessionReplayEvent, SessionReplayHub,
    SessionSnapshot, StorageHealth,
};
use serde_json::json;

fn sample_snapshot() -> SessionSnapshot {
    SessionSnapshot {
        session_id: "sess-synoe-1".to_string(),
        protocol_version: ProtocolVersion::CURRENT,
        model_id: "mock-model".to_string(),
        provider_id: "free-pool".to_string(),
        mode: SessionMode::WarmSession,
        last_seq: 1,
        confirmed_watermark: None,
        record_count: 1,
        active_compaction_id: None,
    }
}

#[test]
fn disconnect_catch_up_replays_all_committed_events_in_order() {
    let hub = SessionReplayHub::new(sample_snapshot(), 1, Box::new(InMemoryDurableSink::new()));

    let sub = hub.subscribe(8);
    let e2 = hub
        .publish_event("task.started", json!({"task_id": "t-1"}), 100)
        .unwrap();
    let e3 = hub
        .publish_event("task.progress", json!({"step": 1}), 101)
        .unwrap();
    assert_eq!(e2.seq, 2);
    assert_eq!(e3.seq, 3);
    assert_eq!(sub.try_recv().unwrap().seq, 2);
    assert_eq!(sub.try_recv().unwrap().seq, 3);

    // Simulate UI disconnect by dropping subscription while events continue committing.
    drop(sub);
    let e4 = hub
        .publish_event("task.progress", json!({"step": 2}), 102)
        .unwrap();
    let e5 = hub
        .publish_event("task.completed", json!({"ok": true}), 103)
        .unwrap();
    assert_eq!(e4.seq, 4);
    assert_eq!(e5.seq, 5);

    // Reconnect and catch up since last seen sequence (3).
    let missed = hub.catch_up_since(3);
    assert_eq!(missed.len(), 2);
    assert_eq!(missed[0].seq, 4);
    assert_eq!(missed[1].seq, 5);

    let snap = hub.snapshot();
    assert_eq!(snap.last_seq, 5);
    assert_eq!(snap.record_count, 5);
}

#[test]
fn slow_subscriber_never_blocks_publisher_or_stop_channel() {
    let hub = SessionReplayHub::new(sample_snapshot(), 1, Box::new(InMemoryDurableSink::new()));

    // Tiny buffer that will immediately fill up without draining.
    let slow_sub = hub.subscribe(2);
    let fast_sub = hub.subscribe(16);
    let stop_rx = hub.subscribe_stop(4);

    for i in 0..10u64 {
        hub.publish_event("task.progress", json!({"i": i}), 200 + i)
            .unwrap();
    }

    // Slow subscriber dropped 8 events but never blocked publication.
    assert_eq!(slow_sub.dropped_count(), 8);
    assert_eq!(fast_sub.dropped_count(), 0);

    // Stop confirmation delivers immediately on the independent stop channel.
    let start = Instant::now();
    let stop = hub.confirm_stop("user_stop", 999);
    assert!(start.elapsed() < Duration::from_millis(100));
    assert_eq!(stop.stop_confirmed_at_ms, 999);

    let received_stop = stop_rx.recv_timeout(Duration::from_millis(100)).unwrap();
    assert_eq!(received_stop, stop);
    assert!(hub.is_stopped());
    assert!(matches!(
        hub.admit_execution(1),
        Err(ReplayHubError::SessionStopped {
            stop_confirmed_at_ms: 999,
            ..
        })
    ));

    // Slow subscriber can still recover every single committed event via catch_up_since.
    let caught_up = hub.catch_up_since(1);
    assert_eq!(caught_up.len(), 10);
    assert_eq!(caught_up.first().unwrap().seq, 2);
    assert_eq!(caught_up.last().unwrap().seq, 11);
}

#[derive(Debug)]
struct BlockingSink {
    entered_tx: mpsc::Sender<()>,
    release_rx: Mutex<mpsc::Receiver<()>>,
    fail_with: Option<String>,
    events: Arc<Mutex<Vec<SessionReplayEvent>>>,
}

impl DurableEventSink for BlockingSink {
    fn append(&mut self, event: &SessionReplayEvent) -> Result<(), String> {
        let _ = self.entered_tx.send(());
        let _ = self
            .release_rx
            .lock()
            .expect("release lock")
            .recv_timeout(Duration::from_secs(5));
        if let Some(ref reason) = self.fail_with {
            return Err(reason.clone());
        }
        self.events.lock().expect("events lock").push(event.clone());
        Ok(())
    }
}

#[test]
fn stop_completes_without_waiting_for_blocked_disk_flush_u04() {
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let sink = BlockingSink {
        entered_tx,
        release_rx: Mutex::new(release_rx),
        fail_with: Some("disk full".to_string()),
        events: Arc::new(Mutex::new(Vec::new())),
    };

    let hub = Arc::new(SessionReplayHub::new(sample_snapshot(), 1, Box::new(sink)));
    let stop_rx = hub.subscribe_stop(4);

    let hub_writer = Arc::clone(&hub);
    let writer =
        thread::spawn(move || hub_writer.publish_event("task.write", json!({"n": 1}), 500));

    // Wait until the writer thread is actively blocked inside the durable sink flush.
    entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

    // Stop MUST succeed immediately while the disk write is still stalled.
    let stop_start = Instant::now();
    let confirmed = hub.confirm_stop("storage_stall_stop", 510);
    assert!(stop_start.elapsed() < Duration::from_millis(100));
    assert_eq!(confirmed.stop_confirmed_at_ms, 510);
    assert_eq!(
        stop_rx.recv_timeout(Duration::from_millis(100)).unwrap(),
        confirmed
    );
    assert!(matches!(
        hub.admit_execution(1),
        Err(ReplayHubError::SessionStopped { .. })
    ));

    // Release the stalled disk write and verify the failure flips storage health cleanly.
    release_tx.send(()).unwrap();
    let write_err = writer.join().unwrap().unwrap_err();
    assert_eq!(
        write_err,
        ReplayHubError::StorageUnavailable {
            reason: "disk full".to_string()
        }
    );
    assert_eq!(
        hub.storage_health(),
        StorageHealth::Unavailable {
            reason: "disk full".to_string()
        }
    );
    // Sequence did NOT advance for the failed write.
    assert_eq!(hub.snapshot().last_seq, 1);
    assert!(hub.catch_up_since(1).is_empty());
}

#[test]
fn storage_failure_halts_execution_and_recovery_restores_admission() {
    let hub = SessionReplayHub::new(sample_snapshot(), 1, Box::new(InMemoryDurableSink::new()));
    assert_eq!(hub.admit_execution(1), Ok(()));

    // Inject storage failure.
    hub.set_storage_health(StorageHealth::Unavailable {
        reason: "wal write error".to_string(),
    });
    assert!(matches!(
        hub.admit_execution(1),
        Err(ReplayHubError::StorageUnavailable { .. })
    ));
    assert!(matches!(
        hub.publish_event("task.blocked", json!({}), 300),
        Err(ReplayHubError::StorageUnavailable { .. })
    ));
    assert!(matches!(
        hub.advance_generation(2),
        Err(ReplayHubError::StorageUnavailable { .. })
    ));

    // Stop still succeeds even while storage is unavailable.
    let stop = hub.confirm_stop("emergency_stop", 301);
    assert_eq!(stop.generation, 1);

    // Storage returns, but generation 1 stays stopped (no auto-resume!).
    hub.set_storage_health(StorageHealth::Healthy);
    assert!(matches!(
        hub.admit_execution(1),
        Err(ReplayHubError::SessionStopped { .. })
    ));

    // Explicit generation advance after recovery re-enables execution.
    assert_eq!(hub.advance_generation(2), Ok(2));
    assert!(!hub.is_stopped());
    assert!(matches!(
        hub.admit_execution(1),
        Err(ReplayHubError::InvalidGeneration {
            active: 2,
            actual: 1
        })
    ));
    assert_eq!(hub.admit_execution(2), Ok(()));

    let ev = hub
        .publish_event("task.resumed", json!({"gen": 2}), 400)
        .unwrap();
    assert_eq!(ev.seq, 2);
    assert_eq!(ev.generation, 2);
}
