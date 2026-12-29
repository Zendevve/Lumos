//! On-demand GPUI control flyout and settings dashboard powered by `gpui-kit`.
#![forbid(unsafe_code)]

mod app_state;
pub(crate) mod brand;
mod dashboard;
pub mod displays_tab;
pub mod hotkeys_tab;
pub mod ipc_client;
pub mod logic;
pub mod profiles_tab;
pub mod schedule_curve;
mod settings;
pub mod theme;

use std::time::{Duration, Instant};

use chrono::Utc;
use futures::StreamExt;
use futures::channel::mpsc::unbounded;
use gpui_kit::assets::Assets;
use gpui_kit::component::button::{Button, ButtonCustomVariant, ButtonVariants};
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Disableable as _, Icon, IconName, Sizable, Size, StyledExt as _};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    AnyWindowHandle, App, AppContext, ClickEvent, Context, Entity, FocusHandle, Focusable, Hsla,
    InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement, QuitMode, Render,
    SharedString, Styled, Subscription, Window, application, div, px,
};
use lumos_core::config::{AppRuleAction, LumosConfig, ScheduleMode};
use lumos_core::ipc::{
    ApplyProfileParams, ColorBackendKind, DaemonStatus, MonitorColorMode, MonitorStatus, PauseMode,
    SetMonitorPauseParams, SetOverrideParams, SetPauseParams, UpdateConfigParams,
};
use lumos_core::schedule::SolarPhase;
use lumos_win32::flyout::{
    FlyoutPlacement, apply_flyout_hwnd_bounds, hide_flyout_hwnd, resolve_tray_flyout_placement,
    show_and_activate_flyout_hwnd,
};
use lumos_win32::ui_instance::{UiStartupRole, acquire_ui_instance_or_signal_for};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use tracing::{info, warn};

use crate::app_state::{
    UacReactivateTarget, UiSharedState, apply_pending_dashboard_restore, handle_wake_target,
    open_or_focus_dashboard,
};
use crate::brand::lockup_icon;
use crate::ipc_client::{ConnectionState, IpcBridge, UiCommand};
use crate::logic::{
    BrightnessControlState, BrightnessMethod, GrayscaleControlState, HardwareDebounceTracker,
    MAX_KELVIN, MIN_KELVIN, SliderSyncGuard, StatusTone, TargetSelection, active_preset_key,
    als_flyout_chip_label, apply_optimistic_monitor_sync, build_app_rules_patch,
    build_autostart_patch, build_brightness_override, build_coordinates_patch,
    build_manual_times_patch, build_monitor_sync_patch, build_pause_on_fullscreen_patch,
    build_schedule_mode_patch, format_solar_countdown_at, format_solar_phase_label,
    format_status_pill, is_monitor_paused, is_status_paused, manual_offset_active,
    monitor_display_name_for, monitor_pause_label, normalize_hhmm, parse_coordinates,
    remove_app_rule, resolve_brightness_for_target, resolve_color_temp_control,
    resolve_grayscale_control, resolve_kelvin_for_target_with_config, resolve_override_dispatch,
    should_show_hdr_setup_banner, timed_profile_label, upsert_app_rule, visible_monitors,
};
use crate::settings::{SettingsCallbacks, SettingsViewProps, render_settings_drawer};

pub use lumos_win32::ui_instance::UiWakeTarget as UiLaunchTarget;

/// Flyout logical dimensions (`360x440` logical px per PRD / spec).
pub const FLYOUT_LOGICAL_WIDTH: f32 = 360.0;
pub const FLYOUT_LOGICAL_HEIGHT: f32 = 440.0;

/// Grace duration after all UI windows are closed or hidden before full GPUI/DirectX teardown.
pub const IDLE_EXIT_GRACE: Duration = Duration::from_secs(15);

thread_local! {
    /// Per-slider trackpad pixel remainders (#79), keyed by the
    /// `SliderState` entity id: slider entities outlive any single
    /// render (the draft-state pattern used across the views), so the
    /// accumulator persists across renders and scroll events instead of
    /// resetting with each rebuilt element tree. GPUI runs on one UI
    /// thread, so a thread-local is race-free; dead entities' entries
    /// are inert (slotmap ids are never reused with the same version).
    static SLIDER_WHEEL_PIXEL_ACCUMULATORS: std::cell::RefCell<
        std::collections::HashMap<
            gpui_kit::gpui::EntityId,
            crate::logic::WheelPixelAccumulator,
        >,
    > = std::cell::RefCell::new(std::collections::HashMap::new());
}

/// Wraps a slider element so mouse-wheel scrolling over it steps the
/// slider (#79): vertical/horizontal notches move the thumb by the same
/// increment as an arrow key (`SliderState::step_thumb`), which emits
/// the existing `Change` + `Release` events — so every draft/commit
/// subscription (including hardware release-commit) behaves exactly as
/// for a drag or key press. Consuming the scroll stops the enclosing
/// page from scrolling too; disabled sliders neither step nor consume.
/// Precise trackpad pixels accumulate at ~120px per notch
/// (`WheelPixelAccumulator`) instead of stepping per event; sub-notch
/// pixel travel over the slider is consumed so the page does not scroll
/// while a notch accumulates.
pub(crate) fn slider_with_wheel(
    slider: &Entity<SliderState>,
    disabled: bool,
    element: Slider,
) -> gpui_kit::gpui::Div {
    let slider = slider.clone();
    let slider_id = slider.entity_id();
    div()
        .on_scroll(move |event, window, cx| {
            if disabled {
                return;
            }
            let notches = match event.delta {
                gpui_kit::gpui::ScrollDelta::Lines(point) => {
                    crate::logic::wheel_notches(point.y, point.x)
                }
                // Precise (trackpad) pixels carry no notch unit:
                // accumulate ~120px per step per slider entity.
                gpui_kit::gpui::ScrollDelta::Pixels(point) => {
                    let y = f32::from(point.y);
                    let x = f32::from(point.x);
                    let earned = SLIDER_WHEEL_PIXEL_ACCUMULATORS.with(|accumulators| {
                        accumulators
                            .borrow_mut()
                            .entry(slider_id)
                            .or_insert_with(crate::logic::WheelPixelAccumulator::new)
                            .push(y, x)
                    });
                    if earned == 0 {
                        cx.stop_propagation();
                    }
                    earned
                }
            };
            if notches == 0 {
                return;
            }
            let delta = {
                let state = slider.read(cx);
                crate::logic::wheel_step_delta(
                    notches,
                    state.step_value(),
                    state.min_value(),
                    state.max_value(),
                )
            };
            if delta == 0.0 {
                return;
            }
            slider.update(cx, |state, state_cx| {
                state.step_thumb(false, delta, window, state_cx);
            });
            cx.stop_propagation();
        })
        .child(element)
}

/// Formats a slider readout as `{value} {unit}` (e.g. `6500 K`, `85 %`).
/// Kept pure so the flyout's value typography (DESIGN.md §3 tabular
/// numerals) is exercised by tests without a window.
fn format_slider_value(value: u32, unit: &str) -> String {
    format!("{value} {unit}")
}

/// Launches the on-demand GPUI flyout UI (`lumos.exe --ui`).
pub fn run_ui() -> Result<(), Box<dyn std::error::Error>> {
    run_ui_with_target(UiLaunchTarget::Flyout)
}

/// Launches the on-demand GPUI UI process targeting either `Flyout` (`--ui`)
/// or `Dashboard` (`--ui --dashboard`), showing its window immediately.
pub fn run_ui_with_target(target: UiLaunchTarget) -> Result<(), Box<dyn std::error::Error>> {
    run_ui_with_options(target, false)
}

/// Launches the on-demand GPUI UI process like [`run_ui_with_target`], but
/// with `start_hidden` (`--ui --start-hidden`) no window is shown: a fresh
/// primary stays alive awaiting the next wake signal, and an existing
/// instance is left untouched instead of being signaled to show.
pub fn run_ui_with_options(
    target: UiLaunchTarget,
    start_hidden: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    lumos_win32::enable_per_monitor_dpi_awareness();

    // Non-signaling existence probe for hidden launches: when a primary is
    // already running, `acquire_ui_instance_or_signal_for` below would wake
    // it to show a window, contradicting `--start-hidden`. The probe mutex
    // guard (`Ok`) drops at the end of the statement; the benign race is a
    // primary exiting between probe and acquire, which then starts hidden.
    if start_hidden
        && matches!(
            lumos_win32::SingleInstanceMutex::acquire(lumos_win32::ui_instance::UI_MUTEX_NAME),
            Err(lumos_win32::Win32Error::AlreadyRunning(_))
        )
    {
        info!(
            ?target,
            "Lumos UI already running; --start-hidden launch leaving it untouched"
        );
        return Ok(());
    }

    let mut ui_guard = match acquire_ui_instance_or_signal_for(target) {
        Ok(UiStartupRole::SignaledExisting) => {
            info!(
                ?target,
                "Woke existing Lumos UI instance; launcher exiting cleanly"
            );
            return Ok(());
        }
        Ok(UiStartupRole::Primary(guard)) => guard,
        Err(err) => {
            warn!("Failed to acquire single-instance UI mutex ({err}); exiting");
            return Err(Box::new(err));
        }
    };

    let (wake_tx, wake_rx) = unbounded::<UiLaunchTarget>();
    if let Err(err) = ui_guard.spawn_wake_listener(move |wake_target| {
        let _ = wake_tx.unbounded_send(wake_target);
    }) {
        warn!("Failed to start UI wake listener: {err}");
    }

    let guard_cell = std::cell::RefCell::new(Some(ui_guard));
    let wake_rx_cell = std::cell::RefCell::new(Some(wake_rx));

    application()
        .with_assets(Assets)
        .with_quit_mode(QuitMode::Explicit)
        .run(move |cx: &mut App| {
            gpui_kit::init(cx);
            theme::apply_lumos_theme(cx);

            let Some(ui_guard) = guard_cell.borrow_mut().take() else {
                cx.quit();
                return;
            };
            let (ipc_bridge, mut ipc_rx) = IpcBridge::spawn();
            let shared = cx.new(|_| UiSharedState::new(ui_guard, ipc_bridge, target, start_hidden));

            // GPUI honors this for one-shot `with_animation` calls (renders
            // the end state immediately); Phase 4 durations additionally
            // collapse through `logic::effective_motion_duration`.
            let reduced_motion = shared.read(cx).reduced_motion;
            cx.set_reduce_motion(reduced_motion);
            info!(reduced_motion, "Reduced Motion read from Windows setting");

            let shared_ipc = shared.clone();
            cx.spawn(async move |cx| {
                while let Some(ev) = ipc_rx.next().await {
                    cx.update(|cx| {
                        shared_ipc.update(cx, |state, cx| state.handle_ipc_event(ev, cx));
                        // Cold-open pending restore (#80): applies the
                        // restored Dashboard bounds on the first
                        // bounds-bearing config arrival, event-driven.
                        apply_pending_dashboard_restore(&shared_ipc, cx);
                    });
                }
            })
            .detach();

            if let Some(mut rx) = wake_rx_cell.borrow_mut().take() {
                let shared_wake = shared.clone();
                cx.spawn(async move |cx| {
                    while let Some(wake_target) = rx.next().await {
                        cx.update(|cx| {
                            handle_wake_target(wake_target, &shared_wake, cx);
                        });
                    }
                })
                .detach();
            }

            if start_hidden {
                info!(
                    ?target,
                    "Lumos UI started hidden; awaiting next wake signal"
                );
            } else {
                handle_wake_target(target, &shared, cx);
            }
        });

    Ok(())
}

pub(crate) fn extract_hwnd(window: &Window) -> Option<isize> {
    HasWindowHandle::window_handle(window)
        .ok()
        .and_then(|handle| match handle.as_raw() {
            RawWindowHandle::Win32(win32) => Some(win32.hwnd.get()),
            _ => None,
        })
}

pub(crate) fn pill_button_variant(
    selected: bool,
    border_accent: Option<Hsla>,
    cx: &App,
) -> (ButtonCustomVariant, Hsla) {
    if selected {
        // Sidebar pattern (#20, via `selected_shade_triple`): hover steps
        // down, press returns to the rest shade; the accent border (and
        // primary foreground) carries selected-vs-hovered.
        let (rest, hover, active) = theme::selected_shade_triple();
        let style = ButtonCustomVariant::new(cx)
            .color(rest)
            .foreground(theme::text_primary())
            .hover(hover)
            .active(active);
        (style, border_accent.unwrap_or_else(theme::accent_cool))
    } else {
        let (rest, hover, active) = theme::resting_shade_triple();
        let style = ButtonCustomVariant::new(cx)
            .color(rest)
            .foreground(theme::text_secondary())
            .hover(hover)
            .active(active);
        (style, theme::border_hairline())
    }
}

pub(crate) fn icon_surface_variant(active: bool, cx: &App) -> (ButtonCustomVariant, Hsla) {
    // Press-shade triple (#20) follows the resting surface: toggled-on
    // buttons use the selected triple, resting buttons step up through
    // hover to pressed via the resting triple (see `theme`).
    let (rest, hover_shade, pressed_shade) = if active {
        theme::selected_shade_triple()
    } else {
        theme::resting_shade_triple()
    };
    let style = ButtonCustomVariant::new(cx)
        .color(rest)
        .foreground(theme::text_primary())
        .hover(hover_shade)
        .active(pressed_shade);
    let border = if active {
        theme::border_strong()
    } else {
        theme::border_hairline()
    };
    (style, border)
}

pub(crate) struct LumosFlyoutView {
    focus_handle: FocusHandle,
    window_handle: AnyWindowHandle,
    hwnd: Option<isize>,
    placement: FlyoutPlacement,
    shared: Entity<UiSharedState>,

    target: TargetSelection,
    settings_open: bool,

    // Interactive slider state
    kelvin_slider: Entity<SliderState>,
    brightness_slider: Entity<SliderState>,
    preview_kelvin: u16,
    preview_brightness: u8,
    brightness_control: BrightnessControlState,
    hw_debounce: HardwareDebounceTracker,
    sw_sync_guard: SliderSyncGuard,
    kelvin_sync_guard: SliderSyncGuard,

    // Settings drawer inputs & transient status
    lat_input: Entity<InputState>,
    lon_input: Entity<InputState>,
    sunrise_input: Entity<InputState>,
    sunset_input: Entity<InputState>,
    app_rule_input: Entity<InputState>,
    inputs_hydrated_from_config: bool,
    seen_config_revision: u64,
    seen_saved_revision: u64,
    pending_rule_action: AppRuleAction,
    local_settings_feedback: Option<(String, bool)>,

    // Visibility & focus-loss tracking
    visible: bool,
    ever_activated: bool,
    last_shown_at: Instant,

    _subscriptions: Vec<Subscription>,
}

impl Focusable for LumosFlyoutView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl LumosFlyoutView {
    pub(crate) fn new(
        window: &mut Window,
        window_handle: AnyWindowHandle,
        hwnd: Option<isize>,
        placement: FlyoutPlacement,
        shared: Entity<UiSharedState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);

        let kelvin_slider = cx.new(|_| {
            SliderState::new()
                .min(f32::from(MIN_KELVIN))
                .max(f32::from(MAX_KELVIN))
                .step(50.0)
                .default_value(6500.0)
        });
        let brightness_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(100.0)
                .step(1.0)
                .default_value(100.0)
        });

        let lat_input = cx.new(|cx| InputState::new(window, cx).placeholder("e.g. 14.5995"));
        let lon_input = cx.new(|cx| InputState::new(window, cx).placeholder("e.g. 120.9842"));
        let sunrise_input = cx.new(|cx| InputState::new(window, cx).placeholder("06:30"));
        let sunset_input = cx.new(|cx| InputState::new(window, cx).placeholder("18:30"));
        let app_rule_input = cx.new(|cx| InputState::new(window, cx).placeholder("app.exe"));

        let mut subscriptions = Vec::new();

        // Live re-theming: re-apply the palette when the OS appearance flips.
        subscriptions.push(theme::watch_window_appearance(window, cx));

        subscriptions.push(cx.subscribe_in(
            &kelvin_slider,
            window,
            |this, _, event: &SliderEvent, _window, cx| match event {
                SliderEvent::Change(val) => {
                    this.on_kelvin_slider_change(val.start(), false, cx);
                }
                SliderEvent::Release(val) => {
                    this.on_kelvin_slider_change(val.start(), true, cx);
                }
            },
        ));

        subscriptions.push(cx.subscribe_in(
            &brightness_slider,
            window,
            |this, _, event: &SliderEvent, _window, cx| match event {
                SliderEvent::Change(val) => {
                    this.on_brightness_slider_change(val.start(), cx);
                }
                SliderEvent::Release(val) => {
                    this.on_brightness_slider_release(val.start(), cx);
                }
            },
        ));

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
            &app_rule_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.on_add_rule_input(window, cx);
                }
            },
        ));

        subscriptions.push(cx.observe_in(&shared, window, |this, shared, window, cx| {
            this.on_shared_state_updated(shared, window, cx);
        }));

        subscriptions.push(cx.observe_window_activation(window, |this, window, cx| {
            let uac_in_progress = this.shared.read(cx).uac_in_progress;
            if window.is_window_active() {
                this.ever_activated = true;
            } else if this.visible
                && !uac_in_progress
                && (this.ever_activated
                    || this.last_shown_at.elapsed() > Duration::from_millis(600))
            {
                this.hide_to_idle_grace(window, cx);
            }
        }));

        let shared_close = shared.clone();
        window.on_window_should_close(cx, move |window, cx| {
            shared_close.update(cx, |state, cx| {
                state.on_flyout_hidden_or_closed(true, cx);
            });
            window.remove_window();
            false
        });

        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(50))
                    .await;
                let keep_going = this
                    .update(cx, |this, cx| {
                        this.poll_hardware_debounce(cx);
                    })
                    .is_ok();
                if !keep_going {
                    break;
                }
            }
        })
        .detach();

        let (initial_cfg, cfg_rev, saved_rev) = {
            let s = shared.read(cx);
            (
                s.config.clone(),
                s.last_config_revision,
                s.last_saved_revision,
            )
        };

        let mut view = Self {
            focus_handle,
            window_handle,
            hwnd,
            placement,
            shared,
            target: TargetSelection::All,
            settings_open: false,
            kelvin_slider,
            brightness_slider,
            preview_kelvin: 6500,
            preview_brightness: 100,
            brightness_control: BrightnessControlState {
                method: BrightnessMethod::Software,
                value: 100,
                enabled: false,
                hint: Some("Connecting to Lumos daemon..."),
            },
            hw_debounce: HardwareDebounceTracker::new(),
            sw_sync_guard: SliderSyncGuard::new(),
            kelvin_sync_guard: SliderSyncGuard::new(),
            lat_input,
            lon_input,
            sunrise_input,
            sunset_input,
            app_rule_input,
            inputs_hydrated_from_config: false,
            seen_config_revision: cfg_rev,
            seen_saved_revision: saved_rev,
            pending_rule_action: AppRuleAction::Pause,
            local_settings_feedback: None,
            visible: true,
            ever_activated: false,
            last_shown_at: Instant::now(),
            _subscriptions: subscriptions,
        };

        if let Some(cfg) = &initial_cfg {
            view.hydrate_settings_inputs(cfg, window, cx);
            view.inputs_hydrated_from_config = true;
        }
        view.reconcile_and_sync_sliders(window, cx);
        view
    }

    fn send_ipc(&self, cmd: UiCommand, cx: &App) {
        self.shared.read(cx).send_ipc(cmd);
    }

    fn on_shared_state_updated(
        &mut self,
        shared: Entity<UiSharedState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (cfg, cfg_rev, saved_rev, conn_connected, shared_fb) = {
            let s = shared.read(cx);
            (
                s.config.clone(),
                s.last_config_revision,
                s.last_saved_revision,
                matches!(s.connection, ConnectionState::Connected),
                s.settings_feedback.clone(),
            )
        };

        if saved_rev != self.seen_saved_revision {
            self.seen_saved_revision = saved_rev;
            self.inputs_hydrated_from_config = false;
            self.local_settings_feedback = Some(("Saved settings".to_owned(), false));
        } else if let Some((msg, true)) = shared_fb {
            self.local_settings_feedback = Some((msg, true));
        } else if conn_connected
            && self
                .local_settings_feedback
                .as_ref()
                .is_some_and(|(_, err)| *err)
        {
            self.local_settings_feedback = None;
        }

        if cfg_rev != self.seen_config_revision {
            self.seen_config_revision = cfg_rev;
            if !self.settings_open {
                self.inputs_hydrated_from_config = false;
            }
        }

        if !self.inputs_hydrated_from_config
            && let Some(config) = &cfg
        {
            self.hydrate_settings_inputs(config, window, cx);
            self.inputs_hydrated_from_config = true;
        }

        self.reconcile_and_sync_sliders(window, cx);
        cx.notify();
    }

    fn hydrate_settings_inputs(
        &self,
        config: &LumosConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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

        self.lat_input
            .update(cx, |s, cx| s.set_value(lat_text, window, cx));
        self.lon_input
            .update(cx, |s, cx| s.set_value(lon_text, window, cx));
        self.sunrise_input
            .update(cx, |s, cx| s.set_value(sunrise_text, window, cx));
        self.sunset_input
            .update(cx, |s, cx| s.set_value(sunset_text, window, cx));
    }

    fn reconcile_and_sync_sliders(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (status, config) = {
            let s = self.shared.read(cx);
            let Some(status) = s.status.clone() else {
                return;
            };
            (status, s.config.clone())
        };
        // Hidden monitors are not selectable targets (#49).
        let visible = visible_monitors(&status, config.as_ref());
        self.target = self.target.reconcile_visible(&visible);
        let now = Instant::now();

        if !self.kelvin_sync_guard.should_suppress_external_sync(now) {
            let kelvin =
                resolve_kelvin_for_target_with_config(&status, config.as_ref(), &self.target);
            if kelvin != self.preview_kelvin {
                self.preview_kelvin = kelvin;
                self.kelvin_slider
                    .update(cx, |s, cx| s.set_value(f32::from(kelvin), window, cx));
            }
        }

        let ctrl = resolve_brightness_for_target(&status, config.as_ref(), &self.target);
        self.brightness_control = ctrl.clone();

        let suppress_brightness = if ctrl.method.is_hardware() {
            self.hw_debounce.should_suppress_external_sync(now)
        } else {
            self.sw_sync_guard.should_suppress_external_sync(now)
        };
        if !suppress_brightness && ctrl.value != self.preview_brightness {
            self.preview_brightness = ctrl.value;
            self.brightness_slider
                .update(cx, |s, cx| s.set_value(f32::from(ctrl.value), window, cx));
        }
    }

    fn dispatch_slider_override(&mut self, mut params: SetOverrideParams, cx: &mut Context<Self>) {
        let plan = {
            let s = self.shared.read(cx);
            resolve_override_dispatch(s.status.as_ref(), s.config.as_ref(), &self.target)
        };
        if let Some(unlink) = plan.unlink_sync_patch {
            self.shared.update(cx, |s, _| {
                apply_optimistic_monitor_sync(
                    &mut s.config,
                    &unlink.monitor_id,
                    &unlink.friendly_name,
                    false,
                );
            });
            self.send_ipc(
                UiCommand::UpdateConfig(UpdateConfigParams {
                    patch: unlink.patch,
                }),
                cx,
            );
        }
        params.monitor_id = plan.monitor_id;
        self.send_ipc(UiCommand::SetOverride(params), cx);
    }

    fn on_kelvin_slider_change(
        &mut self,
        raw_value: f32,
        is_release: bool,
        cx: &mut Context<Self>,
    ) {
        let clamped =
            (raw_value.round() as i32).clamp(i32::from(MIN_KELVIN), i32::from(MAX_KELVIN)) as u16;
        let now = Instant::now();
        if is_release {
            self.kelvin_sync_guard.on_release(now);
        } else {
            self.kelvin_sync_guard.on_change(now);
        }
        if clamped != self.preview_kelvin || is_release {
            self.preview_kelvin = clamped;
            self.dispatch_slider_override(
                SetOverrideParams {
                    monitor_id: self.target.monitor_id().map(ToOwned::to_owned),
                    kelvin: Some(u32::from(clamped)),
                    sw_brightness: None,
                    hw_brightness: None,
                    commit_hardware: false,
                },
                cx,
            );
            cx.notify();
        }
    }

    fn on_brightness_slider_change(&mut self, raw_value: f32, cx: &mut Context<Self>) {
        let mut val = (raw_value.round() as i32).clamp(0, 100) as u8;
        if !self.brightness_control.method.is_hardware() {
            val = val.max(10);
        }
        let now = Instant::now();
        if self.brightness_control.method.is_hardware() {
            if val == self.preview_brightness {
                return;
            }
            self.preview_brightness = val;
            // EEPROM guard: hold inside debounce tracker, never write immediately on every drag tick.
            self.hw_debounce.on_change(val, now);
        } else {
            self.sw_sync_guard.on_change(now);
            if val == self.preview_brightness {
                return;
            }
            self.preview_brightness = val;
            self.dispatch_slider_override(
                build_brightness_override(&self.target, BrightnessMethod::Software, val, false),
                cx,
            );
        }
        cx.notify();
    }

    fn on_brightness_slider_release(&mut self, raw_value: f32, cx: &mut Context<Self>) {
        let mut val = (raw_value.round() as i32).clamp(0, 100) as u8;
        if !self.brightness_control.method.is_hardware() {
            val = val.max(10);
        }
        self.preview_brightness = val;
        let now = Instant::now();

        if self.brightness_control.method.is_hardware() {
            if let Some(dispatch) = self.hw_debounce.on_release(val, now) {
                self.dispatch_slider_override(
                    build_brightness_override(
                        &self.target,
                        self.brightness_control.method,
                        dispatch.value,
                        dispatch.commit_hardware,
                    ),
                    cx,
                );
            }
        } else {
            self.sw_sync_guard.on_release(now);
            self.dispatch_slider_override(
                build_brightness_override(&self.target, BrightnessMethod::Software, val, false),
                cx,
            );
        }
        cx.notify();
    }

    fn poll_hardware_debounce(&mut self, cx: &mut Context<Self>) {
        if !self.brightness_control.method.is_hardware() {
            return;
        }
        if let Some(dispatch) = self.hw_debounce.poll(Instant::now()) {
            self.dispatch_slider_override(
                build_brightness_override(
                    &self.target,
                    self.brightness_control.method,
                    dispatch.value,
                    dispatch.commit_hardware,
                ),
                cx,
            );
            cx.notify();
        }
    }

    fn select_target(
        &mut self,
        target: TargetSelection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.target = target;
        self.hw_debounce.reset();
        self.sw_sync_guard.reset();
        self.kelvin_sync_guard.reset();
        self.reconcile_and_sync_sliders(window, cx);
        cx.notify();
    }

    fn toggle_pause_quick(
        &mut self,
        _ev: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.hw_debounce.reset();
        self.sw_sync_guard.reset();
        self.kelvin_sync_guard.reset();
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
        self.send_ipc(UiCommand::SetPause(SetPauseParams { mode }), cx);
        cx.notify();
    }

    fn on_toggle_grayscale(&mut self, checked: bool, cx: &mut Context<Self>) {
        self.shared.update(cx, |s, _| {
            if let Some(cfg) = s.config.as_mut() {
                cfg.general.grayscale_enabled = checked;
            }
        });
        self.send_ipc(
            UiCommand::UpdateConfig(UpdateConfigParams {
                patch: lumos_core::config_intent::build_grayscale_patch(checked),
            }),
            cx,
        );
        cx.notify();
    }

    fn quick_pause(&mut self, mode: PauseMode, cx: &mut Context<Self>) {
        self.hw_debounce.reset();
        self.sw_sync_guard.reset();
        self.kelvin_sync_guard.reset();
        self.send_ipc(UiCommand::SetPause(SetPauseParams { mode }), cx);
        cx.notify();
    }

    /// Per-monitor Pause (#75) from the Flyout per-monitor tab; mirrors
    /// [`Self::quick_pause`] for the selected Monitor only.
    fn quick_pause_monitor(&mut self, monitor_id: &str, mode: PauseMode, cx: &mut Context<Self>) {
        self.hw_debounce.reset();
        self.sw_sync_guard.reset();
        self.kelvin_sync_guard.reset();
        self.send_ipc(
            UiCommand::SetMonitorPause(SetMonitorPauseParams {
                monitor_id: monitor_id.to_owned(),
                mode,
            }),
            cx,
        );
        cx.notify();
    }

    fn reset_offset(&mut self, cx: &mut Context<Self>) {
        self.hw_debounce.reset();
        self.sw_sync_guard.reset();
        self.kelvin_sync_guard.reset();
        self.send_ipc(UiCommand::ResetOffset, cx);
        cx.notify();
    }

    fn apply_preset(&mut self, preset: &str, cx: &mut Context<Self>) {
        self.hw_debounce.reset();
        self.sw_sync_guard.reset();
        self.kelvin_sync_guard.reset();
        if preset == "auto" {
            self.send_ipc(UiCommand::ReturnToAuto, cx);
        } else {
            self.send_ipc(
                UiCommand::ApplyProfile(ApplyProfileParams {
                    name: preset.to_owned(),
                }),
                cx,
            );
        }
        cx.notify();
    }

    fn selected_monitor_status(&self, cx: &App) -> Option<MonitorStatus> {
        let TargetSelection::Monitor(id) = &self.target else {
            return None;
        };
        self.shared
            .read(cx)
            .status
            .as_ref()
            .and_then(|s| s.monitors.iter().find(|m| &m.id == id).cloned())
    }

    pub(crate) fn hide_to_idle_grace(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let tearing_down = self.shared.read(cx).lifecycle.tearing_down();
        if !self.visible || tearing_down {
            return;
        }
        let now = Instant::now();
        if self.hw_debounce.is_dragging()
            && let Some(dispatch) = self.hw_debounce.on_release(self.preview_brightness, now)
        {
            self.dispatch_slider_override(
                build_brightness_override(
                    &self.target,
                    self.brightness_control.method,
                    dispatch.value,
                    true,
                ),
                cx,
            );
        }

        self.visible = false;
        self.kelvin_sync_guard.on_release(now);
        self.sw_sync_guard.on_release(now);

        if let Some(hwnd) = self.hwnd {
            cx.foreground_executor()
                .spawn(async move {
                    hide_flyout_hwnd(hwnd);
                })
                .detach();
        }

        self.shared.update(cx, |state, cx| {
            state.on_flyout_hidden_or_closed(false, cx);
        });
        cx.notify();
    }

    pub(crate) fn show_from_wake(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.shared.read(cx).lifecycle.tearing_down() {
            return;
        }
        if let Some(guard) = self.shared.read(cx).ui_guard.as_ref() {
            let _ = guard.take_pending_wakes();
        }
        self.visible = true;
        self.ever_activated = false;
        self.last_shown_at = Instant::now();

        self.placement = resolve_tray_flyout_placement(FLYOUT_LOGICAL_WIDTH, FLYOUT_LOGICAL_HEIGHT);
        let placement = self.placement;
        let focus = self.focus_handle.clone();
        window.activate_window();
        window.focus(&focus, cx);
        if let Some(hwnd) = self.hwnd {
            // `window.activate_window()` schedules `SetWindowPlacement` on `foreground_executor`;
            // queueing here places our DPI-exact `SetWindowPos` & foreground activation behind it.
            cx.foreground_executor()
                .spawn(async move {
                    apply_flyout_hwnd_bounds(hwnd, &placement);
                    let _ = show_and_activate_flyout_hwnd(hwnd, &placement);
                })
                .detach();
        }

        self.shared.update(cx, |state, cx| {
            state.on_flyout_shown(cx);
        });
        cx.notify();
    }

    fn open_settings(&mut self, cx: &mut Context<Self>) {
        self.settings_open = true;
        self.local_settings_feedback = None;
        self.shared.update(cx, |state, cx| {
            state.refresh_local_system_state(cx);
        });
        cx.notify();
    }

    // --- Settings Drawer callbacks ---

    fn on_schedule_mode(
        &mut self,
        mode: ScheduleMode,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.local_settings_feedback = None;
        self.send_ipc(
            UiCommand::UpdateConfig(UpdateConfigParams {
                patch: build_schedule_mode_patch(mode),
            }),
            cx,
        );
        cx.notify();
    }

    fn on_apply_solar(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let lat = self.lat_input.read(cx).value();
        let lon = self.lon_input.read(cx).value();
        match parse_coordinates(&lat, &lon) {
            Ok((lat_val, lon_val)) => {
                self.local_settings_feedback = None;
                self.send_ipc(
                    UiCommand::UpdateConfig(UpdateConfigParams {
                        patch: build_coordinates_patch(lat_val, lon_val),
                    }),
                    cx,
                );
            }
            Err(err) => {
                self.local_settings_feedback = Some((err, true));
            }
        }
        cx.notify();
    }

    fn on_apply_manual(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let sunrise = self.sunrise_input.read(cx).value();
        let sunset = self.sunset_input.read(cx).value();
        let sr = match normalize_hhmm(&sunrise, "Sunrise") {
            Ok(v) => v,
            Err(err) => {
                self.local_settings_feedback = Some((err, true));
                cx.notify();
                return;
            }
        };
        let ss = match normalize_hhmm(&sunset, "Sunset") {
            Ok(v) => v,
            Err(err) => {
                self.local_settings_feedback = Some((err, true));
                cx.notify();
                return;
            }
        };
        self.local_settings_feedback = None;
        self.send_ipc(
            UiCommand::UpdateConfig(UpdateConfigParams {
                patch: build_manual_times_patch(&sr, &ss),
            }),
            cx,
        );
        cx.notify();
    }

    fn on_toggle_fullscreen(
        &mut self,
        checked: bool,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.send_ipc(
            UiCommand::UpdateConfig(UpdateConfigParams {
                patch: build_pause_on_fullscreen_patch(checked),
            }),
            cx,
        );
        cx.notify();
    }

    fn on_toggle_autostart(&mut self, checked: bool, _window: &mut Window, cx: &mut Context<Self>) {
        self.send_ipc(
            UiCommand::UpdateConfig(UpdateConfigParams {
                patch: build_autostart_patch(checked),
            }),
            cx,
        );
        cx.notify();
    }

    fn on_set_rule_action(
        &mut self,
        action: AppRuleAction,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending_rule_action = action;
        cx.notify();
    }

    fn on_add_rule_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.app_rule_input.read(cx).value().to_string();
        let next_rules = {
            let s = self.shared.read(cx);
            let Some(cfg) = &s.config else {
                return;
            };
            upsert_app_rule(&cfg.app_rules, &raw, self.pending_rule_action, None)
        };
        let Some(next_rules) = next_rules else {
            self.local_settings_feedback =
                Some(("Enter an executable name such as vlc.exe".to_owned(), true));
            cx.notify();
            return;
        };
        self.app_rule_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.local_settings_feedback = None;
        self.send_ipc(
            UiCommand::UpdateConfig(UpdateConfigParams {
                patch: build_app_rules_patch(&next_rules),
            }),
            cx,
        );
        cx.notify();
    }

    fn on_add_running_app(&mut self, exe: String, _window: &mut Window, cx: &mut Context<Self>) {
        let next_rules = {
            let s = self.shared.read(cx);
            let Some(cfg) = &s.config else {
                return;
            };
            upsert_app_rule(&cfg.app_rules, &exe, self.pending_rule_action, None)
        };
        if let Some(next_rules) = next_rules {
            self.send_ipc(
                UiCommand::UpdateConfig(UpdateConfigParams {
                    patch: build_app_rules_patch(&next_rules),
                }),
                cx,
            );
            cx.notify();
        }
    }

    fn on_refresh_apps(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.shared
            .update(cx, |s, cx| s.refresh_local_system_state(cx));
        cx.notify();
    }

    fn on_toggle_existing_rule(
        &mut self,
        exe: String,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let next_rules = {
            let s = self.shared.read(cx);
            let Some(cfg) = &s.config else {
                return;
            };
            let current = cfg
                .app_rules
                .iter()
                .find(|r| r.process_name.eq_ignore_ascii_case(&exe))
                .map_or(AppRuleAction::Pause, |r| r.action);
            let next = match current {
                AppRuleAction::Pause => AppRuleAction::Profile,
                AppRuleAction::Profile => AppRuleAction::Pause,
            };
            upsert_app_rule(&cfg.app_rules, &exe, next, None)
        };
        if let Some(next_rules) = next_rules {
            self.send_ipc(
                UiCommand::UpdateConfig(UpdateConfigParams {
                    patch: build_app_rules_patch(&next_rules),
                }),
                cx,
            );
            cx.notify();
        }
    }

    fn on_remove_rule(&mut self, exe: String, _window: &mut Window, cx: &mut Context<Self>) {
        let next_rules = {
            let s = self.shared.read(cx);
            let Some(cfg) = &s.config else {
                return;
            };
            remove_app_rule(&cfg.app_rules, &exe)
        };
        self.send_ipc(
            UiCommand::UpdateConfig(UpdateConfigParams {
                patch: build_app_rules_patch(&next_rules),
            }),
            cx,
        );
        cx.notify();
    }

    fn prepare_uac_reactivation(&mut self, cx: &App) -> Option<(FlyoutPlacement, FocusHandle)> {
        if self.visible && !self.shared.read(cx).lifecycle.tearing_down() {
            self.ever_activated = false;
            self.last_shown_at = Instant::now();
            Some((self.placement, self.focus_handle.clone()))
        } else {
            None
        }
    }

    fn on_unlock_gamma(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let reactivate = self
            .prepare_uac_reactivation(cx)
            .map(|r| UacReactivateTarget {
                window_handle: self.window_handle,
                hwnd: self.hwnd,
                flyout: Some(r),
            });
        self.shared.update(cx, |s, cx| {
            s.trigger_unlock_gamma(reactivate, cx);
        });
    }

    fn on_setup_hdr(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let reactivate = self
            .prepare_uac_reactivation(cx)
            .map(|r| UacReactivateTarget {
                window_handle: self.window_handle,
                hwnd: self.hwnd,
                flyout: Some(r),
            });
        self.shared.update(cx, |s, cx| {
            s.trigger_setup_hdr(reactivate, cx);
        });
    }

    fn render_header(
        &self,
        connection: &ConnectionState,
        status: Option<&DaemonStatus>,
        config: Option<&LumosConfig>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (pill_text, tone) = match (connection, status) {
            (ConnectionState::Disconnected(_), None) => {
                ("Daemon Offline".to_owned(), StatusTone::Paused)
            }
            (ConnectionState::Connecting, None) => {
                ("Connecting...".to_owned(), StatusTone::Override)
            }
            (_, Some(status)) => format_status_pill(status),
            (_, None) => ("Connecting...".to_owned(), StatusTone::Override),
        };

        // The dot always pairs with the status text beside it (DESIGN.md §5:
        // status is never color alone); the dot carries the tone, the text
        // carries the meaning.
        let dot_color = match tone {
            StatusTone::ActiveWarm => theme::accent_warm(),
            StatusTone::ActiveCool => theme::accent_cool(),
            StatusTone::Override => theme::kelvin_indicator_color(self.preview_kelvin),
            StatusTone::Paused => theme::status_alert(),
        };

        let paused = status.is_some_and(is_status_paused);
        let phase_label = status.map_or("Waiting for daemon", |s| {
            format_solar_phase_label(s.solar_phase)
        });
        let kelvin_color = theme::kelvin_indicator_color(self.preview_kelvin);
        let monitor_label = match &self.target {
            TargetSelection::All => "All monitors".to_owned(),
            TargetSelection::Monitor(id) => status
                .and_then(|s| s.monitors.iter().find(|m| &m.id == id))
                .map(|m| monitor_display_name_for(m, config))
                .unwrap_or_else(|| "Monitor".to_owned()),
        };

        let (retry_style, retry_border) = icon_surface_variant(false, cx);
        let (pause_style, pause_border) = icon_surface_variant(paused, cx);
        let (dash_style, dash_border) = icon_surface_variant(false, cx);
        let (settings_style, settings_border) = icon_surface_variant(self.settings_open, cx);

        div()
            .flex()
            .flex_col()
            .gap(theme::space_4())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(theme::space_8())
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .min_w_0()
                            .flex_1()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(theme::space_8())
                                    .child(lockup_icon(22.0)),
                            )
                            .child(
                                div()
                                    .text_size(theme::type_metadata())
                                    .text_color(theme::text_secondary())
                                    .truncate()
                                    .child(SharedString::from(monitor_label)),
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
                                        Button::new("retry-connect")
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
                                Button::new("header-pause-toggle")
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
                                    .on_click(cx.listener(Self::toggle_pause_quick)),
                            )
                            .child(
                                Button::new("header-open-dashboard")
                                    .compact()
                                    .small()
                                    .custom(dash_style)
                                    .border_1()
                                    .border_color(dash_border)
                                    .icon(IconName::LayoutDashboard)
                                    .accessibility_label("Open Dashboard")
                                    .tooltip("Open Dashboard")
                                    .on_click(cx.listener(|this, _ev, _window, cx| {
                                        let shared = this.shared.clone();
                                        open_or_focus_dashboard(&shared, cx);
                                    })),
                            )
                            .child(
                                Button::new("header-settings-toggle")
                                    .compact()
                                    .small()
                                    .custom(settings_style)
                                    .border_1()
                                    .border_color(settings_border)
                                    .icon(if self.settings_open {
                                        IconName::ChevronLeft
                                    } else {
                                        IconName::Settings
                                    })
                                    .accessibility_label(if self.settings_open {
                                        "Close Settings"
                                    } else {
                                        "Open Settings"
                                    })
                                    .tooltip(if self.settings_open {
                                        "Close Settings"
                                    } else {
                                        "Open Settings"
                                    })
                                    .on_click(cx.listener(|this, _ev, _window, cx| {
                                        if this.settings_open {
                                            this.settings_open = false;
                                            this.local_settings_feedback = None;
                                            cx.notify();
                                        } else {
                                            this.open_settings(cx);
                                        }
                                    })),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(theme::space_8())
                    .child(
                        div()
                            .px(theme::space_8())
                            .py(px(3.0))
                            .rounded(theme::radius_pill())
                            .bg(theme::bg_card())
                            .border_1()
                            .border_color(theme::border_hairline())
                            .flex()
                            .items_center()
                            .gap(px(5.0))
                            .child(
                                div()
                                    .size(px(6.0))
                                    .rounded(theme::radius_pill())
                                    .bg(dot_color),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .font_medium()
                                    .text_color(theme::text_primary())
                                    .truncate()
                                    .child(SharedString::from(pill_text)),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(5.0))
                            .child(
                                div()
                                    .text_size(theme::type_body())
                                    .font_semibold()
                                    .text_color(kelvin_color)
                                    .child(format!("{}K", self.preview_kelvin)),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme::text_muted())
                                    .child(format!("• {phase_label}")),
                            ),
                    ),
            )
    }

    /// Read-only ambient-light chip (#87, ADR-0008: no Flyout motion).
    /// Read-only fact, so the value chip uses neutral text only — no
    /// accent color, since nothing is being signalled.
    fn render_als_chip(&self, label: &str) -> impl IntoElement {
        div()
            .flex()
            .items_center()
            .gap(theme::space_8())
            .child(
                div()
                    .text_xs()
                    .text_color(theme::text_muted())
                    .child("Ambient light"),
            )
            .child(
                div()
                    .px(theme::space_8())
                    .py(px(3.0))
                    .rounded(theme::radius_pill())
                    .bg(theme::bg_card())
                    .border_1()
                    .border_color(theme::border_hairline())
                    .child(
                        div()
                            .text_xs()
                            .font_medium()
                            .text_color(theme::text_primary())
                            .child(SharedString::from(label.to_owned())),
                    ),
            )
    }

    /// Display-only timed-profile countdown chip (#58, ADR-0008: no Flyout motion).
    fn render_timed_profile_chip(&self, label: &str) -> impl IntoElement {
        div()
            .flex()
            .items_center()
            .gap(theme::space_8())
            .child(
                div()
                    .text_xs()
                    .text_color(theme::text_muted())
                    .child("Timed profile active"),
            )
            .child(
                div()
                    .px(theme::space_8())
                    .py(px(3.0))
                    .rounded(theme::radius_pill())
                    .bg(theme::bg_card())
                    .border_1()
                    .border_color(theme::border_hairline())
                    .child(
                        div()
                            .text_xs()
                            .font_medium()
                            .text_color(theme::text_primary())
                            .child(SharedString::from(label.to_owned())),
                    ),
            )
    }

    fn render_reset_offset_chip(&self, cx: &mut Context<Self>) -> impl IntoElement {
        // Neutral resting chip: the "Manual offset active" label carries the
        // meaning, so no accent border.
        let (chip_style, chip_border) = pill_button_variant(false, None, cx);
        div()
            .flex()
            .items_center()
            .gap(theme::space_8())
            .child(
                div()
                    .text_xs()
                    .text_color(theme::text_muted())
                    .child("Manual offset active"),
            )
            .child(
                Button::new("flyout-reset-offset")
                    .compact()
                    .small()
                    .custom(chip_style)
                    .border_1()
                    .border_color(chip_border)
                    .icon(IconName::RotateCw)
                    .label("Reset offset")
                    .tooltip(
                        "Clear manual temperature/brightness offsets (keeps Pause and profile)",
                    )
                    .on_click(cx.listener(|this, _ev, _window, cx| {
                        this.reset_offset(cx);
                    })),
            )
    }

    fn render_monitor_switcher(
        &self,
        status: Option<&DaemonStatus>,
        config: Option<&LumosConfig>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        // Flyout pills: hidden monitors excluded, arrangement order (#49).
        let monitors: Vec<&MonitorStatus> =
            status.map_or_else(Vec::new, |s| visible_monitors(s, config));
        let is_all = matches!(self.target, TargetSelection::All);
        let selected_mon = self.selected_monitor_status(cx);
        let (all_style, all_border) = pill_button_variant(is_all, None, cx);

        let monitor_pills: Vec<_> = monitors
            .iter()
            .enumerate()
            .map(|(idx, mon)| {
                let selected =
                    matches!(&self.target, TargetSelection::Monitor(id) if id == &mon.id);
                let mon_id = mon.id.clone();
                let short_name =
                    truncate_display_name(&monitor_display_name_for(mon, config), idx + 1);
                let color_mode = mon.color_mode();
                let accent = color_mode_accent(color_mode);
                let (mon_style, mon_border) = pill_button_variant(selected, accent, cx);
                Button::new(("mon-pill", idx))
                    .compact()
                    .small()
                    .custom(mon_style)
                    .border_1()
                    .border_color(mon_border)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .child(SharedString::from(short_name))
                            .when(mon.supports_ddcci, |this| {
                                this.child(cap_badge("DDC", theme::accent_cool()))
                            })
                            .when(!mon.supports_ddcci && mon.supports_wmi_brightness, |this| {
                                this.child(cap_badge("WMI", theme::accent_cool()))
                            })
                            .when_some(color_mode.badge().zip(accent), |this, (badge, color)| {
                                this.child(cap_badge(badge, color))
                            })
                            .when(mon.active_backend == ColorBackendKind::Mhc2, |this| {
                                this.child(cap_badge("MHC2", theme::accent_cool()))
                            })
                            .when(mon.active_backend == ColorBackendKind::Disabled, |this| {
                                this.child(cap_badge("OFF", theme::text_muted()))
                            }),
                    )
                    .on_click(cx.listener(move |this, _ev, window, cx| {
                        this.select_target(TargetSelection::Monitor(mon_id.clone()), window, cx);
                    }))
            })
            .collect();

        div()
            .flex()
            .flex_col()
            .gap(theme::space_8())
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(theme::space_8())
                    .pb(px(2.0))
                    .overflow_x_scrollbar()
                    .child(
                        Button::new("mon-all")
                            .compact()
                            .small()
                            .custom(all_style)
                            .border_1()
                            .border_color(all_border)
                            .label("All")
                            .on_click(cx.listener(|this, _ev, window, cx| {
                                this.select_target(TargetSelection::All, window, cx);
                            })),
                    )
                    .children(monitor_pills),
            )
            .when_some(selected_mon.filter(|_| monitors.len() > 1), |this, mon| {
                let mon_id = mon.id.clone();
                let friendly = mon.friendly_name.clone();
                let sync = config
                    .and_then(|c| c.monitors.get(&mon.id))
                    .is_none_or(|m| m.sync_with_master);
                // Per-monitor Pause (#75): static row mirroring the global
                // footer quick-pause chips, scoped to the selected Monitor.
                let mon_paused = is_monitor_paused(&mon);
                let pause_label =
                    monitor_pause_label(&mon).unwrap_or_else(|| "Pause this monitor".to_owned());
                let pause_online = status.is_some();
                let pause_row = {
                    let resume_id = mon_id.clone();
                    let id_15m = mon_id.clone();
                    let id_1h = mon_id.clone();
                    let id_sunrise = mon_id.clone();
                    let (r_style, r_border) = pill_button_variant(false, None, cx);
                    let (m15_style, m15_border) = pill_button_variant(false, None, cx);
                    let (h1_style, h1_border) = pill_button_variant(false, None, cx);
                    let (sun_style, sun_border) = pill_button_variant(false, None, cx);
                    div()
                        .px(theme::space_8())
                        .py(px(4.0))
                        .rounded(theme::radius_control())
                        .bg(theme::bg_card())
                        .border_1()
                        .border_color(theme::border_hairline())
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(theme::space_8())
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme::text_secondary())
                                .truncate()
                                .child(SharedString::from(pause_label)),
                        )
                        .when(mon_paused, |row| {
                            row.child(
                                Button::new("mon-pause-resume")
                                    .compact()
                                    .small()
                                    .custom(r_style)
                                    .border_1()
                                    .border_color(r_border)
                                    .label("Resume")
                                    .disabled(!pause_online)
                                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                                        this.quick_pause_monitor(&resume_id, PauseMode::None, cx);
                                    })),
                            )
                        })
                        .when(!mon_paused, |row| {
                            row.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(3.0))
                                    .child(
                                        Button::new("mon-pause-15m")
                                            .compact()
                                            .small()
                                            .custom(m15_style)
                                            .border_1()
                                            .border_color(m15_border)
                                            .label("15m")
                                            .disabled(!pause_online)
                                            .on_click(cx.listener(
                                                move |this, _ev, _window, cx| {
                                                    this.quick_pause_monitor(
                                                        &id_15m,
                                                        PauseMode::Minutes(15),
                                                        cx,
                                                    );
                                                },
                                            )),
                                    )
                                    .child(
                                        Button::new("mon-pause-1h")
                                            .compact()
                                            .small()
                                            .custom(h1_style)
                                            .border_1()
                                            .border_color(h1_border)
                                            .label("1h")
                                            .disabled(!pause_online)
                                            .on_click(cx.listener(
                                                move |this, _ev, _window, cx| {
                                                    this.quick_pause_monitor(
                                                        &id_1h,
                                                        PauseMode::Minutes(60),
                                                        cx,
                                                    );
                                                },
                                            )),
                                    )
                                    .child(
                                        Button::new("mon-pause-sunrise")
                                            .compact()
                                            .small()
                                            .custom(sun_style)
                                            .border_1()
                                            .border_color(sun_border)
                                            .label("Sunrise")
                                            .disabled(!pause_online)
                                            .on_click(cx.listener(
                                                move |this, _ev, _window, cx| {
                                                    this.quick_pause_monitor(
                                                        &id_sunrise,
                                                        PauseMode::UntilSunrise,
                                                        cx,
                                                    );
                                                },
                                            )),
                                    ),
                            )
                        })
                };
                this.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(theme::space_8())
                        .child(pause_row)
                        .child(
                            div()
                                .px(theme::space_8())
                                .py(px(4.0))
                                .rounded(theme::radius_control())
                                .bg(theme::bg_card())
                                .border_1()
                                .border_color(theme::border_hairline())
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme::text_secondary())
                                        .child("Sync this monitor with All"),
                                )
                                .child(
                                    Switch::new("mon-sync-toggle")
                                        .checked(sync)
                                        .disabled(config.is_none())
                                        .with_size(Size::Small)
                                        .color(theme::accent_cool())
                                        .on_change(cx.listener(
                                            move |this, checked: &bool, _window, cx| {
                                                let patch = {
                                                    let s = this.shared.read(cx);
                                                    s.config.as_ref().map(|cfg| {
                                                        build_monitor_sync_patch(
                                                            cfg, &mon_id, &friendly, *checked,
                                                        )
                                                    })
                                                };
                                                let Some(patch) = patch else {
                                                    return;
                                                };
                                                this.shared.update(cx, |s, _| {
                                                    apply_optimistic_monitor_sync(
                                                        &mut s.config,
                                                        &mon_id,
                                                        &friendly,
                                                        *checked,
                                                    );
                                                });
                                                this.send_ipc(
                                                    UiCommand::UpdateConfig(UpdateConfigParams {
                                                        patch,
                                                    }),
                                                    cx,
                                                );
                                                cx.notify();
                                            },
                                        )),
                                ),
                        ),
                )
            })
    }

    fn render_hdr_setup_banner(
        &self,
        hdr_setup_notice: Option<&str>,
        uac_in_progress: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let message = hdr_setup_notice
            .unwrap_or("HDR/ACM active: install MHC2 color profiles.")
            .to_owned();
        // Warning pattern: alert-tinted fill + alert border + alert icon,
        // with the message text carrying the meaning (not color alone).
        // The button rests on the card shade (one step below the banner
        // fill's active-surface rung) so it stays distinguishable from
        // the banner surface in both modes.
        let (fill, border) = theme::warning_surface();
        let (rest, hover, active) = theme::card_shade_triple();
        let btn_style = ButtonCustomVariant::new(cx)
            .color(rest)
            .foreground(theme::text_primary())
            .hover(hover)
            .active(active);
        let btn_border = theme::border_hairline();

        div()
            .px(theme::space_12())
            .py(theme::space_8())
            .rounded(theme::radius_control())
            .bg(fill)
            .border_1()
            .border_color(border)
            .flex()
            .items_center()
            .justify_between()
            .gap(theme::space_8())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .min_w_0()
                    .flex_1()
                    .child(
                        Icon::new(IconName::TriangleAlert)
                            .size(px(12.0))
                            .text_color(theme::status_alert()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme::text_primary())
                            .truncate()
                            .child(SharedString::from(message)),
                    ),
            )
            .child(
                Button::new("hdr-setup-btn")
                    .compact()
                    .small()
                    .custom(btn_style)
                    .border_1()
                    .border_color(btn_border)
                    .label(if uac_in_progress {
                        "Authorizing..."
                    } else {
                        "Setup HDR"
                    })
                    .disabled(uac_in_progress)
                    .on_click(cx.listener(|this, _ev, window, cx| {
                        this.on_setup_hdr(window, cx);
                    })),
            )
    }

    fn render_sliders_section(
        &self,
        status: Option<&DaemonStatus>,
        config: Option<&LumosConfig>,
        gamma_unlocked_local: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let kelvin_color = theme::kelvin_indicator_color(self.preview_kelvin);
        let online = status.is_some();
        let color_temp_ctrl = status.map_or_else(
            || crate::logic::ColorTempControlState {
                enabled: false,
                backend_label: "None",
                show_gdi_clamp_warning: false,
                hint: None,
            },
            |s| resolve_color_temp_control(s, config, &self.target),
        );

        let clamped_warning = !gamma_unlocked_local
            && color_temp_ctrl.show_gdi_clamp_warning
            && status.is_some_and(|s| !s.extended_gamma_unlocked && self.preview_kelvin < 2700);

        let brightness_method_label = self.brightness_control.method.label();
        let brightness_enabled = online && self.brightness_control.enabled;
        let grayscale_ctrl = status.map_or_else(
            || GrayscaleControlState {
                checked: false,
                enabled: false,
                hint: None,
            },
            |s| resolve_grayscale_control(s, config, &self.target),
        );

        div()
            .flex()
            .flex_col()
            .gap(theme::space_8())
            // Kelvin card
            .child(
                div()
                    .p(theme::space_12())
                    .rounded(theme::radius_card())
                    .bg(theme::bg_card())
                    .border_1()
                    .border_color(theme::border_hairline())
                    .flex()
                    .flex_col()
                    .gap(theme::space_8())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(theme::space_8())
                                    .child(
                                        Icon::new(if self.preview_kelvin < 5800 {
                                            IconName::Moon
                                        } else {
                                            IconName::Sun
                                        })
                                        .size(px(13.0))
                                        .text_color(kelvin_color),
                                    )
                                    .child(
                                        div()
                                            .text_size(theme::type_body())
                                            .font_medium()
                                            .text_color(theme::text_primary())
                                            .child("Color Temperature"),
                                    )
                                    .child(
                                        div()
                                            .px(theme::space_4())
                                            .py(px(2.0))
                                            .rounded(theme::radius_small())
                                            .bg(theme::bg_elevated())
                                            .border_1()
                                            .border_color(theme::border_hairline())
                                            .text_xs()
                                            .text_color(theme::text_secondary())
                                            .child(color_temp_ctrl.backend_label),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(theme::type_metadata())
                                    .font_semibold()
                                    .text_color(kelvin_color)
                                    .font_features(theme::tabular_figures())
                                    .child(format_slider_value(
                                        u32::from(self.preview_kelvin),
                                        "K",
                                    )),
                            ),
                    )
                    .child(slider_with_wheel(
                        &self.kelvin_slider,
                        !online || !color_temp_ctrl.enabled,
                        Slider::new(&self.kelvin_slider)
                            .horizontal()
                            .disabled(!online || !color_temp_ctrl.enabled)
                            .bg(kelvin_color)
                            .text_color(theme::text_primary()),
                    ))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .text_size(theme::type_metadata())
                            .text_color(theme::text_muted())
                            .child("1000K Warm")
                            .child("6500K")
                            .child("10000K Cool"),
                    )
                    .when_some(color_temp_ctrl.hint, |this, hint| {
                        this.child(
                            div()
                                .text_size(theme::type_metadata())
                                .text_color(theme::status_alert())
                                .child(hint),
                        )
                    })
                    .when(clamped_warning, |this| {
                        this.child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(theme::space_8())
                                .child(
                                    div()
                                        .text_size(theme::type_metadata())
                                        .text_color(theme::accent_warm())
                                        .child("GDI clamped near 2700K until registry unlocked"),
                                )
                                .child(
                                    Button::new("open-unlock-hint")
                                        .compact()
                                        .xsmall()
                                        .ghost()
                                        .label("Unlock")
                                        .on_click(cx.listener(|this, _ev, _window, cx| {
                                            this.open_settings(cx);
                                        })),
                                ),
                        )
                    }),
            )
            // Brightness card
            .child(
                div()
                    .p(theme::space_12())
                    .rounded(theme::radius_card())
                    .bg(theme::bg_card())
                    .border_1()
                    .border_color(theme::border_hairline())
                    .flex()
                    .flex_col()
                    .gap(theme::space_8())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(theme::space_8())
                                    .child(
                                        Icon::new(IconName::Sun)
                                            .size(px(13.0))
                                            .text_color(theme::text_secondary()),
                                    )
                                    .child(
                                        div()
                                            .text_size(theme::type_body())
                                            .font_medium()
                                            .text_color(theme::text_primary())
                                            .child("Brightness"),
                                    )
                                    .child(
                                        div()
                                            .px(theme::space_4())
                                            .py(px(2.0))
                                            .rounded(theme::radius_small())
                                            .bg(theme::bg_elevated())
                                            .border_1()
                                            .border_color(theme::border_hairline())
                                            .text_xs()
                                            .text_color(theme::text_secondary())
                                            .child(brightness_method_label),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(theme::type_metadata())
                                    .font_semibold()
                                    .text_color(theme::text_primary())
                                    .font_features(theme::tabular_figures())
                                    .child(format_slider_value(
                                        u32::from(self.preview_brightness),
                                        "%",
                                    )),
                            ),
                    )
                    .child(slider_with_wheel(
                        &self.brightness_slider,
                        !brightness_enabled,
                        Slider::new(&self.brightness_slider)
                            .horizontal()
                            .disabled(!brightness_enabled)
                            .bg(theme::text_primary())
                            .text_color(theme::text_primary()),
                    ))
                    .when_some(self.brightness_control.hint, |this, hint| {
                        this.child(
                            div()
                                .text_size(theme::type_metadata())
                                .text_color(theme::text_muted())
                                .child(hint),
                        )
                    }),
            )
            // Grayscale card (#73): SDR/GDI only; HDR/ACM targets show the
            // explained unavailable state and stay in colour.
            .child(
                div()
                    .p(theme::space_12())
                    .rounded(theme::radius_card())
                    .bg(theme::bg_card())
                    .border_1()
                    .border_color(theme::border_hairline())
                    .flex()
                    .flex_col()
                    .gap(theme::space_8())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(theme::type_body())
                                    .font_medium()
                                    .text_color(theme::text_primary())
                                    .child("Grayscale"),
                            )
                            .child(
                                Switch::new("flyout-grayscale-toggle")
                                    .checked(grayscale_ctrl.checked)
                                    .disabled(!grayscale_ctrl.enabled)
                                    .with_size(Size::Small)
                                    .color(theme::accent_cool())
                                    .on_change(cx.listener(
                                        move |this, checked: &bool, _window, cx| {
                                            this.on_toggle_grayscale(*checked, cx);
                                        },
                                    )),
                            ),
                    )
                    .when_some(grayscale_ctrl.hint, |this, hint| {
                        this.child(
                            div()
                                .text_size(theme::type_metadata())
                                .text_color(theme::text_muted())
                                .child(hint),
                        )
                    }),
            )
    }

    fn render_presets_row(
        &self,
        status: Option<&DaemonStatus>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let active = status.and_then(active_preset_key);
        let online = status.is_some();

        let presets: [(&'static str, &'static str, Option<Hsla>); 4] = [
            ("auto", "Auto", Some(theme::accent_cool())),
            ("warm", "Warm", Some(theme::accent_warm())),
            ("darkroom", "Darkroom", Some(theme::accent_warm())),
            ("neutral", "Neutral", Some(theme::accent_cool())),
        ];

        let preset_buttons: Vec<_> = presets
            .into_iter()
            .map(|(key, label, accent)| {
                let selected = active == Some(key);
                let (btn_style, btn_border) = pill_button_variant(selected, accent, cx);
                Button::new(SharedString::from(format!("preset-{key}")))
                    .flex_1()
                    .compact()
                    .small()
                    .custom(btn_style)
                    .border_1()
                    .border_color(btn_border)
                    .label(label)
                    .disabled(!online)
                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                        this.apply_preset(key, cx);
                    }))
            })
            .collect();

        div()
            .flex()
            .items_center()
            .gap(theme::space_8())
            .children(preset_buttons)
    }

    fn render_footer(
        &self,
        connection: &ConnectionState,
        status: Option<&DaemonStatus>,
        config: Option<&LumosConfig>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let online = status.is_some();
        let mode = config.map(|c| c.schedule.mode);
        let now = Utc::now();
        let countdown = match status {
            Some(status) => format_solar_countdown_at(status.next_event.as_ref(), mode, now),
            None => match connection {
                ConnectionState::Disconnected(err) => err.clone(),
                _ => "Waiting for Lumos daemon...".to_owned(),
            },
        };

        let (p15_style, p15_border) = pill_button_variant(false, None, cx);
        let (p1h_style, p1h_border) = pill_button_variant(false, None, cx);
        // Sunrise pause is a neutral action like the others; no accent border.
        let (psun_style, psun_border) = pill_button_variant(false, None, cx);

        div()
            .pt(theme::space_8())
            .border_t_1()
            .border_color(theme::border_hairline())
            .flex()
            .items_center()
            .justify_between()
            .gap(theme::space_8())
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .child(
                        Icon::new(
                            if matches!(
                                status.map(|s| s.solar_phase),
                                Some(SolarPhase::Night | SolarPhase::SunsetTransition)
                            ) {
                                IconName::Moon
                            } else {
                                IconName::Sun
                            },
                        )
                        .size(px(12.0))
                        .text_color(theme::text_muted()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme::text_secondary())
                            .truncate()
                            .child(SharedString::from(countdown)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(theme::space_4())
                    .child(
                        Button::new("pause-15m")
                            .compact()
                            .small()
                            .custom(p15_style)
                            .border_1()
                            .border_color(p15_border)
                            .label("15m")
                            .disabled(!online)
                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                this.quick_pause(PauseMode::Minutes(15), cx);
                            })),
                    )
                    .child(
                        Button::new("pause-1h")
                            .compact()
                            .small()
                            .custom(p1h_style)
                            .border_1()
                            .border_color(p1h_border)
                            .label("1h")
                            .disabled(!online)
                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                this.quick_pause(PauseMode::Minutes(60), cx);
                            })),
                    )
                    .child(
                        Button::new("pause-sunrise")
                            .compact()
                            .small()
                            .custom(psun_style)
                            .border_1()
                            .border_color(psun_border)
                            .label("Sunrise")
                            .disabled(!online)
                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                this.quick_pause(PauseMode::UntilSunrise, cx);
                            })),
                    ),
            )
    }
}

impl Render for LumosFlyoutView {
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
            )
        };

        div()
            .id("lumos-flyout-root")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                if ev.keystroke.key == "escape" {
                    if this.settings_open {
                        this.settings_open = false;
                        cx.notify();
                    } else {
                        this.hide_to_idle_grace(window, cx);
                    }
                }
            }))
            .size_full()
            .bg(theme::bg_canvas())
            .text_color(theme::text_primary())
            .border_1()
            .border_color(theme::border_hairline())
            .rounded(theme::radius_card())
            .p(theme::space_16())
            .flex()
            .flex_col()
            .gap(theme::space_8())
            .child(self.render_header(&connection, status.as_ref(), config.as_ref(), cx))
            .when(self.settings_open, |this| {
                let props = SettingsViewProps {
                    config: config.as_ref(),
                    running_apps: &running_apps,
                    pending_rule_action: self.pending_rule_action,
                    gamma_status,
                    gamma_status_unlocked_by_daemon: status
                        .as_ref()
                        .is_some_and(|s| s.extended_gamma_unlocked),
                    uac_in_progress,
                    gamma_notice: gamma_notice.as_deref(),
                    settings_feedback: self.local_settings_feedback.as_ref(),
                    lat_input: &self.lat_input,
                    lon_input: &self.lon_input,
                    sunrise_input: &self.sunrise_input,
                    sunset_input: &self.sunset_input,
                    app_rule_input: &self.app_rule_input,
                };
                let callbacks = SettingsCallbacks {
                    on_schedule_mode: Self::on_schedule_mode,
                    on_apply_solar: Self::on_apply_solar,
                    on_apply_manual: Self::on_apply_manual,
                    on_toggle_fullscreen: Self::on_toggle_fullscreen,
                    on_toggle_autostart: Self::on_toggle_autostart,
                    on_set_rule_action: Self::on_set_rule_action,
                    on_add_rule_input: Self::on_add_rule_input,
                    on_add_running_app: Self::on_add_running_app,
                    on_refresh_apps: Self::on_refresh_apps,
                    on_toggle_existing_rule: Self::on_toggle_existing_rule,
                    on_remove_rule: Self::on_remove_rule,
                    on_unlock_gamma: Self::on_unlock_gamma,
                };
                this.child(render_settings_drawer(props, window, cx, callbacks))
            })
            .when(!self.settings_open, |this| {
                let needs_hdr_setup = status.as_ref().is_some_and(should_show_hdr_setup_banner);
                this.child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .flex()
                        .flex_col()
                        .justify_between()
                        .gap(theme::space_8())
                        .overflow_y_scrollbar()
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(theme::space_8())
                                .child(self.render_monitor_switcher(
                                    status.as_ref(),
                                    config.as_ref(),
                                    cx,
                                ))
                                .when(needs_hdr_setup, |this| {
                                    this.child(self.render_hdr_setup_banner(
                                        hdr_setup_notice.as_deref(),
                                        uac_in_progress,
                                        cx,
                                    ))
                                })
                                .child(self.render_sliders_section(
                                    status.as_ref(),
                                    config.as_ref(),
                                    gamma_status.is_unlocked(),
                                    cx,
                                ))
                                .child(self.render_presets_row(status.as_ref(), cx))
                                .when_some(
                                    status.as_ref().and_then(timed_profile_label),
                                    |this, label| {
                                        this.child(self.render_timed_profile_chip(&label))
                                    },
                                )
                                .when(status.as_ref().is_some_and(manual_offset_active), |this| {
                                    this.child(self.render_reset_offset_chip(cx))
                                })
                                .when_some(
                                    status.as_ref().and_then(als_flyout_chip_label),
                                    |this, label| this.child(self.render_als_chip(&label)),
                                ),
                        )
                        .child(self.render_footer(
                            &connection,
                            status.as_ref(),
                            config.as_ref(),
                            cx,
                        )),
                )
            })
    }
}

pub(crate) fn color_mode_accent(mode: MonitorColorMode) -> Option<Hsla> {
    match mode {
        MonitorColorMode::Hdr => Some(theme::status_alert()),
        MonitorColorMode::Acm => Some(theme::accent_warm()),
        MonitorColorMode::Sdr => None,
    }
}

pub(crate) fn complete_uac_reactivation(
    re_activate: Option<(FlyoutPlacement, FocusHandle)>,
    hwnd: Option<isize>,
    window: &mut Window,
    cx: &mut App,
) {
    if let Some((placement, focus)) = re_activate {
        window.activate_window();
        window.focus(&focus, cx);
        if let Some(hwnd) = hwnd {
            cx.foreground_executor()
                .spawn(async move {
                    apply_flyout_hwnd_bounds(hwnd, &placement);
                    let _ = show_and_activate_flyout_hwnd(hwnd, &placement);
                })
                .detach();
        }
    }
}

/// Capability badge on a monitor pill. The text (DDC / WMI / MHC2 / OFF)
/// is the signal; `color` only reinforces it, and badges always pair with
/// the pill label rather than standing alone.
pub(crate) fn cap_badge(text: &'static str, color: Hsla) -> impl IntoElement {
    cap_badge_owned(SharedString::from(text), color)
}

/// Same styling as [`cap_badge`] for runtime-computed labels (pause
/// countdowns, dynamic status text) that are not `'static`.
pub(crate) fn cap_badge_owned(text: SharedString, color: Hsla) -> impl IntoElement {
    div()
        .px(theme::space_4())
        .rounded(theme::radius_small())
        .bg(theme::bg_canvas())
        .text_size(px(9.0))
        .font_semibold()
        .text_color(color)
        .child(text)
}

fn truncate_display_name(name: &str, index: usize) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return format!("Display {index}");
    }
    let count = trimmed.chars().count();
    if count <= 12 {
        format!("{index} • {trimmed}")
    } else {
        let short: String = trimmed.chars().take(10).collect();
        format!("{index} • {short}...")
    }
}

#[cfg(test)]
mod tests {
    use super::format_slider_value;

    #[test]
    fn slider_value_uses_value_space_unit_shape() {
        assert_eq!(format_slider_value(6500, "K"), "6500 K");
        assert_eq!(format_slider_value(85, "%"), "85 %");
        assert_eq!(format_slider_value(0, "%"), "0 %");
        assert_eq!(format_slider_value(u32::MAX, "K"), "4294967295 K");
    }
}
