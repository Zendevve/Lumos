//! Config-intent patch building: the single home for intent → validated
//! JSON Merge Patch construction.
//!
//! UI tabs, the Flyout drawer, and the CLI are adapters that supply intent
//! (a Preset Profile save, a Calibration Offset change, a Hotkey Binding…)
//! and send the returned patch over the IPC seam. The daemon re-validates
//! the applied result, so a stale adapter config cannot corrupt state.

use serde_json::{Map, Value, json};

use crate::als::{
    DEFAULT_ALS_BRIGHT_LUX, DEFAULT_ALS_DARK_LUX, MAX_SMOOTHING_SECS, MAX_STALE_SECS,
    MIN_SMOOTHING_SECS, MIN_STALE_SECS,
};
use crate::config::{
    AlsConfig, AlsMode, AppRule, AppRuleAction, BackendOverride, CustomTintConfig,
    GenericVcpFeatureConfig, HotkeysConfig, LumosConfig, MonitorConfig, ProfileConfig,
    ScheduleConfig, ScheduleMode, canonical_builtin_profile_name, clamp_brightness_offset,
    clamp_kelvin_offset,
};
use crate::state::{EEPROM_MIN_DELTA_PERCENT_FLOOR, EEPROM_MIN_INTERVAL_SECS_FLOOR};

/// Upper bound for `schedule.transition_minutes`.
pub const MAX_TRANSITION_MINUTES: u32 = 180;
/// Inclusive bound for `schedule.minute_offset`.
pub const MAX_MINUTE_OFFSET: i32 = crate::config::MAX_MINUTE_OFFSET;

fn clamp_tint_channel(val: f32) -> f32 {
    if val.is_finite() {
        val.clamp(0.0, 1.0)
    } else {
        1.0
    }
}

// ---------------------------------------------------------------------------
// Schedule intents
// ---------------------------------------------------------------------------

/// Which schedule level field a drag targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleLevelField {
    DayKelvin,
    NightKelvin,
    DayBrightness,
    NightBrightness,
}

impl ScheduleLevelField {
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::DayKelvin => "day_kelvin",
            Self::NightKelvin => "night_kelvin",
            Self::DayBrightness => "day_brightness",
            Self::NightBrightness => "night_brightness",
        }
    }
}

/// Builds a JSON Merge Patch updating `schedule.mode`.
#[must_use]
pub fn build_schedule_mode_patch(mode: ScheduleMode) -> Value {
    json!({
        "schedule": {
            "mode": mode
        }
    })
}

/// Builds a JSON Merge Patch updating `schedule.latitude` and `schedule.longitude`.
#[must_use]
pub fn build_coordinates_patch(lat: f64, lon: f64) -> Value {
    json!({
        "schedule": {
            "mode": ScheduleMode::Solar,
            "latitude": lat,
            "longitude": lon
        }
    })
}

/// Builds a JSON Merge Patch updating manual sunrise and sunset times.
#[must_use]
pub fn build_manual_times_patch(sunrise: &str, sunset: &str) -> Value {
    json!({
        "schedule": {
            "mode": ScheduleMode::Manual,
            "manual_sunrise": sunrise,
            "manual_sunset": sunset
        }
    })
}

/// Builds a JSON Merge Patch updating one Day/Night Kelvin or Brightness field.
#[must_use]
pub fn build_schedule_level_patch(field: ScheduleLevelField, value: u32) -> Value {
    json!({
        "schedule": {
            field.key(): value
        }
    })
}

/// Builds a JSON Merge Patch updating `schedule.transition_minutes`.
/// Clears any `schedule.transition_seconds` override (JSON Merge Patch
/// `null` removes the key) so the minutes value is the resolved duration
/// again — the legacy slider must reflect what the evaluator runs.
#[must_use]
pub fn build_transition_minutes_patch(minutes: u32) -> Value {
    json!({
        "schedule": {
            "transition_minutes": minutes.min(MAX_TRANSITION_MINUTES),
            "transition_seconds": Value::Null
        }
    })
}

/// Builds a JSON Merge Patch updating `schedule.transition_seconds`
/// (fast-transition presets; takes precedence over `transition_minutes`).
#[must_use]
pub fn build_transition_seconds_patch(seconds: u32) -> Value {
    json!({
        "schedule": {
            "transition_seconds": seconds
        }
    })
}

/// Builds a JSON Merge Patch updating `schedule.transition_offset`,
/// clamped to `0.0..=1.0` (non-finite values settle on the centred `0.5`).
#[must_use]
pub fn build_transition_offset_patch(offset: f64) -> Value {
    let clamped = if offset.is_finite() {
        offset.clamp(0.0, 1.0)
    } else {
        crate::config::DEFAULT_TRANSITION_OFFSET
    };
    json!({
        "schedule": {
            "transition_offset": clamped
        }
    })
}

/// Builds a JSON Merge Patch updating `schedule.minute_offset`, clamped
/// to `-MAX_MINUTE_OFFSET..=MAX_MINUTE_OFFSET`.
#[must_use]
pub fn build_minute_offset_patch(minute_offset: i32) -> Value {
    json!({
        "schedule": {
            "minute_offset": minute_offset.clamp(-MAX_MINUTE_OFFSET, MAX_MINUTE_OFFSET)
        }
    })
}

/// Builds a JSON Merge Patch updating the Bedtime fields (#54):
/// `wake_time` (local `HH:MM`; `None` clears it via merge-patch null, so
/// bedtime is off and evaluation returns to parity), `sleep_hours`
/// (clamped to `MIN_SLEEP_HOURS..=MAX_SLEEP_HOURS`, non-finite settles on
/// the default), and `bedtime_kelvin` (`None` clears it, restoring the
/// evaluation-time `night_kelvin - 400` resolution; `Some` clamps to
/// `1000..=10000`).
#[must_use]
pub fn build_bedtime_patch(
    wake_time: Option<&str>,
    sleep_hours: f64,
    bedtime_kelvin: Option<u32>,
) -> Value {
    use crate::config::{DEFAULT_SLEEP_HOURS, MAX_SLEEP_HOURS, MIN_SLEEP_HOURS};
    let sleep = if sleep_hours.is_finite() {
        sleep_hours.clamp(MIN_SLEEP_HOURS, MAX_SLEEP_HOURS)
    } else {
        DEFAULT_SLEEP_HOURS
    };
    json!({
        "schedule": {
            "wake_time": wake_time,
            "sleep_hours": sleep,
            "bedtime_kelvin": bedtime_kelvin.map(|k| k.clamp(1000, 10_000)),
        }
    })
}

/// Builds a JSON Merge Patch updating `schedule.couple_warmth_to_backlight` (#74).
#[must_use]
pub fn build_couple_warmth_to_backlight_patch(enabled: bool) -> Value {
    json!({
        "schedule": {
            "couple_warmth_to_backlight": enabled
        }
    })
}

/// Builds a JSON Merge Patch updating `schedule.schedule_hardware_brightness`.
#[must_use]
pub fn build_schedule_hardware_brightness_patch(enabled: bool) -> Value {
    json!({
        "schedule": {
            "schedule_hardware_brightness": enabled
        }
    })
}

/// Builds one JSON Merge Patch updating all four schedule Day/Night level fields.
#[must_use]
pub fn build_day_night_levels_patch(
    day_kelvin: u32,
    night_kelvin: u32,
    day_brightness: u8,
    night_brightness: u8,
) -> Value {
    use crate::color::{MAX_KELVIN, MIN_KELVIN};
    json!({
        "schedule": {
            "day_kelvin": day_kelvin.clamp(MIN_KELVIN as u32, MAX_KELVIN as u32),
            "night_kelvin": night_kelvin.clamp(MIN_KELVIN as u32, MAX_KELVIN as u32),
            "day_brightness": day_brightness.clamp(10, 100),
            "night_brightness": night_brightness.clamp(10, 100),
        }
    })
}

/// Named Dashboard Schedule-tab schedule preset (#57): a bundle of
/// [`ScheduleConfig`] fields applied in one click, not a Preset Profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchedulePreset {
    /// Solar mode at day 6500K / night 3400K — and nothing else:
    /// brightness, transition, and any `transition_seconds` override are
    /// left untouched.
    Classic,
    /// Static mode holding the 6500K / 80 day levels continuously (no solar
    /// timing while active); night levels and transition are left untouched.
    WorkingLate,
}

/// The single field bundle behind every [`SchedulePreset`]: `apply_to`
/// and [`build_schedule_preset_patch`] both consume it, so the optimistic
/// UI mutation and the merge patch can never drift apart. `None` fields
/// are untouched by the preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SchedulePresetBundle {
    mode: ScheduleMode,
    day_kelvin: Option<u32>,
    night_kelvin: Option<u32>,
    day_brightness: Option<u8>,
    night_brightness: Option<u8>,
}

impl SchedulePreset {
    fn bundle(self) -> SchedulePresetBundle {
        match self {
            Self::Classic => SchedulePresetBundle {
                mode: ScheduleMode::Solar,
                day_kelvin: Some(6500),
                night_kelvin: Some(3400),
                day_brightness: None,
                night_brightness: None,
            },
            Self::WorkingLate => SchedulePresetBundle {
                mode: ScheduleMode::Static,
                day_kelvin: Some(6500),
                night_kelvin: None,
                day_brightness: Some(80),
                night_brightness: None,
            },
        }
    }

    /// Applies this preset's bundle to `schedule` in place (the optimistic
    /// UI mutation paired with [`build_schedule_preset_patch`]).
    pub fn apply_to(self, schedule: &mut ScheduleConfig) {
        let bundle = self.bundle();
        schedule.mode = bundle.mode;
        if let Some(day_kelvin) = bundle.day_kelvin {
            schedule.day_kelvin = day_kelvin;
        }
        if let Some(night_kelvin) = bundle.night_kelvin {
            schedule.night_kelvin = night_kelvin;
        }
        if let Some(day_brightness) = bundle.day_brightness {
            schedule.day_brightness = day_brightness;
        }
        if let Some(night_brightness) = bundle.night_brightness {
            schedule.night_brightness = night_brightness;
        }
    }
}

/// Builds one JSON Merge Patch applying a [`SchedulePreset`] bundle.
#[must_use]
pub fn build_schedule_preset_patch(preset: SchedulePreset) -> Value {
    let bundle = preset.bundle();
    let mut schedule = serde_json::Map::new();
    schedule.insert("mode".to_owned(), json!(bundle.mode));
    if let Some(day_kelvin) = bundle.day_kelvin {
        schedule.insert("day_kelvin".to_owned(), json!(day_kelvin));
    }
    if let Some(night_kelvin) = bundle.night_kelvin {
        schedule.insert("night_kelvin".to_owned(), json!(night_kelvin));
    }
    if let Some(day_brightness) = bundle.day_brightness {
        schedule.insert("day_brightness".to_owned(), json!(day_brightness));
    }
    if let Some(night_brightness) = bundle.night_brightness {
        schedule.insert("night_brightness".to_owned(), json!(night_brightness));
    }
    json!({ "schedule": schedule })
}

// ---------------------------------------------------------------------------
// General / automation / hotkey / DDC intents
// ---------------------------------------------------------------------------

/// Builds a JSON Merge Patch updating `general.autostart`.
#[must_use]
pub fn build_autostart_patch(enabled: bool) -> Value {
    json!({
        "general": {
            "autostart": enabled
        }
    })
}

/// Builds a JSON Merge Patch updating `automation.pause_on_fullscreen`.
#[must_use]
pub fn build_pause_on_fullscreen_patch(enabled: bool) -> Value {
    json!({
        "automation": {
            "pause_on_fullscreen": enabled
        }
    })
}

/// Builds a JSON Merge Patch updating `automation.idle_dim_enabled` (#77).
#[must_use]
pub fn build_idle_dim_enabled_patch(enabled: bool) -> Value {
    json!({
        "automation": {
            "idle_dim_enabled": enabled
        }
    })
}

/// Builds a JSON Merge Patch updating `general.disable_in_rdp` (#77).
#[must_use]
pub fn build_disable_in_rdp_patch(enabled: bool) -> Value {
    json!({
        "general": {
            "disable_in_rdp": enabled
        }
    })
}

/// Builds a JSON Merge Patch updating `general.show_hotkey_osd`.
#[must_use]
pub fn build_show_hotkey_osd_patch(enabled: bool) -> Value {
    json!({
        "general": {
            "show_hotkey_osd": enabled
        }
    })
}

/// Builds a JSON Merge Patch setting `general.dashboard_bounds` (#80):
/// `Some` remembers a Dashboard window position (sanitized so the result
/// always passes validation); `None` is the Reset-position clear — the
/// merge-patch `null` removes the key, so the next open centres.
#[must_use]
pub fn build_dashboard_bounds_patch(bounds: Option<crate::config::DashboardWindowBounds>) -> Value {
    json!({
        "general": {
            "dashboard_bounds": bounds.map(crate::config::DashboardWindowBounds::sanitized)
        }
    })
}

/// Builds a JSON Merge Patch updating `general.tray_wheel_invert`.
#[must_use]
pub fn build_tray_wheel_invert_patch(enabled: bool) -> Value {
    json!({
        "general": {
            "tray_wheel_invert": enabled
        }
    })
}

/// Builds a JSON Merge Patch updating `general.grayscale_enabled` (#73).
#[must_use]
pub fn build_grayscale_patch(enabled: bool) -> Value {
    json!({
        "general": {
            "grayscale_enabled": enabled
        }
    })
}

/// Builds a JSON Merge Patch updating `general.osd_style` (#78).
#[must_use]
pub fn build_osd_style_patch(style: crate::config::OsdStyle) -> Value {
    json!({
        "general": {
            "osd_style": style
        }
    })
}

/// Builds a JSON Merge Patch updating `general.dim_on_pause` (#74).
#[must_use]
pub fn build_dim_on_pause_patch(enabled: bool) -> Value {
    json!({
        "general": {
            "dim_on_pause": enabled
        }
    })
}

/// Builds a JSON Merge Patch updating `general.restore_gamma_on_exit`.
#[must_use]
pub fn build_restore_gamma_on_exit_patch(enabled: bool) -> Value {
    json!({
        "general": {
            "restore_gamma_on_exit": enabled
        }
    })
}

/// Builds a JSON Merge Patch updating `general.gamma_watchdog_interval_secs`.
#[must_use]
pub fn build_gamma_watchdog_interval_patch(interval_secs: u64) -> Value {
    json!({
        "general": {
            "gamma_watchdog_interval_secs": interval_secs
        }
    })
}

/// Builds a JSON Merge Patch updating `general.turn_off_displays_signal`.
#[must_use]
pub fn build_turn_off_displays_signal_patch(signal: crate::config::TurnOffDisplaysSignal) -> Value {
    json!({
        "general": {
            "turn_off_displays_signal": signal
        }
    })
}

/// Builds a JSON Merge Patch updating `ddcci.enabled`.
#[must_use]
pub fn build_ddcci_enabled_patch(enabled: bool) -> Value {
    json!({
        "ddcci": {
            "enabled": enabled
        }
    })
}

/// Builds a JSON Merge Patch updating the EEPROM Guard minimum delta,
/// floored at [`EEPROM_MIN_DELTA_PERCENT_FLOOR`] (ADR-0005).
#[must_use]
pub fn build_ddcci_eeprom_delta_patch(min_delta_percent: u8) -> Value {
    json!({
        "ddcci": {
            "eeprom_min_delta_percent": min_delta_percent.clamp(EEPROM_MIN_DELTA_PERCENT_FLOOR, 100)
        }
    })
}

/// Builds a JSON Merge Patch updating the EEPROM Guard minimum interval,
/// floored at [`EEPROM_MIN_INTERVAL_SECS_FLOOR`] (ADR-0005).
#[must_use]
pub fn build_ddcci_eeprom_interval_patch(min_interval_secs: u64) -> Value {
    json!({
        "ddcci": {
            "eeprom_min_interval_secs": min_interval_secs.max(EEPROM_MIN_INTERVAL_SECS_FLOOR)
        }
    })
}

/// Builds a JSON Merge Patch setting one Hotkey Binding by its config key.
#[must_use]
pub fn build_hotkey_patch(config_key: &str, binding: &str) -> Value {
    json!({
        "hotkeys": {
            config_key: binding
        }
    })
}

/// Builds a JSON Merge Patch setting the Preset Profile name bound to the
/// parameterized activate-profile hotkey (trimmed).
#[must_use]
pub fn build_hotkey_activate_profile_name_patch(profile_name: &str) -> Value {
    json!({
        "hotkeys": {
            "activate_profile_name": profile_name.trim()
        }
    })
}

/// Builds a JSON Merge Patch resetting all Hotkey Bindings to defaults.
#[must_use]
pub fn build_hotkey_reset_defaults_patch() -> Value {
    json!({
        "hotkeys": HotkeysConfig::default()
    })
}

// ---------------------------------------------------------------------------
// Reset-all intent
// ---------------------------------------------------------------------------

/// Builds a full-replace JSON Merge Patch that resets the entire configuration
/// to [`LumosConfig::default()`].
///
/// A plain serialized-defaults patch is not enough: RFC 7396 merging recurses
/// into objects, so surplus keys in the `monitors`/`profiles` maps would
/// survive. This patch therefore nulls every key present in `current` but
/// absent from the defaults (and clears optional fields the defaults leave
/// unset), so applying it through the daemon's existing `update_config` path
/// yields exactly the default configuration.
#[must_use]
pub fn build_reset_all_patch(current: &LumosConfig) -> Value {
    let current_value = serde_json::to_value(current).unwrap_or_else(|_| json!({}));
    let default_value = serde_json::to_value(LumosConfig::default()).unwrap_or_else(|_| json!({}));
    full_replace_merge_patch(&current_value, &default_value)
}

fn full_replace_merge_patch(current: &Value, target: &Value) -> Value {
    match (current, target) {
        (Value::Object(current_map), Value::Object(target_map)) => {
            let mut patch = Map::new();
            for (key, target_value) in target_map {
                let patch_value = match current_map.get(key) {
                    Some(current_value) => full_replace_merge_patch(current_value, target_value),
                    None => target_value.clone(),
                };
                patch.insert(key.clone(), patch_value);
            }
            for key in current_map.keys() {
                if !target_map.contains_key(key) {
                    patch.insert(key.clone(), Value::Null);
                }
            }
            Value::Object(patch)
        }
        _ => target.clone(),
    }
}

// ---------------------------------------------------------------------------
// App Rule intents
// ---------------------------------------------------------------------------

/// Builds a JSON Merge Patch replacing `app_rules`.
#[must_use]
pub fn build_app_rules_patch(rules: &[AppRule]) -> Value {
    json!({ "app_rules": rules })
}

/// Inserts or updates an App Rule in a copy of the configured rules.
///
/// `profile_name` is the Preset Profile for `AppRuleAction::Profile`;
/// an existing rule keeps its profile when none is supplied, and a new
/// rule defaults to `"neutral"`.
#[must_use]
pub fn upsert_app_rule(
    rules: &[AppRule],
    exe_input: &str,
    action: AppRuleAction,
    profile_name: Option<&str>,
) -> Option<Vec<AppRule>> {
    let process_name = crate::config::normalize_executable_name(exe_input)?;
    let supplied = profile_name.map(ToOwned::to_owned);
    let mut updated = rules.to_vec();
    if let Some(existing) = updated
        .iter_mut()
        .find(|rule| rule.process_name.eq_ignore_ascii_case(&process_name))
    {
        existing.action = action;
        existing.profile_name = match action {
            AppRuleAction::Pause => None,
            AppRuleAction::Profile => existing
                .profile_name
                .clone()
                .or(supplied)
                .or_else(|| Some("neutral".to_owned())),
        };
    } else {
        updated.push(AppRule {
            process_name,
            action,
            profile_name: match action {
                AppRuleAction::Pause => None,
                AppRuleAction::Profile => supplied.or_else(|| Some("neutral".to_owned())),
            },
        });
    }
    Some(updated)
}

/// Removes App Rules matching `process_name` (case-insensitive).
#[must_use]
pub fn remove_app_rule(rules: &[AppRule], process_name: &str) -> Vec<AppRule> {
    rules
        .iter()
        .filter(|rule| !rule.process_name.eq_ignore_ascii_case(process_name))
        .cloned()
        .collect()
}

// ---------------------------------------------------------------------------
// Per-Monitor intents (Calibration Offset, Color Backend, Custom Tint, sync)
// ---------------------------------------------------------------------------

/// Clamps each Custom Tint channel into `0.0..=1.0` (non-finite → `1.0`).
#[must_use]
pub fn sanitize_custom_tint(tint: CustomTintConfig) -> CustomTintConfig {
    CustomTintConfig {
        enabled: tint.enabled,
        r: clamp_tint_channel(tint.r),
        g: clamp_tint_channel(tint.g),
        b: clamp_tint_channel(tint.b),
    }
}

/// Returns the saved Monitor entry for `monitor_id`, or a fresh entry named
/// `friendly_name` when none is saved yet.
#[must_use]
pub fn monitor_config_base(
    config: &LumosConfig,
    monitor_id: &str,
    friendly_name: &str,
) -> MonitorConfig {
    let mut entry = config
        .monitors
        .get(monitor_id)
        .cloned()
        .unwrap_or_else(|| MonitorConfig {
            friendly_name: friendly_name.to_owned(),
            ..MonitorConfig::default()
        });
    if entry.friendly_name.trim().is_empty() && !friendly_name.trim().is_empty() {
        entry.friendly_name = friendly_name.to_owned();
    }
    entry
}

/// Builds a JSON Merge Patch replacing one saved Monitor entry.
#[must_use]
pub fn build_monitor_entry_patch(monitor_id: &str, entry: &MonitorConfig) -> Value {
    json!({
        "monitors": {
            monitor_id: entry
        }
    })
}

/// Builds a patch setting a Monitor's Calibration Offset (Kelvin), clamped.
#[must_use]
pub fn build_monitor_kelvin_offset_patch(
    config: &LumosConfig,
    monitor_id: &str,
    friendly_name: &str,
    kelvin_offset: i32,
) -> Value {
    let mut entry = monitor_config_base(config, monitor_id, friendly_name);
    entry.kelvin_offset = clamp_kelvin_offset(kelvin_offset);
    build_monitor_entry_patch(monitor_id, &entry)
}

/// Builds a patch setting a Monitor's Calibration Offset (brightness), clamped.
#[must_use]
pub fn build_monitor_brightness_offset_patch(
    config: &LumosConfig,
    monitor_id: &str,
    friendly_name: &str,
    brightness_offset: i32,
) -> Value {
    let mut entry = monitor_config_base(config, monitor_id, friendly_name);
    entry.brightness_offset = clamp_brightness_offset(brightness_offset);
    build_monitor_entry_patch(monitor_id, &entry)
}

/// Builds a patch setting a Monitor's BackendOverride.
#[must_use]
pub fn build_monitor_backend_override_patch(
    config: &LumosConfig,
    monitor_id: &str,
    friendly_name: &str,
    backend_override: BackendOverride,
) -> Value {
    let mut entry = monitor_config_base(config, monitor_id, friendly_name);
    entry.backend_override = backend_override;
    build_monitor_entry_patch(monitor_id, &entry)
}

/// Builds a patch setting a Monitor's Custom Tint, sanitized.
#[must_use]
pub fn build_monitor_custom_tint_patch(
    config: &LumosConfig,
    monitor_id: &str,
    friendly_name: &str,
    custom_tint: CustomTintConfig,
) -> Value {
    let mut entry = monitor_config_base(config, monitor_id, friendly_name);
    entry.custom_tint = sanitize_custom_tint(custom_tint);
    build_monitor_entry_patch(monitor_id, &entry)
}

/// Builds a patch setting a Monitor's Hardware RGB Gain percent triple,
/// clamped to `0..=100` per channel.
#[must_use]
pub fn build_monitor_rgb_gain_patch(
    config: &LumosConfig,
    monitor_id: &str,
    friendly_name: &str,
    rgb_gain: crate::color_backend::RgbGainPercent,
) -> Value {
    let mut entry = monitor_config_base(config, monitor_id, friendly_name);
    entry.hardware_rgb_gain = crate::color_backend::RgbGainPercent::new(rgb_gain.0);
    build_monitor_entry_patch(monitor_id, &entry)
}

/// Clamps a saved contrast percent into `0..=100` (`None` stays `None`).
#[must_use]
pub fn clamp_contrast_percent(percent: Option<u8>) -> Option<u8> {
    percent.map(|v| v.min(100))
}

/// First-edit contrast seed (#65): the saved percent wins, then a live
/// panel read, else the neutral default `50`.
#[must_use]
pub fn seeded_contrast_percent(saved: Option<u8>, live_percent: Option<u8>) -> u8 {
    clamp_contrast_percent(saved)
        .or_else(|| clamp_contrast_percent(live_percent))
        .unwrap_or(50)
}

/// Builds a patch setting a Monitor's saved DDC/CI contrast percent,
/// clamped to `0..=100` (`None` clears the saved value).
#[must_use]
pub fn build_monitor_contrast_patch(
    config: &LumosConfig,
    monitor_id: &str,
    friendly_name: &str,
    contrast_percent: Option<u8>,
) -> Value {
    let mut entry = monitor_config_base(config, monitor_id, friendly_name);
    entry.hardware_contrast_percent = clamp_contrast_percent(contrast_percent);
    build_monitor_entry_patch(monitor_id, &entry)
}

/// Builds a patch toggling a Monitor's Sync with Master.
#[must_use]
pub fn build_monitor_sync_patch(
    config: &LumosConfig,
    monitor_id: &str,
    friendly_name: &str,
    sync: bool,
) -> Value {
    let mut entry = monitor_config_base(config, monitor_id, friendly_name);
    entry.sync_with_master = sync;
    build_monitor_entry_patch(monitor_id, &entry)
}

/// Builds a patch setting a Monitor's user display-name override (rename).
/// The name is trimmed and capped at
/// [`MAX_MONITOR_DISPLAY_NAME_CHARS`](crate::config::MAX_MONITOR_DISPLAY_NAME_CHARS);
/// an empty name clears the override and falls back to the friendly name.
#[must_use]
pub fn build_monitor_display_name_patch(
    config: &LumosConfig,
    monitor_id: &str,
    friendly_name: &str,
    display_name: &str,
) -> Value {
    let mut entry = monitor_config_base(config, monitor_id, friendly_name);
    entry.display_name = display_name
        .trim()
        .chars()
        .take(crate::config::MAX_MONITOR_DISPLAY_NAME_CHARS)
        .collect();
    build_monitor_entry_patch(monitor_id, &entry)
}

/// Builds a patch toggling a Monitor's hidden-from-UI flag.
#[must_use]
pub fn build_monitor_hidden_patch(
    config: &LumosConfig,
    monitor_id: &str,
    friendly_name: &str,
    hidden: bool,
) -> Value {
    let mut entry = monitor_config_base(config, monitor_id, friendly_name);
    entry.hidden = hidden;
    build_monitor_entry_patch(monitor_id, &entry)
}

/// Builds a patch toggling a Monitor's skip-auto-apply flag.
#[must_use]
pub fn build_monitor_skip_auto_apply_patch(
    config: &LumosConfig,
    monitor_id: &str,
    friendly_name: &str,
    skip_auto_apply: bool,
) -> Value {
    let mut entry = monitor_config_base(config, monitor_id, friendly_name);
    entry.skip_auto_apply = skip_auto_apply;
    build_monitor_entry_patch(monitor_id, &entry)
}

/// Builds a patch toggling a Monitor's exclude-hold flag (#76): distinct
/// from skip-auto-apply — the frozen snapshot also ignores global Pause.
#[must_use]
pub fn build_monitor_excluded_patch(
    config: &LumosConfig,
    monitor_id: &str,
    friendly_name: &str,
    excluded: bool,
) -> Value {
    let mut entry = monitor_config_base(config, monitor_id, friendly_name);
    entry.excluded = excluded;
    build_monitor_entry_patch(monitor_id, &entry)
}

/// Builds a patch toggling a Monitor's block-DDC/CI flag.
#[must_use]
pub fn build_monitor_block_ddcci_patch(
    config: &LumosConfig,
    monitor_id: &str,
    friendly_name: &str,
    block_ddcci: bool,
) -> Value {
    let mut entry = monitor_config_base(config, monitor_id, friendly_name);
    entry.block_ddcci = block_ddcci;
    build_monitor_entry_patch(monitor_id, &entry)
}

/// Sanitizes a generic VCP feature list (#67) for intent patches: drops
/// denylisted (dedicated-surface) codes and duplicates (first wins), trims
/// labels, caps them at [`MAX_GENERIC_VCP_LABEL_CHARS`], and strips control
/// characters so the result always passes config validation.
#[must_use]
pub fn sanitize_generic_vcp_features(
    features: &[GenericVcpFeatureConfig],
) -> Vec<GenericVcpFeatureConfig> {
    let mut out: Vec<GenericVcpFeatureConfig> = Vec::with_capacity(features.len());
    for feature in features {
        if crate::color_backend::is_generic_vcp_denied(feature.code) {
            continue;
        }
        if out.iter().any(|existing| existing.code == feature.code) {
            continue;
        }
        let label: String = feature
            .label
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(crate::config::MAX_GENERIC_VCP_LABEL_CHARS)
            .collect();
        out.push(GenericVcpFeatureConfig {
            code: feature.code,
            label,
        });
    }
    out
}

/// Sanitizes a brightness VCP override (#67): only valid VCP codes
/// (`0x01..=0xFF`) survive; anything else clears to `None` (luminance).
#[must_use]
pub fn sanitize_brightness_vcp(override_code: Option<u16>) -> Option<u16> {
    match override_code {
        Some(raw) if (1..=0xFF).contains(&raw) => Some(raw),
        _ => None,
    }
}

/// Builds a patch setting a Monitor's user-added generic VCP feature list,
/// sanitized (see [`sanitize_generic_vcp_features`]).
#[must_use]
pub fn build_monitor_generic_vcp_features_patch(
    config: &LumosConfig,
    monitor_id: &str,
    friendly_name: &str,
    features: &[GenericVcpFeatureConfig],
) -> Value {
    let mut entry = monitor_config_base(config, monitor_id, friendly_name);
    entry.generic_vcp_features = sanitize_generic_vcp_features(features);
    build_monitor_entry_patch(monitor_id, &entry)
}

/// Builds a patch setting (or clearing, with `None`) a Monitor's
/// brightness VCP override, sanitized (see [`sanitize_brightness_vcp`]).
#[must_use]
pub fn build_monitor_brightness_vcp_patch(
    config: &LumosConfig,
    monitor_id: &str,
    friendly_name: &str,
    brightness_vcp: Option<u16>,
) -> Value {
    let mut entry = monitor_config_base(config, monitor_id, friendly_name);
    entry.brightness_vcp = sanitize_brightness_vcp(brightness_vcp);
    build_monitor_entry_patch(monitor_id, &entry)
}

/// Builds a patch setting a Monitor's hardware-brightness range remap
/// (#68). The pair is clamped to `0..=100` and ordered (`low <= high`) so
/// the builder never emits a config the daemon validation would reject.
#[must_use]
pub fn build_monitor_hw_range_patch(
    config: &LumosConfig,
    monitor_id: &str,
    friendly_name: &str,
    range_low: u8,
    range_high: u8,
) -> Value {
    let mut entry = monitor_config_base(config, monitor_id, friendly_name);
    let low = range_low.min(100);
    let high = range_high.min(100);
    entry.hardware_brightness_range_low = low.min(high);
    entry.hardware_brightness_range_high = low.max(high);
    build_monitor_entry_patch(monitor_id, &entry)
}

/// Builds a patch setting a Monitor's hardware-brightness calibration
/// curve (#68). Points are sanitized (clamped, sorted, strictly monotonic,
/// at most 5); an empty result clears the curve back to the range remap.
#[must_use]
pub fn build_monitor_hw_curve_patch(
    config: &LumosConfig,
    monitor_id: &str,
    friendly_name: &str,
    curve: &[crate::mapping::CurvePoint],
) -> Value {
    let mut entry = monitor_config_base(config, monitor_id, friendly_name);
    entry.hardware_brightness_curve = crate::mapping::sanitize_curve_points(curve);
    build_monitor_entry_patch(monitor_id, &entry)
}

// ---------------------------------------------------------------------------
// Ambient Light Sensor intents (#87, FR-18)
// ---------------------------------------------------------------------------

/// Clamps a parsed lux endpoint to the finite-positive domain the daemon
/// `validate()` requires (`als_dark_lux` positive, `als_bright_lux` finite);
/// non-finite input falls back to the Monitor's current endpoint.
/// (Signature probe: fn probe(a: f32) -> f32)
fn als_lux_or(current: f32, parsed: f32, fallback: f32) -> f32 {
    if parsed.is_finite() && parsed > 0.0 {
        parsed
    } else if current.is_finite() && current > 0.0 {
        current
    } else {
        fallback
    }
}

/// Builds a patch setting the global `[als]` section fields. `None`
/// fields keep their current values; out-of-range smoothing/stale values
/// are clamped to the validated `1..=300` / `10..=3600` bounds so the
/// builder never emits a config the daemon validation would reject.
#[must_use]
pub fn build_als_config_patch(
    current: &AlsConfig,
    mode: Option<AlsMode>,
    smoothing_secs: Option<u32>,
    stale_secs: Option<u32>,
) -> Value {
    let mut next = current.clone();
    if let Some(mode) = mode {
        next.mode = mode;
    }
    if let Some(secs) = smoothing_secs {
        next.smoothing_secs = secs.clamp(MIN_SMOOTHING_SECS, MAX_SMOOTHING_SECS);
    }
    if let Some(secs) = stale_secs {
        next.stale_secs = secs.clamp(MIN_STALE_SECS, MAX_STALE_SECS);
    }
    json!({ "als": next })
}

/// Builds a patch toggling a Monitor's `als_enabled` opt-in flag (#87).
/// The flag only takes effect while `[als].mode` is `auto`, but it is
/// stored regardless so pre-configuring before enabling `auto` works.
#[must_use]
pub fn build_monitor_als_enabled_patch(
    config: &LumosConfig,
    monitor_id: &str,
    friendly_name: &str,
    enabled: bool,
) -> Value {
    let mut entry = monitor_config_base(config, monitor_id, friendly_name);
    entry.als_enabled = enabled;
    build_monitor_entry_patch(monitor_id, &entry)
}

/// Builds a patch setting a Monitor's ALS lux endpoints
/// (`als_dark_lux`/`als_bright_lux`) and brightness percent bounds
/// (`als_min_brightness_percent`/`als_max_brightness_percent`).
///
/// `None` arguments keep the current value. Clamps: lux endpoints must be
/// finite and positive with `bright` above `dark` (the builder nudges
/// `bright` above `dark` rather than emitting a rejected patch); percent
/// bounds are clamped to `0..=100` and ordered min first.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn build_monitor_als_endpoints_patch(
    config: &LumosConfig,
    monitor_id: &str,
    friendly_name: &str,
    dark_lux: Option<f32>,
    bright_lux: Option<f32>,
    min_percent: Option<u8>,
    max_percent: Option<u8>,
) -> Value {
    let mut entry = monitor_config_base(config, monitor_id, friendly_name);

    let dark = dark_lux.unwrap_or(entry.als_dark_lux);
    let bright = bright_lux.unwrap_or(entry.als_bright_lux);
    entry.als_dark_lux = als_lux_or(entry.als_dark_lux, dark, DEFAULT_ALS_DARK_LUX);
    entry.als_bright_lux = als_lux_or(entry.als_bright_lux, bright, DEFAULT_ALS_BRIGHT_LUX);
    if entry.als_bright_lux <= entry.als_dark_lux {
        // `validate()` requires bright above dark; nudge bright just above
        // dark instead of emitting a patch the daemon would reject. The
        // nudge scales with magnitude: `f32::EPSILON` alone is a no-op
        // at large lux values (ULP there exceeds it).
        entry.als_bright_lux =
            entry.als_dark_lux + entry.als_dark_lux.abs().max(1.0) * f32::EPSILON;
    }

    let min = min_percent.unwrap_or(entry.als_min_brightness_percent);
    let max = max_percent.unwrap_or(entry.als_max_brightness_percent);
    let (lo, hi) = (min.min(100), max.min(100));
    entry.als_min_brightness_percent = lo.min(hi);
    entry.als_max_brightness_percent = lo.max(hi);

    build_monitor_entry_patch(monitor_id, &entry)
}

// Smart-lighting intents (#92, FR-19)
// ---------------------------------------------------------------------------

/// Serializes one smart-lighting target for a merge patch. Secret fields
/// are `skip_serializing`, so neither a Hue token nor a webhook bearer
/// ever rides a patch built from config: the daemon restores them via
/// `preserve_secrets_and_capabilities` for surviving same-kind targets
/// (#90). A newly supplied webhook bearer is inserted explicitly.
fn smart_target_patch_value(
    target: &crate::smart_lighting::SmartTargetConfig,
    new_bearer_secret: Option<&str>,
) -> Value {
    let mut value = serde_json::to_value(target).unwrap_or(Value::Null);
    if let Some(secret) = new_bearer_secret.map(str::trim).filter(|s| !s.is_empty())
        && let Some(obj) = value.as_object_mut()
    {
        obj.insert("bearer_secret".to_owned(), json!(secret));
    }
    value
}

/// Builds a patch toggling the master `[smart_lighting] enabled` flag
/// (#92). Targets and timing ride along untouched via merge.
#[must_use]
pub fn build_smart_lighting_enabled_patch(enabled: bool) -> Value {
    json!({ "smart_lighting": { "enabled": enabled } })
}

/// Builds a patch setting `[smart_lighting]` timing fields (#92); `None`
/// keeps the current value and out-of-range values clamp to the
/// validated ranges so the builder never emits a rejected patch (the
/// daemon re-validates regardless).
#[must_use]
pub fn build_smart_lighting_timing_patch(
    send_interval_secs: Option<u64>,
    backoff_minutes: Option<u32>,
    poll_interval_secs: Option<u64>,
) -> Value {
    use crate::smart_lighting::{
        BACKOFF_MINUTES_RANGE, POLL_INTERVAL_SECS_RANGE, SEND_INTERVAL_SECS_RANGE,
    };
    let mut section = Map::new();
    if let Some(v) = send_interval_secs {
        section.insert(
            "send_interval_secs".to_owned(),
            json!(v.clamp(
                *SEND_INTERVAL_SECS_RANGE.start(),
                *SEND_INTERVAL_SECS_RANGE.end()
            )),
        );
    }
    if let Some(v) = backoff_minutes {
        section.insert(
            "backoff_minutes".to_owned(),
            json!(v.clamp(*BACKOFF_MINUTES_RANGE.start(), *BACKOFF_MINUTES_RANGE.end())),
        );
    }
    if let Some(v) = poll_interval_secs {
        section.insert(
            "poll_interval_secs".to_owned(),
            json!(v.clamp(
                *POLL_INTERVAL_SECS_RANGE.start(),
                *POLL_INTERVAL_SECS_RANGE.end()
            )),
        );
    }
    json!({ "smart_lighting": section })
}

/// Builds a patch upserting one smart-lighting target (#92): webhook and
/// WLED targets are created/edited here; Hue targets keep their paired
/// token daemon-side (pairing owns it) and their capability facts.
/// `new_bearer_secret` carries a freshly typed webhook secret; without
/// one the stored secret is preserved by the daemon patch path.
#[must_use]
pub fn build_smart_target_patch(
    target: &crate::smart_lighting::SmartTargetConfig,
    new_bearer_secret: Option<&str>,
) -> Value {
    json!({
        "smart_lighting": {
            "targets": { target.name(): smart_target_patch_value(target, new_bearer_secret) }
        }
    })
}

/// Builds a patch removing one smart-lighting target (#92): the merge
/// null deletes the key, so the daemon drops the target and its local
/// secret with it (Hue removal additionally goes through the
/// `remove_hue_bridge` RPC for bridge-side cleanup).
#[must_use]
pub fn build_smart_target_remove_patch(target_name: &str) -> Value {
    json!({ "smart_lighting": { "targets": { target_name: Value::Null } } })
}

/// Builds a patch toggling one target's `enabled` flag (#92), cloned
/// from current config so every other field survives. `None` when the
/// target does not exist.
#[must_use]
pub fn build_smart_target_enabled_patch(
    current: &crate::smart_lighting::SmartLightingConfig,
    target_name: &str,
    enabled: bool,
) -> Option<Value> {
    let mut target = current.targets.get(target_name)?.clone();
    match &mut target {
        crate::smart_lighting::SmartTargetConfig::Hue(t) => t.enabled = enabled,
        crate::smart_lighting::SmartTargetConfig::Wled(t) => t.enabled = enabled,
        crate::smart_lighting::SmartTargetConfig::Webhook(t) => t.enabled = enabled,
    }
    Some(build_smart_target_patch(&target, None))
}

/// Builds a patch replacing a Hue target's per-light inclusion list
/// (#92): the supplied lights (selection + per-light options) become the
/// target's `lights`; unlisted lights are never addressed. `None` when
/// the target is missing or not a Hue bridge.
#[must_use]
pub fn build_hue_light_selection_patch(
    current: &crate::smart_lighting::SmartLightingConfig,
    target_name: &str,
    lights: &[crate::smart_lighting::SmartLightConfig],
) -> Option<Value> {
    let mut target = current.targets.get(target_name)?.clone();
    let crate::smart_lighting::SmartTargetConfig::Hue(t) = &mut target else {
        return None;
    };
    t.lights = lights.to_vec();
    Some(build_smart_target_patch(&target, None))
}

/// Builds a patch replacing one light's options (enable / dusk-to-dawn /
/// recalibration) on a Hue or WLED target (#92). For Hue the light is
/// matched by id (unknown ids are appended as a new included light);
/// for WLED the single implicit device entry is replaced. `None` for
/// webhook targets (fire-only, no per-light options) or unknown targets.
#[must_use]
pub fn build_smart_light_options_patch(
    current: &crate::smart_lighting::SmartLightingConfig,
    target_name: &str,
    light: &crate::smart_lighting::SmartLightConfig,
) -> Option<Value> {
    let mut target = current.targets.get(target_name)?.clone();
    match &mut target {
        crate::smart_lighting::SmartTargetConfig::Hue(t) => {
            if let Some(existing) = t.lights.iter_mut().find(|l| l.id == light.id) {
                *existing = light.clone();
            } else {
                t.lights.push(light.clone());
            }
        }
        crate::smart_lighting::SmartTargetConfig::Wled(t) => {
            t.light = light.clone();
        }
        crate::smart_lighting::SmartTargetConfig::Webhook(_) => return None,
    }
    Some(build_smart_target_patch(&target, None))
}
// Preset Profile intents
// ---------------------------------------------------------------------------

/// Builds a JSON Merge Patch creating, updating, or atomically renaming a Preset Profile.
///
/// Renames null the prior key and repoint any matching `app_rules` entries in the same patch
/// so referential integrity remains satisfied atomically.
#[must_use]
pub fn build_save_profile_patch(
    config: &LumosConfig,
    original_name: Option<&str>,
    target_name: &str,
    profile: &ProfileConfig,
) -> Value {
    let mut profiles_patch = Map::new();
    let mut root = Map::new();

    if let Some(orig) = original_name {
        let orig_trimmed = orig.trim();
        if orig_trimmed != target_name {
            for k in config.profiles.keys() {
                if k.trim().eq_ignore_ascii_case(orig_trimmed) && k != target_name {
                    profiles_patch.insert(k.clone(), Value::Null);
                }
            }
            if !orig_trimmed.is_empty() && !profiles_patch.contains_key(orig_trimmed) {
                profiles_patch.insert(orig_trimmed.to_owned(), Value::Null);
            }

            let mut rules_changed = false;
            let updated_rules: Vec<AppRule> = config
                .app_rules
                .iter()
                .map(|rule| {
                    if rule.action == AppRuleAction::Profile
                        && rule
                            .profile_name
                            .as_deref()
                            .is_some_and(|p| p.trim().eq_ignore_ascii_case(orig_trimmed))
                    {
                        rules_changed = true;
                        AppRule {
                            process_name: rule.process_name.clone(),
                            action: AppRuleAction::Profile,
                            profile_name: Some(target_name.to_owned()),
                        }
                    } else {
                        rule.clone()
                    }
                })
                .collect();
            if rules_changed {
                root.insert(
                    "app_rules".to_owned(),
                    serde_json::to_value(updated_rules).unwrap_or(Value::Null),
                );
            }
        }
    }

    if let Some(canon) = canonical_builtin_profile_name(target_name) {
        for k in config.profiles.keys() {
            if canonical_builtin_profile_name(k) == Some(canon) && k != target_name {
                profiles_patch.insert(k.clone(), Value::Null);
            }
        }
    } else {
        for k in config.profiles.keys() {
            if k.trim().eq_ignore_ascii_case(target_name) && k != target_name {
                profiles_patch.insert(k.clone(), Value::Null);
            }
        }
    }

    let prof_val = serde_json::to_value(profile).unwrap_or_else(|_| json!({}));
    profiles_patch.insert(target_name.to_owned(), prof_val);
    root.insert("profiles".to_owned(), Value::Object(profiles_patch));
    Value::Object(root)
}

/// Builds a JSON Merge Patch deleting custom profile `name`, blocking if built-in or still referenced by any `AppRule`.
pub fn build_delete_profile_patch(config: &LumosConfig, name: &str) -> Result<Value, String> {
    let trimmed = name.trim();
    if canonical_builtin_profile_name(trimmed).is_some() {
        return Err("Built-in presets cannot be deleted; use Restore default instead.".to_owned());
    }
    let refs = config.referencing_apps_for_profile(trimmed);
    if !refs.is_empty() {
        return Err(format!(
            "Cannot delete '{trimmed}': referenced by App Rule(s) for {}. Reassign or remove those rules first.",
            refs.join(", ")
        ));
    }

    let mut profiles_patch = Map::new();
    for k in config.profiles.keys() {
        if k.trim().eq_ignore_ascii_case(trimmed) {
            profiles_patch.insert(k.clone(), Value::Null);
        }
    }
    if profiles_patch.is_empty() && !trimmed.is_empty() {
        profiles_patch.insert(trimmed.to_owned(), Value::Null);
    }

    Ok(json!({ "profiles": profiles_patch }))
}

/// Builds a JSON Merge Patch setting a Preset Profile's `pinned_to_tray` flag.
///
/// Returns `None` when `name` is blank or unknown, or the stored/resolved
/// profile is already in the desired state. A stored entry patches only the
/// flag (the merge preserves its other fields); a built-in preset without a
/// stored entry materializes its full resolved profile so the merged entry
/// has every required field.
#[must_use]
pub fn build_profile_pinned_to_tray_patch(
    config: &LumosConfig,
    name: &str,
    pinned: bool,
) -> Option<Value> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some((key, profile)) = config
        .profiles
        .iter()
        .find(|(k, _)| k.trim().eq_ignore_ascii_case(trimmed))
    {
        if profile.pinned_to_tray == pinned {
            return None;
        }
        return Some(json!({
            "profiles": {
                key: { "pinned_to_tray": pinned }
            }
        }));
    }
    let mut profile = config.resolve_profile(trimmed)?;
    if profile.pinned_to_tray == pinned {
        return None;
    }
    profile.pinned_to_tray = pinned;
    let canon = canonical_builtin_profile_name(trimmed)?;
    Some(json!({
        "profiles": {
            canon: serde_json::to_value(profile).ok()?
        }
    }))
}

/// Builds a JSON Merge Patch restoring one built-in preset to its canonical default (or `None` if already default).
#[must_use]
pub fn build_restore_builtin_profile_patch(
    config: &LumosConfig,
    builtin_name: &str,
) -> Option<Value> {
    let canon = canonical_builtin_profile_name(builtin_name)?;
    if !config.is_builtin_profile_overridden(canon) {
        return None;
    }
    let mut profiles_patch = Map::new();
    for k in config.profiles.keys() {
        if canonical_builtin_profile_name(k) == Some(canon) {
            profiles_patch.insert(k.clone(), Value::Null);
        }
    }
    if profiles_patch.is_empty() {
        None
    } else {
        Some(json!({ "profiles": profiles_patch }))
    }
}

/// Builds a JSON Merge Patch restoring all overridden built-in presets while leaving custom profiles intact.
#[must_use]
pub fn build_restore_all_builtins_patch(config: &LumosConfig) -> Option<Value> {
    let mut profiles_patch = Map::new();
    for k in config.profiles.keys() {
        if let Some(canon) = canonical_builtin_profile_name(k)
            && config.is_builtin_profile_overridden(canon)
        {
            profiles_patch.insert(k.clone(), Value::Null);
        }
    }
    if profiles_patch.is_empty() {
        None
    } else {
        Some(json!({ "profiles": profiles_patch }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProfileConfig;

    fn profile(kelvin: u32) -> ProfileConfig {
        ProfileConfig {
            kelvin,
            software_brightness: 80,
            hardware_brightness: None,
            tint_rgb: None,
            hardware_rgb_gain: None,
            pinned_to_tray: false,
        }
    }

    #[test]
    fn dashboard_bounds_patch_sets_sanitizes_and_clears() {
        use crate::config::DashboardWindowBounds;

        let saved = DashboardWindowBounds {
            x: 120,
            y: -30,
            width: 1100,
            height: 700,
        };
        let patch = build_dashboard_bounds_patch(Some(saved));
        assert_eq!(
            patch["general"]["dashboard_bounds"],
            json!({"x": 120, "y": -30, "width": 1100, "height": 700})
        );

        // The builder never emits a config the daemon validation would
        // reject: dimensions floor at the Dashboard minimum size and the
        // origin clamps to the supported coordinate range.
        let clamped = build_dashboard_bounds_patch(Some(DashboardWindowBounds {
            x: 999_999,
            y: 0,
            width: 10,
            height: 0,
        }));
        assert_eq!(
            clamped["general"]["dashboard_bounds"],
            json!({"x": 32_768, "y": 0, "width": 720, "height": 480})
        );

        // Reset (#80): `None` clears the saved position via merge-patch null,
        // so the next Dashboard open centres.
        assert_eq!(
            build_dashboard_bounds_patch(None)["general"]["dashboard_bounds"],
            Value::Null
        );
    }

    #[test]
    fn tray_wheel_invert_patch_sets_general_field() {
        assert_eq!(
            build_tray_wheel_invert_patch(true)["general"]["tray_wheel_invert"],
            true
        );
        assert_eq!(
            build_tray_wheel_invert_patch(false)["general"]["tray_wheel_invert"],
            false
        );
    }

    #[test]
    fn grayscale_patch_sets_general_field_and_config_defaults_off() {
        assert_eq!(
            build_grayscale_patch(true)["general"]["grayscale_enabled"],
            true
        );
        assert_eq!(
            build_grayscale_patch(false)["general"]["grayscale_enabled"],
            false
        );
        // Additive field: defaults off, and payloads predating the field
        // deserialize with grayscale off (schema stays 1).
        assert!(!LumosConfig::default().general.grayscale_enabled);
        let legacy: LumosConfig =
            serde_json::from_value(serde_json::json!({ "general": {} })).expect("legacy payload");
        assert!(!legacy.general.grayscale_enabled);
        assert_eq!(legacy.schema_version, crate::config::CURRENT_SCHEMA_VERSION);
    }

    #[test]
    fn osd_style_patch_sets_general_field() {
        use crate::config::OsdStyle;
        assert_eq!(
            build_osd_style_patch(OsdStyle::Slider)["general"]["osd_style"],
            "slider"
        );
        assert_eq!(
            build_osd_style_patch(OsdStyle::Toast)["general"]["osd_style"],
            "toast"
        );
    }

    #[test]
    fn idle_dim_and_disable_in_rdp_patches_set_fields() {
        assert_eq!(
            build_idle_dim_enabled_patch(true)["automation"]["idle_dim_enabled"],
            true
        );
        assert_eq!(
            build_idle_dim_enabled_patch(false)["automation"]["idle_dim_enabled"],
            false
        );
        assert_eq!(
            build_disable_in_rdp_patch(false)["general"]["disable_in_rdp"],
            false
        );
        assert_eq!(
            build_disable_in_rdp_patch(true)["general"]["disable_in_rdp"],
            true
        );
    }

    #[test]
    fn turn_off_displays_signal_patch_sets_general_field() {
        use crate::config::TurnOffDisplaysSignal;
        assert_eq!(
            build_turn_off_displays_signal_patch(TurnOffDisplaysSignal::Ddc)["general"]["turn_off_displays_signal"],
            "ddc"
        );
        assert_eq!(
            build_turn_off_displays_signal_patch(TurnOffDisplaysSignal::Software)["general"]["turn_off_displays_signal"],
            "software"
        );
    }

    #[test]
    fn coupling_and_dim_on_pause_patches_set_schedule_and_general_fields() {
        assert_eq!(
            build_couple_warmth_to_backlight_patch(true),
            json!({ "schedule": { "couple_warmth_to_backlight": true } })
        );
        assert_eq!(
            build_couple_warmth_to_backlight_patch(false),
            json!({ "schedule": { "couple_warmth_to_backlight": false } })
        );
        assert_eq!(
            build_dim_on_pause_patch(true),
            json!({ "general": { "dim_on_pause": true } })
        );
        assert_eq!(
            build_dim_on_pause_patch(false),
            json!({ "general": { "dim_on_pause": false } })
        );
    }

    #[test]
    fn save_profile_rename_nulls_old_key_and_repoints_rules() {
        let mut cfg = LumosConfig::default();
        cfg.profiles.insert("warm".to_owned(), profile(2900));
        cfg.profiles.insert("focus_warm".to_owned(), profile(3400));
        cfg.app_rules.push(AppRule {
            process_name: "code.exe".to_owned(),
            action: AppRuleAction::Profile,
            profile_name: Some("focus_warm".to_owned()),
        });

        let patch = build_save_profile_patch(&cfg, Some("focus_warm"), "deep_work", &profile(3600));
        assert_eq!(patch["profiles"]["focus_warm"], Value::Null);
        assert_eq!(patch["profiles"]["deep_work"]["kelvin"], 3600);
        assert_eq!(patch["app_rules"][0]["profile_name"], "deep_work");
    }

    #[test]
    fn delete_profile_blocks_builtin_and_referenced() {
        let mut cfg = LumosConfig::default();
        cfg.profiles.insert("focus_warm".to_owned(), profile(3400));
        cfg.app_rules.push(AppRule {
            process_name: "code.exe".to_owned(),
            action: AppRuleAction::Profile,
            profile_name: Some("focus_warm".to_owned()),
        });

        assert!(build_delete_profile_patch(&cfg, "warm").is_err());
        assert!(build_delete_profile_patch(&cfg, "focus_warm").is_err());
        cfg.app_rules.clear();
        let patch = build_delete_profile_patch(&cfg, "focus_warm").expect("deletable");
        assert_eq!(patch["profiles"]["focus_warm"], Value::Null);
    }

    #[test]
    fn restore_builtin_patch_nulls_override_only_when_overridden() {
        let mut cfg = LumosConfig::default();
        assert_eq!(build_restore_builtin_profile_patch(&cfg, "warm"), None);
        cfg.profiles.insert("warm".to_owned(), profile(2900));
        let patch = build_restore_builtin_profile_patch(&cfg, "warm").expect("overridden");
        assert_eq!(patch["profiles"]["warm"], Value::Null);
    }

    #[test]
    fn monitor_offset_patches_clamp_and_preserve_entry() {
        let mut cfg = LumosConfig::default();
        cfg.monitors.insert(
            "M1".to_owned(),
            MonitorConfig {
                friendly_name: "Primary".to_owned(),
                sync_with_master: false,
                kelvin_offset: 0,
                brightness_offset: 0,
                backend_override: BackendOverride::Auto,
                custom_tint: CustomTintConfig::default(),
                hardware_rgb_gain: crate::color_backend::RgbGainPercent::NEUTRAL,
                ..MonitorConfig::default()
            },
        );

        let patch = build_monitor_kelvin_offset_patch(&cfg, "M1", "Primary", 99_999);
        let entry = &patch["monitors"]["M1"];
        assert_eq!(entry["sync_with_master"], false);
        assert!(entry["kelvin_offset"].as_i64().expect("offset") > 0);

        let tint_patch = build_monitor_custom_tint_patch(
            &cfg,
            "M1",
            "Primary",
            CustomTintConfig {
                enabled: true,
                r: 2.0,
                g: f32::NAN,
                b: -1.0,
            },
        );
        assert_eq!(tint_patch["monitors"]["M1"]["custom_tint"]["r"], 1.0);
        assert_eq!(tint_patch["monitors"]["M1"]["custom_tint"]["g"], 1.0);
        assert_eq!(tint_patch["monitors"]["M1"]["custom_tint"]["b"], 0.0);
    }

    #[test]
    fn monitor_contrast_patch_clamps_preserves_entry_and_seeds_first_edit() {
        let mut cfg = LumosConfig::default();
        cfg.monitors.insert(
            "M1".to_owned(),
            MonitorConfig {
                friendly_name: "Primary".to_owned(),
                sync_with_master: false,
                hardware_contrast_percent: Some(80),
                ..MonitorConfig::default()
            },
        );

        let patch = build_monitor_contrast_patch(&cfg, "M1", "Primary", Some(150));
        assert_eq!(patch["monitors"]["M1"]["hardware_contrast_percent"], 100);
        assert_eq!(patch["monitors"]["M1"]["sync_with_master"], false);

        let clear = build_monitor_contrast_patch(&cfg, "M1", "Primary", None);
        assert_eq!(
            clear["monitors"]["M1"]["hardware_contrast_percent"],
            Value::Null
        );

        // First-edit seeding: saved wins, then live read, else 50.
        assert_eq!(seeded_contrast_percent(Some(80), Some(33)), 80);
        assert_eq!(seeded_contrast_percent(None, Some(33)), 33);
        assert_eq!(seeded_contrast_percent(None, None), 50);
        assert_eq!(seeded_contrast_percent(Some(250), None), 100);
    }

    #[test]
    fn monitor_identity_patches_trim_rename_and_preserve_entry() {
        let mut cfg = LumosConfig::default();
        cfg.monitors.insert(
            "M1".to_owned(),
            MonitorConfig {
                friendly_name: "Primary".to_owned(),
                sync_with_master: false,
                ..MonitorConfig::default()
            },
        );

        let rename = build_monitor_display_name_patch(&cfg, "M1", "Primary", "  Desk Left  ");
        assert_eq!(rename["monitors"]["M1"]["display_name"], "Desk Left");
        assert_eq!(rename["monitors"]["M1"]["sync_with_master"], false);

        let hidden = build_monitor_hidden_patch(&cfg, "M1", "Primary", true);
        assert_eq!(hidden["monitors"]["M1"]["hidden"], true);
        assert_eq!(hidden["monitors"]["M1"]["sync_with_master"], false);

        let skip = build_monitor_skip_auto_apply_patch(&cfg, "M1", "Primary", true);
        assert_eq!(skip["monitors"]["M1"]["skip_auto_apply"], true);
        assert_eq!(skip["monitors"]["M1"]["excluded"], false);

        let excluded = build_monitor_excluded_patch(&cfg, "M1", "Primary", true);
        assert_eq!(excluded["monitors"]["M1"]["excluded"], true);
        assert_eq!(excluded["monitors"]["M1"]["skip_auto_apply"], false);
        assert_eq!(excluded["monitors"]["M1"]["sync_with_master"], false);

        let block = build_monitor_block_ddcci_patch(&cfg, "M1", "Primary", true);
        assert_eq!(block["monitors"]["M1"]["block_ddcci"], true);
    }

    #[test]
    fn generic_vcp_and_brightness_vcp_intents_sanitize_and_preserve_entry() {
        let mut cfg = LumosConfig::default();
        cfg.monitors.insert(
            "M1".to_owned(),
            MonitorConfig {
                friendly_name: "Primary".to_owned(),
                sync_with_master: false,
                ..MonitorConfig::default()
            },
        );

        let features = vec![
            GenericVcpFeatureConfig {
                code: 0x62,
                label: "  Volume\t".to_owned(),
            },
            GenericVcpFeatureConfig {
                code: 0x10,
                label: "denylisted".to_owned(),
            },
            GenericVcpFeatureConfig {
                code: 0x62,
                label: "duplicate".to_owned(),
            },
            GenericVcpFeatureConfig {
                code: 0x20,
                label: "x".repeat(80),
            },
        ];
        let patch = build_monitor_generic_vcp_features_patch(&cfg, "M1", "Primary", &features);
        let saved: Vec<GenericVcpFeatureConfig> =
            serde_json::from_value(patch["monitors"]["M1"]["generic_vcp_features"].clone())
                .expect("patch features deserialize");
        assert_eq!(saved.len(), 2);
        assert_eq!(saved[0].code, 0x62);
        assert_eq!(saved[0].label, "Volume");
        assert_eq!(saved[1].code, 0x20);
        assert_eq!(saved[1].label.chars().count(), 64);
        assert_eq!(patch["monitors"]["M1"]["sync_with_master"], false);

        let remap = build_monitor_brightness_vcp_patch(&cfg, "M1", "Primary", Some(0x12));
        assert_eq!(remap["monitors"]["M1"]["brightness_vcp"], 0x12);
        let cleared = build_monitor_brightness_vcp_patch(&cfg, "M1", "Primary", Some(0x100));
        assert_eq!(cleared["monitors"]["M1"]["brightness_vcp"], Value::Null);
        assert_eq!(sanitize_brightness_vcp(Some(0)), None);
        assert_eq!(sanitize_brightness_vcp(Some(0xFF)), Some(0xFF));
    }

    #[test]
    fn monitor_hw_mapping_patches_normalize_and_preserve_entry() {
        use crate::mapping::CurvePoint;

        let mut cfg = LumosConfig::default();
        cfg.monitors.insert(
            "M1".to_owned(),
            MonitorConfig {
                friendly_name: "Primary".to_owned(),
                sync_with_master: false,
                ..MonitorConfig::default()
            },
        );

        // Inverted/clamped range input normalizes to an ordered pair.
        let range = build_monitor_hw_range_patch(&cfg, "M1", "Primary", 90, 10);
        let entry = &range["monitors"]["M1"];
        assert_eq!(entry["hardware_brightness_range_low"], 10);
        assert_eq!(entry["hardware_brightness_range_high"], 90);
        assert_eq!(entry["sync_with_master"], false);

        // Curve patches sanitize: non-monotonic points drop out.
        let curve_patch = build_monitor_hw_curve_patch(
            &cfg,
            "M1",
            "Primary",
            &[
                CurvePoint::new(0, 0),
                CurvePoint::new(50, 90),
                CurvePoint::new(100, 40),
            ],
        );
        let curve_entry = &curve_patch["monitors"]["M1"];
        assert_eq!(
            curve_entry["hardware_brightness_curve"]
                .as_array()
                .map(Vec::len),
            Some(2)
        );
        assert_eq!(curve_entry["hardware_brightness_curve"][1]["input"], 50);
        assert_eq!(curve_entry["sync_with_master"], false);
    }

    #[test]
    fn eeprom_patches_enforce_floors() {
        assert_eq!(
            build_ddcci_eeprom_delta_patch(1)["ddcci"]["eeprom_min_delta_percent"],
            2
        );
        assert_eq!(
            build_ddcci_eeprom_interval_patch(15)["ddcci"]["eeprom_min_interval_secs"],
            60
        );
    }

    #[test]
    fn app_rule_upsert_and_remove() {
        let rules = vec![AppRule {
            process_name: "code.exe".to_owned(),
            action: AppRuleAction::Profile,
            profile_name: Some("reading".to_owned()),
        }];
        let updated =
            upsert_app_rule(&rules, "Code", AppRuleAction::Profile, None).expect("upsert");
        assert_eq!(updated[0].profile_name.as_deref(), Some("reading"));

        let removed = remove_app_rule(&updated, "CODE.EXE");
        assert!(removed.is_empty());
    }

    #[test]
    fn reset_all_patch_replaces_entire_config_with_defaults() {
        // RFC 7396 merge, written from the spec (null removes a key, objects
        // recurse, everything else replaces) so the builder is checked against
        // independent semantics rather than daemon internals.
        fn merge(target: &mut Value, patch: &Value) {
            match (target, patch) {
                (Value::Object(t), Value::Object(p)) => {
                    for (k, v) in p {
                        if v.is_null() {
                            t.remove(k);
                        } else if let Some(existing) = t.get_mut(k)
                            && existing.is_object()
                            && v.is_object()
                        {
                            merge(existing, v);
                        } else {
                            t.insert(k.clone(), v.clone());
                        }
                    }
                }
                (slot, p) => *slot = p.clone(),
            }
        }

        let mut cfg = LumosConfig::default();
        cfg.general.autostart = false;
        cfg.schedule.night_kelvin = 2700;
        cfg.schedule.latitude = Some(14.2783);
        cfg.schedule.longitude = Some(121.4150);
        cfg.hotkeys.toggle_pause = "Ctrl+Shift+F9".to_owned();
        cfg.profiles.insert("custom".to_owned(), profile(3600));
        cfg.profiles.insert("darkroom".to_owned(), profile(2900));
        cfg.monitors.insert(
            "M1".to_owned(),
            MonitorConfig {
                friendly_name: "Primary".to_owned(),
                sync_with_master: false,
                ..MonitorConfig::default()
            },
        );
        cfg.app_rules.push(AppRule {
            process_name: "Code.exe".to_owned(),
            action: AppRuleAction::Profile,
            profile_name: Some("custom".to_owned()),
        });

        let patch = build_reset_all_patch(&cfg);
        assert_eq!(patch["monitors"]["M1"], Value::Null);
        assert_eq!(patch["profiles"]["custom"], Value::Null);
        assert_eq!(patch["schedule"]["latitude"], Value::Null);

        let mut merged = serde_json::to_value(&cfg).expect("serialize current");
        merge(&mut merged, &patch);
        let reset: LumosConfig = serde_json::from_value(merged).expect("reset config");
        assert_eq!(reset, LumosConfig::default());
    }

    #[test]
    fn pinned_to_tray_patch_materializes_builtins_and_patches_existing_entries() {
        let mut cfg = LumosConfig::default();
        cfg.profiles.insert("Focus".to_owned(), profile(3400));

        // Existing custom profile: partial merge patch under the stored key.
        let patch =
            build_profile_pinned_to_tray_patch(&cfg, "focus", true).expect("custom pin patch");
        assert_eq!(patch["profiles"]["Focus"]["pinned_to_tray"], true);
        assert!(patch["profiles"]["Focus"].get("kelvin").is_none());

        // Built-in preset with no stored entry: full resolved entry is materialized
        // so the merge patch has the required fields.
        let patch =
            build_profile_pinned_to_tray_patch(&cfg, "warm", true).expect("builtin pin patch");
        assert_eq!(patch["profiles"]["warm"]["pinned_to_tray"], true);
        assert_eq!(patch["profiles"]["warm"]["kelvin"], 3200);

        // Unknown, blank, and already-desired toggles are no-ops.
        assert_eq!(build_profile_pinned_to_tray_patch(&cfg, "nope", true), None);
        assert_eq!(build_profile_pinned_to_tray_patch(&cfg, "  ", true), None);
        assert_eq!(
            build_profile_pinned_to_tray_patch(&cfg, "warm", false),
            None
        );
        assert_eq!(
            build_profile_pinned_to_tray_patch(&cfg, "focus", false),
            None
        );

        // Unpinning an existing pinned entry patches `false`.
        cfg.profiles
            .get_mut("Focus")
            .expect("focus entry")
            .pinned_to_tray = true;
        let patch = build_profile_pinned_to_tray_patch(&cfg, "FOCUS", false).expect("unpin patch");
        assert_eq!(patch["profiles"]["Focus"]["pinned_to_tray"], false);
    }

    #[test]
    fn bedtime_patch_sets_and_clears_fields() {
        let patch = build_bedtime_patch(Some("07:00"), 7.5, Some(2400));
        assert_eq!(patch["schedule"]["wake_time"], "07:00");
        assert_eq!(patch["schedule"]["sleep_hours"], 7.5);
        assert_eq!(patch["schedule"]["bedtime_kelvin"], 2400);

        // Clearing: null wake removes the key under JSON Merge Patch
        // (bedtime off, evaluation back to parity); null bedtime kelvin
        // restores the night-400 resolution; sleep hours clamp to range.
        let cleared = build_bedtime_patch(None, 99.0, None);
        assert_eq!(cleared["schedule"]["wake_time"], Value::Null);
        assert_eq!(cleared["schedule"]["sleep_hours"], 16.0);
        assert_eq!(cleared["schedule"]["bedtime_kelvin"], Value::Null);
    }

    #[test]
    fn schedule_preset_patches_and_bundles_match_spec() {
        use crate::config::{ScheduleConfig, ScheduleMode};

        // Classic (#57): exactly mode Solar + day 6500K / night 3400K —
        // no brightness, transition, or seconds changes.
        let classic = build_schedule_preset_patch(SchedulePreset::Classic);
        assert_eq!(classic["schedule"]["mode"], "solar");
        assert_eq!(classic["schedule"]["day_kelvin"], 6500);
        assert_eq!(classic["schedule"]["night_kelvin"], 3400);
        assert!(classic["schedule"].get("day_brightness").is_none());
        assert!(classic["schedule"].get("night_brightness").is_none());
        assert!(classic["schedule"].get("transition_minutes").is_none());
        assert!(classic["schedule"].get("transition_seconds").is_none());

        // Working-late (#57): Static mode holding the 6500K / 80 day levels;
        // night levels and transition are untouched (no solar timing).
        let working_late = build_schedule_preset_patch(SchedulePreset::WorkingLate);
        assert_eq!(working_late["schedule"]["mode"], "static");
        assert_eq!(working_late["schedule"]["day_kelvin"], 6500);
        assert_eq!(working_late["schedule"]["day_brightness"], 80);
        assert!(working_late["schedule"].get("night_kelvin").is_none());
        assert!(working_late["schedule"].get("transition_minutes").is_none());

        // Applying a bundle mutates only its named fields...
        let mut schedule = ScheduleConfig {
            mode: ScheduleMode::Manual,
            transition_minutes: 90,
            transition_seconds: Some(20),
            day_kelvin: 5000,
            night_kelvin: 2500,
            day_brightness: 70,
            night_brightness: 20,
            ..ScheduleConfig::default()
        };
        SchedulePreset::WorkingLate.apply_to(&mut schedule);
        assert_eq!(schedule.mode, ScheduleMode::Static);
        assert_eq!(schedule.day_kelvin, 6500);
        assert_eq!(schedule.day_brightness, 80);
        assert_eq!(schedule.night_kelvin, 2500);
        assert_eq!(schedule.night_brightness, 20);
        assert_eq!(schedule.transition_minutes, 90);

        // ...and Classic flips back to Solar at 6500/3400 while leaving
        // brightness, transition minutes, and any transition_seconds
        // override exactly as Working-late left them.
        SchedulePreset::Classic.apply_to(&mut schedule);
        assert_eq!(schedule.mode, ScheduleMode::Solar);
        assert_eq!(schedule.day_kelvin, 6500);
        assert_eq!(schedule.night_kelvin, 3400);
        assert_eq!(schedule.day_brightness, 80);
        assert_eq!(schedule.night_brightness, 20);
        assert_eq!(schedule.transition_minutes, 90);
        assert_eq!(schedule.transition_seconds, Some(20));
        assert_eq!(schedule.resolved_transition_seconds(), 20);
    }

    #[test]
    fn schedule_and_hotkey_patches_have_expected_shape() {
        assert_eq!(
            build_schedule_level_patch(ScheduleLevelField::NightKelvin, 3200)["schedule"]["night_kelvin"],
            3200
        );
        assert_eq!(
            build_transition_minutes_patch(999)["schedule"]["transition_minutes"],
            MAX_TRANSITION_MINUTES
        );
        assert_eq!(
            build_transition_minutes_patch(45)["schedule"]["transition_seconds"],
            Value::Null
        );
        assert_eq!(
            build_transition_seconds_patch(20)["schedule"]["transition_seconds"],
            20
        );
        assert_eq!(
            build_transition_offset_patch(2.0)["schedule"]["transition_offset"],
            1.0
        );
        assert_eq!(
            build_transition_offset_patch(f64::NAN)["schedule"]["transition_offset"],
            0.5
        );
        assert_eq!(
            build_minute_offset_patch(-999)["schedule"]["minute_offset"],
            -MAX_MINUTE_OFFSET
        );
        assert_eq!(
            build_hotkey_patch("toggle_pause", "Ctrl+Alt+P")["hotkeys"]["toggle_pause"],
            "Ctrl+Alt+P"
        );
        assert_eq!(
            build_hotkey_patch("toggle_window", "Ctrl+Alt+Space")["hotkeys"]["toggle_window"],
            "Ctrl+Alt+Space"
        );
        assert_eq!(
            build_hotkey_activate_profile_name_patch(" reading ")["hotkeys"]["activate_profile_name"],
            "reading"
        );
    }

    #[test]
    fn als_config_patch_clamps_ranges_and_keeps_untouched_fields() {
        let current = AlsConfig {
            mode: AlsMode::Display,
            smoothing_secs: 20,
            stale_secs: 200,
        };

        // No-op intent keeps every field.
        let patch = build_als_config_patch(&current, None, None, None);
        assert_eq!(patch["als"]["mode"], "display");
        assert_eq!(patch["als"]["smoothing_secs"], 20);
        assert_eq!(patch["als"]["stale_secs"], 200);

        // Mode only; the rest stay.
        let patch = build_als_config_patch(&current, Some(AlsMode::Auto), None, None);
        assert_eq!(patch["als"]["mode"], "auto");
        assert_eq!(patch["als"]["smoothing_secs"], 20);

        // Out-of-range values clamp to the validated daemon bounds.
        let patch = build_als_config_patch(&current, None, Some(0), Some(99_999));
        assert_eq!(patch["als"]["smoothing_secs"], MIN_SMOOTHING_SECS);
        assert_eq!(patch["als"]["stale_secs"], MAX_STALE_SECS);
        let patch = build_als_config_patch(&current, None, Some(9_999), Some(0));
        assert_eq!(patch["als"]["smoothing_secs"], MAX_SMOOTHING_SECS);
        assert_eq!(patch["als"]["stale_secs"], MIN_STALE_SECS);

        // In-range values pass through untouched.
        let patch = build_als_config_patch(&current, None, Some(45), Some(300));
        assert_eq!(patch["als"]["smoothing_secs"], 45);
        assert_eq!(patch["als"]["stale_secs"], 300);
    }

    #[test]
    fn als_monitor_patches_preserve_existing_fields_and_order_endpoints() {
        let mut cfg = LumosConfig::default();
        cfg.monitors.insert(
            "M1".to_owned(),
            MonitorConfig {
                friendly_name: "Primary".to_owned(),
                kelvin_offset: 123,
                als_enabled: true,
                als_dark_lux: 5.0,
                als_bright_lux: 500.0,
                als_min_brightness_percent: 20,
                als_max_brightness_percent: 90,
                ..MonitorConfig::default()
            },
        );

        // Enabled toggle preserves the whole saved entry (incl. ALS
        // endpoints and unrelated fields).
        let patch = build_monitor_als_enabled_patch(&cfg, "M1", "Primary", false);
        assert_eq!(patch["monitors"]["M1"]["als_enabled"], false);
        assert_eq!(patch["monitors"]["M1"]["als_dark_lux"], 5.0);
        assert_eq!(patch["monitors"]["M1"]["als_bright_lux"], 500.0);
        assert_eq!(patch["monitors"]["M1"]["als_min_brightness_percent"], 20);
        assert_eq!(patch["monitors"]["M1"]["als_max_brightness_percent"], 90);
        assert_eq!(patch["monitors"]["M1"]["kelvin_offset"], 123);

        // Endpoint patch with only dark_lux set keeps the rest, and the
        // builder nudges bright above dark rather than emitting an
        // invalid pair.
        let patch =
            build_monitor_als_endpoints_patch(&cfg, "M1", "Primary", Some(600.0), None, None, None);
        assert_eq!(patch["monitors"]["M1"]["als_dark_lux"], 600.0);
        assert!(patch["monitors"]["M1"]["als_bright_lux"].as_f64().unwrap() > 600.0);
        assert_eq!(patch["monitors"]["M1"]["als_min_brightness_percent"], 20);
        assert_eq!(patch["monitors"]["M1"]["als_enabled"], true);

        // Percent bounds clamp to 0..=100 and order min first.
        let patch = build_monitor_als_endpoints_patch(
            &cfg,
            "M1",
            "Primary",
            None,
            None,
            Some(80),
            Some(120),
        );
        assert_eq!(patch["monitors"]["M1"]["als_min_brightness_percent"], 80);
        assert_eq!(patch["monitors"]["M1"]["als_max_brightness_percent"], 100);
        let patch = build_monitor_als_endpoints_patch(
            &cfg,
            "M1",
            "Primary",
            None,
            None,
            Some(95),
            Some(10),
        );
        assert_eq!(patch["monitors"]["M1"]["als_min_brightness_percent"], 10);
        assert_eq!(patch["monitors"]["M1"]["als_max_brightness_percent"], 95);

        // A fresh monitor entry seeds defaults rather than zeros.
        let patch =
            build_monitor_als_endpoints_patch(&cfg, "NEW", "New Panel", None, None, None, None);
        assert_eq!(patch["monitors"]["NEW"]["friendly_name"], "New Panel");
        assert_eq!(patch["monitors"]["NEW"]["als_dark_lux"], 10.0);
        assert_eq!(patch["monitors"]["NEW"]["als_bright_lux"], 1000.0);
        assert_eq!(patch["monitors"]["NEW"]["als_min_brightness_percent"], 10);
        assert_eq!(patch["monitors"]["NEW"]["als_max_brightness_percent"], 100);

        // Non-finite / non-positive lux input falls back to the entry.
        let patch = build_monitor_als_endpoints_patch(
            &cfg,
            "M1",
            "Primary",
            Some(f32::NAN),
            Some(-1.0),
            None,
            None,
        );
        assert_eq!(patch["monitors"]["M1"]["als_dark_lux"], 5.0);
        assert_eq!(patch["monitors"]["M1"]["als_bright_lux"], 500.0);
    }

    fn smart_cfg_with_targets() -> crate::smart_lighting::SmartLightingConfig {
        use crate::smart_lighting::{
            HueTargetConfig, SmartLightConfig, SmartLightingConfig, SmartRecalibration,
            SmartTargetConfig, WebhookTargetConfig, WledTargetConfig,
        };
        let mut cfg = SmartLightingConfig::default();
        cfg.targets.insert(
            "bridge".to_owned(),
            SmartTargetConfig::Hue(HueTargetConfig {
                name: "bridge".to_owned(),
                host: "192.168.1.10".to_owned(),
                api_user_token: "hue-token-secret".to_owned(),
                lights: vec![SmartLightConfig {
                    id: "1".to_owned(),
                    enabled: true,
                    dusk_to_dawn: true,
                    recalibration: SmartRecalibration {
                        min_percent: 20,
                        max_percent: 90,
                    },
                }],
                enabled: true,
                capabilities: Default::default(),
            }),
        );
        cfg.targets.insert(
            "ha".to_owned(),
            SmartTargetConfig::Webhook(WebhookTargetConfig {
                name: "ha".to_owned(),
                url: "http://192.168.1.20/hook".to_owned(),
                bearer_secret: "bearer-secret".to_owned(),
                dusk_to_dawn: false,
                recalibration: SmartRecalibration::default(),
                enabled: true,
            }),
        );
        cfg.targets.insert(
            "strip".to_owned(),
            SmartTargetConfig::Wled(WledTargetConfig {
                name: "strip".to_owned(),
                host: "192.168.1.30".to_owned(),
                light: SmartLightConfig::default(),
                enabled: false,
            }),
        );
        cfg
    }

    #[test]
    fn smart_lighting_master_and_timing_patches_clamp_to_validated_ranges() {
        assert_eq!(
            build_smart_lighting_enabled_patch(true)["smart_lighting"]["enabled"],
            true
        );
        let patch = build_smart_lighting_timing_patch(Some(1), Some(0), Some(999_999));
        assert_eq!(patch["smart_lighting"]["send_interval_secs"], 1);
        assert_eq!(patch["smart_lighting"]["backoff_minutes"], 1);
        assert_eq!(patch["smart_lighting"]["poll_interval_secs"], 86_400);
        // Omitted fields stay out of the patch (merge keeps current).
        let patch = build_smart_lighting_timing_patch(None, Some(45), None);
        assert_eq!(patch["smart_lighting"]["backoff_minutes"], 45);
        assert!(patch["smart_lighting"].get("send_interval_secs").is_none());
    }

    #[test]
    fn smart_target_upsert_patch_never_carries_hue_token_and_only_new_webhook_secret() {
        use crate::smart_lighting::SmartTargetConfig;
        let cfg = smart_cfg_with_targets();
        let bridge = cfg.targets["bridge"].clone();
        let patch = build_smart_target_patch(&bridge, None);
        let text = patch.to_string();
        assert!(
            !text.contains("hue-token-secret"),
            "patch leaked token: {text}"
        );
        assert_eq!(
            patch["smart_lighting"]["targets"]["bridge"]["host"],
            "192.168.1.10"
        );

        // Existing webhook edit without a new secret: no secret in patch
        // (daemon preserve_secrets restores it); with a new one: carried.
        let ha = cfg.targets["ha"].clone();
        assert!(
            !build_smart_target_patch(&ha, None)
                .to_string()
                .contains("bearer-secret")
        );
        let rotated = build_smart_target_patch(&ha, Some("rotated-secret"));
        assert_eq!(
            rotated["smart_lighting"]["targets"]["ha"]["bearer_secret"],
            "rotated-secret"
        );
        assert!(matches!(cfg.targets["ha"], SmartTargetConfig::Webhook(_)));
    }

    #[test]
    fn smart_target_enabled_and_remove_patches_preserve_other_fields() {
        let cfg = smart_cfg_with_targets();
        let patch = build_smart_target_enabled_patch(&cfg, "strip", true).expect("known target");
        assert_eq!(patch["smart_lighting"]["targets"]["strip"]["enabled"], true);
        assert_eq!(
            patch["smart_lighting"]["targets"]["strip"]["host"],
            "192.168.1.30"
        );
        assert!(build_smart_target_enabled_patch(&cfg, "missing", true).is_none());

        let remove = build_smart_target_remove_patch("bridge");
        assert_eq!(remove["smart_lighting"]["targets"]["bridge"], Value::Null);
    }

    #[test]
    fn hue_light_selection_patch_replaces_inclusion_list() {
        use crate::smart_lighting::{SmartLightConfig, SmartRecalibration};
        let cfg = smart_cfg_with_targets();
        let lights = vec![
            SmartLightConfig {
                id: "2".to_owned(),
                enabled: true,
                dusk_to_dawn: false,
                recalibration: SmartRecalibration::default(),
            },
            SmartLightConfig {
                id: "1".to_owned(),
                enabled: true,
                dusk_to_dawn: true,
                recalibration: SmartRecalibration {
                    min_percent: 20,
                    max_percent: 90,
                },
            },
        ];
        let patch =
            build_hue_light_selection_patch(&cfg, "bridge", &lights).expect("hue target exists");
        let arr = patch["smart_lighting"]["targets"]["bridge"]["lights"]
            .as_array()
            .unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["id"], "2");
        assert_eq!(arr[1]["dusk_to_dawn"], true);
        assert_eq!(arr[1]["recalibration"]["min_percent"], 20);
        // Non-Hue / missing targets produce no patch.
        assert!(build_hue_light_selection_patch(&cfg, "ha", &lights).is_none());
        assert!(build_hue_light_selection_patch(&cfg, "missing", &lights).is_none());
    }
}
