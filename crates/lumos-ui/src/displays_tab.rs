//! Pure calibration/tint/backend view-model logic and GPUI Displays tab for `LumosDashboardView`.

use std::collections::BTreeMap;
use std::time::Instant;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Disableable as _, Icon, IconName, Sizable, Size, StyledExt as _};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    AppContext, Context, Entity, Hsla, IntoElement, ParentElement, SharedString, Styled,
    Subscription, Window, div, px, rgb,
};
use lumos_core::color::kelvin_to_rgb;
use lumos_core::color_backend::{
    ColorBackendFacts, DdcCapabilities, RgbChannel, RgbGainPercent, color_preset_label,
    input_source_label, select_color_backend,
};
use lumos_core::config::{
    BackendOverride, CustomTintConfig, GenericVcpFeatureConfig, LumosConfig, MAX_BRIGHTNESS_OFFSET,
    MAX_KELVIN_OFFSET, MIN_BRIGHTNESS_OFFSET, MIN_KELVIN_OFFSET, MonitorConfig,
    clamp_brightness_offset, clamp_kelvin_offset,
};
use lumos_core::ipc::{
    ColorBackendKind, DaemonStatus, GetColorPresetParams, GetInputSourceParams, MonitorStatus,
    SetColorPresetParams, SetGenericVcpParams, SetInputSourceParams,
};
use lumos_core::mapping::{CurvePoint, MAX_CURVE_POINTS, MIN_CURVE_POINTS, sanitize_curve_points};
use lumos_display::mhc2::CustomMhc2Key;
use lumos_display::registry::GammaRangeStatus;
use serde_json::Value;

pub use lumos_core::config_intent::{
    build_monitor_backend_override_patch, build_monitor_block_ddcci_patch,
    build_monitor_brightness_offset_patch, build_monitor_brightness_vcp_patch,
    build_monitor_custom_tint_patch, build_monitor_display_name_patch, build_monitor_entry_patch,
    build_monitor_excluded_patch, build_monitor_generic_vcp_features_patch,
    build_monitor_hidden_patch, build_monitor_hw_curve_patch, build_monitor_hw_range_patch,
    build_monitor_kelvin_offset_patch, build_monitor_skip_auto_apply_patch, monitor_config_base,
    sanitize_brightness_vcp, sanitize_custom_tint, sanitize_generic_vcp_features,
};

use crate::app_state::UiSharedState;
use crate::dashboard::LumosDashboardView;
use crate::ipc_client::UiCommand;
use crate::logic::{
    SliderSyncGuard, build_monitor_sync_patch, hidden_monitors, monitor_display_name_for,
    monitor_pause_label, visible_monitors,
};
use crate::{
    cap_badge, cap_badge_owned, color_mode_accent, pill_button_variant, slider_with_wheel, theme,
};

fn snap_percent(raw: f32) -> u8 {
    if !raw.is_finite() {
        return 0;
    }
    raw.round().clamp(0.0, 100.0) as u8
}

/// Pure calibration-curve editor model (#68): holds 0-5 strictly monotonic
/// points and enforces monotonicity on every move by clamping each axis
/// between its neighbouring points. A model with fewer than
/// [`MIN_CURVE_POINTS`] points is inactive (identity/range mapping).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CurveEditorModel {
    points: Vec<CurvePoint>,
}

impl CurveEditorModel {
    #[must_use]
    pub fn new(points: Vec<CurvePoint>) -> Self {
        Self {
            points: sanitize_curve_points(&points),
        }
    }

    #[must_use]
    pub fn points(&self) -> &[CurvePoint] {
        &self.points
    }

    #[must_use]
    pub fn is_active(&self) -> bool {
        self.points.len() >= MIN_CURVE_POINTS
    }

    #[must_use]
    pub fn can_add(&self) -> bool {
        self.points.len() < MAX_CURVE_POINTS
    }

    fn input_bounds(&self, idx: usize) -> (u8, u8) {
        let low = self
            .points
            .get(idx.wrapping_sub(1))
            .map_or(0, |p| p.input + 1);
        let high = self
            .points
            .get(idx + 1)
            .map_or(100, |p| p.input.saturating_sub(1));
        (low, high)
    }

    fn output_bounds(&self, idx: usize) -> (u8, u8) {
        let low = self
            .points
            .get(idx.wrapping_sub(1))
            .map_or(0, |p| p.output + 1);
        let high = self
            .points
            .get(idx + 1)
            .map_or(100, |p| p.output.saturating_sub(1));
        (low, high)
    }

    /// Moves a point's input, clamped strictly between its neighbours so
    /// monotonicity always holds. Returns the applied value.
    pub fn set_point_input(&mut self, idx: usize, raw: f32) -> Option<u8> {
        let current = self.points.get(idx)?.input;
        let (low, high) = self.input_bounds(idx);
        if low > high {
            return Some(current);
        }
        let value = snap_percent(raw).clamp(low, high);
        self.points[idx].input = value;
        Some(value)
    }

    /// Moves a point's output, clamped strictly between its neighbours.
    /// Returns the applied value.
    pub fn set_point_output(&mut self, idx: usize, raw: f32) -> Option<u8> {
        let current = self.points.get(idx)?.output;
        let (low, high) = self.output_bounds(idx);
        if low > high {
            return Some(current);
        }
        let value = snap_percent(raw).clamp(low, high);
        self.points[idx].output = value;
        Some(value)
    }

    /// Adds a point: seeds an identity curve when empty, completes a lone
    /// point, otherwise inserts the midpoint of the widest segment that
    /// has room on both axes. Returns whether a point was added.
    pub fn add_point(&mut self) -> bool {
        if !self.can_add() {
            return false;
        }
        match self.points.len() {
            0 => {
                self.points = vec![
                    CurvePoint::new(0, 0),
                    CurvePoint::new(50, 50),
                    CurvePoint::new(100, 100),
                ];
                true
            }
            1 => {
                let point = self.points[0];
                if point.input < 100 && point.output < 100 {
                    self.points.push(CurvePoint::new(100, 100));
                    true
                } else if point.input > 0 && point.output > 0 {
                    self.points.insert(0, CurvePoint::new(0, 0));
                    true
                } else {
                    false
                }
            }
            _ => {
                let mut best: Option<(i32, usize)> = None;
                for idx in 0..self.points.len() - 1 {
                    let a = self.points[idx];
                    let b = self.points[idx + 1];
                    let input_gap = i32::from(b.input) - i32::from(a.input);
                    let output_gap = i32::from(b.output) - i32::from(a.output);
                    if input_gap >= 2 && output_gap >= 2 {
                        let score = input_gap.min(output_gap);
                        if best.is_none_or(|(best_score, _)| score > best_score) {
                            best = Some((score, idx));
                        }
                    }
                }
                let Some((_, idx)) = best else {
                    return false;
                };
                let a = self.points[idx];
                let b = self.points[idx + 1];
                let mid = CurvePoint::new(
                    ((u16::from(a.input) + u16::from(b.input)) / 2) as u8,
                    ((u16::from(a.output) + u16::from(b.output)) / 2) as u8,
                );
                self.points.insert(idx + 1, mid);
                true
            }
        }
    }

    pub fn remove_point(&mut self, idx: usize) -> bool {
        if idx < self.points.len() {
            self.points.remove(idx);
            true
        } else {
            false
        }
    }

    pub fn clear(&mut self) {
        self.points.clear();
    }
}

/// Per-monitor pure calibration & Custom Tint draft state enforcing release-only config commits.
#[derive(Debug)]
pub struct MonitorCalibrationDraft {
    pub kelvin_offset: i32,
    pub brightness_offset: i32,
    pub custom_tint: CustomTintConfig,
    pub hardware_rgb_gain: RgbGainPercent,
    /// User-added generic VCP features (#67), sanitized from config.
    pub generic_vcp_features: Vec<GenericVcpFeatureConfig>,
    /// Draft generic slider percents by VCP code (#67); seeded from
    /// daemon-applied values, defaulting to 50 for newly added codes.
    pub generic_percents: BTreeMap<u8, u8>,
    /// Brightness VCP override (#67); `None` = luminance `0x10`.
    pub brightness_vcp: Option<u16>,
    /// Saved DDC contrast percent (`None` until first edit; the slider
    /// seeds from the live read where possible, else 50).
    pub hardware_contrast_percent: Option<u8>,
    /// Last seeded contrast slider value synced from status (#65):
    /// `seeded_contrast_value(saved > live > 50)` as last pushed to the
    /// GPUI slider. `None` until the first sync/creation seed.
    seeded_contrast_slider: Option<u8>,
    /// Hardware-brightness range remap endpoints (#68), `low <= high`.
    pub hw_range_low: u8,
    pub hw_range_high: u8,
    /// Hardware-brightness calibration curve editor (#68).
    pub hw_curve: CurveEditorModel,
    /// Ambient Light Sensor opt-in (#87): per-Monitor enable flag. The
    /// section is only *shown* when a sensor is available; the draft
    /// always carries the saved value so hiding never loses it.
    pub als_enabled: bool,
    /// ALS lux endpoints (#87): lux mapped to `als_min_brightness_percent`
    /// (dark) and `als_max_brightness_percent` (bright).
    pub als_dark_lux: f32,
    pub als_bright_lux: f32,
    /// ALS brightness percent bounds (#87), `min <= max <= 100`.
    pub als_min_brightness_percent: u8,
    pub als_max_brightness_percent: u8,
    kelvin_guard: SliderSyncGuard,
    brightness_guard: SliderSyncGuard,
    tint_guards: [SliderSyncGuard; 3],
    gain_guards: [SliderSyncGuard; 3],
    generic_guards: BTreeMap<u8, SliderSyncGuard>,
    contrast_guard: SliderSyncGuard,
    range_low_guard: SliderSyncGuard,
    range_high_guard: SliderSyncGuard,
    curve_input_guards: [SliderSyncGuard; MAX_CURVE_POINTS],
    curve_output_guards: [SliderSyncGuard; MAX_CURVE_POINTS],
    als_dark_guard: SliderSyncGuard,
    als_bright_guard: SliderSyncGuard,
    als_min_guard: SliderSyncGuard,
    als_max_guard: SliderSyncGuard,
}

impl Default for MonitorCalibrationDraft {
    fn default() -> Self {
        Self {
            kelvin_offset: 0,
            brightness_offset: 0,
            custom_tint: CustomTintConfig::default(),
            hardware_rgb_gain: RgbGainPercent::NEUTRAL,
            generic_vcp_features: Vec::new(),
            generic_percents: BTreeMap::new(),
            brightness_vcp: None,
            hardware_contrast_percent: None,
            seeded_contrast_slider: None,
            hw_range_low: 0,
            hw_range_high: 100,
            hw_curve: CurveEditorModel::default(),
            als_enabled: false,
            als_dark_lux: lumos_core::als::DEFAULT_ALS_DARK_LUX,
            als_bright_lux: lumos_core::als::DEFAULT_ALS_BRIGHT_LUX,
            als_min_brightness_percent: lumos_core::als::DEFAULT_ALS_MIN_BRIGHTNESS_PERCENT,
            als_max_brightness_percent: lumos_core::als::DEFAULT_ALS_MAX_BRIGHTNESS_PERCENT,
            kelvin_guard: SliderSyncGuard::default(),
            brightness_guard: SliderSyncGuard::default(),
            tint_guards: Default::default(),
            gain_guards: Default::default(),
            generic_guards: BTreeMap::new(),
            contrast_guard: SliderSyncGuard::default(),
            range_low_guard: SliderSyncGuard::default(),
            range_high_guard: SliderSyncGuard::default(),
            curve_input_guards: Default::default(),
            curve_output_guards: Default::default(),
            als_dark_guard: SliderSyncGuard::default(),
            als_bright_guard: SliderSyncGuard::default(),
            als_min_guard: SliderSyncGuard::default(),
            als_max_guard: SliderSyncGuard::default(),
        }
    }
}

/// Syncs three guarded channel values from `target` unless the per-channel
/// guard suppresses external sync; returns whether anything changed.
fn sync_guarded_channels<T: Copy>(
    current: &mut [T; 3],
    target: &[T; 3],
    guards: &[SliderSyncGuard; 3],
    now: Instant,
    differs: impl Fn(T, T) -> bool,
) -> bool {
    let mut changed = false;
    for ch in 0..3 {
        if !guards[ch].should_suppress_external_sync(now) && differs(current[ch], target[ch]) {
            current[ch] = target[ch];
            changed = true;
        }
    }
    changed
}

fn snap_rgb_gain_percent(raw: f32) -> u8 {
    if !raw.is_finite() {
        return 100;
    }
    raw.round().clamp(0.0, 100.0) as u8
}

fn snap_contrast_percent(raw: f32) -> u8 {
    if !raw.is_finite() {
        return 50;
    }
    raw.round().clamp(0.0, 100.0) as u8
}

/// ALS endpoint field identity (#87) for per-field commit routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlsEndpointField {
    DarkLux,
    BrightLux,
    MinPercent,
    MaxPercent,
}

impl AlsEndpointField {
    /// Canonical label for captions/errors.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::DarkLux => "Dark lux",
            Self::BrightLux => "Bright lux",
            Self::MinPercent => "Min brightness %",
            Self::MaxPercent => "Max brightness %",
        }
    }
}

/// Parses one ALS lux endpoint (finite, greater than 0).
pub fn parse_als_lux_field(label: &str, raw: &str) -> Result<f32, String> {
    let value: f32 = raw
        .trim()
        .parse()
        .map_err(|_| format!("{label} must be a number (greater than 0)"))?;
    if !value.is_finite() || value <= 0.0 {
        return Err(format!("{label} must be finite and greater than 0"));
    }
    Ok(value)
}

/// Parses one ALS brightness percent bound (0..=100).
pub fn parse_als_percent_field(label: &str, raw: &str) -> Result<u8, String> {
    let value: u32 = raw
        .trim()
        .parse()
        .map_err(|_| format!("{label} must be a whole number (0–100)"))?;
    if value > 100 {
        return Err(format!("{label} must be between 0 and 100"));
    }
    Ok(value as u8)
}

/// Formats an ALS lux value for an input field: trims a trailing `.0`
/// so whole-lux endpoints read as plain integers; other values keep
/// two decimals.
#[must_use]
pub fn format_als_lux(value: f32) -> String {
    if !value.is_finite() {
        return "0".to_owned();
    }
    if (value - value.round()).abs() < 1e-4 {
        format!("{}", value.round() as i64)
    } else {
        format!("{value:.2}")
    }
}

/// Validated ALS endpoint bundle (#87) from the four Displays inputs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AlsEndpointFields {
    pub dark_lux: f32,
    pub bright_lux: f32,
    pub min_percent: u8,
    pub max_percent: u8,
}

/// Parses the four Displays ALS endpoint inputs, attaching the
/// failing field's label to the error.
pub fn parse_als_endpoint_fields(
    dark_raw: &str,
    bright_raw: &str,
    min_raw: &str,
    max_raw: &str,
) -> Result<AlsEndpointFields, String> {
    let dark_lux = parse_als_lux_field(AlsEndpointField::DarkLux.label(), dark_raw)?;
    let bright_lux = parse_als_lux_field(AlsEndpointField::BrightLux.label(), bright_raw)?;
    let min_percent = parse_als_percent_field(AlsEndpointField::MinPercent.label(), min_raw)?;
    let max_percent = parse_als_percent_field(AlsEndpointField::MaxPercent.label(), max_raw)?;
    Ok(AlsEndpointFields {
        dark_lux,
        bright_lux,
        min_percent,
        max_percent,
    })
}

/// Whether the ALS endpoint section is visible for `status` (#87):
/// shown only when the daemon reports a sensor is available.
/// Visibility gates rendering only — the draft keeps saved values
/// while hidden (they are seeded from config on entry creation).
#[must_use]
pub fn als_controls_visible(status: Option<&DaemonStatus>) -> bool {
    status.is_some_and(|s| s.als.as_ref().is_some_and(|a| a.sensor_available))
}

/// Whether `monitor`'s caps report DDC contrast (`0x12`) — the sole gate
/// for showing the contrast slider (#65).
#[must_use]
pub fn monitor_reports_contrast(monitor: &MonitorStatus) -> bool {
    monitor
        .ddc_capabilities
        .as_ref()
        .is_some_and(|c| c.contrast.is_some())
}

impl MonitorCalibrationDraft {
    #[must_use]
    pub fn from_config(cfg: Option<&MonitorConfig>) -> Self {
        let mut draft = Self::default();
        if let Some(c) = cfg {
            draft.kelvin_offset = clamp_kelvin_offset(c.kelvin_offset);
            draft.brightness_offset = clamp_brightness_offset(c.brightness_offset);
            draft.custom_tint = sanitize_custom_tint(c.custom_tint.clone());
            draft.hardware_rgb_gain = RgbGainPercent::new(c.hardware_rgb_gain.0);
            draft.generic_vcp_features = sanitize_generic_vcp_features(&c.generic_vcp_features);
            for feature in &draft.generic_vcp_features {
                draft.generic_percents.insert(feature.code, 50);
            }
            draft.brightness_vcp = sanitize_brightness_vcp(c.brightness_vcp);
            draft.hardware_contrast_percent =
                lumos_core::config_intent::clamp_contrast_percent(c.hardware_contrast_percent);
            let low = c.hardware_brightness_range_low.min(100);
            let high = c.hardware_brightness_range_high.min(100);
            draft.hw_range_low = low.min(high);
            draft.hw_range_high = low.max(high);
            draft.hw_curve = CurveEditorModel::new(c.hardware_brightness_curve.clone());
            // ALS fields (#87): always seeded from config so values are
            // preserved while the section is hidden (no sensor).
            draft.als_enabled = c.als_enabled;
            draft.als_dark_lux = if c.als_dark_lux.is_finite() && c.als_dark_lux > 0.0 {
                c.als_dark_lux
            } else {
                lumos_core::als::DEFAULT_ALS_DARK_LUX
            };
            draft.als_bright_lux = if c.als_bright_lux.is_finite() && c.als_bright_lux > 0.0 {
                c.als_bright_lux
            } else {
                lumos_core::als::DEFAULT_ALS_BRIGHT_LUX
            };
            if draft.als_bright_lux <= draft.als_dark_lux {
                // Magnitude-scaled nudge: `f32::EPSILON` alone is a
                // no-op once lux exceeds ~2^23-scaled ULP territory.
                draft.als_bright_lux =
                    draft.als_dark_lux + draft.als_dark_lux.abs().max(1.0) * f32::EPSILON;
            }
            draft.als_min_brightness_percent = c.als_min_brightness_percent.min(100);
            draft.als_max_brightness_percent = c.als_max_brightness_percent.min(100);
            if draft.als_min_brightness_percent > draft.als_max_brightness_percent {
                std::mem::swap(
                    &mut draft.als_min_brightness_percent,
                    &mut draft.als_max_brightness_percent,
                );
            }
        }
        draft
    }

    pub fn sync_from_config(&mut self, cfg: Option<&MonitorConfig>, now: Instant) -> bool {
        let target_k = cfg.map_or(0, |c| clamp_kelvin_offset(c.kelvin_offset));
        let target_b = cfg.map_or(0, |c| clamp_brightness_offset(c.brightness_offset));
        let target_tint = cfg
            .map(|c| sanitize_custom_tint(c.custom_tint.clone()))
            .unwrap_or_default();

        let mut changed = false;
        if !self.kelvin_guard.should_suppress_external_sync(now) && self.kelvin_offset != target_k {
            self.kelvin_offset = target_k;
            changed = true;
        }
        if !self.brightness_guard.should_suppress_external_sync(now)
            && self.brightness_offset != target_b
        {
            self.brightness_offset = target_b;
            changed = true;
        }
        if self.custom_tint.enabled != target_tint.enabled {
            self.custom_tint.enabled = target_tint.enabled;
            changed = true;
        }
        let mut tint_values = [self.custom_tint.r, self.custom_tint.g, self.custom_tint.b];
        if sync_guarded_channels(
            &mut tint_values,
            &[target_tint.r, target_tint.g, target_tint.b],
            &self.tint_guards,
            now,
            |a, b| (a - b).abs() > 1e-4,
        ) {
            [self.custom_tint.r, self.custom_tint.g, self.custom_tint.b] = tint_values;
            changed = true;
        }
        let target_gain = cfg.map_or(RgbGainPercent::NEUTRAL, |c| {
            RgbGainPercent::new(c.hardware_rgb_gain.0)
        });
        if sync_guarded_channels(
            &mut self.hardware_rgb_gain.0,
            &target_gain.0,
            &self.gain_guards,
            now,
            |a, b| a != b,
        ) {
            changed = true;
        }
        let target_features = cfg.map_or_else(Vec::new, |c| {
            sanitize_generic_vcp_features(&c.generic_vcp_features)
        });
        if self.generic_vcp_features != target_features {
            self.generic_vcp_features = target_features;
            let codes: std::collections::BTreeSet<u8> =
                self.generic_vcp_features.iter().map(|f| f.code).collect();
            self.generic_percents.retain(|code, _| codes.contains(code));
            self.generic_guards.retain(|code, _| codes.contains(code));
            for feature in &self.generic_vcp_features {
                self.generic_percents.entry(feature.code).or_insert(50);
            }
            changed = true;
        }
        let target_brightness_vcp = cfg.and_then(|c| sanitize_brightness_vcp(c.brightness_vcp));
        if self.brightness_vcp != target_brightness_vcp {
            self.brightness_vcp = target_brightness_vcp;
            changed = true;
        }
        let target_contrast = cfg.and_then(|c| {
            lumos_core::config_intent::clamp_contrast_percent(c.hardware_contrast_percent)
        });
        if !self.contrast_guard.should_suppress_external_sync(now)
            && self.hardware_contrast_percent != target_contrast
        {
            self.hardware_contrast_percent = target_contrast;
            changed = true;
        }
        let cfg_low = cfg.map_or(0, |c| c.hardware_brightness_range_low.min(100));
        let cfg_high = cfg.map_or(100, |c| c.hardware_brightness_range_high.min(100));
        let target_low = cfg_low.min(cfg_high);
        let target_high = cfg_low.max(cfg_high);
        if !self.range_low_guard.should_suppress_external_sync(now)
            && self.hw_range_low != target_low
        {
            self.hw_range_low = target_low;
            changed = true;
        }
        if !self.range_high_guard.should_suppress_external_sync(now)
            && self.hw_range_high != target_high
        {
            self.hw_range_high = target_high;
            changed = true;
        }
        let target_curve = CurveEditorModel::new(
            cfg.map_or_else(Vec::new, |c| c.hardware_brightness_curve.clone()),
        );
        if !self.is_hw_curve_suppressed(now) && self.hw_curve != target_curve {
            self.hw_curve = target_curve;
            changed = true;
        }
        // ALS (#87): guarded like the sliders so an in-flight edit is not
        // reverted by a daemon echo, but config changes still flow in.
        // Always synced (even while the section is hidden) so hidden
        // values stay current and are preserved.
        let target_als_enabled = cfg.is_some_and(|c| c.als_enabled);
        if self.als_enabled != target_als_enabled {
            self.als_enabled = target_als_enabled;
            changed = true;
        }
        let target_dark = cfg.map_or(lumos_core::als::DEFAULT_ALS_DARK_LUX, |c| {
            if c.als_dark_lux.is_finite() && c.als_dark_lux > 0.0 {
                c.als_dark_lux
            } else {
                lumos_core::als::DEFAULT_ALS_DARK_LUX
            }
        });
        if !self.als_dark_guard.should_suppress_external_sync(now)
            && (self.als_dark_lux - target_dark).abs() > 1e-4
        {
            self.als_dark_lux = target_dark;
            changed = true;
        }
        let target_bright_raw = cfg.map_or(lumos_core::als::DEFAULT_ALS_BRIGHT_LUX, |c| {
            if c.als_bright_lux.is_finite() && c.als_bright_lux > 0.0 {
                c.als_bright_lux
            } else {
                lumos_core::als::DEFAULT_ALS_BRIGHT_LUX
            }
        });
        // Keep the draft pair valid even for not-yet-validated configs.
        let target_bright = if target_bright_raw <= target_dark {
            target_dark + target_dark.abs().max(1.0) * f32::EPSILON
        } else {
            target_bright_raw
        };
        if !self.als_bright_guard.should_suppress_external_sync(now)
            && (self.als_bright_lux - target_bright).abs() > 1e-4
        {
            self.als_bright_lux = target_bright;
            changed = true;
        }
        let target_min = cfg.map_or(lumos_core::als::DEFAULT_ALS_MIN_BRIGHTNESS_PERCENT, |c| {
            c.als_min_brightness_percent.min(100)
        });
        if !self.als_min_guard.should_suppress_external_sync(now)
            && self.als_min_brightness_percent != target_min
        {
            self.als_min_brightness_percent = target_min;
            changed = true;
        }
        let target_max = cfg.map_or(lumos_core::als::DEFAULT_ALS_MAX_BRIGHTNESS_PERCENT, |c| {
            c.als_max_brightness_percent.min(100)
        });
        if !self.als_max_guard.should_suppress_external_sync(now)
            && self.als_max_brightness_percent != target_max
        {
            self.als_max_brightness_percent = target_max;
            changed = true;
        }
        changed
    }

    /// Seeds generic slider percents from daemon-applied status values
    /// (#67), honoring per-code drag guards like the other sliders.
    pub fn sync_generic_from_status(&mut self, mon: &MonitorStatus, now: Instant) -> bool {
        let mut changed = false;
        for value in &mon.generic_vcp_values {
            if !self
                .generic_vcp_features
                .iter()
                .any(|f| f.code == value.code)
            {
                continue;
            }
            if self.is_generic_suppressed(value.code, now) {
                continue;
            }
            let current = self.generic_percents.entry(value.code).or_insert(50);
            if *current != value.percent {
                *current = value.percent;
                changed = true;
            }
        }
        changed
    }

    pub fn on_kelvin_offset_change(&mut self, raw: f32, now: Instant) -> i32 {
        let snapped = snap_kelvin_offset(raw);
        self.kelvin_offset = snapped;
        self.kelvin_guard.on_change(now);
        snapped
    }

    pub fn on_kelvin_offset_release(
        &mut self,
        raw: f32,
        now: Instant,
        config: &LumosConfig,
        monitor_id: &str,
        friendly_name: &str,
    ) -> Value {
        let snapped = snap_kelvin_offset(raw);
        self.kelvin_offset = snapped;
        self.kelvin_guard.on_release(now);
        build_monitor_kelvin_offset_patch(config, monitor_id, friendly_name, snapped)
    }

    pub fn on_brightness_offset_change(&mut self, raw: f32, now: Instant) -> i32 {
        let clamped = snap_brightness_offset(raw);
        self.brightness_offset = clamped;
        self.brightness_guard.on_change(now);
        clamped
    }

    pub fn on_brightness_offset_release(
        &mut self,
        raw: f32,
        now: Instant,
        config: &LumosConfig,
        monitor_id: &str,
        friendly_name: &str,
    ) -> Value {
        let clamped = snap_brightness_offset(raw);
        self.brightness_offset = clamped;
        self.brightness_guard.on_release(now);
        build_monitor_brightness_offset_patch(config, monitor_id, friendly_name, clamped)
    }

    pub fn on_tint_channel_change(&mut self, channel: usize, raw: f32, now: Instant) -> f32 {
        let val = snap_tint_channel(raw);
        self.set_tint_channel(channel, val);
        if let Some(guard) = self.tint_guards.get_mut(channel) {
            guard.on_change(now);
        }
        val
    }

    pub fn on_tint_channel_release(
        &mut self,
        channel: usize,
        raw: f32,
        now: Instant,
        config: &LumosConfig,
        monitor_id: &str,
        friendly_name: &str,
    ) -> Value {
        let val = snap_tint_channel(raw);
        self.set_tint_channel(channel, val);
        if let Some(guard) = self.tint_guards.get_mut(channel) {
            guard.on_release(now);
        }
        build_monitor_custom_tint_patch(config, monitor_id, friendly_name, self.custom_tint.clone())
    }

    pub fn on_rgb_gain_change(&mut self, channel: usize, raw: f32, now: Instant) -> u8 {
        let val = snap_rgb_gain_percent(raw);
        if let Some(rgb_channel) = RgbChannel::from_index(channel) {
            self.hardware_rgb_gain.set(rgb_channel, val);
        }
        if let Some(guard) = self.gain_guards.get_mut(channel) {
            guard.on_change(now);
        }
        val
    }

    pub fn on_rgb_gain_release(
        &mut self,
        channel: usize,
        raw: f32,
        now: Instant,
        config: &LumosConfig,
        monitor_id: &str,
        friendly_name: &str,
    ) -> Value {
        let val = snap_rgb_gain_percent(raw);
        if let Some(rgb_channel) = RgbChannel::from_index(channel) {
            self.hardware_rgb_gain.set(rgb_channel, val);
        }
        if let Some(guard) = self.gain_guards.get_mut(channel) {
            guard.on_release(now);
        }
        lumos_core::config_intent::build_monitor_rgb_gain_patch(
            config,
            monitor_id,
            friendly_name,
            self.hardware_rgb_gain,
        )
    }

    pub fn on_generic_change(&mut self, code: u8, raw: f32, now: Instant) -> Option<u8> {
        if !self.generic_vcp_features.iter().any(|f| f.code == code) {
            return None;
        }
        let val = snap_rgb_gain_percent(raw);
        self.generic_percents.insert(code, val);
        self.generic_guards.entry(code).or_default().on_change(now);
        Some(val)
    }

    /// Release-only commit (#67): returns the percent to send as a guarded
    /// interactive generic write; drags alone never reach the daemon.
    pub fn on_generic_release(&mut self, code: u8, raw: f32, now: Instant) -> Option<u8> {
        if !self.generic_vcp_features.iter().any(|f| f.code == code) {
            return None;
        }
        let val = snap_rgb_gain_percent(raw);
        self.generic_percents.insert(code, val);
        self.generic_guards.entry(code).or_default().on_release(now);
        Some(val)
    }

    /// Appends a user-added generic feature (#67) after intent sanitizing
    /// (denylisted/duplicate codes rejected). Capability eligibility is
    /// checked by the caller against the live caps snapshot.
    pub fn add_generic_feature(&mut self, code: u8, label: &str) -> bool {
        let sanitized = sanitize_generic_vcp_features(&[GenericVcpFeatureConfig {
            code,
            label: label.to_owned(),
        }]);
        let Some(feature) = sanitized.into_iter().next() else {
            return false;
        };
        if self.generic_vcp_features.iter().any(|f| f.code == code) {
            return false;
        }
        self.generic_vcp_features.push(feature);
        self.generic_percents.entry(code).or_insert(50);
        true
    }

    pub fn remove_generic_feature(&mut self, code: u8) -> bool {
        let before = self.generic_vcp_features.len();
        self.generic_vcp_features.retain(|f| f.code != code);
        self.generic_percents.remove(&code);
        self.generic_guards.remove(&code);
        self.generic_vcp_features.len() != before
    }

    /// Slider value to display (#65): saved percent, else the live panel
    /// read, else the 50 fallback (first-edit seeding).
    #[must_use]
    pub fn seeded_contrast_value(&self, live_percent: Option<u8>) -> u8 {
        lumos_core::config_intent::seeded_contrast_percent(
            self.hardware_contrast_percent,
            live_percent,
        )
    }

    /// Syncs the seeded contrast slider value from daemon status (#65),
    /// following the per-slider sync-guard pattern: while the user is
    /// dragging / in the post-release suppression window the slider is
    /// left alone. Returns whether the seeded value changed (callers push
    /// [`Self::contrast_slider_value`] into the GPUI slider).
    pub fn sync_contrast_from_status(&mut self, mon: &MonitorStatus, now: Instant) -> bool {
        if self.is_contrast_suppressed(now) {
            return false;
        }
        let seeded = self.seeded_contrast_value(mon.hardware_contrast_percent);
        if self.seeded_contrast_slider == Some(seeded) {
            return false;
        }
        self.seeded_contrast_slider = Some(seeded);
        true
    }

    /// The seeded contrast slider value last synced/seeded, if any.
    #[must_use]
    pub fn contrast_slider_value(&self) -> Option<u8> {
        self.seeded_contrast_slider
    }

    pub fn on_contrast_change(&mut self, raw: f32, now: Instant) -> u8 {
        let val = snap_contrast_percent(raw);
        self.hardware_contrast_percent = Some(val);
        self.seeded_contrast_slider = Some(val);
        self.contrast_guard.on_change(now);
        val
    }

    pub fn on_contrast_release(
        &mut self,
        raw: f32,
        now: Instant,
        config: &LumosConfig,
        monitor_id: &str,
        friendly_name: &str,
    ) -> Value {
        let val = snap_contrast_percent(raw);
        self.hardware_contrast_percent = Some(val);
        self.seeded_contrast_slider = Some(val);
        self.contrast_guard.on_release(now);
        lumos_core::config_intent::build_monitor_contrast_patch(
            config,
            monitor_id,
            friendly_name,
            self.hardware_contrast_percent,
        )
    }

    /// Drag preview for one range endpoint: previews clamp so
    /// `low <= high` always holds in the draft.
    pub fn on_hw_range_change(&mut self, is_low: bool, raw: f32, now: Instant) -> u8 {
        let value = snap_percent(raw);
        if is_low {
            self.hw_range_low = value.min(self.hw_range_high);
            self.range_low_guard.on_change(now);
            self.hw_range_low
        } else {
            self.hw_range_high = value.max(self.hw_range_low);
            self.range_high_guard.on_change(now);
            self.hw_range_high
        }
    }

    pub fn on_hw_range_release(
        &mut self,
        is_low: bool,
        raw: f32,
        now: Instant,
        config: &LumosConfig,
        monitor_id: &str,
        friendly_name: &str,
    ) -> Value {
        self.on_hw_range_change(is_low, raw, now);
        if is_low {
            self.range_low_guard.on_release(now);
        } else {
            self.range_high_guard.on_release(now);
        }
        build_monitor_hw_range_patch(
            config,
            monitor_id,
            friendly_name,
            self.hw_range_low,
            self.hw_range_high,
        )
    }

    pub fn on_hw_curve_point_change(
        &mut self,
        idx: usize,
        is_input: bool,
        raw: f32,
        now: Instant,
    ) -> Option<u8> {
        let value = if is_input {
            self.hw_curve.set_point_input(idx, raw)
        } else {
            self.hw_curve.set_point_output(idx, raw)
        }?;
        if let Some(guard) = if is_input {
            self.curve_input_guards.get_mut(idx)
        } else {
            self.curve_output_guards.get_mut(idx)
        } {
            guard.on_change(now);
        }
        Some(value)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn on_hw_curve_point_release(
        &mut self,
        idx: usize,
        is_input: bool,
        raw: f32,
        now: Instant,
        config: &LumosConfig,
        monitor_id: &str,
        friendly_name: &str,
    ) -> Value {
        self.on_hw_curve_point_change(idx, is_input, raw, now);
        if let Some(guard) = if is_input {
            self.curve_input_guards.get_mut(idx)
        } else {
            self.curve_output_guards.get_mut(idx)
        } {
            guard.on_release(now);
        }
        build_monitor_hw_curve_patch(config, monitor_id, friendly_name, self.hw_curve.points())
    }

    /// Button actions on the curve editor (immediate-commit controls).
    pub fn hw_curve_add(&mut self) -> bool {
        self.hw_curve.add_point()
    }

    pub fn hw_curve_remove(&mut self, idx: usize) -> bool {
        self.hw_curve.remove_point(idx)
    }

    pub fn hw_curve_clear(&mut self) {
        self.hw_curve.clear();
    }

    pub fn hw_range_reset(&mut self) {
        self.hw_range_low = 0;
        self.hw_range_high = 100;
    }

    #[must_use]
    pub fn is_hw_curve_suppressed(&self, now: Instant) -> bool {
        self.curve_input_guards
            .iter()
            .chain(self.curve_output_guards.iter())
            .any(|g| g.should_suppress_external_sync(now))
    }

    pub fn reset_guards(&mut self) {
        self.kelvin_guard.reset();
        self.brightness_guard.reset();
        for g in &mut self.tint_guards {
            g.reset();
        }
        for g in &mut self.gain_guards {
            g.reset();
        }
        self.generic_guards.clear();
        self.contrast_guard.reset();
        self.range_low_guard.reset();
        self.range_high_guard.reset();
        for g in &mut self.curve_input_guards {
            g.reset();
        }
        for g in &mut self.curve_output_guards {
            g.reset();
        }
        self.als_dark_guard.reset();
        self.als_bright_guard.reset();
        self.als_min_guard.reset();
        self.als_max_guard.reset();
    }

    fn set_tint_channel(&mut self, channel: usize, val: f32) {
        match channel {
            0 => self.custom_tint.r = val,
            1 => self.custom_tint.g = val,
            2 => self.custom_tint.b = val,
            _ => {}
        }
    }

    #[must_use]
    pub fn is_kelvin_suppressed(&self, now: Instant) -> bool {
        self.kelvin_guard.should_suppress_external_sync(now)
    }

    #[must_use]
    pub fn is_brightness_suppressed(&self, now: Instant) -> bool {
        self.brightness_guard.should_suppress_external_sync(now)
    }

    #[must_use]
    pub fn is_tint_suppressed(&self, channel: usize, now: Instant) -> bool {
        self.tint_guards
            .get(channel)
            .is_some_and(|g| g.should_suppress_external_sync(now))
    }

    #[must_use]
    pub fn is_contrast_suppressed(&self, now: Instant) -> bool {
        self.contrast_guard.should_suppress_external_sync(now)
    }

    #[must_use]
    pub fn is_rgb_gain_suppressed(&self, channel: usize, now: Instant) -> bool {
        self.gain_guards
            .get(channel)
            .is_some_and(|g| g.should_suppress_external_sync(now))
    }

    #[must_use]
    pub fn is_generic_suppressed(&self, code: u8, now: Instant) -> bool {
        self.generic_guards
            .get(&code)
            .is_some_and(|g| g.should_suppress_external_sync(now))
    }
}

fn snap_kelvin_offset(raw: f32) -> i32 {
    if !raw.is_finite() {
        return 0;
    }
    let stepped = (raw / 50.0).round() as i32 * 50;
    clamp_kelvin_offset(stepped)
}

fn snap_brightness_offset(raw: f32) -> i32 {
    if !raw.is_finite() {
        return 0;
    }
    clamp_brightness_offset(raw.round() as i32)
}

/// Visibility/setability of one discrete DDC section (#66) derived from
/// the panel capabilities: hidden entirely when the code is not reported
/// (or capabilities have not probed); present-but-unenumerated (bare
/// code, empty value list) shows reads only, with set controls hidden.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiscreteControlState {
    pub present: bool,
    pub settable: bool,
}

fn discrete_control_state(reported: bool, valid_values: &[u8]) -> DiscreteControlState {
    DiscreteControlState {
        present: reported,
        settable: reported && !valid_values.is_empty(),
    }
}

/// Input-source (`0x60`) section state for one monitor.
#[must_use]
pub fn input_source_control_state(caps: Option<&DdcCapabilities>) -> DiscreteControlState {
    caps.map_or(
        DiscreteControlState {
            present: false,
            settable: false,
        },
        |c| discrete_control_state(c.reports_input_source(), &c.input_sources),
    )
}

/// Colour-preset (`0x14`) section state for one monitor.
#[must_use]
pub fn color_preset_control_state(caps: Option<&DdcCapabilities>) -> DiscreteControlState {
    caps.map_or(
        DiscreteControlState {
            present: false,
            settable: false,
        },
        |c| discrete_control_state(c.reports_color_preset(), &c.color_presets),
    )
}

fn snap_tint_channel(raw: f32) -> f32 {
    if !raw.is_finite() {
        return 1.0;
    }
    ((raw.clamp(0.0, 1.0) * 100.0).round() / 100.0).clamp(0.0, 1.0)
}

pub fn apply_optimistic_monitor_config(
    config: &mut Option<LumosConfig>,
    monitor_id: &str,
    updated: MonitorConfig,
) {
    if let Some(cfg) = config.as_mut() {
        cfg.monitors.insert(monitor_id.to_owned(), updated);
    }
}

#[must_use]
pub fn monitor_uses_mhc2(monitor: &MonitorStatus, mon_cfg: Option<&MonitorConfig>) -> bool {
    // Probe: would the lumos-core decision route this Monitor to MHC2
    // if a target were available?
    select_color_backend(ColorBackendFacts {
        hdr_active: monitor.hdr_active,
        acm_active: monitor.acm_active,
        backend_override: mon_cfg.map_or(BackendOverride::Auto, |c| c.backend_override),
        mhc2_available: true,
        monitor_disabled: monitor.override_source
            == lumos_core::state::OverrideSource::MonitorDisabled
            || monitor.active_backend == ColorBackendKind::Disabled,
    }) == ColorBackendKind::Mhc2
}

#[must_use]
pub fn monitor_needs_hdr_bank_setup(
    status: &DaemonStatus,
    config: Option<&LumosConfig>,
    monitor: &MonitorStatus,
) -> bool {
    let mon_cfg = config.and_then(|c| c.monitors.get(&monitor.id));
    !status.hdr_profiles_installed && monitor_uses_mhc2(monitor, mon_cfg)
}

#[must_use]
pub fn monitor_supports_extended_gamma(
    monitor: &MonitorStatus,
    mon_cfg: Option<&MonitorConfig>,
) -> bool {
    select_color_backend(ColorBackendFacts {
        hdr_active: monitor.hdr_active,
        acm_active: monitor.acm_active,
        backend_override: mon_cfg.map_or(BackendOverride::Auto, |c| c.backend_override),
        mhc2_available: false,
        monitor_disabled: false,
    }) == ColorBackendKind::Gdi
}

fn extract_active_profile_from_source(source: &lumos_core::state::OverrideSource) -> Option<&str> {
    match source {
        lumos_core::state::OverrideSource::ManualProfile { name }
        | lumos_core::state::OverrideSource::TimedProfile { name } => Some(name),
        lumos_core::state::OverrideSource::AppRule {
            profile_name: Some(name),
            ..
        } => Some(name),
        _ => None,
    }
}

#[must_use]
pub fn needed_custom_mhc2_key(
    monitor: &MonitorStatus,
    config: &LumosConfig,
    custom_tint_override: Option<&CustomTintConfig>,
) -> Option<CustomMhc2Key> {
    let mon_cfg = config.monitors.get(&monitor.id);
    if !monitor_uses_mhc2(monitor, mon_cfg) {
        return None;
    }

    let tint = custom_tint_override
        .cloned()
        .or_else(|| mon_cfg.map(|c| c.custom_tint.clone()))
        .map(sanitize_custom_tint)?;
    if !tint.enabled {
        return None;
    }

    let expected_rgb = kelvin_to_rgb(f64::from(monitor.current_kelvin));
    let base_rgb = extract_active_profile_from_source(&monitor.override_source)
        .and_then(|name| config.resolve_profile(name))
        .and_then(|prof| prof.tint_rgb)
        .map(|rgb| {
            let safe = |v: f32| {
                if v.is_finite() {
                    v.clamp(0.0, 1.0)
                } else {
                    1.0
                }
            };
            [safe(rgb[0]), safe(rgb[1]), safe(rgb[2])]
        })
        .unwrap_or(expected_rgb);

    let effective_rgb = [
        (base_rgb[0] * tint.r).clamp(0.0, 1.0),
        (base_rgb[1] * tint.g).clamp(0.0, 1.0),
        (base_rgb[2] * tint.b).clamp(0.0, 1.0),
    ];
    let max_diff = (0..3)
        .map(|i| (effective_rgb[i] - expected_rgb[i]).abs())
        .fold(0.0f32, f32::max);
    if max_diff <= 0.002 {
        return None;
    }

    Some(CustomMhc2Key::from_state(
        effective_rgb,
        monitor.software_brightness,
    ))
}

/// Snapshot of the ALS draft fields (#87) taken before a
/// `sync_from_config` pass so changed values can be pushed into the
/// four endpoint inputs (subject to the per-field edit guards).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AlsDraftSnapshot {
    pub als_enabled: bool,
    pub dark_lux: f32,
    pub bright_lux: f32,
    pub min_percent: u8,
    pub max_percent: u8,
}

impl AlsDraftSnapshot {
    #[must_use]
    pub fn from_draft(draft: &MonitorCalibrationDraft) -> Self {
        Self {
            als_enabled: draft.als_enabled,
            dark_lux: draft.als_dark_lux,
            bright_lux: draft.als_bright_lux,
            min_percent: draft.als_min_brightness_percent,
            max_percent: draft.als_max_brightness_percent,
        }
    }
}

/// Pushes changed ALS draft values into the endpoint inputs after a
/// sync pass; a field whose guard suppresses external sync (an
/// in-flight edit) keeps the user's typed text. Visibility is
/// render-only — syncing while hidden keeps the inputs current
/// so values survive the sensor appearing/disappearing.
fn sync_als_inputs(
    entry: &mut MonitorControlEntry,
    prev: &AlsDraftSnapshot,
    window: &mut Window,
    cx: &mut Context<LumosDashboardView>,
) {
    let now = Instant::now();
    if (entry.draft.als_dark_lux - prev.dark_lux).abs() > 1e-4
        && !entry
            .draft
            .als_dark_guard
            .should_suppress_external_sync(now)
    {
        let text = format_als_lux(entry.draft.als_dark_lux);
        entry
            .als_dark_input
            .update(cx, |s, cx| s.set_value(text, window, cx));
    }
    if (entry.draft.als_bright_lux - prev.bright_lux).abs() > 1e-4
        && !entry
            .draft
            .als_bright_guard
            .should_suppress_external_sync(now)
    {
        let text = format_als_lux(entry.draft.als_bright_lux);
        entry
            .als_bright_input
            .update(cx, |s, cx| s.set_value(text, window, cx));
    }
    if entry.draft.als_min_brightness_percent != prev.min_percent
        && !entry.draft.als_min_guard.should_suppress_external_sync(now)
    {
        let text = entry.draft.als_min_brightness_percent.to_string();
        entry
            .als_min_input
            .update(cx, |s, cx| s.set_value(text, window, cx));
    }
    if entry.draft.als_max_brightness_percent != prev.max_percent
        && !entry.draft.als_max_guard.should_suppress_external_sync(now)
    {
        let text = entry.draft.als_max_brightness_percent.to_string();
        entry
            .als_max_input
            .update(cx, |s, cx| s.set_value(text, window, cx));
    }
}

pub fn reconcile_monitor_drafts(
    drafts: &mut BTreeMap<String, MonitorCalibrationDraft>,
    status: Option<&DaemonStatus>,
    config: Option<&LumosConfig>,
    now: Instant,
) -> Vec<String> {
    let Some(st) = status else {
        drafts.clear();
        return Vec::new();
    };

    let active_ids: std::collections::BTreeSet<&str> =
        st.monitors.iter().map(|m| m.id.as_str()).collect();
    drafts.retain(|id, _| active_ids.contains(id.as_str()));

    let mut changed_ids = Vec::new();
    for mon in &st.monitors {
        let mon_cfg = config.and_then(|c| c.monitors.get(&mon.id));
        if let Some(existing) = drafts.get_mut(&mon.id) {
            let from_config = existing.sync_from_config(mon_cfg, now);
            let from_status = existing.sync_generic_from_status(mon, now);
            if from_config || from_status {
                changed_ids.push(mon.id.clone());
            }
        } else {
            drafts.insert(
                mon.id.clone(),
                MonitorCalibrationDraft::from_config(mon_cfg),
            );
            changed_ids.push(mon.id.clone());
        }
    }
    changed_ids
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CustomMhc2Prompt {
    pub monitor_id: String,
    pub friendly_name: String,
    pub key: CustomMhc2Key,
}

struct MonitorControlEntry {
    draft: MonitorCalibrationDraft,
    name_input: Entity<InputState>,
    kelvin_offset_slider: Entity<SliderState>,
    brightness_offset_slider: Entity<SliderState>,
    tint_sliders: [Entity<SliderState>; 3],
    rgb_gain_sliders: [Entity<SliderState>; 3],
    /// Generic VCP sliders by code (#67), created at entry creation and
    /// lazily for features added while this entry stays alive.
    generic_sliders: BTreeMap<u8, Entity<SliderState>>,
    generic_code_input: Entity<InputState>,
    generic_label_input: Entity<InputState>,
    brightness_vcp_input: Entity<InputState>,
    contrast_slider: Entity<SliderState>,
    hw_range_low_slider: Entity<SliderState>,
    hw_range_high_slider: Entity<SliderState>,
    hw_curve_input_sliders: [Entity<SliderState>; MAX_CURVE_POINTS],
    hw_curve_output_sliders: [Entity<SliderState>; MAX_CURVE_POINTS],
    /// ALS endpoint inputs (#87), seeded from the draft on entry
    /// creation and synced from it while the section is visible.
    als_dark_input: Entity<InputState>,
    als_bright_input: Entity<InputState>,
    als_min_input: Entity<InputState>,
    als_max_input: Entity<InputState>,
    /// Last ALS commit/feedback marker (#87): validation messages from
    /// the most recent Apply; cleared on the next commit.
    als_feedback: Option<String>,
    _subscriptions: Vec<Subscription>,
}

/// Persistent GPUI state for all active monitors on the Dashboard **Displays** tab.
#[derive(Default)]
pub(crate) struct DisplaysTabState {
    monitors: BTreeMap<String, MonitorControlEntry>,
    pending_custom_prompt: Option<CustomMhc2Prompt>,
}

impl DisplaysTabState {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn sync_from_state(
        &mut self,
        status: Option<&DaemonStatus>,
        config: Option<&LumosConfig>,
        shared: &Entity<UiSharedState>,
        window: &mut Window,
        cx: &mut Context<LumosDashboardView>,
    ) {
        let Some(st) = status else {
            self.monitors.clear();
            self.pending_custom_prompt = None;
            return;
        };

        let active_ids: std::collections::BTreeSet<&str> =
            st.monitors.iter().map(|m| m.id.as_str()).collect();
        self.monitors
            .retain(|id, _| active_ids.contains(id.as_str()));

        let now = Instant::now();
        let mut needed_filenames = Vec::new();

        for mon in &st.monitors {
            let mon_cfg = config.and_then(|c| c.monitors.get(&mon.id));
            if let Some(cfg) = config
                && let Some(key) = needed_custom_mhc2_key(mon, cfg, None)
            {
                needed_filenames.push(key.filename());
            }

            if let Some(entry) = self.monitors.get_mut(&mon.id) {
                let prev_k = entry.draft.kelvin_offset;
                let prev_b = entry.draft.brightness_offset;
                let prev_tint = entry.draft.custom_tint.clone();
                let prev_gain = entry.draft.hardware_rgb_gain;
                let prev_generic = entry.draft.generic_percents.clone();
                let prev_contrast_slider = entry.draft.contrast_slider_value();
                let prev_range = (entry.draft.hw_range_low, entry.draft.hw_range_high);
                let prev_curve = entry.draft.hw_curve.clone();
                let prev_als = AlsDraftSnapshot::from_draft(&entry.draft);
                let synced = entry.draft.sync_from_config(mon_cfg, now);
                let generic_synced = entry.draft.sync_generic_from_status(mon, now);
                let contrast_synced = entry.draft.sync_contrast_from_status(mon, now);
                if synced || generic_synced || contrast_synced {
                    if entry.draft.kelvin_offset != prev_k {
                        let val = entry.draft.kelvin_offset as f32;
                        entry
                            .kelvin_offset_slider
                            .update(cx, |s, cx| s.set_value(val, window, cx));
                    }
                    if entry.draft.brightness_offset != prev_b {
                        let val = entry.draft.brightness_offset as f32;
                        entry
                            .brightness_offset_slider
                            .update(cx, |s, cx| s.set_value(val, window, cx));
                    }
                    let next_chs = [
                        entry.draft.custom_tint.r,
                        entry.draft.custom_tint.g,
                        entry.draft.custom_tint.b,
                    ];
                    let prev_chs = [prev_tint.r, prev_tint.g, prev_tint.b];
                    for ch in 0..3 {
                        if (next_chs[ch] - prev_chs[ch]).abs() > 1e-4 {
                            let val = next_chs[ch];
                            entry.tint_sliders[ch].update(cx, |s, cx| s.set_value(val, window, cx));
                        }
                    }
                    for ch in 0..3 {
                        let channel = RgbChannel::ALL[ch];
                        if entry.draft.hardware_rgb_gain.get(channel) != prev_gain.get(channel) {
                            let val = f32::from(entry.draft.hardware_rgb_gain.get(channel));
                            entry.rgb_gain_sliders[ch]
                                .update(cx, |s, cx| s.set_value(val, window, cx));
                        }
                    }
                    // Generic VCP sliders (#67): create entities lazily for
                    // features added since entry creation, sync values, and
                    // prune sliders for removed features.
                    let feature_codes: Vec<u8> = entry
                        .draft
                        .generic_vcp_features
                        .iter()
                        .map(|f| f.code)
                        .collect();
                    for code in &feature_codes {
                        if !entry.generic_sliders.contains_key(code) {
                            let start = f32::from(
                                entry
                                    .draft
                                    .generic_percents
                                    .get(code)
                                    .copied()
                                    .unwrap_or(50),
                            );
                            let slider = cx.new(move |_| {
                                SliderState::new()
                                    .min(0.0)
                                    .max(100.0)
                                    .step(1.0)
                                    .default_value(start)
                            });
                            let id_lazy = mon.id.clone();
                            let code_copy = *code;
                            entry._subscriptions.push(cx.subscribe_in(
                                &slider,
                                window,
                                move |view, _, event: &SliderEvent, _window, cx| {
                                    Self::on_generic_slider_event(
                                        view, &id_lazy, code_copy, event, cx,
                                    );
                                },
                            ));
                            entry.generic_sliders.insert(*code, slider);
                        }
                        let cur = entry
                            .draft
                            .generic_percents
                            .get(code)
                            .copied()
                            .unwrap_or(50);
                        if prev_generic.get(code).copied() != Some(cur)
                            && let Some(slider) = entry.generic_sliders.get(code)
                        {
                            slider.update(cx, |s, cx| s.set_value(f32::from(cur), window, cx));
                        }
                    }
                    entry
                        .generic_sliders
                        .retain(|code, _| feature_codes.contains(code));
                    let brightness_text =
                        entry.draft.brightness_vcp.map_or_else(String::new, |code| {
                            lumos_core::color_backend::format_vcp_code(code as u8)
                        });
                    if entry.brightness_vcp_input.read(cx).value() != brightness_text {
                        entry
                            .brightness_vcp_input
                            .update(cx, |s, cx| s.set_value(brightness_text, window, cx));
                    }
                    if entry.draft.contrast_slider_value() != prev_contrast_slider
                        && let Some(val) = entry.draft.contrast_slider_value()
                    {
                        entry
                            .contrast_slider
                            .update(cx, |s, cx| s.set_value(f32::from(val), window, cx));
                    }
                    if entry.draft.hw_range_low != prev_range.0 {
                        let val = f32::from(entry.draft.hw_range_low);
                        entry
                            .hw_range_low_slider
                            .update(cx, |s, cx| s.set_value(val, window, cx));
                    }
                    if entry.draft.hw_range_high != prev_range.1 {
                        let val = f32::from(entry.draft.hw_range_high);
                        entry
                            .hw_range_high_slider
                            .update(cx, |s, cx| s.set_value(val, window, cx));
                    }
                    if entry.draft.hw_curve != prev_curve {
                        refresh_curve_sliders(entry, window, cx);
                    }
                    sync_als_inputs(entry, &prev_als, window, cx);
                }
            } else {
                let initial_name = mon_cfg.map_or("", |c| c.display_name.trim());
                let entry = Self::create_monitor_entry(
                    &mon.id,
                    mon_cfg,
                    initial_name,
                    mon.hardware_contrast_percent,
                    window,
                    cx,
                );
                self.monitors.insert(mon.id.clone(), entry);
            }
        }

        if !needed_filenames.is_empty() {
            shared.update(cx, |s, cx| {
                s.ensure_custom_mhc2_checked(needed_filenames, cx);
            });
        }

        if let Some(prompt) = &mut self.pending_custom_prompt {
            let next_key = config.and_then(|cfg| {
                st.monitors
                    .iter()
                    .find(|m| m.id == prompt.monitor_id)
                    .and_then(|m| needed_custom_mhc2_key(m, cfg, None))
            });
            if let Some(key) = next_key {
                let installed = shared
                    .read(cx)
                    .custom_mhc2_installed
                    .get(&key.filename())
                    .copied()
                    .unwrap_or(false);
                if installed {
                    self.pending_custom_prompt = None;
                } else {
                    prompt.key = key;
                }
            } else {
                self.pending_custom_prompt = None;
            }
        }
    }

    fn create_monitor_entry(
        monitor_id: &str,
        mon_cfg: Option<&MonitorConfig>,
        initial_display_name: &str,
        live_contrast_percent: Option<u8>,
        window: &mut Window,
        cx: &mut Context<LumosDashboardView>,
    ) -> MonitorControlEntry {
        let mut draft = MonitorCalibrationDraft::from_config(mon_cfg);
        let name_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Display name (empty = friendly name)")
                .default_value(initial_display_name.to_owned())
        });

        let kelvin_offset_slider = cx.new(|_| {
            SliderState::new()
                .min(MIN_KELVIN_OFFSET as f32)
                .max(MAX_KELVIN_OFFSET as f32)
                .step(50.0)
                .default_value(draft.kelvin_offset as f32)
        });
        let brightness_offset_slider = cx.new(|_| {
            SliderState::new()
                .min(MIN_BRIGHTNESS_OFFSET as f32)
                .max(MAX_BRIGHTNESS_OFFSET as f32)
                .step(1.0)
                .default_value(draft.brightness_offset as f32)
        });
        let tint_r = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(1.0)
                .step(0.01)
                .default_value(draft.custom_tint.r)
        });
        let tint_g = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(1.0)
                .step(0.01)
                .default_value(draft.custom_tint.g)
        });
        let tint_b = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(1.0)
                .step(0.01)
                .default_value(draft.custom_tint.b)
        });
        let mut rgb_gain_sliders = Vec::with_capacity(3);
        for gain_ch in draft.hardware_rgb_gain.0 {
            rgb_gain_sliders.push(cx.new(move |_| {
                SliderState::new()
                    .min(0.0)
                    .max(100.0)
                    .step(1.0)
                    .default_value(f32::from(gain_ch))
            }));
        }
        let rgb_gain_sliders: [Entity<SliderState>; 3] =
            rgb_gain_sliders.try_into().expect("three gain sliders");
        let contrast_seed = draft.seeded_contrast_value(live_contrast_percent);
        draft.seeded_contrast_slider = Some(contrast_seed);
        let contrast_slider = cx.new(move |_| {
            SliderState::new()
                .min(0.0)
                .max(100.0)
                .step(1.0)
                .default_value(f32::from(contrast_seed))
        });

        let hw_range_low_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(100.0)
                .step(1.0)
                .default_value(f32::from(draft.hw_range_low))
        });
        let hw_range_high_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(100.0)
                .step(1.0)
                .default_value(f32::from(draft.hw_range_high))
        });
        let mut hw_curve_input_sliders = Vec::with_capacity(MAX_CURVE_POINTS);
        let mut hw_curve_output_sliders = Vec::with_capacity(MAX_CURVE_POINTS);
        for idx in 0..MAX_CURVE_POINTS {
            let point = draft.hw_curve.points().get(idx).copied();
            hw_curve_input_sliders.push(cx.new(move |_| {
                SliderState::new()
                    .min(0.0)
                    .max(100.0)
                    .step(1.0)
                    .default_value(point.map_or(50.0, |p| f32::from(p.input)))
            }));
            hw_curve_output_sliders.push(cx.new(move |_| {
                SliderState::new()
                    .min(0.0)
                    .max(100.0)
                    .step(1.0)
                    .default_value(point.map_or(50.0, |p| f32::from(p.output)))
            }));
        }
        let hw_curve_input_sliders: [Entity<SliderState>; MAX_CURVE_POINTS] =
            hw_curve_input_sliders
                .try_into()
                .expect("five curve input sliders");
        let hw_curve_output_sliders: [Entity<SliderState>; MAX_CURVE_POINTS] =
            hw_curve_output_sliders
                .try_into()
                .expect("five curve output sliders");

        let mut generic_sliders: BTreeMap<u8, Entity<SliderState>> = BTreeMap::new();
        for feature in &draft.generic_vcp_features {
            let start = f32::from(
                draft
                    .generic_percents
                    .get(&feature.code)
                    .copied()
                    .unwrap_or(50),
            );
            let slider = cx.new(move |_| {
                SliderState::new()
                    .min(0.0)
                    .max(100.0)
                    .step(1.0)
                    .default_value(start)
            });
            generic_sliders.insert(feature.code, slider);
        }
        let generic_code_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("VCP code (e.g. 0x62)"));
        let generic_label_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Label (optional)"));
        let brightness_vcp_text = draft.brightness_vcp.map_or_else(String::new, |code| {
            lumos_core::color_backend::format_vcp_code(code as u8)
        });
        let brightness_vcp_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("0x10 = luminance (default)")
                .default_value(brightness_vcp_text.clone())
        });
        let als_dark_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Dark lux")
                .default_value(format_als_lux(draft.als_dark_lux))
        });
        let als_bright_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Bright lux")
                .default_value(format_als_lux(draft.als_bright_lux))
        });
        let als_min_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Min %")
                .default_value(draft.als_min_brightness_percent.to_string())
        });
        let als_max_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Max %")
                .default_value(draft.als_max_brightness_percent.to_string())
        });

        let mut subscriptions = Vec::new();

        let id_k = monitor_id.to_owned();
        subscriptions.push(cx.subscribe_in(
            &kelvin_offset_slider,
            window,
            move |view, _, event: &SliderEvent, _window, cx| {
                Self::on_kelvin_slider_event(view, &id_k, event, cx);
            },
        ));

        let id_b = monitor_id.to_owned();
        subscriptions.push(cx.subscribe_in(
            &brightness_offset_slider,
            window,
            move |view, _, event: &SliderEvent, _window, cx| {
                Self::on_brightness_slider_event(view, &id_b, event, cx);
            },
        ));

        let id_n = monitor_id.to_owned();
        subscriptions.push(cx.subscribe_in(
            &name_input,
            window,
            move |view, _, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    Self::on_commit_monitor_name(view, &id_n, cx);
                }
            },
        ));

        for (channel, slider) in rgb_gain_sliders.iter().enumerate() {
            let id_g = monitor_id.to_owned();
            subscriptions.push(cx.subscribe_in(
                slider,
                window,
                move |view, _, event: &SliderEvent, _window, cx| {
                    Self::on_rgb_gain_slider_event(view, &id_g, channel, event, cx);
                },
            ));
        }

        for (code, slider) in &generic_sliders {
            let id_gen = monitor_id.to_owned();
            let code_copy = *code;
            subscriptions.push(cx.subscribe_in(
                slider,
                window,
                move |view, _, event: &SliderEvent, _window, cx| {
                    Self::on_generic_slider_event(view, &id_gen, code_copy, event, cx);
                },
            ));
        }

        let id_c = monitor_id.to_owned();
        subscriptions.push(cx.subscribe_in(
            &contrast_slider,
            window,
            move |view, _, event: &SliderEvent, _window, cx| {
                Self::on_contrast_slider_event(view, &id_c, event, cx);
            },
        ));

        let id_rl = monitor_id.to_owned();
        subscriptions.push(cx.subscribe_in(
            &hw_range_low_slider,
            window,
            move |view, _, event: &SliderEvent, _window, cx| {
                Self::on_hw_range_slider_event(view, &id_rl, true, event, cx);
            },
        ));
        let id_rh = monitor_id.to_owned();
        subscriptions.push(cx.subscribe_in(
            &hw_range_high_slider,
            window,
            move |view, _, event: &SliderEvent, _window, cx| {
                Self::on_hw_range_slider_event(view, &id_rh, false, event, cx);
            },
        ));

        for (idx, slider) in hw_curve_input_sliders.iter().enumerate() {
            let id_ci = monitor_id.to_owned();
            subscriptions.push(cx.subscribe_in(
                slider,
                window,
                move |view, _, event: &SliderEvent, _window, cx| {
                    Self::on_hw_curve_slider_event(view, &id_ci, idx, true, event, cx);
                },
            ));
        }
        for (idx, slider) in hw_curve_output_sliders.iter().enumerate() {
            let id_co = monitor_id.to_owned();
            subscriptions.push(cx.subscribe_in(
                slider,
                window,
                move |view, _, event: &SliderEvent, _window, cx| {
                    Self::on_hw_curve_slider_event(view, &id_co, idx, false, event, cx);
                },
            ));
        }

        let id_add_code = monitor_id.to_owned();
        subscriptions.push(cx.subscribe_in(
            &generic_code_input,
            window,
            move |view, _, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    Self::on_add_generic_feature(view, &id_add_code, cx);
                }
            },
        ));
        let id_add_label = monitor_id.to_owned();
        subscriptions.push(cx.subscribe_in(
            &generic_label_input,
            window,
            move |view, _, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    Self::on_add_generic_feature(view, &id_add_label, cx);
                }
            },
        ));
        let id_brightness = monitor_id.to_owned();
        subscriptions.push(cx.subscribe_in(
            &brightness_vcp_input,
            window,
            move |view, _, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    Self::on_commit_brightness_vcp(view, &id_brightness, cx);
                }
            },
        ));

        for field in [
            AlsEndpointField::DarkLux,
            AlsEndpointField::BrightLux,
            AlsEndpointField::MinPercent,
            AlsEndpointField::MaxPercent,
        ] {
            let als_input = match field {
                AlsEndpointField::DarkLux => &als_dark_input,
                AlsEndpointField::BrightLux => &als_bright_input,
                AlsEndpointField::MinPercent => &als_min_input,
                AlsEndpointField::MaxPercent => &als_max_input,
            };
            let id_als = monitor_id.to_owned();
            subscriptions.push(cx.subscribe_in(
                als_input,
                window,
                move |view, _, event: &InputEvent, _window, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        Self::on_commit_als_endpoint(view, &id_als, field, cx);
                    }
                },
            ));
        }

        let tint_sliders = [tint_r, tint_g, tint_b];
        for (channel, slider) in tint_sliders.iter().enumerate() {
            let id_t = monitor_id.to_owned();
            subscriptions.push(cx.subscribe_in(
                slider,
                window,
                move |view, _, event: &SliderEvent, _window, cx| {
                    Self::on_tint_slider_event(view, &id_t, channel, event, cx);
                },
            ));
        }

        MonitorControlEntry {
            draft,
            name_input,
            kelvin_offset_slider,
            brightness_offset_slider,
            tint_sliders,
            rgb_gain_sliders,
            generic_sliders,
            generic_code_input,
            generic_label_input,
            brightness_vcp_input,
            contrast_slider,
            hw_range_low_slider,
            hw_range_high_slider,
            hw_curve_input_sliders,
            hw_curve_output_sliders,
            als_dark_input,
            als_bright_input,
            als_min_input,
            als_max_input,
            als_feedback: None,
            _subscriptions: subscriptions,
        }
    }

    fn load_monitor_config_and_name(
        view: &LumosDashboardView,
        monitor_id: &str,
        cx: &gpui_kit::gpui::App,
    ) -> Option<(LumosConfig, String)> {
        let s = view.shared_entity().read(cx);
        let cfg = s.config.clone()?;
        let name = monitor_friendly_name(s.status.as_ref(), &cfg, monitor_id);
        Some((cfg, name))
    }

    fn commit_optimistic_monitor_patch(
        view: &mut LumosDashboardView,
        monitor_id: &str,
        updated: MonitorConfig,
        patch: Value,
        cx: &mut Context<LumosDashboardView>,
    ) {
        view.shared_entity().update(cx, |s, _| {
            apply_optimistic_monitor_config(&mut s.config, monitor_id, updated);
        });
        view.send_config_patch(patch, cx);
    }

    fn on_kelvin_slider_event(
        view: &mut LumosDashboardView,
        monitor_id: &str,
        event: &SliderEvent,
        cx: &mut Context<LumosDashboardView>,
    ) {
        let now = Instant::now();
        match event {
            SliderEvent::Change(val) => {
                if let Some(entry) = view.displays.monitors.get_mut(monitor_id) {
                    entry.draft.on_kelvin_offset_change(val.start(), now);
                    cx.notify();
                }
            }
            SliderEvent::Release(val) => {
                let Some((cfg, friendly_name)) =
                    Self::load_monitor_config_and_name(view, monitor_id, cx)
                else {
                    return;
                };
                let Some(entry) = view.displays.monitors.get_mut(monitor_id) else {
                    return;
                };
                let patch = entry.draft.on_kelvin_offset_release(
                    val.start(),
                    now,
                    &cfg,
                    monitor_id,
                    &friendly_name,
                );
                let mut updated = monitor_config_base(&cfg, monitor_id, &friendly_name);
                updated.kelvin_offset = entry.draft.kelvin_offset;
                Self::commit_optimistic_monitor_patch(view, monitor_id, updated, patch, cx);
            }
        }
    }

    fn on_brightness_slider_event(
        view: &mut LumosDashboardView,
        monitor_id: &str,
        event: &SliderEvent,
        cx: &mut Context<LumosDashboardView>,
    ) {
        let now = Instant::now();
        match event {
            SliderEvent::Change(val) => {
                if let Some(entry) = view.displays.monitors.get_mut(monitor_id) {
                    entry.draft.on_brightness_offset_change(val.start(), now);
                    cx.notify();
                }
            }
            SliderEvent::Release(val) => {
                let Some((cfg, friendly_name)) =
                    Self::load_monitor_config_and_name(view, monitor_id, cx)
                else {
                    return;
                };
                let Some(entry) = view.displays.monitors.get_mut(monitor_id) else {
                    return;
                };
                let patch = entry.draft.on_brightness_offset_release(
                    val.start(),
                    now,
                    &cfg,
                    monitor_id,
                    &friendly_name,
                );
                let mut updated = monitor_config_base(&cfg, monitor_id, &friendly_name);
                updated.brightness_offset = entry.draft.brightness_offset;
                Self::commit_optimistic_monitor_patch(view, monitor_id, updated, patch, cx);
            }
        }
    }

    fn on_tint_slider_event(
        view: &mut LumosDashboardView,
        monitor_id: &str,
        channel: usize,
        event: &SliderEvent,
        cx: &mut Context<LumosDashboardView>,
    ) {
        let now = Instant::now();
        match event {
            SliderEvent::Change(val) => {
                if let Some(entry) = view.displays.monitors.get_mut(monitor_id) {
                    entry
                        .draft
                        .on_tint_channel_change(channel, val.start(), now);
                    cx.notify();
                }
            }
            SliderEvent::Release(val) => {
                let Some((cfg, friendly_name)) =
                    Self::load_monitor_config_and_name(view, monitor_id, cx)
                else {
                    return;
                };
                let Some(entry) = view.displays.monitors.get_mut(monitor_id) else {
                    return;
                };
                let patch = entry.draft.on_tint_channel_release(
                    channel,
                    val.start(),
                    now,
                    &cfg,
                    monitor_id,
                    &friendly_name,
                );
                let tint = entry.draft.custom_tint.clone();
                let mut updated = monitor_config_base(&cfg, monitor_id, &friendly_name);
                updated.custom_tint = tint.clone();
                view.shared_entity().update(cx, |s, _| {
                    apply_optimistic_monitor_config(&mut s.config, monitor_id, updated);
                });
                Self::maybe_prompt_custom_mhc2(view, monitor_id, &friendly_name, Some(&tint), cx);
                view.send_config_patch(patch, cx);
            }
        }
    }

    fn on_rgb_gain_slider_event(
        view: &mut LumosDashboardView,
        monitor_id: &str,
        channel: usize,
        event: &SliderEvent,
        cx: &mut Context<LumosDashboardView>,
    ) {
        let now = Instant::now();
        match event {
            SliderEvent::Change(val) => {
                if let Some(entry) = view.displays.monitors.get_mut(monitor_id) {
                    entry.draft.on_rgb_gain_change(channel, val.start(), now);
                    cx.notify();
                }
            }
            SliderEvent::Release(val) => {
                let Some((cfg, friendly_name)) =
                    Self::load_monitor_config_and_name(view, monitor_id, cx)
                else {
                    return;
                };
                let Some(entry) = view.displays.monitors.get_mut(monitor_id) else {
                    return;
                };
                let patch = entry.draft.on_rgb_gain_release(
                    channel,
                    val.start(),
                    now,
                    &cfg,
                    monitor_id,
                    &friendly_name,
                );
                let mut updated = monitor_config_base(&cfg, monitor_id, &friendly_name);
                updated.hardware_rgb_gain = entry.draft.hardware_rgb_gain;
                Self::commit_optimistic_monitor_patch(view, monitor_id, updated, patch, cx);
            }
        }
    }

    fn on_generic_slider_event(
        view: &mut LumosDashboardView,
        monitor_id: &str,
        code: u8,
        event: &SliderEvent,
        cx: &mut Context<LumosDashboardView>,
    ) {
        let now = Instant::now();
        match event {
            SliderEvent::Change(val) => {
                if let Some(entry) = view.displays.monitors.get_mut(monitor_id) {
                    entry.draft.on_generic_change(code, val.start(), now);
                    cx.notify();
                }
            }
            SliderEvent::Release(val) => {
                let percent = {
                    let Some(entry) = view.displays.monitors.get_mut(monitor_id) else {
                        return;
                    };
                    entry.draft.on_generic_release(code, val.start(), now)
                };
                let Some(percent) = percent else { return };
                view.shared_entity().update(cx, |s, _| {
                    s.send_ipc(UiCommand::SetGenericVcp(SetGenericVcpParams {
                        monitor_id: monitor_id.to_owned(),
                        code,
                        percent,
                        interactive: true,
                    }));
                });
                cx.notify();
            }
        }
    }

    fn on_contrast_slider_event(
        view: &mut LumosDashboardView,
        monitor_id: &str,
        event: &SliderEvent,
        cx: &mut Context<LumosDashboardView>,
    ) {
        let now = Instant::now();
        match event {
            SliderEvent::Change(val) => {
                if let Some(entry) = view.displays.monitors.get_mut(monitor_id) {
                    entry.draft.on_contrast_change(val.start(), now);
                    cx.notify();
                }
            }
            SliderEvent::Release(val) => {
                let Some((cfg, friendly_name)) =
                    Self::load_monitor_config_and_name(view, monitor_id, cx)
                else {
                    return;
                };
                let Some(entry) = view.displays.monitors.get_mut(monitor_id) else {
                    return;
                };
                let patch = entry.draft.on_contrast_release(
                    val.start(),
                    now,
                    &cfg,
                    monitor_id,
                    &friendly_name,
                );
                let mut updated = monitor_config_base(&cfg, monitor_id, &friendly_name);
                updated.hardware_contrast_percent = entry.draft.hardware_contrast_percent;
                Self::commit_optimistic_monitor_patch(view, monitor_id, updated, patch, cx);
            }
        }
    }

    fn on_add_generic_feature(
        view: &mut LumosDashboardView,
        monitor_id: &str,
        cx: &mut Context<LumosDashboardView>,
    ) {
        let Some((cfg, friendly_name)) = Self::load_monitor_config_and_name(view, monitor_id, cx)
        else {
            return;
        };
        let (code_raw, label_raw) = {
            let Some(entry) = view.displays.monitors.get(monitor_id) else {
                return;
            };
            (
                entry.generic_code_input.read(cx).value().to_string(),
                entry.generic_label_input.read(cx).value().to_string(),
            )
        };
        let Some(code) = lumos_core::color_backend::parse_vcp_code_hex(&code_raw) else {
            return;
        };
        let code = code as u8;
        // Capability gate (#67): only panel-reported, non-denylisted codes
        // may be added; unknown caps mean "not yet probed" — wait.
        let eligible = {
            let s = view.shared_entity().read(cx);
            s.status
                .as_ref()
                .and_then(|st| st.monitors.iter().find(|m| m.id == monitor_id))
                .and_then(|m| m.ddc_capabilities.as_ref())
                .is_some_and(|caps| {
                    matches!(
                        lumos_core::color_backend::generic_vcp_eligibility(code, caps),
                        lumos_core::color_backend::GenericVcpEligibility::Eligible { .. }
                    )
                })
        };
        if !eligible {
            return;
        }
        let features = {
            let Some(entry) = view.displays.monitors.get_mut(monitor_id) else {
                return;
            };
            if !entry.draft.add_generic_feature(code, &label_raw) {
                return;
            }
            entry.draft.generic_vcp_features.clone()
        };
        let patch =
            build_monitor_generic_vcp_features_patch(&cfg, monitor_id, &friendly_name, &features);
        let mut updated = monitor_config_base(&cfg, monitor_id, &friendly_name);
        updated.generic_vcp_features = features;
        Self::commit_optimistic_monitor_patch(view, monitor_id, updated, patch, cx);
    }

    fn on_remove_generic_feature(
        view: &mut LumosDashboardView,
        monitor_id: &str,
        code: u8,
        cx: &mut Context<LumosDashboardView>,
    ) {
        let Some((cfg, friendly_name)) = Self::load_monitor_config_and_name(view, monitor_id, cx)
        else {
            return;
        };
        let features = {
            let Some(entry) = view.displays.monitors.get_mut(monitor_id) else {
                return;
            };
            if !entry.draft.remove_generic_feature(code) {
                return;
            }
            entry.draft.generic_vcp_features.clone()
        };
        let patch =
            build_monitor_generic_vcp_features_patch(&cfg, monitor_id, &friendly_name, &features);
        let mut updated = monitor_config_base(&cfg, monitor_id, &friendly_name);
        updated.generic_vcp_features = features;
        Self::commit_optimistic_monitor_patch(view, monitor_id, updated, patch, cx);
    }

    fn on_commit_brightness_vcp(
        view: &mut LumosDashboardView,
        monitor_id: &str,
        cx: &mut Context<LumosDashboardView>,
    ) {
        let Some((cfg, friendly_name)) = Self::load_monitor_config_and_name(view, monitor_id, cx)
        else {
            return;
        };
        let raw = {
            let Some(entry) = view.displays.monitors.get(monitor_id) else {
                return;
            };
            entry.brightness_vcp_input.read(cx).value().to_string()
        };
        let Some(override_code) = lumos_core::color_backend::parse_brightness_vcp_hex(&raw) else {
            return;
        };
        if let Some(entry) = view.displays.monitors.get_mut(monitor_id) {
            entry.draft.brightness_vcp = override_code;
        }
        let patch =
            build_monitor_brightness_vcp_patch(&cfg, monitor_id, &friendly_name, override_code);
        let mut updated = monitor_config_base(&cfg, monitor_id, &friendly_name);
        updated.brightness_vcp = override_code;
        Self::commit_optimistic_monitor_patch(view, monitor_id, updated, patch, cx);
    }

    fn on_reset_rgb_gain(
        view: &mut LumosDashboardView,
        monitor_id: &str,
        window: &mut Window,
        cx: &mut Context<LumosDashboardView>,
    ) {
        let Some((cfg, friendly_name)) = Self::load_monitor_config_and_name(view, monitor_id, cx)
        else {
            return;
        };
        if let Some(entry) = view.displays.monitors.get_mut(monitor_id) {
            entry.draft.hardware_rgb_gain = RgbGainPercent::NEUTRAL;
            entry.draft.reset_guards();
            for slider in &entry.rgb_gain_sliders {
                slider.update(cx, |s, cx| s.set_value(100.0, window, cx));
            }
        }
        let patch = lumos_core::config_intent::build_monitor_rgb_gain_patch(
            &cfg,
            monitor_id,
            &friendly_name,
            RgbGainPercent::NEUTRAL,
        );
        let mut updated = monitor_config_base(&cfg, monitor_id, &friendly_name);
        updated.hardware_rgb_gain = RgbGainPercent::NEUTRAL;
        Self::commit_optimistic_monitor_patch(view, monitor_id, updated, patch, cx);
    }

    /// One-shot discrete reads (#66): forwarded to the daemon IPC worker;
    /// the daemon queues the read on its hardware worker, so no DDC/CI
    /// traffic ever touches this UI thread.
    fn on_read_input_source(
        view: &mut LumosDashboardView,
        monitor_id: &str,
        cx: &mut Context<LumosDashboardView>,
    ) {
        view.shared_entity().update(cx, |s, _| {
            s.send_ipc(UiCommand::GetInputSource(GetInputSourceParams {
                monitor_id: monitor_id.to_owned(),
            }));
        });
        cx.notify();
    }

    fn on_set_input_source(
        view: &mut LumosDashboardView,
        monitor_id: &str,
        value: u8,
        cx: &mut Context<LumosDashboardView>,
    ) {
        view.shared_entity().update(cx, |s, _| {
            s.send_ipc(UiCommand::SetInputSource(SetInputSourceParams {
                monitor_id: monitor_id.to_owned(),
                value,
            }));
        });
        cx.notify();
    }

    fn on_read_color_preset(
        view: &mut LumosDashboardView,
        monitor_id: &str,
        cx: &mut Context<LumosDashboardView>,
    ) {
        view.shared_entity().update(cx, |s, _| {
            s.send_ipc(UiCommand::GetColorPreset(GetColorPresetParams {
                monitor_id: monitor_id.to_owned(),
            }));
        });
        cx.notify();
    }

    fn on_set_color_preset(
        view: &mut LumosDashboardView,
        monitor_id: &str,
        value: u8,
        cx: &mut Context<LumosDashboardView>,
    ) {
        view.shared_entity().update(cx, |s, _| {
            s.send_ipc(UiCommand::SetColorPreset(SetColorPresetParams {
                monitor_id: monitor_id.to_owned(),
                value,
            }));
        });
        cx.notify();
        cx.notify();
    }

    fn on_hw_range_slider_event(
        view: &mut LumosDashboardView,
        monitor_id: &str,
        is_low: bool,
        event: &SliderEvent,
        cx: &mut Context<LumosDashboardView>,
    ) {
        let now = Instant::now();
        match event {
            SliderEvent::Change(val) => {
                if let Some(entry) = view.displays.monitors.get_mut(monitor_id) {
                    entry.draft.on_hw_range_change(is_low, val.start(), now);
                    cx.notify();
                }
            }
            SliderEvent::Release(val) => {
                let Some((cfg, friendly_name)) =
                    Self::load_monitor_config_and_name(view, monitor_id, cx)
                else {
                    return;
                };
                let Some(entry) = view.displays.monitors.get_mut(monitor_id) else {
                    return;
                };
                let patch = entry.draft.on_hw_range_release(
                    is_low,
                    val.start(),
                    now,
                    &cfg,
                    monitor_id,
                    &friendly_name,
                );
                let mut updated = monitor_config_base(&cfg, monitor_id, &friendly_name);
                updated.hardware_brightness_range_low = entry.draft.hw_range_low;
                updated.hardware_brightness_range_high = entry.draft.hw_range_high;
                Self::commit_optimistic_monitor_patch(view, monitor_id, updated, patch, cx);
            }
        }
    }

    fn on_hw_curve_slider_event(
        view: &mut LumosDashboardView,
        monitor_id: &str,
        idx: usize,
        is_input: bool,
        event: &SliderEvent,
        cx: &mut Context<LumosDashboardView>,
    ) {
        let now = Instant::now();
        match event {
            SliderEvent::Change(val) => {
                if let Some(entry) = view.displays.monitors.get_mut(monitor_id) {
                    entry
                        .draft
                        .on_hw_curve_point_change(idx, is_input, val.start(), now);
                    cx.notify();
                }
            }
            SliderEvent::Release(val) => {
                let Some((cfg, friendly_name)) =
                    Self::load_monitor_config_and_name(view, monitor_id, cx)
                else {
                    return;
                };
                let Some(entry) = view.displays.monitors.get_mut(monitor_id) else {
                    return;
                };
                let patch = entry.draft.on_hw_curve_point_release(
                    idx,
                    is_input,
                    val.start(),
                    now,
                    &cfg,
                    monitor_id,
                    &friendly_name,
                );
                let mut updated = monitor_config_base(&cfg, monitor_id, &friendly_name);
                updated.hardware_brightness_curve =
                    sanitize_curve_points(entry.draft.hw_curve.points());
                Self::commit_optimistic_monitor_patch(view, monitor_id, updated, patch, cx);
            }
        }
    }

    fn on_hw_curve_add(
        view: &mut LumosDashboardView,
        monitor_id: &str,
        window: &mut Window,
        cx: &mut Context<LumosDashboardView>,
    ) {
        let Some((cfg, friendly_name)) = Self::load_monitor_config_and_name(view, monitor_id, cx)
        else {
            return;
        };
        let mut added = false;
        if let Some(entry) = view.displays.monitors.get_mut(monitor_id) {
            added = entry.draft.hw_curve_add();
            if added {
                entry.draft.reset_guards();
                refresh_curve_sliders(entry, window, cx);
            }
        }
        if !added {
            return;
        }
        let points = view
            .displays
            .monitors
            .get(monitor_id)
            .map(|e| e.draft.hw_curve.points().to_vec())
            .unwrap_or_default();
        let patch = build_monitor_hw_curve_patch(&cfg, monitor_id, &friendly_name, &points);
        let mut updated = monitor_config_base(&cfg, monitor_id, &friendly_name);
        updated.hardware_brightness_curve = sanitize_curve_points(&points);
        Self::commit_optimistic_monitor_patch(view, monitor_id, updated, patch, cx);
    }

    fn on_hw_curve_remove(
        view: &mut LumosDashboardView,
        monitor_id: &str,
        idx: usize,
        window: &mut Window,
        cx: &mut Context<LumosDashboardView>,
    ) {
        let Some((cfg, friendly_name)) = Self::load_monitor_config_and_name(view, monitor_id, cx)
        else {
            return;
        };
        let mut removed = false;
        if let Some(entry) = view.displays.monitors.get_mut(monitor_id) {
            removed = entry.draft.hw_curve_remove(idx);
            if removed {
                entry.draft.reset_guards();
                refresh_curve_sliders(entry, window, cx);
            }
        }
        if !removed {
            return;
        }
        let points = view
            .displays
            .monitors
            .get(monitor_id)
            .map(|e| e.draft.hw_curve.points().to_vec())
            .unwrap_or_default();
        let patch = build_monitor_hw_curve_patch(&cfg, monitor_id, &friendly_name, &points);
        let mut updated = monitor_config_base(&cfg, monitor_id, &friendly_name);
        updated.hardware_brightness_curve = sanitize_curve_points(&points);
        Self::commit_optimistic_monitor_patch(view, monitor_id, updated, patch, cx);
    }

    fn on_hw_curve_clear(
        view: &mut LumosDashboardView,
        monitor_id: &str,
        window: &mut Window,
        cx: &mut Context<LumosDashboardView>,
    ) {
        let Some((cfg, friendly_name)) = Self::load_monitor_config_and_name(view, monitor_id, cx)
        else {
            return;
        };
        if let Some(entry) = view.displays.monitors.get_mut(monitor_id) {
            entry.draft.hw_curve_clear();
            entry.draft.reset_guards();
            refresh_curve_sliders(entry, window, cx);
        }
        let patch = build_monitor_hw_curve_patch(&cfg, monitor_id, &friendly_name, &[]);
        let mut updated = monitor_config_base(&cfg, monitor_id, &friendly_name);
        updated.hardware_brightness_curve = Vec::new();
        Self::commit_optimistic_monitor_patch(view, monitor_id, updated, patch, cx);
    }

    fn on_reset_hw_range(
        view: &mut LumosDashboardView,
        monitor_id: &str,
        window: &mut Window,
        cx: &mut Context<LumosDashboardView>,
    ) {
        let Some((cfg, friendly_name)) = Self::load_monitor_config_and_name(view, monitor_id, cx)
        else {
            return;
        };
        if let Some(entry) = view.displays.monitors.get_mut(monitor_id) {
            entry.draft.hw_range_reset();
            entry.draft.reset_guards();
            entry
                .hw_range_low_slider
                .update(cx, |s, cx| s.set_value(0.0, window, cx));
            entry
                .hw_range_high_slider
                .update(cx, |s, cx| s.set_value(100.0, window, cx));
        }
        let patch = build_monitor_hw_range_patch(&cfg, monitor_id, &friendly_name, 0, 100);
        let mut updated = monitor_config_base(&cfg, monitor_id, &friendly_name);
        updated.hardware_brightness_range_low = 0;
        updated.hardware_brightness_range_high = 100;
        Self::commit_optimistic_monitor_patch(view, monitor_id, updated, patch, cx);
    }

    fn on_toggle_sync(
        view: &mut LumosDashboardView,
        monitor_id: &str,
        sync: bool,
        cx: &mut Context<LumosDashboardView>,
    ) {
        let Some((cfg, friendly_name)) = Self::load_monitor_config_and_name(view, monitor_id, cx)
        else {
            return;
        };
        let patch = build_monitor_sync_patch(&cfg, monitor_id, &friendly_name, sync);
        let mut updated = monitor_config_base(&cfg, monitor_id, &friendly_name);
        updated.sync_with_master = sync;
        Self::commit_optimistic_monitor_patch(view, monitor_id, updated, patch, cx);
    }

    /// Per-Monitor ALS opt-in toggle (#87). The flag is stored
    /// regardless of sensor visibility; the Ambient Light tier only
    /// drives the Monitor while `[als].mode` is `auto`.
    fn on_toggle_als_enabled(
        view: &mut LumosDashboardView,
        monitor_id: &str,
        enabled: bool,
        cx: &mut Context<LumosDashboardView>,
    ) {
        let Some((cfg, friendly_name)) = Self::load_monitor_config_and_name(view, monitor_id, cx)
        else {
            return;
        };
        if let Some(entry) = view.displays.monitors.get_mut(monitor_id) {
            entry.draft.als_enabled = enabled;
        }
        let patch = lumos_core::config_intent::build_monitor_als_enabled_patch(
            &cfg,
            monitor_id,
            &friendly_name,
            enabled,
        );
        let mut updated = monitor_config_base(&cfg, monitor_id, &friendly_name);
        updated.als_enabled = enabled;
        Self::commit_optimistic_monitor_patch(view, monitor_id, updated, patch, cx);
    }

    /// Commits the ALS endpoint inputs (#87): parses all four,
    /// reports the failing field via the entry feedback line, and
    /// routes the validated bundle through the config-intent patch
    /// builder (which clamps/orders endpoints daemon-side style).
    fn on_commit_als_endpoint(
        view: &mut LumosDashboardView,
        monitor_id: &str,
        _field: AlsEndpointField,
        cx: &mut Context<LumosDashboardView>,
    ) {
        let Some((cfg, friendly_name)) = Self::load_monitor_config_and_name(view, monitor_id, cx)
        else {
            return;
        };
        let raws = {
            let Some(entry) = view.displays.monitors.get(monitor_id) else {
                return;
            };
            (
                entry.als_dark_input.read(cx).value().to_string(),
                entry.als_bright_input.read(cx).value().to_string(),
                entry.als_min_input.read(cx).value().to_string(),
                entry.als_max_input.read(cx).value().to_string(),
            )
        };
        let fields = match parse_als_endpoint_fields(&raws.0, &raws.1, &raws.2, &raws.3) {
            Ok(fields) => fields,
            Err(message) => {
                if let Some(entry) = view.displays.monitors.get_mut(monitor_id) {
                    entry.als_feedback = Some(message);
                }
                cx.notify();
                return;
            }
        };
        let now = Instant::now();
        if let Some(entry) = view.displays.monitors.get_mut(monitor_id) {
            entry.als_feedback = None;
            entry.draft.als_dark_lux = fields.dark_lux;
            entry.draft.als_bright_lux = fields.bright_lux;
            entry.draft.als_min_brightness_percent = fields.min_percent;
            entry.draft.als_max_brightness_percent = fields.max_percent;
            entry.draft.als_dark_guard.on_change(now);
            entry.draft.als_bright_guard.on_change(now);
            entry.draft.als_min_guard.on_change(now);
            entry.draft.als_max_guard.on_change(now);
        }
        let patch = lumos_core::config_intent::build_monitor_als_endpoints_patch(
            &cfg,
            monitor_id,
            &friendly_name,
            Some(fields.dark_lux),
            Some(fields.bright_lux),
            Some(fields.min_percent),
            Some(fields.max_percent),
        );
        let mut updated = monitor_config_base(&cfg, monitor_id, &friendly_name);
        updated.als_dark_lux = fields.dark_lux;
        updated.als_bright_lux = fields.bright_lux;
        updated.als_min_brightness_percent = fields.min_percent;
        updated.als_max_brightness_percent = fields.max_percent;
        Self::commit_optimistic_monitor_patch(view, monitor_id, updated, patch, cx);
    }

    fn on_commit_monitor_name(
        view: &mut LumosDashboardView,
        monitor_id: &str,
        cx: &mut Context<LumosDashboardView>,
    ) {
        let Some((cfg, friendly_name)) = Self::load_monitor_config_and_name(view, monitor_id, cx)
        else {
            return;
        };
        let raw = view
            .displays
            .monitors
            .get(monitor_id)
            .map(|e| e.name_input.read(cx).value().to_string())
            .unwrap_or_default();
        let patch = build_monitor_display_name_patch(&cfg, monitor_id, &friendly_name, &raw);
        let mut updated = monitor_config_base(&cfg, monitor_id, &friendly_name);
        updated.display_name = raw
            .trim()
            .chars()
            .take(lumos_core::config::MAX_MONITOR_DISPLAY_NAME_CHARS)
            .collect();
        Self::commit_optimistic_monitor_patch(view, monitor_id, updated, patch, cx);
    }

    fn on_toggle_hidden(
        view: &mut LumosDashboardView,
        monitor_id: &str,
        hidden: bool,
        cx: &mut Context<LumosDashboardView>,
    ) {
        let Some((cfg, friendly_name)) = Self::load_monitor_config_and_name(view, monitor_id, cx)
        else {
            return;
        };
        let patch = build_monitor_hidden_patch(&cfg, monitor_id, &friendly_name, hidden);
        let mut updated = monitor_config_base(&cfg, monitor_id, &friendly_name);
        updated.hidden = hidden;
        Self::commit_optimistic_monitor_patch(view, monitor_id, updated, patch, cx);
    }

    fn on_toggle_skip_auto_apply(
        view: &mut LumosDashboardView,
        monitor_id: &str,
        skip: bool,
        cx: &mut Context<LumosDashboardView>,
    ) {
        let Some((cfg, friendly_name)) = Self::load_monitor_config_and_name(view, monitor_id, cx)
        else {
            return;
        };
        let patch = build_monitor_skip_auto_apply_patch(&cfg, monitor_id, &friendly_name, skip);
        let mut updated = monitor_config_base(&cfg, monitor_id, &friendly_name);
        updated.skip_auto_apply = skip;
        Self::commit_optimistic_monitor_patch(view, monitor_id, updated, patch, cx);
    }

    fn on_toggle_excluded(
        view: &mut LumosDashboardView,
        monitor_id: &str,
        excluded: bool,
        cx: &mut Context<LumosDashboardView>,
    ) {
        let Some((cfg, friendly_name)) = Self::load_monitor_config_and_name(view, monitor_id, cx)
        else {
            return;
        };
        let patch = build_monitor_excluded_patch(&cfg, monitor_id, &friendly_name, excluded);
        let mut updated = monitor_config_base(&cfg, monitor_id, &friendly_name);
        updated.excluded = excluded;
        Self::commit_optimistic_monitor_patch(view, monitor_id, updated, patch, cx);
    }

    fn on_toggle_block_ddcci(
        view: &mut LumosDashboardView,
        monitor_id: &str,
        block: bool,
        cx: &mut Context<LumosDashboardView>,
    ) {
        let Some((cfg, friendly_name)) = Self::load_monitor_config_and_name(view, monitor_id, cx)
        else {
            return;
        };
        let patch = build_monitor_block_ddcci_patch(&cfg, monitor_id, &friendly_name, block);
        let mut updated = monitor_config_base(&cfg, monitor_id, &friendly_name);
        updated.block_ddcci = block;
        Self::commit_optimistic_monitor_patch(view, monitor_id, updated, patch, cx);
    }

    fn on_select_backend_override(
        view: &mut LumosDashboardView,
        monitor_id: &str,
        backend_override: BackendOverride,
        cx: &mut Context<LumosDashboardView>,
    ) {
        let Some((cfg, friendly_name)) = Self::load_monitor_config_and_name(view, monitor_id, cx)
        else {
            return;
        };
        let patch = build_monitor_backend_override_patch(
            &cfg,
            monitor_id,
            &friendly_name,
            backend_override,
        );
        let mut updated = monitor_config_base(&cfg, monitor_id, &friendly_name);
        updated.backend_override = backend_override;
        view.shared_entity().update(cx, |s, _| {
            apply_optimistic_monitor_config(&mut s.config, monitor_id, updated);
        });
        Self::maybe_prompt_custom_mhc2(view, monitor_id, &friendly_name, None, cx);
        view.send_config_patch(patch, cx);
    }

    fn on_reset_kelvin_offset(
        view: &mut LumosDashboardView,
        monitor_id: &str,
        window: &mut Window,
        cx: &mut Context<LumosDashboardView>,
    ) {
        let Some((cfg, friendly_name)) = Self::load_monitor_config_and_name(view, monitor_id, cx)
        else {
            return;
        };
        if let Some(entry) = view.displays.monitors.get_mut(monitor_id) {
            entry.draft.kelvin_offset = 0;
            entry.draft.reset_guards();
            entry
                .kelvin_offset_slider
                .update(cx, |s, cx| s.set_value(0.0, window, cx));
        }
        let patch = build_monitor_kelvin_offset_patch(&cfg, monitor_id, &friendly_name, 0);
        let mut updated = monitor_config_base(&cfg, monitor_id, &friendly_name);
        updated.kelvin_offset = 0;
        Self::commit_optimistic_monitor_patch(view, monitor_id, updated, patch, cx);
    }

    fn on_reset_brightness_offset(
        view: &mut LumosDashboardView,
        monitor_id: &str,
        window: &mut Window,
        cx: &mut Context<LumosDashboardView>,
    ) {
        let Some((cfg, friendly_name)) = Self::load_monitor_config_and_name(view, monitor_id, cx)
        else {
            return;
        };
        if let Some(entry) = view.displays.monitors.get_mut(monitor_id) {
            entry.draft.brightness_offset = 0;
            entry.draft.reset_guards();
            entry
                .brightness_offset_slider
                .update(cx, |s, cx| s.set_value(0.0, window, cx));
        }
        let patch = build_monitor_brightness_offset_patch(&cfg, monitor_id, &friendly_name, 0);
        let mut updated = monitor_config_base(&cfg, monitor_id, &friendly_name);
        updated.brightness_offset = 0;
        Self::commit_optimistic_monitor_patch(view, monitor_id, updated, patch, cx);
    }

    fn on_toggle_custom_tint(
        view: &mut LumosDashboardView,
        monitor_id: &str,
        enabled: bool,
        cx: &mut Context<LumosDashboardView>,
    ) {
        let Some((cfg, friendly_name)) = Self::load_monitor_config_and_name(view, monitor_id, cx)
        else {
            return;
        };
        let next_tint = if let Some(entry) = view.displays.monitors.get_mut(monitor_id) {
            entry.draft.custom_tint.enabled = enabled;
            entry.draft.custom_tint.clone()
        } else {
            let mut tint = monitor_config_base(&cfg, monitor_id, &friendly_name).custom_tint;
            tint.enabled = enabled;
            tint
        };
        let patch =
            build_monitor_custom_tint_patch(&cfg, monitor_id, &friendly_name, next_tint.clone());
        let mut updated = monitor_config_base(&cfg, monitor_id, &friendly_name);
        updated.custom_tint = next_tint.clone();
        view.shared_entity().update(cx, |s, _| {
            apply_optimistic_monitor_config(&mut s.config, monitor_id, updated);
        });
        Self::maybe_prompt_custom_mhc2(view, monitor_id, &friendly_name, Some(&next_tint), cx);
        view.send_config_patch(patch, cx);
    }

    fn on_reset_custom_tint(
        view: &mut LumosDashboardView,
        monitor_id: &str,
        window: &mut Window,
        cx: &mut Context<LumosDashboardView>,
    ) {
        let Some((cfg, friendly_name)) = Self::load_monitor_config_and_name(view, monitor_id, cx)
        else {
            return;
        };
        let enabled = view
            .displays
            .monitors
            .get(monitor_id)
            .is_some_and(|e| e.draft.custom_tint.enabled);
        let reset = CustomTintConfig {
            enabled,
            r: 1.0,
            g: 1.0,
            b: 1.0,
        };
        if let Some(entry) = view.displays.monitors.get_mut(monitor_id) {
            entry.draft.custom_tint = reset.clone();
            entry.draft.reset_guards();
            for slider in &entry.tint_sliders {
                slider.update(cx, |s, cx| s.set_value(1.0, window, cx));
            }
        }
        let patch =
            build_monitor_custom_tint_patch(&cfg, monitor_id, &friendly_name, reset.clone());
        let mut updated = monitor_config_base(&cfg, monitor_id, &friendly_name);
        updated.custom_tint = reset;
        view.displays.pending_custom_prompt = None;
        Self::commit_optimistic_monitor_patch(view, monitor_id, updated, patch, cx);
    }

    fn maybe_prompt_custom_mhc2(
        view: &mut LumosDashboardView,
        monitor_id: &str,
        friendly_name: &str,
        tint_override: Option<&CustomTintConfig>,
        cx: &mut Context<LumosDashboardView>,
    ) {
        let key_opt = {
            let s = view.shared_entity().read(cx);
            let (Some(status), Some(cfg)) = (s.status.as_ref(), s.config.as_ref()) else {
                return;
            };
            let Some(mon) = status.monitors.iter().find(|m| m.id == monitor_id) else {
                return;
            };
            needed_custom_mhc2_key(mon, cfg, tint_override)
        };

        let Some(key) = key_opt else {
            if view
                .displays
                .pending_custom_prompt
                .as_ref()
                .is_some_and(|p| p.monitor_id == monitor_id)
            {
                view.displays.pending_custom_prompt = None;
            }
            return;
        };

        let filename = key.filename();
        let installed = view
            .shared_entity()
            .read(cx)
            .custom_mhc2_installed
            .get(&filename)
            .copied();

        view.shared_entity().update(cx, |s, cx| {
            s.ensure_custom_mhc2_checked(vec![filename], cx);
        });

        if installed != Some(true) {
            view.displays.pending_custom_prompt = Some(CustomMhc2Prompt {
                monitor_id: monitor_id.to_owned(),
                friendly_name: friendly_name.to_owned(),
                key,
            });
        } else {
            view.displays.pending_custom_prompt = None;
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &self,
        status: Option<&DaemonStatus>,
        config: Option<&LumosConfig>,
        gamma_status: GammaRangeStatus,
        uac_in_progress: bool,
        gamma_notice: Option<&str>,
        custom_mhc2_notice: Option<&(String, bool)>,
        custom_mhc2_installed: &BTreeMap<String, bool>,
        local_feedback: Option<&(String, bool)>,
        cx: &mut Context<LumosDashboardView>,
    ) -> impl IntoElement {
        let monitors = status.map(|s| s.monitors.as_slice()).unwrap_or(&[]);
        let gamma_unlocked =
            gamma_status.is_unlocked() || status.is_some_and(|s| s.extended_gamma_unlocked);
        let any_sdr_gamma = monitors.iter().any(|m| {
            let mon_cfg = config.and_then(|c| c.monitors.get(&m.id));
            monitor_supports_extended_gamma(m, mon_cfg)
        });
        let any_needs_hdr_bank = status.is_some_and(|st| {
            monitors
                .iter()
                .any(|m| monitor_needs_hdr_bank_setup(st, config, m))
        });

        let (unlock_style, unlock_border) =
            pill_button_variant(false, Some(theme::accent_warm()), cx);
        let (hdr_btn_style, hdr_btn_border) =
            pill_button_variant(false, Some(theme::accent_warm()), cx);
        let (dismiss_style, dismiss_border) = pill_button_variant(false, None, cx);

        // Main list: hidden monitors excluded, arrangement order (#49).
        let visible: Vec<&MonitorStatus> =
            status.map_or_else(Vec::new, |s| visible_monitors(s, config));
        let cards: Vec<_> = visible
            .iter()
            .filter_map(|m| {
                let entry = self.monitors.get(&m.id)?;
                Some(self.render_monitor_card(
                    m,
                    entry,
                    status,
                    config,
                    gamma_unlocked,
                    uac_in_progress,
                    custom_mhc2_installed,
                    cx,
                ))
            })
            .collect();

        // Hidden monitors stay manageable (unhide) in a compact section
        // below the main list instead of occupying a full card (#49).
        let hidden_rows: Vec<_> = status
            .map_or_else(Vec::new, |s| hidden_monitors(s, config))
            .iter()
            .map(|m| {
                let mon_id = m.id.clone();
                let mon_id_toggle = m.id.clone();
                div()
                    .p(theme::space_12())
                    .rounded(theme::radius_control())
                    .bg(theme::bg_card())
                    .border_1()
                    .border_color(theme::border_hairline())
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(theme::space_12())
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(theme::space_4())
                            .min_w_0()
                            .flex_1()
                            .child(
                                div()
                                    .text_xs()
                                    .font_semibold()
                                    .text_color(theme::text_primary())
                                    .child(SharedString::from(monitor_display_name_for(m, config))),
                            )
                            .child(
                                div()
                                    .text_size(theme::type_metadata())
                                    .text_color(theme::text_muted())
                                    .child(SharedString::from(format!(
                                        "Monitor ID: {} • Connection: {} • Hidden",
                                        m.id,
                                        connection_label(m)
                                    ))),
                            ),
                    )
                    .child(
                        Switch::new(SharedString::from(format!("disp-hidden-row-{mon_id}")))
                            .checked(true)
                            .disabled(config.is_none())
                            .with_size(Size::Small)
                            .color(theme::status_green())
                            .on_change(cx.listener(move |view, checked: &bool, _w, cx| {
                                Self::on_toggle_hidden(view, &mon_id_toggle, *checked, cx);
                            })),
                    )
            })
            .collect();

        div()
            .flex()
            .flex_col()
            .gap(theme::space_12())
            .when_some(local_feedback, |this, (msg, is_err)| {
                this.child(notice_banner(msg, *is_err))
            })
            .when_some(custom_mhc2_notice, |this, (msg, is_err)| {
                this.child(notice_banner(msg, *is_err))
            })
            .when_some(gamma_notice, |this, msg| {
                this.child(notice_banner(msg, false))
            })
            .when_some(self.pending_custom_prompt.as_ref(), |this, prompt| {
                let (install_style, install_border) =
                    pill_button_variant(false, Some(theme::accent_warm()), cx);
                let key = prompt.key;
                let fname = prompt.friendly_name.clone();
                this.child(
                    div()
                        .px(theme::space_12())
                        .py(theme::space_8())
                        .rounded(theme::radius_control())
                        .bg(theme::bg_card())
                        .border_1()
                        .border_color(theme::accent_warm())
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(theme::space_12())
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .min_w_0()
                                .flex_1()
                                .child(
                                    Icon::new(IconName::TriangleAlert)
                                        .size(px(14.0))
                                        .text_color(theme::accent_warm()),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme::text_primary())
                                        .child(SharedString::from(format!(
                                            "Custom Tint saved for {}. Install custom MHC2 profile ({}) to apply on HDR/ACM.",
                                            prompt.friendly_name,
                                            prompt.key.filename()
                                        ))),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .child(
                                    Button::new("disp-prompt-install-mhc2")
                                        .compact()
                                        .xsmall()
                                        .custom(install_style)
                                        .border_1()
                                        .border_color(install_border)
                                        .label(if uac_in_progress {
                                            "Authorizing..."
                                        } else {
                                            "Install Custom MHC2"
                                        })
                                        .disabled(uac_in_progress)
                                        .on_click(cx.listener(move |view, _ev, _window, cx| {
                                            view.on_install_custom_mhc2(key, fname.clone(), cx);
                                        })),
                                )
                                .child(
                                    Button::new("disp-prompt-dismiss-mhc2")
                                        .compact()
                                        .xsmall()
                                        .custom(dismiss_style)
                                        .border_1()
                                        .border_color(dismiss_border)
                                        .label("Dismiss")
                                        .on_click(cx.listener(|view, _ev, _window, cx| {
                                            view.displays.pending_custom_prompt = None;
                                            cx.notify();
                                        })),
                                ),
                        ),
                )
            })
            // Header overview card
            .child(
                div()
                    .p(theme::space_12())
                    .rounded(theme::radius_card())
                    .bg(theme::bg_card())
                    .border_1()
                    .border_color(theme::border_hairline())
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(theme::space_12())
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(theme::space_4())
                            .min_w_0()
                            .flex_1()
                            .child(
                                div()
                                    .text_sm()
                                    .font_semibold()
                                    .text_color(theme::text_primary())
                                    .child("Displays & Per-Monitor Calibration"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme::text_secondary())
                                    .child("Adjust Sync with Master, Color Backend, Calibration Offsets (commit on release), and multiplicative Custom Tint."),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .when(any_needs_hdr_bank, |this| {
                                this.child(
                                    Button::new("disp-global-setup-hdr")
                                        .compact()
                                        .xsmall()
                                        .custom(hdr_btn_style)
                                        .border_1()
                                        .border_color(hdr_btn_border)
                                        .label(if uac_in_progress {
                                            "Authorizing..."
                                        } else {
                                            "Setup HDR"
                                        })
                                        .disabled(uac_in_progress)
                                        .on_click(cx.listener(|view, _ev, _window, cx| {
                                            view.on_setup_hdr(cx);
                                        })),
                                )
                            })
                            .when(!gamma_unlocked && any_sdr_gamma, |this| {
                                this.child(
                                    Button::new("disp-global-unlock-gamma")
                                        .compact()
                                        .xsmall()
                                        .custom(unlock_style)
                                        .border_1()
                                        .border_color(unlock_border)
                                        .label(if uac_in_progress {
                                            "Authorizing..."
                                        } else {
                                            "Unlock Extended Gamma"
                                        })
                                        .disabled(uac_in_progress)
                                        .on_click(cx.listener(|view, _ev, _window, cx| {
                                            view.on_unlock_gamma(cx);
                                        })),
                                )
                            }),
                    ),
            )
            .when(cards.is_empty(), |this| {
                this.child(
                    div()
                        .p(theme::space_16())
                        .rounded(theme::radius_control())
                        .bg(theme::bg_card())
                        .border_1()
                        .border_color(theme::border_hairline())
                        .text_xs()
                        .text_color(theme::text_muted())
                        .child("No active monitors reported by daemon yet."),
                )
            })
            .children(cards)
            .when(!hidden_rows.is_empty(), |this| {
                this.child(
                    div()
                        .text_size(theme::type_section_label())
                        .font_semibold()
                        .text_color(theme::text_muted())
                        .child("Hidden monitors"),
                )
                .children(hidden_rows)
            })
    }

    #[allow(clippy::too_many_arguments)]
    fn render_monitor_card(
        &self,
        mon: &MonitorStatus,
        entry: &MonitorControlEntry,
        status: Option<&DaemonStatus>,
        config: Option<&LumosConfig>,
        gamma_unlocked: bool,
        uac_in_progress: bool,
        custom_mhc2_installed: &BTreeMap<String, bool>,
        cx: &mut Context<LumosDashboardView>,
    ) -> gpui_kit::gpui::Div {
        let mon_cfg = config.and_then(|c| c.monitors.get(&mon.id));
        let sync_with_master = mon_cfg.is_none_or(|c| c.sync_with_master);
        let backend_override = mon_cfg.map_or(BackendOverride::Auto, |c| c.backend_override);
        let hidden_flag = mon_cfg.is_some_and(|c| c.hidden);
        let skip_auto_apply_flag = mon_cfg.is_some_and(|c| c.skip_auto_apply);
        let excluded_flag = mon_cfg.is_some_and(|c| c.excluded);
        let block_ddcci_flag = config.is_some_and(|c| c.monitor_block_ddcci(&mon.id));
        let online = config.is_some();

        let color_mode = mon.color_mode();
        let supports_ext_gamma = monitor_supports_extended_gamma(mon, mon_cfg);
        let needs_hdr_setup =
            status.is_some_and(|st| monitor_needs_hdr_bank_setup(st, config, mon));

        let brightness_readout =
            if (mon.supports_ddcci || mon.supports_wmi_brightness) && !block_ddcci_flag {
                format!("HW {}%", mon.hardware_brightness.unwrap_or(100).min(100))
            } else {
                format!(
                    "SW {}%",
                    (mon.software_brightness.clamp(0.0, 1.0) * 100.0).round() as u8
                )
            };

        let display_name = monitor_display_name_for(mon, config);

        let k_off = entry.draft.kelvin_offset;
        let b_off = entry.draft.brightness_offset;
        let tint = &entry.draft.custom_tint;
        let custom_mhc2_key = config.and_then(|cfg| needed_custom_mhc2_key(mon, cfg, Some(tint)));
        let custom_mhc2_ready = custom_mhc2_key.as_ref().is_some_and(|k| {
            custom_mhc2_installed
                .get(&k.filename())
                .copied()
                .unwrap_or(false)
        });

        let (reset_k_style, reset_k_border) = pill_button_variant(false, None, cx);
        let (reset_b_style, reset_b_border) = pill_button_variant(false, None, cx);
        let (reset_tint_style, reset_tint_border) = pill_button_variant(false, None, cx);
        let (setup_hdr_style, setup_hdr_border) =
            pill_button_variant(false, Some(theme::accent_warm()), cx);
        let (unlock_style, unlock_border) =
            pill_button_variant(false, Some(theme::accent_warm()), cx);

        let backend_buttons: Vec<_> = [
            (BackendOverride::Auto, "Auto"),
            (BackendOverride::Gdi, "Gdi"),
            (BackendOverride::Mhc2, "Mhc2"),
            (BackendOverride::Disabled, "Disabled"),
        ]
        .into_iter()
        .map(|(mode, label)| {
            let selected = backend_override == mode;
            let accent = match mode {
                BackendOverride::Disabled => Some(theme::status_alert()),
                BackendOverride::Mhc2 => Some(theme::accent_warm()),
                _ => Some(theme::accent_cool()),
            };
            let (style, border) = pill_button_variant(selected, accent, cx);
            let mon_id = mon.id.clone();
            Button::new(SharedString::from(format!(
                "disp-backend-{label}-{}",
                mon.id
            )))
            .compact()
            .xsmall()
            .custom(style)
            .border_1()
            .border_color(border)
            .label(label)
            .disabled(!online)
            .on_click(cx.listener(move |view, _ev, _window, cx| {
                Self::on_select_backend_override(view, &mon_id, mode, cx);
            }))
        })
        .collect();

        let backend_hint = match backend_override {
            BackendOverride::Disabled => {
                Some("Color Backend disabled: neutral gamma & default WCS profile active.")
            }
            BackendOverride::Gdi if color_mode.is_advanced() => {
                Some("HDR/ACM active: Windows bypasses GDI gamma ramps; use Auto or MHC2.")
            }
            BackendOverride::Mhc2 if status.is_some_and(|s| !s.hdr_profiles_installed) => {
                Some("MHC2 bank not installed yet — click Setup HDR to install.")
            }
            _ => None,
        };

        let tint_is_unit = (tint.r - 1.0).abs() < 1e-3
            && (tint.g - 1.0).abs() < 1e-3
            && (tint.b - 1.0).abs() < 1e-3;
        let tint_swatch = rgb_to_hsla(tint.r, tint.g, tint.b);
        let tint_caption = if monitor_uses_mhc2(mon, mon_cfg) {
            "Multiplies RGB gains; HDR/ACM monitors require an installed custom MHC2 profile (.icm)."
        } else {
            "Multiplies RGB gains multiplicatively over Kelvin / Preset Profile GDI Gamma Ramps."
        };
        let rgb_gain = entry.draft.hardware_rgb_gain;
        let rgb_gain_caps = mon.rgb_gain_capabilities;
        let rgb_gain_is_neutral = rgb_gain == RgbGainPercent::NEUTRAL;
        let rgb_gain_caption = if block_ddcci_flag {
            "DDC/CI blocked for this monitor: hardware RGB gain writes are disabled."
        } else {
            match rgb_gain_caps {
                Some(caps) if caps.any() => {
                    "Panel hardware gain (VCP 0x16/0x18/0x1A); stacks with Custom Tint."
                }
                Some(_) => "No Hardware RGB Gain VCP codes reported by this Monitor.",
                None => "Probing panel capabilities…",
            }
        };
        let rgb_gain_ch_disabled = |ch: usize| {
            !online
                || block_ddcci_flag
                || !rgb_gain_caps.is_some_and(|c| c.max_for(RgbChannel::ALL[ch]).is_some())
        };
        // Contrast (#65): shown only when caps report `0x12`; the slider
        // seeds saved > live read > 50 until the first edit saves a value.
        let contrast_reports = monitor_reports_contrast(mon);
        let contrast_range = mon.ddc_capabilities.as_ref().and_then(|c| c.contrast);
        let contrast_value = entry
            .draft
            .seeded_contrast_value(mon.hardware_contrast_percent);
        let contrast_caption = if block_ddcci_flag {
            "DDC/CI blocked for this monitor: hardware contrast writes are disabled.".to_owned()
        } else {
            match contrast_range {
                Some(range) => format!(
                    "Panel hardware contrast (VCP 0x12), normalized over {}..{}.",
                    range.min, range.max
                ),
                None => "Probing panel capabilities…".to_owned(),
            }
        };
        let contrast_disabled = !online || block_ddcci_flag;

        // Discrete sections (#66): hidden unless caps report the code;
        // set buttons only for enumerated values on unblocked monitors.
        let input_state = input_source_control_state(mon.ddc_capabilities.as_ref());
        let preset_state = color_preset_control_state(mon.ddc_capabilities.as_ref());
        let discrete_set_disabled = !online || block_ddcci_flag;
        let input_caption = if block_ddcci_flag {
            "DDC/CI blocked for this monitor: input switching is disabled."
        } else if input_state.settable {
            "Panel input (VCP 0x60); switching is immediate."
        } else {
            "Panel reports input switching but lists no valid values; sets are unavailable."
        };
        let preset_caption = if block_ddcci_flag {
            "DDC/CI blocked for this monitor: colour presets are disabled."
        } else if preset_state.settable {
            "Panel-internal preset (VCP 0x14); does not change Lumos Kelvin."
        } else {
            "Panel reports colour presets but lists no valid values; sets are unavailable."
        };
        let input_current_text = mon.input_source.map_or_else(
            || "Current: unknown".to_owned(),
            |v| format!("Current: {} (0x{v:02X})", input_source_label(v)),
        );
        let preset_current_text = mon.color_preset.map_or_else(
            || "Current: unknown".to_owned(),
            |v| format!("Current: {} (0x{v:02X})", color_preset_label(v)),
        );
        let input_buttons: Vec<_> = mon.ddc_capabilities.as_ref().map_or_else(Vec::new, |caps| {
            caps.input_sources
                .iter()
                .copied()
                .map(|value| {
                    let mon_id = mon.id.clone();
                    let selected = mon.input_source == Some(value);
                    let (style, border) = pill_button_variant(selected, None, cx);
                    Button::new(SharedString::from(format!(
                        "disp-input-{value:02X}-{}",
                        mon.id
                    )))
                    .compact()
                    .xsmall()
                    .custom(style)
                    .border_1()
                    .border_color(border)
                    .label(input_source_label(value))
                    .disabled(discrete_set_disabled || selected)
                    .on_click(cx.listener(move |view, _ev, _window, cx| {
                        Self::on_set_input_source(view, &mon_id, value, cx);
                    }))
                })
                .collect()
        });
        let preset_buttons: Vec<_> = mon.ddc_capabilities.as_ref().map_or_else(Vec::new, |caps| {
            caps.color_presets
                .iter()
                .copied()
                .map(|value| {
                    let mon_id = mon.id.clone();
                    let selected = mon.color_preset == Some(value);
                    let (style, border) = pill_button_variant(selected, None, cx);
                    Button::new(SharedString::from(format!(
                        "disp-preset-{value:02X}-{}",
                        mon.id
                    )))
                    .compact()
                    .xsmall()
                    .custom(style)
                    .border_1()
                    .border_color(border)
                    .label(color_preset_label(value))
                    .disabled(discrete_set_disabled || selected)
                    .on_click(cx.listener(move |view, _ev, _window, cx| {
                        Self::on_set_color_preset(view, &mon_id, value, cx);
                    }))
                })
                .collect()
        });

        // Hardware-brightness output mapping (#68): range remap with an
        // optional calibration curve that wins when active.
        let hw_mapping_disabled = !online || block_ddcci_flag;
        let hw_range_low = entry.draft.hw_range_low;
        let hw_range_high = entry.draft.hw_range_high;
        let hw_range_is_identity = hw_range_low == 0 && hw_range_high == 100;
        let hw_curve_active = entry.draft.hw_curve.is_active();
        let hw_mapping_caption = if block_ddcci_flag {
            "DDC/CI blocked for this monitor: hardware output mapping is disabled."
        } else if hw_curve_active {
            "Calibration curve active: it wins over the range remap. Points stay strictly increasing."
        } else {
            "Range remap: slider/hotkey input 0-100% maps linearly to Low-High%. Add a curve to override."
        };
        let curve_rows: Vec<_> = entry
            .draft
            .hw_curve
            .points()
            .iter()
            .enumerate()
            .map(|(idx, point)| {
                let mon_id_remove = mon.id.clone();
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(render_rgb_gain_row(
                        "In",
                        point.input,
                        theme::accent_cool(),
                        &entry.hw_curve_input_sliders[idx],
                        hw_mapping_disabled,
                    ))
                    .child(render_rgb_gain_row(
                        "Out",
                        point.output,
                        theme::accent_warm(),
                        &entry.hw_curve_output_sliders[idx],
                        hw_mapping_disabled,
                    ))
                    .child(
                        div().flex().justify_end().child(
                            Button::new(SharedString::from(format!(
                                "disp-curve-remove-{}-{idx}",
                                mon.id
                            )))
                            .compact()
                            .xsmall()
                            .custom(reset_tint_style)
                            .border_1()
                            .border_color(reset_tint_border)
                            .label("Remove point")
                            .disabled(hw_mapping_disabled)
                            .on_click(cx.listener(
                                move |view, _ev, window, cx| {
                                    Self::on_hw_curve_remove(view, &mon_id_remove, idx, window, cx);
                                },
                            )),
                        ),
                    )
            })
            .collect();

        let mon_id_sync = mon.id.clone();
        let mon_id_reset_k = mon.id.clone();
        let mon_id_reset_b = mon.id.clone();
        let mon_id_tint_toggle = mon.id.clone();
        let mon_id_tint_reset = mon.id.clone();
        let mon_id_gain_reset = mon.id.clone();
        let mon_id_input_read = mon.id.clone();
        let mon_id_preset_read = mon.id.clone();
        let mon_id_curve_add = mon.id.clone();
        let mon_id_curve_clear = mon.id.clone();
        let mon_id_range_reset = mon.id.clone();
        let mon_id_name_save = mon.id.clone();
        let mon_id_hidden = mon.id.clone();
        let mon_id_skip = mon.id.clone();
        let mon_id_excluded = mon.id.clone();
        let mon_id_block = mon.id.clone();
        let mon_id_generic_add = mon.id.clone();
        let mon_id_brightness_apply = mon.id.clone();

        // Generic VCP section (#67): capability-gated labelled sliders for
        // user-added codes, mirroring the RGB-gain capability pattern.
        let generic_caps = mon.ddc_capabilities.as_ref();
        let generic_caption = if block_ddcci_flag {
            "DDC/CI blocked for this monitor: generic VCP writes are disabled."
        } else {
            match generic_caps {
                Some(caps) if caps.any() => {
                    "User-added panel VCP codes (guarded EEPROM writes on release)."
                }
                Some(_) => "No VCP codes reported by this Monitor.",
                None => "Probing panel capabilities…",
            }
        };
        let generic_eligible = |code: u8| {
            generic_caps.is_some_and(|caps| {
                matches!(
                    lumos_core::color_backend::generic_vcp_eligibility(code, caps),
                    lumos_core::color_backend::GenericVcpEligibility::Eligible { .. }
                )
            })
        };
        let mut generic_rows: Vec<gpui_kit::gpui::Div> = Vec::new();
        for feature in &entry.draft.generic_vcp_features {
            let code = feature.code;
            let pct = entry
                .draft
                .generic_percents
                .get(&code)
                .copied()
                .unwrap_or(50);
            let label = if feature.label.trim().is_empty() {
                lumos_core::color_backend::format_vcp_code(code)
            } else {
                feature.label.clone()
            };
            let disabled = !online || block_ddcci_flag || !generic_eligible(code);
            let mon_id_remove = mon.id.clone();
            let mut row = div().flex().items_center().gap(px(8.0)).child(
                div()
                    .w(px(120.0))
                    .text_xs()
                    .font_semibold()
                    .text_color(theme::text_primary())
                    .child(SharedString::from(label)),
            );
            if let Some(slider) = entry.generic_sliders.get(&code) {
                row = row.child(
                    div().flex_1().min_w_0().child(slider_with_wheel(
                        slider,
                        disabled,
                        Slider::new(slider)
                            .horizontal()
                            .disabled(disabled)
                            .text_color(theme::text_primary()),
                    )),
                );
            } else {
                row = row.child(div().flex_1().min_w_0());
            }
            row = row
                .child(
                    div()
                        .w(px(36.0))
                        .text_xs()
                        .text_color(theme::text_secondary())
                        .child(SharedString::from(format!("{pct}%"))),
                )
                .child(
                    Button::new(SharedString::from(format!(
                        "disp-generic-remove-{:02X}-{}",
                        code, mon.id
                    )))
                    .compact()
                    .xsmall()
                    .custom(reset_tint_style)
                    .border_1()
                    .border_color(reset_tint_border)
                    .label("Remove")
                    .disabled(!online)
                    .on_click(cx.listener(move |view, _ev, _window, cx| {
                        Self::on_remove_generic_feature(view, &mon_id_remove, code, cx);
                    })),
                );
            generic_rows.push(row);
        }
        let generic_add_disabled = !online || block_ddcci_flag || generic_caps.is_none();
        // ALS section (#87): shown only when a sensor is available
        // (`als_controls_visible`); the draft and inputs keep holding
        // the saved values while hidden, so nothing is lost.
        let als_mapped_text = if mon.als_active {
            match mon.als_mapped_percent {
                Some(pct) => format!("Mapped {pct}%"),
                None => "ALS active".to_owned(),
            }
        } else {
            "ALS inactive".to_owned()
        };
        let als_endpoint_disabled = !online;
        let mon_id_als = mon.id.clone();
        let mon_id_als_dark = mon.id.clone();
        let mon_id_als_bright = mon.id.clone();
        let mon_id_als_min = mon.id.clone();
        let mon_id_als_max = mon.id.clone();
        let als_section = div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(1.0))
                            .child(
                                div()
                                    .text_xs()
                                    .font_semibold()
                                    .text_color(theme::text_primary())
                                    .child("Ambient Light Sensor"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme::text_muted())
                                    .child(SharedString::from(als_mapped_text)),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme::text_secondary())
                                    .child("Enabled"),
                            )
                            .child(
                                Switch::new(SharedString::from(format!("disp-als-{}", mon.id)))
                                    .checked(entry.draft.als_enabled)
                                    .disabled(als_endpoint_disabled)
                                    .with_size(Size::Small)
                                    .color(theme::accent_cool())
                                    .on_change(cx.listener(
                                        move |view, checked: &bool, _window, cx| {
                                            Self::on_toggle_als_enabled(
                                                view,
                                                &mon_id_als,
                                                *checked,
                                                cx,
                                            );
                                        },
                                    )),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .w(px(88.0))
                                    .text_xs()
                                    .text_color(theme::text_secondary())
                                    .child("Dark lux"),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(Input::new(&entry.als_dark_input).xsmall()),
                            )
                            .child(
                                Button::new(SharedString::from(format!(
                                    "disp-als-dark-{}",
                                    mon.id
                                )))
                                .compact()
                                .xsmall()
                                .custom(reset_tint_style)
                                .border_1()
                                .border_color(reset_tint_border)
                                .label("Apply")
                                .disabled(als_endpoint_disabled)
                                .on_click(cx.listener(
                                    move |view, _ev, _window, cx| {
                                        Self::on_commit_als_endpoint(
                                            view,
                                            &mon_id_als_dark,
                                            AlsEndpointField::DarkLux,
                                            cx,
                                        );
                                    },
                                )),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .w(px(88.0))
                                    .text_xs()
                                    .text_color(theme::text_secondary())
                                    .child("Bright lux"),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(Input::new(&entry.als_bright_input).xsmall()),
                            )
                            .child(
                                Button::new(SharedString::from(format!(
                                    "disp-als-bright-{}",
                                    mon.id
                                )))
                                .compact()
                                .xsmall()
                                .custom(reset_tint_style)
                                .border_1()
                                .border_color(reset_tint_border)
                                .label("Apply")
                                .disabled(als_endpoint_disabled)
                                .on_click(cx.listener(
                                    move |view, _ev, _window, cx| {
                                        Self::on_commit_als_endpoint(
                                            view,
                                            &mon_id_als_bright,
                                            AlsEndpointField::BrightLux,
                                            cx,
                                        );
                                    },
                                )),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .w(px(88.0))
                                    .text_xs()
                                    .text_color(theme::text_secondary())
                                    .child("Min %"),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(Input::new(&entry.als_min_input).xsmall()),
                            )
                            .child(
                                Button::new(SharedString::from(format!("disp-als-min-{}", mon.id)))
                                    .compact()
                                    .xsmall()
                                    .custom(reset_tint_style)
                                    .border_1()
                                    .border_color(reset_tint_border)
                                    .label("Apply")
                                    .disabled(als_endpoint_disabled)
                                    .on_click(cx.listener(move |view, _ev, _window, cx| {
                                        Self::on_commit_als_endpoint(
                                            view,
                                            &mon_id_als_min,
                                            AlsEndpointField::MinPercent,
                                            cx,
                                        );
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .w(px(88.0))
                                    .text_xs()
                                    .text_color(theme::text_secondary())
                                    .child("Max %"),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(Input::new(&entry.als_max_input).xsmall()),
                            )
                            .child(
                                Button::new(SharedString::from(format!("disp-als-max-{}", mon.id)))
                                    .compact()
                                    .xsmall()
                                    .custom(reset_tint_style)
                                    .border_1()
                                    .border_color(reset_tint_border)
                                    .label("Apply")
                                    .disabled(als_endpoint_disabled)
                                    .on_click(cx.listener(move |view, _ev, _window, cx| {
                                        Self::on_commit_als_endpoint(
                                            view,
                                            &mon_id_als_max,
                                            AlsEndpointField::MaxPercent,
                                            cx,
                                        );
                                    })),
                            ),
                    ),
            )
            .when(entry.als_feedback.is_some(), |this| {
                this.child(div().text_xs().text_color(theme::text_muted()).child(
                    SharedString::from(entry.als_feedback.clone().unwrap_or_default()),
                ))
            });
        let generic_section = div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(1.0))
                    .child(
                        div()
                            .text_xs()
                            .font_semibold()
                            .text_color(theme::text_primary())
                            .child("Generic VCP Features"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme::text_muted())
                            .child(generic_caption),
                    ),
            )
            .children(generic_rows)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .w(px(120.0))
                            .flex_none()
                            .child(Input::new(&entry.generic_code_input).xsmall()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&entry.generic_label_input).xsmall()),
                    )
                    .child(
                        Button::new(SharedString::from(format!("disp-generic-add-{}", mon.id)))
                            .compact()
                            .xsmall()
                            .custom(reset_tint_style)
                            .border_1()
                            .border_color(reset_tint_border)
                            .label("Add")
                            .disabled(generic_add_disabled)
                            .on_click(cx.listener(move |view, _ev, _window, cx| {
                                Self::on_add_generic_feature(view, &mon_id_generic_add, cx);
                            })),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .w(px(120.0))
                            .text_xs()
                            .font_semibold()
                            .text_color(theme::text_primary())
                            .child("Brightness VCP"),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&entry.brightness_vcp_input).xsmall()),
                    )
                    .child(
                        Button::new(SharedString::from(format!(
                            "disp-brightness-vcp-apply-{}",
                            mon.id
                        )))
                        .compact()
                        .xsmall()
                        .custom(reset_tint_style)
                        .border_1()
                        .border_color(reset_tint_border)
                        .label("Apply")
                        .disabled(!online)
                        .on_click(cx.listener(
                            move |view, _ev, _window, cx| {
                                Self::on_commit_brightness_vcp(view, &mon_id_brightness_apply, cx);
                            },
                        )),
                    ),
            )
            .child(div().text_xs().text_color(theme::text_muted()).child(
                "Empty = 0x10 luminance. A remap routes brightness reads/writes through that code.",
            ));

        div()
            .p(theme::space_16())
            .rounded(theme::radius_card())
            .bg(theme::bg_card())
            .border_1()
            .border_color(theme::border_hairline())
            .flex()
            .flex_col()
            .gap(theme::space_12())
            // 1. Monitor Header & Capability Badges
            .child(
                div()
                    .flex()
                    .items_start()
                    .justify_between()
                    .gap(theme::space_12())
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(theme::space_4())
                            .min_w_0()
                            .flex_1()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .flex_wrap()
                                    .gap(theme::space_8())
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_semibold()
                                            .text_color(theme::text_primary())
                                            .child(SharedString::from(display_name.clone())),
                                    )
                                    // Operational state: tone dot always
                                    // paired with the color-mode label text.
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(theme::space_4())
                                            .px(theme::space_8())
                                            .py(theme::space_4())
                                            .rounded(theme::radius_pill())
                                            .bg(theme::bg_elevated())
                                            .border_1()
                                            .border_color(theme::border_hairline())
                                            .child(
                                                div()
                                                    .size(px(6.0))
                                                    .rounded(theme::radius_pill())
                                                    .bg(color_mode_accent(color_mode)
                                                        .unwrap_or_else(theme::status_green)),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_semibold()
                                                    .text_color(theme::text_primary())
                                                    .child(color_mode.label()),
                                            ),
                                    )
                                    .when(mon.is_primary, |this| {
                                        this.child(cap_badge("Primary", theme::accent_cool()))
                                    })
                                    .when(mon.supports_ddcci, |this| {
                                        this.child(cap_badge("DDC", theme::accent_cool()))
                                    })
                                    .when(!mon.supports_ddcci && mon.supports_wmi_brightness, |this| {
                                        this.child(cap_badge("WMI", theme::accent_cool()))
                                    })
                                    .when(block_ddcci_flag, |this| {
                                        this.child(cap_badge(
                                            "DDC Blocked",
                                            theme::accent_warm(),
                                        ))
                                    })
                                    .child(cap_badge(
                                        mon.active_backend.label(),
                                        backend_badge_color(mon.active_backend),
                                    ))
                                    .when(supports_ext_gamma, |this| {
                                        this.child(cap_badge(
                                            if gamma_unlocked {
                                                "Ext. Gamma: Unlocked"
                                            } else {
                                                "Ext. Gamma: Locked"
                                            },
                                            if gamma_unlocked {
                                                theme::status_green()
                                            } else {
                                                theme::accent_warm()
                                            },
                                        ))
                                    })
                                    .when(hidden_flag, |this| {
                                        this.child(cap_badge("Hidden", theme::accent_warm()))
                                    })
                                    .when_some(monitor_pause_label(mon), |this, label| {
                                        this.child(cap_badge_owned(
                                            SharedString::from(label),
                                            theme::accent_warm(),
                                        ))
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(theme::type_metadata())
                                    .text_color(theme::text_muted())
                                    .child(SharedString::from(format!(
                                        "Monitor ID: {} • Connection: {} • {}K • {} • {}",
                                        mon.id,
                                        connection_label(mon),
                                        mon.current_kelvin,
                                        brightness_readout,
                                        mon.override_source.label()
                                    ))),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .when(needs_hdr_setup, |this| {
                                this.child(
                                    Button::new(SharedString::from(format!(
                                        "disp-setup-hdr-{}",
                                        mon.id
                                    )))
                                    .compact()
                                    .xsmall()
                                    .custom(setup_hdr_style)
                                    .border_1()
                                    .border_color(setup_hdr_border)
                                    .label(if uac_in_progress {
                                        "Authorizing..."
                                    } else {
                                        "Setup HDR"
                                    })
                                    .disabled(uac_in_progress)
                                    .on_click(cx.listener(|view, _ev, _window, cx| {
                                        view.on_setup_hdr(cx);
                                    })),
                                )
                            })
                            .when(supports_ext_gamma && !gamma_unlocked, |this| {
                                this.child(
                                    Button::new(SharedString::from(format!(
                                        "disp-unlock-gamma-{}",
                                        mon.id
                                    )))
                                    .compact()
                                    .xsmall()
                                    .custom(unlock_style)
                                    .border_1()
                                    .border_color(unlock_border)
                                    .label(if uac_in_progress {
                                        "Authorizing..."
                                    } else {
                                        "Unlock"
                                    })
                                    .disabled(uac_in_progress)
                                    .on_click(cx.listener(|view, _ev, _window, cx| {
                                        view.on_unlock_gamma(cx);
                                    })),
                                )
                            }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_xs()
                            .font_semibold()
                            .text_color(theme::text_secondary())
                            .child("Display name"),
                    )
                    .child(div().flex_1().min_w_0().child(Input::new(&entry.name_input).xsmall()))
                    .child(
                        Button::new(SharedString::from(format!("disp-name-save-{}", mon.id)))
                            .compact()
                            .xsmall()
                            .custom(reset_tint_style)
                            .border_1()
                            .border_color(reset_tint_border)
                            .label("Save name")
                            .disabled(!online)
                            .on_click(cx.listener(move |view, _ev, _window, cx| {
                                Self::on_commit_monitor_name(view, &mon_id_name_save, cx);
                            })),
                    ),
            )
            .child(div().h(px(1.0)).w_full().bg(theme::border_hairline()))
            // 2. Sync with Master & Color Backend
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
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
                                    .child("Sync with Master"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme::text_muted())
                                    .child(if sync_with_master {
                                        "Follows Master target, schedules, and presets with calibration offsets."
                                    } else {
                                        "Independent: ignores Master sliders and global presets."
                                    }),
                            ),
                    )
                    .child(
                        Switch::new(SharedString::from(format!("disp-sync-{}", mon.id)))
                            .checked(sync_with_master)
                            .disabled(!online)
                            .with_size(Size::Small)
                            .color(theme::accent_cool())
                            .on_change(cx.listener(move |view, checked: &bool, _window, cx| {
                                Self::on_toggle_sync(view, &mon_id_sync, *checked, cx);
                            })),
                    ),
            )
            .child(render_identity_toggle_row(
                SharedString::from(format!("disp-hidden-toggle-{}", mon.id)),
                "Hidden from lists",
                "Excluded from Flyout/Dashboard lists; CLI still lists it flagged.",
                hidden_flag,
                !online,
                IdentityFlag::Hidden,
                mon_id_hidden,
                cx,
            ))
            .child(render_identity_toggle_row(
                SharedString::from(format!("disp-skip-toggle-{}", mon.id)),
                "Skip auto-apply",
                "No scheduled, preset-profile, App Rule, or startup targets; manual sets still apply.",
                skip_auto_apply_flag,
                !online,
                IdentityFlag::SkipAutoApply,
                mon_id_skip,
                cx,
            ))
            .child(render_identity_toggle_row(
                SharedString::from(format!("disp-exclude-toggle-{}", mon.id)),
                "Exclude hold (freeze monitor)",
                "Freezes this monitor at its current target: ignores schedule, Master, profiles, App Rules, and even Pause. Only a manual set for this monitor updates it. Stronger than Skip auto-apply.",
                excluded_flag,
                !online,
                IdentityFlag::Excluded,
                mon_id_excluded,
                cx,
            ))
            .child(render_identity_toggle_row(
                SharedString::from(format!("disp-block-toggle-{}", mon.id)),
                "Block DDC/CI",
                "No hardware brightness or RGB gain writes; brightness uses the software path.",
                block_ddcci_flag,
                !online,
                IdentityFlag::BlockDdcci,
                mon_id_block,
                cx,
            ))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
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
                                            .child("Color Backend"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme::text_muted())
                                            .child("Select Auto, GDI Gamma Ramp, MHC2 Profile, or Disabled."),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(4.0))
                                    .children(backend_buttons),
                            ),
                    )
                    .when_some(backend_hint, |this, hint| {
                        this.child(
                            div()
                                .text_xs()
                                .text_color(theme::accent_warm())
                                .child(hint),
                        )
                    }),
            )
            .child(div().h(px(1.0)).w_full().bg(theme::border_hairline()))
            // 3. Calibration Offsets (commit on pointer release)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_semibold()
                                            .text_color(theme::text_primary())
                                            .child("Temperature Offset"),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(6.0))
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_semibold()
                                                    .text_color(if k_off < 0 {
                                                        theme::accent_warm()
                                                    } else if k_off > 0 {
                                                        theme::accent_cool()
                                                    } else {
                                                        theme::text_secondary()
                                                    })
                                                    .child(SharedString::from(format_signed_offset(
                                                        k_off, "K",
                                                    ))),
                                            )
                                            .when(k_off != 0, |this| {
                                                this.child(
                                                    Button::new(SharedString::from(format!(
                                                        "disp-k-reset-{}",
                                                        mon.id
                                                    )))
                                                    .compact()
                                                    .xsmall()
                                                    .custom(reset_k_style)
                                                    .border_1()
                                                    .border_color(reset_k_border)
                                                    .label("Reset")
                                                    .disabled(!online)
                                                    .on_click(cx.listener(
                                                        move |view, _ev, window, cx| {
                                                            Self::on_reset_kelvin_offset(
                                                                view,
                                                                &mon_id_reset_k,
                                                                window,
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                                )
                                            }),
                                    ),
                            )
                            .child(slider_with_wheel(
                                &entry.kelvin_offset_slider,
                                !online,
                                Slider::new(&entry.kelvin_offset_slider)
                                    .horizontal()
                                    .disabled(!online)
                                    .bg(if k_off < 0 {
                                        theme::accent_warm()
                                    } else {
                                        theme::accent_cool()
                                    })
                                    .text_color(theme::text_primary()),
                            ))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .text_size(px(10.0))
                                    .text_color(theme::text_muted())
                                    .child("-2000K")
                                    .child("0K")
                                    .child("+2000K"),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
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
                                                    .child("Brightness Offset"),
                                            )
                                            .when(
                                                !mon.supports_ddcci && !mon.supports_wmi_brightness,
                                                |this| {
                                                    this.child(
                                                        div()
                                                            .text_size(px(10.0))
                                                            .text_color(theme::text_muted())
                                                            .child("(requires DDC/CI or WMI)"),
                                                    )
                                                },
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(6.0))
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_semibold()
                                                    .text_color(theme::text_secondary())
                                                    .child(SharedString::from(format_signed_offset(
                                                        b_off, "%",
                                                    ))),
                                            )
                                            .when(b_off != 0, |this| {
                                                this.child(
                                                    Button::new(SharedString::from(format!(
                                                        "disp-b-reset-{}",
                                                        mon.id
                                                    )))
                                                    .compact()
                                                    .xsmall()
                                                    .custom(reset_b_style)
                                                    .border_1()
                                                    .border_color(reset_b_border)
                                                    .label("Reset")
                                                    .disabled(!online)
                                                    .on_click(cx.listener(
                                                        move |view, _ev, window, cx| {
                                                            Self::on_reset_brightness_offset(
                                                                view,
                                                                &mon_id_reset_b,
                                                                window,
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                                )
                                            }),
                                    ),
                            )
                            .child(slider_with_wheel(
                                &entry.brightness_offset_slider,
                                !online,
                                Slider::new(&entry.brightness_offset_slider)
                                    .horizontal()
                                    .disabled(!online)
                                    .bg(theme::text_primary())
                                    .text_color(theme::text_primary()),
                            ))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .text_size(px(10.0))
                                    .text_color(theme::text_muted())
                                    .child("-50%")
                                    .child("0%")
                                    .child("+50%"),
                            ),
                    ),
            )
            .child(div().h(px(1.0)).w_full().bg(theme::border_hairline()))
            // 4. Custom Tint (R/G/B 0.0..=1.0)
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
                            .gap(px(8.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .size(px(18.0))
                                            .rounded(px(4.0))
                                            .bg(tint_swatch)
                                            .border_1()
                                            .border_color(theme::border_strong()),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap(px(1.0))
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_semibold()
                                                    .text_color(theme::text_primary())
                                                    .child("Custom Tint"),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(theme::text_muted())
                                                    .child(tint_caption),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
                                    .when(!tint_is_unit, |this| {
                                        this.child(
                                            Button::new(SharedString::from(format!(
                                                "disp-tint-reset-{}",
                                                mon.id
                                            )))
                                            .compact()
                                            .xsmall()
                                            .custom(reset_tint_style)
                                            .border_1()
                                            .border_color(reset_tint_border)
                                            .label("Reset 1.0")
                                            .disabled(!online)
                                            .on_click(cx.listener(
                                                move |view, _ev, window, cx| {
                                                    Self::on_reset_custom_tint(
                                                        view,
                                                        &mon_id_tint_reset,
                                                        window,
                                                        cx,
                                                    );
                                                },
                                            )),
                                        )
                                    })
                                    .child(
                                        Switch::new(SharedString::from(format!(
                                            "disp-tint-toggle-{}",
                                            mon.id
                                        )))
                                        .checked(tint.enabled)
                                        .disabled(!online)
                                        .with_size(Size::Small)
                                        .color(theme::accent_cool())
                                        .on_change(cx.listener(
                                            move |view, checked: &bool, _window, cx| {
                                                Self::on_toggle_custom_tint(
                                                    view,
                                                    &mon_id_tint_toggle,
                                                    *checked,
                                                    cx,
                                                );
                                            },
                                        )),
                                    ),
                            ),
                    )
                    .child(render_tint_channel_row(
                        "R",
                        tint.r,
                        rgb(0xF87171).into(),
                        &entry.tint_sliders[0],
                        !online,
                    ))
                    .child(render_tint_channel_row(
                        "G",
                        tint.g,
                        rgb(0x4ADE80).into(),
                        &entry.tint_sliders[1],
                        !online,
                    ))
                    .child(render_tint_channel_row(
                        "B",
                        tint.b,
                        rgb(0x60A5FA).into(),
                        &entry.tint_sliders[2],
                        !online,
                    ))
                    .when_some(custom_mhc2_key, |this, key| {
                        let (inst_style, inst_border) =
                            pill_button_variant(false, Some(theme::accent_warm()), cx);
                        let fname = display_name.clone();
                        if custom_mhc2_ready {
                            this.child(
                                div()
                                    .px(px(8.0))
                                    .py(px(6.0))
                                    .rounded(px(6.0))
                                    .bg(theme::bg_elevated())
                                    .border_1()
                                    .border_color(theme::status_green().opacity(0.5))
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        Icon::new(IconName::Check)
                                            .size(px(12.0))
                                            .text_color(theme::status_green()),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme::status_green())
                                            .child(SharedString::from(format!(
                                                "Custom MHC2 profile installed ({})",
                                                key.filename()
                                            ))),
                                    ),
                            )
                        } else {
                            this.child(
                                div()
                                    .px(px(8.0))
                                    .py(px(6.0))
                                    .rounded(px(6.0))
                                    .bg(theme::bg_elevated())
                                    .border_1()
                                    .border_color(theme::accent_warm().opacity(0.6))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(6.0))
                                            .min_w_0()
                                            .flex_1()
                                            .child(
                                                Icon::new(IconName::TriangleAlert)
                                                    .size(px(12.0))
                                                    .text_color(theme::accent_warm()),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(theme::text_primary())
                                                    .truncate()
                                                    .child(SharedString::from(format!(
                                                        "Custom MHC2 profile needed for HDR/ACM tint ({})",
                                                        key.filename()
                                                    ))),
                                            ),
                                    )
                                    .child(
                                        Button::new(SharedString::from(format!(
                                            "disp-install-custom-mhc2-{}",
                                            mon.id
                                        )))
                                        .compact()
                                        .xsmall()
                                        .custom(inst_style)
                                        .border_1()
                                        .border_color(inst_border)
                                        .label(if uac_in_progress {
                                            "Authorizing..."
                                        } else {
                                            "Install Custom MHC2"
                                        })
                                        .disabled(uac_in_progress)
                                        .on_click(cx.listener(move |view, _ev, _window, cx| {
                                            view.on_install_custom_mhc2(key, fname.clone(), cx);
                                        })),
                                    ),
                            )
                        }
                    }),
            )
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
                            .gap(px(8.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(1.0))
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_semibold()
                                            .text_color(theme::text_primary())
                                            .child("Hardware RGB Gain"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme::text_muted())
                                            .child(rgb_gain_caption),
                                    ),
                            )
                            .when(!rgb_gain_is_neutral, |this| {
                                this.child(
                                    Button::new(SharedString::from(format!(
                                        "disp-rgb-gain-reset-{}",
                                        mon.id
                                    )))
                                    .compact()
                                    .xsmall()
                                    .custom(reset_tint_style)
                                    .border_1()
                                    .border_color(reset_tint_border)
                                    .label("Reset 100")
                                    .disabled(!online)
                                    .on_click(cx.listener(
                                        move |view, _ev, window, cx| {
                                            Self::on_reset_rgb_gain(
                                                view,
                                                &mon_id_gain_reset,
                                                window,
                                                cx,
                                            );
                                        },
                                    )),
                                )
                            }),
                    )
                    .child(render_rgb_gain_row(
                        "R",
                        rgb_gain.get(RgbChannel::Red),
                        rgb(0xF87171).into(),
                        &entry.rgb_gain_sliders[0],
                        rgb_gain_ch_disabled(0),
                    ))
                    .child(render_rgb_gain_row(
                        "G",
                        rgb_gain.get(RgbChannel::Green),
                        rgb(0x4ADE80).into(),
                        &entry.rgb_gain_sliders[1],
                        rgb_gain_ch_disabled(1),
                    ))
                    .child(render_rgb_gain_row(
                        "B",
                        rgb_gain.get(RgbChannel::Blue),
                        rgb(0x60A5FA).into(),
                        &entry.rgb_gain_sliders[2],
                        rgb_gain_ch_disabled(2),
                    )),
            )
            .child(generic_section)
            .when(contrast_reports, |this| {
                this.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(1.0))
                                .child(
                                    div()
                                        .text_xs()
                                        .font_semibold()
                                        .text_color(theme::text_primary())
                                        .child("Hardware Contrast"),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme::text_muted())
                                        .child(SharedString::from(contrast_caption.clone())),
                                ),
                        )
                        .child(render_rgb_gain_row(
                            "C",
                            contrast_value,
                            rgb(0x38BDF8).into(),
                            &entry.contrast_slider,
                            contrast_disabled,
                        )),
                )
            })
            .when(input_state.present, |this| {
                this.child(render_discrete_section(
                    "Input Source",
                    input_caption,
                    &input_current_text,
                    Button::new(SharedString::from(format!(
                        "disp-input-read-{}",
                        mon.id
                    )))
                    .compact()
                    .xsmall()
                    .custom(reset_tint_style)
                    .border_1()
                    .border_color(reset_tint_border)
                    .label("Read current")
                    .disabled(discrete_set_disabled)
                    .on_click(cx.listener(move |view, _ev, _window, cx| {
                        Self::on_read_input_source(view, &mon_id_input_read, cx);
                    })),
                    input_buttons,
                ))
            })
            .when(preset_state.present, |this| {
                this.child(render_discrete_section(
                    "Colour Preset",
                    preset_caption,
                    &preset_current_text,
                    Button::new(SharedString::from(format!(
                        "disp-preset-read-{}",
                        mon.id
                    )))
                    .compact()
                    .xsmall()
                    .custom(reset_tint_style)
                    .border_1()
                    .border_color(reset_tint_border)
                    .label("Read current")
                    .disabled(discrete_set_disabled)
                    .on_click(cx.listener(move |view, _ev, _window, cx| {
                        Self::on_read_color_preset(view, &mon_id_preset_read, cx);
                    })),
                    preset_buttons,
                ))
            })
            .child(div().h(px(1.0)).w_full().bg(theme::border_hairline()))
            // 7. Ambient Light Sensor (#87), only when a sensor is available.
            .when(als_controls_visible(status), |this| this.child(als_section))
            // 6. Hardware Brightness Output Mapping (#68)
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
                            .gap(px(8.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(1.0))
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_semibold()
                                            .text_color(theme::text_primary())
                                            .child("Hardware Brightness Output"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme::text_muted())
                                            .child(hw_mapping_caption),
                                    ),
                            )
                            .when(!hw_range_is_identity, |this| {
                                this.child(
                                    Button::new(SharedString::from(format!(
                                        "disp-hw-range-reset-{}",
                                        mon.id
                                    )))
                                    .compact()
                                    .xsmall()
                                    .custom(reset_b_style)
                                    .border_1()
                                    .border_color(reset_b_border)
                                    .label("Reset range")
                                    .disabled(hw_mapping_disabled)
                                    .on_click(cx.listener(
                                        move |view, _ev, window, cx| {
                                            Self::on_reset_hw_range(
                                                view,
                                                &mon_id_range_reset,
                                                window,
                                                cx,
                                            );
                                        },
                                    )),
                                )
                            }),
                    )
                    .child(render_rgb_gain_row(
                        "Lo",
                        hw_range_low,
                        theme::accent_cool(),
                        &entry.hw_range_low_slider,
                        hw_mapping_disabled,
                    ))
                    .child(render_rgb_gain_row(
                        "Hi",
                        hw_range_high,
                        theme::accent_warm(),
                        &entry.hw_range_high_slider,
                        hw_mapping_disabled,
                    ))
                    .children(curve_rows)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                Button::new(SharedString::from(format!(
                                    "disp-curve-add-{}",
                                    mon.id
                                )))
                                .compact()
                                .xsmall()
                                .custom(reset_tint_style)
                                .border_1()
                                .border_color(reset_tint_border)
                                .label("Add curve point")
                                .disabled(hw_mapping_disabled || !entry.draft.hw_curve.can_add())
                                .on_click(cx.listener(move |view, _ev, window, cx| {
                                    Self::on_hw_curve_add(view, &mon_id_curve_add, window, cx);
                                })),
                            )
                            .when(!entry.draft.hw_curve.points().is_empty(), |this| {
                                this.child(
                                    Button::new(SharedString::from(format!(
                                        "disp-curve-clear-{}",
                                        mon.id
                                    )))
                                    .compact()
                                    .xsmall()
                                    .custom(reset_tint_style)
                                    .border_1()
                                    .border_color(reset_tint_border)
                                    .label("Clear curve")
                                    .disabled(hw_mapping_disabled)
                                    .on_click(cx.listener(move |view, _ev, window, cx| {
                                        Self::on_hw_curve_clear(
                                            view,
                                            &mon_id_curve_clear,
                                            window,
                                            cx,
                                        );
                                    })),
                                )
                            }),
                    ),
            )
    }
}

fn monitor_friendly_name(
    status: Option<&DaemonStatus>,
    config: &LumosConfig,
    monitor_id: &str,
) -> String {
    // Rename precedence (#49): config display_name > status friendly >
    // config friendly_name > Monitor ID.
    if let Some(monitor) = status.and_then(|s| s.monitors.iter().find(|m| m.id == monitor_id)) {
        return monitor_display_name_for(monitor, Some(config));
    }
    config
        .monitors
        .get(monitor_id)
        .map(|m| m.friendly_name.clone())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| monitor_id.to_owned())
}

/// Always-on connection-type label (#49): the daemon-reported DISPLAYCONFIG
/// output technology, else `"Unknown"`. Brightness-protocol names
/// (`"DDC/CI"` / `"WMI"`) are never synthesized as a connection type.
#[must_use]
pub fn connection_label(monitor: &MonitorStatus) -> String {
    let reported = monitor.connection_type.trim();
    if reported.is_empty() || matches!(reported, "DDC/CI" | "WMI") {
        "Unknown".to_owned()
    } else {
        reported.to_owned()
    }
}

/// Which per-monitor identity flag a toggle row edits (#49).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IdentityFlag {
    Hidden,
    SkipAutoApply,
    Excluded,
    BlockDdcci,
}

#[allow(clippy::too_many_arguments)]
fn render_identity_toggle_row(
    switch_id: SharedString,
    label: &'static str,
    hint: &'static str,
    checked: bool,
    disabled: bool,
    kind: IdentityFlag,
    monitor_id: String,
    cx: &mut Context<LumosDashboardView>,
) -> gpui_kit::gpui::Div {
    // Selected vs available is carried by tone (green switch / primary
    // label vs muted) and by explicit state text — never color alone.
    let state_color = if checked {
        theme::status_green()
    } else {
        theme::text_muted()
    };
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(theme::space_12())
        .child(
            div()
                .flex()
                .flex_col()
                .gap(theme::space_4())
                .child(
                    div()
                        .text_xs()
                        .font_semibold()
                        .text_color(if checked {
                            theme::text_primary()
                        } else {
                            theme::text_secondary()
                        })
                        .child(label),
                )
                .child(div().text_xs().text_color(theme::text_muted()).child(hint)),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(theme::space_8())
                .child(
                    div()
                        .text_xs()
                        .font_semibold()
                        .text_color(state_color)
                        .child(if checked { "On" } else { "Off" }),
                )
                .child(
                    Switch::new(switch_id)
                        .checked(checked)
                        .disabled(disabled)
                        .with_size(Size::Small)
                        .color(state_color)
                        .on_change(cx.listener(
                            move |view, checked: &bool, _window, cx| match kind {
                                IdentityFlag::Hidden => {
                                    DisplaysTabState::on_toggle_hidden(
                                        view,
                                        &monitor_id,
                                        *checked,
                                        cx,
                                    );
                                }
                                IdentityFlag::SkipAutoApply => {
                                    DisplaysTabState::on_toggle_skip_auto_apply(
                                        view,
                                        &monitor_id,
                                        *checked,
                                        cx,
                                    );
                                }
                                IdentityFlag::Excluded => {
                                    DisplaysTabState::on_toggle_excluded(
                                        view,
                                        &monitor_id,
                                        *checked,
                                        cx,
                                    );
                                }
                                IdentityFlag::BlockDdcci => {
                                    DisplaysTabState::on_toggle_block_ddcci(
                                        view,
                                        &monitor_id,
                                        *checked,
                                        cx,
                                    );
                                }
                            },
                        )),
                ),
        )
}

fn format_signed_offset(val: i32, unit: &str) -> String {
    if val > 0 {
        format!("+{val}{unit}")
    } else {
        format!("{val}{unit}")
    }
}

fn backend_badge_color(kind: ColorBackendKind) -> Hsla {
    match kind {
        ColorBackendKind::Gdi => theme::accent_cool(),
        ColorBackendKind::Mhc2 => theme::status_green(),
        ColorBackendKind::Disabled | ColorBackendKind::None => theme::text_muted(),
        ColorBackendKind::SkippedHdr | ColorBackendKind::SkippedAcm => theme::accent_warm(),
    }
}

fn rgb_to_hsla(r: f32, g: f32, b: f32) -> Hsla {
    let to_u8 = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u32;
    let hex = (to_u8(r) << 16) | (to_u8(g) << 8) | to_u8(b);
    rgb(hex).into()
}

fn render_tint_channel_row(
    label: &'static str,
    value: f32,
    color: Hsla,
    slider: &Entity<SliderState>,
    disabled: bool,
) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .gap(px(8.0))
        .child(
            div()
                .w(px(16.0))
                .text_xs()
                .font_semibold()
                .text_color(color)
                .child(label),
        )
        .child(
            div().flex_1().min_w_0().child(slider_with_wheel(
                slider,
                disabled,
                Slider::new(slider)
                    .horizontal()
                    .disabled(disabled)
                    .bg(color)
                    .text_color(theme::text_primary()),
            )),
        )
        .child(
            div()
                .w(px(36.0))
                .text_xs()
                .text_color(theme::text_secondary())
                .child(SharedString::from(format!("{value:.2}"))),
        )
}

/// One discrete DDC section (#66): title/caption, current-value line,
/// a read button, and the enumerated set buttons (empty for
/// bare-code panels, which therefore show reads only).
#[allow(clippy::too_many_arguments)]
fn render_discrete_section(
    title: &'static str,
    caption: &str,
    current_text: &str,
    read_button: Button,
    set_buttons: Vec<Button>,
) -> gpui_kit::gpui::Div {
    div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(1.0))
                        .child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .text_color(theme::text_primary())
                                .child(title),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme::text_muted())
                                .child(SharedString::from(caption.to_owned())),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme::text_secondary())
                                .child(SharedString::from(current_text.to_owned())),
                        ),
                )
                .child(read_button),
        )
        .when(!set_buttons.is_empty(), |this| {
            this.child(div().flex().flex_wrap().gap(px(6.0)).children(set_buttons))
        })
}

/// Pushes the draft curve points into the (fixed-size) curve slider
/// entities; rows past the point count rest at the neutral midpoint.
fn refresh_curve_sliders(
    entry: &MonitorControlEntry,
    window: &mut Window,
    cx: &mut Context<LumosDashboardView>,
) {
    for idx in 0..MAX_CURVE_POINTS {
        let point = entry.draft.hw_curve.points().get(idx).copied();
        let input_val = point.map_or(50.0, |p| f32::from(p.input));
        let output_val = point.map_or(50.0, |p| f32::from(p.output));
        entry.hw_curve_input_sliders[idx].update(cx, |s, cx| s.set_value(input_val, window, cx));
        entry.hw_curve_output_sliders[idx].update(cx, |s, cx| s.set_value(output_val, window, cx));
    }
}

fn render_rgb_gain_row(
    label: &'static str,
    value: u8,
    color: Hsla,
    slider: &Entity<SliderState>,
    disabled: bool,
) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .gap(px(8.0))
        .child(
            div()
                .w(px(16.0))
                .text_xs()
                .font_semibold()
                .text_color(color)
                .child(label),
        )
        .child(
            div().flex_1().min_w_0().child(slider_with_wheel(
                slider,
                disabled,
                Slider::new(slider)
                    .horizontal()
                    .disabled(disabled)
                    .bg(color)
                    .text_color(theme::text_primary()),
            )),
        )
        .child(
            div()
                .w(px(36.0))
                .text_xs()
                .text_color(theme::text_secondary())
                .child(SharedString::from(format!("{value}%"))),
        )
}

fn notice_banner(msg: &str, is_err: bool) -> impl IntoElement {
    let accent = if is_err {
        theme::status_alert()
    } else {
        theme::status_green()
    };
    div()
        .px(theme::space_12())
        .py(theme::space_8())
        .rounded(theme::radius_control())
        .bg(theme::bg_card())
        .border_1()
        .border_color(accent)
        .text_xs()
        .text_color(accent)
        .child(SharedString::from(msg.to_owned()))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use chrono::Utc;
    use lumos_core::config::ProfileConfig;
    use lumos_core::ipc::MonitorColorMode;
    use lumos_core::schedule::SolarPhase;
    use lumos_core::state::OverrideSource;

    use super::*;

    fn mk_monitor(id: &str, hdr: bool, acm: bool, ddc: bool, wmi: bool) -> MonitorStatus {
        MonitorStatus {
            id: id.to_owned(),
            friendly_name: format!("Monitor {id}"),
            is_primary: id == "M1",
            hdr_active: hdr,
            acm_active: acm,
            supports_ddcci: ddc,
            supports_wmi_brightness: wmi,
            current_kelvin: 4000,
            software_brightness: 1.0,
            hardware_brightness: (ddc || wmi).then_some(70),
            override_source: OverrideSource::Scheduled,
            active_backend: if hdr {
                ColorBackendKind::SkippedHdr
            } else if acm {
                ColorBackendKind::SkippedAcm
            } else {
                ColorBackendKind::Gdi
            },
            rgb_gain_capabilities: None,
            ddc_capabilities: None,
            hardware_contrast_percent: None,
            input_source: None,
            color_preset: None,
            hidden: false,
            connection_type: String::new(),
            bounds: lumos_core::ipc::MonitorBounds::default(),
            generic_vcp_features: Vec::new(),
            generic_vcp_values: Vec::new(),
            brightness_vcp: None,
            pause_remaining_secs: None,
            als_active: false,
            als_mapped_percent: None,
        }
    }

    fn mk_status(monitors: Vec<MonitorStatus>, hdr_installed: bool) -> DaemonStatus {
        DaemonStatus {
            version: "0.2.0".to_owned(),
            active_source: OverrideSource::Scheduled,
            solar_phase: SolarPhase::Night,
            next_event: None,
            pause_remaining_secs: None,
            timed_profile_name: None,
            timed_profile_remaining_secs: None,
            extended_gamma_unlocked: false,
            hdr_profiles_installed: hdr_installed,
            hotkey_errors: BTreeMap::new(),
            has_manual_offset: false,
            schedule_preview_active: false,
            grayscale_enabled: false,
            smart_lighting: lumos_core::ipc::SmartLightingStatus::default(),
            als: Default::default(),
            monitors,
        }
    }

    #[test]
    fn discrete_sections_hidden_unless_caps_report_the_code() {
        // Unprobed capabilities: both sections hidden.
        assert!(!input_source_control_state(None).present);
        assert!(!color_preset_control_state(None).present);

        // Caps without the codes: still hidden.
        let caps = DdcCapabilities {
            vcp_codes: vec![0x10, 0x12],
            ..DdcCapabilities::default()
        };
        assert!(!input_source_control_state(Some(&caps)).present);
        assert!(!color_preset_control_state(Some(&caps)).present);

        // Bare codes: present for reads, but set controls hidden.
        let bare = DdcCapabilities {
            vcp_codes: vec![0x14, 0x60],
            ..DdcCapabilities::default()
        };
        let input = input_source_control_state(Some(&bare));
        assert!(input.present && !input.settable);
        let preset = color_preset_control_state(Some(&bare));
        assert!(preset.present && !preset.settable);

        // Enumerated values: settable.
        let enumerated = DdcCapabilities {
            color_presets: vec![0x08],
            input_sources: vec![0x11],
            vcp_codes: vec![0x14, 0x60],
            ..DdcCapabilities::default()
        };
        assert!(input_source_control_state(Some(&enumerated)).settable);
        assert!(color_preset_control_state(Some(&enumerated)).settable);
    }

    #[test]
    fn connection_label_returns_reported_label_or_unknown_never_protocol_names() {
        let mut mon = mk_monitor("M1", false, false, true, false);
        mon.connection_type = String::new();
        assert_eq!(connection_label(&mon), "Unknown");

        mon.supports_ddcci = false;
        mon.supports_wmi_brightness = true;
        assert_eq!(connection_label(&mon), "Unknown");

        mon.connection_type = "HDMI".to_owned();
        assert_eq!(connection_label(&mon), "HDMI");

        mon.connection_type = "DDC/CI".to_owned();
        assert_eq!(connection_label(&mon), "Unknown");
    }

    #[test]
    fn monitor_patch_builders_preserve_fields_and_clamp_bounds() {
        let mut cfg = LumosConfig::default();
        cfg.monitors.insert(
            "M1".to_owned(),
            MonitorConfig {
                friendly_name: "Primary OLED".to_owned(),
                sync_with_master: false,
                kelvin_offset: 200,
                brightness_offset: -10,
                backend_override: BackendOverride::Mhc2,
                custom_tint: CustomTintConfig {
                    enabled: true,
                    r: 1.0,
                    g: 0.9,
                    b: 0.8,
                },
                hardware_rgb_gain: RgbGainPercent::NEUTRAL,
                ..MonitorConfig::default()
            },
        );

        let k_patch = build_monitor_kelvin_offset_patch(&cfg, "M1", "Primary OLED", 5000);
        assert_eq!(k_patch["monitors"]["M1"]["kelvin_offset"], 2000);
        assert_eq!(k_patch["monitors"]["M1"]["sync_with_master"], false);
        assert_eq!(k_patch["monitors"]["M1"]["backend_override"], "mhc2");

        let b_patch = build_monitor_brightness_offset_patch(&cfg, "M1", "Primary OLED", -99);
        assert_eq!(b_patch["monitors"]["M1"]["brightness_offset"], -50);
        assert_eq!(b_patch["monitors"]["M1"]["kelvin_offset"], 200);

        let be_patch =
            build_monitor_backend_override_patch(&cfg, "M1", "Primary OLED", BackendOverride::Gdi);
        assert_eq!(be_patch["monitors"]["M1"]["backend_override"], "gdi");
        assert_eq!(be_patch["monitors"]["M1"]["custom_tint"]["enabled"], true);

        let tint_patch = build_monitor_custom_tint_patch(
            &cfg,
            "M1",
            "Primary OLED",
            CustomTintConfig {
                enabled: true,
                r: 1.5,
                g: 0.75,
                b: -0.2,
            },
        );
        assert_eq!(tint_patch["monitors"]["M1"]["custom_tint"]["r"], 1.0);
        assert_eq!(tint_patch["monitors"]["M1"]["custom_tint"]["g"], 0.75);
        assert_eq!(tint_patch["monitors"]["M1"]["custom_tint"]["b"], 0.0);
        assert_eq!(tint_patch["monitors"]["M1"]["brightness_offset"], -10);
    }

    #[test]
    fn calibration_and_tint_sliders_commit_only_on_release_and_suppress_external_jitter() {
        let cfg = LumosConfig::default();
        let mut draft = MonitorCalibrationDraft::from_config(None);
        let t0 = Instant::now();

        // Dragging updates preview only and suppresses external config sync during drag.
        let preview_k = draft.on_kelvin_offset_change(370.0, t0);
        assert_eq!(preview_k, 350);
        assert_eq!(draft.kelvin_offset, 350);
        assert!(draft.is_kelvin_suppressed(t0 + Duration::from_millis(50)));

        let preview_b = draft.on_brightness_offset_change(-22.0, t0);
        assert_eq!(preview_b, -22);
        assert_eq!(draft.brightness_offset, -22);
        assert!(draft.is_brightness_suppressed(t0 + Duration::from_millis(50)));

        let preview_r = draft.on_tint_channel_change(0, 0.844, t0);
        assert!((preview_r - 0.84).abs() < 1e-4);
        assert!(draft.is_tint_suppressed(0, t0 + Duration::from_millis(50)));

        // Incoming stale config while dragging must NOT snap preview values back.
        let changed = draft.sync_from_config(None, t0 + Duration::from_millis(100));
        assert!(!changed);
        assert_eq!(draft.kelvin_offset, 350);
        assert_eq!(draft.brightness_offset, -22);
        assert!((draft.custom_tint.r - 0.84).abs() < 1e-4);

        // Release emits the single config patch.
        let t_rel = t0 + Duration::from_millis(200);
        let k_patch = draft.on_kelvin_offset_release(410.0, t_rel, &cfg, "M1", "Desk");
        assert_eq!(k_patch["monitors"]["M1"]["kelvin_offset"], 400);

        let b_patch = draft.on_brightness_offset_release(-25.0, t_rel, &cfg, "M1", "Desk");
        assert_eq!(b_patch["monitors"]["M1"]["brightness_offset"], -25);

        let tint_patch = draft.on_tint_channel_release(1, 0.65, t_rel, &cfg, "M1", "Desk");
        assert!(
            (tint_patch["monitors"]["M1"]["custom_tint"]["g"]
                .as_f64()
                .unwrap()
                - 0.65)
                .abs()
                < 1e-5
        );
    }

    #[test]
    fn generic_draft_add_remove_release_and_status_seed_follow_config() {
        let t0 = Instant::now();
        let mut mon_cfg = MonitorConfig {
            generic_vcp_features: vec![GenericVcpFeatureConfig {
                code: 0x62,
                label: "Volume".to_owned(),
            }],
            brightness_vcp: Some(0x12),
            ..MonitorConfig::default()
        };
        let mut draft = MonitorCalibrationDraft::from_config(Some(&mon_cfg));
        assert_eq!(draft.generic_vcp_features.len(), 1);
        assert_eq!(draft.generic_percents.get(&0x62), Some(&50));
        assert_eq!(draft.brightness_vcp, Some(0x12));

        // Add: denylisted and duplicate codes rejected, valid appends.
        assert!(!draft.add_generic_feature(0x10, "Luminance"));
        assert!(!draft.add_generic_feature(0x62, "Again"));
        assert!(draft.add_generic_feature(0x20, "  Backlight  "));
        assert_eq!(draft.generic_vcp_features.len(), 2);
        assert_eq!(draft.generic_vcp_features[1].label, "Backlight");
        assert_eq!(draft.generic_percents.get(&0x20), Some(&50));

        // Change/release only affect added codes and snap to percent.
        assert_eq!(draft.on_generic_change(0x99, 10.0, t0), None);
        assert_eq!(draft.on_generic_change(0x62, 33.6, t0), Some(34));
        assert!(draft.is_generic_suppressed(0x62, t0 + Duration::from_millis(50)));
        assert_eq!(draft.on_generic_release(0x62, 40.2, t0), Some(40));
        assert_eq!(draft.generic_percents.get(&0x62), Some(&40));

        // Status seeding respects the drag guard, then applies after release.
        let mut mon = mk_monitor("M1", false, false, true, false);
        mon.generic_vcp_values = vec![lumos_core::ipc::GenericVcpStatusValue {
            code: 0x62,
            percent: 77,
        }];
        assert!(!draft.sync_generic_from_status(&mon, t0 + Duration::from_millis(50)));
        assert_eq!(draft.generic_percents.get(&0x62), Some(&40));
        draft.reset_guards();
        assert!(draft.sync_generic_from_status(&mon, t0 + Duration::from_millis(60)));
        assert_eq!(draft.generic_percents.get(&0x62), Some(&77));

        // Config sync replaces features/brightness and prunes percents.
        mon_cfg.generic_vcp_features.clear();
        mon_cfg.brightness_vcp = None;
        assert!(draft.sync_from_config(Some(&mon_cfg), t0 + Duration::from_secs(5)));
        assert!(draft.generic_vcp_features.is_empty());
        assert!(draft.generic_percents.is_empty());
        assert_eq!(draft.brightness_vcp, None);

        // Remove path on a fresh draft.
        let mut draft2 = MonitorCalibrationDraft::from_config(None);
        assert!(draft2.add_generic_feature(0x62, ""));
        assert!(draft2.remove_generic_feature(0x62));
        assert!(!draft2.remove_generic_feature(0x62));
        assert!(draft2.generic_percents.is_empty());
    }

    #[test]
    fn curve_editor_enforces_monotonicity_on_move_add_remove() {
        use lumos_core::mapping::CurvePoint;

        let mut model = CurveEditorModel::new(vec![
            CurvePoint::new(0, 10),
            CurvePoint::new(50, 60),
            CurvePoint::new(100, 100),
        ]);
        assert!(model.is_active());

        // Moving the middle input past its neighbour clamps between them.
        model.set_point_input(1, 150.0);
        assert_eq!(model.points()[1].input, 99);
        // Moving the middle output below the previous point clamps up.
        model.set_point_output(1, 0.0);
        assert_eq!(model.points()[1].output, 11);
        // First-point input cannot reach the second point's input.
        model.set_point_input(0, 99.0);
        assert_eq!(model.points()[0].input, 98);

        // Add inserts a midpoint; remove shrinks; clear empties.
        let mut model =
            CurveEditorModel::new(vec![CurvePoint::new(0, 0), CurvePoint::new(100, 100)]);
        assert!(model.add_point());
        assert_eq!(
            model.points(),
            &[
                CurvePoint::new(0, 0),
                CurvePoint::new(50, 50),
                CurvePoint::new(100, 100)
            ]
        );
        assert!(model.remove_point(1));
        assert_eq!(model.points().len(), 2);
        model.clear();
        assert!(model.points().is_empty());
        assert!(!model.is_active());

        // Empty editor seeds an identity curve on first add; five is the cap.
        assert!(model.add_point());
        assert_eq!(
            model.points(),
            &[
                CurvePoint::new(0, 0),
                CurvePoint::new(50, 50),
                CurvePoint::new(100, 100)
            ]
        );
        while model.can_add() {
            assert!(model.add_point());
        }
        assert_eq!(model.points().len(), 5);
        assert!(!model.add_point());
        // Sanitized construction drops invalid/lone points.
        assert!(
            CurveEditorModel::new(vec![CurvePoint::new(50, 50)])
                .points()
                .is_empty()
        );
    }

    #[test]
    fn contrast_draft_seeds_from_live_then_saved_and_commits_on_release_only() {
        let cfg = LumosConfig::default();
        let mut draft = MonitorCalibrationDraft::from_config(None);
        let t0 = Instant::now();

        // First edit seeding: live read (33) beats the 50 fallback; a saved
        // value beats the live read.
        assert_eq!(draft.hardware_contrast_percent, None);
        assert_eq!(draft.seeded_contrast_value(Some(33)), 33);
        assert_eq!(draft.seeded_contrast_value(None), 50);
        draft.hardware_contrast_percent = Some(80);
        assert_eq!(draft.seeded_contrast_value(Some(33)), 80);

        let mut draft = MonitorCalibrationDraft::from_config(None);
        // Drag preview updates the draft and suppresses external sync, but
        // the config patch is only emitted on release (commit-on-release).
        let preview = draft.on_contrast_change(64.4, t0);
        assert_eq!(preview, 64);
        assert_eq!(draft.hardware_contrast_percent, Some(64));
        assert!(draft.is_contrast_suppressed(t0 + Duration::from_millis(50)));
        let changed = draft.sync_from_config(None, t0 + Duration::from_millis(100));
        assert!(!changed);
        assert_eq!(draft.hardware_contrast_percent, Some(64));

        let patch =
            draft.on_contrast_release(65.0, t0 + Duration::from_millis(200), &cfg, "M1", "Desk");
        assert_eq!(patch["monitors"]["M1"]["hardware_contrast_percent"], 65);

        // External config sync clears the saved value when not suppressed.
        let mut saved_cfg = LumosConfig::default();
        saved_cfg.monitors.insert(
            "M1".to_owned(),
            MonitorConfig {
                hardware_contrast_percent: Some(45),
                ..MonitorConfig::default()
            },
        );
        let later = t0 + Duration::from_secs(10);
        assert!(draft.sync_from_config(saved_cfg.monitors.get("M1"), later));
        assert_eq!(draft.hardware_contrast_percent, Some(45));
    }

    #[test]
    fn contrast_slider_follows_seeded_value_from_status_unless_user_modified() {
        let t0 = Instant::now();
        let mut draft = MonitorCalibrationDraft::from_config(None);
        let mut mon = mk_monitor("M1", false, false, true, false);

        // No saved value: the slider follows the live status percent even
        // though the draft's saved percent never changes.
        mon.hardware_contrast_percent = Some(33);
        assert!(draft.sync_contrast_from_status(&mon, t0));
        assert_eq!(draft.contrast_slider_value(), Some(33));
        assert!(!draft.sync_contrast_from_status(&mon, t0));
        mon.hardware_contrast_percent = Some(41);
        assert!(draft.sync_contrast_from_status(&mon, t0));
        assert_eq!(draft.contrast_slider_value(), Some(41));

        // User drag: tracker follows the user value and external sync is
        // suppressed while the guard window is active.
        assert_eq!(draft.on_contrast_change(64.0, t0), 64);
        assert_eq!(draft.contrast_slider_value(), Some(64));
        assert!(!draft.sync_contrast_from_status(&mon, t0 + Duration::from_millis(50)));
        assert_eq!(draft.contrast_slider_value(), Some(64));

        // Saved percent beats the live read once a value is saved.
        let mut saved_cfg = LumosConfig::default();
        saved_cfg.monitors.insert(
            "M1".to_owned(),
            MonitorConfig {
                hardware_contrast_percent: Some(80),
                ..MonitorConfig::default()
            },
        );
        let mut saved_draft = MonitorCalibrationDraft::from_config(saved_cfg.monitors.get("M1"));
        mon.hardware_contrast_percent = Some(33);
        assert!(saved_draft.sync_contrast_from_status(&mon, t0));
        assert_eq!(saved_draft.contrast_slider_value(), Some(80));

        // Neither saved nor live: the 50 fallback seeds the slider.
        let mut fresh = MonitorCalibrationDraft::from_config(None);
        mon.hardware_contrast_percent = None;
        assert!(fresh.sync_contrast_from_status(&mon, t0));
        assert_eq!(fresh.contrast_slider_value(), Some(50));
    }

    #[test]
    fn contrast_slider_visible_only_when_caps_report_contrast() {
        let mut with_contrast = mk_monitor("M1", false, false, true, false);
        with_contrast.ddc_capabilities = Some(lumos_core::color_backend::DdcCapabilities {
            contrast: Some(lumos_core::color_backend::VcpRange::new(0, 100)),
            ..lumos_core::color_backend::DdcCapabilities::default()
        });
        assert!(monitor_reports_contrast(&with_contrast));
        let without = mk_monitor("M2", false, false, true, false);
        assert!(!monitor_reports_contrast(&without));
        let mut probed_no_contrast = mk_monitor("M3", false, false, true, false);
        probed_no_contrast.ddc_capabilities =
            Some(lumos_core::color_backend::DdcCapabilities::default());
        assert!(!monitor_reports_contrast(&probed_no_contrast));
    }

    #[test]
    fn hw_range_and_curve_draft_commit_only_on_release() {
        use lumos_core::mapping::CurvePoint;

        let cfg = LumosConfig::default();
        let mut draft = MonitorCalibrationDraft::from_config(None);
        let t0 = Instant::now();

        // Identity defaults.
        assert_eq!(draft.hw_range_low, 0);
        assert_eq!(draft.hw_range_high, 100);
        assert!(!draft.hw_curve.is_active());

        // Dragging the low endpoint past the high endpoint clamps; the
        // release emits the single range patch.
        let preview = draft.on_hw_range_change(true, 120.0, t0);
        assert_eq!(preview, 100);
        let patch = draft.on_hw_range_release(true, 30.0, t0, &cfg, "M1", "Desk");
        assert_eq!(patch["monitors"]["M1"]["hardware_brightness_range_low"], 30);
        assert_eq!(
            patch["monitors"]["M1"]["hardware_brightness_range_high"],
            100
        );

        let patch = draft.on_hw_range_release(false, 80.0, t0, &cfg, "M1", "Desk");
        assert_eq!(
            patch["monitors"]["M1"]["hardware_brightness_range_high"],
            80
        );
        assert_eq!(patch["monitors"]["M1"]["hardware_brightness_range_low"], 30);

        // Curve point changes preview in the model; release patches the curve.
        draft.hw_curve =
            CurveEditorModel::new(vec![CurvePoint::new(0, 0), CurvePoint::new(100, 100)]);
        let moved = draft.on_hw_curve_point_change(0, false, 20.0, t0);
        assert_eq!(moved, Some(20));
        let curve_patch = draft.on_hw_curve_point_release(0, false, 20.0, t0, &cfg, "M1", "Desk");
        assert_eq!(
            curve_patch["monitors"]["M1"]["hardware_brightness_curve"][0]["output"],
            20
        );
        assert_eq!(
            curve_patch["monitors"]["M1"]["hardware_brightness_curve"][1]["input"],
            100
        );
    }

    #[test]
    fn custom_mhc2_key_and_setup_applicability_detect_hdr_acm_and_sdr_correctly() {
        let sdr = mk_monitor("M_SDR", false, false, true, false);
        let hdr = mk_monitor("M_HDR", true, false, false, false);
        let acm = mk_monitor("M_ACM", false, true, false, true);
        assert_eq!(sdr.color_mode(), MonitorColorMode::Sdr);

        let mut cfg = LumosConfig::default();
        cfg.monitors.insert(
            "M_SDR".to_owned(),
            MonitorConfig {
                friendly_name: "SDR".to_owned(),
                custom_tint: CustomTintConfig {
                    enabled: true,
                    r: 1.0,
                    g: 0.85,
                    b: 0.70,
                },
                ..MonitorConfig::default()
            },
        );
        cfg.monitors.insert(
            "M_HDR".to_owned(),
            MonitorConfig {
                friendly_name: "HDR".to_owned(),
                custom_tint: CustomTintConfig {
                    enabled: true,
                    r: 1.0,
                    g: 0.85,
                    b: 0.70,
                },
                ..MonitorConfig::default()
            },
        );
        cfg.monitors.insert(
            "M_ACM".to_owned(),
            MonitorConfig {
                friendly_name: "ACM".to_owned(),
                custom_tint: CustomTintConfig {
                    enabled: false,
                    r: 1.0,
                    g: 0.5,
                    b: 0.5,
                },
                ..MonitorConfig::default()
            },
        );

        // SDR on Auto uses GDI Gamma Ramps -> no custom MHC2 install needed; Extended Gamma applies.
        assert_eq!(needed_custom_mhc2_key(&sdr, &cfg, None), None);
        assert!(monitor_supports_extended_gamma(
            &sdr,
            cfg.monitors.get("M_SDR")
        ));

        // HDR with Custom Tint enabled computes the exact CustomMhc2Key matching daemon target RGB.
        let hdr_key = needed_custom_mhc2_key(&hdr, &cfg, None).expect("HDR needs custom MHC2");
        let base_4000 = kelvin_to_rgb(4000.0);
        let expected_hdr_key = CustomMhc2Key::from_state(
            [base_4000[0], base_4000[1] * 0.85, base_4000[2] * 0.70],
            1.0,
        );
        assert_eq!(hdr_key, expected_hdr_key);
        assert!(!monitor_supports_extended_gamma(
            &hdr,
            cfg.monitors.get("M_HDR")
        ));

        // ACM with Custom Tint disabled needs no custom MHC2, but still needs HDR bank if uninstalled.
        assert_eq!(needed_custom_mhc2_key(&acm, &cfg, None), None);
        let status_uninstalled = mk_status(vec![sdr.clone(), hdr.clone(), acm.clone()], false);
        assert!(!monitor_needs_hdr_bank_setup(
            &status_uninstalled,
            Some(&cfg),
            &sdr
        ));
        assert!(monitor_needs_hdr_bank_setup(
            &status_uninstalled,
            Some(&cfg),
            &hdr
        ));
        assert!(monitor_needs_hdr_bank_setup(
            &status_uninstalled,
            Some(&cfg),
            &acm
        ));

        // Switching SDR to BackendOverride::Mhc2 makes custom MHC2 + HDR bank setup applicable!
        cfg.monitors.get_mut("M_SDR").unwrap().backend_override = BackendOverride::Mhc2;
        assert!(needed_custom_mhc2_key(&sdr, &cfg, None).is_some());
        assert!(monitor_needs_hdr_bank_setup(
            &status_uninstalled,
            Some(&cfg),
            &sdr
        ));
        assert!(!monitor_supports_extended_gamma(
            &sdr,
            cfg.monitors.get("M_SDR")
        ));

        // Active preset profile with `tint_rgb` ("darkroom") composes multiplicatively in custom MHC2 key.
        let mut hdr_darkroom = hdr.clone();
        hdr_darkroom.current_kelvin = 1900;
        hdr_darkroom.software_brightness = 0.60;
        hdr_darkroom.override_source = OverrideSource::ManualProfile {
            name: "darkroom".to_owned(),
        };
        cfg.profiles.insert(
            "darkroom".to_owned(),
            ProfileConfig {
                kelvin: 1900,
                software_brightness: 60,
                hardware_brightness: Some(15),
                tint_rgb: Some([1.0, 0.12, 0.05]),
                hardware_rgb_gain: None,
                pinned_to_tray: false,
            },
        );
        let dr_key = needed_custom_mhc2_key(&hdr_darkroom, &cfg, None).expect("darkroom custom");
        assert_eq!(
            dr_key,
            CustomMhc2Key::from_state([1.0, 0.12 * 0.85, 0.05 * 0.70], 0.60)
        );
    }

    #[test]
    fn hotplug_reconcile_removes_unplugged_monitors_and_adds_new_monitors_cleanly() {
        let mut cfg = LumosConfig::default();
        cfg.monitors.insert(
            "M2".to_owned(),
            MonitorConfig {
                friendly_name: "Side".to_owned(),
                kelvin_offset: -300,
                ..MonitorConfig::default()
            },
        );
        let m1 = mk_monitor("M1", false, false, true, false);
        let m2 = mk_monitor("M2", true, false, false, false);
        let now = Instant::now();

        let mut drafts = BTreeMap::new();
        let st1 = mk_status(vec![m1.clone(), m2.clone()], true);
        reconcile_monitor_drafts(&mut drafts, Some(&st1), Some(&cfg), now);
        assert_eq!(drafts.len(), 2);
        assert_eq!(drafts["M2"].kelvin_offset, -300);

        // Unplug M1 and plug M3
        let m3 = mk_monitor("M3", false, true, false, false);
        let st2 = mk_status(vec![m2, m3], true);
        let _ = Utc::now();
        reconcile_monitor_drafts(&mut drafts, Some(&st2), Some(&cfg), now);
        assert!(!drafts.contains_key("M1"));
        assert!(drafts.contains_key("M2"));
        assert!(drafts.contains_key("M3"));
    }
    #[test]
    fn als_endpoint_parsers_validate_ranges_and_labels() {
        assert_eq!(parse_als_lux_field("Dark lux", "10").unwrap(), 10.0);
        assert_eq!(
            parse_als_lux_field("Bright lux", " 1000.5 ").unwrap(),
            1000.5
        );
        assert!(parse_als_lux_field("Dark lux", "0").is_err());
        assert!(parse_als_lux_field("Dark lux", "-5").is_err());
        assert!(parse_als_lux_field("Dark lux", "abc").is_err());
        assert!(parse_als_lux_field("Dark lux", "").is_err());
        assert!(parse_als_lux_field("Dark lux", "NaN").is_err());
        let err = parse_als_lux_field("Dark lux", "0").unwrap_err();
        assert!(err.contains("Dark lux"), "{err}");

        assert_eq!(parse_als_percent_field("Min brightness %", "0").unwrap(), 0);
        assert_eq!(
            parse_als_percent_field("Max brightness %", "100").unwrap(),
            100
        );
        assert!(parse_als_percent_field("Min brightness %", "101").is_err());
        assert!(parse_als_percent_field("Min brightness %", "-1").is_err());
        assert!(parse_als_percent_field("Min brightness %", "1.5").is_err());

        let fields = parse_als_endpoint_fields("10", "1000", "10", "100").unwrap();
        assert_eq!(fields.dark_lux, 10.0);
        assert_eq!(fields.bright_lux, 1000.0);
        assert_eq!(fields.min_percent, 10);
        assert_eq!(fields.max_percent, 100);
        // The failing field surfaces in the error.
        let err = parse_als_endpoint_fields("10", "1000", "10", "999").unwrap_err();
        assert!(err.contains("Max brightness %"), "{err}");
        let err = parse_als_endpoint_fields("x", "1000", "10", "100").unwrap_err();
        assert!(err.contains("Dark lux"), "{err}");

        assert_eq!(format_als_lux(10.0), "10");
        assert_eq!(format_als_lux(1000.0), "1000");
        assert_eq!(format_als_lux(10.25), "10.25");
        assert_eq!(format_als_lux(f32::NAN), "0");

        assert_eq!(AlsEndpointField::DarkLux.label(), "Dark lux");
        assert_eq!(AlsEndpointField::MinPercent.label(), "Min brightness %");
    }

    #[test]
    fn als_controls_visible_only_when_sensor_available() {
        assert!(!als_controls_visible(None));
        let m1 = mk_monitor("M1", false, false, true, false);
        let mut status = mk_status(vec![m1], false);
        assert!(!als_controls_visible(Some(&status)));

        status.als = Some(lumos_core::ipc::AlsStatus {
            sensor_available: true,
            ..Default::default()
        });
        assert!(als_controls_visible(Some(&status)));

        status.als.as_mut().unwrap().sensor_available = false;
        assert!(!als_controls_visible(Some(&status)));
    }

    #[test]
    fn als_draft_seeds_from_config_and_preserves_hidden_values() {
        let cfg = MonitorConfig {
            friendly_name: "Primary".to_owned(),
            als_enabled: true,
            als_dark_lux: 25.0,
            als_bright_lux: 750.0,
            als_min_brightness_percent: 15,
            als_max_brightness_percent: 85,
            ..MonitorConfig::default()
        };
        let draft = MonitorCalibrationDraft::from_config(Some(&cfg));
        assert!(draft.als_enabled);
        assert_eq!(draft.als_dark_lux, 25.0);
        assert_eq!(draft.als_bright_lux, 750.0);
        assert_eq!(draft.als_min_brightness_percent, 15);
        assert_eq!(draft.als_max_brightness_percent, 85);

        // Invalid stored values fall back to defaults, ordered.
        let bad = MonitorConfig {
            als_dark_lux: -3.0,
            als_bright_lux: f32::NAN,
            als_min_brightness_percent: 90,
            als_max_brightness_percent: 20,
            ..MonitorConfig::default()
        };
        let draft = MonitorCalibrationDraft::from_config(Some(&bad));
        assert_eq!(draft.als_dark_lux, lumos_core::als::DEFAULT_ALS_DARK_LUX);
        assert_eq!(
            draft.als_bright_lux,
            lumos_core::als::DEFAULT_ALS_BRIGHT_LUX
        );
        assert_eq!(draft.als_min_brightness_percent, 20);
        assert_eq!(draft.als_max_brightness_percent, 90);

        // bright below dark is nudged apart on seeding, never invalid.
        let inverted = MonitorConfig {
            als_dark_lux: 500.0,
            als_bright_lux: 100.0,
            ..MonitorConfig::default()
        };
        let draft = MonitorCalibrationDraft::from_config(Some(&inverted));
        assert!(draft.als_bright_lux > draft.als_dark_lux);

        // No config: defaults, disabled.
        let draft = MonitorCalibrationDraft::from_config(None);
        assert!(!draft.als_enabled);
        assert_eq!(draft.als_dark_lux, lumos_core::als::DEFAULT_ALS_DARK_LUX);
    }

    #[test]
    fn als_draft_sync_respects_guards_and_snapshot() {
        let now = Instant::now();
        let cfg = MonitorConfig {
            friendly_name: "Primary".to_owned(),
            als_enabled: true,
            als_dark_lux: 25.0,
            als_bright_lux: 750.0,
            als_min_brightness_percent: 15,
            als_max_brightness_percent: 85,
            ..MonitorConfig::default()
        };
        let mut draft = MonitorCalibrationDraft::from_config(None);
        draft.als_dark_lux = 42.0;
        draft.als_dark_guard.on_change(now);
        let prev = AlsDraftSnapshot::from_draft(&draft);
        assert!(!prev.als_enabled);
        assert_eq!(prev.dark_lux, 42.0);

        // Guarded dark lux keeps the in-flight edit; the rest syncs.
        let synced = draft.sync_from_config(Some(&cfg), now);
        assert!(synced);
        assert_eq!(draft.als_dark_lux, 42.0);
        assert!(draft.als_enabled);
        assert_eq!(draft.als_bright_lux, 750.0);
        assert_eq!(draft.als_min_brightness_percent, 15);
        assert_eq!(draft.als_max_brightness_percent, 85);

        // reset_guards releases the suppression; next sync converges.
        draft.reset_guards();
        let later = now + Duration::from_millis(600);
        draft.sync_from_config(Some(&cfg), later);
        assert_eq!(draft.als_dark_lux, 25.0);
    }
}
