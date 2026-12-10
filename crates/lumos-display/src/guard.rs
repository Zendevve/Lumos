//! Pure EEPROM protection controller, retry policy, and brightness scaling helpers.

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use lumos_core::color_backend::RgbGainPercent;
use lumos_core::config::DdcciConfig;
use lumos_core::state::{
    ContrastGuardState, DiscreteVcpGuardState, DisplayPowerGuardState, EepromGuardState,
    GenericVcpGuardState, RgbGainGuardState,
};
use tracing::warn;

use crate::{DisplayError, MonitorId};

/// Outcome of a guarded hardware brightness write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HardwareWriteStatus {
    Written { attempts: u32 },
    SkippedByGuard,
}

/// Shared retry loop for guarded hardware writes: attempts `write_fn` up
/// to `max_retries + 1` times, warning per failure. Returns the successful
/// attempt count; callers record the write only on `Ok`.
fn execute_guarded_write<F>(
    cfg: &DdcciConfig,
    operation: &'static str,
    monitor_id: &MonitorId,
    target: &str,
    mut write_fn: F,
) -> Result<u32, DisplayError>
where
    F: FnMut() -> Result<(), DisplayError>,
{
    let max_attempts = cfg.max_retries.saturating_add(1);
    let mut last_err = None;
    for attempt in 1..=max_attempts {
        match write_fn() {
            Ok(()) => return Ok(attempt),
            Err(err) => {
                warn!(
                    monitor_id = %monitor_id.0,
                    attempt,
                    max_attempts,
                    target = %target,
                    error = %err,
                    "{operation} write failed"
                );
                last_err = Some(err);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| {
        DisplayError::BackendFailure(format!("{operation} write failed with no error"))
    }))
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

        let target_str = clamped.to_string();
        let attempts =
            execute_guarded_write(cfg, "Hardware brightness", monitor_id, &target_str, || {
                write_fn(clamped)
            })?;
        guard.record_write(clamped, now);
        Ok(HardwareWriteStatus::Written { attempts })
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
        target_percent: RgbGainPercent,
        now: DateTime<Utc>,
        is_interactive_commit: bool,
        config_override: Option<&DdcciConfig>,
        mut write_fn: F,
    ) -> Result<HardwareWriteStatus, DisplayError>
    where
        F: FnMut(RgbGainPercent) -> Result<(), DisplayError>,
    {
        let cfg = config_override.unwrap_or(&self.config);
        let clamped = RgbGainPercent::new(target_percent.0);
        let guard = self.per_monitor.entry(monitor_id.clone()).or_default();

        if !guard.should_write(clamped, now, is_interactive_commit, cfg) {
            return Ok(HardwareWriteStatus::SkippedByGuard);
        }

        let target_str = format!("{clamped:?}");
        let attempts =
            execute_guarded_write(cfg, "Hardware RGB gain", monitor_id, &target_str, || {
                write_fn(clamped)
            })?;
        guard.record_write(clamped, now);
        Ok(HardwareWriteStatus::Written { attempts })
    }
}

/// Manages per-monitor [`ContrastGuardState`] and retry budgets around
/// DDC/CI contrast (`0x12`) writes (#65), mirroring
/// [`HardwareBrightnessGuard`] on its own cooldown clock (ADR-0007).
#[derive(Debug, Clone)]
pub struct HardwareContrastGuard {
    config: DdcciConfig,
    per_monitor: BTreeMap<MonitorId, ContrastGuardState>,
}

impl Default for HardwareContrastGuard {
    fn default() -> Self {
        Self::new(DdcciConfig::default())
    }
}

impl HardwareContrastGuard {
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

    /// Forgets the recorded contrast write for `monitor_id` so the next
    /// write re-arms regardless of delta/cooldown (wake-restore).
    pub fn invalidate(&mut self, monitor_id: &MonitorId) {
        if let Some(state) = self.per_monitor.get_mut(monitor_id) {
            state.invalidate();
        }
    }

    /// Executes `write_fn` only if [`ContrastGuardState::should_write`]
    /// permits, retrying transient failures and recording only on success.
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

        let target_str = clamped.to_string();
        let attempts =
            execute_guarded_write(cfg, "Hardware contrast", monitor_id, &target_str, || {
                write_fn(clamped)
            })?;
        guard.record_write(clamped, now);
        Ok(HardwareWriteStatus::Written { attempts })
    }
}

/// Manages per-monitor [`DisplayPowerGuardState`] and retry budgets around
/// DDC/CI power-off writes (#69), mirroring [`HardwareRgbGainGuard`] with its
/// own clock so a power signal never consumes the brightness/gain windows.
#[derive(Debug, Clone)]
pub struct HardwarePowerGuard {
    config: DdcciConfig,
    per_monitor: BTreeMap<MonitorId, DisplayPowerGuardState>,
}

impl Default for HardwarePowerGuard {
    fn default() -> Self {
        Self::new(DdcciConfig::default())
    }
}

impl HardwarePowerGuard {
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

    /// Executes `write_fn` only if [`DisplayPowerGuardState::should_write`]
    /// permits, retrying transient failures and recording only on success.
    pub fn write_guarded_with_config<F>(
        &mut self,
        monitor_id: &MonitorId,
        now: DateTime<Utc>,
        is_interactive_commit: bool,
        config_override: Option<&DdcciConfig>,
        write_fn: F,
    ) -> Result<HardwareWriteStatus, DisplayError>
    where
        F: FnMut() -> Result<(), DisplayError>,
    {
        let cfg = config_override.unwrap_or(&self.config);
        let guard = self.per_monitor.entry(monitor_id.clone()).or_default();

        if !guard.should_write(now, is_interactive_commit, cfg) {
            return Ok(HardwareWriteStatus::SkippedByGuard);
        }

        let attempts =
            execute_guarded_write(cfg, "Display power off", monitor_id, "0xE1", write_fn)?;
        guard.record_write(now);
        Ok(HardwareWriteStatus::Written { attempts })
    }
}

/// Manages per-monitor, per-quantity [`DiscreteVcpGuardState`] clocks and
/// retry budgets around discrete DDC/CI writes (#66: input source `0x60`,
/// colour preset `0x14`). Keying state by `(monitor, code)` gives every
/// quantity its own cooldown/debounce clock ΓÇö an input switch never
/// suppresses a preset write ΓÇö while one guard struct owns the shared
/// EEPROM-floor config for both verbs.
#[derive(Debug, Clone)]
pub struct HardwareDiscreteGuard {
    config: DdcciConfig,
    per_monitor_code: BTreeMap<(MonitorId, u8), DiscreteVcpGuardState>,
}

impl Default for HardwareDiscreteGuard {
    fn default() -> Self {
        Self::new(DdcciConfig::default())
    }
}

impl HardwareDiscreteGuard {
    pub fn new(config: DdcciConfig) -> Self {
        Self {
            config,
            per_monitor_code: BTreeMap::new(),
        }
    }

    pub fn config(&self) -> &DdcciConfig {
        &self.config
    }

    pub fn set_config(&mut self, config: DdcciConfig) {
        self.config = config;
    }

    /// Executes `write_fn` only if the `(monitor, code)` discrete guard
    /// permits, retrying transient failures and recording only on success.
    #[allow(clippy::too_many_arguments)]
    pub fn write_guarded_with_config<F>(
        &mut self,
        monitor_id: &MonitorId,
        code: u8,
        target_value: u8,
        now: DateTime<Utc>,
        is_interactive_commit: bool,
        config_override: Option<&DdcciConfig>,
        mut write_fn: F,
    ) -> Result<HardwareWriteStatus, DisplayError>
    where
        F: FnMut(u8) -> Result<(), DisplayError>,
    {
        let cfg = config_override.unwrap_or(&self.config);
        let guard = self
            .per_monitor_code
            .entry((monitor_id.clone(), code))
            .or_default();

        if !guard.should_write(target_value, now, is_interactive_commit, cfg) {
            return Ok(HardwareWriteStatus::SkippedByGuard);
        }

        let operation = match code {
            0x14 => "Colour preset",
            0x60 => "Input source",
            _ => "Discrete VCP",
        };
        let target_str = format!("0x{target_value:02X}");
        let attempts = execute_guarded_write(cfg, operation, monitor_id, &target_str, || {
            write_fn(target_value)
        })?;
        guard.record_write(target_value, now);
        Ok(HardwareWriteStatus::Written { attempts })
    }
}

/// Manages per-monitor [`GenericVcpGuardState`] and retry budgets around
/// generic VCP writes (#67), mirroring [`HardwareRgbGainGuard`] with one
/// shared generic clock per Monitor (ADR-0007).
#[derive(Debug, Clone)]
pub struct HardwareGenericVcpGuard {
    config: DdcciConfig,
    per_monitor: BTreeMap<MonitorId, GenericVcpGuardState>,
}

impl Default for HardwareGenericVcpGuard {
    fn default() -> Self {
        Self::new(DdcciConfig::default())
    }
}

impl HardwareGenericVcpGuard {
    pub fn new(config: DdcciConfig) -> Self {
        Self {
            config,
            per_monitor: BTreeMap::new(),
        }
    }

    pub fn set_config(&mut self, config: DdcciConfig) {
        self.config = config;
    }

    /// Forgets the recorded generic writes for `monitor_id` so the next
    /// write re-arms regardless of delta/cooldown (wake-restore).
    pub fn invalidate(&mut self, monitor_id: &MonitorId) {
        if let Some(state) = self.per_monitor.get_mut(monitor_id) {
            state.invalidate();
        }
    }

    /// Executes `write_fn(code, percent)` only if the generic guard permits,
    /// retrying transient failures and recording only on success.
    #[allow(clippy::too_many_arguments)]
    pub fn write_guarded_with_config<F>(
        &mut self,
        monitor_id: &MonitorId,
        code: u8,
        target_percent: u8,
        now: DateTime<Utc>,
        is_interactive_commit: bool,
        config_override: Option<&DdcciConfig>,
        mut write_fn: F,
    ) -> Result<HardwareWriteStatus, DisplayError>
    where
        F: FnMut(u8, u8) -> Result<(), DisplayError>,
    {
        let cfg = config_override.unwrap_or(&self.config);
        let clamped = target_percent.min(100);
        let guard = self.per_monitor.entry(monitor_id.clone()).or_default();

        if !guard.should_write(code, clamped, now, is_interactive_commit, cfg) {
            return Ok(HardwareWriteStatus::SkippedByGuard);
        }

        let target_str = format!("0x{code:02X}={clamped}");
        let attempts = execute_guarded_write(cfg, "Generic VCP", monitor_id, &target_str, || {
            write_fn(code, clamped)
        })?;
        guard.record_write(code, clamped, now);
        Ok(HardwareWriteStatus::Written { attempts })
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
    fn power_guard_enforces_floors_and_retries_without_recording_failures() {
        let cfg = DdcciConfig {
            enabled: true,
            eeprom_min_delta_percent: 2,
            eeprom_min_interval_secs: 60,
            slider_debounce_ms: 250,
            max_retries: 2,
        };
        let mut guard = HardwarePowerGuard::new(cfg.clone());
        let mon = MonitorId("MON_PWR".to_string());
        let t0 = Utc.with_ymd_and_hms(2026, 11, 27, 12, 0, 0).unwrap();

        let mut writes = 0u32;
        let res = guard
            .write_guarded_with_config(&mon, t0, true, None, || {
                writes += 1;
                Ok(())
            })
            .unwrap();
        assert_eq!(res, HardwareWriteStatus::Written { attempts: 1 });

        // Interactive repeat inside debounce floor suppressed; at floor allowed.
        let res_skip = guard
            .write_guarded_with_config(&mon, t0 + Duration::milliseconds(100), true, None, || {
                writes += 1;
                Ok(())
            })
            .unwrap();
        assert_eq!(res_skip, HardwareWriteStatus::SkippedByGuard);
        assert_eq!(writes, 1);

        // Scheduled class respects the 60s cooldown floor.
        let res_sched = guard
            .write_guarded_with_config(&mon, t0 + Duration::seconds(30), false, None, || {
                writes += 1;
                Ok(())
            })
            .unwrap();
        assert_eq!(res_sched, HardwareWriteStatus::SkippedByGuard);

        // Transient failures retry and success records at the new timestamp.
        let mut calls = 0u32;
        let t1 = t0 + Duration::seconds(61);
        let res_retry = guard
            .write_guarded_with_config(&mon, t1, false, None, || {
                calls += 1;
                if calls < 3 {
                    Err(DisplayError::BackendFailure("i2c timeout".into()))
                } else {
                    writes += 1;
                    Ok(())
                }
            })
            .unwrap();
        assert_eq!(res_retry, HardwareWriteStatus::Written { attempts: 3 });

        // Exhausted retries do not record: an immediate interactive retry still fires.
        let t2 = t1 + Duration::seconds(61);
        let mut fail_calls = 0u32;
        let err = guard
            .write_guarded_with_config(&mon, t2, true, None, || {
                fail_calls += 1;
                Err(DisplayError::BackendFailure("bus error".into()))
            })
            .unwrap_err();
        assert!(matches!(err, DisplayError::BackendFailure(_)));
        assert_eq!(fail_calls, 3);
        let res_recover = guard
            .write_guarded_with_config(&mon, t2 + Duration::seconds(1), true, None, || {
                writes += 1;
                Ok(())
            })
            .unwrap();
        assert_eq!(res_recover, HardwareWriteStatus::Written { attempts: 1 });
        assert_eq!(writes, 3);

        // Disabled config blocks via override without mutating stored config.
        let disabled = DdcciConfig {
            enabled: false,
            ..cfg
        };
        let res_disabled = guard
            .write_guarded_with_config(
                &mon,
                t2 + Duration::seconds(120),
                true,
                Some(&disabled),
                || Ok(()),
            )
            .unwrap();
        assert_eq!(res_disabled, HardwareWriteStatus::SkippedByGuard);
        assert_eq!(guard.config(), &cfg);
    }

    #[test]
    fn generic_vcp_guard_enforces_shared_clock_floors_and_retries() {
        let cfg = DdcciConfig {
            enabled: true,
            eeprom_min_delta_percent: 2,
            eeprom_min_interval_secs: 60,
            slider_debounce_ms: 250,
            max_retries: 2,
        };
        let mut guard = HardwareGenericVcpGuard::new(cfg);
        let mon = MonitorId("MON_GEN".to_string());
        let t0 = Utc.with_ymd_and_hms(2026, 11, 27, 12, 0, 0).unwrap();

        let mut writes: Vec<(u8, u8)> = Vec::new();
        let res = guard
            .write_guarded_with_config(&mon, 0x62, 80, t0, false, None, |c, v| {
                writes.push((c, v));
                Ok(())
            })
            .unwrap();
        assert_eq!(res, HardwareWriteStatus::Written { attempts: 1 });
        // 1% scheduled delta deferred even after cooldown.
        let res_skip = guard
            .write_guarded_with_config(
                &mon,
                0x62,
                79,
                t0 + Duration::seconds(120),
                false,
                None,
                |c, v| {
                    writes.push((c, v));
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(res_skip, HardwareWriteStatus::SkippedByGuard);
        // Different code shares the cooldown clock.
        let res_cool = guard
            .write_guarded_with_config(
                &mon,
                0x20,
                10,
                t0 + Duration::seconds(30),
                false,
                None,
                |c, v| {
                    writes.push((c, v));
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(res_cool, HardwareWriteStatus::SkippedByGuard);
        assert_eq!(writes, vec![(0x62, 80)]);

        // Transient failures retry; exhausted retries do not record.
        let mut calls = 0u32;
        let res_retry = guard
            .write_guarded_with_config(
                &mon,
                0x62,
                40,
                t0 + Duration::seconds(61),
                false,
                None,
                |c, v| {
                    calls += 1;
                    if calls < 3 {
                        Err(DisplayError::BackendFailure("i2c timeout".into()))
                    } else {
                        writes.push((c, v));
                        Ok(())
                    }
                },
            )
            .unwrap();
        assert_eq!(res_retry, HardwareWriteStatus::Written { attempts: 3 });
        assert_eq!(writes, vec![(0x62, 80), (0x62, 40)]);
    }

    #[test]
    fn contrast_guard_enforces_floors_retries_and_preserves_override_config() {
        let cfg = DdcciConfig {
            enabled: true,
            eeprom_min_delta_percent: 2,
            eeprom_min_interval_secs: 60,
            slider_debounce_ms: 250,
            max_retries: 2,
        };
        let mut guard = HardwareContrastGuard::new(cfg.clone());
        let mon = MonitorId("MON_CONTRAST".to_string());
        let t0 = Utc.with_ymd_and_hms(2026, 11, 27, 12, 0, 0).unwrap();

        let mut writes = Vec::new();
        let res = guard
            .write_guarded_with_config(&mon, 80, t0, false, None, |v| {
                writes.push(v);
                Ok(())
            })
            .unwrap();
        assert_eq!(res, HardwareWriteStatus::Written { attempts: 1 });
        assert_eq!(writes, vec![80]);

        // Scheduled floors: 1% delta and 30s cooldown both skip (zero writes).
        let res_small = guard
            .write_guarded_with_config(&mon, 79, t0 + Duration::seconds(120), false, None, |v| {
                writes.push(v);
                Ok(())
            })
            .unwrap();
        assert_eq!(res_small, HardwareWriteStatus::SkippedByGuard);
        let res_cool = guard
            .write_guarded_with_config(&mon, 50, t0 + Duration::seconds(30), false, None, |v| {
                writes.push(v);
                Ok(())
            })
            .unwrap();
        assert_eq!(res_cool, HardwareWriteStatus::SkippedByGuard);
        assert_eq!(writes, vec![80]);

        // Interactive class bypasses scheduled floors.
        let res_int = guard
            .write_guarded_with_config(&mon, 81, t0 + Duration::seconds(35), true, None, |v| {
                writes.push(v);
                Ok(())
            })
            .unwrap();
        assert_eq!(res_int, HardwareWriteStatus::Written { attempts: 1 });
        assert_eq!(writes, vec![80, 81]);

        // Transient failures retry; exhausted retries do not record.
        let mut calls = 0u32;
        let t1 = t0 + Duration::seconds(200);
        let res_retry = guard
            .write_guarded_with_config(&mon, 60, t1, false, None, |v| {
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
        assert_eq!(writes, vec![80, 81, 60]);

        // Disabled override blocks without mutating the stored config.
        let disabled = DdcciConfig {
            enabled: false,
            ..cfg
        };
        let res_disabled = guard
            .write_guarded_with_config(
                &mon,
                40,
                t1 + Duration::seconds(120),
                true,
                Some(&disabled),
                |v| {
                    writes.push(v);
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(res_disabled, HardwareWriteStatus::SkippedByGuard);
        assert_eq!(guard.config(), &cfg);
        assert_eq!(writes, vec![80, 81, 60]);
    }

    #[test]
    fn discrete_guard_keeps_per_quantity_clocks_on_shared_floors() {
        let cfg = DdcciConfig::default();
        let mut guard = HardwareDiscreteGuard::new(cfg.clone());
        let mon = MonitorId("MON_DISC".to_string());
        let t0 = Utc.with_ymd_and_hms(2026, 11, 27, 12, 0, 0).unwrap();

        let mut writes: Vec<(u8, u8)> = Vec::new();
        // Input write at t0.
        let res = guard
            .write_guarded_with_config(&mon, 0x60, 0x11, t0, true, None, |v| {
                writes.push((0x60, v));
                Ok(())
            })
            .unwrap();
        assert_eq!(res, HardwareWriteStatus::Written { attempts: 1 });

        // A preset write in the same instant is NOT suppressed: each
        // quantity carries its own clock (per-quantity guard precedent).
        let res = guard
            .write_guarded_with_config(&mon, 0x14, 0x08, t0, true, None, |v| {
                writes.push((0x14, v));
                Ok(())
            })
            .unwrap();
        assert_eq!(res, HardwareWriteStatus::Written { attempts: 1 });
        assert_eq!(writes, vec![(0x60, 0x11), (0x14, 0x08)]);

        // Same-value rewrite suppressed in both classes.
        let res = guard
            .write_guarded_with_config(&mon, 0x60, 0x11, t0 + Duration::hours(1), true, None, |v| {
                writes.push((0x60, v));
                Ok(())
            })
            .unwrap();
        assert_eq!(res, HardwareWriteStatus::SkippedByGuard);

        // Interactive change inside the debounce floor suppressed; at the
        // floor it writes.
        let res = guard
            .write_guarded_with_config(
                &mon,
                0x60,
                0x12,
                t0 + Duration::milliseconds(100),
                true,
                None,
                |v| {
                    writes.push((0x60, v));
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(res, HardwareWriteStatus::SkippedByGuard);
        let res = guard
            .write_guarded_with_config(
                &mon,
                0x60,
                0x12,
                t0 + Duration::milliseconds(250),
                true,
                None,
                |v| {
                    writes.push((0x60, v));
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(res, HardwareWriteStatus::Written { attempts: 1 });

        // Scheduled class respects the 60 s cooldown on its own clock.
        let res = guard
            .write_guarded_with_config(
                &mon,
                0x14,
                0x01,
                t0 + Duration::seconds(30),
                false,
                None,
                |v| {
                    writes.push((0x14, v));
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(res, HardwareWriteStatus::SkippedByGuard);

        // Disabled override suppresses without mutating stored config.
        let disabled = DdcciConfig {
            enabled: false,
            ..cfg.clone()
        };
        let res = guard
            .write_guarded_with_config(
                &mon,
                0x14,
                0x01,
                t0 + Duration::seconds(120),
                true,
                Some(&disabled),
                |v| {
                    writes.push((0x14, v));
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(res, HardwareWriteStatus::SkippedByGuard);
        assert_eq!(guard.config(), &cfg);
        assert_eq!(writes, vec![(0x60, 0x11), (0x14, 0x08), (0x60, 0x12)]);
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
