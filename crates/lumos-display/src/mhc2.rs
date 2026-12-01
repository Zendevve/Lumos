//! Pure ICC/`MHC2` color profile builder, quantized HDR bank metadata, and
//! Windows Color System (`--setup-hdr`) installation helpers.

use lumos_core::color::{MAX_KELVIN, MIN_KELVIN, kelvin_to_rgb, srgb_to_linear};

use crate::DisplayError;

pub const MHC2_KELVIN_MIN: u16 = MIN_KELVIN as u16;
pub const MHC2_KELVIN_MAX: u16 = MAX_KELVIN as u16;
pub const MHC2_KELVIN_STEP: u16 = 200;
pub const MHC2_BRIGHTNESS_MIN_PCT: u8 = 10;
pub const MHC2_BRIGHTNESS_MAX_PCT: u8 = 100;
pub const MHC2_BRIGHTNESS_STEP_PCT: u8 = 10;
pub const LUMOS_MHC2_PREFIX: &str = "Lumos_MHC2_";
pub const LUMOS_MHC2_SUFFIX: &str = ".icm";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct QuantizedMhc2Key {
    pub kelvin: u16,
    pub brightness_pct: u8,
}

impl QuantizedMhc2Key {
    /// Quantizes arbitrary Kelvin and `0.1..=1.0` Software Brightness into the nearest
    /// `200K x 10%` bank slot.
    pub fn from_state(kelvin: f64, software_brightness: f32) -> Self {
        let safe_kelvin = if kelvin.is_finite() {
            kelvin.clamp(f64::from(MHC2_KELVIN_MIN), f64::from(MHC2_KELVIN_MAX))
        } else {
            6500.0
        };
        let k_steps = ((safe_kelvin - f64::from(MHC2_KELVIN_MIN)) / f64::from(MHC2_KELVIN_STEP))
            .round() as u16;
        let snapped_kelvin =
            (MHC2_KELVIN_MIN + k_steps * MHC2_KELVIN_STEP).clamp(MHC2_KELVIN_MIN, MHC2_KELVIN_MAX);

        let safe_sw = if software_brightness.is_finite() {
            software_brightness.clamp(0.1, 1.0)
        } else {
            1.0
        };
        let b_steps =
            ((f64::from(safe_sw) * 100.0) / f64::from(MHC2_BRIGHTNESS_STEP_PCT)).round() as u8;
        let snapped_brightness = (b_steps * MHC2_BRIGHTNESS_STEP_PCT)
            .clamp(MHC2_BRIGHTNESS_MIN_PCT, MHC2_BRIGHTNESS_MAX_PCT);

        Self {
            kelvin: snapped_kelvin,
            brightness_pct: snapped_brightness,
        }
    }

    pub fn filename(self) -> String {
        format!(
            "{LUMOS_MHC2_PREFIX}{}K_{}pct{LUMOS_MHC2_SUFFIX}",
            self.kelvin, self.brightness_pct
        )
    }
}

/// Deterministic key for non-bank custom RGB tint + Software Brightness `MHC2` profiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CustomMhc2Key {
    pub r_milli: u16,
    pub g_milli: u16,
    pub b_milli: u16,
    pub brightness_pct: u8,
}

impl CustomMhc2Key {
    /// Quantizes per-channel RGB gains (`0.0..=1.0`, `0.001` resolution) and Software
    /// Brightness (`10%..=100%`, `1%` resolution) into a deterministic custom profile key.
    #[must_use]
    pub fn from_state(rgb_multiplier: [f32; 3], software_brightness: f32) -> Self {
        let to_milli = |v: f32| -> u16 {
            let safe = if v.is_finite() {
                v.clamp(0.0, 1.0)
            } else {
                1.0
            };
            (f64::from(safe) * 1000.0).round().clamp(0.0, 1000.0) as u16
        };
        let safe_sw = if software_brightness.is_finite() {
            software_brightness.clamp(0.1, 1.0)
        } else {
            1.0
        };
        let brightness_pct = (f64::from(safe_sw) * 100.0).round().clamp(10.0, 100.0) as u8;
        Self {
            r_milli: to_milli(rgb_multiplier[0]),
            g_milli: to_milli(rgb_multiplier[1]),
            b_milli: to_milli(rgb_multiplier[2]),
            brightness_pct,
        }
    }

    #[must_use]
    pub fn rgb_multiplier(self) -> [f32; 3] {
        [
            f32::from(self.r_milli) / 1000.0,
            f32::from(self.g_milli) / 1000.0,
            f32::from(self.b_milli) / 1000.0,
        ]
    }

    #[must_use]
    pub fn software_brightness(self) -> f32 {
        f32::from(self.brightness_pct) / 100.0
    }

    #[must_use]
    pub fn filename(self) -> String {
        format!(
            "{LUMOS_MHC2_PREFIX}Custom_{:04}_{:04}_{:04}_{:03}pct{LUMOS_MHC2_SUFFIX}",
            self.r_milli, self.g_milli, self.b_milli, self.brightness_pct
        )
    }

    #[must_use]
    pub fn to_cli_spec(self) -> String {
        format!(
            "{},{},{},{}",
            self.r_milli, self.g_milli, self.b_milli, self.brightness_pct
        )
    }

    pub fn parse_cli_spec(spec: &str) -> Result<Self, DisplayError> {
        let parts: Vec<&str> = spec.trim().split(',').collect();
        if parts.len() != 4 {
            return Err(DisplayError::BackendFailure(format!(
                "invalid custom MHC2 spec '{spec}': expected r_milli,g_milli,b_milli,brightness_pct"
            )));
        }
        let parse_milli = |raw: &str, name: &str| -> Result<u16, DisplayError> {
            let v: u16 = raw.trim().parse().map_err(|_| {
                DisplayError::BackendFailure(format!("invalid {name} value '{raw}' in '{spec}'"))
            })?;
            if v > 1000 {
                return Err(DisplayError::BackendFailure(format!(
                    "{name} ({v}) must be within 0..=1000"
                )));
            }
            Ok(v)
        };
        let r_milli = parse_milli(parts[0], "r_milli")?;
        let g_milli = parse_milli(parts[1], "g_milli")?;
        let b_milli = parse_milli(parts[2], "b_milli")?;
        let brightness_pct: u8 = parts[3].trim().parse().map_err(|_| {
            DisplayError::BackendFailure(format!(
                "invalid brightness_pct '{}' in '{spec}'",
                parts[3]
            ))
        })?;
        if !(10..=100).contains(&brightness_pct) {
            return Err(DisplayError::BackendFailure(format!(
                "brightness_pct ({brightness_pct}) must be within 10..=100"
            )));
        }
        Ok(Self {
            r_milli,
            g_milli,
            b_milli,
            brightness_pct,
        })
    }
}

/// Enumerates all 460 `(kelvin, brightness_pct)` pairs in the quantized HDR bank.
pub fn quantized_bank_keys() -> Vec<QuantizedMhc2Key> {
    let mut keys = Vec::with_capacity(460);
    let mut kelvin = MHC2_KELVIN_MIN;
    while kelvin <= MHC2_KELVIN_MAX {
        let mut pct = MHC2_BRIGHTNESS_MIN_PCT;
        while pct <= MHC2_BRIGHTNESS_MAX_PCT {
            keys.push(QuantizedMhc2Key {
                kelvin,
                brightness_pct: pct,
            });
            pct += MHC2_BRIGHTNESS_STEP_PCT;
        }
        kelvin += MHC2_KELVIN_STEP;
    }
    keys
}

/// Returns `true` when `filename` belongs to Lumos's installed `MHC2` profile set.
pub fn is_lumos_mhc2_filename(filename: &str) -> bool {
    let lower = filename.to_ascii_lowercase();
    lower.starts_with(&LUMOS_MHC2_PREFIX.to_ascii_lowercase())
        && lower.ends_with(&LUMOS_MHC2_SUFFIX.to_ascii_lowercase())
}

/// Returns `true` when `filename` matches one of the 460 quantized `200K x 10%` bank slots.
#[must_use]
pub fn is_bank_mhc2_filename(filename: &str) -> bool {
    let lower = filename.to_ascii_lowercase();
    let Some(stem) = lower
        .strip_prefix(&LUMOS_MHC2_PREFIX.to_ascii_lowercase())
        .and_then(|s| s.strip_suffix(&LUMOS_MHC2_SUFFIX.to_ascii_lowercase()))
    else {
        return false;
    };
    let Some((k_str, b_str)) = stem.split_once("k_") else {
        return false;
    };
    let Some(pct_str) = b_str.strip_suffix("pct") else {
        return false;
    };
    let Ok(kelvin) = k_str.parse::<u16>() else {
        return false;
    };
    let Ok(pct) = pct_str.parse::<u8>() else {
        return false;
    };
    (MHC2_KELVIN_MIN..=MHC2_KELVIN_MAX).contains(&kelvin)
        && (kelvin - MHC2_KELVIN_MIN).is_multiple_of(MHC2_KELVIN_STEP)
        && (MHC2_BRIGHTNESS_MIN_PCT..=MHC2_BRIGHTNESS_MAX_PCT).contains(&pct)
        && pct.is_multiple_of(MHC2_BRIGHTNESS_STEP_PCT)
}

/// Encodes a binary Windows 11 ICC v4.3 `.icm` profile carrying an `MHC2` calibration tag
/// for the requested RGB multiplier (`[r, g, b]` in `0.0..=1.0`) and `software_brightness`.
pub fn encode_mhc2_icc_profile(
    description: &str,
    rgb_multiplier: [f32; 3],
    software_brightness: f32,
) -> Vec<u8> {
    let mhc2_tag = build_mhc2_tag(rgb_multiplier, software_brightness);
    let desc_tag = encode_mluc(description);
    let cprt_tag = encode_mluc("Lumos");
    let wtpt_tag = encode_xyz_tag([0.950_45, 1.0, 1.089_05]);
    let r_xyz_tag = encode_xyz_tag([0.436_065_7, 0.222_488_4, 0.013_916_0]);
    let g_xyz_tag = encode_xyz_tag([0.385_147_1, 0.716_873_2, 0.097_076_4]);
    let b_xyz_tag = encode_xyz_tag([0.143_066_4, 0.060_607_9, 0.714_096_1]);
    let chad_tag = encode_chad_tag();
    let trc_tag = encode_srgb_parametric_trc();

    // Unique tag payloads (`rTRC`/`gTRC`/`bTRC` share one curve payload).
    let mut payloads: Vec<(&[u8; 4], Vec<u8>)> = vec![
        (b"MHC2", mhc2_tag),
        (b"chad", chad_tag),
        (b"cprt", cprt_tag),
        (b"desc", desc_tag),
        (b"bXYZ", b_xyz_tag),
        (b"gXYZ", g_xyz_tag),
        (b"rXYZ", r_xyz_tag),
        (b"wtpt", wtpt_tag),
        (b"rTRC", trc_tag),
    ];
    payloads.sort_by_key(|(sig, _)| **sig);

    let total_tags: usize = 11; // 9 unique payloads + gTRC & bTRC aliases
    let data_start = 128 + 4 + total_tags * 12;
    let aligned_data_start = align4(data_start);

    let mut body = Vec::new();
    let mut offsets: Vec<(&[u8; 4], u32, u32)> = Vec::with_capacity(total_tags);
    let mut trc_span = (0u32, 0u32);

    for (sig, payload) in payloads {
        while !body.len().is_multiple_of(4) {
            body.push(0);
        }
        let abs_offset = (aligned_data_start + body.len()) as u32;
        let len = payload.len() as u32;
        if sig == b"rTRC" {
            trc_span = (abs_offset, len);
        }
        offsets.push((sig, abs_offset, len));
        body.extend_from_slice(&payload);
    }
    offsets.push((b"gTRC", trc_span.0, trc_span.1));
    offsets.push((b"bTRC", trc_span.0, trc_span.1));
    offsets.sort_by_key(|(sig, _, _)| **sig);

    while !(aligned_data_start + body.len()).is_multiple_of(4) {
        body.push(0);
    }
    let total_size = aligned_data_start + body.len();

    let mut out = Vec::with_capacity(total_size);
    // 128-byte ICC v4.3 header
    out.extend_from_slice(&(total_size as u32).to_be_bytes());
    out.extend_from_slice(&0u32.to_be_bytes()); // Preferred CMM
    out.extend_from_slice(&0x0430_0000u32.to_be_bytes()); // Version 4.3.0
    out.extend_from_slice(b"mntr"); // Display profile class
    out.extend_from_slice(b"RGB "); // Data colour space
    out.extend_from_slice(b"XYZ "); // PCS
    for field in [2026u16, 11, 28, 0, 0, 0] {
        out.extend_from_slice(&field.to_be_bytes());
    }
    out.extend_from_slice(b"acsp"); // ICC signature
    out.extend_from_slice(b"MSFT"); // Primary platform
    out.extend_from_slice(&0u32.to_be_bytes()); // Profile flags
    out.extend_from_slice(&0u32.to_be_bytes()); // Manufacturer
    out.extend_from_slice(&0u32.to_be_bytes()); // Model
    out.extend_from_slice(&0u64.to_be_bytes()); // Device attributes
    out.extend_from_slice(&1u32.to_be_bytes()); // Relative colorimetric
    out.extend_from_slice(&f64_to_s15fixed16(0.964_202_88).to_be_bytes()); // PCS D50 X
    out.extend_from_slice(&f64_to_s15fixed16(1.0).to_be_bytes()); // PCS D50 Y
    out.extend_from_slice(&f64_to_s15fixed16(0.824_905_40).to_be_bytes()); // PCS D50 Z
    out.extend_from_slice(b"LMOS"); // Creator
    out.resize(128, 0);

    // Tag table
    out.extend_from_slice(&(total_tags as u32).to_be_bytes());
    for (sig, off, sz) in offsets {
        out.extend_from_slice(sig);
        out.extend_from_slice(&off.to_be_bytes());
        out.extend_from_slice(&sz.to_be_bytes());
    }
    out.resize(aligned_data_start, 0);
    out.extend_from_slice(&body);
    out
}

fn align4(val: usize) -> usize {
    (val + 3) & !3
}

fn f64_to_s15fixed16(val: f64) -> i32 {
    let clamped = if val.is_finite() {
        val.clamp(-32768.0, 32767.9999)
    } else {
        0.0
    };
    (clamped * 65536.0).round() as i32
}

fn sanitize_gain(val: f32) -> f64 {
    if val.is_finite() {
        f64::from(val.clamp(0.0, 1.0))
    } else {
        1.0
    }
}

fn build_mhc2_tag(rgb_multiplier: [f32; 3], software_brightness: f32) -> Vec<u8> {
    let sw = if software_brightness.is_finite() {
        f64::from(software_brightness.clamp(0.1, 1.0))
    } else {
        1.0
    };
    // Convert sRGB-companded multipliers + software brightness into linear light scaling
    // for Windows MHC2 linear XYZ matrix application.
    let diag = [
        srgb_to_linear(sanitize_gain(rgb_multiplier[0]) * sw),
        srgb_to_linear(sanitize_gain(rgb_multiplier[1]) * sw),
        srgb_to_linear(sanitize_gain(rgb_multiplier[2]) * sw),
    ];

    // Linear XYZ transform M = M_srgb_to_xyz * diag(r, g, b) * M_xyz_to_srgb.
    const SRGB_TO_XYZ: [[f64; 3]; 3] = [
        [0.412_456_4, 0.357_576_1, 0.180_437_5],
        [0.212_672_9, 0.715_152_2, 0.072_175_0],
        [0.019_333_9, 0.119_192_0, 0.950_304_1],
    ];
    const XYZ_TO_SRGB: [[f64; 3]; 3] = [
        [3.240_454_2, -1.537_138_5, -0.498_531_4],
        [-0.969_266_0, 1.876_010_8, 0.041_556_0],
        [0.055_643_4, -0.204_025_9, 1.057_225_2],
    ];

    let mut matrix = [[0.0f64; 4]; 3];
    for row in 0..3 {
        for col in 0..3 {
            let mut sum = 0.0;
            for k in 0..3 {
                sum += SRGB_TO_XYZ[row][k] * diag[k] * XYZ_TO_SRGB[k][col];
            }
            matrix[row][col] = sum;
        }
    }

    let mut tag = Vec::with_capacity(132);
    tag.extend_from_slice(b"MHC2");
    tag.extend_from_slice(&0u32.to_be_bytes());
    tag.extend_from_slice(&2u32.to_be_bytes()); // Identity 2-entry 1D LUT per channel
    tag.extend_from_slice(&f64_to_s15fixed16(0.0).to_be_bytes()); // Min nits
    tag.extend_from_slice(&f64_to_s15fixed16(1000.0).to_be_bytes()); // Peak nits
    tag.extend_from_slice(&36u32.to_be_bytes()); // Matrix offset
    tag.extend_from_slice(&84u32.to_be_bytes()); // R LUT offset
    tag.extend_from_slice(&100u32.to_be_bytes()); // G LUT offset
    tag.extend_from_slice(&116u32.to_be_bytes()); // B LUT offset

    for row in matrix {
        for coeff in row {
            tag.extend_from_slice(&f64_to_s15fixed16(coeff).to_be_bytes());
        }
    }
    for _ in 0..3 {
        tag.extend_from_slice(b"sf32");
        tag.extend_from_slice(&0u32.to_be_bytes());
        tag.extend_from_slice(&f64_to_s15fixed16(0.0).to_be_bytes());
        tag.extend_from_slice(&f64_to_s15fixed16(1.0).to_be_bytes());
    }
    tag
}

fn encode_mluc(text: &str) -> Vec<u8> {
    let utf16: Vec<u16> = text.encode_utf16().collect();
    let byte_len = (utf16.len() * 2) as u32;
    let mut out = Vec::with_capacity(28 + byte_len as usize);
    out.extend_from_slice(b"mluc");
    out.extend_from_slice(&0u32.to_be_bytes());
    out.extend_from_slice(&1u32.to_be_bytes()); // 1 record
    out.extend_from_slice(&12u32.to_be_bytes()); // record size
    out.extend_from_slice(b"enUS");
    out.extend_from_slice(&byte_len.to_be_bytes());
    out.extend_from_slice(&28u32.to_be_bytes()); // offset from mluc start
    for unit in utf16 {
        out.extend_from_slice(&unit.to_be_bytes());
    }
    out
}

fn encode_xyz_tag(xyz: [f64; 3]) -> Vec<u8> {
    let mut out = Vec::with_capacity(20);
    out.extend_from_slice(b"XYZ ");
    out.extend_from_slice(&0u32.to_be_bytes());
    for val in xyz {
        out.extend_from_slice(&f64_to_s15fixed16(val).to_be_bytes());
    }
    out
}

fn encode_chad_tag() -> Vec<u8> {
    const BRADFORD_D65_TO_D50: [f64; 9] = [
        1.047_811_2,
        0.022_886_6,
        -0.050_127_0,
        0.029_542_4,
        0.990_484_4,
        -0.017_049_1,
        -0.009_234_5,
        0.015_043_6,
        0.752_131_6,
    ];
    let mut out = Vec::with_capacity(44);
    out.extend_from_slice(b"sf32");
    out.extend_from_slice(&0u32.to_be_bytes());
    for val in BRADFORD_D65_TO_D50 {
        out.extend_from_slice(&f64_to_s15fixed16(val).to_be_bytes());
    }
    out
}

fn encode_srgb_parametric_trc() -> Vec<u8> {
    let params = [2.4, 1.0 / 1.055, 0.055 / 1.055, 1.0 / 12.92, 0.04045];
    let mut out = Vec::with_capacity(32);
    out.extend_from_slice(b"para");
    out.extend_from_slice(&0u32.to_be_bytes());
    out.extend_from_slice(&3u16.to_be_bytes()); // IEC 61966-2-1 sRGB transfer
    out.extend_from_slice(&0u16.to_be_bytes());
    for p in params {
        out.extend_from_slice(&f64_to_s15fixed16(p).to_be_bytes());
    }
    out
}

/// Outcome of running `--setup-hdr` (or `--setup-hdr --uninstall`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HdrSetupOutcome {
    AlreadyInstalled { count: usize },
    InstalledDirect { count: usize },
    InstalledElevated { count: usize },
    AlreadyUninstalled,
    UninstalledDirect { removed: usize },
    UninstalledElevated { removed: usize },
}

fn collect_lumos_mhc2_paths(
    dir: &std::path::Path,
) -> Result<Vec<std::path::PathBuf>, DisplayError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(DisplayError::BackendFailure(format!(
                "failed to enumerate {}: {e}",
                dir.display()
            )));
        }
    };
    let mut paths = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let path = entry.path();
        if is_lumos_mhc2_filename(&name_str) && path.is_file() {
            paths.push(path);
        }
    }
    Ok(paths)
}

/// Returns `true` when every profile in the quantized 460-entry Lumos `MHC2` bank exists in `dir`.
#[must_use]
pub fn are_hdr_profiles_installed_in(dir: &std::path::Path) -> bool {
    let Ok(paths) = collect_lumos_mhc2_paths(dir) else {
        return false;
    };
    let present: std::collections::HashSet<String> = paths
        .into_iter()
        .filter_map(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().to_ascii_lowercase())
        })
        .collect();
    quantized_bank_keys()
        .into_iter()
        .all(|key| present.contains(&key.filename().to_ascii_lowercase()))
}

/// Writes the full 460-profile quantized `MHC2` bank into `dir` without invoking Windows APIs.
pub fn install_hdr_bank_to_dir(dir: &std::path::Path) -> Result<usize, DisplayError> {
    std::fs::create_dir_all(dir).map_err(|e| {
        DisplayError::BackendFailure(format!(
            "failed to create color profile directory {}: {e}",
            dir.display()
        ))
    })?;
    let keys = quantized_bank_keys();
    for &key in &keys {
        let bytes = encode_key_profile(key);
        let dest = dir.join(key.filename());
        std::fs::write(&dest, bytes).map_err(|e| {
            DisplayError::BackendFailure(format!(
                "failed to write MHC2 profile {}: {e}",
                dest.display()
            ))
        })?;
    }
    Ok(keys.len())
}

/// Removes only `Lumos_MHC2_*.icm` files from `dir`, preserving unrelated `.icm` profiles.
pub fn uninstall_hdr_bank_from_dir(dir: &std::path::Path) -> Result<usize, DisplayError> {
    let paths = collect_lumos_mhc2_paths(dir)?;
    for path in &paths {
        std::fs::remove_file(path).map_err(|e| {
            DisplayError::BackendFailure(format!(
                "failed to remove MHC2 profile {}: {e}",
                path.display()
            ))
        })?;
    }
    Ok(paths.len())
}

/// Outcome of installing an on-demand custom non-bank `MHC2` `.icm` profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CustomMhc2InstallOutcome {
    AlreadyInstalled,
    InstalledDirect,
    InstalledElevated,
}

/// Returns `true` when `filename` is a single safe basename installed in `dir`.
#[must_use]
pub fn is_mhc2_profile_installed_in(dir: &std::path::Path, filename: &str) -> bool {
    let trimmed = filename.trim();
    if trimmed.is_empty() {
        return false;
    }
    let mut comps = std::path::Path::new(trimmed).components();
    let is_single_normal = matches!(
        (comps.next(), comps.next()),
        (Some(std::path::Component::Normal(_)), None)
    );
    is_single_normal && dir.join(trimmed).is_file()
}

/// Writes a custom non-bank `MHC2` `.icm` profile into `dir` without invoking Windows APIs.
pub fn install_custom_mhc2_profile_to_dir(
    dir: &std::path::Path,
    rgb_multiplier: [f32; 3],
    software_brightness: f32,
) -> Result<CustomMhc2Key, DisplayError> {
    let key = CustomMhc2Key::from_state(rgb_multiplier, software_brightness);
    std::fs::create_dir_all(dir).map_err(|e| {
        DisplayError::BackendFailure(format!(
            "failed to create color profile directory {}: {e}",
            dir.display()
        ))
    })?;
    let bytes = encode_custom_profile(key);
    let dest = dir.join(key.filename());
    std::fs::write(&dest, bytes).map_err(|e| {
        DisplayError::BackendFailure(format!(
            "failed to write custom MHC2 profile {}: {e}",
            dest.display()
        ))
    })?;
    Ok(key)
}

fn encode_key_profile(key: QuantizedMhc2Key) -> Vec<u8> {
    let rgb = kelvin_to_rgb(f64::from(key.kelvin));
    let sw = f32::from(key.brightness_pct) / 100.0;
    let desc = format!("Lumos MHC2 {}K {}%", key.kelvin, key.brightness_pct);
    encode_mhc2_icc_profile(&desc, rgb, sw)
}

fn encode_custom_profile(key: CustomMhc2Key) -> Vec<u8> {
    let desc = format!(
        "Lumos MHC2 Custom RGB({:.3},{:.3},{:.3}) {}%",
        f32::from(key.r_milli) / 1000.0,
        f32::from(key.g_milli) / 1000.0,
        f32::from(key.b_milli) / 1000.0,
        key.brightness_pct
    );
    encode_mhc2_icc_profile(&desc, key.rgb_multiplier(), key.software_brightness())
}

/// Returns `true` when Lumos's quantized 460-entry `MHC2` ICC bank is installed in Windows Color System.
#[must_use]
pub fn are_hdr_profiles_installed() -> bool {
    #[cfg(windows)]
    {
        win::system_color_directory()
            .map(|dir| are_hdr_profiles_installed_in(&dir))
            .unwrap_or(false)
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Returns `true` when the named `MHC2` `.icm` file is installed in the Windows system color directory.
#[must_use]
pub fn is_mhc2_profile_installed(filename: &str) -> bool {
    #[cfg(windows)]
    {
        win::system_color_directory()
            .map(|dir| is_mhc2_profile_installed_in(&dir, filename))
            .unwrap_or(false)
    }
    #[cfg(not(windows))]
    {
        let _ = filename;
        false
    }
}

/// Installs an on-demand custom non-bank `MHC2` `.icm` profile into Windows Color System,
/// requesting UAC elevation via `ShellExecuteExW("runas")` only when called interactively
/// from an unelevated process. Never call automatically during startup or animation ticks.
pub fn install_custom_mhc2_profile(
    rgb_multiplier: [f32; 3],
    software_brightness: f32,
    already_elevated_attempt: bool,
) -> Result<CustomMhc2InstallOutcome, DisplayError> {
    let key = CustomMhc2Key::from_state(rgb_multiplier, software_brightness);
    install_custom_mhc2_key(key, already_elevated_attempt)
}

/// Installs a specific [`CustomMhc2Key`] into Windows Color System (requesting UAC on `ERROR_ACCESS_DENIED`).
pub fn install_custom_mhc2_key(
    key: CustomMhc2Key,
    already_elevated_attempt: bool,
) -> Result<CustomMhc2InstallOutcome, DisplayError> {
    #[cfg(windows)]
    {
        win::install_custom_mhc2_key_system(key, already_elevated_attempt)
    }
    #[cfg(not(windows))]
    {
        let _ = (key, already_elevated_attempt);
        Err(DisplayError::Unsupported(
            "MHC2 custom profile installation is only supported on Windows".to_string(),
        ))
    }
}

/// Installs (`uninstall = false`) or removes (`uninstall = true`) the quantized Lumos `MHC2` ICC bank,
/// requesting UAC elevation via `ShellExecuteExW("runas")` when run from an unelevated process.
pub fn setup_hdr_profiles(
    uninstall: bool,
    already_elevated_attempt: bool,
) -> Result<HdrSetupOutcome, DisplayError> {
    #[cfg(windows)]
    {
        win::setup_hdr_profiles(uninstall, already_elevated_attempt)
    }
    #[cfg(not(windows))]
    {
        let _ = (uninstall, already_elevated_attempt);
        Err(DisplayError::Unsupported(
            "MHC2 HDR ICC bank installation is only supported on Windows".to_string(),
        ))
    }
}

#[cfg(all(windows, test))]
pub(crate) use win::query_display_associated_profiles;
#[cfg(windows)]
pub(crate) use win::{
    apply_display_profile_association, query_display_default_profile,
    restore_display_profile_association,
};

#[cfg(windows)]
mod win {
    use std::ffi::OsStr;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::{Path, PathBuf};

    use tracing::debug;
    use windows::Win32::Foundation::{
        E_INVALIDARG, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND,
        ERROR_NOT_FOUND, ERROR_NOT_SUPPORTED, HLOCAL, LUID, LocalFree, WIN32_ERROR,
    };
    use windows::Win32::UI::ColorSystem::{
        COLORPROFILESUBTYPE, CPST_EXTENDED_DISPLAY_COLOR_MODE, CPST_RGB_WORKING_SPACE,
        CPST_STANDARD_DISPLAY_COLOR_MODE, CPT_ICC, ColorProfileAddDisplayAssociation,
        ColorProfileGetDisplayDefault, ColorProfileGetDisplayList,
        ColorProfileRemoveDisplayAssociation, ColorProfileSetDisplayDefaultAssociation,
        GetColorDirectoryW, InstallColorProfileW, UninstallColorProfileW,
        WCS_PROFILE_MANAGEMENT_SCOPE_CURRENT_USER,
    };
    use windows::core::{HRESULT, PCWSTR, PWSTR};

    use super::{
        CustomMhc2InstallOutcome, CustomMhc2Key, HdrSetupOutcome, are_hdr_profiles_installed_in,
        collect_lumos_mhc2_paths, encode_custom_profile, encode_key_profile,
        is_lumos_mhc2_filename, is_mhc2_profile_installed_in, quantized_bank_keys,
    };
    use crate::{DisplayError, Mhc2ColorMode};

    struct TempDirGuard(PathBuf);

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    pub(super) fn system_color_directory() -> Result<PathBuf, DisplayError> {
        let mut needed_bytes = 0u32;
        // SAFETY: Querying required byte length with `None` output buffer.
        let _ = unsafe { GetColorDirectoryW(PCWSTR::null(), None, &mut needed_bytes) };
        let cap_units = usize::try_from(needed_bytes / 2).unwrap_or(260).max(260) + 4;
        let mut buf = vec![0u16; cap_units];
        let mut buf_bytes = (buf.len() * 2) as u32;

        // SAFETY: `buf` is writable for `buf_bytes` bytes.
        let ok = unsafe {
            GetColorDirectoryW(
                PCWSTR::null(),
                Some(PWSTR(buf.as_mut_ptr())),
                &mut buf_bytes,
            )
        };
        if !ok.as_bool() {
            return Err(DisplayError::BackendFailure(format!(
                "GetColorDirectoryW failed: {}",
                std::io::Error::last_os_error()
            )));
        }

        let nul_pos = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let path = PathBuf::from(std::ffi::OsString::from_wide(&buf[..nul_pos]));
        if path.as_os_str().is_empty() {
            return Err(DisplayError::BackendFailure(
                "GetColorDirectoryW returned an empty path".to_string(),
            ));
        }
        Ok(path)
    }

    pub(super) fn setup_hdr_profiles(
        uninstall: bool,
        already_elevated_attempt: bool,
    ) -> Result<HdrSetupOutcome, DisplayError> {
        if uninstall {
            uninstall_system_bank(already_elevated_attempt)
        } else {
            install_system_bank(already_elevated_attempt)
        }
    }

    fn install_system_bank(
        already_elevated_attempt: bool,
    ) -> Result<HdrSetupOutcome, DisplayError> {
        let color_dir = system_color_directory()?;
        let keys = quantized_bank_keys();
        if are_hdr_profiles_installed_in(&color_dir) {
            return Ok(HdrSetupOutcome::AlreadyInstalled { count: keys.len() });
        }

        let stage_dir = TempDirGuard(
            std::env::temp_dir().join(format!("lumos_mhc2_stage_{}", std::process::id())),
        );
        std::fs::create_dir_all(&stage_dir.0).map_err(|e| {
            DisplayError::BackendFailure(format!(
                "failed to create staging directory {}: {e}",
                stage_dir.0.display()
            ))
        })?;

        let mut access_denied = false;
        for &key in &keys {
            let staged_path = stage_dir.0.join(key.filename());
            std::fs::write(&staged_path, encode_key_profile(key)).map_err(|e| {
                DisplayError::BackendFailure(format!(
                    "failed to write staged MHC2 profile {}: {e}",
                    staged_path.display()
                ))
            })?;
            let wide = os_str_to_wide_null(staged_path.as_os_str());
            // SAFETY: `wide` points to a valid NUL-terminated UTF-16 path.
            let ok = unsafe { InstallColorProfileW(PCWSTR::null(), PCWSTR(wide.as_ptr())) };
            if !ok.as_bool() {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(ERROR_ACCESS_DENIED.0 as i32) {
                    access_denied = true;
                    break;
                }
                return Err(DisplayError::BackendFailure(format!(
                    "InstallColorProfileW failed for {}: {err}",
                    key.filename()
                )));
            }
        }

        if access_denied {
            drop(stage_dir);
            ensure_elevated(
                already_elevated_attempt,
                "installing",
                "--setup-hdr --setup-hdr-elevated",
            )?;
            if are_hdr_profiles_installed_in(&color_dir) {
                return Ok(HdrSetupOutcome::InstalledElevated { count: keys.len() });
            }
            return Err(DisplayError::BackendFailure(
                "elevated helper completed but Lumos MHC2 HDR profiles are still missing"
                    .to_string(),
            ));
        }

        if are_hdr_profiles_installed_in(&color_dir) {
            Ok(HdrSetupOutcome::InstalledDirect { count: keys.len() })
        } else {
            Err(DisplayError::BackendFailure(
                "InstallColorProfileW finished but not all 460 Lumos MHC2 profiles are present"
                    .to_string(),
            ))
        }
    }

    pub(super) fn install_custom_mhc2_key_system(
        key: CustomMhc2Key,
        already_elevated_attempt: bool,
    ) -> Result<CustomMhc2InstallOutcome, DisplayError> {
        let color_dir = system_color_directory()?;
        let filename = key.filename();
        if is_mhc2_profile_installed_in(&color_dir, &filename) {
            return Ok(CustomMhc2InstallOutcome::AlreadyInstalled);
        }

        let stage_dir = TempDirGuard(
            std::env::temp_dir().join(format!("lumos_mhc2_custom_stage_{}", std::process::id())),
        );
        std::fs::create_dir_all(&stage_dir.0).map_err(|e| {
            DisplayError::BackendFailure(format!(
                "failed to create custom MHC2 staging directory {}: {e}",
                stage_dir.0.display()
            ))
        })?;
        let staged_path = stage_dir.0.join(&filename);
        std::fs::write(&staged_path, encode_custom_profile(key)).map_err(|e| {
            DisplayError::BackendFailure(format!(
                "failed to write staged custom MHC2 profile {}: {e}",
                staged_path.display()
            ))
        })?;
        let wide = os_str_to_wide_null(staged_path.as_os_str());
        // SAFETY: `wide` points to a valid NUL-terminated UTF-16 path.
        let ok = unsafe { InstallColorProfileW(PCWSTR::null(), PCWSTR(wide.as_ptr())) };
        if !ok.as_bool() {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_ACCESS_DENIED.0 as i32) {
                drop(stage_dir);
                let params = format!(
                    "--install-custom-mhc2 {} --install-custom-mhc2-elevated",
                    key.to_cli_spec()
                );
                ensure_elevated(already_elevated_attempt, "installing custom", &params)?;
                if is_mhc2_profile_installed_in(&color_dir, &filename) {
                    return Ok(CustomMhc2InstallOutcome::InstalledElevated);
                }
                return Err(DisplayError::BackendFailure(format!(
                    "elevated helper completed but custom MHC2 profile {filename} is still missing"
                )));
            }
            return Err(DisplayError::BackendFailure(format!(
                "InstallColorProfileW failed for {filename}: {err}"
            )));
        }

        if is_mhc2_profile_installed_in(&color_dir, &filename) {
            Ok(CustomMhc2InstallOutcome::InstalledDirect)
        } else {
            Err(DisplayError::BackendFailure(format!(
                "InstallColorProfileW finished but {filename} is not present in {}",
                color_dir.display()
            )))
        }
    }

    fn uninstall_system_bank(
        already_elevated_attempt: bool,
    ) -> Result<HdrSetupOutcome, DisplayError> {
        let color_dir = system_color_directory()?;
        let targets = collect_lumos_mhc2_paths(&color_dir)?;
        if targets.is_empty() {
            return Ok(HdrSetupOutcome::AlreadyUninstalled);
        }

        let initial_count = targets.len();
        let mut removed = 0usize;
        let mut access_denied = false;
        for path in &targets {
            // `UninstallColorProfileW` requires the profile file name relative to the WCS color directory.
            let profile_name = profile_name_for_wcs_uninstall(path).ok_or_else(|| {
                DisplayError::BackendFailure(format!(
                    "invalid MHC2 profile path missing filename: {}",
                    path.display()
                ))
            })?;
            let wide = os_str_to_wide_null(profile_name);
            // SAFETY: `wide` points to a valid NUL-terminated UTF-16 profile filename.
            let ok = unsafe { UninstallColorProfileW(PCWSTR::null(), PCWSTR(wide.as_ptr()), true) };
            if ok.as_bool() {
                if path.exists() {
                    match std::fs::remove_file(path) {
                        Ok(()) => removed += 1,
                        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                            access_denied = true;
                            break;
                        }
                        Err(e) => {
                            return Err(DisplayError::BackendFailure(format!(
                                "failed to remove {}: {e}",
                                path.display()
                            )));
                        }
                    }
                } else {
                    removed += 1;
                }
                continue;
            }

            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_ACCESS_DENIED.0 as i32) {
                access_denied = true;
                break;
            }
            match std::fs::remove_file(path) {
                Ok(()) => removed += 1,
                Err(io_err) if io_err.kind() == std::io::ErrorKind::PermissionDenied => {
                    access_denied = true;
                    break;
                }
                Err(io_err) => {
                    return Err(DisplayError::BackendFailure(format!(
                        "UninstallColorProfileW failed for {}: {err}; file removal failed: {io_err}",
                        path.display()
                    )));
                }
            }
        }

        if access_denied {
            ensure_elevated(
                already_elevated_attempt,
                "uninstalling",
                "--setup-hdr --uninstall --setup-hdr-elevated",
            )?;
            let remaining = collect_lumos_mhc2_paths(&color_dir)?;
            if remaining.is_empty() {
                return Ok(HdrSetupOutcome::UninstalledElevated {
                    removed: initial_count,
                });
            }
            return Err(DisplayError::BackendFailure(format!(
                "elevated helper completed but {} Lumos MHC2 profiles still remain",
                remaining.len()
            )));
        }

        Ok(HdrSetupOutcome::UninstalledDirect { removed })
    }

    fn ensure_elevated(
        already_elevated_attempt: bool,
        action: &str,
        params: &str,
    ) -> Result<(), DisplayError> {
        if already_elevated_attempt {
            return Err(DisplayError::BackendFailure(format!(
                "access denied {action} MHC2 HDR profiles even in elevated mode"
            )));
        }
        crate::registry::elevate_self(params)
    }

    fn profile_name_for_wcs_uninstall(path: &Path) -> Option<&OsStr> {
        path.file_name()
    }

    fn os_str_to_wide_null(val: &OsStr) -> Vec<u16> {
        val.encode_wide().chain(Some(0)).collect()
    }

    struct LocalPwstrGuard(PWSTR);

    impl Drop for LocalPwstrGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was allocated via `LocalAlloc` by `ColorProfileGetDisplayDefault`.
                unsafe {
                    let _ = LocalFree(Some(HLOCAL(self.0.0.cast())));
                }
            }
        }
    }

    struct LocalDisplayListGuard {
        ptr: *mut PWSTR,
        count: u32,
    }

    impl LocalDisplayListGuard {
        fn names(&self) -> Vec<String> {
            if self.ptr.is_null() || self.count == 0 {
                return Vec::new();
            }
            // SAFETY: `self.ptr` points to `self.count` valid `PWSTR` elements until `self` drops.
            let entries = unsafe { std::slice::from_raw_parts(self.ptr, self.count as usize) };
            entries
                .iter()
                .filter(|p| !p.is_null())
                // SAFETY: Each non-null `PWSTR` entry points to a NUL-terminated UTF-16 string.
                .map(|&p| unsafe { read_pwstr_bounded(p) })
                .filter(|s| !s.is_empty())
                .collect()
        }
    }

    impl Drop for LocalDisplayListGuard {
        fn drop(&mut self) {
            if !self.ptr.is_null() {
                // SAFETY: `self.ptr` was allocated as one `LocalAlloc` block by `ColorProfileGetDisplayList`.
                unsafe {
                    let _ = LocalFree(Some(HLOCAL(self.ptr.cast())));
                }
            }
        }
    }

    /// Reads a NUL-terminated UTF-16 string returned by `mscms.dll` with a hard upper bound.
    unsafe fn read_pwstr_bounded(ptr: PWSTR) -> String {
        if ptr.is_null() {
            return String::new();
        }
        let mut len = 0usize;
        while len < 32_768 {
            // SAFETY: Caller guarantees `ptr` points to a NUL-terminated UTF-16 buffer.
            let ch = unsafe { *ptr.0.add(len) };
            if ch == 0 {
                break;
            }
            len += 1;
        }
        // SAFETY: `ptr.0` contains `len` initialized `u16` code units prior to NUL.
        let slice = unsafe { std::slice::from_raw_parts(ptr.0, len) };
        String::from_utf16_lossy(slice).trim().to_string()
    }

    fn hresult_matches_win32(hr: HRESULT, win32: WIN32_ERROR) -> bool {
        let code = hr.0 as u32;
        code == (0x8007_0000 | win32.0) || code == win32.0
    }

    fn is_not_found_hr(hr: HRESULT) -> bool {
        hresult_matches_win32(hr, ERROR_FILE_NOT_FOUND)
            || hresult_matches_win32(hr, ERROR_NOT_FOUND)
    }

    fn is_unsupported_subtype_hr(hr: HRESULT) -> bool {
        hr == E_INVALIDARG || hresult_matches_win32(hr, ERROR_NOT_SUPPORTED)
    }

    fn subtypes_for_mode(mode: Mhc2ColorMode) -> &'static [COLORPROFILESUBTYPE] {
        match mode {
            Mhc2ColorMode::Extended => &[CPST_EXTENDED_DISPLAY_COLOR_MODE],
            Mhc2ColorMode::Standard => &[CPST_STANDARD_DISPLAY_COLOR_MODE, CPST_RGB_WORKING_SPACE],
        }
    }

    pub(crate) fn query_display_default_profile(
        adapter_id: LUID,
        source_id: u32,
        mode: Mhc2ColorMode,
    ) -> Result<Option<String>, DisplayError> {
        let subtypes = subtypes_for_mode(mode);
        let mut last_err = None;

        for (idx, &subtype) in subtypes.iter().enumerate() {
            // SAFETY: Passing valid `(adapter_id, source_id)` and capturing returned `PWSTR` in RAII guard.
            let res = unsafe {
                ColorProfileGetDisplayDefault(
                    WCS_PROFILE_MANAGEMENT_SCOPE_CURRENT_USER,
                    adapter_id,
                    source_id,
                    CPT_ICC,
                    subtype,
                )
            };
            match res {
                Ok(pwstr) => {
                    let guard = LocalPwstrGuard(pwstr);
                    // SAFETY: `guard.0` is a valid `mscms.dll`-allocated `PWSTR` until `guard` drops.
                    let name = unsafe { read_pwstr_bounded(guard.0) };
                    if name.is_empty() || is_lumos_mhc2_filename(&name) {
                        return Ok(None);
                    }
                    return Ok(Some(name));
                }
                Err(err) if is_not_found_hr(err.code()) => {
                    return Ok(None);
                }
                Err(err) if idx + 1 < subtypes.len() && is_unsupported_subtype_hr(err.code()) => {
                    last_err = Some(err);
                    continue;
                }
                Err(err) => {
                    return Err(DisplayError::BackendFailure(format!(
                        "ColorProfileGetDisplayDefault failed (source_id={source_id}, mode={mode:?}): {err}"
                    )));
                }
            }
        }

        match last_err {
            Some(err) => Err(DisplayError::BackendFailure(format!(
                "ColorProfileGetDisplayDefault unsupported for source_id={source_id}: {err}"
            ))),
            None => Ok(None),
        }
    }

    pub(crate) fn query_display_associated_profiles(
        adapter_id: LUID,
        source_id: u32,
    ) -> Result<Vec<String>, DisplayError> {
        let mut list_ptr: *mut PWSTR = std::ptr::null_mut();
        let mut count = 0u32;
        // SAFETY: Output pointers are stack storage; returned `list_ptr` is wrapped in `LocalDisplayListGuard`.
        let res = unsafe {
            ColorProfileGetDisplayList(
                WCS_PROFILE_MANAGEMENT_SCOPE_CURRENT_USER,
                adapter_id,
                source_id,
                &mut list_ptr,
                &mut count,
            )
        };
        let guard = LocalDisplayListGuard {
            ptr: list_ptr,
            count,
        };
        match res {
            Ok(()) => Ok(guard.names()),
            Err(err) if is_not_found_hr(err.code()) => Ok(Vec::new()),
            Err(err) => Err(DisplayError::BackendFailure(format!(
                "ColorProfileGetDisplayList failed (source_id={source_id}): {err}"
            ))),
        }
    }

    fn set_display_default_with_fallback(
        adapter_id: LUID,
        source_id: u32,
        mode: Mhc2ColorMode,
        profile_name: &str,
    ) -> Result<(), windows::core::Error> {
        let wide = os_str_to_wide_null(OsStr::new(profile_name));
        let subtypes = subtypes_for_mode(mode);
        let mut last_err = None;
        for (idx, &subtype) in subtypes.iter().enumerate() {
            // SAFETY: `wide` is NUL-terminated UTF-16 for the duration of the FFI call.
            let res = unsafe {
                ColorProfileSetDisplayDefaultAssociation(
                    WCS_PROFILE_MANAGEMENT_SCOPE_CURRENT_USER,
                    PCWSTR(wide.as_ptr()),
                    CPT_ICC,
                    subtype,
                    adapter_id,
                    source_id,
                )
            };
            match res {
                Ok(()) => return Ok(()),
                Err(err) if idx + 1 < subtypes.len() && is_unsupported_subtype_hr(err.code()) => {
                    last_err = Some(err);
                    continue;
                }
                Err(err) => return Err(err),
            }
        }
        Err(last_err.unwrap_or_else(|| windows::core::Error::from(E_INVALIDARG)))
    }

    fn remove_display_association_ignoring_missing(
        adapter_id: LUID,
        source_id: u32,
        mode: Mhc2ColorMode,
        profile_name: &str,
    ) -> Result<(), DisplayError> {
        let wide = os_str_to_wide_null(OsStr::new(profile_name));
        let is_advanced = matches!(mode, Mhc2ColorMode::Extended);
        // SAFETY: `wide` is NUL-terminated UTF-16 for the duration of the call.
        let res = unsafe {
            ColorProfileRemoveDisplayAssociation(
                WCS_PROFILE_MANAGEMENT_SCOPE_CURRENT_USER,
                PCWSTR(wide.as_ptr()),
                adapter_id,
                source_id,
                is_advanced,
            )
        };
        match res {
            Ok(()) => Ok(()),
            Err(err) if is_not_found_hr(err.code()) => Ok(()),
            Err(err) => Err(DisplayError::BackendFailure(format!(
                "ColorProfileRemoveDisplayAssociation failed for '{profile_name}' (source_id={source_id}): {err}"
            ))),
        }
    }

    pub(crate) fn apply_display_profile_association(
        adapter_id: LUID,
        source_id: u32,
        mode: Mhc2ColorMode,
        profile_name: &str,
        prev_lumos_profile: Option<&str>,
    ) -> Result<(), DisplayError> {
        let wide = os_str_to_wide_null(OsStr::new(profile_name));
        let is_advanced = matches!(mode, Mhc2ColorMode::Extended);

        // SAFETY: `wide` is NUL-terminated UTF-16 for the duration of `ColorProfileAddDisplayAssociation`.
        let add_res = unsafe {
            ColorProfileAddDisplayAssociation(
                WCS_PROFILE_MANAGEMENT_SCOPE_CURRENT_USER,
                PCWSTR(wide.as_ptr()),
                adapter_id,
                source_id,
                true,
                is_advanced,
            )
        };
        let already_exists = match &add_res {
            Ok(()) => false,
            Err(err) if hresult_matches_win32(err.code(), ERROR_ALREADY_EXISTS) => true,
            Err(err) => {
                return Err(DisplayError::BackendFailure(format!(
                    "ColorProfileAddDisplayAssociation failed for '{profile_name}' (source_id={source_id}, mode={mode:?}): {err}"
                )));
            }
        };

        if let Err(err) =
            set_display_default_with_fallback(adapter_id, source_id, mode, profile_name)
        {
            if !already_exists
                && matches!(mode, Mhc2ColorMode::Standard)
                && is_unsupported_subtype_hr(err.code())
            {
                debug!(
                    profile = %profile_name,
                    source_id,
                    error = %err,
                    "ColorProfileSetDisplayDefaultAssociation subtype unsupported on SDR; relying on ColorProfileAddDisplayAssociation default"
                );
            } else {
                return Err(DisplayError::BackendFailure(format!(
                    "ColorProfileSetDisplayDefaultAssociation failed for '{profile_name}' (source_id={source_id}, mode={mode:?}): {err}"
                )));
            }
        }

        if let Some(prev) = prev_lumos_profile
            && !prev.eq_ignore_ascii_case(profile_name)
            && let Err(err) =
                remove_display_association_ignoring_missing(adapter_id, source_id, mode, prev)
        {
            debug!(
                prev_profile = %prev,
                source_id,
                error = %err,
                "Failed removing previous Lumos WCS association"
            );
        }

        Ok(())
    }

    pub(crate) fn restore_display_profile_association(
        adapter_id: LUID,
        source_id: u32,
        mode: Mhc2ColorMode,
        active_lumos_profile: Option<&str>,
        original_default: Option<&str>,
    ) -> Result<(), DisplayError> {
        let is_advanced = matches!(mode, Mhc2ColorMode::Extended);

        if let Some(orig) = original_default
            && !orig.is_empty()
            && !is_lumos_mhc2_filename(orig)
            && let Err(err) = set_display_default_with_fallback(adapter_id, source_id, mode, orig)
        {
            if is_not_found_hr(err.code()) {
                let orig_w = os_str_to_wide_null(OsStr::new(orig));
                // SAFETY: `orig_w` is NUL-terminated UTF-16 for the duration of the call.
                let add_res = unsafe {
                    ColorProfileAddDisplayAssociation(
                        WCS_PROFILE_MANAGEMENT_SCOPE_CURRENT_USER,
                        PCWSTR(orig_w.as_ptr()),
                        adapter_id,
                        source_id,
                        true,
                        is_advanced,
                    )
                };
                if let Err(add_err) = add_res
                    && !hresult_matches_win32(add_err.code(), ERROR_ALREADY_EXISTS)
                {
                    return Err(DisplayError::BackendFailure(format!(
                        "failed restoring original WCS profile '{orig}' (source_id={source_id}): {add_err}"
                    )));
                }
                let _ = set_display_default_with_fallback(adapter_id, source_id, mode, orig);
            } else {
                return Err(DisplayError::BackendFailure(format!(
                    "ColorProfileSetDisplayDefaultAssociation restore failed for '{orig}' (source_id={source_id}): {err}"
                )));
            }
        }

        if let Some(lumos) = active_lumos_profile {
            remove_display_association_ignoring_missing(adapter_id, source_id, mode, lumos)?;
        }

        if let Ok(associated) = query_display_associated_profiles(adapter_id, source_id) {
            for name in associated {
                if is_lumos_mhc2_filename(&name) {
                    let _ = remove_display_association_ignoring_missing(
                        adapter_id, source_id, mode, &name,
                    );
                }
            }
        }

        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn system_color_directory_resolves_existing_directory() {
            let dir = system_color_directory().expect("GetColorDirectoryW should succeed");
            assert!(
                dir.is_dir(),
                "expected existing Windows color directory, got {}",
                dir.display()
            );
        }

        #[test]
        fn wcs_uninstall_profile_name_uses_basename_only() {
            let path =
                Path::new(r"C:\Windows\System32\spool\drivers\color\Lumos_MHC2_3400K_80pct.icm");
            assert_eq!(
                profile_name_for_wcs_uninstall(path).and_then(OsStr::to_str),
                Some("Lumos_MHC2_3400K_80pct.icm")
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lumos_core::color::kelvin_to_rgb;

    fn read_be_u32(bytes: &[u8], offset: usize) -> u32 {
        u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap())
    }

    fn read_be_i32(bytes: &[u8], offset: usize) -> i32 {
        i32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap())
    }

    #[test]
    fn quantized_bank_covers_460_slots_and_identifies_lumos_filenames() {
        let keys = quantized_bank_keys();
        assert_eq!(keys.len(), 460);
        assert_eq!(keys.first().unwrap().kelvin, 1000);
        assert_eq!(keys.first().unwrap().brightness_pct, 10);
        assert_eq!(keys.last().unwrap().kelvin, 10000);
        assert_eq!(keys.last().unwrap().brightness_pct, 100);

        let sample = QuantizedMhc2Key::from_state(3350.0, 0.84);
        assert_eq!(sample.kelvin, 3400);
        assert_eq!(sample.brightness_pct, 80);
        assert_eq!(sample.filename(), "Lumos_MHC2_3400K_80pct.icm");
        assert!(is_lumos_mhc2_filename(&sample.filename()));
        assert!(!is_lumos_mhc2_filename("sRGB Color Space Profile.icm"));
    }

    #[test]
    fn encode_mhc2_icc_profile_writes_valid_big_endian_icc_and_mhc2_tag() {
        let rgb = kelvin_to_rgb(3400.0);
        let bytes = encode_mhc2_icc_profile("Lumos 3400K 80%", rgb, 0.8);

        assert!(bytes.len() > 132);
        assert_eq!(
            bytes.len() % 4,
            0,
            "ICC profile length must be 4-byte aligned"
        );
        assert_eq!(read_be_u32(&bytes, 0) as usize, bytes.len());
        assert_eq!(&bytes[12..16], b"mntr");
        assert_eq!(&bytes[16..20], b"RGB ");
        assert_eq!(&bytes[20..24], b"XYZ ");
        assert_eq!(&bytes[36..40], b"acsp");

        let tag_count = read_be_u32(&bytes, 128) as usize;
        assert!(tag_count >= 10);

        let mut mhc2_span: Option<(usize, usize)> = None;
        for i in 0..tag_count {
            let entry_off = 132 + i * 12;
            let sig = &bytes[entry_off..entry_off + 4];
            let off = read_be_u32(&bytes, entry_off + 4) as usize;
            let sz = read_be_u32(&bytes, entry_off + 8) as usize;
            assert_eq!(off % 4, 0, "ICC tag offset must be 4-byte aligned");
            assert!(off + sz <= bytes.len(), "ICC tag span must fit in profile");
            if sig == b"MHC2" {
                mhc2_span = Some((off, sz));
            }
        }

        let (mhc2_off, mhc2_sz) = mhc2_span.expect("profile must contain MHC2 tag");
        assert!(mhc2_sz >= 36 + 48);
        assert_eq!(&bytes[mhc2_off..mhc2_off + 4], b"MHC2");
        assert_eq!(read_be_u32(&bytes, mhc2_off + 4), 0);
        let lut_entries = read_be_u32(&bytes, mhc2_off + 8);
        assert!(lut_entries >= 2);
        let matrix_rel = read_be_u32(&bytes, mhc2_off + 20) as usize;
        assert_eq!(matrix_rel, 36);
        let expected_lut_offsets = [84usize, 100, 116];
        for (ch, expected_off) in expected_lut_offsets.iter().enumerate() {
            let lut_rel = read_be_u32(&bytes, mhc2_off + 24 + ch * 4) as usize;
            assert_eq!(lut_rel, *expected_off, "channel {ch} LUT offset mismatch");
            let lut_abs = mhc2_off + lut_rel;
            assert_eq!(&bytes[lut_abs..lut_abs + 4], b"sf32");
            assert_eq!(read_be_u32(&bytes, lut_abs + 4), 0);
            let min_val = read_be_i32(&bytes, lut_abs + 8) as f64 / 65536.0;
            let max_val = read_be_i32(&bytes, lut_abs + 12) as f64 / 65536.0;
            assert!(min_val.abs() < 1e-6);
            assert!((max_val - 1.0).abs() < 1e-6);
        }

        // Neutral profile encodes identity 3x3 matrix in XYZ space.
        let neutral = encode_mhc2_icc_profile("Lumos Neutral", [1.0, 1.0, 1.0], 1.0);
        let n_tags = read_be_u32(&neutral, 128) as usize;
        let n_mhc2 = (0..n_tags)
            .find_map(|i| {
                let off = 132 + i * 12;
                (&neutral[off..off + 4] == b"MHC2").then(|| read_be_u32(&neutral, off + 4) as usize)
            })
            .expect("neutral MHC2 tag");
        let n_mat = n_mhc2 + 36;
        let m00 = read_be_i32(&neutral, n_mat) as f64 / 65536.0;
        let m01 = read_be_i32(&neutral, n_mat + 4) as f64 / 65536.0;
        let m11 = read_be_i32(&neutral, n_mat + 20) as f64 / 65536.0;
        let m22 = read_be_i32(&neutral, n_mat + 40) as f64 / 65536.0;
        assert!((m00 - 1.0).abs() < 0.001, "m00={m00}");
        assert!(m01.abs() < 0.001, "m01={m01}");
        assert!((m11 - 1.0).abs() < 0.001, "m11={m11}");
        assert!((m22 - 1.0).abs() < 0.001, "m22={m22}");

        // Custom Tint + software brightness applies srgb_to_linear gains inside the linear XYZ matrix.
        let custom_rgb = [0.90f32, 0.72, 0.55];
        let custom = encode_mhc2_icc_profile("Lumos Custom Tint", custom_rgb, 0.85);
        let c_tags = read_be_u32(&custom, 128) as usize;
        let c_mhc2 = (0..c_tags)
            .find_map(|i| {
                let off = 132 + i * 12;
                (&custom[off..off + 4] == b"MHC2").then(|| read_be_u32(&custom, off + 4) as usize)
            })
            .expect("custom MHC2 tag");
        let c_mat = c_mhc2 + 36;
        let c00 = read_be_i32(&custom, c_mat) as f64 / 65536.0;
        let c11 = read_be_i32(&custom, c_mat + 20) as f64 / 65536.0;
        let c22 = read_be_i32(&custom, c_mat + 40) as f64 / 65536.0;
        let r_lin = srgb_to_linear(0.90 * 0.85);
        let g_lin = srgb_to_linear(0.72 * 0.85);
        let b_lin = srgb_to_linear(0.55 * 0.85);
        assert!(c00 < 0.75 && c00 > 0.45, "c00={c00} (r_lin={r_lin})");
        assert!(
            c11 < c00 && c22 < c11,
            "expected red > green > blue diagonal ({c00}, {c11}, {c22}) for gains ({r_lin}, {g_lin}, {b_lin})"
        );
        assert!(read_be_i32(&bytes, mhc2_off + 36 + 40) as f64 / 65536.0 < 0.50);
    }

    #[cfg(windows)]
    #[test]
    fn mscms_validates_generated_mhc2_icc_profile() {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;
        use windows::Win32::UI::ColorSystem::{
            CloseColorProfile, IsColorProfileValid, OpenColorProfileW, PROFILE, PROFILE_FILENAME,
            PROFILE_READ,
        };
        use windows::core::BOOL;

        let path =
            std::env::temp_dir().join(format!("lumos_mhc2_valid_test_{}.icm", std::process::id()));
        let bytes = encode_mhc2_icc_profile("Lumos Test MHC2", [1.0, 0.78, 0.52], 0.85);
        std::fs::write(&path, &bytes).expect("write temp .icm");

        struct ProfileGuard(isize);
        impl Drop for ProfileGuard {
            fn drop(&mut self) {
                if self.0 != 0 {
                    // SAFETY: `self.0` was opened by `OpenColorProfileW`.
                    unsafe {
                        let _ = CloseColorProfile(Some(self.0));
                    }
                }
            }
        }

        let mut wide: Vec<u16> = OsStr::new(&path).encode_wide().chain(Some(0)).collect();
        let profile = PROFILE {
            dwType: PROFILE_FILENAME,
            pProfileData: wide.as_mut_ptr().cast(),
            cbDataSize: (wide.len() * 2) as u32,
        };
        // SAFETY: `profile` points to NUL-terminated path for the duration of `OpenColorProfileW`.
        let handle = unsafe { OpenColorProfileW(&profile, PROFILE_READ, 1, 3) };
        assert_ne!(handle, 0, "OpenColorProfileW must open generated .icm");
        let _guard = ProfileGuard(handle);

        let mut valid = BOOL(0);
        // SAFETY: `handle` is an open ICC profile handle and `valid` is stack storage.
        let ok = unsafe { IsColorProfileValid(handle, &mut valid) };
        let _ = std::fs::remove_file(&path);
        assert!(
            ok.as_bool() && valid.as_bool(),
            "mscms IsColorProfileValid failed"
        );
    }

    #[test]
    fn hdr_bank_dir_install_check_and_uninstall_preserve_unrelated_icm_files() {
        let dir = std::env::temp_dir().join(format!(
            "lumos_mhc2_bank_test_{}_{}",
            std::process::id(),
            quantized_bank_keys().len()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");

        let vendor_profile = dir.join("OtherVendorProfile.icm");
        std::fs::write(&vendor_profile, b"keep-me").expect("write vendor profile");
        assert!(!are_hdr_profiles_installed_in(&dir));

        let installed = install_hdr_bank_to_dir(&dir).expect("install 460-profile bank");
        assert_eq!(installed, 460);
        assert!(are_hdr_profiles_installed_in(&dir));

        let single_path = dir.join("Lumos_MHC2_3400K_80pct.icm");
        std::fs::remove_file(&single_path).expect("remove one profile");
        assert!(!are_hdr_profiles_installed_in(&dir));

        let reinstalled = install_hdr_bank_to_dir(&dir).expect("reinstall bank");
        assert_eq!(reinstalled, 460);
        assert!(are_hdr_profiles_installed_in(&dir));

        let removed = uninstall_hdr_bank_from_dir(&dir).expect("uninstall bank");
        assert_eq!(removed, 460);
        assert!(!are_hdr_profiles_installed_in(&dir));
        assert_eq!(
            std::fs::read(&vendor_profile).expect("vendor profile must remain untouched"),
            b"keep-me"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn custom_mhc2_profile_naming_install_check_and_uninstall_work_deterministically() {
        let key_a = CustomMhc2Key::from_state([1.0, 0.12, 0.05], 0.60);
        let key_b = CustomMhc2Key::from_state([1.0, 0.1204, 0.0496], 0.602);
        assert_eq!(key_a, key_b);
        assert_eq!(
            key_a.filename(),
            "Lumos_MHC2_Custom_1000_0120_0050_060pct.icm"
        );
        assert!(is_lumos_mhc2_filename(&key_a.filename()));
        assert!(!is_bank_mhc2_filename(&key_a.filename()));
        assert!(is_bank_mhc2_filename("Lumos_MHC2_3400K_80pct.icm"));
        assert!(!is_bank_mhc2_filename("OtherVendorProfile.icm"));

        let parsed = CustomMhc2Key::parse_cli_spec(&key_a.to_cli_spec()).expect("parse cli spec");
        assert_eq!(parsed, key_a);
        assert!(CustomMhc2Key::parse_cli_spec("bad").is_err());
        assert!(CustomMhc2Key::parse_cli_spec("1001,100,100,60").is_err());
        assert!(CustomMhc2Key::parse_cli_spec("1000,100,100,5").is_err());

        let dir =
            std::env::temp_dir().join(format!("lumos_mhc2_custom_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");

        let vendor = dir.join("VendorDisplay.icm");
        std::fs::write(&vendor, b"vendor").expect("write vendor profile");
        assert!(!is_mhc2_profile_installed_in(&dir, &key_a.filename()));

        let installed = install_custom_mhc2_profile_to_dir(&dir, [1.0, 0.12, 0.05], 0.60)
            .expect("install custom");
        assert_eq!(installed, key_a);
        assert!(is_mhc2_profile_installed_in(&dir, &key_a.filename()));
        assert!(!is_mhc2_profile_installed_in(&dir, "../escape.icm"));

        // `--setup-hdr --uninstall` cleanup removes custom Lumos profiles too while preserving vendor `.icm`.
        let removed = uninstall_hdr_bank_from_dir(&dir).expect("uninstall lumos profiles");
        assert_eq!(removed, 1);
        assert!(!is_mhc2_profile_installed_in(&dir, &key_a.filename()));
        assert_eq!(std::fs::read(&vendor).unwrap(), b"vendor");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
