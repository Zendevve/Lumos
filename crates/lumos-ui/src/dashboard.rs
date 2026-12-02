//! Persistent resizable `880x580` Lumos Dashboard window with live status header,
//! 4-tab sidebar navigation, and interactive 24-hour circadian Schedule tab.

use std::time::Duration;

use chrono::{Duration as ChronoDuration, Utc};
use gpui_kit::component::button::{Button, ButtonCustomVariant, ButtonVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{
    Disableable as _, Icon, IconName, Sizable, Size, StyledExt as _, TitleBar,
};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    AnyWindowHandle, App, AppContext, BorderStyle, Bounds, Context, Corners, DispatchPhase, Edges,
    Entity, FocusHandle, Focusable, Hsla, InteractiveElement as _, IntoElement, KeyDownEvent,
    Keystroke, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement,
    PathBuilder, Pixels, Point, Render, SharedString, Styled, Subscription, WeakEntity, Window,
    canvas, div, fill, point, px, quad, size,
};
use lumos_core::config::{HotkeysConfig, LumosConfig, ScheduleMode};
use lumos_core::ipc::{DaemonStatus, PauseMode, UpdateConfigParams};
use lumos_core::schedule::SolarPhase;
use lumos_core::state::OverrideSource;
use lumos_display::registry::GammaRangeStatus;

use crate::app_state::{UacReactivateTarget, UiSharedState};
use crate::hotkeys_tab::{
    HotkeySlot, HotkeysTabCallbacks, HotkeysTabKeyResult, HotkeysTabProps, HotkeysTabState,
    build_ddcci_eeprom_delta_patch, build_ddcci_eeprom_interval_patch, build_ddcci_enabled_patch,
    build_gamma_watchdog_interval_patch, build_restore_gamma_on_exit_patch,
    render_hotkeys_and_system_tab,
};
use crate::ipc_client::{ConnectionState, UiCommand};
use crate::logic::{
    StatusTone, build_autostart_patch, build_coordinates_patch, build_manual_times_patch,
    build_pause_on_fullscreen_patch, build_schedule_mode_patch, format_solar_countdown_at,
    format_solar_phase_label, format_status_pill, is_status_paused, normalize_hhmm,
    parse_coordinates, should_show_hdr_setup_banner,
};
use crate::schedule_curve::{
    CurveDragTarget, CurveEditLayer, CurveHitQuery, ScheduleCurve24h, ScheduleCurveDragTracker,
    build_schedule_hardware_brightness_patch, build_transition_minutes_patch,
    parse_transition_minutes, resolve_curve_drag_target, sample_schedule_curve_24h,
};
use crate::{cap_badge, color_mode_accent, icon_surface_variant, pill_button_variant, theme};

/// Dashboard logical default dimensions (`880x580`).
pub const DASHBOARD_LOGICAL_WIDTH: f32 = 880.0;
pub const DASHBOARD_LOGICAL_HEIGHT: f32 = 580.0;

const LIVE_REFRESH_INTERVAL: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum DashboardTab {
    #[default]
    Schedule,
    Displays,
    ProfilesAndApps,
    HotkeysAndSystem,
}

impl DashboardTab {
    const ALL: [Self; 4] = [
        Self::Schedule,
        Self::Displays,
        Self::ProfilesAndApps,
        Self::HotkeysAndSystem,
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
    curve_edit_layer: CurveEditLayer,
    curve_drag: ScheduleCurveDragTracker,
    hotkeys_tab: HotkeysTabState,
    local_feedback: Option<(String, bool)>,
    seen_saved_revision: u64,

    lat_input: Entity<InputState>,
    lon_input: Entity<InputState>,
    sunrise_input: Entity<InputState>,
    sunset_input: Entity<InputState>,
    transition_input: Entity<InputState>,
    inputs_hydrated: bool,

    _subscriptions: Vec<Subscription>,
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

        let lat_input = cx.new(|cx| InputState::new(window, cx).placeholder("e.g. 14.5995"));
        let lon_input = cx.new(|cx| InputState::new(window, cx).placeholder("e.g. 120.9842"));
        let sunrise_input = cx.new(|cx| InputState::new(window, cx).placeholder("06:30"));
        let sunset_input = cx.new(|cx| InputState::new(window, cx).placeholder("18:00"));
        let transition_input = cx.new(|cx| InputState::new(window, cx).placeholder("45"));

        let mut subscriptions = Vec::new();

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

        subscriptions.push(cx.observe_in(&shared, window, |this, shared, window, cx| {
            this.on_shared_state_updated(shared, window, cx);
        }));

        let shared_close = shared.clone();
        window.on_window_should_close(cx, move |window, cx| {
            shared_close.update(cx, |state, cx| {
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

        let (initial_config, initial_saved_rev) = {
            let s = shared.read(cx);
            (s.config.clone(), s.last_saved_revision)
        };

        let mut view = Self {
            focus_handle,
            window_handle,
            hwnd,
            shared,
            active_tab: initial_tab,
            curve_edit_layer: CurveEditLayer::Temperature,
            curve_drag: ScheduleCurveDragTracker::new(),
            hotkeys_tab: HotkeysTabState::new(),
            local_feedback: None,
            seen_saved_revision: initial_saved_rev,
            lat_input,
            lon_input,
            sunrise_input,
            sunset_input,
            transition_input,
            inputs_hydrated: false,
            _subscriptions: subscriptions,
        };

        if let Some(cfg) = &initial_config {
            view.hydrate_inputs(cfg, window, cx);
            view.inputs_hydrated = true;
        }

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
        let (cfg, saved_rev, rpc_feedback) = {
            let s = shared.read(cx);
            (
                s.config.clone(),
                s.last_saved_revision,
                s.settings_feedback.clone(),
            )
        };

        if saved_rev != self.seen_saved_revision {
            self.seen_saved_revision = saved_rev;
            if self.active_tab == DashboardTab::Schedule {
                self.local_feedback = Some(("Schedule saved".to_owned(), false));
            }
        } else if let Some((msg, true)) = rpc_feedback
            && self.active_tab == DashboardTab::Schedule
        {
            self.local_feedback = Some((msg, true));
        }

        if let Some(cfg) = &cfg {
            let any_focused = self.any_schedule_input_focused(window, cx);
            if !self.inputs_hydrated || !any_focused {
                self.hydrate_inputs(cfg, window, cx);
                self.inputs_hydrated = true;
            }
        }
        cx.notify();
    }

    fn any_schedule_input_focused(&self, window: &Window, cx: &App) -> bool {
        [
            &self.lat_input,
            &self.lon_input,
            &self.sunrise_input,
            &self.sunset_input,
            &self.transition_input,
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
        let transition_text = config.schedule.transition_minutes.to_string();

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
    }

    fn select_tab(&mut self, tab: DashboardTab, cx: &mut Context<Self>) {
        if tab != DashboardTab::HotkeysAndSystem {
            self.hotkeys_tab.cancel_capture();
        }
        self.active_tab = tab;
        self.shared.update(cx, |s, _| {
            s.last_dashboard_tab = tab;
        });
        cx.notify();
    }

    fn send_config_patch(&mut self, patch: serde_json::Value, cx: &mut Context<Self>) {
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

    fn on_setup_hdr(&mut self, cx: &mut Context<Self>) {
        let reactivate = Some(UacReactivateTarget {
            window_handle: self.window_handle,
            hwnd: self.hwnd,
            flyout: None,
        });
        self.shared.update(cx, |s, cx| {
            s.trigger_setup_hdr(reactivate, cx);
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

    fn on_apply_solar(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let lat = self.lat_input.read(cx).value();
        let lon = self.lon_input.read(cx).value();
        match parse_coordinates(&lat, &lon) {
            Ok((lat_val, lon_val)) => {
                self.shared.update(cx, |s, _| {
                    if let Some(cfg) = s.config.as_mut() {
                        cfg.schedule.mode = ScheduleMode::Solar;
                        cfg.schedule.latitude = Some(lat_val);
                        cfg.schedule.longitude = Some(lon_val);
                    }
                });
                self.send_config_patch(build_coordinates_patch(lat_val, lon_val), cx);
            }
            Err(err) => {
                self.local_feedback = Some((err, true));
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
            }
        });
        self.send_config_patch(build_transition_minutes_patch(minutes), cx);
    }

    fn on_toggle_schedule_hardware_brightness(&mut self, checked: bool, cx: &mut Context<Self>) {
        self.shared.update(cx, |s, _| {
            if let Some(cfg) = s.config.as_mut() {
                cfg.schedule.schedule_hardware_brightness = checked;
            }
        });
        self.send_config_patch(build_schedule_hardware_brightness_patch(checked), cx);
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
        let can_return_to_auto = status.is_some_and(|s| {
            is_status_paused(s) || s.active_source != OverrideSource::Scheduled.label()
        });
        let phase_label = status.map_or("Waiting for daemon", |s| {
            format_solar_phase_label(s.solar_phase)
        });
        let override_source = status.map_or("offline", |s| s.active_source.as_str());
        let mode = config.map(|c| c.schedule.mode);
        let countdown = status.map_or_else(
            || match connection {
                ConnectionState::Disconnected(err) => err.clone(),
                _ => "Connecting to Lumos daemon...".to_owned(),
            },
            |s| format_solar_countdown_at(s.next_event.as_ref(), mode, Utc::now()),
        );

        let (retry_style, retry_border) = icon_surface_variant(false, cx);
        let (pause_style, pause_border) = icon_surface_variant(paused, cx);
        let (auto_style, auto_border) = pill_button_variant(false, Some(theme::accent_cool()), cx);

        let needs_hdr_setup = status.is_some_and(should_show_hdr_setup_banner);

        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .px(px(16.0))
            .py(px(12.0))
            .bg(theme::bg_card())
            .border_b_1()
            .border_color(theme::border_hairline())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .min_w_0()
                            .flex_1()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .flex_wrap()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .px(px(9.0))
                                            .py(px(3.0))
                                            .rounded(px(999.0))
                                            .bg(theme::bg_elevated())
                                            .border_1()
                                            .border_color(theme::border_hairline())
                                            .flex()
                                            .items_center()
                                            .gap(px(6.0))
                                            .child(
                                                div()
                                                    .size(px(7.0))
                                                    .rounded(px(999.0))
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
                                            .px(px(8.0))
                                            .py(px(3.0))
                                            .rounded(px(6.0))
                                            .bg(theme::bg_elevated())
                                            .border_1()
                                            .border_color(theme::border_hairline())
                                            .text_xs()
                                            .text_color(theme::text_secondary())
                                            .child(format!("Override Source: {override_source}")),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_semibold()
                                            .text_color(theme::kelvin_indicator_color(active_kelvin))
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
                                            .truncate()
                                            .child(format!("• {countdown}")),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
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
                        .px(px(10.0))
                        .py(px(7.0))
                        .rounded(px(8.0))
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

    fn render_sidebar(
        &self,
        status: Option<&DaemonStatus>,
        gamma_status: GammaRangeStatus,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let nav_buttons: Vec<_> = DashboardTab::ALL
            .into_iter()
            .map(|tab| {
                let selected = self.active_tab == tab;
                let style = ButtonCustomVariant::new(cx)
                    .color(if selected {
                        theme::bg_active_surface()
                    } else {
                        theme::bg_card()
                    })
                    .foreground(if selected {
                        theme::text_primary()
                    } else {
                        theme::text_secondary()
                    })
                    .hover(theme::bg_elevated())
                    .active(theme::bg_active_surface());
                let border = if selected {
                    theme::accent_cool()
                } else {
                    theme::border_hairline()
                };
                Button::new(tab.id())
                    .w_full()
                    .justify_start()
                    .small()
                    .custom(style)
                    .border_1()
                    .border_color(border)
                    .icon(tab.icon())
                    .label(tab.label())
                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                        this.select_tab(tab, cx);
                    }))
            })
            .collect();

        let monitor_count = status.map_or(0, |s| s.monitors.len());
        let unlocked =
            gamma_status.is_unlocked() || status.is_some_and(|s| s.extended_gamma_unlocked);

        div()
            .w(px(204.0))
            .flex_shrink_0()
            .h_full()
            .bg(theme::bg_card())
            .border_r_1()
            .border_color(theme::border_hairline())
            .p(px(12.0))
            .flex()
            .flex_col()
            .justify_between()
            .gap(px(12.0))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .px(px(6.0))
                            .pb(px(4.0))
                            .text_size(px(10.0))
                            .font_semibold()
                            .text_color(theme::text_muted())
                            .child("DASHBOARD"),
                    )
                    .children(nav_buttons),
            )
            .child(
                div()
                    .p(px(10.0))
                    .rounded(px(8.0))
                    .bg(theme::bg_elevated())
                    .border_1()
                    .border_color(theme::border_hairline())
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(
                        div()
                            .text_xs()
                            .font_semibold()
                            .text_color(theme::text_primary())
                            .child(format!("{monitor_count} Active Monitor(s)")),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(if unlocked {
                                theme::status_green()
                            } else {
                                theme::accent_warm()
                            })
                            .child(if unlocked {
                                "Extended Gamma: Unlocked"
                            } else {
                                "Extended Gamma: Locked"
                            }),
                    ),
            )
    }

    fn render_schedule_tab(
        &self,
        config: Option<&LumosConfig>,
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
        let (apply_manual_style, apply_manual_border) = icon_surface_variant(false, cx);
        let (apply_trans_style, apply_trans_border) = icon_surface_variant(false, cx);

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
            None => "Drag Day or Night handles vertically to adjust Color Temperature & Brightness (commits on release)".to_owned(),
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
                    format!(
                        "Sunrise {sr} • Sunset {ss}{fb} • {}m ramp",
                        preview_schedule.transition_minutes
                    )
                }
                _ => format!(
                    "{} • {}m ramp",
                    format_solar_phase_label(curve.now_phase),
                    preview_schedule.transition_minutes
                ),
            },
        };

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

        div()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .when_some(self.local_feedback.as_ref(), |this, (msg, is_err)| {
                let accent = if *is_err {
                    theme::status_alert()
                } else {
                    theme::status_green()
                };
                this.child(
                    div()
                        .px(px(10.0))
                        .py(px(7.0))
                        .rounded(px(8.0))
                        .bg(theme::bg_card())
                        .border_1()
                        .border_color(accent)
                        .text_xs()
                        .text_color(accent)
                        .child(SharedString::from(msg.clone())),
                )
            })
            // 1. 24h Circadian Curve Card
            .child(
                div()
                    .p(px(12.0))
                    .rounded(px(10.0))
                    .bg(theme::bg_card())
                    .border_1()
                    .border_color(theme::border_hairline())
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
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
                                    .gap(px(6.0))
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
                            .gap(px(8.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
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
                                    .gap(px(10.0))
                                    .text_xs()
                                    .text_color(theme::text_muted())
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(4.0))
                                            .child(div().w(px(10.0)).h(px(2.0)).bg(theme::accent_warm()))
                                            .child("Kelvin"),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(4.0))
                                            .child(div().w(px(10.0)).h(px(2.0)).bg(theme::status_green()))
                                            .child("Brightness"),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(4.0))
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
                            .gap(px(6.0))
                            .child(
                                div()
                                    .w(px(46.0))
                                    .h_full()
                                    .flex()
                                    .flex_col()
                                    .justify_between()
                                    .items_end()
                                    .text_size(px(10.0))
                                    .text_color(theme::text_muted())
                                    .child("10000K")
                                    .child("6500K")
                                    .child("3200K")
                                    .child("1000K"),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .h_full()
                                    .rounded(px(8.0))
                                    .bg(theme::bg_canvas())
                                    .border_1()
                                    .border_color(theme::border_hairline())
                                    .overflow_hidden()
                                    .child(render_schedule_curve_canvas(
                                        curve_for_canvas,
                                        curve_mode,
                                        curve_layer,
                                        active_drag.map(|(t, _)| t),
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
                                    .text_size(px(10.0))
                                    .text_color(theme::text_muted())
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
                            .text_size(px(10.0))
                            .text_color(theme::text_muted())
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
                    ),
            )
            // 2. Schedule Mode & Coordinates / Manual Times Card
            .child(
                div()
                    .p(px(12.0))
                    .rounded(px(10.0))
                    .bg(theme::bg_card())
                    .border_1()
                    .border_color(theme::border_hairline())
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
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
                                    .gap(px(6.0))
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
                                .items_end()
                                .gap(px(8.0))
                                .child(labeled_input_field("Latitude (-90..90)", &self.lat_input))
                                .child(labeled_input_field("Longitude (-180..180)", &self.lon_input))
                                .child(
                                    Button::new("dash-apply-solar")
                                        .compact()
                                        .small()
                                        .custom(apply_style)
                                        .border_1()
                                        .border_color(apply_border)
                                        .label("Apply Coordinates")
                                        .disabled(config.is_none())
                                        .on_click(cx.listener(|this, _ev, window, cx| {
                                            this.on_apply_solar(window, cx);
                                        })),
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
                                .gap(px(8.0))
                                .child(labeled_input_field("Manual Sunrise (HH:MM)", &self.sunrise_input))
                                .child(labeled_input_field("Manual Sunset (HH:MM)", &self.sunset_input))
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
                    }),
            )
            // 3. Transitions & Hardware Brightness Card
            .child(
                div()
                    .p(px(12.0))
                    .rounded(px(10.0))
                    .bg(theme::bg_card())
                    .border_1()
                    .border_color(theme::border_hairline())
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .child(
                        div()
                            .flex()
                            .items_end()
                            .justify_between()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .flex()
                                    .items_end()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .w(px(160.0))
                                            .child(labeled_input_field(
                                                "Transition Minutes (0–180)",
                                                &self.transition_input,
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
                                    .gap(px(4.0))
                                    .children(quick_transition_chips),
                            ),
                    )
                    .child(div().h(px(1.0)).w_full().bg(theme::border_hairline()))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.0))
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
                    ),
            )
    }

    fn render_displays_placeholder(
        &self,
        status: Option<&DaemonStatus>,
        config: Option<&LumosConfig>,
    ) -> impl IntoElement {
        let monitors = status.map(|s| s.monitors.as_slice()).unwrap_or(&[]);
        let rows: Vec<_> = monitors
            .iter()
            .map(|m| {
                let sync = config
                    .and_then(|c| c.monitors.get(&m.id))
                    .is_none_or(|mc| mc.sync_with_master);
                let color_mode = m.color_mode();
                div()
                    .p(px(10.0))
                    .rounded(px(8.0))
                    .bg(theme::bg_elevated())
                    .border_1()
                    .border_color(theme::border_hairline())
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .text_xs()
                                    .font_semibold()
                                    .text_color(theme::text_primary())
                                    .child(SharedString::from(m.friendly_name.clone())),
                            )
                            .when_some(
                                color_mode.badge().zip(color_mode_accent(color_mode)),
                                |this, (badge, color)| this.child(cap_badge(badge, color)),
                            )
                            .when(m.supports_ddcci, |this| {
                                this.child(cap_badge("DDC", theme::accent_cool()))
                            })
                            .when(!m.supports_ddcci && m.supports_wmi_brightness, |this| {
                                this.child(cap_badge("WMI", theme::accent_cool()))
                            }),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme::text_secondary())
                            .child(format!(
                                "{}K • {}",
                                m.current_kelvin,
                                if sync {
                                    "Synced with Master"
                                } else {
                                    "Independent"
                                }
                            )),
                    )
            })
            .collect();

        placeholder_tab_card(
            "Displays & Per-Monitor Calibration",
            "Per-Monitor Calibration Offsets, Sync with Master, Custom Tint RGB sliders, and Color Backend overrides arrive in the Displays editor (#6).",
            rows,
            "No active monitors reported yet.",
        )
    }

    fn render_profiles_placeholder(&self, config: Option<&LumosConfig>) -> impl IntoElement {
        let mut rows = Vec::new();
        if let Some(cfg) = config {
            for (name, prof) in &cfg.profiles {
                rows.push(
                    div()
                        .p(px(10.0))
                        .rounded(px(8.0))
                        .bg(theme::bg_elevated())
                        .border_1()
                        .border_color(theme::border_hairline())
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .text_color(theme::text_primary())
                                .child(SharedString::from(format!("Profile: {name}"))),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme::text_secondary())
                                .child(format!(
                                    "{}K • SW {}%{}",
                                    prof.kelvin,
                                    prof.software_brightness,
                                    prof.hardware_brightness
                                        .map_or_else(String::new, |hw| format!(" • HW {hw}%"))
                                )),
                        ),
                );
            }
            for rule in &cfg.app_rules {
                rows.push(
                    div()
                        .p(px(10.0))
                        .rounded(px(8.0))
                        .bg(theme::bg_elevated())
                        .border_1()
                        .border_color(theme::border_hairline())
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .text_color(theme::text_primary())
                                .child(SharedString::from(format!(
                                    "App Rule: {}",
                                    rule.process_name
                                ))),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme::text_secondary())
                                .child(format!(
                                    "{:?}{}",
                                    rule.action,
                                    rule.profile_name
                                        .as_deref()
                                        .map_or_else(String::new, |p| format!(" ({p})"))
                                )),
                        ),
                );
            }
        }

        placeholder_tab_card(
            "Preset Profiles & App Rules",
            "Full Preset Profile CRUD (including Custom Tint) and Foreground App Rule management arrive in the Profiles & Apps editor (#7).",
            rows,
            "No custom profiles or app rules configured yet.",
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

    fn on_toggle_autostart(&mut self, checked: bool, _window: &mut Window, cx: &mut Context<Self>) {
        self.hotkeys_tab.clear_hint();
        self.shared.update(cx, |s, _| {
            if let Some(cfg) = s.config.as_mut() {
                cfg.general.autostart = checked;
            }
        });
        self.send_config_patch(build_autostart_patch(checked), cx);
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
        let clamped = delta.clamp(2, 100);
        self.shared.update(cx, |s, _| {
            if let Some(cfg) = s.config.as_mut() {
                cfg.ddcci.eeprom_min_delta_percent = clamped;
            }
        });
        self.send_config_patch(build_ddcci_eeprom_delta_patch(clamped), cx);
    }

    fn on_set_ddcci_interval(&mut self, secs: u64, _window: &mut Window, cx: &mut Context<Self>) {
        self.hotkeys_tab.clear_hint();
        let clamped = secs.max(60);
        self.shared.update(cx, |s, _| {
            if let Some(cfg) = s.config.as_mut() {
                cfg.ddcci.eeprom_min_interval_secs = clamped;
            }
        });
        self.send_config_patch(build_ddcci_eeprom_interval_patch(clamped), cx);
    }

    fn on_unlock_gamma(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let reactivate = Some(UacReactivateTarget {
            window_handle: self.window_handle,
            hwnd: self.hwnd,
            flyout: None,
        });
        self.shared.update(cx, |s, cx| {
            s.trigger_unlock_gamma(reactivate, cx);
        });
    }

    fn render_hotkeys_tab(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui_kit::gpui::Div {
        let (status, config, gamma_status, uac_in_progress, gamma_notice, rpc_feedback) = {
            let s = self.shared.read(cx);
            (
                s.status.clone(),
                s.config.clone(),
                s.gamma_status,
                s.uac_in_progress,
                s.gamma_notice.clone(),
                s.settings_feedback.clone(),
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
            },
            window,
            cx,
            HotkeysTabCallbacks {
                on_begin_capture: Self::on_begin_hotkey_capture,
                on_cancel_capture: Self::on_cancel_hotkey_capture,
                on_clear_slot: Self::on_clear_hotkey_slot,
                on_reset_hotkeys: Self::on_reset_hotkeys_defaults,
                on_toggle_autostart: Self::on_toggle_autostart,
                on_toggle_fullscreen: Self::on_toggle_fullscreen,
                on_toggle_restore_gamma: Self::on_toggle_restore_gamma,
                on_set_watchdog_interval: Self::on_set_watchdog_interval,
                on_toggle_ddcci_enabled: Self::on_toggle_ddcci_enabled,
                on_set_ddcci_delta: Self::on_set_ddcci_delta,
                on_set_ddcci_interval: Self::on_set_ddcci_interval,
                on_unlock_gamma: Self::on_unlock_gamma,
            },
        )
    }
}

impl Render for LumosDashboardView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (connection, status, config, gamma_status, uac_in_progress, hdr_setup_notice) = {
            let s = self.shared.read(cx);
            (
                s.connection.clone(),
                s.status.clone(),
                s.config.clone(),
                s.gamma_status,
                s.uac_in_progress,
                s.hdr_setup_notice.clone(),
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
                if ev.keystroke.key == "escape" && this.curve_drag.is_active() {
                    this.curve_drag.cancel();
                    cx.notify();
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
                                        this.child(self.render_schedule_tab(config.as_ref(), cx))
                                    })
                                    .when(self.active_tab == DashboardTab::Displays, |this| {
                                        this.child(self.render_displays_placeholder(
                                            status.as_ref(),
                                            config.as_ref(),
                                        ))
                                    })
                                    .when(
                                        self.active_tab == DashboardTab::ProfilesAndApps,
                                        |this| {
                                            this.child(
                                                self.render_profiles_placeholder(config.as_ref()),
                                            )
                                        },
                                    )
                                    .when(
                                        self.active_tab == DashboardTab::HotkeysAndSystem,
                                        |this| this.child(self.render_hotkeys_tab(window, cx)),
                                    ),
                            ),
                    ),
            )
    }
}

fn labeled_input_field(label: &'static str, state: &Entity<InputState>) -> impl IntoElement {
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .child(div().text_xs().text_color(theme::text_muted()).child(label))
        .child(Input::new(state).xsmall())
}

fn level_readout_chip(
    label: &'static str,
    kelvin: u32,
    brightness: u8,
    accent: Hsla,
    active: bool,
) -> impl IntoElement {
    div()
        .px(px(8.0))
        .py(px(4.0))
        .rounded(px(6.0))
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
        .gap(px(6.0))
        .child(div().size(px(6.0)).rounded(px(999.0)).bg(accent))
        .child(
            div()
                .text_xs()
                .font_semibold()
                .text_color(theme::text_primary())
                .child(format!("{label}: {kelvin}K · {brightness}%")),
        )
}

fn placeholder_tab_card(
    title: &'static str,
    description: &'static str,
    rows: Vec<gpui_kit::gpui::Div>,
    empty_label: &'static str,
) -> impl IntoElement {
    div()
        .p(px(14.0))
        .rounded(px(10.0))
        .bg(theme::bg_card())
        .border_1()
        .border_color(theme::border_hairline())
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(
                    div()
                        .text_sm()
                        .font_semibold()
                        .text_color(theme::text_primary())
                        .child(title),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme::text_secondary())
                        .child(description),
                ),
        )
        .child(div().h(px(1.0)).w_full().bg(theme::border_hairline()))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .when(rows.is_empty(), |this| {
                    this.child(
                        div()
                            .text_xs()
                            .text_color(theme::text_muted())
                            .child(empty_label),
                    )
                })
                .children(rows),
        )
}

fn phase_band_fill(phase: SolarPhase) -> Hsla {
    match phase {
        SolarPhase::Day | SolarPhase::PolarDay => theme::accent_cool().opacity(0.06),
        SolarPhase::SunriseTransition | SolarPhase::SunsetTransition => {
            theme::accent_warm().opacity(0.14)
        }
        SolarPhase::Night | SolarPhase::PolarNight => Hsla {
            h: 235.0 / 360.0,
            s: 0.35,
            l: 0.25,
            a: 0.16,
        },
        SolarPhase::Static => theme::bg_elevated().opacity(0.45),
    }
}

fn render_schedule_curve_canvas(
    curve: ScheduleCurve24h,
    mode: ScheduleMode,
    active_layer: CurveEditLayer,
    active_drag_target: Option<CurveDragTarget>,
    weak_view: WeakEntity<LumosDashboardView>,
) -> impl IntoElement {
    canvas(
        |_bounds, _window, _cx| (),
        move |bounds: Bounds<Pixels>, (), window: &mut Window, _cx: &mut App| {
            let pad_y = px(10.0);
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
                theme::bg_canvas(),
                BorderStyle::Solid,
            ));
            window.paint_quad(quad(
                Bounds::new(now_b_pt - point(px(3.5), px(3.5)), size(px(7.0), px(7.0))),
                Corners::all(px(999.0)),
                theme::status_green(),
                Edges::all(px(1.0)),
                theme::bg_canvas(),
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
                    theme::bg_canvas()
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
                        view.update_curve_drag_y(y_frac, cx);
                        view.commit_curve_drag(cx);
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
                let rel_y = (f32::from(ev.position.y - plot_bounds.top())).clamp(0.0, plot_h_f);
                let y_frac = (rel_y / plot_h_f).clamp(0.0, 1.0);
                cx.stop_propagation();
                let _ = view_up.update(cx, |view, cx| {
                    view.update_curve_drag_y(y_frac, cx);
                    view.commit_curve_drag(cx);
                });
            });
        },
    )
    .size_full()
}
