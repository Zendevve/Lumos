//! Display Hardware Abstraction Layer (`DisplayBackend`) for Lumos.
//!
//! Provides cross-platform HAL types, [`MockDisplayBackend`] for tests, EDID and
//! EEPROM guard logic, and on Windows the full Win32 backend (`QueryDisplayConfig`,
//! worker-threaded GDI gamma + readback, `dxva2` DDC/CI, WMI backlight, and
//! `GdiIcmGammaRange` registry helper).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Instant;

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
pub mod sdr_white;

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

pub use lumos_core::color_backend::{
    DdcCapabilities, ReportedVcpRange, RgbGainCapabilities, RgbGainPercent, VCP_CODE_COLOR_PRESET,
    VCP_CODE_INPUT_SOURCE, VcpRange, color_preset_label, input_source_label,
};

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
    /// Parsed DDC/CI capabilities (#63) once probed for this Monitor;
    /// `None` until a capabilities probe lands (topology enumeration
    /// never reads the MCCS string).
    #[serde(default)]
    pub ddc_capabilities: Option<DdcCapabilities>,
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

/// Windows Color System association mode for an `MHC2 Profile`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mhc2ColorMode {
    /// `CPST_EXTENDED_DISPLAY_COLOR_MODE` (`associateasadvancedcolor = true`) for HDR / ACM.
    Extended,
    /// `CPST_STANDARD_DISPLAY_COLOR_MODE` (`associateasadvancedcolor = false`) for explicit SDR `Mhc2`.
    Standard,
}

impl Mhc2ColorMode {
    #[must_use]
    pub fn from_monitor(monitor: &MonitorInfo) -> Self {
        if monitor.hdr_active || monitor.acm_active {
            Self::Extended
        } else {
            Self::Standard
        }
    }
}

#[derive(Debug, Clone, Error)]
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
    /// Required: no default bypass ÃƒÂ¢Ã¢â€šÂ¬Ã¢â‚¬Â every adapter must route through the guard.
    fn set_hardware_brightness_with_policy(
        &self,
        monitor: &MonitorInfo,
        percent: u8,
        now: DateTime<Utc>,
        is_interactive_commit: bool,
        config_override: Option<&DdcciConfig>,
    ) -> Result<HardwareWriteStatus, DisplayError>;

    /// Returns `true` when the Hardware Brightness target for `monitor`
    /// should prefer the HDR SDR-white-level route ([`lumos_core::color_backend::sdr_white_raw_for_percent`]
    /// encoding) over DDC/CI luminance. Cheap and cached: implementations
    /// must not enumerate topology or issue DDC/CI reads, because the
    /// coordinator queries this on its loop. Default: unsupported.
    fn sdr_white_capable(&self, _monitor: &MonitorInfo) -> bool {
        false
    }

    /// Returns the Monitor's Hardware RGB Gain capabilities (per-channel
    /// raw maximum when the VCP code exists). Expensive DDC/CI reads must
    /// only be called from hardware worker threads, never the UI thread.
    fn rgb_gain_capabilities(&self, monitor: &MonitorInfo) -> RgbGainCapabilities;

    /// Returns the Monitor's parsed DDC/CI capabilities (#63): contrast
    /// range, colour-preset/input valid values, and the generic reported
    /// VCP code list. Read-only: must never issue hardware writes.
    /// Expensive DDC/CI reads must only be called from hardware worker
    /// threads, never the UI thread. The default implementation returns
    /// the capabilities carried on [`MonitorInfo`] (empty when unprobed).
    fn ddc_capabilities(&self, monitor: &MonitorInfo) -> DdcCapabilities {
        monitor.ddc_capabilities.clone().unwrap_or_default()
    }

    /// Returns the raw MCCS capabilities string for `monitor` when available.
    /// Read-only: must never issue hardware writes. Expensive DDC/CI reads
    /// must only be called from hardware worker threads, never the UI thread.
    fn capabilities_string(&self, _monitor: &MonitorInfo) -> Option<String> {
        None
    }

    /// Returns the human-readable connection type for `monitor`
    /// (e.g. `HDMI`, `DisplayPort`, `Internal (LVDS)`) when known.
    fn connection_type(&self, monitor: &MonitorInfo) -> Option<String> {
        if monitor.is_internal_panel {
            Some("Internal".to_owned())
        } else {
            None
        }
    }

    /// Applies Hardware RGB Gain percent enforcing the EEPROM protection
    /// policy and retries. Required: no default bypass.
    fn set_rgb_gain_with_policy(
        &self,
        monitor: &MonitorInfo,
        percent: RgbGainPercent,
        now: DateTime<Utc>,
        is_interactive_commit: bool,
        config_override: Option<&DdcciConfig>,
    ) -> Result<HardwareWriteStatus, DisplayError>;

    /// Reads the current input source (`0x60`, #66) for `monitor`.
    /// Capability-gated by implementers: a panel that does not report the
    /// code yields [`DisplayError::Unsupported`]. Bare-code panels (code
    /// reported, no value list) still read successfully. Must only be
    /// called from hardware worker tasks. Default: unsupported.
    fn read_input_source(&self, monitor: &MonitorInfo) -> Result<u8, DisplayError> {
        Err(DisplayError::Unsupported(monitor.id.0.clone()))
    }

    /// Reads the current colour-temperature preset (`0x14`, #66) for
    /// `monitor`, with the same gating as [`Self::read_input_source`].
    /// Independent of Lumos's continuous Kelvin path (panel-internal
    /// preset only). Default: unsupported.
    fn read_color_preset(&self, monitor: &MonitorInfo) -> Result<u8, DisplayError> {
        Err(DisplayError::Unsupported(monitor.id.0.clone()))
    }

    /// Writes an input-source (`0x60`) value enforcing the EEPROM
    /// protection policy and retries (#66). Implementers must reject
    /// values the panel's capabilities did not enumerate (zero writes).
    /// Must only be called from hardware worker tasks. Default:
    /// unsupported (no bypass).
    fn set_input_source_with_policy(
        &self,
        _monitor: &MonitorInfo,
        _value: u8,
        _now: DateTime<Utc>,
        _is_interactive_commit: bool,
        _config_override: Option<&DdcciConfig>,
    ) -> Result<HardwareWriteStatus, DisplayError> {
        Err(DisplayError::Unsupported(_monitor.id.0.clone()))
    }

    /// Writes a colour-preset (`0x14`) value with the same policy and
    /// caps-validation contract as [`Self::set_input_source_with_policy`].
    /// Default: unsupported (no bypass).
    fn set_color_preset_with_policy(
        &self,
        _monitor: &MonitorInfo,
        _value: u8,
        _now: DateTime<Utc>,
        _is_interactive_commit: bool,
        _config_override: Option<&DdcciConfig>,
    ) -> Result<HardwareWriteStatus, DisplayError> {
        Err(DisplayError::Unsupported(_monitor.id.0.clone()))
    }

    /// Returns `true` when `monitor` reports DDC/CI power (`0xE1`)
    /// standby/off capability. Cheap/cached: safe to call from the
    /// coordinator loop; never issues a hardware read or write.
    fn supports_ddc_power_off(&self, monitor: &MonitorInfo) -> bool;

    /// Writes DDC/CI power standby/off (`0xE1`) enforcing the power guard
    /// policy and retries (#69). Required: no default bypass. Must only be
    /// called from hardware worker tasks, never the UI/message-pump thread.
    fn set_display_power_off_with_policy(
        &self,
        monitor: &MonitorInfo,
        now: DateTime<Utc>,
        is_interactive_commit: bool,
        config_override: Option<&DdcciConfig>,
    ) -> Result<HardwareWriteStatus, DisplayError>;

    /// Reads the raw current value of generic VCP `code` on `monitor`
    /// (#67). Read-only: never issues hardware writes. Must only be called
    /// from hardware worker tasks. Default: unsupported.
    fn read_generic_vcp(&self, _monitor: &MonitorInfo, _code: u8) -> Result<u16, DisplayError> {
        Err(DisplayError::Unsupported(
            "generic VCP read unsupported".to_string(),
        ))
    }

    /// Reads generic VCP `code` as a `0..=100` percent of its
    /// capability-reported range. Percent mapping requires a parsed
    /// range: a reported-but-rangeless code is
    /// [`DisplayError::Unsupported`] here (raw reads still work via
    /// [`Self::read_generic_vcp`]); a range is never invented.
    fn read_generic_vcp_percent(
        &self,
        monitor: &MonitorInfo,
        code: u8,
    ) -> Result<u8, DisplayError> {
        let caps = self.ddc_capabilities(monitor);
        let range = match lumos_core::color_backend::generic_vcp_eligibility(code, &caps) {
            lumos_core::color_backend::GenericVcpEligibility::Eligible { range } => range,
            lumos_core::color_backend::GenericVcpEligibility::ReportedWithoutRange => {
                return Err(DisplayError::Unsupported(format!(
                    "generic VCP 0x{code:02X} reported without a range on '{}'; percent read unavailable",
                    monitor.id.0
                )));
            }
            lumos_core::color_backend::GenericVcpEligibility::DeniedDedicated
            | lumos_core::color_backend::GenericVcpEligibility::NotReported => {
                return Err(DisplayError::Unsupported(monitor.id.0.clone()));
            }
        };
        let raw = self.read_generic_vcp(monitor, code)?;
        Ok(lumos_core::color_backend::generic_raw_to_percent(
            raw, range,
        ))
    }

    /// Forgets last-applied hardware-write guard state for `monitor`
    /// (brightness/contrast/generic) so the next reconcile rewrites its
    /// targets even at the same percent (wake-restore after power-off).
    /// Cheap map updates only: no hardware access, safe on the
    /// coordinator loop. Default: no-op.
    fn invalidate_hardware_apply_caches(&self, _monitor: &MonitorInfo) {}

    /// Writes generic VCP `code` as a `0..=100` percent enforcing the
    /// per-monitor generic EEPROM guard (#67) and capability eligibility.
    /// Required: no default bypass. Must only be called from hardware
    /// worker tasks, never the UI/message-pump thread.
    fn set_generic_vcp_with_policy(
        &self,
        monitor: &MonitorInfo,
        code: u8,
        percent: u8,
        now: DateTime<Utc>,
        is_interactive_commit: bool,
        config_override: Option<&DdcciConfig>,
    ) -> Result<HardwareWriteStatus, DisplayError>;

    /// Reads the panel's current DDC/CI contrast (`0x12`) percent,
    /// normalized against its reported range (#65). Read-only. Expensive
    /// DDC/CI reads must only be called from hardware worker threads,
    /// never the UI thread. Required: no default bypass.
    fn read_hardware_contrast(&self, monitor: &MonitorInfo) -> Result<u8, DisplayError>;

    /// Applies DDC/CI contrast percent enforcing the contrast EEPROM
    /// guard policy and retries (#65). Required: no default bypass. Must
    /// only be called from hardware worker tasks, never the UI thread.
    fn set_contrast_with_policy(
        &self,
        monitor: &MonitorInfo,
        percent: u8,
        now: DateTime<Utc>,
        is_interactive_commit: bool,
        config_override: Option<&DdcciConfig>,
    ) -> Result<HardwareWriteStatus, DisplayError>;

    /// Pushes per-monitor brightness VCP overrides (#67) keyed by monitor
    /// ID. Cheap/cached map update only: implementations must not issue
    /// hardware reads or writes here, so the coordinator loop may call it.
    /// Monitors absent from the map (or mapped to `None`) use luminance
    /// `0x10` exactly as before the remap existed.
    fn set_brightness_vcp_overrides(&self, _overrides: &BTreeMap<MonitorId, Option<u8>>) {}

    /// Effective brightness VCP code for `monitor` (#67): the configured
    /// override when set, else luminance `0x10`. Cheap/cached.
    fn brightness_vcp_code(&self, _monitor: &MonitorInfo) -> u8 {
        lumos_core::color_backend::VCP_CODE_LUMINANCE
    }

    /// Updates the stored DDC/CI EEPROM protection configuration.
    fn update_ddcci_config(&self, _config: DdcciConfig) {}

    /// Returns `true` if full-range extended GDI gamma (`GdiIcmGammaRange = 256`) is unlocked.
    fn is_extended_gamma_unlocked(&self) -> bool {
        false
    }

    /// Returns `true` if Lumos's quantized `MHC2` ICC bank is installed in Windows Color System.
    /// Implementations should cache this (the Windows adapter keeps an atomic
    /// snapshot): callers query it on every reconcile tick.
    fn are_hdr_profiles_installed(&self) -> bool {
        false
    }

    /// Re-checks whether Lumos's quantized `MHC2` ICC bank is installed and returns the latest state.
    /// This one may probe the filesystem (460-file directory scan on Windows);
    /// callers must route it through a worker, never the coordinator loop.
    fn refresh_hdr_profiles_installed(&self) -> bool {
        self.are_hdr_profiles_installed()
    }

    /// Returns `true` when the named `MHC2` `.icm` profile is installed in Windows Color System.
    /// Windows implementation is a color-directory lookup plus one file stat
    /// (microseconds, no DDC/CI I2C), so it is safe to call synchronously on
    /// the coordinator loop during reconcile (see #16).
    fn is_mhc2_profile_installed(&self, _profile_name: &str) -> bool {
        false
    }

    /// Associates and activates an installed Lumos `MHC2` profile for `monitor` in current-user
    /// WCS scope, snapshotting any prior default profile once before overwriting.
    fn apply_mhc2_profile(
        &self,
        monitor: &MonitorInfo,
        profile_name: &str,
    ) -> Result<(), DisplayError>;

    /// Disassociates any active Lumos `MHC2` profile on `monitor` and restores the snapshotted
    /// prior default WCS color profile.
    fn restore_mhc2_profile(&self, monitor: &MonitorInfo) -> Result<(), DisplayError>;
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

/// Recorded `MHC2` association/restoration action in [`MockDisplayBackend`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MockMhc2Action {
    Applied {
        profile_name: String,
        mode: Mhc2ColorMode,
    },
    Restored {
        restored_default: Option<String>,
    },
}

/// Timestamped `MHC2` operation recorded by [`MockDisplayBackend`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MockMhc2Event {
    pub monitor_id: MonitorId,
    pub action: MockMhc2Action,
    pub at: Instant,
}

/// Deterministic in-memory [`DisplayBackend`] for unit/integration tests and dry runs.
#[derive(Debug, Default)]
pub struct MockDisplayBackend {
    monitors: Mutex<Vec<MonitorInfo>>,
    applied_commands: Mutex<BTreeMap<MonitorId, DisplayCommand>>,
    gamma_ramps: Mutex<BTreeMap<MonitorId, GammaRamp>>,
    last_applied_ramps: Mutex<BTreeMap<MonitorId, GammaRamp>>,
    hardware_brightness: Mutex<BTreeMap<MonitorId, u8>>,
    contrasts: Mutex<BTreeMap<MonitorId, u8>>,
    rgb_gains: Mutex<BTreeMap<MonitorId, RgbGainPercent>>,
    rgb_gain_capabilities: Mutex<BTreeMap<MonitorId, RgbGainCapabilities>>,
    ddc_capabilities: Mutex<BTreeMap<MonitorId, DdcCapabilities>>,
    capabilities_strings: Mutex<BTreeMap<MonitorId, String>>,
    connection_types: Mutex<BTreeMap<MonitorId, String>>,
    guard: Mutex<HardwareBrightnessGuard>,
    contrast_guard: Mutex<crate::guard::HardwareContrastGuard>,
    rgb_gain_guard: Mutex<crate::guard::HardwareRgbGainGuard>,
    power_guard: Mutex<crate::guard::HardwarePowerGuard>,
    discrete_guard: Mutex<crate::guard::HardwareDiscreteGuard>,
    input_sources: Mutex<BTreeMap<MonitorId, u8>>,
    color_presets: Mutex<BTreeMap<MonitorId, u8>>,
    generic_guard: Mutex<crate::guard::HardwareGenericVcpGuard>,
    generic_values: Mutex<BTreeMap<(MonitorId, u8), u16>>,
    brightness_overrides: Mutex<BTreeMap<MonitorId, u8>>,
    brightness_vcp_used: Mutex<BTreeMap<MonitorId, u8>>,
    ddc_power_capable: Mutex<BTreeMap<MonitorId, bool>>,
    power_off_calls: Mutex<BTreeMap<MonitorId, usize>>,
    sdr_white_path_available: Mutex<BTreeMap<MonitorId, bool>>,
    sdr_white_failing: Mutex<BTreeSet<MonitorId>>,
    sdr_white_failed: Mutex<BTreeSet<MonitorId>>,
    sdr_white_percents: Mutex<BTreeMap<MonitorId, u8>>,
    extended_gamma_unlocked: AtomicBool,
    hdr_profiles_installed: AtomicBool,
    installed_custom_profiles: Mutex<BTreeSet<String>>,
    initial_wcs_defaults: Mutex<BTreeMap<MonitorId, Option<String>>>,
    active_wcs_profiles: Mutex<BTreeMap<MonitorId, Option<String>>>,
    wcs_snapshots: Mutex<BTreeMap<MonitorId, (Mhc2ColorMode, Option<String>)>>,
    mhc2_events: Mutex<Vec<MockMhc2Event>>,
    apply_color_calls: AtomicUsize,
    apply_mhc2_calls: AtomicUsize,
    restore_mhc2_calls: AtomicUsize,
    set_hardware_calls: AtomicUsize,
    set_contrast_calls: AtomicUsize,
    set_rgb_gain_calls: AtomicUsize,
    set_power_off_calls: AtomicUsize,
    set_input_source_calls: AtomicUsize,
    set_color_preset_calls: AtomicUsize,
    set_generic_calls: AtomicUsize,
    sdr_white_attempts: AtomicUsize,
    sdr_white_writes: AtomicUsize,
}

impl MockDisplayBackend {
    pub fn with_monitors(monitors: Vec<MonitorInfo>) -> Self {
        let mut hw = BTreeMap::new();
        let mut ramps = BTreeMap::new();
        let mut rgb_gains = BTreeMap::new();
        let mut rgb_caps = BTreeMap::new();
        for mon in &monitors {
            if mon.supports_ddcci || mon.supports_wmi_brightness {
                hw.insert(mon.id.clone(), 80);
            }
            if mon.supports_ddcci {
                rgb_gains.insert(mon.id.clone(), RgbGainPercent::NEUTRAL);
                rgb_caps.insert(
                    mon.id.clone(),
                    RgbGainCapabilities {
                        r: Some(100),
                        g: Some(100),
                        b: Some(100),
                    },
                );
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
            contrasts: Mutex::new(BTreeMap::new()),
            rgb_gains: Mutex::new(rgb_gains),
            rgb_gain_capabilities: Mutex::new(rgb_caps),
            ddc_capabilities: Mutex::new(BTreeMap::new()),
            capabilities_strings: Mutex::new(BTreeMap::new()),
            connection_types: Mutex::new(BTreeMap::new()),
            guard: Mutex::new(HardwareBrightnessGuard::default()),
            contrast_guard: Mutex::new(crate::guard::HardwareContrastGuard::default()),
            rgb_gain_guard: Mutex::new(crate::guard::HardwareRgbGainGuard::default()),
            power_guard: Mutex::new(crate::guard::HardwarePowerGuard::default()),
            discrete_guard: Mutex::new(crate::guard::HardwareDiscreteGuard::default()),
            input_sources: Mutex::new(BTreeMap::new()),
            color_presets: Mutex::new(BTreeMap::new()),
            generic_guard: Mutex::new(crate::guard::HardwareGenericVcpGuard::default()),
            generic_values: Mutex::new(BTreeMap::new()),
            brightness_overrides: Mutex::new(BTreeMap::new()),
            brightness_vcp_used: Mutex::new(BTreeMap::new()),
            ddc_power_capable: Mutex::new(BTreeMap::new()),
            power_off_calls: Mutex::new(BTreeMap::new()),
            sdr_white_path_available: Mutex::new(BTreeMap::new()),
            sdr_white_failing: Mutex::new(BTreeSet::new()),
            sdr_white_failed: Mutex::new(BTreeSet::new()),
            sdr_white_percents: Mutex::new(BTreeMap::new()),
            extended_gamma_unlocked: AtomicBool::new(false),
            hdr_profiles_installed: AtomicBool::new(false),
            installed_custom_profiles: Mutex::new(BTreeSet::new()),
            initial_wcs_defaults: Mutex::new(BTreeMap::new()),
            active_wcs_profiles: Mutex::new(BTreeMap::new()),
            wcs_snapshots: Mutex::new(BTreeMap::new()),
            mhc2_events: Mutex::new(Vec::new()),
            apply_color_calls: AtomicUsize::new(0),
            apply_mhc2_calls: AtomicUsize::new(0),
            restore_mhc2_calls: AtomicUsize::new(0),
            set_hardware_calls: AtomicUsize::new(0),
            set_contrast_calls: AtomicUsize::new(0),
            set_rgb_gain_calls: AtomicUsize::new(0),
            set_power_off_calls: AtomicUsize::new(0),
            set_input_source_calls: AtomicUsize::new(0),
            set_color_preset_calls: AtomicUsize::new(0),
            set_generic_calls: AtomicUsize::new(0),
            sdr_white_attempts: AtomicUsize::new(0),
            sdr_white_writes: AtomicUsize::new(0),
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

    pub fn install_mock_custom_profile(&self, profile_name: impl Into<String>) {
        self.installed_custom_profiles
            .lock()
            .expect("mock lock poisoned")
            .insert(profile_name.into());
    }

    pub fn set_initial_wcs_default(&self, id: &MonitorId, profile: Option<String>) {
        self.initial_wcs_defaults
            .lock()
            .expect("mock lock poisoned")
            .insert(id.clone(), profile.clone());
        self.active_wcs_profiles
            .lock()
            .expect("mock lock poisoned")
            .insert(id.clone(), profile);
    }

    pub fn active_wcs_profile(&self, id: &MonitorId) -> Option<String> {
        self.active_wcs_profiles
            .lock()
            .expect("mock lock poisoned")
            .get(id)
            .cloned()
            .flatten()
    }

    pub fn snapshotted_wcs_default(&self, id: &MonitorId) -> Option<Option<String>> {
        self.wcs_snapshots
            .lock()
            .expect("mock lock poisoned")
            .get(id)
            .map(|(_, orig)| orig.clone())
    }

    pub fn apply_mhc2_call_count(&self) -> usize {
        self.apply_mhc2_calls.load(Ordering::SeqCst)
    }

    pub fn restore_mhc2_call_count(&self) -> usize {
        self.restore_mhc2_calls.load(Ordering::SeqCst)
    }

    pub fn mhc2_events(&self) -> Vec<MockMhc2Event> {
        self.mhc2_events.lock().expect("mock lock poisoned").clone()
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

    /// Marks the SDR-white OS path available (or not) for `id`, simulating
    /// the backend capability probe. Enabling seeds a default 80% readback
    /// when the monitor has no hardware-brightness entry yet.
    pub fn set_sdr_white_path_available(&self, id: &MonitorId, available: bool) {
        self.sdr_white_path_available
            .lock()
            .expect("mock lock poisoned")
            .insert(id.clone(), available);
        if available {
            self.hardware_brightness
                .lock()
                .expect("mock lock poisoned")
                .entry(id.clone())
                .or_insert(80);
        }
    }

    /// Simulates SDR-white path failures for `id`: writes are attempted,
    /// fail, and the backend falls back within the same guarded call.
    pub fn set_sdr_white_fails(&self, id: &MonitorId, fails: bool) {
        let mut failing = self.sdr_white_failing.lock().expect("mock lock poisoned");
        if fails {
            failing.insert(id.clone());
        } else {
            failing.remove(id);
        }
    }

    pub fn sdr_white_attempt_count(&self) -> usize {
        self.sdr_white_attempts.load(Ordering::SeqCst)
    }

    pub fn sdr_white_write_count(&self) -> usize {
        self.sdr_white_writes.load(Ordering::SeqCst)
    }

    pub fn sdr_white_percent(&self, id: &MonitorId) -> Option<u8> {
        self.sdr_white_percents
            .lock()
            .expect("mock lock poisoned")
            .get(id)
            .copied()
    }

    pub fn set_capabilities_string(&self, id: &MonitorId, caps: impl Into<String>) {
        self.capabilities_strings
            .lock()
            .expect("mock lock poisoned")
            .insert(id.clone(), caps.into());
    }

    pub fn set_connection_type(&self, id: &MonitorId, connection_type: impl Into<String>) {
        self.connection_types
            .lock()
            .expect("mock lock poisoned")
            .insert(id.clone(), connection_type.into());
    }

    pub fn set_rgb_gain_capabilities(&self, id: &MonitorId, caps: RgbGainCapabilities) {
        self.rgb_gain_capabilities
            .lock()
            .expect("mock lock poisoned")
            .insert(id.clone(), caps);
    }

    pub fn set_ddc_capabilities(&self, id: &MonitorId, caps: DdcCapabilities) {
        self.ddc_capabilities
            .lock()
            .expect("mock lock poisoned")
            .insert(id.clone(), caps);
    }

    pub fn rgb_gain(&self, id: &MonitorId) -> Option<RgbGainPercent> {
        self.rgb_gains
            .lock()
            .expect("mock lock poisoned")
            .get(id)
            .copied()
    }

    pub fn set_rgb_gain_call_count(&self) -> usize {
        self.set_rgb_gain_calls.load(Ordering::SeqCst)
    }

    /// Seeds the mock live-panel contrast percent for `id` (the value a
    /// read returns once caps report contrast).
    pub fn set_contrast(&self, id: &MonitorId, percent: u8) {
        self.contrasts
            .lock()
            .expect("mock lock poisoned")
            .insert(id.clone(), percent.min(100));
    }

    pub fn contrast(&self, id: &MonitorId) -> Option<u8> {
        self.contrasts
            .lock()
            .expect("mock lock poisoned")
            .get(id)
            .copied()
    }

    pub fn set_contrast_call_count(&self) -> usize {
        self.set_contrast_calls.load(Ordering::SeqCst)
    }

    pub fn set_ddc_power_capable(&self, id: &MonitorId, capable: bool) {
        self.ddc_power_capable
            .lock()
            .expect("mock lock poisoned")
            .insert(id.clone(), capable);
    }

    pub fn set_power_off_call_count(&self) -> usize {
        self.set_power_off_calls.load(Ordering::SeqCst)
    }

    pub fn set_power_off_call_count_for(&self, id: &MonitorId) -> usize {
        self.power_off_calls
            .lock()
            .expect("mock lock poisoned")
            .get(id)
            .copied()
            .unwrap_or(0)
    }

    /// Seeds the mock's current input-source (`0x60`) value for `id`
    /// without counting a write (simulates panel state set via its OSD).
    pub fn seed_input_source(&self, id: &MonitorId, value: u8) {
        self.input_sources
            .lock()
            .expect("mock lock poisoned")
            .insert(id.clone(), value);
    }

    pub fn input_source(&self, id: &MonitorId) -> Option<u8> {
        self.input_sources
            .lock()
            .expect("mock lock poisoned")
            .get(id)
            .copied()
    }

    pub fn set_input_source_call_count(&self) -> usize {
        self.set_input_source_calls.load(Ordering::SeqCst)
    }

    /// Seeds the mock's current colour-preset (`0x14`) value for `id`
    /// without counting a write.
    pub fn seed_color_preset(&self, id: &MonitorId, value: u8) {
        self.color_presets
            .lock()
            .expect("mock lock poisoned")
            .insert(id.clone(), value);
    }

    pub fn color_preset(&self, id: &MonitorId) -> Option<u8> {
        self.color_presets
            .lock()
            .expect("mock lock poisoned")
            .get(id)
            .copied()
    }

    pub fn set_color_preset_call_count(&self) -> usize {
        self.set_color_preset_calls.load(Ordering::SeqCst)
    }

    /// Seeds a raw generic VCP value returned by mock reads (#67).
    pub fn set_generic_vcp_value(&self, id: &MonitorId, code: u8, raw: u16) {
        self.generic_values
            .lock()
            .expect("mock lock poisoned")
            .insert((id.clone(), code), raw);
    }

    pub fn generic_vcp_raw(&self, id: &MonitorId, code: u8) -> Option<u16> {
        self.generic_values
            .lock()
            .expect("mock lock poisoned")
            .get(&(id.clone(), code))
            .copied()
    }

    pub fn set_generic_call_count(&self) -> usize {
        self.set_generic_calls.load(Ordering::SeqCst)
    }

    /// Last brightness VCP code the mock read/wrote for `id` (#67 remap
    /// assertion seam): `0x10` when no override is configured.
    pub fn brightness_vcp_used_for(&self, id: &MonitorId) -> Option<u8> {
        self.brightness_vcp_used
            .lock()
            .expect("mock lock poisoned")
            .get(id)
            .copied()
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

    fn sdr_white_capable(&self, monitor: &MonitorInfo) -> bool {
        let path_available = self
            .sdr_white_path_available
            .lock()
            .expect("mock lock poisoned")
            .get(&monitor.id)
            .copied()
            .unwrap_or(false);
        let already_failed = self
            .sdr_white_failed
            .lock()
            .expect("mock lock poisoned")
            .contains(&monitor.id);
        lumos_core::color_backend::sdr_white_route_eligible(
            monitor.hdr_active,
            monitor.supports_wmi_brightness,
            true,
            path_available && !already_failed,
        )
    }

    fn read_hardware_brightness(&self, monitor: &MonitorInfo) -> Result<u8, DisplayError> {
        if !monitor.supports_ddcci
            && !monitor.supports_wmi_brightness
            && !self.sdr_white_capable(monitor)
        {
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }
        let caps = self.ddc_capabilities(monitor);
        // Remap to a code without a parsed range falls back to legacy 0x10.
        let code = lumos_core::color_backend::resolve_brightness_vcp_code(
            self.brightness_vcp_code(monitor),
            &caps,
        );
        self.brightness_vcp_used
            .lock()
            .expect("mock lock poisoned")
            .insert(monitor.id.clone(), code);
        if code != lumos_core::color_backend::VCP_CODE_LUMINANCE
            && let Some(raw) = self.generic_vcp_raw(&monitor.id, code)
            && let Some(range) = lumos_core::color_backend::brightness_vcp_range(code, &caps)
        {
            return Ok(lumos_core::color_backend::generic_raw_to_percent(
                raw, range,
            ));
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
        drop(cmds);
        drop(ramps);
        drop(last);

        let snapshots: Vec<(MonitorId, (Mhc2ColorMode, Option<String>))> = {
            let mut snap = self.wcs_snapshots.lock().unwrap_or_else(|p| p.into_inner());
            std::mem::take(&mut *snap).into_iter().collect()
        };
        if !snapshots.is_empty() {
            let mut active = self
                .active_wcs_profiles
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let mut events = self.mhc2_events.lock().unwrap_or_else(|p| p.into_inner());
            for (id, (_mode, orig)) in snapshots {
                active.insert(id.clone(), orig.clone());
                self.restore_mhc2_calls.fetch_add(1, Ordering::SeqCst);
                events.push(MockMhc2Event {
                    monitor_id: id,
                    action: MockMhc2Action::Restored {
                        restored_default: orig,
                    },
                    at: Instant::now(),
                });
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

        if !monitor.supports_ddcci
            && !monitor.supports_wmi_brightness
            && !self.sdr_white_capable(monitor)
        {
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
                let pct = pct.min(100);
                if !monitor.supports_wmi_brightness && self.sdr_white_capable(monitor) {
                    self.sdr_white_attempts.fetch_add(1, Ordering::SeqCst);
                    let failing = self
                        .sdr_white_failing
                        .lock()
                        .expect("mock lock poisoned")
                        .contains(&monitor.id);
                    if failing {
                        tracing::warn!(
                            monitor_id = %monitor.id.0,
                            percent = pct,
                            "Mock SDR-white write failed; falling back to DDC/CI luminance"
                        );
                        self.sdr_white_failed
                            .lock()
                            .expect("mock lock poisoned")
                            .insert(monitor.id.clone());
                        if !monitor.supports_ddcci {
                            return Err(DisplayError::BackendFailure(
                                "SDR-white path failed and no DDC/CI fallback available"
                                    .to_string(),
                            ));
                        }
                    } else {
                        self.sdr_white_writes.fetch_add(1, Ordering::SeqCst);
                        self.sdr_white_percents
                            .lock()
                            .expect("mock lock poisoned")
                            .insert(monitor.id.clone(), pct);
                        self.hardware_brightness
                            .lock()
                            .expect("mock lock poisoned")
                            .insert(monitor.id.clone(), pct);
                        return Ok(());
                    }
                }
                if !monitor.supports_ddcci && !monitor.supports_wmi_brightness {
                    return Err(DisplayError::Unsupported(monitor.id.0.clone()));
                }
                let caps = self.ddc_capabilities(monitor);
                // Remap to a code without a parsed range falls back to legacy 0x10.
                let code = lumos_core::color_backend::resolve_brightness_vcp_code(
                    self.brightness_vcp_code(monitor),
                    &caps,
                );
                self.brightness_vcp_used
                    .lock()
                    .expect("mock lock poisoned")
                    .insert(monitor.id.clone(), code);
                if code != lumos_core::color_backend::VCP_CODE_LUMINANCE
                    && let Some(range) =
                        lumos_core::color_backend::brightness_vcp_range(code, &caps)
                {
                    let raw = lumos_core::color_backend::generic_percent_to_raw(pct, range);
                    self.generic_values
                        .lock()
                        .expect("mock lock poisoned")
                        .insert((monitor.id.clone(), code), raw);
                }
                self.set_hardware_calls.fetch_add(1, Ordering::SeqCst);
                self.hardware_brightness
                    .lock()
                    .expect("mock lock poisoned")
                    .insert(monitor.id.clone(), pct);
                Ok(())
            },
        )
    }

    fn rgb_gain_capabilities(&self, monitor: &MonitorInfo) -> RgbGainCapabilities {
        if !monitor.supports_ddcci {
            return RgbGainCapabilities::default();
        }
        self.rgb_gain_capabilities
            .lock()
            .expect("mock lock poisoned")
            .get(&monitor.id)
            .copied()
            .unwrap_or_default()
    }

    fn ddc_capabilities(&self, monitor: &MonitorInfo) -> DdcCapabilities {
        if !monitor.supports_ddcci {
            return DdcCapabilities::default();
        }
        if let Some(caps) = self
            .ddc_capabilities
            .lock()
            .expect("mock lock poisoned")
            .get(&monitor.id)
            .cloned()
        {
            return caps;
        }
        monitor.ddc_capabilities.clone().unwrap_or_default()
    }

    fn capabilities_string(&self, monitor: &MonitorInfo) -> Option<String> {
        self.capabilities_strings
            .lock()
            .expect("mock lock poisoned")
            .get(&monitor.id)
            .cloned()
    }

    fn connection_type(&self, monitor: &MonitorInfo) -> Option<String> {
        if let Some(found) = self
            .connection_types
            .lock()
            .expect("mock lock poisoned")
            .get(&monitor.id)
            .cloned()
        {
            return Some(found);
        }
        if monitor.is_internal_panel {
            Some("Internal".to_owned())
        } else {
            None
        }
    }

    fn set_rgb_gain_with_policy(
        &self,
        monitor: &MonitorInfo,
        percent: RgbGainPercent,
        now: DateTime<Utc>,
        is_interactive_commit: bool,
        config_override: Option<&DdcciConfig>,
    ) -> Result<HardwareWriteStatus, DisplayError> {
        let monitors = self.monitors.lock().expect("mock lock poisoned");
        if !monitors.iter().any(|m| m.id == monitor.id) {
            return Err(DisplayError::MonitorNotFound(monitor.id.0.clone()));
        }
        drop(monitors);
        if !monitor.supports_ddcci {
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }

        let mut guard = self.rgb_gain_guard.lock().expect("mock lock poisoned");
        guard.write_guarded_with_config(
            &monitor.id,
            percent,
            now,
            is_interactive_commit,
            config_override,
            |pct| {
                self.set_rgb_gain_calls.fetch_add(1, Ordering::SeqCst);
                self.rgb_gains
                    .lock()
                    .expect("mock lock poisoned")
                    .insert(monitor.id.clone(), pct);
                Ok(())
            },
        )
    }

    fn read_hardware_contrast(&self, monitor: &MonitorInfo) -> Result<u8, DisplayError> {
        if !monitor.supports_ddcci {
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }
        if self.ddc_capabilities(monitor).contrast.is_none() {
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }
        Ok(self
            .contrasts
            .lock()
            .expect("mock lock poisoned")
            .get(&monitor.id)
            .copied()
            .unwrap_or(50)
            .min(100))
    }

    fn set_contrast_with_policy(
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
        if !monitor.supports_ddcci {
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }
        if self.ddc_capabilities(monitor).contrast.is_none() {
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }

        let mut guard = self.contrast_guard.lock().expect("mock lock poisoned");
        guard.write_guarded_with_config(
            &monitor.id,
            percent,
            now,
            is_interactive_commit,
            config_override,
            |pct| {
                self.set_contrast_calls.fetch_add(1, Ordering::SeqCst);
                self.contrasts
                    .lock()
                    .expect("mock lock poisoned")
                    .insert(monitor.id.clone(), pct.min(100));
                Ok(())
            },
        )
    }

    fn supports_ddc_power_off(&self, monitor: &MonitorInfo) -> bool {
        if !monitor.supports_ddcci {
            return false;
        }
        self.ddc_power_capable
            .lock()
            .expect("mock lock poisoned")
            .get(&monitor.id)
            .copied()
            .unwrap_or(monitor.supports_ddcci)
    }

    fn set_display_power_off_with_policy(
        &self,
        monitor: &MonitorInfo,
        now: DateTime<Utc>,
        is_interactive_commit: bool,
        config_override: Option<&DdcciConfig>,
    ) -> Result<HardwareWriteStatus, DisplayError> {
        let monitors = self.monitors.lock().expect("mock lock poisoned");
        if !monitors.iter().any(|m| m.id == monitor.id) {
            return Err(DisplayError::MonitorNotFound(monitor.id.0.clone()));
        }
        drop(monitors);
        if !self.supports_ddc_power_off(monitor) {
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }

        let mut guard = self.power_guard.lock().expect("mock lock poisoned");
        guard.write_guarded_with_config(
            &monitor.id,
            now,
            is_interactive_commit,
            config_override,
            || {
                self.set_power_off_calls.fetch_add(1, Ordering::SeqCst);
                *self
                    .power_off_calls
                    .lock()
                    .expect("mock lock poisoned")
                    .entry(monitor.id.clone())
                    .or_insert(0) += 1;
                Ok(())
            },
        )
    }

    fn read_input_source(&self, monitor: &MonitorInfo) -> Result<u8, DisplayError> {
        if !monitor.supports_ddcci || !self.ddc_capabilities(monitor).reports_input_source() {
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }
        self.input_sources
            .lock()
            .expect("mock lock poisoned")
            .get(&monitor.id)
            .copied()
            .ok_or_else(|| DisplayError::Unsupported(monitor.id.0.clone()))
    }

    fn read_color_preset(&self, monitor: &MonitorInfo) -> Result<u8, DisplayError> {
        if !monitor.supports_ddcci || !self.ddc_capabilities(monitor).reports_color_preset() {
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }
        self.color_presets
            .lock()
            .expect("mock lock poisoned")
            .get(&monitor.id)
            .copied()
            .ok_or_else(|| DisplayError::Unsupported(monitor.id.0.clone()))
    }

    fn set_input_source_with_policy(
        &self,
        monitor: &MonitorInfo,
        value: u8,
        now: DateTime<Utc>,
        is_interactive_commit: bool,
        config_override: Option<&DdcciConfig>,
    ) -> Result<HardwareWriteStatus, DisplayError> {
        let monitors = self.monitors.lock().expect("mock lock poisoned");
        if !monitors.iter().any(|m| m.id == monitor.id) {
            return Err(DisplayError::MonitorNotFound(monitor.id.0.clone()));
        }
        drop(monitors);
        // Zero writes unless the panel reports 0x60 AND enumerates `value`
        // (bare-code panels are read-only for sets, #66).
        if !monitor.supports_ddcci || !self.ddc_capabilities(monitor).is_valid_input_source(value) {
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }

        let mut guard = self.discrete_guard.lock().expect("mock lock poisoned");
        guard.write_guarded_with_config(
            &monitor.id,
            VCP_CODE_INPUT_SOURCE,
            value,
            now,
            is_interactive_commit,
            config_override,
            |v| {
                self.set_input_source_calls.fetch_add(1, Ordering::SeqCst);
                self.input_sources
                    .lock()
                    .expect("mock lock poisoned")
                    .insert(monitor.id.clone(), v);
                Ok(())
            },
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
        let monitors = self.monitors.lock().expect("mock lock poisoned");
        if !monitors.iter().any(|m| m.id == monitor.id) {
            return Err(DisplayError::MonitorNotFound(monitor.id.0.clone()));
        }
        drop(monitors);
        if !monitor.supports_ddcci || !self.ddc_capabilities(monitor).is_valid_color_preset(value) {
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }

        let mut guard = self.discrete_guard.lock().expect("mock lock poisoned");
        guard.write_guarded_with_config(
            &monitor.id,
            VCP_CODE_COLOR_PRESET,
            value,
            now,
            is_interactive_commit,
            config_override,
            |v| {
                self.set_color_preset_calls.fetch_add(1, Ordering::SeqCst);
                self.color_presets
                    .lock()
                    .expect("mock lock poisoned")
                    .insert(monitor.id.clone(), v);
                Ok(())
            },
        )
    }

    fn read_generic_vcp(&self, monitor: &MonitorInfo, code: u8) -> Result<u16, DisplayError> {
        if !monitor.supports_ddcci {
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }
        let caps = self.ddc_capabilities(monitor);
        match lumos_core::color_backend::generic_vcp_eligibility(code, &caps) {
            // Raw reads work without a parsed range.
            lumos_core::color_backend::GenericVcpEligibility::Eligible { .. }
            | lumos_core::color_backend::GenericVcpEligibility::ReportedWithoutRange => {}
            lumos_core::color_backend::GenericVcpEligibility::DeniedDedicated
            | lumos_core::color_backend::GenericVcpEligibility::NotReported => {
                return Err(DisplayError::Unsupported(monitor.id.0.clone()));
            }
        }
        self.generic_values
            .lock()
            .expect("mock lock poisoned")
            .get(&(monitor.id.clone(), code))
            .copied()
            .ok_or_else(|| DisplayError::Unsupported(monitor.id.0.clone()))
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
        let monitors = self.monitors.lock().expect("mock lock poisoned");
        if !monitors.iter().any(|m| m.id == monitor.id) {
            return Err(DisplayError::MonitorNotFound(monitor.id.0.clone()));
        }
        drop(monitors);
        if !monitor.supports_ddcci {
            return Err(DisplayError::Unsupported(monitor.id.0.clone()));
        }
        let caps = self.ddc_capabilities(monitor);
        let range = match lumos_core::color_backend::generic_vcp_eligibility(code, &caps) {
            lumos_core::color_backend::GenericVcpEligibility::Eligible { range } => range,
            // Percent writes require a parsed range; never invent one.
            lumos_core::color_backend::GenericVcpEligibility::ReportedWithoutRange
            | lumos_core::color_backend::GenericVcpEligibility::DeniedDedicated
            | lumos_core::color_backend::GenericVcpEligibility::NotReported => {
                return Err(DisplayError::Unsupported(monitor.id.0.clone()));
            }
        };

        let mut guard = self.generic_guard.lock().expect("mock lock poisoned");
        guard.write_guarded_with_config(
            &monitor.id,
            code,
            percent,
            now,
            is_interactive_commit,
            config_override,
            |_code, pct| {
                self.set_generic_calls.fetch_add(1, Ordering::SeqCst);
                let raw = lumos_core::color_backend::generic_percent_to_raw(pct, range);
                self.generic_values
                    .lock()
                    .expect("mock lock poisoned")
                    .insert((monitor.id.clone(), code), raw);
                Ok(())
            },
        )
    }

    fn invalidate_hardware_apply_caches(&self, monitor: &MonitorInfo) {
        self.guard
            .lock()
            .expect("mock lock poisoned")
            .invalidate(&monitor.id);
        self.contrast_guard
            .lock()
            .expect("mock lock poisoned")
            .invalidate(&monitor.id);
        self.generic_guard
            .lock()
            .expect("mock lock poisoned")
            .invalidate(&monitor.id);
    }

    fn set_brightness_vcp_overrides(&self, overrides: &BTreeMap<MonitorId, Option<u8>>) {
        let mut map = self
            .brightness_overrides
            .lock()
            .expect("mock lock poisoned");
        map.clear();
        for (id, code) in overrides {
            if let Some(code) = code {
                map.insert(id.clone(), *code);
            }
        }
    }

    fn brightness_vcp_code(&self, monitor: &MonitorInfo) -> u8 {
        self.brightness_overrides
            .lock()
            .expect("mock lock poisoned")
            .get(&monitor.id)
            .copied()
            .unwrap_or(lumos_core::color_backend::VCP_CODE_LUMINANCE)
    }

    fn update_ddcci_config(&self, config: DdcciConfig) {
        self.guard
            .lock()
            .expect("mock lock poisoned")
            .set_config(config.clone());
        self.contrast_guard
            .lock()
            .expect("mock lock poisoned")
            .set_config(config.clone());
        self.rgb_gain_guard
            .lock()
            .expect("mock lock poisoned")
            .set_config(config.clone());
        self.power_guard
            .lock()
            .expect("mock lock poisoned")
            .set_config(config.clone());
        self.discrete_guard
            .lock()
            .expect("mock lock poisoned")
            .set_config(config.clone());
        self.generic_guard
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

    fn is_mhc2_profile_installed(&self, profile_name: &str) -> bool {
        if self.are_hdr_profiles_installed() && mhc2::is_bank_mhc2_filename(profile_name) {
            return true;
        }
        self.installed_custom_profiles
            .lock()
            .expect("mock lock poisoned")
            .contains(profile_name)
    }

    fn apply_mhc2_profile(
        &self,
        monitor: &MonitorInfo,
        profile_name: &str,
    ) -> Result<(), DisplayError> {
        let monitors = self.monitors.lock().expect("mock lock poisoned");
        if !monitors.iter().any(|m| m.id == monitor.id) {
            return Err(DisplayError::MonitorNotFound(monitor.id.0.clone()));
        }
        drop(monitors);

        if !self.is_mhc2_profile_installed(profile_name) {
            return Err(DisplayError::BackendFailure(format!(
                "MHC2 profile not installed: {profile_name}"
            )));
        }

        let mode = Mhc2ColorMode::from_monitor(monitor);
        let mut snapshots = self.wcs_snapshots.lock().expect("mock lock poisoned");
        let mut active = self.active_wcs_profiles.lock().expect("mock lock poisoned");
        let mut events = self.mhc2_events.lock().expect("mock lock poisoned");

        if let Some((prev_mode, orig)) = snapshots.get(&monitor.id).cloned()
            && prev_mode != mode
        {
            active.insert(monitor.id.clone(), orig.clone());
            self.restore_mhc2_calls.fetch_add(1, Ordering::SeqCst);
            events.push(MockMhc2Event {
                monitor_id: monitor.id.clone(),
                action: MockMhc2Action::Restored {
                    restored_default: orig,
                },
                at: Instant::now(),
            });
            snapshots.remove(&monitor.id);
        }

        if !snapshots.contains_key(&monitor.id) {
            let orig = active
                .get(&monitor.id)
                .cloned()
                .flatten()
                .or_else(|| {
                    self.initial_wcs_defaults
                        .lock()
                        .expect("mock lock poisoned")
                        .get(&monitor.id)
                        .cloned()
                        .flatten()
                })
                .filter(|name| !mhc2::is_lumos_mhc2_filename(name));
            snapshots.insert(monitor.id.clone(), (mode, orig));
        }

        active.insert(monitor.id.clone(), Some(profile_name.to_string()));
        self.apply_mhc2_calls.fetch_add(1, Ordering::SeqCst);
        events.push(MockMhc2Event {
            monitor_id: monitor.id.clone(),
            action: MockMhc2Action::Applied {
                profile_name: profile_name.to_string(),
                mode,
            },
            at: Instant::now(),
        });
        Ok(())
    }

    fn restore_mhc2_profile(&self, monitor: &MonitorInfo) -> Result<(), DisplayError> {
        let mut snapshots = self.wcs_snapshots.lock().expect("mock lock poisoned");
        let Some((_mode, orig)) = snapshots.remove(&monitor.id) else {
            return Ok(());
        };
        let mut active = self.active_wcs_profiles.lock().expect("mock lock poisoned");
        active.insert(monitor.id.clone(), orig.clone());
        self.restore_mhc2_calls.fetch_add(1, Ordering::SeqCst);
        self.mhc2_events
            .lock()
            .expect("mock lock poisoned")
            .push(MockMhc2Event {
                monitor_id: monitor.id.clone(),
                action: MockMhc2Action::Restored {
                    restored_default: orig,
                },
                at: Instant::now(),
            });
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
            ddc_capabilities: None,
        }
    }

    fn hdr_sdr_monitor() -> MonitorInfo {
        let mut mon = sample_monitor();
        mon.id = MonitorId("HDR_SDR_MON".to_string());
        mon.hdr_active = true;
        mon.supports_gdi_gamma = false;
        mon
    }

    #[test]
    fn mock_sdr_white_capability_requires_hdr_available_path_and_non_wmi_panel() {
        let mut mon = hdr_sdr_monitor();
        let backend = MockDisplayBackend::with_monitors(vec![mon.clone()]);
        assert!(!backend.sdr_white_capable(&mon));

        backend.set_sdr_white_path_available(&mon.id, true);
        assert!(backend.sdr_white_capable(&mon));

        mon.hdr_active = false;
        assert!(!backend.sdr_white_capable(&mon));

        mon.hdr_active = true;
        mon.supports_wmi_brightness = true;
        assert!(!backend.sdr_white_capable(&mon));
    }

    #[test]
    fn mock_hdr_capable_monitor_writes_hardware_brightness_via_sdr_white_once() {
        use chrono::TimeZone;

        let mon = hdr_sdr_monitor();
        let backend = MockDisplayBackend::with_monitors(vec![mon.clone()]);
        backend.set_sdr_white_path_available(&mon.id, true);
        let t0 = Utc.with_ymd_and_hms(2026, 12, 10, 12, 0, 0).unwrap();

        let status = backend
            .set_hardware_brightness_with_policy(&mon, 60, t0, true, None)
            .unwrap();
        assert_eq!(status, HardwareWriteStatus::Written { attempts: 1 });
        assert_eq!(backend.sdr_white_attempt_count(), 1);
        assert_eq!(backend.sdr_white_write_count(), 1);
        assert_eq!(backend.set_hardware_call_count(), 0);
        assert_eq!(backend.sdr_white_percent(&mon.id), Some(60));
        assert_eq!(backend.read_hardware_brightness(&mon).unwrap(), 60);
    }

    #[test]
    fn mock_sdr_white_failure_falls_back_to_ddc_in_same_call_and_drops_capability() {
        use chrono::TimeZone;

        let mon = hdr_sdr_monitor();
        let backend = MockDisplayBackend::with_monitors(vec![mon.clone()]);
        backend.set_sdr_white_path_available(&mon.id, true);
        backend.set_sdr_white_fails(&mon.id, true);
        let t0 = Utc.with_ymd_and_hms(2026, 12, 10, 12, 0, 0).unwrap();

        let status = backend
            .set_hardware_brightness_with_policy(&mon, 60, t0, true, None)
            .unwrap();
        assert_eq!(status, HardwareWriteStatus::Written { attempts: 1 });
        assert_eq!(backend.sdr_white_attempt_count(), 1);
        assert_eq!(backend.sdr_white_write_count(), 0);
        assert_eq!(backend.set_hardware_call_count(), 1);
        assert_eq!(backend.read_hardware_brightness(&mon).unwrap(), 60);
        assert!(!backend.sdr_white_capable(&mon));

        // Capability loss sticks: the next write goes straight to DDC.
        backend
            .set_hardware_brightness_with_policy(
                &mon,
                70,
                t0 + chrono::Duration::seconds(5),
                true,
                None,
            )
            .unwrap();
        assert_eq!(backend.sdr_white_attempt_count(), 1);
        assert_eq!(backend.set_hardware_call_count(), 2);
    }

    #[test]
    fn mock_sdr_white_writes_obey_scheduled_guard_floors_and_interactive_bypass() {
        use chrono::TimeZone;

        let mon = hdr_sdr_monitor();
        let backend = MockDisplayBackend::with_monitors(vec![mon.clone()]);
        backend.set_sdr_white_path_available(&mon.id, true);
        let t0 = Utc.with_ymd_and_hms(2026, 12, 10, 12, 0, 0).unwrap();

        let status = backend
            .set_hardware_brightness_with_policy(&mon, 60, t0, false, None)
            .unwrap();
        assert_eq!(status, HardwareWriteStatus::Written { attempts: 1 });

        // 1% delta is floored out for scheduled-class writes.
        let status = backend
            .set_hardware_brightness_with_policy(
                &mon,
                59,
                t0 + chrono::Duration::seconds(120),
                false,
                None,
            )
            .unwrap();
        assert_eq!(status, HardwareWriteStatus::SkippedByGuard);
        assert_eq!(backend.sdr_white_write_count(), 1);

        // Large delta inside the 60s cooldown is also floored out.
        let status = backend
            .set_hardware_brightness_with_policy(
                &mon,
                40,
                t0 + chrono::Duration::seconds(30),
                false,
                None,
            )
            .unwrap();
        assert_eq!(status, HardwareWriteStatus::SkippedByGuard);
        assert_eq!(backend.sdr_white_write_count(), 1);

        // Interactive commits bypass the scheduled floors.
        let status = backend
            .set_hardware_brightness_with_policy(
                &mon,
                41,
                t0 + chrono::Duration::seconds(31),
                true,
                None,
            )
            .unwrap();
        assert_eq!(status, HardwareWriteStatus::Written { attempts: 1 });
        assert_eq!(backend.sdr_white_write_count(), 2);
        assert_eq!(backend.sdr_white_attempt_count(), 2);
    }

    #[test]
    fn mock_wmi_monitor_never_routes_to_sdr_white() {
        use chrono::TimeZone;

        let mut mon = hdr_sdr_monitor();
        mon.supports_ddcci = false;
        mon.supports_wmi_brightness = true;
        let backend = MockDisplayBackend::with_monitors(vec![mon.clone()]);
        backend.set_sdr_white_path_available(&mon.id, true);
        let t0 = Utc.with_ymd_and_hms(2026, 12, 10, 12, 0, 0).unwrap();

        backend
            .set_hardware_brightness_with_policy(&mon, 60, t0, true, None)
            .unwrap();
        assert_eq!(backend.sdr_white_attempt_count(), 0);
        assert_eq!(backend.set_hardware_call_count(), 1);
    }

    #[test]
    fn mock_hdr_only_monitor_without_ddc_or_wmi_writes_via_sdr_white() {
        use chrono::TimeZone;

        let mut mon = hdr_sdr_monitor();
        mon.supports_ddcci = false;
        let backend = MockDisplayBackend::with_monitors(vec![mon.clone()]);
        backend.set_sdr_white_path_available(&mon.id, true);
        assert!(backend.sdr_white_capable(&mon));
        let t0 = Utc.with_ymd_and_hms(2026, 12, 10, 12, 0, 0).unwrap();

        assert_eq!(
            backend
                .set_hardware_brightness_with_policy(&mon, 45, t0, true, None)
                .unwrap(),
            HardwareWriteStatus::Written { attempts: 1 }
        );
        assert_eq!(backend.sdr_white_write_count(), 1);
        assert_eq!(backend.set_hardware_call_count(), 0);
        assert_eq!(backend.read_hardware_brightness(&mon).unwrap(), 45);
    }

    #[test]
    fn mock_discrete_input_and_preset_are_caps_gated_guarded_and_counted() {
        use chrono::{Duration, TimeZone as _};
        let mon = sample_monitor();
        let mut bare = sample_monitor();
        bare.id = MonitorId("BARE_MON".to_string());
        let mut wmi_only = sample_monitor();
        wmi_only.id = MonitorId("WMI_ONLY_DISC".to_string());
        wmi_only.supports_ddcci = false;
        wmi_only.supports_wmi_brightness = true;
        let backend =
            MockDisplayBackend::with_monitors(vec![mon.clone(), bare.clone(), wmi_only.clone()]);
        let t0 = Utc.with_ymd_and_hms(2026, 12, 10, 12, 0, 0).unwrap();

        // Enumerated panel: reads require caps reporting the code, and a
        // seeded current value.
        let enumerated = DdcCapabilities {
            color_presets: vec![0x01, 0x08],
            input_sources: vec![0x0F, 0x11, 0x12],
            vcp_codes: vec![0x14, 0x60],
            ..DdcCapabilities::default()
        };
        backend.set_ddc_capabilities(&mon.id, enumerated);
        assert!(matches!(
            backend.read_input_source(&mon),
            Err(DisplayError::Unsupported(_))
        ));
        backend.seed_input_source(&mon.id, 0x11);
        backend.seed_color_preset(&mon.id, 0x08);
        assert_eq!(backend.read_input_source(&mon).unwrap(), 0x11);
        assert_eq!(backend.read_color_preset(&mon).unwrap(), 0x08);

        // Unenumerated value: zero writes.
        assert!(matches!(
            backend.set_input_source_with_policy(&mon, 0x10, t0, true, None),
            Err(DisplayError::Unsupported(_))
        ));
        assert_eq!(backend.set_input_source_call_count(), 0);

        // Valid interactive write lands once and reads back.
        let status = backend
            .set_input_source_with_policy(&mon, 0x12, t0, true, None)
            .unwrap();
        assert_eq!(status, HardwareWriteStatus::Written { attempts: 1 });
        assert_eq!(backend.set_input_source_call_count(), 1);
        assert_eq!(backend.read_input_source(&mon).unwrap(), 0x12);

        // Same-value rewrite is guard-skipped (no extra write).
        let status = backend
            .set_input_source_with_policy(&mon, 0x12, t0 + Duration::hours(1), true, None)
            .unwrap();
        assert_eq!(status, HardwareWriteStatus::SkippedByGuard);
        assert_eq!(backend.set_input_source_call_count(), 1);

        // Preset clock is independent: writing a preset at the same
        // instant as the input write still lands.
        let status = backend
            .set_color_preset_with_policy(&mon, 0x01, t0, true, None)
            .unwrap();
        assert_eq!(status, HardwareWriteStatus::Written { attempts: 1 });
        assert_eq!(backend.set_color_preset_call_count(), 1);
        assert_eq!(backend.read_color_preset(&mon).unwrap(), 0x01);

        // Scheduled-class preset change inside the cooldown is deferred.
        let status = backend
            .set_color_preset_with_policy(&mon, 0x08, t0 + Duration::seconds(30), false, None)
            .unwrap();
        assert_eq!(status, HardwareWriteStatus::SkippedByGuard);
        assert_eq!(backend.set_color_preset_call_count(), 1);

        // Bare-code panel: get allowed, set rejected with zero writes.
        backend.set_ddc_capabilities(
            &bare.id,
            DdcCapabilities {
                vcp_codes: vec![0x14, 0x60],
                ..DdcCapabilities::default()
            },
        );
        backend.seed_input_source(&bare.id, 0x0F);
        assert_eq!(backend.read_input_source(&bare).unwrap(), 0x0F);
        assert!(matches!(
            backend.set_input_source_with_policy(&bare, 0x11, t0, true, None),
            Err(DisplayError::Unsupported(_))
        ));
        assert_eq!(backend.set_input_source_call_count(), 1);

        // Non-DDC monitor and unreported caps: zero writes either way.
        assert!(matches!(
            backend.set_input_source_with_policy(&wmi_only, 0x11, t0, true, None),
            Err(DisplayError::Unsupported(_))
        ));
        assert!(matches!(
            backend.read_color_preset(&wmi_only),
            Err(DisplayError::Unsupported(_))
        ));
        assert_eq!(backend.set_input_source_call_count(), 1);
        assert_eq!(backend.set_color_preset_call_count(), 1);
    }

    #[test]
    fn mock_generic_vcp_writes_are_eligibility_gated_guarded_and_counted() {
        use chrono::{Duration, TimeZone as _};
        let mon = sample_monitor();
        let backend = MockDisplayBackend::with_monitors(vec![mon.clone()]);
        let t0 = chrono::Utc
            .with_ymd_and_hms(2026, 12, 10, 12, 0, 0)
            .unwrap();
        backend.set_ddc_capabilities(
            &mon.id,
            DdcCapabilities {
                vcp_codes: vec![0x10, 0x62, 0x20],
                vcp_ranges: vec![ReportedVcpRange {
                    code: 0x62,
                    min: 0,
                    max: 255,
                }],
                ..DdcCapabilities::default()
            },
        );

        // Eligible: writes once, percent normalizes against the caps range.
        let status = backend
            .set_generic_vcp_with_policy(&mon, 0x62, 50, t0, true, None)
            .unwrap();
        assert_eq!(status, HardwareWriteStatus::Written { attempts: 1 });
        assert_eq!(backend.set_generic_call_count(), 1);
        assert_eq!(backend.generic_vcp_raw(&mon.id, 0x62), Some(128));
        assert_eq!(backend.read_generic_vcp(&mon, 0x62).unwrap(), 128);
        assert_eq!(backend.read_generic_vcp_percent(&mon, 0x62).unwrap(), 50);

        // Denylisted and unreported codes: Unsupported with zero new writes.
        assert!(matches!(
            backend.set_generic_vcp_with_policy(&mon, 0x10, 50, t0, true, None),
            Err(DisplayError::Unsupported(_))
        ));
        assert!(matches!(
            backend.set_generic_vcp_with_policy(&mon, 0x99, 50, t0, true, None),
            Err(DisplayError::Unsupported(_))
        ));
        assert_eq!(backend.set_generic_call_count(), 1);

        // Scheduled-class floors: 1% delta and cooldown both defer.
        let status = backend
            .set_generic_vcp_with_policy(&mon, 0x62, 49, t0 + Duration::seconds(120), false, None)
            .unwrap();
        assert_eq!(status, HardwareWriteStatus::SkippedByGuard);
        assert_eq!(backend.set_generic_call_count(), 1);

        // Bare code 0x20 (reported, no parsed range): percent writes are
        // Unsupported with zero writes in both classes — never an invented
        // (0, 100) range — while raw reads still work without a range.
        assert!(matches!(
            backend.set_generic_vcp_with_policy(
                &mon,
                0x20,
                10,
                t0 + Duration::seconds(30),
                false,
                None
            ),
            Err(DisplayError::Unsupported(_))
        ));
        assert!(matches!(
            backend.set_generic_vcp_with_policy(
                &mon,
                0x20,
                25,
                t0 + Duration::seconds(31),
                true,
                None
            ),
            Err(DisplayError::Unsupported(_))
        ));
        assert_eq!(backend.set_generic_call_count(), 1);
        assert_eq!(backend.generic_vcp_raw(&mon.id, 0x20), None);
        backend.set_generic_vcp_value(&mon.id, 0x20, 42);
        assert_eq!(backend.read_generic_vcp(&mon, 0x20).unwrap(), 42);
        assert!(matches!(
            backend.read_generic_vcp_percent(&mon, 0x20),
            Err(DisplayError::Unsupported(_))
        ));
    }

    #[test]
    fn mock_brightness_remap_uses_override_code_and_caps_range_unset_is_luminance() {
        use chrono::TimeZone as _;
        let mon = sample_monitor();
        let backend = MockDisplayBackend::with_monitors(vec![mon.clone()]);
        let t0 = chrono::Utc
            .with_ymd_and_hms(2026, 12, 10, 12, 0, 0)
            .unwrap();
        backend.set_ddc_capabilities(
            &mon.id,
            DdcCapabilities {
                vcp_codes: vec![0x10, 0x12],
                vcp_ranges: vec![ReportedVcpRange {
                    code: 0x12,
                    min: 0,
                    max: 255,
                }],
                ..DdcCapabilities::default()
            },
        );

        // Unset: byte-identical 0x10 behaviour through the percent store.
        assert_eq!(backend.brightness_vcp_code(&mon), 0x10);
        backend
            .set_hardware_brightness_with_policy(&mon, 60, t0, true, None)
            .unwrap();
        assert_eq!(backend.brightness_vcp_used_for(&mon.id), Some(0x10));
        assert_eq!(backend.read_hardware_brightness(&mon).unwrap(), 60);
        assert_eq!(backend.generic_vcp_raw(&mon.id, 0x12), None);

        // Set: writes/reads route through 0x12 normalized by its caps range.
        let mut overrides = BTreeMap::new();
        overrides.insert(mon.id.clone(), Some(0x12));
        backend.set_brightness_vcp_overrides(&overrides);
        assert_eq!(backend.brightness_vcp_code(&mon), 0x12);
        backend
            .set_hardware_brightness_with_policy(
                &mon,
                50,
                t0 + chrono::Duration::seconds(5),
                true,
                None,
            )
            .unwrap();
        assert_eq!(backend.brightness_vcp_used_for(&mon.id), Some(0x12));
        assert_eq!(backend.generic_vcp_raw(&mon.id, 0x12), Some(128));
        assert_eq!(backend.read_hardware_brightness(&mon).unwrap(), 50);

        // Clearing the override restores luminance exactly.
        backend.set_brightness_vcp_overrides(&BTreeMap::new());
        assert_eq!(backend.brightness_vcp_code(&mon), 0x10);
        assert_eq!(backend.read_hardware_brightness(&mon).unwrap(), 50);

        // Remap to a bare code (reported, no parsed range) falls back to
        // legacy 0x10 behavior for reads/writes.
        backend.set_ddc_capabilities(
            &mon.id,
            DdcCapabilities {
                vcp_codes: vec![0x10, 0x12],
                ..DdcCapabilities::default()
            },
        );
        let mut overrides = BTreeMap::new();
        overrides.insert(mon.id.clone(), Some(0x12));
        backend.set_brightness_vcp_overrides(&overrides);
        assert_eq!(backend.brightness_vcp_code(&mon), 0x12);
        backend
            .set_hardware_brightness_with_policy(
                &mon,
                60,
                t0 + chrono::Duration::seconds(20),
                true,
                None,
            )
            .unwrap();
        assert_eq!(backend.brightness_vcp_used_for(&mon.id), Some(0x10));
        assert_eq!(backend.read_hardware_brightness(&mon).unwrap(), 60);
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

    #[test]
    fn mock_probe_queries_return_caps_and_connection_without_hardware_writes() {
        let mon = sample_monitor();
        let backend = MockDisplayBackend::with_monitors(vec![mon.clone()]);
        assert_eq!(backend.capabilities_string(&mon), None);
        assert_eq!(backend.connection_type(&mon), None);

        let caps = "vcp(10 16(0 255) 18(0 255) 1A(0 255))";
        backend.set_capabilities_string(&mon.id, caps);
        backend.set_connection_type(&mon.id, "HDMI");
        assert_eq!(backend.capabilities_string(&mon).as_deref(), Some(caps));
        assert_eq!(backend.connection_type(&mon).as_deref(), Some("HDMI"));
        assert_eq!(backend.apply_color_call_count(), 0);
        assert_eq!(backend.set_hardware_call_count(), 0);
        assert_eq!(backend.set_rgb_gain_call_count(), 0);
        assert_eq!(backend.apply_mhc2_call_count(), 0);
        assert_eq!(backend.restore_mhc2_call_count(), 0);

        let mut internal = sample_monitor();
        internal.id = MonitorId("INTERNAL_1".to_string());
        internal.is_internal_panel = true;
        let internal_backend = MockDisplayBackend::with_monitors(vec![internal.clone()]);
        assert_eq!(
            internal_backend.connection_type(&internal).as_deref(),
            Some("Internal")
        );
    }

    #[test]
    fn mock_power_off_is_capability_gated_guarded_and_counted_per_monitor() {
        use chrono::{Duration, TimeZone as _};
        let mon = sample_monitor();
        let mut wmi_only = sample_monitor();
        wmi_only.id = MonitorId("WMI_ONLY".to_string());
        wmi_only.supports_ddcci = false;
        wmi_only.supports_wmi_brightness = true;
        let backend = MockDisplayBackend::with_monitors(vec![mon.clone(), wmi_only.clone()]);
        let t0 = chrono::Utc
            .with_ymd_and_hms(2026, 11, 27, 12, 0, 0)
            .unwrap();

        // DDC/CI monitors default to power-capable; explicit opt-out wins.
        assert!(backend.supports_ddc_power_off(&mon));
        assert!(!backend.supports_ddc_power_off(&wmi_only));
        backend.set_ddc_power_capable(&mon.id, false);
        assert!(!backend.supports_ddc_power_off(&mon));
        backend.set_ddc_power_capable(&mon.id, true);

        let status = backend
            .set_display_power_off_with_policy(&mon, t0, true, None)
            .unwrap();
        assert_eq!(status, HardwareWriteStatus::Written { attempts: 1 });
        assert_eq!(backend.set_power_off_call_count(), 1);
        assert_eq!(backend.set_power_off_call_count_for(&mon.id), 1);
        assert_eq!(backend.set_power_off_call_count_for(&wmi_only.id), 0);

        // Guard debounce suppresses an immediate interactive repeat.
        let status = backend
            .set_display_power_off_with_policy(&mon, t0 + Duration::milliseconds(50), true, None)
            .unwrap();
        assert_eq!(status, HardwareWriteStatus::SkippedByGuard);
        assert_eq!(backend.set_power_off_call_count(), 1);

        // Non-DDC monitor is unsupported and never counted.
        let err = backend
            .set_display_power_off_with_policy(&wmi_only, t0, true, None)
            .unwrap_err();
        assert!(matches!(err, DisplayError::Unsupported(_)));
        assert_eq!(backend.set_power_off_call_count_for(&wmi_only.id), 0);
    }

    #[test]
    fn mock_contrast_is_capability_gated_guarded_and_counted() {
        use chrono::{Duration, TimeZone as _};
        let mon = sample_monitor();
        let mut wmi_only = sample_monitor();
        wmi_only.id = MonitorId("WMI_ONLY".to_string());
        wmi_only.supports_ddcci = false;
        wmi_only.supports_wmi_brightness = true;
        let backend = MockDisplayBackend::with_monitors(vec![mon.clone(), wmi_only.clone()]);
        let t0 = chrono::Utc
            .with_ymd_and_hms(2026, 11, 27, 12, 0, 0)
            .unwrap();

        // No caps reported yet: reads and writes are unsupported with zero writes.
        assert!(matches!(
            backend.read_hardware_contrast(&mon),
            Err(DisplayError::Unsupported(_))
        ));
        assert!(matches!(
            backend.set_contrast_with_policy(&mon, 60, t0, true, None),
            Err(DisplayError::Unsupported(_))
        ));
        assert_eq!(backend.set_contrast_call_count(), 0);

        // Caps report a contrast range: seeding from a live read works.
        backend.set_ddc_capabilities(
            &mon.id,
            DdcCapabilities {
                contrast: Some(VcpRange::new(0, 100)),
                ..DdcCapabilities::default()
            },
        );
        backend.set_contrast(&mon.id, 33);
        assert_eq!(backend.read_hardware_contrast(&mon).unwrap(), 33);

        let status = backend
            .set_contrast_with_policy(&mon, 60, t0, false, None)
            .unwrap();
        assert_eq!(status, HardwareWriteStatus::Written { attempts: 1 });
        assert_eq!(backend.set_contrast_call_count(), 1);
        assert_eq!(backend.contrast(&mon.id), Some(60));
        assert_eq!(backend.read_hardware_contrast(&mon).unwrap(), 60);

        // Scheduled floors hold through the mock seam (1% delta, cooldown).
        let status = backend
            .set_contrast_with_policy(&mon, 59, t0 + Duration::seconds(120), false, None)
            .unwrap();
        assert_eq!(status, HardwareWriteStatus::SkippedByGuard);
        let status = backend
            .set_contrast_with_policy(&mon, 40, t0 + Duration::seconds(30), false, None)
            .unwrap();
        assert_eq!(status, HardwareWriteStatus::SkippedByGuard);
        assert_eq!(backend.set_contrast_call_count(), 1);

        // Interactive bypass writes, and the contrast clock is independent
        // of the hardware-brightness clock (brightness still at its seed).
        let status = backend
            .set_contrast_with_policy(&mon, 41, t0 + Duration::seconds(31), true, None)
            .unwrap();
        assert_eq!(status, HardwareWriteStatus::Written { attempts: 1 });
        assert_eq!(backend.set_contrast_call_count(), 2);
        assert_eq!(backend.read_hardware_brightness(&mon).unwrap(), 80);

        // Non-DDC monitor: unsupported, zero counted writes.
        backend.set_ddc_capabilities(
            &wmi_only.id,
            DdcCapabilities {
                contrast: Some(VcpRange::new(0, 100)),
                ..DdcCapabilities::default()
            },
        );
        assert!(matches!(
            backend.set_contrast_with_policy(&wmi_only, 60, t0, true, None),
            Err(DisplayError::Unsupported(_))
        ));
        assert_eq!(backend.set_contrast_call_count(), 2);
    }

    #[test]
    fn mock_backend_snapshots_applies_and_restores_mhc2_profiles_and_tracks_custom_profiles() {
        let mut hdr_mon = sample_monitor();
        hdr_mon.id = MonitorId("HDR_MON".to_string());
        hdr_mon.hdr_active = true;
        hdr_mon.supports_gdi_gamma = false;

        let mut sdr_mon = sample_monitor();
        sdr_mon.id = MonitorId("SDR_MON".to_string());
        sdr_mon.is_primary = false;

        let backend = MockDisplayBackend::with_monitors(vec![hdr_mon.clone(), sdr_mon.clone()]);
        backend.set_initial_wcs_default(&hdr_mon.id, Some("Dell_HDR_Calibrated.icm".to_string()));
        backend.set_initial_wcs_default(&sdr_mon.id, None);

        assert!(!backend.is_mhc2_profile_installed("Lumos_MHC2_3400K_80pct.icm"));
        assert!(
            backend
                .apply_mhc2_profile(&hdr_mon, "Lumos_MHC2_3400K_80pct.icm")
                .is_err()
        );

        backend.set_hdr_profiles_installed(true);
        assert!(backend.is_mhc2_profile_installed("Lumos_MHC2_3400K_80pct.icm"));

        let custom_name = "Lumos_MHC2_Custom_1000_0120_0050_060pct.icm";
        assert!(!backend.is_mhc2_profile_installed(custom_name));
        backend.install_mock_custom_profile(custom_name);
        assert!(backend.is_mhc2_profile_installed(custom_name));

        // First apply snapshots original default before setting Lumos profile.
        backend
            .apply_mhc2_profile(&hdr_mon, "Lumos_MHC2_3400K_80pct.icm")
            .unwrap();
        assert_eq!(
            backend.active_wcs_profile(&hdr_mon.id).as_deref(),
            Some("Lumos_MHC2_3400K_80pct.icm")
        );
        assert_eq!(
            backend.snapshotted_wcs_default(&hdr_mon.id),
            Some(Some("Dell_HDR_Calibrated.icm".to_string()))
        );

        // Second apply preserves original snapshot instead of overwriting with 3400K.
        backend.apply_mhc2_profile(&hdr_mon, custom_name).unwrap();
        assert_eq!(
            backend.active_wcs_profile(&hdr_mon.id).as_deref(),
            Some(custom_name)
        );
        assert_eq!(
            backend.snapshotted_wcs_default(&hdr_mon.id),
            Some(Some("Dell_HDR_Calibrated.icm".to_string()))
        );

        // Explicit SDR Mhc2 uses Standard color mode.
        backend
            .apply_mhc2_profile(&sdr_mon, "Lumos_MHC2_3200K_90pct.icm")
            .unwrap();
        assert_eq!(backend.apply_mhc2_call_count(), 3);

        // Explicit restore returns HDR monitor to snapshotted default.
        backend.restore_mhc2_profile(&hdr_mon).unwrap();
        assert_eq!(
            backend.active_wcs_profile(&hdr_mon.id).as_deref(),
            Some("Dell_HDR_Calibrated.icm")
        );
        assert_eq!(backend.snapshotted_wcs_default(&hdr_mon.id), None);

        // reset_all restores remaining active SDR Mhc2 monitor back to None.
        backend.reset_all().unwrap();
        assert_eq!(backend.active_wcs_profile(&sdr_mon.id), None);
        assert_eq!(backend.restore_mhc2_call_count(), 2);

        let events = backend.mhc2_events();
        assert_eq!(events.len(), 5);
        assert!(matches!(
            &events[0].action,
            MockMhc2Action::Applied {
                profile_name,
                mode: Mhc2ColorMode::Extended
            } if profile_name == "Lumos_MHC2_3400K_80pct.icm"
        ));
        assert!(matches!(
            &events[2].action,
            MockMhc2Action::Applied {
                profile_name,
                mode: Mhc2ColorMode::Standard
            } if profile_name == "Lumos_MHC2_3200K_90pct.icm"
        ));
        assert!(matches!(
            &events[3].action,
            MockMhc2Action::Restored {
                restored_default: Some(orig)
            } if orig == "Dell_HDR_Calibrated.icm"
        ));
        assert!(matches!(
            &events[4].action,
            MockMhc2Action::Restored {
                restored_default: None
            }
        ));
    }
}
