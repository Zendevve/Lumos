# Single-binary process split between `--daemon` and `--ui`

Lumos ships as one executable (`lumos.exe`) that runs the headless `--daemon` without initializing GPUI or any DirectX/GPU device and spawns itself with `--ui` as an ephemeral child process communicating over Named Pipe JSON-RPC 2.0 (`\\.\pipe\lumos-ipc-v1`), tearing `--ui` down 15 seconds after hiding.

## Considered Options

- **In-process GPUI thread inside the daemon:** Rejected because keeping a DirectX/GPUI device alive permanently consumes background VRAM, and GPU driver TDR resets would risk tearing down circadian scheduling and neutral gamma restoration.
- **Separate daemon and UI binaries:** Rejected to keep single-file portable installation, HKCU autostart registration, and CLI invocation simple.

## Consequences

- Idle background VRAM remains 0 MB while the flyout is closed.
- UI, CLI, and daemon share one serialized JSON-RPC contract (`\\.\pipe\lumos-ipc-v1`) and separate single-instance mutexes.
