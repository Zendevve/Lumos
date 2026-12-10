# Lumos

Windows-first, Rust-native display comfort and hardware control utility built with **GPUI (`gpui-kit`)**. Unifies circadian color temperature scheduling, per-monitor color/tint calibration, EEPROM-safe DDC/CI + WMI hardware brightness control, and Windows 11 HDR/gaming awareness into a single native binary.

## Architecture Overview

Lumos separates background orchestration from GPU-accelerated UI in one binary (`lumos.exe`):

- `lumos.exe --daemon` — Headless Win32 system tray host, `SetWinEventHook` foreground/fullscreen monitor, NOAA solar scheduler, display HAL worker threads, and Named Pipe JSON-RPC server (`\\.\pipe\lumos-ipc-v1`). Zero DirectX/VRAM usage. Default mode when no flags or subcommands are passed.
- `lumos.exe --ui` — On-demand `gpui-kit` flyout popover & settings drawer; tears down after 15 s hidden idle so VRAM returns to 0 MB.
- `lumos.exe --unlock-gamma` — Elevated UAC helper setting `GdiIcmGammaRange = 256` to unlock deep warm/dim GDI gamma ramps below Windows' `0.502` channel floor.
- `lumos.exe cli <cmd>` — Instant CLI client over `\\.\pipe\lumos-ipc-v1` (plus direct local display inspection via `cli monitors`).

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md), [docs/PRD.md](docs/PRD.md), [docs/SPEC.md](docs/SPEC.md), [docs/ROADMAP.md](docs/ROADMAP.md), [GLOSSARY.md](GLOSSARY.md), and [docs/adr/](docs/adr/).

## Prerequisites (Windows)

- **Rust**: `>= 1.90` (Edition 2024) via [rustup](https://rustup.rs/)
- **C++ / Windows SDK**: Visual Studio Build Tools (`Desktop development with C++`) with Windows 10/11 SDK

## Usage

### Running the Daemon, UI, and Gamma Unlock

```powershell
# Start the background daemon (tray icon, solar scheduler, hotkeys, Named Pipe IPC)
# Omit --daemon to invoke the same default mode; set RUST_LOG=info or debug for logs.
$env:RUST_LOG = "info"
cargo run -p lumos-bin -- --daemon

# Open the on-demand GPUI flyout popover & settings drawer (also triggered from tray left-click)
cargo run -p lumos-bin -- --ui

# Unlock Windows extended GDI gamma range (prompts UAC; reboot required when newly enabled)
cargo run -p lumos-bin -- --unlock-gamma | Out-Host
```

Configuration defaults to `%APPDATA%\Lumos\config.toml`; the `LUMOS_CONFIG_PATH` environment override and an exe-local `lumos.toml` take precedence when present (see [docs/SPEC.md](docs/SPEC.md) for resolution order, schema, and default hotkeys). On daemon exit (`Ctrl+C`, tray **Exit**, `cli shutdown`, or Windows shutdown/logoff), Lumos restores neutral `6500K` gamma ramps on all managed monitors.

### PowerShell Note for GUI-Subsystem CLI Output

`lumos.exe` targets the Windows GUI subsystem (`windows_subsystem = "windows"`) so Explorer and Windows autostart launches never flash a console window, and attaches to the parent console when invoked from a terminal. Because PowerShell does not wait for standalone GUI-subsystem executables or synchronize their attached console output before showing the next prompt, pipe standalone `lumos.exe` commands to `| Out-Host` (or redirect output / use `cmd /c`) in PowerShell (`cargo run` already acts as a synchronous console wrapper, while `| Out-Host` remains harmless and consistent):

```powershell
# PowerShell: pipe to Out-Host so output stays synchronous in the terminal
.\target\release\lumos.exe cli status | Out-Host
.\target\release\lumos.exe cli monitors --json | Out-Host
.\target\release\lumos.exe --help | Out-Host
.\target\release\lumos.exe --daemon | Out-Host
```

### CLI Commands (`lumos cli`)

```powershell
# Inspect detected monitors, HDR state, DDC/CI/WMI capabilities, and GdiIcmGammaRange (works without daemon)
cargo run -p lumos-bin -- cli monitors | Out-Host
cargo run -p lumos-bin -- cli monitors --json | Out-Host

# Query active daemon status, solar phase, next transition, and per-monitor state
cargo run -p lumos-bin -- cli status | Out-Host
cargo run -p lumos-bin -- cli status --json | Out-Host

# Pause color shifting (indefinitely, for N minutes, or until next sunrise)
cargo run -p lumos-bin -- cli pause | Out-Host
cargo run -p lumos-bin -- cli pause --minutes 15 | Out-Host
cargo run -p lumos-bin -- cli pause --until-sunrise | Out-Host

# Clear active pauses/overrides and return to the scheduled curve
cargo run -p lumos-bin -- cli auto | Out-Host

# Override color temperature (1000..=10000K), sw-brightness (0.1..=1.0), and/or hw-brightness (0..=100)
cargo run -p lumos-bin -- cli set --kelvin 3400 --sw-brightness 0.9 | Out-Host
cargo run -p lumos-bin -- cli set --monitor <MONITOR_ID> --hw-brightness 60 --commit-hardware | Out-Host

# Apply a built-in preset (warm, reading, darkroom, movie, neutral, ember, candle, warm_incandescent, incandescent, halogen, fluorescent, sunlight) or custom config profile
cargo run -p lumos-bin -- cli profile reading | Out-Host

# Gracefully stop the running daemon and restore neutral 6500K gamma
cargo run -p lumos-bin -- cli shutdown | Out-Host
```

## Build & Verification

```powershell
# Run pure core unit tests (no Windows GUI required)
cargo test -p lumos-core

# Run full workspace test suite
cargo test --workspace

# Format & lint entire workspace
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings

# Build debug workspace or release binary
cargo build --workspace
cargo build --release -p lumos-bin
```

## Licensing

Lumos is proprietary software licensed under the [Copyright Notice and Limited Personal Use Terms](LICENSE). You may download, view, study, fork, install, and run it solely for personal, non-commercial use. Modification, redistribution, and commercial use require prior written permission from the copyright holder. See [LICENSE](LICENSE) for the full terms.
