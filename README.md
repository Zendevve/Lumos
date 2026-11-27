# Lumos

Windows-first, Rust-native display comfort and hardware control utility built with **GPUI (`gpui-kit`)**. Unifies circadian color temperature scheduling, per-monitor color/tint calibration, EEPROM-safe DDC/CI + WMI hardware brightness control, and Windows 11 HDR/gaming awareness into a single native binary.

## Architecture Overview

Lumos separates background orchestration from GPU-accelerated UI in one binary (`lumos.exe`):

- `lumos.exe --daemon` — Headless Win32 system tray host, `SetWinEventHook` foreground/fullscreen monitor, NOAA solar scheduler, display HAL worker threads, and Named Pipe JSON-RPC server (`\\.\pipe\lumos-ipc-v1`). Zero DirectX/VRAM usage.
- `lumos.exe --ui` — On-demand `gpui-kit` flyout popover & dashboard; tears down after 15 s hidden idle so VRAM returns to 0 MB.
- `lumos.exe cli <cmd>` — Instant CLI client over the same Named Pipe API.

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md), [docs/PRD.md](docs/PRD.md), [docs/SPEC.md](docs/SPEC.md), and [docs/ROADMAP.md](docs/ROADMAP.md).

## Prerequisites (Windows)

- **Rust**: `>= 1.90` (Edition 2024) via [rustup](https://rustup.rs/)
- **C++ / Windows SDK**: Visual Studio Build Tools (`Desktop development with C++`) with Windows 10/11 SDK

## Commands

```powershell
# Run pure core unit tests (no Windows GUI required)
cargo test -p lumos-core

# Format & lint entire workspace
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings

# Build entire workspace
cargo build --workspace

# Launch minimal GPUI dark flyout hello-world (Phase 0 verification)
cargo run -p lumos-bin -- --ui
```

## Licensing

Lumos is proprietary software licensed under the [Copyright Notice and Limited Personal Use Terms](LICENSE). You may download, view, study, fork, install, and run it solely for personal, non-commercial use. Modification, redistribution, and commercial use require prior written permission from the copyright holder. See [LICENSE](LICENSE) for the full terms.
