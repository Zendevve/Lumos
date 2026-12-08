//! Color Backend selection: the single truth table mapping a Monitor's
//! mode facts and BackendOverride to the active Color Backend Kind.
//!
//! Callers (coordinator, UI, CLI) supply plain facts; this module owns the
//! route decision so each adapter renders or applies the same answer.
//! Which MHC2 profile (bank vs custom) applies stays with the adapters.

use serde::{Deserialize, Serialize};

use crate::config::BackendOverride;
use crate::ipc::ColorBackendKind;

/// Per-channel Hardware RGB Gain capability reported by a Monitor:
/// `Some(raw_max)` when the VCP code exists, `None` when absent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RgbGainCapabilities {
    pub r: Option<u16>,
    pub g: Option<u16>,
    pub b: Option<u16>,
}

impl RgbGainCapabilities {
    #[must_use]
    pub fn any(self) -> bool {
        self.r.is_some() || self.g.is_some() || self.b.is_some()
    }

    /// Raw maximum for a channel index (0=R, 1=G, 2=B).
    #[must_use]
    pub const fn max_for(self, channel: usize) -> Option<u16> {
        match channel {
            0 => self.r,
            1 => self.g,
            _ => self.b,
        }
    }

    /// Converts a percent triple to raw VCP values per channel
    /// (`None` for incapable channels), rounding to nearest.
    #[must_use]
    pub fn percent_to_raw(self, percent: [u8; 3]) -> [Option<u16>; 3] {
        let mut out = [None; 3];
        for (idx, chan) in out.iter_mut().enumerate() {
            if let Some(max) = self.max_for(idx) {
                let raw = (u32::from(percent[idx].min(100)) * u32::from(max) + 50) / 100;
                *chan = Some(raw.min(u32::from(u16::MAX)) as u16);
            }
        }
        out
    }
}

/// Plain facts needed to select a Color Backend for one Monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColorBackendFacts {
    pub hdr_active: bool,
    pub acm_active: bool,
    pub backend_override: BackendOverride,
    /// A usable MHC2 target exists (installed bank or custom profile,
    /// as probed by the calling adapter).
    pub mhc2_available: bool,
    /// The Monitor resolved to MonitorDisabled (per-Monitor disable).
    pub monitor_disabled: bool,
}

impl ColorBackendFacts {
    #[must_use]
    pub fn is_advanced(self) -> bool {
        self.hdr_active || self.acm_active
    }
}

/// The skipped kind for an advanced Monitor with no usable route.
#[must_use]
pub fn skipped_color_backend(hdr_active: bool, acm_active: bool) -> ColorBackendKind {
    if hdr_active {
        ColorBackendKind::SkippedHdr
    } else if acm_active {
        ColorBackendKind::SkippedAcm
    } else {
        ColorBackendKind::None
    }
}

/// Selects the Color Backend Kind for the given facts.
///
/// Probe pattern: pass `mhc2_available = true` to ask "would this Monitor
/// route to MHC2 if a target were installed?" without changing inputs.
#[must_use]
pub fn select_color_backend(facts: ColorBackendFacts) -> ColorBackendKind {
    if facts.monitor_disabled || facts.backend_override == BackendOverride::Disabled {
        return ColorBackendKind::Disabled;
    }
    let advanced = facts.is_advanced();
    let gdi_route = matches!(
        facts.backend_override,
        BackendOverride::Auto | BackendOverride::Gdi
    ) && !advanced;
    if gdi_route {
        return ColorBackendKind::Gdi;
    }
    let mhc2_route = match facts.backend_override {
        BackendOverride::Mhc2 => true,
        BackendOverride::Auto => advanced,
        BackendOverride::Gdi | BackendOverride::Disabled => false,
    };
    if mhc2_route && facts.mhc2_available {
        ColorBackendKind::Mhc2
    } else {
        skipped_color_backend(facts.hdr_active, facts.acm_active)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(
        hdr: bool,
        acm: bool,
        backend_override: BackendOverride,
        mhc2_available: bool,
    ) -> ColorBackendFacts {
        ColorBackendFacts {
            hdr_active: hdr,
            acm_active: acm,
            backend_override,
            mhc2_available,
            monitor_disabled: false,
        }
    }

    #[test]
    fn sdr_auto_and_gdi_route_to_gdi() {
        for backend_override in [BackendOverride::Auto, BackendOverride::Gdi] {
            assert_eq!(
                select_color_backend(facts(false, false, backend_override, false)),
                ColorBackendKind::Gdi
            );
        }
    }

    #[test]
    fn advanced_auto_routes_to_mhc2_only_when_available() {
        assert_eq!(
            select_color_backend(facts(true, false, BackendOverride::Auto, true)),
            ColorBackendKind::Mhc2
        );
        assert_eq!(
            select_color_backend(facts(true, false, BackendOverride::Auto, false)),
            ColorBackendKind::SkippedHdr
        );
        assert_eq!(
            select_color_backend(facts(false, true, BackendOverride::Auto, false)),
            ColorBackendKind::SkippedAcm
        );
    }

    #[test]
    fn gdi_override_on_advanced_is_skipped() {
        assert_eq!(
            select_color_backend(facts(true, false, BackendOverride::Gdi, true)),
            ColorBackendKind::SkippedHdr
        );
    }

    #[test]
    fn mhc2_override_on_sdr_requires_available_target() {
        assert_eq!(
            select_color_backend(facts(false, false, BackendOverride::Mhc2, true)),
            ColorBackendKind::Mhc2
        );
        assert_eq!(
            select_color_backend(facts(false, false, BackendOverride::Mhc2, false)),
            ColorBackendKind::None
        );
    }

    #[test]
    fn percent_to_raw_conversion_rounds_and_skips_absent_channels() {
        let caps = RgbGainCapabilities {
            r: Some(255),
            g: Some(100),
            b: None,
        };
        assert_eq!(
            caps.percent_to_raw([100, 50, 80]),
            [Some(255), Some(50), None]
        );
        assert_eq!(caps.percent_to_raw([0, 0, 0]), [Some(0), Some(0), None]);
        assert!(caps.any());
        assert!(!RgbGainCapabilities::default().any());
    }

    #[test]
    fn disabled_wins_over_every_route() {
        assert_eq!(
            select_color_backend(facts(true, false, BackendOverride::Mhc2, true)),
            ColorBackendKind::Mhc2
        );
        let mut disabled = facts(true, false, BackendOverride::Mhc2, true);
        disabled.monitor_disabled = true;
        assert_eq!(select_color_backend(disabled), ColorBackendKind::Disabled);
        assert_eq!(
            select_color_backend(facts(false, false, BackendOverride::Disabled, true)),
            ColorBackendKind::Disabled
        );
    }
}
