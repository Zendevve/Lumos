//! Dedicated Win32 message-pump thread uniting hidden power/display HWND,
//! `tray-icon` + `muda`, `global-hotkey`, and `SetWinEventHook` watchers.

use std::collections::BTreeMap;
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use lumos_core::config::HotkeysConfig;
use lumos_core::state::ForegroundContext;
use tokio::sync::mpsc::UnboundedSender;

use crate::Win32Error;
use crate::hotkey::{HotkeyAction, LumosHotkeys, hotkey_manager_unavailable_errors};
use crate::power_events::{HiddenEventWindow, PowerWindowEvent, TrayRetryHandle};
use crate::tray::{LumosTray, TrayAction, TrayStateUpdate};
use crate::window_watch::WindowWatcher;

const TRAY_TOOLTIP_RETRY_DELAY_MS: u32 = 300;

/// Events delivered from the Win32 message-pump thread to the daemon coordinator.
#[derive(Debug)]
pub enum Win32Event {
    DisplayChanged,
    PowerSuspend,
    PowerResume,
    SessionLocked,
    SessionUnlocked,
    ForegroundChanged(ForegroundContext),
    TrayAction(TrayAction),
    HotkeyAction(HotkeyAction),
    HotkeyErrors(BTreeMap<String, String>),
    CloseRequested,
    EndSessionRequested(Option<SyncSender<()>>),
}

/// Control commands sent from the daemon coordinator to the Win32 message-pump thread.
#[derive(Debug, Clone)]
pub enum Win32Control {
    UpdateTray(TrayStateUpdate),
    UpdateHotkeys(HotkeysConfig),
    ShowToast(String),
    /// Slider-overlay HUD (#78): bar + percent for a brightness hotkey
    /// action, drawn by the same lazily-created OSD host window.
    ShowSlider {
        percent: u8,
    },
    Shutdown,
}

/// Configuration flags controlling which Win32 integrations are enabled on the pump thread.
#[derive(Debug, Clone)]
pub struct Win32HostOptions {
    pub enable_power_window: bool,
    pub enable_tray: bool,
    pub enable_hotkeys: bool,
    pub enable_window_watch: bool,
    pub initial_tray_state: TrayStateUpdate,
    pub hotkeys: HotkeysConfig,
}

impl Default for Win32HostOptions {
    fn default() -> Self {
        Self {
            enable_power_window: true,
            enable_tray: true,
            enable_hotkeys: true,
            enable_window_watch: true,
            initial_tray_state: TrayStateUpdate::default(),
            hotkeys: HotkeysConfig::default(),
        }
    }
}

/// Handle to the running Win32 message-pump thread.
pub struct Win32HostHandle {
    controls: Arc<Mutex<Vec<Win32Control>>>,
    wake_fn: Arc<dyn Fn() + Send + Sync>,
    quit_fn: Arc<dyn Fn() + Send + Sync>,
    join_handle: Option<JoinHandle<()>>,
}

impl Win32HostHandle {
    /// Spawns the dedicated Win32 message-pump thread and waits until all requested Win32
    /// hooks/windows are initialized (or returns an error if initialization failed).
    pub fn spawn(
        options: Win32HostOptions,
        event_tx: UnboundedSender<Win32Event>,
    ) -> Result<Self, Win32Error> {
        #[cfg(windows)]
        {
            win::spawn_host(options, event_tx)
        }
        #[cfg(not(windows))]
        {
            let _ = (options, event_tx);
            Err(Win32Error::Platform(
                "Win32 message-pump host is only supported on Windows".to_string(),
            ))
        }
    }

    /// Enqueues a control update onto the Win32 message-pump thread.
    pub fn send_control(&self, control: Win32Control) {
        self.controls
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(control);
        (self.wake_fn)();
    }

    /// Requests the Win32 message-pump thread to exit cleanly and joins it.
    pub fn shutdown_and_join(&mut self) {
        self.send_control(Win32Control::Shutdown);
        (self.quit_fn)();
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for Win32HostHandle {
    fn drop(&mut self) {
        self.shutdown_and_join();
    }
}

#[cfg(windows)]
mod win {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::mpsc;

    use tracing::{debug, error, warn};
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, GetMessageW, MSG, PostThreadMessageW, TranslateMessage, WM_QUIT,
    };

    use super::*;

    /// Wake closure posting `WM_APP + 1` to the pump hidden window (or
    /// thread queue when no hidden window), unblocking `GetMessageW`.
    fn pump_wake_fn(thread_id: u32, hwnd_raw: isize) -> Arc<dyn Fn() + Send + Sync> {
        Arc::new(move || {
            if hwnd_raw != 0 {
                // SAFETY: Posting custom `WM_APP + 1` to the hidden window created on the pump thread.
                unsafe {
                    let _ = windows::Win32::UI::WindowsAndMessaging::PostMessageW(
                        Some(HWND(hwnd_raw as *mut core::ffi::c_void)),
                        windows::Win32::UI::WindowsAndMessaging::WM_APP + 1,
                        windows::Win32::Foundation::WPARAM(0),
                        windows::Win32::Foundation::LPARAM(0),
                    );
                }
            } else {
                // SAFETY: Fallback thread message to wake `GetMessageW` when hidden window disabled.
                unsafe {
                    let _ = PostThreadMessageW(
                        thread_id,
                        windows::Win32::UI::WindowsAndMessaging::WM_APP + 1,
                        windows::Win32::Foundation::WPARAM(0),
                        windows::Win32::Foundation::LPARAM(0),
                    );
                }
            }
        })
    }

    pub fn spawn_host(
        options: Win32HostOptions,
        event_tx: UnboundedSender<Win32Event>,
    ) -> Result<Win32HostHandle, Win32Error> {
        let controls: Arc<Mutex<Vec<Win32Control>>> = Arc::new(Mutex::new(Vec::new()));
        let controls_clone = Arc::clone(&controls);

        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(u32, isize), Win32Error>>(1);

        let join_handle = thread::Builder::new()
            .name("lumos-win32-pump".to_string())
            .spawn(move || {
                run_message_pump(options, event_tx, controls_clone, ready_tx);
            })
            .map_err(|e| {
                Win32Error::Platform(format!("failed to spawn Win32 message-pump thread: {e}"))
            })?;

        let (thread_id, hwnd_raw) = ready_rx.recv().map_err(|_| {
            Win32Error::Platform(
                "Win32 message-pump thread exited before reporting initialization".to_string(),
            )
        })??;

        let wake_fn = pump_wake_fn(thread_id, hwnd_raw);

        let quit_fn: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if hwnd_raw != 0 {
                // SAFETY: Posting `WM_APP + 2` asks the pump thread's window proc to `PostQuitMessage(0)`.
                unsafe {
                    let _ = windows::Win32::UI::WindowsAndMessaging::PostMessageW(
                        Some(HWND(hwnd_raw as *mut core::ffi::c_void)),
                        windows::Win32::UI::WindowsAndMessaging::WM_APP + 2,
                        windows::Win32::Foundation::WPARAM(0),
                        windows::Win32::Foundation::LPARAM(0),
                    );
                }
            } else {
                // SAFETY: Sends `WM_QUIT` directly to thread message queue when hidden window disabled.
                unsafe {
                    let _ = PostThreadMessageW(
                        thread_id,
                        WM_QUIT,
                        windows::Win32::Foundation::WPARAM(0),
                        windows::Win32::Foundation::LPARAM(0),
                    );
                }
            }
        });

        Ok(Win32HostHandle {
            controls,
            wake_fn,
            quit_fn,
            join_handle: Some(join_handle),
        })
    }

    struct PumpState {
        tray: Option<LumosTray>,
        osd_toast: Option<crate::osd::OsdToast>,
        hotkeys: Option<LumosHotkeys>,
        hotkeys_enabled: bool,
        hotkey_init_error: Option<String>,
        retry_handle: Option<TrayRetryHandle>,
        should_quit: bool,
    }

    /// Lazily creates the shared OSD host window on the pump thread
    /// (toast and slider overlay draw in the same HWND, #78).
    fn ensure_osd_toast(pump_state: &mut PumpState) {
        if pump_state.osd_toast.is_none() {
            match crate::osd::OsdToast::new() {
                Ok(toast) => pump_state.osd_toast = Some(toast),
                Err(err) => {
                    warn!(error = %err, "Failed to create OSD toast window");
                }
            }
        }
    }

    fn process_pending_controls(
        controls: &Arc<Mutex<Vec<Win32Control>>>,
        pump_state: &mut PumpState,
        event_tx: &UnboundedSender<Win32Event>,
    ) {
        let items: Vec<Win32Control> = {
            let mut guard = controls.lock().unwrap_or_else(|p| p.into_inner());
            std::mem::take(&mut *guard)
        };
        for ctrl in items {
            match ctrl {
                Win32Control::UpdateTray(update) => {
                    if let Some(tray) = &pump_state.tray {
                        tray.apply_state(&update);
                        if tray.needs_tooltip_retry()
                            && let Some(handle) = &pump_state.retry_handle
                        {
                            handle.schedule_tray_retry(TRAY_TOOLTIP_RETRY_DELAY_MS);
                        }
                    }
                }
                Win32Control::UpdateHotkeys(cfg) => {
                    if let Some(hotkeys) = &mut pump_state.hotkeys {
                        let errors = hotkeys.apply_config(&cfg);
                        let _ = event_tx.send(Win32Event::HotkeyErrors(errors));
                    } else if pump_state.hotkeys_enabled {
                        let reason = pump_state
                            .hotkey_init_error
                            .as_deref()
                            .unwrap_or("hotkey manager failed to initialize");
                        let errors = hotkey_manager_unavailable_errors(&cfg, reason);
                        let _ = event_tx.send(Win32Event::HotkeyErrors(errors));
                    }
                }
                Win32Control::ShowToast(text) => {
                    ensure_osd_toast(pump_state);
                    if let Some(toast) = &mut pump_state.osd_toast {
                        toast.show(&text);
                    }
                }
                Win32Control::ShowSlider { percent } => {
                    ensure_osd_toast(pump_state);
                    if let Some(toast) = &mut pump_state.osd_toast {
                        toast.show_slider(percent);
                    }
                }
                Win32Control::Shutdown => {
                    pump_state.should_quit = true;
                }
            }
        }
    }

    fn run_message_pump(
        options: Win32HostOptions,
        event_tx: UnboundedSender<Win32Event>,
        controls: Arc<Mutex<Vec<Win32Control>>>,
        ready_tx: mpsc::SyncSender<Result<(u32, isize), Win32Error>>,
    ) {
        // SAFETY: Safe query of current OS thread ID.
        let thread_id = unsafe { GetCurrentThreadId() };

        let pump_state = Rc::new(RefCell::new(PumpState {
            tray: None,
            osd_toast: None,
            hotkeys: None,
            hotkeys_enabled: options.enable_hotkeys,
            hotkey_init_error: None,
            retry_handle: None,
            should_quit: false,
        }));

        // Create the hidden event window BEFORE creating `LumosTray` so `TaskbarCreated`
        // notifications cannot race between `LumosTray::new`'s taskbar probe and listener setup.
        let hidden_window = if options.enable_power_window {
            let pw_tx = event_tx.clone();
            let controls_for_cb = Arc::clone(&controls);
            let pump_for_cb = Rc::clone(&pump_state);
            match HiddenEventWindow::create(Box::new(move |ev| match ev {
                PowerWindowEvent::DisplayChanged => {
                    let _ = pw_tx.send(Win32Event::DisplayChanged);
                }
                PowerWindowEvent::PowerSuspend => {
                    let _ = pw_tx.send(Win32Event::PowerSuspend);
                }
                PowerWindowEvent::PowerResume => {
                    let _ = pw_tx.send(Win32Event::PowerResume);
                }
                PowerWindowEvent::SessionLocked => {
                    let _ = pw_tx.send(Win32Event::SessionLocked);
                }
                PowerWindowEvent::SessionUnlocked => {
                    let _ = pw_tx.send(Win32Event::SessionUnlocked);
                }
                PowerWindowEvent::TaskbarCreated => {
                    let st = pump_for_cb.borrow();
                    if let Some(tray) = &st.tray
                        && tray.on_taskbar_created()
                        && let Some(handle) = &st.retry_handle
                    {
                        handle.schedule_tray_retry(TRAY_TOOLTIP_RETRY_DELAY_MS);
                    }
                }
                PowerWindowEvent::TaskbarThemeChanged => {
                    let st = pump_for_cb.borrow();
                    if let Some(tray) = &st.tray {
                        tray.refresh_taskbar_theme();
                    }
                }
                PowerWindowEvent::TrayRetryTimer => {
                    let st = pump_for_cb.borrow();
                    if let Some(tray) = &st.tray
                        && tray.flush_pending_tooltip()
                        && let Some(handle) = &st.retry_handle
                    {
                        handle.schedule_tray_retry(TRAY_TOOLTIP_RETRY_DELAY_MS);
                    }
                }
                PowerWindowEvent::CloseRequested => {
                    let _ = pw_tx.send(Win32Event::CloseRequested);
                }
                PowerWindowEvent::EndSessionRequested(ack) => {
                    let _ = pw_tx.send(Win32Event::EndSessionRequested(ack));
                }
                PowerWindowEvent::ControlWake => {
                    let mut st = pump_for_cb.borrow_mut();
                    process_pending_controls(&controls_for_cb, &mut st, &pw_tx);
                }
            })) {
                Ok(w) => Some(w),
                Err(err) => {
                    error!(error = %err, "Failed to create hidden Win32 event window");
                    let _ = ready_tx.send(Err(err));
                    return;
                }
            }
        } else {
            None
        };

        let tray_wake = pump_wake_fn(
            thread_id,
            hidden_window
                .as_ref()
                .map_or(0isize, |w| w.hwnd().0 as isize),
        );

        let tray = if options.enable_tray {
            match LumosTray::new_with_wake(&options.initial_tray_state, Some(tray_wake)) {
                Ok(t) => Some(t),
                Err(err) => {
                    warn!(error = %err, "Failed to initialize tray icon; continuing without tray");
                    None
                }
            }
        } else {
            None
        };

        let (hotkeys, hotkey_init_error) = if options.enable_hotkeys {
            match LumosHotkeys::new(&options.hotkeys) {
                Ok((h, errs)) => {
                    let _ = event_tx.send(Win32Event::HotkeyErrors(errs));
                    (Some(h), None)
                }
                Err(err) => {
                    warn!(error = %err, "Failed to initialize global hotkeys; continuing without hotkeys");
                    let reason = err.to_string();
                    let errs = hotkey_manager_unavailable_errors(&options.hotkeys, &reason);
                    let _ = event_tx.send(Win32Event::HotkeyErrors(errs));
                    (None, Some(reason))
                }
            }
        } else {
            (None, None)
        };

        {
            let mut st = pump_state.borrow_mut();
            st.tray = tray;
            st.hotkeys = hotkeys;
            st.hotkey_init_error = hotkey_init_error;
            st.retry_handle = hidden_window.as_ref().map(HiddenEventWindow::retry_handle);
        }

        let _window_watcher = if options.enable_window_watch {
            let fg_tx = event_tx.clone();
            match WindowWatcher::install(Box::new(move |ctx| {
                let _ = fg_tx.send(Win32Event::ForegroundChanged(ctx));
            })) {
                Ok(w) => Some(w),
                Err(err) => {
                    warn!(error = %err, "Failed to install SetWinEventHook foreground watcher");
                    None
                }
            }
        } else {
            None
        };

        let hwnd_raw = hidden_window
            .as_ref()
            .map_or(0isize, |w| w.hwnd().0 as isize);
        let _ = ready_tx.send(Ok((thread_id, hwnd_raw)));

        // Drain any controls queued right after ready
        let early_quit = {
            let mut st = pump_state.borrow_mut();
            process_pending_controls(&controls, &mut st, &event_tx);
            st.should_quit
        };

        if !early_quit {
            let mut msg = MSG::default();
            loop {
                // SAFETY: `GetMessageW` blocks until the next Win32 message arrives on this thread.
                let status = unsafe { GetMessageW(&mut msg, None, 0, 0) };
                if status.0 <= 0 {
                    if status.0 == -1 {
                        warn!("GetMessageW returned -1; exiting Win32 message pump");
                    }
                    break;
                }

                // SAFETY: Standard Win32 message translation and dispatch.
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }

                let mut st = pump_state.borrow_mut();
                process_pending_controls(&controls, &mut st, &event_tx);

                if let Some(tray) = &st.tray {
                    for action in tray.drain_events() {
                        let _ = event_tx.send(Win32Event::TrayAction(action));
                    }
                }
                if let Some(hotkeys) = &st.hotkeys {
                    for action in hotkeys.drain_events() {
                        let _ = event_tx.send(Win32Event::HotkeyAction(action));
                    }
                }

                if st.should_quit {
                    debug!("Win32 message-pump thread received shutdown control");
                    break;
                }
            }
        }

        // Explicitly drop window watcher, tray, hotkeys, and hidden window before thread exit
        drop(_window_watcher);
        drop(hidden_window);
        let mut st = pump_state.borrow_mut();
        st.hotkeys = None;
        st.tray = None;
        st.osd_toast = None;
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn win32_host_starts_hidden_window_and_watcher_and_shuts_down_cleanly() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let opts = Win32HostOptions {
            enable_power_window: true,
            enable_tray: true,
            enable_hotkeys: true,
            enable_window_watch: true,
            hotkeys: HotkeysConfig {
                toggle_pause: "Ctrl+Alt+Shift+F19".to_string(),
                temp_warmer: "Ctrl+Alt+Shift+F20".to_string(),
                temp_cooler: "Ctrl+Alt+Shift+F21".to_string(),
                brightness_up: "Ctrl+Alt+Shift+F22".to_string(),
                brightness_down: "Ctrl+Alt+Shift+F23".to_string(),
                ..HotkeysConfig::default()
            },
            ..Win32HostOptions::default()
        };
        let mut host = Win32HostHandle::spawn(opts, tx).expect("spawn Win32HostHandle");
        host.send_control(Win32Control::UpdateTray(TrayStateUpdate {
            tooltip: "Lumos — 4100K (reading)".to_string(),
            pause_mode: lumos_core::ipc::PauseMode::None,
            is_manual_override: true,
            ..TrayStateUpdate::default()
        }));
        host.send_control(Win32Control::UpdateHotkeys(HotkeysConfig {
            toggle_pause: "Ctrl+Alt+Shift+F18".to_string(),
            temp_warmer: "".to_string(),
            temp_cooler: "InvalidCombo".to_string(),
            brightness_up: "Ctrl+Alt+Shift+F22".to_string(),
            brightness_down: "Ctrl+Alt+Shift+F23".to_string(),
            ..HotkeysConfig::default()
        }));
        host.shutdown_and_join();
        // Should cleanly drain any initial foreground event without panicking
        let _ = rx.try_recv();
    }

    #[test]
    fn win32_host_shows_osd_toast_and_shuts_down_cleanly() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let opts = Win32HostOptions {
            enable_power_window: true,
            enable_tray: false,
            enable_hotkeys: false,
            enable_window_watch: false,
            ..Win32HostOptions::default()
        };
        let mut host = Win32HostHandle::spawn(opts, tx).expect("spawn Win32HostHandle");
        host.send_control(Win32Control::ShowToast("3200K".to_string()));
        std::thread::sleep(std::time::Duration::from_millis(150));
        host.send_control(Win32Control::ShowToast("Paused".to_string()));
        std::thread::sleep(std::time::Duration::from_millis(150));
        host.shutdown_and_join();
    }

    #[test]
    fn win32_host_retriggering_osd_toast_during_fade_in_and_hold_shuts_down_cleanly() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let opts = Win32HostOptions {
            enable_power_window: true,
            enable_tray: false,
            enable_hotkeys: false,
            enable_window_watch: false,
            ..Win32HostOptions::default()
        };
        let mut host = Win32HostHandle::spawn(opts, tx).expect("spawn Win32HostHandle");
        // Retrigger inside the ~120 ms fade-in window, then during the
        // restarted hold: each retrigger must reset cleanly (new text,
        // no stuck alpha, no orphaned timers) and shut down cleanly.
        host.send_control(Win32Control::ShowToast("3200K".to_string()));
        std::thread::sleep(std::time::Duration::from_millis(20));
        host.send_control(Win32Control::ShowToast("3400K".to_string()));
        std::thread::sleep(std::time::Duration::from_millis(150));
        host.send_control(Win32Control::ShowToast("Paused".to_string()));
        std::thread::sleep(std::time::Duration::from_millis(20));
        host.shutdown_and_join();
    }

    #[test]
    fn win32_host_shows_slider_overlay_and_shuts_down_cleanly() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let opts = Win32HostOptions {
            enable_power_window: true,
            enable_tray: false,
            enable_hotkeys: false,
            enable_window_watch: false,
            ..Win32HostOptions::default()
        };
        let mut host = Win32HostHandle::spawn(opts, tx).expect("spawn Win32HostHandle");
        host.send_control(Win32Control::ShowSlider { percent: 85 });
        std::thread::sleep(std::time::Duration::from_millis(150));
        host.send_control(Win32Control::ShowSlider { percent: 40 });
        std::thread::sleep(std::time::Duration::from_millis(150));
        host.send_control(Win32Control::ShowToast("Paused".to_string()));
        std::thread::sleep(std::time::Duration::from_millis(150));
        host.shutdown_and_join();
    }

    #[test]
    fn win32_host_retriggering_slider_overlay_shuts_down_cleanly() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let opts = Win32HostOptions {
            enable_power_window: true,
            enable_tray: false,
            enable_hotkeys: false,
            enable_window_watch: false,
            ..Win32HostOptions::default()
        };
        let mut host = Win32HostHandle::spawn(opts, tx).expect("spawn Win32HostHandle");
        // Retrigger inside fade-in, then fall back to a text toast during
        // the slider hold: each retrigger must reset cleanly.
        host.send_control(Win32Control::ShowSlider { percent: 85 });
        std::thread::sleep(std::time::Duration::from_millis(20));
        host.send_control(Win32Control::ShowSlider { percent: 90 });
        std::thread::sleep(std::time::Duration::from_millis(150));
        host.send_control(Win32Control::ShowToast("3200K".to_string()));
        std::thread::sleep(std::time::Duration::from_millis(20));
        host.shutdown_and_join();
    }

    #[test]
    fn win32_host_emits_hotkey_errors_at_startup_and_on_update_hotkeys() {
        use global_hotkey::GlobalHotKeyManager;
        use global_hotkey::hotkey::HotKey;
        use std::time::{Duration, Instant};

        let external_mgr = GlobalHotKeyManager::new().expect("external hotkey manager");
        let claimed: HotKey = "Ctrl+Alt+Shift+F17".parse().expect("parse claimed key");
        external_mgr.register(claimed).expect("claim F17");

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let opts = Win32HostOptions {
            enable_power_window: true,
            enable_tray: false,
            enable_hotkeys: true,
            enable_window_watch: false,
            hotkeys: HotkeysConfig {
                toggle_pause: "Ctrl+Alt+Shift+F17".to_string(),
                temp_warmer: "NotARealCombo".to_string(),
                temp_cooler: "Ctrl+Alt+Shift+F21".to_string(),
                brightness_up: "".to_string(),
                brightness_down: "".to_string(),
                ..HotkeysConfig::default()
            },
            ..Win32HostOptions::default()
        };
        let mut host = Win32HostHandle::spawn(opts, tx).expect("spawn Win32HostHandle");

        let recv_hotkey_errors = |rx: &mut tokio::sync::mpsc::UnboundedReceiver<Win32Event>| {
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                if let Ok(ev) = rx.try_recv() {
                    if let Win32Event::HotkeyErrors(errs) = ev {
                        return errs;
                    }
                } else {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            panic!("timed out waiting for Win32Event::HotkeyErrors");
        };

        let initial_errs = recv_hotkey_errors(&mut rx);
        assert!(initial_errs.contains_key("toggle_pause"));
        assert!(initial_errs.contains_key("temp_warmer"));
        assert!(!initial_errs.contains_key("temp_cooler"));
        assert!(!initial_errs.contains_key("brightness_up"));

        external_mgr.unregister(claimed).expect("release F17");
        host.send_control(Win32Control::UpdateHotkeys(HotkeysConfig {
            toggle_pause: "Ctrl+Alt+Shift+F17".to_string(),
            temp_warmer: "".to_string(),
            temp_cooler: "Ctrl+Alt+Shift+F21".to_string(),
            brightness_up: "".to_string(),
            brightness_down: "".to_string(),
            ..HotkeysConfig::default()
        }));

        let reloaded_errs = recv_hotkey_errors(&mut rx);
        assert!(
            reloaded_errs.is_empty(),
            "expected cleared hotkey errors after reload, got {reloaded_errs:?}"
        );

        host.shutdown_and_join();
    }
}
