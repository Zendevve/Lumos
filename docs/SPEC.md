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

At each evaluation tick, each monitor's `TargetDisplayState` is resolved strictly top-down:

1. **System Exit / Shutdown Override:** Neutral (`6500K`, `[1.0, 1.0, 1.0]`, `1.0` software brightness, hardware untouched, immediate `0 ms`).
2. **Manual Pause Override:** Active while user pause (`Minutes(n)`, `Indefinite`, or `UntilSunrise`) is non-expired -> Neutral (`6500K`, `1.0` software brightness).
3. **Foreground App Rule / Fullscreen Override:** Active if foreground process matches `app_rules` (`Pause` or `Profile`) or `pause_on_fullscreen` triggers outside `fullscreen_ignore_list`.
4. **Manual Profile / Interactive Override:** Active when a profile is selected or interactive slider values are adjusted (persists until next solar transition or `return_to_auto`).
5. **Scheduled Curve Baseline:** Continuous cosine-eased evaluation from `schedule.rs` + per-monitor calibration offsets (`kelvin_offset`, `brightness_offset` applied to both Software Brightness — percentage points clamped to `10%..=100%` — and Hardware Brightness when present, `custom_tint`, or independent override when `sync_with_master = false`). The same offsets also layer onto Preset Profile tiers (App Rule profile and manual profile), except `kelvin_offset` is skipped when the profile's `tint_rgb` replaces the Kelvin-derived color.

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
