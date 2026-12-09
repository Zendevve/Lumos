//! System tray icon (`tray-icon` + `muda`) with quick pause/auto menu and `--ui` launcher.

use std::cell::{Cell, RefCell};
use std::process::Stdio;
use std::time::{Duration, Instant};

use lumos_core::ipc::PauseMode;
use muda::{CheckMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::Win32Error;
use crate::ui_instance::UiWakeTarget;

const OPEN_UI_DEBOUNCE: Duration = Duration::from_millis(500);
const MAX_TRAY_TOOLTIP_CHARS: usize = 120;
const MAX_TRAY_TOOLTIP_UTF16_UNITS: usize = 120;
const MAX_TRAY_TOOLTIP_RETRY_ATTEMPTS: u32 = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
enum TooltipAction {
    Skip,
    Apply {
        tooltip: String,
        reregister_tray: bool,
    },
    DeferNoTaskbar(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FailureAction {
    DebugAndRetry,
    WarnOnceAndStop,
    DebugStop,
}

/// Tracks applied vs. deferred tooltip text so headless sessions, Explorer restarts,
/// and startup taskbar races do not emit spurious `Unspecified error` warnings.
#[derive(Debug, Default)]
struct TooltipSyncState {
    last_applied: Option<String>,
    pending: Option<String>,
    consecutive_failures: u32,
    retry_exhausted_warned: bool,
    reregister_attempted: bool,
}

impl TooltipSyncState {
    fn new(initial_tooltip: String, taskbar_present: bool) -> Self {
        if taskbar_present {
            Self {
                last_applied: Some(initial_tooltip),
                pending: None,
                consecutive_failures: 0,
                retry_exhausted_warned: false,
                reregister_attempted: false,
            }
        } else {
            Self {
                last_applied: None,
                pending: Some(initial_tooltip),
                consecutive_failures: 0,
                retry_exhausted_warned: false,
                reregister_attempted: false,
            }
        }
    }

    fn prepare_update(&mut self, next_tooltip: String, taskbar_present: bool) -> TooltipAction {
        if self.pending.is_none() && self.last_applied.as_deref() == Some(next_tooltip.as_str()) {
            return TooltipAction::Skip;
        }
        if !self.retry_exhausted_warned && self.pending.as_deref() != Some(next_tooltip.as_str()) {
            self.consecutive_failures = 0;
        }
        self.pending = Some(next_tooltip.clone());
        if !taskbar_present {
            self.consecutive_failures = 0;
            self.retry_exhausted_warned = false;
            self.reregister_attempted = false;
            return TooltipAction::DeferNoTaskbar(next_tooltip);
        }
        TooltipAction::Apply {
            tooltip: next_tooltip,
            reregister_tray: false,
        }
    }

    fn prepare_retry(&mut self, taskbar_present: bool) -> TooltipAction {
        let Some(tooltip) = self.pending.clone() else {
            return TooltipAction::Skip;
        };
        if !taskbar_present {
            self.consecutive_failures = 0;
            self.retry_exhausted_warned = false;
            self.reregister_attempted = false;
            return TooltipAction::DeferNoTaskbar(tooltip);
        }
        if self.retry_exhausted_warned
            || self.consecutive_failures >= MAX_TRAY_TOOLTIP_RETRY_ATTEMPTS
        {
            return TooltipAction::Skip;
        }
        let reregister_tray = !self.reregister_attempted && self.consecutive_failures > 0;
        if reregister_tray {
            self.reregister_attempted = true;
        }
        TooltipAction::Apply {
            tooltip,
            reregister_tray,
        }
    }

    fn on_taskbar_created(&mut self, taskbar_present: bool) -> TooltipAction {
        self.consecutive_failures = 0;
        self.retry_exhausted_warned = false;
        self.reregister_attempted = false;
        self.prepare_retry(taskbar_present)
    }

    fn on_success(&mut self, applied: String) {
        self.last_applied = Some(applied);
        self.pending = None;
        self.consecutive_failures = 0;
        self.retry_exhausted_warned = false;
        self.reregister_attempted = false;
    }

    fn on_failure(&mut self) -> FailureAction {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        if self.retry_exhausted_warned {
            return FailureAction::DebugStop;
        }
        if self.consecutive_failures < MAX_TRAY_TOOLTIP_RETRY_ATTEMPTS {
            FailureAction::DebugAndRetry
        } else {
            self.retry_exhausted_warned = true;
            FailureAction::WarnOnceAndStop
        }
    }

    fn needs_retry_timer(&self) -> bool {
        self.pending.is_some()
            && !self.retry_exhausted_warned
            && self.consecutive_failures > 0
            && self.consecutive_failures < MAX_TRAY_TOOLTIP_RETRY_ATTEMPTS
    }

    fn has_pending(&self) -> bool {
        self.pending.is_some()
    }
}

fn is_taskbar_present() -> bool {
    #[cfg(windows)]
    {
        use windows::Win32::UI::WindowsAndMessaging::FindWindowW;
        use windows::core::w;

        // SAFETY: Read-only lookup checking whether Explorer's primary taskbar exists.
        match unsafe { FindWindowW(w!("Shell_TrayWnd"), None) } {
            Ok(hwnd) => !hwnd.is_invalid() && !hwnd.0.is_null(),
            Err(_) => false,
        }
    }
    #[cfg(not(windows))]
    {
        true
    }
}

/// User action triggered from the system tray icon or context menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    OpenUi,
    OpenDashboard,
    Pause15m,
    Pause1h,
    PauseUntilSunrise,
    TogglePause,
    ReturnToAuto,
    Exit,
}

/// Visual state synced from the daemon coordinator to the tray icon and menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayStateUpdate {
    pub tooltip: String,
    pub pause_mode: PauseMode,
    pub is_manual_override: bool,
}

impl Default for TrayStateUpdate {
    fn default() -> Self {
        Self {
            tooltip: "Lumos — Starting...".to_string(),
            pause_mode: PauseMode::None,
            is_manual_override: false,
        }
    }
}

/// Clamps tooltip text to fit safely within Windows `NOTIFYICONDATAW.szTip` (128 UTF-16 units).
pub fn format_tray_tooltip(text: &str) -> String {
    let mut out = String::new();
    let mut utf16_units = 0usize;
    for ch in text.chars().take(MAX_TRAY_TOOLTIP_CHARS) {
        let len16 = ch.len_utf16();
        if utf16_units + len16 > MAX_TRAY_TOOLTIP_UTF16_UNITS {
            break;
        }
        out.push(ch);
        utf16_units += len16;
    }
    out
}

/// Generates a crisp 32x32 RGBA warm-amber sun glyph for the system tray icon.
pub fn create_default_tray_icon() -> Result<Icon, Win32Error> {
    const SIZE: u32 = 32;
    let mut rgba = Vec::with_capacity((SIZE * SIZE * 4) as usize);
    let center = (SIZE as f32 - 1.0) / 2.0;

    for y in 0..SIZE {
        for x in 0..SIZE {
            let dx = x as f32 - center;
            let dy = y as f32 - center;
            let dist = (dx * dx + dy * dy).sqrt();

            // Outer warm glow ring + crisp amber sun core
            if dist <= 10.2 {
                let edge_alpha = ((10.2 - dist).clamp(0.0, 1.2) / 1.2 * 255.0).round() as u8;
                // Radial gradient from bright warm gold (#FFD166) to rich amber (#F5A623)
                let t = (dist / 10.2).clamp(0.0, 1.0);
                let r = (255.0 - 10.0 * t).round() as u8;
                let g = (212.0 - 46.0 * t).round() as u8;
                let b = (102.0 - 67.0 * t).round() as u8;
                rgba.extend_from_slice(&[r, g, b, edge_alpha]);
            } else if (11.5..=14.5).contains(&dist) {
                // 8 subtle sun rays around perimeter
                let angle = dy.atan2(dx);
                let ray_wave = (angle * 8.0).cos();
                let alpha = if ray_wave > 0.55 {
                    (((ray_wave - 0.55) / 0.45) * 210.0).round() as u8
                } else {
                    0
                };
                rgba.extend_from_slice(&[245, 166, 35, alpha]);
            } else {
                rgba.extend_from_slice(&[0, 0, 0, 0]);
            }
        }
    }

    Icon::from_rgba(rgba, SIZE, SIZE)
        .map_err(|e| Win32Error::Platform(format!("failed to create tray icon: {e}")))
}

/// Returns the CLI flags passed when launching the `--ui` process for `target`.
#[must_use]
pub fn ui_launch_args(target: UiWakeTarget) -> &'static [&'static str] {
    match target {
        UiWakeTarget::Flyout | UiWakeTarget::ToggleFlyout => &["--ui"],
        UiWakeTarget::Dashboard => &["--ui", "--dashboard"],
    }
}

/// Spawns `lumos.exe --ui` as a detached child process when left-clicking the tray or choosing Open Lumos,
/// or wakes an already-running hidden `--ui` process inside its 15 s idle grace window.
pub fn launch_ui_process() -> Result<(), Win32Error> {
    launch_ui_surface(UiWakeTarget::Flyout)
}

/// Spawns `lumos.exe --ui --dashboard` as a detached child process when choosing Open Dashboard,
/// or signals an already-running `--ui` process to open and focus its Dashboard window.
pub fn launch_dashboard_process() -> Result<(), Win32Error> {
    launch_ui_surface(UiWakeTarget::Dashboard)
}

/// Toggles the Flyout via the toggle-window hotkey: signals an existing
/// `--ui` process to hide/show itself, or launches a fresh Flyout when no
/// UI process is running.
pub fn toggle_ui_process() -> Result<(), Win32Error> {
    crate::flyout::allow_ui_foreground_activation(None);
    if crate::ui_instance::try_signal_existing_ui_for(UiWakeTarget::ToggleFlyout) {
        return Ok(());
    }
    launch_ui_surface(UiWakeTarget::Flyout)
}

fn launch_ui_surface(target: UiWakeTarget) -> Result<(), Win32Error> {
    crate::flyout::allow_ui_foreground_activation(None);
    if crate::ui_instance::try_signal_existing_ui_for(target) {
        return Ok(());
    }
    let exe = std::env::current_exe().map_err(|e| {
        Win32Error::Platform(format!(
            "failed to resolve current executable for --ui: {e}"
        ))
    })?;
    let mut cmd = std::process::Command::new(exe);
    cmd.args(ui_launch_args(target))
        .env("LUMOS_NO_ATTACH_CONSOLE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows::Win32::System::Threading::CREATE_NO_WINDOW;
        cmd.creation_flags(CREATE_NO_WINDOW.0);
    }
    let child = cmd
        .spawn()
        .map_err(|e| Win32Error::Platform(format!("failed to spawn lumos --ui: {e}")))?;
    crate::flyout::allow_ui_foreground_activation(Some(child.id()));
    Ok(())
}

/// Thread-bound Win32 system tray icon and native `muda` context menu.
pub struct LumosTray {
    tray: TrayIcon,
    open_id: MenuId,
    dashboard_id: MenuId,
    pause_15m: CheckMenuItem,
    pause_1h: CheckMenuItem,
    pause_sunrise: CheckMenuItem,
    toggle_pause: CheckMenuItem,
    return_to_auto: MenuItem,
    exit_id: MenuId,
    last_open_ui: Cell<Option<Instant>>,
    last_open_dashboard: Cell<Option<Instant>>,
    tooltip_sync: RefCell<TooltipSyncState>,
}

impl LumosTray {
    /// Creates the tray icon and right-click context menu on the current Win32 message-pump thread.
    pub fn new(initial: &TrayStateUpdate) -> Result<Self, Win32Error> {
        let menu = Menu::new();
        let open_item = MenuItem::with_id("lumos_open_ui", "Open Lumos", true, None);
        let dashboard_item =
            MenuItem::with_id("lumos_open_dashboard", "Open Dashboard", true, None);
        let pause_15m = CheckMenuItem::with_id("lumos_pause_15m", "Pause 15m", true, false, None);
        let pause_1h = CheckMenuItem::with_id("lumos_pause_1h", "Pause 1h", true, false, None);
        let pause_sunrise = CheckMenuItem::with_id(
            "lumos_pause_sunrise",
            "Pause until Sunrise",
            true,
            false,
            None,
        );
        let toggle_pause =
            CheckMenuItem::with_id("lumos_toggle_pause", "Pause Lumos", true, false, None);
        let return_to_auto =
            MenuItem::with_id("lumos_return_to_auto", "Return to Auto", false, None);
        let exit_item = MenuItem::with_id("lumos_exit", "Exit", true, None);

        let sep1 = PredefinedMenuItem::separator();
        let sep2 = PredefinedMenuItem::separator();

        menu.append_items(&[
            &open_item,
            &dashboard_item,
            &sep1,
            &pause_15m,
            &pause_1h,
            &pause_sunrise,
            &toggle_pause,
            &return_to_auto,
            &sep2,
            &exit_item,
        ])
        .map_err(|e| Win32Error::Platform(format!("failed to construct tray menu: {e}")))?;

        let open_id = open_item.id().clone();
        let dashboard_id = dashboard_item.id().clone();
        let exit_id = exit_item.id().clone();
        let icon = create_default_tray_icon()?;
        let initial_tooltip = format_tray_tooltip(&initial.tooltip);
        let taskbar_present = is_taskbar_present();

        // Do not attach `.with_guid(...)` with `tray-icon 0.27.0`: its Windows `set_tooltip`
        // implementation omits `NIF_GUID` on `NIM_MODIFY`, causing `Shell_NotifyIconW` to fail
        // with E_FAIL (0x80004005), and static GUIDs collide across debug/release/installed paths.
        let tray = TrayIconBuilder::new()
            .with_id("lumos-tray")
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_menu_on_right_click(true)
            .with_tooltip(&initial_tooltip)
            .with_icon(icon)
            .build()
            .map_err(|e| Win32Error::Platform(format!("failed to create tray icon: {e}")))?;

        let this = Self {
            tray,
            open_id,
            dashboard_id,
            pause_15m,
            pause_1h,
            pause_sunrise,
            toggle_pause,
            return_to_auto,
            exit_id,
            last_open_ui: Cell::new(None),
            last_open_dashboard: Cell::new(None),
            tooltip_sync: RefCell::new(TooltipSyncState::new(initial_tooltip, taskbar_present)),
        };
        this.apply_menu_state(initial);
        Ok(this)
    }

    fn record_debounced(
        slot: &Cell<Option<Instant>>,
        action: TrayAction,
        actions: &mut Vec<TrayAction>,
    ) {
        let now = Instant::now();
        if let Some(prev) = slot.get()
            && now.duration_since(prev) < OPEN_UI_DEBOUNCE
        {
            return;
        }
        slot.set(Some(now));
        actions.push(action);
    }

    fn record_open_ui(&self, actions: &mut Vec<TrayAction>) {
        Self::record_debounced(&self.last_open_ui, TrayAction::OpenUi, actions);
    }

    fn record_open_dashboard(&self, actions: &mut Vec<TrayAction>) {
        Self::record_debounced(
            &self.last_open_dashboard,
            TrayAction::OpenDashboard,
            actions,
        );
    }

    fn apply_menu_state(&self, update: &TrayStateUpdate) {
        let is_paused = update.pause_mode != PauseMode::None;
        self.pause_15m
            .set_checked(update.pause_mode == PauseMode::Minutes(15));
        self.pause_1h
            .set_checked(update.pause_mode == PauseMode::Minutes(60));
        self.pause_sunrise
            .set_checked(update.pause_mode == PauseMode::UntilSunrise);
        self.toggle_pause.set_checked(is_paused);
        self.toggle_pause.set_text(if is_paused {
            "Resume Lumos"
        } else {
            "Pause Lumos"
        });
        self.return_to_auto
            .set_enabled(is_paused || update.is_manual_override);
    }

    fn request_tray_reregister(&self) {
        #[cfg(windows)]
        {
            use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
            use windows::Win32::UI::WindowsAndMessaging::SendMessageW;

            let taskbar_msg = crate::power_events::taskbar_created_message_id();
            if taskbar_msg != 0 {
                let raw_hwnd = self.tray.window_handle();
                if !raw_hwnd.is_null() {
                    // SAFETY: `raw_hwnd` is the tray icon's live Win32 window owned on this thread;
                    // sending `TaskbarCreated` asks `tray-icon` to re-run `register_tray_icon`
                    // (`NIM_ADD`) if initial registration failed silently while `Shell_TrayWnd` existed.
                    unsafe {
                        let _ = SendMessageW(
                            HWND(raw_hwnd.cast()),
                            taskbar_msg,
                            Some(WPARAM(0)),
                            Some(LPARAM(0)),
                        );
                    }
                }
            }
        }
    }

    fn execute_tooltip_action(&self, action: TooltipAction) -> bool {
        match action {
            TooltipAction::Skip => false,
            TooltipAction::DeferNoTaskbar(tooltip) => {
                tracing::debug!(
                    tooltip = %tooltip,
                    "Deferring tray tooltip update until Windows taskbar is available"
                );
                false
            }
            TooltipAction::Apply {
                tooltip,
                reregister_tray,
            } => {
                if reregister_tray {
                    self.request_tray_reregister();
                }
                match self.tray.set_tooltip(Some(&tooltip)) {
                    Ok(()) => {
                        self.tooltip_sync.borrow_mut().on_success(tooltip);
                        false
                    }
                    Err(err) => {
                        let failure = self.tooltip_sync.borrow_mut().on_failure();
                        match failure {
                            FailureAction::DebugAndRetry => {
                                tracing::debug!(
                                    error = %err,
                                    "Tray tooltip update failed transiently; scheduling retry"
                                );
                                true
                            }
                            FailureAction::WarnOnceAndStop => {
                                tracing::warn!(error = %err, "Failed to update tray tooltip");
                                false
                            }
                            FailureAction::DebugStop => {
                                tracing::debug!(error = %err, "Tray tooltip update still failing");
                                false
                            }
                        }
                    }
                }
            }
        }
    }

    /// Synchronizes tooltip, checkmarks, and enabled states with the daemon state machine.
    pub fn apply_state(&self, update: &TrayStateUpdate) {
        self.apply_menu_state(update);
        let tooltip = format_tray_tooltip(&update.tooltip);
        let taskbar_present = is_taskbar_present();
        let action = self
            .tooltip_sync
            .borrow_mut()
            .prepare_update(tooltip, taskbar_present);
        let _ = self.execute_tooltip_action(action);
    }

    /// Returns `true` when a deferred tooltip update should be retried via a pump timer.
    pub fn needs_tooltip_retry(&self) -> bool {
        self.tooltip_sync.borrow().needs_retry_timer()
    }

    /// Returns `true` when a tooltip update is waiting on taskbar readiness or retry.
    pub fn has_pending_tooltip(&self) -> bool {
        self.tooltip_sync.borrow().has_pending()
    }

    /// Flushes any pending tooltip update after Windows broadcasts `TaskbarCreated`.
    /// Returns `true` if a short retry timer should be scheduled.
    pub fn on_taskbar_created(&self) -> bool {
        let taskbar_present = is_taskbar_present();
        let action = self
            .tooltip_sync
            .borrow_mut()
            .on_taskbar_created(taskbar_present);
        self.execute_tooltip_action(action)
    }

    /// Retries any pending tooltip update when the pump retry timer fires.
    /// Returns `true` if another retry timer should be scheduled.
    pub fn flush_pending_tooltip(&self) -> bool {
        let taskbar_present = is_taskbar_present();
        let action = self
            .tooltip_sync
            .borrow_mut()
            .prepare_retry(taskbar_present);
        self.execute_tooltip_action(action)
    }

    /// Drains pending `TrayIconEvent` and `MenuEvent` channels into [`TrayAction`] items.
    pub fn drain_events(&self) -> Vec<TrayAction> {
        let mut actions = Vec::new();

        while let Ok(evt) = TrayIconEvent::receiver().try_recv() {
            if evt.id() == self.tray.id() {
                match evt {
                    TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    }
                    | TrayIconEvent::DoubleClick {
                        button: MouseButton::Left,
                        ..
                    } => {
                        self.record_open_ui(&mut actions);
                    }
                    _ => {}
                }
            }
        }

        while let Ok(evt) = MenuEvent::receiver().try_recv() {
            let id = evt.id();
            if id == &self.open_id {
                self.record_open_ui(&mut actions);
            } else if id == &self.dashboard_id {
                self.record_open_dashboard(&mut actions);
            } else if id == self.pause_15m.id() {
                actions.push(TrayAction::Pause15m);
            } else if id == self.pause_1h.id() {
                actions.push(TrayAction::Pause1h);
            } else if id == self.pause_sunrise.id() {
                actions.push(TrayAction::PauseUntilSunrise);
            } else if id == self.toggle_pause.id() {
                actions.push(TrayAction::TogglePause);
            } else if id == self.return_to_auto.id() {
                actions.push(TrayAction::ReturnToAuto);
            } else if id == &self.exit_id {
                actions.push(TrayAction::Exit);
            }
        }

        actions
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_tray_icon_generates_valid_32x32_rgba_asset() {
        let icon = create_default_tray_icon().expect("create_default_tray_icon");
        let _ = icon;
    }

    #[test]
    fn tooltip_formatter_caps_length_safely() {
        let long = "Lumos ".repeat(40);
        let clipped = format_tray_tooltip(&long);
        assert_eq!(clipped.chars().count(), 120);
        assert!(clipped.encode_utf16().count() <= MAX_TRAY_TOOLTIP_UTF16_UNITS);

        let astral = "🌞".repeat(80);
        let clipped_astral = format_tray_tooltip(&astral);
        assert_eq!(clipped_astral.chars().count(), 60);
        assert_eq!(
            clipped_astral.encode_utf16().count(),
            MAX_TRAY_TOOLTIP_UTF16_UNITS
        );
    }

    #[test]
    fn tooltip_sync_state_defers_without_taskbar_and_retries_transient_failures() {
        // 1. Initial tooltip when taskbar is already present skips redundant NIM_MODIFY.
        let mut present = TooltipSyncState::new("Lumos — Starting...".to_string(), true);
        assert!(!present.has_pending());
        assert_eq!(
            present.prepare_update("Lumos — Starting...".to_string(), true),
            TooltipAction::Skip
        );

        // 2. Real change applies immediately; duplicate follow-up skips.
        assert_eq!(
            present.prepare_update("Lumos — 3400K (scheduled)".to_string(), true),
            TooltipAction::Apply {
                tooltip: "Lumos — 3400K (scheduled)".to_string(),
                reregister_tray: false,
            }
        );
        present.on_success("Lumos — 3400K (scheduled)".to_string());
        assert!(!present.has_pending());
        assert_eq!(
            present.prepare_update("Lumos — 3400K (scheduled)".to_string(), true),
            TooltipAction::Skip
        );

        // 3. Headless / pre-Explorer startup defers without calling set_tooltip, then flushes on TaskbarCreated.
        let mut deferred = TooltipSyncState::new("Lumos — Starting...".to_string(), false);
        assert!(deferred.has_pending());
        assert_eq!(
            deferred.prepare_update("Lumos — 6500K (scheduled)".to_string(), false),
            TooltipAction::DeferNoTaskbar("Lumos — 6500K (scheduled)".to_string())
        );
        assert_eq!(
            deferred.on_taskbar_created(true),
            TooltipAction::Apply {
                tooltip: "Lumos — 6500K (scheduled)".to_string(),
                reregister_tray: false,
            }
        );
        deferred.on_success("Lumos — 6500K (scheduled)".to_string());
        assert!(!deferred.has_pending());

        // 4. Transient failure retries up to threshold (requesting tray re-registration once on retry #1)
        //    and warns only once even if subsequent dynamic Kelvin updates arrive while still failing.
        let mut transient = TooltipSyncState::new("Lumos — Starting...".to_string(), true);
        assert_eq!(
            transient.prepare_update("Lumos — 4100K (reading)".to_string(), true),
            TooltipAction::Apply {
                tooltip: "Lumos — 4100K (reading)".to_string(),
                reregister_tray: false,
            }
        );
        assert_eq!(transient.on_failure(), FailureAction::DebugAndRetry);
        assert!(transient.needs_retry_timer());
        assert_eq!(
            transient.prepare_retry(true),
            TooltipAction::Apply {
                tooltip: "Lumos — 4100K (reading)".to_string(),
                reregister_tray: true,
            }
        );
        assert_eq!(transient.on_failure(), FailureAction::DebugAndRetry);
        assert!(transient.needs_retry_timer());
        assert_eq!(
            transient.prepare_retry(true),
            TooltipAction::Apply {
                tooltip: "Lumos — 4100K (reading)".to_string(),
                reregister_tray: false,
            }
        );
        assert_eq!(transient.on_failure(), FailureAction::WarnOnceAndStop);
        assert!(!transient.needs_retry_timer());
        assert_eq!(transient.prepare_retry(true), TooltipAction::Skip);

        // Subsequent changing tooltip after exhaustion tries once without starting a retry loop or re-warning.
        assert_eq!(
            transient.prepare_update("Lumos — 4050K (scheduled)".to_string(), true),
            TooltipAction::Apply {
                tooltip: "Lumos — 4050K (scheduled)".to_string(),
                reregister_tray: false,
            }
        );
        assert_eq!(transient.on_failure(), FailureAction::DebugStop);
        assert!(!transient.needs_retry_timer());

        // TaskbarCreated resets failure budget and flushes pending tooltip cleanly.
        assert_eq!(
            transient.on_taskbar_created(true),
            TooltipAction::Apply {
                tooltip: "Lumos — 4050K (scheduled)".to_string(),
                reregister_tray: false,
            }
        );
        transient.on_success("Lumos — 4050K (scheduled)".to_string());
        assert!(!transient.has_pending());
        assert_eq!(
            transient.prepare_update("Lumos — 4000K (scheduled)".to_string(), true),
            TooltipAction::Apply {
                tooltip: "Lumos — 4000K (scheduled)".to_string(),
                reregister_tray: false,
            }
        );
        transient.on_success("Lumos — 4000K (scheduled)".to_string());
        assert!(!transient.has_pending());
    }

    #[cfg(windows)]
    #[test]
    fn tray_lifecycle_and_open_ui_debounce_work_safely() {
        use std::sync::{Arc, Mutex};
        use tracing::span::{Attributes, Id, Record};
        use tracing::{Event, Level, Metadata, Subscriber};

        struct WarnCollector(Arc<Mutex<Vec<String>>>);

        impl Subscriber for WarnCollector {
            fn enabled(&self, metadata: &Metadata<'_>) -> bool {
                *metadata.level() <= Level::WARN
            }
            fn new_span(&self, _span: &Attributes<'_>) -> Id {
                Id::from_u64(1)
            }
            fn record(&self, _span: &Id, _values: &Record<'_>) {}
            fn record_follows_from(&self, _span: &Id, _follows: &Id) {}
            fn event(&self, event: &Event<'_>) {
                if *event.metadata().level() <= Level::WARN {
                    self.0
                        .lock()
                        .unwrap()
                        .push(event.metadata().name().to_string());
                }
            }
            fn enter(&self, _span: &Id) {}
            fn exit(&self, _span: &Id) {}
        }

        let warnings = Arc::new(Mutex::new(Vec::new()));
        let subscriber = WarnCollector(Arc::clone(&warnings));

        tracing::subscriber::with_default(subscriber, || {
            let tray = LumosTray::new(&TrayStateUpdate::default()).expect("create tray");
            tray.apply_state(&TrayStateUpdate {
                tooltip: "Lumos — 3400K (scheduled)".to_string(),
                pause_mode: PauseMode::Minutes(15),
                is_manual_override: false,
            });

            assert_eq!(tray.has_pending_tooltip(), !is_taskbar_present());
            tray.request_tray_reregister();

            let mut actions = Vec::new();
            tray.record_open_ui(&mut actions);
            tray.record_open_ui(&mut actions);
            assert_eq!(
                actions,
                vec![TrayAction::OpenUi],
                "rapid double-click must debounce OpenUi to a single launch"
            );
        });

        assert!(
            warnings.lock().unwrap().is_empty(),
            "startup tray creation and state sync must not emit warning logs: {:?}",
            *warnings.lock().unwrap()
        );
    }

    #[test]
    fn ui_launch_args_route_flyout_and_dashboard() {
        assert_eq!(ui_launch_args(UiWakeTarget::Flyout), &["--ui"]);
        assert_eq!(
            ui_launch_args(UiWakeTarget::Dashboard),
            &["--ui", "--dashboard"]
        );
    }

    #[cfg(windows)]
    #[test]
    fn open_dashboard_tray_debounce_is_independent_from_open_ui() {
        let tray = LumosTray::new(&TrayStateUpdate::default()).expect("create tray");
        let mut actions = Vec::new();
        tray.record_open_ui(&mut actions);
        tray.record_open_dashboard(&mut actions);
        tray.record_open_dashboard(&mut actions);
        assert_eq!(actions, vec![TrayAction::OpenUi, TrayAction::OpenDashboard]);
    }
}
