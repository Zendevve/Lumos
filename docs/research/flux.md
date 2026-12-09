# Research: f.lux feature inventory vs Lumos (#28)

Child of wayfinder map #26. Question (issue #28): the complete user-facing
feature inventory of f.lux (https://justgetflux.com/), and how each feature
maps against shipped Lumos.

- **f.lux sources:** primary only — the official site, its Windows welcome /
  big-update / release-notes pages, the macOS quickstart, FAQ, download,
  corporate, lighting, platform (Linux/iOS/Android) pages, privacy policy,
  and both EULAs, all on `justgetflux.com`. Every row below cites one URL.
- **Lumos sources:** `docs/PRD.md` functional requirements (FR-01…FR-20) and
  `GLOSSARY.md` terms, in this worktree.
- **Classification basis (per ticket):** *shipped* = a P0/P1 FR in the PRD
  provides the equivalent user-facing behaviour; *partial* = a related FR
  exists but the f.lux nuance is absent, or the FR is P2-only (FR-18/19/20);
  *none* = no FR and no GLOSSARY term covers it. This is PRD-coverage
  classification, not a fresh runtime audit; spot checks of the tree confirm
  e.g. the `darkroom`/`movie` built-in presets (`crates/lumos-core/src/config.rs`),
  timed/indefinite Pause and App Rules (`crates/lumos-ui/src/logic.rs`), and
  the absence of any Hue/smart-lighting code (FR-19 exists only as PRD text).

## Licence / terms baseline for all rows

Unless a row says otherwise, the flag is: **proprietary personal-use EULA**
(Flux Software LLC, "limited, personal, non-sublicensable, non-transferable"
licence; no copying, redistribution, reverse engineering, or bundling;
software may auto-download updates) —
https://justgetflux.com/news/pages/eula/ . f.lux pages carry
"Copyright f.lux Software LLC 2008-2020" and the homepage marks f.lux®
trademarked and "patent pending" (https://justgetflux.com/). This file
summarises facts/behaviour only; it copies no f.lux code, text beyond short
feature names, or assets. Lumos itself is likewise proprietary under a
limited-personal-use licence (`LICENSE`, PRD §1) — parity work must be
clean-room reimplementation of behaviour, never reuse of f.lux materials.

## Feature inventory

| # | Feature | Behaviour (f.lux) | Source URL | Lumos mapping | Licence / terms flag |
|---|---------|-------------------|------------|---------------|----------------------|
| 1 | Circadian auto schedule | Display colour adapts to time of day — warm at night, sunlight-like by day — from location + wake time, changing every day of the year | https://justgetflux.com/ and https://justgetflux.com/news/pages/v4/welcome/ | **shipped** — FR-04 Solar Circadian Scheduler; GLOSSARY *Schedule Mode*, *Solar Phase* | Personal EULA — proprietary |
| 2 | Location determination | Auto-detect via OS location services, or postal code (US only), nearby city, or map coordinates; location rounded to 0.1° for privacy (≈30 s sunset accuracy) | https://justgetflux.com/news/pages/macquickstart/ and https://justgetflux.com/faq.html | **partial** — FR-04 has offline NOAA math from lat/lon + manual lat/lon, but no auto-detect, postal/city lookup, or map picker in PRD | Personal EULA; location/map services per Privacy Policy |
| 3 | Wake-time "Bedtime mode" | Extra-warm phase before sleep derived from usual wake time; removes blue light "a while before bed" so the bedtime point shifts with your schedule | https://justgetflux.com/news/pages/v4/welcome/ and https://justgetflux.com/news/pages/v4/bigupdate/ | **partial** — FR-04 gives Day/Sunset/Night phases + cosine transition (1–180 min) but has no wake-time input and no distinct Bedtime phase in GLOSSARY | Personal EULA — proprietary |
| 4 | Lighting-type presets | Setup asks what room lighting you have; named Kelvin presets: Ember 1200K, Candle 1900K, Warm Incandescent 2300K, Incandescent 2700K, Halogen 3400K, Fluorescent 4200K, Sunlight 5500K | https://justgetflux.com/ and https://justgetflux.com/faq.html | **partial** — FR-12 presets exist (Reading, Darkroom, Movie, Color-Accurate Neutral) but are purpose-based, not lighting-type-based, and use a different name set | Personal EULA — proprietary |
| 5 | Day / evening / night colour points that are remembered | One big slider (or three-slider time-of-day points on macOS: Daytime default 6500K, Sunset, Bedtime); f.lux remembers separate choices for day, early evening, and night | https://justgetflux.com/news/pages/v4/bigupdate/ and https://justgetflux.com/news/pages/macquickstart/ | **shipped** — FR-02 per-monitor Kelvin (default day 6500K, night 3400K/2700K) under FR-04 schedule (bedtime nuance is row 3) | Personal EULA — proprietary |
| 6 | Expanded colour-range unlock (Windows) | "Expand Color Range" in Lighting-at-Night menu asks for Administrator access and a reboot, unlocking temperatures far warmer than the standard 2700K floor, down to 1200K presets | https://justgetflux.com/faq.html and https://justgetflux.com/news/pages/v4/welcome/ | **shipped** — FR-11 Extended Gamma Range Unlock with one-click elevated helper (`lumos.exe --unlock-gamma`); GLOSSARY *Extended Gamma Range* | Personal EULA — proprietary |
| 7 | Transition-speed choices | Fast = 20 s fade at sunrise/sunset (macOS); unchecked = gradual 1-hour change; Windows adds "very fast" transitions for slow GPUs and a special 1-hour slow-transition option | https://justgetflux.com/news/pages/macquickstart/ , https://justgetflux.com/faq.html , https://justgetflux.com/news/pages/v4/readme/ | **partial** — FR-04 cosine transition is configurable 1–180 min, covering the gradual end but not a 20 s/"very fast" mode | Personal EULA — proprietary |
| 8 | Screen-dim hotkeys for desktops | Alt-PgUp / Alt-PgDn dim the display so desktop users can dim too (laptop users told to dim the backlight instead) | https://justgetflux.com/faq.html and https://justgetflux.com/news/pages/v4/welcome/ | **shipped** — FR-02 Software Brightness 10–100%; FR-05 Hardware Brightness; FR-09 brightness hotkeys | Personal EULA — proprietary |
| 9 | Warmer-as-backlight-dims coupling | On laptops the display warms up as the backlight dims, "like an incandescent lamp" | https://justgetflux.com/news/pages/v4/bigupdate/ | **none** — no FR couples schedule colour to backlight level; GLOSSARY has no such term | Personal EULA — proprietary |
| 10 | Movie Mode (timed) | Movie Mode lasts 2½ hours, warms the display while preserving sky colours and shadow detail; auto-expires | https://justgetflux.com/faq.html and https://justgetflux.com/news/pages/macquickstart/ | **partial** — FR-12 *Movie* Preset Profile exists (built-in preset in code), but no timed 2½-hour auto-expire or shadow-preserving curve is specified in PRD | Personal EULA — proprietary |
| 11 | Darkroom mode | Removes 100% of blue/green light and inverts colours; preserves night vision; hotkey Alt-Shift-End (Windows) | https://justgetflux.com/news/pages/macquickstart/ and https://justgetflux.com/news/pages/v4/readme/ | **partial** — FR-12 *Darkroom* preset profile exists in PRD/code, but colour inversion and the night-vision guarantee are not Lumos behaviour | Personal EULA — proprietary |
| 12 | Custom colour filters | "Color filters for eyestrain and other uses"; filters make modes show status and cancel when sliders move | https://justgetflux.com/news/pages/v4/welcome/ and https://justgetflux.com/news/pages/v4/readme/ | **shipped** — FR-12 arbitrary RGB tint via GLOSSARY *Custom Tint* (per-channel 0.0–1.0), broader than named filters | Personal EULA — proprietary |
| 13 | Grayscale mode | Grayscale "distraction-free reading" mode, toggled by Windows+End; does not remove blue light, so f.lux keeps running underneath | https://justgetflux.com/news/pages/v4/readme/ | **none** — no grayscale FR; *Custom Tint* cannot express desaturation | Personal EULA — proprietary |
| 14 | Disable for 1 hour | Disable for an hour returns the screen to normal settings (e.g. for Photoshop); quick hotkey Alt-End | https://justgetflux.com/news/pages/v4/welcome/ and https://justgetflux.com/news/pages/macquickstart/ | **shipped** — GLOSSARY *Pause* (temporary or indefinite, holds neutral 6500K/100%); FR-09 Toggle Pause hotkey | Personal EULA — proprietary |
| 15 | Disable until sunrise | "Disable until morning/sunrise" for late-night crunch; timing waits until after sunrise | https://justgetflux.com/news/pages/v4/bigupdate/ and https://justgetflux.com/news/pages/v4/readme/ | **partial** — Pause supports temporary/indefinite and *Return to Auto* clears it, but no "until sunrise" timed variant is in PRD/GLOSSARY | Personal EULA — proprietary |
| 16 | Disable by app / for current app | Disable automatically when particular apps (incl. Windows Store apps) are running, chosen from the running-app list; per-app re-enable | https://justgetflux.com/news/pages/v4/welcome/ and https://justgetflux.com/news/pages/v4/readme/ | **shipped** — FR-07/FR-13; GLOSSARY *App Rule* binds an `.exe` to Pause or a Preset Profile while focused | Personal EULA — proprietary |
| 17 | Disable for fullscreen apps/games | Disable when watching fullscreen movies/games; reduced game-framerate impact ("very fast" transitions replace the old Safe Mode) | https://justgetflux.com/news/pages/v4/bigupdate/ and https://justgetflux.com/news/pages/v4/welcome/ | **shipped** — FR-07 `SetWinEventHook` foreground/fullscreen watcher with fade-out/in; FR-15/FR-08 settings expose it | Personal EULA — proprietary |
| 18 | Per-monitor disable | Per-monitor disable for TVs/e-paper displays; multi-monitor disable uses colour profiles and disables per-monitor in some paths | https://justgetflux.com/news/pages/v4/readme/ | **partial** — FR-03 gives per-monitor independence/offsets and FR-07 pause, but per-monitor *pause/disable* (vs global Pause) is not specified | Personal EULA — proprietary |
| 19 | Per-monitor calibration | Per-monitor calibrations (noted as "slow going" because in some cases the same transform must be used everywhere); better treatment of monitors with different gamuts | https://justgetflux.com/news/pages/v4/readme/ | **shipped** — FR-02/FR-03 independent Kelvin + *Calibration Offset* per monitor (GLOSSARY), i.e. Lumos specifies beyond f.lux here | Personal EULA — proprietary |
| 20 | Settings preview | On Windows, clicking the graph once shows advanced three-slider mode and a second click previews; macOS preferences can preview settings before applying | https://justgetflux.com/news/pages/v4/readme/ and https://justgetflux.com/news/pages/macquickstart/ | **partial** — FR-15 Dashboard has an interactive 24-hour solar-curve graph, but a temporary preview-apply gesture is not in PRD | Personal EULA — proprietary |
| 21 | Hotkey set, disableable | Alt-End disable/enable, Alt-PgUp/Dn dim, Alt-Shift-PgUp/Dn nudge colour, Alt-Shift-End darkroom, Win+End grayscale; Options menu can turn the hotkeys off | https://justgetflux.com/news/pages/v4/welcome/ and https://justgetflux.com/faq.html | **shipped** — FR-09 configurable Hotkey Bindings (Toggle Pause, Warmer/Cooler, Hardware Brightness Up/Down, Quick Profile cycling) with live conflict status (FR-15); grayscale action is row 13 | Personal EULA — proprietary |
| 22 | Tray/menu-bar-only UI | Settings live in a tray/menu-bar menu left of the system clock; f.lux deliberately does not appear in dock/Alt-Tab (Windows), showing its window on reboot only until location is set | https://justgetflux.com/faq.html and https://justgetflux.com/news/pages/v4/welcome/ | **shipped** — FR-08 native tray icon + GPUI *Flyout* popover above the taskbar; ephemeral `--ui` process model (AGENTS.md process split) goes further | Personal EULA — proprietary |
| 23 | Circadian-effect model display | Live scores as you move sliders: Bright as Day / Ready to Work / Staying up Later / Winding Down / Circadian Darkness, a "% daylight" figure, and "light is making you later/earlier" — from f.lux's own model (screen size, ~5,000-person survey viewing distance) | https://justgetflux.com/news/pages/v4/readme/ | **none** — FR-15 graph shows the schedule curve and next-solar countdown, not a circadian-effect model; no GLOSSARY term | Personal EULA; model itself is f.lux-proprietary (§ "Cannot literally copy") |
| 24 | Backwards alarm clock | Reminds you how long remains until wake time, with reminders every 30 minutes when it gets very late; can be turned off in Options | https://justgetflux.com/news/pages/v4/welcome/ and https://justgetflux.com/news/pages/macquickstart/ | **none** — no wake-time/deadline-reminder FR (consequence of row 3 gap) | Personal EULA — proprietary |
| 25 | Solar Time display | Shows "Solar Time" (clock based on the sun's position) in the interface, with guidance on early-bird/night-owl places | https://justgetflux.com/news/pages/v4/readme/ | **partial** — FR-15 shows the solar curve + next-event countdown and FR-04 computes solar events offline, but a Solar-Time clock readout is not specified | Personal EULA — proprietary |
| 26 | Named schedule presets + life variants | macOS presets: Recommended colours (default), Custom, Classic f.lux (fade to 3400K at sunset), Working late (14 h bright waking light, no solar timing); options: "Sleep in on weekends", "Extra hour of sleep (ages 13-18)" starting Bedtime an hour earlier | https://justgetflux.com/news/pages/macquickstart/ | **partial** — FR-12/FR-15 Preset Profiles cover user presets, but these schedule-shaped presets and weekend/teen variants have no FR | Personal EULA — proprietary |
| 27 | System profile / monitor-data calibration reading | f.lux reads the system colour profile (VCGT headers from hardware calibrators), reads monitor properties/chromaticities for better colour accuracy ("Use display data for better color accuracy", on by default in v4), and re-reads on a ~10-minute cycle | https://justgetflux.com/faq.html and https://justgetflux.com/news/pages/v4/readme/ | **partial** — FR-01 EDID-derived IDs and FR-14 MHC2/ACM handling exist, but reading an existing system ICC profile as the calibration base is not a Lumos FR (relevant risk: f.lux FAQ notes it overrides Windows-calibrate/NVIDIA settings) | Personal EULA — proprietary |
| 28 | Software mouse cursor option | "Software mouse cursor when needed" fixes the bright-white hardware cursor on Windows | https://justgetflux.com/faq.html | **none** — no cursor FR in PRD | Personal EULA — proprietary; Windows platform behaviour |
| 29 | Dim on disable | "Dim on disable": gentle fade when disabling so checking colours hurts less | https://justgetflux.com/news/pages/macquickstart/ | **none** — Pause (GLOSSARY) specifies the neutral hold but no dim-on-disable fade option (FR-07 fades are for app/fullscreen switches) | Personal EULA — proprietary |
| 30 | Fullscreen vignette mode | Experimental full-screen vignette showing ~60% less light while staying readable | https://justgetflux.com/news/pages/v4/readme/ | **none** — no overlay/vignette FR | Personal EULA — proprietary |
| 31 | OS dark theme at sunset | "Use Dark mode at sunset" turns Windows Dark Mode on at night/off by day (macOS: dark theme at sunset, tied to f.lux disable state) | https://justgetflux.com/news/pages/v4/readme/ and https://justgetflux.com/news/pages/macquickstart/ | **none** — no OS-theme-switching FR | Personal EULA — proprietary |
| 32 | DST smoothing | DST smoothing "cues to make the time change easier" | https://justgetflux.com/news/pages/v4/readme/ | **none** — FR-04 accepts injected timestamps and computes solar events, but no DST-transition smoothing is specified | Personal EULA — proprietary |
| 33 | Philips Hue smart lighting | f.lux pairs with a Hue Bridge (button press) and runs Hue lights to match screen settings: per-light exclusion ("Hue lights to use"), dusk-to-dawn outdoor lights, brightness recalibration, 30-minute back-off after manual Hue changes | https://justgetflux.com/lighting/ and https://justgetflux.com/news/pages/v4/readme/ | **partial** — FR-19 (P2) names Hue/WLED/Home Assistant plugins; PRD-only, no implementation found in tree | Personal EULA + Philips Hue platform/account terms |
| 34 | LAN API for other lights | LAN API "telling other devices when f.lux changes"; early LIFX and Yeelight (Xiaomi) support via LAN; updates for programmable lights | https://justgetflux.com/news/pages/v4/welcome/ and https://justgetflux.com/news/pages/v4/readme/ | **partial** — FR-19 P2 generic smart-lighting plugins could host this, but a LAN broadcast API is not specified | Personal EULA + each light vendor's LAN terms |
| 35 | Settings sync to f.lux servers | Some versions sync settings with f.lux's networked servers: subscribed networked lighting schedules, same schedule across devices, control of third-party lighting; servers may transmit/record/change settings until disconnected | https://justgetflux.com/privacy/ | **none** — PRD persona assumes "zero telemetry or cloud accounts" (§3) and no FR defines sync; deliberate non-feature | Privacy Policy — account/server-bound (§ "Cannot literally copy") |
| 36 | Auto-update checks, update notifiers, usage telemetry | Automatic update feature does daily checks and sends computer-configuration/version/feature-usage information; update notifiers via system notifier or browser; updates can be skipped/opted out | https://justgetflux.com/privacy/ and https://justgetflux.com/news/pages/eula/ | **none** — FR-20 (P2) covers distribution channels (WinGet/Scoop/portable/MSIX) but no in-app auto-updater or telemetry FR; conflicts with the zero-telemetry persona | Privacy Policy + Personal EULA auto-update clause |
| 37 | Remote Desktop auto-disable | Remote Desktop automatically disables f.lux (remote side), with faster disable timing in later builds | https://justgetflux.com/news/pages/v4/readme/ | **none** — no RDP-session FR in PRD | Personal EULA — proprietary |
| 38 | DisplayLink / USB-display support | DisplayLink USB monitors work in many more cases (incl. registry gamma-ramp devices); workarounds for Fresco Logic and other USB adapters | https://justgetflux.com/news/pages/v4/welcome/ and https://justgetflux.com/news/pages/v4/readme/ | **partial** — FR-01/FR-02 generic multi-monitor discovery + gamma applies to any enumerated output, but DisplayLink-specific handling is not called out | Personal EULA — proprietary |
| 39 | Windows platform | Free download for Windows, for personal use; settings via tray; the flagship v4 build | https://justgetflux.com/ | **shipped** — Lumos is Windows-first by design (PRD §1, AGENTS.md process split) | Personal EULA — proprietary |
| 40 | macOS platform | Free Flux.app (zip download) with its own preferences window, Day/Sunset/Bedtime points, and macOS-specific options | https://justgetflux.com/ and https://justgetflux.com/dlmac.html | **none** — no macOS FR; Windows-first scope | Personal EULA (download page links EULA) |
| 41 | Linux platform | xflux command-line daemon for X11 (32/64-bit, multi-monitor) maintained by f.lux; GUI is a separate community project (xflux-gui, PPA) begun by a volunteer | https://justgetflux.com/linux.html | **none** — no Linux FR | Personal EULA for daemon; GUI under its own (third-party) terms |
| 42 | iOS (jailbroken only) | Available only for jailbroken iOS via Cydia; needs private APIs Apple does not allow; not in the App Store | https://justgetflux.com/ios.html | **none** — no mobile FR; also technically unavailable to any sandboxed app | Apple/Cydia third-party terms; jailbreak risk disclaimers on page |
| 43 | Android (rooted only) | Root-only preview build on the Play Store (worked on most Android 5.x/6.x, some KitKat); requires a rooted phone | https://justgetflux.com/android/ | **none** — no mobile FR | Google Play + root-device terms |
| 44 | Corporate Edition / site licence | Paid Windows-only edition ($24 first 10 devices, $12 additional; 1 year of updates): automated installs to Program Files, per-machine activation, auto-updates disabled (email notices instead), website interactions and home automation disabled, separate Corporate EULA; required when a company recommends f.lux, wants IT control of updates/defaults, or is regulated | https://justgetflux.com/corp/ and https://justgetflux.com/faq.html | **none** — Lumos licence is personal/non-commercial only (`LICENSE`); no enterprise edition FR (distribution FR-20 is P2 and consumer-channel only) | Corporate EULA — paid, per-device activation (https://justgetflux.com/corp-eula/) |

**Counts: 12 shipped / 15 partial / 17 none (44 features).**

## Explicit non-features and adjacent notes (not counted above)

- **f.lux does not use ambient light:** the FAQ states f.lux does not adjust
  colours from the ambient-light sensor (the sensor dims brightness; f.lux
  warms by time of day and chosen lighting) — https://justgetflux.com/faq.html .
  Lumos FR-18 (P2) would *add* ALS integration f.lux deliberately lacks.
- **Manual schedule:** Lumos FR-04 Manual Schedule (`manual_sunrise`/
  `manual_sunset`) and Static mode have no direct f.lux row above; f.lux's
  analogue is wake-time + per-point sliders (rows 3/5). Lumos is not behind here.
- **What Lumos has that f.lux (per these sources) does not spec:** EEPROM-safe
  DDC/CI hardware brightness with debounce/Δ/cooldown floors (FR-05/FR-06,
  GLOSSARY *EEPROM Guard*), WMI laptop backlight, HDR/ACM MHC2 backend
  (FR-14), gamma watchdog + guaranteed neutral restore on exit (FR-10),
  Named-Pipe JSON-RPC CLI parity (FR-16), and configurable hotkey binder
  with conflict display (FR-09/FR-15). f.lux's desktop dimming (row 8) is
  described only as hotkey dimming, with no EEPROM protection policy stated.

## Proprietary / account-bound elements parity cannot literally copy

1. **The software and its materials.** f.lux is closed, proprietary,
   object-code-only under the personal EULA (and a separate paid Corporate
   EULA): no copying, redistribution, reverse engineering, modification, or
   bundling; "f.lux®" is a trademark and the homepage says "patent pending"
   (https://justgetflux.com/ , https://justgetflux.com/news/pages/eula/ ,
   https://justgetflux.com/corp-eula/). Parity can reimplement *behaviour*
   (facts/ideas) clean-room; it cannot reuse code, binaries, assets, brand,
   or licence text. No clearance opinion is offered here.
2. **The circadian model/scores (row 23).** The "% daylight" and
   later/earlier predictions come from f.lux's own model built on its
   5,000-person survey and viewing-distance approximation — the numbers and
   model are f.lux's, even if circadian science itself is public (the site
   links the public literature at https://justgetflux.com/research.html).
3. **Server sync and update/telemetry infrastructure (rows 35–36).** Networked
   schedules live on f.lux servers behind its accounts; the daily update
   check and configuration/usage collection are described in its Privacy
   Policy. Lumos's zero-cloud stance means parity here would be a new
   product decision, not a copy.
4. **Corporate activation/checkout (row 44).** Per-machine activation,
   billing-email checkout, a named technical contact, and emailed update
   notices are Flux Software LLC's commercial system under the Corporate
   EULA — tied to its payment/licence servers and order lookup by email
   (https://justgetflux.com/corp/).
5. **Third-party ecosystems.** Hue Bridge pairing/discovery needs the user's
   Hue bridge and account (https://justgetflux.com/lighting/); LIFX/Yeelight
   LAN control needs those vendors' devices/protocols (row 34); historical
   location maps used Google Maps, later replaced by NASA "Black Marble"
   imagery (release notes) — imagery/terms cannot be lifted either way.
6. **Platform-gated builds (rows 42–43).** iOS f.lux exists only via jailbreak
   + private APIs + Cydia; Android only on rooted devices. These are bound
   to Apple/Google platform terms and device modification, not portable
   features — and outside Lumos's Windows-first scope regardless.
7. **Community/account surface.** Support runs through a NodeBB forum with
   user accounts (Privacy Policy notes the third-party forum software);
   donations via PayPal. Account system itself is not a user-facing Lumos
   feature to copy.

## Bottom line for #26

f.lux's core loop — solar schedule, remembered day/night colours, timed and
app/fullscreen disable, tray UI, hotkeys, extended-range unlock — is already
covered by Lumos P0/P1 FRs (12 shipped rows). The long tail is where f.lux
differs: wake-time/bedtime shaping, timed Movie/Darkroom semantics, preview
gestures, and schedule presets are partial (15); the remaining 17 are either
absent Lumos features (grayscale, backwards alarm, circadian scoring, OS
dark-theme switching, RDP disable), ecosystem/platform editions Lumos does
not target (Hue/LAN at P2, macOS/Linux/mobile, Corporate), or cloud-bound
behaviour Lumos's positioning rejects (sync, auto-update telemetry).
