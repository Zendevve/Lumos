# Use Windows WCS MHC2 ICC profiles for HDR and ACM displays

Because `AGENTS.md` forbids initializing DirectX/GPU devices in `--daemon`, and standard transparent `DirectComposition`/`WS_EX_LAYERED` tint windows rely on `SrcOver` alpha compositing that lifts HDR black levels and conflicts with fullscreen MPO/anti-cheat games, Lumos uses Windows 11 WCS **MHC2** ICC profiles (`ColorProfileAddDisplayAssociation` / `ColorProfileSetDisplayDefaultAssociation`) inside `lumos-display` for displays in HDR or Auto Color Management (`ACM`) mode. Since `InstallColorProfileW` requires administrator access to copy profiles into `%SystemRoot%\System32\spool\drivers\color`, a one-time elevated `--setup-hdr` helper installs a quantized `200K × 10%` (`460`-profile, `1000K..=10000K` × `10%..=100%`) `MHC2` bank (plus `--setup-hdr --uninstall` cleanup, and on-demand UAC install for saved custom HDR tint profiles), allowing the un-elevated daemon to switch associations in current-user scope at quantized `>= 250 ms` intervals without runtime UAC prompts.

## Considered Options

- **Ephemeral `lumos.exe --overlay` DirectComposition child process:** Gives continuous un-elevated 30 Hz tinting, but introduces a topmost overlay HWND, `SrcOver` black-level washout, and child-process synchronization across fullscreen/secure-desktop switches.
- **Windows Magnification API (`MagSetFullscreenColorEffect`):** Hardware-composited without admin writes, but applies a single color matrix globally across the entire virtual desktop instead of per-monitor calibration.
- **In-daemon DirectComposition/D3D11 overlay:** Violates `AGENTS.md` Rule 1 (zero DirectX context in `--daemon`).

## Consequences

- `BackendOverride::Overlay` is renamed to `BackendOverride::Mhc2` (accepting `"overlay"` as a backward-compatible `serde` alias when parsing older `config.toml` files).
- Lumos must snapshot each display's pre-existing default profile before associating an `MHC2 Profile` and disassociate/restore it on **Pause**, **Monitor** disable, SDR return, or daemon exit.
- Displays running in HDR/ACM without `--setup-hdr` completed yet gracefully skip color shifting and surface a setup prompt rather than silently raising UAC dialogs.
