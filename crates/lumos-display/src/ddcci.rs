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
use crate::RgbGainCapabilities;
use crate::guard::{percent_to_raw_brightness, raw_brightness_to_percent};
use crate::topology::enumerate_hmonitors;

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
        // Optional "(min max)" range group (hexadecimal values per MCCS).
        let mut j = i;
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        let mut max: u16 = 100;
        if j < bytes.len() && bytes[j] == b'(' {
            if let Some(close) = inner[j..].find(')') {
                let range = &inner[j + 1..j + close];
                // MCCS capability-string range values are hexadecimal.
                let nums: Vec<u32> = range
                    .split_whitespace()
                    .filter_map(|tok| u32::from_str_radix(tok, 16).ok())
                    .collect();
                if let Some(&mx) = nums.get(1) {
                    max = mx.min(u32::from(u16::MAX)) as u16;
                }
                i = j + close + 1;
            } else {
                i = j + 1;
            }
        }
        entries.push((code, max));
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
        reply: SyncSender<Result<u8, DisplayError>>,
    },
    SetBrightness {
        device_name: String,
        target_index: usize,
        percent: u8,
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
        self.call_worker(|reply| DdcWorkerMsg::ReadBrightness {
            device_name: device_name.to_string(),
            target_index,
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

    pub fn set_brightness(
        &self,
        device_name: &str,
        target_index: usize,
        percent: u8,
    ) -> Result<(), DisplayError> {
        self.call_worker(|reply| DdcWorkerMsg::SetBrightness {
            device_name: device_name.to_string(),
            target_index,
            percent: percent.min(100),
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
                reply,
            } => {
                let _ = reply.send(read_brightness_blocking(&device_name, target_index));
            }
            DdcWorkerMsg::SetBrightness {
                device_name,
                target_index,
                percent,
                reply,
            } => {
                let _ = reply.send(set_brightness_blocking(&device_name, target_index, percent));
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
