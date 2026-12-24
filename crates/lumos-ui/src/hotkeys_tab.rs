//! Hotkeys & System Dashboard tab: interactive shortcut capture, inline conflict
//! diagnostics, autostart/fullscreen toggles, Gamma Watchdog, DDC/CI guard tuning,
//! and Extended Gamma Range UAC unlock.

use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use gpui_kit::assets::IconName as CatalogIconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, Size, StyledExt as _,
};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    App, Context, Div, FontFeatures, Hsla, Keystroke, ParentElement, SharedString, Styled, Window,
    div, px,
};
use lumos_core::config::{HotkeysConfig, LumosConfig, OsdStyle};
use lumos_core::ipc::{DaemonStatus, DiagnosticsReport};
use lumos_display::registry::GammaRangeStatus;
use lumos_win32::hotkey::parse_hotkey_binding;
use serde_json::Value;

#[cfg(test)]
use serde_json::json;

use crate::{icon_surface_variant, pill_button_variant, theme};

/// Interactive shortcut slots corresponding 1-to-1 with [`HotkeysConfig`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HotkeySlot {
    TogglePause,
    TempWarmer,
    TempCooler,
    BrightnessUp,
    BrightnessDown,
    ToggleWindow,
    ResetOffset,
    QuickProfileCycle,
    ActivateProfile,
    TurnOffDisplays,
    ToggleGrayscale,
}

impl HotkeySlot {
    pub const ALL: [Self; 11] = [
        Self::TogglePause,
        Self::TempWarmer,
        Self::TempCooler,
        Self::BrightnessUp,
        Self::BrightnessDown,
        Self::ToggleWindow,
        Self::ResetOffset,
        Self::QuickProfileCycle,
        Self::ActivateProfile,
        Self::TurnOffDisplays,
        Self::ToggleGrayscale,
    ];

    #[must_use]
    pub const fn config_key(self) -> &'static str {
        match self {
            Self::TogglePause => "toggle_pause",
            Self::TempWarmer => "temp_warmer",
            Self::TempCooler => "temp_cooler",
            Self::BrightnessUp => "brightness_up",
            Self::BrightnessDown => "brightness_down",
            Self::ToggleWindow => "toggle_window",
            Self::ResetOffset => "reset_offset",
            Self::QuickProfileCycle => "quick_profile_cycle",
            Self::ActivateProfile => "activate_profile",
            Self::TurnOffDisplays => "turn_off_displays",
            Self::ToggleGrayscale => "toggle_grayscale",
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::TogglePause => "Toggle Pause",
            Self::TempWarmer => "Warmer Color Temp",
            Self::TempCooler => "Cooler Color Temp",
            Self::BrightnessUp => "Brightness Up",
            Self::BrightnessDown => "Brightness Down",
            Self::ToggleWindow => "Toggle Window",
            Self::ResetOffset => "Reset Offset",
            Self::QuickProfileCycle => "Quick Profile Cycle",
            Self::ActivateProfile => "Activate Profile",
            Self::TurnOffDisplays => "Turn Off Displays",
            Self::ToggleGrayscale => "Toggle Grayscale",
        }
    }

    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::TogglePause => "Toggle temporary neutral 6500K pause across displays",
            Self::TempWarmer => "Shift Color Temperature warmer by 200K",
            Self::TempCooler => "Shift Color Temperature cooler by 200K",
            Self::BrightnessUp => "Increase Hardware (or Software) Brightness by 5%",
            Self::BrightnessDown => "Decrease Hardware (or Software) Brightness by 5%",
            Self::ToggleWindow => "Show or hide the Flyout window (launches Lumos UI if closed)",
            Self::ResetOffset => {
                "Clear manual temperature/brightness offsets only (Pause and profile kept)"
            }
            Self::QuickProfileCycle => "Step to the next Preset Profile (built-ins, then customs)",
            Self::ActivateProfile => "Activate the profile selected below in one keypress",
            Self::TurnOffDisplays => "Power every display off momentarily (any input wakes them)",
            Self::ToggleGrayscale => {
                "Toggle Grayscale reading mode (SDR/GDI displays only; HDR/ACM keep colour)"
            }
        }
    }

    #[must_use]
    pub fn binding_in(self, cfg: &HotkeysConfig) -> &str {
        match self {
            Self::TogglePause => cfg.toggle_pause.as_str(),
            Self::TempWarmer => cfg.temp_warmer.as_str(),
            Self::TempCooler => cfg.temp_cooler.as_str(),
            Self::BrightnessUp => cfg.brightness_up.as_str(),
            Self::BrightnessDown => cfg.brightness_down.as_str(),
            Self::ToggleWindow => cfg.toggle_window.as_str(),
            Self::ResetOffset => cfg.reset_offset.as_str(),
            Self::QuickProfileCycle => cfg.quick_profile_cycle.as_str(),
            Self::ActivateProfile => cfg.activate_profile.as_str(),
            Self::TurnOffDisplays => cfg.turn_off_displays.as_str(),
            Self::ToggleGrayscale => cfg.toggle_grayscale.as_str(),
        }
    }

    pub fn set_in(self, cfg: &mut HotkeysConfig, value: String) {
        match self {
            Self::TogglePause => cfg.toggle_pause = value,
            Self::TempWarmer => cfg.temp_warmer = value,
            Self::TempCooler => cfg.temp_cooler = value,
            Self::BrightnessUp => cfg.brightness_up = value,
            Self::BrightnessDown => cfg.brightness_down = value,
            Self::ToggleWindow => cfg.toggle_window = value,
            Self::ResetOffset => cfg.reset_offset = value,
            Self::QuickProfileCycle => cfg.quick_profile_cycle = value,
            Self::ActivateProfile => cfg.activate_profile = value,
            Self::TurnOffDisplays => cfg.turn_off_displays = value,
            Self::ToggleGrayscale => cfg.toggle_grayscale = value,
        }
    }

    #[must_use]
    pub fn build_patch(self, binding: &str) -> Value {
        lumos_core::config_intent::build_hotkey_patch(self.config_key(), binding)
    }

    #[must_use]
    pub fn build_reset_defaults_patch() -> Value {
        lumos_core::config_intent::build_hotkey_reset_defaults_patch()
    }
}

/// Outcome of inspecting a single GPUI [`Keystroke`] in shortcut capture mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HotkeyCaptureOutcome {
    IgnoreModifierOnly,
    Cancel,
    Clear,
    Rejected(String),
    Captured(String),
}

/// Result of dispatching a [`Keystroke`] to [`HotkeysTabState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HotkeysTabKeyResult {
    NotCapturing,
    ConsumedNoPatch,
    ApplyBinding {
        slot: HotkeySlot,
        binding: String,
        patch: Value,
    },
}

/// How long a **Reset All Settings** arm stays actionable before it lapses.
pub const RESET_ALL_CONFIRM_TIMEOUT: Duration = Duration::from_secs(5);

/// Outcome of a Reset All Settings click in the two-step inline confirmation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetAllClickOutcome {
    /// First click (or first click after expiry/disarm): confirmation is armed.
    Armed,
    /// Second click inside the confirmation window: execute the reset.
    Execute,
}

/// State machine for interactive shortcut capture in the Hotkeys & System tab.
#[derive(Debug, Default)]
pub struct HotkeysTabState {
    capturing_slot: Option<HotkeySlot>,
    capture_hint: Option<(String, bool)>,
    operation_log_visible: bool,
    reset_all_armed_at: Option<Instant>,
    reset_all_generation: u64,
}

impl HotkeysTabState {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn is_capturing(&self) -> bool {
        self.capturing_slot.is_some()
    }

    #[must_use]
    pub fn capturing_slot(&self) -> Option<HotkeySlot> {
        self.capturing_slot
    }

    #[must_use]
    pub fn capture_hint(&self) -> Option<&(String, bool)> {
        self.capture_hint.as_ref()
    }

    pub fn begin_capture(&mut self, slot: HotkeySlot) {
        self.capturing_slot = Some(slot);
        self.capture_hint = None;
    }

    pub fn cancel_capture(&mut self) {
        self.capturing_slot = None;
        self.capture_hint = None;
    }

    pub fn clear_hint(&mut self) {
        self.capture_hint = None;
    }

    /// Whether the diagnostics operation log is shown. Visibility only:
    /// toggling never mutates the report or any display-control behaviour.
    #[must_use]
    pub fn operation_log_visible(&self) -> bool {
        self.operation_log_visible
    }

    pub fn set_operation_log_visible(&mut self, visible: bool) {
        self.operation_log_visible = visible;
    }

    pub fn toggle_operation_log(&mut self) {
        self.operation_log_visible = !self.operation_log_visible;
    }

    pub fn set_notice(&mut self, msg: impl Into<String>, is_error: bool) {
        self.capture_hint = Some((msg.into(), is_error));
    }

    /// Registers a Reset All Settings click against the two-step confirmation:
    /// the first click arms, a second click within
    /// [`RESET_ALL_CONFIRM_TIMEOUT`] executes, and a click after the window
    /// has lapsed re-arms instead of executing.
    pub fn click_reset_all(&mut self, now: Instant) -> ResetAllClickOutcome {
        if self.is_reset_all_armed(now) {
            self.reset_all_armed_at = None;
            self.reset_all_generation += 1;
            ResetAllClickOutcome::Execute
        } else {
            self.reset_all_armed_at = Some(now);
            self.reset_all_generation += 1;
            ResetAllClickOutcome::Armed
        }
    }

    /// Whether the Reset All Settings confirmation is currently armed at `now`.
    #[must_use]
    pub fn is_reset_all_armed(&self, now: Instant) -> bool {
        self.reset_all_armed_at.is_some_and(|armed_at| {
            now.saturating_duration_since(armed_at) < RESET_ALL_CONFIRM_TIMEOUT
        })
    }

    /// Disarms the Reset All Settings confirmation (cancel, window blur, or
    /// leaving the tab). Returns `true` when a confirmation was pending.
    pub fn disarm_reset_all(&mut self) -> bool {
        if self.reset_all_armed_at.take().is_some() {
            self.reset_all_generation += 1;
            true
        } else {
            false
        }
    }

    /// Generation token identifying the current arm, for timeout timers: a
    /// timer scheduled for an older arm must not disarm a newer one.
    #[must_use]
    pub fn reset_all_generation(&self) -> u64 {
        self.reset_all_generation
    }

    /// Disarms only when `generation` still identifies the pending arm.
    /// Returns `true` when the confirmation was disarmed.
    pub fn disarm_reset_all_if_generation(&mut self, generation: u64) -> bool {
        if generation == self.reset_all_generation {
            self.disarm_reset_all()
        } else {
            false
        }
    }

    pub fn handle_keystroke(&mut self, keystroke: &Keystroke) -> HotkeysTabKeyResult {
        let Some(slot) = self.capturing_slot else {
            return HotkeysTabKeyResult::NotCapturing;
        };

        match capture_hotkey_keystroke(keystroke) {
            HotkeyCaptureOutcome::IgnoreModifierOnly => HotkeysTabKeyResult::ConsumedNoPatch,
            HotkeyCaptureOutcome::Cancel => {
                self.capturing_slot = None;
                self.capture_hint = None;
                HotkeysTabKeyResult::ConsumedNoPatch
            }
            HotkeyCaptureOutcome::Clear => {
                self.capturing_slot = None;
                self.capture_hint = Some((format!("Cleared {} shortcut", slot.label()), false));
                HotkeysTabKeyResult::ApplyBinding {
                    slot,
                    binding: String::new(),
                    patch: slot.build_patch(""),
                }
            }
            HotkeyCaptureOutcome::Rejected(msg) => {
                self.capture_hint = Some((msg, true));
                HotkeysTabKeyResult::ConsumedNoPatch
            }
            HotkeyCaptureOutcome::Captured(combo) => {
                self.capturing_slot = None;
                self.capture_hint = Some((format!("Updated {} to {combo}", slot.label()), false));
                HotkeysTabKeyResult::ApplyBinding {
                    slot,
                    patch: slot.build_patch(&combo),
                    binding: combo,
                }
            }
        }
    }
}

/// Restores unshifted US key + implied `Shift` when `gpui-pre-windows` sets
/// `modifiers.shift = false` and stores the shifted glyph (e.g. `!` -> `1`, `+` -> `=`).
fn unshift_windows_key(key: &str) -> Option<&'static str> {
    match key {
        "~" => Some("`"),
        "!" => Some("1"),
        "@" => Some("2"),
        "#" => Some("3"),
        "$" => Some("4"),
        "%" => Some("5"),
        "^" => Some("6"),
        "&" => Some("7"),
        "*" => Some("8"),
        "(" => Some("9"),
        ")" => Some("0"),
        "_" => Some("-"),
        "+" => Some("="),
        "{" => Some("["),
        "}" => Some("]"),
        "|" => Some("\\"),
        ":" => Some(";"),
        "\"" => Some("'"),
        "<" => Some(","),
        ">" => Some("."),
        "?" => Some("/"),
        _ => None,
    }
}

fn canonicalize_hotkey_key(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() == 1 {
        let ch = trimmed.chars().next()?;
        if ch.is_ascii_alphabetic() {
            return Some(ch.to_ascii_uppercase().to_string());
        }
        if ch.is_ascii_digit() {
            return Some(ch.to_string());
        }
        if matches!(
            ch,
            '`' | '-' | '=' | '[' | ']' | '\\' | ';' | '\'' | ',' | '.' | '/'
        ) {
            return Some(ch.to_string());
        }
        if ch == ' ' {
            return Some("Space".to_owned());
        }
    }

    let lower = trimmed.to_ascii_lowercase();
    if let Some(num) = lower
        .strip_prefix('f')
        .and_then(|s| s.parse::<u8>().ok())
        .filter(|&n| (1..=24).contains(&n))
    {
        return Some(format!("F{num}"));
    }

    let mapped = match lower.as_str() {
        "space" => "Space",
        "backspace" => "Backspace",
        "enter" | "return" => "Enter",
        "tab" => "Tab",
        "up" | "arrowup" => "Up",
        "down" | "arrowdown" => "Down",
        "left" | "arrowleft" => "Left",
        "right" | "arrowright" => "Right",
        "home" => "Home",
        "end" => "End",
        "pageup" => "PageUp",
        "pagedown" => "PageDown",
        "escape" | "esc" => "Escape",
        "insert" => "Insert",
        "delete" => "Delete",
        "back" | "browserback" => "BrowserBack",
        "forward" | "browserforward" => "BrowserForward",
        "menu" | "contextmenu" => "ContextMenu",
        "printscreen" => "PrintScreen",
        "scrolllock" => "ScrollLock",
        "pause" | "pausebreak" => "Pause",
        "capslock" => "CapsLock",
        "numlock" => "NumLock",
        _ => return None,
    };
    Some(mapped.to_owned())
}

/// Converts a GPUI [`Keystroke`] into a modifier-guarded global hotkey capture outcome.
#[must_use]
pub fn capture_hotkey_keystroke(keystroke: &Keystroke) -> HotkeyCaptureOutcome {
    let trimmed = keystroke.key.trim();
    let lower = trimmed.to_ascii_lowercase();
    if keystroke.is_modifier_key()
        || matches!(
            lower.as_str(),
            "" | "shift"
                | "control"
                | "alt"
                | "platform"
                | "function"
                | "ctrl"
                | "meta"
                | "win"
                | "super"
        )
    {
        return HotkeyCaptureOutcome::IgnoreModifierOnly;
    }

    let ctrl = keystroke.modifiers.control;
    let alt = keystroke.modifiers.alt;
    let mut shift = keystroke.modifiers.shift;
    let win = keystroke.modifiers.platform;

    let base_key = if let Some(unshifted) = unshift_windows_key(trimmed) {
        shift = true;
        unshifted
    } else {
        trimmed
    };
    let has_modifier = ctrl || alt || shift || win;
    let base_lower = base_key.to_ascii_lowercase();

    if !has_modifier && base_lower == "escape" {
        return HotkeyCaptureOutcome::Cancel;
    }
    if !has_modifier && matches!(base_lower.as_str(), "backspace" | "delete") {
        return HotkeyCaptureOutcome::Clear;
    }
    if !has_modifier {
        let display_key = canonicalize_hotkey_key(base_key).unwrap_or_else(|| trimmed.to_owned());
        return HotkeyCaptureOutcome::Rejected(format!(
            "'{display_key}' requires at least one modifier (Ctrl, Alt, Shift, or Win). Press Esc to cancel, or Backspace/Delete to clear."
        ));
    }

    let Some(key_token) = canonicalize_hotkey_key(base_key) else {
        return HotkeyCaptureOutcome::Rejected(format!(
            "Key '{}' is not supported as a global hotkey.",
            keystroke.key
        ));
    };

    let mut parts = Vec::with_capacity(5);
    if ctrl {
        parts.push("Ctrl".to_owned());
    }
    if alt {
        parts.push("Alt".to_owned());
    }
    if shift {
        parts.push("Shift".to_owned());
    }
    if win {
        parts.push("Win".to_owned());
    }
    parts.push(key_token);
    let combo = parts.join("+");

    match parse_hotkey_binding(&combo) {
        Ok(_) => HotkeyCaptureOutcome::Captured(combo),
        Err(err) => HotkeyCaptureOutcome::Rejected(format!(
            "Shortcut '{combo}' could not be parsed ({err})."
        )),
    }
}

/// Returns the live OS registration or parse diagnostic for `slot` from [`DaemonStatus`], if any.
#[must_use]
pub fn slot_error(status: Option<&DaemonStatus>, slot: HotkeySlot) -> Option<&str> {
    status.and_then(|s| s.hotkey_errors.get(slot.config_key()).map(String::as_str))
}

/// OpenType `tnum` feature, shared by every keycap so bindings align on a
/// tabular grid in both theme modes.
static TABULAR_NUMERALS: LazyLock<FontFeatures> =
    LazyLock::new(|| FontFeatures(Arc::new(vec![("tnum".to_owned(), 1)])));

/// Whether a `+`-separated binding token names a modifier rather than the
/// final key. Aliases match `lumos-win32`'s parser case-insensitively.
fn is_modifier_token(token: &str) -> bool {
    matches!(
        token.to_ascii_lowercase().as_str(),
        "ctrl" | "control" | "alt" | "shift" | "meta" | "win" | "windows"
    )
}

/// Display label for one binding token inside a keycap.
fn keycap_label(token: &str) -> String {
    let lower = token.to_ascii_lowercase();
    match lower.as_str() {
        "ctrl" | "control" => "Ctrl".to_owned(),
        "alt" => "Alt".to_owned(),
        "shift" => "Shift".to_owned(),
        "meta" | "win" | "windows" => "Win".to_owned(),
        "pageup" => "Page Up".to_owned(),
        "pagedown" => "Page Down".to_owned(),
        "capslock" => "Caps Lock".to_owned(),
        "numlock" => "Num Lock".to_owned(),
        "scrolllock" => "Scroll Lock".to_owned(),
        "printscreen" => "Print Screen".to_owned(),
        "contextmenu" | "menu" => "Menu".to_owned(),
        "browserback" | "back" => "Back".to_owned(),
        "browserforward" | "forward" => "Forward".to_owned(),
        _ if token.chars().count() == 1 => token.to_uppercase(),
        _ => token.to_owned(),
    }
}

/// Splits a stored `Ctrl+Alt+Key` binding into display tokens. `+` may itself
/// be the bound key (`Ctrl++`); empty segments and a trailing `+` collapse into
/// a literal `"+"` key token.
fn split_binding_tokens(binding: &str) -> Vec<String> {
    let raw: Vec<&str> = binding.split('+').collect();
    let mut tokens: Vec<String> = Vec::with_capacity(raw.len());
    for (i, segment) in raw.iter().enumerate() {
        if segment.trim().is_empty() {
            // Consecutive `+` or a trailing `+` means the key is `+` itself.
            let is_key_position = i == raw.len() - 1 || !is_modifier_token(raw[i + 1]);
            if is_key_position {
                tokens.push("+".to_owned());
            }
        } else {
            tokens.push(segment.trim().to_owned());
        }
    }
    tokens
}

/// Renders a stored binding as a row of keycaps: modifiers muted, the final
/// key emphasized, `+` separators quiet. Monospace + tabular numerals keep
/// every binding on a fixed grid (DESIGN.md §3, §9 `type_metadata`).
fn binding_keycaps(cx: &App) -> impl Fn(Vec<String>) -> Div + '_ {
    let mono = cx.theme().mono_font_family.clone();
    let mono_size = cx.theme().mono_font_size;
    move |tokens: Vec<String>| {
        let key_index = tokens
            .iter()
            .rposition(|t| !is_modifier_token(t))
            .unwrap_or(tokens.len().saturating_sub(1));
        let mut strip = div().flex().flex_wrap().items_center().gap(px(4.0));
        for (i, token) in tokens.iter().enumerate() {
            let is_key = i == key_index;
            let is_modifier = is_modifier_token(token);
            strip = strip.child(
                div()
                    .px(px(6.0))
                    .py(px(2.0))
                    .min_w(px(24.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(theme::radius_small())
                    .border_1()
                    .border_color(theme::border_hairline())
                    .bg(if is_modifier {
                        theme::bg_active_surface()
                    } else {
                        theme::bg_elevated()
                    })
                    .font_family(mono.clone())
                    .text_size(mono_size)
                    .font_features(TABULAR_NUMERALS.clone())
                    .text_color(if is_key {
                        theme::text_primary()
                    } else {
                        theme::text_secondary()
                    })
                    .when(is_key, |this| this.font_semibold())
                    .child(keycap_label(token)),
            );
            if i + 1 < tokens.len() {
                strip = strip.child(
                    div()
                        .text_size(px(10.0))
                        .text_color(theme::text_muted())
                        .child("+"),
                );
            }
        }
        strip
    }
}

pub use lumos_core::config_intent::{
    build_ddcci_eeprom_delta_patch, build_ddcci_eeprom_interval_patch, build_ddcci_enabled_patch,
    build_gamma_watchdog_interval_patch, build_reset_all_patch, build_restore_gamma_on_exit_patch,
};

pub(crate) struct HotkeysTabProps<'a> {
    pub state: &'a HotkeysTabState,
    pub status: Option<&'a DaemonStatus>,
    pub config: Option<&'a LumosConfig>,
    pub gamma_status: GammaRangeStatus,
    pub uac_in_progress: bool,
    pub gamma_notice: Option<&'a str>,
    pub rpc_feedback: Option<&'a (String, bool)>,
    pub diagnostics: Option<&'a DiagnosticsReport>,
    /// Whether a Dashboard window position is currently remembered (#80);
    /// gates the Reset-position button.
    pub dashboard_position_saved: bool,
}

pub(crate) struct HotkeysTabCallbacks<V: 'static> {
    pub on_begin_capture: fn(&mut V, HotkeySlot, &mut Window, &mut Context<V>),
    pub on_cancel_capture: fn(&mut V, &mut Window, &mut Context<V>),
    pub on_clear_slot: fn(&mut V, HotkeySlot, &mut Window, &mut Context<V>),
    pub on_set_activate_profile_name: fn(&mut V, String, &mut Window, &mut Context<V>),
    pub on_reset_hotkeys: fn(&mut V, &mut Window, &mut Context<V>),
    pub on_toggle_autostart: fn(&mut V, bool, &mut Window, &mut Context<V>),
    pub on_reset_dashboard_position: fn(&mut V, &mut Window, &mut Context<V>),
    pub on_toggle_hotkey_osd: fn(&mut V, bool, &mut Window, &mut Context<V>),
    pub on_set_osd_style: fn(&mut V, OsdStyle, &mut Window, &mut Context<V>),
    pub on_toggle_fullscreen: fn(&mut V, bool, &mut Window, &mut Context<V>),
    pub on_toggle_idle_dim: fn(&mut V, bool, &mut Window, &mut Context<V>),
    pub on_toggle_disable_in_rdp: fn(&mut V, bool, &mut Window, &mut Context<V>),
    pub on_toggle_dim_on_pause: fn(&mut V, bool, &mut Window, &mut Context<V>),
    pub on_toggle_restore_gamma: fn(&mut V, bool, &mut Window, &mut Context<V>),
    pub on_set_watchdog_interval: fn(&mut V, u64, &mut Window, &mut Context<V>),
    pub on_toggle_ddcci_enabled: fn(&mut V, bool, &mut Window, &mut Context<V>),
    pub on_set_ddcci_delta: fn(&mut V, u8, &mut Window, &mut Context<V>),
    pub on_set_ddcci_interval: fn(&mut V, u64, &mut Window, &mut Context<V>),
    pub on_unlock_gamma: fn(&mut V, &mut Window, &mut Context<V>),
    pub on_fetch_diagnostics: fn(&mut V, &mut Window, &mut Context<V>),
    pub on_rescan_monitors: fn(&mut V, &mut Window, &mut Context<V>),
    pub on_copy_diagnostics_text: fn(&mut V, String, &mut Window, &mut Context<V>),
    pub on_toggle_operation_log: fn(&mut V, bool, &mut Window, &mut Context<V>),
    pub on_reset_all: fn(&mut V, &mut Window, &mut Context<V>),
    pub on_cancel_reset_all: fn(&mut V, &mut Window, &mut Context<V>),
}

pub(crate) fn render_hotkeys_and_system_tab<V: 'static>(
    props: HotkeysTabProps<'_>,
    _window: &mut Window,
    cx: &mut Context<V>,
    cb: HotkeysTabCallbacks<V>,
) -> Div {
    let config = props.config;
    let status = props.status;
    let empty_errors = BTreeMap::new();
    let hotkey_errors = status.map_or(&empty_errors, |s| &s.hotkey_errors);
    let conflict_count = hotkey_errors.len();

    let capturing_slot = props.state.capturing_slot();
    let capture_hint = props.state.capture_hint();
    let reset_all_armed = props.state.is_reset_all_armed(Instant::now());

    let (reset_style, reset_border) = icon_surface_variant(false, cx);
    let unlocked =
        props.gamma_status.is_unlocked() || status.is_some_and(|s| s.extended_gamma_unlocked);
    let (unlock_style, unlock_border) = if unlocked {
        pill_button_variant(false, None, cx)
    } else {
        pill_button_variant(true, Some(theme::accent_warm()), cx)
    };

    let autostart = config.is_some_and(|c| c.general.autostart);
    let dashboard_position_saved = props.dashboard_position_saved;
    let show_hotkey_osd = config.is_some_and(|c| c.general.show_hotkey_osd);
    let osd_style = config.map_or(OsdStyle::Toast, |c| c.general.osd_style);
    let pause_fullscreen = config.is_some_and(|c| c.automation.pause_on_fullscreen);
    let idle_dim_enabled = config.is_some_and(|c| c.automation.idle_dim_enabled);
    let disable_in_rdp = config.is_some_and(|c| c.general.disable_in_rdp);
    let dim_on_pause = config.is_some_and(|c| c.general.dim_on_pause);
    let restore_gamma = config.is_some_and(|c| c.general.restore_gamma_on_exit);
    let watchdog_secs = config.map_or(5, |c| c.general.gamma_watchdog_interval_secs);
    let ddcci_enabled = config.is_some_and(|c| c.ddcci.enabled);
    let ddcci_delta = config.map_or(lumos_core::state::EEPROM_MIN_DELTA_PERCENT_FLOOR, |c| {
        c.ddcci.eeprom_min_delta_percent
    });
    let ddcci_interval = config.map_or(lumos_core::state::EEPROM_MIN_INTERVAL_SECS_FLOOR, |c| {
        c.ddcci.eeprom_min_interval_secs
    });
    let slider_debounce = config.map_or(lumos_core::state::EEPROM_SLIDER_DEBOUNCE_MS_FLOOR, |c| {
        c.ddcci.slider_debounce_ms
    });

    let slot_rows: Vec<_> = HotkeySlot::ALL
        .into_iter()
        .enumerate()
        .map(|(idx, slot)| {
            let is_capturing = capturing_slot == Some(slot);
            let current_binding = config
                .map(|c| slot.binding_in(&c.hotkeys).trim().to_owned())
                .unwrap_or_default();
            let is_empty = current_binding.is_empty();
            let slot_error = slot_error(status, slot).map(ToOwned::to_owned);
            let inline_rejection = if is_capturing {
                capture_hint
                    .filter(|(_, is_err)| *is_err)
                    .map(|(msg, _)| msg.clone())
            } else {
                None
            };

            let row_border = if is_capturing {
                theme::accent_warm()
            } else if slot_error.is_some() {
                theme::status_alert()
            } else {
                theme::border_hairline()
            };

            // State chip beside the action label: capture wins, then the
            // live registration conflict, then the unbound state.
            let badge: Option<(SharedString, Hsla)> = if is_capturing {
                Some((SharedString::from("Capturing…"), theme::accent_warm()))
            } else if slot_error.is_some() {
                Some((SharedString::from("Conflict"), theme::status_alert()))
            } else if is_empty {
                Some((SharedString::from("Unbound"), theme::text_muted()))
            } else {
                None
            };

            let binding_tokens = if is_empty {
                Vec::new()
            } else {
                split_binding_tokens(&current_binding)
            };
            let keycap_strip = binding_keycaps(cx)(binding_tokens);

            let (change_style, change_border) = if is_capturing {
                pill_button_variant(true, Some(theme::accent_warm()), cx)
            } else {
                pill_button_variant(false, None, cx)
            };
            let (clear_style, clear_border) = icon_surface_variant(false, cx);
            let (cancel_style, cancel_border) = icon_surface_variant(false, cx);

            let on_begin = cb.on_begin_capture;
            let on_cancel = cb.on_cancel_capture;
            let on_clear = cb.on_clear_slot;
            let on_set_profile = cb.on_set_activate_profile_name;

            let profile_chips: Vec<_> = if slot == HotkeySlot::ActivateProfile {
                let selected_name = config
                    .map(|c| c.hotkeys.activate_profile_name.trim().to_owned())
                    .unwrap_or_default();
                config
                    .map(|c| c.profile_cycle_order())
                    .unwrap_or_default()
                    .into_iter()
                    .enumerate()
                    .map(|(pidx, name)| {
                        let selected = name.eq_ignore_ascii_case(&selected_name);
                        let (chip_style, chip_border) =
                            pill_button_variant(selected, Some(theme::accent_cool()), cx);
                        let chip_name = name.clone();
                        Button::new(("dash-hk-profile", pidx))
                            .compact()
                            .xsmall()
                            .custom(chip_style)
                            .border_1()
                            .border_color(chip_border)
                            .label(SharedString::from(name))
                            .disabled(config.is_none())
                            .on_click(cx.listener(move |this, _ev, window, cx| {
                                on_set_profile(this, chip_name.clone(), window, cx);
                            }))
                    })
                    .collect()
            } else {
                Vec::new()
            };

            div()
                .p(px(10.0))
                .rounded(theme::radius_small())
                .bg(theme::bg_elevated())
                .border_1()
                .border_color(row_border)
                .flex()
                .flex_col()
                .gap(px(6.0))
                // Header: action name + state chip; quiet row, no buttons.
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .text_color(theme::text_primary())
                                .child(slot.label()),
                        )
                        .when_some(badge.clone(), |this, (label, color)| {
                            this.child(
                                div()
                                    .px(px(7.0))
                                    .py(px(1.0))
                                    .rounded(theme::radius_pill())
                                    .bg(theme::bg_canvas())
                                    .border_1()
                                    .border_color(color)
                                    .text_size(px(10.0))
                                    .font_semibold()
                                    .text_color(color)
                                    .child(label),
                            )
                        }),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme::text_muted())
                        .child(slot.description()),
                )
                // Shortcut row: monospace keycap strip on the left, quiet
                // actions on the right. Capture replaces the strip with a
                // listening hint so the active state is unmissable.
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(10.0))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .flex_none()
                                        .text_xs()
                                        .text_color(theme::text_muted())
                                        .child("Shortcut"),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .items_center()
                                        .gap(px(4.0))
                                        .when(is_capturing, |this| {
                                            this.child(
                                                div()
                                                    .flex()
                                                    .items_center()
                                                    .gap(px(6.0))
                                                    .px(px(8.0))
                                                    .py(px(4.0))
                                                    .rounded(theme::radius_small())
                                                    .border_1()
                                                    .border_color(theme::accent_warm())
                                                    .bg(theme::bg_canvas())
                                                    .child(
                                                        Icon::new(IconName::Info)
                                                            .size(px(12.0))
                                                            .text_color(theme::accent_warm()),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .font_semibold()
                                                            .text_color(theme::accent_warm())
                                                            .child("Listening for a shortcut…"),
                                                    ),
                                            )
                                        })
                                        .when(!is_capturing && is_empty, |this| {
                                            this.child(
                                                div()
                                                    .px(px(8.0))
                                                    .py(px(4.0))
                                                    .rounded(theme::radius_small())
                                                    .border_1()
                                                    .border_color(theme::border_hairline())
                                                    .border_dashed()
                                                    .bg(theme::bg_canvas())
                                                    .text_xs()
                                                    .text_color(theme::text_muted())
                                                    .child("No shortcut bound"),
                                            )
                                        })
                                        .when(!is_capturing && !is_empty, |this| {
                                            this.child(keycap_strip)
                                        }),
                                ),
                        )
                        .child(
                            div()
                                .flex_none()
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .child(
                                    Button::new(("dash-hk-slot", idx))
                                        .compact()
                                        .small()
                                        .custom(change_style)
                                        .border_1()
                                        .border_color(change_border)
                                        .icon(CatalogIconName::Keyboard)
                                        .label(SharedString::from(if is_capturing {
                                            "Capturing…"
                                        } else if is_empty {
                                            "Set shortcut…"
                                        } else {
                                            "Change"
                                        }))
                                        .disabled(config.is_none() || is_capturing)
                                        .tooltip(if is_capturing {
                                            "Finish the current capture first"
                                        } else {
                                            "Capture a new shortcut for this action"
                                        })
                                        .on_click(cx.listener(move |this, _ev, window, cx| {
                                            on_begin(this, slot, window, cx);
                                        })),
                                )
                                .when(is_capturing, |this| {
                                    this.child(
                                        Button::new(("dash-hk-cancel", idx))
                                            .compact()
                                            .small()
                                            .custom(cancel_style)
                                            .border_1()
                                            .border_color(cancel_border)
                                            .label("Cancel")
                                            .on_click(cx.listener(move |this, _ev, window, cx| {
                                                on_cancel(this, window, cx);
                                            })),
                                    )
                                })
                                .child(
                                    Button::new(("dash-hk-clear", idx))
                                        .compact()
                                        .small()
                                        .custom(clear_style)
                                        .border_1()
                                        .border_color(clear_border)
                                        .icon(CatalogIconName::Eraser)
                                        .label("Clear")
                                        .tooltip("Remove this shortcut binding")
                                        .disabled(config.is_none() || (is_empty && !is_capturing))
                                        .on_click(cx.listener(move |this, _ev, window, cx| {
                                            on_clear(this, slot, window, cx);
                                        })),
                                ),
                        ),
                )
                .when(slot == HotkeySlot::ActivateProfile, |this| {
                    this.child(
                        div()
                            .px(px(8.0))
                            .py(px(5.0))
                            .rounded(px(6.0))
                            .bg(theme::bg_canvas())
                            .border_1()
                            .border_color(theme::border_hairline())
                            .flex()
                            .flex_col()
                            .gap(px(5.0))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme::text_muted())
                                    .child("Profile activated by this shortcut:"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap(px(4.0))
                                    .children(profile_chips),
                            ),
                    )
                })
                .when_some(inline_rejection, |this, hint| {
                    this.child(
                        div()
                            .px(px(8.0))
                            .py(px(5.0))
                            .rounded(px(6.0))
                            .bg(theme::bg_canvas())
                            .border_1()
                            .border_color(theme::accent_warm())
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                Icon::new(IconName::Info)
                                    .size(px(12.0))
                                    .text_color(theme::accent_warm()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .text_xs()
                                    .text_color(theme::accent_warm())
                                    .child(SharedString::from(hint)),
                            ),
                    )
                })
                .when_some(slot_error, |this, err| {
                    this.child(
                        div()
                            .px(px(8.0))
                            .py(px(5.0))
                            .rounded(px(6.0))
                            .bg(theme::bg_canvas())
                            .border_1()
                            .border_color(theme::status_alert())
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                Icon::new(IconName::TriangleAlert)
                                    .size(px(12.0))
                                    .text_color(theme::status_alert()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .text_xs()
                                    .text_color(theme::status_alert())
                                    .child(SharedString::from(err)),
                            ),
                    )
                })
        })
        .collect();

    let banner_notice: Option<(String, bool)> = props
        .rpc_feedback
        .filter(|(_, is_err)| *is_err)
        .cloned()
        .or_else(|| {
            capture_hint
                .filter(|(_, is_err)| !*is_err || capturing_slot.is_none())
                .cloned()
        });

    let on_reset_hotkeys = cb.on_reset_hotkeys;
    let on_toggle_autostart = cb.on_toggle_autostart;
    let on_reset_dashboard_position = cb.on_reset_dashboard_position;
    let on_toggle_hotkey_osd = cb.on_toggle_hotkey_osd;
    let on_set_osd_style = cb.on_set_osd_style;
    let on_toggle_fullscreen = cb.on_toggle_fullscreen;
    let on_toggle_idle_dim = cb.on_toggle_idle_dim;
    let on_toggle_disable_in_rdp = cb.on_toggle_disable_in_rdp;
    let on_toggle_dim_on_pause = cb.on_toggle_dim_on_pause;
    let on_toggle_restore_gamma = cb.on_toggle_restore_gamma;
    let on_set_watchdog_interval = cb.on_set_watchdog_interval;
    let on_toggle_ddcci_enabled = cb.on_toggle_ddcci_enabled;
    let on_set_ddcci_delta = cb.on_set_ddcci_delta;
    let on_set_ddcci_interval = cb.on_set_ddcci_interval;
    let on_unlock_gamma = cb.on_unlock_gamma;
    let on_fetch_diagnostics = cb.on_fetch_diagnostics;
    let on_rescan_monitors = cb.on_rescan_monitors;
    let on_copy_diagnostics_text = cb.on_copy_diagnostics_text;
    let on_toggle_operation_log = cb.on_toggle_operation_log;
    let operation_log_visible = props.state.operation_log_visible();
    let diagnostics_text = props.diagnostics.map(|r| r.render_text());
    let operation_log_text = props.diagnostics.map(|r| r.operation_log_text());
    let on_reset_all = cb.on_reset_all;
    let on_cancel_reset_all = cb.on_cancel_reset_all;
    let (danger_style, danger_border) = if reset_all_armed {
        pill_button_variant(true, Some(theme::status_alert()), cx)
    } else {
        pill_button_variant(false, None, cx)
    };

    let watchdog_chips: Vec<_> = [0u64, 2, 5, 10, 30]
        .into_iter()
        .map(|secs| {
            let selected = watchdog_secs == secs;
            let (st, bd) = pill_button_variant(selected, Some(theme::accent_cool()), cx);
            let label = if secs == 0 {
                "Off".to_owned()
            } else {
                format!("{secs}s")
            };
            Button::new(("dash-sys-wd", secs as usize))
                .compact()
                .xsmall()
                .custom(st)
                .border_1()
                .border_color(bd)
                .label(SharedString::from(label))
                .disabled(config.is_none())
                .on_click(cx.listener(move |this, _ev, window, cx| {
                    on_set_watchdog_interval(this, secs, window, cx);
                }))
        })
        .collect();

    let delta_chips: Vec<_> = [2u8, 5, 10]
        .into_iter()
        .map(|delta| {
            let selected = ddcci_delta == delta;
            let (st, bd) = pill_button_variant(selected, Some(theme::accent_cool()), cx);
            Button::new(("dash-sys-delta", usize::from(delta)))
                .compact()
                .xsmall()
                .custom(st)
                .border_1()
                .border_color(bd)
                .label(format!("{delta}%"))
                .disabled(config.is_none() || !ddcci_enabled)
                .on_click(cx.listener(move |this, _ev, window, cx| {
                    on_set_ddcci_delta(this, delta, window, cx);
                }))
        })
        .collect();

    let interval_chips: Vec<_> = [60u64, 120, 300]
        .into_iter()
        .map(|secs| {
            let selected = ddcci_interval == secs;
            let (st, bd) = pill_button_variant(selected, Some(theme::accent_cool()), cx);
            Button::new(("dash-sys-ddcci-int", secs as usize))
                .compact()
                .xsmall()
                .custom(st)
                .border_1()
                .border_color(bd)
                .label(format!("{secs}s"))
                .disabled(config.is_none() || !ddcci_enabled)
                .on_click(cx.listener(move |this, _ev, window, cx| {
                    on_set_ddcci_interval(this, secs, window, cx);
                }))
        })
        .collect();

    // Brightness OSD style (#78): Toast (text for every hotkey outcome)
    // vs Slider (slider overlay for brightness hotkeys only; temperature,
    // pause, and profile actions keep text toasts). The whole style row
    // is inert while the hotkey OSD itself is switched off.
    let osd_style_chips: Vec<_> = [
        (OsdStyle::Toast, "Toast", 0usize),
        (OsdStyle::Slider, "Slider", 1usize),
    ]
    .into_iter()
    .map(|(style, label, idx)| {
        let selected = osd_style == style;
        let (st, bd) = pill_button_variant(selected, Some(theme::accent_cool()), cx);
        Button::new(("dash-sys-osd-style", idx))
            .compact()
            .xsmall()
            .custom(st)
            .border_1()
            .border_color(bd)
            .label(label)
            .disabled(config.is_none() || !show_hotkey_osd)
            .on_click(cx.listener(move |this, _ev, window, cx| {
                on_set_osd_style(this, style, window, cx);
            }))
    })
    .collect();

    // 3. System Diagnostics Card (#48): read-only probe report, rescan via
    // the existing topology refresh, operation-log toggle/copy. Rendering
    // and copying here never issue hardware writes.
    let diagnostics_copy_text = diagnostics_text.clone();
    let operation_log_copy_text = operation_log_text.clone();
    let diagnostics_card = div()
        .p(px(14.0))
        .rounded(px(10.0))
        .bg(theme::bg_card())
        .border_1()
        .border_color(theme::border_hairline())
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(3.0))
                        .child(
                            div()
                                .text_sm()
                                .font_semibold()
                                .text_color(theme::text_primary())
                                .child("System Diagnostics"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme::text_secondary())
                                .child("Read-only probe report (capabilities, Monitor ID, connection, backend). Assembling it makes zero hardware writes."),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            Button::new("dash-diag-fetch")
                                .compact()
                                .xsmall()
                                .custom(reset_style)
                                .border_1()
                                .border_color(reset_border)
                                .label("Fetch diagnostics")
                                .on_click(cx.listener(move |this, _ev, window, cx| {
                                    on_fetch_diagnostics(this, window, cx);
                                })),
                        )
                        .child(
                            Button::new("dash-diag-rescan")
                                .compact()
                                .xsmall()
                                .custom(reset_style)
                                .border_1()
                                .border_color(reset_border)
                                .icon(IconName::RotateCw)
                                .label("Rescan")
                                .on_click(cx.listener(move |this, _ev, window, cx| {
                                    on_rescan_monitors(this, window, cx);
                                })),
                        ),
                ),
        )
        .child(div().h(px(1.0)).w_full().bg(theme::border_hairline()))
        .when(diagnostics_text.is_none(), |this| {
            this.child(
                div()
                    .text_xs()
                    .text_color(theme::text_muted())
                    .child("No diagnostics loaded yet. Fetch diagnostics or Rescan to assemble the read-only probe report."),
            )
        })
        .when_some(diagnostics_text, |this, text| {
            this.child(
                div()
                    .text_xs()
                    .text_color(theme::text_secondary())
                    .child(SharedString::from(text)),
            )
        })
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .text_color(theme::text_primary())
                                .child("Operation log"),
                        )
                        .child(
                            Switch::new("dash-diag-op-log")
                                .checked(operation_log_visible)
                                .with_size(Size::Medium)
                                .color(theme::accent_cool())
                                .on_change(cx.listener(
                                    move |this, checked: &bool, window, cx| {
                                        on_toggle_operation_log(this, *checked, window, cx);
                                    },
                                )),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .when_some(diagnostics_copy_text.clone(), |this, text| {
                            this.child(
                                Button::new("dash-diag-copy")
                                    .compact()
                                    .xsmall()
                                    .custom(reset_style)
                                    .border_1()
                                    .border_color(reset_border)
                                    .label("Copy report")
                                    .on_click(cx.listener(move |this, _ev, window, cx| {
                                        on_copy_diagnostics_text(this, text.clone(), window, cx);
                                    })),
                            )
                        })
                        .when(operation_log_visible, |this| {
                            this.when_some(operation_log_copy_text.clone(), |this, text| {
                                this.child(
                                    Button::new("dash-diag-copy-log")
                                        .compact()
                                        .xsmall()
                                        .custom(reset_style)
                                        .border_1()
                                        .border_color(reset_border)
                                        .label("Copy log")
                                        .on_click(cx.listener(
                                            move |this, _ev, window, cx| {
                                                on_copy_diagnostics_text(
                                                    this,
                                                    text.clone(),
                                                    window,
                                                    cx,
                                                );
                                            },
                                        )),
                                )
                            })
                        }),
                ),
        )
        .when(operation_log_visible, |this| {
            this.when_some(operation_log_text, |this, text| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(theme::text_muted())
                        .child(SharedString::from(if text.is_empty() {
                            "No operations recorded yet.".to_owned()
                        } else {
                            text
                        })),
                )
            })
        });

    div()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .when_some(banner_notice, |this, (msg, is_err)| {
            let accent = if is_err {
                theme::status_alert()
            } else {
                theme::status_green()
            };
            this.child(
                div()
                    .px(px(10.0))
                    .py(px(7.0))
                    .rounded(px(8.0))
                    .bg(theme::bg_card())
                    .border_1()
                    .border_color(accent)
                    .text_xs()
                    .text_color(accent)
                    .child(SharedString::from(msg)),
            )
        })
        // 1. Hotkey Bindings Card
        .child(
            div()
                .p(px(14.0))
                .rounded(px(10.0))
                .bg(theme::bg_card())
                .border_1()
                .border_color(theme::border_hairline())
                .flex()
                .flex_col()
                .gap(px(10.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(10.0))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(3.0))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(8.0))
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_semibold()
                                                .text_color(theme::text_primary())
                                                .child("Global Hotkey Bindings"),
                                        )
                                        .when(conflict_count > 0, |this| {
                                            this.child(
                                                div()
                                                    .px(px(7.0))
                                                    .py(px(2.0))
                                                    .rounded(px(999.0))
                                                    .bg(theme::bg_elevated())
                                                    .border_1()
                                                    .border_color(theme::status_alert())
                                                    .text_size(px(10.0))
                                                    .font_semibold()
                                                    .text_color(theme::status_alert())
                                                    .child(format!(
                                                        "{conflict_count} Conflict{}",
                                                        if conflict_count == 1 { "" } else { "s" }
                                                    )),
                                            )
                                        }),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme::text_secondary())
                                        .child("Click a binding to capture a modifier+key combo (Ctrl, Alt, Shift, Win). Backspace/Delete clears; Esc cancels."),
                                ),
                        )
                        .child(
                            Button::new("dash-hk-reset-defaults")
                                .compact()
                                .xsmall()
                                .custom(reset_style)
                                .border_1()
                                .border_color(reset_border)
                                .icon(IconName::RotateCw)
                                .label("Reset Defaults")
                                .disabled(config.is_none())
                                .on_click(cx.listener(move |this, _ev, window, cx| {
                                    on_reset_hotkeys(this, window, cx);
                                })),
                        ),
                )
                .child(div().h(px(1.0)).w_full().bg(theme::border_hairline()))
                .when(config.is_none(), |this| {
                    this.child(
                        div()
                            .text_xs()
                            .text_color(theme::text_muted())
                            .child("Connecting to daemon to load hotkey bindings..."),
                    )
                })
                .when(config.is_some(), |this| this.children(slot_rows)),
        )
        // 2. System, Startup, Extended Gamma & Display Protection Card
        .child(
            div()
                .p(px(14.0))
                .rounded(px(10.0))
                .bg(theme::bg_card())
                .border_1()
                .border_color(theme::border_hairline())
                .flex()
                .flex_col()
                .gap(px(10.0))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(3.0))
                        .child(
                            div()
                                .text_sm()
                                .font_semibold()
                                .text_color(theme::text_primary())
                                .child("System & Display Protection"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme::text_secondary())
                                .child("Configure Windows startup, fullscreen automation, Extended Gamma Range unlock, and DDC/CI EEPROM Guard policy."),
                        ),
                )
                .child(div().h(px(1.0)).w_full().bg(theme::border_hairline()))
                // Start with Windows
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(10.0))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .child(
                                    div()
                                        .text_xs()
                                        .font_semibold()
                                        .text_color(theme::text_primary())
                                        .child("Start with Windows"),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme::text_muted())
                                        .child("Launches lumos.exe --daemon at sign-in via HKCU Run"),
                                ),
                        )
                        .child(
                            Switch::new("dash-sys-autostart")
                                .checked(autostart)
                                .disabled(config.is_none())
                                .with_size(Size::Medium)
                                .color(theme::accent_cool())
                                .on_change(cx.listener(move |this, checked: &bool, window, cx| {
                                    on_toggle_autostart(this, *checked, window, cx);
                                })),
                        ),
                )
                .child(div().h(px(1.0)).w_full().bg(theme::border_hairline()))
                // Dashboard window position (#80)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(10.0))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .child(
                                    div()
                                        .text_xs()
                                        .font_semibold()
                                        .text_color(theme::text_primary())
                                        .child("Dashboard Position"),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme::text_muted())
                                        .child("Reopens where you left the Dashboard window; reset to centre it again"),
                                ),
                        )
                        .child(
                            Button::new("dash-sys-reset-position")
                                .compact()
                                .small()
                                .custom(reset_style)
                                .border_1()
                                .border_color(reset_border)
                                .label("Reset position")
                                .disabled(config.is_none() || !dashboard_position_saved)
                                .on_click(cx.listener(move |this, _ev, window, cx| {
                                    on_reset_dashboard_position(this, window, cx);
                                })),
                        ),
                )
                .child(div().h(px(1.0)).w_full().bg(theme::border_hairline()))
                // OSD Toast after hotkey actions
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(10.0))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .child(
                                    div()
                                        .text_xs()
                                        .font_semibold()
                                        .text_color(theme::text_primary())
                                        .child("Hotkey OSD Toast"),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme::text_muted())
                                        .child("Briefly show the resulting state on screen after a hotkey action"),
                                ),
                        )
                        .child(
                            Switch::new("dash-sys-hotkey-osd")
                                .checked(show_hotkey_osd)
                                .disabled(config.is_none())
                                .with_size(Size::Medium)
                                .color(theme::accent_cool())
                                .on_change(cx.listener(move |this, checked: &bool, window, cx| {
                                    on_toggle_hotkey_osd(this, *checked, window, cx);
                                })),
                        ),
                )
                .child(div().h(px(1.0)).w_full().bg(theme::border_hairline()))
                // Brightness OSD Style (#78)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(10.0))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .child(
                                    div()
                                        .text_xs()
                                        .font_semibold()
                                        .text_color(theme::text_primary())
                                        .child("Brightness OSD Style"),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme::text_muted())
                                        .child("Slider shows a bar + percent for brightness hotkeys only; other outcomes stay text"),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(4.0))
                                .children(osd_style_chips),
                        ),
                )
                .child(div().h(px(1.0)).w_full().bg(theme::border_hairline()))
                // Pause on Fullscreen
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(10.0))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .child(
                                    div()
                                        .text_xs()
                                        .font_semibold()
                                        .text_color(theme::text_primary())
                                        .child("Pause on Fullscreen Apps"),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme::text_muted())
                                        .child("Automatically pause color shifting when a fullscreen game or video enters foreground"),
                                ),
                        )
                        .child(
                            Switch::new("dash-sys-pause-fullscreen")
                                .checked(pause_fullscreen)
                                .disabled(config.is_none())
                                .with_size(Size::Medium)
                                .color(theme::accent_cool())
                                .on_change(cx.listener(move |this, checked: &bool, window, cx| {
                                    on_toggle_fullscreen(this, *checked, window, cx);
                                })),
                        ),
                )
                .child(div().h(px(1.0)).w_full().bg(theme::border_hairline()))
                // Dim on Pause (#74)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(10.0))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .child(
                                    div()
                                        .text_xs()
                                        .font_semibold()
                                        .text_color(theme::text_primary())
                                        .child("Dim on Pause"),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme::text_muted())
                                        .child("Dip software brightness to 30% for 1.5s when Pause engages, then release to neutral"),
                                ),
                        )
                        .child(
                            Switch::new("dash-sys-dim-on-pause")
                                .checked(dim_on_pause)
                                .disabled(config.is_none())
                                .with_size(Size::Medium)
                                .color(theme::accent_cool())
                                .on_change(cx.listener(move |this, checked: &bool, window, cx| {
                                    on_toggle_dim_on_pause(this, *checked, window, cx);
                                })),
                        ),
                )
                .child(div().h(px(1.0)).w_full().bg(theme::border_hairline()))
                // Idle Dimming (#77)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(10.0))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .child(
                                    div()
                                        .text_xs()
                                        .font_semibold()
                                        .text_color(theme::text_primary())
                                        .child("Idle Dimming"),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme::text_muted())
                                        .child("Dim software brightness after inactivity (blocked in fullscreen); restores on input"),
                                ),
                        )
                        .child(
                            Switch::new("dash-sys-idle-dim")
                                .checked(idle_dim_enabled)
                                .disabled(config.is_none())
                                .with_size(Size::Medium)
                                .color(theme::accent_cool())
                                .on_change(cx.listener(move |this, checked: &bool, window, cx| {
                                    on_toggle_idle_dim(this, *checked, window, cx);
                                })),
                        ),
                )
                .child(div().h(px(1.0)).w_full().bg(theme::border_hairline()))
                // Remote Desktop Auto-Disable (#77)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(10.0))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .child(
                                    div()
                                        .text_xs()
                                        .font_semibold()
                                        .text_color(theme::text_primary())
                                        .child("Disable in Remote Desktop"),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme::text_muted())
                                        .child("Hold neutral colours while connected over Remote Desktop"),
                                ),
                        )
                        .child(
                            Switch::new("dash-sys-disable-in-rdp")
                                .checked(disable_in_rdp)
                                .disabled(config.is_none())
                                .with_size(Size::Medium)
                                .color(theme::accent_cool())
                                .on_change(cx.listener(move |this, checked: &bool, window, cx| {
                                    on_toggle_disable_in_rdp(this, *checked, window, cx);
                                })),
                        ),
                )
                .child(div().h(px(1.0)).w_full().bg(theme::border_hairline()))
                // Restore Gamma on Exit
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(10.0))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .child(
                                    div()
                                        .text_xs()
                                        .font_semibold()
                                        .text_color(theme::text_primary())
                                        .child("Restore Neutral Gamma on Exit"),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme::text_muted())
                                        .child("Reset all managed monitors to 6500K neutral LUTs when the daemon exits"),
                                ),
                        )
                        .child(
                            Switch::new("dash-sys-restore-gamma")
                                .checked(restore_gamma)
                                .disabled(config.is_none())
                                .with_size(Size::Medium)
                                .color(theme::accent_cool())
                                .on_change(cx.listener(move |this, checked: &bool, window, cx| {
                                    on_toggle_restore_gamma(this, *checked, window, cx);
                                })),
                        ),
                )
                .child(div().h(px(1.0)).w_full().bg(theme::border_hairline()))
                // Extended Gamma Range (GdiIcmGammaRange)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(10.0))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .gap(px(2.0))
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_semibold()
                                                .text_color(theme::text_primary())
                                                .child("Extended Gamma Range (GdiIcmGammaRange)"),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(if unlocked {
                                                    theme::status_green()
                                                } else {
                                                    theme::accent_warm()
                                                })
                                                .child(match props.gamma_status {
                                                    GammaRangeStatus::Unlocked => {
                                                        "Unlocked (GdiIcmGammaRange=256)".to_owned()
                                                    }
                                                    _ if unlocked => {
                                                        "Unlocked (daemon active)".to_owned()
                                                    }
                                                    GammaRangeStatus::Locked {
                                                        current_value: Some(v),
                                                    } => format!(
                                                        "Locked (value={v}; < 2700K ramps clamped)"
                                                    ),
                                                    GammaRangeStatus::Locked {
                                                        current_value: None,
                                                    } => "Locked (Windows restricts < 2700K GDI ramps)"
                                                        .to_owned(),
                                                }),
                                        ),
                                )
                                .child(
                                    Button::new("dash-sys-unlock-gamma")
                                        .compact()
                                        .small()
                                        .custom(unlock_style)
                                        .border_1()
                                        .border_color(unlock_border)
                                        .label(if props.uac_in_progress {
                                            "Authorizing..."
                                        } else if unlocked {
                                            "Unlocked"
                                        } else {
                                            "Unlock (UAC)"
                                        })
                                        .disabled(unlocked || props.uac_in_progress)
                                        .on_click(cx.listener(move |this, _ev, window, cx| {
                                            on_unlock_gamma(this, window, cx);
                                        })),
                                ),
                        )
                        .when_some(props.gamma_notice, |this, notice| {
                            this.child(
                                div()
                                    .px(px(8.0))
                                    .py(px(6.0))
                                    .rounded(px(6.0))
                                    .bg(theme::bg_elevated())
                                    .border_1()
                                    .border_color(theme::accent_warm())
                                    .text_xs()
                                    .text_color(theme::text_primary())
                                    .child(SharedString::from(notice.to_owned())),
                            )
                        }),
                )
                .child(div().h(px(1.0)).w_full().bg(theme::border_hairline()))
                // Gamma Watchdog Interval
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(10.0))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .child(
                                    div()
                                        .text_xs()
                                        .font_semibold()
                                        .text_color(theme::text_primary())
                                        .child("Gamma Watchdog Interval"),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme::text_muted())
                                        .child("Periodic check restoring GDI Gamma Ramps if overwritten externally"),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(4.0))
                                .children(watchdog_chips),
                        ),
                )
                .child(div().h(px(1.0)).w_full().bg(theme::border_hairline()))
                // DDC/CI & EEPROM Guard
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(10.0))
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(2.0))
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_semibold()
                                                .text_color(theme::text_primary())
                                                .child("DDC/CI Hardware Brightness & EEPROM Guard"),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(theme::text_muted())
                                                .child(format!(
                                                    "Interactive drag debounce: {slider_debounce}ms • Scheduled writes enforce delta & cooldown thresholds"
                                                )),
                                        ),
                                )
                                .child(
                                    Switch::new("dash-sys-ddcci-enabled")
                                        .checked(ddcci_enabled)
                                        .disabled(config.is_none())
                                        .with_size(Size::Medium)
                                        .color(theme::accent_cool())
                                        .on_change(cx.listener(
                                            move |this, checked: &bool, window, cx| {
                                                on_toggle_ddcci_enabled(this, *checked, window, cx);
                                            },
                                        )),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(12.0))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(6.0))
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(theme::text_secondary())
                                                .child("Min Delta:"),
                                        )
                                        .children(delta_chips),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(6.0))
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(theme::text_secondary())
                                                .child("Min Cooldown:"),
                                        )
                                        .children(interval_chips),
                                ),
                        ),
                )
        // 3. System Diagnostics Card (#48)
        .child(diagnostics_card)
        )
        // 3. Danger Zone Card: reset all settings behind inline two-step confirmation
        .child(
            div()
                .p(px(14.0))
                .rounded(px(10.0))
                .bg(theme::bg_card())
                .border_1()
                .border_color(theme::status_alert())
                .flex()
                .flex_col()
                .gap(px(10.0))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(3.0))
                        .child(
                            div()
                                .text_sm()
                                .font_semibold()
                                .text_color(theme::status_alert())
                                .child("Danger Zone"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme::text_secondary())
                                .child("Reset every setting to factory defaults — custom profiles, App Rules, per-monitor calibration, hotkey bindings, and schedule. This cannot be undone."),
                        ),
                )
                .child(div().h(px(1.0)).w_full().bg(theme::border_hairline()))
                .when(reset_all_armed, |this| {
                    this.child(
                        div()
                            .text_xs()
                            .text_color(theme::status_alert())
                            .child(format!(
                                "Click Confirm Reset within {} seconds to erase all settings. Cancelling or clicking away aborts.",
                                RESET_ALL_CONFIRM_TIMEOUT.as_secs()
                            )),
                    )
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .when(!reset_all_armed, |this| {
                            this.child(
                                Button::new("dash-sys-reset-all")
                                    .compact()
                                    .small()
                                    .custom(danger_style)
                                    .border_1()
                                    .border_color(danger_border)
                                    .icon(IconName::TriangleAlert)
                                    .label("Reset All Settings")
                                    .disabled(config.is_none())
                                    .on_click(cx.listener(move |this, _ev, window, cx| {
                                        on_reset_all(this, window, cx);
                                    })),
                            )
                        })
                        .when(reset_all_armed, |this| {
                            this.child(
                                Button::new("dash-sys-reset-all-confirm")
                                    .compact()
                                    .small()
                                    .custom(danger_style)
                                    .border_1()
                                    .border_color(danger_border)
                                    .icon(IconName::TriangleAlert)
                                    .label("Confirm Reset All")
                                    .disabled(config.is_none())
                                    .on_click(cx.listener(move |this, _ev, window, cx| {
                                        on_reset_all(this, window, cx);
                                    })),
                            )
                            .child(
                                Button::new("dash-sys-reset-all-cancel")
                                    .compact()
                                    .small()
                                    .custom(reset_style)
                                    .border_1()
                                    .border_color(reset_border)
                                    .label("Cancel")
                                    .on_click(cx.listener(move |this, _ev, window, cx| {
                                        on_cancel_reset_all(this, window, cx);
                                    })),
                            )
                        }),
                ),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::gpui::Modifiers;
    use lumos_win32::hotkey::parse_hotkey_binding;

    fn ks(modifiers: Modifiers, key: &str) -> Keystroke {
        Keystroke {
            modifiers,
            key: key.to_owned(),
            key_char: None,
        }
    }

    #[test]
    fn captures_modifier_plus_key_combinations_across_all_modifiers() {
        let cases = [
            (
                Modifiers {
                    control: true,
                    alt: true,
                    ..Modifiers::none()
                },
                "p",
                "Ctrl+Alt+P",
            ),
            (
                Modifiers {
                    alt: true,
                    platform: true,
                    ..Modifiers::none()
                },
                "up",
                "Alt+Win+Up",
            ),
            (
                Modifiers {
                    control: true,
                    shift: true,
                    ..Modifiers::none()
                },
                "f12",
                "Ctrl+Shift+F12",
            ),
            (
                Modifiers {
                    control: true,
                    alt: true,
                    shift: true,
                    platform: true,
                    ..Modifiers::none()
                },
                "space",
                "Ctrl+Alt+Shift+Win+Space",
            ),
        ];

        for (mods, key, expected) in cases {
            let outcome = capture_hotkey_keystroke(&ks(mods, key));
            assert_eq!(outcome, HotkeyCaptureOutcome::Captured(expected.to_owned()));
            assert!(
                parse_hotkey_binding(expected).is_ok(),
                "captured '{expected}' must parse via lumos_win32"
            );
        }
    }

    #[test]
    fn normalizes_windows_shift_digit_and_oem_quirk() {
        let ctrl = Modifiers::control();
        let ctrl_alt = Modifiers {
            control: true,
            alt: true,
            ..Modifiers::none()
        };
        let alt = Modifiers::alt();

        let cases = [
            (ctrl, "!", "Ctrl+Shift+1"),
            (Modifiers::none(), "@", "Shift+2"),
            (ctrl_alt, "+", "Ctrl+Alt+Shift+="),
            (alt, "?", "Alt+Shift+/"),
            (ctrl, "~", "Ctrl+Shift+`"),
            (ctrl, "back", "Ctrl+BrowserBack"),
            (ctrl, "forward", "Ctrl+BrowserForward"),
            (ctrl, "menu", "Ctrl+ContextMenu"),
        ];

        for (mods, key, expected) in cases {
            let outcome = capture_hotkey_keystroke(&ks(mods, key));
            assert_eq!(outcome, HotkeyCaptureOutcome::Captured(expected.to_owned()));
            assert!(
                parse_hotkey_binding(expected).is_ok(),
                "normalized '{expected}' must parse cleanly via HotKey::from_str"
            );
        }
    }

    #[test]
    fn rejects_bare_single_keys_without_modifiers_and_ignores_modifier_only() {
        for mod_key in ["shift", "control", "alt", "platform", "function", ""] {
            assert_eq!(
                capture_hotkey_keystroke(&ks(Modifiers::none(), mod_key)),
                HotkeyCaptureOutcome::IgnoreModifierOnly
            );
        }

        let mut state = HotkeysTabState::new();
        state.begin_capture(HotkeySlot::TogglePause);
        for bare in ["p", "f5", "up", "space", "enter", "tab"] {
            let res = state.handle_keystroke(&ks(Modifiers::none(), bare));
            assert_eq!(res, HotkeysTabKeyResult::ConsumedNoPatch);
            assert!(
                state.is_capturing(),
                "bare '{bare}' must keep capture active"
            );
            assert_eq!(state.capturing_slot(), Some(HotkeySlot::TogglePause));
            let hint = state
                .capture_hint()
                .expect("expected inline rejection hint");
            assert!(hint.1, "rejection hint should be marked as error");
            assert!(
                hint.0.to_ascii_lowercase().contains("modifier"),
                "hint should explain modifier requirement: {}",
                hint.0
            );
        }
    }

    #[test]
    fn cancels_on_escape_and_clears_on_backspace_or_delete() {
        let mut state = HotkeysTabState::new();

        // Bare Esc cancels without producing a patch.
        state.begin_capture(HotkeySlot::TempWarmer);
        assert_eq!(
            state.handle_keystroke(&ks(Modifiers::none(), "escape")),
            HotkeysTabKeyResult::ConsumedNoPatch
        );
        assert!(!state.is_capturing());
        assert_eq!(state.capture_hint(), None);

        let ctrl_alt = Modifiers {
            control: true,
            alt: true,
            ..Modifiers::none()
        };

        // Modified Esc is captured rather than canceling.
        state.begin_capture(HotkeySlot::TempWarmer);
        assert_eq!(
            state.handle_keystroke(&ks(ctrl_alt, "escape")),
            HotkeysTabKeyResult::ApplyBinding {
                slot: HotkeySlot::TempWarmer,
                binding: "Ctrl+Alt+Escape".to_owned(),
                patch: HotkeySlot::TempWarmer.build_patch("Ctrl+Alt+Escape"),
            }
        );
        assert!(!state.is_capturing());

        // Bare Backspace clears to "".
        state.begin_capture(HotkeySlot::BrightnessUp);
        assert_eq!(
            state.handle_keystroke(&ks(Modifiers::none(), "backspace")),
            HotkeysTabKeyResult::ApplyBinding {
                slot: HotkeySlot::BrightnessUp,
                binding: String::new(),
                patch: HotkeySlot::BrightnessUp.build_patch(""),
            }
        );
        assert!(!state.is_capturing());

        // Bare Delete clears to "".
        state.begin_capture(HotkeySlot::BrightnessDown);
        assert_eq!(
            state.handle_keystroke(&ks(Modifiers::none(), "delete")),
            HotkeysTabKeyResult::ApplyBinding {
                slot: HotkeySlot::BrightnessDown,
                binding: String::new(),
                patch: HotkeySlot::BrightnessDown.build_patch(""),
            }
        );
        assert!(!state.is_capturing());

        // Modified Backspace captures as shortcut rather than clearing.
        state.begin_capture(HotkeySlot::TogglePause);
        assert_eq!(
            state.handle_keystroke(&ks(ctrl_alt, "backspace")),
            HotkeysTabKeyResult::ApplyBinding {
                slot: HotkeySlot::TogglePause,
                binding: "Ctrl+Alt+Backspace".to_owned(),
                patch: HotkeySlot::TogglePause.build_patch("Ctrl+Alt+Backspace"),
            }
        );
    }

    #[test]
    fn all_eleven_slots_build_patches_and_update_config_cleanly() {
        let mut cfg = HotkeysConfig::default();
        let expected_keys = [
            "toggle_pause",
            "temp_warmer",
            "temp_cooler",
            "brightness_up",
            "brightness_down",
            "toggle_window",
            "reset_offset",
            "quick_profile_cycle",
            "activate_profile",
            "turn_off_displays",
            "toggle_grayscale",
        ];
        assert_eq!(HotkeySlot::ALL.len(), 11);

        for (slot, key) in HotkeySlot::ALL.into_iter().zip(expected_keys) {
            assert_eq!(slot.config_key(), key);
            slot.set_in(&mut cfg, "Ctrl+Shift+F9".to_owned());
            assert_eq!(slot.binding_in(&cfg), "Ctrl+Shift+F9");
            assert_eq!(slot.build_patch(""), json!({ "hotkeys": { key: "" } }));
        }

        let reset = HotkeySlot::build_reset_defaults_patch();
        assert_eq!(reset["hotkeys"]["toggle_pause"], "Ctrl+Alt+P");
        assert_eq!(reset["hotkeys"]["brightness_down"], "Ctrl+Alt+Left");
    }

    #[test]
    fn reset_all_two_step_confirm_arms_then_executes_within_timeout() {
        let mut state = HotkeysTabState::new();
        let t0 = Instant::now();

        assert!(!state.is_reset_all_armed(t0));
        assert_eq!(state.click_reset_all(t0), ResetAllClickOutcome::Armed);
        assert!(state.is_reset_all_armed(t0));
        assert!(state.is_reset_all_armed(t0 + RESET_ALL_CONFIRM_TIMEOUT - Duration::from_secs(1)));

        let execute_at = t0 + Duration::from_secs(2);
        assert_eq!(
            state.click_reset_all(execute_at),
            ResetAllClickOutcome::Execute
        );
        assert!(!state.is_reset_all_armed(execute_at));
    }

    #[test]
    fn reset_all_click_after_timeout_rearms_instead_of_executing() {
        let mut state = HotkeysTabState::new();
        let t0 = Instant::now();

        assert_eq!(state.click_reset_all(t0), ResetAllClickOutcome::Armed);
        assert!(!state.is_reset_all_armed(t0 + RESET_ALL_CONFIRM_TIMEOUT));

        let late = t0 + RESET_ALL_CONFIRM_TIMEOUT + Duration::from_secs(1);
        assert_eq!(state.click_reset_all(late), ResetAllClickOutcome::Armed);
        assert!(state.is_reset_all_armed(late));
        assert_eq!(
            state.click_reset_all(late + Duration::from_secs(1)),
            ResetAllClickOutcome::Execute
        );
    }

    #[test]
    fn reset_all_disarm_prevents_execution_and_stale_timer_cannot_disarm_new_arm() {
        let mut state = HotkeysTabState::new();
        let t0 = Instant::now();

        // Blur/cancel disarm: the next click must arm afresh, never execute.
        assert_eq!(state.click_reset_all(t0), ResetAllClickOutcome::Armed);
        assert!(state.disarm_reset_all());
        assert!(!state.is_reset_all_armed(t0));
        assert!(!state.disarm_reset_all());
        assert_eq!(state.click_reset_all(t0), ResetAllClickOutcome::Armed);

        // A timer captured for an earlier arm must not disarm a later arm.
        let stale_generation = state.reset_all_generation() - 1;
        assert!(!state.disarm_reset_all_if_generation(stale_generation));
        assert!(state.is_reset_all_armed(t0));
        let generation = state.reset_all_generation();
        assert!(state.disarm_reset_all_if_generation(generation));
        assert!(!state.is_reset_all_armed(t0));
    }

    #[test]
    fn system_patch_builders_produce_valid_merge_patches() {
        assert_eq!(
            build_restore_gamma_on_exit_patch(false),
            json!({ "general": { "restore_gamma_on_exit": false } })
        );
        assert_eq!(
            build_gamma_watchdog_interval_patch(10),
            json!({ "general": { "gamma_watchdog_interval_secs": 10 } })
        );
        assert_eq!(
            build_ddcci_enabled_patch(false),
            json!({ "ddcci": { "enabled": false } })
        );
        assert_eq!(
            build_ddcci_eeprom_delta_patch(1),
            json!({ "ddcci": { "eeprom_min_delta_percent": 2 } })
        );
        assert_eq!(
            build_ddcci_eeprom_interval_patch(15),
            json!({ "ddcci": { "eeprom_min_interval_secs": 60 } })
        );
    }

    #[test]
    fn operation_log_toggle_only_changes_visibility_not_report_text() {
        use lumos_core::ipc::{ColorBackendKind, DiagnosticsReport, MonitorDiagnostics};

        let mut state = HotkeysTabState::new();
        assert!(!state.operation_log_visible());
        state.set_operation_log_visible(true);
        assert!(state.operation_log_visible());
        state.toggle_operation_log();
        assert!(!state.operation_log_visible());
        state.toggle_operation_log();
        assert!(state.operation_log_visible());

        let report = DiagnosticsReport {
            monitors: vec![MonitorDiagnostics {
                monitor_id: "DEL_41A2_SN123".to_owned(),
                friendly_name: "Dell U2723QE".to_owned(),
                connection_type: Some("HDMI".to_owned()),
                capabilities_string: Some("vcp(10 16(0 255))".to_owned()),
                ddc_capabilities: None,
                active_backend: ColorBackendKind::Gdi,
                als_active: false,
                als_mapped_percent: None,
            }],
            operation_log: vec![
                "2026-12-09T00:00:00Z get_diagnostics".to_owned(),
                "2026-12-09T00:01:00Z rescan".to_owned(),
            ],
            als: None,
        };
        // Toggling visibility must never mutate the copyable log text.
        assert_eq!(
            report.operation_log_text(),
            "2026-12-09T00:00:00Z get_diagnostics\n2026-12-09T00:01:00Z rescan"
        );
        assert!(report.render_text().contains("vcp(10 16(0 255))"));
        assert!(report.render_text().contains("DEL_41A2_SN123"));
    }

    #[test]
    fn slot_error_reads_live_daemon_hotkey_diagnostics_and_clears_when_resolved() {
        let mut errors = BTreeMap::new();
        errors.insert(
            "toggle_pause".to_owned(),
            "Shortcut 'Ctrl+Alt+P' is already claimed by another application".to_owned(),
        );
        let mut status = DaemonStatus {
            version: "0.1.0".to_owned(),
            active_source: lumos_core::state::OverrideSource::Scheduled,
            solar_phase: lumos_core::schedule::SolarPhase::Day,
            next_event: None,
            pause_remaining_secs: None,
            timed_profile_name: None,
            timed_profile_remaining_secs: None,
            extended_gamma_unlocked: false,
            hdr_profiles_installed: false,
            hotkey_errors: errors,
            has_manual_offset: false,
            schedule_preview_active: false,
            grayscale_enabled: false,
            smart_lighting: lumos_core::ipc::SmartLightingStatus::default(),
            als: Default::default(),
            monitors: Vec::new(),
        };

        assert!(slot_error(Some(&status), HotkeySlot::TogglePause).is_some());
        assert_eq!(slot_error(Some(&status), HotkeySlot::TempWarmer), None);
        assert_eq!(slot_error(None, HotkeySlot::TogglePause), None);

        status
            .hotkey_errors
            .remove(HotkeySlot::TogglePause.config_key());
        assert_eq!(slot_error(Some(&status), HotkeySlot::TogglePause), None);
    }
}
