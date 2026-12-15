//! Daemon-owned smart-lighting worker and LAN transports (#89, FR-19).
//!
//! The worker is a Tokio task owned by the daemon — never the coordinator
//! loop, never the UI process. The coordinator resolves the Master target
//! through the pure `lumos-core` policy each reconcile and hands `WouldSend`
//! decisions here; the worker coalesces to the latest job per target,
//! applies per-request timeouts plus bounded retry/back-off, re-validates
//! local endpoints at send time, and reports per-target status back. It is
//! structurally absent while `[smart_lighting] enabled` is false: zero
//! sockets, zero discovery, zero polls.
//!
//! Transports in v1: generic LAN webhook (Home Assistant webhook shape,
//! fire-only), WLED (`/json/state`), and Hue per-light sync (#90).
//! Readback-capable targets (Hue per light, WLED per device) are polled
//! at the coarse configured interval for manual changes (#91): divergence
//! from the last Lumos-sent state outside the post-send grace window
//! backs that light/device off (the coordinator's pure policy then
//! suppresses sends) until expiry, sync-now, or the next recalibrating
//! send. Webhook targets never poll.
//!
//! Secrets (`api_user_token`, `bearer_secret`) exist only inside this
//! module's send path — they never appear on [`SmartTargetStatus`],
//! [`DaemonStatus`], diagnostics, or logs.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use lumos_core::color::kelvin_to_rgb;
use lumos_core::ipc::{HueLightStatus, SmartLightingStatus, SmartTargetStatus};
use lumos_core::schedule::SolarPhase;
use lumos_core::smart_lighting::{
    DIVERGENCE_BRIGHTNESS_DELTA_PERCENT, DIVERGENCE_KELVIN_DELTA, HueLightRuntime, HuePairOutcome,
    HueTargetConfig, SmartDesiredState, SmartLightCapability, SmartLightingConfig,
    SmartPollOutcome, SmartReadState, SmartRecalibration, SmartSendKind, SmartSentState,
    SmartTargetConfig, WebhookTargetConfig, WledTargetConfig, apply_poll_outcome,
    hue_brightness_scale, is_local_endpoint_host, kelvin_to_mirek, parse_hue_lights_response,
    parse_hue_pair_response, per_light_on_states, poll_divergence, sent_states_for_target,
};
use serde::Serialize;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{debug, warn};

/// Per-request HTTP timeout applied to every transport call.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// Worker retry policy: bounded attempts with exponential back-off.
const MAX_SEND_ATTEMPTS: u32 = 3;
const RETRY_BACKOFF_BASE: Duration = Duration::from_millis(500);
/// Cap on a single back-off sleep so shutdown stays responsive.
const MAX_RETRY_BACKOFF: Duration = Duration::from_secs(10);
/// Fallback WLED segment colour-temperature bounds (mired-style micro-K
/// is not used; WLED `ct` accepts kelvin directly, clamped here).
const WLED_KELVIN_MIN: f64 = 1900.0;
const WLED_KELVIN_MAX: f64 = 10091.0;
/// Post-send grace window for divergence polling (#91): a manual change
/// noticed within this long after a Lumos send is not judged (the device
/// may still be applying the send).
const POLL_POST_SEND_GRACE: chrono::Duration = chrono::Duration::seconds(30);

// ---------------------------------------------------------------------------
// Transport seam (mockable; no network types leak into lumos-core)
// ---------------------------------------------------------------------------

/// One send the worker asks the transport to perform. `payload` is the
/// fully-built, secret-bearing request body/headers material — it exists
/// only inside the worker and is never logged or surfaced.
#[derive(Debug, Clone)]
pub struct SmartSendRequest {
    /// Target key (config map key) — diagnostics only.
    pub target: String,
    /// `"hue"`, `"wled"`, or `"webhook"`.
    pub kind: &'static str,
    /// Fully qualified request target (URL or `host:port` path) — may
    /// embed credentials; never logged.
    pub endpoint: String,
    /// HTTP method (`GET` for WLED readback, `POST`/`PUT` for sends).
    pub method: &'static str,
    /// JSON body for POST/PUT; `None` for GET.
    pub body: Option<serde_json::Value>,
    /// Optional `Authorization: Bearer` header value (webhook secret).
    pub bearer: Option<String>,
}

/// Transport-level send failure. `message` must never contain secret
/// material (tokens, bearer secrets, or full URLs with credentials).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmartSendError {
    pub message: String,
    /// `true` for timeouts and 5xx — the worker retries these; `false`
    /// for local validation failures and 4xx — fail fast.
    pub retryable: bool,
}

impl SmartSendError {
    fn retryable(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: true,
        }
    }

    fn fatal(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: false,
        }
    }
}

/// Readback state for divergence polling (#91).
#[derive(Debug, Clone, PartialEq)]
pub struct SmartReadback {
    pub on: bool,
    pub kelvin: Option<f64>,
    pub brightness_percent: u8,
}

/// Boxed future returned by [`SmartTransport`] methods (keeps the trait
/// dyn-compatible without an async-trait dependency).
pub type SmartTransportFuture<'a, T> = std::pin::Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The mockable transport seam: one method per wire operation. The
/// production implementation is [`HttpSmartTransport`]; tests inject a
/// recording mock. No sockets exist until a send is actually attempted.
pub trait SmartTransport: Send + Sync {
    /// Performs one request. Implementations apply the per-request
    /// timeout internally; the worker adds bounded retry/back-off.
    fn send<'a>(
        &'a self,
        req: &'a SmartSendRequest,
    ) -> SmartTransportFuture<'a, Result<serde_json::Value, SmartSendError>>;

    /// Optional readback (WLED `GET /json/state`, Hue `GET /api/<token>/
    /// lights/<id>`). `None` for fire-only webhook targets and for
    /// transports without readback. Polled at the coarse configured
    /// interval by the worker (#91).
    fn read_state<'a>(
        &'a self,
        _target: &'a SmartTargetConfig,
        _light_id: &'a str,
    ) -> SmartTransportFuture<'a, Result<Option<SmartReadback>, SmartSendError>> {
        Box::pin(async { Ok(None) })
    }

    /// One raw Hue Bridge API call (#90): builds no secrets into logs;
    /// the returned JSON is parsed by the pure core helpers. Default:
    /// unsupported (mock transports override when scripting pairing).
    #[allow(clippy::too_many_arguments)]
    fn hue_api<'a>(
        &'a self,
        _method: &'a str,
        _endpoint: &'a str,
        _body: Option<&'a serde_json::Value>,
    ) -> SmartTransportFuture<'a, Result<serde_json::Value, HueApiError>> {
        Box::pin(async {
            Err(HueApiError::fatal(
                "hue api is not available on this transport",
            ))
        })
    }
}

/// Hue API call failure. Messages never carry the api user token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HueApiError {
    pub message: String,
    pub retryable: bool,
}

impl HueApiError {
    pub fn retryable(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: true,
        }
    }
    pub fn fatal(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: false,
        }
    }
}

impl std::fmt::Display for HueApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for HueApiError {}

/// Link-button pairing window (#90): how long pair_hue_bridge polls the
/// Bridge for an authenticated POST /api before surfacing a timeout.
pub const HUE_PAIR_LINK_BUTTON_WINDOW: Duration = Duration::from_secs(30);
/// Poll cadence inside the pairing window.
pub const HUE_PAIR_POLL_INTERVAL: Duration = Duration::from_secs(1);
/// Bridge-assigned username label sent as devicetype when pairing.
const HUE_PAIR_DEVICETYPE: &str = "lumos#daemon";

/// Single construction point for Hue Bridge API URLs (#90): normalizes
/// the host and shapes the token-bearing base (`http://<host>/api` for
/// pairing, `http://<host>/api/<token>` once paired) so no call site
/// hand-formats the credential into a URL.
fn hue_api_url(host: &str, token: &str, path: &str) -> String {
    let host = host.trim().trim_end_matches('.');
    if token.trim().is_empty() {
        format!("http://{host}/api{path}")
    } else {
        format!("http://{host}/api/{token}{path}")
    }
}

fn hue_host_error(host: &str) -> Option<HueApiError> {
    if is_local_endpoint_host(host) {
        None
    } else {
        Some(HueApiError::fatal(format!(
            "hue host '{host}' is not a local destination"
        )))
    }
}

/// Pairs with a Bridge at a manually entered local address (#90):
/// polls POST /api with devicetype until the user presses the link
/// button or the window closes. On success returns the created local
/// API user token (the caller persists it in the local config only).
/// Failure/timeout stores nothing — no token ever leaves on Err.
pub async fn pair_hue_bridge(
    transport: &dyn SmartTransport,
    host: &str,
    window: Duration,
    poll_interval: Duration,
    now_fn: &(dyn Fn() -> DateTime<Utc> + Send + Sync),
) -> Result<String, HueApiError> {
    if let Some(err) = hue_host_error(host) {
        return Err(err);
    }
    let endpoint = hue_api_url(host, "", "");
    let body = serde_json::json!({ "devicetype": HUE_PAIR_DEVICETYPE });
    let deadline = now_fn() + chrono::Duration::from_std(window).unwrap_or_default();
    loop {
        match transport.hue_api("POST", &endpoint, Some(&body)).await {
            Ok(value) => match parse_hue_pair_response(&value) {
                HuePairOutcome::Paired(token) => return Ok(token),
                HuePairOutcome::Failed(message) => return Err(HueApiError::fatal(message)),
                HuePairOutcome::LinkButtonNotPressed => {
                    if now_fn() >= deadline {
                        return Err(HueApiError::fatal(
                            "pairing timed out: press the Bridge link button and retry",
                        ));
                    }
                    tokio::time::sleep(poll_interval).await;
                }
            },
            Err(err) => {
                if err.retryable && now_fn() < deadline {
                    tokio::time::sleep(poll_interval).await;
                } else {
                    return Err(err);
                }
            }
        }
    }
}

/// Lists a paired Bridge's lights with capability facts (#90).
pub async fn list_hue_lights(
    transport: &dyn SmartTransport,
    host: &str,
    token: &str,
) -> Result<BTreeMap<String, HueLightRuntime>, HueApiError> {
    if let Some(err) = hue_host_error(host) {
        return Err(err);
    }
    let endpoint = hue_api_url(host, token, "/lights");
    let value = transport.hue_api("GET", &endpoint, None).await?;
    Ok(parse_hue_lights_response(&value))
}

/// Best-effort bridge-side deletion of the local API user (#90):
/// DELETE /api/token/config/whitelist/token. Errors are returned for
/// logging; callers must not let them block local token removal and
/// must never send a light off-state in place of this call.
pub async fn delete_hue_bridge_user(
    transport: &dyn SmartTransport,
    host: &str,
    token: &str,
) -> Result<(), HueApiError> {
    if let Some(err) = hue_host_error(host) {
        return Err(err);
    }
    if token.trim().is_empty() {
        return Ok(());
    }
    let endpoint = hue_api_url(host, token, &format!("/config/whitelist/{token}"));
    transport.hue_api("DELETE", &endpoint, None).await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Payload construction (pure; secrets stay inside the request)
// ---------------------------------------------------------------------------

/// Effective brightness after per-light recalibration, clamped to the
/// vendor 1..=254 scale for Hue or the WLED 1..=255 scale.
fn recalibrated_percent(light_recal: &SmartRecalibration, percent: u8) -> u8 {
    light_recal.apply(percent)
}

fn kelvin_rgb255(kelvin: f64) -> [u8; 3] {
    let [r, g, b] = kelvin_to_rgb(kelvin);
    [
        (r.clamp(0.0, 1.0) * 255.0).round() as u8,
        (g.clamp(0.0, 1.0) * 255.0).round() as u8,
        (b.clamp(0.0, 1.0) * 255.0).round() as u8,
    ]
}

/// Builds the Hue per-light `PUT /api/<token>/lights/<id>/state` body.
/// `on=false` sends `{on:false}` only (dusk-to-dawn day-side off-send);
/// `on=true` sends on + vendor brightness + mirek for colour lights.
fn hue_light_body(
    desired_on: bool,
    desired: &SmartDesiredState,
    light_recal: &SmartRecalibration,
    capability: Option<&SmartLightCapability>,
    send_interval_secs: u64,
) -> serde_json::Value {
    // Bridge transitiontime is in 100 ms units (#90): the transition spans
    // the send interval so successive sends glide instead of stepping.
    let transitiontime = (send_interval_secs.saturating_mul(10)).min(65535) as u32;
    if !desired_on {
        return serde_json::json!({ "on": false, "transitiontime": transitiontime });
    }
    let pct = recalibrated_percent(light_recal, desired.brightness_percent);
    let mut body = serde_json::json!({
        "on": true,
        "bri": hue_brightness_scale(pct),
        "transitiontime": transitiontime,
    });
    // Capability-driven (#90): colour (ct, mirek clamped to the light's
    // reported range) goes only to lights a listing reported as
    // colour-temperature capable. White-only and never-listed lights
    // receive brightness only — never colour.
    if desired.kind == SmartSendKind::Full
        && let Some(SmartLightCapability::ColorTemperature {
            mirek_min,
            mirek_max,
        }) = capability
    {
        body["ct"] = serde_json::json!(kelvin_to_mirek(desired.kelvin, *mirek_min, *mirek_max,));
    }
    body
}

/// Builds the WLED `POST /json/state` body: top-level `on`/`bri` plus a
/// single-segment update carrying `ct` (kelvin), `col` (kelvin RGB), solid
/// effect, and a transition spanning the send interval.
fn wled_body(
    desired_on: bool,
    desired: &SmartDesiredState,
    light_recal: &SmartRecalibration,
    send_interval: Duration,
) -> serde_json::Value {
    let pct = recalibrated_percent(light_recal, desired.brightness_percent);
    // WLED `bri` is 1..=255; 0 means "last on" — clamp to >= 1 when on.
    let bri = if desired_on {
        (1 + pct as u32 * 254 / 100).clamp(1, 255) as u8
    } else {
        1
    };
    let kelvin = desired.kelvin.clamp(WLED_KELVIN_MIN, WLED_KELVIN_MAX);
    let [r, g, b] = kelvin_rgb255(kelvin);
    // `transition` is in 100 ms units (docs: max 65535 => ~65 s).
    let transition = ((send_interval.as_millis() / 100) as u32).clamp(0, 655);
    serde_json::json!({
        "on": desired_on,
        "bri": bri,
        "seg": [{
            "on": desired_on,
            "ct": kelvin.round() as u32,
            "col": [[r, g, b]],
            "fx": 0,
            "sel": true,
            "transition": transition,
        }],
    })
}

/// Home Assistant webhook shape: flat Master-state JSON. `source` lets
/// automations distinguish Lumos from other senders; `kelvin`/`rgb` carry
/// the colour picture, `brightness_percent` the calibrated room level.
#[derive(Serialize)]
struct WebhookPayload<'a> {
    source: &'static str,
    name: &'a str,
    on: bool,
    brightness_percent: u8,
    kelvin: u32,
    rgb: [u8; 3],
}

fn webhook_body(
    target_name: &str,
    desired: &SmartDesiredState,
    light_recal: &SmartRecalibration,
) -> serde_json::Value {
    let [r, g, b] = kelvin_rgb255(desired.kelvin);
    serde_json::to_value(WebhookPayload {
        source: "lumos",
        name: target_name,
        on: desired.on,
        // Per-target recalibration endpoints bound the payload percent
        // exactly like Hue/WLED vendor scaling (#88).
        brightness_percent: light_recal.apply(desired.brightness_percent),
        kelvin: desired.kelvin.round().clamp(1000.0, 10000.0) as u32,
        rgb: [r, g, b],
    })
    .unwrap_or_else(|_| serde_json::json!({ "on": desired.on }))
}

// ---------------------------------------------------------------------------
// Send execution
// ---------------------------------------------------------------------------

/// Outcome of one target send reported back to the coordinator.
#[derive(Debug)]
pub enum SmartWorkerEvent {
    /// A send completed (success or final failure after retries).
    SendOutcome {
        target: String,
        desired: SmartDesiredState,
        /// Per-light sent states for policy `record_send` (empty for
        /// webhook targets and on failure).
        light_states: BTreeMap<String, lumos_core::smart_lighting::SmartSentState>,
        /// Echo of the job's per-light skip set (#91): the coordinator
        /// excludes these lights when recording the send so a sibling's
        /// send never clears a backed-off light's back-off.
        skip_lights: Vec<String>,
        result: Result<(), String>,
    },
    /// Latest per-target status snapshot for `DaemonStatus`.
    Status(SmartLightingStatus),
    /// A poll detected a manual change: this light/device is backed off
    /// until `until` (#91). The coordinator records it into the pure
    /// policy runtime so subsequent sends are suppressed.
    ManualChangeBackoff {
        target: String,
        light_id: String,
        until: DateTime<Utc>,
        reason: String,
    },
}

/// Per-target mutable status the worker reports.
#[derive(Debug, Clone, Default)]
struct TargetStatusEntry {
    last_send_at: Option<DateTime<Utc>>,
    last_error: Option<String>,
    backed_off_until: Option<DateTime<Utc>>,
    backed_off_reason: Option<String>,
}

fn kind_str(target: &SmartTargetConfig) -> &'static str {
    match target {
        SmartTargetConfig::Hue(_) => "hue",
        SmartTargetConfig::Wled(_) => "wled",
        SmartTargetConfig::Webhook(_) => "webhook",
    }
}

/// Builds the list of send requests for one target. Returns `Err` when the
/// endpoint fails local re-validation at send time (defence in depth —
/// config validation already rejects public destinations at save).
fn build_requests(
    config: &SmartLightingConfig,
    target_name: &str,
    job: &SmartSendJob,
) -> Result<Vec<SmartSendRequest>, SmartSendError> {
    let target = config
        .targets
        .get(target_name)
        .ok_or_else(|| SmartSendError::fatal(format!("target '{target_name}' not configured")))?;
    let phase_on_states = per_light_on_states(target, job.phase, true);
    let interval = config
        .effective_send_interval()
        .to_std()
        .unwrap_or(Duration::from_secs(15));
    match target {
        SmartTargetConfig::Hue(t) => build_hue_requests(
            t,
            target_name,
            job,
            &phase_on_states,
            config.send_interval_secs,
        ),
        SmartTargetConfig::Wled(t) => {
            build_wled_requests(t, target_name, job, &phase_on_states, interval)
        }
        SmartTargetConfig::Webhook(t) => {
            build_webhook_request(t, target_name, job).map(|r| vec![r])
        }
    }
}

fn build_hue_requests(
    t: &HueTargetConfig,
    target_name: &str,
    job: &SmartSendJob,
    on_states: &BTreeMap<String, bool>,
    send_interval_secs: u64,
) -> Result<Vec<SmartSendRequest>, SmartSendError> {
    if t.api_user_token.trim().is_empty() {
        return Err(SmartSendError::fatal("hue target has no api_user_token"));
    }
    // Send-time local re-validation of the bridge host.
    if !is_local_endpoint_host(&t.host) {
        return Err(SmartSendError::fatal(format!(
            "hue host '{}' is not a local destination",
            t.host
        )));
    }
    let mut reqs = Vec::new();
    // Positive inclusion (#90): only configured+enabled lights are ever
    // addressed. Unselected lights (absent from the list or disabled)
    // receive zero calls — not even an off-send.
    for light in t.lights.iter().filter(|l| l.enabled) {
        // Per-light back-off (#91): a backed-off light is skipped this
        // round; its siblings on the same bridge still send.
        if job.skip_lights.contains(&light.id) {
            continue;
        }
        let light_on = on_states.get(&light.id).copied().unwrap_or(false);
        // Capability facts are runtime status captured by listing (#90):
        // colour-temperature lights get clamped mirek; white-only and
        // never-listed lights get brightness only.
        let capability = t.capabilities.get(&light.id).map(|r| &r.capability);
        let body = hue_light_body(
            light_on,
            &job.desired,
            &light.recalibration,
            capability,
            send_interval_secs,
        );
        reqs.push(SmartSendRequest {
            target: target_name.to_string(),
            kind: "hue",
            endpoint: hue_api_url(
                &t.host,
                &t.api_user_token,
                &format!("/lights/{}/state", light.id),
            ),
            method: "PUT",
            body: Some(body),
            bearer: None,
        });
    }
    Ok(reqs)
}

fn build_wled_requests(
    t: &WledTargetConfig,
    target_name: &str,
    job: &SmartSendJob,
    on_states: &BTreeMap<String, bool>,
    interval: Duration,
) -> Result<Vec<SmartSendRequest>, SmartSendError> {
    if !is_local_endpoint_host(&t.host) {
        return Err(SmartSendError::fatal(format!(
            "wled host '{}' is not a local destination",
            t.host
        )));
    }
    let light_id = if t.light.id.is_empty() {
        "main".to_string()
    } else {
        t.light.id.clone()
    };
    let device_on = on_states.get(&light_id).copied().unwrap_or(job.desired.on);
    let host = t.host.trim().trim_end_matches('.');
    let body = wled_body(device_on, &job.desired, &t.light.recalibration, interval);
    Ok(vec![SmartSendRequest {
        target: target_name.to_string(),
        kind: "wled",
        endpoint: format!("http://{host}/json/state"),
        method: "POST",
        body: Some(body),
        bearer: None,
    }])
}

fn build_webhook_request(
    t: &WebhookTargetConfig,
    target_name: &str,
    job: &SmartSendJob,
) -> Result<SmartSendRequest, SmartSendError> {
    // Send-time local re-validation: parse the URL and re-check the host.
    let url = t.url.trim();
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| SmartSendError::fatal("webhook url has no scheme"))?;
    if scheme != "http" && scheme != "https" {
        return Err(SmartSendError::fatal(
            "webhook scheme must be http or https",
        ));
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let hostport = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(bracketed) = hostport.strip_prefix('[') {
        bracketed.split(']').next().unwrap_or("").to_string()
    } else {
        hostport.split(':').next().unwrap_or("").to_string()
    };
    if !is_local_endpoint_host(&host) {
        return Err(SmartSendError::fatal(format!(
            "webhook host '{host}' is not a local destination"
        )));
    }
    // Dusk-to-dawn is a per-target flag (#88): a flagged webhook fires
    // `on: false` on the day side (the pure policy already gates the
    // desired state; re-gating at send time mirrors Hue/WLED).
    let mut desired = job.desired.clone();
    if t.dusk_to_dawn && !lumos_core::smart_lighting::is_night_phase(job.phase) {
        desired.on = false;
    }
    Ok(SmartSendRequest {
        target: target_name.to_string(),
        kind: "webhook",
        endpoint: url.to_string(),
        method: "POST",
        body: Some(webhook_body(&t.name, &desired, &t.recalibration)),
        bearer: if t.bearer_secret.is_empty() {
            None
        } else {
            Some(t.bearer_secret.clone())
        },
    })
}

/// Sends all requests for one target with bounded retry/back-off.
/// Returns `Ok(())` only when every request succeeded; the first fatal
/// error or exhausted retries fail the whole target (per-target failure
/// isolation — other targets are unaffected).
async fn send_target(
    transport: &dyn SmartTransport,
    config: &SmartLightingConfig,
    target_name: &str,
    job: &SmartSendJob,
) -> Result<(), String> {
    send_target_inner(transport, config, target_name, job, true).await
}

async fn send_target_inner(
    transport: &dyn SmartTransport,
    config: &SmartLightingConfig,
    target_name: &str,
    job: &SmartSendJob,
    retry_enabled: bool,
) -> Result<(), String> {
    let requests = match build_requests(config, target_name, job) {
        Ok(r) => r,
        Err(e) => return Err(e.message),
    };
    if requests.is_empty() {
        return Ok(());
    }
    for attempt in 1..=MAX_SEND_ATTEMPTS {
        let mut attempt_err: Option<(String, bool)> = None;
        for req in &requests {
            match transport.send(req).await {
                Ok(_) => {}
                Err(e) => {
                    attempt_err = Some((format!("{}: {}", req.target, e.message), e.retryable));
                    break;
                }
            }
        }
        match attempt_err {
            None => return Ok(()),
            Some((err, retryable)) => {
                // Fatal errors (4xx, validation, bad endpoint) never
                // retry — only transient transport failures do.
                if !retry_enabled || !retryable || attempt >= MAX_SEND_ATTEMPTS {
                    return Err(err);
                }
                // Exponential back-off: 500ms, 1s, 2s … capped.
                let backoff =
                    (RETRY_BACKOFF_BASE * 2u32.saturating_pow(attempt - 1)).min(MAX_RETRY_BACKOFF);
                debug!(
                    target = %target_name,
                    attempt,
                    backoff_ms = backoff.as_millis() as u64,
                    "smart-light send failed; retrying"
                );
                tokio::time::sleep(backoff).await;
            }
        }
    }
    Err("send failed".to_string())
}

// ---------------------------------------------------------------------------
// Manual-change back-off polling (#91)
// ---------------------------------------------------------------------------

/// Outcome of polling one target's readback-capable lights.
#[derive(Debug, Default)]
struct PollTargetOutcome {
    /// `(light_id, backed_off_until, reason)` per diverged light.
    backed_off: Vec<(String, DateTime<Utc>, String)>,
    /// Per-light poll failure messages (`"<light>: <error>"`).
    errors: Vec<String>,
}

/// Lights/devices of `target` that may be polled: enabled Hue lights and
/// the single enabled WLED device. Webhook targets are fire-only and
/// yield no pollable lights — they never poll and never back off.
fn pollable_light_ids(target: &SmartTargetConfig) -> Vec<String> {
    match target {
        SmartTargetConfig::Hue(t) => t
            .lights
            .iter()
            .filter(|l| l.enabled)
            .map(|l| l.id.clone())
            .collect(),
        SmartTargetConfig::Wled(t) => {
            if t.light.enabled {
                vec![if t.light.id.is_empty() {
                    "main".to_string()
                } else {
                    t.light.id.clone()
                }]
            } else {
                Vec::new()
            }
        }
        SmartTargetConfig::Webhook(_) => Vec::new(),
    }
}

/// Human-readable divergence reason for the per-target status surface.
fn divergence_reason(sent: &SmartSentState, read: &SmartReadState) -> String {
    if sent.on != read.on {
        "manual change detected (on/off differs)".to_string()
    } else if (i64::from(sent.brightness_percent) - i64::from(read.brightness_percent)).abs()
        > DIVERGENCE_BRIGHTNESS_DELTA_PERCENT
    {
        "manual change detected (brightness differs)".to_string()
    } else if matches!(
        (sent.kelvin, read.kelvin),
        (Some(a), Some(b)) if (a - b).abs() > DIVERGENCE_KELVIN_DELTA
    ) {
        "manual change detected (colour temperature differs)".to_string()
    } else {
        "manual change detected".to_string()
    }
}

/// Polls one target's selected lights/devices against their last
/// Lumos-sent states at `now`, applying divergences into `sent_states`
/// via the pure core policy. Lights with no sent state are not read
/// (nothing to diverge from); a failing read is collected in `errors`
/// and never stops the remaining lights from polling.
async fn poll_target_divergence(
    transport: &dyn SmartTransport,
    config: &SmartLightingConfig,
    target: &SmartTargetConfig,
    sent_states: &mut BTreeMap<String, SmartSentState>,
    now: DateTime<Utc>,
) -> PollTargetOutcome {
    let mut outcome = PollTargetOutcome::default();
    if !target.enabled() {
        return outcome;
    }
    for light_id in pollable_light_ids(target) {
        let Some(sent) = sent_states.get(&light_id) else {
            continue;
        };
        let readback = match transport.read_state(target, &light_id).await {
            Ok(readback) => readback,
            Err(e) => {
                outcome.errors.push(format!("{light_id}: {}", e.message));
                continue;
            }
        };
        let Some(readback) = readback else {
            continue;
        };
        let read = SmartReadState {
            on: readback.on,
            kelvin: readback.kelvin,
            brightness_percent: readback.brightness_percent,
        };
        let poll = poll_divergence(
            Some(sent),
            &read,
            now,
            POLL_POST_SEND_GRACE,
            config.effective_backoff(),
        );
        if let SmartPollOutcome::Diverged { until } = poll {
            let reason = divergence_reason(sent, &read);
            if let Some(state) = sent_states.get_mut(&light_id) {
                apply_poll_outcome(state, poll);
            }
            outcome.backed_off.push((light_id, until, reason));
        }
    }
    outcome
}

/// One polling round over every configured target (#91). Poll failures
/// are recorded per-target in `statuses` (never blocking other targets
/// or reconcile); divergences update status and emit
/// [`SmartWorkerEvent::ManualChangeBackoff`] for the coordinator's
/// policy. A disabled smart-lighting config polls nothing.
async fn run_poll_round(
    transport: &dyn SmartTransport,
    config: &SmartLightingConfig,
    sent_states: &mut BTreeMap<String, BTreeMap<String, SmartSentState>>,
    statuses: &mut BTreeMap<String, TargetStatusEntry>,
    now: DateTime<Utc>,
    evt_tx: &mpsc::UnboundedSender<SmartWorkerEvent>,
) {
    if !config.enabled {
        return;
    }
    for (name, target) in &config.targets {
        if !target.enabled() {
            continue;
        }
        let Some(sent_map) = sent_states.get_mut(name) else {
            continue;
        };
        if sent_map.is_empty() {
            continue;
        }
        let outcome = poll_target_divergence(transport, config, target, sent_map, now).await;
        if outcome.backed_off.is_empty() && outcome.errors.is_empty() {
            continue;
        }
        let entry = statuses.entry(name.clone()).or_default();
        for (light_id, until, reason) in &outcome.backed_off {
            entry.backed_off_until = Some(
                entry
                    .backed_off_until
                    .map_or(*until, |current| current.max(*until)),
            );
            entry.backed_off_reason = Some(reason.clone());
            let _ = evt_tx.send(SmartWorkerEvent::ManualChangeBackoff {
                target: name.clone(),
                light_id: light_id.clone(),
                until: *until,
                reason: reason.clone(),
            });
        }
        for error in &outcome.errors {
            entry.last_error = Some(format!("poll failed: {error}"));
            warn!(target = %name, error = %error, "smart-light poll failed");
        }
    }
}

// ---------------------------------------------------------------------------
// Worker
// ---------------------------------------------------------------------------

/// One send job produced by the coordinator's policy tick.
#[derive(Debug, Clone)]
pub struct SmartSendJob {
    pub target: String,
    pub desired: SmartDesiredState,
    /// Solar Phase at tick time (drives per-light dusk-to-dawn gating).
    pub phase: SolarPhase,
    /// Lights/devices skipped this round because their manual-change
    /// back-off is in force (#91 per-light suppression): they receive no
    /// request and keep their policy/worker sent state untouched.
    pub skip_lights: Vec<String>,
}

/// Commands the coordinator sends to the worker.
#[derive(Debug)]
pub enum SmartWorkerCommand {
    /// A policy `WouldSend` decision; coalesced latest-only per target.
    Send(SmartSendJob),
    /// Full config snapshot (secrets included) — sent on spawn and every
    /// smart-lighting config change.
    Sync(SmartLightingConfig),
    /// Graceful stop: drain nothing, send nothing, exit the task.
    Shutdown,
}

/// Handle the coordinator keeps: command sender plus the config snapshot
/// the worker was last synced with (for change detection).
pub struct SmartLightWorker {
    pub commands: mpsc::Sender<SmartWorkerCommand>,
    /// The `SmartLightingConfig` the worker was spawned/synced with —
    /// secrets included; never surfaced.
    config_snapshot: SmartLightingConfig,
    handle: JoinHandle<()>,
}

impl SmartLightWorker {
    /// The config the worker was spawned/synced with.
    pub fn config_snapshot(&self) -> &SmartLightingConfig {
        &self.config_snapshot
    }

    /// Stops the worker task without sending anything (disable/shutdown).
    pub fn shutdown(self) {
        let _ = self.commands.try_send(SmartWorkerCommand::Shutdown);
        self.handle.abort();
    }
}

/// Spawns the smart-lighting worker task. Called only while
/// `[smart_lighting] enabled` is true — the caller drops the handle to
/// make the worker structurally absent (zero sockets/polls). Returns the
/// handle plus the event receiver the coordinator drains.
pub fn spawn_smart_light_worker(
    config: SmartLightingConfig,
    transport: Arc<dyn SmartTransport>,
    now_fn: Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>,
) -> (SmartLightWorker, mpsc::UnboundedReceiver<SmartWorkerEvent>) {
    let (cmd_tx, cmd_rx) = mpsc::channel::<SmartWorkerCommand>(64);
    let (evt_tx, evt_rx) = mpsc::unbounded_channel::<SmartWorkerEvent>();
    let handle = tokio::spawn(run_worker(
        config.clone(),
        transport,
        now_fn,
        cmd_rx,
        evt_tx,
    ));
    (
        SmartLightWorker {
            commands: cmd_tx,
            config_snapshot: config,
            handle,
        },
        evt_rx,
    )
}

async fn run_worker(
    initial_config: SmartLightingConfig,
    transport: Arc<dyn SmartTransport>,
    now_fn: Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>,
    mut cmd_rx: mpsc::Receiver<SmartWorkerCommand>,
    evt_tx: mpsc::UnboundedSender<SmartWorkerEvent>,
) {
    let mut config = initial_config;
    // Latest-only coalescing: at most one pending job per target.
    let mut pending: BTreeMap<String, SmartSendJob> = BTreeMap::new();
    let mut statuses: BTreeMap<String, TargetStatusEntry> = BTreeMap::new();
    // Last Lumos-sent state per target/light: the divergence baseline
    // for polling (#91), stamped on every successful send.
    let mut sent_states: BTreeMap<String, BTreeMap<String, SmartSentState>> = BTreeMap::new();
    // Poll clock starts at spawn so the first round runs one full
    // configured interval later (past the post-send grace window).
    let mut last_poll_at: Option<DateTime<Utc>> = Some(now_fn());

    let report_status = |statuses: &BTreeMap<String, TargetStatusEntry>,
                         config: &SmartLightingConfig,
                         evt_tx: &mpsc::UnboundedSender<SmartWorkerEvent>,
                         now: DateTime<Utc>| {
        let mut targets = Vec::with_capacity(config.targets.len());
        for (name, target) in &config.targets {
            let st = statuses.get(name);
            // Hue capability facts ride status as runtime facts (#90):
            // discovered lights with selection + reported mirek range.
            let hue_lights = match target {
                SmartTargetConfig::Hue(t) => t
                    .capabilities
                    .iter()
                    .map(|(id, r)| {
                        let (ct, lo, hi) = match r.capability {
                            SmartLightCapability::ColorTemperature {
                                mirek_min,
                                mirek_max,
                            } => (true, Some(mirek_min), Some(mirek_max)),
                            SmartLightCapability::BrightnessOnly => (false, None, None),
                        };
                        HueLightStatus {
                            id: id.clone(),
                            name: r.name.clone(),
                            light_type: r.light_type.clone(),
                            modelid: r.modelid.clone(),
                            reachable: r.reachable,
                            selected: t.lights.iter().any(|l| l.enabled && l.id == *id),
                            color_temperature_capable: ct,
                            mirek_min: lo,
                            mirek_max: hi,
                        }
                    })
                    .collect(),
                SmartTargetConfig::Wled(_) | SmartTargetConfig::Webhook(_) => Vec::new(),
            };
            targets.push(SmartTargetStatus {
                name: name.clone(),
                kind: kind_str(target).to_string(),
                enabled: target.enabled(),
                credentials_configured: match target {
                    SmartTargetConfig::Hue(t) => !t.api_user_token.trim().is_empty(),
                    SmartTargetConfig::Webhook(t) => !t.bearer_secret.trim().is_empty(),
                    SmartTargetConfig::Wled(_) => false,
                },
                hue_lights,
                last_send_at: st
                    .and_then(|s| s.last_send_at)
                    .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
                last_error: st.and_then(|s| s.last_error.clone()),
                // Expired back-offs (and their reasons) leave the status
                // surface even before the next recalibrating send (#91).
                backed_off_until: st
                    .and_then(|s| s.backed_off_until)
                    .filter(|until| *until > now)
                    .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
                backed_off_reason: st.and_then(|s| s.backed_off_reason.clone()).filter(|_| {
                    st.and_then(|s| s.backed_off_until)
                        .is_some_and(|until| until > now)
                }),
            });
        }
        let _ = evt_tx.send(SmartWorkerEvent::Status(SmartLightingStatus {
            enabled: config.enabled,
            targets,
        }));
    };

    report_status(&statuses, &config, &evt_tx, now_fn());

    loop {
        // Drain all immediately-available commands first so a burst of
        // Master changes collapses to the latest job per target.
        let mut shutdown = false;
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                SmartWorkerCommand::Send(job) => {
                    pending.insert(job.target.clone(), job);
                }
                SmartWorkerCommand::Sync(new_config) => {
                    config = new_config;
                    // Drop pending jobs for removed targets; keep the rest
                    // (they re-resolve against the new config at send time).
                    pending.retain(|name, _| config.targets.contains_key(name));
                    statuses.retain(|name, _| config.targets.contains_key(name));
                    sent_states.retain(|name, _| config.targets.contains_key(name));
                }
                SmartWorkerCommand::Shutdown => {
                    shutdown = true;
                    break;
                }
            }
        }
        if shutdown {
            debug!("smart-light worker shutting down; no further sends");
            return;
        }

        // Manual-change polling (#91): one read-only round per configured
        // interval, only while enabled and only for targets with a
        // Lumos-sent baseline. Failures stay inside `run_poll_round`.
        let poll_due = config.enabled
            && last_poll_at.is_some_and(|at| now_fn() - at >= config.effective_poll_interval())
            && sent_states.values().any(|lights| !lights.is_empty());
        if poll_due {
            last_poll_at = Some(now_fn());
            let now = now_fn();
            run_poll_round(
                transport.as_ref(),
                &config,
                &mut sent_states,
                &mut statuses,
                now,
                &evt_tx,
            )
            .await;
            report_status(&statuses, &config, &evt_tx, now);
        }

        if pending.is_empty() {
            // Idle wait bounded by the next poll deadline so polling
            // continues while no sends are flowing; commands still wake
            // the worker immediately.
            let wait = if config.enabled {
                match last_poll_at {
                    Some(at) => (at + config.effective_poll_interval() - now_fn())
                        .to_std()
                        .unwrap_or(Duration::ZERO),
                    None => config
                        .effective_poll_interval()
                        .to_std()
                        .unwrap_or(Duration::from_secs(60)),
                }
            } else {
                Duration::from_secs(3600)
            };
            match tokio::time::timeout(wait, cmd_rx.recv()).await {
                Err(_) => continue,
                Ok(Some(SmartWorkerCommand::Shutdown)) => return,
                Ok(Some(SmartWorkerCommand::Send(job))) => {
                    pending.insert(job.target.clone(), job);
                    continue;
                }
                Ok(Some(SmartWorkerCommand::Sync(new_config))) => {
                    config = new_config;
                    pending.retain(|name, _| config.targets.contains_key(name));
                    statuses.retain(|name, _| config.targets.contains_key(name));
                    sent_states.retain(|name, _| config.targets.contains_key(name));
                    continue;
                }
                Ok(None) => return,
            }
        }

        // Send the oldest pending target first; jobs for other targets
        // remain queued (each target still sees only its latest job).
        let target_name = pending.keys().next().cloned().unwrap_or_default();
        let Some(job) = pending.remove(&target_name) else {
            continue;
        };

        let result = send_target(transport.as_ref(), &config, &target_name, &job).await;

        let now = now_fn();
        let entry = statuses.entry(target_name.clone()).or_default();
        match &result {
            Ok(()) => {
                entry.last_send_at = Some(now);
                entry.last_error = None;
                // A completed send reasserts control: any manual-change
                // back-off for this target is over (#91 expiry recalibration
                // and sync-now both land here).
                entry.backed_off_until = None;
                entry.backed_off_reason = None;
            }
            Err(e) => {
                entry.last_error = Some(e.clone());
                warn!(target = %target_name, error = %e, "smart-light send failed");
            }
        }

        // Build the policy-facing outcome: light states only on success,
        // excluding lights skipped for back-off (#91) — a sibling's send
        // must not re-stamp or clear a backed-off light's state.
        let light_states = if result.is_ok() {
            config
                .targets
                .get(&target_name)
                .map(|t| {
                    // Capability-driven sent states (#90): kelvin is
                    // recorded only for colour-temperature lights.
                    let caps = t.hue_capabilities();
                    let mut states = sent_states_for_target(t, &job.desired, &caps);
                    states.retain(|id, _| !job.skip_lights.contains(id));
                    states
                })
                .unwrap_or_default()
        } else {
            BTreeMap::new()
        };
        // Remember the sent baseline for divergence polling (#91);
        // webhook targets carry no per-light states and never poll.
        // Skipped lights keep their previous baseline (including any
        // standing back-off) across a sibling's send.
        if result.is_ok() && !light_states.is_empty() {
            let mut stamped = light_states.clone();
            for state in stamped.values_mut() {
                state.sent_at = Some(now);
                state.backoff_until = None;
            }
            if let Some(prev) = sent_states.get(&target_name) {
                for skipped in &job.skip_lights {
                    if let Some(prev_state) = prev.get(skipped) {
                        stamped.insert(skipped.clone(), prev_state.clone());
                    }
                }
            }
            sent_states.insert(target_name.clone(), stamped);
        }
        let _ = evt_tx.send(SmartWorkerEvent::SendOutcome {
            target: target_name,
            desired: job.desired.clone(),
            light_states,
            skip_lights: job.skip_lights.clone(),
            result,
        });
        report_status(&statuses, &config, &evt_tx, now);
    }
}

// ---------------------------------------------------------------------------
// Production HTTP transport (reqwest, rustls, no redirects)
// ---------------------------------------------------------------------------

/// reqwest-backed transport for webhook and WLED endpoints.
///
/// - TLS via rustls for `https://` LAN endpoints.
/// - Per-request timeout ([`REQUEST_TIMEOUT`]) on every call.
/// - Redirects are NOT followed: a local endpoint must never bounce a
///   Master-state payload to a non-local host.
/// - Only `http`/`https` schemes reach the wire (send-time validation).
pub struct HttpSmartTransport {
    client: reqwest::Client,
}

impl HttpSmartTransport {
    /// Builds the no-redirect, connect-timeout client. A builder failure
    /// is propagated to the caller, which disables smart lighting with a
    /// structured warning (the same failure-isolation posture as other
    /// optional subsystems) — never silently replaced with a default
    /// client, which would restore redirect-following and drop the
    /// connect timeout, breaking the local-only contract.
    pub fn new() -> Result<Self, reqwest::Error> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(3))
            .build()?;
        Ok(Self { client })
    }
}

impl HttpSmartTransport {
    /// One JSON request/response round-trip with local-endpoint
    /// re-validation before any socket opens, per-request timeout, no
    /// redirects (client policy), and status-based retry classification.
    /// Shared by the Hue Bridge API (#90) and readback polling (#91);
    /// `host_label`/`source_label` keep error strings device-shaped.
    async fn request_json(
        &self,
        method: &str,
        endpoint: &str,
        body: Option<&serde_json::Value>,
        host_label: &str,
        source_label: &str,
    ) -> Result<serde_json::Value, SmartSendError> {
        let parsed = reqwest::Url::parse(endpoint)
            .map_err(|e| SmartSendError::fatal(format!("invalid endpoint url: {e}")))?;
        if parsed.scheme() != "http" && parsed.scheme() != "https" {
            return Err(SmartSendError::fatal(
                "endpoint scheme must be http or https",
            ));
        }
        let host = parsed.host_str().unwrap_or("");
        if !is_local_endpoint_host(host) {
            return Err(SmartSendError::fatal(format!(
                "{host_label} '{host}' is not a local destination"
            )));
        }
        let mut rb = match method {
            "PUT" => self.client.put(parsed.clone()),
            "GET" => self.client.get(parsed.clone()),
            "DELETE" => self.client.delete(parsed.clone()),
            _ => self.client.post(parsed.clone()),
        }
        .timeout(REQUEST_TIMEOUT);
        if let Some(body) = body {
            rb = rb.json(body);
        }
        let resp = rb
            .send()
            .await
            .map_err(|e| transport_err(&format!("{source_label} request failed"), e))?;
        let status = resp.status();
        if status.is_server_error() {
            return Err(SmartSendError::retryable(format!(
                "HTTP {} from {source_label}",
                status.as_u16()
            )));
        }
        if !status.is_success() {
            return Err(SmartSendError::fatal(format!(
                "HTTP {} from {source_label}",
                status.as_u16()
            )));
        }
        resp.json::<serde_json::Value>().await.map_err(|e| {
            SmartSendError::fatal(format!("{source_label} returned non-JSON response: {e}"))
        })
    }
}

/// Parses a Hue `GET /api/<token>/lights/<id>` body into readback state
/// (#91): `state.on`, `state.bri` (vendor 1..=254), `state.ct` (mirek).
/// Malformed bodies decode to `None`, never a panic.
fn parse_hue_readback(value: &serde_json::Value) -> Option<SmartReadback> {
    let state = value.get("state")?;
    let on = state.get("on")?.as_bool()?;
    let bri = state.get("bri")?.as_f64()?;
    let brightness_percent = ((bri - 1.0).clamp(0.0, 253.0) / 253.0 * 100.0).round() as u8;
    let kelvin = state
        .get("ct")
        .and_then(|ct| ct.as_f64())
        .filter(|ct| *ct > 0.0)
        .map(|ct| 1_000_000.0 / ct);
    Some(SmartReadback {
        on,
        kelvin,
        brightness_percent,
    })
}

/// Parses a WLED `GET /json/state` body into readback state (#91):
/// top-level `on`/`bri` (0..=255) plus segment 0 `ct` in kelvin when
/// present. Malformed bodies decode to `None`, never a panic.
fn parse_wled_readback(value: &serde_json::Value) -> Option<SmartReadback> {
    let on = value.get("on")?.as_bool()?;
    let brightness_percent = value
        .get("bri")
        .and_then(|bri| bri.as_f64())
        .map(|bri| (bri.clamp(0.0, 255.0) / 255.0 * 100.0).round() as u8)
        .unwrap_or(100);
    let kelvin = value
        .get("seg")
        .and_then(|seg| seg.get(0))
        .and_then(|seg| seg.get("ct"))
        .and_then(|ct| ct.as_f64());
    Some(SmartReadback {
        on,
        kelvin,
        brightness_percent,
    })
}

fn transport_err(context: &str, err: reqwest::Error) -> SmartSendError {
    if err.is_timeout() {
        SmartSendError::retryable(format!("{context}: timeout"))
    } else if err.is_connect() {
        SmartSendError::retryable(format!("{context}: connect failed"))
    } else {
        SmartSendError::fatal(format!("{context}: {err}"))
    }
}

impl SmartTransport for HttpSmartTransport {
    fn send<'a>(
        &'a self,
        req: &'a SmartSendRequest,
    ) -> SmartTransportFuture<'a, Result<serde_json::Value, SmartSendError>> {
        Box::pin(async move {
            let url = req.endpoint.as_str();
            let parsed = reqwest::Url::parse(url)
                .map_err(|e| SmartSendError::fatal(format!("invalid endpoint url: {e}")))?;
            if parsed.scheme() != "http" && parsed.scheme() != "https" {
                return Err(SmartSendError::fatal(
                    "endpoint scheme must be http or https",
                ));
            }
            let mut rb = match req.method {
                "PUT" => self.client.put(parsed.clone()),
                "GET" => self.client.get(parsed.clone()),
                "DELETE" => self.client.delete(parsed.clone()),
                _ => self.client.post(parsed.clone()),
            }
            .timeout(REQUEST_TIMEOUT);
            if let Some(body) = &req.body {
                rb = rb.json(body);
            }
            if let Some(secret) = &req.bearer {
                rb = rb.bearer_auth(secret);
            }
            let resp = rb
                .send()
                .await
                .map_err(|e| transport_err("request failed", e))?;
            let status = resp.status();
            // Drain the body so the connection can be reused; contents are
            // never logged (they may echo request data).
            let _ = resp.bytes().await;
            if status.is_success() {
                Ok(serde_json::json!({ "status": status.as_u16() }))
            } else if status.is_server_error() {
                Err(SmartSendError::retryable(format!(
                    "HTTP {} from endpoint",
                    status.as_u16()
                )))
            } else {
                Err(SmartSendError::fatal(format!(
                    "HTTP {} from endpoint",
                    status.as_u16()
                )))
            }
        })
    }

    fn hue_api<'a>(
        &'a self,
        method: &'a str,
        endpoint: &'a str,
        body: Option<&'a serde_json::Value>,
    ) -> SmartTransportFuture<'a, Result<serde_json::Value, HueApiError>> {
        Box::pin(async move {
            // Only the manually-entered Bridge host may be addressed:
            // locality is re-validated before any socket is opened (#90).
            // Bridge error arrays ride 200 responses (pairing); the pure
            // core parser classifies them.
            self.request_json(method, endpoint, body, "hue host", "bridge")
                .await
                .map_err(|e| {
                    if e.retryable {
                        HueApiError::retryable(e.message)
                    } else {
                        HueApiError::fatal(e.message)
                    }
                })
        })
    }

    fn read_state<'a>(
        &'a self,
        target: &'a SmartTargetConfig,
        light_id: &'a str,
    ) -> SmartTransportFuture<'a, Result<Option<SmartReadback>, SmartSendError>> {
        Box::pin(async move {
            match target {
                SmartTargetConfig::Hue(t) => {
                    if t.api_user_token.trim().is_empty() {
                        return Err(SmartSendError::fatal("hue target has no api_user_token"));
                    }
                    let endpoint =
                        hue_api_url(&t.host, &t.api_user_token, &format!("/lights/{light_id}"));
                    let value = self
                        .request_json("GET", &endpoint, None, "hue host", "bridge")
                        .await?;
                    Ok(parse_hue_readback(&value))
                }
                SmartTargetConfig::Wled(t) => {
                    let host = t.host.trim().trim_end_matches('.');
                    let endpoint = format!("http://{host}/json/state");
                    let value = self
                        .request_json("GET", &endpoint, None, "wled host", "wled device")
                        .await?;
                    Ok(parse_wled_readback(&value))
                }
                // Fire-only: no wire read is ever attempted (#91).
                SmartTargetConfig::Webhook(_) => Ok(None),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    use lumos_core::smart_lighting::{SmartLightConfig, SmartLightingConfig, SmartTargetConfig};

    fn desired(on: bool, kelvin: f64, pct: u8) -> SmartDesiredState {
        SmartDesiredState {
            on,
            kelvin,
            brightness_percent: pct,
            kind: SmartSendKind::Full,
        }
    }

    fn webhook_target(url: &str, secret: &str) -> SmartTargetConfig {
        SmartTargetConfig::Webhook(WebhookTargetConfig {
            name: "ha".to_string(),
            url: url.to_string(),
            bearer_secret: secret.to_string(),
            dusk_to_dawn: false,
            recalibration: SmartRecalibration::default(),
            enabled: true,
        })
    }

    fn wled_target(host: &str) -> SmartTargetConfig {
        SmartTargetConfig::Wled(WledTargetConfig {
            name: "strip".to_string(),
            host: host.to_string(),
            light: SmartLightConfig {
                id: String::new(),
                enabled: true,
                dusk_to_dawn: false,
                recalibration: SmartRecalibration {
                    min_percent: 10,
                    max_percent: 90,
                },
            },
            enabled: true,
        })
    }

    fn hue_target(host: &str, token: &str) -> SmartTargetConfig {
        SmartTargetConfig::Hue(HueTargetConfig {
            name: "bridge".to_string(),
            host: host.to_string(),
            api_user_token: token.to_string(),
            lights: vec![
                SmartLightConfig {
                    id: "hue-1".to_string(),
                    enabled: true,
                    dusk_to_dawn: false,
                    recalibration: SmartRecalibration::default(),
                },
                SmartLightConfig {
                    id: "hue-2".to_string(),
                    enabled: true,
                    dusk_to_dawn: false,
                    recalibration: SmartRecalibration::default(),
                },
            ],
            enabled: true,
            capabilities: [
                (
                    "hue-1".to_string(),
                    HueLightRuntime {
                        name: "Lamp 1".to_string(),
                        light_type: "Extended color light".to_string(),
                        modelid: "LCT001".to_string(),
                        reachable: true,
                        capability: SmartLightCapability::ColorTemperature {
                            mirek_min: 153,
                            mirek_max: 500,
                        },
                    },
                ),
                (
                    "hue-2".to_string(),
                    HueLightRuntime {
                        name: "Lamp 2".to_string(),
                        light_type: "Color temperature light".to_string(),
                        modelid: "LTW001".to_string(),
                        reachable: true,
                        capability: SmartLightCapability::ColorTemperature {
                            mirek_min: 153,
                            mirek_max: 500,
                        },
                    },
                ),
            ]
            .into_iter()
            .collect(),
        })
    }

    fn config_with(targets: Vec<(&str, SmartTargetConfig)>) -> SmartLightingConfig {
        let mut cfg = SmartLightingConfig {
            enabled: true,
            ..SmartLightingConfig::default()
        };
        for (name, t) in targets {
            cfg.targets.insert(name.to_string(), t);
        }
        cfg
    }

    fn job(target: &str, d: SmartDesiredState) -> SmartSendJob {
        SmartSendJob {
            target: target.to_string(),
            desired: d,
            phase: SolarPhase::Night,
            skip_lights: Vec::new(),
        }
    }

    /// Recording mock transport: captures every request, can be scripted
    /// to fail a number of times before succeeding, and can gate sends
    /// behind a `Notify` for deterministic coalescing tests.
    #[derive(Default)]
    struct MockTransport {
        requests: Mutex<Vec<SmartSendRequest>>,
        fail_times: Mutex<u32>,
        fail_with: Mutex<Option<SmartSendError>>,
        hang: bool,
        gate: Mutex<Option<Arc<tokio::sync::Notify>>>,
        gate_remaining: Mutex<u32>,
        fail_targets: Mutex<BTreeMap<String, SmartSendError>>,
        readbacks: Mutex<BTreeMap<String, Result<Option<SmartReadback>, SmartSendError>>>,
        read_calls: Mutex<Vec<String>>,
    }

    impl MockTransport {
        /// Arms the gate: the next `n` sends block until `release_gate`.
        fn gate(&self, n: u32) -> Arc<tokio::sync::Notify> {
            let notify = Arc::new(tokio::sync::Notify::new());
            *self.gate.lock().unwrap() = Some(notify.clone());
            *self.gate_remaining.lock().unwrap() = n;
            notify
        }

        fn release_gate(&self) {
            if let Some(n) = self.gate.lock().unwrap().clone() {
                // notify_one stores a permit, so a sender that has not yet
                // reached notified().await is still woken.
                n.notify_one();
            }
        }
    }

    impl MockTransport {
        fn requests(&self) -> Vec<SmartSendRequest> {
            self.requests.lock().unwrap().clone()
        }

        /// Script a permanent failure for requests to `target` only.
        fn fail_target(&self, target: &str, err: SmartSendError) {
            self.fail_targets
                .lock()
                .unwrap()
                .insert(target.to_string(), err);
        }

        fn fail_next(&self, n: u32, err: SmartSendError) {
            *self.fail_times.lock().unwrap() = n;
            *self.fail_with.lock().unwrap() = Some(err);
        }

        /// Script the readback returned for one light id (#91 polling).
        fn script_readback(
            &self,
            light_id: &str,
            read: Result<Option<SmartReadback>, SmartSendError>,
        ) {
            self.readbacks
                .lock()
                .unwrap()
                .insert(light_id.to_string(), read);
        }

        /// `(target_name:light_id)` read_state calls, in order.
        fn read_calls(&self) -> Vec<String> {
            self.read_calls.lock().unwrap().clone()
        }
    }

    impl SmartTransport for MockTransport {
        fn send<'a>(
            &'a self,
            req: &'a SmartSendRequest,
        ) -> SmartTransportFuture<'a, Result<serde_json::Value, SmartSendError>> {
            Box::pin(async move {
                if self.hang {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                }
                let gated = {
                    let notify = self.gate.lock().unwrap().clone();
                    let mut remaining = self.gate_remaining.lock().unwrap();
                    if let Some(notify) = notify
                        && *remaining > 0
                    {
                        *remaining -= 1;
                        Some(notify)
                    } else {
                        None
                    }
                };
                if let Some(notify) = gated {
                    // Wait until the test releases the gate; notified()
                    // is registered before the check to avoid a missed
                    // wakeup.
                    let notified = notify.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    notified.await;
                }
                self.requests.lock().unwrap().push(req.clone());
                if let Some(err) = self.fail_targets.lock().unwrap().get(&req.target).cloned() {
                    return Err(err);
                }
                let mut fails = self.fail_times.lock().unwrap();
                if *fails > 0 {
                    *fails -= 1;
                    let err = self
                        .fail_with
                        .lock()
                        .unwrap()
                        .clone()
                        .unwrap_or_else(|| SmartSendError::retryable("mock failure"));
                    return Err(err);
                }
                Ok(serde_json::json!({ "ok": true }))
            })
        }

        fn read_state<'a>(
            &'a self,
            target: &'a SmartTargetConfig,
            light_id: &'a str,
        ) -> SmartTransportFuture<'a, Result<Option<SmartReadback>, SmartSendError>> {
            Box::pin(async move {
                self.read_calls
                    .lock()
                    .unwrap()
                    .push(format!("{}:{light_id}", target.name()));
                self.readbacks
                    .lock()
                    .unwrap()
                    .get(light_id)
                    .cloned()
                    .unwrap_or(Ok(None))
            })
        }
    }

    // -- webhook sends ----------------------------------------------------

    #[tokio::test]
    async fn webhook_send_posts_master_state_json_with_bearer() {
        let transport = MockTransport::default();
        let cfg = config_with(vec![(
            "ha",
            webhook_target("http://192.168.1.20:8123/api/webhook/lumos", "hook-secret"),
        )]);
        let j = job("ha", desired(true, 3400.0, 60));
        let res = send_target(&transport, &cfg, "ha", &j).await;
        assert!(res.is_ok(), "send failed: {res:?}");

        let reqs = transport.requests();
        assert_eq!(reqs.len(), 1);
        let req = &reqs[0];
        assert_eq!(req.method, "POST");
        assert_eq!(req.kind, "webhook");
        assert_eq!(req.bearer.as_deref(), Some("hook-secret"));
        let body = req.body.as_ref().unwrap();
        assert_eq!(body["source"], "lumos");
        assert_eq!(body["on"], true);
        assert_eq!(body["brightness_percent"], 60);
        assert_eq!(body["kelvin"], 3400);
        assert!(body["rgb"].is_array());
    }

    #[tokio::test]
    async fn webhook_send_without_secret_omits_bearer() {
        let transport = MockTransport::default();
        let cfg = config_with(vec![(
            "ha",
            webhook_target("http://192.168.1.20:8123/api/webhook/x", ""),
        )]);
        let j = job("ha", desired(false, 6500.0, 100));
        send_target(&transport, &cfg, "ha", &j).await.unwrap();
        let reqs = transport.requests();
        assert_eq!(reqs.len(), 1);
        assert!(reqs[0].bearer.is_none());
        assert_eq!(reqs[0].body.as_ref().unwrap()["on"], false);
    }

    // -- WLED sends ---------------------------------------------------------

    /// F3 regression: a Hue light skipped for manual-change back-off
    /// receives no request while its sibling on the same bridge still
    /// sends.
    #[tokio::test]
    async fn hue_send_skips_backed_off_light_but_sends_sibling() {
        let transport = MockTransport::default();
        let cfg = config_with(vec![("bridge", hue_target("192.168.1.10", "tok"))]);
        let mut j = job("bridge", desired(true, 3000.0, 50));
        j.skip_lights = vec!["hue-1".to_string()];
        send_target(&transport, &cfg, "bridge", &j).await.unwrap();

        let reqs = transport.requests();
        assert_eq!(reqs.len(), 1, "only the non-backed-off sibling sends");
        assert!(
            reqs[0].endpoint.contains("/lights/hue-2/state"),
            "sibling hue-2 must be addressed, got {}",
            reqs[0].endpoint
        );
    }

    /// F4: webhook recalibration bounds the payload percent and the
    /// per-target dusk-to-dawn flag forces `on: false` on the day side.
    #[tokio::test]
    async fn webhook_send_applies_recalibration_and_dusk_gating() {
        let transport = MockTransport::default();
        let mut t = webhook_target("http://192.168.1.20:8123/api/webhook/lumos", "");
        if let SmartTargetConfig::Webhook(w) = &mut t {
            w.dusk_to_dawn = true;
            w.recalibration = SmartRecalibration {
                min_percent: 0,
                max_percent: 20,
            };
        }
        let cfg = config_with(vec![("ha", t)]);

        // Day phase: dusk-to-dawn forces off; recalibration caps 100 -> 20.
        let mut j = job("ha", desired(true, 6500.0, 100));
        j.phase = SolarPhase::Day;
        send_target(&transport, &cfg, "ha", &j).await.unwrap();
        let body = transport.requests()[0].body.clone().unwrap();
        assert_eq!(body["on"], false);
        assert_eq!(body["brightness_percent"], 20);

        // Night phase: on follows the Master state, recalibration applies.
        let j = job("ha", desired(true, 6500.0, 100));
        send_target(&transport, &cfg, "ha", &j).await.unwrap();
        let reqs = transport.requests();
        let body = reqs[1].body.as_ref().unwrap();
        assert_eq!(body["on"], true);
        assert_eq!(body["brightness_percent"], 20);
    }

    #[tokio::test]
    async fn wled_send_applies_recalibration_and_dusk_gating() {
        let transport = MockTransport::default();
        // Recalibration 10..=90: input 50% maps to ~50% output.
        let cfg = config_with(vec![("strip", wled_target("192.168.1.30"))]);
        let j = job("strip", desired(true, 4000.0, 50));
        send_target(&transport, &cfg, "strip", &j).await.unwrap();

        let reqs = transport.requests();
        assert_eq!(reqs.len(), 1);
        let req = &reqs[0];
        assert_eq!(req.method, "POST");
        assert!(req.endpoint.ends_with("/json/state"));
        let body = req.body.as_ref().unwrap();
        assert_eq!(body["on"], true);
        // bri = 1 + round(50*254/100) = 128
        assert_eq!(body["bri"], 128);
        let seg = &body["seg"][0];
        assert_eq!(seg["on"], true);
        assert_eq!(seg["ct"], 4000);
        assert_eq!(seg["col"][0].as_array().unwrap().len(), 3);
        assert_eq!(seg["fx"], 0);
    }

    #[tokio::test]
    async fn wled_dusk_to_dawn_day_phase_sends_off() {
        let transport = MockTransport::default();
        let mut t = wled_target("192.168.1.30");
        if let SmartTargetConfig::Wled(w) = &mut t {
            w.light.dusk_to_dawn = true;
        }
        let cfg = config_with(vec![("strip", t)]);
        // Day phase: per-light dusk gate forces the device off.
        let mut j = job("strip", desired(true, 4000.0, 80));
        j.phase = SolarPhase::Day;
        send_target(&transport, &cfg, "strip", &j).await.unwrap();
        let reqs = transport.requests();
        assert_eq!(reqs.len(), 1);
        let body = reqs[0].body.as_ref().unwrap();
        assert_eq!(body["on"], false);
        assert_eq!(body["seg"][0]["on"], false);
    }

    #[tokio::test]
    async fn wled_night_phase_sends_on_with_color() {
        let transport = MockTransport::default();
        let mut t = wled_target("192.168.1.30");
        if let SmartTargetConfig::Wled(w) = &mut t {
            w.light.dusk_to_dawn = true;
        }
        let cfg = config_with(vec![("strip", t)]);
        let j = job("strip", desired(true, 2200.0, 30));
        send_target(&transport, &cfg, "strip", &j).await.unwrap();
        let body = transport.requests()[0].body.clone().unwrap();
        assert_eq!(body["on"], true);
        assert_eq!(body["seg"][0]["ct"], 2200);
    }

    // -- Hue sends -----------------------------------------------------------

    #[tokio::test]
    async fn hue_send_puts_per_light_state_with_mirek() {
        let transport = MockTransport::default();
        let cfg = config_with(vec![("bridge", hue_target("192.168.1.10", "tok"))]);
        let j = job("bridge", desired(true, 3000.0, 50));
        send_target(&transport, &cfg, "bridge", &j).await.unwrap();

        let reqs = transport.requests();
        assert_eq!(reqs.len(), 2);
        for (i, light_id) in ["hue-1", "hue-2"].iter().enumerate() {
            let req = &reqs[i];
            assert_eq!(req.method, "PUT");
            assert_eq!(req.kind, "hue");
            assert!(
                req.endpoint
                    .contains(&format!("/api/tok/lights/{light_id}/state")),
                "endpoint {} missing light {light_id}",
                req.endpoint
            );
            let body = req.body.as_ref().unwrap();
            assert_eq!(body["on"], true);
            assert_eq!(body["bri"], 128); // 50% -> 1 + 0.5*253 = 127.5 -> 128
            assert_eq!(body["ct"], kelvin_to_mirek(3000.0, 153, 500));
            // Bridge transition spans the 15s send interval (100 ms units).
            assert_eq!(body["transitiontime"], 150);
        }
    }

    #[tokio::test]
    async fn hue_dusk_off_sends_on_false_only() {
        let transport = MockTransport::default();
        let mut t = hue_target("192.168.1.10", "tok");
        if let SmartTargetConfig::Hue(h) = &mut t {
            h.lights[0].dusk_to_dawn = true;
        }
        let cfg = config_with(vec![("bridge", t)]);
        let mut j = job("bridge", desired(true, 3000.0, 50));
        j.phase = SolarPhase::Day;
        send_target(&transport, &cfg, "bridge", &j).await.unwrap();

        let reqs = transport.requests();
        assert_eq!(reqs.len(), 2);
        // hue-1 is dusk-gated off; hue-2 follows the master (on).
        let b1 = reqs[0].body.as_ref().unwrap();
        let b2 = reqs[1].body.as_ref().unwrap();
        assert_eq!(b1["on"], false);
        assert!(b1.get("bri").is_none());
        assert_eq!(b2["on"], true);
    }

    // -- Hue pairing / listing / deletion (#90) ------------------------------

    /// Scripted Hue API transport: queued hue_api responses, recorded
    /// (method, endpoint, body) calls. Localhost-shaped endpoints only.
    #[derive(Default)]
    struct HueMockTransport {
        hue_responses: Mutex<std::collections::VecDeque<Result<serde_json::Value, HueApiError>>>,
        hue_requests: Mutex<Vec<(String, String, Option<serde_json::Value>)>>,
    }

    impl HueMockTransport {
        fn queue(&self, value: serde_json::Value) {
            self.hue_responses.lock().unwrap().push_back(Ok(value));
        }
        fn calls(&self) -> Vec<(String, String, Option<serde_json::Value>)> {
            self.hue_requests.lock().unwrap().clone()
        }
    }

    impl SmartTransport for HueMockTransport {
        fn send<'a>(
            &'a self,
            _req: &'a SmartSendRequest,
        ) -> SmartTransportFuture<'a, Result<serde_json::Value, SmartSendError>> {
            Box::pin(async { Ok(serde_json::json!({ "ok": true })) })
        }

        fn hue_api<'a>(
            &'a self,
            method: &'a str,
            endpoint: &'a str,
            body: Option<&'a serde_json::Value>,
        ) -> SmartTransportFuture<'a, Result<serde_json::Value, HueApiError>> {
            Box::pin(async move {
                self.hue_requests.lock().unwrap().push((
                    method.to_string(),
                    endpoint.to_string(),
                    body.cloned(),
                ));
                self.hue_responses
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| Ok(serde_json::json!({})))
            })
        }
    }

    fn link_error() -> serde_json::Value {
        serde_json::json!([{ "error": { "type": 101, "description": "link button not pressed" } }])
    }

    #[tokio::test]
    async fn hue_pairing_succeeds_within_link_button_window() {
        let transport = HueMockTransport::default();
        transport.queue(link_error());
        transport.queue(link_error());
        transport.queue(serde_json::json!([{ "success": { "username": "paired-token-1" } }]));
        let token = pair_hue_bridge(
            &transport,
            "192.168.1.10",
            Duration::from_secs(5),
            Duration::from_millis(1),
            &Utc::now,
        )
        .await
        .expect("pairing succeeds once the button is pressed");
        assert_eq!(token, "paired-token-1");
        let calls = transport.calls();
        assert_eq!(calls.len(), 3);
        for (method, endpoint, body) in &calls {
            assert_eq!(method, "POST");
            assert_eq!(endpoint, "http://192.168.1.10/api");
            assert_eq!(body.as_ref().unwrap()["devicetype"], "lumos#daemon");
            // Local only: no cloud discovery, no SSDP/mDNS traffic.
            assert!(!endpoint.contains("meethue"));
            assert!(!endpoint.contains("discovery"));
        }
    }

    #[tokio::test]
    async fn hue_pairing_timeout_and_refusal_store_no_token() {
        let transport = HueMockTransport::default();
        for _ in 0..20 {
            transport.queue(link_error());
        }
        let err = pair_hue_bridge(
            &transport,
            "192.168.1.10",
            Duration::from_millis(30),
            Duration::from_millis(5),
            &Utc::now,
        )
        .await
        .expect_err("unpressed link button times out");
        assert!(err.message.contains("timed out"), "{err}");

        let refused = HueMockTransport::default();
        refused
            .queue(serde_json::json!([{ "error": { "type": 7, "description": "invalid value" } }]));
        let err = pair_hue_bridge(
            &refused,
            "192.168.1.10",
            Duration::from_secs(5),
            Duration::from_millis(1),
            &Utc::now,
        )
        .await
        .expect_err("bridge refusal surfaces immediately");
        assert!(err.message.contains("invalid value"), "{err}");
        assert_eq!(refused.calls().len(), 1);

        // Public destinations never reach the wire.
        let public = HueMockTransport::default();
        assert!(
            pair_hue_bridge(
                &public,
                "8.8.8.8",
                Duration::from_secs(1),
                Duration::from_millis(1),
                &Utc::now,
            )
            .await
            .is_err()
        );
        assert!(public.calls().is_empty());
    }

    #[tokio::test]
    async fn hue_listing_captures_capabilities_and_delete_uses_whitelist() {
        let transport = HueMockTransport::default();
        transport.queue(serde_json::json!({
            "1": { "name": "Desk", "type": "Extended color light", "modelid": "LCT001",
                   "state": { "reachable": true },
                   "capabilities": { "control": { "ct": { "min": 200, "max": 400 } } } },
            "2": { "name": "Hall", "type": "Dimmable light", "modelid": "LWB004",
                   "state": { "reachable": true } }
        }));
        let lights = list_hue_lights(&transport, "192.168.1.10", "tok-9")
            .await
            .expect("listing succeeds");
        assert_eq!(lights["1"].name, "Desk");
        assert_eq!(
            lights["1"].capability,
            SmartLightCapability::ColorTemperature {
                mirek_min: 200,
                mirek_max: 400
            }
        );
        assert_eq!(lights["2"].capability, SmartLightCapability::BrightnessOnly);
        assert_eq!(
            transport.calls()[0].1,
            "http://192.168.1.10/api/tok-9/lights"
        );

        transport.queue(serde_json::json!([{ "success": "/config/whitelist/tok-9 deleted" }]));
        delete_hue_bridge_user(&transport, "192.168.1.10", "tok-9")
            .await
            .expect("bridge-side deletion succeeds");
        let delete_call = &transport.calls()[1];
        assert_eq!(delete_call.0, "DELETE");
        assert_eq!(
            delete_call.1,
            "http://192.168.1.10/api/tok-9/config/whitelist/tok-9"
        );
    }

    #[tokio::test]
    async fn hue_send_is_capability_driven_and_skips_unselected() {
        let transport = MockTransport::default();
        let mut t = hue_target("192.168.1.10", "tok");
        if let SmartTargetConfig::Hue(h) = &mut t {
            // hue-2 is white-only; hue-3 is configured but not selected.
            h.capabilities.get_mut("hue-2").unwrap().capability =
                SmartLightCapability::BrightnessOnly;
            h.lights[0].recalibration = SmartRecalibration {
                min_percent: 10,
                max_percent: 90,
            };
            h.lights.push(SmartLightConfig {
                id: "hue-3".to_string(),
                enabled: false,
                dusk_to_dawn: false,
                recalibration: SmartRecalibration::default(),
            });
        }
        let cfg = config_with(vec![("bridge", t)]);
        // 9000K: mirek 111 clamps to hue-1's reported 153 floor. The
        // recalibration endpoints bound OUTPUT (F2): 90% input over
        // 10..=90 emits 10 + 0.9 * 80 = 82%, scaling to bri 208.
        let j = job("bridge", desired(true, 9000.0, 90));
        send_target(&transport, &cfg, "bridge", &j).await.unwrap();

        let reqs = transport.requests();
        assert_eq!(reqs.len(), 2, "unselected hue-3 must receive zero calls");
        let b1 = reqs[0].body.as_ref().unwrap();
        assert_eq!(b1["bri"], 208);
        assert_eq!(b1["ct"], 153);
        assert_eq!(b1["transitiontime"], 150);
        let b2 = reqs[1].body.as_ref().unwrap();
        assert_eq!(b2["on"], true);
        assert!(
            b2.get("ct").is_none(),
            "white-only light never receives colour"
        );
        assert!(
            reqs.iter().all(|r| !r.endpoint.contains("hue-3")),
            "no call may address the unselected light"
        );
    }

    // -- retry / timeout / failure isolation -------------------------------

    #[tokio::test]
    async fn retryable_failure_retries_then_succeeds() {
        let transport = MockTransport::default();
        transport.fail_next(2, SmartSendError::retryable("timeout"));
        let cfg = config_with(vec![("ha", webhook_target("http://192.168.1.20/hook", ""))]);
        let j = job("ha", desired(true, 6500.0, 100));
        let res = send_target(&transport, &cfg, "ha", &j).await;
        assert!(res.is_ok());
        // 2 failures + 1 success = 3 requests.
        assert_eq!(transport.requests().len(), 3);
    }

    #[tokio::test]
    async fn fatal_failure_does_not_retry() {
        let transport = MockTransport::default();
        transport.fail_next(5, SmartSendError::fatal("HTTP 404"));
        let cfg = config_with(vec![("ha", webhook_target("http://192.168.1.20/hook", ""))]);
        let j = job("ha", desired(true, 6500.0, 100));
        let res = send_target(&transport, &cfg, "ha", &j).await;
        assert!(res.is_err());
        assert_eq!(transport.requests().len(), 1);
    }

    #[tokio::test]
    async fn exhausted_retries_report_error() {
        let transport = MockTransport::default();
        transport.fail_next(10, SmartSendError::retryable("timeout"));
        let cfg = config_with(vec![("ha", webhook_target("http://192.168.1.20/hook", ""))]);
        let j = job("ha", desired(true, 6500.0, 100));
        let res = send_target(&transport, &cfg, "ha", &j).await;
        assert!(res.is_err());
        assert_eq!(transport.requests().len(), MAX_SEND_ATTEMPTS as usize);
    }

    // -- local endpoint re-validation at send time --------------------------

    #[tokio::test]
    async fn public_webhook_url_rejected_at_send_time() {
        let transport = MockTransport::default();
        let cfg = config_with(vec![(
            "ha",
            webhook_target("https://evil.example.com/hook", ""),
        )]);
        let j = job("ha", desired(true, 6500.0, 100));
        let res = send_target(&transport, &cfg, "ha", &j).await;
        assert!(res.is_err());
        assert!(transport.requests().is_empty(), "no request may leave");
    }

    #[tokio::test]
    async fn public_wled_host_rejected_at_send_time() {
        let transport = MockTransport::default();
        let cfg = config_with(vec![("strip", wled_target("8.8.8.8"))]);
        let j = job("strip", desired(true, 6500.0, 100));
        let res = send_target(&transport, &cfg, "strip", &j).await;
        assert!(res.is_err());
        assert!(transport.requests().is_empty());
    }

    #[tokio::test]
    async fn missing_target_reports_error_without_sending() {
        let transport = MockTransport::default();
        let cfg = config_with(vec![]);
        let j = job("ghost", desired(true, 6500.0, 100));
        let res = send_target(&transport, &cfg, "ghost", &j).await;
        assert!(res.is_err());
        assert!(transport.requests().is_empty());
    }

    // -- worker: coalescing, isolation, shutdown ----------------------------

    async fn recv_event(rx: &mut mpsc::UnboundedReceiver<SmartWorkerEvent>) -> SmartWorkerEvent {
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("event timeout")
            .expect("channel closed")
    }

    async fn drain_events(
        rx: &mut mpsc::UnboundedReceiver<SmartWorkerEvent>,
    ) -> Vec<SmartWorkerEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            out.push(ev);
        }
        out
    }

    #[tokio::test]
    async fn worker_coalesces_to_latest_job_per_target() {
        let transport = Arc::new(MockTransport::default());
        // Gate exactly the first send so later jobs pile up behind it.
        transport.gate(1);
        let cfg = config_with(vec![("ha", webhook_target("http://192.168.1.20/hook", ""))]);
        let (worker, mut rx) = spawn_smart_light_worker(cfg, transport.clone(), Arc::new(Utc::now));
        let tx = worker.commands;
        let _ = recv_event(&mut rx).await; // initial status

        // Job 1 enters the worker and blocks inside the gated send.
        tx.send(SmartWorkerCommand::Send(job(
            "ha",
            desired(true, 6500.0, 10),
        )))
        .await
        .unwrap();
        // Wait until the worker is inside the blocked send.
        tokio::time::sleep(Duration::from_millis(20)).await;

        // Rapid Master changes arrive while the send is in flight. The
        // worker cannot drain them until the send completes, so they all
        // pile up in the channel.
        for pct in [20u8, 30, 40, 50] {
            tx.send(SmartWorkerCommand::Send(job(
                "ha",
                desired(true, 6500.0, pct),
            )))
            .await
            .unwrap();
        }

        // Release the gate: job 10 completes, then the worker drains the
        // whole burst into `pending` — latest-only coalescing keeps only
        // the newest (pct=50) and drops 20/30/40.
        transport.release_gate();

        // Wait for both SendOutcomes (job 10, then coalesced job 50).
        let mut outcomes = 0;
        for _ in 0..20 {
            match recv_event(&mut rx).await {
                SmartWorkerEvent::SendOutcome { .. } => {
                    outcomes += 1;
                    if outcomes == 2 {
                        break;
                    }
                }
                SmartWorkerEvent::Status(_) | SmartWorkerEvent::ManualChangeBackoff { .. } => {}
            }
        }
        assert_eq!(outcomes, 2);

        // Poll until both requests have landed.
        let mut reqs = transport.requests();
        for _ in 0..50 {
            if reqs.len() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
            reqs = transport.requests();
        }
        // Exactly two sends: the in-flight one (pct=10) plus the latest
        // coalesced one (pct=50). The 20/30/40 jobs were dropped.
        assert_eq!(reqs.len(), 2, "expected latest-only coalescing: {reqs:?}");
        let last_pct = reqs[1].body.as_ref().unwrap()["brightness_percent"]
            .as_u64()
            .unwrap();
        assert_eq!(last_pct, 50);
        drop(tx);
    }

    #[tokio::test]
    async fn worker_isolates_per_target_failures() {
        let transport = Arc::new(MockTransport::default());
        let cfg = config_with(vec![
            ("ha", webhook_target("http://192.168.1.20/hook", "")),
            ("strip", wled_target("192.168.1.30")),
        ]);
        let (worker, mut rx) = spawn_smart_light_worker(cfg, transport.clone(), Arc::new(Utc::now));
        let tx = worker.commands;
        let _ = recv_event(&mut rx).await;

        // The "ha" target fails permanently (fatal → no retry); "strip"
        // succeeds on its first request.
        transport.fail_target("ha", SmartSendError::fatal("HTTP 500"));

        tx.send(SmartWorkerCommand::Send(job(
            "ha",
            desired(true, 6500.0, 80),
        )))
        .await
        .unwrap();
        tx.send(SmartWorkerCommand::Send(job(
            "strip",
            desired(true, 4000.0, 60),
        )))
        .await
        .unwrap();

        let mut outcomes: Vec<(String, bool)> = Vec::new();
        for _ in 0..10 {
            match recv_event(&mut rx).await {
                SmartWorkerEvent::SendOutcome { target, result, .. } => {
                    outcomes.push((target, result.is_ok()));
                    if outcomes.len() == 2 {
                        break;
                    }
                }
                SmartWorkerEvent::Status(_) | SmartWorkerEvent::ManualChangeBackoff { .. } => {}
            }
        }
        assert_eq!(outcomes.len(), 2);
        // Exactly one target failed; the other succeeded — failure is
        // isolated per target and never blocks the sibling.
        let ok_count = outcomes.iter().filter(|(_, ok)| *ok).count();
        assert_eq!(ok_count, 1);
        drop(tx);
    }

    #[tokio::test]
    async fn worker_shutdown_and_disable_send_nothing() {
        let transport = Arc::new(MockTransport::default());
        let cfg = config_with(vec![("ha", webhook_target("http://192.168.1.20/hook", ""))]);
        let (worker, mut rx) = spawn_smart_light_worker(cfg, transport.clone(), Arc::new(Utc::now));
        let tx = worker.commands;
        let _ = recv_event(&mut rx).await;

        // Shutdown with a pending job: the job must NOT be sent.
        tx.send(SmartWorkerCommand::Send(job(
            "ha",
            desired(true, 6500.0, 80),
        )))
        .await
        .unwrap();
        tx.send(SmartWorkerCommand::Shutdown).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(transport.requests().is_empty(), "shutdown must not send");
        let _ = drain_events(&mut rx).await;
    }

    #[tokio::test]
    async fn worker_sync_replaces_config_and_prunes_targets() {
        let transport = Arc::new(MockTransport::default());
        let cfg = config_with(vec![("ha", webhook_target("http://192.168.1.20/hook", ""))]);
        let (worker, mut rx) = spawn_smart_light_worker(cfg, transport.clone(), Arc::new(Utc::now));
        let tx = worker.commands;
        let _ = recv_event(&mut rx).await;

        // Sync to a config with no targets: pending job for "ha" is pruned.
        tx.send(SmartWorkerCommand::Send(job(
            "ha",
            desired(true, 6500.0, 80),
        )))
        .await
        .unwrap();
        tx.send(SmartWorkerCommand::Sync(SmartLightingConfig {
            enabled: true,
            ..SmartLightingConfig::default()
        }))
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(transport.requests().is_empty());
        drop(tx);
    }

    // -- manual-change back-off polling (#91) --------------------------------

    fn sent_state(
        on: bool,
        kelvin: Option<f64>,
        pct: u8,
        sent_at: Option<DateTime<Utc>>,
    ) -> lumos_core::smart_lighting::SmartSentState {
        lumos_core::smart_lighting::SmartSentState {
            on,
            kelvin,
            brightness_percent: pct,
            sent_at,
            backoff_until: None,
        }
    }

    fn readback(on: bool, kelvin: Option<f64>, pct: u8) -> SmartReadback {
        SmartReadback {
            on,
            kelvin,
            brightness_percent: pct,
        }
    }

    #[tokio::test]
    async fn poll_divergence_inside_grace_is_ignored() {
        use chrono::TimeZone;
        let t0 = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();
        let transport = MockTransport::default();
        // The light was manually turned off right after our send.
        transport.script_readback("hue-1", Ok(Some(readback(false, Some(6500.0), 80))));
        let target = hue_target("192.168.1.10", "tok");
        let cfg = config_with(vec![("bridge", target.clone())]);
        let mut sent = BTreeMap::from([(
            "hue-1".to_string(),
            sent_state(true, Some(6500.0), 80, Some(t0)),
        )]);

        // 10s after the send: inside the post-send grace window.
        let out = poll_target_divergence(
            &transport,
            &cfg,
            &target,
            &mut sent,
            t0 + chrono::Duration::seconds(10),
        )
        .await;
        assert!(
            out.backed_off.is_empty(),
            "grace divergence must be ignored"
        );
        assert!(out.errors.is_empty());
        assert_eq!(sent["hue-1"].backoff_until, None);
        assert_eq!(transport.read_calls(), vec!["bridge:hue-1".to_string()]);
    }

    #[tokio::test]
    async fn poll_outside_grace_backs_off_for_configured_minutes() {
        use chrono::TimeZone;
        let t0 = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();
        let transport = MockTransport::default();
        // Brightness was manually dropped 80% -> 10% (beyond coarse 10%).
        transport.script_readback("hue-1", Ok(Some(readback(true, Some(6500.0), 10))));
        let target = hue_target("192.168.1.10", "tok");
        let mut cfg = config_with(vec![("bridge", target.clone())]);
        cfg.backoff_minutes = 45;
        let mut sent = BTreeMap::from([(
            "hue-1".to_string(),
            sent_state(true, Some(6500.0), 80, Some(t0)),
        )]);
        let now = t0 + chrono::Duration::seconds(120);

        let out = poll_target_divergence(&transport, &cfg, &target, &mut sent, now).await;
        assert_eq!(out.backed_off.len(), 1);
        let (light_id, until, reason) = &out.backed_off[0];
        assert_eq!(light_id, "hue-1");
        assert_eq!(*until, now + chrono::Duration::minutes(45));
        assert!(reason.contains("brightness"), "reason: {reason}");
        assert_eq!(
            sent["hue-1"].backoff_until,
            Some(now + chrono::Duration::minutes(45))
        );
        // hue-2 has no Lumos-sent state, so it is never polled.
        assert_eq!(transport.read_calls(), vec!["bridge:hue-1".to_string()]);
    }

    #[tokio::test]
    async fn poll_never_touches_webhook_disabled_or_unselected() {
        use chrono::TimeZone;
        let t0 = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();
        let now = t0 + chrono::Duration::seconds(600);
        let transport = MockTransport::default();
        transport.script_readback("hue-1", Ok(Some(readback(false, None, 0))));
        transport.script_readback("hue-2", Ok(Some(readback(false, None, 0))));

        // Webhook: fire-only — read_state is never called, never backs off.
        let hook = webhook_target("http://192.168.1.20/hook", "");
        let cfg = config_with(vec![("ha", hook.clone())]);
        let mut sent = BTreeMap::from([(
            "ha".to_string(),
            sent_state(true, Some(6500.0), 80, Some(t0)),
        )]);
        let out = poll_target_divergence(&transport, &cfg, &hook, &mut sent, now).await;
        assert!(out.backed_off.is_empty());
        assert!(transport.read_calls().is_empty(), "webhook must never poll");

        // Disabled light on a Hue target: never polled even with sent state.
        let mut hue = hue_target("192.168.1.10", "tok");
        if let SmartTargetConfig::Hue(h) = &mut hue {
            h.lights[1].enabled = false;
        }
        let cfg = config_with(vec![("bridge", hue.clone())]);
        let mut sent = BTreeMap::from([
            ("hue-1".to_string(), sent_state(true, None, 80, Some(t0))),
            ("hue-2".to_string(), sent_state(true, None, 80, Some(t0))),
        ]);
        poll_target_divergence(&transport, &cfg, &hue, &mut sent, now).await;
        assert_eq!(transport.read_calls(), vec!["bridge:hue-1".to_string()]);

        // Disabled WLED target: never polled.
        let mut wled = wled_target("192.168.1.30");
        if let SmartTargetConfig::Wled(w) = &mut wled {
            w.enabled = false;
        }
        let cfg = config_with(vec![("strip", wled.clone())]);
        let mut sent = BTreeMap::from([("main".to_string(), sent_state(true, None, 80, Some(t0)))]);
        let out = poll_target_divergence(&transport, &cfg, &wled, &mut sent, now).await;
        assert!(out.backed_off.is_empty());
        assert_eq!(transport.read_calls(), vec!["bridge:hue-1".to_string()]);
    }

    #[tokio::test]
    async fn poll_failure_is_isolated_per_target() {
        use chrono::TimeZone;
        let t0 = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();
        let now = t0 + chrono::Duration::seconds(600);
        let transport = MockTransport::default();
        transport.script_readback("main", Err(SmartSendError::fatal("wled connect failed")));
        transport.script_readback("hue-1", Ok(Some(readback(false, None, 80))));
        let cfg = config_with(vec![
            ("bridge", hue_target("192.168.1.10", "tok")),
            ("strip", wled_target("192.168.1.30")),
        ]);
        let mut sent_states: BTreeMap<
            String,
            BTreeMap<String, lumos_core::smart_lighting::SmartSentState>,
        > = BTreeMap::from([
            (
                "bridge".to_string(),
                BTreeMap::from([("hue-1".to_string(), sent_state(true, None, 80, Some(t0)))]),
            ),
            (
                "strip".to_string(),
                BTreeMap::from([("main".to_string(), sent_state(true, None, 80, Some(t0)))]),
            ),
        ]);
        let mut statuses: BTreeMap<String, TargetStatusEntry> = BTreeMap::new();
        let (evt_tx, mut evt_rx) = mpsc::unbounded_channel::<SmartWorkerEvent>();

        run_poll_round(
            &transport,
            &cfg,
            &mut sent_states,
            &mut statuses,
            now,
            &evt_tx,
        )
        .await;

        // The Hue light backed off; the WLED failure landed only on the
        // WLED target's status and neither blocked the other poll nor
        // backed the WLED device off.
        let bridge_sent = &sent_states["bridge"]["hue-1"];
        assert_eq!(
            bridge_sent.backoff_until,
            Some(now + chrono::Duration::minutes(30))
        );
        assert_eq!(sent_states["strip"]["main"].backoff_until, None);
        let strip_status = &statuses["strip"];
        assert!(
            strip_status
                .last_error
                .as_deref()
                .is_some_and(|e| e.contains("poll failed")),
            "strip error: {:?}",
            strip_status.last_error
        );
        let bridge_status = &statuses["bridge"];
        assert_eq!(
            bridge_status.backed_off_until,
            Some(now + chrono::Duration::minutes(30))
        );
        assert!(
            bridge_status
                .backed_off_reason
                .as_deref()
                .is_some_and(|r| r.contains("manual change")),
        );
        // The coordinator-facing event fired for the diverged light only.
        let mut events = Vec::new();
        while let Ok(ev) = evt_rx.try_recv() {
            events.push(ev);
        }
        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0],
            SmartWorkerEvent::ManualChangeBackoff { target, light_id, .. }
                if target == "bridge" && light_id == "hue-1"
        ));
    }

    #[tokio::test]
    async fn poll_round_with_smart_lighting_disabled_polls_nothing() {
        use chrono::TimeZone;
        let t0 = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();
        let transport = MockTransport::default();
        transport.script_readback("hue-1", Ok(Some(readback(false, None, 0))));
        let mut cfg = config_with(vec![("bridge", hue_target("192.168.1.10", "tok"))]);
        cfg.enabled = false;
        let mut sent_states = BTreeMap::from([(
            "bridge".to_string(),
            BTreeMap::from([("hue-1".to_string(), sent_state(true, None, 80, Some(t0)))]),
        )]);
        let mut statuses: BTreeMap<String, TargetStatusEntry> = BTreeMap::new();
        let (evt_tx, _evt_rx) = mpsc::unbounded_channel::<SmartWorkerEvent>();

        run_poll_round(
            &transport,
            &cfg,
            &mut sent_states,
            &mut statuses,
            t0 + chrono::Duration::hours(2),
            &evt_tx,
        )
        .await;
        assert!(
            transport.read_calls().is_empty(),
            "disabled smart lighting performs zero polls"
        );
        assert_eq!(sent_states["bridge"]["hue-1"].backoff_until, None);
    }

    #[tokio::test]
    async fn worker_polls_after_interval_and_reports_backoff_status() {
        use chrono::TimeZone;
        let t0 = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();
        let transport = Arc::new(MockTransport::default());
        transport.script_readback("hue-1", Ok(Some(readback(false, Some(6500.0), 80))));
        transport.script_readback("hue-2", Ok(Some(readback(true, Some(6500.0), 80))));
        let cfg = config_with(vec![("bridge", hue_target("192.168.1.10", "tok"))]);
        let now_cell = Arc::new(Mutex::new(t0));
        let now_fn = {
            let cell = Arc::clone(&now_cell);
            Arc::new(move || *cell.lock().unwrap())
        };
        let (worker, mut rx) = spawn_smart_light_worker(cfg.clone(), transport.clone(), now_fn);
        let tx = worker.commands;
        let _ = recv_event(&mut rx).await; // initial status

        // A normal send stamps hue-1's sent state at fake t0.
        tx.send(SmartWorkerCommand::Send(job(
            "bridge",
            desired(true, 6500.0, 80),
        )))
        .await
        .unwrap();
        let mut saw_send = false;
        for _ in 0..20 {
            match recv_event(&mut rx).await {
                SmartWorkerEvent::SendOutcome { .. } => {
                    saw_send = true;
                    break;
                }
                SmartWorkerEvent::Status(_) | SmartWorkerEvent::ManualChangeBackoff { .. } => {}
            }
        }
        assert!(saw_send);
        assert!(transport.read_calls().is_empty());
        let _ = drain_events(&mut rx).await;

        // Advance fake time past the 60s poll interval (and the grace
        // window) and wake the worker with a config sync.
        *now_cell.lock().unwrap() = t0 + chrono::Duration::seconds(61);
        tx.send(SmartWorkerCommand::Sync(cfg)).await.unwrap();

        let expected_until = (t0 + chrono::Duration::seconds(61) + chrono::Duration::minutes(30))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let mut saw_event = false;
        let mut saw_status = false;
        for _ in 0..20 {
            match recv_event(&mut rx).await {
                SmartWorkerEvent::ManualChangeBackoff {
                    target,
                    light_id,
                    until,
                    reason,
                } => {
                    assert_eq!(target, "bridge");
                    assert_eq!(light_id, "hue-1");
                    assert_eq!(
                        until,
                        t0 + chrono::Duration::seconds(61) + chrono::Duration::minutes(30)
                    );
                    assert!(reason.contains("manual change"), "{reason}");
                    saw_event = true;
                }
                SmartWorkerEvent::Status(s) => {
                    if let Some(t) = s.targets.iter().find(|t| t.name == "bridge")
                        && t.backed_off_until.as_deref() == Some(expected_until.as_str())
                    {
                        assert!(
                            t.backed_off_reason
                                .as_deref()
                                .is_some_and(|r| r.contains("manual change")),
                            "status reason missing: {t:?}"
                        );
                        saw_status = true;
                    }
                }
                SmartWorkerEvent::SendOutcome { .. } => {}
            }
            if saw_event && saw_status {
                break;
            }
        }
        assert!(saw_event, "no ManualChangeBackoff event");
        assert!(saw_status, "no backed-off status snapshot");
        // Both selected lights were polled exactly once this round.
        assert_eq!(
            transport.read_calls(),
            vec!["bridge:hue-1".to_string(), "bridge:hue-2".to_string()]
        );
        drop(tx);
    }

    #[test]
    fn readback_parsers_decode_hue_and_wled_state() {
        // Hue GET lights/<id>: bri 1..=254, ct in mirek.
        let hue: serde_json::Value = serde_json::json!({
            "state": { "on": true, "bri": 128, "ct": 333 }
        });
        let read = parse_hue_readback(&hue).expect("hue readback");
        assert!(read.on);
        assert_eq!(read.brightness_percent, 50);
        let kelvin = read.kelvin.expect("kelvin from mirek");
        assert!((kelvin - 3003.0).abs() < 1.0, "kelvin {kelvin}");

        // WLED GET /json/state: bri 0..=255, seg ct in kelvin.
        let wled: serde_json::Value = serde_json::json!({
            "on": true, "bri": 255, "seg": [{ "ct": 4000 }]
        });
        let read = parse_wled_readback(&wled).expect("wled readback");
        assert!(read.on);
        assert_eq!(read.brightness_percent, 100);
        assert_eq!(read.kelvin, Some(4000.0));

        let wled_off: serde_json::Value = serde_json::json!({
            "on": false, "bri": 0, "seg": []
        });
        let read = parse_wled_readback(&wled_off).expect("wled off readback");
        assert!(!read.on);
        assert_eq!(read.brightness_percent, 0);
        assert_eq!(read.kelvin, None);

        // Malformed bodies decode to no fact, never a panic.
        assert_eq!(parse_hue_readback(&serde_json::json!({})), None);
        assert_eq!(parse_wled_readback(&serde_json::json!({})), None);
    }

    // -- status snapshot ----------------------------------------------------

    #[tokio::test]
    async fn worker_status_reports_per_target_without_secrets() {
        let transport = Arc::new(MockTransport::default());
        let cfg = config_with(vec![(
            "ha",
            webhook_target("http://192.168.1.20/hook", "super-secret-bearer"),
        )]);
        let (worker, mut rx) = spawn_smart_light_worker(cfg, transport.clone(), Arc::new(Utc::now));
        let tx = worker.commands;

        let mut saw_status = false;
        for _ in 0..10 {
            match recv_event(&mut rx).await {
                SmartWorkerEvent::Status(s) => {
                    saw_status = true;
                    assert!(s.enabled);
                    assert_eq!(s.targets.len(), 1);
                    let t = &s.targets[0];
                    assert_eq!(t.name, "ha");
                    assert_eq!(t.kind, "webhook");
                    assert!(t.enabled);
                    let json = serde_json::to_string(&s).unwrap();
                    assert!(!json.contains("super-secret-bearer"));
                    assert!(!json.contains("secret"));
                    break;
                }
                SmartWorkerEvent::SendOutcome { .. }
                | SmartWorkerEvent::ManualChangeBackoff { .. } => {}
            }
        }
        assert!(saw_status);

        // After a successful send, last_send_at populates.
        tx.send(SmartWorkerCommand::Send(job(
            "ha",
            desired(true, 6500.0, 80),
        )))
        .await
        .unwrap();
        for _ in 0..10 {
            match recv_event(&mut rx).await {
                SmartWorkerEvent::Status(s) => {
                    if s.targets[0].last_send_at.is_some() {
                        break;
                    }
                }
                SmartWorkerEvent::SendOutcome { .. }
                | SmartWorkerEvent::ManualChangeBackoff { .. } => {}
            }
        }
        drop(tx);
    }
}
