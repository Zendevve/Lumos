//! Versioned TOML configuration schema, validation, and atomic disk persistence.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::NaiveTime;
use serde::{Deserialize, Serialize};

use crate::color_backend::RgbGainPercent;
use thiserror::Error;

/// Current configuration schema version supported by this build.
pub const CURRENT_SCHEMA_VERSION: u32 = 1;

/// Canonical built-in Preset Profile names supported by Lumos, in canonical
/// (cycling/catalog) order: the original five first, then the lighting-type
/// built-ins (`ember` through `sunlight`) in ascending Kelvin order.
pub const BUILTIN_PROFILE_NAMES: [&str; 12] = [
    "warm",
    "reading",
    "darkroom",
    "movie",
    "neutral",
    "ember",
    "candle",
    "warm_incandescent",
    "incandescent",
    "halogen",
    "fluorescent",
    "sunlight",
];

/// Minimum allowed per-monitor color temperature calibration offset in Kelvin.
pub const MIN_KELVIN_OFFSET: i32 = -2000;
/// Maximum allowed per-monitor color temperature calibration offset in Kelvin.
pub const MAX_KELVIN_OFFSET: i32 = 2000;
/// Minimum allowed per-monitor brightness calibration offset in percentage points.
pub const MIN_BRIGHTNESS_OFFSET: i32 = -50;
/// Maximum allowed per-monitor brightness calibration offset in percentage points.
pub const MAX_BRIGHTNESS_OFFSET: i32 = 50;

/// Normalizes an executable name (`code` -> `code.exe`, trims whitespace/quotes/paths).
#[must_use]
pub fn normalize_executable_name(raw: &str) -> Option<String> {
    let cleaned = raw.trim().trim_matches('"');
    if cleaned.is_empty() {
        return None;
    }
    let file_part = cleaned.rsplit(['\\', '/']).next().unwrap_or(cleaned).trim();
    if file_part.is_empty() {
        return None;
    }
    let lower = file_part.to_ascii_lowercase();
    if lower == ".exe" {
        return None;
    }
    if lower.ends_with(".exe") {
        Some(lower)
    } else {
        Some(format!("{lower}.exe"))
    }
}

/// Clamps a per-monitor Kelvin calibration offset to `-2000..=2000`.
#[must_use]
pub fn clamp_kelvin_offset(offset: i32) -> i32 {
    offset.clamp(MIN_KELVIN_OFFSET, MAX_KELVIN_OFFSET)
}

/// Clamps a per-monitor brightness calibration offset to `-50..=50`.
#[must_use]
pub fn clamp_brightness_offset(offset: i32) -> i32 {
    offset.clamp(MIN_BRIGHTNESS_OFFSET, MAX_BRIGHTNESS_OFFSET)
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("I/O error accessing config: {0}")]
    Io(#[from] std::io::Error),
    #[error("failed to parse TOML config: {0}")]
    TomlParse(#[from] toml::de::Error),
    #[error("failed to serialize TOML config: {0}")]
    TomlSerialize(#[from] toml::ser::Error),
    #[error("failed to edit serialized TOML config: {0}")]
    TomlEdit(#[from] toml_edit::TomlError),
    #[error("unsupported config schema_version {found} (max supported: {supported})")]
    UnsupportedSchemaVersion { found: u32, supported: u32 },
    #[error("invalid configuration: {0}")]
    Validation(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LumosConfig {
    pub schema_version: u32,
    pub general: GeneralConfig,
    pub schedule: ScheduleConfig,
    pub ddcci: DdcciConfig,
    pub automation: AutomationConfig,
    pub app_rules: Vec<AppRule>,
    pub monitors: BTreeMap<String, MonitorConfig>,
    pub profiles: BTreeMap<String, ProfileConfig>,
    pub hotkeys: HotkeysConfig,
    /// Global Ambient Light Sensor settings (#85): `off` by default, so a
    /// v0.8.0 config loads with byte-identical behaviour.
    pub als: AlsConfig,
    /// Smart-lighting targets and send policy (#88). Additive: absent in
    /// v0.8.0 TOML, defaults to disabled (zero-network posture).
    #[serde(default)]
    pub smart_lighting: crate::smart_lighting::SmartLightingConfig,
}

impl Default for LumosConfig {
    fn default() -> Self {
        let mut profiles = BTreeMap::new();
        profiles.insert(
            "darkroom".to_string(),
            default_builtin_profile("darkroom").expect("canonical darkroom preset"),
        );

        Self {
            schema_version: CURRENT_SCHEMA_VERSION,
            general: GeneralConfig::default(),
            schedule: ScheduleConfig::default(),
            ddcci: DdcciConfig::default(),
            automation: AutomationConfig::default(),
            app_rules: Vec::new(),
            monitors: BTreeMap::new(),
            profiles,
            hotkeys: HotkeysConfig::default(),
            als: AlsConfig::default(),
            smart_lighting: crate::smart_lighting::SmartLightingConfig::default(),
        }
    }
}

/// Minimum persisted Dashboard window width (mirrors the Dashboard
/// `window_min_size` in the UI).
pub const MIN_DASHBOARD_WINDOW_WIDTH: u32 = 720;
/// Minimum persisted Dashboard window height (mirrors the Dashboard
/// `window_min_size` in the UI).
pub const MIN_DASHBOARD_WINDOW_HEIGHT: u32 = 480;
/// Maximum persisted Dashboard window dimension, either axis.
pub const MAX_DASHBOARD_WINDOW_DIMENSION: u32 = 16_384;
/// Maximum absolute persisted Dashboard window origin coordinate, either
/// axis (virtual-desktop origins may be negative on multi-monitor setups).
pub const MAX_DASHBOARD_WINDOW_COORD: i32 = 32_768;

/// Persisted Dashboard window bounds (#80): virtual-desktop origin plus
/// size in pixels. `None` in [`GeneralConfig::dashboard_bounds`] means no
/// remembered position — the Dashboard opens centred.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DashboardWindowBounds {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl DashboardWindowBounds {
    /// Clamps the bounds into the range config validation accepts, so an
    /// intent builder can never emit a patch the daemon would reject.
    #[must_use]
    pub fn sanitized(self) -> Self {
        Self {
            x: self
                .x
                .clamp(-MAX_DASHBOARD_WINDOW_COORD, MAX_DASHBOARD_WINDOW_COORD),
            y: self
                .y
                .clamp(-MAX_DASHBOARD_WINDOW_COORD, MAX_DASHBOARD_WINDOW_COORD),
            width: self
                .width
                .clamp(MIN_DASHBOARD_WINDOW_WIDTH, MAX_DASHBOARD_WINDOW_DIMENSION),
            height: self
                .height
                .clamp(MIN_DASHBOARD_WINDOW_HEIGHT, MAX_DASHBOARD_WINDOW_DIMENSION),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralConfig {
    pub autostart: bool,
    pub start_minimized: bool,
    pub restore_gamma_on_exit: bool,
    pub gamma_watchdog_interval_secs: u64,
    pub extended_gamma_acknowledged: bool,
    /// Show the transient OSD Toast after hotkey-driven state changes.
    pub show_hotkey_osd: bool,
    /// Invert the tray-icon mouse-wheel brightness direction (#79).
    /// Default `false`: wheel forward (away) brightens.
    pub tray_wheel_invert: bool,
    /// Grayscale reading mode (#73): desaturates the GDI/SDR picture to a
    /// luminance-weighted grey. Persisted runtime toggle (default off);
    /// HDR/ACM monitors keep their colour target unchanged.
    #[serde(default)]
    pub grayscale_enabled: bool,
    /// Dim-on-disable (#74): when on, entering Pause dips the software
    /// brightness target to 30% for 1500 ms (injected-time state in core
    /// resolution), then releases to the Pause neutral target through the
    /// existing transition engine. Hardware brightness and RGB gain are
    /// untouched. Default `false`.
    pub dim_on_pause: bool,
    /// Power signal used by Turn Off Displays (tray item / hotkey): the
    /// software monitor-power broadcast, DDC/CI power (`0xE1`), or both.
    /// Default software-only; the DDC path is capability-gated per monitor.
    pub turn_off_displays_signal: TurnOffDisplaysSignal,
    /// Hotkey OSD presentation for brightness actions (#78): text toast
    /// (default) or slider overlay. Temperature/Pause/profile actions keep
    /// text toasts in both styles; `show_hotkey_osd` gates both.
    pub osd_style: OsdStyle,
    /// Last Dashboard window position (#80). `None` (absent in TOML) means
    /// no remembered position: the Dashboard opens centred. Cleared by the
    /// Dashboard "Reset position" control.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dashboard_bounds: Option<DashboardWindowBounds>,
    /// Hold neutral in an active Remote Desktop session (#77); default on.
    pub disable_in_rdp: bool,
}

/// Hotkey OSD presentation style (#78).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum OsdStyle {
    /// Text OSD Toast for every hotkey outcome (legacy behaviour).
    #[default]
    Toast,
    /// Slider overlay (bar + percent) for brightness hotkey actions;
    /// text toasts for everything else.
    Slider,
}

/// Which power signal(s) Turn Off Displays sends (#69).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TurnOffDisplaysSignal {
    /// `SC_MONITORPOWER` broadcast only (the OS standby signal every panel obeys).
    #[default]
    Software,
    /// DDC/CI VCP `0xE1` standby/off only, where the panel reports it.
    Ddc,
    /// Software broadcast plus DDC/CI power where capable.
    Both,
}

impl TurnOffDisplaysSignal {
    #[must_use]
    pub const fn uses_software(self) -> bool {
        matches!(self, Self::Software | Self::Both)
    }

    #[must_use]
    pub const fn uses_ddc(self) -> bool {
        matches!(self, Self::Ddc | Self::Both)
    }
}

/// Per-monitor facts the Turn Off Displays intent builder routes on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnOffMonitorFacts {
    pub monitor_id: String,
    /// Per-monitor `block_ddcci` config: DDC writes are suppressed for it.
    pub block_ddcci: bool,
    pub supports_ddcci: bool,
    /// The panel's capabilities report DDC power (`0xE1`) support.
    pub ddc_power_capable: bool,
}

/// Routing decision for one monitor under Turn Off Displays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnOffMonitorIntent {
    pub monitor_id: String,
    /// Covered by the software monitor-power broadcast (only when the
    /// setting itself requests the software signal).
    pub send_software_signal: bool,
    pub send_ddc_power_off: bool,
}

/// Routing decision for a whole Turn Off Displays invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnOffDisplaysIntent {
    /// Fire the single global software broadcast once.
    pub send_software_signal: bool,
    pub monitors: Vec<TurnOffMonitorIntent>,
}

/// Builds the Turn Off Displays routing intent for `signal` over `facts`.
///
/// The software broadcast fires ONLY when the setting asks for it
/// (`Software`|`Both`) — never as a fallback in `Ddc`-only mode: a monitor
/// the DDC path cannot reach simply does not power off. The DDC path
/// attempts `0xE1` whenever the setting asks (`Ddc`|`Both`) and the
/// monitor is not block-DDC, regardless of the cached
/// `supports_ddcci`/`ddc_power_capable` facts (a cold caps cache must not
/// leak a software signal or skip the attempt): the worker's fresh caps
/// re-check decides, writing nothing when `0xE1` is truly absent.
#[must_use]
pub fn build_turn_off_intent(
    signal: TurnOffDisplaysSignal,
    facts: &[TurnOffMonitorFacts],
) -> TurnOffDisplaysIntent {
    let monitors: Vec<TurnOffMonitorIntent> = facts
        .iter()
        .map(|fact| TurnOffMonitorIntent {
            monitor_id: fact.monitor_id.clone(),
            send_software_signal: signal.uses_software(),
            send_ddc_power_off: signal.uses_ddc() && !fact.block_ddcci,
        })
        .collect();
    let send_software_signal = monitors.iter().any(|m| m.send_software_signal);
    TurnOffDisplaysIntent {
        send_software_signal,
        monitors,
    }
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            autostart: true,
            start_minimized: true,
            restore_gamma_on_exit: true,
            gamma_watchdog_interval_secs: 5,
            extended_gamma_acknowledged: false,
            show_hotkey_osd: true,
            tray_wheel_invert: false,
            grayscale_enabled: false,
            dim_on_pause: false,
            turn_off_displays_signal: TurnOffDisplaysSignal::default(),
            osd_style: OsdStyle::default(),
            dashboard_bounds: None,
            disable_in_rdp: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleMode {
    #[default]
    Solar,
    Manual,
    Static,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ScheduleConfig {
    pub mode: ScheduleMode,
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,
    pub manual_sunrise: String,
    pub manual_sunset: String,
    pub transition_minutes: u32,
    /// Optional transition duration in seconds; when set it wins over
    /// `transition_minutes * 60` (legacy fallback). `None` = use minutes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transition_seconds: Option<u32>,
    /// Fraction of the transition window on the day side of the event
    /// (`0.0..=1.0`, default `0.5` centred). For sunrise `0` ends the
    /// transition at the event and `1` starts it there; sunset is mirrored
    /// (its day side is before the event), so `0.5` reproduces the legacy
    /// centred windows exactly.
    pub transition_offset: f64,
    /// Shifts every schedule event by this many minutes (`-180..=180`).
    pub minute_offset: i32,
    /// Optional local wake time (`HH:MM`) anchoring the Bedtime segment
    /// (#54). `None` disables bedtime and reproduces the pre-bedtime
    /// evaluation exactly; `sleep_hours`/`bedtime_kelvin` are inert then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake_time: Option<String>,
    /// Hours slept before `wake_time`; sleep start is `wake - sleep_hours`.
    /// Fractional hours are allowed. Default `8.0`.
    pub sleep_hours: f64,
    /// Optional Bedtime hold temperature. `None` resolves at evaluation
    /// time to `night_kelvin - 400` clamped to `>= 1000`, so night-kelvin
    /// edits flow through without rewriting this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bedtime_kelvin: Option<u32>,
    pub day_kelvin: u32,
    pub night_kelvin: u32,
    pub day_brightness: u8,
    pub night_brightness: u8,
    pub schedule_hardware_brightness: bool,
    /// Warmth coupling (#74): when on, per-monitor resolution derives the
    /// scheduled Kelvin from an effective night factor of
    /// `max(schedule night factor, 1 - hw_target/100)`, so dimming the
    /// backlight warms the colour. Default `false` (byte-identical
    /// evaluation); no effect where hardware brightness is unmanaged or
    /// during Bedtime.
    pub couple_warmth_to_backlight: bool,
}

impl Default for ScheduleConfig {
    fn default() -> Self {
        Self {
            mode: ScheduleMode::Solar,
            latitude: None,
            longitude: None,
            manual_sunrise: "06:30".to_string(),
            manual_sunset: "18:00".to_string(),
            transition_minutes: 45,
            transition_seconds: None,
            transition_offset: 0.5,
            minute_offset: 0,
            wake_time: None,
            sleep_hours: DEFAULT_SLEEP_HOURS,
            bedtime_kelvin: None,
            day_kelvin: 6500,
            night_kelvin: 3400,
            day_brightness: 80,
            night_brightness: 35,
            schedule_hardware_brightness: true,
            couple_warmth_to_backlight: false,
        }
    }
}

/// Legacy evaluator cap: transition windows never exceed 24h (the
/// pre-seconds cap of 1440 minutes).
pub const MAX_RESOLVED_TRANSITION_SECONDS: u32 = 86_400;
/// Default `transition_offset`: centred on the event (legacy behaviour).
pub const DEFAULT_TRANSITION_OFFSET: f64 = 0.5;
/// Inclusive bound for `minute_offset`.
pub const MAX_MINUTE_OFFSET: i32 = 180;
/// Default `sleep_hours` when a config carries no wake/bedtime fields.
pub const DEFAULT_SLEEP_HOURS: f64 = 8.0;
/// Inclusive `sleep_hours` validation/sanitization bounds (#54).
pub const MIN_SLEEP_HOURS: f64 = 1.0;
pub const MAX_SLEEP_HOURS: f64 = 16.0;
/// Default Bedtime offset below `night_kelvin` when `bedtime_kelvin` is unset.
pub const BEDTIME_KELVIN_DROP: u32 = 400;

impl ScheduleConfig {
    /// Resolved transition duration in seconds: explicit
    /// `transition_seconds` wins, otherwise `transition_minutes * 60`.
    /// Capped at 24h, matching the legacy evaluator cap.
    #[must_use]
    pub fn resolved_transition_seconds(&self) -> u32 {
        self.transition_seconds
            .unwrap_or_else(|| self.transition_minutes.saturating_mul(60))
            .min(MAX_RESOLVED_TRANSITION_SECONDS)
    }

    /// Resolved transition duration expressed in whole minutes, rounded
    /// from [`Self::resolved_transition_seconds`]. Used to hydrate the
    /// legacy minutes field when an explicit `transition_seconds` wins,
    /// so the Dashboard never shows a stale minutes value (applying
    /// minutes still clears the seconds override, as before).
    #[must_use]
    pub fn resolved_transition_minutes(&self) -> u32 {
        ((f64::from(self.resolved_transition_seconds()) / 60.0).round()) as u32
    }

    /// Sanitized transition offset in `0.0..=1.0` (non-finite → centred).
    #[must_use]
    pub fn resolved_transition_offset(&self) -> f64 {
        if self.transition_offset.is_finite() {
            self.transition_offset.clamp(0.0, 1.0)
        } else {
            DEFAULT_TRANSITION_OFFSET
        }
    }

    /// Sanitized minute offset in `-180..=180`.
    #[must_use]
    pub fn resolved_minute_offset(&self) -> i32 {
        self.minute_offset
            .clamp(-MAX_MINUTE_OFFSET, MAX_MINUTE_OFFSET)
    }

    pub fn parsed_manual_sunrise(&self) -> Result<NaiveTime, ConfigError> {
        NaiveTime::parse_from_str(self.manual_sunrise.trim(), "%H:%M").map_err(|e| {
            ConfigError::Validation(format!(
                "invalid schedule.manual_sunrise '{}': {e}",
                self.manual_sunrise
            ))
        })
    }

    /// Sanitized sleep duration: non-finite → default, otherwise clamped
    /// to `MIN_SLEEP_HOURS..=MAX_SLEEP_HOURS`, so unvalidated configs
    /// (e.g. in-memory test fixtures) cannot produce degenerate windows.
    #[must_use]
    pub fn resolved_sleep_hours(&self) -> f64 {
        if self.sleep_hours.is_finite() {
            self.sleep_hours.clamp(MIN_SLEEP_HOURS, MAX_SLEEP_HOURS)
        } else {
            DEFAULT_SLEEP_HOURS
        }
    }

    /// Resolved Bedtime hold temperature, computed at evaluation time:
    /// explicit `bedtime_kelvin` wins, otherwise `night_kelvin - 400`
    /// clamped to `>= 1000` (and the whole result to `1000..=10000`).
    #[must_use]
    pub fn resolved_bedtime_kelvin(&self) -> u32 {
        self.bedtime_kelvin
            .unwrap_or_else(|| {
                self.night_kelvin
                    .saturating_sub(BEDTIME_KELVIN_DROP)
                    .max(1000)
            })
            .clamp(1000, 10_000)
    }

    /// Parsed optional wake time: `Ok(None)` when unset, `Ok(Some(t))`
    /// for a well-formed `HH:MM`, error otherwise.
    pub fn parsed_wake_time(&self) -> Result<Option<NaiveTime>, ConfigError> {
        match &self.wake_time {
            None => Ok(None),
            Some(raw) => NaiveTime::parse_from_str(raw.trim(), "%H:%M")
                .map(Some)
                .map_err(|e| {
                    ConfigError::Validation(format!("invalid schedule.wake_time '{raw}': {e}"))
                }),
        }
    }

    pub fn parsed_manual_sunset(&self) -> Result<NaiveTime, ConfigError> {
        NaiveTime::parse_from_str(self.manual_sunset.trim(), "%H:%M").map_err(|e| {
            ConfigError::Validation(format!(
                "invalid schedule.manual_sunset '{}': {e}",
                self.manual_sunset
            ))
        })
    }
}

/// Global Ambient Light Sensor mode (#85, FR-18).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AlsMode {
    /// ALS off: resolution is identical to pre-feature behaviour.
    #[default]
    Off,
    /// Display-only readout (Monitorian parity): the mapped preview is
    /// computed and exposed but nothing is ever written.
    Display,
    /// Full control: the `AmbientLight` Override Source tier drives
    /// Hardware Brightness for opted-in Monitors.
    Auto,
}

impl AlsMode {
    /// Stable lowercase label (`"off"` / `"display"` / `"auto"`) for
    /// status surfaces and config-intent patches.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Display => "display",
            Self::Auto => "auto",
        }
    }
}

/// Global `[als]` section (#85, FR-18): sensor smoothing/staleness shared
/// by every Monitor. Per-Monitor endpoints live on [`MonitorConfig`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AlsConfig {
    /// `off` (default, byte-identical behaviour) / `display` (preview only,
    /// zero writes) / `auto` (full control).
    pub mode: AlsMode,
    /// Exponential-smoothing time constant in seconds (`1..=300`).
    pub smoothing_secs: u32,
    /// Sensor-fact expiry in seconds (`10..=3600`): older readings resolve
    /// as absent and fall through to Scheduled.
    pub stale_secs: u32,
}

impl Default for AlsConfig {
    fn default() -> Self {
        Self {
            mode: AlsMode::Off,
            smoothing_secs: crate::als::DEFAULT_SMOOTHING_SECS,
            stale_secs: crate::als::DEFAULT_STALE_SECS,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DdcciConfig {
    pub enabled: bool,
    pub eeprom_min_delta_percent: u8,
    pub eeprom_min_interval_secs: u64,
    pub slider_debounce_ms: u64,
    pub max_retries: u32,
}

impl Default for DdcciConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            eeprom_min_delta_percent: 2,
            eeprom_min_interval_secs: 60,
            slider_debounce_ms: 250,
            max_retries: 3,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AutomationConfig {
    pub pause_on_fullscreen: bool,
    pub fullscreen_ignore_list: Vec<String>,
    pub transition_on_pause_ms: u64,
    /// Opt-in idle dimming (#77): dim to a software-brightness tier after
    /// the configured inactivity timeout. Default off.
    pub idle_dim_enabled: bool,
    /// Inactivity timeout for idle dimming, in minutes. Default `5`.
    pub idle_dim_timeout_minutes: u32,
    /// Software-brightness percent applied by the idle-dim tier. Default `30`.
    pub idle_dim_software_percent: u8,
}

impl Default for AutomationConfig {
    fn default() -> Self {
        Self {
            pause_on_fullscreen: true,
            fullscreen_ignore_list: vec!["explorer.exe".into(), "SearchHost.exe".into()],
            transition_on_pause_ms: 1200,
            idle_dim_enabled: false,
            idle_dim_timeout_minutes: 5,
            idle_dim_software_percent: 30,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppRuleAction {
    Pause,
    Profile,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppRule {
    pub process_name: String,
    pub action: AppRuleAction,
    #[serde(default)]
    pub profile_name: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum BackendOverride {
    #[default]
    Auto,
    Gdi,
    #[serde(alias = "overlay")]
    Mhc2,
    Disabled,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CustomTintConfig {
    pub enabled: bool,
    pub r: f32,
    pub g: f32,
    pub b: f32,
}

impl Default for CustomTintConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            r: 1.0,
            g: 1.0,
            b: 1.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MonitorConfig {
    pub friendly_name: String,
    pub sync_with_master: bool,
    pub kelvin_offset: i32,
    pub brightness_offset: i32,
    pub backend_override: BackendOverride,
    pub custom_tint: CustomTintConfig,
    /// Hardware RGB Gain percent per channel (R/G/B), applied in the panel
    /// scaler via DDC/CI. Neutral `[100, 100, 100]` is the no-op.
    pub hardware_rgb_gain: RgbGainPercent,
    /// User rename override (`""` = none). Wins over the live friendly name
    /// for display everywhere; the Monitor ID remains the stable key (#49).
    pub display_name: String,
    /// Hide this Monitor from Flyout/Dashboard lists (presentation only;
    /// CLI listings still include it, flagged hidden).
    pub hidden: bool,
    /// Skip automatic targets (schedule/preset profile/App Rule/startup);
    /// explicit manual sets still apply.
    pub skip_auto_apply: bool,
    /// Exclude hold (#76): freeze this Monitor at a runtime snapshot of
    /// its then-resolved target, immune to schedule/Master/App Rules/
    /// profiles/timed activation and even global Pause. Stronger than
    /// `skip_auto_apply`; only an explicit per-monitor manual set updates
    /// the snapshot. The snapshot itself is runtime-only state (never
    /// persisted); after a restart with this set, the first resolved
    /// target becomes the snapshot.
    pub excluded: bool,
    /// Block DDC/CI for this Monitor: no hardware brightness or RGB gain
    /// writes; brightness falls back to the software path.
    pub block_ddcci: bool,
    /// User-added generic VCP features (#67): capability-reported,
    /// non-denylisted codes shown as labelled sliders in Displays.
    #[serde(default)]
    pub generic_vcp_features: Vec<GenericVcpFeatureConfig>,
    /// Per-monitor brightness VCP override (#67): replaces luminance
    /// `0x10` for this Monitor's brightness reads/writes (including caps
    /// normalization). `None` = `0x10` exactly as before.
    #[serde(default)]
    pub brightness_vcp: Option<u16>,
    /// Saved DDC/CI contrast (`0x12`) percent (`None` = never edited; the
    /// panel value is left untouched until the first edit, which seeds
    /// from a live read where possible, else 50 — see
    /// `config_intent::seeded_contrast_percent`).
    #[serde(default)]
    pub hardware_contrast_percent: Option<u8>,
    /// Hardware-brightness output mapping (#68): linear range low endpoint
    /// (input `0` maps here). Default `0` = identity.
    pub hardware_brightness_range_low: u8,
    /// Hardware-brightness output mapping (#68): linear range high endpoint
    /// (input `100` maps here). Default `100` = identity.
    pub hardware_brightness_range_high: u8,
    /// Hardware-brightness calibration curve (#68): 2-5 strictly monotonic
    /// input->output points; a configured curve wins over the range remap.
    /// Empty = no curve.
    pub hardware_brightness_curve: Vec<crate::mapping::CurvePoint>,
    /// Opt in to Ambient Light Sensor brightness control (#85): only takes
    /// effect while the global `[als].mode` is `auto`. Default `false`.
    pub als_enabled: bool,
    /// Lux endpoint mapped to `als_min_brightness_percent`.
    pub als_dark_lux: f32,
    /// Lux endpoint mapped to `als_max_brightness_percent`; must exceed
    /// `als_dark_lux`.
    pub als_bright_lux: f32,
    /// Brightness percent floor at/below `als_dark_lux`.
    pub als_min_brightness_percent: u8,
    /// Brightness percent ceiling at/above `als_bright_lux`.
    pub als_max_brightness_percent: u8,
}

/// One user-added generic VCP feature (#67): a VCP `code` plus an optional
/// user label (`""` shows the hex code in the UI).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct GenericVcpFeatureConfig {
    pub code: u8,
    #[serde(default)]
    pub label: String,
}

/// Maximum length (in characters) of a generic VCP feature label (#67).
pub const MAX_GENERIC_VCP_LABEL_CHARS: usize = 64;

/// Maximum length (in characters) of a per-monitor user display-name override.
pub const MAX_MONITOR_DISPLAY_NAME_CHARS: usize = 128;

impl MonitorConfig {
    /// Display-name precedence: user rename > live DISPLAYCONFIG friendly
    /// name > saved `friendly_name` label > Monitor ID (EDID-derived).
    #[must_use]
    pub fn effective_display_name(&self, live_friendly_name: &str, monitor_id: &str) -> String {
        let renamed = self.display_name.trim();
        if !renamed.is_empty() {
            return renamed.to_owned();
        }
        let live = live_friendly_name.trim();
        if !live.is_empty() {
            return live.to_owned();
        }
        let saved = self.friendly_name.trim();
        if !saved.is_empty() {
            return saved.to_owned();
        }
        monitor_id.to_owned()
    }

    /// The final hardware-brightness output mapping (#68) for this Monitor:
    /// Calibration Offsets apply first (in the state machine), then this
    /// mapping, then backend normalization.
    #[must_use]
    pub fn hw_output_mapping(&self) -> crate::mapping::HwBrightnessMapping {
        crate::mapping::HwBrightnessMapping::new(
            self.hardware_brightness_range_low,
            self.hardware_brightness_range_high,
            self.hardware_brightness_curve.clone(),
        )
    }
}

impl Default for MonitorConfig {
    fn default() -> Self {
        Self {
            friendly_name: String::new(),
            sync_with_master: true,
            kelvin_offset: 0,
            brightness_offset: 0,
            backend_override: BackendOverride::Auto,
            custom_tint: CustomTintConfig::default(),
            hardware_rgb_gain: RgbGainPercent::NEUTRAL,
            display_name: String::new(),
            hidden: false,
            skip_auto_apply: false,
            excluded: false,
            block_ddcci: false,
            generic_vcp_features: Vec::new(),
            brightness_vcp: None,
            hardware_contrast_percent: None,
            hardware_brightness_range_low: 0,
            hardware_brightness_range_high: 100,
            hardware_brightness_curve: Vec::new(),
            als_enabled: false,
            als_dark_lux: crate::als::DEFAULT_ALS_DARK_LUX,
            als_bright_lux: crate::als::DEFAULT_ALS_BRIGHT_LUX,
            als_min_brightness_percent: crate::als::DEFAULT_ALS_MIN_BRIGHTNESS_PERCENT,
            als_max_brightness_percent: crate::als::DEFAULT_ALS_MAX_BRIGHTNESS_PERCENT,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProfileConfig {
    pub kelvin: u32,
    #[serde(default = "default_software_brightness")]
    pub software_brightness: u8,
    #[serde(default)]
    pub hardware_brightness: Option<u8>,
    #[serde(default)]
    pub tint_rgb: Option<[f32; 3]>,
    /// Optional Hardware RGB Gain percent triple applied on activation
    /// (absent = panel gains unchanged), mirroring `hardware_brightness`.
    #[serde(default)]
    pub hardware_rgb_gain: Option<RgbGainPercent>,
    /// Whether this profile appears in the tray Profiles submenu (default off).
    #[serde(default)]
    pub pinned_to_tray: bool,
}

fn default_software_brightness() -> u8 {
    100
}

/// Returns the canonical built-in preset name (see [`BUILTIN_PROFILE_NAMES`])
/// if `name` matches a built-in Preset Profile or its legacy alias (`color_accurate_neutral`).
#[must_use]
pub fn canonical_builtin_profile_name(name: &str) -> Option<&'static str> {
    let lower = name.trim().to_ascii_lowercase();
    match lower.as_str() {
        "warm" => Some("warm"),
        "reading" => Some("reading"),
        "darkroom" => Some("darkroom"),
        "movie" => Some("movie"),
        "neutral" | "color_accurate_neutral" => Some("neutral"),
        "ember" => Some("ember"),
        "candle" => Some("candle"),
        "warm_incandescent" => Some("warm_incandescent"),
        "incandescent" => Some("incandescent"),
        "halogen" => Some("halogen"),
        "fluorescent" => Some("fluorescent"),
        "sunlight" => Some("sunlight"),
        _ => None,
    }
}

/// Returns the default [`ProfileConfig`] for a built-in Preset Profile (or `None` for custom/unknown names).
#[must_use]
pub fn default_builtin_profile(name: &str) -> Option<ProfileConfig> {
    match canonical_builtin_profile_name(name)? {
        "warm" => Some(ProfileConfig {
            kelvin: 3200,
            software_brightness: 100,
            hardware_brightness: None,
            tint_rgb: None,
            hardware_rgb_gain: None,
            pinned_to_tray: false,
        }),
        "reading" => Some(ProfileConfig {
            kelvin: 4100,
            software_brightness: 90,
            hardware_brightness: Some(65),
            tint_rgb: None,
            hardware_rgb_gain: None,
            pinned_to_tray: false,
        }),
        "darkroom" => Some(ProfileConfig {
            kelvin: 1900,
            software_brightness: 60,
            hardware_brightness: Some(15),
            tint_rgb: Some([1.0, 0.12, 0.05]),
            hardware_rgb_gain: None,
            pinned_to_tray: false,
        }),
        "movie" => Some(ProfileConfig {
            kelvin: 5600,
            software_brightness: 100,
            hardware_brightness: Some(80),
            tint_rgb: None,
            hardware_rgb_gain: None,
            pinned_to_tray: false,
        }),
        "neutral" => Some(ProfileConfig {
            kelvin: 6500,
            software_brightness: 100,
            hardware_brightness: None,
            tint_rgb: None,
            hardware_rgb_gain: None,
            pinned_to_tray: false,
        }),
        // Lighting-type built-ins (#57): kelvin-only, software brightness
        // 100, with no hardware brightness, tint, or gain.
        "ember" => Some(kelvin_only_profile(1200)),
        "candle" => Some(kelvin_only_profile(1900)),
        "warm_incandescent" => Some(kelvin_only_profile(2300)),
        "incandescent" => Some(kelvin_only_profile(2700)),
        "halogen" => Some(kelvin_only_profile(3400)),
        "fluorescent" => Some(kelvin_only_profile(4200)),
        "sunlight" => Some(kelvin_only_profile(5500)),
        _ => None,
    }
}

/// Kelvin-only Preset Profile at full Software Brightness with no Hardware
/// Brightness, Custom Tint, or Hardware RGB Gain (lighting-type built-ins).
fn kelvin_only_profile(kelvin: u32) -> ProfileConfig {
    ProfileConfig {
        kelvin,
        software_brightness: 100,
        hardware_brightness: None,
        tint_rgb: None,
        hardware_rgb_gain: None,
        pinned_to_tray: false,
    }
}

/// Returns all canonical built-in Preset Profiles keyed by canonical lowercase name.
#[must_use]
pub fn default_builtin_profiles() -> BTreeMap<String, ProfileConfig> {
    BUILTIN_PROFILE_NAMES
        .iter()
        .filter_map(|&name| default_builtin_profile(name).map(|prof| (name.to_string(), prof)))
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HotkeysConfig {
    pub toggle_pause: String,
    pub temp_warmer: String,
    pub temp_cooler: String,
    pub brightness_up: String,
    pub brightness_down: String,
    /// Flyout show/hide toggle binding (`""` = unbound).
    pub toggle_window: String,
    /// Manual-offset reset binding (`""` = unbound).
    pub reset_offset: String,
    /// Quick Preset Profile cycle binding (`""` = unbound).
    pub quick_profile_cycle: String,
    /// Direct Preset Profile activation binding (`""` = unbound).
    pub activate_profile: String,
    /// Preset Profile activated by `activate_profile` (`""` = none; unknown
    /// names are a warned no-op at runtime, never a validation failure).
    pub activate_profile_name: String,
    /// Momentary all-displays power-off binding (`""` = unbound, #69).
    pub turn_off_displays: String,
    /// Grayscale mode toggle binding (`""` = unbound, #73).
    pub toggle_grayscale: String,
}

impl Default for HotkeysConfig {
    fn default() -> Self {
        Self {
            toggle_pause: "Ctrl+Alt+P".to_string(),
            temp_warmer: "Ctrl+Alt+Down".to_string(),
            temp_cooler: "Ctrl+Alt+Up".to_string(),
            brightness_up: "Ctrl+Alt+Right".to_string(),
            brightness_down: "Ctrl+Alt+Left".to_string(),
            toggle_window: String::new(),
            reset_offset: String::new(),
            quick_profile_cycle: String::new(),
            activate_profile: String::new(),
            activate_profile_name: String::new(),
            turn_off_displays: String::new(),
            toggle_grayscale: String::new(),
        }
    }
}

impl LumosConfig {
    /// Parses a TOML string and validates all fields.
    pub fn from_toml_str(contents: &str) -> Result<Self, ConfigError> {
        let cfg: Self = toml::from_str(contents)?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Serializes this configuration to a pretty TOML string after validating.
    ///
    /// Smart-lighting secrets (Hue `api_user_token`, webhook
    /// `bearer_secret`) are `serde(skip_serializing)` so JSON/IPC surfaces
    /// never carry them, but the local TOML file is their persistence
    /// home: they are re-injected into the serialized document below so a
    /// save/load round-trip keeps them. `Debug` output stays redacted.
    pub fn to_toml_string(&self) -> Result<String, ConfigError> {
        self.validate()?;
        let serialized = toml::to_string_pretty(self)?;
        inject_smart_lighting_secrets(&serialized, &self.smart_lighting)
    }

    /// Loads and validates configuration from disk.
    pub fn load_from_path(path: &Path) -> Result<Self, ConfigError> {
        let content = fs::read_to_string(path)?;
        Self::from_toml_str(&content)
    }

    /// Loads configuration if `path` exists, or returns `LumosConfig::default()` if not found.
    pub fn load_or_default(path: &Path) -> Result<Self, ConfigError> {
        match fs::read_to_string(path) {
            Ok(content) => Self::from_toml_str(&content),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(ConfigError::Io(err)),
        }
    }

    /// Validates, writes to a sibling temporary file, flushes with `sync_all`,
    /// and atomically replaces `path`.
    pub fn save_atomic(&self, path: &Path) -> Result<(), ConfigError> {
        let serialized = self.to_toml_string()?;

        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }

        let tmp_path = temp_sibling_path(path);
        let write_result = (|| -> Result<(), std::io::Error> {
            let mut file = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&tmp_path)?;
            file.write_all(serialized.as_bytes())?;
            file.sync_all()?;
            drop(file);
            fs::rename(&tmp_path, path)?;
            Ok(())
        })();

        if let Err(err) = write_result {
            let _ = fs::remove_file(&tmp_path);
            return Err(ConfigError::Io(err));
        }

        Ok(())
    }

    /// Resolves a profile by name from user-defined `[profiles]` first,
    /// falling back to built-in presets (see [`BUILTIN_PROFILE_NAMES`]).
    pub fn resolve_profile(&self, name: &str) -> Option<ProfileConfig> {
        if let Some(found) = self.profiles.get(name) {
            return Some(found.clone());
        }
        let trimmed = name.trim();
        if let Some((_, found)) = self
            .profiles
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(trimmed))
        {
            return Some(found.clone());
        }
        if let Some(canonical) = canonical_builtin_profile_name(trimmed) {
            if let Some((_, found)) = self
                .profiles
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(canonical))
            {
                return Some(found.clone());
            }
            return default_builtin_profile(canonical);
        }
        None
    }

    /// Ordered Preset Profile names for quick-profile cycling: canonical
    /// built-ins in [`BUILTIN_PROFILE_NAMES`] order, then custom profiles in
    /// `profiles` map (alphabetical) order, skipping canonical built-ins.
    #[must_use]
    pub fn profile_cycle_order(&self) -> Vec<String> {
        let mut order: Vec<String> = BUILTIN_PROFILE_NAMES
            .iter()
            .map(|n| (*n).to_string())
            .collect();
        for name in self.profiles.keys() {
            if canonical_builtin_profile_name(name).is_none() {
                order.push(name.clone());
            }
        }
        order
    }

    /// Next profile in [`Self::profile_cycle_order`] after `active`, wrapping
    /// to the first entry. `None`/unknown names (matched case-insensitively,
    /// canonicalizing built-ins) start at the first entry.
    #[must_use]
    pub fn next_profile_in_cycle(&self, active: Option<&str>) -> Option<String> {
        let order = self.profile_cycle_order();
        let first = order.first()?;
        let Some(active) = active else {
            return Some(first.clone());
        };
        let canonical_active = canonical_builtin_profile_name(active).map(ToOwned::to_owned);
        let pos = order.iter().position(|name| {
            name.eq_ignore_ascii_case(active.trim())
                || canonical_active.as_deref() == Some(name.as_str())
        });
        Some(match pos {
            Some(idx) => order[(idx + 1) % order.len()].clone(),
            None => first.clone(),
        })
    }

    /// Returns `true` when DDC/CI is blocked for `monitor_id` (#49).
    #[must_use]
    pub fn monitor_block_ddcci(&self, monitor_id: &str) -> bool {
        self.monitors.get(monitor_id).is_some_and(|m| m.block_ddcci)
    }

    /// Lists the stored profile names flagged `pinned_to_tray`, in config
    /// (BTreeMap) order. Built-in presets appear only once pinned via a
    /// stored `[profiles]` entry.
    #[must_use]
    pub fn pinned_profile_names(&self) -> Vec<String> {
        self.profiles
            .iter()
            .filter(|(_, profile)| profile.pinned_to_tray)
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// Returns `true` when `name` is a built-in preset whose persisted `[profiles]` entry
    /// differs from its canonical default.
    #[must_use]
    pub fn is_builtin_profile_overridden(&self, name: &str) -> bool {
        let Some(canonical) = canonical_builtin_profile_name(name) else {
            return false;
        };
        let Some(default_prof) = default_builtin_profile(canonical) else {
            return false;
        };
        self.profiles.iter().any(|(k, p)| {
            canonical_builtin_profile_name(k) == Some(canonical) && p != &default_prof
        })
    }

    /// Lists all executable names in `self.app_rules` bound to `profile_name`.
    #[must_use]
    pub fn referencing_apps_for_profile(&self, profile_name: &str) -> Vec<String> {
        let target_builtin = canonical_builtin_profile_name(profile_name);
        self.app_rules
            .iter()
            .filter(|rule| {
                rule.action == AppRuleAction::Profile
                    && rule.profile_name.as_deref().is_some_and(|bound| {
                        if let Some(canon) = target_builtin {
                            canonical_builtin_profile_name(bound) == Some(canon)
                        } else {
                            bound.trim().eq_ignore_ascii_case(profile_name.trim())
                        }
                    })
            })
            .map(|rule| rule.process_name.clone())
            .collect()
    }

    /// Validates invariants across all config sections.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.schema_version == 0 || self.schema_version > CURRENT_SCHEMA_VERSION {
            return Err(ConfigError::UnsupportedSchemaVersion {
                found: self.schema_version,
                supported: CURRENT_SCHEMA_VERSION,
            });
        }

        validate_kelvin("schedule.day_kelvin", self.schedule.day_kelvin)?;
        validate_kelvin("schedule.night_kelvin", self.schedule.night_kelvin)?;

        if let Some(bounds) = self.general.dashboard_bounds {
            let coord_ok = (-MAX_DASHBOARD_WINDOW_COORD..=MAX_DASHBOARD_WINDOW_COORD)
                .contains(&bounds.x)
                && (-MAX_DASHBOARD_WINDOW_COORD..=MAX_DASHBOARD_WINDOW_COORD).contains(&bounds.y);
            let width_ok = (MIN_DASHBOARD_WINDOW_WIDTH..=MAX_DASHBOARD_WINDOW_DIMENSION)
                .contains(&bounds.width);
            let height_ok = (MIN_DASHBOARD_WINDOW_HEIGHT..=MAX_DASHBOARD_WINDOW_DIMENSION)
                .contains(&bounds.height);
            if !coord_ok || !width_ok || !height_ok {
                return Err(ConfigError::Validation(format!(
                    "general.dashboard_bounds ({bounds:?}) must have width within \
                     {MIN_DASHBOARD_WINDOW_WIDTH}..={MAX_DASHBOARD_WINDOW_DIMENSION}, \
                     height within {MIN_DASHBOARD_WINDOW_HEIGHT}..={MAX_DASHBOARD_WINDOW_DIMENSION}, \
                     and origin within ±{MAX_DASHBOARD_WINDOW_COORD}"
                )));
            }
        }

        if self.schedule.day_brightness > 100 || self.schedule.night_brightness > 100 {
            return Err(ConfigError::Validation(
                "schedule brightness values must be between 0 and 100".to_string(),
            ));
        }

        if self.schedule.transition_minutes > 180 {
            return Err(ConfigError::Validation(format!(
                "schedule.transition_minutes ({}) must be <= 180",
                self.schedule.transition_minutes
            )));
        }

        // transition_seconds is a u32, so >= 0 by construction; the
        // evaluator caps the effective duration at 24h.
        if !self.schedule.transition_offset.is_finite()
            || !(0.0..=1.0).contains(&self.schedule.transition_offset)
        {
            return Err(ConfigError::Validation(format!(
                "schedule.transition_offset ({}) must be finite and within 0.0..=1.0",
                self.schedule.transition_offset
            )));
        }

        if !(-MAX_MINUTE_OFFSET..=MAX_MINUTE_OFFSET).contains(&self.schedule.minute_offset) {
            return Err(ConfigError::Validation(format!(
                "schedule.minute_offset ({}) must be within -{MAX_MINUTE_OFFSET}..={MAX_MINUTE_OFFSET}",
                self.schedule.minute_offset
            )));
        }

        if let Some(lat) = self.schedule.latitude
            && (!lat.is_finite() || !(-90.0..=90.0).contains(&lat))
        {
            return Err(ConfigError::Validation(format!(
                "schedule.latitude ({lat}) must be finite and within [-90, 90]"
            )));
        }

        if let Some(lon) = self.schedule.longitude
            && (!lon.is_finite() || !(-180.0..=180.0).contains(&lon))
        {
            return Err(ConfigError::Validation(format!(
                "schedule.longitude ({lon}) must be finite and within [-180, 180]"
            )));
        }

        if self.schedule.mode == ScheduleMode::Solar
            && (self.schedule.latitude.is_some() ^ self.schedule.longitude.is_some())
        {
            return Err(ConfigError::Validation(
                "schedule.latitude and schedule.longitude must both be set in solar mode"
                    .to_string(),
            ));
        }

        self.schedule.parsed_manual_sunrise()?;
        self.schedule.parsed_manual_sunset()?;
        self.schedule.parsed_wake_time()?;

        if !self.schedule.sleep_hours.is_finite()
            || !(MIN_SLEEP_HOURS..=MAX_SLEEP_HOURS).contains(&self.schedule.sleep_hours)
        {
            return Err(ConfigError::Validation(format!(
                "schedule.sleep_hours ({}) must be finite and within {MIN_SLEEP_HOURS}..={MAX_SLEEP_HOURS}",
                self.schedule.sleep_hours
            )));
        }

        if let Some(bedtime_kelvin) = self.schedule.bedtime_kelvin {
            validate_kelvin("schedule.bedtime_kelvin", bedtime_kelvin)?;
        }

        if !(crate::als::MIN_SMOOTHING_SECS..=crate::als::MAX_SMOOTHING_SECS)
            .contains(&self.als.smoothing_secs)
        {
            return Err(ConfigError::Validation(format!(
                "als.smoothing_secs ({}) must be within {}..={}",
                self.als.smoothing_secs,
                crate::als::MIN_SMOOTHING_SECS,
                crate::als::MAX_SMOOTHING_SECS
            )));
        }

        if !(crate::als::MIN_STALE_SECS..=crate::als::MAX_STALE_SECS).contains(&self.als.stale_secs)
        {
            return Err(ConfigError::Validation(format!(
                "als.stale_secs ({}) must be within {}..={}",
                self.als.stale_secs,
                crate::als::MIN_STALE_SECS,
                crate::als::MAX_STALE_SECS
            )));
        }

        if self.automation.idle_dim_software_percent > 100 {
            return Err(ConfigError::Validation(
                "automation.idle_dim_software_percent must be <= 100".to_string(),
            ));
        }

        if self.ddcci.eeprom_min_delta_percent > 100 {
            return Err(ConfigError::Validation(
                "ddcci.eeprom_min_delta_percent must be <= 100".to_string(),
            ));
        }

        for rule in &self.app_rules {
            if rule.process_name.trim().is_empty() {
                return Err(ConfigError::Validation(
                    "app_rules.process_name cannot be empty".to_string(),
                ));
            }
            if rule.action == AppRuleAction::Profile {
                let profile = rule.profile_name.as_deref().unwrap_or("").trim();
                if profile.is_empty() {
                    return Err(ConfigError::Validation(format!(
                        "app rule for '{}' with action 'profile' requires non-empty profile_name",
                        rule.process_name
                    )));
                }
                if self.resolve_profile(profile).is_none() {
                    return Err(ConfigError::Validation(format!(
                        "app rule for '{}' references unknown profile '{profile}'",
                        rule.process_name
                    )));
                }
            }
        }

        for (id, mon) in &self.monitors {
            if id.trim().is_empty() {
                return Err(ConfigError::Validation(
                    "monitor key in [monitors] cannot be empty".to_string(),
                ));
            }
            if !(MIN_KELVIN_OFFSET..=MAX_KELVIN_OFFSET).contains(&mon.kelvin_offset) {
                return Err(ConfigError::Validation(format!(
                    "monitors.{id}.kelvin_offset ({}) must be within {MIN_KELVIN_OFFSET}..={MAX_KELVIN_OFFSET}",
                    mon.kelvin_offset
                )));
            }
            if !(MIN_BRIGHTNESS_OFFSET..=MAX_BRIGHTNESS_OFFSET).contains(&mon.brightness_offset) {
                return Err(ConfigError::Validation(format!(
                    "monitors.{id}.brightness_offset ({}) must be within {MIN_BRIGHTNESS_OFFSET}..={MAX_BRIGHTNESS_OFFSET}",
                    mon.brightness_offset
                )));
            }
            validate_rgb_array(
                &format!("monitors.{id}.custom_tint"),
                [mon.custom_tint.r, mon.custom_tint.g, mon.custom_tint.b],
            )?;
            validate_rgb_gain_percent(
                &format!("monitors.{id}.hardware_rgb_gain"),
                mon.hardware_rgb_gain,
            )?;
            if let Some(contrast) = mon.hardware_contrast_percent
                && contrast > 100
            {
                return Err(ConfigError::Validation(format!(
                    "monitors.{id}.hardware_contrast_percent ({contrast}) must be <= 100"
                )));
            }
            if mon.display_name.chars().count() > MAX_MONITOR_DISPLAY_NAME_CHARS
                || mon.display_name.chars().any(|c| c.is_control())
            {
                return Err(ConfigError::Validation(format!(
                    "monitors.{id}.display_name must be at most {MAX_MONITOR_DISPLAY_NAME_CHARS} characters with no control characters"
                )));
            }
            validate_generic_vcp_features(id, &mon.generic_vcp_features)?;
            if let Some(code) = mon.brightness_vcp
                && !(1..=0xFF).contains(&code)
            {
                return Err(ConfigError::Validation(format!(
                    "monitors.{id}.brightness_vcp (0x{code:X}) must be a valid VCP code in 0x01..=0xFF"
                )));
            }
            if let Err(detail) = mon.hw_output_mapping().validate() {
                return Err(ConfigError::Validation(format!(
                    "monitors.{id}.hardware_brightness_mapping: {detail}"
                )));
            }
            if !mon.als_dark_lux.is_finite() || !mon.als_bright_lux.is_finite() {
                return Err(ConfigError::Validation(format!(
                    "monitors.{id} ALS lux endpoints must be finite"
                )));
            }
            if mon.als_dark_lux <= 0.0 {
                return Err(ConfigError::Validation(format!(
                    "monitors.{id}.als_dark_lux ({}) must be > 0",
                    mon.als_dark_lux
                )));
            }
            if mon.als_bright_lux <= mon.als_dark_lux {
                return Err(ConfigError::Validation(format!(
                    "monitors.{id}.als_bright_lux ({}) must exceed als_dark_lux ({})",
                    mon.als_bright_lux, mon.als_dark_lux
                )));
            }
            if mon.als_min_brightness_percent > mon.als_max_brightness_percent
                || mon.als_max_brightness_percent > 100
            {
                return Err(ConfigError::Validation(format!(
                    "monitors.{id} ALS brightness percent bounds must satisfy min <= max <= 100"
                )));
            }
        }

        self.smart_lighting.validate()?;

        for (name, profile) in &self.profiles {
            if name.trim().is_empty() {
                return Err(ConfigError::Validation(
                    "profile key in [profiles] cannot be empty".to_string(),
                ));
            }
            validate_kelvin(&format!("profiles.{name}.kelvin"), profile.kelvin)?;
            if !(10..=100).contains(&profile.software_brightness) {
                return Err(ConfigError::Validation(format!(
                    "profiles.{name}.software_brightness ({}) must be in 10..=100",
                    profile.software_brightness
                )));
            }
            if let Some(hw) = profile.hardware_brightness
                && hw > 100
            {
                return Err(ConfigError::Validation(format!(
                    "profiles.{name}.hardware_brightness ({hw}) must be <= 100"
                )));
            }
            if let Some(rgb) = profile.tint_rgb {
                validate_rgb_array(&format!("profiles.{name}.tint_rgb"), rgb)?;
            }
            if let Some(gain) = profile.hardware_rgb_gain {
                validate_rgb_gain_percent(&format!("profiles.{name}.hardware_rgb_gain"), gain)?;
            }
        }

        Ok(())
    }
}

fn validate_generic_vcp_features(
    monitor_id: &str,
    features: &[GenericVcpFeatureConfig],
) -> Result<(), ConfigError> {
    let mut seen: Vec<u8> = Vec::with_capacity(features.len());
    for feature in features {
        if crate::color_backend::is_generic_vcp_denied(feature.code) {
            return Err(ConfigError::Validation(format!(
                "monitors.{monitor_id}.generic_vcp_features code 0x{:02X} has a dedicated surface and cannot be a generic feature",
                feature.code
            )));
        }
        if seen.contains(&feature.code) {
            return Err(ConfigError::Validation(format!(
                "monitors.{monitor_id}.generic_vcp_features contains duplicate code 0x{:02X}",
                feature.code
            )));
        }
        seen.push(feature.code);
        if feature.label.chars().count() > MAX_GENERIC_VCP_LABEL_CHARS
            || feature.label.chars().any(|c| c.is_control())
        {
            return Err(ConfigError::Validation(format!(
                "monitors.{monitor_id}.generic_vcp_features label for 0x{:02X} must be at most {MAX_GENERIC_VCP_LABEL_CHARS} characters with no control characters",
                feature.code
            )));
        }
    }
    Ok(())
}

fn validate_kelvin(field: &str, kelvin: u32) -> Result<(), ConfigError> {
    if !(1000..=10_000).contains(&kelvin) {
        return Err(ConfigError::Validation(format!(
            "{field} ({kelvin}K) must be within 1000..=10000"
        )));
    }
    Ok(())
}

fn validate_rgb_gain_percent(field: &str, gain: RgbGainPercent) -> Result<(), ConfigError> {
    for (idx, val) in gain.0.iter().enumerate() {
        if *val > 100 {
            return Err(ConfigError::Validation(format!(
                "{field}[{idx}] ({val}) must be <= 100"
            )));
        }
    }
    Ok(())
}

fn validate_rgb_array(field: &str, rgb: [f32; 3]) -> Result<(), ConfigError> {
    for (idx, val) in rgb.iter().enumerate() {
        if !val.is_finite() || !(0.0..=1.0).contains(val) {
            return Err(ConfigError::Validation(format!(
                "{field}[{idx}] ({val}) must be finite and within [0.0, 1.0]"
            )));
        }
    }
    Ok(())
}

/// Re-injects smart-lighting secrets into the serialized TOML document.
///
/// `api_user_token`/`bearer_secret` are `serde(skip_serializing)` so JSON
/// and IPC surfaces never carry them; the local TOML file is their only
/// persistence home. This walks `[smart_lighting.targets.<key>]` tables
/// and writes the secret fields back so `save_atomic` + `load_from_path`
/// round-trip them. No-ops when there are no targets.
fn inject_smart_lighting_secrets(
    serialized: &str,
    smart_lighting: &crate::smart_lighting::SmartLightingConfig,
) -> Result<String, ConfigError> {
    use crate::smart_lighting::SmartTargetConfig;

    if smart_lighting.targets.is_empty() {
        return Ok(serialized.to_string());
    }
    let mut doc = serialized.parse::<toml_edit::DocumentMut>()?;
    let Some(targets_item) = doc
        .get_mut("smart_lighting")
        .and_then(|sl| sl.as_table_like_mut())
        .and_then(|sl| sl.get_mut("targets"))
    else {
        // Should not happen: `to_toml_string` always emits the section.
        return Ok(doc.to_string());
    };
    let Some(targets) = targets_item.as_table_like_mut() else {
        return Ok(doc.to_string());
    };
    for (key, target) in &smart_lighting.targets {
        let Some(table) = targets.get_mut(key).and_then(|t| t.as_table_like_mut()) else {
            continue;
        };
        match target {
            SmartTargetConfig::Hue(t) if !t.api_user_token.is_empty() => {
                table
                    .entry("api_user_token")
                    .or_insert_with(|| toml_edit::value(t.api_user_token.as_str()));
            }
            SmartTargetConfig::Webhook(t) if !t.bearer_secret.is_empty() => {
                table
                    .entry("bearer_secret")
                    .or_insert_with(|| toml_edit::value(t.bearer_secret.as_str()));
            }
            _ => {}
        }
    }
    Ok(doc.to_string())
}

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_sibling_path(target: &Path) -> PathBuf {
    let pid = std::process::id();
    let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config.toml");
    let tmp_name = format!("{file_name}.tmp.{pid}.{seq}");
    match target.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_test_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let pid = std::process::id();
        let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("lumos_config_test_{tag}_{pid}_{nanos}_{seq}"));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn parses_spec_example_toml_verbatim() {
        let spec_toml = r#"
schema_version = 1

[general]
autostart = true
start_minimized = true
restore_gamma_on_exit = true
gamma_watchdog_interval_secs = 5
extended_gamma_acknowledged = false

[schedule]
mode = "solar"
latitude = 14.2783
longitude = 121.4150
manual_sunrise = "06:30"
manual_sunset = "18:00"
transition_minutes = 45
day_kelvin = 6500
night_kelvin = 3200
day_brightness = 80
night_brightness = 35
schedule_hardware_brightness = true

[ddcci]
enabled = true
eeprom_min_delta_percent = 2
eeprom_min_interval_secs = 60
slider_debounce_ms = 250
max_retries = 3

[automation]
pause_on_fullscreen = true
fullscreen_ignore_list = ["explorer.exe", "SearchHost.exe"]
transition_on_pause_ms = 1200

[[app_rules]]
process_name = "Photoshop.exe"
action = "pause"

[[app_rules]]
process_name = "Code.exe"
action = "profile"
profile_name = "focus_warm"

[monitors."DEL_41A2_SN12345"]
friendly_name = "Dell U2723QE"
sync_with_master = true
kelvin_offset = 200
brightness_offset = 0
backend_override = "auto"
custom_tint = { enabled = false, r = 1.0, g = 0.95, b = 0.85 }

[profiles.darkroom]
kelvin = 1900
software_brightness = 60
hardware_brightness = 15
tint_rgb = [1.0, 0.12, 0.05]

[profiles.focus_warm]
kelvin = 3600
software_brightness = 85

[hotkeys]
toggle_pause = "Ctrl+Alt+P"
temp_warmer = "Ctrl+Alt+Down"
temp_cooler = "Ctrl+Alt+Up"
brightness_up = "Ctrl+Alt+Right"
brightness_down = "Ctrl+Alt+Left"
"#;

        let cfg = LumosConfig::from_toml_str(spec_toml).expect("SPEC TOML must parse");
        assert_eq!(cfg.schema_version, 1);
        assert_eq!(cfg.schedule.mode, ScheduleMode::Solar);
        assert!((cfg.schedule.latitude.unwrap() - 14.2783).abs() < 1e-12);
        assert_eq!(cfg.app_rules.len(), 2);
        assert_eq!(cfg.monitors["DEL_41A2_SN12345"].kelvin_offset, 200);
        assert_eq!(cfg.profiles["darkroom"].kelvin, 1900);
        // Additive #77 fields default on legacy TOML: idle dim off
        // (5 min / 30%), RDP auto-disable on.
        assert!(cfg.general.disable_in_rdp);
        assert!(!cfg.automation.idle_dim_enabled);
        assert_eq!(cfg.automation.idle_dim_timeout_minutes, 5);
        assert_eq!(cfg.automation.idle_dim_software_percent, 30);
    }

    #[test]
    fn osd_style_defaults_to_toast_for_default_and_legacy_toml() {
        assert_eq!(LumosConfig::default().general.osd_style, OsdStyle::Toast);
        let legacy =
            LumosConfig::from_toml_str("schema_version = 1\n[general]\nautostart = true\n")
                .expect("legacy toml parses");
        assert_eq!(legacy.general.osd_style, OsdStyle::Toast);
        assert!(legacy.validate().is_ok());
    }

    #[test]
    fn osd_style_parses_each_variant_and_rejects_unknown_values() {
        for (raw, expected) in [("toast", OsdStyle::Toast), ("slider", OsdStyle::Slider)] {
            let toml = format!("schema_version = 1\n[general]\nosd_style = \"{raw}\"\n");
            let cfg = LumosConfig::from_toml_str(&toml).expect("variant toml parses");
            assert_eq!(cfg.general.osd_style, expected);
            assert!(cfg.validate().is_ok());
        }
        let bad = "schema_version = 1\n[general]\nosd_style = \"bogus\"\n";
        assert!(LumosConfig::from_toml_str(bad).is_err());
    }

    #[test]
    fn turn_off_signal_defaults_to_software_only_for_default_and_legacy_toml() {
        assert_eq!(
            LumosConfig::default().general.turn_off_displays_signal,
            TurnOffDisplaysSignal::Software
        );
        let legacy =
            LumosConfig::from_toml_str("schema_version = 1\n[general]\nautostart = true\n")
                .expect("legacy toml parses");
        assert_eq!(
            legacy.general.turn_off_displays_signal,
            TurnOffDisplaysSignal::Software
        );
    }

    #[test]
    fn coupling_and_dim_on_pause_default_off_for_default_and_legacy_toml() {
        let default = LumosConfig::default();
        assert!(!default.schedule.couple_warmth_to_backlight);
        assert!(!default.general.dim_on_pause);

        // Legacy TOML without the #74 fields parses (and validates) with
        // both behaviours off.
        let legacy = LumosConfig::from_toml_str("schema_version = 1\n")
            .expect("legacy toml parses and validates");
        assert!(!legacy.schedule.couple_warmth_to_backlight);
        assert!(!legacy.general.dim_on_pause);
    }

    #[test]
    fn coupling_and_dim_on_pause_parse_when_set_in_toml() {
        let toml = "schema_version = 1\n[general]\ndim_on_pause = true\n[schedule]\ncouple_warmth_to_backlight = true\n";
        let cfg = LumosConfig::from_toml_str(toml).expect("toml parses and validates");
        assert!(cfg.schedule.couple_warmth_to_backlight);
        assert!(cfg.general.dim_on_pause);
    }

    #[test]
    fn turn_off_signal_parses_each_variant_and_rejects_unknown_values() {
        for (raw, expected) in [
            ("software", TurnOffDisplaysSignal::Software),
            ("ddc", TurnOffDisplaysSignal::Ddc),
            ("both", TurnOffDisplaysSignal::Both),
        ] {
            let toml =
                format!("schema_version = 1\n[general]\nturn_off_displays_signal = \"{raw}\"\n");
            let cfg = LumosConfig::from_toml_str(&toml).expect("variant toml parses");
            assert_eq!(cfg.general.turn_off_displays_signal, expected);
        }
        let bad = "schema_version = 1\n[general]\nturn_off_displays_signal = \"bogus\"\n";
        assert!(LumosConfig::from_toml_str(bad).is_err());
    }

    fn turn_off_fact(
        id: &str,
        block: bool,
        ddcci: bool,
        power_capable: bool,
    ) -> TurnOffMonitorFacts {
        TurnOffMonitorFacts {
            monitor_id: id.to_owned(),
            block_ddcci: block,
            supports_ddcci: ddcci,
            ddc_power_capable: power_capable,
        }
    }

    #[test]
    fn turn_off_intent_software_only_never_sends_ddc() {
        let intent = build_turn_off_intent(
            TurnOffDisplaysSignal::Software,
            &[turn_off_fact("M1", false, true, true)],
        );
        assert!(intent.send_software_signal);
        assert_eq!(intent.monitors.len(), 1);
        assert!(intent.monitors[0].send_software_signal);
        assert!(!intent.monitors[0].send_ddc_power_off);
    }

    #[test]
    fn turn_off_intent_ddc_only_never_leaks_software_and_attempts_regardless_of_cached_caps() {
        let intent = build_turn_off_intent(
            TurnOffDisplaysSignal::Ddc,
            &[
                turn_off_fact("CAPABLE", false, true, true),
                turn_off_fact("INCAPABLE", false, true, false),
                turn_off_fact("WMI_ONLY", false, false, true),
                turn_off_fact("BLOCKED", true, true, true),
            ],
        );
        // Ddc-only never fires the software broadcast, even for monitors
        // the cached facts call incapable: they simply do not power off.
        assert!(!intent.send_software_signal);
        for mon in &intent.monitors {
            assert!(
                !mon.send_software_signal,
                "{} must get no software signal",
                mon.monitor_id
            );
        }
        // Non-blocked monitors get a DDC attempt regardless of the cached
        // supports/power-capable flags; the worker's fresh caps re-check
        // decides and writes nothing when truly absent.
        assert!(intent.monitors[0].send_ddc_power_off);
        assert!(intent.monitors[1].send_ddc_power_off);
        assert!(intent.monitors[2].send_ddc_power_off);
        // Blocked monitors never get a DDC attempt.
        assert!(!intent.monitors[3].send_ddc_power_off);
    }

    #[test]
    fn turn_off_intent_block_ddc_monitors_get_software_signal_only_in_both_mode() {
        let intent = build_turn_off_intent(
            TurnOffDisplaysSignal::Both,
            &[turn_off_fact("BLOCKED", true, true, true)],
        );
        assert!(intent.send_software_signal, "blocked falls back");
        assert!(!intent.monitors[0].send_ddc_power_off);
        assert!(intent.monitors[0].send_software_signal);
        // Ddc-only + blocked: no attempt, no software leak.
        let ddc_blocked = build_turn_off_intent(
            TurnOffDisplaysSignal::Ddc,
            &[turn_off_fact("BLOCKED", true, true, true)],
        );
        assert!(!ddc_blocked.send_software_signal);
        assert!(!ddc_blocked.monitors[0].send_ddc_power_off);
        assert!(!ddc_blocked.monitors[0].send_software_signal);
        let both = build_turn_off_intent(
            TurnOffDisplaysSignal::Both,
            &[turn_off_fact("FREE", false, true, true)],
        );
        assert!(both.send_software_signal);
        assert!(both.monitors[0].send_software_signal);
        assert!(both.monitors[0].send_ddc_power_off);
        let empty = build_turn_off_intent(TurnOffDisplaysSignal::Both, &[]);
        assert!(!empty.send_software_signal);
        assert!(empty.monitors.is_empty());
    }

    #[test]
    fn rejects_unsupported_schema_version_and_bad_values() {
        let future = "schema_version = 99\n";
        let err = LumosConfig::from_toml_str(future).unwrap_err();
        assert!(matches!(err, ConfigError::UnsupportedSchemaVersion { .. }));

        let bad_time = r#"
schema_version = 1
[schedule]
manual_sunrise = "25:99"
"#;
        let bad_time_res = LumosConfig::from_toml_str(bad_time);
        assert!(matches!(bad_time_res, Err(ConfigError::Validation(_))));

        let bad_lat = r#"
schema_version = 1
[schedule]
latitude = 95.0
"#;
        let bad_lat_res = LumosConfig::from_toml_str(bad_lat);
        assert!(matches!(bad_lat_res, Err(ConfigError::Validation(_))));
    }

    #[test]
    fn transition_shaping_defaults_resolution_and_validation() {
        // Legacy TOML (no new keys) loads with defaults that reproduce
        // pre-change evaluation: minutes fallback, centred, no shift.
        let legacy =
            LumosConfig::from_toml_str("schema_version = 1\n[schedule]\ntransition_minutes = 45\n")
                .expect("legacy toml");
        assert_eq!(legacy.schema_version, CURRENT_SCHEMA_VERSION);
        assert_eq!(legacy.schedule.transition_seconds, None);
        assert_eq!(legacy.schedule.transition_offset, 0.5);
        assert_eq!(legacy.schedule.minute_offset, 0);
        assert_eq!(legacy.schedule.resolved_transition_seconds(), 45 * 60);
        assert!(legacy.validate().is_ok());

        let mut cfg = LumosConfig::default();
        cfg.schedule.transition_seconds = Some(20);
        assert_eq!(cfg.schedule.resolved_transition_seconds(), 20);
        cfg.schedule.transition_seconds = Some(0);
        assert_eq!(cfg.schedule.resolved_transition_seconds(), 0);
        cfg.schedule.transition_seconds = None;
        // Dashboard minutes display: the resolved duration rounded to
        // whole minutes (seconds win when present; harmless otherwise).
        cfg.schedule.transition_minutes = 45;
        assert_eq!(cfg.schedule.resolved_transition_minutes(), 45);
        for (seconds, minutes) in [(0, 0), (20, 0), (89, 1), (90, 2), (120, 2), (2700, 45)] {
            cfg.schedule.transition_seconds = Some(seconds);
            assert_eq!(
                cfg.schedule.resolved_transition_minutes(),
                minutes,
                "seconds {seconds}"
            );
        }
        cfg.schedule.transition_seconds = None;

        for bad_offset in [-0.1, 1.1, f64::NAN, f64::INFINITY] {
            cfg.schedule.transition_offset = bad_offset;
            assert!(
                matches!(cfg.validate(), Err(ConfigError::Validation(_))),
                "offset {bad_offset} must reject"
            );
        }
        for ok_offset in [0.0, 0.5, 1.0] {
            cfg.schedule.transition_offset = ok_offset;
            assert!(cfg.validate().is_ok(), "offset {ok_offset} must accept");
        }
        assert_eq!(cfg.schedule.resolved_transition_offset(), 1.0);
        cfg.schedule.transition_offset = f64::NAN;
        assert_eq!(cfg.schedule.resolved_transition_offset(), 0.5);
        cfg.schedule.transition_offset = 0.5;

        cfg.schedule.minute_offset = 181;
        assert!(matches!(cfg.validate(), Err(ConfigError::Validation(_))));
        cfg.schedule.minute_offset = -181;
        assert!(matches!(cfg.validate(), Err(ConfigError::Validation(_))));
        for ok_minutes in [-180, 0, 180] {
            cfg.schedule.minute_offset = ok_minutes;
            assert!(
                cfg.validate().is_ok(),
                "minute_offset {ok_minutes} must accept"
            );
        }
    }

    #[test]
    fn legacy_monitor_toml_without_identity_fields_loads_with_safe_defaults() {
        let toml = r#"
schema_version = 1
[monitors."MON_1"]
friendly_name = "Desk"
"#;
        let cfg = LumosConfig::from_toml_str(toml).expect("legacy monitor TOML must parse");
        let mon = &cfg.monitors["MON_1"];
        assert_eq!(mon.display_name, "");
        assert!(!mon.hidden);
        assert!(!mon.skip_auto_apply);
        assert!(!mon.excluded);
        assert!(!mon.block_ddcci);
    }

    #[test]
    fn monitor_display_name_validation_rejects_overlong_and_control_chars() {
        let mut cfg = LumosConfig::default();
        cfg.monitors.insert(
            "MON_1".to_owned(),
            MonitorConfig {
                display_name: "a".repeat(129),
                ..MonitorConfig::default()
            },
        );
        assert!(matches!(cfg.validate(), Err(ConfigError::Validation(_))));

        cfg.monitors
            .get_mut("MON_1")
            .expect("inserted")
            .display_name = "bad\nname".to_owned();
        assert!(matches!(cfg.validate(), Err(ConfigError::Validation(_))));
    }

    #[test]
    fn generic_vcp_and_brightness_vcp_config_fields_are_additive_and_validated() {
        // Legacy TOML without the #67 fields parses with safe defaults.
        let legacy = r#"
schema_version = 1
[monitors."MON_1"]
friendly_name = "Desk"
"#;
        let cfg = LumosConfig::from_toml_str(legacy).expect("legacy TOML must parse");
        let mon = &cfg.monitors["MON_1"];
        assert!(mon.generic_vcp_features.is_empty());
        assert_eq!(mon.brightness_vcp, None);
        assert_eq!(cfg.schema_version, CURRENT_SCHEMA_VERSION);

        let feature = |code: u8, label: &str| GenericVcpFeatureConfig {
            code,
            label: label.to_owned(),
        };
        let mut cfg = LumosConfig::default();
        cfg.monitors.insert(
            "MON_1".to_owned(),
            MonitorConfig {
                generic_vcp_features: vec![feature(0x62, "Volume")],
                brightness_vcp: Some(0x12),
                ..MonitorConfig::default()
            },
        );
        cfg.validate().expect("valid generic + remap fields");

        // Denylisted (dedicated-surface) codes are rejected.
        for denied in crate::color_backend::GENERIC_VCP_DENYLIST {
            cfg.monitors
                .get_mut("MON_1")
                .expect("inserted")
                .generic_vcp_features = vec![feature(denied, "")];
            assert!(
                matches!(cfg.validate(), Err(ConfigError::Validation(_))),
                "denylisted {denied:#04X} must fail validation"
            );
        }
        // Duplicates rejected.
        cfg.monitors
            .get_mut("MON_1")
            .expect("inserted")
            .generic_vcp_features = vec![feature(0x62, "a"), feature(0x62, "b")];
        assert!(matches!(cfg.validate(), Err(ConfigError::Validation(_))));
        // Overlong / control-char labels rejected.
        cfg.monitors
            .get_mut("MON_1")
            .expect("inserted")
            .generic_vcp_features =
            vec![feature(0x62, &"x".repeat(MAX_GENERIC_VCP_LABEL_CHARS + 1))];
        assert!(matches!(cfg.validate(), Err(ConfigError::Validation(_))));
        cfg.monitors
            .get_mut("MON_1")
            .expect("inserted")
            .generic_vcp_features = vec![feature(0x62, "bad\tlabel")];
        assert!(matches!(cfg.validate(), Err(ConfigError::Validation(_))));
        // Brightness override must be a valid VCP code.
        cfg.monitors
            .get_mut("MON_1")
            .expect("inserted")
            .generic_vcp_features
            .clear();
        for invalid in [0u16, 0x100, 0xFFFF] {
            cfg.monitors
                .get_mut("MON_1")
                .expect("inserted")
                .brightness_vcp = Some(invalid);
            assert!(matches!(cfg.validate(), Err(ConfigError::Validation(_))));
        }
        cfg.monitors
            .get_mut("MON_1")
            .expect("inserted")
            .brightness_vcp = Some(0xFF);
        cfg.validate().expect("0xFF override is valid");
    }

    #[test]
    fn monitor_contrast_percent_defaults_none_validates_range_and_is_additive() {
        assert_eq!(MonitorConfig::default().hardware_contrast_percent, None);
        // Additive: persisted entries without the field deserialize to None.
        let legacy: MonitorConfig = serde_json::from_str("{}").expect("legacy entry");
        assert_eq!(legacy.hardware_contrast_percent, None);

        let mut cfg = LumosConfig::default();
        cfg.monitors.insert(
            "MON_1".to_owned(),
            MonitorConfig {
                hardware_contrast_percent: Some(101),
                ..MonitorConfig::default()
            },
        );
        let err = cfg.validate().unwrap_err();
        assert!(
            err.to_string().contains("hardware_contrast_percent"),
            "unexpected validation error: {err}"
        );
        cfg.monitors
            .get_mut("MON_1")
            .expect("inserted")
            .hardware_contrast_percent = Some(100);
        assert!(cfg.validate().is_ok());
        cfg.monitors
            .get_mut("MON_1")
            .expect("inserted")
            .hardware_contrast_percent = Some(0);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn effective_display_name_precedence_is_rename_then_friendly_then_id() {
        let renamed = MonitorConfig {
            display_name: "  Desk Left  ".to_owned(),
            friendly_name: "Saved Label".to_owned(),
            ..MonitorConfig::default()
        };
        assert_eq!(
            renamed.effective_display_name("Live Friendly", "MON_1"),
            "Desk Left"
        );

        let unnamed = MonitorConfig {
            friendly_name: "Saved Label".to_owned(),
            ..MonitorConfig::default()
        };
        assert_eq!(
            unnamed.effective_display_name("Live Friendly", "MON_1"),
            "Live Friendly"
        );
        assert_eq!(unnamed.effective_display_name("  ", "MON_1"), "Saved Label");

        let bare = MonitorConfig::default();
        assert_eq!(bare.effective_display_name("", "MON_1"), "MON_1");
    }

    #[test]
    fn monitor_hw_mapping_fields_default_to_identity_and_validate() {
        use crate::mapping::CurvePoint;

        let mut cfg = LumosConfig::default();
        cfg.monitors.insert(
            "MON_1".to_owned(),
            MonitorConfig {
                ..MonitorConfig::default()
            },
        );
        // Additive defaults: identity range, empty curve, config validates.
        let mon = cfg.monitors.get("MON_1").expect("inserted");
        assert_eq!(mon.hardware_brightness_range_low, 0);
        assert_eq!(mon.hardware_brightness_range_high, 100);
        assert!(mon.hardware_brightness_curve.is_empty());
        assert!(mon.hw_output_mapping().is_identity());
        assert!(cfg.validate().is_ok());

        // Inverted range rejects.
        cfg.monitors
            .get_mut("MON_1")
            .expect("inserted")
            .hardware_brightness_range_low = 90;
        cfg.monitors
            .get_mut("MON_1")
            .expect("inserted")
            .hardware_brightness_range_high = 10;
        assert!(matches!(cfg.validate(), Err(ConfigError::Validation(_))));

        // Valid range + valid curve validate; curve wins in the mapping.
        {
            let mon = cfg.monitors.get_mut("MON_1").expect("inserted");
            mon.hardware_brightness_range_low = 20;
            mon.hardware_brightness_range_high = 80;
            mon.hardware_brightness_curve = vec![
                CurvePoint::new(0, 0),
                CurvePoint::new(50, 80),
                CurvePoint::new(100, 100),
            ];
            assert_eq!(mon.hw_output_mapping().map_percent(50), 80);
        }
        assert!(cfg.validate().is_ok());
        let mon = cfg.monitors.get_mut("MON_1").expect("inserted");

        // Non-monotonic curve rejects.
        mon.hardware_brightness_curve = vec![
            CurvePoint::new(0, 0),
            CurvePoint::new(50, 90),
            CurvePoint::new(100, 40),
        ];
        assert!(matches!(cfg.validate(), Err(ConfigError::Validation(_))));
    }

    #[test]
    fn monitor_block_ddcci_helper_reads_the_stored_flag_per_monitor() {
        let mut cfg = LumosConfig::default();
        assert!(!cfg.monitor_block_ddcci("MON_1"));
        cfg.monitors.insert(
            "MON_1".to_owned(),
            MonitorConfig {
                block_ddcci: true,
                ..MonitorConfig::default()
            },
        );
        assert!(cfg.monitor_block_ddcci("MON_1"));
        assert!(!cfg.monitor_block_ddcci("OTHER"));
    }

    #[test]
    fn atomic_save_and_load_round_trip_leaves_no_temp_files() {
        let dir = unique_test_dir("atomic");
        let path = dir.join("nested").join("config.toml");

        let mut cfg = LumosConfig {
            schedule: ScheduleConfig {
                latitude: Some(35.6762),
                longitude: Some(139.6503),
                ..ScheduleConfig::default()
            },
            ..LumosConfig::default()
        };
        cfg.save_atomic(&path).expect("first save");

        // Overwrite existing file cleanly
        cfg.schedule.night_kelvin = 2700;
        cfg.save_atomic(&path).expect("overwrite save");

        let loaded = LumosConfig::load_from_path(&path).expect("reload");
        assert_eq!(loaded, cfg);

        let entries: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["config.toml".to_string()]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_or_default_returns_default_only_when_missing() {
        let dir = unique_test_dir("missing");
        let missing = dir.join("does_not_exist.toml");
        let loaded = LumosConfig::load_or_default(&missing).expect("missing returns default");
        assert_eq!(loaded, LumosConfig::default());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_atomic_saves_use_unique_temp_paths() {
        let p1 = temp_sibling_path(Path::new("config.toml"));
        let p2 = temp_sibling_path(Path::new("config.toml"));
        assert_ne!(p1, p2);
    }

    #[test]
    fn rejects_partial_coordinates_in_solar_mode() {
        let lat_only = r#"
schema_version = 1
[schedule]
mode = "solar"
latitude = 14.2783
"#;
        let lat_only_res = LumosConfig::from_toml_str(lat_only);
        assert!(matches!(lat_only_res, Err(ConfigError::Validation(_))));

        let lon_only = r#"
schema_version = 1
[schedule]
mode = "solar"
longitude = 121.4150
"#;
        let lon_only_res = LumosConfig::from_toml_str(lon_only);
        assert!(matches!(lon_only_res, Err(ConfigError::Validation(_))));

        let default_no_coords = r#"
schema_version = 1
[schedule]
mode = "solar"
"#;
        assert!(LumosConfig::from_toml_str(default_no_coords).is_ok());

        let manual_partial = r#"
schema_version = 1
[schedule]
mode = "manual"
latitude = 14.2783
"#;
        assert!(LumosConfig::from_toml_str(manual_partial).is_ok());
    }

    #[test]
    fn bedtime_fields_validate_and_default_additively() {
        // Old configs without bedtime fields load with defaults (schema 1).
        let legacy = r#"
schema_version = 1
[schedule]
mode = "manual"
"#;
        let parsed = LumosConfig::from_toml_str(legacy).expect("legacy config");
        assert_eq!(parsed.schedule.wake_time, None);
        assert_eq!(parsed.schedule.sleep_hours, DEFAULT_SLEEP_HOURS);
        assert_eq!(parsed.schedule.bedtime_kelvin, None);
        assert_eq!(parsed.schedule.resolved_bedtime_kelvin(), 3000);

        for bad in [
            "wake_time = \"25:00\"",
            "wake_time = \"7am\"",
            "sleep_hours = 0.5",
            "sleep_hours = 17.0",
            "sleep_hours = nan",
            "bedtime_kelvin = 999",
            "bedtime_kelvin = 10001",
        ] {
            let toml = format!("schema_version = 1\n[schedule]\nmode = \"manual\"\n{bad}\n");
            let res = LumosConfig::from_toml_str(&toml);
            assert!(
                matches!(res, Err(ConfigError::Validation(_))),
                "expected validation error for {bad:?}, got {res:?}"
            );
        }

        let good = r#"
schema_version = 1
[schedule]
mode = "manual"
wake_time = "06:45"
sleep_hours = 7.5
bedtime_kelvin = 2200
"#;
        let parsed = LumosConfig::from_toml_str(good).expect("bedtime config");
        assert_eq!(parsed.schedule.wake_time.as_deref(), Some("06:45"));
        assert_eq!(parsed.schedule.resolved_sleep_hours(), 7.5);
        assert_eq!(parsed.schedule.resolved_bedtime_kelvin(), 2200);
    }

    #[test]
    fn resolves_builtin_warm_and_preset_profiles() {
        let mut cfg = LumosConfig::default();
        let warm = cfg.resolve_profile("warm").expect("warm preset");
        assert_eq!(warm.kelvin, 3200);
        assert_eq!(warm.software_brightness, 100);
        assert!(cfg.resolve_profile("darkroom").is_some());
        assert!(cfg.resolve_profile("neutral").is_some());
        assert!(cfg.resolve_profile("reading").is_some());

        cfg.profiles.insert(
            "warm".to_string(),
            ProfileConfig {
                kelvin: 2800,
                software_brightness: 90,
                hardware_brightness: Some(50),
                tint_rgb: None,
                hardware_rgb_gain: None,
                pinned_to_tray: false,
            },
        );
        let custom_warm = cfg.resolve_profile("warm").expect("user warm override");
        assert_eq!(custom_warm.kelvin, 2800);
    }

    #[test]
    fn color_backend_mhc2_serializes_canonically_and_accepts_overlay_alias() {
        let canonical = r#"
schema_version = 1
[monitors."MON_1"]
friendly_name = "HDR Panel"
backend_override = "mhc2"
"#;
        let parsed = LumosConfig::from_toml_str(canonical).expect("parse mhc2 backend");
        assert_eq!(
            parsed.monitors["MON_1"].backend_override,
            BackendOverride::Mhc2
        );
        let serialized = parsed.to_toml_string().expect("serialize config");
        assert!(serialized.contains(r#"backend_override = "mhc2""#));

        let legacy_alias = r#"
schema_version = 1
[monitors."MON_1"]
friendly_name = "HDR Panel"
backend_override = "overlay"
"#;
        let legacy_parsed = LumosConfig::from_toml_str(legacy_alias).expect("parse overlay alias");
        assert_eq!(
            legacy_parsed.monitors["MON_1"].backend_override,
            BackendOverride::Mhc2
        );
    }

    #[test]
    fn canonical_builtin_defaults_and_override_precedence() {
        // Canonical order (#57): the original five first (preserving existing
        // cycling), then the seven lighting-type built-ins in kelvin order.
        assert_eq!(
            BUILTIN_PROFILE_NAMES,
            [
                "warm",
                "reading",
                "darkroom",
                "movie",
                "neutral",
                "ember",
                "candle",
                "warm_incandescent",
                "incandescent",
                "halogen",
                "fluorescent",
                "sunlight"
            ]
        );

        let defaults = default_builtin_profiles();
        assert_eq!(defaults.len(), 12);
        assert_eq!(
            default_builtin_profile("warm"),
            Some(ProfileConfig {
                kelvin: 3200,
                software_brightness: 100,
                hardware_brightness: None,
                tint_rgb: None,
                hardware_rgb_gain: None,
                pinned_to_tray: false,
            })
        );
        assert_eq!(
            default_builtin_profile("Reading"),
            Some(ProfileConfig {
                kelvin: 4100,
                software_brightness: 90,
                hardware_brightness: Some(65),
                tint_rgb: None,
                hardware_rgb_gain: None,
                pinned_to_tray: false,
            })
        );
        assert_eq!(
            default_builtin_profile("darkroom"),
            Some(ProfileConfig {
                kelvin: 1900,
                software_brightness: 60,
                hardware_brightness: Some(15),
                tint_rgb: Some([1.0, 0.12, 0.05]),
                hardware_rgb_gain: None,
                pinned_to_tray: false,
            })
        );
        assert_eq!(
            default_builtin_profile("MOVIE"),
            Some(ProfileConfig {
                kelvin: 5600,
                software_brightness: 100,
                hardware_brightness: Some(80),
                tint_rgb: None,
                hardware_rgb_gain: None,
                pinned_to_tray: false,
            })
        );
        assert_eq!(
            default_builtin_profile(" color_accurate_neutral "),
            default_builtin_profile("neutral")
        );

        // Lighting-type built-ins (#57): kelvin-only at software brightness
        // 100, with no hardware brightness, tint, or gain.
        for (name, kelvin) in [
            ("ember", 1200),
            ("candle", 1900),
            ("warm_incandescent", 2300),
            ("incandescent", 2700),
            ("halogen", 3400),
            ("fluorescent", 4200),
            ("sunlight", 5500),
        ] {
            assert_eq!(
                default_builtin_profile(name),
                Some(ProfileConfig {
                    kelvin,
                    software_brightness: 100,
                    hardware_brightness: None,
                    tint_rgb: None,
                    hardware_rgb_gain: None,
                    pinned_to_tray: false,
                }),
                "lighting-type built-in {name}"
            );
            assert_eq!(
                canonical_builtin_profile_name(&format!(" {name} ")),
                Some(name),
                "canonical lighting-type built-in {name}"
            );
        }
        assert_eq!(
            default_builtin_profile("SUNLIGHT"),
            default_builtin_profile("sunlight")
        );
        assert_eq!(default_builtin_profile("unknown_custom"), None);
        assert_eq!(
            canonical_builtin_profile_name("color_accurate_neutral"),
            Some("neutral")
        );
        assert_eq!(canonical_builtin_profile_name("focus_warm"), None);

        // User override on `neutral` also takes precedence for `color_accurate_neutral` alias.
        let mut cfg = LumosConfig::default();
        let custom_neutral = ProfileConfig {
            kelvin: 6300,
            software_brightness: 95,
            hardware_brightness: Some(75),
            tint_rgb: None,
            hardware_rgb_gain: None,
            pinned_to_tray: false,
        };
        cfg.profiles
            .insert("neutral".to_string(), custom_neutral.clone());
        assert_eq!(cfg.resolve_profile("neutral"), Some(custom_neutral.clone()));
        assert_eq!(
            cfg.resolve_profile("color_accurate_neutral"),
            Some(custom_neutral)
        );

        // Lighting-type built-ins (#57) follow the same override semantics:
        // a stored `[profiles]` entry wins over the canonical default.
        let custom_ember = ProfileConfig {
            kelvin: 1300,
            software_brightness: 90,
            hardware_brightness: Some(40),
            tint_rgb: None,
            hardware_rgb_gain: None,
            pinned_to_tray: false,
        };
        cfg.profiles
            .insert("ember".to_string(), custom_ember.clone());
        assert_eq!(cfg.resolve_profile("EMBER"), Some(custom_ember));
        assert!(cfg.is_builtin_profile_overridden("ember"));
        assert!(!cfg.is_builtin_profile_overridden("candle"));
    }

    #[test]
    fn validates_app_rule_profile_referential_integrity_and_non_empty_profile_names() {
        let missing_ref = r#"
schema_version = 1

[[app_rules]]
process_name = "Code.exe"
action = "profile"
profile_name = "nonexistent_preset"
"#;
        let err = LumosConfig::from_toml_str(missing_ref).unwrap_err();
        assert!(matches!(err, ConfigError::Validation(_)));

        let builtin_ref = r#"
schema_version = 1

[[app_rules]]
process_name = "Code.exe"
action = "profile"
profile_name = "reading"

[[app_rules]]
process_name = "Color.exe"
action = "profile"
profile_name = "color_accurate_neutral"
"#;
        assert!(LumosConfig::from_toml_str(builtin_ref).is_ok());

        let mut cfg = LumosConfig::default();
        cfg.profiles.insert(
            "focus_warm".to_string(),
            ProfileConfig {
                kelvin: 3600,
                software_brightness: 90,
                hardware_brightness: None,
                tint_rgb: None,
                hardware_rgb_gain: None,
                pinned_to_tray: false,
            },
        );
        cfg.app_rules.push(AppRule {
            process_name: "Code.exe".to_string(),
            action: AppRuleAction::Profile,
            profile_name: Some("focus_warm".to_string()),
        });
        assert!(cfg.validate().is_ok());

        // Removing the referenced custom profile fails validation.
        cfg.profiles.remove("focus_warm");
        assert!(matches!(cfg.validate(), Err(ConfigError::Validation(_))));

        // Empty profile key is also rejected.
        let mut empty_name_cfg = LumosConfig::default();
        empty_name_cfg.profiles.insert(
            "   ".to_string(),
            ProfileConfig {
                kelvin: 4000,
                software_brightness: 90,
                hardware_brightness: None,
                tint_rgb: None,
                hardware_rgb_gain: None,
                pinned_to_tray: false,
            },
        );
        assert!(matches!(
            empty_name_cfg.validate(),
            Err(ConfigError::Validation(_))
        ));
    }

    #[test]
    fn pinned_to_tray_defaults_false_and_pinned_names_follow_config_order() {
        // Old configs without the additive flag load unpinned.
        let legacy = r#"
schema_version = 1
[profiles.focus]
kelvin = 3600
"#;
        let cfg = LumosConfig::from_toml_str(legacy).expect("legacy profile loads");
        assert!(!cfg.profiles["focus"].pinned_to_tray);
        assert!(cfg.pinned_profile_names().is_empty());

        let pinned = r#"
schema_version = 1
[profiles.focus]
kelvin = 3600
pinned_to_tray = true
[profiles.calm]
kelvin = 4200
pinned_to_tray = false
"#;
        let cfg = LumosConfig::from_toml_str(pinned).expect("pinned profile loads");
        assert_eq!(cfg.pinned_profile_names(), vec!["focus".to_string()]);
    }

    #[test]
    fn monitor_calibration_offsets_and_custom_tint_validate_bounds() {
        let valid_edges = r#"
schema_version = 1
[monitors."MON_MIN"]
friendly_name = "Left"
kelvin_offset = -2000
brightness_offset = -50
custom_tint = { enabled = true, r = 0.0, g = 0.5, b = 1.0 }

[monitors."MON_MAX"]
friendly_name = "Right"
kelvin_offset = 2000
brightness_offset = 50
custom_tint = { enabled = false, r = 1.0, g = 0.0, b = 0.25 }
"#;
        assert!(LumosConfig::from_toml_str(valid_edges).is_ok());

        for bad_kelvin in [-2001, 2001] {
            let raw = format!(
                r#"
schema_version = 1
[monitors."MON_BAD"]
kelvin_offset = {bad_kelvin}
"#
            );
            let err = LumosConfig::from_toml_str(&raw).unwrap_err();
            assert!(
                matches!(err, ConfigError::Validation(_)),
                "kelvin_offset={bad_kelvin} must fail validation"
            );
        }

        for bad_bright in [-51, 51] {
            let raw = format!(
                r#"
schema_version = 1
[monitors."MON_BAD"]
brightness_offset = {bad_bright}
"#
            );
            let err = LumosConfig::from_toml_str(&raw).unwrap_err();
            assert!(
                matches!(err, ConfigError::Validation(_)),
                "brightness_offset={bad_bright} must fail validation"
            );
        }

        for bad_tint in [
            r#"{ enabled = true, r = -0.01, g = 1.0, b = 1.0 }"#,
            r#"{ enabled = true, r = 1.0, g = 1.01, b = 1.0 }"#,
        ] {
            let raw = format!(
                r#"
schema_version = 1
[monitors."MON_BAD"]
custom_tint = {bad_tint}
"#
            );
            let err = LumosConfig::from_toml_str(&raw).unwrap_err();
            assert!(
                matches!(err, ConfigError::Validation(_)),
                "custom_tint={bad_tint} must fail validation"
            );
        }
    }

    #[test]
    fn normalizes_executable_names_consistently() {
        assert_eq!(
            normalize_executable_name("code"),
            Some("code.exe".to_string())
        );
        assert_eq!(
            normalize_executable_name(r#"  "C:\Tools\Photoshop.EXE" "#),
            Some("photoshop.exe".to_string())
        );
        assert_eq!(
            normalize_executable_name("/usr/bin/vlc"),
            Some("vlc.exe".to_string())
        );
        assert_eq!(normalize_executable_name("   \"\"  "), None);
        assert_eq!(normalize_executable_name(r"C:\Dir\"), None);
        assert_eq!(normalize_executable_name(".exe"), None);
    }

    #[test]
    fn new_hotkey_fields_default_empty_and_round_trip() {
        let old_toml = r#"
schema_version = 1
[hotkeys]
toggle_pause = "Ctrl+Alt+P"
temp_warmer = "Ctrl+Alt+Down"
temp_cooler = "Ctrl+Alt+Up"
brightness_up = "Ctrl+Alt+Right"
brightness_down = "Ctrl+Alt+Left"
"#;
        let old = LumosConfig::from_toml_str(old_toml).expect("old TOML must parse");
        assert_eq!(old.schema_version, CURRENT_SCHEMA_VERSION);
        assert_eq!(old.hotkeys.toggle_window, "");
        assert_eq!(old.hotkeys.reset_offset, "");
        assert_eq!(old.hotkeys.quick_profile_cycle, "");
        assert_eq!(old.hotkeys.activate_profile, "");
        assert_eq!(old.hotkeys.activate_profile_name, "");

        let mut cfg = LumosConfig::default();
        cfg.hotkeys.toggle_window = "Ctrl+Alt+Space".to_string();
        cfg.hotkeys.reset_offset = "Ctrl+Alt+0".to_string();
        cfg.hotkeys.quick_profile_cycle = "Ctrl+Alt+C".to_string();
        cfg.hotkeys.activate_profile = "Ctrl+Alt+1".to_string();
        cfg.hotkeys.activate_profile_name = "reading".to_string();
        let text = cfg.to_toml_string().expect("serialize new hotkeys");
        let back = LumosConfig::from_toml_str(&text).expect("round-trip new hotkeys");
        assert_eq!(back.hotkeys, cfg.hotkeys);
        assert_eq!(back.schema_version, 1);
    }

    #[test]
    fn profile_cycle_order_is_builtins_then_customs_alphabetical() {
        let mut cfg = LumosConfig::default();
        let prof = |k: u32| ProfileConfig {
            kelvin: k,
            software_brightness: 80,
            hardware_brightness: None,
            tint_rgb: None,
            hardware_rgb_gain: None,
            pinned_to_tray: false,
        };
        cfg.profiles.insert("zeta".to_string(), prof(3000));
        cfg.profiles.insert("alpha".to_string(), prof(3100));
        cfg.profiles.insert("Warm".to_string(), prof(3200));
        // Canonical order (#57): all twelve built-ins in
        // `BUILTIN_PROFILE_NAMES` order, then customs alphabetically.
        assert_eq!(
            cfg.profile_cycle_order(),
            vec![
                "warm",
                "reading",
                "darkroom",
                "movie",
                "neutral",
                "ember",
                "candle",
                "warm_incandescent",
                "incandescent",
                "halogen",
                "fluorescent",
                "sunlight",
                "alpha",
                "zeta"
            ]
        );
    }

    #[test]
    fn next_profile_in_cycle_wraps_and_handles_none_or_unknown() {
        let mut cfg = LumosConfig::default();
        let prof = |k: u32| ProfileConfig {
            kelvin: k,
            software_brightness: 80,
            hardware_brightness: None,
            tint_rgb: None,
            hardware_rgb_gain: None,
            pinned_to_tray: false,
        };
        cfg.profiles.insert("alpha".to_string(), prof(3100));
        assert_eq!(cfg.next_profile_in_cycle(None).as_deref(), Some("warm"));
        assert_eq!(
            cfg.next_profile_in_cycle(Some("Warm")).as_deref(),
            Some("reading")
        );
        // `#57` extension: cycling continues past `neutral` into the
        // lighting-type built-ins; the last built-in wraps to customs.
        assert_eq!(
            cfg.next_profile_in_cycle(Some("neutral")).as_deref(),
            Some("ember")
        );
        assert_eq!(
            cfg.next_profile_in_cycle(Some("Sunlight")).as_deref(),
            Some("alpha")
        );
        assert_eq!(
            cfg.next_profile_in_cycle(Some("ALPHA")).as_deref(),
            Some("warm")
        );
        assert_eq!(
            cfg.next_profile_in_cycle(Some("unknown")).as_deref(),
            Some("warm")
        );
    }

    #[test]
    fn validation_allows_unknown_activate_profile_name_as_runtime_noop() {
        let mut cfg = LumosConfig::default();
        cfg.hotkeys.activate_profile = "Ctrl+Alt+1".to_string();
        cfg.hotkeys.activate_profile_name = "no_such_profile".to_string();
        cfg.validate().expect("unknown activate name must validate");
    }

    #[test]
    fn dashboard_bounds_default_absent_and_round_trips_when_set() {
        // Additive field (#80): absent in legacy TOML and in defaults, so
        // older configs load centred and fresh configs stay clean.
        let legacy = LumosConfig::from_toml_str("schema_version = 1\n")
            .expect("legacy TOML without dashboard_bounds loads");
        assert_eq!(legacy.general.dashboard_bounds, None);
        let default_text = LumosConfig::default()
            .to_toml_string()
            .expect("default config serializes");
        assert!(
            !default_text.contains("dashboard_bounds"),
            "unset dashboard_bounds must not serialize:\n{default_text}"
        );

        let saved = DashboardWindowBounds {
            x: -1920,
            y: 40,
            width: 1100,
            height: 700,
        };
        let mut cfg = LumosConfig::default();
        cfg.general.dashboard_bounds = Some(saved);
        cfg.validate().expect("saved dashboard bounds validate");
        let text = cfg.to_toml_string().expect("serialize with bounds");
        let back = LumosConfig::from_toml_str(&text).expect("bounds TOML round-trips");
        assert_eq!(back.general.dashboard_bounds, Some(saved));
    }

    #[test]
    fn dashboard_bounds_validation_rejects_absurd_values() {
        let cases = [
            DashboardWindowBounds {
                x: 0,
                y: 0,
                width: 719,
                height: 480,
            },
            DashboardWindowBounds {
                x: 0,
                y: 0,
                width: 720,
                height: 479,
            },
            DashboardWindowBounds {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            },
            DashboardWindowBounds {
                x: 0,
                y: 0,
                width: 16_385,
                height: 480,
            },
            DashboardWindowBounds {
                x: 32_769,
                y: 0,
                width: 880,
                height: 580,
            },
            DashboardWindowBounds {
                x: 0,
                y: -32_769,
                width: 880,
                height: 580,
            },
        ];
        for bounds in cases {
            let mut cfg = LumosConfig::default();
            cfg.general.dashboard_bounds = Some(bounds);
            assert!(
                matches!(cfg.validate(), Err(ConfigError::Validation(_))),
                "bounds {bounds:?} must fail validation"
            );
        }

        let edges = [
            DashboardWindowBounds {
                x: -32_768,
                y: -32_768,
                width: 720,
                height: 480,
            },
            DashboardWindowBounds {
                x: 32_768,
                y: 32_768,
                width: 16_384,
                height: 16_384,
            },
        ];
        for bounds in edges {
            let mut cfg = LumosConfig::default();
            cfg.general.dashboard_bounds = Some(bounds);
            cfg.validate()
                .unwrap_or_else(|err| panic!("bounds {bounds:?} are valid edges: {err}"));
        }
    }

    // ---- Ambient Light Sensor config (#85, FR-18) ----

    #[test]
    fn als_config_defaults_off_and_v080_config_loads_unchanged() {
        // A v0.8.0-style TOML with no `[als]` section and no per-Monitor
        // ALS keys loads with ALS fully off.
        let legacy = r#"
schema_version = 1
[general]
autostart = false
[schedule]
mode = "manual"
manual_sunrise = "06:30"
manual_sunset = "18:00"
day_kelvin = 6500
night_kelvin = 3200
day_brightness = 80
night_brightness = 35
[ddcci]
enabled = true
"#;
        let cfg = LumosConfig::from_toml_str(legacy).expect("legacy config parses");
        assert_eq!(cfg.als.mode, crate::config::AlsMode::Off);
        assert_eq!(cfg.als.smoothing_secs, 15);
        assert_eq!(cfg.als.stale_secs, 120);
        cfg.validate().expect("legacy config validates");

        // Defaults on a fresh config are identical.
        let def = LumosConfig::default();
        assert_eq!(def.als, cfg.als);
        let mon = MonitorConfig::default();
        assert!(!mon.als_enabled);
        assert_eq!(mon.als_dark_lux, 10.0);
        assert_eq!(mon.als_bright_lux, 1000.0);
        assert_eq!(mon.als_min_brightness_percent, 10);
        assert_eq!(mon.als_max_brightness_percent, 100);
    }

    #[test]
    fn als_config_parses_section_and_monitor_fields() {
        let toml_src = r#"
schema_version = 1
[als]
mode = "auto"
smoothing_secs = 30
stale_secs = 300
[monitors.M1]
als_enabled = true
als_dark_lux = 5.0
als_bright_lux = 500.0
als_min_brightness_percent = 20
als_max_brightness_percent = 90
"#;
        let cfg = LumosConfig::from_toml_str(toml_src).expect("ALS config parses");
        assert_eq!(cfg.als.mode, crate::config::AlsMode::Auto);
        assert_eq!(cfg.als.smoothing_secs, 30);
        assert_eq!(cfg.als.stale_secs, 300);
        let mon = &cfg.monitors["M1"];
        assert!(mon.als_enabled);
        assert_eq!(mon.als_dark_lux, 5.0);
        assert_eq!(mon.als_bright_lux, 500.0);
        assert_eq!(mon.als_min_brightness_percent, 20);
        assert_eq!(mon.als_max_brightness_percent, 90);
        // Round-trips through serialization.
        let ser = cfg.to_toml_string().expect("serializes");
        let cfg2 = LumosConfig::from_toml_str(&ser).expect("reparses");
        assert_eq!(cfg, cfg2);
    }

    #[test]
    fn als_config_validation_rejects_out_of_bounds() {
        let mut cfg = LumosConfig::default();
        for bad in [0, 301] {
            cfg.als.smoothing_secs = bad;
            assert!(
                matches!(cfg.validate(), Err(ConfigError::Validation(_))),
                "smoothing_secs {bad} must fail"
            );
        }
        for bad in [9, 3601] {
            cfg.als.stale_secs = bad;
            assert!(
                matches!(cfg.validate(), Err(ConfigError::Validation(_))),
                "stale_secs {bad} must fail"
            );
        }
        cfg.als = crate::config::AlsConfig::default();

        let with_mon = |mon: MonitorConfig| {
            let mut cfg = LumosConfig::default();
            cfg.monitors.insert("M1".to_string(), mon);
            cfg
        };
        // Non-finite lux endpoints.
        for mon in [
            MonitorConfig {
                als_dark_lux: f32::NAN,
                ..MonitorConfig::default()
            },
            MonitorConfig {
                als_bright_lux: f32::INFINITY,
                ..MonitorConfig::default()
            },
        ] {
            assert!(matches!(
                with_mon(mon).validate(),
                Err(ConfigError::Validation(_))
            ));
        }
        // Non-positive dark endpoint.
        assert!(matches!(
            with_mon(MonitorConfig {
                als_dark_lux: 0.0,
                ..MonitorConfig::default()
            })
            .validate(),
            Err(ConfigError::Validation(_))
        ));
        // bright must exceed dark.
        for mon in [
            MonitorConfig {
                als_bright_lux: 10.0,
                ..MonitorConfig::default()
            },
            MonitorConfig {
                als_dark_lux: 20.0,
                als_bright_lux: 10.0,
                ..MonitorConfig::default()
            },
        ] {
            assert!(matches!(
                with_mon(mon).validate(),
                Err(ConfigError::Validation(_))
            ));
        }
        // Percent bounds: max <= 100 and min <= max.
        for mon in [
            MonitorConfig {
                als_max_brightness_percent: 101,
                ..MonitorConfig::default()
            },
            MonitorConfig {
                als_min_brightness_percent: 80,
                als_max_brightness_percent: 50,
                ..MonitorConfig::default()
            },
        ] {
            assert!(matches!(
                with_mon(mon).validate(),
                Err(ConfigError::Validation(_))
            ));
        }
        // Defaults validate clean.
        with_mon(MonitorConfig::default())
            .validate()
            .expect("default monitor ALS fields validate");
    }
}
