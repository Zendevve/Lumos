# Phase 3: Hardware RGB Gain writes get their own EEPROM guard state; OSD Toast is a layered Win32 toast window

Hardware RGB Gain (DDC/CI VCP `0x16/0x18/0x1A`) writes land in monitor NVRAM like brightness VCP `0x10`, but they are per-channel panel-calibration values driven by discrete user/profile actions, not by the circadian brightness ramp. Lumos therefore gives Hardware RGB Gain its own per-Monitor guard state in `lumos-core` (independent cooldown clock, same ADR-0005 floors and `DdcciConfig`, max-channel delta rule) instead of widening `EepromGuardState` to a second quantity, and implements hotkey feedback as a custom layered Win32 toast window in `lumos-win32` driven by the daemon, since `--daemon` may not init GPUI/DirectX (ADR-0001) and WinRT toast notifications persist in the notification center with AppUserModelID registration baggage.

## Considered Options

- **Shared guard state with Hardware Brightness:** one last-written/cooldown record for both quantities. Rejected: a brightness write would consume the cooldown window for an unrelated gain change (and vice versa), and delta semantics differ (single percent vs per-channel triple).
- **Derived gain (hardware path replaces Custom Tint on DDC-capable monitors):** rejected in favour of an independent saved per-Monitor setting that stacks with software Custom Tint, so SDR gamma, MHC2 ICC, and panel scaler gains compose predictably and no existing Custom Tint behaviour changes.
- **WinRT ToastNotifications for hotkey feedback:** rejected: persistent notification-center UX and identity registration are wrong for transient hotkey acknowledgement; spawning `--ui` for toasts violates the ephemeral-UI model (ADR-0001).
- **DirectComposition overlay window:** rejected for the same reason ADR-0006 rejects overlays for colour shifting — a GDI-rendered layered window is sufficient for static text and keeps the daemon GPU-free.

## Consequences

- ADR-0005's EEPROM floors (`delta >= 2%`, `cooldown >= 60s`, `>= 250ms` debounce) apply to Hardware RGB Gain writes through the gain guard state; direct sets are interactive commits, automated (App Rule/profile) activations are scheduled-class and may defer to the next reconcile tick.
- Hardware RGB Gain persists on the panel after daemon exit, Pause, or Monitor disable — like Hardware Brightness today, and unlike Gamma Ramps/MHC2 profiles which are restored. No snapshot/restore in Phase 3.
- The OSD Toast is best-effort under exclusive-fullscreen games (layered windows may not composite); tray tooltip remains the always-available fallback surface.
- Capability gating for RGB gain comes from MCCS capabilities-string parsing (`GetCapabilitiesString*`) with per-channel presence/maximum; no empirical probe writes.
