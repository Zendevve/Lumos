# Packaging

Unsigned Phase 3 distribution (FR-20): portable zip releases with in-repo
Scoop and WinGet manifests. Code signing and a signed installer (MSIX /
InnoSetup) are deferred pending a certificate decision.

## Release flow

1. Bump the workspace version (`Cargo.toml` `[workspace.package].version`)
   and tag the release commit `vX.Y.Z`.
2. The tag triggers `.github/workflows/release.yml`: it builds
   `cargo build --release -p lumos-bin` (strip + thin-LTO profile),
   packages `lumos.exe` + `LICENSE.txt` into
   `lumos-X.Y.Z-windows-x64.zip`, writes SHA256 `checksums.txt`, smoke-runs
   the packaged binary (`cli monitors --json`), and attaches both files to
   the GitHub Release.
3. `workflow_dispatch` runs the same pipeline as a dry run and uploads the
   zip/checksums as workflow artifacts instead of publishing.

## Per-release manifest updates

- `packaging/scoop/lumos.json`: set `version` and replace the
  `hash` placeholder with the zip SHA256 from `checksums.txt`
  (the `autoupdate.hash` regex already tracks the published checksums file).
- `packaging/winget/Lumos.Lumos/<version>/`: copy the previous version
  folder, bump `PackageVersion` in all three files, update
  `InstallerUrl`, and replace `InstallerSha256`.

## WinGet gate

Before submitting to `microsoft/winget-pkgs`, resolve the PRD naming note:
evaluate the "Lumos" collision (e.g. the independent `lenbrocki/lumos`
macOS DDC/CI app) and trademarks, and decide any brand qualifier for the
WinGet listing (e.g. "Lumos Display"). The manifests here are prepared in
`PackageIdentifier: Lumos.Lumos` form; adjust the identifier and folder
layout (`manifests/l/Lumos/<Qualifier>/...`) if a qualifier is chosen.
Scoop/zip distribution under the current name is unaffected.
