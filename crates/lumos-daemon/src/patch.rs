//! RFC 7396 JSON Merge Patch application and validation for `update_config`.

use lumos_core::config::LumosConfig;
use lumos_core::ipc::{RPC_INVALID_PARAMS, RpcError};
use serde_json::Value;

/// Applies a JSON Merge Patch object to `current`, validates the resulting [`LumosConfig`],
/// and returns the new validated config without mutating `current` on error.
pub fn apply_config_patch(current: &LumosConfig, patch: &Value) -> Result<LumosConfig, RpcError> {
    if !patch.is_object() {
        return Err(RpcError {
            code: RPC_INVALID_PARAMS,
            message: "update_config patch must be a JSON object".to_string(),
            data: None,
        });
    }

    let mut base = serde_json::to_value(current).map_err(|e| RpcError {
        code: RPC_INVALID_PARAMS,
        message: format!("failed to serialize active config: {e}"),
        data: None,
    })?;

    merge_json_patch(&mut base, patch);

    let mut next: LumosConfig = serde_json::from_value(base).map_err(|e| RpcError {
        code: RPC_INVALID_PARAMS,
        message: format!("invalid config patch fields: {e}"),
        data: None,
    })?;

    // Secrets (skip_serializing) and Hue capability facts (runtime-only)
    // cannot ride the JSON merge patch; restore them from the current
    // config for surviving same-kind targets so selection patches never
    // drop a paired token (#90). Removed targets lose their token here.
    next.smart_lighting
        .preserve_secrets_and_capabilities(&current.smart_lighting);

    next.validate().map_err(|e| RpcError {
        code: RPC_INVALID_PARAMS,
        message: format!("config validation failed: {e}"),
        data: None,
    })?;

    Ok(next)
}

fn merge_json_patch(target: &mut Value, patch: &Value) {
    match (target, patch) {
        (Value::Object(target_map), Value::Object(patch_map)) => {
            for (k, v) in patch_map {
                if v.is_null() {
                    target_map.remove(k);
                } else if let Some(existing) = target_map.get_mut(k)
                    && existing.is_object()
                    && v.is_object()
                {
                    merge_json_patch(existing, v);
                } else {
                    target_map.insert(k.clone(), v.clone());
                }
            }
        }
        (target_slot, patch_val) => {
            *target_slot = patch_val.clone();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hue_selection_patch_preserves_paired_token_and_capabilities() {
        let mut base: LumosConfig = LumosConfig::from_toml_str(
            r#"
schema_version = 1
[smart_lighting]
enabled = true
[smart_lighting.targets.bridge]
kind = "hue"
name = "bridge"
host = "192.168.1.10"
api_user_token = "paired-token"
"#,
        )
        .expect("base config parses");
        if let lumos_core::smart_lighting::SmartTargetConfig::Hue(t) =
            base.smart_lighting.targets.get_mut("bridge").unwrap()
        {
            t.capabilities.insert(
                "1".to_string(),
                lumos_core::smart_lighting::HueLightRuntime {
                    name: "Desk".to_string(),
                    light_type: "Extended color light".to_string(),
                    modelid: "LCT001".to_string(),
                    reachable: true,
                    capability:
                        lumos_core::smart_lighting::SmartLightCapability::ColorTemperature {
                            mirek_min: 200,
                            mirek_max: 400,
                        },
                },
            );
        }

        let patched = apply_config_patch(
            &base,
            &serde_json::json!({
                "smart_lighting": {
                    "targets": {
                        "bridge": {
                            "lights": [{ "id": "1", "enabled": true }]
                        }
                    }
                }
            }),
        )
        .expect("selection patch applies");

        let lumos_core::smart_lighting::SmartTargetConfig::Hue(t) =
            &patched.smart_lighting.targets["bridge"]
        else {
            panic!("expected hue target");
        };
        assert_eq!(
            t.api_user_token, "paired-token",
            "token survives the patch path"
        );
        assert_eq!(t.lights.len(), 1, "positive inclusion selection persisted");
        assert_eq!(t.lights[0].id, "1");
        assert!(t.lights[0].enabled);
        assert_eq!(t.capabilities.len(), 1, "runtime facts survive the patch");
        // And the patched config still round-trips the token to disk.
        let toml = patched.to_toml_string().expect("serialize");
        assert!(toml.contains("paired-token"));
    }

    #[test]
    fn merge_patch_updates_nested_fields_and_clears_optional_keys() {
        let mut base = LumosConfig::default();
        base.schedule.latitude = Some(14.2783);
        base.schedule.longitude = Some(121.4150);

        let patched = apply_config_patch(
            &base,
            &serde_json::json!({
                "schedule": {
                    "night_kelvin": 2700,
                    "mode": "manual",
                    "latitude": null,
                    "longitude": null
                },
                "general": {
                    "autostart": false
                }
            }),
        )
        .expect("valid patch");

        assert_eq!(patched.schedule.night_kelvin, 2700);
        assert_eq!(
            patched.schedule.mode,
            lumos_core::config::ScheduleMode::Manual
        );
        assert_eq!(patched.schedule.latitude, None);
        assert_eq!(patched.schedule.longitude, None);
        assert!(!patched.general.autostart);
        // Unpatched fields remain intact
        assert_eq!(patched.schedule.day_kelvin, base.schedule.day_kelvin);
    }

    #[test]
    fn reset_all_patch_applied_through_merge_equals_default_config() {
        let mut base = LumosConfig::default();
        base.general.autostart = false;
        base.schedule.mode = lumos_core::config::ScheduleMode::Manual;
        base.schedule.latitude = Some(14.2783);
        base.schedule.longitude = Some(121.4150);
        base.hotkeys.toggle_pause = "Ctrl+Shift+F9".to_string();
        base.profiles.insert(
            "custom".to_string(),
            lumos_core::config::ProfileConfig {
                kelvin: 3600,
                software_brightness: 85,
                hardware_brightness: Some(70),
                tint_rgb: Some([1.0, 0.85, 0.7]),
                hardware_rgb_gain: None,
                pinned_to_tray: false,
            },
        );
        base.profiles.insert(
            "darkroom".to_string(),
            lumos_core::config::ProfileConfig {
                kelvin: 2900,
                software_brightness: 80,
                hardware_brightness: None,
                tint_rgb: None,
                hardware_rgb_gain: None,
                pinned_to_tray: false,
            },
        );
        base.monitors.insert(
            "M1".to_string(),
            lumos_core::config::MonitorConfig {
                friendly_name: "Primary".to_string(),
                sync_with_master: false,
                kelvin_offset: 300,
                ..lumos_core::config::MonitorConfig::default()
            },
        );
        base.app_rules.push(lumos_core::config::AppRule {
            process_name: "Code.exe".to_string(),
            action: lumos_core::config::AppRuleAction::Profile,
            profile_name: Some("custom".to_string()),
        });

        let patch = lumos_core::config_intent::build_reset_all_patch(&base);
        let reset = apply_config_patch(&base, &patch).expect("reset patch must validate");
        assert_eq!(reset, LumosConfig::default());
    }

    #[test]
    fn merge_patch_rejects_invalid_values_and_non_objects() {
        let base = LumosConfig::default();

        let non_obj = apply_config_patch(&base, &serde_json::json!(42)).unwrap_err();
        assert_eq!(non_obj.code, RPC_INVALID_PARAMS);

        let bad_kelvin = apply_config_patch(
            &base,
            &serde_json::json!({
                "schedule": {
                    "night_kelvin": 500
                }
            }),
        )
        .unwrap_err();
        assert_eq!(bad_kelvin.code, RPC_INVALID_PARAMS);
    }

    #[test]
    fn merge_patch_rejects_deleting_referenced_profile_and_allows_atomic_rename_or_null_clears() {
        let mut base = LumosConfig::default();
        base.profiles.insert(
            "focus_warm".to_string(),
            lumos_core::config::ProfileConfig {
                kelvin: 3600,
                software_brightness: 85,
                hardware_brightness: Some(70),
                tint_rgb: Some([1.0, 0.85, 0.7]),
                hardware_rgb_gain: None,
                pinned_to_tray: false,
            },
        );
        base.app_rules.push(lumos_core::config::AppRule {
            process_name: "Code.exe".to_string(),
            action: lumos_core::config::AppRuleAction::Profile,
            profile_name: Some("focus_warm".to_string()),
        });

        let err = apply_config_patch(
            &base,
            &serde_json::json!({
                "profiles": {
                    "focus_warm": null
                }
            }),
        )
        .unwrap_err();
        assert_eq!(err.code, RPC_INVALID_PARAMS);

        // Atomic rename updating `app_rules` and removing old key in one patch succeeds.
        let renamed = apply_config_patch(
            &base,
            &serde_json::json!({
                "profiles": {
                    "focus_warm": null,
                    "focus_coding": {
                        "kelvin": 3500,
                        "software_brightness": 88,
                        "hardware_brightness": null,
                        "tint_rgb": null
                    }
                },
                "app_rules": [
                    {
                        "process_name": "Code.exe",
                        "action": "profile",
                        "profile_name": "focus_coding"
                    }
                ]
            }),
        )
        .expect("atomic rename should pass");
        assert!(!renamed.profiles.contains_key("focus_warm"));
        assert_eq!(renamed.profiles["focus_coding"].kelvin, 3500);
        assert_eq!(renamed.profiles["focus_coding"].hardware_brightness, None);
        assert_eq!(renamed.profiles["focus_coding"].tint_rgb, None);
        assert_eq!(
            renamed.app_rules[0].profile_name.as_deref(),
            Some("focus_coding")
        );

        // Clearing `app_rules` then deleting custom profile succeeds cleanly.
        let cleared = apply_config_patch(
            &renamed,
            &serde_json::json!({
                "app_rules": [],
                "profiles": {
                    "focus_coding": null
                }
            }),
        )
        .expect("unreferenced delete should pass");
        assert!(!cleared.profiles.contains_key("focus_coding"));
    }
}
