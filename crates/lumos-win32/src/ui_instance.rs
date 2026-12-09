//! Single-instance `--ui` coordinator and re-open wake signaling during the 15 s idle grace window.

use std::thread::JoinHandle;

use crate::{SingleInstanceMutex, Win32Error};

/// Per-session Win32 mutex ensuring only one `--ui` GPUI process runs at a time.
pub const UI_MUTEX_NAME: &str = r"Local\LumosUiInstanceMutex";
/// Named Win32 auto-reset event signaled when the tray or CLI launches `--ui` while an existing
/// hidden `--ui` process is still alive inside its 15-second idle grace window.
pub const UI_SHOW_EVENT_NAME: &str = r"Local\LumosUiShowEvent";
/// Named Win32 auto-reset event signaled when the tray or CLI launches `--ui --dashboard` while
/// an existing `--ui` process is already running.
pub const UI_SHOW_DASHBOARD_EVENT_NAME: &str = r"Local\LumosUiShowDashboardEvent";
/// Named Win32 auto-reset event signaled by the toggle-window hotkey while an
/// existing `--ui` process is running; the UI toggles Flyout visibility itself.
pub const UI_TOGGLE_EVENT_NAME: &str = r"Local\LumosUiToggleEvent";

/// Target UI window requested by an `--ui` launch or wake signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiWakeTarget {
    Flyout,
    Dashboard,
    /// Toggle Flyout visibility (hotkey only; a fresh launch shows the Flyout).
    ToggleFlyout,
}

/// Pending wake signals recorded across the Flyout / Dashboard / toggle wake events.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PendingUiWakes {
    pub flyout: bool,
    pub dashboard: bool,
    pub toggle_flyout: bool,
}

impl PendingUiWakes {
    #[must_use]
    pub fn any(self) -> bool {
        self.flyout || self.dashboard || self.toggle_flyout
    }
}

/// Result of attempting to become the primary `--ui` process.
pub enum UiStartupRole {
    /// This process acquired the UI mutex and should host the GPUI flyout/dashboard.
    Primary(UiInstanceGuard),
    /// An existing `--ui` process was already running and has been signaled to re-show.
    SignaledExisting,
}

/// Signals an existing `--ui` instance to wake and show its flyout window, returning `true`
/// if the wake event existed and was signaled.
pub fn try_signal_existing_ui() -> bool {
    try_signal_existing_ui_for(UiWakeTarget::Flyout)
}

/// Signals an existing `--ui` instance to open and focus its Dashboard window, returning `true`
/// if the wake event existed and was signaled.
pub fn try_signal_existing_dashboard() -> bool {
    try_signal_existing_ui_for(UiWakeTarget::Dashboard)
}

/// Signals an existing `--ui` instance to wake the requested [`UiWakeTarget`].
pub fn try_signal_existing_ui_for(target: UiWakeTarget) -> bool {
    try_signal_existing_ui_named_for(
        UI_MUTEX_NAME,
        UI_SHOW_EVENT_NAME,
        UI_SHOW_DASHBOARD_EVENT_NAME,
        UI_TOGGLE_EVENT_NAME,
        target,
    )
}

pub fn try_signal_existing_ui_named(event_name: &str) -> bool {
    #[cfg(windows)]
    {
        let gate_name = format!("{event_name}_Gate");
        win::try_signal_existing_event(event_name, &gate_name)
    }
    #[cfg(not(windows))]
    {
        let _ = event_name;
        false
    }
}

pub fn try_signal_existing_ui_named_for(
    _mutex_name: &str,
    flyout_event_name: &str,
    dashboard_event_name: &str,
    toggle_event_name: &str,
    target: UiWakeTarget,
) -> bool {
    #[cfg(windows)]
    {
        let gate_name = format!("{flyout_event_name}_Gate");
        let event_name = match target {
            UiWakeTarget::Flyout => flyout_event_name,
            UiWakeTarget::Dashboard => dashboard_event_name,
            UiWakeTarget::ToggleFlyout => toggle_event_name,
        };
        win::try_signal_existing_event(event_name, &gate_name)
    }
    #[cfg(not(windows))]
    {
        let _ = (
            flyout_event_name,
            dashboard_event_name,
            toggle_event_name,
            target,
        );
        false
    }
}

/// Acquires single-instance UI ownership or wakes an existing hidden `--ui` process (Flyout).
pub fn acquire_ui_instance_or_signal() -> Result<UiStartupRole, Win32Error> {
    acquire_ui_instance_or_signal_for(UiWakeTarget::Flyout)
}

/// Acquires single-instance UI ownership or wakes an existing `--ui` process for `target`.
pub fn acquire_ui_instance_or_signal_for(
    target: UiWakeTarget,
) -> Result<UiStartupRole, Win32Error> {
    acquire_ui_instance_or_signal_named_for(
        UI_MUTEX_NAME,
        UI_SHOW_EVENT_NAME,
        UI_SHOW_DASHBOARD_EVENT_NAME,
        UI_TOGGLE_EVENT_NAME,
        target,
    )
}

pub fn acquire_ui_instance_or_signal_named(
    mutex_name: &str,
    event_name: &str,
) -> Result<UiStartupRole, Win32Error> {
    let dashboard_event_name = format!("{event_name}_Dashboard");
    let toggle_event_name = format!("{event_name}_Toggle");
    acquire_ui_instance_or_signal_named_for(
        mutex_name,
        event_name,
        &dashboard_event_name,
        &toggle_event_name,
        UiWakeTarget::Flyout,
    )
}

pub fn acquire_ui_instance_or_signal_named_for(
    mutex_name: &str,
    flyout_event_name: &str,
    dashboard_event_name: &str,
    toggle_event_name: &str,
    target: UiWakeTarget,
) -> Result<UiStartupRole, Win32Error> {
    #[cfg(windows)]
    {
        win::acquire_or_signal(
            mutex_name,
            flyout_event_name,
            dashboard_event_name,
            toggle_event_name,
            target,
        )
    }
    #[cfg(not(windows))]
    {
        let _ = (
            mutex_name,
            flyout_event_name,
            dashboard_event_name,
            toggle_event_name,
            target,
        );
        Ok(UiStartupRole::Primary(UiInstanceGuard {
            _mutex: SingleInstanceMutex::acquire(mutex_name)?,
        }))
    }
}

/// RAII guard holding the UI instance mutex and wake events until GPUI teardown begins.
pub struct UiInstanceGuard {
    _mutex: SingleInstanceMutex,
    #[cfg(windows)]
    inner: Option<win::UiEventHandles>,
    #[cfg(windows)]
    listener: Option<JoinHandle<()>>,
    #[cfg(windows)]
    on_wake_cb: Option<std::sync::Arc<dyn Fn(UiWakeTarget) + Send + Sync>>,
}

impl UiInstanceGuard {
    /// Spawns a background Win32 waiter thread invoking `on_show` whenever another launch
    /// signals the Flyout or Dashboard wake event.
    pub fn spawn_show_listener(
        &mut self,
        on_show: impl Fn() + Send + Sync + 'static,
    ) -> Result<(), Win32Error> {
        self.spawn_wake_listener(move |_| on_show())
    }

    /// Spawns a background Win32 waiter thread invoking `on_wake(target)` whenever another
    /// launch signals either the Flyout or Dashboard wake event.
    pub fn spawn_wake_listener(
        &mut self,
        on_wake: impl Fn(UiWakeTarget) + Send + Sync + 'static,
    ) -> Result<(), Win32Error> {
        #[cfg(windows)]
        {
            let cb = std::sync::Arc::new(on_wake);
            self.on_wake_cb = Some(cb.clone());
            self.start_listener_with(cb)
        }
        #[cfg(not(windows))]
        {
            let _ = on_wake;
            Ok(())
        }
    }

    #[cfg(windows)]
    fn start_listener_with(
        &mut self,
        on_wake: std::sync::Arc<dyn Fn(UiWakeTarget) + Send + Sync>,
    ) -> Result<(), Win32Error> {
        if let Some(handles) = &self.inner {
            handles.reset_stop();
            let cloned = handles.clone();
            let jh = std::thread::Builder::new()
                .name("lumos-ui-wake".to_string())
                .spawn(move || {
                    win::run_show_wait_loop(cloned, move |target| on_wake(target));
                })
                .map_err(|e| {
                    Win32Error::Platform(format!("failed to spawn UI wake listener: {e}"))
                })?;
            self.listener = Some(jh);
        }
        Ok(())
    }

    /// Non-blocking poll checking whether any show signal arrived just before idle teardown.
    pub fn take_pending_show(&self) -> bool {
        self.take_pending_wakes().any()
    }

    /// Non-blocking poll returning pending Flyout and/or Dashboard wake signals.
    pub fn take_pending_wakes(&self) -> PendingUiWakes {
        #[cfg(windows)]
        {
            self.inner.as_ref().map_or(
                PendingUiWakes::default(),
                win::UiEventHandles::take_pending_wakes,
            )
        }
        #[cfg(not(windows))]
        {
            PendingUiWakes::default()
        }
    }

    /// Atomically checks for any pending wake signal and, if none arrived, closes both wake events
    /// so no concurrent tray launch can signal this exiting instance before `release_for_shutdown`.
    /// Returns `true` if a wake signal was pending and teardown MUST abort to re-show.
    pub fn abort_shutdown_if_pending_show(&mut self) -> bool {
        self.abort_shutdown_if_pending_wake().any()
    }

    /// Atomically checks for pending Flyout/Dashboard wake signals under the shared wake gate,
    /// restarting the wake listener if either signal was pending, or closing both wake events
    /// cleanly if no signal arrived.
    pub fn abort_shutdown_if_pending_wake(&mut self) -> PendingUiWakes {
        #[cfg(windows)]
        {
            let Some(gate_name) = self.inner.as_ref().map(|h| h.gate_mutex_name.clone()) else {
                return PendingUiWakes::default();
            };
            let _gate = win::WakeGateLock::acquire(&gate_name);
            if let Some(handles) = &self.inner {
                handles.signal_stop();
            }
            if let Some(jh) = self.listener.take() {
                let _ = jh.join();
            }
            let pending = self.inner.as_ref().map_or(
                PendingUiWakes::default(),
                win::UiEventHandles::take_pending_wakes,
            );
            if pending.any() {
                if let Some(cb) = self.on_wake_cb.clone() {
                    let _ = self.start_listener_with(cb);
                }
                return pending;
            }
            self.inner = None;
            PendingUiWakes::default()
        }
        #[cfg(not(windows))]
        {
            PendingUiWakes::default()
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

    use super::{PendingUiWakes, UiInstanceGuard, UiStartupRole, UiWakeTarget};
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
        flyout_event: Arc<OwnedHandle>,
        dashboard_event: Arc<OwnedHandle>,
        toggle_event: Arc<OwnedHandle>,
        stop_event: Arc<OwnedHandle>,
        pending_flyout_wake: Arc<AtomicBool>,
        pending_dashboard_wake: Arc<AtomicBool>,
        pending_toggle_wake: Arc<AtomicBool>,
    }

    impl UiEventHandles {
        fn create(
            flyout_event_name: &str,
            dashboard_event_name: &str,
            toggle_event_name: &str,
        ) -> Result<Self, Win32Error> {
            let flyout_w = to_wide_null(flyout_event_name);
            // SAFETY: Valid null-terminated name; auto-reset initial=false event.
            let flyout_handle =
                unsafe { CreateEventW(None, false, false, PCWSTR(flyout_w.as_ptr())) }.map_err(
                    |e| {
                        Win32Error::Platform(format!(
                            "CreateEventW('{flyout_event_name}') failed: {e}"
                        ))
                    },
                )?;
            let flyout_guard = Arc::new(OwnedHandle(flyout_handle));

            let dash_w = to_wide_null(dashboard_event_name);
            // SAFETY: Valid null-terminated name; auto-reset initial=false event.
            let dash_handle = unsafe { CreateEventW(None, false, false, PCWSTR(dash_w.as_ptr())) }
                .map_err(|e| {
                    Win32Error::Platform(format!(
                        "CreateEventW('{dashboard_event_name}') failed: {e}"
                    ))
                })?;
            let dash_guard = Arc::new(OwnedHandle(dash_handle));

            let toggle_w = to_wide_null(toggle_event_name);
            // SAFETY: Valid null-terminated name; auto-reset initial=false event.
            let toggle_handle =
                unsafe { CreateEventW(None, false, false, PCWSTR(toggle_w.as_ptr())) }.map_err(
                    |e| {
                        Win32Error::Platform(format!(
                            "CreateEventW('{toggle_event_name}') failed: {e}"
                        ))
                    },
                )?;
            let toggle_guard = Arc::new(OwnedHandle(toggle_handle));

            // SAFETY: Unnamed manual-reset stop event.
            let stop_handle = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
                .map_err(|e| Win32Error::Platform(format!("CreateEventW(stop) failed: {e}")))?;

            Ok(Self {
                gate_mutex_name: format!("{flyout_event_name}_Gate"),
                flyout_event: flyout_guard,
                dashboard_event: dash_guard,
                toggle_event: toggle_guard,
                stop_event: Arc::new(OwnedHandle(stop_handle)),
                pending_flyout_wake: Arc::new(AtomicBool::new(false)),
                pending_dashboard_wake: Arc::new(AtomicBool::new(false)),
                pending_toggle_wake: Arc::new(AtomicBool::new(false)),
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

        pub fn take_pending_wakes(&self) -> PendingUiWakes {
            let flyout_flag = self.pending_flyout_wake.swap(false, Ordering::SeqCst);
            let dash_flag = self.pending_dashboard_wake.swap(false, Ordering::SeqCst);
            let toggle_flag = self.pending_toggle_wake.swap(false, Ordering::SeqCst);
            // SAFETY: Zero-timeout polls on valid auto-reset events.
            let flyout_kernel =
                unsafe { WaitForSingleObject(self.flyout_event.0, 0) == WAIT_OBJECT_0 };
            let dash_kernel =
                unsafe { WaitForSingleObject(self.dashboard_event.0, 0) == WAIT_OBJECT_0 };
            let toggle_kernel =
                unsafe { WaitForSingleObject(self.toggle_event.0, 0) == WAIT_OBJECT_0 };
            PendingUiWakes {
                flyout: flyout_flag || flyout_kernel,
                dashboard: dash_flag || dash_kernel,
                toggle_flyout: toggle_flag || toggle_kernel,
            }
        }
    }

    pub fn try_signal_existing_event(event_name: &str, gate_name: &str) -> bool {
        let _gate = WakeGateLock::acquire(gate_name);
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
        flyout_event_name: &str,
        dashboard_event_name: &str,
        toggle_event_name: &str,
        target: UiWakeTarget,
    ) -> Result<UiStartupRole, Win32Error> {
        let gate_name = format!("{flyout_event_name}_Gate");
        let target_event = match target {
            UiWakeTarget::Flyout => flyout_event_name,
            UiWakeTarget::Dashboard => dashboard_event_name,
            UiWakeTarget::ToggleFlyout => toggle_event_name,
        };
        for attempt in 0..40 {
            match SingleInstanceMutex::acquire(mutex_name) {
                Ok(mutex) => {
                    let handles = UiEventHandles::create(
                        flyout_event_name,
                        dashboard_event_name,
                        toggle_event_name,
                    )?;
                    return Ok(UiStartupRole::Primary(UiInstanceGuard {
                        _mutex: mutex,
                        inner: Some(handles),
                        listener: None,
                        on_wake_cb: None,
                    }));
                }
                Err(Win32Error::AlreadyRunning(_)) => {
                    if try_signal_existing_event(target_event, &gate_name) {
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

    pub(super) fn run_show_wait_loop(handles: UiEventHandles, on_wake: impl Fn(UiWakeTarget)) {
        let wait_handles = [
            handles.flyout_event.0,
            handles.dashboard_event.0,
            handles.toggle_event.0,
            handles.stop_event.0,
        ];
        loop {
            // SAFETY: All handles remain valid via `Arc<OwnedHandle>` inside `handles`.
            let res = unsafe { WaitForMultipleObjects(&wait_handles, false, INFINITE) };
            if res.0 == WAIT_OBJECT_0.0 {
                handles.pending_flyout_wake.store(true, Ordering::SeqCst);
                on_wake(UiWakeTarget::Flyout);
            } else if res.0 == WAIT_OBJECT_0.0 + 1 {
                handles.pending_dashboard_wake.store(true, Ordering::SeqCst);
                on_wake(UiWakeTarget::Dashboard);
            } else if res.0 == WAIT_OBJECT_0.0 + 2 {
                handles.pending_toggle_wake.store(true, Ordering::SeqCst);
                on_wake(UiWakeTarget::ToggleFlyout);
            } else {
                // `WAIT_OBJECT_0 + 3` (stop_event) or error -> exit thread cleanly.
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

    #[test]
    fn dual_wake_events_route_flyout_and_dashboard_independently_under_shared_gate() {
        use std::sync::Mutex;

        let pid = std::process::id();
        let mutex_name = format!(r"Local\LumosUiDualTestMutex_{pid}");
        let flyout_event = format!(r"Local\LumosUiDualTestFlyout_{pid}");
        let dash_event = format!(r"Local\LumosUiDualTestDash_{pid}");
        let toggle_event = format!(r"Local\LumosUiDualTestToggle_{pid}");

        let UiStartupRole::Primary(mut primary) = acquire_ui_instance_or_signal_named_for(
            &mutex_name,
            &flyout_event,
            &dash_event,
            &toggle_event,
            UiWakeTarget::Flyout,
        )
        .expect("primary acquire") else {
            panic!("first caller must be primary");
        };

        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_cb = Arc::clone(&seen);
        primary
            .spawn_wake_listener(move |target| {
                seen_cb.lock().unwrap().push(target);
            })
            .expect("spawn dual wake listener");

        let dash_caller = acquire_ui_instance_or_signal_named_for(
            &mutex_name,
            &flyout_event,
            &dash_event,
            &toggle_event,
            UiWakeTarget::Dashboard,
        )
        .expect("dashboard caller signals existing");
        assert!(matches!(dash_caller, UiStartupRole::SignaledExisting));

        let flyout_caller = acquire_ui_instance_or_signal_named_for(
            &mutex_name,
            &flyout_event,
            &dash_event,
            &toggle_event,
            UiWakeTarget::Flyout,
        )
        .expect("flyout caller signals existing");
        assert!(matches!(flyout_caller, UiStartupRole::SignaledExisting));

        let toggle_caller = acquire_ui_instance_or_signal_named_for(
            &mutex_name,
            &flyout_event,
            &dash_event,
            &toggle_event,
            UiWakeTarget::ToggleFlyout,
        )
        .expect("toggle caller signals existing");
        assert!(matches!(toggle_caller, UiStartupRole::SignaledExisting));

        for _ in 0..40 {
            if seen.lock().unwrap().len() >= 3 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let observed = seen.lock().unwrap().clone();
        assert_eq!(observed.len(), 3);
        assert!(observed.contains(&UiWakeTarget::Dashboard));
        assert!(observed.contains(&UiWakeTarget::Flyout));
        assert!(observed.contains(&UiWakeTarget::ToggleFlyout));
        assert_eq!(
            primary.take_pending_wakes(),
            PendingUiWakes {
                flyout: true,
                dashboard: true,
                toggle_flyout: true
            }
        );

        // Signaling dashboard right before shutdown aborts teardown with dashboard flag set.
        assert!(try_signal_existing_ui_named_for(
            &mutex_name,
            &flyout_event,
            &dash_event,
            &toggle_event,
            UiWakeTarget::Dashboard
        ));
        assert_eq!(
            primary.abort_shutdown_if_pending_wake(),
            PendingUiWakes {
                flyout: false,
                dashboard: true,
                toggle_flyout: false
            }
        );

        // Without another signal, abort closes all events cleanly under the shared gate.
        assert_eq!(
            primary.abort_shutdown_if_pending_wake(),
            PendingUiWakes::default()
        );
        assert!(!try_signal_existing_ui_named_for(
            &mutex_name,
            &flyout_event,
            &dash_event,
            &toggle_event,
            UiWakeTarget::Flyout
        ));
        assert!(!try_signal_existing_ui_named_for(
            &mutex_name,
            &flyout_event,
            &dash_event,
            &toggle_event,
            UiWakeTarget::Dashboard
        ));
        assert!(!try_signal_existing_ui_named_for(
            &mutex_name,
            &flyout_event,
            &dash_event,
            &toggle_event,
            UiWakeTarget::ToggleFlyout
        ));

        primary.release_for_shutdown();
    }
}
