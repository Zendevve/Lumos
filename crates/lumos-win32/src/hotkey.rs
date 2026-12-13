//! Global keyboard shortcuts via `global-hotkey` (`HotkeysConfig`).

use std::collections::{BTreeMap, HashMap};
use std::str::FromStr;

use global_hotkey::hotkey::HotKey;
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use lumos_core::config::HotkeysConfig;
use tracing::{debug, warn};

use crate::Win32Error;

/// Logical global hotkey actions mapped from [`HotkeysConfig`].
///
/// Parameterization note: [`Self::ActivateProfile`] is deliberately a
/// `Copy` marker — the profile name lives only in
/// [`HotkeysConfig::activate_profile_name`] and is resolved by the daemon
/// from its live config at dispatch time, keeping the `Copy` enum and the
/// `HashMap<u32, HotkeyAction>` registration map intact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HotkeyAction {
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

impl HotkeyAction {
    /// Canonical list of all hotkey slots in configuration order.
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

    /// Corresponding field name on [`HotkeysConfig`] and key in `DaemonStatus.hotkey_errors`.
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

    /// Resolves a [`HotkeysConfig`] field name back into [`HotkeyAction`].
    #[must_use]
    pub fn from_config_key(key: &str) -> Option<Self> {
        match key {
            "toggle_pause" => Some(Self::TogglePause),
            "temp_warmer" => Some(Self::TempWarmer),
            "temp_cooler" => Some(Self::TempCooler),
            "brightness_up" => Some(Self::BrightnessUp),
            "brightness_down" => Some(Self::BrightnessDown),
            "toggle_window" => Some(Self::ToggleWindow),
            "reset_offset" => Some(Self::ResetOffset),
            "quick_profile_cycle" => Some(Self::QuickProfileCycle),
            "activate_profile" => Some(Self::ActivateProfile),
            "turn_off_displays" => Some(Self::TurnOffDisplays),
            "toggle_grayscale" => Some(Self::ToggleGrayscale),
            _ => None,
        }
    }

    /// Borrows the raw configured shortcut string for this action from `cfg`.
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
}

/// Normalizes user-friendly modifier aliases (e.g. `Win` -> `Meta`) before parsing with `global-hotkey`.
pub fn normalize_hotkey_string(raw: &str) -> String {
    raw.split('+')
        .map(|tok| {
            let trimmed = tok.trim();
            if trimmed.eq_ignore_ascii_case("win") || trimmed.eq_ignore_ascii_case("windows") {
                "Meta"
            } else {
                trimmed
            }
        })
        .collect::<Vec<_>>()
        .join("+")
}

/// Modifier tokens a [`HotkeyAction`] binding must contain (matched case-insensitively).
const HOTKEY_MODIFIER_TOKENS: [&str; 7] =
    ["ctrl", "control", "alt", "shift", "meta", "win", "windows"];

/// Parses a single configured shortcut string after normalizing modifier aliases.
///
/// Bare single keys (e.g. `F5`) are rejected here, not only in UI capture, so
/// CLI/config patch paths cannot register modifier-less global hotkeys. Callers
/// keep handling the empty-string unbind case before invoking this parser.
pub fn parse_hotkey_binding(raw: &str) -> Result<HotKey, String> {
    let tokens: Vec<&str> = raw
        .split('+')
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .collect();
    let is_modifier = |tok: &str| {
        HOTKEY_MODIFIER_TOKENS
            .iter()
            .any(|m| m.eq_ignore_ascii_case(tok))
    };
    if !tokens.iter().any(|t| is_modifier(t)) {
        return Err(format!(
            "invalid hotkey '{raw}': requires a modifier (e.g. Ctrl+Alt+P)"
        ));
    }
    if !tokens.iter().any(|t| !is_modifier(t)) {
        return Err(format!(
            "invalid hotkey '{raw}': requires a modifier and a key (e.g. Ctrl+Alt+P)"
        ));
    }
    let normalized = normalize_hotkey_string(raw);
    HotKey::from_str(&normalized).map_err(|e| format!("invalid hotkey '{raw}': {e}"))
}

/// Parses all configured non-empty hotkey bindings from [`HotkeysConfig`].
pub fn parse_hotkeys_config(cfg: &HotkeysConfig) -> Vec<(HotkeyAction, Result<HotKey, String>)> {
    HotkeyAction::ALL
        .into_iter()
        .filter_map(|action| {
            let text = action.binding_in(cfg);
            if text.trim().is_empty() {
                None
            } else {
                Some((action, parse_hotkey_binding(text)))
            }
        })
        .collect()
}

/// Builds per-slot diagnostics when `GlobalHotKeyManager` itself could not be created.
pub fn hotkey_manager_unavailable_errors(
    cfg: &HotkeysConfig,
    reason: &str,
) -> BTreeMap<String, String> {
    let mut errors = BTreeMap::new();
    for action in HotkeyAction::ALL {
        let raw = action.binding_in(cfg).trim();
        if raw.is_empty() {
            continue;
        }
        let msg = match parse_hotkey_binding(raw) {
            Ok(_) => format!("global hotkey manager unavailable: {reason}"),
            Err(parse_err) => parse_err,
        };
        errors.insert(action.config_key().to_string(), msg);
    }
    errors
}

/// Thread-bound global hotkey manager owning `GlobalHotKeyManager` on the Win32 message-pump thread.
pub struct LumosHotkeys {
    manager: GlobalHotKeyManager,
    registered: Vec<(HotkeyAction, HotKey)>,
    id_to_action: HashMap<u32, HotkeyAction>,
}

impl LumosHotkeys {
    /// Creates the hotkey manager on the current thread and registers bindings from `cfg`,
    /// returning per-action parse or registration errors keyed by [`HotkeyAction::config_key`].
    pub fn new(cfg: &HotkeysConfig) -> Result<(Self, BTreeMap<String, String>), Win32Error> {
        let manager = GlobalHotKeyManager::new().map_err(|e| {
            Win32Error::Platform(format!("failed to create GlobalHotKeyManager: {e}"))
        })?;
        let mut this = Self {
            manager,
            registered: Vec::new(),
            id_to_action: HashMap::new(),
        };
        let errors = this.apply_config(cfg);
        Ok((this, errors))
    }

    /// Unregisters existing hotkeys and registers the updated [`HotkeysConfig`] bindings.
    /// Individual parse or conflict errors are logged via `tracing::warn!` and returned
    /// keyed by [`HotkeyAction::config_key`] without aborting other valid bindings.
    pub fn apply_config(&mut self, cfg: &HotkeysConfig) -> BTreeMap<String, String> {
        for (_, hk) in self.registered.drain(..) {
            if let Err(err) = self.manager.unregister(hk) {
                debug!(hotkey_id = hk.id(), error = %err, "Failed to unregister previous hotkey");
            }
        }
        self.id_to_action.clear();

        let mut errors = BTreeMap::new();
        for action in HotkeyAction::ALL {
            let raw = action.binding_in(cfg).trim();
            if raw.is_empty() {
                continue;
            }
            match parse_hotkey_binding(raw) {
                Ok(hk) => {
                    if let Some(existing) = self.id_to_action.get(&hk.id()) {
                        let msg = format!(
                            "Shortcut '{raw}' conflicts with '{}'",
                            existing.config_key()
                        );
                        warn!(?action, conflicting = ?existing, hotkey = %hk, "{msg}");
                        errors.insert(action.config_key().to_string(), msg);
                        continue;
                    }
                    match self.manager.register(hk) {
                        Ok(()) => {
                            debug!(?action, hotkey = %hk, id = hk.id(), "Registered global hotkey");
                            self.id_to_action.insert(hk.id(), action);
                            self.registered.push((action, hk));
                        }
                        Err(err) => {
                            let msg = match &err {
                                global_hotkey::Error::AlreadyRegistered(_) => format!(
                                    "Shortcut '{raw}' is already claimed by another application ({err})"
                                ),
                                _ => format!("Could not register shortcut '{raw}': {err}"),
                            };
                            warn!(
                                ?action,
                                hotkey = %hk,
                                error = %err,
                                "Could not register global hotkey"
                            );
                            errors.insert(action.config_key().to_string(), msg);
                        }
                    }
                }
                Err(err) => {
                    warn!(?action, error = %err, "Skipping invalid global hotkey configuration");
                    errors.insert(action.config_key().to_string(), err);
                }
            }
        }
        errors
    }

    /// Returns `true` if `action` is currently registered with the OS hotkey manager.
    #[must_use]
    pub fn is_action_registered(&self, action: HotkeyAction) -> bool {
        self.registered.iter().any(|(a, _)| *a == action)
    }

    /// Drains pending `GlobalHotKeyEvent` items, emitting [`HotkeyAction`] on key press.
    pub fn drain_events(&self) -> Vec<HotkeyAction> {
        let mut out = Vec::new();
        while let Ok(evt) = GlobalHotKeyEvent::receiver().try_recv() {
            if evt.state == HotKeyState::Pressed
                && let Some(&action) = self.id_to_action.get(&evt.id)
            {
                out.push(action);
            }
        }
        out
    }
}

impl Drop for LumosHotkeys {
    fn drop(&mut self) {
        for (_, hk) in self.registered.drain(..) {
            let _ = self.manager.unregister(hk);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_hotkeys_config_parses_cleanly_with_unique_ids() {
        let cfg = HotkeysConfig::default();
        let parsed = parse_hotkeys_config(&cfg);
        assert_eq!(parsed.len(), 5);

        let mut ids = std::collections::HashSet::new();
        for (action, res) in parsed {
            let hk = res.unwrap_or_else(|e| panic!("default hotkey {action:?} failed: {e}"));
            assert!(ids.insert(hk.id()), "duplicate hotkey id for {action:?}");
        }
    }

    #[test]
    fn normalizes_win_alias_and_skips_empty_or_invalid_bindings() {
        assert_eq!(normalize_hotkey_string("Win + Alt + P"), "Meta+Alt+P");
        assert!("Meta+Alt+P".parse::<HotKey>().is_ok());

        let cfg = HotkeysConfig {
            toggle_pause: "".to_string(),
            temp_warmer: "NotARealKeyCombo".to_string(),
            temp_cooler: "Win+Alt+Up".to_string(),
            ..HotkeysConfig::default()
        };
        let parsed = parse_hotkeys_config(&cfg);
        assert_eq!(parsed.len(), 4);
        assert!(
            parsed
                .iter()
                .any(|(a, r)| *a == HotkeyAction::TempWarmer && r.is_err())
        );
        assert!(
            parsed
                .iter()
                .any(|(a, r)| *a == HotkeyAction::TempCooler && r.is_ok())
        );
    }

    #[test]
    fn new_actions_have_keys_and_bindings() {
        assert_eq!(HotkeyAction::ALL.len(), 11);
        for action in HotkeyAction::ALL {
            assert_eq!(
                HotkeyAction::from_config_key(action.config_key()),
                Some(action)
            );
        }
        let cfg = HotkeysConfig {
            toggle_window: "Ctrl+Alt+Space".to_string(),
            reset_offset: "Ctrl+Alt+0".to_string(),
            quick_profile_cycle: "Ctrl+Alt+C".to_string(),
            activate_profile: "Ctrl+Alt+1".to_string(),
            activate_profile_name: "reading".to_string(),
            turn_off_displays: "Ctrl+Alt+O".to_string(),
            toggle_grayscale: "Ctrl+Alt+G".to_string(),
            ..HotkeysConfig::default()
        };
        assert_eq!(
            HotkeyAction::ToggleWindow.binding_in(&cfg),
            "Ctrl+Alt+Space"
        );
        assert_eq!(HotkeyAction::ResetOffset.binding_in(&cfg), "Ctrl+Alt+0");
        assert_eq!(
            HotkeyAction::QuickProfileCycle.binding_in(&cfg),
            "Ctrl+Alt+C"
        );
        assert_eq!(HotkeyAction::ActivateProfile.binding_in(&cfg), "Ctrl+Alt+1");
        assert_eq!(HotkeyAction::TurnOffDisplays.binding_in(&cfg), "Ctrl+Alt+O");
        assert_eq!(HotkeyAction::ToggleGrayscale.binding_in(&cfg), "Ctrl+Alt+G");
        assert_eq!(
            HotkeyAction::from_config_key("toggle_grayscale"),
            Some(HotkeyAction::ToggleGrayscale)
        );
        // Default-unbound (#73): empty in the default config.
        assert_eq!(
            HotkeyAction::ToggleGrayscale.binding_in(&HotkeysConfig::default()),
            ""
        );
        assert_eq!(
            HotkeyAction::from_config_key("turn_off_displays"),
            Some(HotkeyAction::TurnOffDisplays)
        );
    }

    #[test]
    fn hotkey_surface_has_no_input_source_or_color_preset_action() {
        // #66: input-source switching (and colour presets) are explicit
        // Displays/CLI verbs only — deliberately no hotkey binding, so
        // neither the registry keys nor config lookups may name them.
        for action in HotkeyAction::ALL {
            let key = action.config_key();
            assert!(
                !key.contains("input") && !key.contains("preset"),
                "hotkey surface must not offer an input/preset action, got {key}"
            );
        }
        assert_eq!(HotkeyAction::from_config_key("input_source"), None);
        assert_eq!(HotkeyAction::from_config_key("set_input"), None);
        assert_eq!(HotkeyAction::from_config_key("color_preset"), None);
        assert_eq!(HotkeyAction::from_config_key("colour_preset"), None);
    }

    #[test]
    fn parse_hotkey_binding_rejects_bare_keys_without_modifier() {
        for bare in ["F5", "Ctrl", "P", "f5"] {
            let err = match parse_hotkey_binding(bare) {
                Ok(hk) => panic!("bare binding '{bare}' must be rejected, parsed as {hk}"),
                Err(e) => e,
            };
            assert!(
                err.contains("requires a modifier"),
                "bare binding '{bare}' error must mention modifier requirement, got: {err}"
            );
        }
        for combo in [
            "Ctrl+F5",
            "Win+L",
            "Alt+F4",
            "Shift+F5",
            "Meta+P",
            "Control+P",
        ] {
            assert!(
                parse_hotkey_binding(combo).is_ok(),
                "modifier combo '{combo}' must parse"
            );
        }
    }

    #[test]
    fn apply_config_reports_parse_duplicate_and_os_conflict_errors_without_breaking_valid_bindings()
    {
        let external_mgr = GlobalHotKeyManager::new().expect("external GlobalHotKeyManager");
        let conflict_hk: HotKey = "Ctrl+Alt+Shift+F19".parse().expect("parse conflict key");
        external_mgr
            .register(conflict_hk)
            .expect("claim external conflict key");

        let cfg = HotkeysConfig {
            toggle_pause: "Ctrl+Alt+Shift+F18".to_string(),
            temp_warmer: "NotARealKeyCombo".to_string(),
            temp_cooler: "Ctrl+Alt+Shift+F19".to_string(),
            brightness_up: "Ctrl+Alt+Shift+F18".to_string(),
            brightness_down: "".to_string(),
            ..HotkeysConfig::default()
        };

        let (mut hotkeys, errors) = LumosHotkeys::new(&cfg).expect("LumosHotkeys::new");
        assert!(!errors.contains_key(HotkeyAction::TogglePause.config_key()));
        assert!(errors.contains_key(HotkeyAction::TempWarmer.config_key()));
        assert!(errors.contains_key(HotkeyAction::TempCooler.config_key()));
        assert!(errors.contains_key(HotkeyAction::BrightnessUp.config_key()));
        assert!(!errors.contains_key(HotkeyAction::BrightnessDown.config_key()));
        assert!(hotkeys.is_action_registered(HotkeyAction::TogglePause));
        assert!(!hotkeys.is_action_registered(HotkeyAction::TempWarmer));
        assert!(!hotkeys.is_action_registered(HotkeyAction::TempCooler));
        assert!(!hotkeys.is_action_registered(HotkeyAction::BrightnessUp));
        assert!(!hotkeys.is_action_registered(HotkeyAction::BrightnessDown));

        external_mgr
            .unregister(conflict_hk)
            .expect("release external conflict key");

        let clean_cfg = HotkeysConfig {
            toggle_pause: "Ctrl+Alt+Shift+F18".to_string(),
            temp_warmer: "".to_string(),
            temp_cooler: "Ctrl+Alt+Shift+F19".to_string(),
            brightness_up: "Ctrl+Alt+Shift+F20".to_string(),
            brightness_down: "".to_string(),
            ..HotkeysConfig::default()
        };
        let cleared_errors = hotkeys.apply_config(&clean_cfg);
        assert!(
            cleared_errors.is_empty(),
            "expected errors cleared: {cleared_errors:?}"
        );
        assert!(hotkeys.is_action_registered(HotkeyAction::TogglePause));
        assert!(!hotkeys.is_action_registered(HotkeyAction::TempWarmer));
        assert!(hotkeys.is_action_registered(HotkeyAction::TempCooler));
        assert!(hotkeys.is_action_registered(HotkeyAction::BrightnessUp));
    }
}
