//! Pure deterministic view-model logic and formatting helpers for `lumos-ui`.

use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use lumos_core::color_backend::{ColorBackendFacts, select_color_backend};
use lumos_core::config::{
    AlsMode, AppRule, AppRuleAction, BackendOverride, CustomTintConfig, DashboardWindowBounds,
    LumosConfig, MonitorConfig, ScheduleMode, canonical_builtin_profile_name,
};
use lumos_core::ipc::{
    ColorBackendKind, DaemonStatus, MonitorBounds, MonitorColorMode, MonitorStatus,
    SetOverrideParams,
};
use lumos_core::schedule::{NextSolarEvent, SolarEventKind, SolarPhase};
use lumos_core::state::OverrideSource;
use lumos_win32::ui_instance::UiWakeTarget;
use serde_json::Value;

pub use lumos_core::config_intent::{
    build_app_rules_patch, build_autostart_patch, build_coordinates_patch,
    build_manual_times_patch, build_monitor_sync_patch, build_pause_on_fullscreen_patch,
    build_schedule_mode_patch, remove_app_rule, upsert_app_rule,
};
pub use lumos_core::coordinates::{
    CoordinateKind, CoordinateParseError, build_map_search_url,
    parse_latitude as parse_latitude_field, parse_longitude as parse_longitude_field,
};
pub const MIN_KELVIN: u16 = 1000;
pub const MAX_KELVIN: u16 = 10000;
pub const HARDWARE_DEBOUNCE_MS: u64 = lumos_core::state::EEPROM_SLIDER_DEBOUNCE_MS_FLOOR;

/// Quick-chip durations (minutes) for Dashboard timed profile activation (#58).
pub const TIMED_PROFILE_QUICK_MINUTES: [u32; 3] = [30, 60, 150];

/// Parses/validates a custom timed-profile duration in minutes (#58), using
/// the core bounds so UI, CLI, and IPC agree.
pub fn parse_timed_minutes(raw: &str) -> Result<u32, String> {
    let trimmed = raw.trim();
    let minutes: u32 = trimmed
        .parse()
        .map_err(|_| format!("Enter whole minutes (digits only): '{trimmed}'"))?;
    if !(lumos_core::state::TIMED_PROFILE_MIN_MINUTES
        ..=lumos_core::state::TIMED_PROFILE_MAX_MINUTES)
        .contains(&minutes)
    {
        return Err(format!(
            "Minutes must be within {}..={}",
            lumos_core::state::TIMED_PROFILE_MIN_MINUTES,
            lumos_core::state::TIMED_PROFILE_MAX_MINUTES
        ));
    }
    Ok(minutes)
}

/// Flyout/Dashboard countdown label while a timed profile is active (#58):
/// `"<Name> timed • 1h 30m left"`. Keyed on the status fields (not the
/// resolved source) so the countdown survives Pause/App-Rule masking.
#[must_use]
pub fn timed_profile_label(status: &DaemonStatus) -> Option<String> {
    let secs = status.timed_profile_remaining_secs?;
    let who = status
        .timed_profile_name
        .as_deref()
        .filter(|n| !n.trim().is_empty())
        .map_or_else(
            || "Timed profile".to_owned(),
            |n| format!("{} timed", format_profile_display_name(n)),
        );
    Some(format!("{who} • {} left", format_short_duration(secs)))
}
/// Flyout read-only ALS lux chip label (#87, ADR-0008: no Flyout
/// motion changes). Shown only when the daemon reports a sensor and
/// the mode is not `off`; prefers the smoothed estimate and falls
/// back to the newest raw reading. `None` before the first sample.
#[must_use]
pub fn als_flyout_chip_label(status: &DaemonStatus) -> Option<String> {
    let als = status.als.as_ref()?;
    if !als.sensor_available || als.mode == AlsMode::Off {
        return None;
    }
    let lux = als.smoothed_lux.or(als.raw_lux)?;
    if !lux.is_finite() {
        return None;
    }
    Some(format!("{lux:.0} lux"))
}

/// Dashboard Smart Lighting card summary (#92): master state plus the
/// target count. Secret-free by construction — status carries none.
#[must_use]
pub fn smart_lighting_summary_line(status: &lumos_core::ipc::SmartLightingStatus) -> String {
    let count = status.targets.len();
    let noun = if count == 1 { "target" } else { "targets" };
    if status.enabled {
        format!("Smart lighting on · {count} {noun}")
    } else {
        format!("Smart lighting off · {count} {noun}")
    }
}

/// One-line per-target status for the Smart Lighting card (#92):
/// enabled state, last successful send, last error, and any active
/// manual-change back-off (reason + expiry). Status carries no secrets.
#[must_use]
pub fn smart_target_status_line(target: &lumos_core::ipc::SmartTargetStatus) -> String {
    let state = if target.enabled {
        "enabled"
    } else {
        "disabled"
    };
    let mut parts = vec![format!("{} ({}, {state})", target.name, target.kind)];
    if let Some(sent) = &target.last_send_at {
        parts.push(format!("last send {sent}"));
    }
    if let Some(err) = &target.last_error {
        parts.push(format!("error: {err}"));
    }
    match (&target.backed_off_reason, &target.backed_off_until) {
        (Some(reason), Some(until)) => {
            parts.push(format!("backed off: {reason} until {until}"));
        }
        (None, Some(until)) => parts.push(format!("backed off until {until}")),
        (Some(reason), None) => parts.push(format!("backed off: {reason}")),
        (None, None) => {}
    }
    parts.join(" · ")
}

/// Validates a Hue pairing draft (#92): trimmed non-empty target name and
/// a local Bridge host (the daemon re-validates and rejects non-local
/// destinations; surfacing it here explains the failure before the
/// link-button window opens).
pub fn validate_hue_pair_draft(target: &str, host: &str) -> Result<(String, String), String> {
    let target = target.trim().to_owned();
    let host = host.trim().to_owned();
    if target.is_empty() {
        return Err("Enter a name for the Hue Bridge target".to_owned());
    }
    if host.is_empty() {
        return Err("Enter the Bridge address (local IP or LAN hostname)".to_owned());
    }
    if !lumos_core::smart_lighting::is_local_endpoint_host(&host) {
        return Err(format!(
            "Bridge address '{host}' must be a local destination (private/loopback/link-local IP or LAN hostname)"
        ));
    }
    Ok((target, host))
}

/// Builds the Hue inclusion-selection draft (#92): exactly the selected
/// ids that the Bridge actually reports, in Bridge order, preserving any
/// existing per-light options (enable/dusk-to-dawn/recalibration) and
/// defaulting newly included lights. Unselected lights are dropped —
/// the config list is the positive inclusion list.
#[must_use]
pub fn merge_hue_light_selection(
    available: &[lumos_core::ipc::HueLightStatus],
    existing: &[lumos_core::smart_lighting::SmartLightConfig],
    selected_ids: &std::collections::BTreeSet<String>,
) -> Vec<lumos_core::smart_lighting::SmartLightConfig> {
    available
        .iter()
        .filter(|light| selected_ids.contains(&light.id))
        .map(|light| {
            existing
                .iter()
                .find(|entry| entry.id == light.id)
                .cloned()
                .unwrap_or_else(|| lumos_core::smart_lighting::SmartLightConfig {
                    id: light.id.clone(),
                    ..Default::default()
                })
        })
        .collect()
}

/// Parses one brightness recalibration endpoint field (#92): trims,
/// requires a whole percent in `0..=100`, labelled errors.
pub fn parse_smart_percent(label: &str, raw: &str) -> Result<u8, String> {
    let trimmed = raw.trim();
    let value: u32 = trimmed
        .parse()
        .map_err(|_| format!("{label} must be a whole number"))?;
    if value > 100 {
        return Err(format!("{label} must be between 0 and 100"));
    }
    Ok(value as u8)
}

/// Masked-secret label shared by the Dashboard card and CLI human
/// output (#92): configured secrets render redacted, never their value.
#[must_use]
pub const fn smart_secret_label(configured: bool) -> &'static str {
    if configured { "<redacted>" } else { "<none>" }
}

pub const HARDWARE_SYNC_SUPPRESS_MS: u64 = 650;
pub const SLIDER_SYNC_SUPPRESS_MS: u64 = 450;

/// Collapses a Phase 4 motion duration to instant (`0 ms`) when Reduced
/// Motion is on, otherwise returns the base duration unchanged (ADR-0008).
/// The flag comes from the Windows client-area animation setting, read once
/// at UI startup; there is no Lumos config toggle for it.
#[must_use]
pub fn effective_motion_duration(reduced_motion: bool, base: Duration) -> Duration {
    if reduced_motion { Duration::ZERO } else { base }
}

/// Dashboard tab-switch crossfade duration: ~120 ms, opacity-only, keyed by
/// the active tab in the render layer so rapid switching retargets instead
/// of queueing (ADR-0008, #23). Collapses to instant under Reduced Motion.
#[must_use]
pub fn dashboard_tab_crossfade_duration(reduced_motion: bool) -> Duration {
    effective_motion_duration(reduced_motion, Duration::from_millis(120))
}

/// Dashboard window-open fade-in duration: ~150 ms, opacity-only on the
/// root view at window creation (ADR-0008, #23). Collapses to instant
/// under Reduced Motion.
#[must_use]
pub fn dashboard_window_fade_in_duration(reduced_motion: bool) -> Duration {
    effective_motion_duration(reduced_motion, Duration::from_millis(150))
}

/// Resolves saved Dashboard bounds (#80) against the currently connected
/// display rects (virtual-desktop coordinates; degenerate rects are
/// skipped). Returns `None` — the caller falls back to centred placement —
/// when nothing is saved or the bounds intersect no display at all (e.g.
/// the monitor they were saved on is gone). Fully-visible bounds restore
/// as-is; partially-visible bounds clamp into the display they overlap
/// most (origin pulled inside, size preserved where possible, floored at
/// the Dashboard minimum size and capped at that display's size).
#[must_use]
pub fn dashboard_bounds_for_restore(
    saved: Option<DashboardWindowBounds>,
    displays: &[MonitorBounds],
) -> Option<DashboardWindowBounds> {
    let saved = saved?;
    let saved_left = i64::from(saved.x);
    let saved_top = i64::from(saved.y);
    let saved_right = saved_left + i64::from(saved.width);
    let saved_bottom = saved_top + i64::from(saved.height);

    let mut best: Option<(MonitorBounds, i64)> = None;
    for display in displays {
        if display.right <= display.left || display.bottom <= display.top {
            continue;
        }
        let overlap_w = (saved_right.min(i64::from(display.right))
            - saved_left.max(i64::from(display.left)))
        .max(0);
        let overlap_h = (saved_bottom.min(i64::from(display.bottom))
            - saved_top.max(i64::from(display.top)))
        .max(0);
        let area = overlap_w * overlap_h;
        if area > 0 && best.is_none_or(|(_, best_area)| area > best_area) {
            best = Some((*display, area));
        }
    }

    let (display, _) = best?;
    let display_w = i64::from(display.right) - i64::from(display.left);
    let display_h = i64::from(display.bottom) - i64::from(display.top);
    let width = i64::from(saved.width)
        .max(i64::from(lumos_core::config::MIN_DASHBOARD_WINDOW_WIDTH))
        .min(display_w);
    let height = i64::from(saved.height)
        .max(i64::from(lumos_core::config::MIN_DASHBOARD_WINDOW_HEIGHT))
        .min(display_h);
    let x = saved_left.clamp(i64::from(display.left), i64::from(display.right) - width);
    let y = saved_top.clamp(i64::from(display.top), i64::from(display.bottom) - height);

    Some(DashboardWindowBounds {
        x: i32::try_from(x).unwrap_or(if x < 0 { i32::MIN } else { i32::MAX }),
        y: i32::try_from(y).unwrap_or(if y < 0 { i32::MIN } else { i32::MAX }),
        width: u32::try_from(width).unwrap_or(u32::MAX),
        height: u32::try_from(height).unwrap_or(u32::MAX),
    })
}

/// Pixel tolerance for "the user actually moved the Dashboard window"
/// (#80): GPUI/DPI rounding can jitter reported bounds by a pixel, so a
/// capture only counts as a genuine move when some component differs
/// from the baseline by MORE than this threshold.
pub const DASHBOARD_BOUNDS_MOVE_THRESHOLD_PX: i32 = 1;

/// Whether `captured` differs from `baseline` beyond
/// [`DASHBOARD_BOUNDS_MOVE_THRESHOLD_PX`] on any component (#80).
#[must_use]
pub fn dashboard_bounds_moved_beyond(
    baseline: DashboardWindowBounds,
    captured: DashboardWindowBounds,
) -> bool {
    let threshold = i64::from(DASHBOARD_BOUNDS_MOVE_THRESHOLD_PX);
    (i64::from(captured.x) - i64::from(baseline.x)).abs() > threshold
        || (i64::from(captured.y) - i64::from(baseline.y)).abs() > threshold
        || captured.width.abs_diff(baseline.width) as i64 > threshold
        || captured.height.abs_diff(baseline.height) as i64 > threshold
}

/// Cold-open pending-restore decision (#80): when the Dashboard opened
/// before the first config broadcast made the saved bounds known, the
/// restored bounds apply on that first bounds-bearing config arrival —
/// but only when the user has not manually moved the centred stand-in
/// window in the meantime (a manual move always wins over a late
/// restore). Returns the bounds to restore, if any.
#[must_use]
pub fn dashboard_pending_restore_bounds(
    pending_restore: bool,
    user_moved: bool,
    saved: Option<DashboardWindowBounds>,
) -> Option<DashboardWindowBounds> {
    if pending_restore && !user_moved {
        saved
    } else {
        None
    }
}

/// Reset-suppression release decision (#80): the suppression baseline
/// armed by "Reset position" is cleared ONLY by a genuine user move —
/// bounds differing from the baseline beyond
/// [`DASHBOARD_BOUNDS_MOVE_THRESHOLD_PX`] — and only once the config is
/// known (a pre-config capture can be the auto-centred stand-in, never
/// proof of intent). Any unequal-but-within-threshold event (initial
/// placement jitter, a resize rounding pass) keeps suppression armed.
#[must_use]
pub fn dashboard_capture_clears_suppression(
    suppression_baseline: Option<DashboardWindowBounds>,
    captured: DashboardWindowBounds,
    config_known: bool,
) -> bool {
    config_known
        && suppression_baseline
            .is_some_and(|baseline| dashboard_bounds_moved_beyond(baseline, captured))
}

/// Selected target in the monitor pill bar.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum TargetSelection {
    #[default]
    All,
    Monitor(String),
}

impl TargetSelection {
    /// Ensures a selected monitor ID still exists after a topology update; falls back to `All`.
    #[must_use]
    pub fn reconcile(&self, monitors: &[MonitorStatus]) -> Self {
        match self {
            Self::All => Self::All,
            Self::Monitor(id) if monitors.iter().any(|m| &m.id == id) => Self::Monitor(id.clone()),
            Self::Monitor(_) => Self::All,
        }
    }

    #[must_use]
    pub fn monitor_id(&self) -> Option<&str> {
        match self {
            Self::All => None,
            Self::Monitor(id) => Some(id.as_str()),
        }
    }

    /// Like [`Self::reconcile`], but against the visible (non-hidden) list:
    /// a selected monitor that becomes hidden falls back to `All` (#49).
    #[must_use]
    pub fn reconcile_visible(&self, visible: &[&MonitorStatus]) -> Self {
        match self {
            Self::All => Self::All,
            Self::Monitor(id) if visible.iter().any(|m| &m.id == id) => Self::Monitor(id.clone()),
            Self::Monitor(_) => Self::All,
        }
    }
}

/// Whether the config blocks DDC/CI for this monitor (#49).
#[must_use]
pub fn monitor_block_ddcci(config: Option<&LumosConfig>, monitor_id: &str) -> bool {
    config.is_some_and(|c| c.monitor_block_ddcci(monitor_id))
}

/// Whether this monitor is hidden from Flyout/Dashboard lists (#49).
/// The daemon mirrors the config flag into `MonitorStatus::hidden`; either
/// source hiding it is honored so stale statuses still filter correctly.
#[must_use]
pub fn is_monitor_hidden(config: Option<&LumosConfig>, monitor: &MonitorStatus) -> bool {
    monitor.hidden
        || config
            .and_then(|c| c.monitors.get(&monitor.id))
            .is_some_and(|m| m.hidden)
}

/// Monitors shown in Flyout/Dashboard lists: hidden monitors excluded,
/// ordered by physical arrangement (virtual-desktop left, then top) with
/// stable discovery-order fallback when positions are equal/unknown (#49).
#[must_use]
pub fn visible_monitors<'a>(
    status: &'a DaemonStatus,
    config: Option<&LumosConfig>,
) -> Vec<&'a MonitorStatus> {
    let mut visible: Vec<&MonitorStatus> = status
        .monitors
        .iter()
        .filter(|m| !is_monitor_hidden(config, m))
        .collect();
    visible.sort_by(|a, b| {
        a.bounds
            .left
            .cmp(&b.bounds.left)
            .then_with(|| a.bounds.top.cmp(&b.bounds.top))
    });
    visible
}

/// Hidden monitors (for the Displays-tab management section that allows
/// unhiding; they never appear in the main Flyout/Dashboard lists).
#[must_use]
pub fn hidden_monitors<'a>(
    status: &'a DaemonStatus,
    config: Option<&LumosConfig>,
) -> Vec<&'a MonitorStatus> {
    status
        .monitors
        .iter()
        .filter(|m| is_monitor_hidden(config, m))
        .collect()
}

/// Display-name precedence (#49): user rename (config `display_name`) >
/// live friendly name (status) > saved config `friendly_name` > Monitor ID.
#[must_use]
pub fn monitor_display_name_for(monitor: &MonitorStatus, config: Option<&LumosConfig>) -> String {
    match config.and_then(|c| c.monitors.get(&monitor.id)) {
        Some(mc) => mc.effective_display_name(&monitor.friendly_name, &monitor.id),
        None => {
            MonitorConfig::default().effective_display_name(&monitor.friendly_name, &monitor.id)
        }
    }
}

/// Hardware or software dimming channel for the brightness slider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrightnessMethod {
    DdcCi,
    Wmi,
    Software,
}

impl BrightnessMethod {
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::DdcCi => "DDC/CI",
            Self::Wmi => "WMI",
            Self::Software => "Software",
        }
    }

    #[must_use]
    pub fn is_hardware(self) -> bool {
        matches!(self, Self::DdcCi | Self::Wmi)
    }
}

/// Computed slider state for the currently selected monitor(s).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrightnessControlState {
    pub method: BrightnessMethod,
    pub value: u8,
    pub enabled: bool,
    pub hint: Option<&'static str>,
}

/// Converts a backend (mapped) hardware percent from `MonitorStatus`
/// back to slider input space (#68) using the Monitor's configured
/// output mapping; identity when unconfigured.
fn input_space_percent(config: Option<&LumosConfig>, monitor_id: &str, output: u8) -> u8 {
    config
        .and_then(|c| c.monitors.get(monitor_id))
        .map_or(output, |c| c.hw_output_mapping().inverse_percent(output))
}

/// Whole wheel notches for a line-based scroll delta (#79): vertical
/// (`delta_y`) wins, horizontal (`delta_x`) is the fallback for tilt
/// wheels, and fractional deltas round to the nearest notch. Non-finite
/// components never step.
#[must_use]
pub fn wheel_notches(delta_y: f32, delta_x: f32) -> i32 {
    let primary = if delta_y != 0.0 { delta_y } else { delta_x };
    if !primary.is_finite() {
        return 0;
    }
    primary.round() as i32
}

/// Slider-value delta for `notches` wheel notches over a slider with the
/// given step grid (#79). Stepped sliders move one `step` per notch — the
/// same increment an arrow key produces, so a 0..=100 brightness slider
/// (step 1) moves exactly 1% per notch. Continuous sliders (no positive
/// finite step) move range/100 per notch, mirroring the upstream
/// accessibility step.
#[must_use]
pub fn wheel_step_delta(notches: i32, step: f32, min: f32, max: f32) -> f32 {
    let per_notch = if step > 0.0 && step.is_finite() {
        step
    } else if max > min && (max - min).is_finite() {
        (max - min) / 100.0
    } else {
        return 0.0;
    };
    notches.clamp(-100, 100) as f32 * per_notch
}

/// Trackpad pixel distance that accumulates to one wheel notch (#79):
/// precise `ScrollDelta::Pixels` events carry no notch unit, so the
/// slider wrapper accumulates them at ~120px per step instead of
/// stepping on every event.
pub const WHEEL_PIXELS_PER_NOTCH: f32 = 120.0;

/// Stateful accumulator converting precise trackpad pixel deltas into
/// whole wheel notches (#79). Sub-notch deltas carry over between
/// events; a direction flip discards the opposite-sign remainder
/// instead of letting stale travel cancel the new gesture. Vertical
/// (`delta_y`) wins over horizontal (`delta_x`), mirroring
/// [`wheel_notches`]; non-finite components never step and never poison
/// the remainder.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct WheelPixelAccumulator {
    remainder_px: f32,
}

impl WheelPixelAccumulator {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Signed sub-notch pixel remainder carried into the next event.
    #[must_use]
    pub fn remainder_px(&self) -> f32 {
        self.remainder_px
    }

    /// Folds one precise-scroll event into the accumulator and returns
    /// the whole notches earned by it (truncation toward zero).
    pub fn push(&mut self, delta_y_px: f32, delta_x_px: f32) -> i32 {
        let primary = if delta_y_px != 0.0 {
            delta_y_px
        } else {
            delta_x_px
        };
        if !primary.is_finite() || primary == 0.0 {
            return 0;
        }
        if self.remainder_px != 0.0 && primary.signum() != self.remainder_px.signum() {
            self.remainder_px = primary;
        } else {
            self.remainder_px += primary;
        }
        let notches = (self.remainder_px / WHEEL_PIXELS_PER_NOTCH).trunc() as i32;
        self.remainder_px -= notches as f32 * WHEEL_PIXELS_PER_NOTCH;
        notches
    }
}

fn sw_fraction_to_percent(frac: f32) -> u8 {
    if !frac.is_finite() {
        return 100;
    }
    (frac.clamp(0.0, 1.0) * 100.0).round() as u8
}

/// Resolves the effective Kelvin value displayed for the current target.
#[must_use]
pub fn resolve_kelvin_for_target(status: &DaemonStatus, target: &TargetSelection) -> u16 {
    resolve_kelvin_for_target_with_config(status, None, target)
}

/// Resolves the effective Kelvin value displayed for the current target, preferring synced
/// monitors when viewing [`TargetSelection::All`].
#[must_use]
pub fn resolve_kelvin_for_target_with_config(
    status: &DaemonStatus,
    config: Option<&LumosConfig>,
    target: &TargetSelection,
) -> u16 {
    let raw = match target {
        TargetSelection::Monitor(id) => status
            .monitors
            .iter()
            .find(|m| &m.id == id)
            .map(|m| m.current_kelvin)
            .unwrap_or(6500),
        TargetSelection::All => {
            let synced: Vec<&MonitorStatus> = status
                .monitors
                .iter()
                .filter(|m| monitor_syncs_with_master(config, &m.id))
                .collect();
            let pool: Vec<&MonitorStatus> = if synced.is_empty() {
                status.monitors.iter().collect()
            } else {
                synced
            };
            pool.iter()
                .copied()
                .find(|m| m.is_primary)
                .or_else(|| pool.first().copied())
                .map(|m| m.current_kelvin)
                .unwrap_or(6500)
        }
    };
    raw.clamp(u32::from(MIN_KELVIN), u32::from(MAX_KELVIN)) as u16
}

fn monitor_syncs_with_master(config: Option<&LumosConfig>, monitor_id: &str) -> bool {
    config
        .and_then(|c| c.monitors.get(monitor_id))
        .is_none_or(|m| m.sync_with_master)
}

/// Returns `true` when every connected monitor has `sync_with_master = false`.
#[must_use]
pub fn all_monitors_unsynced(status: &DaemonStatus, config: Option<&LumosConfig>) -> bool {
    !status.monitors.is_empty()
        && status
            .monitors
            .iter()
            .all(|m| !monitor_syncs_with_master(config, &m.id))
}

/// Computed slider state for Color Temperature on the currently selected monitor(s).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColorTempControlState {
    pub enabled: bool,
    pub backend_label: &'static str,
    pub show_gdi_clamp_warning: bool,
    pub hint: Option<&'static str>,
}

fn monitor_backend_override(config: Option<&LumosConfig>, monitor_id: &str) -> BackendOverride {
    config
        .and_then(|c| c.monitors.get(monitor_id))
        .map_or(BackendOverride::Auto, |m| m.backend_override)
}

/// The lumos-core Color Backend decision for this Monitor, from the same
/// facts the coordinator uses. `mhc2_available` is the installed-bank flag
/// the UI can see; custom-profile availability stays daemon-side.
fn monitor_color_backend(
    status: &DaemonStatus,
    config: Option<&LumosConfig>,
    monitor: &MonitorStatus,
) -> ColorBackendKind {
    select_color_backend(ColorBackendFacts {
        hdr_active: monitor.hdr_active,
        acm_active: monitor.acm_active,
        backend_override: monitor_backend_override(config, &monitor.id),
        mhc2_available: status.hdr_profiles_installed,
        monitor_disabled: monitor.override_source == OverrideSource::MonitorDisabled
            || monitor.active_backend == ColorBackendKind::Disabled,
    })
}

fn is_monitor_color_disabled(
    status: &DaemonStatus,
    config: Option<&LumosConfig>,
    monitor: &MonitorStatus,
) -> bool {
    monitor_color_backend(status, config, monitor) == ColorBackendKind::Disabled
}

fn monitor_allows_mhc2_software_dimming(
    status: &DaemonStatus,
    config: Option<&LumosConfig>,
    monitor: &MonitorStatus,
) -> bool {
    matches!(
        monitor_color_backend(status, config, monitor),
        ColorBackendKind::Gdi | ColorBackendKind::Mhc2
    )
}

fn resolve_monitor_color_temp(
    status: &DaemonStatus,
    config: Option<&LumosConfig>,
    monitor: &MonitorStatus,
) -> ColorTempControlState {
    let override_mode = monitor_backend_override(config, &monitor.id);
    match monitor_color_backend(status, config, monitor) {
        ColorBackendKind::Disabled => ColorTempControlState {
            enabled: false,
            backend_label: "Disabled",
            show_gdi_clamp_warning: false,
            hint: Some("Color Backend disabled for this display."),
        },
        ColorBackendKind::Mhc2 => ColorTempControlState {
            enabled: true,
            backend_label: "MHC2",
            show_gdi_clamp_warning: false,
            hint: None,
        },
        ColorBackendKind::Gdi => ColorTempControlState {
            enabled: true,
            backend_label: "GDI",
            show_gdi_clamp_warning: true,
            hint: None,
        },
        kind @ (ColorBackendKind::SkippedHdr | ColorBackendKind::SkippedAcm) => {
            ColorTempControlState {
                enabled: false,
                backend_label: kind.label(),
                show_gdi_clamp_warning: false,
                hint: Some(if override_mode == BackendOverride::Gdi {
                    "HDR/ACM active: GDI override cannot apply ramps."
                } else {
                    "HDR/ACM active: install MHC2 profiles to adjust color temperature."
                }),
            }
        }
        ColorBackendKind::None => ColorTempControlState {
            enabled: false,
            backend_label: "None",
            show_gdi_clamp_warning: false,
            hint: Some("MHC2 selected: install MHC2 profiles to adjust color temperature."),
        },
    }
}
/// Resolves Color Temperature slider interactivity, active Color Backend badge, and hints.
#[must_use]
pub fn resolve_color_temp_control(
    status: &DaemonStatus,
    config: Option<&LumosConfig>,
    target: &TargetSelection,
) -> ColorTempControlState {
    match target {
        TargetSelection::Monitor(id) => {
            if let Some(m) = status.monitors.iter().find(|m| &m.id == id) {
                resolve_monitor_color_temp(status, config, m)
            } else {
                ColorTempControlState {
                    enabled: false,
                    backend_label: "None",
                    show_gdi_clamp_warning: false,
                    hint: Some("Monitor disconnected."),
                }
            }
        }
        TargetSelection::All => {
            let candidates: Vec<&MonitorStatus> = status
                .monitors
                .iter()
                .filter(|m| monitor_syncs_with_master(config, &m.id))
                .collect();
            let pool: Vec<&MonitorStatus> = if candidates.is_empty() {
                status.monitors.iter().collect()
            } else {
                candidates
            };
            if pool.is_empty() {
                return ColorTempControlState {
                    enabled: false,
                    backend_label: "None",
                    show_gdi_clamp_warning: false,
                    hint: None,
                };
            }
            let states: Vec<(bool, ColorTempControlState)> = pool
                .iter()
                .map(|m| (m.is_primary, resolve_monitor_color_temp(status, config, m)))
                .collect();
            let enabled = states.iter().any(|(_, s)| s.enabled);
            let show_gdi_clamp_warning = states
                .iter()
                .any(|(_, s)| s.enabled && s.show_gdi_clamp_warning);

            let first_label = states[0].1.backend_label;
            let all_same = states.iter().all(|(_, s)| s.backend_label == first_label);
            let has_gdi = states.iter().any(|(_, s)| s.backend_label == "GDI");
            let has_mhc2 = states.iter().any(|(_, s)| s.backend_label == "MHC2");
            let backend_label = if all_same {
                first_label
            } else if has_gdi && has_mhc2 {
                "GDI + MHC2"
            } else {
                states
                    .iter()
                    .find(|(is_primary, _)| *is_primary)
                    .map_or(first_label, |(_, s)| s.backend_label)
            };

            let hint = if enabled {
                None
            } else {
                states.iter().find_map(|(_, s)| s.hint)
            };

            ColorTempControlState {
                enabled,
                backend_label,
                show_gdi_clamp_warning,
                hint,
            }
        }
    }
}

/// Explanation shown when Grayscale cannot apply to the selected
/// display(s) (#73): the desaturation only exists on the GDI/SDR route.
pub const GRAYSCALE_UNAVAILABLE_HINT: &str =
    "Grayscale unavailable: SDR/GDI displays only (HDR/ACM keeps colour).";

/// Flyout Grayscale toggle state (#73): live checked flag plus route-based
/// availability for the current target selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrayscaleControlState {
    pub checked: bool,
    pub enabled: bool,
    pub hint: Option<&'static str>,
}

/// Resolves the Flyout Grayscale toggle: `checked` mirrors the daemon's
/// live `grayscale_enabled`; `enabled` requires at least one GDI-routed
/// display in scope (the selected monitor, or any synced monitor for
/// `All`), otherwise the explained unavailable hint is surfaced.
#[must_use]
pub fn resolve_grayscale_control(
    status: &DaemonStatus,
    config: Option<&LumosConfig>,
    target: &TargetSelection,
) -> GrayscaleControlState {
    let checked = status.grayscale_enabled;
    let unavailable = |hint| GrayscaleControlState {
        checked,
        enabled: false,
        hint: Some(hint),
    };
    match target {
        TargetSelection::Monitor(id) => match status.monitors.iter().find(|m| &m.id == id) {
            Some(monitor)
                if monitor_color_backend(status, config, monitor) == ColorBackendKind::Gdi =>
            {
                GrayscaleControlState {
                    checked,
                    enabled: true,
                    hint: None,
                }
            }
            Some(_) => unavailable(GRAYSCALE_UNAVAILABLE_HINT),
            None => unavailable("Monitor disconnected."),
        },
        TargetSelection::All => {
            let candidates: Vec<&MonitorStatus> = status
                .monitors
                .iter()
                .filter(|m| monitor_syncs_with_master(config, &m.id))
                .collect();
            let pool: Vec<&MonitorStatus> = if candidates.is_empty() {
                status.monitors.iter().collect()
            } else {
                candidates
            };
            if pool
                .iter()
                .any(|m| monitor_color_backend(status, config, m) == ColorBackendKind::Gdi)
            {
                GrayscaleControlState {
                    checked,
                    enabled: true,
                    hint: None,
                }
            } else if pool.is_empty() {
                GrayscaleControlState {
                    checked,
                    enabled: false,
                    hint: None,
                }
            } else {
                unavailable(GRAYSCALE_UNAVAILABLE_HINT)
            }
        }
    }
}

/// Resolves the brightness channel (`DDC/CI`, `WMI`, or `Software`) and percentage (`0..=100`).
#[must_use]
pub fn resolve_brightness_for_target(
    status: &DaemonStatus,
    config: Option<&LumosConfig>,
    target: &TargetSelection,
) -> BrightnessControlState {
    match target {
        TargetSelection::Monitor(id) => {
            if let Some(m) = status.monitors.iter().find(|m| &m.id == id) {
                resolve_monitor_brightness(status, config, m)
            } else {
                BrightnessControlState {
                    method: BrightnessMethod::Software,
                    value: 100,
                    enabled: false,
                    hint: Some("Monitor disconnected"),
                }
            }
        }
        TargetSelection::All => {
            let candidates: Vec<&MonitorStatus> = status
                .monitors
                .iter()
                .filter(|m| monitor_syncs_with_master(config, &m.id))
                .collect();
            let all_unlinked = status.monitors.len() > 1 && candidates.is_empty();
            let pool: Vec<&MonitorStatus> = if candidates.is_empty() {
                status.monitors.iter().collect()
            } else {
                candidates
            };
            let unlinked_hint = all_unlinked.then_some("Displays unlinked; adjust monitor tabs");

            if let Some(ddc) = pool
                .iter()
                .copied()
                .find(|m| m.is_primary && m.supports_ddcci && !monitor_block_ddcci(config, &m.id))
                .or_else(|| {
                    pool.iter()
                        .copied()
                        .find(|m| m.supports_ddcci && !monitor_block_ddcci(config, &m.id))
                })
            {
                BrightnessControlState {
                    method: BrightnessMethod::DdcCi,
                    value: input_space_percent(
                        config,
                        &ddc.id,
                        ddc.hardware_brightness.unwrap_or(100).min(100),
                    ),
                    enabled: true,
                    hint: unlinked_hint,
                }
            } else if let Some(wmi) = pool
                .iter()
                .copied()
                .find(|m| {
                    m.is_primary && m.supports_wmi_brightness && !monitor_block_ddcci(config, &m.id)
                })
                .or_else(|| {
                    pool.iter()
                        .copied()
                        .find(|m| m.supports_wmi_brightness && !monitor_block_ddcci(config, &m.id))
                })
            {
                BrightnessControlState {
                    method: BrightnessMethod::Wmi,
                    value: input_space_percent(
                        config,
                        &wmi.id,
                        wmi.hardware_brightness.unwrap_or(100).min(100),
                    ),
                    enabled: true,
                    hint: unlinked_hint,
                }
            } else {
                let any_blocked_advanced = pool.iter().any(|m| {
                    m.color_mode().is_advanced()
                        && !monitor_allows_mhc2_software_dimming(status, config, m)
                });
                let all_blocked = !pool.is_empty()
                    && pool
                        .iter()
                        .all(|m| !monitor_allows_mhc2_software_dimming(status, config, m));
                let primary_sw = pool
                    .iter()
                    .copied()
                    .find(|m| m.is_primary)
                    .or_else(|| pool.first().copied())
                    .map_or(100, |m| sw_fraction_to_percent(m.software_brightness));
                BrightnessControlState {
                    method: BrightnessMethod::Software,
                    value: primary_sw,
                    enabled: !all_blocked && !pool.is_empty(),
                    hint: if any_blocked_advanced {
                        Some("HDR/ACM active on display; install MHC2 profiles to dim")
                    } else if all_blocked {
                        Some("Color Backend disabled for display")
                    } else {
                        unlinked_hint
                    },
                }
            }
        }
    }
}

fn resolve_monitor_brightness(
    status: &DaemonStatus,
    config: Option<&LumosConfig>,
    monitor: &MonitorStatus,
) -> BrightnessControlState {
    let mode = monitor.color_mode();
    let mhc2_sw_allowed = monitor_allows_mhc2_software_dimming(status, config, monitor);
    // Block-DDC (#49): brightness resolves to the software channel (the
    // daemon folded the hardware target into `software_brightness`).
    let block_ddcci = monitor_block_ddcci(config, &monitor.id);
    if monitor.supports_ddcci && !block_ddcci {
        BrightnessControlState {
            method: BrightnessMethod::DdcCi,
            value: input_space_percent(
                config,
                &monitor.id,
                monitor.hardware_brightness.unwrap_or(100).min(100),
            ),
            enabled: true,
            hint: if mode.is_advanced() && !mhc2_sw_allowed {
                match mode {
                    MonitorColorMode::Hdr => Some("HDR active: hardware DDC/CI backlight only"),
                    MonitorColorMode::Acm => Some("ACM active: hardware DDC/CI backlight only"),
                    MonitorColorMode::Sdr => None,
                }
            } else {
                None
            },
        }
    } else if monitor.supports_wmi_brightness && !block_ddcci {
        BrightnessControlState {
            method: BrightnessMethod::Wmi,
            value: input_space_percent(
                config,
                &monitor.id,
                monitor.hardware_brightness.unwrap_or(100).min(100),
            ),
            enabled: true,
            hint: None,
        }
    } else if is_monitor_color_disabled(status, config, monitor) {
        BrightnessControlState {
            method: BrightnessMethod::Software,
            value: sw_fraction_to_percent(monitor.software_brightness),
            enabled: false,
            hint: Some("Color Backend disabled for this display"),
        }
    } else if !mhc2_sw_allowed {
        BrightnessControlState {
            method: BrightnessMethod::Software,
            value: sw_fraction_to_percent(monitor.software_brightness),
            enabled: false,
            hint: Some(if mode.is_advanced() {
                "HDR/ACM active without DDC/CI; install MHC2 profiles to dim"
            } else {
                "MHC2 selected without DDC/CI; install MHC2 profiles to dim"
            }),
        }
    } else {
        BrightnessControlState {
            method: BrightnessMethod::Software,
            value: sw_fraction_to_percent(monitor.software_brightness),
            enabled: true,
            hint: None,
        }
    }
}

/// Returns `true` when Windows skips GDI gamma ramps on the selected monitor(s).
#[must_use]
pub fn target_skips_gdi_gamma(status: &DaemonStatus, target: &TargetSelection) -> bool {
    match target {
        TargetSelection::Monitor(id) => status
            .monitors
            .iter()
            .find(|m| &m.id == id)
            .is_some_and(|m| m.color_mode().is_advanced()),
        TargetSelection::All => {
            !status.monitors.is_empty()
                && status.monitors.iter().all(|m| m.color_mode().is_advanced())
        }
    }
}

/// Returns `true` when any active HDR or ACM display lacks installed `MHC2` ICC profiles.
#[must_use]
pub fn should_show_hdr_setup_banner(status: &DaemonStatus) -> bool {
    !status.hdr_profiles_installed && status.monitors.iter().any(|m| m.color_mode().is_advanced())
}

/// Visual tone for the header status pill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusTone {
    ActiveWarm,
    ActiveCool,
    Paused,
    Override,
}

fn parse_pause_like_source(
    active_source: &OverrideSource,
) -> Option<(&'static str, Option<String>)> {
    match active_source {
        OverrideSource::ManualPause => Some(("manual", None)),
        OverrideSource::MonitorPause => Some(("monitor", None)),
        OverrideSource::RemoteSessionPause => Some(("remote", None)),
        OverrideSource::FullscreenPause { process_name } => {
            Some(("fullscreen", Some(process_name.clone())))
        }
        OverrideSource::AppRule {
            process_name,
            profile_name: None,
        } => Some(("app", Some(process_name.clone()))),
        _ => None,
    }
}

fn extract_app_rule_profile_parts(active_source: &OverrideSource) -> Option<(String, String)> {
    match active_source {
        OverrideSource::AppRule {
            process_name,
            profile_name: Some(profile_name),
        } => Some((process_name.clone(), profile_name.clone())),
        _ => None,
    }
}

fn extract_app_rule_profile_label(active_source: &OverrideSource) -> Option<String> {
    let (proc_name, prof_name) = extract_app_rule_profile_parts(active_source)?;
    Some(format!(
        "{} ({})",
        shorten_label(&proc_name, 12),
        shorten_label(&prof_name, 10)
    ))
}
/// Returns the foreground executable name if an [`AppRule`] is currently active.
#[must_use]
pub fn active_app_rule_process(status: &DaemonStatus) -> Option<String> {
    if let Some((proc_name, _)) = extract_app_rule_profile_parts(&status.active_source) {
        return Some(proc_name);
    }
    if let Some(("app", Some(proc_name))) = parse_pause_like_source(&status.active_source)
        && !proc_name.is_empty()
    {
        return Some(proc_name);
    }
    None
}

/// Formats a Preset Profile name into a clean display label (`"warm"` -> `"Warm"`).
#[must_use]
pub fn format_profile_display_name(name: &str) -> String {
    let trimmed = name.trim();
    match canonical_builtin_profile_name(trimmed) {
        Some("warm") => "Warm".to_owned(),
        Some("reading") => "Reading".to_owned(),
        Some("darkroom") => "Darkroom".to_owned(),
        Some("movie") => "Movie".to_owned(),
        Some("neutral") => "Neutral".to_owned(),
        Some("ember") => "Ember".to_owned(),
        Some("candle") => "Candle".to_owned(),
        Some("warm_incandescent") => "Warm Incandescent".to_owned(),
        Some("incandescent") => "Incandescent".to_owned(),
        Some("halogen") => "Halogen".to_owned(),
        Some("fluorescent") => "Fluorescent".to_owned(),
        Some("sunlight") => "Sunlight".to_owned(),
        _ => trimmed.to_owned(),
    }
}

/// Returns the active manual Preset Profile name if a `ManualProfile` tier is active.
#[must_use]
pub fn active_profile_name(status: &DaemonStatus) -> Option<String> {
    if is_status_paused(status) {
        return None;
    }
    extract_profile_name(&status.active_source)
}

fn extract_profile_name(active_source: &OverrideSource) -> Option<String> {
    match active_source {
        OverrideSource::ManualProfile { name } if !name.is_empty() => Some(name.clone()),
        _ => None,
    }
}

/// Timed-profile name from the resolved source (pill display only; the
/// countdown label keys on status fields instead — see [`timed_profile_label`]).
fn extract_timed_profile_name(active_source: &OverrideSource) -> Option<String> {
    match active_source {
        OverrideSource::TimedProfile { name } if !name.is_empty() => Some(name.clone()),
        _ => None,
    }
}
/// Returns `true` when the daemon is currently paused (manual, fullscreen, or app pause rule).
#[must_use]
pub fn is_status_paused(status: &DaemonStatus) -> bool {
    status.pause_remaining_secs.is_some()
        || parse_pause_like_source(&status.active_source).is_some()
}

/// Returns `true` when this Monitor carries its own Pause (#75): a stored
/// timed entry (even masked by a higher tier) or a resolved
/// `MonitorPause` source (the indefinite form carries no remaining).
#[must_use]
pub fn is_monitor_paused(monitor: &MonitorStatus) -> bool {
    monitor.pause_remaining_secs.is_some()
        || monitor.override_source == OverrideSource::MonitorPause
}

/// Per-monitor Pause label for Flyout/Dashboard display (#75), mirroring
/// the global pill wording next to the global remaining.
#[must_use]
pub fn monitor_pause_label(monitor: &MonitorStatus) -> Option<String> {
    if let Some(secs) = monitor.pause_remaining_secs {
        return Some(format!("Paused • {} left", format_short_duration(secs)));
    }
    if monitor.override_source == OverrideSource::MonitorPause {
        return Some("Paused • Indefinite".to_owned());
    }
    None
}

/// Returns `true` when a manual temperature/brightness offset is stored
/// in the daemon state machine (`StateMachine::has_manual_offset`, mirrored
/// into [`DaemonStatus::has_manual_offset`]), which gates the Flyout
/// reset-offset chip. Keying on stored presence — not the resolved source —
/// keeps the chip visible when Pause masks an offset stored underneath it.
#[must_use]
pub fn manual_offset_active(status: &DaemonStatus) -> bool {
    status.has_manual_offset
}

/// Formats the header status pill label and tone from daemon status.
#[must_use]
pub fn format_status_pill(status: &DaemonStatus) -> (String, StatusTone) {
    if let Some((kind, detail)) = parse_pause_like_source(&status.active_source) {
        let label = match kind {
            "remote" => "Paused • Remote Desktop".to_owned(),
            "fullscreen" => match detail.filter(|s| !s.is_empty()) {
                Some(proc_name) => {
                    format!("Paused • Fullscreen ({})", shorten_label(&proc_name, 14))
                }
                None => "Paused • Fullscreen".to_owned(),
            },
            "app" => match detail.filter(|s| !s.is_empty()) {
                Some(proc_name) => format!("App Rule • {}", shorten_label(&proc_name, 16)),
                None => "Paused • App Rule".to_owned(),
            },
            "monitor" => {
                // The paused Monitor's own remaining, not the global field.
                let remaining = status
                    .monitors
                    .iter()
                    .find(|m| m.override_source == OverrideSource::MonitorPause)
                    .and_then(|m| m.pause_remaining_secs)
                    .or(status.pause_remaining_secs);
                match remaining {
                    Some(secs) => format!("Paused • {} left", format_short_duration(secs)),
                    None => "Paused • Indefinite".to_owned(),
                }
            }
            _ => match status.pause_remaining_secs {
                Some(secs) => format!("Paused • {} left", format_short_duration(secs)),
                None => "Paused • Indefinite".to_owned(),
            },
        };
        return (label, StatusTone::Paused);
    }

    if let Some(secs) = status.pause_remaining_secs {
        return (
            format!("Paused • {} left", format_short_duration(secs)),
            StatusTone::Paused,
        );
    }

    if let Some(app_rule) = extract_app_rule_profile_label(&status.active_source) {
        return (format!("App • {app_rule}"), StatusTone::Override);
    }

    if let Some(profile) = extract_timed_profile_name(&status.active_source) {
        let title = format_profile_display_name(&profile);
        return match status.timed_profile_remaining_secs {
            Some(secs) => (
                format!("Timed • {title} • {} left", format_short_duration(secs)),
                StatusTone::Override,
            ),
            None => (format!("Timed • {title}"), StatusTone::Override),
        };
    }

    if let Some(profile) = extract_profile_name(&status.active_source) {
        let title = format_profile_display_name(&profile);
        return (format!("Manual • {title}"), StatusTone::Override);
    }

    if matches!(
        status.active_source,
        OverrideSource::ManualInteractive | OverrideSource::MonitorIndependent
    ) {
        return ("Manual Override".to_owned(), StatusTone::Override);
    }

    if status.active_source == OverrideSource::Excluded {
        return ("Excluded • Frozen".to_owned(), StatusTone::Override);
    }

    if status.active_source == OverrideSource::IdleDim {
        return ("Idle Dim".to_owned(), StatusTone::Override);
    }

    match status.solar_phase {
        SolarPhase::Day | SolarPhase::PolarDay => {
            ("Active • Daylight".to_owned(), StatusTone::ActiveCool)
        }
        SolarPhase::SunsetTransition => ("Active • Sunset Ramp".to_owned(), StatusTone::ActiveWarm),
        SolarPhase::Night | SolarPhase::PolarNight => {
            ("Active • Night".to_owned(), StatusTone::ActiveWarm)
        }
        SolarPhase::SunriseTransition => {
            ("Active • Sunrise Ramp".to_owned(), StatusTone::ActiveCool)
        }
        SolarPhase::Static => ("Active • Static".to_owned(), StatusTone::ActiveCool),
        SolarPhase::Bedtime => ("Active • Bedtime".to_owned(), StatusTone::ActiveWarm),
    }
}

/// Short human-readable solar phase name for the header subline.
#[must_use]
pub fn format_solar_phase_label(phase: SolarPhase) -> &'static str {
    match phase {
        SolarPhase::Day => "Daylight",
        SolarPhase::SunsetTransition => "Sunset Ramp",
        SolarPhase::Night => "Night",
        SolarPhase::SunriseTransition => "Sunrise Ramp",
        SolarPhase::PolarDay => "Polar Day",
        SolarPhase::PolarNight => "Polar Night",
        SolarPhase::Static => "Static",
        SolarPhase::Bedtime => "Bedtime",
    }
}

/// Formats the footer solar countdown (`Sunset in 1h 24m -> 3200K`) using an explicit timestamp.
#[must_use]
pub fn format_solar_countdown_at(
    next_event: Option<&NextSolarEvent>,
    mode: Option<ScheduleMode>,
    now: DateTime<Utc>,
) -> String {
    if matches!(mode, Some(ScheduleMode::Static)) {
        return "Static schedule active".to_owned();
    }
    let Some(event) = next_event else {
        return "No solar transition scheduled".to_owned();
    };
    let name = match event.kind {
        SolarEventKind::Sunset => "Sunset",
        SolarEventKind::Sunrise => "Sunrise",
    };
    let secs = (event.at - now).num_seconds().max(0) as u64;
    let eta = format_short_duration(secs);
    format!("{name} in {eta} -> {}K", event.target_kelvin)
}

/// Mean solar time readout for the Dashboard header (#59): `UTC + longitude * 240s`
/// (4 minutes per degree of longitude), formatted `HH:MM`. Returns `None` when
/// longitude is unknown or non-finite so the header omits the readout entirely.
#[must_use]
pub fn format_solar_time_at(now: DateTime<Utc>, longitude: Option<f64>) -> Option<String> {
    let lon = longitude?;
    if !lon.is_finite() {
        return None;
    }
    let offset_seconds = (lon * 240.0).round() as i64;
    let solar = now + chrono::Duration::seconds(offset_seconds);
    Some(solar.format("%H:%M").to_string())
}

/// Formats seconds compactly (`1h 24m`, `15m`, `<1m`).
#[must_use]
pub fn format_short_duration(secs: u64) -> String {
    if secs < 60 {
        return "<1m".to_owned();
    }
    let total_mins = secs / 60;
    let hours = total_mins / 60;
    let mins = total_mins % 60;
    if hours > 0 && mins > 0 {
        format!("{hours}h {mins}m")
    } else if hours > 0 {
        format!("{hours}h")
    } else {
        format!("{mins}m")
    }
}

fn shorten_label(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() > max_chars && max_chars > 3 {
        let mut s: String = trimmed.chars().take(max_chars - 3).collect();
        s.push_str("...");
        s
    } else {
        trimmed.to_owned()
    }
}

/// Identifies which of the 4 quick-preset pills (`auto`, `warm`, `darkroom`, `neutral`) is active.
#[must_use]
pub fn active_preset_key(status: &DaemonStatus) -> Option<&'static str> {
    if let Some(profile) = active_profile_name(status) {
        return match canonical_builtin_profile_name(&profile) {
            Some("warm") => Some("warm"),
            Some("darkroom") => Some("darkroom"),
            Some("neutral") => Some("neutral"),
            _ => None,
        };
    }
    if !is_status_paused(status) && status.active_source == OverrideSource::Scheduled {
        Some("auto")
    } else {
        None
    }
}

/// Hardware brightness write emitted by [`HardwareDebounceTracker`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingHardwareDispatch {
    pub value: u8,
    pub commit_hardware: bool,
}

/// Enforces `>= 250ms` debounce during brightness drags and `commit_hardware: true` on pointer release,
/// while suppressing status-poll jitter until the daemon completes the queued DDC/CI write.
#[derive(Debug, Default)]
pub struct HardwareDebounceTracker {
    dragging: bool,
    pending_value: Option<u8>,
    pending_since: Option<Instant>,
    last_input_at: Option<Instant>,
    last_sent_at: Option<Instant>,
    last_sent_value: Option<u8>,
    last_sent_committed: bool,
    suppress_sync_until: Option<Instant>,
}

impl HardwareDebounceTracker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_dragging(&self) -> bool {
        self.dragging
    }

    /// Returns true if incoming daemon status ticks should NOT overwrite the brightness slider UI yet.
    #[must_use]
    pub fn should_suppress_external_sync(&self, now: Instant) -> bool {
        if self.dragging || self.pending_value.is_some() {
            return true;
        }
        self.suppress_sync_until.is_some_and(|until| now < until)
    }

    /// Records a slider `Change` while dragging. Does NOT dispatch immediately on first touch;
    /// `poll` flushes once `>= 250ms` debounce conditions are met.
    pub fn on_change(&mut self, value: u8, now: Instant) {
        let clamped = value.min(100);
        self.dragging = true;
        self.pending_value = Some(clamped);
        if self.pending_since.is_none() {
            self.pending_since = Some(now);
        }
        self.last_input_at = Some(now);
        self.suppress_sync_until = Some(now + Duration::from_millis(HARDWARE_SYNC_SUPPRESS_MS));
    }

    /// Checks whether a debounced preview hardware write (`commit_hardware: false`) should be sent.
    pub fn poll(&mut self, now: Instant) -> Option<PendingHardwareDispatch> {
        let value = self.pending_value?;
        let last_input = self.last_input_at?;
        let pending_since = self.pending_since.unwrap_or(last_input);
        let debounce = Duration::from_millis(HARDWARE_DEBOUNCE_MS);

        let quiet_elapsed = now.duration_since(last_input) >= debounce;
        let periodic_drag_elapsed = now.duration_since(pending_since) >= debounce
            && self
                .last_sent_at
                .is_none_or(|t| now.duration_since(t) >= debounce);

        if !(quiet_elapsed || periodic_drag_elapsed) {
            return None;
        }

        if self.last_sent_value == Some(value) {
            self.pending_value = None;
            self.pending_since = None;
            return None;
        }

        self.pending_value = None;
        self.pending_since = None;
        self.last_sent_at = Some(now);
        self.last_sent_value = Some(value);
        self.last_sent_committed = false;
        self.suppress_sync_until = Some(now + Duration::from_millis(HARDWARE_SYNC_SUPPRESS_MS));

        Some(PendingHardwareDispatch {
            value,
            commit_hardware: false,
        })
    }

    /// Records pointer release and immediately emits a committed hardware write (`commit_hardware: true`)
    /// unless the exact same value was already committed.
    pub fn on_release(&mut self, value: u8, now: Instant) -> Option<PendingHardwareDispatch> {
        let clamped = value.min(100);
        self.dragging = false;
        self.pending_value = None;
        self.pending_since = None;
        self.last_input_at = None;
        self.suppress_sync_until = Some(now + Duration::from_millis(HARDWARE_SYNC_SUPPRESS_MS));

        if self.last_sent_value == Some(clamped) && self.last_sent_committed {
            return None;
        }

        self.last_sent_at = Some(now);
        self.last_sent_value = Some(clamped);
        self.last_sent_committed = true;

        Some(PendingHardwareDispatch {
            value: clamped,
            commit_hardware: true,
        })
    }

    /// Clears pending state when switching monitor targets or resetting presets.
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

/// Prevents incoming daemon snapshots from snapping Kelvin or software brightness sliders back to
/// pre-interpolation values during drags and during the daemon's post-release ramp transition.
#[derive(Debug, Default)]
pub struct SliderSyncGuard {
    dragging: bool,
    suppress_sync_until: Option<Instant>,
}

impl SliderSyncGuard {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn on_change(&mut self, now: Instant) {
        self.dragging = true;
        self.suppress_sync_until = Some(now + Duration::from_millis(SLIDER_SYNC_SUPPRESS_MS));
    }

    pub fn on_release(&mut self, now: Instant) {
        self.dragging = false;
        self.suppress_sync_until = Some(now + Duration::from_millis(SLIDER_SYNC_SUPPRESS_MS));
    }

    #[must_use]
    pub fn should_suppress_external_sync(&self, now: Instant) -> bool {
        self.dragging || self.suppress_sync_until.is_some_and(|until| now < until)
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

/// Auto-unlink config patch needed before dispatching a per-monitor override on a synced monitor.
#[derive(Debug, Clone, PartialEq)]
pub struct MonitorUnlinkPatch {
    pub monitor_id: String,
    pub friendly_name: String,
    pub patch: Value,
}

/// Target resolution for dispatching slider overrides (`SetOverride` + optional unlink patch).
#[derive(Debug, Clone, PartialEq)]
pub struct OverrideDispatchPlan {
    pub monitor_id: Option<String>,
    pub unlink_sync_patch: Option<MonitorUnlinkPatch>,
}

/// Resolves the `monitor_id` and any needed `sync_with_master = false` config patch for a slider
/// override. On 1-monitor setups, a synced monitor tab collapses to master (`monitor_id: None`)
/// because per-monitor sync controls are hidden; on multi-monitor setups, dragging a synced monitor
/// unlinks it cleanly so Tier 4a overrides are never masked by active profiles or master overrides.
#[must_use]
pub fn resolve_override_dispatch(
    status: Option<&DaemonStatus>,
    config: Option<&LumosConfig>,
    target: &TargetSelection,
) -> OverrideDispatchPlan {
    let TargetSelection::Monitor(id) = target else {
        return OverrideDispatchPlan {
            monitor_id: None,
            unlink_sync_patch: None,
        };
    };

    let monitors_len = status.map_or(0, |s| s.monitors.len());
    let synced = monitor_syncs_with_master(config, id);

    if !synced {
        return OverrideDispatchPlan {
            monitor_id: Some(id.clone()),
            unlink_sync_patch: None,
        };
    }

    if monitors_len <= 1 {
        return OverrideDispatchPlan {
            monitor_id: None,
            unlink_sync_patch: None,
        };
    }

    let unlink_sync_patch = config.map(|cfg| {
        let friendly_name = status
            .and_then(|s| s.monitors.iter().find(|m| &m.id == id))
            .map(|m| m.friendly_name.clone())
            .or_else(|| cfg.monitors.get(id).map(|m| m.friendly_name.clone()))
            .unwrap_or_else(|| id.clone());
        let patch = build_monitor_sync_patch(cfg, id, &friendly_name, false);
        MonitorUnlinkPatch {
            monitor_id: id.clone(),
            friendly_name,
            patch,
        }
    });

    OverrideDispatchPlan {
        monitor_id: Some(id.clone()),
        unlink_sync_patch,
    }
}

/// Optimistically updates local `config.monitors[monitor_id].sync_with_master` so rapid slider
/// ticks do not spam duplicate `UpdateConfig` unlink patches before the daemon reply arrives.
pub fn apply_optimistic_monitor_sync(
    config: &mut Option<LumosConfig>,
    monitor_id: &str,
    friendly_name: &str,
    sync: bool,
) {
    let Some(cfg) = config.as_mut() else {
        return;
    };
    if let Some(existing) = cfg.monitors.get_mut(monitor_id) {
        existing.sync_with_master = sync;
    } else {
        cfg.monitors.insert(
            monitor_id.to_owned(),
            MonitorConfig {
                friendly_name: friendly_name.to_owned(),
                sync_with_master: sync,
                kelvin_offset: 0,
                brightness_offset: 0,
                backend_override: BackendOverride::Auto,
                custom_tint: CustomTintConfig::default(),
                hardware_rgb_gain: lumos_core::color_backend::RgbGainPercent::NEUTRAL,
                ..MonitorConfig::default()
            },
        );
    }
}

/// Builds a `SetOverrideParams` payload for either hardware or software brightness (`0..=100`).
#[must_use]
pub fn build_brightness_override(
    target: &TargetSelection,
    method: BrightnessMethod,
    value: u8,
    commit_hardware: bool,
) -> SetOverrideParams {
    let clamped = value.min(100);
    if method.is_hardware() {
        SetOverrideParams {
            monitor_id: target.monitor_id().map(ToOwned::to_owned),
            kelvin: None,
            sw_brightness: None,
            hw_brightness: Some(clamped),
            commit_hardware,
        }
    } else {
        let sw_frac = (f32::from(clamped.max(10)) / 100.0).clamp(0.1, 1.0);
        SetOverrideParams {
            monitor_id: target.monitor_id().map(ToOwned::to_owned),
            kelvin: None,
            sw_brightness: Some(sw_frac),
            hw_brightness: None,
            commit_hardware: false,
        }
    }
}

/// Validates and parses latitude and longitude strings.
///
/// Delegates to the pure core parser (#55): signed decimal and suffixed
/// (`41.25°N`, `120.9762°W`) forms, degree symbol tolerated.
pub fn parse_coordinates(lat_str: &str, lon_str: &str) -> Result<(f64, f64), String> {
    lumos_core::coordinates::parse_coordinates(lat_str, lon_str).map_err(|err| err.to_string())
}

/// Builds the browser map-search URL for a typed place query (#55).
/// The URL is handed to the OS browser via `cx.open_url`; Lumos itself
/// makes no network call for this.
#[must_use]
pub fn build_place_search_url(query: &str) -> Option<String> {
    lumos_core::coordinates::build_map_search_url(query)
}

/// Validates `HH:MM` 24-hour clock strings.
pub fn normalize_hhmm(raw: &str, label: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let Some((h_str, m_str)) = trimmed.split_once(':') else {
        return Err(format!("{label} must use HH:MM format"));
    };
    let hour: u8 = h_str
        .parse()
        .map_err(|_| format!("{label} hour must be 00-23"))?;
    let minute: u8 = m_str
        .parse()
        .map_err(|_| format!("{label} minute must be 00-59"))?;
    if hour > 23 || minute > 59 {
        return Err(format!("{label} must be 00:00-23:59"));
    }
    Ok(format!("{hour:02}:{minute:02}"))
}

/// Normalizes an executable name (`code` -> `code.exe`, trims whitespace/quotes/paths).
#[must_use]
pub fn normalize_app_exe(raw: &str) -> Option<String> {
    lumos_core::config::normalize_executable_name(raw)
}

/// Human-readable label for an [`AppRule`]'s configured action or profile name.
#[must_use]
pub fn format_rule_action_label(rule: &AppRule) -> String {
    match rule.action {
        AppRuleAction::Pause => "Pause".to_owned(),
        AppRuleAction::Profile => match rule.profile_name.as_deref() {
            Some(name) if !name.trim().is_empty() => format_profile_display_name(name),
            _ => "Neutral".to_owned(),
        },
    }
}

/// Pure state machine gating `--ui` process 15 s idle teardown across both Flyout and Dashboard windows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiLifecycleState {
    flyout_visible: bool,
    dashboard_open: bool,
    idle_generation: u64,
    tearing_down: bool,
}

impl UiLifecycleState {
    #[must_use]
    pub fn new_for_target(target: UiWakeTarget) -> Self {
        Self {
            flyout_visible: target == UiWakeTarget::Flyout,
            dashboard_open: target == UiWakeTarget::Dashboard,
            idle_generation: 0,
            tearing_down: false,
        }
    }

    /// Hidden start (`--ui --start-hidden`): no window is active until the
    /// first wake. Idle teardown is only armed by shown-then-hidden
    /// transitions, so a never-shown lifecycle cannot self-terminate.
    #[must_use]
    pub fn new_hidden() -> Self {
        Self {
            flyout_visible: false,
            dashboard_open: false,
            idle_generation: 0,
            tearing_down: false,
        }
    }

    #[must_use]
    pub fn flyout_visible(&self) -> bool {
        self.flyout_visible
    }

    #[must_use]
    pub fn dashboard_open(&self) -> bool {
        self.dashboard_open
    }

    #[must_use]
    pub fn any_window_active(&self) -> bool {
        self.flyout_visible || self.dashboard_open
    }

    #[must_use]
    pub fn tearing_down(&self) -> bool {
        self.tearing_down
    }

    pub fn on_flyout_shown(&mut self) {
        if self.tearing_down {
            return;
        }
        self.flyout_visible = true;
        self.idle_generation = self.idle_generation.wrapping_add(1);
    }

    pub fn on_dashboard_opened(&mut self) {
        if self.tearing_down {
            return;
        }
        self.dashboard_open = true;
        self.idle_generation = self.idle_generation.wrapping_add(1);
    }

    fn finish_window_close(&mut self, was_active: bool) -> Option<u64> {
        if self.tearing_down || !was_active || self.any_window_active() {
            return None;
        }
        self.idle_generation = self.idle_generation.wrapping_add(1);
        Some(self.idle_generation)
    }

    pub fn on_flyout_hidden_or_closed(&mut self) -> Option<u64> {
        let was_active = std::mem::replace(&mut self.flyout_visible, false);
        self.finish_window_close(was_active)
    }

    pub fn on_dashboard_closed(&mut self) -> Option<u64> {
        let was_active = std::mem::replace(&mut self.dashboard_open, false);
        self.finish_window_close(was_active)
    }

    #[must_use]
    pub fn should_complete_idle_teardown(&self, generation: u64) -> bool {
        !self.tearing_down && !self.any_window_active() && self.idle_generation == generation
    }

    pub fn abort_teardown_for_wake(&mut self, target: UiWakeTarget) {
        match target {
            UiWakeTarget::Flyout | UiWakeTarget::ToggleFlyout => self.on_flyout_shown(),
            UiWakeTarget::Dashboard => self.on_dashboard_opened(),
        }
    }

    pub fn begin_teardown(&mut self) {
        self.tearing_down = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn lighting_type_builtin_display_names() {
        // Lighting-type built-ins (#57) display by their lighting names,
        // not their snake_case canonical keys.
        assert_eq!(format_profile_display_name("ember"), "Ember");
        assert_eq!(format_profile_display_name("candle"), "Candle");
        assert_eq!(
            format_profile_display_name("warm_incandescent"),
            "Warm Incandescent"
        );
        assert_eq!(format_profile_display_name("Incandescent"), "Incandescent");
        assert_eq!(format_profile_display_name("halogen"), "Halogen");
        assert_eq!(format_profile_display_name("fluorescent"), "Fluorescent");
        assert_eq!(format_profile_display_name("sunlight"), "Sunlight");
        assert_eq!(format_profile_display_name("warm"), "Warm");
    }

    fn sample_monitor(id: &str, primary: bool, ddc: bool, wmi: bool, hdr: bool) -> MonitorStatus {
        MonitorStatus {
            id: id.to_owned(),
            friendly_name: format!("Display {id}"),
            is_primary: primary,
            hdr_active: hdr,
            acm_active: false,
            supports_ddcci: ddc,
            supports_wmi_brightness: wmi,
            current_kelvin: 4100,
            software_brightness: 0.88,
            hardware_brightness: if ddc || wmi { Some(64) } else { None },
            override_source: OverrideSource::Scheduled,
            active_backend: lumos_core::ipc::ColorBackendKind::None,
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

    fn sample_status(monitors: Vec<MonitorStatus>, now: DateTime<Utc>) -> DaemonStatus {
        DaemonStatus {
            version: "0.1.0".to_owned(),
            active_source: OverrideSource::Scheduled,
            solar_phase: SolarPhase::SunsetTransition,
            next_event: Some(NextSolarEvent {
                kind: SolarEventKind::Sunset,
                at: now + chrono::Duration::seconds(5040),
                target_kelvin: 3200,
            }),
            pause_remaining_secs: None,
            timed_profile_name: None,
            timed_profile_remaining_secs: None,
            extended_gamma_unlocked: false,
            hdr_profiles_installed: false,
            hotkey_errors: Default::default(),
            has_manual_offset: false,
            schedule_preview_active: false,
            grayscale_enabled: false,
            smart_lighting: lumos_core::ipc::SmartLightingStatus::default(),
            als: Default::default(),
            monitors,
        }
    }

    #[test]
    fn grayscale_control_gates_hdr_and_acm_with_explanation() {
        let now = Utc.with_ymd_and_hms(2026, 6, 15, 17, 0, 0).unwrap();
        let sdr = sample_monitor("sdr", true, true, false, false);
        let mut hdr = sample_monitor("hdr", false, true, false, true);
        hdr.acm_active = false;
        let mut acm = sample_monitor("acm", false, true, false, false);
        acm.acm_active = true;
        let mut status = sample_status(vec![sdr, hdr, acm], now);
        status.grayscale_enabled = true;

        let sdr_state =
            resolve_grayscale_control(&status, None, &TargetSelection::Monitor("sdr".to_owned()));
        assert!(sdr_state.checked && sdr_state.enabled && sdr_state.hint.is_none());

        for id in ["hdr", "acm"] {
            let state =
                resolve_grayscale_control(&status, None, &TargetSelection::Monitor(id.to_owned()));
            assert!(!state.enabled, "{id} must be unavailable");
            assert_eq!(state.hint, Some(GRAYSCALE_UNAVAILABLE_HINT));
            assert!(state.checked, "checked mirrors the live daemon flag");
        }

        // All: any GDI-routed display in scope keeps the toggle usable.
        let all_state = resolve_grayscale_control(&status, None, &TargetSelection::All);
        assert!(all_state.enabled && all_state.hint.is_none());

        // All-HDR pool: unavailable with the explanation.
        status.monitors.retain(|m| m.id == "hdr");
        let hdr_only = resolve_grayscale_control(&status, None, &TargetSelection::All);
        assert!(!hdr_only.enabled);
        assert_eq!(hdr_only.hint, Some(GRAYSCALE_UNAVAILABLE_HINT));
    }

    #[test]
    fn target_reconcile_falls_back_to_all_when_monitor_unplugged() {
        let monitors = vec![sample_monitor("m1", true, true, false, false)];
        assert_eq!(
            TargetSelection::Monitor("m1".to_owned()).reconcile(&monitors),
            TargetSelection::Monitor("m1".to_owned())
        );
        assert_eq!(
            TargetSelection::Monitor("m2".to_owned()).reconcile(&monitors),
            TargetSelection::All
        );
    }

    #[test]
    fn visible_monitors_exclude_hidden_and_sort_by_arrangement() {
        let now = Utc.with_ymd_and_hms(2026, 6, 15, 17, 0, 0).unwrap();
        let mut right = sample_monitor("right", false, true, false, false);
        right.bounds = lumos_core::ipc::MonitorBounds {
            left: 1920,
            top: 0,
            right: 3840,
            bottom: 1080,
        };
        let mut left = sample_monitor("left", true, true, false, false);
        left.bounds = lumos_core::ipc::MonitorBounds {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let mut mid = sample_monitor("mid", false, false, false, false);
        mid.bounds = lumos_core::ipc::MonitorBounds {
            left: 960,
            top: 500,
            right: 1920,
            bottom: 1500,
        };
        let mut hidden = sample_monitor("hid", false, true, false, false);
        hidden.bounds = lumos_core::ipc::MonitorBounds {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1080,
        };
        let status = sample_status(vec![right, left, mid, hidden], now);
        let mut cfg = LumosConfig::default();
        cfg.monitors.insert(
            "hid".to_owned(),
            MonitorConfig {
                hidden: true,
                ..MonitorConfig::default()
            },
        );

        let visible = visible_monitors(&status, Some(&cfg));
        let ids: Vec<&str> = visible.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["left", "mid", "right"]);
    }

    #[test]
    fn visible_monitors_fall_back_to_discovery_order_without_positions() {
        let now = Utc.with_ymd_and_hms(2026, 6, 15, 17, 0, 0).unwrap();
        let status = sample_status(
            vec![
                sample_monitor("b", false, true, false, false),
                sample_monitor("a", true, true, false, false),
                sample_monitor("c", false, false, false, false),
            ],
            now,
        );
        let visible = visible_monitors(&status, None);
        let ids: Vec<&str> = visible.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["b", "a", "c"]);
    }

    #[test]
    fn monitor_display_name_rename_wins_then_friendly_then_id() {
        let mut mon = sample_monitor("m1", true, true, false, false);
        mon.friendly_name = "Live Friendly".to_owned();
        let mut cfg = LumosConfig::default();
        cfg.monitors.insert(
            "m1".to_owned(),
            MonitorConfig {
                display_name: "Desk Left".to_owned(),
                ..MonitorConfig::default()
            },
        );
        assert_eq!(monitor_display_name_for(&mon, Some(&cfg)), "Desk Left");
        assert_eq!(monitor_display_name_for(&mon, None), "Live Friendly");

        mon.friendly_name = String::new();
        let mut cfg_saved = LumosConfig::default();
        cfg_saved.monitors.insert(
            "m1".to_owned(),
            MonitorConfig {
                friendly_name: "Saved Label".to_owned(),
                ..MonitorConfig::default()
            },
        );
        assert_eq!(
            monitor_display_name_for(&mon, Some(&cfg_saved)),
            "Saved Label"
        );
        assert_eq!(monitor_display_name_for(&mon, None), "m1");
    }

    #[test]
    fn blocked_ddcci_brightness_resolves_to_software() {
        let now = Utc.with_ymd_and_hms(2026, 6, 15, 17, 0, 0).unwrap();
        let mut mon = sample_monitor("m1", true, true, false, false);
        mon.software_brightness = 0.45;
        let status = sample_status(vec![mon], now);
        let mut cfg = LumosConfig::default();
        cfg.monitors.insert(
            "m1".to_owned(),
            MonitorConfig {
                block_ddcci: true,
                ..MonitorConfig::default()
            },
        );
        let state = resolve_brightness_for_target(
            &status,
            Some(&cfg),
            &TargetSelection::Monitor("m1".to_owned()),
        );
        assert_eq!(state.method, BrightnessMethod::Software);
        assert_eq!(state.value, 45);
    }

    #[test]
    fn hw_slider_shows_input_space_percent_under_output_mapping() {
        // Status hardware percent is backend (mapped) space (#68); the
        // slider position must be the inverse-mapped input percent so
        // drags move in mapped input space.
        let now = Utc.with_ymd_and_hms(2026, 6, 15, 17, 0, 0).unwrap();
        let mut mon = sample_monitor("m1", true, true, false, false);
        mon.hardware_brightness = Some(80);
        let status = sample_status(vec![mon], now);

        let unmapped = resolve_brightness_for_target(
            &status,
            None,
            &TargetSelection::Monitor("m1".to_owned()),
        );
        assert_eq!(unmapped.value, 80);

        let mut cfg = LumosConfig::default();
        cfg.monitors.insert(
            "m1".to_owned(),
            MonitorConfig {
                hardware_brightness_range_low: 20,
                hardware_brightness_range_high: 80,
                ..MonitorConfig::default()
            },
        );
        let mapped = resolve_brightness_for_target(
            &status,
            Some(&cfg),
            &TargetSelection::Monitor("m1".to_owned()),
        );
        assert_eq!(mapped.method, BrightnessMethod::DdcCi);
        assert_eq!(mapped.value, 100);
    }

    #[test]
    fn wheel_notches_prefers_vertical_then_horizontal_lines() {
        // One wheel notch arrives as ±1.0 lines on the dominant axis.
        assert_eq!(wheel_notches(1.0, 0.0), 1);
        assert_eq!(wheel_notches(-1.0, 0.0), -1);
        assert_eq!(wheel_notches(3.0, 0.0), 3);
        // Horizontal wheels (tilt wheel / shift-wheel) step when there is
        // no vertical component.
        assert_eq!(wheel_notches(0.0, 1.0), 1);
        assert_eq!(wheel_notches(0.0, -2.0), -2);
        // Vertical wins when both axes report.
        assert_eq!(wheel_notches(-1.0, 1.0), -1);
        assert_eq!(wheel_notches(0.0, 0.0), 0);
        // Fractional high-resolution deltas round to the nearest notch;
        // non-finite input never steps.
        assert_eq!(wheel_notches(0.6, 0.0), 1);
        assert_eq!(wheel_notches(0.4, 0.0), 0);
        assert_eq!(wheel_notches(f32::NAN, 0.0), 0);
        assert_eq!(wheel_notches(0.0, f32::INFINITY), 0);
    }

    #[test]
    fn wheel_step_delta_matches_arrow_step_and_percent_grids() {
        // Brightness sliders step 1 over 0..=100: one notch = 1%.
        assert_eq!(wheel_step_delta(1, 1.0, 0.0, 100.0), 1.0);
        assert_eq!(wheel_step_delta(-3, 1.0, 0.0, 100.0), -3.0);
        // Kelvin sliders step 50: one notch equals one arrow-key step.
        assert_eq!(wheel_step_delta(1, 50.0, 1000.0, 10000.0), 50.0);
        assert_eq!(wheel_step_delta(-1, 50.0, 1000.0, 10000.0), -50.0);
        // A continuous slider (no positive step) moves range/100 per notch,
        // mirroring the upstream accessibility step.
        assert_eq!(wheel_step_delta(2, 0.0, 0.0, 1.0), 0.02);
        assert_eq!(wheel_step_delta(0, 50.0, 1000.0, 10000.0), 0.0);
    }

    #[test]
    fn wheel_pixel_accumulator_steps_once_per_120px_not_per_event() {
        let mut acc = super::WheelPixelAccumulator::new();
        // Sub-notch trackpad deltas accumulate without stepping.
        assert_eq!(acc.push(60.0, 0.0), 0);
        assert_eq!(acc.push(59.0, 0.0), 0);
        // Reaching 120px total emits exactly one notch.
        assert_eq!(acc.push(1.0, 0.0), 1);
        assert!(acc.remainder_px().abs() < 1e-6);
        // Larger flings emit multiple notches and keep the remainder.
        assert_eq!(acc.push(250.0, 0.0), 2);
        assert!((acc.remainder_px() - 10.0).abs() < 1e-6);
        // Negative direction accumulates symmetrically (direction flip
        // discards the opposite-sign remainder instead of cancelling).
        assert_eq!(acc.push(-60.0, 0.0), 0);
        assert_eq!(acc.push(-60.0, 0.0), -1);
        assert!(acc.remainder_px().abs() < 1e-6);
        // Horizontal fallback when vertical is zero (tilt trackpad axis).
        assert_eq!(acc.push(0.0, 120.0), 1);
        // Vertical wins over horizontal when both report.
        assert_eq!(acc.push(120.0, -480.0), 1);
        // Non-finite / zero deltas never step and never poison the remainder.
        assert_eq!(acc.push(f32::NAN, 0.0), 0);
        assert_eq!(acc.push(0.0, f32::INFINITY), 0);
        assert_eq!(acc.push(0.0, 0.0), 0);
        assert!(acc.remainder_px().is_finite());
    }

    #[test]
    fn dashboard_pending_restore_applies_only_when_cold_open_unmoved_with_saved_bounds() {
        let saved_bounds = saved(100, 80, 880, 580);
        // Cold open (pending), user never moved, saved bounds arrived:
        // restore applies.
        assert_eq!(
            dashboard_pending_restore_bounds(true, false, Some(saved_bounds)),
            Some(saved_bounds)
        );
        // User manually moved the centred window before config arrived:
        // never yank it back.
        assert_eq!(
            dashboard_pending_restore_bounds(true, true, Some(saved_bounds)),
            None
        );
        // Bounds were known at open (not pending): nothing to restore.
        assert_eq!(
            dashboard_pending_restore_bounds(false, false, Some(saved_bounds)),
            None
        );
        // First config carried no saved bounds: centred stays.
        assert_eq!(dashboard_pending_restore_bounds(true, false, None), None);
    }

    #[test]
    fn dashboard_suppression_clears_only_on_genuine_move_once_config_known() {
        let baseline = saved(100, 80, 880, 580);
        // Identical capture: still suppressed.
        assert!(!dashboard_capture_clears_suppression(
            Some(baseline),
            baseline,
            true
        ));
        // 1px jitter is within threshold: still suppressed.
        assert!(!dashboard_capture_clears_suppression(
            Some(baseline),
            saved(101, 80, 880, 580),
            true
        ));
        assert!(!dashboard_capture_clears_suppression(
            Some(baseline),
            saved(100, 80, 881, 580),
            true
        ));
        // Beyond threshold with config known: genuine move clears.
        assert!(dashboard_capture_clears_suppression(
            Some(baseline),
            saved(102, 80, 880, 580),
            true
        ));
        assert!(dashboard_capture_clears_suppression(
            Some(baseline),
            saved(100, 80, 880, 582),
            true
        ));
        // Before config is known nothing clears, however large the move.
        assert!(!dashboard_capture_clears_suppression(
            Some(baseline),
            saved(900, 900, 1200, 900),
            false
        ));
        // No baseline armed: captures never "clear" anything.
        assert!(!dashboard_capture_clears_suppression(
            None,
            saved(900, 900, 1200, 900),
            true
        ));
    }

    #[test]
    fn wheel_over_mapped_hw_slider_steps_the_displayed_input_value() {
        use lumos_core::mapping::CurvePoint;

        // Range-mapped monitor: backend 80 displays as input 100 (#68);
        // one wheel notch down must land on input 99, the value the
        // existing slider draft machinery would then send (daemon maps
        // 99 back to backend 79).
        let now = Utc.with_ymd_and_hms(2026, 6, 15, 17, 0, 0).unwrap();
        let mut mon = sample_monitor("m1", true, true, false, false);
        mon.hardware_brightness = Some(80);
        let status = sample_status(vec![mon], now);
        let mut cfg = LumosConfig::default();
        cfg.monitors.insert(
            "m1".to_owned(),
            MonitorConfig {
                hardware_brightness_range_low: 20,
                hardware_brightness_range_high: 80,
                ..MonitorConfig::default()
            },
        );
        let displayed = resolve_brightness_for_target(
            &status,
            Some(&cfg),
            &TargetSelection::Monitor("m1".to_owned()),
        );
        assert_eq!(displayed.value, 100);
        let mapping = cfg.monitors["m1"].hw_output_mapping();
        assert_eq!(mapping.input_after_step(80, -1, 0), 99);
        assert_eq!(mapping.input_after_step(80, 1, 0), 100);

        // Curve-mapped monitor: backend 80 is input 50 under this curve;
        // wheeling up one notch lands on input 51.
        cfg.monitors
            .get_mut("m1")
            .unwrap()
            .hardware_brightness_curve = vec![
            CurvePoint::new(0, 0),
            CurvePoint::new(50, 80),
            CurvePoint::new(100, 100),
        ];
        let mapping = cfg.monitors["m1"].hw_output_mapping();
        assert_eq!(mapping.input_after_step(80, 1, 0), 51);
    }

    #[test]
    fn brightness_channel_selects_ddc_wmi_or_software_cleanly() {
        let now = Utc.with_ymd_and_hms(2026, 6, 15, 17, 0, 0).unwrap();
        let ddc_mon = sample_monitor("m1", true, true, false, false);
        let wmi_mon = sample_monitor("m2", false, false, true, false);
        let sw_mon = sample_monitor("m3", false, false, false, false);
        let hdr_sw_mon = sample_monitor("m4", false, false, false, true);

        let status = sample_status(vec![ddc_mon, wmi_mon, sw_mon, hdr_sw_mon], now);

        assert_eq!(
            resolve_brightness_for_target(&status, None, &TargetSelection::Monitor("m1".into()))
                .method,
            BrightnessMethod::DdcCi
        );
        assert_eq!(
            resolve_brightness_for_target(&status, None, &TargetSelection::Monitor("m2".into()))
                .method,
            BrightnessMethod::Wmi
        );
        let sw_state =
            resolve_brightness_for_target(&status, None, &TargetSelection::Monitor("m3".into()));
        assert_eq!(sw_state.method, BrightnessMethod::Software);
        assert_eq!(sw_state.value, 88);

        let hdr_state =
            resolve_brightness_for_target(&status, None, &TargetSelection::Monitor("m4".into()));
        assert_eq!(hdr_state.method, BrightnessMethod::Software);
        assert!(!hdr_state.enabled);

        let all_state = resolve_brightness_for_target(&status, None, &TargetSelection::All);
        assert_eq!(all_state.method, BrightnessMethod::DdcCi);
        assert_eq!(all_state.value, 64);
    }

    #[test]
    fn hardware_debounce_enforces_250ms_and_pointer_release_commit() {
        let mut tracker = HardwareDebounceTracker::new();
        let t0 = Instant::now();

        // Rapid drag events inside <250ms window never emit prematurely.
        tracker.on_change(50, t0);
        assert!(tracker.should_suppress_external_sync(t0));
        assert_eq!(tracker.poll(t0 + Duration::from_millis(100)), None);

        tracker.on_change(62, t0 + Duration::from_millis(120));
        assert_eq!(tracker.poll(t0 + Duration::from_millis(249)), None);

        // At >= 250ms from drag start, throttled preview write fires (`commit_hardware: false`).
        let debounced = tracker.poll(t0 + Duration::from_millis(250));
        assert_eq!(
            debounced,
            Some(PendingHardwareDispatch {
                value: 62,
                commit_hardware: false
            })
        );

        // Subsequent drag events stay throttled until another >= 250ms elapses.
        tracker.on_change(70, t0 + Duration::from_millis(320));
        assert_eq!(tracker.poll(t0 + Duration::from_millis(569)), None);
        assert_eq!(
            tracker.poll(t0 + Duration::from_millis(570)),
            Some(PendingHardwareDispatch {
                value: 70,
                commit_hardware: false
            })
        );

        // Pointer release immediately emits a committed hardware write (`commit_hardware: true`).
        let committed = tracker.on_release(72, t0 + Duration::from_millis(600));
        assert_eq!(
            committed,
            Some(PendingHardwareDispatch {
                value: 72,
                commit_hardware: true
            })
        );

        // External daemon status updates are suppressed briefly while DDC/CI finishes asynchronously.
        assert!(tracker.should_suppress_external_sync(t0 + Duration::from_millis(700)));
        assert!(!tracker.should_suppress_external_sync(t0 + Duration::from_millis(1300)));

        // Fast drag+release inside <250ms writes ONLY once on release.
        let mut quick = HardwareDebounceTracker::new();
        let q0 = Instant::now();
        quick.on_change(40, q0);
        assert_eq!(quick.poll(q0 + Duration::from_millis(80)), None);
        assert_eq!(
            quick.on_release(45, q0 + Duration::from_millis(110)),
            Some(PendingHardwareDispatch {
                value: 45,
                commit_hardware: true
            })
        );
    }

    #[test]
    fn status_pill_countdown_and_presets_format_accurately() {
        let now = Utc.with_ymd_and_hms(2026, 6, 15, 17, 0, 0).unwrap();
        let mut status = sample_status(vec![], now);
        assert_eq!(
            format_status_pill(&status),
            ("Active • Sunset Ramp".to_owned(), StatusTone::ActiveWarm)
        );
        assert_eq!(active_preset_key(&status), Some("auto"));
        assert_eq!(
            format_solar_countdown_at(status.next_event.as_ref(), Some(ScheduleMode::Solar), now),
            "Sunset in 1h 24m -> 3200K"
        );

        status.active_source = OverrideSource::ManualPause;
        status.pause_remaining_secs = Some(900);
        assert_eq!(
            format_status_pill(&status),
            ("Paused • 15m left".to_owned(), StatusTone::Paused)
        );
        assert_eq!(active_preset_key(&status), None);

        status.pause_remaining_secs = None;
        status.active_source = OverrideSource::AppRule {
            process_name: "photoshop.exe".to_owned(),
            profile_name: Some("neutral".to_owned()),
        };
        assert!(!is_status_paused(&status));
        assert_eq!(format_status_pill(&status).1, StatusTone::Override);

        status.active_source = OverrideSource::AppRule {
            process_name: "vlc.exe".to_owned(),
            profile_name: None,
        };
        assert!(is_status_paused(&status));
        assert_eq!(format_status_pill(&status).1, StatusTone::Paused);

        status.active_source = OverrideSource::ManualProfile {
            name: "darkroom".to_owned(),
        };
        assert_eq!(
            format_status_pill(&status),
            ("Manual • Darkroom".to_owned(), StatusTone::Override)
        );
        assert_eq!(active_preset_key(&status), Some("darkroom"));

        // Remote-session hold reads as paused (#77); idle dim is an
        // override-toned state of its own, not a pause.
        status.pause_remaining_secs = None;
        status.active_source = OverrideSource::RemoteSessionPause;
        assert!(is_status_paused(&status));
        assert_eq!(
            format_status_pill(&status),
            ("Paused • Remote Desktop".to_owned(), StatusTone::Paused)
        );

        status.active_source = OverrideSource::IdleDim;
        assert!(!is_status_paused(&status));
        assert_eq!(
            format_status_pill(&status),
            ("Idle Dim".to_owned(), StatusTone::Override)
        );
    }

    #[test]
    fn solar_time_readout_shifts_utc_by_longitude_and_hides_without_longitude() {
        use chrono::TimeZone;
        let now = Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0).unwrap();
        // Mean solar time = UTC + longitude * 240 s (4 min per degree).
        assert_eq!(
            format_solar_time_at(now, Some(0.0)),
            Some("12:00".to_owned())
        );
        assert_eq!(
            format_solar_time_at(now, Some(15.0)),
            Some("13:00".to_owned())
        );
        assert_eq!(
            format_solar_time_at(now, Some(-74.006)),
            Some("07:03".to_owned())
        );
        assert_eq!(
            format_solar_time_at(now, Some(180.0)),
            Some("00:00".to_owned())
        );
        assert_eq!(format_solar_time_at(now, None), None);
        assert_eq!(format_solar_time_at(now, Some(f64::NAN)), None);
    }

    #[test]
    fn timed_profile_status_and_parser_behave() {
        let now = Utc.with_ymd_and_hms(2026, 6, 15, 17, 0, 0).unwrap();
        let mut status = sample_status(vec![], now);

        // Quick chips + custom input share one parser with the core bounds.
        assert_eq!(parse_timed_minutes("30"), Ok(30));
        assert_eq!(parse_timed_minutes(" 150 "), Ok(150));
        assert!(parse_timed_minutes("0").is_err());
        assert!(parse_timed_minutes("1441").is_err());
        assert!(parse_timed_minutes("abc").is_err());
        assert!(parse_timed_minutes("").is_err());
        assert_eq!(TIMED_PROFILE_QUICK_MINUTES, [30, 60, 150]);

        // Unsuffixed timed source: pill shows remaining, chip label too.
        status.active_source = OverrideSource::TimedProfile {
            name: "movie".to_string(),
        };
        status.timed_profile_name = Some("movie".to_string());
        status.timed_profile_remaining_secs = Some(5400);
        assert_eq!(
            format_status_pill(&status),
            (
                "Timed • Movie • 1h 30m left".to_owned(),
                StatusTone::Override
            )
        );
        assert_eq!(
            timed_profile_label(&status),
            Some("Movie timed • 1h 30m left".to_owned())
        );
        assert_eq!(active_profile_name(&status), None);

        // Masked by Pause: pill stays Paused, but the countdown survives.
        status.active_source = OverrideSource::ManualPause;
        status.pause_remaining_secs = Some(300);
        assert_eq!(format_status_pill(&status).1, StatusTone::Paused);
        assert_eq!(
            timed_profile_label(&status),
            Some("Movie timed • 1h 30m left".to_owned())
        );
        status.pause_remaining_secs = None;

        // Remaining without a name (older daemon) still reads generically.
        status.timed_profile_name = None;
        assert_eq!(
            timed_profile_label(&status),
            Some("Timed profile • 1h 30m left".to_owned())
        );
        status.timed_profile_remaining_secs = None;
        assert_eq!(timed_profile_label(&status), None);
    }

    #[test]
    fn als_flyout_chip_label_gates_on_sensor_and_mode() {
        let now = Utc.with_ymd_and_hms(2026, 6, 15, 17, 0, 0).unwrap();
        let mut status = sample_status(Vec::new(), now);

        // Older daemon / no sensor / off mode: no chip.
        assert_eq!(als_flyout_chip_label(&status), None);
        status.als = Some(lumos_core::ipc::AlsStatus {
            mode: AlsMode::Display,
            sensor_available: false,
            raw_lux: Some(200.0),
            smoothed_lux: Some(190.0),
            ..Default::default()
        });
        assert_eq!(als_flyout_chip_label(&status), None);
        status.als.as_mut().unwrap().sensor_available = true;
        status.als.as_mut().unwrap().mode = AlsMode::Off;
        assert_eq!(als_flyout_chip_label(&status), None);

        // Display/Auto with a sensor: smoothed wins, raw fallback.
        status.als.as_mut().unwrap().mode = AlsMode::Display;
        assert_eq!(als_flyout_chip_label(&status), Some("190 lux".to_owned()));
        status.als.as_mut().unwrap().smoothed_lux = None;
        assert_eq!(als_flyout_chip_label(&status), Some("200 lux".to_owned()));
        status.als.as_mut().unwrap().mode = AlsMode::Auto;
        status.als.as_mut().unwrap().raw_lux = Some(212.4);
        assert_eq!(als_flyout_chip_label(&status), Some("212 lux".to_owned()));

        // No sample yet / non-finite reading: no chip, never a fake 0.
        status.als.as_mut().unwrap().raw_lux = None;
        assert_eq!(als_flyout_chip_label(&status), None);
        status.als.as_mut().unwrap().raw_lux = Some(f64::NAN);
        assert_eq!(als_flyout_chip_label(&status), None);
    }

    #[test]
    fn monitor_pause_label_and_pill_reflect_per_monitor_remaining() {
        let now = Utc.with_ymd_and_hms(2026, 6, 15, 17, 0, 0).unwrap();
        let mut mon = sample_monitor("MON_2", false, false, false, false);
        let mut status = sample_status(vec![mon.clone()], now);

        // Not paused.
        assert!(!is_monitor_paused(&mon));
        assert_eq!(monitor_pause_label(&mon), None);
        assert!(!is_status_paused(&status));

        // Timed per-monitor pause: remaining drives the label.
        mon.override_source = OverrideSource::MonitorPause;
        mon.pause_remaining_secs = Some(900);
        assert!(is_monitor_paused(&mon));
        assert_eq!(
            monitor_pause_label(&mon),
            Some("Paused • 15m left".to_owned())
        );

        // Primary-monitor per-monitor pause surfaces in the global pill
        // using the monitor's remaining, not the (null) global field.
        status.monitors[0] = mon.clone();
        status.active_source = OverrideSource::MonitorPause;
        assert!(is_status_paused(&status));
        assert_eq!(
            format_status_pill(&status),
            ("Paused • 15m left".to_owned(), StatusTone::Paused)
        );

        // Indefinite: no remaining, source alone carries the state.
        mon.pause_remaining_secs = None;
        assert!(is_monitor_paused(&mon));
        assert_eq!(
            monitor_pause_label(&mon),
            Some("Paused • Indefinite".to_owned())
        );
        status.monitors[0].pause_remaining_secs = None;
        assert_eq!(
            format_status_pill(&status),
            ("Paused • Indefinite".to_owned(), StatusTone::Paused)
        );

        // Stored timed entry masked by a higher tier still reports its
        // remaining per-monitor (mirrors the timed-profile precedent).
        mon.override_source = OverrideSource::ManualPause;
        mon.pause_remaining_secs = Some(300);
        assert!(is_monitor_paused(&mon));
        assert_eq!(
            monitor_pause_label(&mon),
            Some("Paused • 5m left".to_owned())
        );
    }

    #[test]
    fn settings_validation_and_app_rules_normalize_cleanly() {
        assert_eq!(
            parse_coordinates("14.5995", "120.9842"),
            Ok((14.5995, 120.9842))
        );
        assert!(parse_coordinates("95", "10").is_err());
        assert!(parse_coordinates("10", "181").is_err());

        assert_eq!(normalize_hhmm("6:30", "Sunrise"), Ok("06:30".to_owned()));
        assert!(normalize_hhmm("25:00", "Sunrise").is_err());

        assert_eq!(
            normalize_app_exe(r#"C:\Apps\Code"#),
            Some("code.exe".to_owned())
        );
        let rules = upsert_app_rule(&[], "Photoshop", AppRuleAction::Pause, None).expect("rule");
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].process_name, "photoshop.exe");
        let rules =
            upsert_app_rule(&rules, "PHOTOSHOP.EXE", AppRuleAction::Profile, None).expect("rule");
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].action, AppRuleAction::Profile);
        assert_eq!(rules[0].profile_name.as_deref(), Some("neutral"));
        assert!(remove_app_rule(&rules, "photoshop.exe").is_empty());
    }

    #[test]
    fn friendly_coordinate_entry_delegates_to_core_parser() {
        // Suffixed/degree forms accepted through the UI seam (#55).
        assert_eq!(
            parse_coordinates("41.25°N", "120.9762°W"),
            Ok((41.25, -120.9762))
        );
        assert_eq!(parse_latitude_field(" 33.86°S "), Ok(-33.86));
        assert_eq!(parse_longitude_field("151.21°E"), Ok(151.21));
        assert!(parse_latitude_field("95").is_err());
        assert!(parse_longitude_field("-180.5").is_err());
        assert_eq!(
            build_place_search_url("Paris"),
            Some("https://www.openstreetmap.org/search?query=Paris".to_owned())
        );
        assert_eq!(build_place_search_url("  "), None);
    }

    #[test]
    fn empty_monitors_boundaries_and_config_patches_behave_safely() {
        let now = Utc.with_ymd_and_hms(2026, 6, 15, 17, 0, 0).unwrap();
        let empty_status = sample_status(vec![], now);
        assert_eq!(
            resolve_kelvin_for_target(&empty_status, &TargetSelection::All),
            6500
        );
        let empty_b = resolve_brightness_for_target(&empty_status, None, &TargetSelection::All);
        assert!(!empty_b.enabled);

        let mut weird_mon = sample_monitor("m1", true, false, false, false);
        weird_mon.current_kelvin = 999_999;
        weird_mon.software_brightness = f32::NAN;
        let weird_status = sample_status(vec![weird_mon], now);
        assert_eq!(
            resolve_kelvin_for_target(&weird_status, &TargetSelection::Monitor("m1".into())),
            MAX_KELVIN
        );
        let weird_b = resolve_brightness_for_target(
            &weird_status,
            None,
            &TargetSelection::Monitor("m1".into()),
        );
        assert_eq!(weird_b.value, 100);

        let sw_floor =
            build_brightness_override(&TargetSelection::All, BrightnessMethod::Software, 0, false);
        assert_eq!(sw_floor.sw_brightness, Some(0.1));
        assert!(!sw_floor.commit_hardware);

        assert!(parse_coordinates("", "10").is_err());
        assert!(parse_coordinates("NaN", "10").is_err());
        assert!(parse_coordinates("10", "inf").is_err());
        assert_eq!(parse_coordinates("-90", "180"), Ok((-90.0, 180.0)));
        assert!(normalize_hhmm("", "Sunrise").is_err());
        assert!(normalize_hhmm("12:60", "Sunset").is_err());
        assert_eq!(normalize_hhmm("0:5", "Sunrise"), Ok("00:05".to_owned()));
        assert_eq!(normalize_app_exe("   \"\"  "), None);
        assert_eq!(normalize_app_exe(r"C:\Dir\"), None);

        let fs_patch = build_pause_on_fullscreen_patch(false);
        assert_eq!(fs_patch["automation"]["pause_on_fullscreen"], false);

        let mut cfg = LumosConfig::default();
        cfg.monitors.insert(
            "m1".to_owned(),
            MonitorConfig {
                friendly_name: "Primary".to_owned(),
                sync_with_master: true,
                kelvin_offset: -250,
                brightness_offset: 5,
                backend_override: BackendOverride::Auto,
                custom_tint: CustomTintConfig::default(),
                hardware_rgb_gain: lumos_core::color_backend::RgbGainPercent::NEUTRAL,
                ..MonitorConfig::default()
            },
        );
        let mon_patch = build_monitor_sync_patch(&cfg, "m1", "Primary", false);
        assert_eq!(mon_patch["monitors"]["m1"]["sync_with_master"], false);
        assert_eq!(mon_patch["monitors"]["m1"]["kelvin_offset"], -250);
    }

    #[test]
    fn slider_sync_guard_suppresses_during_drag_and_post_release_grace() {
        let t0 = Instant::now();
        let mut guard = SliderSyncGuard::new();
        assert!(!guard.should_suppress_external_sync(t0));

        guard.on_change(t0);
        assert!(guard.should_suppress_external_sync(t0));
        assert!(guard.should_suppress_external_sync(t0 + Duration::from_secs(2)));

        let release_at = t0 + Duration::from_millis(500);
        guard.on_release(release_at);
        assert!(guard.should_suppress_external_sync(release_at + Duration::from_millis(150)));
        assert!(!guard.should_suppress_external_sync(
            release_at + Duration::from_millis(SLIDER_SYNC_SUPPRESS_MS + 1)
        ));

        guard.on_change(t0);
        guard.reset();
        assert!(!guard.should_suppress_external_sync(t0));
    }

    #[test]
    fn resolve_override_dispatch_handles_single_and_multi_monitor_sync() {
        let now = Utc.with_ymd_and_hms(2026, 6, 15, 17, 0, 0).unwrap();
        let m1 = sample_monitor("m1", true, true, false, false);
        let m2 = sample_monitor("m2", false, false, false, false);
        let single_status = sample_status(vec![m1.clone()], now);
        let multi_status = sample_status(vec![m1, m2], now);
        let mut cfg = LumosConfig::default();

        // Single synced monitor collapses to master override so presets never mask it.
        let plan = resolve_override_dispatch(
            Some(&single_status),
            Some(&cfg),
            &TargetSelection::Monitor("m1".into()),
        );
        assert_eq!(plan.monitor_id, None);
        assert_eq!(plan.unlink_sync_patch, None);

        // Multi-monitor synced tab emits an unlink patch plus targeted monitor_id.
        let plan = resolve_override_dispatch(
            Some(&multi_status),
            Some(&cfg),
            &TargetSelection::Monitor("m2".into()),
        );
        assert_eq!(plan.monitor_id.as_deref(), Some("m2"));
        let unlink = plan.unlink_sync_patch.expect("unlink patch");
        assert_eq!(unlink.patch["monitors"]["m2"]["sync_with_master"], false);

        // Applying optimistic sync prevents repeated patches and enables unsynced All hint.
        let mut opt_cfg = Some(cfg.clone());
        apply_optimistic_monitor_sync(&mut opt_cfg, "m2", "Display m2", false);
        let second = resolve_override_dispatch(
            Some(&multi_status),
            opt_cfg.as_ref(),
            &TargetSelection::Monitor("m2".into()),
        );
        assert_eq!(second.monitor_id.as_deref(), Some("m2"));
        assert_eq!(second.unlink_sync_patch, None);

        // Unsyncing m1 too makes `all_monitors_unsynced` true and surfaces hint on `All`.
        apply_optimistic_monitor_sync(&mut opt_cfg, "m1", "Display m1", false);
        assert!(all_monitors_unsynced(&multi_status, opt_cfg.as_ref()));
        let all_b =
            resolve_brightness_for_target(&multi_status, opt_cfg.as_ref(), &TargetSelection::All);
        assert!(all_b.hint.is_some());

        // Partial unsync keeps `All` targeting the remaining synced monitor.
        cfg.monitors.insert(
            "m1".to_owned(),
            MonitorConfig {
                friendly_name: "Display m1".to_owned(),
                sync_with_master: false,
                kelvin_offset: 0,
                brightness_offset: 0,
                backend_override: BackendOverride::Auto,
                custom_tint: CustomTintConfig::default(),
                hardware_rgb_gain: lumos_core::color_backend::RgbGainPercent::NEUTRAL,
                ..MonitorConfig::default()
            },
        );
        let mut k_status = multi_status;
        k_status.monitors[0].current_kelvin = 6500;
        k_status.monitors[1].current_kelvin = 3200;
        assert_eq!(
            resolve_kelvin_for_target_with_config(&k_status, Some(&cfg), &TargetSelection::All),
            3200
        );
    }

    #[test]
    fn upsert_app_rule_clears_profile_when_toggled_to_pause_and_formats_labels() {
        let initial = vec![AppRule {
            process_name: "resolve.exe".to_owned(),
            action: AppRuleAction::Profile,
            profile_name: Some("darkroom".to_owned()),
        }];
        assert_eq!(format_rule_action_label(&initial[0]), "Darkroom");

        let paused =
            upsert_app_rule(&initial, "resolve.exe", AppRuleAction::Pause, None).expect("pause");
        assert_eq!(paused[0].action, AppRuleAction::Pause);
        assert_eq!(paused[0].profile_name, None);
        assert_eq!(format_rule_action_label(&paused[0]), "Pause");
    }

    #[test]
    fn hdr_setup_banner_and_color_mode_distinguish_sdr_acm_and_hdr() {
        let now = Utc.with_ymd_and_hms(2026, 6, 15, 17, 0, 0).unwrap();
        let sdr = sample_monitor("m_sdr", true, true, false, false);
        let mut acm = sample_monitor("m_acm", false, false, false, false);
        acm.acm_active = true;
        let hdr = sample_monitor("m_hdr", false, false, false, true);

        assert_eq!(sdr.color_mode(), MonitorColorMode::Sdr);
        assert_eq!(sdr.color_mode().badge(), None);
        assert_eq!(acm.color_mode(), MonitorColorMode::Acm);
        assert_eq!(acm.color_mode().badge(), Some("ACM"));
        assert_eq!(hdr.color_mode(), MonitorColorMode::Hdr);
        assert_eq!(hdr.color_mode().badge(), Some("HDR"));

        let sdr_only = sample_status(vec![sdr.clone()], now);
        assert!(!should_show_hdr_setup_banner(&sdr_only));
        assert!(!target_skips_gdi_gamma(&sdr_only, &TargetSelection::All));

        // Mixed SDR + ACM/HDR displays still require one-time MHC2 setup regardless of active tab.
        let mixed = sample_status(vec![sdr.clone(), acm.clone()], now);
        assert!(should_show_hdr_setup_banner(&mixed));
        assert!(!target_skips_gdi_gamma(
            &mixed,
            &TargetSelection::Monitor("m_sdr".into())
        ));
        assert!(target_skips_gdi_gamma(
            &mixed,
            &TargetSelection::Monitor("m_acm".into())
        ));
        assert!(
            !resolve_brightness_for_target(&mixed, None, &TargetSelection::Monitor("m_acm".into()))
                .enabled
        );

        let mut installed = mixed;
        installed.hdr_profiles_installed = true;
        assert!(!should_show_hdr_setup_banner(&installed));
    }

    #[test]
    fn multi_window_lifecycle_gates_teardown_until_all_windows_close_or_hide() {
        use lumos_win32::ui_instance::UiWakeTarget;

        // 1. Start on Flyout, open Dashboard, hide Flyout -> Dashboard keeps process alive.
        let mut state = UiLifecycleState::new_for_target(UiWakeTarget::Flyout);
        assert!(state.flyout_visible());
        assert!(!state.dashboard_open());
        assert!(state.any_window_active());

        state.on_dashboard_opened();
        assert!(state.dashboard_open());
        assert_eq!(state.on_flyout_hidden_or_closed(), None);
        assert!(state.any_window_active());

        // Closing Dashboard now leaves no active UI window and arms teardown generation.
        let gen1 = state
            .on_dashboard_closed()
            .expect("closing last window arms teardown");
        assert!(!state.any_window_active());
        assert!(state.should_complete_idle_teardown(gen1));

        // Waking Flyout cancels pending teardown generation.
        state.on_flyout_shown();
        assert!(!state.should_complete_idle_teardown(gen1));
        assert!(state.flyout_visible());

        // 2. Start on Dashboard directly, open Flyout, close Dashboard -> Flyout stays alive.
        let mut dash = UiLifecycleState::new_for_target(UiWakeTarget::Dashboard);
        assert!(!dash.flyout_visible());
        assert!(dash.dashboard_open());
        dash.on_flyout_shown();
        assert_eq!(dash.on_dashboard_closed(), None);
        assert!(dash.flyout_visible());

        let gen2 = dash
            .on_flyout_hidden_or_closed()
            .expect("hiding final flyout arms teardown");
        assert!(dash.should_complete_idle_teardown(gen2));
        // Duplicate hide does not invalidate or re-arm an active teardown generation.
        assert_eq!(dash.on_flyout_hidden_or_closed(), None);
        assert!(dash.should_complete_idle_teardown(gen2));

        // Pending wake aborts teardown for Dashboard and opens it cleanly.
        dash.abort_teardown_for_wake(UiWakeTarget::Dashboard);
        assert!(!dash.should_complete_idle_teardown(gen2));
        assert!(dash.dashboard_open());

        let gen3 = dash
            .on_dashboard_closed()
            .expect("closing dashboard arms teardown again");
        assert!(dash.should_complete_idle_teardown(gen3));
        dash.begin_teardown();
        assert!(!dash.should_complete_idle_teardown(gen3));
        assert_eq!(dash.on_flyout_hidden_or_closed(), None);

        // ToggleFlyout wake shows the Flyout and aborts pending teardown.
        let mut toggled = UiLifecycleState::new_for_target(UiWakeTarget::ToggleFlyout);
        assert!(!toggled.flyout_visible());
        toggled.abort_teardown_for_wake(UiWakeTarget::ToggleFlyout);
        assert!(toggled.flyout_visible());
    }

    #[test]
    fn manual_offset_active_tracks_stored_offset_not_resolved_source() {
        let now = Utc.with_ymd_and_hms(2026, 6, 15, 17, 0, 0).unwrap();
        let mut status = sample_status(vec![sample_monitor("m1", true, false, false, false)], now);
        assert!(!manual_offset_active(&status));

        // Resolved interactive sources no longer gate the chip by themselves.
        status.active_source = OverrideSource::ManualInteractive;
        assert!(!manual_offset_active(&status));

        // A stored offset shows the chip even when Pause masks the source.
        status.has_manual_offset = true;
        status.active_source = OverrideSource::ManualPause;
        status.monitors[0].override_source = OverrideSource::ManualPause;
        assert!(manual_offset_active(&status));

        status.active_source = OverrideSource::Scheduled;
        status.monitors[0].override_source = OverrideSource::ManualProfile {
            name: "warm".to_string(),
        };
        assert!(manual_offset_active(&status));

        status.has_manual_offset = false;
        assert!(!manual_offset_active(&status));
    }

    #[test]
    fn hidden_lifecycle_starts_inactive_and_wake_activates_window() {
        use lumos_win32::ui_instance::UiWakeTarget;

        // A `--ui --start-hidden` launch owns no window yet.
        let mut state = UiLifecycleState::new_hidden();
        assert!(!state.flyout_visible());
        assert!(!state.dashboard_open());
        assert!(!state.any_window_active());

        // Never shown: a stray hide/close must not arm idle teardown, so
        // the hidden process stays alive awaiting its first wake.
        assert_eq!(state.on_flyout_hidden_or_closed(), None);
        assert_eq!(state.on_dashboard_closed(), None);
        assert!(!state.any_window_active());

        // The next wake activates its target window normally.
        state.abort_teardown_for_wake(UiWakeTarget::Dashboard);
        assert!(state.dashboard_open());
        assert!(state.any_window_active());

        let generation = state
            .on_dashboard_closed()
            .expect("closing a shown dashboard arms teardown");
        assert!(state.should_complete_idle_teardown(generation));
    }

    #[test]
    fn flyout_sliders_unlock_for_hdr_and_acm_once_hdr_profiles_installed_and_respect_disabled() {
        let now = Utc.with_ymd_and_hms(2026, 6, 15, 17, 0, 0).unwrap();
        let mut hdr = sample_monitor("m_hdr", true, false, false, true);
        hdr.active_backend = lumos_core::ipc::ColorBackendKind::SkippedHdr;

        let mut acm = sample_monitor("m_acm", false, false, false, false);
        acm.acm_active = true;
        acm.active_backend = lumos_core::ipc::ColorBackendKind::SkippedAcm;

        let mut hdr_ddc = sample_monitor("m_hdr_ddc", false, true, false, true);
        hdr_ddc.active_backend = lumos_core::ipc::ColorBackendKind::SkippedHdr;

        // Before HDR bank install: HDR/ACM color temp and software brightness stay gated; DDC/CI stays enabled.
        let before = sample_status(vec![hdr.clone(), acm.clone(), hdr_ddc.clone()], now);
        let hdr_ct_before =
            resolve_color_temp_control(&before, None, &TargetSelection::Monitor("m_hdr".into()));
        assert!(!hdr_ct_before.enabled);
        assert_eq!(hdr_ct_before.backend_label, "Skipped (HDR)");
        assert!(
            !resolve_brightness_for_target(
                &before,
                None,
                &TargetSelection::Monitor("m_hdr".into())
            )
            .enabled
        );
        assert!(
            !resolve_brightness_for_target(
                &before,
                None,
                &TargetSelection::Monitor("m_acm".into())
            )
            .enabled
        );
        assert_eq!(
            resolve_brightness_for_target(
                &before,
                None,
                &TargetSelection::Monitor("m_hdr_ddc".into())
            )
            .method,
            BrightnessMethod::DdcCi
        );

        // After HDR bank install: HDR & ACM Color Temperature and Software Brightness unlock;
        // GDI 2700K clamp warning stays suppressed; DDC/CI priority stays intact.
        hdr.active_backend = lumos_core::ipc::ColorBackendKind::Mhc2;
        acm.active_backend = lumos_core::ipc::ColorBackendKind::Mhc2;
        hdr_ddc.active_backend = lumos_core::ipc::ColorBackendKind::Mhc2;
        let mut after = sample_status(vec![hdr, acm, hdr_ddc], now);
        after.hdr_profiles_installed = true;

        let hdr_ct_after =
            resolve_color_temp_control(&after, None, &TargetSelection::Monitor("m_hdr".into()));
        assert!(hdr_ct_after.enabled);
        assert_eq!(hdr_ct_after.backend_label, "MHC2");
        assert!(!hdr_ct_after.show_gdi_clamp_warning);

        let acm_ct_after =
            resolve_color_temp_control(&after, None, &TargetSelection::Monitor("m_acm".into()));
        assert!(acm_ct_after.enabled);
        assert_eq!(acm_ct_after.backend_label, "MHC2");

        let hdr_sw =
            resolve_brightness_for_target(&after, None, &TargetSelection::Monitor("m_hdr".into()));
        assert_eq!(hdr_sw.method, BrightnessMethod::Software);
        assert!(hdr_sw.enabled);
        let acm_sw =
            resolve_brightness_for_target(&after, None, &TargetSelection::Monitor("m_acm".into()));
        assert_eq!(acm_sw.method, BrightnessMethod::Software);
        assert!(acm_sw.enabled);
        let ddc_ctrl = resolve_brightness_for_target(
            &after,
            None,
            &TargetSelection::Monitor("m_hdr_ddc".into()),
        );
        assert_eq!(ddc_ctrl.method, BrightnessMethod::DdcCi);
        assert!(ddc_ctrl.enabled);

        // Color Backend Disabled keeps sliders gated even when hdr_profiles_installed is true.
        let mut disabled_cfg = LumosConfig::default();
        disabled_cfg.monitors.insert(
            "m_hdr".to_owned(),
            MonitorConfig {
                friendly_name: "HDR".to_owned(),
                sync_with_master: true,
                kelvin_offset: 0,
                brightness_offset: 0,
                backend_override: BackendOverride::Disabled,
                custom_tint: CustomTintConfig::default(),
                hardware_rgb_gain: lumos_core::color_backend::RgbGainPercent::NEUTRAL,
                ..MonitorConfig::default()
            },
        );
        let disabled_ct = resolve_color_temp_control(
            &after,
            Some(&disabled_cfg),
            &TargetSelection::Monitor("m_hdr".into()),
        );
        assert!(!disabled_ct.enabled);
        assert_eq!(disabled_ct.backend_label, "Disabled");
        assert!(
            !resolve_brightness_for_target(
                &after,
                Some(&disabled_cfg),
                &TargetSelection::Monitor("m_hdr".into())
            )
            .enabled
        );
    }

    #[test]
    fn reduced_motion_collapses_duration_to_instant() {
        assert_eq!(
            effective_motion_duration(true, Duration::from_millis(120)),
            Duration::ZERO
        );
        assert_eq!(
            effective_motion_duration(true, Duration::ZERO),
            Duration::ZERO
        );
    }

    #[test]
    fn without_reduced_motion_duration_passes_through() {
        assert_eq!(
            effective_motion_duration(false, Duration::from_millis(120)),
            Duration::from_millis(120)
        );
        assert_eq!(
            effective_motion_duration(false, Duration::ZERO),
            Duration::ZERO
        );
    }

    #[test]
    fn dashboard_tab_crossfade_is_120ms_and_collapses_under_reduced_motion() {
        assert_eq!(
            dashboard_tab_crossfade_duration(false),
            Duration::from_millis(120)
        );
        assert_eq!(dashboard_tab_crossfade_duration(true), Duration::ZERO);
    }

    #[test]
    fn dashboard_window_fade_in_is_150ms_and_collapses_under_reduced_motion() {
        assert_eq!(
            dashboard_window_fade_in_duration(false),
            Duration::from_millis(150)
        );
        assert_eq!(dashboard_window_fade_in_duration(true), Duration::ZERO);
    }

    fn display(left: i32, top: i32, right: i32, bottom: i32) -> MonitorBounds {
        MonitorBounds {
            left,
            top,
            right,
            bottom,
        }
    }

    fn saved(x: i32, y: i32, width: u32, height: u32) -> DashboardWindowBounds {
        DashboardWindowBounds {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn dashboard_restore_without_saved_bounds_or_displays_centres() {
        let displays = [display(0, 0, 1920, 1080)];
        // No remembered position (first run / after Reset) -> caller centres.
        assert_eq!(dashboard_bounds_for_restore(None, &displays), None);
        // No usable display rects -> caller centres.
        assert_eq!(
            dashboard_bounds_for_restore(Some(saved(10, 10, 880, 580)), &[]),
            None
        );
        assert_eq!(
            dashboard_bounds_for_restore(
                Some(saved(10, 10, 880, 580)),
                &[MonitorBounds::default()],
            ),
            None
        );
    }

    #[test]
    fn dashboard_restore_valid_bounds_are_restored_as_is() {
        let displays = [display(0, 0, 1920, 1080), display(1920, 0, 3840, 1080)];
        let on_primary = saved(100, 80, 1100, 700);
        assert_eq!(
            dashboard_bounds_for_restore(Some(on_primary), &displays),
            Some(on_primary)
        );
        // Fully on the second (negative-origin-free) display, touching its
        // top-left corner exactly, is still fully visible.
        let on_second = saved(1920, 0, 880, 580);
        assert_eq!(
            dashboard_bounds_for_restore(Some(on_second), &displays),
            Some(on_second)
        );
    }

    #[test]
    fn dashboard_restore_fully_off_screen_bounds_are_discarded() {
        let displays = [display(0, 0, 1920, 1080)];
        // Where a now-disconnected monitor used to be.
        assert_eq!(
            dashboard_bounds_for_restore(Some(saved(3000, 100, 880, 580)), &displays),
            None
        );
        // Entirely above/left of the virtual desktop.
        assert_eq!(
            dashboard_bounds_for_restore(Some(saved(-3000, -2000, 880, 580)), &displays),
            None
        );
        // Edge-touching only (zero-area intersection) counts as off-screen.
        assert_eq!(
            dashboard_bounds_for_restore(Some(saved(1920, 0, 880, 580)), &displays),
            None
        );
    }

    #[test]
    fn dashboard_restore_partially_visible_bounds_clamp_into_display() {
        let displays = [display(0, 0, 1920, 1080)];
        // Spilling past the right edge: pulled back so the right edge lands
        // exactly on the display edge, size preserved.
        assert_eq!(
            dashboard_bounds_for_restore(Some(saved(1500, 100, 880, 580)), &displays),
            Some(saved(1040, 100, 880, 580))
        );
        // Spilling past the left/top (negative origin side): origin clamps
        // to the display origin.
        assert_eq!(
            dashboard_bounds_for_restore(Some(saved(-200, -100, 880, 580)), &displays),
            Some(saved(0, 0, 880, 580))
        );
        // Spilling past the bottom edge.
        assert_eq!(
            dashboard_bounds_for_restore(Some(saved(100, 900, 880, 580)), &displays),
            Some(saved(100, 500, 880, 580))
        );
    }

    #[test]
    fn dashboard_restore_straddling_bounds_clamp_to_largest_overlap_display() {
        let displays = [display(0, 0, 1920, 1080), display(1920, 0, 3840, 1080)];
        // 220px on the primary, 660px on the second: the window is pulled
        // fully onto the second display.
        assert_eq!(
            dashboard_bounds_for_restore(Some(saved(1700, 100, 880, 580)), &displays),
            Some(saved(1920, 100, 880, 580))
        );
    }

    #[test]
    fn dashboard_restore_resizes_to_display_and_minimum_size() {
        let displays = [display(0, 0, 1920, 1080)];
        // Larger than the display: shrunk to fit, origin at display origin.
        assert_eq!(
            dashboard_bounds_for_restore(Some(saved(50, 50, 4000, 2000)), &displays),
            Some(saved(0, 0, 1920, 1080))
        );
        // Below the Dashboard minimum size: grown to the minimum.
        assert_eq!(
            dashboard_bounds_for_restore(Some(saved(100, 100, 100, 100)), &displays),
            Some(saved(100, 100, 720, 480))
        );
    }

    #[test]
    fn smart_target_status_line_shows_last_send_error_and_backoff() {
        use lumos_core::ipc::SmartTargetStatus;
        let target = SmartTargetStatus {
            credentials_configured: true,
            name: "bridge".to_owned(),
            kind: "hue".to_owned(),
            enabled: true,
            last_send_at: Some("2026-06-15T17:00:00Z".to_owned()),
            last_error: Some("bridge unreachable".to_owned()),
            backed_off_until: Some("2026-06-15T17:30:00Z".to_owned()),
            backed_off_reason: Some("manual change detected".to_owned()),
            hue_lights: Vec::new(),
        };
        let line = smart_target_status_line(&target);
        assert!(line.contains("bridge"), "{line}");
        assert!(line.contains("2026-06-15T17:00:00Z"), "{line}");
        assert!(line.contains("bridge unreachable"), "{line}");
        assert!(line.contains("manual change detected"), "{line}");
        assert!(line.contains("2026-06-15T17:30:00Z"), "{line}");
        let quiet = SmartTargetStatus {
            name: "ha".to_owned(),
            kind: "webhook".to_owned(),
            enabled: false,
            ..Default::default()
        };
        let line = smart_target_status_line(&quiet);
        assert!(line.contains("ha"), "{line}");
        assert!(line.contains("disabled"), "{line}");
    }

    #[test]
    fn hue_pair_draft_validates_name_and_local_host() {
        assert_eq!(
            validate_hue_pair_draft(" bridge ", " 192.168.1.10 "),
            Ok(("bridge".to_owned(), "192.168.1.10".to_owned()))
        );
        assert!(validate_hue_pair_draft("", "192.168.1.10").is_err());
        assert!(validate_hue_pair_draft("bridge", "").is_err());
        assert!(validate_hue_pair_draft("bridge", "8.8.8.8").is_err());
        assert!(validate_hue_pair_draft("bridge", "example.com").is_err());
        assert!(validate_hue_pair_draft("bridge", "my-bridge.local").is_ok());
    }

    #[test]
    fn hue_selection_draft_keeps_only_selected_and_preserves_options() {
        use lumos_core::ipc::HueLightStatus;
        use lumos_core::smart_lighting::{SmartLightConfig, SmartRecalibration};
        use std::collections::BTreeSet;
        let available = vec![
            HueLightStatus {
                id: "1".to_owned(),
                name: "Desk".to_owned(),
                selected: true,
                ..Default::default()
            },
            HueLightStatus {
                id: "2".to_owned(),
                name: "Porch".to_owned(),
                selected: false,
                ..Default::default()
            },
            HueLightStatus {
                id: "3".to_owned(),
                name: "Hall".to_owned(),
                selected: false,
                ..Default::default()
            },
        ];
        let existing = vec![SmartLightConfig {
            id: "1".to_owned(),
            enabled: true,
            dusk_to_dawn: true,
            recalibration: SmartRecalibration {
                min_percent: 30,
                max_percent: 80,
            },
        }];
        let selected: BTreeSet<String> = ["2".to_owned(), "99".to_owned()].into_iter().collect();
        let draft = merge_hue_light_selection(&available, &existing, &selected);
        assert_eq!(draft.len(), 1);
        assert_eq!(draft[0].id, "2");
        assert!(draft[0].enabled);
        assert!(!draft[0].dusk_to_dawn);
        let selected: BTreeSet<String> = ["1".to_owned(), "3".to_owned()].into_iter().collect();
        let draft = merge_hue_light_selection(&available, &existing, &selected);
        assert_eq!(draft.len(), 2);
        assert_eq!(draft[0].id, "1");
        assert!(draft[0].dusk_to_dawn);
        assert_eq!(draft[0].recalibration.min_percent, 30);
        assert_eq!(draft[1].id, "3");
    }

    #[test]
    fn smart_percent_parse_bounds_and_summary_line() {
        assert_eq!(
            parse_smart_percent("Min brightness percent", " 25 "),
            Ok(25)
        );
        assert!(parse_smart_percent("Min brightness percent", "101").is_err());
        assert!(parse_smart_percent("Min brightness percent", "-1").is_err());
        assert!(parse_smart_percent("Min brightness percent", "abc").is_err());
        assert!(parse_smart_percent("Min brightness percent", "").is_err());
        let status = lumos_core::ipc::SmartLightingStatus {
            enabled: true,
            targets: vec![lumos_core::ipc::SmartTargetStatus {
                name: "ha".to_owned(),
                kind: "webhook".to_owned(),
                enabled: true,
                ..Default::default()
            }],
        };
        let line = smart_lighting_summary_line(&status);
        assert!(line.contains("on"), "{line}");
        assert!(line.contains("1 target"), "{line}");
        let off = lumos_core::ipc::SmartLightingStatus::default();
        assert!(smart_lighting_summary_line(&off).contains("off"));
    }
}
