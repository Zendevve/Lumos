# Lumos — Phased Implementation Roadmap

| Phase | Version | Milestone Focus | Key Deliverables |
| --- | --- | --- | --- |
| **Phase 0** | `v0.0.1` | Workspace & Proof of Life | Cargo workspace, verified `gpui-kit` dependency & minimal dark flyout window, crate boundaries. |
| **Phase 1 (MVP)** | `v0.1.0` | Core Engine + Win32 MVP | `lumos-core` pure logic + tests, `lumos-display` GDI/DDC/CI/WMI/Registry HAL, `lumos-win32` hooks/tray/hotkeys/pipe, `lumos-daemon`, `lumos-ui` flyout. |
| **Phase 2** | `v0.2.0` | Complete Package & HDR | Full `880×580` GPUI Dashboard (`--ui --dashboard`), interactive 24h solar curve graph, per-monitor calibration strip & `Custom Tint`, preset profile + per-app rule CRUD, interactive hotkey binder, Windows 11 HDR/ACM WCS `MHC2` ICC profile backend (`--setup-hdr`), full `lumos cli`. |
| **Phase 3** | `v0.3.0` | Ecosystem & Polish | Hardware RGB gain VCP (`0x16-1A`), OSD hotkey toast, unsigned portable zip release with prepared Scoop/WinGet manifests (signed installer and store submission deferred — see `packaging/README.md` and issue #17). |
| **Phase 4** | `v0.4.0` | UI/UX Polish | Design-engineering pass over the Flyout and Dashboard (Emil Kowalski principles via the `emil-design-eng` skill): micro-interaction feel, motion timing/easing, drag & slider behavior, popover/tooltip detail, and reduced-motion/accessibility consistency. Scoped by a grill-with-docs + audit before implementation. |
| **Phase 4.1** | `v0.5.0` | Parity Foundations | Hotkey-surface expansion (toggle-Flyout, reset-offset, quick-profile cycling, parameterized profile activation), tray preset ladder + pinned profiles, portable/env config + reset-all + `--start-hidden`, Diagnostics section, monitor identity basics (rename/identity/sort/hide/skip/block), doc syncs (until-sunrise, autostart FR, privacy statement). From the parity wayfinder map (#26), sequenced 2026-12-09. |
| **Phase 4.2** | `v0.6.0` | Parity Schedule | Bedtime wake-time shaping, browser-assisted location entry, transition offset + fast modes, DST smoothing, minute offset, lighting/schedule presets, timed activation, preview gesture + cycle playback, Solar Time readout. |
| **Phase 4.3** | `v0.7.0` | Parity Hardware Depth | HDR SDR-white-level backend, DDC contrast, input-source switching, colour presets, scoped generic-VCP system + brightness-VCP remap, range remap, calibration curves, Turn Off Displays. |
| **Phase 4.4** | `v0.8.0` | Parity Experience | GDI-only Grayscale, warmer-dims coupling, dim-on-disable, idle dimming, slider-overlay HUD, per-monitor Pause, exclude toggle, RDP disable, wheel/arrow inputs, Dashboard position memory. |
| **Phase 4.5** | `v0.9.0` | Parity Ecosystem | FR-18 full ambient-light control, then FR-19 Hue/LAN smart-lighting (opt-in local-only). |
| **Phase 5** | `v1.0.0` | Cross-Platform | macOS (`CoreDisplay`/IOKit DDC) and Linux (`wlr-gamma-control`/`ddcutil`) backends. Moved from Phase 4 (2026-12-08) so UI/UX polish ships first; entry to this phase is wayfinder-shaped (see ask-matt flow). |

## MVP Sprint Breakdown

1. **Sprint 1 (`lumos-core`):** `color.rs`, `solar.rs`, `schedule.rs`, `state.rs`, `config.rs`, `ipc.rs` with 100% deterministic unit tests.
2. **Sprint 2 (`lumos-display`):** `QueryDisplayConfig` topology & HDR detection, worker-threaded GDI gamma + readback, `dxva2` DDC/CI with `EepromGuard`, WMI laptop brightness, `GdiIcmGammaRange` unlock helper.
3. **Sprint 3 (`lumos-win32` + `lumos-daemon`):** Hidden top-level tool window (`WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`, no taskbar presence) for power/display/session events — a top-level HWND is required for `WTSRegisterSessionNotification` and the `TaskbarCreated` broadcast — `SetWinEventHook` fullscreen/app detector, Named Pipe JSON-RPC server, tray icon + hotkeys, 5 s gamma watchdog, clean neutral restore on exit.
4. **Sprint 4 (`lumos-ui`):** Frameless DPI-scaled GPUI tray flyout, Named Pipe live sync, monitor tabs, live Kelvin & debounced DDC sliders, settings drawer, 15 s idle teardown.
