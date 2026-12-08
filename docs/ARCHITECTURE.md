# Lumos — Technical Architecture

## 1. GPUI Stack Decision

Upstream `gpui` on crates.io stalled at `0.2.2` and Zed declined external system tray PRs to stay editor-focused. Lumos uses **`longbridge/gpui-kit`** (`=0.11.0`, Apache-2.0, pinning `gpui-pre =0.3.14` snapshots with `gpui-base` and `gpui-component`) strictly isolated inside `lumos-ui`, while relying on native Win32 crates (`tray-icon`, `muda`, `global-hotkey`, `windows`) in `lumos-win32` for tray, global hotkeys, and background lifecycle.

## 2. Process & Lifecycle Split

Lumos ships as a single binary (`lumos.exe`) with strict process boundaries:

```text
+-----------------------------------------------------------------------+
|  lumos.exe --daemon (Default startup, NO GPUI/DirectX context)        |
|  RAM: ~6-10 MB | VRAM: 0 MB | CPU: <0.1%                              |
|                                                                       |
|  Win32 Tray Host  |  Scheduler & State  |  WinEvent + Power Hooks     |
|  (tray-icon/muda) |  Engine (Tokio)     |  (Focus/Fullscr/Display)    |
|         |                    |                     |                  |
|         v                    v                     v                  |
|  Display Hardware Abstraction Layer (lumos-display)                   |
|  - GdiGammaBackend / DdcCiBackend / WmiBacklightBackend / WcsMhc2Backend |
|                                ^                                      |
|                                | Named Pipe JSON-RPC 2.0              |
|                                | \\.\pipe\lumos-ipc-v1                |
+--------------------------------+--------------------------------------+
                                 |
        +------------------------+------------------------+
        v                                                 v
+------------------------+                        +---------------------+
| lumos.exe --ui         |                        | lumos.exe cli <cmd> |
| (GPUI DirectX Window)  |                        | (Sub-5ms CLI client)|
| Exits 15s after hide   |                        +---------------------+
+------------------------+
```

### Why This Split Matters

- **0 MB idle VRAM:** Dismissing the flyout starts a 15-second grace timer after which `--ui` exits completely.
- **Crash isolation:** GPU driver TDR resets in `--ui` never tear down active circadian ramps or daemon hooks.
- **CLI parity:** `--ui` and `cli` consume the exact same `\\.\pipe\lumos-ipc-v1` JSON-RPC 2.0 protocol.

## 3. Cargo Workspace Layout

- `crates/lumos-core`: Pure, platform-agnostic domain logic (`#![forbid(unsafe_code)]`, zero `windows` or `gpui` dependencies). Deterministic injected time (`DateTime<Utc>`, `Duration`).
  - `color.rs` — CIE 1931 Planckian locus (`1000K..=10000K`), D65-calibrated sRGB multipliers, `[u16; 256]` gamma LUT builder with Windows GDI readability/monotonicity guardrails.
  - `solar.rs` — Offline NOAA solar ephemeris (polar day/night & exact pole safe).
  - `schedule.rs` — Multi-day continuous cosine-eased solar/manual/static evaluator.
  - `state.rs` — 5-tier deterministic priority override stack, smooth transition interpolator, and DDC/CI EEPROM guard state.
  - `config.rs` — Versioned TOML schema (`schema_version = 1`), validation, and atomic file persistence.
  - `ipc.rs` — Shared JSON-RPC 2.0 protocol types and `IPC_PIPE_NAME`.
- `crates/lumos-display`: `DisplayBackend` trait, `MonitorId`, `MonitorInfo`, and Windows HAL implementations (GDI gamma worker, `dxva2` DDC/CI with EEPROM guard, WMI backlight, `DisplayConfig` topology + HDR/ACM detection, WCS `MHC2` ICC profile builder/association, `GdiIcmGammaRange` registry helper).
- `crates/lumos-win32`: Tray icon (`tray-icon` + `muda`), `global-hotkey`, `SetWinEventHook` foreground/fullscreen watcher, hidden power/display message window, autostart, multi-window `--ui` wake events, and async Named Pipe IPC transport.
- `crates/lumos-daemon`: `#![forbid(unsafe_code)]` coordinator event loop uniting scheduler, hooks, display HAL, and IPC server.
- `crates/lumos-ui`: Isolated `gpui-kit` frontend (tray `Flyout` popover + persistent `Dashboard` window).
- `crates/lumos-bin`: Single binary entrypoint (`--daemon`, `--ui`, `--ui --dashboard`, `--unlock-gamma`, `--setup-hdr`, `cli ...`).

## 4. Pinned Core Dependencies

- `windows = "0.62.2"` (matches `gpui-pre-windows =0.3.14`)
- `gpui-kit = "=0.11.0"` (pulls `gpui-pre =0.3.14`)
- `tokio = "1.54.1"` (`current_thread` runtime in daemon)
- `chrono = "0.4.45"` (`default-features = false, features = ["std", "serde"]` in `lumos-core`)
- `serde = "1.0.229"`, `serde_json = "1.0.154"`, `toml = "1.2.3"`
- `tray-icon = "0.27.0"`, `muda = "0.22.0"`, `global-hotkey = "0.10.0"`
- `clap = "4.6.10"`, `thiserror = "2.0.21"`, `tracing = "0.1.44"`, `tracing-subscriber = "0.3.23"`
