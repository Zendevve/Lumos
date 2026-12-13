//! Pure hardware-brightness output mapping (#68): per-monitor range remap
//! or calibration curve, applied as the final percent-space stage after
//! Calibration Offsets and before backend (panel/SDR) normalization.
//!
//! The mapping is hardware-only: software brightness and EEPROM guard
//! policy are untouched. A calibration curve, when configured (2-5
//! strictly monotonic points), wins over the linear range remap; the
//! defaults (range `0..=100`, empty curve) are the identity, byte-identical
//! to pre-#68 output.

use serde::{Deserialize, Serialize};

/// Minimum number of points for a configured calibration curve.
pub const MIN_CURVE_POINTS: usize = 2;
/// Maximum number of points for a calibration curve.
pub const MAX_CURVE_POINTS: usize = 5;

/// One calibration-curve point: `input` percent maps to `output` percent,
/// with linear interpolation between neighbouring points.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CurvePoint {
    pub input: u8,
    pub output: u8,
}

impl CurvePoint {
    #[must_use]
    pub const fn new(input: u8, output: u8) -> Self {
        Self { input, output }
    }
}

/// Validates curve points: empty (no curve) is valid; otherwise 2-5 points,
/// every value within `0..=100`, and both axes strictly increasing.
pub fn validate_curve_points(points: &[CurvePoint]) -> Result<(), String> {
    if points.is_empty() {
        return Ok(());
    }
    if points.len() < MIN_CURVE_POINTS {
        return Err(format!(
            "calibration curve needs at least {MIN_CURVE_POINTS} points (got {})",
            points.len()
        ));
    }
    if points.len() > MAX_CURVE_POINTS {
        return Err(format!(
            "calibration curve allows at most {MAX_CURVE_POINTS} points (got {})",
            points.len()
        ));
    }
    for (idx, point) in points.iter().enumerate() {
        if point.input > 100 {
            return Err(format!(
                "calibration curve point {idx} input ({}) must be <= 100",
                point.input
            ));
        }
        if point.output > 100 {
            return Err(format!(
                "calibration curve point {idx} output ({}) must be <= 100",
                point.output
            ));
        }
        if idx > 0 {
            let prev = points[idx - 1];
            if point.input <= prev.input {
                return Err(format!(
                    "calibration curve inputs must be strictly increasing (point {idx} input {} follows {})",
                    point.input, prev.input
                ));
            }
            if point.output <= prev.output {
                return Err(format!(
                    "calibration curve outputs must be strictly increasing (point {idx} output {} follows {})",
                    point.output, prev.output
                ));
            }
        }
    }
    Ok(())
}

/// Whether `points` form a configured (valid, non-empty) calibration curve.
#[must_use]
pub fn curve_is_valid(points: &[CurvePoint]) -> bool {
    points.len() >= MIN_CURVE_POINTS && validate_curve_points(points).is_ok()
}

/// Defensively normalizes curve points for intent builders: clamps each
/// value to `0..=100`, sorts by input, keeps only points strictly
/// increasing on both axes, and truncates to [`MAX_CURVE_POINTS`]. A lone
/// surviving point is dropped (a curve needs at least two points), so the
/// result is either empty or a valid curve.
#[must_use]
pub fn sanitize_curve_points(points: &[CurvePoint]) -> Vec<CurvePoint> {
    let mut sorted: Vec<CurvePoint> = points
        .iter()
        .map(|p| CurvePoint::new(p.input.min(100), p.output.min(100)))
        .collect();
    sorted.sort_by_key(|p| p.input);
    let mut kept: Vec<CurvePoint> = Vec::new();
    for point in sorted {
        if let Some(last) = kept.last()
            && (point.input <= last.input || point.output <= last.output)
        {
            continue;
        }
        kept.push(point);
        if kept.len() >= MAX_CURVE_POINTS {
            break;
        }
    }
    if kept.len() < MIN_CURVE_POINTS {
        return Vec::new();
    }
    kept
}

fn interp_round(value: i32, from_lo: i32, from_hi: i32, to_lo: i32, to_hi: i32) -> i32 {
    let span_from = from_hi - from_lo;
    if span_from <= 0 {
        return to_lo;
    }
    let offset = value - from_lo;
    let scaled = offset * (to_hi - to_lo);
    // Round to nearest for positive spans.
    to_lo + (scaled + span_from / 2) / span_from
}

/// Final hardware-brightness output mapping for one monitor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HwBrightnessMapping {
    /// Linear range low endpoint (input `0` maps here).
    pub range_low: u8,
    /// Linear range high endpoint (input `100` maps here).
    pub range_high: u8,
    /// Calibration curve points (empty = no curve; a valid curve wins).
    pub curve: Vec<CurvePoint>,
}

impl Default for HwBrightnessMapping {
    fn default() -> Self {
        Self {
            range_low: 0,
            range_high: 100,
            curve: Vec::new(),
        }
    }
}

impl HwBrightnessMapping {
    #[must_use]
    pub fn new(range_low: u8, range_high: u8, curve: Vec<CurvePoint>) -> Self {
        Self {
            range_low,
            range_high,
            curve,
        }
    }

    /// The identity mapping (range `0..=100`, no curve).
    #[must_use]
    pub fn identity() -> Self {
        Self::default()
    }

    /// Whether a valid calibration curve is configured (curve wins).
    #[must_use]
    pub fn has_curve(&self) -> bool {
        curve_is_valid(&self.curve)
    }

    /// Whether this mapping reproduces its input exactly.
    #[must_use]
    pub fn is_identity(&self) -> bool {
        !self.has_curve() && self.range_low == 0 && self.range_high == 100
    }

    /// Validates the range pair and the curve.
    pub fn validate(&self) -> Result<(), String> {
        if self.range_low > 100 {
            return Err(format!(
                "hardware brightness range low ({}) must be <= 100",
                self.range_low
            ));
        }
        if self.range_high > 100 {
            return Err(format!(
                "hardware brightness range high ({}) must be <= 100",
                self.range_high
            ));
        }
        if self.range_low > self.range_high {
            return Err(format!(
                "hardware brightness range low ({}) must be <= high ({})",
                self.range_low, self.range_high
            ));
        }
        validate_curve_points(&self.curve)
    }

    /// Maps an input-space percent (post-offset) to the backend percent.
    /// Invalid configurations degrade gracefully (curve -> range ->
    /// identity); config validation rejects them before they persist.
    #[must_use]
    pub fn map_percent(&self, input: u8) -> u8 {
        let input = input.min(100);
        if self.has_curve() {
            return map_curve_points(&self.curve, input, false);
        }
        if self.range_low <= 100 && self.range_high <= 100 && self.range_low <= self.range_high {
            return interp_round(
                i32::from(input),
                0,
                100,
                i32::from(self.range_low),
                i32::from(self.range_high),
            )
            .clamp(0, 100) as u8;
        }
        input
    }

    /// Inverse of [`Self::map_percent`]: recovers the input-space percent
    /// for a backend percent (hotkey/slider step derivation). Outputs
    /// outside the mapped span clamp to the nearest endpoint input.
    #[must_use]
    pub fn inverse_percent(&self, output: u8) -> u8 {
        let output = output.min(100);
        if self.has_curve() {
            return map_curve_points(&self.curve, output, true);
        }
        if self.range_low <= self.range_high && self.range_high <= 100 {
            let lo = i32::from(self.range_low);
            let hi = i32::from(self.range_high);
            if hi == lo {
                return 0;
            }
            return interp_round(i32::from(output), lo, hi, 0, 100).clamp(0, 100) as u8;
        }
        output
    }

    /// Input-space percent after stepping a backend (mapped) percent by
    /// `delta_percent` in input space, the hotkey-step derivation (#68/#79):
    /// inverse-map the backend percent, subtract the monitor brightness
    /// calibration `offset_percent`, clamp to `0..=100`, then add the delta
    /// and clamp again. A cursor at the mapped endpoints therefore moves
    /// one input percent per step exactly like an unmapped slider.
    #[must_use]
    pub fn input_after_step(
        &self,
        current_output: u8,
        delta_percent: i32,
        offset_percent: i32,
    ) -> u8 {
        let base = (i32::from(self.inverse_percent(current_output)) - offset_percent).clamp(0, 100);
        (base + delta_percent).clamp(0, 100) as u8
    }
}

/// Signed Master hardware-brightness delta (percent) for a tray-wheel
/// event of `notches` wheel notches (#79): one percent per notch, sign
/// flipped when `invert` (`general.tray_wheel_invert`) is set. Saturates
/// to the percent range so absurd notch counts cannot overflow.
#[must_use]
pub fn tray_wheel_percent_delta(notches: i32, invert: bool) -> i32 {
    let stepped = if invert {
        notches.saturating_neg()
    } else {
        notches
    };
    stepped.clamp(-100, 100)
}

fn map_curve_points(points: &[CurvePoint], value: u8, inverse: bool) -> u8 {
    let axis = |p: &CurvePoint| {
        if inverse {
            (i32::from(p.output), i32::from(p.input))
        } else {
            (i32::from(p.input), i32::from(p.output))
        }
    };
    let v = i32::from(value);
    let first = axis(&points[0]);
    let last = axis(&points[points.len() - 1]);
    if v <= first.0 {
        return first.1.clamp(0, 100) as u8;
    }
    if v >= last.0 {
        return last.1.clamp(0, 100) as u8;
    }
    for window in points.windows(2) {
        let (x0, y0) = axis(&window[0]);
        let (x1, y1) = axis(&window[1]);
        if v >= x0 && v <= x1 {
            return interp_round(v, x0, x1, y0, y1).clamp(0, 100) as u8;
        }
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    fn curve(points: &[(u8, u8)]) -> Vec<CurvePoint> {
        points
            .iter()
            .map(|&(input, output)| CurvePoint::new(input, output))
            .collect()
    }

    #[test]
    fn identity_default_reproduces_input_exactly() {
        let mapping = HwBrightnessMapping::default();
        assert!(mapping.is_identity());
        for input in 0..=100u8 {
            assert_eq!(mapping.map_percent(input), input, "map({input})");
            assert_eq!(mapping.inverse_percent(input), input, "inverse({input})");
        }
    }

    #[test]
    fn range_endpoints_and_midpoint_are_linear() {
        let mapping = HwBrightnessMapping::new(20, 80, Vec::new());
        assert_eq!(mapping.map_percent(0), 20);
        assert_eq!(mapping.map_percent(50), 50);
        assert_eq!(mapping.map_percent(100), 80);
        assert_eq!(mapping.inverse_percent(20), 0);
        assert_eq!(mapping.inverse_percent(50), 50);
        assert_eq!(mapping.inverse_percent(80), 100);
        // Outputs outside the range clamp to endpoint inputs.
        assert_eq!(mapping.inverse_percent(10), 0);
        assert_eq!(mapping.inverse_percent(95), 100);
    }

    #[test]
    fn curve_interpolates_between_points() {
        let mapping = HwBrightnessMapping::new(0, 100, curve(&[(0, 0), (50, 80), (100, 100)]));
        assert_eq!(mapping.map_percent(0), 0);
        assert_eq!(mapping.map_percent(25), 40);
        assert_eq!(mapping.map_percent(50), 80);
        assert_eq!(mapping.map_percent(75), 90);
        assert_eq!(mapping.map_percent(100), 100);
        assert_eq!(mapping.inverse_percent(40), 25);
        assert_eq!(mapping.inverse_percent(90), 75);
    }

    #[test]
    fn curve_clamps_outside_endpoint_inputs() {
        let mapping = HwBrightnessMapping::new(0, 100, curve(&[(20, 30), (80, 90)]));
        assert_eq!(mapping.map_percent(0), 30);
        assert_eq!(mapping.map_percent(20), 30);
        assert_eq!(mapping.map_percent(50), 60);
        assert_eq!(mapping.map_percent(80), 90);
        assert_eq!(mapping.map_percent(100), 90);
    }

    #[test]
    fn curve_wins_over_range_when_configured() {
        let mapping = HwBrightnessMapping::new(20, 80, curve(&[(0, 0), (50, 80), (100, 100)]));
        assert!(mapping.has_curve());
        // Range would map 50 -> 50; the curve maps 50 -> 80 and wins.
        assert_eq!(mapping.map_percent(50), 80);
    }

    #[test]
    fn invalid_curve_falls_back_to_range() {
        // Non-monotonic curve: validation rejects it, mapping ignores it.
        let mapping = HwBrightnessMapping::new(20, 80, curve(&[(50, 90), (40, 10)]));
        assert!(!mapping.has_curve());
        assert_eq!(mapping.map_percent(50), 50);
    }

    #[test]
    fn curve_validation_rejects_non_monotonic_and_bad_shapes() {
        assert!(validate_curve_points(&[]).is_ok());
        assert!(validate_curve_points(&curve(&[(0, 0), (100, 100)])).is_ok());
        // Single point.
        assert!(validate_curve_points(&curve(&[(50, 50)])).is_err());
        // Six points.
        assert!(
            validate_curve_points(&curve(&[
                (0, 0),
                (20, 20),
                (40, 40),
                (60, 60),
                (80, 80),
                (100, 100)
            ]))
            .is_err()
        );
        // Non-increasing input.
        assert!(validate_curve_points(&curve(&[(0, 0), (50, 40), (50, 90)])).is_err());
        // Decreasing output.
        assert!(validate_curve_points(&curve(&[(0, 0), (50, 90), (100, 40)])).is_err());
        // Equal output is not strictly monotonic.
        assert!(validate_curve_points(&curve(&[(0, 0), (50, 50), (100, 50)])).is_err());
        // Out of percent range.
        assert!(validate_curve_points(&curve(&[(0, 0), (100, 101)])).is_err());
    }

    #[test]
    fn range_validation_rejects_inverted_or_overflowing_pairs() {
        assert!(
            HwBrightnessMapping::new(0, 100, Vec::new())
                .validate()
                .is_ok()
        );
        assert!(
            HwBrightnessMapping::new(40, 40, Vec::new())
                .validate()
                .is_ok()
        );
        assert!(
            HwBrightnessMapping::new(80, 20, Vec::new())
                .validate()
                .is_err()
        );
        assert!(
            HwBrightnessMapping::new(0, 101, Vec::new())
                .validate()
                .is_err()
        );
    }

    #[test]
    fn input_after_step_steps_in_input_space_for_range_mapping() {
        // Range 20..=80: backend 50 is input 50; one notch up moves the
        // input-space draft to 51 (which maps back to backend ~51), not 52.
        let mapping = HwBrightnessMapping::new(20, 80, Vec::new());
        assert_eq!(mapping.input_after_step(50, 1, 0), 51);
        assert_eq!(mapping.input_after_step(50, -3, 0), 47);
        // Clamps at the input endpoints.
        assert_eq!(mapping.input_after_step(80, 5, 0), 100);
        assert_eq!(mapping.input_after_step(20, -5, 0), 0);
    }

    #[test]
    fn input_after_step_steps_in_input_space_for_curve_mapping() {
        // Curve input 50 -> output 80, so backend 80 is input 50.
        let mapping = HwBrightnessMapping::new(0, 100, curve(&[(0, 0), (50, 80), (100, 100)]));
        assert_eq!(mapping.input_after_step(80, 1, 0), 51);
        assert_eq!(mapping.input_after_step(80, -1, 0), 49);
    }

    #[test]
    fn input_after_step_applies_brightness_offset_before_stepping() {
        // Backend 60 under identity mapping with a +10 offset is input 50;
        // stepping down one notch lands on input 49.
        let mapping = HwBrightnessMapping::identity();
        assert_eq!(mapping.input_after_step(60, -1, 10), 49);
        assert_eq!(mapping.input_after_step(60, 1, -10), 71);
        // Offset base itself clamps to 0..=100 before the step is applied.
        assert_eq!(mapping.input_after_step(5, 1, 10), 1);
    }

    #[test]
    fn tray_wheel_delta_is_one_percent_per_notch_and_invertible() {
        assert_eq!(tray_wheel_percent_delta(1, false), 1);
        assert_eq!(tray_wheel_percent_delta(-1, false), -1);
        assert_eq!(tray_wheel_percent_delta(3, false), 3);
        assert_eq!(tray_wheel_percent_delta(1, true), -1);
        assert_eq!(tray_wheel_percent_delta(-2, true), 2);
        assert_eq!(tray_wheel_percent_delta(0, true), 0);
        // Absurd notch counts saturate inside the percent range.
        assert_eq!(tray_wheel_percent_delta(i32::MAX, false), 100);
        assert_eq!(tray_wheel_percent_delta(i32::MIN, true), 100);
    }

    #[test]
    fn sanitize_clamps_sorts_and_enforces_monotonicity() {
        let sanitized = sanitize_curve_points(&curve(&[(0, 0), (50, 200), (40, 10), (100, 100)]));
        assert_eq!(sanitized, curve(&[(0, 0), (40, 10), (50, 100)]));
        // A lone surviving point is no curve at all.
        assert!(sanitize_curve_points(&curve(&[(50, 50)])).is_empty());
    }
}
