# UI map (lumos-ui)

Where things live in `crates/lumos-ui/src` when you need to find a UI surface
fast. Symbols, not line numbers - the files are 2k-6k lines and grow.

## Windows and top-level views

- `lib.rs` - the Flyout (tray popover): header, monitor switcher, sliders,
  presets, footer, and the settings drawer host. Also `run_ui_with_target`
  and `UiLaunchTarget` wiring.
- `dashboard.rs` - the Dashboard window (880x580 logical). Tab enum
  `DashboardTab` (`Schedule`, `Displays`, `ProfilesAndApps`,
  `HotkeysAndSystem`), dispatch in `impl Render`, plus `render_header`,
  `render_sidebar` (status pill, solar phase, countdown), `render_schedule_tab`,
  `render_hotkeys_tab`, and `render_schedule_curve_canvas` (24h curve).

## Shared state and IPC

- `app_state.rs` - `UiSharedState`: connection/status/config snapshots,
  `settings_feedback`, dashboard window bounds memory
  (`open_or_focus_dashboard`, `apply_pending_dashboard_restore`).
- `ipc_client.rs` - bridge to the daemon named pipe: `UiCommand`,
  `UiBridgeEvent`.
- `logic.rs` - pure helpers and formatting (durations, status text, schedule
  preview strings); test-friendly, no GPUI.
- `schedule_curve.rs` - interactive curve math: sampling, drag/preview
  trackers, config patch builders.
- `theme.rs` - dark theme tokens. All colors go through `bg_*`, `text_*`,
  `border_*`, `accent_*`, `status_*`; `apply_lumos_theme` seeds
  gpui-component.

## Tab modules

- `displays_tab.rs` - `DisplaysTabState`: monitor cards, calibration.
- `profiles_tab.rs` - `ProfilesTabState` + the `ProfilesTabHost` trait the
  dashboard implements.
- `hotkeys_tab.rs` - `render_hotkeys_and_system_tab`.
- `settings.rs` - `render_settings_drawer`: schedule mode, coordinates, rules.

## Feedback surfaces (saved confirmations and errors)

- Dashboard saved confirmations - floating toast: `toast_feedback` +
  `show_toast` in `dashboard.rs` (bottom-right, auto-dismiss).
- Dashboard inline errors - `local_feedback`: rendered in
  `render_schedule_tab` and passed into the Displays render.
- Flyout settings drawer - `settings_feedback` (`app_state.rs`) into
  `SettingsViewProps::settings_feedback` into `render_settings_drawer`.
- Profiles tab - `ProfilesTabState::set_feedback`.
