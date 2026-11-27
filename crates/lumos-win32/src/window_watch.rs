//! Event-driven Win32 foreground process & fullscreen detector (`SetWinEventHook`).

use std::path::Path;

/// Axis-aligned rectangle in virtual screen coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

const IGNORED_SHELL_CLASSES: &[&str] = &[
    "Progman",
    "WorkerW",
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "Windows.UI.Core.CoreWindow",
    "NotifyIconOverflowWindow",
    "TaskListThumbnailWnd",
    "ForegroundStaging",
];

/// Returns `true` if `class_name` identifies a Windows desktop/shell surface that must not
/// trigger fullscreen detection.
pub fn is_ignored_shell_class(class_name: &str) -> bool {
    let trimmed = class_name.trim();
    IGNORED_SHELL_CLASSES
        .iter()
        .any(|shell| shell.eq_ignore_ascii_case(trimmed))
}

/// Returns `true` if `window` covers the entire `monitor` bounds (borderless/exclusive fullscreen).
pub fn is_rect_covering_monitor(window: WindowRect, monitor: WindowRect) -> bool {
    let mon_w = monitor.right - monitor.left;
    let mon_h = monitor.bottom - monitor.top;
    if mon_w <= 0 || mon_h <= 0 {
        return false;
    }
    window.left <= monitor.left
        && window.top <= monitor.top
        && window.right >= monitor.right
        && window.bottom >= monitor.bottom
}

/// Extracts the executable filename (e.g., `Code.exe`) from a Win32 full image path.
pub fn extract_exe_name_from_path(full_path: &str) -> Option<String> {
    let trimmed = full_path.trim();
    if trimmed.is_empty() {
        return None;
    }
    let name = Path::new(trimmed)
        .file_name()
        .and_then(|s| s.to_str())
        .or_else(|| trimmed.rsplit(['\\', '/']).next())?;
    let clean = name.trim();
    if clean.is_empty() {
        None
    } else {
        Some(clean.to_string())
    }
}

#[cfg(windows)]
pub use win::WindowWatcher;

#[cfg(not(windows))]
pub struct WindowWatcher;

#[cfg(not(windows))]
impl WindowWatcher {
    pub fn install(
        _on_change: Box<dyn FnMut(lumos_core::state::ForegroundContext)>,
    ) -> Result<Self, crate::Win32Error> {
        Err(crate::Win32Error::Platform(
            "SetWinEventHook window watcher is only supported on Windows".to_string(),
        ))
    }

    pub fn emit_current_foreground(&self) {}
}

#[cfg(windows)]
mod win {
    use std::cell::RefCell;
    use std::time::{Duration, Instant};

    use lumos_core::state::ForegroundContext;
    use tracing::{debug, warn};
    use windows::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, HWND, RECT};
    use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
    };
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
    use windows::Win32::UI::WindowsAndMessaging::{
        CHILDID_SELF, EVENT_OBJECT_LOCATIONCHANGE, EVENT_SYSTEM_FOREGROUND,
        EVENT_SYSTEM_MINIMIZEEND, EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MOVESIZEEND,
        GetClassNameW, GetForegroundWindow, GetWindowRect, GetWindowThreadProcessId, IsIconic,
        IsWindowVisible, KillTimer, OBJID_WINDOW, SetTimer, WINEVENT_OUTOFCONTEXT,
        WINEVENT_SKIPOWNPROCESS,
    };
    use windows::core::PWSTR;

    use super::{
        WindowRect, extract_exe_name_from_path, is_ignored_shell_class, is_rect_covering_monitor,
    };
    use crate::Win32Error;

    const LOCATION_CHANGE_THROTTLE: Duration = Duration::from_millis(150);
    const LOCATION_TRAILING_TIMER_MS: u32 = 160;

    struct HandleGuard(HANDLE);

    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() && !self.0.0.is_null() {
                // SAFETY: `self.0` was opened via `OpenProcess` and is owned by this guard.
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    struct WinEventHookGuard(HWINEVENTHOOK);

    impl Drop for WinEventHookGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() && !self.0.0.is_null() {
                // SAFETY: `self.0` was returned by `SetWinEventHook` on this thread.
                unsafe {
                    let _ = UnhookWinEvent(self.0);
                }
            }
        }
    }

    type ForegroundCallback = Box<dyn FnMut(ForegroundContext)>;

    struct HookTlsState {
        callback: ForegroundCallback,
        last_context: Option<ForegroundContext>,
        last_location_check: Option<Instant>,
        last_location_hwnd: usize,
        pending_timer_id: usize,
    }

    thread_local! {
        static HOOK_TLS: RefCell<Option<HookTlsState>> = const { RefCell::new(None) };
    }

    fn set_win_event_hook(event_min: u32, event_max: u32) -> Result<WinEventHookGuard, Win32Error> {
        // SAFETY: Out-of-context hook executing on this thread's message pump.
        let hook = unsafe {
            SetWinEventHook(
                event_min,
                event_max,
                None,
                Some(win_event_proc),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            )
        };
        if hook.is_invalid() || hook.0.is_null() {
            // SAFETY: Safe query of thread-local Win32 error code.
            let err = unsafe { GetLastError() };
            return Err(Win32Error::Platform(format!(
                "SetWinEventHook({event_min:#x}..={event_max:#x}) failed (last_error={})",
                err.0
            )));
        }
        Ok(WinEventHookGuard(hook))
    }

    /// Thread-bound `SetWinEventHook` foreground/fullscreen watcher.
    /// Must live on a thread pumping Win32 messages (`GetMessageW` / `DispatchMessageW`).
    pub struct WindowWatcher {
        _fg_hook: WinEventHookGuard,
        _loc_hook: WinEventHookGuard,
        _movesize_hook: WinEventHookGuard,
        _min_hook: WinEventHookGuard,
    }

    impl WindowWatcher {
        pub fn install(on_change: Box<dyn FnMut(ForegroundContext)>) -> Result<Self, Win32Error> {
            HOOK_TLS.with(|cell| {
                *cell.borrow_mut() = Some(HookTlsState {
                    callback: on_change,
                    last_context: None,
                    last_location_check: None,
                    last_location_hwnd: 0,
                    pending_timer_id: 0,
                });
            });

            let install_res = (|| {
                let fg_guard =
                    set_win_event_hook(EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND)?;
                let loc_guard =
                    set_win_event_hook(EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_LOCATIONCHANGE)?;
                let movesize_guard =
                    set_win_event_hook(EVENT_SYSTEM_MOVESIZEEND, EVENT_SYSTEM_MOVESIZEEND)?;
                let min_guard =
                    set_win_event_hook(EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND)?;
                Ok((fg_guard, loc_guard, movesize_guard, min_guard))
            })();

            let (fg_guard, loc_guard, movesize_guard, min_guard) = match install_res {
                Ok(guards) => guards,
                Err(err) => {
                    HOOK_TLS.with(|cell| {
                        *cell.borrow_mut() = None;
                    });
                    return Err(err);
                }
            };

            let watcher = Self {
                _fg_hook: fg_guard,
                _loc_hook: loc_guard,
                _movesize_hook: movesize_guard,
                _min_hook: min_guard,
            };
            watcher.emit_current_foreground();
            Ok(watcher)
        }

        /// Queries the current foreground window immediately and emits if changed.
        pub fn emit_current_foreground(&self) {
            // SAFETY: Safe Win32 query of current foreground HWND.
            let hwnd = unsafe { GetForegroundWindow() };
            evaluate_and_dispatch(hwnd);
        }
    }

    impl Drop for WindowWatcher {
        fn drop(&mut self) {
            HOOK_TLS.with(|cell| {
                if let Some(state) = cell.borrow_mut().as_mut()
                    && state.pending_timer_id != 0
                {
                    // SAFETY: Timer was created on this thread via `SetTimer(None, ...)`.
                    unsafe {
                        let _ = KillTimer(None, state.pending_timer_id);
                    }
                    state.pending_timer_id = 0;
                }
                *cell.borrow_mut() = None;
            });
        }
    }

    unsafe extern "system" fn location_timer_proc(
        _hwnd: HWND,
        _msg: u32,
        id_event: usize,
        _dw_time: u32,
    ) {
        // SAFETY: `id_event` is our thread-local Win32 timer created via `SetTimer(None, ...)`.
        unsafe {
            let _ = KillTimer(None, id_event);
        }
        HOOK_TLS.with(|cell| {
            if let Some(state) = cell.borrow_mut().as_mut()
                && state.pending_timer_id == id_event
            {
                state.pending_timer_id = 0;
                state.last_location_check = Some(Instant::now());
            }
        });
        // SAFETY: Safe Win32 query of current foreground HWND.
        let fg = unsafe { GetForegroundWindow() };
        evaluate_and_dispatch(fg);
    }

    unsafe extern "system" fn win_event_proc(
        _hwineventhook: HWINEVENTHOOK,
        event: u32,
        hwnd: HWND,
        id_object: i32,
        id_child: i32,
        _id_event_thread: u32,
        _dwms_event_time: u32,
    ) {
        if event == EVENT_SYSTEM_MOVESIZEEND
            || event == EVENT_SYSTEM_MINIMIZESTART
            || event == EVENT_SYSTEM_MINIMIZEEND
        {
            // SAFETY: Safe read-only Win32 query.
            let fg = unsafe { GetForegroundWindow() };
            evaluate_and_dispatch(fg);
            return;
        }

        if id_object != OBJID_WINDOW.0 || id_child != CHILDID_SELF as i32 || hwnd.0.is_null() {
            return;
        }

        if event == EVENT_OBJECT_LOCATIONCHANGE {
            // Only care about the active foreground window, throttled with a trailing-edge timer
            // so rapid <150ms fullscreen toggles (`F11` / `Alt+Enter`) never miss settled bounds.
            // SAFETY: Safe read-only Win32 query.
            let fg = unsafe { GetForegroundWindow() };
            if fg != hwnd {
                return;
            }
            let now = Instant::now();
            let should_skip = HOOK_TLS.with(|cell| {
                let mut borrow = cell.borrow_mut();
                let Some(state) = borrow.as_mut() else {
                    return true;
                };
                let hwnd_key = hwnd.0 as usize;
                if state.last_location_hwnd == hwnd_key
                    && let Some(prev) = state.last_location_check
                    && now.duration_since(prev) < LOCATION_CHANGE_THROTTLE
                {
                    if state.pending_timer_id == 0 {
                        // SAFETY: Schedules one-shot trailing timer on this pumping thread.
                        let tid = unsafe {
                            SetTimer(
                                None,
                                0,
                                LOCATION_TRAILING_TIMER_MS,
                                Some(location_timer_proc),
                            )
                        };
                        state.pending_timer_id = tid;
                    }
                    return true;
                }
                if state.pending_timer_id != 0 {
                    // SAFETY: Cancels superseded trailing timer on this thread.
                    unsafe {
                        let _ = KillTimer(None, state.pending_timer_id);
                    }
                    state.pending_timer_id = 0;
                }
                state.last_location_hwnd = hwnd_key;
                state.last_location_check = Some(now);
                false
            });
            if should_skip {
                return;
            }
        }

        evaluate_and_dispatch(hwnd);
    }

    fn evaluate_and_dispatch(hwnd: HWND) {
        let ctx = inspect_window_context(hwnd);
        HOOK_TLS.with(|cell| {
            let mut cb_to_invoke = None;
            {
                let mut borrow = cell.borrow_mut();
                if let Some(state) = borrow.as_mut()
                    && state.last_context.as_ref() != Some(&ctx)
                {
                    state.last_context = Some(ctx.clone());
                    // Temporarily extract callback so re-entrant events cannot borrow_mut panic.
                    cb_to_invoke = Some(std::mem::replace(&mut state.callback, Box::new(|_| {})));
                }
            }
            if let Some(mut cb) = cb_to_invoke {
                cb(ctx);
                let mut borrow = cell.borrow_mut();
                if let Some(state) = borrow.as_mut() {
                    state.callback = cb;
                }
            }
        });
    }

    fn inspect_window_context(hwnd: HWND) -> ForegroundContext {
        if hwnd.0.is_null() {
            return ForegroundContext::default();
        }

        // SAFETY: `hwnd` is non-null; `IsWindowVisible` / `IsIconic` handle stale HWNDs safely.
        let visible = unsafe { IsWindowVisible(hwnd) }.as_bool();
        // SAFETY: Same as above.
        let minimized = unsafe { IsIconic(hwnd) }.as_bool();
        if !visible || minimized || is_window_cloaked(hwnd) {
            return ForegroundContext::default();
        }

        let class_name = query_window_class(hwnd);
        let ignored_shell = class_name.as_deref().is_some_and(is_ignored_shell_class);
        let proc_name = query_process_exe_name(hwnd);

        if ignored_shell {
            return ForegroundContext {
                process_name: proc_name,
                is_fullscreen: false,
            };
        }

        let is_fullscreen = check_fullscreen(hwnd);
        let process_name = if proc_name.is_none() && is_fullscreen {
            Some("unknown_fullscreen".to_string())
        } else {
            proc_name
        };

        ForegroundContext {
            process_name,
            is_fullscreen,
        }
    }

    fn is_window_cloaked(hwnd: HWND) -> bool {
        let mut cloaked: u32 = 0;
        // SAFETY: `cloaked` is a valid 4-byte `BOOL`/`DWORD` output buffer for `DWMWA_CLOAKED`.
        let hr = unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED,
                (&mut cloaked as *mut u32).cast(),
                std::mem::size_of::<u32>() as u32,
            )
        };
        hr.is_ok() && cloaked != 0
    }

    fn query_window_class(hwnd: HWND) -> Option<String> {
        let mut buf = [0u16; 256];
        // SAFETY: `buf` is valid writable UTF-16 storage of length 256.
        let len = unsafe { GetClassNameW(hwnd, &mut buf) };
        if len <= 0 {
            return None;
        }
        let s = String::from_utf16_lossy(&buf[..len as usize]);
        let trimmed = s.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    }

    fn query_process_exe_name(hwnd: HWND) -> Option<String> {
        let mut pid = 0u32;
        // SAFETY: `pid` is valid stack storage.
        let _ = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        if pid == 0 {
            return None;
        }

        // SAFETY: Opening limited query handle only; wrapped immediately in `HandleGuard`.
        let handle = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
            Ok(h) => HandleGuard(h),
            Err(err) => {
                debug!(pid, error = %err, "OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION) failed");
                return None;
            }
        };

        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        // SAFETY: `handle.0` is valid and `buf` has capacity `len`.
        if let Err(err) = unsafe {
            QueryFullProcessImageNameW(
                handle.0,
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            )
        } {
            warn!(pid, error = %err, "QueryFullProcessImageNameW failed");
            return None;
        }

        let path = String::from_utf16_lossy(&buf[..len as usize]);
        extract_exe_name_from_path(&path)
    }

    fn check_fullscreen(hwnd: HWND) -> bool {
        let mut win_rect = RECT::default();
        // SAFETY: `win_rect` is valid stack storage.
        if unsafe { GetWindowRect(hwnd, &mut win_rect) }.is_err() {
            return false;
        }

        // SAFETY: Returns monitor nearest to `hwnd` (never fails with `MONITOR_DEFAULTTONEAREST` unless desktop absent).
        let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        if hmon.is_invalid() || hmon.0.is_null() {
            return false;
        }

        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: `mi.cbSize` is initialized to exact `MONITORINFO` size.
        if !unsafe { GetMonitorInfoW(hmon, &mut mi) }.as_bool() {
            return false;
        }

        is_rect_covering_monitor(
            WindowRect {
                left: win_rect.left,
                top: win_rect.top,
                right: win_rect.right,
                bottom: win_rect.bottom,
            },
            WindowRect {
                left: mi.rcMonitor.left,
                top: mi.rcMonitor.top,
                right: mi.rcMonitor.right,
                bottom: mi.rcMonitor.bottom,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_class_filter_excludes_desktop_and_taskbar_surfaces() {
        assert!(is_ignored_shell_class("Progman"));
        assert!(is_ignored_shell_class("workerw"));
        assert!(is_ignored_shell_class("Shell_TrayWnd"));
        assert!(is_ignored_shell_class("Shell_SecondaryTrayWnd"));
        assert!(is_ignored_shell_class("Windows.UI.Core.CoreWindow"));
        assert!(!is_ignored_shell_class("ApplicationFrameWindow"));
        assert!(!is_ignored_shell_class("Notepad"));
    }

    #[test]
    fn fullscreen_rect_check_matches_exact_and_oversized_bounds_only() {
        let mon = WindowRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        assert!(is_rect_covering_monitor(mon, mon));
        assert!(is_rect_covering_monitor(
            WindowRect {
                left: -8,
                top: -8,
                right: 1928,
                bottom: 1088,
            },
            mon
        ));
        // Maximized window stopping above 40px taskbar is NOT fullscreen
        assert!(!is_rect_covering_monitor(
            WindowRect {
                left: -8,
                top: -8,
                right: 1928,
                bottom: 1048,
            },
            mon
        ));
        // Degenerate zero monitor
        assert!(!is_rect_covering_monitor(
            mon,
            WindowRect {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            }
        ));
    }

    #[test]
    fn exe_name_extraction_handles_windows_paths() {
        assert_eq!(
            extract_exe_name_from_path(r"C:\Program Files\Microsoft VS Code\Code.exe"),
            Some("Code.exe".to_string())
        );
        assert_eq!(extract_exe_name_from_path(""), None);
        assert_eq!(extract_exe_name_from_path("   "), None);
    }
}
