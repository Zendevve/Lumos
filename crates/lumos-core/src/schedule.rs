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

/// Evaluates `config` deterministically at `now` using timezone offset `utc_offset_seconds`.
pub fn evaluate_schedule(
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
                return ScheduleEvaluation {
                    phase: SolarPhase::Static,
                    kelvin: day_kelvin,
                    brightness: day_brightness,
                    night_factor: 0.0,
                    next_event: None,
                    next_sunrise: None,
                    used_manual_fallback,
                };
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

    if events.is_empty() {
        let (phase, night_factor) = match today_kind {
            SolarDayKind::PolarNight => (SolarPhase::PolarNight, 1.0),
            SolarDayKind::PolarDay | SolarDayKind::Normal => (SolarPhase::PolarDay, 0.0),
        };
        return ScheduleEvaluation {
            phase,
            kelvin: lerp(day_kelvin, night_kelvin, night_factor),
            brightness: lerp(day_brightness, night_brightness, night_factor),
            night_factor,
            next_event: None,
            next_sunrise: None,
            used_manual_fallback,
        };
    }

    let half_requested_ns = i64::from(config.transition_minutes.min(1440)) * 30 * 1_000_000_000;
    let (phase, night_factor) = eval_from_events(&events, now, half_requested_ns, today_kind);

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

    ScheduleEvaluation {
        phase,
        kelvin: lerp(day_kelvin, night_kelvin, night_factor),
        brightness: lerp(day_brightness, night_brightness, night_factor),
        night_factor,
        next_event,
        next_sunrise,
        used_manual_fallback,
    }
}

fn eval_from_events(
    events: &[SolarEventPoint],
    now: DateTime<Utc>,
    half_requested_ns: i64,
    today_kind: SolarDayKind,
) -> (SolarPhase, f64) {
    // Compute non-overlapping half-transition width for each event.
    for (idx, ev) in events.iter().enumerate() {
        let left_gap_ns = if idx > 0 {
            (ev.at - events[idx - 1].at)
                .num_nanoseconds()
                .unwrap_or(i64::MAX)
                / 2
        } else {
            half_requested_ns
        };
        let right_gap_ns = if idx + 1 < events.len() {
            (events[idx + 1].at - ev.at)
                .num_nanoseconds()
                .unwrap_or(i64::MAX)
                / 2
        } else {
            half_requested_ns
        };

        let half_ns = half_requested_ns.min(left_gap_ns).min(right_gap_ns).max(0);
        if half_ns > 0 {
            let half_dur = Duration::nanoseconds(half_ns);
            let start = ev.at - half_dur;
            let end = ev.at + half_dur;
            if (start..=end).contains(&now) {
                let elapsed_ns = (now - start).num_nanoseconds().unwrap_or(0) as f64;
                let total_ns = (2 * half_ns) as f64;
                let u = (elapsed_ns / total_ns).clamp(0.0, 1.0);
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
            day_kelvin: 6500,
            night_kelvin: 3200,
            day_brightness: 80,
            night_brightness: 30,
            schedule_hardware_brightness: true,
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
    fn extreme_transition_minutes_does_not_overflow() {
        let mut cfg = manual_config();
        cfg.transition_minutes = u32::MAX;
        let midday = Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0).unwrap();
        let eval = evaluate_schedule(&cfg, midday, 0);
        assert!((0.0..=1.0).contains(&eval.night_factor));
    }
}
