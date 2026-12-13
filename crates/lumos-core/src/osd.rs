//! OSD Toast outcome model and text formatting.
//!
//! The coordinator decides *whether* a hotkey action changed visible
//! output and builds an [`HotkeyOsdOutcome`]; this module owns the exact
//! result text so every surface renders it identically.

/// Resulting visible state after a hotkey action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyOsdOutcome {
    /// Pause is now active.
    Paused,
    /// Pause was cleared, resumes at `kelvin`.
    Resumed { kelvin: u32 },
    /// Color Temperature stepped to `kelvin`.
    Temperature { kelvin: u32 },
    /// Brightness stepped to `percent` (hardware or software path).
    Brightness { percent: u8 },
    /// Manual temperature/brightness offset was reset.
    ResetOffset,
    /// Grayscale mode toggled (#73).
    Grayscale { enabled: bool },
}

/// Formats the OSD Toast text for a hotkey outcome.
#[must_use]
pub fn format_hotkey_osd_text(outcome: HotkeyOsdOutcome) -> String {
    match outcome {
        HotkeyOsdOutcome::Paused => "Paused".to_string(),
        HotkeyOsdOutcome::Resumed { kelvin } => format!("Resumed • {kelvin}K"),
        HotkeyOsdOutcome::Temperature { kelvin } => format!("{kelvin}K"),
        HotkeyOsdOutcome::Brightness { percent } => format!("{}%", percent.min(100)),
        HotkeyOsdOutcome::ResetOffset => "Manual offset reset".to_string(),
        HotkeyOsdOutcome::Grayscale { enabled } => {
            if enabled {
                "Grayscale on".to_string()
            } else {
                "Grayscale off".to_string()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osd_text_matches_resulting_state() {
        assert_eq!(format_hotkey_osd_text(HotkeyOsdOutcome::Paused), "Paused");
        assert_eq!(
            format_hotkey_osd_text(HotkeyOsdOutcome::Resumed { kelvin: 3200 }),
            "Resumed • 3200K"
        );
        assert_eq!(
            format_hotkey_osd_text(HotkeyOsdOutcome::Temperature { kelvin: 3400 }),
            "3400K"
        );
        assert_eq!(
            format_hotkey_osd_text(HotkeyOsdOutcome::Brightness { percent: 60 }),
            "60%"
        );
        assert_eq!(
            format_hotkey_osd_text(HotkeyOsdOutcome::Brightness { percent: 250 }),
            "100%"
        );
        assert_eq!(
            format_hotkey_osd_text(HotkeyOsdOutcome::ResetOffset),
            "Manual offset reset"
        );
        assert_eq!(
            format_hotkey_osd_text(HotkeyOsdOutcome::Grayscale { enabled: true }),
            "Grayscale on"
        );
        assert_eq!(
            format_hotkey_osd_text(HotkeyOsdOutcome::Grayscale { enabled: false }),
            "Grayscale off"
        );
    }
}
