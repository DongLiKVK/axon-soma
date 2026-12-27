use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::Deserialize;
use tokio::sync::Notify;
use tokio::time::timeout;

/// Default timeout before `--auto-exit` shuts down when no window ever sends a heartbeat.
pub(super) const DEFAULT_STARTUP_CONNECT_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Debug, Default)]
pub(super) struct WindowLifecycle {
    windows: Mutex<HashMap<String, Instant>>,
    ever_connected: AtomicBool,
    changed: Notify,
}

impl WindowLifecycle {
    pub(super) fn record_heartbeat(&self, window_id: &str) {
        let mut map = self.windows.lock().unwrap_or_else(|e| e.into_inner());
        map.insert(window_id.to_string(), Instant::now());
        self.ever_connected.store(true, Ordering::Release);
        drop(map);
        self.changed.notify_waiters();
    }

    pub(super) fn record_closed(&self, window_id: &str) {
        let mut map = self.windows.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(window_id);
        drop(map);
        self.changed.notify_waiters();
    }

    fn active_count(&self, stale_after: Duration) -> usize {
        let now = Instant::now();
        let mut map = self.windows.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, last_seen| now.duration_since(*last_seen) <= stale_after);
        map.len()
    }

    pub(super) async fn wait_for_all_windows_closed(
        &self,
        grace_period: Duration,
        stale_after: Duration,
    ) {
        self.wait_for_all_windows_closed_with_startup_timeout(
            grace_period,
            stale_after,
            DEFAULT_STARTUP_CONNECT_TIMEOUT,
        )
        .await;
    }

    pub(super) async fn wait_for_all_windows_closed_with_startup_timeout(
        &self,
        grace_period: Duration,
        stale_after: Duration,
        startup_timeout: Duration,
    ) {
        let started = Instant::now();
        loop {
            while !self.ever_connected.load(Ordering::Acquire) {
                let elapsed = started.elapsed();
                if elapsed >= startup_timeout {
                    return;
                }
                let wait_for = (startup_timeout - elapsed).min(Duration::from_secs(1));
                let notified = self.changed.notified();
                let _ = timeout(wait_for, notified).await;
            }

            while self.active_count(stale_after) > 0 {
                let notified = self.changed.notified();
                let _ = timeout(Duration::from_secs(1), notified).await;
            }

            let notified = self.changed.notified();
            let _ = timeout(grace_period, notified).await;
            if self.ever_connected.load(Ordering::Acquire) && self.active_count(stale_after) == 0 {
                return;
            }
        }
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct WindowLifecyclePayload {
    #[serde(default)]
    pub(super) window_id: String,
}
