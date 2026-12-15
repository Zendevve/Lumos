//! Smart-lighting core (#88, FR-19): the `[smart_lighting]` config section
//! plus the pure send policy/mapping that decides what the daemon worker
//! should send to each resolved smart-light target at an injected instant.
//!
//! Pure core rules apply: zero network/OS types, all time logic takes an
//! injected [`DateTime<Utc>`], and secrets (Hue API user token, webhook
//! bearer secret) live only in the local config file — `serde(skip_serializing)`
//! keeps them out of JSON/IPC surfaces while `to_toml_string` re-injects
//! them into the local TOML file, `Debug` redacts them, and they never
//! appear on any status type (there are none here by construction).

use std::collections::BTreeMap;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::str::FromStr;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::config::ConfigError;
use crate::schedule::SolarPhase;
use crate::state::{StateMachine, TargetDisplayState};

/// Minimum `send_interval_secs`, floored at the point of use (#88).
pub const MIN_SEND_INTERVAL_SECS: u64 = 5;
/// Default `send_interval_secs`.
pub const DEFAULT_SEND_INTERVAL_SECS: u64 = 15;
/// Inclusive validation bounds for `send_interval_secs`.
pub const SEND_INTERVAL_SECS_RANGE: std::ops::RangeInclusive<u64> = 1..=86_400;
/// Default `backoff_minutes` (the f.lux 30-minute behaviour).
pub const DEFAULT_BACKOFF_MINUTES: u32 = 30;
/// Inclusive validation bounds for `backoff_minutes`.
pub const BACKOFF_MINUTES_RANGE: std::ops::RangeInclusive<u32> = 1..=1440;
/// Default `poll_interval_secs` for readback divergence polling.
pub const DEFAULT_POLL_INTERVAL_SECS: u64 = 60;
/// Inclusive validation bounds for `poll_interval_secs`.
pub const POLL_INTERVAL_SECS_RANGE: std::ops::RangeInclusive<u64> = 5..=86_400;

/// Material-change threshold: mapped colour temperature shifts of at least
/// this many kelvin make a send material.
pub const MATERIAL_KELVIN_DELTA: f64 = 100.0;
/// Material-change threshold: mapped brightness shifts of at least this
/// many percentage points make a send material.
pub const MATERIAL_BRIGHTNESS_DELTA_PERCENT: i64 = 2;
/// Readback divergence: brightness differences beyond this many percent
/// count as a manual change.
pub const DIVERGENCE_BRIGHTNESS_DELTA_PERCENT: i64 = 10;
/// Readback divergence: colour-temperature differences beyond this many
/// kelvin count as a manual change.
pub const DIVERGENCE_KELVIN_DELTA: f64 = 500.0;

/// Synthetic monitor id used to resolve the shared Master target through
/// the existing state-machine seam: a config-less monitor resolves with
/// `sync_with_master` defaults and zero Calibration Offsets, i.e. exactly
/// the Master picture synced Monitors render (global/per-monitor Pause,
/// App Rules, profiles, and interactive overrides included).
pub const MASTER_MONITOR_ID: &str = "__lumos_master__";

// ---------------------------------------------------------------------------
// Config
// ---------------------------------------------------------------------------

/// Brightness recalibration endpoints (#88): the identity default `0..=100`
/// leaves percent space untouched; a configured range remaps the effective
/// brightness percent BEFORE vendor scaling (e.g. Hue's 1..=254).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SmartRecalibration {
    pub min_percent: u8,
    /// Defaults to 100 when absent so a lone `min_percent` edit keeps the
    /// top of the range anchored.
    #[serde(default = "default_recal_max_percent")]
    pub max_percent: u8,
}

fn default_recal_max_percent() -> u8 {
    100
}

impl Default for SmartRecalibration {
    /// Identity endpoints: percent space passes through untouched.
    fn default() -> Self {
        Self {
            min_percent: 0,
            max_percent: 100,
        }
    }
}

impl SmartRecalibration {
    /// Bounds the OUTPUT percent (#88): `min + pct/100 * (max - min)`, so
    /// the default `0..=100` is the identity, `max_percent = 20` caps a
    /// dim lamp at 20% output, and a nonzero `min_percent` floors the
    /// output. An inverted range (`min > max`) is rejected by
    /// [`Self::validate`] at save; `apply` stays total (clamped, never
    /// panics) so resolution over an unvalidated config cannot crash.
    #[must_use]
    pub fn apply(&self, percent: u8) -> u8 {
        let pct = f32::from(percent.min(100));
        let out = f32::from(self.min_percent)
            + pct / 100.0 * (f32::from(self.max_percent) - f32::from(self.min_percent));
        out.round().clamp(0.0, 100.0) as u8
    }

    fn validate(&self, field: &str) -> Result<(), ConfigError> {
        if self.min_percent > 100 || self.max_percent > 100 {
            return Err(ConfigError::Validation(format!(
                "{field} recalibration endpoints must not exceed 100"
            )));
        }
        if self.min_percent > self.max_percent {
            return Err(ConfigError::Validation(format!(
                "{field} recalibration min_percent ({}) must not exceed max_percent ({})",
                self.min_percent, self.max_percent
            )));
        }
        Ok(())
    }
}

/// Colour-temperature capability reported by a light at runtime (never
/// config): whether the light accepts mirek and its supported range.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum SmartLightCapability {
    /// White-only light: brightness/on sends only, no colour.
    BrightnessOnly,
    /// Colour-temperature light: mirek clamped to `min..=max`.
    ColorTemperature { mirek_min: u32, mirek_max: u32 },
}

/// Per-light options shared by every target kind (#88): enable, dusk-to-
/// dawn, and brightness recalibration endpoints.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SmartLightConfig {
    /// Stable per-light id within its target (Hue light id, WLED device id).
    pub id: String,
    pub enabled: bool,
    pub dusk_to_dawn: bool,
    pub recalibration: SmartRecalibration,
}

impl Default for SmartLightConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            enabled: true,
            dusk_to_dawn: false,
            recalibration: SmartRecalibration::default(),
        }
    }
}

/// Philips Hue Bridge target: local bridge host plus the paired local API
/// user token (secret — never serialized, redacted in `Debug`).
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HueTargetConfig {
    pub name: String,
    pub host: String,
    /// Paired local API user token. `skip_serializing` keeps it out of
    /// JSON/IPC output; `to_toml_string` writes it back into the local
    /// TOML file so save/load round-trips preserve it.
    #[serde(skip_serializing, default)]
    pub api_user_token: String,
    pub lights: Vec<SmartLightConfig>,
    pub enabled: bool,
    /// Runtime capability facts captured by listing the Bridge's lights
    /// (#90): keyed by light id, never serialized to config/IPC (the
    /// bridge remains the source of truth; list_hue_lights refreshes
    /// them). Sends are capability-driven: only lights listed as
    /// ColorTemperature receive ct.
    #[serde(skip, default)]
    pub capabilities: BTreeMap<String, HueLightRuntime>,
}

impl fmt::Debug for HueTargetConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HueTargetConfig")
            .field("name", &self.name)
            .field("host", &self.host)
            .field("api_user_token", &"<redacted>")
            .field("lights", &self.lights)
            .field("enabled", &self.enabled)
            .field("capabilities", &self.capabilities)
            .finish()
    }
}

impl Default for HueTargetConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            host: String::new(),
            api_user_token: String::new(),
            lights: Vec::new(),
            enabled: true,
            capabilities: BTreeMap::new(),
        }
    }
}

/// Runtime facts reported by one Hue light when the Bridge's lights are
/// listed (#90). Runtime status only — never persisted to config.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HueLightRuntime {
    pub name: String,
    pub light_type: String,
    pub modelid: String,
    pub reachable: bool,
    pub capability: SmartLightCapability,
}

/// Outcome of parsing one POST /api pairing response (#90; vendor Hue
/// API docs: response is an array whose first element carries either a
/// success.username or an error object; error type 101 means the
/// link-button window is still open).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HuePairOutcome {
    Paired(String),
    LinkButtonNotPressed,
    Failed(String),
}

/// Parses a Hue POST /api response body. Pure: no I/O, no clock.
#[must_use]
pub fn parse_hue_pair_response(body: &serde_json::Value) -> HuePairOutcome {
    let first = body.as_array().and_then(|a| a.first());
    let Some(first) = first else {
        return HuePairOutcome::Failed("pairing: unexpected bridge response".to_string());
    };
    if let Some(username) = first
        .get("success")
        .and_then(|s| s.get("username"))
        .and_then(serde_json::Value::as_str)
        .filter(|u| !u.trim().is_empty())
    {
        return HuePairOutcome::Paired(username.to_string());
    }
    if let Some(err) = first.get("error") {
        let description = err
            .get("description")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("unknown bridge error");
        let err_type = err.get("type").and_then(serde_json::Value::as_i64);
        if err_type == Some(101) || description.to_ascii_lowercase().contains("link button") {
            return HuePairOutcome::LinkButtonNotPressed;
        }
        return HuePairOutcome::Failed(format!("pairing refused by bridge: {description}"));
    }
    HuePairOutcome::Failed("pairing: unexpected bridge response".to_string())
}

fn mirek_bound(obj: &serde_json::Value, keys: &[&str]) -> Option<u32> {
    keys.iter()
        .find_map(|k| obj.get(*k).and_then(serde_json::Value::as_u64))
        .map(|v| u32::try_from(v).unwrap_or(u32::MAX))
}

/// Derives a light's colour-temperature capability from its reported
/// facts (#90): capabilities ct ranges when present, otherwise a
/// colour-temperature-capable type, otherwise brightness-only. Mirek
/// bounds default to the vendor 153..=500 range when unreported.
#[must_use]
pub fn hue_light_capability(light: &serde_json::Value) -> SmartLightCapability {
    let caps = light.get("capabilities");
    let ct_range = caps.and_then(|c| {
        let direct = c.get("control").and_then(|ctl| ctl.get("ct"));
        let colorct = c.get("colorct").and_then(|cc| cc.get("ct").or(Some(cc)));
        let either = direct.or(colorct).or_else(|| c.get("ct"));
        either.and_then(|ct| {
            let min = mirek_bound(ct, &["min", "min_mirek"]);
            let max = mirek_bound(ct, &["max", "max_mirek"]);
            match (min, max) {
                (Some(lo), Some(hi)) => Some((lo, hi)),
                _ => None,
            }
        })
    });
    let has_colorct = caps.is_some_and(|c| c.get("colorct").is_some());
    let light_type = light
        .get("type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let ct_capable_type =
        light_type.contains("color temperature") || light_type.contains("extended color");
    if let Some((mirek_min, mirek_max)) = ct_range {
        return SmartLightCapability::ColorTemperature {
            mirek_min,
            mirek_max,
        };
    }
    if has_colorct || ct_capable_type {
        return SmartLightCapability::ColorTemperature {
            mirek_min: 153,
            mirek_max: 500,
        };
    }
    SmartLightCapability::BrightnessOnly
}

/// Parses a GET /api/token/lights response (object keyed by light id)
/// into runtime facts. Pure: malformed entries degrade, never panic.
#[must_use]
pub fn parse_hue_lights_response(body: &serde_json::Value) -> BTreeMap<String, HueLightRuntime> {
    let mut out = BTreeMap::new();
    let Some(map) = body.as_object() else {
        return out;
    };
    for (id, light) in map {
        let text = |key: &str| {
            light
                .get(key)
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        let reachable = light
            .get("state")
            .and_then(|s| s.get("reachable"))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        out.insert(
            id.clone(),
            HueLightRuntime {
                name: text("name"),
                light_type: text("type"),
                modelid: text("modelid"),
                reachable,
                capability: hue_light_capability(light),
            },
        );
    }
    out
}

/// WLED target: a LAN host/address; per-device options live on the single
/// implicit light entry (`lights` may hold one entry for per-device options).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WledTargetConfig {
    pub name: String,
    pub host: String,
    /// Single-device options (id ignored; use `""` or `"main"`).
    pub light: SmartLightConfig,
    pub enabled: bool,
}

impl Default for WledTargetConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            host: String::new(),
            light: SmartLightConfig::default(),
            enabled: true,
        }
    }
}

/// Generic LAN webhook target (the Home Assistant webhook shape): a local
/// URL plus an optional bearer secret (never serialized, redacted in
/// `Debug`). Fire-only: no readback, so no manual-change back-off.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WebhookTargetConfig {
    pub name: String,
    pub url: String,
    /// Optional `Authorization: Bearer` secret. `skip_serializing` keeps
    /// it out of JSON/IPC output; `to_toml_string` writes it back into
    /// the local TOML file so save/load round-trips preserve it.
    #[serde(skip_serializing, default)]
    pub bearer_secret: String,
    /// Dusk-to-dawn gating (#88 per-target options): when set, the
    /// webhook fires `on: false` once on the day side instead of
    /// following the Master target around the clock.
    pub dusk_to_dawn: bool,
    /// Brightness recalibration endpoints bounding the payload's
    /// `brightness_percent` output (#88) — same semantics as Hue/WLED.
    #[serde(default)]
    pub recalibration: SmartRecalibration,
    pub enabled: bool,
}

impl fmt::Debug for WebhookTargetConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebhookTargetConfig")
            .field("name", &self.name)
            .field("url", &self.url)
            .field(
                "bearer_secret",
                &if self.bearer_secret.is_empty() {
                    "<none>"
                } else {
                    "<redacted>"
                },
            )
            .field("dusk_to_dawn", &self.dusk_to_dawn)
            .field("recalibration", &self.recalibration)
            .field("enabled", &self.enabled)
            .finish()
    }
}

impl Default for WebhookTargetConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            url: String::new(),
            bearer_secret: String::new(),
            dusk_to_dawn: false,
            recalibration: SmartRecalibration::default(),
            enabled: true,
        }
    }
}

/// One smart-lighting target, discriminated by `kind` in TOML.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SmartTargetConfig {
    Hue(HueTargetConfig),
    Wled(WledTargetConfig),
    Webhook(WebhookTargetConfig),
}

impl SmartTargetConfig {
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Hue(t) => &t.name,
            Self::Wled(t) => &t.name,
            Self::Webhook(t) => &t.name,
        }
    }

    #[must_use]
    pub fn enabled(&self) -> bool {
        match self {
            Self::Hue(t) => t.enabled,
            Self::Wled(t) => t.enabled,
            Self::Webhook(t) => t.enabled,
        }
    }

    /// Per-target dusk-to-dawn flag: Hue reports whether any light is
    /// flagged, WLED/webhook report their single per-target flag (#88).
    #[must_use]
    pub fn dusk_to_dawn(&self) -> bool {
        match self {
            Self::Hue(t) => t.lights.iter().any(|l| l.dusk_to_dawn),
            Self::Wled(t) => t.light.dusk_to_dawn,
            Self::Webhook(t) => t.dusk_to_dawn,
        }
    }

    /// Per-target/per-light enable check used by the policy: a target is
    /// sendable when enabled and at least one light/device entry is
    /// enabled (Hue), or the single entry is enabled (WLED). Webhook
    /// targets carry no per-light selection.
    #[must_use]
    pub fn sendable_lights(&self) -> Vec<&SmartLightConfig> {
        match self {
            Self::Hue(t) => t.lights.iter().filter(|l| l.enabled).collect(),
            Self::Wled(t) => {
                if t.light.enabled {
                    vec![&t.light]
                } else {
                    Vec::new()
                }
            }
            Self::Webhook(_) => Vec::new(),
        }
    }
}

impl SmartTargetConfig {
    /// Runtime capability for a Hue light id (None for other kinds or
    /// lights never listed): sends are brightness-only until a listing
    /// reports colour-temperature support (#90).
    #[must_use]
    pub fn hue_capability(&self, light_id: &str) -> Option<SmartLightCapability> {
        match self {
            Self::Hue(t) => t.capabilities.get(light_id).map(|r| r.capability),
            Self::Wled(_) | Self::Webhook(_) => None,
        }
    }

    /// Capability map for sent_states_for_target (#90).
    #[must_use]
    pub fn hue_capabilities(&self) -> BTreeMap<String, SmartLightCapability> {
        match self {
            Self::Hue(t) => t
                .capabilities
                .iter()
                .map(|(id, r)| (id.clone(), r.capability))
                .collect(),
            Self::Wled(_) | Self::Webhook(_) => BTreeMap::new(),
        }
    }
}

impl fmt::Debug for SmartTargetConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Hue(t) => f.debug_tuple("Hue").field(t).finish(),
            Self::Wled(t) => f.debug_tuple("Wled").field(t).finish(),
            Self::Webhook(t) => f.debug_tuple("Webhook").field(t).finish(),
        }
    }
}

/// `[smart_lighting]` config section (#88). `enabled` defaults `false`:
/// the disabled state performs zero sockets, zero discovery, zero polls —
/// today's zero-network posture.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SmartLightingConfig {
    pub enabled: bool,
    pub send_interval_secs: u64,
    pub backoff_minutes: u32,
    pub poll_interval_secs: u64,
    /// Targets keyed by unique name (`[smart_lighting.targets.<name>]`).
    pub targets: BTreeMap<String, SmartTargetConfig>,
}

impl Default for SmartLightingConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            send_interval_secs: DEFAULT_SEND_INTERVAL_SECS,
            backoff_minutes: DEFAULT_BACKOFF_MINUTES,
            poll_interval_secs: DEFAULT_POLL_INTERVAL_SECS,
            targets: BTreeMap::new(),
        }
    }
}

impl SmartLightingConfig {
    /// Validates the section: timing ranges, per-target endpoint locality
    /// (private/loopback/link-local literal IPs or LAN hostnames — public
    /// destinations rejected at save), recalibration bounds, and target
    /// name/key agreement.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if !SEND_INTERVAL_SECS_RANGE.contains(&self.send_interval_secs) {
            return Err(ConfigError::Validation(format!(
                "smart_lighting.send_interval_secs ({}) must be within {SEND_INTERVAL_SECS_RANGE:?}",
                self.send_interval_secs
            )));
        }
        if !BACKOFF_MINUTES_RANGE.contains(&self.backoff_minutes) {
            return Err(ConfigError::Validation(format!(
                "smart_lighting.backoff_minutes ({}) must be within {BACKOFF_MINUTES_RANGE:?}",
                self.backoff_minutes
            )));
        }
        if !POLL_INTERVAL_SECS_RANGE.contains(&self.poll_interval_secs) {
            return Err(ConfigError::Validation(format!(
                "smart_lighting.poll_interval_secs ({}) must be within {POLL_INTERVAL_SECS_RANGE:?}",
                self.poll_interval_secs
            )));
        }
        for (key, target) in &self.targets {
            if key.trim().is_empty() {
                return Err(ConfigError::Validation(
                    "smart_lighting target key cannot be empty".to_string(),
                ));
            }
            if target.name().trim() != key {
                return Err(ConfigError::Validation(format!(
                    "smart_lighting target '{key}' name field must match its key"
                )));
            }
            match target {
                SmartTargetConfig::Hue(t) => {
                    validate_local_endpoint(
                        &format!("smart_lighting.targets.{key}.host"),
                        &t.host,
                    )?;
                    if t.api_user_token.trim().is_empty() {
                        return Err(ConfigError::Validation(format!(
                            "smart_lighting.targets.{key} (hue) requires api_user_token"
                        )));
                    }
                    let mut seen = std::collections::BTreeSet::new();
                    for light in &t.lights {
                        if light.id.trim().is_empty() {
                            return Err(ConfigError::Validation(format!(
                                "smart_lighting.targets.{key} light id cannot be empty"
                            )));
                        }
                        if !seen.insert(light.id.trim().to_string()) {
                            return Err(ConfigError::Validation(format!(
                                "smart_lighting.targets.{key} has duplicate light id '{}'",
                                light.id
                            )));
                        }
                        light
                            .recalibration
                            .validate(&format!("smart_lighting.targets.{key}.lights"))?;
                    }
                }
                SmartTargetConfig::Wled(t) => {
                    validate_local_endpoint(
                        &format!("smart_lighting.targets.{key}.host"),
                        &t.host,
                    )?;
                    if t.light.id.trim().is_empty() {
                        // Single implicit device: empty id is fine, but a
                        // set id must not collide semantics — accept any.
                    }
                    t.light
                        .recalibration
                        .validate(&format!("smart_lighting.targets.{key}.light"))?;
                }
                SmartTargetConfig::Webhook(t) => {
                    validate_webhook_url(&format!("smart_lighting.targets.{key}.url"), &t.url)?;
                    t.recalibration
                        .validate(&format!("smart_lighting.targets.{key}"))?;
                }
            }
        }
        Ok(())
    }

    /// Effective send interval floored at [`MIN_SEND_INTERVAL_SECS`] at the
    /// point of use (AGENTS.md floor-at-use rule).
    /// Restores smart-lighting secrets and runtime capabilities that the
    /// JSON merge-patch path cannot carry (api_user_token /
    /// bearer_secret are skip_serializing; capabilities are
    /// runtime-only): a target present under the same key and kind in
    /// previous keeps its secret (unless the patch set a new one) and,
    /// for Hue, its listed capability facts. Removed or re-kinded
    /// targets lose both — removal deletes the local token (#90).
    pub fn preserve_secrets_and_capabilities(&mut self, previous: &Self) {
        for (key, target) in &mut self.targets {
            let Some(prev) = previous.targets.get(key) else {
                continue;
            };
            match (target, prev) {
                (SmartTargetConfig::Hue(next), SmartTargetConfig::Hue(prev))
                    if next.api_user_token.trim().is_empty() =>
                {
                    next.api_user_token = prev.api_user_token.clone();
                    next.capabilities = prev.capabilities.clone();
                }
                (SmartTargetConfig::Hue(next), SmartTargetConfig::Hue(prev)) => {
                    next.capabilities = prev.capabilities.clone();
                }
                (SmartTargetConfig::Webhook(next), SmartTargetConfig::Webhook(prev))
                    if next.bearer_secret.trim().is_empty() =>
                {
                    next.bearer_secret = prev.bearer_secret.clone();
                }
                _ => {}
            }
        }
    }

    #[must_use]
    pub fn effective_send_interval(&self) -> Duration {
        Duration::seconds(self.send_interval_secs.max(MIN_SEND_INTERVAL_SECS) as i64)
    }

    /// Effective manual-change back-off duration.
    #[must_use]
    pub fn effective_backoff(&self) -> Duration {
        Duration::minutes(i64::from(self.backoff_minutes))
    }

    /// Effective readback poll interval.
    #[must_use]
    pub fn effective_poll_interval(&self) -> Duration {
        Duration::seconds(self.poll_interval_secs.max(1) as i64)
    }
}

// ---------------------------------------------------------------------------
// Endpoint validation (local-only destinations)
// ---------------------------------------------------------------------------

fn is_private_ipv4(ip: &Ipv4Addr) -> bool {
    // Private / loopback / link-local only (story 28). CGNAT
    // 100.64.0.0/10 is shared address space, not a private LAN range,
    // so it is deliberately NOT accepted here.
    ip.is_private() || ip.is_loopback() || ip.is_link_local()
}

fn is_private_ipv6(ip: &Ipv6Addr) -> bool {
    // ::1 loopback, fc00::/7 unique-local, fe80::/10 link-local.
    ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local()
}

fn is_local_ip_literal(host: &str) -> Option<bool> {
    // Bracketed IPv6 (`[fe80::1]`) parses via IpAddr only without brackets.
    let trimmed = host.trim();
    let candidate = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    match IpAddr::from_str(candidate) {
        Ok(IpAddr::V4(v4)) => Some(is_private_ipv4(&v4)),
        Ok(IpAddr::V6(v6)) => {
            // IPv4-mapped IPv6 (::ffff:a.b.c.d) inherits the v4 rules.
            if let Some(mapped) = v6.to_ipv4_mapped() {
                Some(is_private_ipv4(&mapped))
            } else {
                Some(is_private_ipv6(&v6))
            }
        }
        Err(_) => None,
    }
}

/// Whether a bare host (no scheme/port) names a LAN destination: a private/
/// loopback/link-local IP literal, or a user-entered LAN hostname. Public
/// IP literals and public-looking DNS names are rejected.
#[must_use]
pub fn is_local_endpoint_host(host: &str) -> bool {
    let host = host.trim().trim_end_matches('.');
    if host.is_empty() {
        return false;
    }
    if let Some(local) = is_local_ip_literal(host) {
        return local;
    }
    // Hostname rules: single-label names are LAN hostnames; multi-label
    // names must end in a recognised local suffix — anything else is a
    // public DNS name and is rejected.
    if host.contains(':') {
        return false; // stray port/IPv6 fragment without brackets
    }
    let labels: Vec<&str> = host.split('.').collect();
    if labels.iter().any(|l| l.is_empty()) {
        return false;
    }
    if labels.len() == 1 {
        // All-numeric single label that failed IP parsing is not a host.
        return !labels[0].chars().all(|c| c.is_ascii_digit());
    }
    const LOCAL_SUFFIXES: [&str; 6] = ["local", "lan", "internal", "home", "corp", "home.arpa"];
    LOCAL_SUFFIXES.iter().any(|suffix| {
        host.len() > suffix.len()
            && host.ends_with(suffix)
            && host[..host.len() - suffix.len()].ends_with('.')
    })
}

fn validate_local_endpoint(field: &str, host: &str) -> Result<(), ConfigError> {
    if !is_local_endpoint_host(host) {
        return Err(ConfigError::Validation(format!(
            "{field} ('{host}') must be a local destination: private/loopback/link-local IP or LAN hostname"
        )));
    }
    Ok(())
}

/// Extracts and locally validates the host of a webhook URL. Only `http`
/// and `https` schemes on local destinations are accepted.
fn validate_webhook_url(field: &str, url: &str) -> Result<(), ConfigError> {
    let url = url.trim();
    let (scheme, rest) = url.split_once("://").ok_or_else(|| {
        ConfigError::Validation(format!("{field} ('{url}') must be an http(s) URL"))
    })?;
    if scheme != "http" && scheme != "https" {
        return Err(ConfigError::Validation(format!(
            "{field} scheme '{scheme}' must be http or https"
        )));
    }
    // Authority = up to the first '/', '?', or '#'.
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let hostport = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(bracketed) = hostport.strip_prefix('[') {
        // [v6]:port
        bracketed
            .split(']')
            .next()
            .map(|h| format!("[{h}]"))
            .unwrap_or_default()
    } else {
        hostport.split(':').next().unwrap_or("").to_string()
    };
    validate_local_endpoint(field, &host)
}

// ---------------------------------------------------------------------------
// Mapping (pure functions over injected values)
// ---------------------------------------------------------------------------

/// Kelvin -> mirek (micro-recipcal-degree) colour temperature for Hue.
/// `1_000_000 / kelvin`, clamped into the light's reported `mirek_min..=
/// mirek_max` range (defaults `153..=500` when the caller passes the
/// capability's stored bounds). Non-finite input maps to neutral 6500K.
#[must_use]
pub fn kelvin_to_mirek(kelvin: f64, mirek_min: u32, mirek_max: u32) -> u32 {
    let k = if kelvin.is_finite() {
        kelvin.clamp(1_000.0, 10_000.0)
    } else {
        6_500.0
    };
    let mirek = (1_000_000.0 / k).round() as u32;
    mirek.clamp(mirek_min.min(mirek_max), mirek_min.max(mirek_max))
}

/// Percent brightness -> Hue vendor 1..=254 scale (0% maps to 1 so "off"
/// is always an explicit `on=false`, never brightness 0 ambiguity).
#[must_use]
pub fn hue_brightness_scale(percent: u8) -> u8 {
    let p = f32::from(percent.min(100));
    (1.0 + p / 100.0 * 253.0).round().clamp(1.0, 254.0) as u8
}

/// Effective brightness percent of the resolved Master target: the managed
/// hardware percent when hardware brightness is scheduled, else the
/// software percent scaled to 0..=100.
#[must_use]
pub fn effective_brightness_percent(target: &TargetDisplayState) -> u8 {
    if let Some(hw) = target.hw_brightness {
        return hw.min(100);
    }
    let sw = if target.sw_brightness.is_finite() {
        target.sw_brightness.clamp(0.1, 1.0)
    } else {
        1.0
    };
    (sw * 100.0).round().clamp(0.0, 100.0) as u8
}

/// Whether `phase` is a night-side Solar Phase for dusk-to-dawn targets:
/// sunset transition, night, sunrise transition, and polar night; static
/// mode counts as on (handled by the caller treating `Static` as night).
#[must_use]
pub fn is_night_phase(phase: SolarPhase) -> bool {
    matches!(
        phase,
        SolarPhase::SunsetTransition
            | SolarPhase::Night
            | SolarPhase::SunriseTransition
            | SolarPhase::PolarNight
            | SolarPhase::Static
    )
}

// ---------------------------------------------------------------------------
// Send policy
// ---------------------------------------------------------------------------

/// What a send carries. `Full` = on + brightness + colour temperature;
/// `BrightnessOnly` = on + brightness (white-only lights). An "off" send is
/// `SmartDesiredState { on: false, .. }` — dusk-to-dawn day-side suppression
/// and Pause-neutral states ride the same path. `Serialize`/`Deserialize`
/// exist only for the daemon worker's in-process job channel (#89); no IPC
/// or status surface carries them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SmartSendKind {
    Full,
    BrightnessOnly,
}

/// The desired smart-light picture derived from the resolved Master target.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SmartDesiredState {
    pub on: bool,
    /// Master kelvin (only meaningful for `Full` sends).
    pub kelvin: f64,
    /// Effective brightness percent before recalibration/vendor scaling.
    pub brightness_percent: u8,
    pub kind: SmartSendKind,
}

/// The gate inputs for one send evaluation at an injected instant.
#[derive(Debug, Clone, Copy)]
pub struct SmartSendContext<'a> {
    /// Global `[smart_lighting] enabled` flag.
    pub config_enabled: bool,
    /// The last desired state actually sent (target-level interval gate).
    pub last_sent: Option<&'a SmartDesiredState>,
    /// When the last send decision was recorded.
    pub last_sent_at: Option<DateTime<Utc>>,
    /// Effective (floored) send interval.
    pub interval: Duration,
    /// Latest per-light back-off still in force, if any.
    pub backed_off_until: Option<DateTime<Utc>>,
    /// Explicit sync-now request for this target.
    pub sync_now: bool,
    /// Injected evaluation instant.
    pub now: DateTime<Utc>,
}

/// Per-send decision for one target at one injected instant.
#[derive(Debug, Clone, PartialEq)]
pub enum SmartSendDecision {
    /// A send should happen now (material change within interval rules, or
    /// an explicit sync-now that passed the enable/back-off gates).
    WouldSend(SmartSendKind),
    /// A material change is pending but the interval floor has not elapsed;
    /// the next tick after the deadline re-evaluates.
    NotDue,
    /// No send: disabled (global or target), backed off, or nothing
    /// material changed.
    Suppressed,
}

/// Evaluates the send gates for one target given its desired state, the
/// last sent state, and the last send instant. Pure: all time is the
/// injected `now`.
///
/// Gate order: global `enabled` and per-target/per-light enable suppress
/// unconditionally; an active back-off suppresses; `sync_now` then bypasses
/// the interval and material gates (but never the enable/back-off gates);
/// dusk-to-dawn day-side produces a single `Off` send when the last sent
/// state was on; otherwise a send is material on on/off flip, |Δkelvin| ≥
/// 100K (Full only), or |Δbrightness| ≥ 2%, at most once per
/// `interval`.
#[must_use]
pub fn evaluate_send(
    ctx: &SmartSendContext<'_>,
    target: &SmartTargetConfig,
    desired: &SmartDesiredState,
) -> SmartSendDecision {
    if !ctx.config_enabled
        || !target.enabled()
        || target.sendable_lights().is_empty() && !matches!(target, SmartTargetConfig::Webhook(_))
    {
        return SmartSendDecision::Suppressed;
    }
    if let Some(until) = ctx.backed_off_until
        && ctx.now < until
    {
        return SmartSendDecision::Suppressed;
    }
    if ctx.sync_now {
        // Explicit sync-now bypasses the interval and material gates (but
        // never the enable/back-off gates checked above).
        return SmartSendDecision::WouldSend(desired.kind);
    }
    // Materiality is judged against the last sent state before the
    // interval gate: a non-material tick is Suppressed (not NotDue), and
    // only a pending material change can be NotDue.
    let material = match ctx.last_sent {
        None => true, // first send ever: lights start from unknown state
        Some(prev) => {
            prev.on != desired.on
                || (desired.kind == SmartSendKind::Full
                    && (desired.kelvin - prev.kelvin).abs() >= MATERIAL_KELVIN_DELTA)
                || ((i64::from(desired.brightness_percent) - i64::from(prev.brightness_percent))
                    .abs()
                    >= MATERIAL_BRIGHTNESS_DELTA_PERCENT)
        }
    };
    if !material {
        return SmartSendDecision::Suppressed;
    }
    // Interval gate: at most one send per target per interval.
    if let Some(at) = ctx.last_sent_at
        && ctx.now - at < ctx.interval
    {
        return SmartSendDecision::NotDue;
    }
    SmartSendDecision::WouldSend(desired.kind)
}

/// One light/device's runtime send state inside a target.
#[derive(Debug, Clone, PartialEq)]
pub struct SmartSentState {
    pub on: bool,
    pub kelvin: Option<f64>,
    pub brightness_percent: u8,
    /// When the last Lumos send to this light completed (post-send grace
    /// window anchor for divergence polling).
    pub sent_at: Option<DateTime<Utc>>,
    /// Manual-change back-off expiry; `Some` in the future suppresses sends.
    pub backoff_until: Option<DateTime<Utc>>,
}

/// Readback state polled from a light/device (Hue per light, WLED per
/// device). Webhook targets never produce these — they are fire-only.
#[derive(Debug, Clone, PartialEq)]
pub struct SmartReadState {
    pub on: bool,
    pub kelvin: Option<f64>,
    pub brightness_percent: u8,
}

/// Outcome of one divergence poll.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SmartPollOutcome {
    /// State matches the last Lumos send (within thresholds) or no send
    /// has happened yet.
    NoDivergence,
    /// Still inside the post-send grace window; divergence is not yet
    /// judged.
    WithinGrace,
    /// Manual change detected: backed off until `until`.
    Diverged { until: DateTime<Utc> },
    /// Already backed off; `until` is the standing expiry.
    BackedOff { until: DateTime<Utc> },
}

/// Evaluates one readback poll for a single light/device against its last
/// Lumos-sent state. Divergence = on/off differs, brightness differs by more
/// than [`DIVERGENCE_BRIGHTNESS_DELTA_PERCENT`], or kelvin differs by more
/// than [`DIVERGENCE_KELVIN_DELTA`] — judged only after `grace` has elapsed
/// since the last send, and only while not already backed off. On divergence
/// the light backs off until `now + backoff`.
#[must_use]
pub fn poll_divergence(
    sent: Option<&SmartSentState>,
    read: &SmartReadState,
    now: DateTime<Utc>,
    grace: Duration,
    backoff: Duration,
) -> SmartPollOutcome {
    let Some(sent) = sent else {
        return SmartPollOutcome::NoDivergence;
    };
    if let Some(until) = sent.backoff_until
        && now < until
    {
        return SmartPollOutcome::BackedOff { until };
    }
    if let Some(at) = sent.sent_at
        && now - at < grace
    {
        return SmartPollOutcome::WithinGrace;
    }
    let on_differs = sent.on != read.on;
    let brightness_differs =
        (i64::from(sent.brightness_percent) - i64::from(read.brightness_percent)).abs()
            > DIVERGENCE_BRIGHTNESS_DELTA_PERCENT;
    let kelvin_differs = match (sent.kelvin, read.kelvin) {
        (Some(a), Some(b)) => (a - b).abs() > DIVERGENCE_KELVIN_DELTA,
        // Capability mismatch (e.g. light reported colour later): treat
        // missing kelvin on either side as non-divergent for colour.
        _ => false,
    };
    if on_differs || brightness_differs || kelvin_differs {
        SmartPollOutcome::Diverged {
            until: now + backoff,
        }
    } else {
        SmartPollOutcome::NoDivergence
    }
}

/// Records the outcome of a divergence poll into the sent state.
pub fn apply_poll_outcome(state: &mut SmartSentState, outcome: SmartPollOutcome) {
    if let SmartPollOutcome::Diverged { until } = outcome {
        state.backoff_until = Some(until);
    }
}

// ---------------------------------------------------------------------------
// Policy driver over the resolved Master target
// ---------------------------------------------------------------------------

/// Per-target runtime: last send bookkeeping plus per-light/device sent
/// states for divergence polling and back-off.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SmartTargetRuntime {
    /// Last instant any send decision for this target was issued.
    pub last_decision_at: Option<DateTime<Utc>>,
    /// Last desired state actually sent (target-level, for interval gate).
    pub last_sent: Option<SmartDesiredState>,
    /// Per-light/device sent states for divergence polling and back-off,
    /// keyed by light id (Hue) or `"main"`/device id (WLED).
    pub lights: BTreeMap<String, SmartSentState>,
}

/// Per-light dusk-to-dawn resolution: a flagged light/device is on only
/// through night-side Solar Phases (static counts as on); unflagged entries
/// always follow the Master target.
#[must_use]
pub fn light_dusk_on(light: &SmartLightConfig, phase: SolarPhase) -> bool {
    !light.dusk_to_dawn || is_night_phase(phase)
}

/// Per-light/per-device desired on-state map for a target at `phase`:
/// flagged entries gate on [`is_night_phase`], unflagged entries follow
/// `master_on`. Webhook targets have no per-light options and return an
/// empty map (the target-level desired state governs).
#[must_use]
pub fn per_light_on_states(
    target: &SmartTargetConfig,
    phase: SolarPhase,
    master_on: bool,
) -> BTreeMap<String, bool> {
    let mut map = BTreeMap::new();
    match target {
        SmartTargetConfig::Hue(t) => {
            for light in &t.lights {
                if light.enabled {
                    map.insert(light.id.clone(), master_on && light_dusk_on(light, phase));
                }
            }
        }
        SmartTargetConfig::Wled(t) => {
            if t.light.enabled {
                let id = if t.light.id.is_empty() {
                    "main".to_string()
                } else {
                    t.light.id.clone()
                };
                map.insert(id, master_on && light_dusk_on(&t.light, phase));
            }
        }
        SmartTargetConfig::Webhook(_) => {}
    }
    map
}

impl SmartTargetRuntime {
    /// Records that a send for `desired` completed at `now`: updates the
    /// target-level gate state and stamps every sent light (clearing any
    /// back-off — a fresh Lumos send reasserts control). Light entries not
    /// yet present are inserted from `light_states`.
    pub fn record_send(
        &mut self,
        desired: &SmartDesiredState,
        light_states: &BTreeMap<String, SmartSentState>,
        now: DateTime<Utc>,
    ) {
        self.last_sent = Some(desired.clone());
        self.last_decision_at = Some(now);
        for (id, sent) in light_states {
            let state = self
                .lights
                .entry(id.clone())
                .or_insert_with(|| SmartSentState {
                    on: sent.on,
                    kelvin: sent.kelvin,
                    brightness_percent: sent.brightness_percent,
                    sent_at: None,
                    backoff_until: None,
                });
            state.on = sent.on;
            state.kelvin = sent.kelvin;
            state.brightness_percent = sent.brightness_percent;
            state.sent_at = Some(now);
            state.backoff_until = None;
        }
    }

    /// Clears every light's manual-change back-off (explicit sync-now is
    /// user intent to reassert control, #91). Enable flags are untouched:
    /// `evaluate_send` still suppresses disabled targets/lights.
    pub fn clear_backoff(&mut self) {
        for light in self.lights.values_mut() {
            light.backoff_until = None;
        }
    }

    /// Light/device ids whose manual-change back-off is still in force
    /// at `now` (#91): suppression is per-light, so a tick skips only
    /// these lights and still sends to their siblings.
    #[must_use]
    pub fn backed_off_lights(&self, now: DateTime<Utc>) -> Vec<String> {
        self.lights
            .iter()
            .filter(|(_, l)| l.backoff_until.is_some_and(|until| until > now))
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Back-off expiry for the target as a whole: the latest light-level
    /// back-off still in the future. Status surfaces aggregate per-light
    /// back-off this way; send suppression itself is per-light (see
    /// [`Self::backed_off_lights`]) except when every sendable light is
    /// backed off.
    #[must_use]
    pub fn backed_off_until(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.lights
            .values()
            .filter_map(|l| l.backoff_until)
            .filter(|until| *until > now)
            .max()
    }
}

/// Per-tick outcome for one target.
#[derive(Debug, Clone, PartialEq)]
pub struct SmartTickDecision {
    pub target: String,
    pub decision: SmartSendDecision,
    /// The resolved desired state (for callers that will send).
    pub desired: SmartDesiredState,
    /// Lights/devices skipped for this send because their manual-change
    /// back-off is in force (#91 per-light suppression). Empty unless
    /// the decision is `WouldSend` with some (not all) lights backed
    /// off; callers must not address these lights/devices.
    pub backed_off_lights: Vec<String>,
}

/// Result of one policy tick: the schedule evaluation that produced the
/// Master target (callers reuse it) plus per-target decisions.
#[derive(Debug, Clone, PartialEq)]
pub struct SmartTickOutcome {
    pub evaluation_phase: SolarPhase,
    pub master_kelvin: f64,
    pub master_brightness_percent: u8,
    pub decisions: Vec<SmartTickDecision>,
}

/// Pure smart-lighting policy: resolves the Master target through the
/// state machine, derives per-target desired states (dusk-to-dawn gating
/// included), and applies the material/interval/sync-now/back-off gates.
/// Holds only runtime send bookkeeping — no sockets, no secrets beyond
/// what config already holds.
#[derive(Debug, Default)]
pub struct SmartLightingPolicy {
    runtimes: BTreeMap<String, SmartTargetRuntime>,
}

impl SmartLightingPolicy {
    pub fn new() -> Self {
        Self::default()
    }

    /// Read-only runtime access for status surfaces/tests.
    #[must_use]
    pub fn runtime(&self, target: &str) -> Option<&SmartTargetRuntime> {
        self.runtimes.get(target)
    }

    /// Mutable runtime access for the divergence-polling worker (later
    /// ticket): `record_poll` results land here.
    pub fn runtime_mut(&mut self, target: &str) -> Option<&mut SmartTargetRuntime> {
        self.runtimes.get_mut(target)
    }

    /// Runs one policy tick at injected `now`. Resolves the Master target
    /// via [`StateMachine::resolve_monitor`] on the config-less master
    /// monitor id, evaluates every configured target, and prunes runtimes
    /// for removed targets.
    pub fn tick(
        &mut self,
        sm: &mut StateMachine,
        config: &crate::config::LumosConfig,
        now: DateTime<Utc>,
        utc_offset_seconds: i32,
        sync_now_targets: &[String],
    ) -> SmartTickOutcome {
        let (eval, resolved) =
            sm.resolve_monitor(MASTER_MONITOR_ID, config, now, utc_offset_seconds);
        self.tick_with_master(config, now, eval.phase, &resolved.target, sync_now_targets)
    }

    /// Policy tick over an already-resolved Master target (#89): the
    /// daemon coordinator resolves the synthetic master monitor once per
    /// reconcile and hands the target + Solar Phase here, so the policy
    /// stays pure and never touches the state machine itself.
    pub fn tick_with_master(
        &mut self,
        config: &crate::config::LumosConfig,
        now: DateTime<Utc>,
        phase: SolarPhase,
        master: &TargetDisplayState,
        sync_now_targets: &[String],
    ) -> SmartTickOutcome {
        let sl = &config.smart_lighting;
        let brightness_percent = effective_brightness_percent(master);

        // Prune runtimes for targets no longer configured.
        self.runtimes
            .retain(|name, _| sl.targets.contains_key(name));

        let mut decisions = Vec::with_capacity(sl.targets.len());
        for (name, target) in &sl.targets {
            let runtime = self.runtimes.entry(name.clone()).or_default();

            // Desired state: dusk-to-dawn is per-light (#88) — the
            // target-level `on` is true when ANY sendable light/device is on
            // at this phase (static counts as on); per-light on/off maps are
            // exposed via `per_light_on_states` for the transport. An
            // all-off resolution still sends once as a material change.
            let on_states = per_light_on_states(target, phase, true);
            let any_on = match target {
                // Webhook dusk-to-dawn is a per-target flag (#88): a
                // flagged target follows the night side only.
                SmartTargetConfig::Webhook(t) => !t.dusk_to_dawn || is_night_phase(phase),
                _ => on_states.values().any(|on| *on),
            };
            let desired = SmartDesiredState {
                on: any_on,
                kelvin: master.kelvin,
                brightness_percent,
                kind: match target {
                    SmartTargetConfig::Hue(_) => SmartSendKind::Full,
                    SmartTargetConfig::Wled(_) => SmartSendKind::Full,
                    SmartTargetConfig::Webhook(_) => SmartSendKind::Full,
                },
            };

            let sync_now = sync_now_targets.iter().any(|t| t == name);
            if sync_now {
                // Explicit sync-now clears manual-change back-off before
                // the send gates run (#91); enable gates are unaffected.
                runtime.clear_backoff();
            }
            // Per-light back-off (#91): only backed-off lights are
            // skipped; siblings still send. The aggregated expiry only
            // suppresses the whole target when EVERY sendable
            // light/device is backed off.
            let backed_off_lights = runtime.backed_off_lights(now);
            let sendable_ids: Vec<String> = match target {
                SmartTargetConfig::Hue(t) => t
                    .lights
                    .iter()
                    .filter(|l| l.enabled)
                    .map(|l| l.id.clone())
                    .collect(),
                SmartTargetConfig::Wled(t) => {
                    if t.light.enabled {
                        vec![if t.light.id.is_empty() {
                            "main".to_string()
                        } else {
                            t.light.id.clone()
                        }]
                    } else {
                        Vec::new()
                    }
                }
                SmartTargetConfig::Webhook(_) => Vec::new(),
            };
            let all_backed_off = !sendable_ids.is_empty()
                && sendable_ids.iter().all(|id| backed_off_lights.contains(id));
            let ctx = SmartSendContext {
                config_enabled: sl.enabled,
                last_sent: runtime.last_sent.as_ref(),
                last_sent_at: runtime.last_decision_at,
                interval: sl.effective_send_interval(),
                backed_off_until: if all_backed_off {
                    runtime.backed_off_until(now)
                } else {
                    None
                },
                sync_now,
                now,
            };
            let decision = evaluate_send(&ctx, target, &desired);
            let skipped_lights = if matches!(decision, SmartSendDecision::WouldSend(_)) {
                backed_off_lights
            } else {
                Vec::new()
            };
            decisions.push(SmartTickDecision {
                target: name.clone(),
                decision,
                desired,
                backed_off_lights: skipped_lights,
            });
        }

        SmartTickOutcome {
            evaluation_phase: phase,
            master_kelvin: master.kelvin,
            master_brightness_percent: brightness_percent,
            decisions,
        }
    }

    /// Records that the worker actually sent `desired` for `target` at
    /// `now`, updating gate state and stamping per-light sent states.
    pub fn record_send(
        &mut self,
        target: &str,
        desired: &SmartDesiredState,
        light_states: BTreeMap<String, SmartSentState>,
        now: DateTime<Utc>,
    ) {
        self.runtimes
            .entry(target.to_string())
            .or_default()
            .record_send(desired, &light_states, now);
    }
}

/// Derives the per-light sent-state map for a Hue/WLED target after a send:
/// each sendable light gets the desired on/kelvin/brightness (kelvin only
/// for colour-capable lights).
#[must_use]
pub fn sent_states_for_target(
    target: &SmartTargetConfig,
    desired: &SmartDesiredState,
    capabilities: &BTreeMap<String, SmartLightCapability>,
) -> BTreeMap<String, SmartSentState> {
    let mut map = BTreeMap::new();
    match target {
        SmartTargetConfig::Hue(t) => {
            for light in t.lights.iter().filter(|l| l.enabled) {
                let cap = capabilities.get(&light.id);
                // Capability-driven (#90): no listing fact means
                // brightness-only — colour is sent only to lights a
                // listing reported as colour-temperature capable.
                let color = matches!(cap, Some(SmartLightCapability::ColorTemperature { .. }));
                map.insert(
                    light.id.clone(),
                    SmartSentState {
                        on: desired.on,
                        kelvin: if color { Some(desired.kelvin) } else { None },
                        brightness_percent: desired.brightness_percent,
                        sent_at: None,
                        backoff_until: None,
                    },
                );
            }
        }
        SmartTargetConfig::Wled(t) => {
            if t.light.enabled {
                let id = if t.light.id.is_empty() {
                    "main".to_string()
                } else {
                    t.light.id.clone()
                };
                map.insert(
                    id,
                    SmartSentState {
                        on: desired.on,
                        kelvin: Some(desired.kelvin),
                        brightness_percent: desired.brightness_percent,
                        sent_at: None,
                        backoff_until: None,
                    },
                );
            }
        }
        SmartTargetConfig::Webhook(_) => {}
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{LumosConfig, ScheduleConfig, ScheduleMode};
    use crate::ipc::PauseMode;
    use crate::state::StateMachine;
    use chrono::TimeZone;

    fn at(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap()
    }

    fn base_config() -> LumosConfig {
        LumosConfig {
            schedule: ScheduleConfig {
                mode: ScheduleMode::Static,
                day_kelvin: 6500,
                night_kelvin: 3000,
                day_brightness: 80,
                night_brightness: 40,
                schedule_hardware_brightness: true,
                ..ScheduleConfig::default()
            },
            ..LumosConfig::default()
        }
    }

    fn hue_target(name: &str) -> SmartTargetConfig {
        SmartTargetConfig::Hue(HueTargetConfig {
            name: name.to_string(),
            host: "192.168.1.10".to_string(),
            api_user_token: "secret-token".to_string(),
            lights: vec![SmartLightConfig {
                id: "light-1".to_string(),
                enabled: true,
                dusk_to_dawn: false,
                recalibration: SmartRecalibration::default(),
            }],
            enabled: true,
            capabilities: BTreeMap::new(),
        })
    }

    fn enable_with_hue(cfg: &mut LumosConfig) {
        cfg.smart_lighting.enabled = true;
        cfg.smart_lighting
            .targets
            .insert("bridge".to_string(), hue_target("bridge"));
    }

    fn desired(on: bool, kelvin: f64, pct: u8) -> SmartDesiredState {
        SmartDesiredState {
            on,
            kelvin,
            brightness_percent: pct,
            kind: SmartSendKind::Full,
        }
    }

    // -- kelvin -> mirek ----------------------------------------------------

    #[test]
    fn kelvin_to_mirek_clamps_into_reported_range() {
        // 6500K -> ~154 mirek; wide-open range keeps it.
        assert_eq!(kelvin_to_mirek(6500.0, 153, 500), 154);
        // Below the light's mirek_min clamps up; above mirek_max clamps down.
        assert_eq!(kelvin_to_mirek(2000.0, 250, 400), 400); // 1e6/2000 = 500 mirek -> clamp 400
        assert_eq!(kelvin_to_mirek(9000.0, 200, 300), 200); // 1e6/9000 = 111 mirek -> clamp 200
        // Inverted bounds still produce a sane clamp.
        assert_eq!(kelvin_to_mirek(6500.0, 400, 153), 154);
        // Non-finite input maps to neutral.
        assert_eq!(kelvin_to_mirek(f64::NAN, 153, 500), 154);
    }

    // -- recalibration + brightness scaling --------------------------------

    #[test]
    fn recalibration_endpoints_bound_output_percent() {
        // Spec (#88): endpoints bound the OUTPUT percent —
        // out = min + pct/100 * (max - min); the default 0..=100 is identity.
        let id = SmartRecalibration::default();
        assert_eq!(id.apply(50), 50);
        assert_eq!(id.apply(0), 0);
        assert_eq!(id.apply(100), 100);

        // Dark lamp (dim lamp) only reaches 20% output at full input.
        let dim = SmartRecalibration {
            min_percent: 0,
            max_percent: 20,
        };
        assert_eq!(dim.apply(0), 0);
        assert_eq!(dim.apply(50), 10); // 0 + 0.5*20
        assert_eq!(dim.apply(100), 20);
        assert_eq!(dim.apply(25), 5);

        // Floor lamp never goes below 30% output.
        let biased = SmartRecalibration {
            min_percent: 30,
            max_percent: 100,
        };
        assert_eq!(biased.apply(0), 30);
        assert_eq!(biased.apply(50), 65); // 30 + 0.5*70
        assert_eq!(biased.apply(100), 100);

        // Narrowed window: input sweeps the 10..=90 output band.
        let window = SmartRecalibration {
            min_percent: 10,
            max_percent: 90,
        };
        assert_eq!(window.apply(0), 10);
        assert_eq!(window.apply(50), 50); // 10 + 0.5*80
        assert_eq!(window.apply(100), 90);
    }

    #[test]
    fn recalibration_rejects_inverted_and_out_of_range_endpoints() {
        let mut cfg = base_config();
        enable_with_hue(&mut cfg);
        {
            let Some(SmartTargetConfig::Hue(t)) = cfg.smart_lighting.targets.get_mut("bridge")
            else {
                panic!("bridge must be hue");
            };
            t.lights[0].recalibration = SmartRecalibration {
                min_percent: 60,
                max_percent: 20,
            };
        }
        assert!(
            cfg.smart_lighting.validate().is_err(),
            "min above max must be rejected at save"
        );
        {
            let Some(SmartTargetConfig::Hue(t)) = cfg.smart_lighting.targets.get_mut("bridge")
            else {
                panic!("bridge must be hue");
            };
            t.lights[0].recalibration = SmartRecalibration {
                min_percent: 0,
                max_percent: 101,
            };
        }
        assert!(
            cfg.smart_lighting.validate().is_err(),
            "endpoints above 100 must be rejected at save"
        );
    }

    #[test]
    fn hue_brightness_scale_maps_percent_to_vendor_range() {
        assert_eq!(hue_brightness_scale(0), 1);
        assert_eq!(hue_brightness_scale(100), 254);
        assert_eq!(hue_brightness_scale(50), 128); // 1 + 0.5*253 = 127.5 -> 128
        assert_eq!(hue_brightness_scale(1), 4); // 1 + 2.53 = 3.53 -> 4
    }

    #[test]
    fn effective_brightness_prefers_hardware_when_scheduled() {
        let mut t = TargetDisplayState::from_kelvin(6500.0, 0.5, Some(42));
        assert_eq!(effective_brightness_percent(&t), 42);
        t.hw_brightness = None;
        assert_eq!(effective_brightness_percent(&t), 50);
    }

    // -- endpoint validation -------------------------------------------------

    #[test]
    fn local_endpoint_host_accepts_lan_destinations() {
        for host in [
            "192.168.1.10",
            "10.0.0.5",
            "172.16.3.4",
            "127.0.0.1",
            "169.254.10.20",
            "[::ffff:192.168.1.1]",
            "hue-bridge",
            "wled.lan",
            "ha.home.arpa",
            "nas.internal",
            "printer.home",
            "[fe80::1]",
            "[::1]",
            "fd00::5",
        ] {
            assert!(is_local_endpoint_host(host), "{host} should be local");
        }
    }

    #[test]
    fn local_endpoint_host_rejects_public_destinations() {
        for host in [
            "8.8.8.8",
            "1.1.1.1",
            // CGNAT 100.64.0.0/10 is shared address space, not a private
            // LAN range: story 28 accepts private/loopback/link-local only.
            "100.64.0.7",
            "100.127.255.255",
            "[::ffff:100.64.0.7]",
            "example.com",
            "hue.bridge.example.org",
            "192.168.1.1:80",
            "",
            "999.1.1.1",
        ] {
            assert!(!is_local_endpoint_host(host), "{host} should be rejected");
        }
    }

    #[test]
    fn webhook_url_requires_local_http_destination() {
        assert!(validate_webhook_url("u", "http://192.168.1.5:8123/api/webhook/x").is_ok());
        assert!(validate_webhook_url("u", "https://ha.lan/webhook").is_ok());
        assert!(validate_webhook_url("u", "http://example.com/hook").is_err());
        assert!(validate_webhook_url("u", "ftp://192.168.1.1/x").is_err());
        assert!(validate_webhook_url("u", "192.168.1.1").is_err());
    }

    #[test]
    fn config_rejects_public_target_at_save() {
        let mut cfg = base_config();
        cfg.smart_lighting.enabled = true;
        cfg.smart_lighting.targets.insert(
            "bad".to_string(),
            SmartTargetConfig::Webhook(WebhookTargetConfig {
                name: "bad".to_string(),
                url: "https://hooks.example.com/lumos".to_string(),
                bearer_secret: String::new(),
                dusk_to_dawn: false,
                recalibration: SmartRecalibration::default(),
                enabled: true,
            }),
        );
        assert!(cfg.smart_lighting.validate().is_err());
        assert!(cfg.validate().is_err());
        // And via the TOML seam.
        let toml = r#"
schema_version = 1
[smart_lighting.targets.bad]
kind = "webhook"
name = "bad"
url = "https://hooks.example.com/lumos"
"#;
        assert!(LumosConfig::from_toml_str(toml).is_err());
    }

    #[test]
    fn secrets_never_serialize_or_debug() {
        let toml = r#"
schema_version = 1
[smart_lighting]
enabled = true
[smart_lighting.targets.bridge]
kind = "hue"
name = "bridge"
host = "192.168.1.10"
api_user_token = "super-secret"
[[smart_lighting.targets.bridge.lights]]
id = "light-1"
enabled = true
[smart_lighting.targets.ha]
kind = "webhook"
name = "ha"
url = "http://192.168.1.20:8123/api/webhook/lumos"
bearer_secret = "hook-secret"
"#;
        let cfg = LumosConfig::from_toml_str(toml).expect("config parses");
        let parsed = &cfg.smart_lighting.targets["bridge"];
        let SmartTargetConfig::Hue(hue) = parsed else {
            panic!("expected hue target");
        };
        assert_eq!(hue.api_user_token, "super-secret");
        assert_eq!(hue.lights.len(), 1);
        assert_eq!(hue.lights[0].id, "light-1");
        // JSON/serde surfaces never carry secrets; the local TOML file does
        // (secrets live only there — see the round-trip test below).
        let out = serde_json::to_string(&cfg).expect("json serialize");
        assert!(!out.contains("super-secret"), "token must not serialize");
        assert!(!out.contains("hook-secret"), "bearer must not serialize");
        assert!(
            cfg.to_toml_string()
                .expect("serialize")
                .contains("192.168.1.10")
        );
        // Debug output redacts secrets too.
        let dbg = format!("{:?}", cfg.smart_lighting.targets["bridge"]);
        assert!(!dbg.contains("super-secret"));
        assert!(dbg.contains("<redacted>"));
        let dbg_hook = format!("{:?}", cfg.smart_lighting.targets["ha"]);
        assert!(!dbg_hook.contains("hook-secret"));
    }

    #[test]
    fn disabled_by_default_is_byte_identical() {
        let cfg = LumosConfig::default();
        assert!(!cfg.smart_lighting.enabled);
        assert!(cfg.smart_lighting.targets.is_empty());
        // Legacy TOML without the section loads with defaults.
        let legacy = LumosConfig::from_toml_str("schema_version = 1\n").unwrap();
        assert_eq!(legacy.smart_lighting, SmartLightingConfig::default());
        assert_eq!(cfg.schema_version, 1);
    }

    // -- evaluate_send gates --------------------------------------------------

    fn eval_args() -> (SmartTargetConfig, SmartDesiredState) {
        (hue_target("bridge"), desired(true, 6500.0, 80))
    }

    /// Test shorthand: `ev(enabled, target, desired, prev, sent_at, now,
    /// interval, backoff_until, sync_now)`.
    #[allow(clippy::too_many_arguments)]
    fn ev(
        enabled: bool,
        target: &SmartTargetConfig,
        d: &SmartDesiredState,
        prev: Option<&SmartDesiredState>,
        sent_at: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
        interval: Duration,
        backoff: Option<DateTime<Utc>>,
        sync_now: bool,
    ) -> SmartSendDecision {
        let ctx = SmartSendContext {
            config_enabled: enabled,
            last_sent: prev,
            last_sent_at: sent_at,
            interval,
            backed_off_until: backoff,
            sync_now,
            now,
        };
        evaluate_send(&ctx, target, d)
    }

    #[test]
    fn material_thresholds_kelvin_brightness_onoff() {
        let (target, d) = eval_args();
        let t0 = at(2026, 1, 1, 12, 0);
        let interval = Duration::seconds(15);

        // First send always material.
        assert_eq!(
            ev(true, &target, &d, None, None, t0, interval, None, false),
            SmartSendDecision::WouldSend(SmartSendKind::Full)
        );

        // Kelvin delta below 100K: suppressed. Exactly 100K: material.
        let prev_k = desired(true, 6500.0, 80);
        let mut near = desired(true, 6599.0, 80);
        assert_eq!(
            ev(
                true,
                &target,
                &near,
                Some(&prev_k),
                Some(t0 - interval),
                t0,
                interval,
                None,
                false
            ),
            SmartSendDecision::Suppressed
        );
        near.kelvin = 6600.0;
        assert_eq!(
            ev(
                true,
                &target,
                &near,
                Some(&prev_k),
                Some(t0 - interval),
                t0,
                interval,
                None,
                false
            ),
            SmartSendDecision::WouldSend(SmartSendKind::Full)
        );

        // Brightness delta: <2% suppressed, exactly 2% material. Kelvin is
        // held identical so only brightness can move the decision.
        let anchor = desired(true, 6600.0, 80);
        let below = desired(true, 6600.0, 81);
        let at_threshold = desired(true, 6600.0, 82);
        assert_eq!(
            ev(
                true,
                &target,
                &below,
                Some(&anchor),
                Some(t0 - interval),
                t0,
                interval,
                None,
                false
            ),
            SmartSendDecision::Suppressed
        );
        assert_eq!(
            ev(
                true,
                &target,
                &at_threshold,
                Some(&anchor),
                Some(t0 - interval),
                t0,
                interval,
                None,
                false
            ),
            SmartSendDecision::WouldSend(SmartSendKind::Full)
        );

        // On/off flip is always material (compared against the last sent
        // brightness-identical state).
        let off = desired(false, 6600.0, 82);
        assert_eq!(
            ev(
                true,
                &target,
                &off,
                Some(&at_threshold),
                Some(t0 - interval),
                t0,
                interval,
                None,
                false
            ),
            SmartSendDecision::WouldSend(SmartSendKind::Full)
        );
    }

    #[test]
    fn interval_floor_and_not_due() {
        let (target, _) = eval_args();
        let t0 = at(2026, 1, 1, 12, 0);
        let prev = desired(true, 6400.0, 80); // kelvin differs by 100 -> material
        let mut cur = desired(true, 6500.0, 80);

        // Configured 3s floors to 5s at point of use.
        let cfg = SmartLightingConfig {
            send_interval_secs: 3,
            ..SmartLightingConfig::default()
        };
        let floored = cfg.effective_send_interval();
        assert_eq!(floored, Duration::seconds(5));

        // Material change 4s after last send: NotDue under the 5s floor.
        assert_eq!(
            ev(
                true,
                &target,
                &cur,
                Some(&prev),
                Some(t0),
                t0 + Duration::seconds(4),
                floored,
                None,
                false
            ),
            SmartSendDecision::NotDue
        );
        // At 5s: WouldSend.
        assert_eq!(
            ev(
                true,
                &target,
                &cur,
                Some(&prev),
                Some(t0),
                t0 + Duration::seconds(5),
                floored,
                None,
                false
            ),
            SmartSendDecision::WouldSend(SmartSendKind::Full)
        );
        // Non-material inside interval: Suppressed (not NotDue).
        cur.kelvin = 6400.0;
        assert_eq!(
            ev(
                true,
                &target,
                &cur,
                Some(&prev),
                Some(t0),
                t0 + Duration::seconds(1),
                floored,
                None,
                false
            ),
            SmartSendDecision::Suppressed
        );
    }

    #[test]
    fn sync_now_bypasses_interval_and_material_but_not_gates() {
        let (target, d) = eval_args();
        let t0 = at(2026, 1, 1, 12, 0);
        let interval = Duration::seconds(15);
        let prev = d.clone();

        // Identical state + sync_now -> WouldSend (material gate bypassed).
        assert_eq!(
            ev(
                true,
                &target,
                &d,
                Some(&prev),
                Some(t0),
                t0,
                interval,
                None,
                true
            ),
            SmartSendDecision::WouldSend(SmartSendKind::Full)
        );
        // Within interval + sync_now -> still WouldSend (interval bypassed).
        let mut changed = d.clone();
        changed.kelvin = 3000.0;
        assert_eq!(
            ev(
                true,
                &target,
                &changed,
                Some(&prev),
                Some(t0),
                t0 + Duration::seconds(1),
                interval,
                None,
                true
            ),
            SmartSendDecision::WouldSend(SmartSendKind::Full)
        );
        // Global disabled: sync_now does NOT bypass.
        assert_eq!(
            ev(
                false,
                &target,
                &d,
                Some(&prev),
                Some(t0),
                t0,
                interval,
                None,
                true
            ),
            SmartSendDecision::Suppressed
        );
        // Target disabled: same.
        let mut t_off = hue_target("bridge");
        if let SmartTargetConfig::Hue(h) = &mut t_off {
            h.enabled = false;
        }
        assert_eq!(
            ev(
                true,
                &t_off,
                &d,
                Some(&prev),
                Some(t0),
                t0,
                interval,
                None,
                true
            ),
            SmartSendDecision::Suppressed
        );
        // Active back-off: same.
        assert_eq!(
            ev(
                true,
                &target,
                &d,
                Some(&prev),
                Some(t0),
                t0,
                interval,
                Some(t0 + Duration::minutes(30)),
                true
            ),
            SmartSendDecision::Suppressed
        );
    }

    #[test]
    fn disabled_suppresses_everything() {
        let (target, d) = eval_args();
        let t0 = at(2026, 1, 1, 12, 0);
        assert_eq!(
            ev(
                false,
                &target,
                &d,
                None,
                None,
                t0,
                Duration::seconds(15),
                None,
                false
            ),
            SmartSendDecision::Suppressed
        );
        assert_eq!(
            ev(
                false,
                &target,
                &d,
                None,
                None,
                t0,
                Duration::seconds(15),
                None,
                true
            ),
            SmartSendDecision::Suppressed
        );
    }

    // -- divergence / back-off ------------------------------------------------

    #[test]
    fn divergence_markers_and_expiry() {
        let t0 = at(2026, 1, 1, 12, 0);
        let grace = Duration::seconds(30);
        let backoff = Duration::minutes(30);
        let sent = SmartSentState {
            on: true,
            kelvin: Some(6500.0),
            brightness_percent: 80,
            sent_at: Some(t0),
            backoff_until: None,
        };
        let read_same = SmartReadState {
            on: true,
            kelvin: Some(6500.0),
            brightness_percent: 80,
        };
        // Within grace: never diverged even if read differs.
        let mut read_diff = read_same.clone();
        read_diff.on = false;
        assert_eq!(
            poll_divergence(
                Some(&sent),
                &read_diff,
                t0 + Duration::seconds(10),
                grace,
                backoff
            ),
            SmartPollOutcome::WithinGrace
        );
        // After grace, matching read: no divergence.
        assert_eq!(
            poll_divergence(
                Some(&sent),
                &read_same,
                t0 + Duration::seconds(31),
                grace,
                backoff
            ),
            SmartPollOutcome::NoDivergence
        );
        // On/off flip after grace: diverged until now+backoff.
        let out = poll_divergence(
            Some(&sent),
            &read_diff,
            t0 + Duration::seconds(31),
            grace,
            backoff,
        );
        assert_eq!(
            out,
            SmartPollOutcome::Diverged {
                until: t0 + Duration::seconds(31) + Duration::minutes(30)
            }
        );
        // Apply outcome -> state carries backoff; polls inside the window
        // report BackedOff with the standing expiry.
        let mut state = sent.clone();
        apply_poll_outcome(&mut state, out);
        assert_eq!(
            state.backoff_until,
            Some(t0 + Duration::seconds(31) + Duration::minutes(30))
        );
        // 20min after t0 is inside the 30min back-off window (expiry 12:30:31).
        assert_eq!(
            poll_divergence(
                Some(&state),
                &read_diff,
                t0 + Duration::minutes(20),
                grace,
                backoff
            ),
            SmartPollOutcome::BackedOff {
                until: t0 + Duration::seconds(31) + Duration::minutes(30)
            }
        );
        // After expiry the same read is judged fresh again: the persisted
        // divergence re-marks a new back-off window.
        let until2 = t0 + Duration::minutes(62) + backoff;
        assert_eq!(
            poll_divergence(
                Some(&state),
                &read_diff,
                t0 + Duration::minutes(62),
                grace,
                backoff
            ),
            SmartPollOutcome::Diverged { until: until2 }
        );
        // Brightness within 10% is not divergence; beyond is.
        let mut b_read = read_same.clone();
        b_read.brightness_percent = 88; // |80-88| = 8 <= 10
        assert_eq!(
            poll_divergence(
                Some(&sent),
                &b_read,
                t0 + Duration::seconds(60),
                grace,
                backoff
            ),
            SmartPollOutcome::NoDivergence
        );
        b_read.brightness_percent = 91; // 11 > 10
        assert!(matches!(
            poll_divergence(
                Some(&sent),
                &b_read,
                t0 + Duration::seconds(60),
                grace,
                backoff
            ),
            SmartPollOutcome::Diverged { .. }
        ));
        // No prior send -> never diverged.
        assert_eq!(
            poll_divergence(None, &read_diff, t0 + Duration::hours(1), grace, backoff),
            SmartPollOutcome::NoDivergence
        );
    }

    // -- dusk-to-dawn via tick -----------------------------------------------

    fn decision_for<'a>(outcome: &'a SmartTickOutcome, name: &str) -> &'a SmartSendDecision {
        &outcome
            .decisions
            .iter()
            .find(|d| d.target == name)
            .expect("decision present")
            .decision
    }

    #[test]
    fn is_night_phase_covers_spec_phases() {
        assert!(is_night_phase(SolarPhase::SunsetTransition));
        assert!(is_night_phase(SolarPhase::Night));
        assert!(is_night_phase(SolarPhase::SunriseTransition));
        assert!(is_night_phase(SolarPhase::PolarNight));
        assert!(is_night_phase(SolarPhase::Static));
        assert!(!is_night_phase(SolarPhase::Day));
        assert!(!is_night_phase(SolarPhase::PolarDay));
        assert!(!is_night_phase(SolarPhase::Bedtime));
    }

    #[test]
    fn dusk_to_dawn_gates_on_solar_phase_at_tick() {
        // Solar config with manual sunrise/sunset: night-side phases only.
        let mut cfg = LumosConfig {
            schedule: ScheduleConfig {
                mode: ScheduleMode::Solar,
                latitude: Some(35.0),
                longitude: Some(139.0),
                manual_sunrise: "06:00".to_string(),
                manual_sunset: "18:00".to_string(),
                transition_minutes: 30,
                ..ScheduleConfig::default()
            },
            ..LumosConfig::default()
        };
        // Dusk-to-dawn Hue target.
        let mut target = hue_target("porch");
        if let SmartTargetConfig::Hue(h) = &mut target {
            h.lights[0].dusk_to_dawn = true;
        }
        cfg.smart_lighting.enabled = true;
        cfg.smart_lighting
            .targets
            .insert("porch".to_string(), target);

        let mut sm = StateMachine::new();
        let mut policy = SmartLightingPolicy::new();

        // Night: 16:00 UTC = 01:00 JST next day, deep in Night phase.
        let night = at(2026, 6, 1, 16, 0);
        let out_night = policy.tick(&mut sm, &cfg, night, 32_400, &[]);
        assert_eq!(out_night.evaluation_phase, SolarPhase::Night);
        let d_night = out_night
            .decisions
            .iter()
            .find(|d| d.target == "porch")
            .unwrap();
        assert!(d_night.desired.on);
        assert!(matches!(
            d_night.decision,
            SmartSendDecision::WouldSend(SmartSendKind::Full)
        ));
        let states = sent_states_for_target(
            &cfg.smart_lighting.targets["porch"],
            &d_night.desired,
            &BTreeMap::new(),
        );
        policy.record_send("porch", &d_night.desired, states, night);

        // Day: 03:00 UTC = 12:00 JST, well inside Day phase.
        let day = at(2026, 6, 2, 3, 0);
        let out_day = policy.tick(&mut sm, &cfg, day, 32_400, &[]);
        assert_eq!(out_day.evaluation_phase, SolarPhase::Day);
        let d_day = out_day
            .decisions
            .iter()
            .find(|d| d.target == "porch")
            .unwrap();
        assert!(!d_day.desired.on);
        assert!(matches!(
            d_day.decision,
            SmartSendDecision::WouldSend(SmartSendKind::Full)
        ));
        let states = sent_states_for_target(
            &cfg.smart_lighting.targets["porch"],
            &d_day.desired,
            &BTreeMap::new(),
        );
        policy.record_send("porch", &d_day.desired, states, day);

        // Still day, state already off: suppressed (off sent once only).
        let out_day2 = policy.tick(&mut sm, &cfg, day + Duration::seconds(60), 32_400, &[]);
        assert_eq!(
            decision_for(&out_day2, "porch"),
            &SmartSendDecision::Suppressed
        );
    }

    #[test]
    fn per_light_dusk_to_dawn_mixed_flags() {
        // Two Hue lights: one dusk-to-dawn, one always-on.
        let mut target = hue_target("bridge");
        let SmartTargetConfig::Hue(h) = &mut target else {
            unreachable!()
        };
        h.lights.push(SmartLightConfig {
            id: "light-2".to_string(),
            enabled: true,
            dusk_to_dawn: true,
            recalibration: SmartRecalibration::default(),
        });
        // light-1 stays unflagged (dusk_to_dawn=false from helper).

        let day = per_light_on_states(&target, SolarPhase::Day, true);
        assert!(day["light-1"]); // unflagged: follows master
        assert!(!day["light-2"]); // flagged: off by day

        let night = per_light_on_states(&target, SolarPhase::Night, true);
        assert!(night["light-1"]);
        assert!(night["light-2"]);

        // Master on=false gates everything.
        let off = per_light_on_states(&target, SolarPhase::Night, false);
        assert!(!off["light-1"]);
        assert!(!off["light-2"]);

        // Target-level `on` stays true in day phase because light-1 is on.
        let cfg = {
            let mut c = LumosConfig {
                schedule: ScheduleConfig {
                    mode: ScheduleMode::Solar,
                    latitude: Some(35.0),
                    longitude: Some(139.0),
                    manual_sunrise: "06:00".to_string(),
                    manual_sunset: "18:00".to_string(),
                    transition_minutes: 30,
                    ..ScheduleConfig::default()
                },
                ..LumosConfig::default()
            };
            c.smart_lighting.enabled = true;
            c.smart_lighting
                .targets
                .insert("bridge".to_string(), target);
            c
        };
        let mut sm = StateMachine::new();
        let mut policy = SmartLightingPolicy::new();
        let day_instant = at(2026, 6, 2, 3, 0); // 12:00 JST -> Day
        let out = policy.tick(&mut sm, &cfg, day_instant, 32_400, &[]);
        let d = out.decisions.iter().find(|d| d.target == "bridge").unwrap();
        assert!(d.desired.on, "unflagged light keeps target on by day");
    }

    #[test]
    fn tick_sends_first_state_and_respects_interval() {
        let mut cfg = base_config(); // Static mode
        enable_with_hue(&mut cfg);
        let mut sm = StateMachine::new();
        let mut policy = SmartLightingPolicy::new();
        let t0 = at(2026, 6, 1, 12, 0);

        let out = policy.tick(&mut sm, &cfg, t0, 0, &[]);
        assert_eq!(out.evaluation_phase, SolarPhase::Static);
        assert_eq!(out.master_brightness_percent, 80); // schedule_hardware_brightness -> hw 80
        match decision_for(&out, "bridge") {
            SmartSendDecision::WouldSend(SmartSendKind::Full) => {}
            other => panic!("expected WouldSend, got {other:?}"),
        }

        // Record the send, tick again with identical master: suppressed.
        let desired = out.decisions[0].desired.clone();
        let states = sent_states_for_target(
            &cfg.smart_lighting.targets["bridge"],
            &desired,
            &BTreeMap::new(),
        );
        policy.record_send("bridge", &desired, states, t0);
        let out2 = policy.tick(&mut sm, &cfg, t0 + Duration::seconds(20), 0, &[]);
        assert_eq!(
            decision_for(&out2, "bridge"),
            &SmartSendDecision::Suppressed
        );

        // Master override changes kelvin by >100K -> material after interval.
        sm.set_override(None, Some(3000), None, None, None);
        let out3 = policy.tick(&mut sm, &cfg, t0 + Duration::seconds(40), 0, &[]);
        match decision_for(&out3, "bridge") {
            SmartSendDecision::WouldSend(SmartSendKind::Full) => {}
            other => panic!("expected WouldSend after override, got {other:?}"),
        }
        let desired3 = out3.decisions[0].desired.clone();
        let states3 = sent_states_for_target(
            &cfg.smart_lighting.targets["bridge"],
            &desired3,
            &BTreeMap::new(),
        );
        policy.record_send("bridge", &desired3, states3, t0 + Duration::seconds(40));
        // Return to Auto resumes scheduled tracking: the schedule target
        // (6500K) differs materially from the override send (3000K).
        sm.return_to_auto();
        let out4 = policy.tick(&mut sm, &cfg, t0 + Duration::seconds(80), 0, &[]);
        match decision_for(&out4, "bridge") {
            SmartSendDecision::WouldSend(SmartSendKind::Full) => {}
            other => panic!("expected WouldSend after return_to_auto, got {other:?}"),
        }
    }

    #[test]
    fn pause_yields_neutral_master_picture() {
        let mut cfg = base_config();
        enable_with_hue(&mut cfg);
        let mut sm = StateMachine::new();
        let mut policy = SmartLightingPolicy::new();
        let t0 = at(2026, 6, 1, 12, 0);

        // Establish a non-neutral master override, then record its send.
        sm.set_override(None, Some(2200), Some(0.4), Some(30), None);
        let out_warm = policy.tick(&mut sm, &cfg, t0, 0, &[]);
        let desired_warm = out_warm.decisions[0].desired.clone();
        let states = sent_states_for_target(
            &cfg.smart_lighting.targets["bridge"],
            &desired_warm,
            &BTreeMap::new(),
        );
        policy.record_send("bridge", &desired_warm, states, t0);

        // Enter Pause: needs a schedule_eval for set_pause.
        let eval = crate::schedule::evaluate_schedule(&cfg.schedule, t0, 0);
        sm.set_pause(PauseMode::Indefinite, t0 + Duration::seconds(30), &eval);
        let out = policy.tick(&mut sm, &cfg, t0 + Duration::seconds(45), 0, &[]);
        let d = out.decisions.iter().find(|d| d.target == "bridge").unwrap();
        // Pause neutral: 6500K, full brightness (hw 100 when scheduled).
        assert!(d.desired.on);
        assert!((d.desired.kelvin - 6500.0).abs() < 1e-6);
        assert_eq!(d.desired.brightness_percent, 100);
        assert!(matches!(
            d.decision,
            SmartSendDecision::WouldSend(SmartSendKind::Full)
        ));
    }

    #[test]
    fn sync_now_target_bypasses_via_tick() {
        let mut cfg = base_config();
        enable_with_hue(&mut cfg);
        let mut sm = StateMachine::new();
        let mut policy = SmartLightingPolicy::new();
        let t0 = at(2026, 6, 1, 12, 0);

        let out = policy.tick(&mut sm, &cfg, t0, 0, &[]);
        let desired = out.decisions[0].desired.clone();
        let states = sent_states_for_target(
            &cfg.smart_lighting.targets["bridge"],
            &desired,
            &BTreeMap::new(),
        );
        policy.record_send("bridge", &desired, states, t0);

        // One second later, no change, no sync-now -> suppressed.
        let out2 = policy.tick(&mut sm, &cfg, t0 + Duration::seconds(1), 0, &[]);
        assert_eq!(
            decision_for(&out2, "bridge"),
            &SmartSendDecision::Suppressed
        );
        // sync-now for this target -> WouldSend despite identical state.
        let out3 = policy.tick(
            &mut sm,
            &cfg,
            t0 + Duration::seconds(2),
            0,
            &["bridge".to_string()],
        );
        assert_eq!(
            decision_for(&out3, "bridge"),
            &SmartSendDecision::WouldSend(SmartSendKind::Full)
        );
        // sync-now for a DIFFERENT target name does nothing.
        let out4 = policy.tick(
            &mut sm,
            &cfg,
            t0 + Duration::seconds(3),
            0,
            &["other".to_string()],
        );
        assert_eq!(
            decision_for(&out4, "bridge"),
            &SmartSendDecision::Suppressed
        );
    }

    #[test]
    fn backoff_suppresses_until_expiry_and_sync_now_clears_it() {
        let mut cfg = base_config();
        enable_with_hue(&mut cfg);
        let mut sm = StateMachine::new();
        let mut policy = SmartLightingPolicy::new();
        let t0 = at(2026, 6, 1, 12, 0);

        let out = policy.tick(&mut sm, &cfg, t0, 0, &[]);
        let desired = out.decisions[0].desired.clone();
        let states = sent_states_for_target(
            &cfg.smart_lighting.targets["bridge"],
            &desired,
            &BTreeMap::new(),
        );
        policy.record_send("bridge", &desired, states, t0);

        // Simulate a manual-change poll: every light backed off 30 min.
        let runtime = policy.runtime_mut("bridge").unwrap();
        for light in runtime.lights.values_mut() {
            light.backoff_until = Some(t0 + Duration::minutes(30));
        }

        // While backed off, ordinary ticks suppress sends.
        let out = policy.tick(&mut sm, &cfg, t0 + Duration::minutes(5), 0, &[]);
        assert_eq!(decision_for(&out, "bridge"), &SmartSendDecision::Suppressed);

        // Sync-now is explicit user intent: it clears the back-off and
        // sends (it never clears enable flags — those gates stay).
        let out = policy.tick(
            &mut sm,
            &cfg,
            t0 + Duration::minutes(6),
            0,
            &["bridge".to_string()],
        );
        assert_eq!(
            decision_for(&out, "bridge"),
            &SmartSendDecision::WouldSend(SmartSendKind::Full)
        );
        let runtime = policy.runtime("bridge").unwrap();
        assert!(
            runtime.lights.values().all(|l| l.backoff_until.is_none()),
            "sync-now must clear per-light back-off"
        );

        // Expiry recalibrates on the next material send: back off again
        // for 10 minutes, make the next desired materially different,
        // and confirm suppression before expiry but a send after it.
        let runtime = policy.runtime_mut("bridge").unwrap();
        for light in runtime.lights.values_mut() {
            light.backoff_until = Some(t0 + Duration::minutes(16));
        }
        let mut stale = desired.clone();
        stale.kelvin -= 1000.0;
        policy.runtime_mut("bridge").unwrap().last_sent = Some(stale);
        let out = policy.tick(&mut sm, &cfg, t0 + Duration::minutes(10), 0, &[]);
        assert_eq!(decision_for(&out, "bridge"), &SmartSendDecision::Suppressed);
        let out = policy.tick(&mut sm, &cfg, t0 + Duration::minutes(17), 0, &[]);
        assert_eq!(
            decision_for(&out, "bridge"),
            &SmartSendDecision::WouldSend(SmartSendKind::Full)
        );
        // Recording that recalibrating send clears the stale back-off.
        let sent = out.decisions[0].desired.clone();
        policy.record_send(
            "bridge",
            &sent,
            sent_states_for_target(
                &cfg.smart_lighting.targets["bridge"],
                &sent,
                &BTreeMap::new(),
            ),
            t0 + Duration::minutes(17),
        );
        let runtime = policy.runtime("bridge").unwrap();
        assert!(
            runtime.lights.values().all(|l| l.backoff_until.is_none()),
            "the recalibrating send must clear back-off"
        );
    }

    #[test]
    fn backoff_suppresses_only_the_backed_off_light() {
        // Spec (#91): suppression is per-light — a sibling light on the
        // same Hue target still sends while one light is backed off.
        let mut cfg = base_config();
        enable_with_hue(&mut cfg);
        let Some(SmartTargetConfig::Hue(t)) = cfg.smart_lighting.targets.get_mut("bridge") else {
            panic!("bridge must be hue");
        };
        t.lights.push(SmartLightConfig {
            id: "light-2".to_string(),
            enabled: true,
            dusk_to_dawn: false,
            recalibration: SmartRecalibration::default(),
        });
        let mut sm = StateMachine::new();
        let mut policy = SmartLightingPolicy::new();
        let t0 = at(2026, 6, 1, 12, 0);

        let out = policy.tick(&mut sm, &cfg, t0, 0, &[]);
        let desired = out.decisions[0].desired.clone();
        policy.record_send(
            "bridge",
            &desired,
            sent_states_for_target(
                &cfg.smart_lighting.targets["bridge"],
                &desired,
                &BTreeMap::new(),
            ),
            t0,
        );

        // Only light-1 is backed off; force a material change so the
        // tick is not suppressed on materiality grounds.
        let runtime = policy.runtime_mut("bridge").unwrap();
        runtime.lights.get_mut("light-1").unwrap().backoff_until = Some(t0 + Duration::minutes(30));
        let mut stale = desired.clone();
        stale.kelvin -= 1000.0;
        runtime.last_sent = Some(stale);

        let out = policy.tick(&mut sm, &cfg, t0 + Duration::minutes(5), 0, &[]);
        let decision = &out.decisions[0];
        assert_eq!(
            decision.decision,
            SmartSendDecision::WouldSend(SmartSendKind::Full),
            "sibling light must still send while light-1 is backed off"
        );
        assert_eq!(decision.backed_off_lights, vec!["light-1".to_string()]);

        // Recording the sibling's send clears only the sibling's state;
        // light-1 stays backed off.
        let sent = decision.desired.clone();
        let mut states = sent_states_for_target(
            &cfg.smart_lighting.targets["bridge"],
            &sent,
            &BTreeMap::new(),
        );
        states.retain(|id, _| !decision.backed_off_lights.contains(id));
        policy.record_send("bridge", &sent, states, t0 + Duration::minutes(5));
        let runtime = policy.runtime("bridge").unwrap();
        assert_eq!(
            runtime.lights["light-1"].backoff_until,
            Some(t0 + Duration::minutes(30)),
            "backed-off light keeps its back-off across a sibling send"
        );
        assert!(runtime.lights["light-2"].backoff_until.is_none());
    }

    #[test]
    fn secrets_persist_through_toml_save_load_round_trip() {
        let toml = r#"
schema_version = 1
[smart_lighting]
enabled = true
[smart_lighting.targets.bridge]
kind = "hue"
name = "bridge"
host = "192.168.1.10"
api_user_token = "super-secret"
[[smart_lighting.targets.bridge.lights]]
id = "light-1"
enabled = true
[smart_lighting.targets.ha]
kind = "webhook"
name = "ha"
url = "http://192.168.1.20:8123/api/webhook/lumos"
bearer_secret = "hook-secret"
"#;
        let cfg = LumosConfig::from_toml_str(toml).expect("config parses");

        // TOML output carries the secrets (local file is their home);
        // JSON/serde output still never does.
        let toml_out = cfg.to_toml_string().expect("serialize");
        assert!(toml_out.contains("super-secret"));
        assert!(toml_out.contains("hook-secret"));
        let json_out = serde_json::to_string(&cfg).expect("json serialize");
        assert!(!json_out.contains("super-secret"));
        assert!(!json_out.contains("hook-secret"));

        // save_atomic -> load_from_path round-trips the secrets.
        let dir = std::env::temp_dir().join(format!("lumos-sl-secret-test-{}", std::process::id()));
        let path = dir.join("config.toml");
        cfg.save_atomic(&path).expect("save");
        let loaded = LumosConfig::load_from_path(&path).expect("load");
        let _ = std::fs::remove_dir_all(&dir);

        let SmartTargetConfig::Hue(hue) = &loaded.smart_lighting.targets["bridge"] else {
            panic!("expected hue target");
        };
        assert_eq!(hue.api_user_token, "super-secret");
        let SmartTargetConfig::Webhook(hook) = &loaded.smart_lighting.targets["ha"] else {
            panic!("expected webhook target");
        };
        assert_eq!(hook.bearer_secret, "hook-secret");
    }

    // -- Hue pairing/list parsing (#90) --------------------------------------

    #[test]
    fn hue_pair_response_classifies_success_link_and_failure() {
        let ok: serde_json::Value =
            serde_json::from_str(r#"[{"success":{"username":"abc123token"}}]"#).unwrap();
        assert_eq!(
            parse_hue_pair_response(&ok),
            HuePairOutcome::Paired("abc123token".to_string())
        );
        let link: serde_json::Value = serde_json::from_str(
            r#"[{"error":{"type":101,"address":"","description":"link button not pressed"}}]"#,
        )
        .unwrap();
        assert_eq!(
            parse_hue_pair_response(&link),
            HuePairOutcome::LinkButtonNotPressed
        );
        let refused: serde_json::Value = serde_json::from_str(
            r#"[{"error":{"type":7,"address":"/username","description":"invalid value"}}]"#,
        )
        .unwrap();
        assert!(matches!(
            parse_hue_pair_response(&refused),
            HuePairOutcome::Failed(_)
        ));
        assert!(matches!(
            parse_hue_pair_response(&serde_json::json!({})),
            HuePairOutcome::Failed(_)
        ));
        assert!(matches!(
            parse_hue_pair_response(&serde_json::json!([])),
            HuePairOutcome::Failed(_)
        ));
    }

    #[test]
    fn hue_lights_listing_captures_capability_facts() {
        let body: serde_json::Value = serde_json::from_str(
            r#"{
              "1": {"name":"Desk","type":"Extended color light","modelid":"LCT001",
                    "state":{"on":true,"reachable":true},
                    "capabilities":{"control":{"ct":{"min":200,"max":400}}}},
              "2": {"name":"Porch","type":"Color temperature light","modelid":"LTW001",
                    "state":{"on":false,"reachable":true},
                    "capabilities":{"colorct":{"ct":{"min_mirek":180,"max_mirek":450}}}},
              "3": {"name":"Hall","type":"Dimmable light","modelid":"LWB004",
                    "state":{"on":true,"reachable":false},
                    "capabilities":{"control":{"mindimlevel":2000}}}
            }"#,
        )
        .unwrap();
        let lights = parse_hue_lights_response(&body);
        assert_eq!(lights.len(), 3);
        assert_eq!(lights["1"].name, "Desk");
        assert!(lights["1"].reachable);
        assert_eq!(
            lights["1"].capability,
            SmartLightCapability::ColorTemperature {
                mirek_min: 200,
                mirek_max: 400
            }
        );
        assert_eq!(
            lights["2"].capability,
            SmartLightCapability::ColorTemperature {
                mirek_min: 180,
                mirek_max: 450
            }
        );
        assert_eq!(lights["3"].capability, SmartLightCapability::BrightnessOnly);
        assert!(!lights["3"].reachable);
        // Malformed bodies degrade to an empty listing, never a panic.
        assert!(parse_hue_lights_response(&serde_json::json!([])).is_empty());
    }

    #[test]
    fn preserve_secrets_and_capabilities_keeps_token_through_patch_shape() {
        let mut previous = SmartLightingConfig {
            enabled: true,
            ..SmartLightingConfig::default()
        };
        previous.targets.insert(
            "bridge".to_string(),
            SmartTargetConfig::Hue(HueTargetConfig {
                name: "bridge".to_string(),
                host: "192.168.1.10".to_string(),
                api_user_token: "paired-token".to_string(),
                lights: vec![SmartLightConfig::default()],
                enabled: true,
                capabilities: BTreeMap::from([(
                    "1".to_string(),
                    HueLightRuntime {
                        name: "Desk".to_string(),
                        light_type: "Extended color light".to_string(),
                        modelid: "LCT001".to_string(),
                        reachable: true,
                        capability: SmartLightCapability::ColorTemperature {
                            mirek_min: 200,
                            mirek_max: 400,
                        },
                    },
                )]),
            }),
        );
        // The JSON patch shape: token/capabilities do not survive serde.
        let mut next: SmartLightingConfig =
            serde_json::from_value(serde_json::to_value(&previous).unwrap()).unwrap();
        next.preserve_secrets_and_capabilities(&previous);
        let SmartTargetConfig::Hue(t) = &next.targets["bridge"] else {
            panic!("expected hue target");
        };
        assert_eq!(t.api_user_token, "paired-token");
        assert_eq!(t.capabilities.len(), 1);
        // A removed target loses its token with the config entry.
        let mut removed = previous.clone();
        removed.targets.clear();
        removed.preserve_secrets_and_capabilities(&previous);
        assert!(removed.targets.is_empty());
    }
}
