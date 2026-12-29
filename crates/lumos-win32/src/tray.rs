//! System tray icon (`tray-icon` + `muda`) with quick pause/auto menu and `--ui` launcher.

use std::cell::{Cell, RefCell};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use lumos_core::config::canonical_builtin_profile_name;
use lumos_core::ipc::PauseMode;
use muda::{
    CheckMenuItem, IsMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem, Submenu,
};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::Win32Error;
use crate::tray_wheel::{TrayWheelHook, TrayWheelRect, WheelWakeFn};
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayAction {
    OpenUi,
    OpenDashboard,
    PauseForMinutes(u32),
    PauseUntilSunrise,
    TogglePause,
    ReturnToAuto,
    ActivateProfile(String),
    TurnOffDisplays,
    /// Mouse-wheel step over the tray icon (#79): signed wheel notches
    /// (`+1` = one notch forward/away). The daemon steps Master hardware
    /// brightness by 1% per notch through the guarded hotkey-step path,
    /// honouring `general.tray_wheel_invert`.
    ///
    /// Capture (#83): Explorer never forwards `WM_MOUSEWHEEL` to a
    /// notification icon's callback window under any
    /// `NOTIFYICON_VERSION`, so [`LumosTray`] arms a transient
    /// `WH_MOUSE_LL` hook ([`crate::tray_wheel`]) while the pointer
    /// hovers the icon and feeds this seam; the hook is observe-only
    /// and uninstalled as soon as the pointer leaves the icon rect.
    Wheel(i32),
    Exit,
}

/// Converts a raw Win32 wheel delta (multiples of `WHEEL_DELTA = 120`) to
/// whole tray-wheel notches, truncating partial notches toward zero (#79).
#[must_use]
pub fn tray_wheel_notches(wheel_delta: i16) -> i32 {
    i32::from(wheel_delta) / 120
}

/// Visual state synced from the daemon coordinator to the tray icon and menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayStateUpdate {
    pub tooltip: String,
    pub pause_mode: PauseMode,
    pub is_manual_override: bool,
    /// Profile names flagged `pinned_to_tray`, in config order.
    pub pinned_profiles: Vec<String>,
    /// Active manual-tier Preset Profile name, when one is active.
    pub active_profile: Option<String>,
}

impl Default for TrayStateUpdate {
    fn default() -> Self {
        Self {
            tooltip: "Lumos — Starting...".to_string(),
            pause_mode: PauseMode::None,
            is_manual_override: false,
            pinned_profiles: Vec::new(),
            active_profile: None,
        }
    }
}

/// Minutes values offered by the tray pause-preset ladder.
pub const PAUSE_LADDER_MINUTES: [u32; 9] = [1, 5, 15, 30, 60, 180, 360, 720, 1440];

/// Which pause preset a tray ladder entry applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayPauseEntryKind {
    Minutes(u32),
    UntilSunrise,
}

/// One entry of the pure tray pause ladder (minutes presets plus until-sunrise).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayPauseMenuEntry {
    pub kind: TrayPauseEntryKind,
    pub label: String,
    pub menu_id: String,
    pub checked: bool,
}

impl TrayPauseMenuEntry {
    #[must_use]
    pub fn action(&self) -> TrayAction {
        match self.kind {
            TrayPauseEntryKind::Minutes(minutes) => TrayAction::PauseForMinutes(minutes),
            TrayPauseEntryKind::UntilSunrise => TrayAction::PauseUntilSunrise,
        }
    }
}

/// One entry of the pure tray Profiles submenu (a pinned profile).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayProfileMenuEntry {
    pub name: String,
    pub menu_id: String,
    pub checked: bool,
}

/// Pure tray menu model: pause ladder plus pinned-profile submenu state,
/// derived from the coordinator's pause mode, pinned profiles, and active
/// manual profile. No Win32/muda types, so it is unit-testable headlessly.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TrayMenuModel {
    pub pause_entries: Vec<TrayPauseMenuEntry>,
    pub profile_entries: Vec<TrayProfileMenuEntry>,
}

fn pause_preset_label(minutes: u32) -> String {
    if minutes == 1440 {
        "Pause 1d".to_string()
    } else if minutes >= 60 && minutes.is_multiple_of(60) {
        format!("Pause {}h", minutes / 60)
    } else {
        format!("Pause {minutes}m")
    }
}

/// Escapes a profile name for muda display text (`&` starts a mnemonic).
fn tray_profile_label(name: &str) -> String {
    name.replace('&', "&&")
}

fn profile_names_match(a: &str, b: &str) -> bool {
    let (a, b) = (a.trim(), b.trim());
    a.eq_ignore_ascii_case(b)
        || match (
            canonical_builtin_profile_name(a),
            canonical_builtin_profile_name(b),
        ) {
            (Some(x), Some(y)) => x == y,
            _ => false,
        }
}

/// Builds the tray menu model from coordinator state.
///
/// A ladder entry is checked only when `pause_mode` equals that preset
/// exactly (`Indefinite`, `None`, and off-ladder minutes check no entry);
/// a profile entry is checked only when it names the active manual profile.
#[must_use]
pub fn build_tray_menu_model(
    pause_mode: PauseMode,
    pinned_profiles: &[String],
    active_profile: Option<&str>,
) -> TrayMenuModel {
    let mut pause_entries: Vec<TrayPauseMenuEntry> = PAUSE_LADDER_MINUTES
        .iter()
        .map(|&minutes| TrayPauseMenuEntry {
            kind: TrayPauseEntryKind::Minutes(minutes),
            label: pause_preset_label(minutes),
            menu_id: format!("lumos_pause_{minutes}m"),
            checked: pause_mode == PauseMode::Minutes(minutes),
        })
        .collect();
    pause_entries.push(TrayPauseMenuEntry {
        kind: TrayPauseEntryKind::UntilSunrise,
        label: "Pause until Sunrise".to_string(),
        menu_id: "lumos_pause_sunrise".to_string(),
        checked: pause_mode == PauseMode::UntilSunrise,
    });
    let profile_entries = pinned_profiles
        .iter()
        .enumerate()
        .map(|(index, name)| TrayProfileMenuEntry {
            name: name.clone(),
            menu_id: format!("lumos_profile_{index}"),
            checked: active_profile.is_some_and(|active| profile_names_match(active, name)),
        })
        .collect();
    TrayMenuModel {
        pause_entries,
        profile_entries,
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

/// Taskbar theme variant of the brand mark: dark mark for a light taskbar,
/// light mark for a dark taskbar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskbarTheme {
    Light,
    Dark,
}

/// Resolves the tray icon variant from the Windows `SystemUsesLightTheme`
/// value. `Some(1)` selects the light-taskbar variant, anything else
/// (including an unreadable registry value) falls back to the
/// dark-taskbar variant, which reads best on the default dark taskbar.
pub fn resolve_taskbar_theme(system_uses_light_theme: Option<u32>) -> TaskbarTheme {
    if system_uses_light_theme == Some(1) {
        TaskbarTheme::Light
    } else {
        TaskbarTheme::Dark
    }
}

/// Reads `HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize\`
/// `SystemUsesLightTheme` (1 = light taskbar, 0 = dark). Returns `None`
/// when the key or value is missing or unreadable; callers fall back via
/// [`resolve_taskbar_theme`].
#[cfg(windows)]
fn read_system_uses_light_theme() -> Option<u32> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{
        HKEY_CURRENT_USER, KEY_READ, REG_DWORD, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
    };
    use windows::core::PCWSTR;

    fn to_wide_null(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    let subkey = to_wide_null(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    let name = to_wide_null("SystemUsesLightTheme");

    let mut hkey = windows::Win32::System::Registry::HKEY::default();
    // SAFETY: valid null-terminated wide strings; `hkey` is valid out storage.
    let open_err = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            None,
            KEY_READ,
            &mut hkey,
        )
    };
    if open_err != ERROR_SUCCESS {
        return None;
    }

    let mut value = 0u32;
    let mut cb_data = std::mem::size_of::<u32>() as u32;
    let mut val_type = windows::Win32::System::Registry::REG_VALUE_TYPE::default();
    // SAFETY: `hkey` is open; buffer is exactly 4 bytes.
    let query_err = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(name.as_ptr()),
            None,
            Some(&mut val_type),
            Some(&mut value as *mut u32 as *mut u8),
            Some(&mut cb_data),
        )
    };
    // SAFETY: `hkey` was opened above.
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    if query_err == ERROR_SUCCESS && val_type == REG_DWORD && cb_data == 4 {
        Some(value)
    } else {
        None
    }
}

#[cfg(not(windows))]
fn read_system_uses_light_theme() -> Option<u32> {
    None
}

/// Resolves the current taskbar theme from the registry.
pub fn current_taskbar_theme() -> TaskbarTheme {
    resolve_taskbar_theme(read_system_uses_light_theme())
}

/// Builds the 32x32 brand-mark tray icon for the given taskbar theme
/// from the generated RGBA sources in `assets/branding`.
pub fn create_brand_tray_icon(theme: TaskbarTheme) -> Result<Icon, Win32Error> {
    const SIZE: u32 = 32;
    let rgba: &[u8] = match theme {
        TaskbarTheme::Light => {
            include_bytes!("../../../assets/branding/tray-mark-light-taskbar.rgba")
        }
        TaskbarTheme::Dark => {
            include_bytes!("../../../assets/branding/tray-mark-dark-taskbar.rgba")
        }
    };
    if rgba.len() != (SIZE * SIZE * 4) as usize {
        return Err(Win32Error::Platform(format!(
            "brand tray asset has {} bytes, expected {}",
            rgba.len(),
            SIZE * SIZE * 4
        )));
    }
    Icon::from_rgba(rgba.to_vec(), SIZE, SIZE)
        .map_err(|e| Win32Error::Platform(format!("failed to create brand tray icon: {e}")))
}

/// Builds the brand-mark tray icon for the taskbar theme currently in effect.
pub fn create_default_tray_icon() -> Result<Icon, Win32Error> {
    create_brand_tray_icon(current_taskbar_theme())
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
    pause_items: Vec<(TrayPauseEntryKind, CheckMenuItem)>,
    profiles_submenu: Submenu,
    profile_items: RefCell<Vec<(String, CheckMenuItem)>>,
    toggle_pause: CheckMenuItem,
    return_to_auto: MenuItem,
    turn_off_displays: MenuItem,
    exit_id: MenuId,
    last_open_ui: Cell<Option<Instant>>,
    last_open_dashboard: Cell<Option<Instant>>,
    tooltip_sync: RefCell<TooltipSyncState>,
    wheel_hook: RefCell<TrayWheelHook>,
    wheel_rx: Receiver<i32>,
    /// Taskbar theme the currently displayed tray icon was built for.
    icon_theme: Cell<TaskbarTheme>,
}

impl LumosTray {
    /// Creates the tray icon and right-click context menu on the current Win32 message-pump thread.
    pub fn new(initial: &TrayStateUpdate) -> Result<Self, Win32Error> {
        Self::new_with_wake(initial, None)
    }

    /// Creates the tray icon and menu, waking the pump via `wake`
    /// after tray-wheel notches are published (`None` in tests).
    pub fn new_with_wake(
        initial: &TrayStateUpdate,
        wake: Option<WheelWakeFn>,
    ) -> Result<Self, Win32Error> {
        let menu = Menu::new();
        let open_item = MenuItem::with_id("lumos_open_ui", "Open Lumos", true, None);
        let dashboard_item =
            MenuItem::with_id("lumos_open_dashboard", "Open Dashboard", true, None);
        let model = build_tray_menu_model(
            initial.pause_mode,
            &initial.pinned_profiles,
            initial.active_profile.as_deref(),
        );
        let pause_items: Vec<(TrayPauseEntryKind, CheckMenuItem)> = model
            .pause_entries
            .iter()
            .map(|entry| {
                (
                    entry.kind,
                    CheckMenuItem::with_id(&entry.menu_id, &entry.label, true, entry.checked, None),
                )
            })
            .collect();

        let profile_items: Vec<(String, CheckMenuItem)> = model
            .profile_entries
            .iter()
            .map(|entry| {
                (
                    entry.name.clone(),
                    CheckMenuItem::with_id(
                        &entry.menu_id,
                        tray_profile_label(&entry.name),
                        true,
                        entry.checked,
                        None,
                    ),
                )
            })
            .collect();
        let profiles_submenu =
            Submenu::with_id("lumos_profiles", "Profiles", !profile_items.is_empty());
        for (name, item) in &profile_items {
            profiles_submenu.append(item).map_err(|e| {
                Win32Error::Platform(format!(
                    "failed to add pinned profile '{name}' to tray submenu: {e}"
                ))
            })?;
        }

        let toggle_pause =
            CheckMenuItem::with_id("lumos_toggle_pause", "Pause Lumos", true, false, None);
        let return_to_auto =
            MenuItem::with_id("lumos_return_to_auto", "Return to Auto", false, None);
        let turn_off_displays =
            MenuItem::with_id("lumos_turn_off_displays", "Turn Off Displays", true, None);
        let exit_item = MenuItem::with_id("lumos_exit", "Exit", true, None);

        let sep1 = PredefinedMenuItem::separator();
        let sep2 = PredefinedMenuItem::separator();

        let mut menu_items: Vec<&dyn IsMenuItem> = vec![&open_item, &dashboard_item, &sep1];
        for (_, item) in &pause_items {
            menu_items.push(item);
        }
        menu_items.push(&profiles_submenu);
        menu_items.push(&toggle_pause);
        menu_items.push(&return_to_auto);
        menu_items.push(&turn_off_displays);
        menu_items.push(&sep2);
        menu_items.push(&exit_item);
        menu.append_items(&menu_items)
            .map_err(|e| Win32Error::Platform(format!("failed to construct tray menu: {e}")))?;

        let open_id = open_item.id().clone();
        let dashboard_id = dashboard_item.id().clone();
        let exit_id = exit_item.id().clone();
        let initial_theme = current_taskbar_theme();
        let icon = create_brand_tray_icon(initial_theme)?;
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

        let (wheel_tx, wheel_rx) = channel();
        let this = Self {
            tray,
            open_id,
            dashboard_id,
            pause_items,
            profiles_submenu,
            profile_items: RefCell::new(profile_items),
            toggle_pause,
            return_to_auto,
            turn_off_displays,
            exit_id,
            last_open_ui: Cell::new(None),
            last_open_dashboard: Cell::new(None),
            tooltip_sync: RefCell::new(TooltipSyncState::new(initial_tooltip, taskbar_present)),
            wheel_hook: RefCell::new(TrayWheelHook::new(
                wheel_tx,
                wake.unwrap_or_else(|| Arc::new(|| {})),
            )),
            wheel_rx,
            icon_theme: Cell::new(initial_theme),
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
        let model = build_tray_menu_model(
            update.pause_mode,
            &update.pinned_profiles,
            update.active_profile.as_deref(),
        );
        for ((_, item), entry) in self.pause_items.iter().zip(&model.pause_entries) {
            item.set_checked(entry.checked);
        }
        let is_paused = update.pause_mode != PauseMode::None;
        self.toggle_pause.set_checked(is_paused);
        self.toggle_pause.set_text(if is_paused {
            "Resume Lumos"
        } else {
            "Pause Lumos"
        });
        self.return_to_auto
            .set_enabled(is_paused || update.is_manual_override);
        self.sync_profile_items(&model.profile_entries);
    }

    /// Rebuilds the Profiles submenu when the pinned set changes; otherwise
    /// only re-applies the active-profile checkmark.
    fn sync_profile_items(&self, entries: &[TrayProfileMenuEntry]) {
        let mut current = self.profile_items.borrow_mut();
        let desired_names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        let current_names: Vec<&str> = current.iter().map(|(name, _)| name.as_str()).collect();
        if current_names != desired_names {
            while !self.profiles_submenu.items().is_empty() {
                // `remove_at` returns `None` on failure (no `Result` to
                // mirror from the append path); break instead of spinning
                // the message-pump thread on a submenu that never shrinks.
                if self.profiles_submenu.remove_at(0).is_none() {
                    tracing::warn!("Failed to remove pinned profile from tray submenu");
                    break;
                }
            }
            current.clear();
            for entry in entries {
                let item = CheckMenuItem::with_id(
                    &entry.menu_id,
                    tray_profile_label(&entry.name),
                    true,
                    entry.checked,
                    None,
                );
                if let Err(err) = self.profiles_submenu.append(&item) {
                    tracing::warn!(
                        error = %err,
                        profile = %entry.name,
                        "Failed to add pinned profile to tray submenu"
                    );
                    continue;
                }
                current.push((entry.name.clone(), item));
            }
        } else {
            for ((_, item), entry) in current.iter().zip(entries) {
                item.set_checked(entry.checked);
            }
        }
        self.profiles_submenu.set_enabled(!entries.is_empty());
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

    /// Re-reads the taskbar theme and swaps the tray icon when it changed
    /// (Windows `WM_SETTINGCHANGE` / `ImmersiveColorSet`). Returns `true`
    /// when the icon was updated.
    pub fn refresh_taskbar_theme(&self) -> bool {
        let theme = current_taskbar_theme();
        if theme == self.icon_theme.get() {
            return false;
        }
        match create_brand_tray_icon(theme) {
            Ok(icon) => match self.tray.set_icon(Some(icon)) {
                Ok(()) => {
                    self.icon_theme.set(theme);
                    true
                }
                Err(err) => {
                    tracing::warn!(error = %err, "Failed to update tray icon for taskbar theme");
                    false
                }
            },
            Err(err) => {
                tracing::warn!(error = %err, "Failed to build tray icon for taskbar theme");
                false
            }
        }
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
                    TrayIconEvent::Enter { rect, .. } | TrayIconEvent::Move { rect, .. } => {
                        self.wheel_hook
                            .borrow_mut()
                            .arm(TrayWheelRect::from_tray_rect(&rect));
                    }
                    TrayIconEvent::Leave { .. } => {
                        self.wheel_hook.borrow_mut().disarm();
                    }
                    _ => {}
                }
            }
        }

        while let Ok(notches) = self.wheel_rx.try_recv() {
            actions.push(TrayAction::Wheel(notches));
        }

        while let Ok(evt) = MenuEvent::receiver().try_recv() {
            let id = evt.id();
            if id == &self.open_id {
                self.record_open_ui(&mut actions);
            } else if id == &self.dashboard_id {
                self.record_open_dashboard(&mut actions);
            } else if let Some((kind, _)) =
                self.pause_items.iter().find(|(_, item)| item.id() == id)
            {
                actions.push(match kind {
                    TrayPauseEntryKind::Minutes(minutes) => TrayAction::PauseForMinutes(*minutes),
                    TrayPauseEntryKind::UntilSunrise => TrayAction::PauseUntilSunrise,
                });
            } else if let Some((name, _)) = self
                .profile_items
                .borrow()
                .iter()
                .find(|(_, item)| item.id() == id)
            {
                actions.push(TrayAction::ActivateProfile(name.clone()));
            } else if id == self.toggle_pause.id() {
                actions.push(TrayAction::TogglePause);
            } else if id == self.return_to_auto.id() {
                actions.push(TrayAction::ReturnToAuto);
            } else if id == self.turn_off_displays.id() {
                actions.push(TrayAction::TurnOffDisplays);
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
    fn brand_tray_icon_builds_for_both_taskbar_themes() {
        for theme in [TaskbarTheme::Light, TaskbarTheme::Dark] {
            let icon = create_brand_tray_icon(theme).expect("brand tray icon");
            let _ = icon;
        }
    }

    #[test]
    fn taskbar_theme_resolution_falls_back_to_dark() {
        assert_eq!(resolve_taskbar_theme(Some(1)), TaskbarTheme::Light);
        assert_eq!(resolve_taskbar_theme(Some(0)), TaskbarTheme::Dark);
        assert_eq!(resolve_taskbar_theme(Some(2)), TaskbarTheme::Dark);
        assert_eq!(resolve_taskbar_theme(None), TaskbarTheme::Dark);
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
                ..TrayStateUpdate::default()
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
    fn tray_menu_model_pause_ladder_labels_kinds_and_actions() {
        assert_eq!(
            PAUSE_LADDER_MINUTES,
            [1, 5, 15, 30, 60, 180, 360, 720, 1440]
        );
        let model = build_tray_menu_model(PauseMode::None, &[], None);
        let labels: Vec<&str> = model
            .pause_entries
            .iter()
            .map(|entry| entry.label.as_str())
            .collect();
        assert_eq!(
            labels,
            [
                "Pause 1m",
                "Pause 5m",
                "Pause 15m",
                "Pause 30m",
                "Pause 1h",
                "Pause 3h",
                "Pause 6h",
                "Pause 12h",
                "Pause 1d",
                "Pause until Sunrise",
            ]
        );
        assert_eq!(model.pause_entries[3].kind, TrayPauseEntryKind::Minutes(30));
        assert_eq!(
            model.pause_entries[3].action(),
            TrayAction::PauseForMinutes(30)
        );
        assert_eq!(
            model.pause_entries[9].kind,
            TrayPauseEntryKind::UntilSunrise
        );
        assert_eq!(
            model.pause_entries[9].action(),
            TrayAction::PauseUntilSunrise
        );
        assert!(model.pause_entries.iter().all(|entry| !entry.checked));
        assert!(model.profile_entries.is_empty());
    }

    #[test]
    fn tray_menu_model_check_states_follow_pause_mode() {
        let checked_labels = |mode: PauseMode| {
            build_tray_menu_model(mode, &[], None)
                .pause_entries
                .iter()
                .filter(|entry| entry.checked)
                .map(|entry| entry.label.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(checked_labels(PauseMode::None), Vec::<String>::new());
        assert_eq!(checked_labels(PauseMode::Indefinite), Vec::<String>::new());
        assert_eq!(checked_labels(PauseMode::Minutes(15)), ["Pause 15m"]);
        assert_eq!(checked_labels(PauseMode::Minutes(60)), ["Pause 1h"]);
        assert_eq!(checked_labels(PauseMode::Minutes(1440)), ["Pause 1d"]);
        assert_eq!(
            checked_labels(PauseMode::UntilSunrise),
            ["Pause until Sunrise"]
        );
        // A minutes value outside the ladder (set via RPC/CLI) checks nothing.
        assert_eq!(checked_labels(PauseMode::Minutes(45)), Vec::<String>::new());
    }

    #[test]
    fn tray_menu_model_profile_entries_check_only_the_active_manual_profile() {
        let pinned = ["warm".to_string(), "Focus".to_string()];
        let model = build_tray_menu_model(PauseMode::None, &pinned, Some("focus"));
        let names: Vec<&str> = model
            .profile_entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        assert_eq!(names, ["warm", "Focus"]);
        let checked: Vec<bool> = model
            .profile_entries
            .iter()
            .map(|entry| entry.checked)
            .collect();
        assert_eq!(checked, [false, true]);

        // Canonical built-in aliases match the active profile name.
        let model = build_tray_menu_model(
            PauseMode::None,
            &["neutral".to_string()],
            Some("color_accurate_neutral"),
        );
        assert!(model.profile_entries[0].checked);

        // No active profile, or an active profile that is not pinned, checks nothing.
        let model = build_tray_menu_model(PauseMode::None, &pinned, None);
        assert!(model.profile_entries.iter().all(|entry| !entry.checked));
        let model = build_tray_menu_model(PauseMode::None, &pinned, Some("reading"));
        assert!(model.profile_entries.iter().all(|entry| !entry.checked));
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
    fn tray_profiles_submenu_syncs_pinned_items_dynamically() {
        let tray = LumosTray::new(&TrayStateUpdate::default()).expect("create tray");
        assert!(tray.profile_items.borrow().is_empty());
        assert!(!tray.profiles_submenu.is_enabled());

        tray.apply_state(&TrayStateUpdate {
            pinned_profiles: vec!["warm".to_string(), "R&D Focus".to_string()],
            active_profile: Some("R&D Focus".to_string()),
            ..TrayStateUpdate::default()
        });
        {
            let items = tray.profile_items.borrow();
            assert_eq!(items.len(), 2);
            assert_eq!(items[0].0, "warm");
            assert!(!items[0].1.is_checked());
            assert_eq!(items[1].0, "R&D Focus");
            assert!(items[1].1.is_checked());
            assert_eq!(items[1].1.text(), "R&&D Focus");
        }
        assert!(tray.profiles_submenu.is_enabled());

        tray.apply_state(&TrayStateUpdate {
            pinned_profiles: vec!["warm".to_string()],
            ..TrayStateUpdate::default()
        });
        assert_eq!(tray.profile_items.borrow().len(), 1);
        assert!(tray.profiles_submenu.is_enabled());

        tray.apply_state(&TrayStateUpdate::default());
        assert!(tray.profile_items.borrow().is_empty());
        assert!(!tray.profiles_submenu.is_enabled());
    }

    #[cfg(windows)]
    #[test]
    fn tray_menu_includes_enabled_turn_off_displays_item() {
        let tray = LumosTray::new(&TrayStateUpdate::default()).expect("create tray");
        assert_eq!(tray.turn_off_displays.text(), "Turn Off Displays");
        assert!(tray.turn_off_displays.is_enabled());
        assert_eq!(tray.turn_off_displays.id().0, "lumos_turn_off_displays");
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

    #[test]
    fn tray_wheel_notches_truncate_partial_deltas_toward_zero() {
        assert_eq!(tray_wheel_notches(120), 1);
        assert_eq!(tray_wheel_notches(-120), -1);
        assert_eq!(tray_wheel_notches(240), 2);
        assert_eq!(tray_wheel_notches(60), 0);
        assert_eq!(tray_wheel_notches(-60), 0);
        assert_eq!(tray_wheel_notches(0), 0);
    }
}
