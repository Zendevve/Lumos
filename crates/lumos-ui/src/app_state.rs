//! App-level shared IPC bridge, single-instance wake guard, and multi-window
//! lifecycle orchestration across `Flyout` (`360x440`) and `Dashboard` (`880x580`).

use std::collections::BTreeMap;

use gpui_kit::component::TitleBar;
use gpui_kit::gpui::{
    AnyWindowHandle, App, AppContext, Bounds, Context, DisplayId, Entity, FocusHandle, Pixels,
    TitlebarOptions, WindowBounds, WindowKind, WindowOptions, point, px, size,
};
use lumos_core::config::{DashboardWindowBounds, LumosConfig};
use lumos_core::config_intent::build_dashboard_bounds_patch;
use lumos_core::ipc::{
    ApplyProfileParams, DaemonStatus, DiagnosticsReport, MonitorBounds, UpdateConfigParams,
};
use lumos_display::mhc2::{
    CustomMhc2InstallOutcome, CustomMhc2Key, HdrSetupOutcome, install_custom_mhc2_key,
    is_mhc2_profile_installed, setup_hdr_profiles,
};
use lumos_display::registry::{
    GammaRangeStatus, UnlockOutcome, read_gdi_icm_gamma_range_status, unlock_extended_gamma_range,
};
use lumos_win32::apps::enumerate_running_apps;
use lumos_win32::flyout::{
    FlyoutPlacement, apply_flyout_hwnd_bounds, resolve_tray_flyout_placement,
    show_and_activate_flyout_hwnd,
};
use lumos_win32::motion::reduced_motion_enabled;
use lumos_win32::ui_instance::{UiInstanceGuard, UiWakeTarget};
use tracing::{info, warn};

use crate::dashboard::{
    DASHBOARD_LOGICAL_HEIGHT, DASHBOARD_LOGICAL_WIDTH, DashboardTab, LumosDashboardView,
};
use crate::ipc_client::{ConnectionState, IpcBridge, UiBridgeEvent, UiCommand};
use crate::logic::{UiLifecycleState, active_profile_name};
use crate::{
    FLYOUT_LOGICAL_HEIGHT, FLYOUT_LOGICAL_WIDTH, IDLE_EXIT_GRACE, LumosFlyoutView,
    complete_uac_reactivation, extract_hwnd,
};

/// Origin of a custom MHC2 `.icm` install request so completion updates the
/// shared cache and refreshes either an active Preset Profile or display state.
pub(crate) enum CustomMhc2InstallTarget {
    Profile(String),
    Display(String),
}

/// Window reactivation target preserved while a UAC prompt temporarily steals foreground focus.
pub(crate) struct UacReactivateTarget {
    pub window_handle: AnyWindowHandle,
    pub hwnd: Option<isize>,
    pub flyout: Option<(FlyoutPlacement, FocusHandle)>,
}

/// Shared app-level state observed by both [`LumosFlyoutView`] and [`LumosDashboardView`].
pub(crate) struct UiSharedState {
    pub ui_guard: Option<UiInstanceGuard>,
    pub ipc: Option<IpcBridge>,
    pub lifecycle: UiLifecycleState,

    pub connection: ConnectionState,
    pub status: Option<DaemonStatus>,
    pub config: Option<LumosConfig>,
    pub running_apps: Vec<String>,
    pub gamma_status: GammaRangeStatus,
    /// Windows client-area animation preference, read once at startup
    /// (ADR-0008); consumed via `logic::effective_motion_duration`.
    pub reduced_motion: bool,

    pub uac_in_progress: bool,
    pub gamma_notice: Option<String>,
    pub hdr_setup_notice: Option<String>,
    pub custom_mhc2_notice: Option<(String, bool)>,
    pub custom_mhc2_installed: BTreeMap<String, bool>,
    pub custom_mhc2_pending_check: BTreeMap<String, ()>,
    pub settings_feedback: Option<(String, bool)>,
    pub diagnostics: Option<DiagnosticsReport>,
    pub last_config_revision: u64,
    pub last_saved_revision: u64,

    pub flyout_window: Option<AnyWindowHandle>,
    pub flyout_view: Option<Entity<LumosFlyoutView>>,
    pub dashboard_window: Option<AnyWindowHandle>,
    pub dashboard_view: Option<Entity<LumosDashboardView>>,
    pub last_dashboard_tab: DashboardTab,
    /// In-process mirror of the Dashboard position to restore next open
    /// (#80), updated on every observed move/resize so a same-process
    /// close→reopen cannot race a stale config snapshot. `None` means no
    /// remembered position (first run, or after Reset).
    pub dashboard_saved_bounds: Option<DashboardWindowBounds>,
    /// True when the observed position moved since the last flush/reset;
    /// the flush-on-close patch is sent only while this is set.
    pub dashboard_bounds_dirty: bool,
    /// Window position at the moment Reset was clicked (#80). While the
    /// window still sits there, captures are suppressed so closing the
    /// Dashboard straight after a Reset cannot re-save the position the
    /// user just cleared; the first real move clears the baseline.
    pub dashboard_bounds_suppressed: Option<DashboardWindowBounds>,
    /// Whether any config broadcast has arrived yet (#80). Bounds
    /// captures are gated on this flag: before the first config, the
    /// saved bounds are unknown and the auto-centred stand-in window's
    /// captures must never dirty (or flush over) the saved position.
    pub dashboard_config_known: bool,
    /// The Dashboard opened before the saved bounds were known (#80):
    /// a pending restore applies the restored bounds when the first
    /// bounds-bearing config arrives, unless the user manually moved
    /// the stand-in window (`dashboard_bounds_user_moved`) meanwhile.
    pub dashboard_pending_restore: bool,
    /// First bounds captured after a cold open (#80): the auto-centred
    /// stand-in's placement. A later capture beyond the move threshold
    /// from this baseline is a genuine manual move.
    pub dashboard_cold_open_baseline: Option<DashboardWindowBounds>,
    /// The user manually moved the Dashboard while a cold-open pending
    /// restore was armed (#80); suppresses the pending restore.
    pub dashboard_bounds_user_moved: bool,
    /// One-shot request (set by the first config arrival, consumed by
    /// `apply_pending_dashboard_restore` in the IPC event loop) to
    /// reopen the Dashboard through the existing open path so it lands
    /// at the restored bounds (#80).
    pub dashboard_pending_restore_reopen: bool,
}

impl UiSharedState {
    pub fn new(
        ui_guard: UiInstanceGuard,
        ipc: IpcBridge,
        initial_target: UiWakeTarget,
        start_hidden: bool,
    ) -> Self {
        Self {
            ui_guard: Some(ui_guard),
            ipc: Some(ipc),
            lifecycle: if start_hidden {
                UiLifecycleState::new_hidden()
            } else {
                UiLifecycleState::new_for_target(initial_target)
            },
            connection: ConnectionState::Connecting,
            status: None,
            config: None,
            running_apps: enumerate_running_apps(),
            gamma_status: read_gdi_icm_gamma_range_status(),
            reduced_motion: reduced_motion_enabled(),
            uac_in_progress: false,
            gamma_notice: None,
            hdr_setup_notice: None,
            custom_mhc2_notice: None,
            custom_mhc2_installed: BTreeMap::new(),
            custom_mhc2_pending_check: BTreeMap::new(),
            settings_feedback: None,
            diagnostics: None,
            last_config_revision: 0,
            last_saved_revision: 0,
            flyout_window: None,
            flyout_view: None,
            dashboard_window: None,
            dashboard_view: None,
            last_dashboard_tab: DashboardTab::Schedule,
            dashboard_saved_bounds: None,
            dashboard_bounds_dirty: false,
            dashboard_bounds_suppressed: None,
            dashboard_config_known: false,
            dashboard_pending_restore: false,
            dashboard_cold_open_baseline: None,
            dashboard_bounds_user_moved: false,
            dashboard_pending_restore_reopen: false,
        }
    }

    /// Queues `cmd` on the IPC bridge; `false` when no bridge exists or
    /// its worker channel is closed (retryable callers keep state dirty).
    pub fn send_ipc(&self, cmd: UiCommand) -> bool {
        self.ipc.as_ref().is_some_and(|bridge| bridge.send(cmd))
    }

    pub fn reconnect_now(&self) {
        if let Some(bridge) = &self.ipc {
            bridge.reconnect_now();
        }
    }

    pub fn refresh_local_system_state(&mut self, cx: &mut Context<Self>) {
        self.gamma_status = read_gdi_icm_gamma_range_status();
        self.running_apps = enumerate_running_apps();
        cx.notify();
    }

    pub fn handle_ipc_event(&mut self, ev: UiBridgeEvent, cx: &mut Context<Self>) {
        match ev {
            UiBridgeEvent::ConnectionChanged(state) => {
                self.connection = state;
                if matches!(self.connection, ConnectionState::Connected) {
                    self.settings_feedback = None;
                }
                cx.notify();
            }
            UiBridgeEvent::Status(status) => {
                if status.hdr_profiles_installed && !self.uac_in_progress {
                    self.hdr_setup_notice = None;
                }
                self.status = Some(*status);
                cx.notify();
            }
            UiBridgeEvent::Config(config) => {
                let saved_bounds = config.general.dashboard_bounds;
                self.config = Some(*config);
                self.note_config_received(saved_bounds);
                self.last_config_revision = self.last_config_revision.wrapping_add(1);
                cx.notify();
            }
            UiBridgeEvent::ConfigAndStatus { config, status } => {
                if status.hdr_profiles_installed && !self.uac_in_progress {
                    self.hdr_setup_notice = None;
                }
                let saved_bounds = config.general.dashboard_bounds;
                self.config = Some(*config);
                self.note_config_received(saved_bounds);
                self.status = Some(*status);
                self.last_config_revision = self.last_config_revision.wrapping_add(1);
                self.last_saved_revision = self.last_saved_revision.wrapping_add(1);
                self.settings_feedback = Some(("Saved settings".to_owned(), false));
                cx.notify();
            }
            UiBridgeEvent::TopologyChanged { monitors } => {
                if let Some(status) = self.status.as_mut() {
                    status.monitors = monitors;
                }
                cx.notify();
            }
            UiBridgeEvent::HdrModeChanged {
                monitor_id,
                hdr_active,
                acm_active,
            } => {
                if let Some(status) = self.status.as_mut()
                    && let Some(mon) = status.monitors.iter_mut().find(|m| m.id == monitor_id)
                {
                    mon.hdr_active = hdr_active;
                    mon.acm_active = acm_active;
                }
                cx.notify();
            }
            UiBridgeEvent::Diagnostics(report) => {
                self.diagnostics = Some(*report);
                cx.notify();
            }
            UiBridgeEvent::RpcError(err) => {
                self.settings_feedback = Some((err, true));
                cx.notify();
            }
        }
    }

    pub fn on_flyout_shown(&mut self, cx: &mut Context<Self>) {
        self.lifecycle.on_flyout_shown();
        self.gamma_status = read_gdi_icm_gamma_range_status();
        self.running_apps = enumerate_running_apps();
        self.reconnect_now();
        cx.notify();
    }

    pub fn on_flyout_hidden_or_closed(&mut self, clear_handle: bool, cx: &mut Context<Self>) {
        if clear_handle {
            self.flyout_window = None;
            self.flyout_view = None;
        }
        if let Some(idle_gen) = self.lifecycle.on_flyout_hidden_or_closed() {
            self.arm_idle_teardown(idle_gen, cx);
        }
        cx.notify();
    }

    pub fn on_dashboard_opened(&mut self, cx: &mut Context<Self>) {
        // Cold-open tracking (#80): a fresh open before the first config
        // broadcast arms the pending restore; the auto-centred stand-in's
        // captures then only establish the manual-move baseline. A focus
        // wake of the already-open window keeps the tracking intact.
        if !self.lifecycle.dashboard_open() {
            self.dashboard_bounds_user_moved = false;
            self.dashboard_cold_open_baseline = None;
            self.dashboard_pending_restore = !self.dashboard_config_known;
            self.dashboard_pending_restore_reopen = false;
        }
        self.lifecycle.on_dashboard_opened();
        self.gamma_status = read_gdi_icm_gamma_range_status();
        self.running_apps = enumerate_running_apps();
        self.recheck_tracked_custom_mhc2(cx);
        self.reconnect_now();
        cx.notify();
    }

    pub fn ensure_custom_mhc2_checked(&mut self, filenames: Vec<String>, cx: &mut Context<Self>) {
        let missing: Vec<String> = filenames
            .into_iter()
            .filter(|name| {
                !self.custom_mhc2_installed.contains_key(name)
                    && !self.custom_mhc2_pending_check.contains_key(name)
            })
            .collect();
        if missing.is_empty() {
            return;
        }
        for name in &missing {
            self.custom_mhc2_pending_check.insert(name.clone(), ());
        }
        self.spawn_custom_mhc2_checks(missing, cx);
    }

    pub fn recheck_tracked_custom_mhc2(&mut self, cx: &mut Context<Self>) {
        let keys: Vec<String> = self
            .custom_mhc2_installed
            .keys()
            .filter(|name| !self.custom_mhc2_pending_check.contains_key(*name))
            .cloned()
            .collect();
        if keys.is_empty() {
            return;
        }
        for name in &keys {
            self.custom_mhc2_pending_check.insert(name.clone(), ());
        }
        self.spawn_custom_mhc2_checks(keys, cx);
    }

    fn spawn_custom_mhc2_checks(&self, filenames: Vec<String>, cx: &mut Context<Self>) {
        let (tx, rx) = futures::channel::oneshot::channel::<Vec<(String, bool)>>();
        std::thread::Builder::new()
            .name("lumos-mhc2-check".to_owned())
            .spawn(move || {
                let results = filenames
                    .into_iter()
                    .map(|name| {
                        let installed = is_mhc2_profile_installed(&name);
                        (name, installed)
                    })
                    .collect();
                let _ = tx.send(results);
            })
            .ok();

        cx.spawn(async move |this, cx| {
            if let Ok(results) = rx.await {
                let _ = this.update(cx, |this, cx| {
                    let mut any_changed = false;
                    for (name, installed) in results {
                        this.custom_mhc2_pending_check.remove(&name);
                        if this.custom_mhc2_installed.insert(name, installed) != Some(installed) {
                            any_changed = true;
                        }
                    }
                    if any_changed {
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    /// Syncs the in-process Dashboard-bounds mirror from a config broadcast
    /// (#80). Skipped while a move is awaiting its close-flush (the mirror
    /// already holds the newer position) and while a Reset baseline is
    /// armed (a stale broadcast must not resurrect the cleared position).
    fn sync_dashboard_bounds_mirror(&mut self, saved: Option<DashboardWindowBounds>) {
        if !self.dashboard_bounds_dirty && self.dashboard_bounds_suppressed.is_none() {
            self.dashboard_saved_bounds = saved;
        }
    }

    /// Marks the config known on each broadcast (#80) and resolves a
    /// cold-open pending restore exactly once, on the FIRST broadcast:
    /// when the Dashboard opened before the bounds were known and the
    /// user has not manually moved the centred stand-in, the restored
    /// bounds are requested for application through the existing window
    /// open path (`dashboard_pending_restore_reopen`, consumed by
    /// `apply_pending_dashboard_restore` right after event handling —
    /// event-driven, no polling).
    fn note_config_received(&mut self, saved_bounds: Option<DashboardWindowBounds>) {
        let first_known = !self.dashboard_config_known;
        self.dashboard_config_known = true;
        self.sync_dashboard_bounds_mirror(saved_bounds);
        if first_known && self.dashboard_pending_restore {
            let restore = crate::logic::dashboard_pending_restore_bounds(
                true,
                self.dashboard_bounds_user_moved,
                self.saved_dashboard_bounds(),
            );
            self.dashboard_pending_restore = false;
            self.dashboard_cold_open_baseline = None;
            if restore.is_some() {
                self.dashboard_pending_restore_reopen = true;
            }
        }
    }

    /// The Dashboard position the next open should restore, if any (#80):
    /// the in-process mirror first, then the loaded config.
    #[must_use]
    pub fn saved_dashboard_bounds(&self) -> Option<DashboardWindowBounds> {
        self.dashboard_saved_bounds.or_else(|| {
            self.config
                .as_ref()
                .and_then(|config| config.general.dashboard_bounds)
        })
    }

    /// Records an observed Dashboard move/resize (#80). Captures only
    /// update in-process state — no IPC — so dragging never thrashes the
    /// daemon's config save; the single flush happens on close.
    ///
    /// Cold-open gate (#80): while a pending restore is armed and the
    /// config is still unknown, captures are never recorded — the first
    /// one only establishes the auto-centred stand-in baseline, and a
    /// later capture beyond the move threshold marks a genuine manual
    /// move (suppressing the pending restore). More generally no capture
    /// dirties the mirror before the config is known. Reset suppression
    /// likewise clears only on a genuine beyond-threshold move once the
    /// config is known, never on any merely-unequal event.
    pub fn record_dashboard_bounds(&mut self, captured: DashboardWindowBounds) {
        if self.dashboard_pending_restore && !self.dashboard_config_known {
            match self.dashboard_cold_open_baseline {
                None => self.dashboard_cold_open_baseline = Some(captured),
                Some(baseline)
                    if crate::logic::dashboard_bounds_moved_beyond(baseline, captured) =>
                {
                    self.dashboard_bounds_user_moved = true;
                }
                Some(_) => {}
            }
            return;
        }
        if !self.dashboard_config_known {
            return;
        }
        if self.dashboard_bounds_suppressed.is_some() {
            if crate::logic::dashboard_capture_clears_suppression(
                self.dashboard_bounds_suppressed,
                captured,
                self.dashboard_config_known,
            ) {
                self.dashboard_bounds_suppressed = None;
            } else {
                return;
            }
        }
        if self.dashboard_saved_bounds != Some(captured) {
            self.dashboard_saved_bounds = Some(captured);
            self.dashboard_bounds_dirty = true;
        }
    }

    /// Flushes the remembered Dashboard position at close (#80): records
    /// the final bounds, then sends one config patch iff the position
    /// actually moved since the last flush/reset AND the config is known
    /// (a pre-config close must never persist the centred stand-in). The
    /// dirty flag (and the optimistic config mirror) settle ONLY after
    /// the IPC send actually queues; on failure dirty stays set so the
    /// next close/reopen retries the flush instead of losing the move.
    pub fn flush_dashboard_bounds_on_close(&mut self, final_bounds: Option<DashboardWindowBounds>) {
        if let Some(final_bounds) = final_bounds {
            self.record_dashboard_bounds(final_bounds);
        }
        if !self.dashboard_bounds_dirty || !self.dashboard_config_known {
            return;
        }
        let Some(saved) = self.dashboard_saved_bounds else {
            return;
        };
        let sent = self.send_ipc(UiCommand::UpdateConfig(UpdateConfigParams {
            patch: build_dashboard_bounds_patch(Some(saved)),
        }));
        if sent {
            self.dashboard_bounds_dirty = false;
            if let Some(config) = self.config.as_mut() {
                config.general.dashboard_bounds = Some(saved);
            }
        }
    }

    /// Clears the remembered Dashboard position (#80, Reset control):
    /// drops the mirror, suppresses re-save while the window still sits
    /// at `current`, and returns the clear patch for the caller to send
    /// through the usual config-patch path.
    pub fn reset_dashboard_bounds(
        &mut self,
        current: Option<DashboardWindowBounds>,
    ) -> serde_json::Value {
        self.dashboard_bounds_suppressed = current;
        self.dashboard_saved_bounds = None;
        self.dashboard_bounds_dirty = false;
        if let Some(config) = self.config.as_mut() {
            config.general.dashboard_bounds = None;
        }
        build_dashboard_bounds_patch(None)
    }

    pub fn on_dashboard_closed(&mut self, cx: &mut Context<Self>) {
        self.dashboard_window = None;
        self.dashboard_view = None;
        if let Some(idle_gen) = self.lifecycle.on_dashboard_closed() {
            self.arm_idle_teardown(idle_gen, cx);
        }
        cx.notify();
    }

    fn arm_idle_teardown(&self, generation: u64, cx: &mut Context<Self>) {
        let shared = cx.entity();
        cx.spawn(async move |_, cx| {
            cx.background_executor().timer(IDLE_EXIT_GRACE).await;
            cx.update(|cx| {
                complete_idle_teardown(generation, &shared, cx);
            });
        })
        .detach();
    }

    pub fn trigger_unlock_gamma(
        &mut self,
        reactivate_window: Option<UacReactivateTarget>,
        cx: &mut Context<Self>,
    ) {
        if self.uac_in_progress {
            return;
        }
        self.uac_in_progress = true;
        self.gamma_notice = Some("Waiting for Administrator UAC authorization...".to_owned());
        cx.notify();

        self.spawn_uac_action(
            "lumos-uac-unlock",
            reactivate_window,
            || unlock_extended_gamma_range(false).map_err(|e| e.to_string()),
            |this, outcome, _cx| {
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

    pub fn trigger_setup_hdr(
        &mut self,
        reactivate_window: Option<UacReactivateTarget>,
        cx: &mut Context<Self>,
    ) {
        if self.uac_in_progress {
            return;
        }
        self.uac_in_progress = true;
        self.hdr_setup_notice = Some("Waiting for Administrator UAC authorization...".to_owned());
        cx.notify();

        self.spawn_uac_action(
            "lumos-uac-setup-hdr",
            reactivate_window,
            || setup_hdr_profiles(false, false).map_err(|e| e.to_string()),
            |this, outcome, _cx| match outcome {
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

    pub fn trigger_install_custom_mhc2(
        &mut self,
        key: CustomMhc2Key,
        target: CustomMhc2InstallTarget,
        reactivate_window: Option<UacReactivateTarget>,
        cx: &mut Context<Self>,
    ) {
        if self.uac_in_progress {
            self.custom_mhc2_notice = Some((
                "An Administrator authorization is already in progress.".to_owned(),
                true,
            ));
            cx.notify();
            return;
        }
        self.uac_in_progress = true;
        let filename = key.filename();
        let waiting_msg = match &target {
            CustomMhc2InstallTarget::Profile(_) => {
                format!("Installing custom HDR profile {filename} (awaiting UAC)...")
            }
            CustomMhc2InstallTarget::Display(friendly_name) => {
                format!("Waiting for Administrator UAC authorization for {friendly_name}...")
            }
        };
        self.custom_mhc2_notice = Some((waiting_msg, false));
        cx.notify();

        self.spawn_uac_action(
            "lumos-uac-custom-mhc2",
            reactivate_window,
            move || install_custom_mhc2_key(key, false).map_err(|e| e.to_string()),
            move |this, outcome, _cx| match outcome {
                Ok(Ok(
                    CustomMhc2InstallOutcome::AlreadyInstalled
                    | CustomMhc2InstallOutcome::InstalledDirect
                    | CustomMhc2InstallOutcome::InstalledElevated,
                )) => {
                    this.custom_mhc2_installed.insert(filename.clone(), true);
                    match target {
                        CustomMhc2InstallTarget::Profile(profile_name) => {
                            this.custom_mhc2_notice =
                                Some((format!("Custom HDR profile {filename} installed."), false));
                            let is_active_profile = this
                                .status
                                .as_ref()
                                .and_then(active_profile_name)
                                .is_some_and(|active| active.eq_ignore_ascii_case(&profile_name));
                            if is_active_profile {
                                this.send_ipc(UiCommand::ApplyProfile(ApplyProfileParams {
                                    name: profile_name,
                                }));
                            } else {
                                this.send_ipc(UiCommand::RefreshAll);
                            }
                        }
                        CustomMhc2InstallTarget::Display(friendly_name) => {
                            this.custom_mhc2_notice = Some((
                                format!("Installed custom MHC2 profile for {friendly_name}."),
                                false,
                            ));
                            this.send_ipc(UiCommand::RefreshAll);
                        }
                    }
                }
                Ok(Err(err)) => {
                    this.custom_mhc2_notice = Some((
                        format!("Custom MHC2 install canceled or failed: {err}"),
                        true,
                    ));
                }
                Err(_) => {
                    this.custom_mhc2_notice = Some((
                        "Custom MHC2 install helper channel closed unexpectedly.".to_owned(),
                        true,
                    ));
                }
            },
            cx,
        );
    }

    fn spawn_uac_action<T: Send + 'static>(
        &self,
        thread_name: &'static str,
        reactivate_window: Option<UacReactivateTarget>,
        work: impl FnOnce() -> Result<T, String> + Send + 'static,
        on_finish: impl FnOnce(
            &mut Self,
            Result<Result<T, String>, futures::channel::oneshot::Canceled>,
            &mut Context<Self>,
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

        cx.spawn(async move |this, cx| {
            let outcome = rx.await;
            let _ = this.update(cx, |this, cx| {
                this.uac_in_progress = false;
                on_finish(this, outcome, cx);
                cx.notify();
            });

            if let Some(target) = reactivate_window {
                let _ = cx.update_window(target.window_handle, |_, window, cx| {
                    if target.flyout.is_some() {
                        complete_uac_reactivation(target.flyout, target.hwnd, window, cx);
                    } else {
                        window.activate_window();
                    }
                });
            }
        })
        .detach();
    }

    pub fn release_resources(&mut self) {
        if let Some(guard) = self.ui_guard.take() {
            guard.release_for_shutdown();
        }
        if let Some(bridge) = self.ipc.take() {
            bridge.shutdown();
        }
    }
}

pub(crate) fn handle_wake_target(
    target: UiWakeTarget,
    shared: &Entity<UiSharedState>,
    cx: &mut App,
) {
    match target {
        UiWakeTarget::Flyout => open_or_focus_flyout(shared, cx),
        UiWakeTarget::Dashboard => open_or_focus_dashboard(shared, cx),
        UiWakeTarget::ToggleFlyout => toggle_flyout(shared, cx),
    }
}

/// Toggles Flyout visibility for the toggle-window hotkey: hides instantly
/// (ADR-0008, no animation) when visible, otherwise shows/focuses it.
pub(crate) fn toggle_flyout(shared: &Entity<UiSharedState>, cx: &mut App) {
    let (visible, existing) = {
        let s = shared.read(cx);
        (
            s.lifecycle.flyout_visible(),
            s.flyout_window.zip(s.flyout_view.clone()),
        )
    };
    if visible && let Some((wh, view)) = existing {
        let _ = wh.update(cx, |_, window, cx| {
            view.update(cx, |v, cx| {
                v.hide_to_idle_grace(window, cx);
            });
        });
        return;
    }
    open_or_focus_flyout(shared, cx);
}

pub(crate) fn open_or_focus_flyout(shared: &Entity<UiSharedState>, cx: &mut App) {
    let (tearing_down, existing) = {
        let s = shared.read(cx);
        (
            s.lifecycle.tearing_down(),
            s.flyout_window.zip(s.flyout_view.clone()),
        )
    };
    if tearing_down {
        return;
    }

    if let Some((wh, view)) = existing {
        let res = wh.update(cx, |_, window, cx| {
            view.update(cx, |v, cx| {
                v.show_from_wake(window, cx);
            });
        });
        if res.is_ok() {
            return;
        }
        shared.update(cx, |s, _| {
            s.flyout_window = None;
            s.flyout_view = None;
        });
    }

    let initial_placement =
        resolve_tray_flyout_placement(FLYOUT_LOGICAL_WIDTH, FLYOUT_LOGICAL_HEIGHT);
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

    let shared_for_view = shared.clone();
    match gpui_kit::open_window(options, cx, |window, cx| {
        let hwnd = extract_hwnd(window);
        let window_handle = window.window_handle();

        // Defer Win32 SetWindowPos / ShowWindow outside `open_window`'s `&mut App` borrow
        // so synchronous WM_MOVE/WM_SIZE callbacks never collide with RefCell<App>.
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
                shared_for_view,
                cx,
            )
        })
    }) {
        Ok((wh, view)) => {
            shared.update(cx, |state, cx| {
                state.flyout_window = Some(wh);
                state.flyout_view = Some(view);
                state.on_flyout_shown(cx);
            });
        }
        Err(err) => {
            warn!("Failed to open Lumos flyout window: {err}");
            let no_windows = !shared.read(cx).lifecycle.any_window_active()
                && shared.read(cx).dashboard_window.is_none();
            if no_windows {
                shared.update(cx, |s, _| s.release_resources());
                cx.quit();
            }
        }
    }
}

/// Applies a cold-open pending restore (#80) requested by the first
/// config broadcast: reopens the Dashboard through the existing window
/// open path (`open_or_focus_dashboard`, which lands on
/// `dashboard_initial_bounds` from the now-known saved bounds) instead
/// of polling or synthesizing a move. GPUI exposes no window-move API,
/// so the centred stand-in is replaced. The stand-in's current bounds
/// become the Reset-suppression baseline BEFORE removal, so any
/// close-flush the removal triggers cannot persist the centred
/// position over the saved one. No-op unless the request is armed, the
/// Dashboard is still open, and no post-config user move (dirty) raced
/// ahead of the reopen.
pub(crate) fn apply_pending_dashboard_restore(shared: &Entity<UiSharedState>, cx: &mut App) {
    let should_reopen = {
        let state = shared.read(cx);
        state.dashboard_pending_restore_reopen
            && state.dashboard_window.is_some()
            && !state.dashboard_bounds_dirty
            && !state.dashboard_bounds_user_moved
    };
    shared.update(cx, |state, _| {
        state.dashboard_pending_restore_reopen = false;
    });
    if !should_reopen {
        return;
    }
    let Some(old_handle) = shared.read(cx).dashboard_window else {
        return;
    };
    let current_bounds = old_handle
        .update(cx, |_, window, _| {
            crate::dashboard::dashboard_bounds_from_window(window)
        })
        .ok()
        .flatten();
    shared.update(cx, |state, _| {
        if let Some(bounds) = current_bounds {
            state.dashboard_bounds_suppressed = Some(bounds);
        }
        state.dashboard_window = None;
        state.dashboard_view = None;
    });
    let _ = old_handle.update(cx, |_, window, _| window.remove_window());
    open_or_focus_dashboard(shared, cx);
}

/// Initial Dashboard window bounds (#80): the remembered position clamped
/// into a currently connected display's visible area, or centred placement
/// when nothing is remembered or the remembered bounds no longer intersect
/// any display (off-screen fallback via `logic::dashboard_bounds_for_restore`).
fn dashboard_initial_bounds(shared: &Entity<UiSharedState>, cx: &mut App) -> Bounds<Pixels> {
    let saved = shared.read(cx).saved_dashboard_bounds();
    let displays: Vec<MonitorBounds> = cx
        .displays()
        .iter()
        .map(|display| {
            let visible = display.visible_bounds();
            let left = visible.origin.x.to_i32();
            let top = visible.origin.y.to_i32();
            MonitorBounds {
                left,
                top,
                right: left.saturating_add(visible.size.width.to_i32()),
                bottom: top.saturating_add(visible.size.height.to_i32()),
            }
        })
        .collect();
    match crate::logic::dashboard_bounds_for_restore(saved, &displays) {
        Some(bounds) => Bounds::new(
            point(px(bounds.x as f32), px(bounds.y as f32)),
            size(px(bounds.width as f32), px(bounds.height as f32)),
        ),
        None => Bounds::centered(
            None,
            size(px(DASHBOARD_LOGICAL_WIDTH), px(DASHBOARD_LOGICAL_HEIGHT)),
            cx,
        ),
    }
}

pub(crate) fn open_or_focus_dashboard(shared: &Entity<UiSharedState>, cx: &mut App) {
    let (tearing_down, existing, initial_tab) = {
        let s = shared.read(cx);
        (
            s.lifecycle.tearing_down(),
            s.dashboard_window.zip(s.dashboard_view.clone()),
            s.last_dashboard_tab,
        )
    };
    if tearing_down {
        return;
    }

    if let Some((wh, view)) = existing {
        let res = wh.update(cx, |_, window, cx| {
            view.update(cx, |v, cx| {
                v.focus_from_wake(window, cx);
            });
        });
        if res.is_ok() {
            shared.update(cx, |s, cx| s.on_dashboard_opened(cx));
            return;
        }
        shared.update(cx, |s, _| {
            s.dashboard_window = None;
            s.dashboard_view = None;
        });
    }

    let bounds = dashboard_initial_bounds(shared, cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions {
            title: Some("Lumos Dashboard".into()),
            ..TitleBar::title_bar_options()
        }),
        focus: true,
        show: true,
        kind: WindowKind::Normal,
        is_movable: true,
        is_resizable: true,
        is_minimizable: true,
        window_min_size: Some(size(
            px(lumos_core::config::MIN_DASHBOARD_WINDOW_WIDTH as f32),
            px(lumos_core::config::MIN_DASHBOARD_WINDOW_HEIGHT as f32),
        )),
        ..TitleBar::window_options()
    };

    let shared_for_view = shared.clone();
    match gpui_kit::open_window(options, cx, |window, cx| {
        let hwnd = extract_hwnd(window);
        let window_handle = window.window_handle();

        let mut async_cx = cx.to_async();
        cx.foreground_executor()
            .spawn(async move {
                let _ = async_cx.update_window(window_handle, |_, window, _| {
                    window.activate_window();
                });
            })
            .detach();

        cx.new(|cx| {
            LumosDashboardView::new(
                window,
                window_handle,
                hwnd,
                initial_tab,
                shared_for_view,
                cx,
            )
        })
    }) {
        Ok((wh, view)) => {
            shared.update(cx, |state, cx| {
                state.dashboard_window = Some(wh);
                state.dashboard_view = Some(view);
                state.on_dashboard_opened(cx);
            });
        }
        Err(err) => {
            warn!("Failed to open Lumos Dashboard window: {err}");
            let no_windows = !shared.read(cx).lifecycle.any_window_active()
                && shared.read(cx).flyout_window.is_none();
            if no_windows {
                shared.update(cx, |s, _| s.release_resources());
                cx.quit();
            }
        }
    }
}

fn complete_idle_teardown(generation: u64, shared: &Entity<UiSharedState>, cx: &mut App) {
    if !shared
        .read(cx)
        .lifecycle
        .should_complete_idle_teardown(generation)
    {
        return;
    }

    let pending_wakes = shared.update(cx, |state, _| {
        state
            .ui_guard
            .as_mut()
            .map(UiInstanceGuard::abort_shutdown_if_pending_wake)
            .unwrap_or_default()
    });

    if pending_wakes.any() {
        shared.update(cx, |state, _| {
            if pending_wakes.flyout {
                state
                    .lifecycle
                    .abort_teardown_for_wake(UiWakeTarget::Flyout);
            }
            if pending_wakes.dashboard {
                state
                    .lifecycle
                    .abort_teardown_for_wake(UiWakeTarget::Dashboard);
            }
            if pending_wakes.toggle_flyout {
                state
                    .lifecycle
                    .abort_teardown_for_wake(UiWakeTarget::ToggleFlyout);
            }
        });
        if pending_wakes.toggle_flyout {
            toggle_flyout(shared, cx);
        } else if pending_wakes.flyout {
            open_or_focus_flyout(shared, cx);
        }
        if pending_wakes.dashboard {
            open_or_focus_dashboard(shared, cx);
        }
        return;
    }

    info!(
        "15s idle grace elapsed across all UI windows; tearing down lumos-ui cleanly to 0 MB VRAM"
    );
    let (flyout_wh, dash_wh) = shared.update(cx, |state, _| {
        state.lifecycle.begin_teardown();
        state.release_resources();
        (state.flyout_window.take(), state.dashboard_window.take())
    });
    if let Some(wh) = flyout_wh {
        let _ = wh.update(cx, |_, window, _| window.remove_window());
    }
    if let Some(wh) = dash_wh {
        let _ = wh.update(cx, |_, window, _| window.remove_window());
    }
    cx.quit();
}
