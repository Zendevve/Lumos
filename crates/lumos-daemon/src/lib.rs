#![forbid(unsafe_code)]

//! Lumos background coordinator (`--daemon`).
//!
//! Owns the scheduler loop, Win32 event hooks, display HAL workers, and
//! Named Pipe JSON-RPC server without creating any GPU/GPUI context or using `unsafe`.

pub mod coordinator;
pub mod hardware;
pub mod patch;
pub mod smart_light;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::time::Duration;

use lumos_core::config::{AlsMode, ConfigError, LumosConfig};
use lumos_core::ipc::{DaemonEvent, IPC_PIPE_NAME};
use lumos_display::{DisplayBackend, create_system_backend_with_config};
use lumos_win32::host::{Win32HostHandle, Win32HostOptions};
use lumos_win32::pipe::{IncomingRpc, PipeServer};
use lumos_win32::{
    ConsoleCtrlEvent, DAEMON_MUTEX_NAME, SingleInstanceMutex, Win32Error,
    enable_per_monitor_dpi_awareness, install_console_ctrl_handler, local_utc_offset_seconds,
};
use thiserror::Error;
use tokio::sync::{Notify, broadcast, mpsc, watch};
use tracing::{info, warn};

use crate::coordinator::Coordinator;

#[derive(Debug, Error)]
pub enum DaemonError {
    #[error("another Lumos daemon instance is already running")]
    AlreadyRunning,
    #[error("configuration error: {0}")]
    Config(#[from] ConfigError),
    #[error("daemon runtime error: {0}")]
    Runtime(String),
    #[error("Win32 integration failed: {0}")]
    Win32(#[from] Win32Error),
    #[error("display backend failed: {0}")]
    Display(#[from] lumos_display::DisplayError),
}

/// Configuration options for starting the Lumos daemon coordinator.
#[derive(Clone)]
pub struct DaemonOptions {
    pub config_path: PathBuf,
    pub pipe_name: String,
    pub mutex_name: Option<String>,
    pub enable_power_window: bool,
    pub enable_tray: bool,
    pub enable_hotkeys: bool,
    pub enable_window_watch: bool,
    pub enable_console_ctrl: bool,
    pub sync_autostart: bool,
    pub install_panic_hook: bool,
    pub utc_offset_fn: Arc<dyn Fn() -> i32 + Send + Sync>,
    /// Software monitor-power broadcast override (#69); `None` uses the
    /// production `SC_MONITORPOWER` broadcast. Tests inject a counter here.
    pub monitor_power_off_signal: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Last-input idle duration source (#77); production is the win32
    /// `GetLastInputInfo` wrapper. `None` (query failed) never dims.
    pub last_input_fn: Arc<dyn Fn() -> Option<Duration> + Send + Sync>,
    /// Remote-session flag source (#77); production is the win32
    /// `SM_REMOTESESSION` wrapper.
    pub remote_session_fn: Arc<dyn Fn() -> bool + Send + Sync>,
    /// Media-playback blocker fact (#77). Production v1 passes `false`
    /// (fullscreen-only detection; see `lumos_win32::presence`).
    pub media_playing_fn: Arc<dyn Fn() -> bool + Send + Sync>,
    /// Smart-lighting transport factory (#89): `None` in production uses
    /// the reqwest HTTP transport; tests inject a mock. The worker is
    /// spawned only while `[smart_lighting] enabled` is true.
    pub smart_light_transport_fn:
        Option<Arc<dyn Fn() -> Arc<dyn crate::smart_light::SmartTransport> + Send + Sync>>,
    /// Smart-lighting wall clock (#89): production is `Utc::now`; tests
    /// inject a fixed/advancing clock for deterministic status stamps.
    pub smart_light_now_fn: Arc<dyn Fn() -> chrono::DateTime<chrono::Utc> + Send + Sync>,
    /// Wall clock for schedule evaluation and reconcile (#83-class
    /// flake fix): production is `lumos_display::guard::utc_now`; tests
    /// inject a fixed instant so schedule-derived kelvin assertions do
    /// not depend on the runner's real time of day.
    pub now_fn: Arc<dyn Fn() -> chrono::DateTime<chrono::Utc> + Send + Sync>,
    /// Latest raw lux fact published by the ALS producer (#86): `Some`
    /// sample = sensor reading, `None` = no sensor. The default is an
    /// empty, sender-less channel: the production run path spawns the
    /// real `lumos_win32::light_sensor` producer lazily, only when the
    /// loaded config enables `als.mode = display/auto` (see
    /// `production_als_rx`); tests inject their own live channel. The
    /// coordinator copies each new sample into the state machine on its
    /// reconcile cadence — no sensor/COM/WinRT types leak past the
    /// plain sample fact.
    pub als_lux_rx: lumos_win32::light_sensor::AlsLuxChannel,
}

impl Default for DaemonOptions {
    fn default() -> Self {
        Self {
            config_path: default_config_path(),
            pipe_name: IPC_PIPE_NAME.to_string(),
            mutex_name: Some(DAEMON_MUTEX_NAME.to_string()),
            enable_power_window: true,
            enable_tray: true,
            enable_hotkeys: true,
            enable_window_watch: true,
            enable_console_ctrl: true,
            sync_autostart: true,
            install_panic_hook: true,
            utc_offset_fn: Arc::new(local_utc_offset_seconds),
            monitor_power_off_signal: None,
            last_input_fn: Arc::new(lumos_win32::presence::last_input_idle),
            remote_session_fn: Arc::new(lumos_win32::presence::is_remote_session),
            media_playing_fn: Arc::new(|| false),
            smart_light_transport_fn: None,
            smart_light_now_fn: Arc::new(chrono::Utc::now),
            now_fn: Arc::new(lumos_display::guard::utc_now),
            // Sender-less empty channel: constructing default options
            // (every test, every `als.mode = off` run) spawns no sensor
            // thread. The production run path replaces this lazily via
            // `production_als_rx` when the loaded mode asks for it.
            als_lux_rx: watch::channel(None).1,
        }
    }
}

/// Resolves the daemon configuration path through the pure portable
/// resolver (`lumos_core::config_path`): `LUMOS_CONFIG_PATH` override >
/// exe-local `lumos.toml` when present > `%APPDATA%\Lumos\config.toml`
/// chain. Gathers the real env/exe/filesystem facts; with nothing set the
/// result is byte-identical to the historical AppData default.
pub fn default_config_path() -> PathBuf {
    use lumos_core::config_path::{
        CONFIG_PATH_ENV_VAR, ConfigPathFacts, PORTABLE_CONFIG_FILE_NAME, resolve_config_path,
    };

    let env_override = std::env::var_os(CONFIG_PATH_ENV_VAR).map(PathBuf::from);
    let env_override_is_dir = env_override.as_ref().is_some_and(|p| p.is_dir());
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    let exe_local_present = exe_dir
        .as_ref()
        .is_some_and(|dir| dir.join(PORTABLE_CONFIG_FILE_NAME).is_file());
    let appdata = std::env::var_os("APPDATA").map(PathBuf::from);
    let userprofile = std::env::var_os("USERPROFILE").map(PathBuf::from);

    resolve_config_path(ConfigPathFacts {
        env_override: env_override.as_deref(),
        env_override_is_dir,
        exe_dir: exe_dir.as_deref(),
        exe_local_present,
        appdata: appdata.as_deref(),
        userprofile: userprofile.as_deref(),
    })
}

/// Starts the Lumos background daemon with default production options.
pub fn run_daemon() -> Result<(), DaemonError> {
    run_daemon_with_options(DaemonOptions::default())
}

/// Starts the Lumos background daemon using `options` and the native system display backend.
pub fn run_daemon_with_options(options: DaemonOptions) -> Result<(), DaemonError> {
    enable_per_monitor_dpi_awareness();
    let _instance_mutex = acquire_instance_mutex(options.mutex_name.as_deref())?;
    let config = load_and_bootstrap_config(&options)?;
    let backend: Arc<dyn DisplayBackend> =
        Arc::from(create_system_backend_with_config(config.ddcci.clone())?);
    run_daemon_with_loaded(options, config, backend, _instance_mutex)
}

/// Starts the daemon using an explicit [`DisplayBackend`] (used in integration tests).
pub fn run_daemon_with_backend(
    options: DaemonOptions,
    backend: Arc<dyn DisplayBackend>,
) -> Result<(), DaemonError> {
    let instance_mutex = acquire_instance_mutex(options.mutex_name.as_deref())?;
    let config = load_and_bootstrap_config(&options)?;
    backend.update_ddcci_config(config.ddcci.clone());
    run_daemon_with_loaded(options, config, backend, instance_mutex)
}

fn acquire_instance_mutex(
    mutex_name: Option<&str>,
) -> Result<Option<SingleInstanceMutex>, DaemonError> {
    let Some(name) = mutex_name else {
        return Ok(None);
    };
    match SingleInstanceMutex::acquire(name) {
        Ok(guard) => Ok(Some(guard)),
        Err(Win32Error::AlreadyRunning(_)) => Err(DaemonError::AlreadyRunning),
        Err(err) => Err(DaemonError::Win32(err)),
    }
}

fn load_and_bootstrap_config(options: &DaemonOptions) -> Result<LumosConfig, DaemonError> {
    let existed = options.config_path.exists();
    let config = LumosConfig::load_or_default(&options.config_path)?;
    if !existed && let Err(err) = config.save_atomic(&options.config_path) {
        warn!(
            path = %options.config_path.display(),
            error = %err,
            "Failed persisting initial default config.toml; continuing with in-memory defaults"
        );
    }
    if options.sync_autostart
        && let Err(err) = lumos_win32::autostart::sync_autostart(config.general.autostart)
    {
        warn!(error = %err, "Failed synchronizing HKCU Run autostart key");
    }
    Ok(config)
}

/// Production ALS wiring (#86): the Win32 sensor producer spawns
/// lazily in the production run path — only when the loaded config
/// mode is `display`/`auto` AND the caller left the default empty
/// channel. `has_changed` errs exactly when every sender has been
/// dropped (the sender-less default); an injected test channel with
/// a live sender resolves Ok and is kept untouched, and `off` never
/// spawns a thread.
fn production_als_rx(
    rx: lumos_win32::light_sensor::AlsLuxChannel,
    mode: AlsMode,
) -> lumos_win32::light_sensor::AlsLuxChannel {
    production_als_rx_with(rx, mode, lumos_win32::light_sensor::spawn_light_sensor)
}

/// `production_als_rx` with the spawn step as a seam for tests.
fn production_als_rx_with(
    rx: lumos_win32::light_sensor::AlsLuxChannel,
    mode: AlsMode,
    spawn: fn() -> lumos_win32::light_sensor::AlsLuxChannel,
) -> lumos_win32::light_sensor::AlsLuxChannel {
    if mode == AlsMode::Off {
        return rx;
    }
    // `has_changed` errs exactly when every sender has been dropped:
    // the sender-less default. A live injected sender resolves Ok.
    if rx.has_changed().is_err() {
        spawn()
    } else {
        rx
    }
}

fn run_daemon_with_loaded(
    mut options: DaemonOptions,
    config: LumosConfig,
    backend: Arc<dyn DisplayBackend>,
    _instance_mutex: Option<SingleInstanceMutex>,
) -> Result<(), DaemonError> {
    options.als_lux_rx = production_als_rx(options.als_lux_rx.clone(), config.als.mode);
    let _panic_guard = if options.install_panic_hook {
        Some(PanicResetGuard::install(Arc::downgrade(&backend)))
    } else {
        None
    };

    let mut drop_reset_guard = ResetOnDropGuard::new(Arc::clone(&backend));

    let shutdown_done = Arc::new((Mutex::new(false), Condvar::new()));
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| DaemonError::Runtime(format!("failed creating Tokio runtime: {e}")))?;

    let result = rt.block_on(async move {
        let pipe_server = PipeServer::bind(&options.pipe_name)?;
        let (rpc_tx, rpc_rx) = mpsc::channel::<IncomingRpc>(64);
        let (events_tx, _) = broadcast::channel::<DaemonEvent>(64);
        let (shutdown_watch_tx, shutdown_watch_rx) = watch::channel(false);
        let shutdown_notify = Arc::new(Notify::new());

        let _ctrl_guard = if options.enable_console_ctrl {
            let n = Arc::clone(&shutdown_notify);
            let done_pair = Arc::clone(&shutdown_done);
            match install_console_ctrl_handler(move |ev| {
                n.notify_one();
                if ev == ConsoleCtrlEvent::Close {
                    // Windows terminates the process immediately once HandlerRoutine returns
                    // for CTRL_CLOSE/LOGOFF/SHUTDOWN; wait briefly for neutral gamma restore.
                    let (lock, cvar) = &*done_pair;
                    if let Ok(guard) = lock.lock() {
                        let _ = cvar.wait_timeout_while(
                            guard,
                            Duration::from_millis(2500),
                            |finished| !*finished,
                        );
                    }
                }
            }) {
                Ok(g) => Some(g),
                Err(err) => {
                    warn!(error = %err, "Failed installing console ctrl handler");
                    None
                }
            }
        } else {
            None
        };
        // Declared right after `_ctrl_guard` so reverse drop order signals completion
        // before `WinConsoleCtrlGuard::drop` calls `SetConsoleCtrlHandler(..., false)`.
        let _signal_done_guard = SignalDoneOnDrop(Arc::clone(&shutdown_done));

        let (win32_tx, win32_rx) = mpsc::unbounded_channel();
        let needs_win32_host = options.enable_power_window
            || options.enable_tray
            || options.enable_hotkeys
            || options.enable_window_watch;

        let win32_host = if needs_win32_host {
            let host_opts = Win32HostOptions {
                enable_power_window: options.enable_power_window,
                enable_tray: options.enable_tray,
                enable_hotkeys: options.enable_hotkeys,
                enable_window_watch: options.enable_window_watch,
                hotkeys: config.hotkeys.clone(),
                ..Win32HostOptions::default()
            };
            Some(Win32HostHandle::spawn(host_opts, win32_tx)?)
        } else {
            None
        };

        let pipe_events_tx = events_tx.clone();
        let pipe_handle = tokio::spawn(async move {
            if let Err(err) = pipe_server
                .run(rpc_tx, pipe_events_tx, shutdown_watch_rx)
                .await
            {
                warn!(error = %err, "Named pipe IPC server exited with error");
            }
        });

        info!(
            pipe_name = %options.pipe_name,
            config_path = %options.config_path.display(),
            "Lumos daemon started"
        );

        let coordinator = Coordinator::initialize(
            options,
            config,
            Arc::clone(&backend),
            win32_host,
            win32_rx,
            rpc_rx,
            events_tx,
            shutdown_watch_tx,
            shutdown_notify,
        )
        .await;

        coordinator.run().await;
        let _ = pipe_handle.await;
        // ALS producer (#86): release the sensor subscription and COM
        // apartment before the runtime tears down (no-op off Windows or
        // when the producer never started).
        lumos_win32::light_sensor::shutdown_light_sensor();

        Ok::<(), DaemonError>(())
    });

    if result.is_ok() {
        drop_reset_guard.disarm();
    }
    result
}

struct SignalDoneOnDrop(Arc<(Mutex<bool>, Condvar)>);

impl Drop for SignalDoneOnDrop {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.0;
        let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        *guard = true;
        cvar.notify_all();
    }
}

struct ResetOnDropGuard {
    backend: Option<Arc<dyn DisplayBackend>>,
}

impl ResetOnDropGuard {
    fn new(backend: Arc<dyn DisplayBackend>) -> Self {
        Self {
            backend: Some(backend),
        }
    }

    fn disarm(&mut self) {
        self.backend = None;
    }
}

impl Drop for ResetOnDropGuard {
    fn drop(&mut self) {
        if let Some(backend) = self.backend.take() {
            let _ = backend.reset_all();
        }
    }
}

static PANIC_RESET_BACKEND: OnceLock<Mutex<Option<Weak<dyn DisplayBackend>>>> = OnceLock::new();
static PANIC_HOOK_INSTALLED: OnceLock<()> = OnceLock::new();

struct PanicResetGuard;

impl PanicResetGuard {
    fn install(backend: Weak<dyn DisplayBackend>) -> Self {
        let slot = PANIC_RESET_BACKEND.get_or_init(|| Mutex::new(None));
        *slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(backend);

        PANIC_HOOK_INSTALLED.get_or_init(|| {
            let prev = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                if let Some(slot) = PANIC_RESET_BACKEND.get()
                    && let Ok(guard) = slot.lock()
                    && let Some(weak) = guard.as_ref()
                    && let Some(backend) = weak.upgrade()
                {
                    let _ = backend.reset_all();
                }
                prev(info);
            }));
        });

        Self
    }
}

impl Drop for PanicResetGuard {
    fn drop(&mut self) {
        if let Some(slot) = PANIC_RESET_BACKEND.get()
            && let Ok(mut guard) = slot.lock()
        {
            *guard = None;
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use lumos_core::color::{GammaRamp, build_gamma_ramp, kelvin_to_rgb};
    use lumos_core::ipc::{
        ApplyProfileParams, DaemonEvent, LumosCommand, PauseMode, SetOverrideParams,
        SetPauseParams, UpdateConfigParams,
    };
    use lumos_core::state::OverrideSource;
    use lumos_display::{MockDisplayBackend, MonitorId, MonitorInfo, RectI32};
    use lumos_win32::pipe::{PipeClient, PipeMessage, send_command_sync};

    use super::*;

    static TEST_DAEMON_SEQ: AtomicU64 = AtomicU64::new(0);

    fn unique_tag(prefix: &str) -> (PathBuf, String, String) {
        let seq = TEST_DAEMON_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("lumos_daemon_test_{prefix}_{pid}_{seq}"));
        let _ = std::fs::create_dir_all(&dir);
        let cfg_path = dir.join("config.toml");
        let pipe = format!(r"\\.\pipe\lumos_daemon_test_{prefix}_{pid}_{seq}");
        let mutex = format!(r"Global\LumosDaemonTest_{prefix}_{pid}_{seq}");
        (cfg_path, pipe, mutex)
    }

    fn sample_monitors() -> Vec<MonitorInfo> {
        vec![MonitorInfo {
            id: MonitorId("MOCK_MON_1".to_string()),
            device_name: r"\\.\DISPLAY1".to_string(),
            friendly_name: "Mock Primary".to_string(),
            is_primary: true,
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
        }]
    }

    fn test_options(cfg_path: PathBuf, pipe: String, mutex: String) -> DaemonOptions {
        DaemonOptions {
            config_path: cfg_path,
            pipe_name: pipe,
            mutex_name: Some(mutex),
            enable_power_window: true,
            enable_tray: false,
            enable_hotkeys: false,
            enable_window_watch: false,
            enable_console_ctrl: false,
            sync_autostart: false,
            install_panic_hook: false,
            utc_offset_fn: Arc::new(|| 0),
            monitor_power_off_signal: None,
            ..DaemonOptions::default()
        }
    }

    /// S2 regression: default options carry a sender-less empty ALS
    /// channel — constructing them (every test default, every
    /// `als.mode = off` run) spawns no sensor thread. A sender-less
    /// watch receiver resolves `changed()` with an error immediately;
    /// a live producer would leave it pending.
    #[test]
    fn default_options_als_channel_is_senderless_and_empty() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut rx = DaemonOptions::default().als_lux_rx;
            assert!(rx.borrow().is_none(), "default ALS channel must be empty");
            let changed = tokio::time::timeout(Duration::from_millis(50), rx.changed()).await;
            assert!(
                matches!(changed, Ok(Err(_))),
                "default ALS channel must be sender-less (changed() errors), got pending/other"
            );
        });
    }

    /// S2: the production wiring spawns the sensor producer only for
    /// display/auto modes over the default empty channel; `off` keeps
    /// the sender-less channel and an injected live test channel is
    /// never replaced. The spawn step is a test seam returning a marker
    /// channel, so the assertions are machine-independent (a real
    /// producer on a sensorless machine also ends sender-less).
    #[test]
    fn production_als_rx_gates_on_mode_and_injected_sender() {
        use lumos_core::config::AlsMode;
        use lumos_win32::light_sensor::AlsLuxSample;

        fn marker_spawn() -> lumos_win32::light_sensor::AlsLuxChannel {
            let (tx, rx) = watch::channel(Some(AlsLuxSample { lux: 777.0, seq: 7 }));
            std::mem::forget(tx);
            rx
        }
        fn empty_channel() -> lumos_win32::light_sensor::AlsLuxChannel {
            let (_tx, rx) = watch::channel(None);
            rx
        }
        let is_marker = |rx: &lumos_win32::light_sensor::AlsLuxChannel| {
            rx.borrow().is_some_and(|s| s.lux == 777.0 && s.seq == 7)
        };

        // off: no spawn, sender-less default kept.
        let off_rx = production_als_rx_with(empty_channel(), AlsMode::Off, marker_spawn);
        assert!(!is_marker(&off_rx), "off must not spawn a producer");
        assert!(
            off_rx.has_changed().is_err(),
            "off keeps the sender-less default"
        );

        // display/auto over the default empty channel: spawned.
        for mode in [AlsMode::Display, AlsMode::Auto] {
            let rx = production_als_rx_with(empty_channel(), mode, marker_spawn);
            assert!(is_marker(&rx), "{mode:?} over the empty default must spawn");
        }

        // auto over an injected live channel: kept, never replaced.
        let (tx, injected_rx) = watch::channel(None::<AlsLuxSample>);
        let kept = production_als_rx_with(injected_rx, AlsMode::Auto, marker_spawn);
        assert!(!is_marker(&kept), "injected channel must not be replaced");
        tx.send(Some(AlsLuxSample {
            lux: 4242.0,
            seq: 99,
        }))
        .unwrap();
        assert_eq!(
            kept.borrow().map(|s| s.lux),
            Some(4242.0),
            "injected ALS channel must be kept, not replaced by the producer"
        );
    }

    #[test]
    fn daemon_ipc_animation_debounce_watchdog_and_clean_exit_restore() {
        let (cfg_path, pipe, mutex) = unique_tag("e2e");
        // Configure manual night time always active + 1s watchdog for fast deterministic check
        let mut cfg = LumosConfig::default();
        cfg.schedule.mode = lumos_core::config::ScheduleMode::Manual;
        cfg.schedule.manual_sunrise = "06:30".to_string();
        cfg.schedule.manual_sunset = "06:31".to_string();
        cfg.schedule.day_kelvin = 6500;
        cfg.schedule.night_kelvin = 3400;
        cfg.general.gamma_watchdog_interval_secs = 1;
        cfg.automation.transition_on_pause_ms = 120;
        cfg.save_atomic(&cfg_path).expect("write test config");

        let monitors = sample_monitors();
        let mon = monitors[0].clone();
        let backend = Arc::new(MockDisplayBackend::with_monitors(monitors));
        let backend_thread = Arc::clone(&backend);
        let opts = test_options(cfg_path.clone(), pipe.clone(), mutex);

        let handle = std::thread::spawn(move || run_daemon_with_backend(opts, backend_thread));

        // Wait until pipe server is ready
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut client = loop {
                match PipeClient::connect(&pipe).await {
                    Ok(c) => break c,
                    Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
                }
            };

            let status_resp = client.call(LumosCommand::GetStatus).await.unwrap();
            let status: lumos_core::ipc::DaemonStatus =
                serde_json::from_value(status_resp.result.unwrap()).unwrap();
            assert_eq!(status.monitors.len(), 1);

            // Subscribe on separate connection to verify StateChanged broadcasts
            let mut sub = PipeClient::connect(&pipe).await.unwrap();
            let sub_ack = sub.call(LumosCommand::SubscribeEvents).await.unwrap();
            assert_eq!(
                sub_ack.result,
                Some(serde_json::json!({ "subscribed": true }))
            );

            // Pause 15m -> smooth transition to neutral 6500K, then converges and STOPS 30 Hz timer
            let pause_resp = client
                .call(LumosCommand::SetPause(SetPauseParams {
                    mode: PauseMode::Minutes(15),
                }))
                .await
                .unwrap();
            let pause_status: lumos_core::ipc::DaemonStatus =
                serde_json::from_value(pause_resp.result.unwrap()).unwrap();
            assert_eq!(pause_status.active_source, OverrideSource::ManualPause);
            assert!(pause_status.pause_remaining_secs.unwrap_or(0) > 0);

            // Receive StateChanged event
            let msg = tokio::time::timeout(Duration::from_secs(2), sub.read_message())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert!(matches!(
                msg,
                PipeMessage::Event(DaemonEvent::StateChanged(_))
            ));

            // Wait for 120ms animation to converge, then ensure apply_color_call_count stops climbing
            tokio::time::sleep(Duration::from_millis(260)).await;
            let count_after_converge = backend.apply_color_call_count();
            tokio::time::sleep(Duration::from_millis(150)).await;
            assert_eq!(
                backend.apply_color_call_count(),
                count_after_converge,
                "30 Hz animation timer must stop once converged within epsilon"
            );

            // Return to auto -> resumes schedule
            client.call(LumosCommand::ReturnToAuto).await.unwrap();

            // Rapid slider drags with commit_hardware: false MUST debounce (>= 250ms) into single DDC write
            let hw_before = backend.set_hardware_call_count();
            for pct in [65u8, 62, 58, 55] {
                client
                    .call(LumosCommand::SetOverride(SetOverrideParams {
                        monitor_id: Some(mon.id.0.clone()),
                        kelvin: Some(3600),
                        sw_brightness: Some(1.0),
                        hw_brightness: Some(pct),
                        commit_hardware: false,
                    }))
                    .await
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
            assert_eq!(
                backend.set_hardware_call_count(),
                hw_before,
                "rapid slider drags must not issue DDC/CI writes before 250ms debounce"
            );

            tokio::time::sleep(Duration::from_millis(350)).await;
            assert_eq!(backend.set_hardware_call_count(), hw_before + 1);
            assert_eq!(backend.read_hardware_brightness(&mon).unwrap(), 55);

            // Apply built-in profile
            let prof_resp = client
                .call(LumosCommand::ApplyProfile(ApplyProfileParams {
                    name: "reading".to_string(),
                }))
                .await
                .unwrap();
            let prof_status: lumos_core::ipc::DaemonStatus =
                serde_json::from_value(prof_resp.result.unwrap()).unwrap();
            assert_eq!(
                prof_status.active_source,
                OverrideSource::ManualProfile {
                    name: "reading".to_owned()
                }
            );
            tokio::time::sleep(Duration::from_millis(480)).await;

            // Watchdog test: corrupt gamma ramp to neutral and confirm 1s watchdog restores reading 4100K LUT
            let expected_reading = build_gamma_ramp(kelvin_to_rgb(4100.0), 0.9, false).ramp;
            backend.corrupt_gamma_ramp(&mon.id, GammaRamp::neutral());
            tokio::time::sleep(Duration::from_millis(1300)).await;
            let restored = backend.read_gamma_ramp(&mon).unwrap();
            assert_eq!(restored, expected_reading);

            // Update config atomically and verify persisted on disk
            let patch_resp = client
                .call(LumosCommand::UpdateConfig(UpdateConfigParams {
                    patch: serde_json::json!({
                        "schedule": { "night_kelvin": 2900 }
                    }),
                }))
                .await
                .unwrap();
            assert!(patch_resp.error.is_none());
            let disk_cfg = LumosConfig::load_from_path(&cfg_path).unwrap();
            assert_eq!(disk_cfg.schedule.night_kelvin, 2900);
        });

        // Synchronous CLI shutdown must receive clean response and restore neutral 6500K gamma
        let shut = send_command_sync(&pipe, LumosCommand::Shutdown, Duration::from_secs(2))
            .expect("sync shutdown command");
        assert_eq!(
            shut.result,
            Some(serde_json::json!({ "shutting_down": true }))
        );

        handle
            .join()
            .expect("daemon thread")
            .expect("daemon clean exit");

        let final_ramp = backend.read_gamma_ramp(&mon).unwrap();
        assert_eq!(final_ramp, GammaRamp::neutral());

        let _ = std::fs::remove_dir_all(cfg_path.parent().unwrap());
    }

    #[test]
    fn second_daemon_instance_fails_cleanly_on_single_instance_mutex() {
        let (cfg_path, pipe, mutex) = unique_tag("single");
        let _existing = SingleInstanceMutex::acquire(&mutex).expect("hold mutex");
        let opts = test_options(cfg_path.clone(), pipe, mutex);
        let backend = Arc::new(MockDisplayBackend::with_monitors(sample_monitors()));

        let err = run_daemon_with_backend(opts, backend).unwrap_err();
        assert!(matches!(err, DaemonError::AlreadyRunning));

        let _ = std::fs::remove_dir_all(cfg_path.parent().unwrap());
    }

    #[test]
    fn panic_hook_restores_neutral_gamma_in_isolated_process() {
        let exe = std::env::current_exe().expect("current test exe");
        let output = std::process::Command::new(exe)
            .args([
                "--exact",
                "tests::panic_hook_child_helper",
                "--ignored",
                "--nocapture",
            ])
            .output()
            .expect("spawn child panic test");
        assert!(
            output.status.success(),
            "child panic hook test failed: stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    #[ignore = "child-only helper invoked by panic_hook_restores_neutral_gamma_in_isolated_process"]
    fn panic_hook_child_helper() {
        let monitors = sample_monitors();
        let mon = monitors[0].clone();
        let backend: Arc<dyn DisplayBackend> =
            Arc::new(MockDisplayBackend::with_monitors(monitors));
        let _guard = PanicResetGuard::install(Arc::downgrade(&backend));

        backend
            .apply_color(
                &mon,
                &lumos_display::DisplayCommand {
                    rgb_multiplier: kelvin_to_rgb(3400.0),
                    software_brightness: 0.9,
                    hardware_brightness: None,
                },
            )
            .unwrap();
        assert_ne!(backend.read_gamma_ramp(&mon).unwrap(), GammaRamp::neutral());

        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            panic!("simulated daemon panic");
        }));
        assert!(panicked.is_err());
        assert_eq!(backend.read_gamma_ramp(&mon).unwrap(), GammaRamp::neutral());
    }
}
