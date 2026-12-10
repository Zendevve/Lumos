//! Unified Windows [`DisplayBackend`] combining `QueryDisplayConfig` topology,
//! worker-threaded GDI gamma ramps, `dxva2` DDC/CI with EEPROM protection,
//! WMI laptop backlight, and `GdiIcmGammaRange` registry integration.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::{DateTime, Utc};
use lumos_core::color::{GammaRamp, build_gamma_ramp};
use lumos_core::config::DdcciConfig;
use tracing::{debug, warn};
use windows::Win32::Foundation::LUID;

use crate::ddcci::DdcCiWorker;
use crate::ddcci::{
    VCP_CODE_POWER_OFF, capabilities_report_vcp_code, parse_ddc_capabilities,
    parse_rgb_gain_capabilities,
};
use crate::gdi_gamma::GdiGammaWorker;
use crate::guard::{
    HardwareBrightnessGuard, HardwareContrastGuard, HardwareDiscreteGuard, HardwareGenericVcpGuard,
    HardwarePowerGuard, HardwareRgbGainGuard, HardwareWriteStatus, utc_now,
};
use crate::registry::is_extended_gamma_unlocked;
use crate::topology::enumerate_display_topology;
use crate::wmi::{WmiBacklightWorker, matches_wmi_instance};
use crate::{
    DdcCapabilities, DisplayBackend, DisplayCommand, DisplayError, Mhc2ColorMode, MonitorId,
    MonitorInfo, RgbGainCapabilities,
};

#[derive(Debug, Clone)]
struct CachedMonitorMeta {
    info: MonitorInfo,
    connection_type: Option<String>,
    target_index_on_gdi: usize,
    wmi_instance_name: Option<String>,
    adapter_id: Option<LUID>,
    source_id: Option<u32>,
}

#[derive(Debug, Clone)]
struct ActiveWcsProfileState {
    adapter_id: LUID,
    source_id: u32,
    mode: Mhc2ColorMode,
    original_default: Option<String>,
    active_lumos_profile: String,
}

/// Production Windows display hardware backend routing all GDI, DDC/CI, and WMI
/// operations through dedicated background worker threads.
pub struct WindowsDisplayBackend {
    gdi_worker: GdiGammaWorker,
    ddc_worker: DdcCiWorker,
    wmi_worker: WmiBacklightWorker,
    guard: Mutex<HardwareBrightnessGuard>,
    contrast_guard: Mutex<HardwareContrastGuard>,
    rgb_gain_guard: Mutex<HardwareRgbGainGuard>,
    power_guard: Mutex<HardwarePowerGuard>,
    discrete_guard: Mutex<HardwareDiscreteGuard>,
    generic_guard: Mutex<HardwareGenericVcpGuard>,
    brightness_overrides: Mutex<BTreeMap<MonitorId, u8>>,
    rgb_gain_caps: Mutex<BTreeMap<MonitorId, RgbGainCapabilities>>,
    ddc_caps: Mutex<BTreeMap<MonitorId, DdcCapabilities>>,
    raw_capabilities: Mutex<BTreeMap<MonitorId, String>>,
    cache: Mutex<BTreeMap<MonitorId, CachedMonitorMeta>>,
    last_applied_ramps: Mutex<BTreeMap<MonitorId, GammaRamp>>,
    wcs_snapshots: Mutex<BTreeMap<MonitorId, ActiveWcsProfileState>>,
    sdr_white_failed: Mutex<BTreeSet<MonitorId>>,
    wcs_op_lock: Mutex<()>,
    hdr_profiles_installed: AtomicBool,
}

impl WindowsDisplayBackend {
    pub fn new() -> Result<Self, DisplayError> {
        Self::with_ddcci_config(DdcciConfig::default())
    }

    pub fn with_ddcci_config(ddcci_config: DdcciConfig) -> Result<Self, DisplayError> {
        let gdi_worker = GdiGammaWorker::spawn()?;
        let ddc_worker = DdcCiWorker::spawn()?;
        let wmi_worker = WmiBacklightWorker::spawn()?;
        let hdr_installed = crate::mhc2::are_hdr_profiles_installed();
        Ok(Self {
            gdi_worker,
            ddc_worker,
            wmi_worker,
            guard: Mutex::new(HardwareBrightnessGuard::new(ddcci_config.clone())),
            contrast_guard: Mutex::new(HardwareContrastGuard::new(ddcci_config.clone())),
            rgb_gain_guard: Mutex::new(HardwareRgbGainGuard::new(ddcci_config.clone())),
            power_guard: Mutex::new(HardwarePowerGuard::new(ddcci_config.clone())),
            discrete_guard: Mutex::new(HardwareDiscreteGuard::new(ddcci_config.clone())),
            generic_guard: Mutex::new(HardwareGenericVcpGuard::new(ddcci_config)),
            brightness_overrides: Mutex::new(BTreeMap::new()),
            rgb_gain_caps: Mutex::new(BTreeMap::new()),
            ddc_caps: Mutex::new(BTreeMap::new()),
            raw_capabilities: Mutex::new(BTreeMap::new()),
            cache: Mutex::new(BTreeMap::new()),
            last_applied_ramps: Mutex::new(BTreeMap::new()),
            wcs_snapshots: Mutex::new(BTreeMap::new()),
            sdr_white_failed: Mutex::new(BTreeSet::new()),
            wcs_op_lock: Mutex::new(()),
            hdr_profiles_installed: AtomicBool::new(hdr_installed),
        })
    }

    pub fn update_ddcci_config(&self, config: DdcciConfig) {
        let mut guard = self.guard.lock().expect("hardware guard mutex poisoned");
        guard.set_config(config.clone());
        drop(guard);
        let mut contrast_guard = self
            .contrast_guard
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        contrast_guard.set_config(config.clone());
        drop(contrast_guard);
        let mut rgb_guard = self
            .rgb_gain_guard
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        rgb_guard.set_config(config.clone());
        drop(rgb_guard);
        let mut power_guard = self.power_guard.lock().unwrap_or_else(|p| p.into_inner());
        power_guard.set_config(config.clone());
        drop(power_guard);
        let mut discrete_guard = self
            .discrete_guard
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        discrete_guard.set_config(config.clone());
        drop(discrete_guard);
        let mut generic_guard = self.generic_guard.lock().unwrap_or_else(|p| p.into_inner());
        generic_guard.set_config(config);
    }

    /// Effective brightness VCP code for `monitor` (#67 remap): the pushed
    /// override when present, else luminance `0x10`.
    pub fn brightness_vcp_code(&self, monitor: &MonitorInfo) -> u8 {
        self.brightness_overrides
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&monitor.id)
            .copied()
            .unwrap_or(lumos_core::color_backend::VCP_CODE_LUMINANCE)
    }

    /// Pushes per-monitor brightness VCP overrides (#67). Map update only:
    /// no hardware access, safe from the coordinator loop.
    pub fn set_brightness_vcp_overrides(&self, overrides: &BTreeMap<MonitorId, Option<u8>>) {
        let mut map = self
            .brightness_overrides
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        map.clear();
        for (id, code) in overrides {
            if let Some(code) = code {
                map.insert(id.clone(), *code);
            }
        }
    }

    /// Caps `(min, max)` hint for a remapped brightness `code` (#67), from
    /// the cached/probed capabilities; `None` for luminance (legacy path
    /// needs no hint) or when the panel reports no range for the code.
    fn brightness_range_hint(&self, monitor: &MonitorInfo, code: u8) -> Option<(u16, u16)> {
        if code == lumos_core::color_backend::VCP_CODE_LUMINANCE {
            return None;
        }
        let caps = self.ddc_capabilities(monitor);
        caps.range_for(code).map(|range| (range.min, range.max))
    }

    /// Forgets brightness/contrast/generic guard state for `monitor` so
    /// the next writes re-arm (wake-restore after power-off). Map updates
    /// only: no hardware access, safe on the coordinator loop.
    pub fn invalidate_hardware_apply_caches(&self, monitor: &MonitorInfo) {
        self.guard
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .invalidate(&monitor.id);
        self.contrast_guard
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .invalidate(&monitor.id);
        self.generic_guard
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .invalidate(&monitor.id);
    }

    /// Writes generic VCP `code` percent (#67) through the per-monitor
    /// generic guard after capability/denylist eligibility. Must only be
    /// called from hardware worker tasks.
    pub fn set_generic_vcp_with_policy(
        &self,
        monitor: &MonitorInfo,
        code: u8,
        percent: u8,
        now: DateTime<Utc>,
        is_interactive_commit: bool,
        config_override: Option<&DdcciConfig>,
    ) -> Result<HardwareWriteStatus, DisplayError> {
        if !monitor.supports_ddcci {
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }
        let meta = self.resolve_meta(monitor)?;
        if !meta.info.supports_ddcci {
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }
        let caps = self.ddc_capabilities(&meta.info);
        let range = match lumos_core::color_backend::generic_vcp_eligibility(code, &caps) {
            lumos_core::color_backend::GenericVcpEligibility::Eligible { range } => range,
            lumos_core::color_backend::GenericVcpEligibility::ReportedWithoutRange => {
                warn!(
                    monitor_id = %monitor.id.0,
                    code = format!("0x{code:02X}"),
                    "Generic VCP code reported without a range; refusing percent write"
                );
                return Err(DisplayError::Unsupported(monitor.id.0.clone()));
            }
            lumos_core::color_backend::GenericVcpEligibility::DeniedDedicated => {
                warn!(
                    monitor_id = %monitor.id.0,
                    code = format!("0x{code:02X}"),
                    "Generic VCP code has a dedicated surface; refusing generic write"
                );
                return Err(DisplayError::Unsupported(monitor.id.0.clone()));
            }
            lumos_core::color_backend::GenericVcpEligibility::NotReported => {
                warn!(
                    monitor_id = %monitor.id.0,
                    code = format!("0x{code:02X}"),
                    "Generic VCP code not reported by panel; refusing generic write"
                );
                return Err(DisplayError::Unsupported(monitor.id.0.clone()));
            }
        };

        let mut guard = self.generic_guard.lock().unwrap_or_else(|p| p.into_inner());
        guard.write_guarded_with_config(
            &monitor.id,
            code,
            percent,
            now,
            is_interactive_commit,
            config_override,
            |_code, pct| {
                let raw = lumos_core::color_backend::generic_percent_to_raw(pct, range);
                self.ddc_worker.set_generic_vcp(
                    &meta.info.device_name,
                    meta.target_index_on_gdi,
                    code,
                    u32::from(raw),
                )
            },
        )
    }

    /// Reads raw generic VCP `code` (#67) after eligibility. Must only be
    /// called from hardware worker tasks (read-only, no writes).
    pub fn read_generic_vcp(&self, monitor: &MonitorInfo, code: u8) -> Result<u16, DisplayError> {
        if !monitor.supports_ddcci {
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }
        let meta = self.resolve_meta(monitor)?;
        if !meta.info.supports_ddcci {
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }
        let caps = self.ddc_capabilities(&meta.info);
        match lumos_core::color_backend::generic_vcp_eligibility(code, &caps) {
            // Raw reads work without a parsed range.
            lumos_core::color_backend::GenericVcpEligibility::Eligible { .. }
            | lumos_core::color_backend::GenericVcpEligibility::ReportedWithoutRange => {}
            lumos_core::color_backend::GenericVcpEligibility::DeniedDedicated
            | lumos_core::color_backend::GenericVcpEligibility::NotReported => {
                warn!(
                    monitor_id = %monitor.id.0,
                    code = format!("0x{code:02X}"),
                    "Generic VCP code ineligible; refusing generic read"
                );
                return Err(DisplayError::Unsupported(monitor.id.0.clone()));
            }
        }
        self.ddc_worker
            .read_generic_vcp(&meta.info.device_name, meta.target_index_on_gdi, code)
    }

    /// Returns `true` when the cached MCCS capabilities string for `monitor`
    /// reports DDC power (`0xE1`). Cached-only (no I2C): the cache is warmed
    /// by the coordinator's RGB-gain capability probe; [`Self::
    /// set_display_power_off_with_policy`] re-checks with a fresh read on the
    /// worker before writing.
    pub fn supports_ddc_power_off(&self, monitor: &MonitorInfo) -> bool {
        if !monitor.supports_ddcci {
            return false;
        }
        self.raw_capabilities
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&monitor.id)
            .is_some_and(|caps| capabilities_report_vcp_code(caps, VCP_CODE_POWER_OFF))
    }

    /// Writes DDC/CI power standby/off (`0xE1`) through its own EEPROM guard
    /// (#69). Must only be called from hardware worker tasks: the capability
    /// re-check may read the capabilities string via the DDC worker.
    pub fn set_display_power_off_with_policy(
        &self,
        monitor: &MonitorInfo,
        now: DateTime<Utc>,
        is_interactive_commit: bool,
        config_override: Option<&DdcciConfig>,
    ) -> Result<HardwareWriteStatus, DisplayError> {
        if !monitor.supports_ddcci {
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }
        let meta = self.resolve_meta(monitor)?;
        if !meta.info.supports_ddcci {
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }
        let capable = self
            .capabilities_string(&meta.info)
            .is_some_and(|caps| capabilities_report_vcp_code(&caps, VCP_CODE_POWER_OFF));
        if !capable {
            warn!(
                monitor_id = %monitor.id.0,
                "DDC power (0xE1) not reported by panel; skipping power-off write"
            );
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }

        let mut guard = self.power_guard.lock().unwrap_or_else(|p| p.into_inner());
        guard.write_guarded_with_config(
            &monitor.id,
            now,
            is_interactive_commit,
            config_override,
            || {
                self.ddc_worker
                    .set_power_off(&meta.info.device_name, meta.target_index_on_gdi)
            },
        )
    }

    /// Reads one discrete VCP value (`0x60`/`0x14`, #66) via the DDC
    /// worker. Must only be called off the UI/message-pump thread.
    /// Bare-code panels (reported, unenumerated) read successfully;
    /// panels that do not report the code are unsupported.
    fn read_discrete_vcp(&self, monitor: &MonitorInfo, code: u8) -> Result<u8, DisplayError> {
        if !monitor.supports_ddcci {
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }
        let meta = self.resolve_meta(monitor)?;
        if !meta.info.supports_ddcci {
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }
        if !self.ddc_capabilities(&meta.info).reports_code(code) {
            warn!(
                monitor_id = %monitor.id.0,
                code = format!("0x{code:02X}"),
                "Discrete VCP code not reported by panel; skipping read"
            );
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }
        let raw = self.ddc_worker.read_vcp_feature(
            &meta.info.device_name,
            meta.target_index_on_gdi,
            code,
        )?;
        u8::try_from(raw).map_err(|_| {
            warn!(
                monitor_id = %monitor.id.0,
                code = format!("0x{code:02X}"),
                raw,
                "Discrete VCP read returned a value wider than u8"
            );
            DisplayError::BackendFailure(format!(
                "GetVCPFeatureAndVCPFeatureReply(0x{code:02X}) returned {raw}, wider than u8"
            ))
        })
    }

    /// Writes one discrete VCP value through the shared discrete guard
    /// (#66). Values the panel's capabilities did not enumerate are
    /// rejected with zero writes. Must only be called from hardware
    /// worker tasks.
    fn set_discrete_vcp_with_policy(
        &self,
        monitor: &MonitorInfo,
        code: u8,
        value: u8,
        now: DateTime<Utc>,
        is_interactive_commit: bool,
        config_override: Option<&DdcciConfig>,
    ) -> Result<HardwareWriteStatus, DisplayError> {
        if !monitor.supports_ddcci {
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }
        let meta = self.resolve_meta(monitor)?;
        if !meta.info.supports_ddcci {
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }
        let caps = self.ddc_capabilities(&meta.info);
        if !caps.reports_code(code) {
            warn!(
                monitor_id = %monitor.id.0,
                code = format!("0x{code:02X}"),
                "Discrete VCP code not reported by panel; skipping write"
            );
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }
        let enumerated = match code {
            crate::VCP_CODE_INPUT_SOURCE => caps.is_valid_input_source(value),
            crate::VCP_CODE_COLOR_PRESET => caps.is_valid_color_preset(value),
            _ => false,
        };
        if !enumerated {
            warn!(
                monitor_id = %monitor.id.0,
                code = format!("0x{code:02X}"),
                value = format!("0x{value:02X}"),
                "Discrete VCP value not enumerated by panel capabilities; skipping write"
            );
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }

        let mut guard = self
            .discrete_guard
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        guard.write_guarded_with_config(
            &monitor.id,
            code,
            value,
            now,
            is_interactive_commit,
            config_override,
            |v| {
                self.ddc_worker.set_vcp_feature(
                    &meta.info.device_name,
                    meta.target_index_on_gdi,
                    code,
                    v,
                )
            },
        )
    }

    /// Returns cached Hardware RGB Gain capabilities for `monitor`, reading
    /// and parsing the MCCS capabilities string on first use. Must only be
    /// called off the UI/message-pump thread (DDC/CI I2C can block).
    pub fn rgb_gain_capabilities(&self, monitor: &MonitorInfo) -> RgbGainCapabilities {
        if let Some(cached) = self
            .rgb_gain_caps
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&monitor.id)
            .copied()
        {
            return cached;
        }
        let caps = if monitor.supports_ddcci {
            match self.resolve_meta(monitor) {
                Ok(meta) if meta.info.supports_ddcci => {
                    match self
                        .ddc_worker
                        .read_capabilities_string(&meta.info.device_name, meta.target_index_on_gdi)
                    {
                        Ok(caps_str) => {
                            // Retain the raw string additively for the
                            // read-only diagnostics probe (#48); parse
                            // behaviour is unchanged.
                            self.raw_capabilities
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .insert(monitor.id.clone(), caps_str.clone());
                            // Parse the expanded capability facts (#63)
                            // from the same read; no extra hardware access.
                            self.ddc_caps
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .insert(monitor.id.clone(), parse_ddc_capabilities(&caps_str));
                            parse_rgb_gain_capabilities(&caps_str)
                        }
                        Err(err) => {
                            warn!(
                                monitor_id = %monitor.id.0,
                                error = %err,
                                "Failed to read DDC capabilities for RGB gain; treating as unsupported"
                            );
                            RgbGainCapabilities::default()
                        }
                    }
                }
                _ => RgbGainCapabilities::default(),
            }
        } else {
            RgbGainCapabilities::default()
        };
        self.rgb_gain_caps
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(monitor.id.clone(), caps);
        caps
    }

    /// Returns the retained raw MCCS capabilities string for `monitor`,
    /// reading it (read-only, via the DDC worker) on first use. Must only
    /// be called off the UI/message-pump thread (DDC/CI I2C can block).
    /// Diagnostics probe path (#48): never issues hardware writes.
    pub fn capabilities_string(&self, monitor: &MonitorInfo) -> Option<String> {
        if let Some(cached) = self
            .raw_capabilities
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&monitor.id)
            .cloned()
        {
            return Some(cached);
        }
        if !monitor.supports_ddcci {
            return None;
        }
        let meta = self.resolve_meta(monitor).ok()?;
        if !meta.info.supports_ddcci {
            return None;
        }
        match self
            .ddc_worker
            .read_capabilities_string(&meta.info.device_name, meta.target_index_on_gdi)
        {
            Ok(caps_str) => {
                self.raw_capabilities
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(monitor.id.clone(), caps_str.clone());
                self.rgb_gain_caps
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(monitor.id.clone(), parse_rgb_gain_capabilities(&caps_str));
                self.ddc_caps
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(monitor.id.clone(), parse_ddc_capabilities(&caps_str));
                Some(caps_str)
            }
            Err(err) => {
                warn!(
                    monitor_id = %monitor.id.0,
                    error = %err,
                    "Failed to read DDC capabilities for diagnostics probe"
                );
                None
            }
        }
    }

    /// Returns cached parsed DDC/CI capabilities for `monitor` (#63),
    /// reading and parsing the MCCS capabilities string on first use via
    /// [`WindowsDisplayBackend::capabilities_string`] (which also
    /// populates the RGB-gain cache). Must only be called off the
    /// UI/message-pump thread (DDC/CI I2C can block).
    pub fn ddc_capabilities(&self, monitor: &MonitorInfo) -> DdcCapabilities {
        if let Some(cached) = self
            .ddc_caps
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&monitor.id)
            .cloned()
        {
            return cached;
        }
        let caps = self
            .capabilities_string(monitor)
            .map_or_else(DdcCapabilities::default, |raw| parse_ddc_capabilities(&raw));
        self.ddc_caps
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(monitor.id.clone(), caps.clone());
        caps
    }

    /// Returns the connection type retained from topology enumeration.
    pub fn connection_type(&self, monitor: &MonitorInfo) -> Option<String> {
        {
            let cache = self.cache.lock().expect("topology cache mutex poisoned");
            if let Some(meta) = cache.get(&monitor.id)
                && let Some(found) = &meta.connection_type
            {
                return Some(found.clone());
            }
        }
        if monitor.is_internal_panel {
            Some("Internal".to_owned())
        } else {
            None
        }
    }

    /// Applies Hardware RGB Gain through its own EEPROM guard (ADR-0007).
    pub fn set_rgb_gain_with_policy(
        &self,
        monitor: &MonitorInfo,
        percent: crate::RgbGainPercent,
        now: DateTime<Utc>,
        is_interactive_commit: bool,
        config_override: Option<&DdcciConfig>,
    ) -> Result<HardwareWriteStatus, DisplayError> {
        if !monitor.supports_ddcci {
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }
        let meta = self.resolve_meta(monitor)?;
        if !meta.info.supports_ddcci {
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }
        let caps = self.rgb_gain_capabilities(&meta.info);
        if !caps.any() {
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }

        let mut guard = self
            .rgb_gain_guard
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        guard.write_guarded_with_config(
            &monitor.id,
            percent,
            now,
            is_interactive_commit,
            config_override,
            |pct| {
                let raw = caps.percent_to_raw(pct);
                self.ddc_worker
                    .set_rgb_gain(&meta.info.device_name, meta.target_index_on_gdi, raw)
            },
        )
    }

    /// Reads the panel's current contrast percent (#65), normalized
    /// against the caps-reported `0x12` range. Must only be called from
    /// hardware worker tasks (the caps query and VCP read both block).
    pub fn read_hardware_contrast(&self, monitor: &MonitorInfo) -> Result<u8, DisplayError> {
        if !monitor.supports_ddcci {
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }
        let meta = self.resolve_meta(monitor)?;
        if !meta.info.supports_ddcci {
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }
        let Some(range) = self.ddc_capabilities(&meta.info).contrast else {
            warn!(
                monitor_id = %monitor.id.0,
                "Panel does not report contrast (0x12); treating contrast read as unsupported"
            );
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        };
        let raw = self
            .ddc_worker
            .read_contrast(&meta.info.device_name, meta.target_index_on_gdi)?;
        Ok(range.raw_to_percent(raw))
    }

    /// Applies contrast through its own EEPROM guard (#65), normalized
    /// against the caps-reported `0x12` range. Must only be called from
    /// hardware worker tasks.
    pub fn set_contrast_with_policy(
        &self,
        monitor: &MonitorInfo,
        percent: u8,
        now: DateTime<Utc>,
        is_interactive_commit: bool,
        config_override: Option<&DdcciConfig>,
    ) -> Result<HardwareWriteStatus, DisplayError> {
        if !monitor.supports_ddcci {
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }
        let meta = self.resolve_meta(monitor)?;
        if !meta.info.supports_ddcci {
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }
        let Some(range) = self.ddc_capabilities(&meta.info).contrast else {
            warn!(
                monitor_id = %monitor.id.0,
                "Panel does not report contrast (0x12); skipping contrast write"
            );
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        };

        let clamped = percent.min(100);
        let mut guard = self
            .contrast_guard
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        guard.write_guarded_with_config(
            &monitor.id,
            clamped,
            now,
            is_interactive_commit,
            config_override,
            |pct| {
                let raw = range.percent_to_raw(pct);
                self.ddc_worker
                    .set_contrast(&meta.info.device_name, meta.target_index_on_gdi, raw)
            },
        )
    }

    /// Reads back the active 16-bit GDI gamma LUT for `monitor` on the GDI worker thread.
    pub fn read_gamma_ramp(&self, monitor: &MonitorInfo) -> Result<GammaRamp, DisplayError> {
        if monitor.skips_gdi_gamma() {
            return Err(DisplayError::Unsupported(format!(
                "{} (HDR, ACM, or GDI gamma unavailable)",
                monitor.id.0
            )));
        }
        let device_name = self.cached_device_for(monitor)?;
        match self.gdi_worker.read_ramp(&device_name) {
            Ok(ramp) => Ok(ramp),
            Err(err) => {
                if let Some(fresh) = self.refresh_topology_entry(&monitor.id) {
                    if fresh.skips_gdi_gamma() {
                        return Err(DisplayError::Unsupported(format!(
                            "{} (HDR, ACM, or GDI gamma unsupported)",
                            monitor.id.0
                        )));
                    }
                    if !fresh.device_name.eq_ignore_ascii_case(&device_name) {
                        return self.gdi_worker.read_ramp(&fresh.device_name);
                    }
                }
                Err(err)
            }
        }
    }

    fn sdr_white_is_failed(&self, id: &MonitorId) -> bool {
        self.sdr_white_failed
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(id)
    }

    /// SDR-white route decision for an enumerated monitor: HDR active, not a
    /// WMI panel, OS build supports the path, DisplayConfig source IDs are
    /// cached, and no prior SDR-white failure was recorded for the monitor.
    fn sdr_white_route(&self, meta: &CachedMonitorMeta) -> bool {
        lumos_core::color_backend::sdr_white_route_eligible(
            meta.info.hdr_active,
            meta.info.supports_wmi_brightness,
            crate::sdr_white::os_supports_sdr_white(),
            meta.adapter_id.is_some()
                && meta.source_id.is_some()
                && !self.sdr_white_is_failed(&meta.info.id),
        )
    }

    /// Attempts one SDR-white write; on failure warns, records the monitor
    /// as SDR-white-failed (capability loss sticks until the next topology
    /// enumeration), and returns the error so the caller falls back to DDC.
    fn try_set_sdr_white(&self, meta: &CachedMonitorMeta, percent: u8) -> Result<(), DisplayError> {
        let (Some(adapter_id), Some(source_id)) = (meta.adapter_id, meta.source_id) else {
            return Err(DisplayError::Unsupported(format!(
                "{} missing DisplayConfig sourceInfo IDs for SDR-white route",
                meta.info.id.0
            )));
        };
        crate::sdr_white::set_sdr_white_level(adapter_id, source_id, percent).map_err(|err| {
            warn!(
                monitor_id = %meta.info.id.0,
                percent = percent.min(100),
                error = %err,
                "SDR-white write failed; falling back to DDC/CI luminance"
            );
            self.sdr_white_failed
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(meta.info.id.clone());
            err
        })
    }

    /// Cheap cached capability probe for the coordinator loop: enumerated
    /// monitors only (no enumeration, no FFI on this path).
    pub fn sdr_white_capable(&self, monitor: &MonitorInfo) -> bool {
        let meta = {
            let cache = self.cache.lock().expect("topology cache mutex poisoned");
            cache.get(&monitor.id).cloned()
        };
        meta.as_ref().is_some_and(|meta| self.sdr_white_route(meta))
    }

    /// Applies hardware brightness through the EEPROM guard and retry controller.
    ///
    /// When `config_override` is provided, it applies only to this invocation without
    /// mutating the backend's stored [`DdcciConfig`].
    pub fn set_hardware_brightness_with_policy(
        &self,
        monitor: &MonitorInfo,
        percent: u8,
        now: DateTime<Utc>,
        is_interactive_commit: bool,
        config_override: Option<&DdcciConfig>,
    ) -> Result<HardwareWriteStatus, DisplayError> {
        if !monitor.supports_ddcci
            && !monitor.supports_wmi_brightness
            && !self.sdr_white_capable(monitor)
        {
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }

        let meta = self.resolve_meta(monitor)?;
        if !meta.info.supports_ddcci
            && !meta.info.supports_wmi_brightness
            && !self.sdr_white_route(&meta)
        {
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }

        // Brightness VCP remap (#67): resolved before the guard lock so a
        // caps probe never runs inside the guarded retry closure. Unset
        // resolves to luminance with no hint — the legacy path untouched.
        // A remap to a code without a parsed range also falls back to
        // legacy 0x10 (documented in
        // `lumos_core::color_backend::resolve_brightness_vcp_code`).
        let brightness_code = self.brightness_vcp_code(&meta.info);
        let range_hint = if meta.info.supports_ddcci {
            self.brightness_range_hint(&meta.info, brightness_code)
        } else {
            None
        };
        let brightness_code = if brightness_code != lumos_core::color_backend::VCP_CODE_LUMINANCE
            && range_hint.is_none()
        {
            lumos_core::color_backend::VCP_CODE_LUMINANCE
        } else {
            brightness_code
        };

        let mut guard = self.guard.lock().expect("hardware guard mutex poisoned");
        guard.write_guarded_with_config(
            &monitor.id,
            percent,
            now,
            is_interactive_commit,
            config_override,
            |pct| {
                // Exactly one route per attempt (no double-dim): WMI panels
                // keep their route; capable HDR monitors prefer SDR-white
                // and fall back to DDC/CI luminance in the same attempt.
                if meta.info.supports_wmi_brightness
                    && let Some(instance_name) = &meta.wmi_instance_name
                {
                    return self.wmi_worker.set_brightness(instance_name, pct);
                }
                if self.sdr_white_route(&meta) {
                    match self.try_set_sdr_white(&meta, pct) {
                        Ok(()) => return Ok(()),
                        Err(err) => {
                            if !meta.info.supports_ddcci {
                                return Err(err);
                            }
                        }
                    }
                }
                if meta.info.supports_ddcci {
                    return self.ddc_worker.set_brightness_with_code(
                        &meta.info.device_name,
                        meta.target_index_on_gdi,
                        pct,
                        brightness_code,
                        range_hint,
                    );
                }
                Err(DisplayError::Unsupported(monitor.id.0.clone()))
            },
        )
    }

    fn cached_device_for(&self, monitor: &MonitorInfo) -> Result<String, DisplayError> {
        let cache = self.cache.lock().expect("topology cache mutex poisoned");
        if let Some(meta) = cache.get(&monitor.id) {
            if meta.info.skips_gdi_gamma() {
                return Err(DisplayError::Unsupported(format!(
                    "{} (HDR, ACM, or GDI gamma unsupported)",
                    monitor.id.0
                )));
            }
            return Ok(meta.info.device_name.clone());
        }
        Ok(monitor.device_name.clone())
    }

    fn refresh_topology_entry(&self, id: &MonitorId) -> Option<MonitorInfo> {
        let topology = enumerate_display_topology().ok()?;
        let found_entry = topology.into_iter().find(|e| &e.info.id == id)?;
        let found = found_entry.info;
        let mut cache = self.cache.lock().expect("topology cache mutex poisoned");
        if let Some(existing) = cache.get_mut(id) {
            existing.info.device_name = found.device_name.clone();
            existing.info.hdr_active = found.hdr_active;
            existing.info.acm_active = found.acm_active;
            existing.info.supports_gdi_gamma = found.supports_gdi_gamma;
            existing.info.bounds = found.bounds;
            existing.info.is_primary = found.is_primary;
            existing.connection_type = Some(found_entry.connection_type.clone());
            existing.adapter_id = found_entry.adapter_id;
            existing.source_id = found_entry.source_id;
        }
        // Panel identity may have changed under the same Monitor ID.
        self.rgb_gain_caps
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(id);
        self.raw_capabilities
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(id);
        self.ddc_caps
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(id);
        Some(found)
    }

    fn restore_all_wcs_profiles(&self) -> Result<(), DisplayError> {
        let _op_guard = self.wcs_op_lock.lock().unwrap_or_else(|p| p.into_inner());
        let snapshots: BTreeMap<MonitorId, ActiveWcsProfileState> = {
            let mut guard = self.wcs_snapshots.lock().unwrap_or_else(|p| p.into_inner());
            std::mem::take(&mut *guard)
        };
        let mut first_err = None;
        for (id, st) in snapshots {
            if let Err(err) = crate::mhc2::restore_display_profile_association(
                st.adapter_id,
                st.source_id,
                st.mode,
                Some(&st.active_lumos_profile),
                st.original_default.as_deref(),
            ) {
                warn!(
                    monitor_id = %id.0,
                    error = %err,
                    "Failed restoring WCS display color profile during teardown"
                );
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }
        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    fn apply_ramp_with_gdi_fallback(
        &self,
        device_name: &str,
        monitor_id: &MonitorId,
        rgb_multiplier: [f32; 3],
        software_brightness: f32,
        extended_unlocked: bool,
    ) -> Result<(), DisplayError> {
        let output = build_gamma_ramp(rgb_multiplier, software_brightness, extended_unlocked);
        if output.clamped_by_gdi_limit {
            debug!(
                monitor_id = %monitor_id.0,
                "Gamma ramp clamped by Windows GDI readability bounds (GdiIcmGammaRange not unlocked)"
            );
        }

        match self.gdi_worker.apply_ramp(device_name, output.ramp.clone()) {
            Ok(()) => {
                self.last_applied_ramps
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(monitor_id.clone(), output.ramp);
                Ok(())
            }
            Err(err) if extended_unlocked && !output.ramp.passes_standard_gdi_bounds() => {
                warn!(
                    monitor_id = %monitor_id.0,
                    device = %device_name,
                    error = %err,
                    "SetDeviceGammaRamp rejected extended LUT (reboot may be pending after unlocking GdiIcmGammaRange); falling back to standard GDI bounds"
                );
                let fallback = build_gamma_ramp(rgb_multiplier, software_brightness, false);
                self.gdi_worker
                    .apply_ramp(device_name, fallback.ramp.clone())?;
                self.last_applied_ramps
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(monitor_id.clone(), fallback.ramp);
                Ok(())
            }
            Err(err) => Err(err),
        }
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
                    connection_type: Some(entry.connection_type.clone()),
                    info: entry.info,
                    target_index_on_gdi: entry.target_index_on_gdi,
                    wmi_instance_name: wmi_match,
                    adapter_id: entry.adapter_id,
                    source_id: entry.source_id,
                },
            );
        }

        *self.cache.lock().expect("topology cache mutex poisoned") = new_cache;
        // Fresh topology earns SDR-white one new chance per monitor.
        self.sdr_white_failed
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        let _ = self.refresh_hdr_profiles_installed();
        Ok(monitors)
    }

    fn apply_color(&self, monitor: &MonitorInfo, cmd: &DisplayCommand) -> Result<(), DisplayError> {
        // Software color updates MUST NOT trigger DDC/CI hardware writes during animation ticks.
        if monitor.skips_gdi_gamma() {
            warn!(
                monitor_id = %monitor.id.0,
                hdr_active = monitor.hdr_active,
                acm_active = monitor.acm_active,
                supports_gdi_gamma = monitor.supports_gdi_gamma,
                "Skipping GDI gamma ramp on HDR/ACM/unsupported display"
            );
            return Err(DisplayError::Unsupported(format!(
                "{} (HDR, ACM, or GDI gamma unsupported)",
                monitor.id.0
            )));
        }

        let device_name = self.cached_device_for(monitor)?;
        let extended_unlocked = is_extended_gamma_unlocked();

        match self.apply_ramp_with_gdi_fallback(
            &device_name,
            &monitor.id,
            cmd.rgb_multiplier,
            cmd.software_brightness,
            extended_unlocked,
        ) {
            Ok(()) => Ok(()),
            Err(err) => {
                if let Some(fresh) = self.refresh_topology_entry(&monitor.id) {
                    if fresh.skips_gdi_gamma() {
                        warn!(
                            monitor_id = %monitor.id.0,
                            hdr_active = fresh.hdr_active,
                            acm_active = fresh.acm_active,
                            "Monitor switched to HDR/ACM/unsupported during apply_color"
                        );
                        return Err(DisplayError::Unsupported(format!(
                            "{} (HDR, ACM, or GDI gamma unsupported)",
                            monitor.id.0
                        )));
                    }
                    if !fresh.device_name.eq_ignore_ascii_case(&device_name) {
                        return self.apply_ramp_with_gdi_fallback(
                            &fresh.device_name,
                            &monitor.id,
                            cmd.rgb_multiplier,
                            cmd.software_brightness,
                            extended_unlocked,
                        );
                    }
                }
                Err(err)
            }
        }
    }

    fn read_hardware_brightness(&self, monitor: &MonitorInfo) -> Result<u8, DisplayError> {
        if !monitor.supports_ddcci
            && !monitor.supports_wmi_brightness
            && !self.sdr_white_capable(monitor)
        {
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }

        let meta = self.resolve_meta(monitor)?;
        if meta.info.supports_wmi_brightness
            && let Some(instance_name) = &meta.wmi_instance_name
        {
            return self.wmi_worker.read_brightness(instance_name);
        }
        if self.sdr_white_route(&meta)
            && let (Some(adapter_id), Some(source_id)) = (meta.adapter_id, meta.source_id)
        {
            match crate::sdr_white::get_sdr_white_level(adapter_id, source_id) {
                Ok(raw) => return Ok(crate::sdr_white::sdr_white_percent_for_raw(raw)),
                Err(err) => {
                    warn!(
                        monitor_id = %meta.info.id.0,
                        error = %err,
                        "SDR-white read failed; falling back to DDC/CI luminance read"
                    );
                    self.sdr_white_failed
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .insert(meta.info.id.clone());
                    if !meta.info.supports_ddcci {
                        return Err(err);
                    }
                }
            }
        }
        if meta.info.supports_ddcci {
            let code = self.brightness_vcp_code(&meta.info);
            let hint = self.brightness_range_hint(&meta.info, code);
            // Remap without a parsed range falls back to legacy 0x10.
            let code = if code != lumos_core::color_backend::VCP_CODE_LUMINANCE && hint.is_none() {
                lumos_core::color_backend::VCP_CODE_LUMINANCE
            } else {
                code
            };
            return self.ddc_worker.read_brightness_with_code(
                &meta.info.device_name,
                meta.target_index_on_gdi,
                code,
                hint,
            );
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
        // Fast path: query topology directly without blocking on synchronous WMI/DDC/CI probes
        // so exit teardown (SIGINT / WM_ENDSESSION) restores GDI ramps immediately.
        let monitors: Vec<MonitorInfo> = match enumerate_display_topology() {
            Ok(entries) => entries.into_iter().map(|e| e.info).collect(),
            Err(err) => {
                warn!(error = %err, "Failed to re-enumerate during reset_all; using cached monitors");
                self.cache
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .values()
                    .map(|m| m.info.clone())
                    .collect()
            }
        };

        let mut seen_devices = HashSet::new();
        let mut device_names = Vec::new();
        let mut reset_ids = Vec::new();
        for mon in monitors {
            if !mon.skips_gdi_gamma() {
                reset_ids.push(mon.id);
                let key = mon.device_name.to_ascii_uppercase();
                if seen_devices.insert(key) {
                    device_names.push(mon.device_name);
                }
            }
        }

        let gdi_res = if device_names.is_empty() {
            Ok(())
        } else {
            let res = self.gdi_worker.reset_many(device_names);
            if res.is_ok() {
                let mut ramps = self
                    .last_applied_ramps
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                let neutral = GammaRamp::neutral();
                for id in reset_ids {
                    ramps.insert(id, neutral.clone());
                }
            }
            res
        };
        let wcs_res = self.restore_all_wcs_profiles();
        gdi_res.and(wcs_res)
    }

    fn read_gamma_ramp(&self, monitor: &MonitorInfo) -> Result<GammaRamp, DisplayError> {
        WindowsDisplayBackend::read_gamma_ramp(self, monitor)
    }

    fn last_applied_gamma_ramp(&self, monitor: &MonitorInfo) -> Option<GammaRamp> {
        self.last_applied_ramps
            .lock()
            .unwrap_or_else(|p| p.into_inner())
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
        WindowsDisplayBackend::set_hardware_brightness_with_policy(
            self,
            monitor,
            percent,
            now,
            is_interactive_commit,
            config_override,
        )
    }

    fn sdr_white_capable(&self, monitor: &MonitorInfo) -> bool {
        WindowsDisplayBackend::sdr_white_capable(self, monitor)
    }

    fn rgb_gain_capabilities(&self, monitor: &MonitorInfo) -> RgbGainCapabilities {
        WindowsDisplayBackend::rgb_gain_capabilities(self, monitor)
    }

    fn ddc_capabilities(&self, monitor: &MonitorInfo) -> DdcCapabilities {
        WindowsDisplayBackend::ddc_capabilities(self, monitor)
    }

    fn capabilities_string(&self, monitor: &MonitorInfo) -> Option<String> {
        WindowsDisplayBackend::capabilities_string(self, monitor)
    }

    fn connection_type(&self, monitor: &MonitorInfo) -> Option<String> {
        WindowsDisplayBackend::connection_type(self, monitor)
    }

    fn set_rgb_gain_with_policy(
        &self,
        monitor: &MonitorInfo,
        percent: crate::RgbGainPercent,
        now: DateTime<Utc>,
        is_interactive_commit: bool,
        config_override: Option<&DdcciConfig>,
    ) -> Result<HardwareWriteStatus, DisplayError> {
        WindowsDisplayBackend::set_rgb_gain_with_policy(
            self,
            monitor,
            percent,
            now,
            is_interactive_commit,
            config_override,
        )
    }

    fn read_hardware_contrast(&self, monitor: &MonitorInfo) -> Result<u8, DisplayError> {
        WindowsDisplayBackend::read_hardware_contrast(self, monitor)
    }

    fn set_contrast_with_policy(
        &self,
        monitor: &MonitorInfo,
        percent: u8,
        now: DateTime<Utc>,
        is_interactive_commit: bool,
        config_override: Option<&DdcciConfig>,
    ) -> Result<HardwareWriteStatus, DisplayError> {
        WindowsDisplayBackend::set_contrast_with_policy(
            self,
            monitor,
            percent,
            now,
            is_interactive_commit,
            config_override,
        )
    }

    fn supports_ddc_power_off(&self, monitor: &MonitorInfo) -> bool {
        WindowsDisplayBackend::supports_ddc_power_off(self, monitor)
    }

    fn set_display_power_off_with_policy(
        &self,
        monitor: &MonitorInfo,
        now: DateTime<Utc>,
        is_interactive_commit: bool,
        config_override: Option<&DdcciConfig>,
    ) -> Result<HardwareWriteStatus, DisplayError> {
        WindowsDisplayBackend::set_display_power_off_with_policy(
            self,
            monitor,
            now,
            is_interactive_commit,
            config_override,
        )
    }

    fn read_input_source(&self, monitor: &MonitorInfo) -> Result<u8, DisplayError> {
        self.read_discrete_vcp(monitor, crate::VCP_CODE_INPUT_SOURCE)
    }

    fn read_color_preset(&self, monitor: &MonitorInfo) -> Result<u8, DisplayError> {
        self.read_discrete_vcp(monitor, crate::VCP_CODE_COLOR_PRESET)
    }

    fn set_input_source_with_policy(
        &self,
        monitor: &MonitorInfo,
        value: u8,
        now: DateTime<Utc>,
        is_interactive_commit: bool,
        config_override: Option<&DdcciConfig>,
    ) -> Result<HardwareWriteStatus, DisplayError> {
        self.set_discrete_vcp_with_policy(
            monitor,
            crate::VCP_CODE_INPUT_SOURCE,
            value,
            now,
            is_interactive_commit,
            config_override,
        )
    }

    fn set_color_preset_with_policy(
        &self,
        monitor: &MonitorInfo,
        value: u8,
        now: DateTime<Utc>,
        is_interactive_commit: bool,
        config_override: Option<&DdcciConfig>,
    ) -> Result<HardwareWriteStatus, DisplayError> {
        self.set_discrete_vcp_with_policy(
            monitor,
            crate::VCP_CODE_COLOR_PRESET,
            value,
            now,
            is_interactive_commit,
            config_override,
        )
    }

    fn read_generic_vcp(&self, monitor: &MonitorInfo, code: u8) -> Result<u16, DisplayError> {
        WindowsDisplayBackend::read_generic_vcp(self, monitor, code)
    }

    fn set_generic_vcp_with_policy(
        &self,
        monitor: &MonitorInfo,
        code: u8,
        percent: u8,
        now: DateTime<Utc>,
        is_interactive_commit: bool,
        config_override: Option<&DdcciConfig>,
    ) -> Result<HardwareWriteStatus, DisplayError> {
        WindowsDisplayBackend::set_generic_vcp_with_policy(
            self,
            monitor,
            code,
            percent,
            now,
            is_interactive_commit,
            config_override,
        )
    }

    fn invalidate_hardware_apply_caches(&self, monitor: &MonitorInfo) {
        WindowsDisplayBackend::invalidate_hardware_apply_caches(self, monitor);
    }

    fn set_brightness_vcp_overrides(&self, overrides: &BTreeMap<MonitorId, Option<u8>>) {
        WindowsDisplayBackend::set_brightness_vcp_overrides(self, overrides);
    }

    fn brightness_vcp_code(&self, monitor: &MonitorInfo) -> u8 {
        WindowsDisplayBackend::brightness_vcp_code(self, monitor)
    }

    fn update_ddcci_config(&self, config: DdcciConfig) {
        WindowsDisplayBackend::update_ddcci_config(self, config);
    }

    fn is_extended_gamma_unlocked(&self) -> bool {
        is_extended_gamma_unlocked()
    }

    fn are_hdr_profiles_installed(&self) -> bool {
        self.hdr_profiles_installed.load(Ordering::Relaxed)
    }

    fn refresh_hdr_profiles_installed(&self) -> bool {
        let installed = crate::mhc2::are_hdr_profiles_installed();
        self.hdr_profiles_installed
            .store(installed, Ordering::SeqCst);
        installed
    }

    fn is_mhc2_profile_installed(&self, profile_name: &str) -> bool {
        crate::mhc2::is_mhc2_profile_installed(profile_name)
    }

    fn apply_mhc2_profile(
        &self,
        monitor: &MonitorInfo,
        profile_name: &str,
    ) -> Result<(), DisplayError> {
        let meta = self.resolve_meta(monitor)?;
        let (Some(adapter_id), Some(source_id)) = (meta.adapter_id, meta.source_id) else {
            return Err(DisplayError::Unsupported(format!(
                "{} missing DisplayConfig sourceInfo IDs for WCS association",
                monitor.id.0
            )));
        };
        let mode = Mhc2ColorMode::from_monitor(monitor);

        let _op_guard = self.wcs_op_lock.lock().unwrap_or_else(|p| p.into_inner());
        let existing = {
            self.wcs_snapshots
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(&monitor.id)
                .cloned()
        };

        let mut prev_lumos_profile = None;
        let mut need_snapshot = true;
        if let Some(prev) = existing {
            if prev.mode != mode || prev.adapter_id != adapter_id || prev.source_id != source_id {
                crate::mhc2::restore_display_profile_association(
                    prev.adapter_id,
                    prev.source_id,
                    prev.mode,
                    Some(&prev.active_lumos_profile),
                    prev.original_default.as_deref(),
                )?;
                self.wcs_snapshots
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&monitor.id);
            } else {
                need_snapshot = false;
                prev_lumos_profile = Some(prev.active_lumos_profile);
            }
        }

        let original_default = if need_snapshot {
            crate::mhc2::query_display_default_profile(adapter_id, source_id, mode)?
        } else {
            self.wcs_snapshots
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(&monitor.id)
                .and_then(|s| s.original_default.clone())
        };

        crate::mhc2::apply_display_profile_association(
            adapter_id,
            source_id,
            mode,
            profile_name,
            prev_lumos_profile.as_deref(),
        )?;

        self.wcs_snapshots
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(
                monitor.id.clone(),
                ActiveWcsProfileState {
                    adapter_id,
                    source_id,
                    mode,
                    original_default,
                    active_lumos_profile: profile_name.to_string(),
                },
            );
        Ok(())
    }

    fn restore_mhc2_profile(&self, monitor: &MonitorInfo) -> Result<(), DisplayError> {
        let _op_guard = self.wcs_op_lock.lock().unwrap_or_else(|p| p.into_inner());
        let existing = self
            .wcs_snapshots
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&monitor.id);
        let Some(st) = existing else {
            return Ok(());
        };
        crate::mhc2::restore_display_profile_association(
            st.adapter_id,
            st.source_id,
            st.mode,
            Some(&st.active_lumos_profile),
            st.original_default.as_deref(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lumos_core::color::kelvin_to_rgb;

    #[test]
    fn windows_backend_enumerates_monitors_and_reads_supported_hardware_safely() {
        let backend = WindowsDisplayBackend::new().expect("create WindowsDisplayBackend");
        let monitors = backend.enumerate_monitors().expect("enumerate_monitors");
        for mon in &monitors {
            if !mon.skips_gdi_gamma() {
                let ramp = backend
                    .read_gamma_ramp(mon)
                    .expect("read_gamma_ramp on active SDR monitor");
                assert!(ramp.is_monotonic());
            }
            if mon.supports_ddcci || mon.supports_wmi_brightness {
                let pct = backend
                    .read_hardware_brightness(mon)
                    .expect("read brightness on supported monitor");
                assert!(pct <= 100);

                // Verify policy disabled skips hardware writes cleanly without touching hardware
                // and without mutating the backend's stored DdcciConfig.
                let disabled_cfg = DdcciConfig {
                    enabled: false,
                    ..DdcciConfig::default()
                };
                let status = backend
                    .set_hardware_brightness_with_policy(
                        mon,
                        50,
                        utc_now(),
                        true,
                        Some(&disabled_cfg),
                    )
                    .expect("disabled ddcci config returns SkippedByGuard");
                assert_eq!(status, HardwareWriteStatus::SkippedByGuard);
                assert!(backend.guard.lock().expect("guard lock").config().enabled);
            }
        }

        let hdr_mon = MonitorInfo {
            id: MonitorId("TEST_HDR".to_string()),
            device_name: r"\\.\NONEXISTENT_HDR".to_string(),
            friendly_name: "HDR Test".to_string(),
            is_primary: false,
            is_internal_panel: false,
            hdr_active: true,
            acm_active: false,
            supports_gdi_gamma: false,
            supports_ddcci: false,
            supports_wmi_brightness: false,
            bounds: crate::RectI32 {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            },
            ddc_capabilities: None,
        };
        assert!(matches!(
            backend.apply_color(&hdr_mon, &DisplayCommand::neutral()),
            Err(DisplayError::Unsupported(_))
        ));
        assert!(matches!(
            backend.read_gamma_ramp(&hdr_mon),
            Err(DisplayError::Unsupported(_))
        ));
        assert!(matches!(
            backend.set_hardware_brightness(&hdr_mon, 50),
            Err(DisplayError::Unsupported(_))
        ));

        let missing_sdr = MonitorInfo {
            id: MonitorId("MISSING_SDR".to_string()),
            device_name: r"\\.\NONEXISTENT_SDR".to_string(),
            friendly_name: "Missing SDR".to_string(),
            is_primary: false,
            is_internal_panel: false,
            hdr_active: false,
            acm_active: false,
            supports_gdi_gamma: true,
            supports_ddcci: false,
            supports_wmi_brightness: false,
            bounds: crate::RectI32 {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            },
            ddc_capabilities: None,
        };
        assert!(
            backend
                .apply_color(&missing_sdr, &DisplayCommand::neutral())
                .is_err()
        );
        assert!(backend.read_gamma_ramp(&missing_sdr).is_err());
    }

    #[test]
    #[ignore = "mutates live display gamma/brightness briefly before restoring original values"]
    fn live_hardware_roundtrip_restores_original_state() {
        struct RampRestore<'a>(&'a WindowsDisplayBackend, Vec<(String, GammaRamp)>);
        impl Drop for RampRestore<'_> {
            fn drop(&mut self) {
                for (dev, ramp) in &self.1 {
                    let _ = self.0.gdi_worker.apply_ramp(dev, ramp.clone());
                }
            }
        }

        let backend = WindowsDisplayBackend::new().expect("create WindowsDisplayBackend");
        let monitors = backend.enumerate_monitors().expect("enumerate_monitors");
        assert!(!monitors.is_empty(), "need at least one active display");

        let mut originals = Vec::new();
        for mon in &monitors {
            if !mon.skips_gdi_gamma() {
                let orig = backend.read_gamma_ramp(mon).expect("read original ramp");
                originals.push((mon.device_name.clone(), orig));
            }
        }
        let _restore_guard = RampRestore(&backend, originals);

        for mon in &monitors {
            if !mon.skips_gdi_gamma() {
                let rgb_3400 = kelvin_to_rgb(3400.0);
                let expected = build_gamma_ramp(rgb_3400, 1.0, is_extended_gamma_unlocked()).ramp;
                backend
                    .apply_color(
                        mon,
                        &DisplayCommand {
                            rgb_multiplier: rgb_3400,
                            software_brightness: 1.0,
                            hardware_brightness: None,
                        },
                    )
                    .expect("apply 3400K GDI gamma");
                let readback = backend.read_gamma_ramp(mon).expect("read back 3400K ramp");
                assert_eq!(readback, expected);
            }

            if mon.supports_ddcci || mon.supports_wmi_brightness {
                let orig_hw = backend
                    .read_hardware_brightness(mon)
                    .expect("read original hardware brightness");
                let probe_pct = if orig_hw >= 95 {
                    orig_hw - 2
                } else {
                    orig_hw + 2
                };
                let res_set = backend.set_hardware_brightness(mon, probe_pct);
                let res_restore = backend.set_hardware_brightness(mon, orig_hw);
                res_set.expect("write hardware brightness");
                res_restore.expect("restore original hardware brightness");
                let after = backend
                    .read_hardware_brightness(mon)
                    .expect("read restored hardware brightness");
                assert_eq!(after, orig_hw);
            }
        }

        backend.reset_all().expect("reset_all neutral gamma");
        for mon in &monitors {
            if !mon.skips_gdi_gamma() {
                let after_reset = backend.read_gamma_ramp(mon).expect("read ramp after reset");
                assert_eq!(after_reset, GammaRamp::neutral());
            }
        }
    }

    #[test]
    fn windows_backend_queries_wcs_defaults_safely_without_mutating_displays() {
        let backend = WindowsDisplayBackend::new().expect("create WindowsDisplayBackend");
        let monitors = backend.enumerate_monitors().expect("enumerate_monitors");
        for mon in &monitors {
            let meta = backend.resolve_meta(mon).expect("resolve_meta");
            if let (Some(adapter_id), Some(source_id)) = (meta.adapter_id, meta.source_id) {
                let mode = Mhc2ColorMode::from_monitor(mon);
                let _default =
                    crate::mhc2::query_display_default_profile(adapter_id, source_id, mode)
                        .expect("query_display_default_profile should succeed or return None");
                let _list = crate::mhc2::query_display_associated_profiles(adapter_id, source_id)
                    .expect("query_display_associated_profiles should succeed cleanly");
            }
        }
    }

    #[test]
    #[ignore = "mutates live Windows WCS display color profile association briefly before restoring original state"]
    fn live_wcs_mhc2_association_roundtrip_restores_original_state() {
        struct WcsRestoreGuard<'a> {
            backend: &'a WindowsDisplayBackend,
            mon: MonitorInfo,
            adapter_id: LUID,
            source_id: u32,
            mode: Mhc2ColorMode,
            original_default: Option<String>,
        }
        impl Drop for WcsRestoreGuard<'_> {
            fn drop(&mut self) {
                let _ = self.backend.restore_mhc2_profile(&self.mon);
                let _ = crate::mhc2::restore_display_profile_association(
                    self.adapter_id,
                    self.source_id,
                    self.mode,
                    None,
                    self.original_default.as_deref(),
                );
            }
        }

        let backend = WindowsDisplayBackend::new().expect("create WindowsDisplayBackend");
        assert!(
            backend.are_hdr_profiles_installed(),
            "Run `lumos --setup-hdr` before running live WCS MHC2 association roundtrip test"
        );
        let monitors = backend.enumerate_monitors().expect("enumerate_monitors");
        let mon = monitors
            .iter()
            .find(|m| {
                backend
                    .resolve_meta(m)
                    .ok()
                    .is_some_and(|meta| meta.adapter_id.is_some() && meta.source_id.is_some())
            })
            .expect("need at least one DisplayConfig monitor")
            .clone();
        let meta = backend.resolve_meta(&mon).expect("resolve_meta");
        let adapter_id = meta.adapter_id.unwrap();
        let source_id = meta.source_id.unwrap();
        let mode = Mhc2ColorMode::from_monitor(&mon);

        let orig_default = crate::mhc2::query_display_default_profile(adapter_id, source_id, mode)
            .expect("query original WCS default");
        let _guard = WcsRestoreGuard {
            backend: &backend,
            mon: mon.clone(),
            adapter_id,
            source_id,
            mode,
            original_default: orig_default.clone(),
        };

        let prof_a = crate::mhc2::QuantizedMhc2Key::from_state(3400.0, 0.8).filename();
        let prof_b = crate::mhc2::QuantizedMhc2Key::from_state(4200.0, 0.9).filename();

        backend
            .apply_mhc2_profile(&mon, &prof_a)
            .expect("apply prof_a via WCS");
        let list_a = crate::mhc2::query_display_associated_profiles(adapter_id, source_id)
            .expect("query list after prof_a");
        assert!(
            list_a.iter().any(|p| p.eq_ignore_ascii_case(&prof_a)),
            "expected {prof_a} in WCS display list: {list_a:?}"
        );

        backend
            .apply_mhc2_profile(&mon, &prof_b)
            .expect("apply prof_b via WCS");
        let list_b = crate::mhc2::query_display_associated_profiles(adapter_id, source_id)
            .expect("query list after prof_b");
        assert!(list_b.iter().any(|p| p.eq_ignore_ascii_case(&prof_b)));
        assert!(
            !list_b.iter().any(|p| p.eq_ignore_ascii_case(&prof_a)),
            "previous Lumos profile {prof_a} should be disassociated on switch"
        );

        backend
            .restore_mhc2_profile(&mon)
            .expect("restore original WCS default");
        let after_restore_list =
            crate::mhc2::query_display_associated_profiles(adapter_id, source_id)
                .expect("query list after restore");
        assert!(
            !after_restore_list
                .iter()
                .any(|p| crate::mhc2::is_lumos_mhc2_filename(p)),
            "all Lumos MHC2 profiles must be removed on restore: {after_restore_list:?}"
        );
        let after_restore_default =
            crate::mhc2::query_display_default_profile(adapter_id, source_id, mode)
                .expect("query default after restore");
        assert_eq!(after_restore_default, orig_default);

        backend
            .apply_mhc2_profile(&mon, &prof_a)
            .expect("re-apply prof_a for reset_all check");
        backend.reset_all().expect("reset_all restores WCS profile");
        let after_reset_list =
            crate::mhc2::query_display_associated_profiles(adapter_id, source_id)
                .expect("query list after reset_all");
        assert!(
            !after_reset_list
                .iter()
                .any(|p| crate::mhc2::is_lumos_mhc2_filename(p)),
            "reset_all must disassociate Lumos MHC2 profiles: {after_reset_list:?}"
        );
    }
}
