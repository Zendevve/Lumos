//! Ambient Light Sensor (ALS) pure core (#85, FR-18): the injected sensor
//! fact, exponential smoothing keyed by elapsed time, and the log10-lux →
//! brightness-percent endpoint mapping. Zero OS dependencies; every
//! time-dependent decision takes an injected [`DateTime<Utc>`].
//!
//! The Win32 light-sensor producer (a later ticket) publishes raw lux on a
//! watch channel; the daemon copies the latest reading into
//! [`crate::state::StateMachine`] as an [`AlsFact`]. A Monitor participates
//! in the `AmbientLight` Override Source tier only when the global
//! `[als].mode` is `auto`, its own `als_enabled` flag is set, and the fact
//! is fresh (younger than `als.stale_secs`). `display` mode never resolves
//! the tier — it only exposes the mapped preview via
//! [`crate::state::StateMachine::als_preview`].

use chrono::{DateTime, Duration, Utc};

use crate::config::{AlsConfig, MonitorConfig};

/// Default `als.smoothing_secs`: the EMA time constant for lux smoothing.
pub const DEFAULT_SMOOTHING_SECS: u32 = 15;
/// Inclusive `als.smoothing_secs` validation bounds.
pub const MIN_SMOOTHING_SECS: u32 = 1;
pub const MAX_SMOOTHING_SECS: u32 = 300;
/// Default `als.stale_secs`: a sensor fact older than this is absent.
pub const DEFAULT_STALE_SECS: u32 = 120;
/// Inclusive `als.stale_secs` validation bounds.
pub const MIN_STALE_SECS: u32 = 10;
pub const MAX_STALE_SECS: u32 = 3600;

/// Default per-Monitor `als_dark_lux` endpoint.
pub const DEFAULT_ALS_DARK_LUX: f32 = 10.0;
/// Default per-Monitor `als_bright_lux` endpoint.
pub const DEFAULT_ALS_BRIGHT_LUX: f32 = 1000.0;
/// Default per-Monitor `als_min_brightness_percent`.
pub const DEFAULT_ALS_MIN_BRIGHTNESS_PERCENT: u8 = 10;
/// Default per-Monitor `als_max_brightness_percent`.
pub const DEFAULT_ALS_MAX_BRIGHTNESS_PERCENT: u8 = 100;

/// Latest ambient-light reading published by the sensor producer, carried
/// into the state machine as a plain injected fact (the
/// [`crate::state::PresenceFacts`] precedent — no sensor types leak into
/// core).
///
/// `raw_lux` is the newest accepted reading verbatim (always exposed
/// alongside the smoothed value); `smoothed_lux` is the exponential-moving-
/// average estimate; `sampled_at` is the injected timestamp of the newest
/// accepted sample and drives staleness expiry.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AlsFact {
    pub raw_lux: f64,
    pub smoothed_lux: f64,
    pub sampled_at: DateTime<Utc>,
}

/// Folds one raw lux reading into `fact` at injected `now`.
///
/// The first accepted sample seeds `smoothed_lux` directly. Later samples
/// apply an exponential moving average keyed by elapsed time:
/// `alpha = 1 - exp(-dt / tau)` with `tau = smoothing_secs`, so the time
/// constant is wall-clock independent of sample cadence. Non-finite or
/// non-positive readings are absent facts — the previous fact is returned
/// unchanged (never a panic, never a zero). A non-positive or non-finite
/// `now`-relative sample cannot occur here because `now` is the injected
/// instant; samples arriving out of order (`sampled_at` in the future)
/// clamp `dt` at zero, i.e. they seed the smoothed value like a first
/// sample.
pub fn apply_sample(
    fact: Option<AlsFact>,
    lux: f64,
    now: DateTime<Utc>,
    smoothing_secs: u32,
) -> Option<AlsFact> {
    if !lux.is_finite() || lux <= 0.0 {
        return fact;
    }
    let smoothed = match fact {
        None => lux,
        Some(prev) => {
            let tau = f64::from(smoothing_secs.max(1));
            let dt_secs = (now - prev.sampled_at).num_milliseconds().max(0) as f64 / 1000.0;
            let alpha = 1.0 - (-dt_secs / tau).exp();
            prev.smoothed_lux + alpha * (lux - prev.smoothed_lux)
        }
    };
    Some(AlsFact {
        raw_lux: lux,
        smoothed_lux: smoothed,
        sampled_at: now,
    })
}

/// The fresh smoothed lux of `fact` at injected `now`, or `None` when the
/// fact is absent or older than `stale_secs` (stale readings expire back
/// to the scheduled baseline). A sample timestamped in the future counts
/// as fresh.
#[must_use]
pub fn fresh_smoothed_lux(
    fact: Option<AlsFact>,
    now: DateTime<Utc>,
    stale_secs: u32,
) -> Option<f64> {
    let fact = fact?;
    let age = now - fact.sampled_at;
    if age > Duration::seconds(i64::from(stale_secs)) {
        return None;
    }
    if fact.smoothed_lux.is_finite() && fact.smoothed_lux > 0.0 {
        Some(fact.smoothed_lux)
    } else {
        None
    }
}

/// Resolves the effective ALS fact for one Monitor at injected `now`:
/// `None` unless the global mode is `auto`, the Monitor opted in
/// (`als_enabled`), and the sensor fact is fresh. `display` mode never
/// resolves here — it is preview-only (see
/// [`crate::state::StateMachine::als_preview`]).
#[must_use]
pub fn resolve_als_fact(
    fact: Option<AlsFact>,
    config: &AlsConfig,
    monitor: Option<&MonitorConfig>,
    now: DateTime<Utc>,
) -> Option<AlsFact> {
    if config.mode != crate::config::AlsMode::Auto {
        return None;
    }
    if !monitor.is_some_and(|m| m.als_enabled) {
        return None;
    }
    let fact = fact?;
    fresh_smoothed_lux(Some(fact), now, config.stale_secs)?;
    Some(fact)
}

/// Maps a (smoothed) lux reading to a Hardware Brightness percent in
/// `0.0..=100.0` by linear interpolation in log10-lux space between the
/// Monitor's dark/bright endpoints, clamped outside them: lux at or below
/// `dark_lux` yields `min_brightness_percent`, at or above `bright_lux`
/// yields `max_brightness_percent`. Non-finite or non-positive lux is an
/// absent fact (`None`), never a panic or a zero.
#[must_use]
pub fn map_lux_to_percent(lux: f64, monitor: &MonitorConfig) -> Option<f64> {
    if !lux.is_finite() || lux <= 0.0 {
        return None;
    }
    // `validate()` guarantees finite, positive, ordered endpoints; the
    // ordering swap is defence for unvalidated in-memory configs.
    let dark = f64::from(monitor.als_dark_lux.max(f32::MIN_POSITIVE));
    let bright = f64::from(monitor.als_bright_lux.max(f32::MIN_POSITIVE));
    let (dark, bright) = if bright > dark {
        (dark, bright)
    } else {
        (bright, dark)
    };
    let min = f64::from(monitor.als_min_brightness_percent);
    let max = f64::from(monitor.als_max_brightness_percent);
    let log_dark = dark.log10();
    let log_bright = bright.log10();
    let t = if log_bright > log_dark {
        ((lux.log10() - log_dark) / (log_bright - log_dark)).clamp(0.0, 1.0)
    } else {
        1.0
    };
    Some(min + (max - min) * t)
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;
    use crate::config::{AlsMode, MonitorConfig};

    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0).unwrap()
    }

    fn monitor() -> MonitorConfig {
        MonitorConfig {
            als_enabled: true,
            als_dark_lux: 10.0,
            als_bright_lux: 1000.0,
            als_min_brightness_percent: 10,
            als_max_brightness_percent: 100,
            ..MonitorConfig::default()
        }
    }

    #[test]
    fn first_sample_seeds_and_ema_converges_keyed_by_elapsed_time() {
        let now = t0();
        // First sample seeds the smoothed value directly.
        let fact = apply_sample(None, 100.0, now, 15).expect("accepted");
        assert_eq!(fact.raw_lux, 100.0);
        assert_eq!(fact.smoothed_lux, 100.0);
        assert_eq!(fact.sampled_at, now);

        // After one smoothing time constant (~15s) alpha = 1 - e^-1 ≈ 0.632:
        // smoothed = 100 + 0.632 * (400 - 100) ≈ 289.47.
        let later = now + Duration::seconds(15);
        let fact = apply_sample(Some(fact), 400.0, later, 15).expect("accepted");
        let expected = 100.0 + (1.0 - (-1.0f64).exp()) * 300.0;
        assert!((fact.smoothed_lux - expected).abs() < 1e-9);
        assert_eq!(fact.raw_lux, 400.0);

        // Cadence independence: two half-interval steps of 200 lux land at
        // the same smoothed value as one 15s step (EMA keyed by elapsed
        // time, not sample count).
        let mut a =
            apply_sample(Some(fact), 200.0, later + Duration::seconds(7), 15).expect("accepted");
        a = apply_sample(Some(a), 200.0, later + Duration::seconds(15), 15).expect("accepted");
        let one_step =
            apply_sample(Some(fact), 200.0, later + Duration::seconds(15), 15).expect("accepted");
        assert!((a.smoothed_lux - one_step.smoothed_lux).abs() < 1e-6);
    }

    #[test]
    fn non_finite_and_non_positive_readings_are_absent_facts() {
        let now = t0();
        assert!(apply_sample(None, f64::NAN, now, 15).is_none());
        assert!(apply_sample(None, f64::INFINITY, now, 15).is_none());
        assert!(apply_sample(None, 0.0, now, 15).is_none());
        assert!(apply_sample(None, -5.0, now, 15).is_none());

        // A bad reading never overwrites or zeroes the previous fact.
        let good = apply_sample(None, 250.0, now, 15).expect("accepted");
        for bad in [f64::NAN, f64::NEG_INFINITY, 0.0, -1.0] {
            assert_eq!(apply_sample(Some(good), bad, now, 15), Some(good));
        }
    }

    #[test]
    fn stale_expiry_and_future_timestamp_behaviour() {
        let now = t0();
        let fact = apply_sample(None, 100.0, now, 15).expect("accepted");
        // Fresh inside stale_secs, absent at and beyond it.
        assert_eq!(
            fresh_smoothed_lux(Some(fact), now + Duration::seconds(119), 120),
            Some(100.0)
        );
        assert_eq!(
            fresh_smoothed_lux(Some(fact), now + Duration::seconds(120), 120),
            Some(100.0)
        );
        assert_eq!(
            fresh_smoothed_lux(Some(fact), now + Duration::seconds(121), 120),
            None
        );
        // A future-dated sample counts as fresh (clock skew safe).
        assert_eq!(
            fresh_smoothed_lux(Some(fact), now - Duration::seconds(5), 120),
            Some(100.0)
        );
        assert_eq!(fresh_smoothed_lux(None, now, 120), None);
    }

    #[test]
    fn resolve_als_fact_gates_on_mode_opt_in_and_freshness() {
        let now = t0();
        let fact = apply_sample(None, 100.0, now, 15);
        let auto = AlsConfig {
            mode: AlsMode::Auto,
            ..AlsConfig::default()
        };
        let mon = monitor();
        assert_eq!(resolve_als_fact(fact, &auto, Some(&mon), now), fact);
        // Off and display modes never resolve the tier.
        for mode in [AlsMode::Off, AlsMode::Display] {
            let cfg = AlsConfig {
                mode,
                ..AlsConfig::default()
            };
            assert_eq!(resolve_als_fact(fact, &cfg, Some(&mon), now), None);
        }
        // Monitor must opt in.
        let not_enabled = MonitorConfig::default();
        assert_eq!(resolve_als_fact(fact, &auto, Some(&not_enabled), now), None);
        assert_eq!(resolve_als_fact(fact, &auto, None, now), None);
        // Stale fact is absent.
        assert_eq!(
            resolve_als_fact(fact, &auto, Some(&mon), now + Duration::seconds(121)),
            None
        );
        assert_eq!(resolve_als_fact(None, &auto, Some(&mon), now), None);
    }

    #[test]
    fn log_lux_mapping_endpoints_clamp_and_monotonic() {
        let mon = monitor();
        // Endpoints: dark 10 lux -> 10%, bright 1000 lux -> 100%.
        assert_eq!(map_lux_to_percent(1.0, &mon), Some(10.0));
        assert_eq!(map_lux_to_percent(10.0, &mon), Some(10.0));
        assert_eq!(map_lux_to_percent(1000.0, &mon), Some(100.0));
        assert_eq!(map_lux_to_percent(100_000.0, &mon), Some(100.0));
        // Geometric midpoint (log10 space): sqrt(10*1000) = 100 lux -> 55%.
        let mid = map_lux_to_percent(100.0, &mon).expect("mapped");
        assert!((mid - 55.0).abs() < 1e-9, "midpoint {mid}");
        // Monotonic non-decreasing across the domain.
        let mut prev = map_lux_to_percent(0.5, &mon).expect("mapped");
        for i in 1..=200 {
            let lux = 0.5 * (200_000.0f64 / 0.5).powf(i as f64 / 200.0);
            let p = map_lux_to_percent(lux, &mon).expect("mapped");
            assert!(p >= prev, "lux {lux}: {p} < {prev}");
            prev = p;
        }
        // Custom min/max endpoints.
        let custom = MonitorConfig {
            als_min_brightness_percent: 20,
            als_max_brightness_percent: 80,
            ..monitor()
        };
        assert_eq!(map_lux_to_percent(10.0, &custom), Some(20.0));
        assert_eq!(map_lux_to_percent(1000.0, &custom), Some(80.0));
        // Non-finite / non-positive lux is absent, never a panic or zero.
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 0.0, -3.0] {
            assert_eq!(map_lux_to_percent(bad, &mon), None);
        }
    }
}
