# AGENTS.md — Lumos Engineering Harness

## Mission
Build **Lumos**, a Windows-first Rust + GPUI display color temperature, circadian scheduling, and DDC/CI hardware brightness utility.

## Non-Negotiable Architecture Rules
1. **Strict Process Split (Single Binary):**
   - `lumos.exe --daemon` owns the system tray, Win32 hooks, display backends, scheduler, and Named Pipe IPC. It MUST NOT initialize GPUI or create any DirectX/GPU device.
   - `lumos.exe --ui` is the GPUI frontend. It connects to `--daemon` over `\\.\pipe\lumos-ipc-v1`, renders the flyout/settings UI, and exits cleanly 15 seconds after hiding so idle VRAM is 0 MB.
   - `lumos.exe cli <args>` sends JSON-RPC commands over the same Named Pipe.
2. **Pure Core Isolation:**
   - `crates/lumos-core` MUST have zero `windows`, `gpui`, or OS-specific dependencies.
   - All time-dependent logic (solar math, ramp interpolation, pause timers) MUST accept an injected timestamp (`DateTime<Utc>` / `Duration`) for deterministic unit tests.
3. **Win32 Safety & Threading:**
   - Never call `SetDeviceGammaRamp` or `dxva2` DDC/CI APIs on the UI thread or Win32 message-pump thread (they can block 50–200 ms). Route all hardware calls to dedicated display worker tasks.
   - Always pair `CreateDCW` with `DeleteDC` and `GetPhysicalMonitorsFromHMONITOR` with `DestroyPhysicalMonitors` using RAII drop guards.
   - Wrap all `unsafe` Win32 FFI calls inside safe, documented wrapper modules in `lumos-display` and `lumos-win32`. Zero `unsafe` in `lumos-core` or `lumos-daemon` (`#![forbid(unsafe_code)]`).
4. **EEPROM Protection (DDC/CI):**
   - Never issue DDC/CI writes during smooth animation ticks.
   - Interactive brightness slider drags MUST debounce (`>= 250ms`) or commit on pointer release (`commit_hardware: true`).
   - Scheduled hardware brightness updates MUST enforce `delta >= 2%` and `cooldown >= 60s`.
5. **GPUI Dependency Pinning:**
   - Do NOT use the outdated `gpui = "0.2"` crate from crates.io.
   - Use pinned `gpui-kit` (`=0.11.0`, or `gpui-ce`) verified against `Cargo.lock`. Before writing GPUI view code, grep `crates/lumos-ui/src` for a call site, then the gpui-component/gpui-pre registry source — gotchas: `docs/agents/gpui-crate-notes.md`.
6. **Clean Teardown:**
   - On daemon exit (`SIGINT`, `WM_CLOSE`, `WM_ENDSESSION`, or panic hook), restore neutral `6500K` GDI gamma ramps on all managed monitors.

## Build & Verification Commands
- Format & Lint: `cargo fmt --check && cargo clippy --workspace --all-targets -- -D warnings`
- Pure Core Tests: `cargo test -p lumos-core`
- Full Workspace Build (Windows): `cargo build --workspace`
- Dry-Run Hardware Check: `cargo run -p lumos-bin -- cli monitors --json`
- PowerShell + `gh`: jq expressions in single quotes (double quotes expand `$...`); or skip jq and use `--template`/plain output.
- Cargo in PowerShell: progress goes to stderr — judge success by `$LASTEXITCODE`, not the error stream.
- Timing a process: use the .NET Process API. `Start-Process -Wait` adds ~1 s per call on Windows PowerShell 5.1 (see "Harness pitfall", `docs/perf-budgets.md`).
- GUI-subsystem binary output: see README, "PowerShell Note … | Out-Host".

## Implementation Discipline
- Build vertically: Core -> Display HAL -> Daemon/IPC -> GPUI UI.
- Keep commits/PRs atomic per sprint task.
- When encountering a Win32 API edge case (e.g., HDR active monitor, `SetDeviceGammaRamp` returning `FALSE`), log structured diagnostics via `tracing::warn!` and degrade gracefully—never panic the daemon.
- At shutdown, apply queued hardware restores before clearing pending queues so teardown restores actually run (Rule 6).
- Floor safety policy at the point of use: effective EEPROM delta/cooldown/debounce are `max(configured, Rule 4 floor)` so no config source (file, CLI patch, RPC) can weaken them.
- windows-crate calls: grep `crates/` for an existing call site first, then the windows 0.62 registry source for the exact signature — never guess a signature. Gotchas: `docs/agents/win32-crate-notes.md`.
- Source edits via the edit tool; scripts only for repo-wide mechanical transforms, with `git diff` review of script output before compiling. This harness corrupts less-than signs in edit payloads (generics truncate or flip; cost two sessions): route generic-heavy edits through eval with § for less-than and ¤ for greater-than, treat a 0-hit replace as failure (verify counts), and run `cargo fmt` plus a check immediately after.
- Before adding a required field to a widely-constructed struct, grep-count its construction sites first.
- Subagent gate ownership: implementers run crate-scoped tests plus fmt/clippy; the merger runs the one full workspace gate on the merged tree; marking a PR ready quotes `gh pr checks` results, not a local rerun. Required (non-informational) checks gate readiness; `continue-on-error` jobs need not settle.
- Parallel worktrees on one machine share one `CARGO_TARGET_DIR`: cargo serializes on the build lock and reuses registry artifacts — measured 28.3 s vs 38.3 s wall for two concurrent cold `cargo check -p lumos-display` runs (2026-12-09). Divergent worktrees must NOT share a `CARGO_TARGET_DIR` — cross-contamination between different-source builds was observed in the Phase 4.1 review-fix run (stale artifacts from another tree leaking into a build); sharing is only safe for identical-source builds. Use each worktree's default target dir (`env CARGO_TARGET_DIR` unset) unless the sources are identical. Overlap exploration and edits across implementers, but serialize their `cargo test`/`cargo clippy` runs: six concurrent cold builds on this host thrash the disk and took ~35 min for gates that ran serially in 30–90 s (Phase 4.6 run, 2026-12-24).
- `git worktree add` paths resolve under `E:/tmp` on this host, not the OS temp dir — a worktree given as `C:\Users\zendevve\AppData\Local\Temp\wt-…` does not exist; verify with `git -C <path> log --oneline -1` before editing (Phase 4.6 run, 2026-12-24).
- The selective `commit` namespace (eval) can drop formatter-produced hunks as "unrecorded" and commit only part of a file (observed twice in the Phase 4.6 run). After any such commit, verify with `git diff HEAD --stat` and `git show HEAD --stat`; if hunks are missing, `git add` the exact files and `git commit --amend --no-edit`, then re-run the gate on the amended tip.
- Long implement-spec runs integrate from a clean checkout, never the user's live tree. If the main tree is dirty, mergers advance the integration branch via plumbing merges (`git merge-tree`/`commit-tree`/`update-ref`), run the full gate in a clean `git archive HEAD` export, and hash-verify the dirty files unchanged (Phase 4.5 run: 4 such merges).
- Subagent implementers commit per sub-slice as they go; a run never ends on an uncommitted tree or an unresolved merge without exact resume steps in its report (Phase 4.5: #86/#89 budget aborts).
- Checkouts: prefer `ovnfs new`; when `ovnfs serve` is unavailable on the host (WinFsp / SMB port-445 bind failure observed), `git worktree add` from the integration branch is the blessed fallback — the divergent-source `CARGO_TARGET_DIR` rule above applies either way.
- Worktree cleanup on Windows: delete each checkout's `target/` first (or `git worktree remove --force`) and budget minutes per tree — locked artifacts and multi-GB targets time out naive removals (Phase 4.5 cleanup).
- Subagent model routing on this machine: the Devin route exhausts its daily quota mid-run and new spawns then die instantly (Phase 4.5: 3 deaths; Phase 4.6: #109 implementer + a merger). Default implement-spec implementers and mergers to the non-Devin route (`sonic`); if a spawn dies with `failed_precondition: Your daily usage quota has been exhausted`, respawn the same slice on the other route immediately — do not retry Devin, and do not report the ticket blocked. Tracked: #111.

## Agent skills

### Issue tracker

Issues and specs live in GitHub Issues on `Zendevve/Lumos` via the `gh` CLI. See `docs/agents/issue-tracker.md`.

### Triage labels

The five canonical triage roles map to labels of the same name (`needs-triage`, `needs-info`, `ready-for-agent`, `ready-for-human`, `wontfix`). See `docs/agents/triage-labels.md`.

### Coding standards

Review-time judgement calls (theme seams, documentation accuracy): `CODING_STANDARDS.md`, read by code-review agents. Implementation works from this file plus the relevant ADR.

### UI map

Dashboard/flyout surfaces in `crates/lumos-ui`: `docs/agents/ui-map.md` - tabs, feedback banners/toasts, theme tokens, curve math, so you do not grep the 5k-line files.

### Domain docs

Single-context: one root `GLOSSARY.md` plus `docs/adr/`. See `docs/agents/domain.md`.
