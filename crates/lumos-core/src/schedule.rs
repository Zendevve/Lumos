//! Cosine-eased circadian schedule evaluator supporting Solar, Manual, and Static modes.

use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime, NaiveTime, Utc};
use serde::{Deserialize, Serialize};

use crate::config::{ScheduleConfig, ScheduleMode};
use crate::solar::{SolarDayKind, calculate_solar_times};

/// High-level phase of the circadian cycle at the evaluated timestamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SolarPhase {
    Day,
    SunsetTransition,
    Night,
    SunriseTransition,
    PolarDay,
    PolarNight,
    Static,
    /// Wake-time Bedtime segment (#54): ramp-in, hold, or ramp-out
    /// described on [`evaluate_schedule`]. Only produced when
    /// `schedule.wake_time` is set, in Solar/Manual modes.
    Bedtime,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SolarEventKind {
    Sunrise,
    Sunset,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NextSolarEvent {
    pub kind: SolarEventKind,
    pub at: DateTime<Utc>,
    pub target_kelvin: u32,
}

/// Output of evaluating a [`ScheduleConfig`] at a specific timestamp.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScheduleEvaluation {
    pub phase: SolarPhase,
    pub kelvin: f64,
    pub brightness: f64,
    /// Blend factor in `0.0..=1.0`, where `0.0` is full day and `1.0` is full night.
    pub night_factor: f64,
    pub next_event: Option<NextSolarEvent>,
    /// Next upcoming sunrise strictly after the evaluated timestamp, regardless of whether
    /// the immediate `next_event` is sunrise or sunset.
    #[serde(default)]
    pub next_sunrise: Option<DateTime<Utc>>,
    /// True if `mode == Solar` lacked coordinates and fell back to manual times.
    pub used_manual_fallback: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SolarEventPoint {
    at: DateTime<Utc>,
    kind: SolarEventKind,
}

/// In-flight DST blend created when the UTC offset changes: subsequent
/// evaluations keep blending from `from_night_factor` (the pre-change
/// anchor) at the cosine-max-slope rate for `duration_seconds`, measured
/// from `started_at`, until that duration has elapsed — they do not step
/// to the raw target on the next stable-offset tick.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DstBlend {
    pub from_night_factor: f64,
    pub started_at: DateTime<Utc>,
    pub duration_seconds: u32,
}

/// Previous-evaluation context for DST smoothing in
/// [`evaluate_schedule_with_context`]. Carries the previous injected UTC
/// offset, evaluation timestamp, and resulting night factor; a bare
/// previous offset is not enough to rate-limit because the allowed change
/// needs the elapsed time since the previous evaluation. After an offset
/// change it also retains the [`DstBlend`] anchor (see
/// [`Self::successor`]) so later stable-offset ticks keep blending until
/// the blend duration elapses.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScheduleEvalContext {
    pub utc_offset_seconds: i32,
    pub at: DateTime<Utc>,
    pub night_factor: f64,
    pub blend: Option<DstBlend>,
}

impl ScheduleEvalContext {
    #[must_use]
    pub fn new(
        at: DateTime<Utc>,
        utc_offset_seconds: i32,
        evaluation: &ScheduleEvaluation,
    ) -> Self {
        Self {
            utc_offset_seconds: utc_offset_seconds.clamp(-86_400, 86_400),
            at,
            night_factor: evaluation.night_factor.clamp(0.0, 1.0),
            blend: None,
        }
    }

    /// Builds the context for the *next* evaluation, retaining the DST
    /// blend across ticks: an offset change against `previous` anchors a
    /// new blend at the previous factor/time with the config's resolved
    /// duration; the same offset carries an in-flight blend until its
    /// duration has elapsed (then it clears). A zero resolved duration,
    /// a non-monotonic timestamp, or a window already fully elapsed
    /// produces no blend — stable-offset/no-change behaviour is raw.
    #[must_use]
    pub fn successor(
        previous: Option<&Self>,
        at: DateTime<Utc>,
        utc_offset_seconds: i32,
        config: &ScheduleConfig,
        evaluation: &ScheduleEvaluation,
    ) -> Self {
        let clamped_offset = utc_offset_seconds.clamp(-86_400, 86_400);
        let duration_seconds = config.resolved_transition_seconds();
        let blend = if duration_seconds == 0 {
            None
        } else {
            match previous {
                Some(prev) if prev.utc_offset_seconds != clamped_offset => {
                    let candidate = DstBlend {
                        from_night_factor: prev.night_factor.clamp(0.0, 1.0),
                        started_at: prev.at,
                        duration_seconds,
                    };
                    blend_active(candidate, at).then_some(candidate)
                }
                Some(prev) => prev.blend.filter(|candidate| blend_active(*candidate, at)),
                None => None,
            }
        };
        Self {
            utc_offset_seconds: clamped_offset,
            at,
            night_factor: evaluation.night_factor.clamp(0.0, 1.0),
            blend,
        }
    }
}

/// True while `at` is within `[started_at, started_at + duration)`.
fn blend_active(blend: DstBlend, at: DateTime<Utc>) -> bool {
    blend.duration_seconds > 0
        && at >= blend.started_at
        && at - blend.started_at < Duration::seconds(i64::from(blend.duration_seconds))
}

/// Evaluates `config` deterministically at `now` using timezone offset `utc_offset_seconds`.
pub fn evaluate_schedule(
    config: &ScheduleConfig,
    now: DateTime<Utc>,
    utc_offset_seconds: i32,
) -> ScheduleEvaluation {
    evaluate_schedule_inner(config, now, utc_offset_seconds)
}

/// Like [`evaluate_schedule`], but when `previous` is present and its
/// injected UTC offset differs from the current one (a DST-style offset
/// change), the night-factor change (and therefore kelvin/brightness) is
/// rate-limited to the transition-smoothed rate
/// `pi/2 * elapsed / resolved_duration` — the maximum slope of the cosine
/// easing — instead of stepping. The blend persists across subsequent
/// stable-offset ticks via [`ScheduleEvalContext::blend`] (anchored at
/// the pre-change factor/time/duration): evaluations keep blending from
/// that anchor until the anchored duration has elapsed, at which point
/// the raw evaluation returns (and [`ScheduleEvalContext::successor`]
/// clears the blend). A stable offset with no blend in flight, no
/// context, a zero resolved duration, or a non-monotonic timestamp
/// returns the raw evaluation unchanged. Phase and next-event fields
/// always describe the raw (current-offset) schedule.
pub fn evaluate_schedule_with_context(
    config: &ScheduleConfig,
    now: DateTime<Utc>,
    utc_offset_seconds: i32,
    previous: Option<&ScheduleEvalContext>,
) -> ScheduleEvaluation {
    let mut evaluation = evaluate_schedule_inner(config, now, utc_offset_seconds);
    let Some(previous) = previous else {
        return evaluation;
    };
    let clamped_offset = utc_offset_seconds.clamp(-86_400, 86_400);
    let duration_seconds = config.resolved_transition_seconds();
    if duration_seconds == 0 {
        return evaluation;
    }
    // Anchor selection: an in-flight blend on a stable offset keeps its
    // original anchor; a fresh offset change (including one landing
    // mid-blend) re-anchors at the last evaluated factor/time.
    let (anchor_night_factor, anchor_at, anchor_duration_seconds) = match previous.blend {
        Some(blend)
            if blend.duration_seconds > 0
                && previous.utc_offset_seconds.clamp(-86_400, 86_400) == clamped_offset =>
        {
            (
                blend.from_night_factor,
                blend.started_at,
                blend.duration_seconds,
            )
        }
        _ if previous.utc_offset_seconds.clamp(-86_400, 86_400) != clamped_offset => {
            (previous.night_factor, previous.at, duration_seconds)
        }
        _ => return evaluation,
    };
    if !blend_active(
        DstBlend {
            from_night_factor: anchor_night_factor,
            started_at: anchor_at,
            duration_seconds: anchor_duration_seconds,
        },
        now,
    ) {
        // Window already elapsed (>= duration) or non-monotonic: raw.
        // (Elapsed == 0 is inside the window and handled below with
        // allowed == 0.)
        return evaluation;
    }
    let elapsed_ns = (now - anchor_at).num_nanoseconds().unwrap_or(i64::MIN);
    if elapsed_ns < 0 {
        return evaluation;
    }
    let allowed = ((std::f64::consts::PI / 2.0) * (elapsed_ns as f64 / 1_000_000_000.0)
        / f64::from(anchor_duration_seconds))
    .min(1.0);
    let prev_night_factor = anchor_night_factor.clamp(0.0, 1.0);
    let smoothed = evaluation
        .night_factor
        .clamp(prev_night_factor - allowed, prev_night_factor + allowed);
    if smoothed != evaluation.night_factor {
        // Preserve any Bedtime kelvin offset (#54): the raw kelvin may sit
        // below/above the day-night lerp during a Bedtime segment while
        // `night_factor` stays clamped to `0..=1`. Recomputing from the
        // smoothed factor alone would drop that offset until catch-up.
        let bedtime_delta = evaluation.kelvin
            - lerp(
                f64::from(config.day_kelvin),
                f64::from(config.night_kelvin),
                evaluation.night_factor,
            );
        evaluation.night_factor = smoothed;
        evaluation.kelvin = lerp(
            f64::from(config.day_kelvin),
            f64::from(config.night_kelvin),
            smoothed,
        ) + bedtime_delta;
        evaluation.brightness = lerp(
            f64::from(config.day_brightness),
            f64::from(config.night_brightness),
            smoothed,
        );
    }
    evaluation
}

fn evaluate_schedule_inner(
    config: &ScheduleConfig,
    now: DateTime<Utc>,
    utc_offset_seconds: i32,
) -> ScheduleEvaluation {
    let utc_offset_seconds = utc_offset_seconds.clamp(-86_400, 86_400);
    let day_kelvin = f64::from(config.day_kelvin);
    let night_kelvin = f64::from(config.night_kelvin);
    let day_brightness = f64::from(config.day_brightness);
    let night_brightness = f64::from(config.night_brightness);

    if config.mode == ScheduleMode::Static {
        return ScheduleEvaluation {
            phase: SolarPhase::Static,
            kelvin: day_kelvin,
            brightness: day_brightness,
            night_factor: 0.0,
            next_event: None,
            next_sunrise: None,
            used_manual_fallback: false,
        };
    }

    let local_now = now + Duration::seconds(i64::from(utc_offset_seconds));
    let local_date = local_now.date_naive();
    let days = [
        local_date - Duration::days(1),
        local_date,
        local_date + Duration::days(1),
    ];

    let mut used_manual_fallback = false;
    let mut events = Vec::with_capacity(6);
    let mut today_kind = SolarDayKind::Normal;

    match (config.mode, config.latitude, config.longitude) {
        (ScheduleMode::Solar, Some(lat), Some(lon)) => {
            for (idx, d) in days.iter().enumerate() {
                let times = calculate_solar_times(*d, utc_offset_seconds, lat, lon);
                if idx == 1 {
                    today_kind = times.day_kind;
                }
                if let Some(sr) = times.sunrise {
                    events.push(SolarEventPoint {
                        at: sr,
                        kind: SolarEventKind::Sunrise,
                    });
                }
                if let Some(ss) = times.sunset {
                    events.push(SolarEventPoint {
                        at: ss,
                        kind: SolarEventKind::Sunset,
                    });
                }
            }
        }
        (ScheduleMode::Solar, _, _) | (ScheduleMode::Manual, _, _) => {
            if config.mode == ScheduleMode::Solar {
                used_manual_fallback = true;
            }
            let sr_time = config
                .parsed_manual_sunrise()
                .unwrap_or_else(|_| NaiveTime::from_hms_opt(6, 30, 0).expect("valid time"));
            let ss_time = config
                .parsed_manual_sunset()
                .unwrap_or_else(|_| NaiveTime::from_hms_opt(18, 0, 0).expect("valid time"));

            if sr_time == ss_time {
                let mut evaluation = ScheduleEvaluation {
                    phase: SolarPhase::Static,
                    kelvin: day_kelvin,
                    brightness: day_brightness,
                    night_factor: 0.0,
                    next_event: None,
                    next_sunrise: None,
                    used_manual_fallback,
                };
                apply_bedtime(config, now, utc_offset_seconds, local_date, &mut evaluation);
                return evaluation;
            }

            for d in days {
                let sr_dt = local_to_utc(d, sr_time, utc_offset_seconds);
                let ss_date = if ss_time > sr_time {
                    d
                } else {
                    d + Duration::days(1)
                };
                let ss_dt = local_to_utc(ss_date, ss_time, utc_offset_seconds);
                events.push(SolarEventPoint {
                    at: sr_dt,
                    kind: SolarEventKind::Sunrise,
                });
                events.push(SolarEventPoint {
                    at: ss_dt,
                    kind: SolarEventKind::Sunset,
                });
            }
        }
        (ScheduleMode::Static, _, _) => unreachable!(),
    }

    events.sort_by_key(|e| e.at);

    // Minute offset shifts every event in absolute time, so next_event /
    // next_sunrise and any countdown derived from them stay consistent
    // with the shifted schedule (unlike displacing `now`, which would
    // leave next_event pointing at unshifted times).
    let minute_offset = config.resolved_minute_offset();
    if minute_offset != 0 {
        let shift = Duration::minutes(i64::from(minute_offset));
        for event in &mut events {
            event.at += shift;
        }
    }

    if events.is_empty() {
        let (phase, night_factor) = match today_kind {
            SolarDayKind::PolarNight => (SolarPhase::PolarNight, 1.0),
            SolarDayKind::PolarDay | SolarDayKind::Normal => (SolarPhase::PolarDay, 0.0),
        };
        let mut evaluation = ScheduleEvaluation {
            phase,
            kelvin: lerp(day_kelvin, night_kelvin, night_factor),
            brightness: lerp(day_brightness, night_brightness, night_factor),
            night_factor,
            next_event: None,
            next_sunrise: None,
            used_manual_fallback,
        };
        // Polar plateaus have no solar events, but the sleep window is
        // still computable from wake/sleep_hours vs now: Bedtime covers
        // polar day and polar night too (only Static bypasses it).
        apply_bedtime(config, now, utc_offset_seconds, local_date, &mut evaluation);
        return evaluation;
    }

    let duration_ns = i64::from(config.resolved_transition_seconds()) * 1_000_000_000;
    let (phase, night_factor) = eval_from_events(
        &events,
        now,
        duration_ns,
        config.resolved_transition_offset(),
        today_kind,
    );

    let next_event = events
        .iter()
        .find(|ev| ev.at > now)
        .map(|ev| NextSolarEvent {
            kind: ev.kind,
            at: ev.at,
            target_kelvin: match ev.kind {
                SolarEventKind::Sunrise => config.day_kelvin,
                SolarEventKind::Sunset => config.night_kelvin,
            },
        });
    let next_sunrise = events
        .iter()
        .find(|ev| ev.kind == SolarEventKind::Sunrise && ev.at > now)
        .map(|ev| ev.at);

    let mut evaluation = ScheduleEvaluation {
        phase,
        kelvin: lerp(day_kelvin, night_kelvin, night_factor),
        brightness: lerp(day_brightness, night_brightness, night_factor),
        night_factor,
        next_event,
        next_sunrise,
        used_manual_fallback,
    };
    apply_bedtime(config, now, utc_offset_seconds, local_date, &mut evaluation);
    evaluation
}

/// Applies the wake-time Bedtime segment (#54) on top of the base
/// Solar/Manual evaluation. Window choice (documented semantics):
///
/// - Sleep start is `wake - sleep_hours` (both shifted by
///   `minute_offset`, like every other schedule event).
/// - Ramp-in runs over the resolved transition duration *ending at*
///   sleep start: `[sleep_start - D, sleep_start)`, blending the base
///   kelvin at `now` toward the resolved bedtime kelvin.
/// - Hold runs `[sleep_start, wake)` at the bedtime kelvin.
/// - Ramp-out runs `[wake, wake + D)`, blending the bedtime kelvin back
///   toward the base kelvin at `now` (so a sunrise already under way is
///   joined smoothly rather than stepped to).
/// - `D == 0` collapses both ramps: an instant step at sleep start, and
///   the base schedule resumes exactly at wake.
///
/// Brightness and `next_event`/`next_sunrise` are untouched (bedtime
/// boundaries are not schedule events). `night_factor` is re-derived as
/// the day-night equivalent of the blended kelvin, clamped to `0..=1`.
/// Unset (or unparseable) `wake_time` leaves the evaluation untouched.
/// This runs on every non-Static path — manual/solar events, the polar
/// (no-events) plateaus, and the degenerate `sunrise == sunset` return —
/// so only Static mode bypasses Bedtime.
fn apply_bedtime(
    config: &ScheduleConfig,
    now: DateTime<Utc>,
    utc_offset_seconds: i32,
    local_date: NaiveDate,
    evaluation: &mut ScheduleEvaluation,
) {
    if config.mode == ScheduleMode::Static {
        return;
    }
    let Some(target_kelvin) = bedtime_target_kelvin(
        config,
        now,
        utc_offset_seconds,
        local_date,
        evaluation.kelvin,
    ) else {
        return;
    };
    let day_kelvin = f64::from(config.day_kelvin);
    let night_kelvin = f64::from(config.night_kelvin);
    evaluation.phase = SolarPhase::Bedtime;
    evaluation.kelvin = target_kelvin;
    if day_kelvin != night_kelvin {
        evaluation.night_factor =
            ((day_kelvin - target_kelvin) / (day_kelvin - night_kelvin)).clamp(0.0, 1.0);
    }
}

fn bedtime_target_kelvin(
    config: &ScheduleConfig,
    now: DateTime<Utc>,
    utc_offset_seconds: i32,
    local_date: NaiveDate,
    base_kelvin: f64,
) -> Option<f64> {
    let wake_time = config.parsed_wake_time().ok().flatten()?;
    let bedtime_kelvin = f64::from(config.resolved_bedtime_kelvin());
    let duration_ns = i64::from(config.resolved_transition_seconds()) * 1_000_000_000;
    let sleep_duration =
        Duration::milliseconds((config.resolved_sleep_hours() * 3_600_000.0).round() as i64);
    let shift = Duration::minutes(i64::from(config.resolved_minute_offset()));

    // Precedence when oversized durations make windows overlap: a hold
    // beats any ramp, and a ramp-in (next bedtime approaching) beats a
    // ramp-out (previous bedtime expiring).
    let mut best: Option<(u8, f64)> = None;
    for delta_days in [-1, 0, 1] {
        let wake_date = local_date + Duration::days(delta_days);
        let wake = local_to_utc(wake_date, wake_time, utc_offset_seconds) + shift;
        let sleep_start = wake - sleep_duration;
        let candidate: Option<(u8, f64)> = if duration_ns > 0
            && (sleep_start - Duration::nanoseconds(duration_ns)..sleep_start).contains(&now)
        {
            let ramp_start = sleep_start - Duration::nanoseconds(duration_ns);
            let u = ((now - ramp_start).num_nanoseconds().unwrap_or(0) as f64 / duration_ns as f64)
                .clamp(0.0, 1.0);
            Some((2, lerp(base_kelvin, bedtime_kelvin, smooth_cosine(u))))
        } else if (sleep_start..wake).contains(&now) {
            Some((3, bedtime_kelvin))
        } else if duration_ns > 0
            && (wake..wake + Duration::nanoseconds(duration_ns)).contains(&now)
        {
            let u = ((now - wake).num_nanoseconds().unwrap_or(0) as f64 / duration_ns as f64)
                .clamp(0.0, 1.0);
            Some((1, lerp(bedtime_kelvin, base_kelvin, smooth_cosine(u))))
        } else {
            None
        };
        if let Some(candidate) = candidate
            && candidate.0 >= best.map_or(0, |(rank, _)| rank)
        {
            best = Some(candidate);
        }
    }
    best.map(|(_, kelvin)| kelvin)
}

fn eval_from_events(
    events: &[SolarEventPoint],
    now: DateTime<Utc>,
    duration_ns: i64,
    transition_offset: f64,
    today_kind: SolarDayKind,
) -> (SolarPhase, f64) {
    // `transition_offset` is the fraction of the window on the day side of
    // the event: for sunrise the day side is after the event, for sunset
    // before it (mirrored). At 0.5 both sides get duration/2, reproducing
    // the legacy centred windows exactly. Each side is clamped separately
    // to half the gap to the neighbouring event so windows never overlap.
    let offset = transition_offset.clamp(0.0, 1.0);
    for (idx, ev) in events.iter().enumerate() {
        let left_gap_ns = if idx > 0 {
            (ev.at - events[idx - 1].at)
                .num_nanoseconds()
                .unwrap_or(i64::MAX)
                / 2
        } else {
            duration_ns
        };
        let right_gap_ns = if idx + 1 < events.len() {
            (events[idx + 1].at - ev.at)
                .num_nanoseconds()
                .unwrap_or(i64::MAX)
                / 2
        } else {
            duration_ns
        };

        let (before_frac, after_frac) = match ev.kind {
            SolarEventKind::Sunrise => (1.0 - offset, offset),
            SolarEventKind::Sunset => (offset, 1.0 - offset),
        };
        let before_ns = ((duration_ns as f64 * before_frac) as i64)
            .min(left_gap_ns)
            .max(0);
        let after_ns = ((duration_ns as f64 * after_frac) as i64)
            .min(right_gap_ns)
            .max(0);
        let total_ns = before_ns + after_ns;
        if total_ns > 0 {
            let start = ev.at - Duration::nanoseconds(before_ns);
            let end = ev.at + Duration::nanoseconds(after_ns);
            if (start..=end).contains(&now) {
                let elapsed_ns = (now - start).num_nanoseconds().unwrap_or(0) as f64;
                let u = (elapsed_ns / total_ns as f64).clamp(0.0, 1.0);
                let eased = smooth_cosine(u);
                return match ev.kind {
                    SolarEventKind::Sunset => (SolarPhase::SunsetTransition, eased),
                    SolarEventKind::Sunrise => (SolarPhase::SunriseTransition, 1.0 - eased),
                };
            }
        }
    }

    // Not inside any transition window — determine surrounding plateau.
    let prev = events.iter().rfind(|ev| ev.at <= now);
    match prev {
        Some(ev) => match ev.kind {
            SolarEventKind::Sunrise => {
                if today_kind == SolarDayKind::PolarDay {
                    (SolarPhase::PolarDay, 0.0)
                } else {
                    (SolarPhase::Day, 0.0)
                }
            }
            SolarEventKind::Sunset => {
                if today_kind == SolarDayKind::PolarNight {
                    (SolarPhase::PolarNight, 1.0)
                } else {
                    (SolarPhase::Night, 1.0)
                }
            }
        },
        None => match today_kind {
            SolarDayKind::PolarDay => (SolarPhase::PolarDay, 0.0),
            SolarDayKind::PolarNight => (SolarPhase::PolarNight, 1.0),
            SolarDayKind::Normal => match events[0].kind {
                // Before the first sunrise in our window -> still night
                SolarEventKind::Sunrise => (SolarPhase::Night, 1.0),
                // Before the first sunset in our window -> still day
                SolarEventKind::Sunset => (SolarPhase::Day, 0.0),
            },
        },
    }
}

/// Smooth half-cosine easing in `0.0..=1.0` with zero slope at endpoints.
pub fn smooth_cosine(u: f64) -> f64 {
    let clamped = u.clamp(0.0, 1.0);
    0.5 * (1.0 - (std::f64::consts::PI * clamped).cos())
}

fn lerp(a: f64, b: f64, t: f64) -> f64 {
    a + (b - a) * t
}

fn local_to_utc(
    local_date: NaiveDate,
    local_time: NaiveTime,
    utc_offset_seconds: i32,
) -> DateTime<Utc> {
    let local_dt = NaiveDateTime::new(local_date, local_time);
    (local_dt - Duration::seconds(i64::from(utc_offset_seconds))).and_utc()
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    fn manual_config() -> ScheduleConfig {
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
            night_brightness: 30,
            schedule_hardware_brightness: true,
            couple_warmth_to_backlight: false,
        }
    }

    #[test]
    fn manual_schedule_evaluates_day_sunset_night_sunrise_smoothly() {
        let cfg = manual_config();
        let offset = 0;

        let midday = Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0).unwrap();
        let day_eval = evaluate_schedule(&cfg, midday, offset);
        assert_eq!(day_eval.phase, SolarPhase::Day);
        assert!((day_eval.kelvin - 6500.0).abs() < 1e-6);
        assert!((day_eval.brightness - 80.0).abs() < 1e-6);
        assert_eq!(
            day_eval.next_event.as_ref().map(|e| e.kind),
            Some(SolarEventKind::Sunset)
        );

        // Exact sunset = midpoint of 60m transition -> night_factor == 0.5
        let at_sunset = Utc.with_ymd_and_hms(2026, 6, 15, 18, 0, 0).unwrap();
        let ss_eval = evaluate_schedule(&cfg, at_sunset, offset);
        assert_eq!(ss_eval.phase, SolarPhase::SunsetTransition);
        assert!((ss_eval.night_factor - 0.5).abs() < 1e-6);
        assert!((ss_eval.kelvin - 4850.0).abs() < 1e-3);

        let midnight = Utc.with_ymd_and_hms(2026, 6, 15, 23, 59, 0).unwrap();
        let night_eval = evaluate_schedule(&cfg, midnight, offset);
        assert_eq!(night_eval.phase, SolarPhase::Night);
        assert!((night_eval.kelvin - 3200.0).abs() < 1e-6);
        assert!((night_eval.brightness - 30.0).abs() < 1e-6);
        assert_eq!(
            night_eval.next_event.as_ref().map(|e| e.kind),
            Some(SolarEventKind::Sunrise)
        );

        // Exact sunrise = midpoint of 60m transition -> night_factor == 0.5
        let at_sunrise = Utc.with_ymd_and_hms(2026, 6, 16, 6, 30, 0).unwrap();
        let sr_eval = evaluate_schedule(&cfg, at_sunrise, offset);
        assert_eq!(sr_eval.phase, SolarPhase::SunriseTransition);
        assert!((sr_eval.night_factor - 0.5).abs() < 1e-6);
    }

    #[test]
    fn continuous_across_midnight_and_overlapping_short_day() {
        // Short 40-minute day with 180-minute requested transition: windows must not jump!
        let mut cfg = manual_config();
        cfg.manual_sunrise = "11:40".to_string();
        cfg.manual_sunset = "12:20".to_string();
        cfg.transition_minutes = 180;

        let mut prev_kelvin: Option<f64> = None;
        let start = Utc.with_ymd_and_hms(2026, 12, 21, 0, 0, 0).unwrap();
        for min in 0..=1440 {
            let now = start + Duration::minutes(min);
            let eval = evaluate_schedule(&cfg, now, 0);
            assert!((0.0..=1.0).contains(&eval.night_factor));
            if let Some(prev) = prev_kelvin {
                assert!(
                    (eval.kelvin - prev).abs() < 200.0,
                    "discontinuous jump at min {min}: {prev} -> {}",
                    eval.kelvin
                );
            }
            prev_kelvin = Some(eval.kelvin);
        }
    }

    #[test]
    fn night_shift_inverted_manual_times_work_across_midnight() {
        let mut cfg = manual_config();
        cfg.manual_sunrise = "18:00".to_string();
        cfg.manual_sunset = "06:00".to_string();
        cfg.transition_minutes = 30;

        let midnight = Utc.with_ymd_and_hms(2026, 6, 15, 0, 0, 0).unwrap();
        let eval_mid = evaluate_schedule(&cfg, midnight, 0);
        assert_eq!(eval_mid.phase, SolarPhase::Day);

        let noon = Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0).unwrap();
        let eval_noon = evaluate_schedule(&cfg, noon, 0);
        assert_eq!(eval_noon.phase, SolarPhase::Night);
    }

    #[test]
    fn solar_polar_day_and_polar_night_hold_appropriate_extremes() {
        let cfg = ScheduleConfig {
            mode: ScheduleMode::Solar,
            latitude: Some(71.0),
            longitude: Some(25.0),
            day_kelvin: 6500,
            night_kelvin: 3200,
            ..ScheduleConfig::default()
        };

        let summer_midnight = Utc.with_ymd_and_hms(2026, 6, 21, 22, 0, 0).unwrap();
        let summer_eval = evaluate_schedule(&cfg, summer_midnight, 2 * 3600);
        assert_eq!(summer_eval.phase, SolarPhase::PolarDay);
        assert!((summer_eval.kelvin - 6500.0).abs() < 1e-6);
        assert!(summer_eval.next_event.is_none());

        let winter_noon = Utc.with_ymd_and_hms(2026, 12, 21, 11, 0, 0).unwrap();
        let winter_eval = evaluate_schedule(&cfg, winter_noon, 3600);
        assert_eq!(winter_eval.phase, SolarPhase::PolarNight);
        assert!((winter_eval.kelvin - 3200.0).abs() < 1e-6);
        assert!(winter_eval.next_event.is_none());
    }

    #[test]
    fn static_mode_and_missing_coords_fallback_behave_predictably() {
        let mut cfg = manual_config();
        cfg.mode = ScheduleMode::Static;
        let night = Utc.with_ymd_and_hms(2026, 6, 15, 23, 0, 0).unwrap();
        let eval = evaluate_schedule(&cfg, night, 0);
        assert_eq!(eval.phase, SolarPhase::Static);
        assert!((eval.kelvin - 6500.0).abs() < 1e-6);

        cfg.mode = ScheduleMode::Solar;
        cfg.latitude = None;
        let fallback_eval = evaluate_schedule(&cfg, night, 0);
        assert!(fallback_eval.used_manual_fallback);
        assert_eq!(fallback_eval.phase, SolarPhase::Night);
    }

    #[test]
    fn polar_day_entry_and_exit_boundaries_never_drop_to_night() {
        let cfg = ScheduleConfig {
            mode: ScheduleMode::Solar,
            latitude: Some(69.6492),
            longitude: Some(18.9553),
            day_kelvin: 6500,
            night_kelvin: 3200,
            ..ScheduleConfig::default()
        };

        // 2026-05-18 12:00 local (10:00 UTC) — first full polar day after May 17/18 midnight dip
        let enter_noon = Utc.with_ymd_and_hms(2026, 5, 18, 10, 0, 0).unwrap();
        let enter_eval = evaluate_schedule(&cfg, enter_noon, 2 * 3600);
        assert_eq!(enter_eval.phase, SolarPhase::PolarDay);
        assert!((enter_eval.night_factor - 0.0).abs() < 1e-9);

        // 2026-07-25 12:00 local (10:00 UTC) — last polar day before sunset after midnight
        let exit_noon = Utc.with_ymd_and_hms(2026, 7, 25, 10, 0, 0).unwrap();
        let exit_eval = evaluate_schedule(&cfg, exit_noon, 2 * 3600);
        assert_eq!(exit_eval.phase, SolarPhase::PolarDay);
        assert!((exit_eval.night_factor - 0.0).abs() < 1e-9);
    }

    #[test]
    fn next_sunrise_is_populated_even_during_daytime() {
        let cfg = manual_config();
        let afternoon = Utc.with_ymd_and_hms(2026, 6, 15, 14, 0, 0).unwrap();
        let eval = evaluate_schedule(&cfg, afternoon, 0);
        assert_eq!(
            eval.next_event.as_ref().map(|e| e.kind),
            Some(SolarEventKind::Sunset)
        );
        assert_eq!(
            eval.next_sunrise,
            Some(Utc.with_ymd_and_hms(2026, 6, 16, 6, 30, 0).unwrap())
        );
    }

    #[test]
    fn transition_seconds_take_precedence_over_legacy_minutes_and_zero_is_instant() {
        let mut cfg = manual_config();
        cfg.transition_minutes = 60;
        cfg.transition_seconds = Some(120);

        let before = Utc.with_ymd_and_hms(2026, 6, 15, 17, 58, 0).unwrap();
        let before_eval = evaluate_schedule(&cfg, before, 0);
        assert_eq!(before_eval.phase, SolarPhase::Day);

        let at_sunset = Utc.with_ymd_and_hms(2026, 6, 15, 18, 0, 0).unwrap();
        let sunset_eval = evaluate_schedule(&cfg, at_sunset, 0);
        assert_eq!(sunset_eval.phase, SolarPhase::SunsetTransition);
        assert!((sunset_eval.night_factor - 0.5).abs() < 1e-6);

        let after = Utc.with_ymd_and_hms(2026, 6, 15, 18, 1, 0).unwrap();
        let after_eval = evaluate_schedule(&cfg, after, 0);
        assert_eq!(after_eval.phase, SolarPhase::SunsetTransition);
        assert!((after_eval.night_factor - 1.0).abs() < 1e-6);

        let settled = Utc.with_ymd_and_hms(2026, 6, 15, 18, 2, 0).unwrap();
        assert_eq!(evaluate_schedule(&cfg, settled, 0).phase, SolarPhase::Night);

        cfg.transition_seconds = Some(0);
        let just_before = Utc.with_ymd_and_hms(2026, 6, 15, 17, 59, 0).unwrap();
        assert_eq!(
            evaluate_schedule(&cfg, just_before, 0).phase,
            SolarPhase::Day
        );
        assert_eq!(
            evaluate_schedule(&cfg, at_sunset, 0).phase,
            SolarPhase::Night
        );
        assert!((evaluate_schedule(&cfg, at_sunset, 0).night_factor - 1.0).abs() < 1e-6);
    }

    #[test]
    fn transition_offset_zero_ends_sunrise_at_event_and_mirrors_sunset() {
        let mut cfg = manual_config();
        cfg.transition_offset = 0.0;

        // Sunrise window is [05:30, 06:30] (ends at the event).
        for (h, m, phase, nf) in [
            (5, 29, SolarPhase::Night, 1.0),
            (5, 30, SolarPhase::SunriseTransition, 1.0),
            (6, 0, SolarPhase::SunriseTransition, 0.5),
            (6, 30, SolarPhase::SunriseTransition, 0.0),
            (6, 31, SolarPhase::Day, 0.0),
        ] {
            let now = Utc.with_ymd_and_hms(2026, 6, 16, h, m, 0).unwrap();
            let eval = evaluate_schedule(&cfg, now, 0);
            assert_eq!(eval.phase, phase, "sunrise side at {h}:{m:02}");
            assert!((eval.night_factor - nf).abs() < 1e-6, "at {h}:{m:02}");
        }

        // Sunset mirrored window is [18:00, 19:00] (starts at the event).
        for (h, m, phase, nf) in [
            (17, 59, SolarPhase::Day, 0.0),
            (18, 0, SolarPhase::SunsetTransition, 0.0),
            (18, 30, SolarPhase::SunsetTransition, 0.5),
            (19, 0, SolarPhase::SunsetTransition, 1.0),
            (19, 1, SolarPhase::Night, 1.0),
        ] {
            let now = Utc.with_ymd_and_hms(2026, 6, 15, h, m, 0).unwrap();
            let eval = evaluate_schedule(&cfg, now, 0);
            assert_eq!(eval.phase, phase, "sunset side at {h}:{m:02}");
            assert!((eval.night_factor - nf).abs() < 1e-6, "at {h}:{m:02}");
        }
    }

    #[test]
    fn transition_offset_one_starts_sunrise_at_event_and_mirrors_sunset() {
        let mut cfg = manual_config();
        cfg.transition_offset = 1.0;

        // Sunrise window is [06:30, 07:30] (starts at the event).
        for (h, m, phase, nf) in [
            (6, 29, SolarPhase::Night, 1.0),
            (6, 30, SolarPhase::SunriseTransition, 1.0),
            (7, 0, SolarPhase::SunriseTransition, 0.5),
            (7, 30, SolarPhase::SunriseTransition, 0.0),
            (7, 31, SolarPhase::Day, 0.0),
        ] {
            let now = Utc.with_ymd_and_hms(2026, 6, 16, h, m, 0).unwrap();
            let eval = evaluate_schedule(&cfg, now, 0);
            assert_eq!(eval.phase, phase, "sunrise side at {h}:{m:02}");
            assert!((eval.night_factor - nf).abs() < 1e-6, "at {h}:{m:02}");
        }

        // Sunset mirrored window is [17:00, 18:00] (ends at the event).
        for (h, m, phase, nf) in [
            (16, 59, SolarPhase::Day, 0.0),
            (17, 0, SolarPhase::SunsetTransition, 0.0),
            (17, 30, SolarPhase::SunsetTransition, 0.5),
            (18, 0, SolarPhase::SunsetTransition, 1.0),
            (18, 1, SolarPhase::Night, 1.0),
        ] {
            let now = Utc.with_ymd_and_hms(2026, 6, 15, h, m, 0).unwrap();
            let eval = evaluate_schedule(&cfg, now, 0);
            assert_eq!(eval.phase, phase, "sunset side at {h}:{m:02}");
            assert!((eval.night_factor - nf).abs() < 1e-6, "at {h}:{m:02}");
        }
    }

    #[test]
    fn minute_offset_shifts_all_events_and_next_event() {
        let mut cfg = manual_config();
        cfg.minute_offset = 30;

        let noon = Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0).unwrap();
        let noon_eval = evaluate_schedule(&cfg, noon, 0);
        let next = noon_eval.next_event.expect("shifted sunset");
        assert_eq!(next.kind, SolarEventKind::Sunset);
        assert_eq!(
            next.at,
            Utc.with_ymd_and_hms(2026, 6, 15, 18, 30, 0).unwrap()
        );
        assert_eq!(
            noon_eval.next_sunrise,
            Some(Utc.with_ymd_and_hms(2026, 6, 16, 7, 0, 0).unwrap())
        );

        let shifted_sunset = Utc.with_ymd_and_hms(2026, 6, 15, 18, 30, 0).unwrap();
        let ss_eval = evaluate_schedule(&cfg, shifted_sunset, 0);
        assert_eq!(ss_eval.phase, SolarPhase::SunsetTransition);
        assert!((ss_eval.night_factor - 0.5).abs() < 1e-6);

        cfg.minute_offset = -30;
        let early_sunset = Utc.with_ymd_and_hms(2026, 6, 15, 17, 30, 0).unwrap();
        let early_eval = evaluate_schedule(&cfg, early_sunset, 0);
        assert_eq!(early_eval.phase, SolarPhase::SunsetTransition);
        assert!((early_eval.night_factor - 0.5).abs() < 1e-6);
        assert_eq!(
            evaluate_schedule(&cfg, noon, 0)
                .next_event
                .expect("early sunset")
                .at,
            Utc.with_ymd_and_hms(2026, 6, 15, 17, 30, 0).unwrap()
        );
    }

    #[test]
    fn dst_offset_change_rate_limits_instead_of_stepping() {
        let cfg = manual_config();
        let prev_now = Utc.with_ymd_and_hms(2026, 6, 15, 5, 50, 0).unwrap();
        let prev_eval = evaluate_schedule(&cfg, prev_now, 0);
        assert_eq!(prev_eval.phase, SolarPhase::Night);
        assert!((prev_eval.night_factor - 1.0).abs() < 1e-6);
        let ctx = ScheduleEvalContext::new(prev_now, 0, &prev_eval);

        // +1h offset jump 10 minutes of wall time later: raw local time
        // lands at 07:00, the exact end of the sunrise ramp (raw
        // night_factor 0.0 — a full step from the previous 1.0).
        let now = prev_now + Duration::minutes(10);
        let raw = evaluate_schedule(&cfg, now, 3600);
        assert!((raw.night_factor - 0.0).abs() < 1e-3);

        let smoothed = evaluate_schedule_with_context(&cfg, now, 3600, Some(&ctx));
        // Allowed change = (pi/2) * dt / duration = (pi/2) * 600/3600.
        let expected_nf = 1.0 - (std::f64::consts::PI / 2.0) * (600.0 / 3600.0);
        assert!((smoothed.night_factor - expected_nf).abs() < 1e-6);
        assert!((smoothed.kelvin - (6500.0 - 3300.0 * expected_nf)).abs() < 1e-3);
        assert!(smoothed.kelvin < raw.kelvin);
        // Schedule identity stays on the shifted timeline.
        assert_eq!(smoothed.phase, raw.phase);
        assert_eq!(smoothed.next_event, raw.next_event);

        // Stable offset: no behaviour change.
        let stable = evaluate_schedule_with_context(&cfg, now, 0, Some(&ctx));
        let stable_raw = evaluate_schedule(&cfg, now, 0);
        assert_eq!(stable, stable_raw);

        // Zero elapsed time: target cannot move.
        let zero_dt = evaluate_schedule_with_context(&cfg, prev_now, 3600, Some(&ctx));
        assert!((zero_dt.night_factor - 1.0).abs() < 1e-6);

        // Long elapsed time: fully caught up with the raw target.
        let later = prev_now + Duration::hours(3);
        let caught_up = evaluate_schedule_with_context(&cfg, later, 3600, Some(&ctx));
        assert_eq!(caught_up, evaluate_schedule(&cfg, later, 3600));

        // No context: raw step, exactly like evaluate_schedule.
        assert_eq!(evaluate_schedule_with_context(&cfg, now, 3600, None), raw);
    }

    #[test]
    fn dst_blend_persists_across_ticks_until_duration_elapses_then_clears() {
        let cfg = manual_config();
        let prev_now = Utc.with_ymd_and_hms(2026, 6, 15, 5, 50, 0).unwrap();
        let prev_eval = evaluate_schedule(&cfg, prev_now, 0);
        assert!((prev_eval.night_factor - 1.0).abs() < 1e-6);
        let mut ctx = ScheduleEvalContext::new(prev_now, 0, &prev_eval);
        assert!(ctx.blend.is_none());

        // Change tick (+1h, 10 min later): rate-limited from the anchor.
        let change_at = prev_now + Duration::minutes(10);
        let change_eval = evaluate_schedule_with_context(&cfg, change_at, 3600, Some(&ctx));
        let allowed_10m = (std::f64::consts::PI / 2.0) * (600.0 / 3600.0);
        assert!((change_eval.night_factor - (1.0 - allowed_10m)).abs() < 1e-6);
        ctx = ScheduleEvalContext::successor(Some(&ctx), change_at, 3600, &cfg, &change_eval);
        // Blend retained: anchored at the pre-change factor/time/duration.
        let blend = ctx.blend.expect("blend retained after offset change");
        assert!((blend.from_night_factor - 1.0).abs() < 1e-9);
        assert_eq!(blend.started_at, prev_now);
        assert_eq!(blend.duration_seconds, 3600);

        // Mid tick (stable new offset, 30 min after the anchor): the raw
        // target is day (0.0), but the blend still holds it back —
        // allowed grows from the anchor, not from the last tick.
        let mid_at = prev_now + Duration::minutes(30);
        let mid_raw = evaluate_schedule(&cfg, mid_at, 3600);
        assert!((mid_raw.night_factor - 0.0).abs() < 1e-3);
        let mid_eval = evaluate_schedule_with_context(&cfg, mid_at, 3600, Some(&ctx));
        let allowed_30m = (std::f64::consts::PI / 2.0) * (1800.0 / 3600.0);
        assert!((mid_eval.night_factor - (1.0 - allowed_30m)).abs() < 1e-6);
        assert_ne!(mid_eval, mid_raw);
        ctx = ScheduleEvalContext::successor(Some(&ctx), mid_at, 3600, &cfg, &mid_eval);
        assert!(ctx.blend.is_some(), "blend retained mid-window");

        // Completion tick (elapsed == duration): raw evaluation, and the
        // successor context clears the blend.
        let done_at = prev_now + Duration::minutes(60);
        let done_raw = evaluate_schedule(&cfg, done_at, 3600);
        let done_eval = evaluate_schedule_with_context(&cfg, done_at, 3600, Some(&ctx));
        assert_eq!(done_eval, done_raw);
        ctx = ScheduleEvalContext::successor(Some(&ctx), done_at, 3600, &cfg, &done_eval);
        assert!(ctx.blend.is_none(), "blend cleared once duration elapsed");

        // Stable offset with no blend: raw behaviour unchanged.
        let after_at = prev_now + Duration::minutes(70);
        assert_eq!(
            evaluate_schedule_with_context(&cfg, after_at, 3600, Some(&ctx)),
            evaluate_schedule(&cfg, after_at, 3600)
        );
    }

    fn bedtime_config() -> ScheduleConfig {
        let mut cfg = manual_config();
        cfg.wake_time = Some("07:00".to_string());
        cfg.sleep_hours = 8.0;
        cfg.bedtime_kelvin = Some(2400);
        cfg
    }

    #[test]
    fn bedtime_ramps_in_holds_and_ramps_out_in_manual_mode() {
        let cfg = bedtime_config();
        // Sleep start (wake 07:00 - 8h) is 23:00 on 2026-06-15; the 60m
        // resolved transition ramps in over [22:00, 23:00), holds
        // [23:00, 07:00), and ramps back out over [07:00, 08:00) toward
        // the base schedule (day plateau after the 06:30 sunrise ramp).
        let cases = [
            // (day, h, m, phase, kelvin)
            (15, 21, 59, SolarPhase::Night, 3200.0),
            (15, 22, 0, SolarPhase::Bedtime, 3200.0),
            (15, 22, 30, SolarPhase::Bedtime, 2800.0),
            (15, 23, 0, SolarPhase::Bedtime, 2400.0),
            (16, 2, 0, SolarPhase::Bedtime, 2400.0),
            (16, 6, 59, SolarPhase::Bedtime, 2400.0),
            (16, 7, 0, SolarPhase::Bedtime, 2400.0),
            (16, 7, 30, SolarPhase::Bedtime, 4450.0),
            (16, 8, 0, SolarPhase::Day, 6500.0),
        ];
        for (day, h, m, phase, kelvin) in cases {
            let now = Utc.with_ymd_and_hms(2026, 6, day, h, m, 0).unwrap();
            let eval = evaluate_schedule(&cfg, now, 0);
            assert_eq!(eval.phase, phase, "bedtime phase at {day} {h}:{m:02}");
            assert!(
                (eval.kelvin - kelvin).abs() < 1e-3,
                "bedtime kelvin at {day} {h}:{m:02}: {} != {kelvin}",
                eval.kelvin
            );
        }
        // Brightness is untouched by bedtime: the night level holds.
        let hold = Utc.with_ymd_and_hms(2026, 6, 16, 2, 0, 0).unwrap();
        let hold_eval = evaluate_schedule(&cfg, hold, 0);
        assert!((hold_eval.brightness - 30.0).abs() < 1e-6);
        assert!((0.0..=1.0).contains(&hold_eval.night_factor));
    }

    #[test]
    fn bedtime_applies_in_solar_mode_and_unset_wake_is_parity() {
        let mut cfg = ScheduleConfig {
            mode: ScheduleMode::Solar,
            latitude: Some(51.5),
            longitude: Some(0.0),
            wake_time: Some("07:00".to_string()),
            sleep_hours: 8.0,
            bedtime_kelvin: Some(2400),
            ..ScheduleConfig::default()
        };
        let night = Utc.with_ymd_and_hms(2026, 6, 16, 2, 0, 0).unwrap();
        let eval = evaluate_schedule(&cfg, night, 0);
        assert_eq!(eval.phase, SolarPhase::Bedtime);
        assert!((eval.kelvin - 2400.0).abs() < 1e-3);

        let midday = Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0).unwrap();
        let day_eval = evaluate_schedule(&cfg, midday, 0);
        assert!((day_eval.kelvin - 6500.0).abs() < 1e-6);

        // Unset wake_time reproduces the pre-bedtime behaviour exactly,
        // regardless of the (inert) sleep_hours/bedtime_kelvin fields.
        let mut parity = bedtime_config();
        parity.wake_time = None;
        parity.sleep_hours = 3.0;
        parity.bedtime_kelvin = Some(1500);
        let late = Utc.with_ymd_and_hms(2026, 6, 15, 22, 30, 0).unwrap();
        let parity_eval = evaluate_schedule(&parity, late, 0);
        assert_eq!(parity_eval.phase, SolarPhase::Night);
        assert!((parity_eval.kelvin - 3200.0).abs() < 1e-6);
        let early = Utc.with_ymd_and_hms(2026, 6, 16, 2, 0, 0).unwrap();
        let early_eval = evaluate_schedule(&parity, early, 0);
        assert_eq!(early_eval.phase, SolarPhase::Night);
        assert!((early_eval.kelvin - 3200.0).abs() < 1e-6);
        // Static mode is unaffected even with a wake time set.
        cfg.mode = ScheduleMode::Static;
        let static_eval = evaluate_schedule(&cfg, night, 0);
        assert_eq!(static_eval.phase, SolarPhase::Static);
        assert!((static_eval.kelvin - 6500.0).abs() < 1e-6);
    }

    #[test]
    fn bedtime_kelvin_defaults_to_night_minus_400_clamped_at_1000() {
        let mut cfg = bedtime_config();
        cfg.bedtime_kelvin = None;
        let hold = Utc.with_ymd_and_hms(2026, 6, 16, 2, 0, 0).unwrap();
        // night 3200 - 400 = 2800, resolved at evaluation time.
        assert!((evaluate_schedule(&cfg, hold, 0).kelvin - 2800.0).abs() < 1e-3);
        // Night edits flow through the resolution helper.
        cfg.night_kelvin = 3000;
        assert!((evaluate_schedule(&cfg, hold, 0).kelvin - 2600.0).abs() < 1e-3);
        // Clamped at 1000.
        cfg.night_kelvin = 1200;
        assert!((evaluate_schedule(&cfg, hold, 0).kelvin - 1000.0).abs() < 1e-3);

        // Zero resolved duration: instant step into the hold at sleep start.
        let mut instant = bedtime_config();
        instant.transition_seconds = Some(0);
        let before = Utc.with_ymd_and_hms(2026, 6, 15, 22, 59, 0).unwrap();
        assert_eq!(
            evaluate_schedule(&instant, before, 0).phase,
            SolarPhase::Night
        );
        let at_sleep = Utc.with_ymd_and_hms(2026, 6, 15, 23, 0, 0).unwrap();
        let sleep_eval = evaluate_schedule(&instant, at_sleep, 0);
        assert_eq!(sleep_eval.phase, SolarPhase::Bedtime);
        assert!((sleep_eval.kelvin - 2400.0).abs() < 1e-3);
        let at_wake = Utc.with_ymd_and_hms(2026, 6, 16, 7, 0, 0).unwrap();
        assert_eq!(
            evaluate_schedule(&instant, at_wake, 0).phase,
            SolarPhase::Day
        );
    }

    #[test]
    fn bedtime_covers_polar_day_and_polar_night_plateaus() {
        // Polar Solar configs produce no sunrise/sunset events, but the
        // sleep window is still computable from wake/sleep_hours vs now,
        // so Bedtime applies on the polar plateaus too (only Static
        // bypasses). Wake 07:00 - 8h sleep = 23:00 sleep start; 60m
        // transition ramps in [22:00, 23:00) and out [07:00, 08:00).
        let cfg = ScheduleConfig {
            mode: ScheduleMode::Solar,
            latitude: Some(71.0),
            longitude: Some(25.0),
            wake_time: Some("07:00".to_string()),
            sleep_hours: 8.0,
            bedtime_kelvin: Some(2400),
            transition_minutes: 60,
            day_kelvin: 6500,
            night_kelvin: 3200,
            ..ScheduleConfig::default()
        };

        // Polar day (UTC+2): local = UTC + 2h.
        let polar_day_cases = [
            (21, 10, 0, SolarPhase::PolarDay, 6500.0), // 12:00 local, parity
            (21, 20, 30, SolarPhase::Bedtime, 4450.0), // 22:30 local, ramp-in mid
            (21, 21, 0, SolarPhase::Bedtime, 2400.0),  // 23:00 local, hold start
            (22, 2, 0, SolarPhase::Bedtime, 2400.0),   // 04:00 local, hold
            (22, 5, 0, SolarPhase::Bedtime, 2400.0),   // 07:00 local, wake
            (22, 5, 30, SolarPhase::Bedtime, 4450.0),  // 07:30 local, ramp-out mid
            (22, 6, 0, SolarPhase::PolarDay, 6500.0),  // 08:00 local, parity
        ];
        for (day, h, m, phase, kelvin) in polar_day_cases {
            let now = Utc.with_ymd_and_hms(2026, 6, day, h, m, 0).unwrap();
            let eval = evaluate_schedule(&cfg, now, 2 * 3600);
            assert_eq!(
                eval.phase, phase,
                "polar-day bedtime phase at {day} {h}:{m:02}"
            );
            assert!(
                (eval.kelvin - kelvin).abs() < 1e-3,
                "polar-day bedtime kelvin at {day} {h}:{m:02}: {} != {kelvin}",
                eval.kelvin
            );
        }

        // Polar night (UTC+1): local = UTC + 1h.
        let polar_night_cases = [
            (21, 11, 0, SolarPhase::PolarNight, 3200.0), // 12:00 local, parity
            (21, 21, 30, SolarPhase::Bedtime, 2800.0),   // 22:30 local, ramp-in mid
            (21, 22, 0, SolarPhase::Bedtime, 2400.0),    // 23:00 local, hold start
            (22, 1, 0, SolarPhase::Bedtime, 2400.0),     // 02:00 local, hold
            (22, 6, 0, SolarPhase::Bedtime, 2400.0),     // 07:00 local, wake
            (22, 6, 30, SolarPhase::Bedtime, 2800.0),    // 07:30 local, ramp-out mid
            (22, 7, 0, SolarPhase::PolarNight, 3200.0),  // 08:00 local, parity
        ];
        for (day, h, m, phase, kelvin) in polar_night_cases {
            let now = Utc.with_ymd_and_hms(2026, 12, day, h, m, 0).unwrap();
            let eval = evaluate_schedule(&cfg, now, 3600);
            assert_eq!(
                eval.phase, phase,
                "polar-night bedtime phase at {day} {h}:{m:02}"
            );
            assert!(
                (eval.kelvin - kelvin).abs() < 1e-3,
                "polar-night bedtime kelvin at {day} {h}:{m:02}: {} != {kelvin}",
                eval.kelvin
            );
        }
    }

    #[test]
    fn extreme_transition_minutes_does_not_overflow() {
        let mut cfg = manual_config();
        cfg.transition_minutes = u32::MAX;
        let midday = Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0).unwrap();
        let eval = evaluate_schedule(&cfg, midday, 0);
        assert!((0.0..=1.0).contains(&eval.night_factor));
    }
}
