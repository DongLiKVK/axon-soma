//! Error definitions for the Synoe Master Host.

use thiserror::Error;

/// Errors produced by the Synoe Master Host.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum MasterError {
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("unauthorized: {0}")]
    Unauthorized(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("blocked: {0}")]
    Blocked(String),
    #[error("reopen read-only mode active: {0}")]
    ReopenReadonly(String),
    #[error("budget violation: {0}")]
    Budget(String),
    #[error("authorization expired: {0}")]
    Expired(String),
    #[error("transport error: {0}")]
    Transport(String),
    #[error("serialization error: {0}")]
    Serialization(String),
    #[error("io error: {0}")]
    Io(String),
}
