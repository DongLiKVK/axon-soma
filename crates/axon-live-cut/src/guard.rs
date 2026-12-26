use axon_session::CompactionTerminalStatus;

use crate::LiveCutError;
use crate::summarizer::{CancelSignal, check_cancel};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionCircuitBreaker {
    pub consecutive_failures: u32,
    pub max_consecutive_failures: u32,
    pub thrash_count: u32,
    pub max_thrash_count: u32,
    pub user_cancel_count: u64,
}

impl Default for CompactionCircuitBreaker {
    fn default() -> Self {
        Self::new(3, 3)
    }
}

impl CompactionCircuitBreaker {
    pub fn new(max_failures: u32, max_thrash: u32) -> Self {
        Self {
            consecutive_failures: 0,
            max_consecutive_failures: max_failures.max(1),
            thrash_count: 0,
            max_thrash_count: max_thrash.max(1),
            user_cancel_count: 0,
        }
    }

    pub fn is_open(&self) -> bool {
        self.consecutive_failures >= self.max_consecutive_failures
            || self.thrash_count >= self.max_thrash_count
    }

    pub fn check_allowed(&self) -> Result<(), LiveCutError> {
        if self.is_open() {
            return Err(LiveCutError::CircuitBreakerOpen {
                consecutive_failures: self.consecutive_failures,
                max_failures: self.max_consecutive_failures,
            });
        }
        Ok(())
    }

    pub fn record_outcome(&mut self, status: CompactionTerminalStatus, was_thrash: bool) {
        match status {
            CompactionTerminalStatus::CancelledByUser => {
                self.user_cancel_count = self.user_cancel_count.saturating_add(1);
                return;
            }
            CompactionTerminalStatus::Succeeded => self.consecutive_failures = 0,
            _ => self.consecutive_failures = self.consecutive_failures.saturating_add(1),
        }
        self.thrash_count = if was_thrash {
            self.thrash_count.saturating_add(1)
        } else {
            0
        };
    }

    pub fn reset(&mut self) {
        *self = Self::new(self.max_consecutive_failures, self.max_thrash_count);
    }
}

#[derive(Debug, Default)]
pub struct CompactionLock(std::sync::Mutex<Option<String>>);

impl CompactionLock {
    pub fn new() -> Self {
        Self::default()
    }

    fn holder(&self) -> std::sync::MutexGuard<'_, Option<String>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn is_locked(&self) -> bool {
        self.holder().is_some()
    }

    pub fn try_acquire(
        &self,
        id: impl Into<String>,
    ) -> Result<CompactionLockGuard<'_>, LiveCutError> {
        let id = id.into();
        let mut holder = self.holder();
        if let Some(active) = holder.as_ref() {
            return Err(LiveCutError::CompactionLocked(active.clone()));
        }
        *holder = Some(id.clone());
        Ok(CompactionLockGuard { lock: self, id })
    }
}

#[derive(Debug)]
pub struct CompactionLockGuard<'a> {
    lock: &'a CompactionLock,
    id: String,
}

impl CompactionLockGuard<'_> {
    pub fn compaction_id(&self) -> &str {
        &self.id
    }
}

impl Drop for CompactionLockGuard<'_> {
    fn drop(&mut self) {
        *self.lock.holder() = None;
    }
}

#[derive(Debug)]
pub struct CompactionClosureOutcome<T> {
    pub status: CompactionTerminalStatus,
    pub result: Result<T, LiveCutError>,
    pub closure_error: Option<LiveCutError>,
    pub lock_released: bool,
}

/// Admission errors precede the event lifecycle. Once admitted, even a panicking
/// worker gets a terminal event before the panic resumes.
pub fn run_compaction_with_guaranteed_closure<T, F, C>(
    lock: &CompactionLock,
    breaker: &mut CompactionCircuitBreaker,
    compaction_id: impl Into<String>,
    cancel: Option<&dyn CancelSignal>,
    work: F,
    close_event: C,
) -> Result<CompactionClosureOutcome<T>, LiveCutError>
where
    F: FnOnce() -> Result<T, LiveCutError>,
    C: FnOnce(CompactionTerminalStatus) -> Result<(), LiveCutError>,
{
    use CompactionTerminalStatus as Status;
    use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

    breaker.check_allowed()?;
    let guard = lock.try_acquire(compaction_id)?;
    let work_result = catch_unwind(AssertUnwindSafe(|| {
        check_cancel(cancel)?;
        let value = work()?;
        check_cancel(cancel)?;
        Ok(value)
    }));
    let status = match &work_result {
        Ok(Ok(_)) => Status::Succeeded,
        Ok(Err(LiveCutError::CancelledByUser)) => Status::CancelledByUser,
        Ok(Err(LiveCutError::TimedOut { .. })) => Status::TimedOut,
        _ => Status::PersistError,
    };
    let closed = catch_unwind(AssertUnwindSafe(|| close_event(status)));
    let status = if status != Status::CancelledByUser && !matches!(closed, Ok(Ok(()))) {
        Status::PersistError
    } else {
        status
    };
    breaker.record_outcome(status, false);
    drop(guard);
    Ok(CompactionClosureOutcome {
        status,
        result: work_result.unwrap_or_else(|err| resume_unwind(err)),
        closure_error: closed.unwrap_or_else(|err| resume_unwind(err)).err(),
        lock_released: true,
    })
}
