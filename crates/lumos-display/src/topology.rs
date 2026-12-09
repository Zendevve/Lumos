//! Win32 `QueryDisplayConfig` topology, HDR/ACM detection, and `EnumDisplayMonitors` correlation.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;

use tracing::{debug, warn};
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
    DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
    DISPLAYCONFIG_DEVICE_INFO_TYPE, DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO, DISPLAYCONFIG_MODE_INFO,
    DISPLAYCONFIG_OUTPUT_TECHNOLOGY_COMPONENT_VIDEO,
    DISPLAYCONFIG_OUTPUT_TECHNOLOGY_COMPOSITE_VIDEO, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_D_JPN,
    DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED,
    DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EXTERNAL,
    DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_USB_TUNNEL, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DVI,
    DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HD15, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HDMI,
    DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL,
    DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_WIRED, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL,
    DISPLAYCONFIG_OUTPUT_TECHNOLOGY_LVDS, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_MIRACAST,
    DISPLAYCONFIG_OUTPUT_TECHNOLOGY_OTHER, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_SDI,
    DISPLAYCONFIG_OUTPUT_TECHNOLOGY_SDTVDONGLE, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_SVIDEO,
    DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EMBEDDED, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EXTERNAL,
    DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SOURCE_DEVICE_NAME, DISPLAYCONFIG_TARGET_DEVICE_NAME,
    DISPLAYCONFIG_VIDEO_OUTPUT_TECHNOLOGY, DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes,
    QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
};
use windows::Win32::Foundation::{
    ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, LPARAM, LUID, RECT, WIN32_ERROR,
};
use windows::Win32::Graphics::Gdi::{
    DISPLAY_DEVICEW, EnumDisplayDevicesW, EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR,
    MONITORINFO, MONITORINFOEXW,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_64KEY, REG_BINARY, REG_VALUE_TYPE, RegCloseKey,
    RegOpenKeyExW, RegQueryValueExW,
};
use windows::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;
use windows::core::{BOOL, PCWSTR};

use crate::edid::{
    derive_monitor_id, disambiguate_monitor_ids, parse_display_device_path, parse_edid_bytes,
};
use crate::{DisplayError, MonitorInfo, RectI32};

/// Active Win32 monitor entry from `EnumDisplayMonitors`.
#[derive(Debug, Clone)]
pub(crate) struct GdiMonitorEntry {
    pub hmonitor: HMONITOR,
    pub device_name: String,
    pub is_primary: bool,
    pub bounds: RectI32,
}

/// Discovered monitor metadata combining `QueryDisplayConfig` + `EnumDisplayMonitors`.
#[derive(Debug, Clone)]
pub struct DiscoveredTopologyEntry {
    pub info: MonitorInfo,
    pub device_path: String,
    /// Human-readable connection type from `outputTechnology` (e.g. `HDMI`;
    /// `"Unknown"` on the GDI-only fallback path).
    pub connection_type: String,
    pub target_index_on_gdi: usize,
    pub adapter_id: Option<LUID>,
    pub source_id: Option<u32>,
}

struct RegKeyGuard(HKEY);

impl Drop for RegKeyGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` was opened via `RegOpenKeyExW`.
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }
}

/// Enumerates active `HMONITOR` handles and GDI bounds via `EnumDisplayMonitors`.
pub(crate) fn enumerate_hmonitors() -> Vec<GdiMonitorEntry> {
    unsafe extern "system" fn enum_proc(
        hmonitor: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        // SAFETY: `lparam` points to a valid `Vec<GdiMonitorEntry>` for the duration of `EnumDisplayMonitors`.
        let list = unsafe { &mut *(lparam.0 as *mut Vec<GdiMonitorEntry>) };
        let mut mi = MONITORINFOEXW::default();
        mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        // SAFETY: `mi.monitorInfo.cbSize` is initialized to the exact size of `MONITORINFOEXW`.
        let ok = unsafe {
            GetMonitorInfoW(
                hmonitor,
                (&mut mi as *mut MONITORINFOEXW).cast::<MONITORINFO>(),
            )
        };
        if ok.as_bool() {
            let device_name = utf16_z_to_string(&mi.szDevice);
            let rc = mi.monitorInfo.rcMonitor;
            list.push(GdiMonitorEntry {
                hmonitor,
                device_name,
                is_primary: (mi.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0,
                bounds: RectI32 {
                    left: rc.left,
                    top: rc.top,
                    right: rc.right,
                    bottom: rc.bottom,
                },
            });
        }
        BOOL(1)
    }

    let mut entries: Vec<GdiMonitorEntry> = Vec::new();
    let lparam = LPARAM((&mut entries as *mut Vec<GdiMonitorEntry>) as isize);
    // SAFETY: `enum_proc` never panics across FFI and `entries` outlives `EnumDisplayMonitors`.
    let ok = unsafe { EnumDisplayMonitors(None, None, Some(enum_proc), lparam) };
    if !ok.as_bool() {
        warn!("EnumDisplayMonitors returned FALSE");
    }
    entries
}

/// Queries active Windows display topology (`QueryDisplayConfig`), HDR/ACM state,
/// EDID hardware identifiers, and GDI monitor bounds.
pub fn enumerate_display_topology() -> Result<Vec<DiscoveredTopologyEntry>, DisplayError> {
    let gdi_monitors = enumerate_hmonitors();
    let paths = query_active_display_paths()?;

    if paths.is_empty() && !gdi_monitors.is_empty() {
        debug!("QueryDisplayConfig returned 0 paths; falling back to EnumDisplayMonitors");
        let mut fallback: Vec<DiscoveredTopologyEntry> = gdi_monitors
            .into_iter()
            .enumerate()
            .map(|(idx, g)| {
                let friendly = query_gdi_device_string(&g.device_name)
                    .unwrap_or_else(|| g.device_name.clone());
                let id = derive_monitor_id(None, "", 0, 0, idx as u32, &g.device_name);
                DiscoveredTopologyEntry {
                    info: MonitorInfo {
                        id,
                        device_name: g.device_name,
                        friendly_name: friendly,
                        is_primary: g.is_primary,
                        is_internal_panel: false,
                        hdr_active: false,
                        acm_active: false,
                        supports_gdi_gamma: true,
                        supports_ddcci: false,
                        supports_wmi_brightness: false,
                        bounds: g.bounds,
                    },
                    device_path: String::new(),
                    connection_type: "Unknown".to_owned(),
                    target_index_on_gdi: 0,
                    adapter_id: None,
                    source_id: None,
                }
            })
            .collect();
        let mut infos: Vec<MonitorInfo> = fallback.iter().map(|e| e.info.clone()).collect();
        disambiguate_monitor_ids(&mut infos);
        for (entry, info) in fallback.iter_mut().zip(infos) {
            entry.info = info;
        }
        return Ok(fallback);
    }

    let mut seen_targets: HashSet<(u32, i32, u32)> = HashSet::new();
    let mut gdi_target_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    let mut entries = Vec::with_capacity(paths.len());

    for path in &paths {
        let target_key = (
            path.targetInfo.adapterId.LowPart,
            path.targetInfo.adapterId.HighPart,
            path.targetInfo.id,
        );
        if !seen_targets.insert(target_key) {
            continue;
        }

        let Some(source_name) = query_source_device_name(path) else {
            debug!(
                target_id = path.targetInfo.id,
                "Skipping QueryDisplayConfig path without source GDI device name"
            );
            continue;
        };

        let target_info = query_target_device_name(path);
        let (
            output_tech,
            edid_mfg_raw,
            edid_prod_raw,
            connector_instance,
            friendly_from_dc,
            device_path,
        ) = match target_info {
            Some(t) => (
                t.outputTechnology,
                t.edidManufactureId,
                t.edidProductCodeId,
                t.connectorInstance,
                utf16_z_to_string(&t.monitorFriendlyDeviceName),
                utf16_z_to_string(&t.monitorDevicePath),
            ),
            None => (
                path.targetInfo.outputTechnology,
                0,
                0,
                0,
                String::new(),
                String::new(),
            ),
        };

        let gdi_match = gdi_monitors
            .iter()
            .find(|g| g.device_name.eq_ignore_ascii_case(&source_name));
        let (is_primary, bounds) = match gdi_match {
            Some(g) => (g.is_primary, g.bounds),
            None => (
                false,
                RectI32 {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                },
            ),
        };

        let advanced = query_advanced_color_state(path);
        let is_internal_panel = is_internal_output_technology(output_tech);
        let parsed_edid = read_edid_from_registry(&device_path)
            .as_deref()
            .and_then(parse_edid_bytes);

        let monitor_id = derive_monitor_id(
            parsed_edid.as_ref(),
            &device_path,
            edid_mfg_raw,
            edid_prod_raw,
            connector_instance,
            &source_name,
        );

        let friendly_name = if !friendly_from_dc.is_empty() {
            friendly_from_dc
        } else {
            query_gdi_device_string(&source_name)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| source_name.clone())
        };

        let target_index_on_gdi = {
            let count = gdi_target_counts
                .entry(source_name.to_ascii_uppercase())
                .or_insert(0);
            let idx = *count;
            *count += 1;
            idx
        };

        entries.push(DiscoveredTopologyEntry {
            info: MonitorInfo {
                id: monitor_id,
                device_name: source_name,
                friendly_name,
                is_primary,
                is_internal_panel,
                hdr_active: advanced.hdr_active,
                acm_active: advanced.acm_active,
                supports_gdi_gamma: !advanced.hdr_active && !advanced.acm_active,
                supports_ddcci: false,
                supports_wmi_brightness: false,
                bounds,
            },
            device_path,
            connection_type: connection_type_label(output_tech),
            target_index_on_gdi,
            adapter_id: Some(path.sourceInfo.adapterId),
            source_id: Some(path.sourceInfo.id),
        });
    }

    let mut infos: Vec<MonitorInfo> = entries.iter().map(|e| e.info.clone()).collect();
    disambiguate_monitor_ids(&mut infos);
    for (entry, info) in entries.iter_mut().zip(infos) {
        entry.info = info;
    }

    // Keep primary monitor first, then deterministic device name order.
    entries.sort_by(|a, b| {
        b.info
            .is_primary
            .cmp(&a.info.is_primary)
            .then_with(|| a.info.device_name.cmp(&b.info.device_name))
            .then_with(|| a.target_index_on_gdi.cmp(&b.target_index_on_gdi))
    });

    Ok(entries)
}

fn query_active_display_paths() -> Result<Vec<DISPLAYCONFIG_PATH_INFO>, DisplayError> {
    for _attempt in 0..4 {
        let mut num_paths = 0u32;
        let mut num_modes = 0u32;

        // SAFETY: Output pointers point to stack variables for `GetDisplayConfigBufferSizes`.
        let size_err = unsafe {
            GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut num_paths, &mut num_modes)
        };
        if size_err != ERROR_SUCCESS {
            return Err(DisplayError::BackendFailure(format!(
                "GetDisplayConfigBufferSizes failed with Win32 error {}",
                size_err.0
            )));
        }
        if num_paths == 0 {
            return Ok(Vec::new());
        }

        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); num_paths as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); num_modes.max(1) as usize];

        // SAFETY: `paths` and `modes` buffers match `num_paths` and `num_modes` capacities.
        let query_err = unsafe {
            QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut num_paths,
                paths.as_mut_ptr(),
                &mut num_modes,
                modes.as_mut_ptr(),
                None,
            )
        };

        if query_err == ERROR_INSUFFICIENT_BUFFER {
            continue;
        }
        if query_err != ERROR_SUCCESS {
            return Err(DisplayError::BackendFailure(format!(
                "QueryDisplayConfig failed with Win32 error {}",
                query_err.0
            )));
        }

        paths.truncate(num_paths as usize);
        return Ok(paths);
    }

    Err(DisplayError::BackendFailure(
        "QueryDisplayConfig failed after repeated ERROR_INSUFFICIENT_BUFFER retries".to_string(),
    ))
}

fn query_source_device_name(path: &DISPLAYCONFIG_PATH_INFO) -> Option<String> {
    let mut req = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
            size: std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
            adapterId: path.sourceInfo.adapterId,
            id: path.sourceInfo.id,
        },
        ..Default::default()
    };

    // SAFETY: `req.header` is initialized with exact struct size and type.
    let status = unsafe { DisplayConfigGetDeviceInfo(&mut req.header) };
    if WIN32_ERROR(status as u32) != ERROR_SUCCESS {
        return None;
    }
    let name = utf16_z_to_string(&req.viewGdiDeviceName);
    if name.is_empty() { None } else { Some(name) }
}

fn query_target_device_name(
    path: &DISPLAYCONFIG_PATH_INFO,
) -> Option<DISPLAYCONFIG_TARGET_DEVICE_NAME> {
    let mut req = DISPLAYCONFIG_TARGET_DEVICE_NAME {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
            size: std::mem::size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
            adapterId: path.targetInfo.adapterId,
            id: path.targetInfo.id,
        },
        ..Default::default()
    };

    // SAFETY: `req.header` is initialized with exact struct size and type.
    let status = unsafe { DisplayConfigGetDeviceInfo(&mut req.header) };
    if WIN32_ERROR(status as u32) != ERROR_SUCCESS {
        return None;
    }
    Some(req)
}

/// Parsed DisplayConfig advanced color state distinguishing HDR from Windows 11 ACM.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AdvancedColorState {
    pub hdr_active: bool,
    pub acm_active: bool,
}

const DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO_2: DISPLAYCONFIG_DEVICE_INFO_TYPE =
    DISPLAYCONFIG_DEVICE_INFO_TYPE(15);

#[repr(C)]
struct DisplayConfigGetAdvancedColorInfo2 {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    value: u32,
    color_encoding: u32,
    bits_per_color_channel: u32,
    active_color_mode: u32,
}

/// Decodes `DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO_2` flags + `activeColorMode` (Windows 11 24H2+).
///
/// `activeColorMode`: `0` = SDR, `1` = WCG/ACM, `2` = HDR.
#[must_use]
pub fn parse_advanced_color_info_v2(flags: u32, active_color_mode: u32) -> AdvancedColorState {
    let advanced_enabled = (flags & 0x2) != 0;
    if !advanced_enabled {
        return AdvancedColorState::default();
    }
    match active_color_mode {
        2 => AdvancedColorState {
            hdr_active: true,
            acm_active: false,
        },
        1 => AdvancedColorState {
            hdr_active: false,
            acm_active: true,
        },
        _ => AdvancedColorState::default(),
    }
}

/// Decodes legacy `DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO` bitflags (pre-24H2 fallback).
///
/// Bit 1 (`0x2`) = `advancedColorEnabled`; bit 2 (`0x4`) = `wideColorEnforced` (ACM).
#[must_use]
pub fn parse_advanced_color_info_v1(raw_flags: u32) -> AdvancedColorState {
    if (raw_flags & 0x2) == 0 {
        return AdvancedColorState::default();
    }
    if (raw_flags & 0x4) != 0 {
        AdvancedColorState {
            hdr_active: false,
            acm_active: true,
        }
    } else {
        AdvancedColorState {
            hdr_active: true,
            acm_active: false,
        }
    }
}

fn query_advanced_color_state(path: &DISPLAYCONFIG_PATH_INFO) -> AdvancedColorState {
    let mut req2 = DisplayConfigGetAdvancedColorInfo2 {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO_2,
            size: std::mem::size_of::<DisplayConfigGetAdvancedColorInfo2>() as u32,
            adapterId: path.targetInfo.adapterId,
            id: path.targetInfo.id,
        },
        value: 0,
        color_encoding: 0,
        bits_per_color_channel: 0,
        active_color_mode: 0,
    };

    // SAFETY: `req2.header` is initialized with exact `_2` struct size and type `15`.
    let status2 = unsafe { DisplayConfigGetDeviceInfo(&mut req2.header) };
    if WIN32_ERROR(status2 as u32) == ERROR_SUCCESS {
        return parse_advanced_color_info_v2(req2.value, req2.active_color_mode);
    }

    let mut req = DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO,
            size: std::mem::size_of::<DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO>() as u32,
            adapterId: path.targetInfo.adapterId,
            id: path.targetInfo.id,
        },
        ..Default::default()
    };

    // SAFETY: `req.header` is initialized with exact struct size and type.
    let status = unsafe { DisplayConfigGetDeviceInfo(&mut req.header) };
    if WIN32_ERROR(status as u32) != ERROR_SUCCESS {
        debug!(
            target_id = path.targetInfo.id,
            status, "DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO unavailable; assuming SDR"
        );
        return AdvancedColorState::default();
    }

    // SAFETY: Reading the `u32` view of the bitfield union initialized by `DisplayConfigGetDeviceInfo`.
    let raw_flags = unsafe { req.Anonymous.value };
    parse_advanced_color_info_v1(raw_flags)
}

/// Human-readable label for a `DISPLAYCONFIG_VIDEO_OUTPUT_TECHNOLOGY` value.
#[must_use]
pub fn connection_type_label(tech: DISPLAYCONFIG_VIDEO_OUTPUT_TECHNOLOGY) -> String {
    use windows::Win32::Devices::Display::{
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_COMPONENT_VIDEO,
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_COMPOSITE_VIDEO, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_D_JPN,
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EXTERNAL,
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_USB_TUNNEL,
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DVI, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HD15,
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HDMI, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL,
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_WIRED, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_MIRACAST,
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_OTHER, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_SDI,
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_SDTVDONGLE, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_SVIDEO,
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EXTERNAL,
    };
    match tech {
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL => "Internal".to_owned(),
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_LVDS => "Internal (LVDS)".to_owned(),
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED => {
            "Internal (DisplayPort Embedded)".to_owned()
        }
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EMBEDDED => "Internal (UDI Embedded)".to_owned(),
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HDMI => "HDMI".to_owned(),
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EXTERNAL => "DisplayPort".to_owned(),
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_USB_TUNNEL => {
            "DisplayPort (USB-C tunnel)".to_owned()
        }
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DVI => "DVI".to_owned(),
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HD15 => "VGA (HD15)".to_owned(),
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_MIRACAST => "Miracast".to_owned(),
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_WIRED => "Indirect (wired)".to_owned(),
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL => "Indirect (virtual)".to_owned(),
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_COMPONENT_VIDEO => "Component video".to_owned(),
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_COMPOSITE_VIDEO => "Composite video".to_owned(),
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_SVIDEO => "S-Video".to_owned(),
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_SDI => "SDI".to_owned(),
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_SDTVDONGLE => "SD TV dongle".to_owned(),
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_D_JPN => "D-JPN".to_owned(),
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EXTERNAL => "UDI (external)".to_owned(),
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_OTHER => "Other".to_owned(),
        _ => format!("Other ({})", tech.0),
    }
}

/// Human-readable label for a DISPLAYCONFIG output technology (#49
/// connection-type display). Unknown values degrade to `"Unknown"`.
#[must_use]
pub fn output_technology_label(tech: DISPLAYCONFIG_VIDEO_OUTPUT_TECHNOLOGY) -> &'static str {
    if tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL {
        "Internal"
    } else if tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_LVDS {
        "LVDS"
    } else if tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED {
        "eDP"
    } else if tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EMBEDDED {
        "UDI Embedded"
    } else if tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HDMI {
        "HDMI"
    } else if tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EXTERNAL {
        "DisplayPort"
    } else if tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_USB_TUNNEL {
        "DisplayPort (USB-C tunnel)"
    } else if tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DVI {
        "DVI"
    } else if tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HD15 {
        "VGA (HD15)"
    } else if tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_SVIDEO {
        "S-Video"
    } else if tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_COMPOSITE_VIDEO {
        "Composite"
    } else if tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_COMPONENT_VIDEO {
        "Component"
    } else if tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_D_JPN {
        "D-JPN"
    } else if tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_SDI {
        "SDI"
    } else if tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EXTERNAL {
        "UDI"
    } else if tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_SDTVDONGLE {
        "SDTV Dongle"
    } else if tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_MIRACAST {
        "Miracast"
    } else if tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_WIRED {
        "Indirect Wired"
    } else if tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL {
        "Virtual"
    } else if tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_OTHER {
        "Other"
    } else {
        "Unknown"
    }
}

fn is_internal_output_technology(tech: DISPLAYCONFIG_VIDEO_OUTPUT_TECHNOLOGY) -> bool {
    tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL
        || tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_LVDS
        || tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED
        || tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EMBEDDED
}

fn query_gdi_device_string(gdi_device_name: &str) -> Option<String> {
    let wide = to_wide_null(gdi_device_name);
    let mut dd = DISPLAY_DEVICEW {
        cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
        ..Default::default()
    };
    // SAFETY: `dd.cb` is set to struct size and `wide` is null-terminated.
    let ok = unsafe { EnumDisplayDevicesW(PCWSTR(wide.as_ptr()), 0, &mut dd, 0) };
    if !ok.as_bool() {
        return None;
    }
    let s = utf16_z_to_string(&dd.DeviceString);
    if s.is_empty() { None } else { Some(s) }
}

fn read_edid_from_registry(device_path: &str) -> Option<Vec<u8>> {
    let (model, instance) = parse_display_device_path(device_path)?;
    let subkey =
        format!(r"SYSTEM\CurrentControlSet\Enum\DISPLAY\{model}\{instance}\Device Parameters");
    let subkey_w = to_wide_null(&subkey);
    let value_w = to_wide_null("EDID");

    let mut hkey = HKEY::default();
    // SAFETY: Null-terminated registry subkey path and valid output HKEY.
    let open_err = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey_w.as_ptr()),
            None,
            KEY_READ | KEY_WOW64_64KEY,
            &mut hkey,
        )
    };
    if open_err != ERROR_SUCCESS {
        return None;
    }
    let _guard = RegKeyGuard(hkey);

    let mut val_type = REG_VALUE_TYPE::default();
    let mut cb_data = 0u32;
    // SAFETY: First call queries required EDID binary buffer size.
    let size_err = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(value_w.as_ptr()),
            None,
            Some(&mut val_type),
            None,
            Some(&mut cb_data),
        )
    };
    if size_err != ERROR_SUCCESS || val_type != REG_BINARY || !(128..=4096).contains(&cb_data) {
        return None;
    }

    let mut buf = vec![0u8; cb_data as usize];
    // SAFETY: `buf` is allocated for `cb_data` bytes matching the queried EDID size.
    let read_err = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(value_w.as_ptr()),
            None,
            Some(&mut val_type),
            Some(buf.as_mut_ptr()),
            Some(&mut cb_data),
        )
    };
    if read_err != ERROR_SUCCESS {
        return None;
    }
    buf.truncate(cb_data as usize);
    Some(buf)
}

pub(crate) fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

pub(crate) fn utf16_z_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&ch| ch == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end]).trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enumerate_display_topology_returns_consistent_ids_without_panicking() {
        let entries = enumerate_display_topology().expect("QueryDisplayConfig succeeds");
        let mut seen = HashSet::new();
        for entry in &entries {
            assert!(!entry.info.id.0.is_empty());
            assert!(!entry.info.device_name.is_empty());
            if !entry.device_path.is_empty() {
                assert!(
                    entry.adapter_id.is_some() && entry.source_id.is_some(),
                    "QueryDisplayConfig entry must retain sourceInfo adapter_id and source_id"
                );
            }
            assert!(
                seen.insert(entry.info.id.clone()),
                "duplicate MonitorId {:?}",
                entry.info.id
            );
        }
    }

    #[test]
    fn internal_panel_technology_flags_match_laptop_panels_only() {
        assert!(is_internal_output_technology(
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL
        ));
        assert!(is_internal_output_technology(
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED
        ));
        assert!(is_internal_output_technology(
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_LVDS
        ));
        assert!(is_internal_output_technology(
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EMBEDDED
        ));
        assert!(!is_internal_output_technology(
            windows::Win32::Devices::Display::DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HDMI
        ));
    }

    #[test]
    fn connection_type_labels_distinguish_external_and_internal_technologies() {
        use windows::Win32::Devices::Display::{
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_COMPONENT_VIDEO,
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EXTERNAL,
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_USB_TUNNEL,
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DVI, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HD15,
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HDMI, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_MIRACAST,
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_OTHER,
        };
        assert_eq!(
            connection_type_label(DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HDMI),
            "HDMI"
        );
        assert_eq!(
            connection_type_label(DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EXTERNAL),
            "DisplayPort"
        );
        assert_eq!(
            connection_type_label(DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_USB_TUNNEL),
            "DisplayPort (USB-C tunnel)"
        );
        assert_eq!(
            connection_type_label(DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DVI),
            "DVI"
        );
        assert_eq!(
            connection_type_label(DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HD15),
            "VGA (HD15)"
        );
        assert_eq!(
            connection_type_label(DISPLAYCONFIG_OUTPUT_TECHNOLOGY_MIRACAST),
            "Miracast"
        );
        assert_eq!(
            connection_type_label(DISPLAYCONFIG_OUTPUT_TECHNOLOGY_COMPONENT_VIDEO),
            "Component video"
        );
        assert_eq!(
            connection_type_label(DISPLAYCONFIG_OUTPUT_TECHNOLOGY_OTHER),
            "Other"
        );
        assert_eq!(
            connection_type_label(DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL),
            "Internal"
        );
        assert_eq!(
            connection_type_label(DISPLAYCONFIG_OUTPUT_TECHNOLOGY_LVDS),
            "Internal (LVDS)"
        );
        assert_eq!(
            connection_type_label(DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED),
            "Internal (DisplayPort Embedded)"
        );
        assert_eq!(
            connection_type_label(
                windows::Win32::Devices::Display::DISPLAYCONFIG_VIDEO_OUTPUT_TECHNOLOGY(99)
            ),
            "Other (99)"
        );
    }

    #[test]
    fn output_technology_labels_cover_common_connection_types() {
        assert_eq!(
            output_technology_label(DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HDMI),
            "HDMI"
        );
        assert_eq!(
            output_technology_label(DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EXTERNAL),
            "DisplayPort"
        );
        assert_eq!(
            output_technology_label(DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL),
            "Internal"
        );
        assert_eq!(
            output_technology_label(DISPLAYCONFIG_VIDEO_OUTPUT_TECHNOLOGY(999)),
            "Unknown"
        );
    }

    #[test]
    fn advanced_color_parsers_distinguish_sdr_acm_and_hdr() {
        assert_eq!(
            parse_advanced_color_info_v2(0x1, 0),
            AdvancedColorState {
                hdr_active: false,
                acm_active: false,
            }
        );
        assert_eq!(
            parse_advanced_color_info_v2(0x3, 1),
            AdvancedColorState {
                hdr_active: false,
                acm_active: true,
            }
        );
        assert_eq!(
            parse_advanced_color_info_v2(0x3, 2),
            AdvancedColorState {
                hdr_active: true,
                acm_active: false,
            }
        );

        assert_eq!(
            parse_advanced_color_info_v1(0x1),
            AdvancedColorState {
                hdr_active: false,
                acm_active: false,
            }
        );
        assert_eq!(
            parse_advanced_color_info_v1(0x2),
            AdvancedColorState {
                hdr_active: true,
                acm_active: false,
            }
        );
        assert_eq!(
            parse_advanced_color_info_v1(0x6),
            AdvancedColorState {
                hdr_active: false,
                acm_active: true,
            }
        );
    }
}
