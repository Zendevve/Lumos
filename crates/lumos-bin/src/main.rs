//! Single entrypoint binary (`lumos.exe`) dispatching between `--daemon`,
//! `--ui`, `--unlock-gamma`, and `cli` commands.

#![cfg_attr(windows, windows_subsystem = "windows")]
#![forbid(unsafe_code)]

mod cli;

use std::process::ExitCode;

use clap::{Parser, Subcommand};
use lumos_display::mhc2::{
    CustomMhc2InstallOutcome, CustomMhc2Key, HdrSetupOutcome, install_custom_mhc2_key,
    setup_hdr_profiles,
};
use lumos_display::registry::{UnlockOutcome, unlock_extended_gamma_range};

use cli::{CliAction, handle_cli};

#[derive(Debug, Parser)]
#[command(
    name = "lumos",
    version,
    about = "Lumos display comfort, circadian scheduler, and DDC/CI hardware control"
)]
struct CliArgs {
    /// Run background daemon mode (default when no subcommand or UI flag is given).
    #[arg(long)]
    daemon: bool,

    /// Launch on-demand GPUI flyout surface.
    #[arg(long)]
    ui: bool,

    /// Open the persistent Dashboard window inside the `--ui` process (requires `--ui`).
    #[arg(long, requires = "ui")]
    dashboard: bool,

    /// Launch the `--ui` process without showing any window (requires `--ui`);
    /// it appears on the next wake/toggle.
    #[arg(long, requires = "ui")]
    start_hidden: bool,

    /// Run elevated GdiIcmGammaRange registry unlock helper.
    #[arg(long)]
    unlock_gamma: bool,

    /// Internal flag set when re-invoked elevated by `--unlock-gamma`.
    #[arg(long, hide = true, requires = "unlock_gamma")]
    unlock_gamma_elevated: bool,

    /// Install quantized MHC2 ICC color profiles for HDR and ACM displays.
    #[arg(long)]
    setup_hdr: bool,

    /// Uninstall Lumos MHC2 ICC color profiles (requires `--setup-hdr`).
    #[arg(long, requires = "setup_hdr")]
    uninstall: bool,

    /// Internal flag set when re-invoked elevated by `--setup-hdr`.
    #[arg(long, hide = true, requires = "setup_hdr")]
    setup_hdr_elevated: bool,

    /// Install a single custom non-bank MHC2 ICC profile (`r_milli,g_milli,b_milli,brightness_pct`).
    #[arg(long, hide = true, value_name = "R,G,B,PCT")]
    install_custom_mhc2: Option<String>,

    /// Internal flag set when re-invoked elevated by `--install-custom-mhc2`.
    #[arg(long, hide = true, requires = "install_custom_mhc2")]
    install_custom_mhc2_elevated: bool,

    #[command(subcommand)]
    command: Option<TopSubcommand>,
}

#[derive(Debug, Subcommand)]
enum TopSubcommand {
    /// Send a command over the daemon Named Pipe IPC or inspect local hardware.
    Cli {
        #[command(subcommand)]
        action: CliAction,
    },
}

/// Counts mutually exclusive top-level modes. `--dashboard` and
/// `--start-hidden` are `--ui` modifiers (clap `requires = "ui"`), never
/// modes of their own, so they do not contribute.
fn top_level_mode_count(args: &CliArgs) -> usize {
    usize::from(args.daemon)
        + usize::from(args.ui)
        + usize::from(args.unlock_gamma)
        + usize::from(args.setup_hdr)
        + usize::from(args.install_custom_mhc2.is_some())
        + usize::from(args.command.is_some())
}

fn should_attach_parent_console_for<I, S>(args: I, no_attach_env: Option<&std::ffi::OsStr>) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    if no_attach_env != Some(std::ffi::OsStr::new("1")) {
        return true;
    }
    let mut is_ui = false;
    let mut has_info_flag = false;
    for arg in args {
        let a = arg.as_ref();
        if a == "--ui" {
            is_ui = true;
        } else if a == "--help" || a == "-h" || a == "--version" || a == "-V" {
            has_info_flag = true;
        }
    }
    !(is_ui && !has_info_flag)
}

fn main() -> ExitCode {
    if should_attach_parent_console_for(
        std::env::args_os(),
        std::env::var_os("LUMOS_NO_ATTACH_CONSOLE").as_deref(),
    ) {
        let _ = lumos_win32::attach_parent_console();
    }

    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let args = CliArgs::parse();

    if top_level_mode_count(&args) > 1 {
        eprintln!(
            "Error: --daemon, --ui, --unlock-gamma, --setup-hdr, and `cli` are mutually exclusive."
        );
        return ExitCode::from(2);
    }

    if args.ui {
        let target = if args.dashboard {
            lumos_ui::UiLaunchTarget::Dashboard
        } else {
            lumos_ui::UiLaunchTarget::Flyout
        };
        if let Err(err) = lumos_ui::run_ui_with_options(target, args.start_hidden) {
            tracing::error!("Lumos UI failed: {err}");
            std::process::exit(1);
        }
        return ExitCode::SUCCESS;
    }

    if args.unlock_gamma {
        return handle_unlock_gamma(args.unlock_gamma_elevated);
    }

    if args.setup_hdr {
        return handle_setup_hdr(args.uninstall, args.setup_hdr_elevated);
    }

    if let Some(spec) = args.install_custom_mhc2 {
        return handle_install_custom_mhc2(&spec, args.install_custom_mhc2_elevated);
    }

    if let Some(TopSubcommand::Cli { action }) = args.command {
        return handle_cli(action);
    }

    // Default or explicit --daemon
    if let Err(err) = lumos_daemon::run_daemon() {
        match err {
            lumos_daemon::DaemonError::AlreadyRunning => {
                eprintln!("Lumos daemon is already running.");
            }
            other => {
                tracing::error!(error = %other, "Lumos daemon exited with error");
            }
        }
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}

fn handle_unlock_gamma(elevated_attempt: bool) -> ExitCode {
    match unlock_extended_gamma_range(elevated_attempt) {
        Ok(UnlockOutcome::AlreadyUnlocked) => {
            println!("Extended GDI gamma range (GdiIcmGammaRange = 256) is already enabled.");
            ExitCode::SUCCESS
        }
        Ok(UnlockOutcome::UnlockedDirect { reboot_required })
        | Ok(UnlockOutcome::UnlockedElevated { reboot_required }) => {
            if reboot_required {
                println!(
                    "Unlocked extended GDI gamma range (GdiIcmGammaRange = 256). Reboot Windows for full-range gamma ramps (< 0.502 scale) to take effect."
                );
            } else {
                println!("Unlocked extended GDI gamma range (GdiIcmGammaRange = 256).");
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("Failed to unlock extended GDI gamma range: {err}");
            ExitCode::FAILURE
        }
    }
}

fn handle_setup_hdr(uninstall: bool, elevated_attempt: bool) -> ExitCode {
    match setup_hdr_profiles(uninstall, elevated_attempt) {
        Ok(HdrSetupOutcome::AlreadyInstalled { count }) => {
            println!("Lumos MHC2 HDR color profiles ({count} profiles) are already installed.");
            ExitCode::SUCCESS
        }
        Ok(HdrSetupOutcome::InstalledDirect { count })
        | Ok(HdrSetupOutcome::InstalledElevated { count }) => {
            println!("Installed {count} Lumos MHC2 HDR color profiles.");
            ExitCode::SUCCESS
        }
        Ok(HdrSetupOutcome::AlreadyUninstalled) => {
            println!("No Lumos MHC2 HDR color profiles are installed.");
            ExitCode::SUCCESS
        }
        Ok(HdrSetupOutcome::UninstalledDirect { removed })
        | Ok(HdrSetupOutcome::UninstalledElevated { removed }) => {
            println!("Removed {removed} Lumos MHC2 HDR color profiles.");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("Failed to configure Lumos MHC2 HDR color profiles: {err}");
            ExitCode::FAILURE
        }
    }
}

fn handle_install_custom_mhc2(spec: &str, elevated_attempt: bool) -> ExitCode {
    let key = match CustomMhc2Key::parse_cli_spec(spec) {
        Ok(k) => k,
        Err(err) => {
            eprintln!("Invalid custom MHC2 profile specification: {err}");
            return ExitCode::from(2);
        }
    };
    match install_custom_mhc2_key(key, elevated_attempt) {
        Ok(CustomMhc2InstallOutcome::AlreadyInstalled) => {
            println!(
                "Custom Lumos MHC2 profile {} is already installed.",
                key.filename()
            );
            ExitCode::SUCCESS
        }
        Ok(
            CustomMhc2InstallOutcome::InstalledDirect | CustomMhc2InstallOutcome::InstalledElevated,
        ) => {
            println!("Installed custom Lumos MHC2 profile {}.", key.filename());
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("Failed to install custom Lumos MHC2 profile: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{
        BackendArg, ConfigAction, HotkeyActionArg, HotkeyActionSub, MonitorAction, ProfilesAction,
        RuleAction, RuleActionArg, resolve_ipc_pipe_name_from,
    };
    use lumos_core::ipc::{IPC_PIPE_NAME, MonitorColorMode};
    use lumos_core::state::OverrideSource;

    #[test]
    fn cli_args_parse_modes_and_subcommands() {
        let ui = CliArgs::try_parse_from(["lumos", "--ui"]).unwrap();
        assert!(ui.ui);
        assert!(!ui.dashboard);
        assert!(!ui.daemon);

        let dash = CliArgs::try_parse_from(["lumos", "--ui", "--dashboard"]).unwrap();
        assert!(dash.ui);
        assert!(dash.dashboard);
        assert!(CliArgs::try_parse_from(["lumos", "--dashboard"]).is_err());

        let hidden = CliArgs::try_parse_from(["lumos", "--ui", "--start-hidden"]).unwrap();
        assert!(hidden.ui);
        assert!(hidden.start_hidden);
        assert!(!hidden.dashboard);

        let hidden_dash =
            CliArgs::try_parse_from(["lumos", "--ui", "--dashboard", "--start-hidden"]).unwrap();
        assert!(hidden_dash.ui);
        assert!(hidden_dash.dashboard);
        assert!(hidden_dash.start_hidden);

        // `--start-hidden` is a modifier of `--ui`, never a standalone mode.
        assert!(CliArgs::try_parse_from(["lumos", "--start-hidden"]).is_err());
        assert!(CliArgs::try_parse_from(["lumos", "--dashboard", "--start-hidden"]).is_err());
        assert!(CliArgs::try_parse_from(["lumos", "--daemon", "--start-hidden"]).is_err());
        assert!(CliArgs::try_parse_from(["lumos", "--unlock-gamma", "--start-hidden"]).is_err());

        let unlock =
            CliArgs::try_parse_from(["lumos", "--unlock-gamma", "--unlock-gamma-elevated"])
                .unwrap();
        assert!(unlock.unlock_gamma);
        assert!(unlock.unlock_gamma_elevated);

        let mons = CliArgs::try_parse_from(["lumos", "cli", "monitors", "--json"]).unwrap();
        assert!(matches!(
            mons.command,
            Some(TopSubcommand::Cli {
                action: CliAction::Monitors { json: true }
            })
        ));

        let pause = CliArgs::try_parse_from(["lumos", "cli", "pause", "--minutes", "15"]).unwrap();
        assert!(matches!(
            pause.command,
            Some(TopSubcommand::Cli {
                action: CliAction::Pause {
                    minutes: Some(15),
                    until_sunrise: false,
                    json: false,
                }
            })
        ));
        assert!(
            CliArgs::try_parse_from([
                "lumos",
                "cli",
                "pause",
                "--minutes",
                "15",
                "--until-sunrise"
            ])
            .is_err()
        );
        assert!(CliArgs::try_parse_from(["lumos", "cli", "pause", "--minutes", "0"]).is_err());

        // Per-monitor pause (#75): minutes / until-sunrise / indefinite / clear forms.
        let mon_pause = CliArgs::try_parse_from([
            "lumos",
            "cli",
            "monitor",
            "pause",
            "MON_2",
            "--minutes",
            "30",
        ])
        .unwrap();
        assert!(matches!(
            mon_pause.command,
            Some(TopSubcommand::Cli {
                action: CliAction::Monitor {
                    action: MonitorAction::Pause {
                        minutes: Some(30),
                        until_sunrise: false,
                        clear: false,
                        json: false,
                        ..
                    }
                }
            })
        ));
        assert!(
            CliArgs::try_parse_from([
                "lumos",
                "cli",
                "monitor",
                "pause",
                "MON_2",
                "--until-sunrise"
            ])
            .is_ok()
        );
        assert!(
            CliArgs::try_parse_from(["lumos", "cli", "monitor", "pause", "MON_2", "--clear"])
                .is_ok()
        );
        assert!(
            CliArgs::try_parse_from([
                "lumos",
                "cli",
                "monitor",
                "pause",
                "MON_2",
                "--minutes",
                "30",
                "--until-sunrise"
            ])
            .is_err()
        );
        assert!(
            CliArgs::try_parse_from([
                "lumos",
                "cli",
                "monitor",
                "pause",
                "MON_2",
                "--minutes",
                "0"
            ])
            .is_err()
        );
        assert!(
            CliArgs::try_parse_from([
                "lumos",
                "cli",
                "monitor",
                "pause",
                "MON_2",
                "--clear",
                "--minutes",
                "30"
            ])
            .is_err()
        );

        let set_cmd = CliArgs::try_parse_from([
            "lumos",
            "cli",
            "set",
            "--monitor",
            "DEL_1",
            "--kelvin",
            "3400",
            "--hw-brightness",
            "60",
            "--commit-hardware",
        ])
        .unwrap();
        assert!(matches!(
            set_cmd.command,
            Some(TopSubcommand::Cli {
                action: CliAction::Set {
                    monitor: Some(_),
                    kelvin: Some(3400),
                    sw_brightness: None,
                    hw_brightness: Some(60),
                    commit_hardware: true,
                    json: false,
                }
            })
        ));

        let setup_hdr = CliArgs::try_parse_from([
            "lumos",
            "--setup-hdr",
            "--uninstall",
            "--setup-hdr-elevated",
        ])
        .unwrap();
        assert!(setup_hdr.setup_hdr);
        assert!(setup_hdr.uninstall);
        assert!(setup_hdr.setup_hdr_elevated);
        assert!(CliArgs::try_parse_from(["lumos", "--uninstall"]).is_err());
        assert!(CliArgs::try_parse_from(["lumos", "--setup-hdr-elevated"]).is_err());

        let custom_mhc2 = CliArgs::try_parse_from([
            "lumos",
            "--install-custom-mhc2",
            "1000,120,50,60",
            "--install-custom-mhc2-elevated",
        ])
        .unwrap();
        assert_eq!(
            custom_mhc2.install_custom_mhc2.as_deref(),
            Some("1000,120,50,60")
        );
        assert!(custom_mhc2.install_custom_mhc2_elevated);
        assert!(CliArgs::try_parse_from(["lumos", "--install-custom-mhc2-elevated"]).is_err());

        assert_eq!(MonitorColorMode::from_flags(false, false).label(), "SDR");
        assert_eq!(MonitorColorMode::from_flags(false, true).label(), "ACM");
        assert_eq!(MonitorColorMode::from_flags(true, false).label(), "HDR");

        let prof = CliArgs::try_parse_from(["lumos", "cli", "profile", "darkroom"]).unwrap();
        assert!(matches!(
            prof.command,
            Some(TopSubcommand::Cli {
                action: CliAction::Profile { .. }
            })
        ));

        let cfg_get = CliArgs::try_parse_from(["lumos", "cli", "config", "get", "--json"]).unwrap();
        assert!(matches!(
            cfg_get.command,
            Some(TopSubcommand::Cli {
                action: CliAction::Config {
                    action: ConfigAction::Get { json: true }
                }
            })
        ));

        assert!(CliArgs::try_parse_from(["lumos", "cli", "config", "patch"]).is_err());
        assert!(
            CliArgs::try_parse_from([
                "lumos",
                "cli",
                "config",
                "patch",
                "--json",
                "{}",
                "--file",
                "patch.json"
            ])
            .is_err()
        );
        let cfg_patch = CliArgs::try_parse_from([
            "lumos",
            "cli",
            "config",
            "patch",
            "--json",
            r#"{"schedule":{"night_kelvin":2700}}"#,
            "--output-json",
        ])
        .unwrap();
        assert!(matches!(
            cfg_patch.command,
            Some(TopSubcommand::Cli {
                action: CliAction::Config {
                    action: ConfigAction::Patch {
                        output_json: true,
                        ..
                    }
                }
            })
        ));

        assert_eq!(resolve_ipc_pipe_name_from(None), IPC_PIPE_NAME);
        assert_eq!(
            resolve_ipc_pipe_name_from(Some(std::ffi::OsStr::new("   "))),
            IPC_PIPE_NAME
        );
        assert_eq!(
            resolve_ipc_pipe_name_from(Some(std::ffi::OsStr::new(r"\\.\pipe\test_lumos"))),
            r"\\.\pipe\test_lumos"
        );

        let prof_list =
            CliArgs::try_parse_from(["lumos", "cli", "profiles", "list", "--json"]).unwrap();
        assert!(matches!(
            prof_list.command,
            Some(TopSubcommand::Cli {
                action: CliAction::Profiles {
                    action: ProfilesAction::List { json: true }
                }
            })
        ));

        let prof_set = CliArgs::try_parse_from([
            "lumos",
            "cli",
            "profiles",
            "set",
            "focus_warm",
            "--kelvin",
            "3600",
            "--sw-brightness",
            "85",
            "--hw-brightness",
            "65",
            "--tint-rgb",
            "1.0,0.85,0.7",
            "--json",
        ])
        .unwrap();
        assert!(matches!(
            prof_set.command,
            Some(TopSubcommand::Cli {
                action: CliAction::Profiles {
                    action: ProfilesAction::Set {
                        kelvin: Some(3600),
                        sw_brightness: Some(85),
                        hw_brightness: Some(65),
                        clear_hw_brightness: false,
                        clear_tint: false,
                        json: true,
                        ..
                    }
                }
            })
        ));

        assert!(
            CliArgs::try_parse_from([
                "lumos",
                "cli",
                "profiles",
                "set",
                "focus_warm",
                "--hw-brightness",
                "50",
                "--clear-hw-brightness",
            ])
            .is_err()
        );
        assert!(
            CliArgs::try_parse_from([
                "lumos",
                "cli",
                "profiles",
                "set",
                "focus_warm",
                "--tint-rgb",
                "1,0.5,0.5",
                "--clear-tint",
            ])
            .is_err()
        );
        assert!(
            CliArgs::try_parse_from([
                "lumos",
                "cli",
                "profiles",
                "set",
                "focus_warm",
                "--kelvin",
                "500",
            ])
            .is_err()
        );

        let rule_set = CliArgs::try_parse_from([
            "lumos",
            "cli",
            "rule",
            "set",
            "Code",
            "--action",
            "profile",
            "--profile",
            "darkroom",
            "--json",
        ])
        .unwrap();
        assert!(matches!(
            rule_set.command,
            Some(TopSubcommand::Cli {
                action: CliAction::Rule {
                    action: RuleAction::Set {
                        action: RuleActionArg::Profile,
                        json: true,
                        ..
                    }
                }
            })
        ));
        assert!(
            CliArgs::try_parse_from(
                ["lumos", "cli", "rule", "set", "Code", "--action", "profile",]
            )
            .is_err()
        );

        let mon_set = CliArgs::try_parse_from([
            "lumos",
            "cli",
            "monitor",
            "set",
            "MOCK_SDR_1",
            "--sync-with-master",
            "false",
            "--kelvin-offset",
            "-350",
            "--brightness-offset",
            "-15",
            "--backend",
            "mhc2",
            "--custom-tint-enabled",
            "true",
            "--custom-tint",
            "1.0,0.9,0.8",
            "--json",
        ])
        .unwrap();
        assert!(matches!(
            mon_set.command,
            Some(TopSubcommand::Cli {
                action: CliAction::Monitor {
                    action: MonitorAction::Set {
                        sync_with_master: Some(false),
                        kelvin_offset: Some(-350),
                        brightness_offset: Some(-15),
                        backend: Some(BackendArg::Mhc2),
                        custom_tint_enabled: Some(true),
                        json: true,
                        ..
                    }
                }
            })
        ));
        assert!(
            CliArgs::try_parse_from([
                "lumos",
                "cli",
                "monitor",
                "set",
                "MOCK_SDR_1",
                "--kelvin-offset",
                "-2001",
            ])
            .is_err()
        );
        assert!(
            CliArgs::try_parse_from([
                "lumos",
                "cli",
                "monitor",
                "set",
                "MOCK_SDR_1",
                "--brightness-offset",
                "51",
            ])
            .is_err()
        );

        let hk_set = CliArgs::try_parse_from([
            "lumos",
            "cli",
            "hotkey",
            "set",
            "toggle-pause",
            "Win + Alt + P",
            "--json",
        ])
        .unwrap();
        assert!(matches!(
            hk_set.command,
            Some(TopSubcommand::Cli {
                action: CliAction::Hotkey {
                    action: HotkeyActionSub::Set {
                        action: HotkeyActionArg::TogglePause,
                        json: true,
                        ..
                    }
                }
            })
        ));
        let hk_clear =
            CliArgs::try_parse_from(["lumos", "cli", "hotkey", "clear", "brightness_up"]).unwrap();
        assert!(matches!(
            hk_clear.command,
            Some(TopSubcommand::Cli {
                action: CliAction::Hotkey {
                    action: HotkeyActionSub::Clear {
                        action: HotkeyActionArg::BrightnessUp,
                        json: false,
                    }
                }
            })
        ));

        let events_json = CliArgs::try_parse_from(["lumos", "cli", "events", "--json"]).unwrap();
        assert!(matches!(
            events_json.command,
            Some(TopSubcommand::Cli {
                action: CliAction::Events { json: true }
            })
        ));
    }

    #[test]
    fn mode_count_detects_mutually_exclusive_flags() {
        let both = CliArgs::try_parse_from(["lumos", "--ui", "--daemon"]).unwrap();
        assert_eq!(top_level_mode_count(&both), 2);

        let ui_dash = CliArgs::try_parse_from(["lumos", "--ui", "--dashboard"]).unwrap();
        assert_eq!(top_level_mode_count(&ui_dash), 1);
        let dash_conflict =
            CliArgs::try_parse_from(["lumos", "--daemon", "--ui", "--dashboard"]).unwrap();
        assert_eq!(top_level_mode_count(&dash_conflict), 2);

        // `--start-hidden` rides along with `--ui` and never counts as a mode.
        let ui_hidden = CliArgs::try_parse_from(["lumos", "--ui", "--start-hidden"]).unwrap();
        assert_eq!(top_level_mode_count(&ui_hidden), 1);
        let ui_dash_hidden =
            CliArgs::try_parse_from(["lumos", "--ui", "--dashboard", "--start-hidden"]).unwrap();
        assert_eq!(top_level_mode_count(&ui_dash_hidden), 1);
        let hidden_conflict =
            CliArgs::try_parse_from(["lumos", "--daemon", "--ui", "--start-hidden"]).unwrap();
        assert_eq!(top_level_mode_count(&hidden_conflict), 2);

        let elevated =
            CliArgs::try_parse_from(["lumos", "--unlock-gamma", "--unlock-gamma-elevated"])
                .unwrap();
        assert_eq!(top_level_mode_count(&elevated), 1);

        // Passing the internal elevated flag without --unlock-gamma must fail parsing
        // instead of falling through to daemon startup.
        assert!(CliArgs::try_parse_from(["lumos", "--unlock-gamma-elevated"]).is_err());
    }

    #[test]
    fn tray_ui_detach_marker_suppresses_console_attach_only_for_ui_mode() {
        use std::ffi::OsStr;

        assert!(should_attach_parent_console_for(["lumos", "--ui"], None));
        assert!(!should_attach_parent_console_for(
            ["lumos", "--ui"],
            Some(OsStr::new("1"))
        ));
        assert!(!should_attach_parent_console_for(
            ["lumos", "--ui", "--dashboard"],
            Some(OsStr::new("1"))
        ));
        assert!(should_attach_parent_console_for(
            ["lumos", "--ui", "--dashboard"],
            None
        ));
        assert!(should_attach_parent_console_for(
            ["lumos", "--ui", "--dashboard", "--help"],
            Some(OsStr::new("1"))
        ));
        assert!(should_attach_parent_console_for(
            ["lumos", "--ui", "--help"],
            Some(OsStr::new("1"))
        ));
        assert!(should_attach_parent_console_for(
            ["lumos", "--daemon"],
            Some(OsStr::new("1"))
        ));
        assert!(should_attach_parent_console_for(
            ["lumos", "cli", "status"],
            Some(OsStr::new("1"))
        ));
    }

    #[test]
    fn rgb_triplet_parser_and_human_event_formatter_handle_valid_and_invalid_inputs() {
        use lumos_core::ipc::{ColorBackendKind, DaemonEvent, DaemonStatus, MonitorStatus};
        use lumos_core::schedule::SolarPhase;
        use std::collections::BTreeMap;

        let parsed = crate::cli::parse_rgb_triplet(" 1.0, 0.5 , 0.25 ").expect("valid rgb");
        assert!((parsed[0] - 1.0).abs() < 1e-6);
        assert!((parsed[1] - 0.5).abs() < 1e-6);
        assert!((parsed[2] - 0.25).abs() < 1e-6);

        for bad in [
            "1.0,0.5",
            "1.0,0.5,0.2,0.1",
            "-0.1,0.5,0.5",
            "1.0,1.2,0.5",
            "NaN,0.5,0.5",
            "inf,0.5,0.5",
            "abc,0.5,0.5",
        ] {
            assert!(
                crate::cli::parse_rgb_triplet(bad).is_err(),
                "expected RGB triplet '{bad}' to fail"
            );
        }

        let mut hk_errors = BTreeMap::new();
        hk_errors.insert("toggle_pause".to_string(), "conflict".to_string());
        let st = DaemonStatus {
            version: "0.2.0".to_string(),
            active_source: OverrideSource::Scheduled,
            solar_phase: SolarPhase::SunsetTransition,
            next_event: None,
            pause_remaining_secs: None,
            timed_profile_name: None,
            timed_profile_remaining_secs: None,
            extended_gamma_unlocked: false,
            hdr_profiles_installed: true,
            hotkey_errors: hk_errors,
            has_manual_offset: false,
            schedule_preview_active: false,
            grayscale_enabled: false,
            smart_lighting: lumos_core::ipc::SmartLightingStatus::default(),
            als: Default::default(),
            monitors: vec![MonitorStatus {
                id: "MON_A".to_string(),
                friendly_name: "Monitor A".to_string(),
                is_primary: true,
                hdr_active: false,
                acm_active: false,
                supports_ddcci: true,
                supports_wmi_brightness: false,
                current_kelvin: 3800,
                software_brightness: 1.0,
                hardware_brightness: Some(80),
                override_source: OverrideSource::Scheduled,
                rgb_gain_capabilities: None,
                ddc_capabilities: None,
                hardware_contrast_percent: None,
                input_source: None,
                color_preset: None,
                active_backend: ColorBackendKind::Gdi,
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
        };

        let s_line =
            crate::cli::format_human_event(&DaemonEvent::StateChanged(Box::new(st.clone())));
        assert!(s_line.contains("[state_changed]"));
        assert!(s_line.contains("MON_A=3800K(gdi)"));
        assert!(s_line.contains("hotkey_errors=1"));

        let t_line = crate::cli::format_human_event(&DaemonEvent::TopologyChanged {
            monitors: st.monitors,
        });
        assert!(t_line.contains("[topology_changed]"));
        assert!(t_line.contains("MON_A"));

        let h_line = crate::cli::format_human_event(&DaemonEvent::HdrModeChanged {
            monitor_id: "MON_A".to_string(),
            hdr_active: true,
            acm_active: true,
        });
        assert!(h_line.contains("[hdr_mode_changed]"));
        assert!(h_line.contains("hdr_active=true"));
        assert!(h_line.contains("acm_active=true"));
    }
}
