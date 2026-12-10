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

    /// Converts a `0..=100` percent into a raw value within this range,
    /// rounding to nearest (a degenerate `min == max` range yields `min`).
    #[must_use]
    pub fn percent_to_raw(self, percent: u8) -> u16 {
        let span = u32::from(self.max - self.min);
        let pct = u32::from(percent.min(100));
        (u32::from(self.min) + (pct * span + 50) / 100) as u16
    }

    /// Converts a raw value into a `0..=100` percent within this range,
    /// clamping out-of-range raws (a degenerate range yields `0`).
    #[must_use]
    pub fn raw_to_percent(self, raw: u16) -> u8 {
        let span = u32::from(self.max - self.min);
        if span == 0 {
            return 0;
        }
        let clamped = raw.clamp(self.min, self.max);
        let pct = (u32::from(clamped - self.min) * 100 + span / 2) / span;
        pct.min(100) as u8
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

/// Colour-temperature preset VCP code (MCCS `0x14`): discrete values.
pub const VCP_CODE_COLOR_PRESET: u8 = 0x14;
/// Input-source VCP code (MCCS `0x60`): discrete values.
pub const VCP_CODE_INPUT_SOURCE: u8 = 0x60;

/// Standard MCCS input-source (`0x60`) values with their conventional
/// labels. Panels report subsets of these (plus vendor-specific values,
/// which fall back to a hex label); `0x1B` USB-C is the widely used
/// Dell-style enumeration rather than a strict MCCS assignment.
const INPUT_SOURCE_LABELS: &[(u8, &str)] = &[
    (0x01, "Analog (VGA)"),
    (0x03, "DVI 1"),
    (0x04, "DVI 2"),
    (0x0F, "DisplayPort 1"),
    (0x10, "DisplayPort 2"),
    (0x11, "HDMI 1"),
    (0x12, "HDMI 2"),
    (0x1B, "USB-C"),
];

/// Human label for an input-source (`0x60`) value: the standard name when
/// known, otherwise a hex fallback carrying the raw code.
#[must_use]
pub fn input_source_label(value: u8) -> String {
    INPUT_SOURCE_LABELS
        .iter()
        .find(|(code, _)| *code == value)
        .map_or_else(
            || format!("Input 0x{value:02X}"),
            |(_, label)| (*label).to_owned(),
        )
}

/// Human label for a colour-preset (`0x14`) value. Only the assignments
/// that are stable across MCCS tables (sRGB, the 5000–9300K ladder) get
/// names; every other vendor value falls back to its hex code.
#[must_use]
pub fn color_preset_label(value: u8) -> String {
    match value {
        0x01 => "sRGB".to_owned(),
        0x07 => "5000K".to_owned(),
        0x08 => "6500K".to_owned(),
        0x09 => "7500K".to_owned(),
        0x0A => "9300K".to_owned(),
        _ => format!("Preset 0x{value:02X}"),
    }
}

/// Resolves a user-typed input-source label (`"hdmi-1"`, `"DisplayPort 2"`,
/// `"usb_c"`, `"thunderbolt"`) to its standard `0x60` value. Matching is
/// case-insensitive and ignores `-`/`_`/space separators. `None` when the
/// text names no standard input.
#[must_use]
pub fn input_source_from_label(raw: &str) -> Option<u8> {
    fn normalize(text: &str) -> String {
        text.trim()
            .chars()
            .filter(|c| !matches!(c, '-' | '_' | ' '))
            .collect::<String>()
            .to_ascii_lowercase()
    }
    let needle = normalize(raw);
    if needle.is_empty() {
        return None;
    }
    for (code, label) in INPUT_SOURCE_LABELS {
        if normalize(label) == needle {
            return Some(*code);
        }
    }
    match needle.as_str() {
        "displayport" | "dp" | "dp1" => Some(0x0F),
        "dp2" => Some(0x10),
        "hdmi" | "hdmi1" => Some(0x11),
        "hdmi2" => Some(0x12),
        "usbc" | "thunderbolt" => Some(0x1B),
        _ => None,
    }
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

    /// Whether the panel reported the input-source code (`0x60`). A bare
    /// code with an empty value list still counts as present: the current
    /// value may be read, but sets stay hidden/invalid (#66).
    #[must_use]
    pub fn reports_input_source(&self) -> bool {
        self.reports_code(VCP_CODE_INPUT_SOURCE)
    }

    /// Whether the panel reported the colour-preset code (`0x14`), with
    /// the same bare-code semantics as [`Self::reports_input_source`].
    #[must_use]
    pub fn reports_color_preset(&self) -> bool {
        self.reports_code(VCP_CODE_COLOR_PRESET)
    }

    /// Whether `value` is a caps-enumerated input source. Empty lists
    /// (bare/absent codes) validate nothing, so sets never pass.
    #[must_use]
    pub fn is_valid_input_source(&self, value: u8) -> bool {
        self.input_sources.contains(&value)
    }

    /// Whether `value` is a caps-enumerated colour preset.
    #[must_use]
    pub fn is_valid_color_preset(&self, value: u8) -> bool {
        self.color_presets.contains(&value)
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

/// Lowest SDR white level (nits) the HDR SDR-white route maps to (0%).
pub const SDR_WHITE_MIN_NITS: u32 = 80;

/// Highest SDR white level (nits) the HDR SDR-white route maps to (100%).
pub const SDR_WHITE_MAX_NITS: u32 = 480;

/// First Windows 11 build whose DisplayConfig SDR-white-level path is supported.
pub const SDR_WHITE_MIN_OS_BUILD: u32 = 22621;

/// Maps a hardware-brightness percent linearly onto SDR white level nits:
/// 0% → 80 nits, 100% → 480 nits. Percents above 100 clamp to 100.
#[must_use]
pub fn sdr_white_nits_for_percent(percent: u8) -> u32 {
    let pct = if percent > 100 { 100 } else { percent };
    SDR_WHITE_MIN_NITS + (SDR_WHITE_MAX_NITS - SDR_WHITE_MIN_NITS) * u32::from(pct) / 100
}

/// Maps a hardware-brightness percent to the raw `SDRWhiteLevel` value
/// (`nits × 10000`, per Microsoft's DisplayConfig SDR-white documentation).
#[must_use]
pub fn sdr_white_raw_for_percent(percent: u8) -> u32 {
    sdr_white_nits_for_percent(percent) * 10_000
}

/// True when the OS build supports the DisplayConfig SDR-white-level path:
/// Windows 10-or-newer reporting build [`SDR_WHITE_MIN_OS_BUILD`] or higher.
/// Callers must inject a shim-bypassing build reading (e.g. `RtlGetVersion`);
/// `GetVersionExW` lies (6.2.9200) for binaries without a max-version manifest.
#[must_use]
pub const fn sdr_white_os_supported(major_version: u32, build_number: u32) -> bool {
    major_version >= 10 && build_number >= SDR_WHITE_MIN_OS_BUILD
}

/// SDR-white route eligibility for one monitor: HDR must be active, the panel
/// must not be a WMI-backlight panel (those keep their existing route), the OS
/// path must be supported, and the OS path must be available for the monitor
/// (DisplayConfig IDs present and no prior path failure recorded).
#[must_use]
pub const fn sdr_white_route_eligible(
    hdr_active: bool,
    is_wmi_brightness_panel: bool,
    os_supported: bool,
    path_available: bool,
) -> bool {
    hdr_active && !is_wmi_brightness_panel && os_supported && path_available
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
    fn vcp_range_percent_normalization_endpoints_and_clamping() {
        let range = VcpRange::new(10, 210);
        assert_eq!(range.percent_to_raw(0), 10);
        assert_eq!(range.percent_to_raw(100), 210);
        assert_eq!(range.percent_to_raw(50), 110);
        assert_eq!(range.percent_to_raw(255), 210);
        assert_eq!(range.raw_to_percent(10), 0);
        assert_eq!(range.raw_to_percent(210), 100);
        assert_eq!(range.raw_to_percent(110), 50);
        assert_eq!(range.raw_to_percent(0), 0);
        assert_eq!(range.raw_to_percent(999), 100);
        // Degenerate reversed range normalized by `new` to a single point.
        assert_eq!(VcpRange::new(80, 10).percent_to_raw(50), 80);
    }

    #[test]
    fn ddc_capabilities_distinguish_reported_inputs_and_presets_from_valid_values() {
        // Bare codes report presence with an empty value list (#66):
        // present-but-unenumerated, so reads are allowed but sets are not.
        let bare = DdcCapabilities {
            color_presets: Vec::new(),
            input_sources: Vec::new(),
            vcp_codes: vec![0x14, 0x60],
            ..DdcCapabilities::default()
        };
        assert!(bare.reports_color_preset());
        assert!(bare.reports_input_source());
        assert!(!bare.is_valid_color_preset(0x08));
        assert!(!bare.is_valid_input_source(0x11));

        let enumerated = DdcCapabilities {
            color_presets: vec![0x01, 0x08],
            input_sources: vec![0x0F, 0x11, 0x12],
            vcp_codes: vec![0x14, 0x60],
            ..DdcCapabilities::default()
        };
        assert!(enumerated.is_valid_color_preset(0x08));
        assert!(!enumerated.is_valid_color_preset(0x05));
        assert!(enumerated.is_valid_input_source(0x11));
        assert!(!enumerated.is_valid_input_source(0x10));

        let absent = DdcCapabilities::default();
        assert!(!absent.reports_color_preset());
        assert!(!absent.reports_input_source());
    }

    #[test]
    fn input_and_preset_labels_use_standard_names_with_hex_fallback() {
        assert_eq!(input_source_label(0x0F), "DisplayPort 1");
        assert_eq!(input_source_label(0x10), "DisplayPort 2");
        assert_eq!(input_source_label(0x11), "HDMI 1");
        assert_eq!(input_source_label(0x12), "HDMI 2");
        assert_eq!(input_source_label(0x1B), "USB-C");
        assert_eq!(input_source_label(0x2A), "Input 0x2A");

        assert_eq!(color_preset_label(0x01), "sRGB");
        assert_eq!(color_preset_label(0x08), "6500K");
        assert_eq!(color_preset_label(0x05), "Preset 0x05");

        assert_eq!(input_source_from_label("hdmi-1"), Some(0x11));
        assert_eq!(input_source_from_label("DisplayPort 2"), Some(0x10));
        assert_eq!(input_source_from_label("usb_c"), Some(0x1B));
        assert_eq!(input_source_from_label("thunderbolt"), Some(0x1B));
        assert_eq!(input_source_from_label("scart"), None);
    }

    #[test]
    fn sdr_white_percent_maps_linearly_to_nits_endpoints_and_midpoint() {
        assert_eq!(sdr_white_nits_for_percent(0), 80);
        assert_eq!(sdr_white_nits_for_percent(50), 280);
        assert_eq!(sdr_white_nits_for_percent(100), 480);
        assert_eq!(sdr_white_nits_for_percent(25), 180);
        assert_eq!(sdr_white_nits_for_percent(255), 480);

        assert_eq!(sdr_white_raw_for_percent(0), 800_000);
        assert_eq!(sdr_white_raw_for_percent(50), 2_800_000);
        assert_eq!(sdr_white_raw_for_percent(100), 4_800_000);
    }

    #[test]
    fn sdr_white_os_gate_requires_build_22621_or_newer() {
        assert!(sdr_white_os_supported(10, 22621));
        assert!(sdr_white_os_supported(10, 26100));
        assert!(!sdr_white_os_supported(10, 22000));
        assert!(!sdr_white_os_supported(6, 9200));
        assert!(!sdr_white_os_supported(10, 19045));
    }

    #[test]
    fn sdr_white_route_eligible_requires_hdr_os_and_available_path_without_wmi() {
        assert!(sdr_white_route_eligible(true, false, true, true));
        assert!(!sdr_white_route_eligible(false, false, true, true));
        assert!(!sdr_white_route_eligible(true, true, true, true));
        assert!(!sdr_white_route_eligible(true, false, false, true));
        assert!(!sdr_white_route_eligible(true, false, true, false));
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
