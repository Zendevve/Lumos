//! Display Hardware Abstraction Layer (`DisplayBackend`) for Lumos.
//!
//! Provides cross-platform HAL types, [`MockDisplayBackend`] for tests, EDID and
//! EEPROM guard logic, and on Windows the full Win32 backend (`QueryDisplayConfig`,
//! worker-threaded GDI gamma + readback, `dxva2` DDC/CI, WMI backlight, and
//! `GdiIcmGammaRange` registry helper).

use std::collections::BTreeMap;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub mod edid;
pub mod guard;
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
    pub supports_gdi_gamma: bool,
    pub supports_ddcci: bool,
    pub supports_wmi_brightness: bool,
    pub bounds: RectI32,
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
}

/// Creates the native system display backend on Windows.
pub fn create_system_backend() -> Result<Box<dyn DisplayBackend>, DisplayError> {
    #[cfg(windows)]
    {
        Ok(Box::new(WindowsDisplayBackend::new()?))
    }
    #[cfg(not(windows))]
    {
        Err(DisplayError::Unsupported(
            "no native display backend implemented for this OS".to_string(),
        ))
    }
}

/// Deterministic in-memory [`DisplayBackend`] for unit/integration tests and dry runs.
#[derive(Debug, Default)]
pub struct MockDisplayBackend {
    monitors: Vec<MonitorInfo>,
    applied_commands: Mutex<BTreeMap<MonitorId, DisplayCommand>>,
    hardware_brightness: Mutex<BTreeMap<MonitorId, u8>>,
}

impl MockDisplayBackend {
    pub fn with_monitors(monitors: Vec<MonitorInfo>) -> Self {
        let mut hw = BTreeMap::new();
        for mon in &monitors {
            if mon.supports_ddcci || mon.supports_wmi_brightness {
                hw.insert(mon.id.clone(), 80);
            }
        }
        Self {
            monitors,
            applied_commands: Mutex::new(BTreeMap::new()),
            hardware_brightness: Mutex::new(hw),
        }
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
        Ok(self.monitors.clone())
    }

    fn apply_color(&self, monitor: &MonitorInfo, cmd: &DisplayCommand) -> Result<(), DisplayError> {
        if !self.monitors.iter().any(|m| m.id == monitor.id) {
            return Err(DisplayError::MonitorNotFound(monitor.id.0.clone()));
        }
        self.applied_commands
            .lock()
            .expect("mock lock poisoned")
            .insert(monitor.id.clone(), *cmd);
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
        if !self.monitors.iter().any(|m| m.id == monitor.id) {
            return Err(DisplayError::MonitorNotFound(monitor.id.0.clone()));
        }
        if !monitor.supports_ddcci && !monitor.supports_wmi_brightness {
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }
        self.hardware_brightness
            .lock()
            .expect("mock lock poisoned")
            .insert(monitor.id.clone(), percent.min(100));
        Ok(())
    }

    fn reset_all(&self) -> Result<(), DisplayError> {
        let mut cmds = self.applied_commands.lock().expect("mock lock poisoned");
        for mon in &self.monitors {
            cmds.insert(mon.id.clone(), DisplayCommand::neutral());
        }
        Ok(())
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
