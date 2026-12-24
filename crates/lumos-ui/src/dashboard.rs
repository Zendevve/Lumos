//! Persistent resizable `880x580` Lumos Dashboard window with live status header,
//! 4-tab sidebar navigation, and interactive 24-hour circadian Schedule tab.

use std::time::{Duration, Instant};

use chrono::{Duration as ChronoDuration, Utc};
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{
    Disableable as _, Icon, IconName, Sizable, Size, StyledExt as _, TitleBar,
};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    Animation, AnimationExt, AnyWindowHandle, App, AppContext, BorderStyle, Bounds, ClipboardItem,
    Context, Corners, DispatchPhase, Edges, Entity, FocusHandle, Focusable, Hsla,
    InteractiveElement as _, IntoElement, KeyDownEvent, Keystroke, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ParentElement, PathBuilder, Pixels, Point, Render, SharedString,
    Styled, Subscription, TextRun, WeakEntity, Window, WindowBounds, canvas, div, ease_out_quint,
    fill, font, point, px, quad, size,
};
use lumos_core::config::{
    AlsMode, DashboardWindowBounds, HotkeysConfig, LumosConfig, OsdStyle, ScheduleMode,
};
use lumos_core::config_intent::{
    SchedulePreset, build_als_config_patch, build_couple_warmth_to_backlight_patch,
    build_schedule_preset_patch,
};
use lumos_core::config_intent::{
    build_hue_light_selection_patch, build_smart_light_options_patch,
    build_smart_lighting_enabled_patch, build_smart_target_enabled_patch, build_smart_target_patch,
    build_smart_target_remove_patch,
};
use lumos_core::coordinates::build_map_search_url;
use lumos_core::ipc::{
    AlsStatus, DaemonStatus, ListHueLightsParams, PairHueBridgeParams, PauseMode,
    RemoveHueBridgeParams, UpdateConfigParams,
};
use lumos_core::schedule::SolarPhase;
use lumos_core::smart_lighting::{
    SmartLightConfig, SmartRecalibration, SmartTargetConfig, WebhookTargetConfig, WledTargetConfig,
};
use lumos_core::state::OverrideSource;
use lumos_display::mhc2::CustomMhc2Key;
use lumos_display::registry::GammaRangeStatus;

use crate::app_state::{CustomMhc2InstallTarget, UacReactivateTarget, UiSharedState};
use crate::displays_tab::DisplaysTabState;
use crate::hotkeys_tab::{
    HotkeySlot, HotkeysTabCallbacks, HotkeysTabKeyResult, HotkeysTabProps, HotkeysTabState,
    RESET_ALL_CONFIRM_TIMEOUT, ResetAllClickOutcome, build_ddcci_eeprom_delta_patch,
    build_ddcci_eeprom_interval_patch, build_ddcci_enabled_patch,
    build_gamma_watchdog_interval_patch, build_reset_all_patch, build_restore_gamma_on_exit_patch,
    render_hotkeys_and_system_tab,
};
use crate::ipc_client::{ConnectionState, UiCommand};
use crate::logic::{
    StatusTone, active_profile_name, build_autostart_patch, build_coordinates_patch,
    build_manual_times_patch, build_pause_on_fullscreen_patch, build_schedule_mode_patch,
    dashboard_tab_crossfade_duration, dashboard_window_fade_in_duration, format_solar_countdown_at,
    format_solar_phase_label, format_solar_time_at, format_status_pill, is_status_paused,
    merge_hue_light_selection, normalize_hhmm, parse_latitude_field, parse_longitude_field,
    parse_smart_percent, should_show_hdr_setup_banner, smart_lighting_summary_line,
    smart_secret_label, smart_target_status_line, validate_hue_pair_draft,
};
use crate::profiles_tab::{ProfilesTabHost, ProfilesTabState};
use crate::schedule_curve::{
    CurveDragTarget, CurveEditLayer, CurveHitQuery, DayNightLevels, PLAYBACK_STEP_INTERVAL,
    ScheduleCurve24h, ScheduleCurveDragTracker, SchedulePreviewTracker, build_bedtime_patch,
    build_day_night_levels_patch, build_minute_offset_patch,
    build_schedule_hardware_brightness_patch, build_transition_minutes_patch,
    build_transition_offset_patch, build_transition_seconds_patch, is_curve_click,
    minute_of_day_from_x_frac, parse_bedtime_fields, parse_day_night_levels, parse_minute_offset,
    parse_transition_minutes, resolve_curve_drag_target, sample_schedule_curve_24h,
    synthetic_time_from_minute,
};
use crate::{icon_surface_variant, pill_button_variant, slider_with_wheel, theme};
use lumos_core::ipc::SetSchedulePreviewParams;

/// Dashboard logical default dimensions (`880x580`).
pub const DASHBOARD_LOGICAL_WIDTH: f32 = 880.0;
pub const DASHBOARD_LOGICAL_HEIGHT: f32 = 580.0;

const LIVE_REFRESH_INTERVAL: Duration = Duration::from_secs(15);

/// How long a transient toast stays visible before auto-dismissing.
const TOAST_DURATION: Duration = Duration::from_secs(3);

/// Reads the Dashboard window's current position for position memory
/// (#80). Only `Windowed` bounds are remembered; a maximized/fullscreen
/// window keeps the last windowed position instead of overwriting the
/// memory with the full-display rect.
pub(crate) fn dashboard_bounds_from_window(window: &Window) -> Option<DashboardWindowBounds> {
    match window.window_bounds() {
        WindowBounds::Windowed(bounds) => Some(DashboardWindowBounds {
            x: bounds.origin.x.to_i32(),
            y: bounds.origin.y.to_i32(),
            width: bounds.size.width.to_i32().max(0) as u32,
            height: bounds.size.height.to_i32().max(0) as u32,
        }),
        WindowBounds::Maximized(_) | WindowBounds::Fullscreen(_) => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum DashboardTab {
    #[default]
    Schedule,
    Displays,
    ProfilesAndApps,
    HotkeysAndSystem,
}

impl DashboardTab {
    /// Display order of every tab; referenced by the nav-group coverage
    /// test and kept as the canonical ordering for `GROUPS`.
    #[cfg(test)]
    const ALL: [Self; 4] = [
        Self::Schedule,
        Self::Displays,
        Self::ProfilesAndApps,
        Self::HotkeysAndSystem,
    ];

    /// Sidebar nav groups (#103, DESIGN.md §4): every tab appears exactly
    /// once under a group label, in display order.
    const GROUPS: &[(&'static str, &[Self])] = &[
        ("Overview", &[Self::Schedule]),
        ("Workspace", &[Self::Displays, Self::ProfilesAndApps]),
        ("System", &[Self::HotkeysAndSystem]),
    ];

    fn id(self) -> &'static str {
        match self {
            Self::Schedule => "dash-tab-schedule",
            Self::Displays => "dash-tab-displays",
            Self::ProfilesAndApps => "dash-tab-profiles-apps",
            Self::HotkeysAndSystem => "dash-tab-hotkeys-system",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Schedule => "Schedule",
            Self::Displays => "Displays",
            Self::ProfilesAndApps => "Profiles & Apps",
            Self::HotkeysAndSystem => "Hotkeys & System",
        }
    }

    fn icon(self) -> IconName {
        match self {
            Self::Schedule => IconName::Sun,
            Self::Displays => IconName::Frame,
            Self::ProfilesAndApps => IconName::Palette,
            Self::HotkeysAndSystem => IconName::Settings2,
        }
    }
}

pub(crate) struct LumosDashboardView {
    focus_handle: FocusHandle,
    window_handle: AnyWindowHandle,
    hwnd: Option<isize>,
    shared: Entity<UiSharedState>,

    active_tab: DashboardTab,
    /// Sidebar collapsed to an icon rail (DESIGN.md §2/§10). Transient
    /// view state only: the rail keeps every tab reachable by icon with
    /// tooltips, and the footer status stays visible as dots + text.
    sidebar_collapsed: bool,
    curve_edit_layer: CurveEditLayer,
    curve_drag: ScheduleCurveDragTracker,
    /// Transient time-of-day preview / compressed playback state (#59).
    /// Pure UI state: the daemon holds the synthetic-time application.
    curve_preview: SchedulePreviewTracker,
    /// Curve pointer-down position, for click-vs-drive classification on
    /// pointer-up (#59): a near-stationary release is a click (preview
    /// toggle), real travel commits the drag edit on release as before.
    curve_pointer_down: Option<(f32, f32)>,
    /// Bumped on every preview/playback start and exit so stale playback
    /// timer firings from a superseded run never apply (#59).
    playback_generation: u64,
    pub(crate) displays: DisplaysTabState,
    hotkeys_tab: HotkeysTabState,
    local_feedback: Option<(String, bool)>,
    /// Per-field coordinate parse errors (#55), shown inline under the
    /// lat/lon fields and cleared on the next successful apply.
    lat_error: Option<String>,
    lon_error: Option<String>,
    seen_saved_revision: u64,
    /// Transient toast feedback (message, is_error) for confirmations that
    /// do not belong inline (schedule saved, display calibration saved):
    /// rendered floating bottom-right and auto-dismissed.
    toast_feedback: Option<(String, bool)>,
    /// Bumped per toast so a superseded auto-dismiss timer never clears a
    /// newer toast.
    toast_generation: u64,

    lat_input: Entity<InputState>,
    lon_input: Entity<InputState>,
    place_input: Entity<InputState>,
    sunrise_input: Entity<InputState>,
    sunset_input: Entity<InputState>,
    transition_input: Entity<InputState>,
    transition_offset_slider: Entity<SliderState>,
    /// True between a slider `Change` and its `Release`; defers external
    /// hydration sync so a saved-config broadcast cannot snap the thumb
    /// mid-drag (same guard pattern as the Flyout sliders).
    transition_offset_dragging: bool,
    /// Instant until which external hydration of the offset slider is
    /// suppressed after a release, covering the daemon round-trip window
    /// where the pre-change config could otherwise snap the thumb back.
    transition_offset_sync_suppressed_until: Option<Instant>,
    minute_offset_input: Entity<InputState>,
    wake_time_input: Entity<InputState>,
    sleep_hours_input: Entity<InputState>,
    bedtime_kelvin_input: Entity<InputState>,
    day_kelvin_input: Entity<InputState>,
    night_kelvin_input: Entity<InputState>,
    day_brightness_input: Entity<InputState>,
    night_brightness_input: Entity<InputState>,
    /// ALS smoothing/stale seconds editors (#87) on the Schedule tab's
    /// Ambient Light card; hydrated from `[als]` config, guarded
    /// during the IPC round-trip like the transition offset slider.
    als_smoothing_input: Entity<InputState>,
    als_stale_input: Entity<InputState>,
    als_smoothing_sync_suppressed_until: Option<Instant>,
    als_stale_sync_suppressed_until: Option<Instant>,
    /// ALS card parse error (#87), shown inline under the duration
    /// fields and cleared on the next successful apply.
    als_error: Option<String>,
    /// Smart Lighting card (#92): add-target draft inputs (name,
    /// endpoint, webhook bearer secret — blank keeps the stored secret).
    sl_name_input: Entity<InputState>,
    sl_endpoint_input: Entity<InputState>,
    sl_secret_input: Entity<InputState>,
    /// Add-target kind draft: `true` = webhook, `false` = WLED (Hue is
    /// created only through the pairing flow).
    sl_kind_webhook: bool,
    /// Hue pairing draft + flow state (#92).
    sl_pair_name_input: Entity<InputState>,
    sl_pair_host_input: Entity<InputState>,
    sl_pair_pending: Option<String>,
    sl_pair_feedback: Option<String>,
    /// Per-target/light editor selection (#92): target name + light id
    /// (`""` = the WLED implicit device).
    sl_editor_target: Option<String>,
    sl_editor_light: Option<String>,
    sl_recal_min_input: Entity<InputState>,
    sl_recal_max_input: Entity<InputState>,
    /// Endpoint editor for the selected webhook/WLED target (#92):
    /// hydrated on selection; the secret input is masked-entry only
    /// (blank = keep the stored secret, never prefilled).
    sl_edit_endpoint_input: Entity<InputState>,
    sl_edit_secret_input: Entity<InputState>,
    sl_error: Option<String>,
    inputs_hydrated: bool,
    profiles: ProfilesTabState,

    _subscriptions: Vec<Subscription>,
}

impl ProfilesTabHost for LumosDashboardView {
    fn profiles_tab(&self) -> &ProfilesTabState {
        &self.profiles
    }

    fn profiles_tab_mut(&mut self) -> &mut ProfilesTabState {
        &mut self.profiles
    }

    fn shared_state(&self) -> &Entity<UiSharedState> {
        &self.shared
    }

    fn uac_reactivate_target(&self) -> Option<UacReactivateTarget> {
        Some(UacReactivateTarget {
            window_handle: self.window_handle,
            hwnd: self.hwnd,
            flyout: None,
        })
    }
}

impl LumosDashboardView {
    /// Shows the floating toast, replacing any current one, and
    /// auto-dismisses it after `TOAST_DURATION`. The generation guard
    /// keeps a stale timer from clearing a newer toast.
    fn show_toast(&mut self, msg: String, is_err: bool, cx: &mut Context<Self>) {
        self.toast_generation = self.toast_generation.wrapping_add(1);
        let generation = self.toast_generation;
        self.toast_feedback = Some((msg, is_err));
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(TOAST_DURATION).await;
            this.update(cx, |this, cx| {
                if this.toast_generation == generation {
                    this.toast_feedback = None;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }
}

impl Focusable for LumosDashboardView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl LumosDashboardView {
    pub fn new(
        window: &mut Window,
        window_handle: AnyWindowHandle,
        hwnd: Option<isize>,
        initial_tab: DashboardTab,
        shared: Entity<UiSharedState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);

        let lat_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("e.g. 14.5995 or 14.5995°N"));
        let lon_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("e.g. 120.9842 or 120.9842°E"));
        let place_input = cx.new(|cx| InputState::new(window, cx).placeholder("e.g. Paris"));
        let sunrise_input = cx.new(|cx| InputState::new(window, cx).placeholder("06:30"));
        let sunset_input = cx.new(|cx| InputState::new(window, cx).placeholder("18:00"));
        let transition_input = cx.new(|cx| InputState::new(window, cx).placeholder("45"));
        let transition_offset_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(1.0)
                .step(0.05)
                .default_value(0.5)
        });
        let minute_offset_input = cx.new(|cx| InputState::new(window, cx).placeholder("0"));
        let wake_time_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("07:00 (blank = off)"));
        let sleep_hours_input = cx.new(|cx| InputState::new(window, cx).placeholder("8"));
        let bedtime_kelvin_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("blank = night - 400K"));
        let day_kelvin_input = cx.new(|cx| InputState::new(window, cx).placeholder("6500"));
        let night_kelvin_input = cx.new(|cx| InputState::new(window, cx).placeholder("3400"));
        let day_brightness_input = cx.new(|cx| InputState::new(window, cx).placeholder("80"));
        let night_brightness_input = cx.new(|cx| InputState::new(window, cx).placeholder("35"));
        let als_smoothing_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("15 (1–300)"));
        let als_stale_input = cx.new(|cx| InputState::new(window, cx).placeholder("300 (10–3600)"));
        let sl_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("e.g. home-assistant"));
        let sl_endpoint_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("http://192.168.1.20/hook or 192.168.1.30")
        });
        let sl_secret_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Bearer secret (blank = keep)"));
        let sl_pair_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("e.g. bridge"));
        let sl_pair_host_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("192.168.1.10"));
        let sl_recal_min_input = cx.new(|cx| InputState::new(window, cx).placeholder("0"));
        let sl_recal_max_input = cx.new(|cx| InputState::new(window, cx).placeholder("100"));
        let sl_edit_endpoint_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Endpoint"));
        let sl_edit_secret_input = cx
            .new(|cx| InputState::new(window, cx).placeholder("New bearer secret (blank = keep)"));

        let mut subscriptions = Vec::new();
        // Live re-theming: re-apply the palette when the OS appearance flips.
        subscriptions.push(theme::watch_window_appearance(window, cx));
        let (profiles, profile_subs) = ProfilesTabState::new(window, cx);
        subscriptions.extend(profile_subs);

        for coord_input in [&lat_input, &lon_input] {
            subscriptions.push(cx.subscribe_in(
                coord_input,
                window,
                |this, _, event: &InputEvent, window, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.on_apply_solar(window, cx);
                    }
                },
            ));
        }

        subscriptions.push(cx.subscribe_in(
            &place_input,
            window,
            |this, _, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.on_place_search(cx);
                }
            },
        ));

        for manual_input in [&sunrise_input, &sunset_input] {
            subscriptions.push(cx.subscribe_in(
                manual_input,
                window,
                |this, _, event: &InputEvent, window, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.on_apply_manual(window, cx);
                    }
                },
            ));
        }

        subscriptions.push(cx.subscribe_in(
            &transition_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.on_apply_transition_minutes(window, cx);
                }
            },
        ));

        subscriptions.push(cx.subscribe_in(
            &transition_offset_slider,
            window,
            |this, _, event: &SliderEvent, _window, cx| match event {
                SliderEvent::Change(_) => {
                    this.transition_offset_dragging = true;
                }
                SliderEvent::Release(val) => {
                    let offset = val.start();
                    this.transition_offset_dragging = false;
                    this.transition_offset_sync_suppressed_until =
                        Some(Instant::now() + Duration::from_secs(2));
                    this.apply_transition_offset_value(offset, cx);
                }
            },
        ));

        subscriptions.push(cx.subscribe_in(
            &minute_offset_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.on_apply_minute_offset(window, cx);
                }
            },
        ));

        for bedtime_input in [&wake_time_input, &sleep_hours_input, &bedtime_kelvin_input] {
            subscriptions.push(cx.subscribe_in(
                bedtime_input,
                window,
                |this, _, event: &InputEvent, window, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.on_apply_bedtime(window, cx);
                    }
                },
            ));
        }

        for levels_input in [
            &day_kelvin_input,
            &night_kelvin_input,
            &day_brightness_input,
            &night_brightness_input,
        ] {
            subscriptions.push(cx.subscribe_in(
                levels_input,
                window,
                |this, _, event: &InputEvent, window, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.on_apply_day_night_levels(window, cx);
                    }
                },
            ));
        }

        for als_duration_input in [&als_smoothing_input, &als_stale_input] {
            subscriptions.push(cx.subscribe_in(
                als_duration_input,
                window,
                |this, _, event: &InputEvent, _window, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.on_apply_als_durations(cx);
                    }
                },
            ));
        }

        subscriptions.push(cx.observe_in(&shared, window, |this, shared, window, cx| {
            this.on_shared_state_updated(shared, window, cx);
        }));

        // Window blur abandons a pending Reset All Settings confirmation.
        subscriptions.push(cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() && this.hotkeys_tab.disarm_reset_all() {
                cx.notify();
            }
        }));

        // Position memory (#80): track every move/resize into shared state
        // only (no IPC per drag tick); one config patch flushes on close.
        subscriptions.push(cx.observe_window_bounds(window, |this, window, cx| {
            if let Some(captured) = dashboard_bounds_from_window(window) {
                this.shared
                    .update(cx, |s, _| s.record_dashboard_bounds(captured));
            }
        }));

        let shared_close = shared.clone();
        let view_close = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            // Closing the Dashboard exits any preview/playback first (#59)
            // so the daemon restores the live target instead of stranding
            // a synthetic-time display state.
            let _ = view_close.update(cx, |view, cx| {
                view.exit_curve_preview(cx);
            });
            // Position memory (#80): capture the final bounds before the
            // window goes away, then flush one patch iff they moved.
            let final_bounds = dashboard_bounds_from_window(window);
            shared_close.update(cx, |state, cx| {
                state.flush_dashboard_bounds_on_close(final_bounds);
                state.on_dashboard_closed(cx);
            });
            window.remove_window();
            // Return `false` so `WindowsWindow::drop` owns `DestroyWindow` cleanly once without
            // racing `DefWindowProcW(WM_CLOSE)` against `remove_window()`.
            false
        });

        // Periodic refresh keeps the 24h `Now` marker and countdown live while open.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(LIVE_REFRESH_INTERVAL).await;
                let alive = this
                    .update(cx, |_, cx| {
                        cx.notify();
                    })
                    .is_ok();
                if !alive {
                    break;
                }
            }
        })
        .detach();

        let (initial_status, initial_config, initial_saved_rev) = {
            let s = shared.read(cx);
            (s.status.clone(), s.config.clone(), s.last_saved_revision)
        };

        let mut view = Self {
            focus_handle,
            window_handle,
            hwnd,
            shared,
            active_tab: initial_tab,
            sidebar_collapsed: false,
            curve_edit_layer: CurveEditLayer::Temperature,
            curve_drag: ScheduleCurveDragTracker::new(),
            curve_preview: SchedulePreviewTracker::new(),
            curve_pointer_down: None,
            playback_generation: 0,
            displays: DisplaysTabState::new(),
            hotkeys_tab: HotkeysTabState::new(),
            local_feedback: None,
            lat_error: None,
            lon_error: None,
            seen_saved_revision: initial_saved_rev,
            toast_feedback: None,
            toast_generation: 0,
            lat_input,
            lon_input,
            place_input,
            sunrise_input,
            sunset_input,
            transition_input,
            transition_offset_slider,
            transition_offset_dragging: false,
            transition_offset_sync_suppressed_until: None,
            minute_offset_input,
            wake_time_input,
            sleep_hours_input,
            bedtime_kelvin_input,
            day_kelvin_input,
            night_kelvin_input,
            day_brightness_input,
            night_brightness_input,
            als_smoothing_input,
            als_stale_input,
            als_smoothing_sync_suppressed_until: None,
            als_stale_sync_suppressed_until: None,
            als_error: None,
            sl_name_input,
            sl_endpoint_input,
            sl_secret_input,
            sl_kind_webhook: true,
            sl_pair_name_input,
            sl_pair_host_input,
            sl_pair_pending: None,
            sl_pair_feedback: None,
            sl_editor_target: None,
            sl_editor_light: None,
            sl_recal_min_input,
            sl_recal_max_input,
            sl_edit_endpoint_input,
            sl_edit_secret_input,
            sl_error: None,
            inputs_hydrated: false,
            profiles,
            _subscriptions: subscriptions,
        };

        if let Some(cfg) = &initial_config {
            view.hydrate_inputs(cfg, window, cx);
            view.profiles.reconcile_with_config(cfg);
            view.inputs_hydrated = true;
        }
        let shared_for_displays = view.shared.clone();
        view.displays.sync_from_state(
            initial_status.as_ref(),
            initial_config.as_ref(),
            &shared_for_displays,
            window,
            cx,
        );

        view
    }

    pub fn focus_from_wake(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.activate_window();
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    fn on_shared_state_updated(
        &mut self,
        shared: Entity<UiSharedState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (st, cfg, saved_rev, rpc_feedback) = {
            let s = shared.read(cx);
            (
                s.status.clone(),
                s.config.clone(),
                s.last_saved_revision,
                s.settings_feedback.clone(),
            )
        };

        if saved_rev != self.seen_saved_revision {
            self.seen_saved_revision = saved_rev;
            match self.active_tab {
                DashboardTab::ProfilesAndApps => {
                    self.profiles.set_feedback("Saved changes", false);
                }
                DashboardTab::Displays => {
                    self.show_toast("Display calibration saved".to_owned(), false, cx);
                }
                DashboardTab::Schedule => {
                    self.show_toast("Schedule saved".to_owned(), false, cx);
                }
                DashboardTab::HotkeysAndSystem => {}
            }
        } else if let Some((msg, true)) = rpc_feedback {
            if self.sl_pair_pending.is_some() {
                // Pairing failure (#92): the RPC error explains it
                // (e.g. link button not pressed); stop the prompt.
                self.sl_pair_pending = None;
                self.sl_pair_feedback = Some(msg.clone());
                self.sl_error = Some(msg.clone());
            }
            match self.active_tab {
                DashboardTab::ProfilesAndApps => {
                    self.profiles.set_feedback(msg, true);
                }
                DashboardTab::Displays | DashboardTab::Schedule => {
                    self.local_feedback = Some((msg, true));
                }
                DashboardTab::HotkeysAndSystem => {}
            }
        }

        // Daemon preview authority: an inactive report force-exits a
        // locally-active tracker/playback (externally cleared preview).
        if let Some(st) = &st {
            self.sync_curve_preview_with_daemon(st.schedule_preview_active);
        }

        if let Some(cfg) = &cfg {
            // Pairing success (#92): the paired target landing in config
            // completes the link-button flow; select it for light editing.
            if let Some(pending) = self.sl_pair_pending.clone()
                && cfg.smart_lighting.targets.contains_key(&pending)
            {
                self.sl_pair_pending = None;
                self.sl_pair_feedback = Some(
                    "Bridge paired — token stored locally (masked). Select lights to include."
                        .to_owned(),
                );
                self.sl_editor_target = Some(pending);
                self.sl_editor_light = None;
            }
            if let Some(editor) = &self.sl_editor_target
                && !cfg.smart_lighting.targets.contains_key(editor)
            {
                self.sl_editor_target = None;
                self.sl_editor_light = None;
            }
            self.profiles.reconcile_with_config(cfg);
            let any_focused = self.any_schedule_input_focused(window, cx)
                || self.profiles.any_input_focused(window, cx);
            if !self.inputs_hydrated || !any_focused {
                self.hydrate_inputs(cfg, window, cx);
                self.inputs_hydrated = true;
            }
        }
        self.displays
            .sync_from_state(st.as_ref(), cfg.as_ref(), &shared, window, cx);
        cx.notify();
    }

    fn any_schedule_input_focused(&self, window: &Window, cx: &App) -> bool {
        [
            &self.lat_input,
            &self.lon_input,
            &self.place_input,
            &self.sunrise_input,
            &self.sunset_input,
            &self.transition_input,
            &self.minute_offset_input,
            &self.wake_time_input,
            &self.sleep_hours_input,
            &self.bedtime_kelvin_input,
            &self.day_kelvin_input,
            &self.night_kelvin_input,
            &self.day_brightness_input,
            &self.night_brightness_input,
            &self.als_smoothing_input,
            &self.als_stale_input,
        ]
        .into_iter()
        .any(|input| input.read(cx).focus_handle(cx).is_focused(window))
    }

    fn hydrate_inputs(&self, config: &LumosConfig, window: &mut Window, cx: &mut Context<Self>) {
        let lat_text = config
            .schedule
            .latitude
            .map(|v| format!("{v:.4}"))
            .unwrap_or_default();
        let lon_text = config
            .schedule
            .longitude
            .map(|v| format!("{v:.4}"))
            .unwrap_or_default();
        let sunrise_text = config.schedule.manual_sunrise.clone();
        let sunset_text = config.schedule.manual_sunset.clone();
        // Hydrate the legacy minutes field from the resolved duration:
        // when `transition_seconds` is present it wins, so show its
        // rounded minute equivalent instead of the stale minutes value
        // (applying minutes still clears the seconds override).
        let transition_text = config.schedule.resolved_transition_minutes().to_string();
        let minute_offset_text = config.schedule.minute_offset.to_string();
        let wake_time_text = config.schedule.wake_time.clone().unwrap_or_default();
        let sleep_hours_text = format!("{}", config.schedule.sleep_hours);
        let bedtime_kelvin_text = config
            .schedule
            .bedtime_kelvin
            .map(|v| v.to_string())
            .unwrap_or_default();
        let day_kelvin_text = config.schedule.day_kelvin.to_string();
        let night_kelvin_text = config.schedule.night_kelvin.to_string();
        let day_brightness_text = config.schedule.day_brightness.to_string();
        let night_brightness_text = config.schedule.night_brightness.to_string();

        self.lat_input
            .update(cx, |s, cx| s.set_value(lat_text, window, cx));
        self.lon_input
            .update(cx, |s, cx| s.set_value(lon_text, window, cx));
        self.sunrise_input
            .update(cx, |s, cx| s.set_value(sunrise_text, window, cx));
        self.sunset_input
            .update(cx, |s, cx| s.set_value(sunset_text, window, cx));
        self.transition_input
            .update(cx, |s, cx| s.set_value(transition_text, window, cx));
        self.minute_offset_input
            .update(cx, |s, cx| s.set_value(minute_offset_text, window, cx));
        self.wake_time_input
            .update(cx, |s, cx| s.set_value(wake_time_text, window, cx));
        self.sleep_hours_input
            .update(cx, |s, cx| s.set_value(sleep_hours_text, window, cx));
        self.bedtime_kelvin_input
            .update(cx, |s, cx| s.set_value(bedtime_kelvin_text, window, cx));
        let sync_suppressed = self
            .transition_offset_sync_suppressed_until
            .is_some_and(|until| Instant::now() < until);
        if !self.transition_offset_dragging && !sync_suppressed {
            let offset = config.schedule.resolved_transition_offset() as f32;
            self.transition_offset_slider
                .update(cx, |s, cx| s.set_value(offset, window, cx));
        }
        self.day_kelvin_input
            .update(cx, |s, cx| s.set_value(day_kelvin_text, window, cx));
        self.night_kelvin_input
            .update(cx, |s, cx| s.set_value(night_kelvin_text, window, cx));
        self.day_brightness_input
            .update(cx, |s, cx| s.set_value(day_brightness_text, window, cx));
        self.night_brightness_input
            .update(cx, |s, cx| s.set_value(night_brightness_text, window, cx));
        // ALS durations (#87): hydrate unless a just-applied edit is
        // still inside its IPC round-trip suppression window.
        let now = Instant::now();
        if self
            .als_smoothing_sync_suppressed_until
            .is_none_or(|until| now > until)
        {
            let text = config.als.smoothing_secs.to_string();
            if self.als_smoothing_input.read(cx).value() != text {
                self.als_smoothing_input
                    .update(cx, |s, cx| s.set_value(text, window, cx));
            }
        }
        if self
            .als_stale_sync_suppressed_until
            .is_none_or(|until| now > until)
        {
            let text = config.als.stale_secs.to_string();
            if self.als_stale_input.read(cx).value() != text {
                self.als_stale_input
                    .update(cx, |s, cx| s.set_value(text, window, cx));
            }
        }
    }

    fn select_tab(&mut self, tab: DashboardTab, cx: &mut Context<Self>) {
        // Tab switch exits any curve preview/playback, restoring first (#59).
        if tab != DashboardTab::Schedule {
            self.exit_curve_preview(cx);
        }
        if tab != DashboardTab::HotkeysAndSystem {
            self.hotkeys_tab.cancel_capture();
            self.hotkeys_tab.disarm_reset_all();
        }
        self.active_tab = tab;
        self.shared.update(cx, |s, _| {
            s.last_dashboard_tab = tab;
        });
        cx.notify();
    }

    pub(crate) fn shared_entity(&self) -> &Entity<UiSharedState> {
        &self.shared
    }

    pub(crate) fn send_config_patch(&mut self, patch: serde_json::Value, cx: &mut Context<Self>) {
        // Any config edit exits a transient preview first (#59, spec:
        // "exits on ... edit"): clear lands ahead of the patch in the FIFO
        // IPC bridge, and the daemon also clears on UpdateConfig itself.
        self.exit_curve_preview(cx);
        self.local_feedback = None;
        self.shared.update(cx, |s, _| {
            s.settings_feedback = None;
            s.send_ipc(UiCommand::UpdateConfig(UpdateConfigParams { patch }));
        });
        cx.notify();
    }

    fn on_toggle_pause(&mut self, cx: &mut Context<Self>) {
        let paused = self
            .shared
            .read(cx)
            .status
            .as_ref()
            .is_some_and(is_status_paused);
        let mode = if paused {
            PauseMode::None
        } else {
            PauseMode::Indefinite
        };
        self.shared
            .read(cx)
            .send_ipc(UiCommand::SetPause(lumos_core::ipc::SetPauseParams {
                mode,
            }));
        cx.notify();
    }

    fn on_return_to_auto(&mut self, cx: &mut Context<Self>) {
        self.shared.read(cx).send_ipc(UiCommand::ReturnToAuto);
        cx.notify();
    }

    fn uac_reactivate_target(&self) -> Option<UacReactivateTarget> {
        Some(UacReactivateTarget {
            window_handle: self.window_handle,
            hwnd: self.hwnd,
            flyout: None,
        })
    }

    pub(crate) fn on_setup_hdr(&mut self, cx: &mut Context<Self>) {
        let reactivate = self.uac_reactivate_target();
        self.shared.update(cx, |s, cx| {
            s.trigger_setup_hdr(reactivate, cx);
        });
    }

    pub(crate) fn on_unlock_gamma(&mut self, cx: &mut Context<Self>) {
        let reactivate = self.uac_reactivate_target();
        self.shared.update(cx, |s, cx| {
            s.trigger_unlock_gamma(reactivate, cx);
        });
    }

    pub(crate) fn on_install_custom_mhc2(
        &mut self,
        key: CustomMhc2Key,
        friendly_name: String,
        cx: &mut Context<Self>,
    ) {
        let reactivate = self.uac_reactivate_target();
        self.shared.update(cx, |s, cx| {
            s.trigger_install_custom_mhc2(
                key,
                CustomMhc2InstallTarget::Display(friendly_name),
                reactivate,
                cx,
            );
        });
    }

    fn on_schedule_mode(&mut self, mode: ScheduleMode, cx: &mut Context<Self>) {
        self.shared.update(cx, |s, _| {
            if let Some(cfg) = s.config.as_mut() {
                cfg.schedule.mode = mode;
            }
        });
        self.send_config_patch(build_schedule_mode_patch(mode), cx);
    }

    /// Applies a named schedule preset bundle (#57) through the existing
    /// schedule patch path. Classic returns to Solar at 6500/3400K, so
    /// Working-late is visibly reversible from this tab.
    fn on_schedule_preset(&mut self, preset: SchedulePreset, cx: &mut Context<Self>) {
        self.shared.update(cx, |s, _| {
            if let Some(cfg) = s.config.as_mut() {
                preset.apply_to(&mut cfg.schedule);
            }
        });
        self.send_config_patch(build_schedule_preset_patch(preset), cx);
    }

    fn on_apply_solar(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let lat = self.lat_input.read(cx).value();
        let lon = self.lon_input.read(cx).value();
        // Parse each field independently so errors attach to the offending
        // field (#55 inline errors). Any failure aborts before the config
        // patch is sent — no config write on invalid input.
        let lat_val = match parse_latitude_field(&lat) {
            Ok(v) => {
                self.lat_error = None;
                v
            }
            Err(err) => {
                self.lat_error = Some(err.to_string());
                cx.notify();
                return;
            }
        };
        let lon_val = match parse_longitude_field(&lon) {
            Ok(v) => {
                self.lon_error = None;
                v
            }
            Err(err) => {
                self.lon_error = Some(err.to_string());
                cx.notify();
                return;
            }
        };
        self.shared.update(cx, |s, _| {
            if let Some(cfg) = s.config.as_mut() {
                cfg.schedule.mode = ScheduleMode::Solar;
                cfg.schedule.latitude = Some(lat_val);
                cfg.schedule.longitude = Some(lon_val);
            }
        });
        self.send_config_patch(build_coordinates_patch(lat_val, lon_val), cx);
    }

    /// Opens the OS browser on a map search for the typed place query (#55).
    /// `cx.open_url` spawns the platform handler (ShellExecute) on a
    /// background executor; Lumos itself makes no network call.
    fn on_place_search(&mut self, cx: &mut Context<Self>) {
        let query = self.place_input.read(cx).value();
        match build_map_search_url(&query) {
            Some(url) => cx.open_url(&url),
            None => {
                self.local_feedback = Some(("Type a place to search, e.g. Paris".to_owned(), true));
                cx.notify();
            }
        }
    }

    fn on_apply_manual(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let sunrise = self.sunrise_input.read(cx).value();
        let sunset = self.sunset_input.read(cx).value();
        let sr = match normalize_hhmm(&sunrise, "Sunrise") {
            Ok(v) => v,
            Err(err) => {
                self.local_feedback = Some((err, true));
                cx.notify();
                return;
            }
        };
        let ss = match normalize_hhmm(&sunset, "Sunset") {
            Ok(v) => v,
            Err(err) => {
                self.local_feedback = Some((err, true));
                cx.notify();
                return;
            }
        };
        self.shared.update(cx, |s, _| {
            if let Some(cfg) = s.config.as_mut() {
                cfg.schedule.mode = ScheduleMode::Manual;
                cfg.schedule.manual_sunrise = sr.clone();
                cfg.schedule.manual_sunset = ss.clone();
            }
        });
        self.send_config_patch(build_manual_times_patch(&sr, &ss), cx);
    }

    fn on_apply_transition_minutes(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.transition_input.read(cx).value();
        match parse_transition_minutes(&raw) {
            Ok(minutes) => self.apply_transition_minutes_value(minutes, cx),
            Err(err) => {
                self.local_feedback = Some((err, true));
                cx.notify();
            }
        }
    }

    fn apply_transition_minutes_value(&mut self, minutes: u32, cx: &mut Context<Self>) {
        self.shared.update(cx, |s, _| {
            if let Some(cfg) = s.config.as_mut() {
                cfg.schedule.transition_minutes = minutes;
                // Mirrors the patch: legacy minutes win again.
                cfg.schedule.transition_seconds = None;
            }
        });
        self.send_config_patch(build_transition_minutes_patch(minutes), cx);
    }

    /// ALS mode selector (#87): optimistic `[als]` update + config
    /// patch via `build_als_config_patch` (the daemon re-validates).
    fn apply_als_mode(&mut self, mode: AlsMode, cx: &mut Context<Self>) {
        self.als_error = None;
        self.shared.update(cx, |s, _| {
            if let Some(cfg) = s.config.as_mut() {
                cfg.als.mode = mode;
            }
        });
        let current = self
            .shared
            .read(cx)
            .config
            .as_ref()
            .map(|c| c.als.clone())
            .unwrap_or_default();
        self.send_config_patch(build_als_config_patch(&current, Some(mode), None, None), cx);
    }

    /// ALS smoothing/stale editors (#87): parses both duration fields,
    /// reports the failing field inline, and patches via
    /// `build_als_config_patch` (clamped to the daemon bounds).
    fn on_apply_als_durations(&mut self, cx: &mut Context<Self>) {
        let smoothing_raw = self.als_smoothing_input.read(cx).value().to_string();
        let stale_raw = self.als_stale_input.read(cx).value().to_string();
        let smoothing = match als_parse_secs("Smoothing seconds", &smoothing_raw) {
            Ok(v) => v,
            Err(e) => {
                self.als_error = Some(e);
                cx.notify();
                return;
            }
        };
        let stale = match als_parse_secs("Stale timeout seconds", &stale_raw) {
            Ok(v) => v,
            Err(e) => {
                self.als_error = Some(e);
                cx.notify();
                return;
            }
        };
        self.als_error = None;
        let suppressed_until = Instant::now() + Duration::from_secs(2);
        self.als_smoothing_sync_suppressed_until = Some(suppressed_until);
        self.als_stale_sync_suppressed_until = Some(suppressed_until);
        self.shared.update(cx, |s, _| {
            if let Some(cfg) = s.config.as_mut() {
                cfg.als.smoothing_secs = smoothing;
                cfg.als.stale_secs = stale;
            }
        });
        let current = self
            .shared
            .read(cx)
            .config
            .as_ref()
            .map(|c| c.als.clone())
            .unwrap_or_default();
        self.send_config_patch(
            build_als_config_patch(&current, None, Some(smoothing), Some(stale)),
            cx,
        );
    }

    /// Smart Lighting master toggle (#92): config patch; the daemon
    /// spawns/stops the worker (zero sockets while off).
    fn apply_sl_master_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.sl_error = None;
        self.send_config_patch(build_smart_lighting_enabled_patch(enabled), cx);
    }

    fn on_sl_sync(&mut self, cx: &mut Context<Self>) {
        self.sl_error = None;
        self.shared
            .update(cx, |s, _| s.send_ipc(UiCommand::SyncSmartLights));
        cx.notify();
    }

    /// Add-target draft (#92): webhook/WLED through the shared
    /// config-patch path; the daemon validates endpoint locality. A
    /// blank bearer input preserves the stored secret on edits.
    fn on_sl_add_target(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.sl_name_input.read(cx).value().trim().to_owned();
        let endpoint = self.sl_endpoint_input.read(cx).value().trim().to_owned();
        let secret = self.sl_secret_input.read(cx).value().trim().to_owned();
        if name.is_empty() {
            self.sl_error = Some("Enter a target name".to_owned());
            cx.notify();
            return;
        }
        if endpoint.is_empty() {
            self.sl_error = Some("Enter the target endpoint (LAN only)".to_owned());
            cx.notify();
            return;
        }
        let (target, new_secret) = if self.sl_kind_webhook {
            (
                SmartTargetConfig::Webhook(WebhookTargetConfig {
                    name: name.clone(),
                    url: endpoint,
                    bearer_secret: String::new(),
                    dusk_to_dawn: false,
                    recalibration: SmartRecalibration::default(),
                    enabled: true,
                }),
                Some(secret.as_str()),
            )
        } else {
            (
                SmartTargetConfig::Wled(WledTargetConfig {
                    name: name.clone(),
                    host: endpoint,
                    light: SmartLightConfig::default(),
                    enabled: true,
                }),
                None,
            )
        };
        self.sl_error = None;
        // Clear the secret field so a typed bearer never lingers in the UI.
        self.sl_secret_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.send_config_patch(build_smart_target_patch(&target, new_secret), cx);
    }

    /// Hue pairing (#92): validates the draft locally, then drives the
    /// daemon link-button flow; pending state explains the prompt until
    /// the paired target lands in config (see `on_shared_state_updated`).
    /// Failures surface inline (daemon RPC errors also feed the shared
    /// settings feedback via the IPC bridge).
    fn on_sl_pair(&mut self, cx: &mut Context<Self>) {
        let raw_name = self.sl_pair_name_input.read(cx).value().to_string();
        let raw_host = self.sl_pair_host_input.read(cx).value().to_string();
        match validate_hue_pair_draft(&raw_name, &raw_host) {
            Ok((target, host)) => {
                self.sl_error = None;
                self.sl_pair_pending = Some(target.clone());
                self.sl_pair_feedback =
                    Some("Press the link button on your Hue Bridge now…".to_owned());
                self.shared.update(cx, |s, _| {
                    s.send_ipc(UiCommand::PairHueBridge(PairHueBridgeParams {
                        target,
                        host,
                    }));
                });
            }
            Err(e) => self.sl_error = Some(e),
        }
        cx.notify();
    }

    fn on_sl_refresh_lights(&mut self, target: &str, cx: &mut Context<Self>) {
        self.shared.update(cx, |s, _| {
            s.send_ipc(UiCommand::ListHueLights(ListHueLightsParams {
                target: target.to_owned(),
            }));
        });
        cx.notify();
    }

    /// Remove a target (#92): Hue goes through `remove_hue_bridge` so
    /// the local token is deleted and the bridge user removed
    /// best-effort; webhook/WLED removal is a merge-patch null (the
    /// local secret is deleted with the target).
    fn on_sl_remove_target(&mut self, target: &str, cx: &mut Context<Self>) {
        let is_hue = matches!(
            self.shared
                .read(cx)
                .config
                .as_ref()
                .and_then(|c| c.smart_lighting.targets.get(target)),
            Some(SmartTargetConfig::Hue(_))
        );
        if self.sl_editor_target.as_deref() == Some(target) {
            self.sl_editor_target = None;
            self.sl_editor_light = None;
        }
        if is_hue {
            self.shared.update(cx, |s, _| {
                s.send_ipc(UiCommand::RemoveHueBridge(RemoveHueBridgeParams {
                    target: target.to_owned(),
                }));
            });
            cx.notify();
        } else {
            self.send_config_patch(build_smart_target_remove_patch(target), cx);
        }
    }

    fn on_sl_toggle_target(&mut self, target: &str, cx: &mut Context<Self>) {
        let Some(cfg) = self.shared.read(cx).config.clone() else {
            return;
        };
        let current = cfg
            .smart_lighting
            .targets
            .get(target)
            .is_some_and(SmartTargetConfig::enabled);
        if let Some(patch) = build_smart_target_enabled_patch(&cfg.smart_lighting, target, !current)
        {
            self.send_config_patch(patch, cx);
        }
    }

    /// Selects the editor target/light and hydrates the recalibration
    /// inputs from the stored per-light options (#92).
    fn on_sl_select_editor(
        &mut self,
        target: &str,
        light_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sl_editor_target = Some(target.to_owned());
        self.sl_editor_light = Some(light_id.to_owned());
        let entry = self
            .shared
            .read(cx)
            .config
            .as_ref()
            .and_then(|c| c.smart_lighting.targets.get(target));
        let light = match entry {
            Some(SmartTargetConfig::Hue(t)) => t.lights.iter().find(|l| l.id == light_id).cloned(),
            Some(SmartTargetConfig::Wled(t)) => Some(t.light.clone()),
            _ => None,
        };
        let (min, max) = light.as_ref().map_or((0, 100), |l| {
            (l.recalibration.min_percent, l.recalibration.max_percent)
        });
        let endpoint = match entry {
            Some(SmartTargetConfig::Webhook(t)) => t.url.clone(),
            Some(SmartTargetConfig::Wled(t)) => t.host.clone(),
            _ => String::new(),
        };
        drop(light);
        self.sl_recal_min_input
            .update(cx, |s, cx| s.set_value(min.to_string(), window, cx));
        self.sl_recal_max_input
            .update(cx, |s, cx| s.set_value(max.to_string(), window, cx));
        self.sl_edit_endpoint_input
            .update(cx, |s, cx| s.set_value(endpoint, window, cx));
        self.sl_edit_secret_input
            .update(cx, |s, cx| s.set_value(String::new(), window, cx));
        cx.notify();
    }

    /// Current editor light config (Hue by id, WLED implicit device).
    fn sl_editor_light_config(&self, cx: &App) -> Option<SmartLightConfig> {
        let target = self.sl_editor_target.as_ref()?;
        let light_id = self.sl_editor_light.as_ref()?;
        let entry = self
            .shared
            .read(cx)
            .config
            .as_ref()
            .and_then(|c| c.smart_lighting.targets.get(target))?;
        match entry {
            SmartTargetConfig::Hue(t) => t
                .lights
                .iter()
                .find(|l| l.id == light_id.as_str())
                .cloned()
                .or_else(|| {
                    Some(SmartLightConfig {
                        id: light_id.clone(),
                        ..Default::default()
                    })
                }),
            SmartTargetConfig::Wled(t) => Some(t.light.clone()),
            SmartTargetConfig::Webhook(_) => None,
        }
    }

    /// Applies enable/dusk-to-dawn/recalibration edits for the editor
    /// light (#92) through the per-light options patch.
    fn on_sl_apply_light_options(
        &mut self,
        mutate: impl Fn(&mut SmartLightConfig),
        cx: &mut Context<Self>,
    ) {
        let Some(target) = self.sl_editor_target.clone() else {
            return;
        };
        let Some(mut light) = self.sl_editor_light_config(cx) else {
            return;
        };
        mutate(&mut light);
        let Some(cfg) = self.shared.read(cx).config.clone() else {
            return;
        };
        if let Some(patch) = build_smart_light_options_patch(&cfg.smart_lighting, &target, &light) {
            self.sl_error = None;
            self.send_config_patch(patch, cx);
        }
    }

    fn on_sl_apply_recalibration(&mut self, cx: &mut Context<Self>) {
        let min_raw = self.sl_recal_min_input.read(cx).value().to_string();
        let max_raw = self.sl_recal_max_input.read(cx).value().to_string();
        let min = match parse_smart_percent("Min brightness percent", &min_raw) {
            Ok(v) => v,
            Err(e) => {
                self.sl_error = Some(e);
                cx.notify();
                return;
            }
        };
        let max = match parse_smart_percent("Max brightness percent", &max_raw) {
            Ok(v) => v,
            Err(e) => {
                self.sl_error = Some(e);
                cx.notify();
                return;
            }
        };
        self.on_sl_apply_light_options(
            |light| {
                light.recalibration.min_percent = min;
                light.recalibration.max_percent = max;
            },
            cx,
        );
    }

    /// Endpoint edit for the selected webhook/WLED target (#92): the
    /// cloned target rides the shared patch path (daemon validates
    /// locality + preserves the stored bearer unless a new one was
    /// typed; the secret field is cleared after send so it never
    /// lingers in the UI).
    fn on_sl_apply_endpoint(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(name) = self.sl_editor_target.clone() else {
            return;
        };
        let endpoint = self
            .sl_edit_endpoint_input
            .read(cx)
            .value()
            .trim()
            .to_owned();
        let secret = self.sl_edit_secret_input.read(cx).value().trim().to_owned();
        if endpoint.is_empty() {
            self.sl_error = Some("Enter the target endpoint (LAN only)".to_owned());
            cx.notify();
            return;
        }
        let current = {
            self.shared
                .read(cx)
                .config
                .as_ref()
                .and_then(|c| c.smart_lighting.targets.get(&name).cloned())
        };
        let Some(current) = current else {
            return;
        };
        let (target, new_secret) = match current {
            SmartTargetConfig::Webhook(mut t) => {
                t.url = endpoint;
                (SmartTargetConfig::Webhook(t), Some(secret.as_str()))
            }
            SmartTargetConfig::Wled(mut t) => {
                t.host = endpoint;
                (SmartTargetConfig::Wled(t), None)
            }
            SmartTargetConfig::Hue(_) => return,
        };
        self.sl_error = None;
        self.sl_edit_secret_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.send_config_patch(build_smart_target_patch(&target, new_secret), cx);
    }

    /// Toggles a Hue light's inclusion (#92): rebuilds the selection
    /// draft from reported lights + stored options and patches it.
    fn on_sl_toggle_light_inclusion(
        &mut self,
        target: &str,
        light_id: &str,
        cx: &mut Context<Self>,
    ) {
        let shared = self.shared.read(cx);
        let (Some(cfg), Some(status)) = (&shared.config, &shared.status) else {
            return;
        };
        let Some(SmartTargetConfig::Hue(t)) = cfg.smart_lighting.targets.get(target) else {
            return;
        };
        let available: Vec<lumos_core::ipc::HueLightStatus> = status
            .smart_lighting
            .targets
            .iter()
            .find(|s| s.name == target)
            .map(|s| s.hue_lights.clone())
            .filter(|lights| !lights.is_empty())
            .unwrap_or_else(|| {
                t.lights
                    .iter()
                    .map(|l| lumos_core::ipc::HueLightStatus {
                        id: l.id.clone(),
                        selected: l.enabled,
                        ..Default::default()
                    })
                    .collect()
            });
        let mut selected: std::collections::BTreeSet<String> = available
            .iter()
            .filter(|l| l.selected)
            .map(|l| l.id.clone())
            .collect();
        if !selected.remove(light_id) {
            selected.insert(light_id.to_owned());
        }
        let draft = merge_hue_light_selection(&available, &t.lights.clone(), &selected);
        if let Some(patch) = build_hue_light_selection_patch(&cfg.smart_lighting, target, &draft) {
            self.send_config_patch(patch, cx);
        }
    }

    fn apply_transition_seconds_value(&mut self, seconds: u32, cx: &mut Context<Self>) {
        self.shared.update(cx, |s, _| {
            if let Some(cfg) = s.config.as_mut() {
                cfg.schedule.transition_seconds = Some(seconds);
            }
        });
        self.send_config_patch(build_transition_seconds_patch(seconds), cx);
    }

    fn apply_transition_offset_value(&mut self, offset: f32, cx: &mut Context<Self>) {
        let offset = f64::from(offset.clamp(0.0, 1.0));
        self.shared.update(cx, |s, _| {
            if let Some(cfg) = s.config.as_mut() {
                cfg.schedule.transition_offset = offset;
            }
        });
        self.send_config_patch(build_transition_offset_patch(offset), cx);
    }

    fn on_apply_minute_offset(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.minute_offset_input.read(cx).value();
        match parse_minute_offset(&raw) {
            Ok(minutes) => self.apply_minute_offset_value(minutes, cx),
            Err(err) => {
                self.local_feedback = Some((err, true));
                cx.notify();
            }
        }
    }

    fn apply_minute_offset_value(&mut self, minutes: i32, cx: &mut Context<Self>) {
        self.shared.update(cx, |s, _| {
            if let Some(cfg) = s.config.as_mut() {
                cfg.schedule.minute_offset = minutes;
            }
        });
        self.send_config_patch(build_minute_offset_patch(minutes), cx);
    }

    fn on_apply_bedtime(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let fields = parse_bedtime_fields(
            &self.wake_time_input.read(cx).value(),
            &self.sleep_hours_input.read(cx).value(),
            &self.bedtime_kelvin_input.read(cx).value(),
        );
        match fields {
            Ok(fields) => self.apply_bedtime_fields(fields, cx),
            Err(err) => {
                self.local_feedback = Some((err, true));
                cx.notify();
            }
        }
    }

    fn apply_bedtime_fields(
        &mut self,
        fields: crate::schedule_curve::BedtimeFields,
        cx: &mut Context<Self>,
    ) {
        self.shared.update(cx, |s, _| {
            if let Some(cfg) = s.config.as_mut() {
                cfg.schedule.wake_time = fields.wake_time.clone();
                cfg.schedule.sleep_hours = fields.sleep_hours;
                cfg.schedule.bedtime_kelvin = fields.bedtime_kelvin;
            }
        });
        self.send_config_patch(build_bedtime_patch(&fields), cx);
    }

    fn on_apply_day_night_levels(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let levels = parse_day_night_levels(
            &self.day_kelvin_input.read(cx).value(),
            &self.night_kelvin_input.read(cx).value(),
            &self.day_brightness_input.read(cx).value(),
            &self.night_brightness_input.read(cx).value(),
        );
        match levels {
            Ok(levels) => self.apply_day_night_levels_value(levels, cx),
            Err(err) => {
                self.local_feedback = Some((err, true));
                cx.notify();
            }
        }
    }

    fn apply_day_night_levels_value(&mut self, levels: DayNightLevels, cx: &mut Context<Self>) {
        self.shared.update(cx, |s, _| {
            if let Some(cfg) = s.config.as_mut() {
                cfg.schedule.day_kelvin = levels.day_kelvin;
                cfg.schedule.night_kelvin = levels.night_kelvin;
                cfg.schedule.day_brightness = levels.day_brightness;
                cfg.schedule.night_brightness = levels.night_brightness;
            }
        });
        self.send_config_patch(build_day_night_levels_patch(&levels), cx);
    }

    fn on_toggle_schedule_hardware_brightness(&mut self, checked: bool, cx: &mut Context<Self>) {
        self.shared.update(cx, |s, _| {
            if let Some(cfg) = s.config.as_mut() {
                cfg.schedule.schedule_hardware_brightness = checked;
            }
        });
        self.send_config_patch(build_schedule_hardware_brightness_patch(checked), cx);
    }

    fn on_toggle_couple_warmth(&mut self, checked: bool, cx: &mut Context<Self>) {
        self.shared.update(cx, |s, _| {
            if let Some(cfg) = s.config.as_mut() {
                cfg.schedule.couple_warmth_to_backlight = checked;
            }
        });
        self.send_config_patch(build_couple_warmth_to_backlight_patch(checked), cx);
    }

    /// Sends the tracker decision to the daemon: apply the synthetic-time
    /// preview at `at`, or restore by clearing it (#59).
    fn apply_curve_preview_at(&mut self, at: chrono::DateTime<Utc>, cx: &mut Context<Self>) {
        self.shared
            .read(cx)
            .send_ipc(UiCommand::SetSchedulePreview(SetSchedulePreviewParams {
                at,
            }));
    }

    fn clear_curve_preview_at_daemon(&mut self, cx: &mut Context<Self>) {
        self.shared
            .read(cx)
            .send_ipc(UiCommand::ClearSchedulePreview);
    }

    /// Exits the curve preview/playback (if any): bumps the playback
    /// generation so pending timer steps die, then tells the daemon to
    /// restore the pre-preview target. Safe to call when idle — the daemon
    /// clear is idempotent, but we still send it when transitioning out.
    fn exit_curve_preview(&mut self, cx: &mut Context<Self>) {
        if self.curve_preview.exit_preview() {
            self.playback_generation = self.playback_generation.wrapping_add(1);
            self.clear_curve_preview_at_daemon(cx);
        }
    }

    /// Force-exits the local tracker when the daemon reports its preview
    /// inactive (cleared externally): badge off and the playback
    /// generation bumped so pending timer steps die — but no clear is
    /// re-sent, the daemon is already inactive.
    fn sync_curve_preview_with_daemon(&mut self, daemon_active: bool) {
        if self.curve_preview.sync_daemon_preview(daemon_active) {
            self.playback_generation = self.playback_generation.wrapping_add(1);
        }
    }

    /// Toggles the clicked-minute preview (#59). A click while playing
    /// interrupts playback and restores (tracker semantics); the applied
    /// synthetic time anchors at the sampled local midnight.
    fn toggle_curve_preview(&mut self, minute: f32, cx: &mut Context<Self>) {
        let base_schedule = self
            .shared
            .read(cx)
            .config
            .as_ref()
            .map(|c| c.schedule.clone())
            .unwrap_or_default();
        let utc_offset = lumos_win32::local_utc_offset_seconds();
        let curve = sample_schedule_curve_24h(&base_schedule, Utc::now(), utc_offset, 60);
        let at = synthetic_time_from_minute(curve.local_midnight_utc, minute);
        if self.curve_preview.toggle_preview(at, minute) {
            self.playback_generation = self.playback_generation.wrapping_add(1);
            self.apply_curve_preview_at(at, cx);
        } else {
            self.playback_generation = self.playback_generation.wrapping_add(1);
            self.clear_curve_preview_at_daemon(cx);
        }
        cx.notify();
    }

    /// Starts compressed 24-hour playback (#59) or stops it when already
    /// playing. Each `cx.spawn` timer firing re-validates the generation so
    /// an interrupted run's in-flight steps never apply.
    fn toggle_curve_playback(&mut self, cx: &mut Context<Self>) {
        if self.curve_preview.is_playing() {
            self.exit_curve_preview(cx);
            cx.notify();
            return;
        }
        let base_schedule = self
            .shared
            .read(cx)
            .config
            .as_ref()
            .map(|c| c.schedule.clone())
            .unwrap_or_default();
        let utc_offset = lumos_win32::local_utc_offset_seconds();
        let curve = sample_schedule_curve_24h(&base_schedule, Utc::now(), utc_offset, 60);
        let first = self.curve_preview.start_playback(curve.local_midnight_utc);
        self.playback_generation = self.playback_generation.wrapping_add(1);
        let generation = self.playback_generation;
        self.apply_curve_preview_at(first, cx);

        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(PLAYBACK_STEP_INTERVAL).await;
                let alive = this
                    .update(cx, |this, cx| {
                        // Tracker-active check before every step send: a
                        // daemon-side clear syncs into the tracker (see
                        // `sync_curve_preview_with_daemon`), and a dead
                        // tracker must never resurrect the preview.
                        if this.playback_generation != generation
                            || !this.curve_preview.is_active()
                            || !this.curve_preview.is_playing()
                        {
                            return false;
                        }
                        match this.curve_preview.advance_playback() {
                            Some(at) => {
                                this.apply_curve_preview_at(at, cx);
                                cx.notify();
                                true
                            }
                            None => {
                                // Final step reached: playback finished, the
                                // daemon preview is already on the last step;
                                // restore the live target now.
                                this.playback_generation = this.playback_generation.wrapping_add(1);
                                this.clear_curve_preview_at_daemon(cx);
                                cx.notify();
                                false
                            }
                        }
                    })
                    .unwrap_or(false);
                if !alive {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    fn begin_curve_drag(&mut self, target: CurveDragTarget, y_frac: f32, cx: &mut Context<Self>) {
        let base_schedule = self
            .shared
            .read(cx)
            .config
            .as_ref()
            .map(|c| c.schedule.clone())
            .unwrap_or_default();
        self.curve_edit_layer = if target.is_kelvin() {
            CurveEditLayer::Temperature
        } else {
            CurveEditLayer::Brightness
        };
        self.curve_drag.begin_drag(target, &base_schedule);
        self.curve_drag.update_y_frac(y_frac);
        self.local_feedback = None;
        cx.notify();
    }

    fn update_curve_drag_y(&mut self, y_frac: f32, cx: &mut Context<Self>) {
        if !self.curve_drag.is_active() {
            return;
        }
        self.curve_drag.update_y_frac(y_frac);
        cx.notify();
    }

    fn commit_curve_drag(&mut self, cx: &mut Context<Self>) {
        let preview = self.curve_drag.active_preview();
        let Some(patch) = self.curve_drag.release() else {
            cx.notify();
            return;
        };

        if let Some((target, value)) = preview {
            self.shared.update(cx, |s, _| {
                if let Some(cfg) = s.config.as_mut() {
                    match target {
                        CurveDragTarget::DayKelvin => cfg.schedule.day_kelvin = value,
                        CurveDragTarget::NightKelvin => cfg.schedule.night_kelvin = value,
                        CurveDragTarget::DayBrightness => {
                            cfg.schedule.day_brightness = value.min(100) as u8;
                        }
                        CurveDragTarget::NightBrightness => {
                            cfg.schedule.night_brightness = value.min(100) as u8;
                        }
                    }
                }
            });
        }
        self.send_config_patch(patch, cx);
    }

    fn render_header(
        &self,
        connection: &ConnectionState,
        status: Option<&DaemonStatus>,
        config: Option<&LumosConfig>,
        uac_in_progress: bool,
        hdr_setup_notice: Option<&str>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (pill_text, tone) = match (connection, status) {
            (ConnectionState::Disconnected(_), None) => {
                ("Daemon Offline".to_owned(), StatusTone::Paused)
            }
            (ConnectionState::Connecting, None) => {
                ("Connecting...".to_owned(), StatusTone::Override)
            }
            (_, Some(st)) => format_status_pill(st),
            (_, None) => ("Connecting...".to_owned(), StatusTone::Override),
        };

        let active_kelvin = status
            .and_then(|s| s.monitors.first().map(|m| m.current_kelvin as u16))
            .unwrap_or(6500);
        let dot_color = match tone {
            StatusTone::ActiveWarm => theme::accent_warm(),
            StatusTone::ActiveCool => theme::accent_cool(),
            StatusTone::Override => theme::kelvin_indicator_color(active_kelvin),
            StatusTone::Paused => theme::status_alert(),
        };

        let paused = status.is_some_and(is_status_paused);
        let can_return_to_auto = status
            .is_some_and(|s| is_status_paused(s) || s.active_source != OverrideSource::Scheduled);
        let phase_label = status.map_or("Waiting for daemon", |s| {
            format_solar_phase_label(s.solar_phase)
        });
        let override_source =
            status.map_or_else(|| "offline".to_owned(), |s| s.active_source.label());
        let mode = config.map(|c| c.schedule.mode);
        let countdown = status.map_or_else(
            || match connection {
                ConnectionState::Disconnected(err) => err.clone(),
                _ => "Connecting to Lumos daemon...".to_owned(),
            },
            |s| format_solar_countdown_at(s.next_event.as_ref(), mode, Utc::now()),
        );
        // Mean solar time from longitude (#59): shown only when known.
        let solar_time =
            config.and_then(|c| format_solar_time_at(Utc::now(), c.schedule.longitude));

        let (retry_style, retry_border) = icon_surface_variant(false, cx);
        let (pause_style, pause_border) = icon_surface_variant(paused, cx);
        let (auto_style, auto_border) = pill_button_variant(false, Some(theme::accent_cool()), cx);

        let needs_hdr_setup = status.is_some_and(should_show_hdr_setup_banner);

        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .px(theme::space_16())
            .py(theme::space_12())
            .bg(theme::bg_card())
            .border_b_1()
            .border_color(theme::border_hairline())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(theme::space_12())
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(theme::space_4())
                            .min_w_0()
                            .flex_1()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .flex_wrap()
                                    .gap(theme::space_8())
                                    .child(
                                        div()
                                            .px(px(10.0))
                                            .py(theme::space_4())
                                            .rounded(theme::radius_pill())
                                            .bg(theme::bg_elevated())
                                            .border_1()
                                            .border_color(theme::border_hairline())
                                            .flex()
                                            .items_center()
                                            .gap(px(6.0))
                                            .child(
                                                div()
                                                    .size(px(7.0))
                                                    .rounded(theme::radius_pill())
                                                    .bg(dot_color),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_semibold()
                                                    .text_color(theme::text_primary())
                                                    .child(SharedString::from(pill_text)),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .px(theme::space_8())
                                            .py(theme::space_4())
                                            .rounded(theme::radius_small())
                                            .bg(theme::bg_elevated())
                                            .border_1()
                                            .border_color(theme::border_hairline())
                                            .text_xs()
                                            .text_color(theme::text_secondary())
                                            .child(format!("Override Source: {override_source}")),
                                    ),
                            )
                            // Status subline (#103): kelvin + solar metadata
                            // with tabular numerals so values align while
                            // they tick.
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .flex_wrap()
                                    .gap(theme::space_4())
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_semibold()
                                            .text_color(
                                                theme::kelvin_indicator_color(active_kelvin),
                                            )
                                            .font_features(theme::tabular_figures())
                                            .child(format!("{active_kelvin}K")),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme::text_secondary())
                                            .child(format!("• {phase_label}")),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme::text_muted())
                                            .font_features(theme::tabular_figures())
                                            .truncate()
                                            .child(format!("• {countdown}")),
                                    )
                                    .when_some(solar_time.as_ref(), |this, solar| {
                                        this.child(
                                            div()
                                                .text_xs()
                                                .text_color(theme::text_secondary())
                                                .font_features(theme::tabular_figures())
                                                .child(format!("• Solar {solar}")),
                                        )
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(theme::space_4())
                            .when(
                                matches!(connection, ConnectionState::Disconnected(_)),
                                |this| {
                                    this.child(
                                        Button::new("dash-retry-connect")
                                            .compact()
                                            .small()
                                            .custom(retry_style)
                                            .border_1()
                                            .border_color(retry_border)
                                            .label("Retry")
                                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                                this.shared.read(cx).reconnect_now();
                                                cx.notify();
                                            })),
                                    )
                                },
                            )
                            .child(
                                Button::new("dash-pause-toggle")
                                    .compact()
                                    .small()
                                    .custom(pause_style)
                                    .border_1()
                                    .border_color(pause_border)
                                    .icon(if paused {
                                        IconName::Play
                                    } else {
                                        IconName::Pause
                                    })
                                    .label(if paused { "Resume" } else { "Pause" })
                                    .disabled(status.is_none())
                                    .on_click(cx.listener(|this, _ev, _window, cx| {
                                        this.on_toggle_pause(cx);
                                    })),
                            )
                            .child(
                                Button::new("dash-return-auto")
                                    .compact()
                                    .small()
                                    .custom(auto_style)
                                    .border_1()
                                    .border_color(auto_border)
                                    .icon(IconName::RotateCw)
                                    .label("Return to Auto")
                                    .disabled(!can_return_to_auto)
                                    .on_click(cx.listener(|this, _ev, _window, cx| {
                                        this.on_return_to_auto(cx);
                                    })),
                            ),
                    ),
            )
            .when(needs_hdr_setup, |this| {
                let msg = hdr_setup_notice
                    .unwrap_or("HDR/ACM active: install MHC2 color profiles for accurate dimming & temperature.")
                    .to_owned();
                let (btn_style, btn_border) =
                    pill_button_variant(false, Some(theme::accent_warm()), cx);
                this.child(
                    div()
                        .px(theme::space_12())
                        .py(px(7.0))
                        .rounded(theme::radius_small())
                        .bg(theme::bg_elevated())
                        .border_1()
                        .border_color(theme::accent_warm().opacity(0.45))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .min_w_0()
                                .flex_1()
                                .child(
                                    Icon::new(IconName::TriangleAlert)
                                        .size(px(13.0))
                                        .text_color(theme::accent_warm()),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme::text_primary())
                                        .truncate()
                                        .child(SharedString::from(msg)),
                                ),
                        )
                        .child(
                            Button::new("dash-hdr-setup-btn")
                                .compact()
                                .xsmall()
                                .custom(btn_style)
                                .border_1()
                                .border_color(btn_border)
                                .label(if uac_in_progress {
                                    "Authorizing..."
                                } else {
                                    "Setup HDR"
                                })
                                .disabled(uac_in_progress)
                                .on_click(cx.listener(|this, _ev, _window, cx| {
                                    this.on_setup_hdr(cx);
                                })),
                        ),
                )
            })
    }

    /// Renders one sidebar navigation row. Row shades come from the
    /// tokenized triples (`pill_button_variant`): the active row rests on
    /// the active surface with an accent border, inactive rows rest one
    /// step below in quiet secondary text — no hand-rolled variants (#103).
    fn render_nav_button(&self, tab: DashboardTab, cx: &mut Context<Self>) -> Button {
        let selected = self.active_tab == tab;
        let (style, border) = pill_button_variant(selected, Some(theme::accent_cool()), cx);
        let button = Button::new(tab.id())
            .w_full()
            .small()
            .custom(style)
            .border_1()
            .border_color(border)
            .icon(tab.icon())
            .on_click(cx.listener(move |this, _ev, _window, cx| {
                this.select_tab(tab, cx);
            }));
        if self.sidebar_collapsed {
            // Icon rail: no visible label, so the tooltip + accessible
            // name carry the destination (DESIGN.md §2 collapse).
            button
                .justify_center()
                .accessibility_label(tab.label())
                .tooltip(tab.label())
        } else {
            button.justify_start().label(tab.label())
        }
    }

    fn toggle_sidebar_collapsed(&mut self, cx: &mut Context<Self>) {
        self.sidebar_collapsed = !self.sidebar_collapsed;
        cx.notify();
    }

    fn render_sidebar(
        &self,
        status: Option<&DaemonStatus>,
        gamma_status: GammaRangeStatus,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let monitor_count = status.map_or(0, |s| s.monitors.len());
        let unlocked =
            gamma_status.is_unlocked() || status.is_some_and(|s| s.extended_gamma_unlocked);
        let active_profile = status.and_then(active_profile_name);
        let workspace_label = active_profile.as_deref().unwrap_or("Display workspace");
        let footer_detail = if unlocked {
            "Extended Gamma unlocked"
        } else {
            "Extended Gamma locked"
        };
        let gamma_color = if unlocked {
            theme::status_green()
        } else {
            theme::accent_warm()
        };
        let status_dot = match status {
            None => theme::text_muted(),
            Some(s) if is_status_paused(s) => theme::status_alert(),
            Some(s) if s.active_source != OverrideSource::Scheduled => theme::accent_warm(),
            Some(_) => theme::status_green(),
        };

        // Build the grouped rows eagerly: `render_nav_button` needs
        // `&mut Context`, which cannot be reborrowed inside nested
        // iterator closures.
        let nav_groups: Vec<_> = DashboardTab::GROUPS
            .iter()
            .map(|(label, tabs)| {
                let buttons: Vec<_> = tabs
                    .iter()
                    .map(|tab| self.render_nav_button(*tab, cx))
                    .collect();
                (*label, buttons)
            })
            .collect();

        let collapsed = self.sidebar_collapsed;
        let (toggle_style, toggle_border) = icon_surface_variant(collapsed, cx);
        div()
            .w(px(if collapsed { 64.0 } else { 220.0 }))
            .flex_shrink_0()
            .h_full()
            .bg(theme::bg_card())
            .border_r_1()
            .border_color(theme::border_hairline())
            .px(theme::space_12())
            .py(theme::space_16())
            .flex()
            .flex_col()
            .gap(theme::space_16())
            .child(
                Button::new("dash-sidebar-collapse-toggle")
                    .compact()
                    .small()
                    .custom(toggle_style)
                    .border_1()
                    .border_color(toggle_border)
                    .icon(if collapsed {
                        IconName::PanelLeftOpen
                    } else {
                        IconName::PanelLeftClose
                    })
                    .accessibility_label(if collapsed {
                        "Expand sidebar"
                    } else {
                        "Collapse sidebar"
                    })
                    .tooltip(if collapsed {
                        "Expand sidebar"
                    } else {
                        "Collapse sidebar"
                    })
                    .on_click(cx.listener(|this, _ev, _window, cx| {
                        this.toggle_sidebar_collapsed(cx);
                    })),
            )
            // Grouped navigation (DESIGN.md §2/§4): quiet uppercase group
            // labels separated by whitespace, not cards. In the collapsed
            // rail the group headings and footer text drop away, but every
            // tab stays reachable by its icon (tooltip + accessible name).
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .gap(theme::space_16())
                    .children(nav_groups.into_iter().map(|(label, buttons)| {
                        div()
                            .flex()
                            .flex_col()
                            .gap(theme::space_4())
                            .when(!collapsed, |this| {
                                this.child(
                                    div()
                                        .px(theme::space_8())
                                        .text_size(theme::type_section_label())
                                        .font_semibold()
                                        .text_color(theme::text_muted())
                                        .child(label),
                                )
                            })
                            .children(buttons)
                    })),
            )
            // Profile / workspace footer (DESIGN.md §5): visually
            // secondary, anchored to the sidebar bottom by justify_between.
            .child(
                div()
                    .p(theme::space_12())
                    .rounded(theme::radius_small())
                    .bg(theme::bg_elevated())
                    .border_1()
                    .border_color(theme::border_hairline())
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(theme::space_8())
                            .child(
                                div()
                                    .size(px(28.0))
                                    .flex_shrink_0()
                                    .rounded(theme::radius_pill())
                                    .bg(theme::bg_active_surface())
                                    .border_1()
                                    .border_color(theme::border_strong())
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(
                                        Icon::new(IconName::Sun)
                                            .size(px(13.0))
                                            .text_color(theme::accent_warm()),
                                    ),
                            )
                            // The workspace label is text the lone status dot
                            // would otherwise be color-only without; hide both
                            // together in the collapsed rail.
                            .when(!collapsed, |this| {
                                this.child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .min_w_0()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_semibold()
                                                .text_color(theme::text_primary())
                                                .truncate()
                                                .child("Lumos"),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(theme::text_secondary())
                                                .truncate()
                                                .child(SharedString::from(
                                                    workspace_label.to_owned(),
                                                )),
                                        ),
                                )
                            })
                            .when(!collapsed, |this| {
                                this.child(
                                    div()
                                        .ml_auto()
                                        .size(px(7.0))
                                        .flex_shrink_0()
                                        .rounded(theme::radius_pill())
                                        .bg(status_dot),
                                )
                            }),
                    )
                    .when(!collapsed, |this| {
                        this.child(
                            div()
                                .flex()
                                .items_center()
                                .gap(theme::space_4())
                                .child(
                                    div()
                                        .size(px(6.0))
                                        .flex_shrink_0()
                                        .rounded(theme::radius_pill())
                                        .bg(gamma_color),
                                )
                                .child(div().text_xs().text_color(theme::text_muted()).child(
                                    format!("{monitor_count} monitor(s) · {footer_detail}"),
                                )),
                        )
                    }),
            )
    }

    fn render_schedule_tab(
        &self,
        config: Option<&LumosConfig>,
        status: Option<&DaemonStatus>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let base_schedule = config.map(|c| c.schedule.clone()).unwrap_or_default();
        let preview_schedule = self.curve_drag.apply_preview(&base_schedule);
        let utc_offset = lumos_win32::local_utc_offset_seconds();
        let now = Utc::now();
        let local_now = now + ChronoDuration::seconds(i64::from(utc_offset));
        let now_hhmm = local_now.format("%H:%M").to_string();
        let curve = sample_schedule_curve_24h(&preview_schedule, now, utc_offset, 5);

        let (temp_layer_style, temp_layer_border) = pill_button_variant(
            self.curve_edit_layer == CurveEditLayer::Temperature,
            Some(theme::accent_cool()),
            cx,
        );
        let (bright_layer_style, bright_layer_border) = pill_button_variant(
            self.curve_edit_layer == CurveEditLayer::Brightness,
            Some(theme::status_green()),
            cx,
        );

        let schedule_mode = base_schedule.mode;
        let (solar_style, solar_border) =
            pill_button_variant(schedule_mode == ScheduleMode::Solar, None, cx);
        let (manual_style, manual_border) =
            pill_button_variant(schedule_mode == ScheduleMode::Manual, None, cx);
        let (static_style, static_border) =
            pill_button_variant(schedule_mode == ScheduleMode::Static, None, cx);
        let (apply_style, apply_border) = icon_surface_variant(false, cx);
        let (search_style, search_border) = icon_surface_variant(false, cx);
        let (apply_manual_style, apply_manual_border) = icon_surface_variant(false, cx);
        let (apply_trans_style, apply_trans_border) = icon_surface_variant(false, cx);
        let (apply_levels_style, apply_levels_border) = icon_surface_variant(false, cx);

        let (play_style, play_border) = pill_button_variant(
            self.curve_preview.is_playing(),
            Some(theme::accent_cool()),
            cx,
        );
        let preview_badge = self.curve_preview.badge_label();
        let playback_playing = self.curve_preview.is_playing();

        let active_drag = self.curve_drag.active_preview();
        let drag_caption = match active_drag {
            Some((target, val)) => {
                let unit = if target.is_kelvin() { "K" } else { "%" };
                format!(
                    "Adjusting {}: {}{} (release mouse button to save)",
                    target.label(),
                    val,
                    unit
                )
            }
            None => "Drag Day or Night handles vertically to adjust Color Temperature & Brightness (commits on release) · Click the curve to preview that time of day".to_owned(),
        };

        let resolved_seconds = preview_schedule.resolved_transition_seconds();
        let ramp_label = if resolved_seconds >= 60 {
            format!("{}m ramp", resolved_seconds / 60)
        } else {
            format!("{resolved_seconds}s ramp")
        };
        let solar_summary = match preview_schedule.mode {
            ScheduleMode::Static => "Static 24/7 Target".to_owned(),
            _ => match (&curve.sunrise_label, &curve.sunset_label) {
                (Some(sr), Some(ss)) => {
                    let fb = if curve.used_manual_fallback {
                        " (fallback)"
                    } else {
                        ""
                    };
                    format!("Sunrise {sr} • Sunset {ss}{fb} • {ramp_label}")
                }
                _ => format!(
                    "{} • {ramp_label}",
                    format_solar_phase_label(curve.now_phase)
                ),
            },
        };

        // Ambient Light (ALS) card values (#87): config mode drives the
        // pills; daemon status drives availability + live lux.
        let als_cfg = config.map(|c| c.als.clone()).unwrap_or_default();
        let als_status = status.and_then(|s| s.als.as_ref());
        let als_summary = als_status_line(als_status);
        let als_mode = als_cfg.mode;
        let (als_off_style, als_off_border) =
            pill_button_variant(als_mode == AlsMode::Off, None, cx);
        let (als_display_style, als_display_border) =
            pill_button_variant(als_mode == AlsMode::Display, Some(theme::accent_cool()), cx);
        let (als_auto_style, als_auto_border) =
            pill_button_variant(als_mode == AlsMode::Auto, Some(theme::accent_warm()), cx);
        let (als_apply_style, als_apply_border) = icon_surface_variant(false, cx);
        let als_advisory = als_mode == AlsMode::Auto;
        let als_card = div()
            .p(theme::space_16())
            .rounded(theme::radius_card())
            .bg(theme::bg_card())
            .border_1()
            .border_color(theme::border_hairline())
            .flex()
            .flex_col()
            .gap(theme::space_12())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(theme::space_4())
                    .child(
                        div()
                            .text_xs()
                            .font_semibold()
                            .text_color(theme::text_primary())
                            .child("Ambient Light"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme::text_muted())
                            .child(SharedString::from(als_summary)),
                    ),
            )
            .when(als_advisory, |this| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(theme::text_muted())
                        .child("Note: Windows adaptive brightness must be off for Lumos-driven Monitors — Windows and Lumos would otherwise fight over brightness. Lumos cannot detect this setting."),
                )
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(theme::space_8())
                    .child(
                        Button::new("dash-als-off")
                            .compact()
                            .xsmall()
                            .custom(als_off_style)
                            .border_1()
                            .border_color(als_off_border)
                            .label("Off")
                            .disabled(config.is_none())
                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                this.apply_als_mode(AlsMode::Off, cx);
                            })),
                    )
                    .child(
                        Button::new("dash-als-display")
                            .compact()
                            .xsmall()
                            .custom(als_display_style)
                            .border_1()
                            .border_color(als_display_border)
                            .label("Display")
                            .disabled(config.is_none())
                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                this.apply_als_mode(AlsMode::Display, cx);
                            })),
                    )
                    .child(
                        Button::new("dash-als-auto")
                            .compact()
                            .xsmall()
                            .custom(als_auto_style)
                            .border_1()
                            .border_color(als_auto_border)
                            .label("Auto")
                            .disabled(config.is_none())
                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                this.apply_als_mode(AlsMode::Auto, cx);
                            })),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_end()
                    .gap(theme::space_8())
                    .child(labeled_input_field(
                        "Smoothing seconds (1–300)",
                        &self.als_smoothing_input,
                        None,
                    ))
                    .child(labeled_input_field(
                        "Stale timeout seconds (10–3600)",
                        &self.als_stale_input,
                        None,
                    ))
                    .child(
                        Button::new("dash-apply-als-durations")
                            .compact()
                            .small()
                            .custom(als_apply_style)
                            .border_1()
                            .border_color(als_apply_border)
                            .label("Apply ALS")
                            .disabled(config.is_none())
                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                this.on_apply_als_durations(cx);
                            })),
                    ),
            )
            .when_some(self.als_error.as_ref(), |this, err| {
                this.child(inline_alert(err, true))
            });

        // Smart Lighting card (#92, FR-19): master enable, target rows
        // (enable/remove/edit + live status), add-target draft, Hue
        // pairing flow, and the per-light editor. Secrets are never
        // rendered: Hue tokens read as <redacted> (the UI config never
        // carries them), webhook secrets show only as "blank = keep".
        let sl_cfg = config.map(|c| c.smart_lighting.clone()).unwrap_or_default();
        let sl_status = status.map(|s| s.smart_lighting.clone()).unwrap_or_default();
        let sl_summary = smart_lighting_summary_line(&sl_status);
        let sl_on = sl_cfg.enabled;
        let (sl_on_style, sl_on_border) =
            pill_button_variant(sl_on, Some(theme::accent_warm()), cx);
        let (sl_off_style, sl_off_border) = pill_button_variant(!sl_on, None, cx);
        let (sl_btn_style, sl_btn_border) = icon_surface_variant(false, cx);
        let mut sl_card = div()
            .p(theme::space_16())
            .rounded(theme::radius_card())
            .bg(theme::bg_card())
            .border_1()
            .border_color(theme::border_hairline())
            .flex()
            .flex_col()
            .gap(theme::space_12())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(theme::space_4())
                    .child(
                        div()
                            .text_xs()
                            .font_semibold()
                            .text_color(theme::text_primary())
                            .child("Smart Lighting"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme::text_muted())
                            .child(SharedString::from(sl_summary)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(theme::space_8())
                    .child(
                        Button::new("dash-sl-on")
                            .compact()
                            .xsmall()
                            .custom(sl_on_style)
                            .border_1()
                            .border_color(sl_on_border)
                            .label("On")
                            .disabled(config.is_none())
                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                this.apply_sl_master_enabled(true, cx);
                            })),
                    )
                    .child(
                        Button::new("dash-sl-off")
                            .compact()
                            .xsmall()
                            .custom(sl_off_style)
                            .border_1()
                            .border_color(sl_off_border)
                            .label("Off")
                            .disabled(config.is_none())
                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                this.apply_sl_master_enabled(false, cx);
                            })),
                    )
                    .child(
                        Button::new("dash-sl-sync")
                            .compact()
                            .xsmall()
                            .custom(sl_btn_style)
                            .border_1()
                            .border_color(sl_btn_border)
                            .label("Sync now")
                            .disabled(config.is_none() || !sl_on)
                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                this.on_sl_sync(cx);
                            })),
                    ),
            );
        // Per-target rows from config (status augments when the worker
        // is running; while off, config state is the whole picture).
        for (idx, (name, target)) in sl_cfg.targets.iter().enumerate() {
            let kind = match target {
                SmartTargetConfig::Hue(_) => "hue",
                SmartTargetConfig::Wled(_) => "wled",
                SmartTargetConfig::Webhook(_) => "webhook",
            };
            let enabled = target.enabled();
            let secret_note = match target {
                SmartTargetConfig::Hue(_) => format!("token {}", smart_secret_label(true)),
                SmartTargetConfig::Webhook(_) => "secret: blank on edit = keep".to_owned(),
                SmartTargetConfig::Wled(_) => "no secret".to_owned(),
            };
            let status_line = sl_status
                .targets
                .iter()
                .find(|t| &t.name == name)
                .map_or_else(
                    || format!("{name} ({kind}) · no live status (worker off or idle)"),
                    smart_target_status_line,
                );
            let (name_r, name_t) = (name.clone(), name.clone());
            let (name_x, name_ed) = (name.clone(), name.clone());
            let is_hue = matches!(target, SmartTargetConfig::Hue(_));
            let mut row = div()
                .flex()
                .flex_col()
                .gap(theme::space_4())
                .child(
                    div()
                        .text_xs()
                        .text_color(theme::text_muted())
                        .child(SharedString::from(status_line)),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme::text_muted())
                        .child(secret_note),
                );
            let mut buttons = div().flex().items_center().gap(theme::space_8());
            buttons = buttons.child(
                Button::new(("dash-sl-toggle", idx))
                    .compact()
                    .xsmall()
                    .custom(icon_surface_variant(false, cx).0)
                    .border_1()
                    .border_color(sl_btn_border)
                    .label(if enabled { "Disable" } else { "Enable" })
                    .disabled(config.is_none())
                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                        this.on_sl_toggle_target(&name_t, cx);
                    })),
            );
            if !matches!(target, SmartTargetConfig::Webhook(_)) {
                let light_id = match target {
                    SmartTargetConfig::Hue(t) => t.lights.first().map(|l| l.id.clone()),
                    SmartTargetConfig::Wled(t) => Some(t.light.id.clone()),
                    SmartTargetConfig::Webhook(_) => None,
                };
                buttons = buttons.child(
                    Button::new(("dash-sl-edit", idx))
                        .compact()
                        .xsmall()
                        .custom(icon_surface_variant(false, cx).0)
                        .border_1()
                        .border_color(sl_btn_border)
                        .label("Edit lights")
                        .disabled(config.is_none())
                        .on_click(cx.listener(move |this, _ev, window, cx| {
                            this.on_sl_select_editor(
                                &name_ed,
                                light_id.as_deref().unwrap_or_default(),
                                window,
                                cx,
                            );
                        })),
                );
            }
            if is_hue {
                buttons = buttons.child(
                    Button::new(("dash-sl-refresh", idx))
                        .compact()
                        .xsmall()
                        .custom(icon_surface_variant(false, cx).0)
                        .border_1()
                        .border_color(sl_btn_border)
                        .label("Refresh lights")
                        .disabled(config.is_none())
                        .on_click(cx.listener(move |this, _ev, _window, cx| {
                            this.on_sl_refresh_lights(&name_r, cx);
                        })),
                );
            }
            buttons = buttons.child(
                Button::new(("dash-sl-remove", idx))
                    .compact()
                    .xsmall()
                    .custom(icon_surface_variant(false, cx).0)
                    .border_1()
                    .border_color(sl_btn_border)
                    .label("Remove")
                    .disabled(config.is_none())
                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                        this.on_sl_remove_target(&name_x, cx);
                    })),
            );
            row = row.child(buttons);
            sl_card = sl_card.child(row);
        }
        if sl_cfg.targets.is_empty() {
            sl_card = sl_card.child(
                div()
                    .text_xs()
                    .text_color(theme::text_muted())
                    .child("No smart-lighting targets yet. Add a webhook/WLED target below or pair a Hue Bridge."),
            );
        }
        // Per-light editor for the selected target (#92).
        if let Some(editor_name) = self.sl_editor_target.clone()
            && let Some(editor_target) = sl_cfg.targets.get(&editor_name).cloned()
        {
            let editor_light_id = self.sl_editor_light.clone().unwrap_or_default();
            let current_light: Option<SmartLightConfig> = match &editor_target {
                SmartTargetConfig::Hue(t) => t
                    .lights
                    .iter()
                    .find(|l| l.id == editor_light_id)
                    .cloned()
                    .or_else(|| {
                        Some(SmartLightConfig {
                            id: editor_light_id.clone(),
                            ..Default::default()
                        })
                    }),
                SmartTargetConfig::Wled(t) => Some(t.light.clone()),
                SmartTargetConfig::Webhook(_) => None,
            };
            let mut editor = div().flex().flex_col().gap(theme::space_8()).child(
                div()
                    .text_xs()
                    .font_semibold()
                    .text_color(theme::text_primary())
                    .child(SharedString::from(format!("Editing {editor_name} lights"))),
            );
            // Light selector buttons (Hue: reported lights when known,
            // else configured selection; WLED: the implicit device).
            let mut selector = div().flex().items_center().gap(theme::space_8());
            match &editor_target {
                SmartTargetConfig::Hue(t) => {
                    let reported = sl_status
                        .targets
                        .iter()
                        .find(|s| s.name == editor_name)
                        .map(|s| s.hue_lights.clone())
                        .filter(|lights| !lights.is_empty());
                    let ids: Vec<(String, String, bool)> = match reported {
                        Some(lights) => lights
                            .iter()
                            .map(|l| {
                                (
                                    l.id.clone(),
                                    if l.name.trim().is_empty() {
                                        l.id.clone()
                                    } else {
                                        l.name.clone()
                                    },
                                    l.selected,
                                )
                            })
                            .collect(),
                        None => t
                            .lights
                            .iter()
                            .map(|l| (l.id.clone(), l.id.clone(), l.enabled))
                            .collect(),
                    };
                    if ids.is_empty() {
                        selector = selector
                            .child(div().text_xs().text_color(theme::text_muted()).child(
                            "No lights reported yet — enable Smart Lighting, then Refresh lights.",
                        ));
                    }
                    for (lidx, (id, label, selected)) in ids.into_iter().enumerate() {
                        let (n_e, id_b) = (editor_name.clone(), id.clone());
                        let (style, border) = pill_button_variant(editor_light_id == id, None, cx);
                        selector = selector.child(
                            Button::new(("dash-sl-light", lidx))
                                .compact()
                                .xsmall()
                                .custom(style)
                                .border_1()
                                .border_color(border)
                                .label(if selected {
                                    format!("{label} ✓")
                                } else {
                                    label
                                })
                                .on_click(cx.listener(move |this, _ev, window, cx| {
                                    this.on_sl_select_editor(&n_e, &id_b, window, cx);
                                })),
                        );
                    }
                }
                SmartTargetConfig::Wled(_) => {
                    selector = selector.child(
                        div()
                            .text_xs()
                            .text_color(theme::text_muted())
                            .child("Device"),
                    );
                }
                SmartTargetConfig::Webhook(_) => {}
            }
            editor = editor.child(selector);
            if matches!(
                editor_target,
                SmartTargetConfig::Webhook(_) | SmartTargetConfig::Wled(_)
            ) {
                let is_webhook = matches!(editor_target, SmartTargetConfig::Webhook(_));
                let mut endpoint_row =
                    div()
                        .flex()
                        .items_end()
                        .gap(theme::space_8())
                        .child(labeled_input_field(
                            if is_webhook {
                                "Webhook URL"
                            } else {
                                "WLED host"
                            },
                            &self.sl_edit_endpoint_input,
                            None,
                        ));
                if is_webhook {
                    endpoint_row = endpoint_row.child(labeled_input_field(
                        "Bearer secret (blank = keep)",
                        &self.sl_edit_secret_input,
                        None,
                    ));
                }
                endpoint_row = endpoint_row.child(
                    Button::new("dash-sl-apply-endpoint")
                        .compact()
                        .small()
                        .custom(icon_surface_variant(false, cx).0)
                        .border_1()
                        .border_color(sl_btn_border)
                        .label("Apply endpoint")
                        .disabled(config.is_none())
                        .on_click(cx.listener(|this, _ev, window, cx| {
                            this.on_sl_apply_endpoint(window, cx);
                        })),
                );
                editor = editor.child(endpoint_row);
            }
            if let Some(light) = current_light {
                let (n_inc, lid_inc) = (editor_name.clone(), editor_light_id.clone());
                let included = match &editor_target {
                    SmartTargetConfig::Hue(t) => t
                        .lights
                        .iter()
                        .any(|l| l.id == editor_light_id && l.enabled),
                    _ => light.enabled,
                };
                let mut toggles = div().flex().items_center().gap(theme::space_8());
                if matches!(editor_target, SmartTargetConfig::Hue(_)) {
                    toggles = toggles.child(
                        Button::new("dash-sl-light-include")
                            .compact()
                            .xsmall()
                            .custom(icon_surface_variant(false, cx).0)
                            .border_1()
                            .border_color(sl_btn_border)
                            .label(if included {
                                "Included — click to exclude"
                            } else {
                                "Excluded — click to include"
                            })
                            .disabled(config.is_none())
                            .on_click(cx.listener(move |this, _ev, _window, cx| {
                                this.on_sl_toggle_light_inclusion(&n_inc, &lid_inc, cx);
                            })),
                    );
                }
                toggles = toggles
                    .child(
                        Button::new("dash-sl-light-enabled")
                            .compact()
                            .xsmall()
                            .custom(icon_surface_variant(false, cx).0)
                            .border_1()
                            .border_color(sl_btn_border)
                            .label(if light.enabled {
                                "Light on — click to disable"
                            } else {
                                "Light off — click to enable"
                            })
                            .disabled(config.is_none())
                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                this.on_sl_apply_light_options(|l| l.enabled = !l.enabled, cx);
                            })),
                    )
                    .child(
                        Button::new("dash-sl-light-dusk")
                            .compact()
                            .xsmall()
                            .custom(icon_surface_variant(false, cx).0)
                            .border_1()
                            .border_color(sl_btn_border)
                            .label(if light.dusk_to_dawn {
                                "Dusk-to-dawn on"
                            } else {
                                "Dusk-to-dawn off"
                            })
                            .disabled(config.is_none())
                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                this.on_sl_apply_light_options(
                                    |l| l.dusk_to_dawn = !l.dusk_to_dawn,
                                    cx,
                                );
                            })),
                    );
                editor = editor.child(toggles);
                editor = editor.child(
                    div()
                        .flex()
                        .items_end()
                        .gap(theme::space_8())
                        .child(labeled_input_field(
                            "Recalibration min % (0–100)",
                            &self.sl_recal_min_input,
                            None,
                        ))
                        .child(labeled_input_field(
                            "Recalibration max % (0–100)",
                            &self.sl_recal_max_input,
                            None,
                        ))
                        .child(
                            Button::new("dash-sl-apply-recal")
                                .compact()
                                .small()
                                .custom(icon_surface_variant(false, cx).0)
                                .border_1()
                                .border_color(sl_btn_border)
                                .label("Apply recalibration")
                                .disabled(config.is_none())
                                .on_click(cx.listener(|this, _ev, _window, cx| {
                                    this.on_sl_apply_recalibration(cx);
                                })),
                        ),
                );
            }
            sl_card = sl_card.child(editor);
        }
        // Add-target draft (#92).
        let (sl_wh_style, sl_wh_border) = pill_button_variant(self.sl_kind_webhook, None, cx);
        let (sl_wl_style, sl_wl_border) = pill_button_variant(!self.sl_kind_webhook, None, cx);
        let mut add_section = div()
            .flex()
            .flex_col()
            .gap(theme::space_8())
            .child(
                div()
                    .text_xs()
                    .font_semibold()
                    .text_color(theme::text_primary())
                    .child("Add webhook / WLED target"),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(theme::space_8())
                    .child(
                        Button::new("dash-sl-kind-webhook")
                            .compact()
                            .xsmall()
                            .custom(sl_wh_style)
                            .border_1()
                            .border_color(sl_wh_border)
                            .label("Webhook")
                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                this.sl_kind_webhook = true;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("dash-sl-kind-wled")
                            .compact()
                            .xsmall()
                            .custom(sl_wl_style)
                            .border_1()
                            .border_color(sl_wl_border)
                            .label("WLED")
                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                this.sl_kind_webhook = false;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_end()
                    .gap(theme::space_8())
                    .child(labeled_input_field(
                        "Target name",
                        &self.sl_name_input,
                        None,
                    ))
                    .child(labeled_input_field(
                        "Endpoint (LAN URL or host)",
                        &self.sl_endpoint_input,
                        None,
                    )),
            );
        if self.sl_kind_webhook {
            add_section = add_section.child(labeled_input_field(
                "Bearer secret (optional; never shown back)",
                &self.sl_secret_input,
                None,
            ));
        }
        add_section = add_section.child(
            Button::new("dash-sl-add")
                .compact()
                .small()
                .custom(icon_surface_variant(false, cx).0)
                .border_1()
                .border_color(sl_btn_border)
                .label("Add target")
                .disabled(config.is_none())
                .on_click(cx.listener(|this, _ev, window, cx| {
                    this.on_sl_add_target(window, cx);
                })),
        );
        sl_card = sl_card.child(add_section);
        // Hue pairing flow (#92).
        let pair_note = if self.sl_pair_pending.is_some() {
            self.sl_pair_feedback
                .clone()
                .unwrap_or_else(|| "Press the link button on your Hue Bridge now…".to_owned())
        } else {
            "Enter the Bridge address, click Pair, then press the Bridge link button within 30 seconds.".to_owned()
        };
        sl_card = sl_card.child(
            div()
                .flex()
                .flex_col()
                .gap(theme::space_8())
                .child(
                    div()
                        .text_xs()
                        .font_semibold()
                        .text_color(theme::text_primary())
                        .child("Pair Hue Bridge"),
                )
                .child(
                    div()
                        .flex()
                        .items_end()
                        .gap(theme::space_8())
                        .child(labeled_input_field(
                            "Bridge target name",
                            &self.sl_pair_name_input,
                            None,
                        ))
                        .child(labeled_input_field(
                            "Bridge address (LAN)",
                            &self.sl_pair_host_input,
                            None,
                        ))
                        .child(
                            Button::new("dash-sl-pair")
                                .compact()
                                .small()
                                .custom(icon_surface_variant(false, cx).0)
                                .border_1()
                                .border_color(sl_btn_border)
                                .label(if self.sl_pair_pending.is_some() {
                                    "Waiting for link button…"
                                } else {
                                    "Pair"
                                })
                                .disabled(config.is_none() || self.sl_pair_pending.is_some())
                                .on_click(cx.listener(|this, _ev, _window, cx| {
                                    this.on_sl_pair(cx);
                                })),
                        ),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme::text_muted())
                        .child(SharedString::from(pair_note)),
                ),
        );
        if let Some(err) = &self.sl_error {
            sl_card = sl_card.child(inline_alert(err, true));
        } else if let Some(fb) = &self.sl_pair_feedback
            && self.sl_pair_pending.is_none()
        {
            sl_card = sl_card.child(
                div()
                    .text_xs()
                    .text_color(theme::text_muted())
                    .child(SharedString::from(fb.clone())),
            );
        }

        let weak_view = cx.entity().downgrade();
        let curve_mode = preview_schedule.mode;
        let curve_layer = self.curve_edit_layer;
        let curve_for_canvas = curve.clone();

        let quick_transition_chips: Vec<_> = [15u32, 30, 45, 60, 90]
            .into_iter()
            .map(|mins| {
                let selected = base_schedule.transition_minutes == mins;
                let (st, bd) = pill_button_variant(selected, None, cx);
                Button::new(("trans-preset", mins as usize))
                    .compact()
                    .xsmall()
                    .custom(st)
                    .border_1()
                    .border_color(bd)
                    .label(format!("{mins}m"))
                    .disabled(config.is_none())
                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                        this.apply_transition_minutes_value(mins, cx);
                    }))
            })
            .collect();

        let fast_transition_chips: Vec<_> = [(20u32, "Fast 20s"), (5, "Very fast 5s")]
            .into_iter()
            .map(|(secs, label)| {
                let selected = base_schedule.resolved_transition_seconds() == secs;
                let (st, bd) = pill_button_variant(selected, None, cx);
                Button::new(("trans-fast-preset", secs as usize))
                    .compact()
                    .xsmall()
                    .custom(st)
                    .border_1()
                    .border_color(bd)
                    .label(label)
                    .disabled(config.is_none())
                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                        this.apply_transition_seconds_value(secs, cx);
                    }))
            })
            .collect();

        let (apply_minute_offset_style, apply_minute_offset_border) =
            icon_surface_variant(false, cx);
        let (apply_bedtime_style, apply_bedtime_border) = icon_surface_variant(false, cx);

        div()
            .flex()
            .flex_col()
            .gap(theme::space_24())
            .when_some(self.local_feedback.as_ref(), |this, (msg, is_err)| {
                this.child(inline_alert(msg, *is_err))
            })
            // 1. Curve preview: a card (it is a live preview worth
            // grouping) under a quiet section label, followed by the
            // Day/Night levels inputs as their own whitespace-defined
            // section (DESIGN.md §2: whitespace over cards).
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(theme::space_12())
                    .child(section_header("Curve"))
                    .child(
                div()
                    .p(theme::space_16())
                    .rounded(theme::radius_card())
                    .bg(theme::bg_card())
                    .border_1()
                    .border_color(theme::border_hairline())
                    .flex()
                    .flex_col()
                    .gap(theme::space_12())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(theme::space_8())
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(theme::space_8())
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_semibold()
                                            .text_color(theme::text_primary())
                                            .child("24-Hour Circadian Curve"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme::text_muted())
                                            .child(SharedString::from(solar_summary)),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(theme::space_8())
                                    .when_some(preview_badge.as_ref(), |this, badge| {
                                        this.child(
                                            div()
                                                .px(theme::space_8())
                                                .py(theme::space_4())
                                                .rounded(theme::radius_pill())
                                                .bg(theme::bg_elevated())
                                                .border_1()
                                                .border_color(theme::accent_warm())
                                                .text_xs()
                                                .font_semibold()
                                                .text_color(theme::accent_warm())
                                                .child(SharedString::from(badge.clone())),
                                        )
                                    })
                                    .child(
                                        Button::new("curve-playback")
                                            .compact()
                                            .xsmall()
                                            .custom(play_style)
                                            .border_1()
                                            .border_color(play_border)
                                            .icon(if playback_playing {
                                                IconName::Pause
                                            } else {
                                                IconName::Play
                                            })
                                            .label(if playback_playing { "Stop" } else { "Play" })
                                            .disabled(config.is_none())
                                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                                this.toggle_curve_playback(cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("curve-layer-temp")
                                            .compact()
                                            .xsmall()
                                            .custom(temp_layer_style)
                                            .border_1()
                                            .border_color(temp_layer_border)
                                            .label("Drag: Color Temp")
                                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                                this.curve_edit_layer = CurveEditLayer::Temperature;
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new("curve-layer-bright")
                                            .compact()
                                            .xsmall()
                                            .custom(bright_layer_style)
                                            .border_1()
                                            .border_color(bright_layer_border)
                                            .label("Drag: Brightness")
                                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                                this.curve_edit_layer = CurveEditLayer::Brightness;
                                                cx.notify();
                                            })),
                                    ),
                            ),
                    )
                    // Level pills & legend
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(theme::space_8())
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(theme::space_8())
                                    .child(level_readout_chip(
                                        "Day",
                                        preview_schedule.day_kelvin,
                                        preview_schedule.day_brightness,
                                        theme::accent_cool(),
                                        matches!(
                                            active_drag,
                                            Some((
                                                CurveDragTarget::DayKelvin
                                                    | CurveDragTarget::DayBrightness,
                                                _
                                            ))
                                        ),
                                    ))
                                    .when(preview_schedule.mode != ScheduleMode::Static, |this| {
                                        this.child(level_readout_chip(
                                            "Night",
                                            preview_schedule.night_kelvin,
                                            preview_schedule.night_brightness,
                                            theme::accent_warm(),
                                            matches!(
                                                active_drag,
                                                Some((
                                                    CurveDragTarget::NightKelvin
                                                        | CurveDragTarget::NightBrightness,
                                                    _
                                                ))
                                            ),
                                        ))
                                    }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(theme::space_12())
                                    .text_xs()
                                    .text_color(theme::text_muted())
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(theme::space_4())
                                            .child(div().w(px(10.0)).h(px(2.0)).bg(theme::accent_warm()))
                                            .child("Kelvin"),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(theme::space_4())
                                            .child(div().w(px(10.0)).h(px(2.0)).bg(theme::status_green()))
                                            .child("Brightness"),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(theme::space_4())
                                            .font_features(theme::tabular_figures())
                                            .child(div().w(px(2.0)).h(px(10.0)).bg(theme::text_primary()))
                                            .child(format!(
                                                "Now {} ({:.0}K · {:.0}%)",
                                                now_hhmm, curve.now_kelvin, curve.now_brightness
                                            )),
                                    ),
                            ),
                    )
                    // Canvas + Left/Right Y axes
                    .child(
                        div()
                            .h(px(188.0))
                            .w_full()
                            .flex()
                            .items_stretch()
                            .gap(theme::space_8())
                            .child(
                                div()
                                    .w(px(46.0))
                                    .h_full()
                                    .flex()
                                    .flex_col()
                                    .justify_between()
                                    .items_end()
                                    .text_size(theme::type_metadata())
                                    .text_color(theme::text_muted())
                                    .font_features(theme::tabular_figures())
                                    .child("10000K")
                                    .child("6500K")
                                    .child("3200K")
                                    .child("1000K"),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .h_full()
                                    .rounded(theme::radius_small())
                                    // Raised surface so the darker
                                    // bg_canvas plot reads as a recessed
                                    // chart well inside the card.
                                    .bg(theme::bg_elevated())
                                    .border_1()
                                    .border_color(theme::border_hairline())
                                    .overflow_hidden()
                                    .child(render_schedule_curve_canvas(
                                        curve_for_canvas,
                                        curve_mode,
                                        curve_layer,
                                        active_drag.map(|(t, _)| t),
                                        // Live `Now` values vs the
                                        // preview/playback badge, drawn
                                        // inside the canvas gutter.
                                        Some(format!(
                                            "Now {now_hhmm} · {:.0}K · {:.0}%",
                                            curve.now_kelvin, curve.now_brightness
                                        )),
                                        preview_badge.clone(),
                                        weak_view,
                                    )),
                            )
                            .child(
                                div()
                                    .w(px(34.0))
                                    .h_full()
                                    .flex()
                                    .flex_col()
                                    .justify_between()
                                    .items_start()
                                    .text_size(theme::type_metadata())
                                    .text_color(theme::text_muted())
                                    .font_features(theme::tabular_figures())
                                    .child("100%")
                                    .child("50%")
                                    .child("0%"),
                            ),
                    )
                    // Bottom X axis labels
                    .child(
                        div()
                            .pl(px(52.0))
                            .pr(px(40.0))
                            .flex()
                            .items_center()
                            .justify_between()
                            .text_size(theme::type_metadata())
                            .text_color(theme::text_muted())
                            .font_features(theme::tabular_figures())
                            .child("00:00")
                            .child("04:00")
                            .child("08:00")
                            .child("12:00")
                            .child("16:00")
                            .child("20:00")
                            .child("24:00"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(if active_drag.is_some() {
                                theme::accent_warm()
                            } else {
                                theme::text_muted()
                            })
                            .child(SharedString::from(drag_caption)),
                    )
                    // Day & Night levels: plain section, not a card —
                    // the readout chips above already summarize values.
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(theme::space_8())
                            .child(section_header("Day & Night levels"))
                            .child(
                                div()
                                    .flex()
                                    .items_end()
                                    .gap(theme::space_8())
                                    .child(labeled_input_field(
                                        "Day Kelvin (1000–10000)",
                                        &self.day_kelvin_input,
                                        None,
                                    ))
                                    .child(labeled_input_field(
                                        "Day Brightness (10–100)",
                                        &self.day_brightness_input,
                                        None,
                                    ))
                                    .when(preview_schedule.mode != ScheduleMode::Static, |this| {
                                        this.child(labeled_input_field(
                                            "Night Kelvin (1000–10000)",
                                            &self.night_kelvin_input,
                                            None,
                                        ))
                                        .child(labeled_input_field(
                                            "Night Brightness (10–100)",
                                            &self.night_brightness_input,
                                            None,
                                        ))
                                    })
                                    .child(
                                        Button::new("dash-apply-day-night-levels")
                                            .compact()
                                            .small()
                                            .custom(apply_levels_style)
                                            .border_1()
                                            .border_color(apply_levels_border)
                                            .label("Apply Levels")
                                            .disabled(config.is_none())
                                            .on_click(cx.listener(|this, _ev, window, cx| {
                                                this.on_apply_day_night_levels(window, cx);
                                            })),
                                    ),
                            ),
                    ),
                )
                    )
            // 2. Schedule section: mode card + transitions card +
            // bedtime card grouped under one label.
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(theme::space_12())
                    .child(section_header("Schedule"))
                    .child(
                // Mode card: the pills, coordinates and preset actions
                // form one grouped workflow.
                div()
                    .p(theme::space_16())
                    .rounded(theme::radius_card())
                    .bg(theme::bg_card())
                    .border_1()
                    .border_color(theme::border_hairline())
                    .flex()
                    .flex_col()
                    .gap(theme::space_12())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_xs()
                                    .font_semibold()
                                    .text_color(theme::text_primary())
                                    .child("Schedule Mode"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(theme::space_8())
                                    .child(
                                        Button::new("dash-sched-solar")
                                            .compact()
                                            .xsmall()
                                            .custom(solar_style)
                                            .border_1()
                                            .border_color(solar_border)
                                            .label("Solar")
                                            .disabled(config.is_none())
                                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                                this.on_schedule_mode(ScheduleMode::Solar, cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("dash-sched-manual")
                                            .compact()
                                            .xsmall()
                                            .custom(manual_style)
                                            .border_1()
                                            .border_color(manual_border)
                                            .label("Manual")
                                            .disabled(config.is_none())
                                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                                this.on_schedule_mode(ScheduleMode::Manual, cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("dash-sched-static")
                                            .compact()
                                            .xsmall()
                                            .custom(static_style)
                                            .border_1()
                                            .border_color(static_border)
                                            .label("Static")
                                            .disabled(config.is_none())
                                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                                this.on_schedule_mode(ScheduleMode::Static, cx);
                                            })),
                                    ),
                            ),
                    )
                    .when(schedule_mode == ScheduleMode::Solar, |this| {
                        this.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(theme::space_8())
                                .child(
                                    div()
                                        .flex()
                                        .items_end()
                                        .gap(theme::space_8())
                                        .child(labeled_input_field(
                                            "Latitude (-90..90)",
                                            &self.lat_input,
                                            self.lat_error.as_deref(),
                                        ))
                                        .child(labeled_input_field(
                                            "Longitude (-180..180)",
                                            &self.lon_input,
                                            self.lon_error.as_deref(),
                                        ))
                                        .child(
                                            Button::new("dash-apply-solar")
                                                .compact()
                                                .small()
                                                .custom(apply_style)
                                                .border_1()
                                                .border_color(apply_border)
                                                .label("Apply Coordinates")
                                                .disabled(config.is_none())
                                                .on_click(cx.listener(
                                                    |this, _ev, window, cx| {
                                                        this.on_apply_solar(window, cx);
                                                    },
                                                )),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_end()
                                        .gap(theme::space_8())
                                        .child(labeled_input_field(
                                            "Find your place (opens browser)",
                                            &self.place_input,
                                            None,
                                        ))
                                        .child(
                                            Button::new("dash-place-search")
                                                .compact()
                                                .small()
                                                .custom(search_style)
                                                .border_1()
                                                .border_color(search_border)
                                                .label("Search Maps")
                                                .on_click(cx.listener(
                                                    |this, _ev, _window, cx| {
                                                        this.on_place_search(cx);
                                                    },
                                                )),
                                        ),
                                ),
                        )
                        .when(
                            base_schedule.latitude.is_none() || base_schedule.longitude.is_none(),
                            |inner| {
                                inner.child(
                                    div()
                                        .text_xs()
                                        .text_color(theme::text_muted())
                                        .child("No coordinates configured — Solar mode falls back to manual sunrise/sunset times until applied."),
                                )
                            },
                        )
                    })
                    .when(schedule_mode == ScheduleMode::Manual, |this| {
                        this.child(
                            div()
                                .flex()
                                .items_end()
                                .gap(theme::space_8())
                                .child(labeled_input_field("Manual Sunrise (HH:MM)", &self.sunrise_input, None))
                                .child(labeled_input_field("Manual Sunset (HH:MM)", &self.sunset_input, None))
                                .child(
                                    Button::new("dash-apply-manual")
                                        .compact()
                                        .small()
                                        .custom(apply_manual_style)
                                        .border_1()
                                        .border_color(apply_manual_border)
                                        .label("Apply Times")
                                        .disabled(config.is_none())
                                        .on_click(cx.listener(|this, _ev, window, cx| {
                                            this.on_apply_manual(window, cx);
                                        })),
                                ),
                        )
                    })
                    .when(schedule_mode == ScheduleMode::Static, |this| {
                        this.child(
                            div()
                                .text_xs()
                                .text_color(theme::text_secondary())
                                .child("Static mode holds your Day Color Temperature and Brightness continuously without sunrise/sunset transitions."),
                        )
                    })
                    .child(div().h(px(1.0)).w_full().bg(theme::border_hairline()))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(theme::space_12())
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(theme::space_4())
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_semibold()
                                            .text_color(theme::text_primary())
                                            .child("Schedule Presets"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme::text_muted())
                                            .child("Classic restores the default Solar schedule (6500K day / 3400K night); Working-late holds Static 6500K / 80."),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(theme::space_8())
                                    .child(
                                        Button::new("dash-sched-preset-classic")
                                            .compact()
                                            .xsmall()
                                            .custom(apply_style)
                                            .border_1()
                                            .border_color(apply_border)
                                            .label("Classic")
                                            .disabled(config.is_none())
                                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                                this.on_schedule_preset(
                                                    SchedulePreset::Classic,
                                                    cx,
                                                );
                                            })),
                                    )
                                    .child(
                                        Button::new("dash-sched-preset-working-late")
                                            .compact()
                                            .xsmall()
                                            .custom(apply_manual_style)
                                            .border_1()
                                            .border_color(apply_manual_border)
                                            .label("Working-late")
                                            .disabled(config.is_none())
                                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                                this.on_schedule_preset(
                                                    SchedulePreset::WorkingLate,
                                                    cx,
                                                );
                                            })),
                                    ),
                            ),
                    ),
                    )
                )
            // 3. Transitions & hardware card: standalone card —
            // its own title carries the grouping.
            .child(
                div()
                    .p(theme::space_16())
                    .rounded(theme::radius_card())
                    .bg(theme::bg_card())
                    .border_1()
                    .border_color(theme::border_hairline())
                    .flex()
                    .flex_col()
                    .gap(theme::space_12())
                    .child(
                        div()
                            .flex()
                            .items_end()
                            .justify_between()
                            .gap(theme::space_12())
                            .child(
                                div()
                                    .flex()
                                    .items_end()
                                    .gap(theme::space_8())
                                    .child(
                                        div()
                                            .w(px(160.0))
                                            .child(labeled_input_field(
                                                "Transition Minutes (0–180)",
                                                &self.transition_input,
                                                None,
                                            )),
                                    )
                                    .child(
                                        Button::new("dash-apply-transition")
                                            .compact()
                                            .small()
                                            .custom(apply_trans_style)
                                            .border_1()
                                            .border_color(apply_trans_border)
                                            .label("Apply")
                                            .disabled(config.is_none())
                                            .on_click(cx.listener(|this, _ev, window, cx| {
                                                this.on_apply_transition_minutes(window, cx);
                                            })),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(theme::space_4())
                                    .children(quick_transition_chips)
                                    .children(fast_transition_chips),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(theme::space_12())
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(theme::space_4())
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_semibold()
                                            .text_color(theme::text_primary())
                                            .child(format!(
                                                "Transition Offset ({:.2})",
                                                preview_schedule.resolved_transition_offset()
                                            )),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme::text_muted())
                                            .child("0 = ends at the event, 0.5 = centred, 1 = starts at it (sunset mirrored)."),
                                    ),
                            )
                            .child(
                                div()
                                    .w(px(220.0))
                                    .child(slider_with_wheel(
                                        &self.transition_offset_slider,
                                        config.is_none(),
                                        Slider::new(&self.transition_offset_slider)
                                            .horizontal()
                                            .disabled(config.is_none())
                                            .bg(theme::accent_cool())
                                            .text_color(theme::text_primary()),
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_end()
                            .gap(theme::space_8())
                            .child(
                                div()
                                    .w(px(160.0))
                                    .child(labeled_input_field(
                                        "Minute Offset (-180–180)",
                                        &self.minute_offset_input,
                                        None,
                                    )),
                            )
                            .child(
                                Button::new("dash-apply-minute-offset")
                                    .compact()
                                    .small()
                                    .custom(apply_minute_offset_style)
                                    .border_1()
                                    .border_color(apply_minute_offset_border)
                                    .label("Apply")
                                    .disabled(config.is_none())
                                    .on_click(cx.listener(|this, _ev, window, cx| {
                                        this.on_apply_minute_offset(window, cx);
                                    })),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme::text_muted())
                                    .child("Shifts every schedule event by this many minutes."),
                            ),
                    )
                    .child(div().h(px(1.0)).w_full().bg(theme::border_hairline()))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(theme::space_12())
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(theme::space_4())
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_semibold()
                                            .text_color(theme::text_primary())
                                            .child("Schedule Hardware Brightness"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme::text_muted())
                                            .child("Allow scheduled curve transitions to adjust DDC/CI & WMI backlight (EEPROM-guarded >= 2% / 60s)."),
                                    ),
                            )
                            .child(
                                Switch::new("dash-sched-hw-brightness")
                                    .checked(base_schedule.schedule_hardware_brightness)
                                    .disabled(config.is_none())
                                    .with_size(Size::Small)
                                    .color(theme::accent_cool())
                                    .on_change(cx.listener(|this, checked: &bool, _window, cx| {
                                        this.on_toggle_schedule_hardware_brightness(*checked, cx);
                                    })),
                            ),
                    )
                    .child(div().h(px(1.0)).w_full().bg(theme::border_hairline()))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(theme::space_12())
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(theme::space_4())
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_semibold()
                                            .text_color(theme::text_primary())
                                            .child("Couple Warmth to Backlight"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme::text_muted())
                                            .child("Dimming the backlight warms the colour lamp-style; no effect where hardware brightness is unmanaged."),
                                    ),
                            )
                            .child(
                                Switch::new("dash-couple-warmth")
                                    .checked(base_schedule.couple_warmth_to_backlight)
                                    .disabled(config.is_none())
                                    .with_size(Size::Small)
                                    .color(theme::accent_cool())
                                    .on_change(cx.listener(|this, checked: &bool, _window, cx| {
                                        this.on_toggle_couple_warmth(*checked, cx);
                                    })),
                            ),
                    ),
            )
            // 4. Bedtime (wake-anchored) Card (#54; Solar/Manual only,
            // hidden in Static where the evaluator ignores it by design)
            .when(schedule_mode != ScheduleMode::Static, |this| {
                this.child(
                    div()
                        .p(theme::space_16())
                        .rounded(theme::radius_card())
                        .bg(theme::bg_card())
                        .border_1()
                        .border_color(theme::border_hairline())
                        .flex()
                        .flex_col()
                        .gap(theme::space_12())
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(theme::space_4())
                                .child(
                                    div()
                                        .text_xs()
                                        .font_semibold()
                                        .text_color(theme::text_primary())
                                        .child("Bedtime (wake-anchored)"),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme::text_muted())
                                        .child("Optional extra-warm segment: ramps to Bedtime Kelvin over the transition duration ending at sleep start (wake − sleep hours), holds through wake, then ramps back. Leave Wake Time blank to disable."),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_end()
                                .gap(theme::space_8())
                                .child(labeled_input_field(
                                    "Wake Time (HH:MM)",
                                    &self.wake_time_input,
                                    None,
                                ))
                                .child(labeled_input_field(
                                    "Sleep Hours (1–16)",
                                    &self.sleep_hours_input,
                                    None,
                                ))
                                .child(labeled_input_field(
                                    "Bedtime Kelvin (1000–10000)",
                                    &self.bedtime_kelvin_input,
                                    None,
                                ))
                                .child(
                                    Button::new("dash-apply-bedtime")
                                        .compact()
                                        .small()
                                        .custom(apply_bedtime_style)
                                        .border_1()
                                        .border_color(apply_bedtime_border)
                                        .label("Apply Bedtime")
                                        .disabled(config.is_none())
                                        .on_click(cx.listener(|this, _ev, window, cx| {
                                            this.on_apply_bedtime(window, cx);
                                        })),
                                ),
                        ),
                )
            })
            // Integrations section: ambient light + smart lighting
            // cards grouped under one label.
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(theme::space_12())
                    .child(section_header("Integrations"))
                    .child(als_card)
                    .child(sl_card),
            )
    }

    fn apply_hotkey_binding_patch(
        &mut self,
        slot: HotkeySlot,
        binding: String,
        patch: serde_json::Value,
        cx: &mut Context<Self>,
    ) {
        self.shared.update(cx, |s, _| {
            if let Some(cfg) = s.config.as_mut() {
                slot.set_in(&mut cfg.hotkeys, binding);
            }
            if let Some(st) = s.status.as_mut() {
                st.hotkey_errors.remove(slot.config_key());
            }
        });
        self.send_config_patch(patch, cx);
    }

    fn handle_hotkey_capture_keydown(&mut self, keystroke: &Keystroke, cx: &mut Context<Self>) {
        match self.hotkeys_tab.handle_keystroke(keystroke) {
            HotkeysTabKeyResult::NotCapturing | HotkeysTabKeyResult::ConsumedNoPatch => {
                cx.notify();
            }
            HotkeysTabKeyResult::ApplyBinding {
                slot,
                binding,
                patch,
            } => {
                self.apply_hotkey_binding_patch(slot, binding, patch, cx);
            }
        }
    }

    fn on_begin_hotkey_capture(
        &mut self,
        slot: HotkeySlot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.hotkeys_tab.disarm_reset_all();
        self.hotkeys_tab.begin_capture(slot);
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    fn on_cancel_hotkey_capture(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.hotkeys_tab.cancel_capture();
        cx.notify();
    }

    fn on_clear_hotkey_slot(
        &mut self,
        slot: HotkeySlot,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.hotkeys_tab.cancel_capture();
        self.hotkeys_tab
            .set_notice(format!("Cleared {} shortcut", slot.label()), false);
        self.apply_hotkey_binding_patch(slot, String::new(), slot.build_patch(""), cx);
    }

    fn on_set_activate_profile_name(
        &mut self,
        name: String,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.hotkeys_tab.clear_hint();
        self.hotkeys_tab.set_notice(
            format!("Activate-profile shortcut will apply '{name}'"),
            false,
        );
        self.shared.update(cx, |s, _| {
            if let Some(cfg) = s.config.as_mut() {
                cfg.hotkeys.activate_profile_name = name.trim().to_owned();
            }
        });
        self.send_config_patch(
            lumos_core::config_intent::build_hotkey_activate_profile_name_patch(&name),
            cx,
        );
    }

    fn on_reset_hotkeys_defaults(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.hotkeys_tab.cancel_capture();
        self.hotkeys_tab
            .set_notice("Restored default global hotkey bindings", false);
        self.shared.update(cx, |s, _| {
            if let Some(cfg) = s.config.as_mut() {
                cfg.hotkeys = HotkeysConfig::default();
            }
            if let Some(st) = s.status.as_mut() {
                st.hotkey_errors.clear();
            }
        });
        self.send_config_patch(HotkeySlot::build_reset_defaults_patch(), cx);
    }

    fn on_reset_all_click(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        match self.hotkeys_tab.click_reset_all(Instant::now()) {
            ResetAllClickOutcome::Armed => {
                let generation = self.hotkeys_tab.reset_all_generation();
                cx.spawn(async move |this, cx| {
                    cx.background_executor()
                        .timer(RESET_ALL_CONFIRM_TIMEOUT)
                        .await;
                    let _ = this.update(cx, |this, cx| {
                        if this.hotkeys_tab.disarm_reset_all_if_generation(generation) {
                            cx.notify();
                        }
                    });
                })
                .detach();
                cx.notify();
            }
            ResetAllClickOutcome::Execute => {
                let current = self.shared.read(cx).config.clone().unwrap_or_default();
                self.hotkeys_tab.cancel_capture();
                self.hotkeys_tab
                    .set_notice("Restored all settings to factory defaults", false);
                self.shared.update(cx, |s, _| {
                    s.config = Some(LumosConfig::default());
                    if let Some(st) = s.status.as_mut() {
                        st.hotkey_errors.clear();
                    }
                });
                self.send_config_patch(build_reset_all_patch(&current), cx);
            }
        }
    }

    fn on_cancel_reset_all(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.hotkeys_tab.disarm_reset_all();
        cx.notify();
    }

    fn on_toggle_autostart(&mut self, checked: bool, _window: &mut Window, cx: &mut Context<Self>) {
        self.hotkeys_tab.clear_hint();
        self.shared.update(cx, |s, _| {
            if let Some(cfg) = s.config.as_mut() {
                cfg.general.autostart = checked;
            }
        });
        self.send_config_patch(build_autostart_patch(checked), cx);
    }

    fn on_reset_dashboard_position(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.hotkeys_tab.clear_hint();
        let current = dashboard_bounds_from_window(window);
        let patch = self
            .shared
            .update(cx, |s, _| s.reset_dashboard_bounds(current));
        self.hotkeys_tab
            .set_notice("Dashboard position forgotten; next open will centre", false);
        self.send_config_patch(patch, cx);
    }

    fn on_toggle_hotkey_osd(
        &mut self,
        checked: bool,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.hotkeys_tab.clear_hint();
        self.shared.update(cx, |s, _| {
            if let Some(cfg) = s.config.as_mut() {
                cfg.general.show_hotkey_osd = checked;
            }
        });
        self.send_config_patch(
            lumos_core::config_intent::build_show_hotkey_osd_patch(checked),
            cx,
        );
    }

    fn on_set_osd_style(&mut self, style: OsdStyle, _window: &mut Window, cx: &mut Context<Self>) {
        self.hotkeys_tab.clear_hint();
        self.shared.update(cx, |s, _| {
            if let Some(cfg) = s.config.as_mut() {
                cfg.general.osd_style = style;
            }
        });
        self.send_config_patch(lumos_core::config_intent::build_osd_style_patch(style), cx);
    }

    fn on_toggle_fullscreen(
        &mut self,
        checked: bool,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.hotkeys_tab.clear_hint();
        self.shared.update(cx, |s, _| {
            if let Some(cfg) = s.config.as_mut() {
                cfg.automation.pause_on_fullscreen = checked;
            }
        });
        self.send_config_patch(build_pause_on_fullscreen_patch(checked), cx);
    }

    fn on_toggle_idle_dim(&mut self, checked: bool, _window: &mut Window, cx: &mut Context<Self>) {
        self.hotkeys_tab.clear_hint();
        self.shared.update(cx, |s, _| {
            if let Some(cfg) = s.config.as_mut() {
                cfg.automation.idle_dim_enabled = checked;
            }
        });
        self.send_config_patch(
            lumos_core::config_intent::build_idle_dim_enabled_patch(checked),
            cx,
        );
    }

    fn on_toggle_disable_in_rdp(
        &mut self,
        checked: bool,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.hotkeys_tab.clear_hint();
        self.shared.update(cx, |s, _| {
            if let Some(cfg) = s.config.as_mut() {
                cfg.general.disable_in_rdp = checked;
            }
        });
        self.send_config_patch(
            lumos_core::config_intent::build_disable_in_rdp_patch(checked),
            cx,
        );
    }

    fn on_toggle_dim_on_pause(
        &mut self,
        checked: bool,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.hotkeys_tab.clear_hint();
        self.shared.update(cx, |s, _| {
            if let Some(cfg) = s.config.as_mut() {
                cfg.general.dim_on_pause = checked;
            }
        });
        self.send_config_patch(
            lumos_core::config_intent::build_dim_on_pause_patch(checked),
            cx,
        );
    }

    fn on_toggle_restore_gamma(
        &mut self,
        checked: bool,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.hotkeys_tab.clear_hint();
        self.shared.update(cx, |s, _| {
            if let Some(cfg) = s.config.as_mut() {
                cfg.general.restore_gamma_on_exit = checked;
            }
        });
        self.send_config_patch(build_restore_gamma_on_exit_patch(checked), cx);
    }

    fn on_set_watchdog_interval(
        &mut self,
        secs: u64,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.hotkeys_tab.clear_hint();
        self.shared.update(cx, |s, _| {
            if let Some(cfg) = s.config.as_mut() {
                cfg.general.gamma_watchdog_interval_secs = secs;
            }
        });
        self.send_config_patch(build_gamma_watchdog_interval_patch(secs), cx);
    }

    fn on_toggle_ddcci_enabled(
        &mut self,
        checked: bool,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.hotkeys_tab.clear_hint();
        self.shared.update(cx, |s, _| {
            if let Some(cfg) = s.config.as_mut() {
                cfg.ddcci.enabled = checked;
            }
        });
        self.send_config_patch(build_ddcci_enabled_patch(checked), cx);
    }

    fn on_set_ddcci_delta(&mut self, delta: u8, _window: &mut Window, cx: &mut Context<Self>) {
        self.hotkeys_tab.clear_hint();
        let clamped = delta.clamp(lumos_core::state::EEPROM_MIN_DELTA_PERCENT_FLOOR, 100);
        self.shared.update(cx, |s, _| {
            if let Some(cfg) = s.config.as_mut() {
                cfg.ddcci.eeprom_min_delta_percent = clamped;
            }
        });
        self.send_config_patch(build_ddcci_eeprom_delta_patch(clamped), cx);
    }

    fn on_set_ddcci_interval(&mut self, secs: u64, _window: &mut Window, cx: &mut Context<Self>) {
        self.hotkeys_tab.clear_hint();
        let clamped = secs.max(lumos_core::state::EEPROM_MIN_INTERVAL_SECS_FLOOR);
        self.shared.update(cx, |s, _| {
            if let Some(cfg) = s.config.as_mut() {
                cfg.ddcci.eeprom_min_interval_secs = clamped;
            }
        });
        self.send_config_patch(build_ddcci_eeprom_interval_patch(clamped), cx);
    }

    fn on_fetch_diagnostics(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.hotkeys_tab
            .set_notice("Requesting diagnostics from daemon...", false);
        self.shared.read(cx).send_ipc(UiCommand::GetDiagnostics);
        cx.notify();
    }

    fn on_rescan_monitors(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.hotkeys_tab
            .set_notice("Rescanning monitor topology...", false);
        self.shared.read(cx).send_ipc(UiCommand::Rescan);
        cx.notify();
    }

    fn on_copy_diagnostics_text(
        &mut self,
        text: String,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.hotkeys_tab.set_notice("Copied to clipboard", false);
        cx.notify();
    }

    fn on_toggle_operation_log(
        &mut self,
        checked: bool,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.hotkeys_tab.set_operation_log_visible(checked);
        cx.notify();
    }

    fn render_hotkeys_tab(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui_kit::gpui::Div {
        let (
            status,
            config,
            gamma_status,
            uac_in_progress,
            gamma_notice,
            rpc_feedback,
            diagnostics,
            dashboard_position_saved,
        ) = {
            let s = self.shared.read(cx);
            (
                s.status.clone(),
                s.config.clone(),
                s.gamma_status,
                s.uac_in_progress,
                s.gamma_notice.clone(),
                s.settings_feedback.clone(),
                s.diagnostics.clone(),
                s.saved_dashboard_bounds().is_some(),
            )
        };
        render_hotkeys_and_system_tab(
            HotkeysTabProps {
                state: &self.hotkeys_tab,
                status: status.as_ref(),
                config: config.as_ref(),
                gamma_status,
                uac_in_progress,
                gamma_notice: gamma_notice.as_deref(),
                rpc_feedback: rpc_feedback.as_ref(),
                diagnostics: diagnostics.as_ref(),
                dashboard_position_saved,
            },
            window,
            cx,
            HotkeysTabCallbacks {
                on_begin_capture: Self::on_begin_hotkey_capture,
                on_cancel_capture: Self::on_cancel_hotkey_capture,
                on_clear_slot: Self::on_clear_hotkey_slot,
                on_set_activate_profile_name: Self::on_set_activate_profile_name,
                on_reset_hotkeys: Self::on_reset_hotkeys_defaults,
                on_toggle_autostart: Self::on_toggle_autostart,
                on_reset_dashboard_position: Self::on_reset_dashboard_position,
                on_toggle_hotkey_osd: Self::on_toggle_hotkey_osd,
                on_set_osd_style: Self::on_set_osd_style,
                on_toggle_fullscreen: Self::on_toggle_fullscreen,
                on_toggle_idle_dim: Self::on_toggle_idle_dim,
                on_toggle_disable_in_rdp: Self::on_toggle_disable_in_rdp,
                on_toggle_dim_on_pause: Self::on_toggle_dim_on_pause,
                on_toggle_restore_gamma: Self::on_toggle_restore_gamma,
                on_set_watchdog_interval: Self::on_set_watchdog_interval,
                on_toggle_ddcci_enabled: Self::on_toggle_ddcci_enabled,
                on_set_ddcci_delta: Self::on_set_ddcci_delta,
                on_set_ddcci_interval: Self::on_set_ddcci_interval,
                on_unlock_gamma: |this, _window, cx| this.on_unlock_gamma(cx),
                on_fetch_diagnostics: Self::on_fetch_diagnostics,
                on_rescan_monitors: Self::on_rescan_monitors,
                on_copy_diagnostics_text: Self::on_copy_diagnostics_text,
                on_toggle_operation_log: Self::on_toggle_operation_log,
                on_reset_all: Self::on_reset_all_click,
                on_cancel_reset_all: Self::on_cancel_reset_all,
            },
        )
    }
}

impl Render for LumosDashboardView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (
            connection,
            status,
            config,
            running_apps,
            gamma_status,
            uac_in_progress,
            gamma_notice,
            hdr_setup_notice,
            custom_mhc2_notice,
            custom_mhc2_installed,
            reduced_motion,
        ) = {
            let s = self.shared.read(cx);
            (
                s.connection.clone(),
                s.status.clone(),
                s.config.clone(),
                s.running_apps.clone(),
                s.gamma_status,
                s.uac_in_progress,
                s.gamma_notice.clone(),
                s.hdr_setup_notice.clone(),
                s.custom_mhc2_notice.clone(),
                s.custom_mhc2_installed.clone(),
                s.reduced_motion,
            )
        };

        let version_badge = status
            .as_ref()
            .map(|s| format!("v{}", s.version))
            .unwrap_or_default();

        div()
            .id("lumos-dashboard-root")
            .track_focus(&self.focus_handle)
            .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                if this.active_tab == DashboardTab::HotkeysAndSystem
                    && this.hotkeys_tab.is_capturing()
                {
                    cx.stop_propagation();
                    window.prevent_default();
                    if !ev.is_held {
                        this.handle_hotkey_capture_keydown(&ev.keystroke, cx);
                    }
                }
            }))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _window, cx| {
                if ev.keystroke.key == "escape" {
                    if this.curve_drag.is_active() {
                        this.curve_drag.cancel();
                        this.curve_pointer_down = None;
                        cx.notify();
                    } else if this.curve_preview.on_escape() {
                        this.playback_generation = this.playback_generation.wrapping_add(1);
                        this.clear_curve_preview_at_daemon(cx);
                        cx.notify();
                    }
                }
            }))
            .size_full()
            .bg(theme::bg_canvas())
            .text_color(theme::text_primary())
            .flex()
            .flex_col()
            .child(
                TitleBar::new().child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            Icon::new(IconName::Sun)
                                .size(px(14.0))
                                .text_color(theme::accent_warm()),
                        )
                        .child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .text_color(theme::text_primary())
                                .child("Lumos Dashboard"),
                        )
                        .when(!version_badge.is_empty(), |this| {
                            this.child(
                                div()
                                    .text_xs()
                                    .text_color(theme::text_muted())
                                    .child(SharedString::from(version_badge)),
                            )
                        }),
                ),
            )
            .child(self.render_header(
                &connection,
                status.as_ref(),
                config.as_ref(),
                uac_in_progress,
                hdr_setup_notice.as_deref(),
                cx,
            ))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .flex()
                    .flex_row()
                    .child(self.render_sidebar(status.as_ref(), gamma_status, cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .h_full()
                            .overflow_y_scrollbar()
                            .child(
                                div()
                                    .p(px(16.0))
                                    .flex()
                                    .flex_col()
                                    .gap(px(12.0))
                                    .when(self.active_tab == DashboardTab::Schedule, |this| {
                                        this.child(self.render_schedule_tab(
                                            config.as_ref(),
                                            status.as_ref(),
                                            cx,
                                        ))
                                    })
                                    .when(self.active_tab == DashboardTab::Displays, |this| {
                                        this.child(self.displays.render(
                                            status.as_ref(),
                                            config.as_ref(),
                                            gamma_status,
                                            uac_in_progress,
                                            gamma_notice.as_deref(),
                                            custom_mhc2_notice.as_ref(),
                                            &custom_mhc2_installed,
                                            self.local_feedback.as_ref(),
                                            cx,
                                        ))
                                    })
                                    .when(
                                        self.active_tab == DashboardTab::ProfilesAndApps,
                                        |this| {
                                            this.child(self.profiles.render(
                                                status.as_ref(),
                                                config.as_ref(),
                                                &running_apps,
                                                uac_in_progress,
                                                custom_mhc2_notice.as_ref(),
                                                cx,
                                            ))
                                        },
                                    )
                                    .when(
                                        self.active_tab == DashboardTab::HotkeysAndSystem,
                                        |this| this.child(self.render_hotkeys_tab(window, cx)),
                                    )
                                    // Opacity-only tab crossfade (#23, ADR-0008),
                                    // keyed by the active tab so rapid switching
                                    // retargets; no translate/scale, no layout shift.
                                    .with_animation(
                                        self.active_tab.id(),
                                        Animation::new(dashboard_tab_crossfade_duration(
                                            reduced_motion,
                                        ))
                                        .with_easing(ease_out_quint()),
                                        |this, delta| this.opacity(delta),
                                    ),
                            ),
                    ),
            )
            // Floating toast: transient confirmation pinned bottom-right,
            // outside the tab layout so it never pushes content around.
            .when_some(self.toast_feedback.as_ref(), |this, (msg, is_err)| {
                let accent = if *is_err {
                    theme::status_alert()
                } else {
                    theme::status_green()
                };
                this.child(
                    div()
                        .absolute()
                        .bottom(theme::space_16())
                        .right(theme::space_16())
                        .max_w(px(340.0))
                        .px(theme::space_12())
                        .py(theme::space_8())
                        .rounded(theme::radius_card())
                        .bg(theme::bg_elevated())
                        .border_1()
                        .border_color(accent)
                        .text_xs()
                        .text_color(accent)
                        .child(SharedString::from(msg.clone())),
                )
            })
            // Opacity-only window-open fade-in (#23, ADR-0008): static id, so it
            // runs once at window creation and does not replay when an already
            // open Dashboard is merely re-focused. No translate/scale.
            .with_animation(
                "lumos-dashboard-window-fade-in",
                Animation::new(dashboard_window_fade_in_duration(reduced_motion))
                    .with_easing(ease_out_quint()),
                |this, delta| this.opacity(delta),
            )
    }
}

/// Formats a lux reading for the Ambient Light card (#87): one
/// decimal, with the unit suffix.
#[must_use]
pub fn als_fmt_lux(value: f64) -> String {
    if value.is_finite() {
        format!("{value:.1} lux")
    } else {
        "n/a".to_owned()
    }
}

/// One-line ALS status summary for the Schedule tab card (#87):
/// sensor availability/source, live raw + smoothed lux, and sample
/// age. `None` status (older daemon) reads as unavailable.
#[must_use]
pub fn als_status_line(status: Option<&AlsStatus>) -> String {
    let Some(status) = status else {
        return "Ambient Light status unavailable (older daemon).".to_owned();
    };
    if !status.sensor_available {
        return "No ambient light sensor detected on this machine.".to_owned();
    }
    let source = status
        .sensor_source
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("sensor present");
    let raw = status.raw_lux.map_or_else(|| "n/a".to_owned(), als_fmt_lux);
    let smoothed = status
        .smoothed_lux
        .map_or_else(|| "n/a".to_owned(), als_fmt_lux);
    format!(
        "Sensor available ({source}) · Raw {raw} · Smoothed {smoothed} · sample {}s old",
        status.sample_age_secs
    )
}

/// Parses one ALS duration field (#87) (`smoothing_secs` `1..=300`,
/// `stale_secs` `10..=3600`): trims, requires a whole number, and
/// rejects out-of-range values with a field-labelled error instead
/// of clamping silently (the config-intent builder clamps too).
pub fn als_parse_secs(label: &str, raw: &str) -> Result<u32, String> {
    let (min, max) = if label.starts_with("Smoothing") {
        (
            lumos_core::als::MIN_SMOOTHING_SECS,
            lumos_core::als::MAX_SMOOTHING_SECS,
        )
    } else {
        (
            lumos_core::als::MIN_STALE_SECS,
            lumos_core::als::MAX_STALE_SECS,
        )
    };
    let value: u32 = raw
        .trim()
        .parse()
        .map_err(|_| format!("{label} must be a whole number"))?;
    if !(min..=max).contains(&value) {
        return Err(format!("{label} must be between {min} and {max} seconds"));
    }
    Ok(value)
}

fn labeled_input_field(
    label: &'static str,
    state: &Entity<InputState>,
    error: Option<&str>,
) -> impl IntoElement {
    let mut field = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .child(div().text_xs().text_color(theme::text_muted()).child(label))
        .child(Input::new(state).xsmall());
    if let Some(error) = error {
        field = field.child(
            div()
                .text_xs()
                .text_color(theme::status_alert())
                .child(SharedString::from(error.to_owned())),
        );
    }
    field
}

/// Quiet uppercase-style section label (DESIGN.md §3/§9) that groups
/// Schedule-tab content with whitespace instead of another card.
fn section_header(label: &'static str) -> impl IntoElement {
    div()
        .text_size(theme::type_section_label())
        .font_semibold()
        .text_color(theme::text_muted())
        .child(label)
}

/// Inline alert surface (DESIGN.md §5 status indicators): a tinted fill
/// and border from [`theme::warning_surface`] / [`theme::ok_surface`]
/// with an icon paired to the text so the state never relies on hue
/// alone. `is_error` selects the alert palette, otherwise success.
fn inline_alert(message: &str, is_error: bool) -> impl IntoElement {
    let (fill, border) = if is_error {
        theme::warning_surface()
    } else {
        theme::ok_surface()
    };
    div()
        .px(theme::space_12())
        .py(theme::space_8())
        .rounded(theme::radius_small())
        .bg(fill)
        .border_1()
        .border_color(border)
        .flex()
        .items_center()
        .gap(theme::space_8())
        .child(
            Icon::new(if is_error {
                IconName::TriangleAlert
            } else {
                IconName::CircleCheck
            })
            .size(px(13.0))
            .text_color(border),
        )
        .child(
            div()
                .text_xs()
                .text_color(theme::text_primary())
                .child(SharedString::from(message.to_owned())),
        )
}

fn level_readout_chip(
    label: &'static str,
    kelvin: u32,
    brightness: u8,
    accent: Hsla,
    active: bool,
) -> impl IntoElement {
    div()
        .px(theme::space_8())
        .py(theme::space_4())
        .rounded(theme::radius_small())
        .bg(if active {
            theme::bg_active_surface()
        } else {
            theme::bg_elevated()
        })
        .border_1()
        .border_color(if active {
            accent
        } else {
            theme::border_hairline()
        })
        .flex()
        .items_center()
        .gap(theme::space_8())
        .child(div().size(px(6.0)).rounded(theme::radius_pill()).bg(accent))
        .child(
            div()
                .text_xs()
                .font_semibold()
                .text_color(theme::text_primary())
                .font_features(theme::tabular_figures())
                .child(format!("{label}: {kelvin}K · {brightness}%")),
        )
}

fn phase_band_fill(phase: SolarPhase) -> Hsla {
    match phase {
        SolarPhase::Day | SolarPhase::PolarDay => theme::accent_cool().opacity(0.06),
        SolarPhase::SunriseTransition | SolarPhase::SunsetTransition => {
            theme::accent_warm().opacity(0.14)
        }
        // Muted neutral night wash on the token palette (replaces the
        // former raw indigo HSL literal).
        SolarPhase::Night | SolarPhase::PolarNight => theme::bg_active_surface().opacity(0.35),
        SolarPhase::Static => theme::bg_elevated().opacity(0.45),
        SolarPhase::Bedtime => theme::accent_warm().opacity(0.22),
    }
}

/// One painted label in the canvas top gutter.
struct CanvasLabel<'a> {
    text: &'a str,
    x: Pixels,
    right_aligned: bool,
    color: Hsla,
    semibold: bool,
}

/// Paints one small text label into the canvas top strip (the `pad_y`
/// gutter above the plot). Used for the live `Now` readout and the
/// preview/playback badge so live vs preview states are legible
/// without leaving the chart (DESIGN.md §5 charts and metrics).
fn paint_canvas_label(
    bounds: Bounds<Pixels>,
    pad_y: Pixels,
    label: &CanvasLabel,
    window: &mut Window,
) {
    let text = label.text;
    let font_size = theme::type_metadata();
    let mut font = font(".SystemUIFont");
    if label.semibold {
        font.weight = gpui_kit::gpui::FontWeight::SEMIBOLD;
    }
    let run = TextRun {
        len: text.len(),
        font,
        color: label.color,
        ..Default::default()
    };
    let layout = window
        .text_system()
        .layout_line(text, font_size, &[run], None);
    let label_w = layout.width;
    let origin_x = if label.right_aligned {
        bounds.right() - px(8.0) - label_w
    } else {
        label.x.max(bounds.left() + px(8.0))
    };
    // Baseline sits optically centered in the pad_y gutter: glyph
    // origins are baseline-relative, so center ascent within pad_y.
    let origin_y = bounds.top() + pad_y / 2.0 + layout.ascent / 2.0 + px(0.5);
    for shaped_run in &layout.runs {
        for glyph in &shaped_run.glyphs {
            let _ = window.paint_glyph(
                point(origin_x + glyph.position.x, origin_y + glyph.position.y),
                shaped_run.font_id,
                glyph.id,
                font_size,
                label.color,
            );
        }
    }
}

fn render_schedule_curve_canvas(
    curve: ScheduleCurve24h,
    mode: ScheduleMode,
    active_layer: CurveEditLayer,
    active_drag_target: Option<CurveDragTarget>,
    live_label: Option<String>,
    preview_label: Option<String>,
    weak_view: WeakEntity<LumosDashboardView>,
) -> impl IntoElement {
    canvas(
        |_bounds, _window, _cx| (),
        move |bounds: Bounds<Pixels>, (), window: &mut Window, _cx: &mut App| {
            let pad_y = px(10.0);
            // Live/preview annotations in the top gutter: the live `Now`
            // readout at the right, the preview/playback badge at the
            // left, so the sampled curve's state is legible at a glance.
            if let Some(text) = &live_label {
                paint_canvas_label(
                    bounds,
                    pad_y,
                    &CanvasLabel {
                        text,
                        x: bounds.left(),
                        right_aligned: true,
                        color: theme::text_muted().opacity(0.85),
                        semibold: false,
                    },
                    window,
                );
            }
            if let Some(text) = &preview_label {
                paint_canvas_label(
                    bounds,
                    pad_y,
                    &CanvasLabel {
                        text,
                        x: bounds.left() + px(8.0),
                        right_aligned: false,
                        color: theme::accent_warm(),
                        semibold: true,
                    },
                    window,
                );
            }
            let plot_left = bounds.left();
            let plot_top = bounds.top() + pad_y;
            let plot_w = bounds.size.width;
            let plot_h = (bounds.size.height - pad_y * 2.0).max(px(20.0));
            let plot_w_f = f32::from(plot_w);
            let plot_h_f = f32::from(plot_h);
            let plot_bottom = plot_top + plot_h;

            let map_point = |x_frac: f32, y_frac: f32| -> Point<Pixels> {
                point(plot_left + plot_w * x_frac, plot_top + plot_h * y_frac)
            };

            // 1. Solar Phase transition shading bands
            for band in &curve.phase_bands {
                let bx = plot_left + plot_w * band.start_x_frac;
                let bw = (plot_w * (band.end_x_frac - band.start_x_frac)).max(px(1.0));
                let band_bounds =
                    Bounds::new(point(bx, bounds.top()), size(bw, bounds.size.height));
                window.paint_quad(fill(band_bounds, phase_band_fill(band.phase)));
            }

            // 2. Subtle grid lines (4-hour intervals + 6500K / 50% horizontal guide)
            let grid_color = theme::border_hairline().opacity(0.65);
            for h in [4u32, 8, 12, 16, 20] {
                let gx = plot_left + plot_w * (h as f32 / 24.0);
                window.paint_quad(fill(
                    Bounds::new(point(gx, bounds.top()), size(px(1.0), bounds.size.height)),
                    grid_color,
                ));
            }
            for frac in [0.3889_f32, 0.5, 0.7556] {
                let gy = plot_top + plot_h * frac;
                window.paint_quad(fill(
                    Bounds::new(point(plot_left, gy), size(plot_w, px(1.0))),
                    grid_color,
                ));
            }

            // 3. Soft translucent fill under Color Temperature curve
            if let (Some(first), Some(last)) = (curve.samples.first(), curve.samples.last()) {
                let mut area = PathBuilder::fill();
                area.move_to(point(plot_left + plot_w * first.x_frac, plot_bottom));
                for pt in &curve.samples {
                    area.line_to(map_point(pt.x_frac, pt.kelvin_y_frac));
                }
                area.line_to(point(plot_left + plot_w * last.x_frac, plot_bottom));
                area.close();
                if let Ok(path) = area.build() {
                    window.paint_path(path, theme::accent_warm().opacity(0.08));
                }
            }

            // 4. Brightness dashed curve
            if let Some(first) = curve.samples.first() {
                let mut bright_path = PathBuilder::stroke(px(1.75)).dash_array(&[px(5.0), px(4.0)]);
                bright_path.move_to(map_point(first.x_frac, first.brightness_y_frac));
                for pt in curve.samples.iter().skip(1) {
                    bright_path.line_to(map_point(pt.x_frac, pt.brightness_y_frac));
                }
                if let Ok(path) = bright_path.build() {
                    window.paint_path(path, theme::status_green().opacity(0.85));
                }
            }

            // 5. Color Temperature curve painted in smooth color-matched segments
            for seg in curve.samples.windows(2) {
                let a = &seg[0];
                let b = &seg[1];
                let mid_k = ((a.kelvin + b.kelvin) * 0.5).round().clamp(1000.0, 10000.0) as u16;
                let mut k_path = PathBuilder::stroke(px(2.5));
                k_path.move_to(map_point(a.x_frac, a.kelvin_y_frac));
                k_path.line_to(map_point(b.x_frac, b.kelvin_y_frac));
                if let Ok(path) = k_path.build() {
                    window.paint_path(path, theme::kelvin_indicator_color(mid_k));
                }
            }

            // 6. Live `Now` indicator line + intersection dots
            let now_x = plot_left + plot_w * curve.now_x_frac;
            window.paint_quad(fill(
                Bounds::new(
                    point(now_x - px(0.75), bounds.top()),
                    size(px(1.5), bounds.size.height),
                ),
                theme::text_primary().opacity(0.75),
            ));
            let now_k_pt = map_point(
                curve.now_x_frac,
                crate::schedule_curve::kelvin_f32_to_y_frac(curve.now_kelvin),
            );
            let now_b_pt = map_point(
                curve.now_x_frac,
                crate::schedule_curve::brightness_f32_to_y_frac(curve.now_brightness),
            );
            window.paint_quad(quad(
                Bounds::new(now_k_pt - point(px(4.0), px(4.0)), size(px(8.0), px(8.0))),
                Corners::all(px(999.0)),
                theme::text_primary(),
                Edges::all(px(1.5)),
                theme::bg_elevated(),
                BorderStyle::Solid,
            ));
            window.paint_quad(quad(
                Bounds::new(now_b_pt - point(px(3.5), px(3.5)), size(px(7.0), px(7.0))),
                Corners::all(px(999.0)),
                theme::status_green(),
                Edges::all(px(1.0)),
                theme::bg_elevated(),
                BorderStyle::Solid,
            ));

            // 7. Draggable Day & Night handles
            for handle in &curve.handles {
                let center = map_point(handle.x_frac, handle.y_frac);
                let is_active = active_drag_target == Some(handle.target);
                let radius = if is_active { px(7.5) } else { px(6.0) };
                let fill_color = match handle.target {
                    CurveDragTarget::DayKelvin => theme::accent_cool(),
                    CurveDragTarget::NightKelvin => theme::accent_warm(),
                    CurveDragTarget::DayBrightness | CurveDragTarget::NightBrightness => {
                        theme::status_green()
                    }
                };
                let border_color = if is_active {
                    theme::text_primary()
                } else {
                    theme::bg_elevated()
                };
                let corner = if handle.target.is_kelvin() {
                    Corners::all(px(999.0))
                } else {
                    Corners::all(px(3.0))
                };
                window.paint_quad(quad(
                    Bounds::new(
                        center - point(radius, radius),
                        size(radius * 2.0, radius * 2.0),
                    ),
                    corner,
                    fill_color,
                    Edges::all(px(2.0)),
                    border_color,
                    BorderStyle::Solid,
                ));
            }

            // 8. Window-level mouse event handlers so dragging tracks outside plot bounds smoothly
            let plot_bounds = Bounds::new(point(plot_left, plot_top), size(plot_w, plot_h));

            let view_down = weak_view.clone();
            let curve_down = curve.clone();
            window.on_mouse_event(move |ev: &MouseDownEvent, phase, _window, cx| {
                if phase == DispatchPhase::Bubble
                    && ev.button == MouseButton::Left
                    && bounds.contains(&ev.position)
                {
                    let rel_x =
                        (f32::from(ev.position.x - plot_bounds.left())).clamp(0.0, plot_w_f);
                    let rel_y = (f32::from(ev.position.y - plot_bounds.top())).clamp(0.0, plot_h_f);
                    let y_frac = (rel_y / plot_h_f).clamp(0.0, 1.0);
                    if let Some(target) = resolve_curve_drag_target(
                        &curve_down,
                        mode,
                        active_layer,
                        CurveHitQuery {
                            x_px: rel_x,
                            y_px: rel_y,
                            plot_width_px: plot_w_f,
                            plot_height_px: plot_h_f,
                            hit_radius_px: 18.0,
                        },
                    ) {
                        cx.stop_propagation();
                        let _ = view_down.update(cx, |view, cx| {
                            view.curve_pointer_down = Some((rel_x, rel_y));
                            view.begin_curve_drag(target, y_frac, cx);
                        });
                    }
                }
            });

            let view_move = weak_view.clone();
            window.on_mouse_event(move |ev: &MouseMoveEvent, phase, _window, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                let is_dragging_view = view_move
                    .upgrade()
                    .is_some_and(|v| v.read(cx).curve_drag.is_active());
                if !is_dragging_view {
                    return;
                }
                let rel_y = (f32::from(ev.position.y - plot_bounds.top())).clamp(0.0, plot_h_f);
                let y_frac = (rel_y / plot_h_f).clamp(0.0, 1.0);
                cx.stop_propagation();
                let _ = view_move.update(cx, |view, cx| {
                    if ev.dragging() {
                        view.update_curve_drag_y(y_frac, cx);
                    } else {
                        // Released-move: commit only a real drag (#59). A
                        // click-sized release is left for the MouseUp
                        // handler below, which toggles the time-of-day
                        // preview instead of committing an edit — committing
                        // here first would cancel the drag and lose the click.
                        let rel_x = (ev.position.x - plot_bounds.left()).max(px(0.0));
                        let is_click = view.curve_pointer_down.is_some_and(|(dx, dy)| {
                            is_curve_click(
                                dx,
                                dy,
                                f32::from(rel_x),
                                f32::from(ev.position.y - plot_bounds.top()).clamp(0.0, plot_h_f),
                            )
                        });
                        view.update_curve_drag_y(y_frac, cx);
                        if is_click {
                            // Leave the drag active for MouseUp to resolve
                            // as a preview toggle; still swallow the event.
                            return;
                        }
                        view.commit_curve_drag(cx);
                        view.curve_pointer_down = None;
                    }
                });
            });

            let view_up = weak_view;
            window.on_mouse_event(move |ev: &MouseUpEvent, phase, _window, cx| {
                if phase != DispatchPhase::Bubble || ev.button != MouseButton::Left {
                    return;
                }
                let is_dragging_view = view_up
                    .upgrade()
                    .is_some_and(|v| v.read(cx).curve_drag.is_active());
                if !is_dragging_view {
                    return;
                }
                let rel_x = (f32::from(ev.position.x - plot_bounds.left())).clamp(0.0, plot_w_f);
                let rel_y = (f32::from(ev.position.y - plot_bounds.top())).clamp(0.0, plot_h_f);
                let y_frac = (rel_y / plot_h_f).clamp(0.0, 1.0);
                cx.stop_propagation();
                let _ = view_up.update(cx, |view, cx| {
                    view.update_curve_drag_y(y_frac, cx);
                    let is_click = view
                        .curve_pointer_down
                        .is_some_and(|(dx, dy)| is_curve_click(dx, dy, rel_x, rel_y));
                    view.curve_pointer_down = None;
                    if is_click {
                        // Near-stationary release: a click, not a drag edit.
                        // Cancel the drag (no config patch) and toggle the
                        // time-of-day preview at the clicked minute (#59).
                        view.curve_drag.cancel();
                        let minute = minute_of_day_from_x_frac(rel_x / plot_w_f.max(f32::EPSILON));
                        view.toggle_curve_preview(minute, cx);
                    } else {
                        view.commit_curve_drag(cx);
                    }
                });
            });
        },
    )
    .size_full()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn als_status_line_reports_sensor_and_live_lux() {
        assert!(als_status_line(None).contains("older daemon"));
        assert!(als_status_line(Some(&AlsStatus::default())).contains("No ambient light sensor"));

        let status = AlsStatus {
            mode: AlsMode::Auto,
            sensor_available: true,
            sensor_source: Some("windows_light_sensor".to_owned()),
            raw_lux: Some(212.34),
            smoothed_lux: Some(198.0),
            sample_age_secs: 3,
        };
        let line = als_status_line(Some(&status));
        assert!(line.contains("windows_light_sensor"), "{line}");
        assert!(line.contains("212.3 lux"), "{line}");
        assert!(line.contains("198.0 lux"), "{line}");
        assert!(line.contains("3s old"), "{line}");

        // Sensor seen but no sample yet: n/a readings, never a fake 0.
        let pending = AlsStatus {
            sensor_available: true,
            ..AlsStatus::default()
        };
        let line = als_status_line(Some(&pending));
        assert!(line.contains("sensor present"), "{line}");
        assert!(line.contains("Raw n/a"), "{line}");
    }

    #[test]
    fn als_parse_secs_validates_ranges_per_field() {
        assert_eq!(als_parse_secs("Smoothing seconds", "15").unwrap(), 15);
        assert_eq!(als_parse_secs("Smoothing seconds", " 300 ").unwrap(), 300);
        assert_eq!(als_parse_secs("Stale timeout seconds", "10").unwrap(), 10);
        assert_eq!(
            als_parse_secs("Stale timeout seconds", "3600").unwrap(),
            3600
        );

        let err = als_parse_secs("Smoothing seconds", "0").unwrap_err();
        assert!(err.contains("Smoothing seconds"), "{err}");
        assert!(als_parse_secs("Smoothing seconds", "301").is_err());
        assert!(als_parse_secs("Stale timeout seconds", "9").is_err());
        assert!(als_parse_secs("Stale timeout seconds", "3601").is_err());
        assert!(als_parse_secs("Smoothing seconds", "abc").is_err());
        assert!(als_parse_secs("Smoothing seconds", "").is_err());
        assert!(als_parse_secs("Smoothing seconds", "1.5").is_err());
    }

    #[test]
    fn sidebar_nav_groups_cover_every_tab_once_in_order() {
        let grouped: Vec<_> = DashboardTab::GROUPS
            .iter()
            .flat_map(|(_, tabs)| tabs.iter().copied())
            .collect();
        assert_eq!(grouped, DashboardTab::ALL.to_vec());
    }

    #[test]
    fn als_fmt_lux_formats_one_decimal_and_rejects_non_finite() {
        assert_eq!(als_fmt_lux(212.34), "212.3 lux");
        assert_eq!(als_fmt_lux(0.0), "0.0 lux");
        assert_eq!(als_fmt_lux(f64::NAN), "n/a");
        assert_eq!(als_fmt_lux(f64::INFINITY), "n/a");
    }
}
