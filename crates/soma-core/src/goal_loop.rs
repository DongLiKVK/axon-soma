//! Persistent goal loop state machine store (populated by W3-A).

use std::path::PathBuf;

use crate::SomaError;

/// Placeholder goal loop store created during Wave 3 Stage-0 scaffold.
#[derive(Debug)]
pub struct GoalLoopStore {
    data_dir: PathBuf,
}

impl GoalLoopStore {
    /// Opens or initializes the goal loop store under `data_dir`.
    pub fn open(data_dir: PathBuf) -> Result<Self, SomaError> {
        Ok(Self { data_dir })
    }

    /// Returns the backing directory path for goal loop storage.
    #[must_use]
    pub fn data_dir(&self) -> &PathBuf {
        &self.data_dir
    }
}
