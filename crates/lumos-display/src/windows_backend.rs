//! Unified Windows [`DisplayBackend`] combining `QueryDisplayConfig` topology,
//! worker-threaded GDI gamma ramps, `dxva2` DDC/CI with EEPROM protection,
//! WMI laptop backlight, and `GdiIcmGammaRange` registry integration.

use std::collections::{BTreeMap, HashSet};
use std::sync::Mutex;

use chrono::{DateTime, Utc};
use lumos_core::color::{GammaRamp, build_gamma_ramp};
use lumos_core::config::DdcciConfig;
use tracing::{debug, warn};

use crate::ddcci::DdcCiWorker;
use crate::gdi_gamma::GdiGammaWorker;
use crate::guard::{HardwareBrightnessGuard, HardwareWriteStatus, utc_now};
use crate::registry::is_extended_gamma_unlocked;
use crate::topology::enumerate_display_topology;
use crate::wmi::{WmiBacklightWorker, matches_wmi_instance};
use crate::{DisplayBackend, DisplayCommand, DisplayError, MonitorId, MonitorInfo};

#[derive(Debug, Clone)]
struct CachedMonitorMeta {
    info: MonitorInfo,
    target_index_on_gdi: usize,
    wmi_instance_name: Option<String>,
}

/// Production Windows display hardware backend routing all GDI, DDC/CI, and WMI
/// operations through dedicated background worker threads.
pub struct WindowsDisplayBackend {
    gdi_worker: GdiGammaWorker,
    ddc_worker: DdcCiWorker,
    wmi_worker: WmiBacklightWorker,
    guard: Mutex<HardwareBrightnessGuard>,
    cache: Mutex<BTreeMap<MonitorId, CachedMonitorMeta>>,
}

impl WindowsDisplayBackend {
    pub fn new() -> Result<Self, DisplayError> {
        Self::with_ddcci_config(DdcciConfig::default())
    }

    pub fn with_ddcci_config(ddcci_config: DdcciConfig) -> Result<Self, DisplayError> {
        let gdi_worker = GdiGammaWorker::spawn()?;
        let ddc_worker = DdcCiWorker::spawn()?;
        let wmi_worker = WmiBacklightWorker::spawn()?;
        Ok(Self {
            gdi_worker,
            ddc_worker,
            wmi_worker,
            guard: Mutex::new(HardwareBrightnessGuard::new(ddcci_config)),
            cache: Mutex::new(BTreeMap::new()),
        })
    }

    pub fn update_ddcci_config(&self, config: DdcciConfig) {
        let mut guard = self.guard.lock().expect("hardware guard mutex poisoned");
        guard.set_config(config);
    }

    /// Reads back the active 16-bit GDI gamma LUT for `monitor` on the GDI worker thread.
    pub fn read_gamma_ramp(&self, monitor: &MonitorInfo) -> Result<GammaRamp, DisplayError> {
        if monitor.hdr_active || !monitor.supports_gdi_gamma {
            return Err(DisplayError::Unsupported(format!(
                "{} (GDI gamma unavailable)",
                monitor.id.0
            )));
        }
        self.gdi_worker.read_ramp(&monitor.device_name)
    }

    /// Applies hardware brightness through the EEPROM guard and retry controller.
    pub fn set_hardware_brightness_with_policy(
        &self,
        monitor: &MonitorInfo,
        percent: u8,
        now: DateTime<Utc>,
        is_interactive_commit: bool,
        config_override: Option<&DdcciConfig>,
    ) -> Result<HardwareWriteStatus, DisplayError> {
        if !monitor.supports_ddcci && !monitor.supports_wmi_brightness {
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }

        let meta = self.resolve_meta(monitor)?;

        let mut guard = self.guard.lock().expect("hardware guard mutex poisoned");
        if let Some(cfg) = config_override {
            guard.set_config(cfg.clone());
        }

        guard.write_guarded(&monitor.id, percent, now, is_interactive_commit, |pct| {
            if monitor.supports_wmi_brightness {
                if let Some(instance_name) = &meta.wmi_instance_name {
                    return self.wmi_worker.set_brightness(instance_name, pct);
                }
            }
            if monitor.supports_ddcci {
                return self.ddc_worker.set_brightness(
                    &meta.info.device_name,
                    meta.target_index_on_gdi,
                    pct,
                );
            }
            Err(DisplayError::Unsupported(monitor.id.0.clone()))
        })
    }

    fn resolve_meta(&self, monitor: &MonitorInfo) -> Result<CachedMonitorMeta, DisplayError> {
        {
            let cache = self.cache.lock().expect("topology cache mutex poisoned");
            if let Some(meta) = cache.get(&monitor.id) {
                return Ok(meta.clone());
            }
        }

        let _ = self.enumerate_monitors()?;
        let cache = self.cache.lock().expect("topology cache mutex poisoned");
        cache
            .get(&monitor.id)
            .cloned()
            .ok_or_else(|| DisplayError::MonitorNotFound(monitor.id.0.clone()))
    }
}

impl DisplayBackend for WindowsDisplayBackend {
    fn enumerate_monitors(&self) -> Result<Vec<MonitorInfo>, DisplayError> {
        let topology = enumerate_display_topology()?;
        let wmi_devices = match self.wmi_worker.list_devices() {
            Ok(list) => list,
            Err(err) => {
                debug!(error = %err, "WMI backlight enumeration failed; continuing without WMI");
                Vec::new()
            }
        };

        let mut new_cache = BTreeMap::new();
        let mut monitors = Vec::with_capacity(topology.len());

        for mut entry in topology {
            let mut wmi_match = wmi_devices
                .iter()
                .find(|w| matches_wmi_instance(&entry.device_path, &w.instance_name))
                .map(|w| w.instance_name.clone());

            if wmi_match.is_none() && entry.info.is_internal_panel && wmi_devices.len() == 1 {
                wmi_match = Some(wmi_devices[0].instance_name.clone());
            }

            if wmi_match.is_some() {
                entry.info.supports_wmi_brightness = true;
            } else {
                entry.info.supports_ddcci = self
                    .ddc_worker
                    .probe_support(&entry.info.device_name, entry.target_index_on_gdi);
            }

            monitors.push(entry.info.clone());
            new_cache.insert(
                entry.info.id.clone(),
                CachedMonitorMeta {
                    info: entry.info,
                    target_index_on_gdi: entry.target_index_on_gdi,
                    wmi_instance_name: wmi_match,
                },
            );
        }

        *self.cache.lock().expect("topology cache mutex poisoned") = new_cache;
        Ok(monitors)
    }

    fn apply_color(&self, monitor: &MonitorInfo, cmd: &DisplayCommand) -> Result<(), DisplayError> {
        // Software color updates MUST NOT trigger DDC/CI hardware writes during animation ticks.
        if monitor.hdr_active || !monitor.supports_gdi_gamma {
            warn!(
                monitor_id = %monitor.id.0,
                hdr_active = monitor.hdr_active,
                supports_gdi_gamma = monitor.supports_gdi_gamma,
                "Skipping GDI gamma ramp on HDR/unsupported display"
            );
            return Err(DisplayError::Unsupported(format!(
                "{} (HDR or GDI gamma unsupported)",
                monitor.id.0
            )));
        }

        let extended_unlocked = is_extended_gamma_unlocked();
        let output = build_gamma_ramp(
            cmd.rgb_multiplier,
            cmd.software_brightness,
            extended_unlocked,
        );
        if output.clamped_by_gdi_limit {
            debug!(
                monitor_id = %monitor.id.0,
                "Gamma ramp clamped by Windows GDI readability bounds (GdiIcmGammaRange not unlocked)"
            );
        }

        self.gdi_worker
            .apply_ramp(&monitor.device_name, output.ramp)
    }

    fn read_hardware_brightness(&self, monitor: &MonitorInfo) -> Result<u8, DisplayError> {
        if !monitor.supports_ddcci && !monitor.supports_wmi_brightness {
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }

        let meta = self.resolve_meta(monitor)?;
        if monitor.supports_wmi_brightness {
            if let Some(instance_name) = &meta.wmi_instance_name {
                return self.wmi_worker.read_brightness(instance_name);
            }
        }
        if monitor.supports_ddcci {
            return self
                .ddc_worker
                .read_brightness(&meta.info.device_name, meta.target_index_on_gdi);
        }

        Err(DisplayError::Unsupported(monitor.id.0.clone()))
    }

    fn set_hardware_brightness(
        &self,
        monitor: &MonitorInfo,
        percent: u8,
    ) -> Result<(), DisplayError> {
        let _ =
            self.set_hardware_brightness_with_policy(monitor, percent, utc_now(), true, None)?;
        Ok(())
    }

    fn reset_all(&self) -> Result<(), DisplayError> {
        let monitors = match self.enumerate_monitors() {
            Ok(list) => list,
            Err(err) => {
                warn!(error = %err, "Failed to re-enumerate during reset_all; using cached monitors");
                self.cache
                    .lock()
                    .expect("topology cache mutex poisoned")
                    .values()
                    .map(|m| m.info.clone())
                    .collect()
            }
        };

        let mut seen_devices = HashSet::new();
        let mut device_names = Vec::new();
        for mon in monitors {
            if mon.supports_gdi_gamma && !mon.hdr_active {
                let key = mon.device_name.to_ascii_uppercase();
                if seen_devices.insert(key) {
                    device_names.push(mon.device_name);
                }
            }
        }

        if device_names.is_empty() {
            return Ok(());
        }

        self.gdi_worker.reset_many(device_names)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_backend_enumerates_monitors_and_reads_supported_hardware_safely() {
        let backend = WindowsDisplayBackend::new().expect("create WindowsDisplayBackend");
        let monitors = backend.enumerate_monitors().expect("enumerate_monitors");
        for mon in &monitors {
            if mon.supports_gdi_gamma && !mon.hdr_active {
                let _ = backend.read_gamma_ramp(mon);
            }
            if mon.supports_ddcci || mon.supports_wmi_brightness {
                let pct = backend
                    .read_hardware_brightness(mon)
                    .expect("read brightness on supported monitor");
                assert!(pct <= 100);
            }
        }
    }
}
