//! Color Backend selection: the single truth table mapping a Monitor's
//! mode facts and BackendOverride to the active Color Backend Kind.
//!
//! Callers (coordinator, UI, CLI) supply plain facts; this module owns the
//! route decision so each adapter renders or applies the same answer.
//! Which MHC2 profile (bank vs custom) applies stays with the adapters.

use serde::{Deserialize, Serialize};

use crate::config::BackendOverride;
use crate::ipc::ColorBackendKind;

/// One Hardware RGB Gain channel (R/G/B in that order everywhere).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RgbChannel {
    Red,
    Green,
    Blue,
}

impl RgbChannel {
    pub const ALL: [Self; 3] = [Self::Red, Self::Green, Self::Blue];

    #[must_use]
    pub const fn index(self) -> usize {
        match self {
            Self::Red => 0,
            Self::Green => 1,
            Self::Blue => 2,
        }
    }

    #[must_use]
    pub const fn from_index(index: usize) -> Option<Self> {
        match index {
            0 => Some(Self::Red),
            1 => Some(Self::Green),
            2 => Some(Self::Blue),
            _ => None,
        }
    }
}

/// Hardware RGB Gain percent per channel (R/G/B), clamped to `0..=100`
/// at construction. Serializes transparently as a `[u8; 3]` array.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RgbGainPercent(pub [u8; 3]);

impl RgbGainPercent {
    /// Neutral gain (no panel change).
    pub const NEUTRAL: Self = Self([100, 100, 100]);

    #[must_use]
    pub fn new(percent: [u8; 3]) -> Self {
        Self(percent.map(|v| v.min(100)))
    }

    #[must_use]
    pub const fn get(&self, channel: RgbChannel) -> u8 {
        self.0[channel.index()]
    }

    pub fn set(&mut self, channel: RgbChannel, value: u8) {
        self.0[channel.index()] = value.min(100);
    }
}

impl Default for RgbGainPercent {
    fn default() -> Self {
        Self::NEUTRAL
    }
}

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

    /// Raw maximum for a channel.
    #[must_use]
    pub const fn max_for(self, channel: RgbChannel) -> Option<u16> {
        match channel {
            RgbChannel::Red => self.r,
            RgbChannel::Green => self.g,
            RgbChannel::Blue => self.b,
        }
    }

    /// Converts a percent triple to raw VCP values per channel
    /// (`None` for incapable channels), rounding to nearest.
    #[must_use]
    pub fn percent_to_raw(self, percent: RgbGainPercent) -> [Option<u16>; 3] {
        let mut out = [None; 3];
        for (idx, chan) in out.iter_mut().enumerate() {
            let channel = RgbChannel::ALL[idx];
            if let Some(max) = self.max_for(channel) {
                let raw = (u32::from(percent.get(channel)) * u32::from(max) + 50) / 100;
                *chan = Some(raw.min(u32::from(u16::MAX)) as u16);
            }
        }
        out
    }
}

/// Inclusive raw `(min, max)` range for a range-style VCP code, as
/// reported in the MCCS capabilities string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VcpRange {
    pub min: u16,
    pub max: u16,
}

impl VcpRange {
    /// Normalizing constructor: `max` is raised to at least `min` so a
    /// malformed reversed range can never invert percent normalization.
    #[must_use]
    pub const fn new(min: u16, max: u16) -> Self {
        Self {
            min,
            max: if max < min { min } else { max },
        }
    }
}

/// Per-code range reported for one range-style VCP code in the generic
/// reported-code list (presence plus its `(min, max)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportedVcpRange {
    pub code: u8,
    pub min: u16,
    pub max: u16,
}

/// DDC/CI capability facts parsed from one Monitor's MCCS capabilities
/// string (#63), additive alongside [`RgbGainCapabilities`]: contrast
/// (VCP `0x12`) presence/range, colour-temperature preset (`0x14`) and
/// input-source (`0x60`) valid values, and the generic list of every
/// reported VCP code with its range. The default (empty) value means
/// "unknown or unsupported" and is safe for every consumer to query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DdcCapabilities {
    /// Contrast (`0x12`) range when the panel reports the code.
    #[serde(default)]
    pub contrast: Option<VcpRange>,
    /// Valid colour-temperature preset values (`0x14`); empty when the
    /// code is absent or the panel reports no value list.
    #[serde(default)]
    pub color_presets: Vec<u8>,
    /// Valid input-source values (`0x60`); empty when the code is absent
    /// or the panel reports no value list.
    #[serde(default)]
    pub input_sources: Vec<u8>,
    /// Every VCP code present in the capabilities string, sorted.
    #[serde(default)]
    pub vcp_codes: Vec<u8>,
    /// `(code, min, max)` for every reported range-style code (all codes
    /// except the value-list codes `0x14`/`0x60`), sorted by code. Bare
    /// codes carry the degraded default range `(0, 100)`.
    #[serde(default)]
    pub vcp_ranges: Vec<ReportedVcpRange>,
}

impl DdcCapabilities {
    /// Whether the panel reported any VCP code at all.
    #[must_use]
    pub fn any(&self) -> bool {
        !self.vcp_codes.is_empty()
    }

    /// Whether `code` appears in the panel's reported VCP code list.
    #[must_use]
    pub fn reports_code(&self, code: u8) -> bool {
        self.vcp_codes.contains(&code)
    }

    /// Reported `(min, max)` for a range-style `code`, when present.
    #[must_use]
    pub fn range_for(&self, code: u8) -> Option<VcpRange> {
        self.vcp_ranges
            .iter()
            .find(|entry| entry.code == code)
            .map(|entry| VcpRange {
                min: entry.min,
                max: entry.max,
            })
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
            caps.percent_to_raw(RgbGainPercent::new([100, 50, 80])),
            [Some(255), Some(50), None]
        );
        assert_eq!(
            caps.percent_to_raw(RgbGainPercent::new([0, 0, 0])),
            [Some(0), Some(0), None]
        );
        assert!(caps.any());
        assert!(!RgbGainCapabilities::default().any());
    }

    #[test]
    fn ddc_capabilities_default_reports_nothing() {
        let caps = DdcCapabilities::default();
        assert!(!caps.any());
        assert!(!caps.reports_code(0x12));
        assert_eq!(caps.range_for(0x12), None);
        assert_eq!(caps.contrast, None);
    }

    #[test]
    fn ddc_capabilities_lookup_finds_reported_codes_and_ranges() {
        let caps = DdcCapabilities {
            contrast: Some(VcpRange::new(0, 100)),
            color_presets: vec![1, 3, 5],
            input_sources: vec![0x11, 0x12],
            vcp_codes: vec![0x10, 0x12, 0x14, 0x60],
            vcp_ranges: vec![
                ReportedVcpRange {
                    code: 0x10,
                    min: 0,
                    max: 100,
                },
                ReportedVcpRange {
                    code: 0x12,
                    min: 0,
                    max: 100,
                },
            ],
        };
        assert!(caps.any());
        assert!(caps.reports_code(0x60));
        assert!(!caps.reports_code(0xE1));
        assert_eq!(caps.range_for(0x10), Some(VcpRange::new(0, 100)));
        // Value-list codes have no range entry.
        assert_eq!(caps.range_for(0x60), None);
        // Reversed ranges normalize so max >= min.
        assert_eq!(VcpRange::new(80, 10), VcpRange { min: 80, max: 80 });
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
