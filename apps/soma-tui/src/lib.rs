#![forbid(unsafe_code)]

//! Native pure-Rust terminal UI (`ratatui` + `crossterm`) for **Axon Soma**.

mod app;
mod client;
mod commands;
mod composer;
mod diff;
mod event_loop;
mod palette;
mod refs;
mod runner;
mod ui;
mod ux;

#[cfg(test)]
mod tests;

pub use app::*;
pub use client::*;
pub use commands::pool_v022::*;
pub use composer::*;
pub use diff::*;
pub use palette::*;
pub use refs::*;
pub use runner::{TuiLaunchOptions, run_tui};
pub use ui::*;
pub use ux::*;

use thiserror::Error;

/// Errors produced by `soma-tui` HTTP/SSE communication, URL checks, or terminal I/O.
#[derive(Debug, Error)]
pub enum TuiError {
    #[error("invalid bridge URL: {0}")]
    InvalidUrl(String),

    #[error("bridge HTTP error: {0}")]
    Http(String),

    #[error("bridge returned HTTP {status}: {body}")]
    HttpStatus { status: u16, body: String },

    #[error("decode error: {0}")]
    Decode(String),

    #[error("I/O error: {0}")]
    Io(String),

    #[error(transparent)]
    Soma(#[from] soma_core::SomaError),
}
