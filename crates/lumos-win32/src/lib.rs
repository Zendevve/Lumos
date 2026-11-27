//! Windows OS integration layer for Lumos.
//!
//! Provides the hidden top-level power/display/session event window,
//! `SetWinEventHook` foreground/fullscreen watcher, `tray-icon` + `muda` system tray,
//! `global-hotkey` shortcuts, HKCU `Run` autostart, single-instance mutex,
//! console control handler, and async Named Pipe JSON-RPC server/client.

pub mod apps;
pub mod autostart;
pub mod flyout;
pub mod host;
pub mod hotkey;
pub mod pipe;
pub mod power_events;
pub mod tray;
pub mod ui_instance;
pub mod window_watch;

use thiserror::Error;

/// Named global mutex ensuring only one `--daemon` instance runs per user session.
pub const DAEMON_MUTEX_NAME: &str = r"Global\LumosDaemonMutex";

/// Returns the Named Pipe endpoint shared with `--ui` and `cli`.
pub fn ipc_pipe_name() -> &'static str {
    lumos_core::ipc::IPC_PIPE_NAME
}

#[derive(Debug, Error)]
pub enum Win32Error {
    #[error("another Lumos daemon instance is already running ({0})")]
    AlreadyRunning(String),
    #[error("Win32 integration error: {0}")]
    Platform(String),
    #[error("Named Pipe IPC error: {0}")]
    Ipc(String),
    #[error("IPC operation timed out: {0}")]
    Timeout(String),
}

/// Returns the system's current local UTC offset in seconds (accounting for DST).
pub fn local_utc_offset_seconds() -> i32 {
    #[cfg(windows)]
    {
        win::local_utc_offset_seconds()
    }
    #[cfg(not(windows))]
    {
        0
    }
}

/// Enables Per-Monitor v2 DPI awareness so Win32 window bounds, monitor rects, and
/// tray cursor coordinates use consistent physical screen pixels across DPI scaling.
pub fn enable_per_monitor_dpi_awareness() {
    #[cfg(windows)]
    {
        win::enable_per_monitor_dpi_awareness();
    }
}

/// Signal kind delivered by Windows `SetConsoleCtrlHandler`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsoleCtrlEvent {
    /// `CTRL_C_EVENT` or `CTRL_BREAK_EVENT`. Returning from the handler suppresses termination.
    Interrupt,
    /// `CTRL_CLOSE_EVENT`, `CTRL_LOGOFF_EVENT`, or `CTRL_SHUTDOWN_EVENT`.
    /// Windows terminates the process as soon as the handler returns, so cleanup must complete
    /// before the callback returns.
    Close,
}

/// RAII guard owning the Windows single-instance named mutex (`Global\LumosDaemonMutex`).
pub struct SingleInstanceMutex {
    #[cfg(windows)]
    _inner: win::WinMutexGuard,
}

impl SingleInstanceMutex {
    /// Attempts to acquire the named mutex `name`, failing with [`Win32Error::AlreadyRunning`]
    /// if another instance already holds it.
    pub fn acquire(name: &str) -> Result<Self, Win32Error> {
        #[cfg(windows)]
        {
            Ok(Self {
                _inner: win::WinMutexGuard::acquire(name)?,
            })
        }
        #[cfg(not(windows))]
        {
            let _ = name;
            Ok(Self {})
        }
    }

    /// Acquires the default global Lumos daemon mutex (`Global\LumosDaemonMutex`).
    pub fn acquire_default() -> Result<Self, Win32Error> {
        Self::acquire(DAEMON_MUTEX_NAME)
    }
}

/// RAII guard keeping a Windows `SetConsoleCtrlHandler` callback active until dropped.
pub struct ConsoleCtrlGuard {
    #[cfg(windows)]
    _inner: win::WinConsoleCtrlGuard,
}

/// Installs a console control signal handler (`SIGINT`/Ctrl+C, Ctrl+Break, close, logoff, shutdown).
pub fn install_console_ctrl_handler(
    on_signal: impl Fn(ConsoleCtrlEvent) + Send + Sync + 'static,
) -> Result<ConsoleCtrlGuard, Win32Error> {
    #[cfg(windows)]
    {
        Ok(ConsoleCtrlGuard {
            _inner: win::WinConsoleCtrlGuard::install(std::sync::Arc::new(on_signal))?,
        })
    }
    #[cfg(not(windows))]
    {
        let _ = on_signal;
        Ok(ConsoleCtrlGuard {})
    }
}

#[cfg(windows)]
mod win {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::sync::{Arc, Mutex, OnceLock};

    use windows::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, GetLastError, HANDLE,
    };
    use windows::Win32::System::Console::{
        CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT,
        SetConsoleCtrlHandler,
    };
    use windows::Win32::System::Threading::CreateMutexW;
    use windows::Win32::System::Time::{GetTimeZoneInformation, TIME_ZONE_INFORMATION};
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
    };
    use windows::core::{BOOL, PCWSTR};

    use crate::{ConsoleCtrlEvent, Win32Error};

    fn to_wide_null(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    pub struct WinMutexGuard {
        handle: HANDLE,
    }

    // SAFETY: Windows mutex handles can be owned and closed cleanly when dropped on the owning thread.
    // Note: `ReleaseMutex` must run on the thread that acquired ownership unless `bInitialOwner = false`
    // or wait-owned; to allow dropping from any thread cleanly without `ReleaseMutex` thread-affinity
    // restrictions, we acquire with `bInitialOwner = false` and rely on kernel handle reference counting!
    unsafe impl Send for WinMutexGuard {}

    impl WinMutexGuard {
        pub fn acquire(name: &str) -> Result<Self, Win32Error> {
            let wide = to_wide_null(name);
            // SAFETY: `wide` is null-terminated; kernel tracks existence via `ERROR_ALREADY_EXISTS`
            // and destroys the named mutex automatically once the final open handle closes.
            let res = unsafe { CreateMutexW(None, false, PCWSTR(wide.as_ptr())) };
            // SAFETY: Read `GetLastError()` immediately after `CreateMutexW`.
            let last_err = unsafe { GetLastError() };

            match res {
                Ok(handle) => {
                    if last_err == ERROR_ALREADY_EXISTS {
                        // SAFETY: Handle is valid but refers to pre-existing mutex; close immediately.
                        unsafe {
                            let _ = CloseHandle(handle);
                        }
                        return Err(Win32Error::AlreadyRunning(name.to_string()));
                    }
                    Ok(Self { handle })
                }
                Err(err) => {
                    if err.code().0 as u32 == (0x8007_0000 | ERROR_ACCESS_DENIED.0)
                        || last_err == ERROR_ACCESS_DENIED
                    {
                        return Err(Win32Error::AlreadyRunning(name.to_string()));
                    }
                    Err(Win32Error::Platform(format!(
                        "CreateMutexW('{name}') failed: {err}"
                    )))
                }
            }
        }
    }

    impl Drop for WinMutexGuard {
        fn drop(&mut self) {
            if !self.handle.is_invalid() && !self.handle.0.is_null() {
                // SAFETY: `self.handle` was opened with `bInitialOwner = false`; closing drops the kernel reference.
                unsafe {
                    let _ = CloseHandle(self.handle);
                }
                self.handle = HANDLE::default();
            }
        }
    }

    pub fn local_utc_offset_seconds() -> i32 {
        let mut tzi = TIME_ZONE_INFORMATION::default();
        // SAFETY: `tzi` is valid stack storage for `GetTimeZoneInformation`.
        let id = unsafe { GetTimeZoneInformation(&mut tzi) };
        const TIME_ZONE_ID_STANDARD: u32 = 1;
        const TIME_ZONE_ID_DAYLIGHT: u32 = 2;

        let extra_bias = match id {
            TIME_ZONE_ID_STANDARD => tzi.StandardBias,
            TIME_ZONE_ID_DAYLIGHT => tzi.DaylightBias,
            _ => 0,
        };
        let total_bias_mins = tzi.Bias.saturating_add(extra_bias);
        total_bias_mins.saturating_neg().saturating_mul(60)
    }

    pub fn enable_per_monitor_dpi_awareness() {
        // SAFETY: Setting Per-Monitor v2 DPI awareness context; returns error cleanly if already set.
        let _ =
            unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    }

    type CtrlCallback = Arc<dyn Fn(ConsoleCtrlEvent) + Send + Sync>;
    static CTRL_HANDLER_SLOT: OnceLock<Mutex<Option<CtrlCallback>>> = OnceLock::new();

    pub struct WinConsoleCtrlGuard;

    impl WinConsoleCtrlGuard {
        pub fn install(cb: CtrlCallback) -> Result<Self, Win32Error> {
            let slot = CTRL_HANDLER_SLOT.get_or_init(|| Mutex::new(None));
            *slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(cb);

            // SAFETY: Registers `console_ctrl_proc` as a Win32 console control handler.
            unsafe { SetConsoleCtrlHandler(Some(console_ctrl_proc), true) }.map_err(|e| {
                Win32Error::Platform(format!("SetConsoleCtrlHandler(add=true) failed: {e}"))
            })?;

            Ok(Self)
        }
    }

    impl Drop for WinConsoleCtrlGuard {
        fn drop(&mut self) {
            // SAFETY: Unregisters `console_ctrl_proc` matching `install`.
            unsafe {
                let _ = SetConsoleCtrlHandler(Some(console_ctrl_proc), false);
            }
            if let Some(slot) = CTRL_HANDLER_SLOT.get() {
                *slot.lock().unwrap_or_else(|p| p.into_inner()) = None;
            }
        }
    }

    unsafe extern "system" fn console_ctrl_proc(ctrl_type: u32) -> BOOL {
        let event = match ctrl_type {
            CTRL_C_EVENT | CTRL_BREAK_EVENT => ConsoleCtrlEvent::Interrupt,
            CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT => ConsoleCtrlEvent::Close,
            _ => return BOOL(0),
        };

        // Clone the Arc and drop the mutex BEFORE invoking `cb(event)` so a blocking Close
        // callback can never deadlock against `WinConsoleCtrlGuard::drop`.
        let cb_opt = CTRL_HANDLER_SLOT
            .get()
            .and_then(|slot| slot.lock().ok().and_then(|g| g.clone()));
        if let Some(cb) = cb_opt {
            cb(event);
            BOOL(1)
        } else {
            BOOL(0)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::SingleInstanceMutex;

        #[test]
        fn single_instance_mutex_blocks_duplicate_acquisition_and_releases_on_drop() {
            let name = format!(r"Global\LumosMutexTest_{}", std::process::id());
            let first = SingleInstanceMutex::acquire(&name).expect("acquire first mutex");
            let second = SingleInstanceMutex::acquire(&name);
            assert!(
                matches!(second, Err(crate::Win32Error::AlreadyRunning(_))),
                "expected AlreadyRunning on second acquisition"
            );
            drop(first);

            // After dropping the first guard, re-acquisition must succeed
            let third = SingleInstanceMutex::acquire(&name).expect("re-acquire after drop");
            drop(third);
        }

        #[test]
        fn local_utc_offset_is_within_valid_timezone_bounds() {
            let offset = local_utc_offset_seconds();
            assert!((-43_200..=50_400).contains(&offset));
        }

        #[test]
        fn console_ctrl_handler_installs_and_removes_cleanly() {
            let guard = crate::install_console_ctrl_handler(|_| {}).expect("install ctrl handler");
            drop(guard);
        }

        #[test]
        fn console_ctrl_proc_maps_events_without_holding_slot_lock() {
            use std::sync::atomic::{AtomicUsize, Ordering};
            let seen = Arc::new(AtomicUsize::new(0));
            let seen_cb = Arc::clone(&seen);
            let guard = crate::install_console_ctrl_handler(move |ev| {
                // Verify CTRL_HANDLER_SLOT lock is NOT held while callback runs
                if let Some(slot) = CTRL_HANDLER_SLOT.get() {
                    let _g = slot
                        .try_lock()
                        .expect("slot mutex must not be held during callback");
                }
                match ev {
                    ConsoleCtrlEvent::Interrupt => {
                        seen_cb.fetch_add(1, Ordering::SeqCst);
                    }
                    ConsoleCtrlEvent::Close => {
                        seen_cb.fetch_add(10, Ordering::SeqCst);
                    }
                }
            })
            .expect("install ctrl handler");

            // SAFETY: Exercising `console_ctrl_proc` dispatch mapping directly in unit test.
            unsafe {
                assert_eq!(console_ctrl_proc(CTRL_C_EVENT), BOOL(1));
                assert_eq!(console_ctrl_proc(CTRL_CLOSE_EVENT), BOOL(1));
                assert_eq!(console_ctrl_proc(9999), BOOL(0));
            }
            assert_eq!(seen.load(Ordering::SeqCst), 11);
            drop(guard);
        }
    }
}
