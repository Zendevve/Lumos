//! Single-instance `--ui` coordinator and re-open wake signaling during the 15 s idle grace window.

use std::thread::JoinHandle;

use crate::{SingleInstanceMutex, Win32Error};

/// Per-session Win32 mutex ensuring only one `--ui` GPUI process runs at a time.
pub const UI_MUTEX_NAME: &str = r"Local\LumosUiInstanceMutex";
/// Named Win32 auto-reset event signaled when the tray or CLI launches `--ui` while an existing
/// hidden `--ui` process is still alive inside its 15-second idle grace window.
pub const UI_SHOW_EVENT_NAME: &str = r"Local\LumosUiShowEvent";

/// Result of attempting to become the primary `--ui` process.
pub enum UiStartupRole {
    /// This process acquired the UI mutex and should host the GPUI flyout.
    Primary(UiInstanceGuard),
    /// An existing `--ui` process was already running and has been signaled to re-show.
    SignaledExisting,
}

/// Signals an existing `--ui` instance to wake and show its flyout window, returning `true`
/// if the wake event existed and was signaled.
pub fn try_signal_existing_ui() -> bool {
    try_signal_existing_ui_named(UI_SHOW_EVENT_NAME)
}

pub fn try_signal_existing_ui_named(event_name: &str) -> bool {
    #[cfg(windows)]
    {
        win::try_signal_existing_event(event_name)
    }
    #[cfg(not(windows))]
    {
        let _ = event_name;
        false
    }
}

/// Acquires single-instance UI ownership or wakes an existing hidden `--ui` process.
pub fn acquire_ui_instance_or_signal() -> Result<UiStartupRole, Win32Error> {
    acquire_ui_instance_or_signal_named(UI_MUTEX_NAME, UI_SHOW_EVENT_NAME)
}

pub fn acquire_ui_instance_or_signal_named(
    mutex_name: &str,
    event_name: &str,
) -> Result<UiStartupRole, Win32Error> {
    #[cfg(windows)]
    {
        win::acquire_or_signal(mutex_name, event_name)
    }
    #[cfg(not(windows))]
    {
        let _ = (mutex_name, event_name);
        Ok(UiStartupRole::Primary(UiInstanceGuard {
            _mutex: SingleInstanceMutex::acquire(mutex_name)?,
        }))
    }
}

/// RAII guard holding the UI instance mutex and wake event until GPUI teardown begins.
pub struct UiInstanceGuard {
    _mutex: SingleInstanceMutex,
    #[cfg(windows)]
    inner: Option<win::UiEventHandles>,
    #[cfg(windows)]
    listener: Option<JoinHandle<()>>,
    #[cfg(windows)]
    on_show_cb: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
}

impl UiInstanceGuard {
    /// Spawns a background Win32 waiter thread invoking `on_show` whenever another launch
    /// signals the UI wake event.
    pub fn spawn_show_listener(
        &mut self,
        on_show: impl Fn() + Send + Sync + 'static,
    ) -> Result<(), Win32Error> {
        #[cfg(windows)]
        {
            let cb = std::sync::Arc::new(on_show);
            self.on_show_cb = Some(cb.clone());
            self.start_listener_with(cb)
        }
        #[cfg(not(windows))]
        {
            let _ = on_show;
            Ok(())
        }
    }

    #[cfg(windows)]
    fn start_listener_with(
        &mut self,
        on_show: std::sync::Arc<dyn Fn() + Send + Sync>,
    ) -> Result<(), Win32Error> {
        if let Some(handles) = &self.inner {
            handles.reset_stop();
            let cloned = handles.clone();
            let jh = std::thread::Builder::new()
                .name("lumos-ui-wake".to_string())
                .spawn(move || {
                    win::run_show_wait_loop(cloned, move || on_show());
                })
                .map_err(|e| {
                    Win32Error::Platform(format!("failed to spawn UI wake listener: {e}"))
                })?;
            self.listener = Some(jh);
        }
        Ok(())
    }

    /// Non-blocking poll checking whether a show signal arrived just before idle teardown.
    pub fn take_pending_show(&self) -> bool {
        #[cfg(windows)]
        {
            self.inner
                .as_ref()
                .is_some_and(win::UiEventHandles::take_pending_show)
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    /// Atomically checks for a pending wake signal and, if none arrived, closes the wake event
    /// so no concurrent tray launch can signal this exiting instance before `release_for_shutdown`.
    /// Returns `true` if a wake signal was pending and teardown MUST abort to re-show.
    pub fn abort_shutdown_if_pending_show(&mut self) -> bool {
        #[cfg(windows)]
        {
            let Some(gate_name) = self.inner.as_ref().map(|h| h.gate_mutex_name.clone()) else {
                return false;
            };
            let _gate = win::WakeGateLock::acquire(&gate_name);
            if let Some(handles) = &self.inner {
                handles.signal_stop();
            }
            if let Some(jh) = self.listener.take() {
                let _ = jh.join();
            }
            if self
                .inner
                .as_ref()
                .is_some_and(win::UiEventHandles::take_pending_show)
            {
                if let Some(cb) = self.on_show_cb.clone() {
                    let _ = self.start_listener_with(cb);
                }
                return true;
            }
            self.inner = None;
            false
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    /// Stops the wake listener and releases the named event & mutex handles cleanly
    /// immediately before `cx.quit()`.
    pub fn release_for_shutdown(mut self) {
        #[cfg(windows)]
        {
            self.cleanup_win();
        }
    }

    #[cfg(windows)]
    fn cleanup_win(&mut self) {
        let gate_name = self.inner.as_ref().map(|h| h.gate_mutex_name.clone());
        let _gate = gate_name.as_deref().and_then(win::WakeGateLock::acquire);
        if let Some(handles) = &self.inner {
            handles.signal_stop();
        }
        if let Some(jh) = self.listener.take() {
            let _ = jh.join();
        }
        self.inner = None;
    }
}

impl Drop for UiInstanceGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            self.cleanup_win();
        }
    }
}

#[cfg(windows)]
mod win {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{
        CreateEventW, CreateMutexW, EVENT_MODIFY_STATE, INFINITE, OpenEventW, ReleaseMutex,
        ResetEvent, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
    };
    use windows::core::PCWSTR;

    use super::{UiInstanceGuard, UiStartupRole};
    use crate::{SingleInstanceMutex, Win32Error};

    fn to_wide_null(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    struct OwnedHandle(HANDLE);

    // SAFETY: Win32 event/mutex handles can be waited/signaled/closed across threads safely.
    unsafe impl Send for OwnedHandle {}
    unsafe impl Sync for OwnedHandle {}

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_invalid() && !self.0.0.is_null() {
                // SAFETY: `self.0` was returned by `CreateEventW`, `OpenEventW`, or `CreateMutexW`.
                unsafe {
                    let _ = CloseHandle(self.0);
                }
                self.0 = HANDLE::default();
            }
        }
    }

    pub(super) struct WakeGateLock {
        handle: OwnedHandle,
        acquired: bool,
    }

    impl WakeGateLock {
        pub fn acquire(gate_name: &str) -> Option<Self> {
            let name_w = to_wide_null(gate_name);
            // SAFETY: Valid null-terminated mutex name.
            let handle = unsafe { CreateMutexW(None, false, PCWSTR(name_w.as_ptr())) }.ok()?;
            // SAFETY: Bounded 500ms wait on valid mutex handle prevents deadlocks.
            let wait = unsafe { WaitForSingleObject(handle, 500) };
            let acquired = wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED;
            Some(Self {
                handle: OwnedHandle(handle),
                acquired,
            })
        }
    }

    impl Drop for WakeGateLock {
        fn drop(&mut self) {
            if self.acquired && !self.handle.0.is_invalid() && !self.handle.0.0.is_null() {
                // SAFETY: Current thread owns this mutex from `WaitForSingleObject`.
                unsafe {
                    let _ = ReleaseMutex(self.handle.0);
                }
            }
        }
    }

    #[derive(Clone)]
    pub(super) struct UiEventHandles {
        pub(super) gate_mutex_name: String,
        show_event: Arc<OwnedHandle>,
        stop_event: Arc<OwnedHandle>,
        pending_wake: Arc<AtomicBool>,
    }

    impl UiEventHandles {
        fn create(event_name: &str) -> Result<Self, Win32Error> {
            let name_w = to_wide_null(event_name);
            // SAFETY: Valid null-terminated name; auto-reset initial=false event.
            let show_handle = unsafe { CreateEventW(None, false, false, PCWSTR(name_w.as_ptr())) }
                .map_err(|e| {
                    Win32Error::Platform(format!("CreateEventW('{event_name}') failed: {e}"))
                })?;

            // SAFETY: Unnamed manual-reset stop event.
            let stop_handle =
                unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.map_err(|e| {
                    // SAFETY: Clean up `show_handle` before returning error.
                    unsafe {
                        let _ = CloseHandle(show_handle);
                    }
                    Win32Error::Platform(format!("CreateEventW(stop) failed: {e}"))
                })?;

            Ok(Self {
                gate_mutex_name: format!("{event_name}_Gate"),
                show_event: Arc::new(OwnedHandle(show_handle)),
                stop_event: Arc::new(OwnedHandle(stop_handle)),
                pending_wake: Arc::new(AtomicBool::new(false)),
            })
        }

        pub fn signal_stop(&self) {
            // SAFETY: `self.stop_event.0` is valid until `OwnedHandle::drop`.
            unsafe {
                let _ = SetEvent(self.stop_event.0);
            }
        }

        pub fn reset_stop(&self) {
            // SAFETY: `self.stop_event.0` is valid until `OwnedHandle::drop`.
            unsafe {
                let _ = ResetEvent(self.stop_event.0);
            }
        }

        pub fn take_pending_show(&self) -> bool {
            let flag = self.pending_wake.swap(false, Ordering::SeqCst);
            // SAFETY: Zero-timeout poll on valid auto-reset event.
            let kernel = unsafe { WaitForSingleObject(self.show_event.0, 0) == WAIT_OBJECT_0 };
            flag || kernel
        }
    }

    pub fn try_signal_existing_event(event_name: &str) -> bool {
        let gate_name = format!("{event_name}_Gate");
        let _gate = WakeGateLock::acquire(&gate_name);
        let name_w = to_wide_null(event_name);
        // SAFETY: `name_w` is null-terminated; closes handle immediately via `OwnedHandle`.
        let Ok(handle) =
            (unsafe { OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(name_w.as_ptr())) })
        else {
            return false;
        };
        let guard = OwnedHandle(handle);
        // SAFETY: `guard.0` is open with `EVENT_MODIFY_STATE`.
        unsafe { SetEvent(guard.0) }.is_ok()
    }

    pub fn acquire_or_signal(
        mutex_name: &str,
        event_name: &str,
    ) -> Result<UiStartupRole, Win32Error> {
        for attempt in 0..40 {
            match SingleInstanceMutex::acquire(mutex_name) {
                Ok(mutex) => {
                    let handles = UiEventHandles::create(event_name)?;
                    return Ok(UiStartupRole::Primary(UiInstanceGuard {
                        _mutex: mutex,
                        inner: Some(handles),
                        listener: None,
                        on_show_cb: None,
                    }));
                }
                Err(Win32Error::AlreadyRunning(_)) => {
                    if try_signal_existing_event(event_name) {
                        return Ok(UiStartupRole::SignaledExisting);
                    }
                    // Primary may be finishing DirectX/window teardown before releasing `_mutex`; retry briefly.
                    if attempt < 39 {
                        std::thread::sleep(Duration::from_millis(25));
                    }
                }
                Err(err) => return Err(err),
            }
        }

        Err(Win32Error::AlreadyRunning(mutex_name.to_string()))
    }

    pub(super) fn run_show_wait_loop(handles: UiEventHandles, on_show: impl Fn()) {
        let wait_handles = [handles.show_event.0, handles.stop_event.0];
        loop {
            // SAFETY: Both handles remain valid via `Arc<OwnedHandle>` inside `handles`.
            let res = unsafe { WaitForMultipleObjects(&wait_handles, false, INFINITE) };
            if res == WAIT_OBJECT_0 {
                handles.pending_wake.store(true, Ordering::SeqCst);
                on_show();
            } else {
                // `WAIT_OBJECT_0 + 1` (stop_event) or error -> exit thread cleanly.
                break;
            }
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use super::*;

    #[test]
    fn ui_instance_mutex_signals_existing_and_releases_cleanly() {
        let pid = std::process::id();
        let mutex_name = format!(r"Local\LumosUiTestMutex_{pid}");
        let event_name = format!(r"Local\LumosUiTestEvent_{pid}");

        let UiStartupRole::Primary(mut primary) =
            acquire_ui_instance_or_signal_named(&mutex_name, &event_name).expect("primary acquire")
        else {
            panic!("first caller must be primary");
        };

        let woke = Arc::new(AtomicUsize::new(0));
        let woke_cb = Arc::clone(&woke);
        primary
            .spawn_show_listener(move || {
                woke_cb.fetch_add(1, Ordering::SeqCst);
            })
            .expect("spawn listener");

        let second = acquire_ui_instance_or_signal_named(&mutex_name, &event_name)
            .expect("second caller signals existing");
        assert!(matches!(second, UiStartupRole::SignaledExisting));

        for _ in 0..40 {
            if woke.load(Ordering::SeqCst) >= 1 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(woke.load(Ordering::SeqCst), 1);
        assert!(primary.take_pending_show());

        // Signaling again before shutdown aborts teardown and keeps listener active.
        assert!(try_signal_existing_ui_named(&event_name));
        assert!(primary.abort_shutdown_if_pending_show());

        // Without another signal, abort_shutdown_if_pending_show closes wake event cleanly.
        assert!(!primary.abort_shutdown_if_pending_show());
        assert!(!try_signal_existing_ui_named(&event_name));

        primary.release_for_shutdown();

        // After shutdown release, a new primary acquires cleanly and sees no stale signal
        assert!(!try_signal_existing_ui_named(&event_name));
        let UiStartupRole::Primary(reacquired) =
            acquire_ui_instance_or_signal_named(&mutex_name, &event_name)
                .expect("reacquire after shutdown")
        else {
            panic!("should reacquire primary after release");
        };
        reacquired.release_for_shutdown();
    }
}
