# Research: Twinkle Tray feature inventory vs Lumos (#32)

Date: 2026-12-09. Baseline: Twinkle Tray latest stable **v1.17.2** (2025-12-25),
plus v1.18.0 betas and `master` strings explicitly flagged where used.
Lumos baseline: this worktree at v0.4.0 (`docs/PRD.md` FRs, `GLOSSARY.md`,
`README.md`, and spot-checked shipped code in `crates/`).

## Method and primary sources

Only first-party sources were used for Twinkle Tray claims:

| Key | Source |
|---|---|
| R1 | README — https://github.com/xanderfrangos/twinkle-tray/blob/master/README.md |
| R2 | `master` English UI strings (`src/localization/en.json`) — https://raw.githubusercontent.com/xanderfrangos/twinkle-tray/master/src/localization/en.json |
| R3 | Repo wiki (Advanced settings, FAQs, Display Detection) — https://github.com/xanderfrangos/twinkle-tray/wiki |
| R4 | v1.17.2 release notes — https://github.com/xanderfrangos/twinkle-tray/releases/tag/v1.17.2 |
| R5 | v1.17.0 release notes — https://github.com/xanderfrangos/twinkle-tray/releases/tag/v1.17.0 |
| R6 | v1.17.1 release notes — https://github.com/xanderfrangos/twinkle-tray/releases/tag/v1.17.1 |
| R7 | v1.16.0 release notes — https://github.com/xanderfrangos/twinkle-tray/releases/tag/v1.16.0 |
| R8 | v1.15.0 release notes — https://github.com/xanderfrangos/twinkle-tray/releases/tag/v1.15.0 |
| R9 | v1.14.x release notes — https://github.com/xanderfrangos/twinkle-tray/releases/tag/v1.14.0 |
| R10 | v1.13.0 release notes — https://github.com/xanderfrangos/twinkle-tray/releases/tag/v1.13.0 |
| R11 | v1.18.0-beta1/beta2 notes (prerelease, not in stable) — https://github.com/xanderfrangos/twinkle-tray/releases/tag/v1.18.0-beta2 |
| R12 | LICENSE — https://github.com/xanderfrangos/twinkle-tray/blob/master/LICENSE |

Lumos mapping classes: **shipped** = equivalent behaviour present in
shipped Lumos; **partial** = core overlap but model/mechanism/extras differ;
**none** = no shipped equivalent (a P2 PRD line counts as none/planned).

## License

Twinkle Tray is **MIT** (R12; GitHub also reports `MIT`). The LICENSE file
says `Copyright (c) 2019 Xander Frangos`; the README License section says
`Copyright © 2020 Xander Frangos` (R1) — a year discrepancy in the first-party
texts, noted here rather than resolved.

What MIT permits (R12): use, copy, modify, merge, publish, distribute,
sublicense and sell without restriction, provided the copyright and permission
notice are included in all copies or substantial portions; provided "AS IS"
with no warranty and no liability. Implication for Lumos: code could lawfully
be incorporated even into a proprietary distribution, but only with the notice
retained — Lumos itself is proprietary, personal-use-only (`LICENSE`, PRD §1),
so any copy-in would need the MIT notice carried alongside. Reimplementing
behaviour/ideas is not restricted by MIT. Dependency licences (Electron,
`node-ddcci`, `win32-displayconfig`, R1) are separate and not inventoried here.

## Tally

| Class | Count |
|---|---|
| shipped | 6 |
| partial | 18 |
| none | 13 |
| **total rows** | **37** |

## Feature inventory

| # | Feature (Twinkle Tray behaviour) | Source | Lumos mapping | Lumos basis |
|---|---|---|---|---|
| 1 | Tray icon opens a brightness flyout with a slider per display; click away hides it; right-click icon quits (R1 Usage) | R1 | shipped | FR-08 tray + GPUI **Flyout** (360×440, `All` + per-monitor tabs) |
| 2 | "Link levels": one slider drives all displays; per-display sliders otherwise (R1, R2 `PANEL_BUTTON_LINK_LEVELS`) | R1, R2 | shipped | FR-03 **Master** / **Sync with Master** + per-monitor **Calibration Offset** |
| 3 | DDC/CI hardware brightness for external monitors (default VCP `0x10`) | R1 Compatibility, R3 | shipped | FR-05 DDC/CI (`lumos-display/src/ddcci.rs`, `VCP_CODE_LUMINANCE = 0x10`) |
| 4 | WMI brightness for laptop/AIO panels, plus legacy WMIC read path and per-method detection toggles (WMIC / WMI-Bridge / Win32-DisplayConfig) | R1, R3 | partial | FR-05 WMI shipped; no WMIC path or method toggles |
| 5 | Override/remap the brightness VCP per monitor (`userDDCBrightnessVCPs`, e.g. `0x13` contrast-as-brightness); v1.17.2 lets the main slider be replaced by any custom VCP | R3, R4 | none | Only `0x10` luminance + FR-17 RGB gain `0x16/0x18/0x1A`; no remap config |
| 6 | **Beta:** gamma-ramp software brightness for displays without DDC/CI/WMI, as primary slider or to extend minimum below the hardware floor with a selectable hardware/software breakpoint % | R11, R2 | partial | FR-02 **Software Brightness** 10–100% in the **Gamma Ramp** always exists as a separate dimension, and FR-11 extended-gamma unlock lowers the floor; no primary-slider replacement or breakpoint |
| 7 | SDR brightness slider on HDR displays (requires HDR on); optional "SDR Replaces Primary Slider" | R5 | partial | FR-14 **MHC2 Profile** route drives temperature/software brightness under HDR/ACM — same user need, different mechanism (no Windows SDR-brightness API slider) |
| 8 | Brightness normalization: per-display min/max limits so equal slider values match perceptually across mismatched panels | R1 Features, R2 | partial | **Calibration Offset** is a linear ±50-point brightness offset (FR-15); no per-display min/max normalization |
| 9 | **v1.17.2:** calibration points — custom per-display curve mapping slider (input) value to applied (output) value | R4, R2 | none | Linear offset only; no curve/points |
| 10 | Brightness update rate while adjusting: Ludicrous / Fast 250 ms / Normal 500 ms / Slow 1 s / Very Slow 2 s, to stop flicker | R2 `SETTINGS_MONITORS_RATE_*` | partial | FR-06 **EEPROM Guard** fixes a ≥250 ms debounce / commit-on-release policy; no user-selectable rate |
| 11 | Smoothing: transition-speed presets (Instant…Very Fast) for scheduled changes; time-of-day changes made "slower/smoother" | R2 `GENERIC_SPEED_*`, R9 | partial | Smooth-cosine LUT interpolator + per-tier `transition_ms` and 1–180 min schedule transition (FR-04); no speed selector, and the guard forbids DDC animation ticks |
| 12 | "Animate between times": continuously interpolate toward the next scheduled level (re-applied ~every minute, overwriting manual tweaks) | R8, R2 | partial | Cosine transitions only around sunrise/sunset; the override stack lets manual/**Pause** beat the schedule instead of being overwritten |
| 13 | Hotkey overlay HUD showing brightness on hotkey use (Win11-style variant); behaviour selectable Disable / Most compatible / Forced-on-top | R8, R2 | partial | **OSD Toast** text announcement after hotkey actions (`show_hotkey_osd`); no slider overlay or forced-top modes |
| 14 | Scroll over the tray icon adjusts all displays; adjustable scroll amount and invert-scroll option | R2, R7 | none | No tray-scroll handling in `crates/` |
| 15 | Configurable hotkeys: specific/all displays, multiple actions per key, set/adjust/cycle value lists, arbitrary VCP codes | R1, R7 | partial | FR-09 five fixed slots (`toggle_pause`, `temp_warmer/cooler`, `brightness_up/down`, ±5% steps); no multi-action, cycle lists, or VCP actions |
| 16 | **Beta:** native BrightnessUp/BrightnessDown keys bindable as hotkeys (FAQ warns firmware-handled keys may never reach the app) | R11, R3 | none | Lumos slots require modifier combos; modifier-less bindings are rejected (`lumos-win32/src/hotkey.rs`) |
| 17 | "Turn Off Displays": configurable software black-screen signal and/or hardware DDC/CI power signal, hideable icon | R2 `SETTINGS_HOTKEYS_TOD_*` | none | **Pause** holds neutral 6500K/100%; nothing powers displays off |
| 18 | Time of Day Adjustments: discrete clock times set brightness (all displays, or per-display), optional check-at-startup, tray pause toggles | R2 `SETTINGS_TIME_*`, R8 | partial | FR-04 Solar/Manual/Static continuous curve (day/night levels + transition), not an arbitrary list of clock times; **Pause**/**Return to Auto** exist |
| 19 | Sun-position scheduling from entered lat/lon, "Get coordinates" IP estimate (Cloudflare), and minute offset | R7, R2 | partial | FR-04 offline NOAA solar from lat/lon + manual sunrise/sunset; no IP geolocation or offset field |
| 20 | Idle Detection: dim all displays after inactivity, blockable by fullscreen apps or playing media, pausable from tray | R1, R2, R8 | none | Lumos "idle" is only the 15 s UI teardown; no idle dimming (no FR) |
| 21 | Per-app profiles: focusing a configured app applies its brightness profile to all displays and restores the prior levels on switch-away (games use-case) | R7, R2 | partial | FR-13 **App Rules** (exe → **Pause** or **Preset Profile**) shipped; Twinkle matches by app path, Lumos by exe name, Lumos profiles also carry kelvin/tint/hardware |
| 22 | Profiles pinned to the tray right-click menu for manual switching; per-app profile can override overlay type | R7, R2 | none | Tray menu (`lumos-win32/src/tray.rs`) is Open/Pause/Return to Auto/Exit only |
| 23 | Non-brightness DDC/CI panel features: contrast, volume, input-source switching, power state (with standby/off/most-compatible signal choice) | R9, R6, R2 | none | Only luminance + FR-17 hardware RGB gain (`0x16/0x18/0x1A`) shipped |
| 24 | Custom VCP features: add any VCP code as a slider, link a feature to brightness with min/max and stop-after level, list all VCPs the display reports | R7, R2 | none | No generic VCP feature system |
| 25 | Monitor management: rename, drag-reorder in tray, hide displays (incl. closed-lid internal), block DDC/CI for specific models, skip auto-apply per monitor | R2, R4 | partial | FR-01 EDID IDs + friendly names and a `friendly_name` field exist; no hide/reorder/block/skip-auto-apply settings |
| 26 | Detection troubleshooting: disable individual detection methods, legacy DDC/CI detection (v1.15.5 method), "Get Current Brightness" refresh toggle, generated diagnostics report | R9, R7, R2, R3 | partial | `cli monitors --json` diagnostics and error surfacing exist; no method toggles, legacy mode, or report generator |
| 27 | Launch at startup | R1, R2 | shipped | FR-10/`GeneralConfig.autostart` (default on) |
| 28 | Apply/restore last brightness at startup and after sleep/wake/hardware change | R2, R10, R8 | shipped | FR-10 **Gamma Watchdog**, re-apply on display-change/resume/unlock, neutral 6500K restore on exit |
| 29 | Settings model: `settings.json` under `%AppData%\twinkle-tray` (or Store `LocalCache`), hand-editable advanced keys (`userDDCBrightnessVCPs`, taskbar overrides), Reset settings button | R3, R2 | partial | TOML at `%APPDATA%\Lumos\config.toml` (`lumos-core/src/config.rs`) + CLI `config patch`; different file/format, no reset button found |
| 30 | Appearance matching: follows Windows version/personalization, Win10/Win11 UI style choice, system/dark/light theme, Mica/Acrylic blur toggles | R1, R9, R2 | none | Fixed Lumos dark GPUI palette (`theme.rs`); the flyout is taskbar-anchored (FR-08) but has no Windows-style/Mica/Acrylic options |
| 31 | Localization into many languages (Weblate; ~35 locale files in `src/localization/`) | R1 | none | English-only UI; no i18n |
| 32 | Optional analytics ("no personal info is sent") | R2 | none | Deliberately none — PRD persona assumes zero telemetry |
| 33 | In-app updates: auto-check, "new version available" in panel, Download & Install, Stable/Beta channel (Store builds defer to the Store) | R2, R8 | partial | FR-20 distribution only (portable zip + prepared Scoop/WinGet manifests per ROADMAP); no in-app updater |
| 34 | CLI while running: `--List`, `--MonitorNum/--MonitorID/--All`, `--Set`, `--Offset`, `--VCP=0xD6:5`, `--Overlay`, `--Panel`; Store alias `Twinkle-Tray.exe` | R1, R9 | partial | FR-16 `lumos cli` is broader (config/profiles/rules/hotkeys/events, kelvin + software/hardware set, offline `monitors`); no arbitrary `--VCP` |
| 35 | Distribution: installer EXE, Microsoft Store, `winget install xanderfrangos.twinkletray`, unofficial Chocolatey/Scoop, portable build | R1, R3 | partial | Portable zip + prepared Scoop/WinGet manifests (ROADMAP Phase 3); signed installer/Store deferred (§FR-20) |
| 36 | **Beta:** ambient light sensor auto-brightness (Windows Ambient / Yocto / Fake), polling interval, per-monitor lux→brightness mapping | R11, R2 | none | FR-18 ALS is P2/planned; no sensor code in `crates/` |
| 37 | Flyout does not animate when Windows animations are disabled | R10 | shipped | **Reduced Motion** is honoured by collapsing interface motion (GLOSSARY; Lumos has no toggle of its own) |

## Explicit non-features and where Lumos goes further (not counted above)

Twinkle Tray states it does **not** integrate with Windows Night Light
(no official API, out of scope), does not support true HDR brightness
control (pre-v1.17.0; contrast suggested instead), does not add a
below-0% transparent black overlay filter, and cannot hook the Windows
Quick Settings flyout (R3 FAQ). It also has no circadian colour-temperature
shifting at all — scheduling is brightness-only. Lumos covers those axes
instead: kelvin scheduling/tint (FR-02/FR-04/FR-12), MHC2 HDR/ACM backend
(FR-14), and per-app **Pause** (FR-07). Its notable known incompatibilities
(AMD Custom Colors, VGA/DVI, some USB/Thunderbolt docks, Surround/Eyefinity,
Miracast) are documented in R1/R3.

## Gap summary for Lumos

Biggest none-class gaps worth a roadmap decision: calibration-point
curves (#9) beyond the linear **Calibration Offset**, generic/custom VCP
features (#5, #23, #24), tray-scroll (#14), idle dimming (#20), light
sensor (#36, already FR-18 P2), Windows-style theming/localization
(#30, #31), and an in-app updater (#33, FR-20). The 18 partials are mostly
"same need, Lumos mechanism/policy differs on purpose" — e.g. the
**EEPROM Guard** replaces Twinkle's selectable update rate (#10) and its
analytics-free, override-stack model replaces animate-and-overwrite (#12).
