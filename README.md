<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/branding/lumos-lockup-dark.svg">
    <img alt="Lumos" src="assets/branding/lumos-lockup-light.svg" width="360">
  </picture>
</p>

# Lumos

Windows-first Rust utility for display comfort and hardware control: circadian Color Temperature scheduling, per-Monitor calibration, and EEPROM Guard Hardware Brightness — one binary (`lumos.exe`), GPUI (`gpui-kit`) front end.

Brand assets and usage: [docs/BRAND.md](docs/BRAND.md).

## Process split

One binary, two processes, zero idle GPU cost:

- `--daemon` (default) — tray host, Win32 hooks, solar scheduler, display workers, Named Pipe IPC (`\\.\pipe\lumos-ipc-v1`). No DirectX device, no VRAM.
- `--ui` — Flyout on demand; `--dashboard` opens the persistent Dashboard window, `--start-hidden` launches hidden. The UI exits 15 s after hiding, returning VRAM to 0 MB.
- `cli <cmd>` — talks to the daemon over the same pipe; `cli monitors` inspects local hardware with no daemon running.
- Elevated helpers — `--unlock-gamma` enables Extended Gamma Range (UAC; reboot when newly enabled); `--setup-hdr [--uninstall]` installs MHC2 Profiles for HDR/ACM Monitors.

Why the split, the threading model, EEPROM Guard: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md). Product, schema, roadmap: [docs/PRD.md](docs/PRD.md) · [docs/SPEC.md](docs/SPEC.md) · [docs/ROADMAP.md](docs/ROADMAP.md) · [GLOSSARY.md](GLOSSARY.md) · [ADRs](docs/adr/).

## Prerequisites (Windows)

- **Rust**: version/edition pinned in [Cargo.toml](Cargo.toml) `[workspace.package]`, via [rustup](https://rustup.rs/)
- **C++ / Windows SDK**: Visual Studio Build Tools (`Desktop development with C++`) with Windows 10/11 SDK

## Run

```powershell
$env:RUST_LOG = "info"                          # optional daemon logging
cargo run -p lumos-bin -- cli monitors --json   # hardware check; no daemon needed
cargo run -p lumos-bin -- --daemon              # background daemon (also the default mode)
cargo run -p lumos-bin -- --ui                  # Flyout (tray left-click does the same)
cargo run -p lumos-bin -- --unlock-gamma        # prompts UAC; reboot when newly enabled
```

Configuration defaults to `%APPDATA%\Lumos\config.toml`; the `LUMOS_CONFIG_PATH` override and an exe-local `lumos.toml` take precedence (full resolution order and schema: [docs/SPEC.md](docs/SPEC.md)). On daemon exit — `Ctrl+C`, tray **Exit**, `cli shutdown`, Windows shutdown/logoff — Lumos restores neutral `6500K` Gamma Ramps on all managed Monitors.

## CLI

`--help` is the source of truth for flags, ranges, and the Preset Profile catalogue: `lumos.exe cli --help`, `lumos.exe cli <cmd> --help`, `lumos.exe cli profiles list`.

Actions: `status` · `monitors` · `pause` · `auto` · `set` · `profile` · `profiles` · `rule` · `monitor` · `hotkey` · `config` · `events` · `shutdown`

```powershell
cargo run -p lumos-bin -- cli monitors --json              # works without the daemon
cargo run -p lumos-bin -- cli status                       # Solar Phase, next transition, per-Monitor state
cargo run -p lumos-bin -- cli pause --minutes 15           # bare `pause` = indefinite; `--until-sunrise` also exists
cargo run -p lumos-bin -- cli auto                         # Return to Auto: scheduled curve
cargo run -p lumos-bin -- cli set --kelvin 3400 --sw-brightness 0.9
cargo run -p lumos-bin -- cli set --monitor <MONITOR_ID> --hw-brightness 60 --commit-hardware  # EEPROM Guard commit
cargo run -p lumos-bin -- cli profile reading              # add `--minutes N` for a timed Preset Profile
cargo run -p lumos-bin -- cli shutdown                     # stop daemon, restore neutral 6500K
```

### PowerShell Note for GUI-Subsystem CLI Output

`lumos.exe` targets the Windows GUI subsystem (`windows_subsystem = "windows"`) so Explorer/autostart launches show no console window, and attaches to the parent console when run from a terminal. PowerShell does not wait for standalone GUI-subsystem executables or synchronize their attached output, so pipe the release binary to `| Out-Host` (`cargo run` is already a synchronous console wrapper):

```powershell
.\target\release\lumos.exe cli status | Out-Host
.\target\release\lumos.exe cli monitors --json | Out-Host
.\target\release\lumos.exe --help | Out-Host
```

## Build & Verification

```powershell
cargo test -p lumos-core                                    # pure core; no GUI required
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo build --release -p lumos-bin
```

## Licensing

Lumos is proprietary software for personal, non-commercial use; modification, redistribution, and commercial use require the copyright holder's prior written permission. See [LICENSE](LICENSE) for the full terms.
