//! Pure EDID and Win32 display device-path parsing into stable [`MonitorId`] values.

use crate::MonitorId;

/// Parsed fields extracted from a 128-byte VESA EDID block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedEdid {
    pub manufacturer: String,
    pub product_code: u16,
    pub serial_number: Option<String>,
}

/// Parses the 3-letter PNP ID, product code, and serial number from raw EDID bytes.
pub fn parse_edid_bytes(edid: &[u8]) -> Option<ParsedEdid> {
    if edid.len() < 128 {
        return None;
    }
    const EDID_HEADER: [u8; 8] = [0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00];
    if edid[..8] != EDID_HEADER {
        return None;
    }

    let mfg_raw = u16::from_be_bytes([edid[8], edid[9]]);
    let manufacturer = decode_pnp_id(mfg_raw)?;
    let product_code = u16::from_le_bytes([edid[10], edid[11]]);

    let mut serial_number = None;
    for offset in [54usize, 72, 90, 108] {
        let block = &edid[offset..offset + 18];
        if block[0] == 0 && block[1] == 0 && block[2] == 0 && block[3] == 0xFF {
            let raw_ascii = &block[5..18];
            let end = raw_ascii
                .iter()
                .position(|&b| b == b'\n' || b == b'\r' || b == 0)
                .unwrap_or(raw_ascii.len());
            let candidate = String::from_utf8_lossy(&raw_ascii[..end])
                .trim()
                .to_string();
            if !candidate.is_empty() && candidate.chars().any(|c| c.is_ascii_alphanumeric()) {
                serial_number = Some(sanitize_token(&candidate));
                break;
            }
        }
    }

    if serial_number.is_none() {
        let numeric_serial = u32::from_le_bytes([edid[12], edid[13], edid[14], edid[15]]);
        if numeric_serial != 0 && numeric_serial != u32::MAX {
            serial_number = Some(format!("{numeric_serial:08X}"));
        }
    }

    Some(ParsedEdid {
        manufacturer,
        product_code,
        serial_number,
    })
}

/// Extracts `(pnp_model, instance_id)` from a Win32 `DISPLAYCONFIG_TARGET_DEVICE_NAME.monitorDevicePath`
/// such as `\\?\DISPLAY#AOC2403#7&1467512c&1&UID268#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}`.
pub fn parse_display_device_path(device_path: &str) -> Option<(String, String)> {
    let trimmed = device_path.trim().trim_start_matches(r"\\?\");
    let mut parts = trimmed.split('#');
    let class = parts.next()?;
    if !class.eq_ignore_ascii_case("DISPLAY") {
        return None;
    }
    let model = parts.next()?.trim();
    let instance = parts.next()?.trim();
    if model.is_empty() || instance.is_empty() {
        return None;
    }
    Some((model.to_string(), instance.to_string()))
}

/// Derives a stable, config-friendly [`MonitorId`] (e.g. `DEL_41A2_SN12345`) from
/// EDID metadata, Win32 `monitorDevicePath`, and GDI fallback attributes.
pub fn derive_monitor_id(
    parsed_edid: Option<&ParsedEdid>,
    device_path: &str,
    edid_mfg_raw: u16,
    edid_prod_raw: u16,
    connector_instance: u32,
    gdi_device_name: &str,
) -> MonitorId {
    if let Some(edid) = parsed_edid {
        if let Some(serial) = &edid.serial_number {
            return MonitorId(format!(
                "{}_{:04X}_SN{}",
                edid.manufacturer, edid.product_code, serial
            ));
        }
        if let Some((_, instance)) = parse_display_device_path(device_path) {
            return MonitorId(format!(
                "{}_{:04X}_{}",
                edid.manufacturer,
                edid.product_code,
                sanitize_token(&instance)
            ));
        }
        return MonitorId(format!(
            "{}_{:04X}_C{}",
            edid.manufacturer, edid.product_code, connector_instance
        ));
    }

    if let Some((model, instance)) = parse_display_device_path(device_path) {
        return MonitorId(format!(
            "{}_{}",
            sanitize_token(&model),
            sanitize_token(&instance)
        ));
    }

    if edid_mfg_raw != 0 || edid_prod_raw != 0 {
        let mfg = decode_pnp_id(edid_mfg_raw.swap_bytes())
            .or_else(|| decode_pnp_id(edid_mfg_raw))
            .unwrap_or_else(|| format!("{edid_mfg_raw:04X}"));
        return MonitorId(format!("{mfg}_{edid_prod_raw:04X}_C{connector_instance}"));
    }

    let cleaned = sanitize_token(gdi_device_name.trim_start_matches(r"\\.\"));
    if cleaned.is_empty() {
        MonitorId(format!("DISPLAY_C{connector_instance}"))
    } else {
        MonitorId(cleaned)
    }
}

/// Ensures every active monitor receives a unique [`MonitorId`] even if two identical
/// displays report identical or zeroed EDID serial numbers.
pub fn disambiguate_monitor_ids(monitors: &mut [crate::MonitorInfo]) {
    use std::collections::HashMap;

    let mut counts: HashMap<String, usize> = HashMap::new();
    for mon in monitors.iter() {
        *counts.entry(mon.id.0.clone()).or_insert(0) += 1;
    }

    let mut seen: HashMap<String, usize> = HashMap::new();
    for mon in monitors.iter_mut() {
        let base = mon.id.0.clone();
        if counts.get(&base).copied().unwrap_or(0) > 1 {
            let idx = seen.entry(base.clone()).or_insert(0);
            *idx += 1;
            let suffix = mon
                .device_name
                .trim_start_matches(r"\\.\")
                .replace(|c: char| !c.is_ascii_alphanumeric(), "");
            if suffix.is_empty() {
                mon.id = MonitorId(format!("{base}_{idx}"));
            } else {
                mon.id = MonitorId(format!("{base}_{suffix}_{idx}"));
            }
        }
    }
}

fn decode_pnp_id(be_word: u16) -> Option<String> {
    let c1 = ((be_word >> 10) & 0x1F) as u8;
    let c2 = ((be_word >> 5) & 0x1F) as u8;
    let c3 = (be_word & 0x1F) as u8;
    if !(1..=26).contains(&c1) || !(1..=26).contains(&c2) || !(1..=26).contains(&c3) {
        return None;
    }
    String::from_utf8(vec![b'A' + c1 - 1, b'A' + c2 - 1, b'A' + c3 - 1]).ok()
}

fn sanitize_token(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect::<String>()
        .trim_matches('_')
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MonitorInfo, RectI32};

    fn sample_edid(
        mfg_be: u16,
        prod_le: u16,
        serial_le: u32,
        ascii_serial: Option<&str>,
    ) -> Vec<u8> {
        let mut edid = vec![0u8; 128];
        edid[..8].copy_from_slice(&[0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00]);
        edid[8..10].copy_from_slice(&mfg_be.to_be_bytes());
        edid[10..12].copy_from_slice(&prod_le.to_le_bytes());
        edid[12..16].copy_from_slice(&serial_le.to_le_bytes());
        if let Some(serial) = ascii_serial {
            let block = &mut edid[54..72];
            block[3] = 0xFF;
            let bytes = serial.as_bytes();
            let copy_len = bytes.len().min(13);
            block[5..5 + copy_len].copy_from_slice(&bytes[..copy_len]);
            if copy_len < 13 {
                block[5 + copy_len] = b'\n';
            }
        }
        edid
    }

    #[test]
    fn parses_edid_pnp_product_and_ascii_serial() {
        // AOC = (1, 15, 3) => 0x05E3
        let edid = sample_edid(0x05E3, 0x2403, 0x0000_224B, Some("SN987654"));
        let parsed = parse_edid_bytes(&edid).expect("valid EDID");
        assert_eq!(parsed.manufacturer, "AOC");
        assert_eq!(parsed.product_code, 0x2403);
        assert_eq!(parsed.serial_number.as_deref(), Some("SN987654"));
    }

    #[test]
    fn falls_back_to_numeric_edid_serial_when_ascii_descriptor_absent() {
        // DEL = (4, 5, 12) => (4<<10)|(5<<5)|12 = 0x10AC
        let edid = sample_edid(0x10AC, 0x41A2, 0x0001_2345, None);
        let parsed = parse_edid_bytes(&edid).expect("valid EDID");
        assert_eq!(parsed.manufacturer, "DEL");
        assert_eq!(parsed.product_code, 0x41A2);
        assert_eq!(parsed.serial_number.as_deref(), Some("00012345"));

        let id = derive_monitor_id(
            Some(&parsed),
            r"\\?\DISPLAY#DEL41A2#5&abc&0&UID256#{e6f07b5f}",
            0,
            0,
            0,
            r"\\.\DISPLAY1",
        );
        assert_eq!(id.0, "DEL_41A2_SN00012345");
    }

    #[test]
    fn rejects_invalid_or_short_edid_and_uses_device_path_fallback() {
        assert!(parse_edid_bytes(&[0u8; 64]).is_none());
        assert!(parse_edid_bytes(&[1u8; 128]).is_none());

        let id = derive_monitor_id(
            None,
            r"\\?\DISPLAY#AOC2403#7&1467512c&1&UID268#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}",
            0,
            0,
            0,
            r"\\.\DISPLAY1",
        );
        assert_eq!(id.0, "AOC2403_7_1467512c_1_UID268");
    }

    #[test]
    fn disambiguates_duplicate_monitor_ids() {
        let base = MonitorInfo {
            id: MonitorId("DEL_41A2_SN0001".to_string()),
            device_name: r"\\.\DISPLAY1".to_string(),
            friendly_name: "Dell".to_string(),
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
        };
        let mut second = base.clone();
        second.device_name = r"\\.\DISPLAY2".to_string();
        second.is_primary = false;

        let mut list = vec![base, second];
        disambiguate_monitor_ids(&mut list);
        assert_ne!(list[0].id, list[1].id);
        assert!(list[0].id.0.contains("DISPLAY1"));
        assert!(list[1].id.0.contains("DISPLAY2"));
    }
}
