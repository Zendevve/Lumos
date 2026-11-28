# Target the Windows GUI subsystem and attach parent consoles selectively

`lumos.exe` sets `#![cfg_attr(windows, windows_subsystem = "windows")]` so Explorer, tray, and HKCU `Run` autostart launches never flash a console window, while `main()` attaches to the parent terminal console (`AttachConsole(ATTACH_PARENT_PROCESS)`) and restores any pre-existing redirected `stdin`/`stdout`/`stderr` handles when invoked from a terminal (suppressed for tray-spawned `--ui` launches via `LUMOS_NO_ATTACH_CONSOLE=1`).

## Considered Options

- **Console subsystem (`windows_subsystem = "console"`):** Rejected because Explorer/autostart launches open a visible console window.
- **Separate `lumos-cli.exe` binary:** Rejected to preserve single-binary packaging and distribution.

## Consequences

- CLI commands (`lumos.exe cli ...`) and `--help`/`--version` work in `cmd.exe` and redirected pipes, while interactive PowerShell users must pipe output (e.g. `| Out-Host`) so PowerShell waits for the GUI-subsystem process and flushes output synchronously.
