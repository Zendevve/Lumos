//! Deterministic override priority state machine, smooth LUT interpolator,
//! and EEPROM-safe DDC/CI write guard.

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::als::{AlSFact, map_lux_to_percent, resolve_als_fact};
use crate::color::{MAX_KELVIN, MIN_KELVIN, NEUTRAL_KELVIN, kelvin_to_rgb};
use crate::color_backend::RgbGainPercent;
use crate::config::{
    AppRuleAction, BackendOverride, DdcciConfig, LumosConfig, MonitorConfig,
    clamp_brightness_offset, clamp_kelvin_offset,
};
use crate::ipc::PauseMode;
use crate::schedule::{
    ScheduleEvalContext, ScheduleEvaluation, SolarPhase, evaluate_schedule_with_context,
    smooth_cosine,
};

const CONVERGENCE_EPSILON: f32 = 0.001;

/// Desired color/brightness state for a single display at a point in time.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TargetDisplayState {
    pub kelvin: f64,
    pub rgb_multiplier: [f32; 3],
    pub sw_brightness: f32,
    pub hw_brightness: Option<u8>,
    /// Hardware RGB Gain percent per channel resolved for this Monitor.
    pub rgb_gain: RgbGainPercent,
}

impl TargetDisplayState {
    pub fn neutral() -> Self {
        Self {
            kelvin: NEUTRAL_KELVIN,
            rgb_multiplier: [1.0, 1.0, 1.0],
            sw_brightness: 1.0,
            hw_brightness: None,
            rgb_gain: RgbGainPercent::NEUTRAL,
        }
    }

    pub fn from_kelvin(kelvin: f64, sw_brightness: f32, hw_brightness: Option<u8>) -> Self {
        let clamped_k = if kelvin.is_finite() {
            kelvin.clamp(MIN_KELVIN, MAX_KELVIN)
        } else {
            NEUTRAL_KELVIN
        };
        let sw = if sw_brightness.is_finite() {
            sw_brightness.clamp(0.1, 1.0)
        } else {
            1.0
        };
        Self {
            kelvin: clamped_k,
            rgb_multiplier: kelvin_to_rgb(clamped_k),
            sw_brightness: sw,
            hw_brightness: hw_brightness.map(|b| b.min(100)),
            rgb_gain: RgbGainPercent::NEUTRAL,
        }
    }

    pub fn approx_eq(&self, other: &Self, epsilon: f32) -> bool {
        (self.rgb_multiplier[0] - other.rgb_multiplier[0]).abs() <= epsilon
            && (self.rgb_multiplier[1] - other.rgb_multiplier[1]).abs() <= epsilon
            && (self.rgb_multiplier[2] - other.rgb_multiplier[2]).abs() <= epsilon
            && (self.sw_brightness - other.sw_brightness).abs() <= epsilon
            && self.hw_brightness == other.hw_brightness
            && self.rgb_gain == other.rgb_gain
    }
}

/// Active priority tier governing display output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverrideSource {
    SystemExit,
    ManualPause,
    /// Per-monitor Pause (#75): below global `ManualPause`, above
    /// AppRule/Fullscreen tiers.
    MonitorPause,
    /// Remote-session hold (#77): an active Remote Desktop session holds
    /// neutral like a Pause, below ManualPause and above the App Rule /
    /// Fullscreen tiers. Gated by `general.disable_in_rdp`.
    RemoteSessionPause,
    AppRule {
        process_name: String,
        profile_name: Option<String>,
    },
    FullscreenPause {
        process_name: String,
    },
    ManualProfile {
        name: String,
    },
    /// Timed manual-profile tier (#58): same tier as `ManualProfile`, expires
    /// back to whatever source would otherwise win.
    TimedProfile {
        name: String,
    },
    ManualInteractive,
    MonitorIndependent,
    MonitorDisabled,
    /// Automatic targets (schedule/profile/App Rule/startup) are skipped for
    /// this Monitor (`skip_auto_apply`); explicit manual sets still resolve
    /// through the ManualInteractive/MonitorIndependent tiers (#49).
    SkipAutoApply,
    /// Exclude hold (#76): target is the frozen runtime snapshot taken when
    /// exclusion first resolved (or last updated by an explicit per-monitor
    /// manual set). Just below `SystemExit`: immune to schedule/Master/
    /// App Rules/profiles/timed activation and even global Pause.
    Excluded,
    /// Idle-dim tier (#77): below every explicit manual tier, above
    /// Scheduled. Software-brightness only (`hw_brightness` is always
    /// `None` on its target), so entering/leaving it never writes hardware.
    IdleDim,
    /// Ambient-light tier (#85, FR-18): below IdleDim, above Scheduled —
    /// and below the `SkipAutoApply`/`Excluded` leave-alone sinks, which
    /// never reach it. Drives Hardware Brightness from the smoothed lux
    /// reading (scheduled Kelvin; warmth coupling reads the ALS-final
    /// hardware target); Block-DDC folds it onto the software path and
    /// software-only panels substitute it as Software Brightness.
    AmbientLight,
    Scheduled,
}

impl OverrideSource {
    pub fn label(&self) -> String {
        match self {
            Self::SystemExit => "system_exit".to_string(),
            Self::ManualPause => "manual_pause".to_string(),
            Self::MonitorPause => "monitor_pause".to_string(),
            Self::RemoteSessionPause => "remote_session_pause".to_string(),
            Self::AppRule {
                process_name,
                profile_name: Some(p),
            } => format!("app_rule:{process_name}->{p}"),
            Self::AppRule {
                process_name,
                profile_name: None,
            } => format!("app_pause:{process_name}"),
            Self::FullscreenPause { process_name } => format!("fullscreen_pause:{process_name}"),
            Self::ManualProfile { name } => format!("profile:{name}"),
            Self::TimedProfile { name } => format!("timed_profile:{name}"),
            Self::ManualInteractive => "manual_override".to_string(),
            Self::MonitorIndependent => "monitor_independent".to_string(),
            Self::MonitorDisabled => "disabled".to_string(),
            Self::SkipAutoApply => "skip_auto_apply".to_string(),
            Self::Excluded => "excluded".to_string(),
            Self::IdleDim => "idle_dim".to_string(),
            Self::AmbientLight => "ambient_light".to_string(),
            Self::Scheduled => "scheduled".to_string(),
        }
    }
}

/// Dim-on-disable dip duration (#74): how long the software-brightness
/// target stays dipped after a Pause entry before releasing to the Pause
/// neutral target.
pub const DIM_ON_PAUSE_DURATION_MS: i64 = 1500;
/// Dim-on-disable dip level (#74): the software-brightness target during
/// the dip window.
pub const DIM_ON_PAUSE_SW_BRIGHTNESS: f32 = 0.30;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PauseState {
    pub mode: PauseMode,
    pub expires_at: Option<DateTime<Utc>>,
    /// Injected-time instant this Pause was entered (#74 dim-on-pause).
    pub entered_at: DateTime<Utc>,
}

/// Builds a [`PauseState`] for `mode` at the injected `now` (`None` mode
/// clears, mirroring the global Pause setter).
fn pause_state_for(
    mode: PauseMode,
    now: DateTime<Utc>,
    schedule_eval: &ScheduleEvaluation,
) -> Option<PauseState> {
    match mode {
        PauseMode::None => None,
        PauseMode::Indefinite => Some(PauseState {
            mode,
            expires_at: None,
            entered_at: now,
        }),
        PauseMode::Minutes(mins) => Some(PauseState {
            mode,
            expires_at: Some(now + Duration::minutes(i64::from(mins))),
            entered_at: now,
        }),
        PauseMode::UntilSunrise => Some(PauseState {
            mode,
            expires_at: schedule_eval.next_sunrise,
            entered_at: now,
        }),
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ManualOverride {
    pub kelvin: Option<u32>,
    pub sw_brightness: Option<f32>,
    pub hw_brightness: Option<u8>,
    /// If set, this interactive override auto-clears once `now >= clear_at`.
    pub clear_at_next_transition: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ForegroundContext {
    pub process_name: Option<String>,
    pub is_fullscreen: bool,
}

/// Injected presence facts for the idle-dim / Remote-Desktop tiers (#77),
/// written by the daemon coordinator before each resolve (the
/// [`StateMachine::foreground`] precedent). `idle_duration` is `None` when
/// the last-input query failed or idle dimming is disabled — unknown idle
/// time never dims. `media_playing` is a blocker seam: production v1
/// passes `false` (fullscreen-only detection; see `lumos-win32`
/// `presence`), so future media detection plugs in without tier changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PresenceFacts {
    pub idle_duration: Option<Duration>,
    pub media_playing: bool,
    pub remote_session: bool,
}

/// Runtime-only timed profile activation (#58): a Preset Profile applied at
/// the manual-profile tier until `expires_at` (injected-now expiry, mirroring
/// [`PauseState`]). Never persisted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimedProfileState {
    pub name: String,
    pub expires_at: DateTime<Utc>,
}

/// Inclusive bounds for timed profile activation minutes (#58), enforced at
/// the core setter and re-validated by IPC/CLI callers.
pub const TIMED_PROFILE_MIN_MINUTES: u32 = 1;
pub const TIMED_PROFILE_MAX_MINUTES: u32 = 1440;

#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedMonitorState {
    pub source: OverrideSource,
    pub target: TargetDisplayState,
    pub transition_ms: u64,
}

/// ALS readout for the `display` mode / Dashboard card (#85): the latest
/// raw and smoothed lux plus the per-Monitor mapped brightness percent
/// for every Monitor with `als_enabled` and a fresh sensor fact. Carries
/// no target and no hardware component — `display` mode writes nothing.
#[derive(Debug, Clone, PartialEq)]
pub struct AlsPreview {
    /// Newest accepted raw lux reading.
    pub raw_lux: f64,
    /// Exponentially smoothed lux estimate.
    pub smoothed_lux: f64,
    /// `monitor_id -> mapped brightness percent (0..=100)` for each
    /// `als_enabled` Monitor while the fact is fresh.
    pub mapped_percents: BTreeMap<String, f64>,
}

/// Central deterministic override state machine (priority, highest
/// first): MonitorDisabled > SystemExit > Excluded (with the
/// MonitorIndependent exception tick: an explicit per-monitor manual set
/// re-resolves through the per-monitor target computation and updates
/// the frozen snapshot) > ManualPause > MonitorPause >
/// RemoteSessionPause > AppRule/Fullscreen > MonitorIndependent >
/// TimedProfile > ManualProfile > ManualInteractive > SkipAutoApply
/// sink > IdleDim > AmbientLight > Scheduled.
///
/// The SkipAutoApply sink sits below every manual tier: monitors with
/// `skip_auto_apply` still resolve Pause tiers, AppRule/Fullscreen is
/// skipped for them, and explicit per-monitor/master manual sets still
/// apply — but when no manual tier wins, the sink returns a placeholder
/// neutral target whose source tells the coordinator to leave the
/// monitor entirely alone (no automatic schedule/profile target, and
/// IdleDim/AmbientLight/Scheduled below it never run). Excluded sits
/// above the sink for the same leave-alone semantics, with its snapshot
/// frozen before any of these tiers can move it. AmbientLight (#85)
/// sits between IdleDim and Scheduled: it participates only when the
/// global `[als].mode` is `auto`, the Monitor opts in, and the injected
/// sensor fact is fresh — otherwise resolution falls through to
/// Scheduled unchanged.
#[derive(Debug, Clone)]
pub struct StateMachine {
    pub exiting: bool,
    pub pause: Option<PauseState>,
    pub active_profile: Option<String>,
    pub timed_profile: Option<TimedProfileState>,
    pub master_override: Option<ManualOverride>,
    pub monitor_overrides: BTreeMap<String, ManualOverride>,
    /// Frozen exclude-hold snapshots (#76), keyed by Monitor ID. Runtime
    /// only: captured from the first resolved target after exclusion
    /// enables (boot re-snapshot falls out of this), updated only by an
    /// explicit per-monitor manual set, and dropped when exclusion is
    /// off so re-enabling re-captures. Never persisted.
    pub excluded_snapshots: BTreeMap<String, TargetDisplayState>,
    /// Per-monitor Pause entries (#75), keyed by Monitor ID and expiring
    /// independently of the global `pause`.
    pub monitor_pauses: BTreeMap<String, PauseState>,
    pub foreground: ForegroundContext,
    /// Injected presence facts (#77), refreshed by the coordinator on its
    /// reconcile cadence before resolving.
    pub presence: PresenceFacts,
    /// Latest ambient-light sensor fact (#85), published by the daemon's
    /// ALS producer on its reconcile cadence. `None` = no sensor / no
    /// reading yet; stale facts expire at resolve time via
    /// `als.stale_secs`.
    als_fact: Option<AlSFact>,
    /// Previous distinct-timestamp schedule evaluation, threaded into the
    /// next evaluation for DST-offset smoothing (#56).
    pub schedule_eval_context: Option<ScheduleEvalContext>,
    /// Entry instant of the current foreground Pause episode (App Rule
    /// Pause or fullscreen pause) for dim-on-pause (#74). Stamped only on
    /// an observed transition INTO a foreground pause source (previous
    /// source tracked in `foreground_pause_prev`): the very first
    /// observation after construction (startup) never stamps, so a daemon
    /// that boots with a fullscreen/pause foreground does not dip. Cleared
    /// when a resolution observes a non-pause foreground.
    foreground_pause_since: Option<(OverrideSource, DateTime<Utc>)>,
    /// Foreground pause source observed at the previous resolution, for
    /// transition detection (#74). Meaningful only once
    /// `foreground_pause_observed` is set.
    foreground_pause_prev: Option<OverrideSource>,
    /// Whether any resolution has recorded a baseline foreground pause
    /// observation yet (#74). The first observation establishes the
    /// baseline without stamping a dip window.
    foreground_pause_observed: bool,
    /// Last computed schedule evaluation keyed by (timestamp, offset,
    /// schedule config). `resolve_monitor` runs once per monitor per tick
    /// at the same timestamp; without this cache the first monitor would
    /// consume the previous context and later monitors at the same tick
    /// would see a stable offset and return the raw (stepped) target.
    last_schedule_tick: Option<(
        DateTime<Utc>,
        i32,
        crate::config::ScheduleConfig,
        ScheduleEvaluation,
    )>,
}

impl Default for StateMachine {
    fn default() -> Self {
        Self::new()
    }
}

impl StateMachine {
    pub fn new() -> Self {
        Self {
            exiting: false,
            pause: None,
            active_profile: None,
            timed_profile: None,
            master_override: None,
            monitor_overrides: BTreeMap::new(),
            excluded_snapshots: BTreeMap::new(),
            monitor_pauses: BTreeMap::new(),
            foreground: ForegroundContext::default(),
            presence: PresenceFacts::default(),
            als_fact: None,
            foreground_pause_since: None,
            foreground_pause_prev: None,
            foreground_pause_observed: false,
            schedule_eval_context: None,
            last_schedule_tick: None,
        }
    }

    pub fn request_exit(&mut self) {
        self.exiting = true;
    }

    pub fn set_pause(
        &mut self,
        mode: PauseMode,
        now: DateTime<Utc>,
        schedule_eval: &ScheduleEvaluation,
    ) {
        self.pause = pause_state_for(mode, now, schedule_eval);
    }

    /// Sets (or, with [`PauseMode::None`], clears) one Monitor's Pause
    /// (#75), mirroring [`Self::set_pause`] expiry math with the injected
    /// `now`. Other monitors' entries are untouched.
    pub fn set_monitor_pause(
        &mut self,
        monitor_id: &str,
        mode: PauseMode,
        now: DateTime<Utc>,
        schedule_eval: &ScheduleEvaluation,
    ) {
        match pause_state_for(mode, now, schedule_eval) {
            Some(state) => {
                self.monitor_pauses.insert(monitor_id.to_string(), state);
            }
            None => {
                self.monitor_pauses.remove(monitor_id);
            }
        }
    }

    /// Stored per-monitor Pause entry, if any (even when a higher tier
    /// masks its resolved source).
    #[must_use]
    pub fn monitor_pause(&self, monitor_id: &str) -> Option<&PauseState> {
        self.monitor_pauses.get(monitor_id)
    }

    /// Seconds until this Monitor's Pause expires at `now`: `None` when
    /// the Monitor is not paused or its Pause is indefinite.
    #[must_use]
    pub fn monitor_pause_remaining_secs(
        &self,
        monitor_id: &str,
        now: DateTime<Utc>,
    ) -> Option<u64> {
        self.monitor_pauses.get(monitor_id).and_then(|p| {
            p.expires_at
                .map(|exp| u64::try_from((exp - now).num_seconds().max(0)).unwrap_or(0))
        })
    }

    /// The foreground Pause source (App Rule Pause or fullscreen pause)
    /// the current foreground would resolve to, mirroring Tier 3 —
    /// including its Profile-rule fall-through to the fullscreen check.
    fn foreground_pause_source(&self, config: &LumosConfig) -> Option<OverrideSource> {
        let proc_raw = self.foreground.process_name.as_ref()?;
        let proc_exe = extract_exe_name(proc_raw);
        if let Some(rule) = config
            .app_rules
            .iter()
            .find(|r| extract_exe_name(&r.process_name).eq_ignore_ascii_case(proc_exe))
            && rule.action == AppRuleAction::Pause
        {
            return Some(OverrideSource::AppRule {
                process_name: proc_exe.to_string(),
                profile_name: None,
            });
        }
        let ignore_list = &config.automation.fullscreen_ignore_list;
        if self.foreground.is_fullscreen
            && config.automation.pause_on_fullscreen
            && !ignore_list
                .iter()
                .any(|ign| extract_exe_name(ign).eq_ignore_ascii_case(proc_exe))
        {
            return Some(OverrideSource::FullscreenPause {
                process_name: proc_exe.to_string(),
            });
        }
        None
    }

    /// Entry instant recorded for `source`'s current foreground Pause
    /// episode, if one is being tracked.
    fn foreground_pause_entered_at(&self, source: &OverrideSource) -> Option<DateTime<Utc>> {
        self.foreground_pause_since
            .as_ref()
            .filter(|(tracked, _)| tracked == source)
            .map(|(_, entered_at)| *entered_at)
    }

    /// Next dim-on-pause release instant (#74) strictly after `now`, or
    /// `None` when dim-on-pause is off or no dip window is currently open.
    /// The coordinator sleeps until this instant and re-resolves so the
    /// dipped target releases to the Pause neutral through the transition
    /// engine instead of waiting for the next schedule tick.
    #[must_use]
    pub fn dim_on_pause_release_at(
        &self,
        config: &LumosConfig,
        now: DateTime<Utc>,
    ) -> Option<DateTime<Utc>> {
        if !config.general.dim_on_pause {
            return None;
        }
        let mut best: Option<DateTime<Utc>> = None;
        let mut consider = |entered_at: DateTime<Utc>| {
            let release = entered_at + Duration::milliseconds(DIM_ON_PAUSE_DURATION_MS);
            if release > now && best.is_none_or(|current| release < current) {
                best = Some(release);
            }
        };
        if let Some(pause) = &self.pause {
            consider(pause.entered_at);
        }
        for pause in self.monitor_pauses.values() {
            consider(pause.entered_at);
        }
        if let Some((_, entered_at)) = &self.foreground_pause_since {
            consider(*entered_at);
        }
        best
    }

    pub fn apply_profile(&mut self, profile_name: impl Into<String>) {
        self.active_profile = Some(profile_name.into());
        self.master_override = None;
        // Manual activation cancels any timed profile (#58). Living here (not
        // in the RPC helper) covers tray/hotkey paths that call this directly.
        self.timed_profile = None;
    }

    /// Starts a timed profile activation (#58) at the manual-profile tier.
    /// Unknown profiles and out-of-range minutes are a no-op returning
    /// `false` (existing state untouched). On success the manual profile and
    /// master override are cleared, mirroring `apply_profile`/`set_override`.
    pub fn set_timed_profile(
        &mut self,
        config: &LumosConfig,
        profile_name: impl Into<String>,
        minutes: u32,
        now: DateTime<Utc>,
    ) -> bool {
        let name = profile_name.into();
        if !(TIMED_PROFILE_MIN_MINUTES..=TIMED_PROFILE_MAX_MINUTES).contains(&minutes)
            || config.resolve_profile(&name).is_none()
        {
            return false;
        }
        self.timed_profile = Some(TimedProfileState {
            name,
            expires_at: now + Duration::minutes(i64::from(minutes)),
        });
        self.active_profile = None;
        self.master_override = None;
        true
    }

    pub fn set_override(
        &mut self,
        monitor_id: Option<&str>,
        kelvin: Option<u32>,
        sw_brightness: Option<f32>,
        hw_brightness: Option<u8>,
        next_transition_at: Option<DateTime<Utc>>,
    ) {
        match monitor_id {
            Some(id) => {
                // Any manual override cancels a timed profile (spec:
                // manual overrides cancel), per-monitor included. Pause
                // still dominates without cancelling (see
                // `timed_profile_yields_to_app_rule_and_pause_then_resumes`).
                self.timed_profile = None;
                let prev = self.monitor_overrides.get(id);
                let entry = ManualOverride {
                    kelvin: kelvin.or_else(|| prev.and_then(|p| p.kelvin)),
                    sw_brightness: sw_brightness.or_else(|| prev.and_then(|p| p.sw_brightness)),
                    hw_brightness: hw_brightness.or_else(|| prev.and_then(|p| p.hw_brightness)),
                    clear_at_next_transition: next_transition_at,
                };
                self.monitor_overrides.insert(id.to_string(), entry);
            }
            None => {
                self.active_profile = None;
                // Master manual override cancels any timed profile (#58).
                self.timed_profile = None;
                let prev = self.master_override.as_ref();
                self.master_override = Some(ManualOverride {
                    kelvin: kelvin.or_else(|| prev.and_then(|p| p.kelvin)),
                    sw_brightness: sw_brightness.or_else(|| prev.and_then(|p| p.sw_brightness)),
                    hw_brightness: hw_brightness.or_else(|| prev.and_then(|p| p.hw_brightness)),
                    clear_at_next_transition: next_transition_at,
                });
            }
        }
    }

    pub fn return_to_auto(&mut self) {
        self.pause = None;
        self.active_profile = None;
        self.timed_profile = None;
        self.master_override = None;
        self.monitor_overrides.clear();
        self.monitor_pauses.clear();
    }

    /// Publishes one raw lux reading into the ALS fact at injected `now`
    /// (#85): the first accepted sample seeds the smoothed value, later
    /// samples apply the configured EMA. Non-finite or non-positive
    /// readings are absent facts — the previous fact is kept unchanged.
    pub fn set_als_reading(&mut self, lux: f64, now: DateTime<Utc>, smoothing_secs: u32) {
        self.als_fact = crate::als::apply_sample(self.als_fact, lux, now, smoothing_secs);
    }

    /// Drops the ALS fact (sensor removed / producer stopped), so
    /// resolution falls through to Scheduled on the next tick.
    pub fn clear_als_fact(&mut self) {
        self.als_fact = None;
    }

    /// The latest ALS sensor fact (#86), read-only: status surfaces and
    /// the diagnostics report read the already-published fact without
    /// mutating state or subscribing to anything.
    #[must_use]
    pub fn als_fact(&self) -> Option<crate::als::AlSFact> {
        self.als_fact
    }

    /// Clears manual temperature/brightness overrides (master and
    /// per-monitor) and cancels any timed profile (spec: manual overrides
    /// cancel), preserving Pause, active Preset Profile, and foreground
    /// (App Rules) context. Unlike [`Self::return_to_auto`], nothing else resets.
    pub fn reset_offset(&mut self) {
        self.master_override = None;
        self.monitor_overrides.clear();
        self.timed_profile = None;
    }

    /// Returns `true` when any manual temperature/brightness override is stored.
    #[must_use]
    pub fn has_manual_offset(&self) -> bool {
        self.master_override.is_some() || !self.monitor_overrides.is_empty()
    }

    /// Expires any time-bounded pauses or boundary-scoped manual overrides.
    pub fn expire_timers(&mut self, now: DateTime<Utc>) {
        if let Some(pause) = &self.pause
            && let Some(exp) = pause.expires_at
            && now >= exp
        {
            self.pause = None;
        }

        if let Some(timed) = &self.timed_profile
            && now >= timed.expires_at
        {
            self.timed_profile = None;
        }

        if let Some(ov) = &self.master_override
            && let Some(clear_at) = ov.clear_at_next_transition
            && now >= clear_at
        {
            self.master_override = None;
        }

        self.monitor_overrides.retain(|_, ov| {
            ov.clear_at_next_transition
                .is_none_or(|clear_at| now < clear_at)
        });

        self.monitor_pauses
            .retain(|_, pause| pause.expires_at.is_none_or(|exp| now < exp));
    }

    /// Resolves the master/global state plus per-monitor state for `monitor_id`.
    pub fn resolve_monitor(
        &mut self,
        monitor_id: &str,
        config: &LumosConfig,
        now: DateTime<Utc>,
        utc_offset_seconds: i32,
    ) -> (ScheduleEvaluation, ResolvedMonitorState) {
        let (schedule_eval, mut resolved) =
            self.resolve_monitor_inner(monitor_id, config, now, utc_offset_seconds);

        // Block-DDC (#49): hardware brightness folds into the software path
        // (multiplicatively, matching the sw floor in `from_kelvin`) and RGB
        // gain never targets a panel write.
        let block_ddcci = config.monitor_block_ddcci(monitor_id);
        if block_ddcci {
            if let Some(hw) = resolved.target.hw_brightness.take() {
                let folded = resolved.target.sw_brightness * (f32::from(hw) / 100.0);
                resolved.target.sw_brightness = folded.clamp(0.1, 1.0);
            }
            resolved.target.rgb_gain = RgbGainPercent::NEUTRAL;
        }

        // Exclude hold (#76): the snapshot is the first resolved target
        // (post Block-DDC fold) after exclusion enables — at runtime or
        // at boot when the persisted flag is already set. When exclusion
        // is off the snapshot drops, so re-enabling re-captures from the
        // then-current target. Placeholder-neutral tiers (SystemExit /
        // MonitorDisabled / SkipAutoApply sink) never capture, and an
        // explicit per-monitor manual resolution keeps its
        // MonitorIndependent source for this tick so the coordinator
        // writes it through the guarded interactive path (the snapshot
        // itself was already updated in the Excluded tier, or is
        // captured here when no snapshot existed yet).
        let excluded = config.monitors.get(monitor_id).is_some_and(|m| m.excluded);
        if !excluded {
            self.excluded_snapshots.remove(monitor_id);
        } else {
            match resolved.source {
                OverrideSource::SystemExit
                | OverrideSource::MonitorDisabled
                | OverrideSource::SkipAutoApply
                | OverrideSource::Excluded => {}
                OverrideSource::MonitorIndependent
                    if self.monitor_overrides.contains_key(monitor_id) =>
                {
                    self.excluded_snapshots
                        .insert(monitor_id.to_string(), resolved.target);
                }
                _ if !self.excluded_snapshots.contains_key(monitor_id) => {
                    self.excluded_snapshots
                        .insert(monitor_id.to_string(), resolved.target);
                    resolved.source = OverrideSource::Excluded;
                    resolved.transition_ms = 0;
                }
                _ => {}
            }
        }

        (schedule_eval, resolved)
    }

    /// Ambient-light preview for `display` mode and status surfaces (#85):
    /// `Some` whenever the global mode is not `off` and the injected
    /// sensor fact is fresh at `now`; `None` otherwise (off mode, no
    /// sensor, or a stale fact). Pure read — never mutates state and
    /// never carries a hardware target.
    #[must_use]
    pub fn als_preview(&self, config: &LumosConfig, now: DateTime<Utc>) -> Option<AlsPreview> {
        if config.als.mode == crate::config::AlsMode::Off {
            return None;
        }
        let fact = self.als_fact?;
        crate::als::fresh_smoothed_lux(Some(fact), now, config.als.stale_secs)?;
        let mut mapped_percents = BTreeMap::new();
        for (id, mon) in &config.monitors {
            if mon.als_enabled
                && let Some(percent) = map_lux_to_percent(fact.smoothed_lux, mon)
            {
                mapped_percents.insert(id.clone(), percent);
            }
        }
        Some(AlsPreview {
            raw_lux: fact.raw_lux,
            smoothed_lux: fact.smoothed_lux,
            mapped_percents,
        })
    }

    fn resolve_monitor_inner(
        &mut self,
        monitor_id: &str,
        config: &LumosConfig,
        now: DateTime<Utc>,
        utc_offset_seconds: i32,
    ) -> (ScheduleEvaluation, ResolvedMonitorState) {
        self.expire_timers(now);
        let clamped_offset = utc_offset_seconds.clamp(-86_400, 86_400);
        let schedule_eval = match &self.last_schedule_tick {
            Some((at, offset, schedule, cached))
                if *at == now && *offset == clamped_offset && *schedule == config.schedule =>
            {
                cached.clone()
            }
            _ => {
                let evaluated = evaluate_schedule_with_context(
                    &config.schedule,
                    now,
                    clamped_offset,
                    self.schedule_eval_context.as_ref(),
                );
                // `successor` retains an in-flight DST blend across ticks
                // (anchored at the pre-change factor/time/duration) until
                // its duration elapses, instead of stepping to raw on the
                // first stable-offset tick after a change.
                self.schedule_eval_context = Some(ScheduleEvalContext::successor(
                    self.schedule_eval_context.as_ref(),
                    now,
                    clamped_offset,
                    &config.schedule,
                    &evaluated,
                ));
                self.last_schedule_tick = Some((
                    now,
                    clamped_offset,
                    config.schedule.clone(),
                    evaluated.clone(),
                ));
                evaluated
            }
        };
        let mon_cfg = config.monitors.get(monitor_id);
        let skip_auto_apply = mon_cfg.is_some_and(|m| m.skip_auto_apply);

        // Track the current foreground Pause episode for dim-on-pause
        // (#74): stamp ONLY on an observed transition into a foreground
        // pause source (previous-source tracking). The first observation
        // after construction — the startup baseline — never stamps, so a
        // daemon booting into a fullscreen/pause foreground does not dip;
        // leaving and re-entering stamps normally. Repeated per-monitor
        // resolutions at the same tick are idempotent (same source).
        // Global/per-monitor Pause entries stamp via `set_pause` instead
        // and are unaffected.
        let current_foreground_pause = self.foreground_pause_source(config);
        if !self.foreground_pause_observed {
            self.foreground_pause_observed = true;
            self.foreground_pause_prev = current_foreground_pause;
            self.foreground_pause_since = None;
        } else {
            match &current_foreground_pause {
                Some(source) if self.foreground_pause_prev.as_ref() != Some(source) => {
                    self.foreground_pause_since = Some((source.clone(), now));
                }
                Some(_) => {}
                None => self.foreground_pause_since = None,
            }
            self.foreground_pause_prev = current_foreground_pause;
        }

        if let Some(cfg) = mon_cfg
            && cfg.backend_override == BackendOverride::Disabled
        {
            return (
                schedule_eval,
                ResolvedMonitorState {
                    source: OverrideSource::MonitorDisabled,
                    target: neutral_target_with_gain(config, monitor_id, mon_cfg),
                    transition_ms: 0,
                },
            );
        }

        // Tier 1: System Exit
        if self.exiting {
            return (
                schedule_eval,
                ResolvedMonitorState {
                    source: OverrideSource::SystemExit,
                    target: neutral_target_with_gain(config, monitor_id, mon_cfg),
                    transition_ms: 0,
                },
            );
        }

        // Tier 1b: Exclude hold (#76), just below SystemExit. With a
        // snapshot in place the frozen target wins over every automatic
        // tier AND global Pause; the sole exception is an explicit
        // per-monitor manual set, which ALWAYS re-resolves through the
        // MonitorIndependent target computation and updates the frozen
        // snapshot — even when `sync_with_master` plus a coexisting
        // master override/profile would mask the per-monitor set in the
        // normal Tier 4a chain (an explicit set on an excluded monitor
        // is addressed to that monitor alone). It reports
        // MonitorIndependent for that tick so the coordinator applies it
        // via the guarded interactive path. The exception also fires
        // with no snapshot yet (a manual set before the first capture):
        // the computed target becomes the first snapshot. With neither
        // snapshot nor manual set, resolution falls through the normal
        // chain and the `resolve_monitor` wrapper captures the outcome.
        if mon_cfg.is_some_and(|m| m.excluded)
            && (self.monitor_overrides.contains_key(monitor_id)
                || self.excluded_snapshots.contains_key(monitor_id))
        {
            let manual_applies = self.monitor_overrides.contains_key(monitor_id);
            if manual_applies {
                let mon_ov = self
                    .monitor_overrides
                    .get(monitor_id)
                    .expect("contains_key checked above")
                    .clone();
                let baseline_hw = if config.schedule.schedule_hardware_brightness {
                    Some(schedule_eval.brightness.round().clamp(0.0, 100.0) as u8)
                } else {
                    None
                };
                let target = monitor_independent_target(
                    config,
                    monitor_id,
                    mon_cfg,
                    &mon_ov,
                    &schedule_eval,
                    baseline_hw,
                );
                self.excluded_snapshots
                    .insert(monitor_id.to_string(), target);
                return (
                    schedule_eval,
                    ResolvedMonitorState {
                        source: OverrideSource::MonitorIndependent,
                        target,
                        transition_ms: 250,
                    },
                );
            }
            let snapshot = self
                .excluded_snapshots
                .get(monitor_id)
                .copied()
                .expect("no manual set: snapshot presence checked above");
            return (
                schedule_eval,
                ResolvedMonitorState {
                    source: OverrideSource::Excluded,
                    target: snapshot,
                    transition_ms: 0,
                },
            );
        }

        // Tier 2: Manual Pause
        if let Some(pause) = &self.pause {
            let entered_at = pause.entered_at;
            return (
                schedule_eval,
                ResolvedMonitorState {
                    source: OverrideSource::ManualPause,
                    target: pause_target_with_dip(
                        config,
                        monitor_id,
                        mon_cfg,
                        Some(entered_at),
                        now,
                    ),
                    transition_ms: config.automation.transition_on_pause_ms,
                },
            );
        }

        // Tier 2b: Per-monitor Pause (#75) — below global ManualPause,
        // above AppRule/Fullscreen and every Sync-with-Master tier. The
        // dim-on-pause dip (#74) applies via the entry's `entered_at`,
        // mirroring the global Pause tier.
        if let Some(entered_at) = self
            .monitor_pauses
            .get(monitor_id)
            .map(|pause| pause.entered_at)
        {
            return (
                schedule_eval,
                ResolvedMonitorState {
                    source: OverrideSource::MonitorPause,
                    target: pause_target_with_dip(
                        config,
                        monitor_id,
                        mon_cfg,
                        Some(entered_at),
                        now,
                    ),
                    transition_ms: config.automation.transition_on_pause_ms,
                },
            );
        }

        // Tier 2c: Remote-session hold (#77): polled by the coordinator on
        // its reconcile cadence (the WTS session-change plumbing conflates
        // remote-connect with unlock, so it is not reused here). Mirrors
        // the ManualPause neutral target/transition exactly.
        if config.general.disable_in_rdp && self.presence.remote_session {
            return (
                schedule_eval,
                ResolvedMonitorState {
                    source: OverrideSource::RemoteSessionPause,
                    target: neutral_target_with_gain(config, monitor_id, mon_cfg),
                    transition_ms: config.automation.transition_on_pause_ms,
                },
            );
        }

        // Tier 3: Foreground App Rules & Fullscreen Detection
        // (automatic targets: skipped entirely when `skip_auto_apply`, #49)
        if !skip_auto_apply && let Some(proc_raw) = &self.foreground.process_name {
            let proc_exe = extract_exe_name(proc_raw);
            let rules = &config.app_rules;
            if let Some(rule) = rules
                .iter()
                .find(|r| extract_exe_name(&r.process_name).eq_ignore_ascii_case(proc_exe))
            {
                match rule.action {
                    AppRuleAction::Pause => {
                        let source = OverrideSource::AppRule {
                            process_name: proc_exe.to_string(),
                            profile_name: None,
                        };
                        let entered_at = self.foreground_pause_entered_at(&source);
                        return (
                            schedule_eval,
                            ResolvedMonitorState {
                                source,
                                target: pause_target_with_dip(
                                    config, monitor_id, mon_cfg, entered_at, now,
                                ),
                                transition_ms: config.automation.transition_on_pause_ms,
                            },
                        );
                    }
                    AppRuleAction::Profile => {
                        if let Some(profile_name) = &rule.profile_name
                            && let Some((target, has_tint, profile_gain)) =
                                resolve_profile_target(config, profile_name)
                        {
                            return (
                                schedule_eval,
                                ResolvedMonitorState {
                                    source: OverrideSource::AppRule {
                                        process_name: proc_exe.to_string(),
                                        profile_name: Some(profile_name.clone()),
                                    },
                                    target: with_rgb_gain(
                                        apply_monitor_tint(
                                            apply_profile_calibration_offsets(
                                                target, has_tint, mon_cfg,
                                            ),
                                            mon_cfg,
                                        ),
                                        effective_rgb_gain(
                                            config,
                                            monitor_id,
                                            mon_cfg,
                                            profile_gain,
                                        ),
                                    ),
                                    transition_ms: config.automation.transition_on_pause_ms,
                                },
                            );
                        }
                    }
                }
            }

            let ignore_list = &config.automation.fullscreen_ignore_list;
            if self.foreground.is_fullscreen
                && config.automation.pause_on_fullscreen
                && !ignore_list
                    .iter()
                    .any(|ign| extract_exe_name(ign).eq_ignore_ascii_case(proc_exe))
            {
                let source = OverrideSource::FullscreenPause {
                    process_name: proc_exe.to_string(),
                };
                let entered_at = self.foreground_pause_entered_at(&source);
                return (
                    schedule_eval,
                    ResolvedMonitorState {
                        source,
                        target: pause_target_with_dip(config, monitor_id, mon_cfg, entered_at, now),
                        transition_ms: config.automation.transition_on_pause_ms,
                    },
                );
            }
        }

        // Baseline schedule target (used as fallback fields for partial overrides)
        let baseline_hw = if config.schedule.schedule_hardware_brightness {
            Some(schedule_eval.brightness.round().clamp(0.0, 100.0) as u8)
        } else {
            None
        };

        // Tier 4a: Per-monitor independent override when `sync_with_master == false`
        // or no master profile/interactive override is active.
        let sync_with_master = mon_cfg.is_none_or(|m| m.sync_with_master);
        if let Some(mon_ov) = self.monitor_overrides.get(monitor_id)
            && (!sync_with_master
                || (self.master_override.is_none()
                    && self.active_profile.is_none()
                    && self.timed_profile.is_none()))
        {
            let target = monitor_independent_target(
                config,
                monitor_id,
                mon_cfg,
                mon_ov,
                &schedule_eval,
                baseline_hw,
            );
            return (
                schedule_eval,
                ResolvedMonitorState {
                    source: OverrideSource::MonitorIndependent,
                    target,
                    transition_ms: 250,
                },
            );
        }

        // Tier 4b': Timed profile (#58) at the manual-profile tier, below
        // Pause/AppRule above. Unknown (deleted) names fall through.
        if !skip_auto_apply
            && let Some(timed) = &self.timed_profile
            && let Some((target, has_tint, profile_gain)) =
                resolve_profile_target(config, &timed.name)
        {
            return (
                schedule_eval,
                ResolvedMonitorState {
                    source: OverrideSource::TimedProfile {
                        name: timed.name.clone(),
                    },
                    target: with_rgb_gain(
                        apply_monitor_tint(
                            apply_profile_calibration_offsets(target, has_tint, mon_cfg),
                            mon_cfg,
                        ),
                        effective_rgb_gain(config, monitor_id, mon_cfg, profile_gain),
                    ),
                    transition_ms: 400,
                },
            );
        }

        // Tier 4b: Master manual profile (automatic for `skip_auto_apply`
        // monitors: preset-profile activation must not target them, #49)
        if !skip_auto_apply
            && let Some(profile_name) = &self.active_profile
            && let Some((target, has_tint, profile_gain)) =
                resolve_profile_target(config, profile_name)
        {
            return (
                schedule_eval,
                ResolvedMonitorState {
                    source: OverrideSource::ManualProfile {
                        name: profile_name.clone(),
                    },
                    target: with_rgb_gain(
                        apply_monitor_tint(
                            apply_profile_calibration_offsets(target, has_tint, mon_cfg),
                            mon_cfg,
                        ),
                        effective_rgb_gain(config, monitor_id, mon_cfg, profile_gain),
                    ),
                    transition_ms: 400,
                },
            );
        }

        // Tier 4c: Master interactive override (skipped when `sync_with_master == false`)
        if let Some(master_ov) = &self.master_override
            && sync_with_master
        {
            let base_sw = master_ov.sw_brightness.unwrap_or(1.0);
            let base_hw = master_ov.hw_brightness.or(baseline_hw);
            // Final hw after the brightness Calibration Offset (mirrors
            // `apply_calibration_offsets`): warmth coupling (#74) reads it
            // when the Kelvin itself is schedule-derived.
            let final_hw = base_hw.map(|b| {
                apply_brightness_offset(
                    b,
                    mon_cfg.map_or(0, |m| clamp_brightness_offset(m.brightness_offset)),
                )
            });
            let base_k = master_ov.kelvin.map_or_else(
                || effective_schedule_kelvin(config, &schedule_eval, final_hw),
                f64::from,
            );
            let target = apply_monitor_offsets(base_k, base_sw, base_hw, mon_cfg);
            return (
                schedule_eval,
                ResolvedMonitorState {
                    source: OverrideSource::ManualInteractive,
                    target,
                    transition_ms: 150,
                },
            );
        }

        // No manual tier won: with `skip_auto_apply` the scheduled baseline
        // (including the startup target) must not touch this Monitor (#49).
        // The coordinator treats this source as leave-alone (no apply).
        if skip_auto_apply {
            return (
                schedule_eval,
                ResolvedMonitorState {
                    source: OverrideSource::SkipAutoApply,
                    target: neutral_target_with_gain(config, monitor_id, mon_cfg),
                    transition_ms: 0,
                },
            );
        }

        // Scheduled Kelvin for this monitor: warmth coupling (#74)
        // re-derives it from the hardware target; the master evaluation
        // is untouched. IdleDim/AmbientLight below share it so entering
        // or leaving either tier changes only brightness, never colour.
        let scheduled_kelvin = effective_schedule_kelvin(config, &schedule_eval, baseline_hw);

        // Idle-dim tier (#77): below every explicit manual tier above,
        // above Scheduled. Software-only by construction — the scheduled
        // target with the idle software percent substituted and NO
        // hardware target, so entering/leaving it issues zero hardware
        // writes. Blocked by a fullscreen foreground window (existing
        // watcher state, independent of the fullscreen-pause setting) and
        // by playing media (injected fact; production v1 is
        // fullscreen-only, see `PresenceFacts`). Placed after the
        // `skip_auto_apply` sink so skipped Monitors never idle-dim.
        if config.automation.idle_dim_enabled
            && !self.foreground.is_fullscreen
            && !self.presence.media_playing
            && self.presence.idle_duration.is_some_and(|idle| {
                idle >= Duration::minutes(i64::from(config.automation.idle_dim_timeout_minutes))
            })
        {
            let idle_sw =
                f32::from(config.automation.idle_dim_software_percent.clamp(10, 100)) / 100.0;
            // The idle software percent is ABSOLUTE (#77): exactly the
            // configured value, never shifted by the monitor's brightness
            // Calibration Offset. Offsets (kelvin/tint/gain) apply to the
            // scheduled kelvin first via `apply_monitor_offsets`, then
            // the software percent is substituted verbatim.
            let mut target = apply_monitor_offsets(scheduled_kelvin, 1.0, None, mon_cfg);
            target.sw_brightness = idle_sw;
            return (
                schedule_eval,
                ResolvedMonitorState {
                    source: OverrideSource::IdleDim,
                    target,
                    transition_ms: 0,
                },
            );
        }

        // Ambient-light tier (#85): below IdleDim, above Scheduled, and
        // unreachable for SkipAutoApply/Excluded monitors (their sinks
        // returned above). Participates only in `auto` mode with the
        // Monitor opted in and a fresh sensor fact; the ALS-mapped percent
        // replaces the scheduled Hardware Brightness target (composed
        // through Calibration Offsets -> range/curve -> backend
        // normalization exactly like the scheduled percent). Warmth
        // coupling reads the ALS-final hardware target. When hardware
        // brightness is unmanaged (`schedule_hardware_brightness ==
        // false`) the percent substitutes as Software Brightness with the
        // 10% floor — the same software-only route the coordinator
        // applies for panels with no hardware path (#86). Block-DDC
        // folds it onto the software path in the `resolve_monitor`
        // wrapper like every other tier. Lux moves brightness only —
        // never colour.
        if let Some(als_fact) = resolve_als_fact(self.als_fact, &config.als, mon_cfg, now)
            && let Some(als_percent) =
                mon_cfg.and_then(|m| map_lux_to_percent(als_fact.smoothed_lux, m))
        {
            let als_hw_target = if config.schedule.schedule_hardware_brightness {
                Some(als_percent.round().clamp(0.0, 100.0) as u8)
            } else {
                None
            };
            // Warmth coupling reads the ALS-final hardware target (before
            // Calibration Offsets, mirroring the scheduled path).
            let als_kelvin = effective_schedule_kelvin(config, &schedule_eval, als_hw_target);
            let mut target = apply_monitor_offsets(als_kelvin, 1.0, als_hw_target, mon_cfg);
            if als_hw_target.is_none() {
                let brightness_offset =
                    mon_cfg.map_or(0, |m| clamp_brightness_offset(m.brightness_offset));
                target.sw_brightness =
                    offset_software_brightness((als_percent / 100.0) as f32, brightness_offset);
            }
            return (
                schedule_eval,
                ResolvedMonitorState {
                    source: OverrideSource::AmbientLight,
                    target,
                    transition_ms: 0,
                },
            );
        }

        // Tier 5: Scheduled baseline + per-monitor calibration offsets
        let target = apply_monitor_offsets(scheduled_kelvin, 1.0, baseline_hw, mon_cfg);
        (
            schedule_eval,
            ResolvedMonitorState {
                source: OverrideSource::Scheduled,
                target,
                transition_ms: 0,
            },
        )
    }
}

/// Resolves a Preset Profile to its target state plus whether `tint_rgb` replaced the
/// Kelvin-derived color (needed so Calibration Offsets only re-derive Kelvin color for
/// tint-less profiles).
fn resolve_profile_target(
    config: &LumosConfig,
    name: &str,
) -> Option<(TargetDisplayState, bool, Option<RgbGainPercent>)> {
    let prof = config.resolve_profile(name)?;
    let sw = (f32::from(prof.software_brightness) / 100.0).clamp(0.1, 1.0);
    let mut state =
        TargetDisplayState::from_kelvin(f64::from(prof.kelvin), sw, prof.hardware_brightness);
    let has_tint = prof.tint_rgb.is_some();
    if let Some(rgb) = prof.tint_rgb {
        state.rgb_multiplier = [
            sanitize_channel(rgb[0]),
            sanitize_channel(rgb[1]),
            sanitize_channel(rgb[2]),
        ];
    }
    Some((state, has_tint, prof.hardware_rgb_gain))
}

/// Shifts Software Brightness by a Calibration Offset in percentage points
/// (`sw' = clamp(sw + offset/100, 0.10, 1.0)`).
fn offset_software_brightness(base_sw_brightness: f32, brightness_offset: i32) -> f32 {
    let base = if base_sw_brightness.is_finite() {
        base_sw_brightness
    } else {
        1.0
    };
    (base + clamp_brightness_offset(brightness_offset) as f32 / 100.0).clamp(0.10, 1.0)
}

/// Applies per-monitor Calibration Offsets to an already-resolved target, without the
/// multiplicative Monitor Custom Tint (callers apply [`apply_monitor_tint`] afterwards).
///
/// `include_kelvin_offset` is `false` for Preset Profiles with `tint_rgb`: their RGB is the
/// tint verbatim and must not be re-derived from a shifted Kelvin.
fn apply_calibration_offsets(
    mut state: TargetDisplayState,
    mon_cfg: Option<&MonitorConfig>,
    include_kelvin_offset: bool,
) -> TargetDisplayState {
    let Some(cfg) = mon_cfg else {
        return state;
    };
    if include_kelvin_offset {
        state.kelvin = (state.kelvin + f64::from(clamp_kelvin_offset(cfg.kelvin_offset)))
            .clamp(MIN_KELVIN, MAX_KELVIN);
        state.rgb_multiplier = kelvin_to_rgb(state.kelvin);
    }
    state.sw_brightness = offset_software_brightness(state.sw_brightness, cfg.brightness_offset);
    state.hw_brightness = state
        .hw_brightness
        .map(|b| apply_brightness_offset(b, cfg.brightness_offset));
    state
}

/// Applies Calibration Offsets to a resolved Preset Profile target (offsets `0` are a no-op
/// apart from the Kelvin->RGB recomputation for tint-less profiles, which is identity there).
fn apply_profile_calibration_offsets(
    state: TargetDisplayState,
    profile_has_tint_rgb: bool,
    mon_cfg: Option<&MonitorConfig>,
) -> TargetDisplayState {
    apply_calibration_offsets(state, mon_cfg, !profile_has_tint_rgb)
}

fn apply_brightness_offset(base: u8, offset: i32) -> u8 {
    i32::from(base)
        .saturating_add(clamp_brightness_offset(offset))
        .clamp(0, 100) as u8
}

fn sanitize_channel(val: f32) -> f32 {
    if val.is_finite() {
        val.clamp(0.0, 1.0)
    } else {
        1.0
    }
}

/// Tier 4a per-monitor independent target computation, shared with the
/// Exclude-hold manual exception (#76) so a manual set resolves (offsets,
/// tint, gain, hardware fallback) identically in both paths.
fn monitor_independent_target(
    config: &LumosConfig,
    monitor_id: &str,
    mon_cfg: Option<&MonitorConfig>,
    mon_ov: &ManualOverride,
    schedule_eval: &ScheduleEvaluation,
    baseline_hw: Option<u8>,
) -> TargetDisplayState {
    // Hardware target first: warmth coupling (#74) derives the
    // schedule-fallback Kelvin from this monitor's final hw target.
    let hw = match mon_ov.hw_brightness {
        Some(h) => Some(h.min(100)),
        None => baseline_hw.map(|b| {
            let offset = mon_cfg.map_or(0, |m| clamp_brightness_offset(m.brightness_offset));
            apply_brightness_offset(b, offset)
        }),
    };
    let kelvin = match mon_ov.kelvin {
        Some(k) => f64::from(k),
        None => {
            let offset = f64::from(mon_cfg.map_or(0, |m| clamp_kelvin_offset(m.kelvin_offset)));
            (effective_schedule_kelvin(config, schedule_eval, hw) + offset)
                .clamp(MIN_KELVIN, MAX_KELVIN)
        }
    };
    // Explicit per-monitor sw wins (mirroring explicit kelvin above); otherwise the
    // brightness Calibration Offset shifts Software Brightness in percentage points.
    let sw = match mon_ov.sw_brightness {
        Some(v) => v,
        None => offset_software_brightness(1.0, mon_cfg.map_or(0, |m| m.brightness_offset)),
    };
    let base = TargetDisplayState::from_kelvin(kelvin, sw, hw);
    apply_monitor_tint(
        with_rgb_gain(base, effective_rgb_gain(config, monitor_id, mon_cfg, None)),
        mon_cfg,
    )
}

fn apply_monitor_offsets(
    master_kelvin: f64,
    master_sw_brightness: f32,
    master_hw_brightness: Option<u8>,
    mon_cfg: Option<&MonitorConfig>,
) -> TargetDisplayState {
    let Some(cfg) = mon_cfg else {
        return TargetDisplayState::from_kelvin(
            master_kelvin,
            master_sw_brightness,
            master_hw_brightness,
        );
    };

    // Shared with the profile tiers via `apply_calibration_offsets`: brightness_offset
    // shifts BOTH Software Brightness (percentage points, clamped 0.10..=1.0) and
    // Hardware Brightness when present; kelvin_offset shifts Kelvin and recomputes RGB.
    let base =
        TargetDisplayState::from_kelvin(master_kelvin, master_sw_brightness, master_hw_brightness);
    let state = apply_calibration_offsets(base, Some(cfg), true);
    apply_monitor_tint(with_rgb_gain(state, cfg.hardware_rgb_gain), Some(cfg))
}

/// Effective night factor under warmth coupling (#74): the later of the
/// schedule and the backlight-derived factor `1 - hw_target/100`, clamped
/// to `0.0..=1.0` (non-finite schedule factors settle on `0.0`). Without a
/// hardware target the clamped schedule factor is returned unchanged.
#[must_use]
pub fn coupled_night_factor(schedule_night_factor: f64, hw_target: Option<u8>) -> f64 {
    let scheduled = if schedule_night_factor.is_finite() {
        schedule_night_factor.clamp(0.0, 1.0)
    } else {
        0.0
    };
    match hw_target {
        Some(hw) => scheduled.max(1.0 - f64::from(hw.min(100)) / 100.0),
        None => scheduled,
    }
}

/// Day/night Kelvin lerp at the coupled night factor (see
/// [`coupled_night_factor`]), clamped to `MIN_KELVIN..=MAX_KELVIN`.
#[must_use]
pub fn coupled_kelvin(
    day_kelvin: u32,
    night_kelvin: u32,
    schedule_night_factor: f64,
    hw_target: Option<u8>,
) -> f64 {
    let day = f64::from(day_kelvin);
    let night = f64::from(night_kelvin);
    (day + (night - day) * coupled_night_factor(schedule_night_factor, hw_target))
        .clamp(MIN_KELVIN, MAX_KELVIN)
}

/// Schedule-derived Kelvin for one monitor under warmth coupling (#74).
/// Returns the evaluation Kelvin untouched when coupling is off, when no
/// hardware brightness is managed for the monitor, or during Bedtime
/// (whose Kelvin is a separate wake-anchored blend, not the day/night
/// lerp); otherwise re-derives it via [`coupled_kelvin`] without mutating
/// the shared master evaluation.
fn effective_schedule_kelvin(
    config: &LumosConfig,
    evaluation: &ScheduleEvaluation,
    hw_target: Option<u8>,
) -> f64 {
    // Bedtime is carved out deliberately: its Kelvin is an explicit
    // target (`bedtime_kelvin`, a separate wake-anchored blend), not the
    // day/night lerp — re-deriving it through `coupled_kelvin` would
    // clobber that explicit target with a day/night interpolation.
    if !config.schedule.couple_warmth_to_backlight
        || evaluation.phase == SolarPhase::Bedtime
        || hw_target.is_none()
    {
        return evaluation.kelvin;
    }
    coupled_kelvin(
        config.schedule.day_kelvin,
        config.schedule.night_kelvin,
        evaluation.night_factor,
        hw_target,
    )
}

/// Effective Hardware RGB Gain: an explicit Preset Profile gain wins,
/// otherwise the Monitor's saved gain (neutral when unsaved).
fn effective_rgb_gain(
    config: &LumosConfig,
    monitor_id: &str,
    mon_cfg: Option<&MonitorConfig>,
    profile_gain: Option<RgbGainPercent>,
) -> RgbGainPercent {
    // Block-DDC monitors never write panel gains (#49); defence in depth for
    // tiers that compute a gain before the `resolve_monitor` wrapper runs.
    if config.monitor_block_ddcci(monitor_id) {
        return RgbGainPercent::NEUTRAL;
    }
    profile_gain.unwrap_or_else(|| mon_cfg.map_or(RgbGainPercent::NEUTRAL, |m| m.hardware_rgb_gain))
}

fn with_rgb_gain(mut state: TargetDisplayState, gain: RgbGainPercent) -> TargetDisplayState {
    state.rgb_gain = gain;
    state
}

/// Pause-tier target with the dim-on-disable dip (#74): inside the
/// [`DIM_ON_PAUSE_DURATION_MS`] window after `entered_at` (and only when
/// `general.dim_on_pause` is on) the software brightness dips to
/// [`DIM_ON_PAUSE_SW_BRIGHTNESS`]; outside it the plain neutral target is
/// returned. Hardware brightness stays unmanaged and the saved RGB gain
/// is preserved either way.
fn pause_target_with_dip(
    config: &LumosConfig,
    monitor_id: &str,
    mon_cfg: Option<&MonitorConfig>,
    entered_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> TargetDisplayState {
    let mut target = neutral_target_with_gain(config, monitor_id, mon_cfg);
    if config.general.dim_on_pause
        && entered_at.is_some_and(|entered| {
            now >= entered && now < entered + Duration::milliseconds(DIM_ON_PAUSE_DURATION_MS)
        })
    {
        target.sw_brightness = DIM_ON_PAUSE_SW_BRIGHTNESS;
    }
    target
}

/// Neutral software target carrying the Monitor's saved Hardware RGB Gain,
/// so Pause/exit tiers never rewrite panel gains.
fn neutral_target_with_gain(
    config: &LumosConfig,
    monitor_id: &str,
    mon_cfg: Option<&MonitorConfig>,
) -> TargetDisplayState {
    with_rgb_gain(
        TargetDisplayState::neutral(),
        effective_rgb_gain(config, monitor_id, mon_cfg, None),
    )
}

fn apply_monitor_tint(
    mut state: TargetDisplayState,
    mon_cfg: Option<&MonitorConfig>,
) -> TargetDisplayState {
    if let Some(cfg) = mon_cfg
        && cfg.custom_tint.enabled
    {
        state.rgb_multiplier = [
            sanitize_channel(state.rgb_multiplier[0] * sanitize_channel(cfg.custom_tint.r)),
            sanitize_channel(state.rgb_multiplier[1] * sanitize_channel(cfg.custom_tint.g)),
            sanitize_channel(state.rgb_multiplier[2] * sanitize_channel(cfg.custom_tint.b)),
        ];
    }
    state
}

fn extract_exe_name(path_or_name: &str) -> &str {
    path_or_name
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(path_or_name)
        .trim()
}

/// Smooth half-cosine transition engine per display.
/// Animates software color/brightness smoothly and snaps when within `0.001` epsilon.
#[derive(Debug, Clone)]
pub struct DisplayTransitionState {
    current: TargetDisplayState,
    from: TargetDisplayState,
    target: TargetDisplayState,
    elapsed: Duration,
    duration: Duration,
}

impl DisplayTransitionState {
    pub fn new(initial: TargetDisplayState) -> Self {
        Self {
            current: initial,
            from: initial,
            target: initial,
            elapsed: Duration::zero(),
            duration: Duration::zero(),
        }
    }

    pub fn current(&self) -> TargetDisplayState {
        self.current
    }

    pub fn target(&self) -> TargetDisplayState {
        self.target
    }

    pub fn is_animating(&self) -> bool {
        !self.current.approx_eq(&self.target, CONVERGENCE_EPSILON)
    }

    pub fn set_target(&mut self, new_target: TargetDisplayState, duration: Duration) {
        if duration <= Duration::zero() {
            self.current = new_target;
            self.from = new_target;
            self.target = new_target;
            self.elapsed = Duration::zero();
            self.duration = Duration::zero();
            return;
        }
        if new_target.approx_eq(&self.target, 0.0005) {
            return;
        }

        self.from = self.current;
        self.target = new_target;
        self.current.hw_brightness = new_target.hw_brightness;
        self.elapsed = Duration::zero();
        self.duration = duration;
    }

    /// Advances interpolation by `dt` and returns `true` if further animation frames are needed.
    pub fn step(&mut self, dt: Duration) -> bool {
        if !self.is_animating() {
            self.current = self.target;
            return false;
        }

        let dt = if dt < Duration::zero() {
            Duration::zero()
        } else {
            dt
        };

        self.elapsed = (self.elapsed + dt).min(self.duration);
        let total_ns = self.duration.num_nanoseconds().unwrap_or(0);
        if total_ns <= 0 || self.elapsed >= self.duration {
            self.current = self.target;
            return false;
        }

        let elapsed_ns = self.elapsed.num_nanoseconds().unwrap_or(0);
        let u = (elapsed_ns as f64 / total_ns as f64).clamp(0.0, 1.0);
        let eased = smooth_cosine(u);
        let eased_f32 = eased as f32;

        let a = self.from;
        let b = self.target;
        self.current = TargetDisplayState {
            kelvin: a.kelvin + (b.kelvin - a.kelvin) * eased,
            rgb_multiplier: [
                lerp_f32(a.rgb_multiplier[0], b.rgb_multiplier[0], eased_f32),
                lerp_f32(a.rgb_multiplier[1], b.rgb_multiplier[1], eased_f32),
                lerp_f32(a.rgb_multiplier[2], b.rgb_multiplier[2], eased_f32),
            ],
            sw_brightness: lerp_f32(a.sw_brightness, b.sw_brightness, eased_f32),
            hw_brightness: b.hw_brightness,
            // Hardware gains are discrete panel writes, not animated software state.
            rgb_gain: b.rgb_gain,
        };

        if self.current.approx_eq(&self.target, CONVERGENCE_EPSILON) {
            self.current = self.target;
            false
        } else {
            true
        }
    }
}

fn lerp_f32(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

/// AGENTS.md Rule 4 hardware floor: scheduled DDC/CI writes require at least this delta.
pub const EEPROM_MIN_DELTA_PERCENT_FLOOR: u8 = 2;
/// AGENTS.md Rule 4 hardware floor: scheduled DDC/CI writes require at least this cooldown.
pub const EEPROM_MIN_INTERVAL_SECS_FLOOR: u64 = 60;
/// AGENTS.md Rule 4 hardware floor: interactive drags debounce at least this long
/// before a DDC/CI write is queued. Single source for coordinator and UI.
pub const EEPROM_SLIDER_DEBOUNCE_MS_FLOOR: u64 = 250;

/// Effective `(min_delta_percent, min_interval_secs)` floors for a config:
/// `max(configured, Rule 4 floor)` so no config source can weaken them.
fn effective_eeprom_floors(cfg: &DdcciConfig) -> (u8, u64) {
    (
        cfg.eeprom_min_delta_percent
            .max(EEPROM_MIN_DELTA_PERCENT_FLOOR),
        cfg.eeprom_min_interval_secs
            .max(EEPROM_MIN_INTERVAL_SECS_FLOOR),
    )
}

/// Per-monitor EEPROM protection state enforcing minimum brightness delta and cooldown
/// between scheduled DDC/CI hardware writes.
#[derive(Debug, Clone, Default)]
pub struct EepromGuardState {
    last_written_percent: Option<u8>,
    last_written_at: Option<DateTime<Utc>>,
}

impl EepromGuardState {
    pub fn should_write(
        &self,
        target_percent: u8,
        now: DateTime<Utc>,
        is_interactive_commit: bool,
        cfg: &DdcciConfig,
    ) -> bool {
        if !cfg.enabled {
            return false;
        }
        let target = target_percent.min(100);
        if self.last_written_percent == Some(target) {
            return false;
        }
        if is_interactive_commit {
            return true;
        }

        // AGENTS.md Rule 4 floors are enforced here as effective minimums so no config
        // source (including a generic `cli config patch` via `patch.rs`) can weaken them
        // below delta >= 2% / cooldown >= 60s for scheduled writes. `validate()` does not
        // reject below-floor values: `load_or_default` propagates validation errors to
        // daemon startup, so rejecting would brick startup for existing weak configs
        // instead of degrading gracefully to the floors enforced here.
        let (min_delta, min_interval) = effective_eeprom_floors(cfg);

        if let Some(prev) = self.last_written_percent
            && prev.abs_diff(target) < min_delta
        {
            return false;
        }

        if let Some(prev_at) = self.last_written_at {
            let elapsed = if now >= prev_at {
                now - prev_at
            } else {
                prev_at - now
            };
            let elapsed_secs = u64::try_from(elapsed.num_seconds()).unwrap_or(0);
            if elapsed_secs < min_interval {
                return false;
            }
        }

        true
    }

    pub fn record_write(&mut self, percent: u8, now: DateTime<Utc>) {
        self.last_written_percent = Some(percent.min(100));
        self.last_written_at = Some(now);
    }

    pub fn invalidate(&mut self) {
        self.last_written_percent = None;
        self.last_written_at = None;
    }
}

/// Per-monitor Hardware RGB Gain protection state, mirroring
/// [`EepromGuardState`] with its own cooldown clock: one gain write does
/// not consume the brightness cooldown window and vice versa (ADR-0007).
#[derive(Debug, Clone, Default)]
pub struct RgbGainGuardState {
    last_written: Option<RgbGainPercent>,
    last_written_at: Option<DateTime<Utc>>,
}

impl RgbGainGuardState {
    pub fn should_write(
        &self,
        target_percent: RgbGainPercent,
        now: DateTime<Utc>,
        is_interactive_commit: bool,
        cfg: &DdcciConfig,
    ) -> bool {
        if !cfg.enabled {
            return false;
        }
        let clamped = RgbGainPercent::new(target_percent.0);
        if self.last_written == Some(clamped) {
            return false;
        }
        if is_interactive_commit {
            return true;
        }
        let (min_delta, min_interval) = effective_eeprom_floors(cfg);

        if let Some(prev) = self.last_written {
            let max_delta = prev
                .0
                .iter()
                .zip(clamped.0.iter())
                .map(|(p, t)| p.abs_diff(*t))
                .max()
                .unwrap_or(0);
            if max_delta < min_delta {
                return false;
            }
        }

        if let Some(prev_at) = self.last_written_at {
            let elapsed = if now >= prev_at {
                now - prev_at
            } else {
                prev_at - now
            };
            let elapsed_secs = u64::try_from(elapsed.num_seconds()).unwrap_or(0);
            if elapsed_secs < min_interval {
                return false;
            }
        }

        true
    }

    pub fn record_write(&mut self, percent: RgbGainPercent, now: DateTime<Utc>) {
        self.last_written = Some(RgbGainPercent::new(percent.0));
        self.last_written_at = Some(now);
    }

    pub fn invalidate(&mut self) {
        self.last_written = None;
        self.last_written_at = None;
    }
}

/// Per-monitor generic VCP protection state (#67), mirroring
/// [`RgbGainGuardState`] with one shared clock per Monitor: a generic write
/// of any code consumes the cooldown window for every generic code on that
/// Monitor (ADR-0007), while the delta floor only compares same-code values
/// (percents of different codes are not comparable). Interactive commits
/// bypass the scheduled floors exactly like brightness/RGB gain; the
/// interactive slider debounce itself is enforced upstream (UI release
/// commit / coordinator pending deadline) at the Rule 4 floor.
#[derive(Debug, Clone, Default)]
pub struct GenericVcpGuardState {
    last_written: Option<(u8, u8)>,
    last_written_at: Option<DateTime<Utc>>,
}

impl GenericVcpGuardState {
    pub fn should_write(
        &self,
        code: u8,
        target_percent: u8,
        now: DateTime<Utc>,
        is_interactive_commit: bool,
        cfg: &DdcciConfig,
    ) -> bool {
        if !cfg.enabled {
            return false;
        }
        let target = target_percent.min(100);
        if self.last_written == Some((code, target)) {
            return false;
        }
        if is_interactive_commit {
            return true;
        }
        let (min_delta, min_interval) = effective_eeprom_floors(cfg);

        if let Some((prev_code, prev)) = self.last_written
            && prev_code == code
            && prev.abs_diff(target) < min_delta
        {
            return false;
        }

        if let Some(prev_at) = self.last_written_at {
            let elapsed = if now >= prev_at {
                now - prev_at
            } else {
                prev_at - now
            };
            let elapsed_secs = u64::try_from(elapsed.num_seconds()).unwrap_or(0);
            if elapsed_secs < min_interval {
                return false;
            }
        }

        true
    }

    pub fn record_write(&mut self, code: u8, percent: u8, now: DateTime<Utc>) {
        self.last_written = Some((code, percent.min(100)));
        self.last_written_at = Some(now);
    }

    pub fn invalidate(&mut self) {
        self.last_written = None;
        self.last_written_at = None;
    }
}

/// Per-monitor DDC/CI contrast (`0x12`) protection state (#65), mirroring
/// [`RgbGainGuardState`] semantics for a single percent target with its own
/// cooldown clock (ADR-0007): a contrast write does not consume the
/// brightness/RGB-gain windows and vice versa. Scheduled-class writes obey
/// the shared effective EEPROM floors (`max(configured, Rule 4 floor)`);
/// interactive commits bypass the floors (the caller's debounce layer owns
/// drag pacing) but never rewrite an identical value while DDC/CI is enabled.
#[derive(Debug, Clone, Default)]
pub struct ContrastGuardState {
    last_written_percent: Option<u8>,
    last_written_at: Option<DateTime<Utc>>,
}

impl ContrastGuardState {
    pub fn should_write(
        &self,
        target_percent: u8,
        now: DateTime<Utc>,
        is_interactive_commit: bool,
        cfg: &DdcciConfig,
    ) -> bool {
        if !cfg.enabled {
            return false;
        }
        let target = target_percent.min(100);
        if self.last_written_percent == Some(target) {
            return false;
        }
        if is_interactive_commit {
            return true;
        }
        let (min_delta, min_interval) = effective_eeprom_floors(cfg);

        if let Some(prev) = self.last_written_percent
            && prev.abs_diff(target) < min_delta
        {
            return false;
        }

        if let Some(prev_at) = self.last_written_at {
            let elapsed = if now >= prev_at {
                now - prev_at
            } else {
                prev_at - now
            };
            let elapsed_secs = u64::try_from(elapsed.num_seconds()).unwrap_or(0);
            if elapsed_secs < min_interval {
                return false;
            }
        }

        true
    }

    pub fn record_write(&mut self, percent: u8, now: DateTime<Utc>) {
        self.last_written_percent = Some(percent.min(100));
        self.last_written_at = Some(now);
    }

    pub fn invalidate(&mut self) {
        self.last_written_percent = None;
        self.last_written_at = None;
    }
}

/// Per-monitor DDC/CI power-off (`0xE1`) protection state (#69), with its own
/// clock like [`RgbGainGuardState`] (ADR-0007). Power-off is a discrete,
/// momentary signal rather than a percent target, so the delta floor does
/// not apply; the Rule 4 time floors do: interactive repeats respect the
/// slider-debounce floor (double-fire protection) and scheduled-class
/// writes respect the cooldown floor, both at their effective
/// `max(configured, floor)` values so no config source can weaken them.
#[derive(Debug, Clone, Default)]
pub struct DisplayPowerGuardState {
    last_power_off_at: Option<DateTime<Utc>>,
}

impl DisplayPowerGuardState {
    pub fn should_write(
        &self,
        now: DateTime<Utc>,
        is_interactive_commit: bool,
        cfg: &DdcciConfig,
    ) -> bool {
        if !cfg.enabled {
            return false;
        }
        let Some(prev_at) = self.last_power_off_at else {
            return true;
        };
        let elapsed = if now >= prev_at {
            now - prev_at
        } else {
            prev_at - now
        };
        if is_interactive_commit {
            let debounce_ms = cfg.slider_debounce_ms.max(EEPROM_SLIDER_DEBOUNCE_MS_FLOOR);
            return elapsed.num_milliseconds() >= i64::try_from(debounce_ms).unwrap_or(0);
        }
        let (_, min_interval) = effective_eeprom_floors(cfg);
        u64::try_from(elapsed.num_seconds()).unwrap_or(0) >= min_interval
    }

    pub fn record_write(&mut self, now: DateTime<Utc>) {
        self.last_power_off_at = Some(now);
    }

    pub fn invalidate(&mut self) {
        self.last_power_off_at = None;
    }
}

/// Per-monitor discrete-VCP protection state for one quantity (#66:
/// input source `0x60` or colour preset `0x14`), following the
/// [`DisplayPowerGuardState`] precedent: these are discrete codes, not
/// percents, so the delta floor cannot apply — a different code is
/// simply a different target. The Rule 4 time floors do apply, at their
/// effective `max(configured, floor)` values: interactive repeats
/// respect the slider-debounce floor (double-fire protection) and
/// scheduled-class writes respect the cooldown floor. Rewriting the
/// last-written value is always a no-op.
///
/// One state instance per quantity per monitor: input and preset writes
/// each carry their own clock (mirroring per-quantity guards, ADR-0007)
/// so switching input never suppresses a preset write and vice versa,
/// and neither consumes the brightness/RGB-gain windows.
#[derive(Debug, Clone, Default)]
pub struct DiscreteVcpGuardState {
    last_written_value: Option<u8>,
    last_written_at: Option<DateTime<Utc>>,
}

impl DiscreteVcpGuardState {
    pub fn should_write(
        &self,
        target_value: u8,
        now: DateTime<Utc>,
        is_interactive_commit: bool,
        cfg: &DdcciConfig,
    ) -> bool {
        if !cfg.enabled {
            return false;
        }
        if self.last_written_value == Some(target_value) {
            return false;
        }
        let Some(prev_at) = self.last_written_at else {
            return true;
        };
        let elapsed = if now >= prev_at {
            now - prev_at
        } else {
            prev_at - now
        };
        if is_interactive_commit {
            let debounce_ms = cfg.slider_debounce_ms.max(EEPROM_SLIDER_DEBOUNCE_MS_FLOOR);
            return elapsed.num_milliseconds() >= i64::try_from(debounce_ms).unwrap_or(0);
        }
        let (_, min_interval) = effective_eeprom_floors(cfg);
        u64::try_from(elapsed.num_seconds()).unwrap_or(0) >= min_interval
    }

    pub fn record_write(&mut self, value: u8, now: DateTime<Utc>) {
        self.last_written_value = Some(value);
        self.last_written_at = Some(now);
    }

    pub fn invalidate(&mut self) {
        self.last_written_value = None;
        self.last_written_at = None;
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use crate::config::{AppRule, CustomTintConfig, ScheduleConfig, ScheduleMode};

    use super::*;

    fn test_config() -> LumosConfig {
        let mut cfg = LumosConfig {
            schedule: ScheduleConfig {
                mode: ScheduleMode::Manual,
                manual_sunrise: "06:30".to_string(),
                manual_sunset: "18:00".to_string(),
                day_kelvin: 6500,
                night_kelvin: 3200,
                day_brightness: 80,
                night_brightness: 35,
                ..ScheduleConfig::default()
            },
            ..LumosConfig::default()
        };

        cfg.app_rules.push(AppRule {
            process_name: "Photoshop.exe".to_string(),
            action: AppRuleAction::Pause,
            profile_name: None,
        });
        cfg.app_rules.push(AppRule {
            process_name: "Obsidian.exe".to_string(),
            action: AppRuleAction::Profile,
            profile_name: Some("darkroom".to_string()),
        });

        cfg.monitors.insert(
            "MON_2".to_string(),
            MonitorConfig {
                friendly_name: "Secondary".to_string(),
                sync_with_master: true,
                kelvin_offset: -300,
                brightness_offset: 10,
                backend_override: BackendOverride::Auto,
                custom_tint: CustomTintConfig::default(),
                hardware_rgb_gain: RgbGainPercent::NEUTRAL,
                ..MonitorConfig::default()
            },
        );
        cfg
    }

    #[test]
    fn coupled_night_factor_table_bounds_and_unmanaged_identity() {
        // (schedule night factor, hardware target %, expected effective factor)
        let cases: [(f64, Option<u8>, f64); 10] = [
            (0.0, Some(100), 0.0),
            (0.0, Some(0), 1.0),
            (0.0, Some(50), 0.5),
            (0.2, Some(80), 0.2),
            (0.2, Some(30), 0.7),
            (1.0, Some(100), 1.0),
            (0.4, None, 0.4),
            (0.4, Some(150), 0.4),
            (-0.5, Some(50), 0.5),
            (1.5, None, 1.0),
        ];
        for (nf, hw, expected) in cases {
            let got = coupled_night_factor(nf, hw);
            assert!(
                (got - expected).abs() < 1e-9,
                "nf={nf} hw={hw:?}: got {got}, expected {expected}"
            );
        }
        assert_eq!(coupled_night_factor(f64::NAN, None), 0.0);
        assert!((coupled_night_factor(f64::NAN, Some(50)) - 0.5).abs() < 1e-9);
        // Kelvin lerp endpoints for the coupled factor.
        assert!((coupled_kelvin(6500, 3200, 0.0, Some(50)) - 4850.0).abs() < 1e-9);
        assert!((coupled_kelvin(6500, 3200, 0.0, None) - 6500.0).abs() < 1e-9);
        assert!((coupled_kelvin(6500, 3200, 1.0, Some(100)) - 3200.0).abs() < 1e-9);
    }

    #[test]
    fn coupling_warms_schedule_derived_kelvin_and_off_is_identical() {
        let noon = Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0).unwrap();
        let night = Utc.with_ymd_and_hms(2026, 6, 15, 23, 0, 0).unwrap();

        // Off (default): byte-identical scheduled target.
        let cfg_off = test_config();
        let mut sm_off = StateMachine::new();
        let (eval_off, r_off) = sm_off.resolve_monitor("MON_1", &cfg_off, noon, 0);
        assert_eq!(r_off.source, OverrideSource::Scheduled);
        assert_eq!(
            r_off.target,
            TargetDisplayState::from_kelvin(6500.0, 1.0, Some(80))
        );

        // On: noon backlight 80% -> effective night factor 0.2 -> 5840K,
        // while the shared master schedule evaluation stays unchanged.
        let mut cfg_on = test_config();
        cfg_on.schedule.couple_warmth_to_backlight = true;
        let mut sm_on = StateMachine::new();
        let (eval_on, r_on) = sm_on.resolve_monitor("MON_1", &cfg_on, noon, 0);
        assert_eq!(eval_on, eval_off);
        assert!((r_on.target.kelvin - 5840.0).abs() < 1e-6);
        assert_eq!(r_on.target.hw_brightness, Some(80));

        // Full night already saturates the factor: unchanged.
        let (_, r_night) = sm_on.resolve_monitor("MON_1", &cfg_on, night, 0);
        assert!((r_night.target.kelvin - 3200.0).abs() < 1e-6);

        // Hardware brightness not scheduled: no effect.
        let mut cfg_unmanaged = test_config();
        cfg_unmanaged.schedule.couple_warmth_to_backlight = true;
        cfg_unmanaged.schedule.schedule_hardware_brightness = false;
        let mut sm_un = StateMachine::new();
        let (_, r_un) = sm_un.resolve_monitor("MON_1", &cfg_unmanaged, noon, 0);
        assert_eq!(r_un.target.hw_brightness, None);
        assert!((r_un.target.kelvin - 6500.0).abs() < 1e-6);

        // Schedule-derived fallback kelvin in the manual tiers couples from
        // that tier's hardware target; an explicit kelvin always wins.
        let mut sm_fb = StateMachine::new();
        sm_fb.set_override(None, None, None, Some(20), None);
        let (_, r_master) = sm_fb.resolve_monitor("MON_1", &cfg_on, noon, 0);
        assert_eq!(r_master.source, OverrideSource::ManualInteractive);
        assert!((r_master.target.kelvin - 3860.0).abs() < 1e-6);

        let mut sm_explicit = StateMachine::new();
        sm_explicit.set_override(None, Some(5000), None, Some(20), None);
        let (_, r_explicit) = sm_explicit.resolve_monitor("MON_1", &cfg_on, noon, 0);
        assert!((r_explicit.target.kelvin - 5000.0).abs() < 1e-6);

        let mut sm_ind = StateMachine::new();
        sm_ind.set_override(Some("MON_1"), None, None, Some(20), None);
        let (_, r_ind) = sm_ind.resolve_monitor("MON_1", &cfg_on, noon, 0);
        assert_eq!(r_ind.source, OverrideSource::MonitorIndependent);
        assert!((r_ind.target.kelvin - 3860.0).abs() < 1e-6);
    }

    #[test]
    fn coupling_never_overrides_bedtime_kelvin() {
        let mut cfg = test_config();
        cfg.schedule.couple_warmth_to_backlight = true;
        cfg.schedule.wake_time = Some("07:00".to_string());
        cfg.schedule.bedtime_kelvin = Some(2400);
        let hold = Utc.with_ymd_and_hms(2026, 6, 15, 2, 0, 0).unwrap();
        let mut sm = StateMachine::new();
        let (eval, r) = sm.resolve_monitor("MON_1", &cfg, hold, 0);
        assert_eq!(eval.phase, crate::schedule::SolarPhase::Bedtime);
        assert!((r.target.kelvin - 2400.0).abs() < 1e-6);
    }

    #[test]
    fn dim_on_pause_dips_software_only_inside_entry_window() {
        let mut cfg = test_config();
        cfg.general.dim_on_pause = true;
        cfg.monitors
            .get_mut("MON_2")
            .expect("MON_2")
            .hardware_rgb_gain = RgbGainPercent::new([80, 90, 100]);
        let t0 = Utc.with_ymd_and_hms(2026, 6, 15, 23, 0, 0).unwrap();
        let mut sm = StateMachine::new();
        let (eval, _) = sm.resolve_monitor("MON_1", &cfg, t0, 0);
        sm.set_pause(PauseMode::Indefinite, t0, &eval);

        // Entry instant and midpoint: software dips to 30%; kelvin stays
        // neutral, hardware brightness stays unmanaged, gain untouched.
        for at in [
            t0,
            t0 + Duration::milliseconds(750),
            t0 + Duration::milliseconds(1499),
        ] {
            let (_, r) = sm.resolve_monitor("MON_2", &cfg, at, 0);
            assert_eq!(r.source, OverrideSource::ManualPause);
            assert!((r.target.sw_brightness - 0.30).abs() < 1e-6, "at {at}");
            assert!((r.target.kelvin - NEUTRAL_KELVIN).abs() < 1e-6);
            assert_eq!(r.target.hw_brightness, None);
            assert_eq!(r.target.rgb_gain, RgbGainPercent::new([80, 90, 100]));
        }

        // Release boundary and beyond: back to the Pause neutral target.
        for at in [
            t0 + Duration::milliseconds(1500),
            t0 + Duration::milliseconds(1501),
            t0 + Duration::minutes(5),
        ] {
            let (_, r) = sm.resolve_monitor("MON_2", &cfg, at, 0);
            assert_eq!(r.source, OverrideSource::ManualPause);
            assert!((r.target.sw_brightness - 1.0).abs() < 1e-6, "at {at}");
        }
    }

    #[test]
    fn dim_on_pause_off_is_neutral_and_reentry_restamps_the_dip() {
        let t0 = Utc.with_ymd_and_hms(2026, 6, 15, 23, 0, 0).unwrap();
        let mut sm = StateMachine::new();
        let mut cfg = test_config();
        let (eval, _) = sm.resolve_monitor("MON_1", &cfg, t0, 0);
        sm.set_pause(PauseMode::Indefinite, t0, &eval);
        let (_, r_off) = sm.resolve_monitor("MON_1", &cfg, t0, 0);
        assert_eq!(r_off.source, OverrideSource::ManualPause);
        assert!((r_off.target.sw_brightness - 1.0).abs() < 1e-6);

        cfg.general.dim_on_pause = true;
        let t1 = t0 + Duration::seconds(2);
        let (eval1, _) = sm.resolve_monitor("MON_1", &cfg, t1, 0);
        let (_, r_late) = sm.resolve_monitor("MON_1", &cfg, t1, 0);
        assert!(
            (r_late.target.sw_brightness - 1.0).abs() < 1e-6,
            "no dip long after the original entry"
        );
        // A fresh Pause entry re-stamps the dip window.
        sm.set_pause(PauseMode::Minutes(30), t1, &eval1);
        let (_, r_reentry) = sm.resolve_monitor("MON_1", &cfg, t1, 0);
        assert!((r_reentry.target.sw_brightness - 0.30).abs() < 1e-6);
        let (_, r_released) =
            sm.resolve_monitor("MON_1", &cfg, t1 + Duration::milliseconds(1500), 0);
        assert!((r_released.target.sw_brightness - 1.0).abs() < 1e-6);
    }

    #[test]
    fn dim_on_pause_does_not_change_pause_expiry() {
        let mut cfg = test_config();
        cfg.general.dim_on_pause = true;
        let t0 = Utc.with_ymd_and_hms(2026, 6, 15, 23, 0, 0).unwrap();
        let mut sm = StateMachine::new();
        let (eval, _) = sm.resolve_monitor("MON_1", &cfg, t0, 0);
        sm.set_pause(PauseMode::Minutes(1), t0, &eval);

        let (_, r_before) = sm.resolve_monitor("MON_1", &cfg, t0 + Duration::seconds(59), 0);
        assert_eq!(r_before.source, OverrideSource::ManualPause);
        assert!((r_before.target.sw_brightness - 1.0).abs() < 1e-6);

        let (_, r_after) = sm.resolve_monitor("MON_1", &cfg, t0 + Duration::seconds(60), 0);
        assert_eq!(r_after.source, OverrideSource::Scheduled);
    }

    #[test]
    fn dim_on_pause_applies_to_app_rule_and_fullscreen_pause_entries() {
        let mut cfg = test_config();
        cfg.general.dim_on_pause = true;
        let t0 = Utc.with_ymd_and_hms(2026, 6, 15, 23, 0, 0).unwrap();

        // App Rule (Pause) entry observed via foreground resolution.
        let mut sm = StateMachine::new();
        sm.foreground = ForegroundContext {
            process_name: Some("Photoshop.exe".to_string()),
            is_fullscreen: false,
        };
        let (_, r_entry) = sm.resolve_monitor("MON_1", &cfg, t0, 0);
        assert_eq!(
            r_entry.source,
            OverrideSource::AppRule {
                process_name: "Photoshop.exe".to_string(),
                profile_name: None,
            }
        );
        // Foreground already in the pause tier at the FIRST observation
        // (startup): no entry transition was observed, so no dip stamps.
        assert!((r_entry.target.sw_brightness - 1.0).abs() < 1e-6);
        let (_, r_mid) = sm.resolve_monitor("MON_1", &cfg, t0 + Duration::milliseconds(1000), 0);
        assert!((r_mid.target.sw_brightness - 1.0).abs() < 1e-6);
        let (_, r_released) =
            sm.resolve_monitor("MON_1", &cfg, t0 + Duration::milliseconds(1500), 0);
        assert!((r_released.target.sw_brightness - 1.0).abs() < 1e-6);

        // Leaving the pause foreground clears the entry; returning is an
        // observed transition into the tier and re-dips.
        sm.foreground = ForegroundContext::default();
        let t1 = t0 + Duration::seconds(2);
        let (_, r_cleared) = sm.resolve_monitor("MON_1", &cfg, t1, 0);
        assert_eq!(r_cleared.source, OverrideSource::Scheduled);
        sm.foreground = ForegroundContext {
            process_name: Some("Photoshop.exe".to_string()),
            is_fullscreen: false,
        };
        let (_, r_reentry) = sm.resolve_monitor("MON_1", &cfg, t1, 0);
        assert!((r_reentry.target.sw_brightness - 0.30).abs() < 1e-6);
        let (_, r_reentry_released) =
            sm.resolve_monitor("MON_1", &cfg, t1 + Duration::milliseconds(1500), 0);
        assert!((r_reentry_released.target.sw_brightness - 1.0).abs() < 1e-6);

        // Fullscreen pause: startup observation does not dip; a later
        // observed entry does, and releases after the window.
        let mut sm_fs = StateMachine::new();
        sm_fs.foreground = ForegroundContext {
            process_name: Some("game.exe".to_string()),
            is_fullscreen: true,
        };
        let (_, r_fs) = sm_fs.resolve_monitor("MON_1", &cfg, t0, 0);
        assert_eq!(
            r_fs.source,
            OverrideSource::FullscreenPause {
                process_name: "game.exe".to_string(),
            }
        );
        assert!((r_fs.target.sw_brightness - 1.0).abs() < 1e-6);
        sm_fs.foreground = ForegroundContext::default();
        let t2 = t0 + Duration::seconds(2);
        let (_, r_fs_left) = sm_fs.resolve_monitor("MON_1", &cfg, t2, 0);
        assert_eq!(r_fs_left.source, OverrideSource::Scheduled);
        sm_fs.foreground = ForegroundContext {
            process_name: Some("game.exe".to_string()),
            is_fullscreen: true,
        };
        let (_, r_fs_entry) = sm_fs.resolve_monitor("MON_1", &cfg, t2, 0);
        assert!((r_fs_entry.target.sw_brightness - 0.30).abs() < 1e-6);
        let (_, r_fs_released) =
            sm_fs.resolve_monitor("MON_1", &cfg, t2 + Duration::milliseconds(1500), 0);
        assert!((r_fs_released.target.sw_brightness - 1.0).abs() < 1e-6);
    }

    #[test]
    fn dim_on_pause_release_at_tracks_the_entry_window() {
        let mut cfg = test_config();
        cfg.general.dim_on_pause = true;
        let t0 = Utc.with_ymd_and_hms(2026, 6, 15, 23, 0, 0).unwrap();
        let mut sm = StateMachine::new();
        assert_eq!(sm.dim_on_pause_release_at(&cfg, t0), None);

        let (eval, _) = sm.resolve_monitor("MON_1", &cfg, t0, 0);
        sm.set_pause(PauseMode::Indefinite, t0, &eval);
        let release = t0 + Duration::milliseconds(1500);
        assert_eq!(sm.dim_on_pause_release_at(&cfg, t0), Some(release));
        assert_eq!(
            sm.dim_on_pause_release_at(&cfg, t0 + Duration::milliseconds(1499)),
            Some(release)
        );
        assert_eq!(
            sm.dim_on_pause_release_at(&cfg, release),
            None,
            "window closed at the release instant"
        );

        cfg.general.dim_on_pause = false;
        assert_eq!(sm.dim_on_pause_release_at(&cfg, t0), None);
    }

    #[test]
    fn dst_offset_change_is_smoothed_once_and_shared_by_all_monitors_at_the_tick() {
        let mut cfg = test_config();
        cfg.schedule.transition_minutes = 60;
        let mut sm = StateMachine::new();

        let prev = Utc.with_ymd_and_hms(2026, 6, 15, 5, 50, 0).unwrap();
        let (prev_eval, _) = sm.resolve_monitor("MON_1", &cfg, prev, 0);
        assert!((prev_eval.kelvin - 3200.0).abs() < 1e-6);

        // +1h offset 10 minutes later: raw schedule would step to full day
        // (6500K). The threaded previous-evaluation context rate-limits
        // the night-factor change to (pi/2) * 600/3600.
        let now = prev + Duration::minutes(10);
        let (eval_a, resolved_a) = sm.resolve_monitor("MON_1", &cfg, now, 3600);
        let (eval_b, _) = sm.resolve_monitor("MON_2", &cfg, now, 3600);
        assert_eq!(eval_a, eval_b);
        let expected_nf = 1.0 - (std::f64::consts::PI / 2.0) * (600.0 / 3600.0);
        assert!((eval_a.night_factor - expected_nf).abs() < 1e-6);
        assert!((eval_a.kelvin - (6500.0 - 3300.0 * expected_nf)).abs() < 1e-3);
        assert!((resolved_a.target.kelvin - eval_a.kelvin).abs() < 1e-6);
    }

    #[test]
    fn skip_auto_apply_blocks_automatic_tiers_but_allows_explicit_manual_sets() {
        let mut cfg = test_config();
        cfg.monitors
            .get_mut("MON_2")
            .expect("MON_2 in test_config")
            .skip_auto_apply = true;
        let night = Utc.with_ymd_and_hms(2026, 6, 15, 23, 0, 0).unwrap();
        let mut sm = StateMachine::new();

        // Scheduled baseline is automatic -> skipped.
        let (_, r_sched) = sm.resolve_monitor("MON_2", &cfg, night, 0);
        assert_eq!(r_sched.source, OverrideSource::SkipAutoApply);

        // Manual Preset Profile is automatic for this monitor -> skipped.
        sm.apply_profile("darkroom");
        let (_, r_prof) = sm.resolve_monitor("MON_2", &cfg, night, 0);
        assert_eq!(r_prof.source, OverrideSource::SkipAutoApply);

        // App Rule profile is automatic -> skipped.
        sm.foreground = ForegroundContext {
            process_name: Some(r"C:\Apps\Obsidian.exe".to_string()),
            is_fullscreen: false,
        };
        let (_, r_app) = sm.resolve_monitor("MON_2", &cfg, night, 0);
        assert_eq!(r_app.source, OverrideSource::SkipAutoApply);
        sm.foreground = ForegroundContext::default();

        // Explicit per-monitor manual override still applies.
        sm.return_to_auto();
        sm.set_override(Some("MON_2"), Some(5000), None, None, None);
        let (_, r_indep) = sm.resolve_monitor("MON_2", &cfg, night, 0);
        assert_eq!(r_indep.source, OverrideSource::MonitorIndependent);
        assert!((r_indep.target.kelvin - 5000.0).abs() < 1e-6);

        // Explicit master manual override still applies after clearing per-monitor state.
        sm.return_to_auto();
        sm.set_override(None, Some(4200), None, None, None);
        let (_, r_master) = sm.resolve_monitor("MON_2", &cfg, night, 0);
        assert_eq!(r_master.source, OverrideSource::ManualInteractive);
        assert!((r_master.target.kelvin - 3900.0).abs() < 1e-6);

        // Explicit Pause is a manual command, not an automatic target.
        let (eval, _) = sm.resolve_monitor("MON_1", &cfg, night, 0);
        sm.return_to_auto();
        sm.set_pause(PauseMode::Minutes(30), night, &eval);
        let (_, r_pause) = sm.resolve_monitor("MON_2", &cfg, night, 0);
        assert_eq!(r_pause.source, OverrideSource::ManualPause);
    }

    #[test]
    fn excluded_freezes_first_resolved_target_against_all_automatic_tiers() {
        let mut cfg = test_config();
        cfg.monitors
            .get_mut("MON_2")
            .expect("MON_2 in test_config")
            .excluded = true;
        let night = Utc.with_ymd_and_hms(2026, 6, 15, 23, 0, 0).unwrap();
        let day = Utc.with_ymd_and_hms(2026, 6, 16, 12, 0, 0).unwrap();
        let mut sm = StateMachine::new();

        // First resolution after exclusion enables becomes the snapshot:
        // night schedule (3200K) + MON_2 kelvin offset (-300), hw 35 + 10.
        let (_, first) = sm.resolve_monitor("MON_2", &cfg, night, 0);
        assert_eq!(first.source, OverrideSource::Excluded);
        assert_eq!(OverrideSource::Excluded.label(), "excluded");
        assert!((first.target.kelvin - 2900.0).abs() < 1e-3);
        assert_eq!(first.target.hw_brightness, Some(45));
        let snapshot = first.target;

        // Schedule moving to day must not move the frozen monitor.
        let (_, r_day) = sm.resolve_monitor("MON_2", &cfg, day, 0);
        assert_eq!(r_day.source, OverrideSource::Excluded);
        assert_eq!(r_day.target, snapshot);

        // Master manual override must not move it.
        sm.set_override(None, Some(4200), None, None, None);
        let (_, r_master) = sm.resolve_monitor("MON_2", &cfg, day, 0);
        assert_eq!(r_master.source, OverrideSource::Excluded);
        assert_eq!(r_master.target, snapshot);
        sm.return_to_auto();

        // Manual and timed profiles must not move it.
        sm.apply_profile("darkroom");
        let (_, r_prof) = sm.resolve_monitor("MON_2", &cfg, day, 0);
        assert_eq!(r_prof.source, OverrideSource::Excluded);
        assert_eq!(r_prof.target, snapshot);
        sm.return_to_auto();
        assert!(sm.set_timed_profile(&cfg, "movie", 30, day));
        let (_, r_timed) = sm.resolve_monitor("MON_2", &cfg, day, 0);
        assert_eq!(r_timed.source, OverrideSource::Excluded);
        assert_eq!(r_timed.target, snapshot);
        sm.return_to_auto();

        // App Rules (profile and pause) must not move it.
        sm.foreground = ForegroundContext {
            process_name: Some(r"C:\Apps\Obsidian.exe".to_string()),
            is_fullscreen: false,
        };
        let (_, r_app) = sm.resolve_monitor("MON_2", &cfg, day, 0);
        assert_eq!(r_app.source, OverrideSource::Excluded);
        assert_eq!(r_app.target, snapshot);
        sm.foreground = ForegroundContext {
            process_name: Some("photoshop.exe".to_string()),
            is_fullscreen: false,
        };
        let (_, r_app_pause) = sm.resolve_monitor("MON_2", &cfg, day, 0);
        assert_eq!(r_app_pause.source, OverrideSource::Excluded);
        assert_eq!(r_app_pause.target, snapshot);
        sm.foreground = ForegroundContext::default();

        // Even global Pause must not move it (stronger than skip-auto-apply).
        let (eval, _) = sm.resolve_monitor("MON_1", &cfg, day, 0);
        sm.set_pause(PauseMode::Minutes(30), day, &eval);
        let (_, r_pause) = sm.resolve_monitor("MON_2", &cfg, day, 0);
        assert_eq!(r_pause.source, OverrideSource::Excluded);
        assert_eq!(r_pause.target, snapshot);
        // The non-excluded monitor still pauses.
        let (_, r_other) = sm.resolve_monitor("MON_1", &cfg, day, 0);
        assert_eq!(r_other.source, OverrideSource::ManualPause);
    }

    #[test]
    fn excluded_manual_per_monitor_set_updates_snapshot() {
        let mut cfg = test_config();
        cfg.monitors
            .get_mut("MON_2")
            .expect("MON_2 in test_config")
            .excluded = true;
        let night = Utc.with_ymd_and_hms(2026, 6, 15, 23, 0, 0).unwrap();
        let day = Utc.with_ymd_and_hms(2026, 6, 16, 12, 0, 0).unwrap();
        let mut sm = StateMachine::new();
        let (_, first) = sm.resolve_monitor("MON_2", &cfg, night, 0);
        assert_eq!(first.source, OverrideSource::Excluded);

        // Explicit per-monitor manual set is the one exception: it updates
        // the frozen snapshot.
        sm.set_override(Some("MON_2"), Some(5000), Some(0.8), Some(60), None);
        let (_, r_manual) = sm.resolve_monitor("MON_2", &cfg, night, 0);
        assert_eq!(r_manual.source, OverrideSource::MonitorIndependent);
        assert!((r_manual.target.kelvin - 5000.0).abs() < 1e-6);
        assert!((r_manual.target.sw_brightness - 0.8).abs() < 1e-6);
        assert_eq!(r_manual.target.hw_brightness, Some(60));

        // Global Pause still must not move it while the manual override is
        // in place, and clearing the override keeps the manual snapshot.
        let (eval, _) = sm.resolve_monitor("MON_2", &cfg, night, 0);
        sm.set_pause(PauseMode::Minutes(30), night, &eval);
        let (_, r_paused) = sm.resolve_monitor("MON_2", &cfg, night, 0);
        assert!((r_paused.target.kelvin - 5000.0).abs() < 1e-6);

        sm.return_to_auto();
        let (_, r_cleared) = sm.resolve_monitor("MON_2", &cfg, day, 0);
        assert_eq!(r_cleared.source, OverrideSource::Excluded);
        assert!((r_cleared.target.kelvin - 5000.0).abs() < 1e-6);
        assert!((r_cleared.target.sw_brightness - 0.8).abs() < 1e-6);
        assert_eq!(r_cleared.target.hw_brightness, Some(60));
    }

    #[test]
    fn excluded_manual_set_updates_snapshot_even_with_sync_master_and_profile() {
        let mut cfg = test_config();
        cfg.monitors
            .get_mut("MON_2")
            .expect("MON_2 in test_config")
            .excluded = true;
        // MON_2 syncs with master in `test_config`: the legacy Tier 4a gate
        // would let a coexisting master override/profile mask the
        // per-monitor set. While excluded, an explicit per-monitor manual
        // set must ALWAYS update the frozen snapshot.
        let night = Utc.with_ymd_and_hms(2026, 6, 15, 23, 0, 0).unwrap();
        let mut sm = StateMachine::new();
        let (_, first) = sm.resolve_monitor("MON_2", &cfg, night, 0);
        assert_eq!(first.source, OverrideSource::Excluded);
        assert!((first.target.kelvin - 2900.0).abs() < 1e-3);

        // Master override alone must not move the frozen snapshot...
        sm.set_override(None, Some(4200), None, None, None);
        let (_, r_master_only) = sm.resolve_monitor("MON_2", &cfg, night, 0);
        assert_eq!(r_master_only.source, OverrideSource::Excluded);
        assert!((r_master_only.target.kelvin - 2900.0).abs() < 1e-3);

        // ...but an explicit per-monitor set updates it even though
        // sync-with-master + master override coexist.
        sm.set_override(Some("MON_2"), Some(5000), Some(0.8), Some(60), None);
        let (_, r_manual) = sm.resolve_monitor("MON_2", &cfg, night, 0);
        assert_eq!(r_manual.source, OverrideSource::MonitorIndependent);
        assert!((r_manual.target.kelvin - 5000.0).abs() < 1e-6);
        assert!((r_manual.target.sw_brightness - 0.8).abs() < 1e-6);
        assert_eq!(r_manual.target.hw_brightness, Some(60));

        // A coexisting active profile likewise never blocks the exception.
        sm.apply_profile("darkroom");
        sm.set_override(Some("MON_2"), Some(5100), None, None, None);
        let (_, r_prof_manual) = sm.resolve_monitor("MON_2", &cfg, night, 0);
        assert_eq!(r_prof_manual.source, OverrideSource::MonitorIndependent);
        assert!((r_prof_manual.target.kelvin - 5100.0).abs() < 1e-6);

        // Clearing manual state keeps the last manual snapshot frozen.
        sm.return_to_auto();
        let (_, r_cleared) = sm.resolve_monitor("MON_2", &cfg, night, 0);
        assert_eq!(r_cleared.source, OverrideSource::Excluded);
        assert!((r_cleared.target.kelvin - 5100.0).abs() < 1e-6);
        assert!((r_cleared.target.sw_brightness - 0.8).abs() < 1e-6);
        assert_eq!(r_cleared.target.hw_brightness, Some(60));
    }

    #[test]
    fn excluded_snapshot_is_recaptured_on_restart_and_on_reenable() {
        let mut cfg = test_config();
        cfg.monitors
            .get_mut("MON_2")
            .expect("MON_2 in test_config")
            .excluded = true;
        let night = Utc.with_ymd_and_hms(2026, 6, 15, 23, 0, 0).unwrap();
        let day = Utc.with_ymd_and_hms(2026, 6, 16, 12, 0, 0).unwrap();

        // Restart with the flag set from boot: first resolved target (day
        // schedule here) becomes the snapshot.
        let mut sm = StateMachine::new();
        let (_, r_boot) = sm.resolve_monitor("MON_2", &cfg, day, 0);
        assert_eq!(r_boot.source, OverrideSource::Excluded);
        assert!((r_boot.target.kelvin - 6200.0).abs() < 1e-3);
        let (_, r_night) = sm.resolve_monitor("MON_2", &cfg, night, 0);
        assert_eq!(r_night.source, OverrideSource::Excluded);
        assert!((r_night.target.kelvin - 6200.0).abs() < 1e-3);

        // Toggling exclusion off drops the snapshot and resumes normal
        // resolution; re-enabling re-snapshots from the then-current target.
        cfg.monitors
            .get_mut("MON_2")
            .expect("MON_2 in test_config")
            .excluded = false;
        let (_, r_off) = sm.resolve_monitor("MON_2", &cfg, night, 0);
        assert_eq!(r_off.source, OverrideSource::Scheduled);
        assert!((r_off.target.kelvin - 2900.0).abs() < 1e-3);
        cfg.monitors
            .get_mut("MON_2")
            .expect("MON_2 in test_config")
            .excluded = true;
        let (_, r_on) = sm.resolve_monitor("MON_2", &cfg, night, 0);
        assert_eq!(r_on.source, OverrideSource::Excluded);
        assert!((r_on.target.kelvin - 2900.0).abs() < 1e-3);
    }

    #[test]
    fn idle_dim_tier_gates_on_timeout_blockers_and_explicit_tiers() {
        let mut cfg = test_config();
        cfg.automation.idle_dim_enabled = true;
        // defaults: timeout 5 minutes, software percent 30
        let night = Utc.with_ymd_and_hms(2026, 6, 15, 23, 0, 0).unwrap();
        let mut sm = StateMachine::new();

        // Below the timeout the scheduled tier still wins.
        sm.presence.idle_duration = Some(Duration::minutes(4));
        let (_, r) = sm.resolve_monitor("MON_1", &cfg, night, 0);
        assert_eq!(r.source, OverrideSource::Scheduled);

        // Exactly at the timeout idle dim applies: scheduled kelvin at the
        // configured software percent, and never a hardware-brightness
        // target (software-only application, #77).
        sm.presence.idle_duration = Some(Duration::minutes(5));
        let (_, r) = sm.resolve_monitor("MON_1", &cfg, night, 0);
        assert_eq!(r.source, OverrideSource::IdleDim);
        assert_eq!(r.source.label(), "idle_dim");
        assert!((r.target.kelvin - 3200.0).abs() < 1e-6);
        assert!((r.target.sw_brightness - 0.30).abs() < 1e-6);
        assert_eq!(r.target.hw_brightness, None);

        // Disabled in config: idle never dims.
        cfg.automation.idle_dim_enabled = false;
        let (_, r) = sm.resolve_monitor("MON_1", &cfg, night, 0);
        assert_eq!(r.source, OverrideSource::Scheduled);
        cfg.automation.idle_dim_enabled = true;

        // Unknown idle duration (query failed) never dims.
        sm.presence.idle_duration = None;
        let (_, r) = sm.resolve_monitor("MON_1", &cfg, night, 0);
        assert_eq!(r.source, OverrideSource::Scheduled);
        sm.presence.idle_duration = Some(Duration::minutes(30));

        // Media playback blocks idle dimming.
        sm.presence.media_playing = true;
        let (_, r) = sm.resolve_monitor("MON_1", &cfg, night, 0);
        assert_eq!(r.source, OverrideSource::Scheduled);
        sm.presence.media_playing = false;

        // Fullscreen foreground blocks idle dimming (isolated from the
        // fullscreen-pause tier by disabling that automation here).
        cfg.automation.pause_on_fullscreen = false;
        sm.foreground = ForegroundContext {
            process_name: Some("Game.exe".to_string()),
            is_fullscreen: true,
        };
        let (_, r) = sm.resolve_monitor("MON_1", &cfg, night, 0);
        assert_eq!(r.source, OverrideSource::Scheduled);
        sm.foreground = ForegroundContext::default();
        cfg.automation.pause_on_fullscreen = true;

        // Explicit manual tiers all win over idle dim.
        sm.apply_profile("darkroom");
        let (_, r) = sm.resolve_monitor("MON_1", &cfg, night, 0);
        assert!(matches!(r.source, OverrideSource::ManualProfile { .. }));
        sm.return_to_auto();

        sm.set_override(None, Some(5000), None, None, None);
        let (_, r) = sm.resolve_monitor("MON_1", &cfg, night, 0);
        assert_eq!(r.source, OverrideSource::ManualInteractive);
        sm.return_to_auto();

        sm.foreground = ForegroundContext {
            process_name: Some("photoshop.exe".to_string()),
            is_fullscreen: false,
        };
        let (_, r) = sm.resolve_monitor("MON_1", &cfg, night, 0);
        assert!(matches!(r.source, OverrideSource::AppRule { .. }));
        sm.foreground = ForegroundContext::default();

        let (eval, _) = sm.resolve_monitor("MON_1", &cfg, night, 0);
        sm.set_pause(PauseMode::Minutes(30), night, &eval);
        let (_, r) = sm.resolve_monitor("MON_1", &cfg, night, 0);
        assert_eq!(r.source, OverrideSource::ManualPause);

        // Activity restores via normal resolution (idle below timeout).
        sm.return_to_auto();
        sm.presence.idle_duration = Some(Duration::seconds(5));
        let (_, r) = sm.resolve_monitor("MON_1", &cfg, night, 0);
        assert_eq!(r.source, OverrideSource::Scheduled);
        assert!((r.target.sw_brightness - 1.0).abs() < 1e-6);
    }

    #[test]
    fn idle_dim_software_percent_is_absolute_not_shifted_by_calibration_offset() {
        let mut cfg = test_config();
        cfg.automation.idle_dim_enabled = true;
        cfg.automation.idle_dim_software_percent = 25;
        // MON_2 carries brightness_offset +10 / kelvin_offset -300 in
        // `test_config`. The idle software percent is an absolute target:
        // the brightness offset must not shift it (the kelvin offset
        // still applies to the scheduled kelvin).
        let night = Utc.with_ymd_and_hms(2026, 6, 15, 23, 0, 0).unwrap();
        let mut sm = StateMachine::new();
        sm.presence.idle_duration = Some(Duration::minutes(30));
        let (_, r) = sm.resolve_monitor("MON_2", &cfg, night, 0);
        assert_eq!(r.source, OverrideSource::IdleDim);
        assert!(
            (r.target.sw_brightness - 0.25).abs() < 1e-6,
            "idle sw must equal the configured 25% exactly, got {}",
            r.target.sw_brightness
        );
        assert!((r.target.kelvin - 2900.0).abs() < 1e-3);
        assert_eq!(r.target.hw_brightness, None);
    }

    #[test]
    fn dim_on_pause_foreground_at_startup_never_dips_and_later_entry_does() {
        let mut cfg = test_config();
        cfg.general.dim_on_pause = true;
        let t0 = Utc.with_ymd_and_hms(2026, 6, 15, 23, 0, 0).unwrap();
        let mut sm = StateMachine::new();
        // Startup already sits in a fullscreen foreground pause: the first
        // observation is NOT an entry transition, so no dip ever stamps
        // for this episode.
        sm.foreground = ForegroundContext {
            process_name: Some("game.exe".to_string()),
            is_fullscreen: true,
        };
        let (_, r_first) = sm.resolve_monitor("MON_1", &cfg, t0, 0);
        assert_eq!(
            r_first.source,
            OverrideSource::FullscreenPause {
                process_name: "game.exe".to_string(),
            }
        );
        assert!((r_first.target.sw_brightness - 1.0).abs() < 1e-6);
        let (_, r_still) = sm.resolve_monitor("MON_1", &cfg, t0 + Duration::milliseconds(500), 0);
        assert!((r_still.target.sw_brightness - 1.0).abs() < 1e-6);
        assert_eq!(sm.dim_on_pause_release_at(&cfg, t0), None);

        // Leaving and re-entering IS an observed transition into the tier:
        // the dip stamps on entry and releases after the window.
        sm.foreground = ForegroundContext::default();
        let t1 = t0 + Duration::seconds(1);
        let (_, r_left) = sm.resolve_monitor("MON_1", &cfg, t1, 0);
        assert_eq!(r_left.source, OverrideSource::Scheduled);
        sm.foreground = ForegroundContext {
            process_name: Some("game.exe".to_string()),
            is_fullscreen: true,
        };
        let (_, r_entry) = sm.resolve_monitor("MON_1", &cfg, t1, 0);
        assert_eq!(
            r_entry.source,
            OverrideSource::FullscreenPause {
                process_name: "game.exe".to_string(),
            }
        );
        assert!((r_entry.target.sw_brightness - 0.30).abs() < 1e-6);
        let (_, r_released) =
            sm.resolve_monitor("MON_1", &cfg, t1 + Duration::milliseconds(1500), 0);
        assert!((r_released.target.sw_brightness - 1.0).abs() < 1e-6);
    }

    #[test]
    fn remote_session_pause_tier_sits_below_manual_pause_above_app_rule() {
        let mut cfg = test_config();
        assert!(cfg.general.disable_in_rdp, "default: RDP auto-disable on");
        let night = Utc.with_ymd_and_hms(2026, 6, 15, 23, 0, 0).unwrap();
        let mut sm = StateMachine::new();
        sm.presence.remote_session = true;

        // Active remote session holds neutral, like a Pause-hold.
        let (_, r) = sm.resolve_monitor("MON_1", &cfg, night, 0);
        assert_eq!(r.source, OverrideSource::RemoteSessionPause);
        assert_eq!(r.source.label(), "remote_session_pause");
        assert_eq!(r.target, TargetDisplayState::neutral());
        assert_eq!(r.transition_ms, cfg.automation.transition_on_pause_ms);

        // Opting out of RDP auto-disable restores normal resolution.
        cfg.general.disable_in_rdp = false;
        let (_, r) = sm.resolve_monitor("MON_1", &cfg, night, 0);
        assert_eq!(r.source, OverrideSource::Scheduled);
        cfg.general.disable_in_rdp = true;

        // Remote hold beats App Rules (pause and profile alike).
        sm.foreground = ForegroundContext {
            process_name: Some("photoshop.exe".to_string()),
            is_fullscreen: false,
        };
        let (_, r) = sm.resolve_monitor("MON_1", &cfg, night, 0);
        assert_eq!(r.source, OverrideSource::RemoteSessionPause);
        sm.foreground = ForegroundContext {
            process_name: Some("Obsidian.exe".to_string()),
            is_fullscreen: false,
        };
        let (_, r) = sm.resolve_monitor("MON_1", &cfg, night, 0);
        assert_eq!(r.source, OverrideSource::RemoteSessionPause);
        sm.foreground = ForegroundContext::default();

        // Manual Pause still beats the remote hold.
        let (eval, _) = sm.resolve_monitor("MON_1", &cfg, night, 0);
        sm.set_pause(PauseMode::Minutes(30), night, &eval);
        let (_, r) = sm.resolve_monitor("MON_1", &cfg, night, 0);
        assert_eq!(r.source, OverrideSource::ManualPause);

        // Local-session return releases the hold via normal resolution.
        sm.return_to_auto();
        sm.presence.remote_session = false;
        let (_, r) = sm.resolve_monitor("MON_1", &cfg, night, 0);
        assert_eq!(r.source, OverrideSource::Scheduled);
    }

    #[test]
    fn block_ddcci_folds_hardware_brightness_into_software_and_neutralizes_gain() {
        let mut cfg = test_config();
        let mon = cfg.monitors.get_mut("MON_2").expect("MON_2 in test_config");
        mon.block_ddcci = true;
        mon.hardware_rgb_gain = RgbGainPercent([80, 90, 100]);
        let night = Utc.with_ymd_and_hms(2026, 6, 15, 23, 0, 0).unwrap();
        let mut sm = StateMachine::new();

        // Scheduled: hw 35% + 10pt offset = 45% folded onto sw 1.0 -> 0.45, no hw, neutral gain.
        let (_, r_sched) = sm.resolve_monitor("MON_2", &cfg, night, 0);
        assert_eq!(r_sched.source, OverrideSource::Scheduled);
        assert_eq!(r_sched.target.hw_brightness, None);
        assert!((r_sched.target.sw_brightness - 0.45).abs() < 1e-6);
        assert_eq!(r_sched.target.rgb_gain, RgbGainPercent::NEUTRAL);

        // Profile: hw 15% + 10pt = 25%, sw 0.60 + 10pt = 0.70 -> folded 0.70 * 0.25 = 0.175.
        sm.apply_profile("darkroom");
        let (_, r_prof) = sm.resolve_monitor("MON_2", &cfg, night, 0);
        assert_eq!(r_prof.target.hw_brightness, None);
        assert!((r_prof.target.sw_brightness - 0.175).abs() < 1e-6);
        assert_eq!(r_prof.target.rgb_gain, RgbGainPercent::NEUTRAL);
    }

    #[test]
    fn priority_stack_respects_strict_precedence() {
        let cfg = test_config();
        let night = Utc.with_ymd_and_hms(2026, 6, 15, 23, 0, 0).unwrap();
        let mut sm = StateMachine::new();

        // 5. Scheduled baseline (with monitor calibration offset)
        let (_, r_sched) = sm.resolve_monitor("MON_2", &cfg, night, 0);
        assert_eq!(r_sched.source, OverrideSource::Scheduled);
        assert!((r_sched.target.kelvin - 2900.0).abs() < 1e-3);
        assert_eq!(r_sched.target.hw_brightness, Some(45));

        // 4. Manual profile overrides schedule
        sm.apply_profile("darkroom");
        let (_, r_prof) = sm.resolve_monitor("MON_2", &cfg, night, 0);
        assert_eq!(
            r_prof.source,
            OverrideSource::ManualProfile {
                name: "darkroom".to_string(),
            }
        );
        // Profile tiers now apply Calibration Offsets: darkroom hw 15% + MON_2 +10% -> 25%,
        // sw 60% + 10 points -> 0.70 (kelvin/rgb stay tint_rgb-driven, see tint test below).
        assert_eq!(r_prof.target.hw_brightness, Some(25));
        assert!((r_prof.target.sw_brightness - 0.70).abs() < 1e-6);

        // 3a. App rule profile overrides manual profile
        sm.foreground = ForegroundContext {
            process_name: Some(r"C:\Apps\Obsidian.exe".to_string()),
            is_fullscreen: false,
        };
        let (_, r_app) = sm.resolve_monitor("MON_2", &cfg, night, 0);
        assert!(matches!(r_app.source, OverrideSource::AppRule { .. }));

        // 3b. App rule pause overrides manual profile -> Neutral
        sm.foreground = ForegroundContext {
            process_name: Some("photoshop.exe".to_string()),
            is_fullscreen: false,
        };
        let (_, r_app_pause) = sm.resolve_monitor("MON_2", &cfg, night, 0);
        assert_eq!(r_app_pause.target, TargetDisplayState::neutral());

        // 3c. Fullscreen pause when app not in ignore list
        sm.foreground = ForegroundContext {
            process_name: Some("EldenRing.exe".to_string()),
            is_fullscreen: true,
        };
        let (_, r_fs) = sm.resolve_monitor("MON_2", &cfg, night, 0);
        assert!(matches!(
            r_fs.source,
            OverrideSource::FullscreenPause { .. }
        ));
        assert_eq!(r_fs.target, TargetDisplayState::neutral());

        // Ignored fullscreen shell window does NOT pause
        sm.foreground = ForegroundContext {
            process_name: Some("explorer.exe".to_string()),
            is_fullscreen: true,
        };
        let (_, r_ignored) = sm.resolve_monitor("MON_2", &cfg, night, 0);
        assert_eq!(
            r_ignored.source,
            OverrideSource::ManualProfile {
                name: "darkroom".to_string(),
            }
        );

        // 2. Manual pause beats foreground profile/rule
        sm.foreground = ForegroundContext {
            process_name: Some("Obsidian.exe".to_string()),
            is_fullscreen: false,
        };
        let (eval, _) = sm.resolve_monitor("MON_2", &cfg, night, 0);
        sm.set_pause(PauseMode::Minutes(30), night, &eval);
        let (_, r_pause) = sm.resolve_monitor("MON_2", &cfg, night, 0);
        assert_eq!(r_pause.source, OverrideSource::ManualPause);
        assert_eq!(r_pause.target, TargetDisplayState::neutral());

        // 1. System exit beats everything immediately (0ms transition)
        sm.request_exit();
        let (_, r_exit) = sm.resolve_monitor("MON_2", &cfg, night, 0);
        assert_eq!(r_exit.source, OverrideSource::SystemExit);
        assert_eq!(r_exit.transition_ms, 0);
    }

    #[test]
    fn timed_pause_and_boundary_override_expire_deterministically() {
        let cfg = test_config();
        let night = Utc.with_ymd_and_hms(2026, 6, 15, 23, 0, 0).unwrap();
        let mut sm = StateMachine::new();

        let (eval, _) = sm.resolve_monitor("MON_1", &cfg, night, 0);
        sm.set_pause(PauseMode::Minutes(15), night, &eval);
        assert_eq!(
            sm.resolve_monitor("MON_1", &cfg, night + Duration::minutes(10), 0)
                .1
                .source,
            OverrideSource::ManualPause
        );
        assert_eq!(
            sm.resolve_monitor("MON_1", &cfg, night + Duration::minutes(15), 0)
                .1
                .source,
            OverrideSource::Scheduled
        );
    }

    #[test]
    fn monitor_pause_sits_below_global_pause_and_above_app_rule_and_sync() {
        let cfg = test_config();
        let night = Utc.with_ymd_and_hms(2026, 6, 15, 23, 0, 0).unwrap();
        let mut sm = StateMachine::new();
        let (eval, _) = sm.resolve_monitor("MON_1", &cfg, night, 0);

        // Per-monitor pause on MON_2 only; MON_1 keeps the scheduled tier.
        sm.set_monitor_pause("MON_2", PauseMode::Indefinite, night, &eval);
        let (_, paused) = sm.resolve_monitor("MON_2", &cfg, night, 0);
        assert_eq!(paused.source, OverrideSource::MonitorPause);
        assert_eq!(paused.target, TargetDisplayState::neutral());
        assert_eq!(paused.transition_ms, cfg.automation.transition_on_pause_ms);
        assert_eq!(
            sm.resolve_monitor("MON_1", &cfg, night, 0).1.source,
            OverrideSource::Scheduled
        );

        // Sync-with-Master / master manual override does not override it.
        sm.set_override(None, Some(4000), None, None, None);
        assert_eq!(
            sm.resolve_monitor("MON_2", &cfg, night, 0).1.source,
            OverrideSource::MonitorPause
        );
        sm.return_to_auto();
        // return_to_auto restored; re-set for the AppRule ordering check.
        sm.set_monitor_pause("MON_2", PauseMode::Indefinite, night, &eval);
        sm.foreground = ForegroundContext {
            process_name: Some("photoshop.exe".to_string()),
            is_fullscreen: false,
        };
        assert_eq!(
            sm.resolve_monitor("MON_2", &cfg, night, 0).1.source,
            OverrideSource::MonitorPause
        );
        assert!(matches!(
            sm.resolve_monitor("MON_1", &cfg, night, 0).1.source,
            OverrideSource::AppRule { .. }
        ));

        // Global Pause dominates every monitor.
        sm.set_pause(PauseMode::Indefinite, night, &eval);
        assert_eq!(
            sm.resolve_monitor("MON_2", &cfg, night, 0).1.source,
            OverrideSource::ManualPause
        );
        assert_eq!(
            sm.resolve_monitor("MON_1", &cfg, night, 0).1.source,
            OverrideSource::ManualPause
        );
    }

    #[test]
    fn monitor_pauses_expire_independently_per_monitor() {
        let cfg = test_config();
        let night = Utc.with_ymd_and_hms(2026, 6, 15, 23, 0, 0).unwrap();
        let mut sm = StateMachine::new();
        let (eval, _) = sm.resolve_monitor("MON_1", &cfg, night, 0);
        sm.set_monitor_pause("MON_1", PauseMode::Minutes(15), night, &eval);
        sm.set_monitor_pause("MON_2", PauseMode::Minutes(60), night, &eval);
        assert_eq!(
            sm.monitor_pause_remaining_secs("MON_1", night + Duration::seconds(30)),
            Some(870)
        );
        assert_eq!(
            sm.monitor_pause_remaining_secs("MON_2", night + Duration::seconds(30)),
            Some(3570)
        );

        // MON_1's 15m Pause expires; MON_2's 60m Pause still holds.
        let at20 = night + Duration::minutes(20);
        assert_eq!(
            sm.resolve_monitor("MON_1", &cfg, at20, 0).1.source,
            OverrideSource::Scheduled
        );
        assert_eq!(
            sm.resolve_monitor("MON_2", &cfg, at20, 0).1.source,
            OverrideSource::MonitorPause
        );
        assert_eq!(sm.monitor_pause("MON_1"), None);

        let at61 = night + Duration::minutes(61);
        assert_eq!(
            sm.resolve_monitor("MON_2", &cfg, at61, 0).1.source,
            OverrideSource::Scheduled
        );
    }

    #[test]
    fn monitor_pause_forms_indefinite_until_sunrise_and_clear() {
        let cfg = test_config();
        let afternoon = Utc.with_ymd_and_hms(2026, 6, 15, 14, 0, 0).unwrap();
        let mut sm = StateMachine::new();
        let (eval, _) = sm.resolve_monitor("MON_1", &cfg, afternoon, 0);

        // Indefinite: no expiry, remaining is None (source carries state).
        sm.set_monitor_pause("MON_2", PauseMode::Indefinite, afternoon, &eval);
        assert_eq!(sm.monitor_pause_remaining_secs("MON_2", afternoon), None);
        let next_day = Utc.with_ymd_and_hms(2026, 6, 17, 12, 0, 0).unwrap();
        assert_eq!(
            sm.resolve_monitor("MON_2", &cfg, next_day, 0).1.source,
            OverrideSource::MonitorPause
        );

        // Clear removes only that Monitor's entry.
        sm.set_monitor_pause("MON_1", PauseMode::Minutes(30), afternoon, &eval);
        sm.set_monitor_pause("MON_2", PauseMode::None, afternoon, &eval);
        assert_eq!(sm.monitor_pause("MON_2"), None);
        assert!(sm.monitor_pause("MON_1").is_some());

        // UntilSunrise expires at the schedule's next sunrise (06:30 next day).
        let mut sm2 = StateMachine::new();
        let (eval2, _) = sm2.resolve_monitor("MON_1", &cfg, afternoon, 0);
        sm2.set_monitor_pause("MON_2", PauseMode::UntilSunrise, afternoon, &eval2);
        let evening = Utc.with_ymd_and_hms(2026, 6, 15, 22, 0, 0).unwrap();
        assert_eq!(
            sm2.resolve_monitor("MON_2", &cfg, evening, 0).1.source,
            OverrideSource::MonitorPause
        );
        assert_eq!(
            sm2.resolve_monitor("MON_1", &cfg, evening, 0).1.source,
            OverrideSource::Scheduled
        );
        // MON_2 carries a +10pt brightness offset, so its scheduled source
        // at sunrise is Scheduled (not MonitorPause) once expired.
        let sunrise = Utc.with_ymd_and_hms(2026, 6, 16, 6, 30, 0).unwrap();
        assert_eq!(
            sm2.resolve_monitor("MON_2", &cfg, sunrise, 0).1.source,
            OverrideSource::Scheduled
        );
    }

    #[test]
    fn monitor_pause_dips_with_dim_on_pause_and_releases_on_deadline() {
        // Integration with #74: a per-monitor Pause entry carries
        // `entered_at`, so the dip applies at entry and the release
        // deadline wakes the coordinator instead of the schedule tick.
        let mut cfg = test_config();
        cfg.general.dim_on_pause = true;
        let night = Utc.with_ymd_and_hms(2026, 6, 15, 23, 0, 0).unwrap();
        let mut sm = StateMachine::new();
        let (eval, _) = sm.resolve_monitor("MON_1", &cfg, night, 0);
        sm.set_monitor_pause("MON_2", PauseMode::Indefinite, night, &eval);

        let (_, dipped) = sm.resolve_monitor("MON_2", &cfg, night, 0);
        assert_eq!(dipped.source, OverrideSource::MonitorPause);
        assert!((dipped.target.sw_brightness - DIM_ON_PAUSE_SW_BRIGHTNESS).abs() < 1e-6);
        assert_eq!(
            sm.dim_on_pause_release_at(&cfg, night),
            Some(night + Duration::milliseconds(DIM_ON_PAUSE_DURATION_MS))
        );

        let after = night + Duration::milliseconds(DIM_ON_PAUSE_DURATION_MS + 1);
        let (_, released) = sm.resolve_monitor("MON_2", &cfg, after, 0);
        assert_eq!(released.source, OverrideSource::MonitorPause);
        assert!((released.target.sw_brightness - 1.0).abs() < 1e-6);
        assert_eq!(sm.dim_on_pause_release_at(&cfg, after), None);
    }

    #[test]
    fn timed_profile_expires_back_to_scheduled() {
        let cfg = test_config();
        let night = Utc.with_ymd_and_hms(2026, 6, 15, 23, 0, 0).unwrap();
        let mut sm = StateMachine::new();
        assert!(sm.set_timed_profile(&cfg, "movie", 30, night));
        assert_eq!(
            sm.resolve_monitor("MON_1", &cfg, night + Duration::minutes(10), 0)
                .1
                .source,
            OverrideSource::TimedProfile {
                name: "movie".to_string()
            }
        );
        assert_eq!(
            sm.resolve_monitor("MON_1", &cfg, night + Duration::minutes(30), 0)
                .1
                .source,
            OverrideSource::Scheduled
        );
        assert!(sm.timed_profile.is_none());
    }

    #[test]
    fn timed_profile_yields_to_app_rule_and_pause_then_resumes() {
        let cfg = test_config();
        let night = Utc.with_ymd_and_hms(2026, 6, 15, 23, 0, 0).unwrap();
        let mut sm = StateMachine::new();
        assert!(sm.set_timed_profile(&cfg, "movie", 30, night));
        sm.foreground = ForegroundContext {
            process_name: Some("Obsidian.exe".to_string()),
            is_fullscreen: false,
        };
        // App Rule (tier 3) wins over the timed profile (manual-profile tier).
        assert!(matches!(
            sm.resolve_monitor("MON_1", &cfg, night + Duration::minutes(5), 0)
                .1
                .source,
            OverrideSource::AppRule { .. }
        ));
        // After timed expiry the App Rule is still the winning source.
        assert!(matches!(
            sm.resolve_monitor("MON_1", &cfg, night + Duration::minutes(31), 0)
                .1
                .source,
            OverrideSource::AppRule { .. }
        ));
        sm.foreground = ForegroundContext::default();
        assert_eq!(
            sm.resolve_monitor("MON_1", &cfg, night + Duration::minutes(31), 0)
                .1
                .source,
            OverrideSource::Scheduled
        );

        // Pause dominates but does not cancel: timed resumes when Pause expires.
        let mut sm = StateMachine::new();
        assert!(sm.set_timed_profile(&cfg, "movie", 30, night));
        let (eval, _) = sm.resolve_monitor("MON_1", &cfg, night, 0);
        sm.set_pause(PauseMode::Minutes(15), night, &eval);
        assert_eq!(
            sm.resolve_monitor("MON_1", &cfg, night + Duration::minutes(5), 0)
                .1
                .source,
            OverrideSource::ManualPause
        );
        assert_eq!(
            sm.resolve_monitor("MON_1", &cfg, night + Duration::minutes(20), 0)
                .1
                .source,
            OverrideSource::TimedProfile {
                name: "movie".to_string()
            }
        );
    }

    #[test]
    fn timed_profile_cancellation_paths() {
        let cfg = test_config();
        let night = Utc.with_ymd_and_hms(2026, 6, 15, 23, 0, 0).unwrap();

        // Manual profile activation cancels (shared `apply_profile` path).
        let mut sm = StateMachine::new();
        assert!(sm.set_timed_profile(&cfg, "movie", 30, night));
        sm.apply_profile("warm");
        assert!(sm.timed_profile.is_none());
        assert_eq!(
            sm.resolve_monitor("MON_1", &cfg, night, 0).1.source,
            OverrideSource::ManualProfile {
                name: "warm".to_string()
            }
        );

        // Master manual override cancels.
        let mut sm = StateMachine::new();
        assert!(sm.set_timed_profile(&cfg, "movie", 30, night));
        sm.set_override(None, Some(4200), None, None, None);
        assert!(sm.timed_profile.is_none());

        // Return to Auto cancels.
        let mut sm = StateMachine::new();
        assert!(sm.set_timed_profile(&cfg, "movie", 30, night));
        sm.return_to_auto();
        assert!(sm.timed_profile.is_none());

        // Per-monitor manual override cancels it too (spec: manual
        // overrides cancel a timed profile).
        let mut sm = StateMachine::new();
        assert!(sm.set_timed_profile(&cfg, "movie", 30, night));
        sm.set_override(Some("MON_2"), Some(5000), None, None, None);
        assert!(sm.timed_profile.is_none());

        // Resetting offsets also cancels it (while preserving Pause,
        // which dominates but does not cancel — see the yields test).
        let mut sm = StateMachine::new();
        assert!(sm.set_timed_profile(&cfg, "movie", 30, night));
        sm.reset_offset();
        assert!(sm.timed_profile.is_none());
    }

    #[test]
    fn timed_profile_unknown_or_out_of_range_is_no_op() {
        let cfg = test_config();
        let night = Utc.with_ymd_and_hms(2026, 6, 15, 23, 0, 0).unwrap();
        let mut sm = StateMachine::new();
        sm.apply_profile("warm");
        assert!(!sm.set_timed_profile(&cfg, "no_such_profile", 30, night));
        assert!(!sm.set_timed_profile(&cfg, "movie", 0, night));
        assert!(!sm.set_timed_profile(&cfg, "movie", TIMED_PROFILE_MAX_MINUTES + 1, night));
        assert!(sm.timed_profile.is_none());
        assert_eq!(sm.active_profile.as_deref(), Some("warm"));
    }

    #[test]
    fn timed_profile_set_clears_manual_profile_and_master_override() {
        let cfg = test_config();
        let night = Utc.with_ymd_and_hms(2026, 6, 15, 23, 0, 0).unwrap();
        let mut sm = StateMachine::new();
        sm.apply_profile("warm");
        assert!(sm.set_timed_profile(&cfg, "movie", 60, night));
        assert!(sm.active_profile.is_none());
        assert!(sm.master_override.is_none());
        assert_eq!(
            sm.timed_profile.as_ref().map(|t| t.name.as_str()),
            Some("movie")
        );
        assert_eq!(
            sm.timed_profile.as_ref().map(|t| t.expires_at),
            Some(night + Duration::minutes(60))
        );
    }

    #[test]
    fn smooth_interpolator_converges_and_retargets_without_snapping() {
        let warm = TargetDisplayState::from_kelvin(3200.0, 0.8, Some(40));
        let neutral = TargetDisplayState::neutral();
        let mut anim = DisplayTransitionState::new(warm);
        assert!(!anim.is_animating());

        anim.set_target(neutral, Duration::milliseconds(1000));
        assert!(anim.is_animating());

        // Step halfway (500ms) -> midway between warm and neutral
        assert!(anim.step(Duration::milliseconds(500)));
        let mid_blue = anim.current().rgb_multiplier[2];
        assert!(mid_blue > warm.rgb_multiplier[2] && mid_blue < 1.0);

        // Mid-transition retarget back to warm should start smoothly from `mid_blue`, not jump
        anim.set_target(warm, Duration::milliseconds(1000));
        assert!((anim.current().rgb_multiplier[2] - mid_blue).abs() < 1e-5);

        assert!(anim.step(Duration::milliseconds(500)));
        assert!(!anim.step(Duration::milliseconds(500)));
        assert!(!anim.is_animating());
        assert_eq!(anim.current(), warm);
    }

    #[test]
    fn eeprom_guard_protects_against_small_deltas_and_rapid_scheduled_writes() {
        let cfg = DdcciConfig::default(); // delta >= 2%, cooldown >= 60s
        let mut guard = EepromGuardState::default();
        let t0 = Utc.with_ymd_and_hms(2026, 6, 15, 18, 0, 0).unwrap();

        // First scheduled write allowed
        assert!(guard.should_write(80, t0, false, &cfg));
        guard.record_write(80, t0);

        // Identical value rejected even interactively
        assert!(!guard.should_write(80, t0 + Duration::seconds(120), true, &cfg));

        // Scheduled 1% delta rejected even after cooldown
        assert!(!guard.should_write(79, t0 + Duration::seconds(120), false, &cfg));

        // Scheduled 5% delta rejected before 60s cooldown
        assert!(!guard.should_write(75, t0 + Duration::seconds(30), false, &cfg));

        // Scheduled 5% delta allowed after 60s cooldown
        assert!(guard.should_write(75, t0 + Duration::seconds(60), false, &cfg));
        guard.record_write(75, t0 + Duration::seconds(60));

        // Interactive commit bypasses delta/cooldown if value changed
        assert!(guard.should_write(74, t0 + Duration::seconds(61), true, &cfg));
    }

    #[test]
    fn eeprom_guard_enforces_floors_when_config_weakens_delta_and_cooldown() {
        // AGENTS Rule 4 floors (delta >= 2%, cooldown >= 60s) must hold even when a
        // config source (generic `cli config patch`) sets weaker ddcci values.
        let weak_cfg = DdcciConfig {
            eeprom_min_delta_percent: 1,
            eeprom_min_interval_secs: 5,
            ..DdcciConfig::default()
        };
        let mut guard = EepromGuardState::default();
        let t0 = Utc.with_ymd_and_hms(2026, 6, 15, 18, 0, 0).unwrap();
        guard.record_write(80, t0);

        // 1% delta blocked by the 2% floor despite cfg delta=1, even after cooldown.
        assert!(!guard.should_write(79, t0 + Duration::seconds(120), false, &weak_cfg));
        // >=2% delta inside 60s blocked by the cooldown floor despite cfg interval=5s.
        assert!(!guard.should_write(78, t0 + Duration::seconds(30), false, &weak_cfg));
        assert!(!guard.should_write(78, t0 + Duration::seconds(59), false, &weak_cfg));
        // Both floors satisfied -> allowed.
        assert!(guard.should_write(78, t0 + Duration::seconds(60), false, &weak_cfg));
    }

    #[test]
    fn display_power_guard_enforces_debounce_and_scheduled_cooldown_floors() {
        let cfg = DdcciConfig::default();
        let mut guard = DisplayPowerGuardState::default();
        let t0 = Utc.with_ymd_and_hms(2026, 6, 15, 18, 0, 0).unwrap();

        // First power-off allowed in either class.
        assert!(guard.should_write(t0, true, &cfg));
        guard.record_write(t0);

        // Interactive repeat inside the 250 ms debounce floor is suppressed
        // (double-fire protection), allowed once the floor elapses.
        assert!(!guard.should_write(t0 + Duration::milliseconds(100), true, &cfg));
        assert!(guard.should_write(t0 + Duration::milliseconds(250), true, &cfg));

        // Scheduled-class power-off respects the 60 s cooldown floor.
        assert!(!guard.should_write(t0 + Duration::seconds(30), false, &cfg));
        assert!(guard.should_write(t0 + Duration::seconds(60), false, &cfg));

        // Weakened config cannot drop below the Rule 4 floors.
        let weak_cfg = DdcciConfig {
            eeprom_min_interval_secs: 5,
            slider_debounce_ms: 0,
            ..DdcciConfig::default()
        };
        assert!(!guard.should_write(t0 + Duration::milliseconds(100), true, &weak_cfg));
        assert!(!guard.should_write(t0 + Duration::seconds(30), false, &weak_cfg));

        // Disabled DDC/CI blocks every class; invalidate re-arms.
        let disabled = DdcciConfig {
            enabled: false,
            ..DdcciConfig::default()
        };
        assert!(!guard.should_write(t0 + Duration::seconds(120), true, &disabled));
        guard.invalidate();
        assert!(guard.should_write(t0 + Duration::milliseconds(1), true, &cfg));
    }

    #[test]
    fn discrete_vcp_guard_enforces_value_and_time_floors_for_both_classes() {
        let cfg = DdcciConfig::default();
        let mut guard = DiscreteVcpGuardState::default();
        let t0 = Utc.with_ymd_and_hms(2026, 6, 15, 18, 0, 0).unwrap();

        // First discrete write (e.g. input 0x11) allowed in either class.
        assert!(guard.should_write(0x11, t0, true, &cfg));
        guard.record_write(0x11, t0);

        // Same-value writes are no-ops in both classes, however late.
        assert!(!guard.should_write(0x11, t0 + Duration::hours(1), true, &cfg));
        assert!(!guard.should_write(0x11, t0 + Duration::hours(1), false, &cfg));

        // Interactive changes respect the 250 ms debounce floor (double-fire
        // protection, mirroring the power guard) but not the scheduled cooldown.
        assert!(!guard.should_write(0x12, t0 + Duration::milliseconds(100), true, &cfg));
        assert!(guard.should_write(0x12, t0 + Duration::milliseconds(250), true, &cfg));

        // Scheduled-class changes respect the 60 s cooldown floor.
        assert!(!guard.should_write(0x12, t0 + Duration::seconds(30), false, &cfg));
        assert!(guard.should_write(0x12, t0 + Duration::seconds(60), false, &cfg));

        // Weakened config cannot drop below the Rule 4 floors.
        let weak_cfg = DdcciConfig {
            eeprom_min_interval_secs: 5,
            slider_debounce_ms: 0,
            ..DdcciConfig::default()
        };
        assert!(!guard.should_write(0x12, t0 + Duration::milliseconds(100), true, &weak_cfg));
        assert!(!guard.should_write(0x12, t0 + Duration::seconds(30), false, &weak_cfg));

        // Disabled DDC/CI blocks every class; invalidate re-arms.
        let disabled = DdcciConfig {
            enabled: false,
            ..DdcciConfig::default()
        };
        assert!(!guard.should_write(0x12, t0 + Duration::seconds(120), true, &disabled));
        guard.invalidate();
        assert!(guard.should_write(0x11, t0 + Duration::milliseconds(1), true, &cfg));
    }

    #[test]
    fn profile_tiers_apply_calibration_offsets_and_software_brightness_offset() {
        use crate::config::ProfileConfig;

        let mut cfg = test_config();
        cfg.profiles.insert(
            "plain_prof".to_string(),
            ProfileConfig {
                kelvin: 4000,
                software_brightness: 80,
                hardware_brightness: Some(50),
                tint_rgb: None,
                hardware_rgb_gain: None,
                pinned_to_tray: false,
            },
        );
        cfg.profiles.insert(
            "tinted_prof".to_string(),
            ProfileConfig {
                kelvin: 4000,
                software_brightness: 80,
                hardware_brightness: Some(50),
                tint_rgb: Some([1.0, 0.5, 0.25]),
                hardware_rgb_gain: None,
                pinned_to_tray: false,
            },
        );
        cfg.app_rules.push(AppRule {
            process_name: "TintApp.exe".to_string(),
            action: AppRuleAction::Profile,
            profile_name: Some("plain_prof".to_string()),
        });
        // MON_2 from test_config(): kelvin_offset -300, brightness_offset +10, tint disabled.
        let night = Utc.with_ymd_and_hms(2026, 6, 15, 23, 0, 0).unwrap();

        // Tier 4b ManualProfile WITHOUT tint_rgb: kelvin offset shifts + recomputes rgb,
        // brightness offset shifts both Software (points) and Hardware.
        let mut sm = StateMachine::new();
        sm.apply_profile("plain_prof");
        let (_, plain) = sm.resolve_monitor("MON_2", &cfg, night, 0);
        assert_eq!(
            plain.source,
            OverrideSource::ManualProfile {
                name: "plain_prof".to_string()
            }
        );
        assert!((plain.target.kelvin - 3700.0).abs() < 1e-6);
        assert_eq!(plain.target.rgb_multiplier, kelvin_to_rgb(3700.0));
        assert!((plain.target.sw_brightness - 0.90).abs() < 1e-6);
        assert_eq!(plain.target.hw_brightness, Some(60));

        // Tier 4b ManualProfile WITH tint_rgb: rgb is the tint verbatim (kelvin offset must
        // NOT recompute it), sw/hw offsets still apply.
        let mut sm_tinted = StateMachine::new();
        sm_tinted.apply_profile("tinted_prof");
        let (_, tinted) = sm_tinted.resolve_monitor("MON_2", &cfg, night, 0);
        assert!((tinted.target.kelvin - 4000.0).abs() < 1e-6);
        assert_eq!(tinted.target.rgb_multiplier, [1.0, 0.5, 0.25]);
        assert!((tinted.target.sw_brightness - 0.90).abs() < 1e-6);
        assert_eq!(tinted.target.hw_brightness, Some(60));

        // Tier 3 AppRule-Profile applies the same offsets as Tier 4b.
        let mut sm_app = StateMachine::new();
        sm_app.foreground = ForegroundContext {
            process_name: Some("TintApp.exe".to_string()),
            is_fullscreen: false,
        };
        let (_, app_plain) = sm_app.resolve_monitor("MON_2", &cfg, night, 0);
        assert!(matches!(
            app_plain.source,
            OverrideSource::AppRule {
                profile_name: Some(ref p),
                ..
            } if p == "plain_prof"
        ));
        assert!((app_plain.target.kelvin - 3700.0).abs() < 1e-6);
        assert_eq!(app_plain.target.rgb_multiplier, kelvin_to_rgb(3700.0));
        assert!((app_plain.target.sw_brightness - 0.90).abs() < 1e-6);
        assert_eq!(app_plain.target.hw_brightness, Some(60));
    }

    #[test]
    fn brightness_offset_shifts_software_brightness_without_hardware_baseline() {
        let mut cfg = test_config();
        cfg.schedule.schedule_hardware_brightness = false;
        cfg.monitors.insert(
            "MON_SW_ONLY".to_string(),
            MonitorConfig {
                friendly_name: "Software Only".to_string(),
                sync_with_master: false,
                kelvin_offset: 0,
                brightness_offset: -20,
                backend_override: BackendOverride::Auto,
                custom_tint: CustomTintConfig::default(),
                hardware_rgb_gain: RgbGainPercent::NEUTRAL,
                ..MonitorConfig::default()
            },
        );
        let night = Utc.with_ymd_and_hms(2026, 6, 15, 23, 0, 0).unwrap();

        // Tier 5 scheduled, no HW baseline (HDR/software path): -20 points shifts sw 1.0 -> 0.80.
        let mut sm = StateMachine::new();
        let (_, sched) = sm.resolve_monitor("MON_SW_ONLY", &cfg, night, 0);
        assert_eq!(sched.source, OverrideSource::Scheduled);
        assert!((sched.target.sw_brightness - 0.80).abs() < 1e-6);
        assert_eq!(sched.target.hw_brightness, None);

        // Tier 4a independent override without explicit sw: offset shifts the 1.0 default.
        let mut sm_indep = StateMachine::new();
        sm_indep.set_override(Some("MON_SW_ONLY"), Some(5000), None, None, None);
        let (_, indep) = sm_indep.resolve_monitor("MON_SW_ONLY", &cfg, night, 0);
        assert_eq!(indep.source, OverrideSource::MonitorIndependent);
        assert!((indep.target.sw_brightness - 0.80).abs() < 1e-6);
        assert_eq!(indep.target.hw_brightness, None);

        // Tier 4a with explicit sw: explicit value wins, offset must not shift it
        // (mirrors explicit kelvin-wins in the same tier).
        let mut sm_explicit = StateMachine::new();
        sm_explicit.set_override(Some("MON_SW_ONLY"), Some(5000), Some(0.60), None, None);
        let (_, expl) = sm_explicit.resolve_monitor("MON_SW_ONLY", &cfg, night, 0);
        assert!((expl.target.sw_brightness - 0.60).abs() < 1e-6);
    }

    #[test]
    fn independent_monitor_keeps_override_while_synced_monitor_follows_profile() {
        let mut cfg = test_config();
        cfg.monitors.insert(
            "MON_INDEP".to_string(),
            MonitorConfig {
                friendly_name: "Color Grading OLED".to_string(),
                sync_with_master: false,
                ..MonitorConfig::default()
            },
        );
        let night = Utc.with_ymd_and_hms(2026, 6, 15, 23, 0, 0).unwrap();
        let mut sm = StateMachine::new();

        sm.set_override(Some("MON_INDEP"), Some(5000), Some(0.9), Some(70), None);
        sm.set_override(Some("MON_2"), Some(4000), Some(0.8), Some(50), None);
        sm.apply_profile("darkroom");

        let (_, indep) = sm.resolve_monitor("MON_INDEP", &cfg, night, 0);
        assert_eq!(indep.source, OverrideSource::MonitorIndependent);
        assert!((indep.target.kelvin - 5000.0).abs() < 1e-6);

        let (_, synced) = sm.resolve_monitor("MON_2", &cfg, night, 0);
        assert_eq!(
            synced.source,
            OverrideSource::ManualProfile {
                name: "darkroom".to_string(),
            }
        );
    }

    #[test]
    fn until_sunrise_pause_set_during_daytime_expires_at_next_sunrise() {
        let cfg = test_config();
        let afternoon = Utc.with_ymd_and_hms(2026, 6, 15, 14, 0, 0).unwrap();
        let mut sm = StateMachine::new();

        let (eval, _) = sm.resolve_monitor("MON_1", &cfg, afternoon, 0);
        sm.set_pause(PauseMode::UntilSunrise, afternoon, &eval);

        // Must stay paused past sunset (18:00) and overnight
        let evening = Utc.with_ymd_and_hms(2026, 6, 15, 22, 0, 0).unwrap();
        assert_eq!(
            sm.resolve_monitor("MON_1", &cfg, evening, 0).1.source,
            OverrideSource::ManualPause
        );

        // Must expire at next morning's sunrise (06:30)
        let sunrise = Utc.with_ymd_and_hms(2026, 6, 16, 6, 30, 0).unwrap();
        assert_eq!(
            sm.resolve_monitor("MON_1", &cfg, sunrise, 0).1.source,
            OverrideSource::Scheduled
        );
    }

    #[test]
    fn partial_overrides_compose_without_erasing_prior_slider_axis() {
        let mut cfg = test_config();
        cfg.monitors.insert(
            "MON_INDEP".to_string(),
            MonitorConfig {
                friendly_name: "Independent".to_string(),
                sync_with_master: false,
                ..MonitorConfig::default()
            },
        );
        let night = Utc.with_ymd_and_hms(2026, 6, 15, 23, 0, 0).unwrap();
        let mut sm = StateMachine::new();

        // Drag master kelvin, then drag master hw_brightness separately
        sm.set_override(None, Some(4100), None, None, None);
        sm.set_override(None, None, None, Some(55), None);

        let (_, synced) = sm.resolve_monitor("MON_1", &cfg, night, 0);
        assert_eq!(synced.source, OverrideSource::ManualInteractive);
        assert!((synced.target.kelvin - 4100.0).abs() < 1e-6);
        assert_eq!(synced.target.hw_brightness, Some(55));

        // Unsynced monitor without its own override must ignore master interactive drag
        let (_, indep) = sm.resolve_monitor("MON_INDEP", &cfg, night, 0);
        assert_eq!(indep.source, OverrideSource::Scheduled);
        assert!((indep.target.kelvin - 3200.0).abs() < 1e-6);
    }

    #[test]
    fn zero_duration_transition_snaps_even_when_target_already_matches() {
        let warm = TargetDisplayState::from_kelvin(3200.0, 0.8, Some(40));
        let neutral = TargetDisplayState::neutral();
        let mut anim = DisplayTransitionState::new(warm);

        anim.set_target(neutral, Duration::milliseconds(1200));
        assert!(anim.step(Duration::milliseconds(200)));
        assert!(anim.is_animating());

        // Immediate SystemExit to the same `neutral` target must snap right away
        anim.set_target(neutral, Duration::zero());
        assert!(!anim.is_animating());
        assert_eq!(anim.current(), neutral);
    }

    #[test]
    fn monitor_offset_saturation_and_eeprom_clock_rewind_are_safe() {
        let mut cfg = test_config();
        cfg.monitors.insert(
            "MON_EXTREME".to_string(),
            MonitorConfig {
                friendly_name: "Extreme".to_string(),
                brightness_offset: i32::MAX,
                ..MonitorConfig::default()
            },
        );
        let night = Utc.with_ymd_and_hms(2026, 6, 15, 23, 0, 0).unwrap();
        let day = Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0).unwrap();
        let mut sm = StateMachine::new();
        let (_, resolved) = sm.resolve_monitor("MON_EXTREME", &cfg, night, 0);
        // `i32::MAX` clamps to `+50` (`35 + 50 = 85` at night; `80 + 50 -> 100` saturated in day).
        assert_eq!(resolved.target.hw_brightness, Some(85));
        let (_, resolved_day) = sm.resolve_monitor("MON_EXTREME", &cfg, day, 0);
        assert_eq!(resolved_day.target.hw_brightness, Some(100));

        let ddc_cfg = DdcciConfig::default();
        let mut guard = EepromGuardState::default();
        let t0 = Utc.with_ymd_and_hms(2026, 6, 15, 18, 0, 0).unwrap();
        guard.record_write(80, t0);
        // NTP backward step of 1 hour should not freeze scheduled DDC writes for an hour
        assert!(guard.should_write(60, t0 - Duration::hours(1), false, &ddc_cfg));

        let extreme_ddc_cfg = DdcciConfig {
            eeprom_min_interval_secs: u64::MAX,
            ..DdcciConfig::default()
        };
        assert!(!guard.should_write(60, t0 + Duration::seconds(10), false, &extreme_ddc_cfg));

        let mut nan_cfg = test_config();
        nan_cfg.monitors.insert(
            "MON_NAN".to_string(),
            MonitorConfig {
                friendly_name: "NaN Tint".to_string(),
                custom_tint: CustomTintConfig {
                    enabled: true,
                    r: f32::NAN,
                    g: 0.9,
                    b: f32::INFINITY,
                },
                ..MonitorConfig::default()
            },
        );
        let (_, nan_resolved) = sm.resolve_monitor("MON_NAN", &nan_cfg, night, 0);
        for ch in nan_resolved.target.rgb_multiplier {
            assert!(ch.is_finite() && (0.0..=1.0).contains(&ch));
        }
    }

    #[test]
    fn calibration_offsets_clamp_to_bounds_and_compose_custom_tint_with_sync_independence() {
        let mut cfg = test_config();
        let night = Utc.with_ymd_and_hms(2026, 6, 15, 23, 0, 0).unwrap();
        let day = Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0).unwrap();

        cfg.monitors.insert(
            "MON_CLAMP_HI".to_string(),
            MonitorConfig {
                friendly_name: "Hi Clamp".to_string(),
                sync_with_master: true,
                kelvin_offset: 5000,
                brightness_offset: 120,
                backend_override: BackendOverride::Auto,
                custom_tint: CustomTintConfig {
                    enabled: true,
                    r: 1.4,
                    g: 0.8,
                    b: -0.2,
                },
                hardware_rgb_gain: RgbGainPercent::NEUTRAL,
                ..MonitorConfig::default()
            },
        );
        cfg.monitors.insert(
            "MON_CLAMP_LO".to_string(),
            MonitorConfig {
                friendly_name: "Lo Clamp".to_string(),
                sync_with_master: false,
                kelvin_offset: -5000,
                brightness_offset: -120,
                backend_override: BackendOverride::Auto,
                custom_tint: CustomTintConfig {
                    enabled: true,
                    r: 0.9,
                    g: 0.5,
                    b: 0.25,
                },
                hardware_rgb_gain: RgbGainPercent::NEUTRAL,
                ..MonitorConfig::default()
            },
        );

        let mut sm = StateMachine::new();
        // Scheduled night (3200K, 35%): +5000K clamps to +2000K -> 5200K, +120% clamps to +50% -> 85%
        let (_, hi_night) = sm.resolve_monitor("MON_CLAMP_HI", &cfg, night, 0);
        assert!((hi_night.target.kelvin - 5200.0).abs() < 1e-6);
        assert_eq!(hi_night.target.hw_brightness, Some(85));
        let expected_hi_rgb = kelvin_to_rgb(5200.0);
        assert!((hi_night.target.rgb_multiplier[0] - expected_hi_rgb[0] * 1.0).abs() < 1e-5);
        assert!((hi_night.target.rgb_multiplier[1] - expected_hi_rgb[1] * 0.8).abs() < 1e-5);
        assert!((hi_night.target.rgb_multiplier[2] - 0.0).abs() < 1e-5);

        // Scheduled day (6500K, 80%): -5000K clamps to -2000K -> 4500K, -120% clamps to -50% -> 30%
        let (_, lo_day) = sm.resolve_monitor("MON_CLAMP_LO", &cfg, day, 0);
        assert!((lo_day.target.kelvin - 4500.0).abs() < 1e-6);
        assert_eq!(lo_day.target.hw_brightness, Some(30));

        // Partial independent override (kelvin only) still clamps brightness_offset to -50
        sm.set_override(Some("MON_CLAMP_LO"), Some(5000), None, None, None);
        let (_, lo_partial) = sm.resolve_monitor("MON_CLAMP_LO", &cfg, day, 0);
        assert_eq!(lo_partial.source, OverrideSource::MonitorIndependent);
        assert!((lo_partial.target.kelvin - 5000.0).abs() < 1e-6);
        assert_eq!(lo_partial.target.hw_brightness, Some(30));

        // Master interactive override affects synced MON_CLAMP_HI (+2000K, +50%) but NOT unsynced MON_CLAMP_LO
        sm.set_override(None, Some(4000), Some(0.9), Some(40), None);
        let (_, hi_master) = sm.resolve_monitor("MON_CLAMP_HI", &cfg, night, 0);
        assert_eq!(hi_master.source, OverrideSource::ManualInteractive);
        assert!((hi_master.target.kelvin - 6000.0).abs() < 1e-6);
        assert_eq!(hi_master.target.hw_brightness, Some(90));
        let (_, lo_still_indep) = sm.resolve_monitor("MON_CLAMP_LO", &cfg, day, 0);
        assert_eq!(lo_still_indep.source, OverrideSource::MonitorIndependent);
        assert!((lo_still_indep.target.kelvin - 5000.0).abs() < 1e-6);

        // ManualProfile (`darkroom` has tint_rgb=[1.0, 0.12, 0.05]) composes multiplicatively with custom_tint on synced monitor
        sm.apply_profile("darkroom");
        let (_, hi_darkroom) = sm.resolve_monitor("MON_CLAMP_HI", &cfg, night, 0);
        assert_eq!(
            hi_darkroom.source,
            OverrideSource::ManualProfile {
                name: "darkroom".to_string()
            }
        );
        assert!((hi_darkroom.target.rgb_multiplier[0] - 1.0).abs() < 1e-5);
        assert!((hi_darkroom.target.rgb_multiplier[1] - (0.12 * 0.8)).abs() < 1e-5);
        assert!((hi_darkroom.target.rgb_multiplier[2] - 0.0).abs() < 1e-5);

        // Unsynced MON_CLAMP_LO with MonitorIndependent override stays independent over ManualProfile
        let (_, lo_over_prof) = sm.resolve_monitor("MON_CLAMP_LO", &cfg, day, 0);
        assert_eq!(lo_over_prof.source, OverrideSource::MonitorIndependent);

        // Pause restores neutral ignoring custom_tint
        let (eval, _) = sm.resolve_monitor("MON_CLAMP_HI", &cfg, night, 0);
        sm.set_pause(PauseMode::Indefinite, night, &eval);
        let (_, hi_paused) = sm.resolve_monitor("MON_CLAMP_HI", &cfg, night, 0);
        assert_eq!(hi_paused.target, TargetDisplayState::neutral());
    }

    #[test]
    fn rgb_gain_profile_overrides_monitor_and_persists_through_pause() {
        let mut cfg = test_config();
        cfg.monitors
            .get_mut("MON_2")
            .expect("MON_2")
            .hardware_rgb_gain = RgbGainPercent::new([80, 90, 100]);
        cfg.profiles.insert(
            "gain_prof".to_string(),
            crate::config::ProfileConfig {
                kelvin: 3000,
                software_brightness: 80,
                hardware_brightness: None,
                tint_rgb: None,
                hardware_rgb_gain: Some(RgbGainPercent::new([70, 60, 50])),
                pinned_to_tray: false,
            },
        );
        let night = Utc.with_ymd_and_hms(2026, 6, 15, 23, 0, 0).unwrap();
        let mut sm = StateMachine::new();

        let (_, sched) = sm.resolve_monitor("MON_2", &cfg, night, 0);
        assert_eq!(sched.target.rgb_gain, RgbGainPercent::new([80, 90, 100]));

        sm.apply_profile("gain_prof");
        let (_, prof) = sm.resolve_monitor("MON_2", &cfg, night, 0);
        assert_eq!(prof.target.rgb_gain, RgbGainPercent::new([70, 60, 50]));

        sm.return_to_auto();
        let (eval, _) = sm.resolve_monitor("MON_2", &cfg, night, 0);
        sm.set_pause(PauseMode::Indefinite, night, &eval);
        let (_, paused) = sm.resolve_monitor("MON_2", &cfg, night, 0);
        assert_eq!(paused.target.rgb_gain, RgbGainPercent::new([80, 90, 100]));
        assert!((paused.target.kelvin - NEUTRAL_KELVIN).abs() < 1e-6);
    }

    #[test]
    fn reset_offset_clears_manual_overrides_only() {
        let cfg = test_config();
        let night = Utc.with_ymd_and_hms(2026, 6, 15, 23, 0, 0).unwrap();
        let mut sm = StateMachine::new();
        let (eval, _) = sm.resolve_monitor("MON_1", &cfg, night, 0);
        sm.set_pause(PauseMode::Minutes(30), night, &eval);
        sm.apply_profile("warm");
        sm.set_override(Some("MON_2"), Some(4000), None, None, None);
        // Master set_override clears active_profile by design; restore it directly
        // to prove reset_offset preserves profile + pause + foreground together.
        sm.master_override = Some(ManualOverride {
            kelvin: Some(4200),
            sw_brightness: Some(0.5),
            hw_brightness: Some(40),
            clear_at_next_transition: None,
        });
        sm.active_profile = Some("warm".to_string());
        // Direct timed assignment (the setter would clear active_profile):
        // reset_offset cancels the timed profile but preserves the rest.
        sm.timed_profile = Some(TimedProfileState {
            name: "movie".to_string(),
            expires_at: night + Duration::minutes(30),
        });
        sm.foreground = ForegroundContext {
            process_name: Some("code.exe".to_string()),
            is_fullscreen: true,
        };

        sm.reset_offset();

        assert!(sm.master_override.is_none());
        assert!(sm.monitor_overrides.is_empty());
        assert!(sm.timed_profile.is_none());
        assert!(!sm.has_manual_offset());
        assert_eq!(
            sm.pause.as_ref().map(|p| p.mode),
            Some(PauseMode::Minutes(30))
        );
        assert_eq!(sm.active_profile.as_deref(), Some("warm"));
        assert_eq!(sm.foreground.process_name.as_deref(), Some("code.exe"));
        assert!(sm.foreground.is_fullscreen);
    }

    #[test]
    fn contrast_guard_floors_interactive_bypass_and_independent_clock() {
        let cfg = DdcciConfig::default();
        let t0 = Utc.with_ymd_and_hms(2026, 6, 15, 23, 0, 0).unwrap();
        let mut guard = ContrastGuardState::default();
        assert!(guard.should_write(50, t0, false, &cfg));
        guard.record_write(50, t0);
        // No-write-when-equal, even interactively.
        assert!(!guard.should_write(50, t0 + Duration::hours(1), true, &cfg));
        // Scheduled floors: <2% delta and <60s cooldown both block.
        assert!(!guard.should_write(51, t0 + Duration::hours(1), false, &cfg));
        assert!(!guard.should_write(80, t0 + Duration::seconds(30), false, &cfg));
        assert!(guard.should_write(80, t0 + Duration::seconds(61), false, &cfg));
        guard.record_write(80, t0 + Duration::seconds(61));
        // Interactive bypasses scheduled floors (debounce is the caller's layer).
        assert!(guard.should_write(81, t0 + Duration::seconds(71), true, &cfg));
        // Floors hold even when config tries to weaken them below Rule 4.
        let weak = DdcciConfig {
            enabled: true,
            eeprom_min_delta_percent: 0,
            eeprom_min_interval_secs: 0,
            slider_debounce_ms: 0,
            max_retries: 0,
        };
        assert!(!guard.should_write(81, t0 + Duration::hours(2), false, &weak));
        assert!(!guard.should_write(90, t0 + Duration::seconds(70), false, &weak));
        // Disabled config blocks everything.
        let disabled = DdcciConfig {
            enabled: false,
            ..DdcciConfig::default()
        };
        assert!(!guard.should_write(90, t0 + Duration::hours(3), true, &disabled));
        // Independent clock: a brightness guard recording at t0 neither
        // consumes nor is consumed by the contrast cooldown window.
        let mut brightness = EepromGuardState::default();
        brightness.record_write(50, t0);
        assert!(brightness.should_write(90, t0 + Duration::seconds(10), true, &cfg));
        assert!(!guard.should_write(90, t0 + Duration::seconds(70), false, &cfg));
        // Invalidate clears recorded state so the next scheduled write fires.
        guard.invalidate();
        assert!(guard.should_write(50, t0, false, &cfg));
    }

    #[test]
    fn rgb_gain_guard_floors_and_interactive_bypass() {
        let cfg = DdcciConfig::default();
        let t0 = Utc.with_ymd_and_hms(2026, 6, 15, 23, 0, 0).unwrap();
        let mut guard = RgbGainGuardState::default();
        let g = RgbGainPercent::new;
        assert!(guard.should_write(g([80, 80, 80]), t0, false, &cfg));
        guard.record_write(g([80, 80, 80]), t0);
        assert!(!guard.should_write(g([80, 80, 80]), t0 + Duration::hours(1), true, &cfg));
        assert!(!guard.should_write(g([79, 80, 80]), t0 + Duration::hours(1), false, &cfg));
        assert!(!guard.should_write(g([70, 80, 80]), t0 + Duration::seconds(30), false, &cfg));
        assert!(guard.should_write(g([70, 80, 80]), t0 + Duration::seconds(61), false, &cfg));
        assert!(guard.should_write(g([81, 80, 80]), t0 + Duration::seconds(10), true, &cfg));
    }

    #[test]
    fn generic_vcp_guard_mirrors_rgb_gain_floors_bypass_and_shared_clock() {
        let cfg = DdcciConfig::default();
        let t0 = Utc.with_ymd_and_hms(2026, 6, 15, 23, 0, 0).unwrap();
        let mut guard = GenericVcpGuardState::default();
        assert!(guard.should_write(0x62, 80, t0, false, &cfg));
        guard.record_write(0x62, 80, t0);
        // Same code + same percent never rewrites.
        assert!(!guard.should_write(0x62, 80, t0 + Duration::hours(1), true, &cfg));
        // Scheduled: 1% delta is below the Rule 4 floor even after cooldown.
        assert!(!guard.should_write(0x62, 79, t0 + Duration::hours(1), false, &cfg));
        // Scheduled: large delta inside the 60s cooldown is deferred.
        assert!(!guard.should_write(0x62, 50, t0 + Duration::seconds(30), false, &cfg));
        assert!(guard.should_write(0x62, 50, t0 + Duration::seconds(61), false, &cfg));
        // One shared clock: a different code is still inside the cooldown.
        assert!(!guard.should_write(0x20, 50, t0 + Duration::seconds(30), false, &cfg));
        assert!(guard.should_write(0x20, 50, t0 + Duration::seconds(61), false, &cfg));
        // Interactive commits bypass delta + cooldown floors.
        assert!(guard.should_write(0x62, 81, t0 + Duration::seconds(10), true, &cfg));
        assert!(guard.should_write(0x20, 81, t0 + Duration::seconds(10), true, &cfg));
        // Disabled DDC/CI config blocks every class.
        let disabled = DdcciConfig {
            enabled: false,
            ..DdcciConfig::default()
        };
        assert!(!guard.should_write(0x62, 10, t0 + Duration::hours(2), true, &disabled));
        assert!(!guard.should_write(0x62, 10, t0 + Duration::hours(2), false, &disabled));
        // Weakened configured floors cannot go below the Rule 4 floors.
        let weak = DdcciConfig {
            enabled: true,
            eeprom_min_delta_percent: 0,
            eeprom_min_interval_secs: 0,
            ..DdcciConfig::default()
        };
        assert!(!guard.should_write(0x62, 79, t0 + Duration::hours(1), false, &weak));
        assert!(!guard.should_write(0x62, 50, t0 + Duration::seconds(30), false, &weak));
        // Invalidate resets the clock.
        guard.invalidate();
        assert!(guard.should_write(0x62, 80, t0, false, &cfg));
    }

    // ---- Ambient Light Sensor tier (#85, FR-18) ----

    /// `test_config` plus global `[als] mode = auto` and per-Monitor ALS
    /// endpoints on MON_1 (dark 10 / bright 1000 lux, 10%..100%).
    fn als_auto_config() -> LumosConfig {
        let mut cfg = test_config();
        cfg.als.mode = crate::config::AlsMode::Auto;
        let mon = cfg.monitors.entry("MON_1".to_string()).or_default();
        mon.als_enabled = true;
        mon.als_dark_lux = 10.0;
        mon.als_bright_lux = 1000.0;
        mon.als_min_brightness_percent = 10;
        mon.als_max_brightness_percent = 100;
        cfg
    }

    fn als_night() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 6, 15, 23, 0, 0).unwrap()
    }

    #[test]
    fn als_tier_maps_lux_to_hw_brightness_and_scheduled_kelvin() {
        let cfg = als_auto_config();
        let now = als_night();
        let mut sm = StateMachine::new();
        sm.set_als_reading(10.0, now, cfg.als.smoothing_secs);

        let (_, r) = sm.resolve_monitor("MON_1", &cfg, now, 0);
        assert_eq!(r.source, OverrideSource::AmbientLight);
        assert_eq!(r.source.label(), "ambient_light");
        // Dark endpoint (10 lux) -> min percent 10 -> hw 10, scheduled
        // night kelvin 3200 (coupling off), sw untouched.
        assert_eq!(r.target.hw_brightness, Some(10));
        assert!((r.target.kelvin - 3200.0).abs() < 1e-6);
        assert!((r.target.sw_brightness - 1.0).abs() < 1e-6);

        // Bright endpoint -> max percent 100 (fresh fact so the sample
        // seeds the smoothed value directly).
        sm.clear_als_fact();
        sm.set_als_reading(1000.0, now + Duration::seconds(1), cfg.als.smoothing_secs);
        let (_, r) = sm.resolve_monitor("MON_1", &cfg, now + Duration::seconds(1), 0);
        assert_eq!(r.source, OverrideSource::AmbientLight);
        assert_eq!(r.target.hw_brightness, Some(100));

        // Stale fact expires back to Scheduled (zero ALS writes).
        let stale_at = now + Duration::seconds(1) + Duration::seconds(121);
        let (_, r) = sm.resolve_monitor("MON_1", &cfg, stale_at, 0);
        assert_eq!(r.source, OverrideSource::Scheduled);
        assert_eq!(r.target.hw_brightness, Some(35));
    }

    #[test]
    fn als_off_and_display_modes_resolve_identically_to_scheduled() {
        let now = als_night();
        for mode in [crate::config::AlsMode::Off, crate::config::AlsMode::Display] {
            let mut cfg = als_auto_config();
            cfg.als.mode = mode;
            let mut sm = StateMachine::new();
            sm.set_als_reading(10.0, now, cfg.als.smoothing_secs);
            let (_, r) = sm.resolve_monitor("MON_1", &cfg, now, 0);
            assert_eq!(r.source, OverrideSource::Scheduled, "mode {mode:?}");
            assert_eq!(r.target.hw_brightness, Some(35), "mode {mode:?}");
            assert!((r.target.sw_brightness - 1.0).abs() < 1e-6);
        }
        // `off` also reports no preview; `display` exposes it.
        let mut cfg = als_auto_config();
        cfg.als.mode = crate::config::AlsMode::Off;
        let mut sm = StateMachine::new();
        sm.set_als_reading(100.0, now, cfg.als.smoothing_secs);
        assert!(sm.als_preview(&cfg, now).is_none());
        cfg.als.mode = crate::config::AlsMode::Display;
        let preview = sm.als_preview(&cfg, now).expect("display preview");
        assert_eq!(preview.raw_lux, 100.0);
        assert!((preview.smoothed_lux - 100.0).abs() < 1e-9);
        assert_eq!(preview.mapped_percents.get("MON_1"), Some(&55.0));
        // Preview carries no target/hardware component by construction.
        let (_, r) = sm.resolve_monitor("MON_1", &cfg, now, 0);
        assert_eq!(r.source, OverrideSource::Scheduled);
    }

    #[test]
    fn als_display_preview_none_without_sensor_or_when_stale() {
        let now = als_night();
        let mut cfg = als_auto_config();
        cfg.als.mode = crate::config::AlsMode::Display;
        let sm = StateMachine::new();
        assert!(sm.als_preview(&cfg, now).is_none());

        let mut sm = StateMachine::new();
        sm.set_als_reading(100.0, now, cfg.als.smoothing_secs);
        assert!(sm.als_preview(&cfg, now + Duration::seconds(121)).is_none());
        // Non-positive/NaN readings are absent facts: they never seed a
        // preview and never overwrite an existing one.
        sm.clear_als_fact();
        sm.set_als_reading(f64::NAN, now, cfg.als.smoothing_secs);
        assert!(sm.als_preview(&cfg, now).is_none());
        sm.set_als_reading(100.0, now, cfg.als.smoothing_secs);
        sm.set_als_reading(f64::NAN, now + Duration::seconds(1), cfg.als.smoothing_secs);
        let preview = sm
            .als_preview(&cfg, now + Duration::seconds(1))
            .expect("prior fact survives a bad reading");
        assert_eq!(preview.raw_lux, 100.0);
    }

    #[test]
    fn als_requires_monitor_opt_in_and_auto_mode() {
        let cfg = als_auto_config();
        let now = als_night();
        let mut sm = StateMachine::new();
        sm.set_als_reading(10.0, now, cfg.als.smoothing_secs);
        // MON_2 has no als_enabled: falls through to Scheduled.
        let (_, r) = sm.resolve_monitor("MON_2", &cfg, now, 0);
        assert_eq!(r.source, OverrideSource::Scheduled);
        // MON_1 opted in but no fresh fact at all -> Scheduled.
        let mut sm2 = StateMachine::new();
        let (_, r) = sm2.resolve_monitor("MON_1", &cfg, now, 0);
        assert_eq!(r.source, OverrideSource::Scheduled);
    }

    #[test]
    fn als_tier_ordering_against_every_higher_tier() {
        let cfg = als_auto_config();
        let now = als_night();
        let mut sm = StateMachine::new();
        sm.set_als_reading(10.0, now, cfg.als.smoothing_secs);

        // IdleDim wins over AmbientLight (checked first: it sits above).
        let mut cfg_idle = als_auto_config();
        cfg_idle.automation.idle_dim_enabled = true;
        cfg_idle.automation.idle_dim_timeout_minutes = 1;
        sm.presence.idle_duration = Some(Duration::minutes(30));
        let (_, r) = sm.resolve_monitor("MON_1", &cfg_idle, now, 0);
        assert_eq!(r.source, OverrideSource::IdleDim);
        sm.presence.idle_duration = None;

        // Manual interactive override wins.
        sm.set_override(None, Some(5000), None, None, None);
        let (_, r) = sm.resolve_monitor("MON_1", &cfg, now, 0);
        assert_eq!(r.source, OverrideSource::ManualInteractive);
        sm.return_to_auto();

        // Manual profile wins.
        sm.apply_profile("darkroom");
        let (_, r) = sm.resolve_monitor("MON_1", &cfg, now, 0);
        assert!(matches!(r.source, OverrideSource::ManualProfile { .. }));
        sm.return_to_auto();

        // Timed profile wins (same tier as ManualProfile).
        assert!(sm.set_timed_profile(&cfg, "darkroom", 30, now));
        let (_, r) = sm.resolve_monitor("MON_1", &cfg, now, 0);
        assert!(matches!(r.source, OverrideSource::TimedProfile { .. }));
        sm.return_to_auto();

        // Monitor-independent per-monitor override wins.
        let mut cfg_indep = als_auto_config();
        cfg_indep
            .monitors
            .get_mut("MON_1")
            .unwrap()
            .sync_with_master = false;
        sm.set_override(Some("MON_1"), Some(4500), None, None, None);
        let (_, r) = sm.resolve_monitor("MON_1", &cfg_indep, now, 0);
        assert_eq!(r.source, OverrideSource::MonitorIndependent);
        sm.return_to_auto();

        // App Rule pause wins.
        sm.foreground = ForegroundContext {
            process_name: Some("Photoshop.exe".to_string()),
            is_fullscreen: false,
        };
        let (_, r) = sm.resolve_monitor("MON_1", &cfg, now, 0);
        assert!(matches!(r.source, OverrideSource::AppRule { .. }));
        sm.foreground = ForegroundContext::default();

        // Fullscreen pause wins (app rules cleared so only the
        // fullscreen check can fire).
        let mut cfg_fs = cfg.clone();
        cfg_fs.app_rules.clear();
        sm.foreground = ForegroundContext {
            process_name: Some("Game.exe".to_string()),
            is_fullscreen: true,
        };
        let (_, r) = sm.resolve_monitor("MON_1", &cfg_fs, now, 0);
        assert!(matches!(r.source, OverrideSource::FullscreenPause { .. }));
        sm.foreground = ForegroundContext::default();

        // Remote-session pause wins (fullscreen cleared above; the app
        // rules in `cfg` do not match Game.exe).
        let mut cfg_rdp = cfg.clone();
        cfg_rdp.general.disable_in_rdp = true;
        sm.presence.remote_session = true;
        let (_, r) = sm.resolve_monitor("MON_1", &cfg_rdp, now, 0);
        assert_eq!(r.source, OverrideSource::RemoteSessionPause);
        sm.presence.remote_session = false;

        // Per-monitor pause wins.
        let (eval, _) = sm.resolve_monitor("MON_1", &cfg, now, 0);
        sm.set_monitor_pause("MON_1", PauseMode::Minutes(30), now, &eval);
        let (_, r) = sm.resolve_monitor("MON_1", &cfg, now, 0);
        assert_eq!(r.source, OverrideSource::MonitorPause);
        sm.monitor_pauses.clear();

        // Global pause wins.
        let (eval, _) = sm.resolve_monitor("MON_1", &cfg, now, 0);
        sm.set_pause(PauseMode::Minutes(30), now, &eval);
        let (_, r) = sm.resolve_monitor("MON_1", &cfg, now, 0);
        assert_eq!(r.source, OverrideSource::ManualPause);
        sm.return_to_auto();

        // SystemExit wins.
        sm.request_exit();
        let (_, r) = sm.resolve_monitor("MON_1", &cfg, now, 0);
        assert_eq!(r.source, OverrideSource::SystemExit);
    }

    #[test]
    fn als_tier_sits_between_idle_dim_and_scheduled() {
        // With no higher tier active ALS wins over Scheduled; dropping
        // the fact (or disabling the mode) returns to Scheduled.
        let cfg = als_auto_config();
        let now = als_night();
        let mut sm = StateMachine::new();
        sm.set_als_reading(10.0, now, cfg.als.smoothing_secs);
        let (_, r) = sm.resolve_monitor("MON_1", &cfg, now, 0);
        assert_eq!(r.source, OverrideSource::AmbientLight);
        sm.clear_als_fact();
        let (_, r) = sm.resolve_monitor("MON_1", &cfg, now, 0);
        assert_eq!(r.source, OverrideSource::Scheduled);
    }

    #[test]
    fn als_skip_auto_apply_and_excluded_leave_alone() {
        let now = als_night();
        // skip_auto_apply: ALS never touches the Monitor.
        let mut cfg = als_auto_config();
        cfg.monitors.get_mut("MON_1").unwrap().skip_auto_apply = true;
        let mut sm = StateMachine::new();
        sm.set_als_reading(10.0, now, cfg.als.smoothing_secs);
        let (_, r) = sm.resolve_monitor("MON_1", &cfg, now, 0);
        assert_eq!(r.source, OverrideSource::SkipAutoApply);

        // Excluded: frozen snapshot immune to ALS readings.
        let mut cfg = als_auto_config();
        cfg.monitors.get_mut("MON_1").unwrap().excluded = true;
        let mut sm = StateMachine::new();
        // First resolution captures the snapshot under Scheduled (no ALS
        // fact yet), then ALS arrives — the hold must not move.
        let (_, first) = sm.resolve_monitor("MON_1", &cfg, now, 0);
        assert_eq!(first.source, OverrideSource::Excluded);
        sm.set_als_reading(1000.0, now + Duration::seconds(1), cfg.als.smoothing_secs);
        let (_, r) = sm.resolve_monitor("MON_1", &cfg, now + Duration::seconds(1), 0);
        assert_eq!(r.source, OverrideSource::Excluded);
        assert_eq!(r.target, first.target);
    }

    #[test]
    fn als_warmth_coupling_reads_als_final_hw_target() {
        let mut cfg = als_auto_config();
        cfg.schedule.couple_warmth_to_backlight = true;
        // Solar noon: schedule night factor ~0, so the ALS hw target
        // (10% -> factor 0.9) dominates the coupled Kelvin.
        let noon = Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0).unwrap();
        let mut sm = StateMachine::new();
        sm.set_als_reading(10.0, noon, cfg.als.smoothing_secs);
        let (_, r) = sm.resolve_monitor("MON_1", &cfg, noon, 0);
        assert_eq!(r.source, OverrideSource::AmbientLight);
        // coupled factor = max(~0, 1 - 10/100) = 0.9 ->
        // kelvin = 6500 + (3200-6500)*0.9 = 3530.
        assert!(
            (r.target.kelvin - 3530.0).abs() < 1e-6,
            "kelvin {}",
            r.target.kelvin
        );
        // Without ALS the scheduled hw (80% -> factor 0.2) gives ~5840K.
        sm.clear_als_fact();
        let (_, r_sched) = sm.resolve_monitor("MON_1", &cfg, noon, 0);
        assert_eq!(r_sched.source, OverrideSource::Scheduled);
        assert!(
            (r_sched.target.kelvin - 5840.0).abs() < 1e-6,
            "scheduled kelvin {}",
            r_sched.target.kelvin
        );
    }

    #[test]
    fn als_block_ddc_folds_hw_into_software_brightness() {
        let mut cfg = als_auto_config();
        cfg.monitors.get_mut("MON_1").unwrap().block_ddcci = true;
        let now = als_night();
        let mut sm = StateMachine::new();
        sm.set_als_reading(10.0, now, cfg.als.smoothing_secs);
        let (_, r) = sm.resolve_monitor("MON_1", &cfg, now, 0);
        assert_eq!(r.source, OverrideSource::AmbientLight);
        // hw 10 folds: sw = 1.0 * 0.10 = 0.10, then +10pt brightness
        // offset? No — fold happens on the resolved target (sw already
        // offset-adjusted to 1.0); MON_1 has brightness_offset 0.
        assert_eq!(r.target.hw_brightness, None);
        assert!((r.target.sw_brightness - 0.10).abs() < 1e-6);
    }

    #[test]
    fn als_software_only_substitution_when_hw_unmanaged() {
        let mut cfg = als_auto_config();
        cfg.schedule.schedule_hardware_brightness = false;
        let now = als_night();
        let mut sm = StateMachine::new();
        sm.set_als_reading(10.0, now, cfg.als.smoothing_secs);
        let (_, r) = sm.resolve_monitor("MON_1", &cfg, now, 0);
        assert_eq!(r.source, OverrideSource::AmbientLight);
        assert_eq!(r.target.hw_brightness, None);
        // ALS 10% substitutes as software brightness (10% floor).
        assert!((r.target.sw_brightness - 0.10).abs() < 1e-6);

        // MON_2 carries brightness_offset +10: the offset shifts the
        // substituted software percent like any other brightness target.
        cfg.monitors.get_mut("MON_2").unwrap().als_enabled = true;
        let (_, r2) = sm.resolve_monitor("MON_2", &cfg, now, 0);
        assert_eq!(r2.source, OverrideSource::AmbientLight);
        assert!((r2.target.sw_brightness - 0.20).abs() < 1e-6);
    }
}
