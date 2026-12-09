# Research: Monitorian feature inventory vs Lumos (#31)

- Date accessed: 2026-12-09
- Competitor: Monitorian — https://github.com/emoacht/Monitorian (branch `master`)
- Version seen: README History latest feature version `Ver 4.16 2026-9-21`; latest GitHub release `4.16.16-Installer` published 2026-12-03 (Releases page, below).
- Lumos basis: `docs/PRD.md` FRs (P0/P1/P2) and `GLOSSARY.md` in this worktree. This is a PRD-based mapping per the ticket, not a code audit of Lumos.

## Primary sources

| Ref | Source |
| --- | --- |
| README | https://github.com/emoacht/Monitorian/blob/master/README.md |
| COMMANDS | https://github.com/emoacht/Monitorian/blob/master/docs/COMMANDS.md |
| LICENSE | https://github.com/emoacht/Monitorian/blob/master/LICENSE.txt |
| PRIVACY | https://github.com/emoacht/Monitorian/blob/master/PRIVACY.md |
| Releases | https://github.com/emoacht/Monitorian/releases |
| Code | Repo-relative paths under `Source/Monitorian.Core/` on `master` (full prefix: https://github.com/emoacht/Monitorian/blob/master/Source/Monitorian.Core/) |

Monitorian is a WPF app (`.NET Framework 4.8`), "developed and tested with Surface Pro series" (README, Development).

## License flag

**MIT License, Copyright (c) 2017 emoacht** (LICENSE.txt; also README "License: MIT License"; GitHub repo metadata `license: MIT`).

What it permits (LICENSE.txt): use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies, provided the copyright notice and permission notice are included in all copies or substantial portions. Provided "AS IS", without warranty; no liability.

Caveats that matter for reuse:

- **Add-on code is not in the repo.** README (Add-on Features): "The code for add-on features is not included in this repository." Hotkeys/shortcuts, command-line options, and conditional/time/key commands are Microsoft Store subscription add-ons; their source is closed, so the MIT grant in this repo does not cover that code.
- Listed library: XamlBehaviors for WPF (README, Libraries), under its own terms.
- Lumos itself is proprietary, personal non-commercial use only (Lumos `LICENSE`; PRD §1 "Naming & Licensing Notes"). Reusing Monitorian MIT code in Lumos would require preserving Monitorian's copyright + permission notices. (Not legal advice.)

## Classification rubric (Lumos side)

- **shipped** — a P0/P1 FR in `docs/PRD.md` covers the behaviour.
- **partial** — only a P2 FR covers it, or a P0/P1 FR covers an adjacent behaviour / different mechanism.
- **none** — no FR or `GLOSSARY.md` term covers it (verified by searching PRD+Glossary for contrast, input source, autostart/sign-in, rename, wheel/touchpad, localisation — no hits beyond a Glossary avoid-synonym for "contrast").

Free core vs add-on: rows marked *(add-on)* are Microsoft Store subscription features (README, Add-on Features); everything else is in the public repo/free build.

## Feature inventory

| # | Feature | Behaviour | Source | Lumos mapping |
| --- | --- | --- | --- | --- |
| 1 | Platform & runtime | Windows 7 or newer; .NET Framework 4.8; external monitor must be DDC/CI-enabled. Store build requires Windows 10 (1607)+. | README §Requirements, §Download | **partial** — Windows-first native Rust/GPUI (PRD §1), no .NET dependency; modern-OS assumptions exceed Win7 floor (FR-14 targets Windows 11). |
| 2 | Distribution | Microsoft Store; `winget install Monitorian -s msstore`; GitHub MSI installer zip. `msiexec /a` can extract files for a portable placement. | README §Download, §Install/Uninstall; Releases (4.16.16-Installer) | **partial** — FR-20 (P2) plans WinGet/Scoop/portable zip/signed MSIX/InnoSetup; not a P0/P1 FR. |
| 3 | Multi-monitor discovery & capability gating | Enumerates monitors; an external monitor is shown only if its DDC/CI capabilities string reports brightness get/set. Identity is the OS Device Instance ID, which can vary with connector/cable (e.g. USB-C DisplayPort Alt mode), so a reconnected monitor may not be recognised as the same one. README lists six hardware causes for a missing monitor (no DDC/CI, DDC/CI off in OSD, faulty caps reply, connector, cable/converter/dock, contact failure). | README §Remarks, §Detection of external monitors; `Models/Monitor/MonitorConfiguration.cs` (`GetMonitorCapabilities`) | **partial** — FR-01 enumerates *all* active displays with stable EDID-derived Monitor IDs + DISPLAYCONFIG friendly names, and FR-05 falls back to software brightness instead of hiding the monitor. |
| 4 | Backend precedence | Per monitor, first working backend wins: HDR (SDR white level) → WMI → DDC/CI → unreachable. | `Models/Monitor/MonitorManager.cs:335-455` | **partial** — FR-05 (DDC/CI + WMI) and FR-14 (HDR) exist, but no SDR-white-level backend and no such precedence is specified. |
| 5 | DDC/CI hardware brightness (external) | dxva2 `GetVCPFeature`/`SetVCPFeature` via physical-monitor handles; raw panel min/max (not always 0/100) normalised to 0–100% (incl. "high-level brightness" capability); capabilities parsed from the MCCS caps string. | `Models/Monitor/MonitorConfiguration.cs`, `Models/Monitor/DdcMonitorItem.cs` | **shipped** — FR-05 (P0). Lumos adds FR-06 EEPROM guard, which Monitorian lacks. |
| 6 | WMI brightness (internal/"gray-area") | `root\wmi` `WmiMonitorBrightness` enumeration (discrete `BrightnessLevels`), `WmiMonitorBrightnessMethods` set, `WmiMonitorID` identity, `WmiMonitorBrightnessEvent` watcher. | `Models/Monitor/MSMonitor.cs`, `Models/Monitor/WmiMonitorItem.cs`; wired in `MonitorManager.cs:367-398` | **shipped** — FR-05 (P0, WMI laptop panels). |
| 7 | HDR SDR-content brightness | Optional "Adjust SDR content brightness" toggle (since Ver 4.13, 2025-8-4). For HDR monitors, brightness 0–100% maps to SDR white level 80–480 nits via undocumented `DisplayConfigSetDeviceInfo` (`SET_SDR_WHITE_LEVEL`); the change watcher requires Windows 11 build 22621+. | README §History Ver 4.13; `Models/Monitor/HdrMonitorItem.cs`, `DisplayConfig.cs`, `Watcher/DisplayInformationWatcher.cs` | **partial** — FR-14 (P1) handles HDR/ACM via MHC2 ICC profiles for colour/software brightness; the SDR-white-level mechanism has no FR/Glossary counterpart. |
| 8 | Per-monitor independent brightness | Individual slider per monitor, including external/internal. | README intro; `ViewModels/MonitorViewModel.cs` | **shipped** — FR-02 + FR-03. |
| 9 | Unison mode | Monitors flagged "in unison" move together; global Enable-unison setting gates the feature. | README intro + unison screenshot; `Settings.cs` (`EnablesUnison`), `MonitorCustomizationItem.IsUnison` | **shipped** — FR-03 Sync vs Independent; Glossary "Master" / "Sync with Master" / "Calibration Offset". |
| 10 | Adjustable brightness range | Per-monitor lowest/highest remapping of the slider range (valid only if lowest < highest ≤ 100), with a range-change mode; gated by Enable-range setting. | README intro + range screenshot; `Settings.cs` (`EnablesRange`), `MonitorViewModel.cs` (`RangeLowest/RangeHighest`) | **partial** — FR-02 fixes ranges (1000K–10000K, software brightness 10–100%) and FR-03 adds offsets; no arbitrary per-monitor slider-range remap FR. |
| 11 | Contrast control (DDC/CI) | Contrast slider when the monitor supports it (raw min/max normalised as brightness), gated by Enable-contrast setting; CLI reports `not_supported` where absent. | README contrast screenshot, §Contrast; `DdcMonitorItem.cs`, `Settings.cs` (`EnablesContrast`) | **none** — no contrast FR or Glossary term in Lumos. |
| 12 | Defer change until stopped | Optional "Defer change until stopped" setting: hardware writes wait until slider movement stops. | `Settings.cs` (`DefersChange`); README §History Ver 2.6 | **shipped** — FR-06 (P0) makes debounce ≥250 ms or commit-on-release mandatory (EEPROM protection), stricter than Monitorian's option. |
| 13 | Ambient-light "adjusted brightness" display | On systems with an ambient light sensor, the OS-adjusted brightness is shown alongside the configured value (default on since Ver 2.2). Sensor via WinRT `Windows.Devices.Sensors.LightSensor` (Win10+) with COM Sensors API fallback. Display only — Windows performs any auto-adjustment. | README intro; `Settings.cs` (`ShowsAdjusted`), `Models/Sensor/LightSensor.cs` | **partial** — FR-18 ALS Integration is P2 only; Glossary has no ALS term. |
| 14 | System-tray UI | Tray icon: left-click opens main window, right-click opens menu window, mouse wheel on the icon adjusts brightness; placement adapts when the icon is in the overflow area (Ver 2.1) and was corrected for Windows 11 (Ver 4.14/4.16). | `AppController.cs` (`NotifyIconContainer` handlers); README §History Ver 2.1, 4.14, 4.16 | **partial** — FR-08 (P0) ships tray icon + right-click menu + left-click GPUI flyout; tray-wheel and overflow placement specifics are not in the FRs. |
| 15 | Mouse-wheel slider input | Mouse wheel (incl. horizontal wheel concurrently, except in unison) changes brightness; scroll direction invertible per input type. | README §History Ver 1.2, 2.8, 3.12, 4.11; `Settings.cs` (`InvertsScrollDirection`) | **none** — no wheel-input FR. |
| 16 | Precision-touchpad swipe | Two-finger horizontal swipe on a precision touchpad adjusts brightness (vertical swipe also present in resources). | README §Remarks; §History Ver 2.19, 3.15 | **none** — no touchpad FR. |
| 17 | Arrow-key operation | Sliders operable by arrow keys. | README §History Ver 2.0 | **none** — FR-09 covers global hotkeys, not slider arrow keys. |
| 18 | Monitor rename | Press-and-hold the monitor name in the main window to edit it; persisted per Device Instance ID. | README §Remarks; `MonitorCustomizationItem.Name` | **partial** — FR-01 provides DISPLAYCONFIG friendly names and FR-15 a Displays tab; no user-rename FR. |
| 19 | Monitor identity display | Optional display of monitor identity (Device Instance ID / EDID-derived info, connection type supplementing generic names); the ID is required to target a monitor from the CLI. | README §History Ver 1.8, 4.15; `Settings.cs` (`EnablesIdentity`), `EdidInfo.cs` | **partial** — FR-01 stable EDID Monitor ID (Glossary) + FR-16 `monitor` CLI exist; no identity-display toggle FR. |
| 20 | Sort by arrangement | Monitors sorted by physical desktop arrangement (default on). | `Settings.cs` (`SortsArrangement`) | **partial** — FR-01 uses DISPLAYCONFIG friendly names; arrangement sort is not specified. |
| 21 | Four-monitor window cap | At most 4 monitors shown at a time in the main window. | README §Remarks | **partial** — FR-02/FR-15 cover all monitors (flyout switcher, calibration strip) with no 4-item cap FR. |
| 22 | Rescan on display/power change | Rescans after resume, on inferred display-settings changes, and reflects arrangement changes immediately; shortened scan with multiple external monitors. | README §History Ver 1.9, 3.13, 3.14; `AppController.cs` (`DisplaySettingsWatcher`, `PowerWatcher`) | **shipped** — FR-10 (P0): re-apply on `WM_DISPLAYCHANGE`, power resume, session unlock. |
| 23 | Start on sign-in | "Start on sign in" checkbox registers `HKCU\...\CurrentVersion\Run` (unpackaged builds; portable extraction noted in README) or a Store startup task (`MonitorianStartupTask`) for packaged builds. | README §Install/Uninstall; `StartupAgency` (`RegistryWorker.cs`, `App.config` `StartupTaskId`) | **none** — no autostart/start-on-sign-in FR or Glossary term. |
| 24 | Settings model | `settings.xml` under `%LOCALAPPDATA%\Monitorian\`, saved throttled (100 ms); per-monitor customisations keyed by Device Instance ID (name, unison, range lowest/highest); selected monitor remembered; feature gates as settings (unison/range/contrast/identity/large elements/accent colour/SDR/shows-adjusted/sort/defer/record-log). | `Settings.cs`; README §Install/Uninstall | **partial** — FR-16 config get/patch + PRD §3 dotfiles-friendly TOML persona; per-monitor calibration offsets (FR-03) replace the name/range customisation model. |
| 25 | Global hotkeys *(add-on)* | Fixed brightness hotkeys (enable in Key Settings); a `To contrast` hotkey switches all brightness hotkeys to contrast and `To brightness` switches back. | README §Hot keys & Shortcut keys (Add-on features) | **partial** — FR-09 (P0) ships configurable hotkeys (pause, warmer/cooler, hardware brightness ±, profile cycle) and FR-15 a hotkey binder, but there is no contrast mode-switch (no contrast at all), and Lumos hotkeys are not subscription-gated. |
| 26 | CLI get/set *(add-on)* | `/get`, `/get all`, `/get [Device Instance ID]`, `/set [value\|+n\|−n]` (`all` supported) for brightness; `contrast`, `color`, `input` sub-options; up to 10 consecutive options per call; output `[ID] [name] [value] B/C/L/I` with `*` marking the selected monitor. Callable by app name / Store alias for shortcuts and Task Scheduler. | README §Command-line options, §Brightness, §Contrast, §Color Temperature Preset, §Input source | **partial** — FR-16 (P1) ships CLI parity over Named Pipe JSON-RPC (config/profiles/monitor/hotkey/events) covering brightness/monitor control; contrast, colour-preset and input-source verbs have no Lumos counterpart. |
| 27 | DDC colour-temperature preset *(add-on, CLI/key/time)* | Sets the monitor's internal preset only: standard MCCS values 3–13 (4000K, 5000K, 6500K, 7500K, 8200K, 9300K, 10000K, 11500K, User1–3), subset depends on model; `/get color` lists valid values. No continuous-Kelvin or gamma path. | README §Color Temperature Preset | **partial** — FR-02 ships continuous software Kelvin 1000K–10000K (different mechanism/range); FR-17 (P2) is hardware RGB gain (`0x16/0x18/0x1A`), not preset selection. |
| 28 | DDC input-source switching *(add-on)* | Sets input source by standard codes: 15=DisplayPort 1, 16=DisplayPort 2, 17=HDMI 1, 18=HDMI 2; USB-C/Thunderbolt values undefined and may alias to DisplayPort/other. | README §Input source; COMMANDS Key Commands (`SetInput`) | **none** — no input-source FR or Glossary term. |
| 29 | Conditional commands *(add-on, JSON)* | When a named monitor's brightness equals a specified value (0–100), run a command set (set brightness/contrast, single or all). One set per condition (101 sets for full coverage); suppressed while any command set executes and while the conditional monitor is in unison; loaded via `/load`. | COMMANDS §Conditional Commands | **partial** — FR-16 events/automation is adjacent; FR-13 App Rules trigger on foreground `.exe`, not brightness equality. No brightness-condition engine FR. |
| 30 | Time commands *(add-on, JSON)* | Daily due time (HH:MM) plus a duration window (1–1439 min): if the system starts/resumes inside the window, missed commands still run. Sets brightness/contrast/colour preset. | COMMANDS §Time Commands | **partial** — FR-04 (P0) scheduler drives circadian targets smoothly; no arbitrary daily command sets or catch-up window FR. |
| 31 | Key commands *(add-on, JSON)* | Hotkey gesture (modifiers + key) runs a command sequence: set brightness/contrast/colour preset/input source, or increment/decrement brightness (repeatable only if *all* commands are inc/dec); requires hot keys enabled. | COMMANDS §Key Commands | **partial** — FR-09/FR-15 ship fixed-action bindings, not arbitrary command sequences; contrast/input actions absent. |
| 32 | Command-file load/unload *(add-on)* | `/load [JSON path]` (new file replaces all loaded commands; last path remembered), `/load any` opens Command Settings without a specific file, `/unload` disables all; loaded commands browsable in the UI. | COMMANDS §Load/Unload Commands | **partial** — FR-16 config patch/profiles are adjacent; no `/load` JSON command-file mechanism FR. |
| 33 | Localisation | 23 languages listed (ar, ca, de, el-GR, es, fa-IR, fr, it, ja-JP, ko-KR, nl-NL, pl-PL, pt-BR, ro, ru-RU, sl, sq, sv-SE, tr-TR, uk-UA, vi-VN, zh-Hans, zh-Hant); culture-specific `.resx` auto-selected by environment; `/lang en` persistent argument via hidden menu. | README §Additional languages, §Globalization, §Command-line arguments | **none** — no localisation FR or Glossary term. |
| 34 | Appearance options | Large slider elements; accent colour for brightness; rounded corners default on Windows 11; transparency/blur effects only when OS transparency effects are on. | `Settings.cs` (`UsesLargeElements`, `UsesAccentColor`); README §History Ver 1.10, 3.5, 3.11 | **partial** — PRD §5 + FR-15 fix the Lumos design language (palette, flyout/dashboard); no accent-sync or large-element toggles FR. |
| 35 | Privacy stance | "This application does not collect personal information" (Store full-trust capability declaration noted). | PRIVACY.md | **partial** — PRD §3 persona states zero telemetry/no cloud accounts, but no privacy FR exists. |
| 36 | Diagnostics hidden menu | Triple-click the app title opens a hidden menu: `Probe into monitors` writes `probe.log` (raw info incl. DDC capabilities from all APIs, plus a get/set brightness test), `Rescan monitors` (system sound on completion), `Record operations to log` → copyable `operation.log`, a persistent command-line arguments box; unexpected errors write `exception.log`. | README §Probe, §Rescan, §Operations, §Command-line arguments, §Exceptions, §Reporting | **none** — no probe/hidden-menu FR (FR-16 `events` streaming is a different surface). |

## Lumos features with no Monitorian counterpart (inverse gaps, not counted above)

Monitorian's scope is hardware brightness (plus contrast/presets/input via DDC): README opens "adjust the brightness of multiple monitors with ease", and a search of `Monitorian.Core` source on `master` for gamma-ramp APIs (`SetDeviceGammaRamp`/`GammaRamp`) returned no code — its only colour feature is the discrete DDC preset (#27). Against that, Lumos PRD specifies:

- Continuous Kelvin (1000K–10000K) gamma/software brightness and per-monitor Calibration Offsets on a Master (FR-02, FR-03; Glossary).
- Solar circadian scheduler — offline NOAA sunrise/sunset from lat/lon, Manual and Static modes, cosine transition 1–180 min (FR-04; Glossary Schedule Mode/Solar Phase). Monitorian has no schedule; its Time Commands (#30) are fixed daily HH:MM sets.
- App whitelist/per-app profiles and fullscreen detection with smooth fade (FR-07, FR-13; Glossary App Rule) — pause on foreground app has no Monitorian equivalent.
- Gamma Watchdog + neutral restore on exit, and Extended Gamma Range unlock via elevated helper (FR-10, FR-11).
- Custom Tint (RGB gain multiplier) and Preset Profiles (Reading/Darkroom/Movie/Neutral) (FR-12; Glossary).
- HDR/ACM support via Windows 11 WCS MHC2 ICC profiles with snapshot/restore of each monitor's default profile (FR-14) — vs Monitorian's SDR-white-level dimming only (#7).
- Full GPUI Dashboard (880×580, solar-curve graph, hotkey binder with conflict status) (FR-15); GPUI flyout destroyed on hide for 0 MB idle VRAM (PRD §1 pillar 4).
- Mandatory EEPROM Guard floors at the point of use (≥250 ms debounce, ≥2% delta, ≥60 s cooldown — FR-06/AGENTS Rule 4). Monitorian's only write-gating is the optional Defer setting (#12); its Settings model has no delta/cooldown fields (`Settings.cs`).
- P2: Hardware RGB Gain VCP `0x16/0x18/0x1A` (FR-17), ALS integration (FR-18, vs Monitorian's display-only #13), smart-lighting sync plugins (FR-19).

## Counts

36 inventoried Monitorian features: **6 shipped, 22 partial, 8 none** (per the rubric above).

- shipped: #5 DDC/CI brightness, #6 WMI brightness, #8 per-monitor brightness, #9 unison, #12 defer-until-stopped, #22 rescan-on-change.
- none: #11 contrast, #15 wheel input, #16 touchpad swipe, #17 arrow keys, #23 start-on-sign-in, #28 input-source switching, #33 localisation, #36 diagnostics hidden menu.
