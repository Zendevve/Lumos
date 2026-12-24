//! Profiles & Apps Dashboard tab: Preset Profile CRUD (including built-in overrides,
//! Restore defaults, optional Hardware Brightness, and optional `tint_rgb` with on-demand
//! HDR/ACM `.icm` installation) plus global App Rule management with deletion protection.

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Disableable as _, IconName, Sizable, Size, StyledExt as _};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    App, AppContext, Context, Entity, Focusable as _, Hsla, IntoElement, ParentElement, Rgba,
    SharedString, Styled, Subscription, Window, div, px,
};
use lumos_core::color::kelvin_to_rgb;
use lumos_core::config::{
    AppRule, AppRuleAction, BUILTIN_PROFILE_NAMES, BackendOverride, LumosConfig, MonitorConfig,
    ProfileConfig, canonical_builtin_profile_name, clamp_brightness_offset,
    default_builtin_profile,
};
pub use lumos_core::config_intent::{
    build_delete_profile_patch, build_profile_pinned_to_tray_patch,
    build_restore_all_builtins_patch, build_restore_builtin_profile_patch,
    build_save_profile_patch,
};
use lumos_core::ipc::{
    ApplyProfileParams, DaemonStatus, SetTimedProfileParams, UpdateConfigParams,
};
use lumos_display::mhc2::{CustomMhc2Key, is_mhc2_profile_installed};

use serde_json::Value;

use crate::app_state::{CustomMhc2InstallTarget, UacReactivateTarget, UiSharedState};
use crate::ipc_client::UiCommand;
use crate::logic::{
    MAX_KELVIN, MIN_KELVIN, TIMED_PROFILE_QUICK_MINUTES, active_app_rule_process,
    active_profile_name, build_app_rules_patch, build_pause_on_fullscreen_patch,
    format_profile_display_name, format_short_duration, normalize_app_exe, parse_timed_minutes,
    remove_app_rule,
};
use crate::{icon_surface_variant, pill_button_variant, slider_with_wheel, theme};

#[derive(Debug, Clone, PartialEq)]
pub struct ProfileListItem {
    pub name: String,
    pub display_name: String,
    pub is_builtin: bool,
    pub is_overridden: bool,
    pub is_active: bool,
    pub referencing_apps: Vec<String>,
    pub config: ProfileConfig,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProfileEditorDraft {
    pub original_name: Option<String>,
    pub name_input: String,
    pub is_builtin: bool,
    pub kelvin: u32,
    pub software_brightness: u8,
    pub hw_enabled: bool,
    pub hw_brightness: u8,
    pub tint_enabled: bool,
    pub tint_r: f32,
    pub tint_g: f32,
    pub tint_b: f32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppRuleTarget {
    Pause,
    Profile(String),
}

/// Returns `true` when `name` is a built-in preset whose effective `[profiles]` entry differs from its canonical default.
#[must_use]
pub fn is_builtin_overridden(config: &LumosConfig, name: &str) -> bool {
    config.is_builtin_profile_overridden(name)
}

/// Returns `true` when any canonical built-in preset is overridden in `config.profiles`.
#[must_use]
pub fn any_builtin_overridden(config: &LumosConfig) -> bool {
    BUILTIN_PROFILE_NAMES
        .iter()
        .any(|&name| is_builtin_overridden(config, name))
}

/// Lists all executable names in `config.app_rules` bound to `profile_name`.
#[must_use]
pub fn referencing_apps_for_profile(config: &LumosConfig, profile_name: &str) -> Vec<String> {
    config.referencing_apps_for_profile(profile_name)
}

/// Builds the ordered catalog of canonical built-in presets followed by user custom Preset Profiles.
#[must_use]
pub fn build_profile_catalog(
    config: Option<&LumosConfig>,
    status: Option<&DaemonStatus>,
) -> Vec<ProfileListItem> {
    let active_name = status.and_then(active_profile_name);
    let mut items = Vec::with_capacity(BUILTIN_PROFILE_NAMES.len());

    for &builtin in &BUILTIN_PROFILE_NAMES {
        let Some(prof) = config
            .and_then(|c| c.resolve_profile(builtin))
            .or_else(|| default_builtin_profile(builtin))
        else {
            continue;
        };
        let is_overridden = config.is_some_and(|c| is_builtin_overridden(c, builtin));
        let is_active = active_name
            .as_deref()
            .is_some_and(|a| canonical_builtin_profile_name(a) == Some(builtin));
        let referencing_apps =
            config.map_or_else(Vec::new, |c| referencing_apps_for_profile(c, builtin));

        items.push(ProfileListItem {
            name: builtin.to_owned(),
            display_name: format_profile_display_name(builtin),
            is_builtin: true,
            is_overridden,
            is_active,
            referencing_apps,
            config: prof,
        });
    }

    if let Some(cfg) = config {
        for (name, prof) in &cfg.profiles {
            if canonical_builtin_profile_name(name).is_some() {
                continue;
            }
            let is_active = active_name
                .as_deref()
                .is_some_and(|a| a.trim().eq_ignore_ascii_case(name));
            let referencing_apps = referencing_apps_for_profile(cfg, name);

            items.push(ProfileListItem {
                name: name.clone(),
                display_name: name.clone(),
                is_builtin: false,
                is_overridden: false,
                is_active,
                referencing_apps,
                config: prof.clone(),
            });
        }
    }

    items
}

fn clamp_tint_channel(val: f32) -> f32 {
    if val.is_finite() {
        val.clamp(0.0, 1.0)
    } else {
        1.0
    }
}

/// Validates a [`ProfileEditorDraft`] against bounds, reserved names, and duplicate profile keys.
pub fn validate_profile_draft(
    draft: &ProfileEditorDraft,
    config: &LumosConfig,
) -> Result<(String, ProfileConfig), String> {
    let target_name = if draft.is_builtin {
        draft
            .original_name
            .as_deref()
            .and_then(canonical_builtin_profile_name)
            .ok_or_else(|| "Built-in profile name is missing.".to_owned())?
            .to_owned()
    } else {
        let trimmed = draft.name_input.trim();
        if trimmed.is_empty() {
            return Err("Profile name cannot be empty.".to_owned());
        }
        if trimmed.eq_ignore_ascii_case("auto") {
            return Err("'auto' is reserved for Return to Auto.".to_owned());
        }
        if canonical_builtin_profile_name(trimmed).is_some() {
            return Err(format!(
                "'{trimmed}' is a built-in preset name; select and edit the built-in preset directly."
            ));
        }
        let orig_lower = draft
            .original_name
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase());
        let target_lower = trimmed.to_ascii_lowercase();
        if config.profiles.keys().any(|k| {
            let kl = k.trim().to_ascii_lowercase();
            kl == target_lower && orig_lower.as_deref() != Some(kl.as_str())
        }) {
            return Err(format!("A profile named '{trimmed}' already exists."));
        }
        trimmed.to_owned()
    };

    let kelvin = draft
        .kelvin
        .clamp(u32::from(MIN_KELVIN), u32::from(MAX_KELVIN));
    let software_brightness = draft.software_brightness.clamp(10, 100);
    let hardware_brightness = draft.hw_enabled.then(|| draft.hw_brightness.min(100));
    let tint_rgb = draft.tint_enabled.then(|| {
        [
            clamp_tint_channel(draft.tint_r),
            clamp_tint_channel(draft.tint_g),
            clamp_tint_channel(draft.tint_b),
        ]
    });
    // Preserve tray pinning: the draft editor has no pin toggle, so a save
    // carries over the stored profile's flag (original name first, so
    // renames keep it); new or unknown profiles default unpinned.
    let pinned_to_tray = [draft.original_name.as_deref(), Some(target_name.as_str())]
        .into_iter()
        .flatten()
        .find_map(|name| {
            config
                .profiles
                .iter()
                .find(|(key, _)| key.trim().eq_ignore_ascii_case(name.trim()))
                .map(|(_, profile)| profile.pinned_to_tray)
        })
        .unwrap_or(false);

    Ok((
        target_name,
        ProfileConfig {
            kelvin,
            software_brightness,
            hardware_brightness,
            tint_rgb,
            hardware_rgb_gain: None,
            pinned_to_tray,
        },
    ))
}

/// Builds the patch for the per-profile "Pin to tray" toggle, via the
/// core intent builder. Returns `None` when already in the desired state
/// or the profile is unknown (toggle is a no-op in both cases).
#[must_use]
pub fn profile_pinned_toggle_patch(
    config: &LumosConfig,
    profile_name: &str,
    pinned: bool,
) -> Option<Value> {
    build_profile_pinned_to_tray_patch(config, profile_name, pinned)
}

/// Lists all global App Rule binding targets: `Pause`, built-in presets, then custom Preset Profiles.
#[must_use]
pub fn available_rule_targets(config: Option<&LumosConfig>) -> Vec<AppRuleTarget> {
    let mut targets = Vec::with_capacity(1 + BUILTIN_PROFILE_NAMES.len());
    targets.push(AppRuleTarget::Pause);
    for &builtin in &BUILTIN_PROFILE_NAMES {
        targets.push(AppRuleTarget::Profile(builtin.to_owned()));
    }
    if let Some(cfg) = config {
        for name in cfg.profiles.keys() {
            if canonical_builtin_profile_name(name).is_none() {
                targets.push(AppRuleTarget::Profile(name.clone()));
            }
        }
    }
    targets
}

/// Maps a persisted [`AppRule`] to its normalized [`AppRuleTarget`].
#[must_use]
pub fn app_rule_target_from_rule(rule: &AppRule) -> AppRuleTarget {
    match rule.action {
        AppRuleAction::Pause => AppRuleTarget::Pause,
        AppRuleAction::Profile => {
            let raw = rule.profile_name.as_deref().unwrap_or("neutral").trim();
            if let Some(canon) = canonical_builtin_profile_name(raw) {
                AppRuleTarget::Profile(canon.to_owned())
            } else if raw.is_empty() {
                AppRuleTarget::Profile("neutral".to_owned())
            } else {
                AppRuleTarget::Profile(raw.to_owned())
            }
        }
    }
}

/// Formats an [`AppRuleTarget`] into a clean UI pill/badge label.
#[must_use]
pub fn format_rule_target_label(target: &AppRuleTarget) -> String {
    match target {
        AppRuleTarget::Pause => "Pause".to_owned(),
        AppRuleTarget::Profile(name) => format_profile_display_name(name),
    }
}

fn resolve_rule_action_and_profile(
    target: &AppRuleTarget,
    config: &LumosConfig,
) -> Result<(AppRuleAction, Option<String>), String> {
    match target {
        AppRuleTarget::Pause => Ok((AppRuleAction::Pause, None)),
        AppRuleTarget::Profile(name) => {
            let trimmed = name.trim();
            if trimmed.is_empty() || config.resolve_profile(trimmed).is_none() {
                return Err(format!("Preset Profile '{trimmed}' does not exist."));
            }
            let canonical = if let Some(canon) = canonical_builtin_profile_name(trimmed) {
                canon.to_owned()
            } else if let Some(exact_key) = config
                .profiles
                .keys()
                .find(|k| k.trim().eq_ignore_ascii_case(trimmed))
            {
                exact_key.clone()
            } else {
                trimmed.to_owned()
            };
            Ok((AppRuleAction::Profile, Some(canonical)))
        }
    }
}

/// Inserts or updates a global [`AppRule`] bound to `Pause` or any built-in/custom Preset Profile.
pub fn upsert_app_rule_target(
    rules: &[AppRule],
    exe_input: &str,
    target: &AppRuleTarget,
    config: &LumosConfig,
) -> Result<Vec<AppRule>, String> {
    let process_name = normalize_app_exe(exe_input)
        .ok_or_else(|| "Enter an executable name such as Code.exe or vlc.exe.".to_owned())?;
    let (action, profile_name) = resolve_rule_action_and_profile(target, config)?;

    let mut updated = rules.to_vec();
    if let Some(existing) = updated
        .iter_mut()
        .find(|rule| rule.process_name.eq_ignore_ascii_case(&process_name))
    {
        existing.action = action;
        existing.profile_name = profile_name;
    } else {
        updated.push(AppRule {
            process_name,
            action,
            profile_name,
        });
    }
    Ok(updated)
}

/// Rebinds an existing [`AppRule`] in `rules` to `Pause` or any built-in/custom Preset Profile.
pub fn set_existing_app_rule_target(
    rules: &[AppRule],
    process_name: &str,
    target: &AppRuleTarget,
    config: &LumosConfig,
) -> Result<Vec<AppRule>, String> {
    let (action, profile_name) = resolve_rule_action_and_profile(target, config)?;
    let trimmed_proc = process_name.trim();
    let mut updated = rules.to_vec();
    let Some(existing) = updated
        .iter_mut()
        .find(|rule| rule.process_name.eq_ignore_ascii_case(trimmed_proc))
    else {
        return Err(format!("App rule for '{trimmed_proc}' was not found."));
    };
    existing.action = action;
    existing.profile_name = profile_name;
    Ok(updated)
}

/// Returns the deterministic [`CustomMhc2Key`] for a [`ProfileConfig`] when `tint_rgb` is set.
#[must_use]
pub fn custom_mhc2_key_for_profile(profile: &ProfileConfig) -> Option<CustomMhc2Key> {
    let tint = profile.tint_rgb?;
    let sw = (f32::from(profile.software_brightness) / 100.0).clamp(0.1, 1.0);
    Some(CustomMhc2Key::from_state(tint, sw))
}

/// Returns `true` when any monitor is in HDR/ACM mode or explicitly configured for the `MHC2` backend.
#[must_use]
pub fn has_advanced_color_targets(
    status: Option<&DaemonStatus>,
    config: Option<&LumosConfig>,
) -> bool {
    let any_advanced_monitor =
        status.is_some_and(|s| s.monitors.iter().any(|m| m.color_mode().is_advanced()));
    let any_mhc2_override = config.is_some_and(|c| {
        c.monitors
            .values()
            .any(|m| m.backend_override == BackendOverride::Mhc2)
    });
    any_advanced_monitor || any_mhc2_override
}

/// Returns `Some(key)` when `profile` uses `tint_rgb` on an HDR/ACM/`MHC2` setup and its `.icm` is not installed yet.
///
/// The coordinator composes the runtime custom key per Monitor as
/// `profile_tint_rgb x Monitor Custom Tint` with Software Brightness shifted by that
/// Monitor's `brightness_offset`, so this mirrors that composition for each advanced
/// (`HDR`/`ACM` per status, or explicit `Mhc2` backend per config) Monitor and returns
/// the first composed key whose file is not installed yet.
pub fn custom_mhc2_key_needing_install_with(
    status: Option<&DaemonStatus>,
    config: Option<&LumosConfig>,
    profile: &ProfileConfig,
    is_installed: impl Fn(&str) -> bool,
) -> Option<CustomMhc2Key> {
    if !has_advanced_color_targets(status, config) {
        return None;
    }
    let tint = profile.tint_rgb?;
    let sanitized_tint = [
        clamp_tint_channel(tint[0]),
        clamp_tint_channel(tint[1]),
        clamp_tint_channel(tint[2]),
    ];
    let base_sw = (f32::from(profile.software_brightness) / 100.0).clamp(0.1, 1.0);

    let compose_for = |mon_cfg: Option<&MonitorConfig>| -> CustomMhc2Key {
        let (rgb, sw) = match mon_cfg {
            Some(cfg) => {
                let rgb = if cfg.custom_tint.enabled {
                    [
                        clamp_tint_channel(
                            sanitized_tint[0] * clamp_tint_channel(cfg.custom_tint.r),
                        ),
                        clamp_tint_channel(
                            sanitized_tint[1] * clamp_tint_channel(cfg.custom_tint.g),
                        ),
                        clamp_tint_channel(
                            sanitized_tint[2] * clamp_tint_channel(cfg.custom_tint.b),
                        ),
                    ]
                } else {
                    sanitized_tint
                };
                let sw = (base_sw + clamp_brightness_offset(cfg.brightness_offset) as f32 / 100.0)
                    .clamp(0.1, 1.0);
                (rgb, sw)
            }
            None => (sanitized_tint, base_sw),
        };
        CustomMhc2Key::from_state(rgb, sw)
    };

    let mon_cfg_for = |monitor_id: &str| config.and_then(|c| c.monitors.get(monitor_id));
    let uses_mhc2 = |monitor_id: &str, advanced: bool| {
        advanced
            || mon_cfg_for(monitor_id).is_some_and(|c| c.backend_override == BackendOverride::Mhc2)
    };

    let mut saw_candidate = false;
    if let Some(st) = status {
        for mon in &st.monitors {
            if !uses_mhc2(&mon.id, mon.color_mode().is_advanced()) {
                continue;
            }
            saw_candidate = true;
            let key = compose_for(mon_cfg_for(&mon.id));
            if !is_installed(&key.filename()) {
                return Some(key);
            }
        }
    }
    // Config-only Monitors (offline entries with an explicit MHC2 backend) not in status.
    if let Some(cfg) = config {
        for (id, mon_cfg) in &cfg.monitors {
            if mon_cfg.backend_override != BackendOverride::Mhc2 {
                continue;
            }
            if status.is_some_and(|st| st.monitors.iter().any(|m| &m.id == id)) {
                continue;
            }
            saw_candidate = true;
            let key = compose_for(Some(mon_cfg));
            if !is_installed(&key.filename()) {
                return Some(key);
            }
        }
    }

    if saw_candidate {
        return None;
    }
    let key = custom_mhc2_key_for_profile(profile)?;
    if is_installed(&key.filename()) {
        None
    } else {
        Some(key)
    }
}

/// Host abstraction implemented by [`crate::dashboard::LumosDashboardView`] so `profiles_tab`
/// owns all Profile CRUD and App Rule UI interactions without bloating `dashboard.rs`.
pub(crate) trait ProfilesTabHost: Sized + 'static {
    fn profiles_tab(&self) -> &ProfilesTabState;
    fn profiles_tab_mut(&mut self) -> &mut ProfilesTabState;
    fn shared_state(&self) -> &Entity<UiSharedState>;
    fn uac_reactivate_target(&self) -> Option<UacReactivateTarget>;
}

/// Interactive GPUI state for the **Profiles & Apps** Dashboard tab.
pub(crate) struct ProfilesTabState {
    draft: Option<ProfileEditorDraft>,
    name_input: Entity<InputState>,
    kelvin_slider: Entity<SliderState>,
    sw_brightness_slider: Entity<SliderState>,
    hw_brightness_slider: Entity<SliderState>,
    tint_r_slider: Entity<SliderState>,
    tint_g_slider: Entity<SliderState>,
    tint_b_slider: Entity<SliderState>,
    app_rule_input: Entity<InputState>,
    timed_minutes_input: Entity<InputState>,
    timed_for_profile: Option<String>,
    pending_rule_target: AppRuleTarget,
    expanded_rule_exe: Option<String>,
    feedback: Option<(String, bool)>,
}

impl ProfilesTabState {
    pub fn new<V: ProfilesTabHost>(
        window: &mut Window,
        cx: &mut Context<V>,
    ) -> (Self, Vec<Subscription>) {
        let name_input = cx.new(|cx| InputState::new(window, cx).placeholder("e.g. focus_warm"));
        let kelvin_slider = cx.new(|_| {
            SliderState::new()
                .min(f32::from(MIN_KELVIN))
                .max(f32::from(MAX_KELVIN))
                .step(50.0)
                .default_value(3400.0)
        });
        let sw_brightness_slider = cx.new(|_| {
            SliderState::new()
                .min(10.0)
                .max(100.0)
                .step(1.0)
                .default_value(90.0)
        });
        let hw_brightness_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(100.0)
                .step(1.0)
                .default_value(70.0)
        });
        let tint_r_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(1.0)
                .step(0.01)
                .default_value(1.0)
        });
        let tint_g_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(1.0)
                .step(0.01)
                .default_value(0.85)
        });
        let tint_b_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(1.0)
                .step(0.01)
                .default_value(0.70)
        });
        let app_rule_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("app.exe (e.g. Code.exe)"));
        let timed_minutes_input = cx.new(|cx| InputState::new(window, cx).placeholder("Minutes"));

        let mut subs = Vec::new();

        subs.push(cx.subscribe_in(
            &name_input,
            window,
            |this, _, ev: &InputEvent, window, cx| {
                if matches!(ev, InputEvent::PressEnter { .. }) {
                    Self::save_draft_action(this, false, window, cx);
                }
            },
        ));
        subs.push(cx.subscribe_in(
            &app_rule_input,
            window,
            |this, _, ev: &InputEvent, window, cx| {
                if matches!(ev, InputEvent::PressEnter { .. }) {
                    Self::add_rule_from_input(this, window, cx);
                }
            },
        ));

        subs.push(cx.subscribe_in(
            &timed_minutes_input,
            window,
            |this, _, ev: &InputEvent, _window, cx| {
                if matches!(ev, InputEvent::PressEnter { .. }) {
                    Self::start_timed_from_custom(this, cx);
                }
            },
        ));
        subs.push(cx.subscribe_in(
            &kelvin_slider,
            window,
            |this, _, ev: &SliderEvent, _window, cx| {
                let raw = match ev {
                    SliderEvent::Change(v) | SliderEvent::Release(v) => v.start(),
                };
                if let Some(d) = this.profiles_tab_mut().draft.as_mut() {
                    d.kelvin = (raw.round() as i32)
                        .clamp(i32::from(MIN_KELVIN), i32::from(MAX_KELVIN))
                        as u32;
                    cx.notify();
                }
            },
        ));
        subs.push(cx.subscribe_in(
            &sw_brightness_slider,
            window,
            |this, _, ev: &SliderEvent, _window, cx| {
                let raw = match ev {
                    SliderEvent::Change(v) | SliderEvent::Release(v) => v.start(),
                };
                if let Some(d) = this.profiles_tab_mut().draft.as_mut() {
                    d.software_brightness = (raw.round() as i32).clamp(10, 100) as u8;
                    cx.notify();
                }
            },
        ));
        subs.push(cx.subscribe_in(
            &hw_brightness_slider,
            window,
            |this, _, ev: &SliderEvent, _window, cx| {
                let raw = match ev {
                    SliderEvent::Change(v) | SliderEvent::Release(v) => v.start(),
                };
                if let Some(d) = this.profiles_tab_mut().draft.as_mut() {
                    d.hw_brightness = (raw.round() as i32).clamp(0, 100) as u8;
                    cx.notify();
                }
            },
        ));

        let mut bind_tint =
            |slider: &Entity<SliderState>, channel: usize, subs: &mut Vec<Subscription>| {
                subs.push(cx.subscribe_in(
                    slider,
                    window,
                    move |this, _, ev: &SliderEvent, _window, cx| {
                        let raw = match ev {
                            SliderEvent::Change(v) | SliderEvent::Release(v) => v.start(),
                        };
                        if let Some(d) = this.profiles_tab_mut().draft.as_mut() {
                            let clamped = clamp_tint_channel(raw);
                            match channel {
                                0 => d.tint_r = clamped,
                                1 => d.tint_g = clamped,
                                _ => d.tint_b = clamped,
                            }
                            cx.notify();
                        }
                    },
                ));
            };
        bind_tint(&tint_r_slider, 0, &mut subs);
        bind_tint(&tint_g_slider, 1, &mut subs);
        bind_tint(&tint_b_slider, 2, &mut subs);

        (
            Self {
                draft: None,
                name_input,
                kelvin_slider,
                sw_brightness_slider,
                hw_brightness_slider,
                tint_r_slider,
                tint_g_slider,
                tint_b_slider,
                app_rule_input,
                timed_minutes_input,
                timed_for_profile: None,
                pending_rule_target: AppRuleTarget::Pause,
                expanded_rule_exe: None,
                feedback: None,
            },
            subs,
        )
    }

    pub fn set_feedback(&mut self, msg: impl Into<String>, is_error: bool) {
        self.feedback = Some((msg.into(), is_error));
    }

    pub fn any_input_focused(&self, window: &Window, cx: &App) -> bool {
        self.name_input.read(cx).focus_handle(cx).is_focused(window)
            || self
                .app_rule_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .timed_minutes_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
    }

    pub fn reconcile_with_config(&mut self, config: &LumosConfig) {
        if let AppRuleTarget::Profile(ref name) = self.pending_rule_target
            && config.resolve_profile(name).is_none()
        {
            self.pending_rule_target = AppRuleTarget::Pause;
        }
        if let Some(ref exe) = self.expanded_rule_exe
            && !config
                .app_rules
                .iter()
                .any(|r| r.process_name.eq_ignore_ascii_case(exe))
        {
            self.expanded_rule_exe = None;
        }
    }

    fn sync_editor_widgets(&self, draft: &ProfileEditorDraft, window: &mut Window, cx: &mut App) {
        self.name_input.update(cx, |s, cx| {
            s.set_value(draft.name_input.clone(), window, cx)
        });
        self.kelvin_slider
            .update(cx, |s, cx| s.set_value(draft.kelvin as f32, window, cx));
        self.sw_brightness_slider.update(cx, |s, cx| {
            s.set_value(f32::from(draft.software_brightness), window, cx)
        });
        self.hw_brightness_slider.update(cx, |s, cx| {
            s.set_value(f32::from(draft.hw_brightness), window, cx)
        });
        self.tint_r_slider
            .update(cx, |s, cx| s.set_value(draft.tint_r, window, cx));
        self.tint_g_slider
            .update(cx, |s, cx| s.set_value(draft.tint_g, window, cx));
        self.tint_b_slider
            .update(cx, |s, cx| s.set_value(draft.tint_b, window, cx));
    }

    fn begin_new_profile<V: ProfilesTabHost>(
        host: &mut V,
        window: &mut Window,
        cx: &mut Context<V>,
    ) {
        let default_rgb = kelvin_to_rgb(3400.0);
        let draft = ProfileEditorDraft {
            original_name: None,
            name_input: String::new(),
            is_builtin: false,
            kelvin: 3400,
            software_brightness: 90,
            hw_enabled: false,
            hw_brightness: 70,
            tint_enabled: false,
            tint_r: default_rgb[0],
            tint_g: default_rgb[1],
            tint_b: default_rgb[2],
        };
        {
            let tab = host.profiles_tab_mut();
            tab.feedback = None;
            tab.sync_editor_widgets(&draft, window, cx);
            tab.draft = Some(draft);
        }
        cx.notify();
    }

    fn begin_edit_profile<V: ProfilesTabHost>(
        host: &mut V,
        item: &ProfileListItem,
        window: &mut Window,
        cx: &mut Context<V>,
    ) {
        let fallback_rgb = kelvin_to_rgb(f64::from(item.config.kelvin));
        let tint_rgb = item.config.tint_rgb.unwrap_or(fallback_rgb);
        let draft = ProfileEditorDraft {
            original_name: Some(item.name.clone()),
            name_input: item.name.clone(),
            is_builtin: item.is_builtin,
            kelvin: item.config.kelvin,
            software_brightness: item.config.software_brightness,
            hw_enabled: item.config.hardware_brightness.is_some(),
            hw_brightness: item.config.hardware_brightness.unwrap_or(70),
            tint_enabled: item.config.tint_rgb.is_some(),
            tint_r: clamp_tint_channel(tint_rgb[0]),
            tint_g: clamp_tint_channel(tint_rgb[1]),
            tint_b: clamp_tint_channel(tint_rgb[2]),
        };
        {
            let tab = host.profiles_tab_mut();
            tab.feedback = None;
            tab.sync_editor_widgets(&draft, window, cx);
            tab.draft = Some(draft);
        }
        cx.notify();
    }

    fn save_draft_action<V: ProfilesTabHost>(
        host: &mut V,
        apply_after: bool,
        _window: &mut Window,
        cx: &mut Context<V>,
    ) {
        let mut draft = {
            let tab = host.profiles_tab();
            let Some(mut d) = tab.draft.clone() else {
                return;
            };
            if !d.is_builtin {
                d.name_input = tab.name_input.read(cx).value().to_string();
            }
            d
        };

        let (cfg, status) = {
            let shared = host.shared_state().read(cx);
            let Some(cfg) = shared.config.clone() else {
                host.profiles_tab_mut()
                    .set_feedback("Daemon config is not loaded yet.", true);
                cx.notify();
                return;
            };
            (cfg, shared.status.clone())
        };

        let (target_name, profile) = match validate_profile_draft(&draft, &cfg) {
            Ok(v) => v,
            Err(err) => {
                host.profiles_tab_mut().set_feedback(err, true);
                cx.notify();
                return;
            }
        };

        let was_active_manual = draft.original_name.as_deref().is_some_and(|orig| {
            status
                .as_ref()
                .and_then(active_profile_name)
                .is_some_and(|active| active.eq_ignore_ascii_case(orig))
        });

        let patch =
            build_save_profile_patch(&cfg, draft.original_name.as_deref(), &target_name, &profile);
        let needed_custom_key = custom_mhc2_key_needing_install_with(
            status.as_ref(),
            Some(&cfg),
            &profile,
            is_mhc2_profile_installed,
        );

        let shared = host.shared_state().clone();
        shared
            .read(cx)
            .send_ipc(UiCommand::UpdateConfig(UpdateConfigParams { patch }));
        if apply_after
            || (was_active_manual && draft.original_name.as_deref() != Some(target_name.as_str()))
        {
            shared
                .read(cx)
                .send_ipc(UiCommand::ApplyProfile(ApplyProfileParams {
                    name: target_name.clone(),
                }));
        }

        draft.original_name = Some(target_name.clone());
        draft.name_input = target_name.clone();
        {
            let tab = host.profiles_tab_mut();
            tab.draft = None;
            tab.feedback = Some((format!("Saved profile '{target_name}'."), false));
        }

        if let Some(key) = needed_custom_key {
            let reactivate = host.uac_reactivate_target();
            shared.update(cx, |s, cx| {
                s.trigger_install_custom_mhc2(
                    key,
                    CustomMhc2InstallTarget::Profile(target_name),
                    reactivate,
                    cx,
                );
            });
        }
        cx.notify();
    }

    fn install_draft_custom_mhc2<V: ProfilesTabHost>(host: &mut V, cx: &mut Context<V>) {
        let Some(draft) = host.profiles_tab().draft.as_ref() else {
            return;
        };
        if !draft.tint_enabled {
            return;
        }
        let sw = (f32::from(draft.software_brightness.clamp(10, 100)) / 100.0).clamp(0.1, 1.0);
        let key = CustomMhc2Key::from_state(
            [
                clamp_tint_channel(draft.tint_r),
                clamp_tint_channel(draft.tint_g),
                clamp_tint_channel(draft.tint_b),
            ],
            sw,
        );
        let profile_name = if draft.is_builtin {
            draft
                .original_name
                .clone()
                .unwrap_or_else(|| draft.name_input.clone())
        } else {
            draft.name_input.trim().to_owned()
        };
        let reactivate = host.uac_reactivate_target();
        host.shared_state().update(cx, |s, cx| {
            s.trigger_install_custom_mhc2(
                key,
                CustomMhc2InstallTarget::Profile(profile_name),
                reactivate,
                cx,
            );
        });
        cx.notify();
    }

    fn on_toggle_profile_pinned<V: ProfilesTabHost>(
        host: &mut V,
        name: &str,
        pinned: bool,
        cx: &mut Context<V>,
    ) {
        let Some(cfg) = host.shared_state().read(cx).config.clone() else {
            return;
        };
        let Some(patch) = profile_pinned_toggle_patch(&cfg, name, pinned) else {
            return;
        };
        host.shared_state()
            .read(cx)
            .send_ipc(UiCommand::UpdateConfig(UpdateConfigParams { patch }));
        cx.notify();
    }

    /// Starts a timed activation (#58) for `name` lasting `minutes` (#58
    /// quick chips / custom). Validation failures surface as tab feedback
    /// without sending IPC.
    fn start_timed_profile<V: ProfilesTabHost>(
        host: &mut V,
        name: &str,
        minutes: u32,
        cx: &mut Context<V>,
    ) {
        match parse_timed_minutes(&minutes.to_string()) {
            Ok(m) => {
                host.shared_state()
                    .read(cx)
                    .send_ipc(UiCommand::SetTimedProfile(SetTimedProfileParams {
                        name: name.to_owned(),
                        minutes: m,
                    }));
                host.profiles_tab_mut().set_feedback(
                    format!(
                        "{} timed for {}.",
                        format_profile_display_name(name),
                        format_short_duration(u64::from(m) * 60)
                    ),
                    false,
                );
            }
            Err(err) => host.profiles_tab_mut().set_feedback(err, true),
        }
        cx.notify();
    }

    /// Starts a timed activation from the per-row custom-minutes input (#58).
    fn start_timed_from_custom<V: ProfilesTabHost>(host: &mut V, cx: &mut Context<V>) {
        let (Some(name), raw) = (
            host.profiles_tab().timed_for_profile.clone(),
            host.profiles_tab()
                .timed_minutes_input
                .read(cx)
                .value()
                .to_string(),
        ) else {
            return;
        };
        match parse_timed_minutes(&raw) {
            Ok(m) => Self::start_timed_profile(host, &name, m, cx),
            Err(err) => {
                host.profiles_tab_mut().set_feedback(err, true);
                cx.notify();
            }
        }
    }

    fn toggle_timed_row<V: ProfilesTabHost>(host: &mut V, name: &str, cx: &mut Context<V>) {
        let tab = host.profiles_tab_mut();
        tab.timed_for_profile = if tab
            .timed_for_profile
            .as_deref()
            .is_some_and(|n| n.eq_ignore_ascii_case(name))
        {
            None
        } else {
            Some(name.to_owned())
        };
        cx.notify();
    }

    fn apply_or_toggle_profile<V: ProfilesTabHost>(
        host: &mut V,
        name: &str,
        is_active: bool,
        cx: &mut Context<V>,
    ) {
        let shared = host.shared_state().read(cx);
        if is_active {
            shared.send_ipc(UiCommand::ReturnToAuto);
        } else {
            shared.send_ipc(UiCommand::ApplyProfile(ApplyProfileParams {
                name: name.to_owned(),
            }));
        }
        cx.notify();
    }

    fn delete_profile_action<V: ProfilesTabHost>(host: &mut V, name: &str, cx: &mut Context<V>) {
        let Some(cfg) = host.shared_state().read(cx).config.clone() else {
            return;
        };
        match build_delete_profile_patch(&cfg, name) {
            Ok(patch) => {
                host.shared_state()
                    .read(cx)
                    .send_ipc(UiCommand::UpdateConfig(UpdateConfigParams { patch }));
                let tab = host.profiles_tab_mut();
                if tab
                    .draft
                    .as_ref()
                    .and_then(|d| d.original_name.as_deref())
                    .is_some_and(|orig| orig.eq_ignore_ascii_case(name))
                {
                    tab.draft = None;
                }
                tab.feedback = Some((format!("Deleted profile '{name}'."), false));
            }
            Err(reason) => {
                host.profiles_tab_mut().set_feedback(reason, true);
            }
        }
        cx.notify();
    }

    fn restore_builtin_action<V: ProfilesTabHost>(
        host: &mut V,
        builtin_name: &str,
        window: &mut Window,
        cx: &mut Context<V>,
    ) {
        let Some(cfg) = host.shared_state().read(cx).config.clone() else {
            return;
        };
        let Some(patch) = build_restore_builtin_profile_patch(&cfg, builtin_name) else {
            host.profiles_tab_mut()
                .set_feedback(format!("'{builtin_name}' is already at defaults."), false);
            cx.notify();
            return;
        };
        host.shared_state()
            .read(cx)
            .send_ipc(UiCommand::UpdateConfig(UpdateConfigParams { patch }));
        if let Some(def) = default_builtin_profile(builtin_name) {
            let mut reload = None;
            {
                let tab = host.profiles_tab_mut();
                if let Some(d) = tab.draft.as_mut()
                    && d.is_builtin
                    && d.original_name
                        .as_deref()
                        .is_some_and(|o| o.eq_ignore_ascii_case(builtin_name))
                {
                    let rgb = def
                        .tint_rgb
                        .unwrap_or_else(|| kelvin_to_rgb(f64::from(def.kelvin)));
                    d.kelvin = def.kelvin;
                    d.software_brightness = def.software_brightness;
                    d.hw_enabled = def.hardware_brightness.is_some();
                    d.hw_brightness = def.hardware_brightness.unwrap_or(70);
                    d.tint_enabled = def.tint_rgb.is_some();
                    d.tint_r = rgb[0];
                    d.tint_g = rgb[1];
                    d.tint_b = rgb[2];
                    reload = Some(d.clone());
                }
                tab.feedback = Some((
                    format!(
                        "Restored {} preset to defaults.",
                        format_profile_display_name(builtin_name)
                    ),
                    false,
                ));
            }
            if let Some(d) = reload {
                host.profiles_tab().sync_editor_widgets(&d, window, cx);
            }
        }
        cx.notify();
    }

    fn restore_all_builtins_action<V: ProfilesTabHost>(host: &mut V, cx: &mut Context<V>) {
        let Some(cfg) = host.shared_state().read(cx).config.clone() else {
            return;
        };
        let Some(patch) = build_restore_all_builtins_patch(&cfg) else {
            host.profiles_tab_mut()
                .set_feedback("All built-in presets are already at defaults.", false);
            cx.notify();
            return;
        };
        host.shared_state()
            .read(cx)
            .send_ipc(UiCommand::UpdateConfig(UpdateConfigParams { patch }));
        let tab = host.profiles_tab_mut();
        if tab.draft.as_ref().is_some_and(|d| d.is_builtin) {
            tab.draft = None;
        }
        tab.feedback = Some((
            "Restored all built-in presets to defaults.".to_owned(),
            false,
        ));
        cx.notify();
    }

    fn add_rule_from_input<V: ProfilesTabHost>(
        host: &mut V,
        window: &mut Window,
        cx: &mut Context<V>,
    ) {
        let raw = host
            .profiles_tab()
            .app_rule_input
            .read(cx)
            .value()
            .to_string();
        let target = host.profiles_tab().pending_rule_target.clone();
        let Some(cfg) = host.shared_state().read(cx).config.clone() else {
            return;
        };
        match upsert_app_rule_target(&cfg.app_rules, &raw, &target, &cfg) {
            Ok(next_rules) => {
                host.profiles_tab()
                    .app_rule_input
                    .update(cx, |s, cx| s.set_value("", window, cx));
                host.profiles_tab_mut().feedback =
                    Some(("Saved global App Rule.".to_owned(), false));
                host.shared_state()
                    .read(cx)
                    .send_ipc(UiCommand::UpdateConfig(UpdateConfigParams {
                        patch: build_app_rules_patch(&next_rules),
                    }));
            }
            Err(err) => {
                host.profiles_tab_mut().set_feedback(err, true);
            }
        }
        cx.notify();
    }

    fn add_running_app_rule<V: ProfilesTabHost>(host: &mut V, exe: &str, cx: &mut Context<V>) {
        let target = host.profiles_tab().pending_rule_target.clone();
        let Some(cfg) = host.shared_state().read(cx).config.clone() else {
            return;
        };
        match upsert_app_rule_target(&cfg.app_rules, exe, &target, &cfg) {
            Ok(next_rules) => {
                host.profiles_tab_mut().feedback = Some((
                    format!("Bound {exe} to {}.", format_rule_target_label(&target)),
                    false,
                ));
                host.shared_state()
                    .read(cx)
                    .send_ipc(UiCommand::UpdateConfig(UpdateConfigParams {
                        patch: build_app_rules_patch(&next_rules),
                    }));
            }
            Err(err) => {
                host.profiles_tab_mut().set_feedback(err, true);
            }
        }
        cx.notify();
    }

    fn rebind_existing_rule<V: ProfilesTabHost>(
        host: &mut V,
        process_name: &str,
        target: &AppRuleTarget,
        cx: &mut Context<V>,
    ) {
        let Some(cfg) = host.shared_state().read(cx).config.clone() else {
            return;
        };
        match set_existing_app_rule_target(&cfg.app_rules, process_name, target, &cfg) {
            Ok(next_rules) => {
                let tab = host.profiles_tab_mut();
                tab.expanded_rule_exe = None;
                tab.feedback = Some((
                    format!(
                        "Updated {process_name} -> {}.",
                        format_rule_target_label(target)
                    ),
                    false,
                ));
                host.shared_state()
                    .read(cx)
                    .send_ipc(UiCommand::UpdateConfig(UpdateConfigParams {
                        patch: build_app_rules_patch(&next_rules),
                    }));
            }
            Err(err) => {
                host.profiles_tab_mut().set_feedback(err, true);
            }
        }
        cx.notify();
    }

    fn remove_rule_action<V: ProfilesTabHost>(
        host: &mut V,
        process_name: &str,
        cx: &mut Context<V>,
    ) {
        let Some(cfg) = host.shared_state().read(cx).config.clone() else {
            return;
        };
        let next_rules = remove_app_rule(&cfg.app_rules, process_name);
        let tab = host.profiles_tab_mut();
        if tab
            .expanded_rule_exe
            .as_deref()
            .is_some_and(|e| e.eq_ignore_ascii_case(process_name))
        {
            tab.expanded_rule_exe = None;
        }
        tab.feedback = Some((format!("Removed App Rule for {process_name}."), false));
        host.shared_state()
            .read(cx)
            .send_ipc(UiCommand::UpdateConfig(UpdateConfigParams {
                patch: build_app_rules_patch(&next_rules),
            }));
        cx.notify();
    }

    pub fn render<V: ProfilesTabHost>(
        &self,
        status: Option<&DaemonStatus>,
        config: Option<&LumosConfig>,
        running_apps: &[String],
        uac_in_progress: bool,
        custom_mhc2_notice: Option<&(String, bool)>,
        cx: &mut Context<V>,
    ) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .gap(theme::space_24())
            .when_some(self.feedback.as_ref(), |this, (msg, is_err)| {
                this.child(render_notice_banner(msg, *is_err))
            })
            .when_some(custom_mhc2_notice, |this, (msg, is_err)| {
                this.child(render_notice_banner(msg, *is_err))
            })
            .child(self.render_profiles_card(status, config, cx))
            .when_some(self.draft.as_ref(), |this, draft| {
                this.child(self.render_profile_editor_card(
                    draft,
                    status,
                    config,
                    uac_in_progress,
                    cx,
                ))
            })
            .child(self.render_app_rules_card(status, config, running_apps, cx))
    }

    fn render_profiles_card<V: ProfilesTabHost>(
        &self,
        status: Option<&DaemonStatus>,
        config: Option<&LumosConfig>,
        cx: &mut Context<V>,
    ) -> impl IntoElement {
        let catalog = build_profile_catalog(config, status);
        let any_overridden = config.is_some_and(any_builtin_overridden);
        let (new_style, new_border) = icon_surface_variant(false, cx);
        let (restore_all_style, restore_all_border) = icon_surface_variant(false, cx);

        let rows: Vec<_> = catalog
            .into_iter()
            .enumerate()
            .map(|(idx, item)| {
                let item_for_apply = item.name.clone();
                let item_for_timed_row = item.name.clone();
                let item_for_pin = item.name.clone();
                let item_active = item.is_active;
                let item_for_edit = item.clone();
                let item_for_restore = item.name.clone();
                let item_for_delete = item.name.clone();
                let editing_this = self
                    .draft
                    .as_ref()
                    .and_then(|d| d.original_name.as_deref())
                    .is_some_and(|orig| orig.eq_ignore_ascii_case(&item.name));

                let swatch_color: Hsla = if let Some(rgb) = item.config.tint_rgb {
                    Rgba {
                        r: clamp_tint_channel(rgb[0]),
                        g: clamp_tint_channel(rgb[1]),
                        b: clamp_tint_channel(rgb[2]),
                        a: 1.0,
                    }
                    .into()
                } else {
                    theme::kelvin_indicator_color(item.config.kelvin as u16)
                };

                let mut summary = format!(
                    "{}K • SW {}%",
                    item.config.kelvin, item.config.software_brightness
                );
                if let Some(hw) = item.config.hardware_brightness {
                    summary.push_str(&format!(" • HW {hw}%"));
                }
                if let Some([r, g, b]) = item.config.tint_rgb {
                    summary.push_str(&format!(" • Tint ({r:.2}, {g:.2}, {b:.2})"));
                }

                // The already-active profile shows a muted "Active" chip instead of
                // a competing Apply action (DESIGN.md: avoid multiple competing
                // primary actions in one region); inactive profiles keep the
                // cool-accent Apply as the row's one clear action.
                let (apply_style, apply_border) = if item.is_active {
                    icon_surface_variant(false, cx)
                } else {
                    pill_button_variant(false, Some(theme::accent_cool()), cx)
                };
                let (edit_style, edit_border) =
                    pill_button_variant(editing_this, Some(theme::accent_cool()), cx);
                let (restore_style, restore_border) = icon_surface_variant(false, cx);
                let (timed_style, timed_border) = icon_surface_variant(false, cx);
                let (del_style, del_border) = icon_surface_variant(false, cx);
                let timed_expanded = self
                    .timed_for_profile
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case(&item.name));
                let item_for_timed_chip: Vec<String> = TIMED_PROFILE_QUICK_MINUTES
                    .iter()
                    .map(|_| item.name.clone())
                    .collect();
                let has_refs = !item.referencing_apps.is_empty();

                div()
                    .p(theme::space_8())
                    .rounded(theme::radius_card())
                    .bg(if item.is_active {
                        theme::bg_active_surface()
                    } else {
                        theme::bg_elevated()
                    })
                    .border_1()
                    .border_color(if item.is_active {
                        theme::status_green().opacity(0.6)
                    } else if editing_this {
                        theme::accent_cool().opacity(0.65)
                    } else {
                        theme::border_hairline()
                    })
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(theme::space_8())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(theme::space_4())
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .flex_wrap()
                                    .gap(theme::space_8())
                                    .child(
                                        div()
                                            .size(px(10.0))
                                            .rounded(theme::radius_pill())
                                            .bg(swatch_color)
                                            .border_1()
                                            .border_color(theme::border_strong()),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_semibold()
                                            .text_color(theme::text_primary())
                                            .child(SharedString::from(item.display_name.clone())),
                                    )
                                    .child(small_tag(
                                        if item.is_builtin {
                                            if item.is_overridden {
                                                "Built-in • Modified"
                                            } else {
                                                "Built-in"
                                            }
                                        } else {
                                            "Custom"
                                        },
                                        if item.is_overridden {
                                            theme::accent_warm()
                                        } else {
                                            theme::text_secondary()
                                        },
                                    ))
                                    .when(item.is_active, |this| {
                                        this.child(small_tag("Active", theme::status_green()))
                                    })
                                    .when(editing_this, |this| {
                                        this.child(small_tag("Editing", theme::text_primary()))
                                    })
                                    .when(has_refs, |this| {
                                        this.child(small_tag(
                                            format!("Used by {}", item.referencing_apps.join(", ")),
                                            theme::accent_cool(),
                                        ))
                                    }),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme::text_muted())
                                    .truncate()
                                    .child(SharedString::from(summary)),
                            )
                            .when(timed_expanded, |this| {
                                let chips: Vec<_> = TIMED_PROFILE_QUICK_MINUTES
                                    .iter()
                                    .enumerate()
                                    .map(|(chip_idx, &mins)| {
                                        let chip_name = item_for_timed_chip[chip_idx].clone();
                                        let chip_label =
                                            format_short_duration(u64::from(mins) * 60);
                                        // Quick timed chips are secondary actions; keep them
                                        // quiet like the row's Timed button.
                                        let (chip_style, chip_border) =
                                            icon_surface_variant(false, cx);
                                        Button::new(format!("prof-timed-chip-{idx}-{chip_idx}"))
                                            .compact()
                                            .xsmall()
                                            .custom(chip_style)
                                            .border_1()
                                            .border_color(chip_border)
                                            .label(chip_label)
                                            .disabled(status.is_none())
                                            .on_click(cx.listener(move |this, _ev, _window, cx| {
                                                Self::start_timed_profile(
                                                    this, &chip_name, mins, cx,
                                                );
                                            }))
                                    })
                                    .collect();
                                this.child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(theme::space_4())
                                        .child(Input::new(&self.timed_minutes_input).xsmall())
                                        .child(
                                            Button::new(("prof-timed-custom", idx))
                                                .compact()
                                                .xsmall()
                                                .custom(timed_style)
                                                .border_1()
                                                .border_color(timed_border)
                                                .label("Start timed")
                                                .disabled(status.is_none())
                                                .on_click(cx.listener(|this, _ev, _window, cx| {
                                                    Self::start_timed_from_custom(this, cx);
                                                })),
                                        )
                                        .children(chips),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .flex_wrap()
                            .gap(theme::space_8())
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(theme::space_4())
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme::text_muted())
                                            .child("Tray pin"),
                                    )
                                    .child(
                                        Switch::new(("prof-pin", idx))
                                            .checked(item.config.pinned_to_tray)
                                            .disabled(config.is_none())
                                            .with_size(Size::Small)
                                            .color(theme::accent_cool())
                                            .on_change(cx.listener(
                                                move |this, checked: &bool, _window, cx| {
                                                    Self::on_toggle_profile_pinned(
                                                        this,
                                                        &item_for_pin,
                                                        *checked,
                                                        cx,
                                                    );
                                                },
                                            )),
                                    ),
                            )
                            .child(
                                Button::new(("prof-apply", idx))
                                    .compact()
                                    .xsmall()
                                    .custom(apply_style)
                                    .border_1()
                                    .border_color(apply_border)
                                    .label(if item_active { "Active" } else { "Apply" })
                                    .disabled(status.is_none())
                                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                                        Self::apply_or_toggle_profile(
                                            this,
                                            &item_for_apply,
                                            item_active,
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                Button::new(("prof-timed", idx))
                                    .compact()
                                    .xsmall()
                                    .custom(timed_style)
                                    .border_1()
                                    .border_color(timed_border)
                                    .label("Timed")
                                    .disabled(status.is_none())
                                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                                        Self::toggle_timed_row(this, &item_for_timed_row, cx);
                                    })),
                            )
                            .child(
                                Button::new(("prof-edit", idx))
                                    .compact()
                                    .xsmall()
                                    .custom(edit_style)
                                    .border_1()
                                    .border_color(edit_border)
                                    .label("Edit")
                                    .disabled(config.is_none())
                                    .on_click(cx.listener(move |this, _ev, window, cx| {
                                        Self::begin_edit_profile(this, &item_for_edit, window, cx);
                                    })),
                            )
                            .when(item.is_builtin && item.is_overridden, |this| {
                                this.child(
                                    Button::new(("prof-restore", idx))
                                        .compact()
                                        .xsmall()
                                        .custom(restore_style)
                                        .border_1()
                                        .border_color(restore_border)
                                        .icon(IconName::RotateCw)
                                        .label("Restore")
                                        .disabled(config.is_none())
                                        .on_click(cx.listener(move |this, _ev, window, cx| {
                                            Self::restore_builtin_action(
                                                this,
                                                &item_for_restore,
                                                window,
                                                cx,
                                            );
                                        })),
                                )
                            })
                            .when(!item.is_builtin, |this| {
                                this.child(
                                    Button::new(("prof-delete", idx))
                                        .compact()
                                        .xsmall()
                                        .custom(del_style)
                                        .border_1()
                                        .border_color(if has_refs {
                                            theme::border_hairline()
                                        } else {
                                            del_border
                                        })
                                        .icon(IconName::Delete)
                                        .accessibility_label("Delete Profile")
                                        .tooltip("Delete Profile")
                                        .disabled(config.is_none())
                                        .on_click(cx.listener(move |this, _ev, _window, cx| {
                                            Self::delete_profile_action(this, &item_for_delete, cx);
                                        })),
                                )
                            }),
                    )
            })
            .collect();

        div()
            .p(theme::space_16())
            .rounded(theme::radius_panel())
            .bg(theme::bg_card())
            .border_1()
            .border_color(theme::border_hairline())
            .flex()
            .flex_col()
            .gap(theme::space_16())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(theme::space_8())
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(theme::space_4())
                            .child(
                                div()
                                    .text_sm()
                                    .font_semibold()
                                    .text_color(theme::text_primary())
                                    .child("Preset Profiles"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme::text_muted())
                                    .child("Customize built-in presets or create custom Kelvin, brightness, and RGB tint profiles."),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(theme::space_8())
                            .child(
                                Button::new("prof-restore-all")
                                    .compact()
                                    .xsmall()
                                    .custom(restore_all_style)
                                    .border_1()
                                    .border_color(restore_all_border)
                                    .icon(IconName::RotateCw)
                                    .label("Restore defaults")
                                    .disabled(config.is_none() || !any_overridden)
                                    .on_click(cx.listener(|this, _ev, _window, cx| {
                                        Self::restore_all_builtins_action(this, cx);
                                    })),
                            )
                            .child(
                                Button::new("prof-new")
                                    .compact()
                                    .xsmall()
                                    .custom(new_style)
                                    .border_1()
                                    .border_color(new_border)
                                    .icon(IconName::Plus)
                                    .label("New Profile")
                                    .disabled(config.is_none())
                                    .on_click(cx.listener(|this, _ev, window, cx| {
                                        Self::begin_new_profile(this, window, cx);
                                    })),
                            ),
                    ),
            )
            .child(div().flex().flex_col().gap(theme::space_8()).children(rows))
    }

    fn render_profile_editor_card<V: ProfilesTabHost>(
        &self,
        draft: &ProfileEditorDraft,
        status: Option<&DaemonStatus>,
        config: Option<&LumosConfig>,
        uac_in_progress: bool,
        cx: &mut Context<V>,
    ) -> impl IntoElement {
        let title = match (&draft.original_name, draft.is_builtin) {
            (Some(orig), true) => format!("Edit Built-in: {}", format_profile_display_name(orig)),
            (Some(orig), false) => format!("Edit Profile: {orig}"),
            (None, _) => "New Custom Profile".to_owned(),
        };
        let kelvin_color = theme::kelvin_indicator_color(draft.kelvin as u16);
        let swatch_color: Hsla = Rgba {
            r: clamp_tint_channel(draft.tint_r),
            g: clamp_tint_channel(draft.tint_g),
            b: clamp_tint_channel(draft.tint_b),
            a: 1.0,
        }
        .into();

        let (cancel_style, cancel_border) = icon_surface_variant(false, cx);
        // One accent-colored action (Save & Apply); plain Save uses the same
        // variant unselected so the footer does not carry two competing
        // accent buttons.
        let (save_style, save_border) = pill_button_variant(false, Some(theme::accent_cool()), cx);
        let (apply_style, apply_border) =
            pill_button_variant(false, Some(theme::status_green()), cx);
        let (install_icm_style, install_icm_border) =
            pill_button_variant(false, Some(theme::accent_cool()), cx);

        let advanced_targets = has_advanced_color_targets(status, config);
        let custom_key = if draft.tint_enabled {
            let sw = (f32::from(draft.software_brightness.clamp(10, 100)) / 100.0).clamp(0.1, 1.0);
            Some(CustomMhc2Key::from_state(
                [
                    clamp_tint_channel(draft.tint_r),
                    clamp_tint_channel(draft.tint_g),
                    clamp_tint_channel(draft.tint_b),
                ],
                sw,
            ))
        } else {
            None
        };
        let icm_installed = custom_key
            .map(|k| is_mhc2_profile_installed(&k.filename()))
            .unwrap_or(false);

        div()
            .p(theme::space_16())
            .rounded(theme::radius_panel())
            .bg(theme::bg_card())
            .border_1()
            .border_color(theme::accent_cool().opacity(0.65))
            .flex()
            .flex_col()
            .gap(theme::space_16())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(theme::space_8())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(theme::space_8())
                            .child(
                                div()
                                    .text_sm()
                                    .font_semibold()
                                    .text_color(theme::text_primary())
                                    .child(SharedString::from(title)),
                            )
                            .when(draft.original_name.is_some(), |this| {
                                this.child(small_tag("Editing", theme::text_primary()))
                            }),
                    )
                    .child(
                        Button::new("prof-editor-cancel")
                            .compact()
                            .xsmall()
                            .custom(cancel_style)
                            .border_1()
                            .border_color(cancel_border)
                            .icon(IconName::Close)
                            .label("Cancel")
                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                let tab = this.profiles_tab_mut();
                                tab.draft = None;
                                tab.feedback = None;
                                cx.notify();
                            })),
                    ),
            )
            // Name row
                    .child(if draft.is_builtin {
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(theme::space_8())
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme::text_secondary())
                                    .child("Built-in preset name is fixed; saving stores a custom override."),
                    )
                    .child(small_tag(
                        draft.original_name.clone().unwrap_or_default(),
                        theme::accent_cool(),
                    ))
                    .into_any_element()
            } else {
                div()
                    .flex()
                    .flex_col()
                    .gap(theme::space_4())
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme::text_muted())
                            .child("Profile Name (editing renames atomically and updates App Rules)"),
                    )
                    .child(Input::new(&self.name_input).xsmall())
                    .into_any_element()
            })
            // Color Temperature
            .child(slider_row(
                "Color Temperature",
                format!("{}K", draft.kelvin),
                kelvin_color,
                &self.kelvin_slider,
                if draft.tint_enabled {
                    Some("Replaced by Custom Tint RGB when enabled")
                } else {
                    None
                },
            ))
            // Software Brightness
            .child(slider_row(
                "Software Brightness (10%–100%)",
                format!("{}%", draft.software_brightness),
                theme::text_primary(),
                &self.sw_brightness_slider,
                None,
            ))
            // Optional Hardware Brightness
            .child(
                div()
                    .p(theme::space_8())
                    .rounded(theme::radius_card())
                    .bg(theme::bg_elevated())
                    .border_1()
                    .border_color(theme::border_hairline())
                    .flex()
                    .flex_col()
                    .gap(theme::space_8())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(1.0))
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_semibold()
                                            .text_color(theme::text_primary())
                                            .child("Hardware Brightness (Optional)"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme::text_muted())
                                            .child(if draft.hw_enabled {
                                                format!(
                                                    "Applies DDC/CI / WMI backlight: {}%",
                                                    draft.hw_brightness
                                                )
                                            } else {
                                                "Leaves panel backlight unchanged".to_owned()
                                            }),
                                    ),
                            )
                            .child(
                                Switch::new("prof-hw-toggle")
                                    .checked(draft.hw_enabled)
                                    .with_size(Size::Small)
                                    .color(theme::accent_cool())
                                    .on_change(cx.listener(|this, checked: &bool, _window, cx| {
                                        if let Some(d) = this.profiles_tab_mut().draft.as_mut() {
                                            d.hw_enabled = *checked;
                                            cx.notify();
                                        }
                                    })),
                            ),
                    )
                    .when(draft.hw_enabled, |this| {
                        this.child(slider_with_wheel(
                            &self.hw_brightness_slider,
                            false,
                            Slider::new(&self.hw_brightness_slider)
                                .horizontal()
                                .bg(theme::accent_cool())
                                .text_color(theme::text_primary()),
                        ))
                    }),
            )
            // Optional Custom Tint RGB
            .child(
                div()
                    .p(theme::space_8())
                    .rounded(theme::radius_card())
                    .bg(theme::bg_elevated())
                    .border_1()
                    .border_color(theme::border_hairline())
                    .flex()
                    .flex_col()
                    .gap(theme::space_8())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(theme::space_8())
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(theme::space_8())
                                    .child(
                                        div()
                                            .size(px(14.0))
                                            .rounded(theme::radius_small())
                                            .bg(swatch_color)
                                            .border_1()
                                            .border_color(theme::border_strong()),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap(px(1.0))
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_semibold()
                                                    .text_color(theme::text_primary())
                                                    .child("Custom Tint RGB (0.0–1.0)"),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(theme::text_muted())
                                                    .child(if draft.tint_enabled {
                                                        format!(
                                                            "R {:.2} • G {:.2} • B {:.2} (replaces Kelvin)",
                                                            draft.tint_r,
                                                            draft.tint_g,
                                                            draft.tint_b
                                                        )
                                                    } else {
                                                        "Uses Kelvin Color Temperature curve".to_owned()
                                                    }),
                                            ),
                                    ),
                            )
                            .child(
                                Switch::new("prof-tint-toggle")
                                    .checked(draft.tint_enabled)
                                    .with_size(Size::Small)
                                    .color(theme::accent_cool())
                                    .on_change(cx.listener(|this, checked: &bool, _window, cx| {
                                        if let Some(d) = this.profiles_tab_mut().draft.as_mut() {
                                            d.tint_enabled = *checked;
                                            cx.notify();
                                        }
                                    })),
                            ),
                    )
                    .when(draft.tint_enabled, |this| {
                        this.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(theme::space_8())
                                .child(tint_channel_row(
                                    "Red",
                                    draft.tint_r,
                                    theme::status_alert(),
                                    &self.tint_r_slider,
                                ))
                                .child(tint_channel_row(
                                    "Green",
                                    draft.tint_g,
                                    theme::status_green(),
                                    &self.tint_g_slider,
                                ))
                                .child(tint_channel_row(
                                    "Blue",
                                    draft.tint_b,
                                    theme::accent_cool(),
                                    &self.tint_b_slider,
                                ))
                                .when(advanced_targets, |inner| {
                                    if let Some(key) = custom_key {
                                        let filename = key.filename();
                                        if icm_installed {
                                            inner.child(
                                                div()
                                                    .text_xs()
                                                    .text_color(theme::status_green())
                                                    .child(format!("HDR/ACM custom .icm ready: {filename}")),
                                            )
                                        } else {
                                            inner.child(
                                                div()
                                                    .p(theme::space_8())
                                                    .rounded(theme::radius_small())
                                                    .bg(theme::bg_elevated())
                                                    .border_1()
                                                    .border_color(theme::status_alert().opacity(0.6))
                                                    .flex()
                                                    .items_center()
                                                    .justify_between()
                                                    .gap(theme::space_8())
                                                    .child(
                                                        div()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .text_xs()
                                                            .text_color(theme::text_primary())
                                                            .child(format!(
                                                                "HDR/ACM display detected: {filename} not yet installed (saving prompts UAC install)."
                                                            )),
                                                    )
                                                    .child(
                                                        Button::new("prof-install-icm")
                                                            .compact()
                                                            .xsmall()
                                                            .custom(install_icm_style)
                                                            .border_1()
                                                            .border_color(install_icm_border)
                                                            .label(if uac_in_progress {
                                                                "Authorizing..."
                                                            } else {
                                                                "Install .icm"
                                                            })
                                                            .disabled(uac_in_progress)
                                                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                                                Self::install_draft_custom_mhc2(this, cx);
                                                            })),
                                                    ),
                                            )
                                        }
                                    } else {
                                        inner
                                    }
                                }),
                        )
                    }),
            )
            // Save / Save & Apply footer
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(theme::space_8())
                    .child(
                        Button::new("prof-save-only")
                            .compact()
                            .small()
                            .custom(save_style)
                            .border_1()
                            .border_color(save_border)
                            .icon(IconName::Check)
                            .label("Save Profile")
                            .disabled(config.is_none())
                            .on_click(cx.listener(|this, _ev, window, cx| {
                                Self::save_draft_action(this, false, window, cx);
                            })),
                    )
                    .child(
                        Button::new("prof-save-apply")
                            .compact()
                            .small()
                            .custom(apply_style)
                            .border_1()
                            .border_color(apply_border)
                            .icon(IconName::Play)
                            .label("Save & Apply")
                            .disabled(config.is_none() || status.is_none())
                            .on_click(cx.listener(|this, _ev, window, cx| {
                                Self::save_draft_action(this, true, window, cx);
                            })),
                    ),
            )
    }

    fn render_app_rules_card<V: ProfilesTabHost>(
        &self,
        status: Option<&DaemonStatus>,
        config: Option<&LumosConfig>,
        running_apps: &[String],
        cx: &mut Context<V>,
    ) -> impl IntoElement {
        let targets = available_rule_targets(config);
        let pause_fullscreen = config.is_some_and(|c| c.automation.pause_on_fullscreen);
        let rules = config.map(|c| c.app_rules.as_slice()).unwrap_or(&[]);
        let active_proc = status.and_then(active_app_rule_process);

        let (add_style, add_border) = pill_button_variant(false, Some(theme::accent_cool()), cx);
        let (scan_style, scan_border) = icon_surface_variant(false, cx);

        let pending_target_pills: Vec<_> = targets
            .iter()
            .enumerate()
            .map(|(ix, target)| {
                let selected = &self.pending_rule_target == target;
                // Pause is a warning-adjacent state, profiles stay cool-accent;
                // warm is reserved for temperature semantics.
                let accent = match target {
                    AppRuleTarget::Pause => Some(theme::status_alert()),
                    AppRuleTarget::Profile(_) => Some(theme::accent_cool()),
                };
                let (st, bd) = pill_button_variant(selected, accent, cx);
                let next_target = target.clone();
                Button::new(("pending-rule-target", ix))
                    .compact()
                    .xsmall()
                    .custom(st)
                    .border_1()
                    .border_color(bd)
                    .label(format_rule_target_label(target))
                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                        this.profiles_tab_mut().pending_rule_target = next_target.clone();
                        cx.notify();
                    }))
            })
            .collect();

        let running_chips: Vec<_> = running_apps
            .iter()
            .filter(|app| {
                !rules
                    .iter()
                    .any(|r| r.process_name.eq_ignore_ascii_case(app))
            })
            .take(10)
            .enumerate()
            .map(|(ix, exe)| {
                let exe_name = exe.clone();
                let (st, bd) = pill_button_variant(false, None, cx);
                Button::new(("dash-running-app", ix))
                    .compact()
                    .xsmall()
                    .custom(st)
                    .border_1()
                    .border_color(bd)
                    .icon(IconName::Plus)
                    .label(exe.clone())
                    .disabled(config.is_none())
                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                        Self::add_running_app_rule(this, &exe_name, cx);
                    }))
            })
            .collect();

        let rule_rows: Vec<_> = rules
            .iter()
            .enumerate()
            .map(|(idx, rule)| {
                let current_target = app_rule_target_from_rule(rule);
                let is_pause = matches!(current_target, AppRuleTarget::Pause);
                let is_expanded = self
                    .expanded_rule_exe
                    .as_deref()
                    .is_some_and(|e| e.eq_ignore_ascii_case(&rule.process_name));
                let is_matched = active_proc
                    .as_deref()
                    .is_some_and(|p| p.eq_ignore_ascii_case(&rule.process_name));

                let (bind_style, bind_border) = pill_button_variant(
                    is_expanded,
                    Some(if is_pause {
                        theme::status_alert()
                    } else {
                        theme::accent_cool()
                    }),
                    cx,
                );
                let (del_style, del_border) = icon_surface_variant(false, cx);
                let exe_for_expand = rule.process_name.clone();
                let exe_for_delete = rule.process_name.clone();

                let rebind_pills: Vec<_> = if is_expanded {
                    targets
                        .iter()
                        .enumerate()
                        .map(|(t_idx, target)| {
                            let selected = &current_target == target;
                            let accent = match target {
                                AppRuleTarget::Pause => Some(theme::status_alert()),
                                AppRuleTarget::Profile(_) => Some(theme::accent_cool()),
                            };
                            let (st, bd) = pill_button_variant(selected, accent, cx);
                            let exe_clone = rule.process_name.clone();
                            let tgt_clone = target.clone();
                            Button::new(("rebind-target", idx * 100 + t_idx))
                                .compact()
                                .xsmall()
                                .custom(st)
                                .border_1()
                                .border_color(bd)
                                .label(format_rule_target_label(target))
                                .disabled(config.is_none())
                                .on_click(cx.listener(move |this, _ev, _window, cx| {
                                    Self::rebind_existing_rule(this, &exe_clone, &tgt_clone, cx);
                                }))
                        })
                        .collect()
                } else {
                    Vec::new()
                };

                div()
                    .p(theme::space_8())
                    .rounded(theme::radius_card())
                    .bg(if is_matched {
                        theme::bg_active_surface()
                    } else {
                        theme::bg_elevated()
                    })
                    .border_1()
                    .border_color(if is_matched {
                        theme::status_green().opacity(0.6)
                    } else {
                        theme::border_hairline()
                    })
                    .flex()
                    .flex_col()
                    .gap(theme::space_8())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(theme::space_8())
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(theme::space_8())
                                    .min_w_0()
                                    .flex_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_semibold()
                                            .text_color(theme::text_primary())
                                            .truncate()
                                            .child(SharedString::from(rule.process_name.clone())),
                                    )
                                    .when(is_matched, |this| {
                                        this.child(small_tag("Focused", theme::status_green()))
                                    }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(theme::space_4())
                                    .child(
                                        Button::new(("rule-bind-btn", idx))
                                            .compact()
                                            .xsmall()
                                            .custom(bind_style)
                                            .border_1()
                                            .border_color(bind_border)
                                            .icon(if is_expanded {
                                                IconName::ChevronUp
                                            } else {
                                                IconName::ChevronDown
                                            })
                                            .label(format_rule_target_label(&current_target))
                                            .disabled(config.is_none())
                                            .on_click(cx.listener(
                                                move |this, _ev, _window, cx| {
                                                    let tab = this.profiles_tab_mut();
                                                    if tab.expanded_rule_exe.as_deref().is_some_and(
                                                        |e| e.eq_ignore_ascii_case(&exe_for_expand),
                                                    ) {
                                                        tab.expanded_rule_exe = None;
                                                    } else {
                                                        tab.expanded_rule_exe =
                                                            Some(exe_for_expand.clone());
                                                    }
                                                    cx.notify();
                                                },
                                            )),
                                    )
                                    .child(
                                        Button::new(("rule-del-btn", idx))
                                            .compact()
                                            .xsmall()
                                            .custom(del_style)
                                            .border_1()
                                            .border_color(del_border)
                                            .icon(IconName::Delete)
                                            .accessibility_label("Remove Rule")
                                            .tooltip("Remove Rule")
                                            .disabled(config.is_none())
                                            .on_click(cx.listener(
                                                move |this, _ev, _window, cx| {
                                                    Self::remove_rule_action(
                                                        this,
                                                        &exe_for_delete,
                                                        cx,
                                                    );
                                                },
                                            )),
                                    ),
                            ),
                    )
                    .when(is_expanded, |this| {
                        this.child(
                            div()
                                .pt(theme::space_4())
                                .border_t_1()
                                .border_color(theme::border_hairline())
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap(theme::space_4())
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme::text_muted())
                                        .child("Bind to:"),
                                )
                                .children(rebind_pills),
                        )
                    })
            })
            .collect();

        div()
            .p(theme::space_16())
            .rounded(theme::radius_panel())
            .bg(theme::bg_card())
            .border_1()
            .border_color(theme::border_hairline())
            .flex()
            .flex_col()
            .gap(theme::space_16())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(theme::space_8())
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(theme::space_4())
                            .child(
                                div()
                                    .text_sm()
                                    .font_semibold()
                                    .text_color(theme::text_primary())
                                    .child("Global App Rules"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme::text_muted())
                                    .child("Bind foreground executables globally to Pause or any built-in/custom Preset Profile."),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(theme::space_8())
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(theme::space_8())
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme::text_muted())
                                            .child("Pause Fullscreen"),
                                    )
                                    .child(
                                        Switch::new("dash-fullscreen-pause")
                                            .checked(pause_fullscreen)
                                            .disabled(config.is_none())
                                            .with_size(Size::Small)
                                            .color(theme::accent_cool())
                                            .on_change(cx.listener(
                                                |this, checked: &bool, _window, cx| {
                                                    this.shared_state().read(cx).send_ipc(
                                                        UiCommand::UpdateConfig(
                                                            UpdateConfigParams {
                                                                patch: build_pause_on_fullscreen_patch(
                                                                    *checked,
                                                                ),
                                                            },
                                                        ),
                                                    );
                                                    cx.notify();
                                                },
                                            )),
                                    ),
                            )
                            .child(
                                Button::new("dash-scan-apps")
                                    .compact()
                                    .xsmall()
                                    .custom(scan_style)
                                    .border_1()
                                    .border_color(scan_border)
                                    .icon(IconName::RefreshCw)
                                    .label("Scan")
                                    .on_click(cx.listener(|this, _ev, _window, cx| {
                                        this.shared_state().update(cx, |s, cx| {
                                            s.refresh_local_system_state(cx);
                                        });
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            // Add rule bar
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(theme::space_8())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&self.app_rule_input).xsmall().cleanable(true)),
                    )
                    .child(
                        Button::new("dash-add-app-rule")
                            .compact()
                            .small()
                            .custom(add_style)
                            .border_1()
                            .border_color(add_border)
                            .icon(IconName::Plus)
                            .label("Add Rule")
                            .disabled(config.is_none())
                            .on_click(cx.listener(|this, _ev, window, cx| {
                                Self::add_rule_from_input(this, window, cx);
                            })),
                    ),
            )
            // Target selector for new rules / quick-add
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(theme::space_4())
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme::text_muted())
                            .child("Target for new rule:"),
                    )
                    .children(pending_target_pills),
            )
            // Running apps scan chips
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(theme::space_4())
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme::text_muted())
                            .child("Running desktop apps (click to add with selected target):"),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap(theme::space_4())
                            .when(running_chips.is_empty(), |this| {
                                this.child(
                                    div()
                                        .text_xs()
                                        .text_color(theme::text_muted())
                                        .child("No unruled desktop windows detected — click Scan to refresh."),
                                )
                            })
                            .children(running_chips),
                    ),
            )
            // Configured rules list
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(theme::space_8())
                    .when(rule_rows.is_empty(), |this| {
                        this.child(
                            div()
                                .text_xs()
                                .text_color(theme::text_muted())
                                .child("No App Rules configured yet."),
                        )
                    })
                    .children(rule_rows),
            )
    }
}

fn render_notice_banner(msg: &str, is_err: bool) -> impl IntoElement {
    let accent = if is_err {
        theme::status_alert()
    } else {
        theme::status_green()
    };
    // Semantic fill + matching hairline + accent text: readable in both
    // modes without relying on color alone (the message is explicit text).
    div()
        .px(theme::space_12())
        .py(theme::space_8())
        .rounded(theme::radius_card())
        .bg(accent.opacity(0.10))
        .border_1()
        .border_color(accent.opacity(0.45))
        .text_xs()
        .text_color(theme::text_primary())
        .child(SharedString::from(msg.to_owned()))
}

fn small_tag(text: impl Into<SharedString>, color: Hsla) -> impl IntoElement {
    div()
        .px(theme::space_8())
        .py(px(1.0))
        .rounded(theme::radius_small())
        .bg(theme::bg_canvas())
        .border_1()
        .border_color(theme::border_hairline())
        .text_size(px(10.0))
        .font_semibold()
        .text_color(color)
        .child(text.into())
}

fn slider_row(
    label: &'static str,
    readout: String,
    accent: Hsla,
    state: &Entity<SliderState>,
    hint: Option<&'static str>,
) -> impl IntoElement {
    div()
        .p(theme::space_8())
        .rounded(theme::radius_card())
        .bg(theme::bg_elevated())
        .border_1()
        .border_color(theme::border_hairline())
        .flex()
        .flex_col()
        .gap(theme::space_8())
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_xs()
                        .font_semibold()
                        .text_color(theme::text_primary())
                        .child(label),
                )
                .child(
                    div()
                        .text_xs()
                        .font_semibold()
                        .text_color(accent)
                        .child(SharedString::from(readout)),
                ),
        )
        .child(slider_with_wheel(
            state,
            false,
            Slider::new(state)
                .horizontal()
                .bg(accent)
                .text_color(theme::text_primary()),
        ))
        .when_some(hint, |this, h| {
            this.child(div().text_xs().text_color(theme::text_muted()).child(h))
        })
}

fn tint_channel_row(
    label: &'static str,
    value: f32,
    accent: Hsla,
    state: &Entity<SliderState>,
) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .gap(theme::space_8())
        .child(
            div()
                .w(px(38.0))
                .text_xs()
                .text_color(theme::text_secondary())
                .child(label),
        )
        .child(
            div().flex_1().min_w_0().child(slider_with_wheel(
                state,
                false,
                Slider::new(state)
                    .horizontal()
                    .bg(accent)
                    .text_color(theme::text_primary()),
            )),
        )
        .child(
            div()
                .w(px(34.0))
                .text_xs()
                .font_semibold()
                .text_color(accent)
                .child(format!("{value:.2}")),
        )
}

#[cfg(test)]
mod tests {
    use lumos_core::schedule::SolarPhase;
    use lumos_core::state::OverrideSource;

    use super::*;

    fn sample_status(active_source: OverrideSource) -> DaemonStatus {
        DaemonStatus {
            version: "0.2.0".to_owned(),
            active_source,
            solar_phase: SolarPhase::Day,
            next_event: None,
            pause_remaining_secs: None,
            timed_profile_name: None,
            timed_profile_remaining_secs: None,
            extended_gamma_unlocked: true,
            hdr_profiles_installed: true,
            hotkey_errors: Default::default(),
            has_manual_offset: false,
            schedule_preview_active: false,
            grayscale_enabled: false,
            smart_lighting: lumos_core::ipc::SmartLightingStatus::default(),
            als: Default::default(),
            monitors: Vec::new(),
        }
    }

    #[test]
    fn profile_catalog_merges_builtins_overrides_custom_and_active_state() {
        let mut cfg = LumosConfig::default();
        // Default config's pre-seeded `darkroom` matches canonical default, so it is NOT overridden.
        assert!(!is_builtin_overridden(&cfg, "darkroom"));
        assert!(!any_builtin_overridden(&cfg));

        // Override `warm` and add custom `focus_warm` referenced by an AppRule.
        cfg.profiles.insert(
            "warm".to_owned(),
            ProfileConfig {
                kelvin: 2900,
                software_brightness: 88,
                hardware_brightness: Some(55),
                tint_rgb: None,
                hardware_rgb_gain: None,
                pinned_to_tray: false,
            },
        );
        cfg.profiles.insert(
            "focus_warm".to_owned(),
            ProfileConfig {
                kelvin: 3600,
                software_brightness: 85,
                hardware_brightness: None,
                tint_rgb: Some([1.0, 0.85, 0.7]),
                hardware_rgb_gain: None,
                pinned_to_tray: false,
            },
        );
        cfg.app_rules.push(AppRule {
            process_name: "Code.exe".to_owned(),
            action: AppRuleAction::Profile,
            profile_name: Some("focus_warm".to_owned()),
        });

        assert!(is_builtin_overridden(&cfg, "warm"));
        assert!(any_builtin_overridden(&cfg));

        let status = sample_status(OverrideSource::ManualProfile {
            name: "focus_warm".to_owned(),
        });
        let catalog = build_profile_catalog(Some(&cfg), Some(&status));
        // Twelve canonical built-ins (#57) followed by the one custom profile.
        assert_eq!(catalog.len(), 13);

        assert_eq!(catalog[0].name, "warm");
        assert!(catalog[0].is_builtin);
        assert!(catalog[0].is_overridden);
        assert_eq!(catalog[0].config.kelvin, 2900);
        assert!(!catalog[0].is_active);

        assert_eq!(catalog[2].name, "darkroom");
        assert!(catalog[2].is_builtin);
        assert!(!catalog[2].is_overridden);

        let custom = &catalog[12];
        assert_eq!(custom.name, "focus_warm");
        assert!(!custom.is_builtin);
        assert!(!custom.is_overridden);
        assert!(custom.is_active);
        assert_eq!(custom.referencing_apps, vec!["Code.exe".to_owned()]);
    }

    fn apply_rfc7396_for_test(cfg: &LumosConfig, patch: &Value) -> LumosConfig {
        fn merge(target: &mut Value, patch: &Value) {
            match (target, patch) {
                (Value::Object(t), Value::Object(p)) => {
                    for (k, v) in p {
                        if v.is_null() {
                            t.remove(k);
                        } else if let Some(ex) = t.get_mut(k)
                            && ex.is_object()
                            && v.is_object()
                        {
                            merge(ex, v);
                        } else {
                            t.insert(k.clone(), v.clone());
                        }
                    }
                }
                (slot, val) => *slot = val.clone(),
            }
        }
        let mut base = serde_json::to_value(cfg).unwrap();
        merge(&mut base, patch);
        let next: LumosConfig = serde_json::from_value(base).unwrap();
        next.validate().expect("patched config must validate");
        next
    }

    #[test]
    fn profile_pinned_toggle_patch_sets_and_clears_the_tray_pin() {
        let mut cfg = LumosConfig::default();
        cfg.profiles.insert(
            "Focus".to_owned(),
            ProfileConfig {
                kelvin: 3600,
                software_brightness: 85,
                hardware_brightness: None,
                tint_rgb: None,
                hardware_rgb_gain: None,
                pinned_to_tray: false,
            },
        );

        let pin = profile_pinned_toggle_patch(&cfg, "focus", true).expect("pin patch");
        assert_eq!(
            pin,
            serde_json::json!({ "profiles": { "Focus": { "pinned_to_tray": true } } })
        );
        assert_eq!(profile_pinned_toggle_patch(&cfg, "focus", false), None);
        assert_eq!(profile_pinned_toggle_patch(&cfg, "nope", true), None);

        // Built-in without a stored entry materializes its resolved profile.
        let builtin_pin = profile_pinned_toggle_patch(&cfg, "warm", true).expect("builtin pin");
        assert_eq!(builtin_pin["profiles"]["warm"]["pinned_to_tray"], true);
        assert_eq!(builtin_pin["profiles"]["warm"]["kelvin"], 3200);
    }

    #[test]
    fn profile_crud_patches_handle_create_edit_rename_delete_protection_and_restore_defaults() {
        let mut cfg = LumosConfig::default();

        // Reject empty, reserved built-in, and `auto` names for new custom profiles.
        let bad_empty = ProfileEditorDraft {
            original_name: None,
            name_input: "   ".to_owned(),
            is_builtin: false,
            kelvin: 3500,
            software_brightness: 85,
            hw_enabled: false,
            hw_brightness: 50,
            tint_enabled: false,
            tint_r: 1.0,
            tint_g: 0.9,
            tint_b: 0.8,
        };
        assert!(validate_profile_draft(&bad_empty, &cfg).is_err());

        let bad_builtin = ProfileEditorDraft {
            name_input: "Warm".to_owned(),
            ..bad_empty.clone()
        };
        assert!(validate_profile_draft(&bad_builtin, &cfg).is_err());

        let bad_auto = ProfileEditorDraft {
            name_input: "Auto".to_owned(),
            ..bad_empty.clone()
        };
        assert!(validate_profile_draft(&bad_auto, &cfg).is_err());

        // 1. Create custom profile with optional HW brightness and tint_rgb.
        let create_draft = ProfileEditorDraft {
            name_input: "focus_warm".to_owned(),
            hw_enabled: true,
            hw_brightness: 72,
            tint_enabled: true,
            tint_r: 1.0,
            tint_g: 0.85,
            tint_b: 0.70,
            ..bad_empty
        };
        let (created_name, created_prof) =
            validate_profile_draft(&create_draft, &cfg).expect("valid create");
        assert_eq!(created_name, "focus_warm");
        assert!(!created_prof.pinned_to_tray);
        let patch = build_save_profile_patch(&cfg, None, &created_name, &created_prof);
        cfg = apply_rfc7396_for_test(&cfg, &patch);
        assert_eq!(cfg.profiles["focus_warm"].hardware_brightness, Some(72));
        assert_eq!(cfg.profiles["focus_warm"].tint_rgb, Some([1.0, 0.85, 0.70]));

        // Bind an AppRule to `focus_warm`.
        cfg.app_rules.push(AppRule {
            process_name: "Code.exe".to_owned(),
            action: AppRuleAction::Profile,
            profile_name: Some("focus_warm".to_owned()),
        });

        // Pinning survives draft edits/renames (draft save must not unpin).
        cfg.profiles
            .get_mut("focus_warm")
            .expect("focus_warm entry")
            .pinned_to_tray = true;

        // 2. Deletion protection blocks deleting `focus_warm` with referencing exe in error message.
        let del_err = build_delete_profile_patch(&cfg, "focus_warm").unwrap_err();
        assert!(del_err.contains("Code.exe"), "unexpected msg: {del_err}");

        // 3. Atomic rename updates `profiles` key and repoints referencing `app_rules`,
        //    while clearing optional `hardware_brightness` and `tint_rgb` back to None.
        let rename_draft = ProfileEditorDraft {
            original_name: Some("focus_warm".to_owned()),
            name_input: "coding_night".to_owned(),
            is_builtin: false,
            kelvin: 3200,
            software_brightness: 80,
            hw_enabled: false,
            hw_brightness: 72,
            tint_enabled: false,
            tint_r: 1.0,
            tint_g: 0.85,
            tint_b: 0.70,
        };
        let (renamed_name, renamed_prof) =
            validate_profile_draft(&rename_draft, &cfg).expect("valid rename");
        assert!(renamed_prof.pinned_to_tray);
        let rename_patch = build_save_profile_patch(
            &cfg,
            rename_draft.original_name.as_deref(),
            &renamed_name,
            &renamed_prof,
        );
        cfg = apply_rfc7396_for_test(&cfg, &rename_patch);
        assert!(!cfg.profiles.contains_key("focus_warm"));
        assert!(cfg.profiles["coding_night"].pinned_to_tray);
        assert_eq!(cfg.profiles["coding_night"].kelvin, 3200);
        assert_eq!(cfg.profiles["coding_night"].hardware_brightness, None);
        assert_eq!(cfg.profiles["coding_night"].tint_rgb, None);
        assert_eq!(
            cfg.app_rules[0].profile_name.as_deref(),
            Some("coding_night")
        );

        // Unbind rule -> deletion now succeeds cleanly.
        cfg.app_rules.clear();
        // Case-only rename (`coding_night` -> `Coding_Night`) is allowed and cleans old key.
        let case_draft = ProfileEditorDraft {
            original_name: Some("coding_night".to_owned()),
            name_input: "Coding_Night".to_owned(),
            ..rename_draft
        };
        let (case_name, case_prof) =
            validate_profile_draft(&case_draft, &cfg).expect("case rename");
        assert_eq!(case_name, "Coding_Night");
        let case_patch = build_save_profile_patch(
            &cfg,
            case_draft.original_name.as_deref(),
            &case_name,
            &case_prof,
        );
        cfg = apply_rfc7396_for_test(&cfg, &case_patch);
        assert!(!cfg.profiles.contains_key("coding_night"));
        assert!(cfg.profiles.contains_key("Coding_Night"));
        assert!(cfg.profiles["Coding_Night"].pinned_to_tray);

        let del_patch = build_delete_profile_patch(&cfg, "Coding_Night").expect("can delete");
        cfg = apply_rfc7396_for_test(&cfg, &del_patch);
        assert!(!cfg.profiles.contains_key("Coding_Night"));

        // 4. Built-in overrides + Restore defaults (individual and all) preserve custom profiles.
        let warm_override = ProfileEditorDraft {
            original_name: Some("warm".to_owned()),
            name_input: "warm".to_owned(),
            is_builtin: true,
            kelvin: 2800,
            software_brightness: 92,
            hw_enabled: true,
            hw_brightness: 60,
            tint_enabled: false,
            tint_r: 1.0,
            tint_g: 1.0,
            tint_b: 1.0,
        };
        let (w_name, w_prof) = validate_profile_draft(&warm_override, &cfg).unwrap();
        let w_patch = build_save_profile_patch(&cfg, Some("warm"), &w_name, &w_prof);
        cfg = apply_rfc7396_for_test(&cfg, &w_patch);

        let dark_patch = build_save_profile_patch(
            &cfg,
            Some("darkroom"),
            "darkroom",
            &ProfileConfig {
                kelvin: 2100,
                software_brightness: 70,
                hardware_brightness: Some(20),
                tint_rgb: Some([1.0, 0.2, 0.1]),
                hardware_rgb_gain: None,
                pinned_to_tray: false,
            },
        );
        cfg = apply_rfc7396_for_test(&cfg, &dark_patch);

        // Add custom profile that must survive Restore All Defaults.
        let keep_patch = build_save_profile_patch(
            &cfg,
            None,
            "my_custom",
            &ProfileConfig {
                kelvin: 4500,
                software_brightness: 95,
                hardware_brightness: None,
                tint_rgb: None,
                hardware_rgb_gain: None,
                pinned_to_tray: false,
            },
        );
        cfg = apply_rfc7396_for_test(&cfg, &keep_patch);

        // Per-built-in restore clears `warm` only.
        let restore_warm =
            build_restore_builtin_profile_patch(&cfg, "warm").expect("warm overridden");
        cfg = apply_rfc7396_for_test(&cfg, &restore_warm);
        assert!(!is_builtin_overridden(&cfg, "warm"));
        assert!(is_builtin_overridden(&cfg, "darkroom"));
        assert!(cfg.profiles.contains_key("my_custom"));
        assert_eq!(
            build_restore_builtin_profile_patch(&cfg, "warm"),
            None,
            "already at default"
        );

        // Restore all clears remaining overridden built-ins while preserving `my_custom`.
        let restore_all = build_restore_all_builtins_patch(&cfg).expect("darkroom overridden");
        cfg = apply_rfc7396_for_test(&cfg, &restore_all);
        assert!(!any_builtin_overridden(&cfg));
        assert_eq!(
            cfg.resolve_profile("darkroom"),
            default_builtin_profile("darkroom")
        );
        assert!(cfg.profiles.contains_key("my_custom"));
        assert_eq!(build_restore_all_builtins_patch(&cfg), None);
    }

    #[test]
    fn global_app_rule_binding_and_custom_hdr_icm_prompt_detection() {
        use lumos_core::config::{CustomTintConfig, MonitorConfig};
        use lumos_core::ipc::{ColorBackendKind, MonitorStatus};

        let mut cfg = LumosConfig::default();
        cfg.profiles.insert(
            "focus_warm".to_owned(),
            ProfileConfig {
                kelvin: 3600,
                software_brightness: 85,
                hardware_brightness: None,
                tint_rgb: Some([1.0, 0.85, 0.70]),
                hardware_rgb_gain: None,
                pinned_to_tray: false,
            },
        );

        let targets = available_rule_targets(Some(&cfg));
        assert_eq!(
            targets,
            vec![
                AppRuleTarget::Pause,
                AppRuleTarget::Profile("warm".to_owned()),
                AppRuleTarget::Profile("reading".to_owned()),
                AppRuleTarget::Profile("darkroom".to_owned()),
                AppRuleTarget::Profile("movie".to_owned()),
                AppRuleTarget::Profile("neutral".to_owned()),
                AppRuleTarget::Profile("ember".to_owned()),
                AppRuleTarget::Profile("candle".to_owned()),
                AppRuleTarget::Profile("warm_incandescent".to_owned()),
                AppRuleTarget::Profile("incandescent".to_owned()),
                AppRuleTarget::Profile("halogen".to_owned()),
                AppRuleTarget::Profile("fluorescent".to_owned()),
                AppRuleTarget::Profile("sunlight".to_owned()),
                AppRuleTarget::Profile("focus_warm".to_owned()),
            ]
        );
        assert_eq!(format_rule_target_label(&AppRuleTarget::Pause), "Pause");
        assert_eq!(
            format_rule_target_label(&AppRuleTarget::Profile("darkroom".to_owned())),
            "Darkroom"
        );
        assert_eq!(
            format_rule_target_label(&AppRuleTarget::Profile("focus_warm".to_owned())),
            "focus_warm"
        );

        // Bind to custom profile, then rebind to built-in `reading`, then `Pause`.
        let rules = upsert_app_rule_target(
            &cfg.app_rules,
            r#""C:\Tools\Code""#,
            &AppRuleTarget::Profile("focus_warm".to_owned()),
            &cfg,
        )
        .expect("upsert focus_warm");
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].process_name, "code.exe");
        assert_eq!(
            app_rule_target_from_rule(&rules[0]),
            AppRuleTarget::Profile("focus_warm".to_owned())
        );

        let rules = set_existing_app_rule_target(
            &rules,
            "code.exe",
            &AppRuleTarget::Profile("reading".to_owned()),
            &cfg,
        )
        .expect("rebind reading");
        assert_eq!(rules[0].action, AppRuleAction::Profile);
        assert_eq!(rules[0].profile_name.as_deref(), Some("reading"));

        let rules = set_existing_app_rule_target(&rules, "code.exe", &AppRuleTarget::Pause, &cfg)
            .expect("rebind pause");
        assert_eq!(rules[0].action, AppRuleAction::Pause);
        assert_eq!(rules[0].profile_name, None);

        // Reject missing profile or empty exe.
        assert!(
            upsert_app_rule_target(
                &rules,
                "vlc.exe",
                &AppRuleTarget::Profile("missing_profile".to_owned()),
                &cfg,
            )
            .is_err()
        );
        assert!(upsert_app_rule_target(&rules, "  ", &AppRuleTarget::Pause, &cfg).is_err());

        // Custom HDR `.icm` prompt check:
        let tinted = &cfg.profiles["focus_warm"];
        let no_tint = ProfileConfig {
            tint_rgb: None,
            hardware_rgb_gain: None,
            ..tinted.clone()
        };
        let sdr_status = DaemonStatus {
            monitors: vec![MonitorStatus {
                id: "SDR_1".to_owned(),
                friendly_name: "SDR".to_owned(),
                is_primary: true,
                hdr_active: false,
                acm_active: false,
                supports_ddcci: false,
                supports_wmi_brightness: false,
                current_kelvin: 6500,
                software_brightness: 1.0,
                hardware_brightness: None,
                override_source: OverrideSource::Scheduled,
                active_backend: ColorBackendKind::Gdi,
                rgb_gain_capabilities: None,
                ddc_capabilities: None,
                hardware_contrast_percent: None,
                input_source: None,
                color_preset: None,
                hidden: false,
                connection_type: String::new(),
                bounds: lumos_core::ipc::MonitorBounds::default(),
                generic_vcp_features: Vec::new(),
                generic_vcp_values: Vec::new(),
                brightness_vcp: None,
                pause_remaining_secs: None,
                als_active: false,
                als_mapped_percent: None,
            }],
            ..sample_status(OverrideSource::Scheduled)
        };
        assert_eq!(
            custom_mhc2_key_needing_install_with(Some(&sdr_status), Some(&cfg), tinted, |_| false),
            None
        );

        let mut hdr_status = sdr_status.clone();
        hdr_status.monitors[0].hdr_active = true;
        hdr_status.monitors[0].active_backend = ColorBackendKind::Mhc2;
        assert_eq!(
            custom_mhc2_key_needing_install_with(Some(&hdr_status), Some(&cfg), &no_tint, |_| {
                false
            }),
            None
        );
        let expected_key = CustomMhc2Key::from_state([1.0, 0.85, 0.70], 0.85);
        assert_eq!(
            custom_mhc2_key_needing_install_with(Some(&hdr_status), Some(&cfg), tinted, |_| false),
            Some(expected_key)
        );
        assert_eq!(
            custom_mhc2_key_needing_install_with(Some(&hdr_status), Some(&cfg), tinted, |f| {
                f == expected_key.filename()
            }),
            None
        );

        // Explicit `BackendOverride::Mhc2` on SDR also triggers on-demand custom `.icm` check.
        let mut mhc2_cfg = cfg.clone();
        mhc2_cfg.monitors.insert(
            "SDR_1".to_owned(),
            MonitorConfig {
                friendly_name: "SDR".to_owned(),
                sync_with_master: true,
                kelvin_offset: 0,
                brightness_offset: 0,
                backend_override: BackendOverride::Mhc2,
                custom_tint: CustomTintConfig::default(),
                hardware_rgb_gain: lumos_core::color_backend::RgbGainPercent::NEUTRAL,
                ..MonitorConfig::default()
            },
        );
        assert_eq!(
            custom_mhc2_key_needing_install_with(
                Some(&sdr_status),
                Some(&mhc2_cfg),
                tinted,
                |_| false
            ),
            Some(expected_key)
        );

        // Coordinator composition: Monitor Custom Tint multiplies the profile tint and
        // brightness_offset shifts Software Brightness, so the needed key must differ
        // from the profile-only key ([1.0,0.85,0.70] @ 85% -> [0.9,0.68,0.35] @ 80%).
        let mut composed_cfg = mhc2_cfg.clone();
        let mon_cfg = composed_cfg.monitors.get_mut("SDR_1").expect("SDR_1 cfg");
        mon_cfg.brightness_offset = -5;
        mon_cfg.custom_tint = CustomTintConfig {
            enabled: true,
            r: 0.9,
            g: 0.8,
            b: 0.5,
        };
        let composed_key = custom_mhc2_key_needing_install_with(
            Some(&sdr_status),
            Some(&composed_cfg),
            tinted,
            |_| false,
        )
        .expect("composed custom key needed");
        assert_eq!(
            composed_key,
            CustomMhc2Key::from_state([0.9, 0.68, 0.35], 0.80)
        );
        assert_ne!(composed_key, expected_key);
    }
}
