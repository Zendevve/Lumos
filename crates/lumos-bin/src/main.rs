//! Single entrypoint binary (`lumos.exe`) dispatching between `--daemon`,
//! `--ui`, `--unlock-gamma`, and `cli` commands.

use std::process::ExitCode;

use clap::{Parser, Subcommand};
use lumos_core::ipc::{IPC_PIPE_NAME, LumosCommand, PauseMode, RpcId, SetPauseParams};
use lumos_display::registry::{
    GammaRangeStatus, UnlockOutcome, read_gdi_icm_gamma_range_status, unlock_extended_gamma_range,
};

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

    /// Run elevated GdiIcmGammaRange registry unlock helper.
    #[arg(long)]
    unlock_gamma: bool,

    /// Internal flag set when re-invoked elevated by `--unlock-gamma`.
    #[arg(long, hide = true, requires = "unlock_gamma")]
    unlock_gamma_elevated: bool,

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
    /// Pause color shifting for a duration or until sunrise.
    Pause {
        #[arg(long)]
        minutes: Option<u32>,
        #[arg(long)]
        until_sunrise: bool,
    },
    /// Return to scheduled circadian curve.
    Auto,
}

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let args = CliArgs::parse();

    let mode_count = usize::from(args.daemon)
        + usize::from(args.ui)
        + usize::from(args.unlock_gamma)
        + usize::from(args.command.is_some());
    if mode_count > 1 {
        eprintln!("Error: --daemon, --ui, --unlock-gamma, and `cli` are mutually exclusive.");
        return ExitCode::from(2);
    }

    if args.ui {
        lumos_ui::run_ui();
        return ExitCode::SUCCESS;
    }

    if args.unlock_gamma {
        return handle_unlock_gamma(args.unlock_gamma_elevated);
    }

    if let Some(TopSubcommand::Cli { action }) = args.command {
        return handle_cli(action);
    }

    // Default or explicit --daemon
    if let Err(err) = lumos_daemon::run_daemon() {
        tracing::error!(error = %err, "Lumos daemon exited with error");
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

fn handle_cli(action: CliAction) -> ExitCode {
    if let CliAction::Monitors { json } = action {
        return handle_cli_monitors(json);
    }

    let cmd = match action {
        CliAction::Status { .. } => LumosCommand::GetStatus,
        CliAction::Monitors { .. } => unreachable!(),
        CliAction::Pause {
            minutes,
            until_sunrise,
        } => {
            let mode = if until_sunrise {
                PauseMode::UntilSunrise
            } else if let Some(m) = minutes {
                PauseMode::Minutes(m)
            } else {
                PauseMode::Indefinite
            };
            LumosCommand::SetPause(SetPauseParams { mode })
        }
        CliAction::Auto => LumosCommand::ReturnToAuto,
    };

    match cmd.into_request(Some(RpcId::Number(1))) {
        Ok(req) => {
            let payload = serde_json::to_string_pretty(&req).unwrap_or_default();
            println!("IPC client pending Sprint 3 (target pipe: {IPC_PIPE_NAME})\n{payload}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("Failed to encode IPC request: {err}");
            ExitCode::FAILURE
        }
    }
}

fn handle_cli_monitors(json: bool) -> ExitCode {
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
                let hdr_tag = if mon.hdr_active { "HDR" } else { "SDR" };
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
        assert!(!ui.daemon);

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
    }

    #[test]
    fn mode_count_detects_mutually_exclusive_flags() {
        let count_modes = |args: &CliArgs| {
            usize::from(args.daemon)
                + usize::from(args.ui)
                + usize::from(args.unlock_gamma)
                + usize::from(args.command.is_some())
        };
        let both = CliArgs::try_parse_from(["lumos", "--ui", "--daemon"]).unwrap();
        assert_eq!(count_modes(&both), 2);

        let elevated =
            CliArgs::try_parse_from(["lumos", "--unlock-gamma", "--unlock-gamma-elevated"])
                .unwrap();
        assert_eq!(count_modes(&elevated), 1);

        // Passing the internal elevated flag without --unlock-gamma must fail parsing
        // instead of falling through to daemon startup.
        assert!(CliArgs::try_parse_from(["lumos", "--unlock-gamma-elevated"]).is_err());
    }
}
