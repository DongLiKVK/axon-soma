use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::timeout;

/// Running handle to the loopback desktop workbench HTTP/1.1 + SSE server.
#[derive(Debug)]
pub struct DesktopServerHandle {
    addr: SocketAddr,
    auth_token: String,
    lifecycle: Arc<WindowLifecycle>,
    task: JoinHandle<()>,
}

impl DesktopServerHandle {
    pub(super) fn new(
        addr: SocketAddr,
        auth_token: String,
        lifecycle: Arc<WindowLifecycle>,
        task: JoinHandle<()>,
    ) -> Self {
        Self {
            addr,
            auth_token,
            lifecycle,
            task,
        }
    }

    /// Returns the bound local socket address.
    #[must_use]
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Returns the `http://<addr>` base URL.
    #[must_use]
    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Returns the per-launch session token accepted for `/v1/*` and `/desktop/*`.
    #[must_use]
    pub fn auth_token(&self) -> &str {
        &self.auth_token
    }

    /// Resolves once at least one desktop window has connected and all windows remain closed
    /// (or stale past `stale_after`) for `grace_period`, or if no window connects before the
    /// default startup timeout.
    pub async fn wait_for_all_windows_closed(&self, grace_period: Duration, stale_after: Duration) {
        self.lifecycle
            .wait_for_all_windows_closed(grace_period, stale_after)
            .await;
    }

    /// Same as [`Self::wait_for_all_windows_closed`], with an explicit `startup_timeout` before
    /// exiting when no window ever connects.
    pub async fn wait_for_all_windows_closed_with_startup_timeout(
        &self,
        grace_period: Duration,
        stale_after: Duration,
        startup_timeout: Duration,
    ) {
        self.lifecycle
            .wait_for_all_windows_closed_with_startup_timeout(
                grace_period,
                stale_after,
                startup_timeout,
            )
            .await;
    }

    /// Records that a desktop window closed so the `WindowLifecycle` watchdog can trigger exit.
    pub fn notify_window_closed(&self, window_id: &str) {
        self.lifecycle.record_closed(window_id);
    }

    /// Aborts the background accept loop without consuming `self`.
    pub fn abort(&self) {
        self.task.abort();
    }

    /// Immediately stops the background accept loop.
    pub fn shutdown(self) {
        self.task.abort();
    }
}

impl Drop for DesktopServerHandle {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Default timeout before `--auto-exit` shuts down when no window ever sends a heartbeat.
pub(super) const DEFAULT_STARTUP_CONNECT_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Debug, Default)]
pub(crate) struct WindowLifecycle {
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
