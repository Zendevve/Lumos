//! Pure 24-hour circadian curve sampling, Solar Phase transition bands, and vertical
//! drag-to-release config patch logic for the Dashboard Schedule tab.

use chrono::{DateTime, Duration, NaiveTime, Timelike, Utc};
// `nanosecond()` lives on the `NaiveTime` inherent impl in chrono 0.4.
use lumos_core::config::{ScheduleConfig, ScheduleMode};
use lumos_core::schedule::{SolarPhase, evaluate_schedule};
use lumos_core::solar::calculate_solar_times;
use serde_json::Value;

use crate::logic::{MAX_KELVIN, MIN_KELVIN};

pub const MINUTES_PER_DAY: f32 = 1440.0;
pub const MAX_TRANSITION_MINUTES: u32 = lumos_core::config_intent::MAX_TRANSITION_MINUTES;
pub const MAX_MINUTE_OFFSET: i32 = lumos_core::config::MAX_MINUTE_OFFSET;

/// Compressed 24-hour playback (#59): 5-minute schedule steps across a full
/// local day, sent at [`PLAYBACK_STEP_INTERVAL`] cadence by the Dashboard.
pub const PLAYBACK_STEP_MINUTES: i64 = 5;
pub const PLAYBACK_TOTAL_MINUTES: i64 = 1440;
pub const PLAYBACK_TOTAL_STEPS: u32 = (PLAYBACK_TOTAL_MINUTES / PLAYBACK_STEP_MINUTES) as u32;
pub const PLAYBACK_STEP_INTERVAL: std::time::Duration = std::time::Duration::from_millis(208);
/// Pointer travel (px, per axis) beyond which a curve pointer-down/up pair is
/// a drag rather than the click that toggles a time-of-day preview (#59).
pub const CURVE_CLICK_MOVE_THRESHOLD_PX: f32 = 6.0;

/// Which metric clicks outside a handle's radius default to when dragging vertically on a plateau.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CurveEditLayer {
    #[default]
    Temperature,
    Brightness,
}

/// Interactive handle target on the 24h circadian schedule plot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CurveDragTarget {
    DayKelvin,
    NightKelvin,
    DayBrightness,
    NightBrightness,
}

impl CurveDragTarget {
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::DayKelvin => "Day Temp",
            Self::NightKelvin => "Night Temp",
            Self::DayBrightness => "Day Brightness",
            Self::NightBrightness => "Night Brightness",
        }
    }

    #[must_use]
    pub fn is_kelvin(self) -> bool {
        matches!(self, Self::DayKelvin | Self::NightKelvin)
    }

    #[must_use]
    pub fn is_day(self) -> bool {
        matches!(self, Self::DayKelvin | Self::DayBrightness)
    }
}

/// One sampled point along the 00:00–24:00 circadian curve.
#[derive(Debug, Clone, PartialEq)]
pub struct CurveSamplePoint {
    pub minute: f32,
    pub x_frac: f32,
    pub kelvin: f32,
    pub brightness: f32,
    /// Top-down normalized Y coordinate (`0.0` = `10000K`, `1.0` = `1000K`).
    pub kelvin_y_frac: f32,
    /// Top-down normalized Y coordinate (`0.0` = `100%`, `1.0` = `0%`).
    pub brightness_y_frac: f32,
    pub phase: SolarPhase,
}

/// Contiguous solar phase interval along the 24-hour axis used for background transition shading.
#[derive(Debug, Clone, PartialEq)]
pub struct CurvePhaseBand {
    pub phase: SolarPhase,
    pub start_minute: f32,
    pub end_minute: f32,
    pub start_x_frac: f32,
    pub end_x_frac: f32,
}

/// Positioned drag handle for Day/Night Kelvin or Brightness levels.
#[derive(Debug, Clone, PartialEq)]
pub struct CurveHandlePosition {
    pub target: CurveDragTarget,
    pub minute: f32,
    pub x_frac: f32,
    /// Top-down normalized Y coordinate in `0.0..=1.0`.
    pub y_frac: f32,
}

/// Complete 24h schedule plot snapshot ready for canvas painting and pointer hit-testing.
#[derive(Debug, Clone, PartialEq)]
pub struct ScheduleCurve24h {
    /// Local midnight (start of the sampled local day) as a UTC instant;
    /// click-to-minute synthetic times anchor here (#59).
    pub local_midnight_utc: DateTime<Utc>,
    pub samples: Vec<CurveSamplePoint>,
    pub phase_bands: Vec<CurvePhaseBand>,
    pub now_minute: f32,
    pub now_x_frac: f32,
    pub now_kelvin: f32,
    pub now_brightness: f32,
    pub now_phase: SolarPhase,
    pub handles: Vec<CurveHandlePosition>,
    pub sunrise_label: Option<String>,
    pub sunset_label: Option<String>,
    pub used_manual_fallback: bool,
}

/// Converts a color temperature (`1000K..=10000K`) into a top-down Y fraction (`0.0` top, `1.0` bottom).
#[must_use]
pub fn kelvin_to_y_frac(kelvin: u32) -> f32 {
    kelvin_f32_to_y_frac(kelvin as f32)
}

#[must_use]
pub fn kelvin_f32_to_y_frac(kelvin: f32) -> f32 {
    let min_k = f32::from(MIN_KELVIN);
    let max_k = f32::from(MAX_KELVIN);
    let clamped = kelvin.clamp(min_k, max_k);
    1.0 - ((clamped - min_k) / (max_k - min_k))
}

/// Converts a top-down Y fraction (`0.0` top, `1.0` bottom) into a `50K`-snapped Kelvin (`1000..=10000`).
#[must_use]
pub fn y_frac_to_kelvin(y_frac: f32) -> u32 {
    let min_k = f32::from(MIN_KELVIN);
    let max_k = f32::from(MAX_KELVIN);
    let clamped = y_frac.clamp(0.0, 1.0);
    let raw = max_k - clamped * (max_k - min_k);
    ((raw / 50.0).round() as i32 * 50).clamp(i32::from(MIN_KELVIN), i32::from(MAX_KELVIN)) as u32
}

/// Converts brightness percentage (`0..=100`) into a top-down Y fraction (`0.0` top, `1.0` bottom).
#[must_use]
pub fn brightness_to_y_frac(brightness: u8) -> f32 {
    brightness_f32_to_y_frac(f32::from(brightness))
}

#[must_use]
pub fn brightness_f32_to_y_frac(brightness: f32) -> f32 {
    1.0 - (brightness.clamp(0.0, 100.0) / 100.0)
}

/// Converts a top-down Y fraction (`0.0` top, `1.0` bottom) into an integer brightness percentage (`0..=100`).
#[must_use]
pub fn y_frac_to_brightness(y_frac: f32) -> u8 {
    let clamped = y_frac.clamp(0.0, 1.0);
    ((1.0 - clamped) * 100.0).round().clamp(0.0, 100.0) as u8
}

/// Samples a `ScheduleConfig` across `00:00..=24:00` local time for `now`'s local calendar day.
#[must_use]
pub fn sample_schedule_curve_24h(
    config: &ScheduleConfig,
    now: DateTime<Utc>,
    utc_offset_seconds: i32,
    step_minutes: u16,
) -> ScheduleCurve24h {
    let clamped_offset = utc_offset_seconds.clamp(-86_400, 86_400);
    let offset_dur = Duration::seconds(i64::from(clamped_offset));
    let local_now = now + offset_dur;
    let local_date = local_now.date_naive();
    let local_midnight_utc = (local_date.and_time(NaiveTime::MIN) - offset_dur).and_utc();

    let step = i64::from(step_minutes.clamp(1, 60));
    let mut sample_minutes = Vec::new();
    let mut m = 0i64;
    while m < 1440 {
        sample_minutes.push(m);
        m += step;
    }
    sample_minutes.push(1440);

    let mut samples = Vec::with_capacity(sample_minutes.len());
    for minute_i64 in &sample_minutes {
        let ts = local_midnight_utc + Duration::minutes(*minute_i64);
        let eval = evaluate_schedule(config, ts, clamped_offset);
        let minute = *minute_i64 as f32;
        let kelvin = eval.kelvin as f32;
        let brightness = eval.brightness as f32;
        samples.push(CurveSamplePoint {
            minute,
            x_frac: (minute / MINUTES_PER_DAY).clamp(0.0, 1.0),
            kelvin,
            brightness,
            kelvin_y_frac: kelvin_f32_to_y_frac(kelvin),
            brightness_y_frac: brightness_f32_to_y_frac(brightness),
            phase: eval.phase,
        });
    }

    let mut phase_bands: Vec<CurvePhaseBand> = Vec::new();
    for pair in sample_minutes.windows(2) {
        let start_min = pair[0] as f32;
        let end_min = pair[1] as f32;
        let mid_secs = (pair[0] + pair[1]) * 30;
        let mid_ts = local_midnight_utc + Duration::seconds(mid_secs);
        let mid_phase = evaluate_schedule(config, mid_ts, clamped_offset).phase;
        if let Some(last) = phase_bands.last_mut()
            && last.phase == mid_phase
        {
            last.end_minute = end_min;
            last.end_x_frac = (end_min / MINUTES_PER_DAY).clamp(0.0, 1.0);
        } else {
            phase_bands.push(CurvePhaseBand {
                phase: mid_phase,
                start_minute: start_min,
                end_minute: end_min,
                start_x_frac: (start_min / MINUTES_PER_DAY).clamp(0.0, 1.0),
                end_x_frac: (end_min / MINUTES_PER_DAY).clamp(0.0, 1.0),
            });
        }
    }

    let now_minute = (f32::from(local_now.hour() as u16 * 60 + local_now.minute() as u16)
        + (local_now.second() as f32 / 60.0))
        .clamp(0.0, MINUTES_PER_DAY);
    let now_x_frac = (now_minute / MINUTES_PER_DAY).clamp(0.0, 1.0);
    let now_eval = evaluate_schedule(config, now, clamped_offset);

    // Labels show the effective (minute-offset-shifted) event times,
    // matching what the evaluator runs.
    let minute_shift = Duration::minutes(i64::from(config.resolved_minute_offset()));
    let format_event =
        |dt: DateTime<Utc>| (dt + minute_shift + offset_dur).format("%H:%M").to_string();
    let shifted_hhmm = |t: NaiveTime| {
        let shifted = NaiveTime::from_num_seconds_from_midnight_opt(
            (i64::from(t.num_seconds_from_midnight())
                + i64::from(config.resolved_minute_offset()) * 60)
                .rem_euclid(86_400) as u32,
            t.nanosecond(),
        )
        .unwrap_or(t);
        shifted.format("%H:%M").to_string()
    };
    let manual_labels = (
        config.parsed_manual_sunrise().ok().map(shifted_hhmm),
        config.parsed_manual_sunset().ok().map(shifted_hhmm),
    );
    let (sunrise_label, sunset_label) = match config.mode {
        ScheduleMode::Static => (None, None),
        ScheduleMode::Solar => match (config.latitude, config.longitude) {
            (Some(lat), Some(lon)) => {
                let times = calculate_solar_times(local_date, clamped_offset, lat, lon);
                (
                    times.sunrise.map(format_event),
                    times.sunset.map(format_event),
                )
            }
            _ => manual_labels.clone(),
        },
        ScheduleMode::Manual => manual_labels,
    };

    let handles = compute_curve_handles(config, &phase_bands);

    ScheduleCurve24h {
        local_midnight_utc,
        samples,
        phase_bands,
        now_minute,
        now_x_frac,
        now_kelvin: now_eval.kelvin as f32,
        now_brightness: now_eval.brightness as f32,
        now_phase: now_eval.phase,
        handles,
        sunrise_label,
        sunset_label,
        used_manual_fallback: now_eval.used_manual_fallback,
    }
}

fn longest_plateau_span(
    bands: &[CurvePhaseBand],
    is_match: impl Fn(SolarPhase) -> bool,
) -> Option<(f32, f32)> {
    bands
        .iter()
        .filter(|b| is_match(b.phase))
        .max_by(|a, b| {
            (a.end_minute - a.start_minute)
                .partial_cmp(&(b.end_minute - b.start_minute))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(|b| (b.start_minute, b.end_minute))
}

fn compute_curve_handles(
    config: &ScheduleConfig,
    phase_bands: &[CurvePhaseBand],
) -> Vec<CurveHandlePosition> {
    if config.mode == ScheduleMode::Static {
        let day_k_min = 600.0_f32;
        let day_b_min = 840.0_f32;
        return vec![
            CurveHandlePosition {
                target: CurveDragTarget::DayKelvin,
                minute: day_k_min,
                x_frac: day_k_min / MINUTES_PER_DAY,
                y_frac: kelvin_to_y_frac(config.day_kelvin),
            },
            CurveHandlePosition {
                target: CurveDragTarget::DayBrightness,
                minute: day_b_min,
                x_frac: day_b_min / MINUTES_PER_DAY,
                y_frac: brightness_to_y_frac(config.day_brightness),
            },
        ];
    }

    let (day_start, day_end) = longest_plateau_span(phase_bands, |p| {
        matches!(
            p,
            SolarPhase::Day | SolarPhase::PolarDay | SolarPhase::Static
        )
    })
    .unwrap_or((480.0, 960.0));
    let day_mid = (day_start + day_end) * 0.5;
    let day_spread = ((day_end - day_start) * 0.18).clamp(24.0, 65.0);
    let day_k_min = (day_mid - day_spread).clamp(36.0, MINUTES_PER_DAY - 36.0);
    let day_b_min = (day_mid + day_spread).clamp(36.0, MINUTES_PER_DAY - 36.0);

    let (night_start, night_end) = longest_plateau_span(phase_bands, |p| {
        matches!(p, SolarPhase::Night | SolarPhase::PolarNight)
    })
    .unwrap_or((0.0, 300.0));
    let night_mid = (night_start + night_end) * 0.5;
    let night_spread = ((night_end - night_start) * 0.18).clamp(24.0, 55.0);
    let night_k_min = (night_mid - night_spread).clamp(36.0, MINUTES_PER_DAY - 36.0);
    let night_b_min = (night_mid + night_spread).clamp(36.0, MINUTES_PER_DAY - 36.0);

    vec![
        CurveHandlePosition {
            target: CurveDragTarget::DayKelvin,
            minute: day_k_min,
            x_frac: day_k_min / MINUTES_PER_DAY,
            y_frac: kelvin_to_y_frac(config.day_kelvin),
        },
        CurveHandlePosition {
            target: CurveDragTarget::DayBrightness,
            minute: day_b_min,
            x_frac: day_b_min / MINUTES_PER_DAY,
            y_frac: brightness_to_y_frac(config.day_brightness),
        },
        CurveHandlePosition {
            target: CurveDragTarget::NightKelvin,
            minute: night_k_min,
            x_frac: night_k_min / MINUTES_PER_DAY,
            y_frac: kelvin_to_y_frac(config.night_kelvin),
        },
        CurveHandlePosition {
            target: CurveDragTarget::NightBrightness,
            minute: night_b_min,
            x_frac: night_b_min / MINUTES_PER_DAY,
            y_frac: brightness_to_y_frac(config.night_brightness),
        },
    ]
}

/// Returns the nearest handle within `hit_radius_px` on a `(plot_width_px × plot_height_px)` plot.
#[must_use]
pub fn hit_test_curve_handle(
    handles: &[CurveHandlePosition],
    x_px: f32,
    y_px: f32,
    plot_width_px: f32,
    plot_height_px: f32,
    hit_radius_px: f32,
) -> Option<CurveDragTarget> {
    if plot_width_px <= 0.0 || plot_height_px <= 0.0 || hit_radius_px <= 0.0 {
        return None;
    }
    let radius_sq = hit_radius_px * hit_radius_px;
    let mut best: Option<(f32, CurveDragTarget)> = None;
    for handle in handles {
        let hx = handle.x_frac * plot_width_px;
        let hy = handle.y_frac * plot_height_px;
        let dx = x_px - hx;
        let dy = y_px - hy;
        let dist_sq = dx * dx + dy * dy;
        if dist_sq <= radius_sq && best.is_none_or(|(best_d, _)| dist_sq < best_d) {
            best = Some((dist_sq, handle.target));
        }
    }
    best.map(|(_, target)| target)
}

/// Pointer hit-test geometry for the 24h schedule plot.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CurveHitQuery {
    pub x_px: f32,
    pub y_px: f32,
    pub plot_width_px: f32,
    pub plot_height_px: f32,
    pub hit_radius_px: f32,
}

/// Resolves which curve handle should drag on pointer-down: exact handle hit first,
/// otherwise falling back to the Day or Night target of `active_layer` for the phase under `x_px`.
#[must_use]
pub fn resolve_curve_drag_target(
    curve: &ScheduleCurve24h,
    mode: ScheduleMode,
    active_layer: CurveEditLayer,
    query: CurveHitQuery,
) -> Option<CurveDragTarget> {
    if let Some(hit) = hit_test_curve_handle(
        &curve.handles,
        query.x_px,
        query.y_px,
        query.plot_width_px,
        query.plot_height_px,
        query.hit_radius_px,
    ) {
        return Some(hit);
    }
    if query.plot_width_px <= 0.0 || query.plot_height_px <= 0.0 {
        return None;
    }
    if mode == ScheduleMode::Static {
        return Some(match active_layer {
            CurveEditLayer::Temperature => CurveDragTarget::DayKelvin,
            CurveEditLayer::Brightness => CurveDragTarget::DayBrightness,
        });
    }
    let minute = ((query.x_px / query.plot_width_px).clamp(0.0, 1.0)) * MINUTES_PER_DAY;
    let phase = curve
        .phase_bands
        .iter()
        .find(|b| minute >= b.start_minute && minute <= b.end_minute)
        .map_or(SolarPhase::Day, |b| b.phase);
    let is_night = matches!(
        phase,
        SolarPhase::Night | SolarPhase::PolarNight | SolarPhase::SunsetTransition
    );
    Some(match (active_layer, is_night) {
        (CurveEditLayer::Temperature, false) => CurveDragTarget::DayKelvin,
        (CurveEditLayer::Temperature, true) => CurveDragTarget::NightKelvin,
        (CurveEditLayer::Brightness, false) => CurveDragTarget::DayBrightness,
        (CurveEditLayer::Brightness, true) => CurveDragTarget::NightBrightness,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ActiveCurveDrag {
    target: CurveDragTarget,
    baseline_value: u32,
    preview_value: u32,
}

/// Holds live vertical drag preview state and emits a JSON Merge Patch ONLY on release.
#[derive(Debug, Default, Clone)]
pub struct ScheduleCurveDragTracker {
    active: Option<ActiveCurveDrag>,
}

impl ScheduleCurveDragTracker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn is_active(&self) -> bool {
        self.active.is_some()
    }

    #[must_use]
    pub fn active_target(&self) -> Option<CurveDragTarget> {
        self.active.map(|d| d.target)
    }

    #[must_use]
    pub fn active_preview(&self) -> Option<(CurveDragTarget, u32)> {
        self.active.map(|d| (d.target, d.preview_value))
    }

    pub fn begin_drag(&mut self, target: CurveDragTarget, baseline: &ScheduleConfig) {
        let value = match target {
            CurveDragTarget::DayKelvin => baseline.day_kelvin,
            CurveDragTarget::NightKelvin => baseline.night_kelvin,
            CurveDragTarget::DayBrightness => u32::from(baseline.day_brightness),
            CurveDragTarget::NightBrightness => u32::from(baseline.night_brightness),
        };
        self.active = Some(ActiveCurveDrag {
            target,
            baseline_value: value,
            preview_value: value,
        });
    }

    pub fn update_y_frac(&mut self, y_frac: f32) {
        let Some(drag) = &mut self.active else {
            return;
        };
        drag.preview_value = if drag.target.is_kelvin() {
            y_frac_to_kelvin(y_frac)
        } else {
            u32::from(y_frac_to_brightness(y_frac))
        };
    }

    /// Returns a cloned [`ScheduleConfig`] reflecting the live drag preview without mutating saved state.
    #[must_use]
    pub fn apply_preview(&self, base: &ScheduleConfig) -> ScheduleConfig {
        let mut next = base.clone();
        if let Some(drag) = self.active {
            match drag.target {
                CurveDragTarget::DayKelvin => next.day_kelvin = drag.preview_value,
                CurveDragTarget::NightKelvin => next.night_kelvin = drag.preview_value,
                CurveDragTarget::DayBrightness => {
                    next.day_brightness = drag.preview_value.min(100) as u8;
                }
                CurveDragTarget::NightBrightness => {
                    next.night_brightness = drag.preview_value.min(100) as u8;
                }
            }
        }
        next
    }

    /// Finalizes the drag and returns a JSON Merge Patch ONLY if the level changed from baseline.
    pub fn release(&mut self) -> Option<Value> {
        let drag = self.active.take()?;
        if drag.preview_value == drag.baseline_value {
            None
        } else {
            Some(build_schedule_level_patch(drag.target, drag.preview_value))
        }
    }

    pub fn cancel(&mut self) {
        self.active = None;
    }
}

/// Maps a normalized plot X fraction to a local minute-of-day (`0..=1440`).
#[must_use]
pub fn minute_of_day_from_x_frac(x_frac: f32) -> f32 {
    (x_frac.clamp(0.0, 1.0)) * MINUTES_PER_DAY
}

/// Synthetic UTC instant for a local minute-of-day on the sampled local day.
#[must_use]
pub fn synthetic_time_from_minute(local_midnight_utc: DateTime<Utc>, minute: f32) -> DateTime<Utc> {
    let clamped = minute.clamp(0.0, MINUTES_PER_DAY);
    local_midnight_utc + Duration::minutes(clamped.round() as i64)
}

/// Formats a local minute-of-day as `HH:MM` (1440 wraps to `00:00`).
#[must_use]
pub fn format_minute_of_day(minute: f32) -> String {
    let total = minute.round().clamp(0.0, MINUTES_PER_DAY) as u32 % 1440;
    format!("{:02}:{:02}", total / 60, total % 60)
}

/// `true` when pointer-down/up displacement is within the click threshold
/// (either axis moves at most [`CURVE_CLICK_MOVE_THRESHOLD_PX`]).
#[must_use]
pub fn is_curve_click(down_x: f32, down_y: f32, up_x: f32, up_y: f32) -> bool {
    (up_x - down_x).abs() <= CURVE_CLICK_MOVE_THRESHOLD_PX
        && (up_y - down_y).abs() <= CURVE_CLICK_MOVE_THRESHOLD_PX
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum PreviewMode {
    Previewing {
        at: DateTime<Utc>,
        minute: f32,
    },
    Playing {
        local_midnight_utc: DateTime<Utc>,
        step: u32,
    },
}

/// Pure preview/playback state machine for the Dashboard curve (#59).
///
/// Clicking the curve toggles a temporary time-of-day preview; playback steps
/// a compressed 24h cycle in 5-minute increments. Esc, edits, and tab
/// switches all exit through [`Self::exit_preview`]-style transitions so the
/// caller restores the pre-preview target exactly once. No config is ever
/// mutated here — the tracker only decides *whether* the daemon preview is on.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SchedulePreviewTracker {
    mode: Option<PreviewMode>,
}

impl Default for SchedulePreviewTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl SchedulePreviewTracker {
    #[must_use]
    pub fn new() -> Self {
        Self { mode: None }
    }

    #[must_use]
    pub fn is_active(&self) -> bool {
        self.mode.is_some()
    }

    #[must_use]
    pub fn is_previewing(&self) -> bool {
        matches!(self.mode, Some(PreviewMode::Previewing { .. }))
    }

    #[must_use]
    pub fn is_playing(&self) -> bool {
        matches!(self.mode, Some(PreviewMode::Playing { .. }))
    }

    /// Current synthetic UTC instant being previewed/played, if any.
    #[must_use]
    pub fn preview_at(&self) -> Option<DateTime<Utc>> {
        match self.mode {
            Some(PreviewMode::Previewing { at, .. }) => Some(at),
            Some(PreviewMode::Playing {
                local_midnight_utc,
                step,
            }) => Some(Self::playback_at(local_midnight_utc, step)),
            None => None,
        }
    }

    /// Local minute-of-day currently previewed/played (`0..1440`).
    #[must_use]
    pub fn minute_of_day(&self) -> Option<f32> {
        match self.mode {
            Some(PreviewMode::Previewing { minute, .. }) => Some(minute),
            Some(PreviewMode::Playing { step, .. }) => {
                Some(step as f32 * PLAYBACK_STEP_MINUTES as f32)
            }
            None => None,
        }
    }

    /// `(step, total_steps)` while playing, for the progress readout.
    #[must_use]
    pub fn playback_progress(&self) -> Option<(u32, u32)> {
        match self.mode {
            Some(PreviewMode::Playing { step, .. }) => Some((step, PLAYBACK_TOTAL_STEPS)),
            _ => None,
        }
    }

    /// Header/curve badge: `Previewing HH:MM` or `Playing HH:MM · N%`.
    #[must_use]
    pub fn badge_label(&self) -> Option<String> {
        match self.mode {
            Some(PreviewMode::Previewing { minute, .. }) => {
                Some(format!("Previewing {}", format_minute_of_day(minute)))
            }
            Some(PreviewMode::Playing { step, .. }) => {
                let minute = step as f32 * PLAYBACK_STEP_MINUTES as f32;
                let pct = (u64::from(step) * 100 / u64::from(PLAYBACK_TOTAL_STEPS)) as u32;
                Some(format!("Playing {} · {pct}%", format_minute_of_day(minute)))
            }
            None => None,
        }
    }

    /// Enters (or replaces) the clicked-minute preview. Returns `true` when
    /// the daemon preview should be (re)applied at `at`.
    pub fn enter_preview(&mut self, at: DateTime<Utc>, minute: f32) -> bool {
        self.mode = Some(PreviewMode::Previewing {
            at,
            minute: minute.clamp(0.0, MINUTES_PER_DAY),
        });
        true
    }

    /// Second-click toggle: exits an existing preview/playback (returns
    /// `false`, caller restores), otherwise enters a preview at the click.
    pub fn toggle_preview(&mut self, at: DateTime<Utc>, minute: f32) -> bool {
        if self.mode.is_some() {
            self.mode = None;
            false
        } else {
            self.enter_preview(at, minute)
        }
    }

    /// Starts compressed playback at step 0 and returns the synthetic instant
    /// for that step (local midnight of the sampled day).
    pub fn start_playback(&mut self, local_midnight_utc: DateTime<Utc>) -> DateTime<Utc> {
        self.mode = Some(PreviewMode::Playing {
            local_midnight_utc,
            step: 0,
        });
        local_midnight_utc
    }

    /// Advances playback one 5-minute step. Returns the synthetic instant for
    /// the new step, or `None` when playback finished (state cleared).
    /// Calling while idle is a no-op returning `None`.
    pub fn advance_playback(&mut self) -> Option<DateTime<Utc>> {
        let (midnight, step) = match self.mode {
            Some(PreviewMode::Playing {
                local_midnight_utc,
                step,
            }) => (local_midnight_utc, step),
            _ => return None,
        };
        let next = step.saturating_add(1);
        if next >= PLAYBACK_TOTAL_STEPS {
            self.mode = None;
            None
        } else {
            self.mode = Some(PreviewMode::Playing {
                local_midnight_utc: midnight,
                step: next,
            });
            Some(Self::playback_at(midnight, next))
        }
    }

    /// Exits preview/playback (Esc). Returns `true` when something was active
    /// and the caller must restore the pre-preview target.
    pub fn on_escape(&mut self) -> bool {
        self.exit_preview()
    }

    /// Exits because the user edited schedule settings while previewing.
    /// Returns `true` when something was active (caller restores first).
    pub fn on_edit(&mut self) -> bool {
        self.exit_preview()
    }

    /// Exits because the Dashboard tab switched away from Schedule.
    /// Returns `true` when something was active (caller restores first).
    pub fn on_tab_switch(&mut self) -> bool {
        self.exit_preview()
    }

    /// Clears any active preview/playback; `true` when state changed.
    pub fn exit_preview(&mut self) -> bool {
        self.mode.take().is_some()
    }

    /// Reconciles local state with the daemon's
    /// `schedule_preview_active` report: when the daemon says inactive
    /// while the tracker thinks a preview/playback is running (the
    /// preview was cleared externally, e.g. by a hotkey, tray action, or
    /// foreground switch), force-exit locally — badge off, playback
    /// dead — without asking the daemon to clear again. Returns `true`
    /// when this forced the tracker out of an active state (the caller
    /// bumps its playback generation so pending steps cannot re-send).
    pub fn sync_daemon_preview(&mut self, daemon_active: bool) -> bool {
        if !daemon_active {
            self.exit_preview()
        } else {
            false
        }
    }

    fn playback_at(local_midnight_utc: DateTime<Utc>, step: u32) -> DateTime<Utc> {
        local_midnight_utc + Duration::minutes(i64::from(step) * PLAYBACK_STEP_MINUTES)
    }
}

/// Parses and validates `schedule.transition_minutes` (`0..=180`).
pub fn parse_transition_minutes(raw: &str) -> Result<u32, String> {
    let trimmed = raw.trim();
    let value: u32 = trimmed
        .parse()
        .map_err(|_| "Transition minutes must be a whole number (0–180)".to_owned())?;
    if value > MAX_TRANSITION_MINUTES {
        return Err(format!(
            "Transition minutes must be between 0 and {MAX_TRANSITION_MINUTES}"
        ));
    }
    Ok(value)
}

/// Builds a JSON Merge Patch updating one dragged Day/Night Kelvin or Brightness field.
#[must_use]
pub fn build_schedule_level_patch(target: CurveDragTarget, value: u32) -> Value {
    let field = match target {
        CurveDragTarget::DayKelvin => lumos_core::config_intent::ScheduleLevelField::DayKelvin,
        CurveDragTarget::NightKelvin => lumos_core::config_intent::ScheduleLevelField::NightKelvin,
        CurveDragTarget::DayBrightness => {
            lumos_core::config_intent::ScheduleLevelField::DayBrightness
        }
        CurveDragTarget::NightBrightness => {
            lumos_core::config_intent::ScheduleLevelField::NightBrightness
        }
    };
    lumos_core::config_intent::build_schedule_level_patch(field, value)
}

/// Builds a JSON Merge Patch updating `schedule.transition_minutes`.
#[must_use]
pub fn build_transition_minutes_patch(minutes: u32) -> Value {
    lumos_core::config_intent::build_transition_minutes_patch(minutes)
}

/// Builds a JSON Merge Patch updating `schedule.schedule_hardware_brightness`.
#[must_use]
pub fn build_schedule_hardware_brightness_patch(enabled: bool) -> Value {
    lumos_core::config_intent::build_schedule_hardware_brightness_patch(enabled)
}

/// Parses and validates `schedule.transition_offset` (`0.0..=1.0`).
pub fn parse_transition_offset(raw: &str) -> Result<f64, String> {
    let value: f64 = raw
        .trim()
        .parse()
        .map_err(|_| "Transition offset must be a number (0–1)".to_owned())?;
    if !value.is_finite() || !(0.0..=1.0).contains(&value) {
        return Err("Transition offset must be between 0 and 1".to_owned());
    }
    Ok(value)
}

/// Parses and validates `schedule.minute_offset` (`-180..=180`).
pub fn parse_minute_offset(raw: &str) -> Result<i32, String> {
    let value: i32 = raw
        .trim()
        .parse()
        .map_err(|_| "Minute offset must be a whole number (-180–180)".to_owned())?;
    if !(-MAX_MINUTE_OFFSET..=MAX_MINUTE_OFFSET).contains(&value) {
        return Err(format!(
            "Minute offset must be between -{MAX_MINUTE_OFFSET} and {MAX_MINUTE_OFFSET}"
        ));
    }
    Ok(value)
}

/// Builds a JSON Merge Patch updating `schedule.transition_seconds`
/// (fast-transition presets; takes precedence over `transition_minutes`).
#[must_use]
pub fn build_transition_seconds_patch(seconds: u32) -> Value {
    lumos_core::config_intent::build_transition_seconds_patch(seconds)
}

/// Builds a JSON Merge Patch updating `schedule.transition_offset`.
#[must_use]
pub fn build_transition_offset_patch(offset: f64) -> Value {
    lumos_core::config_intent::build_transition_offset_patch(offset)
}

/// Builds a JSON Merge Patch updating `schedule.minute_offset`.
#[must_use]
pub fn build_minute_offset_patch(minute_offset: i32) -> Value {
    lumos_core::config_intent::build_minute_offset_patch(minute_offset)
}

/// Inclusive `sleep_hours` bounds (#54), mirroring `lumos_core::config`.
pub const MIN_SLEEP_HOURS: f64 = lumos_core::config::MIN_SLEEP_HOURS;
pub const MAX_SLEEP_HOURS: f64 = lumos_core::config::MAX_SLEEP_HOURS;

/// Validated Bedtime inputs from the Dashboard Schedule tab (#54).
#[derive(Debug, Clone, PartialEq)]
pub struct BedtimeFields {
    pub wake_time: Option<String>,
    pub sleep_hours: f64,
    pub bedtime_kelvin: Option<u32>,
}

/// Parses and validates the three Bedtime inputs: wake `HH:MM` (blank =
/// off, normalized zero-padded), sleep hours (`MIN..=MAX`, fractional
/// allowed), and bedtime Kelvin (blank = auto `night - 400` resolution).
pub fn parse_bedtime_fields(
    wake_raw: &str,
    sleep_raw: &str,
    bedtime_raw: &str,
) -> Result<BedtimeFields, String> {
    let wake_time = if wake_raw.trim().is_empty() {
        None
    } else {
        Some(crate::logic::normalize_hhmm(wake_raw, "Wake time")?)
    };
    let sleep_hours: f64 = sleep_raw
        .trim()
        .parse()
        .map_err(|_| "Sleep hours must be a number (1–16)".to_owned())?;
    if !sleep_hours.is_finite() || !(MIN_SLEEP_HOURS..=MAX_SLEEP_HOURS).contains(&sleep_hours) {
        return Err(format!(
            "Sleep hours must be between {MIN_SLEEP_HOURS} and {MAX_SLEEP_HOURS}"
        ));
    }
    let bedtime_kelvin = if bedtime_raw.trim().is_empty() {
        None
    } else {
        Some(parse_kelvin_field("Bedtime Kelvin", bedtime_raw)?)
    };
    Ok(BedtimeFields {
        wake_time,
        sleep_hours,
        bedtime_kelvin,
    })
}

/// Builds a JSON Merge Patch updating the Bedtime fields (#54) via the
/// `config_intent` home (same delegation pattern as the other builders).
#[must_use]
pub fn build_bedtime_patch(fields: &BedtimeFields) -> Value {
    lumos_core::config_intent::build_bedtime_patch(
        fields.wake_time.as_deref(),
        fields.sleep_hours,
        fields.bedtime_kelvin,
    )
}

/// Validated Day/Night Kelvin + Brightness levels from the Schedule tab numeric inputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DayNightLevels {
    pub day_kelvin: u32,
    pub night_kelvin: u32,
    pub day_brightness: u8,
    pub night_brightness: u8,
}

fn parse_kelvin_field(label: &str, raw: &str) -> Result<u32, String> {
    let value: u32 = raw
        .trim()
        .parse()
        .map_err(|_| format!("{label} must be a whole number (1000–10000)"))?;
    if !(u32::from(MIN_KELVIN)..=u32::from(MAX_KELVIN)).contains(&value) {
        return Err(format!(
            "{label} must be between {MIN_KELVIN} and {MAX_KELVIN}"
        ));
    }
    Ok(value)
}

fn parse_brightness_field(label: &str, raw: &str) -> Result<u8, String> {
    let value: u32 = raw
        .trim()
        .parse()
        .map_err(|_| format!("{label} must be a whole number (10–100)"))?;
    if !(10..=100).contains(&value) {
        return Err(format!("{label} must be between 10 and 100"));
    }
    Ok(value as u8)
}

/// Parses and validates the four Schedule Day/Night numeric inputs
/// (Kelvin `1000..=10000`, Brightness `10..=100`).
pub fn parse_day_night_levels(
    day_kelvin: &str,
    night_kelvin: &str,
    day_brightness: &str,
    night_brightness: &str,
) -> Result<DayNightLevels, String> {
    Ok(DayNightLevels {
        day_kelvin: parse_kelvin_field("Day Kelvin", day_kelvin)?,
        night_kelvin: parse_kelvin_field("Night Kelvin", night_kelvin)?,
        day_brightness: parse_brightness_field("Day Brightness", day_brightness)?,
        night_brightness: parse_brightness_field("Night Brightness", night_brightness)?,
    })
}

/// Builds one JSON Merge Patch updating all four schedule Day/Night level fields.
#[must_use]
pub fn build_day_night_levels_patch(levels: &DayNightLevels) -> Value {
    lumos_core::config_intent::build_day_night_levels_patch(
        levels.day_kelvin,
        levels.night_kelvin,
        levels.day_brightness,
        levels.night_brightness,
    )
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone, Utc};
    use lumos_core::config::{ScheduleConfig, ScheduleMode};
    use lumos_core::schedule::SolarPhase;

    use super::*;

    fn sample_manual_schedule() -> ScheduleConfig {
        ScheduleConfig {
            mode: ScheduleMode::Manual,
            latitude: None,
            longitude: None,
            manual_sunrise: "06:30".to_string(),
            manual_sunset: "18:00".to_string(),
            transition_minutes: 60,
            transition_seconds: None,
            transition_offset: 0.5,
            minute_offset: 0,
            wake_time: None,
            sleep_hours: 8.0,
            bedtime_kelvin: None,
            day_kelvin: 6500,
            night_kelvin: 3200,
            day_brightness: 80,
            night_brightness: 35,
            schedule_hardware_brightness: true,
            couple_warmth_to_backlight: false,
        }
    }

    #[test]
    fn curve_samples_24h_with_solar_phase_bands_and_live_now_marker() {
        let cfg = sample_manual_schedule();
        let now = Utc.with_ymd_and_hms(2026, 6, 15, 18, 0, 0).unwrap();
        let curve = sample_schedule_curve_24h(&cfg, now, 0, 15);

        // Covers full 00:00..=24:00 range.
        assert_eq!(curve.samples.first().map(|s| s.minute), Some(0.0));
        assert_eq!(curve.samples.last().map(|s| s.minute), Some(1440.0));
        assert!((curve.now_minute - 1080.0).abs() < 1e-3);
        assert!((curve.now_x_frac - 0.75).abs() < 1e-4);
        assert_eq!(curve.now_phase, SolarPhase::SunsetTransition);
        assert!((curve.now_kelvin - 4850.0).abs() < 1.0);
        assert!((curve.now_brightness - 57.5).abs() < 0.1);

        // Transition bands capture Night -> SunriseTransition -> Day -> SunsetTransition -> Night.
        let band_phases: Vec<SolarPhase> = curve.phase_bands.iter().map(|b| b.phase).collect();
        assert_eq!(
            band_phases,
            vec![
                SolarPhase::Night,
                SolarPhase::SunriseTransition,
                SolarPhase::Day,
                SolarPhase::SunsetTransition,
                SolarPhase::Night,
            ]
        );
        assert_eq!(curve.sunrise_label.as_deref(), Some("06:30"));
        assert_eq!(curve.sunset_label.as_deref(), Some("18:00"));

        // All 4 handles exist in Manual/Solar mode and have distinct X coordinates on Day/Night plateaus.
        assert_eq!(curve.handles.len(), 4);
    }

    #[test]
    fn minute_offset_shifts_curve_labels_and_evaluation() {
        let mut cfg = sample_manual_schedule();
        cfg.minute_offset = 30;
        let now = Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0).unwrap();
        let curve = sample_schedule_curve_24h(&cfg, now, 0, 5);
        assert_eq!(curve.sunrise_label.as_deref(), Some("07:00"));
        assert_eq!(curve.sunset_label.as_deref(), Some("18:30"));
    }

    #[test]
    fn static_mode_produces_flat_curve_and_only_day_handles() {
        let mut cfg = sample_manual_schedule();
        cfg.mode = ScheduleMode::Static;
        cfg.day_kelvin = 5000;
        cfg.day_brightness = 70;
        let now = Utc.with_ymd_and_hms(2026, 6, 15, 2, 15, 0).unwrap();

        let curve = sample_schedule_curve_24h(&cfg, now, 0, 30);
        assert_eq!(curve.phase_bands.len(), 1);
        assert_eq!(curve.phase_bands[0].phase, SolarPhase::Static);
        assert!(
            curve
                .samples
                .iter()
                .all(|s| (s.kelvin - 5000.0).abs() < 1e-3 && (s.brightness - 70.0).abs() < 1e-3)
        );
        assert_eq!(curve.handles.len(), 2);
        assert!(curve.handles.iter().all(|h| matches!(
            h.target,
            CurveDragTarget::DayKelvin | CurveDragTarget::DayBrightness
        )));
    }

    #[test]
    fn vertical_drag_updates_preview_only_and_emits_patch_only_on_release() {
        let cfg = sample_manual_schedule();
        let mut drag = ScheduleCurveDragTracker::new();
        assert!(!drag.is_active());

        // Start dragging Night Kelvin, move multiple times -> ZERO patches emitted until release.
        drag.begin_drag(CurveDragTarget::NightKelvin, &cfg);
        assert!(drag.is_active());

        drag.update_y_frac(1.0); // Bottom -> 1000K
        assert_eq!(drag.apply_preview(&cfg).night_kelvin, 1000);

        drag.update_y_frac(0.5); // Midpoint -> 5500K
        assert_eq!(drag.apply_preview(&cfg).night_kelvin, 5500);

        drag.update_y_frac(0.8); // 10000 - 0.8*9000 = 2800K
        assert_eq!(drag.apply_preview(&cfg).night_kelvin, 2800);

        // Release emits ONE minimal JSON Merge Patch with the final level.
        let patch = drag
            .release()
            .expect("changed value must emit patch on release");
        assert!(!drag.is_active());
        assert_eq!(patch["schedule"]["night_kelvin"], 2800);
        assert!(patch["schedule"].get("day_kelvin").is_none());

        // Dragging and releasing back on the original baseline value emits NO patch.
        drag.begin_drag(CurveDragTarget::DayBrightness, &cfg);
        drag.update_y_frac(brightness_to_y_frac(cfg.day_brightness));
        assert_eq!(drag.release(), None);

        // Canceling clears drag without emitting a patch.
        drag.begin_drag(CurveDragTarget::DayKelvin, &cfg);
        drag.update_y_frac(0.0);
        drag.cancel();
        assert!(!drag.is_active());
        assert_eq!(drag.release(), None);
    }

    #[test]
    fn coordinate_mapping_hit_testing_and_schedule_input_patches_validate_cleanly() {
        assert_eq!(y_frac_to_kelvin(0.0), 10_000);
        assert_eq!(y_frac_to_kelvin(1.0), 1_000);
        assert_eq!(y_frac_to_kelvin(-0.5), 10_000);
        assert_eq!(y_frac_to_kelvin(1.5), 1_000);

        assert_eq!(y_frac_to_brightness(0.0), 100);
        assert_eq!(y_frac_to_brightness(1.0), 0);
        assert!((kelvin_to_y_frac(5500) - 0.5).abs() < 1e-4);
        assert!((brightness_to_y_frac(50) - 0.5).abs() < 1e-4);

        let cfg = sample_manual_schedule();
        let now = Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0).unwrap();
        let curve = sample_schedule_curve_24h(&cfg, now, 0, 15);
        let day_k = curve
            .handles
            .iter()
            .find(|h| h.target == CurveDragTarget::DayKelvin)
            .expect("day kelvin handle");
        let hit = hit_test_curve_handle(
            &curve.handles,
            day_k.x_frac * 600.0 + 2.0,
            day_k.y_frac * 200.0 - 2.0,
            600.0,
            200.0,
            14.0,
        );
        assert_eq!(hit, Some(CurveDragTarget::DayKelvin));

        assert_eq!(parse_transition_minutes("45"), Ok(45));
        assert_eq!(parse_transition_minutes(" 180 "), Ok(180));
        assert!(parse_transition_minutes("181").is_err());
        assert!(parse_transition_minutes("-5").is_err());
        assert!(parse_transition_minutes("abc").is_err());

        let trans_patch = build_transition_minutes_patch(60);
        assert_eq!(trans_patch["schedule"]["transition_minutes"], 60);

        let hw_patch = build_schedule_hardware_brightness_patch(false);
        assert_eq!(hw_patch["schedule"]["schedule_hardware_brightness"], false);
    }

    #[test]
    fn transition_shaping_parsers_and_patches_validate_and_delegate() {
        assert_eq!(parse_transition_offset("0.5"), Ok(0.5));
        assert_eq!(parse_transition_offset(" 0 "), Ok(0.0));
        assert_eq!(parse_transition_offset("1"), Ok(1.0));
        assert!(parse_transition_offset("-0.1").is_err());
        assert!(parse_transition_offset("1.1").is_err());
        assert!(parse_transition_offset("abc").is_err());

        assert_eq!(parse_minute_offset("-180"), Ok(-180));
        assert_eq!(parse_minute_offset(" 30 "), Ok(30));
        assert!(parse_minute_offset("181").is_err());
        assert!(parse_minute_offset("-181").is_err());
        assert!(parse_minute_offset("1.5").is_err());

        // Legacy minutes apply clears the seconds override so the minutes
        // slider reflects the resolved duration again.
        let minutes_patch = build_transition_minutes_patch(30);
        assert_eq!(minutes_patch["schedule"]["transition_minutes"], 30);
        assert!(minutes_patch["schedule"]["transition_seconds"].is_null());

        let seconds_patch = build_transition_seconds_patch(20);
        assert_eq!(seconds_patch["schedule"]["transition_seconds"], 20);

        let offset_patch = build_transition_offset_patch(7.5);
        assert_eq!(offset_patch["schedule"]["transition_offset"], 1.0);

        let minute_patch = build_minute_offset_patch(-999);
        assert_eq!(
            minute_patch["schedule"]["minute_offset"],
            -MAX_MINUTE_OFFSET
        );
    }

    #[test]
    fn bedtime_fields_parse_and_patch_delegate() {
        let fields = parse_bedtime_fields("7:00", "7.5", "").expect("bedtime fields");
        assert_eq!(fields.wake_time.as_deref(), Some("07:00"));
        assert_eq!(fields.sleep_hours, 7.5);
        assert_eq!(fields.bedtime_kelvin, None);

        let off = parse_bedtime_fields("", "8", "2400").expect("bedtime off");
        assert_eq!(off.wake_time, None);
        assert_eq!(off.bedtime_kelvin, Some(2400));

        assert!(parse_bedtime_fields("25:00", "8", "").is_err());
        assert!(parse_bedtime_fields("07:00", "0.5", "").is_err());
        assert!(parse_bedtime_fields("07:00", "17", "").is_err());
        assert!(parse_bedtime_fields("07:00", "abc", "").is_err());
        assert!(parse_bedtime_fields("07:00", "8", "999").is_err());
        assert!(parse_bedtime_fields("07:00", "8", "10001").is_err());

        let patch = build_bedtime_patch(&fields);
        assert_eq!(patch["schedule"]["wake_time"], "07:00");
        assert_eq!(patch["schedule"]["sleep_hours"], 7.5);
        assert!(patch["schedule"]["bedtime_kelvin"].is_null());

        // The 24h curve shows the Bedtime band when a wake time is set.
        let mut cfg = sample_manual_schedule();
        cfg.wake_time = Some("07:00".to_string());
        cfg.bedtime_kelvin = Some(2400);
        let now = Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0).unwrap();
        let curve = sample_schedule_curve_24h(&cfg, now, 0, 15);
        assert!(
            curve
                .phase_bands
                .iter()
                .any(|band| band.phase == SolarPhase::Bedtime),
            "expected a Bedtime band in {:?}",
            curve
                .phase_bands
                .iter()
                .map(|b| b.phase)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn resolve_curve_drag_target_falls_back_to_plateaus_and_samples_solar_mode() {
        let mut solar_cfg = sample_manual_schedule();
        solar_cfg.mode = ScheduleMode::Solar;
        solar_cfg.latitude = Some(40.7128);
        solar_cfg.longitude = Some(-74.0060);
        // UTC 16:00 on 2026-06-15 in UTC-4 (EDT) is 12:00 local noon.
        let now = Utc.with_ymd_and_hms(2026, 6, 15, 16, 0, 0).unwrap();
        let solar_curve = sample_schedule_curve_24h(&solar_cfg, now, -4 * 3600, 15);
        assert_eq!(solar_curve.now_phase, SolarPhase::Day);
        assert!(
            solar_curve
                .phase_bands
                .iter()
                .any(|band| band.phase == SolarPhase::Night)
        );
        assert!(
            solar_curve
                .phase_bands
                .iter()
                .any(|band| matches!(band.phase, SolarPhase::SunriseTransition))
        );

        // Far vertically from handles (y_px = 190 / 200) resolves via phase band plateau.
        let day_temp = resolve_curve_drag_target(
            &solar_curve,
            ScheduleMode::Solar,
            CurveEditLayer::Temperature,
            CurveHitQuery {
                x_px: 300.0,
                y_px: 190.0,
                plot_width_px: 600.0,
                plot_height_px: 200.0,
                hit_radius_px: 14.0,
            },
        );
        assert_eq!(day_temp, Some(CurveDragTarget::DayKelvin));

        let night_temp = resolve_curve_drag_target(
            &solar_curve,
            ScheduleMode::Solar,
            CurveEditLayer::Temperature,
            CurveHitQuery {
                x_px: 20.0,
                y_px: 190.0,
                plot_width_px: 600.0,
                plot_height_px: 200.0,
                hit_radius_px: 14.0,
            },
        );
        assert_eq!(night_temp, Some(CurveDragTarget::NightKelvin));

        let night_bright = resolve_curve_drag_target(
            &solar_curve,
            ScheduleMode::Solar,
            CurveEditLayer::Brightness,
            CurveHitQuery {
                x_px: 20.0,
                y_px: 190.0,
                plot_width_px: 600.0,
                plot_height_px: 200.0,
                hit_radius_px: 14.0,
            },
        );
        assert_eq!(night_bright, Some(CurveDragTarget::NightBrightness));

        // Static mode always resolves to Day target for the active layer.
        assert_eq!(
            resolve_curve_drag_target(
                &solar_curve,
                ScheduleMode::Static,
                CurveEditLayer::Brightness,
                CurveHitQuery {
                    x_px: 20.0,
                    y_px: 190.0,
                    plot_width_px: 600.0,
                    plot_height_px: 200.0,
                    hit_radius_px: 14.0,
                },
            ),
            Some(CurveDragTarget::DayBrightness)
        );
    }

    #[test]
    fn curve_exposes_local_midnight_for_synthetic_preview_times() {
        let cfg = sample_manual_schedule();
        let now = Utc.with_ymd_and_hms(2026, 6, 15, 18, 0, 0).unwrap();
        let curve = sample_schedule_curve_24h(&cfg, now, 0, 15);
        assert_eq!(
            curve.local_midnight_utc,
            Utc.with_ymd_and_hms(2026, 6, 15, 0, 0, 0).unwrap()
        );
        // UTC-4: 16:00Z is local noon, so local midnight is 04:00Z the same day.
        let now_edt = Utc.with_ymd_and_hms(2026, 6, 15, 16, 0, 0).unwrap();
        let curve_edt = sample_schedule_curve_24h(&cfg, now_edt, -4 * 3600, 15);
        assert_eq!(
            curve_edt.local_midnight_utc,
            Utc.with_ymd_and_hms(2026, 6, 15, 4, 0, 0).unwrap()
        );
    }

    #[test]
    fn preview_tracker_enter_exit_escape_edit_and_tab_switch_semantics() {
        let midnight = Utc.with_ymd_and_hms(2026, 6, 15, 0, 0, 0).unwrap();
        let evening = midnight + Duration::minutes(1290);
        let mut tracker = SchedulePreviewTracker::new();
        assert!(!tracker.is_active());
        assert!(!tracker.exit_preview());
        assert!(!tracker.on_escape());
        assert!(!tracker.on_edit());
        assert!(!tracker.on_tab_switch());

        tracker.enter_preview(evening, 1290.0);
        assert!(tracker.is_previewing());
        assert!(!tracker.is_playing());
        assert_eq!(tracker.preview_at(), Some(evening));
        assert_eq!(tracker.minute_of_day(), Some(1290.0));
        assert_eq!(tracker.badge_label().as_deref(), Some("Previewing 21:30"));

        // Second click toggles off.
        assert!(!tracker.toggle_preview(evening, 1290.0));
        assert!(!tracker.is_active());
        assert_eq!(tracker.badge_label(), None);

        tracker.enter_preview(evening, 1290.0);
        assert!(tracker.on_escape());
        assert!(!tracker.is_active());

        tracker.enter_preview(evening, 1290.0);
        assert!(tracker.on_edit());
        assert!(!tracker.is_active());

        tracker.enter_preview(evening, 1290.0);
        assert!(tracker.on_tab_switch());
        assert!(!tracker.is_active());
    }

    #[test]
    fn playback_tracker_steps_five_minutes_to_completion_and_interrupts() {
        let midnight = Utc.with_ymd_and_hms(2026, 6, 15, 0, 0, 0).unwrap();
        let mut tracker = SchedulePreviewTracker::new();

        let first = tracker.start_playback(midnight);
        assert_eq!(first, midnight);
        assert!(tracker.is_playing());
        assert_eq!(tracker.playback_progress(), Some((0, PLAYBACK_TOTAL_STEPS)));
        assert_eq!(tracker.badge_label().as_deref(), Some("Playing 00:00 · 0%"));

        assert_eq!(
            tracker.advance_playback(),
            Some(midnight + Duration::minutes(5))
        );
        assert_eq!(tracker.playback_progress(), Some((1, PLAYBACK_TOTAL_STEPS)));
        assert_eq!(tracker.minute_of_day(), Some(5.0));

        // Advance through the remaining steps: steps 2..=287 are Some, the
        // 288th advance finishes playback and returns to idle.
        let mut last = None;
        for _ in 2..PLAYBACK_TOTAL_STEPS {
            last = tracker.advance_playback();
            assert!(last.is_some());
        }
        assert_eq!(last, Some(midnight + Duration::minutes(1435)));
        assert_eq!(tracker.advance_playback(), None);
        assert!(!tracker.is_active());
        assert_eq!(tracker.playback_progress(), None);

        // A curve click while playing interrupts playback (restore), it does
        // not enter a fresh preview at the clicked minute.
        let _ = tracker.start_playback(midnight);
        assert!(tracker.is_playing());
        let clicked = midnight + Duration::minutes(600);
        assert!(!tracker.toggle_preview(clicked, 600.0));
        assert!(!tracker.is_active());

        // Esc interrupts playback too.
        let _ = tracker.start_playback(midnight);
        assert!(tracker.on_escape());
        assert!(!tracker.is_active());
    }

    #[test]
    fn preview_tracker_syncs_to_daemon_inactive_report_without_staying_active() {
        let midnight = Utc.with_ymd_and_hms(2026, 6, 15, 0, 0, 0).unwrap();
        let evening = midnight + Duration::minutes(1290);
        let mut tracker = SchedulePreviewTracker::new();

        // Idle + daemon inactive: no transition.
        assert!(!tracker.sync_daemon_preview(false));
        assert!(!tracker.is_active());

        // Active preview + daemon still active: unchanged.
        tracker.enter_preview(evening, 1290.0);
        assert!(!tracker.sync_daemon_preview(true));
        assert!(tracker.is_previewing());
        assert_eq!(tracker.badge_label().as_deref(), Some("Previewing 21:30"));

        // Daemon reports inactive (externally cleared): force-exit.
        assert!(tracker.sync_daemon_preview(false));
        assert!(!tracker.is_active());
        assert_eq!(tracker.badge_label(), None);
        assert_eq!(tracker.preview_at(), None);
        // Playback advance after a forced exit cannot resurrect a step.
        assert_eq!(tracker.advance_playback(), None);

        // Playing + daemon inactive: force-exit, badge off.
        let _ = tracker.start_playback(midnight);
        assert!(tracker.is_playing());
        assert!(tracker.sync_daemon_preview(false));
        assert!(!tracker.is_active());
        assert_eq!(tracker.playback_progress(), None);
        assert_eq!(tracker.advance_playback(), None);

        // Playing + daemon active: playback continues untouched.
        let _ = tracker.start_playback(midnight);
        assert!(!tracker.sync_daemon_preview(true));
        assert!(tracker.is_playing());
        assert_eq!(
            tracker.advance_playback(),
            Some(midnight + Duration::minutes(5))
        );
    }

    #[test]
    fn curve_click_classification_and_minute_mapping_are_bounded() {
        assert!(is_curve_click(100.0, 100.0, 103.0, 102.0));
        assert!(is_curve_click(100.0, 100.0, 106.0, 100.0));
        assert!(!is_curve_click(100.0, 100.0, 120.0, 100.0));
        assert!(!is_curve_click(100.0, 100.0, 100.0, 90.0));

        assert_eq!(minute_of_day_from_x_frac(0.0), 0.0);
        assert!((minute_of_day_from_x_frac(0.5) - 720.0).abs() < 1e-4);
        assert_eq!(minute_of_day_from_x_frac(1.5), MINUTES_PER_DAY);
        assert_eq!(minute_of_day_from_x_frac(-1.0), 0.0);

        let midnight = Utc.with_ymd_and_hms(2026, 6, 15, 4, 0, 0).unwrap();
        assert_eq!(
            synthetic_time_from_minute(midnight, 1290.0),
            Utc.with_ymd_and_hms(2026, 6, 16, 1, 30, 0).unwrap()
        );
        assert_eq!(
            synthetic_time_from_minute(midnight, 2000.0),
            midnight + Duration::minutes(1440)
        );
        assert_eq!(synthetic_time_from_minute(midnight, -30.0), midnight);
    }

    #[test]
    fn day_night_numeric_levels_parse_and_build_single_patch() {
        let levels =
            parse_day_night_levels("6500", "3400", "80", "35").expect("valid day/night levels");
        assert_eq!(
            levels,
            DayNightLevels {
                day_kelvin: 6500,
                night_kelvin: 3400,
                day_brightness: 80,
                night_brightness: 35,
            }
        );

        let patch = build_day_night_levels_patch(&levels);
        assert_eq!(patch["schedule"]["day_kelvin"], 6500);
        assert_eq!(patch["schedule"]["night_kelvin"], 3400);
        assert_eq!(patch["schedule"]["day_brightness"], 80);
        assert_eq!(patch["schedule"]["night_brightness"], 35);

        // Boundary values are accepted.
        assert!(parse_day_night_levels("1000", "10000", "10", "100").is_ok());
        assert!(parse_day_night_levels(" 4500 ", " 3200 ", " 50 ", " 25 ").is_ok());
    }

    #[test]
    fn day_night_numeric_levels_reject_out_of_range_and_non_numeric() {
        for (dk, nk, db, nb) in [
            ("999", "3400", "80", "35"),      // kelvin below range
            ("10001", "3400", "80", "35"),    // kelvin above range
            ("6500", "500", "80", "35"),      // night kelvin below range
            ("6500", "3400", "9", "35"),      // brightness below range
            ("6500", "3400", "80", "101"),    // brightness above range
            ("warm", "3400", "80", "35"),     // non-numeric kelvin
            ("6500", "3400", "bright", "35"), // non-numeric brightness
            ("", "3400", "80", "35"),         // empty
            ("6500.5", "3400", "80", "35"),   // fractional
            ("6500", "3400", "80", "-5"),     // negative
        ] {
            assert!(
                parse_day_night_levels(dk, nk, db, nb).is_err(),
                "must reject ({dk}, {nk}, {db}, {nb})"
            );
        }
    }
}
