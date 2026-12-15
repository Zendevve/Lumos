# Lumos

A Windows display comfort and hardware control utility unifying circadian color temperature scheduling, per-monitor color and brightness calibration, and EEPROM-safe panel backlight control.

## Language

### Displays & Topology

**Monitor**:
An active physical display output with a persistent Monitor ID and hardware capabilities (Gamma Ramp, Hardware Brightness, and HDR state).
_Avoid_: Screen, output, display device

**Monitor ID**:
A stable hardware identifier derived from a monitor's EDID metadata or device path that anchors per-monitor settings across reboots and hotplugs.
_Avoid_: Device name, HMONITOR, connector ID

**Master**:
The shared circadian and interactive target state applied uniformly to all synced monitors before per-monitor calibration offsets.
_Avoid_: Global target, primary state, link-all state

**Sync with Master**:
The per-monitor setting indicating whether a monitor tracks the shared Master target or holds independent overrides.
_Avoid_: Linked, mirrored, global sync

**Calibration Offset**:
A signed per-monitor color temperature or brightness delta layered on top of the Master baseline to match mismatched panels.
_Avoid_: Trim, bias, correction

### Color & Brightness

**Color Temperature**:
Correlated color temperature along the Planckian locus expressed in Kelvin (`1000K–10000K`, neutral `6500K`).
_Avoid_: Warmth, blue-light filter, color shift

**Custom Tint**:
An explicit per-channel RGB gain multiplier (`0.0–1.0`). A Monitor's Custom Tint _multiplies_ the resolved color (Master/scheduled or Preset Profile output). Distinctly, a Preset Profile's optional `tint_rgb` _replaces_ its Kelvin-derived color multiplier before the Monitor's Custom Tint multiplies on top of it.
_Avoid_: Color filter, hue, ICC tint

**Hardware RGB Gain**:
Per-channel R/G/B gain applied inside a **Monitor**'s own scaler via DDC/CI VCP `0x16/0x18/0x1A`. Distinct from **Custom Tint**, whose multiplier is applied in software: **Hardware RGB Gain** changes channel gains in panel hardware.
_Avoid_: Hardware tint, VCP gain, RGB trim

**Software Brightness**:
Framebuffer luminance scaling (`10%–100%`) baked into the **Gamma Ramp** or **MHC2 Profile** without altering physical panel backlight power.
_Avoid_: Gamma dimming, digital brightness, contrast dimming

**Hardware Brightness**:
Physical panel backlight luminance (`0%–100%`) controlled on the display hardware itself via DDC/CI or laptop backlight interfaces.
_Avoid_: Backlight level, physical brightness, monitor dimming

**Gamma Ramp**:
A 256-entry 16-bit per-channel lookup table (`R/G/B`) applied to an SDR display output.
_Avoid_: LUT profile, color table, ICC ramp

**Extended Gamma Range**:
Windows' unlocked 256-step gamma mode permitting effective channel scales below the standard Windows readability floor (`0.502`).
_Avoid_: Uncapped gamma, full gamma, deep warm unlock

**Auto Color Management (ACM)**:
Windows 11 OS-managed color mode for SDR **Monitor**s that routes desktop color management through the system compositor and bypasses legacy **Gamma Ramp**s alongside HDR.
_Avoid_: OS color filter, wide gamut mode

**Color Backend**:
The active color transformation mechanism selected per **Monitor** (`Auto`, GDI **Gamma Ramp**, **MHC2 Profile**, or Disabled).
_Avoid_: Output driver, render mode, overlay backend

**MHC2 Profile**:
A Windows ICC color profile carrying hardware matrix and 1D lookup calibration data used to adjust **Color Temperature**, **Custom Tint**, and **Software Brightness** on **Monitor**s running in HDR or **Auto Color Management (ACM)** mode.
_Avoid_: DirectComposition tint, HDR shader, ICC LUT

### Scheduling & Overrides

**Schedule Mode**:
The baseline circadian policy (`Solar`, `Manual`, or `Static`) governing target Color Temperature and brightness across the day.
_Avoid_: Curve type, timer mode

**Solar Phase**:
The current segment of the circadian cycle—Day, Sunset Transition, Night, Sunrise Transition, Polar Day, Polar Night, or Static—determined by the active Schedule Mode.
_Avoid_: Time of day, sun state

**Override Source**:
The winning priority tier in the deterministic override stack currently governing a monitor's target state.
_Avoid_: Active mode, state source

**Pause**:
A suspension of color shifting and software dimming that holds displays at neutral `6500K` / `100%` without modifying saved schedule settings. Shipped modes: for a set number of minutes (`Minutes(n)`), indefinitely (`Indefinite`), or until the next sunrise (`UntilSunrise`); `None` clears the Pause.
_Avoid_: Disable, snooze, bypass

**Preset Profile**:
A named bundle of Color Temperature, Software Brightness, optional Hardware Brightness, and optional Custom Tint.
_Avoid_: Theme, scene, color preset

**App Rule**:
A rule matching a foreground application executable name to either pause color shifting or activate a Preset Profile while focused.
_Avoid_: Whitelist, blacklist, exclusion

**Return to Auto**:
The action clearing active user Pauses, Preset Profiles, and manual overrides so monitors resume the scheduled baseline or foreground App Rules.
_Avoid_: Reset, unpause, clear state

**Ambient-Light Reading**:
The latest raw and smoothed illuminance (lux) fact published by the ambient light sensor, injected into the state machine as a plain timestamped value; non-finite or non-positive readings are absent facts, and readings older than the configured stale timeout expire back to the Scheduled baseline.
_Avoid_: Brightness sensor, ALS frame, light poll

**AmbientLight**:
The Override Source tier below IdleDim and above Scheduled that drives a Monitor's Hardware Brightness from the smoothed Ambient-Light Reading mapped through the Monitor's lux endpoints (dark/bright lux, min/max brightness percent); lux moves brightness only, never Color Temperature.
_Avoid_: Auto-brightness mode, lux override, adaptive brightness

**Smart-Light Target**:
An opt-in, local-network-only destination — a Philips Hue Bridge light, a WLED device, or a generic LAN webhook endpoint — to which the daemon sends the resolved Master picture (on/off, Color Temperature, Hardware Brightness percent) when smart lighting is enabled. While smart lighting is disabled, targets receive nothing: no sockets, no discovery, no polls.
_Avoid_: Smart device, cloud light, LAN API device

**Back-off**:
The per-light (Hue) or per-device (WLED) suppression of smart-light sends after readback diverges from the last state Lumos sent — a manual change made outside Lumos. Sends to a backed-off light or device stay suppressed until the configured back-off (default 30 minutes) expires; an explicit sync-now clears it. Webhook targets are fire-only and never back off.
_Avoid_: Cooldown, throttle, pause-light

### Hardware Protection & Hygiene

**EEPROM Guard**:
The write-gating policy for Hardware Brightness writes—protecting monitor non-volatile memory (especially external DDC/CI EEPROM) from wear—by debouncing interactive drags and enforcing minimum delta and cooldown thresholds on scheduled updates.
_Avoid_: Rate limiter, throttle, DDC cache

**Gamma Watchdog**:
The periodic verification pass that detects external overwrites of an SDR monitor's Gamma Ramp and restores the active Lumos ramp.
_Avoid_: Gamma poll, LUT healer, drift checker

### User Interface & Controls

**Flyout**:
The compact system tray popover used for quick status inspection, **Override Source** toggles, and **Preset Profile** selection.
_Avoid_: Popup, quick menu, tray widget

**Dashboard**:
The persistent desktop window hosting schedule visualization, per-**Monitor** **Calibration Offset**s, **Preset Profile** and **App Rule** management, and **Hotkey Binding** configuration.
_Avoid_: Main window, settings drawer, full panel

**OSD Toast**:
A transient on-screen text display announcing the result of a **Hotkey Binding** action, shown without interaction and dismissed automatically.
_Avoid_: Toast notification, HUD, popup

**Slider Overlay**:
The opt-in alternative presentation of the **OSD Toast** host for brightness **Hotkey Binding** actions: a bar plus percent shown in the same transient window and dismissed automatically. Temperature, Pause, and Preset Profile outcomes keep the text **OSD Toast** in both styles.
_Avoid_: HUD, slider toast, brightness popup

**Hotkey Binding**:
A configurable global keyboard shortcut mapping a modifier-plus-key combination to a Lumos control action.
_Avoid_: Keybind, macro, keyboard hook

**Reduced Motion**:
The user's Windows client-area animation preference, honored by collapsing Lumos interface motion to instant or opacity-only. Lumos has no setting of its own for it.
_Avoid_: Animation toggle, motion setting

## Competitive Parity

**Parity Bar**:
The per-dimension thresholds — footprint, feature and hardware breadth, automation coverage, UX feel, and privacy — a feature or release must meet for Lumos to claim parity-or-better against the inventoried competitors (f.lux, LightBulb, ScreenTemperature, Monitorian, Twinkle Tray, Dimmer).
_Avoid_: Superiority threshold, feature checklist

**Clean-room Implementation**:
Reimplementing a competitor feature solely from its behaviour inventory and documentation, without consulting its source, as required for GPL and proprietary competitors under ADR-0009.
_Avoid_: Independent invention, inspired-by copy
