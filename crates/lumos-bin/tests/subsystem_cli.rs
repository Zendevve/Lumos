#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use lumos_core::config::{AlsMode, LumosConfig};
use lumos_core::ipc::LumosCommand;
use lumos_core::state::OverrideSource;
use lumos_daemon::{DaemonOptions, run_daemon_with_backend};
use lumos_display::{MockDisplayBackend, MonitorId, MonitorInfo, RectI32};
use lumos_win32::pipe::{PipeClient, send_command_sync};

static TEST_HARNESS_SEQ: AtomicU64 = AtomicU64::new(0);

struct DaemonHarness {
    pipe_name: String,
    config_path: PathBuf,
    temp_dir: PathBuf,
    backend: Arc<MockDisplayBackend>,
    join: Option<JoinHandle<Result<(), lumos_daemon::DaemonError>>>,
}

impl DaemonHarness {
    fn start(monitors: Vec<MonitorInfo>, initial_config: LumosConfig) -> Self {
        let seq = TEST_HARNESS_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let temp_dir = std::env::temp_dir().join(format!("lumos_bin_subsys_test_{pid}_{seq}"));
        let _ = std::fs::create_dir_all(&temp_dir);
        let config_path = temp_dir.join("config.toml");
        initial_config
            .save_atomic(&config_path)
            .expect("write initial test config");
        let pipe_name = format!(r"\\.\pipe\lumos_bin_subsys_test_{pid}_{seq}");

        let opts = DaemonOptions {
            config_path: config_path.clone(),
            pipe_name: pipe_name.clone(),
            mutex_name: None,
            enable_power_window: false,
            enable_tray: false,
            enable_hotkeys: false,
            enable_window_watch: false,
            enable_console_ctrl: false,
            sync_autostart: false,
            install_panic_hook: false,
            utc_offset_fn: Arc::new(|| 0),
            monitor_power_off_signal: None,
            ..DaemonOptions::default()
        };
        let backend = Arc::new(MockDisplayBackend::with_monitors(monitors));
        let backend_thread = Arc::clone(&backend);
        let join = std::thread::spawn(move || run_daemon_with_backend(opts, backend_thread));

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            for _ in 0..200 {
                if PipeClient::connect(&pipe_name).await.is_ok() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("test daemon pipe '{pipe_name}' did not become ready in time");
        });

        Self {
            pipe_name,
            config_path,
            temp_dir,
            backend,
            join: Some(join),
        }
    }

    fn run_cli(&self, args: &[&str]) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_lumos"))
            .args(args)
            .env("LUMOS_IPC_PIPE", &self.pipe_name)
            // Never trigger a real elevated custom-MHC2 install (UAC) from tests;
            // the CLI reports the plan as skipped instead of self-spawning.
            .env("LUMOS_NO_CUSTOM_MHC2_INSTALL", "1")
            .output()
            .expect("execute lumos cli")
    }
}

impl Drop for DaemonHarness {
    fn drop(&mut self) {
        let _ = send_command_sync(
            &self.pipe_name,
            LumosCommand::Shutdown,
            Duration::from_secs(2),
        );
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
        let _ = std::fs::remove_dir_all(&self.temp_dir);
    }
}

fn sample_monitors() -> Vec<MonitorInfo> {
    vec![
        MonitorInfo {
            id: MonitorId("MOCK_SDR_1".to_string()),
            device_name: r"\\.\DISPLAY1".to_string(),
            friendly_name: "Primary SDR".to_string(),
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
                right: 2560,
                bottom: 1440,
            },
            ddc_capabilities: None,
        },
        MonitorInfo {
            id: MonitorId("MOCK_HDR_2".to_string()),
            device_name: r"\\.\DISPLAY2".to_string(),
            friendly_name: "OLED HDR".to_string(),
            is_primary: false,
            is_internal_panel: false,
            hdr_active: true,
            acm_active: false,
            supports_gdi_gamma: false,
            supports_ddcci: true,
            supports_wmi_brightness: false,
            bounds: RectI32 {
                left: 2560,
                top: 0,
                right: 6400,
                bottom: 2160,
            },
            ddc_capabilities: None,
        },
    ]
}

#[cfg(windows)]
#[test]
fn pe_binary_targets_windows_gui_subsystem() {
    let bin_path = env!("CARGO_BIN_EXE_lumos");
    let bytes = std::fs::read(bin_path).expect("read compiled lumos binary");

    assert!(bytes.len() > 0x40, "binary too small to hold DOS header");
    assert_eq!(&bytes[0..2], b"MZ", "missing DOS MZ signature");

    let pe_offset = u32::from_le_bytes(bytes[0x3C..0x40].try_into().unwrap()) as usize;
    assert!(
        bytes.len() >= pe_offset + 24 + 70,
        "binary truncated before PE optional header subsystem field"
    );
    assert_eq!(
        &bytes[pe_offset..pe_offset + 4],
        b"PE\0\0",
        "missing PE signature"
    );

    let optional_magic =
        u16::from_le_bytes(bytes[pe_offset + 24..pe_offset + 26].try_into().unwrap());
    assert!(
        optional_magic == 0x010B || optional_magic == 0x020B,
        "unexpected PE optional header magic: {optional_magic:#x}"
    );

    // IMAGE_OPTIONAL_HEADER{32,64}::Subsystem sits at +68 bytes into the optional header.
    let subsystem = u16::from_le_bytes(
        bytes[pe_offset + 24 + 68..pe_offset + 24 + 70]
            .try_into()
            .unwrap(),
    );
    const IMAGE_SUBSYSTEM_WINDOWS_GUI: u16 = 2;
    assert_eq!(
        subsystem, IMAGE_SUBSYSTEM_WINDOWS_GUI,
        "lumos.exe must use IMAGE_SUBSYSTEM_WINDOWS_GUI (2) to avoid opening a console window"
    );
}

#[test]
fn cli_help_monitors_and_invalid_modes_work_with_piped_stdio() {
    let bin_path = env!("CARGO_BIN_EXE_lumos");

    let help = Command::new(bin_path)
        .arg("--help")
        .output()
        .expect("run lumos --help");
    assert!(help.status.success(), "--help failed: {:?}", help.status);
    let help_out = String::from_utf8_lossy(&help.stdout);
    assert!(
        help_out.contains("Lumos"),
        "missing help banner: {help_out}"
    );
    assert!(help_out.contains("--daemon"), "missing --daemon flag");
    assert!(help_out.contains("--ui"), "missing --ui flag");
    assert!(help_out.contains("--dashboard"), "missing --dashboard flag");
    assert!(help_out.contains("cli"), "missing cli subcommand");

    let dash_only = Command::new(bin_path)
        .arg("--dashboard")
        .output()
        .expect("run lumos --dashboard");
    assert!(
        !dash_only.status.success(),
        "--dashboard without --ui must fail clap validation"
    );

    #[cfg(windows)]
    {
        let monitors = Command::new(bin_path)
            .args(["cli", "monitors", "--json"])
            .output()
            .expect("run lumos cli monitors --json");
        assert!(
            monitors.status.success(),
            "cli monitors --json failed: status={:?}, stderr={}",
            monitors.status,
            String::from_utf8_lossy(&monitors.stderr)
        );
        let parsed: serde_json::Value =
            serde_json::from_slice(&monitors.stdout).expect("valid JSON from cli monitors --json");
        assert!(parsed.get("extended_gamma_unlocked").is_some());
        assert!(
            parsed
                .get("hdr_profiles_installed")
                .is_some_and(serde_json::Value::is_boolean)
        );
        let setup_recommended = parsed
            .get("setup_hdr_recommended")
            .and_then(serde_json::Value::as_bool)
            .expect("setup_hdr_recommended boolean");
        let setup_action = parsed
            .get("setup_hdr_action")
            .expect("setup_hdr_action present");
        if setup_recommended {
            assert_eq!(setup_action.as_str(), Some("lumos --setup-hdr"));
        } else {
            assert!(setup_action.is_null());
        }
        let arr = parsed
            .get("monitors")
            .and_then(serde_json::Value::as_array)
            .expect("monitors JSON array");
        for mon in arr {
            assert!(
                mon.get("acm_active")
                    .is_some_and(serde_json::Value::is_boolean),
                "each monitor entry must expose acm_active boolean: {mon}"
            );
        }
    }

    let conflict = Command::new(bin_path)
        .args(["--daemon", "--ui"])
        .output()
        .expect("run lumos --daemon --ui");
    assert_eq!(conflict.status.code(), Some(2));
    let conflict_err = String::from_utf8_lossy(&conflict.stderr);
    assert!(
        conflict_err.contains("mutually exclusive"),
        "expected conflict error in stderr, got: {conflict_err}"
    );
}

#[cfg(windows)]
#[test]
fn partial_redirection_and_cmd_console_launch_work_for_gui_binary() {
    let bin_path = env!("CARGO_BIN_EXE_lumos");

    // Partial redirection: piped stdout + null stderr must preserve stdout.
    let help_partial = Command::new(bin_path)
        .arg("--help")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .expect("run lumos --help with partial stdout pipe");
    assert!(help_partial.status.success());
    assert!(String::from_utf8_lossy(&help_partial.stdout).contains("Lumos"));

    // Partial redirection: null stdout + piped stderr must preserve stderr.
    let err_partial = Command::new(bin_path)
        .args(["--daemon", "--ui"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .expect("run lumos --daemon --ui with partial stderr pipe");
    assert_eq!(err_partial.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&err_partial.stderr).contains("mutually exclusive"));

    // cmd /c waits for GUI binaries and forwards attached/inherited stdout and exit codes.
    let cmd_out = Command::new("cmd")
        .args(["/c", bin_path, "--daemon", "--ui"])
        .output()
        .expect("run lumos --daemon --ui via cmd /c");
    assert_eq!(cmd_out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&cmd_out.stderr).contains("mutually exclusive"));
}

#[cfg(windows)]
#[test]
fn detached_headless_launch_without_console_exits_cleanly() {
    use std::os::windows::process::CommandExt;

    const DETACHED_PROCESS: u32 = 0x0000_0008;
    let bin_path = env!("CARGO_BIN_EXE_lumos");

    let help_status = Command::new(bin_path)
        .arg("--help")
        .creation_flags(DETACHED_PROCESS)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("run detached lumos --help");
    assert!(
        help_status.success(),
        "detached --help failed: {help_status}"
    );

    let err_status = Command::new(bin_path)
        .args(["--daemon", "--ui"])
        .creation_flags(DETACHED_PROCESS)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("run detached lumos --daemon --ui");
    assert_eq!(err_status.code(), Some(2));
}

#[cfg(windows)]
#[test]
fn cli_config_get_and_patch_round_trip_with_real_daemon_pipe() {
    let harness = DaemonHarness::start(sample_monitors(), LumosConfig::default());

    let get_json = harness.run_cli(&["cli", "config", "get", "--json"]);
    assert!(
        get_json.status.success(),
        "config get --json failed: {}",
        String::from_utf8_lossy(&get_json.stderr)
    );
    let cfg: LumosConfig =
        serde_json::from_slice(&get_json.stdout).expect("parse config get --json output");
    assert_eq!(cfg.schedule.night_kelvin, 3400);

    let get_human = harness.run_cli(&["cli", "config", "get"]);
    assert!(get_human.status.success());
    let toml_out = String::from_utf8_lossy(&get_human.stdout);
    assert!(toml_out.contains("schema_version = 1"));
    assert!(toml_out.contains("night_kelvin = 3400"));

    // Patch via inline --json
    let patch_inline = harness.run_cli(&[
        "cli",
        "config",
        "patch",
        "--json",
        r#"{"schedule":{"night_kelvin":2700},"general":{"autostart":false}}"#,
        "--output-json",
    ]);
    assert!(
        patch_inline.status.success(),
        "config patch --json failed: {}",
        String::from_utf8_lossy(&patch_inline.stderr)
    );
    let patch_val: serde_json::Value =
        serde_json::from_slice(&patch_inline.stdout).expect("parse config patch JSON");
    assert_eq!(patch_val["config"]["schedule"]["night_kelvin"], 2700);
    assert_eq!(patch_val["config"]["general"]["autostart"], false);

    // Patch via --file
    let patch_file = harness.temp_dir.join("patch.json");
    std::fs::write(
        &patch_file,
        r#"{"schedule":{"day_kelvin":6200,"day_brightness":85}}"#,
    )
    .unwrap();
    let patch_file_str = patch_file.to_string_lossy().into_owned();
    let patch_from_file = harness.run_cli(&["cli", "config", "patch", "--file", &patch_file_str]);
    assert!(
        patch_from_file.status.success(),
        "config patch --file failed: {}",
        String::from_utf8_lossy(&patch_from_file.stderr)
    );

    let persisted =
        LumosConfig::load_from_path(&harness.config_path).expect("reload persisted config");
    assert_eq!(persisted.schedule.night_kelvin, 2700);
    assert_eq!(persisted.schedule.day_kelvin, 6200);
    assert_eq!(persisted.schedule.day_brightness, 85);
    assert!(!persisted.general.autostart);

    // Invalid patch (out of range kelvin) fails cleanly and leaves config unchanged.
    let bad_patch = harness.run_cli(&[
        "cli",
        "config",
        "patch",
        "--json",
        r#"{"schedule":{"night_kelvin":400}}"#,
    ]);
    assert!(!bad_patch.status.success());
    let still_valid = LumosConfig::load_from_path(&harness.config_path).unwrap();
    assert_eq!(still_valid.schedule.night_kelvin, 2700);
}

#[cfg(windows)]
#[test]
fn cli_profiles_crud_apply_and_app_rule_referential_integrity_work_end_to_end() {
    use lumos_core::config::{AppRule, AppRuleAction};

    let mut initial = LumosConfig::default();
    initial.profiles.insert(
        "coding_warm".to_string(),
        lumos_core::config::ProfileConfig {
            kelvin: 3600,
            software_brightness: 90,
            hardware_brightness: Some(60),
            tint_rgb: None,
            hardware_rgb_gain: None,
            pinned_to_tray: false,
        },
    );
    initial.app_rules.push(AppRule {
        process_name: "Code.exe".to_string(),
        action: AppRuleAction::Profile,
        profile_name: Some("coding_warm".to_string()),
    });
    let harness = DaemonHarness::start(sample_monitors(), initial);

    // 1. Backwards-compatible `lumos cli profile <name>` still applies profile.
    let apply_compat = harness.run_cli(&["cli", "profile", "darkroom", "--json"]);
    assert!(
        apply_compat.status.success(),
        "cli profile darkroom failed: {}",
        String::from_utf8_lossy(&apply_compat.stderr)
    );
    let status_val: serde_json::Value = serde_json::from_slice(&apply_compat.stdout).unwrap();
    assert_eq!(
        status_val["active_source"],
        serde_json::json!({ "manual_profile": { "name": "darkroom" } })
    );

    // 2. `profiles list --json` returns built-ins + custom + active state + referencing_apps.
    let list_out = harness.run_cli(&["cli", "profiles", "list", "--json"]);
    assert!(list_out.status.success());
    let list_json: serde_json::Value = serde_json::from_slice(&list_out.stdout).unwrap();
    assert_eq!(list_json["active_profile"], "darkroom");
    let profiles = list_json["profiles"].as_array().unwrap();
    assert!(
        profiles
            .iter()
            .any(|p| p["name"] == "warm" && p["builtin"] == true)
    );
    assert!(
        profiles
            .iter()
            .any(|p| p["name"] == "darkroom" && p["active"] == true)
    );
    let coding = profiles
        .iter()
        .find(|p| p["name"] == "coding_warm")
        .expect("custom coding_warm in list");
    assert_eq!(coding["builtin"], false);
    assert_eq!(coding["referencing_apps"], serde_json::json!(["Code.exe"]));

    // 3. `profiles show` resolves built-ins and custom profiles.
    let show_out = harness.run_cli(&["cli", "profiles", "show", "reading", "--json"]);
    assert!(show_out.status.success());
    let show_json: serde_json::Value = serde_json::from_slice(&show_out.stdout).unwrap();
    assert_eq!(show_json["kelvin"], 4100);
    assert_eq!(show_json["hardware_brightness"], 65);

    // 4. `profiles set` creates a new custom profile with tint_rgb, updates it, and clears fields.
    let create_out = harness.run_cli(&[
        "cli",
        "profiles",
        "set",
        "amber_hdr",
        "--kelvin",
        "2800",
        "--sw-brightness",
        "75",
        "--hw-brightness",
        "45",
        "--tint-rgb",
        "1.0,0.75,0.5",
        "--json",
    ]);
    assert!(
        create_out.status.success(),
        "profiles set create failed: {}",
        String::from_utf8_lossy(&create_out.stderr)
    );
    let created: serde_json::Value = serde_json::from_slice(&create_out.stdout).unwrap();
    assert_eq!(created["profile"]["kelvin"], 2800);
    assert_eq!(created["profile"]["software_brightness"], 75);
    assert_eq!(created["profile"]["hardware_brightness"], 45);
    let tint = created["profile"]["tint_rgb"].as_array().unwrap();
    assert!((tint[1].as_f64().unwrap() - 0.75).abs() < 1e-5);

    // Clear optional hardware_brightness and tint_rgb on existing profile.
    let clear_out = harness.run_cli(&[
        "cli",
        "profiles",
        "set",
        "amber_hdr",
        "--clear-hw-brightness",
        "--clear-tint",
        "--json",
    ]);
    assert!(clear_out.status.success());
    let cleared: serde_json::Value = serde_json::from_slice(&clear_out.stdout).unwrap();
    assert_eq!(cleared["profile"]["kelvin"], 2800);
    assert!(cleared["profile"]["hardware_brightness"].is_null());
    assert!(cleared["profile"]["tint_rgb"].is_null());

    // 5. Deleting a custom profile still referenced by an AppRule preserves UpdateConfig error!
    let blocked_del = harness.run_cli(&["cli", "profiles", "delete", "coding_warm", "--json"]);
    assert!(!blocked_del.status.success());
    let blocked_err: serde_json::Value = serde_json::from_slice(&blocked_del.stdout).unwrap();
    assert_eq!(blocked_err["code"], -32602);
    assert!(
        blocked_err["message"]
            .as_str()
            .unwrap()
            .contains("Code.exe"),
        "expected AppRule reference error mentioning Code.exe, got: {blocked_err}"
    );

    // 6. Deleting an unreferenced custom profile removes it cleanly.
    let ok_del = harness.run_cli(&["cli", "profiles", "delete", "amber_hdr", "--json"]);
    assert!(ok_del.status.success());
    let persisted = LumosConfig::load_from_path(&harness.config_path).unwrap();
    assert!(!persisted.profiles.contains_key("amber_hdr"));

    // 7. Canonical semantics: deleting a built-in preset is rejected (the
    // Dashboard offers Restore default instead); the override stays persisted.
    let override_warm = harness.run_cli(&[
        "cli", "profiles", "set", "warm", "--kelvin", "2600", "--json",
    ]);
    assert!(override_warm.status.success());
    let reset_warm = harness.run_cli(&["cli", "profiles", "delete", "warm", "--json"]);
    assert!(
        !reset_warm.status.success(),
        "deleting a built-in preset must be rejected"
    );
    let persisted = LumosConfig::load_from_path(&harness.config_path).unwrap();
    assert_eq!(persisted.profiles["warm"].kelvin, 2600);
}

#[cfg(windows)]
#[test]
fn cli_rule_list_set_and_remove_work_end_to_end() {
    let harness = DaemonHarness::start(sample_monitors(), LumosConfig::default());

    let empty_list = harness.run_cli(&["cli", "rule", "list", "--json"]);
    assert!(empty_list.status.success());
    let empty_json: serde_json::Value = serde_json::from_slice(&empty_list.stdout).unwrap();
    assert_eq!(empty_json["app_rules"], serde_json::json!([]));

    // Bind `vlc` (normalizes to `vlc.exe`) to pause.
    let set_pause = harness.run_cli(&["cli", "rule", "set", "vlc", "--action", "pause", "--json"]);
    assert!(
        set_pause.status.success(),
        "rule set pause failed: {}",
        String::from_utf8_lossy(&set_pause.stderr)
    );

    // Bind `C:\Apps\Code` (normalizes to `code.exe`) to built-in `reading`.
    let set_prof = harness.run_cli(&[
        "cli",
        "rule",
        "set",
        r"C:\Apps\Code",
        "--action",
        "profile",
        "--profile",
        "reading",
        "--json",
    ]);
    assert!(
        set_prof.status.success(),
        "rule set profile failed: {}",
        String::from_utf8_lossy(&set_prof.stderr)
    );

    // Unknown profile must be rejected by daemon validation.
    let bad_prof = harness.run_cli(&[
        "cli",
        "rule",
        "set",
        "notepad.exe",
        "--action",
        "profile",
        "--profile",
        "does_not_exist",
        "--json",
    ]);
    assert!(!bad_prof.status.success());
    let bad_err: serde_json::Value = serde_json::from_slice(&bad_prof.stdout).unwrap();
    assert_eq!(bad_err["code"], -32602);

    // Verify list output.
    let list_out = harness.run_cli(&["cli", "rule", "list", "--json"]);
    assert!(list_out.status.success());
    let list_json: serde_json::Value = serde_json::from_slice(&list_out.stdout).unwrap();
    let rules = list_json["app_rules"].as_array().unwrap();
    assert_eq!(rules.len(), 2);
    assert_eq!(rules[0]["process_name"], "vlc.exe");
    assert_eq!(rules[0]["action"], "pause");
    assert_eq!(rules[1]["process_name"], "code.exe");
    assert_eq!(rules[1]["action"], "profile");
    assert_eq!(rules[1]["profile_name"], "reading");

    // Rebind `vlc.exe` to `darkroom` (upsert, no duplicate).
    let rebind = harness.run_cli(&[
        "cli",
        "rule",
        "set",
        "vlc.exe",
        "--action",
        "profile",
        "--profile",
        "darkroom",
    ]);
    assert!(rebind.status.success());

    // Remove by stem (`vlc`) matches `vlc.exe`.
    let remove_ok = harness.run_cli(&["cli", "rule", "remove", "vlc", "--json"]);
    assert!(
        remove_ok.status.success(),
        "rule remove failed: {}",
        String::from_utf8_lossy(&remove_ok.stderr)
    );
    let persisted = LumosConfig::load_from_path(&harness.config_path).unwrap();
    assert_eq!(persisted.app_rules.len(), 1);
    assert_eq!(persisted.app_rules[0].process_name, "code.exe");

    // Removing absent executable fails cleanly.
    let remove_missing = harness.run_cli(&["cli", "rule", "remove", "absent.exe"]);
    assert!(!remove_missing.status.success());
}

#[cfg(windows)]
#[test]
fn cli_monitor_list_and_set_configure_sync_offsets_backend_and_tint_end_to_end() {
    let harness = DaemonHarness::start(sample_monitors(), LumosConfig::default());

    let list_initial = harness.run_cli(&["cli", "monitor", "list", "--json"]);
    assert!(
        list_initial.status.success(),
        "monitor list failed: {}",
        String::from_utf8_lossy(&list_initial.stderr)
    );
    let initial_json: serde_json::Value = serde_json::from_slice(&list_initial.stdout).unwrap();
    assert!(initial_json["hdr_profiles_installed"].is_boolean());
    let mons = initial_json["monitors"].as_array().unwrap();
    assert_eq!(mons.len(), 2);
    assert_eq!(mons[0]["id"], "MOCK_SDR_1");
    assert_eq!(mons[0]["active_backend"], "gdi");
    assert_eq!(mons[1]["id"], "MOCK_HDR_2");
    assert_eq!(mons[1]["hdr_active"], true);
    assert_eq!(mons[1]["acm_active"], false);

    // Configure negative calibration offsets, unlink sync, backend override, and custom tint.
    let set_out = harness.run_cli(&[
        "cli",
        "monitor",
        "set",
        "MOCK_SDR_1",
        "--sync-with-master",
        "false",
        "--kelvin-offset",
        "-400",
        "--brightness-offset",
        "-12",
        "--backend",
        "gdi",
        "--custom-tint",
        "1.0,0.88,0.72",
        "--json",
    ]);
    assert!(
        set_out.status.success(),
        "monitor set failed: {}",
        String::from_utf8_lossy(&set_out.stderr)
    );
    let set_json: serde_json::Value = serde_json::from_slice(&set_out.stdout).unwrap();
    assert_eq!(set_json["monitor"]["friendly_name"], "Primary SDR");
    assert_eq!(set_json["monitor"]["sync_with_master"], false);
    assert_eq!(set_json["monitor"]["kelvin_offset"], -400);
    assert_eq!(set_json["monitor"]["brightness_offset"], -12);
    assert_eq!(set_json["monitor"]["backend_override"], "gdi");
    assert_eq!(set_json["monitor"]["custom_tint"]["enabled"], true);

    // Verify `monitor list --json` reflects the updated config + live status together,
    // and check disabling custom tint preserves RGB gains.
    let disable_tint = harness.run_cli(&[
        "cli",
        "monitor",
        "set",
        "MOCK_SDR_1",
        "--custom-tint-enabled",
        "false",
        "--backend",
        "disabled",
        "--json",
    ]);
    assert!(disable_tint.status.success());

    let list_after = harness.run_cli(&["cli", "monitor", "list", "--json"]);
    assert!(list_after.status.success());
    let after_json: serde_json::Value = serde_json::from_slice(&list_after.stdout).unwrap();
    let sdr = &after_json["monitors"][0];
    assert_eq!(sdr["active_backend"], "disabled");
    assert_eq!(sdr["backend_override"], "disabled");
    assert_eq!(sdr["sync_with_master"], false);
    assert_eq!(sdr["kelvin_offset"], -400);
    assert_eq!(sdr["brightness_offset"], -12);
    assert_eq!(sdr["custom_tint"]["enabled"], false);
    assert!((sdr["custom_tint"]["g"].as_f64().unwrap() - 0.88).abs() < 1e-5);

    // Hardware RGB Gain percent set + clear round-trips through config.
    let gain_set = harness.run_cli(&[
        "cli",
        "monitor",
        "set",
        "MOCK_SDR_1",
        "--rgb-gain",
        "80,90,100",
        "--json",
    ]);
    assert!(
        gain_set.status.success(),
        "monitor set --rgb-gain failed: {}",
        String::from_utf8_lossy(&gain_set.stderr)
    );
    let gain_json: serde_json::Value = serde_json::from_slice(&gain_set.stdout).unwrap();
    assert_eq!(
        gain_json["monitor"]["hardware_rgb_gain"],
        serde_json::json!([80, 90, 100])
    );
    let gain_clear = harness.run_cli(&[
        "cli",
        "monitor",
        "set",
        "MOCK_SDR_1",
        "--clear-rgb-gain",
        "--json",
    ]);
    assert!(gain_clear.status.success());
    let clear_json: serde_json::Value = serde_json::from_slice(&gain_clear.stdout).unwrap();
    assert_eq!(
        clear_json["monitor"]["hardware_rgb_gain"],
        serde_json::json!([100, 100, 100])
    );

    // Verify persisted TOML config matches #6 MonitorConfig structure.
    let persisted = LumosConfig::load_from_path(&harness.config_path).unwrap();
    let mon_cfg = &persisted.monitors["MOCK_SDR_1"];
    assert_eq!(mon_cfg.friendly_name, "Primary SDR");
    assert!(!mon_cfg.sync_with_master);
    assert_eq!(mon_cfg.kelvin_offset, -400);
    assert_eq!(mon_cfg.brightness_offset, -12);
    assert_eq!(
        mon_cfg.hardware_rgb_gain,
        lumos_core::color_backend::RgbGainPercent::NEUTRAL
    );

    // Unknown monitor ID must fail cleanly.
    let unknown_mon = harness.run_cli(&[
        "cli",
        "monitor",
        "set",
        "NO_SUCH_MON",
        "--kelvin-offset",
        "100",
    ]);
    assert!(!unknown_mon.status.success());
}

#[cfg(windows)]
#[test]
fn cli_monitor_contrast_get_set_round_trips_through_daemon() {
    use lumos_core::color_backend::{DdcCapabilities, VcpRange};

    let mut monitors = sample_monitors();
    monitors[0].ddc_capabilities = Some(DdcCapabilities {
        contrast: Some(VcpRange::new(0, 100)),
        ..DdcCapabilities::default()
    });
    let harness = DaemonHarness::start(monitors, LumosConfig::default());

    // Live read seeds at the mock panel default (50) before any saved value.
    let get_initial = harness.run_cli(&["cli", "monitor", "contrast", "get", "MOCK_SDR_1"]);
    assert!(
        get_initial.status.success(),
        "contrast get failed: {}",
        String::from_utf8_lossy(&get_initial.stderr)
    );
    let get_stdout = String::from_utf8_lossy(&get_initial.stdout).into_owned();
    assert!(
        get_stdout.contains("Contrast for 'MOCK_SDR_1': 50%"),
        "unexpected contrast get output: {get_stdout}"
    );

    // Set persists + queues the guarded write through the daemon.
    let set_out = harness.run_cli(&["cli", "monitor", "contrast", "set", "MOCK_SDR_1", "66"]);
    assert!(
        set_out.status.success(),
        "contrast set failed: {}",
        String::from_utf8_lossy(&set_out.stderr)
    );
    let set_stdout = String::from_utf8_lossy(&set_out.stdout).into_owned();
    assert!(
        set_stdout.contains("Set contrast for 'MOCK_SDR_1' to 66%"),
        "unexpected contrast set output: {set_stdout}"
    );

    // After the floored debounce the live read reports the new value.
    let mon_id = MonitorId("MOCK_SDR_1".to_string());
    for _ in 0..30 {
        if harness.backend.contrast(&mon_id) == Some(66) {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(
        harness.backend.contrast(&mon_id),
        Some(66),
        "mock panel contrast never landed (calls={})",
        harness.backend.set_contrast_call_count()
    );
    let get_after = harness.run_cli(&["cli", "monitor", "contrast", "get", "MOCK_SDR_1"]);
    assert!(get_after.status.success());
    let last_stdout: String = String::from_utf8_lossy(&get_after.stdout).into_owned();
    assert!(
        last_stdout.contains("Contrast for 'MOCK_SDR_1': 66%"),
        "contrast did not converge to 66%: {last_stdout}"
    );

    // Saved percent persisted to config; unknown monitor fails cleanly.
    let persisted = LumosConfig::load_from_path(&harness.config_path).unwrap();
    assert_eq!(
        persisted.monitors["MOCK_SDR_1"].hardware_contrast_percent,
        Some(66)
    );
    let unknown = harness.run_cli(&["cli", "monitor", "contrast", "get", "NO_SUCH_MON"]);
    assert!(!unknown.status.success());
}

#[cfg(windows)]
#[test]
fn cli_hotkey_list_set_clear_and_live_hotkey_errors_work_end_to_end() {
    use lumos_core::ipc::{DaemonEvent, DaemonStatus};
    use lumos_core::schedule::SolarPhase;
    use lumos_win32::pipe::{IncomingRpc, PipeServer};
    use std::collections::BTreeMap;
    use tokio::sync::{broadcast, mpsc, watch};

    // 1. Real DaemonHarness round-trip: normalize `Win` -> `Meta`, update config, and clear.
    let harness = DaemonHarness::start(sample_monitors(), LumosConfig::default());

    let set_win = harness.run_cli(&[
        "cli",
        "hotkey",
        "set",
        "toggle_pause",
        "Win + Alt + P",
        "--json",
    ]);
    assert!(
        set_win.status.success(),
        "hotkey set failed: {}",
        String::from_utf8_lossy(&set_win.stderr)
    );
    let set_json: serde_json::Value = serde_json::from_slice(&set_win.stdout).unwrap();
    assert_eq!(set_json["action"], "toggle_pause");
    assert_eq!(set_json["binding"], "Meta+Alt+P");
    assert_eq!(set_json["config"]["hotkeys"]["toggle_pause"], "Meta+Alt+P");

    // Invalid shortcut combo fails cleanly with exit code 2 without modifying config.
    let bad_combo = harness.run_cli(&["cli", "hotkey", "set", "temp_warmer", "NotARealKeyCombo"]);
    assert_eq!(bad_combo.status.code(), Some(2));

    let clear_out = harness.run_cli(&["cli", "hotkey", "clear", "brightness_down", "--json"]);
    assert!(clear_out.status.success());
    let persisted = LumosConfig::load_from_path(&harness.config_path).unwrap();
    assert_eq!(persisted.hotkeys.toggle_pause, "Meta+Alt+P");
    assert_eq!(persisted.hotkeys.brightness_down, "");

    drop(harness);

    // 2. Deterministic PipeServer harness verifies `hotkey list` surfaces `DaemonStatus.hotkey_errors`.
    let seq = TEST_HARNESS_SEQ.fetch_add(1, Ordering::Relaxed);
    let pipe_name = format!(
        r"\\.\pipe\lumos_bin_hotkey_err_{}_{}",
        std::process::id(),
        seq
    );
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let server = rt.block_on(async { PipeServer::bind(&pipe_name).expect("bind pipe") });
    let (rpc_tx, mut rpc_rx) = mpsc::channel::<IncomingRpc>(16);
    let (events_tx, _) = broadcast::channel::<DaemonEvent>(16);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let mut hk_errors = BTreeMap::new();
    hk_errors.insert(
        "toggle_pause".to_string(),
        "Shortcut 'Ctrl+Alt+P' is already claimed by another application".to_string(),
    );
    let mock_status = DaemonStatus {
        version: "0.2.0".to_string(),
        active_source: OverrideSource::Scheduled,
        solar_phase: SolarPhase::Day,
        next_event: None,
        pause_remaining_secs: None,
        timed_profile_name: None,
        timed_profile_remaining_secs: None,
        extended_gamma_unlocked: false,
        hdr_profiles_installed: false,
        hotkey_errors: hk_errors,
        has_manual_offset: false,
        schedule_preview_active: false,
        grayscale_enabled: false,
        smart_lighting: lumos_core::ipc::SmartLightingStatus::default(),
        als: Default::default(),
        monitors: vec![],
    };
    let mock_cfg = LumosConfig::default();

    let srv_thread = std::thread::spawn(move || {
        rt.block_on(async move {
            let coord = tokio::spawn(async move {
                while let Some(req) = rpc_rx.recv().await {
                    match req.command {
                        LumosCommand::GetStatus => {
                            let _ = req
                                .reply
                                .send(Ok(serde_json::to_value(&mock_status).unwrap()));
                        }
                        LumosCommand::GetConfig => {
                            let _ = req.reply.send(Ok(serde_json::to_value(&mock_cfg).unwrap()));
                        }
                        _ => {
                            let _ = req.reply.send(Ok(serde_json::json!({})));
                        }
                    }
                }
            });
            server.run(rpc_tx, events_tx, shutdown_rx).await.unwrap();
            drop(coord);
        });
    });

    let list_json_out = Command::new(env!("CARGO_BIN_EXE_lumos"))
        .args(["cli", "hotkey", "list", "--json"])
        .env("LUMOS_IPC_PIPE", &pipe_name)
        .output()
        .expect("run hotkey list --json");
    assert!(list_json_out.status.success());
    let list_val: serde_json::Value = serde_json::from_slice(&list_json_out.stdout).unwrap();
    let slots = list_val["hotkeys"].as_array().unwrap();
    assert_eq!(slots.len(), 11);
    assert_eq!(slots[10]["action"], "toggle_grayscale");
    assert_eq!(slots[0]["action"], "toggle_pause");
    assert!(
        slots[0]["error"]
            .as_str()
            .unwrap()
            .contains("already claimed")
    );
    assert!(
        list_val["hotkey_errors"]["toggle_pause"]
            .as_str()
            .unwrap()
            .contains("already claimed")
    );

    let list_human = Command::new(env!("CARGO_BIN_EXE_lumos"))
        .args(["cli", "hotkey", "list"])
        .env("LUMOS_IPC_PIPE", &pipe_name)
        .output()
        .expect("run hotkey list human");
    assert!(list_human.status.success());
    let human_str = String::from_utf8_lossy(&list_human.stdout);
    assert!(human_str.contains("toggle_pause"));
    assert!(human_str.contains("already claimed"));

    let _ = shutdown_tx.send(true);
    srv_thread.join().unwrap();
}

#[cfg(windows)]
#[test]
fn cli_events_streams_live_ndjson_and_exits_cleanly_on_disconnect_and_interrupt() {
    use std::collections::BTreeMap;
    use std::io::{BufRead, BufReader};
    use std::os::windows::process::CommandExt;

    use lumos_core::ipc::{ColorBackendKind, DaemonEvent, DaemonStatus, MonitorStatus};
    use lumos_core::schedule::SolarPhase;
    use lumos_win32::pipe::{IncomingRpc, PipeServer};
    use tokio::sync::{broadcast, mpsc, watch};

    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

    fn spawn_event_pipe() -> (
        String,
        broadcast::Sender<DaemonEvent>,
        watch::Sender<bool>,
        JoinHandle<()>,
    ) {
        let seq = TEST_HARNESS_SEQ.fetch_add(1, Ordering::Relaxed);
        let pipe_name = format!(r"\\.\pipe\lumos_bin_events_{}_{}", std::process::id(), seq);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let server = rt.block_on(async { PipeServer::bind(&pipe_name).expect("bind pipe") });
        let (rpc_tx, mut rpc_rx) = mpsc::channel::<IncomingRpc>(16);
        let (events_tx, _) = broadcast::channel::<DaemonEvent>(16);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let srv_events = events_tx.clone();

        let join = std::thread::spawn(move || {
            rt.block_on(async move {
                let coord = tokio::spawn(async move {
                    while let Some(req) = rpc_rx.recv().await {
                        let _ = req.reply.send(Ok(serde_json::json!({})));
                    }
                });
                server.run(rpc_tx, srv_events, shutdown_rx).await.unwrap();
                drop(coord);
            });
        });
        (pipe_name, events_tx, shutdown_tx, join)
    }

    let sample_mon = MonitorStatus {
        id: "MON_EVT_1".to_string(),
        friendly_name: "Event Display".to_string(),
        is_primary: true,
        hdr_active: true,
        acm_active: false,
        supports_ddcci: true,
        supports_wmi_brightness: false,
        current_kelvin: 3400,
        software_brightness: 0.9,
        hardware_brightness: Some(70),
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
    };
    let sample_status = DaemonStatus {
        version: "0.2.0".to_string(),
        active_source: OverrideSource::Scheduled,
        solar_phase: SolarPhase::Night,
        next_event: None,
        pause_remaining_secs: None,
        timed_profile_name: None,
        timed_profile_remaining_secs: None,
        extended_gamma_unlocked: false,
        hdr_profiles_installed: true,
        hotkey_errors: BTreeMap::new(),
        has_manual_offset: false,
        schedule_preview_active: false,
        grayscale_enabled: false,
        smart_lighting: lumos_core::ipc::SmartLightingStatus::default(),
        als: Default::default(),
        monitors: vec![sample_mon.clone()],
    };

    // 1. Live NDJSON streaming (per-line flush while still running) + clean daemon disconnect exit.
    {
        let (pipe_name, events_tx, shutdown_tx, srv_join) = spawn_event_pipe();
        let mut child = Command::new(env!("CARGO_BIN_EXE_lumos"))
            .args(["cli", "events", "--json"])
            .env("LUMOS_IPC_PIPE", &pipe_name)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn cli events --json");

        for _ in 0..200 {
            if events_tx.receiver_count() > 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            events_tx.receiver_count() > 0,
            "cli events did not subscribe in time"
        );

        events_tx
            .send(DaemonEvent::StateChanged(Box::new(sample_status.clone())))
            .unwrap();
        events_tx
            .send(DaemonEvent::TopologyChanged {
                monitors: vec![sample_mon.clone()],
            })
            .unwrap();
        events_tx
            .send(DaemonEvent::HdrModeChanged {
                monitor_id: "MON_EVT_1".to_string(),
                hdr_active: false,
                acm_active: true,
            })
            .unwrap();

        let stdout = child.stdout.take().expect("piped stdout");
        let mut reader = BufReader::new(stdout);
        let mut lines = Vec::new();
        for _ in 0..3 {
            let mut line = String::new();
            let n = reader.read_line(&mut line).expect("read event NDJSON line");
            assert!(n > 0, "unexpected EOF before receiving all 3 events");
            let val: serde_json::Value =
                serde_json::from_str(line.trim()).expect("each line must be valid NDJSON");
            lines.push(val);
        }
        assert_eq!(lines[0]["event"], "state_changed");
        assert_eq!(lines[1]["event"], "topology_changed");
        assert_eq!(lines[2]["event"], "hdr_mode_changed");
        assert_eq!(lines[2]["data"]["monitor_id"], "MON_EVT_1");
        assert_eq!(lines[2]["data"]["hdr_active"], false);
        assert_eq!(lines[2]["data"]["acm_active"], true);

        // Shut down daemon pipe server -> cli events must exit cleanly with status 0.
        let _ = shutdown_tx.send(true);
        let status = child.wait().expect("wait for cli events disconnect exit");
        assert!(
            status.success(),
            "cli events must exit 0 on daemon disconnect, got {status:?}"
        );
        srv_join.join().unwrap();
    }

    // 2. Real console interrupt (`CTRL_BREAK_EVENT` -> `ConsoleCtrlEvent::Interrupt`) exits cleanly with 0.
    {
        let (pipe_name, events_tx, shutdown_tx, srv_join) = spawn_event_pipe();
        let mut child = Command::new(env!("CARGO_BIN_EXE_lumos"))
            .args(["cli", "events"])
            .env("LUMOS_IPC_PIPE", &pipe_name)
            .creation_flags(CREATE_NEW_PROCESS_GROUP)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn cli events human");

        for _ in 0..200 {
            if events_tx.receiver_count() > 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(events_tx.receiver_count() > 0);

        // Emit one human event and read it before signaling interrupt to guarantee
        // `attach_parent_console()` and `install_console_ctrl_handler` are active.
        events_tx
            .send(DaemonEvent::HdrModeChanged {
                monitor_id: "MON_EVT_1".to_string(),
                hdr_active: true,
                acm_active: false,
            })
            .unwrap();

        let stdout = child.stdout.take().expect("piped stdout");
        let mut reader = BufReader::new(stdout);
        let mut first_line = String::new();
        let n = reader
            .read_line(&mut first_line)
            .expect("read human event line");
        assert!(n > 0);
        assert!(first_line.contains("hdr_mode_changed"));
        assert!(first_line.contains("MON_EVT_1"));

        lumos_win32::send_console_break(child.id()).expect("send console interrupt to cli events");
        let status = child.wait().expect("wait for cli events after interrupt");
        assert!(
            status.success(),
            "cli events must exit 0 on console interrupt, got {status:?}"
        );

        let _ = shutdown_tx.send(true);
        srv_join.join().unwrap();
    }
}

#[cfg(windows)]
#[test]
fn powershell_out_host_pipeline_receives_gui_subsystem_cli_json_cleanly() {
    let harness = DaemonHarness::start(sample_monitors(), LumosConfig::default());
    let bin_path = env!("CARGO_BIN_EXE_lumos");
    let script = format!(
        "& '{}' cli monitor list --json | Out-Host",
        bin_path.replace('\'', "''")
    );
    let ps = Command::new("powershell")
        .args(["-NoProfile", "-Command", &script])
        .env("LUMOS_IPC_PIPE", &harness.pipe_name)
        .output()
        .expect("run lumos via PowerShell | Out-Host");
    assert!(
        ps.status.success(),
        "PowerShell | Out-Host failed: status={:?}, stderr={}",
        ps.status,
        String::from_utf8_lossy(&ps.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&ps.stdout)
        .expect("PowerShell | Out-Host must flush full JSON stdout from GUI-subsystem binary");
    assert_eq!(parsed["monitors"].as_array().unwrap().len(), 2);
}

#[test]
fn cli_als_show_and_set_round_trip_with_real_daemon_pipe() {
    let harness = DaemonHarness::start(sample_monitors(), LumosConfig::default());

    // Initial show (JSON): default off mode, no sensor on the mock daemon.
    let show = harness.run_cli(&["cli", "als", "show", "--json"]);
    assert!(
        show.status.success(),
        "als show failed: {}",
        String::from_utf8_lossy(&show.stderr)
    );
    let show_json: serde_json::Value = serde_json::from_slice(&show.stdout).unwrap();
    assert_eq!(show_json["mode"], "off");
    assert_eq!(show_json["smoothing_secs"], 15);
    assert_eq!(show_json["stale_secs"], 120);
    assert_eq!(show_json["sensor_available"], false);
    let mons = show_json["monitors"].as_array().unwrap();
    assert_eq!(mons.len(), 2);
    assert_eq!(mons[0]["id"], "MOCK_SDR_1");
    assert_eq!(mons[0]["als_enabled"], false);
    assert_eq!(mons[0]["als_dark_lux"].as_f64().unwrap(), 10.0);
    assert_eq!(mons[0]["als_bright_lux"].as_f64().unwrap(), 1000.0);

    // Human-readable show renders the same facts.
    let show_human = harness.run_cli(&["cli", "als", "show"]);
    assert!(show_human.status.success());
    let human = String::from_utf8_lossy(&show_human.stdout);
    assert!(
        human.contains("ALS mode=off"),
        "unexpected show output: {human}"
    );
    assert!(human.contains("sensor="), "unexpected show output: {human}");

    // Set mode + durations through the config patch; daemon validates.
    let set_out = harness.run_cli(&[
        "cli",
        "als",
        "set",
        "--mode",
        "auto",
        "--smoothing-secs",
        "30",
        "--stale-secs",
        "240",
        "--json",
    ]);
    assert!(
        set_out.status.success(),
        "als set failed: {}",
        String::from_utf8_lossy(&set_out.stderr)
    );
    let set_json: serde_json::Value = serde_json::from_slice(&set_out.stdout).unwrap();
    assert_eq!(set_json["config"]["als"]["mode"], "auto");
    assert_eq!(set_json["config"]["als"]["smoothing_secs"], 30);
    assert_eq!(set_json["config"]["als"]["stale_secs"], 240);

    let show_after = harness.run_cli(&["cli", "als", "show", "--json"]);
    assert!(show_after.status.success());
    let after_json: serde_json::Value = serde_json::from_slice(&show_after.stdout).unwrap();
    assert_eq!(after_json["mode"], "auto");
    assert_eq!(after_json["smoothing_secs"], 30);
    assert_eq!(after_json["stale_secs"], 240);

    // Persisted TOML matches.
    let persisted = LumosConfig::load_from_path(&harness.config_path).unwrap();
    assert_eq!(persisted.als.mode, AlsMode::Auto);
    assert_eq!(persisted.als.smoothing_secs, 30);
    assert_eq!(persisted.als.stale_secs, 240);

    // No settings and an unknown mode both fail cleanly.
    let no_flags = harness.run_cli(&["cli", "als", "set"]);
    assert!(!no_flags.status.success());
    let bogus = harness.run_cli(&["cli", "als", "set", "--mode", "bogus"]);
    assert!(!bogus.status.success());
}

#[test]
fn cli_monitor_set_als_flags_round_trip_and_daemon_validation() {
    let harness = DaemonHarness::start(sample_monitors(), LumosConfig::default());

    let set_out = harness.run_cli(&[
        "cli",
        "monitor",
        "set",
        "MOCK_SDR_1",
        "--als-enabled",
        "true",
        "--als-dark-lux",
        "20",
        "--als-bright-lux",
        "800",
        "--als-min-brightness-percent",
        "15",
        "--als-max-brightness-percent",
        "95",
        "--json",
    ]);
    assert!(
        set_out.status.success(),
        "monitor set ALS failed: {}",
        String::from_utf8_lossy(&set_out.stderr)
    );
    let set_json: serde_json::Value = serde_json::from_slice(&set_out.stdout).unwrap();
    assert_eq!(set_json["monitor"]["als_enabled"], true);
    assert_eq!(set_json["monitor"]["als_dark_lux"].as_f64().unwrap(), 20.0);
    assert_eq!(
        set_json["monitor"]["als_bright_lux"].as_f64().unwrap(),
        800.0
    );
    assert_eq!(set_json["monitor"]["als_min_brightness_percent"], 15);
    assert_eq!(set_json["monitor"]["als_max_brightness_percent"], 95);

    // Merged monitor list carries the ALS fields too.
    let list = harness.run_cli(&["cli", "monitor", "list", "--json"]);
    assert!(list.status.success());
    let list_json: serde_json::Value = serde_json::from_slice(&list.stdout).unwrap();
    let sdr = &list_json["monitors"][0];
    assert_eq!(sdr["als_enabled"], true);
    assert_eq!(sdr["als_dark_lux"].as_f64().unwrap(), 20.0);
    assert_eq!(sdr["als_active"], false);

    // Inverted lux endpoints are rejected daemon-side; config is unchanged.
    let inverted = harness.run_cli(&[
        "cli",
        "monitor",
        "set",
        "MOCK_SDR_1",
        "--als-dark-lux",
        "900",
        "--als-bright-lux",
        "100",
    ]);
    assert!(!inverted.status.success());

    // Inverted brightness percents are likewise rejected daemon-side.
    let inverted_pct = harness.run_cli(&[
        "cli",
        "monitor",
        "set",
        "MOCK_SDR_1",
        "--als-min-brightness-percent",
        "90",
        "--als-max-brightness-percent",
        "10",
    ]);
    assert!(!inverted_pct.status.success());

    let persisted = LumosConfig::load_from_path(&harness.config_path).unwrap();
    let mon_cfg = &persisted.monitors["MOCK_SDR_1"];
    assert!(mon_cfg.als_enabled);
    assert_eq!(mon_cfg.als_dark_lux, 20.0);
    assert_eq!(mon_cfg.als_bright_lux, 800.0);
    assert_eq!(mon_cfg.als_min_brightness_percent, 15);
    assert_eq!(mon_cfg.als_max_brightness_percent, 95);
}

#[test]
fn cli_lights_verbs_round_trip_and_never_leak_secrets() {
    use lumos_core::smart_lighting::{
        HueTargetConfig, SmartLightConfig, SmartTargetConfig, WebhookTargetConfig, WledTargetConfig,
    };
    let mut cfg = LumosConfig::default();
    // Master stays off: the daemon worker never spawns (zero sockets),
    // while config/status surfaces still exercise every verb.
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
        "strip".to_owned(),
        SmartTargetConfig::Wled(WledTargetConfig {
            name: "strip".to_owned(),
            host: "192.168.1.30".to_owned(),
            light: SmartLightConfig::default(),
            enabled: true,
        }),
    );
    let harness = DaemonHarness::start(sample_monitors(), cfg);

    // list --json: secret-free, masked-configured flags present.
    let list = harness.run_cli(&["cli", "lights", "list", "--json"]);
    assert!(
        list.status.success(),
        "lights list failed: {}",
        String::from_utf8_lossy(&list.stderr)
    );
    let list_text = String::from_utf8_lossy(&list.stdout).into_owned();
    assert!(!list_text.contains("bearer-secret"), "{list_text}");
    assert!(!list_text.contains("hue-token-secret"), "{list_text}");
    let list_json: serde_json::Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(list_json["enabled"], false);
    let targets = list_json["targets"].as_array().unwrap();
    assert_eq!(targets.len(), 3);
    let ha = targets.iter().find(|t| t["name"] == "ha").unwrap();
    assert_eq!(ha["kind"], "webhook");
    // Master off => no worker status, and get_config strips the bearer:
    // configured-ness is honestly unknown (null), never a false "none"
    // and never the secret itself.
    assert_eq!(ha["secret_configured"], serde_json::Value::Null);
    let bridge = targets.iter().find(|t| t["name"] == "bridge").unwrap();
    assert_eq!(bridge["token_configured"], true);
    assert_eq!(bridge["lights"][0]["recalibration"]["min_percent"], 10);
    assert_eq!(bridge["lights"][0]["dusk_to_dawn"], true);

    // Human list masks secrets.
    let human = harness.run_cli(&["cli", "lights", "list"]);
    assert!(human.status.success());
    let human_text = String::from_utf8_lossy(&human.stdout).into_owned();
    assert!(!human_text.contains("bearer-secret"), "{human_text}");
    assert!(!human_text.contains("hue-token-secret"), "{human_text}");
    assert!(human_text.contains("<redacted>"), "{human_text}");

    // status --json is secret-free too.
    let status = harness.run_cli(&["cli", "lights", "status", "--json"]);
    assert!(status.status.success());
    let status_text = String::from_utf8_lossy(&status.stdout).into_owned();
    assert!(!status_text.contains("bearer-secret"), "{status_text}");
    assert!(!status_text.contains("hue-token-secret"), "{status_text}");

    // show one target; missing target fails cleanly.
    let show = harness.run_cli(&["cli", "lights", "show", "ha", "--json"]);
    assert!(show.status.success());
    let show_json: serde_json::Value = serde_json::from_slice(&show.stdout).unwrap();
    assert_eq!(show_json["endpoint"], "http://192.168.1.20/hook");
    let missing = harness.run_cli(&["cli", "lights", "show", "nope"]);
    assert!(!missing.status.success());

    // disable/enable one target round-trips through the config patch.
    let disable = harness.run_cli(&["cli", "lights", "disable", "strip"]);
    assert!(
        disable.status.success(),
        "lights disable failed: {}",
        String::from_utf8_lossy(&disable.stderr)
    );
    let persisted = LumosConfig::load_from_path(&harness.config_path).unwrap();
    assert!(!persisted.smart_lighting.targets["strip"].enabled());
    // The webhook patch above must not have disturbed stored secrets.
    let SmartTargetConfig::Webhook(hook) = &persisted.smart_lighting.targets["ha"] else {
        panic!("ha target changed kind");
    };
    assert_eq!(hook.bearer_secret, "bearer-secret");
    let enable = harness.run_cli(&["cli", "lights", "enable", "strip", "--json"]);
    assert!(enable.status.success());
    let persisted = LumosConfig::load_from_path(&harness.config_path).unwrap();
    assert!(persisted.smart_lighting.targets["strip"].enabled());

    // sync against a disabled master reports disabled, sends nothing.
    let sync = harness.run_cli(&["cli", "lights", "sync"]);
    assert!(sync.status.success());
    let sync_text = String::from_utf8_lossy(&sync.stdout).into_owned();
    assert!(sync_text.contains("disabled"), "{sync_text}");

    // Removing the webhook target deletes its local secret everywhere.
    let remove = harness.run_cli(&["cli", "lights", "remove", "ha"]);
    assert!(
        remove.status.success(),
        "lights remove failed: {}",
        String::from_utf8_lossy(&remove.stderr)
    );
    let persisted = LumosConfig::load_from_path(&harness.config_path).unwrap();
    assert!(!persisted.smart_lighting.targets.contains_key("ha"));
    let toml_text = std::fs::read_to_string(&harness.config_path).unwrap();
    assert!(!toml_text.contains("bearer-secret"), "{toml_text}");
    // The Hue token survives unrelated removals (only its own removal
    // deletes it, via the remove_hue_bridge RPC covered daemon-side).
    let SmartTargetConfig::Hue(hue) = &persisted.smart_lighting.targets["bridge"] else {
        panic!("bridge target changed kind");
    };
    assert_eq!(hue.api_user_token, "hue-token-secret");
}
