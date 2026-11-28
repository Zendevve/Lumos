# Pin `gpui-kit` for UI and isolate Win32 tray/hooks without tray GUIDs

Because upstream `gpui` on crates.io stalled at `0.2.2` without Windows system tray or global hotkey support, Lumos pins `gpui-kit = "=0.11.0"` strictly inside `lumos-ui` and implements tray, hotkeys, power/session windows, and foreground hooks in `lumos-win32` (`tray-icon`, `muda`, `global-hotkey`, `windows`). On Windows, `LumosTray` intentionally omits `.with_guid(...)` on `TrayIconBuilder` because `tray-icon 0.27.0`'s `set_tooltip` omits `NIF_GUID` during `NIM_MODIFY`—causing `Shell_NotifyIconW` to fail with `E_FAIL` (`0x80004005`)—and static GUIDs collide across debug, release, and installed executable paths.

## Consequences

- Do not upgrade or replace `gpui-kit` without verifying against `Cargo.lock`, and do not add `.with_guid(...)` while on `tray-icon 0.27.0`.
- Tooltip updates when `Shell_TrayWnd` is absent or still initializing are deferred and flushed on `TaskbarCreated` or bounded retry timers rather than failing noisily at startup.
