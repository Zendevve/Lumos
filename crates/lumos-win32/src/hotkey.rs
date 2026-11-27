//! Global keyboard shortcuts via `global-hotkey` (`HotkeysConfig`).

use std::collections::HashMap;
use std::str::FromStr;

use global_hotkey::hotkey::HotKey;
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use lumos_core::config::HotkeysConfig;
use tracing::{debug, warn};

use crate::Win32Error;

/// Logical global hotkey actions mapped from [`HotkeysConfig`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HotkeyAction {
    TogglePause,
    TempWarmer,
    TempCooler,
    BrightnessUp,
    BrightnessDown,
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

/// Parses all configured hotkey bindings from [`HotkeysConfig`].
pub fn parse_hotkeys_config(cfg: &HotkeysConfig) -> Vec<(HotkeyAction, Result<HotKey, String>)> {
    let entries = [
        (HotkeyAction::TogglePause, cfg.toggle_pause.as_str()),
        (HotkeyAction::TempWarmer, cfg.temp_warmer.as_str()),
        (HotkeyAction::TempCooler, cfg.temp_cooler.as_str()),
        (HotkeyAction::BrightnessUp, cfg.brightness_up.as_str()),
        (HotkeyAction::BrightnessDown, cfg.brightness_down.as_str()),
    ];

    entries
        .into_iter()
        .filter(|(_, text)| !text.trim().is_empty())
        .map(|(action, text)| {
            let normalized = normalize_hotkey_string(text);
            let parsed =
                HotKey::from_str(&normalized).map_err(|e| format!("invalid hotkey '{text}': {e}"));
            (action, parsed)
        })
        .collect()
}

/// Thread-bound global hotkey manager owning `GlobalHotKeyManager` on the Win32 message-pump thread.
pub struct LumosHotkeys {
    manager: GlobalHotKeyManager,
    registered: Vec<(HotkeyAction, HotKey)>,
    id_to_action: HashMap<u32, HotkeyAction>,
}

impl LumosHotkeys {
    /// Creates the hotkey manager on the current thread and registers bindings from `cfg`.
    pub fn new(cfg: &HotkeysConfig) -> Result<Self, Win32Error> {
        let manager = GlobalHotKeyManager::new().map_err(|e| {
            Win32Error::Platform(format!("failed to create GlobalHotKeyManager: {e}"))
        })?;
        let mut this = Self {
            manager,
            registered: Vec::new(),
            id_to_action: HashMap::new(),
        };
        this.apply_config(cfg);
        Ok(this)
    }

    /// Unregisters existing hotkeys and registers the updated [`HotkeysConfig`] bindings.
    /// Individual parse or conflict errors are logged via `tracing::warn!` without failing.
    pub fn apply_config(&mut self, cfg: &HotkeysConfig) {
        for (_, hk) in self.registered.drain(..) {
            if let Err(err) = self.manager.unregister(hk) {
                debug!(hotkey_id = hk.id(), error = %err, "Failed to unregister previous hotkey");
            }
        }
        self.id_to_action.clear();

        for (action, parsed) in parse_hotkeys_config(cfg) {
            match parsed {
                Ok(hk) => match self.manager.register(hk) {
                    Ok(()) => {
                        debug!(?action, hotkey = %hk, id = hk.id(), "Registered global hotkey");
                        self.id_to_action.insert(hk.id(), action);
                        self.registered.push((action, hk));
                    }
                    Err(err) => {
                        warn!(
                            ?action,
                            hotkey = %hk,
                            error = %err,
                            "Could not register global hotkey (may already be claimed by another app)"
                        );
                    }
                },
                Err(err) => {
                    warn!(?action, error = %err, "Skipping invalid global hotkey configuration");
                }
            }
        }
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
}
