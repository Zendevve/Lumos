//! HDR SDR-white-level brightness via `DisplayConfigSetDeviceInfo`.
//!
//! Attestation: the behaviour of this module (type-11 packet reuse for
//! SET, `SDRWhiteLevel` scaling, fallback posture) is derived from
//! Monitorian's HDR SDR-white approach (MIT-licensed competitor, adopted
//! under ADR-0009's MIT tier) as observed in the project's research
//! inventory; this implementation is original Lumos code written from
//! that observed behaviour, with no Monitorian source copied.
//!
//! The SDR-white path is undocumented: `windows` 0.62.2 exports only
//! `DISPLAYCONFIG_DEVICE_INFO_TYPE(11)` (`..._GET_SDR_WHITE_LEVEL`) and the
//! `DISPLAYCONFIG_SDR_WHITE_LEVEL` packet — there is no SET constant. The
//! Monitorian-observed approach reuses type 11 with
//! `DisplayConfigSetDeviceInfo`; `SDRWhiteLevel` is nits × 10000 (80 nits =
//! 800_000). Any failure here degrades to the DDC/CI route in the caller
//! (the guard fallback in `WindowsDisplayBackend`: a failed SDR-white
//! attempt falls through to DDC/CI luminance in the same write);
//! this module never panics.
//!
//! All entry points are plain synchronous Win32 calls: callers must run
//! them on the hardware worker (`HardwareRunner` `spawn_blocking`), never
//! the UI/message-pump thread (AGENTS.md Rule 3).

use std::sync::OnceLock;

use lumos_core::color_backend::{
    SDR_WHITE_MAX_NITS, SDR_WHITE_MIN_NITS, sdr_white_os_supported, sdr_white_raw_for_percent,
};
use tracing::warn;
use windows::Wdk::System::SystemServices::RtlGetVersion;
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL, DISPLAYCONFIG_DEVICE_INFO_HEADER,
    DISPLAYCONFIG_SDR_WHITE_LEVEL, DisplayConfigGetDeviceInfo, DisplayConfigSetDeviceInfo,
};
use windows::Win32::Foundation::LUID;
use windows::Win32::System::SystemInformation::OSVERSIONINFOW;

use crate::DisplayError;

/// Cached `RtlGetVersion` build gate: the SDR-white DisplayConfig path
/// requires Windows 11 build 22621+. `RtlGetVersion` bypasses the
/// application-compatibility lie that makes `GetVersionExW` report
/// 6.2.9200 for binaries without a max-version-tested manifest.
#[must_use]
pub fn os_supports_sdr_white() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(probe_os_supports_sdr_white)
}

fn probe_os_supports_sdr_white() -> bool {
    // SAFETY: all-zero is a valid `OSVERSIONINFOW` (numeric/array fields);
    // `dwOSVersionInfoSize` is set below before any API use.
    let mut info: OSVERSIONINFOW = unsafe { std::mem::zeroed() };
    info.dwOSVersionInfoSize = std::mem::size_of::<OSVERSIONINFOW>() as u32;
    // SAFETY: `info` is a valid, fully-initialized `OSVERSIONINFOW` with
    // `dwOSVersionInfoSize` set to the exact struct size, as `RtlGetVersion`
    // requires; the pointer is valid for the call duration.
    let status = unsafe { RtlGetVersion(&mut info) };
    if status.0 != 0 {
        warn!(
            status = status.0,
            "RtlGetVersion failed; assuming OS does not support SDR-white route"
        );
        return false;
    }
    sdr_white_os_supported(info.dwMajorVersion, info.dwBuildNumber)
}

/// Builds the type-11 packet for `raw_level` (nits × 10000). Reused for
/// both GET and SET: no SET constant exists in `windows` 0.62.2, so the
/// SET path reuses the GET type value with `DisplayConfigSetDeviceInfo`.
fn build_sdr_white_packet(
    adapter_id: LUID,
    source_id: u32,
    raw_level: u32,
) -> DISPLAYCONFIG_SDR_WHITE_LEVEL {
    DISPLAYCONFIG_SDR_WHITE_LEVEL {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
            size: std::mem::size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32,
            adapterId: adapter_id,
            id: source_id,
        },
        SDRWhiteLevel: raw_level,
    }
}

/// Sets the SDR white level for the DisplayConfig source `source_id` on
/// `adapter_id` from a 0–100 percent (clamped in the raw mapping).
///
/// # Errors
/// Returns [`DisplayError::BackendFailure`] with the Win32 status when the
/// OS rejects the (undocumented) SET packet; callers fall back to DDC/CI.
pub fn set_sdr_white_level(
    adapter_id: LUID,
    source_id: u32,
    percent: u8,
) -> Result<(), DisplayError> {
    let packet = build_sdr_white_packet(adapter_id, source_id, sdr_white_raw_for_percent(percent));
    // SAFETY: `packet` is a fully-initialized repr(C) struct whose header
    // carries the exact struct size; the pointer stays valid for the call.
    let status = unsafe { DisplayConfigSetDeviceInfo(&packet.header) };
    if status != 0 {
        return Err(DisplayError::BackendFailure(format!(
            "DisplayConfigSetDeviceInfo SDR-white set failed status={status} source_id={source_id}"
        )));
    }
    Ok(())
}

/// Reads the raw SDR white level (nits × 10000) for a DisplayConfig source.
///
/// # Errors
/// Returns [`DisplayError::BackendFailure`] with the Win32 status on failure.
pub fn get_sdr_white_level(adapter_id: LUID, source_id: u32) -> Result<u32, DisplayError> {
    let mut packet = build_sdr_white_packet(adapter_id, source_id, 0);
    // SAFETY: `packet` is a fully-initialized repr(C) struct whose header
    // carries the exact struct size; the mutable pointer stays valid for
    // the call and the OS writes only within the packet.
    let status = unsafe { DisplayConfigGetDeviceInfo(&mut packet.header) };
    if status != 0 {
        return Err(DisplayError::BackendFailure(format!(
            "DisplayConfigGetDeviceInfo SDR-white get failed status={status} source_id={source_id}"
        )));
    }
    Ok(packet.SDRWhiteLevel)
}

/// Converts a raw SDR white level (nits × 10000) back to a 0–100 percent,
/// rounding to nearest and clamping outside the 80–480 nit mapped range.
#[must_use]
pub fn sdr_white_percent_for_raw(raw_level: u32) -> u8 {
    let nits = raw_level / 10_000;
    if nits <= SDR_WHITE_MIN_NITS {
        return 0;
    }
    let span = SDR_WHITE_MAX_NITS - SDR_WHITE_MIN_NITS;
    let percent = ((nits - SDR_WHITE_MIN_NITS) * 100 + span / 2) / span;
    percent.min(100) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_luid() -> LUID {
        LUID {
            LowPart: 0x1111_2222,
            HighPart: 0x3333_4444,
        }
    }

    #[test]
    fn sdr_white_packet_reuses_type_11_with_exact_size_and_raw_level() {
        let packet = build_sdr_white_packet(test_luid(), 7, sdr_white_raw_for_percent(50));
        assert_eq!(
            packet.header.r#type,
            DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL
        );
        assert_eq!(packet.header.r#type.0, 11);
        assert_eq!(
            packet.header.size,
            std::mem::size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32
        );
        assert_eq!(packet.header.id, 7);
        assert_eq!(packet.header.adapterId.LowPart, 0x1111_2222);
        assert_eq!(packet.header.adapterId.HighPart, 0x3333_4444);
        assert_eq!(packet.SDRWhiteLevel, 2_800_000);
    }

    #[test]
    fn sdr_white_raw_roundtrips_at_endpoints_and_midpoint() {
        assert_eq!(sdr_white_percent_for_raw(sdr_white_raw_for_percent(0)), 0);
        assert_eq!(sdr_white_percent_for_raw(sdr_white_raw_for_percent(50)), 50);
        assert_eq!(
            sdr_white_percent_for_raw(sdr_white_raw_for_percent(100)),
            100
        );
        assert_eq!(sdr_white_percent_for_raw(0), 0);
        assert_eq!(sdr_white_percent_for_raw(u32::MAX), 100);
    }

    #[test]
    fn os_supports_sdr_white_probe_is_cached_and_stable() {
        let first = os_supports_sdr_white();
        assert_eq!(first, os_supports_sdr_white());
    }
}
