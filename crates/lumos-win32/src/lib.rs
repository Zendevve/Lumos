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
pub mod light_sensor;
pub mod motion;
pub mod osd;
pub mod pipe;
pub mod power_events;
pub mod presence;
pub mod tray;
pub mod tray_wheel;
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

/// Broadcasts the software monitor-power-off signal (`WM_SYSCOMMAND` /
/// `SC_MONITORPOWER` with `LPARAM` 2 = off) to all top-level windows (#69).
/// Any user input wakes the panels again per standard monitor behaviour.
/// Fire-and-forget via `PostMessageW`: never blocks the caller on a hung
/// window the way a broadcast `SendMessage` could. Non-Windows: no-op.
pub fn send_monitor_power_off_broadcast() {
    #[cfg(windows)]
    {
        win::send_monitor_power_off_broadcast()
    }
    #[cfg(not(windows))]
    {}
}

/// Enables Per-Monitor v2 DPI awareness so Win32 window bounds, monitor rects, and
/// tray cursor coordinates use consistent physical screen pixels across DPI scaling.
pub fn enable_per_monitor_dpi_awareness() {
    #[cfg(windows)]
    {
        win::enable_per_monitor_dpi_awareness();
    }
}

/// Outcome of attempting to attach to a parent terminal's console when running
/// under the Windows GUI subsystem (`windows_subsystem = "windows"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsoleAttachOutcome {
    /// The process already owns a console or already has valid stdout/stderr handles
    /// (for example, redirected pipes/files or `Stdio::null()`).
    AlreadyHasOutput,
    /// Attached to the parent process's console via `AttachConsole(ATTACH_PARENT_PROCESS)`.
    AttachedToParent,
    /// No parent console was available (for example, Explorer or autostart launch).
    NoParentConsole,
}

/// Attaches to the parent process's console when launched from a terminal without
/// redirected stdout/stderr handles, while preserving any pre-existing redirected handles.
///
/// Safe no-op when launched from Explorer/autostart without a console, when stdout and
/// stderr are already redirected, or on non-Windows platforms.
pub fn attach_parent_console() -> ConsoleAttachOutcome {
    #[cfg(windows)]
    {
        win::attach_parent_console()
    }
    #[cfg(not(windows))]
    {
        ConsoleAttachOutcome::AlreadyHasOutput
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

/// Sends a console `CTRL_BREAK_EVENT` interrupt to `process_group_id` (for child processes
/// spawned with `CREATE_NEW_PROCESS_GROUP`).
pub fn send_console_break(process_group_id: u32) -> Result<(), Win32Error> {
    #[cfg(windows)]
    {
        win::send_console_break(process_group_id)
    }
    #[cfg(not(windows))]
    {
        let _ = process_group_id;
        Ok(())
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
        ATTACH_PARENT_PROCESS, AttachConsole, CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT,
        CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT, GenerateConsoleCtrlEvent, GetConsoleProcessList,
        GetStdHandle, STD_ERROR_HANDLE, STD_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
        SetConsoleCtrlHandler, SetStdHandle,
    };
    use windows::Win32::System::Threading::CreateMutexW;
    use windows::Win32::System::Time::{GetTimeZoneInformation, TIME_ZONE_INFORMATION};
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        HWND_BROADCAST, PostMessageW, SC_MONITORPOWER, WM_SYSCOMMAND,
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

    pub fn send_monitor_power_off_broadcast() {
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        // SAFETY: `HWND_BROADCAST` posts to every top-level window; the
        // message/parameter values are the documented monitor-power-off
        // combination and carry no pointers.
        let _ = unsafe {
            PostMessageW(
                Some(HWND_BROADCAST),
                WM_SYSCOMMAND,
                WPARAM(SC_MONITORPOWER as usize),
                LPARAM(2),
            )
        };
    }

    pub fn enable_per_monitor_dpi_awareness() {
        // SAFETY: Setting Per-Monitor v2 DPI awareness context; returns error cleanly if already set.
        let _ =
            unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    }

    fn is_attached_to_console() -> bool {
        // `GetConsoleWindow()` returns NULL under `CREATE_NO_WINDOW` even when a process
        // owns or is attached to a console; `GetConsoleProcessList` reliably returns > 0
        // whenever the process belongs to any console session.
        let mut pids = [0u32; 4];
        // SAFETY: `pids` is valid mutable stack buffer of length 4.
        unsafe { GetConsoleProcessList(&mut pids) > 0 }
    }

    pub fn attach_parent_console() -> crate::ConsoleAttachOutcome {
        // Capture any inherited/redirected standard handles BEFORE checking or calling
        // `AttachConsole` so partial/full redirections (e.g. `lumos.exe cli monitors > out.json`
        // or `lumos.exe --daemon > daemon.log 2>&1`) and `Stdio::null()` never lose their handles.
        // SAFETY: Querying standard handle slots is always safe.
        let orig_in = unsafe { GetStdHandle(STD_INPUT_HANDLE) }.ok();
        // SAFETY: Querying standard handle slots is always safe.
        let orig_out = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) }.ok();
        // SAFETY: Querying standard handle slots is always safe.
        let orig_err = unsafe { GetStdHandle(STD_ERROR_HANDLE) }.ok();

        if is_attached_to_console() {
            if orig_out.is_none() {
                bind_conout_handle(STD_OUTPUT_HANDLE);
            }
            if orig_err.is_none() {
                bind_conout_handle(STD_ERROR_HANDLE);
            }
            return crate::ConsoleAttachOutcome::AlreadyHasOutput;
        }

        // Attach to the parent console even when stdout/stderr are already redirected to pipes
        // or files so `SetConsoleCtrlHandler` (`Ctrl+C` / `Ctrl+Break` / `Ctrl+Close`) works
        // for `lumos.exe --daemon` in terminals, then immediately restore any pre-existing
        // redirected std handles below.
        // SAFETY: `ATTACH_PARENT_PROCESS` attaches to the parent process's console if one
        // exists, and returns an error cleanly when launched from Explorer/autostart.
        if unsafe { AttachConsole(ATTACH_PARENT_PROCESS) }.is_err() {
            return if orig_out.is_some() && orig_err.is_some() {
                crate::ConsoleAttachOutcome::AlreadyHasOutput
            } else {
                crate::ConsoleAttachOutcome::NoParentConsole
            };
        }

        if let Some(h) = orig_in {
            // SAFETY: `h` was returned by `GetStdHandle` earlier in this process.
            let _ = unsafe { SetStdHandle(STD_INPUT_HANDLE, h) };
        }
        if let Some(h) = orig_out {
            // SAFETY: `h` was returned by `GetStdHandle` earlier in this process.
            let _ = unsafe { SetStdHandle(STD_OUTPUT_HANDLE, h) };
        } else {
            // SAFETY: Querying standard output handle slot after `AttachConsole`.
            if unsafe { GetStdHandle(STD_OUTPUT_HANDLE) }.is_err() {
                bind_conout_handle(STD_OUTPUT_HANDLE);
            }
        }
        if let Some(h) = orig_err {
            // SAFETY: `h` was returned by `GetStdHandle` earlier in this process.
            let _ = unsafe { SetStdHandle(STD_ERROR_HANDLE, h) };
        } else {
            // SAFETY: Querying standard error handle slot after `AttachConsole`.
            if unsafe { GetStdHandle(STD_ERROR_HANDLE) }.is_err() {
                bind_conout_handle(STD_ERROR_HANDLE);
            }
        }

        crate::ConsoleAttachOutcome::AttachedToParent
    }

    fn bind_conout_handle(std_handle: STD_HANDLE) {
        use std::os::windows::io::IntoRawHandle;

        if let Ok(file) = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("CONOUT$")
        {
            let raw = HANDLE(file.into_raw_handle());
            // SAFETY: `raw` is a newly opened `CONOUT$` handle transferred to the process
            // standard handle slot for the remainder of the process lifetime.
            if unsafe { SetStdHandle(std_handle, raw) }.is_err() {
                // SAFETY: Close `raw` if `SetStdHandle` rejected it.
                unsafe {
                    let _ = CloseHandle(raw);
                }
            }
        }
    }

    pub fn send_console_break(process_group_id: u32) -> Result<(), Win32Error> {
        // SAFETY: Delivers a Win32 console break signal to the target process group ID.
        unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, process_group_id) }.map_err(|e| {
            Win32Error::Platform(format!(
                "GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, {process_group_id}) failed: {e}"
            ))
        })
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
        use crate::{ConsoleAttachOutcome, SingleInstanceMutex};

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

        #[test]
        fn attach_parent_console_is_idempotent_when_stdio_already_available() {
            assert_eq!(
                crate::attach_parent_console(),
                ConsoleAttachOutcome::AlreadyHasOutput
            );
            assert_eq!(
                crate::attach_parent_console(),
                ConsoleAttachOutcome::AlreadyHasOutput
            );
        }

        #[test]
        fn attach_parent_console_handles_detached_partial_and_windowless_console_children() {
            use std::os::windows::process::CommandExt;
            use std::process::{Command, Stdio};
            use windows::Win32::System::Threading::{CREATE_NO_WINDOW, DETACHED_PROCESS};

            let exe = std::env::current_exe().expect("current test exe");

            // 1. Detached parent (`DETACHED_PROCESS` + `FreeConsole`) mimics Explorer/autostart:
            //    grandchild must see `NoParentConsole` and `println!`/`eprintln!` must not panic.
            let detached = Command::new(&exe)
                .args([
                    "--exact",
                    "win::tests::console_attach_child_helper",
                    "--ignored",
                ])
                .env("LUMOS_CONSOLE_TEST_MODE", "detached_parent")
                .creation_flags(DETACHED_PROCESS.0)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
                .expect("spawn detached parent");
            assert!(
                detached.status.success(),
                "detached parent failed: {:?}\nstdout={}\nstderr={}",
                detached.status,
                String::from_utf8_lossy(&detached.stdout),
                String::from_utf8_lossy(&detached.stderr),
            );

            // 2. Partial redirection: piped stdout + cleared stderr must preserve stdout pipe.
            let partial = Command::new(&exe)
                .args([
                    "--exact",
                    "win::tests::console_attach_child_helper",
                    "--ignored",
                    "--nocapture",
                ])
                .env("LUMOS_CONSOLE_TEST_MODE", "partial_stdout")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .output()
                .expect("spawn partial_stdout child");
            assert!(
                partial.status.success(),
                "partial_stdout child failed: {:?}",
                partial.status
            );
            let out = String::from_utf8_lossy(&partial.stdout);
            assert!(
                out.contains("LUMOS_PARTIAL_PIPE_OK"),
                "expected preserved stdout pipe output, got: {out:?}"
            );

            // 3. Windowless console host (`CREATE_NO_WINDOW`) spawns an unattached grandchild
            //    with cleared std handles and verifies `AttachConsole(ATTACH_PARENT_PROCESS)` works
            //    and `println!`/`eprintln!` actually write into the parent's console buffer.
            let console_parent = Command::new(&exe)
                .args([
                    "--exact",
                    "win::tests::console_attach_child_helper",
                    "--ignored",
                    "--nocapture",
                ])
                .env("LUMOS_CONSOLE_TEST_MODE", "console_parent")
                .creation_flags(CREATE_NO_WINDOW.0)
                .output()
                .expect("spawn windowless console parent");
            assert!(
                console_parent.status.success(),
                "windowless console parent test failed: {:?}\nstdout={}\nstderr={}",
                console_parent.status,
                String::from_utf8_lossy(&console_parent.stdout),
                String::from_utf8_lossy(&console_parent.stderr),
            );

            // 4. Isolated `CREATE_NO_WINDOW` host spawns a redirected child (`stdout` + `stderr` piped)
            //    that mimics `lumos.exe --daemon > log.txt 2>&1` under `windows_subsystem = "windows"`,
            //    verifying `attach_parent_console()` still attaches for `Ctrl+C` delivery while
            //    preserving both redirected pipes.
            let ctrl_parent = Command::new(&exe)
                .args([
                    "--exact",
                    "win::tests::console_attach_child_helper",
                    "--ignored",
                    "--nocapture",
                ])
                .env("LUMOS_CONSOLE_TEST_MODE", "ctrl_parent")
                .creation_flags(CREATE_NO_WINDOW.0)
                .output()
                .expect("spawn isolated ctrl_parent");
            assert!(
                ctrl_parent.status.success(),
                "redirected Ctrl+C parent test failed: {:?}\nstdout={}\nstderr={}",
                ctrl_parent.status,
                String::from_utf8_lossy(&ctrl_parent.stdout),
                String::from_utf8_lossy(&ctrl_parent.stderr),
            );
        }

        #[test]
        #[ignore = "child-only helper invoked by attach_parent_console_handles_detached_partial_and_windowless_console_children"]
        fn console_attach_child_helper() {
            use std::process::Command;
            use windows::Win32::System::Console::FreeConsole;

            let mode = std::env::var("LUMOS_CONSOLE_TEST_MODE").unwrap_or_default();
            match mode.as_str() {
                "detached_parent" => {
                    use std::os::windows::process::CommandExt;
                    use std::process::Stdio;
                    use windows::Win32::System::Threading::DETACHED_PROCESS;

                    // Ensure this parent truly owns no console (like Explorer / autostart).
                    // SAFETY: Detaching test-only parent helper from any console.
                    unsafe {
                        let _ = FreeConsole();
                    }
                    let exe = std::env::current_exe().expect("current test exe");
                    let out = Command::new(&exe)
                        .args([
                            "--exact",
                            "win::tests::console_attach_child_helper",
                            "--ignored",
                        ])
                        .env("LUMOS_CONSOLE_TEST_MODE", "detached_child")
                        .creation_flags(DETACHED_PROCESS.0)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::piped())
                        .output()
                        .expect("spawn detached grandchild");
                    assert!(
                        out.status.success(),
                        "detached grandchild failed: {:?}\nstderr={}",
                        out.status,
                        String::from_utf8_lossy(&out.stderr),
                    );
                }
                "detached_child" => {
                    // SAFETY: Test-only isolated child detaching any console and clearing std handles.
                    let saved_err = unsafe { GetStdHandle(STD_ERROR_HANDLE) }.ok();
                    // SAFETY: Clearing std handles in isolated child process.
                    unsafe {
                        let _ = FreeConsole();
                        let _ = SetStdHandle(STD_INPUT_HANDLE, HANDLE::default());
                        let _ = SetStdHandle(STD_OUTPUT_HANDLE, HANDLE::default());
                        let _ = SetStdHandle(STD_ERROR_HANDLE, HANDLE::default());
                    }
                    let outcome = crate::attach_parent_console();
                    if outcome != ConsoleAttachOutcome::NoParentConsole {
                        if let Some(err_h) = saved_err {
                            // SAFETY: Restoring stderr pipe to report diagnostic failure.
                            let _ = unsafe { SetStdHandle(STD_ERROR_HANDLE, err_h) };
                        }
                        panic!("expected NoParentConsole, got {outcome:?}");
                    }
                    println!("detached stdout must not panic");
                    eprintln!("detached stderr must not panic");
                }
                "partial_stdout" => {
                    // SAFETY: Preserve inherited stdout pipe while detaching console and clearing stderr.
                    unsafe {
                        let _ = FreeConsole();
                        let _ = SetStdHandle(STD_ERROR_HANDLE, HANDLE::default());
                    }
                    let outcome = crate::attach_parent_console();
                    assert!(
                        matches!(
                            outcome,
                            ConsoleAttachOutcome::AttachedToParent
                                | ConsoleAttachOutcome::NoParentConsole
                        ),
                        "unexpected outcome with missing stderr handle: {outcome:?}"
                    );
                    println!("LUMOS_PARTIAL_PIPE_OK");
                }
                "console_parent" => {
                    use windows::Win32::System::Console::{
                        CONSOLE_SCREEN_BUFFER_INFO, COORD, GetConsoleScreenBufferInfo,
                        ReadConsoleOutputCharacterW,
                    };

                    // This process was spawned with CREATE_NO_WINDOW and owns a real windowless console.
                    let exe = std::env::current_exe().expect("current test exe");
                    let status = Command::new(&exe)
                        .args([
                            "--exact",
                            "win::tests::console_attach_child_helper",
                            "--ignored",
                            "--nocapture",
                        ])
                        .env("LUMOS_CONSOLE_TEST_MODE", "console_grandchild")
                        .status()
                        .expect("spawn grandchild");
                    assert!(status.success(), "console grandchild failed: {status}");

                    let con_file = std::fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open("CONOUT$")
                        .expect("open CONOUT$ in CREATE_NO_WINDOW console_parent");
                    {
                        use std::os::windows::io::AsRawHandle;
                        let con_out = HANDLE(con_file.as_raw_handle());
                        // SAFETY: `con_out` is an open `CONOUT$` handle owned by `con_file` for this scope;
                        // read back the `CREATE_NO_WINDOW` console screen buffer to confirm the
                        // grandchild's attached `println!`/`eprintln!` actually reached it.
                        unsafe {
                            let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
                            GetConsoleScreenBufferInfo(con_out, &mut info)
                                .expect("GetConsoleScreenBufferInfo");
                            let width = (info.dwSize.X as usize).max(1);
                            let rows = (info.dwCursorPosition.Y as usize + 1).min(64);
                            let mut screen = String::new();
                            for row in 0..rows {
                                let mut buf = vec![0u16; width];
                                let mut read = 0u32;
                                ReadConsoleOutputCharacterW(
                                    con_out,
                                    &mut buf,
                                    COORD {
                                        X: 0,
                                        Y: row as i16,
                                    },
                                    &mut read,
                                )
                                .expect("ReadConsoleOutputCharacterW");
                                screen.push_str(&String::from_utf16_lossy(&buf[..read as usize]));
                                screen.push('\n');
                            }
                            assert!(
                                screen.contains("LUMOS_GRANDCHILD_ATTACHED_OK"),
                                "missing attached stdout marker in console buffer: {screen:?}"
                            );
                            assert!(
                                screen.contains("LUMOS_GRANDCHILD_STDERR_OK"),
                                "missing attached stderr marker in console buffer: {screen:?}"
                            );
                        }
                    }
                }
                "console_grandchild" => {
                    use windows::Win32::System::Console::{CONSOLE_MODE, GetConsoleMode};

                    // SAFETY: Grandchild drops inherited console + std handles so it mimics a GUI
                    // process launched from a console without redirection, then re-attaches.
                    unsafe {
                        let _ = FreeConsole();
                        let _ = SetStdHandle(STD_INPUT_HANDLE, HANDLE::default());
                        let _ = SetStdHandle(STD_OUTPUT_HANDLE, HANDLE::default());
                        let _ = SetStdHandle(STD_ERROR_HANDLE, HANDLE::default());
                    }
                    assert_eq!(
                        crate::attach_parent_console(),
                        ConsoleAttachOutcome::AttachedToParent
                    );
                    assert_eq!(
                        crate::attach_parent_console(),
                        ConsoleAttachOutcome::AlreadyHasOutput,
                        "second attach inside CREATE_NO_WINDOW must detect console attachment via GetConsoleProcessList"
                    );
                    // SAFETY: Verify valid console stdout/stderr handles were attached.
                    unsafe {
                        let out_h = GetStdHandle(STD_OUTPUT_HANDLE).expect("attached stdout");
                        let err_h = GetStdHandle(STD_ERROR_HANDLE).expect("attached stderr");
                        let mut mode = CONSOLE_MODE::default();
                        GetConsoleMode(out_h, &mut mode).expect("stdout must be a console handle");
                        GetConsoleMode(err_h, &mut mode).expect("stderr must be a console handle");
                    }
                    println!("LUMOS_GRANDCHILD_ATTACHED_OK");
                    eprintln!("LUMOS_GRANDCHILD_STDERR_OK");
                }
                "ctrl_parent" => {
                    use std::io::{BufRead, BufReader};
                    use std::os::windows::process::CommandExt as _;
                    use std::process::Stdio;
                    use windows::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP;

                    // Install an ignoring handler (NOT NULL!) so console ctrl events remain
                    // enabled in child processes while keeping this isolated
                    // `CREATE_NO_WINDOW` parent alive.
                    let _parent_guard = crate::install_console_ctrl_handler(|_| {})
                        .expect("install parent ctrl handler");

                    let exe = std::env::current_exe().expect("current test exe");
                    // `CREATE_NEW_PROCESS_GROUP` gives the grandchild its own process group
                    // (id == pid) so the parent can target it with `CTRL_BREAK_EVENT` via
                    // `send_console_break`; `CTRL_C_EVENT` to group 0 is unreliable under
                    // console-less agent harnesses.
                    let mut child = Command::new(&exe)
                        .args([
                            "--exact",
                            "win::tests::console_attach_child_helper",
                            "--ignored",
                            "--nocapture",
                        ])
                        .env("LUMOS_CONSOLE_TEST_MODE", "ctrl_grandchild")
                        .creation_flags(CREATE_NEW_PROCESS_GROUP.0)
                        .stdin(Stdio::null())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::piped())
                        .spawn()
                        .expect("spawn redirected ctrl grandchild");

                    let stdout = child.stdout.take().expect("piped stdout");
                    let mut reader = BufReader::new(stdout);
                    let mut line = String::new();
                    let mut saw_ready = false;
                    while reader
                        .read_line(&mut line)
                        .expect("read from ctrl grandchild")
                        > 0
                    {
                        if line.contains("LUMOS_CTRL_READY") {
                            saw_ready = true;
                            break;
                        }
                        line.clear();
                    }
                    assert!(
                        saw_ready,
                        "did not observe LUMOS_CTRL_READY from grandchild"
                    );

                    // `CTRL_BREAK_EVENT` maps to `ConsoleCtrlEvent::Interrupt` in
                    // `console_ctrl_proc`, exactly like `CTRL_C_EVENT`, but can be targeted
                    // at the grandchild's own process group (created above).
                    crate::send_console_break(child.id())
                        .expect("send CTRL_BREAK to ctrl grandchild process group");

                    let mut saw_ctrl_ok = false;
                    let mut all_out = String::new();
                    line.clear();
                    while reader
                        .read_line(&mut line)
                        .expect("read CTRL_C ack from grandchild")
                        > 0
                    {
                        if line.contains("LUMOS_CTRL_C_OK") {
                            saw_ctrl_ok = true;
                        }
                        all_out.push_str(&line);
                        line.clear();
                    }
                    let status = child.wait().expect("wait for ctrl grandchild");
                    assert!(
                        status.success(),
                        "redirected ctrl grandchild failed: {status:?}\nstdout={all_out:?}"
                    );
                    assert!(
                        saw_ctrl_ok,
                        "expected preserved stdout pipe Ctrl+C marker, got: {all_out:?}"
                    );
                }
                "ctrl_grandchild" => {
                    use std::io::Write;
                    use std::sync::atomic::{AtomicBool, Ordering};
                    use std::time::{Duration, Instant};

                    // Mimic a GUI-subsystem process launched with redirected stdout/stderr pipes.
                    // SAFETY: Test-only detach from parent console while keeping inherited pipes.
                    unsafe {
                        let _ = FreeConsole();
                    }
                    assert_eq!(
                        crate::attach_parent_console(),
                        ConsoleAttachOutcome::AttachedToParent
                    );

                    let got_ctrl = Arc::new(AtomicBool::new(false));
                    let got_ctrl_cb = Arc::clone(&got_ctrl);
                    let _ctrl_guard = crate::install_console_ctrl_handler(move |ev| {
                        if ev == ConsoleCtrlEvent::Interrupt {
                            got_ctrl_cb.store(true, Ordering::SeqCst);
                        }
                    })
                    .expect("install child ctrl handler");

                    println!("LUMOS_CTRL_READY");
                    std::io::stdout().flush().expect("flush READY");

                    let deadline = Instant::now() + Duration::from_secs(3);
                    while !got_ctrl.load(Ordering::SeqCst) && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    assert!(
                        got_ctrl.load(Ordering::SeqCst),
                        "redirected child did not receive CTRL_BREAK_EVENT (Interrupt) after attach_parent_console()"
                    );
                    println!("LUMOS_CTRL_C_OK");
                    std::io::stdout().flush().expect("flush CTRL_C_OK");
                }
                other => panic!("unknown LUMOS_CONSOLE_TEST_MODE: {other:?}"),
            }
        }
    }
}
