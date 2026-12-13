//! CIE 1931 Planckian locus color temperature math and 16-bit GDI gamma LUT builder.

use serde::{Deserialize, Serialize};

/// Minimum supported color temperature in Kelvin (deep candlelight / darkroom).
pub const MIN_KELVIN: f64 = 1000.0;
/// Maximum supported color temperature in Kelvin.
pub const MAX_KELVIN: f64 = 10_000.0;
/// Neutral D65 daylight white point in Kelvin.
pub const NEUTRAL_KELVIN: f64 = 6500.0;

/// Lowest effective per-channel scale permitted by standard Windows GDI readability
/// heuristics when `GdiIcmGammaRange` has not been unlocked (`32899 / 65535 > 0.50`).
pub const GDI_MIN_CHANNEL_SCALE: f32 = 0.502;

const PLANCKIAN_LOCUS_MIN_KELVIN: f64 = 1667.0;
const CANDLELIGHT_FLOOR_GREEN_LINEAR: f64 = 0.025;

/// 16-bit per-channel lookup table matching Win32 `SetDeviceGammaRamp` (`WORD[3][256]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GammaRamp {
    #[serde(with = "serde_lut_256")]
    pub red: [u16; 256],
    #[serde(with = "serde_lut_256")]
    pub green: [u16; 256],
    #[serde(with = "serde_lut_256")]
    pub blue: [u16; 256],
}

mod serde_lut_256 {
    use std::fmt;

    use serde::de::{Error, IgnoredAny, SeqAccess, Visitor};
    use serde::ser::SerializeTuple;
    use serde::{Deserializer, Serializer};

    pub fn serialize<S: Serializer>(lut: &[u16; 256], serializer: S) -> Result<S::Ok, S::Error> {
        let mut tup = serializer.serialize_tuple(256)?;
        for &val in lut {
            tup.serialize_element(&val)?;
        }
        tup.end()
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<[u16; 256], D::Error> {
        struct LutVisitor;

        impl<'de> Visitor<'de> for LutVisitor {
            type Value = [u16; 256];

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a sequence of exactly 256 u16 values")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut out = [0u16; 256];
                for (idx, slot) in out.iter_mut().enumerate() {
                    *slot = seq
                        .next_element()?
                        .ok_or_else(|| Error::invalid_length(idx, &self))?;
                }
                if seq.next_element::<IgnoredAny>()?.is_some() {
                    return Err(Error::invalid_length(257, &self));
                }
                Ok(out)
            }
        }

        deserializer.deserialize_tuple(256, LutVisitor)
    }
}

/// Result of building a gamma ramp, including whether standard Windows GDI
/// readability bounds clamped any channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GammaRampOutput {
    pub ramp: GammaRamp,
    pub clamped_by_gdi_limit: bool,
}

impl GammaRamp {
    /// Returns the identity/neutral 16-bit linear gamma ramp (`[0, 257, ..., 65535]`).
    pub fn neutral() -> Self {
        let mut channel = [0u16; 256];
        for (i, slot) in channel.iter_mut().enumerate() {
            *slot = (i as u16) * 257;
        }
        Self {
            red: channel,
            green: channel,
            blue: channel,
        }
    }

    /// Returns `true` if every channel is monotonically non-decreasing across `0..256`.
    pub fn is_monotonic(&self) -> bool {
        Self::channel_is_monotonic(&self.red)
            && Self::channel_is_monotonic(&self.green)
            && Self::channel_is_monotonic(&self.blue)
    }

    /// Returns `true` if all three channels satisfy standard Windows `SetDeviceGammaRamp`
    /// readability heuristics without requiring `GdiIcmGammaRange = 256`:
    /// monotonic non-decreasing, endpoint `>= 0x8000`, and deviation from identity `<= 0x7FFF`.
    pub fn passes_standard_gdi_bounds(&self) -> bool {
        Self::channel_passes_standard_gdi(&self.red)
            && Self::channel_passes_standard_gdi(&self.green)
            && Self::channel_passes_standard_gdi(&self.blue)
    }

    fn channel_is_monotonic(ch: &[u16; 256]) -> bool {
        ch.windows(2).all(|pair| pair[1] >= pair[0])
    }

    fn channel_passes_standard_gdi(ch: &[u16; 256]) -> bool {
        if !Self::channel_is_monotonic(ch) || ch[255] < 0x8000 {
            return false;
        }
        ch.iter().enumerate().all(|(i, &val)| {
            let identity = (i as i32) * 257;
            (i32::from(val) - identity).abs() <= 0x7FFF
        })
    }
}

/// Converts a color temperature in Kelvin (`1000.0..=10000.0`) to normalized sRGB
/// display multipliers `[R, G, B]` in `0.0..=1.0`, calibrated so `6500K == [1.0, 1.0, 1.0]`.
///
/// Uses Kim et al. (2002) CIE 1931 Planckian locus polynomials for `1667K..=10000K`,
/// white-point normalized against the `6500K` locus reference and sRGB-companded so
/// multiplying framebuffer values produces accurate correlated color temperature on sRGB displays.
/// Below `1667K` down to `1000K`, smoothly tapers green toward deep amber/candlelight.
pub fn kelvin_to_rgb(kelvin: f64) -> [f32; 3] {
    let t = if kelvin.is_finite() {
        kelvin.clamp(MIN_KELVIN, MAX_KELVIN)
    } else if kelvin.is_sign_positive() && kelvin.is_infinite() {
        MAX_KELVIN
    } else if kelvin.is_sign_negative() && kelvin.is_infinite() {
        MIN_KELVIN
    } else {
        NEUTRAL_KELVIN
    };

    if (t - NEUTRAL_KELVIN).abs() < 1e-9 {
        return [1.0, 1.0, 1.0];
    }

    let ref_lin = planckian_linear_rgb(NEUTRAL_KELVIN);
    let target_lin = if t >= PLANCKIAN_LOCUS_MIN_KELVIN {
        planckian_linear_rgb(t)
    } else {
        let base_1667 = planckian_linear_rgb(PLANCKIAN_LOCUS_MIN_KELVIN);
        let u = (t - MIN_KELVIN) / (PLANCKIAN_LOCUS_MIN_KELVIN - MIN_KELVIN);
        let g =
            CANDLELIGHT_FLOOR_GREEN_LINEAR + (base_1667[1] - CANDLELIGHT_FLOOR_GREEN_LINEAR) * u;
        [1.0, g, 0.0]
    };

    let mut adjusted = [
        (target_lin[0] / ref_lin[0]).max(0.0),
        (target_lin[1] / ref_lin[1]).max(0.0),
        (target_lin[2] / ref_lin[2]).max(0.0),
    ];

    let max_ch = adjusted[0].max(adjusted[1]).max(adjusted[2]).max(1e-12);
    for ch in &mut adjusted {
        *ch = (*ch / max_ch).clamp(0.0, 1.0);
    }

    [
        linear_to_srgb_compand(adjusted[0]) as f32,
        linear_to_srgb_compand(adjusted[1]) as f32,
        linear_to_srgb_compand(adjusted[2]) as f32,
    ]
}

/// Builds a 16-bit per-channel [`GammaRamp`] from normalized RGB multipliers and
/// software brightness (`0.1..=1.0`), respecting Windows GDI readability bounds unless
/// `extended_gamma_unlocked` is `true`.
pub fn build_gamma_ramp(
    rgb_multiplier: [f32; 3],
    software_brightness: f32,
    extended_gamma_unlocked: bool,
) -> GammaRampOutput {
    let brightness = sanitize_unit(software_brightness, 1.0).clamp(0.1, 1.0);
    let mut clamped_by_gdi_limit = false;

    let mut resolve_scale = |raw_mul: f32| -> f32 {
        let mul = sanitize_unit(raw_mul, 1.0);
        let desired = (mul * brightness).clamp(0.0, 1.0);
        if !extended_gamma_unlocked && desired < GDI_MIN_CHANNEL_SCALE {
            clamped_by_gdi_limit = true;
            GDI_MIN_CHANNEL_SCALE
        } else {
            desired
        }
    };

    let r_scale = resolve_scale(rgb_multiplier[0]);
    let g_scale = resolve_scale(rgb_multiplier[1]);
    let b_scale = resolve_scale(rgb_multiplier[2]);

    GammaRampOutput {
        ramp: GammaRamp {
            red: build_channel_lut(r_scale),
            green: build_channel_lut(g_scale),
            blue: build_channel_lut(b_scale),
        },
        clamped_by_gdi_limit,
    }
}

/// Rec.709 luma weights for grayscale desaturation of resolved RGB
/// multipliers (#73).
pub const GRAYSCALE_LUMA_WEIGHTS: [f32; 3] = [0.2126, 0.7152, 0.0722];

/// Desaturates a resolved RGB multiplier triple into an equal-channel grey
/// multiplier: every channel becomes the Rec.709 luminance-weighted sum of
/// the (sanitized) inputs, so feeding the result to [`build_gamma_ramp`]
/// yields identical per-channel LUTs. Software brightness is intentionally
/// NOT folded in here — the builder already multiplies by it.
#[must_use]
pub fn grayscale_rgb_multiplier(rgb_multiplier: [f32; 3]) -> [f32; 3] {
    let mut luminance = 0.0_f32;
    for (channel, weight) in rgb_multiplier
        .into_iter()
        .zip(GRAYSCALE_LUMA_WEIGHTS.iter())
    {
        luminance += sanitize_unit(channel, 1.0) * weight;
    }
    let grey = luminance.clamp(0.0, 1.0);
    [grey, grey, grey]
}

/// Effective per-channel scale a greyscale target lands on in
/// [`build_gamma_ramp`]: luminance of `rgb_multiplier` times sanitized
/// software brightness, clamped exactly like the builder (including the
/// [`GDI_MIN_CHANNEL_SCALE`] readability floor unless
/// `extended_gamma_unlocked`).
#[must_use]
pub fn grayscale_effective_scale(
    rgb_multiplier: [f32; 3],
    software_brightness: f32,
    extended_gamma_unlocked: bool,
) -> f32 {
    let brightness = sanitize_unit(software_brightness, 1.0).clamp(0.1, 1.0);
    let desired = (grayscale_rgb_multiplier(rgb_multiplier)[0] * brightness).clamp(0.0, 1.0);
    if !extended_gamma_unlocked && desired < GDI_MIN_CHANNEL_SCALE {
        GDI_MIN_CHANNEL_SCALE
    } else {
        desired
    }
}

fn build_channel_lut(scale: f32) -> [u16; 256] {
    let mut lut = [0u16; 256];
    let scale = f64::from(scale.clamp(0.0, 1.0));
    let mut prev = 0u16;
    for (i, slot) in lut.iter_mut().enumerate() {
        let val = ((i as f64 / 255.0) * scale * 65535.0)
            .round()
            .clamp(0.0, 65535.0) as u16;
        let monotonic = val.max(prev);
        *slot = monotonic;
        prev = monotonic;
    }
    lut
}

fn sanitize_unit(val: f32, fallback: f32) -> f32 {
    if val.is_finite() {
        val.clamp(0.0, 1.0)
    } else {
        fallback
    }
}

fn planckian_linear_rgb(kelvin: f64) -> [f64; 3] {
    let t = kelvin.clamp(PLANCKIAN_LOCUS_MIN_KELVIN, 25_000.0);

    let x = if t <= 4000.0 {
        -0.266_123_9e9 / t.powi(3) - 0.234_358_9e6 / t.powi(2) + 0.877_695_6e3 / t + 0.179_910
    } else {
        -3.025_846_9e9 / t.powi(3) + 2.107_037_9e6 / t.powi(2) + 0.222_634_7e3 / t + 0.240_390
    };

    let y = if t <= 2222.0 {
        -1.106_381_4 * x.powi(3) - 1.348_110_20 * x.powi(2) + 2.185_558_32 * x - 0.202_196_83
    } else if t <= 4000.0 {
        -0.954_947_6 * x.powi(3) - 1.374_185_93 * x.powi(2) + 2.091_370_15 * x - 0.167_488_67
    } else {
        3.081_758_0 * x.powi(3) - 5.873_386_70 * x.powi(2) + 3.751_129_97 * x - 0.370_014_83
    };

    // Convert CIE xyY (Y = 1.0) -> CIE XYZ
    let big_x = x / y;
    let big_y = 1.0;
    let big_z = (1.0 - x - y) / y;

    // Standard sRGB / Rec.709 (D65) XYZ -> Linear RGB matrix
    let r = (3.240_454_2 * big_x - 1.537_138_5 * big_y - 0.498_531_4 * big_z).max(0.0);
    let g = (-0.969_266_0 * big_x + 1.876_010_8 * big_y + 0.041_556_0 * big_z).max(0.0);
    let b = (0.055_643_4 * big_x - 0.204_025_9 * big_y + 1.057_225_2 * big_z).max(0.0);

    let max_ch = r.max(g).max(b).max(1e-12);
    [r / max_ch, g / max_ch, b / max_ch]
}

fn linear_to_srgb_compand(linear: f64) -> f64 {
    let c = linear.clamp(0.0, 1.0);
    if c <= 0.003_130_8 {
        12.92 * c
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    }
}

/// Converts an sRGB-companded channel value (`0.0..=1.0`) back to linear light intensity.
#[must_use]
pub fn srgb_to_linear(srgb: f64) -> f64 {
    let c = srgb.clamp(0.0, 1.0);
    if c <= 0.040_45 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_rgb_exact(actual: [f32; 3], expected: [f32; 3]) {
        assert_eq!(
            actual.map(f32::to_bits),
            expected.map(f32::to_bits),
            "expected {expected:?}, got {actual:?}"
        );
    }

    #[test]
    fn kelvin_6500_is_exact_neutral() {
        let rgb = kelvin_to_rgb(6500.0);
        assert_rgb_exact(rgb, [1.0, 1.0, 1.0]);
    }

    #[test]
    fn kelvin_1900_has_strong_warm_bias() {
        let rgb = kelvin_to_rgb(1900.0);
        assert!((rgb[0] - 1.0).abs() < 1e-5);
        assert!(rgb[1] > 0.45 && rgb[1] < 0.60, "green was {}", rgb[1]);
        assert!(rgb[2] < 0.05, "blue was {}", rgb[2]);
        assert!(rgb[0] > rgb[1] && rgb[1] > rgb[2]);
    }

    #[test]
    fn kelvin_curve_is_monotonic_and_continuous_across_range() {
        let mut prev = kelvin_to_rgb(1000.0);
        assert!((prev[0] - 1.0).abs() < 1e-5);
        assert_eq!(prev[2].to_bits(), 0.0_f32.to_bits());

        // Warm range: 1000K..=6500K — red stays 1.0, green and blue increase monotonically
        for k in (1050..=6500).step_by(50) {
            let cur = kelvin_to_rgb(f64::from(k));
            assert!((cur[0] - 1.0).abs() < 1e-5, "red dipped at {k}K");
            assert!(
                cur[1] >= prev[1] - 1e-5,
                "green decreased at {k}K: {} < {}",
                cur[1],
                prev[1]
            );
            assert!(
                cur[2] >= prev[2] - 1e-5,
                "blue decreased at {k}K: {} < {}",
                cur[2],
                prev[2]
            );
            prev = cur;
        }

        // Cool range: 6500K..=10000K — blue stays 1.0, red and green decrease monotonically
        prev = kelvin_to_rgb(6500.0);
        for k in (6550..=10000).step_by(50) {
            let cur = kelvin_to_rgb(f64::from(k));
            assert!((cur[2] - 1.0).abs() < 1e-5, "blue dipped at {k}K");
            assert!(cur[0] <= prev[0] + 1e-5, "red increased at {k}K");
            assert!(cur[1] <= prev[1] + 1e-5, "green increased at {k}K");
            assert!(cur[0] < cur[1] && cur[1] <= cur[2]);
            prev = cur;
        }
    }

    #[test]
    fn kelvin_handles_out_of_range_and_non_finite_inputs() {
        let min_rgb = kelvin_to_rgb(MIN_KELVIN);
        let max_rgb = kelvin_to_rgb(MAX_KELVIN);
        assert_rgb_exact(kelvin_to_rgb(f64::NAN), [1.0, 1.0, 1.0]);
        assert_rgb_exact(kelvin_to_rgb(200.0), min_rgb);
        assert_rgb_exact(kelvin_to_rgb(f64::NEG_INFINITY), min_rgb);
        assert_rgb_exact(kelvin_to_rgb(50_000.0), max_rgb);
        assert_rgb_exact(kelvin_to_rgb(f64::INFINITY), max_rgb);
    }

    #[test]
    fn neutral_gamma_ramp_matches_identity() {
        let ramp = GammaRamp::neutral();
        assert_eq!(ramp.red[0], 0);
        assert_eq!(ramp.red[255], 65535);
        assert!(ramp.is_monotonic());
        assert!(ramp.passes_standard_gdi_bounds());

        let out = build_gamma_ramp([1.0, 1.0, 1.0], 1.0, false);
        assert!(!out.clamped_by_gdi_limit);
        assert_eq!(out.ramp, ramp);
    }

    #[test]
    fn gdi_guardrail_clamps_extreme_warmth_until_unlocked() {
        let rgb_1900 = kelvin_to_rgb(1900.0);

        let locked = build_gamma_ramp(rgb_1900, 1.0, false);
        assert!(locked.clamped_by_gdi_limit);
        assert!(locked.ramp.is_monotonic());
        assert!(locked.ramp.passes_standard_gdi_bounds());

        let unlocked = build_gamma_ramp(rgb_1900, 0.3, true);
        assert!(!unlocked.clamped_by_gdi_limit);
        assert!(unlocked.ramp.is_monotonic());
        assert_eq!(unlocked.ramp.blue[255], 0);
        assert!(unlocked.ramp.red[255] < 25000);
    }

    #[test]
    fn standard_3400k_fits_without_registry_unlock() {
        let rgb_3400 = kelvin_to_rgb(3400.0);
        let out = build_gamma_ramp(rgb_3400, 1.0, false);
        assert!(!out.clamped_by_gdi_limit);
        assert!(out.ramp.passes_standard_gdi_bounds());
    }

    #[test]
    fn gamma_ramp_serde_round_trips_and_enforces_exact_256_length() {
        let ramp = build_gamma_ramp(kelvin_to_rgb(3400.0), 0.9, false).ramp;
        let json = serde_json::to_string(&ramp).expect("serialize GammaRamp");
        let decoded: GammaRamp = serde_json::from_str(&json).expect("deserialize GammaRamp");
        assert_eq!(decoded, ramp);

        let short_arr = vec![0u16; 255];
        let short_json = serde_json::json!({
            "red": short_arr,
            "green": vec![0u16; 256],
            "blue": vec![0u16; 256],
        });
        assert!(serde_json::from_value::<GammaRamp>(short_json).is_err());

        let long_arr = vec![0u16; 257];
        let long_json = serde_json::json!({
            "red": long_arr,
            "green": vec![0u16; 256],
            "blue": vec![0u16; 256],
        });
        assert!(serde_json::from_value::<GammaRamp>(long_json).is_err());
    }

    #[test]
    fn grayscale_multiplier_endpoints_and_primaries() {
        // Black and white endpoints.
        assert_rgb_exact(grayscale_rgb_multiplier([0.0, 0.0, 0.0]), [0.0, 0.0, 0.0]);
        let white = grayscale_rgb_multiplier([1.0, 1.0, 1.0]);
        assert!(
            white.iter().all(|c| (c - 1.0).abs() < 1e-6),
            "white must stay white, got {white:?}"
        );
        // Rec.709 primaries: the equal grey channel is that primary's weight.
        for (rgb, expected) in [
            ([1.0, 0.0, 0.0], 0.2126_f32),
            ([0.0, 1.0, 0.0], 0.7152),
            ([0.0, 0.0, 1.0], 0.0722),
        ] {
            let grey = grayscale_rgb_multiplier(rgb);
            assert!(
                grey.iter().all(|c| (c - expected).abs() < 1e-6),
                "primary {rgb:?} expected grey {expected}, got {grey:?}"
            );
        }
    }

    #[test]
    fn grayscale_multiplier_is_equal_channels_and_sanitizes() {
        let warm = kelvin_to_rgb(3400.0);
        let grey = grayscale_rgb_multiplier(warm);
        assert_eq!(grey[0].to_bits(), grey[1].to_bits());
        assert_eq!(grey[1].to_bits(), grey[2].to_bits());
        // Warmth desaturates to a mid grey between the blue and red channels.
        assert!(grey[0] > warm[2] && grey[0] < warm[0], "grey was {grey:?}");
        // Channels sanitize like the ramp builder: finite clamp to 0..=1,
        // non-finite settles on 1.0 ([1, 0, 1] -> 0.2126 + 0.0722).
        let messy = grayscale_rgb_multiplier([2.0, -1.0, f32::NAN]);
        assert!(
            messy.iter().all(|c| (c - 0.2848).abs() < 1e-6),
            "got {messy:?}"
        );
    }

    #[test]
    fn grayscale_effective_scale_matches_builder_with_gdi_floor_parity() {
        // (rgb, software brightness, extended unlocked, expected scale, clamped)
        let cases: [([f32; 3], f32, bool, f32, bool); 5] = [
            ([1.0, 1.0, 1.0], 1.0, false, 1.0, false),
            ([0.0, 0.0, 0.0], 1.0, false, GDI_MIN_CHANNEL_SCALE, true),
            ([0.0, 0.0, 1.0], 0.5, false, GDI_MIN_CHANNEL_SCALE, true),
            ([0.0, 0.0, 1.0], 0.5, true, 0.0361, false),
            (kelvin_to_rgb(3400.0), 0.9, false, -1.0, false),
        ];
        for (rgb, sw, unlocked, expected, clamped) in cases {
            let grey = grayscale_rgb_multiplier(rgb);
            let scale = grayscale_effective_scale(rgb, sw, unlocked);
            if expected >= 0.0 {
                assert!(
                    (scale - expected).abs() < 1e-6,
                    "rgb={rgb:?} sw={sw} unlocked={unlocked}: scale {scale} != {expected}"
                );
            }
            let out = build_gamma_ramp(grey, sw, unlocked);
            assert_eq!(out.clamped_by_gdi_limit, clamped, "rgb={rgb:?} sw={sw}");
            assert_eq!(out.ramp.red, out.ramp.green, "channels must be equal");
            assert_eq!(out.ramp.green, out.ramp.blue, "channels must be equal");
            let endpoint = (scale * 65535.0).round() as u16;
            assert!(
                (i32::from(out.ramp.red[255]) - i32::from(endpoint)).abs() <= 1,
                "endpoint {} != scale-derived {endpoint}",
                out.ramp.red[255]
            );
            if unlocked {
                assert!(!out.ramp.passes_standard_gdi_bounds() || scale >= 0.5);
            } else {
                assert!(
                    out.ramp.passes_standard_gdi_bounds(),
                    "locked grey ramp must pass GDI bounds: rgb={rgb:?} sw={sw}"
                );
            }
        }
    }

    #[test]
    fn srgb_to_linear_inverts_linear_to_srgb_compand() {
        for lin in [0.0, 0.001, 0.02, 0.25, 0.5, 0.85, 1.0] {
            let srgb = linear_to_srgb_compand(lin);
            let round_trip = srgb_to_linear(srgb);
            assert!(
                (round_trip - lin).abs() < 1e-6,
                "lin={lin}, srgb={srgb}, round_trip={round_trip}"
            );
        }
        assert_eq!(srgb_to_linear(-0.5), 0.0);
        assert_eq!(srgb_to_linear(1.5), 1.0);
    }
}
