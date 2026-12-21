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
    /// Schema version of this file. Missing → [`CURRENT_CONFIG_VERSION`].
    #[serde(default = "default_config_version")]
    pub config_version: u32,

    // --- Policy defaults -------------------------------------------------
    /// Noise budget used when no override or context hint is active.
    pub default_noise_budget: NoiseBudget,
    /// Opt-in: allow sustained `HighPerformance` while the user is `Away`,
    /// on AC, with the lid open.
    pub away_boost_enabled: bool,
    /// Opt-in: steer Windows `PERFEPP` / `PERFBOOSTMODE` via `PowrProf`
    /// according to the active noise budget and safety overrides.
    #[serde(default)]
    pub os_power_hints_enabled: bool,
    /// Opt-in (requires `os_power_hints_enabled`): switch the Windows 11
    /// Settings "Power mode" overlay to Balanced while sync is active so the
    /// overlay doesn't override EPP/Boost/Max CPU; the previous Power mode is
    /// restored when disabled or on daemon shutdown.
    #[serde(default)]
    pub os_power_auto_balanced_overlay: bool,
    /// `PERFEPP` (0 = max performance ..= 100 = max efficiency) for Quiet budget.
    pub os_epp_quiet: u8,
    /// `PERFEPP` (0..=100) for Balanced budget.
    pub os_epp_balanced: u8,
    /// `PERFEPP` (0..=100) for Uncapped budget.
    pub os_epp_uncapped: u8,
    /// `PERFBOOSTMODE` (0..=6) for Quiet budget: 0 = Disabled, 1 = Enabled, 2 = Aggressive
    /// (under Autonomous CPPC / `PERFAUTONOMOUS`=1, indices 1..=4 behave identically as Boost Enabled).
    pub os_boost_quiet: u8,
    /// `PERFBOOSTMODE` (0..=6) for Balanced budget: 0 = Disabled, 1 = Enabled, 2 = Aggressive
    /// (under Autonomous CPPC / `PERFAUTONOMOUS`=1, indices 1..=4 behave identically as Boost Enabled).
    pub os_boost_balanced: u8,
    /// `PERFBOOSTMODE` (0..=6) for Uncapped budget: 0 = Disabled, 1 = Enabled, 2 = Aggressive
    /// (under Autonomous CPPC / `PERFAUTONOMOUS`=1, indices 1..=4 behave identically as Boost Enabled).
    pub os_boost_uncapped: u8,
    /// Maximum processor state (`PROCTHROTTLEMAX` / `PROCTHROTTLEMAX1`, `5..=100` %)
    /// for Quiet budget. `100` = no cap.
    #[serde(default = "default_100")]
    pub os_max_cpu_pct_quiet: u8,
    /// Maximum processor state (`5..=100` %) for Balanced budget.
    #[serde(default = "default_100")]
    pub os_max_cpu_pct_balanced: u8,
    /// Maximum processor state (`5..=100` %) for Uncapped budget.
    #[serde(default = "default_100")]
    pub os_max_cpu_pct_uncapped: u8,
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
    /// At/above this CPU temperature, held for `emergency_sustain_secs`,
    /// slew and dwell are bypassed.
    pub emergency_temp_c: u8,
    /// Seconds the CPU must stay at/above `emergency_temp_c` before the
    /// emergency response engages (filters brief turbo spikes). Reaching
    /// `critical_temp_c` engages it immediately.
    #[serde(default = "default_emergency_sustain_secs")]
    pub emergency_sustain_secs: f64,
    /// At/above this CPU temperature Cooler Boost is forced on regardless of
    /// budget or override.
    pub critical_temp_c: u8,
    /// At/above this dGPU temperature, held for `emergency_sustain_secs`,
    /// the emergency response engages (dual-fan boards).
    #[serde(default = "default_gpu_emergency_temp_c")]
    pub gpu_emergency_temp_c: u8,
    /// At/above this dGPU temperature the emergency response and Cooler
    /// Boost engage immediately.
    #[serde(default = "default_gpu_critical_temp_c")]
    pub gpu_critical_temp_c: u8,
    /// Active throttle-recovery cooling: while the CPU reports hardware
    /// (PROCHOT / thermal) throttling, snap the fans to `max_anchor`, cap
    /// Shift and disable OS turbo; escalate to Cooler Boost if it persists.
    #[serde(default = "default_true")]
    pub throttle_recovery_enabled: bool,
    /// Seconds of continuous hardware throttling before Cooler Boost engages
    /// (doubled under the `Quiet` budget).
    #[serde(default = "default_throttle_boost_sustain_secs")]
    pub throttle_boost_sustain_secs: f64,
    /// Seconds recovery cooling is held after hardware throttling clears.
    #[serde(default = "default_throttle_cooldown_secs")]
    pub throttle_cooldown_secs: f64,
    /// Smooth predictive thermal shaping: progressively steps EPP, fan
    /// up-slew, Turbo Boost and Max CPU % ahead of a predicted temperature
    /// (EMA + slope + lid/charging offset) instead of waiting for hardware
    /// throttling. OS levers still require `os_power_hints_enabled`.
    #[serde(default = "default_true")]
    pub thermal_shaping_enabled: bool,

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
    /// Highest `blend_t` the `Quiet` budget may reach below a sustained
    /// emergency.
    #[serde(default = "default_quiet_max_blend_t")]
    pub quiet_max_blend_t: f32,
    /// `Quiet` budget: under high thermal pressure (`>= 0.75`) or a sustained
    /// emergency, cut Shift to `MaxBattery` (~10-15 W package limit) instead
    /// of stopping at `Silent`, before fans ramp or Cooler Boost engages.
    #[serde(default = "default_true")]
    pub quiet_allow_max_battery: bool,
    /// Minimum `blend_t` while docked in clamshell (lid closed, display on),
    /// applied after the `Quiet` ceiling. `0.0` disables the floor.
    #[serde(default = "default_clamshell_cool_bias")]
    pub clamshell_cool_bias: f32,
    /// Soft fan RPM ceiling for the `Balanced` budget.
    pub balanced_max_rpm: u16,
    /// Seconds CPU load must stay below `low_load_cpu_pct` before an
    /// `UntilIdle` override expires.
    pub until_idle_settle_secs: f64,

    // --- Keyboard backlight ----------------------------------------------
    /// Opt-in: drop the keyboard backlight to `kbd_battery_level` while on
    /// battery.
    #[serde(default)]
    pub kbd_auto_dim_on_battery: bool,
    /// Backlight level used on battery when `kbd_auto_dim_on_battery` is
    /// set (`0` = off). Must not exceed the board's `max_level`.
    #[serde(default)]
    pub kbd_battery_level: u8,
    /// Opt-in: turn the keyboard backlight off while the lid is closed.
    #[serde(default)]
    pub kbd_dim_on_lid_close: bool,

    // --- Curves (tables last) ---------------------------------------------
    /// Quietest curve (`blend_t = 0.0`). Wide low-end hysteresis.
    pub quiet_anchor: FanCurve,
    /// Most aggressive curve (`blend_t = 1.0`).
    pub max_anchor: FanCurve,
    /// Mid-range curve for startup recovery, clean shutdown and Bag Guard.
    pub safe_fallback_curve: FanCurve,
    /// GPU-fan quiet anchor (dual-fan boards with GPU curve registers).
    /// `None` → `quiet_anchor`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_quiet_anchor: Option<FanCurve>,
    /// GPU-fan max anchor. `None` → `max_anchor`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_max_anchor: Option<FanCurve>,
    /// GPU-fan safe fallback curve. `None` → `safe_fallback_curve`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_safe_fallback_curve: Option<FanCurve>,
    /// Recurring scheduled top-up. `None` → no schedule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_up_schedule: Option<TopUpSchedule>,
}

/// Day of the week, as used by [`TopUpSchedule::days`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Weekday {
    Mon,
    Tue,
    Wed,
    Thu,
    Fri,
    Sat,
    Sun,
}

impl Weekday {
    /// Maps Win32 `SYSTEMTIME::wDayOfWeek` (`0` = Sunday ..= `6` = Saturday).
    pub fn from_win32_day_of_week(w: u16) -> Option<Self> {
        Some(match w {
            0 => Weekday::Sun,
            1 => Weekday::Mon,
            2 => Weekday::Tue,
            3 => Weekday::Wed,
            4 => Weekday::Thu,
            5 => Weekday::Fri,
            6 => Weekday::Sat,
            _ => return None,
        })
    }

    /// The preceding day (`Mon.prev() == Sun`).
    pub fn prev(self) -> Self {
        match self {
            Weekday::Mon => Weekday::Sun,
            Weekday::Tue => Weekday::Mon,
            Weekday::Wed => Weekday::Tue,
            Weekday::Thu => Weekday::Wed,
            Weekday::Fri => Weekday::Thu,
            Weekday::Sat => Weekday::Fri,
            Weekday::Sun => Weekday::Sat,
        }
    }
}

/// A recurring top-up: at `hour:minute` (local time) on `days`, raise the
/// charge limit to `target_pct`, then revert to `revert_pct` (or the
/// current limit).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TopUpSchedule {
    pub enabled: bool,
    pub hour: u8,
    pub minute: u8,
    /// Empty means every day.
    pub days: Vec<Weekday>,
    pub target_pct: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revert_pct: Option<u8>,
}

impl Default for TopUpSchedule {
    fn default() -> Self {
        Self {
            enabled: false,
            hour: 6,
            minute: 0,
            days: vec![
                Weekday::Mon,
                Weekday::Tue,
                Weekday::Wed,
                Weekday::Thu,
                Weekday::Fri,
            ],
            target_pct: 100,
            revert_pct: None,
        }
    }
}

/// Newest `config.toml` schema version this build understands.
pub const CURRENT_CONFIG_VERSION: u32 = 1;

fn default_config_version() -> u32 {
    CURRENT_CONFIG_VERSION
}

fn default_top_up_complete_pct() -> u8 {
    99
}

fn default_emergency_sustain_secs() -> f64 {
    6.0
}

fn default_quiet_max_blend_t() -> f32 {
    0.25
}

fn default_throttle_boost_sustain_secs() -> f64 {
    15.0
}

fn default_throttle_cooldown_secs() -> f64 {
    30.0
}

fn default_clamshell_cool_bias() -> f32 {
    0.50
}

fn default_100() -> u8 {
    100
}

fn default_true() -> bool {
    true
}

fn default_gpu_emergency_temp_c() -> u8 {
    84
}

fn default_gpu_critical_temp_c() -> u8 {
    87
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            config_version: CURRENT_CONFIG_VERSION,
            default_noise_budget: NoiseBudget::Balanced,
            away_boost_enabled: false,
            os_power_hints_enabled: false,
            os_power_auto_balanced_overlay: false,
            os_epp_quiet: 75,
            os_epp_balanced: 50,
            os_epp_uncapped: 15,
            os_boost_quiet: 2,
            os_boost_balanced: 2,
            os_boost_uncapped: 2,
            os_max_cpu_pct_quiet: 100,
            os_max_cpu_pct_balanced: 100,
            os_max_cpu_pct_uncapped: 100,
            min_low_hysteresis_c: 6,

            slew_up_per_min: 0.30,
            // ~5 minutes from 1.0 back down to 0.0.
            slew_down_per_min: 0.20,
            min_curve_dwell_secs: 25.0,
            min_shift_dwell_secs: 90.0,
            curve_speed_deadband: 3,
            curve_temp_deadband: 2,
            emergency_temp_c: 92,
            emergency_sustain_secs: default_emergency_sustain_secs(),
            critical_temp_c: 95,
            gpu_emergency_temp_c: default_gpu_emergency_temp_c(),
            gpu_critical_temp_c: default_gpu_critical_temp_c(),
            throttle_recovery_enabled: default_true(),
            throttle_boost_sustain_secs: default_throttle_boost_sustain_secs(),
            throttle_cooldown_secs: default_throttle_cooldown_secs(),
            thermal_shaping_enabled: default_true(),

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
            quiet_max_blend_t: default_quiet_max_blend_t(),
            quiet_allow_max_battery: default_true(),
            clamshell_cool_bias: default_clamshell_cool_bias(),
            balanced_max_rpm: 4200,
            until_idle_settle_secs: 15.0,

            kbd_auto_dim_on_battery: false,
            kbd_battery_level: 0,
            kbd_dim_on_lid_close: false,

            // Proven Prestige 14Evo quiet curve; wide low-end hysteresis
            // stops the fan pulsing around the first threshold.
            quiet_anchor: FanCurve {
                up_thresholds: [52, 59, 66, 73, 82, 90],
                down_deltas: [8, 5, 4, 4, 4, 3],
                speeds: [0, 22, 32, 38, 44, 52, 60],
            },
            // High-cooling performance anchor curve for Prestige 14Evo.
            max_anchor: FanCurve {
                up_thresholds: [50, 57, 64, 71, 81, 90],
                down_deltas: [6, 3, 3, 3, 4, 5],
                speeds: [0, 40, 45, 50, 60, 80, 144],
            },
            // Between the two anchors.
            safe_fallback_curve: FanCurve {
                up_thresholds: [50, 58, 65, 72, 81, 90],
                down_deltas: [7, 4, 4, 3, 4, 4],
                speeds: [0, 30, 38, 44, 52, 66, 100],
            },
            gpu_quiet_anchor: None,
            gpu_max_anchor: None,
            gpu_safe_fallback_curve: None,
            top_up_schedule: None,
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
    let t = if t.is_finite() {
        t.clamp(0.0, 1.0)
    } else {
        0.0
    };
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
        blend_curves(
            &self.quiet_anchor,
            &self.max_anchor,
            t,
            self.min_low_hysteresis_c,
        )
    }

    /// GPU-fan quiet anchor: `gpu_quiet_anchor`, else `quiet_anchor`.
    pub fn effective_gpu_quiet_anchor(&self) -> FanCurve {
        self.gpu_quiet_anchor.unwrap_or(self.quiet_anchor)
    }

    /// GPU-fan max anchor: `gpu_max_anchor`, else `max_anchor`.
    pub fn effective_gpu_max_anchor(&self) -> FanCurve {
        self.gpu_max_anchor.unwrap_or(self.max_anchor)
    }

    /// GPU-fan safe fallback: `gpu_safe_fallback_curve`, else
    /// `safe_fallback_curve`.
    pub fn effective_gpu_safe_fallback_curve(&self) -> FanCurve {
        self.gpu_safe_fallback_curve
            .unwrap_or(self.safe_fallback_curve)
    }

    /// The GPU-fan curve at blend factor `t` between the effective GPU
    /// anchors. See [`blend_curves`].
    pub fn blended_gpu_curve(&self, t: f32) -> FanCurve {
        blend_curves(
            &self.effective_gpu_quiet_anchor(),
            &self.effective_gpu_max_anchor(),
            t,
            self.min_low_hysteresis_c,
        )
    }

    /// Checks every invariant the policy engine relies on.
    pub fn validate(&self, board: &BoardProfile) -> Result<()> {
        fn bad<T>(m: impl Into<String>) -> Result<T> {
            Err(EcError::InvalidConfig(m.into()))
        }

        if self.config_version == 0 || self.config_version > CURRENT_CONFIG_VERSION {
            return bad(format!(
                "config_version {} is not supported (expected 1..={CURRENT_CONFIG_VERSION})",
                self.config_version
            ));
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
        for (name, c) in [
            ("quiet_anchor", &self.quiet_anchor),
            ("max_anchor", &self.max_anchor),
        ] {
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

        // GPU curves (only meaningful with separate GPU curve registers).
        if let Some(g) = board.gpu_fan.as_ref().filter(|g| g.has_curve_regs()) {
            for (name, c) in [
                ("gpu_quiet_anchor", self.effective_gpu_quiet_anchor()),
                ("gpu_max_anchor", self.effective_gpu_max_anchor()),
                (
                    "gpu_safe_fallback_curve",
                    self.effective_gpu_safe_fallback_curve(),
                ),
            ] {
                c.validate(g.min_speed, g.max_speed)
                    .map_err(|e| EcError::InvalidConfig(format!("{name}: {e}")))?;
                if c.speeds.windows(2).any(|w| w[1] < w[0]) {
                    return bad(format!("{name}: speeds must be non-decreasing"));
                }
                if c.down_deltas[0] < self.min_low_hysteresis_c {
                    return bad(format!(
                        "{name}: down_deltas[0]={} below min_low_hysteresis_c={}",
                        c.down_deltas[0], self.min_low_hysteresis_c
                    ));
                }
            }
            for k in 0..=20 {
                let t = k as f32 / 20.0;
                self.blended_gpu_curve(t)
                    .validate(g.min_speed, g.max_speed)
                    .map_err(|e| {
                        EcError::InvalidConfig(format!("blended GPU curve at t={t}: {e}"))
                    })?;
            }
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
            ("emergency_sustain_secs", self.emergency_sustain_secs, true),
        ] {
            if !v.is_finite() || v < 0.0 || (!allow_zero && v == 0.0) {
                return bad(format!(
                    "{name} must be finite and {}",
                    if allow_zero { ">= 0" } else { "> 0" }
                ));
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
        if self.gpu_emergency_temp_c >= self.gpu_critical_temp_c {
            return bad(format!(
                "require gpu_emergency_temp_c ({}) < gpu_critical_temp_c ({})",
                self.gpu_emergency_temp_c, self.gpu_critical_temp_c
            ));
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
        if !(self.fast_charge_cool_bias.is_finite()
            && (0.0..=1.0).contains(&self.fast_charge_cool_bias))
        {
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
        if !(self.quiet_max_blend_t.is_finite() && (0.0..=1.0).contains(&self.quiet_max_blend_t)) {
            return bad("quiet_max_blend_t must be in 0.0..=1.0");
        }
        if !(self.clamshell_cool_bias.is_finite()
            && (0.0..=1.0).contains(&self.clamshell_cool_bias))
        {
            return bad("clamshell_cool_bias must be in 0.0..=1.0");
        }

        // Throttle recovery timing.
        for (name, v) in [
            (
                "throttle_boost_sustain_secs",
                self.throttle_boost_sustain_secs,
            ),
            ("throttle_cooldown_secs", self.throttle_cooldown_secs),
        ] {
            if !(v.is_finite() && (0.0..=300.0).contains(&v)) {
                return bad(format!("{name} must be in 0.0..=300.0"));
            }
        }

        // OS power mode limits (PERFEPP 0..=100, PERFBOOSTMODE 0..=6).
        for (name, v) in [
            ("os_epp_quiet", self.os_epp_quiet),
            ("os_epp_balanced", self.os_epp_balanced),
            ("os_epp_uncapped", self.os_epp_uncapped),
        ] {
            if v > 100 {
                return bad(format!("{name} {v} must be in 0..=100"));
            }
        }
        for (name, v) in [
            ("os_boost_quiet", self.os_boost_quiet),
            ("os_boost_balanced", self.os_boost_balanced),
            ("os_boost_uncapped", self.os_boost_uncapped),
        ] {
            if v > 6 {
                return bad(format!("{name} {v} must be in 0..=6"));
            }
        }
        for (name, v) in [
            ("os_max_cpu_pct_quiet", self.os_max_cpu_pct_quiet),
            ("os_max_cpu_pct_balanced", self.os_max_cpu_pct_balanced),
            ("os_max_cpu_pct_uncapped", self.os_max_cpu_pct_uncapped),
        ] {
            if !(5..=100).contains(&v) {
                return bad(format!("{name} {v} must be in 5..=100"));
            }
        }

        // Keyboard backlight.
        if let Some(k) = &board.keyboard_backlight {
            if self.kbd_battery_level > k.max_level {
                return bad(format!(
                    "kbd_battery_level {} exceeds the board's max_level {}",
                    self.kbd_battery_level, k.max_level
                ));
            }
        }

        // Scheduled top-up.
        if let Some(s) = &self.top_up_schedule {
            if s.hour > 23 || s.minute > 59 {
                return bad(format!(
                    "top_up_schedule time {:02}:{:02} is invalid (hour 0..=23, minute 0..=59)",
                    s.hour, s.minute
                ));
            }
            if let Some(cl) = &board.charge_limit {
                if !cl.contains(s.target_pct) {
                    return bad(format!(
                        "top_up_schedule.target_pct {} outside the board's {}..={}",
                        s.target_pct, cl.min_pct, cl.max_pct
                    ));
                }
                if let Some(r) = s.revert_pct {
                    if !cl.contains(r) {
                        return bad(format!(
                            "top_up_schedule.revert_pct {r} outside the board's {}..={}",
                            cl.min_pct, cl.max_pct
                        ));
                    }
                    if s.target_pct <= r {
                        return bad(format!(
                            "top_up_schedule.target_pct ({}) must be > revert_pct ({r})",
                            s.target_pct
                        ));
                    }
                }
            }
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
        assert_eq!(c.quiet_anchor.speeds, [0, 22, 32, 38, 44, 52, 60]);
        assert_eq!(c.max_anchor.speeds, [0, 40, 45, 50, 60, 80, 144]);
        assert_eq!(c.safe_fallback_curve.speeds, [0, 30, 38, 44, 52, 66, 100]);
        // ~5 minutes from blend 1.0 back to 0.0.
        assert!((1.0 / c.slew_down_per_min - 5.0).abs() < 1e-3);
        assert_eq!(c.emergency_sustain_secs, 6.0);
        assert_eq!(c.quiet_max_blend_t, 0.25);
    }

    #[test]
    fn safe_fallback_sits_between_the_anchors() {
        let c = DaemonConfig::default();
        let (q, m, s) = (&c.quiet_anchor, &c.max_anchor, &c.safe_fallback_curve);
        for i in 0..6 {
            assert!(
                m.up_thresholds[i] <= s.up_thresholds[i]
                    && s.up_thresholds[i] <= q.up_thresholds[i],
                "threshold {i}"
            );
        }
        for i in 0..7 {
            assert!(
                q.speeds[i] <= s.speeds[i] && s.speeds[i] <= m.speeds[i],
                "speed {i}"
            );
        }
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
        assert_eq!(mid.up_thresholds, [51, 58, 65, 72, 82, 90]);
        assert_eq!(mid.down_deltas, [7, 4, 4, 4, 4, 4]);
        assert_eq!(mid.speeds, [0, 31, 39, 44, 52, 66, 102]);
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
                assert!(cur
                    .up_thresholds
                    .iter()
                    .zip(&p.up_thresholds)
                    .all(|(a, b)| a <= b));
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
    fn missing_config_version_defaults_to_current() {
        let c = DaemonConfig::from_toml_str("default_noise_budget = \"quiet\"\n").unwrap();
        assert_eq!(c.config_version, 1);
        assert_eq!(
            DaemonConfig::default().config_version,
            CURRENT_CONFIG_VERSION
        );
        c.validate(&board()).unwrap();
    }

    #[test]
    fn unsupported_config_version_is_rejected() {
        for v in [0, 99] {
            let c = DaemonConfig::from_toml_str(&format!("config_version = {v}\n")).unwrap();
            assert_eq!(c.config_version, v);
            assert!(
                matches!(c.validate(&board()), Err(EcError::InvalidConfig(_))),
                "{v}"
            );
        }
    }

    #[test]
    fn validate_rejects_broken_invariants() {
        let b = board();
        let check = |f: &dyn Fn(&mut DaemonConfig)| {
            let mut c = DaemonConfig::default();
            f(&mut c);
            assert!(
                matches!(c.validate(&b), Err(EcError::InvalidConfig(_))),
                "{c:?}"
            );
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
        check(&|c| c.emergency_sustain_secs = -1.0);
        check(&|c| c.emergency_sustain_secs = f64::NAN);
        check(&|c| c.quiet_max_blend_t = -0.1);
        check(&|c| c.quiet_max_blend_t = 1.1);
        check(&|c| c.quiet_max_blend_t = f32::NAN);
    }

    #[test]
    fn emergency_sustain_and_quiet_cap_parse_and_default() {
        let p =
            DaemonConfig::from_toml_str("emergency_sustain_secs = 0.0\nquiet_max_blend_t = 1.0\n")
                .unwrap();
        assert_eq!(p.emergency_sustain_secs, 0.0);
        assert_eq!(p.quiet_max_blend_t, 1.0);
        p.validate(&board()).unwrap();
        // Older files without the keys get the defaults.
        let old = DaemonConfig::from_toml_str("default_noise_budget = \"quiet\"\n").unwrap();
        assert_eq!(old.emergency_sustain_secs, 6.0);
        assert_eq!(old.quiet_max_blend_t, 0.25);
    }

    #[test]
    fn thermal_shaping_defaults_on_and_parses() {
        assert!(DaemonConfig::default().thermal_shaping_enabled);
        // Older files without the key get the default.
        let old = DaemonConfig::from_toml_str("default_noise_budget = \"quiet\"\n").unwrap();
        assert!(old.thermal_shaping_enabled);
        let off = DaemonConfig::from_toml_str("thermal_shaping_enabled = false\n").unwrap();
        assert!(!off.thermal_shaping_enabled);
        off.validate(&board()).unwrap();
        assert_eq!(
            DaemonConfig::from_toml_str(&off.to_toml_string().unwrap()).unwrap(),
            off
        );
    }

    #[test]
    fn throttle_recovery_and_clamshell_defaults_validation_and_parse() {
        let c = DaemonConfig::default();
        assert!(c.throttle_recovery_enabled);
        assert_eq!(c.throttle_boost_sustain_secs, 15.0);
        assert_eq!(c.throttle_cooldown_secs, 30.0);
        assert_eq!(c.clamshell_cool_bias, 0.50);
        c.validate(&board()).unwrap();

        // Older files without the keys get the defaults.
        let old = DaemonConfig::from_toml_str("default_noise_budget = \"quiet\"\n").unwrap();
        assert!(old.throttle_recovery_enabled);
        assert_eq!(old.throttle_boost_sustain_secs, 15.0);
        assert_eq!(old.throttle_cooldown_secs, 30.0);
        assert_eq!(old.clamshell_cool_bias, 0.50);
        old.validate(&board()).unwrap();

        let p = DaemonConfig::from_toml_str(
            "throttle_recovery_enabled = false\nthrottle_boost_sustain_secs = 0.0\n\
             throttle_cooldown_secs = 300.0\nclamshell_cool_bias = 0.0\n",
        )
        .unwrap();
        assert!(!p.throttle_recovery_enabled);
        assert_eq!(p.throttle_boost_sustain_secs, 0.0);
        assert_eq!(p.throttle_cooldown_secs, 300.0);
        assert_eq!(p.clamshell_cool_bias, 0.0);
        p.validate(&board()).unwrap();
        assert_eq!(
            DaemonConfig::from_toml_str(&p.to_toml_string().unwrap()).unwrap(),
            p
        );

        let b = board();
        let check = |f: &dyn Fn(&mut DaemonConfig)| {
            let mut c = DaemonConfig::default();
            f(&mut c);
            assert!(
                matches!(c.validate(&b), Err(EcError::InvalidConfig(_))),
                "{c:?}"
            );
        };
        check(&|c| c.throttle_boost_sustain_secs = -1.0);
        check(&|c| c.throttle_boost_sustain_secs = 300.1);
        check(&|c| c.throttle_boost_sustain_secs = f64::NAN);
        check(&|c| c.throttle_cooldown_secs = -0.5);
        check(&|c| c.throttle_cooldown_secs = 301.0);
        check(&|c| c.throttle_cooldown_secs = f64::INFINITY);
        check(&|c| c.clamshell_cool_bias = -0.1);
        check(&|c| c.clamshell_cool_bias = 1.1);
        check(&|c| c.clamshell_cool_bias = f32::NAN);
    }

    #[test]
    fn quiet_allow_max_battery_defaults_true_and_parses() {
        assert!(DaemonConfig::default().quiet_allow_max_battery);
        // Older files without the key get the default (`true`).
        let old = DaemonConfig::from_toml_str("default_noise_budget = \"quiet\"\n").unwrap();
        assert!(old.quiet_allow_max_battery);
        let off = DaemonConfig::from_toml_str("quiet_allow_max_battery = false\n").unwrap();
        assert!(!off.quiet_allow_max_battery);
        off.validate(&board()).unwrap();
        assert_eq!(
            DaemonConfig::from_toml_str(&off.to_toml_string().unwrap()).unwrap(),
            off
        );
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

        let p = DaemonConfig::from_toml_str(
            "default_charge_limit_pct = 80\ntop_up_complete_pct = 95\n",
        )
        .unwrap();
        assert_eq!(p.default_charge_limit_pct, Some(80));
        assert_eq!(p.top_up_complete_pct, 95);
        p.validate(&board()).unwrap();
        assert_eq!(
            DaemonConfig::from_toml_str(&p.to_toml_string().unwrap()).unwrap(),
            p
        );
    }

    fn dual_board(gpu_max_speed: u8) -> BoardProfile {
        let mut b = BoardProfile::from_toml_str(&crate::board::tests::dual_fan_toml()).unwrap();
        b.gpu_fan.as_mut().unwrap().max_speed = gpu_max_speed;
        b
    }

    #[test]
    fn gpu_thresholds_default_and_parse() {
        let c = DaemonConfig::default();
        assert_eq!(c.gpu_emergency_temp_c, 84);
        assert_eq!(c.gpu_critical_temp_c, 87);
        assert_eq!(c.gpu_quiet_anchor, None);
        assert_eq!(c.effective_gpu_quiet_anchor(), c.quiet_anchor);
        assert_eq!(c.effective_gpu_max_anchor(), c.max_anchor);
        assert_eq!(c.effective_gpu_safe_fallback_curve(), c.safe_fallback_curve);
        c.validate(&dual_board(150)).unwrap();
        // Absent GPU curves are omitted from the file and round-trip.
        let text = c.to_toml_string().unwrap();
        assert!(!text.contains("gpu_quiet_anchor"), "{text}");
        assert!(text.contains("gpu_emergency_temp_c = 84"), "{text}");
        assert_eq!(DaemonConfig::from_toml_str(&text).unwrap(), c);
        // Older files without the keys get the defaults.
        let old = DaemonConfig::from_toml_str("default_noise_budget = \"quiet\"\n").unwrap();
        assert_eq!(
            (old.gpu_emergency_temp_c, old.gpu_critical_temp_c),
            (84, 87)
        );

        // An explicit GPU curve round-trips and overrides the CPU anchor.
        let mut g = c.clone();
        g.gpu_max_anchor = Some(FanCurve {
            speeds: [0, 40, 45, 50, 60, 80, 120],
            ..c.max_anchor
        });
        let text = g.to_toml_string().unwrap();
        let back = DaemonConfig::from_toml_str(&text).unwrap();
        assert_eq!(back, g);
        assert_eq!(back.effective_gpu_max_anchor().speeds[6], 120);
        back.validate(&dual_board(120)).unwrap();
    }

    #[test]
    fn gpu_emergency_must_be_below_critical() {
        let b = board();
        for (e, c) in [(87, 87), (90, 87)] {
            let cfg = DaemonConfig {
                gpu_emergency_temp_c: e,
                gpu_critical_temp_c: c,
                ..Default::default()
            };
            assert!(
                matches!(cfg.validate(&b), Err(EcError::InvalidConfig(_))),
                "{e} >= {c}"
            );
        }
        let ok = DaemonConfig {
            gpu_emergency_temp_c: 80,
            gpu_critical_temp_c: 81,
            ..Default::default()
        };
        ok.validate(&b).unwrap();
    }

    #[test]
    fn gpu_curves_validated_against_gpu_fan_speed_bounds() {
        // The CPU max anchor tops out at 144: fine for a 150 GPU fan ...
        let c = DaemonConfig::default();
        c.validate(&dual_board(150)).unwrap();
        // ... but too fast for a GPU fan limited to 120 when inherited.
        assert!(matches!(
            c.validate(&dual_board(120)),
            Err(EcError::InvalidConfig(m)) if m.contains("gpu_max_anchor")
        ));
        // A single-fan board ignores GPU curves entirely.
        DaemonConfig {
            gpu_max_anchor: Some(FanCurve {
                speeds: [0, 40, 45, 50, 60, 80, 200],
                ..c.max_anchor
            }),
            ..c.clone()
        }
        .validate(&board())
        .unwrap();
        // An explicit GPU curve within the GPU bounds passes.
        let ok = DaemonConfig {
            gpu_max_anchor: Some(FanCurve {
                speeds: [0, 40, 45, 50, 60, 80, 120],
                ..c.max_anchor
            }),
            gpu_safe_fallback_curve: Some(c.safe_fallback_curve),
            ..c.clone()
        };
        ok.validate(&dual_board(120)).unwrap();
        // Out-of-bounds, decreasing speeds and narrow hysteresis are rejected.
        let check = |f: &dyn Fn(&mut DaemonConfig)| {
            let mut x = ok.clone();
            f(&mut x);
            assert!(
                matches!(x.validate(&dual_board(120)), Err(EcError::InvalidConfig(_))),
                "{x:?}"
            );
        };
        check(&|x| x.gpu_safe_fallback_curve.as_mut().unwrap().speeds[6] = 121);
        check(&|x| {
            x.gpu_quiet_anchor = Some(FanCurve {
                speeds: [0, 22, 32, 30, 44, 52, 60],
                ..x.quiet_anchor
            })
        });
        check(&|x| {
            x.gpu_quiet_anchor = Some(FanCurve {
                down_deltas: [2, 5, 4, 4, 4, 3],
                ..x.quiet_anchor
            })
        });
    }

    #[test]
    fn weekday_from_win32_and_prev() {
        use Weekday::*;
        let expected = [Sun, Mon, Tue, Wed, Thu, Fri, Sat];
        for (w, d) in expected.iter().enumerate() {
            assert_eq!(Weekday::from_win32_day_of_week(w as u16), Some(*d));
        }
        assert_eq!(Weekday::from_win32_day_of_week(7), None);
        assert_eq!(Weekday::from_win32_day_of_week(u16::MAX), None);
        assert_eq!(Mon.prev(), Sun);
        assert_eq!(Sun.prev(), Sat);
        assert_eq!(Thu.prev(), Wed);
        // prev() walks the whole week back to the start.
        let mut d = Wed;
        for _ in 0..7 {
            d = d.prev();
        }
        assert_eq!(d, Wed);
    }

    #[test]
    fn keyboard_and_schedule_defaults() {
        let c = DaemonConfig::default();
        assert!(!c.kbd_auto_dim_on_battery);
        assert_eq!(c.kbd_battery_level, 0);
        assert!(!c.kbd_dim_on_lid_close);
        assert_eq!(c.top_up_schedule, None);
        let text = c.to_toml_string().unwrap();
        assert!(!text.contains("top_up_schedule"), "{text}");
        // Older files without the keys get the defaults.
        let old = DaemonConfig::from_toml_str("default_noise_budget = \"quiet\"\n").unwrap();
        assert!(!old.kbd_auto_dim_on_battery);
        assert_eq!(old.top_up_schedule, None);

        let s = TopUpSchedule::default();
        assert!(!s.enabled);
        assert_eq!(
            (s.hour, s.minute, s.target_pct, s.revert_pct),
            (6, 0, 100, None)
        );
        assert_eq!(
            s.days,
            [
                Weekday::Mon,
                Weekday::Tue,
                Weekday::Wed,
                Weekday::Thu,
                Weekday::Fri
            ]
        );
    }

    #[test]
    fn top_up_schedule_toml_roundtrip() {
        let c = DaemonConfig {
            kbd_auto_dim_on_battery: true,
            kbd_battery_level: 1,
            kbd_dim_on_lid_close: true,
            top_up_schedule: Some(TopUpSchedule {
                enabled: true,
                hour: 5,
                minute: 30,
                days: vec![Weekday::Sat, Weekday::Sun],
                target_pct: 90,
                revert_pct: Some(60),
            }),
            gpu_max_anchor: Some(DaemonConfig::default().max_anchor),
            ..Default::default()
        };
        let text = c.to_toml_string().unwrap();
        assert!(text.contains("[top_up_schedule]"), "{text}");
        assert!(text.contains("kbd_battery_level = 1"), "{text}");
        assert_eq!(DaemonConfig::from_toml_str(&text).unwrap(), c);
        c.validate(&board()).unwrap();

        // Partial table: missing keys take TopUpSchedule's defaults.
        let p = DaemonConfig::from_toml_str(
            "kbd_auto_dim_on_battery = true\n\n[top_up_schedule]\nenabled = true\ndays = [\"mon\", \"sun\"]\n",
        )
        .unwrap();
        assert!(p.kbd_auto_dim_on_battery);
        let s = p.top_up_schedule.clone().unwrap();
        assert!(s.enabled);
        assert_eq!(s.days, [Weekday::Mon, Weekday::Sun]);
        assert_eq!(
            (s.hour, s.minute, s.target_pct, s.revert_pct),
            (6, 0, 100, None)
        );
        p.validate(&board()).unwrap();

        // Empty days (= every day) round-trip.
        let every = DaemonConfig {
            top_up_schedule: Some(TopUpSchedule {
                days: vec![],
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            DaemonConfig::from_toml_str(&every.to_toml_string().unwrap()).unwrap(),
            every
        );

        // Unknown keys and bad day names are rejected.
        assert!(DaemonConfig::from_toml_str("[top_up_schedule]\nhours = 5\n").is_err());
        assert!(DaemonConfig::from_toml_str("[top_up_schedule]\ndays = [\"monday\"]\n").is_err());
    }

    #[test]
    fn top_up_schedule_validation() {
        let b = board(); // charge limit 50..=100
        let with = |f: &dyn Fn(&mut TopUpSchedule)| {
            let mut s = TopUpSchedule::default();
            f(&mut s);
            DaemonConfig {
                top_up_schedule: Some(s),
                ..Default::default()
            }
        };
        with(&|_| {}).validate(&b).unwrap();
        with(&|s| {
            s.hour = 23;
            s.minute = 59;
            s.target_pct = 80;
            s.revert_pct = Some(50);
        })
        .validate(&b)
        .unwrap();

        for bad in [
            with(&|s| s.hour = 24),
            with(&|s| s.minute = 60),
            with(&|s| s.target_pct = 40),
            with(&|s| s.target_pct = 101),
            with(&|s| s.revert_pct = Some(40)),
            with(&|s| {
                s.target_pct = 80;
                s.revert_pct = Some(80);
            }),
            with(&|s| {
                s.target_pct = 70;
                s.revert_pct = Some(80);
            }),
        ] {
            assert!(
                matches!(bad.validate(&b), Err(EcError::InvalidConfig(_))),
                "{:?}",
                bad.top_up_schedule
            );
        }

        // Without a charge-limit register only the time is checked.
        let mut no_cl = board();
        no_cl.charge_limit = None;
        with(&|s| {
            s.target_pct = 40;
            s.revert_pct = Some(90);
        })
        .validate(&no_cl)
        .unwrap();
        assert!(with(&|s| s.hour = 24).validate(&no_cl).is_err());
    }

    #[test]
    fn kbd_battery_level_validated_against_board() {
        let b = board(); // max_level 3
        for lvl in 0..=3 {
            DaemonConfig {
                kbd_battery_level: lvl,
                ..Default::default()
            }
            .validate(&b)
            .unwrap();
        }
        let too_bright = DaemonConfig {
            kbd_battery_level: 4,
            ..Default::default()
        };
        assert!(matches!(
            too_bright.validate(&b),
            Err(EcError::InvalidConfig(m)) if m.contains("kbd_battery_level")
        ));
        // Boards without a backlight don't constrain the level.
        let mut no_kbd = board();
        no_kbd.keyboard_backlight = None;
        too_bright.validate(&no_kbd).unwrap();
    }

    #[test]
    fn pre_phase6_config_file_still_parses() {
        // A config written by an older daemon (no charge keys at all).
        let mut old = DaemonConfig::default().to_toml_string().unwrap();
        old = old
            .lines()
            .filter(|l| !l.starts_with("top_up_complete_pct"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!old.contains("top_up"));
        let c = DaemonConfig::from_toml_str(&old).unwrap();
        assert_eq!(c, DaemonConfig::default());
        c.validate(&board()).unwrap();
    }

    #[test]
    fn os_power_limits_validated() {
        let b = board();
        DaemonConfig::default().validate(&b).unwrap();

        let bad_epp = DaemonConfig {
            os_epp_quiet: 101,
            ..Default::default()
        };
        assert!(matches!(
            bad_epp.validate(&b),
            Err(EcError::InvalidConfig(m)) if m.contains("os_epp_quiet")
        ));

        let bad_boost = DaemonConfig {
            os_boost_uncapped: 7,
            ..Default::default()
        };
        assert!(matches!(
            bad_boost.validate(&b),
            Err(EcError::InvalidConfig(m)) if m.contains("os_boost_uncapped")
        ));
    }

    #[test]
    fn os_power_auto_balanced_overlay_default_omitted_and_roundtrip() {
        assert!(!DaemonConfig::default().os_power_auto_balanced_overlay);

        let old = DaemonConfig::default()
            .to_toml_string()
            .unwrap()
            .lines()
            .filter(|l| !l.starts_with("os_power_auto_balanced_overlay"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!old.contains("os_power_auto_balanced_overlay"));
        let c = DaemonConfig::from_toml_str(&old).unwrap();
        assert!(!c.os_power_auto_balanced_overlay);
        assert_eq!(c, DaemonConfig::default());

        let on = DaemonConfig {
            os_power_hints_enabled: true,
            os_power_auto_balanced_overlay: true,
            ..Default::default()
        };
        on.validate(&board()).unwrap();
        let s = on.to_toml_string().unwrap();
        assert!(s.contains("os_power_auto_balanced_overlay = true"), "{s}");
        let back = DaemonConfig::from_toml_str(&s).unwrap();
        assert!(back.os_power_auto_balanced_overlay);
        assert_eq!(back, on);
    }

    #[test]
    fn os_max_cpu_pct_defaults_to_100() {
        let c = DaemonConfig::default();
        assert_eq!(c.os_max_cpu_pct_quiet, 100);
        assert_eq!(c.os_max_cpu_pct_balanced, 100);
        assert_eq!(c.os_max_cpu_pct_uncapped, 100);
        c.validate(&board()).unwrap();
    }

    #[test]
    fn os_max_cpu_pct_omitted_toml_falls_back_to_100() {
        let old = DaemonConfig::default()
            .to_toml_string()
            .unwrap()
            .lines()
            .filter(|l| !l.starts_with("os_max_cpu_pct_"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!old.contains("os_max_cpu_pct_"));
        let c = DaemonConfig::from_toml_str(&old).unwrap();
        assert_eq!(c.os_max_cpu_pct_quiet, 100);
        assert_eq!(c.os_max_cpu_pct_balanced, 100);
        assert_eq!(c.os_max_cpu_pct_uncapped, 100);
        assert_eq!(c, DaemonConfig::default());
    }

    #[test]
    fn os_max_cpu_pct_roundtrip() {
        let c = DaemonConfig {
            os_max_cpu_pct_quiet: 60,
            os_max_cpu_pct_balanced: 85,
            os_max_cpu_pct_uncapped: 99,
            ..Default::default()
        };
        c.validate(&board()).unwrap();
        let s = c.to_toml_string().unwrap();
        assert!(s.contains("os_max_cpu_pct_quiet = 60"), "{s}");
        let back = DaemonConfig::from_toml_str(&s).unwrap();
        assert_eq!(back, c);
    }

    #[test]
    fn os_max_cpu_pct_out_of_range_rejected() {
        let b = board();
        for (cfg, key) in [
            (
                DaemonConfig {
                    os_max_cpu_pct_quiet: 4,
                    ..Default::default()
                },
                "os_max_cpu_pct_quiet",
            ),
            (
                DaemonConfig {
                    os_max_cpu_pct_balanced: 0,
                    ..Default::default()
                },
                "os_max_cpu_pct_balanced",
            ),
            (
                DaemonConfig {
                    os_max_cpu_pct_uncapped: 101,
                    ..Default::default()
                },
                "os_max_cpu_pct_uncapped",
            ),
        ] {
            assert!(
                matches!(
                    cfg.validate(&b),
                    Err(EcError::InvalidConfig(ref m)) if m.contains(key)
                ),
                "{key}"
            );
        }
        // Boundaries are accepted.
        DaemonConfig {
            os_max_cpu_pct_quiet: 5,
            os_max_cpu_pct_balanced: 100,
            ..Default::default()
        }
        .validate(&b)
        .unwrap();
    }
}
