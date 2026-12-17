//! Pure acoustic-calibration math behind `msi-ec tune`.
//!
//! The CLI measures the idle thermal floor and (optionally) a short
//! PWM → RPM sweep through the daemon's `preview_curve` request; everything
//! here is deterministic and hardware-free:
//!
//! * [`build_sweep_curve`] – the safe, flat test curve held at one duty.
//! * [`compute_calibration`] – turns the measurements into recommended
//!   `quiet_max_rpm` / `balanced_max_rpm` and low-end anchor thresholds.
//! * [`CalibrationResult::to_toml_snippet`] – ready-to-paste `config.toml` keys.

use serde::{Deserialize, Serialize};

use crate::config::DaemonConfig;
use crate::curve::FanCurve;

/// Sweep curve thermal backstop: at/above this the fan jumps to
/// [`SWEEP_BACKSTOP_SPEEDS`]`[0]` whatever duty is being measured.
pub const SWEEP_BACKSTOP_TEMP_C: u8 = 85;
/// Speeds for the two backstop bands (`85 °C`, `90 °C`).
pub const SWEEP_BACKSTOP_SPEEDS: [u8; 2] = [100, 130];
/// Hottest the first (low-end) threshold is ever placed.
pub const MAX_LOW_THRESHOLD_C: u8 = 64;
/// Coolest the first (low-end) threshold is ever placed.
pub const MIN_LOW_THRESHOLD_C: u8 = 50;
/// Margin (°C) between the idle floor and the first threshold.
pub const IDLE_MARGIN_C: u8 = 6;
/// Minimum hysteresis (°C) at the first threshold of both anchors.
pub const LOW_END_HYSTERESIS_C: u8 = 8;
/// Duty (%) whose measured RPM becomes `quiet_max_rpm`.
pub const QUIET_DUTY_PCT: f32 = 38.0;
/// Duty (%) whose measured RPM becomes `balanced_max_rpm`.
pub const BALANCED_DUTY_PCT: f32 = 60.0;

/// One measured point of the fan's PWM → RPM curve.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpmSample {
    pub duty_pct: u8,
    pub rpm: u16,
    pub temp_c: u8,
}

/// Recommended tuning derived from an idle baseline and a duty sweep.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CalibrationResult {
    pub idle_temp_c: u8,
    pub idle_rpm: u16,
    /// Sweep samples sorted by duty (empty when no sweep ran).
    pub samples: Vec<RpmSample>,
    pub recommended_quiet_max_rpm: u16,
    pub recommended_balanced_max_rpm: u16,
    pub recommended_quiet_anchor: FanCurve,
    pub recommended_max_anchor: FanCurve,
}

/// A flat test curve holding `duty_pct` (capped at 100) from 0 °C up to
/// 84 °C, with a hard thermal backstop: 85 °C → 100, 90 °C → 130. Whatever
/// duty is under test, the laptop can never overheat during calibration.
pub fn build_sweep_curve(duty_pct: u8) -> FanCurve {
    let d = duty_pct.min(SWEEP_BACKSTOP_SPEEDS[0]);
    FanCurve {
        up_thresholds: [40, 50, 60, 70, SWEEP_BACKSTOP_TEMP_C, 90],
        down_deltas: [4, 4, 4, 4, 4, 3],
        speeds: [
            d,
            d,
            d,
            d,
            d,
            SWEEP_BACKSTOP_SPEEDS[0],
            SWEEP_BACKSTOP_SPEEDS[1],
        ],
    }
}

/// First-threshold temperature that keeps the fan from pulsing at idle:
/// `idle + 6 °C`, clamped to `50..=64 °C`.
pub fn low_end_threshold(idle_temp_c: u8) -> u8 {
    idle_temp_c
        .saturating_add(IDLE_MARGIN_C)
        .clamp(MIN_LOW_THRESHOLD_C, MAX_LOW_THRESHOLD_C)
}

/// Linearly interpolated RPM at `duty` over `samples` (sorted by duty),
/// clamped to the measured end points. `None` without a usable (non-zero
/// RPM) sample.
fn interpolate_rpm(samples: &[RpmSample], duty: f32) -> Option<f32> {
    let pts: Vec<(f32, f32)> = samples
        .iter()
        .filter(|s| s.rpm > 0)
        .map(|s| (f32::from(s.duty_pct), f32::from(s.rpm)))
        .collect();
    let (first, last) = (*pts.first()?, *pts.last()?);
    if duty <= first.0 {
        return Some(first.1);
    }
    if duty >= last.0 {
        return Some(last.1);
    }
    pts.windows(2).find(|w| duty <= w[1].0).map(|w| {
        let ((x0, y0), (x1, y1)) = (w[0], w[1]);
        if x1 <= x0 {
            y1
        } else {
            y0 + (y1 - y0) * (duty - x0) / (x1 - x0)
        }
    })
}

/// Rounds to the nearest 50 RPM (at least 50).
fn round_rpm(rpm: f32) -> u16 {
    ((rpm / 50.0).round() * 50.0).clamp(50.0, 65_000.0) as u16
}

/// Moves the first threshold to `t0` and widens its hysteresis, then repairs
/// the curve so thresholds stay strictly increasing.
fn retune_low_end(c: &FanCurve, t0: u8) -> FanCurve {
    let mut c = *c;
    c.up_thresholds[0] = t0;
    for i in 1..c.up_thresholds.len() {
        let prev = c.up_thresholds[i - 1];
        if c.up_thresholds[i] <= prev {
            c.up_thresholds[i] = prev.saturating_add(1);
        }
    }
    c.down_deltas[0] = c.down_deltas[0].max(LOW_END_HYSTERESIS_C);
    for (d, &up) in c.down_deltas.iter_mut().zip(&c.up_thresholds) {
        *d = (*d).min(up).max(1);
    }
    c
}

/// Derives recommended tuning from the idle floor and sweep samples.
///
/// * Both anchors' first threshold moves to [`low_end_threshold`] with at
///   least [`LOW_END_HYSTERESIS_C`] of hysteresis; the rest of each curve
///   comes from `base_config`.
/// * `quiet_max_rpm` / `balanced_max_rpm` are the RPM interpolated at
///   [`QUIET_DUTY_PCT`] / [`BALANCED_DUTY_PCT`] duty. Without usable samples
///   (`--dry-run`, no sweep) the `base_config` values are kept.
pub fn compute_calibration(
    idle_temp_c: u8,
    idle_rpm: u16,
    samples: &[RpmSample],
    base_config: &DaemonConfig,
) -> CalibrationResult {
    let mut samples = samples.to_vec();
    samples.sort_by_key(|s| s.duty_pct);

    let (quiet, balanced) = match (
        interpolate_rpm(&samples, QUIET_DUTY_PCT),
        interpolate_rpm(&samples, BALANCED_DUTY_PCT),
    ) {
        (Some(q), Some(b)) => {
            let q = round_rpm(q);
            (q, round_rpm(b).max(q))
        }
        _ => (base_config.quiet_max_rpm, base_config.balanced_max_rpm),
    };

    let t0 = low_end_threshold(idle_temp_c);
    CalibrationResult {
        idle_temp_c,
        idle_rpm,
        samples,
        recommended_quiet_max_rpm: quiet,
        recommended_balanced_max_rpm: balanced,
        recommended_quiet_anchor: retune_low_end(&base_config.quiet_anchor, t0),
        recommended_max_anchor: retune_low_end(&base_config.max_anchor, t0),
    }
}

impl CalibrationResult {
    /// `base` with the recommended keys applied.
    pub fn apply_to(&self, base: &DaemonConfig) -> DaemonConfig {
        DaemonConfig {
            quiet_max_rpm: self.recommended_quiet_max_rpm,
            balanced_max_rpm: self.recommended_balanced_max_rpm,
            quiet_anchor: self.recommended_quiet_anchor,
            max_anchor: self.recommended_max_anchor,
            ..base.clone()
        }
    }

    /// Ready-to-paste `config.toml` keys, valid for
    /// [`DaemonConfig::from_toml_str`]. Replaces any existing
    /// `quiet_max_rpm`, `balanced_max_rpm`, `[quiet_anchor]` and `[max_anchor]`.
    pub fn to_toml_snippet(&self) -> String {
        fn arr(v: &[u8]) -> String {
            let items: Vec<String> = v.iter().map(u8::to_string).collect();
            format!("[{}]", items.join(", "))
        }
        fn table(name: &str, c: &FanCurve) -> String {
            format!(
                "[{name}]\nup_thresholds = {}\ndown_deltas = {}\nspeeds = {}\n",
                arr(&c.up_thresholds),
                arr(&c.down_deltas),
                arr(&c.speeds)
            )
        }
        let source = if self.samples.is_empty() {
            "no sweep: RPM ceilings unchanged".to_owned()
        } else {
            format!("{}-point PWM -> RPM sweep", self.samples.len())
        };
        format!(
            "# Generated by `msi-ec tune` (idle {} °C / {} RPM; {source}).\n\
             # Replace these keys in config.toml, then run `msi-ec reload`.\n\
             quiet_max_rpm = {}\n\
             balanced_max_rpm = {}\n\n{}\n{}",
            self.idle_temp_c,
            self.idle_rpm,
            self.recommended_quiet_max_rpm,
            self.recommended_balanced_max_rpm,
            table("quiet_anchor", &self.recommended_quiet_anchor),
            table("max_anchor", &self.recommended_max_anchor),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::BoardProfile;

    fn sweep(points: &[(u8, u16)]) -> Vec<RpmSample> {
        points
            .iter()
            .map(|&(duty_pct, rpm)| RpmSample {
                duty_pct,
                rpm,
                temp_c: 50,
            })
            .collect()
    }

    #[test]
    fn sweep_curve_holds_duty_with_thermal_backstop() {
        let board = BoardProfile::ms_14c4();
        for duty in [0, 25, 40, 55, 70, 100, 150, 255] {
            let c = build_sweep_curve(duty);
            c.validate_for_board(&board).unwrap();
            let d = duty.min(100);
            // Flat at the test duty for every band below 85 °C ...
            assert_eq!(&c.speeds[..5], &[d; 5], "duty {duty}");
            assert!(c.up_thresholds[3] < 85);
            // ... and a hard backstop above it, whatever the duty.
            assert_eq!(c.up_thresholds[4], 85);
            assert_eq!(c.up_thresholds[5], 90);
            assert_eq!(&c.speeds[5..], &[100, 130]);
            assert!(c.speeds.windows(2).all(|w| w[0] <= w[1]));
        }
        assert_eq!(build_sweep_curve(40).down_deltas, [4, 4, 4, 4, 4, 3]);
    }

    #[test]
    fn quiet_ultrabook_fan() {
        // Small, slow fan: ~1800 RPM at 25 %, ~4400 at 70 %.
        let base = DaemonConfig::default();
        let s = sweep(&[(25, 1800), (40, 2600), (55, 3400), (70, 4400)]);
        let r = compute_calibration(45, 0, &s, &base);
        // 38 % → between 25 % and 40 %: 1800 + 800 * 13/15 ≈ 2493 → 2500.
        assert_eq!(r.recommended_quiet_max_rpm, 2500);
        // 60 % → 3400 + 1000 * 5/15 ≈ 3733 → 3750.
        assert_eq!(r.recommended_balanced_max_rpm, 3750);
        assert_eq!(r.recommended_quiet_anchor.up_thresholds[0], 51);
        let cfg = r.apply_to(&base);
        cfg.validate(&BoardProfile::ms_14c4()).unwrap();
    }

    #[test]
    fn loud_gaming_fan_and_unsorted_samples() {
        let base = DaemonConfig::default();
        let s = sweep(&[(70, 6100), (25, 2900), (55, 5200), (40, 4000)]);
        let r = compute_calibration(52, 2900, &s, &base);
        assert_eq!(
            r.samples.iter().map(|s| s.duty_pct).collect::<Vec<_>>(),
            [25, 40, 55, 70]
        );
        // 38 % → 2900 + 1100 * 13/15 ≈ 3853 → 3850; 60 % → 5200 + 900/3 = 5500.
        assert_eq!(r.recommended_quiet_max_rpm, 3850);
        assert_eq!(r.recommended_balanced_max_rpm, 5500);
        assert!(r.recommended_quiet_max_rpm > base.quiet_max_rpm);
        r.apply_to(&base)
            .validate(&BoardProfile::ms_14c4())
            .unwrap();
    }

    #[test]
    fn dry_run_keeps_base_rpm_ceilings() {
        let base = DaemonConfig::default();
        for s in [vec![], sweep(&[(25, 0), (40, 0)])] {
            let r = compute_calibration(48, 0, &s, &base);
            assert_eq!(r.recommended_quiet_max_rpm, base.quiet_max_rpm);
            assert_eq!(r.recommended_balanced_max_rpm, base.balanced_max_rpm);
        }
        // A single sample clamps both ceilings to it.
        let r = compute_calibration(48, 0, &sweep(&[(55, 3000)]), &base);
        assert_eq!(
            (r.recommended_quiet_max_rpm, r.recommended_balanced_max_rpm),
            (3000, 3000)
        );
    }

    #[test]
    fn low_end_threshold_and_hysteresis() {
        assert_eq!(low_end_threshold(20), 50);
        assert_eq!(low_end_threshold(44), 50);
        assert_eq!(low_end_threshold(48), 54);
        assert_eq!(low_end_threshold(58), 64);
        // A hot idle floor (or a garbage reading) clamps at 64 °C.
        assert_eq!(low_end_threshold(75), 64);
        assert_eq!(low_end_threshold(255), 64);

        let base = DaemonConfig::default();
        let board = BoardProfile::ms_14c4();
        for idle in [30, 48, 55, 60, 75, 255] {
            let r = compute_calibration(idle, 0, &[], &base);
            for c in [&r.recommended_quiet_anchor, &r.recommended_max_anchor] {
                assert_eq!(c.up_thresholds[0], low_end_threshold(idle));
                assert!(c.down_deltas[0] >= 8, "{c:?}");
                c.validate_for_board(&board).unwrap();
            }
            // Thresholds above the low end are pushed up, never down.
            assert!(
                r.recommended_quiet_anchor.up_thresholds[1]
                    > r.recommended_quiet_anchor.up_thresholds[0]
            );
            assert_eq!(r.recommended_quiet_anchor.speeds, base.quiet_anchor.speeds);
            r.apply_to(&base)
                .validate(&board)
                .unwrap_or_else(|e| panic!("idle {idle}: {e}"));
        }
        // Hot idle: 64 °C first threshold, the next ones repaired upward.
        let r = compute_calibration(70, 0, &[], &base);
        assert_eq!(
            r.recommended_quiet_anchor.up_thresholds,
            [64, 65, 66, 73, 82, 90]
        );
        assert_eq!(
            r.recommended_max_anchor.up_thresholds,
            [64, 65, 66, 71, 81, 90]
        );
    }

    #[test]
    fn toml_snippet_roundtrips_into_daemon_config() {
        let base = DaemonConfig::default();
        let s = sweep(&[(25, 1800), (40, 2600), (55, 3400), (70, 4400)]);
        for r in [
            compute_calibration(47, 1200, &s, &base),
            compute_calibration(60, 0, &[], &base),
        ] {
            let text = r.to_toml_snippet();
            assert!(
                text.contains("[quiet_anchor]") && text.contains("[max_anchor]"),
                "{text}"
            );
            let parsed =
                DaemonConfig::from_toml_str(&text).unwrap_or_else(|e| panic!("{e}\n{text}"));
            assert_eq!(parsed.quiet_max_rpm, r.recommended_quiet_max_rpm);
            assert_eq!(parsed.balanced_max_rpm, r.recommended_balanced_max_rpm);
            assert_eq!(parsed.quiet_anchor, r.recommended_quiet_anchor);
            assert_eq!(parsed.max_anchor, r.recommended_max_anchor);
            assert_eq!(parsed, r.apply_to(&base));
            parsed.validate(&BoardProfile::ms_14c4()).unwrap();
        }
    }
}
