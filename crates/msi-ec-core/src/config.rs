//! Daemon / Auto-Mode configuration.
//!
//! [`DaemonConfig`] is plain data, TOML-(de)serializable, with every field
//! optional on disk (missing keys fall back to [`Default`], which is tuned for
//! the MSI Prestige 14Evo A11M / MS-14C4). Unknown keys are rejected so typos
//! fail loudly. Call [`DaemonConfig::validate`] against the active
//! [`BoardProfile`] before handing a config to the policy engine.

use std::path::Path;

use msi_ec_protocol::NoiseBudget;
use serde::{Deserialize, Serialize};

use crate::board::BoardProfile;
use crate::curve::FanCurve;
use crate::error::{EcError, Result};

/// Tuning for the Auto-Mode policy engine ([`crate::auto_mode::AutoModeEngine`]).
///
/// Scalar fields are declared before the curve tables so the struct
/// serializes to valid TOML (top-level keys must precede tables).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DaemonConfig {
    // --- Policy defaults -------------------------------------------------
    /// Noise budget used when no override or context hint is active.
    pub default_noise_budget: NoiseBudget,
    /// Opt-in: allow sustained `HighPerformance` while the user is `Away`,
    /// on AC, with the lid open.
    pub away_boost_enabled: bool,
    /// Minimum hysteresis (°C) at the lowest fan threshold of every blended
    /// curve. Both anchors must satisfy it.
    pub min_low_hysteresis_c: u8,

    // --- Slew / dwell (anti-oscillation) ---------------------------------
    /// Max increase of `blend_t` per minute.
    pub slew_up_per_min: f32,
    /// Max decrease of `blend_t` per minute.
    pub slew_down_per_min: f32,
    /// Minimum seconds between non-emergency fan-curve writes.
    pub min_curve_dwell_secs: f64,
    /// Minimum seconds between non-forced Shift-mode changes.
    pub min_shift_dwell_secs: f64,
    /// A curve write needs at least this speed change on some band.
    pub curve_speed_deadband: u8,
    /// ... or at least this many °C change on some threshold / delta.
    pub curve_temp_deadband: u8,
    /// At/above this CPU temperature slew and dwell are bypassed.
    pub emergency_temp_c: u8,
    /// At/above this CPU temperature Cooler Boost is forced on regardless of
    /// budget or override.
    pub critical_temp_c: u8,

    // --- Battery & charging ----------------------------------------------
    /// On battery at/below this charge: Shift capped at `MaxBattery`.
    pub low_battery_pct: u8,
    /// On battery at/below this charge: Shift capped at `Silent`.
    pub mid_battery_pct: u8,
    /// Charge rate (mW) treated as fast charging (extra heat source).
    pub fast_charge_mw_threshold: i32,
    /// `blend_t` bias added while fast charging.
    pub fast_charge_cool_bias: f32,
    /// Charge limit a top-up reverts to when neither the request nor the
    /// EC supplies one (the EC already at 100%). `None` → 60%. The daemon
    /// never writes this on its own; the EC's limit persists across reboots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_charge_limit_pct: Option<u8>,
    /// A top-up ends (and the limit reverts) once the battery reaches this.
    #[serde(default = "default_top_up_complete_pct")]
    pub top_up_complete_pct: u8,

    // --- Thermal headroom & burst gating ---------------------------------
    /// High-load duration after which `HighPerformance` steps down.
    pub sustained_burst_secs: f64,
    /// CPU utilisation considered "high load".
    pub high_load_cpu_pct: f32,
    /// CPU utilisation considered "low load" (also `UntilIdle` threshold).
    pub low_load_cpu_pct: f32,
    /// `HighPerformance` is blocked at/above this temperature ...
    pub high_perf_temp_ceil_c: u8,
    /// ... until the CPU cools to this temperature.
    pub high_perf_temp_rearm_c: u8,
    /// Idle samples hotter than this are rejected (heat-soak); also the
    /// default thermal-pressure floor.
    pub idle_baseline_max_c: f32,
    /// Seconds of uninterrupted clean idle required before sampling `T_idle`.
    pub idle_clean_window_secs: f64,
    /// Soft fan RPM ceiling for the `Quiet` budget.
    pub quiet_max_rpm: u16,
    /// Soft fan RPM ceiling for the `Balanced` budget.
    pub balanced_max_rpm: u16,
    /// Seconds CPU load must stay below `low_load_cpu_pct` before an
    /// `UntilIdle` override expires.
    pub until_idle_settle_secs: f64,

    // --- Curves (tables last) ---------------------------------------------
    /// Quietest curve (`blend_t = 0.0`). Wide low-end hysteresis.
    pub quiet_anchor: FanCurve,
    /// Most aggressive curve (`blend_t = 1.0`).
    pub max_anchor: FanCurve,
    /// Mid-range curve for startup recovery, clean shutdown and Bag Guard.
    pub safe_fallback_curve: FanCurve,
}

fn default_top_up_complete_pct() -> u8 {
    99
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            default_noise_budget: NoiseBudget::Balanced,
            away_boost_enabled: false,
            min_low_hysteresis_c: 6,

            slew_up_per_min: 0.30,
            slew_down_per_min: 0.10,
            min_curve_dwell_secs: 25.0,
            min_shift_dwell_secs: 90.0,
            curve_speed_deadband: 3,
            curve_temp_deadband: 2,
            emergency_temp_c: 92,
            critical_temp_c: 95,

            low_battery_pct: 20,
            mid_battery_pct: 50,
            fast_charge_mw_threshold: 15_000,
            fast_charge_cool_bias: 0.15,
            default_charge_limit_pct: None,
            top_up_complete_pct: default_top_up_complete_pct(),

            sustained_burst_secs: 45.0,
            high_load_cpu_pct: 60.0,
            low_load_cpu_pct: 25.0,
            high_perf_temp_ceil_c: 84,
            high_perf_temp_rearm_c: 74,
            idle_baseline_max_c: 54.0,
            idle_clean_window_secs: 600.0,
            quiet_max_rpm: 2800,
            balanced_max_rpm: 4200,
            until_idle_settle_secs: 15.0,

            quiet_anchor: FanCurve {
                up_thresholds: [52, 60, 68, 75, 82, 90],
                down_deltas: [10, 6, 5, 4, 4, 3],
                speeds: [0, 22, 30, 38, 46, 55, 68],
            },
            max_anchor: FanCurve {
                up_thresholds: [42, 50, 58, 66, 74, 84],
                down_deltas: [6, 4, 4, 3, 3, 3],
                speeds: [0, 40, 55, 70, 88, 110, 144],
            },
            safe_fallback_curve: FanCurve {
                up_thresholds: [48, 56, 64, 72, 80, 88],
                down_deltas: [8, 5, 4, 4, 3, 3],
                speeds: [0, 30, 45, 60, 80, 100, 130],
            },
        }
    }
}

/// Linear interpolation between two fan curves at `t` (clamped to `0..=1`,
/// non-finite → 0), rounded to whole units, then repaired so the result is
/// always structurally valid:
///
/// * `up_thresholds` strictly increasing,
/// * each `down_delta` in `1..=up_threshold`,
/// * `down_deltas[0] >= min_low_hysteresis_c` (capped at `up_thresholds[0]`),
/// * `speeds` non-decreasing.
///
/// For valid anchors the endpoints are exact: `t = 0` returns `a`, `t = 1`
/// returns `b`.
pub fn blend_curves(a: &FanCurve, b: &FanCurve, t: f32, min_low_hysteresis_c: u8) -> FanCurve {
    let t = if t.is_finite() { t.clamp(0.0, 1.0) } else { 0.0 };
    let lerp = |x: u8, y: u8| -> u8 {
        let (x, y) = (f32::from(x), f32::from(y));
        (x + (y - x) * t).round().clamp(0.0, 255.0) as u8
    };
    let mut c = FanCurve {
        up_thresholds: std::array::from_fn(|i| lerp(a.up_thresholds[i], b.up_thresholds[i])),
        down_deltas: std::array::from_fn(|i| lerp(a.down_deltas[i], b.down_deltas[i])),
        speeds: std::array::from_fn(|i| lerp(a.speeds[i], b.speeds[i])),
    };
    for i in 1..c.up_thresholds.len() {
        let prev = c.up_thresholds[i - 1];
        if c.up_thresholds[i] <= prev {
            c.up_thresholds[i] = prev.saturating_add(1);
        }
    }
    c.down_deltas[0] = c.down_deltas[0].max(min_low_hysteresis_c);
    for (d, &up) in c.down_deltas.iter_mut().zip(&c.up_thresholds) {
        *d = (*d).min(up).max(1);
    }
    for i in 1..c.speeds.len() {
        c.speeds[i] = c.speeds[i].max(c.speeds[i - 1]);
    }
    c
}

impl DaemonConfig {
    /// Parses a config from TOML. Missing keys take their default value.
    /// Does **not** validate; call [`Self::validate`].
    pub fn from_toml_str(s: &str) -> Result<Self> {
        toml::from_str(s).map_err(|e| EcError::InvalidConfig(e.to_string()))
    }

    /// Reads and parses a config file. Does **not** validate.
    pub fn from_path(path: impl AsRef<Path>) -> Result<Self> {
        Self::from_toml_str(&std::fs::read_to_string(path)?)
    }

    /// Serializes to pretty TOML.
    pub fn to_toml_string(&self) -> Result<String> {
        toml::to_string_pretty(self).map_err(|e| EcError::InvalidConfig(e.to_string()))
    }

    /// The curve at blend factor `t` between `quiet_anchor` (0.0) and
    /// `max_anchor` (1.0). See [`blend_curves`].
    pub fn blended_curve(&self, t: f32) -> FanCurve {
        blend_curves(&self.quiet_anchor, &self.max_anchor, t, self.min_low_hysteresis_c)
    }

    /// Checks every invariant the policy engine relies on.
    pub fn validate(&self, board: &BoardProfile) -> Result<()> {
        fn bad<T>(m: impl Into<String>) -> Result<T> {
            Err(EcError::InvalidConfig(m.into()))
        }

        // Curves.
        for (name, c) in [
            ("quiet_anchor", &self.quiet_anchor),
            ("max_anchor", &self.max_anchor),
            ("safe_fallback_curve", &self.safe_fallback_curve),
        ] {
            c.validate_for_board(board)
                .map_err(|e| EcError::InvalidConfig(format!("{name}: {e}")))?;
            if c.speeds.windows(2).any(|w| w[1] < w[0]) {
                return bad(format!("{name}: speeds must be non-decreasing"));
            }
        }
        if self.min_low_hysteresis_c == 0 {
            return bad("min_low_hysteresis_c must be >= 1");
        }
        for (name, c) in [("quiet_anchor", &self.quiet_anchor), ("max_anchor", &self.max_anchor)] {
            if c.down_deltas[0] < self.min_low_hysteresis_c {
                return bad(format!(
                    "{name}: down_deltas[0]={} below min_low_hysteresis_c={}",
                    c.down_deltas[0], self.min_low_hysteresis_c
                ));
            }
        }
        let (q, m) = (&self.quiet_anchor, &self.max_anchor);
        if let Some(i) = (0..6).find(|&i| m.up_thresholds[i] > q.up_thresholds[i]) {
            return bad(format!(
                "max_anchor.up_thresholds[{i}]={} must be <= quiet_anchor's {}",
                m.up_thresholds[i], q.up_thresholds[i]
            ));
        }
        if let Some(i) = (0..7).find(|&i| m.speeds[i] < q.speeds[i]) {
            return bad(format!(
                "max_anchor.speeds[{i}]={} must be >= quiet_anchor's {}",
                m.speeds[i], q.speeds[i]
            ));
        }
        // Belt and braces: every blend the engine can produce is board-safe.
        for k in 0..=20 {
            let t = k as f32 / 20.0;
            self.blended_curve(t)
                .validate_for_board(board)
                .map_err(|e| EcError::InvalidConfig(format!("blended curve at t={t}: {e}")))?;
        }

        // Rates and durations.
        for (name, v) in [
            ("slew_up_per_min", self.slew_up_per_min),
            ("slew_down_per_min", self.slew_down_per_min),
        ] {
            if !(v.is_finite() && v > 0.0) {
                return bad(format!("{name} must be finite and > 0"));
            }
        }
        for (name, v, allow_zero) in [
            ("min_curve_dwell_secs", self.min_curve_dwell_secs, true),
            ("min_shift_dwell_secs", self.min_shift_dwell_secs, true),
            ("sustained_burst_secs", self.sustained_burst_secs, false),
            ("idle_clean_window_secs", self.idle_clean_window_secs, false),
            ("until_idle_settle_secs", self.until_idle_settle_secs, true),
        ] {
            if !v.is_finite() || v < 0.0 || (!allow_zero && v == 0.0) {
                return bad(format!("{name} must be finite and {}", if allow_zero { ">= 0" } else { "> 0" }));
            }
        }

        // Temperatures.
        if !(self.high_perf_temp_rearm_c < self.high_perf_temp_ceil_c
            && self.high_perf_temp_ceil_c < self.emergency_temp_c
            && self.emergency_temp_c <= self.critical_temp_c)
        {
            return bad(format!(
                "require high_perf_temp_rearm_c ({}) < high_perf_temp_ceil_c ({}) < emergency_temp_c ({}) <= critical_temp_c ({})",
                self.high_perf_temp_rearm_c, self.high_perf_temp_ceil_c, self.emergency_temp_c, self.critical_temp_c
            ));
        }
        if !(self.idle_baseline_max_c.is_finite()
            && self.idle_baseline_max_c >= 20.0
            && self.idle_baseline_max_c < f32::from(self.high_perf_temp_ceil_c))
        {
            return bad("idle_baseline_max_c must be in 20.0..high_perf_temp_ceil_c");
        }

        // Load.
        let pct_ok = |v: f32| v.is_finite() && (0.0..=100.0).contains(&v);
        if !(pct_ok(self.low_load_cpu_pct)
            && pct_ok(self.high_load_cpu_pct)
            && self.low_load_cpu_pct < self.high_load_cpu_pct)
        {
            return bad("require 0 <= low_load_cpu_pct < high_load_cpu_pct <= 100");
        }

        // Battery & charging.
        if !(self.low_battery_pct < self.mid_battery_pct && self.mid_battery_pct <= 100) {
            return bad("require low_battery_pct < mid_battery_pct <= 100");
        }
        if self.fast_charge_mw_threshold <= 0 {
            return bad("fast_charge_mw_threshold must be > 0");
        }
        if !(self.fast_charge_cool_bias.is_finite() && (0.0..=1.0).contains(&self.fast_charge_cool_bias)) {
            return bad("fast_charge_cool_bias must be in 0.0..=1.0");
        }
        if let Some(p) = self.default_charge_limit_pct {
            match &board.charge_limit {
                Some(c) if !c.contains(p) => {
                    return bad(format!(
                        "default_charge_limit_pct {p} outside the board's {}..={}",
                        c.min_pct, c.max_pct
                    ));
                }
                _ if !(1..=100).contains(&p) => {
                    return bad("default_charge_limit_pct must be in 1..=100");
                }
                _ => {}
            }
        }
        if !(1..=100).contains(&self.top_up_complete_pct) {
            return bad("top_up_complete_pct must be in 1..=100");
        }

        // RPM ceilings.
        if self.quiet_max_rpm == 0 || self.quiet_max_rpm > self.balanced_max_rpm {
            return bad("require 0 < quiet_max_rpm <= balanced_max_rpm");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn board() -> BoardProfile {
        BoardProfile::ms_14c4()
    }

    #[test]
    fn default_is_valid_for_ms_14c4() {
        let c = DaemonConfig::default();
        c.validate(&board()).unwrap();
        assert_eq!(c.default_noise_budget, NoiseBudget::Balanced);
        assert!(!c.away_boost_enabled);
        // Quiet anchor keeps a wide (>= 8 °C) hysteresis at its lowest active threshold.
        assert!(c.quiet_anchor.down_deltas[0] >= 8);
        assert_eq!(c.quiet_anchor.speeds[0], 0);
    }

    #[test]
    fn interpolation_endpoints_and_midpoint() {
        let c = DaemonConfig::default();
        assert_eq!(c.blended_curve(0.0), c.quiet_anchor);
        assert_eq!(c.blended_curve(1.0), c.max_anchor);
        // Out-of-range / NaN inputs clamp.
        assert_eq!(c.blended_curve(-3.0), c.quiet_anchor);
        assert_eq!(c.blended_curve(7.0), c.max_anchor);
        assert_eq!(c.blended_curve(f32::NAN), c.quiet_anchor);

        let mid = c.blended_curve(0.5);
        assert_eq!(mid.up_thresholds, [47, 55, 63, 71, 78, 87]);
        assert_eq!(mid.down_deltas, [8, 5, 5, 4, 4, 3]);
        assert_eq!(mid.speeds, [0, 31, 43, 54, 67, 83, 106]);
        mid.validate_for_board(&board()).unwrap();
    }

    #[test]
    fn interpolation_is_monotone_and_preserves_low_end_hysteresis() {
        let c = DaemonConfig::default();
        let mut prev: Option<FanCurve> = None;
        for k in 0..=100 {
            let cur = c.blended_curve(k as f32 / 100.0);
            cur.validate_for_board(&board()).unwrap();
            assert!(cur.down_deltas[0] >= c.min_low_hysteresis_c);
            // Hysteresis at the lowest threshold never drops below the
            // narrower of the two anchors.
            assert!(cur.down_deltas[0] >= c.max_anchor.down_deltas[0]);
            if let Some(p) = prev {
                // Moving towards max never raises a threshold or lowers a speed.
                assert!(cur.up_thresholds.iter().zip(&p.up_thresholds).all(|(a, b)| a <= b));
                assert!(cur.speeds.iter().zip(&p.speeds).all(|(a, b)| a >= b));
            }
            prev = Some(cur);
        }
    }

    #[test]
    fn blend_repairs_degenerate_inputs() {
        let a = FanCurve {
            up_thresholds: [50, 51, 52, 53, 54, 55],
            down_deltas: [1, 1, 1, 1, 1, 1],
            speeds: [0, 10, 20, 30, 40, 50, 60],
        };
        let b = FanCurve {
            up_thresholds: [2, 3, 4, 5, 6, 7],
            down_deltas: [9, 9, 9, 9, 9, 9],
            speeds: [60, 50, 40, 30, 20, 10, 0],
        };
        for k in 0..=10 {
            let c = blend_curves(&a, &b, k as f32 / 10.0, 4);
            c.validate(0, 150).unwrap();
            assert!(c.down_deltas[0] >= 2);
            assert!(c.speeds.windows(2).all(|w| w[0] <= w[1]));
        }
    }

    #[test]
    fn toml_roundtrip_and_partial_files() {
        let c = DaemonConfig::default();
        let text = c.to_toml_string().unwrap();
        assert_eq!(DaemonConfig::from_toml_str(&text).unwrap(), c);

        let partial = DaemonConfig::from_toml_str(
            "default_noise_budget = \"quiet\"\naway_boost_enabled = true\n",
        )
        .unwrap();
        assert_eq!(partial.default_noise_budget, NoiseBudget::Quiet);
        assert!(partial.away_boost_enabled);
        assert_eq!(partial.quiet_anchor, c.quiet_anchor);
        partial.validate(&board()).unwrap();

        assert!(matches!(
            DaemonConfig::from_toml_str("slew_up_per_mn = 1.0"),
            Err(EcError::InvalidConfig(_))
        ));
        assert!(DaemonConfig::from_toml_str("default_noise_budget = \"loud\"").is_err());
    }

    #[test]
    fn validate_rejects_broken_invariants() {
        let b = board();
        let check = |f: &dyn Fn(&mut DaemonConfig)| {
            let mut c = DaemonConfig::default();
            f(&mut c);
            assert!(matches!(c.validate(&b), Err(EcError::InvalidConfig(_))), "{c:?}");
        };
        check(&|c| c.max_anchor.speeds[6] = 151);
        check(&|c| c.quiet_anchor.up_thresholds[2] = 59);
        check(&|c| c.quiet_anchor.speeds[3] = 10);
        check(&|c| c.max_anchor.up_thresholds[0] = 53);
        check(&|c| c.max_anchor.speeds[2] = 20);
        check(&|c| c.quiet_anchor.down_deltas[0] = 2);
        check(&|c| c.min_low_hysteresis_c = 0);
        check(&|c| c.slew_up_per_min = 0.0);
        check(&|c| c.slew_down_per_min = f32::NAN);
        check(&|c| c.min_curve_dwell_secs = -1.0);
        check(&|c| c.sustained_burst_secs = 0.0);
        check(&|c| c.high_perf_temp_rearm_c = 84);
        check(&|c| c.emergency_temp_c = 80);
        check(&|c| c.critical_temp_c = 90);
        check(&|c| c.idle_baseline_max_c = 90.0);
        check(&|c| c.low_load_cpu_pct = 70.0);
        check(&|c| c.high_load_cpu_pct = 101.0);
        check(&|c| c.low_battery_pct = 60);
        check(&|c| c.mid_battery_pct = 101);
        check(&|c| c.fast_charge_mw_threshold = 0);
        check(&|c| c.fast_charge_cool_bias = 1.5);
        check(&|c| c.quiet_max_rpm = 5000);
        check(&|c| c.default_charge_limit_pct = Some(40));
        check(&|c| c.default_charge_limit_pct = Some(101));
        check(&|c| c.top_up_complete_pct = 0);
        check(&|c| c.top_up_complete_pct = 101);
    }

    #[test]
    fn charge_settings_default_and_parse() {
        let c = DaemonConfig::default();
        assert_eq!(c.default_charge_limit_pct, None);
        assert_eq!(c.top_up_complete_pct, 99);
        // None is omitted from the serialized file and round-trips.
        let text = c.to_toml_string().unwrap();
        assert!(!text.contains("default_charge_limit_pct"), "{text}");
        assert!(text.contains("top_up_complete_pct = 99"), "{text}");

        let p = DaemonConfig::from_toml_str("default_charge_limit_pct = 80\ntop_up_complete_pct = 95\n").unwrap();
        assert_eq!(p.default_charge_limit_pct, Some(80));
        assert_eq!(p.top_up_complete_pct, 95);
        p.validate(&board()).unwrap();
        assert_eq!(DaemonConfig::from_toml_str(&p.to_toml_string().unwrap()).unwrap(), p);
    }

    #[test]
    fn pre_phase6_config_file_still_parses() {
        // A config written by an older daemon (no charge keys at all).
        let mut old = DaemonConfig::default().to_toml_string().unwrap();
        old = old.lines().filter(|l| !l.starts_with("top_up_complete_pct")).collect::<Vec<_>>().join("\n");
        assert!(!old.contains("top_up"));
        let c = DaemonConfig::from_toml_str(&old).unwrap();
        assert_eq!(c, DaemonConfig::default());
        c.validate(&board()).unwrap();
    }
}
