//! Pure EEPROM protection controller, retry policy, and brightness scaling helpers.

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use lumos_core::config::DdcciConfig;
use lumos_core::state::{EepromGuardState, RgbGainGuardState};
use tracing::warn;

use crate::{DisplayError, MonitorId};

/// Outcome of a guarded hardware brightness write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HardwareWriteStatus {
    Written { attempts: u32 },
    SkippedByGuard,
}

/// Manages per-monitor [`EepromGuardState`] and retry budgets around DDC/CI and WMI writes.
#[derive(Debug, Clone)]
pub struct HardwareBrightnessGuard {
    config: DdcciConfig,
    per_monitor: BTreeMap<MonitorId, EepromGuardState>,
}

impl Default for HardwareBrightnessGuard {
    fn default() -> Self {
        Self::new(DdcciConfig::default())
    }
}

impl HardwareBrightnessGuard {
    pub fn new(config: DdcciConfig) -> Self {
        Self {
            config,
            per_monitor: BTreeMap::new(),
        }
    }

    pub fn config(&self) -> &DdcciConfig {
        &self.config
    }

    pub fn set_config(&mut self, config: DdcciConfig) {
        self.config = config;
    }

    pub fn invalidate(&mut self, monitor_id: &MonitorId) {
        if let Some(state) = self.per_monitor.get_mut(monitor_id) {
            state.invalidate();
        }
    }

    pub fn invalidate_all(&mut self) {
        for state in self.per_monitor.values_mut() {
            state.invalidate();
        }
    }

    /// Executes `write_fn` only if [`EepromGuardState::should_write`] permits the update,
    /// retrying up to `cfg.max_retries` times on failure and recording the write only on success.
    pub fn write_guarded<F>(
        &mut self,
        monitor_id: &MonitorId,
        target_percent: u8,
        now: DateTime<Utc>,
        is_interactive_commit: bool,
        write_fn: F,
    ) -> Result<HardwareWriteStatus, DisplayError>
    where
        F: FnMut(u8) -> Result<(), DisplayError>,
    {
        self.write_guarded_with_config(
            monitor_id,
            target_percent,
            now,
            is_interactive_commit,
            None,
            write_fn,
        )
    }

    /// Same as [`Self::write_guarded`], using `config_override` for this call without
    /// mutating the guard's stored [`DdcciConfig`].
    pub fn write_guarded_with_config<F>(
        &mut self,
        monitor_id: &MonitorId,
        target_percent: u8,
        now: DateTime<Utc>,
        is_interactive_commit: bool,
        config_override: Option<&DdcciConfig>,
        mut write_fn: F,
    ) -> Result<HardwareWriteStatus, DisplayError>
    where
        F: FnMut(u8) -> Result<(), DisplayError>,
    {
        let cfg = config_override.unwrap_or(&self.config);
        let clamped = target_percent.min(100);
        let guard = self.per_monitor.entry(monitor_id.clone()).or_default();

        if !guard.should_write(clamped, now, is_interactive_commit, cfg) {
            return Ok(HardwareWriteStatus::SkippedByGuard);
        }

        let max_attempts = cfg.max_retries.saturating_add(1);
        let mut last_err = None;

        for attempt in 1..=max_attempts {
            match write_fn(clamped) {
                Ok(()) => {
                    guard.record_write(clamped, now);
                    return Ok(HardwareWriteStatus::Written { attempts: attempt });
                }
                Err(err) => {
                    warn!(
                        monitor_id = %monitor_id.0,
                        attempt,
                        max_attempts,
                        target_percent = clamped,
                        error = %err,
                        "Hardware brightness write failed"
                    );
                    last_err = Some(err);
                }
            }
        }

        Err(last_err.unwrap_or_else(|| {
            DisplayError::BackendFailure("hardware brightness write failed with no error".into())
        }))
    }
}

/// Manages per-monitor [`RgbGainGuardState`] and retry budgets around
/// Hardware RGB Gain writes, mirroring [`HardwareBrightnessGuard`] with its
/// own cooldown clock (ADR-0007).
#[derive(Debug, Clone)]
pub struct HardwareRgbGainGuard {
    config: DdcciConfig,
    per_monitor: BTreeMap<MonitorId, RgbGainGuardState>,
}

impl Default for HardwareRgbGainGuard {
    fn default() -> Self {
        Self::new(DdcciConfig::default())
    }
}

impl HardwareRgbGainGuard {
    pub fn new(config: DdcciConfig) -> Self {
        Self {
            config,
            per_monitor: BTreeMap::new(),
        }
    }

    pub fn set_config(&mut self, config: DdcciConfig) {
        self.config = config;
    }

    /// Executes `write_fn` with `[u8; 3]` percent only if the gain guard
    /// permits, retrying transient failures and recording only on success.
    pub fn write_guarded_with_config<F>(
        &mut self,
        monitor_id: &MonitorId,
        target_percent: [u8; 3],
        now: DateTime<Utc>,
        is_interactive_commit: bool,
        config_override: Option<&DdcciConfig>,
        mut write_fn: F,
    ) -> Result<HardwareWriteStatus, DisplayError>
    where
        F: FnMut([u8; 3]) -> Result<(), DisplayError>,
    {
        let cfg = config_override.unwrap_or(&self.config);
        let clamped = target_percent.map(|v| v.min(100));
        let guard = self.per_monitor.entry(monitor_id.clone()).or_default();

        if !guard.should_write(clamped, now, is_interactive_commit, cfg) {
            return Ok(HardwareWriteStatus::SkippedByGuard);
        }

        let max_attempts = cfg.max_retries.saturating_add(1);
        let mut last_err = None;
        for attempt in 1..=max_attempts {
            match write_fn(clamped) {
                Ok(()) => {
                    guard.record_write(clamped, now);
                    return Ok(HardwareWriteStatus::Written { attempts: attempt });
                }
                Err(err) => {
                    warn!(
                        monitor_id = %monitor_id.0,
                        attempt,
                        max_attempts,
                        target = ?clamped,
                        error = %err,
                        "Hardware RGB gain write failed"
                    );
                    last_err = Some(err);
                }
            }
        }

        Err(last_err.unwrap_or_else(|| {
            DisplayError::BackendFailure("hardware RGB gain write failed with no error".into())
        }))
    }
}

/// Converts raw DDC/CI `(min, current, max)` values into a `0..=100` percentage.
pub fn raw_brightness_to_percent(min: u32, current: u32, max: u32) -> Result<u8, DisplayError> {
    if max <= min {
        return Err(DisplayError::BackendFailure(format!(
            "invalid DDC/CI brightness range min={min} max={max}"
        )));
    }
    let clamped = current.clamp(min, max);
    let ratio = f64::from(clamped - min) / f64::from(max - min);
    Ok((ratio * 100.0).round().clamp(0.0, 100.0) as u8)
}

/// Converts a `0..=100` percentage into a raw DDC/CI luminance value within `min..=max`.
pub fn percent_to_raw_brightness(percent: u8, min: u32, max: u32) -> Result<u32, DisplayError> {
    if max <= min {
        return Err(DisplayError::BackendFailure(format!(
            "invalid DDC/CI brightness range min={min} max={max}"
        )));
    }
    let pct = f64::from(percent.min(100)) / 100.0;
    let raw = f64::from(min) + pct * f64::from(max - min);
    Ok((raw.round() as u32).clamp(min, max))
}

/// Snaps a requested `0..=100` percentage to the closest level reported by `WmiMonitorBrightness.Levels`.
pub fn snap_wmi_level(percent: u8, levels: &[u8]) -> u8 {
    let target = percent.min(100);
    if levels.is_empty() {
        return target;
    }
    levels
        .iter()
        .copied()
        .min_by_key(|&lvl| (lvl.abs_diff(target), lvl))
        .unwrap_or(target)
}

/// Returns the current UTC timestamp using `std::time::SystemTime` without pulling OS clock crates
/// into `lumos-core`.
pub fn utc_now() -> DateTime<Utc> {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = i64::try_from(dur.as_secs()).unwrap_or(0);
    DateTime::from_timestamp(secs, dur.subsec_nanos()).unwrap_or(DateTime::UNIX_EPOCH)
}

#[cfg(test)]
mod tests {
    use chrono::{Duration, TimeZone};

    use super::*;

    #[test]
    fn guard_suppresses_small_deltas_and_rapid_scheduled_writes_and_retries_transient_failures() {
        let cfg = DdcciConfig {
            enabled: true,
            eeprom_min_delta_percent: 2,
            eeprom_min_interval_secs: 60,
            slider_debounce_ms: 250,
            max_retries: 2,
        };
        let mut guard = HardwareBrightnessGuard::new(cfg);
        let mon = MonitorId("MON_1".to_string());
        let t0 = Utc.with_ymd_and_hms(2026, 11, 27, 12, 0, 0).unwrap();

        let mut writes = Vec::new();
        let res = guard
            .write_guarded(&mon, 80, t0, false, |v| {
                writes.push(v);
                Ok(())
            })
            .unwrap();
        assert_eq!(res, HardwareWriteStatus::Written { attempts: 1 });
        assert_eq!(writes, vec![80]);

        // 1% delta skipped even after cooldown
        let res_small = guard
            .write_guarded(&mon, 79, t0 + Duration::seconds(120), false, |v| {
                writes.push(v);
                Ok(())
            })
            .unwrap();
        assert_eq!(res_small, HardwareWriteStatus::SkippedByGuard);
        assert_eq!(writes, vec![80]);

        // Cooldown violation skipped even with large delta
        let res_cool = guard
            .write_guarded(&mon, 50, t0 + Duration::seconds(30), false, |v| {
                writes.push(v);
                Ok(())
            })
            .unwrap();
        assert_eq!(res_cool, HardwareWriteStatus::SkippedByGuard);

        // Transient error retries up to max_retries and succeeds on 3rd attempt
        let mut calls = 0u32;
        let res_retry = guard
            .write_guarded(&mon, 60, t0 + Duration::seconds(65), false, |v| {
                calls += 1;
                if calls < 3 {
                    Err(DisplayError::BackendFailure("i2c timeout".into()))
                } else {
                    writes.push(v);
                    Ok(())
                }
            })
            .unwrap();
        assert_eq!(res_retry, HardwareWriteStatus::Written { attempts: 3 });
        assert_eq!(writes, vec![80, 60]);

        // Exhausting retries does NOT record failed value in EEPROM state
        let mut fail_calls = 0u32;
        let err = guard
            .write_guarded(&mon, 40, t0 + Duration::seconds(130), false, |_| {
                fail_calls += 1;
                Err(DisplayError::BackendFailure("bus error".into()))
            })
            .unwrap_err();
        assert!(matches!(err, DisplayError::BackendFailure(_)));
        assert_eq!(fail_calls, 3);

        // Re-attempting 40 interactively succeeds because failed attempt was not recorded
        let res_recover = guard
            .write_guarded(&mon, 40, t0 + Duration::seconds(131), true, |v| {
                writes.push(v);
                Ok(())
            })
            .unwrap();
        assert_eq!(res_recover, HardwareWriteStatus::Written { attempts: 1 });
        assert_eq!(writes, vec![80, 60, 40]);
    }

    #[test]
    fn raw_brightness_scaling_and_wmi_level_snapping_are_accurate() {
        assert_eq!(raw_brightness_to_percent(0, 50, 100).unwrap(), 50);
        assert_eq!(raw_brightness_to_percent(10, 55, 110).unwrap(), 45);
        assert_eq!(percent_to_raw_brightness(0, 10, 210).unwrap(), 10);
        assert_eq!(percent_to_raw_brightness(100, 10, 210).unwrap(), 210);
        assert_eq!(percent_to_raw_brightness(50, 10, 210).unwrap(), 110);
        assert!(raw_brightness_to_percent(100, 100, 100).is_err());

        let levels = [0, 10, 25, 50, 75, 100];
        assert_eq!(snap_wmi_level(23, &levels), 25);
        assert_eq!(snap_wmi_level(18, &levels), 25);
        assert_eq!(snap_wmi_level(17, &levels), 10);
        assert_eq!(snap_wmi_level(150, &levels), 100);
        assert_eq!(snap_wmi_level(42, &[]), 42);
    }

    #[test]
    fn write_guarded_with_config_does_not_mutate_stored_config() {
        let base_cfg = DdcciConfig::default();
        let disabled_cfg = DdcciConfig {
            enabled: false,
            ..DdcciConfig::default()
        };
        let mut guard = HardwareBrightnessGuard::new(base_cfg.clone());
        let mon = MonitorId("MON_OVR".to_string());
        let t0 = Utc.with_ymd_and_hms(2026, 11, 27, 12, 0, 0).unwrap();

        let status = guard
            .write_guarded_with_config(&mon, 50, t0, true, Some(&disabled_cfg), |_| Ok(()))
            .unwrap();
        assert_eq!(status, HardwareWriteStatus::SkippedByGuard);
        assert_eq!(guard.config(), &base_cfg);

        let mut writes = Vec::new();
        let status2 = guard
            .write_guarded_with_config(&mon, 50, t0, true, None, |v| {
                writes.push(v);
                Ok(())
            })
            .unwrap();
        assert_eq!(status2, HardwareWriteStatus::Written { attempts: 1 });
        assert_eq!(writes, vec![50]);
    }
}
