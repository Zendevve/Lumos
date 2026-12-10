//! Non-blocking coalescing hardware runner routing all GDI, DDC/CI, and WMI calls
//! off the Tokio `current_thread` coordinator loop onto dedicated `spawn_blocking` tasks.
//!
//! GDI gamma (`apply_color` + `check_gamma_drift`) and hardware backlight (`DDC/CI` + `WMI`)
//! run on independent serialized worker tasks so slow 50-200ms I2C DDC/CI transactions never
//! stall 30 Hz GDI gamma transitions or the gamma drift watchdog, while `check_gamma_drift`
//! still orders strictly after any pending `apply_color`.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use lumos_core::color::GammaRamp;
use lumos_core::config::DdcciConfig;
use lumos_display::guard::HardwareWriteStatus;
use lumos_display::{DdcCapabilities, RgbGainCapabilities, RgbGainPercent};
use lumos_display::{DisplayBackend, DisplayCommand, DisplayError, MonitorId, MonitorInfo};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::JoinHandle;
use tracing::{debug, warn};

#[derive(Debug, Clone)]
struct PendingHwWrite {
    seq: u64,
    monitor: MonitorInfo,
    percent: u8,
    now: DateTime<Utc>,
    is_interactive_commit: bool,
    ddcci_config: DdcciConfig,
}

#[derive(Debug)]
struct PendingWatchdogCheck {
    targets: Vec<(MonitorInfo, GammaRamp)>,
    reply: oneshot::Sender<Vec<WatchdogFinding>>,
}

#[derive(Debug, Clone)]
enum PendingMhc2Op {
    Apply {
        monitor: MonitorInfo,
        profile_name: String,
    },
    Restore {
        monitor: MonitorInfo,
    },
}

#[derive(Debug, Default)]
struct PendingColorState {
    color_updates: BTreeMap<MonitorId, (MonitorInfo, DisplayCommand)>,
    mhc2_updates: BTreeMap<MonitorId, PendingMhc2Op>,
    watchdog_checks: Vec<PendingWatchdogCheck>,
    shutdown: bool,
}

#[derive(Debug, Clone)]
struct PendingRgbGainWrite {
    seq: u64,
    monitor: MonitorInfo,
    percent: RgbGainPercent,
    now: DateTime<Utc>,
    is_interactive_commit: bool,
    ddcci_config: DdcciConfig,
}

#[derive(Debug, Clone)]
struct PendingContrastWrite {
    seq: u64,
    monitor: MonitorInfo,
    percent: u8,
    now: DateTime<Utc>,
    is_interactive_commit: bool,
    ddcci_config: DdcciConfig,
}

#[derive(Debug, Clone)]
struct PendingPowerWrite {
    seq: u64,
    monitor: MonitorInfo,
    now: DateTime<Utc>,
    is_interactive_commit: bool,
    ddcci_config: DdcciConfig,
}

/// Which discrete DDC/CI quantity a one-shot verb addresses (#66).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscreteVcpKind {
    InputSource,
    ColorPreset,
}

impl DiscreteVcpKind {
    #[must_use]
    pub const fn code(self) -> u8 {
        match self {
            Self::InputSource => lumos_display::VCP_CODE_INPUT_SOURCE,
            Self::ColorPreset => lumos_display::VCP_CODE_COLOR_PRESET,
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::InputSource => "input source (0x60)",
            Self::ColorPreset => "colour preset (0x14)",
        }
    }

    #[must_use]
    pub fn value_label(self, value: u8) -> String {
        match self {
            Self::InputSource => lumos_display::input_source_label(value),
            Self::ColorPreset => lumos_display::color_preset_label(value),
        }
    }
}

#[derive(Debug)]
struct PendingDiscreteWrite {
    seq: u64,
    kind: DiscreteVcpKind,
    monitor: MonitorInfo,
    value: u8,
    now: DateTime<Utc>,
    is_interactive_commit: bool,
    ddcci_config: DdcciConfig,
    reply: Option<oneshot::Sender<Result<HardwareWriteStatus, DisplayError>>>,
}

#[derive(Debug)]
struct PendingDiscreteRead {
    kind: DiscreteVcpKind,
    monitor: MonitorInfo,
    reply: Option<oneshot::Sender<Result<u8, DisplayError>>>,
}

#[derive(Debug, Clone)]
struct PendingGenericVcpWrite {
    seq: u64,
    monitor: MonitorInfo,
    percent: u8,
    now: DateTime<Utc>,
    is_interactive_commit: bool,
    ddcci_config: DdcciConfig,
}

#[derive(Debug, Default)]
struct PendingHwState {
    hw_writes: BTreeMap<MonitorId, PendingHwWrite>,
    rgb_gain_writes: BTreeMap<MonitorId, PendingRgbGainWrite>,
    contrast_writes: BTreeMap<MonitorId, PendingContrastWrite>,
    rgb_gain_capability_queries: BTreeMap<MonitorId, MonitorInfo>,
    power_writes: BTreeMap<MonitorId, PendingPowerWrite>,
    // Discrete one-shot verbs (#66) are FIFO queues, never coalesced:
    // each RPC request owns its reply channel and must hear its own
    // outcome, unlike the coalescing continuous-quantity writes.
    discrete_writes: Vec<PendingDiscreteWrite>,
    discrete_reads: Vec<PendingDiscreteRead>,
    generic_writes: BTreeMap<(MonitorId, u8), PendingGenericVcpWrite>,
    shutdown: bool,
}

/// Result of a coalesced hardware brightness write reported back to the coordinator.
#[derive(Debug)]
pub struct HwWriteOutcome {
    pub seq: u64,
    pub monitor_id: MonitorId,
    pub requested_percent: u8,
    pub result: Result<HardwareWriteStatus, DisplayError>,
}

/// Outcome of a Hardware RGB Gain worker operation reported to the coordinator.
#[derive(Debug)]
pub enum RgbGainWorkerOutcome {
    Capabilities {
        monitor_id: MonitorId,
        capabilities: RgbGainCapabilities,
        /// Expanded DDC/CI capabilities (#63) parsed from the same
        /// capabilities-string read.
        ddc_capabilities: DdcCapabilities,
    },
    Write {
        seq: u64,
        monitor_id: MonitorId,
        requested: RgbGainPercent,
        result: Result<HardwareWriteStatus, DisplayError>,
    },
}

/// Outcome of a generic VCP worker write reported back to the coordinator
/// (#67).
#[derive(Debug)]
pub struct GenericVcpOutcome {
    pub seq: u64,
    pub monitor_id: MonitorId,
    pub code: u8,
    pub requested_percent: u8,
    pub result: Result<HardwareWriteStatus, DisplayError>,
}

/// Live generic VCP readback (#67): raw panel value plus its percent of the
/// capability-reported range (percent reads require a parsed range).
#[derive(Debug, Clone, Copy)]
pub struct GenericVcpRead {
    pub raw: u16,
    pub percent: u8,
    pub range: lumos_core::color_backend::VcpRange,
}

/// Outcome of a DDC/CI power-off (`0xE1`) worker write reported back to the
/// coordinator (#69).
#[derive(Debug)]
pub struct PowerOffOutcome {
    pub seq: u64,
    pub monitor_id: MonitorId,
    pub result: Result<HardwareWriteStatus, DisplayError>,
}

/// Outcome of a DDC/CI contrast (`0x12`) worker write reported back to the
/// coordinator (#65).
#[derive(Debug)]
pub struct ContrastWorkerOutcome {
    pub seq: u64,
    pub monitor_id: MonitorId,
    pub requested_percent: u8,
    pub result: Result<HardwareWriteStatus, DisplayError>,
}

/// Outcome of a discrete input/preset worker operation (#66) reported
/// back to the coordinator (in addition to the per-request reply).
#[derive(Debug)]
pub enum DiscreteWorkerOutcome {
    Read {
        monitor_id: MonitorId,
        kind: DiscreteVcpKind,
        result: Result<u8, DisplayError>,
    },
    Write {
        seq: u64,
        monitor_id: MonitorId,
        kind: DiscreteVcpKind,
        requested_value: u8,
        result: Result<HardwareWriteStatus, DisplayError>,
    },
}

/// Outcome of reading back a monitor's GDI gamma LUT during the watchdog pass.
#[derive(Debug)]
pub enum WatchdogFinding {
    Ok,
    Drifted(MonitorId),
    Unsupported(MonitorId),
}

/// Serialized non-blocking hardware dispatcher preventing 30 Hz frame backlog,
/// isolating slow DDC/CI I/O from 30 Hz GDI LUT fades, serializing watchdog readbacks
/// after pending color writes, and ensuring exit `reset_all()` runs strictly after any
/// in-flight `apply_color()`.
pub struct HardwareRunner {
    backend: Arc<dyn DisplayBackend>,
    pending_color: Arc<Mutex<PendingColorState>>,
    color_notify: Arc<Notify>,
    color_handle: Option<JoinHandle<()>>,
    pending_hw: Arc<Mutex<PendingHwState>>,
    hw_notify: Arc<Notify>,
    hw_handle: Option<JoinHandle<()>>,
}

impl HardwareRunner {
    pub fn spawn(
        backend: Arc<dyn DisplayBackend>,
        outcome_tx: mpsc::UnboundedSender<HwWriteOutcome>,
        rgb_gain_outcome_tx: mpsc::UnboundedSender<RgbGainWorkerOutcome>,
        contrast_outcome_tx: mpsc::UnboundedSender<ContrastWorkerOutcome>,
        power_off_outcome_tx: mpsc::UnboundedSender<PowerOffOutcome>,
        discrete_outcome_tx: mpsc::UnboundedSender<DiscreteWorkerOutcome>,
        generic_vcp_outcome_tx: mpsc::UnboundedSender<GenericVcpOutcome>,
    ) -> Self {
        let pending_color = Arc::new(Mutex::new(PendingColorState::default()));
        let color_notify = Arc::new(Notify::new());
        let pending_hw = Arc::new(Mutex::new(PendingHwState::default()));
        let hw_notify = Arc::new(Notify::new());

        let color_backend = Arc::clone(&backend);
        let color_state = Arc::clone(&pending_color);
        let color_wake = Arc::clone(&color_notify);
        let color_handle = tokio::spawn(async move {
            loop {
                let (colors, mhc2s, watchdogs, should_stop) = {
                    let mut st = color_state.lock().unwrap_or_else(|p| p.into_inner());
                    let colors = std::mem::take(&mut st.color_updates);
                    let mhc2s = std::mem::take(&mut st.mhc2_updates);
                    let watchdogs = std::mem::take(&mut st.watchdog_checks);
                    (colors, mhc2s, watchdogs, st.shutdown)
                };

                if colors.is_empty() && mhc2s.is_empty() && watchdogs.is_empty() {
                    if should_stop {
                        break;
                    }
                    color_wake.notified().await;
                    continue;
                }

                // Taken `Restore` ops are processed below even when `should_stop`: breaking
                // here would silently discard queued WCS restores (e.g. daemon exit).

                if !colors.is_empty() || !mhc2s.is_empty() {
                    let b = Arc::clone(&color_backend);
                    let _ = tokio::task::spawn_blocking(move || {
                        let mut applies = Vec::new();
                        for (id, op) in mhc2s {
                            match op {
                                PendingMhc2Op::Restore { monitor } => {
                                    if let Err(err) = b.restore_mhc2_profile(&monitor) {
                                        warn!(monitor_id = %id.0, error = %err, "Failed restoring WCS MHC2 display profile");
                                    }
                                }
                                PendingMhc2Op::Apply {
                                    monitor,
                                    profile_name,
                                } => applies.push((id, monitor, profile_name)),
                            }
                        }

                        for (id, (mon, cmd)) in colors {
                            match b.apply_color(&mon, &cmd) {
                                Ok(()) => {}
                                Err(DisplayError::Unsupported(_)) => {
                                    debug!(monitor_id = %id.0, "Skipped apply_color on HDR/unsupported monitor");
                                }
                                Err(err) => {
                                    warn!(monitor_id = %id.0, error = %err, "Failed applying GDI color ramp");
                                }
                            }
                        }

                        for (id, mon, profile_name) in applies {
                            match b.apply_mhc2_profile(&mon, &profile_name) {
                                Ok(()) => {}
                                Err(DisplayError::Unsupported(_)) => {
                                    debug!(monitor_id = %id.0, profile = %profile_name, "Skipped apply_mhc2_profile on unsupported monitor");
                                }
                                Err(err) => {
                                    warn!(monitor_id = %id.0, profile = %profile_name, error = %err, "Failed applying WCS MHC2 display profile");
                                }
                            }
                        }
                    })
                    .await;
                }

                // Process watchdog checks strictly AFTER pending `color_updates` so
                // `GetDeviceGammaRamp` never races ahead of a queued `SetDeviceGammaRamp`.
                for PendingWatchdogCheck { targets, reply } in watchdogs {
                    let b = Arc::clone(&color_backend);
                    let findings = tokio::task::spawn_blocking(move || {
                        let mut out = Vec::with_capacity(targets.len());
                        for (mon, expected) in targets {
                            match b.read_gamma_ramp(&mon) {
                                Ok(actual) => {
                                    if has_gamma_drifted(&actual, &expected) {
                                        out.push(WatchdogFinding::Drifted(mon.id));
                                    } else {
                                        out.push(WatchdogFinding::Ok);
                                    }
                                }
                                Err(DisplayError::Unsupported(_)) => {
                                    out.push(WatchdogFinding::Unsupported(mon.id));
                                }
                                Err(err) => {
                                    debug!(
                                        monitor_id = %mon.id.0,
                                        error = %err,
                                        "Gamma watchdog readback failed"
                                    );
                                }
                            }
                        }
                        out
                    })
                    .await
                    .unwrap_or_default();
                    let _ = reply.send(findings);
                }

                if should_stop {
                    break;
                }
            }
        });

        let hw_backend = Arc::clone(&backend);
        let hw_state = Arc::clone(&pending_hw);
        let hw_wake = Arc::clone(&hw_notify);
        let hw_handle = tokio::spawn(async move {
            loop {
                let (
                    hw_writes,
                    rgb_gain_writes,
                    contrast_writes,
                    caps_queries,
                    power_writes,
                    discrete_writes,
                    discrete_reads,
                    generic_writes,
                    should_stop,
                ) = {
                    let mut st = hw_state.lock().unwrap_or_else(|p| p.into_inner());
                    let writes = std::mem::take(&mut st.hw_writes);
                    let gains = std::mem::take(&mut st.rgb_gain_writes);
                    let contrasts = std::mem::take(&mut st.contrast_writes);
                    let caps = std::mem::take(&mut st.rgb_gain_capability_queries);
                    let powers = std::mem::take(&mut st.power_writes);
                    let disc_writes = std::mem::take(&mut st.discrete_writes);
                    let disc_reads = std::mem::take(&mut st.discrete_reads);
                    let generics = std::mem::take(&mut st.generic_writes);
                    (
                        writes,
                        gains,
                        contrasts,
                        caps,
                        powers,
                        disc_writes,
                        disc_reads,
                        generics,
                        st.shutdown,
                    )
                };

                if should_stop {
                    break;
                }

                if hw_writes.is_empty()
                    && rgb_gain_writes.is_empty()
                    && contrast_writes.is_empty()
                    && caps_queries.is_empty()
                    && power_writes.is_empty()
                    && discrete_writes.is_empty()
                    && discrete_reads.is_empty()
                    && generic_writes.is_empty()
                {
                    hw_wake.notified().await;
                    continue;
                }

                let b = Arc::clone(&hw_backend);
                let tx = outcome_tx.clone();
                let gain_tx = rgb_gain_outcome_tx.clone();
                let contrast_tx = contrast_outcome_tx.clone();
                let power_tx = power_off_outcome_tx.clone();
                let discrete_tx = discrete_outcome_tx.clone();
                let generic_tx = generic_vcp_outcome_tx.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    for (id, mon) in caps_queries {
                        let capabilities = b.rgb_gain_capabilities(&mon);
                        // Cache hit after the RGB read above on the
                        // Windows backend; no second hardware access.
                        let ddc_capabilities = b.ddc_capabilities(&mon);
                        let _ = gain_tx.send(RgbGainWorkerOutcome::Capabilities {
                            monitor_id: id,
                            capabilities,
                            ddc_capabilities,
                        });
                    }
                    for (id, req) in hw_writes {
                        let res = b.set_hardware_brightness_with_policy(
                            &req.monitor,
                            req.percent,
                            req.now,
                            req.is_interactive_commit,
                            Some(&req.ddcci_config),
                        );
                        let _ = tx.send(HwWriteOutcome {
                            seq: req.seq,
                            monitor_id: id,
                            requested_percent: req.percent,
                            result: res,
                        });
                    }
                    for (id, req) in rgb_gain_writes {
                        let res = b.set_rgb_gain_with_policy(
                            &req.monitor,
                            req.percent,
                            req.now,
                            req.is_interactive_commit,
                            Some(&req.ddcci_config),
                        );
                        let _ = gain_tx.send(RgbGainWorkerOutcome::Write {
                            seq: req.seq,
                            monitor_id: id,
                            requested: req.percent,
                            result: res,
                        });
                    }
                    for (id, req) in contrast_writes {
                        let res = b.set_contrast_with_policy(
                            &req.monitor,
                            req.percent,
                            req.now,
                            req.is_interactive_commit,
                            Some(&req.ddcci_config),
                        );
                        let _ = contrast_tx.send(ContrastWorkerOutcome {
                            seq: req.seq,
                            monitor_id: id,
                            requested_percent: req.percent,
                            result: res,
                        });
                    }
                    for (id, req) in power_writes {
                        let res = b.set_display_power_off_with_policy(
                            &req.monitor,
                            req.now,
                            req.is_interactive_commit,
                            Some(&req.ddcci_config),
                        );
                        let _ = power_tx.send(PowerOffOutcome {
                            seq: req.seq,
                            monitor_id: id,
                            result: res,
                        });
                    }
                    for req in discrete_reads {
                        let res = match req.kind {
                            DiscreteVcpKind::InputSource => b.read_input_source(&req.monitor),
                            DiscreteVcpKind::ColorPreset => b.read_color_preset(&req.monitor),
                        };
                        let _ = discrete_tx.send(DiscreteWorkerOutcome::Read {
                            monitor_id: req.monitor.id.clone(),
                            kind: req.kind,
                            result: res.clone(),
                        });
                        if let Some(reply) = req.reply {
                            let _ = reply.send(res);
                        }
                    }
                    for req in discrete_writes {
                        let res = match req.kind {
                            DiscreteVcpKind::InputSource => b.set_input_source_with_policy(
                                &req.monitor,
                                req.value,
                                req.now,
                                req.is_interactive_commit,
                                Some(&req.ddcci_config),
                            ),
                            DiscreteVcpKind::ColorPreset => b.set_color_preset_with_policy(
                                &req.monitor,
                                req.value,
                                req.now,
                                req.is_interactive_commit,
                                Some(&req.ddcci_config),
                            ),
                        };
                        let _ = discrete_tx.send(DiscreteWorkerOutcome::Write {
                            seq: req.seq,
                            monitor_id: req.monitor.id.clone(),
                            kind: req.kind,
                            requested_value: req.value,
                            result: res.clone(),
                        });
                        if let Some(reply) = req.reply {
                            let _ = reply.send(res);
                        }
                    }
                    for ((id, code), req) in generic_writes {
                        let res = b.set_generic_vcp_with_policy(
                            &req.monitor,
                            code,
                            req.percent,
                            req.now,
                            req.is_interactive_commit,
                            Some(&req.ddcci_config),
                        );
                        let _ = generic_tx.send(GenericVcpOutcome {
                            seq: req.seq,
                            monitor_id: id,
                            code,
                            requested_percent: req.percent,
                            result: res,
                        });
                    }
                })
                .await;
            }
        });

        Self {
            backend,
            pending_color,
            color_notify,
            color_handle: Some(color_handle),
            pending_hw,
            hw_notify,
            hw_handle: Some(hw_handle),
        }
    }

    pub fn backend(&self) -> &Arc<dyn DisplayBackend> {
        &self.backend
    }

    /// Enqueues a software GDI color update, coalescing any unstarted prior frame for `monitor.id`.
    pub fn queue_color(&self, monitor: MonitorInfo, cmd: DisplayCommand) {
        let mut st = self.pending_color.lock().unwrap_or_else(|p| p.into_inner());
        if st.shutdown {
            return;
        }
        st.color_updates.insert(monitor.id.clone(), (monitor, cmd));
        self.color_notify.notify_one();
    }

    /// Enqueues a quantized or custom `MHC2` WCS profile association for `monitor.id`.
    pub fn queue_mhc2_apply(&self, monitor: MonitorInfo, profile_name: String) {
        let mut st = self.pending_color.lock().unwrap_or_else(|p| p.into_inner());
        if st.shutdown {
            return;
        }
        st.mhc2_updates.insert(
            monitor.id.clone(),
            PendingMhc2Op::Apply {
                monitor,
                profile_name,
            },
        );
        self.color_notify.notify_one();
    }

    /// Enqueues restoring the snapshotted prior default WCS profile for `monitor.id`.
    pub fn queue_mhc2_restore(&self, monitor: MonitorInfo) {
        let mut st = self.pending_color.lock().unwrap_or_else(|p| p.into_inner());
        if st.shutdown {
            return;
        }
        st.mhc2_updates
            .insert(monitor.id.clone(), PendingMhc2Op::Restore { monitor });
        self.color_notify.notify_one();
    }

    /// Enqueues a DDC/CI or WMI brightness write, coalescing pending updates for `monitor.id`
    /// without downgrading an already-queued interactive commit to scheduled.
    pub fn queue_hardware_brightness(
        &self,
        seq: u64,
        monitor: MonitorInfo,
        percent: u8,
        now: DateTime<Utc>,
        is_interactive_commit: bool,
        ddcci_config: DdcciConfig,
    ) {
        let mut st = self.pending_hw.lock().unwrap_or_else(|p| p.into_inner());
        if st.shutdown {
            return;
        }
        let clamped = percent.min(100);
        let preserve_interactive = st
            .hw_writes
            .get(&monitor.id)
            .is_some_and(|prev| prev.is_interactive_commit && prev.percent == clamped);

        st.hw_writes.insert(
            monitor.id.clone(),
            PendingHwWrite {
                seq,
                monitor,
                percent: clamped,
                now,
                is_interactive_commit: is_interactive_commit || preserve_interactive,
                ddcci_config,
            },
        );
        self.hw_notify.notify_one();
    }

    /// Enqueues a Hardware RGB Gain write, coalescing pending updates for
    /// `monitor.id` without downgrading an already-queued interactive commit
    /// to scheduled when the percent triple matches.
    pub fn queue_rgb_gain(
        &self,
        seq: u64,
        monitor: MonitorInfo,
        percent: RgbGainPercent,
        now: DateTime<Utc>,
        is_interactive_commit: bool,
        ddcci_config: DdcciConfig,
    ) {
        let mut st = self.pending_hw.lock().unwrap_or_else(|p| p.into_inner());
        if st.shutdown {
            return;
        }
        let clamped = RgbGainPercent::new(percent.0);
        let preserve_interactive = st
            .rgb_gain_writes
            .get(&monitor.id)
            .is_some_and(|prev| prev.is_interactive_commit && prev.percent == clamped);

        st.rgb_gain_writes.insert(
            monitor.id.clone(),
            PendingRgbGainWrite {
                seq,
                monitor,
                percent: clamped,
                now,
                is_interactive_commit: is_interactive_commit || preserve_interactive,
                ddcci_config,
            },
        );
        self.hw_notify.notify_one();
    }

    /// Enqueues a DDC/CI contrast (`0x12`) write (#65), coalescing pending
    /// updates for `monitor.id` without downgrading an already-queued
    /// interactive commit to scheduled when the percent matches.
    pub fn queue_contrast(
        &self,
        seq: u64,
        monitor: MonitorInfo,
        percent: u8,
        now: DateTime<Utc>,
        is_interactive_commit: bool,
        ddcci_config: DdcciConfig,
    ) {
        let mut st = self.pending_hw.lock().unwrap_or_else(|p| p.into_inner());
        if st.shutdown {
            return;
        }
        let clamped = percent.min(100);
        let preserve_interactive = st
            .contrast_writes
            .get(&monitor.id)
            .is_some_and(|prev| prev.is_interactive_commit && prev.percent == clamped);

        st.contrast_writes.insert(
            monitor.id.clone(),
            PendingContrastWrite {
                seq,
                monitor,
                percent: clamped,
                now,
                is_interactive_commit: is_interactive_commit || preserve_interactive,
                ddcci_config,
            },
        );
        self.hw_notify.notify_one();
    }

    /// Enqueues an MCCS capabilities query for `monitor` (deduplicated while pending).
    pub fn queue_rgb_gain_capabilities_query(&self, monitor: MonitorInfo) {
        let mut st = self.pending_hw.lock().unwrap_or_else(|p| p.into_inner());
        if st.shutdown {
            return;
        }
        st.rgb_gain_capability_queries
            .entry(monitor.id.clone())
            .or_insert(monitor);
        self.hw_notify.notify_one();
    }

    /// Enqueues a DDC/CI power-off (`0xE1`) write (#69), coalescing pending
    /// writes for `monitor.id` without downgrading an interactive commit.
    pub fn queue_display_power_off(
        &self,
        seq: u64,
        monitor: MonitorInfo,
        now: DateTime<Utc>,
        is_interactive_commit: bool,
        ddcci_config: DdcciConfig,
    ) {
        let mut st = self.pending_hw.lock().unwrap_or_else(|p| p.into_inner());
        if st.shutdown {
            return;
        }
        let preserve_interactive = st
            .power_writes
            .get(&monitor.id)
            .is_some_and(|prev| prev.is_interactive_commit);

        st.power_writes.insert(
            monitor.id.clone(),
            PendingPowerWrite {
                seq,
                monitor,
                now,
                is_interactive_commit: is_interactive_commit || preserve_interactive,
                ddcci_config,
            },
        );
        self.hw_notify.notify_one();
    }

    /// Enqueues a discrete read (#66) on the hardware worker and returns
    /// the per-request reply receiver. Never coalesced: concurrent reads
    /// each hear their own outcome.
    pub fn queue_discrete_read(
        &self,
        kind: DiscreteVcpKind,
        monitor: MonitorInfo,
    ) -> oneshot::Receiver<Result<u8, DisplayError>> {
        let (tx, rx) = oneshot::channel();
        let mut st = self.pending_hw.lock().unwrap_or_else(|p| p.into_inner());
        if st.shutdown {
            return rx;
        }
        st.discrete_reads.push(PendingDiscreteRead {
            kind,
            monitor,
            reply: Some(tx),
        });
        self.hw_notify.notify_one();
        rx
    }

    /// Enqueues a discrete write (#66) on the hardware worker behind the
    /// shared EEPROM floors and returns the per-request reply receiver.
    #[allow(clippy::too_many_arguments)]
    pub fn queue_discrete_write(
        &self,
        seq: u64,
        kind: DiscreteVcpKind,
        monitor: MonitorInfo,
        value: u8,
        now: DateTime<Utc>,
        is_interactive_commit: bool,
        ddcci_config: DdcciConfig,
    ) -> oneshot::Receiver<Result<HardwareWriteStatus, DisplayError>> {
        let (tx, rx) = oneshot::channel();
        let mut st = self.pending_hw.lock().unwrap_or_else(|p| p.into_inner());
        if st.shutdown {
            return rx;
        }
        st.discrete_writes.push(PendingDiscreteWrite {
            seq,
            kind,
            monitor,
            value,
            now,
            is_interactive_commit,
            ddcci_config,
            reply: Some(tx),
        });
        self.hw_notify.notify_one();
        rx
    }

    /// Enqueues a generic VCP write (#67), coalescing pending updates for
    /// `(monitor.id, code)` without downgrading an already-queued
    /// interactive commit to scheduled when the percent matches.
    #[allow(clippy::too_many_arguments)]
    pub fn queue_generic_vcp(
        &self,
        seq: u64,
        monitor: MonitorInfo,
        code: u8,
        percent: u8,
        now: DateTime<Utc>,
        is_interactive_commit: bool,
        ddcci_config: DdcciConfig,
    ) {
        let mut st = self.pending_hw.lock().unwrap_or_else(|p| p.into_inner());
        if st.shutdown {
            return;
        }
        let clamped = percent.min(100);
        let key = (monitor.id.clone(), code);
        let preserve_interactive = st
            .generic_writes
            .get(&key)
            .is_some_and(|prev| prev.is_interactive_commit && prev.percent == clamped);

        st.generic_writes.insert(
            key,
            PendingGenericVcpWrite {
                seq,
                monitor,
                percent: clamped,
                now,
                is_interactive_commit: is_interactive_commit || preserve_interactive,
                ddcci_config,
            },
        );
        self.hw_notify.notify_one();
    }

    /// Probes parsed DDC/CI capabilities for `monitor` off the Tokio loop
    /// (#67 eligibility checks on explicit get/set actions).
    pub async fn probe_ddc_capabilities(&self, monitor: MonitorInfo) -> DdcCapabilities {
        let b = Arc::clone(&self.backend);
        tokio::task::spawn_blocking(move || b.ddc_capabilities(&monitor))
            .await
            .unwrap_or_default()
    }

    /// Reads one generic VCP code live off the Tokio loop (#67): raw value
    /// plus percent of its capability range. Percent requires a parsed
    /// range (raw reads via the backend still work without one).
    pub async fn read_generic_vcp_value(
        &self,
        monitor: MonitorInfo,
        code: u8,
    ) -> Result<GenericVcpRead, DisplayError> {
        let b = Arc::clone(&self.backend);
        tokio::task::spawn_blocking(move || {
            let caps = b.ddc_capabilities(&monitor);
            let range = match lumos_core::color_backend::generic_vcp_eligibility(code, &caps) {
                lumos_core::color_backend::GenericVcpEligibility::Eligible { range } => range,
                lumos_core::color_backend::GenericVcpEligibility::ReportedWithoutRange => {
                    return Err(DisplayError::Unsupported(format!(
                        "generic VCP 0x{code:02X} reported without a range on '{}'; percent read unavailable",
                        monitor.id.0
                    )));
                }
                lumos_core::color_backend::GenericVcpEligibility::DeniedDedicated
                | lumos_core::color_backend::GenericVcpEligibility::NotReported => {
                    return Err(DisplayError::Unsupported(monitor.id.0.clone()));
                }
            };
            let raw = b.read_generic_vcp(&monitor, code)?;
            let percent = lumos_core::color_backend::generic_raw_to_percent(raw, range);
            Ok(GenericVcpRead {
                raw,
                percent,
                range,
            })
        })
        .await
        .map_err(|e| DisplayError::BackendFailure(format!("generic VCP read task panicked: {e}")))?
    }

    /// Enumerates monitors and probes initial hardware brightness off the Tokio loop.
    pub async fn enumerate_with_initial_brightness(
        &self,
    ) -> Result<(Vec<MonitorInfo>, BTreeMap<MonitorId, u8>), DisplayError> {
        let b = Arc::clone(&self.backend);
        tokio::task::spawn_blocking(move || {
            let monitors = b.enumerate_monitors()?;
            let hw = read_hw_for_list(&*b, &monitors);
            Ok((monitors, hw))
        })
        .await
        .map_err(|e| DisplayError::BackendFailure(format!("enumerate task panicked: {e}")))?
    }

    /// Reads initial hardware brightness for newly hotplugged monitors off the Tokio loop.
    pub async fn read_initial_brightness_for(
        &self,
        monitors: Vec<MonitorInfo>,
    ) -> BTreeMap<MonitorId, u8> {
        if monitors.is_empty() {
            return BTreeMap::new();
        }
        let b = Arc::clone(&self.backend);
        tokio::task::spawn_blocking(move || read_hw_for_list(&*b, &monitors))
            .await
            .unwrap_or_default()
    }

    /// Reads one monitor's live contrast percent off the Tokio loop (#65).
    pub async fn read_hardware_contrast(&self, monitor: MonitorInfo) -> Result<u8, DisplayError> {
        let b = Arc::clone(&self.backend);
        tokio::task::spawn_blocking(move || b.read_hardware_contrast(&monitor))
            .await
            .map_err(|e| {
                DisplayError::BackendFailure(format!("contrast read task panicked: {e}"))
            })?
    }

    /// Reads live contrast percents for `monitors` off the Tokio loop (#65),
    /// used to seed first-edit defaults and status without a write.
    /// Block-DDC monitors (`blocked`) are never read proactively.
    pub async fn read_initial_contrast_for(
        &self,
        monitors: Vec<MonitorInfo>,
        blocked: &std::collections::BTreeSet<MonitorId>,
    ) -> BTreeMap<MonitorId, u8> {
        if monitors.is_empty() {
            return BTreeMap::new();
        }
        let blocked = blocked.clone();
        let b = Arc::clone(&self.backend);
        tokio::task::spawn_blocking(move || {
            let mut out = BTreeMap::new();
            for mon in &monitors {
                if mon.supports_ddcci
                    && !blocked.contains(&mon.id)
                    && let Ok(pct) = b.read_hardware_contrast(mon)
                {
                    out.insert(mon.id.clone(), pct.min(100));
                }
            }
            out
        })
        .await
        .unwrap_or_default()
    }

    /// Refreshes monitor topology off the Tokio loop.
    pub async fn enumerate_monitors(&self) -> Result<Vec<MonitorInfo>, DisplayError> {
        let b = Arc::clone(&self.backend);
        tokio::task::spawn_blocking(move || b.enumerate_monitors())
            .await
            .map_err(|e| DisplayError::BackendFailure(format!("enumerate task panicked: {e}")))?
    }

    /// Checks active SDR monitors for external GDI gamma LUT drift strictly after any
    /// queued `apply_color` frames on the GDI color worker.
    pub async fn check_gamma_drift(
        &self,
        targets: Vec<(MonitorInfo, GammaRamp)>,
    ) -> Vec<WatchdogFinding> {
        if targets.is_empty() {
            return Vec::new();
        }
        let (tx, rx) = oneshot::channel();
        {
            let mut st = self.pending_color.lock().unwrap_or_else(|p| p.into_inner());
            if st.shutdown {
                return Vec::new();
            }
            st.watchdog_checks
                .push(PendingWatchdogCheck { targets, reply: tx });
            self.color_notify.notify_one();
        }
        rx.await.unwrap_or_default()
    }

    /// Stops pending hardware work, waits for any in-flight `apply_color` to finish,
    /// and restores neutral `6500K` GDI gamma ramps if `restore_gamma_on_exit` is `true`.
    ///
    /// When `restore_gamma_on_exit` is `false`, `reset_all()` is skipped but pending
    /// queued `Restore` ops are still executed here (on `spawn_blocking`) so queued
    /// MHC2/WCS restores enqueued during teardown are never discarded by the shutdown
    /// clear. Pending `Apply` ops are discarded, as are all ops when the `true` path
    /// already restores originals via `reset_all` (avoiding a double restore).
    pub async fn shutdown_and_restore(&mut self, restore_gamma_on_exit: bool) {
        let pending_restores: Vec<(MonitorId, MonitorInfo)> = {
            let mut st = self.pending_color.lock().unwrap_or_else(|p| p.into_inner());
            st.shutdown = true;
            st.color_updates.clear();
            let taken = std::mem::take(&mut st.mhc2_updates);
            st.watchdog_checks.clear();
            if restore_gamma_on_exit {
                Vec::new()
            } else {
                taken
                    .into_iter()
                    .filter_map(|(id, op)| match op {
                        PendingMhc2Op::Restore { monitor } => Some((id, monitor)),
                        PendingMhc2Op::Apply { .. } => None,
                    })
                    .collect()
            }
        };
        self.color_notify.notify_one();

        {
            let mut st = self.pending_hw.lock().unwrap_or_else(|p| p.into_inner());
            st.shutdown = true;
            st.hw_writes.clear();
            st.contrast_writes.clear();
            st.power_writes.clear();
            // Clearing drops the per-request reply senders, so any RPC
            // waiter queued at teardown resolves with a closed-channel
            // error instead of hanging.
            st.discrete_writes.clear();
            st.discrete_reads.clear();
            st.generic_writes.clear();
        }
        self.hw_notify.notify_one();

        if let Some(handle) = self.color_handle.take() {
            let _ = handle.await;
        }
        if let Some(handle) = self.hw_handle.take() {
            let _ = handle.await;
        }

        if restore_gamma_on_exit {
            let b = Arc::clone(&self.backend);
            match tokio::task::spawn_blocking(move || b.reset_all()).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    warn!(error = %err, "Failed restoring neutral gamma ramps during exit");
                }
                Err(err) => {
                    warn!(error = %err, "Gamma reset task failed during exit");
                }
            }
        } else if !pending_restores.is_empty() {
            let b = Arc::clone(&self.backend);
            let restore_task = tokio::task::spawn_blocking(move || {
                for (id, monitor) in pending_restores {
                    if let Err(err) = b.restore_mhc2_profile(&monitor) {
                        warn!(monitor_id = %id.0, error = %err, "Failed restoring WCS MHC2 display profile during exit");
                    }
                }
            });
            if let Err(err) = restore_task.await {
                warn!(error = %err, "MHC2 restore task failed during exit");
            }
        }
    }
}

fn read_hw_for_list(
    backend: &dyn DisplayBackend,
    monitors: &[MonitorInfo],
) -> BTreeMap<MonitorId, u8> {
    let mut hw = BTreeMap::new();
    for mon in monitors {
        if (mon.supports_ddcci || mon.supports_wmi_brightness || backend.sdr_white_capable(mon))
            && let Ok(pct) = backend.read_hardware_brightness(mon)
        {
            hw.insert(mon.id.clone(), pct.min(100));
        }
    }
    hw
}

/// Compares read-back LUT `actual` against `expected`, tolerating minor 8-bit/10-bit GPU DAC
/// quantization (`<= 257`) while still catching resets back to neutral even at mild shifts.
pub fn has_gamma_drifted(actual: &GammaRamp, expected: &GammaRamp) -> bool {
    let diff = max_lut_diff(actual, expected);
    if diff <= 16 {
        return false;
    }
    if diff > 257 {
        return true;
    }

    let neutral = GammaRamp::neutral();
    let expected_from_neutral = max_lut_diff(expected, &neutral);
    let actual_from_neutral = max_lut_diff(actual, &neutral);

    expected_from_neutral > 32 && actual_from_neutral <= 16
}

fn max_lut_diff(a: &GammaRamp, b: &GammaRamp) -> u16 {
    let ch_diff = |xs: &[u16; 256], ys: &[u16; 256]| -> u16 {
        xs.iter()
            .zip(ys.iter())
            .map(|(&x, &y)| x.abs_diff(y))
            .max()
            .unwrap_or(0)
    };
    ch_diff(&a.red, &b.red)
        .max(ch_diff(&a.green, &b.green))
        .max(ch_diff(&a.blue, &b.blue))
}

#[cfg(test)]
mod tests {
    use lumos_core::color::{build_gamma_ramp, kelvin_to_rgb};

    use super::*;

    #[test]
    fn gamma_drift_detector_catches_neutral_reset_and_allows_minor_dac_rounding() {
        let warm = build_gamma_ramp(kelvin_to_rgb(3400.0), 1.0, false).ramp;
        assert!(!has_gamma_drifted(&warm, &warm));

        // 8-bit DAC quantization rounding (e.g. +/- 128 in 16-bit space) must NOT trigger spurious re-apply
        let mut rounded = warm.clone();
        rounded.blue[255] = rounded.blue[255].saturating_sub(128);
        assert!(!has_gamma_drifted(&rounded, &warm));

        // Reset back to neutral MUST trigger drift even for mild shifts (6450K)
        let mild = build_gamma_ramp(kelvin_to_rgb(6450.0), 1.0, false).ramp;
        let neutral = GammaRamp::neutral();
        assert!(has_gamma_drifted(&neutral, &mild));
        assert!(has_gamma_drifted(&neutral, &warm));

        // Neutral corrupted to warm MUST trigger drift
        assert!(has_gamma_drifted(&warm, &neutral));
    }
}
