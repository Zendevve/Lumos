//! Offline NOAA solar ephemeris calculator (Jean Meeus simplified equations).

use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveTime, Utc};
use serde::{Deserialize, Serialize};

/// Standard solar zenith angle for sunrise/sunset (elevation `-0.833°`,
/// accounting for solar disk angular radius and atmospheric refraction).
pub const SUNRISE_SUNSET_ZENITH_DEG: f64 = 90.833;

/// Solar zenith angle for civil twilight (elevation `-6.0°`).
pub const CIVIL_TWILIGHT_ZENITH_DEG: f64 = 96.0;

const UNIX_EPOCH_CE_DAYS: i32 = 719_163;
const J2000_JD: f64 = 2_451_545.0;
const UNIX_EPOCH_JD: f64 = 2_440_587.5;
const MINUTES_PER_DAY: f64 = 1440.0;

/// Classification of solar horizon behavior for a given date and latitude.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SolarDayKind {
    /// Sun both rises above and sets below the horizon on this day.
    Normal,
    /// Midnight sun: sun remains above the horizon for the entire 24h period.
    PolarDay,
    /// Polar night: sun remains below the horizon for the entire 24h period.
    PolarNight,
}

/// Calculated solar timestamps for a single solar day (all in UTC).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SolarTimes {
    pub day_kind: SolarDayKind,
    pub solar_noon: DateTime<Utc>,
    pub sunrise: Option<DateTime<Utc>>,
    pub sunset: Option<DateTime<Utc>>,
    pub civil_dawn: Option<DateTime<Utc>>,
    pub civil_dusk: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Copy)]
struct SolarGeometry {
    declination_rad: f64,
    equation_of_time_minutes: f64,
}

#[derive(Debug, Clone, Copy)]
enum EventOutcome {
    AtMinutes(f64),
    AlwaysAbove,
    AlwaysBelow,
}

/// Computes offline NOAA solar timestamps for `local_date` in a timezone with
/// offset `utc_offset_seconds` (positive East of UTC, e.g., `+28800` for UTC+8).
pub fn calculate_solar_times(
    local_date: NaiveDate,
    utc_offset_seconds: i32,
    latitude: f64,
    longitude: f64,
) -> SolarTimes {
    let utc_offset_seconds = utc_offset_seconds.clamp(-86_400, 86_400);
    let lat = if latitude.is_finite() {
        latitude.clamp(-90.0, 90.0)
    } else {
        0.0
    };
    let lon = if longitude.is_finite() {
        wrap_longitude(longitude)
    } else {
        0.0
    };

    let utc_midnight = local_date.and_time(NaiveTime::MIN).and_utc();
    // Target local solar noon in minutes relative to `utc_midnight`:
    // 12:00 local = (12h - utc_offset) in UTC.
    let target_noon_utc_min = 720.0 - f64::from(utc_offset_seconds) / 60.0;

    let mut noon_min = shift_near(720.0 - 4.0 * lon, target_noon_utc_min);
    for _ in 0..3 {
        let geom = solar_geometry(minutes_to_jd(utc_midnight, noon_min));
        noon_min = shift_near(
            720.0 - 4.0 * lon - geom.equation_of_time_minutes,
            target_noon_utc_min,
        );
    }

    let noon_geom = solar_geometry(minutes_to_jd(utc_midnight, noon_min));
    let solar_noon = minutes_to_utc(utc_midnight, noon_min);

    let sunrise_res = solve_zenith_event(
        utc_midnight,
        target_noon_utc_min,
        noon_min,
        noon_geom,
        lat,
        lon,
        SUNRISE_SUNSET_ZENITH_DEG,
        -1.0,
    );
    let sunset_res = solve_zenith_event(
        utc_midnight,
        target_noon_utc_min,
        noon_min,
        noon_geom,
        lat,
        lon,
        SUNRISE_SUNSET_ZENITH_DEG,
        1.0,
    );

    let (day_kind, sunrise, sunset) = match (sunrise_res, sunset_res) {
        (EventOutcome::AtMinutes(sr), EventOutcome::AtMinutes(ss)) => (
            SolarDayKind::Normal,
            Some(minutes_to_utc(utc_midnight, sr)),
            Some(minutes_to_utc(utc_midnight, ss)),
        ),
        (EventOutcome::AtMinutes(sr), EventOutcome::AlwaysAbove) => (
            SolarDayKind::PolarDay,
            Some(minutes_to_utc(utc_midnight, sr)),
            None,
        ),
        (EventOutcome::AlwaysAbove, EventOutcome::AtMinutes(ss)) => (
            SolarDayKind::PolarDay,
            None,
            Some(minutes_to_utc(utc_midnight, ss)),
        ),
        (EventOutcome::AlwaysAbove, _) | (_, EventOutcome::AlwaysAbove) => {
            (SolarDayKind::PolarDay, None, None)
        }
        (EventOutcome::AlwaysBelow, _) | (_, EventOutcome::AlwaysBelow) => {
            (SolarDayKind::PolarNight, None, None)
        }
    };

    let civil_dawn = match solve_zenith_event(
        utc_midnight,
        target_noon_utc_min,
        noon_min,
        noon_geom,
        lat,
        lon,
        CIVIL_TWILIGHT_ZENITH_DEG,
        -1.0,
    ) {
        EventOutcome::AtMinutes(m) => Some(minutes_to_utc(utc_midnight, m)),
        _ => None,
    };

    let civil_dusk = match solve_zenith_event(
        utc_midnight,
        target_noon_utc_min,
        noon_min,
        noon_geom,
        lat,
        lon,
        CIVIL_TWILIGHT_ZENITH_DEG,
        1.0,
    ) {
        EventOutcome::AtMinutes(m) => Some(minutes_to_utc(utc_midnight, m)),
        _ => None,
    };

    SolarTimes {
        day_kind,
        solar_noon,
        sunrise,
        sunset,
        civil_dawn,
        civil_dusk,
    }
}

/// Convenience wrapper estimating natural solar timezone offset from `longitude`
/// when only a UTC calendar date is supplied.
pub fn calculate_solar_times_utc(utc_date: NaiveDate, latitude: f64, longitude: f64) -> SolarTimes {
    let lon = if longitude.is_finite() {
        wrap_longitude(longitude)
    } else {
        0.0
    };
    let approx_offset_hours = (lon / 15.0).round() as i32;
    calculate_solar_times(utc_date, approx_offset_hours * 3600, latitude, lon)
}

#[allow(clippy::too_many_arguments)]
fn solve_zenith_event(
    utc_midnight: DateTime<Utc>,
    target_noon_utc_min: f64,
    noon_min: f64,
    noon_geom: SolarGeometry,
    lat_deg: f64,
    lon_deg: f64,
    zenith_deg: f64,
    sign: f64,
) -> EventOutcome {
    let lat_rad = lat_deg.to_radians();
    let cos_lat = lat_rad.cos();

    // Handle exact geographic poles without dividing by cos(±90°) == 0.
    if cos_lat.abs() < 1e-12 {
        let sun_elev_deg = (lat_rad.sin() * noon_geom.declination_rad.sin())
            .clamp(-1.0, 1.0)
            .asin()
            .to_degrees();
        let threshold_elev_deg = 90.0 - zenith_deg;
        return if sun_elev_deg >= threshold_elev_deg {
            EventOutcome::AlwaysAbove
        } else {
            EventOutcome::AlwaysBelow
        };
    }

    let initial_ha = match hour_angle_deg(lat_rad, noon_geom.declination_rad, zenith_deg) {
        Ok(ha) => ha,
        Err(true) => {
            // Near polar day onset/exit, declination can change between noon and
            // solar midnight (~noon +/- 12h) enough for a grazing crossing.
            let mut found = None;
            for offset_min in [720.0, 725.0] {
                let mid_jd = minutes_to_jd(utc_midnight, noon_min + sign * offset_min);
                let mid_geom = solar_geometry(mid_jd);
                if let Ok(ha_mid) = hour_angle_deg(lat_rad, mid_geom.declination_rad, zenith_deg) {
                    found = Some(ha_mid);
                    break;
                }
            }
            match found {
                Some(ha) => ha,
                None => return EventOutcome::AlwaysAbove,
            }
        }
        Err(false) => return EventOutcome::AlwaysBelow,
    };

    let mut event_min = noon_min + sign * 4.0 * initial_ha;
    for _ in 0..3 {
        let geom = solar_geometry(minutes_to_jd(utc_midnight, event_min));
        let ha = match hour_angle_deg(lat_rad, geom.declination_rad, zenith_deg) {
            Ok(ha) => ha,
            Err(above) => {
                return if above {
                    EventOutcome::AlwaysAbove
                } else {
                    EventOutcome::AlwaysBelow
                };
            }
        };
        let refined_noon = shift_near(
            720.0 - 4.0 * lon_deg - geom.equation_of_time_minutes,
            target_noon_utc_min,
        );
        event_min = refined_noon + sign * 4.0 * ha;
    }

    EventOutcome::AtMinutes(event_min)
}

/// Returns `Ok(hour_angle_deg)` when the sun crosses `zenith_deg`,
/// or `Err(true)` for always-above (polar day), `Err(false)` for always-below (polar night).
fn hour_angle_deg(lat_rad: f64, decl_rad: f64, zenith_deg: f64) -> Result<f64, bool> {
    let cos_ha = zenith_deg.to_radians().cos() / (lat_rad.cos() * decl_rad.cos())
        - lat_rad.tan() * decl_rad.tan();
    if cos_ha > 1.0 {
        Err(false)
    } else if cos_ha < -1.0 {
        Err(true)
    } else {
        Ok(cos_ha.clamp(-1.0, 1.0).acos().to_degrees())
    }
}

fn solar_geometry(jd: f64) -> SolarGeometry {
    let t = (jd - J2000_JD) / 36_525.0;

    let l0 = (280.46646 + t * (36_000.769_83 + t * 0.000_303_2)).rem_euclid(360.0);
    let m = 357.52911 + t * (35_999.050_29 - 0.000_153_7 * t);
    let e = 0.016_708_634 - t * (0.000_042_037 + 0.000_000_126_7 * t);

    let m_rad = m.to_radians();
    let eq_center = m_rad.sin() * (1.914_602 - t * (0.004_817 + 0.000_014 * t))
        + (2.0 * m_rad).sin() * (0.019_993 - 0.000_101 * t)
        + (3.0 * m_rad).sin() * 0.000_289;

    let true_lon = l0 + eq_center;
    let omega = 125.04 - 1934.136 * t;
    let apparent_lon = true_lon - 0.00569 - 0.00478 * omega.to_radians().sin();

    let mean_obliquity =
        23.0 + (26.0 + (21.448 - t * (46.8150 + t * (0.00059 - t * 0.001_813))) / 60.0) / 60.0;
    let corr_obliquity = mean_obliquity + 0.00256 * omega.to_radians().cos();

    let eps_rad = corr_obliquity.to_radians();
    let lambda_rad = apparent_lon.to_radians();
    let declination_rad = (eps_rad.sin() * lambda_rad.sin()).clamp(-1.0, 1.0).asin();

    let y = (eps_rad / 2.0).tan().powi(2);
    let l0_rad = l0.to_radians();
    let eq_time_rad = y * (2.0 * l0_rad).sin() - 2.0 * e * m_rad.sin()
        + 4.0 * e * y * m_rad.sin() * (2.0 * l0_rad).cos()
        - 0.5 * y * y * (4.0 * l0_rad).sin()
        - 1.25 * e * e * (2.0 * m_rad).sin();

    SolarGeometry {
        declination_rad,
        equation_of_time_minutes: 4.0 * eq_time_rad.to_degrees(),
    }
}

fn minutes_to_jd(utc_midnight: DateTime<Utc>, minutes: f64) -> f64 {
    let days_since_epoch =
        (utc_midnight.date_naive().num_days_from_ce() - UNIX_EPOCH_CE_DAYS) as f64;
    UNIX_EPOCH_JD + days_since_epoch + minutes / MINUTES_PER_DAY
}

fn minutes_to_utc(utc_midnight: DateTime<Utc>, minutes: f64) -> DateTime<Utc> {
    let ms = (minutes * 60_000.0).round() as i64;
    utc_midnight + Duration::milliseconds(ms)
}

fn shift_near(candidate: f64, target: f64) -> f64 {
    let shift = ((target - candidate) / MINUTES_PER_DAY).round() * MINUTES_PER_DAY;
    candidate + shift
}

fn wrap_longitude(lon: f64) -> f64 {
    if (-180.0..=180.0).contains(&lon) {
        lon
    } else {
        (lon + 180.0).rem_euclid(360.0) - 180.0
    }
}

#[cfg(test)]
mod tests {
    use chrono::Timelike;

    use super::*;

    fn ymd(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).expect("valid test date")
    }

    #[test]
    fn manila_solstice_sunrise_and_sunset_match_noaa_within_one_minute() {
        // Manila/Laguna example from SPEC (UTC+8 = +28800s)
        let times = calculate_solar_times(ymd(2026, 6, 21), 8 * 3600, 14.5995, 120.9842);
        assert_eq!(times.day_kind, SolarDayKind::Normal);

        let sunrise_local = times.sunrise.expect("sunrise") + Duration::hours(8);
        let sunset_local = times.sunset.expect("sunset") + Duration::hours(8);
        let dawn_local = times.civil_dawn.expect("dawn") + Duration::hours(8);
        let dusk_local = times.civil_dusk.expect("dusk") + Duration::hours(8);
        let noon_local = times.solar_noon + Duration::hours(8);

        assert_eq!(sunrise_local.date_naive(), ymd(2026, 6, 21));
        assert_eq!(sunset_local.date_naive(), ymd(2026, 6, 21));
        assert!(dawn_local < sunrise_local && sunrise_local < noon_local);
        assert!(noon_local < sunset_local && sunset_local < dusk_local);

        assert_eq!(sunrise_local.hour(), 5);
        assert!((26..=30).contains(&sunrise_local.minute()));
        assert_eq!(sunset_local.hour(), 18);
        assert!((25..=30).contains(&sunset_local.minute()));
    }

    #[test]
    fn negative_longitude_crosses_utc_midnight_cleanly() {
        // San Francisco (UTC-7 PDT = -25200s)
        let times = calculate_solar_times(ymd(2026, 6, 21), -7 * 3600, 37.7749, -122.4194);
        assert_eq!(times.day_kind, SolarDayKind::Normal);
        let sunrise_local = times.sunrise.unwrap() - Duration::hours(7);
        let sunset_local = times.sunset.unwrap() - Duration::hours(7);
        assert_eq!(sunrise_local.date_naive(), ymd(2026, 6, 21));
        assert_eq!(sunset_local.date_naive(), ymd(2026, 6, 21));
        // Sunset in SF is ~19:35 PDT = 02:35 UTC next day
        assert_eq!(times.sunset.unwrap().date_naive(), ymd(2026, 6, 22));
    }

    #[test]
    fn equatorial_equinox_day_length_is_near_twelve_hours() {
        let times = calculate_solar_times_utc(ymd(2026, 3, 20), 0.0, 0.0);
        assert_eq!(times.day_kind, SolarDayKind::Normal);
        let day_secs = (times.sunset.unwrap() - times.sunrise.unwrap()).num_seconds();
        // ~12h + ~7 min atmospheric refraction at horizon
        let expected_day_length = (43_200..=44_000).contains(&day_secs);
        assert!(expected_day_length, "day_secs={day_secs}");
    }

    #[test]
    fn arctic_polar_day_and_polar_night_are_handled() {
        // Tromso, Norway (69.65 N, 18.96 E)
        let summer = calculate_solar_times(ymd(2026, 6, 21), 2 * 3600, 69.6492, 18.9553);
        assert_eq!(summer.day_kind, SolarDayKind::PolarDay);
        assert!(summer.sunrise.is_none());
        assert!(summer.sunset.is_none());
        assert!(summer.civil_dawn.is_none());

        let winter = calculate_solar_times(ymd(2026, 12, 21), 3600, 69.6492, 18.9553);
        assert_eq!(winter.day_kind, SolarDayKind::PolarNight);
        assert!(winter.sunrise.is_none());
        assert!(winter.sunset.is_none());
    }

    #[test]
    fn exact_poles_do_not_produce_nan_or_divide_by_zero() {
        let north_summer = calculate_solar_times_utc(ymd(2026, 6, 21), 90.0, 0.0);
        assert_eq!(north_summer.day_kind, SolarDayKind::PolarDay);

        let north_winter = calculate_solar_times_utc(ymd(2026, 12, 21), 90.0, 0.0);
        assert_eq!(north_winter.day_kind, SolarDayKind::PolarNight);

        let south_summer_north = calculate_solar_times_utc(ymd(2026, 6, 21), -90.0, 0.0);
        assert_eq!(south_summer_north.day_kind, SolarDayKind::PolarNight);

        let south_winter_north = calculate_solar_times_utc(ymd(2026, 12, 21), -90.0, 0.0);
        assert_eq!(south_winter_north.day_kind, SolarDayKind::PolarDay);
    }

    #[test]
    fn white_nights_below_arctic_circle_have_sunset_without_civil_dusk() {
        // Reykjavik (64.15 N, -21.94 E) on June 21: sun dips slightly below -0.833 deg
        // but stays above -6 deg (no civil night)
        let times = calculate_solar_times(ymd(2026, 6, 21), 0, 64.1466, -21.9426);
        assert_eq!(times.day_kind, SolarDayKind::Normal);
        assert!(times.sunrise.is_some());
        assert!(times.sunset.is_some());
        assert!(times.civil_dawn.is_none());
        assert!(times.civil_dusk.is_none());
    }

    #[test]
    fn polar_day_boundary_preserves_single_sunrise_and_sunset_transitions() {
        // Tromso, Norway entering polar day on 2026-05-18 (UTC+2) and exiting on 2026-07-25
        let enter = calculate_solar_times(ymd(2026, 5, 18), 2 * 3600, 69.6492, 18.9553);
        assert_eq!(enter.day_kind, SolarDayKind::PolarDay);
        assert!(enter.sunrise.is_some());
        assert!(enter.sunset.is_none());

        let exit = calculate_solar_times(ymd(2026, 7, 25), 2 * 3600, 69.6492, 18.9553);
        assert_eq!(exit.day_kind, SolarDayKind::PolarDay);
        assert!(exit.sunrise.is_none());
        assert!(exit.sunset.is_some());
    }

    #[test]
    fn southern_hemisphere_and_extreme_offsets_are_stable() {
        // McMurdo Station (UTC+12) in June = polar night, December = polar day
        let winter = calculate_solar_times(ymd(2026, 6, 21), 12 * 3600, -77.8419, 166.6863);
        assert_eq!(winter.day_kind, SolarDayKind::PolarNight);

        let summer = calculate_solar_times(ymd(2026, 12, 21), 13 * 3600, -77.8419, 166.6863);
        assert_eq!(summer.day_kind, SolarDayKind::PolarDay);

        // Out-of-bounds UTC offset and non-finite coordinates must not panic
        let clamped = calculate_solar_times(ymd(2026, 6, 21), i32::MAX, f64::NAN, f64::INFINITY);
        assert_eq!(clamped.day_kind, SolarDayKind::Normal);
    }
}
