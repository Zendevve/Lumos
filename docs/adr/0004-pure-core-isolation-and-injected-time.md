# Isolate pure domain logic in `lumos-core` with injected timestamps

`crates/lumos-core` forbids `unsafe` code (`#![forbid(unsafe_code)]`), takes zero `windows`, `gpui`, or OS-specific dependencies, and accepts explicit injected `DateTime<Utc>` and `Duration` inputs across solar math, schedule interpolation, pause expiration, and EEPROM guard decisions.

## Consequences

- All circadian, color science, config, and priority-stack invariants run deterministically in fast unit tests without Windows display hardware or real-time sleeps.
- OS wall-clock queries, timezone offsets, and Win32/hardware I/O remain strictly confined to `lumos-display`, `lumos-win32`, and `lumos-daemon`.
