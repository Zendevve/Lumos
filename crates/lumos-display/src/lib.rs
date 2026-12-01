//! Display Hardware Abstraction Layer (`DisplayBackend`) for Lumos.
//!
//! Provides cross-platform HAL types, [`MockDisplayBackend`] for tests, EDID and
//! EEPROM guard logic, and on Windows the full Win32 backend (`QueryDisplayConfig`,
//! worker-threaded GDI gamma + readback, `dxva2` DDC/CI, WMI backlight, and
//! `GdiIcmGammaRange` registry helper).

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use chrono::{DateTime, Utc};
use lumos_core::color::{GammaRamp, build_gamma_ramp};
use lumos_core::config::DdcciConfig;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::guard::{HardwareBrightnessGuard, HardwareWriteStatus};

pub mod edid;
pub mod guard;
pub mod mhc2;
pub mod registry;

#[cfg(windows)]
pub mod ddcci;
#[cfg(windows)]
pub mod gdi_gamma;
#[cfg(windows)]
pub mod topology;
#[cfg(windows)]
pub mod windows_backend;
#[cfg(windows)]
pub mod wmi;

#[cfg(windows)]
pub use windows_backend::WindowsDisplayBackend;

/// Stable display identifier derived from EDID or Windows device path.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct MonitorId(pub String);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RectI32 {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorInfo {
    pub id: MonitorId,
    pub device_name: String,
    pub friendly_name: String,
    pub is_primary: bool,
    pub is_internal_panel: bool,
    pub hdr_active: bool,
    #[serde(default)]
    pub acm_active: bool,
    pub supports_gdi_gamma: bool,
    pub supports_ddcci: bool,
    pub supports_wmi_brightness: bool,
    pub bounds: RectI32,
}

impl MonitorInfo {
    /// Returns `true` when GDI gamma ramps must be skipped (HDR, ACM, or unsupported).
    #[must_use]
    pub fn skips_gdi_gamma(&self) -> bool {
        self.hdr_active || self.acm_active || !self.supports_gdi_gamma
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DisplayCommand {
    pub rgb_multiplier: [f32; 3],
    pub software_brightness: f32,
    pub hardware_brightness: Option<u8>,
}

impl DisplayCommand {
    pub fn neutral() -> Self {
        Self {
            rgb_multiplier: [1.0, 1.0, 1.0],
            software_brightness: 1.0,
            hardware_brightness: None,
        }
    }
}

#[derive(Debug, Error)]
pub enum DisplayError {
    #[error("monitor not found: {0}")]
    MonitorNotFound(String),
    #[error("operation not supported on monitor {0}")]
    Unsupported(String),
    #[error("display backend I/O error: {0}")]
    BackendFailure(String),
}

pub trait DisplayBackend: Send + Sync {
    fn enumerate_monitors(&self) -> Result<Vec<MonitorInfo>, DisplayError>;
    /// Applies software color temperature / brightness LUT without issuing DDC/CI writes.
    fn apply_color(&self, monitor: &MonitorInfo, cmd: &DisplayCommand) -> Result<(), DisplayError>;
    fn read_hardware_brightness(&self, monitor: &MonitorInfo) -> Result<u8, DisplayError>;
    fn set_hardware_brightness(
        &self,
        monitor: &MonitorInfo,
        percent: u8,
    ) -> Result<(), DisplayError>;
    fn reset_all(&self) -> Result<(), DisplayError>;

    /// Reads back the currently active 16-bit GDI gamma ramp for `monitor`, if supported.
    fn read_gamma_ramp(&self, monitor: &MonitorInfo) -> Result<GammaRamp, DisplayError> {
        Err(DisplayError::Unsupported(monitor.id.0.clone()))
    }

    /// Returns the most recent gamma ramp applied by this backend for `monitor`, if tracked.
    fn last_applied_gamma_ramp(&self, _monitor: &MonitorInfo) -> Option<GammaRamp> {
        None
    }

    /// Applies hardware brightness enforcing the EEPROM protection policy and retries.
    fn set_hardware_brightness_with_policy(
        &self,
        monitor: &MonitorInfo,
        percent: u8,
        _now: DateTime<Utc>,
        _is_interactive_commit: bool,
        _config_override: Option<&DdcciConfig>,
    ) -> Result<HardwareWriteStatus, DisplayError> {
        self.set_hardware_brightness(monitor, percent)
            .map(|()| HardwareWriteStatus::Written { attempts: 1 })
    }

    /// Updates the stored DDC/CI EEPROM protection configuration.
    fn update_ddcci_config(&self, _config: DdcciConfig) {}

    /// Returns `true` if full-range extended GDI gamma (`GdiIcmGammaRange = 256`) is unlocked.
    fn is_extended_gamma_unlocked(&self) -> bool {
        false
    }

    /// Returns `true` if Lumos's quantized `MHC2` ICC bank is installed in Windows Color System.
    fn are_hdr_profiles_installed(&self) -> bool {
        false
    }

    /// Re-checks whether Lumos's quantized `MHC2` ICC bank is installed and returns the latest state.
    fn refresh_hdr_profiles_installed(&self) -> bool {
        self.are_hdr_profiles_installed()
    }
}

/// Creates the native system display backend on Windows.
pub fn create_system_backend() -> Result<Box<dyn DisplayBackend>, DisplayError> {
    create_system_backend_with_config(DdcciConfig::default())
}

/// Creates the native system display backend on Windows using the supplied [`DdcciConfig`].
pub fn create_system_backend_with_config(
    ddcci_config: DdcciConfig,
) -> Result<Box<dyn DisplayBackend>, DisplayError> {
    #[cfg(windows)]
    {
        Ok(Box::new(WindowsDisplayBackend::with_ddcci_config(
            ddcci_config,
        )?))
    }
    #[cfg(not(windows))]
    {
        let _ = ddcci_config;
        Err(DisplayError::Unsupported(
            "no native display backend implemented for this OS".to_string(),
        ))
    }
}

/// Deterministic in-memory [`DisplayBackend`] for unit/integration tests and dry runs.
#[derive(Debug, Default)]
pub struct MockDisplayBackend {
    monitors: Mutex<Vec<MonitorInfo>>,
    applied_commands: Mutex<BTreeMap<MonitorId, DisplayCommand>>,
    gamma_ramps: Mutex<BTreeMap<MonitorId, GammaRamp>>,
    last_applied_ramps: Mutex<BTreeMap<MonitorId, GammaRamp>>,
    hardware_brightness: Mutex<BTreeMap<MonitorId, u8>>,
    guard: Mutex<HardwareBrightnessGuard>,
    extended_gamma_unlocked: AtomicBool,
    hdr_profiles_installed: AtomicBool,
    apply_color_calls: AtomicUsize,
    set_hardware_calls: AtomicUsize,
}

impl MockDisplayBackend {
    pub fn with_monitors(monitors: Vec<MonitorInfo>) -> Self {
        let mut hw = BTreeMap::new();
        let mut ramps = BTreeMap::new();
        for mon in &monitors {
            if mon.supports_ddcci || mon.supports_wmi_brightness {
                hw.insert(mon.id.clone(), 80);
            }
            if !mon.skips_gdi_gamma() {
                ramps.insert(mon.id.clone(), GammaRamp::neutral());
            }
        }
        Self {
            monitors: Mutex::new(monitors),
            applied_commands: Mutex::new(BTreeMap::new()),
            gamma_ramps: Mutex::new(ramps),
            last_applied_ramps: Mutex::new(BTreeMap::new()),
            hardware_brightness: Mutex::new(hw),
            guard: Mutex::new(HardwareBrightnessGuard::default()),
            extended_gamma_unlocked: AtomicBool::new(false),
            hdr_profiles_installed: AtomicBool::new(false),
            apply_color_calls: AtomicUsize::new(0),
            set_hardware_calls: AtomicUsize::new(0),
        }
    }

    pub fn set_monitors(&self, monitors: Vec<MonitorInfo>) {
        let mut guard = self.monitors.lock().expect("mock lock poisoned");
        *guard = monitors;
    }

    pub fn set_extended_gamma_unlocked(&self, unlocked: bool) {
        self.extended_gamma_unlocked
            .store(unlocked, Ordering::SeqCst);
    }

    pub fn set_hdr_profiles_installed(&self, installed: bool) {
        self.hdr_profiles_installed
            .store(installed, Ordering::SeqCst);
    }

    pub fn corrupt_gamma_ramp(&self, id: &MonitorId, ramp: GammaRamp) {
        self.gamma_ramps
            .lock()
            .expect("mock lock poisoned")
            .insert(id.clone(), ramp);
    }

    pub fn apply_color_call_count(&self) -> usize {
        self.apply_color_calls.load(Ordering::SeqCst)
    }

    pub fn set_hardware_call_count(&self) -> usize {
        self.set_hardware_calls.load(Ordering::SeqCst)
    }

    pub fn last_command(&self, id: &MonitorId) -> Option<DisplayCommand> {
        self.applied_commands
            .lock()
            .expect("mock lock poisoned")
            .get(id)
            .copied()
    }
}

impl DisplayBackend for MockDisplayBackend {
    fn enumerate_monitors(&self) -> Result<Vec<MonitorInfo>, DisplayError> {
        Ok(self.monitors.lock().expect("mock lock poisoned").clone())
    }

    fn apply_color(&self, monitor: &MonitorInfo, cmd: &DisplayCommand) -> Result<(), DisplayError> {
        let monitors = self.monitors.lock().expect("mock lock poisoned");
        let Some(live) = monitors.iter().find(|m| m.id == monitor.id) else {
            return Err(DisplayError::MonitorNotFound(monitor.id.0.clone()));
        };
        if live.skips_gdi_gamma() {
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }
        drop(monitors);

        self.apply_color_calls.fetch_add(1, Ordering::SeqCst);
        let ramp = build_gamma_ramp(
            cmd.rgb_multiplier,
            cmd.software_brightness,
            self.is_extended_gamma_unlocked(),
        )
        .ramp;
        self.applied_commands
            .lock()
            .expect("mock lock poisoned")
            .insert(monitor.id.clone(), *cmd);
        self.gamma_ramps
            .lock()
            .expect("mock lock poisoned")
            .insert(monitor.id.clone(), ramp.clone());
        self.last_applied_ramps
            .lock()
            .expect("mock lock poisoned")
            .insert(monitor.id.clone(), ramp);
        Ok(())
    }

    fn read_hardware_brightness(&self, monitor: &MonitorInfo) -> Result<u8, DisplayError> {
        if !monitor.supports_ddcci && !monitor.supports_wmi_brightness {
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }
        self.hardware_brightness
            .lock()
            .expect("mock lock poisoned")
            .get(&monitor.id)
            .copied()
            .ok_or_else(|| DisplayError::MonitorNotFound(monitor.id.0.clone()))
    }

    fn set_hardware_brightness(
        &self,
        monitor: &MonitorInfo,
        percent: u8,
    ) -> Result<(), DisplayError> {
        let _ = self.set_hardware_brightness_with_policy(
            monitor,
            percent,
            crate::guard::utc_now(),
            true,
            None,
        )?;
        Ok(())
    }

    fn reset_all(&self) -> Result<(), DisplayError> {
        let monitors = self
            .monitors
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let mut cmds = self
            .applied_commands
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut ramps = self.gamma_ramps.lock().unwrap_or_else(|p| p.into_inner());
        let mut last = self
            .last_applied_ramps
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        for mon in &monitors {
            cmds.insert(mon.id.clone(), DisplayCommand::neutral());
            if !mon.skips_gdi_gamma() {
                ramps.insert(mon.id.clone(), GammaRamp::neutral());
                last.insert(mon.id.clone(), GammaRamp::neutral());
            }
        }
        Ok(())
    }

    fn read_gamma_ramp(&self, monitor: &MonitorInfo) -> Result<GammaRamp, DisplayError> {
        let monitors = self.monitors.lock().expect("mock lock poisoned");
        let Some(live) = monitors.iter().find(|m| m.id == monitor.id) else {
            return Err(DisplayError::MonitorNotFound(monitor.id.0.clone()));
        };
        if live.skips_gdi_gamma() {
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }
        drop(monitors);

        Ok(self
            .gamma_ramps
            .lock()
            .expect("mock lock poisoned")
            .get(&monitor.id)
            .cloned()
            .unwrap_or_else(GammaRamp::neutral))
    }

    fn last_applied_gamma_ramp(&self, monitor: &MonitorInfo) -> Option<GammaRamp> {
        self.last_applied_ramps
            .lock()
            .expect("mock lock poisoned")
            .get(&monitor.id)
            .cloned()
    }

    fn set_hardware_brightness_with_policy(
        &self,
        monitor: &MonitorInfo,
        percent: u8,
        now: DateTime<Utc>,
        is_interactive_commit: bool,
        config_override: Option<&DdcciConfig>,
    ) -> Result<HardwareWriteStatus, DisplayError> {
        let monitors = self.monitors.lock().expect("mock lock poisoned");
        if !monitors.iter().any(|m| m.id == monitor.id) {
            return Err(DisplayError::MonitorNotFound(monitor.id.0.clone()));
        }
        drop(monitors);

        if !monitor.supports_ddcci && !monitor.supports_wmi_brightness {
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }

        let mut guard = self.guard.lock().expect("mock lock poisoned");
        guard.write_guarded_with_config(
            &monitor.id,
            percent,
            now,
            is_interactive_commit,
            config_override,
            |pct| {
                self.set_hardware_calls.fetch_add(1, Ordering::SeqCst);
                self.hardware_brightness
                    .lock()
                    .expect("mock lock poisoned")
                    .insert(monitor.id.clone(), pct.min(100));
                Ok(())
            },
        )
    }

    fn update_ddcci_config(&self, config: DdcciConfig) {
        self.guard
            .lock()
            .expect("mock lock poisoned")
            .set_config(config);
    }

    fn is_extended_gamma_unlocked(&self) -> bool {
        self.extended_gamma_unlocked.load(Ordering::SeqCst)
    }

    fn are_hdr_profiles_installed(&self) -> bool {
        self.hdr_profiles_installed.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_monitor() -> MonitorInfo {
        MonitorInfo {
            id: MonitorId("DEL_41A2_SN123".to_string()),
            device_name: r"\\.\DISPLAY1".to_string(),
            friendly_name: "Dell U2723QE".to_string(),
            is_primary: true,
            is_internal_panel: false,
            hdr_active: false,
            acm_active: false,
            supports_gdi_gamma: true,
            supports_ddcci: true,
            supports_wmi_brightness: false,
            bounds: RectI32 {
                left: 0,
                top: 0,
                right: 3840,
                bottom: 2160,
            },
        }
    }

    #[test]
    fn mock_backend_applies_and_resets_monitors() {
        let mon = sample_monitor();
        let backend = MockDisplayBackend::with_monitors(vec![mon.clone()]);

        let cmd = DisplayCommand {
            rgb_multiplier: [1.0, 0.78, 0.52],
            software_brightness: 0.9,
            hardware_brightness: Some(50),
        };
        backend.apply_color(&mon, &cmd).unwrap();
        assert_eq!(backend.last_command(&mon.id), Some(cmd));

        backend.set_hardware_brightness(&mon, 42).unwrap();
        assert_eq!(backend.read_hardware_brightness(&mon).unwrap(), 42);

        backend.reset_all().unwrap();
        let neutral = DisplayCommand::neutral();
        assert_eq!(backend.last_command(&mon.id), Some(neutral));

        let unknown = MonitorInfo {
            id: MonitorId("UNKNOWN".to_string()),
            ..mon
        };
        let missing_err = backend.set_hardware_brightness(&unknown, 50);
        assert!(matches!(missing_err, Err(DisplayError::MonitorNotFound(_))));
    }
}
