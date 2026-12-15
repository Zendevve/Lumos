# Lumos — Product Requirements Document (PRD)

## 1. Product Strategy & Positioning

**Lumos** is a Windows-first, Rust-native display comfort and hardware control utility built with **GPUI** (`gpui-kit`) that unifies circadian color temperature scheduling, per-monitor color/tint calibration, hardware DDC/CI brightness control, and modern Windows 11 HDR/gaming awareness into a single zero-bloat binary.

### Strategic Pillars

1. **Unified Control Surface:** Replace the 3-app stack (f.lux/LightBulb + Twinkle Tray/Monitorian + DisplayProfile) with one sub-12 MB RAM native Rust tool.
2. **Per-Monitor + Hardware First:** Independent temperature, tint, and hardware brightness (DDC/CI for external panels, WMI for laptop panels) per display, with optional "Sync All" mode.
3. **EEPROM-Safe Hardware Dimming:** Rate-limited, delta-thresholded DDC/CI writes so scheduled solar dimming never burns out monitor NVRAM/EEPROM.
4. **Zero Idle GPU Tax:** Despite using GPUI for a 120 FPS control surface, the UI window is created on demand and destroyed when dismissed to the system tray—keeping background GPU/VRAM usage at 0% so fullscreen games never contend with it.
5. **Modern Display Pipeline:** Cleanly abstracts display output behind a trait so Windows SDR (GDI Gamma), Hardware (DDC/CI + WMI), and HDR/ACM paths (Windows 11 WCS MHC2 ICC profiles) coexist cleanly.

### Naming & Licensing Notes

- Before publishing publicly to WinGet / Microsoft Store, evaluate naming collisions (`lenbrocki/lumos` macOS DDC/CI app; "Lumos" trademarks) and select a distinctive brand qualifier (e.g., *Lumos Display*, *LumosWin*, *Solis*, *Vesper*, *Helion*, *Aurelia*, *Noxis*).
- Licensing: proprietary under the [Copyright Notice and Limited Personal Use Terms](../LICENSE). Personal, non-commercial use only; modification and redistribution require prior written permission from the copyright holder. An earlier recommendation of dual MIT / Apache-2.0 for core crates was superseded by this decision.

### Privacy Statement

The shipped binary paths (`--daemon`, `--ui`, and `cli`) require no accounts and perform no telemetry, analytics, cloud sync, or network activity by default: configuration is a local TOML file and daemon/UI/CLI communication is the local Named Pipe `\\.\pipe\lumos-ipc-v1` only. The sole networking exception is FR-19 smart-lighting sync (Phase 4.5): it is explicitly opt-in (disabled by default, with zero sockets, discovery, or polls while disabled), outbound-only to local-network destinations validated at config-save (private/loopback/link-local addresses or LAN hostnames — never the public internet, no inbound listener, no cloud account or discovery endpoint), and no shipped feature depends on a network connection. Pairing tokens and webhook secrets live only in the local config file, are masked in UI/CLI output, and never appear in status, diagnostics, or logs.

## 2. Objective & Success Metrics

- **Performance Budget:** Daemon under 12 MB working set RAM, under 0.2% average CPU, 0 MB VRAM when UI closed.
- **Latency Budget:** Tray flyout interactive in under 150 ms; temperature slider response under 16 ms (60+ Hz smooth LUT updates); DDC/CI debounced commit under 200 ms after slider settle.
- **Reliability Budget:** Automatic gamma restoration within 1 second of display hotplug, wake from sleep, or session unlock; guaranteed restore to neutral (`6500K / 100%`) on clean exit or crash guard.
- **Measured values & harness:** `docs/perf-budgets.md` (smoke run 2026-12-08: private working set 2.60 MB, idle CPU ~0%, cli round-trip median 11.9 ms — all within budget; see that page for method and metric caveats).

## 3. Target Personas

1. **Night-Owl Developer / Knowledge Worker:** Multi-monitor setup (mismatched IPS + VA panels), dark-mode everywhere, calibrated per-monitor warmth + keyboard-controlled hardware dimming.
2. **PC Gamer / Creator:** Fullscreen games, video/photo tools; demands zero stutter, instant automatic pause or per-app profile, and HDR awareness.
3. **Power User / Automator:** CLI control, dotfiles-friendly TOML config, global hotkeys, zero telemetry or cloud accounts.

## 4. Functional Requirements

### P0 — MVP

- **FR-01 Multi-Monitor Discovery:** Enumerate active displays with stable EDID-derived hardware IDs + `DISPLAYCONFIG` friendly names.
- **FR-02 Per-Monitor Color Temperature:** Independent Kelvin control (`1000K–10000K`, default day `6500K`, night `3400K` or `2700K` if extended gamma unlocked) and software brightness (`10%–100%`).
- **FR-03 Sync vs. Independent Mode:** Global toggle to link all monitors to one curve, OR unlock individual monitors with per-monitor calibration offsets.
- **FR-04 Solar Circadian Scheduler:** Offline NOAA sunrise/sunset calculation from lat/lon coordinates plus Manual Schedule (`manual_sunrise`/`manual_sunset`) and Static mode, with configurable cosine transition (`1–180` minutes).
- **FR-05 Hardware Brightness (DDC/CI + WMI):** Query and control external monitor backlight via `dxva2` DDC/CI and laptop panels via WMI, falling back gracefully to software brightness.
- **FR-06 EEPROM-Safe DDC/CI Guard:** Debounce interactive slider drags (`>= 250 ms` or pointer release) and quantize scheduled brightness ramps (minimum `2%` delta and `60 s` cooldown).
- **FR-07 App Whitelist / Per-App Profiles & Fullscreen Detection:** Event-driven `SetWinEventHook` foreground watcher with smooth fade-out/in on focus or fullscreen game activation.
- **FR-08 System Tray & GPUI Flyout:** Native Windows tray icon with right-click quick menu + left-click GPUI popover anchored above the taskbar. Autostart is shipped behaviour: `general.autostart` (default `true`) is synced to the per-user HKCU `Software\Microsoft\Windows\CurrentVersion\Run` key (value `Lumos` = `"<exe>" --daemon`) by the daemon at startup and whenever the config value changes; disabling it removes the value.
- **FR-09 Global Hotkeys:** Configurable hotkeys for nine actions: Toggle Pause, Warmer/Cooler, Hardware Brightness Up/Down, Toggle Window (show/hide the Flyout, launching the UI if not running), Reset Offset (clears manual temperature/brightness offsets only, keeping Pause and the active profile), Quick Profile Cycle (steps to the next Preset Profile — built-ins, then customs), and Activate Profile (activates the Preset Profile named by `hotkeys.activate_profile_name`; an empty or unknown name is a warned no-op). The four newer actions ship unbound (`""`) by default.
- **FR-10 Gamma Watchdog & Clean Exit:** Re-apply LUT on `WM_DISPLAYCHANGE`, power resume, session unlock, and optional periodic drift check; restore neutral ramps on exit.
- **FR-11 Extended Gamma Range Unlock:** Detect `GdiIcmGammaRange` registry status and provide a one-click elevated helper (`lumos.exe --unlock-gamma`).

### P1 — Complete Package

- **FR-12 Custom Color Tint & Preset Modes:** Arbitrary RGB tint filters + built-in presets (*Reading*, *Darkroom*, *Movie*, *Color-Accurate Neutral*).
- **FR-13 Per-App Profiles:** Bind `.exe` names to custom Kelvin/brightness/tint states.
- **FR-14 HDR / ACM Support:** Detect HDR vs. ACM via `DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO` (`advancedColorEnabled` / `wideColorEnforced`) and switch seamlessly to a Windows 11 WCS `MHC2` ICC profile backend (`200K × 10%` bank installed via `--setup-hdr` plus on-demand custom tint install), snapshotting and restoring each monitor's default profile on pause/exit/mode-switch.
- **FR-15 Full GPUI Dashboard:** Separate resizable `Dashboard` window (`880×580` default, `--ui --dashboard`) staying open across focus loss with left-sidebar tabs (`Schedule`, `Displays`, `Profiles & Apps`, `Hotkeys & System`), interactive 24-hour solar curve graph, per-monitor calibration strip (`±2000K`, `±50%`, `Custom Tint`, `Color Backend`), full preset/app-rule editor, and modifier-guarded hotkey binder with live conflict status.
- **FR-16 CLI & Automation (`lumos cli`):** Full CLI parity over Named Pipe JSON-RPC (`config <get|patch>`, `profiles <list|show|set|delete>`, `profile <name>`, `rule`, `monitor`, `hotkey`, and streaming `events [--json]`).

### P2 — Ecosystem & Polish

- **FR-17 Per-Monitor Hardware RGB Gain (VCP `0x16/0x18/0x1A`)**
- **FR-18 Ambient Light Sensor (ALS) Integration**
- **FR-19 Smart Lighting Sync Plugins (Hue, WLED, Home Assistant)**
- **FR-20 Distribution (WinGet, Scoop, portable `.zip`, signed MSIX/InnoSetup)**

## 5. UI/UX Design Language

- **Palette:** `#0B0B0D` canvas, `#141418` elevated cards, `#24242B` crisp 1px borders, `#F5A623` warm amber / `#7CC4FA` cool sky accents.
- **Flyout (360×440 px):** Status header, monitor switcher (`All` + per-monitor tabs with `DDC`/`HDR` badges), Kelvin + brightness sliders, 4 quick preset pills, and next solar countdown footer.
