#![forbid(unsafe_code)]

//! Lumos background coordinator (`--daemon`).
//!
//! Owns the scheduler loop, Win32 event hooks, display HAL workers, and
//! Named Pipe JSON-RPC server without creating any GPU/GPUI context.

use lumos_core::config::LumosConfig;
use lumos_core::state::StateMachine;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum DaemonError {
    #[error("daemon runtime error: {0}")]
    Runtime(String),
    #[error("Win32 integration failed: {0}")]
    Win32(#[from] lumos_win32::Win32Error),
    #[error("display backend failed: {0}")]
    Display(#[from] lumos_display::DisplayError),
}

/// Starts the Lumos background daemon (full event loop wired in Sprint 3).
pub fn run_daemon() -> Result<(), DaemonError> {
    let _config = LumosConfig::default();
    let _state = StateMachine::new();
    let pipe = lumos_win32::ipc_pipe_name();
    tracing::info!(
        pipe_name = pipe,
        "Lumos daemon initialized (Sprint 3 event loop pending)"
    );
    Ok(())
}
