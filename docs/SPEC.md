# Lumos — Technical Specification

## 1. Configuration Schema (`config.toml`)

Path resolution (`resolve_config_path`, pure function of injected env/presence facts): `LUMOS_CONFIG_PATH` environment override (a file path, or a directory meaning `lumos.toml` inside it) > a `lumos.toml` present beside the executable > `%APPDATA%\Lumos\config.toml` > `%USERPROFILE%\AppData\Roaming\Lumos\config.toml` > `lumos-config.toml` in the current directory. With neither the env override nor an exe-local file, resolution is byte-identical to the historical `%APPDATA%` fallback chain.

Atomic write strategy: serialize pretty TOML to a sibling temp file, call `sync_all()`, and atomically rename over `config.toml`.

Autostart: `general.autostart` (default `true`) is synced by the daemon to HKCU `Software\Microsoft\Windows\CurrentVersion\Run`, value `Lumos` = `"<exe>" --daemon` (written when enabled, removed when disabled) — at daemon startup and on config update when the value changes.

```toml
schema_version = 1

[general]
autostart = true
start_minimized = true
restore_gamma_on_exit = true
gamma_watchdog_interval_secs = 5
extended_gamma_acknowledged = false

[schedule]
mode = "solar"                     # "solar" | "manual" | "static"
latitude = 14.2783
longitude = 121.4150
manual_sunrise = "06:30"
manual_sunset = "18:00"
transition_minutes = 45
day_kelvin = 6500
night_kelvin = 3200
day_brightness = 80
night_brightness = 35
schedule_hardware_brightness = true

[ddcci]
enabled = true
eeprom_min_delta_percent = 2
eeprom_min_interval_secs = 60
slider_debounce_ms = 250
max_retries = 3

[automation]
pause_on_fullscreen = true
fullscreen_ignore_list = ["explorer.exe", "SearchHost.exe"]
transition_on_pause_ms = 1200

[als]                               # ambient light sensor (#85); "off" default
mode = "off"                        # "off" | "display" | "auto"
smoothing_secs = 15                 # 1..=300
stale_secs = 120                    # 10..=3600

[smart_lighting]                    # FR-19 smart lighting (#88); disabled = zero sockets
enabled = false                     # opt-in; while false no worker, sockets, discovery, or polls exist
send_interval_secs = 15             # 1..=86400 validated; floored at 5 at point of use
backoff_minutes = 30                # 1..=1440; manual-change back-off duration
poll_interval_secs = 60             # 5..=86400; readback divergence poll (Hue/WLED only)
# Targets are keyed by name; the `name` field must match its key. Endpoint
# hosts/URLs are validated local at config-save (private/loopback/link-local
# IPs or LAN hostnames; public destinations rejected). Secrets
# (api_user_token, bearer_secret) live only in this local TOML file: they are
# never serialized to JSON/IPC, are redacted in Debug, and are masked in UI/CLI.
[smart_lighting.targets.bridge]
kind = "hue"                        # "hue" | "wled" | "webhook"
name = "bridge"
host = "192.168.1.10"               # local Bridge address (paired by link-button press)
api_user_token = ""                 # paired local API user (secret)
enabled = true
[[smart_lighting.targets.bridge.lights]]
id = "1"                            # Hue light id; only listed+enabled lights are sent to
enabled = true
dusk_to_dawn = false
recalibration = { min_percent = 0, max_percent = 100 }
[smart_lighting.targets.strip]
kind = "wled"
name = "strip"
host = "192.168.1.20"
enabled = true
light = { id = "main", enabled = true, dusk_to_dawn = false, recalibration = { min_percent = 0, max_percent = 100 } }
[smart_lighting.targets.ha]
kind = "webhook"
name = "ha"
url = "http://192.168.1.30:8123/api/webhook/lumos"  # local HTTP(S) URL
bearer_secret = ""                  # optional bearer secret
enabled = true

[[app_rules]]
process_name = "Photoshop.exe"
action = "pause"

[[app_rules]]
process_name = "Code.exe"
action = "profile"
profile_name = "focus_warm"

[monitors."DEL_41A2_SN12345"]
friendly_name = "Dell U2723QE"
sync_with_master = true
kelvin_offset = 200
brightness_offset = 0
backend_override = "auto"          # "auto" | "gdi" | "mhc2" | "disabled" ("overlay" accepted as alias)
custom_tint = { enabled = false, r = 1.0, g = 0.95, b = 0.85 }
als_enabled = false                 # per-Monitor ALS opt-in (mode "auto" only)
als_dark_lux = 10.0                 # lux -> als_min_brightness_percent
als_bright_lux = 1000.0             # must exceed als_dark_lux
als_min_brightness_percent = 10
als_max_brightness_percent = 100

[profiles.darkroom]
kelvin = 1900
software_brightness = 60
hardware_brightness = 15
tint_rgb = [1.0, 0.12, 0.05]

[hotkeys]
toggle_pause = "Ctrl+Alt+P"
temp_warmer = "Ctrl+Alt+Down"
temp_cooler = "Ctrl+Alt+Up"
brightness_up = "Ctrl+Alt+Right"
brightness_down = "Ctrl+Alt+Left"
toggle_window = ""                 # Flyout show/hide; unbound by default
reset_offset = ""                  # clear manual offsets only; unbound by default
quick_profile_cycle = ""           # step to next Preset Profile; unbound by default
activate_profile = ""              # activate activate_profile_name; unbound by default
activate_profile_name = ""         # profile for activate_profile ("" = none)
```

Schema stays version 1: the `[als]`, per-Monitor `als_*`, and `[smart_lighting]` fields above are all additive with defaults preserving pre-4.5 behaviour (`als.mode = "off"`, per-Monitor `als_enabled = false`, `smart_lighting.enabled = false` with no targets), so a v0.8.0 `config.toml` loads untouched. The `AmbientLight` Override Source tier sits below IdleDim and above Scheduled; smart lighting tracks the resolved Master target and sends nothing while disabled.

## 2. State Machine & Override Priority Stack

At each evaluation tick, each monitor's `TargetDisplayState` is resolved strictly top-down by `StateMachine::resolve_monitor` in `crates/lumos-core/src/state.rs`; the first matching tier wins and is recorded as the monitor's `OverrideSource`. The order below mirrors the `StateMachine` priority doc there (highest first), and tier names are the `OverrideSource` variants (the enum's declaration order is label/serialization order, not priority order):

1. **MonitorDisabled (`disabled`):** Monitor config `backend_override = "disabled"` -> neutral target, immediate `0 ms`. Highest tier; the coordinator leaves the monitor alone. Neutral means `6500K`, `[1.0, 1.0, 1.0]`, `1.0` software brightness, no hardware target (`hw_brightness = None`, so hardware is untouched), with the monitor's saved Hardware RGB Gain preserved.
2. **SystemExit — System Exit / Shutdown Override (`system_exit`):** Daemon exiting -> neutral, immediate `0 ms` (hardware untouched; see Rule 6 teardown in `AGENTS.md`).
3. **Excluded (`excluded`):** Monitor config `excluded = true` (#76). Just below SystemExit — immune to schedule, Master, App Rules, profiles, timed activation, and even global Pause. With a frozen snapshot in place the snapshot wins (captured from the first resolved target after exclusion enables, dropped when exclusion is turned off so re-enabling re-captures; never persisted). Before any snapshot exists — and with no per-monitor manual set — resolution falls through the normal chain below and whatever it resolves is captured as the snapshot (relabelled `Excluded`), so a first-tick IdleDim/AmbientLight/Scheduled/etc. target can become the frozen snapshot. Sole exception: an explicit per-monitor manual set re-resolves through the per-monitor target computation (the `MonitorIndependent` computation below), updates the frozen snapshot, and reports `MonitorIndependent` for that tick so the coordinator applies it via the guarded interactive path. The coordinator otherwise leaves excluded monitors alone (`0 ms`).
4. **ManualPause — Manual Pause Override (`manual_pause`):** Global user pause (`Minutes(n)`, `Indefinite`, or `UntilSunrise`) non-expired -> neutral (`6500K`, `1.0` software brightness), over `transition_on_pause_ms`. See the dim-on-pause note below.
5. **MonitorPause — Per-Monitor Pause (`monitor_pause`, #75):** Per-monitor pause entry for this monitor, expiring independently of the global pause -> neutral, over `transition_on_pause_ms` (same dim-on-pause dip as tier 4 via its own `entered_at`). Below global ManualPause, above every automatic and Sync-with-Master tier.
6. **RemoteSessionPause — Remote Session Pause (`remote_session_pause`, #77):** `general.disable_in_rdp` enabled and the injected presence fact reports an active Remote Desktop session -> neutral, over `transition_on_pause_ms`. The session fact is polled by the daemon coordinator on its reconcile cadence (not via the WTS session-change plumbing); this mirrors the ManualPause neutral target exactly, with no dim-on-pause dip.
7. **Foreground App Rule / Fullscreen Override — AppRule / FullscreenPause (`app_rule:…` / `app_pause:…` / `fullscreen_pause:…`):** Skipped entirely for `skip_auto_apply` monitors. Active if the foreground process matches `app_rules`: a `Pause` rule -> neutral with the dim-on-pause dip (transition `transition_on_pause_ms`); a `Profile` rule -> that Preset Profile's target (unknown profile names fall through). Otherwise, fullscreen detection pauses when `pause_on_fullscreen` is on, the foreground is fullscreen, and the process is outside `fullscreen_ignore_list` -> neutral with the dip. App Rule profiles and the manual/timed profile tiers layer Calibration Offsets the same way (tier 15), except `kelvin_offset` is skipped when the profile's `tint_rgb` replaces the Kelvin-derived color; the Pause/Fullscreen forms here return the plain neutral-plus-saved-gain target (no offsets/tint).
8. **MonitorIndependent — Monitor Independent (`monitor_independent`):** Explicit per-monitor manual override, when `sync_with_master = false`, or — for synced monitors — when no Master override, active profile, or timed profile is active (a synced per-monitor set is masked while any of those Master tiers are active). Resolved through the per-monitor target computation (Calibration Offsets, `custom_tint`, effective RGB Gain, hardware fallback), transition `250 ms`. This is also the computation and source reported by the Excluded exception tick in tier 3.
9. **TimedProfile — Timed Profile (`timed_profile:…`, #58):** Runtime-only timed profile activation, at the manual-profile tier, until its injected-now expiry (then resolution falls back to whatever tier would otherwise win). Skipped for `skip_auto_apply` monitors; unknown (deleted) names fall through. Transition `400 ms`.
10. **ManualProfile — Manual Profile (`profile:…`):** Master `active_profile` selected -> that Preset Profile's target (persists until cleared / `return_to_auto`). Skipped for `skip_auto_apply` monitors. Transition `400 ms`.
11. **ManualInteractive — Manual Interactive (`manual_override`):** Master interactive override (slider values), applied only to monitors with `sync_with_master = true` (the config-less / synced picture; `sync_with_master = false` monitors only reach tier 8 when they carry their own per-monitor set, and otherwise fall through to tiers 12–15). Unspecified fields fall back to the schedule baseline. Transition `150 ms`.
12. **SkipAutoApply sink (`skip_auto_apply`, #49):** Monitor config `skip_auto_apply = true`, reached only when no tier above won. Placeholder neutral target (`0 ms`) whose source tells the coordinator to leave the monitor entirely alone: no automatic schedule/profile target, and IdleDim/AmbientLight/Scheduled below never run. Pause tiers (4–6) still resolve above this sink, AppRule/Fullscreen (tier 7) and the timed/manual profile tiers (9–10) are skipped for these monitors, and explicit per-monitor/master manual sets still apply via tiers 8/11.
13. **IdleDim (`idle_dim`, #77):** `automation.idle_dim_enabled` on, idle duration (injected presence fact; `None`/unknown idle never dims) at or past `idle_dim_timeout_minutes`, foreground not fullscreen, and no media playing (production v1 passes `media_playing = false` — fullscreen-only detection). Software-brightness only: the scheduled target (Kelvin, offsets, tint, gain, warmth coupling) with software brightness replaced by the absolute `idle_dim_software_percent` (clamped `10%..=100%`, never shifted by `brightness_offset`) and `hw_brightness = None`, so entering/leaving this tier never writes hardware. Unreachable for SkipAutoApply monitors (tier 12 returns first) and for Excluded monitors once a snapshot exists (tier 3); before first snapshot capture an excluded monitor falls through and can capture an IdleDim target (tier 3). Transition `0 ms`.
14. **AmbientLight (`ambient_light`, #85):** Participates only when `[als].mode = "auto"`, the monitor opted in (`als_enabled = true`), and the injected sensor fact is fresh (smoothed lux finite and positive, age within `[als].stale_secs`); otherwise resolution falls through to Scheduled unchanged. The ALS-mapped percent (log10-lux interpolation between the monitor's `als_dark_lux`/`als_bright_lux` endpoints, clamped to `als_min/max_brightness_percent`) replaces the scheduled Hardware Brightness target, composed through Calibration Offsets → range/curve → backend normalization like the scheduled percent, with warmth coupling reading the ALS-final hardware target. When hardware brightness is unmanaged (`schedule.schedule_hardware_brightness = false`), the percent instead substitutes as Software Brightness (with `brightness_offset`, 10% floor); Block-DDC folds it onto the software path the same way as every other tier. Lux moves brightness only — never colour (scheduled Kelvin is retained). Below the SkipAutoApply sink, which never reaches it; for Excluded monitors it is reachable only on the first resolution before snapshot capture (tier 3). Transition `0 ms`.
15. **Scheduled Curve Baseline (`scheduled`):** Continuous cosine-eased evaluation from `schedule.rs` + per-monitor calibration offsets (`kelvin_offset`, `brightness_offset` applied to both Software Brightness — percentage points clamped to `10%..=100%` — and Hardware Brightness when present, `custom_tint`, or independent override when `sync_with_master = false`). The same offsets also layer onto Preset Profile tiers (App Rule profile and manual profile), except `kelvin_offset` is skipped when the profile's `tint_rgb` replaces the Kelvin-derived color.

Dim-on-pause dip (#74): tiers 4, 5, and the Pause/Fullscreen forms of tier 7 share `pause_target_with_dip` — when `general.dim_on_pause` is on, inside the first `1500 ms` after the pause was entered the software-brightness target dips to `0.30` before releasing to neutral (hardware stays unmanaged and saved RGB Gain is preserved either way). For App Rule/fullscreen pauses the dip stamps only on an observed transition into the pause source; a daemon that boots into a fullscreen/pause foreground does not dip. Tiers 1, 2, and 6 return the plain neutral target (no dip).

### Smart-Lighting Master Tracking (not a display tier)

Smart lighting (`crates/lumos-core/src/smart_lighting.rs`, #88) does not add an `OverrideSource` tier. `SmartLightingPolicy` instead tracks the resolved Master target: it resolves the synthetic config-less master monitor (`MASTER_MONITOR_ID = "__lumos_master__"`, `sync_with_master` defaults, zero Calibration Offsets) through the same state machine above — the exact Master picture synced monitors render (global Pause, Remote Session Pause, App Rules, profiles, and interactive overrides included) — either directly (`tick`) or, in the daemon, from the coordinator's once-per-reconcile resolution handed in via `tick_with_master` (#89) with the schedule `SolarPhase`. The desired smart-light state is the Master Kelvin plus `effective_brightness_percent(master)` (managed hardware percent when present, else software percent × 100), with per-light dusk-to-dawn entries gated on night-side phases (static counts as on). `evaluate_send` then applies the gates in order: global/per-target/per-light enable suppresses unconditionally (so nothing is sent while `[smart_lighting].enabled` is false); an active per-light manual-change back-off suppresses only the backed-off lights; sync-now bypasses the interval and material gates (and clears back-off) but never the enable gates; otherwise a send is material on an on/off flip, `|Δkelvin| >= 100K`, or `|Δbrightness| >= 2%`, at most once per effective send interval.

### Smooth Interpolation & DDC/CI Guard

- GDI LUT transitions interpolate via half-cosine easing over `transition_on_pause_ms` at 30 Hz and stop completely once `current` matches `target` within epsilon `0.001`.
- DDC/CI writes NEVER tick at animation frequency: scheduled writes require `delta >= eeprom_min_delta_percent` and `elapsed >= eeprom_min_interval_secs`; interactive drags debounce `>= 250 ms` or require `commit_hardware: true`.

## 3. Color Science (`1000K..=10000K`)

- `1667K <= T <= 4000K` and `4000K < T <= 25000K`: Kim et al. (2002) CIE 1931 Planckian locus `(x, y)` polynomials converted from CIE `XYZ` to linear sRGB, white-point calibrated to `6500K` so `kelvin_to_rgb(6500.0) == [1.0, 1.0, 1.0]`, and sRGB gamma-companded for display-domain 16-bit LUT application.
- `1000K <= T < 1667K`: Smooth red-shift taper preserving monotonic warmth down to candlelight/darkroom levels.
- **16-bit LUT (`[u16; 256]` per channel):**
  `val_c[i] = clamp(round((i / 255.0) * mul_c * sw_brightness * 65535.0), 0, 65535)` with monotonic non-decreasing enforcement and Windows GDI readability floor (`>= 0.502` effective channel scale unless `GdiIcmGammaRange = 256` is unlocked).

## 4. Solar Ephemeris Math

- Offline NOAA Solar Calculation (Jean Meeus simplified equations) with iterative refinement (< 1 s convergence).
- Standard sunrise/sunset zenith `90.833°` (elevation `-0.833°` with atmospheric refraction); civil twilight zenith `96.0°`.
- Handles polar day, polar night, exact poles (`±90°`), and UTC/local date boundary crossings cleanly.

## 5. Display Backend Trait

Defined in `crates/lumos-display/src/lib.rs`:
- `enumerate_monitors(&self) -> Result<Vec<MonitorInfo>, DisplayError>`
- `apply_color(&self, monitor: &MonitorInfo, cmd: &DisplayCommand) -> Result<(), DisplayError>`
- `read_hardware_brightness(&self, monitor: &MonitorInfo) -> Result<u8, DisplayError>`
- `set_hardware_brightness(&self, monitor: &MonitorInfo, percent: u8) -> Result<(), DisplayError>`
- `reset_all(&self) -> Result<(), DisplayError>`
- `read_gamma_ramp(&self, monitor: &MonitorInfo) -> Result<GammaRamp, DisplayError>`
- `last_applied_gamma_ramp(&self, monitor: &MonitorInfo) -> Option<GammaRamp>`
- `set_hardware_brightness_with_policy(&self, monitor: &MonitorInfo, percent: u8, now: DateTime<Utc>, is_interactive_commit: bool, config_override: Option<&DdcciConfig>) -> Result<HardwareWriteStatus, DisplayError>`
- `update_ddcci_config(&self, config: DdcciConfig)`
- `is_extended_gamma_unlocked(&self) -> bool`
- `are_hdr_profiles_installed(&self) -> bool`
- `refresh_hdr_profiles_installed(&self) -> bool`
- `is_mhc2_profile_installed(&self, profile_name: &str) -> bool`
- `apply_mhc2_profile(&self, monitor: &MonitorInfo, profile_name: &str) -> Result<(), DisplayError>`
- `restore_mhc2_profile(&self, monitor: &MonitorInfo) -> Result<(), DisplayError>`

## 6. Named Pipe IPC (`\\.\pipe\lumos-ipc-v1`)

Newline-delimited JSON-RPC 2.0 requests:
- `get_status`
- `get_config`
- `set_override { monitor_id, kelvin, sw_brightness, hw_brightness, commit_hardware }`
- `set_pause { mode: "none" | "indefinite" | "until_sunrise" | { "minutes": u32 } }`
- `apply_profile { name }`
- `return_to_auto`
- `update_config { patch }`
- `subscribe_events` (`StateChanged`, `TopologyChanged`, `HdrModeChanged`)
- `shutdown`
