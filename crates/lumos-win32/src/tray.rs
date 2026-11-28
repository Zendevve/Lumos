//! System tray icon (`tray-icon` + `muda`) with quick pause/auto menu and `--ui` launcher.

use std::cell::Cell;
use std::process::Stdio;
use std::time::{Duration, Instant};

use lumos_core::ipc::PauseMode;
use muda::{CheckMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::Win32Error;

const OPEN_UI_DEBOUNCE: Duration = Duration::from_millis(500);

/// User action triggered from the system tray icon or context menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    OpenUi,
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
    text.chars().take(120).collect()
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

/// Spawns `lumos.exe --ui` as a detached child process when left-clicking the tray or choosing Open Lumos,
/// or wakes an already-running hidden `--ui` process inside its 15 s idle grace window.
pub fn launch_ui_process() -> Result<(), Win32Error> {
    crate::flyout::allow_ui_foreground_activation(None);
    if crate::ui_instance::try_signal_existing_ui() {
        return Ok(());
    }
    let exe = std::env::current_exe().map_err(|e| {
        Win32Error::Platform(format!(
            "failed to resolve current executable for --ui: {e}"
        ))
    })?;
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("--ui")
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
    pause_15m: CheckMenuItem,
    pause_1h: CheckMenuItem,
    pause_sunrise: CheckMenuItem,
    toggle_pause: CheckMenuItem,
    return_to_auto: MenuItem,
    exit_id: MenuId,
    last_open_ui: Cell<Option<Instant>>,
}

impl LumosTray {
    /// Creates the tray icon and right-click context menu on the current Win32 message-pump thread.
    pub fn new(initial: &TrayStateUpdate) -> Result<Self, Win32Error> {
        let menu = Menu::new();
        let open_item = MenuItem::with_id("lumos_open_ui", "Open Lumos", true, None);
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
        let exit_id = exit_item.id().clone();
        let icon = create_default_tray_icon()?;

        // Do not attach `.with_guid(...)` with `tray-icon 0.27.0`: its Windows `set_tooltip`
        // implementation omits `NIF_GUID` on `NIM_MODIFY`, causing `Shell_NotifyIconW` to fail
        // with E_FAIL (0x80004005), and static GUIDs collide across debug/release/installed paths.
        let tray = TrayIconBuilder::new()
            .with_id("lumos-tray")
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_menu_on_right_click(true)
            .with_tooltip(format_tray_tooltip(&initial.tooltip))
            .with_icon(icon)
            .build()
            .map_err(|e| Win32Error::Platform(format!("failed to create tray icon: {e}")))?;

        let this = Self {
            tray,
            open_id,
            pause_15m,
            pause_1h,
            pause_sunrise,
            toggle_pause,
            return_to_auto,
            exit_id,
            last_open_ui: Cell::new(None),
        };
        this.apply_state(initial);
        Ok(this)
    }

    fn record_open_ui(&self, actions: &mut Vec<TrayAction>) {
        let now = Instant::now();
        if let Some(prev) = self.last_open_ui.get()
            && now.duration_since(prev) < OPEN_UI_DEBOUNCE
        {
            return;
        }
        self.last_open_ui.set(Some(now));
        actions.push(TrayAction::OpenUi);
    }

    /// Synchronizes tooltip, checkmarks, and enabled states with the daemon state machine.
    pub fn apply_state(&self, update: &TrayStateUpdate) {
        let tooltip = format_tray_tooltip(&update.tooltip);
        if let Err(err) = self.tray.set_tooltip(Some(tooltip)) {
            tracing::warn!(error = %err, "Failed to update tray tooltip");
        }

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
    }

    #[cfg(windows)]
    #[test]
    fn tray_lifecycle_and_open_ui_debounce_work_safely() {
        let tray = LumosTray::new(&TrayStateUpdate::default()).expect("create tray");
        tray.apply_state(&TrayStateUpdate {
            tooltip: "Lumos — 3400K (scheduled)".to_string(),
            pause_mode: PauseMode::Minutes(15),
            is_manual_override: false,
        });

        let mut actions = Vec::new();
        tray.record_open_ui(&mut actions);
        tray.record_open_ui(&mut actions);
        assert_eq!(
            actions,
            vec![TrayAction::OpenUi],
            "rapid double-click must debounce OpenUi to a single launch"
        );
    }
}
