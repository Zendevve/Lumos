//! Hidden top-level invisible Win32 window for display, power, session, and shutdown events.

use std::sync::mpsc::SyncSender;

/// Events dispatched from the hidden Win32 top-level event window.
#[derive(Debug)]
pub enum PowerWindowEvent {
    DisplayChanged,
    PowerSuspend,
    PowerResume,
    SessionLocked,
    SessionUnlocked,
    CloseRequested,
    EndSessionRequested(Option<SyncSender<()>>),
    ControlWake,
}

#[cfg(windows)]
pub use win::HiddenEventWindow;

#[cfg(not(windows))]
pub struct HiddenEventWindow;

#[cfg(not(windows))]
impl HiddenEventWindow {
    pub fn create(_on_event: Box<dyn FnMut(PowerWindowEvent)>) -> Result<Self, crate::Win32Error> {
        Err(crate::Win32Error::Platform(
            "Hidden Win32 event window is only supported on Windows".to_string(),
        ))
    }

    pub fn post_control_wake(&self) {}
    pub fn post_quit(&self) {}
}

#[cfg(windows)]
mod win {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::sync::OnceLock;
    use std::sync::mpsc;
    use std::time::Duration;

    use tracing::{debug, warn};
    use windows::Win32::Foundation::{
        ERROR_CLASS_ALREADY_EXISTS, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::RemoteDesktop::{
        NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification, WTSUnRegisterSessionNotification,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, GWLP_USERDATA, GetWindowLongPtrW, HMENU,
        PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, PBT_APMSUSPEND, PostMessageW,
        PostQuitMessage, RegisterClassW, SetWindowLongPtrW, WM_APP, WM_CLOSE, WM_DESTROY,
        WM_DISPLAYCHANGE, WM_ENDSESSION, WM_NCDESTROY, WM_POWERBROADCAST, WM_QUERYENDSESSION,
        WM_WTSSESSION_CHANGE, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_OVERLAPPED,
        WTS_CONSOLE_CONNECT, WTS_REMOTE_CONNECT, WTS_SESSION_LOCK, WTS_SESSION_UNLOCK,
    };
    use windows::core::PCWSTR;

    use super::PowerWindowEvent;
    use crate::Win32Error;

    pub const WM_APP_CONTROL_WAKE: u32 = WM_APP + 1;
    pub const WM_APP_QUIT: u32 = WM_APP + 2;
    const WINDOW_CLASS_NAME: &str = "LumosHiddenPowerEventWindow";
    const ENDSESSION_ACK_TIMEOUT: Duration = Duration::from_millis(1500);

    static CLASS_INIT: OnceLock<Result<(), String>> = OnceLock::new();

    fn to_wide_null(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    struct WindowUserData {
        on_event: Box<dyn FnMut(PowerWindowEvent)>,
        wts_registered: bool,
    }

    /// Hidden top-level (`WS_OVERLAPPED`, zero-size, never shown) Win32 window receiving
    /// `WM_DISPLAYCHANGE`, `WM_POWERBROADCAST`, `WM_WTSSESSION_CHANGE`, `WM_CLOSE`, and `WM_ENDSESSION`.
    pub struct HiddenEventWindow {
        hwnd: HWND,
    }

    impl HiddenEventWindow {
        pub fn create(on_event: Box<dyn FnMut(PowerWindowEvent)>) -> Result<Self, Win32Error> {
            // SAFETY: Queries current process module handle (`NULL`).
            let hmodule = unsafe { GetModuleHandleW(PCWSTR::null()) }
                .map_err(|e| Win32Error::Platform(format!("GetModuleHandleW failed: {e}")))?;
            let hinstance = HINSTANCE(hmodule.0);

            ensure_window_class_registered(hinstance)?;

            let class_w = to_wide_null(WINDOW_CLASS_NAME);
            let title_w = to_wide_null("Lumos Event Host");

            // SAFETY: `class_w` and `title_w` are NUL-terminated; no user pointer passed yet.
            let hwnd = unsafe {
                CreateWindowExW(
                    WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                    PCWSTR(class_w.as_ptr()),
                    PCWSTR(title_w.as_ptr()),
                    WS_OVERLAPPED,
                    0,
                    0,
                    0,
                    0,
                    None,
                    Some(HMENU::default()),
                    Some(hinstance),
                    None,
                )
            }
            .map_err(|e| Win32Error::Platform(format!("CreateWindowExW failed: {e}")))?;

            if hwnd.is_invalid() || hwnd.0.is_null() {
                return Err(Win32Error::Platform(
                    "CreateWindowExW returned null HWND".to_string(),
                ));
            }

            // SAFETY: Registers this top-level HWND for `WM_WTSSESSION_CHANGE` notifications.
            let wts_registered = match unsafe {
                WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION)
            } {
                Ok(()) => {
                    debug!("Registered WTS session notifications on hidden event window");
                    true
                }
                Err(err) => {
                    warn!(error = %err, "WTSRegisterSessionNotification failed; lock/unlock hooks unavailable");
                    false
                }
            };

            let user_data = Box::into_raw(Box::new(WindowUserData {
                on_event,
                wts_registered,
            }));
            // SAFETY: `hwnd` was just created on this thread; `user_data` will be reclaimed in `WM_NCDESTROY`.
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, user_data as isize);
            }

            Ok(Self { hwnd })
        }

        pub fn hwnd(&self) -> HWND {
            self.hwnd
        }

        pub fn post_control_wake(&self) {
            if !self.hwnd.is_invalid() && !self.hwnd.0.is_null() {
                // SAFETY: Posting custom `WM_APP_CONTROL_WAKE` message to our hidden HWND.
                let _ = unsafe {
                    PostMessageW(Some(self.hwnd), WM_APP_CONTROL_WAKE, WPARAM(0), LPARAM(0))
                };
            }
        }

        pub fn post_quit(&self) {
            if !self.hwnd.is_invalid() && !self.hwnd.0.is_null() {
                // SAFETY: Posts `WM_APP_QUIT` to terminate the message pump on the owning thread.
                let _ = unsafe { PostMessageW(Some(self.hwnd), WM_APP_QUIT, WPARAM(0), LPARAM(0)) };
            }
        }
    }

    impl Drop for HiddenEventWindow {
        fn drop(&mut self) {
            if !self.hwnd.is_invalid() && !self.hwnd.0.is_null() {
                // SAFETY: `self.hwnd` was created on this thread and owned exclusively by `Self`.
                unsafe {
                    let _ = DestroyWindow(self.hwnd);
                }
                self.hwnd = HWND::default();
            }
        }
    }

    fn ensure_window_class_registered(hinstance: HINSTANCE) -> Result<(), Win32Error> {
        let res = CLASS_INIT.get_or_init(|| {
            let class_w = to_wide_null(WINDOW_CLASS_NAME);
            let wnd_class = WNDCLASSW {
                lpfnWndProc: Some(event_wnd_proc),
                hInstance: hinstance,
                lpszClassName: PCWSTR(class_w.as_ptr()),
                ..Default::default()
            };
            // SAFETY: `wnd_class` and `class_w` remain valid for duration of `RegisterClassW`.
            let atom = unsafe { RegisterClassW(&wnd_class) };
            if atom == 0 {
                // SAFETY: Safe read of thread-local Win32 error code.
                let err = unsafe { GetLastError() };
                if err != ERROR_CLASS_ALREADY_EXISTS {
                    return Err(format!("RegisterClassW failed (last_error={})", err.0));
                }
            }
            Ok(())
        });

        res.clone().map_err(Win32Error::Platform)
    }

    unsafe fn emit_event(ptr: *mut WindowUserData, ev: PowerWindowEvent) {
        // SAFETY: `ptr` is non-null, initialized on this thread, and reclaimed only in `WM_NCDESTROY`.
        let cb = unsafe { &mut (*ptr).on_event };
        cb(ev);
    }

    unsafe extern "system" fn event_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        // SAFETY: Reads pointer previously stored in `GWLP_USERDATA`.
        let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut WindowUserData;
        if ptr.is_null() {
            // SAFETY: No user data attached yet; default processing.
            return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
        }

        match msg {
            WM_DISPLAYCHANGE => {
                // SAFETY: `ptr` is valid and non-reentrant within Win32 message pump.
                unsafe { emit_event(ptr, PowerWindowEvent::DisplayChanged) };
                LRESULT(0)
            }
            WM_POWERBROADCAST => {
                let code = wparam.0 as u32;
                let event = match code {
                    PBT_APMSUSPEND => Some(PowerWindowEvent::PowerSuspend),
                    PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND => {
                        Some(PowerWindowEvent::PowerResume)
                    }
                    _ => None,
                };
                if let Some(ev) = event {
                    // SAFETY: `ptr` is valid on this thread.
                    unsafe { emit_event(ptr, ev) };
                }
                LRESULT(1)
            }
            WM_WTSSESSION_CHANGE => {
                let code = wparam.0 as u32;
                let event = match code {
                    WTS_SESSION_LOCK => Some(PowerWindowEvent::SessionLocked),
                    WTS_SESSION_UNLOCK | WTS_CONSOLE_CONNECT | WTS_REMOTE_CONNECT => {
                        Some(PowerWindowEvent::SessionUnlocked)
                    }
                    _ => None,
                };
                if let Some(ev) = event {
                    // SAFETY: `ptr` is valid on this thread.
                    unsafe { emit_event(ptr, ev) };
                }
                LRESULT(0)
            }
            WM_APP_CONTROL_WAKE => {
                // SAFETY: `ptr` is valid on this thread.
                unsafe { emit_event(ptr, PowerWindowEvent::ControlWake) };
                LRESULT(0)
            }
            WM_APP_QUIT => {
                // SAFETY: Terminates `GetMessageW` loop on this thread.
                unsafe { PostQuitMessage(0) };
                LRESULT(0)
            }
            WM_CLOSE => {
                // SAFETY: `ptr` is valid on this thread.
                unsafe { emit_event(ptr, PowerWindowEvent::CloseRequested) };
                LRESULT(0)
            }
            WM_QUERYENDSESSION => LRESULT(1),
            WM_ENDSESSION => {
                if wparam.0 != 0 {
                    let (ack_tx, ack_rx) = mpsc::sync_channel(1);
                    // SAFETY: `ptr` is valid on this thread.
                    unsafe { emit_event(ptr, PowerWindowEvent::EndSessionRequested(Some(ack_tx))) };
                    let _ = ack_rx.recv_timeout(ENDSESSION_ACK_TIMEOUT);
                }
                LRESULT(0)
            }
            WM_DESTROY => {
                // SAFETY: `ptr` is valid on this thread.
                let state = unsafe { &mut *ptr };
                if state.wts_registered {
                    // SAFETY: Unregisters session notification paired with `HiddenEventWindow::create`.
                    let _ = unsafe { WTSUnRegisterSessionNotification(hwnd) };
                    state.wts_registered = false;
                }
                LRESULT(0)
            }
            WM_NCDESTROY => {
                // SAFETY: Clears `GWLP_USERDATA` and reclaims the `Box<WindowUserData>` once.
                unsafe {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                    drop(Box::from_raw(ptr));
                }
                // SAFETY: Default cleanup.
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
            _ => {
                // SAFETY: Default window processing for unhandled messages.
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
        }
    }
}
