//! Dedicated Tokio Named Pipe client bridge for `lumos-ui`.
//!
//! Maintains two persistent connections on a single background OS thread:
//! 1. An RPC command connection (`GetStatus`, `GetConfig`, `SetOverride`, `UpdateConfig`, ...)
//!    with consecutive `SetOverride` coalescing so interactive slider drags never backlog.
//! 2. A dedicated `SubscribeEvents` connection receiving live `StateChanged`,
//!    `TopologyChanged`, and `HdrModeChanged` broadcasts.

use std::collections::VecDeque;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use lumos_core::config::LumosConfig;
use lumos_core::ipc::{
    ApplyProfileParams, DaemonEvent, DaemonStatus, DiagnosticsReport, GetColorPresetParams,
    GetInputSourceParams, IPC_PIPE_NAME, ListHueLightsParams, LumosCommand, MonitorStatus,
    PairHueBridgeParams, RemoveHueBridgeParams, SetColorPresetParams, SetGenericVcpParams,
    SetInputSourceParams, SetMonitorPauseParams, SetOverrideParams, SetPauseParams,
    SetSchedulePreviewParams, SetTimedProfileParams, UpdateConfigParams,
};
use lumos_win32::pipe::{PipeClient, PipeMessage};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::mpsc::{
    self as tokio_mpsc, UnboundedReceiver as TokioRx, UnboundedSender as TokioTx,
};
use tokio::sync::{Notify, watch};
use tracing::{debug, warn};

/// Connection status emitted to the GPUI view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionState {
    Connecting,
    Connected,
    Disconnected(String),
}

/// Commands pushed from GPUI UI handlers to the background Named Pipe worker.
#[derive(Debug, Clone)]
pub enum UiCommand {
    RefreshAll,
    SetOverride(SetOverrideParams),
    SetPause(SetPauseParams),
    /// Per-monitor Pause (#75) from the Flyout per-monitor tab.
    SetMonitorPause(SetMonitorPauseParams),
    ApplyProfile(ApplyProfileParams),
    SetTimedProfile(SetTimedProfileParams),
    ReturnToAuto,
    ResetOffset,
    UpdateConfig(UpdateConfigParams),
    /// Transient synthetic-time schedule preview (#59): gamma/software only.
    SetSchedulePreview(SetSchedulePreviewParams),
    /// Exit the synthetic-time preview, restoring the live target (#59).
    ClearSchedulePreview,
    Shutdown,
    /// Request the daemon's read-only diagnostics probe report (#48).
    GetDiagnostics,
    /// Ask the daemon to re-run its topology refresh and return a fresh report.
    Rescan,
    /// Discrete panel verbs (#66): read/switch input (`0x60`) or read/write
    /// colour preset (`0x14`). Replies carry no status payload, so
    /// dispatch refreshes the snapshot afterwards.
    GetInputSource(GetInputSourceParams),
    SetInputSource(SetInputSourceParams),
    GetColorPreset(GetColorPresetParams),
    SetColorPreset(SetColorPresetParams),
    /// Guarded generic VCP write (#67), sent on slider release.
    SetGenericVcp(SetGenericVcpParams),
    /// Smart-lighting verbs (#92): sync-now, Hue pairing (link-button
    /// window), light listing, and Hue removal (local token deletion +
    /// best-effort bridge-side cleanup). Replies refresh the snapshot.
    SyncSmartLights,
    PairHueBridge(PairHueBridgeParams),
    ListHueLights(ListHueLightsParams),
    RemoveHueBridge(RemoveHueBridgeParams),
}

/// Events pushed from the background Named Pipe worker into GPUI's async task loop.
#[derive(Debug, Clone)]
pub enum UiBridgeEvent {
    ConnectionChanged(ConnectionState),
    Status(Box<DaemonStatus>),
    Config(Box<LumosConfig>),
    ConfigAndStatus {
        config: Box<LumosConfig>,
        status: Box<DaemonStatus>,
    },
    TopologyChanged {
        monitors: Vec<MonitorStatus>,
    },
    HdrModeChanged {
        monitor_id: String,
        hdr_active: bool,
        acm_active: bool,
    },
    RpcError(String),
    Diagnostics(Box<DiagnosticsReport>),
}

/// Thread-safe handle owned by the GPUI root entity to send IPC requests.
pub struct IpcBridge {
    cmd_tx: TokioTx<UiCommand>,
    reconnect_notify: std::sync::Arc<Notify>,
    shutdown_tx: watch::Sender<bool>,
    thread: Option<JoinHandle<()>>,
}

impl IpcBridge {
    /// Spawns the background Tokio IPC worker against the default Lumos pipe.
    #[must_use]
    pub fn spawn() -> (Self, UnboundedReceiver<UiBridgeEvent>) {
        Self::spawn_for_pipe(IPC_PIPE_NAME.to_owned())
    }

    /// Spawns the background Tokio IPC worker against an explicit pipe name (used in tests).
    #[must_use]
    pub fn spawn_for_pipe(pipe_name: String) -> (Self, UnboundedReceiver<UiBridgeEvent>) {
        let (event_tx, event_rx) = unbounded::<UiBridgeEvent>();
        let (cmd_tx, cmd_rx) = tokio_mpsc::unbounded_channel::<UiCommand>();
        let reconnect_notify = std::sync::Arc::new(Notify::new());
        let reconnect_worker = std::sync::Arc::clone(&reconnect_notify);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let thread = thread::Builder::new()
            .name("lumos-ui-ipc".to_owned())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(err) => {
                        let _ = event_tx.unbounded_send(UiBridgeEvent::ConnectionChanged(
                            ConnectionState::Disconnected(format!(
                                "Failed to start UI IPC runtime: {err}"
                            )),
                        ));
                        return;
                    }
                };
                runtime.block_on(run_ipc_worker(
                    pipe_name,
                    cmd_rx,
                    reconnect_worker,
                    shutdown_rx,
                    event_tx,
                ));
            })
            .ok();

        (
            Self {
                cmd_tx,
                reconnect_notify,
                shutdown_tx,
                thread,
            },
            event_rx,
        )
    }

    /// Queues `cmd` for the IPC worker; returns `false` when the worker
    /// channel is closed so callers gating retryable state (e.g. the
    /// Dashboard bounds close-flush) can keep their dirty flag set.
    pub fn send(&self, cmd: UiCommand) -> bool {
        if matches!(cmd, UiCommand::Shutdown) {
            let _ = self.shutdown_tx.send(true);
        }
        self.cmd_tx.send(cmd).is_ok()
    }

    pub fn reconnect_now(&self) {
        let _ = self.cmd_tx.send(UiCommand::RefreshAll);
        self.reconnect_notify.notify_one();
    }

    pub fn shutdown(mut self) {
        let _ = self.shutdown_tx.send(true);
        let _ = self.cmd_tx.send(UiCommand::Shutdown);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for IpcBridge {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        let _ = self.cmd_tx.send(UiCommand::Shutdown);
    }
}

#[derive(Debug, Deserialize)]
struct UpdateConfigOutcome {
    status: DaemonStatus,
    config: LumosConfig,
}

async fn wait_shutdown(shutdown_rx: &mut watch::Receiver<bool>) {
    while !*shutdown_rx.borrow() {
        if shutdown_rx.changed().await.is_err() {
            break;
        }
    }
}

async fn run_ipc_worker(
    pipe_name: String,
    mut cmd_rx: TokioRx<UiCommand>,
    reconnect_notify: std::sync::Arc<Notify>,
    mut shutdown_rx: watch::Receiver<bool>,
    event_tx: UnboundedSender<UiBridgeEvent>,
) {
    loop {
        if *shutdown_rx.borrow() {
            break;
        }

        let _ = event_tx.unbounded_send(UiBridgeEvent::ConnectionChanged(
            ConnectionState::Connecting,
        ));

        let clients = tokio::select! {
            biased;
            _ = wait_shutdown(&mut shutdown_rx) => break,
            pair = async {
                let rpc = PipeClient::connect(&pipe_name).await?;
                let sub = PipeClient::connect(&pipe_name).await?;
                Ok::<_, lumos_win32::Win32Error>((rpc, sub))
            } => pair,
        };

        let (mut rpc_client, mut sub_client) = match clients {
            Ok((rpc, sub)) => (rpc, sub),
            Err(err) => {
                let _ = event_tx.unbounded_send(UiBridgeEvent::ConnectionChanged(
                    ConnectionState::Disconnected(format!("Daemon offline: {err}")),
                ));
                if wait_reconnect_or_shutdown(&mut cmd_rx, &reconnect_notify, &mut shutdown_rx)
                    .await
                {
                    break;
                }
                continue;
            }
        };

        let sub_res = tokio::select! {
            biased;
            _ = wait_shutdown(&mut shutdown_rx) => break,
            res = sub_client.call(LumosCommand::SubscribeEvents) => res,
        };
        if let Err(err) = sub_res {
            let _ = event_tx.unbounded_send(UiBridgeEvent::ConnectionChanged(
                ConnectionState::Disconnected(format!("Event subscribe failed: {err}")),
            ));
            if wait_reconnect_or_shutdown(&mut cmd_rx, &reconnect_notify, &mut shutdown_rx).await {
                break;
            }
            continue;
        }

        let _ =
            event_tx.unbounded_send(UiBridgeEvent::ConnectionChanged(ConnectionState::Connected));

        let snap_res = tokio::select! {
            biased;
            _ = wait_shutdown(&mut shutdown_rx) => break,
            res = refresh_snapshot(&mut rpc_client, &event_tx) => res,
        };
        if let Err(err) = snap_res {
            warn!("Initial snapshot fetch failed: {err}");
        }

        let mut pending: VecDeque<UiCommand> = VecDeque::new();
        loop {
            if *shutdown_rx.borrow() {
                break;
            }
            while let Ok(cmd) = cmd_rx.try_recv() {
                if matches!(cmd, UiCommand::Shutdown) {
                    return;
                }
                push_coalesced(&mut pending, cmd);
            }

            if let Some(cmd) = pending.pop_front() {
                let dispatch_res = tokio::select! {
                    biased;
                    _ = wait_shutdown(&mut shutdown_rx) => return,
                    res = dispatch_command(&mut rpc_client, cmd, &event_tx) => res,
                };
                if let Err(err) = dispatch_res {
                    let _ = event_tx.unbounded_send(UiBridgeEvent::ConnectionChanged(
                        ConnectionState::Disconnected(err),
                    ));
                    break;
                }
                continue;
            }

            tokio::select! {
                biased;
                _ = wait_shutdown(&mut shutdown_rx) => return,
                maybe_cmd = cmd_rx.recv() => {
                    match maybe_cmd {
                        Some(UiCommand::Shutdown) | None => return,
                        Some(cmd) => {
                            push_coalesced(&mut pending, cmd);
                            while let Ok(next) = cmd_rx.try_recv() {
                                if matches!(next, UiCommand::Shutdown) {
                                    return;
                                }
                                push_coalesced(&mut pending, next);
                            }
                        }
                    }
                }
                sub_msg = sub_client.read_message() => {
                    match sub_msg {
                        Ok(Some(PipeMessage::Event(event))) => {
                            forward_daemon_event(event, &event_tx);
                        }
                        Ok(Some(PipeMessage::Response(_))) => {}
                        Ok(None) => {
                            let _ = event_tx.unbounded_send(UiBridgeEvent::ConnectionChanged(
                                ConnectionState::Disconnected("Daemon pipe closed".to_owned()),
                            ));
                            break;
                        }
                        Err(err) => {
                            let _ = event_tx.unbounded_send(UiBridgeEvent::ConnectionChanged(
                                ConnectionState::Disconnected(format!("Event stream error: {err}")),
                            ));
                            break;
                        }
                    }
                }
            }
        }
    }

    debug!("lumos-ui IPC worker exited cleanly");
}

async fn wait_reconnect_or_shutdown(
    cmd_rx: &mut TokioRx<UiCommand>,
    reconnect_notify: &Notify,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    if *shutdown_rx.borrow() {
        return true;
    }
    while let Ok(cmd) = cmd_rx.try_recv() {
        if matches!(cmd, UiCommand::Shutdown) {
            return true;
        }
    }

    tokio::select! {
        biased;
        _ = wait_shutdown(shutdown_rx) => true,
        _ = tokio::time::sleep(Duration::from_secs(1)) => false,
        _ = reconnect_notify.notified() => {
            while let Ok(cmd) = cmd_rx.try_recv() {
                if matches!(cmd, UiCommand::Shutdown) {
                    return true;
                }
            }
            false
        }
        maybe_cmd = cmd_rx.recv() => matches!(maybe_cmd, Some(UiCommand::Shutdown) | None),
    }
}

/// Coalesces consecutive `SetOverride` commands targeting the same monitor while preserving
/// axis fields (`kelvin`, `sw_brightness`, `hw_brightness`) and `commit_hardware: true`.
pub fn push_coalesced(queue: &mut VecDeque<UiCommand>, incoming: UiCommand) {
    if let (Some(UiCommand::SetOverride(prev)), UiCommand::SetOverride(next)) =
        (queue.back_mut(), &incoming)
        && prev.monitor_id == next.monitor_id
    {
        if let Some(k) = next.kelvin {
            prev.kelvin = Some(k);
        }
        if let Some(sw) = next.sw_brightness {
            prev.sw_brightness = Some(sw);
        }
        if let Some(hw) = next.hw_brightness {
            prev.hw_brightness = Some(hw);
        }
        prev.commit_hardware |= next.commit_hardware;
        return;
    }
    queue.push_back(incoming);
}

async fn refresh_snapshot(
    rpc_client: &mut PipeClient,
    event_tx: &UnboundedSender<UiBridgeEvent>,
) -> Result<(), String> {
    let status_val = call_rpc(rpc_client, LumosCommand::GetStatus).await?;
    let status: DaemonStatus =
        serde_json::from_value(status_val).map_err(|e| format!("Invalid status payload: {e}"))?;
    let _ = event_tx.unbounded_send(UiBridgeEvent::Status(Box::new(status)));

    let cfg_val = call_rpc(rpc_client, LumosCommand::GetConfig).await?;
    let cfg: LumosConfig =
        serde_json::from_value(cfg_val).map_err(|e| format!("Invalid config payload: {e}"))?;
    let _ = event_tx.unbounded_send(UiBridgeEvent::Config(Box::new(cfg)));
    Ok(())
}

async fn dispatch_command(
    rpc_client: &mut PipeClient,
    cmd: UiCommand,
    event_tx: &UnboundedSender<UiBridgeEvent>,
) -> Result<(), String> {
    match cmd {
        UiCommand::RefreshAll => refresh_snapshot(rpc_client, event_tx).await,
        UiCommand::SetOverride(params) => {
            call_status_rpc(rpc_client, LumosCommand::SetOverride(params), event_tx).await
        }
        UiCommand::SetPause(params) => {
            call_status_rpc(rpc_client, LumosCommand::SetPause(params), event_tx).await
        }
        UiCommand::SetMonitorPause(params) => {
            call_status_rpc(rpc_client, LumosCommand::SetMonitorPause(params), event_tx).await
        }
        UiCommand::ApplyProfile(params) => {
            call_status_rpc(rpc_client, LumosCommand::ApplyProfile(params), event_tx).await
        }
        UiCommand::SetTimedProfile(params) => {
            call_status_rpc(rpc_client, LumosCommand::SetTimedProfile(params), event_tx).await
        }
        UiCommand::ReturnToAuto => {
            call_status_rpc(rpc_client, LumosCommand::ReturnToAuto, event_tx).await
        }
        UiCommand::ResetOffset => {
            call_status_rpc(rpc_client, LumosCommand::ResetOffset, event_tx).await
        }
        UiCommand::UpdateConfig(params) => {
            match call_rpc(rpc_client, LumosCommand::UpdateConfig(params)).await {
                Ok(val) => {
                    match serde_json::from_value::<UpdateConfigOutcome>(val) {
                        Ok(outcome) => {
                            let _ = event_tx.unbounded_send(UiBridgeEvent::ConfigAndStatus {
                                config: Box::new(outcome.config),
                                status: Box::new(outcome.status),
                            });
                        }
                        Err(err) => {
                            let _ = event_tx.unbounded_send(UiBridgeEvent::RpcError(format!(
                                "Invalid update_config payload: {err}"
                            )));
                        }
                    }
                    Ok(())
                }
                Err(err) => {
                    if err.starts_with("RPC error:") {
                        let _ = event_tx.unbounded_send(UiBridgeEvent::RpcError(err));
                        Ok(())
                    } else {
                        Err(err)
                    }
                }
            }
        }
        UiCommand::SetSchedulePreview(params) => {
            call_status_rpc(
                rpc_client,
                LumosCommand::SetSchedulePreview(params),
                event_tx,
            )
            .await
        }
        UiCommand::ClearSchedulePreview => {
            call_status_rpc(rpc_client, LumosCommand::ClearSchedulePreview, event_tx).await
        }
        UiCommand::Shutdown => Ok(()),
        UiCommand::GetDiagnostics => {
            call_diagnostics_rpc(rpc_client, LumosCommand::GetDiagnostics, event_tx).await
        }
        UiCommand::Rescan => call_diagnostics_rpc(rpc_client, LumosCommand::Rescan, event_tx).await,
        UiCommand::GetInputSource(params) => {
            call_discrete_rpc(rpc_client, LumosCommand::GetInputSource(params), event_tx).await
        }
        UiCommand::SetInputSource(params) => {
            call_discrete_rpc(rpc_client, LumosCommand::SetInputSource(params), event_tx).await
        }
        UiCommand::GetColorPreset(params) => {
            call_discrete_rpc(rpc_client, LumosCommand::GetColorPreset(params), event_tx).await
        }
        UiCommand::SetColorPreset(params) => {
            call_discrete_rpc(rpc_client, LumosCommand::SetColorPreset(params), event_tx).await
        }
        UiCommand::SyncSmartLights => {
            call_discrete_rpc(rpc_client, LumosCommand::SyncSmartLights, event_tx).await
        }
        UiCommand::PairHueBridge(params) => {
            call_discrete_rpc(rpc_client, LumosCommand::PairHueBridge(params), event_tx).await
        }
        UiCommand::ListHueLights(params) => {
            call_discrete_rpc(rpc_client, LumosCommand::ListHueLights(params), event_tx).await
        }
        UiCommand::RemoveHueBridge(params) => {
            call_discrete_rpc(rpc_client, LumosCommand::RemoveHueBridge(params), event_tx).await
        }
        UiCommand::SetGenericVcp(params) => {
            match call_rpc(rpc_client, LumosCommand::SetGenericVcp(params)).await {
                Ok(_) => Ok(()),
                Err(err) => {
                    if err.starts_with("RPC error:") {
                        let _ = event_tx.unbounded_send(UiBridgeEvent::RpcError(err));
                        Ok(())
                    } else {
                        Err(err)
                    }
                }
            }
        }
    }
}

/// Discrete verbs (#66) reply with their own small payload, not a status:
/// after a successful call, refresh the snapshot so published current
/// values (`MonitorStatus.input_source`/`color_preset`) reach the UI.
async fn call_discrete_rpc(
    rpc_client: &mut PipeClient,
    cmd: LumosCommand,
    event_tx: &UnboundedSender<UiBridgeEvent>,
) -> Result<(), String> {
    match call_rpc(rpc_client, cmd).await {
        Ok(_) => refresh_snapshot(rpc_client, event_tx).await,
        Err(err) => {
            if err.starts_with("RPC error:") {
                let _ = event_tx.unbounded_send(UiBridgeEvent::RpcError(err));
                Ok(())
            } else {
                Err(err)
            }
        }
    }
}

async fn call_diagnostics_rpc(
    rpc_client: &mut PipeClient,
    cmd: LumosCommand,
    event_tx: &UnboundedSender<UiBridgeEvent>,
) -> Result<(), String> {
    match call_rpc(rpc_client, cmd).await {
        Ok(val) => {
            match serde_json::from_value::<DiagnosticsReport>(val) {
                Ok(report) => {
                    let _ = event_tx.unbounded_send(UiBridgeEvent::Diagnostics(Box::new(report)));
                }
                Err(err) => {
                    let _ = event_tx.unbounded_send(UiBridgeEvent::RpcError(format!(
                        "Invalid diagnostics payload: {err}"
                    )));
                }
            }
            Ok(())
        }
        Err(err) => {
            if err.starts_with("RPC error:") {
                let _ = event_tx.unbounded_send(UiBridgeEvent::RpcError(err));
                Ok(())
            } else {
                Err(err)
            }
        }
    }
}

async fn call_status_rpc(
    rpc_client: &mut PipeClient,
    cmd: LumosCommand,
    event_tx: &UnboundedSender<UiBridgeEvent>,
) -> Result<(), String> {
    match call_rpc(rpc_client, cmd).await {
        Ok(val) => {
            let status: DaemonStatus =
                serde_json::from_value(val).map_err(|e| format!("Invalid status payload: {e}"))?;
            let _ = event_tx.unbounded_send(UiBridgeEvent::Status(Box::new(status)));
            Ok(())
        }
        Err(err) => {
            if err.starts_with("RPC error:") {
                let _ = event_tx.unbounded_send(UiBridgeEvent::RpcError(err));
                Ok(())
            } else {
                Err(err)
            }
        }
    }
}

async fn call_rpc(rpc_client: &mut PipeClient, cmd: LumosCommand) -> Result<Value, String> {
    let resp = rpc_client
        .call(cmd)
        .await
        .map_err(|err| format!("Pipe RPC transport error: {err}"))?;
    if let Some(err) = resp.error {
        return Err(format!("RPC error: {} (code {})", err.message, err.code));
    }
    resp.result
        .ok_or_else(|| "Missing JSON-RPC result field".to_owned())
}

fn forward_daemon_event(event: DaemonEvent, event_tx: &UnboundedSender<UiBridgeEvent>) {
    match event {
        DaemonEvent::StateChanged(status) => {
            // `status` is already `Box<DaemonStatus>` inside the event.
            let _ = event_tx.unbounded_send(UiBridgeEvent::Status(status));
        }
        DaemonEvent::TopologyChanged { monitors } => {
            let _ = event_tx.unbounded_send(UiBridgeEvent::TopologyChanged { monitors });
        }
        DaemonEvent::HdrModeChanged {
            monitor_id,
            hdr_active,
            acm_active,
        } => {
            let _ = event_tx.unbounded_send(UiBridgeEvent::HdrModeChanged {
                monitor_id,
                hdr_active,
                acm_active,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use lumos_core::ipc::{MonitorStatus, RpcError};
    use lumos_core::schedule::SolarPhase;
    use lumos_core::state::OverrideSource;
    use lumos_win32::pipe::{IncomingRpc, PipeServer};
    use serde_json::json;

    #[test]
    fn push_coalesced_preserves_axes_commit_and_ordering() {
        let mut queue = VecDeque::new();
        push_coalesced(
            &mut queue,
            UiCommand::SetOverride(SetOverrideParams {
                monitor_id: None,
                kelvin: Some(4200),
                sw_brightness: None,
                hw_brightness: None,
                commit_hardware: false,
            }),
        );
        push_coalesced(
            &mut queue,
            UiCommand::SetOverride(SetOverrideParams {
                monitor_id: None,
                kelvin: Some(3600),
                sw_brightness: None,
                hw_brightness: Some(55),
                commit_hardware: true,
            }),
        );
        push_coalesced(&mut queue, UiCommand::ReturnToAuto);
        push_coalesced(
            &mut queue,
            UiCommand::SetOverride(SetOverrideParams {
                monitor_id: None,
                kelvin: Some(3100),
                sw_brightness: None,
                hw_brightness: None,
                commit_hardware: false,
            }),
        );

        assert_eq!(queue.len(), 3);
        match &queue[0] {
            UiCommand::SetOverride(p) => {
                assert_eq!(p.kelvin, Some(3600));
                assert_eq!(p.hw_brightness, Some(55));
                assert!(p.commit_hardware);
            }
            other => panic!("unexpected command {other:?}"),
        }
        assert!(matches!(queue[1], UiCommand::ReturnToAuto));
        assert!(matches!(queue[2], UiCommand::SetOverride(_)));
    }

    #[test]
    fn ipc_bridge_connects_fetches_snapshot_and_streams_events_over_named_pipe() {
        let pipe_name = format!(r"\\.\pipe\lumos-ui-ipc-test-{}", std::process::id());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");

        rt.block_on(async {
            let server = PipeServer::bind(pipe_name.clone()).expect("bind test pipe");
            let (rpc_tx, mut rpc_rx) = tokio::sync::mpsc::channel::<IncomingRpc>(32);
            let (events_tx, _) = tokio::sync::broadcast::channel::<DaemonEvent>(32);
            let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);

            let events_broadcast = events_tx.clone();
            let server_task = tokio::spawn(async move {
                let _ = server.run(rpc_tx, events_tx, shutdown_rx).await;
            });

            let rpc_handler = tokio::spawn(async move {
                while let Some(req) = rpc_rx.recv().await {
                    let reply = match req.command {
                        LumosCommand::GetStatus => {
                            let status = DaemonStatus {
                                version: "0.1.0".to_owned(),
                                active_source: OverrideSource::Scheduled,
                                solar_phase: SolarPhase::Day,
                                next_event: None,
                                pause_remaining_secs: None,
                                timed_profile_name: None,
                                timed_profile_remaining_secs: None,
                                extended_gamma_unlocked: true,
                                hdr_profiles_installed: false,
                                hotkey_errors: Default::default(),
                                has_manual_offset: false,
                                schedule_preview_active: false,
                                grayscale_enabled: false,
                                smart_lighting: lumos_core::ipc::SmartLightingStatus::default(),
                                als: Default::default(),
                                monitors: vec![MonitorStatus {
                                    id: "mon-1".to_owned(),
                                    friendly_name: "Test Display".to_owned(),
                                    is_primary: true,
                                    hdr_active: false,
                                    acm_active: false,
                                    supports_ddcci: true,
                                    supports_wmi_brightness: false,
                                    current_kelvin: 6500,
                                    software_brightness: 1.0,
                                    hardware_brightness: Some(80),
                                    override_source: OverrideSource::Scheduled,
                                    active_backend: lumos_core::ipc::ColorBackendKind::Gdi,
                                    rgb_gain_capabilities: None,
                                    ddc_capabilities: None,
                                    hardware_contrast_percent: None,
                                    input_source: None,
                                    color_preset: None,
                                    hidden: false,
                                    connection_type: String::new(),
                                    bounds: lumos_core::ipc::MonitorBounds::default(),
                                    generic_vcp_features: Vec::new(),
                                    generic_vcp_values: Vec::new(),
                                    brightness_vcp: None,
                                    pause_remaining_secs: None,
                                    als_active: false,
                                    als_mapped_percent: None,
                                }],
                            };
                            Ok(serde_json::to_value(status).unwrap())
                        }
                        LumosCommand::GetConfig => {
                            Ok(serde_json::to_value(LumosConfig::default()).unwrap())
                        }
                        LumosCommand::SubscribeEvents => Ok(json!({ "subscribed": true })),
                        other => Err(RpcError {
                            code: -32601,
                            message: format!("unhandled {other:?}"),
                            data: None,
                        }),
                    };
                    let _ = req.reply.send(reply);
                }
            });

            let (bridge, mut rx) = IpcBridge::spawn_for_pipe(pipe_name);

            let mut saw_connected = false;
            let mut saw_status = false;
            let mut saw_config = false;
            let mut saw_hdr_event = false;
            let mut sent_broadcast = false;

            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            while tokio::time::Instant::now() < deadline {
                if saw_connected && saw_status && saw_config && !sent_broadcast {
                    let _ = events_broadcast.send(DaemonEvent::HdrModeChanged {
                        monitor_id: "mon-1".to_owned(),
                        hdr_active: true,
                        acm_active: true,
                    });
                    sent_broadcast = true;
                }

                if let Ok(Some(ev)) =
                    tokio::time::timeout(Duration::from_millis(250), rx.next()).await
                {
                    match ev {
                        UiBridgeEvent::ConnectionChanged(ConnectionState::Connected) => {
                            saw_connected = true;
                        }
                        UiBridgeEvent::Status(s) => {
                            assert!(s.extended_gamma_unlocked);
                            assert_eq!(s.monitors.len(), 1);
                            assert_eq!(s.monitors[0].current_kelvin, 6500);
                            saw_status = true;
                        }
                        UiBridgeEvent::Config(_) => {
                            saw_config = true;
                        }
                        UiBridgeEvent::HdrModeChanged {
                            monitor_id,
                            hdr_active,
                            acm_active,
                        } => {
                            assert_eq!(monitor_id, "mon-1");
                            assert!(hdr_active);
                            assert!(acm_active);
                            saw_hdr_event = true;
                            break;
                        }
                        _ => {}
                    }
                }
            }

            assert!(saw_connected, "expected Connected event");
            assert!(saw_status, "expected Status snapshot");
            assert!(saw_config, "expected Config snapshot");
            assert!(saw_hdr_event, "expected HdrModeChanged broadcast");

            bridge.shutdown();
            let _ = shutdown_tx.send(true);
            let _ = server_task.await;
            rpc_handler.abort();
        });
    }

    #[test]
    fn ipc_bridge_recovers_after_offline_start_and_keeps_connection_on_rpc_error() {
        let pipe_name = format!(r"\\.\pipe\lumos-ui-ipc-recover-{}", std::process::id());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");

        rt.block_on(async {
            let (bridge, mut rx) = IpcBridge::spawn_for_pipe(pipe_name.clone());

            // 1. Offline attempt emits Disconnected without panicking.
            let mut saw_disconnected = false;
            let offline_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
            while tokio::time::Instant::now() < offline_deadline {
                if let Ok(Some(ev)) =
                    tokio::time::timeout(Duration::from_millis(250), rx.next()).await
                    && matches!(
                        ev,
                        UiBridgeEvent::ConnectionChanged(ConnectionState::Disconnected(_))
                    )
                {
                    saw_disconnected = true;
                    break;
                }
            }
            assert!(
                saw_disconnected,
                "expected Disconnected before server binds"
            );

            // 2. Bind server and wake reconnect_now().
            let server = PipeServer::bind(pipe_name).expect("bind recovery test pipe");
            let (rpc_tx, mut rpc_rx) = tokio::sync::mpsc::channel::<IncomingRpc>(32);
            let (events_tx, _) = tokio::sync::broadcast::channel::<DaemonEvent>(32);
            let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);

            let events_broadcast = events_tx.clone();
            let server_task = tokio::spawn(async move {
                let _ = server.run(rpc_tx, events_tx, shutdown_rx).await;
            });

            let rpc_handler = tokio::spawn(async move {
                while let Some(req) = rpc_rx.recv().await {
                    let reply = match req.command {
                        LumosCommand::GetStatus => {
                            let status = DaemonStatus {
                                version: "0.1.0".to_owned(),
                                active_source: OverrideSource::Scheduled,
                                solar_phase: SolarPhase::Day,
                                next_event: None,
                                pause_remaining_secs: None,
                                timed_profile_name: None,
                                timed_profile_remaining_secs: None,
                                extended_gamma_unlocked: false,
                                hdr_profiles_installed: false,
                                hotkey_errors: Default::default(),
                                has_manual_offset: false,
                                schedule_preview_active: false,
                                grayscale_enabled: false,
                                smart_lighting: lumos_core::ipc::SmartLightingStatus::default(),
                                als: Default::default(),
                                monitors: vec![],
                            };
                            Ok(serde_json::to_value(status).unwrap())
                        }
                        LumosCommand::GetConfig => {
                            Ok(serde_json::to_value(LumosConfig::default()).unwrap())
                        }
                        LumosCommand::SubscribeEvents => Ok(json!({ "subscribed": true })),
                        LumosCommand::UpdateConfig(_) => Err(RpcError {
                            code: -32602,
                            message: "invalid patch".to_owned(),
                            data: None,
                        }),
                        LumosCommand::SetOverride(p) => {
                            let status = DaemonStatus {
                                version: "0.1.0".to_owned(),
                                active_source: OverrideSource::ManualInteractive,
                                solar_phase: SolarPhase::Day,
                                next_event: None,
                                pause_remaining_secs: None,
                                timed_profile_name: None,
                                timed_profile_remaining_secs: None,
                                extended_gamma_unlocked: false,
                                hdr_profiles_installed: false,
                                hotkey_errors: Default::default(),
                                has_manual_offset: false,
                                schedule_preview_active: false,
                                grayscale_enabled: false,
                                smart_lighting: lumos_core::ipc::SmartLightingStatus::default(),
                                als: Default::default(),
                                monitors: vec![MonitorStatus {
                                    id: "m1".to_owned(),
                                    friendly_name: "Disp".to_owned(),
                                    is_primary: true,
                                    hdr_active: false,
                                    acm_active: false,
                                    supports_ddcci: false,
                                    supports_wmi_brightness: false,
                                    current_kelvin: p.kelvin.unwrap_or(6500),
                                    software_brightness: 1.0,
                                    hardware_brightness: None,
                                    override_source: OverrideSource::ManualInteractive,
                                    active_backend: lumos_core::ipc::ColorBackendKind::Gdi,
                                    rgb_gain_capabilities: None,
                                    ddc_capabilities: None,
                                    hardware_contrast_percent: None,
                                    input_source: None,
                                    color_preset: None,
                                    hidden: false,
                                    connection_type: String::new(),
                                    bounds: lumos_core::ipc::MonitorBounds::default(),
                                    generic_vcp_features: Vec::new(),
                                    generic_vcp_values: Vec::new(),
                                    brightness_vcp: None,
                                    pause_remaining_secs: None,
                                    als_active: false,
                                    als_mapped_percent: None,
                                }],
                            };
                            Ok(serde_json::to_value(status).unwrap())
                        }
                        other => Err(RpcError {
                            code: -32601,
                            message: format!("unhandled {other:?}"),
                            data: None,
                        }),
                    };
                    let _ = req.reply.send(reply);
                }
            });

            bridge.reconnect_now();

            let mut saw_connected = false;
            let mut sent_bad_cfg = false;
            let mut saw_rpc_error = false;
            let mut saw_override_status = false;
            let mut saw_topology = false;

            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            while tokio::time::Instant::now() < deadline {
                if let Ok(Some(ev)) =
                    tokio::time::timeout(Duration::from_millis(250), rx.next()).await
                {
                    match ev {
                        UiBridgeEvent::ConnectionChanged(ConnectionState::Connected) => {
                            saw_connected = true;
                        }
                        UiBridgeEvent::Config(_) if saw_connected && !sent_bad_cfg => {
                            sent_bad_cfg = true;
                            bridge.send(UiCommand::UpdateConfig(UpdateConfigParams {
                                patch: json!({ "invalid": true }),
                            }));
                        }
                        UiBridgeEvent::RpcError(msg) => {
                            assert!(msg.contains("invalid patch"));
                            saw_rpc_error = true;
                            bridge.send(UiCommand::SetOverride(SetOverrideParams {
                                monitor_id: None,
                                kelvin: Some(2700),
                                sw_brightness: None,
                                hw_brightness: None,
                                commit_hardware: false,
                            }));
                        }
                        UiBridgeEvent::Status(s) if saw_rpc_error => {
                            assert_eq!(s.monitors.len(), 1);
                            assert_eq!(s.monitors[0].current_kelvin, 2700);
                            saw_override_status = true;
                            let _ = events_broadcast.send(DaemonEvent::TopologyChanged {
                                monitors: s.monitors.clone(),
                            });
                        }
                        UiBridgeEvent::TopologyChanged { monitors } if saw_override_status => {
                            assert_eq!(monitors.len(), 1);
                            saw_topology = true;
                            break;
                        }
                        UiBridgeEvent::ConnectionChanged(ConnectionState::Disconnected(err)) => {
                            panic!("unexpected disconnect after recovery: {err}");
                        }
                        _ => {}
                    }
                }
            }

            assert!(saw_connected, "expected reconnect to succeed");
            assert!(saw_rpc_error, "expected RpcError event");
            assert!(
                saw_override_status,
                "expected SetOverride status after RPC error"
            );
            assert!(saw_topology, "expected TopologyChanged broadcast");

            bridge.shutdown();
            let _ = shutdown_tx.send(true);
            let _ = server_task.await;
            rpc_handler.abort();
        });
    }

    #[test]
    fn ipc_bridge_shutdown_cancels_offline_wait_promptly() {
        let pipe_name = format!(r"\\.\pipe\lumos-ui-ipc-missing-{}", std::process::id());
        let (bridge, _rx) = IpcBridge::spawn_for_pipe(pipe_name);
        std::thread::sleep(Duration::from_millis(80));
        let started = std::time::Instant::now();
        bridge.shutdown();
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "shutdown must cancel offline reconnect backoff immediately"
        );
    }
}
