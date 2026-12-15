//! Shared JSON-RPC 2.0 IPC protocol types for `--daemon`, `--ui`, and `cli`.

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::config::AlsMode;
use crate::schedule::{NextSolarEvent, SolarPhase};
use crate::state::OverrideSource;

/// Windows Named Pipe endpoint shared between daemon, UI, and CLI.
pub const IPC_PIPE_NAME: &str = r"\\.\pipe\lumos-ipc-v1";

pub const JSONRPC_VERSION: &str = "2.0";

pub const RPC_PARSE_ERROR: i32 = -32700;
pub const RPC_INVALID_REQUEST: i32 = -32600;
pub const RPC_METHOD_NOT_FOUND: i32 = -32601;
pub const RPC_INVALID_PARAMS: i32 = -32602;
pub const RPC_INTERNAL_ERROR: i32 = -32603;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RpcId {
    Number(i64),
    Str(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<RpcId>,
    pub method: String,
    #[serde(default)]
    pub params: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i32,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    pub id: Option<RpcId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl JsonRpcResponse {
    pub fn success(id: Option<RpcId>, result: serde_json::Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn failure(id: Option<RpcId>, code: i32, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id,
            result: None,
            error: Some(RpcError {
                code,
                message: message.into(),
                data: None,
            }),
        }
    }
}

/// Pause modes matching SPEC 5.6: `"none" | "indefinite" | "until_sunrise" | { "minutes": u32 }`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PauseMode {
    None,
    Indefinite,
    UntilSunrise,
    Minutes(u32),
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum PauseKeyword {
    None,
    Indefinite,
    UntilSunrise,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PauseMinutes {
    minutes: u32,
}

impl Serialize for PauseMode {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::None => PauseKeyword::None.serialize(serializer),
            Self::Indefinite => PauseKeyword::Indefinite.serialize(serializer),
            Self::UntilSunrise => PauseKeyword::UntilSunrise.serialize(serializer),
            Self::Minutes(minutes) => PauseMinutes { minutes: *minutes }.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for PauseMode {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        if let Ok(keyword) = serde_json::from_value::<PauseKeyword>(value.clone()) {
            return Ok(match keyword {
                PauseKeyword::None => Self::None,
                PauseKeyword::Indefinite => Self::Indefinite,
                PauseKeyword::UntilSunrise => Self::UntilSunrise,
            });
        }
        if let Ok(mins) = serde_json::from_value::<PauseMinutes>(value) {
            return Ok(Self::Minutes(mins.minutes));
        }
        Err(serde::de::Error::custom(
            "expected \"none\", \"indefinite\", \"until_sunrise\", or {\"minutes\": <u32>}",
        ))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SetOverrideParams {
    #[serde(default)]
    pub monitor_id: Option<String>,
    #[serde(default)]
    pub kelvin: Option<u32>,
    #[serde(default)]
    pub sw_brightness: Option<f32>,
    #[serde(default)]
    pub hw_brightness: Option<u8>,
    #[serde(default)]
    pub commit_hardware: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetPauseParams {
    pub mode: PauseMode,
}

/// Per-monitor Pause (#75): `mode` mirrors the global Pause wire forms
/// (`"none"` clears this Monitor's entry only).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetMonitorPauseParams {
    pub monitor_id: String,
    pub mode: PauseMode,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplyProfileParams {
    pub name: String,
}

/// Dashboard time-of-day preview (#59): the daemon evaluates the schedule at
/// this synthetic UTC instant and applies gamma/software brightness only.
/// Never persisted; cleared with [`LumosCommand::ClearSchedulePreview`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SetSchedulePreviewParams {
    pub at: chrono::DateTime<chrono::Utc>,
}

/// Timed profile activation (#58): apply `name` for `minutes`, then expire
/// back to the otherwise-winning source. Runtime-only, never persisted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetTimedProfileParams {
    pub name: String,
    pub minutes: u32,
}

/// Read one generic VCP code on one monitor (#67): live panel read,
/// capability/denylist-gated daemon-side; zero hardware writes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetGenericVcpParams {
    pub monitor_id: String,
    pub code: u8,
}

/// Write one generic VCP code on one monitor (#67) as a `0..=100` percent of
/// the panel-reported range, through the per-monitor generic guard clock.
/// `interactive: true` marks an explicit user commit (slider release / CLI
/// set) that bypasses the scheduled delta/cooldown floors; the slider
/// debounce floor is enforced by the coordinator pending deadline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetGenericVcpParams {
    pub monitor_id: String,
    pub code: u8,
    pub percent: u8,
    #[serde(default)]
    pub interactive: bool,
}

/// Last-applied generic VCP percent for one code on one monitor (#67),
/// mirrored into [`MonitorStatus`] so Displays sliders seed from daemon
/// state instead of a live read on every status poll.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GenericVcpStatusValue {
    pub code: u8,
    pub percent: u8,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpdateConfigParams {
    pub patch: serde_json::Value,
}

/// Reads one Monitor's live DDC/CI contrast percent (#65).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GetContrastParams {
    pub monitor_id: String,
}

/// Sets (and saves) one Monitor's DDC/CI contrast percent `0..=100` (#65).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SetContrastParams {
    pub monitor_id: String,
    pub percent: u8,
}

/// Read one discrete DDC/CI value (#66): input source (`0x60`) or
/// colour preset (`0x14`) for one monitor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetInputSourceParams {
    pub monitor_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetColorPresetParams {
    pub monitor_id: String,
}

/// Pairs a Hue Bridge by manual address (#90): the user presses the
/// physical link button, the daemon creates a local API user and stores
/// its token only in the local config. No discovery, no cloud endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairHueBridgeParams {
    /// Smart-lighting target key to create/update.
    pub target: String,
    /// Manually entered Bridge address (LAN host/IP; validated local).
    pub host: String,
}

/// Lists a paired Bridge's lights with capability facts (#90): runtime
/// status only, never persisted as config.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListHueLightsParams {
    pub target: String,
}

/// Removes a Hue target (#90): deletes the local token, best-effort
/// bridge-side user deletion, and issues no light off-send.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoveHueBridgeParams {
    pub target: String,
}

/// One Hue light in smart-lighting status (#90): identity, selection,
/// and reported capability facts. Carries no secret material.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct HueLightStatus {
    pub id: String,
    pub name: String,
    pub light_type: String,
    pub modelid: String,
    pub reachable: bool,
    /// True when this light is in the positive inclusion selection
    /// (configured and enabled); unselected lights are never addressed.
    pub selected: bool,
    pub color_temperature_capable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirek_min: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirek_max: Option<u32>,
}

/// Write one caps-enumerated discrete DDC/CI value (#66). One-shot
/// panel verbs: never persisted and never re-applied by reconcile, so
/// they cannot fight the panel OSD state or Lumos's Kelvin path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetInputSourceParams {
    pub monitor_id: String,
    pub value: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetColorPresetParams {
    pub monitor_id: String,
    pub value: u8,
}

/// Result payload for discrete-value reads (#66).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetDiscreteVcpResponse {
    pub monitor_id: String,
    pub value: u8,
    pub label: String,
    /// Caps-enumerated valid values; empty for bare-code panels
    /// (present-but-unenumerated: reads allowed, sets not).
    pub valid_values: Vec<u8>,
}

/// Result payload for discrete-value writes (#66).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetDiscreteVcpResponse {
    pub monitor_id: String,
    pub value: u8,
    pub label: String,
    pub valid_values: Vec<u8>,
    /// `"written"` or `"skipped_by_guard"`.
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempts: Option<u32>,
}

/// Strongly typed Lumos IPC commands mapped to JSON-RPC method names.
#[derive(Debug, Clone, PartialEq)]
pub enum LumosCommand {
    GetStatus,
    GetConfig,
    SetOverride(SetOverrideParams),
    SetPause(SetPauseParams),
    /// Per-monitor Pause (#75), independent of the global Pause.
    SetMonitorPause(SetMonitorPauseParams),
    ApplyProfile(ApplyProfileParams),
    SetTimedProfile(SetTimedProfileParams),
    ReturnToAuto,
    /// Clears only manual temperature/brightness overrides (see
    /// [`crate::state::StateMachine::reset_offset`]).
    ResetOffset,
    UpdateConfig(UpdateConfigParams),
    SubscribeEvents,
    Shutdown,
    /// Temporary synthetic-time schedule preview (#59, gamma/software only).
    SetSchedulePreview(SetSchedulePreviewParams),
    /// Exits the synthetic-time preview, restoring the live target (#59).
    ClearSchedulePreview,
    /// Read-only diagnostics probe report (zero hardware writes).
    GetDiagnostics,
    /// Re-run the existing topology refresh, then return a fresh diagnostics report.
    Rescan,
    /// Live read of one generic VCP code (#67; zero hardware writes).
    GetGenericVcp(GetGenericVcpParams),
    /// Guarded write of one generic VCP code (#67).
    SetGenericVcp(SetGenericVcpParams),
    /// Read one Monitor's live DDC/CI contrast percent (#65).
    GetContrast(GetContrastParams),
    /// Set (and save) one Monitor's DDC/CI contrast percent (#65).
    SetContrast(SetContrastParams),
    /// Read the panel input source (`0x60`) for one monitor (#66).
    GetInputSource(GetInputSourceParams),
    /// Switch the panel input source (`0x60`) to a caps-valid value (#66).
    SetInputSource(SetInputSourceParams),
    /// Read the panel colour preset (`0x14`) for one monitor (#66).
    GetColorPreset(GetColorPresetParams),
    /// Write one caps-valid panel colour preset (`0x14`, #66). Panel
    /// internal only; Lumos Kelvin targets are untouched.
    SetColorPreset(SetColorPresetParams),
    /// Explicit smart-lighting sync-now (#89): bypasses the send interval
    /// and material gates on the next policy tick for every enabled
    /// target. Runtime-only; sends nothing itself.
    SyncSmartLights,
    /// Hue pairing (#90): manual Bridge address + link-button window;
    /// creates a local API user, token stored only in local config.
    PairHueBridge(PairHueBridgeParams),
    /// Lists a paired Bridge's lights + capability facts (#90).
    ListHueLights(ListHueLightsParams),
    /// Removes a Hue target (#90): local token deleted, best-effort
    /// bridge-side user deletion, no off-send.
    RemoveHueBridge(RemoveHueBridgeParams),
}

impl LumosCommand {
    pub fn into_request(self, id: Option<RpcId>) -> Result<JsonRpcRequest, serde_json::Error> {
        let (method, params) = match self {
            Self::GetStatus => ("get_status", serde_json::json!({})),
            Self::GetConfig => ("get_config", serde_json::json!({})),
            Self::SetOverride(p) => ("set_override", serde_json::to_value(p)?),
            Self::SetPause(p) => ("set_pause", serde_json::to_value(p)?),
            Self::SetMonitorPause(p) => ("set_monitor_pause", serde_json::to_value(p)?),
            Self::ApplyProfile(p) => ("apply_profile", serde_json::to_value(p)?),
            Self::SetTimedProfile(p) => ("set_timed_profile", serde_json::to_value(p)?),
            Self::ReturnToAuto => ("return_to_auto", serde_json::json!({})),
            Self::ResetOffset => ("reset_offset", serde_json::json!({})),
            Self::UpdateConfig(p) => ("update_config", serde_json::to_value(p)?),
            Self::SubscribeEvents => ("subscribe_events", serde_json::json!({})),
            Self::Shutdown => ("shutdown", serde_json::json!({})),
            Self::SetSchedulePreview(p) => ("set_schedule_preview", serde_json::to_value(p)?),
            Self::ClearSchedulePreview => ("clear_schedule_preview", serde_json::json!({})),
            Self::GetDiagnostics => ("get_diagnostics", serde_json::json!({})),
            Self::Rescan => ("rescan", serde_json::json!({})),
            Self::GetGenericVcp(p) => ("get_generic_vcp", serde_json::to_value(p)?),
            Self::SetGenericVcp(p) => ("set_generic_vcp", serde_json::to_value(p)?),
            Self::GetContrast(p) => ("get_contrast", serde_json::to_value(p)?),
            Self::SetContrast(p) => ("set_contrast", serde_json::to_value(p)?),
            Self::GetInputSource(p) => ("get_input_source", serde_json::to_value(p)?),
            Self::SetInputSource(p) => ("set_input_source", serde_json::to_value(p)?),
            Self::GetColorPreset(p) => ("get_color_preset", serde_json::to_value(p)?),
            Self::SetColorPreset(p) => ("set_color_preset", serde_json::to_value(p)?),
            Self::SyncSmartLights => ("sync_smart_lights", serde_json::json!({})),
            Self::PairHueBridge(p) => ("pair_hue_bridge", serde_json::to_value(p)?),
            Self::ListHueLights(p) => ("list_hue_lights", serde_json::to_value(p)?),
            Self::RemoveHueBridge(p) => ("remove_hue_bridge", serde_json::to_value(p)?),
        };
        Ok(JsonRpcRequest {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id,
            method: method.to_string(),
            params,
        })
    }

    pub fn from_request(req: &JsonRpcRequest) -> Result<Self, RpcError> {
        if req.jsonrpc != JSONRPC_VERSION {
            return Err(RpcError {
                code: RPC_INVALID_REQUEST,
                message: format!("unsupported jsonrpc version '{}'", req.jsonrpc),
                data: None,
            });
        }

        let parse_params = |val: &serde_json::Value| -> serde_json::Value {
            if val.is_null() {
                serde_json::json!({})
            } else {
                val.clone()
            }
        };

        match req.method.as_str() {
            "get_status" => Ok(Self::GetStatus),
            "get_config" => Ok(Self::GetConfig),
            "set_override" => serde_json::from_value(parse_params(&req.params))
                .map(Self::SetOverride)
                .map_err(|e| invalid_params(e.to_string())),
            "set_pause" => serde_json::from_value(parse_params(&req.params))
                .map(Self::SetPause)
                .map_err(|e| invalid_params(e.to_string())),
            "set_monitor_pause" => serde_json::from_value(parse_params(&req.params))
                .map(Self::SetMonitorPause)
                .map_err(|e| invalid_params(e.to_string())),
            "apply_profile" => serde_json::from_value(parse_params(&req.params))
                .map(Self::ApplyProfile)
                .map_err(|e| invalid_params(e.to_string())),
            "set_timed_profile" => serde_json::from_value(parse_params(&req.params))
                .map(Self::SetTimedProfile)
                .map_err(|e| invalid_params(e.to_string())),
            "return_to_auto" => Ok(Self::ReturnToAuto),
            "reset_offset" => Ok(Self::ResetOffset),
            "update_config" => serde_json::from_value(parse_params(&req.params))
                .map(Self::UpdateConfig)
                .map_err(|e| invalid_params(e.to_string())),
            "subscribe_events" => Ok(Self::SubscribeEvents),
            "shutdown" => Ok(Self::Shutdown),
            "set_schedule_preview" => serde_json::from_value(parse_params(&req.params))
                .map(Self::SetSchedulePreview)
                .map_err(|e| invalid_params(e.to_string())),
            "clear_schedule_preview" => Ok(Self::ClearSchedulePreview),
            "get_diagnostics" => Ok(Self::GetDiagnostics),
            "rescan" => Ok(Self::Rescan),
            "get_generic_vcp" => serde_json::from_value(parse_params(&req.params))
                .map(Self::GetGenericVcp)
                .map_err(|e| invalid_params(e.to_string())),
            "set_generic_vcp" => serde_json::from_value(parse_params(&req.params))
                .map(Self::SetGenericVcp)
                .map_err(|e| invalid_params(e.to_string())),
            "get_contrast" => serde_json::from_value(parse_params(&req.params))
                .map(Self::GetContrast)
                .map_err(|e| invalid_params(e.to_string())),
            "set_contrast" => serde_json::from_value(parse_params(&req.params))
                .map(Self::SetContrast)
                .map_err(|e| invalid_params(e.to_string())),
            "get_input_source" => serde_json::from_value(parse_params(&req.params))
                .map(Self::GetInputSource)
                .map_err(|e| invalid_params(e.to_string())),
            "set_input_source" => serde_json::from_value(parse_params(&req.params))
                .map(Self::SetInputSource)
                .map_err(|e| invalid_params(e.to_string())),
            "get_color_preset" => serde_json::from_value(parse_params(&req.params))
                .map(Self::GetColorPreset)
                .map_err(|e| invalid_params(e.to_string())),
            "set_color_preset" => serde_json::from_value(parse_params(&req.params))
                .map(Self::SetColorPreset)
                .map_err(|e| invalid_params(e.to_string())),
            "sync_smart_lights" => Ok(Self::SyncSmartLights),
            "pair_hue_bridge" => serde_json::from_value(parse_params(&req.params))
                .map(Self::PairHueBridge)
                .map_err(|e| invalid_params(e.to_string())),
            "list_hue_lights" => serde_json::from_value(parse_params(&req.params))
                .map(Self::ListHueLights)
                .map_err(|e| invalid_params(e.to_string())),
            "remove_hue_bridge" => serde_json::from_value(parse_params(&req.params))
                .map(Self::RemoveHueBridge)
                .map_err(|e| invalid_params(e.to_string())),
            other => Err(RpcError {
                code: RPC_METHOD_NOT_FOUND,
                message: format!("unknown method '{other}'"),
                data: None,
            }),
        }
    }
}

fn invalid_params(msg: String) -> RpcError {
    RpcError {
        code: RPC_INVALID_PARAMS,
        message: msg,
        data: None,
    }
}

/// Active Windows display color management pipeline mode for a monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitorColorMode {
    Sdr,
    Acm,
    Hdr,
}

impl MonitorColorMode {
    #[must_use]
    pub fn from_flags(hdr_active: bool, acm_active: bool) -> Self {
        if hdr_active {
            Self::Hdr
        } else if acm_active {
            Self::Acm
        } else {
            Self::Sdr
        }
    }

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Sdr => "SDR",
            Self::Acm => "ACM",
            Self::Hdr => "HDR",
        }
    }

    #[must_use]
    pub fn badge(self) -> Option<&'static str> {
        match self {
            Self::Sdr => None,
            Self::Acm => Some("ACM"),
            Self::Hdr => Some("HDR"),
        }
    }

    #[must_use]
    pub fn is_advanced(self) -> bool {
        !matches!(self, Self::Sdr)
    }
}

/// Active color transformation backend driving a monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ColorBackendKind {
    Gdi,
    Mhc2,
    Disabled,
    SkippedHdr,
    SkippedAcm,
    #[default]
    #[serde(other)]
    None,
}

impl ColorBackendKind {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Gdi => "gdi",
            Self::Mhc2 => "mhc2",
            Self::Disabled => "disabled",
            Self::SkippedHdr => "skipped_hdr",
            Self::SkippedAcm => "skipped_acm",
        }
    }

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::None => "None",
            Self::Gdi => "GDI",
            Self::Mhc2 => "MHC2",
            Self::Disabled => "Disabled",
            Self::SkippedHdr => "Skipped (HDR)",
            Self::SkippedAcm => "Skipped (ACM)",
        }
    }

    #[must_use]
    pub fn is_active(self) -> bool {
        matches!(self, Self::Gdi | Self::Mhc2)
    }

    #[must_use]
    pub fn is_mhc2(self) -> bool {
        matches!(self, Self::Mhc2)
    }
}

/// Virtual-desktop bounds of a Monitor (DISPLAYCONFIG/GDI `rcMonitor`),
/// used for physical-arrangement ordering in UI lists (#49).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MonitorBounds {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MonitorStatus {
    pub id: String,
    /// Resolved display name: user rename > live friendly name > saved
    /// label > Monitor ID fallback (see `MonitorConfig::effective_display_name`).
    pub friendly_name: String,
    pub is_primary: bool,
    pub hdr_active: bool,
    #[serde(default)]
    pub acm_active: bool,
    pub supports_ddcci: bool,
    pub supports_wmi_brightness: bool,
    pub current_kelvin: u32,
    pub software_brightness: f32,
    pub hardware_brightness: Option<u8>,
    pub override_source: OverrideSource,
    /// Hardware RGB Gain capabilities when known for this Monitor.
    #[serde(default)]
    pub rgb_gain_capabilities: Option<crate::color_backend::RgbGainCapabilities>,
    /// Parsed DDC/CI capabilities (#63: contrast range, colour-preset /
    /// input-source valid values, generic reported-code list) when a
    /// capabilities probe has landed for this Monitor.
    #[serde(default)]
    pub ddc_capabilities: Option<crate::color_backend::DdcCapabilities>,
    /// Last known DDC/CI contrast (`0x12`) percent for this Monitor (#65):
    /// the daemon-tracked applied value, else a live read taken at
    /// enumeration, else `None` until a read/write lands. `None` also
    /// means unsupported/unprobed — pair with `ddc_capabilities`.
    #[serde(default)]
    pub hardware_contrast_percent: Option<u8>,
    /// Last-known current input source (`0x60`, #66) from a successful
    /// read/write through Lumos; `None` until then (never probed on the
    /// status path, to keep status builds free of DDC traffic).
    #[serde(default)]
    pub input_source: Option<u8>,
    /// Last-known current colour preset (`0x14`, #66), same lifecycle
    /// as [`Self::input_source`].
    #[serde(default)]
    pub color_preset: Option<u8>,
    #[serde(default)]
    pub active_backend: ColorBackendKind,
    /// Hidden from Flyout/Dashboard lists (presentation only; CLI listings
    /// still include the monitor, flagged hidden).
    #[serde(default)]
    pub hidden: bool,
    /// DISPLAYCONFIG output technology label (e.g. `"HDMI"`,
    /// `"DisplayPort"`, `"Internal"`); `""` when unknown.
    #[serde(default)]
    pub connection_type: String,
    /// Virtual-desktop bounds for arrangement ordering; all-zero when
    /// topology did not report a position (discovery-order fallback).
    #[serde(default)]
    pub bounds: MonitorBounds,
    /// User-added generic VCP features from this Monitor's config (#67);
    /// Displays renders one labelled slider per entry, capability-gated.
    #[serde(default)]
    pub generic_vcp_features: Vec<crate::config::GenericVcpFeatureConfig>,
    /// Last-applied generic VCP percents (#67), sorted by code; seeds the
    /// Displays generic sliders.
    #[serde(default)]
    pub generic_vcp_values: Vec<GenericVcpStatusValue>,
    /// Brightness VCP override from this Monitor's config (#67); `None`
    /// means luminance `0x10` drives brightness as before.
    #[serde(default)]
    pub brightness_vcp: Option<u16>,
    /// Seconds until this Monitor's own Pause (#75) expires; `None` when
    /// not per-monitor paused or the Pause is indefinite (pair with
    /// `override_source == MonitorPause`, mirroring the global field).
    #[serde(default)]
    pub pause_remaining_secs: Option<u64>,
    /// `true` while the AmbientLight Override Source tier (#86) drives
    /// this Monitor's resolved target — i.e. `override_source ==
    /// "ambient_light"`. Always `false` in `display`/`off` ALS modes.
    #[serde(default)]
    pub als_active: bool,
    /// ALS-mapped brightness percent (0..=100) for this Monitor (#86):
    /// the backend-space percent when `als_active` is true, else the
    /// `display`-mode preview percent for `als_enabled` Monitors while
    /// the sensor fact is fresh. `None` when no mapping applies.
    #[serde(default)]
    pub als_mapped_percent: Option<f64>,
}

impl MonitorStatus {
    #[must_use]
    pub fn color_mode(&self) -> MonitorColorMode {
        MonitorColorMode::from_flags(self.hdr_active, self.acm_active)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub version: String,
    pub active_source: OverrideSource,
    pub solar_phase: SolarPhase,
    pub next_event: Option<NextSolarEvent>,
    pub pause_remaining_secs: Option<u64>,
    /// Active timed profile name (#58), mirrored from the state machine even
    /// when a higher tier (Pause/App Rule) masks its resolved source.
    #[serde(default)]
    pub timed_profile_name: Option<String>,
    #[serde(default)]
    pub timed_profile_remaining_secs: Option<u64>,
    pub extended_gamma_unlocked: bool,
    #[serde(default)]
    pub hdr_profiles_installed: bool,
    #[serde(default)]
    pub hotkey_errors: BTreeMap<String, String>,
    /// `true` when a manual temperature/brightness offset is stored in the
    /// state machine, even when Pause (or another higher tier) masks its
    /// resolved source. Gates the Flyout reset-offset chip.
    #[serde(default)]
    pub has_manual_offset: bool,
    /// `true` while a transient synthetic-time schedule preview is applied
    /// (#59); the UI badges its curve header from this flag.
    #[serde(default)]
    pub schedule_preview_active: bool,
    /// Live grayscale mode toggle (#73), mirrored from persisted
    /// `general.grayscale_enabled` so hotkey/CLI flips broadcast via
    /// `StateChanged` without a config round-trip.
    #[serde(default)]
    pub grayscale_enabled: bool,
    /// Smart-lighting worker status (#89): additive, serde-defaulted, and
    /// secret-free by construction (per-target kind/enabled/last-send/
    /// last-error/backed-off only — never tokens or bearer secrets).
    #[serde(default)]
    pub smart_lighting: SmartLightingStatus,
    /// Additive ALS status block (#86): effective mode, sensor
    /// availability + source label, latest raw/smoothed lux, and the
    /// last-sample age. `None` only in payloads that predate the field —
    /// current daemons always populate it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub als: Option<AlsStatus>,
    pub monitors: Vec<MonitorStatus>,
}

/// Per-target smart-lighting status reported by the daemon worker (#89).
/// Carries no secret material: kind/enabled/last-send/last-error/
/// backed-off expiry only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SmartTargetStatus {
    /// Target key (matches the `[smart_lighting.targets.<key>]` name).
    pub name: String,
    /// `"hue"`, `"wled"`, or `"webhook"`.
    pub kind: String,
    pub enabled: bool,
    /// RFC3339 instant of the last successful send, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_send_at: Option<String>,
    /// Last send error string (never contains secret material), if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// RFC3339 instant the manual-change back-off expires, if active.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backed_off_until: Option<String>,
    /// Whether this target has a stored secret configured (Hue pairing
    /// token / webhook bearer, #92): a boolean only — the secret value
    /// itself never rides status. Lets surfaces render masked-state
    /// truthfully without ever exposing the secret.
    #[serde(default)]
    pub credentials_configured: bool,
    /// Why the target is backed off (e.g. a manual change was detected
    /// while polling readback, #91); present only alongside
    /// `backed_off_until`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backed_off_reason: Option<String>,
    /// Hue lights with capability facts (#90); empty for non-Hue
    /// targets and before the first listing. Runtime status only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hue_lights: Vec<HueLightStatus>,
}

/// Additive smart-lighting block on [`DaemonStatus`] (#89).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SmartLightingStatus {
    /// `true` while `[smart_lighting] enabled` is set (the worker exists).
    pub enabled: bool,
    /// Per-target status, sorted by target name.
    #[serde(default)]
    pub targets: Vec<SmartTargetStatus>,
}

/// Ambient Light Sensor status block carried on [`DaemonStatus`] (#86).
///
/// `mode` is the configured `[als].mode` verbatim (`off` / `display` /
/// `auto`); `sensor_available` reports whether the Win32 producer has
/// seen a light sensor at all (independent of whether a fresh reading
/// exists right now); `sensor_source` names the producer when a reading
/// has been published; `raw_lux`/`smoothed_lux`/`sample_age_secs` mirror
/// the latest accepted fact and are `None`/`0` before the first sample.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct AlsStatus {
    /// Configured `[als].mode` (`off` default).
    #[serde(default)]
    pub mode: AlsMode,
    /// Whether the sensor producer has ever reported a light sensor.
    #[serde(default)]
    pub sensor_available: bool,
    /// Sensor source label (e.g. `"windows_light_sensor"`) once a
    /// reading has been published; `None` while no sensor has reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sensor_source: Option<String>,
    /// Newest accepted raw lux reading; `None` before the first sample.
    #[serde(default)]
    pub raw_lux: Option<f64>,
    /// Exponentially smoothed lux estimate; `None` before the first
    /// sample.
    #[serde(default)]
    pub smoothed_lux: Option<f64>,
    /// Age of the latest accepted sample in whole seconds at status
    /// build time; `0` when no sample exists yet.
    #[serde(default)]
    pub sample_age_secs: u64,
}

/// Read-only per-monitor diagnostics probe entry (#48).
///
/// Assembled daemon-side from backend/topology queries only; assembling a
/// report must never issue hardware writes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MonitorDiagnostics {
    pub monitor_id: String,
    pub friendly_name: String,
    #[serde(default)]
    pub connection_type: Option<String>,
    #[serde(default)]
    pub capabilities_string: Option<String>,
    /// Parsed DDC/CI capabilities (#63) when the capabilities probe has
    /// landed for this Monitor.
    #[serde(default)]
    pub ddc_capabilities: Option<crate::color_backend::DdcCapabilities>,
    #[serde(default)]
    pub active_backend: ColorBackendKind,
    /// Whether the AmbientLight Override Source tier (#86) drives this
    /// Monitor at report assembly time (snapshot of `als_active`).
    #[serde(default)]
    pub als_active: bool,
    /// ALS-mapped brightness percent for this Monitor at assembly time,
    /// mirroring [`MonitorStatus::als_mapped_percent`].
    #[serde(default)]
    pub als_mapped_percent: Option<f64>,
}

/// Read-only diagnostics report served over the existing IPC request/response (#48).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct DiagnosticsReport {
    pub monitors: Vec<MonitorDiagnostics>,
    /// Bounded recent daemon operation entries (newest last).
    #[serde(default)]
    pub operation_log: Vec<String>,
    /// ALS sensor snapshot carried into the report (#86): assembled from
    /// the already-published latest fact — zero sensor subscriptions and
    /// zero hardware writes. `None` when the daemon predates the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub als: Option<AlsStatus>,
}

impl DiagnosticsReport {
    /// Plain-text rendering for the Dashboard copy surface.
    #[must_use]
    pub fn render_text(&self) -> String {
        let mut out = String::from("Lumos diagnostics (read-only probe)\n");
        if self.monitors.is_empty() {
            out.push_str("No monitors reported by daemon.\n");
        }
        for mon in &self.monitors {
            out.push_str(&format!(
                "Monitor: {}\n  Friendly name: {}\n  Connection: {}\n  Active backend: {}\n  Capabilities: {}\n",
                mon.monitor_id,
                mon.friendly_name,
                mon.connection_type.as_deref().unwrap_or("Unknown"),
                mon.active_backend.label(),
                mon.capabilities_string.as_deref().unwrap_or("unavailable"),
            ));
            if let Some(ddc) = &mon.ddc_capabilities {
                let hex = |codes: &[u8]| {
                    codes
                        .iter()
                        .map(|c| format!("{c:02X}"))
                        .collect::<Vec<_>>()
                        .join(" ")
                };
                out.push_str(&format!(
                    "  DDC capabilities: contrast {}, color presets [{}], inputs [{}], reported VCP codes [{}]\n",
                    ddc.contrast.map_or_else(
                        || "absent".to_string(),
                        |r| format!("{}-{}", r.min, r.max),
                    ),
                    hex(&ddc.color_presets),
                    hex(&ddc.input_sources),
                    hex(&ddc.vcp_codes),
                ));
            }
            if mon.als_active || mon.als_mapped_percent.is_some() {
                out.push_str(&format!(
                    "  ALS: {} mapped {}%\n",
                    if mon.als_active { "active" } else { "inactive" },
                    mon.als_mapped_percent
                        .map_or_else(|| "n/a".to_string(), |p| format!("{p:.0}")),
                ));
            }
        }
        if let Some(als) = &self.als
            && (als.mode != AlsMode::Off || als.sensor_available)
        {
            out.push_str(&format!(
                "ALS sensor: mode {}, {}{}, raw {}, smoothed {}, sample age {}s\n",
                als.mode.as_str(),
                if als.sensor_available {
                    "available"
                } else {
                    "unavailable"
                },
                als.sensor_source
                    .as_deref()
                    .map_or(String::new(), |s| format!(" ({s})")),
                als.raw_lux
                    .map_or_else(|| "n/a".to_string(), |v| format!("{v:.1}")),
                als.smoothed_lux
                    .map_or_else(|| "n/a".to_string(), |v| format!("{v:.1}")),
                als.sample_age_secs,
            ));
        }
        out
    }

    /// Recent operation-log entries joined for the copy surface.
    #[must_use]
    pub fn operation_log_text(&self) -> String {
        self.operation_log.join("\n")
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
pub enum DaemonEvent {
    // Boxed: `DaemonStatus` grew past clippy's `large_enum_variant`
    // threshold with the #86 ALS block; the wire format is unchanged
    // (serde serializes `Box<T>` transparently).
    StateChanged(Box<DaemonStatus>),
    TopologyChanged {
        monitors: Vec<MonitorStatus>,
    },
    HdrModeChanged {
        monitor_id: String,
        hdr_active: bool,
        #[serde(default)]
        acm_active: bool,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pause_mode_matches_spec_json_format() {
        let to_json = |mode: &PauseMode| serde_json::to_string(mode).unwrap();
        assert_eq!(to_json(&PauseMode::None), r#""none""#);
        assert_eq!(to_json(&PauseMode::Indefinite), r#""indefinite""#);
        assert_eq!(to_json(&PauseMode::UntilSunrise), r#""until_sunrise""#);
        assert_eq!(to_json(&PauseMode::Minutes(45)), r#"{"minutes":45}"#);

        let from_json = |s: &str| serde_json::from_str::<PauseMode>(s).unwrap();
        assert_eq!(from_json(r#""until_sunrise""#), PauseMode::UntilSunrise);
        assert_eq!(from_json(r#"{"minutes":15}"#), PauseMode::Minutes(15));
        assert!(serde_json::from_str::<PauseMode>(r#"{"minutes":15,"extra":1}"#).is_err());
    }

    #[test]
    fn rpc_commands_round_trip() {
        let cmd = LumosCommand::SetOverride(SetOverrideParams {
            monitor_id: Some("DEL_41A2".to_string()),
            kelvin: Some(3400),
            sw_brightness: Some(0.85),
            hw_brightness: Some(60),
            commit_hardware: true,
        });
        let req = cmd.clone().into_request(Some(RpcId::Number(42))).unwrap();
        let json = serde_json::to_string(&req).unwrap();
        let decoded_req: JsonRpcRequest = serde_json::from_str(&json).unwrap();
        let parsed_cmd = LumosCommand::from_request(&decoded_req).unwrap();
        assert_eq!(parsed_cmd, cmd);

        let get_cfg = LumosCommand::GetConfig;
        let cfg_req = get_cfg
            .clone()
            .into_request(Some(RpcId::Number(43)))
            .unwrap();
        let cfg_json = serde_json::to_string(&cfg_req).unwrap();
        let decoded_cfg: JsonRpcRequest = serde_json::from_str(&cfg_json).unwrap();
        assert_eq!(LumosCommand::from_request(&decoded_cfg).unwrap(), get_cfg);

        let reset = LumosCommand::ResetOffset;
        let reset_req = reset.clone().into_request(Some(RpcId::Number(44))).unwrap();
        assert_eq!(reset_req.method, "reset_offset");
        let reset_json = serde_json::to_string(&reset_req).unwrap();
        let decoded_reset: JsonRpcRequest = serde_json::from_str(&reset_json).unwrap();
        assert_eq!(LumosCommand::from_request(&decoded_reset).unwrap(), reset);
    }

    #[test]
    fn schedule_preview_commands_round_trip_over_json_rpc() {
        use chrono::TimeZone;
        let at = chrono::Utc
            .with_ymd_and_hms(2026, 6, 15, 21, 30, 0)
            .unwrap();
        let cmd = LumosCommand::SetSchedulePreview(SetSchedulePreviewParams { at });
        let req = cmd.clone().into_request(Some(RpcId::Number(9))).unwrap();
        let decoded: JsonRpcRequest =
            serde_json::from_str(&serde_json::to_string(&req).unwrap()).unwrap();
        assert_eq!(decoded.method, "set_schedule_preview");
        assert_eq!(LumosCommand::from_request(&decoded).unwrap(), cmd);

        let clear = LumosCommand::ClearSchedulePreview;
        let req = clear.clone().into_request(Some(RpcId::Number(10))).unwrap();
        let decoded: JsonRpcRequest =
            serde_json::from_str(&serde_json::to_string(&req).unwrap()).unwrap();
        assert_eq!(decoded.method, "clear_schedule_preview");
        assert_eq!(LumosCommand::from_request(&decoded).unwrap(), clear);
    }

    #[test]
    fn set_timed_profile_round_trips_over_json_rpc() {
        let cmd = LumosCommand::SetTimedProfile(SetTimedProfileParams {
            name: "movie".to_string(),
            minutes: 150,
        });
        let req = cmd.clone().into_request(Some(RpcId::Number(9))).unwrap();
        assert_eq!(req.method, "set_timed_profile");
        let decoded: JsonRpcRequest =
            serde_json::from_str(&serde_json::to_string(&req).unwrap()).unwrap();
        assert_eq!(LumosCommand::from_request(&decoded).unwrap(), cmd);
    }

    #[test]
    fn generic_vcp_commands_round_trip_over_json_rpc() {
        for (cmd, method) in [
            (
                LumosCommand::GetGenericVcp(GetGenericVcpParams {
                    monitor_id: "MON_1".to_string(),
                    code: 0x62,
                }),
                "get_generic_vcp",
            ),
            (
                LumosCommand::SetGenericVcp(SetGenericVcpParams {
                    monitor_id: "MON_1".to_string(),
                    code: 0x62,
                    percent: 40,
                    interactive: true,
                }),
                "set_generic_vcp",
            ),
        ] {
            let req = cmd.clone().into_request(Some(RpcId::Number(3))).unwrap();
            assert_eq!(req.method, method);
            let decoded: JsonRpcRequest =
                serde_json::from_str(&serde_json::to_string(&req).unwrap()).unwrap();
            assert_eq!(LumosCommand::from_request(&decoded).unwrap(), cmd);
        }
    }

    #[test]
    fn status_timed_fields_default_from_v1_json() {
        let v1_json = serde_json::json!({
            "version": "0.1.0",
            "active_source": "scheduled",
            "solar_phase": "day",
            "next_event": null,
            "pause_remaining_secs": null,
            "extended_gamma_unlocked": false,
            "monitors": []
        });
        let status: DaemonStatus = serde_json::from_value(v1_json).expect("decode v1 status");
        assert_eq!(status.timed_profile_name, None);
        assert_eq!(status.timed_profile_remaining_secs, None);
        assert!(!status.grayscale_enabled);
    }

    #[test]
    fn diagnostics_commands_round_trip_over_json_rpc() {
        for (cmd, method) in [
            (LumosCommand::GetDiagnostics, "get_diagnostics"),
            (LumosCommand::Rescan, "rescan"),
        ] {
            let req = cmd.clone().into_request(Some(RpcId::Number(7))).unwrap();
            assert_eq!(req.method, method);
            let decoded: JsonRpcRequest =
                serde_json::from_str(&serde_json::to_string(&req).unwrap()).unwrap();
            assert_eq!(LumosCommand::from_request(&decoded).unwrap(), cmd);
        }
    }

    #[test]
    fn contrast_and_discrete_vcp_commands_round_trip_over_json_rpc() {
        for (cmd, method) in [
            (
                LumosCommand::GetContrast(GetContrastParams {
                    monitor_id: "M1".to_owned(),
                }),
                "get_contrast",
            ),
            (
                LumosCommand::SetContrast(SetContrastParams {
                    monitor_id: "M1".to_owned(),
                    percent: 65,
                }),
                "set_contrast",
            ),
            (
                LumosCommand::GetInputSource(GetInputSourceParams {
                    monitor_id: "DEL_41A2".to_owned(),
                }),
                "get_input_source",
            ),
            (
                LumosCommand::SetInputSource(SetInputSourceParams {
                    monitor_id: "DEL_41A2".to_owned(),
                    value: 0x12,
                }),
                "set_input_source",
            ),
            (
                LumosCommand::GetColorPreset(GetColorPresetParams {
                    monitor_id: "DEL_41A2".to_owned(),
                }),
                "get_color_preset",
            ),
            (
                LumosCommand::SetColorPreset(SetColorPresetParams {
                    monitor_id: "DEL_41A2".to_owned(),
                    value: 0x08,
                }),
                "set_color_preset",
            ),
        ] {
            let req = cmd.clone().into_request(Some(RpcId::Number(7))).unwrap();
            assert_eq!(req.method, method);
            let decoded: JsonRpcRequest =
                serde_json::from_str(&serde_json::to_string(&req).unwrap()).unwrap();
            assert_eq!(LumosCommand::from_request(&decoded).unwrap(), cmd);
        }
    }

    #[test]
    fn monitor_status_discrete_fields_default_from_v1_json() {
        let v1_json = serde_json::json!({
            "id": "MON_1",
            "friendly_name": "Test Display",
            "is_primary": true,
            "hdr_active": false,
            "supports_ddcci": true,
            "supports_wmi_brightness": false,
            "current_kelvin": 6500,
            "software_brightness": 1.0,
            "hardware_brightness": null,
            "override_source": "scheduled"
        });
        let decoded: MonitorStatus = serde_json::from_value(v1_json).expect("decode v1 monitor");
        assert_eq!(decoded.input_source, None);
        assert_eq!(decoded.color_preset, None);
    }

    #[test]
    fn diagnostics_report_text_contains_per_monitor_probe_fields_and_log() {
        let report = DiagnosticsReport {
            monitors: vec![MonitorDiagnostics {
                monitor_id: "DEL_41A2_SN123".to_owned(),
                friendly_name: "Dell U2723QE".to_owned(),
                connection_type: Some("HDMI".to_owned()),
                capabilities_string: Some("vcp(10 16(0 255) 18(0 255) 1A(0 255))".to_owned()),
                ddc_capabilities: Some(crate::color_backend::DdcCapabilities {
                    contrast: Some(crate::color_backend::VcpRange::new(0, 100)),
                    color_presets: vec![1, 3],
                    input_sources: vec![0x11],
                    vcp_codes: vec![0x10, 0x12],
                    vcp_ranges: vec![crate::color_backend::ReportedVcpRange {
                        code: 0x12,
                        min: 0,
                        max: 100,
                    }],
                }),
                active_backend: ColorBackendKind::Gdi,
                als_active: false,
                als_mapped_percent: None,
            }],
            operation_log: vec!["2026-12-09T00:00:00Z rescan".to_owned()],
            als: None,
        };

        let text = report.render_text();
        for needle in [
            "DEL_41A2_SN123",
            "Dell U2723QE",
            "HDMI",
            "GDI",
            "vcp(10 16(0 255) 18(0 255) 1A(0 255))",
            "contrast 0-100",
            "color presets [01 03]",
            "inputs [11]",
            "reported VCP codes [10 12]",
        ] {
            assert!(
                text.contains(needle),
                "report text missing {needle}: {text}"
            );
        }
        assert_eq!(report.operation_log_text(), "2026-12-09T00:00:00Z rescan");

        let roundtrip: DiagnosticsReport =
            serde_json::from_value(serde_json::to_value(&report).unwrap()).unwrap();
        assert_eq!(roundtrip, report);

        let no_caps = DiagnosticsReport {
            monitors: vec![MonitorDiagnostics {
                capabilities_string: None,
                connection_type: None,
                ..report.monitors[0].clone()
            }],
            operation_log: Vec::new(),
            als: None,
        };
        let text = no_caps.render_text();
        assert!(text.contains("Unknown"));
        assert!(text.contains("unavailable"));
        assert_eq!(no_caps.operation_log_text(), "");
    }

    #[test]
    fn unknown_method_and_bad_version_return_proper_rpc_errors() {
        let bad_ver = JsonRpcRequest {
            jsonrpc: "1.0".to_string(),
            id: Some(RpcId::Number(1)),
            method: "get_status".to_string(),
            params: serde_json::Value::Null,
        };
        let err = LumosCommand::from_request(&bad_ver).unwrap_err();
        assert_eq!(err.code, RPC_INVALID_REQUEST);

        let unknown = JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(RpcId::Str("abc".to_string())),
            method: "nonexistent".to_string(),
            params: serde_json::Value::Null,
        };
        let err = LumosCommand::from_request(&unknown).unwrap_err();
        assert_eq!(err.code, RPC_METHOD_NOT_FOUND);
    }

    #[test]
    fn daemon_event_serializes_tagged() {
        let evt = DaemonEvent::HdrModeChanged {
            monitor_id: "LG_123".to_string(),
            hdr_active: true,
            acm_active: false,
        };
        let json = serde_json::to_string(&evt).unwrap();
        let decoded: DaemonEvent = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, evt);
    }

    #[test]
    fn hdr_mode_changed_defaults_acm_active_from_v1_json() {
        // v1 payloads predate `acm_active`; they must decode with acm_active=false.
        let v1_json = serde_json::json!({
            "event": "hdr_mode_changed",
            "data": { "monitor_id": "LG_123", "hdr_active": true }
        });
        let decoded: DaemonEvent =
            serde_json::from_value(v1_json).expect("decode v1 HdrModeChanged");
        match decoded {
            DaemonEvent::HdrModeChanged {
                monitor_id,
                hdr_active,
                acm_active,
            } => {
                assert_eq!(monitor_id, "LG_123");
                assert!(hdr_active);
                assert!(!acm_active);
            }
            other => panic!("expected HdrModeChanged, got {other:?}"),
        }

        // New payloads carry acm_active and round-trip it.
        let with_acm = DaemonEvent::HdrModeChanged {
            monitor_id: "LG_123".to_string(),
            hdr_active: false,
            acm_active: true,
        };
        let encoded = serde_json::to_value(&with_acm).unwrap();
        assert_eq!(encoded["data"]["acm_active"], true);
        let roundtrip: DaemonEvent = serde_json::from_value(encoded).unwrap();
        assert_eq!(roundtrip, with_acm);
    }

    #[test]
    fn status_types_default_acm_active_and_hdr_profiles_installed_from_v1_json() {
        let v1_json = serde_json::json!({
            "version": "0.1.0",
            "active_source": "scheduled",
            "solar_phase": "day",
            "next_event": null,
            "pause_remaining_secs": null,
            "extended_gamma_unlocked": false,
            "monitors": [{
                "id": "MON_1",
                "friendly_name": "Test Display",
                "is_primary": true,
                "hdr_active": false,
                "supports_ddcci": false,
                "supports_wmi_brightness": false,
                "current_kelvin": 6500,
                "software_brightness": 1.0,
                "hardware_brightness": null,
                "override_source": "scheduled"
            }]
        });
        let status: DaemonStatus = serde_json::from_value(v1_json).expect("decode v1 status");
        assert!(!status.hdr_profiles_installed);
        assert!(!status.monitors[0].acm_active);

        let updated = DaemonStatus {
            hdr_profiles_installed: true,
            monitors: vec![MonitorStatus {
                acm_active: true,
                ..status.monitors[0].clone()
            }],
            ..status
        };
        let encoded = serde_json::to_value(&updated).expect("encode updated status");
        assert_eq!(encoded["hdr_profiles_installed"], true);
        assert_eq!(encoded["monitors"][0]["acm_active"], true);
    }

    #[test]
    fn daemon_status_hotkey_errors_defaults_empty_and_round_trips() {
        let prior_json = serde_json::json!({
            "version": "0.1.0",
            "active_source": "scheduled",
            "solar_phase": "day",
            "next_event": null,
            "pause_remaining_secs": null,
            "extended_gamma_unlocked": false,
            "hdr_profiles_installed": false,
            "monitors": []
        });
        let decoded: DaemonStatus =
            serde_json::from_value(prior_json).expect("decode prior DaemonStatus");
        assert!(decoded.hotkey_errors.is_empty());
        assert!(!decoded.has_manual_offset);

        let mut errors = std::collections::BTreeMap::new();
        errors.insert(
            "toggle_pause".to_string(),
            "Shortcut 'Ctrl+Alt+P' is already claimed by another application".to_string(),
        );
        let with_errors = DaemonStatus {
            hotkey_errors: errors.clone(),
            ..decoded
        };
        let roundtrip: DaemonStatus =
            serde_json::from_value(serde_json::to_value(&with_errors).unwrap()).unwrap();
        assert_eq!(roundtrip.hotkey_errors, errors);
    }

    #[test]
    fn sync_smart_lights_command_round_trips_over_json_rpc() {
        let cmd = LumosCommand::SyncSmartLights;
        let req = cmd.clone().into_request(Some(RpcId::Number(9))).unwrap();
        assert_eq!(req.method, "sync_smart_lights");
        let decoded: JsonRpcRequest =
            serde_json::from_str(&serde_json::to_string(&req).unwrap()).unwrap();
        assert_eq!(LumosCommand::from_request(&decoded).unwrap(), cmd);
        // Bare notification form (no id) also decodes.
        let bare: JsonRpcRequest =
            serde_json::from_str(r#"{"jsonrpc":"2.0","method":"sync_smart_lights","params":{}}"#)
                .unwrap();
        assert_eq!(
            LumosCommand::from_request(&bare).unwrap(),
            LumosCommand::SyncSmartLights
        );
    }

    #[test]
    fn hue_pairing_commands_round_trip_over_json_rpc() {
        for (cmd, method) in [
            (
                LumosCommand::PairHueBridge(PairHueBridgeParams {
                    target: "bridge".to_string(),
                    host: "192.168.1.10".to_string(),
                }),
                "pair_hue_bridge",
            ),
            (
                LumosCommand::ListHueLights(ListHueLightsParams {
                    target: "bridge".to_string(),
                }),
                "list_hue_lights",
            ),
            (
                LumosCommand::RemoveHueBridge(RemoveHueBridgeParams {
                    target: "bridge".to_string(),
                }),
                "remove_hue_bridge",
            ),
        ] {
            let req = cmd.clone().into_request(Some(RpcId::Number(7))).unwrap();
            assert_eq!(req.method, method);
            let decoded: JsonRpcRequest =
                serde_json::from_str(&serde_json::to_string(&req).unwrap()).unwrap();
            assert_eq!(LumosCommand::from_request(&decoded).unwrap(), cmd);
        }
    }

    #[test]
    fn daemon_status_smart_lighting_block_is_additive_and_secret_free() {
        // v1 payload without the block decodes with an empty default.
        let prior_json = serde_json::json!({
            "version": "0.8.0",
            "active_source": "scheduled",
            "solar_phase": "day",
            "next_event": null,
            "pause_remaining_secs": null,
            "extended_gamma_unlocked": false,
            "hdr_profiles_installed": false,
            "monitors": []
        });
        let decoded: DaemonStatus =
            serde_json::from_value(prior_json).expect("decode prior DaemonStatus");
        assert!(!decoded.smart_lighting.enabled);
        assert!(decoded.smart_lighting.targets.is_empty());

        // Populated block round-trips and never carries secret fields.
        let status = DaemonStatus {
            smart_lighting: SmartLightingStatus {
                enabled: true,
                targets: vec![SmartTargetStatus {
                    credentials_configured: true,
                    name: "bridge".to_string(),
                    kind: "hue".to_string(),
                    enabled: true,
                    last_send_at: Some("2026-12-14T10:00:00Z".to_string()),
                    last_error: Some("connect timeout".to_string()),
                    backed_off_until: Some("2026-12-14T10:30:00Z".to_string()),
                    backed_off_reason: Some("manual change detected".to_string()),
                    hue_lights: Vec::new(),
                }],
            },
            ..decoded
        };
        let encoded = serde_json::to_string(&status).expect("encode status");
        assert!(!encoded.contains("token"));
        assert!(!encoded.contains("secret"));
        let roundtrip: DaemonStatus =
            serde_json::from_str(&encoded).expect("decode roundtrip status");
        assert_eq!(roundtrip.smart_lighting, status.smart_lighting);
    }

    #[test]
    fn set_monitor_pause_round_trips_over_json_rpc_with_global_pause_modes() {
        for mode in [
            PauseMode::None,
            PauseMode::Indefinite,
            PauseMode::UntilSunrise,
            PauseMode::Minutes(45),
        ] {
            let cmd = LumosCommand::SetMonitorPause(SetMonitorPauseParams {
                monitor_id: "MON_2".to_string(),
                mode,
            });
            let req = cmd.clone().into_request(Some(RpcId::Number(5))).unwrap();
            assert_eq!(req.method, "set_monitor_pause");
            let decoded: JsonRpcRequest =
                serde_json::from_str(&serde_json::to_string(&req).unwrap()).unwrap();
            assert_eq!(LumosCommand::from_request(&decoded).unwrap(), cmd);
        }
        // Wire form mirrors global set_pause: {"monitor_id":…, "mode":{…}}.
        let req = LumosCommand::SetMonitorPause(SetMonitorPauseParams {
            monitor_id: "MON_2".to_string(),
            mode: PauseMode::Minutes(45),
        })
        .into_request(None)
        .unwrap();
        assert_eq!(req.params["monitor_id"], "MON_2");
        assert_eq!(req.params["mode"], serde_json::json!({ "minutes": 45 }));
    }

    #[test]
    fn monitor_status_pause_remaining_defaults_from_old_json_and_round_trips() {
        let v1_json = serde_json::json!({
            "id": "MON_1",
            "friendly_name": "Test Display",
            "is_primary": true,
            "hdr_active": false,
            "supports_ddcci": false,
            "supports_wmi_brightness": false,
            "current_kelvin": 6500,
            "software_brightness": 1.0,
            "hardware_brightness": null,
            "override_source": "monitor_pause"
        });
        let decoded: MonitorStatus = serde_json::from_value(v1_json).expect("decode v1 monitor");
        assert_eq!(decoded.pause_remaining_secs, None);
        assert_eq!(decoded.override_source.label(), "monitor_pause");

        let mut paused = decoded.clone();
        paused.pause_remaining_secs = Some(900);
        let val = serde_json::to_value(&paused).unwrap();
        assert_eq!(val["pause_remaining_secs"], 900);
        let roundtrip: MonitorStatus = serde_json::from_value(val).unwrap();
        assert_eq!(roundtrip.pause_remaining_secs, Some(900));
    }

    #[test]
    fn monitor_status_active_backend_serializes_snake_case_and_defaults_safely() {
        let v1_json = serde_json::json!({
            "id": "MON_1",
            "friendly_name": "Test Display",
            "is_primary": true,
            "hdr_active": true,
            "supports_ddcci": false,
            "supports_wmi_brightness": false,
            "current_kelvin": 6500,
            "software_brightness": 1.0,
            "hardware_brightness": null,
            "override_source": "scheduled"
        });
        let decoded: MonitorStatus = serde_json::from_value(v1_json).expect("decode v1 monitor");
        assert_eq!(decoded.active_backend, ColorBackendKind::None);

        let unknown_json = serde_json::json!({
            "id": "MON_1",
            "friendly_name": "Test Display",
            "is_primary": true,
            "hdr_active": true,
            "supports_ddcci": false,
            "supports_wmi_brightness": false,
            "current_kelvin": 6500,
            "software_brightness": 1.0,
            "hardware_brightness": null,
            "override_source": "scheduled",
            "active_backend": "future_backend_v9"
        });
        let unknown_decoded: MonitorStatus =
            serde_json::from_value(unknown_json).expect("unknown active_backend falls back");
        assert_eq!(unknown_decoded.active_backend, ColorBackendKind::None);

        for (kind, expected_json) in [
            (ColorBackendKind::None, "none"),
            (ColorBackendKind::Gdi, "gdi"),
            (ColorBackendKind::Mhc2, "mhc2"),
            (ColorBackendKind::Disabled, "disabled"),
            (ColorBackendKind::SkippedHdr, "skipped_hdr"),
            (ColorBackendKind::SkippedAcm, "skipped_acm"),
        ] {
            let mon = MonitorStatus {
                active_backend: kind,
                ..decoded.clone()
            };
            let val = serde_json::to_value(&mon).expect("serialize monitor");
            assert_eq!(val["active_backend"], expected_json);
            let roundtrip: MonitorStatus = serde_json::from_value(val).expect("roundtrip monitor");
            assert_eq!(roundtrip.active_backend, kind);
        }
    }

    /// v1 `MonitorStatus` JSON predates `als_active`/`als_mapped_percent`
    /// (#86): they must decode with safe defaults, and populated values
    /// must round-trip.
    #[test]
    fn monitor_status_als_fields_default_from_old_json_and_round_trip() {
        let v1_json = serde_json::json!({
            "id": "MON_1",
            "friendly_name": "Test Display",
            "is_primary": true,
            "hdr_active": false,
            "supports_ddcci": true,
            "supports_wmi_brightness": false,
            "current_kelvin": 6500,
            "software_brightness": 1.0,
            "hardware_brightness": null,
            "override_source": "ambient_light"
        });
        let decoded: MonitorStatus = serde_json::from_value(v1_json).expect("decode v1 monitor");
        assert!(!decoded.als_active);
        assert_eq!(decoded.als_mapped_percent, None);

        let mut als_mon = decoded.clone();
        als_mon.als_active = true;
        als_mon.als_mapped_percent = Some(42.5);
        let val = serde_json::to_value(&als_mon).unwrap();
        assert_eq!(val["als_active"], true);
        assert_eq!(val["als_mapped_percent"], 42.5);
        let roundtrip: MonitorStatus = serde_json::from_value(val).unwrap();
        assert!(roundtrip.als_active);
        assert_eq!(roundtrip.als_mapped_percent, Some(42.5));
    }

    /// v1 `DaemonStatus` JSON predates the additive `als` block (#86):
    /// it must decode as `None`, and a populated block must round-trip
    /// with every field serde-defaulted.
    #[test]
    fn daemon_status_als_block_defaults_from_old_json_and_round_trips() {
        let prior_json = serde_json::json!({
            "version": "0.8.0",
            "active_source": "scheduled",
            "solar_phase": "day",
            "next_event": null,
            "pause_remaining_secs": null,
            "extended_gamma_unlocked": false,
            "hdr_profiles_installed": false,
            "monitors": []
        });
        let decoded: DaemonStatus =
            serde_json::from_value(prior_json).expect("decode prior DaemonStatus");
        assert_eq!(decoded.als, None);

        let with_als = DaemonStatus {
            als: Some(AlsStatus {
                mode: AlsMode::Auto,
                sensor_available: true,
                sensor_source: Some("windows_light_sensor".to_string()),
                raw_lux: Some(350.0),
                smoothed_lux: Some(342.5),
                sample_age_secs: 3,
            }),
            ..decoded
        };
        let val = serde_json::to_value(&with_als).unwrap();
        assert_eq!(val["als"]["mode"], "auto");
        assert_eq!(val["als"]["sensor_available"], true);
        assert_eq!(val["als"]["sensor_source"], "windows_light_sensor");
        assert_eq!(val["als"]["raw_lux"], 350.0);
        assert_eq!(val["als"]["smoothed_lux"], 342.5);
        assert_eq!(val["als"]["sample_age_secs"], 3);
        let roundtrip: DaemonStatus = serde_json::from_value(val).unwrap();
        assert_eq!(roundtrip, with_als);

        // A partial `als` object still decodes: every field defaults.
        let partial: DaemonStatus = serde_json::from_value(serde_json::json!({
            "version": "0.9.0",
            "active_source": "scheduled",
            "solar_phase": "day",
            "next_event": null,
            "pause_remaining_secs": null,
            "extended_gamma_unlocked": false,
            "monitors": [],
            "als": { "mode": "display" }
        }))
        .expect("decode partial als block");
        let als = partial.als.expect("als block present");
        assert_eq!(als.mode, AlsMode::Display);
        assert!(!als.sensor_available);
        assert_eq!(als.sensor_source, None);
        assert_eq!(als.raw_lux, None);
        assert_eq!(als.smoothed_lux, None);
        assert_eq!(als.sample_age_secs, 0);
    }

    /// v1 `DiagnosticsReport` JSON predates the `als` block and the
    /// per-monitor ALS fields (#86): they decode with safe defaults, and
    /// a populated report round-trips.
    #[test]
    fn diagnostics_report_als_fields_default_from_old_json_and_round_trip() {
        let v1_json = serde_json::json!({
            "monitors": [{
                "monitor_id": "MON_1",
                "friendly_name": "Test Display",
                "active_backend": "gdi"
            }],
            "operation_log": ["2026-12-14T00:00:00Z get_diagnostics"]
        });
        let decoded: DiagnosticsReport =
            serde_json::from_value(v1_json).expect("decode v1 diagnostics");
        assert_eq!(decoded.als, None);
        assert!(!decoded.monitors[0].als_active);
        assert_eq!(decoded.monitors[0].als_mapped_percent, None);

        let populated = DiagnosticsReport {
            als: Some(AlsStatus {
                mode: AlsMode::Display,
                sensor_available: true,
                sensor_source: Some("windows_light_sensor".to_string()),
                raw_lux: Some(120.0),
                smoothed_lux: Some(118.0),
                sample_age_secs: 1,
            }),
            monitors: vec![MonitorDiagnostics {
                als_active: true,
                als_mapped_percent: Some(55.0),
                ..decoded.monitors[0].clone()
            }],
            ..decoded
        };
        let val = serde_json::to_value(&populated).unwrap();
        assert_eq!(val["als"]["mode"], "display");
        assert_eq!(val["monitors"][0]["als_active"], true);
        assert_eq!(val["monitors"][0]["als_mapped_percent"], 55.0);
        let roundtrip: DiagnosticsReport = serde_json::from_value(val).unwrap();
        assert_eq!(roundtrip, populated);
        assert!(roundtrip.render_text().contains("ALS sensor"));
        assert!(roundtrip.render_text().contains("ALS: active mapped 55%"));
    }
}
