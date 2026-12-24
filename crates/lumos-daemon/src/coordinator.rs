//! Core async coordinator loop running on Tokio `current_thread`.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use lumos_core::color::{
    MAX_KELVIN, MIN_KELVIN, build_gamma_ramp, grayscale_rgb_multiplier, kelvin_to_rgb,
};
use lumos_core::color_backend::{
    ColorBackendFacts, DdcCapabilities, RgbGainCapabilities, RgbGainPercent, select_color_backend,
    skipped_color_backend,
};
use lumos_core::config::{
    AlsMode, BackendOverride, LumosConfig, MonitorConfig, OsdStyle, ProfileConfig,
    TurnOffMonitorFacts, build_turn_off_intent,
};
use lumos_core::ipc::{
    AlsStatus, ApplyProfileParams, ColorBackendKind, DaemonEvent, DaemonStatus, DiagnosticsReport,
    GetContrastParams, GetDiscreteVcpResponse, GetGenericVcpParams, ListHueLightsParams,
    LumosCommand, MonitorBounds, MonitorDiagnostics, MonitorStatus, PairHueBridgeParams, PauseMode,
    RPC_INTERNAL_ERROR, RPC_INVALID_PARAMS, RemoveHueBridgeParams, RpcError, SetContrastParams,
    SetDiscreteVcpResponse, SetGenericVcpParams, SetMonitorPauseParams, SetOverrideParams,
    SetPauseParams, SetSchedulePreviewParams, SetTimedProfileParams, UpdateConfigParams,
};
use lumos_core::mapping::HwBrightnessMapping;
use lumos_core::osd::{HotkeyOsdOutcome, format_hotkey_osd_text};
use lumos_core::schedule::{ScheduleEvaluation, evaluate_schedule};
use lumos_core::smart_lighting::{
    HueTargetConfig, SmartLightCapability, SmartLightingPolicy, SmartPollOutcome,
    SmartSendDecision, SmartTargetConfig, apply_poll_outcome, is_local_endpoint_host,
    sent_states_for_target,
};
use lumos_core::state::{
    DisplayTransitionState, EEPROM_SLIDER_DEBOUNCE_MS_FLOOR, OverrideSource, PresenceFacts,
    ResolvedMonitorState, StateMachine, TIMED_PROFILE_MAX_MINUTES, TIMED_PROFILE_MIN_MINUTES,
    TargetDisplayState,
};
use lumos_display::guard::HardwareWriteStatus;
use lumos_display::mhc2::{CustomMhc2Key, QuantizedMhc2Key};
use lumos_display::{DisplayBackend, DisplayCommand, DisplayError, MonitorId, MonitorInfo};
use lumos_win32::host::{Win32Control, Win32Event, Win32HostHandle};
use lumos_win32::hotkey::HotkeyAction;
use lumos_win32::pipe::IncomingRpc;
use lumos_win32::tray::{
    TrayAction, TrayStateUpdate, launch_dashboard_process, launch_ui_process, toggle_ui_process,
};
use serde_json::Value;
use tokio::sync::{Notify, broadcast, mpsc, watch};
use tokio::time::{Instant, Interval, MissedTickBehavior};
use tracing::{debug, info, warn};

use crate::DaemonOptions;
use crate::hardware::{
    ContrastWorkerOutcome, DiscreteVcpKind, DiscreteWorkerOutcome, GenericVcpOutcome,
    HardwareRunner, HwWriteOutcome, PowerOffOutcome, RgbGainWorkerOutcome, WatchdogFinding,
};
use crate::patch::apply_config_patch;
use crate::smart_light::{
    HUE_PAIR_LINK_BUTTON_WINDOW, HUE_PAIR_POLL_INTERVAL, HttpSmartTransport, SmartLightWorker,
    SmartSendJob, SmartTransport, SmartWorkerCommand, SmartWorkerEvent, delete_hue_bridge_user,
    list_hue_lights, pair_hue_bridge, spawn_smart_light_worker,
};

const ANIMATION_FRAME_INTERVAL: Duration = Duration::from_millis(33); // ~30 Hz
const SCHEDULE_EVAL_INTERVAL: Duration = Duration::from_secs(10);
const MIN_MHC2_UPDATE_INTERVAL_MS: u64 = 250;
const MIN_MHC2_UPDATE_INTERVAL: Duration = Duration::from_millis(MIN_MHC2_UPDATE_INTERVAL_MS);
const HOTKEY_KELVIN_STEP: i32 = 200;
const HOTKEY_BRIGHTNESS_STEP: i16 = 5;
/// Bounded recent-operation entries retained for the diagnostics report (#48).
const OPERATION_LOG_CAPACITY: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mhc2Target {
    Bank(QuantizedMhc2Key),
    Custom(CustomMhc2Key),
}

impl Mhc2Target {
    fn filename(self) -> String {
        match self {
            Self::Bank(k) => k.filename(),
            Self::Custom(k) => k.filename(),
        }
    }
}

/// Builds the gamma/software-only preview target for one Monitor from a
/// synthetic schedule evaluation (#59). Scheduled brightness folds onto the
/// software path exactly like the schedule hardware toggle off (clamped
/// `0.10..=1.0`, matching `TargetDisplayState::from_kelvin`'s floor), and
/// `hw_brightness` is always `None` so no EEPROM-guarded write can fire.
/// RGB gain is *preserved* from the resolved (pre-preview) target: setting it
/// to neutral would trigger a real panel gain-to-neutral write in the RGB
/// block â€” the preview branch never touches that block, and keeping the
/// resolved gain keeps the transition target's gain field truthful too.
fn preview_target_from_eval(
    eval: &ScheduleEvaluation,
    preserved_rgb_gain: lumos_core::color_backend::RgbGainPercent,
) -> TargetDisplayState {
    let pct = eval.brightness.clamp(0.0, 100.0) as f32 / 100.0;
    let mut target = TargetDisplayState::from_kelvin(eval.kelvin, pct, None);
    target.rgb_gain = preserved_rgb_gain;
    target
}

/// Single grayscale apply point (#73): desaturates the resolved target
/// to its luminance-weighted grey when grayscale is enabled AND the
/// monitor routes through GDI. Used by BOTH the live reconcile branch
/// and the synthetic-time preview branch, so the grey picture (and the
/// transition/watchdog state derived from it) can never diverge between
/// them. Non-GDI routes (MHC2 / skipped HDR/ACM) keep the colour target
/// verbatim. The Excluded branch is exempt by design: it freezes the
/// snapshot verbatim with all writes suppressed (and the watchdog
/// skips Excluded monitors), so desaturating there would only corrupt
/// the frozen bookkeeping without ever reaching the panel.
fn apply_grayscale_if_enabled(
    target: TargetDisplayState,
    enabled: bool,
    on_gdi_route: bool,
) -> TargetDisplayState {
    if enabled && on_gdi_route {
        let mut greyed = target;
        greyed.rgb_multiplier = grayscale_rgb_multiplier(greyed.rgb_multiplier);
        greyed
    } else {
        target
    }
}

/// Queues a WCS restore for `mon` when an MHC2 profile is active and clears its
/// active/target bookkeeping. Single home for the queue+clear triple used at every
/// restore site (backend switch, pause/exit source, missing target, topology change).
fn restore_mhc2_runtime(runner: &HardwareRunner, mon: &mut MonitorRuntime) {
    if mon.mhc2_active {
        runner.queue_mhc2_restore(mon.info.clone());
        mon.mhc2_active = false;
        mon.last_mhc2_target = None;
    }
}

/// Assembles the read-only diagnostics probe report (#48, #86) from
/// backend queries and status snapshots only. Never issues hardware
/// writes: the only backend calls are
/// [`DisplayBackend::capabilities_string`] and
/// [`DisplayBackend::connection_type`]. `monitor_statuses` carries the
/// per-monitor ALS fields; `als` is the daemon-wide sensor block.
fn assemble_diagnostics_report(
    monitors: &[(MonitorInfo, ColorBackendKind)],
    monitor_statuses: &[MonitorStatus],
    als: &AlsStatus,
    backend: &dyn DisplayBackend,
    operation_log: &[String],
    config: &LumosConfig,
) -> DiagnosticsReport {
    DiagnosticsReport {
        monitors: monitors
            .iter()
            .enumerate()
            .map(|(i, (info, active_backend))| {
                let status = monitor_statuses.get(i);
                MonitorDiagnostics {
                    monitor_id: info.id.0.clone(),
                    // Rename precedence (#49): user display_name > live friendly
                    // name > saved label > Monitor ID.
                    friendly_name: config.monitors.get(&info.id.0).map_or_else(
                        || {
                            MonitorConfig::default()
                                .effective_display_name(&info.friendly_name, &info.id.0)
                        },
                        |c| c.effective_display_name(&info.friendly_name, &info.id.0),
                    ),
                    connection_type: backend.connection_type(info),
                    capabilities_string: backend.capabilities_string(info),
                    ddc_capabilities: info.ddc_capabilities.clone(),
                    active_backend: *active_backend,
                    als_active: status.is_some_and(|s| s.als_active),
                    als_mapped_percent: status.and_then(|s| s.als_mapped_percent),
                }
            })
            .collect(),
        operation_log: operation_log.to_vec(),
        als: Some(als.clone()),
    }
}

/// Stable operation-log label for an IPC command (no payloads recorded).
fn command_operation_label(command: &LumosCommand) -> &'static str {
    match command {
        LumosCommand::GetStatus => "get_status",
        LumosCommand::GetConfig => "get_config",
        LumosCommand::SetOverride(_) => "set_override",
        LumosCommand::SetPause(_) => "set_pause",
        LumosCommand::SetMonitorPause(_) => "set_monitor_pause",
        LumosCommand::ApplyProfile(_) => "apply_profile",
        LumosCommand::SetTimedProfile(_) => "set_timed_profile",
        LumosCommand::ReturnToAuto => "return_to_auto",
        LumosCommand::ResetOffset => "reset_offset",
        LumosCommand::UpdateConfig(_) => "update_config",
        LumosCommand::SetSchedulePreview(_) => "set_schedule_preview",
        LumosCommand::ClearSchedulePreview => "clear_schedule_preview",
        LumosCommand::SubscribeEvents => "subscribe_events",
        LumosCommand::Shutdown => "shutdown",
        LumosCommand::GetDiagnostics => "get_diagnostics",
        LumosCommand::Rescan => "rescan",
        LumosCommand::GetGenericVcp(_) => "get_generic_vcp",
        LumosCommand::SetGenericVcp(_) => "set_generic_vcp",
        LumosCommand::GetContrast(_) => "get_contrast",
        LumosCommand::SetContrast(_) => "set_contrast",
        LumosCommand::GetInputSource(_) => "get_input_source",
        LumosCommand::SetInputSource(_) => "set_input_source",
        LumosCommand::GetColorPreset(_) => "get_color_preset",
        LumosCommand::SetColorPreset(_) => "set_color_preset",
        LumosCommand::SyncSmartLights => "sync_smart_lights",
        LumosCommand::PairHueBridge(_) => "pair_hue_bridge",
        LumosCommand::ListHueLights(_) => "list_hue_lights",
        LumosCommand::RemoveHueBridge(_) => "remove_hue_bridge",
    }
}

#[derive(Debug, Clone)]
struct PendingMhc2Update {
    target: Mhc2Target,
    deadline: Instant,
}

#[derive(Debug, Clone)]
struct PendingHwCommit {
    percent: u8,
    deadline: Instant,
}

#[derive(Debug, Clone)]
struct PendingRgbGain {
    percent: RgbGainPercent,
    is_interactive: bool,
    /// Interactive writes debounce; scheduled writes have no deadline and
    /// retry on the next reconcile tick when the guard defers them.
    deadline: Option<Instant>,
}

/// Pending generic VCP write (#67), debounced like RGB gain: interactive
/// commits wait for the Rule 4 slider-debounce deadline before queueing.
#[derive(Debug, Clone)]
struct PendingGenericVcp {
    percent: u8,
    is_interactive: bool,
    deadline: Option<Instant>,
}

#[derive(Debug, Clone)]
struct PendingContrast {
    percent: u8,
    is_interactive: bool,
    /// Interactive writes debounce (commit-on-release slider pacing,
    /// floored at 250 ms); scheduled writes have no deadline and retry on
    /// the next reconcile tick when the guard defers them.
    deadline: Option<Instant>,
}

#[derive(Debug, Clone, Copy)]
enum InteractiveHwMode<'a> {
    None,
    /// `SetOverride` (either master or specific monitor) with `commit_hardware` true/false.
    Override {
        target_id: Option<&'a str>,
        has_hw_value: bool,
        commit_hardware: bool,
    },
    /// `ApplyProfile` or master hotkey brightness adjustment (always immediate commit).
    MasterCommit,
}

#[derive(Debug)]
struct MonitorRuntime {
    info: MonitorInfo,
    transition: DisplayTransitionState,
    resolved: ResolvedMonitorState,
    last_hw_brightness: Option<u8>,
    in_flight_hw: Option<(u64, u8)>,
    pending_hw_commit: Option<PendingHwCommit>,
    gdi_active: bool,
    last_mhc2_target: Option<Mhc2Target>,
    last_mhc2_applied_at: Option<Instant>,
    pending_mhc2: Option<PendingMhc2Update>,
    mhc2_active: bool,
    active_backend: ColorBackendKind,
    rgb_gain_capabilities: Option<RgbGainCapabilities>,
    ddc_capabilities: Option<DdcCapabilities>,
    rgb_gain_caps_in_flight: bool,
    last_applied_rgb_gain: Option<RgbGainPercent>,
    pending_rgb_gain: Option<PendingRgbGain>,
    in_flight_rgb_gain: Option<(u64, RgbGainPercent)>,
    /// Live contrast read taken at enumeration (#65), used to seed the
    /// first-edit slider value and status until a write lands.
    live_contrast_percent: Option<u8>,
    last_applied_contrast: Option<u8>,
    pending_contrast: Option<PendingContrast>,
    in_flight_contrast: Option<(u64, u8)>,
    in_flight_power_off: Option<u64>,
    /// Last-known discrete panel values (#66), refreshed only by
    /// successful one-shot reads/writes through Lumos.
    current_input_source: Option<u8>,
    current_color_preset: Option<u8>,
    pending_generic_vcp: BTreeMap<u8, PendingGenericVcp>,
    in_flight_generic_vcp: BTreeMap<u8, (u64, u8)>,
    last_applied_generic_vcp: BTreeMap<u8, u8>,
}

impl MonitorRuntime {
    fn new(
        info: MonitorInfo,
        resolved: ResolvedMonitorState,
        initial_hw: Option<u8>,
        initial_contrast: Option<u8>,
    ) -> Self {
        let mut transition = DisplayTransitionState::new(resolved.target);
        transition.set_target(resolved.target, chrono::Duration::zero());
        Self {
            info,
            transition,
            resolved,
            last_hw_brightness: initial_hw,
            in_flight_hw: None,
            pending_hw_commit: None,
            gdi_active: false,
            last_mhc2_target: None,
            last_mhc2_applied_at: None,
            pending_mhc2: None,
            mhc2_active: false,
            active_backend: ColorBackendKind::None,
            rgb_gain_capabilities: None,
            ddc_capabilities: None,
            rgb_gain_caps_in_flight: false,
            last_applied_rgb_gain: None,
            pending_rgb_gain: None,
            in_flight_rgb_gain: None,
            live_contrast_percent: initial_contrast,
            last_applied_contrast: None,
            pending_contrast: None,
            in_flight_contrast: None,
            in_flight_power_off: None,
            current_input_source: None,
            current_color_preset: None,
            pending_generic_vcp: BTreeMap::new(),
            in_flight_generic_vcp: BTreeMap::new(),
            last_applied_generic_vcp: BTreeMap::new(),
        }
    }
}

pub(crate) struct Coordinator {
    options: DaemonOptions,
    config: LumosConfig,
    state_machine: StateMachine,
    monitors: Vec<MonitorRuntime>,
    last_schedule_eval: ScheduleEvaluation,
    hw_runner: HardwareRunner,
    hw_outcome_rx: mpsc::UnboundedReceiver<HwWriteOutcome>,
    rgb_gain_outcome_rx: mpsc::UnboundedReceiver<RgbGainWorkerOutcome>,
    contrast_outcome_rx: mpsc::UnboundedReceiver<ContrastWorkerOutcome>,
    power_off_outcome_rx: mpsc::UnboundedReceiver<PowerOffOutcome>,
    discrete_outcome_rx: mpsc::UnboundedReceiver<DiscreteWorkerOutcome>,
    generic_vcp_outcome_rx: mpsc::UnboundedReceiver<GenericVcpOutcome>,
    monitor_power_off_signal: Arc<dyn Fn() + Send + Sync>,
    next_hw_seq: u64,
    win32_host: Option<Win32HostHandle>,
    win32_rx: mpsc::UnboundedReceiver<Win32Event>,
    rpc_rx: mpsc::Receiver<IncomingRpc>,
    events_tx: broadcast::Sender<DaemonEvent>,
    shutdown_watch_tx: watch::Sender<bool>,
    shutdown_notify: Arc<Notify>,
    last_broadcast_status: Option<DaemonStatus>,
    last_tray_state: Option<TrayStateUpdate>,
    last_hdr_profiles_installed: bool,
    hotkey_errors: BTreeMap<String, String>,
    last_anim_tick: Instant,
    operation_log: VecDeque<String>,
    /// Transient synthetic-time schedule preview (#59): while `Some`, every
    /// reconcile evaluates the schedule at this instant and applies
    /// gamma/software only. Never persisted; cleared by any mutating
    /// command/action so the next reconcile restores the live target.
    schedule_preview_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Smart-lighting send policy (#89): pure core state owned by the
    /// coordinator; the worker only transports `WouldSend` jobs.
    smart_policy: SmartLightingPolicy,
    /// Daemon-owned smart-lighting worker (#89): `Some` only while
    /// `[smart_lighting] enabled` — structurally absent (zero sockets,
    /// zero polls) when disabled.
    smart_light_worker: Option<SmartLightWorker>,
    /// Worker event stream (dead channel while disabled).
    smart_worker_events: mpsc::UnboundedReceiver<SmartWorkerEvent>,
    /// Latest per-target status reported by the worker (secret-free).
    smart_target_status: Vec<lumos_core::ipc::SmartTargetStatus>,
    /// `sync_smart_lights` RPC sets this; the next policy tick treats
    /// every enabled target as sync-now.
    smart_pending_sync: bool,
    /// Targets with a send currently in the worker: the policy must not
    /// re-decide them until `SendOutcome` lands (prevents duplicate
    /// sends while a request is in flight).
    smart_in_flight: std::collections::BTreeSet<String>,
    exiting: bool,
    pending_endsession_ack: Option<std::sync::mpsc::SyncSender<()>>,
    /// #86: set once the ALS watch channel reports a real sensor
    /// reading; drives `sensor_available`/`sensor_source` in status.
    als_sensor_seen: bool,
    /// #86: producer sequence of the last sample fed into the state
    /// machine. The watch channel retains its newest value, so
    /// `borrow_and_update` returns it on EVERY reconcile — freshness is
    /// keyed on the producer sequence instead: each genuinely new sample
    /// (even at identical lux in a steady room) re-stamps `sampled_at`,
    /// while a silent producer stops advancing the sequence and the
    /// fact goes stale after `als.stale_secs`.
    last_als_seq: Option<u64>,
}

/// Resolves the production smart-lighting transport (#89): the injected
/// factory in tests, otherwise the reqwest HTTP transport. A builder
/// failure degrades to "no transport" with a structured warning — the
/// caller then leaves the worker absent (failure isolation, matching
/// how optional subsystems degrade) instead of ever falling back to a
/// redirect-following client.
fn production_smart_transport(
    factory: &Option<Arc<dyn Fn() -> Arc<dyn SmartTransport> + Send + Sync>>,
) -> Option<Arc<dyn SmartTransport>> {
    if let Some(f) = factory {
        return Some(f());
    }
    match HttpSmartTransport::new() {
        Ok(t) => Some(Arc::new(t)),
        Err(err) => {
            warn!(error = %err, "smart-lighting HTTP transport unavailable; worker disabled");
            None
        }
    }
}

/// Dead event receiver for the structurally-absent worker state: the
/// sender is dropped at creation so `try_recv` always yields closed.
fn dead_smart_events() -> mpsc::UnboundedReceiver<SmartWorkerEvent> {
    let (tx, rx) = mpsc::unbounded_channel::<SmartWorkerEvent>();
    drop(tx);
    rx
}

impl Coordinator {
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn initialize(
        options: DaemonOptions,
        config: LumosConfig,
        backend: Arc<dyn DisplayBackend>,
        win32_host: Option<Win32HostHandle>,
        win32_rx: mpsc::UnboundedReceiver<Win32Event>,
        rpc_rx: mpsc::Receiver<IncomingRpc>,
        events_tx: broadcast::Sender<DaemonEvent>,
        shutdown_watch_tx: watch::Sender<bool>,
        shutdown_notify: Arc<Notify>,
    ) -> Self {
        let (hw_outcome_tx, hw_outcome_rx) = mpsc::unbounded_channel();
        let (rgb_gain_outcome_tx, rgb_gain_outcome_rx) = mpsc::unbounded_channel();
        let (contrast_outcome_tx, contrast_outcome_rx) = mpsc::unbounded_channel();
        let (power_off_outcome_tx, power_off_outcome_rx) = mpsc::unbounded_channel();
        let (discrete_outcome_tx, discrete_outcome_rx) = mpsc::unbounded_channel();
        let (generic_vcp_outcome_tx, generic_vcp_outcome_rx) = mpsc::unbounded_channel();
        // Smart-lighting worker (#89): spawned only while enabled — the
        // structurally-absent disabled state means zero sockets/polls
        // AND the transport factory is never invoked.
        let (smart_light_worker, smart_worker_events) = if config.smart_lighting.enabled {
            match production_smart_transport(&options.smart_light_transport_fn) {
                Some(transport) => {
                    let now_fn = Arc::clone(&options.smart_light_now_fn);
                    let (worker, events) =
                        spawn_smart_light_worker(config.smart_lighting.clone(), transport, now_fn);
                    (Some(worker), events)
                }
                None => (None, dead_smart_events()),
            }
        } else {
            (None, dead_smart_events())
        };
        let hw_runner = HardwareRunner::spawn(
            backend,
            hw_outcome_tx,
            rgb_gain_outcome_tx,
            contrast_outcome_tx,
            power_off_outcome_tx,
            discrete_outcome_tx,
            generic_vcp_outcome_tx,
        );
        // Brightness VCP remap (#67): push overrides before the initial
        // enumeration so first brightness reads already use the remap.
        Self::push_brightness_vcp_overrides(hw_runner.backend(), &config);
        let monitor_power_off_signal = options
            .monitor_power_off_signal
            .clone()
            .unwrap_or_else(|| Arc::new(lumos_win32::send_monitor_power_off_broadcast));

        let now = (options.now_fn)();
        let utc_offset = (options.utc_offset_fn)();
        let mut state_machine = StateMachine::new();
        let initial_schedule_eval = evaluate_schedule(&config.schedule, now, utc_offset);

        let (mon_infos, initial_hw) = match hw_runner.enumerate_with_initial_brightness().await {
            Ok(pair) => pair,
            Err(err) => {
                warn!(error = %err, "Initial monitor enumeration failed; starting with empty monitor list");
                (Vec::new(), BTreeMap::new())
            }
        };

        // Live contrast reads seed first-edit defaults (#65); failures
        // simply leave the seed at the 50 fallback in the UI/CLI layers.
        // Proactive reads are gated on !block_ddcci.
        let blocked_contrast: std::collections::BTreeSet<MonitorId> = mon_infos
            .iter()
            .filter(|info| config.monitor_block_ddcci(&info.id.0))
            .map(|info| info.id.clone())
            .collect();
        let initial_contrast = hw_runner
            .read_initial_contrast_for(mon_infos.clone(), &blocked_contrast)
            .await;

        let mut monitors = Vec::with_capacity(mon_infos.len());
        for info in mon_infos {
            let (_, resolved) = state_machine.resolve_monitor(&info.id.0, &config, now, utc_offset);
            let hw = initial_hw.get(&info.id).copied();
            let contrast = initial_contrast.get(&info.id).copied();
            monitors.push(MonitorRuntime::new(info, resolved, hw, contrast));
        }

        let mut coord = Self {
            options,
            config,
            state_machine,
            monitors,
            last_schedule_eval: initial_schedule_eval,
            hw_runner,
            hw_outcome_rx,
            rgb_gain_outcome_rx,
            contrast_outcome_rx,
            power_off_outcome_rx,
            discrete_outcome_rx,
            generic_vcp_outcome_rx,
            monitor_power_off_signal,
            next_hw_seq: 1,
            win32_host,
            win32_rx,
            rpc_rx,
            events_tx,
            shutdown_watch_tx,
            shutdown_notify,
            last_broadcast_status: None,
            last_tray_state: None,
            last_hdr_profiles_installed: false,
            hotkey_errors: BTreeMap::new(),
            last_anim_tick: Instant::now(),
            operation_log: VecDeque::new(),
            schedule_preview_at: None,
            smart_policy: SmartLightingPolicy::new(),
            smart_light_worker,
            smart_worker_events,
            smart_target_status: Vec::new(),
            smart_pending_sync: false,
            smart_in_flight: std::collections::BTreeSet::new(),
            exiting: false,
            pending_endsession_ack: None,
            als_sensor_seen: false,
            last_als_seq: None,
        };

        coord.reconcile_monitors(true, true);
        coord.sync_tray_and_events();
        while let Ok(ev) = coord.win32_rx.try_recv() {
            coord.handle_win32_event(ev).await;
        }
        coord
    }

    pub(crate) async fn run(mut self) {
        let mut anim_interval = tokio::time::interval(ANIMATION_FRAME_INTERVAL);
        anim_interval.set_missed_tick_behavior(MissedTickBehavior::Skip);

        let mut schedule_interval = tokio::time::interval(SCHEDULE_EVAL_INTERVAL);
        schedule_interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
        // First tick fires immediately; skip duplicate right after init.
        schedule_interval.tick().await;

        let mut watchdog_interval =
            make_watchdog_interval(self.config.general.gamma_watchdog_interval_secs);

        while !self.exiting {
            let any_animating = self.monitors.iter().any(|m| m.transition.is_animating());
            let next_hw_deadline = self.next_hw_debounce_deadline();
            let next_mhc2_deadline = self.next_mhc2_deadline();
            let next_dim_pause_deadline = self.next_dim_pause_deadline();
            let watchdog_enabled = self.config.general.gamma_watchdog_interval_secs > 0;

            tokio::select! {
                _ = anim_interval.tick(), if any_animating => {
                    self.on_animation_tick();
                }
                _ = sleep_until_opt(next_hw_deadline), if next_hw_deadline.is_some() => {
                    self.flush_mature_hw_debounces();
                }
                _ = sleep_until_opt(next_mhc2_deadline), if next_mhc2_deadline.is_some() => {
                    self.flush_mature_mhc2_updates();
                }
                _ = sleep_until_opt(next_dim_pause_deadline), if next_dim_pause_deadline.is_some() => {
                    self.reconcile_monitors(false, false);
                }
                _ = schedule_interval.tick() => {
                    self.reconcile_monitors(false, false);
                    self.sync_tray_and_events();
                }
                _ = watchdog_interval.tick(), if watchdog_enabled => {
                    self.run_watchdog_pass().await;
                }
                Some(outcome) = self.hw_outcome_rx.recv() => {
                    self.handle_hw_write_outcome(outcome);
                }
                Some(outcome) = self.rgb_gain_outcome_rx.recv() => {
                    self.handle_rgb_gain_outcome(outcome);
                }
                Some(outcome) = self.contrast_outcome_rx.recv() => {
                    self.handle_contrast_outcome(outcome);
                }
                Some(outcome) = self.power_off_outcome_rx.recv() => {
                    self.handle_power_off_outcome(outcome);
                }
                Some(outcome) = self.discrete_outcome_rx.recv() => {
                    self.handle_discrete_outcome(outcome);
                }
                Some(outcome) = self.generic_vcp_outcome_rx.recv() => {
                    self.handle_generic_vcp_outcome(outcome);
                }
                Some(ev) = self.win32_rx.recv() => {
                    self.handle_win32_event(ev).await;
                }
                Some(rpc) = self.rpc_rx.recv() => {
                    let prev_wd = self.config.general.gamma_watchdog_interval_secs;
                    self.handle_rpc(rpc).await;
                    let next_wd = self.config.general.gamma_watchdog_interval_secs;
                    if prev_wd != next_wd {
                        watchdog_interval = make_watchdog_interval(next_wd);
                    }
                }
                _ = self.shutdown_notify.notified() => {
                    info!("Shutdown signal received; restoring neutral display state");
                    self.begin_shutdown();
                }
            }
        }

        self.teardown().await;
    }

    /// Central preview exit (#59): clears the synthetic-time preview and
    /// immediately reconciles so the live target is restored in the same
    /// handling â€” a cleared preview never strands its preview colour
    /// while the flag already reads inactive. Every mutating
    /// RPC/tray/hotkey/foreground path goes through here (followed by its
    /// own mutation reconcile where applicable); non-mutating paths
    /// (OpenUi/OpenDashboard/ToggleWindow, reads, topology refreshes)
    /// leave the preview untouched. No-op when no preview is active.
    /// Shutdown is exempt: `begin_shutdown` clears directly because
    /// teardown supersedes any restore reconcile.
    fn clear_schedule_preview(&mut self) {
        if self.schedule_preview_at.take().is_some() {
            self.reconcile_monitors(false, false);
        }
    }

    fn begin_shutdown(&mut self) {
        self.schedule_preview_at = None;
        self.exiting = true;
        self.state_machine.request_exit();
        for mon in &mut self.monitors {
            mon.pending_hw_commit = None;
            mon.pending_mhc2 = None;
            mon.pending_rgb_gain = None;
            mon.pending_generic_vcp.clear();
            mon.pending_contrast = None;
        }
    }

    fn restore_mhc2_at(&mut self, idx: usize) {
        restore_mhc2_runtime(&self.hw_runner, &mut self.monitors[idx]);
    }

    async fn teardown(mut self) {
        let _ = self.shutdown_watch_tx.send(true);
        // Smart-lighting worker (#89): shutdown/disable sends nothing —
        // lights are left exactly as they are.
        if let Some(worker) = self.smart_light_worker.take() {
            worker.shutdown();
        }
        // Yield once so any just-enqueued `shutdown` RPC response flushes on its pipe task
        // before dropping the broadcast channel / runtime.
        tokio::task::yield_now().await;

        if !self.config.general.restore_gamma_on_exit {
            for mon in &self.monitors {
                if mon.mhc2_active {
                    self.hw_runner.queue_mhc2_restore(mon.info.clone());
                }
            }
        }

        self.hw_runner
            .shutdown_and_restore(self.config.general.restore_gamma_on_exit)
            .await;

        if let Some(ack) = self.pending_endsession_ack.take() {
            let _ = ack.send(());
        }

        // Drain any concurrent `WM_ENDSESSION` ack waiting in `win32_rx` before joining
        // the Win32 pump thread so `event_wnd_proc` never stalls for `ENDSESSION_ACK_TIMEOUT`.
        self.win32_rx.close();
        while let Ok(ev) = self.win32_rx.try_recv() {
            if let Win32Event::EndSessionRequested(Some(ack)) = ev {
                let _ = ack.send(());
            }
        }

        if let Some(mut host) = self.win32_host.take() {
            host.shutdown_and_join();
        }
    }

    fn next_hw_debounce_deadline(&self) -> Option<Instant> {
        let hw = self
            .monitors
            .iter()
            .filter_map(|m| m.pending_hw_commit.as_ref().map(|p| p.deadline))
            .min();
        let gain = self
            .monitors
            .iter()
            .filter_map(|m| m.pending_rgb_gain.as_ref().and_then(|p| p.deadline))
            .min();
        let generic = self
            .monitors
            .iter()
            .flat_map(|m| m.pending_generic_vcp.values())
            .filter_map(|p| p.deadline)
            .min();
        let contrast = self
            .monitors
            .iter()
            .filter_map(|m| m.pending_contrast.as_ref().and_then(|p| p.deadline))
            .min();
        hw.into_iter()
            .chain(gain)
            .chain(generic)
            .chain(contrast)
            .min()
    }

    /// Injected wall clock (DaemonOptions::now_fn; production
    /// `lumos_display::guard::utc_now`). Every schedule/pause/status
    /// evaluation reads through here so tests pin a fixed instant
    /// instead of depending on the runner's real time of day.
    fn now(&self) -> chrono::DateTime<chrono::Utc> {
        (self.options.now_fn)()
    }

    /// Dim-on-pause release wakeup (#74): the wall-clock release instant
    /// from core resolution converted to a Tokio deadline, so the dip
    /// releases through a reconcile instead of waiting for the next
    /// 10 s schedule tick (the animation ticker stops once the dip
    /// transition completes).
    fn next_dim_pause_deadline(&self) -> Option<Instant> {
        let now = self.now();
        let release = self
            .state_machine
            .dim_on_pause_release_at(&self.config, now)?;
        let remaining = release.signed_duration_since(now).to_std().ok()?;
        Some(Instant::now() + remaining)
    }

    fn next_mhc2_deadline(&self) -> Option<Instant> {
        self.monitors
            .iter()
            .filter_map(|m| m.pending_mhc2.as_ref().map(|p| p.deadline))
            .min()
    }

    fn flush_mature_mhc2_updates(&mut self) {
        let now_inst = Instant::now();
        for mon in &mut self.monitors {
            let Some(pending) = &mon.pending_mhc2 else {
                continue;
            };
            if now_inst < pending.deadline {
                continue;
            }
            let target = pending.target;
            mon.pending_mhc2 = None;

            let backend_override = self
                .config
                .monitors
                .get(&mon.info.id.0)
                .map_or(BackendOverride::Auto, |c| c.backend_override);
            if select_backend(&mon.info, backend_override, true, false) != ColorBackendKind::Mhc2
                || is_neutral_pause_or_exit(&mon.resolved.source)
                || mon.resolved.source == OverrideSource::MonitorDisabled
                || mon.resolved.source == OverrideSource::SkipAutoApply
                || mon.resolved.source == OverrideSource::Excluded
            {
                continue;
            }
            if mon.mhc2_active && mon.last_mhc2_target == Some(target) {
                continue;
            }

            self.hw_runner
                .queue_mhc2_apply(mon.info.clone(), target.filename());
            mon.last_mhc2_target = Some(target);
            mon.last_mhc2_applied_at = Some(now_inst);
            mon.mhc2_active = true;
            mon.active_backend = ColorBackendKind::Mhc2;
        }
    }

    fn on_animation_tick(&mut self) {
        let now_inst = Instant::now();
        let dt_std = now_inst.saturating_duration_since(self.last_anim_tick);
        self.last_anim_tick = now_inst;
        let dt = chrono::Duration::from_std(dt_std)
            .unwrap_or_else(|_| chrono::Duration::milliseconds(33));

        let mut any_still_animating = false;
        for mon in &mut self.monitors {
            if !mon.transition.is_animating() {
                continue;
            }
            let still_running = mon.transition.step(dt);
            any_still_animating |= still_running;

            let backend_override = self
                .config
                .monitors
                .get(&mon.info.id.0)
                .map_or(BackendOverride::Auto, |c| c.backend_override);
            if select_backend(&mon.info, backend_override, false, false) == ColorBackendKind::Gdi
                && mon.resolved.source != OverrideSource::MonitorDisabled
                && mon.resolved.source != OverrideSource::SkipAutoApply
                && mon.resolved.source != OverrideSource::Excluded
            {
                let cur = mon.transition.current();
                self.hw_runner.queue_color(
                    mon.info.clone(),
                    DisplayCommand {
                        rgb_multiplier: cur.rgb_multiplier,
                        software_brightness: cur.sw_brightness,
                        hardware_brightness: None,
                    },
                );
                mon.gdi_active = true;
            }
        }

        if !any_still_animating {
            self.sync_tray_and_events();
        }
    }

    /// True when `info` has any hardware-brightness route: DDC/CI luminance,
    /// WMI backlight, or the HDR SDR-white route (`DisplayBackend::sdr_white_capable`
    /// is a cheap cached probe safe for this loop). Block-DDC is applied by
    /// callers on top of this (#64, #49 semantics).
    fn hw_route_capable(&self, info: &MonitorInfo) -> bool {
        info.supports_ddcci
            || info.supports_wmi_brightness
            || self.hw_runner.backend().sdr_white_capable(info)
    }

    fn alloc_hw_seq(&mut self) -> u64 {
        let seq = self.next_hw_seq;
        self.next_hw_seq = self.next_hw_seq.saturating_add(1);
        seq
    }

    /// Final output-stage mapping (#68): Calibration Offsets have already
    /// been applied by core resolution; the per-monitor range/curve map
    /// converts the input-space percent to the backend percent. Runs only
    /// on hardware queue paths (never for block-DDC software folds).
    fn mapped_hw_percent(&self, monitor_id: &str, percent: u8) -> u8 {
        self.config
            .monitors
            .get(monitor_id)
            .map_or(percent, |c| c.hw_output_mapping().map_percent(percent))
    }

    fn flush_mature_hw_debounces(&mut self) {
        let now_inst = Instant::now();
        let now_utc = self.now();
        let ddcci_cfg = self.config.ddcci.clone();

        for idx in 0..self.monitors.len() {
            let Some(pending) = &self.monitors[idx].pending_hw_commit else {
                continue;
            };
            if now_inst < pending.deadline {
                continue;
            }
            let pct = self.mapped_hw_percent(&self.monitors[idx].info.id.0, pending.percent);
            self.monitors[idx].pending_hw_commit = None;

            let interactive_allowed = matches!(
                self.monitors[idx].resolved.source,
                OverrideSource::ManualInteractive
                    | OverrideSource::MonitorIndependent
                    | OverrideSource::ManualProfile { .. }
                    | OverrideSource::TimedProfile { .. }
            );
            // Block-DDC (#49): a commit debounced before the block was enabled is dropped.
            let block_ddcci = self
                .config
                .monitor_block_ddcci(&self.monitors[idx].info.id.0);
            let hw_ok = self.hw_route_capable(&self.monitors[idx].info);
            if interactive_allowed && !block_ddcci && hw_ok {
                let seq = self.alloc_hw_seq();
                let mon = &mut self.monitors[idx];
                mon.in_flight_hw = Some((seq, pct));
                self.hw_runner.queue_hardware_brightness(
                    seq,
                    mon.info.clone(),
                    pct,
                    now_utc,
                    true,
                    ddcci_cfg.clone(),
                );
            }
        }
        self.flush_mature_rgb_gains();
        self.flush_mature_contrasts();
        self.flush_mature_generics();
    }

    /// Pushes sanitized per-monitor brightness VCP overrides (#67) into the
    /// backend. Cheap map update only (no hardware access).
    fn push_brightness_vcp_overrides(backend: &Arc<dyn DisplayBackend>, config: &LumosConfig) {
        let overrides: BTreeMap<MonitorId, Option<u8>> = config
            .monitors
            .iter()
            .map(|(id, mon)| {
                (
                    MonitorId(id.clone()),
                    lumos_core::config_intent::sanitize_brightness_vcp(mon.brightness_vcp)
                        .map(|code| code as u8),
                )
            })
            .collect();
        backend.set_brightness_vcp_overrides(&overrides);
    }

    fn flush_mature_generics(&mut self) {
        let mut matured: Vec<(usize, u8)> = Vec::new();
        for (idx, mon) in self.monitors.iter().enumerate() {
            for (code, pending) in &mon.pending_generic_vcp {
                if pending.deadline.is_some_and(|d| Instant::now() >= d) {
                    matured.push((idx, *code));
                }
            }
        }
        for (idx, code) in matured {
            self.try_queue_pending_generic(idx, code);
        }
    }

    /// Queues a matured pending generic VCP write (#67) after re-checking
    /// support, block-DDC, and capability eligibility at queue time.
    fn try_queue_pending_generic(&mut self, idx: usize, code: u8) {
        let Some(pending) = self.monitors[idx].pending_generic_vcp.remove(&code) else {
            return;
        };
        if pending.deadline.is_some_and(|d| Instant::now() < d) {
            self.monitors[idx].pending_generic_vcp.insert(code, pending);
            return;
        }
        if self.monitors[idx].in_flight_generic_vcp.contains_key(&code) {
            self.monitors[idx].pending_generic_vcp.insert(code, pending);
            return;
        }
        if !self.monitors[idx].info.supports_ddcci {
            return;
        }
        // Block-DDC (#49/#67): a generic queued before the block drops silently.
        if self
            .config
            .monitor_block_ddcci(&self.monitors[idx].info.id.0)
        {
            return;
        }
        // Opt-in re-check (#67): a pending queued while the code was
        // listed drops silently if the feature was removed before maturity.
        if !Self::generic_feature_listed(&self.config, &self.monitors[idx].info.id.0.clone(), code)
        {
            return;
        }
        let eligible = self.monitors[idx]
            .ddc_capabilities
            .as_ref()
            .is_some_and(|caps| {
                matches!(
                    lumos_core::color_backend::generic_vcp_eligibility(code, caps),
                    lumos_core::color_backend::GenericVcpEligibility::Eligible { .. }
                )
            });
        if !eligible {
            // Caps not probed yet (or since invalidated): re-probe, keep pending.
            if self.monitors[idx].ddc_capabilities.is_none()
                && !self.monitors[idx].rgb_gain_caps_in_flight
            {
                self.monitors[idx].rgb_gain_caps_in_flight = true;
                self.hw_runner
                    .queue_rgb_gain_capabilities_query(self.monitors[idx].info.clone());
            }
            self.monitors[idx].pending_generic_vcp.insert(code, pending);
            return;
        }
        let seq = self.alloc_hw_seq();
        let mon = &mut self.monitors[idx];
        mon.in_flight_generic_vcp
            .insert(code, (seq, pending.percent));
        self.hw_runner.queue_generic_vcp(
            seq,
            mon.info.clone(),
            code,
            pending.percent,
            self.now(),
            pending.is_interactive,
            self.config.ddcci.clone(),
        );
    }

    /// Queues a matured pending contrast write for monitor `idx` (#65):
    /// deadline/in-flight/support/block gates mirror the RGB-gain path.
    fn try_queue_pending_contrast(&mut self, idx: usize) {
        let Some(pending) = self.monitors[idx].pending_contrast.take() else {
            return;
        };
        if pending.deadline.is_some_and(|d| Instant::now() < d) {
            self.monitors[idx].pending_contrast = Some(pending);
            return;
        }
        if self.monitors[idx].in_flight_contrast.is_some() {
            self.monitors[idx].pending_contrast = Some(pending);
            return;
        }
        if !self.monitors[idx].info.supports_ddcci {
            return;
        }
        // Block-DDC (#49/#65): a contrast queued before the block was enabled is dropped.
        if self
            .config
            .monitor_block_ddcci(&self.monitors[idx].info.id.0)
        {
            return;
        }
        let seq = self.alloc_hw_seq();
        let mon = &mut self.monitors[idx];
        mon.in_flight_contrast = Some((seq, pending.percent));
        self.hw_runner.queue_contrast(
            seq,
            mon.info.clone(),
            pending.percent,
            self.now(),
            pending.is_interactive,
            self.config.ddcci.clone(),
        );
    }

    fn flush_mature_contrasts(&mut self) {
        let indices: Vec<usize> = (0..self.monitors.len())
            .filter(|&idx| {
                self.monitors[idx]
                    .pending_contrast
                    .as_ref()
                    .and_then(|p| p.deadline)
                    .is_some_and(|d| Instant::now() >= d)
            })
            .collect();
        for idx in indices {
            self.try_queue_pending_contrast(idx);
        }
    }

    fn flush_mature_rgb_gains(&mut self) {
        let indices: Vec<usize> = (0..self.monitors.len())
            .filter(|&idx| {
                self.monitors[idx]
                    .pending_rgb_gain
                    .as_ref()
                    .and_then(|p| p.deadline)
                    .is_some_and(|d| Instant::now() >= d)
            })
            .collect();
        for idx in indices {
            self.try_queue_pending_rgb_gain(idx);
        }
    }

    /// Queues a matured pending Hardware RGB Gain write for monitor `idx`.
    fn try_queue_pending_rgb_gain(&mut self, idx: usize) {
        let Some(pending) = self.monitors[idx].pending_rgb_gain.take() else {
            return;
        };
        if pending.deadline.is_some_and(|d| Instant::now() < d) {
            self.monitors[idx].pending_rgb_gain = Some(pending);
            return;
        }
        if self.monitors[idx].in_flight_rgb_gain.is_some() {
            self.monitors[idx].pending_rgb_gain = Some(pending);
            return;
        }
        if !self.monitors[idx].info.supports_ddcci {
            return;
        }
        // Block-DDC (#49): a gain queued before the block was enabled is dropped.
        if self
            .config
            .monitor_block_ddcci(&self.monitors[idx].info.id.0)
        {
            return;
        }
        let seq = self.alloc_hw_seq();
        let mon = &mut self.monitors[idx];
        mon.in_flight_rgb_gain = Some((seq, pending.percent));
        self.hw_runner.queue_rgb_gain(
            seq,
            mon.info.clone(),
            pending.percent,
            self.now(),
            pending.is_interactive,
            self.config.ddcci.clone(),
        );
    }

    /// Refreshes the injected presence facts (#77) from the host queries
    /// on the existing reconcile cadence (the 10 s schedule tick plus
    /// every event-driven reconcile). The win32 syscalls run only when
    /// the matching feature is enabled — no idle-CPU cost otherwise —
    /// and a failed last-input query stays `None` (never dims). Media
    /// playback is not probed in v1 (fullscreen-only blockers; see
    /// `lumos_win32::presence`), so that fact stays `false` in production.
    fn refresh_presence_facts(&mut self) {
        let idle_enabled = self.config.automation.idle_dim_enabled;
        let idle_duration = if idle_enabled {
            (self.options.last_input_fn)().and_then(|d| chrono::Duration::from_std(d).ok())
        } else {
            None
        };
        self.state_machine.presence = PresenceFacts {
            idle_duration,
            media_playing: idle_enabled && (self.options.media_playing_fn)(),
            remote_session: self.config.general.disable_in_rdp
                && (self.options.remote_session_fn)(),
        };
    }

    /// #86: pulls the newest raw-lux sample from the Win32 light-sensor
    /// producer channel and feeds the core ALS fact. `None` (sensorless
    /// machine, producer disabled, or no reading yet) clears the fact so
    /// resolution falls back to Scheduled — the sensorless path is
    /// byte-identical to pre-#86 behaviour. Smoothing, staleness, and
    /// lux→percent mapping all stay in `lumos-core`; this is the only
    /// place the watch channel is consumed.
    fn refresh_als_fact(&mut self) {
        let mut rx = self.options.als_lux_rx.clone();
        match *rx.borrow_and_update() {
            Some(sample) => {
                self.als_sensor_seen = true;
                // Freshness keys on the producer sequence, stamped at
                // receive time through the injected clock seam: repeated
                // identical-lux samples in a steady room re-stamp
                // `sampled_at`, while a truly silent producer leaves the
                // fact to expire after `stale_secs`.
                if self.last_als_seq != Some(sample.seq) {
                    self.last_als_seq = Some(sample.seq);
                    self.state_machine.set_als_reading(
                        sample.lux,
                        self.now(),
                        self.config.als.smoothing_secs,
                    );
                }
            }
            None => {
                self.last_als_seq = None;
                self.state_machine.clear_als_fact();
            }
        }
    }

    /// Builds the daemon-wide ALS status block (#86) from the state
    /// machine's current fact plus the producer-availability flag.
    fn build_als_status(&self) -> AlsStatus {
        let fact = self.state_machine.als_fact();
        AlsStatus {
            mode: self.config.als.mode,
            sensor_available: self.als_sensor_seen,
            sensor_source: self
                .als_sensor_seen
                .then(|| lumos_win32::light_sensor::ALS_SENSOR_SOURCE.to_string()),
            raw_lux: fact.map(|f| f.raw_lux),
            smoothed_lux: fact.map(|f| f.smoothed_lux),
            sample_age_secs: fact.map_or(0, |f| {
                let age = self.now() - f.sampled_at;
                u64::try_from(age.num_seconds().max(0)).unwrap_or(0)
            }),
        }
    }

    /// Per-monitor ALS mapped percent for status (#86): the
    /// backend-space percent while the AmbientLight tier is driving the
    /// Monitor, else the `display`-mode preview percent for opted-in
    /// Monitors while the fact is fresh. `None` when no mapping applies.
    fn als_mapped_percent_for(&self, m: &MonitorRuntime) -> Option<f64> {
        // `m.resolved` is the pre-substitution snapshot, so
        // `hw_brightness` still carries the ALS-mapped percent even when
        // the no-hardware-route substitution folded it onto the software
        // path for this tick — the reported percent stays truthful.
        if m.resolved.source == OverrideSource::AmbientLight
            && let Some(hw) = m.resolved.target.hw_brightness
        {
            return Some(f64::from(self.mapped_hw_percent(&m.info.id.0, hw)));
        }
        // Substituted panels: `hw_brightness` was cleared above, so
        // recover the ALS percent from the software brightness the fold
        // wrote (`sw = pct/100`, floored at 10%).
        if m.resolved.source == OverrideSource::AmbientLight
            && m.resolved.target.hw_brightness.is_none()
            && !self.config.monitor_block_ddcci(&m.info.id.0)
            && !self.hw_route_capable(&m.info)
        {
            let sw = f64::from(m.resolved.target.sw_brightness);
            return Some((sw * 100.0).round().clamp(10.0, 100.0));
        }
        // The preview fallback only applies in `display` mode: in `auto`
        // a non-AmbientLight source means the tier lost (higher tier or
        // stale fact), so reporting a mapped percent would be a lie.
        if self.config.als.mode != AlsMode::Display {
            return None;
        }
        self.state_machine
            .als_preview(&self.config, self.now())
            .and_then(|p| p.mapped_percents.get(&m.info.id.0).copied())
    }

    fn reconcile_monitors(&mut self, force_reapply_color: bool, allow_scheduled_hw: bool) {
        self.reconcile_monitors_inner(
            force_reapply_color,
            allow_scheduled_hw,
            InteractiveHwMode::None,
            false,
            false,
        );
    }

    fn reconcile_monitors_inner(
        &mut self,
        force_reapply_color: bool,
        allow_scheduled_hw: bool,
        interactive: InteractiveHwMode<'_>,
        gain_interactive: bool,
        contrast_interactive: bool,
    ) {
        let now = self.now();
        let now_inst = Instant::now();
        let utc_offset = (self.options.utc_offset_fn)();
        // Always expire timed pauses/overrides even if `self.monitors` is temporarily empty.
        self.state_machine.expire_timers(now);
        self.refresh_presence_facts();
        self.refresh_als_fact();
        self.last_schedule_eval = evaluate_schedule(&self.config.schedule, now, utc_offset);
        // Smart-lighting (#89): drain worker events, tick the pure send
        // policy against the resolved Master target, and hand WouldSend
        // decisions to the worker. All of this is off the reconcile
        // critical path — network I/O lives in the worker task.
        self.drain_smart_worker_events();
        self.tick_smart_lighting(now, utc_offset);

        let debounce_ms = self
            .config
            .ddcci
            .slider_debounce_ms
            .max(EEPROM_SLIDER_DEBOUNCE_MS_FLOOR);
        let debounce_deadline = now_inst + Duration::from_millis(debounce_ms);
        let ddcci_cfg = self.config.ddcci.clone();
        let hdr_installed = self.hw_runner.backend().are_hdr_profiles_installed();
        self.last_hdr_profiles_installed = hdr_installed;
        let mut any_started_anim = false;

        for idx in 0..self.monitors.len() {
            let (sched_eval, mut resolved) = self.state_machine.resolve_monitor(
                &self.monitors[idx].info.id.0,
                &self.config,
                now,
                utc_offset,
            );
            self.last_schedule_eval = sched_eval;

            let backend_override = self
                .config
                .monitors
                .get(&self.monitors[idx].info.id.0)
                .map_or(BackendOverride::Auto, |c| c.backend_override);

            let prev_target = self.monitors[idx].transition.target();
            let target_changed = !prev_target.approx_eq(&resolved.target, 0.0005);
            let prev_source = self.monitors[idx].resolved.source.clone();
            self.monitors[idx].resolved = resolved.clone();

            // Skip-auto-apply (#49): no automatic target (schedule/profile/
            // App Rule/startup) may touch this Monitor. Freeze the transition
            // at its current output and drop pending automatic work; explicit
            // manual sets resolve through ManualInteractive/MonitorIndependent
            // in the core and never reach this branch.
            if resolved.source == OverrideSource::SkipAutoApply {
                let cur = self.monitors[idx].transition.current();
                self.monitors[idx]
                    .transition
                    .set_target(cur, chrono::Duration::zero());
                self.monitors[idx].pending_hw_commit = None;
                self.monitors[idx].pending_mhc2 = None;
                self.monitors[idx].pending_rgb_gain = None;
                // Scheduled contrast pendings drop with the automatic
                // targets; an interactive (manual slider / SetContrast)
                // pending survives and flushes on its debounce deadline.
                if self.monitors[idx]
                    .pending_contrast
                    .as_ref()
                    .is_some_and(|p| !p.is_interactive)
                {
                    self.monitors[idx].pending_contrast = None;
                }
                // Manual contrast commits still apply on a skipped
                // monitor (UpdateConfig patch touching contrast);
                // startup/scheduled enforcement above does not.
                if contrast_interactive
                    && !self
                        .config
                        .monitor_block_ddcci(&self.monitors[idx].info.id.0)
                    && self.monitors[idx]
                        .ddc_capabilities
                        .as_ref()
                        .is_some_and(|c| c.contrast.is_some())
                    && self.monitors[idx].pending_contrast.is_none()
                    && self.monitors[idx].in_flight_contrast.is_none()
                    && let Some(target_contrast) = self
                        .config
                        .monitors
                        .get(&self.monitors[idx].info.id.0)
                        .and_then(|c| c.hardware_contrast_percent)
                        .map(|v| v.min(100))
                {
                    if self.monitors[idx].last_applied_contrast.is_none()
                        && self.monitors[idx].live_contrast_percent == Some(target_contrast)
                    {
                        self.monitors[idx].last_applied_contrast = Some(target_contrast);
                    } else if self.monitors[idx].last_applied_contrast != Some(target_contrast) {
                        self.monitors[idx].pending_contrast = Some(PendingContrast {
                            percent: target_contrast,
                            is_interactive: true,
                            deadline: Some(debounce_deadline),
                        });
                    }
                }
                continue;
            }

            // Exclude hold (#76): stronger than skip-auto-apply — the core
            // resolved target is the frozen snapshot, and no automatic path
            // (schedule/profile/App Rule/Pause/startup force-reapply/
            // preview) may write this Monitor. Grayscale (#73) is exempt
            // here by design (see `apply_grayscale_if_enabled`): the
            // snapshot freezes verbatim, no GDI write ever leaves this
            // branch, and the watchdog skips Excluded monitors, so
            // desaturation would only corrupt the frozen bookkeeping.
            // Freeze the transition at
            // the snapshot and drop all pending automatic work. An
            // explicit per-monitor manual set resolves as
            // MonitorIndependent in the core (updating the snapshot) and
            // never reaches this branch, so it still writes through the
            // guarded interactive path below.
            if resolved.source == OverrideSource::Excluded {
                self.monitors[idx]
                    .transition
                    .set_target(resolved.target, chrono::Duration::zero());
                self.monitors[idx].pending_hw_commit = None;
                self.monitors[idx].pending_mhc2 = None;
                self.monitors[idx].pending_rgb_gain = None;
                self.monitors[idx].pending_contrast = None;
                continue;
            }

            // Synthetic-time schedule preview (#59): gamma/software only.
            // The schedule is evaluated at the preview instant, scheduled
            // brightness folds onto the software path, and the hardware
            // brightness / RGB-gain / MHC2 blocks below are skipped entirely
            // (following the SkipAutoApply freeze pattern). RGB gain is
            // preserved from the resolved target â€” never neutralized, which
            // would fire a real gain-to-neutral panel write â€” and the active
            // MHC2 profile is left installed untouched (no restore, no
            // switch); non-GDI monitors simply keep their current profile
            // while the preview is up. `resolved` keeps the live source so
            // status/tray still report the underlying tier, badge aside.
            if let Some(preview_at) = self.schedule_preview_at {
                let preview_eval = evaluate_schedule(&self.config.schedule, preview_at, utc_offset);
                let backend_override = self
                    .config
                    .monitors
                    .get(&self.monitors[idx].info.id.0)
                    .map_or(BackendOverride::Auto, |c| c.backend_override);
                let preview_gdi =
                    select_backend(&self.monitors[idx].info, backend_override, false, false)
                        == ColorBackendKind::Gdi;
                let preview_target =
                    preview_target_from_eval(&preview_eval, resolved.target.rgb_gain);
                // Grayscale (#73) applies to the preview picture on the
                // GDI route exactly like the live target (single helper).
                let preview_target = apply_grayscale_if_enabled(
                    preview_target,
                    self.config.general.grayscale_enabled,
                    preview_gdi,
                );
                let preview_changed = !self.monitors[idx]
                    .transition
                    .target()
                    .approx_eq(&preview_target, 0.0005);
                self.monitors[idx]
                    .transition
                    .set_target(preview_target, chrono::Duration::zero());
                self.monitors[idx].resolved = resolved.clone();
                self.monitors[idx].pending_hw_commit = None;
                self.monitors[idx].pending_mhc2 = None;
                self.monitors[idx].pending_rgb_gain = None;
                self.monitors[idx].pending_contrast = None;
                if preview_gdi && (preview_changed || force_reapply_color) {
                    let cur = self.monitors[idx].transition.current();
                    self.hw_runner.queue_color(
                        self.monitors[idx].info.clone(),
                        DisplayCommand {
                            rgb_multiplier: cur.rgb_multiplier,
                            software_brightness: cur.sw_brightness,
                            hardware_brightness: None,
                        },
                    );
                    self.monitors[idx].gdi_active = true;
                    self.monitors[idx].active_backend = ColorBackendKind::Gdi;
                }
                continue;
            }

            let custom_installed =
                custom_mhc2_key_if_divergent(&resolved.target).is_some_and(|key| {
                    self.hw_runner
                        .backend()
                        .is_mhc2_profile_installed(&key.filename())
                });
            let decision = select_color_backend(ColorBackendFacts {
                hdr_active: self.monitors[idx].info.hdr_active,
                acm_active: self.monitors[idx].info.acm_active,
                backend_override,
                mhc2_available: hdr_installed || custom_installed,
                monitor_disabled: resolved.source == OverrideSource::MonitorDisabled,
            });
            let use_gdi = decision == ColorBackendKind::Gdi;
            let use_mhc2 = decision == ColorBackendKind::Mhc2;

            if !use_gdi
                && self.monitors[idx].gdi_active
                && !self.monitors[idx].info.skips_gdi_gamma()
            {
                self.hw_runner
                    .queue_color(self.monitors[idx].info.clone(), DisplayCommand::neutral());
                self.monitors[idx].gdi_active = false;
            }
            if !use_mhc2 {
                self.monitors[idx].pending_mhc2 = None;
                self.restore_mhc2_at(idx);
            }

            if resolved.source == OverrideSource::MonitorDisabled {
                self.monitors[idx]
                    .transition
                    .set_target(TargetDisplayState::neutral(), chrono::Duration::zero());
                self.monitors[idx].pending_hw_commit = None;
                self.monitors[idx].pending_mhc2 = None;
                self.monitors[idx].active_backend = ColorBackendKind::Disabled;
                continue;
            }

            // ALS software substitution (#86, carry-forward from #85):
            // when the AmbientLight tier won but this panel has NO
            // hardware-brightness route at all (no DDC/CI luminance, no
            // WMI backlight, no SDR-white path — `hw_route_capable`
            // false), the core's ALS-mapped percent would otherwise be
            // silently dropped because every hardware queue is gated on
            // `hw_capable`. Fold it onto the software path exactly like
            // the unmanaged-hardware route in core and the Block-DDC
            // fold: `sw_brightness = percent/100` (the core already
            // applied the brightness Calibration Offset to `hw`), and
            // `hw_brightness` clears so no stale hardware target lingers
            // in status. Higher tiers (IdleDim/Pause/Excluded/SkipAutoApply)
            // never reach this branch — their sources are not
            // AmbientLight.
            let als_substituted = resolved.source == OverrideSource::AmbientLight
                && resolved.target.hw_brightness.is_some()
                && !self
                    .config
                    .monitor_block_ddcci(&self.monitors[idx].info.id.0)
                && !self.hw_route_capable(&self.monitors[idx].info);
            if als_substituted {
                let pct = f32::from(resolved.target.hw_brightness.unwrap_or(0)) / 100.0;
                resolved.target.sw_brightness = pct.clamp(0.10, 1.0);
                resolved.target.hw_brightness = None;
                // Keep the status snapshot truthful: no hardware route
                // exists, so `hardware_brightness` must report null rather
                // than the ALS percent that was folded onto software, and
                // `als_mapped_percent_for` recovers the percent from the
                // substituted software brightness.
                self.monitors[idx].resolved.target.hw_brightness = None;
                self.monitors[idx].resolved.target.sw_brightness = resolved.target.sw_brightness;
            }

            if use_gdi {
                // Grayscale (#73): desaturate the transition target BEFORE
                // `set_target` so animation frames (:660 tick reads
                // `transition.current()`) and the watchdog expected ramp
                // inherit the grey picture. `resolved.target` keeps the
                // colour picture for the HW/RGB-gain/MHC2 paths below, and
                // toggling off restores it exactly. Change detection runs
                // against the effective (possibly grey) target so a toggle
                // flip alone registers as a change.
                let effective_target = apply_grayscale_if_enabled(
                    resolved.target,
                    self.config.general.grayscale_enabled,
                    use_gdi,
                );
                let effective_changed = !prev_target.approx_eq(&effective_target, 0.0005);
                if effective_changed {
                    let dur = chrono::Duration::milliseconds(resolved.transition_ms as i64);
                    self.monitors[idx]
                        .transition
                        .set_target(effective_target, dur);
                    if self.monitors[idx].transition.is_animating() {
                        any_started_anim = true;
                    } else {
                        let cur = self.monitors[idx].transition.current();
                        self.hw_runner.queue_color(
                            self.monitors[idx].info.clone(),
                            DisplayCommand {
                                rgb_multiplier: cur.rgb_multiplier,
                                software_brightness: cur.sw_brightness,
                                hardware_brightness: None,
                            },
                        );
                        self.monitors[idx].gdi_active = true;
                    }
                } else if force_reapply_color && !self.monitors[idx].transition.is_animating() {
                    let cur = self.monitors[idx].transition.current();
                    self.hw_runner.queue_color(
                        self.monitors[idx].info.clone(),
                        DisplayCommand {
                            rgb_multiplier: cur.rgb_multiplier,
                            software_brightness: cur.sw_brightness,
                            hardware_brightness: None,
                        },
                    );
                    self.monitors[idx].gdi_active = true;
                }
                self.monitors[idx].active_backend = ColorBackendKind::Gdi;
            } else {
                // Non-GDI monitors (MHC2 or skipped HDR/ACM) stay off the 30 Hz animation loop.
                if target_changed || self.monitors[idx].transition.is_animating() {
                    self.monitors[idx]
                        .transition
                        .set_target(resolved.target, chrono::Duration::zero());
                }

                if use_mhc2 {
                    if is_neutral_pause_or_exit(&resolved.source) {
                        self.monitors[idx].pending_mhc2 = None;
                        self.restore_mhc2_at(idx);
                        self.monitors[idx].active_backend = if hdr_installed {
                            ColorBackendKind::Mhc2
                        } else {
                            skipped_color_backend(
                                self.monitors[idx].info.hdr_active,
                                self.monitors[idx].info.acm_active,
                            )
                        };
                    } else if let Some(target_key) = resolve_mhc2_target(
                        &resolved.target,
                        hdr_installed,
                        &**self.hw_runner.backend(),
                    ) {
                        self.monitors[idx].active_backend = ColorBackendKind::Mhc2;
                        let already_current = self.monitors[idx].mhc2_active
                            && self.monitors[idx].last_mhc2_target == Some(target_key);
                        if already_current {
                            self.monitors[idx].pending_mhc2 = None;
                        } else {
                            let can_apply_now =
                                self.monitors[idx].last_mhc2_applied_at.is_none_or(|prev| {
                                    now_inst.saturating_duration_since(prev)
                                        >= MIN_MHC2_UPDATE_INTERVAL
                                });
                            if can_apply_now {
                                self.monitors[idx].pending_mhc2 = None;
                                self.hw_runner.queue_mhc2_apply(
                                    self.monitors[idx].info.clone(),
                                    target_key.filename(),
                                );
                                self.monitors[idx].last_mhc2_target = Some(target_key);
                                self.monitors[idx].last_mhc2_applied_at = Some(now_inst);
                                self.monitors[idx].mhc2_active = true;
                            } else {
                                let deadline = self.monitors[idx]
                                    .last_mhc2_applied_at
                                    .expect("checked above")
                                    + MIN_MHC2_UPDATE_INTERVAL;
                                self.monitors[idx].pending_mhc2 = Some(PendingMhc2Update {
                                    target: target_key,
                                    deadline,
                                });
                            }
                        }
                    } else {
                        self.monitors[idx].pending_mhc2 = None;
                        self.restore_mhc2_at(idx);
                        self.monitors[idx].active_backend = skipped_color_backend(
                            self.monitors[idx].info.hdr_active,
                            self.monitors[idx].info.acm_active,
                        );
                    }
                } else {
                    self.monitors[idx].active_backend = decision;
                }
            }

            // Priority-respecting interactive hardware commit/debounce: only applies when
            // Tier 4 actually won for this monitor (`ManualInteractive`, `MonitorIndependent`,
            // or `ManualProfile`), never bypassing `ManualPause` / `AppRule` / `Disabled`.
            let mut interactive_handled = false;
            // Block-DDC (#49): no hardware brightness path at all; the core
            // already folded the hardware target into software brightness.
            let block_ddcci = self
                .config
                .monitor_block_ddcci(&self.monitors[idx].info.id.0);
            let hw_capable = !block_ddcci && self.hw_route_capable(&self.monitors[idx].info);
            if hw_capable {
                match interactive {
                    InteractiveHwMode::None => {}
                    InteractiveHwMode::Override {
                        target_id,
                        has_hw_value,
                        commit_hardware,
                    } => {
                        let id_matches = match target_id {
                            Some(id) => self.monitors[idx].info.id.0 == id,
                            None => matches!(resolved.source, OverrideSource::ManualInteractive),
                        };
                        let tier_won = match target_id {
                            Some(_) => matches!(
                                resolved.source,
                                OverrideSource::MonitorIndependent
                                    | OverrideSource::ManualInteractive
                            ),
                            None => matches!(resolved.source, OverrideSource::ManualInteractive),
                        };
                        if id_matches && tier_won {
                            if commit_hardware {
                                let pending = self.monitors[idx].pending_hw_commit.take();
                                let pct_opt = if has_hw_value {
                                    resolved.target.hw_brightness
                                } else {
                                    pending.map(|p| p.percent)
                                }
                                .map(|pct| {
                                    self.mapped_hw_percent(&self.monitors[idx].info.id.0, pct)
                                });
                                if let Some(pct) = pct_opt {
                                    let seq = self.alloc_hw_seq();
                                    let mon = &mut self.monitors[idx];
                                    mon.in_flight_hw = Some((seq, pct));
                                    self.hw_runner.queue_hardware_brightness(
                                        seq,
                                        mon.info.clone(),
                                        pct,
                                        now,
                                        true,
                                        ddcci_cfg.clone(),
                                    );
                                    interactive_handled = true;
                                }
                            } else if has_hw_value && let Some(pct) = resolved.target.hw_brightness
                            {
                                self.monitors[idx].pending_hw_commit = Some(PendingHwCommit {
                                    percent: pct,
                                    deadline: debounce_deadline,
                                });
                                interactive_handled = true;
                            }
                        }
                    }
                    InteractiveHwMode::MasterCommit => {
                        if matches!(
                            resolved.source,
                            OverrideSource::ManualInteractive
                                | OverrideSource::ManualProfile { .. }
                                | OverrideSource::TimedProfile { .. }
                        ) && let Some(raw_pct) = resolved.target.hw_brightness
                        {
                            let pct =
                                self.mapped_hw_percent(&self.monitors[idx].info.id.0, raw_pct);
                            self.monitors[idx].pending_hw_commit = None;
                            let seq = self.alloc_hw_seq();
                            let mon = &mut self.monitors[idx];
                            mon.in_flight_hw = Some((seq, pct));
                            self.hw_runner.queue_hardware_brightness(
                                seq,
                                mon.info.clone(),
                                pct,
                                now,
                                true,
                                ddcci_cfg.clone(),
                            );
                            interactive_handled = true;
                        }
                    }
                }
            }

            // Scheduled/App-rule hardware brightness (strictly guarded by EEPROM policy;
            // never runs during interactive debounce, in-flight interactive commit, or animation ticks).
            // IdleDim (#77) is software-only by construction (its target
            // carries no hardware brightness); the source check keeps that
            // guarantee even if the core target shape ever changes.
            if !interactive_handled
                && resolved.source != OverrideSource::IdleDim
                && self.monitors[idx].pending_hw_commit.is_none()
                && self.monitors[idx].in_flight_hw.is_none()
                && !self.monitors[idx].transition.is_animating()
                && hw_capable
                && let Some(hw_pct) = resolved
                    .target
                    .hw_brightness
                    .map(|pct| self.mapped_hw_percent(&self.monitors[idx].info.id.0, pct))
            {
                let should_check = allow_scheduled_hw
                    || prev_source != resolved.source
                    || self.monitors[idx].last_hw_brightness != Some(hw_pct);
                // The core EEPROM Guard (delta + cooldown floors) is the single
                // rate authority for scheduled writes; no local attempt gate.
                if should_check && self.monitors[idx].last_hw_brightness != Some(hw_pct) {
                    let seq = self.alloc_hw_seq();
                    let mon = &mut self.monitors[idx];
                    mon.in_flight_hw = Some((seq, hw_pct));
                    self.hw_runner.queue_hardware_brightness(
                        seq,
                        mon.info.clone(),
                        hw_pct,
                        now,
                        false,
                        ddcci_cfg.clone(),
                    );
                }
            }

            // Hardware RGB Gain: capability-gated, config-driven. Direct
            // triggers debounce like brightness; automated (scheduled-class)
            // writes retry once per reconcile tick when the guard defers them.
            if !self.exiting {
                if block_ddcci {
                    // Block-DDC (#49): never probe or write panel gains.
                    self.monitors[idx].pending_rgb_gain = None;
                } else if self.monitors[idx].rgb_gain_capabilities.is_none()
                    && !self.monitors[idx].rgb_gain_caps_in_flight
                    && self.monitors[idx].info.supports_ddcci
                {
                    self.monitors[idx].rgb_gain_caps_in_flight = true;
                    self.hw_runner
                        .queue_rgb_gain_capabilities_query(self.monitors[idx].info.clone());
                }
                if !block_ddcci
                    && resolved.source != OverrideSource::MonitorDisabled
                    && self.monitors[idx]
                        .rgb_gain_capabilities
                        .is_some_and(|c| c.any())
                {
                    if self.monitors[idx].last_applied_rgb_gain.is_none()
                        && resolved.target.rgb_gain == RgbGainPercent::NEUTRAL
                    {
                        self.monitors[idx].last_applied_rgb_gain = Some(resolved.target.rgb_gain);
                    }
                    let target_gain = resolved.target.rgb_gain;
                    let needs_write = self.monitors[idx].last_applied_rgb_gain != Some(target_gain);
                    let pending_matches = self.monitors[idx]
                        .pending_rgb_gain
                        .as_ref()
                        .is_some_and(|p| p.percent == target_gain);
                    if needs_write
                        && !pending_matches
                        && self.monitors[idx].in_flight_rgb_gain.is_none()
                    {
                        let interactive = gain_interactive;
                        let deadline = interactive.then_some(debounce_deadline);
                        self.monitors[idx].pending_rgb_gain = Some(PendingRgbGain {
                            percent: target_gain,
                            is_interactive: interactive,
                            deadline,
                        });
                        if !interactive {
                            self.try_queue_pending_rgb_gain(idx);
                        }
                    } else if pending_matches
                        && self.monitors[idx].in_flight_rgb_gain.is_none()
                        && self.monitors[idx]
                            .pending_rgb_gain
                            .as_ref()
                            .is_some_and(|p| p.deadline.is_none())
                    {
                        self.try_queue_pending_rgb_gain(idx);
                    }
                }
            }
            // DDC/CI contrast (#65): capability-gated on the caps-reported
            // `0x12` range, config-driven like RGB gain. Interactive edits
            // (Displays slider commit-on-release / CLI set via config
            // patch) debounce at the floored 250 ms; startup/scheduled
            // enforcement is scheduled-class behind the contrast guard and
            // respects `skip_auto_apply` (mirroring brightness tier
            // gating): only manual contrast commits apply on skipped
            // monitors.
            let skip_auto_apply = self
                .config
                .monitors
                .get(&self.monitors[idx].info.id.0)
                .is_some_and(|c| c.skip_auto_apply);
            if !self.exiting {
                if block_ddcci {
                    // Block-DDC (#49/#65): never probe or write panel contrast.
                    self.monitors[idx].pending_contrast = None;
                } else if self.monitors[idx].ddc_capabilities.is_none()
                    && !self.monitors[idx].rgb_gain_caps_in_flight
                    && self.monitors[idx].info.supports_ddcci
                {
                    // The shared capabilities query also lands the parsed
                    // DDC caps (incl. contrast range) for this Monitor.
                    self.monitors[idx].rgb_gain_caps_in_flight = true;
                    self.hw_runner
                        .queue_rgb_gain_capabilities_query(self.monitors[idx].info.clone());
                }
                if (!skip_auto_apply || contrast_interactive)
                    && !block_ddcci
                    && resolved.source != OverrideSource::MonitorDisabled
                    && self.monitors[idx]
                        .ddc_capabilities
                        .as_ref()
                        .is_some_and(|c| c.contrast.is_some())
                    && let Some(target_contrast) = self
                        .config
                        .monitors
                        .get(&self.monitors[idx].info.id.0)
                        .and_then(|c| c.hardware_contrast_percent)
                        .map(|v| v.min(100))
                {
                    if self.monitors[idx].last_applied_contrast.is_none()
                        && self.monitors[idx].live_contrast_percent == Some(target_contrast)
                    {
                        self.monitors[idx].last_applied_contrast = Some(target_contrast);
                    }
                    let needs_write =
                        self.monitors[idx].last_applied_contrast != Some(target_contrast);
                    let pending_matches = self.monitors[idx]
                        .pending_contrast
                        .as_ref()
                        .is_some_and(|p| p.percent == target_contrast);
                    if needs_write
                        && !pending_matches
                        && self.monitors[idx].in_flight_contrast.is_none()
                    {
                        let deadline = contrast_interactive.then_some(debounce_deadline);
                        self.monitors[idx].pending_contrast = Some(PendingContrast {
                            percent: target_contrast,
                            is_interactive: contrast_interactive,
                            deadline,
                        });
                        if !contrast_interactive {
                            self.try_queue_pending_contrast(idx);
                        }
                    } else if pending_matches
                        && self.monitors[idx].in_flight_contrast.is_none()
                        && self.monitors[idx]
                            .pending_contrast
                            .as_ref()
                            .is_some_and(|p| p.deadline.is_none())
                    {
                        self.try_queue_pending_contrast(idx);
                    }
                }
            }
        }

        if any_started_anim {
            self.last_anim_tick = Instant::now();
        }
        // Smart-lighting worker lifecycle (#89): spawn/shutdown on
        // enable/config change. Runs after the policy tick so a fresh
        // worker's first send uses the just-resolved Master state.
        self.update_smart_light_worker();
    }

    async fn run_watchdog_pass(&mut self) {
        let extended_unlocked = self.hw_runner.backend().is_extended_gamma_unlocked();
        let mut checks = Vec::new();
        for mon in &self.monitors {
            if mon.transition.is_animating()
                || mon.resolved.source == OverrideSource::MonitorDisabled
                || mon.resolved.source == OverrideSource::SkipAutoApply
                || mon.resolved.source == OverrideSource::Excluded
            {
                continue;
            }
            let backend_override = self
                .config
                .monitors
                .get(&mon.info.id.0)
                .map_or(BackendOverride::Auto, |c| c.backend_override);
            if select_backend(&mon.info, backend_override, false, false) != ColorBackendKind::Gdi {
                continue;
            }
            let cur = mon.transition.current();
            let expected = self
                .hw_runner
                .backend()
                .last_applied_gamma_ramp(&mon.info)
                .unwrap_or_else(|| {
                    build_gamma_ramp(cur.rgb_multiplier, cur.sw_brightness, extended_unlocked).ramp
                });
            checks.push((mon.info.clone(), expected));
        }

        if checks.is_empty() {
            return;
        }

        let findings = self.hw_runner.check_gamma_drift(checks).await;
        let mut need_topology_refresh = false;
        for finding in findings {
            match finding {
                WatchdogFinding::Ok => {}
                WatchdogFinding::Drifted(id) => {
                    if let Some(mon) = self.monitors.iter().find(|m| m.info.id == id) {
                        info!(monitor_id = %id.0, "GDI gamma ramp drifted externally; restoring active LUT");
                        let cur = mon.transition.current();
                        self.hw_runner.queue_color(
                            mon.info.clone(),
                            DisplayCommand {
                                rgb_multiplier: cur.rgb_multiplier,
                                software_brightness: cur.sw_brightness,
                                hardware_brightness: None,
                            },
                        );
                    }
                }
                WatchdogFinding::Unsupported(id) => {
                    debug!(monitor_id = %id.0, "Watchdog readback reported unsupported/HDR; refreshing topology");
                    need_topology_refresh = true;
                }
            }
        }

        if need_topology_refresh {
            self.refresh_topology().await;
        }
    }

    async fn refresh_topology(&mut self) {
        let fresh = match self.hw_runner.enumerate_monitors().await {
            Ok(list) => list,
            Err(err) => {
                warn!(error = %err, "Failed to re-enumerate display topology");
                return;
            }
        };

        let mut old_by_id: HashMap<MonitorId, MonitorRuntime> = self
            .monitors
            .drain(..)
            .map(|m| (m.info.id.clone(), m))
            .collect();

        let new_monitors: Vec<MonitorInfo> = fresh
            .iter()
            .filter(|info| !old_by_id.contains_key(&info.id))
            .cloned()
            .collect();
        let new_initial_hw = self
            .hw_runner
            .read_initial_brightness_for(new_monitors.clone())
            .await;
        // Proactive contrast reads are gated on !block_ddcci.
        let blocked_contrast: std::collections::BTreeSet<MonitorId> = new_monitors
            .iter()
            .filter(|info| self.config.monitor_block_ddcci(&info.id.0))
            .map(|info| info.id.clone())
            .collect();
        let new_initial_contrast = self
            .hw_runner
            .read_initial_contrast_for(new_monitors, &blocked_contrast)
            .await;

        let mut hdr_changes = Vec::new();
        let mut topology_changed = old_by_id.len() != fresh.len();

        let now = self.now();
        let utc_offset = (self.options.utc_offset_fn)();
        let mut updated = Vec::with_capacity(fresh.len());

        for info in fresh {
            if let Some(mut existing) = old_by_id.remove(&info.id) {
                if existing.info.hdr_active != info.hdr_active
                    || existing.info.acm_active != info.acm_active
                {
                    hdr_changes.push((info.id.0.clone(), info.hdr_active, info.acm_active));
                    topology_changed = true;
                }
                if existing.info.hdr_active != info.hdr_active
                    || existing.info.acm_active != info.acm_active
                {
                    restore_mhc2_runtime(&self.hw_runner, &mut existing);
                    existing.pending_mhc2 = None;
                }
                if existing.info != info {
                    topology_changed = true;
                }
                // Panel identity may have changed under the same Monitor ID:
                // force a capability re-query and gain re-enforcement.
                existing.rgb_gain_capabilities = None;
                existing.ddc_capabilities = None;
                existing.rgb_gain_caps_in_flight = false;
                existing.last_applied_rgb_gain = None;
                existing.pending_rgb_gain = None;
                existing.in_flight_rgb_gain = None;
                existing.pending_generic_vcp.clear();
                existing.in_flight_generic_vcp.clear();
                existing.last_applied_generic_vcp.clear();
                existing.live_contrast_percent = None;
                existing.last_applied_contrast = None;
                existing.pending_contrast = None;
                existing.in_flight_contrast = None;
                existing.info = info;
                updated.push(existing);
            } else {
                topology_changed = true;
                self.refresh_presence_facts();
                let (_, resolved) =
                    self.state_machine
                        .resolve_monitor(&info.id.0, &self.config, now, utc_offset);
                let hw = new_initial_hw.get(&info.id).copied();
                let contrast = new_initial_contrast.get(&info.id).copied();
                updated.push(MonitorRuntime::new(info, resolved, hw, contrast));
            }
        }
        if !old_by_id.is_empty() {
            topology_changed = true;
            for (_removed_id, removed) in old_by_id {
                if removed.mhc2_active {
                    self.hw_runner.queue_mhc2_restore(removed.info);
                }
            }
        }

        self.monitors = updated;
        self.reconcile_monitors(true, false);

        for (monitor_id, hdr_active, acm_active) in hdr_changes {
            let _ = self.events_tx.send(DaemonEvent::HdrModeChanged {
                monitor_id,
                hdr_active,
                acm_active,
            });
        }
        if topology_changed {
            let statuses = self.build_monitor_statuses();
            let _ = self
                .events_tx
                .send(DaemonEvent::TopologyChanged { monitors: statuses });
        }
        self.sync_tray_and_events();
    }

    fn handle_hw_write_outcome(&mut self, outcome: HwWriteOutcome) {
        if let Some(mon) = self
            .monitors
            .iter_mut()
            .find(|m| m.info.id == outcome.monitor_id)
        {
            if let Some((seq, _)) = mon.in_flight_hw
                && seq == outcome.seq
            {
                mon.in_flight_hw = None;
            }
            if matches!(outcome.result, Ok(HardwareWriteStatus::Written { .. })) {
                mon.last_hw_brightness = Some(outcome.requested_percent);
            }
        }

        match outcome.result {
            Ok(HardwareWriteStatus::Written { attempts }) => {
                debug!(
                    monitor_id = %outcome.monitor_id.0,
                    percent = outcome.requested_percent,
                    attempts,
                    "Committed hardware brightness"
                );
                self.sync_tray_and_events();
            }
            Ok(HardwareWriteStatus::SkippedByGuard) => {
                debug!(
                    monitor_id = %outcome.monitor_id.0,
                    percent = outcome.requested_percent,
                    "Hardware brightness write skipped by EEPROM guard"
                );
            }
            Err(err) => {
                warn!(
                    monitor_id = %outcome.monitor_id.0,
                    percent = outcome.requested_percent,
                    error = %err,
                    "Hardware brightness write failed"
                );
            }
        }
    }

    fn handle_rgb_gain_outcome(&mut self, outcome: RgbGainWorkerOutcome) {
        match outcome {
            RgbGainWorkerOutcome::Capabilities {
                monitor_id,
                capabilities,
                ddc_capabilities,
            } => {
                let Some(idx) = self.monitors.iter().position(|m| m.info.id == monitor_id) else {
                    return;
                };
                self.monitors[idx].rgb_gain_capabilities = Some(capabilities);
                self.monitors[idx].ddc_capabilities = Some(ddc_capabilities.clone());
                self.monitors[idx].info.ddc_capabilities = Some(ddc_capabilities);
                self.monitors[idx].rgb_gain_caps_in_flight = false;
                // Enforcement must not wait for the next 10s reconcile tick
                // once capabilities land: queue any already-resolved gain now.
                if capabilities.any()
                    && self.monitors[idx].resolved.source != OverrideSource::MonitorDisabled
                {
                    let target_gain = self.monitors[idx].resolved.target.rgb_gain;
                    if self.monitors[idx].last_applied_rgb_gain.is_none()
                        && target_gain == RgbGainPercent::NEUTRAL
                    {
                        self.monitors[idx].last_applied_rgb_gain = Some(target_gain);
                    }
                    if self.monitors[idx].last_applied_rgb_gain != Some(target_gain)
                        && self.monitors[idx].pending_rgb_gain.is_none()
                        && self.monitors[idx].in_flight_rgb_gain.is_none()
                    {
                        self.monitors[idx].pending_rgb_gain = Some(PendingRgbGain {
                            percent: target_gain,
                            is_interactive: false,
                            deadline: None,
                        });
                        self.try_queue_pending_rgb_gain(idx);
                    }
                }
                // Generic pendings waiting on this probe (#67) queue now.
                let generic_codes: Vec<u8> = self.monitors[idx]
                    .pending_generic_vcp
                    .keys()
                    .copied()
                    .collect();
                for code in generic_codes {
                    self.try_queue_pending_generic(idx, code);
                }
                // Contrast enforcement must not wait for the next reconcile
                // tick once caps land either (#65): apply any saved contrast
                // now as a scheduled-class write when the panel reports it.
                let contrast_supported = self.monitors[idx]
                    .ddc_capabilities
                    .as_ref()
                    .is_some_and(|c| c.contrast.is_some());
                let saved_contrast = self
                    .config
                    .monitors
                    .get(&self.monitors[idx].info.id.0)
                    .and_then(|c| c.hardware_contrast_percent)
                    .map(|v| v.min(100));
                if contrast_supported
                    && !self
                        .config
                        .monitor_block_ddcci(&self.monitors[idx].info.id.0)
                    && !self
                        .config
                        .monitors
                        .get(&self.monitors[idx].info.id.0)
                        .is_some_and(|c| c.skip_auto_apply || c.excluded)
                    && self.monitors[idx].resolved.source != OverrideSource::MonitorDisabled
                    && let Some(target_contrast) = saved_contrast
                {
                    if self.monitors[idx].last_applied_contrast.is_none()
                        && self.monitors[idx].live_contrast_percent == Some(target_contrast)
                    {
                        self.monitors[idx].last_applied_contrast = Some(target_contrast);
                    }
                    if self.monitors[idx].last_applied_contrast != Some(target_contrast)
                        && self.monitors[idx].pending_contrast.is_none()
                        && self.monitors[idx].in_flight_contrast.is_none()
                    {
                        self.monitors[idx].pending_contrast = Some(PendingContrast {
                            percent: target_contrast,
                            is_interactive: false,
                            deadline: None,
                        });
                        self.try_queue_pending_contrast(idx);
                    }
                }
            }
            RgbGainWorkerOutcome::Write {
                seq,
                monitor_id,
                requested,
                result,
            } => {
                let Some(idx) = self.monitors.iter().position(|m| m.info.id == monitor_id) else {
                    return;
                };
                if self.monitors[idx]
                    .in_flight_rgb_gain
                    .is_some_and(|(s, _)| s == seq)
                {
                    self.monitors[idx].in_flight_rgb_gain = None;
                }
                match result {
                    Ok(HardwareWriteStatus::Written { attempts }) => {
                        debug!(
                            monitor_id = %monitor_id.0,
                            requested = ?requested,
                            attempts,
                            "Committed Hardware RGB Gain"
                        );
                        self.monitors[idx].last_applied_rgb_gain = Some(requested);
                        if self.monitors[idx]
                            .pending_rgb_gain
                            .as_ref()
                            .is_some_and(|p| p.percent == requested)
                        {
                            self.monitors[idx].pending_rgb_gain = None;
                        }
                    }
                    Ok(HardwareWriteStatus::SkippedByGuard) => {
                        debug!(
                            monitor_id = %monitor_id.0,
                            requested = ?requested,
                            "Hardware RGB Gain write deferred by EEPROM guard"
                        );
                        let interactive = self.monitors[idx]
                            .pending_rgb_gain
                            .as_ref()
                            .is_some_and(|p| p.is_interactive);
                        if interactive {
                            // Interactive writes are only skipped on same-value;
                            // treat the panel as already at the requested gain.
                            self.monitors[idx].last_applied_rgb_gain = Some(requested);
                            self.monitors[idx].pending_rgb_gain = None;
                        }
                        // Scheduled-class pendings retry on the next reconcile tick.
                    }
                    Err(err) => {
                        warn!(
                            monitor_id = %monitor_id.0,
                            requested = ?requested,
                            error = %err,
                            "Hardware RGB Gain write failed"
                        );
                        if self.monitors[idx]
                            .pending_rgb_gain
                            .as_ref()
                            .is_some_and(|p| p.percent == requested)
                        {
                            self.monitors[idx].pending_rgb_gain = None;
                        }
                    }
                }
            }
        }
    }

    fn handle_generic_vcp_outcome(&mut self, outcome: GenericVcpOutcome) {
        let Some(idx) = self
            .monitors
            .iter()
            .position(|m| m.info.id == outcome.monitor_id)
        else {
            return;
        };
        if self.monitors[idx]
            .in_flight_generic_vcp
            .get(&outcome.code)
            .is_some_and(|(s, _)| *s == outcome.seq)
        {
            self.monitors[idx]
                .in_flight_generic_vcp
                .remove(&outcome.code);
        }
        match outcome.result {
            Ok(HardwareWriteStatus::Written { attempts }) => {
                debug!(
                    monitor_id = %outcome.monitor_id.0,
                    code = format!("0x{:02X}", outcome.code),
                    percent = outcome.requested_percent,
                    attempts,
                    "Committed generic VCP write"
                );
                self.monitors[idx]
                    .last_applied_generic_vcp
                    .insert(outcome.code, outcome.requested_percent);
                if self.monitors[idx]
                    .pending_generic_vcp
                    .get(&outcome.code)
                    .is_some_and(|p| p.percent == outcome.requested_percent)
                {
                    self.monitors[idx].pending_generic_vcp.remove(&outcome.code);
                }
                self.sync_tray_and_events();
            }
            Ok(HardwareWriteStatus::SkippedByGuard) => {
                debug!(
                    monitor_id = %outcome.monitor_id.0,
                    code = format!("0x{:02X}", outcome.code),
                    percent = outcome.requested_percent,
                    "Generic VCP write deferred by EEPROM guard"
                );
                let interactive = self.monitors[idx]
                    .pending_generic_vcp
                    .get(&outcome.code)
                    .is_some_and(|p| p.is_interactive);
                if interactive {
                    // Interactive skips are same-value only: panel already there.
                    self.monitors[idx]
                        .last_applied_generic_vcp
                        .insert(outcome.code, outcome.requested_percent);
                    self.monitors[idx].pending_generic_vcp.remove(&outcome.code);
                }
            }
            Err(err) => {
                warn!(
                    monitor_id = %outcome.monitor_id.0,
                    code = format!("0x{:02X}", outcome.code),
                    percent = outcome.requested_percent,
                    error = %err,
                    "Generic VCP write failed"
                );
                if self.monitors[idx]
                    .pending_generic_vcp
                    .get(&outcome.code)
                    .is_some_and(|p| p.percent == outcome.requested_percent)
                {
                    self.monitors[idx].pending_generic_vcp.remove(&outcome.code);
                }
            }
        }
    }

    fn handle_contrast_outcome(&mut self, outcome: ContrastWorkerOutcome) {
        let Some(idx) = self
            .monitors
            .iter()
            .position(|m| m.info.id == outcome.monitor_id)
        else {
            return;
        };
        if self.monitors[idx]
            .in_flight_contrast
            .is_some_and(|(s, _)| s == outcome.seq)
        {
            self.monitors[idx].in_flight_contrast = None;
        }
        match outcome.result {
            Ok(HardwareWriteStatus::Written { attempts }) => {
                debug!(
                    monitor_id = %outcome.monitor_id.0,
                    percent = outcome.requested_percent,
                    attempts,
                    "Committed DDC contrast"
                );
                self.monitors[idx].last_applied_contrast = Some(outcome.requested_percent);
                self.monitors[idx].live_contrast_percent = Some(outcome.requested_percent);
                if self.monitors[idx]
                    .pending_contrast
                    .as_ref()
                    .is_some_and(|p| p.percent == outcome.requested_percent)
                {
                    self.monitors[idx].pending_contrast = None;
                }
            }
            Ok(HardwareWriteStatus::SkippedByGuard) => {
                debug!(
                    monitor_id = %outcome.monitor_id.0,
                    percent = outcome.requested_percent,
                    "DDC contrast write deferred by EEPROM guard"
                );
                let interactive = self.monitors[idx]
                    .pending_contrast
                    .as_ref()
                    .is_some_and(|p| p.is_interactive);
                if interactive {
                    self.monitors[idx].last_applied_contrast = Some(outcome.requested_percent);
                    self.monitors[idx].live_contrast_percent = Some(outcome.requested_percent);
                    self.monitors[idx].pending_contrast = None;
                }
                // Scheduled-class pendings retry on the next reconcile tick.
            }
            Err(err) => {
                warn!(
                    monitor_id = %outcome.monitor_id.0,
                    percent = outcome.requested_percent,
                    error = %err,
                    "DDC contrast write failed"
                );
                if self.monitors[idx]
                    .pending_contrast
                    .as_ref()
                    .is_some_and(|p| p.percent == outcome.requested_percent)
                {
                    self.monitors[idx].pending_contrast = None;
                }
            }
        }
    }

    async fn handle_win32_event(&mut self, event: Win32Event) {
        match event {
            Win32Event::DisplayChanged => {
                info!("WM_DISPLAYCHANGE received; refreshing topology and restoring gamma");
                self.refresh_topology().await;
            }
            Win32Event::PowerSuspend => {
                debug!("System suspending");
            }
            Win32Event::PowerResume => {
                info!("Power resume detected; refreshing topology and restoring active LUTs");
                for mon in &mut self.monitors {
                    mon.last_mhc2_target = None;
                }
                self.refresh_topology().await;
            }
            Win32Event::SessionLocked => {
                debug!("Session locked");
            }
            Win32Event::SessionUnlocked => {
                info!("Session unlocked; restoring active display LUTs");
                for mon in &mut self.monitors {
                    mon.last_mhc2_target = None;
                }
                self.refresh_topology().await;
            }
            Win32Event::ForegroundChanged(ctx) => {
                if self.state_machine.foreground != ctx {
                    debug!(?ctx, "Foreground window changed");
                    // App-rule/fullscreen reactions exit any transient
                    // preview (#59): the live tier decides the display.
                    self.clear_schedule_preview();
                    self.state_machine.foreground = ctx;
                    self.reconcile_monitors(false, false);
                    self.sync_tray_and_events();
                }
            }
            Win32Event::TrayAction(action) => {
                self.handle_tray_action(action);
            }
            Win32Event::HotkeyAction(action) => {
                self.handle_hotkey_action(action);
            }
            Win32Event::HotkeyErrors(errors) => {
                if self.hotkey_errors != errors {
                    debug!(?errors, "Updated global hotkey registration errors");
                    self.hotkey_errors = errors;
                    self.sync_tray_and_events();
                }
            }
            Win32Event::CloseRequested => {
                info!("WM_CLOSE received; shutting down daemon cleanly");
                self.begin_shutdown();
            }
            Win32Event::EndSessionRequested(ack) => {
                info!("WM_ENDSESSION received; restoring neutral gamma immediately");
                self.pending_endsession_ack = ack;
                self.begin_shutdown();
            }
        }
    }

    /// Sends the momentary Turn Off Displays power signal (#69) to all
    /// managed displays per `general.turn_off_displays_signal`: DDC/CI
    /// `0xE1` writes queued on the hardware worker behind the power guard
    /// (attempted for every non-blocked monitor when the setting asks —
    /// the worker's fresh caps re-check decides) and/or the software
    /// `SC_MONITORPOWER` broadcast (via the injected win32 signal), which
    /// fires ONLY when the setting itself requests it. In `Both` mode the
    /// DDC writes are queued BEFORE the broadcast. No off state is
    /// persisted: for every monitor any signal reaches, the last-applied
    /// hardware caches (coordinator + backend guards) are invalidated so
    /// the next reconcile rewrites its targets even without a
    /// DisplayChanged; any input wakes the panels.
    fn turn_off_displays(&mut self, now: chrono::DateTime<chrono::Utc>) {
        let backend = Arc::clone(self.hw_runner.backend());
        let facts: Vec<TurnOffMonitorFacts> = self
            .monitors
            .iter()
            .map(|m| TurnOffMonitorFacts {
                monitor_id: m.info.id.0.clone(),
                block_ddcci: self.config.monitor_block_ddcci(&m.info.id.0),
                supports_ddcci: m.info.supports_ddcci,
                ddc_power_capable: backend.supports_ddc_power_off(&m.info),
            })
            .collect();
        let intent = build_turn_off_intent(self.config.general.turn_off_displays_signal, &facts);
        // DDC writes queue first (Both-mode ordering), before any broadcast.
        let ddcci_config = self.config.ddcci.clone();
        for mon_intent in &intent.monitors {
            if !mon_intent.send_ddc_power_off {
                continue;
            }
            let Some(idx) = self
                .monitors
                .iter()
                .position(|m| m.info.id.0 == mon_intent.monitor_id)
            else {
                continue;
            };
            if self.monitors[idx].in_flight_power_off.is_some() {
                continue;
            }
            let seq = self.alloc_hw_seq();
            self.monitors[idx].in_flight_power_off = Some(seq);
            let info = self.monitors[idx].info.clone();
            self.hw_runner
                .queue_display_power_off(seq, info, now, true, ddcci_config.clone());
        }
        // Wake-restore cold cache: every monitor any signal reaches must
        // rewrite its hardware targets on the next reconcile.
        let affected: Vec<MonitorInfo> = intent
            .monitors
            .iter()
            .filter(|m| m.send_software_signal || m.send_ddc_power_off)
            .filter_map(|m| {
                self.monitors
                    .iter()
                    .find(|mon| mon.info.id.0 == m.monitor_id)
                    .map(|mon| mon.info.clone())
            })
            .collect();
        for mon in &mut self.monitors {
            if affected.iter().any(|info| info.id == mon.info.id) {
                mon.last_hw_brightness = None;
                mon.last_applied_contrast = None;
                mon.live_contrast_percent = None;
                mon.last_applied_generic_vcp.clear();
            }
        }
        for info in &affected {
            backend.invalidate_hardware_apply_caches(info);
        }
        if intent.send_software_signal {
            info!("Turn Off Displays: sending software monitor-power signal");
            (self.monitor_power_off_signal)();
        }
    }

    fn handle_power_off_outcome(&mut self, outcome: PowerOffOutcome) {
        if let Some(mon) = self
            .monitors
            .iter_mut()
            .find(|m| m.info.id == outcome.monitor_id)
            && mon.in_flight_power_off == Some(outcome.seq)
        {
            mon.in_flight_power_off = None;
        }
        match outcome.result {
            Ok(HardwareWriteStatus::Written { attempts }) => {
                debug!(
                    monitor_id = %outcome.monitor_id.0,
                    attempts,
                    "Committed DDC power off (0xE1)"
                );
            }
            Ok(HardwareWriteStatus::SkippedByGuard) => {
                debug!(
                    monitor_id = %outcome.monitor_id.0,
                    "DDC power off skipped by power guard"
                );
            }
            Err(err) => {
                warn!(
                    monitor_id = %outcome.monitor_id.0,
                    error = %err,
                    "DDC power off write failed"
                );
            }
        }
    }

    /// Mirrors successful discrete reads/writes (#66) into runtime
    /// current values, which `MonitorStatus` publishes. The awaiting RPC
    /// handler already updated its own reply; this keeps status
    /// broadcasts consistent for every observer.
    fn handle_discrete_outcome(&mut self, outcome: DiscreteWorkerOutcome) {
        match outcome {
            DiscreteWorkerOutcome::Read {
                monitor_id,
                kind,
                result,
            } => match result {
                Ok(value) => {
                    if let Some(mon) = self.monitors.iter_mut().find(|m| m.info.id == monitor_id) {
                        match kind {
                            DiscreteVcpKind::InputSource => {
                                mon.current_input_source = Some(value);
                            }
                            DiscreteVcpKind::ColorPreset => {
                                mon.current_color_preset = Some(value);
                            }
                        }
                    }
                }
                Err(err) => {
                    debug!(
                        monitor_id = %monitor_id.0,
                        kind = kind.label(),
                        error = %err,
                        "Discrete VCP read failed"
                    );
                }
            },
            DiscreteWorkerOutcome::Write {
                monitor_id,
                kind,
                requested_value,
                result,
                ..
            } => match result {
                Ok(HardwareWriteStatus::Written { attempts }) => {
                    debug!(
                        monitor_id = %monitor_id.0,
                        kind = kind.label(),
                        value = format!("0x{requested_value:02X}"),
                        attempts,
                        "Committed discrete VCP write"
                    );
                    if let Some(mon) = self.monitors.iter_mut().find(|m| m.info.id == monitor_id) {
                        match kind {
                            DiscreteVcpKind::InputSource => {
                                mon.current_input_source = Some(requested_value);
                            }
                            DiscreteVcpKind::ColorPreset => {
                                mon.current_color_preset = Some(requested_value);
                            }
                        }
                    }
                }
                Ok(HardwareWriteStatus::SkippedByGuard) => {
                    debug!(
                        monitor_id = %monitor_id.0,
                        kind = kind.label(),
                        value = format!("0x{requested_value:02X}"),
                        "Discrete VCP write skipped by EEPROM guard"
                    );
                }
                Err(err) => {
                    warn!(
                        monitor_id = %monitor_id.0,
                        kind = kind.label(),
                        value = format!("0x{requested_value:02X}"),
                        error = %err,
                        "Discrete VCP write failed"
                    );
                }
            },
        }
    }

    fn handle_tray_action(&mut self, action: TrayAction) {
        // Mutating tray arms exit any preview via `clear_schedule_preview`
        // (which reconciles the restore immediately); OpenUi/OpenDashboard
        // are non-mutating, return early, and keep the preview.
        let mut gain_interactive = false;
        let mut interactive: InteractiveHwMode<'static> = InteractiveHwMode::None;
        let now = self.now();
        let utc_offset = (self.options.utc_offset_fn)();
        self.last_schedule_eval = evaluate_schedule(&self.config.schedule, now, utc_offset);

        match action {
            TrayAction::OpenUi => {
                if let Err(err) = launch_ui_process() {
                    warn!(error = %err, "Failed to launch Lumos UI process");
                }
                return;
            }
            TrayAction::OpenDashboard => {
                if let Err(err) = launch_dashboard_process() {
                    warn!(error = %err, "Failed to launch Lumos Dashboard process");
                }
                return;
            }
            TrayAction::PauseForMinutes(minutes) => {
                self.clear_schedule_preview();
                self.state_machine.set_pause(
                    PauseMode::Minutes(minutes),
                    now,
                    &self.last_schedule_eval,
                );
            }
            TrayAction::ActivateProfile(name) => {
                self.clear_schedule_preview();
                match self.activate_manual_profile(&name) {
                    Ok((mode, gain)) => {
                        interactive = mode;
                        gain_interactive = gain;
                    }
                    Err(err) => {
                        warn!(
                            profile = %name,
                            error = %err.message,
                            "Tray profile activation ignored"
                        );
                    }
                }
            }
            TrayAction::PauseUntilSunrise => {
                self.clear_schedule_preview();
                self.state_machine.set_pause(
                    PauseMode::UntilSunrise,
                    now,
                    &self.last_schedule_eval,
                );
            }
            TrayAction::TogglePause => {
                self.clear_schedule_preview();
                let next_mode = if self.state_machine.pause.is_some() {
                    PauseMode::None
                } else {
                    PauseMode::Indefinite
                };
                self.state_machine
                    .set_pause(next_mode, now, &self.last_schedule_eval);
            }
            TrayAction::ReturnToAuto => {
                self.clear_schedule_preview();
                gain_interactive = self
                    .state_machine
                    .active_profile
                    .as_deref()
                    .and_then(|name| self.config.resolve_profile(name))
                    .is_some_and(|p| p.hardware_rgb_gain.is_some());
                self.state_machine.return_to_auto();
                for mon in &mut self.monitors {
                    mon.pending_hw_commit = None;
                }
            }
            TrayAction::TurnOffDisplays => {
                // Momentary signal, not a state mutation: no preview exit,
                // no reconcile (wake handled by DisplayChanged reconcile).
                self.turn_off_displays(now);
                return;
            }
            TrayAction::Wheel(notches) => {
                // 1% per notch through the same guarded MasterCommit path
                // as the brightness hotkeys; `tray_wheel_invert` flips the
                // sign (#79). Produced by the hover-armed WH_MOUSE_LL
                // hook in lumos-win32 (#83).
                let delta = lumos_core::mapping::tray_wheel_percent_delta(
                    notches,
                    self.config.general.tray_wheel_invert,
                );
                if delta != 0 {
                    let next_transition = self.last_schedule_eval.next_event.as_ref().map(|e| e.at);
                    interactive = self
                        .step_master_brightness(i16::try_from(delta).unwrap_or(0), next_transition);
                }
            }
            TrayAction::Exit => {
                info!("Tray Exit activated");
                self.begin_shutdown();
                return;
            }
        }

        // `muda::CheckMenuItem` toggles its native checkmark immediately upon click;
        // clear cached tray state so `sync_tray_and_events()` always pushes authoritative state.
        self.last_tray_state = None;
        self.reconcile_monitors_inner(false, true, interactive, gain_interactive, false);
        self.sync_tray_and_events();
    }

    /// Primary Monitor (kelvin, brightness percent) snapshot for OSD change detection.
    fn hotkey_osd_snapshot(&self) -> (u32, u8) {
        let Some(mon) = self
            .monitors
            .iter()
            .find(|m| m.info.is_primary)
            .or_else(|| self.monitors.first())
        else {
            return (6500, 100);
        };
        let kelvin = mon
            .resolved
            .target
            .kelvin
            .round()
            .clamp(MIN_KELVIN, MAX_KELVIN) as u32;
        let percent = mon
            .resolved
            .target
            .hw_brightness
            .map(|pct| self.mapped_hw_percent(&mon.info.id.0, pct))
            .unwrap_or_else(|| {
                (mon.resolved.target.sw_brightness.clamp(0.0, 1.0) * 100.0).round() as u8
            });
        (kelvin, percent.min(100))
    }

    /// Whether grayscale can honour an "on" toggle for at least one
    /// Monitor in the hotkey's scope (#73): mirrors the Flyout
    /// `resolve_grayscale_control` "All" availability logic at the
    /// daemon seam — synced monitors are the scope pool (falling back
    /// to every monitor when none sync), and availability requires a
    /// GDI-routed backend decision among them. Computed from the same
    /// facts the coordinator routes on, so the hotkey OSD never claims
    /// "Grayscale on" for an HDR/ACM-only scope.
    fn grayscale_available(&self) -> bool {
        let kinds: Vec<(String, ColorBackendKind)> = self
            .monitors
            .iter()
            .map(|mon| {
                let backend_override = self
                    .config
                    .monitors
                    .get(&mon.info.id.0)
                    .map_or(BackendOverride::Auto, |c| c.backend_override);
                let kind = select_backend(
                    &mon.info,
                    backend_override,
                    self.last_hdr_profiles_installed,
                    mon.resolved.source == OverrideSource::MonitorDisabled,
                );
                (mon.info.id.0.clone(), kind)
            })
            .collect();
        grayscale_available_in_scope(&kinds, Some(&self.config))
    }

    /// Steps Master brightness by `delta_percent` through the guarded
    /// interactive path shared by brightness hotkeys and the tray wheel
    /// (#79): exits any schedule preview, inverse-maps the current
    /// backend percent into input space for range/curve-mapped monitors
    /// (#68), and returns `MasterCommit` so reconcile writes hardware
    /// immediately (EEPROM guard still applies in the worker). Without a
    /// hardware route it steps software brightness proportionally.
    fn step_master_brightness(
        &mut self,
        delta_percent: i16,
        next_transition: Option<chrono::DateTime<chrono::Utc>>,
    ) -> InteractiveHwMode<'static> {
        self.clear_schedule_preview();
        let any_hw = self.monitors.iter().any(|m| self.hw_route_capable(&m.info));
        if any_hw {
            let cur_hw = self
                .state_machine
                .master_override
                .as_ref()
                .and_then(|ov| ov.hw_brightness)
                .or_else(|| {
                    self.state_machine
                        .active_profile
                        .as_deref()
                        .and_then(|name| self.config.resolve_profile(name))
                        .and_then(|p| p.hardware_brightness)
                })
                .or_else(|| {
                    self.monitors
                        .iter()
                        .find(|m| {
                            self.hw_route_capable(&m.info)
                                && self
                                    .config
                                    .monitors
                                    .get(&m.info.id.0)
                                    .is_none_or(|c| c.sync_with_master)
                        })
                        .or_else(|| {
                            self.monitors
                                .iter()
                                .find(|m| self.hw_route_capable(&m.info))
                        })
                        .and_then(|m| {
                            let offset = self
                                .config
                                .monitors
                                .get(&m.info.id.0)
                                .map_or(0, |c| c.brightness_offset);
                            // `last_hw_brightness` is a backend (mapped)
                            // percent: inverse-map it to input space so
                            // the step moves in mapped input space (#68).
                            // The resolved fallback is already input-space
                            // (post-offset, pre-map).
                            let mapping = self
                                .config
                                .monitors
                                .get(&m.info.id.0)
                                .map_or_else(HwBrightnessMapping::identity, |c| {
                                    c.hw_output_mapping()
                                });
                            m.last_hw_brightness
                                .map(|hw| mapping.input_after_step(hw, 0, offset))
                                .or(m.resolved.target.hw_brightness)
                        })
                })
                .or_else(|| {
                    if self.config.schedule.schedule_hardware_brightness {
                        Some(self.last_schedule_eval.brightness.round().clamp(0.0, 100.0) as u8)
                    } else {
                        None
                    }
                })
                .unwrap_or(50);
            let new_hw = (i16::from(cur_hw) + delta_percent).clamp(0, 100) as u8;
            self.state_machine
                .set_override(None, None, None, Some(new_hw), next_transition);
            InteractiveHwMode::MasterCommit
        } else {
            let cur_sw = self
                .state_machine
                .master_override
                .as_ref()
                .and_then(|ov| ov.sw_brightness)
                .or_else(|| {
                    self.state_machine
                        .active_profile
                        .as_deref()
                        .and_then(|name| self.config.resolve_profile(name))
                        .map(|p| (f32::from(p.software_brightness) / 100.0).clamp(0.1, 1.0))
                })
                .unwrap_or(1.0);
            let step = f32::from(delta_percent) / 100.0;
            let new_sw = (cur_sw + step).clamp(0.1, 1.0);
            self.state_machine
                .set_override(None, None, Some(new_sw), None, next_transition);
            InteractiveHwMode::None
        }
    }

    fn handle_hotkey_action(&mut self, action: HotkeyAction) {
        // Mutating hotkey arms exit any transient preview via
        // `clear_schedule_preview` (which reconciles the restore
        // immediately); ToggleWindow is non-mutating, returns early
        // below, and keeps the preview.
        let osd_before = self.hotkey_osd_snapshot();
        let now = self.now();
        let utc_offset = (self.options.utc_offset_fn)();
        self.last_schedule_eval = evaluate_schedule(&self.config.schedule, now, utc_offset);
        let next_transition = self.last_schedule_eval.next_event.as_ref().map(|e| e.at);
        let mut interactive = InteractiveHwMode::None;
        let mut gain_interactive = false;
        let mut allow_scheduled_hw = false;

        match action {
            HotkeyAction::ToggleWindow => {
                if let Err(err) = toggle_ui_process() {
                    warn!(error = %err, "Failed to toggle Lumos UI process");
                }
                return;
            }
            HotkeyAction::TurnOffDisplays => {
                // Momentary signal, not a state mutation: no preview exit,
                // no reconcile/OSD (wake handled by DisplayChanged reconcile).
                self.turn_off_displays(now);
                return;
            }
            HotkeyAction::ResetOffset => {
                self.clear_schedule_preview();
                self.state_machine.reset_offset();
                for mon in &mut self.monitors {
                    mon.pending_hw_commit = None;
                }
                allow_scheduled_hw = true;
            }
            HotkeyAction::QuickProfileCycle => {
                self.clear_schedule_preview();
                let Some(name) = self
                    .config
                    .next_profile_in_cycle(self.state_machine.active_profile.as_deref())
                else {
                    warn!("Quick profile cycle has no profiles to activate");
                    return;
                };
                match self.config.resolve_profile(&name) {
                    Some(prof) => {
                        self.state_machine.apply_profile(name);
                        (interactive, gain_interactive) = profile_activation_interactive(&prof);
                    }
                    None => warn!(profile = %name, "Quick profile cycle target is unknown; no-op"),
                }
            }
            HotkeyAction::ActivateProfile => {
                self.clear_schedule_preview();
                // Parameter resolved from live config at dispatch time (see
                // `HotkeyAction::ActivateProfile` in lumos-win32).
                let name = self.config.hotkeys.activate_profile_name.trim().to_owned();
                match self.config.resolve_profile(&name) {
                    Some(prof) => {
                        self.state_machine.apply_profile(name);
                        (interactive, gain_interactive) = profile_activation_interactive(&prof);
                    }
                    None => {
                        warn!(profile = %name, "Activate-profile hotkey name is empty or unknown; no-op")
                    }
                }
            }
            HotkeyAction::ToggleGrayscale => {
                self.clear_schedule_preview();
                // Persisted runtime toggle (#73): flip through the same
                // validated save path as UpdateConfig; the reconcile below
                // applies (or restores) the grey picture on GDI monitors.
                let mut new_cfg = self.config.clone();
                new_cfg.general.grayscale_enabled = !self.config.general.grayscale_enabled;
                match new_cfg.save_atomic(&self.options.config_path) {
                    Ok(()) => self.config = new_cfg,
                    Err(err) => {
                        warn!(error = %err, "Failed persisting grayscale toggle; keeping prior state")
                    }
                }
            }
            HotkeyAction::TogglePause => {
                self.clear_schedule_preview();
                let next_mode = if self.state_machine.pause.is_some() {
                    PauseMode::None
                } else {
                    PauseMode::Indefinite
                };
                self.state_machine
                    .set_pause(next_mode, now, &self.last_schedule_eval);
            }
            HotkeyAction::TempWarmer | HotkeyAction::TempCooler => {
                self.clear_schedule_preview();
                let delta = if action == HotkeyAction::TempWarmer {
                    -HOTKEY_KELVIN_STEP
                } else {
                    HOTKEY_KELVIN_STEP
                };
                let base_k = self
                    .state_machine
                    .master_override
                    .as_ref()
                    .and_then(|ov| ov.kelvin)
                    .map(f64::from)
                    .or_else(|| {
                        self.state_machine
                            .active_profile
                            .as_deref()
                            .and_then(|name| self.config.resolve_profile(name))
                            .map(|p| f64::from(p.kelvin))
                    })
                    .unwrap_or(self.last_schedule_eval.kelvin)
                    .round() as i32;
                let new_k = (base_k + delta).clamp(MIN_KELVIN as i32, MAX_KELVIN as i32) as u32;
                self.state_machine
                    .set_override(None, Some(new_k), None, None, next_transition);
            }
            HotkeyAction::BrightnessUp | HotkeyAction::BrightnessDown => {
                let delta = if action == HotkeyAction::BrightnessUp {
                    HOTKEY_BRIGHTNESS_STEP
                } else {
                    -HOTKEY_BRIGHTNESS_STEP
                };
                interactive = self.step_master_brightness(delta, next_transition);
            }
        }

        self.reconcile_monitors_inner(
            false,
            allow_scheduled_hw,
            interactive,
            gain_interactive,
            false,
        );
        self.sync_tray_and_events();

        if self.config.general.show_hotkey_osd {
            let after = self.hotkey_osd_snapshot();
            let outcome = hotkey_osd_outcome(
                action,
                osd_before,
                after,
                self.state_machine.pause.is_some(),
                self.config.general.grayscale_enabled,
                self.grayscale_available(),
            );
            if let Some(presentation) =
                hotkey_osd_presentation(action, self.config.general.osd_style, outcome)
                && let Some(host) = &self.win32_host
            {
                match presentation {
                    HotkeyOsdPresentation::Toast(text) => {
                        debug!(%text, "Showing OSD toast for hotkey action");
                        host.send_control(Win32Control::ShowToast(text));
                    }
                    HotkeyOsdPresentation::Slider { percent } => {
                        debug!(percent, "Showing slider overlay for hotkey action");
                        host.send_control(Win32Control::ShowSlider { percent });
                    }
                }
            }
        }
    }

    async fn handle_rpc(&mut self, rpc: IncomingRpc) {
        let label = command_operation_label(&rpc.command);
        self.record_operation(label);
        let res = match rpc.command {
            LumosCommand::GetStatus => {
                let backend = Arc::clone(self.hw_runner.backend());
                let pending_custom = self.pending_custom_mhc2_filenames();
                let (now_installed, custom_newly_ready) = tokio::task::spawn_blocking(move || {
                    let bank_installed = backend.refresh_hdr_profiles_installed();
                    let custom_ready = pending_custom
                        .iter()
                        .any(|name| backend.is_mhc2_profile_installed(name));
                    (bank_installed, custom_ready)
                })
                .await
                .unwrap_or((self.last_hdr_profiles_installed, false));
                if self.last_hdr_profiles_installed != now_installed || custom_newly_ready {
                    self.reconcile_monitors(false, false);
                    self.sync_tray_and_events();
                }
                // Smart-lighting (#89): fold in any worker events that
                // arrived since the last reconcile so status is current.
                self.drain_smart_worker_events();
                serde_json::to_value(self.build_status()).map_err(internal_err)
            }
            LumosCommand::GetConfig => serde_json::to_value(&self.config).map_err(internal_err),
            LumosCommand::SetOverride(params) => self.rpc_set_override(params),
            LumosCommand::SetPause(params) => self.rpc_set_pause(params),
            LumosCommand::SetMonitorPause(params) => self.rpc_set_monitor_pause(params),
            LumosCommand::ApplyProfile(params) => self.rpc_apply_profile(params),
            LumosCommand::SetTimedProfile(params) => self.rpc_set_timed_profile(params),
            LumosCommand::ReturnToAuto => self.rpc_return_to_auto(),
            LumosCommand::ResetOffset => self.rpc_reset_offset(),
            LumosCommand::UpdateConfig(params) => self.rpc_update_config(params).await,
            LumosCommand::SetSchedulePreview(params) => self.rpc_set_schedule_preview(params),
            LumosCommand::ClearSchedulePreview => self.rpc_clear_schedule_preview(),
            LumosCommand::SubscribeEvents => Ok(serde_json::json!({ "subscribed": true })),
            LumosCommand::GetContrast(params) => self.rpc_get_contrast(params).await,
            LumosCommand::SetContrast(params) => self.rpc_set_contrast(params),
            LumosCommand::GetInputSource(params) => {
                self.rpc_get_discrete(DiscreteVcpKind::InputSource, &params.monitor_id)
                    .await
            }
            LumosCommand::SetInputSource(params) => {
                self.rpc_set_discrete(
                    DiscreteVcpKind::InputSource,
                    &params.monitor_id,
                    params.value,
                )
                .await
            }
            LumosCommand::GetColorPreset(params) => {
                self.rpc_get_discrete(DiscreteVcpKind::ColorPreset, &params.monitor_id)
                    .await
            }
            LumosCommand::SetColorPreset(params) => {
                self.rpc_set_discrete(
                    DiscreteVcpKind::ColorPreset,
                    &params.monitor_id,
                    params.value,
                )
                .await
            }
            LumosCommand::GetDiagnostics => self.rpc_get_diagnostics().await,
            LumosCommand::GetGenericVcp(params) => self.rpc_get_generic_vcp(params).await,
            LumosCommand::SetGenericVcp(params) => self.rpc_set_generic_vcp(params).await,
            LumosCommand::Rescan => {
                // Existing topology refresh path only (#48): no new probe path.
                self.refresh_topology().await;
                self.rpc_get_diagnostics().await
            }
            LumosCommand::SyncSmartLights => self.rpc_sync_smart_lights(),
            LumosCommand::PairHueBridge(params) => self.rpc_pair_hue_bridge(params).await,
            LumosCommand::ListHueLights(params) => self.rpc_list_hue_lights(params).await,
            LumosCommand::RemoveHueBridge(params) => self.rpc_remove_hue_bridge(params).await,
            LumosCommand::Shutdown => {
                info!("IPC shutdown command received");
                self.begin_shutdown();
                Ok(serde_json::json!({ "shutting_down": true }))
            }
        };

        let _ = rpc.reply.send(res);
    }

    /// Records one bounded operation-log entry for the diagnostics surface.
    /// Display-control behaviour is unaffected (log/copy surface only, #48).
    fn record_operation(&mut self, label: &str) {
        let stamp = self.now().format("%Y-%m-%dT%H:%M:%SZ");
        self.operation_log.push_back(format!("{stamp} {label}"));
        while self.operation_log.len() > OPERATION_LOG_CAPACITY {
            self.operation_log.pop_front();
        }
    }

    /// Assembles the read-only diagnostics report on a blocking worker so
    /// DDC/CI capabilities reads never stall the coordinator loop.
    async fn rpc_get_diagnostics(&self) -> Result<Value, RpcError> {
        let snapshot: Vec<(MonitorInfo, ColorBackendKind)> = self
            .monitors
            .iter()
            .map(|m| (m.info.clone(), m.active_backend))
            .collect();
        let operation_log: Vec<String> = self.operation_log.iter().cloned().collect();
        let backend = Arc::clone(self.hw_runner.backend());
        let config = self.config.clone();
        // Status snapshots are cheap clones; building them here keeps the
        // probe's ALS fields identical to what `get_status` reports.
        let monitor_statuses = self.build_monitor_statuses();
        let als = self.build_als_status();
        let report = tokio::task::spawn_blocking(move || {
            assemble_diagnostics_report(
                &snapshot,
                &monitor_statuses,
                &als,
                &*backend,
                &operation_log,
                &config,
            )
        })
        .await
        .map_err(|err| RpcError {
            code: RPC_INTERNAL_ERROR,
            message: format!("diagnostics probe task failed: {err}"),
            data: None,
        })?;
        serde_json::to_value(&report).map_err(internal_err)
    }

    /// Validates a discrete-verb target (#66) before any hardware access:
    /// unknown monitors, Block-DDC monitors, and (when capabilities have
    /// probed) unreported codes / unenumerated set values all fail here
    /// with zero writes. When capabilities have not probed yet, the
    /// backend re-checks on the worker and its `Unsupported` maps to the
    /// same class of error. Returns the monitor index and the
    /// caps-enumerated valid values (empty when unprobed/bare).
    fn validate_discrete_target(
        &self,
        kind: DiscreteVcpKind,
        monitor_id: &str,
        set_value: Option<u8>,
    ) -> Result<(usize, Vec<u8>), RpcError> {
        let Some(idx) = self.monitors.iter().position(|m| m.info.id.0 == monitor_id) else {
            return Err(invalid_params(format!("unknown monitor_id '{monitor_id}'")));
        };
        if self.config.monitor_block_ddcci(monitor_id) {
            return Err(invalid_params(format!(
                "DDC/CI is blocked for monitor '{monitor_id}'; {} switching is disabled",
                kind.label()
            )));
        }
        let mut valid_values = Vec::new();
        if let Some(caps) = &self.monitors[idx].ddc_capabilities {
            if !caps.reports_code(kind.code()) {
                return Err(invalid_params(format!(
                    "monitor '{monitor_id}' does not report {} (0x{:02X}) in its DDC/CI capabilities",
                    kind.label(),
                    kind.code()
                )));
            }
            valid_values = match kind {
                DiscreteVcpKind::InputSource => caps.input_sources.clone(),
                DiscreteVcpKind::ColorPreset => caps.color_presets.clone(),
            };
            if let Some(value) = set_value
                && !valid_values.contains(&value)
            {
                let listed = valid_values
                    .iter()
                    .map(|v| format!("0x{v:02X}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(invalid_params(format!(
                    "{} value 0x{value:02X} is not reported by monitor '{monitor_id}' (valid: {listed})",
                    kind.label()
                )));
            }
        }
        Ok((idx, valid_values))
    }

    fn discrete_unsupported_error(
        kind: DiscreteVcpKind,
        monitor_id: &str,
        err: DisplayError,
    ) -> RpcError {
        match err {
            DisplayError::Unsupported(_) | DisplayError::MonitorNotFound(_) => {
                invalid_params(format!(
                    "monitor '{monitor_id}' does not support {} over DDC/CI",
                    kind.label()
                ))
            }
            other => internal_err(other),
        }
    }

    /// One-shot discrete read (#66): queued on the hardware worker (never
    /// the coordinator loop), reply awaited per-request. Reads are not
    /// guard-checked (no EEPROM write occurs).
    async fn rpc_get_discrete(
        &mut self,
        kind: DiscreteVcpKind,
        monitor_id: &str,
    ) -> Result<Value, RpcError> {
        let (idx, valid_values) = self.validate_discrete_target(kind, monitor_id, None)?;
        let monitor = self.monitors[idx].info.clone();
        let rx = self.hw_runner.queue_discrete_read(kind, monitor);
        let result = rx
            .await
            .map_err(|_| internal_err("discrete read worker dropped its reply"))?;
        let value =
            result.map_err(|err| Self::discrete_unsupported_error(kind, monitor_id, err))?;
        match kind {
            DiscreteVcpKind::InputSource => {
                self.monitors[idx].current_input_source = Some(value);
            }
            DiscreteVcpKind::ColorPreset => {
                self.monitors[idx].current_color_preset = Some(value);
            }
        }
        self.sync_tray_and_events();
        serde_json::to_value(GetDiscreteVcpResponse {
            monitor_id: monitor_id.to_owned(),
            value,
            label: kind.value_label(value),
            valid_values,
        })
        .map_err(internal_err)
    }

    /// One-shot discrete write (#66): interactive-class, queued on the
    /// hardware worker behind the shared discrete EEPROM floors. Panel
    /// internal only ΓÇö Lumos Kelvin/brightness targets are untouched and
    /// nothing is persisted, so reconcile never re-applies this verb.
    async fn rpc_set_discrete(
        &mut self,
        kind: DiscreteVcpKind,
        monitor_id: &str,
        value: u8,
    ) -> Result<Value, RpcError> {
        let (idx, valid_values) = self.validate_discrete_target(kind, monitor_id, Some(value))?;
        let monitor = self.monitors[idx].info.clone();
        let seq = self.alloc_hw_seq();
        let rx = self.hw_runner.queue_discrete_write(
            seq,
            kind,
            monitor,
            value,
            self.now(),
            true,
            self.config.ddcci.clone(),
        );
        let result = rx
            .await
            .map_err(|_| internal_err("discrete write worker dropped its reply"))?;
        let status =
            result.map_err(|err| Self::discrete_unsupported_error(kind, monitor_id, err))?;
        let (status, attempts) = match status {
            HardwareWriteStatus::Written { attempts } => ("written", Some(attempts)),
            HardwareWriteStatus::SkippedByGuard => ("skipped_by_guard", None),
        };
        if status == "written" {
            match kind {
                DiscreteVcpKind::InputSource => {
                    self.monitors[idx].current_input_source = Some(value);
                }
                DiscreteVcpKind::ColorPreset => {
                    self.monitors[idx].current_color_preset = Some(value);
                }
            }
            self.sync_tray_and_events();
        }
        serde_json::to_value(SetDiscreteVcpResponse {
            monitor_id: monitor_id.to_owned(),
            value,
            label: kind.value_label(value),
            valid_values,
            status: status.to_owned(),
            attempts,
        })
        .map_err(internal_err)
    }

    /// Probes capabilities for monitor `idx` off-loop and caches them on
    /// the runtime (#67 explicit get/set actions; cheap when cached).
    async fn probe_and_cache_ddc_capabilities(&mut self, idx: usize) -> DdcCapabilities {
        let info = self.monitors[idx].info.clone();
        let caps = self.hw_runner.probe_ddc_capabilities(info).await;
        self.monitors[idx].ddc_capabilities = Some(caps.clone());
        self.monitors[idx].info.ddc_capabilities = Some(caps.clone());
        caps
    }

    /// Generic VCP opt-in (#67): a code may only be written when it is
    /// listed in the monitor's `generic_vcp_features` config.
    fn generic_feature_listed(config: &LumosConfig, monitor_id: &str, code: u8) -> bool {
        config
            .monitors
            .get(monitor_id)
            .is_some_and(|c| c.generic_vcp_features.iter().any(|f| f.code == code))
    }

    fn generic_eligibility_error(
        code: u8,
        caps: &DdcCapabilities,
        monitor_id: &str,
    ) -> Option<RpcError> {
        match lumos_core::color_backend::generic_vcp_eligibility(code, caps) {
            lumos_core::color_backend::GenericVcpEligibility::Eligible { .. } => None,
            lumos_core::color_backend::GenericVcpEligibility::ReportedWithoutRange => {
                Some(invalid_params(format!(
                    "monitor '{monitor_id}' reports VCP 0x{code:02X} without a range; percent generic VCP requires a parsed range"
                )))
            }
            lumos_core::color_backend::GenericVcpEligibility::DeniedDedicated => {
                Some(invalid_params(format!(
                    "VCP 0x{code:02X} has a dedicated surface on monitor '{monitor_id}' and is excluded from generic VCP"
                )))
            }
            lumos_core::color_backend::GenericVcpEligibility::NotReported => Some(invalid_params(
                format!("monitor '{monitor_id}' does not report VCP 0x{code:02X}"),
            )),
        }
    }

    /// Live generic VCP read (#67): block-DDC and eligibility gated,
    /// read-only (zero hardware writes).
    async fn rpc_get_generic_vcp(
        &mut self,
        params: GetGenericVcpParams,
    ) -> Result<Value, RpcError> {
        let Some(idx) = self
            .monitors
            .iter()
            .position(|m| m.info.id.0 == params.monitor_id)
        else {
            return Err(invalid_params(format!(
                "unknown monitor_id '{}'",
                params.monitor_id
            )));
        };
        if self.config.monitor_block_ddcci(&params.monitor_id) {
            return Err(invalid_params(format!(
                "DDC/CI is blocked for monitor '{}'",
                params.monitor_id
            )));
        }
        if !self.monitors[idx].info.supports_ddcci {
            return Err(invalid_params(format!(
                "monitor '{}' does not support DDC/CI",
                params.monitor_id
            )));
        }
        let caps = self.probe_and_cache_ddc_capabilities(idx).await;
        if let Some(err) = Self::generic_eligibility_error(params.code, &caps, &params.monitor_id) {
            return Err(err);
        }
        let info = self.monitors[idx].info.clone();
        let read = self
            .hw_runner
            .read_generic_vcp_value(info, params.code)
            .await
            .map_err(|err| RpcError {
                code: RPC_INTERNAL_ERROR,
                message: format!(
                    "generic VCP 0x{:02X} read failed on '{}': {err}",
                    params.code, params.monitor_id
                ),
                data: None,
            })?;
        Ok(serde_json::json!({
            "monitor_id": params.monitor_id,
            "code": params.code,
            "code_hex": lumos_core::color_backend::format_vcp_code(params.code),
            "raw": read.raw,
            "percent": read.percent,
            "min": read.range.min,
            "max": read.range.max,
        }))
    }

    /// Guarded generic VCP write (#67): block-DDC and eligibility gated,
    /// debounced at the Rule 4 floor for interactive commits, then queued
    /// on the hardware worker. Ineligible/blocked monitors write nothing.
    async fn rpc_set_generic_vcp(
        &mut self,
        params: SetGenericVcpParams,
    ) -> Result<Value, RpcError> {
        if params.percent > 100 {
            return Err(invalid_params(format!(
                "percent ({}) must be <= 100",
                params.percent
            )));
        }
        let Some(idx) = self
            .monitors
            .iter()
            .position(|m| m.info.id.0 == params.monitor_id)
        else {
            return Err(invalid_params(format!(
                "unknown monitor_id '{}'",
                params.monitor_id
            )));
        };
        if self.config.monitor_block_ddcci(&params.monitor_id) {
            return Err(invalid_params(format!(
                "DDC/CI is blocked for monitor '{}'",
                params.monitor_id
            )));
        }
        if !self.monitors[idx].info.supports_ddcci {
            return Err(invalid_params(format!(
                "monitor '{}' does not support DDC/CI",
                params.monitor_id
            )));
        }
        // Opt-in enforcement (#67): writes to codes the user never added
        // to this monitor's generic features error with zero writes.
        if !Self::generic_feature_listed(&self.config, &params.monitor_id, params.code) {
            return Err(invalid_params(format!(
                "VCP 0x{:02X} is not a configured generic feature for monitor '{}'",
                params.code, params.monitor_id
            )));
        }
        let caps = self.probe_and_cache_ddc_capabilities(idx).await;
        if let Some(err) = Self::generic_eligibility_error(params.code, &caps, &params.monitor_id) {
            return Err(err);
        }

        let debounce_ms = self
            .config
            .ddcci
            .slider_debounce_ms
            .max(EEPROM_SLIDER_DEBOUNCE_MS_FLOOR);
        let deadline = params
            .interactive
            .then(|| Instant::now() + Duration::from_millis(debounce_ms));
        self.monitors[idx].pending_generic_vcp.insert(
            params.code,
            PendingGenericVcp {
                percent: params.percent,
                is_interactive: params.interactive,
                deadline,
            },
        );
        if deadline.is_none() {
            self.try_queue_pending_generic(idx, params.code);
        }
        Ok(serde_json::json!({
            "monitor_id": params.monitor_id,
            "code": params.code,
            "code_hex": lumos_core::color_backend::format_vcp_code(params.code),
            "percent": params.percent,
            "interactive": params.interactive,
            "queued": true,
            "debounced": deadline.is_some(),
        }))
    }

    /// Applies (or advances) the transient synthetic-time preview (#59).
    /// Validation happens before any mutation: bad values error without
    /// entering preview mode. The preview is gamma/software only â€” the
    /// reconcile preview branch guarantees zero hardware/MHC2/RGB writes â€”
    /// and is never persisted to config.
    fn rpc_set_schedule_preview(
        &mut self,
        params: SetSchedulePreviewParams,
    ) -> Result<Value, RpcError> {
        self.schedule_preview_at = Some(params.at);
        self.reconcile_monitors(false, false);
        self.sync_tray_and_events();
        serde_json::to_value(self.build_status()).map_err(internal_err)
    }

    /// Exits the preview and restores the pre-preview (live) target by
    /// re-resolving through the normal reconcile path (#59).
    fn rpc_clear_schedule_preview(&mut self) -> Result<Value, RpcError> {
        self.clear_schedule_preview();
        self.reconcile_monitors(false, false);
        self.sync_tray_and_events();
        serde_json::to_value(self.build_status()).map_err(internal_err)
    }

    /// Reads one Monitor's live DDC/CI contrast percent (#65) off the
    /// coordinator loop (worker-threaded DDC read via the runner). Blocked
    /// or non-DDC monitors report `supported: false` with no hardware read.
    async fn rpc_get_contrast(&mut self, params: GetContrastParams) -> Result<Value, RpcError> {
        let Some(idx) = self
            .monitors
            .iter()
            .position(|m| m.info.id.0 == params.monitor_id)
        else {
            return Err(invalid_params(format!(
                "unknown monitor_id '{}'",
                params.monitor_id
            )));
        };
        let info = self.monitors[idx].info.clone();
        let block_ddcci = self.config.monitor_block_ddcci(&info.id.0);
        let saved_percent = self
            .config
            .monitors
            .get(&info.id.0)
            .and_then(|c| c.hardware_contrast_percent);
        let range = self.monitors[idx]
            .ddc_capabilities
            .as_ref()
            .and_then(|c| c.contrast);
        let live_percent = if block_ddcci || !info.supports_ddcci {
            None
        } else {
            match self.hw_runner.read_hardware_contrast(info.clone()).await {
                Ok(pct) => {
                    self.monitors[idx].live_contrast_percent = Some(pct.min(100));
                    Some(pct.min(100))
                }
                Err(err) => {
                    debug!(monitor_id = %info.id.0, error = %err, "Live contrast read unavailable");
                    self.monitors[idx].live_contrast_percent
                }
            }
        };
        let supported = range.is_some() || live_percent.is_some();
        Ok(serde_json::json!({
            "monitor_id": info.id.0,
            "percent": live_percent,
            "saved_percent": saved_percent,
            "supported": supported && !block_ddcci,
            "block_ddcci": block_ddcci,
            "range": range.map(|r| serde_json::json!({ "min": r.min, "max": r.max })),
        }))
    }

    /// Sets and saves one Monitor's DDC/CI contrast percent (#65). The
    /// write is queued interactive-class behind the floored debounce on
    /// the hardware worker; unsupported/blocked monitors error with zero
    /// writes. The saved percent is persisted so startup re-applies it.
    fn rpc_set_contrast(&mut self, params: SetContrastParams) -> Result<Value, RpcError> {
        self.clear_schedule_preview();
        if params.percent > 100 {
            return Err(invalid_params(format!(
                "percent ({}) must be <= 100",
                params.percent
            )));
        }
        let Some(idx) = self
            .monitors
            .iter()
            .position(|m| m.info.id.0 == params.monitor_id)
        else {
            return Err(invalid_params(format!(
                "unknown monitor_id '{}'",
                params.monitor_id
            )));
        };
        if self.config.monitor_block_ddcci(&params.monitor_id) {
            return Err(invalid_params(format!(
                "DDC/CI is blocked for monitor '{}'",
                params.monitor_id
            )));
        }
        if let Some(caps) = &self.monitors[idx].ddc_capabilities
            && caps.contrast.is_none()
        {
            return Err(invalid_params(format!(
                "monitor '{}' does not report DDC contrast (0x12)",
                params.monitor_id
            )));
        }
        let friendly_name = self.monitors[idx].info.friendly_name.clone();
        let patch = lumos_core::config_intent::build_monitor_contrast_patch(
            &self.config,
            &params.monitor_id,
            &friendly_name,
            Some(params.percent),
        );
        let new_cfg = apply_config_patch(&self.config, &patch)?;
        if let Err(err) = new_cfg.save_atomic(&self.options.config_path) {
            return Err(RpcError {
                code: RPC_INTERNAL_ERROR,
                message: format!(
                    "failed saving config '{}': {err}",
                    self.options.config_path.display()
                ),
                data: None,
            });
        }
        self.config = new_cfg;

        let debounce_ms = self
            .config
            .ddcci
            .slider_debounce_ms
            .max(EEPROM_SLIDER_DEBOUNCE_MS_FLOOR);
        self.monitors[idx].pending_contrast = Some(PendingContrast {
            percent: params.percent.min(100),
            is_interactive: true,
            deadline: Some(Instant::now() + Duration::from_millis(debounce_ms)),
        });
        Ok(serde_json::json!({
            "monitor_id": params.monitor_id,
            "percent": params.percent.min(100),
            "saved_percent": params.percent.min(100),
            "status": self.build_status(),
            "config": self.config,
        }))
    }

    fn rpc_set_override(&mut self, params: SetOverrideParams) -> Result<Value, RpcError> {
        // Any explicit manual set exits a transient preview first (#59):
        // the manual tier then owns the display, nothing to restore. The
        // helper reconciles the restore now, so validation failures
        // below still leave the live target applied.
        self.clear_schedule_preview();
        if let Some(ref target_id) = params.monitor_id
            && !self.monitors.iter().any(|m| &m.info.id.0 == target_id)
        {
            return Err(invalid_params(format!("unknown monitor_id '{target_id}'")));
        }
        if let Some(k) = params.kelvin
            && !((MIN_KELVIN as u32)..=(MAX_KELVIN as u32)).contains(&k)
        {
            return Err(invalid_params(format!(
                "kelvin ({k}) must be within 1000..=10000"
            )));
        }
        if let Some(sw) = params.sw_brightness
            && (!sw.is_finite() || !(0.1..=1.0).contains(&sw))
        {
            return Err(invalid_params(format!(
                "sw_brightness ({sw}) must be finite and within 0.1..=1.0"
            )));
        }
        if let Some(hw) = params.hw_brightness
            && hw > 100
        {
            return Err(invalid_params(format!(
                "hw_brightness ({hw}) must be <= 100"
            )));
        }

        let now = self.now();
        let utc_offset = (self.options.utc_offset_fn)();
        self.last_schedule_eval = evaluate_schedule(&self.config.schedule, now, utc_offset);
        let next_transition = self.last_schedule_eval.next_event.as_ref().map(|e| e.at);

        self.state_machine.set_override(
            params.monitor_id.as_deref(),
            params.kelvin,
            params.sw_brightness,
            params.hw_brightness,
            next_transition,
        );

        let interactive = InteractiveHwMode::Override {
            target_id: params.monitor_id.as_deref(),
            has_hw_value: params.hw_brightness.is_some(),
            commit_hardware: params.commit_hardware,
        };
        self.reconcile_monitors_inner(false, false, interactive, false, false);
        self.sync_tray_and_events();
        serde_json::to_value(self.build_status()).map_err(internal_err)
    }

    fn rpc_set_pause(&mut self, params: SetPauseParams) -> Result<Value, RpcError> {
        self.clear_schedule_preview();
        let now = self.now();
        let utc_offset = (self.options.utc_offset_fn)();
        self.last_schedule_eval = evaluate_schedule(&self.config.schedule, now, utc_offset);
        self.state_machine
            .set_pause(params.mode, now, &self.last_schedule_eval);

        self.reconcile_monitors(false, false);
        self.sync_tray_and_events();
        serde_json::to_value(self.build_status()).map_err(internal_err)
    }

    /// Per-monitor Pause (#75): unknown monitors error like `set_override`
    /// (`invalid_params`, no mutation); `PauseMode::None` clears only that
    /// Monitor's entry. Runtime-only — never persisted to config.
    fn rpc_set_monitor_pause(&mut self, params: SetMonitorPauseParams) -> Result<Value, RpcError> {
        self.clear_schedule_preview();
        if !self
            .monitors
            .iter()
            .any(|m| m.info.id.0 == params.monitor_id)
        {
            return Err(invalid_params(format!(
                "unknown monitor_id '{}'",
                params.monitor_id
            )));
        }
        let now = self.now();
        let utc_offset = (self.options.utc_offset_fn)();
        self.last_schedule_eval = evaluate_schedule(&self.config.schedule, now, utc_offset);
        self.state_machine.set_monitor_pause(
            &params.monitor_id,
            params.mode,
            now,
            &self.last_schedule_eval,
        );

        self.reconcile_monitors(false, false);
        self.sync_tray_and_events();
        serde_json::to_value(self.build_status()).map_err(internal_err)
    }

    /// Applies a manual-tier Preset Profile activation, shared by the
    /// `apply_profile` RPC and tray Profiles submenu clicks. Unknown names
    /// error without mutating state. Returns the interactive hardware mode
    /// and RGB-gain flag for the caller's reconcile.
    fn activate_manual_profile(
        &mut self,
        name: &str,
    ) -> Result<(InteractiveHwMode<'static>, bool), RpcError> {
        let Some(prof) = self.config.resolve_profile(name) else {
            return Err(invalid_params(format!("unknown profile '{name}'")));
        };

        self.state_machine.apply_profile(name.to_owned());
        let interactive = if prof.hardware_brightness.is_some() {
            InteractiveHwMode::MasterCommit
        } else {
            InteractiveHwMode::None
        };
        Ok((interactive, prof.hardware_rgb_gain.is_some()))
    }

    fn rpc_apply_profile(&mut self, params: ApplyProfileParams) -> Result<Value, RpcError> {
        self.clear_schedule_preview();
        let (interactive, gain_interactive) = self.activate_manual_profile(&params.name)?;

        self.reconcile_monitors_inner(false, false, interactive, gain_interactive, false);
        self.sync_tray_and_events();
        serde_json::to_value(self.build_status()).map_err(internal_err)
    }

    /// Timed profile activation (#58): validates minutes/profile, delegates
    /// to the core setter (absolute floor), then reconciles like a manual
    /// profile activation. Runtime-only â€” never persisted to config.
    fn rpc_set_timed_profile(&mut self, params: SetTimedProfileParams) -> Result<Value, RpcError> {
        // Timed activation is mutating: exit any transient preview first
        // (helper reconciles the restore; the timed reconcile follows).
        self.clear_schedule_preview();
        if !(TIMED_PROFILE_MIN_MINUTES..=TIMED_PROFILE_MAX_MINUTES).contains(&params.minutes) {
            return Err(invalid_params(format!(
                "minutes ({}) must be within {TIMED_PROFILE_MIN_MINUTES}..={TIMED_PROFILE_MAX_MINUTES}",
                params.minutes
            )));
        }
        let Some(prof) = self.config.resolve_profile(&params.name) else {
            return Err(invalid_params(format!("unknown profile '{}'", params.name)));
        };
        let interactive = if prof.hardware_brightness.is_some() {
            InteractiveHwMode::MasterCommit
        } else {
            InteractiveHwMode::None
        };
        let gain_interactive = prof.hardware_rgb_gain.is_some();

        let now = self.now();
        if !self.state_machine.set_timed_profile(
            &self.config,
            params.name.clone(),
            params.minutes,
            now,
        ) {
            warn!(
                profile = %params.name,
                minutes = params.minutes,
                "Timed profile activation rejected by state machine; no-op"
            );
            return Err(invalid_params(format!(
                "unknown profile '{}' or minutes out of range",
                params.name
            )));
        }
        self.reconcile_monitors_inner(false, false, interactive, gain_interactive, false);
        self.sync_tray_and_events();
        serde_json::to_value(self.build_status()).map_err(internal_err)
    }

    fn rpc_return_to_auto(&mut self) -> Result<Value, RpcError> {
        self.clear_schedule_preview();
        let gain_interactive = self
            .state_machine
            .active_profile
            .as_deref()
            .and_then(|name| self.config.resolve_profile(name))
            .is_some_and(|p| p.hardware_rgb_gain.is_some());
        self.state_machine.return_to_auto();
        for mon in &mut self.monitors {
            mon.pending_hw_commit = None;
        }
        self.reconcile_monitors_inner(
            false,
            true,
            InteractiveHwMode::None,
            gain_interactive,
            false,
        );
        self.sync_tray_and_events();
        serde_json::to_value(self.build_status()).map_err(internal_err)
    }

    fn rpc_reset_offset(&mut self) -> Result<Value, RpcError> {
        self.clear_schedule_preview();
        self.state_machine.reset_offset();
        for mon in &mut self.monitors {
            mon.pending_hw_commit = None;
        }
        self.reconcile_monitors_inner(false, true, InteractiveHwMode::None, false, false);
        self.sync_tray_and_events();
        serde_json::to_value(self.build_status()).map_err(internal_err)
    }

    /// `sync_smart_lights` IPC (#89): flags every enabled target for
    /// sync-now on the next policy tick, then reconciles immediately so
    /// the sends go out without waiting for the schedule interval.
    /// Runtime-only; sends nothing itself.
    fn rpc_sync_smart_lights(&mut self) -> Result<Value, RpcError> {
        if !self.config.smart_lighting.enabled {
            return Ok(serde_json::json!({
                "status": "disabled",
                "detail": "smart lighting is disabled; enable [smart_lighting] first",
            }));
        }
        self.smart_pending_sync = true;
        self.reconcile_monitors(false, false);
        self.sync_tray_and_events();
        serde_json::to_value(self.build_status()).map_err(internal_err)
    }

    /// Transport for hue pairing/listing/removal (#90): the injected
    /// factory in tests, production HTTP otherwise. Pairing may run
    /// while smart lighting is disabled; the worker itself stays
    /// structurally absent until enabled.
    fn smart_transport(&self) -> Result<Arc<dyn SmartTransport>, RpcError> {
        production_smart_transport(&self.options.smart_light_transport_fn)
            .ok_or_else(|| internal_err("smart-lighting HTTP transport unavailable"))
    }

    fn hue_lights_json(target: &SmartTargetConfig) -> Value {
        let mut out = Vec::new();
        if let SmartTargetConfig::Hue(t) = target {
            for (id, r) in &t.capabilities {
                let (ct, lo, hi) = match r.capability {
                    SmartLightCapability::ColorTemperature {
                        mirek_min,
                        mirek_max,
                    } => (true, Some(mirek_min), Some(mirek_max)),
                    SmartLightCapability::BrightnessOnly => (false, None, None),
                };
                out.push(serde_json::json!({
                    "id": id,
                    "name": r.name,
                    "type": r.light_type,
                    "modelid": r.modelid,
                    "reachable": r.reachable,
                    "selected": t.lights.iter().any(|l| l.enabled && &l.id == id),
                    "color_temperature_capable": ct,
                    "mirek_min": lo,
                    "mirek_max": hi,
                }));
            }
        }
        Value::Array(out)
    }

    /// pair_hue_bridge IPC (#90): manual Bridge address, link-button
    /// window polling, token persisted only in the local config.
    /// Failure/timeout surfaces an error and stores no token.
    async fn rpc_pair_hue_bridge(
        &mut self,
        params: PairHueBridgeParams,
    ) -> Result<Value, RpcError> {
        let target_name = params.target.trim().to_string();
        let host = params.host.trim().to_string();
        if target_name.is_empty() {
            return Err(invalid_params(
                "pair_hue_bridge target cannot be empty".to_string(),
            ));
        }
        if !is_local_endpoint_host(&host) {
            return Err(invalid_params(format!(
                "pair_hue_bridge host '{host}' must be a local destination"
            )));
        }
        if let Some(existing) = self.config.smart_lighting.targets.get(&target_name)
            && !matches!(existing, SmartTargetConfig::Hue(_))
        {
            return Err(invalid_params(format!(
                "smart-lighting target '{target_name}' already exists and is not a hue bridge"
            )));
        }
        let transport = self.smart_transport()?;
        let now_fn = Arc::clone(&self.options.smart_light_now_fn);
        let token = pair_hue_bridge(
            transport.as_ref(),
            &host,
            HUE_PAIR_LINK_BUTTON_WINDOW,
            HUE_PAIR_POLL_INTERVAL,
            now_fn.as_ref(),
        )
        .await
        .map_err(|e| RpcError {
            code: RPC_INTERNAL_ERROR,
            message: e.message,
            data: None,
        })?;

        let mut new_cfg = self.config.clone();
        // Re-pairing keeps the existing inclusion selection/options; a
        // first pairing starts with an empty selection (nothing is
        // addressed until the user positively selects lights).
        let entry = new_cfg
            .smart_lighting
            .targets
            .entry(target_name.clone())
            .or_insert_with(|| {
                SmartTargetConfig::Hue(HueTargetConfig {
                    name: target_name.clone(),
                    host: host.clone(),
                    api_user_token: String::new(),
                    lights: Vec::new(),
                    enabled: true,
                    capabilities: BTreeMap::new(),
                })
            });
        let mut list_error: Option<String> = None;
        let SmartTargetConfig::Hue(t) = entry else {
            unreachable!("non-hue target rejected above");
        };
        t.host = host.clone();
        t.api_user_token = token.clone();
        // Capture capability facts right after pairing (#90); a failed
        // listing keeps the token and surfaces the error in the reply.
        match list_hue_lights(transport.as_ref(), &host, &token).await {
            Ok(lights) => t.capabilities = lights,
            Err(err) => list_error = Some(err.message),
        }
        let lights_json = Self::hue_lights_json(entry);
        new_cfg
            .save_atomic(&self.options.config_path)
            .map_err(|err| RpcError {
                code: RPC_INTERNAL_ERROR,
                message: format!(
                    "failed saving config '{}': {err}",
                    self.options.config_path.display()
                ),
                data: None,
            })?;
        self.config = new_cfg;
        self.update_smart_light_worker();
        self.sync_tray_and_events();
        Ok(serde_json::json!({
            "target": target_name,
            "host": host,
            "paired": true,
            "lights": lights_json,
            "list_error": list_error,
        }))
    }

    /// list_hue_lights IPC (#90): refreshes runtime capability facts
    /// for a paired Bridge and reports them (never persisted config).
    async fn rpc_list_hue_lights(
        &mut self,
        params: ListHueLightsParams,
    ) -> Result<Value, RpcError> {
        let target_name = params.target.trim().to_string();
        let (host, token) = match self.config.smart_lighting.targets.get(&target_name) {
            Some(SmartTargetConfig::Hue(t)) => (t.host.clone(), t.api_user_token.clone()),
            Some(_) => {
                return Err(invalid_params(format!(
                    "smart-lighting target '{target_name}' is not a hue bridge"
                )));
            }
            None => {
                return Err(invalid_params(format!(
                    "smart-lighting target '{target_name}' not found"
                )));
            }
        };
        if token.trim().is_empty() {
            return Err(invalid_params(format!(
                "hue target '{target_name}' is not paired"
            )));
        }
        let transport = self.smart_transport()?;
        let lights = list_hue_lights(transport.as_ref(), &host, &token)
            .await
            .map_err(|e| RpcError {
                code: RPC_INTERNAL_ERROR,
                message: e.message,
                data: None,
            })?;
        if let Some(SmartTargetConfig::Hue(t)) =
            self.config.smart_lighting.targets.get_mut(&target_name)
        {
            t.capabilities = lights;
        }
        self.update_smart_light_worker();
        let target = self
            .config
            .smart_lighting
            .targets
            .get(&target_name)
            .cloned()
            .unwrap_or_else(|| SmartTargetConfig::Hue(HueTargetConfig::default()));
        Ok(serde_json::json!({
            "target": target_name,
            "lights": Self::hue_lights_json(&target),
        }))
    }

    /// remove_hue_bridge IPC (#90): best-effort bridge-side user
    /// deletion, then local token removal via config. Sends no light
    /// off-state: lights are left exactly as they are.
    async fn rpc_remove_hue_bridge(
        &mut self,
        params: RemoveHueBridgeParams,
    ) -> Result<Value, RpcError> {
        let target_name = params.target.trim().to_string();
        let (host, token) = match self.config.smart_lighting.targets.get(&target_name) {
            Some(SmartTargetConfig::Hue(t)) => (t.host.clone(), t.api_user_token.clone()),
            Some(_) => {
                return Err(invalid_params(format!(
                    "smart-lighting target '{target_name}' is not a hue bridge"
                )));
            }
            None => {
                return Err(invalid_params(format!(
                    "smart-lighting target '{target_name}' not found"
                )));
            }
        };
        let bridge_deleted = self.delete_hue_users(vec![(host, token)]).await;
        let mut new_cfg = self.config.clone();
        new_cfg.smart_lighting.targets.remove(&target_name);
        new_cfg
            .save_atomic(&self.options.config_path)
            .map_err(|err| RpcError {
                code: RPC_INTERNAL_ERROR,
                message: format!(
                    "failed saving config '{}': {err}",
                    self.options.config_path.display()
                ),
                data: None,
            })?;
        self.config = new_cfg;
        self.smart_policy = SmartLightingPolicy::new();
        self.update_smart_light_worker();
        self.sync_tray_and_events();
        Ok(serde_json::json!({
            "target": target_name,
            "removed": true,
            "bridge_user_deleted": bridge_deleted,
        }))
    }

    /// Best-effort bridge-side user deletion for removed Hue targets
    /// (#90). Returns true only when every deletion succeeded; errors
    /// are logged (never surfaced as secrets) and never block removal.
    async fn delete_hue_users(&self, removed: Vec<(String, String)>) -> bool {
        if removed.is_empty() {
            return true;
        }
        let transport = match self.smart_transport() {
            Ok(t) => t,
            Err(err) => {
                warn!(error = %err.message, "hue bridge user deletion skipped: no transport");
                return false;
            }
        };
        let mut all_ok = true;
        for (host, token) in &removed {
            match delete_hue_bridge_user(transport.as_ref(), host, token).await {
                Ok(()) => {}
                Err(err) => {
                    all_ok = false;
                    warn!(host = %host, error = %err.message, "hue bridge user deletion failed (best-effort)");
                }
            }
        }
        all_ok
    }

    /// Keeps the daemon-owned smart-lighting worker in step with config
    /// (#89): spawns it when `[smart_lighting] enabled` flips on or the
    /// section changes, shuts it down (sending nothing) when disabled or
    /// removed. The pure policy resets on every respawn so a fresh worker
    /// re-evaluates all targets from scratch.
    fn update_smart_light_worker(&mut self) {
        let sl = &self.config.smart_lighting;
        let changed = self
            .smart_light_worker
            .as_ref()
            .is_some_and(|w| *w.config_snapshot() != *sl);
        if sl.enabled {
            if self.smart_light_worker.is_none() || changed {
                if let Some(old) = self.smart_light_worker.take() {
                    old.shutdown();
                }
                self.smart_policy = SmartLightingPolicy::new();
                self.smart_pending_sync = false;
                self.smart_target_status.clear();
                self.smart_in_flight.clear();
                match production_smart_transport(&self.options.smart_light_transport_fn) {
                    Some(transport) => {
                        let now_fn = Arc::clone(&self.options.smart_light_now_fn);
                        let (worker, events) =
                            spawn_smart_light_worker(sl.clone(), transport, now_fn);
                        self.smart_light_worker = Some(worker);
                        self.smart_worker_events = events;
                        info!("smart-lighting worker started");
                    }
                    None => {
                        // Transport builder failed: worker stays absent
                        // (structured warn already logged); the next
                        // config change retries.
                        self.smart_worker_events = dead_smart_events();
                    }
                }
            }
        } else if let Some(old) = self.smart_light_worker.take() {
            // Disable: worker exits without sending anything.
            old.shutdown();
            self.smart_policy = SmartLightingPolicy::new();
            self.smart_pending_sync = false;
            self.smart_target_status.clear();
            self.smart_in_flight.clear();
            info!("smart-lighting worker stopped (disabled)");
        }
    }

    /// One smart-lighting policy tick per reconcile (#89): resolves the
    /// Master target once, evaluates every configured target through the
    /// pure core policy, and hands `WouldSend` decisions to the worker as
    /// coalesced jobs. `sync_smart_lights` sets `smart_pending_sync`,
    /// which marks every enabled target sync-now for this tick.
    fn tick_smart_lighting(&mut self, now: chrono::DateTime<chrono::Utc>, utc_offset: i32) {
        let sl = &self.config.smart_lighting;
        if !sl.enabled || sl.targets.is_empty() {
            return;
        }
        let sync_now: Vec<String> = if self.smart_pending_sync {
            self.smart_pending_sync = false;
            sl.targets
                .iter()
                .filter(|(_, t)| t.enabled())
                .map(|(name, _)| name.clone())
                .collect()
        } else {
            Vec::new()
        };

        let (eval, resolved) = self.state_machine.resolve_monitor(
            lumos_core::smart_lighting::MASTER_MONITOR_ID,
            &self.config,
            now,
            utc_offset,
        );
        let outcome = self.smart_policy.tick_with_master(
            &self.config,
            now,
            eval.phase,
            &resolved.target,
            &sync_now,
        );

        if let Some(worker) = &self.smart_light_worker {
            for decision in outcome.decisions {
                if matches!(decision.decision, SmartSendDecision::WouldSend(_))
                    && self.smart_in_flight.insert(decision.target.clone())
                {
                    let _ = worker
                        .commands
                        .try_send(SmartWorkerCommand::Send(SmartSendJob {
                            target: decision.target,
                            desired: decision.desired,
                            phase: outcome.evaluation_phase,
                            skip_lights: decision.backed_off_lights,
                        }));
                }
            }
        }
    }

    /// Drains worker events: `SendOutcome` feeds policy `record_send`
    /// (only on success, with per-light sent states); `Status` refreshes
    /// the secret-free per-target snapshot for `DaemonStatus`;
    /// `ManualChangeBackoff` (#91) stamps the diverged light's policy
    /// back-off so subsequent ticks suppress its sends.
    fn drain_smart_worker_events(&mut self) {
        while let Ok(ev) = self.smart_worker_events.try_recv() {
            self.handle_smart_worker_event(ev);
        }
    }

    fn handle_smart_worker_event(&mut self, ev: SmartWorkerEvent) {
        match ev {
            SmartWorkerEvent::SendOutcome {
                target,
                desired,
                // light_states is recomputed below against current config;
                // the worker's copy is advisory only.
                light_states: _,
                skip_lights,
                result,
            } => {
                self.smart_in_flight.remove(&target);
                if result.is_ok()
                    && let Some(t) = self.config.smart_lighting.targets.get(&target)
                {
                    // Recompute sent states against the CURRENT config so
                    // capability/dusk facts stay truthful (#90), excluding
                    // lights skipped for back-off (#91) so their standing
                    // back-off survives a sibling's send. The send instant
                    // comes from the injected smart-light clock seam (#89).
                    let caps = t.hue_capabilities();
                    let mut states = sent_states_for_target(t, &desired, &caps);
                    states.retain(|id, _| !skip_lights.contains(id));
                    let now = (self.options.smart_light_now_fn)();
                    self.smart_policy
                        .record_send(&target, &desired, states, now);
                }
            }
            SmartWorkerEvent::Status(status) => {
                self.smart_target_status = status.targets;
            }
            SmartWorkerEvent::ManualChangeBackoff {
                target,
                light_id,
                until,
                ..
            } => {
                // Record the manual-change back-off into the pure policy
                // runtime (#91): subsequent ticks suppress sends to this
                // light until expiry, sync-now, or a recalibrating send.
                // Status/reason already ride the worker's Status event.
                if let Some(runtime) = self.smart_policy.runtime_mut(&target)
                    && let Some(state) = runtime.lights.get_mut(&light_id)
                {
                    apply_poll_outcome(state, SmartPollOutcome::Diverged { until });
                }
            }
        }
    }

    async fn rpc_update_config(&mut self, params: UpdateConfigParams) -> Result<Value, RpcError> {
        // Editing settings exits any transient preview first (#59): the
        // edit then applies to the live target, never the synthetic one.
        // The helper's reconcile guarantees validation/save failures
        // below still restore the live target in the same handling.
        self.clear_schedule_preview();
        let gain_interactive = patch_touches_rgb_gain(&params.patch);
        let contrast_interactive = patch_touches_contrast(&params.patch);
        let new_cfg = apply_config_patch(&self.config, &params.patch)?;
        if let Err(err) = new_cfg.save_atomic(&self.options.config_path) {
            return Err(RpcError {
                code: RPC_INTERNAL_ERROR,
                message: format!(
                    "failed saving config '{}': {err}",
                    self.options.config_path.display()
                ),
                data: None,
            });
        }

        if new_cfg.general.autostart != self.config.general.autostart
            && self.options.sync_autostart
            && let Err(err) = lumos_win32::autostart::sync_autostart(new_cfg.general.autostart)
        {
            warn!(error = %err, "Failed updating HKCU Run autostart key");
        }

        if new_cfg.hotkeys != self.config.hotkeys {
            clear_changed_hotkey_errors(
                &self.config.hotkeys,
                &new_cfg.hotkeys,
                &mut self.hotkey_errors,
            );
            if let Some(host) = &self.win32_host {
                host.send_control(Win32Control::UpdateHotkeys(new_cfg.hotkeys.clone()));
            }
        }

        if new_cfg.ddcci != self.config.ddcci {
            self.hw_runner
                .backend()
                .update_ddcci_config(new_cfg.ddcci.clone());
        }

        for (id, next_mon) in &new_cfg.monitors {
            let was_synced = self
                .config
                .monitors
                .get(id)
                .is_none_or(|m| m.sync_with_master);
            if !was_synced && next_mon.sync_with_master {
                self.state_machine.monitor_overrides.remove(id);
                if let Some(mon) = self.monitors.iter_mut().find(|m| &m.info.id.0 == id) {
                    mon.pending_hw_commit = None;
                }
            }
        }

        if let Some(active) = &self.state_machine.active_profile
            && new_cfg.resolve_profile(active).is_none()
        {
            self.state_machine.active_profile = None;
        }

        // A deleted/renamed timed-profile target must not resurrect (#58,
        // mirroring the active_profile stale-name guard above).
        if let Some(timed) = &self.state_machine.timed_profile
            && new_cfg.resolve_profile(&timed.name).is_none()
        {
            self.state_machine.timed_profile = None;
        }

        // Hue targets removed by this patch lose their local token with
        // the config above; attempt best-effort bridge-side user
        // deletion for each (#90). No light off-send is issued.
        let removed_hue: Vec<(String, String)> = self
            .config
            .smart_lighting
            .targets
            .iter()
            .filter_map(|(name, old)| match old {
                SmartTargetConfig::Hue(t)
                    if !t.api_user_token.trim().is_empty()
                        && !matches!(
                            new_cfg.smart_lighting.targets.get(name),
                            Some(SmartTargetConfig::Hue(_))
                        ) =>
                {
                    Some((t.host.clone(), t.api_user_token.clone()))
                }
                _ => None,
            })
            .collect();
        self.config = new_cfg;
        if !removed_hue.is_empty() {
            self.delete_hue_users(removed_hue).await;
        }
        // Brightness VCP remap (#67): re-push overrides so edited monitors
        // route brightness reads/writes through the new code immediately.
        Self::push_brightness_vcp_overrides(self.hw_runner.backend(), &self.config);
        self.reconcile_monitors_inner(
            true,
            true,
            InteractiveHwMode::None,
            gain_interactive,
            contrast_interactive,
        );
        self.sync_tray_and_events();

        Ok(serde_json::json!({
            "status": self.build_status(),
            "config": self.config,
        }))
    }

    fn pending_custom_mhc2_filenames(&self) -> Vec<String> {
        self.monitors
            .iter()
            .filter_map(|m| {
                let backend_override = self
                    .config
                    .monitors
                    .get(&m.info.id.0)
                    .map_or(BackendOverride::Auto, |c| c.backend_override);
                if select_backend(&m.info, backend_override, true, false) != ColorBackendKind::Mhc2
                    || m.resolved.source == OverrideSource::MonitorDisabled
                    || m.resolved.source == OverrideSource::SkipAutoApply
                    || m.resolved.source == OverrideSource::Excluded
                    || is_neutral_pause_or_exit(&m.resolved.source)
                {
                    return None;
                }
                let custom = custom_mhc2_key_if_divergent(&m.resolved.target)?;
                if m.mhc2_active && m.last_mhc2_target == Some(Mhc2Target::Custom(custom)) {
                    None
                } else {
                    Some(custom.filename())
                }
            })
            .collect()
    }

    fn build_monitor_statuses(&self) -> Vec<MonitorStatus> {
        let now = self.now();
        self.monitors
            .iter()
            .map(|m| {
                let cur = m.transition.current();
                let mon_cfg = self.config.monitors.get(&m.info.id.0);
                MonitorStatus {
                    id: m.info.id.0.clone(),
                    // Rename precedence (#49): user display_name > live
                    // friendly > saved label > Monitor ID (EDID fallback).
                    friendly_name: mon_cfg.map_or_else(
                        || {
                            MonitorConfig::default()
                                .effective_display_name(&m.info.friendly_name, &m.info.id.0)
                        },
                        |c| c.effective_display_name(&m.info.friendly_name, &m.info.id.0),
                    ),
                    is_primary: m.info.is_primary,
                    hdr_active: m.info.hdr_active,
                    acm_active: m.info.acm_active,
                    supports_ddcci: m.info.supports_ddcci,
                    supports_wmi_brightness: m.info.supports_wmi_brightness,
                    current_kelvin: cur.kelvin.round().clamp(MIN_KELVIN, MAX_KELVIN) as u32,
                    software_brightness: cur.sw_brightness,
                    // Status percent is backend (mapped) space (#68); the
                    // resolved fallback is input-space, so map it here.
                    hardware_brightness: m.last_hw_brightness.or_else(|| {
                        m.resolved
                            .target
                            .hw_brightness
                            .map(|pct| self.mapped_hw_percent(&m.info.id.0, pct))
                    }),
                    override_source: m.resolved.source.clone(),
                    rgb_gain_capabilities: m.rgb_gain_capabilities,
                    ddc_capabilities: m.ddc_capabilities.clone(),
                    hardware_contrast_percent: m.last_applied_contrast.or(m.live_contrast_percent),
                    input_source: m.current_input_source,
                    color_preset: m.current_color_preset,
                    active_backend: m.active_backend,
                    hidden: mon_cfg.is_some_and(|c| c.hidden),
                    connection_type: self
                        .hw_runner
                        .backend()
                        .connection_type(&m.info)
                        .unwrap_or_default(),
                    bounds: MonitorBounds {
                        left: m.info.bounds.left,
                        top: m.info.bounds.top,
                        right: m.info.bounds.right,
                        bottom: m.info.bounds.bottom,
                    },
                    generic_vcp_features: mon_cfg
                        .map(|c| c.generic_vcp_features.clone())
                        .unwrap_or_default(),
                    generic_vcp_values: m
                        .last_applied_generic_vcp
                        .iter()
                        .map(|(code, percent)| lumos_core::ipc::GenericVcpStatusValue {
                            code: *code,
                            percent: *percent,
                        })
                        .collect(),
                    brightness_vcp: mon_cfg.and_then(|c| c.brightness_vcp),
                    pause_remaining_secs: self
                        .state_machine
                        .monitor_pause_remaining_secs(&m.info.id.0, now),
                    als_active: m.resolved.source == OverrideSource::AmbientLight,
                    als_mapped_percent: self.als_mapped_percent_for(m),
                }
            })
            .collect()
    }

    fn build_status(&self) -> DaemonStatus {
        let now = self.now();
        let monitors = self.build_monitor_statuses();
        let active_source = if let Some(primary) = monitors
            .iter()
            .find(|m| m.is_primary)
            .or_else(|| monitors.first())
        {
            primary.override_source.clone()
        } else if self.state_machine.exiting {
            OverrideSource::SystemExit
        } else if self.state_machine.pause.is_some() {
            OverrideSource::ManualPause
        } else if let Some(timed) = &self.state_machine.timed_profile {
            OverrideSource::TimedProfile {
                name: timed.name.clone(),
            }
        } else if let Some(prof) = &self.state_machine.active_profile {
            OverrideSource::ManualProfile { name: prof.clone() }
        } else if self.state_machine.master_override.is_some() {
            OverrideSource::ManualInteractive
        } else {
            OverrideSource::Scheduled
        };

        let pause_remaining_secs = self.state_machine.pause.as_ref().and_then(|p| {
            p.expires_at
                .map(|exp| u64::try_from((exp - now).num_seconds().max(0)).unwrap_or(0))
        });
        let timed_profile_name = self
            .state_machine
            .timed_profile
            .as_ref()
            .map(|t| t.name.clone());
        let timed_profile_remaining_secs = self
            .state_machine
            .timed_profile
            .as_ref()
            .map(|t| u64::try_from((t.expires_at - now).num_seconds().max(0)).unwrap_or(0));

        DaemonStatus {
            version: env!("CARGO_PKG_VERSION").to_string(),
            active_source,
            solar_phase: self.last_schedule_eval.phase,
            next_event: self.last_schedule_eval.next_event.clone(),
            pause_remaining_secs,
            timed_profile_name,
            timed_profile_remaining_secs,
            extended_gamma_unlocked: self.hw_runner.backend().is_extended_gamma_unlocked(),
            hdr_profiles_installed: self.hw_runner.backend().are_hdr_profiles_installed(),
            hotkey_errors: self.hotkey_errors.clone(),
            has_manual_offset: self.state_machine.has_manual_offset(),
            schedule_preview_active: self.schedule_preview_at.is_some(),
            grayscale_enabled: self.config.general.grayscale_enabled,
            smart_lighting: lumos_core::ipc::SmartLightingStatus {
                enabled: self.config.smart_lighting.enabled,
                targets: self.smart_target_status.clone(),
            },
            als: Some(self.build_als_status()),
            monitors,
        }
    }

    fn build_tray_state(&self) -> TrayStateUpdate {
        let pause_mode = self
            .state_machine
            .pause
            .as_ref()
            .map_or(PauseMode::None, |p| p.mode);
        let is_manual_override = self.state_machine.active_profile.is_some()
            || self.state_machine.timed_profile.is_some()
            || self.state_machine.master_override.is_some()
            || !self.state_machine.monitor_overrides.is_empty();

        let status = self.build_status();
        let kelvin_str = status
            .monitors
            .iter()
            .find(|m| m.is_primary)
            .or_else(|| status.monitors.first())
            .map_or_else(
                || format!("{}K", self.last_schedule_eval.kelvin.round() as u32),
                |m| format!("{}K", m.current_kelvin),
            );
        let tooltip = if pause_mode != PauseMode::None {
            match status.pause_remaining_secs {
                Some(secs) => {
                    let mins = secs.div_ceil(60);
                    format!("Lumos â€” Paused ({mins}m left)")
                }
                None => "Lumos â€” Paused".to_string(),
            }
        } else {
            format!("Lumos â€” {kelvin_str} ({})", status.active_source.label())
        };

        TrayStateUpdate {
            tooltip,
            pause_mode,
            is_manual_override,
            pinned_profiles: self.config.pinned_profile_names(),
            active_profile: self.state_machine.active_profile.clone().or_else(|| {
                self.state_machine
                    .timed_profile
                    .as_ref()
                    .map(|t| t.name.clone())
            }),
        }
    }

    fn sync_tray_and_events(&mut self) {
        let tray_state = self.build_tray_state();
        if self.last_tray_state.as_ref() != Some(&tray_state) {
            if let Some(host) = &self.win32_host {
                host.send_control(Win32Control::UpdateTray(tray_state.clone()));
            }
            self.last_tray_state = Some(tray_state);
        }

        let status = self.build_status();
        if self.last_broadcast_status.as_ref() != Some(&status) {
            self.last_broadcast_status = Some(status.clone());
            let _ = self
                .events_tx
                .send(DaemonEvent::StateChanged(Box::new(status)));
        }
    }
}

/// Interactive write modes for a manual Preset Profile activation
/// (Master-level hardware commit + RGB-gain interactivity), shared by the
/// RPC and hotkey activation paths.
fn profile_activation_interactive(prof: &ProfileConfig) -> (InteractiveHwMode<'static>, bool) {
    let interactive = if prof.hardware_brightness.is_some() {
        InteractiveHwMode::MasterCommit
    } else {
        InteractiveHwMode::None
    };
    (interactive, prof.hardware_rgb_gain.is_some())
}

/// Grayscale availability for the hotkey scope (#73), mirroring the
/// Flyout `resolve_grayscale_control` "All" pool logic: monitors that
/// sync with master form the pool (all monitors when none sync), and
/// grayscale is available iff at least one pool monitor routes to GDI.
/// Pure over (Monitor ID, backend decision) pairs so the HDR-only case
/// is unit-testable at this seam.
fn grayscale_available_in_scope(
    monitors: &[(String, ColorBackendKind)],
    config: Option<&LumosConfig>,
) -> bool {
    let synced: Vec<&(String, ColorBackendKind)> = monitors
        .iter()
        .filter(|(id, _)| {
            config
                .and_then(|c| c.monitors.get(id))
                .is_none_or(|m| m.sync_with_master)
        })
        .collect();
    let pool: Vec<&(String, ColorBackendKind)> = if synced.is_empty() {
        monitors.iter().collect()
    } else {
        synced
    };
    pool.iter().any(|(_, kind)| *kind == ColorBackendKind::Gdi)
}

/// Pure OSD Toast decision: which outcome (if any) a hotkey action produced,
/// by comparing primary-monitor snapshots from before/after the action.
/// `grayscale_available` gates the ToggleGrayscale "on" claim (#73): with
/// no GDI monitor in scope the outcome is `GrayscaleUnavailable`, never a
/// false "on" (toggling off still honestly reports "off").
fn hotkey_osd_outcome(
    action: HotkeyAction,
    before: (u32, u8),
    after: (u32, u8),
    paused_after: bool,
    grayscale_after: bool,
    grayscale_available: bool,
) -> Option<HotkeyOsdOutcome> {
    match action {
        HotkeyAction::TogglePause => Some(if paused_after {
            HotkeyOsdOutcome::Paused
        } else {
            HotkeyOsdOutcome::Resumed { kelvin: after.0 }
        }),
        HotkeyAction::TempWarmer | HotkeyAction::TempCooler => {
            (after.0 != before.0).then_some(HotkeyOsdOutcome::Temperature { kelvin: after.0 })
        }
        HotkeyAction::BrightnessUp | HotkeyAction::BrightnessDown => {
            (after.1 != before.1).then_some(HotkeyOsdOutcome::Brightness { percent: after.1 })
        }
        HotkeyAction::ResetOffset => (after != before).then_some(HotkeyOsdOutcome::ResetOffset),
        HotkeyAction::QuickProfileCycle | HotkeyAction::ActivateProfile => {
            if after.0 != before.0 {
                Some(HotkeyOsdOutcome::Temperature { kelvin: after.0 })
            } else if after.1 != before.1 {
                Some(HotkeyOsdOutcome::Brightness { percent: after.1 })
            } else {
                None
            }
        }
        HotkeyAction::ToggleWindow => None,
        HotkeyAction::TurnOffDisplays => None,
        HotkeyAction::ToggleGrayscale => Some(if grayscale_after && !grayscale_available {
            HotkeyOsdOutcome::GrayscaleUnavailable
        } else {
            HotkeyOsdOutcome::Grayscale {
                enabled: grayscale_after,
            }
        }),
    }
}

/// Chosen hotkey OSD presentation (#78): a text toast, or the slider
/// overlay carrying a clamped brightness percent.
#[derive(Debug, Clone, PartialEq, Eq)]
enum HotkeyOsdPresentation {
    Toast(String),
    Slider { percent: u8 },
}

/// Pure presentation choice for a hotkey OSD outcome: brightness hotkey
/// actions (`BrightnessUp`/`BrightnessDown`) present the slider overlay
/// when `general.osd_style` is `Slider`; every other action — including
/// profile actions whose outcome happens to be a brightness change —
/// keeps the text toast. `None` outcomes present nothing.
fn hotkey_osd_presentation(
    action: HotkeyAction,
    style: OsdStyle,
    outcome: Option<HotkeyOsdOutcome>,
) -> Option<HotkeyOsdPresentation> {
    let outcome = outcome?;
    if style == OsdStyle::Slider
        && matches!(
            action,
            HotkeyAction::BrightnessUp | HotkeyAction::BrightnessDown
        )
        && let HotkeyOsdOutcome::Brightness { percent } = outcome
    {
        return Some(HotkeyOsdPresentation::Slider {
            percent: percent.min(100),
        });
    }
    Some(HotkeyOsdPresentation::Toast(format_hotkey_osd_text(
        outcome,
    )))
}

/// Whether a JSON Merge Patch mentions `key` anywhere.
fn patch_mentions_key(value: &Value, key: &str) -> bool {
    match value {
        Value::Object(map) => map
            .iter()
            .any(|(k, val)| k == key || patch_mentions_key(val, key)),
        Value::Array(items) => items.iter().any(|v| patch_mentions_key(v, key)),
        _ => false,
    }
}

/// Whether a JSON Merge Patch mentions `hardware_rgb_gain` anywhere
/// (Monitor or Preset Profile direct sets classify as interactive).
fn patch_touches_rgb_gain(value: &Value) -> bool {
    patch_mentions_key(value, "hardware_rgb_gain")
}

/// Whether a JSON Merge Patch mentions `hardware_contrast_percent`
/// anywhere (a direct Displays/CLI contrast set classifies as interactive).
fn patch_touches_contrast(value: &Value) -> bool {
    patch_mentions_key(value, "hardware_contrast_percent")
}

fn clear_changed_hotkey_errors(
    prev: &lumos_core::config::HotkeysConfig,
    next: &lumos_core::config::HotkeysConfig,
    errors: &mut BTreeMap<String, String>,
) {
    for action in HotkeyAction::ALL {
        if action.binding_in(prev).trim() != action.binding_in(next).trim() {
            errors.remove(action.config_key());
        }
    }
}

/// Adapts MonitorInfo + BackendOverride into the lumos-core Color Backend
/// selection module. `mhc2_available = true` probes the MHC2 route intent.
fn select_backend(
    info: &MonitorInfo,
    backend_override: BackendOverride,
    mhc2_available: bool,
    monitor_disabled: bool,
) -> ColorBackendKind {
    select_color_backend(ColorBackendFacts {
        hdr_active: info.hdr_active,
        acm_active: info.acm_active,
        backend_override,
        mhc2_available,
        monitor_disabled,
    })
}

fn is_neutral_pause_or_exit(source: &OverrideSource) -> bool {
    matches!(
        source,
        OverrideSource::SystemExit
            | OverrideSource::ManualPause
            | OverrideSource::MonitorPause
            | OverrideSource::RemoteSessionPause
            | OverrideSource::FullscreenPause { .. }
            | OverrideSource::AppRule {
                profile_name: None,
                ..
            }
    )
}

fn custom_mhc2_key_if_divergent(target: &TargetDisplayState) -> Option<CustomMhc2Key> {
    let expected_rgb = kelvin_to_rgb(target.kelvin);
    let max_diff = (0..3)
        .map(|i| (target.rgb_multiplier[i] - expected_rgb[i]).abs())
        .fold(0.0f32, f32::max);
    if max_diff > 0.002 {
        Some(CustomMhc2Key::from_state(
            target.rgb_multiplier,
            target.sw_brightness,
        ))
    } else {
        None
    }
}

fn resolve_mhc2_target(
    target: &TargetDisplayState,
    hdr_profiles_installed: bool,
    backend: &dyn DisplayBackend,
) -> Option<Mhc2Target> {
    if let Some(custom) = custom_mhc2_key_if_divergent(target)
        && backend.is_mhc2_profile_installed(&custom.filename())
    {
        return Some(Mhc2Target::Custom(custom));
    }
    if hdr_profiles_installed {
        Some(Mhc2Target::Bank(QuantizedMhc2Key::from_state(
            target.kelvin,
            target.sw_brightness,
        )))
    } else {
        None
    }
}

fn make_watchdog_interval(secs: u64) -> Interval {
    let period = Duration::from_secs(secs.max(1));
    let mut interval = tokio::time::interval_at(Instant::now() + period, period);
    interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
    interval
}

async fn sleep_until_opt(deadline: Option<Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending::<()>().await,
    }
}

fn invalid_params(msg: String) -> RpcError {
    RpcError {
        code: RPC_INVALID_PARAMS,
        message: msg,
        data: None,
    }
}

fn internal_err(err: impl std::fmt::Display) -> RpcError {
    RpcError {
        code: RPC_INTERNAL_ERROR,
        message: err.to_string(),
        data: None,
    }
}

#[cfg(all(test, windows))]
mod tests {
    use chrono::TimeZone as _;
    use lumos_core::color::{GammaRamp, build_gamma_ramp, kelvin_to_rgb};
    use lumos_core::config::{AppRule, AppRuleAction, MonitorConfig, ScheduleMode};
    use lumos_core::ipc::{
        GetColorPresetParams, GetInputSourceParams, SetColorPresetParams, SetInputSourceParams,
    };
    use lumos_core::state::ForegroundContext;
    use lumos_display::{MockDisplayBackend, RectI32};
    use std::sync::Mutex;
    use tokio::sync::oneshot;

    use super::*;

    /// Fixed instant for schedule-sensitive coordinator tests: 12:00 UTC
    /// with `utc_offset_fn == 0` and the shared 06:30 sunrise / 06:31
    /// sunset fixture puts the evaluation in deep night
    /// (`night_factor == 1.0`), so schedule kelvin resolves exactly to
    /// `night_kelvin` instead of depending on the runner's real time.
    fn pinned_now() -> chrono::DateTime<chrono::Utc> {
        chrono::Utc
            .with_ymd_and_hms(2026, 12, 24, 12, 0, 0)
            .single()
            .expect("valid pinned instant")
    }

    fn test_mon(hdr: bool, ddcci: bool) -> MonitorInfo {
        MonitorInfo {
            id: MonitorId("TEST_MON_1".to_string()),
            device_name: r"\\.\DISPLAY1".to_string(),
            friendly_name: "Test Display".to_string(),
            is_primary: true,
            is_internal_panel: false,
            hdr_active: hdr,
            acm_active: false,
            supports_gdi_gamma: !hdr,
            supports_ddcci: ddcci,
            supports_wmi_brightness: false,
            bounds: RectI32 {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            },
            ddc_capabilities: None,
        }
    }

    async fn call_rpc(
        rpc_tx: &mpsc::Sender<IncomingRpc>,
        command: LumosCommand,
    ) -> Result<Value, RpcError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        rpc_tx
            .send(IncomingRpc {
                command,
                reply: reply_tx,
            })
            .await
            .unwrap();
        reply_rx.await.unwrap()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn rpc_set_timed_profile_validates_activates_and_cancels() {
        let mut cfg = LumosConfig::default();
        cfg.schedule.mode = ScheduleMode::Static;
        cfg.general.gamma_watchdog_interval_secs = 0;
        cfg.automation.transition_on_pause_ms = 0;

        let mon = test_mon(false, true);
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![mon.clone()]));
        let (_win32_tx, win32_rx) = mpsc::unbounded_channel();
        let (rpc_tx, rpc_rx) = mpsc::channel(16);
        let (events_tx, _) = broadcast::channel(16);
        let (shutdown_watch_tx, _) = watch::channel(false);
        let shutdown_notify = Arc::new(Notify::new());
        let tmp_dir =
            std::env::temp_dir().join(format!("lumos_coord_test_timed_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp_dir);
        let opts = DaemonOptions {
            config_path: tmp_dir.join("config.toml"),
            sync_autostart: false,
            install_panic_hook: false,
            enable_console_ctrl: false,
            utc_offset_fn: Arc::new(|| 0),
            ..DaemonOptions::default()
        };
        let coord = Coordinator::initialize(
            opts,
            cfg,
            backend.clone(),
            None,
            win32_rx,
            rpc_rx,
            events_tx,
            shutdown_watch_tx,
            shutdown_notify,
        )
        .await;
        let run_handle = tokio::spawn(coord.run());

        // Unknown profile and out-of-range minutes error without mutation.
        for params in [
            SetTimedProfileParams {
                name: "nonexistent".to_string(),
                minutes: 30,
            },
            SetTimedProfileParams {
                name: "movie".to_string(),
                minutes: 0,
            },
            SetTimedProfileParams {
                name: "movie".to_string(),
                minutes: 1441,
            },
        ] {
            let err = call_rpc(&rpc_tx, LumosCommand::SetTimedProfile(params))
                .await
                .unwrap_err();
            assert_eq!(err.code, RPC_INVALID_PARAMS);
        }
        let status = call_rpc(&rpc_tx, LumosCommand::GetStatus).await.unwrap();
        assert_eq!(status["timed_profile_name"], serde_json::Value::Null);

        // Valid activation surfaces in status with a bounded countdown.
        let status = call_rpc(
            &rpc_tx,
            LumosCommand::SetTimedProfile(SetTimedProfileParams {
                name: "movie".to_string(),
                minutes: 30,
            }),
        )
        .await
        .unwrap();
        assert_eq!(status["timed_profile_name"], "movie");
        let remaining = status["timed_profile_remaining_secs"].as_u64().unwrap();
        assert!((1..=1800).contains(&remaining), "remaining={remaining}");
        assert_eq!(status["active_source"]["timed_profile"]["name"], "movie");

        // Manual profile activation cancels the timed profile.
        let status = call_rpc(
            &rpc_tx,
            LumosCommand::ApplyProfile(ApplyProfileParams {
                name: "warm".to_string(),
            }),
        )
        .await
        .unwrap();
        assert_eq!(status["timed_profile_name"], serde_json::Value::Null);

        // Return to Auto cancels a fresh timed activation.
        call_rpc(
            &rpc_tx,
            LumosCommand::SetTimedProfile(SetTimedProfileParams {
                name: "movie".to_string(),
                minutes: 30,
            }),
        )
        .await
        .unwrap();
        let status = call_rpc(&rpc_tx, LumosCommand::ReturnToAuto).await.unwrap();
        assert_eq!(status["timed_profile_name"], serde_json::Value::Null);

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn rpc_set_monitor_pause_validates_isolates_and_clears_per_monitor() {
        let mut cfg = LumosConfig::default();
        cfg.schedule.mode = ScheduleMode::Static;
        cfg.general.gamma_watchdog_interval_secs = 0;
        cfg.automation.transition_on_pause_ms = 0;

        let mon1 = test_mon(false, true);
        let mut mon2 = test_mon(false, true);
        mon2.id = MonitorId("TEST_MON_2".to_string());
        mon2.device_name = r"\\.\DISPLAY2".to_string();
        mon2.is_primary = false;
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![
            mon1.clone(),
            mon2.clone(),
        ]));
        let (_win32_tx, win32_rx) = mpsc::unbounded_channel();
        let (rpc_tx, rpc_rx) = mpsc::channel(16);
        let (events_tx, _) = broadcast::channel(16);
        let (shutdown_watch_tx, _) = watch::channel(false);
        let shutdown_notify = Arc::new(Notify::new());
        let tmp_dir =
            std::env::temp_dir().join(format!("lumos_coord_test_monpause_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp_dir);
        let opts = DaemonOptions {
            config_path: tmp_dir.join("config.toml"),
            sync_autostart: false,
            install_panic_hook: false,
            enable_console_ctrl: false,
            utc_offset_fn: Arc::new(|| 0),
            ..DaemonOptions::default()
        };
        let coord = Coordinator::initialize(
            opts,
            cfg,
            backend.clone(),
            None,
            win32_rx,
            rpc_rx,
            events_tx,
            shutdown_watch_tx,
            shutdown_notify,
        )
        .await;
        let run_handle = tokio::spawn(coord.run());

        let mon_status = |status: &Value, id: &str| {
            status["monitors"]
                .as_array()
                .expect("monitors array")
                .iter()
                .find(|m| m["id"] == id)
                .unwrap_or_else(|| panic!("monitor {id} in status"))
                .clone()
        };

        // Unknown monitor errors like set_override, mutating nothing.
        let err = call_rpc(
            &rpc_tx,
            LumosCommand::SetMonitorPause(SetMonitorPauseParams {
                monitor_id: "NOPE".to_string(),
                mode: PauseMode::Indefinite,
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, RPC_INVALID_PARAMS);

        // Timed per-monitor pause: only TEST_MON_2 pauses, with remaining
        // seconds; the global remaining stays null.
        let status = call_rpc(
            &rpc_tx,
            LumosCommand::SetMonitorPause(SetMonitorPauseParams {
                monitor_id: "TEST_MON_2".to_string(),
                mode: PauseMode::Minutes(30),
            }),
        )
        .await
        .unwrap();
        assert_eq!(status["pause_remaining_secs"], serde_json::Value::Null);
        let m2 = mon_status(&status, "TEST_MON_2");
        assert_eq!(m2["override_source"], "monitor_pause");
        let remaining = m2["pause_remaining_secs"].as_u64().unwrap();
        assert!((1..=1800).contains(&remaining), "remaining={remaining}");
        let m1 = mon_status(&status, "TEST_MON_1");
        assert_ne!(m1["override_source"], "monitor_pause");
        assert_eq!(m1["pause_remaining_secs"], serde_json::Value::Null);

        // Clearing TEST_MON_2 leaves an indefinite TEST_MON_1 pause intact.
        call_rpc(
            &rpc_tx,
            LumosCommand::SetMonitorPause(SetMonitorPauseParams {
                monitor_id: "TEST_MON_1".to_string(),
                mode: PauseMode::Indefinite,
            }),
        )
        .await
        .unwrap();
        let status = call_rpc(
            &rpc_tx,
            LumosCommand::SetMonitorPause(SetMonitorPauseParams {
                monitor_id: "TEST_MON_2".to_string(),
                mode: PauseMode::None,
            }),
        )
        .await
        .unwrap();
        let m1 = mon_status(&status, "TEST_MON_1");
        assert_eq!(m1["override_source"], "monitor_pause");
        assert_eq!(m1["pause_remaining_secs"], serde_json::Value::Null);
        let m2 = mon_status(&status, "TEST_MON_2");
        assert_ne!(m2["override_source"], "monitor_pause");

        // Global Pause dominates per-monitor entries.
        let status = call_rpc(
            &rpc_tx,
            LumosCommand::SetPause(SetPauseParams {
                mode: PauseMode::Indefinite,
            }),
        )
        .await
        .unwrap();
        assert_eq!(
            mon_status(&status, "TEST_MON_1")["override_source"],
            "manual_pause"
        );
        assert_eq!(
            mon_status(&status, "TEST_MON_2")["override_source"],
            "manual_pause"
        );

        // ReturnToAuto clears global and per-monitor pauses alike.
        let status = call_rpc(&rpc_tx, LumosCommand::ReturnToAuto).await.unwrap();
        assert_ne!(
            mon_status(&status, "TEST_MON_1")["override_source"],
            "monitor_pause"
        );
        assert_ne!(
            mon_status(&status, "TEST_MON_1")["override_source"],
            "manual_pause"
        );

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn idle_dim_and_rdp_presence_facts_drive_coordinator_resolution() {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

        let mut cfg = LumosConfig::default();
        cfg.schedule.mode = ScheduleMode::Manual;
        cfg.schedule.manual_sunrise = "06:30".to_string();
        cfg.schedule.manual_sunset = "18:00".to_string();
        cfg.schedule.day_kelvin = 4000;
        cfg.schedule.night_kelvin = 4000;
        cfg.schedule.day_brightness = 60;
        cfg.schedule.night_brightness = 60;
        cfg.general.gamma_watchdog_interval_secs = 0;
        cfg.automation.transition_on_pause_ms = 0;
        // Isolate the idle fullscreen blocker from the fullscreen-pause tier.
        cfg.automation.pause_on_fullscreen = false;
        cfg.automation.idle_dim_enabled = true;

        let idle_secs = Arc::new(AtomicU64::new(0));
        let media_playing = Arc::new(AtomicBool::new(false));
        let remote_session = Arc::new(AtomicBool::new(false));

        let mon = test_mon(false, true);
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![mon.clone()]));
        let (win32_tx, win32_rx) = mpsc::unbounded_channel();
        let (rpc_tx, rpc_rx) = mpsc::channel(16);
        let (events_tx, _) = broadcast::channel(16);
        let (shutdown_watch_tx, _) = watch::channel(false);
        let shutdown_notify = Arc::new(Notify::new());
        let tmp_dir =
            std::env::temp_dir().join(format!("lumos_coord_test_presence_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp_dir);
        let mut opts = DaemonOptions {
            config_path: tmp_dir.join("config.toml"),
            sync_autostart: false,
            install_panic_hook: false,
            enable_console_ctrl: false,
            utc_offset_fn: Arc::new(|| 0),
            ..DaemonOptions::default()
        };
        {
            let idle_secs = Arc::clone(&idle_secs);
            opts.last_input_fn = Arc::new(move || {
                Some(std::time::Duration::from_secs(
                    idle_secs.load(Ordering::SeqCst),
                ))
            });
            let media_playing = Arc::clone(&media_playing);
            opts.media_playing_fn = Arc::new(move || media_playing.load(Ordering::SeqCst));
            let remote_session = Arc::clone(&remote_session);
            opts.remote_session_fn = Arc::new(move || remote_session.load(Ordering::SeqCst));
        }
        let coord = Coordinator::initialize(
            opts,
            cfg,
            backend.clone(),
            None,
            win32_rx,
            rpc_rx,
            events_tx,
            shutdown_watch_tx,
            shutdown_notify,
        )
        .await;
        let run_handle = tokio::spawn(coord.run());

        // A foreground change is the reconcile trigger for each phase
        // (the 10 s schedule tick would be too slow); unique process names
        // make every trigger an actual change.
        async fn trigger(win32_tx: &mpsc::UnboundedSender<Win32Event>, proc: &str, fs: bool) {
            win32_tx
                .send(Win32Event::ForegroundChanged(ForegroundContext {
                    process_name: Some(proc.to_string()),
                    is_fullscreen: fs,
                }))
                .unwrap();
        }
        async fn wait_for_source(rpc_tx: &mpsc::Sender<IncomingRpc>, expected: &str) -> Value {
            for _ in 0..100 {
                let status = call_rpc(rpc_tx, LumosCommand::GetStatus).await.unwrap();
                if status["active_source"] == serde_json::json!(expected) {
                    return status;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            panic!("source never became {expected}");
        }

        // Settle on the scheduled tier; the scheduled 60% hardware write
        // lands exactly once (the mock panel seeds at 80%).
        wait_for_source(&rpc_tx, "scheduled").await;
        for _ in 0..100 {
            if backend.set_hardware_call_count() >= 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let hw_writes_before_idle = backend.set_hardware_call_count();
        assert!(hw_writes_before_idle >= 1, "scheduled HW write settled");

        // Idle past the timeout: software-only dim, zero hardware writes.
        idle_secs.store(600, Ordering::SeqCst);
        trigger(&win32_tx, "TrigIdle.exe", false).await;
        let status = wait_for_source(&rpc_tx, "idle_dim").await;
        let sw = status["monitors"][0]["software_brightness"]
            .as_f64()
            .expect("monitor sw");
        assert!((sw - 0.30).abs() < 1e-6, "idle sw={sw}");
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(
            backend.set_hardware_call_count(),
            hw_writes_before_idle,
            "idle dim must not write hardware brightness"
        );

        // Fullscreen foreground blocks idle dim (no fullscreen-pause here).
        trigger(&win32_tx, "Game.exe", true).await;
        wait_for_source(&rpc_tx, "scheduled").await;

        // Leaving fullscreen resumes idle dim.
        trigger(&win32_tx, "TrigIdle2.exe", false).await;
        wait_for_source(&rpc_tx, "idle_dim").await;

        // Media playback blocks idle dim.
        media_playing.store(true, Ordering::SeqCst);
        trigger(&win32_tx, "TrigMedia.exe", false).await;
        wait_for_source(&rpc_tx, "scheduled").await;

        // Activity restores the scheduled target via normal resolution.
        media_playing.store(false, Ordering::SeqCst);
        idle_secs.store(0, Ordering::SeqCst);
        trigger(&win32_tx, "TrigActive.exe", false).await;
        let status = wait_for_source(&rpc_tx, "scheduled").await;
        let sw = status["monitors"][0]["software_brightness"]
            .as_f64()
            .expect("monitor sw");
        assert!((sw - 1.0).abs() < 1e-6, "restored sw={sw}");

        // Remote session holds neutral (6500K, not the 4000K schedule).
        remote_session.store(true, Ordering::SeqCst);
        trigger(&win32_tx, "TrigRdp.exe", false).await;
        let status = wait_for_source(&rpc_tx, "remote_session_pause").await;
        assert_eq!(status["monitors"][0]["current_kelvin"], 6500);

        // Local return releases the hold.
        remote_session.store(false, Ordering::SeqCst);
        trigger(&win32_tx, "TrigLocal.exe", false).await;
        let status = wait_for_source(&rpc_tx, "scheduled").await;
        assert_eq!(status["monitors"][0]["current_kelvin"], 4000);

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn rpc_contrast_startup_application_set_get_and_block_guards() {
        use lumos_display::{DdcCapabilities, VcpRange};

        let mut cfg = LumosConfig::default();
        cfg.schedule.mode = ScheduleMode::Static;
        cfg.general.gamma_watchdog_interval_secs = 0;
        cfg.automation.transition_on_pause_ms = 0;
        cfg.monitors.insert(
            "TEST_MON_1".to_owned(),
            MonitorConfig {
                hardware_contrast_percent: Some(70),
                ..MonitorConfig::default()
            },
        );
        let cfg_for_patch = cfg.clone();

        let mon = test_mon(false, true);
        let mut mon_no_contrast = test_mon(false, true);
        mon_no_contrast.id = MonitorId("TEST_MON_2".to_string());
        mon_no_contrast.device_name = r"\\.\DISPLAY2".to_string();
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![
            mon.clone(),
            mon_no_contrast.clone(),
        ]));
        backend.set_ddc_capabilities(
            &mon.id,
            DdcCapabilities {
                contrast: Some(VcpRange::new(0, 100)),
                ..DdcCapabilities::default()
            },
        );
        backend.set_contrast(&mon.id, 20);

        let (_win32_tx, win32_rx) = mpsc::unbounded_channel();
        let (rpc_tx, rpc_rx) = mpsc::channel(16);
        let (events_tx, _) = broadcast::channel(16);
        let (shutdown_watch_tx, _) = watch::channel(false);
        let shutdown_notify = Arc::new(Notify::new());
        let tmp_dir =
            std::env::temp_dir().join(format!("lumos_coord_test_contrast_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp_dir);
        let opts = DaemonOptions {
            config_path: tmp_dir.join("config.toml"),
            sync_autostart: false,
            install_panic_hook: false,
            enable_console_ctrl: false,
            utc_offset_fn: Arc::new(|| 0),
            ..DaemonOptions::default()
        };
        let coord = Coordinator::initialize(
            opts,
            cfg,
            backend.clone(),
            None,
            win32_rx,
            rpc_rx,
            events_tx,
            shutdown_watch_tx,
            shutdown_notify,
        )
        .await;
        let run_handle = tokio::spawn(coord.run());

        // Startup application: saved 70 is enforced on the mock panel once
        // caps land (live read seeded 20, so exactly one write fires).
        for _ in 0..60 {
            if backend.contrast(&mon.id) == Some(70) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(backend.contrast(&mon.id), Some(70));
        assert_eq!(backend.set_contrast_call_count(), 1);

        // Wait for TEST_MON_2 caps to land (probed, no contrast reported).
        for _ in 0..60 {
            let status = call_rpc(&rpc_tx, LumosCommand::GetStatus).await.unwrap();
            let m2 = status["monitors"]
                .as_array()
                .and_then(|ms| ms.iter().find(|m| m["id"] == "TEST_MON_2"))
                .cloned();
            if m2.is_some_and(|m| !m["ddc_capabilities"].is_null()) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        // GetContrast round-trips the live value.
        let got = call_rpc(
            &rpc_tx,
            LumosCommand::GetContrast(GetContrastParams {
                monitor_id: "TEST_MON_1".to_owned(),
            }),
        )
        .await
        .unwrap();
        assert_eq!(got["percent"], 70);
        assert_eq!(got["saved_percent"], 70);
        assert_eq!(got["supported"], true);

        // Unsupported monitor: get reports unsupported, set errors, zero writes.
        let got2 = call_rpc(
            &rpc_tx,
            LumosCommand::GetContrast(GetContrastParams {
                monitor_id: "TEST_MON_2".to_owned(),
            }),
        )
        .await
        .unwrap();
        assert_eq!(got2["supported"], false);
        assert_eq!(got2["percent"], serde_json::Value::Null);
        let err = call_rpc(
            &rpc_tx,
            LumosCommand::SetContrast(SetContrastParams {
                monitor_id: "TEST_MON_2".to_owned(),
                percent: 50,
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, RPC_INVALID_PARAMS);
        assert_eq!(backend.set_contrast_call_count(), 1);

        // SetContrast persists and writes interactively after the debounce.
        let set = call_rpc(
            &rpc_tx,
            LumosCommand::SetContrast(SetContrastParams {
                monitor_id: "TEST_MON_1".to_owned(),
                percent: 65,
            }),
        )
        .await
        .unwrap();
        assert_eq!(set["saved_percent"], 65);
        for _ in 0..60 {
            if backend.contrast(&mon.id) == Some(65) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(backend.contrast(&mon.id), Some(65));
        assert_eq!(backend.set_contrast_call_count(), 2);

        // Validation: out-of-range percent and unknown monitor error.
        let err = call_rpc(
            &rpc_tx,
            LumosCommand::SetContrast(SetContrastParams {
                monitor_id: "TEST_MON_1".to_owned(),
                percent: 101,
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, RPC_INVALID_PARAMS);
        let err = call_rpc(
            &rpc_tx,
            LumosCommand::GetContrast(GetContrastParams {
                monitor_id: "NO_SUCH_MON".to_owned(),
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, RPC_INVALID_PARAMS);

        // Block-DDC: set errors and get reports unsupported, zero new writes.
        let block_patch = lumos_core::config_intent::build_monitor_block_ddcci_patch(
            &cfg_for_patch,
            "TEST_MON_1",
            "Test Display",
            true,
        );
        call_rpc(
            &rpc_tx,
            LumosCommand::UpdateConfig(UpdateConfigParams { patch: block_patch }),
        )
        .await
        .unwrap();
        let err = call_rpc(
            &rpc_tx,
            LumosCommand::SetContrast(SetContrastParams {
                monitor_id: "TEST_MON_1".to_owned(),
                percent: 40,
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, RPC_INVALID_PARAMS);
        let got_blocked = call_rpc(
            &rpc_tx,
            LumosCommand::GetContrast(GetContrastParams {
                monitor_id: "TEST_MON_1".to_owned(),
            }),
        )
        .await
        .unwrap();
        assert_eq!(got_blocked["supported"], false);
        assert_eq!(got_blocked["block_ddcci"], true);
        assert_eq!(backend.set_contrast_call_count(), 2);
        assert_eq!(backend.contrast(&mon.id), Some(65));

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn coordinator_handles_win32_power_session_display_foreground_hotkeys_and_endsession() {
        let mut cfg = LumosConfig::default();
        cfg.schedule.mode = ScheduleMode::Manual;
        cfg.schedule.manual_sunrise = "06:30".to_string();
        cfg.schedule.manual_sunset = "06:31".to_string();
        cfg.schedule.day_kelvin = 6500;
        cfg.schedule.night_kelvin = 3400;
        cfg.general.gamma_watchdog_interval_secs = 0;
        cfg.automation.transition_on_pause_ms = 0;
        cfg.app_rules.push(AppRule {
            process_name: "Code.exe".to_string(),
            action: AppRuleAction::Profile,
            profile_name: Some("reading".to_string()),
        });

        let mon = test_mon(false, true);
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![mon.clone()]));
        let (win32_tx, win32_rx) = mpsc::unbounded_channel();
        let (rpc_tx, rpc_rx) = mpsc::channel(16);
        let (events_tx, mut events_rx) = broadcast::channel(32);
        let (shutdown_watch_tx, _shutdown_watch_rx) = watch::channel(false);
        let shutdown_notify = Arc::new(Notify::new());

        let tmp_dir =
            std::env::temp_dir().join(format!("lumos_coord_test_1_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp_dir);
        let opts = DaemonOptions {
            config_path: tmp_dir.join("config.toml"),
            sync_autostart: false,
            install_panic_hook: false,
            enable_console_ctrl: false,
            utc_offset_fn: Arc::new(|| 0),
            now_fn: Arc::new(pinned_now),
            ..DaemonOptions::default()
        };

        let coord = Coordinator::initialize(
            opts,
            cfg,
            backend.clone(),
            None,
            win32_rx,
            rpc_rx,
            events_tx,
            shutdown_watch_tx,
            shutdown_notify,
        )
        .await;
        let run_handle = tokio::spawn(coord.run());

        // 1. Validate error paths in SetOverride / ApplyProfile
        let bad_k = call_rpc(
            &rpc_tx,
            LumosCommand::SetOverride(SetOverrideParams {
                monitor_id: None,
                kelvin: Some(500),
                sw_brightness: None,
                hw_brightness: None,
                commit_hardware: false,
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(bad_k.code, RPC_INVALID_PARAMS);

        let bad_mon = call_rpc(
            &rpc_tx,
            LumosCommand::SetOverride(SetOverrideParams {
                monitor_id: Some("NO_SUCH_MON".to_string()),
                kelvin: Some(3500),
                sw_brightness: None,
                hw_brightness: None,
                commit_hardware: false,
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(bad_mon.code, RPC_INVALID_PARAMS);

        let bad_prof = call_rpc(
            &rpc_tx,
            LumosCommand::ApplyProfile(ApplyProfileParams {
                name: "nonexistent".to_string(),
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(bad_prof.code, RPC_INVALID_PARAMS);

        // 2. Test pending debounce flush via commit_hardware: true with hw_brightness: None
        call_rpc(
            &rpc_tx,
            LumosCommand::SetOverride(SetOverrideParams {
                monitor_id: Some(mon.id.0.clone()),
                kelvin: None,
                sw_brightness: None,
                hw_brightness: Some(42),
                commit_hardware: false,
            }),
        )
        .await
        .unwrap();
        call_rpc(
            &rpc_tx,
            LumosCommand::SetOverride(SetOverrideParams {
                monitor_id: Some(mon.id.0.clone()),
                kelvin: None,
                sw_brightness: None,
                hw_brightness: None,
                commit_hardware: true,
            }),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(backend.read_hardware_brightness(&mon).unwrap(), 42);
        call_rpc(&rpc_tx, LumosCommand::ReturnToAuto).await.unwrap();

        // 3. Foreground fullscreen game pauses to neutral; ignored explorer.exe does not
        win32_tx
            .send(Win32Event::ForegroundChanged(ForegroundContext {
                process_name: Some("EldenRing.exe".to_string()),
                is_fullscreen: true,
            }))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(backend.read_gamma_ramp(&mon).unwrap(), GammaRamp::neutral());

        // AppRule switches to reading (4100K @ 90% sw)
        win32_tx
            .send(Win32Event::ForegroundChanged(ForegroundContext {
                process_name: Some("Code.exe".to_string()),
                is_fullscreen: false,
            }))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        let expected_reading = build_gamma_ramp(kelvin_to_rgb(4100.0), 0.9, false).ramp;
        assert_eq!(backend.read_gamma_ramp(&mon).unwrap(), expected_reading);

        // 4. PowerResume and SessionUnlocked immediately restore active LUT if Windows cleared it
        backend.corrupt_gamma_ramp(&mon.id, GammaRamp::neutral());
        win32_tx.send(Win32Event::PowerResume).unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(backend.read_gamma_ramp(&mon).unwrap(), expected_reading);

        backend.corrupt_gamma_ramp(&mon.id, GammaRamp::neutral());
        win32_tx.send(Win32Event::SessionUnlocked).unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(backend.read_gamma_ramp(&mon).unwrap(), expected_reading);

        // 5. DisplayChanged toggling HDR emits HdrModeChanged + TopologyChanged
        backend.set_monitors(vec![test_mon(true, true)]);
        win32_tx.send(Win32Event::DisplayChanged).unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        let mut saw_hdr = false;
        let mut saw_topo = false;
        while let Ok(evt) = events_rx.try_recv() {
            match evt {
                DaemonEvent::HdrModeChanged {
                    monitor_id,
                    hdr_active: true,
                    acm_active: false,
                } if monitor_id == mon.id.0 => saw_hdr = true,
                DaemonEvent::TopologyChanged { .. } => saw_topo = true,
                _ => {}
            }
        }
        assert!(saw_hdr, "expected HdrModeChanged event");
        assert!(saw_topo, "expected TopologyChanged event");

        // Switch back to SDR before testing hotkeys & EndSession
        backend.set_monitors(vec![test_mon(false, true)]);
        win32_tx.send(Win32Event::DisplayChanged).unwrap();
        win32_tx
            .send(Win32Event::ForegroundChanged(ForegroundContext::default()))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;

        // 6. Hotkey & Tray actions
        win32_tx
            .send(Win32Event::HotkeyAction(HotkeyAction::TempWarmer))
            .unwrap();
        win32_tx
            .send(Win32Event::HotkeyAction(HotkeyAction::BrightnessDown))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(260)).await;
        let st_json = call_rpc(&rpc_tx, LumosCommand::GetStatus).await.unwrap();
        let st: DaemonStatus = serde_json::from_value(st_json).unwrap();
        assert_eq!(st.active_source, OverrideSource::ManualInteractive);
        assert_eq!(st.monitors[0].current_kelvin, 3200);
        // Step 2 committed 42% (and subsequent ReturnToAuto/AppRule respected 60s EEPROM cooldown),
        // so interactive BrightnessDown steps 42% -> 37%.
        assert_eq!(backend.read_hardware_brightness(&mon).unwrap(), 37);

        let cfg_json = call_rpc(&rpc_tx, LumosCommand::GetConfig).await.unwrap();
        let live_cfg: LumosConfig = serde_json::from_value(cfg_json).unwrap();
        assert_eq!(live_cfg.schedule.night_kelvin, 3400);

        win32_tx
            .send(Win32Event::TrayAction(TrayAction::PauseForMinutes(15)))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(backend.read_gamma_ramp(&mon).unwrap(), GammaRamp::neutral());

        win32_tx
            .send(Win32Event::TrayAction(TrayAction::ReturnToAuto))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        let warm_3400 = build_gamma_ramp(kelvin_to_rgb(3400.0), 1.0, false).ramp;
        assert_eq!(backend.read_gamma_ramp(&mon).unwrap(), warm_3400);

        // Tray Profiles submenu click activates at the manual tier.
        win32_tx
            .send(Win32Event::TrayAction(TrayAction::ActivateProfile(
                "reading".to_string(),
            )))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        let st_json = call_rpc(&rpc_tx, LumosCommand::GetStatus).await.unwrap();
        let st: DaemonStatus = serde_json::from_value(st_json).unwrap();
        assert_eq!(
            st.active_source,
            OverrideSource::ManualProfile {
                name: "reading".to_string()
            }
        );

        // 7. EndSessionRequested must restore neutral gamma BEFORE signaling ack
        let (ack_tx, ack_rx) = std::sync::mpsc::sync_channel(1);
        win32_tx
            .send(Win32Event::EndSessionRequested(Some(ack_tx)))
            .unwrap();
        tokio::task::spawn_blocking(move || ack_rx.recv_timeout(Duration::from_secs(2)).unwrap())
            .await
            .unwrap();
        run_handle.await.unwrap();
        assert_eq!(backend.read_gamma_ramp(&mon).unwrap(), GammaRamp::neutral());
        let _ = std::fs::remove_dir_all(
            std::env::temp_dir().join(format!("lumos_coord_test_1_{}", std::process::id())),
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn regression_repro_interactive_commit_hotkey_offsets_pause_hotplug_and_overlay() {
        let mut mon = test_mon(false, true);
        mon.id = MonitorId("MON_OFF".to_string());
        let mut cfg = LumosConfig::default();
        cfg.schedule.mode = ScheduleMode::Manual;
        cfg.schedule.manual_sunrise = "06:30".to_string();
        cfg.schedule.manual_sunset = "06:31".to_string();
        cfg.schedule.day_kelvin = 6500;
        cfg.schedule.night_kelvin = 3400;
        cfg.schedule.schedule_hardware_brightness = false;
        cfg.general.gamma_watchdog_interval_secs = 0;
        cfg.automation.transition_on_pause_ms = 0;
        cfg.monitors.insert(
            mon.id.0.clone(),
            lumos_core::config::MonitorConfig {
                friendly_name: "Offset Mon".to_string(),
                sync_with_master: true,
                kelvin_offset: 500,
                brightness_offset: 10,
                ..Default::default()
            },
        );

        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![mon.clone()]));
        let (win32_tx, win32_rx) = mpsc::unbounded_channel();
        let (rpc_tx, rpc_rx) = mpsc::channel(16);
        let (events_tx, _) = broadcast::channel(32);
        let (shutdown_watch_tx, _shutdown_watch_rx) = watch::channel(false);
        let shutdown_notify = Arc::new(Notify::new());

        let tmp_dir =
            std::env::temp_dir().join(format!("lumos_coord_test_2_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp_dir);
        let opts = DaemonOptions {
            config_path: tmp_dir.join("config.toml"),
            sync_autostart: false,
            install_panic_hook: false,
            enable_console_ctrl: false,
            utc_offset_fn: Arc::new(|| 0),
            now_fn: Arc::new(pinned_now),
            ..DaemonOptions::default()
        };

        let coord = Coordinator::initialize(
            opts,
            cfg,
            backend.clone(),
            None,
            win32_rx,
            rpc_rx,
            events_tx,
            shutdown_watch_tx,
            shutdown_notify,
        )
        .await;
        let run_handle = tokio::spawn(coord.run());

        // Bug 1 repro: commit (kelvin=4000, hw=50) [animates, so no scheduled HW write runs],
        // then within 60s commit (hw=49) without kelvin change -> reconcile_monitors must NOT overwrite
        // is_interactive_commit=true with false!
        call_rpc(
            &rpc_tx,
            LumosCommand::SetOverride(SetOverrideParams {
                monitor_id: Some(mon.id.0.clone()),
                kelvin: Some(4000),
                sw_brightness: None,
                hw_brightness: Some(50),
                commit_hardware: true,
            }),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(320)).await;
        assert_eq!(backend.read_hardware_brightness(&mon).unwrap(), 50);

        call_rpc(
            &rpc_tx,
            LumosCommand::SetOverride(SetOverrideParams {
                monitor_id: Some(mon.id.0.clone()),
                kelvin: None,
                sw_brightness: None,
                hw_brightness: Some(49),
                commit_hardware: true,
            }),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(
            backend.read_hardware_brightness(&mon).unwrap(),
            49,
            "interactive commit_hardware=true must not be overwritten as scheduled write"
        );

        // Bug 2 repro: ReturnToAuto -> TempWarmer on monitor with +500K offset must move 3900K -> 3700K (not 4200K!)
        // and BrightnessDown on monitor with +10% offset at 49% must move 49% -> 44% (not 54%!)
        call_rpc(&rpc_tx, LumosCommand::ReturnToAuto).await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        win32_tx
            .send(Win32Event::HotkeyAction(HotkeyAction::TempWarmer))
            .unwrap();
        win32_tx
            .send(Win32Event::HotkeyAction(HotkeyAction::BrightnessDown))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(220)).await;
        let st_json = call_rpc(&rpc_tx, LumosCommand::GetStatus).await.unwrap();
        let st: DaemonStatus = serde_json::from_value(st_json).unwrap();
        assert_eq!(
            st.monitors[0].current_kelvin, 3700,
            "TempWarmer must reduce kelvin by 200K even when kelvin_offset=+500"
        );
        assert_eq!(
            backend.read_hardware_brightness(&mon).unwrap(),
            44,
            "BrightnessDown must reduce hardware brightness by 5% even when brightness_offset=+10"
        );

        // Bug 3 repro: ManualPause must block ApplyProfile and SetOverride from mutating hardware brightness
        call_rpc(
            &rpc_tx,
            LumosCommand::SetPause(SetPauseParams {
                mode: PauseMode::Indefinite,
            }),
        )
        .await
        .unwrap();
        call_rpc(
            &rpc_tx,
            LumosCommand::ApplyProfile(ApplyProfileParams {
                name: "darkroom".to_string(),
            }),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(
            backend.read_hardware_brightness(&mon).unwrap(),
            44,
            "ManualPause must prevent ApplyProfile from mutating monitor backlight"
        );
        call_rpc(&rpc_tx, LumosCommand::ReturnToAuto).await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;

        // Bug 4 repro: hotplugged monitor via DisplayChanged must receive scheduled hardware brightness
        call_rpc(
            &rpc_tx,
            LumosCommand::UpdateConfig(UpdateConfigParams {
                patch: serde_json::json!({
                    "schedule": { "schedule_hardware_brightness": true }
                }),
            }),
        )
        .await
        .unwrap();
        let mut mon2 = test_mon(false, true);
        mon2.id = MonitorId("MON_HOTPLUG".to_string());
        mon2.is_primary = false;
        backend.set_monitors(vec![mon.clone(), mon2.clone()]);
        win32_tx.send(Win32Event::DisplayChanged).unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(
            backend.read_hardware_brightness(&mon2).unwrap(),
            35,
            "newly hotplugged monitor must receive scheduled night hardware brightness (35%)"
        );

        // Bug 5 repro: switching backend_override from Auto to Overlay must restore neutral GDI gamma
        let mon_id_str = mon.id.0.clone();
        call_rpc(
            &rpc_tx,
            LumosCommand::UpdateConfig(UpdateConfigParams {
                patch: serde_json::json!({
                    "monitors": {
                        mon_id_str: { "backend_override": "overlay" }
                    }
                }),
            }),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(
            backend.read_gamma_ramp(&mon).unwrap(),
            GammaRamp::neutral(),
            "switching backend_override to overlay must clear previous GDI gamma ramp to neutral"
        );

        // Bug 6 repro: un-syncing mon2, setting independent override, then re-enabling sync_with_master
        // must clear mon2's independent override so it returns to scheduled/master immediately.
        let mon2_id_str = mon2.id.0.clone();
        call_rpc(
            &rpc_tx,
            LumosCommand::UpdateConfig(UpdateConfigParams {
                patch: serde_json::json!({
                    "monitors": {
                        mon2_id_str.clone(): { "sync_with_master": false }
                    }
                }),
            }),
        )
        .await
        .unwrap();
        call_rpc(
            &rpc_tx,
            LumosCommand::SetOverride(SetOverrideParams {
                monitor_id: Some(mon2_id_str.clone()),
                kelvin: Some(4800),
                sw_brightness: None,
                hw_brightness: None,
                commit_hardware: false,
            }),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(280)).await;
        call_rpc(
            &rpc_tx,
            LumosCommand::UpdateConfig(UpdateConfigParams {
                patch: serde_json::json!({
                    "monitors": {
                        mon2_id_str: { "sync_with_master": true }
                    }
                }),
            }),
        )
        .await
        .unwrap();
        let resynced_json = call_rpc(&rpc_tx, LumosCommand::GetStatus).await.unwrap();
        let resynced: DaemonStatus = serde_json::from_value(resynced_json).unwrap();
        let mon2_status = resynced
            .monitors
            .iter()
            .find(|m| m.id == mon2.id.0)
            .expect("mon2 status");
        assert_eq!(
            mon2_status.override_source,
            OverrideSource::Scheduled,
            "re-enabling sync_with_master must clear independent override and follow master/schedule"
        );

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(
            std::env::temp_dir().join(format!("lumos_coord_test_2_{}", std::process::id())),
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn coordinator_exposes_acm_active_and_hdr_profiles_installed_without_gdi() {
        let mut cfg = LumosConfig::default();
        cfg.general.gamma_watchdog_interval_secs = 0;

        let mut acm_mon = test_mon(false, false);
        acm_mon.id = MonitorId("ACM_MON".to_string());
        acm_mon.acm_active = true;
        acm_mon.supports_gdi_gamma = false;

        let mut hdr_mon = test_mon(true, false);
        hdr_mon.id = MonitorId("HDR_MON".to_string());
        hdr_mon.is_primary = false;

        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![acm_mon, hdr_mon]));
        let (_win32_tx, win32_rx) = mpsc::unbounded_channel();
        let (rpc_tx, rpc_rx) = mpsc::channel(16);
        let (events_tx, _events_rx) = broadcast::channel(16);
        let (shutdown_watch_tx, _shutdown_watch_rx) = watch::channel(false);
        let shutdown_notify = Arc::new(Notify::new());

        let tmp_dir =
            std::env::temp_dir().join(format!("lumos_coord_test_acm_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp_dir);
        let opts = DaemonOptions {
            config_path: tmp_dir.join("config.toml"),
            sync_autostart: false,
            install_panic_hook: false,
            enable_console_ctrl: false,
            utc_offset_fn: Arc::new(|| 0),
            ..DaemonOptions::default()
        };

        let coord = Coordinator::initialize(
            opts,
            cfg,
            backend.clone(),
            None,
            win32_rx,
            rpc_rx,
            events_tx,
            shutdown_watch_tx,
            shutdown_notify,
        )
        .await;
        let run_handle = tokio::spawn(coord.run());
        tokio::time::sleep(Duration::from_millis(30)).await;

        assert_eq!(
            backend.apply_color_call_count(),
            0,
            "ACM and HDR monitors must skip GDI gamma calls cleanly"
        );

        let initial_json = call_rpc(&rpc_tx, LumosCommand::GetStatus).await.unwrap();
        let initial: DaemonStatus = serde_json::from_value(initial_json).unwrap();
        assert!(!initial.hdr_profiles_installed);
        let acm_status = initial
            .monitors
            .iter()
            .find(|m| m.id == "ACM_MON")
            .expect("ACM_MON status");
        assert!(acm_status.acm_active);
        assert!(!acm_status.hdr_active);

        backend.set_hdr_profiles_installed(true);
        let updated_json = call_rpc(&rpc_tx, LumosCommand::GetStatus).await.unwrap();
        let updated: DaemonStatus = serde_json::from_value(updated_json).unwrap();
        assert!(updated.hdr_profiles_installed);

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn diagnostics_assembly_contains_probe_fields_and_makes_zero_writes() {
        let mon = test_mon(false, true);
        let backend = MockDisplayBackend::with_monitors(vec![mon.clone()]);
        let caps = "vcp(10 16(0 255) 18(0 255) 1A(0 255))";
        backend.set_capabilities_string(&mon.id, caps);
        backend.set_connection_type(&mon.id, "HDMI");

        let mut cfg = LumosConfig::default();
        cfg.monitors.insert(
            mon.id.0.clone(),
            MonitorConfig {
                display_name: "Desk Left".to_owned(),
                ..MonitorConfig::default()
            },
        );
        let report = assemble_diagnostics_report(
            &[(mon.clone(), ColorBackendKind::Gdi)],
            &[],
            &AlsStatus::default(),
            &backend,
            &["2026-12-09T00:00:00Z rescan".to_owned()],
            &cfg,
        );

        assert_eq!(report.monitors.len(), 1);
        let entry = &report.monitors[0];
        assert_eq!(entry.monitor_id, mon.id.0);
        assert_eq!(entry.friendly_name, "Desk Left");
        assert_eq!(entry.capabilities_string.as_deref(), Some(caps));
        assert_eq!(entry.connection_type.as_deref(), Some("HDMI"));
        assert_eq!(entry.active_backend, ColorBackendKind::Gdi);
        assert_eq!(
            report.operation_log,
            vec!["2026-12-09T00:00:00Z rescan".to_owned()]
        );
        assert_eq!(backend.apply_color_call_count(), 0);
        assert_eq!(backend.set_hardware_call_count(), 0);
        assert_eq!(backend.set_rgb_gain_call_count(), 0);
        assert_eq!(backend.apply_mhc2_call_count(), 0);
        assert_eq!(backend.restore_mhc2_call_count(), 0);
    }

    /// ALS config helper (#86): global `auto`/`display` mode plus the
    /// per-Monitor opt-in with explicit endpoints (dark 10 / bright
    /// 1000 lux -> 10%..100%).
    fn als_test_config(mode: AlsMode) -> LumosConfig {
        let mut cfg = LumosConfig::default();
        cfg.als.mode = mode;
        let mon = cfg.monitors.entry("TEST_MON_1".to_string()).or_default();
        mon.als_enabled = true;
        mon.als_dark_lux = 10.0;
        mon.als_bright_lux = 1000.0;
        mon.als_min_brightness_percent = 10;
        mon.als_max_brightness_percent = 100;
        cfg
    }

    /// DaemonOptions with an injected ALS channel; the returned sender
    /// stands in for the Win32 light-sensor producer.
    fn als_test_options(
        tmp_dir: &std::path::Path,
    ) -> (
        DaemonOptions,
        tokio::sync::watch::Sender<Option<lumos_win32::light_sensor::AlsLuxSample>>,
    ) {
        let (als_tx, als_rx) = tokio::sync::watch::channel(None);
        let opts = DaemonOptions {
            config_path: tmp_dir.join("config.toml"),
            sync_autostart: false,
            install_panic_hook: false,
            enable_console_ctrl: false,
            utc_offset_fn: Arc::new(|| 0),
            als_lux_rx: als_rx,
            ..DaemonOptions::default()
        };
        (opts, als_tx)
    }

    /// Polls `GetStatus` until `active_source` matches `expected`.
    async fn als_wait_for_source(rpc_tx: &mpsc::Sender<IncomingRpc>, expected: &str) -> Value {
        let mut last = serde_json::Value::Null;
        for _ in 0..100 {
            let status = call_rpc(rpc_tx, LumosCommand::GetStatus).await.unwrap();
            if status["active_source"] == serde_json::json!(expected) {
                return status;
            }
            last = status;
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("source never became {expected}; last={last}");
    }

    /// Forces a reconcile through a foreground-change Win32 event.
    async fn als_trigger(win32_tx: &mpsc::UnboundedSender<Win32Event>, proc: &str) {
        win32_tx
            .send(Win32Event::ForegroundChanged(ForegroundContext {
                process_name: Some(proc.to_string()),
                is_fullscreen: false,
            }))
            .unwrap();
    }

    /// Polls the mock backend until the panel reports `percent`.
    async fn wait_for_hw_percent(
        backend: &Arc<MockDisplayBackend>,
        mon: &MonitorInfo,
        percent: u8,
    ) -> bool {
        for _ in 0..100 {
            if backend.read_hardware_brightness(mon).ok() == Some(percent) {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        false
    }

    #[tokio::test(flavor = "current_thread")]
    async fn als_auto_consumes_sensor_fact_and_writes_hardware_brightness() {
        let mut cfg = als_test_config(AlsMode::Auto);
        cfg.general.gamma_watchdog_interval_secs = 0;

        let mon = test_mon(false, true);
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![mon.clone()]));

        let tmp_dir =
            std::env::temp_dir().join(format!("lumos_coord_test_als_auto_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp_dir);
        let (opts, als_tx) = als_test_options(&tmp_dir);
        let (_win32_tx, win32_rx) = mpsc::unbounded_channel();
        let (rpc_tx, rpc_rx) = mpsc::channel(16);
        let (events_tx, _events_rx) = broadcast::channel(16);
        let (shutdown_watch_tx, _shutdown_watch_rx) = watch::channel(false);
        let shutdown_notify = Arc::new(Notify::new());

        // Mid-range reading BEFORE initialize: the first reconcile sees
        // the fact (500 lux -> ~86.5% on the log10 10..1000 lux map).
        als_tx
            .send(Some(lumos_win32::light_sensor::AlsLuxSample {
                lux: 500.0,
                seq: 0,
            }))
            .unwrap();
        let mut coord = Coordinator::initialize(
            opts,
            cfg,
            backend.clone(),
            None,
            win32_rx,
            rpc_rx,
            events_tx,
            shutdown_watch_tx,
            shutdown_notify.clone(),
        )
        .await;
        coord.reconcile_monitors(true, true);

        let run_handle = tokio::spawn(async move { coord.run().await });

        let status = als_wait_for_source(&rpc_tx, "ambient_light").await;
        let mon_status = &status["monitors"][0];
        assert_eq!(mon_status["override_source"], "ambient_light");
        assert_eq!(mon_status["als_active"], true);
        let mapped = mon_status["als_mapped_percent"]
            .as_f64()
            .expect("als mapped percent");
        assert!((mapped - 86.5).abs() < 3.0, "mapped={mapped}");
        assert!(
            wait_for_hw_percent(&backend, &mon, mapped.round() as u8).await,
            "ALS-mapped hardware write never landed"
        );
        assert_eq!(status["als"]["sensor_available"], true);
        assert_eq!(status["als"]["sensor_source"], "windows_light_sensor");
        assert_eq!(status["als"]["raw_lux"], 500.0);

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn als_stale_fact_falls_back_to_scheduled_with_zero_als_writes() {
        let mut cfg = als_test_config(AlsMode::Auto);
        cfg.general.gamma_watchdog_interval_secs = 0;
        cfg.als.stale_secs = 1; // sub-minute staleness for the test

        let mon = test_mon(false, true);
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![mon.clone()]));

        let tmp_dir =
            std::env::temp_dir().join(format!("lumos_coord_test_als_stale_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp_dir);
        let (opts, als_tx) = als_test_options(&tmp_dir);
        let (win32_tx, win32_rx) = mpsc::unbounded_channel();
        let (rpc_tx, rpc_rx) = mpsc::channel(16);
        let (events_tx, _events_rx) = broadcast::channel(16);
        let (shutdown_watch_tx, _shutdown_watch_rx) = watch::channel(false);
        let shutdown_notify = Arc::new(Notify::new());

        als_tx
            .send(Some(lumos_win32::light_sensor::AlsLuxSample {
                lux: 500.0,
                seq: 0,
            }))
            .unwrap();
        let mut coord = Coordinator::initialize(
            opts,
            cfg,
            backend.clone(),
            None,
            win32_rx,
            rpc_rx,
            events_tx,
            shutdown_watch_tx,
            shutdown_notify.clone(),
        )
        .await;
        coord.reconcile_monitors(true, true);

        let run_handle = tokio::spawn(async move { coord.run().await });

        als_wait_for_source(&rpc_tx, "ambient_light").await;
        // Let the fact age past stale_secs, then force a reconcile: the
        // tier must fall back to Scheduled with zero further ALS writes.
        tokio::time::sleep(std::time::Duration::from_millis(1300)).await;
        als_trigger(&win32_tx, "TrigStale.exe").await;
        als_wait_for_source(&rpc_tx, "scheduled").await;
        // Give the queue a beat, then prove no ALS hardware write ever ran:
        // the only scheduled write is the initial 80->scheduled-target one.
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        let status = call_rpc(&rpc_tx, LumosCommand::GetStatus).await.unwrap();
        assert_eq!(status["monitors"][0]["als_active"], false);
        assert_eq!(
            status["monitors"][0]["als_mapped_percent"],
            serde_json::Value::Null
        );
        assert_eq!(status["als"]["raw_lux"], 500.0);
        assert!(
            backend.read_hardware_brightness(&mon).unwrap() > 0,
            "scheduled write should still have landed"
        );
        // No write targeted the ALS-mapped percent (~55% for 500 lux).
        assert!(
            !wait_for_hw_percent(&backend, &mon, 55).await,
            "stale ALS fact must never produce a hardware write"
        );

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    /// F1 regression: a steady room republishes the SAME lux with fresh
    /// producer sequences. Each one must re-stamp the fact (stays
    /// `ambient_light` well past `stale_secs` from the first sample);
    /// once the producer goes silent the fact still expires to Scheduled.
    #[tokio::test(flavor = "current_thread")]
    async fn als_repeated_identical_lux_stays_fresh_until_producer_silence() {
        let mut cfg = als_test_config(AlsMode::Auto);
        cfg.general.gamma_watchdog_interval_secs = 0;
        cfg.als.stale_secs = 2;

        let mon = test_mon(false, true);
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![mon.clone()]));

        let tmp_dir = std::env::temp_dir().join(format!(
            "lumos_coord_test_als_steady_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&tmp_dir);
        let (opts, als_tx) = als_test_options(&tmp_dir);
        let (win32_tx, win32_rx) = mpsc::unbounded_channel();
        let (rpc_tx, rpc_rx) = mpsc::channel(16);
        let (events_tx, _events_rx) = broadcast::channel(16);
        let (shutdown_watch_tx, _shutdown_watch_rx) = watch::channel(false);
        let shutdown_notify = Arc::new(Notify::new());

        let sample = |seq: u64| Some(lumos_win32::light_sensor::AlsLuxSample { lux: 500.0, seq });
        als_tx.send(sample(0)).unwrap();
        let mut coord = Coordinator::initialize(
            opts,
            cfg,
            backend.clone(),
            None,
            win32_rx,
            rpc_rx,
            events_tx,
            shutdown_watch_tx,
            shutdown_notify.clone(),
        )
        .await;
        coord.reconcile_monitors(true, true);

        let run_handle = tokio::spawn(async move { coord.run().await });

        als_wait_for_source(&rpc_tx, "ambient_light").await;
        // ~1.4s in, republish the identical lux with the next sequence;
        // ~1.4s later the fact is ~2.8s old from seq 0 (past the 2s
        // stale bound) but only ~1.4s from seq 1, so it must still be
        // fresh. The old lux-dedup expired it to Scheduled here.
        tokio::time::sleep(std::time::Duration::from_millis(1400)).await;
        als_tx.send(sample(1)).unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(1400)).await;
        als_trigger(&win32_tx, "TrigSteady.exe").await;
        let status = als_wait_for_source(&rpc_tx, "ambient_light").await;
        assert_eq!(
            status["als"]["raw_lux"], 500.0,
            "steady-room resample must keep the fact fresh"
        );

        // Producer silence: no new sequence for past stale_secs -> the
        // fact expires to Scheduled even though the channel still holds
        // the last value.
        tokio::time::sleep(std::time::Duration::from_millis(2300)).await;
        als_trigger(&win32_tx, "TrigSilent.exe").await;
        als_wait_for_source(&rpc_tx, "scheduled").await;

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn als_sensor_absent_keeps_scheduled_and_reports_unavailable() {
        let mut cfg = als_test_config(AlsMode::Auto);
        cfg.general.gamma_watchdog_interval_secs = 0;

        let mon = test_mon(false, true);
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![mon.clone()]));

        let tmp_dir = std::env::temp_dir().join(format!(
            "lumos_coord_test_als_absent_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&tmp_dir);
        // Channel stays None forever: sensorless machine behaviour.
        let (opts, _als_tx) = als_test_options(&tmp_dir);
        let (_win32_tx, win32_rx) = mpsc::unbounded_channel();
        let (rpc_tx, rpc_rx) = mpsc::channel(16);
        let (events_tx, _events_rx) = broadcast::channel(16);
        let (shutdown_watch_tx, _shutdown_watch_rx) = watch::channel(false);
        let shutdown_notify = Arc::new(Notify::new());

        let mut coord = Coordinator::initialize(
            opts,
            cfg,
            backend.clone(),
            None,
            win32_rx,
            rpc_rx,
            events_tx,
            shutdown_watch_tx,
            shutdown_notify.clone(),
        )
        .await;
        coord.reconcile_monitors(true, true);

        let run_handle = tokio::spawn(async move { coord.run().await });

        als_wait_for_source(&rpc_tx, "scheduled").await;
        let status = call_rpc(&rpc_tx, LumosCommand::GetStatus).await.unwrap();
        assert_eq!(status["monitors"][0]["als_active"], false);
        assert_eq!(
            status["monitors"][0]["als_mapped_percent"],
            serde_json::Value::Null
        );
        assert_eq!(status["als"]["sensor_available"], false);
        assert_eq!(status["als"]["mode"], "auto");
        assert_eq!(status["als"]["raw_lux"], serde_json::Value::Null);

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn als_higher_tiers_win_and_produce_zero_als_writes() {
        let mut cfg = als_test_config(AlsMode::Auto);
        cfg.general.gamma_watchdog_interval_secs = 0;
        cfg.automation.transition_on_pause_ms = 0;

        let mon = test_mon(false, true);
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![mon.clone()]));

        let tmp_dir =
            std::env::temp_dir().join(format!("lumos_coord_test_als_tiers_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp_dir);
        let (opts, als_tx) = als_test_options(&tmp_dir);
        let (win32_tx, win32_rx) = mpsc::unbounded_channel();
        let (rpc_tx, rpc_rx) = mpsc::channel(16);
        let (events_tx, _events_rx) = broadcast::channel(16);
        let (shutdown_watch_tx, _shutdown_watch_rx) = watch::channel(false);
        let shutdown_notify = Arc::new(Notify::new());

        let mut coord = Coordinator::initialize(
            opts,
            cfg,
            backend.clone(),
            None,
            win32_rx,
            rpc_rx,
            events_tx,
            shutdown_watch_tx,
            shutdown_notify.clone(),
        )
        .await;
        coord.reconcile_monitors(true, true);

        let run_handle = tokio::spawn(async move { coord.run().await });

        als_tx
            .send(Some(lumos_win32::light_sensor::AlsLuxSample {
                lux: 10.0,
                seq: 0,
            }))
            .unwrap(); // would map to 10%
        als_trigger(&win32_tx, "TrigTiers.exe").await;
        als_wait_for_source(&rpc_tx, "ambient_light").await;
        let hw_after_als = backend.set_hardware_call_count();

        // Global pause: ALS fact stays fresh but ManualPause outranks it.
        call_rpc(
            &rpc_tx,
            LumosCommand::SetPause(SetPauseParams {
                mode: PauseMode::Indefinite,
            }),
        )
        .await
        .unwrap();
        let status = als_wait_for_source(&rpc_tx, "manual_pause").await;
        assert_eq!(status["monitors"][0]["als_active"], false);
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(backend.set_hardware_call_count(), hw_after_als);

        call_rpc(
            &rpc_tx,
            LumosCommand::SetPause(SetPauseParams {
                mode: PauseMode::None,
            }),
        )
        .await
        .unwrap();
        als_wait_for_source(&rpc_tx, "ambient_light").await;

        // Manual override outranks ALS too.
        call_rpc(
            &rpc_tx,
            LumosCommand::SetOverride(SetOverrideParams {
                monitor_id: None,
                kelvin: Some(3200),
                sw_brightness: None,
                hw_brightness: None,
                commit_hardware: false,
            }),
        )
        .await
        .unwrap();
        als_wait_for_source(&rpc_tx, "manual_interactive").await;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(backend.set_hardware_call_count(), hw_after_als);

        call_rpc(&rpc_tx, LumosCommand::ResetOffset).await.unwrap();
        als_wait_for_source(&rpc_tx, "ambient_light").await;

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn als_display_mode_reports_preview_with_zero_writes() {
        let mut cfg = als_test_config(AlsMode::Display);
        cfg.general.gamma_watchdog_interval_secs = 0;

        let mon = test_mon(false, true);
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![mon.clone()]));

        let tmp_dir =
            std::env::temp_dir().join(format!("lumos_coord_test_als_disp_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp_dir);
        let (opts, als_tx) = als_test_options(&tmp_dir);
        let (win32_tx, win32_rx) = mpsc::unbounded_channel();
        let (rpc_tx, rpc_rx) = mpsc::channel(16);
        let (events_tx, _events_rx) = broadcast::channel(16);
        let (shutdown_watch_tx, _shutdown_watch_rx) = watch::channel(false);
        let shutdown_notify = Arc::new(Notify::new());

        als_tx
            .send(Some(lumos_win32::light_sensor::AlsLuxSample {
                lux: 120.0,
                seq: 0,
            }))
            .unwrap(); // ~11% on the 10..1000 lux map
        let mut coord = Coordinator::initialize(
            opts,
            cfg,
            backend.clone(),
            None,
            win32_rx,
            rpc_rx,
            events_tx,
            shutdown_watch_tx,
            shutdown_notify.clone(),
        )
        .await;
        coord.reconcile_monitors(true, true);

        let run_handle = tokio::spawn(async move { coord.run().await });

        // Display mode never takes control: source stays scheduled, no
        // ALS write, but the preview percent is reported.
        als_wait_for_source(&rpc_tx, "scheduled").await;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let hw_calls = backend.set_hardware_call_count();
        als_trigger(&win32_tx, "TrigDisplay.exe").await;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let status = call_rpc(&rpc_tx, LumosCommand::GetStatus).await.unwrap();
        assert_eq!(status["active_source"], "scheduled");
        assert_eq!(status["monitors"][0]["als_active"], false);
        let mapped = status["monitors"][0]["als_mapped_percent"]
            .as_f64()
            .expect("display-mode preview percent");
        assert!((mapped - 58.6).abs() < 3.0, "mapped={mapped}");
        assert_eq!(backend.set_hardware_call_count(), hw_calls);

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn als_no_hw_route_substitutes_software_brightness() {
        // Carry-forward deviation from #85: a panel with NO hardware
        // brightness route at all (no DDC/CI, no WMI, no SDR-white) folds
        // the ALS percent onto the software path instead of dropping it.
        let mut cfg = als_test_config(AlsMode::Auto);
        cfg.general.gamma_watchdog_interval_secs = 0;

        let mon = test_mon(false, false); // supports_ddcci=false, wmi=false
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![mon.clone()]));

        let tmp_dir =
            std::env::temp_dir().join(format!("lumos_coord_test_als_sub_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp_dir);
        let (opts, als_tx) = als_test_options(&tmp_dir);
        let (_win32_tx, win32_rx) = mpsc::unbounded_channel();
        let (rpc_tx, rpc_rx) = mpsc::channel(16);
        let (events_tx, _events_rx) = broadcast::channel(16);
        let (shutdown_watch_tx, _shutdown_watch_rx) = watch::channel(false);
        let shutdown_notify = Arc::new(Notify::new());

        als_tx
            .send(Some(lumos_win32::light_sensor::AlsLuxSample {
                lux: 10.0,
                seq: 0,
            }))
            .unwrap(); // -> 10% floor -> sw 0.10
        let mut coord = Coordinator::initialize(
            opts,
            cfg,
            backend.clone(),
            None,
            win32_rx,
            rpc_rx,
            events_tx,
            shutdown_watch_tx,
            shutdown_notify.clone(),
        )
        .await;
        coord.reconcile_monitors(true, true);

        let run_handle = tokio::spawn(async move { coord.run().await });

        als_wait_for_source(&rpc_tx, "ambient_light").await;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let status = call_rpc(&rpc_tx, LumosCommand::GetStatus).await.unwrap();
        let mon_status = &status["monitors"][0];
        assert_eq!(mon_status["override_source"], "ambient_light");
        assert_eq!(mon_status["als_active"], true);
        assert_eq!(mon_status["als_mapped_percent"], 10.0);
        let sw = mon_status["software_brightness"]
            .as_f64()
            .expect("sw brightness");
        assert!((sw - 0.10).abs() < 1e-6, "substituted sw={sw}");
        assert_eq!(mon_status["hardware_brightness"], serde_json::Value::Null);
        assert_eq!(backend.set_hardware_call_count(), 0);

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn als_diagnostics_reports_sensor_block_with_zero_writes() {
        let mut cfg = als_test_config(AlsMode::Auto);
        cfg.general.gamma_watchdog_interval_secs = 0;

        let mon = test_mon(false, true);
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![mon.clone()]));

        let tmp_dir =
            std::env::temp_dir().join(format!("lumos_coord_test_als_diag_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp_dir);
        let (opts, als_tx) = als_test_options(&tmp_dir);
        let (_win32_tx, win32_rx) = mpsc::unbounded_channel();
        let (rpc_tx, rpc_rx) = mpsc::channel(16);
        let (events_tx, _events_rx) = broadcast::channel(16);
        let (shutdown_watch_tx, _shutdown_watch_rx) = watch::channel(false);
        let shutdown_notify = Arc::new(Notify::new());

        als_tx
            .send(Some(lumos_win32::light_sensor::AlsLuxSample {
                lux: 500.0,
                seq: 0,
            }))
            .unwrap();
        let mut coord = Coordinator::initialize(
            opts,
            cfg,
            backend.clone(),
            None,
            win32_rx,
            rpc_rx,
            events_tx,
            shutdown_watch_tx,
            shutdown_notify.clone(),
        )
        .await;
        coord.reconcile_monitors(true, true);

        let run_handle = tokio::spawn(async move { coord.run().await });
        als_wait_for_source(&rpc_tx, "ambient_light").await;

        let report = call_rpc(&rpc_tx, LumosCommand::GetDiagnostics)
            .await
            .unwrap();
        let als = &report["als"];
        assert_eq!(als["mode"], "auto");
        assert_eq!(als["sensor_available"], true);
        assert_eq!(als["sensor_source"], "windows_light_sensor");
        assert_eq!(als["raw_lux"], 500.0);
        assert!(als["sample_age_secs"].as_u64().unwrap() < 60);
        assert_eq!(report["monitors"][0]["als_active"], true);
        assert!(
            report["monitors"][0]["als_mapped_percent"]
                .as_f64()
                .is_some()
        );
        // Diagnostics is a read-only probe: it must not add writes.
        let hw_after_probe = backend.set_hardware_call_count();
        let _ = call_rpc(&rpc_tx, LumosCommand::GetDiagnostics)
            .await
            .unwrap();
        assert_eq!(backend.set_hardware_call_count(), hw_after_probe);

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn coordinator_serves_read_only_diagnostics_and_rescan_uses_topology_refresh() {
        let mut cfg = LumosConfig::default();
        cfg.general.gamma_watchdog_interval_secs = 0;

        let mon = test_mon(false, true);
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![mon.clone()]));
        let caps = "vcp(10 16(0 255) 18(0 255) 1A(0 255))";
        backend.set_capabilities_string(&mon.id, caps);
        backend.set_connection_type(&mon.id, "HDMI");

        let (_win32_tx, win32_rx) = mpsc::unbounded_channel();
        let (rpc_tx, rpc_rx) = mpsc::channel(16);
        let (events_tx, _events_rx) = broadcast::channel(16);
        let (shutdown_watch_tx, _shutdown_watch_rx) = watch::channel(false);
        let shutdown_notify = Arc::new(Notify::new());

        let tmp_dir =
            std::env::temp_dir().join(format!("lumos_coord_test_diag_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp_dir);
        let opts = DaemonOptions {
            config_path: tmp_dir.join("config.toml"),
            sync_autostart: false,
            install_panic_hook: false,
            enable_console_ctrl: false,
            utc_offset_fn: Arc::new(|| 0),
            ..DaemonOptions::default()
        };

        let coord = Coordinator::initialize(
            opts,
            cfg,
            backend.clone(),
            None,
            win32_rx,
            rpc_rx,
            events_tx,
            shutdown_watch_tx,
            shutdown_notify,
        )
        .await;
        let run_handle = tokio::spawn(coord.run());
        tokio::time::sleep(Duration::from_millis(30)).await;

        let writes_before = (
            backend.apply_color_call_count(),
            backend.set_hardware_call_count(),
            backend.set_rgb_gain_call_count(),
            backend.apply_mhc2_call_count(),
            backend.restore_mhc2_call_count(),
        );
        let report: DiagnosticsReport = serde_json::from_value(
            call_rpc(&rpc_tx, LumosCommand::GetDiagnostics)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(report.monitors.len(), 1);
        let entry = &report.monitors[0];
        assert_eq!(entry.monitor_id, mon.id.0);
        assert_eq!(entry.friendly_name, mon.friendly_name);
        assert_eq!(entry.capabilities_string.as_deref(), Some(caps));
        assert_eq!(entry.connection_type.as_deref(), Some("HDMI"));
        assert!(entry.active_backend.is_active());
        assert!(
            report
                .operation_log
                .iter()
                .any(|line| line.contains("get_diagnostics")),
            "operation log should record get_diagnostics: {:?}",
            report.operation_log
        );
        let writes_after = (
            backend.apply_color_call_count(),
            backend.set_hardware_call_count(),
            backend.set_rgb_gain_call_count(),
            backend.apply_mhc2_call_count(),
            backend.restore_mhc2_call_count(),
        );
        assert_eq!(writes_before, writes_after, "probe must make zero writes");

        // Rescan reuses topology refresh: a swapped-in monitor appears in the
        // returned report without any new probe path.
        let mut mon2 = test_mon(false, true);
        mon2.id = MonitorId("TEST_MON_2".to_string());
        mon2.friendly_name = "Rescanned Display".to_string();
        backend.set_monitors(vec![mon2.clone()]);
        backend.set_capabilities_string(&mon2.id, caps);
        backend.set_connection_type(&mon2.id, "DisplayPort");
        let report: DiagnosticsReport =
            serde_json::from_value(call_rpc(&rpc_tx, LumosCommand::Rescan).await.unwrap()).unwrap();
        assert_eq!(report.monitors.len(), 1);
        assert_eq!(report.monitors[0].monitor_id, "TEST_MON_2");
        assert_eq!(report.monitors[0].friendly_name, "Rescanned Display");
        assert_eq!(
            report.monitors[0].connection_type.as_deref(),
            Some("DisplayPort")
        );
        assert!(
            report
                .operation_log
                .iter()
                .any(|line| line.contains("rescan")),
            "operation log should record rescan: {:?}",
            report.operation_log
        );

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn hdr_and_acm_monitors_route_through_quantized_mhc2_with_250ms_pacing_and_restore_defaults()
     {
        use lumos_core::ipc::ColorBackendKind;
        use lumos_display::{Mhc2ColorMode, MockMhc2Action};

        let mut cfg = LumosConfig::default();
        cfg.schedule.mode = ScheduleMode::Manual;
        cfg.schedule.manual_sunrise = "06:30".to_string();
        cfg.schedule.manual_sunset = "06:31".to_string();
        cfg.schedule.day_kelvin = 6500;
        cfg.schedule.night_kelvin = 3400;
        cfg.schedule.schedule_hardware_brightness = false;
        cfg.general.gamma_watchdog_interval_secs = 0;
        cfg.automation.transition_on_pause_ms = 0;

        let mut hdr_mon = test_mon(true, true);
        hdr_mon.id = MonitorId("HDR_MON".to_string());

        let mut acm_mon = test_mon(false, false);
        acm_mon.id = MonitorId("ACM_MON".to_string());
        acm_mon.is_primary = false;
        acm_mon.acm_active = true;
        acm_mon.supports_gdi_gamma = false;

        let mut sdr_mon = test_mon(false, false);
        sdr_mon.id = MonitorId("SDR_MON".to_string());
        sdr_mon.is_primary = false;

        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![
            hdr_mon.clone(),
            acm_mon.clone(),
            sdr_mon.clone(),
        ]));
        backend.set_initial_wcs_default(&hdr_mon.id, Some("Dell_HDR_Calibrated.icm".to_string()));
        backend.set_initial_wcs_default(&acm_mon.id, None);
        backend.set_initial_wcs_default(&sdr_mon.id, None);

        let (win32_tx, win32_rx) = mpsc::unbounded_channel();
        let (rpc_tx, rpc_rx) = mpsc::channel(32);
        let (events_tx, _) = broadcast::channel(32);
        let (shutdown_watch_tx, _) = watch::channel(false);
        let shutdown_notify = Arc::new(Notify::new());

        let tmp_dir =
            std::env::temp_dir().join(format!("lumos_coord_test_mhc2_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        let _ = std::fs::create_dir_all(&tmp_dir);
        let opts = DaemonOptions {
            config_path: tmp_dir.join("config.toml"),
            sync_autostart: false,
            install_panic_hook: false,
            enable_console_ctrl: false,
            utc_offset_fn: Arc::new(|| 0),
            now_fn: Arc::new(pinned_now),
            ..DaemonOptions::default()
        };

        let coord = Coordinator::initialize(
            opts,
            cfg,
            backend.clone(),
            None,
            win32_rx,
            rpc_rx,
            events_tx,
            shutdown_watch_tx,
            shutdown_notify,
        )
        .await;
        let run_handle = tokio::spawn(coord.run());
        tokio::time::sleep(Duration::from_millis(40)).await;

        // 1. Before MHC2 bank install: HDR & ACM skip gracefully without UAC or WCS writes; SDR uses GDI.
        assert_eq!(backend.apply_mhc2_call_count(), 0);
        let gdi_calls_before = backend.apply_color_call_count();
        assert_eq!(gdi_calls_before, 1);
        let st0: DaemonStatus =
            serde_json::from_value(call_rpc(&rpc_tx, LumosCommand::GetStatus).await.unwrap())
                .unwrap();
        assert_eq!(
            st0.monitors
                .iter()
                .find(|m| m.id == "HDR_MON")
                .unwrap()
                .active_backend,
            ColorBackendKind::SkippedHdr
        );
        assert_eq!(
            st0.monitors
                .iter()
                .find(|m| m.id == "ACM_MON")
                .unwrap()
                .active_backend,
            ColorBackendKind::SkippedAcm
        );
        assert_eq!(
            st0.monitors
                .iter()
                .find(|m| m.id == "SDR_MON")
                .unwrap()
                .active_backend,
            ColorBackendKind::Gdi
        );

        // 2. Installing bank unlocks HDR & ACM immediately on GetStatus -> quantized 3400K_100pct applied.
        backend.set_hdr_profiles_installed(true);
        let st1: DaemonStatus =
            serde_json::from_value(call_rpc(&rpc_tx, LumosCommand::GetStatus).await.unwrap())
                .unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(st1.hdr_profiles_installed);
        assert_eq!(
            st1.monitors
                .iter()
                .find(|m| m.id == "HDR_MON")
                .unwrap()
                .active_backend,
            ColorBackendKind::Mhc2
        );
        assert_eq!(
            st1.monitors
                .iter()
                .find(|m| m.id == "ACM_MON")
                .unwrap()
                .active_backend,
            ColorBackendKind::Mhc2
        );
        assert_eq!(
            backend.active_wcs_profile(&hdr_mon.id).as_deref(),
            Some("Lumos_MHC2_3400K_100pct.icm")
        );
        assert_eq!(
            backend.active_wcs_profile(&acm_mon.id).as_deref(),
            Some("Lumos_MHC2_3400K_100pct.icm")
        );
        assert_eq!(
            backend.snapshotted_wcs_default(&hdr_mon.id),
            Some(Some("Dell_HDR_Calibrated.icm".to_string()))
        );
        assert_eq!(backend.apply_color_call_count(), gdi_calls_before);

        // Ensure >= 250ms passes before rapid drag burst, then verify >= 250ms pacing across drags.
        tokio::time::sleep(Duration::from_millis(260)).await;
        let events_before_drag = backend.mhc2_events().len();
        for (k, sw) in [(4400, 0.90f32), (3800, 0.80), (2800, 0.70)] {
            call_rpc(
                &rpc_tx,
                LumosCommand::SetOverride(SetOverrideParams {
                    monitor_id: Some("HDR_MON".to_string()),
                    kelvin: Some(k),
                    sw_brightness: Some(sw),
                    hw_brightness: None,
                    commit_hardware: false,
                }),
            )
            .await
            .unwrap();
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        // Only the leading edge (4400K_90pct) should have run within the <250ms window.
        tokio::time::sleep(Duration::from_millis(30)).await;
        let mid_events = &backend.mhc2_events()[events_before_drag..];
        assert_eq!(
            mid_events.len(),
            1,
            "rapid drags <250ms must pace WCS writes: {mid_events:?}"
        );
        assert_eq!(
            backend.active_wcs_profile(&hdr_mon.id).as_deref(),
            Some("Lumos_MHC2_4400K_90pct.icm")
        );

        // After >= 250ms window expires, trailing target (2800K_70pct) converges cleanly without intermediate 3800K.
        tokio::time::sleep(Duration::from_millis(260)).await;
        let post_events = &backend.mhc2_events()[events_before_drag..];
        assert_eq!(post_events.len(), 2);
        assert!(
            post_events[1].at.duration_since(post_events[0].at) >= Duration::from_millis(240),
            "consecutive WCS applies must respect >= 250ms pacing"
        );
        assert_eq!(
            backend.active_wcs_profile(&hdr_mon.id).as_deref(),
            Some("Lumos_MHC2_2800K_70pct.icm")
        );

        // Hardware DDC/CI brightness path on HDR monitor still works independently.
        call_rpc(
            &rpc_tx,
            LumosCommand::SetOverride(SetOverrideParams {
                monitor_id: Some("HDR_MON".to_string()),
                kelvin: None,
                sw_brightness: None,
                hw_brightness: Some(52),
                commit_hardware: true,
            }),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(backend.read_hardware_brightness(&hdr_mon).unwrap(), 52);

        // 3. Pause restores original default WCS profiles on HDR & ACM monitors.
        call_rpc(
            &rpc_tx,
            LumosCommand::SetPause(SetPauseParams {
                mode: PauseMode::Indefinite,
            }),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(
            backend.active_wcs_profile(&hdr_mon.id).as_deref(),
            Some("Dell_HDR_Calibrated.icm")
        );
        assert_eq!(backend.active_wcs_profile(&acm_mon.id), None);

        // ReturnToAuto re-applies after cooldown.
        tokio::time::sleep(Duration::from_millis(260)).await;
        call_rpc(&rpc_tx, LumosCommand::ReturnToAuto).await.unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(
            backend.active_wcs_profile(&hdr_mon.id).as_deref(),
            Some("Lumos_MHC2_3400K_100pct.icm")
        );

        // 4. BackendOverride::Disabled restores WCS profile cleanly and reports Disabled.
        let disabled_st_val = call_rpc(
            &rpc_tx,
            LumosCommand::UpdateConfig(UpdateConfigParams {
                patch: serde_json::json!({
                    "monitors": {
                        "ACM_MON": { "backend_override": "disabled" }
                    }
                }),
            }),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(backend.active_wcs_profile(&acm_mon.id), None);
        let disabled_st: DaemonStatus =
            serde_json::from_value(disabled_st_val["status"].clone()).unwrap();
        assert_eq!(
            disabled_st
                .monitors
                .iter()
                .find(|m| m.id == "ACM_MON")
                .unwrap()
                .active_backend,
            ColorBackendKind::Disabled
        );

        // 5. Switch HDR_MON back to SDR via DisplayChanged -> restores Dell_HDR_Calibrated.icm and applies GDI!
        let mut hdr_now_sdr = test_mon(false, true);
        hdr_now_sdr.id = MonitorId("HDR_MON".to_string());
        backend.set_monitors(vec![hdr_now_sdr.clone(), acm_mon.clone(), sdr_mon.clone()]);
        win32_tx.send(Win32Event::DisplayChanged).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            backend.active_wcs_profile(&hdr_mon.id).as_deref(),
            Some("Dell_HDR_Calibrated.icm")
        );
        let warm_3400 = build_gamma_ramp(kelvin_to_rgb(3400.0), 1.0, false).ramp;
        assert_eq!(backend.read_gamma_ramp(&hdr_now_sdr).unwrap(), warm_3400);

        // 6. Explicit BackendOverride::Mhc2 on SDR monitor uses Standard WCS mode, and hotplug removal restores it.
        call_rpc(
            &rpc_tx,
            LumosCommand::UpdateConfig(UpdateConfigParams {
                patch: serde_json::json!({
                    "monitors": {
                        "SDR_MON": { "backend_override": "mhc2" }
                    }
                }),
            }),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            backend.read_gamma_ramp(&sdr_mon).unwrap(),
            GammaRamp::neutral()
        );
        assert_eq!(
            backend.active_wcs_profile(&sdr_mon.id).as_deref(),
            Some("Lumos_MHC2_3400K_100pct.icm")
        );
        assert!(matches!(
            backend.mhc2_events().last().unwrap().action,
            MockMhc2Action::Applied {
                mode: Mhc2ColorMode::Standard,
                ..
            }
        ));

        // Hotplug removal of SDR_MON must restore its WCS association cleanly.
        backend.set_monitors(vec![hdr_now_sdr, acm_mon]);
        win32_tx.send(Win32Event::DisplayChanged).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(backend.active_wcs_profile(&sdr_mon.id), None);

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn custom_non_bank_hdr_tint_activates_when_preinstalled_and_falls_back_without_uac() {
        let mut cfg = LumosConfig::default();
        cfg.general.gamma_watchdog_interval_secs = 0;

        let mut hdr_mon = test_mon(true, false);
        hdr_mon.id = MonitorId("HDR_CUSTOM".to_string());

        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![hdr_mon.clone()]));
        backend.set_hdr_profiles_installed(true);
        backend.set_initial_wcs_default(&hdr_mon.id, Some("Orig_HDR.icm".to_string()));

        let (_win32_tx, win32_rx) = mpsc::unbounded_channel();
        let (rpc_tx, rpc_rx) = mpsc::channel(16);
        let (events_tx, _) = broadcast::channel(16);
        let (shutdown_watch_tx, _) = watch::channel(false);
        let shutdown_notify = Arc::new(Notify::new());

        let tmp_dir = std::env::temp_dir().join(format!(
            "lumos_coord_test_custom_mhc2_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        let _ = std::fs::create_dir_all(&tmp_dir);
        let opts = DaemonOptions {
            config_path: tmp_dir.join("config.toml"),
            sync_autostart: false,
            install_panic_hook: false,
            enable_console_ctrl: false,
            utc_offset_fn: Arc::new(|| 0),
            ..DaemonOptions::default()
        };

        let coord = Coordinator::initialize(
            opts,
            cfg,
            backend.clone(),
            None,
            win32_rx,
            rpc_rx,
            events_tx,
            shutdown_watch_tx,
            shutdown_notify,
        )
        .await;
        let run_handle = tokio::spawn(coord.run());
        tokio::time::sleep(Duration::from_millis(270)).await;

        // Applying darkroom (tint_rgb = [1.0, 0.12, 0.05], sw=60%) when custom profile is not installed
        // falls back cleanly to quantized bank 2000K_60pct (nearest 200K step to 1900K) without UAC prompts.
        call_rpc(
            &rpc_tx,
            LumosCommand::ApplyProfile(ApplyProfileParams {
                name: "darkroom".to_string(),
            }),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(
            backend.active_wcs_profile(&hdr_mon.id).as_deref(),
            Some("Lumos_MHC2_2000K_60pct.icm")
        );

        // Once custom profile is pre-installed, refreshing status / re-applying activates custom .icm.
        let custom_name =
            lumos_display::mhc2::CustomMhc2Key::from_state([1.0, 0.12, 0.05], 0.60).filename();
        backend.install_mock_custom_profile(&custom_name);
        tokio::time::sleep(Duration::from_millis(260)).await;
        call_rpc(
            &rpc_tx,
            LumosCommand::ApplyProfile(ApplyProfileParams {
                name: "darkroom".to_string(),
            }),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(
            backend.active_wcs_profile(&hdr_mon.id).as_deref(),
            Some(custom_name.as_str())
        );

        // Monitor CustomTintConfig on HDR also routes to pre-installed custom .icm.
        let tint_rgb = [1.0f32, 0.85, 0.70];
        let tint_name = lumos_display::mhc2::CustomMhc2Key::from_state(tint_rgb, 1.0).filename();
        backend.install_mock_custom_profile(&tint_name);
        tokio::time::sleep(Duration::from_millis(260)).await;
        call_rpc(&rpc_tx, LumosCommand::ReturnToAuto).await.unwrap();
        tokio::time::sleep(Duration::from_millis(260)).await;
        call_rpc(
            &rpc_tx,
            LumosCommand::UpdateConfig(UpdateConfigParams {
                patch: serde_json::json!({
                    "schedule": { "mode": "static", "day_kelvin": 6500, "day_brightness": 100 },
                    "monitors": {
                        "HDR_CUSTOM": {
                            "custom_tint": { "enabled": true, "r": 1.0, "g": 0.85, "b": 0.70 }
                        }
                    }
                }),
            }),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(
            backend.active_wcs_profile(&hdr_mon.id).as_deref(),
            Some(tint_name.as_str())
        );

        // Daemon exit via Shutdown restores original WCS default via reset_all().
        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        assert_eq!(
            backend.active_wcs_profile(&hdr_mon.id).as_deref(),
            Some("Orig_HDR.icm")
        );
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn rpc_update_config_rejects_referenced_profile_delete_and_clears_deleted_active_profile()
    {
        let mut cfg = LumosConfig::default();
        cfg.general.gamma_watchdog_interval_secs = 0;
        cfg.automation.transition_on_pause_ms = 0;
        cfg.profiles.insert(
            "focus_warm".to_string(),
            lumos_core::config::ProfileConfig {
                kelvin: 3600,
                software_brightness: 85,
                hardware_brightness: None,
                tint_rgb: None,
                hardware_rgb_gain: None,
                pinned_to_tray: false,
            },
        );
        cfg.app_rules.push(AppRule {
            process_name: "Code.exe".to_string(),
            action: AppRuleAction::Profile,
            profile_name: Some("focus_warm".to_string()),
        });

        let mon = test_mon(false, true);
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![mon]));
        let (_win32_tx, win32_rx) = mpsc::unbounded_channel();
        let (rpc_tx, rpc_rx) = mpsc::channel(16);
        let (events_tx, _) = broadcast::channel(16);
        let (shutdown_watch_tx, _) = watch::channel(false);
        let shutdown_notify = Arc::new(Notify::new());

        let tmp_dir = std::env::temp_dir().join(format!(
            "lumos_coord_test_profile_delete_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        let _ = std::fs::create_dir_all(&tmp_dir);
        let opts = DaemonOptions {
            config_path: tmp_dir.join("config.toml"),
            sync_autostart: false,
            install_panic_hook: false,
            enable_console_ctrl: false,
            utc_offset_fn: Arc::new(|| 0),
            ..DaemonOptions::default()
        };

        let coord = Coordinator::initialize(
            opts,
            cfg,
            backend,
            None,
            win32_rx,
            rpc_rx,
            events_tx,
            shutdown_watch_tx,
            shutdown_notify,
        )
        .await;
        let run_handle = tokio::spawn(coord.run());

        // Apply custom profile `focus_warm`.
        let st_applied: DaemonStatus = serde_json::from_value(
            call_rpc(
                &rpc_tx,
                LumosCommand::ApplyProfile(ApplyProfileParams {
                    name: "focus_warm".to_string(),
                }),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            st_applied.active_source,
            OverrideSource::ManualProfile {
                name: "focus_warm".to_owned()
            }
        );

        // Deleting `focus_warm` while referenced by an AppRule fails with RPC_INVALID_PARAMS.
        let delete_err = call_rpc(
            &rpc_tx,
            LumosCommand::UpdateConfig(UpdateConfigParams {
                patch: serde_json::json!({
                    "profiles": {
                        "focus_warm": null
                    }
                }),
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(delete_err.code, RPC_INVALID_PARAMS);

        // Removing the AppRule and then deleting `focus_warm` succeeds and clears stale active_profile.
        let delete_ok = call_rpc(
            &rpc_tx,
            LumosCommand::UpdateConfig(UpdateConfigParams {
                patch: serde_json::json!({
                    "app_rules": [],
                    "profiles": {
                        "focus_warm": null
                    }
                }),
            }),
        )
        .await
        .unwrap();
        let st_after: DaemonStatus = serde_json::from_value(delete_ok["status"].clone()).unwrap();
        assert_eq!(st_after.active_source, OverrideSource::Scheduled);

        // Re-creating a profile with the previously deleted name must NOT resurrect the stale active_profile.
        let recreated = call_rpc(
            &rpc_tx,
            LumosCommand::UpdateConfig(UpdateConfigParams {
                patch: serde_json::json!({
                    "profiles": {
                        "focus_warm": {
                            "kelvin": 3100,
                            "software_brightness": 80
                        }
                    }
                }),
            }),
        )
        .await
        .unwrap();
        let st_recreated: DaemonStatus =
            serde_json::from_value(recreated["status"].clone()).unwrap();
        assert_eq!(st_recreated.active_source, OverrideSource::Scheduled);

        // Built-in restore (removing override from `[profiles]`) works even when referenced by AppRule.
        let override_and_rule = call_rpc(
            &rpc_tx,
            LumosCommand::UpdateConfig(UpdateConfigParams {
                patch: serde_json::json!({
                    "profiles": {
                        "warm": {
                            "kelvin": 3000,
                            "software_brightness": 95
                        }
                    },
                    "app_rules": [
                        {
                            "process_name": "Code.exe",
                            "action": "profile",
                            "profile_name": "warm"
                        }
                    ]
                }),
            }),
        )
        .await
        .unwrap();
        let cfg_overridden: LumosConfig =
            serde_json::from_value(override_and_rule["config"].clone()).unwrap();
        assert_eq!(cfg_overridden.profiles["warm"].kelvin, 3000);

        let restored = call_rpc(
            &rpc_tx,
            LumosCommand::UpdateConfig(UpdateConfigParams {
                patch: serde_json::json!({
                    "profiles": {
                        "warm": null
                    }
                }),
            }),
        )
        .await
        .unwrap();
        let cfg_restored: LumosConfig = serde_json::from_value(restored["config"].clone()).unwrap();
        assert!(!cfg_restored.profiles.contains_key("warm"));
        assert_eq!(
            cfg_restored.resolve_profile("warm"),
            lumos_core::config::default_builtin_profile("warm")
        );

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn coordinator_reports_and_updates_live_hotkey_errors_across_update_config() {
        use lumos_core::config::HotkeysConfig;
        use lumos_win32::host::Win32HostOptions;
        use lumos_win32::hotkey::LumosHotkeys;

        let (external_hotkeys, ext_errs) = LumosHotkeys::new(&HotkeysConfig {
            toggle_pause: "Ctrl+Alt+Shift+F16".to_string(),
            temp_warmer: String::new(),
            temp_cooler: String::new(),
            brightness_up: String::new(),
            brightness_down: String::new(),
            ..HotkeysConfig::default()
        })
        .expect("claim F16 via external LumosHotkeys");
        assert!(ext_errs.is_empty());

        let mut cfg = LumosConfig::default();
        cfg.general.gamma_watchdog_interval_secs = 0;
        cfg.hotkeys = HotkeysConfig {
            toggle_pause: "Ctrl+Alt+Shift+F16".to_string(),
            temp_warmer: "NotARealKeyCombo".to_string(),
            temp_cooler: "Ctrl+Alt+Shift+F21".to_string(),
            brightness_up: "".to_string(),
            brightness_down: "".to_string(),
            ..HotkeysConfig::default()
        };

        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![test_mon(
            false, false,
        )]));
        let (win32_tx, win32_rx) = mpsc::unbounded_channel();
        let host_opts = Win32HostOptions {
            enable_power_window: true,
            enable_tray: false,
            enable_hotkeys: true,
            enable_window_watch: false,
            hotkeys: cfg.hotkeys.clone(),
            ..Win32HostOptions::default()
        };
        let win32_host =
            Win32HostHandle::spawn(host_opts, win32_tx).expect("spawn Win32HostHandle");

        let (rpc_tx, rpc_rx) = mpsc::channel(16);
        let (events_tx, mut events_rx) = broadcast::channel(32);
        let (shutdown_watch_tx, _shutdown_watch_rx) = watch::channel(false);
        let shutdown_notify = Arc::new(Notify::new());

        let tmp_dir =
            std::env::temp_dir().join(format!("lumos_coord_test_hotkeys_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        let _ = std::fs::create_dir_all(&tmp_dir);
        let opts = DaemonOptions {
            config_path: tmp_dir.join("config.toml"),
            sync_autostart: false,
            install_panic_hook: false,
            enable_console_ctrl: false,
            utc_offset_fn: Arc::new(|| 0),
            ..DaemonOptions::default()
        };

        let coord = Coordinator::initialize(
            opts,
            cfg,
            backend,
            Some(win32_host),
            win32_rx,
            rpc_rx,
            events_tx,
            shutdown_watch_tx,
            shutdown_notify,
        )
        .await;
        let run_handle = tokio::spawn(coord.run());

        // 1. Initial status reports OS conflict on toggle_pause and parse error on temp_warmer.
        let st_initial: DaemonStatus =
            serde_json::from_value(call_rpc(&rpc_tx, LumosCommand::GetStatus).await.unwrap())
                .unwrap();
        assert!(st_initial.hotkey_errors.contains_key("toggle_pause"));
        assert!(st_initial.hotkey_errors.contains_key("temp_warmer"));
        assert!(!st_initial.hotkey_errors.contains_key("temp_cooler"));

        // 2. Rebind toggle_pause cleanly and clear temp_warmer -> StateChanged & GetStatus clear errors.
        call_rpc(
            &rpc_tx,
            LumosCommand::UpdateConfig(UpdateConfigParams {
                patch: serde_json::json!({
                    "hotkeys": {
                        "toggle_pause": "Ctrl+Alt+Shift+F22",
                        "temp_warmer": ""
                    }
                }),
            }),
        )
        .await
        .unwrap();

        let cleared = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match events_rx.recv().await {
                    Ok(DaemonEvent::StateChanged(st)) if st.hotkey_errors.is_empty() => break st,
                    Ok(_) => continue,
                    Err(e) => panic!("events_rx error: {e}"),
                }
            }
        })
        .await
        .expect("timed out waiting for cleared hotkey_errors StateChanged");
        assert!(cleared.hotkey_errors.is_empty());

        // 3. Reintroduce an OS conflict + parse failure via UpdateConfig -> live telemetry updates.
        call_rpc(
            &rpc_tx,
            LumosCommand::UpdateConfig(UpdateConfigParams {
                patch: serde_json::json!({
                    "hotkeys": {
                        "brightness_up": "Ctrl+Alt+Shift+F16",
                        "brightness_down": "InvalidShortcutToken"
                    }
                }),
            }),
        )
        .await
        .unwrap();

        let errored = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match events_rx.recv().await {
                    Ok(DaemonEvent::StateChanged(st))
                        if st.hotkey_errors.contains_key("brightness_up")
                            && st.hotkey_errors.contains_key("brightness_down") =>
                    {
                        break st;
                    }
                    Ok(_) => continue,
                    Err(e) => panic!("events_rx error: {e}"),
                }
            }
        })
        .await
        .expect("timed out waiting for populated hotkey_errors StateChanged");
        assert_eq!(errored.hotkey_errors.len(), 2);

        let st_after: DaemonStatus =
            serde_json::from_value(call_rpc(&rpc_tx, LumosCommand::GetStatus).await.unwrap())
                .unwrap();
        assert_eq!(st_after.hotkey_errors, errored.hotkey_errors);

        drop(external_hotkeys);
        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn new_hotkey_actions_cycle_activate_and_reset_offset_only() {
        let mut cfg = LumosConfig::default();
        cfg.schedule.mode = ScheduleMode::Static;
        cfg.schedule.day_kelvin = 6500;
        cfg.schedule.schedule_hardware_brightness = false;
        cfg.general.gamma_watchdog_interval_secs = 0;
        cfg.automation.transition_on_pause_ms = 0;
        cfg.hotkeys.activate_profile_name = "darkroom".to_string();

        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![test_mon(
            false, false,
        )]));
        let (win32_tx, win32_rx) = mpsc::unbounded_channel();
        let (rpc_tx, rpc_rx) = mpsc::channel(16);
        let (events_tx, _events_rx) = broadcast::channel(32);
        let (shutdown_watch_tx, _shutdown_watch_rx) = watch::channel(false);
        let shutdown_notify = Arc::new(Notify::new());
        let tmp_dir = std::env::temp_dir().join(format!(
            "lumos_coord_test_new_hotkeys_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&tmp_dir);
        let opts = DaemonOptions {
            config_path: tmp_dir.join("config.toml"),
            sync_autostart: false,
            install_panic_hook: false,
            enable_console_ctrl: false,
            utc_offset_fn: Arc::new(|| 0),
            ..DaemonOptions::default()
        };
        let coord = Coordinator::initialize(
            opts,
            cfg,
            backend,
            None,
            win32_rx,
            rpc_rx,
            events_tx,
            shutdown_watch_tx,
            shutdown_notify,
        )
        .await;
        let run_handle = tokio::spawn(coord.run());

        async fn status(rpc_tx: &mpsc::Sender<IncomingRpc>) -> DaemonStatus {
            serde_json::from_value(call_rpc(rpc_tx, LumosCommand::GetStatus).await.unwrap())
                .unwrap()
        }
        async fn settle() {
            tokio::time::sleep(Duration::from_millis(80)).await;
        }

        // Quick-profile-cycle: None -> warm -> reading (canonical order).
        win32_tx
            .send(Win32Event::HotkeyAction(HotkeyAction::QuickProfileCycle))
            .unwrap();
        settle().await;
        assert_eq!(
            status(&rpc_tx).await.active_source,
            OverrideSource::ManualProfile {
                name: "warm".to_string()
            }
        );
        win32_tx
            .send(Win32Event::HotkeyAction(HotkeyAction::QuickProfileCycle))
            .unwrap();
        settle().await;
        assert_eq!(
            status(&rpc_tx).await.active_source,
            OverrideSource::ManualProfile {
                name: "reading".to_string()
            }
        );

        // Parameterized activate-profile resolves its name from live config.
        win32_tx
            .send(Win32Event::HotkeyAction(HotkeyAction::ActivateProfile))
            .unwrap();
        settle().await;
        assert_eq!(
            status(&rpc_tx).await.active_source,
            OverrideSource::ManualProfile {
                name: "darkroom".to_string()
            }
        );

        // Manual temp step cancels the profile into a master interactive offset.
        win32_tx
            .send(Win32Event::HotkeyAction(HotkeyAction::TempWarmer))
            .unwrap();
        settle().await;
        assert_eq!(
            status(&rpc_tx).await.active_source,
            OverrideSource::ManualInteractive
        );

        // Reset-offset hotkey clears the offset, back to schedule.
        win32_tx
            .send(Win32Event::HotkeyAction(HotkeyAction::ResetOffset))
            .unwrap();
        settle().await;
        assert_eq!(
            status(&rpc_tx).await.active_source,
            OverrideSource::Scheduled
        );

        // Reset-offset preserves Pause: offset set under pause, reset, resume
        // must land on Scheduled (not ManualInteractive).
        call_rpc(
            &rpc_tx,
            LumosCommand::SetPause(SetPauseParams {
                mode: PauseMode::Indefinite,
            }),
        )
        .await
        .unwrap();
        win32_tx
            .send(Win32Event::HotkeyAction(HotkeyAction::TempWarmer))
            .unwrap();
        settle().await;
        win32_tx
            .send(Win32Event::HotkeyAction(HotkeyAction::ResetOffset))
            .unwrap();
        settle().await;
        assert_eq!(
            status(&rpc_tx).await.active_source,
            OverrideSource::ManualPause
        );
        call_rpc(
            &rpc_tx,
            LumosCommand::SetPause(SetPauseParams {
                mode: PauseMode::None,
            }),
        )
        .await
        .unwrap();
        settle().await;
        assert_eq!(
            status(&rpc_tx).await.active_source,
            OverrideSource::Scheduled
        );

        // ResetOffset RPC performs the same offset-only clear.
        win32_tx
            .send(Win32Event::HotkeyAction(HotkeyAction::TempCooler))
            .unwrap();
        settle().await;
        assert_eq!(
            status(&rpc_tx).await.active_source,
            OverrideSource::ManualInteractive
        );
        call_rpc(&rpc_tx, LumosCommand::ResetOffset).await.unwrap();
        settle().await;
        assert_eq!(
            status(&rpc_tx).await.active_source,
            OverrideSource::Scheduled
        );

        // Unknown activate-profile name is a warned no-op.
        call_rpc(
            &rpc_tx,
            LumosCommand::UpdateConfig(UpdateConfigParams {
                patch: serde_json::json!({
                    "hotkeys": { "activate_profile_name": "no_such_profile" }
                }),
            }),
        )
        .await
        .unwrap();
        win32_tx
            .send(Win32Event::HotkeyAction(HotkeyAction::ActivateProfile))
            .unwrap();
        settle().await;
        assert_eq!(
            status(&rpc_tx).await.active_source,
            OverrideSource::Scheduled
        );

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn displays_calibration_custom_tint_backend_override_and_custom_mhc2_activation() {
        use lumos_display::{Mhc2ColorMode, MockMhc2Action};

        let mut cfg = LumosConfig::default();
        cfg.schedule.mode = ScheduleMode::Static;
        cfg.schedule.day_kelvin = 4000;
        cfg.schedule.day_brightness = 80;
        cfg.schedule.schedule_hardware_brightness = false;
        cfg.general.gamma_watchdog_interval_secs = 0;
        cfg.automation.transition_on_pause_ms = 0;

        let mut sdr_mon = test_mon(false, true);
        sdr_mon.id = MonitorId("SDR_CAL".to_string());

        let mut hdr_mon = test_mon(true, false);
        hdr_mon.id = MonitorId("HDR_CAL".to_string());
        hdr_mon.is_primary = false;

        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![
            sdr_mon.clone(),
            hdr_mon.clone(),
        ]));
        backend.set_hdr_profiles_installed(true);
        backend.set_initial_wcs_default(&hdr_mon.id, Some("Orig_HDR.icm".to_string()));

        let (_win32_tx, win32_rx) = mpsc::unbounded_channel();
        let (rpc_tx, rpc_rx) = mpsc::channel(32);
        let (events_tx, _) = broadcast::channel(32);
        let (shutdown_watch_tx, _) = watch::channel(false);
        let shutdown_notify = Arc::new(Notify::new());

        let tmp_dir =
            std::env::temp_dir().join(format!("lumos_coord_test_displays_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        let _ = std::fs::create_dir_all(&tmp_dir);
        let opts = DaemonOptions {
            config_path: tmp_dir.join("config.toml"),
            sync_autostart: false,
            install_panic_hook: false,
            enable_console_ctrl: false,
            utc_offset_fn: Arc::new(|| 0),
            ..DaemonOptions::default()
        };

        let coord = Coordinator::initialize(
            opts,
            cfg,
            backend.clone(),
            None,
            win32_rx,
            rpc_rx,
            events_tx,
            shutdown_watch_tx,
            shutdown_notify,
        )
        .await;
        let run_handle = tokio::spawn(coord.run());
        tokio::time::sleep(Duration::from_millis(40)).await;

        // 1. UpdateConfig rejects out-of-range offsets and custom tint values.
        let bad_k_off = call_rpc(
            &rpc_tx,
            LumosCommand::UpdateConfig(UpdateConfigParams {
                patch: serde_json::json!({
                    "monitors": { "SDR_CAL": { "kelvin_offset": 2500 } }
                }),
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(bad_k_off.code, RPC_INVALID_PARAMS);

        let bad_b_off = call_rpc(
            &rpc_tx,
            LumosCommand::UpdateConfig(UpdateConfigParams {
                patch: serde_json::json!({
                    "monitors": { "SDR_CAL": { "brightness_offset": -60 } }
                }),
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(bad_b_off.code, RPC_INVALID_PARAMS);

        let bad_tint = call_rpc(
            &rpc_tx,
            LumosCommand::UpdateConfig(UpdateConfigParams {
                patch: serde_json::json!({
                    "monitors": { "SDR_CAL": { "custom_tint": { "enabled": true, "r": 1.2, "g": 1.0, "b": 1.0 } } }
                }),
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(bad_tint.code, RPC_INVALID_PARAMS);

        // 2. SDR monitor applies kelvin_offset (+400 -> 4400K) * multiplicative custom_tint into GDI GammaRamp.
        call_rpc(
            &rpc_tx,
            LumosCommand::UpdateConfig(UpdateConfigParams {
                patch: serde_json::json!({
                    "monitors": {
                        "SDR_CAL": {
                            "friendly_name": "SDR Calibrated",
                            "kelvin_offset": 400,
                            "brightness_offset": -10,
                            "custom_tint": { "enabled": true, "r": 0.9, "g": 0.8, "b": 0.5 }
                        }
                    }
                }),
            }),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        // brightness_offset -10 now also shifts Software Brightness: 1.0 - 0.10 = 0.90.
        let base_4400 = kelvin_to_rgb(4400.0);
        let expected_sdr_ramp = build_gamma_ramp(
            [base_4400[0] * 0.9, base_4400[1] * 0.8, base_4400[2] * 0.5],
            0.90,
            false,
        )
        .ramp;
        assert_eq!(
            backend.read_gamma_ramp(&sdr_mon).unwrap(),
            expected_sdr_ramp
        );

        // 3. Preset Profile ("warm" = 3200K, no tint_rgb) composes with SDR_CAL Calibration
        // Offsets (3200+400=3600K, sw 100%-10pts=0.90) and multiplicatively with custom_tint.
        call_rpc(
            &rpc_tx,
            LumosCommand::ApplyProfile(ApplyProfileParams {
                name: "warm".to_string(),
            }),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(440)).await;
        let warm_rgb = kelvin_to_rgb(3600.0);
        let expected_warm_tinted = build_gamma_ramp(
            [warm_rgb[0] * 0.9, warm_rgb[1] * 0.8, warm_rgb[2] * 0.5],
            0.90,
            false,
        )
        .ramp;
        assert_eq!(
            backend.read_gamma_ramp(&sdr_mon).unwrap(),
            expected_warm_tinted
        );
        call_rpc(&rpc_tx, LumosCommand::ReturnToAuto).await.unwrap();
        tokio::time::sleep(Duration::from_millis(270)).await;

        // 4. BackendOverride switching on SDR_CAL: Auto(Gdi) -> Gdi -> Mhc2 -> Disabled -> Auto(Gdi).
        let set_sdr_backend = |mode: &'static str| {
            LumosCommand::UpdateConfig(UpdateConfigParams {
                patch: serde_json::json!({
                    "monitors": { "SDR_CAL": { "backend_override": mode } }
                }),
            })
        };

        let st_mhc2 = call_rpc(&rpc_tx, set_sdr_backend("mhc2")).await.unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(
            backend.read_gamma_ramp(&sdr_mon).unwrap(),
            GammaRamp::neutral()
        );
        let sdr_mhc2_status: DaemonStatus =
            serde_json::from_value(st_mhc2["status"].clone()).unwrap();
        assert_eq!(
            sdr_mhc2_status
                .monitors
                .iter()
                .find(|m| m.id == "SDR_CAL")
                .unwrap()
                .active_backend,
            ColorBackendKind::Mhc2
        );
        assert!(matches!(
            backend.mhc2_events().last().unwrap().action,
            MockMhc2Action::Applied {
                mode: Mhc2ColorMode::Standard,
                ..
            }
        ));

        let st_dis = call_rpc(&rpc_tx, set_sdr_backend("disabled"))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(backend.active_wcs_profile(&sdr_mon.id), None);
        let sdr_dis_status: DaemonStatus =
            serde_json::from_value(st_dis["status"].clone()).unwrap();
        assert_eq!(
            sdr_dis_status
                .monitors
                .iter()
                .find(|m| m.id == "SDR_CAL")
                .unwrap()
                .active_backend,
            ColorBackendKind::Disabled
        );

        let st_gdi = call_rpc(&rpc_tx, set_sdr_backend("gdi")).await.unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(
            backend.read_gamma_ramp(&sdr_mon).unwrap(),
            expected_sdr_ramp
        );
        let sdr_gdi_status: DaemonStatus =
            serde_json::from_value(st_gdi["status"].clone()).unwrap();
        assert_eq!(
            sdr_gdi_status
                .monitors
                .iter()
                .find(|m| m.id == "SDR_CAL")
                .unwrap()
                .active_backend,
            ColorBackendKind::Gdi
        );

        // 5. HDR monitor: enabling CustomTint falls back to bank 4000K_100pct until custom .icm is installed,
        // then GetStatus (triggered by UI RefreshAll after UAC install) immediately activates custom .icm.
        let hdr_rgb_base = kelvin_to_rgb(4000.0);
        let hdr_tinted_rgb = [
            hdr_rgb_base[0] * 1.0,
            hdr_rgb_base[1] * 0.85,
            hdr_rgb_base[2] * 0.70,
        ];
        let hdr_custom_name = CustomMhc2Key::from_state(hdr_tinted_rgb, 1.0).filename();

        call_rpc(
            &rpc_tx,
            LumosCommand::UpdateConfig(UpdateConfigParams {
                patch: serde_json::json!({
                    "monitors": {
                        "HDR_CAL": {
                            "friendly_name": "HDR Calibrated",
                            "custom_tint": { "enabled": true, "r": 1.0, "g": 0.85, "b": 0.70 }
                        }
                    }
                }),
            }),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(
            backend.active_wcs_profile(&hdr_mon.id).as_deref(),
            Some("Lumos_MHC2_4000K_100pct.icm")
        );

        backend.install_mock_custom_profile(&hdr_custom_name);
        tokio::time::sleep(Duration::from_millis(260)).await;
        call_rpc(&rpc_tx, LumosCommand::GetStatus).await.unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(
            backend.active_wcs_profile(&hdr_mon.id).as_deref(),
            Some(hdr_custom_name.as_str()),
            "GetStatus after custom MHC2 install must activate the custom profile"
        );

        // Switching HDR_CAL backend_override to Gdi restores WCS default and skips GDI cleanly.
        let hdr_gdi_st = call_rpc(
            &rpc_tx,
            LumosCommand::UpdateConfig(UpdateConfigParams {
                patch: serde_json::json!({
                    "monitors": { "HDR_CAL": { "backend_override": "gdi" } }
                }),
            }),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(
            backend.active_wcs_profile(&hdr_mon.id).as_deref(),
            Some("Orig_HDR.icm")
        );
        let hdr_gdi_decoded: DaemonStatus =
            serde_json::from_value(hdr_gdi_st["status"].clone()).unwrap();
        assert_eq!(
            hdr_gdi_decoded
                .monitors
                .iter()
                .find(|m| m.id == "HDR_CAL")
                .unwrap()
                .active_backend,
            ColorBackendKind::SkippedHdr
        );

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn daemon_exit_with_restore_gamma_false_restores_mhc2_original_profile() {
        // Regression (#4): with `restore_gamma_on_exit=false` the teardown queues WCS
        // restores and `shutdown_and_restore` used to clear them before the worker
        // drained the queue, losing the original-profile restore deterministically.
        let mut cfg = LumosConfig::default();
        cfg.schedule.mode = ScheduleMode::Static;
        cfg.schedule.day_kelvin = 4000;
        cfg.schedule.day_brightness = 100;
        cfg.schedule.schedule_hardware_brightness = false;
        cfg.general.gamma_watchdog_interval_secs = 0;
        cfg.general.restore_gamma_on_exit = false;
        cfg.automation.transition_on_pause_ms = 0;

        let mut hdr_mon = test_mon(true, false);
        hdr_mon.id = MonitorId("HDR_EXIT".to_string());

        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![hdr_mon.clone()]));
        backend.set_hdr_profiles_installed(true);
        backend.set_initial_wcs_default(&hdr_mon.id, Some("Orig_HDR.icm".to_string()));

        let (_win32_tx, win32_rx) = mpsc::unbounded_channel();
        let (rpc_tx, rpc_rx) = mpsc::channel(16);
        let (events_tx, _) = broadcast::channel(16);
        let (shutdown_watch_tx, _) = watch::channel(false);
        let shutdown_notify = Arc::new(Notify::new());

        let tmp_dir =
            std::env::temp_dir().join(format!("lumos_coord_test_exit_mhc2_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        let _ = std::fs::create_dir_all(&tmp_dir);
        let opts = DaemonOptions {
            config_path: tmp_dir.join("config.toml"),
            sync_autostart: false,
            install_panic_hook: false,
            enable_console_ctrl: false,
            utc_offset_fn: Arc::new(|| 0),
            ..DaemonOptions::default()
        };

        let coord = Coordinator::initialize(
            opts,
            cfg,
            backend.clone(),
            None,
            win32_rx,
            rpc_rx,
            events_tx,
            shutdown_watch_tx,
            shutdown_notify,
        )
        .await;
        let run_handle = tokio::spawn(coord.run());
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(
            backend.active_wcs_profile(&hdr_mon.id).as_deref(),
            Some("Lumos_MHC2_4000K_100pct.icm"),
            "HDR monitor should have the quantized Lumos MHC2 profile active before exit"
        );

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        assert_eq!(
            backend.active_wcs_profile(&hdr_mon.id).as_deref(),
            Some("Orig_HDR.icm"),
            "exit with restore_gamma_on_exit=false must restore the original WCS profile"
        );
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn acm_only_flip_emits_hdr_mode_changed_with_acm_active() {
        // Regression (#1): ACM flips used to emit no event at all (only HDR was watched).
        let mut cfg = LumosConfig::default();
        cfg.general.gamma_watchdog_interval_secs = 0;

        let mon = test_mon(false, false);
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![mon.clone()]));
        let (win32_tx, win32_rx) = mpsc::unbounded_channel();
        let (rpc_tx, rpc_rx) = mpsc::channel(16);
        let (events_tx, mut events_rx) = broadcast::channel(32);
        let (shutdown_watch_tx, _) = watch::channel(false);
        let shutdown_notify = Arc::new(Notify::new());

        let tmp_dir =
            std::env::temp_dir().join(format!("lumos_coord_test_acm_flip_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        let _ = std::fs::create_dir_all(&tmp_dir);
        let opts = DaemonOptions {
            config_path: tmp_dir.join("config.toml"),
            sync_autostart: false,
            install_panic_hook: false,
            enable_console_ctrl: false,
            utc_offset_fn: Arc::new(|| 0),
            ..DaemonOptions::default()
        };

        let coord = Coordinator::initialize(
            opts,
            cfg,
            backend.clone(),
            None,
            win32_rx,
            rpc_rx,
            events_tx,
            shutdown_watch_tx,
            shutdown_notify,
        )
        .await;
        let run_handle = tokio::spawn(coord.run());
        tokio::time::sleep(Duration::from_millis(30)).await;
        // Drain any initialization broadcasts so only the ACM flip is observed.
        while events_rx.try_recv().is_ok() {}

        let mut acm_mon = mon.clone();
        acm_mon.acm_active = true;
        acm_mon.supports_gdi_gamma = false;
        backend.set_monitors(vec![acm_mon]);
        win32_tx.send(Win32Event::DisplayChanged).unwrap();

        let mut saw_acm_event = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline && !saw_acm_event {
            match tokio::time::timeout(Duration::from_millis(200), events_rx.recv()).await {
                Ok(Ok(DaemonEvent::HdrModeChanged {
                    monitor_id,
                    hdr_active,
                    acm_active,
                })) => {
                    assert_eq!(monitor_id, mon.id.0);
                    assert!(!hdr_active, "ACM-only flip must keep hdr_active=false");
                    assert!(acm_active, "ACM-only flip must report acm_active=true");
                    saw_acm_event = true;
                }
                Ok(Ok(_)) => {}
                Ok(Err(err)) => panic!("events_rx error: {err}"),
                Err(_) => {}
            }
        }
        assert!(saw_acm_event, "expected HdrModeChanged for ACM-only flip");

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn hardware_rgb_gain_applies_persists_through_pause_and_resets_on_direct_set() {
        let mut cfg = LumosConfig::default();
        cfg.schedule.mode = ScheduleMode::Manual;
        cfg.general.gamma_watchdog_interval_secs = 0;
        cfg.automation.transition_on_pause_ms = 0;
        cfg.monitors.insert(
            "TEST_MON_1".to_string(),
            lumos_core::config::MonitorConfig {
                friendly_name: "Test Display".to_string(),
                sync_with_master: true,
                kelvin_offset: 0,
                brightness_offset: 0,
                backend_override: BackendOverride::Auto,
                custom_tint: lumos_core::config::CustomTintConfig::default(),
                hardware_rgb_gain: RgbGainPercent::new([80, 90, 100]),
                ..lumos_core::config::MonitorConfig::default()
            },
        );

        let mon = test_mon(false, true);
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![mon.clone()]));
        let (_win32_tx, win32_rx) = mpsc::unbounded_channel();
        let (rpc_tx, rpc_rx) = mpsc::channel(16);
        let (events_tx, _events_rx) = broadcast::channel(32);
        let (shutdown_watch_tx, _shutdown_watch_rx) = watch::channel(false);
        let shutdown_notify = Arc::new(Notify::new());

        let tmp_dir =
            std::env::temp_dir().join(format!("lumos_coord_test_rgb_gain_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        let _ = std::fs::create_dir_all(&tmp_dir);
        let opts = DaemonOptions {
            config_path: tmp_dir.join("config.toml"),
            sync_autostart: false,
            install_panic_hook: false,
            enable_console_ctrl: false,
            utc_offset_fn: Arc::new(|| 0),
            ..DaemonOptions::default()
        };

        let coord = Coordinator::initialize(
            opts,
            cfg,
            backend.clone(),
            None,
            win32_rx,
            rpc_rx,
            events_tx,
            shutdown_watch_tx,
            shutdown_notify,
        )
        .await;
        let run_handle = tokio::spawn(coord.run());

        // Startup enforcement: saved non-neutral gain reaches the panel and
        // capabilities are reported back in MonitorStatus.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline
            && backend.rgb_gain(&mon.id) != Some(RgbGainPercent::new([80, 90, 100]))
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            backend.rgb_gain(&mon.id),
            Some(RgbGainPercent::new([80, 90, 100]))
        );

        let status_val = call_rpc(&rpc_tx, LumosCommand::GetStatus).await.unwrap();
        let status: DaemonStatus = serde_json::from_value(status_val).unwrap();
        let caps = status.monitors[0]
            .rgb_gain_capabilities
            .expect("capabilities cached after probe");
        assert_eq!(caps.r, Some(100));

        // Pause leaves panel gains untouched (no neutralizing write).
        call_rpc(
            &rpc_tx,
            LumosCommand::SetPause(SetPauseParams {
                mode: PauseMode::Indefinite,
            }),
        )
        .await
        .unwrap();
        let calls_after_pause = backend.set_rgb_gain_call_count();
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(
            backend.rgb_gain(&mon.id),
            Some(RgbGainPercent::new([80, 90, 100]))
        );
        assert_eq!(backend.set_rgb_gain_call_count(), calls_after_pause);

        // Direct config set back to neutral applies after the debounce window.
        call_rpc(
            &rpc_tx,
            LumosCommand::SetPause(SetPauseParams {
                mode: PauseMode::None,
            }),
        )
        .await
        .unwrap();
        call_rpc(
            &rpc_tx,
            LumosCommand::UpdateConfig(UpdateConfigParams {
                patch: serde_json::json!({
                    "monitors": { "TEST_MON_1": { "hardware_rgb_gain": [100, 100, 100] } }
                }),
            }),
        )
        .await
        .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline
            && backend.rgb_gain(&mon.id) != Some(RgbGainPercent::new([100, 100, 100]))
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            backend.rgb_gain(&mon.id),
            Some(RgbGainPercent::new([100, 100, 100]))
        );

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    async fn spawn_test_coordinator(
        cfg: LumosConfig,
        backend: Arc<MockDisplayBackend>,
    ) -> (
        mpsc::UnboundedSender<Win32Event>,
        mpsc::Sender<IncomingRpc>,
        tokio::task::JoinHandle<()>,
        std::path::PathBuf,
    ) {
        spawn_test_coordinator_inner(cfg, backend, None).await
    }

    async fn spawn_test_coordinator_with_power_signal(
        cfg: LumosConfig,
        backend: Arc<MockDisplayBackend>,
        signal: Arc<dyn Fn() + Send + Sync>,
    ) -> (
        mpsc::UnboundedSender<Win32Event>,
        mpsc::Sender<IncomingRpc>,
        tokio::task::JoinHandle<()>,
        std::path::PathBuf,
    ) {
        spawn_test_coordinator_inner(cfg, backend, Some(signal)).await
    }

    async fn spawn_test_coordinator_inner(
        cfg: LumosConfig,
        backend: Arc<MockDisplayBackend>,
        power_signal: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> (
        mpsc::UnboundedSender<Win32Event>,
        mpsc::Sender<IncomingRpc>,
        tokio::task::JoinHandle<()>,
        std::path::PathBuf,
    ) {
        let (win32_tx, win32_rx) = mpsc::unbounded_channel();
        let (rpc_tx, rpc_rx) = mpsc::channel(16);
        let (events_tx, _events_rx) = broadcast::channel(32);
        let (shutdown_watch_tx, _shutdown_watch_rx) = watch::channel(false);
        let shutdown_notify = Arc::new(Notify::new());
        let tmp_dir = std::env::temp_dir().join(format!(
            "lumos_coord_identity_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::create_dir_all(&tmp_dir);
        let opts = DaemonOptions {
            config_path: tmp_dir.join("config.toml"),
            sync_autostart: false,
            install_panic_hook: false,
            enable_console_ctrl: false,
            utc_offset_fn: Arc::new(|| 0),
            monitor_power_off_signal: power_signal,
            ..DaemonOptions::default()
        };
        let coord = Coordinator::initialize(
            opts,
            cfg,
            backend,
            None,
            win32_rx,
            rpc_rx,
            events_tx,
            shutdown_watch_tx,
            shutdown_notify,
        )
        .await;
        let run_handle = tokio::spawn(coord.run());
        (win32_tx, rpc_tx, run_handle, tmp_dir)
    }

    fn identity_test_config() -> LumosConfig {
        let mut cfg = LumosConfig::default();
        cfg.schedule.mode = ScheduleMode::Manual;
        cfg.schedule.manual_sunrise = "06:30".to_string();
        cfg.schedule.manual_sunset = "18:00".to_string();
        cfg.schedule.day_kelvin = 6500;
        cfg.schedule.night_kelvin = 3200;
        cfg.general.gamma_watchdog_interval_secs = 0;
        cfg.automation.transition_on_pause_ms = 0;
        cfg
    }

    #[tokio::test(flavor = "current_thread")]
    async fn discrete_rpc_get_set_input_and_preset_with_caps_and_guard() {
        let cfg = identity_test_config();
        let mon = test_mon(false, true);
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![mon.clone()]));
        backend.set_ddc_capabilities(
            &mon.id,
            DdcCapabilities {
                color_presets: vec![0x01, 0x08],
                input_sources: vec![0x0F, 0x11, 0x12],
                vcp_codes: vec![0x14, 0x60],
                ..DdcCapabilities::default()
            },
        );
        backend.seed_input_source(&mon.id, 0x11);
        backend.seed_color_preset(&mon.id, 0x08);
        let (_win32_tx, rpc_tx, run_handle, tmp_dir) =
            spawn_test_coordinator(cfg, backend.clone()).await;

        // Wait for the async capabilities probe to land in status.
        let mut probed = false;
        for _ in 0..100 {
            let status: DaemonStatus =
                serde_json::from_value(call_rpc(&rpc_tx, LumosCommand::GetStatus).await.unwrap())
                    .unwrap();
            if status.monitors[0].ddc_capabilities.is_some()
                && status.monitors[0].input_source.is_none()
            {
                probed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(probed, "ddc capabilities probe never landed");

        // Reads return current value, standard label, and valid list.
        let got = call_rpc(
            &rpc_tx,
            LumosCommand::GetInputSource(GetInputSourceParams {
                monitor_id: mon.id.0.clone(),
            }),
        )
        .await
        .unwrap();
        assert_eq!(got["value"], 0x11);
        assert_eq!(got["label"], "HDMI 1");
        assert_eq!(got["valid_values"], serde_json::json!([0x0F, 0x11, 0x12]));

        let got = call_rpc(
            &rpc_tx,
            LumosCommand::GetColorPreset(GetColorPresetParams {
                monitor_id: mon.id.0.clone(),
            }),
        )
        .await
        .unwrap();
        assert_eq!(got["value"], 0x08);
        assert_eq!(got["label"], "6500K");

        // Unenumerated set value: invalid params, zero writes.
        let err = call_rpc(
            &rpc_tx,
            LumosCommand::SetInputSource(SetInputSourceParams {
                monitor_id: mon.id.0.clone(),
                value: 0x10,
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, RPC_INVALID_PARAMS);
        assert_eq!(backend.set_input_source_call_count(), 0);

        // Unknown monitor: invalid params, zero writes.
        let err = call_rpc(
            &rpc_tx,
            LumosCommand::SetColorPreset(SetColorPresetParams {
                monitor_id: "NOPE".to_owned(),
                value: 0x01,
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, RPC_INVALID_PARAMS);
        assert_eq!(backend.set_color_preset_call_count(), 0);

        // Valid writes land once through the worker guard.
        let set = call_rpc(
            &rpc_tx,
            LumosCommand::SetInputSource(SetInputSourceParams {
                monitor_id: mon.id.0.clone(),
                value: 0x12,
            }),
        )
        .await
        .unwrap();
        assert_eq!(set["status"], "written");
        assert_eq!(set["attempts"], 1);
        assert_eq!(backend.set_input_source_call_count(), 1);

        let set = call_rpc(
            &rpc_tx,
            LumosCommand::SetColorPreset(SetColorPresetParams {
                monitor_id: mon.id.0.clone(),
                value: 0x01,
            }),
        )
        .await
        .unwrap();
        assert_eq!(set["status"], "written");
        assert_eq!(backend.set_color_preset_call_count(), 1);

        // Same-value rewrite is guard-skipped without another write.
        let set = call_rpc(
            &rpc_tx,
            LumosCommand::SetColorPreset(SetColorPresetParams {
                monitor_id: mon.id.0.clone(),
                value: 0x01,
            }),
        )
        .await
        .unwrap();
        assert_eq!(set["status"], "skipped_by_guard");
        assert_eq!(backend.set_color_preset_call_count(), 1);

        // Status publishes the last-known currents.
        let status: DaemonStatus =
            serde_json::from_value(call_rpc(&rpc_tx, LumosCommand::GetStatus).await.unwrap())
                .unwrap();
        assert_eq!(status.monitors[0].input_source, Some(0x12));
        assert_eq!(status.monitors[0].color_preset, Some(0x01));

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn grayscale_desaturates_gdi_only_and_hotkey_toggle_restores_exact_colour() {
        let mut cfg = LumosConfig::default();
        cfg.schedule.mode = ScheduleMode::Static;
        cfg.schedule.day_kelvin = 3400;
        cfg.schedule.night_kelvin = 3400;
        cfg.schedule.day_brightness = 100;
        cfg.general.gamma_watchdog_interval_secs = 0;
        cfg.automation.transition_on_pause_ms = 0;

        let mut sdr = test_mon(false, true);
        sdr.id = MonitorId("SDR_1".to_string());
        let mut hdr = test_mon(true, true);
        hdr.id = MonitorId("HDR_1".to_string());
        hdr.is_primary = false;
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![
            sdr.clone(),
            hdr.clone(),
        ]));
        let (win32_tx, rpc_tx, run_handle, tmp_dir) =
            spawn_test_coordinator(cfg, backend.clone()).await;

        async fn wait_for_ramp(
            backend: &MockDisplayBackend,
            mon: &MonitorInfo,
            expected: &GammaRamp,
        ) {
            for _ in 0..40 {
                if backend.read_gamma_ramp(mon).unwrap() == *expected {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert_eq!(backend.read_gamma_ramp(mon).unwrap(), *expected);
        }

        let colour_ramp = build_gamma_ramp(kelvin_to_rgb(3400.0), 1.0, false).ramp;
        wait_for_ramp(&backend, &sdr, &colour_ramp).await;
        // The HDR monitor never takes a GDI ramp (mock readback stays
        // Unsupported) and its status target stays on the colour route.
        assert!(matches!(
            backend.read_gamma_ramp(&hdr),
            Err(lumos_display::DisplayError::Unsupported(_))
        ));
        let hdr_status: DaemonStatus =
            serde_json::from_value(call_rpc(&rpc_tx, LumosCommand::GetStatus).await.unwrap())
                .unwrap();
        let hdr_mon = hdr_status
            .monitors
            .iter()
            .find(|m| m.id == "HDR_1")
            .expect("hdr monitor in status");
        assert_ne!(hdr_mon.active_backend, ColorBackendKind::Gdi);
        assert_eq!(hdr_mon.current_kelvin, 3400);
        let gain_before = backend.set_rgb_gain_call_count();
        let hw_before = backend.set_hardware_call_count();

        // Enable via config patch: SDR ramp goes equal-channel grey, the
        // HDR monitor's picture is unchanged, no HW/RGB-gain writes fire.
        call_rpc(
            &rpc_tx,
            LumosCommand::UpdateConfig(UpdateConfigParams {
                patch: serde_json::json!({ "general": { "grayscale_enabled": true } }),
            }),
        )
        .await
        .unwrap();
        let grey_ramp =
            build_gamma_ramp(grayscale_rgb_multiplier(kelvin_to_rgb(3400.0)), 1.0, false).ramp;
        assert_eq!(grey_ramp.red, grey_ramp.green);
        assert_eq!(grey_ramp.green, grey_ramp.blue);
        wait_for_ramp(&backend, &sdr, &grey_ramp).await;
        assert!(matches!(
            backend.read_gamma_ramp(&hdr),
            Err(lumos_display::DisplayError::Unsupported(_))
        ));
        let hdr_status: DaemonStatus =
            serde_json::from_value(call_rpc(&rpc_tx, LumosCommand::GetStatus).await.unwrap())
                .unwrap();
        let hdr_mon = hdr_status
            .monitors
            .iter()
            .find(|m| m.id == "HDR_1")
            .expect("hdr monitor in status");
        assert_ne!(hdr_mon.active_backend, ColorBackendKind::Gdi);
        assert_eq!(hdr_mon.current_kelvin, 3400);
        assert_eq!(backend.set_rgb_gain_call_count(), gain_before);
        assert_eq!(backend.set_hardware_call_count(), hw_before);

        let status: DaemonStatus =
            serde_json::from_value(call_rpc(&rpc_tx, LumosCommand::GetStatus).await.unwrap())
                .unwrap();
        assert!(status.grayscale_enabled);

        // Drift restore re-queues the grey picture (transition.current is
        // desaturated pre-set_target, so watchdog/force paths agree).
        backend.corrupt_gamma_ramp(&sdr.id, GammaRamp::neutral());
        win32_tx.send(Win32Event::SessionUnlocked).unwrap();
        wait_for_ramp(&backend, &sdr, &grey_ramp).await;

        // Hotkey toggle off: exact prior colour ramp restored, toggle
        // persisted to the config file.
        win32_tx
            .send(Win32Event::HotkeyAction(HotkeyAction::ToggleGrayscale))
            .unwrap();
        wait_for_ramp(&backend, &sdr, &colour_ramp).await;
        let status: DaemonStatus =
            serde_json::from_value(call_rpc(&rpc_tx, LumosCommand::GetStatus).await.unwrap())
                .unwrap();
        assert!(!status.grayscale_enabled);
        let persisted = std::fs::read_to_string(tmp_dir.join("config.toml")).unwrap();
        assert!(
            persisted.contains("grayscale_enabled = false"),
            "hotkey toggle must persist: {persisted}"
        );
        assert_eq!(backend.set_rgb_gain_call_count(), gain_before);
        assert_eq!(backend.set_hardware_call_count(), hw_before);

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn discrete_rpc_on_block_ddcci_monitor_performs_zero_writes() {
        let mut cfg = identity_test_config();
        cfg.monitors.insert(
            "TEST_MON_1".to_owned(),
            MonitorConfig {
                block_ddcci: true,
                ..MonitorConfig::default()
            },
        );
        let mon = test_mon(false, true);
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![mon.clone()]));
        backend.set_ddc_capabilities(
            &mon.id,
            DdcCapabilities {
                input_sources: vec![0x11],
                color_presets: vec![0x01],
                vcp_codes: vec![0x14, 0x60],
                ..DdcCapabilities::default()
            },
        );
        backend.seed_input_source(&mon.id, 0x11);
        let (_win32_tx, rpc_tx, run_handle, tmp_dir) =
            spawn_test_coordinator(cfg, backend.clone()).await;

        let err = call_rpc(
            &rpc_tx,
            LumosCommand::SetInputSource(SetInputSourceParams {
                monitor_id: mon.id.0.clone(),
                value: 0x11,
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, RPC_INVALID_PARAMS);
        assert!(err.message.contains("blocked"), "err: {err:?}");

        let err = call_rpc(
            &rpc_tx,
            LumosCommand::GetColorPreset(GetColorPresetParams {
                monitor_id: mon.id.0.clone(),
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, RPC_INVALID_PARAMS);

        assert_eq!(backend.set_input_source_call_count(), 0);
        assert_eq!(backend.set_color_preset_call_count(), 0);
        let status: DaemonStatus =
            serde_json::from_value(call_rpc(&rpc_tx, LumosCommand::GetStatus).await.unwrap())
                .unwrap();
        assert_eq!(status.monitors[0].input_source, None);
        assert_eq!(status.monitors[0].color_preset, None);

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn coordinator_hw_range_mapping_reaches_backend_and_hotkey_steps_in_input_space() {
        // Range 20..80 with a +10 brightness offset (#68): the mapped
        // percent (not the raw input percent) must reach the backend, and
        // hotkey steps must move in mapped input space.
        let mut cfg = identity_test_config();
        cfg.monitors.insert(
            "TEST_MON_1".to_owned(),
            MonitorConfig {
                brightness_offset: 10,
                hardware_brightness_range_low: 20,
                hardware_brightness_range_high: 80,
                ..MonitorConfig::default()
            },
        );
        let mon = test_mon(false, true);
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![mon.clone()]));
        let (win32_tx, rpc_tx, run_handle, tmp_dir) =
            spawn_test_coordinator(cfg, backend.clone()).await;

        tokio::time::sleep(Duration::from_millis(60)).await;

        // Explicit per-monitor hardware set at input 100%: the range maps
        // it to 80% at the backend (offset is bypassed on explicit sets).
        call_rpc(
            &rpc_tx,
            LumosCommand::SetOverride(SetOverrideParams {
                monitor_id: Some(mon.id.0.clone()),
                kelvin: Some(4000),
                sw_brightness: None,
                hw_brightness: Some(100),
                commit_hardware: true,
            }),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(
            backend.read_hardware_brightness(&mon).unwrap(),
            80,
            "range-mapped percent must reach the backend write path"
        );

        // BrightnessDown: last_hw 80 inverse-maps to input 100, un-offset
        // (-10) -> 90, step -5 -> master input 85; master resolution
        // re-applies the offset (95) and the range maps 95 -> 77.
        win32_tx
            .send(Win32Event::HotkeyAction(HotkeyAction::BrightnessDown))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            backend.read_hardware_brightness(&mon).unwrap(),
            77,
            "hotkey step must move in mapped input space (offsets before mapping)"
        );

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn coordinator_skip_auto_apply_gets_no_automatic_targets_but_accepts_manual_sets() {
        let mut cfg = identity_test_config();
        cfg.monitors.insert(
            "TEST_MON_1".to_owned(),
            MonitorConfig {
                display_name: "Desk Left".to_owned(),
                hidden: true,
                skip_auto_apply: true,
                ..MonitorConfig::default()
            },
        );
        let mon = test_mon(false, true);
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![mon.clone()]));
        let (_win32_tx, rpc_tx, run_handle, tmp_dir) =
            spawn_test_coordinator(cfg, backend.clone()).await;

        // Startup/scheduled targets must not touch the skipped monitor.
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(backend.apply_color_call_count(), 0);
        assert_eq!(backend.set_hardware_call_count(), 0);

        let status: DaemonStatus =
            serde_json::from_value(call_rpc(&rpc_tx, LumosCommand::GetStatus).await.unwrap())
                .unwrap();
        assert_eq!(
            status.monitors[0].override_source,
            OverrideSource::SkipAutoApply
        );
        assert_eq!(status.monitors[0].friendly_name, "Desk Left");
        assert!(status.monitors[0].hidden);

        // Preset-profile activation is automatic for this monitor -> still skipped.
        call_rpc(
            &rpc_tx,
            LumosCommand::ApplyProfile(ApplyProfileParams {
                name: "reading".to_string(),
            }),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(backend.apply_color_call_count(), 0);
        assert_eq!(backend.set_hardware_call_count(), 0);
        call_rpc(&rpc_tx, LumosCommand::ReturnToAuto).await.unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(backend.apply_color_call_count(), 0);

        // Explicit per-monitor manual set still works (software + hardware commit).
        call_rpc(
            &rpc_tx,
            LumosCommand::SetOverride(SetOverrideParams {
                monitor_id: Some(mon.id.0.clone()),
                kelvin: Some(4000),
                sw_brightness: Some(0.8),
                hw_brightness: Some(55),
                commit_hardware: false,
            }),
        )
        .await
        .unwrap();
        call_rpc(
            &rpc_tx,
            LumosCommand::SetOverride(SetOverrideParams {
                monitor_id: Some(mon.id.0.clone()),
                kelvin: None,
                sw_brightness: None,
                hw_brightness: None,
                commit_hardware: true,
            }),
        )
        .await
        .unwrap();
        // MonitorIndependent transition runs 250 ms; wait for it to settle.
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            backend.apply_color_call_count() > 0,
            "manual set must apply color"
        );
        let cmd = backend.last_command(&mon.id).expect("manual color applied");
        assert!((cmd.software_brightness - 0.8).abs() < 1e-6);
        assert_eq!(backend.read_hardware_brightness(&mon).unwrap(), 55);

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn coordinator_excluded_monitor_gets_no_automatic_writes_but_manual_set_writes_once() {
        let mut cfg = identity_test_config();
        cfg.monitors.insert(
            "TEST_MON_1".to_owned(),
            MonitorConfig {
                excluded: true,
                ..MonitorConfig::default()
            },
        );
        let mon = test_mon(false, true);
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![mon.clone()]));
        let (_win32_tx, rpc_tx, run_handle, tmp_dir) =
            spawn_test_coordinator(cfg, backend.clone()).await;

        // Boot with the flag set: the first resolved target becomes the
        // snapshot, but no automatic write applies it.
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(backend.apply_color_call_count(), 0);
        assert_eq!(backend.set_hardware_call_count(), 0);
        assert_eq!(backend.set_rgb_gain_call_count(), 0);
        let status: DaemonStatus =
            serde_json::from_value(call_rpc(&rpc_tx, LumosCommand::GetStatus).await.unwrap())
                .unwrap();
        assert_eq!(status.monitors[0].override_source, OverrideSource::Excluded);

        // Profile activation, return-to-auto, and global Pause are all
        // automatic w.r.t. the excluded monitor: zero writes.
        call_rpc(
            &rpc_tx,
            LumosCommand::ApplyProfile(ApplyProfileParams {
                name: "reading".to_string(),
            }),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(backend.apply_color_call_count(), 0);
        assert_eq!(backend.set_hardware_call_count(), 0);
        call_rpc(&rpc_tx, LumosCommand::ReturnToAuto).await.unwrap();
        call_rpc(
            &rpc_tx,
            LumosCommand::SetPause(SetPauseParams {
                mode: PauseMode::Indefinite,
            }),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(backend.apply_color_call_count(), 0);
        assert_eq!(backend.set_hardware_call_count(), 0);
        assert_eq!(backend.set_rgb_gain_call_count(), 0);
        let status: DaemonStatus =
            serde_json::from_value(call_rpc(&rpc_tx, LumosCommand::GetStatus).await.unwrap())
                .unwrap();
        assert_eq!(status.monitors[0].override_source, OverrideSource::Excluded);
        call_rpc(
            &rpc_tx,
            LumosCommand::SetPause(SetPauseParams {
                mode: PauseMode::None,
            }),
        )
        .await
        .unwrap();

        // Explicit per-monitor manual set updates the snapshot and writes
        // hardware exactly once through the guarded interactive path.
        let hw_before = backend.set_hardware_call_count();
        call_rpc(
            &rpc_tx,
            LumosCommand::SetOverride(SetOverrideParams {
                monitor_id: Some(mon.id.0.clone()),
                kelvin: Some(4000),
                sw_brightness: Some(0.8),
                hw_brightness: Some(55),
                commit_hardware: false,
            }),
        )
        .await
        .unwrap();
        call_rpc(
            &rpc_tx,
            LumosCommand::SetOverride(SetOverrideParams {
                monitor_id: Some(mon.id.0.clone()),
                kelvin: None,
                sw_brightness: None,
                hw_brightness: None,
                commit_hardware: true,
            }),
        )
        .await
        .unwrap();
        // MonitorIndependent transition runs 250 ms; wait for it to settle.
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            backend.apply_color_call_count() > 0,
            "manual set must apply color"
        );
        assert_eq!(
            backend.set_hardware_call_count() - hw_before,
            1,
            "manual hardware set must write exactly once"
        );
        let cmd = backend.last_command(&mon.id).expect("manual color applied");
        assert!((cmd.software_brightness - 0.8).abs() < 1e-6);
        assert_eq!(backend.read_hardware_brightness(&mon).unwrap(), 55);

        // After the manual set, automatic events again produce zero writes
        // (the updated snapshot survives clearing the override).
        let color_before = backend.apply_color_call_count();
        let hw_before = backend.set_hardware_call_count();
        call_rpc(&rpc_tx, LumosCommand::ReturnToAuto).await.unwrap();
        call_rpc(
            &rpc_tx,
            LumosCommand::SetPause(SetPauseParams {
                mode: PauseMode::Indefinite,
            }),
        )
        .await
        .unwrap();
        call_rpc(
            &rpc_tx,
            LumosCommand::ApplyProfile(ApplyProfileParams {
                name: "darkroom".to_string(),
            }),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(backend.apply_color_call_count(), color_before);
        assert_eq!(backend.set_hardware_call_count(), hw_before);
        assert_eq!(backend.set_rgb_gain_call_count(), 0);
        let status: DaemonStatus =
            serde_json::from_value(call_rpc(&rpc_tx, LumosCommand::GetStatus).await.unwrap())
                .unwrap();
        assert_eq!(status.monitors[0].override_source, OverrideSource::Excluded);

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn coordinator_block_ddcci_routes_brightness_to_software_without_hardware_or_gain_writes()
    {
        use lumos_display::{DdcCapabilities, VcpRange};
        let mut cfg = identity_test_config();
        cfg.monitors.insert(
            "TEST_MON_1".to_owned(),
            MonitorConfig {
                block_ddcci: true,
                hardware_rgb_gain: RgbGainPercent([80, 90, 100]),
                ..MonitorConfig::default()
            },
        );
        let mon = test_mon(false, true);
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![mon.clone()]));
        // Seeded panel contrast must NOT be read proactively for a
        // block-DDC monitor (live-read gating on !block_ddcci).
        backend.set_ddc_capabilities(
            &mon.id,
            DdcCapabilities {
                contrast: Some(VcpRange::new(0, 100)),
                vcp_codes: vec![0x10, 0x12],
                ..DdcCapabilities::default()
            },
        );
        backend.set_contrast(&mon.id, 33);
        let (_win32_tx, rpc_tx, run_handle, tmp_dir) =
            spawn_test_coordinator(cfg, backend.clone()).await;

        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(backend.set_hardware_call_count(), 0);
        assert_eq!(backend.set_rgb_gain_call_count(), 0);
        let status: DaemonStatus =
            serde_json::from_value(call_rpc(&rpc_tx, LumosCommand::GetStatus).await.unwrap())
                .unwrap();
        // Blocked DDC/CI is never probed for gain capabilities by the coordinator.
        assert!(status.monitors[0].rgb_gain_capabilities.is_none());
        assert!(status.monitors[0].ddc_capabilities.is_none());
        assert_eq!(status.monitors[0].hardware_contrast_percent, None);

        // Profile hw 65% / sw 90% folds onto the software path: 0.90 * 0.65 = 0.585.
        call_rpc(
            &rpc_tx,
            LumosCommand::ApplyProfile(ApplyProfileParams {
                name: "reading".to_string(),
            }),
        )
        .await
        .unwrap();
        // ManualProfile transition runs 400 ms; wait for it to settle.
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert_eq!(backend.set_hardware_call_count(), 0);
        assert_eq!(backend.set_rgb_gain_call_count(), 0);
        let cmd = backend
            .last_command(&mon.id)
            .expect("software fallback applied");
        assert!((cmd.software_brightness - 0.585).abs() < 1e-3);

        // Explicit hardware-brightness manual set also falls back to software.
        call_rpc(&rpc_tx, LumosCommand::ReturnToAuto).await.unwrap();
        call_rpc(
            &rpc_tx,
            LumosCommand::SetOverride(SetOverrideParams {
                monitor_id: Some(mon.id.0.clone()),
                kelvin: None,
                sw_brightness: None,
                hw_brightness: Some(30),
                commit_hardware: false,
            }),
        )
        .await
        .unwrap();
        call_rpc(
            &rpc_tx,
            LumosCommand::SetOverride(SetOverrideParams {
                monitor_id: Some(mon.id.0.clone()),
                kelvin: None,
                sw_brightness: None,
                hw_brightness: None,
                commit_hardware: true,
            }),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(backend.set_hardware_call_count(), 0);
        assert_eq!(backend.set_rgb_gain_call_count(), 0);
        let cmd = backend
            .last_command(&mon.id)
            .expect("software fallback applied");
        assert!((cmd.software_brightness - 0.30).abs() < 1e-3);

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    async fn manual_hw_commit(
        rpc_tx: &mpsc::Sender<IncomingRpc>,
        monitor_id: &str,
        pct: u8,
    ) -> Result<(), RpcError> {
        call_rpc(
            rpc_tx,
            LumosCommand::SetOverride(SetOverrideParams {
                monitor_id: Some(monitor_id.to_string()),
                kelvin: None,
                sw_brightness: None,
                hw_brightness: Some(pct),
                commit_hardware: false,
            }),
        )
        .await?;
        call_rpc(
            rpc_tx,
            LumosCommand::SetOverride(SetOverrideParams {
                monitor_id: Some(monitor_id.to_string()),
                kelvin: None,
                sw_brightness: None,
                hw_brightness: None,
                commit_hardware: true,
            }),
        )
        .await
        .map(|_| ())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn coordinator_hdr_sdr_capable_monitor_prefers_sdr_white_without_ddc_double_dim() {
        let cfg = identity_test_config();
        let mon = test_mon(true, true);
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![mon.clone()]));
        backend.set_sdr_white_path_available(&mon.id, true);
        let (_win32_tx, rpc_tx, run_handle, tmp_dir) =
            spawn_test_coordinator(cfg, backend.clone()).await;

        tokio::time::sleep(Duration::from_millis(80)).await;
        let sdr0 = backend.sdr_white_write_count();
        let attempts0 = backend.sdr_white_attempt_count();
        let hw0 = backend.set_hardware_call_count();

        manual_hw_commit(&rpc_tx, &mon.id.0, 55).await.unwrap();
        // MonitorIndependent transition runs 250 ms; wait for it to settle.
        tokio::time::sleep(Duration::from_millis(800)).await;

        assert_eq!(backend.sdr_white_write_count() - sdr0, 1);
        assert_eq!(backend.sdr_white_attempt_count() - attempts0, 1);
        assert_eq!(backend.set_hardware_call_count() - hw0, 0);
        assert_eq!(backend.sdr_white_percent(&mon.id), Some(55));

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn coordinator_hdr_sdr_failure_falls_back_to_ddc_and_sticks() {
        let cfg = identity_test_config();
        let mon = test_mon(true, true);
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![mon.clone()]));
        backend.set_sdr_white_path_available(&mon.id, true);
        let (_win32_tx, rpc_tx, run_handle, tmp_dir) =
            spawn_test_coordinator(cfg, backend.clone()).await;

        tokio::time::sleep(Duration::from_millis(80)).await;
        // Fail the SDR path only after startup settles, so the capability
        // loss is observed on the manual commit below.
        backend.set_sdr_white_fails(&mon.id, true);
        let attempts0 = backend.sdr_white_attempt_count();
        let writes0 = backend.sdr_white_write_count();
        let hw0 = backend.set_hardware_call_count();

        manual_hw_commit(&rpc_tx, &mon.id.0, 55).await.unwrap();
        tokio::time::sleep(Duration::from_millis(800)).await;

        // One SDR attempt, then DDC/CI carries the same target value.
        assert_eq!(backend.sdr_white_attempt_count() - attempts0, 1);
        assert_eq!(backend.sdr_white_write_count() - writes0, 0);
        assert_eq!(backend.set_hardware_call_count() - hw0, 1);
        assert_eq!(backend.read_hardware_brightness(&mon).unwrap(), 55);

        // Capability loss sticks: the next commit goes straight to DDC.
        manual_hw_commit(&rpc_tx, &mon.id.0, 45).await.unwrap();
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert_eq!(backend.sdr_white_attempt_count() - attempts0, 1);
        assert_eq!(backend.set_hardware_call_count() - hw0, 2);

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn coordinator_block_ddcci_suppresses_hdr_sdr_white_route() {
        let mut cfg = identity_test_config();
        cfg.monitors.insert(
            "TEST_MON_1".to_owned(),
            MonitorConfig {
                block_ddcci: true,
                ..MonitorConfig::default()
            },
        );
        // HDR-only monitor: SDR-white would be its only hardware route.
        let mon = test_mon(true, false);
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![mon.clone()]));
        backend.set_sdr_white_path_available(&mon.id, true);
        let (_win32_tx, rpc_tx, run_handle, tmp_dir) =
            spawn_test_coordinator(cfg, backend.clone()).await;

        tokio::time::sleep(Duration::from_millis(80)).await;
        manual_hw_commit(&rpc_tx, &mon.id.0, 55).await.unwrap();
        tokio::time::sleep(Duration::from_millis(800)).await;

        assert_eq!(backend.sdr_white_attempt_count(), 0);
        assert_eq!(backend.sdr_white_write_count(), 0);
        assert_eq!(backend.set_hardware_call_count(), 0);

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn coordinator_hdr_only_sdr_capable_monitor_gets_hardware_writes() {
        let cfg = identity_test_config();
        // HDR-only monitor: no DDC/CI, no WMI â€” SDR-white is the only route.
        let mon = test_mon(true, false);
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![mon.clone()]));
        backend.set_sdr_white_path_available(&mon.id, true);
        let (_win32_tx, rpc_tx, run_handle, tmp_dir) =
            spawn_test_coordinator(cfg, backend.clone()).await;

        tokio::time::sleep(Duration::from_millis(80)).await;
        let attempts0 = backend.sdr_white_attempt_count();
        let writes0 = backend.sdr_white_write_count();

        manual_hw_commit(&rpc_tx, &mon.id.0, 55).await.unwrap();
        tokio::time::sleep(Duration::from_millis(800)).await;

        assert_eq!(backend.sdr_white_attempt_count() - attempts0, 1);
        assert_eq!(backend.sdr_white_write_count() - writes0, 1);
        assert_eq!(backend.set_hardware_call_count(), 0);
        assert_eq!(backend.sdr_white_percent(&mon.id), Some(55));

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn coordinator_schedule_preview_writes_gamma_only_and_restores_on_exit() {
        let mut cfg = identity_test_config();
        // Day (12:00) is ahead of the test wall-clock night potential; the
        // synthetic target must still be gamma-only, never the scheduled HW.
        cfg.schedule.schedule_hardware_brightness = true;
        let mon = test_mon(false, true);
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![mon.clone()]));
        let (_win32_tx, rpc_tx, run_handle, tmp_dir) =
            spawn_test_coordinator(cfg, backend.clone()).await;

        tokio::time::sleep(Duration::from_millis(80)).await;
        let color0 = backend.apply_color_call_count();
        let hw0 = backend.set_hardware_call_count();
        let gain0 = backend.set_rgb_gain_call_count();
        let mhc2_0 = backend.apply_mhc2_call_count();
        let pre = backend.last_command(&mon.id).expect("startup color");
        let pre_kelvin_ramp = backend.read_gamma_ramp(&mon).unwrap();

        // Local 21:30 (offset 0) is night plateau: 3200K, 35% brightness.
        let night_at = chrono::Utc
            .with_ymd_and_hms(2026, 6, 15, 21, 30, 0)
            .unwrap();
        let st: DaemonStatus = serde_json::from_value(
            call_rpc(
                &rpc_tx,
                LumosCommand::SetSchedulePreview(SetSchedulePreviewParams { at: night_at }),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert!(st.schedule_preview_active);
        tokio::time::sleep(Duration::from_millis(80)).await;

        assert!(
            backend.apply_color_call_count() > color0,
            "preview must queue gamma/software color"
        );
        assert_eq!(
            backend.set_hardware_call_count(),
            hw0,
            "zero DDC/WMI writes"
        );
        assert_eq!(
            backend.set_rgb_gain_call_count(),
            gain0,
            "zero RGB-gain writes"
        );
        assert_eq!(backend.apply_mhc2_call_count(), mhc2_0, "zero MHC2 writes");
        let previewed = backend.last_command(&mon.id).expect("preview color");
        assert!((previewed.software_brightness - 0.35).abs() < 1e-3);
        assert_eq!(
            backend.read_gamma_ramp(&mon).unwrap(),
            build_gamma_ramp(kelvin_to_rgb(3200.0), 0.35, false).ramp
        );

        // Config is never written by previewing.
        let cfg_json = call_rpc(&rpc_tx, LumosCommand::GetConfig).await.unwrap();
        let live_cfg: LumosConfig = serde_json::from_value(cfg_json).unwrap();
        assert_eq!(live_cfg.schedule.night_kelvin, 3200);
        assert_eq!(live_cfg.schedule.day_kelvin, 6500);
        assert_eq!(live_cfg.schedule.manual_sunset, "18:00");

        // Exit restores the pre-preview target.
        let st: DaemonStatus = serde_json::from_value(
            call_rpc(&rpc_tx, LumosCommand::ClearSchedulePreview)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(!st.schedule_preview_active);
        tokio::time::sleep(Duration::from_millis(80)).await;
        let restored = backend.last_command(&mon.id).expect("restored color");
        assert!((restored.rgb_multiplier[0] - pre.rgb_multiplier[0]).abs() < 1e-6);
        assert!((restored.software_brightness - pre.software_brightness).abs() < 1e-6);
        let _ = pre_kelvin_ramp;

        // A later mutating RPC (ReturnToAuto) also exits preview mode.
        call_rpc(
            &rpc_tx,
            LumosCommand::SetSchedulePreview(SetSchedulePreviewParams { at: night_at }),
        )
        .await
        .unwrap();
        let st: DaemonStatus =
            serde_json::from_value(call_rpc(&rpc_tx, LumosCommand::GetStatus).await.unwrap())
                .unwrap();
        assert!(st.schedule_preview_active);
        call_rpc(&rpc_tx, LumosCommand::ReturnToAuto).await.unwrap();
        let st: DaemonStatus =
            serde_json::from_value(call_rpc(&rpc_tx, LumosCommand::GetStatus).await.unwrap())
                .unwrap();
        assert!(!st.schedule_preview_active);

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn coordinator_preview_exits_via_timed_profile_failed_rpc_and_tray_mutation() {
        let mut cfg = identity_test_config();
        cfg.schedule.schedule_hardware_brightness = true;
        let mon = test_mon(false, true);
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![mon.clone()]));
        let (win32_tx, rpc_tx, run_handle, tmp_dir) =
            spawn_test_coordinator(cfg, backend.clone()).await;

        tokio::time::sleep(Duration::from_millis(80)).await;
        let night_at = chrono::Utc
            .with_ymd_and_hms(2026, 6, 15, 21, 30, 0)
            .unwrap();
        call_rpc(
            &rpc_tx,
            LumosCommand::SetSchedulePreview(SetSchedulePreviewParams { at: night_at }),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        let previewed = backend.last_command(&mon.id).expect("preview color");
        assert!((previewed.software_brightness - 0.35).abs() < 1e-3);

        // A timed-profile activation is mutating: it exits the preview.
        let st: DaemonStatus = serde_json::from_value(
            call_rpc(
                &rpc_tx,
                LumosCommand::SetTimedProfile(SetTimedProfileParams {
                    name: "movie".to_string(),
                    minutes: 30,
                }),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert!(!st.schedule_preview_active);
        assert_eq!(st.timed_profile_name.as_deref(), Some("movie"));
        tokio::time::sleep(Duration::from_millis(80)).await;
        let timed = backend.last_command(&mon.id).expect("timed color");
        assert!(
            (timed.software_brightness - 1.0).abs() < 1e-3,
            "timed target applied, not the preview target: {}",
            timed.software_brightness
        );

        // Establish a deterministic live target (neutral profile), then
        // preview again and fire a *failing* mutating RPC: the preview
        // exit must still reconcile back to the live target in the same
        // handling, not strand the preview colour with the flag cleared.
        call_rpc(&rpc_tx, LumosCommand::ReturnToAuto).await.unwrap();
        call_rpc(
            &rpc_tx,
            LumosCommand::ApplyProfile(ApplyProfileParams {
                name: "neutral".to_string(),
            }),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        // Poll until the live profile animation converges on 6500K/sw 1.0
        // so the captured "live" command is the settled target.
        let neutral_rgb = kelvin_to_rgb(6500.0);
        let live_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let mut live = backend.last_command(&mon.id).expect("live color");
        while tokio::time::Instant::now() < live_deadline
            && ((live.software_brightness - 1.0).abs() >= 1e-3
                || (live.rgb_multiplier[2] - neutral_rgb[2]).abs() >= 1e-3)
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
            live = backend.last_command(&mon.id).expect("live color");
        }
        assert!((live.software_brightness - 1.0).abs() < 1e-3);
        assert!((live.rgb_multiplier[2] - neutral_rgb[2]).abs() < 1e-3);

        call_rpc(
            &rpc_tx,
            LumosCommand::SetSchedulePreview(SetSchedulePreviewParams { at: night_at }),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        let err = call_rpc(
            &rpc_tx,
            LumosCommand::SetOverride(SetOverrideParams {
                monitor_id: None,
                kelvin: Some(500),
                sw_brightness: None,
                hw_brightness: None,
                commit_hardware: false,
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, RPC_INVALID_PARAMS);
        let st: DaemonStatus =
            serde_json::from_value(call_rpc(&rpc_tx, LumosCommand::GetStatus).await.unwrap())
                .unwrap();
        assert!(!st.schedule_preview_active);
        // The live (profile-tier) target animates back over ~400ms;
        // poll until the transition converges on it.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let mut restored = backend.last_command(&mon.id).expect("restored color");
        while tokio::time::Instant::now() < deadline
            && ((restored.software_brightness - live.software_brightness).abs() >= 1e-6
                || (restored.rgb_multiplier[2] - live.rgb_multiplier[2]).abs() >= 1e-3)
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
            restored = backend.last_command(&mon.id).expect("restored color");
        }
        assert!(
            (restored.software_brightness - live.software_brightness).abs() < 1e-6,
            "failed mutation must restore live target, got sw {}",
            restored.software_brightness
        );
        assert!((restored.rgb_multiplier[0] - live.rgb_multiplier[0]).abs() < 1e-6);
        assert!((restored.rgb_multiplier[2] - live.rgb_multiplier[2]).abs() < 1e-3);

        // A mutating tray action also exits the preview and reconciles.
        call_rpc(
            &rpc_tx,
            LumosCommand::SetSchedulePreview(SetSchedulePreviewParams { at: night_at }),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        win32_tx
            .send(Win32Event::TrayAction(TrayAction::TogglePause))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(120)).await;
        let st: DaemonStatus =
            serde_json::from_value(call_rpc(&rpc_tx, LumosCommand::GetStatus).await.unwrap())
                .unwrap();
        assert!(!st.schedule_preview_active);
        assert!(
            st.pause_remaining_secs.is_some() || st.active_source == OverrideSource::ManualPause
        );

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn coordinator_schedule_preview_preserves_saved_rgb_gain_without_neutralizing_write() {
        let mut cfg = identity_test_config();
        cfg.schedule.schedule_hardware_brightness = true;
        cfg.monitors.insert(
            "TEST_MON_1".to_string(),
            lumos_core::config::MonitorConfig {
                friendly_name: "Test Display".to_string(),
                sync_with_master: true,
                hardware_rgb_gain: RgbGainPercent::new([80, 90, 100]),
                ..lumos_core::config::MonitorConfig::default()
            },
        );
        let mon = test_mon(false, true);
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![mon.clone()]));
        let (_win32_tx, rpc_tx, run_handle, tmp_dir) =
            spawn_test_coordinator(cfg, backend.clone()).await;

        // Startup enforcement applies the saved non-neutral gain.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline
            && backend.rgb_gain(&mon.id) != Some(RgbGainPercent::new([80, 90, 100]))
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            backend.rgb_gain(&mon.id),
            Some(RgbGainPercent::new([80, 90, 100]))
        );
        let gain_calls = backend.set_rgb_gain_call_count();
        let hw_calls = backend.set_hardware_call_count();

        let night_at = chrono::Utc
            .with_ymd_and_hms(2026, 6, 15, 21, 30, 0)
            .unwrap();
        call_rpc(
            &rpc_tx,
            LumosCommand::SetSchedulePreview(SetSchedulePreviewParams { at: night_at }),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(350)).await;

        // The trap: a preview target with neutral gain would fire a real
        // gain-to-neutral write here. Preview must preserve the saved gain.
        assert_eq!(
            backend.rgb_gain(&mon.id),
            Some(RgbGainPercent::new([80, 90, 100])),
            "preview must not neutralize panel RGB gain"
        );
        assert_eq!(backend.set_rgb_gain_call_count(), gain_calls);
        assert_eq!(backend.set_hardware_call_count(), hw_calls);
        let cmd = backend.last_command(&mon.id).expect("preview color");
        assert!((cmd.software_brightness - 0.35).abs() < 1e-3);

        call_rpc(&rpc_tx, LumosCommand::ClearSchedulePreview)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(backend.set_rgb_gain_call_count(), gain_calls);

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn coordinator_schedule_preview_keeps_mhc2_profile_installed() {
        let mut cfg = identity_test_config();
        let mut hdr_mon = test_mon(true, false);
        hdr_mon.id = MonitorId("HDR_PREVIEW".to_string());
        cfg.monitors.insert(
            "HDR_PREVIEW".to_string(),
            lumos_core::config::MonitorConfig {
                friendly_name: "HDR Preview".to_string(),
                ..lumos_core::config::MonitorConfig::default()
            },
        );
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![hdr_mon.clone()]));
        backend.set_hdr_profiles_installed(true);
        backend.set_initial_wcs_default(&hdr_mon.id, Some("Orig_HDR.icm".to_string()));
        let (_win32_tx, rpc_tx, run_handle, tmp_dir) =
            spawn_test_coordinator(cfg, backend.clone()).await;

        tokio::time::sleep(Duration::from_millis(270)).await;
        let installed = backend
            .active_wcs_profile(&hdr_mon.id)
            .expect("MHC2 profile installed at startup");
        let mhc2_0 = backend.apply_mhc2_call_count();
        let restore_0 = backend.restore_mhc2_call_count();

        let night_at = chrono::Utc
            .with_ymd_and_hms(2026, 6, 15, 21, 30, 0)
            .unwrap();
        call_rpc(
            &rpc_tx,
            LumosCommand::SetSchedulePreview(SetSchedulePreviewParams { at: night_at }),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;

        // No profile switch and no restore: the live profile stays put.
        assert_eq!(backend.apply_mhc2_call_count(), mhc2_0);
        assert_eq!(backend.restore_mhc2_call_count(), restore_0);
        assert_eq!(
            backend.active_wcs_profile(&hdr_mon.id).as_deref(),
            Some(installed.as_str())
        );

        call_rpc(&rpc_tx, LumosCommand::ClearSchedulePreview)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(
            backend.active_wcs_profile(&hdr_mon.id).as_deref(),
            Some(installed.as_str())
        );

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        assert_eq!(
            backend.active_wcs_profile(&hdr_mon.id).as_deref(),
            Some("Orig_HDR.icm")
        );
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn hotkey_osd_outcome_only_reports_visible_changes() {
        assert_eq!(
            hotkey_osd_outcome(
                HotkeyAction::TempWarmer,
                (6500, 80),
                (6300, 80),
                false,
                false,
                true
            ),
            Some(HotkeyOsdOutcome::Temperature { kelvin: 6300 })
        );
        assert_eq!(
            hotkey_osd_outcome(
                HotkeyAction::TempWarmer,
                (1000, 80),
                (1000, 80),
                false,
                false,
                true
            ),
            None
        );
        assert_eq!(
            hotkey_osd_outcome(
                HotkeyAction::BrightnessUp,
                (6500, 80),
                (6500, 85),
                false,
                false,
                true
            ),
            Some(HotkeyOsdOutcome::Brightness { percent: 85 })
        );
        assert_eq!(
            hotkey_osd_outcome(
                HotkeyAction::BrightnessDown,
                (6500, 80),
                (6500, 80),
                false,
                false,
                true
            ),
            None
        );
        assert_eq!(
            hotkey_osd_outcome(
                HotkeyAction::TogglePause,
                (6500, 80),
                (6500, 80),
                true,
                false,
                true
            ),
            Some(HotkeyOsdOutcome::Paused)
        );
        assert_eq!(
            hotkey_osd_outcome(
                HotkeyAction::TogglePause,
                (6500, 80),
                (3400, 35),
                false,
                false,
                true
            ),
            Some(HotkeyOsdOutcome::Resumed { kelvin: 3400 })
        );
        assert_eq!(
            hotkey_osd_outcome(
                HotkeyAction::ResetOffset,
                (3400, 80),
                (6500, 80),
                false,
                false,
                true
            ),
            Some(HotkeyOsdOutcome::ResetOffset)
        );
        assert_eq!(
            hotkey_osd_outcome(
                HotkeyAction::ResetOffset,
                (6500, 80),
                (6500, 80),
                false,
                false,
                true
            ),
            None
        );
        assert_eq!(
            hotkey_osd_outcome(
                HotkeyAction::QuickProfileCycle,
                (6500, 80),
                (3200, 80),
                false,
                false,
                true
            ),
            Some(HotkeyOsdOutcome::Temperature { kelvin: 3200 })
        );
        assert_eq!(
            hotkey_osd_outcome(
                HotkeyAction::ActivateProfile,
                (6500, 80),
                (6500, 80),
                false,
                false,
                true
            ),
            None
        );
        assert_eq!(
            hotkey_osd_outcome(
                HotkeyAction::ToggleWindow,
                (6500, 80),
                (6500, 80),
                false,
                false,
                true
            ),
            None
        );
        assert_eq!(
            hotkey_osd_outcome(
                HotkeyAction::TurnOffDisplays,
                (6500, 80),
                (6500, 80),
                false,
                false,
                true
            ),
            None
        );
        assert_eq!(
            hotkey_osd_outcome(
                HotkeyAction::ToggleGrayscale,
                (6500, 80),
                (6500, 80),
                false,
                true,
                true
            ),
            Some(HotkeyOsdOutcome::Grayscale { enabled: true })
        );
        assert_eq!(
            hotkey_osd_outcome(
                HotkeyAction::ToggleGrayscale,
                (6500, 80),
                (6500, 80),
                false,
                false,
                true
            ),
            Some(HotkeyOsdOutcome::Grayscale { enabled: false })
        );
    }

    #[test]
    fn grayscale_apply_helper_desaturates_only_on_gdi_route_when_enabled() {
        let colour = TargetDisplayState::from_kelvin(3400.0, 0.9, Some(80));
        // Enabled + GDI route: equal-channel grey, everything else kept.
        let grey = apply_grayscale_if_enabled(colour, true, true);
        assert_eq!(grey.rgb_multiplier[0], grey.rgb_multiplier[1]);
        assert_eq!(grey.rgb_multiplier[1], grey.rgb_multiplier[2]);
        assert_eq!(
            grey.rgb_multiplier[0],
            grayscale_rgb_multiplier(colour.rgb_multiplier)[0]
        );
        assert_eq!(grey.sw_brightness, colour.sw_brightness);
        assert_eq!(grey.hw_brightness, colour.hw_brightness);
        assert_eq!(grey.kelvin, colour.kelvin);
        // Disabled, or non-GDI route: target untouched verbatim.
        assert_eq!(apply_grayscale_if_enabled(colour, false, true), colour);
        assert_eq!(apply_grayscale_if_enabled(colour, true, false), colour);
        assert_eq!(apply_grayscale_if_enabled(colour, false, false), colour);
    }

    #[test]
    fn grayscale_hotkey_availability_mirrors_flyout_all_scope_logic() {
        let cfg = LumosConfig::default();
        // HDR-only scope: no GDI monitor in scope -> unavailable.
        let hdr_only = vec![("HDR_1".to_string(), ColorBackendKind::SkippedHdr)];
        assert!(!grayscale_available_in_scope(&hdr_only, Some(&cfg)));
        // ACM-only and MHC2-only scopes are likewise unavailable.
        assert!(!grayscale_available_in_scope(
            &[("ACM_1".to_string(), ColorBackendKind::SkippedAcm)],
            Some(&cfg)
        ));
        assert!(!grayscale_available_in_scope(
            &[("HDR_1".to_string(), ColorBackendKind::Mhc2)],
            Some(&cfg)
        ));
        // Any GDI monitor in scope makes grayscale available.
        assert!(grayscale_available_in_scope(
            &[
                ("HDR_1".to_string(), ColorBackendKind::SkippedHdr),
                ("SDR_1".to_string(), ColorBackendKind::Gdi),
            ],
            Some(&cfg)
        ));
        // No monitors at all: unavailable (never claim "on").
        assert!(!grayscale_available_in_scope(&[], Some(&cfg)));
        assert!(!grayscale_available_in_scope(&[], None));

        // The hotkey outcome must not claim "on" with no GDI monitor in
        // scope, even though the persisted toggle flipped on.
        assert_eq!(
            hotkey_osd_outcome(
                HotkeyAction::ToggleGrayscale,
                (6500, 80),
                (6500, 80),
                false,
                true,
                false
            ),
            Some(HotkeyOsdOutcome::GrayscaleUnavailable)
        );
        assert_eq!(
            hotkey_osd_presentation(
                HotkeyAction::ToggleGrayscale,
                lumos_core::config::OsdStyle::Toast,
                Some(HotkeyOsdOutcome::GrayscaleUnavailable)
            ),
            Some(HotkeyOsdPresentation::Toast(
                "Grayscale unavailable".to_string()
            ))
        );
        // Toggling OFF with no GDI monitor in scope still honestly
        // reports "off" (the picture was colour either way).
        assert_eq!(
            hotkey_osd_outcome(
                HotkeyAction::ToggleGrayscale,
                (6500, 80),
                (6500, 80),
                false,
                false,
                false
            ),
            Some(HotkeyOsdOutcome::Grayscale { enabled: false })
        );
    }

    #[test]
    fn hotkey_osd_presentation_slider_only_for_brightness_hotkeys_when_configured() {
        use lumos_core::config::OsdStyle;

        // Brightness hotkey actions in slider style -> slider overlay.
        assert_eq!(
            hotkey_osd_presentation(
                HotkeyAction::BrightnessUp,
                OsdStyle::Slider,
                Some(HotkeyOsdOutcome::Brightness { percent: 85 })
            ),
            Some(HotkeyOsdPresentation::Slider { percent: 85 })
        );
        assert_eq!(
            hotkey_osd_presentation(
                HotkeyAction::BrightnessDown,
                OsdStyle::Slider,
                Some(HotkeyOsdOutcome::Brightness { percent: 250 })
            ),
            Some(HotkeyOsdPresentation::Slider { percent: 100 })
        );
        // Style toggle off (toast) restores text-for-all.
        assert_eq!(
            hotkey_osd_presentation(
                HotkeyAction::BrightnessUp,
                OsdStyle::Toast,
                Some(HotkeyOsdOutcome::Brightness { percent: 85 })
            ),
            Some(HotkeyOsdPresentation::Toast("85%".to_string()))
        );
        // Temperature / pause keep text toasts even in slider style.
        assert_eq!(
            hotkey_osd_presentation(
                HotkeyAction::TempWarmer,
                OsdStyle::Slider,
                Some(HotkeyOsdOutcome::Temperature { kelvin: 6300 })
            ),
            Some(HotkeyOsdPresentation::Toast("6300K".to_string()))
        );
        assert_eq!(
            hotkey_osd_presentation(
                HotkeyAction::TogglePause,
                OsdStyle::Slider,
                Some(HotkeyOsdOutcome::Paused)
            ),
            Some(HotkeyOsdPresentation::Toast("Paused".to_string()))
        );
        // Profile actions keep text toasts even when the outcome is a
        // brightness change (slider HUD is brightness-hotkey-only, #78).
        assert_eq!(
            hotkey_osd_presentation(
                HotkeyAction::QuickProfileCycle,
                OsdStyle::Slider,
                Some(HotkeyOsdOutcome::Brightness { percent: 85 })
            ),
            Some(HotkeyOsdPresentation::Toast("85%".to_string()))
        );
        assert_eq!(
            hotkey_osd_presentation(
                HotkeyAction::ActivateProfile,
                OsdStyle::Slider,
                Some(HotkeyOsdOutcome::Temperature { kelvin: 3200 })
            ),
            Some(HotkeyOsdPresentation::Toast("3200K".to_string()))
        );
        // No outcome -> no presentation in either style.
        assert_eq!(
            hotkey_osd_presentation(HotkeyAction::BrightnessUp, OsdStyle::Slider, None),
            None
        );
    }

    fn turn_off_test_mon(id: &str, primary: bool) -> MonitorInfo {
        MonitorInfo {
            id: MonitorId(id.to_owned()),
            device_name: format!(r"\\.\{id}"),
            friendly_name: id.to_owned(),
            is_primary: primary,
            is_internal_panel: false,
            hdr_active: false,
            acm_active: false,
            supports_gdi_gamma: true,
            supports_ddcci: true,
            supports_wmi_brightness: false,
            bounds: RectI32 {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            },
            ddc_capabilities: None,
        }
    }

    fn counting_power_signal() -> (
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<dyn Fn() + Send + Sync>,
    ) {
        let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = Arc::clone(&counter);
        (
            counter,
            Arc::new(move || {
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }),
        )
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tray_wheel_steps_master_brightness_one_percent_per_notch() {
        let mut cfg = identity_test_config();
        // Keep the scheduled hardware path out of the way: the wheel step
        // must derive from the seeded panel percent (80), not a startup
        // scheduled write.
        cfg.schedule.schedule_hardware_brightness = false;
        let mon = test_mon(false, true);
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![mon.clone()]));
        // Mock panel starts at 80% hardware brightness.
        assert_eq!(backend.read_hardware_brightness(&mon).unwrap(), 80);
        let (win32_tx, _rpc_tx, run_handle, tmp_dir) =
            spawn_test_coordinator(cfg, backend.clone()).await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(backend.read_hardware_brightness(&mon).unwrap(), 80);
        let hw0 = backend.set_hardware_call_count();

        // One notch forward: 80 -> 81 through the MasterCommit path.
        win32_tx
            .send(Win32Event::TrayAction(TrayAction::Wheel(1)))
            .unwrap();
        wait_until(|| matches!(backend.read_hardware_brightness(&mon), Ok(81))).await;
        assert!(backend.set_hardware_call_count() > hw0);

        // A second notch steps from the override (81 -> 82), and one
        // backward notch returns to 81.
        win32_tx
            .send(Win32Event::TrayAction(TrayAction::Wheel(1)))
            .unwrap();
        wait_until(|| matches!(backend.read_hardware_brightness(&mon), Ok(82))).await;
        win32_tx
            .send(Win32Event::TrayAction(TrayAction::Wheel(-1)))
            .unwrap();
        wait_until(|| matches!(backend.read_hardware_brightness(&mon), Ok(81))).await;

        call_rpc(&_rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tray_wheel_invert_flips_the_step_direction() {
        let mut cfg = identity_test_config();
        cfg.schedule.schedule_hardware_brightness = false;
        cfg.general.tray_wheel_invert = true;
        let mon = test_mon(false, true);
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![mon.clone()]));
        let (win32_tx, rpc_tx, run_handle, tmp_dir) =
            spawn_test_coordinator(cfg, backend.clone()).await;
        tokio::time::sleep(Duration::from_millis(80)).await;

        // Forward notch with invert on dims: 80 -> 79.
        win32_tx
            .send(Win32Event::TrayAction(TrayAction::Wheel(1)))
            .unwrap();
        wait_until(|| matches!(backend.read_hardware_brightness(&mon), Ok(79))).await;

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    async fn wait_until(mut condition: impl FnMut() -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if condition() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("condition not met within deadline");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn turn_off_displays_default_software_only_fires_no_ddc_write() {
        let cfg = identity_test_config();
        let mon = turn_off_test_mon("TO_MON_1", true);
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![mon.clone()]));
        let (signals, signal_fn) = counting_power_signal();
        let (win32_tx, rpc_tx, run_handle, tmp_dir) =
            spawn_test_coordinator_with_power_signal(cfg, backend.clone(), signal_fn).await;

        win32_tx
            .send(Win32Event::TrayAction(TrayAction::TurnOffDisplays))
            .unwrap();
        wait_until(|| signals.load(std::sync::atomic::Ordering::SeqCst) == 1).await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(backend.set_power_off_call_count(), 0);

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn turn_off_displays_ddc_and_both_paths_fire_per_setting_via_tray_and_hotkey() {
        use lumos_core::config::TurnOffDisplaysSignal;
        let mut cfg = identity_test_config();
        cfg.general.turn_off_displays_signal = TurnOffDisplaysSignal::Ddc;
        let mon = turn_off_test_mon("TO_MON_2", true);
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![mon.clone()]));
        let (signals, signal_fn) = counting_power_signal();
        let (win32_tx, rpc_tx, run_handle, tmp_dir) =
            spawn_test_coordinator_with_power_signal(cfg, backend.clone(), signal_fn).await;

        // DDC-only via tray: DDC write fires, software broadcast does not.
        win32_tx
            .send(Win32Event::TrayAction(TrayAction::TurnOffDisplays))
            .unwrap();
        wait_until(|| backend.set_power_off_call_count() == 1).await;
        assert_eq!(signals.load(std::sync::atomic::Ordering::SeqCst), 0);

        // Switch the setting to Both, then fire via hotkey after the guard
        // debounce floor: both paths fire.
        let patch = lumos_core::config_intent::build_turn_off_displays_signal_patch(
            TurnOffDisplaysSignal::Both,
        );
        call_rpc(
            &rpc_tx,
            LumosCommand::UpdateConfig(UpdateConfigParams { patch }),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        win32_tx
            .send(Win32Event::HotkeyAction(HotkeyAction::TurnOffDisplays))
            .unwrap();
        wait_until(|| backend.set_power_off_call_count() == 2).await;
        wait_until(|| signals.load(std::sync::atomic::Ordering::SeqCst) == 1).await;

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn turn_off_displays_blocked_and_incapable_monitors_get_no_ddc_write() {
        use lumos_core::config::TurnOffDisplaysSignal;
        let mut cfg = identity_test_config();
        cfg.general.turn_off_displays_signal = TurnOffDisplaysSignal::Both;
        cfg.monitors.insert(
            "TO_BLOCKED".to_owned(),
            MonitorConfig {
                block_ddcci: true,
                ..MonitorConfig::default()
            },
        );
        let free = turn_off_test_mon("TO_FREE", true);
        let blocked = turn_off_test_mon("TO_BLOCKED", false);
        let incapable = turn_off_test_mon("TO_INCAPABLE", false);
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![
            free.clone(),
            blocked.clone(),
            incapable.clone(),
        ]));
        backend.set_ddc_power_capable(&incapable.id, false);
        let (signals, signal_fn) = counting_power_signal();
        let (win32_tx, rpc_tx, run_handle, tmp_dir) =
            spawn_test_coordinator_with_power_signal(cfg, backend.clone(), signal_fn).await;

        win32_tx
            .send(Win32Event::TrayAction(TrayAction::TurnOffDisplays))
            .unwrap();
        wait_until(|| backend.set_power_off_call_count_for(&free.id) == 1).await;
        wait_until(|| signals.load(std::sync::atomic::Ordering::SeqCst) == 1).await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(backend.set_power_off_call_count_for(&blocked.id), 0);
        assert_eq!(backend.set_power_off_call_count_for(&incapable.id), 0);
        assert_eq!(backend.set_power_off_call_count(), 1);

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn turn_off_displays_ddc_only_mixed_setup_never_fires_software_signal() {
        use lumos_core::config::TurnOffDisplaysSignal;
        let mut cfg = identity_test_config();
        cfg.general.turn_off_displays_signal = TurnOffDisplaysSignal::Ddc;
        let capable = turn_off_test_mon("TO_DDC_CAPABLE", true);
        let incapable = turn_off_test_mon("TO_DDC_INCAPABLE", false);
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![
            capable.clone(),
            incapable.clone(),
        ]));
        backend.set_ddc_power_capable(&incapable.id, false);
        let (signals, signal_fn) = counting_power_signal();
        let (win32_tx, rpc_tx, run_handle, tmp_dir) =
            spawn_test_coordinator_with_power_signal(cfg, backend.clone(), signal_fn).await;

        win32_tx
            .send(Win32Event::TrayAction(TrayAction::TurnOffDisplays))
            .unwrap();
        wait_until(|| backend.set_power_off_call_count_for(&capable.id) == 1).await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        // Ddc-only: the eligible monitor powers off via DDC and NO software
        // broadcast leaks for the incapable monitor (it simply stays on);
        // the incapable monitor's attempt writes nothing at the worker.
        assert_eq!(signals.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(backend.set_power_off_call_count_for(&incapable.id), 0);
        assert_eq!(backend.set_power_off_call_count(), 1);

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn turn_off_displays_ddc_power_off_invalidates_caches_next_reconcile_rewrites_brightness()
    {
        use lumos_core::config::TurnOffDisplaysSignal;
        let mut cfg = identity_test_config();
        cfg.general.turn_off_displays_signal = TurnOffDisplaysSignal::Ddc;
        let mon = turn_off_test_mon("TO_WAKE_CACHE", true);
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![mon.clone()]));
        let (signals, signal_fn) = counting_power_signal();
        let (win32_tx, rpc_tx, run_handle, tmp_dir) =
            spawn_test_coordinator_with_power_signal(cfg, backend.clone(), signal_fn).await;

        // Establish a committed hardware brightness target (80%).
        call_rpc(
            &rpc_tx,
            LumosCommand::SetOverride(SetOverrideParams {
                monitor_id: Some(mon.id.0.clone()),
                kelvin: None,
                sw_brightness: None,
                hw_brightness: Some(80),
                commit_hardware: true,
            }),
        )
        .await
        .unwrap();
        wait_until(|| backend.read_hardware_brightness(&mon).unwrap_or(0) == 80).await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        let hw_before_off = backend.set_hardware_call_count();

        // DDC power-off reaches the panel.
        win32_tx
            .send(Win32Event::TrayAction(TrayAction::TurnOffDisplays))
            .unwrap();
        wait_until(|| backend.set_power_off_call_count() == 1).await;
        assert_eq!(signals.load(std::sync::atomic::Ordering::SeqCst), 0);

        // No DisplayChanged: the next reconcile (empty config patches,
        // polled to also cover the in-flight outcome landing) rewrites
        // the brightness target because the turn-off invalidated the
        // last-applied caches.
        for _ in 0..40 {
            if backend.set_hardware_call_count() > hw_before_off {
                break;
            }
            call_rpc(
                &rpc_tx,
                LumosCommand::UpdateConfig(UpdateConfigParams {
                    patch: serde_json::json!({}),
                }),
            )
            .await
            .unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        wait_until(|| backend.set_hardware_call_count() > hw_before_off).await;
        assert_eq!(backend.read_hardware_brightness(&mon).unwrap(), 80);

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn generic_vcp_rpc_writes_only_eligible_unblocked_and_reads_live() {
        use lumos_core::color_backend::{DdcCapabilities, ReportedVcpRange};
        use lumos_core::config::GenericVcpFeatureConfig;

        let mut cfg = identity_test_config();
        cfg.monitors.insert(
            "GEN_FREE".to_owned(),
            MonitorConfig {
                generic_vcp_features: vec![GenericVcpFeatureConfig {
                    code: 0x62,
                    label: "Volume".to_owned(),
                }],
                brightness_vcp: Some(0x12),
                ..MonitorConfig::default()
            },
        );
        cfg.monitors.insert(
            "GEN_BLOCKED".to_owned(),
            MonitorConfig {
                block_ddcci: true,
                ..MonitorConfig::default()
            },
        );
        let free = turn_off_test_mon("GEN_FREE", true);
        let blocked = turn_off_test_mon("GEN_BLOCKED", false);
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![
            free.clone(),
            blocked.clone(),
        ]));
        let caps = || DdcCapabilities {
            vcp_codes: vec![0x10, 0x12, 0x20, 0x62],
            vcp_ranges: vec![
                ReportedVcpRange {
                    code: 0x62,
                    min: 0,
                    max: 255,
                },
                ReportedVcpRange {
                    code: 0x12,
                    min: 0,
                    max: 255,
                },
                ReportedVcpRange {
                    code: 0x20,
                    min: 0,
                    max: 255,
                },
            ],
            ..DdcCapabilities::default()
        };
        backend.set_ddc_capabilities(&free.id, caps());
        backend.set_ddc_capabilities(&blocked.id, caps());
        backend.set_generic_vcp_value(&free.id, 0x62, 128);

        let (_win32_tx, rpc_tx, run_handle, tmp_dir) =
            spawn_test_coordinator_with_power_signal(cfg.clone(), backend.clone(), Arc::new(|| {}))
                .await;

        // Brightness remap pushed at startup (#67).
        assert_eq!(backend.brightness_vcp_code(&free), 0x12);

        // Eligible set: debounced interactive commit reaches the worker.
        let queued = call_rpc(
            &rpc_tx,
            LumosCommand::SetGenericVcp(SetGenericVcpParams {
                monitor_id: "GEN_FREE".to_owned(),
                code: 0x62,
                percent: 25,
                interactive: true,
            }),
        )
        .await
        .expect("eligible set queues");
        assert_eq!(queued["percent"], 25);
        wait_until(|| backend.set_generic_call_count() == 1).await;
        assert_eq!(backend.generic_vcp_raw(&free.id, 0x62), Some(64));

        // Live get reflects the written percent of the caps range.
        let got = call_rpc(
            &rpc_tx,
            LumosCommand::GetGenericVcp(GetGenericVcpParams {
                monitor_id: "GEN_FREE".to_owned(),
                code: 0x62,
            }),
        )
        .await
        .expect("eligible get reads");
        assert_eq!(got["raw"], 64);
        assert_eq!(got["percent"], 25);
        assert_eq!(got["max"], 255);

        // Denylisted, unreported, unlisted-but-eligible, and block-DDC sets
        // error with zero writes. 0x20 is capability-eligible (reported
        // with a range) but NOT in GEN_FREE's generic_vcp_features opt-in
        // list, so the RPC must reject it before any queueing.
        for params in [
            SetGenericVcpParams {
                monitor_id: "GEN_FREE".to_owned(),
                code: 0x20,
                percent: 25,
                interactive: true,
            },
            SetGenericVcpParams {
                monitor_id: "GEN_FREE".to_owned(),
                code: 0x10,
                percent: 25,
                interactive: true,
            },
            SetGenericVcpParams {
                monitor_id: "GEN_FREE".to_owned(),
                code: 0x99,
                percent: 25,
                interactive: true,
            },
            SetGenericVcpParams {
                monitor_id: "GEN_BLOCKED".to_owned(),
                code: 0x62,
                percent: 25,
                interactive: true,
            },
        ] {
            let err = call_rpc(&rpc_tx, LumosCommand::SetGenericVcp(params))
                .await
                .expect_err("ineligible/blocked set must error");
            assert!(!err.message.is_empty());
        }
        let err = call_rpc(
            &rpc_tx,
            LumosCommand::GetGenericVcp(GetGenericVcpParams {
                monitor_id: "GEN_BLOCKED".to_owned(),
                code: 0x62,
            }),
        )
        .await
        .expect_err("blocked get must error");
        assert!(!err.message.is_empty());
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(backend.set_generic_call_count(), 1);

        // Status mirrors config features + last applied generic percent.
        tokio::time::sleep(Duration::from_millis(150)).await;
        let status = call_rpc(&rpc_tx, LumosCommand::GetStatus).await.unwrap();
        let mon_status = status["monitors"]
            .as_array()
            .expect("monitors array")
            .iter()
            .find(|m| m["id"] == "GEN_FREE")
            .expect("free monitor status")
            .clone();
        assert_eq!(mon_status["brightness_vcp"], 0x12);
        assert_eq!(mon_status["generic_vcp_features"][0]["code"], 0x62);
        assert_eq!(mon_status["generic_vcp_features"][0]["label"], "Volume");
        assert_eq!(mon_status["generic_vcp_values"][0]["percent"], 25);

        // Clearing the remap via config patch restores luminance.
        let patch = lumos_core::config_intent::build_monitor_brightness_vcp_patch(
            &cfg, "GEN_FREE", "", None,
        );
        call_rpc(
            &rpc_tx,
            LumosCommand::UpdateConfig(UpdateConfigParams { patch }),
        )
        .await
        .unwrap();
        assert_eq!(backend.brightness_vcp_code(&free), 0x10);

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn generic_vcp_pending_drops_when_feature_removed_before_debounce_matures() {
        use lumos_core::color_backend::{DdcCapabilities, ReportedVcpRange};
        use lumos_core::config::GenericVcpFeatureConfig;

        let mut cfg = identity_test_config();
        cfg.monitors.insert(
            "GEN_QUEUE".to_owned(),
            MonitorConfig {
                generic_vcp_features: vec![GenericVcpFeatureConfig {
                    code: 0x62,
                    label: "Volume".to_owned(),
                }],
                ..MonitorConfig::default()
            },
        );
        let cfg_for_patch = cfg.clone();
        let mon = turn_off_test_mon("GEN_QUEUE", true);
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![mon.clone()]));
        backend.set_ddc_capabilities(
            &mon.id,
            DdcCapabilities {
                vcp_codes: vec![0x10, 0x62],
                vcp_ranges: vec![ReportedVcpRange {
                    code: 0x62,
                    min: 0,
                    max: 255,
                }],
                ..DdcCapabilities::default()
            },
        );
        let (_win32_tx, rpc_tx, run_handle, tmp_dir) =
            spawn_test_coordinator_with_power_signal(cfg, backend.clone(), Arc::new(|| {})).await;

        // Listed code queues debounced (250 ms floor).
        call_rpc(
            &rpc_tx,
            LumosCommand::SetGenericVcp(SetGenericVcpParams {
                monitor_id: "GEN_QUEUE".to_owned(),
                code: 0x62,
                percent: 25,
                interactive: true,
            }),
        )
        .await
        .expect("listed set queues");
        // Remove the opt-in feature before the debounce matures: the
        // queue-path re-check must drop the pending with zero writes.
        let patch = lumos_core::config_intent::build_monitor_generic_vcp_features_patch(
            &cfg_for_patch,
            "GEN_QUEUE",
            "",
            &[],
        );
        call_rpc(
            &rpc_tx,
            LumosCommand::UpdateConfig(UpdateConfigParams { patch }),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert_eq!(backend.set_generic_call_count(), 0);

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn coordinator_contrast_skip_auto_apply_blocks_scheduled_but_manual_set_applies() {
        use lumos_display::{DdcCapabilities, VcpRange};
        let mut cfg = identity_test_config();
        cfg.monitors.insert(
            "TEST_MON_1".to_owned(),
            MonitorConfig {
                skip_auto_apply: true,
                hardware_contrast_percent: Some(70),
                ..MonitorConfig::default()
            },
        );
        let mon = test_mon(false, true);
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![mon.clone()]));
        backend.set_ddc_capabilities(
            &mon.id,
            DdcCapabilities {
                contrast: Some(VcpRange::new(0, 100)),
                vcp_codes: vec![0x10, 0x12],
                ..DdcCapabilities::default()
            },
        );
        backend.set_contrast(&mon.id, 20);
        let (_win32_tx, rpc_tx, run_handle, tmp_dir) =
            spawn_test_coordinator(cfg, backend.clone()).await;

        // Startup/scheduled enforcement respects skip_auto_apply: caps are
        // probed via an explicit generic read (which caches them), then a
        // manual-tier brightness override wins the tier — the saved
        // contrast (70) must still NOT be auto-applied.
        let _ = call_rpc(
            &rpc_tx,
            LumosCommand::GetGenericVcp(GetGenericVcpParams {
                monitor_id: "TEST_MON_1".to_owned(),
                code: 0x62,
            }),
        )
        .await;
        call_rpc(
            &rpc_tx,
            LumosCommand::SetOverride(SetOverrideParams {
                monitor_id: Some(mon.id.0.clone()),
                kelvin: Some(4000),
                sw_brightness: None,
                hw_brightness: None,
                commit_hardware: false,
            }),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(backend.set_contrast_call_count(), 0);
        assert_eq!(backend.contrast(&mon.id), Some(20));

        // Manual contrast slider set still applies (interactive debounce).
        call_rpc(
            &rpc_tx,
            LumosCommand::SetContrast(SetContrastParams {
                monitor_id: "TEST_MON_1".to_owned(),
                percent: 65,
            }),
        )
        .await
        .unwrap();
        wait_until(|| backend.contrast(&mon.id) == Some(65)).await;
        assert_eq!(backend.set_contrast_call_count(), 1);

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn turn_off_displays_wake_reapplies_active_target_via_display_changed() {
        let cfg = identity_test_config();
        let mon = turn_off_test_mon("TO_WAKE", true);
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![mon.clone()]));
        let (signals, signal_fn) = counting_power_signal();
        let (win32_tx, rpc_tx, run_handle, tmp_dir) =
            spawn_test_coordinator_with_power_signal(cfg, backend.clone(), signal_fn).await;

        wait_until(|| backend.apply_color_call_count() > 0).await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        let before_off = backend.apply_color_call_count();

        win32_tx
            .send(Win32Event::TrayAction(TrayAction::TurnOffDisplays))
            .unwrap();
        wait_until(|| signals.load(std::sync::atomic::Ordering::SeqCst) == 1).await;

        // Any input wakes the panels; the existing DisplayChanged reconcile
        // re-applies the active target (no persisted off state in Lumos).
        win32_tx.send(Win32Event::DisplayChanged).unwrap();
        wait_until(|| backend.apply_color_call_count() > before_off).await;

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    // -- smart lighting worker (#89) -------------------------------------

    /// Recording transport for coordinator-level smart-light tests.
    #[derive(Default)]
    struct CoordMockTransport {
        requests: Mutex<Vec<crate::smart_light::SmartSendRequest>>,
        hue_requests: Mutex<Vec<(String, String)>>,
        pair_responses: Mutex<std::collections::VecDeque<Value>>,
        lights_value: Mutex<Value>,
    }

    impl CoordMockTransport {
        fn script_pair(&self, username: &str) {
            self.pair_responses
                .lock()
                .unwrap()
                .push_back(serde_json::json!([{ "success": { "username": username } }]));
        }

        fn hue_calls(&self) -> Vec<(String, String)> {
            self.hue_requests.lock().unwrap().clone()
        }
    }

    impl crate::smart_light::SmartTransport for CoordMockTransport {
        fn send<'a>(
            &'a self,
            req: &'a crate::smart_light::SmartSendRequest,
        ) -> crate::smart_light::SmartTransportFuture<
            'a,
            Result<Value, crate::smart_light::SmartSendError>,
        > {
            Box::pin(async move {
                self.requests.lock().unwrap().push(req.clone());
                Ok(serde_json::json!({ "ok": true }))
            })
        }

        fn hue_api<'a>(
            &'a self,
            method: &'a str,
            endpoint: &'a str,
            _body: Option<&'a Value>,
        ) -> crate::smart_light::SmartTransportFuture<
            'a,
            Result<Value, crate::smart_light::HueApiError>,
        > {
            Box::pin(async move {
                self.hue_requests
                    .lock()
                    .unwrap()
                    .push((method.to_string(), endpoint.to_string()));
                if method == "POST" {
                    return Ok(self
                        .pair_responses
                        .lock()
                        .unwrap()
                        .pop_front()
                        .unwrap_or_else(|| {
                            serde_json::json!([{ "success": { "username": "paired-token-123" } }])
                        }));
                }
                if method == "GET" {
                    let lights = self.lights_value.lock().unwrap().clone();
                    return Ok(if lights.is_null() {
                        serde_json::json!({})
                    } else {
                        lights
                    });
                }
                Ok(serde_json::json!([{ "success": "/config/whitelist deleted" }]))
            })
        }
    }

    fn smart_light_test_config() -> LumosConfig {
        let mut cfg = LumosConfig::default();
        cfg.general.gamma_watchdog_interval_secs = 0;
        cfg.automation.transition_on_pause_ms = 0;
        cfg.smart_lighting.enabled = true;
        cfg.smart_lighting.targets.insert(
            "ha".to_string(),
            lumos_core::smart_lighting::SmartTargetConfig::Webhook(
                lumos_core::smart_lighting::WebhookTargetConfig {
                    name: "ha".to_string(),
                    url: "http://192.168.1.20/hook".to_string(),
                    bearer_secret: "sekrit".to_string(),
                    dusk_to_dawn: false,
                    recalibration: lumos_core::smart_lighting::SmartRecalibration::default(),
                    enabled: true,
                },
            ),
        );
        cfg
    }

    async fn spawn_smart_coord(
        cfg: LumosConfig,
        transport: Arc<CoordMockTransport>,
    ) -> (
        mpsc::Sender<IncomingRpc>,
        tokio::task::JoinHandle<()>,
        std::path::PathBuf,
    ) {
        let mon = test_mon(false, true);
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![mon]));
        let (_win32_tx, win32_rx) = mpsc::unbounded_channel();
        let (rpc_tx, rpc_rx) = mpsc::channel(16);
        let (events_tx, _) = broadcast::channel(16);
        let (shutdown_watch_tx, _) = watch::channel(false);
        let shutdown_notify = Arc::new(Notify::new());
        let tmp_dir = std::env::temp_dir().join(format!(
            "lumos_coord_sl_{}_{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::create_dir_all(&tmp_dir);
        let transport_fn: Arc<
            dyn Fn() -> Arc<dyn crate::smart_light::SmartTransport> + Send + Sync,
        > = Arc::new({
            let t = Arc::clone(&transport);
            move || t.clone() as Arc<dyn crate::smart_light::SmartTransport>
        });
        let opts = DaemonOptions {
            config_path: tmp_dir.join("config.toml"),
            sync_autostart: false,
            install_panic_hook: false,
            enable_console_ctrl: false,
            utc_offset_fn: Arc::new(|| 0),
            smart_light_transport_fn: Some(transport_fn),
            ..DaemonOptions::default()
        };
        let coord = Coordinator::initialize(
            opts,
            cfg,
            backend,
            None,
            win32_rx,
            rpc_rx,
            events_tx,
            shutdown_watch_tx,
            shutdown_notify,
        )
        .await;
        let run_handle = tokio::spawn(coord.run());
        (rpc_tx, run_handle, tmp_dir)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn smart_lighting_disabled_spawns_no_worker_and_never_touches_transport() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut cfg = LumosConfig::default();
        cfg.general.gamma_watchdog_interval_secs = 0;
        cfg.automation.transition_on_pause_ms = 0;
        // smart_lighting.enabled stays false (default).

        let mon = test_mon(false, true);
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![mon]));
        let (_win32_tx, win32_rx) = mpsc::unbounded_channel();
        let (rpc_tx, rpc_rx) = mpsc::channel(16);
        let (events_tx, _) = broadcast::channel(16);
        let (shutdown_watch_tx, _) = watch::channel(false);
        let shutdown_notify = Arc::new(Notify::new());
        let tmp_dir =
            std::env::temp_dir().join(format!("lumos_coord_sl_off_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp_dir);
        let calls_fn = Arc::clone(&calls);
        let transport_fn: Arc<
            dyn Fn() -> Arc<dyn crate::smart_light::SmartTransport> + Send + Sync,
        > = Arc::new(move || {
            calls_fn.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Arc::new(CoordMockTransport::default())
        });
        let opts = DaemonOptions {
            config_path: tmp_dir.join("config.toml"),
            sync_autostart: false,
            install_panic_hook: false,
            enable_console_ctrl: false,
            utc_offset_fn: Arc::new(|| 0),
            smart_light_transport_fn: Some(transport_fn),
            ..DaemonOptions::default()
        };
        let coord = Coordinator::initialize(
            opts,
            cfg,
            backend,
            None,
            win32_rx,
            rpc_rx,
            events_tx,
            shutdown_watch_tx,
            shutdown_notify,
        )
        .await;
        // Structurally absent: no worker handle, transport factory never ran.
        assert!(coord.smart_light_worker.is_none());
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        let run_handle = tokio::spawn(coord.run());

        // sync_smart_lights reports disabled and sends nothing.
        let res = call_rpc(&rpc_tx, LumosCommand::SyncSmartLights)
            .await
            .unwrap();
        assert_eq!(res["status"], "disabled");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn smart_lighting_sync_now_sends_via_transport_and_reports_status() {
        let transport = Arc::new(CoordMockTransport::default());
        let (rpc_tx, run_handle, tmp_dir) =
            spawn_smart_coord(smart_light_test_config(), transport.clone()).await;

        // sync_smart_lights forces an immediate send for every enabled
        // target, bypassing interval/material gates.
        let res = call_rpc(&rpc_tx, LumosCommand::SyncSmartLights)
            .await
            .unwrap();
        assert!(res.get("smart_lighting").is_some() || res.get("status").is_some());

        // The worker performs the send asynchronously; poll briefly.
        // Note: the startup reconcile already sent once (first-send-ever),
        // and sync-now legitimately forces a second identical send — it
        // bypasses the material/interval gates by design. Assert at
        // least one well-formed secret-free request.
        wait_until(|| !transport.requests.lock().unwrap().is_empty()).await;
        let reqs = transport.requests.lock().unwrap().clone();
        assert!(!reqs.is_empty());
        for r in &reqs {
            assert_eq!(r.target, "ha");
            assert_eq!(r.kind, "webhook");
            assert_eq!(r.endpoint, "http://192.168.1.20/hook");
            assert_eq!(r.method, "POST");
            assert_eq!(r.bearer.as_deref(), Some("sekrit"));
            let body = r.body.as_ref().unwrap();
            assert_eq!(body["source"], "lumos");
            assert_eq!(body["name"], "ha");
        }

        // DaemonStatus carries the additive secret-free smart_lighting
        // block with per-target last_send_at populated after the send.
        let mut saw_send_at = false;
        for _ in 0..20 {
            let status = call_rpc(&rpc_tx, LumosCommand::GetStatus).await.unwrap();
            let sl = &status["smart_lighting"];
            assert_eq!(sl["enabled"], true);
            let targets = sl["targets"].as_array().unwrap();
            assert_eq!(targets.len(), 1);
            assert_eq!(targets[0]["name"], "ha");
            assert_eq!(targets[0]["kind"], "webhook");
            let json = serde_json::to_string(&status).unwrap();
            assert!(!json.contains("sekrit"), "secret leaked into status");
            assert!(!json.contains("bearer_secret"));
            if targets[0]["last_send_at"].is_string() {
                saw_send_at = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(saw_send_at, "last_send_at never populated");

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn smart_backoff_event_suppresses_sends_and_sync_now_clears_it() {
        // Direct coordinator (no run loop): drive ticks and worker
        // events by hand so suppression/clearing are deterministic.
        let transport = Arc::new(CoordMockTransport::default());
        let mut cfg = LumosConfig::default();
        cfg.general.gamma_watchdog_interval_secs = 0;
        cfg.automation.transition_on_pause_ms = 0;
        cfg.smart_lighting.enabled = true;
        cfg.smart_lighting.targets.insert(
            "strip".to_string(),
            lumos_core::smart_lighting::SmartTargetConfig::Wled(
                lumos_core::smart_lighting::WledTargetConfig {
                    name: "strip".to_string(),
                    host: "192.168.1.30".to_string(),
                    light: lumos_core::smart_lighting::SmartLightConfig::default(),
                    enabled: true,
                },
            ),
        );
        let mon = test_mon(false, true);
        let backend = Arc::new(MockDisplayBackend::with_monitors(vec![mon]));
        let (_win32_tx, win32_rx) = mpsc::unbounded_channel();
        let (_rpc_tx, rpc_rx) = mpsc::channel(16);
        let (events_tx, _) = broadcast::channel(16);
        let (shutdown_watch_tx, _) = watch::channel(false);
        let shutdown_notify = Arc::new(Notify::new());
        let tmp_dir =
            std::env::temp_dir().join(format!("lumos_coord_sl_backoff_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp_dir);
        let transport_fn: Arc<
            dyn Fn() -> Arc<dyn crate::smart_light::SmartTransport> + Send + Sync,
        > = Arc::new({
            let t = Arc::clone(&transport);
            move || t.clone() as Arc<dyn crate::smart_light::SmartTransport>
        });
        let opts = DaemonOptions {
            config_path: tmp_dir.join("config.toml"),
            sync_autostart: false,
            install_panic_hook: false,
            enable_console_ctrl: false,
            utc_offset_fn: Arc::new(|| 0),
            smart_light_transport_fn: Some(transport_fn),
            ..DaemonOptions::default()
        };
        let mut coord = Coordinator::initialize(
            opts,
            cfg,
            backend,
            None,
            win32_rx,
            rpc_rx,
            events_tx,
            shutdown_watch_tx,
            shutdown_notify,
        )
        .await;
        assert!(coord.smart_light_worker.is_some());

        let t0 = chrono::Utc::now();
        coord.tick_smart_lighting(t0, 0);
        wait_until(|| !transport.requests.lock().unwrap().is_empty()).await;
        coord.drain_smart_worker_events();
        let runtime = coord.smart_policy.runtime("strip").expect("policy runtime");
        assert_eq!(runtime.lights.len(), 1, "WLED sent state recorded");

        // A manual-change poll backs the device off for 30 minutes.
        let until = chrono::Utc::now() + chrono::Duration::minutes(30);
        coord.handle_smart_worker_event(SmartWorkerEvent::ManualChangeBackoff {
            target: "strip".to_string(),
            light_id: "main".to_string(),
            until,
            reason: "manual change detected (on/off differs)".to_string(),
        });
        let runtime = coord.smart_policy.runtime("strip").unwrap();
        assert_eq!(runtime.lights["main"].backoff_until, Some(until));

        // Make the next tick material + past the send interval by
        // perturbing the recorded last-sent picture: only the back-off
        // can suppress it now.
        let tick_now = chrono::Utc::now() + chrono::Duration::seconds(16);
        coord
            .smart_policy
            .runtime_mut("strip")
            .unwrap()
            .last_sent
            .as_mut()
            .unwrap()
            .kelvin -= 1000.0;
        coord.tick_smart_lighting(tick_now, 0);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            transport.requests.lock().unwrap().len(),
            1,
            "backed-off target must receive no sends"
        );

        // Sync-now is explicit user intent: it clears the back-off
        // (never the enable flags) and sends again.
        coord.smart_pending_sync = true;
        coord.tick_smart_lighting(tick_now, 0);
        let runtime = coord.smart_policy.runtime("strip").unwrap();
        assert!(
            runtime.lights.values().all(|l| l.backoff_until.is_none()),
            "sync-now must clear policy back-off before the send"
        );
        wait_until(|| transport.requests.lock().unwrap().len() >= 2).await;

        if let Some(worker) = coord.smart_light_worker.take() {
            worker.shutdown();
        }
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    // -- Hue pairing / selection / removal (#90) ----------------------------

    fn hue_test_transport() -> Arc<CoordMockTransport> {
        let transport = Arc::new(CoordMockTransport::default());
        *transport.lights_value.lock().unwrap() = serde_json::json!({
            "1": { "name": "Desk", "type": "Extended color light", "modelid": "LCT001",
                   "state": { "reachable": true },
                   "capabilities": { "control": { "ct": { "min": 200, "max": 400 } } } },
            "2": { "name": "Hall", "type": "Dimmable light", "modelid": "LWB004",
                   "state": { "reachable": true } }
        });
        transport.script_pair("paired-token-123");
        transport
    }

    fn hue_enabled_config() -> LumosConfig {
        let mut cfg = LumosConfig::default();
        cfg.general.gamma_watchdog_interval_secs = 0;
        cfg.automation.transition_on_pause_ms = 0;
        cfg.smart_lighting.enabled = true;
        cfg
    }

    async fn pair_bridge(rpc_tx: &mpsc::Sender<IncomingRpc>) -> Value {
        call_rpc(
            rpc_tx,
            LumosCommand::PairHueBridge(PairHueBridgeParams {
                target: "bridge".to_string(),
                host: "192.168.1.10".to_string(),
            }),
        )
        .await
        .expect("pairing succeeds")
    }

    async fn select_light_1(rpc_tx: &mpsc::Sender<IncomingRpc>) {
        call_rpc(
            rpc_tx,
            LumosCommand::UpdateConfig(UpdateConfigParams {
                patch: serde_json::json!({
                    "smart_lighting": { "targets": { "bridge": { "lights": [
                        { "id": "1", "enabled": true }
                    ] } } }
                }),
            }),
        )
        .await
        .expect("selection patch applies");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn hue_pairing_persists_token_selection_and_sends_only_selected() {
        let transport = hue_test_transport();
        let (rpc_tx, run_handle, tmp_dir) =
            spawn_smart_coord(hue_enabled_config(), transport.clone()).await;

        let res = pair_bridge(&rpc_tx).await;
        assert_eq!(res["paired"], true);
        let lights = res["lights"].as_array().unwrap();
        assert_eq!(lights.len(), 2);
        assert_eq!(lights[0]["id"], "1");
        assert_eq!(lights[0]["color_temperature_capable"], true);
        assert_eq!(lights[0]["mirek_min"], 200);
        assert_eq!(lights[0]["mirek_max"], 400);
        assert_eq!(lights[1]["color_temperature_capable"], false);
        // Token persists in the local config file after pairing.
        let cfg_text = std::fs::read_to_string(tmp_dir.join("config.toml")).unwrap();
        assert!(
            cfg_text.contains("paired-token-123"),
            "token must persist: {cfg_text}"
        );

        select_light_1(&rpc_tx).await;
        // Token survives the config-patch path too.
        let cfg_text = std::fs::read_to_string(tmp_dir.join("config.toml")).unwrap();
        assert!(
            cfg_text.contains("paired-token-123"),
            "token lost via patch"
        );
        assert!(
            cfg_text.contains("\"1\""),
            "selection persisted: {cfg_text}"
        );

        call_rpc(&rpc_tx, LumosCommand::SyncSmartLights)
            .await
            .unwrap();
        wait_until(|| {
            transport
                .requests
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.method == "PUT" && r.endpoint.contains("/lights/1/state"))
        })
        .await;
        let reqs = transport.requests.lock().unwrap().clone();
        assert!(
            reqs.iter().all(|r| !r.endpoint.contains("/lights/2/state")),
            "unselected light 2 must receive zero calls: {reqs:?}"
        );
        // Local-only flow: every Hue call targets the Bridge LAN address.
        for (method, endpoint) in transport.hue_calls() {
            assert!(
                endpoint.starts_with("http://192.168.1.10/"),
                "{method} {endpoint}"
            );
            assert!(!endpoint.contains("meethue"));
            assert!(!endpoint.contains("discovery"));
        }
        // Capability facts ride secret-free status.
        let status = call_rpc(&rpc_tx, LumosCommand::GetStatus).await.unwrap();
        let json = serde_json::to_string(&status).unwrap();
        assert!(
            !json.contains("paired-token-123"),
            "token leaked into status"
        );
        let targets = status["smart_lighting"]["targets"].as_array().unwrap();
        let bridge = targets.iter().find(|t| t["name"] == "bridge");
        if let Some(bridge) = bridge {
            let hl = bridge["hue_lights"].as_array().unwrap();
            assert!(hl.iter().any(|l| l["id"] == "1" && l["selected"] == true));
        }

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn hue_remove_deletes_token_attempts_bridge_delete_and_sends_no_off() {
        let transport = hue_test_transport();
        let (rpc_tx, run_handle, tmp_dir) =
            spawn_smart_coord(hue_enabled_config(), transport.clone()).await;
        pair_bridge(&rpc_tx).await;
        select_light_1(&rpc_tx).await;
        call_rpc(&rpc_tx, LumosCommand::SyncSmartLights)
            .await
            .unwrap();
        wait_until(|| {
            transport
                .requests
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.method == "PUT")
        })
        .await;
        let puts_before = transport
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.method == "PUT")
            .count();

        let res = call_rpc(
            &rpc_tx,
            LumosCommand::RemoveHueBridge(RemoveHueBridgeParams {
                target: "bridge".to_string(),
            }),
        )
        .await
        .expect("removal succeeds");
        assert_eq!(res["removed"], true);
        assert_eq!(res["bridge_user_deleted"], true);

        // Local token gone; bridge-side deletion attempted via whitelist.
        let cfg_text = std::fs::read_to_string(tmp_dir.join("config.toml")).unwrap();
        assert!(
            !cfg_text.contains("paired-token-123"),
            "token must be deleted"
        );
        assert!(transport.hue_calls().iter().any(|(method, endpoint)| {
            method == "DELETE" && endpoint.contains("/config/whitelist/paired-token-123")
        }));

        // No off-send on removal, and nothing further goes to the Bridge.
        call_rpc(&rpc_tx, LumosCommand::SyncSmartLights)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let puts_after = transport
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.method == "PUT")
            .count();
        assert_eq!(puts_after, puts_before, "removal must issue no sends");

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn hue_update_config_removal_attempts_bridge_delete() {
        let transport = hue_test_transport();
        let (rpc_tx, run_handle, tmp_dir) =
            spawn_smart_coord(hue_enabled_config(), transport.clone()).await;
        pair_bridge(&rpc_tx).await;

        call_rpc(
            &rpc_tx,
            LumosCommand::UpdateConfig(UpdateConfigParams {
                patch: serde_json::json!({
                    "smart_lighting": { "targets": { "bridge": null } }
                }),
            }),
        )
        .await
        .expect("removal patch applies");

        let cfg_text = std::fs::read_to_string(tmp_dir.join("config.toml")).unwrap();
        assert!(
            !cfg_text.contains("paired-token-123"),
            "token must be deleted"
        );
        assert!(transport.hue_calls().iter().any(|(method, endpoint)| {
            method == "DELETE" && endpoint.contains("/config/whitelist/")
        }));

        call_rpc(&rpc_tx, LumosCommand::Shutdown).await.unwrap();
        run_handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
