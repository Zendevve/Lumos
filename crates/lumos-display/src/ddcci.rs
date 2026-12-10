//! Dedicated worker-threaded Windows `dxva2` DDC/CI hardware brightness backend.
//!
//! Never calls `GetPhysicalMonitorsFromHMONITOR`, `GetMonitorBrightness`,
//! `SetMonitorBrightness`, or VCP commands on the UI or Win32 message-pump thread.
//! Always destroys physical monitor handles via RAII `PhysicalMonitorsGuard`.

use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::thread::{self, JoinHandle};

use tracing::{debug, warn};
use windows::Win32::Devices::Display::{
    CapabilitiesRequestAndCapabilitiesReply, DestroyPhysicalMonitors, GetCapabilitiesStringLength,
    GetMonitorBrightness, GetNumberOfPhysicalMonitorsFromHMONITOR, GetPhysicalMonitorsFromHMONITOR,
    GetVCPFeatureAndVCPFeatureReply, PHYSICAL_MONITOR, SetMonitorBrightness, SetVCPFeature,
};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Gdi::HMONITOR;

use crate::DisplayError;
use crate::guard::{percent_to_raw_brightness, raw_brightness_to_percent};
use crate::topology::enumerate_hmonitors;
use crate::{DdcCapabilities, ReportedVcpRange, RgbGainCapabilities, VcpRange};

const VCP_CODE_LUMINANCE: u8 = 0x10;
/// Hardware RGB Gain VCP codes (MCCS): R / G / B gain.
const VCP_CODES_RGB_GAIN: [u8; 3] = [0x16, 0x18, 0x1A];
/// DDC/CI power standby/off VCP code (#69).
pub const VCP_CODE_POWER_OFF: u8 = 0xE1;
/// Value written to [`VCP_CODE_POWER_OFF`] for standby/off.
const VCP_POWER_OFF_VALUE: u32 = 1;

/// Returns `true` when the MCCS capabilities string's `vcp(...)` section
/// reports `code` (bare or with a following range/value group).
#[must_use]
pub fn capabilities_report_vcp_code(caps: &str, code: u8) -> bool {
    let Some(inner) = extract_vcp_section(caps) else {
        return false;
    };
    parse_vcp_entries(&inner).iter().any(|(c, _)| *c == code)
}

/// Contrast VCP code (MCCS): range-style, normalized against its range.
const VCP_CODE_CONTRAST: u8 = 0x12;
/// Colour-temperature preset VCP code (MCCS): the parenthesised group is
/// a list of valid discrete values, not a `(min max)` range.
const VCP_CODE_COLOR_PRESET: u8 = 0x14;
/// Input-source VCP code (MCCS): the parenthesised group is a list of
/// valid discrete values, not a `(min max)` range.
const VCP_CODE_INPUT_SOURCE: u8 = 0x60;

/// One parsed `vcp(...)` entry: a code plus every numeric token of its
/// optional parenthesised group (empty for a bare code). Interpretation
/// of the group (range vs value list) is the caller's branch.
struct ParsedVcpEntry {
    code: u8,
    group: Vec<u16>,
}

/// Parses Hardware RGB Gain presence + raw maximum per channel from an
/// MCCS capabilities string's `vcp(...)` section. Codes without an explicit
/// `(min max)` range default to a maximum of 100.
#[must_use]
pub fn parse_rgb_gain_capabilities(caps: &str) -> RgbGainCapabilities {
    let mut out = RgbGainCapabilities::default();
    let Some(inner) = extract_vcp_section(caps) else {
        return out;
    };
    for (code, max) in parse_vcp_entries(&inner) {
        match code {
            0x16 => out.r = Some(max),
            0x18 => out.g = Some(max),
            0x1A => out.b = Some(max),
            _ => {}
        }
    }
    out
}

/// Parses the expanded DDC/CI capability facts from an MCCS capabilities
/// string's `vcp(...)` section (#63): contrast (`0x12`) presence + range,
/// colour-preset (`0x14`) and input-source (`0x60`) valid values, and the
/// generic list of every reported VCP code with its range.
///
/// Parser branch: `0x14`/`0x60` groups are value lists; every other code
/// is range-style, where `(min max)` is taken from the first two group
/// values only when the group is well-formed (`min <= max`). Bare, short,
/// or reversed groups degrade to presence WITHOUT a range (`None` in
/// `contrast`/`vcp_ranges`, code still in `vcp_codes`) — a range is never
/// invented. Duplicate codes keep the last entry (including its
/// presence-only shape); value lists dedupe in first-seen order. Absent
/// or malformed sections yield [`DdcCapabilities::default()`].
#[must_use]
pub fn parse_ddc_capabilities(caps: &str) -> DdcCapabilities {
    let mut out = DdcCapabilities::default();
    let Some(inner) = extract_vcp_section(caps) else {
        return out;
    };
    let mut ranges: std::collections::BTreeMap<u8, VcpRange> = std::collections::BTreeMap::new();
    for entry in parse_vcp_entries_full(&inner) {
        if !out.vcp_codes.contains(&entry.code) {
            out.vcp_codes.push(entry.code);
        }
        match entry.code {
            VCP_CODE_COLOR_PRESET => out.color_presets = value_list(&entry.group),
            VCP_CODE_INPUT_SOURCE => out.input_sources = value_list(&entry.group),
            _ => match range_of(&entry.group) {
                Some(range) => {
                    if entry.code == VCP_CODE_CONTRAST {
                        out.contrast = Some(range);
                    }
                    ranges.insert(entry.code, range);
                }
                None => {
                    ranges.remove(&entry.code);
                    if entry.code == VCP_CODE_CONTRAST {
                        out.contrast = None;
                    }
                }
            },
        }
    }
    out.vcp_codes.sort_unstable();
    out.vcp_ranges = ranges
        .into_iter()
        .map(|(code, range)| ReportedVcpRange {
            code,
            min: range.min,
            max: range.max,
        })
        .collect();
    out
}

/// Range interpretation of a range-style group: the first two values are
/// `(min max)` when well-formed (`min <= max`). Bare, single-value, or
/// reversed groups yield `None` (presence without a range) — never an
/// invented `(0, 100)` and never a normalized reversed pair.
fn range_of(group: &[u16]) -> Option<VcpRange> {
    match group {
        [min, max, ..] if min <= max => Some(VcpRange::new(*min, *max)),
        _ => None,
    }
}

/// Value-list interpretation: group values that fit in a `u8`,
/// deduplicated in first-seen order.
fn value_list(group: &[u16]) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    for &raw in group {
        if raw > u16::from(u8::MAX) {
            continue;
        }
        let value = raw as u8;
        if !out.contains(&value) {
            out.push(value);
        }
    }
    out
}

fn extract_vcp_section(caps: &str) -> Option<String> {
    let lower = caps.to_ascii_lowercase();
    let start = lower.find("vcp(")? + 4;
    let mut depth = 1usize;
    let mut end = None;
    for (idx, ch) in caps[start..].char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    end = Some(start + idx);
                    break;
                }
            }
            _ => {}
        }
    }
    end.map(|e| caps[start..e].to_string())
}

/// Parses `(code, max)` pairs from the inside of a `vcp(...)` section.
/// Codes are two hex digits; an optional `(min max)` group follows.
fn parse_vcp_entries(inner: &str) -> Vec<(u8, u16)> {
    parse_vcp_entries_full(inner)
        .into_iter()
        .map(|entry| {
            let max = entry.group.get(1).copied().unwrap_or(100);
            (entry.code, max)
        })
        .collect()
}

/// Parses every `vcp(...)` entry with its full parenthesised group.
/// Codes are two hex digits; the optional group (hexadecimal values per
/// MCCS) is kept whole so callers can branch range-style codes
/// (`(min max)`) from value-list codes (`0x14`/`0x60`).
fn parse_vcp_entries_full(inner: &str) -> Vec<ParsedVcpEntry> {
    let bytes = inner.as_bytes();
    let mut entries = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if !bytes[i].is_ascii_hexdigit() {
            i += 1;
            continue;
        }
        if i + 1 >= bytes.len() || !bytes[i + 1].is_ascii_hexdigit() {
            i += 1;
            continue;
        }
        if i + 2 < bytes.len() && bytes[i + 2].is_ascii_hexdigit() {
            // Not a standalone two-digit code (e.g. inside a word); skip.
            i += 1;
            continue;
        }
        let code_str = &inner[i..i + 2];
        let Ok(code) = u8::from_str_radix(code_str, 16) else {
            i += 2;
            continue;
        };
        i += 2;
        // Optional "(...)" group (hexadecimal values per MCCS).
        let mut j = i;
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        let mut group: Vec<u16> = Vec::new();
        if j < bytes.len() && bytes[j] == b'(' {
            if let Some(close) = inner[j..].find(')') {
                let range = &inner[j + 1..j + close];
                group = range
                    .split_whitespace()
                    .filter_map(|tok| u32::from_str_radix(tok, 16).ok())
                    .map(|v| v.min(u32::from(u16::MAX)) as u16)
                    .collect();
                i = j + close + 1;
            } else {
                i = j + 1;
            }
        }
        entries.push(ParsedVcpEntry { code, group });
    }
    entries
}

/// RAII wrapper pairing `GetPhysicalMonitorsFromHMONITOR` with `DestroyPhysicalMonitors`.
struct PhysicalMonitorsGuard(Vec<PHYSICAL_MONITOR>);

impl PhysicalMonitorsGuard {
    fn from_hmonitor(hmonitor: HMONITOR) -> Result<Self, DisplayError> {
        let mut count = 0u32;
        // SAFETY: `hmonitor` is a live handle enumerated on this thread and `count` is stack storage.
        unsafe {
            GetNumberOfPhysicalMonitorsFromHMONITOR(hmonitor, &mut count).map_err(|e| {
                DisplayError::BackendFailure(format!(
                    "GetNumberOfPhysicalMonitorsFromHMONITOR failed: {e}"
                ))
            })?;
        }
        if count == 0 {
            return Err(DisplayError::Unsupported(
                "HMONITOR exposes zero physical monitors".to_string(),
            ));
        }

        let mut monitors = vec![PHYSICAL_MONITOR::default(); count as usize];
        // SAFETY: `monitors` length matches `count`; returned handles are immediately wrapped in `Self`.
        unsafe {
            GetPhysicalMonitorsFromHMONITOR(hmonitor, &mut monitors).map_err(|e| {
                DisplayError::BackendFailure(format!("GetPhysicalMonitorsFromHMONITOR failed: {e}"))
            })?;
        }

        Ok(Self(monitors))
    }

    fn handle_at(&self, preferred_index: usize) -> Option<HANDLE> {
        select_physical_monitor_handle(&self.0, preferred_index)
    }
}

fn select_physical_monitor_handle(
    monitors: &[PHYSICAL_MONITOR],
    preferred_index: usize,
) -> Option<HANDLE> {
    // Note: `dxva2` physical monitor handles are 0-based indices (`HANDLE(0)` is valid!),
    // so only reject `INVALID_HANDLE_VALUE` (`-1`), and never alias out-of-bounds indices
    // onto index 0 (which would control the wrong monitor in Clone mode).
    let invalid_handle = (-1isize) as *mut core::ffi::c_void;
    monitors
        .get(preferred_index)
        .map(|pm| pm.hPhysicalMonitor)
        .filter(|h| h.0 != invalid_handle)
}

impl Drop for PhysicalMonitorsGuard {
    fn drop(&mut self) {
        if !self.0.is_empty() {
            // SAFETY: `self.0` contains valid handles acquired from `GetPhysicalMonitorsFromHMONITOR`.
            unsafe {
                if let Err(err) = DestroyPhysicalMonitors(&self.0) {
                    warn!(error = %err, "DestroyPhysicalMonitors failed during cleanup");
                }
            }
        }
    }
}

enum DdcWorkerMsg {
    ProbeSupport {
        device_name: String,
        target_index: usize,
        reply: SyncSender<bool>,
    },
    ReadBrightness {
        device_name: String,
        target_index: usize,
        /// Brightness VCP code (#67 remap; `0x10` = legacy path).
        code: u8,
        /// Caps-reported `(min, max)` hint for `code` when known (#67).
        range: Option<(u16, u16)>,
        reply: SyncSender<Result<u8, DisplayError>>,
    },
    SetBrightness {
        device_name: String,
        target_index: usize,
        percent: u8,
        code: u8,
        range: Option<(u16, u16)>,
        reply: SyncSender<Result<(), DisplayError>>,
    },
    ReadGenericVcp {
        device_name: String,
        target_index: usize,
        code: u8,
        reply: SyncSender<Result<u16, DisplayError>>,
    },
    SetGenericVcp {
        device_name: String,
        target_index: usize,
        code: u8,
        raw: u32,
        reply: SyncSender<Result<(), DisplayError>>,
    },
    ReadCapabilities {
        device_name: String,
        target_index: usize,
        reply: SyncSender<Result<String, DisplayError>>,
    },
    SetRgbGain {
        device_name: String,
        target_index: usize,
        raw_values: [Option<u16>; 3],
        reply: SyncSender<Result<(), DisplayError>>,
    },
    SetPowerOff {
        device_name: String,
        target_index: usize,
        reply: SyncSender<Result<(), DisplayError>>,
    },
    ReadContrast {
        device_name: String,
        target_index: usize,
        reply: SyncSender<Result<u16, DisplayError>>,
    },
    SetContrast {
        device_name: String,
        target_index: usize,
        raw_value: u16,
        reply: SyncSender<Result<(), DisplayError>>,
    },
    ReadVcpFeature {
        device_name: String,
        target_index: usize,
        code: u8,
        reply: SyncSender<Result<u32, DisplayError>>,
    },
    SetVcpFeature {
        device_name: String,
        target_index: usize,
        code: u8,
        value: u8,
        reply: SyncSender<Result<(), DisplayError>>,
    },
    Shutdown,
}

/// Dedicated background worker thread for blocking `dxva2.dll` I2C/DDC calls.
pub struct DdcCiWorker {
    tx: Option<Sender<DdcWorkerMsg>>,
    handle: Option<JoinHandle<()>>,
}

impl DdcCiWorker {
    pub fn spawn() -> Result<Self, DisplayError> {
        let (tx, rx) = mpsc::channel();
        let handle = thread::Builder::new()
            .name("lumos-ddc-worker".to_string())
            .spawn(move || worker_loop(rx))
            .map_err(|e| {
                DisplayError::BackendFailure(format!("failed to spawn DDC/CI worker thread: {e}"))
            })?;

        Ok(Self {
            tx: Some(tx),
            handle: Some(handle),
        })
    }

    /// Sends one worker message and awaits its reply payload, mapping
    /// shutdown/disconnect/no-reply failures to `BackendFailure`.
    fn call_worker<T>(
        &self,
        build: impl FnOnce(SyncSender<T>) -> DdcWorkerMsg,
    ) -> Result<T, DisplayError> {
        let tx = self.tx.as_ref().ok_or_else(|| {
            DisplayError::BackendFailure("DDC/CI worker has already shut down".to_string())
        })?;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        tx.send(build(reply_tx))
            .map_err(|_| DisplayError::BackendFailure("DDC/CI worker disconnected".to_string()))?;
        reply_rx
            .recv()
            .map_err(|_| DisplayError::BackendFailure("DDC/CI worker failed to reply".to_string()))
    }

    pub fn probe_support(&self, device_name: &str, target_index: usize) -> bool {
        self.call_worker(|reply| DdcWorkerMsg::ProbeSupport {
            device_name: device_name.to_string(),
            target_index,
            reply,
        })
        .unwrap_or(false)
    }

    pub fn read_brightness(
        &self,
        device_name: &str,
        target_index: usize,
    ) -> Result<u8, DisplayError> {
        self.read_brightness_with_code(device_name, target_index, VCP_CODE_LUMINANCE, None)
    }

    /// Reads brightness percent from VCP `code` (#67 remap): `0x10` keeps
    /// the legacy high-level-first path byte-identical; any other code
    /// reads raw VCP normalized against `range` (or the reply maximum).
    pub fn read_brightness_with_code(
        &self,
        device_name: &str,
        target_index: usize,
        code: u8,
        range: Option<(u16, u16)>,
    ) -> Result<u8, DisplayError> {
        self.call_worker(|reply| DdcWorkerMsg::ReadBrightness {
            device_name: device_name.to_string(),
            target_index,
            code,
            range,
            reply,
        })?
    }

    /// Reads the raw current value of generic VCP `code` (#67).
    pub fn read_generic_vcp(
        &self,
        device_name: &str,
        target_index: usize,
        code: u8,
    ) -> Result<u16, DisplayError> {
        self.call_worker(|reply| DdcWorkerMsg::ReadGenericVcp {
            device_name: device_name.to_string(),
            target_index,
            code,
            reply,
        })?
    }

    /// Writes raw `raw` to generic VCP `code` (#67). Callers must
    /// capability/denylist-gate and guard before queueing.
    pub fn set_generic_vcp(
        &self,
        device_name: &str,
        target_index: usize,
        code: u8,
        raw: u32,
    ) -> Result<(), DisplayError> {
        self.call_worker(|reply| DdcWorkerMsg::SetGenericVcp {
            device_name: device_name.to_string(),
            target_index,
            code,
            raw,
            reply,
        })?
    }

    pub fn read_capabilities_string(
        &self,
        device_name: &str,
        target_index: usize,
    ) -> Result<String, DisplayError> {
        self.call_worker(|reply| DdcWorkerMsg::ReadCapabilities {
            device_name: device_name.to_string(),
            target_index,
            reply,
        })?
    }

    pub fn set_rgb_gain(
        &self,
        device_name: &str,
        target_index: usize,
        raw_values: [Option<u16>; 3],
    ) -> Result<(), DisplayError> {
        self.call_worker(|reply| DdcWorkerMsg::SetRgbGain {
            device_name: device_name.to_string(),
            target_index,
            raw_values,
            reply,
        })?
    }

    /// Writes VCP `0xE1` standby/off on the DDC worker thread (#69). Callers
    /// must capability-gate (`capabilities_report_vcp_code`) before queueing.
    pub fn set_power_off(
        &self,
        device_name: &str,
        target_index: usize,
    ) -> Result<(), DisplayError> {
        self.call_worker(|reply| DdcWorkerMsg::SetPowerOff {
            device_name: device_name.to_string(),
            target_index,
            reply,
        })?
    }

    /// Reads the raw current value of VCP `0x12` (contrast) on the worker (#65).
    pub fn read_contrast(
        &self,
        device_name: &str,
        target_index: usize,
    ) -> Result<u16, DisplayError> {
        self.call_worker(|reply| DdcWorkerMsg::ReadContrast {
            device_name: device_name.to_string(),
            target_index,
            reply,
        })?
    }

    /// Reads one raw VCP feature value on the DDC worker thread (#66).
    /// Callers must capability-gate (`reports_code`) before queueing.
    pub fn read_vcp_feature(
        &self,
        device_name: &str,
        target_index: usize,
        code: u8,
    ) -> Result<u32, DisplayError> {
        self.call_worker(|reply| DdcWorkerMsg::ReadVcpFeature {
            device_name: device_name.to_string(),
            target_index,
            code,
            reply,
        })?
    }

    /// Writes a raw value to VCP `0x12` (contrast) on the worker (#65).
    /// Callers normalize percent against the reported caps range first.
    pub fn set_contrast(
        &self,
        device_name: &str,
        target_index: usize,
        raw_value: u16,
    ) -> Result<(), DisplayError> {
        self.call_worker(|reply| DdcWorkerMsg::SetContrast {
            device_name: device_name.to_string(),
            target_index,
            raw_value,
            reply,
        })?
    }

    /// Writes one discrete VCP feature value on the DDC worker thread
    /// (#66). Callers must capability- and value-gate before queueing.
    pub fn set_vcp_feature(
        &self,
        device_name: &str,
        target_index: usize,
        code: u8,
        value: u8,
    ) -> Result<(), DisplayError> {
        self.call_worker(|reply| DdcWorkerMsg::SetVcpFeature {
            device_name: device_name.to_string(),
            target_index,
            code,
            value,
            reply,
        })?
    }

    pub fn set_brightness(
        &self,
        device_name: &str,
        target_index: usize,
        percent: u8,
    ) -> Result<(), DisplayError> {
        self.set_brightness_with_code(device_name, target_index, percent, VCP_CODE_LUMINANCE, None)
    }

    /// Writes brightness percent to VCP `code` (#67 remap): `0x10` keeps
    /// the legacy path byte-identical; other codes write raw VCP
    /// normalized against `range` (or a live-read maximum).
    pub fn set_brightness_with_code(
        &self,
        device_name: &str,
        target_index: usize,
        percent: u8,
        code: u8,
        range: Option<(u16, u16)>,
    ) -> Result<(), DisplayError> {
        self.call_worker(|reply| DdcWorkerMsg::SetBrightness {
            device_name: device_name.to_string(),
            target_index,
            percent: percent.min(100),
            code,
            range,
            reply,
        })?
    }
}

impl Drop for DdcCiWorker {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(DdcWorkerMsg::Shutdown);
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn worker_loop(rx: Receiver<DdcWorkerMsg>) {
    while let Ok(msg) = rx.recv() {
        match msg {
            DdcWorkerMsg::ProbeSupport {
                device_name,
                target_index,
                reply,
            } => {
                let supported = match read_brightness_blocking(&device_name, target_index) {
                    Ok(_) => true,
                    Err(err) => {
                        debug!(
                            device = %device_name,
                            target_index,
                            error = %err,
                            "Monitor does not respond to DDC/CI luminance"
                        );
                        false
                    }
                };
                let _ = reply.send(supported);
            }
            DdcWorkerMsg::ReadBrightness {
                device_name,
                target_index,
                code,
                range,
                reply,
            } => {
                let _ = reply.send(read_brightness_blocking_with(
                    &device_name,
                    target_index,
                    code,
                    range,
                ));
            }
            DdcWorkerMsg::SetBrightness {
                device_name,
                target_index,
                percent,
                code,
                range,
                reply,
            } => {
                let _ = reply.send(set_brightness_blocking_with(
                    &device_name,
                    target_index,
                    percent,
                    code,
                    range,
                ));
            }
            DdcWorkerMsg::ReadGenericVcp {
                device_name,
                target_index,
                code,
                reply,
            } => {
                let _ = reply.send(read_generic_vcp_blocking(&device_name, target_index, code));
            }
            DdcWorkerMsg::SetGenericVcp {
                device_name,
                target_index,
                code,
                raw,
                reply,
            } => {
                let _ = reply.send(set_generic_vcp_blocking(
                    &device_name,
                    target_index,
                    code,
                    raw,
                ));
            }
            DdcWorkerMsg::ReadCapabilities {
                device_name,
                target_index,
                reply,
            } => {
                let _ = reply.send(read_capabilities_blocking(&device_name, target_index));
            }
            DdcWorkerMsg::SetRgbGain {
                device_name,
                target_index,
                raw_values,
                reply,
            } => {
                let _ = reply.send(set_rgb_gain_blocking(
                    &device_name,
                    target_index,
                    raw_values,
                ));
            }
            DdcWorkerMsg::SetPowerOff {
                device_name,
                target_index,
                reply,
            } => {
                let _ = reply.send(set_power_off_blocking(&device_name, target_index));
            }
            DdcWorkerMsg::ReadContrast {
                device_name,
                target_index,
                reply,
            } => {
                let _ = reply.send(read_contrast_blocking(&device_name, target_index));
            }
            DdcWorkerMsg::SetContrast {
                device_name,
                target_index,
                raw_value,
                reply,
            } => {
                let _ = reply.send(set_contrast_blocking(&device_name, target_index, raw_value));
            }
            DdcWorkerMsg::ReadVcpFeature {
                device_name,
                target_index,
                code,
                reply,
            } => {
                let _ = reply.send(read_vcp_blocking(&device_name, target_index, code));
            }
            DdcWorkerMsg::SetVcpFeature {
                device_name,
                target_index,
                code,
                value,
                reply,
            } => {
                let _ = reply.send(set_vcp_blocking(&device_name, target_index, code, value));
            }
            DdcWorkerMsg::Shutdown => break,
        }
    }
}

fn resolve_hmonitor(device_name: &str) -> Result<HMONITOR, DisplayError> {
    if device_name.trim().is_empty() {
        return Err(DisplayError::MonitorNotFound(device_name.to_string()));
    }
    enumerate_hmonitors()
        .into_iter()
        .find(|m| m.device_name.eq_ignore_ascii_case(device_name))
        .map(|m| m.hmonitor)
        .ok_or_else(|| DisplayError::MonitorNotFound(device_name.to_string()))
}

fn read_raw_luminance(handle: HANDLE) -> Result<(u32, u32, u32), DisplayError> {
    let mut min = 0u32;
    let mut current = 0u32;
    let mut max = 0u32;

    // SAFETY: `handle` is owned by `PhysicalMonitorsGuard` for the duration of this call.
    let high_ok = unsafe { GetMonitorBrightness(handle, &mut min, &mut current, &mut max) };
    if high_ok != 0 && max > min {
        return Ok((min, current, max));
    }

    // Fallback to raw VCP 0x10 (Luminance) for panels where `GetMonitorBrightness` is quirky.
    let mut vcp_cur = 0u32;
    let mut vcp_max = 0u32;
    // SAFETY: `handle` is valid and out pointers point to local `u32`s.
    let vcp_ok = unsafe {
        GetVCPFeatureAndVCPFeatureReply(
            handle,
            VCP_CODE_LUMINANCE,
            None,
            &mut vcp_cur,
            Some(&mut vcp_max),
        )
    };
    if vcp_ok != 0 && vcp_max > 0 {
        return Ok((0, vcp_cur, vcp_max));
    }

    Err(DisplayError::Unsupported(
        "monitor did not report valid DDC/CI brightness range".to_string(),
    ))
}

fn read_brightness_blocking(device_name: &str, target_index: usize) -> Result<u8, DisplayError> {
    let hmonitor = resolve_hmonitor(device_name)?;
    let guard = PhysicalMonitorsGuard::from_hmonitor(hmonitor)?;
    let handle = guard.handle_at(target_index).ok_or_else(|| {
        DisplayError::Unsupported(format!(
            "no valid physical monitor handle for {device_name}"
        ))
    })?;

    let (min, cur, max) = read_raw_luminance(handle)?;
    raw_brightness_to_percent(min, cur, max)
}

fn set_brightness_blocking(
    device_name: &str,
    target_index: usize,
    percent: u8,
) -> Result<(), DisplayError> {
    let hmonitor = resolve_hmonitor(device_name)?;
    let guard = PhysicalMonitorsGuard::from_hmonitor(hmonitor)?;
    let handle = guard.handle_at(target_index).ok_or_else(|| {
        DisplayError::Unsupported(format!(
            "no valid physical monitor handle for {device_name}"
        ))
    })?;

    let (min, _, max) = read_raw_luminance(handle)?;
    let target_raw = percent_to_raw_brightness(percent, min, max)?;

    // SAFETY: `handle` is valid and owned by `PhysicalMonitorsGuard`.
    let high_ok = unsafe { SetMonitorBrightness(handle, target_raw) };
    if high_ok != 0 {
        return Ok(());
    }

    // SAFETY: Fallback to raw VCP 0x10 set on the same physical monitor handle.
    let vcp_ok = unsafe { SetVCPFeature(handle, VCP_CODE_LUMINANCE, target_raw) };
    if vcp_ok != 0 {
        return Ok(());
    }

    Err(DisplayError::BackendFailure(format!(
        "SetMonitorBrightness and SetVCPFeature(0x10) both failed for '{device_name}'"
    )))
}

/// Raw `(min, current, max)` for remapped brightness code `code` (#67):
/// raw VCP read only (the high-level brightness API always targets
/// luminance), normalized against the caps `range` hint when present,
/// else against the reply maximum with a zero minimum — the same shape
/// the legacy `0x10` fallback uses.
fn read_raw_for_code(
    handle: HANDLE,
    code: u8,
    range: Option<(u16, u16)>,
    device_name: &str,
) -> Result<(u32, u32, u32), DisplayError> {
    let mut vcp_cur = 0u32;
    let mut vcp_max = 0u32;
    // SAFETY: `handle` is valid and out pointers point to local `u32`s.
    let vcp_ok = unsafe {
        GetVCPFeatureAndVCPFeatureReply(handle, code, None, &mut vcp_cur, Some(&mut vcp_max))
    };
    if vcp_ok == 0 {
        return Err(DisplayError::BackendFailure(format!(
            "GetVCPFeatureAndVCPFeatureReply(0x{code:02X}) failed for '{device_name}'"
        )));
    }
    let (min, max) = match range {
        Some((lo, hi)) => (u32::from(lo), u32::from(hi)),
        None => (0, vcp_max),
    };
    if max <= min {
        return Err(DisplayError::Unsupported(format!(
            "monitor did not report a valid range for VCP 0x{code:02X} on '{device_name}'"
        )));
    }
    Ok((min, vcp_cur, max))
}

fn read_brightness_blocking_with(
    device_name: &str,
    target_index: usize,
    code: u8,
    range: Option<(u16, u16)>,
) -> Result<u8, DisplayError> {
    if code == VCP_CODE_LUMINANCE {
        return read_brightness_blocking(device_name, target_index);
    }
    let hmonitor = resolve_hmonitor(device_name)?;
    let guard = PhysicalMonitorsGuard::from_hmonitor(hmonitor)?;
    let handle = guard.handle_at(target_index).ok_or_else(|| {
        DisplayError::Unsupported(format!(
            "no valid physical monitor handle for {device_name}"
        ))
    })?;

    let (min, cur, max) = read_raw_for_code(handle, code, range, device_name)?;
    raw_brightness_to_percent(min, cur, max)
}

fn set_brightness_blocking_with(
    device_name: &str,
    target_index: usize,
    percent: u8,
    code: u8,
    range: Option<(u16, u16)>,
) -> Result<(), DisplayError> {
    if code == VCP_CODE_LUMINANCE {
        return set_brightness_blocking(device_name, target_index, percent);
    }
    let hmonitor = resolve_hmonitor(device_name)?;
    let guard = PhysicalMonitorsGuard::from_hmonitor(hmonitor)?;
    let handle = guard.handle_at(target_index).ok_or_else(|| {
        DisplayError::Unsupported(format!(
            "no valid physical monitor handle for {device_name}"
        ))
    })?;

    let (min, _, max) = read_raw_for_code(handle, code, range, device_name)?;
    let target_raw = percent_to_raw_brightness(percent, min, max)?;

    // SAFETY: `handle` is valid and owned by `PhysicalMonitorsGuard`.
    let vcp_ok = unsafe { SetVCPFeature(handle, code, target_raw) };
    if vcp_ok != 0 {
        return Ok(());
    }
    Err(DisplayError::BackendFailure(format!(
        "SetVCPFeature(0x{code:02X}) failed for '{device_name}'"
    )))
}

fn read_generic_vcp_blocking(
    device_name: &str,
    target_index: usize,
    code: u8,
) -> Result<u16, DisplayError> {
    let hmonitor = resolve_hmonitor(device_name)?;
    let guard = PhysicalMonitorsGuard::from_hmonitor(hmonitor)?;
    let handle = guard.handle_at(target_index).ok_or_else(|| {
        DisplayError::Unsupported(format!(
            "no valid physical monitor handle for {device_name}"
        ))
    })?;

    let mut vcp_cur = 0u32;
    let mut vcp_max = 0u32;
    // SAFETY: `handle` is valid and out pointers point to local `u32`s.
    let vcp_ok = unsafe {
        GetVCPFeatureAndVCPFeatureReply(handle, code, None, &mut vcp_cur, Some(&mut vcp_max))
    };
    if vcp_ok == 0 {
        return Err(DisplayError::BackendFailure(format!(
            "GetVCPFeatureAndVCPFeatureReply(0x{code:02X}) failed for '{device_name}'"
        )));
    }
    Ok(u16::try_from(vcp_cur).unwrap_or(u16::MAX))
}

fn set_generic_vcp_blocking(
    device_name: &str,
    target_index: usize,
    code: u8,
    raw: u32,
) -> Result<(), DisplayError> {
    let hmonitor = resolve_hmonitor(device_name)?;
    let guard = PhysicalMonitorsGuard::from_hmonitor(hmonitor)?;
    let handle = guard.handle_at(target_index).ok_or_else(|| {
        DisplayError::Unsupported(format!(
            "no valid physical monitor handle for {device_name}"
        ))
    })?;

    // SAFETY: `handle` is valid and owned by `PhysicalMonitorsGuard`.
    let vcp_ok = unsafe { SetVCPFeature(handle, code, raw) };
    if vcp_ok != 0 {
        return Ok(());
    }
    Err(DisplayError::BackendFailure(format!(
        "SetVCPFeature(0x{code:02X}) failed for '{device_name}'"
    )))
}

fn read_capabilities_blocking(
    device_name: &str,
    target_index: usize,
) -> Result<String, DisplayError> {
    let hmonitor = resolve_hmonitor(device_name)?;
    let guard = PhysicalMonitorsGuard::from_hmonitor(hmonitor)?;
    let handle = guard.handle_at(target_index).ok_or_else(|| {
        DisplayError::Unsupported(format!(
            "no valid physical monitor handle for {device_name}"
        ))
    })?;

    let mut len: u32 = 0;
    // SAFETY: `handle` is owned by `PhysicalMonitorsGuard`; `len` is stack storage.
    let ok = unsafe { GetCapabilitiesStringLength(handle, &mut len) };
    if ok == 0 || len == 0 {
        return Err(DisplayError::Unsupported(format!(
            "GetCapabilitiesStringLength failed for '{device_name}'"
        )));
    }
    let mut buf = vec![0u8; len as usize];
    // SAFETY: `buf` capacity matches the reported length including null terminator.
    let ok = unsafe { CapabilitiesRequestAndCapabilitiesReply(handle, &mut buf) };
    if ok == 0 {
        return Err(DisplayError::BackendFailure(format!(
            "CapabilitiesRequestAndCapabilitiesReply failed for '{device_name}'"
        )));
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Ok(String::from_utf8_lossy(&buf[..end]).into_owned())
}

fn set_rgb_gain_blocking(
    device_name: &str,
    target_index: usize,
    raw_values: [Option<u16>; 3],
) -> Result<(), DisplayError> {
    let hmonitor = resolve_hmonitor(device_name)?;
    let guard = PhysicalMonitorsGuard::from_hmonitor(hmonitor)?;
    let handle = guard.handle_at(target_index).ok_or_else(|| {
        DisplayError::Unsupported(format!(
            "no valid physical monitor handle for {device_name}"
        ))
    })?;

    for (idx, raw) in raw_values.iter().enumerate() {
        let Some(raw) = raw else { continue };
        let code = VCP_CODES_RGB_GAIN[idx];
        // SAFETY: `handle` is valid and owned by `PhysicalMonitorsGuard`.
        let ok = unsafe { SetVCPFeature(handle, code, u32::from(*raw)) };
        if ok == 0 {
            return Err(DisplayError::BackendFailure(format!(
                "SetVCPFeature(0x{code:02X}) failed for '{device_name}'"
            )));
        }
    }
    Ok(())
}

fn read_contrast_blocking(device_name: &str, target_index: usize) -> Result<u16, DisplayError> {
    let hmonitor = resolve_hmonitor(device_name)?;
    let guard = PhysicalMonitorsGuard::from_hmonitor(hmonitor)?;
    let handle = guard.handle_at(target_index).ok_or_else(|| {
        DisplayError::Unsupported(format!(
            "no valid physical monitor handle for {device_name}"
        ))
    })?;

    let mut raw_cur = 0u32;
    let mut raw_max = 0u32;
    // SAFETY: `handle` is valid and owned by `PhysicalMonitorsGuard`; out pointers are local.
    let ok = unsafe {
        GetVCPFeatureAndVCPFeatureReply(
            handle,
            VCP_CODE_CONTRAST,
            None,
            &mut raw_cur,
            Some(&mut raw_max),
        )
    };
    if ok == 0 {
        return Err(DisplayError::BackendFailure(format!(
            "GetVCPFeatureAndVCPFeatureReply(0x12) failed for '{device_name}'"
        )));
    }
    Ok(raw_cur.min(u32::from(u16::MAX)) as u16)
}

fn set_contrast_blocking(
    device_name: &str,
    target_index: usize,
    raw_value: u16,
) -> Result<(), DisplayError> {
    let hmonitor = resolve_hmonitor(device_name)?;
    let guard = PhysicalMonitorsGuard::from_hmonitor(hmonitor)?;
    let handle = guard.handle_at(target_index).ok_or_else(|| {
        DisplayError::Unsupported(format!(
            "no valid physical monitor handle for {device_name}"
        ))
    })?;

    // SAFETY: `handle` is valid and owned by `PhysicalMonitorsGuard`.
    let ok = unsafe { SetVCPFeature(handle, VCP_CODE_CONTRAST, u32::from(raw_value)) };
    if ok == 0 {
        return Err(DisplayError::BackendFailure(format!(
            "SetVCPFeature(0x12) failed for '{device_name}'"
        )));
    }
    Ok(())
}

fn set_power_off_blocking(device_name: &str, target_index: usize) -> Result<(), DisplayError> {
    let hmonitor = resolve_hmonitor(device_name)?;
    let guard = PhysicalMonitorsGuard::from_hmonitor(hmonitor)?;
    let handle = guard.handle_at(target_index).ok_or_else(|| {
        DisplayError::Unsupported(format!(
            "no valid physical monitor handle for {device_name}"
        ))
    })?;

    // SAFETY: `handle` is valid and owned by `PhysicalMonitorsGuard`.
    let ok = unsafe { SetVCPFeature(handle, VCP_CODE_POWER_OFF, VCP_POWER_OFF_VALUE) };
    if ok == 0 {
        return Err(DisplayError::BackendFailure(format!(
            "SetVCPFeature(0xE1) failed for '{device_name}'"
        )));
    }
    Ok(())
}

fn read_vcp_blocking(
    device_name: &str,
    target_index: usize,
    code: u8,
) -> Result<u32, DisplayError> {
    let hmonitor = resolve_hmonitor(device_name)?;
    let guard = PhysicalMonitorsGuard::from_hmonitor(hmonitor)?;
    let handle = guard.handle_at(target_index).ok_or_else(|| {
        DisplayError::Unsupported(format!(
            "no valid physical monitor handle for {device_name}"
        ))
    })?;

    let mut current = 0u32;
    let mut maximum = 0u32;
    // SAFETY: `handle` is valid and owned by `PhysicalMonitorsGuard`; out
    // pointers target stack storage for the call duration.
    let ok = unsafe {
        GetVCPFeatureAndVCPFeatureReply(handle, code, None, &mut current, Some(&mut maximum))
    };
    if ok == 0 {
        return Err(DisplayError::BackendFailure(format!(
            "GetVCPFeatureAndVCPFeatureReply(0x{code:02X}) failed for '{device_name}'"
        )));
    }
    Ok(current)
}

fn set_vcp_blocking(
    device_name: &str,
    target_index: usize,
    code: u8,
    value: u8,
) -> Result<(), DisplayError> {
    let hmonitor = resolve_hmonitor(device_name)?;
    let guard = PhysicalMonitorsGuard::from_hmonitor(hmonitor)?;
    let handle = guard.handle_at(target_index).ok_or_else(|| {
        DisplayError::Unsupported(format!(
            "no valid physical monitor handle for {device_name}"
        ))
    })?;

    // SAFETY: `handle` is valid and owned by `PhysicalMonitorsGuard`.
    let ok = unsafe { SetVCPFeature(handle, code, u32::from(value)) };
    if ok == 0 {
        return Err(DisplayError::BackendFailure(format!(
            "SetVCPFeature(0x{code:02X}) failed for '{device_name}'"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::topology::enumerate_display_topology;

    #[test]
    fn ddc_worker_probes_and_reads_without_mutating_monitors() {
        let worker = DdcCiWorker::spawn().expect("spawn DDC worker");
        let entries = enumerate_display_topology().expect("enumerate topology");
        for entry in entries {
            let supported =
                worker.probe_support(&entry.info.device_name, entry.target_index_on_gdi);
            if supported {
                let pct = worker
                    .read_brightness(&entry.info.device_name, entry.target_index_on_gdi)
                    .expect("read brightness on DDC-supported monitor");
                assert!(pct <= 100);
            }
        }
        assert!(!worker.probe_support(r"\\.\NONEXISTENT_DISPLAY_999", 0));
        assert!(!worker.probe_support("", 0));
    }

    #[test]
    fn parse_rgb_gain_capabilities_extracts_ranges_and_defaults() {
        let caps = "(prot(monitor)type(LCD)model(TEST)cmds(01 02 03)vcp(10 12 16(01 64) 18(00 64) 1A(00 FF) 20(00 64))mccs_ver(2.2)";
        let parsed = parse_rgb_gain_capabilities(caps);
        assert_eq!(parsed.r, Some(100));
        assert_eq!(parsed.g, Some(100));
        assert_eq!(parsed.b, Some(255));

        let bare = parse_rgb_gain_capabilities("vcp(10 16 18)");
        assert_eq!(bare.r, Some(100));
        assert_eq!(bare.g, Some(100));
        assert_eq!(bare.b, None);

        assert_eq!(
            parse_rgb_gain_capabilities("(model(X))"),
            RgbGainCapabilities::default()
        );
        assert_eq!(
            parse_rgb_gain_capabilities("VCP(16(0 FF)1A)"),
            RgbGainCapabilities {
                r: Some(255),
                g: None,
                b: Some(100),
            }
        );
    }

    #[test]
    fn capabilities_report_vcp_code_detects_power_off_presence() {
        assert!(capabilities_report_vcp_code(
            "vcp(10 12 E1(01 02) 20)",
            VCP_CODE_POWER_OFF
        ));
        assert!(capabilities_report_vcp_code(
            "vcp(10 e1)",
            VCP_CODE_POWER_OFF
        ));
        assert!(!capabilities_report_vcp_code(
            "vcp(10 12 20(00 64))",
            VCP_CODE_POWER_OFF
        ));
        assert!(!capabilities_report_vcp_code(
            "(model(NO_VCP_SECTION)cmds(01 02 E1))",
            VCP_CODE_POWER_OFF
        ));
        assert!(!capabilities_report_vcp_code("", VCP_CODE_POWER_OFF));
    }

    #[test]
    fn parse_ddc_capabilities_extracts_contrast_presets_inputs_and_code_list() {
        let caps = "(prot(monitor)type(LCD)model(TEST)cmds(01 02 03)vcp(10(00 64) 12(00 64) 14(01 02 03 04 05 08 09 0A 0B 0C 0D) 16(01 64) 18(00 64) 1A(00 FF) 20(00 64) 60(01 03 04 11 12))mccs_ver(2.2)";
        let parsed = parse_ddc_capabilities(caps);
        assert_eq!(parsed.contrast, Some(VcpRange::new(0, 100)));
        assert_eq!(
            parsed.color_presets,
            vec![1, 2, 3, 4, 5, 8, 9, 10, 11, 12, 13]
        );
        assert_eq!(parsed.input_sources, vec![1, 3, 4, 0x11, 0x12]);
        assert_eq!(
            parsed.vcp_codes,
            vec![0x10, 0x12, 0x14, 0x16, 0x18, 0x1A, 0x20, 0x60]
        );
        assert_eq!(parsed.range_for(0x10), Some(VcpRange::new(0, 100)));
        assert_eq!(parsed.range_for(0x1A), Some(VcpRange::new(0, 255)));
        assert_eq!(parsed.range_for(0x14), None);
        assert_eq!(parsed.range_for(0x60), None);
        assert!(parsed.reports_code(0x60));
        assert!(!parsed.reports_code(0xE1));
        // RGB-gain parsing on the same string is unchanged.
        assert_eq!(
            parse_rgb_gain_capabilities(caps),
            RgbGainCapabilities {
                r: Some(100),
                g: Some(100),
                b: Some(255),
            }
        );
    }

    #[test]
    fn parse_ddc_capabilities_bare_value_list_codes_degrade_to_presence_only() {
        let parsed = parse_ddc_capabilities("vcp(10 12 14 60)");
        // Bare range-style codes are presence WITHOUT a range: never an
        // invented (0, 100).
        assert_eq!(parsed.contrast, None);
        assert!(parsed.reports_code(0x12));
        assert!(parsed.color_presets.is_empty());
        assert!(parsed.input_sources.is_empty());
        assert_eq!(parsed.vcp_codes, vec![0x10, 0x12, 0x14, 0x60]);
        assert_eq!(parsed.range_for(0x12), None);
        assert_eq!(parsed.range_for(0x10), None);
        assert_eq!(parsed.range_for(0x14), None);
        assert_eq!(parsed.range_for(0x60), None);
        assert!(parsed.vcp_ranges.is_empty());
    }

    #[test]
    fn parse_ddc_capabilities_absent_and_malformed_sections_degrade_to_defaults() {
        assert_eq!(parse_ddc_capabilities(""), DdcCapabilities::default());
        assert_eq!(
            parse_ddc_capabilities("(model(X))"),
            DdcCapabilities::default()
        );
        assert_eq!(parse_ddc_capabilities("vcp()"), DdcCapabilities::default());
        // Unclosed vcp section: no section extracted, no error.
        assert_eq!(
            parse_ddc_capabilities("vcp(10 12(00 64"),
            DdcCapabilities::default()
        );
        // Single-value range group: presence without a range, never (0, 100).
        let single = parse_ddc_capabilities("vcp(12(00))");
        assert_eq!(single.contrast, None);
        assert!(single.reports_code(0x12));
        assert_eq!(single.range_for(0x12), None);
        // Reversed range: presence without a range, never normalized/invented.
        let reversed = parse_ddc_capabilities("vcp(12(64 00))");
        assert_eq!(reversed.contrast, None);
        assert!(reversed.reports_code(0x12));
        assert_eq!(reversed.range_for(0x12), None);
        // Duplicate codes/values collapse; first-seen value order is kept.
        let dupes = parse_ddc_capabilities("vcp(10 60(0F 01 0F) 10)");
        assert_eq!(dupes.vcp_codes, vec![0x10, 0x60]);
        assert_eq!(dupes.input_sources, vec![0x0F, 0x01]);
    }

    #[test]
    fn select_physical_monitor_handle_allows_zero_rejects_invalid_and_never_aliases_out_of_bounds()
    {
        let pm0 = PHYSICAL_MONITOR {
            hPhysicalMonitor: HANDLE(std::ptr::null_mut()),
            szPhysicalMonitorDescription: [0; 128],
        };
        let pm_bad = PHYSICAL_MONITOR {
            hPhysicalMonitor: HANDLE((-1isize) as *mut core::ffi::c_void),
            szPhysicalMonitorDescription: [0; 128],
        };
        let pm1 = PHYSICAL_MONITOR {
            hPhysicalMonitor: HANDLE(std::ptr::without_provenance_mut(1)),
            szPhysicalMonitorDescription: [0; 128],
        };

        let list = [pm0, pm_bad, pm1];
        assert_eq!(
            select_physical_monitor_handle(&list, 0),
            Some(HANDLE(std::ptr::null_mut()))
        );
        assert_eq!(select_physical_monitor_handle(&list, 1), None);
        assert_eq!(
            select_physical_monitor_handle(&list, 2),
            Some(HANDLE(std::ptr::without_provenance_mut(1)))
        );
        // Out-of-bounds clone target index must return None rather than aliasing index 0.
        assert_eq!(select_physical_monitor_handle(&list, 3), None);
    }
}
