//! Persistent Cron and one-shot schedule store (populated by W3-A).

use std::path::PathBuf;

use crate::SomaError;

/// Placeholder schedule store created during Wave 3 Stage-0 scaffold.
#[derive(Debug)]
pub struct ScheduleStore {
    data_dir: PathBuf,
}

impl ScheduleStore {
    /// Opens or initializes the schedule store under `data_dir`.
    pub fn open(data_dir: PathBuf) -> Result<Self, SomaError> {
        Ok(Self { data_dir })
    }

    /// Returns the backing directory path for schedules storage.
    #[must_use]
    pub fn data_dir(&self) -> &PathBuf {
        &self.data_dir
    }
}
