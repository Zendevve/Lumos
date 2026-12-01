//! Single entrypoint binary (`lumos.exe`) dispatching between `--daemon`,
//! `--ui`, `--unlock-gamma`, and `cli` commands.

#![cfg_attr(windows, windows_subsystem = "windows")]
#![forbid(unsafe_code)]

use std::process::ExitCode;
use std::time::Duration;

use clap::{Parser, Subcommand};
use lumos_core::ipc::{
    ApplyProfileParams, DaemonStatus, IPC_PIPE_NAME, LumosCommand, MonitorColorMode, PauseMode,
    SetOverrideParams, SetPauseParams,
};
use lumos_display::mhc2::{
    CustomMhc2InstallOutcome, CustomMhc2Key, HdrSetupOutcome, install_custom_mhc2_key,
    setup_hdr_profiles,
};
use lumos_display::registry::{
    GammaRangeStatus, UnlockOutcome, read_gdi_icm_gamma_range_status, unlock_extended_gamma_range,
};
use lumos_win32::pipe::send_command_sync;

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

#[derive(Debug, Subcommand)]
enum CliAction {
    /// Query daemon status.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Enumerate detected displays and hardware capabilities.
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
    /// Apply a configured or built-in preset profile (e.g. reading, darkroom, movie, neutral).
    Profile {
        name: String,
        #[arg(long)]
        json: bool,
    },
    /// Gracefully shut down the running Lumos daemon.
    Shutdown {
        #[arg(long)]
        json: bool,
    },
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

    let mode_count = usize::from(args.daemon)
        + usize::from(args.ui)
        + usize::from(args.unlock_gamma)
        + usize::from(args.setup_hdr)
        + usize::from(args.install_custom_mhc2.is_some())
        + usize::from(args.command.is_some());
    if mode_count > 1 {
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
        if let Err(err) = lumos_ui::run_ui_with_target(target) {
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

fn handle_cli(action: CliAction) -> ExitCode {
    if let CliAction::Monitors { json } = action {
        return handle_cli_monitors(json);
    }

    let (cmd, json, is_shutdown) = match action {
        CliAction::Status { json } => (LumosCommand::GetStatus, json, false),
        CliAction::Monitors { .. } => unreachable!(),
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
            (LumosCommand::SetPause(SetPauseParams { mode }), json, false)
        }
        CliAction::Auto { json } => (LumosCommand::ReturnToAuto, json, false),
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
            (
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
        CliAction::Profile { name, json } => (
            LumosCommand::ApplyProfile(ApplyProfileParams { name }),
            json,
            false,
        ),
        CliAction::Shutdown { json } => (LumosCommand::Shutdown, json, true),
    };

    const IPC_TIMEOUT: Duration = Duration::from_secs(3);
    let resp = match send_command_sync(IPC_PIPE_NAME, cmd, IPC_TIMEOUT) {
        Ok(r) => r,
        Err(err) => {
            eprintln!("Failed to communicate with Lumos daemon on {IPC_PIPE_NAME}: {err}");
            return ExitCode::FAILURE;
        }
    };

    if let Some(err) = resp.error {
        if json {
            let payload =
                serde_json::to_string_pretty(&err).unwrap_or_else(|_| err.message.clone());
            println!("{payload}");
        } else {
            eprintln!("Daemon RPC error ({}): {}", err.code, err.message);
        }
        return ExitCode::FAILURE;
    }

    let result = resp.result.unwrap_or(serde_json::Value::Null);
    if json {
        match serde_json::to_string_pretty(&result) {
            Ok(text) => println!("{text}"),
            Err(err) => {
                eprintln!("Failed to serialize response: {err}");
                return ExitCode::FAILURE;
            }
        }
        return ExitCode::SUCCESS;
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
        "Lumos v{} | source={} | phase={:?} | next={} | extended_gamma={} | hdr_profiles={}{}",
        status.version,
        status.active_source,
        status.solar_phase,
        next_str,
        status.extended_gamma_unlocked,
        status.hdr_profiles_installed,
        pause_str,
    );
    if status.monitors.is_empty() {
        println!("  (no active displays reported)");
    } else {
        for m in &status.monitors {
            let primary = if m.is_primary { " [primary]" } else { "" };
            let hdr = m.color_mode().label();
            let hw = m
                .hardware_brightness
                .map_or_else(|| "n/a".to_string(), |v| format!("{v}%"));
            println!(
                "  - {} ({}){} | {} | backend={} | {}K | sw={:.0}% | hw={} | {}",
                m.id,
                m.friendly_name,
                primary,
                hdr,
                m.active_backend.as_str(),
                m.current_kelvin,
                m.software_brightness * 100.0,
                hw,
                m.override_source,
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

    let gamma_status = read_gdi_icm_gamma_range_status();
    let hdr_installed = backend.are_hdr_profiles_installed();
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
                serde_json::json!({
                    "id": mon.id,
                    "device_name": mon.device_name,
                    "friendly_name": mon.friendly_name,
                    "is_primary": mon.is_primary,
                    "is_internal_panel": mon.is_internal_panel,
                    "hdr_active": mon.hdr_active,
                    "acm_active": mon.acm_active,
                    "supports_gdi_gamma": mon.supports_gdi_gamma,
                    "supports_ddcci": mon.supports_ddcci,
                    "supports_wmi_brightness": mon.supports_wmi_brightness,
                    "hardware_brightness": hw,
                    "bounds": mon.bounds,
                })
            })
            .collect();
        let payload = serde_json::json!({
            "extended_gamma_unlocked": gamma_status.is_unlocked(),
            "hdr_profiles_installed": hdr_installed,
            "gdi_icm_gamma_range": gamma_status,
            "monitors": json_monitors,
        });
        match serde_json::to_string_pretty(&payload) {
            Ok(text) => {
                println!("{text}");
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("Failed to serialize monitor report: {err}");
                ExitCode::FAILURE
            }
        }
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
                println!(
                    "- {} ({}){} | {} | {} | gdi={} ddcci={} wmi={} | hw_brightness={} | {}x{}+{}+{}",
                    mon.id.0,
                    mon.friendly_name,
                    primary_tag,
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
    use super::*;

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
    }

    #[test]
    fn mode_count_detects_mutually_exclusive_flags() {
        let count_modes = |args: &CliArgs| {
            usize::from(args.daemon)
                + usize::from(args.ui)
                + usize::from(args.unlock_gamma)
                + usize::from(args.setup_hdr)
                + usize::from(args.command.is_some())
        };
        let both = CliArgs::try_parse_from(["lumos", "--ui", "--daemon"]).unwrap();
        assert_eq!(count_modes(&both), 2);

        let ui_dash = CliArgs::try_parse_from(["lumos", "--ui", "--dashboard"]).unwrap();
        assert_eq!(count_modes(&ui_dash), 1);
        let dash_conflict =
            CliArgs::try_parse_from(["lumos", "--daemon", "--ui", "--dashboard"]).unwrap();
        assert_eq!(count_modes(&dash_conflict), 2);

        let elevated =
            CliArgs::try_parse_from(["lumos", "--unlock-gamma", "--unlock-gamma-elevated"])
                .unwrap();
        assert_eq!(count_modes(&elevated), 1);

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
}
