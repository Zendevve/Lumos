//! On-demand GPUI control flyout and settings dashboard powered by `gpui-kit`.
#![forbid(unsafe_code)]

pub mod ipc_client;
pub mod logic;
mod settings;
pub mod theme;

use std::cell::RefCell;
use std::rc::Rc;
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
    AnyWindowHandle, App, AppContext, Bounds, ClickEvent, Context, DisplayId, Entity, FocusHandle,
    Focusable, Hsla, InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement, QuitMode,
    Render, SharedString, Styled, Subscription, Window, WindowBounds, WindowKind, WindowOptions,
    application, div, point, px, size,
};
use lumos_core::config::{AppRuleAction, LumosConfig, ScheduleMode};
use lumos_core::ipc::{
    ApplyProfileParams, ColorBackendKind, DaemonStatus, MonitorColorMode, MonitorStatus, PauseMode,
    SetOverrideParams, SetPauseParams, UpdateConfigParams,
};
use lumos_core::schedule::SolarPhase;
use lumos_display::mhc2::{HdrSetupOutcome, setup_hdr_profiles};
use lumos_display::registry::{
    GammaRangeStatus, UnlockOutcome, read_gdi_icm_gamma_range_status, unlock_extended_gamma_range,
};
use lumos_win32::apps::enumerate_running_apps;
use lumos_win32::flyout::{
    FlyoutPlacement, apply_flyout_hwnd_bounds, hide_flyout_hwnd, resolve_tray_flyout_placement,
    show_and_activate_flyout_hwnd,
};
use lumos_win32::ui_instance::{UiInstanceGuard, UiStartupRole, acquire_ui_instance_or_signal};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use tracing::{info, warn};

use crate::ipc_client::{ConnectionState, IpcBridge, UiBridgeEvent, UiCommand};
use crate::logic::{
    BrightnessControlState, BrightnessMethod, HardwareDebounceTracker, MAX_KELVIN, MIN_KELVIN,
    SliderSyncGuard, StatusTone, TargetSelection, active_preset_key, apply_optimistic_monitor_sync,
    build_app_rules_patch, build_autostart_patch, build_brightness_override,
    build_coordinates_patch, build_manual_times_patch, build_monitor_sync_patch,
    build_pause_on_fullscreen_patch, build_schedule_mode_patch, format_solar_countdown_at,
    format_solar_phase_label, format_status_pill, is_status_paused, normalize_hhmm,
    parse_coordinates, remove_app_rule, resolve_brightness_for_target, resolve_color_temp_control,
    resolve_kelvin_for_target_with_config, resolve_override_dispatch, should_show_hdr_setup_banner,
    upsert_app_rule,
};
use crate::settings::{SettingsCallbacks, SettingsViewProps, render_settings_drawer};

/// Flyout logical dimensions (`360x440` logical px per PRD / spec).
pub const FLYOUT_LOGICAL_WIDTH: f32 = 360.0;
pub const FLYOUT_LOGICAL_HEIGHT: f32 = 440.0;

/// Grace duration after hiding on focus loss before full GPUI/DirectX process teardown.
pub const IDLE_EXIT_GRACE: Duration = Duration::from_secs(15);

/// Launches the on-demand GPUI flyout UI (`lumos.exe --ui`).
pub fn run_ui() -> Result<(), Box<dyn std::error::Error>> {
    lumos_win32::enable_per_monitor_dpi_awareness();

    let mut ui_guard = match acquire_ui_instance_or_signal() {
        Ok(UiStartupRole::SignaledExisting) => {
            info!("Woke existing Lumos UI instance; launcher exiting cleanly");
            return Ok(());
        }
        Ok(UiStartupRole::Primary(guard)) => guard,
        Err(err) => {
            warn!("Failed to acquire single-instance UI mutex ({err}); exiting");
            return Err(Box::new(err));
        }
    };

    let (show_wake_tx, show_wake_rx) = unbounded::<()>();
    if let Err(err) = ui_guard.spawn_show_listener(move || {
        let _ = show_wake_tx.unbounded_send(());
    }) {
        warn!("Failed to start UI wake listener: {err}");
    }

    let initial_placement =
        resolve_tray_flyout_placement(FLYOUT_LOGICAL_WIDTH, FLYOUT_LOGICAL_HEIGHT);
    let shared_guard = Rc::new(RefCell::new(Some(ui_guard)));
    let show_wake_rx_cell = RefCell::new(Some(show_wake_rx));

    application()
        .with_assets(Assets)
        .with_quit_mode(QuitMode::Explicit)
        .run(move |cx: &mut App| {
            gpui_kit::init(cx);
            theme::apply_lumos_theme(cx);

            let bounds = Bounds::new(
                point(
                    px(initial_placement.logical_x),
                    px(initial_placement.logical_y),
                ),
                size(
                    px(initial_placement.logical_width),
                    px(initial_placement.logical_height),
                ),
            );
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: None,
                focus: true,
                show: false,
                kind: WindowKind::PopUp,
                is_movable: false,
                is_resizable: false,
                display_id: Some(DisplayId::new(initial_placement.display_id)),
                ..Default::default()
            };

            let shared_guard = Rc::clone(&shared_guard);
            let show_wake_rx = show_wake_rx_cell.borrow_mut().take();

            let open_res = gpui_kit::open_window(options, cx, |window, cx| {
                let hwnd = extract_hwnd(window);
                let window_handle = window.window_handle_any();

                // Defer Win32 SetWindowPos / ShowWindow outside `Application::run`'s `&mut App`
                // borrow so synchronous WM_MOVE/WM_SIZE callbacks never collide with RefCell<App>.
                let mut async_cx = cx.to_async();
                let ui_fg = cx.foreground_executor().clone();
                cx.foreground_executor()
                    .spawn(async move {
                        if let Some(hwnd) = hwnd {
                            apply_flyout_hwnd_bounds(hwnd, &initial_placement);
                        }
                        let _ = async_cx.update_window(window_handle, |_, window, _| {
                            window.activate_window();
                        });
                        // `WindowsWindow::activate()` queues `SetWindowPlacement` on
                        // `foreground_executor`; queue our DPI-exact `SetWindowPos` & activation
                        // behind it so stale placement rects never overwrite the flyout anchor.
                        ui_fg
                            .spawn(async move {
                                if let Some(hwnd) = hwnd {
                                    apply_flyout_hwnd_bounds(hwnd, &initial_placement);
                                    let _ = show_and_activate_flyout_hwnd(hwnd, &initial_placement);
                                }
                            })
                            .detach();
                    })
                    .detach();

                cx.new(|cx| {
                    LumosFlyoutView::new(
                        window,
                        window_handle,
                        hwnd,
                        initial_placement,
                        shared_guard,
                        show_wake_rx,
                        cx,
                    )
                })
            });

            if let Err(err) = open_res {
                warn!("Failed to open Lumos flyout window: {err}");
                cx.quit();
            }
        });

    Ok(())
}

trait WindowAnyHandleExt {
    fn window_handle_any(&self) -> AnyWindowHandle;
}

impl WindowAnyHandleExt for Window {
    fn window_handle_any(&self) -> AnyWindowHandle {
        self.window_handle()
    }
}

fn extract_hwnd(window: &Window) -> Option<isize> {
    HasWindowHandle::window_handle(window)
        .ok()
        .and_then(|handle| match handle.as_raw() {
            RawWindowHandle::Win32(win32) => Some(win32.hwnd.get()),
            _ => None,
        })
}

fn pill_button_variant(
    selected: bool,
    border_accent: Option<Hsla>,
    cx: &App,
) -> (ButtonCustomVariant, Hsla) {
    if selected {
        let style = ButtonCustomVariant::new(cx)
            .color(theme::bg_active_surface())
            .foreground(theme::text_primary())
            .hover(theme::bg_active_surface())
            .active(theme::bg_active_surface());
        (style, border_accent.unwrap_or_else(theme::accent_cool))
    } else {
        let style = ButtonCustomVariant::new(cx)
            .color(theme::bg_elevated())
            .foreground(theme::text_secondary())
            .hover(theme::bg_active_surface())
            .active(theme::bg_active_surface());
        (style, theme::border_hairline())
    }
}

fn icon_surface_variant(active: bool, cx: &App) -> (ButtonCustomVariant, Hsla) {
    let style = ButtonCustomVariant::new(cx)
        .color(if active {
            theme::bg_active_surface()
        } else {
            theme::bg_elevated()
        })
        .foreground(theme::text_primary())
        .hover(theme::bg_active_surface())
        .active(theme::bg_active_surface());
    let border = if active {
        theme::border_strong()
    } else {
        theme::border_hairline()
    };
    (style, border)
}

struct LumosFlyoutView {
    focus_handle: FocusHandle,
    window_handle: AnyWindowHandle,
    hwnd: Option<isize>,
    placement: FlyoutPlacement,
    ui_guard: Rc<RefCell<Option<UiInstanceGuard>>>,

    ipc: Rc<RefCell<Option<IpcBridge>>>,
    connection: ConnectionState,
    status: Option<DaemonStatus>,
    config: Option<LumosConfig>,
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
    pending_rule_action: AppRuleAction,
    running_apps: Vec<String>,
    gamma_status: GammaRangeStatus,
    uac_in_progress: bool,
    gamma_notice: Option<String>,
    hdr_setup_notice: Option<String>,
    settings_feedback: Option<(String, bool)>,

    // Visibility & 15s idle teardown lifecycle
    visible: bool,
    ever_activated: bool,
    last_shown_at: Instant,
    hide_generation: u64,
    tearing_down: bool,

    _subscriptions: Vec<Subscription>,
}

impl Focusable for LumosFlyoutView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl LumosFlyoutView {
    fn new(
        window: &mut Window,
        window_handle: AnyWindowHandle,
        hwnd: Option<isize>,
        placement: FlyoutPlacement,
        ui_guard: Rc<RefCell<Option<UiInstanceGuard>>>,
        show_wake_rx: Option<futures::channel::mpsc::UnboundedReceiver<()>>,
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

        let (ipc_bridge, mut ipc_rx) = IpcBridge::spawn();
        let ipc = Rc::new(RefCell::new(Some(ipc_bridge)));

        let mut subscriptions = Vec::new();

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

        subscriptions.push(cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() {
                this.ever_activated = true;
            } else if this.visible
                && !this.uac_in_progress
                && (this.ever_activated
                    || this.last_shown_at.elapsed() > Duration::from_millis(600))
            {
                this.hide_to_idle_grace(window, cx);
            }
        }));

        let guard_close = Rc::clone(&ui_guard);
        let ipc_close = Rc::clone(&ipc);
        window.on_window_should_close(cx, move |window, cx| {
            release_resources(&guard_close, &ipc_close);
            window.remove_window();
            cx.quit();
            true
        });

        let wh_for_ipc = window_handle;
        cx.spawn(async move |this, cx| {
            while let Some(ev) = ipc_rx.next().await {
                let alive = cx
                    .update_window(wh_for_ipc, |_, window, cx| {
                        let _ = this.update(cx, |this, cx| {
                            this.handle_ipc_event(ev, window, cx);
                        });
                    })
                    .is_ok();
                if !alive {
                    break;
                }
            }
        })
        .detach();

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

        if let Some(mut wake_rx) = show_wake_rx {
            let wh_for_wake = window_handle;
            cx.spawn(async move |this, cx| {
                while let Some(()) = wake_rx.next().await {
                    let updated = cx
                        .update_window(wh_for_wake, |_, window, cx| {
                            let _ = this.update(cx, |this, cx| {
                                this.show_from_wake(window, cx);
                            });
                        })
                        .is_ok();
                    if !updated {
                        break;
                    }
                }
            })
            .detach();
        }

        let running_apps = enumerate_running_apps();
        let gamma_status = read_gdi_icm_gamma_range_status();

        Self {
            focus_handle,
            window_handle,
            hwnd,
            placement,
            ui_guard,
            ipc,
            connection: ConnectionState::Connecting,
            status: None,
            config: None,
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
            pending_rule_action: AppRuleAction::Pause,
            running_apps,
            gamma_status,
            uac_in_progress: false,
            gamma_notice: None,
            hdr_setup_notice: None,
            settings_feedback: None,
            visible: true,
            ever_activated: false,
            last_shown_at: Instant::now(),
            hide_generation: 0,
            tearing_down: false,
            _subscriptions: subscriptions,
        }
    }

    fn send_ipc(&self, cmd: UiCommand) {
        if let Some(bridge) = self.ipc.borrow().as_ref() {
            bridge.send(cmd);
        }
    }

    fn handle_ipc_event(&mut self, ev: UiBridgeEvent, window: &mut Window, cx: &mut Context<Self>) {
        match ev {
            UiBridgeEvent::ConnectionChanged(state) => {
                self.connection = state;
                if matches!(self.connection, ConnectionState::Connected) {
                    self.settings_feedback = None;
                }
                cx.notify();
            }
            UiBridgeEvent::Status(status) => {
                self.apply_daemon_status(status, window, cx);
            }
            UiBridgeEvent::Config(config) => {
                if !self.settings_open {
                    self.inputs_hydrated_from_config = false;
                }
                self.apply_config(config, window, cx);
            }
            UiBridgeEvent::ConfigAndStatus { config, status } => {
                self.inputs_hydrated_from_config = false;
                self.apply_config(config, window, cx);
                self.apply_daemon_status(status, window, cx);
                self.settings_feedback = Some(("Saved settings".to_owned(), false));
                cx.notify();
            }
            UiBridgeEvent::TopologyChanged { monitors } => {
                if let Some(status) = self.status.as_mut() {
                    status.monitors = monitors;
                }
                self.reconcile_and_sync_sliders(window, cx);
                cx.notify();
            }
            UiBridgeEvent::HdrModeChanged {
                monitor_id,
                hdr_active,
            } => {
                if let Some(status) = self.status.as_mut()
                    && let Some(mon) = status.monitors.iter_mut().find(|m| m.id == monitor_id)
                {
                    mon.hdr_active = hdr_active;
                }
                self.reconcile_and_sync_sliders(window, cx);
                cx.notify();
            }
            UiBridgeEvent::RpcError(err) => {
                self.settings_feedback = Some((err, true));
                cx.notify();
            }
        }
    }

    fn apply_daemon_status(
        &mut self,
        status: DaemonStatus,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if status.hdr_profiles_installed && !self.uac_in_progress {
            self.hdr_setup_notice = None;
        }
        self.status = Some(status);
        self.reconcile_and_sync_sliders(window, cx);
        cx.notify();
    }

    fn apply_config(&mut self, config: LumosConfig, window: &mut Window, cx: &mut Context<Self>) {
        if !self.inputs_hydrated_from_config {
            self.hydrate_settings_inputs(&config, window, cx);
            self.inputs_hydrated_from_config = true;
        }
        self.config = Some(config);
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
        let Some(status) = &self.status else {
            return;
        };
        self.target = self.target.reconcile(&status.monitors);
        let now = Instant::now();

        if !self.kelvin_sync_guard.should_suppress_external_sync(now) {
            let kelvin =
                resolve_kelvin_for_target_with_config(status, self.config.as_ref(), &self.target);
            if kelvin != self.preview_kelvin {
                self.preview_kelvin = kelvin;
                self.kelvin_slider
                    .update(cx, |s, cx| s.set_value(f32::from(kelvin), window, cx));
            }
        }

        let ctrl = resolve_brightness_for_target(status, self.config.as_ref(), &self.target);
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

    fn dispatch_slider_override(&mut self, mut params: SetOverrideParams) {
        let plan =
            resolve_override_dispatch(self.status.as_ref(), self.config.as_ref(), &self.target);
        if let Some(unlink) = plan.unlink_sync_patch {
            apply_optimistic_monitor_sync(
                &mut self.config,
                &unlink.monitor_id,
                &unlink.friendly_name,
                false,
            );
            self.send_ipc(UiCommand::UpdateConfig(UpdateConfigParams {
                patch: unlink.patch,
            }));
        }
        params.monitor_id = plan.monitor_id;
        self.send_ipc(UiCommand::SetOverride(params));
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
            self.dispatch_slider_override(SetOverrideParams {
                monitor_id: self.target.monitor_id().map(ToOwned::to_owned),
                kelvin: Some(u32::from(clamped)),
                sw_brightness: None,
                hw_brightness: None,
                commit_hardware: false,
            });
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
            self.dispatch_slider_override(build_brightness_override(
                &self.target,
                BrightnessMethod::Software,
                val,
                false,
            ));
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
                self.dispatch_slider_override(build_brightness_override(
                    &self.target,
                    self.brightness_control.method,
                    dispatch.value,
                    dispatch.commit_hardware,
                ));
            }
        } else {
            self.sw_sync_guard.on_release(now);
            self.dispatch_slider_override(build_brightness_override(
                &self.target,
                BrightnessMethod::Software,
                val,
                false,
            ));
        }
        cx.notify();
    }

    fn poll_hardware_debounce(&mut self, cx: &mut Context<Self>) {
        if !self.brightness_control.method.is_hardware() {
            return;
        }
        if let Some(dispatch) = self.hw_debounce.poll(Instant::now()) {
            self.dispatch_slider_override(build_brightness_override(
                &self.target,
                self.brightness_control.method,
                dispatch.value,
                dispatch.commit_hardware,
            ));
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
        let paused = self.status.as_ref().is_some_and(is_status_paused);
        let mode = if paused {
            PauseMode::None
        } else {
            PauseMode::Indefinite
        };
        self.send_ipc(UiCommand::SetPause(SetPauseParams { mode }));
        cx.notify();
    }

    fn quick_pause(&mut self, mode: PauseMode, cx: &mut Context<Self>) {
        self.hw_debounce.reset();
        self.sw_sync_guard.reset();
        self.kelvin_sync_guard.reset();
        self.send_ipc(UiCommand::SetPause(SetPauseParams { mode }));
        cx.notify();
    }

    fn apply_preset(&mut self, preset: &str, cx: &mut Context<Self>) {
        self.hw_debounce.reset();
        self.sw_sync_guard.reset();
        self.kelvin_sync_guard.reset();
        if preset == "auto" {
            self.send_ipc(UiCommand::ReturnToAuto);
        } else {
            self.send_ipc(UiCommand::ApplyProfile(ApplyProfileParams {
                name: preset.to_owned(),
            }));
        }
        cx.notify();
    }

    fn selected_monitor_status(&self) -> Option<&MonitorStatus> {
        let TargetSelection::Monitor(id) = &self.target else {
            return None;
        };
        self.status
            .as_ref()
            .and_then(|s| s.monitors.iter().find(|m| &m.id == id))
    }

    fn hide_to_idle_grace(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if !self.visible || self.tearing_down {
            return;
        }
        let now = Instant::now();
        if self.hw_debounce.is_dragging()
            && let Some(dispatch) = self.hw_debounce.on_release(self.preview_brightness, now)
        {
            self.dispatch_slider_override(build_brightness_override(
                &self.target,
                self.brightness_control.method,
                dispatch.value,
                true,
            ));
        }

        self.visible = false;
        self.kelvin_sync_guard.on_release(now);
        self.sw_sync_guard.on_release(now);
        self.hide_generation = self.hide_generation.wrapping_add(1);
        let hide_gen = self.hide_generation;

        if let Some(hwnd) = self.hwnd {
            cx.foreground_executor()
                .spawn(async move {
                    hide_flyout_hwnd(hwnd);
                })
                .detach();
        }

        let wh = self.window_handle;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(IDLE_EXIT_GRACE).await;
            let _ = cx.update_window(wh, |_, window, cx| {
                let _ = this.update(cx, |this, cx| {
                    this.complete_idle_teardown(hide_gen, window, cx);
                });
            });
        })
        .detach();
        cx.notify();
    }

    fn complete_idle_teardown(
        &mut self,
        hide_gen: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.visible || self.hide_generation != hide_gen || self.tearing_down {
            return;
        }

        let wake_aborted_teardown = self
            .ui_guard
            .borrow_mut()
            .as_mut()
            .is_some_and(UiInstanceGuard::abort_shutdown_if_pending_show);
        if wake_aborted_teardown {
            self.show_from_wake(window, cx);
            return;
        }

        self.tearing_down = true;
        info!("15s idle grace elapsed; tearing down lumos-ui cleanly to 0 MB VRAM");
        release_resources(&self.ui_guard, &self.ipc);
        window.remove_window();
        cx.quit();
    }

    fn show_from_wake(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.tearing_down {
            return;
        }
        if let Some(guard) = self.ui_guard.borrow().as_ref() {
            let _ = guard.take_pending_show();
        }
        self.hide_generation = self.hide_generation.wrapping_add(1);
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

        self.gamma_status = read_gdi_icm_gamma_range_status();
        self.running_apps = enumerate_running_apps();
        if let Some(bridge) = self.ipc.borrow().as_ref() {
            bridge.reconnect_now();
        }
        cx.notify();
    }

    fn open_settings(&mut self, cx: &mut Context<Self>) {
        self.settings_open = true;
        self.settings_feedback = None;
        self.gamma_status = read_gdi_icm_gamma_range_status();
        self.running_apps = enumerate_running_apps();
        cx.notify();
    }

    // --- Settings Drawer callbacks ---

    fn on_schedule_mode(
        &mut self,
        mode: ScheduleMode,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.settings_feedback = None;
        self.send_ipc(UiCommand::UpdateConfig(UpdateConfigParams {
            patch: build_schedule_mode_patch(mode),
        }));
        cx.notify();
    }

    fn on_apply_solar(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let lat = self.lat_input.read(cx).value();
        let lon = self.lon_input.read(cx).value();
        match parse_coordinates(&lat, &lon) {
            Ok((lat_val, lon_val)) => {
                self.settings_feedback = None;
                self.send_ipc(UiCommand::UpdateConfig(UpdateConfigParams {
                    patch: build_coordinates_patch(lat_val, lon_val),
                }));
            }
            Err(err) => {
                self.settings_feedback = Some((err, true));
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
                self.settings_feedback = Some((err, true));
                cx.notify();
                return;
            }
        };
        let ss = match normalize_hhmm(&sunset, "Sunset") {
            Ok(v) => v,
            Err(err) => {
                self.settings_feedback = Some((err, true));
                cx.notify();
                return;
            }
        };
        self.settings_feedback = None;
        self.send_ipc(UiCommand::UpdateConfig(UpdateConfigParams {
            patch: build_manual_times_patch(&sr, &ss),
        }));
        cx.notify();
    }

    fn on_toggle_fullscreen(
        &mut self,
        checked: bool,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.send_ipc(UiCommand::UpdateConfig(UpdateConfigParams {
            patch: build_pause_on_fullscreen_patch(checked),
        }));
        cx.notify();
    }

    fn on_toggle_autostart(&mut self, checked: bool, _window: &mut Window, cx: &mut Context<Self>) {
        self.send_ipc(UiCommand::UpdateConfig(UpdateConfigParams {
            patch: build_autostart_patch(checked),
        }));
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
        let Some(cfg) = &self.config else {
            return;
        };
        let Some(next_rules) = upsert_app_rule(&cfg.app_rules, &raw, self.pending_rule_action)
        else {
            self.settings_feedback =
                Some(("Enter an executable name such as vlc.exe".to_owned(), true));
            cx.notify();
            return;
        };
        self.app_rule_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.settings_feedback = None;
        self.send_ipc(UiCommand::UpdateConfig(UpdateConfigParams {
            patch: build_app_rules_patch(&next_rules),
        }));
        cx.notify();
    }

    fn on_add_running_app(&mut self, exe: String, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(cfg) = &self.config else {
            return;
        };
        if let Some(next_rules) = upsert_app_rule(&cfg.app_rules, &exe, self.pending_rule_action) {
            self.send_ipc(UiCommand::UpdateConfig(UpdateConfigParams {
                patch: build_app_rules_patch(&next_rules),
            }));
            cx.notify();
        }
    }

    fn on_refresh_apps(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.running_apps = enumerate_running_apps();
        cx.notify();
    }

    fn on_toggle_existing_rule(
        &mut self,
        exe: String,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(cfg) = &self.config else {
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
        if let Some(next_rules) = upsert_app_rule(&cfg.app_rules, &exe, next) {
            self.send_ipc(UiCommand::UpdateConfig(UpdateConfigParams {
                patch: build_app_rules_patch(&next_rules),
            }));
            cx.notify();
        }
    }

    fn on_remove_rule(&mut self, exe: String, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(cfg) = &self.config else {
            return;
        };
        let next_rules = remove_app_rule(&cfg.app_rules, &exe);
        self.send_ipc(UiCommand::UpdateConfig(UpdateConfigParams {
            patch: build_app_rules_patch(&next_rules),
        }));
        cx.notify();
    }

    fn prepare_uac_reactivation(&mut self) -> Option<(FlyoutPlacement, FocusHandle)> {
        if self.visible && !self.tearing_down {
            self.ever_activated = false;
            self.last_shown_at = Instant::now();
            Some((self.placement, self.focus_handle.clone()))
        } else {
            None
        }
    }

    fn spawn_uac_action<T: Send + 'static>(
        &mut self,
        thread_name: &'static str,
        work: impl FnOnce() -> Result<T, String> + Send + 'static,
        on_finish: impl FnOnce(
            &mut Self,
            Result<Result<T, String>, futures::channel::oneshot::Canceled>,
        ) + 'static,
        cx: &mut Context<Self>,
    ) {
        let (tx, rx) = futures::channel::oneshot::channel::<Result<T, String>>();
        std::thread::Builder::new()
            .name(thread_name.to_owned())
            .spawn(move || {
                let _ = tx.send(work());
            })
            .ok();

        let wh = self.window_handle;
        let hwnd = self.hwnd;
        cx.spawn(async move |this, cx| {
            let outcome = rx.await;
            let _ = cx.update_window(wh, |_, window, cx| {
                let mut re_activate: Option<(FlyoutPlacement, FocusHandle)> = None;
                let _ = this.update(cx, |this, cx| {
                    this.uac_in_progress = false;
                    on_finish(this, outcome);
                    re_activate = this.prepare_uac_reactivation();
                    cx.notify();
                });

                complete_uac_reactivation(re_activate, hwnd, window, cx);
            });
        })
        .detach();
    }

    fn on_unlock_gamma(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.uac_in_progress {
            return;
        }
        self.uac_in_progress = true;
        self.gamma_notice = Some("Waiting for Administrator UAC authorization...".to_owned());
        cx.notify();

        self.spawn_uac_action(
            "lumos-uac-unlock",
            || unlock_extended_gamma_range(false).map_err(|e| e.to_string()),
            |this, outcome| {
                this.gamma_status = read_gdi_icm_gamma_range_status();
                match outcome {
                    Ok(Ok(
                        UnlockOutcome::UnlockedDirect { reboot_required }
                        | UnlockOutcome::UnlockedElevated { reboot_required },
                    )) => {
                        this.gamma_notice = Some(if reboot_required {
                            "Registry unlocked! Please sign out or reboot Windows to activate < 2700K ramps."
                                .to_owned()
                        } else {
                            "Extended gamma range unlocked and ready.".to_owned()
                        });
                        this.send_ipc(UiCommand::RefreshAll);
                    }
                    Ok(Ok(UnlockOutcome::AlreadyUnlocked)) => {
                        this.gamma_notice = Some(
                            "GdiIcmGammaRange is already unlocked (reboot required only if changed this session)."
                                .to_owned(),
                        );
                        this.send_ipc(UiCommand::RefreshAll);
                    }
                    Ok(Err(err)) => {
                        this.gamma_notice = Some(format!("Unlock canceled or failed: {err}"));
                    }
                    Err(_) => {
                        this.gamma_notice =
                            Some("Unlock helper channel closed unexpectedly.".to_owned());
                    }
                }
            },
            cx,
        );
    }

    fn on_setup_hdr(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.uac_in_progress {
            return;
        }
        self.uac_in_progress = true;
        self.hdr_setup_notice = Some("Waiting for Administrator UAC authorization...".to_owned());
        cx.notify();

        self.spawn_uac_action(
            "lumos-uac-setup-hdr",
            || setup_hdr_profiles(false, false).map_err(|e| e.to_string()),
            |this, outcome| match outcome {
                Ok(Ok(
                    HdrSetupOutcome::InstalledDirect { .. }
                    | HdrSetupOutcome::InstalledElevated { .. }
                    | HdrSetupOutcome::AlreadyInstalled { .. },
                )) => {
                    this.hdr_setup_notice = None;
                    this.send_ipc(UiCommand::RefreshAll);
                }
                Ok(Ok(
                    HdrSetupOutcome::AlreadyUninstalled
                    | HdrSetupOutcome::UninstalledDirect { .. }
                    | HdrSetupOutcome::UninstalledElevated { .. },
                )) => {
                    this.hdr_setup_notice = None;
                }
                Ok(Err(err)) => {
                    this.hdr_setup_notice = Some(format!("HDR setup canceled or failed: {err}"));
                }
                Err(_) => {
                    this.hdr_setup_notice =
                        Some("HDR setup helper channel closed unexpectedly.".to_owned());
                }
            },
            cx,
        );
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let (pill_text, tone) = match (&self.connection, &self.status) {
            (ConnectionState::Disconnected(_), None) => {
                ("Daemon Offline".to_owned(), StatusTone::Paused)
            }
            (ConnectionState::Connecting, None) => {
                ("Connecting...".to_owned(), StatusTone::Override)
            }
            (_, Some(status)) => format_status_pill(status),
            (_, None) => ("Connecting...".to_owned(), StatusTone::Override),
        };

        let dot_color = match tone {
            StatusTone::ActiveWarm => theme::accent_warm(),
            StatusTone::ActiveCool => theme::accent_cool(),
            StatusTone::Override => theme::kelvin_indicator_color(self.preview_kelvin),
            StatusTone::Paused => theme::status_alert(),
        };

        let paused = self.status.as_ref().is_some_and(is_status_paused);
        let phase_label = self.status.as_ref().map_or("Waiting for daemon", |s| {
            format_solar_phase_label(s.solar_phase)
        });
        let kelvin_color = theme::kelvin_indicator_color(self.preview_kelvin);

        let (retry_style, retry_border) = icon_surface_variant(false, cx);
        let (pause_style, pause_border) = icon_surface_variant(paused, cx);
        let (settings_style, settings_border) = icon_surface_variant(self.settings_open, cx);

        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(3.0))
                    .min_w_0()
                    .flex_1()
                    .child(
                        div().flex().items_center().gap(px(6.0)).child(
                            div()
                                .px(px(8.0))
                                .py(px(3.0))
                                .rounded(px(999.0))
                                .bg(theme::bg_card())
                                .border_1()
                                .border_color(theme::border_hairline())
                                .flex()
                                .items_center()
                                .gap(px(5.0))
                                .child(div().size(px(6.0)).rounded(px(999.0)).bg(dot_color))
                                .child(
                                    div()
                                        .text_xs()
                                        .font_medium()
                                        .text_color(theme::text_primary())
                                        .truncate()
                                        .child(SharedString::from(pill_text)),
                                ),
                        ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(5.0))
                            .pl(px(2.0))
                            .child(
                                div()
                                    .text_xs()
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
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .when(
                        matches!(self.connection, ConnectionState::Disconnected(_)),
                        |this| {
                            this.child(
                                Button::new("retry-connect")
                                    .compact()
                                    .xsmall()
                                    .custom(retry_style)
                                    .border_1()
                                    .border_color(retry_border)
                                    .label("Retry")
                                    .on_click(cx.listener(|this, _ev, _window, cx| {
                                        if let Some(bridge) = this.ipc.borrow().as_ref() {
                                            bridge.reconnect_now();
                                        }
                                        cx.notify();
                                    })),
                            )
                        },
                    )
                    .child(
                        Button::new("header-pause-toggle")
                            .compact()
                            .xsmall()
                            .custom(pause_style)
                            .border_1()
                            .border_color(pause_border)
                            .icon(if paused {
                                IconName::Play
                            } else {
                                IconName::Pause
                            })
                            .label(if paused { "Resume" } else { "Pause" })
                            .disabled(self.status.is_none())
                            .on_click(cx.listener(Self::toggle_pause_quick)),
                    )
                    .child(
                        Button::new("header-settings-toggle")
                            .compact()
                            .xsmall()
                            .custom(settings_style)
                            .border_1()
                            .border_color(settings_border)
                            .icon(if self.settings_open {
                                IconName::ChevronLeft
                            } else {
                                IconName::Settings
                            })
                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                if this.settings_open {
                                    this.settings_open = false;
                                    this.settings_feedback = None;
                                    cx.notify();
                                } else {
                                    this.open_settings(cx);
                                }
                            })),
                    ),
            )
    }

    fn render_monitor_switcher(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let monitors = self
            .status
            .as_ref()
            .map(|s| s.monitors.as_slice())
            .unwrap_or(&[]);
        let is_all = matches!(self.target, TargetSelection::All);
        let selected_mon = self.selected_monitor_status().cloned();
        let (all_style, all_border) = pill_button_variant(is_all, None, cx);

        let monitor_pills: Vec<_> = monitors
            .iter()
            .enumerate()
            .map(|(idx, mon)| {
                let selected =
                    matches!(&self.target, TargetSelection::Monitor(id) if id == &mon.id);
                let mon_id = mon.id.clone();
                let short_name = truncate_display_name(&mon.friendly_name, idx + 1);
                let color_mode = mon.color_mode();
                let accent = color_mode_accent(color_mode);
                let (mon_style, mon_border) = pill_button_variant(selected, accent, cx);
                Button::new(("mon-pill", idx))
                    .compact()
                    .xsmall()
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
            .gap(px(6.0))
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .pb(px(2.0))
                    .overflow_x_scrollbar()
                    .child(
                        Button::new("mon-all")
                            .compact()
                            .xsmall()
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
                let sync = self
                    .config
                    .as_ref()
                    .and_then(|c| c.monitors.get(&mon.id))
                    .is_none_or(|m| m.sync_with_master);
                this.child(
                    div()
                        .px(px(8.0))
                        .py(px(4.0))
                        .rounded(px(6.0))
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
                                .disabled(self.config.is_none())
                                .with_size(Size::Small)
                                .color(theme::accent_cool())
                                .on_change(cx.listener(
                                    move |this, checked: &bool, _window, cx| {
                                        let Some(patch) = this.config.as_ref().map(|cfg| {
                                            build_monitor_sync_patch(
                                                cfg, &mon_id, &friendly, *checked,
                                            )
                                        }) else {
                                            return;
                                        };
                                        apply_optimistic_monitor_sync(
                                            &mut this.config,
                                            &mon_id,
                                            &friendly,
                                            *checked,
                                        );
                                        this.send_ipc(UiCommand::UpdateConfig(
                                            UpdateConfigParams { patch },
                                        ));
                                        cx.notify();
                                    },
                                )),
                        ),
                )
            })
    }

    fn render_hdr_setup_banner(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let message = self
            .hdr_setup_notice
            .as_deref()
            .unwrap_or("HDR/ACM active: install MHC2 color profiles.")
            .to_owned();
        let (btn_style, btn_border) = pill_button_variant(false, Some(theme::accent_warm()), cx);

        div()
            .px(px(8.0))
            .py(px(6.0))
            .rounded(px(8.0))
            .bg(theme::bg_card())
            .border_1()
            .border_color(theme::border_hairline())
            .flex()
            .items_center()
            .justify_between()
            .gap(px(6.0))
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
                            .text_color(theme::accent_warm()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme::text_secondary())
                            .truncate()
                            .child(SharedString::from(message)),
                    ),
            )
            .child(
                Button::new("hdr-setup-btn")
                    .compact()
                    .xsmall()
                    .custom(btn_style)
                    .border_1()
                    .border_color(btn_border)
                    .label(if self.uac_in_progress {
                        "Authorizing..."
                    } else {
                        "Setup HDR"
                    })
                    .disabled(self.uac_in_progress)
                    .on_click(cx.listener(|this, _ev, window, cx| {
                        this.on_setup_hdr(window, cx);
                    })),
            )
    }

    fn render_sliders_section(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let kelvin_color = theme::kelvin_indicator_color(self.preview_kelvin);
        let online = self.status.is_some();
        let color_temp_ctrl = self.status.as_ref().map_or_else(
            || crate::logic::ColorTempControlState {
                enabled: false,
                backend_label: "None",
                show_gdi_clamp_warning: false,
                hint: None,
            },
            |s| resolve_color_temp_control(s, self.config.as_ref(), &self.target),
        );

        let clamped_warning = !self.gamma_status.is_unlocked()
            && color_temp_ctrl.show_gdi_clamp_warning
            && self
                .status
                .as_ref()
                .is_some_and(|s| !s.extended_gamma_unlocked && self.preview_kelvin < 2700);

        let brightness_method_label = self.brightness_control.method.label();
        let brightness_enabled = online && self.brightness_control.enabled;

        div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            // Kelvin card
            .child(
                div()
                    .p(px(10.0))
                    .rounded(px(10.0))
                    .bg(theme::bg_card())
                    .border_1()
                    .border_color(theme::border_hairline())
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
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
                                            .text_xs()
                                            .font_medium()
                                            .text_color(theme::text_primary())
                                            .child("Color Temperature"),
                                    )
                                    .child(
                                        div()
                                            .px(px(5.0))
                                            .py(px(1.0))
                                            .rounded(px(4.0))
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
                                    .text_sm()
                                    .font_semibold()
                                    .text_color(kelvin_color)
                                    .child(format!("{}K", self.preview_kelvin)),
                            ),
                    )
                    .child(
                        Slider::new(&self.kelvin_slider)
                            .horizontal()
                            .disabled(!online || !color_temp_ctrl.enabled)
                            .bg(kelvin_color)
                            .text_color(theme::text_primary()),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .text_xs()
                            .text_color(theme::text_muted())
                            .child("1000K Warm")
                            .child("6500K")
                            .child("10000K Cool"),
                    )
                    .when_some(color_temp_ctrl.hint, |this, hint| {
                        this.child(
                            div()
                                .text_xs()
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
                                .gap(px(6.0))
                                .child(
                                    div()
                                        .text_xs()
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
                    .p(px(10.0))
                    .rounded(px(10.0))
                    .bg(theme::bg_card())
                    .border_1()
                    .border_color(theme::border_hairline())
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        Icon::new(IconName::Sun)
                                            .size(px(13.0))
                                            .text_color(theme::text_secondary()),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_medium()
                                            .text_color(theme::text_primary())
                                            .child("Brightness"),
                                    )
                                    .child(
                                        div()
                                            .px(px(5.0))
                                            .py(px(1.0))
                                            .rounded(px(4.0))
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
                                    .text_sm()
                                    .font_semibold()
                                    .text_color(theme::text_primary())
                                    .child(format!("{}%", self.preview_brightness)),
                            ),
                    )
                    .child(
                        Slider::new(&self.brightness_slider)
                            .horizontal()
                            .disabled(!brightness_enabled)
                            .bg(theme::text_primary())
                            .text_color(theme::text_primary()),
                    )
                    .when_some(self.brightness_control.hint, |this, hint| {
                        this.child(div().text_xs().text_color(theme::text_muted()).child(hint))
                    }),
            )
    }

    fn render_presets_row(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let active = self.status.as_ref().and_then(active_preset_key);
        let online = self.status.is_some();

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
                    .xsmall()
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
            .gap(px(6.0))
            .children(preset_buttons)
    }

    fn render_footer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let online = self.status.is_some();
        let mode = self.config.as_ref().map(|c| c.schedule.mode);
        let now = Utc::now();
        let countdown = match &self.status {
            Some(status) => format_solar_countdown_at(status.next_event.as_ref(), mode, now),
            None => match &self.connection {
                ConnectionState::Disconnected(err) => err.clone(),
                _ => "Waiting for Lumos daemon...".to_owned(),
            },
        };

        let (p15_style, p15_border) = pill_button_variant(false, None, cx);
        let (p1h_style, p1h_border) = pill_button_variant(false, None, cx);
        let (psun_style, psun_border) = pill_button_variant(false, Some(theme::accent_warm()), cx);

        div()
            .pt(px(6.0))
            .border_t_1()
            .border_color(theme::border_hairline())
            .flex()
            .items_center()
            .justify_between()
            .gap(px(6.0))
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
                                self.status.as_ref().map(|s| s.solar_phase),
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
                    .gap(px(3.0))
                    .child(
                        Button::new("pause-15m")
                            .compact()
                            .xsmall()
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
                            .xsmall()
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
                            .xsmall()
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
            .rounded(px(10.0))
            .p(px(10.0))
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(self.render_header(cx))
            .when(self.settings_open, |this| {
                let props = SettingsViewProps {
                    config: self.config.as_ref(),
                    running_apps: &self.running_apps,
                    pending_rule_action: self.pending_rule_action,
                    gamma_status: self.gamma_status,
                    gamma_status_unlocked_by_daemon: self
                        .status
                        .as_ref()
                        .is_some_and(|s| s.extended_gamma_unlocked),
                    uac_in_progress: self.uac_in_progress,
                    gamma_notice: self.gamma_notice.as_deref(),
                    settings_feedback: self.settings_feedback.as_ref(),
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
                let needs_hdr_setup = self
                    .status
                    .as_ref()
                    .is_some_and(should_show_hdr_setup_banner);
                this.child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .flex()
                        .flex_col()
                        .justify_between()
                        .gap(px(6.0))
                        .overflow_y_scrollbar()
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(6.0))
                                .child(self.render_monitor_switcher(cx))
                                .when(needs_hdr_setup, |this| {
                                    this.child(self.render_hdr_setup_banner(cx))
                                })
                                .child(self.render_sliders_section(cx))
                                .child(self.render_presets_row(cx)),
                        )
                        .child(self.render_footer(cx)),
                )
            })
    }
}

fn color_mode_accent(mode: MonitorColorMode) -> Option<Hsla> {
    match mode {
        MonitorColorMode::Hdr => Some(theme::status_alert()),
        MonitorColorMode::Acm => Some(theme::accent_warm()),
        MonitorColorMode::Sdr => None,
    }
}

fn complete_uac_reactivation(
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

fn release_resources(
    guard: &Rc<RefCell<Option<UiInstanceGuard>>>,
    ipc: &Rc<RefCell<Option<IpcBridge>>>,
) {
    if let Some(guard) = guard.borrow_mut().take() {
        guard.release_for_shutdown();
    }
    if let Some(bridge) = ipc.borrow_mut().take() {
        bridge.shutdown();
    }
}

fn cap_badge(text: &'static str, color: Hsla) -> impl IntoElement {
    div()
        .px(px(3.0))
        .rounded(px(3.0))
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
