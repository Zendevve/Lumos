//! Ambient Light Sensor (ALS) producer for FR-18 (#86): owns the Windows
//! light sensor (`Windows.Devices.Sensors.LightSensor`) on a dedicated
//! STA thread with its own COM apartment and message pump, and publishes
//! the latest raw lux reading on a `watch` channel as a plain
//! `Option<f64>` fact — `None` means "no sensor".
//!
//! No WinRT/COM/sensor types leak into `lumos-core` or `lumos-daemon`:
//! consumers only ever see the plain lux fact. Sensorless machines behave
//! exactly as today — the producer logs one structured warning and
//! publishes `None` forever, never panics.
//!
//! The sensor object is created and its `ReadingChanged` handler
//! registered on the dedicated thread; WinRT delivers sensor callbacks
//! through COM marshaling onto that thread's apartment, which is why the
//! thread must pump messages (`PeekMessageW`/`DispatchMessageW`) for the
//! lifetime of the subscription. Shutdown is signalled through a named
//! event plus `WM_QUIT` posted to the thread's message queue.

use tokio::sync::watch;

/// One raw lux reading with its producer sequence number. The daemon
/// consumer keys freshness on `seq`, not on the lux value: a steady room
/// republishes the same lux with a fresh sequence, which must re-stamp
/// the fact's `sampled_at`, while a silent producer (no new sequence)
/// still goes stale after `als.stale_secs`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AlsLuxSample {
    pub lux: f64,
    pub seq: u64,
}

/// Channel element published by the ALS producer: the newest accepted raw
/// lux reading, or `None` when no sensor is present (probe failure,
/// `GetDefault` error, or a producer that never started).
pub type AlsLuxChannel = watch::Receiver<Option<AlsLuxSample>>;

/// Human-readable sensor source label reported in `DaemonStatus.als` /
/// `DiagnosticsReport` once a reading has actually been published.
pub const ALS_SENSOR_SOURCE: &str = "windows_light_sensor";

/// Spawns the ALS producer (once per process) and returns the receiving
/// end of the lux channel. Always succeeds: probe failure or absence
/// publishes `None` (one structured warning) and the channel simply never
/// carries a reading — callers treat that as "no sensor".
#[must_use]
pub fn spawn_light_sensor() -> AlsLuxChannel {
    #[cfg(windows)]
    {
        win::spawn()
    }
    #[cfg(not(windows))]
    {
        // No sensor backend exists off Windows: a closed channel reads
        // as "no sensor".
        watch::channel(None).1
    }
}

/// Signals the ALS producer thread to exit (named event + `WM_QUIT`).
/// Idempotent and safe on non-Windows builds (no-op). The daemon calls
/// this during orderly shutdown so the sensor subscription and COM
/// apartment are released before process exit.
pub fn shutdown_light_sensor() {
    #[cfg(windows)]
    {
        win::shutdown();
    }
    #[cfg(not(windows))]
    {}
}

/// Decodes one raw lux sample from the sensor: non-finite or
/// non-positive readings are absent facts (`None`), never a panic or a
/// zero — matching `lumos_core::als::apply_sample`'s acceptance rule.
#[must_use]
pub fn decode_lux(lux: f32) -> Option<f64> {
    let lux = f64::from(lux);
    (lux.is_finite() && lux > 0.0).then_some(lux)
}

#[cfg(windows)]
mod win {
    use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
    use std::sync::{Mutex, OnceLock};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    use tokio::sync::watch;
    use tracing::{debug, warn};
    use windows::Devices::Sensors::{
        LightSensor, LightSensorReading, LightSensorReadingChangedEventArgs,
    };
    use windows::Foundation::TypedEventHandler;
    use windows::Win32::Foundation::{
        CloseHandle, HANDLE, LPARAM, S_FALSE, S_OK, WAIT_OBJECT_0, WPARAM,
    };
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
    use windows::Win32::System::Threading::{
        CreateEventW, EVENT_MODIFY_STATE, GetCurrentThreadId, OpenEventW,
        SYNCHRONIZATION_SYNCHRONIZE, SetEvent, WaitForSingleObject,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, PostThreadMessageW, WM_QUIT,
    };
    use windows::core::h;

    use super::{AlsLuxChannel, AlsLuxSample, decode_lux};

    /// Sensor report interval floor (ms): the WinRT light sensor's minimum
    /// report interval is hardware-defined (often ~16-200 ms); we clamp to
    /// at least 100 ms so a fast sensor cannot flood the channel — the
    /// core EMA smooths on elapsed time anyway, so denser samples buy
    /// nothing.
    const MIN_REPORT_INTERVAL_MS: u32 = 100;
    /// Idle pump cadence: `WaitForSingleObject` bounds the spin between
    /// message-queue drains while no sensor event arrives.
    const PUMP_POLL_MS: u32 = 500;
    /// Bound on waiting for the sensor thread to report its OS tid at
    /// spawn; on timeout shutdown degrades to join-only (the event still
    /// stops the pump).
    const TID_HANDOFF_TIMEOUT: Duration = Duration::from_secs(5);

    /// Named shutdown event shared by [`shutdown`] and the producer's
    /// pump loop, so signalling does not require holding the producer.
    static SHUTDOWN_EVENT_NAME: &windows::core::HSTRING = h!("Local\\LumosAlsShutdown");

    /// Process-wide producer state. The sensor subscription is a
    /// process-lifetime resource (the daemon is the only consumer), so
    /// the producer is created once via [`OnceLock`] and intentionally
    /// leaked: its `Drop` would race process exit anyway, and the
    /// explicit [`shutdown`] covers orderly daemon teardown.
    ///
    /// The shutdown event is opened by name inside [`Producer::stop`]
    /// rather than stored: `HANDLE` is a raw pointer and is neither
    /// `Send` nor `Sync`, so it cannot live inside this `Sync` static.
    struct Producer {
        /// OS thread id of the sensor thread (0 until the tid handoff
        /// completes) — target for `PostThreadMessageW(WM_QUIT)`.
        thread_id: AtomicU32,
        /// Join handle of the sensor thread, taken by [`Producer::stop`].
        join: Mutex<Option<JoinHandle<()>>>,
        /// Receiving end of the lux channel; `spawn` hands out clones.
        rx: AlsLuxChannel,
    }

    static PRODUCER: OnceLock<Producer> = OnceLock::new();

    impl Producer {
        /// Builds the channel, spawns the sensor thread, and performs the
        /// tid handoff. Every failure path degrades to "no sensor": the
        /// channel stays at its initial `None`.
        fn new() -> Self {
            let (tx, rx) = watch::channel(None::<AlsLuxSample>);

            // The named event must exist before the thread starts so
            // `shutdown()` can always signal it.
            let shutdown_event = unsafe {
                // SAFETY: null security attributes -> default DACL; the
                // name is a valid wide string literal.
                CreateEventW(None, true, false, SHUTDOWN_EVENT_NAME)
            };
            let shutdown_event = match shutdown_event {
                Ok(handle) => handle,
                Err(err) => {
                    warn!(error = %err, "ALS: CreateEventW failed; sensor producer disabled");
                    return Self {
                        thread_id: AtomicU32::new(0),
                        join: Mutex::new(None),
                        rx,
                    };
                }
            };

            // The thread publishes its OS tid through this channel as its
            // first action so `stop()` can post `WM_QUIT` to its queue.
            let (tid_tx, tid_rx) = std::sync::mpsc::channel::<u32>();
            let tx_for_thread = tx.clone();
            let join = match thread::Builder::new()
                .name("lumos-als-sensor".to_string())
                .spawn(move || run_sensor_thread(tx_for_thread, tid_tx))
            {
                Ok(handle) => handle,
                Err(err) => {
                    warn!(error = %err, "ALS: failed to spawn sensor thread; no sensor");
                    // SAFETY: close the event we created; no thread uses it.
                    unsafe {
                        let _ = CloseHandle(shutdown_event);
                    }
                    return Self {
                        thread_id: AtomicU32::new(0),
                        join: Mutex::new(None),
                        rx,
                    };
                }
            };

            // The tid send is the thread's first statement, so the
            // handoff cannot block meaningfully; a timeout only degrades
            // shutdown signalling to join-only.
            let tid = tid_rx.recv_timeout(TID_HANDOFF_TIMEOUT).unwrap_or(0);
            Self {
                thread_id: AtomicU32::new(tid),
                join: Mutex::new(Some(join)),
                rx,
            }
        }

        /// Signals the pump loop and joins the thread. Idempotent; when
        /// event creation failed at spawn there is no thread to stop.
        fn stop(&self) {
            // Open the named event by name: `SetEvent` on it is the
            // shutdown signal the pump polls. `OpenEventW` failing means
            // the event never existed (spawn failure path) or the name is
            // gone — either way only the WM_QUIT post and join remain.
            // SAFETY: `OpenEventW` with a valid name and access mask has
            // no preconditions; the returned handle is closed below.
            let event = unsafe {
                OpenEventW(
                    EVENT_MODIFY_STATE | SYNCHRONIZATION_SYNCHRONIZE,
                    false,
                    SHUTDOWN_EVENT_NAME,
                )
            };
            if let Ok(event) = event {
                // SAFETY: `event` is a valid opened handle.
                unsafe {
                    let _ = SetEvent(event);
                    let _ = CloseHandle(event);
                }
            }
            // SAFETY: posting WM_QUIT to a possibly-dead thread simply
            // fails; the join below still reaps the thread.
            unsafe {
                let tid = self.thread_id.load(Ordering::Acquire);
                if tid != 0 {
                    let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
                }
            }
            if let Some(join) = self
                .join
                .lock()
                .expect("als producer join lock poisoned")
                .take()
            {
                let _ = join.join();
            }
        }
    }

    /// Spawns the dedicated STA sensor thread (once per process) and
    /// returns a receiving end of the lux channel. The sender lives on
    /// the sensor thread; when it exits the channel closes and the last
    /// published value stays readable.
    pub fn spawn() -> AlsLuxChannel {
        PRODUCER.get_or_init(Producer::new).rx.clone()
    }

    /// Signals the producer thread to exit. Idempotent; a no-op when the
    /// producer never started.
    pub fn shutdown() {
        if let Some(producer) = PRODUCER.get() {
            producer.stop();
        }
    }

    /// Reads one lux value out of a [`LightSensorReading`], applying the
    /// same absent-fact rule as [`decode_lux`].
    fn reading_lux(reading: &LightSensorReading) -> Option<f64> {
        match reading.IlluminanceInLux() {
            Ok(lux) => decode_lux(lux),
            Err(err) => {
                debug!(error = %err, "ALS: IlluminanceInLux failed; ignoring reading");
                None
            }
        }
    }

    /// Dedicated STA thread body: COM apartment -> `LightSensor::GetDefault`
    /// probe -> `ReadingChanged` subscription -> initial reading ->
    /// message pump until shutdown. Every failure path leaves the channel
    /// at `None` — one structured warning, never a panic.
    fn run_sensor_thread(
        tx: watch::Sender<Option<AlsLuxSample>>,
        tid_tx: std::sync::mpsc::Sender<u32>,
    ) {
        // SAFETY: `GetCurrentThreadId` has no preconditions.
        let tid = unsafe { GetCurrentThreadId() };
        let _ = tid_tx.send(tid);

        let Some(_com) = ComGuard::init() else {
            return;
        };

        let sensor = match LightSensor::GetDefault() {
            Ok(sensor) => sensor,
            Err(err) => {
                warn!(error = %err, "ALS: no light sensor present; ambient light disabled");
                return;
            }
        };
        debug!("ALS: light sensor acquired");

        // Event-driven delivery: publish each accepted reading. The
        // handler captures only the watch sender (`Send`); WinRT marshals
        // invocations onto this STA thread's message queue. Every
        // accepted reading carries the next sequence number, so a steady
        // room's repeated identical lux still reads as a fresh sample
        // to the consumer (#86).
        let seq = std::sync::Arc::new(AtomicU64::new(0));
        let tx_handler = tx.clone();
        let seq_handler = std::sync::Arc::clone(&seq);
        let handler = TypedEventHandler::new(
            move |_sender: windows::core::Ref<LightSensor>,
                  args: windows::core::Ref<LightSensorReadingChangedEventArgs>|
                  -> windows::core::Result<()> {
                let reading = args.unwrap().Reading()?;
                if let Some(lux) = reading_lux(&reading) {
                    let sample = AlsLuxSample {
                        lux,
                        seq: seq_handler.fetch_add(1, Ordering::Relaxed),
                    };
                    // `send_replace` never blocks and keeps only the
                    // latest value — exactly the "latest fact" contract.
                    tx_handler.send_replace(Some(sample));
                }
                Ok(())
            },
        );
        let registration = match sensor.ReadingChanged(&handler) {
            Ok(token) => token,
            Err(err) => {
                warn!(error = %err, "ALS: ReadingChanged subscription failed; no sensor");
                return;
            }
        };

        // Report interval: clamp the hardware minimum up to our floor so
        // a fast sensor cannot flood the channel. Failure is non-fatal —
        // the sensor still reports at its default cadence.
        if let Ok(min_interval) = sensor.MinimumReportInterval() {
            let wanted = min_interval.max(MIN_REPORT_INTERVAL_MS);
            if let Err(err) = sensor.SetReportInterval(wanted) {
                debug!(error = %err, wanted, "ALS: SetReportInterval failed; using default");
            }
        }

        // Initial reading: sensors only guarantee delivery on change, so
        // poll once explicitly (spec: "event-driven reading-changed plus
        // an initial reading").
        match sensor.GetCurrentReading() {
            Ok(reading) => {
                if let Some(lux) = reading_lux(&reading) {
                    let sample = AlsLuxSample {
                        lux,
                        seq: seq.fetch_add(1, Ordering::Relaxed),
                    };
                    tx.send_replace(Some(sample));
                }
            }
            Err(err) => {
                debug!(error = %err, "ALS: initial GetCurrentReading failed; waiting for events");
            }
        }

        // Message pump: WinRT/COM delivers the ReadingChanged callback
        // through this apartment's queue, so the thread must dispatch
        // messages for the subscription's lifetime. Each pass drains the
        // queue (`PeekMessageW`/`DispatchMessageW`), then polls the named
        // shutdown event with a bounded wait — that wait is the pump's
        // idle cadence, so the loop never spins.
        let shutdown_event = unsafe {
            // SAFETY: `OpenEventW` opens the event `spawn` created by
            // name; a failure degrades shutdown to WM_QUIT-only.
            OpenEventW(
                EVENT_MODIFY_STATE | SYNCHRONIZATION_SYNCHRONIZE,
                false,
                SHUTDOWN_EVENT_NAME,
            )
        };
        let shutdown_event = match shutdown_event {
            Ok(handle) => handle,
            Err(err) => {
                warn!(error = %err, "ALS: OpenEventW failed; pump relies on WM_QUIT only");
                HANDLE::default()
            }
        };

        let mut msg = MSG::default();
        loop {
            // SAFETY: `PeekMessageW` fills `msg` (valid stack storage);
            // `DispatchMessageW` takes a const pointer to it. Both are
            // the canonical pump pair with no other preconditions.
            let got = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) };
            if got.as_bool() {
                if msg.message == WM_QUIT {
                    break;
                }
                unsafe {
                    DispatchMessageW(&msg);
                }
                continue;
            }
            if !shutdown_event.is_invalid() {
                // SAFETY: `shutdown_event` is a valid opened handle.
                if unsafe { WaitForSingleObject(shutdown_event, PUMP_POLL_MS) } == WAIT_OBJECT_0 {
                    break;
                }
            } else {
                // No event handle: `shutdown()` still posts WM_QUIT, so
                // yield briefly instead of spinning on an empty queue.
                thread::yield_now();
            }
        }

        // Unregister before dropping the sensor so no callback can fire
        // during teardown. Best-effort: a failed removal is harmless at
        // process exit.
        if let Err(err) = sensor.RemoveReadingChanged(registration) {
            debug!(error = %err, "ALS: RemoveReadingChanged failed during shutdown");
        }
        if !shutdown_event.is_invalid() {
            // SAFETY: `shutdown_event` was opened by `OpenEventW` and is
            // closed exactly once here.
            unsafe {
                let _ = CloseHandle(shutdown_event);
            }
        }
        // `_com` (ComGuard) drops here -> CoUninitialize, after the
        // sensor and handler are gone.
    }

    /// RAII guard pairing `CoInitializeEx` with `CoUninitialize`.
    /// Only uninitializes when this thread actually initialized COM
    /// (`S_OK`); `S_FALSE` means an apartment already existed and must
    /// not be torn down here.
    struct ComGuard {
        initialized: bool,
    }

    impl ComGuard {
        /// Returns `None` (and logs once) when COM init fails — the
        /// caller then leaves the channel at `None` and exits.
        fn init() -> Option<Self> {
            // SAFETY: `CoInitializeEx` with a null reserved pointer and a
            // valid COINIT flag has no preconditions; failure is reported
            // via HRESULT, never UB.
            let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            if hr == S_OK {
                Some(Self { initialized: true })
            } else if hr == S_FALSE {
                // Apartment already initialized on this thread: legal,
                // but we did not create it, so we must not uninitialize.
                Some(Self { initialized: false })
            } else {
                warn!(
                    hr = format!("0x{:08X}", hr.0 as u32),
                    "ALS: CoInitializeEx failed; sensor producer disabled"
                );
                None
            }
        }
    }

    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.initialized {
                // SAFETY: balanced 1:1 with the successful
                // `CoInitializeEx(S_OK)` above.
                unsafe { CoUninitialize() };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::decode_lux;

    #[test]
    fn decode_lux_accepts_finite_positive_readings() {
        assert_eq!(decode_lux(0.0), None, "zero is absent, never a zero lux");
        assert_eq!(decode_lux(-5.0), None);
        assert_eq!(decode_lux(f32::NAN), None);
        assert_eq!(decode_lux(f32::INFINITY), None);
        assert_eq!(decode_lux(f32::NEG_INFINITY), None);
        assert_eq!(decode_lux(1.0), Some(1.0));
        assert_eq!(decode_lux(350.5), Some(350.5));
        assert_eq!(decode_lux(f32::MAX), Some(f64::from(f32::MAX)));
    }

    /// Live-query test (presence precedent): spawning the producer must
    /// never panic, on sensorless machines included. The channel may or
    /// may not carry a reading depending on hardware; both outcomes are
    /// valid. We only assert the receiver is readable.
    #[cfg(windows)]
    #[test]
    fn live_spawn_does_not_panic_on_sensorless_machine() {
        let rx = super::spawn_light_sensor();
        // Give the STA thread a moment to probe; a sensorless machine
        // publishes nothing (channel stays at its initial None).
        std::thread::sleep(std::time::Duration::from_millis(300));
        // `borrow` never blocks and never panics regardless of sensor
        // presence; `has_changed` reports whether a reading arrived.
        let _ = *rx.borrow();
        let _ = rx.has_changed();
        super::shutdown_light_sensor();
    }
}
