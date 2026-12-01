#![forbid(unsafe_code)]

use std::process::{Command, Stdio};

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
    assert!(
        help_out.contains("--dashboard"),
        "missing --dashboard flag"
    );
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
