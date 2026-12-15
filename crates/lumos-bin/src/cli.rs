//! `lumos cli` subcommands, JSON-RPC IPC helpers, and human/JSON formatters.

use std::ffi::OsStr;
use std::io::{ErrorKind, Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{ArgGroup, Subcommand, ValueEnum};
use lumos_core::color_backend::{
    ColorBackendFacts, DdcCapabilities, RgbChannel, RgbGainPercent, select_color_backend,
};
use lumos_core::config::{
    AlsMode, AppRuleAction, BUILTIN_PROFILE_NAMES, BackendOverride, CustomTintConfig, LumosConfig,
    MAX_BRIGHTNESS_OFFSET, MAX_KELVIN_OFFSET, MIN_BRIGHTNESS_OFFSET, MIN_KELVIN_OFFSET,
    MonitorConfig, ProfileConfig, canonical_builtin_profile_name, default_builtin_profile,
    normalize_executable_name,
};
use lumos_core::ipc::{
    ApplyProfileParams, ColorBackendKind, DaemonEvent, DaemonStatus, GetColorPresetParams,
    GetContrastParams, GetDiscreteVcpResponse, GetGenericVcpParams, GetInputSourceParams,
    IPC_PIPE_NAME, LumosCommand, MonitorBounds, MonitorColorMode, MonitorStatus,
    PairHueBridgeParams, PauseMode, RPC_INVALID_PARAMS, RemoveHueBridgeParams, RpcError,
    SetColorPresetParams, SetContrastParams, SetDiscreteVcpResponse, SetGenericVcpParams,
    SetInputSourceParams, SetMonitorPauseParams, SetOverrideParams, SetPauseParams,
    SetTimedProfileParams, UpdateConfigParams,
};
use lumos_core::state::OverrideSource;
use lumos_display::mhc2::{CustomMhc2Key, is_mhc2_profile_installed};
use lumos_display::registry::{GammaRangeStatus, read_gdi_icm_gamma_range_status};
use lumos_win32::Win32Error;
use lumos_win32::hotkey::{HotkeyAction, normalize_hotkey_string, parse_hotkey_binding};
use lumos_win32::pipe::{
    EventStreamOutcome, SyncPipeClient, event_stream_stop_pair, stream_events_sync,
};
use serde::Serialize;
use serde_json::{Value, json};

pub(crate) const IPC_PIPE_ENV_VAR: &str = "LUMOS_IPC_PIPE";
pub(crate) const IPC_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Subcommand)]
pub(crate) enum CliAction {
    /// Query daemon status.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Enumerate detected displays and hardware capabilities locally.
    Monitors {
        #[arg(long)]
        json: bool,
    },
    /// Pause color shifting for a duration, until sunrise, or indefinitely.
    Pause {
        #[arg(long, conflicts_with = "until_sunrise", value_parser = clap::value_parser!(u32).range(1..))]
        minutes: Option<u32>,
        #[arg(long)]
        until_sunrise: bool,
        #[arg(long)]
        json: bool,
    },
    /// Return to scheduled circadian curve.
    Auto {
        #[arg(long)]
        json: bool,
    },
    /// Set Grayscale mode on/off (omit state to toggle; SDR/GDI displays only).
    Grayscale {
        #[arg(value_enum)]
        state: Option<GrayscaleArg>,
        #[arg(long)]
        json: bool,
    },
    /// Override color temperature and/or brightness on all synced monitors or a specific monitor.
    Set {
        #[arg(long)]
        monitor: Option<String>,
        #[arg(long)]
        kelvin: Option<u32>,
        #[arg(long)]
        sw_brightness: Option<f32>,
        #[arg(long)]
        hw_brightness: Option<u8>,
        #[arg(long)]
        commit_hardware: bool,
        #[arg(long)]
        json: bool,
    },
    /// Apply a configured or built-in preset profile (e.g. reading, darkroom, movie, neutral; lighting presets include ember, candle, and sunlight).
    /// With `--minutes`, the profile expires back to the scheduled curve after that many minutes.
    Profile {
        name: String,
        #[arg(
            long,
            value_parser = clap::value_parser!(u32).range(
                i64::from(lumos_core::state::TIMED_PROFILE_MIN_MINUTES)
                    ..=i64::from(lumos_core::state::TIMED_PROFILE_MAX_MINUTES)
            )
        )]
        minutes: Option<u32>,
        #[arg(long)]
        json: bool,
    },
    /// Inspect, create, update, or delete Preset Profiles.
    Profiles {
        #[command(subcommand)]
        action: ProfilesAction,
    },
    /// Manage per-application foreground rules (`pause` or Preset Profile).
    Rule {
        #[command(subcommand)]
        action: RuleAction,
    },
    /// Inspect live monitor status/overrides or configure per-monitor calibration, backend, and Custom Tint.
    Monitor {
        #[command(subcommand)]
        action: MonitorAction,
    },
    /// Inspect or set Ambient Light Sensor (ALS) mode and durations (#87).
    Als {
        #[command(subcommand)]
        action: AlsAction,
    },
    /// Manage smart-lighting targets: list/show/status, enable/disable,
    /// sync, Hue pairing, and target removal (#92). Secrets are masked
    /// in human output and absent from JSON.
    Lights {
        #[command(subcommand)]
        action: LightsAction,
    },
    /// Inspect, bind, or clear global Hotkey Bindings and report live conflict errors.
    Hotkey {
        #[command(subcommand)]
        action: HotkeyActionSub,
    },
    /// Inspect or atomically patch persisted daemon configuration (`config.toml`).
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Stream live daemon events (`StateChanged`, `TopologyChanged`, `HdrModeChanged`) until Ctrl+C or disconnect.
    Events {
        #[arg(long)]
        json: bool,
    },
    /// Gracefully shut down the running Lumos daemon.
    Shutdown {
        #[arg(long)]
        json: bool,
    },
    /// Read (`vcp <monitor> <code>`) or write (`vcp <monitor> <code> <percent>`) one generic VCP code on a monitor (#67).
    Vcp {
        /// Monitor ID (see `lumos cli monitors`).
        monitor: String,
        /// VCP code in hex (e.g. `0x62`).
        code: String,
        /// Percent `0..=100` of the panel-reported range; omit to read.
        #[arg(value_parser = clap::value_parser!(u8).range(0..=100))]
        value: Option<u8>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum ProfilesAction {
    /// List all built-in and custom Preset Profiles.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Show details for a single built-in or custom Preset Profile.
    Show {
        name: String,
        #[arg(long)]
        json: bool,
    },
    /// Create or update a Preset Profile (including built-in overrides and optional `tint_rgb`).
    Set {
        name: String,
        #[arg(long, value_parser = clap::value_parser!(u32).range(1000..=10000))]
        kelvin: Option<u32>,
        #[arg(long, value_parser = clap::value_parser!(u8).range(10..=100))]
        sw_brightness: Option<u8>,
        #[arg(
            long,
            conflicts_with = "clear_hw_brightness",
            value_parser = clap::value_parser!(u8).range(0..=100)
        )]
        hw_brightness: Option<u8>,
        #[arg(long, conflicts_with = "hw_brightness")]
        clear_hw_brightness: bool,
        #[arg(long, conflicts_with = "clear_tint", value_name = "R,G,B")]
        tint_rgb: Option<String>,
        #[arg(long, conflicts_with = "tint_rgb")]
        clear_tint: bool,
        #[arg(long)]
        json: bool,
    },
    /// Delete a custom Preset Profile (or reset an overridden built-in preset to defaults).
    Delete {
        name: String,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum RuleActionArg {
    Pause,
    Profile,
}

#[derive(Debug, Subcommand)]
pub(crate) enum RuleAction {
    /// List configured foreground App Rules.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Bind an executable to `pause` or a Preset Profile.
    Set {
        process: String,
        #[arg(long, value_enum)]
        action: RuleActionArg,
        #[arg(long, required_if_eq("action", "profile"))]
        profile: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Remove an App Rule by executable name.
    Remove {
        process: String,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum BackendArg {
    Auto,
    Gdi,
    #[value(alias = "overlay")]
    Mhc2,
    Disabled,
}

impl From<BackendArg> for BackendOverride {
    fn from(value: BackendArg) -> Self {
        match value {
            BackendArg::Auto => Self::Auto,
            BackendArg::Gdi => Self::Gdi,
            BackendArg::Mhc2 => Self::Mhc2,
            BackendArg::Disabled => Self::Disabled,
        }
    }
}

#[derive(Debug, Subcommand)]
pub(crate) enum MonitorAction {
    /// Inspect live monitor status merged with persisted per-monitor config overrides.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Configure Sync with Master, Calibration Offsets, Color Backend, and Custom Tint for a Monitor ID.
    Set {
        monitor_id: String,
        #[arg(
            long,
            value_name = "true|false",
            num_args = 1,
            value_parser = clap::value_parser!(bool)
        )]
        sync_with_master: Option<bool>,
        #[arg(
            long,
            allow_hyphen_values = true,
            value_parser = clap::value_parser!(i32).range(i64::from(MIN_KELVIN_OFFSET)..=i64::from(MAX_KELVIN_OFFSET))
        )]
        kelvin_offset: Option<i32>,
        #[arg(
            long,
            allow_hyphen_values = true,
            value_parser = clap::value_parser!(i32).range(i64::from(MIN_BRIGHTNESS_OFFSET)..=i64::from(MAX_BRIGHTNESS_OFFSET))
        )]
        brightness_offset: Option<i32>,
        #[arg(long, value_enum)]
        backend: Option<BackendArg>,
        #[arg(
            long,
            value_name = "true|false",
            num_args = 1,
            value_parser = clap::value_parser!(bool)
        )]
        custom_tint_enabled: Option<bool>,
        /// Custom RGB tint gains (`R,G,B` in `0.0..=1.0`). Enables custom tint unless `--custom-tint-enabled false` is given.
        #[arg(long, value_name = "R,G,B")]
        custom_tint: Option<String>,
        /// Hardware RGB Gain percent (`R,G,B` in `0..=100`), applied in the panel scaler via DDC/CI.
        #[arg(long, value_name = "R,G,B", conflicts_with = "clear_rgb_gain")]
        rgb_gain: Option<String>,
        /// Reset Hardware RGB Gain to neutral (`100,100,100`).
        #[arg(long)]
        clear_rgb_gain: bool,
        /// Enable/disable this Monitor's Ambient Light opt-in (#87).
        #[arg(
            long,
            value_name = "true|false",
            num_args = 1,
            value_parser = clap::value_parser!(bool)
        )]
        als_enabled: Option<bool>,
        /// ALS dark lux endpoint (maps to the min brightness percent).
        #[arg(long, value_name = "LUX")]
        als_dark_lux: Option<f32>,
        /// ALS bright lux endpoint (maps to the max brightness percent).
        #[arg(long, value_name = "LUX")]
        als_bright_lux: Option<f32>,
        /// ALS brightness percent at/below the dark lux endpoint (0..=100).
        #[arg(long, value_name = "PERCENT", value_parser = clap::value_parser!(u8).range(0..=100))]
        als_min_brightness_percent: Option<u8>,
        /// ALS brightness percent at/above the bright lux endpoint (0..=100).
        #[arg(long, value_name = "PERCENT", value_parser = clap::value_parser!(u8).range(0..=100))]
        als_max_brightness_percent: Option<u8>,
        #[arg(long)]
        json: bool,
    },
    /// Read or set one Monitor's DDC/CI contrast (`0x12`) percent via the daemon.
    Contrast {
        #[command(subcommand)]
        action: ContrastAction,
    },
    /// Get or set the panel input source (`0x60`). Without `--set`, reads and
    /// lists the caps-valid values. `--set` accepts a decimal or `0x` hex
    /// value, or a standard label (`hdmi-1`, `displayport-2`, `usb-c`).
    Input {
        monitor_id: String,
        #[arg(long, value_name = "VALUE")]
        set: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Get or set the panel colour-temperature preset (`0x14`, panel-internal
    /// presets only; independent of Lumos Kelvin). Without `--set`, reads and
    /// lists the caps-valid values. `--set` accepts a decimal or `0x` hex value.
    Preset {
        monitor_id: String,
        #[arg(long, value_name = "VALUE")]
        set: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Pause one Monitor independently (#75): `--minutes <n>`,
    /// `--until-sunrise`, indefinite by default, or `--clear` to resume it.
    Pause {
        monitor_id: String,
        #[arg(long, conflicts_with_all = ["until_sunrise", "clear"], value_parser = clap::value_parser!(u32).range(1..))]
        minutes: Option<u32>,
        #[arg(long, conflicts_with = "clear")]
        until_sunrise: bool,
        #[arg(long)]
        clear: bool,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum AlsAction {
    /// Show ALS mode, sensor availability, live lux, and per-Monitor endpoints.
    Show {
        #[arg(long)]
        json: bool,
    },
    /// Set ALS mode and/or smoothing/stale durations (daemon-validated).
    Set {
        #[arg(long, value_enum)]
        mode: Option<AlsModeArg>,
        /// Smoothing time constant in seconds (1..=300).
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=300))]
        smoothing_secs: Option<u32>,
        /// Sensor-fact expiry in seconds (10..=3600).
        #[arg(long, value_parser = clap::value_parser!(u32).range(10..=3600))]
        stale_secs: Option<u32>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum AlsModeArg {
    #[value(name = "off")]
    Off,
    #[value(name = "display")]
    Display,
    #[value(name = "auto")]
    Auto,
}

#[derive(Debug, Subcommand)]
pub(crate) enum LightsAction {
    /// List all smart-lighting targets (config merged with live status).
    List {
        #[arg(long)]
        json: bool,
    },
    /// Show one smart-lighting target in detail.
    Show {
        target: String,
        #[arg(long)]
        json: bool,
    },
    /// Show master state and per-target status (last-send, last-error,
    /// back-off reason/expiry). Secret-free.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Enable the smart lighting master (`--master`) or one target.
    Enable {
        /// Target name (omit with `--master`).
        target: Option<String>,
        #[arg(long, conflicts_with = "target")]
        master: bool,
        #[arg(long)]
        json: bool,
    },
    /// Disable the smart lighting master (`--master`) or one target.
    Disable {
        target: Option<String>,
        #[arg(long, conflicts_with = "target")]
        master: bool,
        #[arg(long)]
        json: bool,
    },
    /// Force an immediate sync to every enabled target (daemon RPC).
    Sync {
        #[arg(long)]
        json: bool,
    },
    /// Pair a Hue Bridge by manual address: press the link button when
    /// prompted; the token is stored only in the local config.
    Pair {
        /// Smart-lighting target name to create/update.
        target: String,
        /// Bridge address (LAN IP or hostname).
        host: String,
        #[arg(long)]
        json: bool,
    },
    /// Remove a target: deletes its local secret (Hue bridges also get
    /// a best-effort bridge-side user deletion). Lights are left as-is.
    Remove {
        target: String,
        #[arg(long)]
        json: bool,
    },
}

impl From<AlsModeArg> for AlsMode {
    fn from(value: AlsModeArg) -> Self {
        match value {
            AlsModeArg::Off => Self::Off,
            AlsModeArg::Display => Self::Display,
            AlsModeArg::Auto => Self::Auto,
        }
    }
}

#[derive(Debug, Subcommand)]
pub(crate) enum ContrastAction {
    /// Show the Monitor's live contrast percent (and saved value, when any).
    Get {
        monitor_id: String,
        #[arg(long)]
        json: bool,
    },
    /// Set (and save) the Monitor's contrast percent `0..=100`.
    Set {
        monitor_id: String,
        #[arg(value_parser = clap::value_parser!(u8).range(0..=100))]
        percent: u8,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum GrayscaleArg {
    #[value(name = "on", alias = "true")]
    On,
    #[value(name = "off", alias = "false")]
    Off,
    #[value(name = "toggle")]
    Toggle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum HotkeyActionArg {
    #[value(name = "toggle_pause", alias = "toggle-pause")]
    TogglePause,
    #[value(name = "temp_warmer", alias = "temp-warmer")]
    TempWarmer,
    #[value(name = "temp_cooler", alias = "temp-cooler")]
    TempCooler,
    #[value(name = "brightness_up", alias = "brightness-up")]
    BrightnessUp,
    #[value(name = "brightness_down", alias = "brightness-down")]
    BrightnessDown,
    #[value(name = "toggle_window", alias = "toggle-window")]
    ToggleWindow,
    #[value(name = "reset_offset", alias = "reset-offset")]
    ResetOffset,
    #[value(name = "quick_profile_cycle", alias = "quick-profile-cycle")]
    QuickProfileCycle,
    #[value(name = "activate_profile", alias = "activate-profile")]
    ActivateProfile,
    #[value(name = "turn_off_displays", alias = "turn-off-displays")]
    TurnOffDisplays,
    #[value(name = "toggle_grayscale", alias = "toggle-grayscale")]
    ToggleGrayscale,
}

impl From<HotkeyActionArg> for HotkeyAction {
    fn from(value: HotkeyActionArg) -> Self {
        match value {
            HotkeyActionArg::TogglePause => Self::TogglePause,
            HotkeyActionArg::TempWarmer => Self::TempWarmer,
            HotkeyActionArg::TempCooler => Self::TempCooler,
            HotkeyActionArg::BrightnessUp => Self::BrightnessUp,
            HotkeyActionArg::BrightnessDown => Self::BrightnessDown,
            HotkeyActionArg::ToggleWindow => Self::ToggleWindow,
            HotkeyActionArg::ResetOffset => Self::ResetOffset,
            HotkeyActionArg::QuickProfileCycle => Self::QuickProfileCycle,
            HotkeyActionArg::ActivateProfile => Self::ActivateProfile,
            HotkeyActionArg::TurnOffDisplays => Self::TurnOffDisplays,
            HotkeyActionArg::ToggleGrayscale => Self::ToggleGrayscale,
        }
    }
}

#[derive(Debug, Subcommand)]
pub(crate) enum HotkeyActionSub {
    /// List all 11 Hotkey Binding slots and any active OS conflict/parse errors.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Normalize, validate, and bind a global hotkey combination to an action slot.
    Set {
        #[arg(value_enum)]
        action: HotkeyActionArg,
        combo: String,
        #[arg(long)]
        json: bool,
    },
    /// Clear a Hotkey Binding slot (`""`).
    Clear {
        #[arg(value_enum)]
        action: HotkeyActionArg,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum ConfigAction {
    /// Fetch and print the full persisted daemon configuration.
    Get {
        #[arg(long)]
        json: bool,
    },
    /// Atomically apply an RFC 7396 JSON Merge Patch via `update_config`.
    #[command(group(
        ArgGroup::new("patch_source")
            .required(true)
            .multiple(false)
            .args(["json", "file"])
    ))]
    Patch {
        /// Inline JSON Merge Patch object.
        #[arg(long, value_name = "JSON", conflicts_with = "file")]
        json: Option<String>,
        /// Path to a JSON Merge Patch file (or `-` to read from stdin).
        #[arg(long, value_name = "PATH", conflicts_with = "json")]
        file: Option<PathBuf>,
        /// Print raw JSON response (`status` + `config`) instead of a human summary.
        #[arg(long = "output-json", alias = "json-output")]
        output_json: bool,
    },
}

pub(crate) fn resolve_ipc_pipe_name_from(env_val: Option<&OsStr>) -> String {
    env_val
        .and_then(|v| v.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(|| IPC_PIPE_NAME.to_string(), ToOwned::to_owned)
}

/// Maps `profile <name> [--minutes <n>]` to its IPC command (#58): timed
/// activation when minutes are given, plain apply otherwise.
/// Maps `vcp <monitor> <code> [percent]` to its IPC command (#67):
/// a value-less invocation reads live, a value writes guarded-interactive.
fn vcp_command(monitor: &str, code: u8, value: Option<u8>) -> LumosCommand {
    match value {
        Some(percent) => LumosCommand::SetGenericVcp(SetGenericVcpParams {
            monitor_id: monitor.to_owned(),
            code,
            percent,
            interactive: true,
        }),
        None => LumosCommand::GetGenericVcp(GetGenericVcpParams {
            monitor_id: monitor.to_owned(),
            code,
        }),
    }
}

fn handle_cli_vcp(monitor: String, code_raw: String, value: Option<u8>, json: bool) -> ExitCode {
    let Some(code) = lumos_core::color_backend::parse_vcp_code_hex(&code_raw) else {
        return fail_cli_error(
            format!("invalid VCP code '{code_raw}' (expected hex in 0x01..=0xFF, e.g. 0x62)"),
            json,
            ExitCode::from(2),
        );
    };
    let code = code as u8;
    let pipe_name = resolve_ipc_pipe_name();
    let mut session = match connect_session(&pipe_name) {
        Ok(session) => session,
        Err(code) => return code,
    };
    let is_get = value.is_none();
    let result = match session_call(
        &mut session,
        &pipe_name,
        vcp_command(&monitor, code, value),
        json,
    ) {
        Ok(value) => value,
        Err(code) => return code,
    };
    if json {
        return print_json_pretty(&result);
    }
    if is_get {
        println!(
            "{} VCP {}: raw {} ({}%, range {}..={})",
            result["monitor_id"].as_str().unwrap_or(&monitor),
            result["code_hex"].as_str().unwrap_or("0x??"),
            result["raw"],
            result["percent"],
            result["min"],
            result["max"],
        );
    } else {
        println!(
            "Queued VCP {} = {}% on {}",
            result["code_hex"].as_str().unwrap_or("0x??"),
            result["percent"],
            result["monitor_id"].as_str().unwrap_or(&monitor),
        );
    }
    ExitCode::SUCCESS
}

/// `grayscale [on|off|toggle]`: flips the persisted runtime toggle (#73)
/// via the same validated config-patch path as the Flyout/hotkey.
fn handle_cli_grayscale(state: Option<GrayscaleArg>, json: bool) -> ExitCode {
    let pipe_name = resolve_ipc_pipe_name();
    let mut session = match connect_session(&pipe_name) {
        Ok(session) => session,
        Err(code) => return code,
    };
    let enabled = match state {
        Some(GrayscaleArg::On) => true,
        Some(GrayscaleArg::Off) => false,
        Some(GrayscaleArg::Toggle) | None => match fetch_status(&mut session, &pipe_name, json) {
            Ok(status) => !status.grayscale_enabled,
            Err(code) => return code,
        },
    };
    let result = match session_call(
        &mut session,
        &pipe_name,
        LumosCommand::UpdateConfig(UpdateConfigParams {
            patch: lumos_core::config_intent::build_grayscale_patch(enabled),
        }),
        json,
    ) {
        Ok(value) => value,
        Err(code) => return code,
    };
    if json {
        return print_json_pretty(&result);
    }
    println!(
        "Grayscale {} (SDR/GDI displays only; HDR/ACM unchanged).",
        if enabled { "on" } else { "off" }
    );
    ExitCode::SUCCESS
}

/// Maps `monitor pause <id> [--minutes n|--until-sunrise|--clear]` to its
/// IPC command (#75): indefinite when no mode flag is given, mirroring the
/// global `pause` verb.
fn monitor_pause_command(
    monitor_id: &str,
    minutes: Option<u32>,
    until_sunrise: bool,
    clear: bool,
) -> LumosCommand {
    let mode = if clear {
        PauseMode::None
    } else if until_sunrise {
        PauseMode::UntilSunrise
    } else if let Some(m) = minutes {
        PauseMode::Minutes(m)
    } else {
        PauseMode::Indefinite
    };
    LumosCommand::SetMonitorPause(SetMonitorPauseParams {
        monitor_id: monitor_id.to_owned(),
        mode,
    })
}

fn profile_command(name: &str, minutes: Option<u32>) -> LumosCommand {
    match minutes {
        Some(m) => LumosCommand::SetTimedProfile(SetTimedProfileParams {
            name: name.to_owned(),
            minutes: m,
        }),
        None => LumosCommand::ApplyProfile(ApplyProfileParams {
            name: name.to_owned(),
        }),
    }
}

pub(crate) fn resolve_ipc_pipe_name() -> String {
    resolve_ipc_pipe_name_from(std::env::var_os(IPC_PIPE_ENV_VAR).as_deref())
}

pub(crate) fn handle_cli(action: CliAction) -> ExitCode {
    match action {
        CliAction::Monitors { json } => handle_cli_monitors(json),
        CliAction::Profiles { action } => handle_cli_profiles(action),
        CliAction::Rule { action } => handle_cli_rule(action),
        CliAction::Monitor { action } => handle_cli_monitor(action),
        CliAction::Als { action } => handle_cli_als(action),
        CliAction::Lights { action } => handle_cli_lights(action),
        CliAction::Hotkey { action } => handle_cli_hotkey(action),
        CliAction::Config { action } => handle_cli_config(action),
        CliAction::Events { json } => handle_cli_events(json),
        CliAction::Status { json } => run_status_cmd(LumosCommand::GetStatus, json, false),
        CliAction::Pause {
            minutes,
            until_sunrise,
            json,
        } => {
            let mode = if until_sunrise {
                PauseMode::UntilSunrise
            } else if let Some(m) = minutes {
                PauseMode::Minutes(m)
            } else {
                PauseMode::Indefinite
            };
            run_status_cmd(LumosCommand::SetPause(SetPauseParams { mode }), json, false)
        }
        CliAction::Auto { json } => run_status_cmd(LumosCommand::ReturnToAuto, json, false),
        CliAction::Grayscale { state, json } => handle_cli_grayscale(state, json),
        CliAction::Set {
            monitor,
            kelvin,
            sw_brightness,
            hw_brightness,
            commit_hardware,
            json,
        } => {
            if kelvin.is_none() && sw_brightness.is_none() && hw_brightness.is_none() {
                eprintln!(
                    "Error: `lumos cli set` requires at least one of --kelvin, --sw-brightness, or --hw-brightness."
                );
                return ExitCode::from(2);
            }
            run_status_cmd(
                LumosCommand::SetOverride(SetOverrideParams {
                    monitor_id: monitor,
                    kelvin,
                    sw_brightness,
                    hw_brightness,
                    commit_hardware,
                }),
                json,
                false,
            )
        }
        CliAction::Profile {
            name,
            minutes,
            json,
        } => run_status_cmd(profile_command(&name, minutes), json, false),
        CliAction::Shutdown { json } => run_status_cmd(LumosCommand::Shutdown, json, true),
        CliAction::Vcp {
            monitor,
            code,
            value,
            json,
        } => handle_cli_vcp(monitor, code, value, json),
    }
}

fn connect_session(pipe_name: &str) -> Result<SyncPipeClient, ExitCode> {
    SyncPipeClient::connect(pipe_name, IPC_TIMEOUT).map_err(|err| {
        eprintln!("Failed to communicate with Lumos daemon on {pipe_name}: {err}");
        ExitCode::FAILURE
    })
}

fn session_call(
    session: &mut SyncPipeClient,
    pipe_name: &str,
    cmd: LumosCommand,
    json_output: bool,
) -> Result<Value, ExitCode> {
    let resp = session.call(cmd).map_err(|err| {
        eprintln!("Failed to communicate with Lumos daemon on {pipe_name}: {err}");
        ExitCode::FAILURE
    })?;

    if let Some(err) = resp.error {
        print_rpc_error(&err, json_output);
        return Err(ExitCode::FAILURE);
    }

    Ok(resp.result.unwrap_or(Value::Null))
}

fn print_rpc_error(err: &RpcError, json_output: bool) {
    if json_output {
        let payload = serde_json::to_string_pretty(err).unwrap_or_else(|_| err.message.clone());
        println!("{payload}");
    } else {
        eprintln!("Daemon RPC error ({}): {}", err.code, err.message);
    }
}

fn print_json_pretty<T: Serialize>(value: &T) -> ExitCode {
    match serde_json::to_string_pretty(value) {
        Ok(text) => {
            println!("{text}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("Failed to serialize response: {err}");
            ExitCode::FAILURE
        }
    }
}

fn fetch_config(
    session: &mut SyncPipeClient,
    pipe_name: &str,
    json_output: bool,
) -> Result<LumosConfig, ExitCode> {
    let val = session_call(session, pipe_name, LumosCommand::GetConfig, json_output)?;
    serde_json::from_value(val).map_err(|err| {
        eprintln!("Failed to parse daemon config: {err}");
        ExitCode::FAILURE
    })
}

fn fetch_status(
    session: &mut SyncPipeClient,
    pipe_name: &str,
    json_output: bool,
) -> Result<DaemonStatus, ExitCode> {
    let val = session_call(session, pipe_name, LumosCommand::GetStatus, json_output)?;
    serde_json::from_value(val).map_err(|err| {
        eprintln!("Failed to parse daemon status: {err}");
        ExitCode::FAILURE
    })
}

fn fail_cli_error(message: impl Into<String>, json_output: bool, code: ExitCode) -> ExitCode {
    let msg = message.into();
    if json_output {
        print_rpc_error(
            &RpcError {
                code: RPC_INVALID_PARAMS,
                message: msg,
                data: None,
            },
            true,
        );
    } else {
        eprintln!("Error: {msg}");
    }
    code
}

pub(crate) fn parse_rgb_triplet(raw: &str) -> Result<[f32; 3], String> {
    let parts: Vec<&str> = raw.split(',').collect();
    if parts.len() != 3 {
        return Err(format!(
            "expected 3 comma-separated RGB gains in 0.0..=1.0 (got '{raw}')"
        ));
    }
    let mut rgb = [1.0f32; 3];
    for (idx, part) in parts.iter().enumerate() {
        let v: f32 = part
            .trim()
            .parse()
            .map_err(|_| format!("invalid RGB channel '{}' in '{raw}'", part.trim()))?;
        if !v.is_finite() || !(0.0..=1.0).contains(&v) {
            return Err(format!(
                "RGB channel {} ({v}) must be finite and within 0.0..=1.0",
                ["r", "g", "b"][idx]
            ));
        }
        rgb[idx] = v;
    }
    Ok(rgb)
}

pub(crate) fn parse_rgb_gain_percent(raw: &str) -> Result<[u8; 3], String> {
    let parts: Vec<&str> = raw.split(',').collect();
    if parts.len() != 3 {
        return Err(format!(
            "expected 3 comma-separated RGB gain percents in 0..=100 (got '{raw}')"
        ));
    }
    let mut out = [0u8; 3];
    for (idx, part) in parts.iter().enumerate() {
        let v: u32 = part
            .trim()
            .parse()
            .map_err(|_| format!("invalid RGB gain percent '{}' in '{raw}'", part.trim()))?;
        if v > 100 {
            return Err(format!(
                "RGB gain percent '{}' in '{raw}' must be within 0..=100",
                part.trim()
            ));
        }
        out[idx] = v as u8;
    }
    Ok(out)
}

/// Parses a discrete VCP value (#66): `0x`-prefixed hex or decimal.
pub(crate) fn parse_discrete_vcp_value(raw: &str) -> Result<u8, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("discrete VCP value cannot be empty".to_owned());
    }
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        return u8::from_str_radix(hex, 16)
            .map_err(|_| format!("discrete VCP value '{raw}' must be within 0..=255"));
    }
    trimmed
        .parse::<u32>()
        .ok()
        .and_then(|v| u8::try_from(v).ok())
        .ok_or_else(|| format!("discrete VCP value '{raw}' must be within 0..=255"))
}

/// Parses an input-source (`0x60`) value (#66): numeric forms via
/// [`parse_discrete_vcp_value`], otherwise a standard label
/// (`hdmi-1`, `displayport-2`, `usb-c`, ...).
pub(crate) fn parse_input_source_value(raw: &str) -> Result<u8, String> {
    if let Ok(value) = parse_discrete_vcp_value(raw) {
        return Ok(value);
    }
    lumos_core::color_backend::input_source_from_label(raw).ok_or_else(|| {
        format!(
            "input source '{raw}' is not a value in 0..=255 or a standard label (hdmi-1, hdmi-2, displayport-1, displayport-2, usb-c)"
        )
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiscreteCliKind {
    Input,
    Preset,
}

impl DiscreteCliKind {
    const fn noun(self) -> &'static str {
        match self {
            Self::Input => "input",
            Self::Preset => "colour preset",
        }
    }

    fn value_label(self, value: u8) -> String {
        match self {
            Self::Input => lumos_core::color_backend::input_source_label(value),
            Self::Preset => lumos_core::color_backend::color_preset_label(value),
        }
    }
}

/// Handles `monitor input|preset <id> [--set VALUE]` (#66) over the daemon
/// IPC: a guarded one-shot panel verb, never a config patch.
fn handle_cli_discrete(
    kind: DiscreteCliKind,
    monitor_id: &str,
    set: Option<String>,
    json: bool,
) -> ExitCode {
    let trimmed_id = monitor_id.trim();
    if trimmed_id.is_empty() {
        return fail_cli_error("Monitor ID cannot be empty.", json, ExitCode::from(2));
    }
    let set_value = match (&kind, &set) {
        (DiscreteCliKind::Input, Some(raw)) => match parse_input_source_value(raw) {
            Ok(v) => Some(v),
            Err(msg) => return fail_cli_error(msg, json, ExitCode::from(2)),
        },
        (DiscreteCliKind::Preset, Some(raw)) => match parse_discrete_vcp_value(raw) {
            Ok(v) => Some(v),
            Err(msg) => return fail_cli_error(msg, json, ExitCode::from(2)),
        },
        _ => None,
    };

    let pipe_name = resolve_ipc_pipe_name();
    let mut session = match connect_session(&pipe_name) {
        Ok(s) => s,
        Err(code) => return code,
    };
    match set_value {
        None => {
            let command = match kind {
                DiscreteCliKind::Input => LumosCommand::GetInputSource(GetInputSourceParams {
                    monitor_id: trimmed_id.to_owned(),
                }),
                DiscreteCliKind::Preset => LumosCommand::GetColorPreset(GetColorPresetParams {
                    monitor_id: trimmed_id.to_owned(),
                }),
            };
            let payload = match session_call(&mut session, &pipe_name, command, json) {
                Ok(v) => v,
                Err(code) => return code,
            };
            let response: GetDiscreteVcpResponse = match serde_json::from_value(payload) {
                Ok(r) => r,
                Err(err) => {
                    return fail_cli_error(
                        format!("Failed to parse daemon response: {err}"),
                        json,
                        ExitCode::FAILURE,
                    );
                }
            };
            if json {
                return print_json_pretty(&response);
            }
            let valid = if response.valid_values.is_empty() {
                "no valid values reported (set unavailable)".to_owned()
            } else {
                let listed: Vec<String> = response
                    .valid_values
                    .iter()
                    .map(|v| format!("{} (0x{v:02X})", kind.value_label(*v)))
                    .collect();
                format!("valid: {}", listed.join(", "))
            };
            println!(
                "Monitor {} {}: {} (0x{:02X}); {}",
                response.monitor_id,
                kind.noun(),
                response.label,
                response.value,
                valid
            );
            ExitCode::SUCCESS
        }
        Some(value) => {
            let command = match kind {
                DiscreteCliKind::Input => LumosCommand::SetInputSource(SetInputSourceParams {
                    monitor_id: trimmed_id.to_owned(),
                    value,
                }),
                DiscreteCliKind::Preset => LumosCommand::SetColorPreset(SetColorPresetParams {
                    monitor_id: trimmed_id.to_owned(),
                    value,
                }),
            };
            let payload = match session_call(&mut session, &pipe_name, command, json) {
                Ok(v) => v,
                Err(code) => return code,
            };
            let response: SetDiscreteVcpResponse = match serde_json::from_value(payload) {
                Ok(r) => r,
                Err(err) => {
                    return fail_cli_error(
                        format!("Failed to parse daemon response: {err}"),
                        json,
                        ExitCode::FAILURE,
                    );
                }
            };
            if json {
                return print_json_pretty(&response);
            }
            println!(
                "Monitor {} {} set to {} (0x{:02X}): {}",
                response.monitor_id,
                kind.noun(),
                response.label,
                response.value,
                response.status
            );
            ExitCode::SUCCESS
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct ProfileCatalogEntry {
    name: String,
    builtin: bool,
    overridden: bool,
    active: bool,
    referencing_apps: Vec<String>,
    kelvin: u32,
    software_brightness: u8,
    hardware_brightness: Option<u8>,
    tint_rgb: Option<[f32; 3]>,
}

fn extract_active_manual_profile(status: Option<&DaemonStatus>) -> Option<String> {
    match &status?.active_source {
        OverrideSource::ManualProfile { name } | OverrideSource::TimedProfile { name }
            if !name.is_empty() =>
        {
            Some(name.clone())
        }
        _ => None,
    }
}

fn build_profile_catalog(
    config: &LumosConfig,
    status: Option<&DaemonStatus>,
) -> Vec<ProfileCatalogEntry> {
    let active_name = extract_active_manual_profile(status);
    let mut entries = Vec::with_capacity(BUILTIN_PROFILE_NAMES.len() + config.profiles.len());

    for &builtin in &BUILTIN_PROFILE_NAMES {
        let Some(prof) = config
            .resolve_profile(builtin)
            .or_else(|| default_builtin_profile(builtin))
        else {
            continue;
        };
        let active = active_name
            .as_deref()
            .is_some_and(|a| canonical_builtin_profile_name(a) == Some(builtin));
        entries.push(ProfileCatalogEntry {
            name: builtin.to_owned(),
            builtin: true,
            overridden: config.is_builtin_profile_overridden(builtin),
            active,
            referencing_apps: config.referencing_apps_for_profile(builtin),
            kelvin: prof.kelvin,
            software_brightness: prof.software_brightness,
            hardware_brightness: prof.hardware_brightness,
            tint_rgb: prof.tint_rgb,
        });
    }

    for (name, prof) in &config.profiles {
        if canonical_builtin_profile_name(name).is_some() {
            continue;
        }
        let active = active_name
            .as_deref()
            .is_some_and(|a| a.trim().eq_ignore_ascii_case(name));
        entries.push(ProfileCatalogEntry {
            name: name.clone(),
            builtin: false,
            overridden: false,
            active,
            referencing_apps: config.referencing_apps_for_profile(name),
            kelvin: prof.kelvin,
            software_brightness: prof.software_brightness,
            hardware_brightness: prof.hardware_brightness,
            tint_rgb: prof.tint_rgb,
        });
    }

    entries
}

fn format_profile_summary(entry: &ProfileCatalogEntry) -> String {
    let kind = if entry.builtin {
        if entry.overridden {
            "built-in, overridden"
        } else {
            "built-in"
        }
    } else {
        "custom"
    };
    let active_tag = if entry.active { " [active]" } else { "" };
    let hw_part = entry
        .hardware_brightness
        .map_or_else(String::new, |hw| format!(" | hw={hw}%"));
    let tint_part = entry.tint_rgb.map_or_else(String::new, |[r, g, b]| {
        format!(" | tint=({r:.2},{g:.2},{b:.2})")
    });
    let refs_part = if entry.referencing_apps.is_empty() {
        String::new()
    } else {
        format!(" | rules=[{}]", entry.referencing_apps.join(", "))
    };
    format!(
        "{} [{}]{} | {}K | sw={}%{}{}{}",
        entry.name,
        kind,
        active_tag,
        entry.kelvin,
        entry.software_brightness,
        hw_part,
        tint_part,
        refs_part
    )
}

/// Environment opt-out for the CLI custom-MHC2 self-spawn, used by integration tests
/// so exercising `profiles set`/`monitor set` never triggers a real UAC elevation.
pub(crate) const LUMOS_NO_CUSTOM_MHC2_INSTALL_ENV: &str = "LUMOS_NO_CUSTOM_MHC2_INSTALL";

/// Pure plan for installing a composed custom `.icm` profile after a successful
/// daemon patch. The CLI arguments are the exact self-spawn spec the Dashboard
/// install path uses (`lumos --install-custom-mhc2 <spec>`; the child performs the
/// direct install and elevates itself on access-denied, mirroring `ensure_elevated`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CustomMhc2InstallPlan {
    pub key: CustomMhc2Key,
}

impl CustomMhc2InstallPlan {
    #[must_use]
    pub fn filename(self) -> String {
        self.key.filename()
    }

    #[must_use]
    pub fn spec(self) -> String {
        self.key.to_cli_spec()
    }

    #[must_use]
    pub fn cli_args(self) -> [String; 2] {
        ["--install-custom-mhc2".to_owned(), self.spec()]
    }
}

/// Composed-key plan for a Preset Profile save, mirroring the coordinator
/// (`profile tint_rgb x Monitor Custom Tint`, sw shifted by `brightness_offset`)
/// via the same helper the Dashboard Profiles tab uses.
fn plan_custom_mhc2_install_for_profile(
    status: Option<&DaemonStatus>,
    config: &LumosConfig,
    profile: &ProfileConfig,
    is_installed: impl Fn(&str) -> bool,
) -> Option<CustomMhc2InstallPlan> {
    let key = lumos_ui::profiles_tab::custom_mhc2_key_needing_install_with(
        status,
        Some(config),
        profile,
        is_installed,
    )?;
    Some(CustomMhc2InstallPlan { key })
}

/// Composed-key plan for a Monitor Custom Tint save, mirroring the Dashboard
/// Displays-tab helper (`needed_custom_mhc2_key`): `None` for SDR/non-MHC2
/// monitors, disabled tint, or a tint that already equals the expected output.
fn plan_custom_mhc2_install_for_monitor(
    monitor: &MonitorStatus,
    config: &LumosConfig,
    is_installed: impl Fn(&str) -> bool,
) -> Option<CustomMhc2InstallPlan> {
    let key = lumos_ui::displays_tab::needed_custom_mhc2_key(monitor, config, None)?;
    if is_installed(&key.filename()) {
        None
    } else {
        Some(CustomMhc2InstallPlan { key })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CliCustomMhc2InstallOutcome {
    Installed,
    Failed(String),
    Skipped(String),
}

/// Spawns the current executable with `--install-custom-mhc2 <spec>` so the elevated
/// install helper runs exactly as from the Dashboard. The
/// `LUMOS_NO_CUSTOM_MHC2_INSTALL` env opt-out returns a `Skipped` outcome without
/// spawning (test safety: never trigger real UAC).
///
/// Stdio handling branches on the caller's output mode:
/// - Human mode (`json_output == false`): stdio is inherited, so the helper's own
///   progress/error lines (including any interactive UAC feedback) flow straight
///   to the terminal as today.
/// - JSON mode (`json_output == true`): stdout/stderr are piped and captured via
///   `output()`. The child's stdout is discarded (never forwarded to our stdout,
///   which would corrupt the JSON payload printed afterwards); its stderr is
///   forwarded to our stderr only, keeping diagnostics off stdout. Success/failure
///   is reflected in the `custom_mhc2_install` JSON field from the exit status.
fn invoke_custom_mhc2_install(
    plan: &CustomMhc2InstallPlan,
    json_output: bool,
) -> CliCustomMhc2InstallOutcome {
    if std::env::var_os(LUMOS_NO_CUSTOM_MHC2_INSTALL_ENV).is_some_and(|v| !v.is_empty() && v != "0")
    {
        return CliCustomMhc2InstallOutcome::Skipped(format!(
            "custom MHC2 install skipped because {LUMOS_NO_CUSTOM_MHC2_INSTALL_ENV} is set"
        ));
    }
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(err) => {
            return CliCustomMhc2InstallOutcome::Failed(format!(
                "failed to locate current executable for custom MHC2 install: {err}"
            ));
        }
    };
    if json_output {
        return match std::process::Command::new(exe)
            .args(plan.cli_args())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .output()
        {
            Ok(output) => {
                // Captured stdout is discarded so stdout stays machine-readable JSON;
                // stderr diagnostics go to stderr only (never stdout).
                let _ = std::io::stderr().write_all(&output.stderr);
                if output.status.success() {
                    CliCustomMhc2InstallOutcome::Installed
                } else {
                    CliCustomMhc2InstallOutcome::Failed(format!(
                        "custom MHC2 install helper exited with {}",
                        output.status
                    ))
                }
            }
            Err(err) => CliCustomMhc2InstallOutcome::Failed(format!(
                "failed to spawn custom MHC2 install helper: {err}"
            )),
        };
    }
    match std::process::Command::new(exe)
        .args(plan.cli_args())
        .status()
    {
        Ok(status) if status.success() => CliCustomMhc2InstallOutcome::Installed,
        Ok(status) => CliCustomMhc2InstallOutcome::Failed(format!(
            "custom MHC2 install helper exited with {status}"
        )),
        Err(err) => CliCustomMhc2InstallOutcome::Failed(format!(
            "failed to spawn custom MHC2 install helper: {err}"
        )),
    }
}

fn custom_mhc2_install_json(
    plan: &CustomMhc2InstallPlan,
    outcome: &CliCustomMhc2InstallOutcome,
) -> Value {
    let (attempted, success, outcome_name, detail) = match outcome {
        CliCustomMhc2InstallOutcome::Installed => (true, true, "installed", Value::Null),
        CliCustomMhc2InstallOutcome::Failed(detail) => {
            (true, false, "failed", Value::String(detail.clone()))
        }
        CliCustomMhc2InstallOutcome::Skipped(detail) => {
            (false, false, "skipped", Value::String(detail.clone()))
        }
    };
    json!({
        "filename": plan.filename(),
        "spec": plan.spec(),
        "args": plan.cli_args(),
        "attempted": attempted,
        "success": success,
        "outcome": outcome_name,
        "detail": detail,
    })
}

/// Human-readable hint for a non-success outcome (`None` when installed).
fn custom_mhc2_install_note(
    plan: &CustomMhc2InstallPlan,
    outcome: &CliCustomMhc2InstallOutcome,
) -> Option<String> {
    match outcome {
        CliCustomMhc2InstallOutcome::Installed => None,
        CliCustomMhc2InstallOutcome::Failed(detail) => Some(format!(
            "custom MHC2 profile '{}' could not be installed: {detail}; install it from the Dashboard Displays/Profiles tab.",
            plan.filename()
        )),
        CliCustomMhc2InstallOutcome::Skipped(detail) => Some(format!(
            "custom tint profile '{}' is not installed for HDR/ACM displays ({detail}).",
            plan.filename()
        )),
    }
}

fn handle_cli_profiles(action: ProfilesAction) -> ExitCode {
    let pipe_name = resolve_ipc_pipe_name();
    match action {
        ProfilesAction::List { json } => {
            let mut session = match connect_session(&pipe_name) {
                Ok(s) => s,
                Err(code) => return code,
            };
            let cfg = match fetch_config(&mut session, &pipe_name, json) {
                Ok(c) => c,
                Err(code) => return code,
            };
            let status = match fetch_status(&mut session, &pipe_name, json) {
                Ok(s) => s,
                Err(code) => return code,
            };
            let active_profile = extract_active_manual_profile(Some(&status));
            let catalog = build_profile_catalog(&cfg, Some(&status));
            if json {
                return print_json_pretty(&json!({
                    "active_profile": active_profile,
                    "profiles": catalog,
                }));
            }
            for entry in &catalog {
                println!("- {}", format_profile_summary(entry));
            }
            ExitCode::SUCCESS
        }
        ProfilesAction::Show { name, json } => {
            let mut session = match connect_session(&pipe_name) {
                Ok(s) => s,
                Err(code) => return code,
            };
            let cfg = match fetch_config(&mut session, &pipe_name, json) {
                Ok(c) => c,
                Err(code) => return code,
            };
            let status = match fetch_status(&mut session, &pipe_name, json) {
                Ok(s) => s,
                Err(code) => return code,
            };
            let catalog = build_profile_catalog(&cfg, Some(&status));
            let target_canon = canonical_builtin_profile_name(&name);
            let found = catalog.into_iter().find(|entry| {
                if let Some(canon) = target_canon {
                    entry.name == canon
                } else {
                    entry.name.eq_ignore_ascii_case(name.trim())
                }
            });
            let Some(entry) = found else {
                return fail_cli_error(
                    format!("Profile '{}' was not found.", name.trim()),
                    json,
                    ExitCode::FAILURE,
                );
            };
            if json {
                print_json_pretty(&entry)
            } else {
                println!("{}", format_profile_summary(&entry));
                ExitCode::SUCCESS
            }
        }
        ProfilesAction::Set {
            name,
            kelvin,
            sw_brightness,
            hw_brightness,
            clear_hw_brightness,
            tint_rgb,
            clear_tint,
            json,
        } => {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                return fail_cli_error("Profile name cannot be empty.", json, ExitCode::from(2));
            }
            if trimmed.eq_ignore_ascii_case("auto") {
                return fail_cli_error(
                    "'auto' is reserved for Return to Auto.",
                    json,
                    ExitCode::from(2),
                );
            }
            let parsed_tint = match tint_rgb {
                Some(raw) => match parse_rgb_triplet(&raw) {
                    Ok(rgb) => Some(rgb),
                    Err(msg) => return fail_cli_error(msg, json, ExitCode::from(2)),
                },
                None => None,
            };
            let any_change = kelvin.is_some()
                || sw_brightness.is_some()
                || hw_brightness.is_some()
                || clear_hw_brightness
                || parsed_tint.is_some()
                || clear_tint;
            if !any_change {
                return fail_cli_error(
                    "Specify at least one property (--kelvin, --sw-brightness, --hw-brightness, --clear-hw-brightness, --tint-rgb, or --clear-tint).",
                    json,
                    ExitCode::from(2),
                );
            }

            let mut session = match connect_session(&pipe_name) {
                Ok(s) => s,
                Err(code) => return code,
            };
            let cfg = match fetch_config(&mut session, &pipe_name, json) {
                Ok(c) => c,
                Err(code) => return code,
            };

            let canon_builtin = canonical_builtin_profile_name(trimmed);
            let target_key = if let Some(canon) = canon_builtin {
                canon.to_owned()
            } else if let Some(existing_key) = cfg
                .profiles
                .keys()
                .find(|k| k.trim().eq_ignore_ascii_case(trimmed))
            {
                existing_key.clone()
            } else {
                trimmed.to_owned()
            };

            let mut next_profile = if let Some(existing) = cfg.resolve_profile(&target_key) {
                existing
            } else {
                let Some(initial_kelvin) = kelvin else {
                    return fail_cli_error(
                        format!(
                            "Creating new profile '{target_key}' requires --kelvin (1000..=10000)."
                        ),
                        json,
                        ExitCode::from(2),
                    );
                };
                ProfileConfig {
                    kelvin: initial_kelvin,
                    software_brightness: 100,
                    hardware_brightness: None,
                    tint_rgb: None,
                    hardware_rgb_gain: None,
                    pinned_to_tray: false,
                }
            };

            if let Some(k) = kelvin {
                next_profile.kelvin = k;
            }
            if let Some(sw) = sw_brightness {
                next_profile.software_brightness = sw;
            }
            if clear_hw_brightness {
                next_profile.hardware_brightness = None;
            } else if let Some(hw) = hw_brightness {
                next_profile.hardware_brightness = Some(hw);
            }
            if clear_tint {
                next_profile.tint_rgb = None;
            } else if let Some(rgb) = parsed_tint {
                next_profile.tint_rgb = Some(rgb);
            }

            let patch = lumos_core::config_intent::build_save_profile_patch(
                &cfg,
                Some(&target_key),
                &target_key,
                &next_profile,
            );

            let result = match session_call(
                &mut session,
                &pipe_name,
                LumosCommand::UpdateConfig(UpdateConfigParams { patch }),
                json,
            ) {
                Ok(v) => v,
                Err(code) => return code,
            };

            let updated_status = result
                .get("status")
                .and_then(|v| serde_json::from_value::<DaemonStatus>(v.clone()).ok());
            let updated_cfg = result
                .get("config")
                .and_then(|v| serde_json::from_value::<LumosConfig>(v.clone()).ok())
                .unwrap_or(cfg);
            // CLI parity with the Dashboard profile save: after the successful daemon
            // patch, install the composed custom `.icm` via the elevated self-spawn.
            let install_plan = plan_custom_mhc2_install_for_profile(
                updated_status.as_ref(),
                &updated_cfg,
                &next_profile,
                is_mhc2_profile_installed,
            );
            let install_outcome = install_plan
                .as_ref()
                .map(|plan| invoke_custom_mhc2_install(plan, json));
            let hint = match (&install_plan, &install_outcome) {
                (Some(plan), Some(outcome)) => custom_mhc2_install_note(plan, outcome),
                _ => None,
            };

            if json {
                let mut payload = json!({
                    "name": target_key,
                    "builtin": canon_builtin.is_some(),
                    "profile": next_profile,
                    "status": result.get("status").cloned().unwrap_or(Value::Null),
                    "config": result.get("config").cloned().unwrap_or(Value::Null),
                });
                if let (Some(plan), Some(outcome)) = (&install_plan, &install_outcome) {
                    payload["custom_mhc2_install"] = custom_mhc2_install_json(plan, outcome);
                }
                if let Some(h) = hint {
                    payload["custom_mhc2_hint"] = Value::String(h);
                }
                return print_json_pretty(&payload);
            }

            println!(
                "Saved profile '{}' ({}K, sw={}%{}{}).",
                target_key,
                next_profile.kelvin,
                next_profile.software_brightness,
                next_profile
                    .hardware_brightness
                    .map_or_else(String::new, |hw| format!(", hw={hw}%")),
                next_profile
                    .tint_rgb
                    .map_or_else(String::new, |[r, g, b]| format!(
                        ", tint=({r:.2},{g:.2},{b:.2})"
                    )),
            );
            if let (Some(plan), Some(CliCustomMhc2InstallOutcome::Installed)) =
                (&install_plan, &install_outcome)
            {
                println!("Installed custom MHC2 profile '{}'.", plan.filename());
            }
            if let Some(h) = hint {
                println!("Hint: {h}");
            }
            ExitCode::SUCCESS
        }
        ProfilesAction::Delete { name, json } => {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                return fail_cli_error("Profile name cannot be empty.", json, ExitCode::from(2));
            }

            let mut session = match connect_session(&pipe_name) {
                Ok(s) => s,
                Err(code) => return code,
            };
            let cfg = match fetch_config(&mut session, &pipe_name, json) {
                Ok(c) => c,
                Err(code) => return code,
            };

            // Canonical Dashboard semantics: built-ins cannot be deleted and
            // referenced profiles are blocked (lumos-core config-intent).
            let patch = match lumos_core::config_intent::build_delete_profile_patch(&cfg, trimmed) {
                Ok(patch) => patch,
                Err(msg) => return fail_cli_error(msg, json, ExitCode::FAILURE),
            };
            let deleted_name = cfg
                .profiles
                .keys()
                .find(|k| k.trim().eq_ignore_ascii_case(trimmed))
                .cloned()
                .unwrap_or_else(|| trimmed.to_owned());
            let result = match session_call(
                &mut session,
                &pipe_name,
                LumosCommand::UpdateConfig(UpdateConfigParams { patch }),
                json,
            ) {
                Ok(v) => v,
                Err(code) => return code,
            };

            if json {
                return print_json_pretty(&json!({
                    "deleted": deleted_name,
                    "status": result.get("status").cloned().unwrap_or(Value::Null),
                    "config": result.get("config").cloned().unwrap_or(Value::Null),
                }));
            }

            println!("Deleted profile '{deleted_name}'.");
            ExitCode::SUCCESS
        }
    }
}

fn handle_cli_rule(action: RuleAction) -> ExitCode {
    let pipe_name = resolve_ipc_pipe_name();
    match action {
        RuleAction::List { json } => {
            let mut session = match connect_session(&pipe_name) {
                Ok(s) => s,
                Err(code) => return code,
            };
            let cfg = match fetch_config(&mut session, &pipe_name, json) {
                Ok(c) => c,
                Err(code) => return code,
            };
            if json {
                return print_json_pretty(&json!({
                    "pause_on_fullscreen": cfg.automation.pause_on_fullscreen,
                    "app_rules": cfg.app_rules,
                }));
            }
            if cfg.app_rules.is_empty() {
                println!("No app rules configured.");
            } else {
                for rule in &cfg.app_rules {
                    match rule.action {
                        AppRuleAction::Pause => println!("- {} -> pause", rule.process_name),
                        AppRuleAction::Profile => println!(
                            "- {} -> profile:{}",
                            rule.process_name,
                            rule.profile_name.as_deref().unwrap_or("")
                        ),
                    }
                }
            }
            ExitCode::SUCCESS
        }
        RuleAction::Set {
            process,
            action,
            profile,
            json,
        } => {
            let Some(process_name) = normalize_executable_name(&process) else {
                return fail_cli_error(
                    "Invalid executable name; provide e.g. `Code.exe` or `vlc`.",
                    json,
                    ExitCode::from(2),
                );
            };
            if action == RuleActionArg::Pause && profile.is_some() {
                return fail_cli_error(
                    "--profile is only valid with --action profile.",
                    json,
                    ExitCode::from(2),
                );
            }

            let mut session = match connect_session(&pipe_name) {
                Ok(s) => s,
                Err(code) => return code,
            };
            let cfg = match fetch_config(&mut session, &pipe_name, json) {
                Ok(c) => c,
                Err(code) => return code,
            };

            let (rule_action, resolved_profile) = match action {
                RuleActionArg::Pause => (AppRuleAction::Pause, None),
                RuleActionArg::Profile => {
                    let raw_prof = profile.as_deref().unwrap_or("").trim();
                    if raw_prof.is_empty() {
                        return fail_cli_error(
                            "--profile requires a non-empty Preset Profile name.",
                            json,
                            ExitCode::from(2),
                        );
                    }
                    let canonical = if let Some(canon) = canonical_builtin_profile_name(raw_prof) {
                        canon.to_owned()
                    } else if let Some(existing_key) = cfg
                        .profiles
                        .keys()
                        .find(|k| k.trim().eq_ignore_ascii_case(raw_prof))
                    {
                        existing_key.clone()
                    } else {
                        return fail_cli_error(
                            format!("Preset Profile '{raw_prof}' does not exist."),
                            json,
                            ExitCode::from(2),
                        );
                    };
                    (AppRuleAction::Profile, Some(canonical))
                }
            };

            let updated_rules = lumos_core::config_intent::upsert_app_rule(
                &cfg.app_rules,
                &process_name,
                rule_action,
                resolved_profile.as_deref(),
            )
            .expect("process name was normalized above");

            let patch = lumos_core::config_intent::build_app_rules_patch(&updated_rules);
            let result = match session_call(
                &mut session,
                &pipe_name,
                LumosCommand::UpdateConfig(UpdateConfigParams { patch }),
                json,
            ) {
                Ok(v) => v,
                Err(code) => return code,
            };

            if json {
                return print_json_pretty(&json!({
                    "rule": {
                        "process_name": process_name,
                        "action": rule_action,
                        "profile_name": resolved_profile,
                    },
                    "status": result.get("status").cloned().unwrap_or(Value::Null),
                    "config": result.get("config").cloned().unwrap_or(Value::Null),
                }));
            }

            match resolved_profile {
                Some(prof) => println!("Bound app rule: {process_name} -> profile:{prof}."),
                None => println!("Bound app rule: {process_name} -> pause."),
            }
            ExitCode::SUCCESS
        }
        RuleAction::Remove { process, json } => {
            let trimmed = process.trim();
            if trimmed.is_empty() {
                return fail_cli_error("Executable name cannot be empty.", json, ExitCode::from(2));
            }
            let normalized = normalize_executable_name(trimmed);

            let mut session = match connect_session(&pipe_name) {
                Ok(s) => s,
                Err(code) => return code,
            };
            let cfg = match fetch_config(&mut session, &pipe_name, json) {
                Ok(c) => c,
                Err(code) => return code,
            };

            let remove_target = normalized.unwrap_or_else(|| trimmed.to_owned());
            let remaining =
                lumos_core::config_intent::remove_app_rule(&cfg.app_rules, &remove_target);
            let removed: Vec<String> = cfg
                .app_rules
                .iter()
                .filter(|rule| {
                    remaining
                        .iter()
                        .all(|kept| !kept.process_name.eq_ignore_ascii_case(&rule.process_name))
                })
                .map(|rule| rule.process_name.clone())
                .collect();

            if removed.is_empty() {
                return fail_cli_error(
                    format!("App rule for '{trimmed}' was not found."),
                    json,
                    ExitCode::FAILURE,
                );
            }

            let patch = lumos_core::config_intent::build_app_rules_patch(&remaining);
            let result = match session_call(
                &mut session,
                &pipe_name,
                LumosCommand::UpdateConfig(UpdateConfigParams { patch }),
                json,
            ) {
                Ok(v) => v,
                Err(code) => return code,
            };

            if json {
                return print_json_pretty(&json!({
                    "removed": removed,
                    "status": result.get("status").cloned().unwrap_or(Value::Null),
                    "config": result.get("config").cloned().unwrap_or(Value::Null),
                }));
            }

            println!("Removed app rule(s): {}.", removed.join(", "));
            ExitCode::SUCCESS
        }
    }
}

#[derive(Debug, Serialize)]
struct MergedMonitorView {
    id: String,
    friendly_name: String,
    connected: bool,
    is_primary: bool,
    hdr_active: bool,
    acm_active: bool,
    color_mode: &'static str,
    supports_ddcci: bool,
    supports_wmi_brightness: bool,
    current_kelvin: u32,
    software_brightness: f32,
    hardware_brightness: Option<u8>,
    override_source: OverrideSource,
    active_backend: ColorBackendKind,
    sync_with_master: bool,
    kelvin_offset: i32,
    brightness_offset: i32,
    backend_override: BackendOverride,
    custom_tint: CustomTintConfig,
    hardware_rgb_gain: RgbGainPercent,
    /// User rename override from config (`""` = none; `friendly_name`
    /// above already applies rename precedence).
    display_name: String,
    /// Hidden monitors stay listed here, flagged (#49).
    hidden: bool,
    skip_auto_apply: bool,
    block_ddcci: bool,
    connection_type: String,
    /// Parsed DDC/CI capabilities (#63) when a probe has landed.
    ddc_capabilities: Option<DdcCapabilities>,
    /// Saved DDC contrast percent from config (`None` = never edited, #65).
    hardware_contrast_percent: Option<u8>,
    /// Last known live/applied contrast percent from daemon status (#65).
    live_contrast_percent: Option<u8>,
    /// Last-known current input source (`0x60`, #66); `None` until a
    /// discrete read/write through Lumos succeeded.
    input_source: Option<u8>,
    /// Last-known current colour preset (`0x14`, #66).
    color_preset: Option<u8>,
    /// Seconds until this Monitor's own Pause expires (#75); `None` when
    /// not per-monitor paused or paused indefinitely.
    pause_remaining_secs: Option<u64>,
    /// Per-Monitor ALS opt-in + endpoints from config (#87).
    als_enabled: bool,
    als_dark_lux: f32,
    als_bright_lux: f32,
    als_min_brightness_percent: u8,
    als_max_brightness_percent: u8,
    /// Live ALS mapping from daemon status (#87): active tier flag and
    /// mapped percent (display-mode preview included).
    als_active: bool,
    als_mapped_percent: Option<f64>,
}

/// Builds the daemon-backed merged monitor view: live status merged with
/// persisted per-monitor config, with rename precedence routed through
/// [`MonitorConfig::effective_display_name`] (#49).
fn build_merged_monitor_view(mon: &MonitorStatus, cfg: &LumosConfig) -> MergedMonitorView {
    let default_cfg = MonitorConfig::default();
    let mc = cfg.monitors.get(&mon.id).unwrap_or(&default_cfg);
    MergedMonitorView {
        id: mon.id.clone(),
        friendly_name: mc.effective_display_name(&mon.friendly_name, &mon.id),
        connected: true,
        is_primary: mon.is_primary,
        hdr_active: mon.hdr_active,
        acm_active: mon.acm_active,
        color_mode: mon.color_mode().label(),
        supports_ddcci: mon.supports_ddcci,
        supports_wmi_brightness: mon.supports_wmi_brightness,
        current_kelvin: mon.current_kelvin,
        software_brightness: mon.software_brightness,
        hardware_brightness: mon.hardware_brightness,
        override_source: mon.override_source.clone(),
        active_backend: mon.active_backend,
        sync_with_master: mc.sync_with_master,
        kelvin_offset: mc.kelvin_offset,
        brightness_offset: mc.brightness_offset,
        backend_override: mc.backend_override,
        custom_tint: mc.custom_tint.clone(),
        hardware_rgb_gain: mc.hardware_rgb_gain,
        display_name: mc.display_name.clone(),
        hidden: mon.hidden || mc.hidden,
        skip_auto_apply: mc.skip_auto_apply,
        block_ddcci: mc.block_ddcci,
        connection_type: mon.connection_type.clone(),
        ddc_capabilities: mon.ddc_capabilities.clone(),
        hardware_contrast_percent: mc.hardware_contrast_percent,
        live_contrast_percent: mon.hardware_contrast_percent,
        input_source: mon.input_source,
        color_preset: mon.color_preset,
        pause_remaining_secs: mon.pause_remaining_secs,
        als_enabled: mc.als_enabled,
        als_dark_lux: mc.als_dark_lux,
        als_bright_lux: mc.als_bright_lux,
        als_min_brightness_percent: mc.als_min_brightness_percent,
        als_max_brightness_percent: mc.als_max_brightness_percent,
        als_active: mon.als_active,
        als_mapped_percent: mon.als_mapped_percent,
    }
}

/// Builds the same merged view for the backend-direct `cli monitors` path
/// from a topology [`lumos_display::MonitorInfo`]: live kelvin/brightness
/// fields are placeholders (the backend path reports topology/hardware
/// directly), while the config-merged fields (effective display name,
/// rename, hidden/skip/block flags, connection) match the daemon path.
fn backend_direct_merged_view(
    info: &lumos_display::MonitorInfo,
    hardware_brightness: Option<u8>,
    connection_type: Option<String>,
    cfg: &LumosConfig,
) -> MergedMonitorView {
    let synthetic = MonitorStatus {
        id: info.id.0.clone(),
        friendly_name: info.friendly_name.clone(),
        is_primary: info.is_primary,
        hdr_active: info.hdr_active,
        acm_active: info.acm_active,
        supports_ddcci: info.supports_ddcci,
        supports_wmi_brightness: info.supports_wmi_brightness,
        current_kelvin: 0,
        software_brightness: 1.0,
        hardware_brightness,
        override_source: OverrideSource::Scheduled,
        rgb_gain_capabilities: None,
        ddc_capabilities: info.ddc_capabilities.clone(),
        hardware_contrast_percent: None,
        input_source: None,
        color_preset: None,
        active_backend: ColorBackendKind::None,
        hidden: false,
        connection_type: connection_type.unwrap_or_default(),
        bounds: MonitorBounds {
            left: info.bounds.left,
            top: info.bounds.top,
            right: info.bounds.right,
            bottom: info.bounds.bottom,
        },
        generic_vcp_features: cfg
            .monitors
            .get(&info.id.0)
            .map(|c| c.generic_vcp_features.clone())
            .unwrap_or_default(),
        generic_vcp_values: Vec::new(),
        brightness_vcp: cfg.monitors.get(&info.id.0).and_then(|c| c.brightness_vcp),
        pause_remaining_secs: None,
        als_active: false,
        als_mapped_percent: None,
    };
    build_merged_monitor_view(&synthetic, cfg)
}

#[derive(Debug, Serialize)]
struct OfflineMonitorConfig<'a> {
    id: &'a str,
    #[serde(flatten)]
    config: &'a MonitorConfig,
}

fn backend_override_str(backend: BackendOverride) -> &'static str {
    match backend {
        BackendOverride::Auto => "auto",
        BackendOverride::Gdi => "gdi",
        BackendOverride::Mhc2 => "mhc2",
        BackendOverride::Disabled => "disabled",
    }
}

fn monitor_mhc2_hint(
    mon: Option<&MonitorStatus>,
    mon_cfg: &MonitorConfig,
    status: Option<&DaemonStatus>,
) -> Option<String> {
    // Probe the lumos-core Color Backend decision with availability assumed,
    // so the hint matches the coordinator's route intent.
    let uses_mhc2 = select_color_backend(ColorBackendFacts {
        hdr_active: mon.is_some_and(|m| m.hdr_active),
        acm_active: mon.is_some_and(|m| m.acm_active),
        backend_override: mon_cfg.backend_override,
        mhc2_available: true,
        monitor_disabled: false,
    }) == ColorBackendKind::Mhc2;
    if !uses_mhc2 {
        return None;
    }
    let bank_installed = status.is_some_and(|s| s.hdr_profiles_installed);
    if !bank_installed {
        return Some(
            "HDR/ACM MHC2 profile bank is not installed; run `lumos --setup-hdr` to enable MHC2 color calibration."
                .to_owned(),
        );
    }
    if mon_cfg.custom_tint.enabled {
        return Some(
            "Custom Tint enabled on an MHC2/HDR display; if the exact tint+brightness .icm is not installed yet, click Install Custom MHC2 in the Dashboard Displays tab."
                .to_owned(),
        );
    }
    None
}

fn handle_cli_als(action: AlsAction) -> ExitCode {
    match action {
        AlsAction::Show { json } => handle_cli_als_show(json),
        AlsAction::Set {
            mode,
            smoothing_secs,
            stale_secs,
            json,
        } => handle_cli_als_set(mode, smoothing_secs, stale_secs, json),
    }
}

/// Builds the merged `als show` view: persisted `[als]` settings plus
/// live sensor facts from status, with per-Monitor ALS endpoints (#87).
fn build_als_show_view(cfg: &LumosConfig, status: &DaemonStatus) -> Value {
    let als = status.als.as_ref();
    let default_mc = MonitorConfig::default();
    let monitors: Vec<Value> = status
        .monitors
        .iter()
        .map(|mon| {
            let mc = cfg.monitors.get(&mon.id).unwrap_or(&default_mc);
            json!({
                "id": mon.id,
                "als_enabled": mc.als_enabled,
                "als_dark_lux": mc.als_dark_lux,
                "als_bright_lux": mc.als_bright_lux,
                "als_min_brightness_percent": mc.als_min_brightness_percent,
                "als_max_brightness_percent": mc.als_max_brightness_percent,
                "als_active": mon.als_active,
                "als_mapped_percent": mon.als_mapped_percent,
            })
        })
        .collect();
    json!({
        "mode": cfg.als.mode.as_str(),
        "smoothing_secs": cfg.als.smoothing_secs,
        "stale_secs": cfg.als.stale_secs,
        "sensor_available": als.map(|a| a.sensor_available).unwrap_or(false),
        "sensor_source": als.and_then(|a| a.sensor_source.clone()),
        "raw_lux": als.and_then(|a| a.raw_lux),
        "smoothed_lux": als.and_then(|a| a.smoothed_lux),
        "sample_age_secs": als.map(|a| a.sample_age_secs),
        "monitors": monitors,
    })
}

fn handle_cli_als_show(json: bool) -> ExitCode {
    let pipe_name = resolve_ipc_pipe_name();
    let mut session = match connect_session(&pipe_name) {
        Ok(s) => s,
        Err(code) => return code,
    };
    let status = match fetch_status(&mut session, &pipe_name, json) {
        Ok(s) => s,
        Err(code) => return code,
    };
    let cfg = match fetch_config(&mut session, &pipe_name, json) {
        Ok(c) => c,
        Err(code) => return code,
    };

    if json {
        return print_json_pretty(&build_als_show_view(&cfg, &status));
    }

    let als = status.als.as_ref();
    let sensor = match als {
        Some(a) if a.sensor_available => "available",
        Some(_) => "unavailable",
        None => "unknown (older daemon)",
    };
    let source = als.and_then(|a| a.sensor_source.as_deref()).unwrap_or("-");
    let lux = |v: Option<f64>| v.map_or_else(|| "n/a".to_owned(), |x| format!("{x:.1}"));
    let age = als
        .map(|a| a.sample_age_secs)
        .map_or_else(|| "n/a".to_owned(), |x| format!("{x}s"));
    println!(
        "ALS mode={} smoothing={}s stale={}s sensor={} source={} raw_lux={} smoothed_lux={} sample_age={}",
        cfg.als.mode.as_str(),
        cfg.als.smoothing_secs,
        cfg.als.stale_secs,
        sensor,
        source,
        lux(als.and_then(|a| a.raw_lux)),
        lux(als.and_then(|a| a.smoothed_lux)),
        age,
    );
    let default_mc = MonitorConfig::default();
    for mon in &status.monitors {
        let mc = cfg.monitors.get(&mon.id).unwrap_or(&default_mc);
        let mapped = mon
            .als_mapped_percent
            .map_or_else(|| "n/a".to_owned(), |v| format!("{v:.0}%"));
        println!(
            "  - {}: als_enabled={} dark_lux={:.1} bright_lux={:.1} min_brightness={}% max_brightness={}% active={} mapped={}",
            mon.id,
            mc.als_enabled,
            mc.als_dark_lux,
            mc.als_bright_lux,
            mc.als_min_brightness_percent,
            mc.als_max_brightness_percent,
            mon.als_active,
            mapped,
        );
    }
    ExitCode::SUCCESS
}

fn handle_cli_als_set(
    mode: Option<AlsModeArg>,
    smoothing_secs: Option<u32>,
    stale_secs: Option<u32>,
    json: bool,
) -> ExitCode {
    if mode.is_none() && smoothing_secs.is_none() && stale_secs.is_none() {
        return fail_cli_error(
            "Specify at least one setting (--mode, --smoothing-secs, or --stale-secs).",
            json,
            ExitCode::from(2),
        );
    }
    let pipe_name = resolve_ipc_pipe_name();
    let mut session = match connect_session(&pipe_name) {
        Ok(s) => s,
        Err(code) => return code,
    };
    let cfg = match fetch_config(&mut session, &pipe_name, json) {
        Ok(c) => c,
        Err(code) => return code,
    };
    let patch = lumos_core::config_intent::build_als_config_patch(
        &cfg.als,
        mode.map(Into::into),
        smoothing_secs,
        stale_secs,
    );
    let result = match session_call(
        &mut session,
        &pipe_name,
        LumosCommand::UpdateConfig(UpdateConfigParams { patch }),
        json,
    ) {
        Ok(v) => v,
        Err(code) => return code,
    };
    if json {
        return print_json_pretty(&result);
    }
    let updated = result
        .get("config")
        .and_then(|v| serde_json::from_value::<LumosConfig>(v.clone()).ok());
    match updated {
        Some(c) => println!(
            "ALS mode={} smoothing={}s stale={}s.",
            c.als.mode.as_str(),
            c.als.smoothing_secs,
            c.als.stale_secs
        ),
        None => println!("ALS updated."),
    }
    ExitCode::SUCCESS
}

fn handle_cli_lights(action: LightsAction) -> ExitCode {
    match action {
        LightsAction::List { json } => handle_cli_lights_view(json, LightsViewKind::List),
        LightsAction::Status { json } => handle_cli_lights_view(json, LightsViewKind::Status),
        LightsAction::Show { target, json } => handle_cli_lights_show(target, json),
        LightsAction::Enable {
            target,
            master,
            json,
        } => handle_cli_lights_set_enabled(target, master, true, json),
        LightsAction::Disable {
            target,
            master,
            json,
        } => handle_cli_lights_set_enabled(target, master, false, json),
        LightsAction::Sync { json } => handle_cli_lights_sync(json),
        LightsAction::Pair { target, host, json } => handle_cli_lights_pair(target, host, json),
        LightsAction::Remove { target, json } => handle_cli_lights_remove(target, json),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LightsViewKind {
    List,
    Status,
}

/// Builds the secret-free per-target view (#92): config shape (endpoint,
/// per-light options) merged with live worker status. Secret fields are
/// exposed only as `token_configured` / `secret_configured` booleans.
fn build_lights_target_view(cfg: &LumosConfig, status: &DaemonStatus, name: &str) -> Option<Value> {
    use lumos_core::smart_lighting::SmartTargetConfig;
    let target = cfg.smart_lighting.targets.get(name)?;
    let live = status
        .smart_lighting
        .targets
        .iter()
        .find(|t| t.name == name);
    // Secret-configured truth (#92): a Hue target in validated config
    // necessarily holds a token (daemon validation + pairing RPC), so
    // `token_configured` is true by invariant. Webhook secrets are
    // stripped from `get_config`, so configured-ness is known only from
    // a non-empty bearer in a local config or the daemon's
    // `secret_configured` status flag; otherwise it is `null` (unknown,
    // never rendered) rather than a false "none".
    let (kind, endpoint, token_configured, secret_configured, lights): (
        &str,
        String,
        bool,
        Value,
        Vec<Value>,
    ) = match target {
        SmartTargetConfig::Hue(t) => {
            let lights = t
                .lights
                .iter()
                .map(|l| {
                    let runtime = live.and_then(|s| s.hue_lights.iter().find(|h| h.id == l.id));
                    json!({
                        "id": l.id,
                        "name": runtime.map(|r| r.name.clone()),
                        "enabled": l.enabled,
                        "dusk_to_dawn": l.dusk_to_dawn,
                        "recalibration": {
                            "min_percent": l.recalibration.min_percent,
                            "max_percent": l.recalibration.max_percent,
                        },
                        "reachable": runtime.map(|r| r.reachable),
                        "color_temperature_capable": runtime.map(|r| r.color_temperature_capable),
                    })
                })
                .collect();
            ("hue", t.host.clone(), true, json!(true), lights)
        }
        SmartTargetConfig::Wled(t) => (
            "wled",
            t.host.clone(),
            false,
            json!(false),
            vec![json!({
                "id": t.light.id,
                "enabled": t.light.enabled,
                "dusk_to_dawn": t.light.dusk_to_dawn,
                "recalibration": {
                    "min_percent": t.light.recalibration.min_percent,
                    "max_percent": t.light.recalibration.max_percent,
                },
            })],
        ),
        SmartTargetConfig::Webhook(t) => (
            "webhook",
            t.url.clone(),
            false,
            match live {
                Some(l) => json!(l.credentials_configured),
                None if !t.bearer_secret.trim().is_empty() => json!(true),
                None => Value::Null,
            },
            Vec::new(),
        ),
    };
    Some(json!({
        "name": name,
        "kind": kind,
        "enabled": target.enabled(),
        "endpoint": endpoint,
        "token_configured": token_configured,
        "secret_configured": secret_configured,
        "lights": lights,
        "last_send_at": live.and_then(|t| t.last_send_at.clone()),
        "last_error": live.and_then(|t| t.last_error.clone()),
        "backed_off_until": live.and_then(|t| t.backed_off_until.clone()),
        "backed_off_reason": live.and_then(|t| t.backed_off_reason.clone()),
        "hue_lights": live.map(|t| serde_json::to_value(&t.hue_lights).unwrap_or(Value::Null)).unwrap_or_else(|| json!([])),
    }))
}

/// `lights list|--json` view: every configured target, secret-free (#92).
fn build_lights_view(cfg: &LumosConfig, status: &DaemonStatus) -> Value {
    let targets: Vec<Value> = cfg
        .smart_lighting
        .targets
        .keys()
        .filter_map(|name| build_lights_target_view(cfg, status, name))
        .collect();
    lights_root_view(cfg, status, targets)
}

/// `lights status --json` view (#92): master/timing plus per-target live
/// status only — built from `DaemonStatus`, secret-free by construction
/// (asserted in tests).
fn build_lights_status_view(cfg: &LumosConfig, status: &DaemonStatus) -> Value {
    let targets: Vec<Value> = status
        .smart_lighting
        .targets
        .iter()
        .map(|t| {
            json!({
                "name": t.name,
                "kind": t.kind,
                "enabled": t.enabled,
                "secret_configured": t.credentials_configured,
                "last_send_at": t.last_send_at,
                "last_error": t.last_error,
                "backed_off_until": t.backed_off_until,
                "backed_off_reason": t.backed_off_reason,
            })
        })
        .collect();
    lights_root_view(cfg, status, targets)
}

fn lights_root_view(cfg: &LumosConfig, status: &DaemonStatus, targets: Vec<Value>) -> Value {
    json!({
        "enabled": cfg.smart_lighting.enabled,
        "worker_enabled": status.smart_lighting.enabled,
        "send_interval_secs": cfg.smart_lighting.send_interval_secs,
        "backoff_minutes": cfg.smart_lighting.backoff_minutes,
        "poll_interval_secs": cfg.smart_lighting.poll_interval_secs,
        "targets": targets,
    })
}

/// `lights show <target> --json` view: the single-target object, or JSON
/// null when the target does not exist (callers surface the error).
fn build_lights_show_view(cfg: &LumosConfig, status: &DaemonStatus, name: &str) -> Value {
    build_lights_target_view(cfg, status, name).unwrap_or(Value::Null)
}

/// Human rendering of a lights view (#92): secrets masked as
/// `<redacted>`/`<none>`, back-off reason+expiry and errors visible.
fn format_lights_human(view: &Value) -> String {
    let mut out = String::new();
    let enabled = view["enabled"].as_bool().unwrap_or(false);
    out.push_str(&format!(
        "Smart lighting: {} (send_interval={}s backoff={}m poll={}s)\n",
        if enabled { "on" } else { "off" },
        view["send_interval_secs"],
        view["backoff_minutes"],
        view["poll_interval_secs"],
    ));
    let targets: Vec<Value> = if let Some(arr) = view["targets"].as_array() {
        arr.clone()
    } else if view.get("name").is_some() {
        vec![view.clone()]
    } else {
        Vec::new()
    };
    if targets.is_empty() {
        out.push_str("  (no targets configured)\n");
        return out;
    }
    for t in &targets {
        let secret = if t["token_configured"].as_bool() == Some(true) {
            "token=<redacted>"
        } else if t["secret_configured"].as_bool() == Some(true) {
            "secret=<redacted>"
        } else if t["kind"] == "hue" {
            "token=<none>"
        } else if t["kind"] == "webhook" {
            // Unknown via IPC (daemon never sends the secret): masked,
            // never claimed absent.
            "secret=<masked>"
        } else {
            "secret=n/a"
        };
        out.push_str(&format!(
            "  - {} ({}) enabled={} endpoint={} {}\n",
            t["name"].as_str().unwrap_or("?"),
            t["kind"].as_str().unwrap_or("?"),
            t["enabled"].as_bool().unwrap_or(false),
            t["endpoint"].as_str().unwrap_or("-"),
            secret,
        ));
        if let Some(v) = t["last_send_at"].as_str() {
            out.push_str(&format!("      last_send={v}\n"));
        }
        if let Some(v) = t["last_error"].as_str() {
            out.push_str(&format!("      last_error={v}\n"));
        }
        match (
            t["backed_off_reason"].as_str(),
            t["backed_off_until"].as_str(),
        ) {
            (Some(reason), Some(until)) => {
                out.push_str(&format!("      backed_off: {reason} until {until}\n"));
            }
            (None, Some(until)) => out.push_str(&format!("      backed_off until {until}\n")),
            (Some(reason), None) => out.push_str(&format!("      backed_off: {reason}\n")),
            (None, None) => {}
        }
        if let Some(lights) = t["lights"].as_array() {
            for l in lights {
                out.push_str(&format!(
                    "      light {} enabled={} dusk_to_dawn={} recalibration={}..={}%\n",
                    l["id"].as_str().unwrap_or("main"),
                    l["enabled"].as_bool().unwrap_or(false),
                    l["dusk_to_dawn"].as_bool().unwrap_or(false),
                    l["recalibration"]["min_percent"],
                    l["recalibration"]["max_percent"],
                ));
            }
        }
    }
    out
}

fn fetch_lights_cfg_status(
    session: &mut SyncPipeClient,
    pipe_name: &str,
    json: bool,
) -> Result<(LumosConfig, DaemonStatus), ExitCode> {
    let status = fetch_status(session, pipe_name, json)?;
    let cfg = fetch_config(session, pipe_name, json)?;
    Ok((cfg, status))
}

fn handle_cli_lights_view(json: bool, kind: LightsViewKind) -> ExitCode {
    let pipe_name = resolve_ipc_pipe_name();
    let mut session = match connect_session(&pipe_name) {
        Ok(s) => s,
        Err(code) => return code,
    };
    let (cfg, status) = match fetch_lights_cfg_status(&mut session, &pipe_name, json) {
        Ok(v) => v,
        Err(code) => return code,
    };
    let view = match kind {
        LightsViewKind::List => build_lights_view(&cfg, &status),
        LightsViewKind::Status => build_lights_status_view(&cfg, &status),
    };
    if json {
        return print_json_pretty(&view);
    }
    print!("{}", format_lights_human(&view));
    ExitCode::SUCCESS
}

fn handle_cli_lights_show(target: String, json: bool) -> ExitCode {
    let pipe_name = resolve_ipc_pipe_name();
    let mut session = match connect_session(&pipe_name) {
        Ok(s) => s,
        Err(code) => return code,
    };
    let (cfg, status) = match fetch_lights_cfg_status(&mut session, &pipe_name, json) {
        Ok(v) => v,
        Err(code) => return code,
    };
    let view = build_lights_show_view(&cfg, &status, target.trim());
    if view.is_null() {
        return fail_cli_error(
            format!("smart-lighting target '{target}' not found"),
            json,
            ExitCode::from(2),
        );
    }
    if json {
        return print_json_pretty(&view);
    }
    // Show renders inside a root-shaped view so the header stays uniform.
    let root = json!({
        "enabled": cfg.smart_lighting.enabled,
        "send_interval_secs": cfg.smart_lighting.send_interval_secs,
        "backoff_minutes": cfg.smart_lighting.backoff_minutes,
        "poll_interval_secs": cfg.smart_lighting.poll_interval_secs,
        "targets": [view],
    });
    print!("{}", format_lights_human(&root));
    ExitCode::SUCCESS
}

/// Maps `lights enable|disable [--master|<target>]` to its config patch
/// (#92): a deep-merge partial patch, so only the flag changes and the
/// daemon re-validates the merged config (incl. local endpoints).
fn lights_set_enabled_command(master: bool, target: Option<&str>, enabled: bool) -> LumosCommand {
    let patch = if master {
        json!({ "smart_lighting": { "enabled": enabled } })
    } else {
        let name = target.unwrap_or_default();
        json!({ "smart_lighting": { "targets": { name: { "enabled": enabled } } } })
    };
    LumosCommand::UpdateConfig(UpdateConfigParams { patch })
}

fn handle_cli_lights_set_enabled(
    target: Option<String>,
    master: bool,
    enabled: bool,
    json: bool,
) -> ExitCode {
    if !master
        && target
            .as_deref()
            .map(str::trim)
            .unwrap_or_default()
            .is_empty()
    {
        return fail_cli_error(
            "Specify a target name or --master.",
            json,
            ExitCode::from(2),
        );
    }
    let pipe_name = resolve_ipc_pipe_name();
    let mut session = match connect_session(&pipe_name) {
        Ok(s) => s,
        Err(code) => return code,
    };
    if !master {
        let cfg = match fetch_config(&mut session, &pipe_name, json) {
            Ok(c) => c,
            Err(code) => return code,
        };
        let name = target.as_deref().unwrap_or_default().trim();
        if !cfg.smart_lighting.targets.contains_key(name) {
            return fail_cli_error(
                format!("smart-lighting target '{name}' not found"),
                json,
                ExitCode::from(2),
            );
        }
    }
    let result = match session_call(
        &mut session,
        &pipe_name,
        lights_set_enabled_command(master, target.as_deref().map(str::trim), enabled),
        json,
    ) {
        Ok(v) => v,
        Err(code) => return code,
    };
    if json {
        return print_json_pretty(&result);
    }
    if master {
        println!("Smart lighting {}", if enabled { "on" } else { "off" });
    } else {
        println!(
            "Smart-lighting target '{}' {}",
            target.as_deref().unwrap_or_default().trim(),
            if enabled { "enabled" } else { "disabled" }
        );
    }
    ExitCode::SUCCESS
}

fn handle_cli_lights_sync(json: bool) -> ExitCode {
    let pipe_name = resolve_ipc_pipe_name();
    let mut session = match connect_session(&pipe_name) {
        Ok(s) => s,
        Err(code) => return code,
    };
    let result = match session_call(
        &mut session,
        &pipe_name,
        LumosCommand::SyncSmartLights,
        json,
    ) {
        Ok(v) => v,
        Err(code) => return code,
    };
    if json {
        return print_json_pretty(&result);
    }
    if result["status"] == "disabled" {
        println!(
            "Smart lighting is disabled; enable it first ({})",
            result["detail"].as_str().unwrap_or("disabled")
        );
    } else {
        println!("Smart lights sync queued.");
    }
    ExitCode::SUCCESS
}

fn handle_cli_lights_pair(target: String, host: String, json: bool) -> ExitCode {
    let target = target.trim().to_owned();
    let host = host.trim().to_owned();
    if target.is_empty() || host.is_empty() {
        return fail_cli_error(
            "Pair requires a target name and a Bridge host.",
            json,
            ExitCode::from(2),
        );
    }
    if !lumos_core::smart_lighting::is_local_endpoint_host(&host) {
        return fail_cli_error(
            format!("Bridge host '{host}' must be a local destination"),
            json,
            ExitCode::from(2),
        );
    }
    if !json {
        println!("Press the link button on your Hue Bridge now (waiting for pairing)...");
    }
    let pipe_name = resolve_ipc_pipe_name();
    let mut session = match connect_session(&pipe_name) {
        Ok(s) => s,
        Err(code) => return code,
    };
    let result = match session_call(
        &mut session,
        &pipe_name,
        LumosCommand::PairHueBridge(PairHueBridgeParams {
            target: target.clone(),
            host,
        }),
        json,
    ) {
        Ok(v) => v,
        Err(code) => return code,
    };
    if json {
        return print_json_pretty(&result);
    }
    let count = result["lights"].as_array().map_or(0, Vec::len);
    println!(
        "Hue Bridge '{target}' paired (token stored locally, masked as <redacted>); {count} light(s) reported."
    );
    if let Some(err) = result["list_error"].as_str() {
        println!("Note: listing lights after pairing failed: {err}");
    }
    ExitCode::SUCCESS
}

fn handle_cli_lights_remove(target: String, json: bool) -> ExitCode {
    let name = target.trim().to_owned();
    if name.is_empty() {
        return fail_cli_error("Remove requires a target name.", json, ExitCode::from(2));
    }
    let pipe_name = resolve_ipc_pipe_name();
    let mut session = match connect_session(&pipe_name) {
        Ok(s) => s,
        Err(code) => return code,
    };
    let cfg = match fetch_config(&mut session, &pipe_name, json) {
        Ok(c) => c,
        Err(code) => return code,
    };
    let Some(existing) = cfg.smart_lighting.targets.get(&name) else {
        return fail_cli_error(
            format!("smart-lighting target '{name}' not found"),
            json,
            ExitCode::from(2),
        );
    };
    let is_hue = matches!(
        existing,
        lumos_core::smart_lighting::SmartTargetConfig::Hue(_)
    );
    // Hue removal goes through the daemon RPC so the bridge-side user is
    // deleted best-effort and the local token with it (#90/#92); other
    // kinds are removed by merge-patch null, deleting the local secret.
    let command = if is_hue {
        LumosCommand::RemoveHueBridge(RemoveHueBridgeParams {
            target: name.clone(),
        })
    } else {
        LumosCommand::UpdateConfig(UpdateConfigParams {
            patch: lumos_core::config_intent::build_smart_target_remove_patch(&name),
        })
    };
    let result = match session_call(&mut session, &pipe_name, command, json) {
        Ok(v) => v,
        Err(code) => return code,
    };
    if json {
        return print_json_pretty(&result);
    }
    println!("Removed smart-lighting target '{name}' (local secret deleted).");
    ExitCode::SUCCESS
}

fn handle_cli_monitor(action: MonitorAction) -> ExitCode {
    let pipe_name = resolve_ipc_pipe_name();
    match action {
        MonitorAction::List { json } => {
            let mut session = match connect_session(&pipe_name) {
                Ok(s) => s,
                Err(code) => return code,
            };
            let status = match fetch_status(&mut session, &pipe_name, json) {
                Ok(s) => s,
                Err(code) => return code,
            };
            let cfg = match fetch_config(&mut session, &pipe_name, json) {
                Ok(c) => c,
                Err(code) => return code,
            };

            let views: Vec<MergedMonitorView> = status
                .monitors
                .iter()
                .map(|mon| build_merged_monitor_view(mon, &cfg))
                .collect();

            let offline_configs: Vec<OfflineMonitorConfig<'_>> = cfg
                .monitors
                .iter()
                .filter(|(id, _)| !status.monitors.iter().any(|m| &m.id == *id))
                .map(|(id, config)| OfflineMonitorConfig { id, config })
                .collect();

            if json {
                return print_json_pretty(&json!({
                    "extended_gamma_unlocked": status.extended_gamma_unlocked,
                    "hdr_profiles_installed": status.hdr_profiles_installed,
                    "monitors": views,
                    "offline_configs": offline_configs,
                }));
            }

            println!(
                "Monitors (hdr_profiles={}, extended_gamma={}):",
                status.hdr_profiles_installed, status.extended_gamma_unlocked
            );
            if views.is_empty() {
                println!("  (no active monitors connected)");
            } else {
                for m in &views {
                    let primary = if m.is_primary { " [primary]" } else { "" };
                    let hw = m
                        .hardware_brightness
                        .map_or_else(|| "n/a".to_string(), |v| format!("{v}%"));
                    let tint = if m.custom_tint.enabled {
                        format!(
                            "on({:.2},{:.2},{:.2})",
                            m.custom_tint.r, m.custom_tint.g, m.custom_tint.b
                        )
                    } else {
                        "off".to_string()
                    };
                    let flags: Vec<&str> = [
                        m.hidden.then_some("hidden"),
                        m.skip_auto_apply.then_some("skip_auto_apply"),
                        m.block_ddcci.then_some("block_ddcci"),
                        m.als_enabled.then_some("als"),
                    ]
                    .into_iter()
                    .flatten()
                    .collect();
                    let flags = if flags.is_empty() {
                        "-".to_owned()
                    } else {
                        flags.join(",")
                    };
                    println!(
                        "  - {} ({}){} | flags={} | conn={} | mode={} hdr={} acm={} | active_backend={} override={} | sync={} | offsets=({:+}K,{:+}%) | tint={} | rgb_gain=({},{},{}) | {}K sw={:.0}% hw={} | {}",
                        m.id,
                        m.friendly_name,
                        primary,
                        flags,
                        if m.connection_type.trim().is_empty() {
                            "Unknown"
                        } else {
                            m.connection_type.as_str()
                        },
                        m.color_mode,
                        m.hdr_active,
                        m.acm_active,
                        m.active_backend.as_str(),
                        backend_override_str(m.backend_override),
                        m.sync_with_master,
                        m.kelvin_offset,
                        m.brightness_offset,
                        tint,
                        m.hardware_rgb_gain.get(RgbChannel::Red),
                        m.hardware_rgb_gain.get(RgbChannel::Green),
                        m.hardware_rgb_gain.get(RgbChannel::Blue),
                        m.current_kelvin,
                        m.software_brightness * 100.0,
                        hw,
                        m.override_source.label(),
                    );
                }
            }
            if !offline_configs.is_empty() {
                println!("Offline saved monitor configs:");
                for off in &offline_configs {
                    println!(
                        "  - {} ({}) | override={} | sync={} | offsets=({:+}K,{:+}%)",
                        off.id,
                        off.config.friendly_name,
                        backend_override_str(off.config.backend_override),
                        off.config.sync_with_master,
                        off.config.kelvin_offset,
                        off.config.brightness_offset,
                    );
                }
            }
            ExitCode::SUCCESS
        }
        MonitorAction::Set {
            monitor_id,
            sync_with_master,
            kelvin_offset,
            brightness_offset,
            backend,
            custom_tint_enabled,
            custom_tint,
            rgb_gain,
            clear_rgb_gain,
            als_enabled,
            als_dark_lux,
            als_bright_lux,
            als_min_brightness_percent,
            als_max_brightness_percent,
            json,
        } => {
            let trimmed_id = monitor_id.trim();
            if trimmed_id.is_empty() {
                return fail_cli_error("Monitor ID cannot be empty.", json, ExitCode::from(2));
            }
            let parsed_tint = match custom_tint {
                Some(raw) => match parse_rgb_triplet(&raw) {
                    Ok(rgb) => Some(rgb),
                    Err(msg) => return fail_cli_error(msg, json, ExitCode::from(2)),
                },
                None => None,
            };
            let parsed_gain = match rgb_gain {
                Some(raw) => match parse_rgb_gain_percent(&raw) {
                    Ok(gain) => Some(gain),
                    Err(msg) => return fail_cli_error(msg, json, ExitCode::from(2)),
                },
                None => None,
            };
            let any_change = sync_with_master.is_some()
                || kelvin_offset.is_some()
                || brightness_offset.is_some()
                || backend.is_some()
                || custom_tint_enabled.is_some()
                || parsed_tint.is_some()
                || parsed_gain.is_some()
                || clear_rgb_gain
                || als_enabled.is_some()
                || als_dark_lux.is_some()
                || als_bright_lux.is_some()
                || als_min_brightness_percent.is_some()
                || als_max_brightness_percent.is_some();
            if !any_change {
                return fail_cli_error(
                    "Specify at least one setting (--sync-with-master, --kelvin-offset, --brightness-offset, --backend, --custom-tint-enabled, --custom-tint, --rgb-gain, --clear-rgb-gain, --als-enabled, --als-dark-lux, --als-bright-lux, --als-min-brightness-percent, or --als-max-brightness-percent).",
                    json,
                    ExitCode::from(2),
                );
            }

            let mut session = match connect_session(&pipe_name) {
                Ok(s) => s,
                Err(code) => return code,
            };
            let status = match fetch_status(&mut session, &pipe_name, json) {
                Ok(s) => s,
                Err(code) => return code,
            };
            let cfg = match fetch_config(&mut session, &pipe_name, json) {
                Ok(c) => c,
                Err(code) => return code,
            };

            let live_mon = status.monitors.iter().find(|m| m.id == trimmed_id);
            let existing_cfg = cfg.monitors.get(trimmed_id);
            if live_mon.is_none() && existing_cfg.is_none() {
                return fail_cli_error(
                    format!(
                        "Monitor '{trimmed_id}' was not found; run `lumos cli monitor list` to inspect active monitor IDs."
                    ),
                    json,
                    ExitCode::FAILURE,
                );
            }

            let mut entry = existing_cfg.cloned().unwrap_or_default();
            if entry.friendly_name.trim().is_empty() {
                entry.friendly_name = live_mon
                    .map(|m| m.friendly_name.clone())
                    .filter(|n| !n.trim().is_empty())
                    .unwrap_or_else(|| trimmed_id.to_owned());
            }
            if let Some(sync) = sync_with_master {
                entry.sync_with_master = sync;
            }
            if let Some(k_off) = kelvin_offset {
                entry.kelvin_offset = k_off;
            }
            if let Some(b_off) = brightness_offset {
                entry.brightness_offset = b_off;
            }
            if let Some(be) = backend {
                entry.backend_override = be.into();
            }
            if let Some([r, g, b]) = parsed_tint {
                entry.custom_tint.r = r;
                entry.custom_tint.g = g;
                entry.custom_tint.b = b;
                entry.custom_tint.enabled = custom_tint_enabled.unwrap_or(true);
            } else if let Some(enabled) = custom_tint_enabled {
                entry.custom_tint.enabled = enabled;
            }
            if clear_rgb_gain {
                entry.hardware_rgb_gain = RgbGainPercent::NEUTRAL;
            } else if let Some(gain) = parsed_gain {
                entry.hardware_rgb_gain = RgbGainPercent::new(gain);
            }
            if let Some(enabled) = als_enabled {
                entry.als_enabled = enabled;
            }
            if let Some(lux) = als_dark_lux {
                entry.als_dark_lux = lux;
            }
            if let Some(lux) = als_bright_lux {
                entry.als_bright_lux = lux;
            }
            if let Some(pct) = als_min_brightness_percent {
                entry.als_min_brightness_percent = pct;
            }
            if let Some(pct) = als_max_brightness_percent {
                entry.als_max_brightness_percent = pct;
            }

            let patch = lumos_core::config_intent::build_monitor_entry_patch(trimmed_id, &entry);
            let result = match session_call(
                &mut session,
                &pipe_name,
                LumosCommand::UpdateConfig(UpdateConfigParams { patch }),
                json,
            ) {
                Ok(v) => v,
                Err(code) => return code,
            };

            let updated_status = result
                .get("status")
                .and_then(|v| serde_json::from_value::<DaemonStatus>(v.clone()).ok());
            let updated_live_mon = updated_status
                .as_ref()
                .and_then(|s| s.monitors.iter().find(|m| m.id == trimmed_id))
                .or(live_mon);
            // CLI parity with the Dashboard Displays save: after the successful daemon
            // patch, install the composed custom `.icm` via the elevated self-spawn.
            let effective_cfg = result
                .get("config")
                .and_then(|v| serde_json::from_value::<LumosConfig>(v.clone()).ok())
                .unwrap_or_else(|| {
                    let mut c = cfg.clone();
                    c.monitors.insert(trimmed_id.to_owned(), entry.clone());
                    c
                });
            let install_plan = updated_live_mon.and_then(|mon| {
                plan_custom_mhc2_install_for_monitor(mon, &effective_cfg, is_mhc2_profile_installed)
            });
            let install_outcome = install_plan
                .as_ref()
                .map(|plan| invoke_custom_mhc2_install(plan, json));
            let hint = match (&install_plan, &install_outcome) {
                (Some(plan), Some(outcome)) => custom_mhc2_install_note(plan, outcome),
                _ => monitor_mhc2_hint(
                    updated_live_mon,
                    &entry,
                    updated_status.as_ref().or(Some(&status)),
                ),
            };

            if json {
                let mut payload = json!({
                    "monitor_id": trimmed_id,
                    "monitor": entry,
                    "status": result.get("status").cloned().unwrap_or(Value::Null),
                    "config": result.get("config").cloned().unwrap_or(Value::Null),
                });
                if let (Some(plan), Some(outcome)) = (&install_plan, &install_outcome) {
                    payload["custom_mhc2_install"] = custom_mhc2_install_json(plan, outcome);
                }
                if let Some(h) = hint {
                    payload["mhc2_hint"] = Value::String(h);
                }
                return print_json_pretty(&payload);
            }

            println!(
                "Updated monitor '{}' ({}): sync={}, backend={}, offsets=({:+}K,{:+}%), custom_tint={}({:.2},{:.2},{:.2}), rgb_gain=({},{},{}).",
                trimmed_id,
                entry.friendly_name,
                entry.sync_with_master,
                backend_override_str(entry.backend_override),
                entry.kelvin_offset,
                entry.brightness_offset,
                entry.custom_tint.enabled,
                entry.custom_tint.r,
                entry.custom_tint.g,
                entry.custom_tint.b,
                entry.hardware_rgb_gain.get(RgbChannel::Red),
                entry.hardware_rgb_gain.get(RgbChannel::Green),
                entry.hardware_rgb_gain.get(RgbChannel::Blue),
            );
            if let (Some(plan), Some(CliCustomMhc2InstallOutcome::Installed)) =
                (&install_plan, &install_outcome)
            {
                println!("Installed custom MHC2 profile '{}'.", plan.filename());
            }
            if let Some(h) = hint {
                println!("Hint: {h}");
            }
            ExitCode::SUCCESS
        }
        MonitorAction::Contrast { action } => handle_cli_monitor_contrast(action),
        MonitorAction::Input {
            monitor_id,
            set,
            json,
        } => handle_cli_discrete(DiscreteCliKind::Input, &monitor_id, set, json),
        MonitorAction::Preset {
            monitor_id,
            set,
            json,
        } => handle_cli_discrete(DiscreteCliKind::Preset, &monitor_id, set, json),
        MonitorAction::Pause {
            monitor_id,
            minutes,
            until_sunrise,
            clear,
            json,
        } => {
            let trimmed_id = monitor_id.trim();
            if trimmed_id.is_empty() {
                return fail_cli_error("Monitor ID cannot be empty.", json, ExitCode::from(2));
            }
            run_status_cmd(
                monitor_pause_command(trimmed_id, minutes, until_sunrise, clear),
                json,
                false,
            )
        }
    }
}

fn handle_cli_monitor_contrast(action: ContrastAction) -> ExitCode {
    let pipe_name = resolve_ipc_pipe_name();
    match action {
        ContrastAction::Get { monitor_id, json } => {
            let trimmed_id = monitor_id.trim();
            if trimmed_id.is_empty() {
                return fail_cli_error("Monitor ID cannot be empty.", json, ExitCode::from(2));
            }
            let mut session = match connect_session(&pipe_name) {
                Ok(s) => s,
                Err(code) => return code,
            };
            let result = match session_call(
                &mut session,
                &pipe_name,
                LumosCommand::GetContrast(GetContrastParams {
                    monitor_id: trimmed_id.to_owned(),
                }),
                json,
            ) {
                Ok(v) => v,
                Err(code) => return code,
            };
            if json {
                return print_json_pretty(&result);
            }
            let block_ddcci = result
                .get("block_ddcci")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let supported = result
                .get("supported")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let percent = result.get("percent").and_then(Value::as_u64);
            let saved = result.get("saved_percent").and_then(Value::as_u64);
            let range_note = result
                .get("range")
                .and_then(|r| {
                    Some(format!(
                        " (raw range {}..{})",
                        r.get("min")?.as_u64()?,
                        r.get("max")?.as_u64()?
                    ))
                })
                .unwrap_or_default();
            let saved_note = match (saved, percent) {
                (Some(s), Some(p)) if s != p => format!(" (saved {s}%)"),
                _ => String::new(),
            };
            if block_ddcci {
                println!(
                    "Contrast for '{trimmed_id}': unavailable (DDC/CI blocked for this monitor)."
                );
            } else if !supported {
                println!(
                    "Contrast for '{trimmed_id}': unsupported (panel does not report contrast 0x12)."
                );
            } else {
                match percent {
                    Some(p) => {
                        println!("Contrast for '{trimmed_id}': {p}%{saved_note}{range_note}")
                    }
                    None => println!(
                        "Contrast for '{trimmed_id}': unknown (live read unavailable){saved_note}{range_note}"
                    ),
                }
            }
            ExitCode::SUCCESS
        }
        ContrastAction::Set {
            monitor_id,
            percent,
            json,
        } => {
            let trimmed_id = monitor_id.trim();
            if trimmed_id.is_empty() {
                return fail_cli_error("Monitor ID cannot be empty.", json, ExitCode::from(2));
            }
            let mut session = match connect_session(&pipe_name) {
                Ok(s) => s,
                Err(code) => return code,
            };
            let result = match session_call(
                &mut session,
                &pipe_name,
                LumosCommand::SetContrast(SetContrastParams {
                    monitor_id: trimmed_id.to_owned(),
                    percent: percent.min(100),
                }),
                json,
            ) {
                Ok(v) => v,
                Err(code) => return code,
            };
            if json {
                return print_json_pretty(&result);
            }
            println!(
                "Set contrast for '{trimmed_id}' to {}% (saved; queued on panel).",
                percent.min(100)
            );
            ExitCode::SUCCESS
        }
    }
}

#[derive(Debug, Serialize)]
struct HotkeySlotView<'a> {
    action: &'static str,
    binding: &'a str,
    error: Option<&'a str>,
}

fn update_hotkey_slot(slot: HotkeyAction, binding: &str, json: bool) -> ExitCode {
    let pipe_name = resolve_ipc_pipe_name();
    let mut session = match connect_session(&pipe_name) {
        Ok(s) => s,
        Err(code) => return code,
    };
    let key = slot.config_key();
    let patch = lumos_core::config_intent::build_hotkey_patch(key, binding);
    let result = match session_call(
        &mut session,
        &pipe_name,
        LumosCommand::UpdateConfig(UpdateConfigParams { patch }),
        json,
    ) {
        Ok(v) => v,
        Err(code) => return code,
    };

    if json {
        return print_json_pretty(&json!({
            "action": key,
            "binding": binding,
            "status": result.get("status").cloned().unwrap_or(Value::Null),
            "config": result.get("config").cloned().unwrap_or(Value::Null),
        }));
    }

    if binding.is_empty() {
        println!("Cleared hotkey '{key}'.");
    } else {
        println!("Updated hotkey '{key}' -> '{binding}'.");
    }
    if let Some(err) = result
        .get("status")
        .and_then(|s| s.get("hotkey_errors"))
        .and_then(|e| e.get(key))
        .and_then(Value::as_str)
    {
        println!("Warning: {err}");
    }
    ExitCode::SUCCESS
}

fn handle_cli_hotkey(action: HotkeyActionSub) -> ExitCode {
    let pipe_name = resolve_ipc_pipe_name();
    match action {
        HotkeyActionSub::List { json } => {
            let mut session = match connect_session(&pipe_name) {
                Ok(s) => s,
                Err(code) => return code,
            };
            let cfg = match fetch_config(&mut session, &pipe_name, json) {
                Ok(c) => c,
                Err(code) => return code,
            };
            let status = match fetch_status(&mut session, &pipe_name, json) {
                Ok(s) => s,
                Err(code) => return code,
            };

            let slots: Vec<HotkeySlotView<'_>> = HotkeyAction::ALL
                .into_iter()
                .map(|slot| HotkeySlotView {
                    action: slot.config_key(),
                    binding: slot.binding_in(&cfg.hotkeys),
                    error: status
                        .hotkey_errors
                        .get(slot.config_key())
                        .map(String::as_str),
                })
                .collect();

            if json {
                return print_json_pretty(&json!({
                    "hotkeys": slots,
                    "hotkey_errors": status.hotkey_errors,
                }));
            }

            for slot in &slots {
                let display = if slot.binding.trim().is_empty() {
                    "[unbound]"
                } else {
                    slot.binding
                };
                println!("- {}: {}", slot.action, display);
                if let Some(err) = slot.error {
                    println!("    [error] {err}");
                }
            }
            ExitCode::SUCCESS
        }
        HotkeyActionSub::Set {
            action,
            combo,
            json,
        } => {
            let trimmed = combo.trim();
            if trimmed.is_empty() {
                return fail_cli_error(
                    "Shortcut cannot be empty; use `lumos cli hotkey clear <ACTION>` to unbind.",
                    json,
                    ExitCode::from(2),
                );
            }
            let normalized = normalize_hotkey_string(trimmed);
            if let Err(err) = parse_hotkey_binding(&normalized) {
                return fail_cli_error(err, json, ExitCode::from(2));
            }
            update_hotkey_slot(action.into(), &normalized, json)
        }
        HotkeyActionSub::Clear { action, json } => update_hotkey_slot(action.into(), "", json),
    }
}

pub(crate) fn format_human_event(evt: &DaemonEvent) -> String {
    match evt {
        DaemonEvent::StateChanged(status) => {
            let primary = status
                .monitors
                .iter()
                .find(|m| m.is_primary)
                .or_else(|| status.monitors.first())
                .map_or_else(
                    || "none".to_string(),
                    |m| {
                        format!(
                            "{}={}K({})",
                            m.id,
                            m.current_kelvin,
                            m.active_backend.as_str()
                        )
                    },
                );
            let hk_err = if status.hotkey_errors.is_empty() {
                String::new()
            } else {
                format!(" | hotkey_errors={}", status.hotkey_errors.len())
            };
            format!(
                "[state_changed] source={} | phase={:?} | monitors={} ({}){}",
                status.active_source.label(),
                status.solar_phase,
                status.monitors.len(),
                primary,
                hk_err,
            )
        }
        DaemonEvent::TopologyChanged { monitors } => {
            let names: Vec<_> = monitors.iter().map(|m| m.id.as_str()).collect();
            format!(
                "[topology_changed] monitors={} [{}]",
                monitors.len(),
                names.join(", ")
            )
        }
        DaemonEvent::HdrModeChanged {
            monitor_id,
            hdr_active,
            acm_active,
        } => {
            format!(
                "[hdr_mode_changed] monitor={monitor_id} | hdr_active={hdr_active} | acm_active={acm_active}"
            )
        }
    }
}

fn handle_cli_events(json: bool) -> ExitCode {
    let pipe_name = resolve_ipc_pipe_name();
    let (stop_tx, stop_rx) = event_stream_stop_pair();
    let ctrl_stop = stop_tx;
    let _ctrl_guard = match lumos_win32::install_console_ctrl_handler(move |_ev| {
        ctrl_stop.stop();
    }) {
        Ok(guard) => Some(guard),
        Err(err) => {
            tracing::debug!(error = %err, "Console ctrl handler unavailable for cli events");
            None
        }
    };

    let outcome = stream_events_sync(&pipe_name, IPC_TIMEOUT, stop_rx, |evt| {
        let line = if json {
            serde_json::to_string(&evt)
                .map_err(|e| Win32Error::Ipc(format!("failed serializing event: {e}")))?
        } else {
            format_human_event(&evt)
        };

        let mut out = std::io::stdout().lock();
        if let Err(err) = writeln!(out, "{line}").and_then(|()| out.flush()) {
            if err.kind() == ErrorKind::BrokenPipe {
                return Ok(false);
            }
            return Err(Win32Error::Ipc(format!(
                "failed writing event output: {err}"
            )));
        }
        Ok(true)
    });

    match outcome {
        Ok(EventStreamOutcome::Stopped | EventStreamOutcome::Disconnected) => ExitCode::SUCCESS,
        Ok(EventStreamOutcome::SubscribeRejected(err)) => {
            print_rpc_error(&err, json);
            ExitCode::FAILURE
        }
        Err(err) => {
            eprintln!("Failed to stream daemon events from {pipe_name}: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_status_cmd(cmd: LumosCommand, json_output: bool, is_shutdown: bool) -> ExitCode {
    let pipe_name = resolve_ipc_pipe_name();
    let mut session = match connect_session(&pipe_name) {
        Ok(s) => s,
        Err(code) => return code,
    };
    let result = match session_call(&mut session, &pipe_name, cmd, json_output) {
        Ok(val) => val,
        Err(code) => return code,
    };

    if json_output {
        return print_json_pretty(&result);
    }

    if is_shutdown {
        println!("Lumos daemon is shutting down.");
        return ExitCode::SUCCESS;
    }

    match serde_json::from_value::<DaemonStatus>(result.clone()) {
        Ok(status) => print_human_status(&status),
        Err(_) => {
            let text = serde_json::to_string_pretty(&result).unwrap_or_default();
            println!("{text}");
        }
    }

    ExitCode::SUCCESS
}

fn handle_cli_config(action: ConfigAction) -> ExitCode {
    let pipe_name = resolve_ipc_pipe_name();
    match action {
        ConfigAction::Get { json } => {
            let mut session = match connect_session(&pipe_name) {
                Ok(s) => s,
                Err(code) => return code,
            };
            let result = match session_call(&mut session, &pipe_name, LumosCommand::GetConfig, json)
            {
                Ok(v) => v,
                Err(code) => return code,
            };
            if json {
                return print_json_pretty(&result);
            }
            match serde_json::from_value::<LumosConfig>(result.clone())
                .ok()
                .and_then(|cfg| cfg.to_toml_string().ok())
            {
                Some(toml_text) => print!("{toml_text}"),
                None => {
                    let text = serde_json::to_string_pretty(&result).unwrap_or_default();
                    println!("{text}");
                }
            }
            ExitCode::SUCCESS
        }
        ConfigAction::Patch {
            json,
            file,
            output_json,
        } => {
            let raw = if let Some(inline) = json {
                inline
            } else if let Some(path) = file {
                match read_patch_file(&path) {
                    Ok(content) => content,
                    Err(msg) => {
                        eprintln!("Error reading patch file '{}': {msg}", path.display());
                        return ExitCode::FAILURE;
                    }
                }
            } else {
                eprintln!("Error: provide either --json <JSON> or --file <PATH>.");
                return ExitCode::from(2);
            };

            let patch: Value = match serde_json::from_str(&raw) {
                Ok(v) => v,
                Err(err) => {
                    eprintln!("Invalid JSON merge patch: {err}");
                    return ExitCode::from(2);
                }
            };
            if !patch.is_object() {
                eprintln!("Error: config merge patch must be a JSON object.");
                return ExitCode::from(2);
            }

            let mut session = match connect_session(&pipe_name) {
                Ok(s) => s,
                Err(code) => return code,
            };
            let result = match session_call(
                &mut session,
                &pipe_name,
                LumosCommand::UpdateConfig(UpdateConfigParams { patch }),
                output_json,
            ) {
                Ok(v) => v,
                Err(code) => return code,
            };

            if output_json {
                return print_json_pretty(&result);
            }

            if let Some(status_val) = result.get("status")
                && let Ok(status) = serde_json::from_value::<DaemonStatus>(status_val.clone())
            {
                println!(
                    "Updated Lumos configuration (source={}, phase={:?}).",
                    status.active_source.label(),
                    status.solar_phase
                );
            } else {
                println!("Updated Lumos configuration.");
            }
            ExitCode::SUCCESS
        }
    }
}

fn read_patch_file(path: &PathBuf) -> Result<String, String> {
    if path.as_os_str() == "-" {
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .map_err(|e| e.to_string())?;
        Ok(buf)
    } else {
        std::fs::read_to_string(path).map_err(|e| e.to_string())
    }
}

fn print_human_status(status: &DaemonStatus) {
    let pause_str = status
        .pause_remaining_secs
        .map_or_else(String::new, |s| format!(" | pause_remaining={}s", s));
    let next_str = status.next_event.as_ref().map_or_else(
        || "none".to_string(),
        |ev| {
            format!(
                "{:?}@{} ({}K)",
                ev.kind,
                ev.at.format("%H:%M UTC"),
                ev.target_kelvin
            )
        },
    );
    println!(
        "Lumos v{} | source={} | phase={:?} | next={} | extended_gamma={} | hdr_profiles={} | grayscale={}{}",
        status.version,
        status.active_source.label(),
        status.solar_phase,
        next_str,
        status.extended_gamma_unlocked,
        status.hdr_profiles_installed,
        status.grayscale_enabled,
        pause_str,
    );
    if !status.hotkey_errors.is_empty() {
        for (slot, err) in &status.hotkey_errors {
            println!("  [hotkey error] {slot}: {err}");
        }
    }
    if status.monitors.is_empty() {
        println!("  (no active displays reported)");
    } else {
        for m in &status.monitors {
            let primary = if m.is_primary { " [primary]" } else { "" };
            let hdr = m.color_mode().label();
            let hw = m
                .hardware_brightness
                .map_or_else(|| "n/a".to_string(), |v| format!("{v}%"));
            let mon_pause = m
                .pause_remaining_secs
                .map_or_else(String::new, |s| format!(" | pause_remaining={}s", s));
            println!(
                "  - {} ({}){} | {} | backend={} | {}K | sw={:.0}% | hw={} | {}{}",
                m.id,
                m.friendly_name,
                primary,
                hdr,
                m.active_backend.as_str(),
                m.current_kelvin,
                m.software_brightness * 100.0,
                hw,
                m.override_source.label(),
                mon_pause,
            );
        }
    }
}

fn handle_cli_monitors(json: bool) -> ExitCode {
    lumos_win32::enable_per_monitor_dpi_awareness();
    let backend = match lumos_display::create_system_backend() {
        Ok(b) => b,
        Err(err) => {
            eprintln!("Failed to initialize display backend: {err}");
            return ExitCode::FAILURE;
        }
    };

    let monitors = match backend.enumerate_monitors() {
        Ok(m) => m,
        Err(err) => {
            eprintln!("Failed to enumerate monitors: {err}");
            return ExitCode::FAILURE;
        }
    };

    // Portable config resolution, matching the daemon: apply the same
    // merged per-monitor view (rename/hidden/skip/block/connection) as the
    // daemon-backed `cli monitor list` path. Unreadable config degrades to
    // defaults rather than failing this diagnostic listing.
    let cfg_path = lumos_daemon::default_config_path();
    let cfg = LumosConfig::load_or_default(&cfg_path).unwrap_or_default();

    let gamma_status = read_gdi_icm_gamma_range_status();
    let hdr_installed = backend.are_hdr_profiles_installed();
    let setup_hdr_recommended =
        !hdr_installed && monitors.iter().any(|mon| mon.hdr_active || mon.acm_active);
    let entries: Vec<_> = monitors
        .into_iter()
        .map(|mon| {
            let hw_brightness = if mon.supports_ddcci || mon.supports_wmi_brightness {
                backend.read_hardware_brightness(&mon).ok()
            } else {
                None
            };
            (mon, hw_brightness)
        })
        .collect();

    if json {
        let json_monitors: Vec<_> = entries
            .iter()
            .map(|(mon, hw)| {
                let connection_type = backend.connection_type(mon);
                let view = backend_direct_merged_view(mon, *hw, connection_type.clone(), &cfg);
                serde_json::json!({
                    "id": mon.id,
                    "device_name": mon.device_name,
                    "friendly_name": view.friendly_name,
                    "display_name": view.display_name,
                    "hidden": view.hidden,
                    "skip_auto_apply": view.skip_auto_apply,
                    "block_ddcci": view.block_ddcci,
                    "is_primary": mon.is_primary,
                    "is_internal_panel": mon.is_internal_panel,
                    "hdr_active": mon.hdr_active,
                    "acm_active": mon.acm_active,
                    "supports_gdi_gamma": mon.supports_gdi_gamma,
                    "supports_ddcci": mon.supports_ddcci,
                    "supports_wmi_brightness": mon.supports_wmi_brightness,
                    "hardware_brightness": hw,
                    "bounds": mon.bounds,
                    "connection_type": connection_type,
                })
            })
            .collect();
        let payload = serde_json::json!({
            "extended_gamma_unlocked": gamma_status.is_unlocked(),
            "hdr_profiles_installed": hdr_installed,
            "setup_hdr_recommended": setup_hdr_recommended,
            "setup_hdr_action": if setup_hdr_recommended {
                serde_json::json!("lumos --setup-hdr")
            } else {
                Value::Null
            },
            "gdi_icm_gamma_range": gamma_status,
            "monitors": json_monitors,
        });
        print_json_pretty(&payload)
    } else {
        let gamma_label = match gamma_status {
            GammaRangeStatus::Unlocked => "unlocked (256)".to_string(),
            GammaRangeStatus::Locked {
                current_value: Some(v),
            } => format!("locked ({v})"),
            GammaRangeStatus::Locked {
                current_value: None,
            } => "locked (default)".to_string(),
        };
        println!("GdiIcmGammaRange: {gamma_label}");
        println!(
            "HDR MHC2 Bank: {}",
            if hdr_installed {
                "installed"
            } else {
                "not_installed"
            }
        );
        if setup_hdr_recommended {
            println!(
                "Setup HDR: HDR/ACM monitor detected without the MHC2 bank; run `lumos --setup-hdr` to install it."
            );
        }
        if entries.is_empty() {
            println!("No active monitors detected.");
        } else {
            for (mon, hw) in &entries {
                let primary_tag = if mon.is_primary { " [primary]" } else { "" };
                let panel_tag = if mon.is_internal_panel {
                    "internal"
                } else {
                    "external"
                };
                let hdr_tag = MonitorColorMode::from_flags(mon.hdr_active, mon.acm_active).label();
                let hw_str = hw.map_or_else(|| "n/a".to_string(), |v| format!("{v}%"));
                let view = backend_direct_merged_view(mon, *hw, backend.connection_type(mon), &cfg);
                let flags: Vec<&str> = [
                    view.hidden.then_some("hidden"),
                    view.skip_auto_apply.then_some("skip_auto_apply"),
                    view.block_ddcci.then_some("block_ddcci"),
                ]
                .into_iter()
                .flatten()
                .collect();
                let flags = if flags.is_empty() {
                    "-".to_owned()
                } else {
                    flags.join(",")
                };
                let conn = if view.connection_type.trim().is_empty() {
                    "Unknown"
                } else {
                    view.connection_type.as_str()
                };
                println!(
                    "- {} ({}){} | flags={} | conn={} | {} | {} | gdi={} ddcci={} wmi={} | hw_brightness={} | {}x{}+{}+{}",
                    mon.id.0,
                    view.friendly_name,
                    primary_tag,
                    flags,
                    conn,
                    panel_tag,
                    hdr_tag,
                    mon.supports_gdi_gamma,
                    mon.supports_ddcci,
                    mon.supports_wmi_brightness,
                    hw_str,
                    mon.bounds.right - mon.bounds.left,
                    mon.bounds.bottom - mon.bounds.top,
                    mon.bounds.left,
                    mon.bounds.top,
                );
            }
        }
        ExitCode::SUCCESS
    }
}

#[cfg(test)]
mod tests {
    use lumos_core::color::kelvin_to_rgb;

    use super::*;

    #[test]
    fn vcp_command_maps_value_to_guarded_set_and_none_to_get() {
        assert_eq!(
            vcp_command("MON_1", 0x62, Some(40)),
            LumosCommand::SetGenericVcp(SetGenericVcpParams {
                monitor_id: "MON_1".to_string(),
                code: 0x62,
                percent: 40,
                interactive: true,
            })
        );
        assert_eq!(
            vcp_command("MON_1", 0x62, None),
            LumosCommand::GetGenericVcp(GetGenericVcpParams {
                monitor_id: "MON_1".to_string(),
                code: 0x62,
            })
        );
    }

    #[test]
    fn monitor_pause_command_maps_all_pause_forms() {
        let cmd = |mode| {
            LumosCommand::SetMonitorPause(SetMonitorPauseParams {
                monitor_id: "MON_2".to_string(),
                mode,
            })
        };
        assert_eq!(
            monitor_pause_command("MON_2", Some(30), false, false),
            cmd(PauseMode::Minutes(30))
        );
        assert_eq!(
            monitor_pause_command("MON_2", None, true, false),
            cmd(PauseMode::UntilSunrise)
        );
        assert_eq!(
            monitor_pause_command("MON_2", None, false, false),
            cmd(PauseMode::Indefinite)
        );
        assert_eq!(
            monitor_pause_command("MON_2", None, false, true),
            cmd(PauseMode::None)
        );
    }

    #[test]
    fn profile_command_maps_minutes_to_timed_and_none_to_apply() {
        assert_eq!(
            profile_command("movie", Some(150)),
            LumosCommand::SetTimedProfile(SetTimedProfileParams {
                name: "movie".to_string(),
                minutes: 150,
            })
        );
        assert_eq!(
            profile_command("warm", None),
            LumosCommand::ApplyProfile(ApplyProfileParams {
                name: "warm".to_string(),
            })
        );
    }

    #[test]
    fn discrete_value_parsing_accepts_decimal_hex_and_input_labels() {
        assert_eq!(parse_discrete_vcp_value("17"), Ok(17));
        assert_eq!(parse_discrete_vcp_value("0x11"), Ok(0x11));
        assert_eq!(parse_discrete_vcp_value("0Xff"), Ok(255));
        assert!(parse_discrete_vcp_value("256").is_err());
        assert!(parse_discrete_vcp_value("0x100").is_err());
        assert!(parse_discrete_vcp_value("").is_err());
        assert!(parse_discrete_vcp_value("-1").is_err());

        assert_eq!(parse_input_source_value("0x12"), Ok(0x12));
        assert_eq!(parse_input_source_value("18"), Ok(18));
        assert_eq!(parse_input_source_value("hdmi-2"), Ok(0x12));
        assert_eq!(parse_input_source_value("DisplayPort 1"), Ok(0x0F));
        assert_eq!(parse_input_source_value("usb-c"), Ok(0x1B));
        assert!(parse_input_source_value("scart").is_err());
    }

    #[test]
    fn hotkey_cli_surface_has_no_input_or_preset_action() {
        // #66 input switching is deliberately NOT a hotkey action: the
        // CLI hotkey binder must offer no input/preset slot.
        for variant in HotkeyActionArg::value_variants() {
            let possible = variant
                .to_possible_value()
                .expect("every hotkey variant has a clap possible value");
            let name = possible.get_name();
            assert!(
                !name.contains("input") && !name.contains("preset"),
                "hotkey surface must not offer input/preset action, got {name}"
            );
        }
    }

    fn plan_test_monitor(hdr_active: bool) -> MonitorStatus {
        MonitorStatus {
            id: "HDR_1".to_string(),
            friendly_name: "HDR One".to_string(),
            is_primary: true,
            hdr_active,
            acm_active: false,
            supports_ddcci: false,
            supports_wmi_brightness: false,
            current_kelvin: 4000,
            software_brightness: 0.90,
            hardware_brightness: None,
            override_source: OverrideSource::Scheduled,
            rgb_gain_capabilities: None,
            ddc_capabilities: None,
            hardware_contrast_percent: None,
            input_source: None,
            color_preset: None,
            active_backend: ColorBackendKind::Mhc2,
            hidden: false,
            connection_type: String::new(),
            bounds: lumos_core::ipc::MonitorBounds::default(),
            generic_vcp_features: Vec::new(),
            generic_vcp_values: Vec::new(),
            brightness_vcp: None,
            pause_remaining_secs: None,
            als_active: false,
            als_mapped_percent: None,
        }
    }

    fn plan_test_config(tint: CustomTintConfig) -> LumosConfig {
        let mut cfg = LumosConfig::default();
        cfg.monitors.insert(
            "HDR_1".to_string(),
            MonitorConfig {
                friendly_name: "HDR One".to_string(),
                sync_with_master: true,
                kelvin_offset: 0,
                brightness_offset: 0,
                backend_override: BackendOverride::Auto,
                custom_tint: tint,
                hardware_rgb_gain: RgbGainPercent::NEUTRAL,
                ..MonitorConfig::default()
            },
        );
        cfg
    }

    /// HDR monitor with an enabled Custom Tint distinct from the expected output:
    /// the pure plan names the composed custom key and the self-spawn spec.
    /// (Planning only — these tests never spawn the installer or trigger UAC.)
    #[test]
    fn custom_mhc2_plan_for_hdr_monitor_with_tint_names_composed_key() {
        let mon = plan_test_monitor(true);
        let cfg = plan_test_config(CustomTintConfig {
            enabled: true,
            r: 1.0,
            g: 0.85,
            b: 0.70,
        });
        let base = kelvin_to_rgb(4000.0);
        let expected_key =
            CustomMhc2Key::from_state([base[0] * 1.0, base[1] * 0.85, base[2] * 0.70], 0.90);

        let plan = plan_custom_mhc2_install_for_monitor(&mon, &cfg, |_| false)
            .expect("HDR+tint must produce an install plan");
        assert_eq!(plan.key, expected_key);
        assert_eq!(plan.filename(), expected_key.filename());
        assert_eq!(
            plan.cli_args(),
            [
                "--install-custom-mhc2".to_string(),
                expected_key.to_cli_spec()
            ]
        );

        // Already-installed composed key -> no plan.
        assert!(plan_custom_mhc2_install_for_monitor(&mon, &cfg, |_| true).is_none());
    }

    #[test]
    fn custom_mhc2_plan_is_none_for_sdr_and_for_tint_equal_to_expected() {
        // SDR (Auto backend, no HDR/ACM): no MHC2 route at all.
        let sdr = plan_test_monitor(false);
        let cfg = plan_test_config(CustomTintConfig {
            enabled: true,
            r: 1.0,
            g: 0.85,
            b: 0.70,
        });
        assert!(plan_custom_mhc2_install_for_monitor(&sdr, &cfg, |_| false).is_none());

        // HDR but tint == expected output (unity gains at the current Kelvin): the
        // coordinator would emit the plain bank key, so no custom install is needed.
        let mut neutral = plan_test_monitor(true);
        neutral.current_kelvin = 6500;
        let unity = plan_test_config(CustomTintConfig {
            enabled: true,
            r: 1.0,
            g: 1.0,
            b: 1.0,
        });
        assert!(plan_custom_mhc2_install_for_monitor(&neutral, &unity, |_| false).is_none());
    }

    #[test]
    fn custom_mhc2_plan_for_profile_composes_monitor_tint_and_offset() {
        let mon = plan_test_monitor(true);
        let status = DaemonStatus {
            version: "0.1.0".to_string(),
            active_source: OverrideSource::Scheduled,
            solar_phase: lumos_core::schedule::SolarPhase::Day,
            next_event: None,
            pause_remaining_secs: None,
            timed_profile_name: None,
            timed_profile_remaining_secs: None,
            extended_gamma_unlocked: false,
            hdr_profiles_installed: true,
            hotkey_errors: Default::default(),
            has_manual_offset: false,
            schedule_preview_active: false,
            grayscale_enabled: false,
            smart_lighting: lumos_core::ipc::SmartLightingStatus::default(),
            als: Default::default(),
            monitors: vec![mon],
        };
        let mut cfg = plan_test_config(CustomTintConfig {
            enabled: true,
            r: 0.9,
            g: 0.8,
            b: 0.5,
        });
        cfg.monitors.get_mut("HDR_1").unwrap().brightness_offset = -5;
        let profile = ProfileConfig {
            kelvin: 3600,
            software_brightness: 85,
            hardware_brightness: None,
            tint_rgb: Some([1.0, 0.85, 0.70]),
            hardware_rgb_gain: None,
            pinned_to_tray: false,
        };

        let plan = plan_custom_mhc2_install_for_profile(Some(&status), &cfg, &profile, |_| false)
            .expect("tinted profile on HDR must produce an install plan");
        assert_eq!(plan.key, CustomMhc2Key::from_state([0.9, 0.68, 0.35], 0.80));
    }

    #[test]
    fn backend_direct_merged_view_applies_rename_and_identity_flags() {
        let info = lumos_display::MonitorInfo {
            id: lumos_display::MonitorId("M1".to_owned()),
            device_name: r"\\.\DISPLAY1".to_owned(),
            friendly_name: "Live Friendly".to_owned(),
            is_primary: true,
            is_internal_panel: false,
            hdr_active: false,
            acm_active: false,
            supports_gdi_gamma: true,
            supports_ddcci: true,
            supports_wmi_brightness: false,
            bounds: lumos_display::RectI32 {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            },
            ddc_capabilities: None,
        };
        let mut cfg = LumosConfig::default();
        cfg.monitors.insert(
            "M1".to_owned(),
            MonitorConfig {
                display_name: "Desk Left".to_owned(),
                friendly_name: "Saved Label".to_owned(),
                hidden: true,
                skip_auto_apply: true,
                block_ddcci: true,
                ..MonitorConfig::default()
            },
        );

        let view = backend_direct_merged_view(&info, Some(80), Some("HDMI".to_owned()), &cfg);
        assert_eq!(view.friendly_name, "Desk Left");
        assert_eq!(view.display_name, "Desk Left");
        assert!(view.hidden);
        assert!(view.skip_auto_apply);
        assert!(view.block_ddcci);
        assert_eq!(view.connection_type, "HDMI");

        let bare = backend_direct_merged_view(&info, None, None, &LumosConfig::default());
        let _ = ();
        assert_eq!(bare.friendly_name, "Live Friendly");
        assert_eq!(bare.connection_type, "");
        assert!(!bare.hidden && !bare.skip_auto_apply && !bare.block_ddcci);
    }

    fn lights_test_config_and_status() -> (LumosConfig, DaemonStatus) {
        use lumos_core::ipc::{SmartLightingStatus, SmartTargetStatus};
        use lumos_core::smart_lighting::{
            HueTargetConfig, SmartLightConfig, SmartTargetConfig, WebhookTargetConfig,
            WledTargetConfig,
        };
        let mut cfg = LumosConfig::default();
        cfg.smart_lighting.enabled = true;
        cfg.smart_lighting.targets.insert(
            "bridge".to_owned(),
            SmartTargetConfig::Hue(HueTargetConfig {
                name: "bridge".to_owned(),
                host: "192.168.1.10".to_owned(),
                api_user_token: "hue-token-secret".to_owned(),
                lights: vec![SmartLightConfig {
                    id: "1".to_owned(),
                    enabled: true,
                    dusk_to_dawn: true,
                    recalibration: lumos_core::smart_lighting::SmartRecalibration {
                        min_percent: 10,
                        max_percent: 90,
                    },
                }],
                enabled: true,
                capabilities: Default::default(),
            }),
        );
        cfg.smart_lighting.targets.insert(
            "ha".to_owned(),
            SmartTargetConfig::Webhook(WebhookTargetConfig {
                name: "ha".to_owned(),
                url: "http://192.168.1.20/hook".to_owned(),
                bearer_secret: "bearer-secret".to_owned(),
                dusk_to_dawn: false,
                recalibration: lumos_core::smart_lighting::SmartRecalibration::default(),
                enabled: true,
            }),
        );
        cfg.smart_lighting.targets.insert(
            "strip".to_owned(),
            SmartTargetConfig::Wled(WledTargetConfig {
                name: "strip".to_owned(),
                host: "192.168.1.30".to_owned(),
                light: SmartLightConfig::default(),
                enabled: false,
            }),
        );
        let mut status = DaemonStatus {
            version: "test".to_owned(),
            active_source: OverrideSource::Scheduled,
            solar_phase: lumos_core::schedule::SolarPhase::Day,
            next_event: None,
            pause_remaining_secs: None,
            timed_profile_name: None,
            timed_profile_remaining_secs: None,
            extended_gamma_unlocked: false,
            hdr_profiles_installed: false,
            hotkey_errors: Default::default(),
            has_manual_offset: false,
            schedule_preview_active: false,
            grayscale_enabled: false,
            smart_lighting: SmartLightingStatus {
                enabled: true,
                targets: vec![SmartTargetStatus {
                    credentials_configured: true,
                    name: "bridge".to_owned(),
                    kind: "hue".to_owned(),
                    enabled: true,
                    last_send_at: Some("2026-06-15T17:00:00Z".to_owned()),
                    last_error: Some("boom".to_owned()),
                    backed_off_until: Some("2026-06-15T17:30:00Z".to_owned()),
                    backed_off_reason: Some("manual change detected".to_owned()),
                    hue_lights: Vec::new(),
                }],
            },
            als: None,
            monitors: Vec::new(),
        };
        status.smart_lighting.targets.push(SmartTargetStatus {
            name: "ha".to_owned(),
            kind: "webhook".to_owned(),
            enabled: true,
            credentials_configured: true,
            ..Default::default()
        });
        status.smart_lighting.targets.push(SmartTargetStatus {
            name: "strip".to_owned(),
            kind: "wled".to_owned(),
            enabled: false,
            ..Default::default()
        });
        (cfg, status)
    }

    #[test]
    fn lights_views_are_secret_free_in_json_and_human_output() {
        let (cfg, status) = lights_test_config_and_status();
        for view in [
            build_lights_view(&cfg, &status),
            build_lights_status_view(&cfg, &status),
            build_lights_show_view(&cfg, &status, "bridge"),
            build_lights_show_view(&cfg, &status, "ha"),
        ] {
            let text = serde_json::to_string(&view).unwrap();
            assert!(!text.contains("hue-token-secret"), "leaked token: {text}");
            assert!(!text.contains("bearer-secret"), "leaked bearer: {text}");
        }
        let human = format_lights_human(&build_lights_view(&cfg, &status));
        assert!(!human.contains("hue-token-secret"), "{human}");
        assert!(!human.contains("bearer-secret"), "{human}");
        assert!(human.contains("<redacted>"), "{human}");
        assert!(human.contains("manual change detected"), "{human}");
        assert!(human.contains("2026-06-15T17:30:00Z"), "{human}");
        let show = build_lights_show_view(&cfg, &status, "bridge");
        assert_eq!(show["name"], "bridge");
        assert_eq!(show["kind"], "hue");
        assert_eq!(show["token_configured"], true);
        assert_eq!(show["lights"][0]["recalibration"]["min_percent"], 10);
        assert!(build_lights_show_view(&cfg, &status, "missing").is_null());
    }

    #[test]
    fn lights_enable_command_maps_master_and_target() {
        assert_eq!(
            lights_set_enabled_command(true, None, true),
            LumosCommand::UpdateConfig(UpdateConfigParams {
                patch: json!({ "smart_lighting": { "enabled": true } })
            })
        );
        let (cfg, _status) = lights_test_config_and_status();
        let cmd = lights_set_enabled_command(false, Some("strip"), true);
        let LumosCommand::UpdateConfig(p) = cmd else {
            panic!("expected update_config");
        };
        assert_eq!(
            p.patch["smart_lighting"]["targets"]["strip"]["enabled"],
            true
        );
        let _ = cfg;
    }
}
