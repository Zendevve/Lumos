# Lumos feature baseline — research for ticket #27

Baseline as of workspace `0.4.0` (Phase 4 tree, commit `76e790d`, 2026-12-09).
This is the inventory competitor feature lists should be mapped against.

**Counts (FR table below, 21 rows — FR-20 is split into its unsigned and signed
halves because their maturities differ): shipped 16, partial 2, deferred 3.**
Rolled up by FR number (FR-20 counted once, as partial): **16 shipped /
2 partial (FR-09, FR-20) / 2 deferred (FR-18, FR-19)** out of FR-01..FR-20.
FR-20-signed is the third deferred row.

## Method and maturity definitions

Primary sources only, per the ticket: `docs/PRD.md`, `docs/ROADMAP.md`,
`GLOSSARY.md`, `docs/ARCHITECTURE.md`, `docs/perf-budgets.md`. Code was
cross-checked only where the docs are ambiguous (flagged ⚠ below).

The PRD groups FRs by priority (P0/P1/P2, `docs/PRD.md:35-62`) and does not
stamp each FR shipped/deferred. Maturity is therefore inferred from the
roadmap's delivered phases:

- **shipped** — mapped to a Phase 0–4 deliverable in `docs/ROADMAP.md:5-9`
  (Ph1 v0.1.0 = P0/FR-01..11, Ph2 v0.2.0 = P1/FR-12..16, Ph3 v0.3.0 includes
  FR-17 and unsigned FR-20, Ph4 v0.4.0 = UI polish over FR-08/FR-15).
- **partial** — part shipped, part deferred or not evidenced (FR-09, FR-20).
- **deferred** — P2 item with no Phase 0–4 deliverable, or explicitly
  deferred in the roadmap (FR-18, FR-19, FR-20-signed).

## Feature baseline (FR-01..FR-20)

| Feature | User-facing behaviour | Spec source | Maturity |
| --- | --- | --- | --- |
| FR-01 Multi-monitor discovery | Enumerates active displays with stable EDID-derived Monitor IDs and `DISPLAYCONFIG` friendly names, plus per-monitor capabilities (Gamma Ramp, Hardware Brightness, HDR state) | PRD FR-01 (P0); ROADMAP Ph1 `lumos-display` HAL; GLOSSARY Monitor ID | shipped |
| FR-02 Per-monitor colour temperature + software brightness | Independent Kelvin `1000K–10000K` per monitor (day `6500K`, night `3400K`, or `2700K` with extended gamma unlocked) and software brightness `10%–100%` baked into the gamma/MHC2 output without touching backlight power | PRD FR-02 (P0); ROADMAP Ph1; GLOSSARY Colour Temperature, Software Brightness | shipped |
| FR-03 Sync vs independent mode | "Sync with Master" links a monitor to the shared Master target; unsynced monitors hold independent overrides; signed per-monitor Calibration Offsets layer on the Master/preset baseline for mismatched panels | PRD FR-03 (P0); ROADMAP Ph1; GLOSSARY Master, Sync with Master, Calibration Offset | shipped |
| FR-04 Solar circadian scheduler | Offline NOAA sunrise/sunset from lat/lon, plus Manual Schedule (`manual_sunrise`/`manual_sunset`) and Static modes; configurable cosine transition `1–180` min; Solar Phases Day / Sunset Transition / Night / Sunrise Transition / Polar Day / Polar Night / Static | PRD FR-04 (P0); ROADMAP Ph1 (`solar.rs`, `schedule.rs` in ARCHITECTURE); GLOSSARY Schedule Mode, Solar Phase | shipped |
| FR-05 Hardware brightness (DDC/CI + WMI) | Query/set external backlight via `dxva2` DDC/CI and laptop panels via WMI (`0%–100%` physical backlight), falling back gracefully to software brightness where hardware control is unavailable | PRD FR-05 (P0); ROADMAP Ph1; GLOSSARY Hardware Brightness | shipped |
| FR-06 EEPROM-safe DDC/CI guard | Interactive slider drags debounce `>= 250 ms` or commit on release (`commit_hardware`); scheduled ramps quantize to `>= 2%` delta and `>= 60 s` cooldown; hardware writes never run at animation-tick frequency | PRD FR-06 (P0); ROADMAP Ph1; GLOSSARY EEPROM Guard | shipped |
| FR-07 Foreground/fullscreen watcher | Event-driven `SetWinEventHook` foreground watcher; smooth fade-out/in when a watched app or fullscreen game takes focus, fade back on release | PRD FR-07 (P0); ROADMAP Ph1 Sprint 3; ARCHITECTURE `lumos-win32` watcher | shipped |
| FR-08 System tray + GPUI flyout | Native tray icon: right-click quick menu, left-click opens the `360×440` GPUI flyout anchored above the taskbar — status header, `All` + per-monitor tabs with `DDC`/`HDR` badges, Kelvin + brightness sliders, 4 quick preset pills, next-solar countdown footer; flyout process exits 15 s after hiding (see Architecture) | PRD FR-08 (P0) + §5 UI; ROADMAP Ph1 flyout, Ph4 polish; GLOSSARY Flyout | shipped |
| FR-09 Global hotkeys ⚠ | Configurable bindings for Toggle Pause, Warmer/Cooler, Hardware Brightness Up/Down — five slots, with modifier-guarded binder + live conflict status (FR-15) and an OSD Toast announcing the result (Ph3). The PRD also lists "Quick Profile cycling" as a hotkey action; no such slot exists in config/CLI/UI (see Ambiguity A1) | PRD FR-09 (P0); ROADMAP Ph1 hotkeys, Ph2 binder, Ph3 OSD toast; GLOSSARY Hotkey Binding, OSD Toast | partial |
| FR-10 Gamma watchdog + clean exit | Re-applies the LUT on `WM_DISPLAYCHANGE`, power resume, and session unlock; periodic (5 s) drift check restores overwritten ramps; on clean exit restores neutral `6500K`/`100%` ramps on all managed monitors | PRD FR-10 (P0); ROADMAP Ph1 Sprint 3; GLOSSARY Gamma Watchdog | shipped |
| FR-11 Extended gamma unlock | Detects `GdiIcmGammaRange` registry status and offers a one-click elevated helper (`lumos.exe --unlock-gamma`, sets `256`) permitting effective channel scales below the standard Windows `0.502` readability floor (e.g. `2700K` nights) | PRD FR-11 (P0); ROADMAP Ph1; GLOSSARY Extended Gamma Range | shipped |
| FR-12 Custom tint + preset modes ⚠ | Per-monitor Custom Tint — per-channel RGB multiplier `0.0–1.0` multiplying the resolved (Master/preset) colour; built-in Preset Profiles (Kelvin + software/hardware brightness + optional tint). PRD names them Reading/Darkroom/Movie/Color-Accurate Neutral; shipped code names are `warm`, `reading`, `darkroom`, `movie`, `neutral` (Ambiguity A2) | PRD FR-12 (P1); ROADMAP Ph2 (Custom Tint, preset CRUD); GLOSSARY Custom Tint, Preset Profile | shipped |
| FR-13 Per-app profiles | Bind foreground `.exe` names (App Rules) to either pause colour shifting or activate a Preset Profile bundle (Kelvin/brightness/tint) while focused; managed in Dashboard "Profiles & Apps" and via `cli rule` | PRD FR-13 (P1); ROADMAP Ph2 preset/app-rule CRUD; GLOSSARY App Rule | shipped |
| FR-14 HDR / ACM support | Detects HDR vs ACM via `DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO` (`advancedColorEnabled` / `wideColorEnforced`) and switches per monitor to the Windows 11 WCS `MHC2` ICC backend (`200K × 10%` bank installed via `--setup-hdr`, plus on-demand custom-tint profile install); each monitor's prior default profile is snapshotted and restored on pause/exit/mode-switch | PRD FR-14 (P1); ROADMAP Ph2 (`--setup-hdr`); GLOSSARY ACM, Colour Backend, MHC2 Profile; ARCHITECTURE `WcsMhc2Backend` | shipped |
| FR-15 Full GPUI Dashboard | Separate resizable Dashboard (`880×580` default, `--ui --dashboard`) that stays open across focus loss: sidebar tabs Schedule / Displays / Profiles & Apps / Hotkeys & System, interactive 24-hour solar curve, per-monitor calibration strip (`±2000K`, `±50%`, Custom Tint, Colour Backend), full preset/app-rule editor, hotkey binder with live conflict status | PRD FR-15 (P1); ROADMAP Ph2; GLOSSARY Dashboard | shipped |
| FR-16 CLI & automation | `lumos cli` parity over the Named Pipe JSON-RPC: `status`, `monitors` (also works daemonless), `pause`/`auto`, `set`, `profile <name>`, `profiles <list\|show\|set\|delete>`, `rule <list\|set\|remove>`, `monitor <list\|set>`, `hotkey <list\|set\|clear>`, `config <get\|patch>`, streaming `events [--json]`, `shutdown`; human or `--json` output | PRD FR-16 (P1); ROADMAP Ph2 "full `lumos cli`"; ARCHITECTURE process split. Cross-checked against the CLI enum in `crates/lumos-bin/src/cli.rs:39-343` (README's shorter example list is not exhaustive) | shipped |
| FR-17 Per-monitor hardware RGB gain | Per-channel R/G/B gain inside the panel scaler via DDC/CI VCP `0x16/0x18/0x1A` (`0–100`% per channel) — hardware-side, distinct from software Custom Tint; guarded queued writes (capability query first), settable per monitor including via `cli monitor set --rgb-gain` | PRD FR-17 (P2) but delivered in ROADMAP Ph3; GLOSSARY Hardware RGB Gain | shipped |
| FR-18 Ambient light sensor | ALS-driven automatic brightness/temperature adjustment | PRD FR-18 (P2); no Phase 0–4 deliverable in ROADMAP | deferred |
| FR-19 Smart-lighting plugins | Sync plugins for Hue / WLED / Home Assistant | PRD FR-19 (P2); no Phase 0–4 deliverable in ROADMAP | deferred |
| FR-20 Distribution — unsigned | Unsigned portable `.zip` release (`lumos.exe` + LICENSE, SHA256 `checksums.txt`, smoke-run) attached to GitHub Releases, with prepared in-repo Scoop and WinGet manifests updated per release. WinGet *submission* is gated on resolving the "Lumos" naming/trademark collision first | PRD FR-20 (P2) in part; ROADMAP Ph3 ("unsigned portable zip release with prepared Scoop/WinGet manifests"); `packaging/README.md` (cited by ROADMAP) | partial |
| FR-20 Distribution — signed | Signed MSIX/InnoSetup installer, code-signing certificate decision, and store submission | PRD FR-20 (P2) in part; ROADMAP Ph3: "signed installer and store submission deferred" | deferred |

## Ambiguity flags

- **A1 — FR-09 "Quick Profile cycling" hotkey.** PRD FR-09 lists it among the
  configurable hotkey actions (`docs/PRD.md:45`), and the phrase occurs
  nowhere else in the repo. The shipped hotkey surface is exactly five slots
  — Toggle Pause, Temp Warmer, Temp Cooler, Brightness Up, Brightness Down
  (`crates/lumos-win32/src/hotkey.rs:15-31`, mirrored in the CLI action enum
  `crates/lumos-bin/src/cli.rs:268-280` and the Dashboard binder). Counted
  **partial** above on that evidence. Sensitivity: if "Quick Profile cycling"
  is read as the flyout's one-click preset pills (FR-08) rather than a hotkey
  slot, FR-09 rolls up to shipped and the FR counts become 17/1/2.
- **A2 — FR-12 preset names.** PRD lists *Reading, Darkroom, Movie,
  Color-Accurate Neutral* (`docs/PRD.md:51`); code defines five builtins
  `warm`, `reading`, `darkroom`, `movie`, `neutral`
  (`crates/lumos-core/src/config.rs:19`, `neutral` aliased from
  `color_accurate_neutral`). Functionally shipped; names differ, and there is
  an extra `warm` builtin the PRD does not list.
- **A3 — FR-07 vs FR-13 overlap.** Both PRD entries describe per-app behaviour.
  Shipped shape (GLOSSARY App Rule): one mechanism — foreground exe match →
  pause or activate a Preset Profile — with FR-07 wing covering the
  watcher/fullscreen fade and FR-13 covering the exe→profile binding. There is
  no separate per-exe raw-Kelvin binding outside a profile bundle.
- **A4 — PRD carries no per-FR status.** Shipped/deferred is inferred from
  ROADMAP phase deliverables (see Method). FR-17 is the case this matters
  most: P2 in the PRD, but explicitly a Ph3 deliverable, hence shipped.
- **A5 — FR-20 "prepared manifests" ≠ published listings.** Scoop/WinGet
  manifests exist in-repo and are filled per release, but WinGet submission
  awaits the naming decision (`packaging/README.md:29-37`); the portable zip
  is the actually-published channel. Hence partial, not shipped.

## Supplementary shipped / future items (not FR-numbered, not in the counts)

| Item | Behaviour | Source | Maturity |
| --- | --- | --- | --- |
| Process split & zero idle VRAM | Single `lumos.exe`: `--daemon` (default, no GPUI/DirectX, tray/scheduler/hooks/IPC) owns system state; `--ui` is an on-demand GPUI process that exits 15 s after hiding so idle VRAM is 0 MB; `cli` is a thin client over the same `\\.\pipe\lumos-ipc-v1` JSON-RPC 2.0 pipe. Crash isolation: a GPU/UI failure never tears down daemon ramps | ARCHITECTURE §2; PRD pillars 4–5 | shipped |
| Config persistence | Versioned TOML schema (`schema_version = 1`) with validation and atomic write (temp file + rename) | ARCHITECTURE `lumos-core` (`config.rs`); PRD persona 3 (dotfiles-friendly TOML) | shipped |
| Pause / Return to Auto | Pause holds neutral `6500K`/`100%` without modifying saved schedule (indefinite, timed, or until sunrise — also tray-menu entries); Return to Auto clears pauses/overrides back to the scheduled curve or App Rules | GLOSSARY Pause, Return to Auto; PRD FR-09 | shipped |
| Autostart | Daemon can launch at logon (part of `lumos-win32`) | ARCHITECTURE `lumos-win32` | shipped |
| OSD Toast | Transient on-screen text announcing a hotkey action's result, auto-dismissed; gained fade motion in Ph4 | ROADMAP Ph3; Ph4; GLOSSARY OSD Toast | shipped |
| Phase 4 UI/UX polish | Design-engineering pass over Flyout + Dashboard: motion timing/easing, drag & slider feel, popover/tooltip detail, press feedback | ROADMAP Ph4 v0.4.0 | shipped |
| Reduced Motion | Honours the Windows client-area animation preference (motion collapses to instant/opacity-only); Lumos deliberately has no setting of its own — a Lumos-specific toggle does not exist | GLOSSARY Reduced Motion; ROADMAP Ph4 | shipped (Windows setting); Lumos toggle: deferred |
| Cross-platform (Phase 5) | macOS (`CoreDisplay`/IOKit DDC) and Linux (`wlr-gamma-control`/`ddcutil`) backends | ROADMAP Ph5 v1.0.0 (future, wayfinder-shaped entry) | deferred |

## Measured performance baseline (perf-budgets.md)

Budgets from PRD §2 (`docs/PRD.md:22-25`): daemon < 12 MB working set,
< 0.2% average CPU, 0 MB VRAM with UI closed; flyout interactive < 150 ms;
temperature slider < 16 ms; DDC/CI commit < 200 ms after settle. Smoke run
2026-12-08 (`docs/perf-budgets.md:14-29`, harness `scripts/perf-smoke.ps1`):

| Metric | Measured | Budget | Verdict |
| --- | --- | --- | --- |
| Daemon private working set (max / median) | 2.60 MB / 2.57 MB | 12 MB | PASS |
| Daemon CPU (avg, % of one core, quiet 10 s) | 0.0000% at 4 dp (≈ <0.0001%, idle) | 0.2% | PASS |
| `cli status` round-trip (median / max, n=15) | 11.9 ms / 12.9 ms | 150 ms | PASS |
| `--ui` cold spawn → window handle | 108 ms | 150 ms | PASS (proxy) |

Caveats recorded in the source and relevant to competitor claims
(`docs/perf-budgets.md:31-62`): total working set (max 31.68 MB) counts shared
exe/DLL image pages and is reported, not judged — private working set is the
budget's metric; CPU is below counter resolution while idle (the 5 s gamma
watchdog readback runs on the hardware worker); `cli status` is end-to-end
(spawn + pipe + RPC + print) while the flyout path in a live `--ui` process
has no spawn cost; the 108 ms `--ui` figure is a cold-start proxy for
input-interactive latency, not a warm-path measurement. A spawned-daemon run
(2026-12-09) read private WS max 2.47 MB, `cli status` median 11.6 ms, and
warm `--ui` probe 102 ms (one cold outlier 969 ms against a fresh temp
config); an informational CI smoke job exercises the spawned path per push/PR.

## Phase timeline recap

| Phase | Version | FR coverage |
| --- | --- | --- |
| 0 | v0.0.1 | Workspace, pinned `gpui-kit`, crate boundaries, minimal flyout (proof of life) |
| 1 (MVP) | v0.1.0 | FR-01..FR-11 |
| 2 (Complete + HDR) | v0.2.0 | FR-12..FR-16 |
| 3 (Ecosystem & Polish) | v0.3.0 | FR-17, FR-20 unsigned, OSD Toast |
| 4 (UI/UX Polish) | v0.4.0 | Flyout/Dashboard motion + Reduced Motion consistency over FR-08/FR-09/FR-15 |
| 5 (future) | v1.0.0 | Cross-platform macOS/Linux (no FR number) |

Deferred beyond the table: FR-18 (ALS), FR-19 (Hue/WLED/Home Assistant
plugins), FR-20-signed (signed MSIX/InnoSetup + store submission), a
Lumos-specific Reduced Motion toggle, and Phase 5 cross-platform backends.

## Sources

- `docs/PRD.md` — FR-01..FR-20 (`:37-62`), budgets (§2), UI language (§5)
- `docs/ROADMAP.md` — phase deliverables (`:5-10`), MVP sprint breakdown (`:14-17`)
- `GLOSSARY.md` — Monitor/Master/Calibration Offset, Colour Temperature, Custom Tint vs Hardware RGB Gain, Schedule Mode/Solar Phase, Pause/Preset/App Rule/Return to Auto, EEPROM Guard/Gamma Watchdog, Flyout/Dashboard/OSD Toast/Hotkey Binding/Reduced Motion
- `docs/ARCHITECTURE.md` — GPUI pinning (§1), process split (§2), crate layout (§3)
- `docs/perf-budgets.md` — budgets, 2026-12-08 smoke measurements, metric caveats, reproduce steps
- `packaging/README.md` — unsigned Phase 3 distribution, manifest flow, WinGet naming gate (referenced by ROADMAP Ph3)
- Code cross-checks (ambiguities only): `crates/lumos-win32/src/hotkey.rs:15-31` (A1), `crates/lumos-core/src/config.rs:19` (A2), `crates/lumos-bin/src/cli.rs:39-343` (FR-16 command surface)
