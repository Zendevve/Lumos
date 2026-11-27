//! Windows OS integration layer for Lumos.
//!
//! Sprint 3 populates the hidden message-only event window, `SetWinEventHook`
//! foreground/fullscreen watcher, `tray-icon` + `muda`, `global-hotkey`,
//! autostart helper, and async Named Pipe JSON-RPC server/client.

use thiserror::Error;

/// Named global mutex ensuring only one `--daemon` instance runs per user session.
pub const DAEMON_MUTEX_NAME: &str = r"Global\LumosDaemonMutex";

/// Returns the Named Pipe endpoint shared with `--ui` and `cli`.
pub fn ipc_pipe_name() -> &'static str {
    lumos_core::ipc::IPC_PIPE_NAME
}

#[derive(Debug, Error)]
pub enum Win32Error {
    #[error("Win32 integration error: {0}")]
    Platform(String),
}
