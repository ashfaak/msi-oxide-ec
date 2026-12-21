//! Auto-Mode policy engine.
//!
//! A pure, deterministic state machine: no OS, WMI or clock access. The
//! caller feeds it a monotonic timestamp (`now_secs`) and a [`SystemSignals`]
//! sample on every tick and receives a [`PolicyDecision`] describing what the
//! EC *should* be set to and whether a write is warranted right now.
//!
//! See `docs/auto-mode.md` for the full model.

use std::collections::VecDeque;

use msi_ec_protocol::{
    ContextHint, NoiseBudget, OsPowerHint, OverrideDuration, OverrideSpec, PresenceState, ShiftMode,
};
use serde::{Deserialize, Serialize};

use crate::config::DaemonConfig;
use crate::curve::FanCurve;

/// CPU utilisation below which a sample counts towards the clean-idle window.
pub const IDLE_UTIL_PCT: f32 = 8.0;
/// Minimum spacing between accepted `T_idle` samples once the window is clean.
const IDLE_SAMPLE_INTERVAL_SECS: f64 = 60.0;
/// EMA weight of each new `T_idle` sample.
const IDLE_EMA_ALPHA: f32 = 0.2;
/// Upper bound on the time step used for slew limiting (guards resume-from-sleep).
const MAX_TICK_DT_SECS: f64 = 30.0;
/// Cooler Boost, once latched, releases this many °C below `emergency_temp_c`.
const COOLER_BOOST_RELEASE_C: u8 = 6;

/// `Quiet`: pressure at which Shift is capped at `Balanced` ...
const QUIET_CAP_BALANCED_P: f32 = 0.2;
/// ... and at `Silent`.
const QUIET_CAP_SILENT_P: f32 = 0.4;
/// ... and at `MaxBattery` (~10-15 W package limit) when
/// `quiet_allow_max_battery` is set — before fans ramp or Cooler Boost.
const QUIET_CAP_MAX_BATTERY_P: f32 = 0.75;
/// `Quiet`: `blend_t` stays at 0 until pressure exceeds this (then capped
/// at `quiet_max_blend_t` below a sustained emergency).
const QUIET_BLEND_START_P: f32 = 0.65;
/// `Balanced`: `blend_t` stays at 0 (the quiet anchor) until pressure
/// exceeds this (~64 °C with the default floor/ceiling) ...
const BALANCED_BLEND_START_P: f32 = 0.35;
/// ... then ramps linearly, reaching this cap at pressure 1.0.
const BALANCED_MAX_BLEND: f32 = 0.75;
/// `Balanced`: pressure that counts as "sustained heat" (caps at `Balanced`) ...
const BALANCED_HEAT_P: f32 = 0.75;
/// ... and, sustained, at this pressure caps at `Silent`.
const BALANCED_SEVERE_P: f32 = 0.9;
/// `Uncapped`: `blend_t = pressure * gain` (saturates early).
const UNCAPPED_BLEND_GAIN: f32 = 1.5;
/// dGPU temperature at which GPU thermal pressure starts (0.0) ...
const GPU_PRESSURE_FLOOR_C: f32 = 50.0;
/// ... and saturates (1.0).
const GPU_PRESSURE_CEIL_C: f32 = 80.0;

// --- Smooth predictive thermal shaping -------------------------------------
/// Time constant (s) of the shaping temperature EMA.
const SHAPING_EMA_TAU_SECS: f64 = 6.0;
/// `(now, ema)` samples kept for the EMA slope.
const SHAPING_HISTORY_LEN: usize = 16;
/// The slope reference sample must be at least this old (s).
const SHAPING_SLOPE_MIN_SPAN_SECS: f64 = 4.0;
/// Upper clamp of the EMA slope (°C/s); falling temperatures read 0.
const SHAPING_SLOPE_MAX: f32 = 1.5;
/// Look-ahead (s) of the predicted temperature `T_pred`.
const SHAPING_LOOKAHEAD_SECS: f32 = 5.0;
/// Environment offset while docked in clamshell (choked intake) ...
const SHAPING_ENV_CLAMSHELL_C: f32 = 4.0;
/// ... and while fast charging (extra heat source), capped at ...
const SHAPING_ENV_FAST_CHARGE_C: f32 = 2.0;
/// ... this total.
const SHAPING_ENV_MAX_C: f32 = 6.0;
/// The environment offset moves at most this fast (°C/s), so a display or
/// charger flip never steps `T_pred` by 4 °C in one tick.
const SHAPING_ENV_SLEW_C_PER_SEC: f32 = 1.0;
/// Adaptive fan up-slew engages once the EMA reaches this (°C) ...
const SHAPING_SLEW_EMA_C: f32 = 74.0;
/// ... scaling `slew_up_per_min` by up to `1 + gain` at a 1 °C/s climb.
const SHAPING_SLEW_GAIN: f32 = 6.0;
/// The fan blend jumps straight to its target when `T_pred` reaches this ...
const SHAPING_SNAP_TPRED_C: f32 = 86.0;
/// ... while the EMA climbs at least this fast (°C/s).
const SHAPING_SNAP_SLOPE: f32 = 0.5;
/// The ladder relaxes at most one step per this many seconds.
const LADDER_RELAX_INTERVAL_SECS: f64 = 30.0;
/// Turbo Boost stays cut for at least this long once the ladder cuts it.
const LADDER_BOOST_HOLD_SECS: f64 = 20.0;

/// Bag Guard OS power hint: max efficiency, no turbo, 50% max state.
const BAG_GUARD_HINT: OsPowerHint = OsPowerHint {
    epp_percent: Some(100),
    boost_enabled: Some(false),
    boost_mode: Some(0),
    max_cpu_pct: Some(50),
};

/// One sample of everything the policy looks at.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SystemSignals {
    pub cpu_temp_c: u8,
    pub fan_rpm: u16,
    /// System-wide CPU utilisation, 0..=100 (e.g. from `GetSystemTimes`).
    pub cpu_util_pct: f32,
    pub ac_online: bool,
    pub battery_pct: u8,
    /// Positive while charging, negative while discharging (mW).
    pub charge_rate_mw: i32,
    pub presence: PresenceState,
    pub lid_open: bool,
    pub display_on: bool,
    /// dGPU temperature; `None` on single-fan boards or while the dGPU sleeps.
    #[serde(default)]
    pub gpu_temp_c: Option<u8>,
    /// GPU fan speed; `None` on single-fan boards.
    #[serde(default)]
    pub gpu_fan_rpm: Option<u16>,
    /// The CPU is hardware-throttling (PROCHOT / thermal), as debounced by
    /// the caller.
    #[serde(default)]
    pub cpu_throttled: bool,
}

/// Output of one [`AutoModeEngine::tick`].
///
/// `shift_mode` and `curve` are the values that should be *in effect* after
/// this tick: when the matching `should_write_*` flag is true they are new
/// values to write; otherwise they equal the last value the engine asked for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PolicyDecision {
    pub shift_mode: ShiftMode,
    pub curve: FanCurve,
    /// Slew-limited blend factor: 0.0 = `quiet_anchor`, 1.0 = `max_anchor`.
    pub blend_t: f32,
    pub cooler_boost: bool,
    pub should_write_curve: bool,
    pub should_write_shift: bool,
    /// GPU-fan curve at the shared `blend_t` (between the effective GPU
    /// anchors). Only meaningful on boards with GPU curve registers.
    pub gpu_curve: FanCurve,
    pub should_write_gpu_curve: bool,
    pub effective_budget: NoiseBudget,
    /// Remaining seconds of a `ForSecs` override; `None` otherwise.
    pub override_remaining_secs: Option<u64>,
    /// OS power-plan steering: the Bag Guard hint under Bag Guard; a complete
    /// (baseline, shaping-tightened) hint while `os_power_hints_enabled`; a
    /// turbo-off-only hint during emergency / throttle recovery when OS power
    /// hints or shaping are off; otherwise `None`.
    pub os_power_hint: Option<OsPowerHint>,
    pub bag_guard: bool,
    pub emergency: bool,
    /// Human-readable explanation (`; `-separated clauses).
    pub reason: String,
}

#[derive(Debug, Clone)]
struct ActiveOverride {
    spec: OverrideSpec,
    expires_at: Option<f64>,
    idle_since: Option<f64>,
}

/// Shaping temperature tracker output for one step.
#[derive(Debug, Clone, Copy)]
struct ThermalTrack {
    /// Time-based EMA of the CPU temperature (°C).
    ema: f32,
    /// EMA slope (°C/s), clamped to `0.0..=SHAPING_SLOPE_MAX`.
    slope: f32,
    /// Slewed clamshell / fast-charge offset (°C).
    env_offset: f32,
}

impl ThermalTrack {
    /// `T_pred = ema + slope * look-ahead + env_offset`.
    fn t_pred(&self) -> f32 {
        self.ema + self.slope * SHAPING_LOOKAHEAD_SECS + self.env_offset
    }
}

/// Smooth thermal-shaping ladder. All-default = nothing tightened beyond
/// the user's baselines.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct ThermalLadderState {
    /// `0` = baseline; `1` / `2` / `3` = EPP floor 70 / 85 / 100.
    stage_epp: u8,
    /// Turbo Boost cut.
    boost_cut: bool,
    /// When `boost_cut` last turned on (for the minimum hold).
    boost_cut_at: Option<f64>,
    /// `0` = 100%; `1` / `2` / `3` = Max CPU 90 / 80 / 70%.
    throttle_step: u8,
    /// `Balanced`: Shift capped at `Silent`.
    shift_cut_silent: bool,
    /// When the ladder last relaxed a step.
    last_relax_at: Option<f64>,
}

/// Ladder stages the heat at `t` (°C) calls for under `budget`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LadderTargets {
    stage_epp: u8,
    boost_cut: bool,
    throttle_step: u8,
    shift_cut_silent: bool,
}

fn ladder_targets(budget: NoiseBudget, t: f32) -> LadderTargets {
    // `(threshold °C, level)` pairs, hottest first.
    let level = |steps: &[(f32, u8)]| steps.iter().find(|(c, _)| t >= *c).map_or(0, |s| s.1);
    match budget {
        NoiseBudget::Balanced => LadderTargets {
            stage_epp: level(&[(84.0, 3), (78.0, 2), (72.0, 1)]),
            boost_cut: t >= 84.0,
            throttle_step: level(&[(90.0, 3), (88.0, 2), (86.0, 1)]),
            shift_cut_silent: t >= 88.0,
        },
        NoiseBudget::Quiet => LadderTargets {
            stage_epp: level(&[(74.0, 3), (70.0, 2)]),
            boost_cut: t >= 80.0,
            throttle_step: level(&[(88.0, 3), (85.0, 2), (82.0, 1)]),
            // Quiet's own pressure-based Shift caps already go lower.
            shift_cut_silent: false,
        },
        NoiseBudget::Uncapped => LadderTargets {
            stage_epp: 0,
            boost_cut: t >= 90.0,
            throttle_step: level(&[(91.0, 1)]),
            shift_cut_silent: false,
        },
    }
}

/// `(max T_rel °C, next stage)` for relaxing EPP stage `stage` (> 0).
/// Stages left over from another budget relax unconditionally.
fn epp_relax(budget: NoiseBudget, stage: u8) -> (f32, u8) {
    match (budget, stage) {
        (NoiseBudget::Balanced, 3) => (78.0, 2),
        (NoiseBudget::Balanced, 2) => (74.0, 1),
        (NoiseBudget::Balanced, _) => (68.0, 0),
        (NoiseBudget::Quiet, 3) => (70.0, 2),
        (NoiseBudget::Quiet, _) => (66.0, 0),
        (NoiseBudget::Uncapped, s) => (f32::INFINITY, s.saturating_sub(1)),
    }
}

/// `(max T_rel °C, next step)` for relaxing Max CPU step `step` (> 0).
fn throttle_relax(budget: NoiseBudget, step: u8) -> (f32, u8) {
    match (budget, step) {
        (NoiseBudget::Balanced, 3) => (86.0, 2),
        (NoiseBudget::Balanced, 2) => (84.0, 1),
        (NoiseBudget::Balanced, _) => (82.0, 0),
        (NoiseBudget::Quiet, 3) => (84.0, 2),
        (NoiseBudget::Quiet, 2) => (81.0, 1),
        (NoiseBudget::Quiet, _) => (78.0, 0),
        (NoiseBudget::Uncapped, 1) => (87.0, 0),
        (NoiseBudget::Uncapped, s) => (f32::INFINITY, s.saturating_sub(1)),
    }
}

/// Max `T_rel` (°C) at which a Turbo Boost cut may be released.
fn boost_relax_c(budget: NoiseBudget) -> f32 {
    match budget {
        NoiseBudget::Balanced => 78.0,
        NoiseBudget::Quiet => 74.0,
        NoiseBudget::Uncapped => 84.0,
    }
}

/// Max `T_rel` (°C) at which the Silent Shift cut may be released.
fn shift_cut_relax_c(budget: NoiseBudget) -> f32 {
    match budget {
        NoiseBudget::Balanced => 82.0,
        NoiseBudget::Quiet | NoiseBudget::Uncapped => f32::INFINITY,
    }
}

impl ThermalLadderState {
    /// Pure, deterministic ladder step. Tightens at once (as many steps as
    /// `t_eff` calls for); relaxes at most one step per
    /// [`LADDER_RELAX_INTERVAL_SECS`], most aggressive lever first, and only
    /// once `t_rel` is at or below that step's release threshold. A Turbo
    /// Boost cut is held for at least [`LADDER_BOOST_HOLD_SECS`].
    ///
    /// Any tightening restarts the relax clock, so a freshly tightened step
    /// is held for at least [`LADDER_RELAX_INTERVAL_SECS`]. With
    /// `allow_relax == false` (imprecise OS-side temperature during an
    /// EC / WMI outage) the ladder may only tighten, never relax.
    fn update(&mut self, now: f64, t_eff: f32, t_rel: f32, budget: NoiseBudget, allow_relax: bool) {
        let want = ladder_targets(budget, t_eff);
        let mut tightened = false;
        if want.stage_epp > self.stage_epp {
            self.stage_epp = want.stage_epp;
            tightened = true;
        }
        if want.boost_cut && !self.boost_cut {
            self.boost_cut = true;
            self.boost_cut_at = Some(now);
            tightened = true;
        }
        if want.throttle_step > self.throttle_step {
            self.throttle_step = want.throttle_step;
            tightened = true;
        }
        if want.shift_cut_silent && !self.shift_cut_silent {
            self.shift_cut_silent = true;
            tightened = true;
        }
        if tightened {
            self.last_relax_at = Some(now);
        }

        if !allow_relax {
            return;
        }
        if self
            .last_relax_at
            .is_some_and(|t| now - t < LADDER_RELAX_INTERVAL_SECS)
        {
            return;
        }
        let (throttle_c, throttle_next) = throttle_relax(budget, self.throttle_step);
        let (epp_c, epp_next) = epp_relax(budget, self.stage_epp);
        let relaxed = if self.throttle_step > want.throttle_step && t_rel <= throttle_c {
            self.throttle_step = throttle_next.max(want.throttle_step);
            true
        } else if self.shift_cut_silent
            && !want.shift_cut_silent
            && t_rel <= shift_cut_relax_c(budget)
        {
            self.shift_cut_silent = false;
            true
        } else if self.boost_cut
            && !want.boost_cut
            && t_rel <= boost_relax_c(budget)
            && self
                .boost_cut_at
                .is_none_or(|t| now - t >= LADDER_BOOST_HOLD_SECS)
        {
            self.boost_cut = false;
            self.boost_cut_at = None;
            true
        } else if self.stage_epp > want.stage_epp && t_rel <= epp_c {
            self.stage_epp = epp_next.max(want.stage_epp);
            true
        } else {
            false
        };
        if relaxed {
            self.last_relax_at = Some(now);
        }
    }
}

/// The user's OS power baselines `(epp, boost_mode, max_cpu)` for `budget`.
fn base_os_levers(cfg: &DaemonConfig, budget: NoiseBudget) -> (u8, u8, u8) {
    match budget {
        NoiseBudget::Quiet => (
            cfg.os_epp_quiet.min(100),
            cfg.os_boost_quiet.min(6),
            cfg.os_max_cpu_pct_quiet.clamp(5, 100),
        ),
        NoiseBudget::Balanced => (
            cfg.os_epp_balanced.min(100),
            cfg.os_boost_balanced.min(6),
            cfg.os_max_cpu_pct_balanced.clamp(5, 100),
        ),
        NoiseBudget::Uncapped => (
            cfg.os_epp_uncapped.min(100),
            cfg.os_boost_uncapped.min(6),
            cfg.os_max_cpu_pct_uncapped.clamp(5, 100),
        ),
    }
}

/// `"shaping: …"` reason clause for every lever tightened beyond `base`.
fn shaping_clause(base: (u8, u8, u8), shaped: (u8, u8, u8)) -> Option<String> {
    let mut parts = Vec::new();
    if shaped.0 > base.0 {
        parts.push(format!("EPP {}", shaped.0));
    }
    if shaped.1 == 0 && base.1 != 0 {
        parts.push("boost off".to_owned());
    }
    if shaped.2 < base.2 {
        parts.push(format!("max CPU {}%", shaped.2));
    }
    (!parts.is_empty()).then(|| format!("shaping: {}", parts.join(", ")))
}

/// The Auto-Mode state machine. See the module docs.
#[derive(Debug, Clone)]
pub struct AutoModeEngine {
    config: DaemonConfig,
    blend_t: f32,
    last_tick: Option<f64>,
    last_ac: Option<bool>,
    /// Last curve / shift the engine asked to be written, with timestamp.
    applied_curve: Option<(FanCurve, f64)>,
    applied_gpu_curve: Option<(FanCurve, f64)>,
    applied_shift: Option<(ShiftMode, f64)>,
    force_shift: bool,
    force_curve: bool,
    /// Like `force_curve`, for the GPU curve (cleared independently).
    force_gpu_curve: bool,
    /// Set by an explicit budget/mode/Auto change: on the next tick a lower
    /// `blend_t` target is applied at once instead of slewing down.
    snap_blend_down: bool,
    bag_guard: bool,
    high_load_since: Option<f64>,
    /// When the CPU first reached `emergency_temp_c` (cleared below it).
    emergency_since: Option<f64>,
    /// When the dGPU first reached `gpu_emergency_temp_c` (cleared below it
    /// or while the dGPU sleeps).
    gpu_emergency_since: Option<f64>,
    heat_since: Option<f64>,
    thermal_latched: bool,
    boost_latched: bool,
    /// When hardware throttling was first seen (cleared once it stops).
    throttle_since: Option<f64>,
    /// Recovery cooling is held until this time after throttling clears.
    throttle_cooldown_until: Option<f64>,
    /// Cooler Boost requested by sustained hardware throttling. Kept apart
    /// from `boost_latched`, whose temperature-based release would drop it
    /// at once (throttling can happen well below `emergency_temp_c`).
    throttle_boost_active: bool,
    active_override: Option<ActiveOverride>,
    hint: Option<(ContextHint, f64)>,
    clean_idle_since: Option<f64>,
    last_idle_sample: Option<f64>,
    idle_ema: Option<f32>,
    /// Shaping temperature EMA (°C), seeded on the first sample.
    temp_ema: Option<f32>,
    /// Recent `(now, ema)` samples for the EMA slope.
    ema_history: VecDeque<(f64, f32)>,
    /// Slewed clamshell / fast-charge offset added to `T_pred` (°C).
    env_offset_c: f32,
    /// Own clock of the shaping tracker, shared by [`Self::tick`] and
    /// [`Self::tick_os_power_fallback`] (never touches `last_tick`).
    thermal_last_tick: Option<f64>,
    ladder: ThermalLadderState,
}

fn rank(m: ShiftMode) -> u8 {
    match m {
        ShiftMode::MaxBattery => 0,
        ShiftMode::Silent => 1,
        ShiftMode::Balanced => 2,
        ShiftMode::HighPerformance => 3,
    }
}

fn budget_name(b: NoiseBudget) -> &'static str {
    match b {
        NoiseBudget::Quiet => "quiet",
        NoiseBudget::Balanced => "balanced",
        NoiseBudget::Uncapped => "uncapped",
    }
}

/// Elementwise "more protective" merge: lower thresholds, wider hysteresis,
/// higher speeds. The result is structurally valid if both inputs are.
fn more_protective(a: &FanCurve, b: &FanCurve) -> FanCurve {
    let up: [u8; 6] = std::array::from_fn(|i| a.up_thresholds[i].min(b.up_thresholds[i]));
    FanCurve {
        up_thresholds: up,
        down_deltas: std::array::from_fn(|i| {
            a.down_deltas[i].max(b.down_deltas[i]).min(up[i]).max(1)
        }),
        speeds: std::array::from_fn(|i| a.speeds[i].max(b.speeds[i])),
    }
}

fn curve_change_exceeds_deadband(a: &FanCurve, b: &FanCurve, speed_db: u8, temp_db: u8) -> bool {
    let speed = a
        .speeds
        .iter()
        .zip(&b.speeds)
        .map(|(x, y)| x.abs_diff(*y))
        .max()
        .unwrap_or(0);
    let temp = a
        .up_thresholds
        .iter()
        .zip(&b.up_thresholds)
        .chain(a.down_deltas.iter().zip(&b.down_deltas))
        .map(|(x, y)| x.abs_diff(*y))
        .max()
        .unwrap_or(0);
    speed >= speed_db || temp >= temp_db
}

/// Dwell / deadband / anchor-snap gate for one fan curve. Records `candidate`
/// in `applied` (and clears `force`) when a write is warranted.
/// `bypass_dwell` (emergency / throttle recovery) writes any change at once.
fn gate_curve_write(
    applied: &mut Option<(FanCurve, f64)>,
    force: &mut bool,
    candidate: FanCurve,
    (quiet, max): (&FanCurve, &FanCurve),
    now: f64,
    bypass_dwell: bool,
    cfg: &DaemonConfig,
) -> bool {
    let write = match *applied {
        None => true,
        Some((prev, _)) if prev == candidate => {
            *force = false;
            false
        }
        Some((prev, at)) => {
            if *force || bypass_dwell {
                true
            } else if now - at < cfg.min_curve_dwell_secs {
                false
            } else {
                // Landing exactly on an anchor always flushes residual drift.
                candidate == *quiet
                    || candidate == *max
                    || curve_change_exceeds_deadband(
                        &prev,
                        &candidate,
                        cfg.curve_speed_deadband,
                        cfg.curve_temp_deadband,
                    )
            }
        }
    };
    if write {
        *applied = Some((candidate, now));
        *force = false;
    }
    write
}

impl AutoModeEngine {
    /// Creates an engine. The config should already have passed
    /// [`DaemonConfig::validate`].
    pub fn new(config: DaemonConfig) -> Self {
        Self {
            config,
            blend_t: 0.0,
            last_tick: None,
            last_ac: None,
            applied_curve: None,
            applied_gpu_curve: None,
            applied_shift: None,
            force_shift: false,
            force_curve: false,
            force_gpu_curve: false,
            snap_blend_down: false,
            bag_guard: false,
            high_load_since: None,
            emergency_since: None,
            gpu_emergency_since: None,
            heat_since: None,
            thermal_latched: false,
            boost_latched: false,
            throttle_since: None,
            throttle_cooldown_until: None,
            throttle_boost_active: false,
            active_override: None,
            hint: None,
            clean_idle_since: None,
            last_idle_sample: None,
            idle_ema: None,
            temp_ema: None,
            ema_history: VecDeque::with_capacity(SHAPING_HISTORY_LEN),
            env_offset_c: 0.0,
            thermal_last_tick: None,
            ladder: ThermalLadderState::default(),
        }
    }

    pub fn config(&self) -> &DaemonConfig {
        &self.config
    }

    /// Hot-reload: swaps in `config` (already validated) atomically.
    ///
    /// Keeps the active override, context hint, learned `T_idle`, slew
    /// position, latches and dwell timestamps; forces the next tick to
    /// re-evaluate and write Shift and the fan curve under the new tuning
    /// (bypassing dwell once, since the user asked for the change).
    pub fn update_config(&mut self, config: DaemonConfig) {
        self.config = config;
        self.force_shift = true;
        self.force_curve = true;
        self.force_gpu_curve = true;
    }

    /// Current (slew-limited) blend factor.
    pub fn blend_t(&self) -> f32 {
        self.blend_t
    }

    /// The active manual override, if any.
    pub fn active_override(&self) -> Option<&OverrideSpec> {
        self.active_override.as_ref().map(|o| &o.spec)
    }

    /// Clean-window idle temperature EMA (°C), once at least one clean
    /// sample has been accepted.
    pub fn idle_baseline_c(&self) -> Option<f32> {
        self.idle_ema
    }

    /// Installs a manual override, replacing any previous one. Shift changes
    /// it implies bypass dwell. A budget or mode change lets a quieter fan
    /// curve take effect on the next tick (no slow down-slew, no curve dwell).
    pub fn set_override(&mut self, now_secs: f64, spec: OverrideSpec) {
        let expires_at = match spec.duration {
            OverrideDuration::ForSecs(s) => Some(now_secs + s as f64),
            OverrideDuration::UntilIdle | OverrideDuration::Indefinite => None,
        };
        if spec.budget.is_some() || spec.mode.is_some() {
            self.snap_blend_down = true;
            self.force_curve = true;
            self.force_gpu_curve = true;
        }
        self.active_override = Some(ActiveOverride {
            spec,
            expires_at,
            idle_since: None,
        });
        self.force_shift = true;
    }

    /// Cancels any override and returns to Auto mode. A quieter Auto fan
    /// curve takes effect on the next tick (no slow down-slew, no curve dwell).
    pub fn clear_override(&mut self) {
        if self.active_override.take().is_some() {
            self.force_shift = true;
        }
        self.snap_blend_down = true;
        self.force_curve = true;
        self.force_gpu_curve = true;
    }

    /// Accepts an advisory hint valid for `hint.ttl_secs` from `now_secs`.
    /// Replaces any previous hint.
    pub fn push_context_hint(&mut self, now_secs: f64, hint: ContextHint) {
        let expires = now_secs + hint.ttl_secs as f64;
        self.hint = Some((hint, expires));
    }

    /// Advances the state machine to `now_secs` with a fresh sample.
    pub fn tick(&mut self, now_secs: f64, s: &SystemSignals) -> PolicyDecision {
        let now = now_secs;
        let cfg = self.config.clone();
        let mut reasons: Vec<String> = Vec::new();

        let dt = self
            .last_tick
            .map_or(0.0, |prev| (now - prev).clamp(0.0, MAX_TICK_DT_SECS));
        self.last_tick = Some(now);

        // --- Power-source transitions ------------------------------------
        if self.last_ac.is_some_and(|prev| prev != s.ac_online) {
            self.force_shift = true;
            reasons.push(format!(
                "power source changed to {}",
                if s.ac_online { "AC" } else { "battery" }
            ));
        }
        self.last_ac = Some(s.ac_online);

        // --- Override / hint expiry --------------------------------------
        self.expire_override(now, s, &mut reasons);
        if self.hint.as_ref().is_some_and(|(_, exp)| now >= *exp) {
            self.hint = None;
            reasons.push("context hint expired".into());
        }
        let override_budget = self.active_override.as_ref().and_then(|o| o.spec.budget);
        let hint_budget = self.hint.as_ref().and_then(|(h, _)| h.budget_override);
        let budget = override_budget
            .or(hint_budget)
            .unwrap_or(cfg.default_noise_budget);
        reasons.insert(
            0,
            format!(
                "budget={}{}",
                budget_name(budget),
                if override_budget.is_some() {
                    " (override)"
                } else if hint_budget.is_some() {
                    " (context hint)"
                } else {
                    ""
                }
            ),
        );

        // --- Trackers -----------------------------------------------------
        let temp = s.cpu_temp_c;
        let temp_f = f32::from(temp);
        if s.cpu_util_pct >= cfg.high_load_cpu_pct {
            self.high_load_since.get_or_insert(now);
        } else {
            self.high_load_since = None;
        }
        let sustained_secs = self.high_load_since.map_or(0.0, |t| now - t);

        if temp >= cfg.high_perf_temp_ceil_c {
            self.thermal_latched = true;
        } else if temp <= cfg.high_perf_temp_rearm_c {
            self.thermal_latched = false;
        }

        self.update_idle_baseline(now, s);

        // Brief turbo spikes past `emergency_temp_c` are normal on Tiger
        // Lake; only a sustained excursion (or `critical_temp_c`) counts.
        if temp >= cfg.emergency_temp_c {
            self.emergency_since.get_or_insert(now);
        } else {
            self.emergency_since = None;
        }
        let cpu_emergency = temp >= cfg.critical_temp_c
            || (temp >= cfg.emergency_temp_c
                && self
                    .emergency_since
                    .is_some_and(|t| now - t >= cfg.emergency_sustain_secs));
        // The dGPU gets the same sustain filter; a sleeping dGPU (`None`)
        // never counts.
        let gpu_temp = s.gpu_temp_c;
        if gpu_temp.is_some_and(|gt| gt >= cfg.gpu_emergency_temp_c) {
            self.gpu_emergency_since.get_or_insert(now);
        } else {
            self.gpu_emergency_since = None;
        }
        let gpu_critical = gpu_temp.is_some_and(|gt| gt >= cfg.gpu_critical_temp_c);
        let gpu_emergency = gpu_critical
            || self
                .gpu_emergency_since
                .is_some_and(|t| now - t >= cfg.emergency_sustain_secs);
        let emergency = cpu_emergency || gpu_emergency;
        // CPU pressure drives Shift capping; the fan blend follows whichever
        // of CPU / GPU is under more pressure.
        let pressure = self.pressure(temp_f);
        let gpu_pressure = gpu_temp.map_or(0.0, |t| {
            ((f32::from(t) - GPU_PRESSURE_FLOOR_C) / (GPU_PRESSURE_CEIL_C - GPU_PRESSURE_FLOOR_C))
                .clamp(0.0, 1.0)
        });
        let effective_pressure = pressure.max(gpu_pressure);
        if pressure >= BALANCED_HEAT_P {
            self.heat_since.get_or_insert(now);
        } else {
            self.heat_since = None;
        }
        let heat_secs = self.heat_since.map_or(0.0, |t| now - t);

        let bag = !s.lid_open && !s.display_on && !s.ac_online;
        if bag != self.bag_guard {
            self.bag_guard = bag;
            self.force_shift = true;
            self.force_curve = true;
            self.force_gpu_curve = true;
        }

        // --- Smooth predictive thermal shaping ------------------------------
        // Hard limits (thermal latch, emergency, critical) stay on the raw
        // temperature; the environment offset never feeds `pressure` /
        // `blend_t` (the clamshell floor and fast-charge bias cover fans).
        let docked = !s.lid_open && s.display_on && !bag;
        let fast_charging = s.ac_online && s.charge_rate_mw >= cfg.fast_charge_mw_threshold;
        let track = self.update_thermal_track(now, temp_f, docked, fast_charging);
        self.update_thermal_ladder(now, temp_f, track, budget, true);

        if cpu_emergency {
            reasons.push(format!("EMERGENCY {temp}°C >= {}°C", cfg.emergency_temp_c));
        } else if let Some(since) = self.emergency_since {
            reasons.push(format!(
                "hot {temp}°C for {:.0}s (emergency after {:.0}s)",
                now - since,
                cfg.emergency_sustain_secs
            ));
        }
        if let Some(gt) = gpu_temp {
            if gpu_emergency {
                reasons.push(format!(
                    "GPU EMERGENCY {gt}°C >= {}°C",
                    cfg.gpu_emergency_temp_c
                ));
            } else if let Some(since) = self.gpu_emergency_since {
                reasons.push(format!(
                    "GPU hot {gt}°C for {:.0}s (emergency after {:.0}s)",
                    now - since,
                    cfg.emergency_sustain_secs
                ));
            }
        }

        // --- Hardware throttle recovery -------------------------------------
        // Stage 1 (immediately, held for `throttle_cooldown_secs` after the
        // throttle clears): max-anchor fans, Shift cap, OS turbo off.
        // Stage 2 (sustained throttling): Cooler Boost, also held through the
        // cooldown once engaged.
        if !cfg.throttle_recovery_enabled {
            self.throttle_since = None;
            self.throttle_cooldown_until = None;
            self.throttle_boost_active = false;
        }
        let throttled_active = cfg.throttle_recovery_enabled && s.cpu_throttled;
        let throttle_tail = cfg.throttle_recovery_enabled
            && !throttled_active
            && self.throttle_cooldown_until.is_some_and(|u| now < u);
        let throttle_recovery = throttled_active || throttle_tail;
        if throttled_active {
            self.throttle_since.get_or_insert(now);
            self.throttle_cooldown_until = Some(now + cfg.throttle_cooldown_secs);
        } else if !throttle_tail {
            // Only a fully expired cooldown resets the episode: a brief DPTF
            // flicker must neither restart the sustain timer nor flap Cooler
            // Boost.
            self.throttle_since = None;
            self.throttle_cooldown_until = None;
        }
        let throttle_sustain = if budget == NoiseBudget::Quiet {
            cfg.throttle_boost_sustain_secs * 2.0
        } else {
            cfg.throttle_boost_sustain_secs
        };
        // Engages only while actually throttled; once engaged, Cooler Boost
        // holds through the cooldown tail (no flapping on a DPTF flicker) and
        // clears automatically when the tail expires.
        self.throttle_boost_active = if throttled_active {
            self.throttle_since
                .is_some_and(|t| now - t >= throttle_sustain)
        } else {
            throttle_tail && self.throttle_boost_active
        };
        if throttled_active {
            reasons.push("hw throttle: recovery cooling".into());
        } else if throttle_tail {
            reasons.push("hw throttle cooldown: holding cooling".into());
        }

        // --- blend_t target + slew -----------------------------------------
        let blend_target = |p: f32| -> f32 {
            match budget {
                NoiseBudget::Quiet => (p - QUIET_BLEND_START_P) / (1.0 - QUIET_BLEND_START_P),
                NoiseBudget::Balanced => {
                    (p - BALANCED_BLEND_START_P) / (1.0 - BALANCED_BLEND_START_P)
                        * BALANCED_MAX_BLEND
                }
                NoiseBudget::Uncapped => p * UNCAPPED_BLEND_GAIN,
            }
            .clamp(
                0.0,
                if budget == NoiseBudget::Balanced {
                    BALANCED_MAX_BLEND
                } else {
                    1.0
                },
            )
        };
        let cpu_target = blend_target(pressure);
        let mut target = blend_target(effective_pressure);
        if target > cpu_target {
            reasons.push(format!(
                "GPU {}°C drives fan blend (gpu pressure {gpu_pressure:.2} > cpu {pressure:.2})",
                gpu_temp.unwrap_or(0)
            ));
        }
        if fast_charging {
            target = (target + cfg.fast_charge_cool_bias).min(1.0);
            reasons.push("fast charging: cooling bias".into());
        }
        // Quiet's ceiling holds even with the fast-charge bias; only a
        // sustained emergency lifts it.
        if budget == NoiseBudget::Quiet && !emergency {
            target = target.min(cfg.quiet_max_blend_t);
        }
        // Docked clamshell: the closed lid chokes the keyboard-deck intake,
        // so keep steady airflow. Applied after Quiet's ceiling on purpose.
        let clamshell = !s.lid_open && s.display_on && !bag && cfg.clamshell_cool_bias > 0.0;
        let clamshell_floor = if clamshell {
            cfg.clamshell_cool_bias.clamp(0.0, 1.0)
        } else {
            0.0
        };
        if target < clamshell_floor {
            target = clamshell_floor;
            reasons.push("clamshell: cooling floor".into());
        }
        let rpm_cap = match budget {
            NoiseBudget::Quiet => Some(cfg.quiet_max_rpm),
            NoiseBudget::Balanced => Some(cfg.balanced_max_rpm),
            NoiseBudget::Uncapped => None,
        };
        if let Some(cap) = rpm_cap {
            // The loudest fan counts; the clamp yields to cooling once
            // either chip runs hot.
            let rpm = s.fan_rpm.max(s.gpu_fan_rpm.unwrap_or(0));
            if rpm > cap
                && temp < cfg.high_perf_temp_ceil_c
                && gpu_temp.is_none_or(|gt| gt < cfg.gpu_emergency_temp_c)
                && !emergency
                && !throttle_recovery
            {
                // Never below the clamshell floor.
                target = if clamshell {
                    target.min(clamshell_floor)
                } else {
                    0.0
                };
                reasons.push(format!("soft rpm clamp ({rpm} > {cap} rpm)"));
            }
        }
        let mut shaping_snap = false;
        if emergency || throttle_recovery {
            self.blend_t = 1.0;
        } else if self.snap_blend_down && target < self.blend_t {
            // The user explicitly asked for a quieter budget / Auto: honour
            // it now rather than over the ~5-minute down-slew.
            self.blend_t = target;
            reasons.push("explicit change: fan blend snapped down".into());
        } else {
            let shaping = cfg.thermal_shaping_enabled && !self.snap_blend_down;
            // Slope-gated: a steady temperature (slope 0) keeps the exact
            // configured slew, and the EMA filters short spikes so they
            // rarely reach the snap point.
            let mut up_per_min = cfg.slew_up_per_min;
            if shaping && track.slope > 0.0 && track.ema >= SHAPING_SLEW_EMA_C {
                up_per_min *= 1.0 + SHAPING_SLEW_GAIN * track.slope.clamp(0.0, 1.0);
            }
            if shaping
                && track.t_pred() >= SHAPING_SNAP_TPRED_C
                && track.slope >= SHAPING_SNAP_SLOPE
                && target > self.blend_t
            {
                // A real sustained ramp: airflow now, before it overshoots.
                self.blend_t = target;
                shaping_snap = true;
                reasons.push(format!(
                    "shaping: fan blend snapped up (T_pred {:.0}°C, +{:.1}°C/s)",
                    track.t_pred(),
                    track.slope
                ));
            } else {
                let up = up_per_min * (dt / 60.0) as f32;
                let down = cfg.slew_down_per_min * (dt / 60.0) as f32;
                self.blend_t =
                    (self.blend_t + (target - self.blend_t).clamp(-down, up)).clamp(0.0, 1.0);
            }
        }
        self.snap_blend_down = false;

        // --- Candidate curve ----------------------------------------------
        let mut candidate = cfg.blended_curve(self.blend_t);
        let mut gpu_candidate = cfg.blended_gpu_curve(self.blend_t);
        if bag {
            candidate = more_protective(&candidate, &cfg.safe_fallback_curve);
            gpu_candidate =
                more_protective(&gpu_candidate, &cfg.effective_gpu_safe_fallback_curve());
        }

        // --- Shift target ---------------------------------------------------
        let away_boost = cfg.away_boost_enabled
            && s.presence == PresenceState::Away
            && s.ac_online
            && s.lid_open;
        let override_mode = self.active_override.as_ref().and_then(|o| o.spec.mode);
        let mut protective = false;
        let shift_target = if bag {
            protective = true;
            reasons.push("bag guard: lid closed, display off, on battery".into());
            ShiftMode::MaxBattery
        } else if let Some(mode) = override_mode {
            reasons.push("shift override".into());
            if (emergency || throttle_recovery) && rank(mode) > rank(ShiftMode::Balanced) {
                protective = true;
                reasons.push(if emergency {
                    "emergency caps override at balanced".into()
                } else {
                    "hw throttle caps override at balanced".into()
                });
                ShiftMode::Balanced
            } else {
                mode
            }
        } else {
            let mut t = if s.cpu_util_pct >= cfg.high_load_cpu_pct {
                if !s.ac_online {
                    ShiftMode::Balanced
                } else if self.thermal_latched && budget != NoiseBudget::Uncapped {
                    protective = true;
                    reasons.push("thermal ceiling: high performance blocked".into());
                    ShiftMode::Balanced
                } else if sustained_secs >= cfg.sustained_burst_secs
                    && budget != NoiseBudget::Uncapped
                    && !away_boost
                {
                    protective = true;
                    reasons.push(format!("sustained load {sustained_secs:.0}s: stepped down"));
                    ShiftMode::Balanced
                } else {
                    reasons.push(
                        if away_boost && sustained_secs >= cfg.sustained_burst_secs {
                            "away boost".into()
                        } else {
                            "burst".into()
                        },
                    );
                    ShiftMode::HighPerformance
                }
            } else if budget == NoiseBudget::Quiet && s.cpu_util_pct < cfg.low_load_cpu_pct {
                ShiftMode::Silent
            } else {
                ShiftMode::Balanced
            };
            let mut cap = |t: &mut ShiftMode, c: ShiftMode, why: &str| {
                if rank(*t) > rank(c) {
                    *t = c;
                    protective = true;
                    reasons.push(why.to_owned());
                }
            };
            // No 45 s High Performance burst under a closed lid: the choked
            // intake turns it straight into a throttle.
            if cfg.thermal_shaping_enabled
                && docked
                && budget != NoiseBudget::Uncapped
                && !emergency
                && !throttle_recovery
            {
                cap(
                    &mut t,
                    ShiftMode::Balanced,
                    "clamshell: high performance capped",
                );
            }
            match budget {
                NoiseBudget::Quiet => {
                    if cfg.quiet_allow_max_battery && pressure >= QUIET_CAP_MAX_BATTERY_P {
                        cap(
                            &mut t,
                            ShiftMode::MaxBattery,
                            "quiet: high heat — shift cut to max battery",
                        );
                    } else if pressure >= QUIET_CAP_SILENT_P {
                        cap(&mut t, ShiftMode::Silent, "quiet: shift cut to silent");
                    } else if pressure >= QUIET_CAP_BALANCED_P {
                        cap(&mut t, ShiftMode::Balanced, "quiet: shift cut to balanced");
                    }
                }
                NoiseBudget::Balanced => {
                    if heat_secs >= cfg.sustained_burst_secs {
                        if pressure >= BALANCED_SEVERE_P {
                            cap(
                                &mut t,
                                ShiftMode::Silent,
                                "sustained severe heat: shift cut to silent",
                            );
                        } else {
                            cap(
                                &mut t,
                                ShiftMode::Balanced,
                                "sustained heat: shift cut to balanced",
                            );
                        }
                    }
                    // Only ever set while shaping is enabled.
                    if self.ladder.shift_cut_silent {
                        cap(&mut t, ShiftMode::Silent, "shaping: shift cut to silent");
                    }
                }
                NoiseBudget::Uncapped => {}
            }
            if emergency {
                let c = if budget == NoiseBudget::Quiet && cfg.quiet_allow_max_battery {
                    ShiftMode::MaxBattery
                } else if budget == NoiseBudget::Uncapped {
                    ShiftMode::Balanced
                } else {
                    ShiftMode::Silent
                };
                cap(&mut t, c, "emergency: shift cut");
            }
            if throttle_recovery {
                let c = if budget == NoiseBudget::Quiet {
                    ShiftMode::Silent
                } else {
                    ShiftMode::Balanced
                };
                cap(&mut t, c, "hw throttle: shift capped");
            }
            if !s.ac_online {
                if s.battery_pct <= cfg.low_battery_pct {
                    cap(&mut t, ShiftMode::MaxBattery, "low battery");
                } else if s.battery_pct <= cfg.mid_battery_pct {
                    cap(&mut t, ShiftMode::Silent, "battery below mid threshold");
                } else {
                    cap(&mut t, ShiftMode::Balanced, "on battery");
                }
            }
            t
        };

        // --- Cooler Boost -----------------------------------------------------
        if emergency
            && (budget == NoiseBudget::Uncapped
                || bag
                || temp >= cfg.critical_temp_c
                || gpu_critical)
        {
            self.boost_latched = true;
        } else if temp <= cfg.emergency_temp_c.saturating_sub(COOLER_BOOST_RELEASE_C)
            && gpu_temp.is_none_or(|gt| {
                gt <= cfg
                    .gpu_emergency_temp_c
                    .saturating_sub(COOLER_BOOST_RELEASE_C)
            })
        {
            // Both chips must have cooled: a hot dGPU with a cool CPU must
            // not flap the latch off.
            self.boost_latched = false;
        }
        let mut cooler_boost = self.boost_latched || self.throttle_boost_active;
        if let Some(v) = self
            .active_override
            .as_ref()
            .and_then(|o| o.spec.cooler_boost)
        {
            cooler_boost = v;
        }
        if self.throttle_boost_active && cooler_boost {
            reasons.push(if throttled_active {
                "hw throttle: Cooler Boost active".into()
            } else {
                "hw throttle cooldown: holding Cooler Boost".into()
            });
        }
        if temp >= cfg.critical_temp_c || gpu_critical {
            cooler_boost = true;
        }

        // --- Shift write gating -------------------------------------------
        let should_write_shift = match self.applied_shift {
            None => true,
            Some((prev, _)) if prev == shift_target => {
                self.force_shift = false;
                false
            }
            Some((prev, at)) => {
                // Forced: power-source change, bag guard transition, override
                // set/clear/active, emergency. Protective step-downs are
                // "fast to protect"; everything else is "slow to relax".
                let forced = self.force_shift || emergency || override_mode.is_some();
                let protective_step_down = protective && rank(shift_target) < rank(prev);
                if forced || protective_step_down {
                    true
                } else if now - at < cfg.min_shift_dwell_secs {
                    reasons.push("shift change deferred (dwell)".into());
                    false
                } else if s.cpu_util_pct >= cfg.high_load_cpu_pct && rank(shift_target) < rank(prev)
                {
                    // Only *relaxing* is held off mid-burst. Stepping up (e.g.
                    // Silent -> Balanced under sustained load) must never be
                    // deferred here, or a high-load machine deadlocks in a
                    // low Shift mode for as long as the load lasts.
                    reasons.push("shift change deferred (mid-burst)".into());
                    false
                } else {
                    true
                }
            }
        };
        if should_write_shift {
            self.applied_shift = Some((shift_target, now));
            self.force_shift = false;
        }

        // --- Curve write gating -------------------------------------------
        let bypass_curve_dwell = emergency || throttle_recovery || shaping_snap;
        let should_write_curve = gate_curve_write(
            &mut self.applied_curve,
            &mut self.force_curve,
            candidate,
            (&cfg.quiet_anchor, &cfg.max_anchor),
            now,
            bypass_curve_dwell,
            &cfg,
        );
        let should_write_gpu_curve = gate_curve_write(
            &mut self.applied_gpu_curve,
            &mut self.force_gpu_curve,
            gpu_candidate,
            (
                &cfg.effective_gpu_quiet_anchor(),
                &cfg.effective_gpu_max_anchor(),
            ),
            now,
            bypass_curve_dwell,
            &cfg,
        );

        let os_power_hint = if bag {
            Some(BAG_GUARD_HINT)
        } else {
            self.os_power_hint(budget, docked, emergency || throttle_recovery, &mut reasons)
        };

        let override_remaining_secs = self
            .active_override
            .as_ref()
            .and_then(|o| o.expires_at)
            .map(|e| (e - now).max(0.0).ceil() as u64);

        PolicyDecision {
            shift_mode: self.applied_shift.map_or(shift_target, |(m, _)| m),
            curve: self.applied_curve.map_or(candidate, |(c, _)| c),
            blend_t: self.blend_t,
            cooler_boost,
            should_write_curve,
            should_write_shift,
            gpu_curve: self.applied_gpu_curve.map_or(gpu_candidate, |(c, _)| c),
            should_write_gpu_curve,
            effective_budget: budget,
            override_remaining_secs,
            os_power_hint,
            bag_guard: bag,
            emergency,
            reason: reasons.join("; "),
        }
    }

    /// Zero-EC fallback for when telemetry is unavailable but an OS-side
    /// temperature estimate is (e.g. ACPI thermal zone via PDH): advances
    /// only the shaping tracker (EMA, slope, environment offset) and ladder,
    /// and returns the merged OS power hint. Never touches the fan blend,
    /// curve / Shift write state or [`Self::tick`]'s clock.
    ///
    /// Honours `os_power_hints_enabled` / `thermal_shaping_enabled` exactly
    /// like [`Self::tick`]; `cpu_throttled` (with throttle recovery enabled)
    /// or a critical temperature forces Turbo Boost off.
    #[allow(clippy::too_many_arguments)]
    pub fn tick_os_power_fallback(
        &mut self,
        now_secs: f64,
        temp_c: u8,
        budget: NoiseBudget,
        lid_open: bool,
        display_on: bool,
        ac_online: bool,
        charge_rate_mw: i32,
        cpu_throttled: bool,
    ) -> Option<OsPowerHint> {
        let bag = !lid_open && !display_on && !ac_online;
        let docked = !lid_open && display_on && !bag;
        let fast_charging = ac_online && charge_rate_mw >= self.config.fast_charge_mw_threshold;
        let temp_f = f32::from(temp_c);
        let track = self.update_thermal_track(now_secs, temp_f, docked, fast_charging);
        // Tighten-only: an imprecise thermal-zone reading must never loosen
        // an active OS power cap before EC telemetry returns.
        self.update_thermal_ladder(now_secs, temp_f, track, budget, false);
        if bag {
            return Some(BAG_GUARD_HINT);
        }
        let protect = (cpu_throttled && self.config.throttle_recovery_enabled)
            || temp_c >= self.config.critical_temp_c;
        self.os_power_hint(budget, docked, protect, &mut Vec::new())
    }

    /// Advances the shaping tracker to `now` on its own clock: time-based
    /// EMA (`τ = 6 s`), EMA slope against the newest sample ≥ 4 s old, and the
    /// slewed environment offset. A resume-sized gap (or time going
    /// backwards) re-seeds the EMA and clears the slope history.
    fn update_thermal_track(
        &mut self,
        now: f64,
        temp_f: f32,
        docked: bool,
        fast_charging: bool,
    ) -> ThermalTrack {
        let first = self.thermal_last_tick.is_none();
        let dt = self
            .thermal_last_tick
            .map_or(0.0, |prev| (now - prev).clamp(0.0, MAX_TICK_DT_SECS));
        self.thermal_last_tick = Some(now);

        let reseed =
            dt >= MAX_TICK_DT_SECS || self.ema_history.back().is_some_and(|&(t, _)| now < t);
        let ema = match self.temp_ema {
            Some(e) if !reseed => {
                let alpha = 1.0 - (-dt / SHAPING_EMA_TAU_SECS).exp();
                e + alpha as f32 * (temp_f - e)
            }
            _ => {
                self.ema_history.clear();
                temp_f
            }
        };
        self.temp_ema = Some(ema);
        let slope = self
            .ema_history
            .iter()
            .rev()
            .find(|&&(t, _)| now - t >= SHAPING_SLOPE_MIN_SPAN_SECS)
            .map_or(0.0, |&(t, old)| {
                ((ema - old) / (now - t) as f32).clamp(0.0, SHAPING_SLOPE_MAX)
            });
        if self.ema_history.back().is_none_or(|&(t, _)| now > t) {
            if self.ema_history.len() >= SHAPING_HISTORY_LEN {
                self.ema_history.pop_front();
            }
            self.ema_history.push_back((now, ema));
        }

        let mut target_env: f32 = 0.0;
        if docked {
            target_env += SHAPING_ENV_CLAMSHELL_C;
        }
        if fast_charging {
            target_env += SHAPING_ENV_FAST_CHARGE_C;
        }
        let target_env = target_env.clamp(0.0, SHAPING_ENV_MAX_C);
        self.env_offset_c = if first {
            target_env
        } else {
            let step = SHAPING_ENV_SLEW_C_PER_SEC * dt as f32;
            self.env_offset_c + (target_env - self.env_offset_c).clamp(-step, step)
        };

        ThermalTrack {
            ema,
            slope,
            env_offset: self.env_offset_c,
        }
    }

    /// Steps the shaping ladder: tightens on `T_eff = max(temp, T_pred)`,
    /// relaxes on `T_rel = max(temp, ema + env_offset)`. Disabled shaping
    /// resets it to the user's baselines.
    fn update_thermal_ladder(
        &mut self,
        now: f64,
        temp_f: f32,
        track: ThermalTrack,
        budget: NoiseBudget,
        allow_relax: bool,
    ) {
        if !self.config.thermal_shaping_enabled {
            self.ladder = ThermalLadderState::default();
            return;
        }
        let t_eff = temp_f.max(track.t_pred());
        let t_rel = temp_f.max(track.ema + track.env_offset);
        self.ladder.update(now, t_eff, t_rel, budget, allow_relax);
    }

    /// OS power levers `(epp, boost_mode, max_cpu)`: the user's baselines
    /// for `budget`, tightened (never loosened) by the shaping ladder.
    fn shaped_os_levers(&self, budget: NoiseBudget, docked: bool) -> (u8, u8, u8) {
        let base = base_os_levers(&self.config, budget);
        if !self.config.thermal_shaping_enabled {
            return base;
        }
        let (base_epp, base_boost, base_max_cpu) = base;
        let ladder_epp = match self.ladder.stage_epp {
            1 => 70,
            2 => 85,
            3 => 100,
            // Docked clamshell: lean slightly efficient even when cool.
            _ if docked && budget == NoiseBudget::Balanced => 60,
            _ => 0,
        };
        let ladder_max_cpu = match self.ladder.throttle_step {
            1 => 90,
            2 => 80,
            3 => 70,
            _ => 100,
        };
        let boost_mode = if base_boost == 0 || self.ladder.boost_cut {
            0
        } else {
            base_boost
        };
        (
            base_epp.max(ladder_epp).min(100),
            boost_mode,
            base_max_cpu.min(ladder_max_cpu).clamp(5, 100),
        )
    }

    /// OS power hint outside Bag Guard. `protect` (emergency / throttle
    /// recovery) forces Turbo Boost off; with shaping and OS power hints
    /// both enabled the hint is always complete, so no earlier Max CPU cap
    /// is left stranded.
    fn os_power_hint(
        &self,
        budget: NoiseBudget,
        docked: bool,
        protect: bool,
        reasons: &mut Vec<String>,
    ) -> Option<OsPowerHint> {
        let cfg = &self.config;
        let shaping = cfg.os_power_hints_enabled && cfg.thermal_shaping_enabled;
        if protect && !shaping {
            // Turbo off so the CPU can't spike straight back into the
            // throttle; `max_cpu_pct` is left alone.
            return Some(OsPowerHint {
                epp_percent: None,
                boost_enabled: Some(false),
                boost_mode: Some(0),
                max_cpu_pct: None,
            });
        }
        if !cfg.os_power_hints_enabled {
            return None;
        }
        let (epp, boost_mode, max_cpu) = self.shaped_os_levers(budget, docked);
        if shaping {
            let base = base_os_levers(cfg, budget);
            reasons.extend(shaping_clause(base, (epp, boost_mode, max_cpu)));
        }
        let boost_mode = if protect { 0 } else { boost_mode };
        Some(OsPowerHint {
            epp_percent: Some(epp),
            boost_enabled: Some(boost_mode != 0),
            boost_mode: Some(boost_mode),
            max_cpu_pct: Some(max_cpu),
        })
    }

    fn expire_override(&mut self, now: f64, s: &SystemSignals, reasons: &mut Vec<String>) {
        let low = self.config.low_load_cpu_pct;
        let settle = self.config.until_idle_settle_secs;
        let Some(ov) = self.active_override.as_mut() else {
            return;
        };
        let expired = match ov.spec.duration {
            OverrideDuration::ForSecs(_) => ov.expires_at.is_some_and(|e| now >= e),
            OverrideDuration::UntilIdle => {
                if s.cpu_util_pct < low {
                    let since = *ov.idle_since.get_or_insert(now);
                    now - since >= settle
                } else {
                    ov.idle_since = None;
                    false
                }
            }
            OverrideDuration::Indefinite => false,
        };
        if expired {
            self.active_override = None;
            self.force_shift = true;
            reasons.push("override expired: back to auto".into());
        }
    }

    /// Clean-window `T_idle` EMA. Accepts a sample only after
    /// `idle_clean_window_secs` of uninterrupted: low CPU, lid open, no fast
    /// charging, and temperature at or below `idle_baseline_max_c`.
    fn update_idle_baseline(&mut self, now: f64, s: &SystemSignals) {
        let cfg = &self.config;
        let temp = f32::from(s.cpu_temp_c);
        let clean = s.cpu_util_pct < IDLE_UTIL_PCT
            && s.lid_open
            && s.charge_rate_mw < cfg.fast_charge_mw_threshold
            && temp <= cfg.idle_baseline_max_c;
        if !clean {
            self.clean_idle_since = None;
            return;
        }
        let since = *self.clean_idle_since.get_or_insert(now);
        if now - since < cfg.idle_clean_window_secs {
            return;
        }
        if self
            .last_idle_sample
            .is_none_or(|t| now - t >= IDLE_SAMPLE_INTERVAL_SECS)
        {
            self.idle_ema = Some(match self.idle_ema {
                Some(e) => e + IDLE_EMA_ALPHA * (temp - e),
                None => temp,
            });
            self.last_idle_sample = Some(now);
        }
    }

    /// Thermal pressure: 0 at the floor, 1 at `high_perf_temp_ceil_c`
    /// (unclamped above). The floor is `idle_baseline_max_c`, softly biased
    /// by the learned `T_idle` (`T_idle + 8`, kept within
    /// `[idle_baseline_max_c - 8, idle_baseline_max_c]`).
    fn pressure(&self, temp_c: f32) -> f32 {
        let max = self.config.idle_baseline_max_c;
        let floor = self
            .idle_ema
            .map_or(max, |b| (b + 8.0).clamp(max - 8.0, max));
        let ceil = f32::from(self.config.high_perf_temp_ceil_c);
        ((temp_c - floor) / (ceil - floor).max(1.0)).max(0.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sig() -> SystemSignals {
        SystemSignals {
            cpu_temp_c: 50,
            fan_rpm: 2000,
            cpu_util_pct: 5.0,
            ac_online: true,
            battery_pct: 80,
            charge_rate_mw: 0,
            presence: PresenceState::Active,
            lid_open: true,
            display_on: true,
            gpu_temp_c: None,
            gpu_fan_rpm: None,
            cpu_throttled: false,
        }
    }

    fn engine() -> AutoModeEngine {
        AutoModeEngine::new(DaemonConfig::default())
    }

    fn engine_with(f: impl FnOnce(&mut DaemonConfig)) -> AutoModeEngine {
        let mut c = DaemonConfig::default();
        f(&mut c);
        c.validate(&crate::board::BoardProfile::ms_14c4()).unwrap();
        AutoModeEngine::new(c)
    }

    fn budget(b: NoiseBudget) -> AutoModeEngine {
        engine_with(|c| c.default_noise_budget = b)
    }

    /// Ticks every `step` seconds over `[from, to]`, returning every decision.
    fn run(
        e: &mut AutoModeEngine,
        from: f64,
        to: f64,
        step: f64,
        s: &SystemSignals,
    ) -> Vec<(f64, PolicyDecision)> {
        let mut out = Vec::new();
        let mut t = from;
        while t <= to + 1e-9 {
            out.push((t, e.tick(t, s)));
            t += step;
        }
        out
    }

    fn last(
        e: &mut AutoModeEngine,
        from: f64,
        to: f64,
        step: f64,
        s: &SystemSignals,
    ) -> PolicyDecision {
        run(e, from, to, step, s).pop().unwrap().1
    }

    fn spec(duration: OverrideDuration) -> OverrideSpec {
        OverrideSpec {
            mode: None,
            budget: None,
            cooler_boost: None,
            duration,
        }
    }

    // --- Anchor interpolation --------------------------------------------

    #[test]
    fn first_tick_writes_quiet_anchor_and_shift() {
        let mut e = engine();
        let d = e.tick(0.0, &sig());
        assert!(d.should_write_curve && d.should_write_shift);
        assert_eq!(d.blend_t, 0.0);
        assert_eq!(d.curve, e.config().quiet_anchor);
        assert_eq!(d.shift_mode, ShiftMode::Balanced);
        assert_eq!(d.effective_budget, NoiseBudget::Balanced);
        assert!(!d.cooler_boost && !d.bag_guard && !d.emergency);
        assert_eq!(d.os_power_hint, None);
    }

    #[test]
    fn engine_curves_match_anchor_interpolation() {
        // Drive to blend 1.0 (Uncapped, hot) and check the max anchor is
        // reached exactly; low-end hysteresis never narrows below the floor.
        let mut e = budget(NoiseBudget::Uncapped);
        let s = SystemSignals {
            cpu_temp_c: 90,
            ..sig()
        };
        let mut written = Vec::new();
        for (_, d) in run(&mut e, 0.0, 600.0, 1.0, &s) {
            assert!(d.curve.down_deltas[0] >= e.config().min_low_hysteresis_c);
            if d.should_write_curve {
                // A written curve is exactly the anchor blend at this blend_t.
                assert_eq!(d.curve, e.config().blended_curve(d.blend_t));
                written.push(d.curve);
            }
        }
        assert_eq!(e.blend_t(), 1.0);
        assert_eq!(*written.last().unwrap(), e.config().max_anchor);
        assert_eq!(written[0], e.config().quiet_anchor);
    }

    // --- Slew + dwell ----------------------------------------------------

    #[test]
    fn slew_limits_up_and_down_asymmetrically() {
        let mut e = budget(NoiseBudget::Uncapped);
        let hot = SystemSignals {
            cpu_temp_c: 90,
            ..sig()
        };
        last(&mut e, 0.0, 60.0, 1.0, &hot);
        assert!((e.blend_t() - 0.30).abs() < 0.01, "up: {}", e.blend_t());
        let cool = SystemSignals {
            cpu_temp_c: 45,
            ..sig()
        };
        last(&mut e, 61.0, 120.0, 1.0, &cool);
        // 60 s at 0.20/min → ~0.10.
        assert!((e.blend_t() - 0.10).abs() < 0.01, "down: {}", e.blend_t());
    }

    #[test]
    fn huge_time_gaps_are_capped() {
        let mut e = budget(NoiseBudget::Uncapped);
        let hot = SystemSignals {
            cpu_temp_c: 90,
            ..sig()
        };
        e.tick(0.0, &hot);
        e.tick(10_000.0, &hot);
        assert!(e.blend_t() <= 0.30 * MAX_TICK_DT_SECS as f32 / 60.0 + 1e-6);
        // Time going backwards is a no-op step.
        let b = e.blend_t();
        e.tick(5.0, &hot);
        assert_eq!(e.blend_t(), b);
    }

    #[test]
    fn emergency_bypasses_slew_and_dwell() {
        let mut e = budget(NoiseBudget::Uncapped);
        e.tick(0.0, &sig());
        let hot = SystemSignals {
            cpu_temp_c: 92,
            ..sig()
        };
        assert!(!e.tick(1.0, &hot).emergency);
        let d = e.tick(7.0, &hot);
        assert!(d.emergency);
        assert_eq!(d.blend_t, 1.0);
        assert!(d.should_write_curve);
        assert_eq!(d.curve, e.config().max_anchor);
        assert!(d.cooler_boost, "uncapped boosts at emergency");
        assert!(d.reason.contains("EMERGENCY"));
        assert!(d.os_power_hint.is_some());
        assert_eq!(d.os_power_hint.as_ref().and_then(|h| h.max_cpu_pct), None);
    }

    #[test]
    fn curve_dwell_suppresses_rapid_writes() {
        let mut e = budget(NoiseBudget::Uncapped);
        let hot = SystemSignals {
            cpu_temp_c: 90,
            ..sig()
        };
        let ds = run(&mut e, 0.0, 120.0, 1.0, &hot);
        let writes: Vec<f64> = ds
            .iter()
            .filter(|(_, d)| d.should_write_curve)
            .map(|(t, _)| *t)
            .collect();
        assert_eq!(writes[0], 0.0);
        assert!(writes.len() >= 3, "{writes:?}");
        for w in writes.windows(2) {
            assert!(w[1] - w[0] >= 25.0, "writes too close: {writes:?}");
        }
        // Between writes the decision keeps reporting the last written curve.
        let (_, d5) = &ds[5];
        assert!(!d5.should_write_curve);
        assert_eq!(d5.curve, e.config().quiet_anchor);
        assert!(d5.blend_t > 0.0);
    }

    #[test]
    fn curve_deadband_suppresses_small_changes() {
        let mut e = engine_with(|c| {
            c.curve_speed_deadband = 8;
            c.curve_temp_deadband = 3;
        });
        e.set_override(
            0.0,
            OverrideSpec {
                budget: Some(NoiseBudget::Uncapped),
                ..spec(OverrideDuration::Indefinite)
            },
        );
        // Critical temperature pins the max anchor and writes it.
        let d = e.tick(
            0.0,
            &SystemSignals {
                cpu_temp_c: 95,
                ..sig()
            },
        );
        assert_eq!(d.curve, e.config().max_anchor);
        // 73 °C under Uncapped targets blend ~0.95: a small step away from
        // the written max anchor, below the deadband → never written.
        let ds = run(
            &mut e,
            5.0,
            300.0,
            5.0,
            &SystemSignals {
                cpu_temp_c: 73,
                ..sig()
            },
        );
        assert!(e.blend_t() < 0.96 && e.blend_t() > 0.9, "{}", e.blend_t());
        assert!(ds
            .iter()
            .all(|(_, d)| !d.should_write_curve && d.curve == e.config().max_anchor));
        // A large step is written as soon as the dwell allows.
        let ds = run(
            &mut e,
            305.0,
            600.0,
            5.0,
            &SystemSignals {
                cpu_temp_c: 60,
                ..sig()
            },
        );
        assert!(ds.iter().any(|(_, d)| d.should_write_curve));
    }

    #[test]
    fn curve_writes_respect_dwell_and_deadband_on_slow_ramps() {
        let mut e = engine();
        let cfg = e.config().clone();
        let mut applied: Option<(FanCurve, f64)> = None;
        let mut t = 0.0;
        for temp in (50..=88u8).chain((50..=88u8).rev()) {
            for (now, d) in run(
                &mut e,
                t,
                t + 25.0,
                5.0,
                &SystemSignals {
                    cpu_temp_c: temp,
                    ..sig()
                },
            ) {
                let cand = cfg.blended_curve(d.blend_t);
                match applied {
                    Some((prev, at)) if d.should_write_curve => {
                        assert!(now - at >= cfg.min_curve_dwell_secs);
                        assert!(
                            cand == cfg.quiet_anchor
                                || cand == cfg.max_anchor
                                || curve_change_exceeds_deadband(
                                    &prev,
                                    &cand,
                                    cfg.curve_speed_deadband,
                                    cfg.curve_temp_deadband
                                )
                        );
                    }
                    Some((prev, _)) => assert_eq!(d.curve, prev),
                    None => assert!(d.should_write_curve),
                }
                if d.should_write_curve {
                    applied = Some((d.curve, now));
                }
            }
            t += 30.0;
        }
    }

    #[test]
    fn shift_dwell_defers_upgrades_but_mid_burst_never_blocks_step_up() {
        let mut e = budget(NoiseBudget::Quiet);
        let d = e.tick(0.0, &sig());
        assert_eq!(d.shift_mode, ShiftMode::Silent);
        // Moderate load wants Balanced, but dwell holds Silent.
        let moderate = SystemSignals {
            cpu_util_pct: 40.0,
            ..sig()
        };
        let d = e.tick(10.0, &moderate);
        assert!(!d.should_write_shift);
        assert_eq!(d.shift_mode, ShiftMode::Silent);
        assert!(d.reason.contains("dwell"));
        // Past dwell and mid-burst (high load, capped to Balanced by the
        // quiet budget at 62 °C): stepping *up* is never deferred.
        let burst = SystemSignals {
            cpu_util_pct: 70.0,
            cpu_temp_c: 62,
            ..sig()
        };
        let d = e.tick(100.0, &burst);
        assert!(d.should_write_shift, "{}", d.reason);
        assert_eq!(d.shift_mode, ShiftMode::Balanced);
        assert!(!d.reason.contains("mid-burst"));
    }

    #[test]
    fn mid_burst_defers_non_protective_step_down() {
        let mut e = budget(NoiseBudget::Balanced);
        // High Performance applied long ago; now on battery (first tick, so
        // no power-source transition forces the write) under full load:
        // the non-protective relax to Balanced waits for the burst to end.
        e.applied_shift = Some((ShiftMode::HighPerformance, 0.0));
        let busy_batt = SystemSignals {
            cpu_util_pct: 100.0,
            ac_online: false,
            ..sig()
        };
        let d = e.tick(200.0, &busy_batt);
        assert!(!d.should_write_shift);
        assert_eq!(d.shift_mode, ShiftMode::HighPerformance);
        assert!(d.reason.contains("mid-burst"), "{}", d.reason);
        // Load drops: the change goes through.
        let d = e.tick(
            205.0,
            &SystemSignals {
                cpu_util_pct: 10.0,
                ..busy_batt
            },
        );
        assert!(d.should_write_shift);
        assert_eq!(d.shift_mode, ShiftMode::Balanced);
    }

    #[test]
    fn sustained_full_load_steps_up_from_silent_instead_of_deadlocking() {
        // Regression (lid-closed 200 MHz incident): Silent applied, Balanced
        // budget, CPU pinned at 100% well past both the shift dwell and the
        // sustained-burst window. The mid-burst guard used to defer the
        // Silent -> Balanced step-up forever.
        let mut e = budget(NoiseBudget::Balanced);
        e.applied_shift = Some((ShiftMode::Silent, 0.0));
        let cfg = e.config().clone();
        let full = SystemSignals {
            cpu_util_pct: 100.0,
            ..sig()
        };
        let end = cfg.min_shift_dwell_secs.max(cfg.sustained_burst_secs) + 60.0;
        let ds = run(&mut e, 0.0, end, 5.0, &full);
        let first_write = ds
            .iter()
            .find(|(_, d)| d.should_write_shift)
            .map(|(t, _)| *t)
            .expect("must step up out of Silent");
        assert!(first_write >= cfg.min_shift_dwell_secs, "{first_write}");
        let (_, d) = ds.last().unwrap();
        assert_eq!(d.shift_mode, ShiftMode::Balanced, "{}", d.reason);
        assert!(!d.reason.contains("mid-burst"), "{}", d.reason);
    }

    #[test]
    fn power_source_change_bypasses_shift_dwell() {
        let mut e = engine();
        let batt = SystemSignals {
            ac_online: false,
            battery_pct: 15,
            ..sig()
        };
        assert_eq!(e.tick(0.0, &batt).shift_mode, ShiftMode::MaxBattery);
        let d = e.tick(
            5.0,
            &SystemSignals {
                battery_pct: 15,
                ..sig()
            },
        );
        assert!(d.should_write_shift);
        assert_eq!(d.shift_mode, ShiftMode::Balanced);
        assert!(d.reason.contains("power source changed"));
    }

    #[test]
    fn battery_caps_shift() {
        for (pct, want) in [
            (90, ShiftMode::Balanced),
            (40, ShiftMode::Silent),
            (10, ShiftMode::MaxBattery),
        ] {
            let mut e = engine();
            let s = SystemSignals {
                ac_online: false,
                battery_pct: pct,
                cpu_util_pct: 95.0,
                ..sig()
            };
            assert_eq!(e.tick(0.0, &s).shift_mode, want, "{pct}%");
        }
    }

    // --- Noise budget escalation -------------------------------------------

    struct Escalation {
        shift_cut_temp: u8,
        blend_rise_temp: u8,
        blend_at_80: f32,
        boost_at_92: bool,
    }

    fn escalate(b: NoiseBudget) -> Escalation {
        // Isolate thermal escalation from the burst gate.
        let mut e = engine_with(|c| {
            c.default_noise_budget = b;
            c.sustained_burst_secs = 1e9;
        });
        let mut shift_cut = None;
        let mut blend_rise = None;
        let mut blend_at_80 = 0.0;
        let mut boost_at_92 = false;
        let mut t = 0.0;
        for temp in 50..=93u8 {
            let s = SystemSignals {
                cpu_temp_c: temp,
                cpu_util_pct: 90.0,
                ..sig()
            };
            for (_, d) in run(&mut e, t, t + 55.0, 5.0, &s) {
                if shift_cut.is_none() && d.shift_mode != ShiftMode::HighPerformance {
                    shift_cut = Some(temp);
                }
                if blend_rise.is_none() && d.blend_t > 0.01 {
                    blend_rise = Some(temp);
                }
                if temp == 80 {
                    blend_at_80 = d.blend_t;
                }
                if temp == 92 {
                    boost_at_92 = d.cooler_boost;
                }
            }
            t += 60.0;
        }
        Escalation {
            shift_cut_temp: shift_cut.unwrap(),
            blend_rise_temp: blend_rise.unwrap(),
            blend_at_80,
            boost_at_92,
        }
    }

    #[test]
    fn escalation_order_per_budget() {
        let q = escalate(NoiseBudget::Quiet);
        let b = escalate(NoiseBudget::Balanced);
        let u = escalate(NoiseBudget::Uncapped);
        // Quiet: cut Shift first, raise fans last.
        assert!(
            q.shift_cut_temp < q.blend_rise_temp,
            "quiet {} vs {}",
            q.shift_cut_temp,
            q.blend_rise_temp
        );
        // Balanced: moderate fan ramp, then cut Shift on heat.
        assert!(b.blend_rise_temp < b.shift_cut_temp);
        // Uncapped: fans first, Shift cut last (at emergency).
        assert!(u.blend_rise_temp < u.shift_cut_temp);
        assert_eq!(u.shift_cut_temp, 92);
        assert!(q.shift_cut_temp < b.shift_cut_temp && b.shift_cut_temp < u.shift_cut_temp);
        // Fan aggressiveness at the same temperature is ordered by budget.
        assert!(q.blend_at_80 < b.blend_at_80 && b.blend_at_80 < u.blend_at_80);
        assert!(u.boost_at_92);
        assert!(
            !q.boost_at_92 && !b.boost_at_92,
            "boost below critical only for uncapped"
        );
    }

    #[test]
    fn critical_temperature_forces_cooler_boost_everywhere() {
        let mut e = budget(NoiseBudget::Quiet);
        let d = e.tick(
            0.0,
            &SystemSignals {
                cpu_temp_c: 95,
                ..sig()
            },
        );
        assert!(d.cooler_boost);
        // Even an explicit "boost off" override cannot disable it.
        e.set_override(
            1.0,
            OverrideSpec {
                cooler_boost: Some(false),
                ..spec(OverrideDuration::Indefinite)
            },
        );
        assert!(
            e.tick(
                2.0,
                &SystemSignals {
                    cpu_temp_c: 96,
                    ..sig()
                }
            )
            .cooler_boost
        );
        // Latch releases once well below emergency.
        assert!(
            !e.tick(
                3.0,
                &SystemSignals {
                    cpu_temp_c: 85,
                    ..sig()
                }
            )
            .cooler_boost
        );
    }

    #[test]
    fn quiet_soft_rpm_clamp_nudges_blend_down() {
        let mut e = budget(NoiseBudget::Quiet);
        let warm = SystemSignals {
            cpu_temp_c: 80,
            cpu_util_pct: 40.0,
            ..sig()
        };
        last(&mut e, 0.0, 600.0, 5.0, &warm);
        let settled = e.blend_t();
        assert!((settled - 0.25).abs() < 1e-6, "{settled}");
        let loud = SystemSignals {
            fan_rpm: 3500,
            ..warm
        };
        let d = last(&mut e, 605.0, 650.0, 5.0, &loud);
        assert!(d.reason.contains("soft rpm clamp"));
        let dropped = settled - e.blend_t();
        // Slow: 50 s at slew_down_per_min (0.20/min) ≈ 0.167.
        assert!(dropped > 0.15 && dropped < 0.18, "{dropped}");
        // At/above the HP ceiling the clamp yields to cooling.
        let hot_loud = SystemSignals {
            cpu_temp_c: 86,
            ..loud
        };
        let before = e.blend_t();
        let d = last(&mut e, 670.0, 700.0, 5.0, &hot_loud);
        assert!(!d.reason.contains("soft rpm clamp"));
        assert!(e.blend_t() > before);
    }

    #[test]
    fn fast_charging_biases_toward_cooling() {
        let mut a = engine();
        let mut b = engine();
        let s = SystemSignals {
            cpu_temp_c: 60,
            ..sig()
        };
        last(&mut a, 0.0, 600.0, 5.0, &s);
        let d = last(
            &mut b,
            0.0,
            600.0,
            5.0,
            &SystemSignals {
                charge_rate_mw: 30_000,
                ..s
            },
        );
        assert!(d.reason.contains("fast charging"));
        assert!((b.blend_t() - a.blend_t() - 0.15).abs() < 0.01);
    }

    // --- Burst gating ----------------------------------------------------

    fn warm_then_burst(
        e: &mut AutoModeEngine,
        burst_secs: f64,
        s: SystemSignals,
    ) -> Vec<(f64, PolicyDecision)> {
        let idle = SystemSignals {
            cpu_util_pct: 5.0,
            ..s
        };
        run(e, 0.0, 95.0, 5.0, &idle);
        let busy = SystemSignals {
            cpu_util_pct: 90.0,
            ..s
        };
        run(e, 100.0, 100.0 + burst_secs, 5.0, &busy)
    }

    #[test]
    fn short_burst_stays_high_performance() {
        let mut e = engine();
        let s = SystemSignals {
            cpu_temp_c: 60,
            ..sig()
        };
        let ds = warm_then_burst(&mut e, 40.0, s);
        assert!(ds[0].1.should_write_shift);
        assert!(ds
            .iter()
            .all(|(_, d)| d.shift_mode == ShiftMode::HighPerformance));
    }

    #[test]
    fn sustained_load_steps_down_unless_uncapped() {
        let s = SystemSignals {
            cpu_temp_c: 60,
            ..sig()
        };
        let mut e = engine();
        let ds = warm_then_burst(&mut e, 100.0, s);
        for (t, d) in &ds {
            let want = if *t - 100.0 < 45.0 {
                ShiftMode::HighPerformance
            } else {
                ShiftMode::Balanced
            };
            assert_eq!(d.shift_mode, want, "t={t}");
        }
        let step = ds
            .iter()
            .find(|(_, d)| d.shift_mode == ShiftMode::Balanced)
            .unwrap();
        assert!(
            step.1.should_write_shift,
            "protective step-down bypasses dwell"
        );
        assert!(step.1.reason.contains("sustained load"));

        let mut u = budget(NoiseBudget::Uncapped);
        let ds = warm_then_burst(&mut u, 300.0, s);
        assert!(ds
            .iter()
            .all(|(_, d)| d.shift_mode == ShiftMode::HighPerformance));
    }

    #[test]
    fn thermal_ceiling_blocks_high_performance_with_rearm_hysteresis() {
        let mut e = engine();
        let busy = SystemSignals {
            cpu_util_pct: 90.0,
            ..sig()
        };
        assert_eq!(
            e.tick(
                0.0,
                &SystemSignals {
                    cpu_temp_c: 70,
                    ..busy
                }
            )
            .shift_mode,
            ShiftMode::HighPerformance
        );
        let d = e.tick(
            5.0,
            &SystemSignals {
                cpu_temp_c: 84,
                ..busy
            },
        );
        assert_eq!(d.shift_mode, ShiftMode::Balanced);
        assert!(d.reason.contains("thermal ceiling"));
        // Cooling below the ceiling but above re-arm keeps it blocked.
        let d = e.tick(
            200.0,
            &SystemSignals {
                cpu_temp_c: 78,
                ..busy
            },
        );
        assert_eq!(d.shift_mode, ShiftMode::Balanced);
        // Short new burst after re-arm (load dropped in between).
        e.tick(
            205.0,
            &SystemSignals {
                cpu_temp_c: 72,
                ..sig()
            },
        );
        let d = e.tick(
            210.0,
            &SystemSignals {
                cpu_temp_c: 72,
                ..busy
            },
        );
        assert_eq!(d.shift_mode, ShiftMode::HighPerformance);
    }

    #[test]
    fn away_boost_is_opt_in_and_strictly_gated() {
        let away = SystemSignals {
            cpu_temp_c: 60,
            presence: PresenceState::Away,
            ..sig()
        };
        let end_mode = |e: &mut AutoModeEngine, s: SystemSignals| {
            warm_then_burst(e, 120.0, s).pop().unwrap().1
        };

        // Off by default.
        let mut e = engine();
        assert_eq!(end_mode(&mut e, away).shift_mode, ShiftMode::Balanced);

        let on = || engine_with(|c| c.away_boost_enabled = true);
        let d = end_mode(&mut on(), away);
        assert_eq!(d.shift_mode, ShiftMode::HighPerformance);
        assert!(d.reason.contains("away boost"));
        // Present user: no boost.
        assert_eq!(
            end_mode(
                &mut on(),
                SystemSignals {
                    presence: PresenceState::Active,
                    ..away
                }
            )
            .shift_mode,
            ShiftMode::Balanced
        );
        // Battery: no boost.
        assert_ne!(
            end_mode(
                &mut on(),
                SystemSignals {
                    ac_online: false,
                    ..away
                }
            )
            .shift_mode,
            ShiftMode::HighPerformance
        );
        // Docked clamshell (lid closed): no boost.
        assert_eq!(
            end_mode(
                &mut on(),
                SystemSignals {
                    lid_open: false,
                    ..away
                }
            )
            .shift_mode,
            ShiftMode::Balanced
        );
    }

    // --- Overrides & hints -------------------------------------------------

    #[test]
    fn for_secs_override_expires_back_to_auto() {
        let mut e = engine();
        e.tick(0.0, &sig());
        e.set_override(
            0.0,
            OverrideSpec {
                budget: Some(NoiseBudget::Uncapped),
                ..spec(OverrideDuration::ForSecs(60))
            },
        );
        let d = e.tick(30.0, &sig());
        assert_eq!(d.effective_budget, NoiseBudget::Uncapped);
        assert_eq!(d.override_remaining_secs, Some(30));
        assert!(d.reason.contains("(override)"));
        let d = e.tick(61.0, &sig());
        assert_eq!(d.effective_budget, NoiseBudget::Balanced);
        assert_eq!(d.override_remaining_secs, None);
        assert!(d.reason.contains("override expired"));
        assert!(e.active_override().is_none());
    }

    #[test]
    fn until_idle_override_reverts_after_settle() {
        let mut e = engine();
        e.tick(0.0, &sig());
        e.set_override(
            1.0,
            OverrideSpec {
                mode: Some(ShiftMode::Silent),
                ..spec(OverrideDuration::UntilIdle)
            },
        );
        let busy = SystemSignals {
            cpu_util_pct: 90.0,
            ..sig()
        };
        let d = e.tick(2.0, &busy);
        assert!(d.should_write_shift, "override bypasses dwell");
        assert_eq!(d.shift_mode, ShiftMode::Silent);
        for (_, d) in run(&mut e, 5.0, 100.0, 5.0, &busy) {
            assert_eq!(d.shift_mode, ShiftMode::Silent);
            assert_eq!(d.override_remaining_secs, None);
        }
        // Idle, but not yet settled.
        e.tick(105.0, &sig());
        e.tick(
            110.0,
            &SystemSignals {
                cpu_util_pct: 30.0,
                ..sig()
            },
        ); // blip resets
        e.tick(115.0, &sig());
        assert!(e.tick(125.0, &sig()).shift_mode == ShiftMode::Silent);
        assert!(e.active_override().is_some());
        let d = e.tick(130.0, &sig());
        assert!(e.active_override().is_none());
        assert!(d.should_write_shift);
        assert_eq!(d.shift_mode, ShiftMode::Balanced);
    }

    #[test]
    fn clear_override_returns_to_auto() {
        let mut e = engine();
        e.tick(0.0, &sig());
        e.set_override(
            0.0,
            OverrideSpec {
                mode: Some(ShiftMode::HighPerformance),
                ..spec(OverrideDuration::Indefinite)
            },
        );
        assert_eq!(e.tick(1.0, &sig()).shift_mode, ShiftMode::HighPerformance);
        assert_eq!(
            e.tick(10_000.0, &sig()).shift_mode,
            ShiftMode::HighPerformance
        );
        e.clear_override();
        let d = e.tick(10_001.0, &sig());
        assert!(d.should_write_shift);
        assert_eq!(d.shift_mode, ShiftMode::Balanced);
    }

    #[test]
    fn emergency_caps_shift_override() {
        let mut e = engine();
        e.set_override(
            0.0,
            OverrideSpec {
                mode: Some(ShiftMode::HighPerformance),
                ..spec(OverrideDuration::Indefinite)
            },
        );
        assert_eq!(e.tick(0.0, &sig()).shift_mode, ShiftMode::HighPerformance);
        let hot = SystemSignals {
            cpu_temp_c: 93,
            ..sig()
        };
        assert_eq!(
            e.tick(1.0, &hot).shift_mode,
            ShiftMode::HighPerformance,
            "brief spike"
        );
        let d = e.tick(7.0, &hot);
        assert_eq!(d.shift_mode, ShiftMode::Balanced);
        assert!(d.should_write_shift);
    }

    #[test]
    fn context_hint_expires_and_yields_to_explicit_override() {
        let mut e = engine();
        e.tick(0.0, &sig());
        e.push_context_hint(
            0.0,
            ContextHint {
                source: "session-agent".into(),
                budget_override: Some(NoiseBudget::Quiet),
                ttl_secs: 60,
            },
        );
        let d = e.tick(10.0, &sig());
        assert_eq!(d.effective_budget, NoiseBudget::Quiet);
        assert!(d.reason.contains("context hint"));

        e.set_override(
            20.0,
            OverrideSpec {
                budget: Some(NoiseBudget::Uncapped),
                ..spec(OverrideDuration::Indefinite)
            },
        );
        assert_eq!(e.tick(20.0, &sig()).effective_budget, NoiseBudget::Uncapped);

        e.clear_override();
        assert_eq!(e.tick(30.0, &sig()).effective_budget, NoiseBudget::Quiet);

        let d = e.tick(61.0, &sig());
        assert_eq!(d.effective_budget, NoiseBudget::Balanced);
        assert!(d.reason.contains("context hint expired"));

        // A hint with no budget doesn't change anything.
        e.push_context_hint(
            70.0,
            ContextHint {
                source: "x".into(),
                budget_override: None,
                ttl_secs: 600,
            },
        );
        assert_eq!(e.tick(71.0, &sig()).effective_budget, NoiseBudget::Balanced);
    }

    // --- Hot reload ------------------------------------------------------------

    #[test]
    fn update_config_keeps_override_and_idle_state() {
        let mut e = engine();
        let idle = SystemSignals {
            cpu_temp_c: 45,
            cpu_util_pct: 2.0,
            ..sig()
        };
        run(&mut e, 0.0, 600.0, 5.0, &idle);
        assert_eq!(e.idle_baseline_c(), Some(45.0));
        e.set_override(
            600.0,
            OverrideSpec {
                mode: Some(ShiftMode::Silent),
                ..spec(OverrideDuration::ForSecs(300))
            },
        );
        let d = e.tick(601.0, &idle);
        assert_eq!(d.shift_mode, ShiftMode::Silent);
        let blend = e.blend_t();

        let mut cfg = DaemonConfig {
            default_noise_budget: NoiseBudget::Quiet,
            ..Default::default()
        };
        cfg.quiet_anchor.speeds = [0, 20, 28, 36, 44, 52, 66];
        cfg.validate(&crate::board::BoardProfile::ms_14c4())
            .unwrap();
        e.update_config(cfg.clone());
        assert_eq!(e.config(), &cfg);
        // Nothing learned or requested is lost.
        assert_eq!(e.idle_baseline_c(), Some(45.0));
        assert_eq!(e.active_override().unwrap().mode, Some(ShiftMode::Silent));
        assert_eq!(e.blend_t(), blend);

        // Within curve dwell, the new anchor is still written at once.
        let d = e.tick(602.0, &idle);
        assert!(d.should_write_curve);
        assert_eq!(d.curve, cfg.quiet_anchor);
        assert_eq!(d.shift_mode, ShiftMode::Silent);
        assert_eq!(d.override_remaining_secs, Some(298));
        // The ForSecs timer keeps running against the original start.
        let d = e.tick(901.0, &idle);
        assert!(e.active_override().is_none());
        assert_eq!(d.effective_budget, NoiseBudget::Quiet);
    }

    // --- Bag guard -----------------------------------------------------------

    #[test]
    fn bag_guard_forces_max_battery_and_safe_cooling() {
        let mut e = engine();
        e.tick(0.0, &sig());
        e.set_override(
            0.0,
            OverrideSpec {
                mode: Some(ShiftMode::HighPerformance),
                ..spec(OverrideDuration::Indefinite)
            },
        );
        e.tick(1.0, &sig());
        let bag = SystemSignals {
            lid_open: false,
            display_on: false,
            ac_online: false,
            cpu_temp_c: 70,
            ..sig()
        };
        let d = e.tick(2.0, &bag);
        assert!(d.bag_guard);
        assert_eq!(d.shift_mode, ShiftMode::MaxBattery);
        assert!(
            d.should_write_shift && d.should_write_curve,
            "bag guard bypasses dwell"
        );
        assert!(d.reason.contains("bag guard"));
        let safe = e.config().safe_fallback_curve;
        assert!(d.curve.speeds.iter().zip(&safe.speeds).all(|(a, b)| a >= b));
        assert!(d
            .curve
            .up_thresholds
            .iter()
            .zip(&safe.up_thresholds)
            .all(|(a, b)| a <= b));
        d.curve
            .validate_for_board(&crate::board::BoardProfile::ms_14c4())
            .unwrap();
        assert_eq!(
            d.os_power_hint.as_ref().and_then(|h| h.boost_enabled),
            Some(false)
        );
        assert_eq!(
            d.os_power_hint.as_ref().and_then(|h| h.max_cpu_pct),
            Some(50),
            "bag guard caps the maximum processor state"
        );
        // Sustained emergency in a bag also turns on Cooler Boost.
        let hot_bag = SystemSignals {
            cpu_temp_c: 92,
            ..bag
        };
        assert!(!e.tick(3.0, &hot_bag).cooler_boost);
        assert!(e.tick(9.0, &hot_bag).cooler_boost);
        // Leaving the bag restores normal control immediately.
        let d = e.tick(10.0, &sig());
        assert!(!d.bag_guard);
        assert!(d.should_write_shift);
        assert_eq!(d.shift_mode, ShiftMode::HighPerformance);
    }

    #[test]
    fn docked_clamshell_is_not_bag_guard() {
        let mut e = engine();
        let docked = SystemSignals {
            lid_open: false,
            display_on: true,
            ac_online: true,
            ..sig()
        };
        let d = e.tick(0.0, &docked);
        assert!(!d.bag_guard);
        assert_eq!(d.shift_mode, ShiftMode::Balanced);
        assert!(!d.reason.contains("bag guard"));
        // Lid closed + display off but on AC (e.g. charging in a dock) isn't either.
        let d = e.tick(
            1.0,
            &SystemSignals {
                display_on: false,
                ..docked
            },
        );
        assert!(!d.bag_guard);
        // On battery with display on (external monitor on battery): not bag guard.
        let d = e.tick(
            2.0,
            &SystemSignals {
                ac_online: false,
                ..docked
            },
        );
        assert!(!d.bag_guard);
    }

    // --- T_idle --------------------------------------------------------------

    #[test]
    fn idle_baseline_rejects_dirty_windows() {
        let idle = SystemSignals {
            cpu_temp_c: 45,
            cpu_util_pct: 2.0,
            ..sig()
        };
        let cases = [
            (
                "heat soak",
                SystemSignals {
                    cpu_temp_c: 62,
                    ..idle
                },
            ),
            (
                "fast charging",
                SystemSignals {
                    charge_rate_mw: 20_000,
                    ..idle
                },
            ),
            (
                "lid closed",
                SystemSignals {
                    lid_open: false,
                    ..idle
                },
            ),
            (
                "busy",
                SystemSignals {
                    cpu_util_pct: 12.0,
                    ..idle
                },
            ),
        ];
        for (name, s) in cases {
            let mut e = engine();
            run(&mut e, 0.0, 900.0, 5.0, &s);
            assert_eq!(e.idle_baseline_c(), None, "{name}");
        }
        // A blip in the middle of the window restarts it.
        let mut e = engine();
        run(&mut e, 0.0, 500.0, 5.0, &idle);
        e.tick(
            505.0,
            &SystemSignals {
                cpu_util_pct: 40.0,
                ..idle
            },
        );
        run(&mut e, 510.0, 1000.0, 5.0, &idle);
        assert_eq!(e.idle_baseline_c(), None);
    }

    #[test]
    fn idle_baseline_accepts_clean_window_and_tracks_slowly() {
        let mut e = engine();
        let idle = SystemSignals {
            cpu_temp_c: 45,
            cpu_util_pct: 2.0,
            ..sig()
        };
        run(&mut e, 0.0, 595.0, 5.0, &idle);
        assert_eq!(e.idle_baseline_c(), None);
        e.tick(600.0, &idle);
        assert_eq!(e.idle_baseline_c(), Some(45.0));
        run(
            &mut e,
            605.0,
            720.0,
            5.0,
            &SystemSignals {
                cpu_temp_c: 50,
                ..idle
            },
        );
        let b = e.idle_baseline_c().unwrap();
        assert!(b > 45.0 && b < 50.0, "{b}");
    }

    #[test]
    fn idle_baseline_is_only_a_soft_bias() {
        // A cool learned baseline lowers the pressure floor (more fan at a
        // given temperature) but never unlocks HighPerformance by itself.
        let mut learned = engine();
        run(
            &mut learned,
            0.0,
            700.0,
            5.0,
            &SystemSignals {
                cpu_temp_c: 40,
                cpu_util_pct: 2.0,
                ..sig()
            },
        );
        assert_eq!(learned.idle_baseline_c(), Some(40.0));
        let mut fresh = engine();
        fresh.tick(0.0, &sig());
        let s = SystemSignals {
            cpu_temp_c: 66,
            ..sig()
        };
        last(&mut learned, 705.0, 1300.0, 5.0, &s);
        last(&mut fresh, 5.0, 600.0, 5.0, &s);
        assert!(learned.blend_t() > fresh.blend_t());
        assert!(learned.blend_t() - fresh.blend_t() < 0.3);
        // Burst gate is identical: blocked above the ceiling regardless.
        let hot = SystemSignals {
            cpu_temp_c: 85,
            cpu_util_pct: 90.0,
            ..sig()
        };
        assert_eq!(learned.tick(1400.0, &hot).shift_mode, ShiftMode::Balanced);
    }

    // --- Quieter tuning ------------------------------------------------------

    #[test]
    fn brief_spike_is_not_an_emergency_but_sustained_heat_is() {
        let mut e = engine();
        let cool = SystemSignals {
            cpu_temp_c: 60,
            ..sig()
        };
        let spike = SystemSignals {
            cpu_temp_c: 92,
            ..sig()
        };
        e.tick(0.0, &cool);
        // A 2 s spike to 92 °C (ticks at 2 s, 4 s), then back down.
        for t in [2.0, 4.0] {
            let d = e.tick(t, &spike);
            assert!(!d.emergency, "t={t}");
            assert!(d.blend_t < 1.0, "t={t}: {}", d.blend_t);
            assert!(d.reason.contains("emergency after 6s"), "{}", d.reason);
        }
        let d = e.tick(6.0, &cool);
        assert!(!d.emergency && d.blend_t < 0.1, "{}", d.blend_t);

        // The dip reset the timer: 92 °C held for 6 s is an emergency.
        let ds = run(&mut e, 10.0, 16.0, 2.0, &spike);
        assert!(ds[..3].iter().all(|(_, d)| !d.emergency));
        let (_, d) = ds.last().unwrap();
        assert!(d.emergency);
        assert_eq!(d.blend_t, 1.0);
        assert_eq!(d.curve, e.config().max_anchor);

        // Critical temperature is immediate.
        let mut e = engine();
        e.tick(0.0, &cool);
        let d = e.tick(
            1.0,
            &SystemSignals {
                cpu_temp_c: 95,
                ..sig()
            },
        );
        assert!(d.emergency && d.cooler_boost);
        assert_eq!(d.blend_t, 1.0);

        // emergency_sustain_secs = 0 restores the instant gate.
        let mut e = engine_with(|c| c.emergency_sustain_secs = 0.0);
        e.tick(0.0, &cool);
        assert!(e.tick(1.0, &spike).emergency);
    }

    #[test]
    fn quiet_stays_capped_below_emergency() {
        let mut e = budget(NoiseBudget::Quiet);
        for (temp, rate) in [(85u8, 0), (91, 0), (91, 30_000)] {
            let s = SystemSignals {
                cpu_temp_c: temp,
                charge_rate_mw: rate,
                ..sig()
            };
            for (_, d) in run(&mut e, 0.0, 600.0, 5.0, &s) {
                assert!(d.blend_t <= 0.25 + 1e-6, "{temp}°C {rate}mW: {}", d.blend_t);
                assert!(!d.emergency);
            }
            e = budget(NoiseBudget::Quiet);
        }
        // Below QUIET_BLEND_START_P (~73 °C) it sits on the quiet anchor.
        let mut e = budget(NoiseBudget::Quiet);
        let d = last(
            &mut e,
            0.0,
            600.0,
            5.0,
            &SystemSignals {
                cpu_temp_c: 73,
                ..sig()
            },
        );
        assert_eq!(d.blend_t, 0.0);
        // A sustained emergency lifts the cap.
        let d = last(
            &mut e,
            605.0,
            620.0,
            5.0,
            &SystemSignals {
                cpu_temp_c: 92,
                ..sig()
            },
        );
        assert!(d.emergency);
        assert_eq!(d.blend_t, 1.0);
    }

    #[test]
    fn quiet_drops_to_max_battery_under_high_heat_before_emergency() {
        // Default floor 54 °C / ceiling 84 °C: 66 °C ≈ p 0.4, 77 °C ≈ p 0.77.
        let moderate = |temp: u8| SystemSignals {
            cpu_temp_c: temp,
            cpu_util_pct: 40.0,
            ..sig()
        };
        assert!(DaemonConfig::default().quiet_allow_max_battery);
        for (temp, want) in [
            (60u8, ShiftMode::Balanced),
            (70, ShiftMode::Silent),
            (78, ShiftMode::MaxBattery),
            (85, ShiftMode::MaxBattery),
        ] {
            let mut e = budget(NoiseBudget::Quiet);
            let d = e.tick(0.0, &moderate(temp));
            assert_eq!(d.shift_mode, want, "{temp}°C");
            assert!(!d.emergency && !d.cooler_boost, "{temp}°C");
            if want == ShiftMode::MaxBattery {
                assert!(d.reason.contains("max battery"), "{}", d.reason);
                // Fans stay inside Quiet's ceiling: Shift is cut first.
                assert!(d.blend_t <= 0.25 + 1e-6, "{}", d.blend_t);
            }
        }
        // A sustained emergency keeps Shift at MaxBattery.
        let mut e = budget(NoiseBudget::Quiet);
        let hot = moderate(92);
        assert!(!e.tick(0.0, &hot).emergency);
        let d = e.tick(7.0, &hot);
        assert!(d.emergency);
        assert_eq!(d.shift_mode, ShiftMode::MaxBattery);
    }

    #[test]
    fn quiet_max_battery_respects_config_opt_out() {
        let quiet_no_mb = || {
            engine_with(|c| {
                c.default_noise_budget = NoiseBudget::Quiet;
                c.quiet_allow_max_battery = false;
            })
        };
        for temp in [78u8, 85] {
            let mut e = quiet_no_mb();
            let d = e.tick(
                0.0,
                &SystemSignals {
                    cpu_temp_c: temp,
                    cpu_util_pct: 40.0,
                    ..sig()
                },
            );
            assert_eq!(d.shift_mode, ShiftMode::Silent, "{temp}°C");
            assert!(!d.reason.contains("max battery"), "{}", d.reason);
        }
        // Emergency falls back to Silent too.
        let mut e = quiet_no_mb();
        let hot = SystemSignals {
            cpu_temp_c: 92,
            ..sig()
        };
        e.tick(0.0, &hot);
        let d = e.tick(7.0, &hot);
        assert!(d.emergency);
        assert_eq!(d.shift_mode, ShiftMode::Silent);
    }

    #[test]
    fn balanced_stays_on_quiet_anchor_until_moderate_heat_and_caps() {
        let mut e = engine();
        let mut t = 0.0;
        for temp in 45..=64u8 {
            for (_, d) in run(
                &mut e,
                t,
                t + 55.0,
                5.0,
                &SystemSignals {
                    cpu_temp_c: temp,
                    ..sig()
                },
            ) {
                assert_eq!(d.blend_t, 0.0, "{temp}°C");
                assert_eq!(d.curve, e.config().quiet_anchor, "{temp}°C");
            }
            t += 60.0;
        }
        last(
            &mut e,
            t,
            t + 120.0,
            5.0,
            &SystemSignals {
                cpu_temp_c: 66,
                ..sig()
            },
        );
        assert!(e.blend_t() > 0.0);
        // Normal Balanced ramping tops out at BALANCED_MAX_BLEND.
        let mut e = engine();
        last(
            &mut e,
            0.0,
            900.0,
            5.0,
            &SystemSignals {
                cpu_temp_c: 91,
                ..sig()
            },
        );
        assert!(
            (e.blend_t() - BALANCED_MAX_BLEND).abs() < 1e-6,
            "{}",
            e.blend_t()
        );
    }

    #[test]
    fn explicit_quieter_choice_snaps_blend_down() {
        let warm = SystemSignals {
            cpu_temp_c: 80,
            ..sig()
        };

        // Balanced → Quiet: drops to the Quiet cap on the very next tick.
        let mut e = engine();
        last(&mut e, 0.0, 600.0, 5.0, &warm);
        let before = e.blend_t();
        assert!(before > 0.5, "{before}");
        e.set_override(
            600.0,
            OverrideSpec {
                budget: Some(NoiseBudget::Quiet),
                ..spec(OverrideDuration::Indefinite)
            },
        );
        let d = e.tick(601.0, &warm);
        assert!((d.blend_t - 0.25).abs() < 1e-6, "{}", d.blend_t);
        assert!(d.should_write_curve, "snap bypasses curve dwell");
        assert_eq!(d.curve, e.config().blended_curve(0.25));
        assert!(d.reason.contains("snapped down"));
        // Afterwards it slews normally again.
        let d = e.tick(606.0, &warm);
        assert!((d.blend_t - 0.25).abs() < 1e-6);
        assert!(!d.reason.contains("snapped down"));

        // Uncapped override → Auto (clear_override): back to Balanced's target at once.
        let mut e = engine();
        e.set_override(
            0.0,
            OverrideSpec {
                budget: Some(NoiseBudget::Uncapped),
                ..spec(OverrideDuration::Indefinite)
            },
        );
        last(&mut e, 0.0, 600.0, 5.0, &warm);
        assert_eq!(e.blend_t(), 1.0);
        e.clear_override();
        let d = e.tick(601.0, &warm);
        let balanced_target = (e.pressure(80.0) - BALANCED_BLEND_START_P)
            / (1.0 - BALANCED_BLEND_START_P)
            * BALANCED_MAX_BLEND;
        assert!(
            (d.blend_t - balanced_target).abs() < 1e-6,
            "{} vs {balanced_target}",
            d.blend_t
        );
        assert!(d.should_write_curve);

        // Without an explicit change the same drop takes minutes.
        let mut e = budget(NoiseBudget::Uncapped);
        last(&mut e, 0.0, 600.0, 5.0, &warm);
        let d = e.tick(
            601.0,
            &SystemSignals {
                cpu_temp_c: 50,
                ..sig()
            },
        );
        assert!(d.blend_t > 0.99, "{}", d.blend_t);

        // A cooler-boost-only override doesn't snap.
        let mut e = engine();
        last(&mut e, 0.0, 600.0, 5.0, &warm);
        let before = e.blend_t();
        e.set_override(
            600.0,
            OverrideSpec {
                cooler_boost: Some(true),
                ..spec(OverrideDuration::Indefinite)
            },
        );
        let d = e.tick(
            601.0,
            &SystemSignals {
                cpu_temp_c: 50,
                ..sig()
            },
        );
        assert!(before - d.blend_t < 0.01);
    }

    // --- dGPU -----------------------------------------------------------------

    #[test]
    fn sleeping_dgpu_adds_no_pressure_and_never_triggers_emergency() {
        let mut base = engine();
        let mut asleep = engine();
        let warm = SystemSignals {
            cpu_temp_c: 70,
            ..sig()
        };
        let sleeping = SystemSignals {
            gpu_temp_c: None,
            gpu_fan_rpm: Some(0),
            ..warm
        };
        let a = run(&mut base, 0.0, 600.0, 5.0, &warm);
        let b = run(&mut asleep, 0.0, 600.0, 5.0, &sleeping);
        for ((_, x), (_, y)) in a.iter().zip(&b) {
            assert_eq!(x.blend_t, y.blend_t);
            assert_eq!(x.curve, y.curve);
            assert!(!y.emergency && !y.cooler_boost);
            assert!(!y.reason.contains("GPU"), "{}", y.reason);
        }
        // A sleeping dGPU never starts the GPU emergency timer.
        assert!(asleep.gpu_emergency_since.is_none());
    }

    #[test]
    fn hot_dgpu_with_cool_cpu_ramps_shared_blend_and_gpu_curve() {
        let mut e = engine();
        let cfg = e.config().clone();
        let s = SystemSignals {
            cpu_temp_c: 50,
            gpu_temp_c: Some(78),
            gpu_fan_rpm: Some(3000),
            ..sig()
        };
        let ds = run(&mut e, 0.0, 600.0, 5.0, &s);
        // CPU alone would sit on the quiet anchor; the dGPU lifts the blend.
        // Balanced at gpu pressure 28/30: (0.933 - 0.35) / 0.65 * 0.75 ≈ 0.67.
        let blend = e.blend_t();
        assert!(blend > 0.6 && blend <= BALANCED_MAX_BLEND, "{blend}");
        let (_, d) = ds.last().unwrap();
        assert!(!d.emergency && !d.cooler_boost);
        assert!(
            d.reason.contains("GPU 78°C drives fan blend"),
            "{}",
            d.reason
        );
        assert_ne!(d.gpu_curve, cfg.effective_gpu_quiet_anchor());
        assert_ne!(d.curve, cfg.quiet_anchor, "one shared blend_t");
        let gpu_writes: Vec<_> = ds
            .iter()
            .filter(|(_, d)| d.should_write_gpu_curve)
            .collect();
        assert!(gpu_writes.len() >= 2, "{}", gpu_writes.len());
        for (_, d) in &gpu_writes {
            assert_eq!(d.gpu_curve, cfg.blended_gpu_curve(d.blend_t));
        }
        // Same dwell rules as the CPU curve.
        for w in gpu_writes.windows(2) {
            assert!(w[1].0 - w[0].0 >= cfg.min_curve_dwell_secs);
        }
    }

    #[test]
    fn gpu_critical_latches_cooler_boost_without_flapping() {
        let mut e = engine();
        let cool = SystemSignals {
            cpu_temp_c: 55,
            gpu_temp_c: Some(60),
            gpu_fan_rpm: Some(2000),
            ..sig()
        };
        let d = e.tick(0.0, &cool);
        assert!(!d.cooler_boost && !d.emergency);

        // GPU critical: immediate emergency + Cooler Boost, even on Balanced.
        let d = e.tick(
            2.0,
            &SystemSignals {
                gpu_temp_c: Some(87),
                ..cool
            },
        );
        assert!(d.emergency && d.cooler_boost);
        assert_eq!(d.blend_t, 1.0);
        assert!(d.should_write_gpu_curve);
        assert_eq!(d.gpu_curve, e.config().effective_gpu_max_anchor());
        assert!(d.reason.contains("GPU EMERGENCY"), "{}", d.reason);

        // The CPU is cool (55 °C, well below its release point), but the
        // dGPU is still warm: the latch holds.
        let mut t = 4.0;
        for gt in [84u8, 82, 80, 79] {
            let d = e.tick(
                t,
                &SystemSignals {
                    gpu_temp_c: Some(gt),
                    ..cool
                },
            );
            assert!(d.cooler_boost, "flapped off at GPU {gt}°C");
            t += 2.0;
        }
        // Only once the dGPU cools below the release point does it let go.
        let d = e.tick(
            t,
            &SystemSignals {
                gpu_temp_c: Some(77),
                ..cool
            },
        );
        assert!(!d.cooler_boost && !d.emergency);

        // A sleeping dGPU doesn't hold the latch either.
        let mut e = engine();
        e.tick(
            0.0,
            &SystemSignals {
                gpu_temp_c: Some(88),
                ..cool
            },
        );
        assert!(
            !e.tick(
                2.0,
                &SystemSignals {
                    gpu_temp_c: None,
                    ..cool
                }
            )
            .cooler_boost
        );
    }

    #[test]
    fn sustained_gpu_emergency_needs_sustain_window() {
        let mut e = engine();
        let hot = SystemSignals {
            cpu_temp_c: 55,
            gpu_temp_c: Some(85),
            ..sig()
        };
        let d = e.tick(0.0, &hot);
        assert!(!d.emergency);
        assert!(d.reason.contains("GPU hot 85°C"), "{}", d.reason);
        let d = e.tick(4.0, &hot);
        assert!(!d.emergency);
        let d = e.tick(6.0, &hot);
        assert!(d.emergency);
        // A sustained (non-critical) GPU emergency on Balanced does not latch
        // Cooler Boost: that is reserved for critical / Uncapped / bag.
        assert!(!d.cooler_boost);
    }

    #[test]
    fn os_power_hints_emitted_only_when_enabled() {
        let off = engine();
        let mut e_off = off;
        assert_eq!(e_off.tick(0.0, &sig()).os_power_hint, None);

        let mut e_on = engine_with(|c| c.os_power_hints_enabled = true);
        let d_bal = e_on.tick(0.0, &sig());
        assert_eq!(
            d_bal.os_power_hint,
            Some(OsPowerHint {
                epp_percent: Some(50),
                boost_enabled: Some(true),
                boost_mode: Some(2),
                max_cpu_pct: Some(100),
            })
        );

        e_on.set_override(
            1.0,
            OverrideSpec {
                budget: Some(NoiseBudget::Quiet),
                ..spec(OverrideDuration::Indefinite)
            },
        );
        assert_eq!(
            e_on.tick(2.0, &sig()).os_power_hint,
            Some(OsPowerHint {
                epp_percent: Some(75),
                boost_enabled: Some(true),
                boost_mode: Some(2),
                max_cpu_pct: Some(100),
            })
        );

        e_on.set_override(
            3.0,
            OverrideSpec {
                budget: Some(NoiseBudget::Uncapped),
                ..spec(OverrideDuration::Indefinite)
            },
        );
        assert_eq!(
            e_on.tick(4.0, &sig()).os_power_hint,
            Some(OsPowerHint {
                epp_percent: Some(15),
                boost_enabled: Some(true),
                boost_mode: Some(2),
                max_cpu_pct: Some(100),
            })
        );

        let mut e_custom = engine_with(|c| {
            c.os_power_hints_enabled = true;
            c.os_epp_quiet = 85;
            c.os_boost_quiet = 0;
            c.os_max_cpu_pct_quiet = 70;
        });
        e_custom.set_override(
            0.0,
            OverrideSpec {
                budget: Some(NoiseBudget::Quiet),
                ..spec(OverrideDuration::Indefinite)
            },
        );
        assert_eq!(
            e_custom.tick(1.0, &sig()).os_power_hint,
            Some(OsPowerHint {
                epp_percent: Some(85),
                boost_enabled: Some(false),
                boost_mode: Some(0),
                max_cpu_pct: Some(70),
            })
        );
    }

    #[test]
    fn os_power_hint_max_cpu_per_budget() {
        let mut e = engine_with(|c| {
            c.os_power_hints_enabled = true;
            c.os_max_cpu_pct_quiet = 60;
            c.os_max_cpu_pct_balanced = 5;
            c.os_max_cpu_pct_uncapped = 90;
        });
        assert_eq!(
            e.tick(0.0, &sig())
                .os_power_hint
                .and_then(|h| h.max_cpu_pct),
            Some(5)
        );
        e.set_override(
            1.0,
            OverrideSpec {
                budget: Some(NoiseBudget::Quiet),
                ..spec(OverrideDuration::Indefinite)
            },
        );
        assert_eq!(
            e.tick(2.0, &sig())
                .os_power_hint
                .and_then(|h| h.max_cpu_pct),
            Some(60)
        );
        e.set_override(
            3.0,
            OverrideSpec {
                budget: Some(NoiseBudget::Uncapped),
                ..spec(OverrideDuration::Indefinite)
            },
        );
        assert_eq!(
            e.tick(4.0, &sig())
                .os_power_hint
                .and_then(|h| h.max_cpu_pct),
            Some(90)
        );
    }

    // --- Hardware throttle recovery --------------------------------------------

    /// Throttling well below `emergency_temp_c` (e.g. a PROCHOT from VRM heat).
    fn throttled() -> SystemSignals {
        SystemSignals {
            cpu_temp_c: 67,
            cpu_throttled: true,
            ..sig()
        }
    }

    #[test]
    fn throttle_recovery_stage1_snaps_fans_and_disables_turbo() {
        // Quiet with a loud fan: both the Quiet ceiling and the soft RPM
        // clamp would normally hold the blend down.
        let mut e = budget(NoiseBudget::Quiet);
        let loud = SystemSignals {
            fan_rpm: 3500,
            cpu_util_pct: 90.0,
            ..throttled()
        };
        let d = e.tick(
            0.0,
            &SystemSignals {
                cpu_throttled: false,
                ..loud
            },
        );
        assert!(d.reason.contains("soft rpm clamp"), "{}", d.reason);
        assert_eq!(d.blend_t, 0.0);

        // Within curve dwell, the max anchor is still written at once.
        let d = e.tick(5.0, &loud);
        assert_eq!(d.blend_t, 1.0);
        assert!(d.should_write_curve, "stage 1 bypasses curve dwell");
        assert_eq!(d.curve, e.config().max_anchor);
        assert!(!d.reason.contains("soft rpm clamp"), "{}", d.reason);
        assert!(d.reason.contains("hw throttle: recovery cooling"));
        assert!(!d.emergency);
        assert!(!d.cooler_boost, "stage 2 needs a sustained throttle");
        assert_eq!(d.shift_mode, ShiftMode::Silent);
        assert_eq!(
            d.os_power_hint,
            Some(OsPowerHint {
                epp_percent: None,
                boost_enabled: Some(false),
                boost_mode: Some(0),
                max_cpu_pct: None,
            })
        );

        // OS power hints opted in: recovery still forces turbo off, merged
        // into one complete hint (no stale Max CPU cap left behind).
        let mut e = engine_with(|c| c.os_power_hints_enabled = true);
        let d = e.tick(0.0, &throttled());
        assert_eq!(
            d.os_power_hint,
            Some(OsPowerHint {
                epp_percent: Some(50),
                boost_enabled: Some(false),
                boost_mode: Some(0),
                max_cpu_pct: Some(100),
            })
        );
        // Shaping disabled: the legacy partial turbo-off hint.
        let mut e = engine_with(|c| {
            c.os_power_hints_enabled = true;
            c.thermal_shaping_enabled = false;
        });
        let hint = e.tick(0.0, &throttled()).os_power_hint.unwrap();
        assert_eq!(hint.boost_enabled, Some(false));
        assert_eq!(hint.boost_mode, Some(0));
        assert_eq!(hint.max_cpu_pct, None);
        assert_eq!(hint.epp_percent, None);
    }

    #[test]
    fn throttle_recovery_caps_shift_and_overrides() {
        // Burst in High Performance, then throttling: protective step-down
        // to Balanced bypasses shift dwell.
        let mut e = engine();
        let busy = SystemSignals {
            cpu_temp_c: 60,
            cpu_util_pct: 90.0,
            ..sig()
        };
        assert_eq!(e.tick(0.0, &busy).shift_mode, ShiftMode::HighPerformance);
        let d = e.tick(
            5.0,
            &SystemSignals {
                cpu_throttled: true,
                ..busy
            },
        );
        assert_eq!(d.shift_mode, ShiftMode::Balanced);
        assert!(d.should_write_shift);
        assert!(
            d.reason.contains("hw throttle: shift capped"),
            "{}",
            d.reason
        );

        // A High Performance override is capped at Balanced too.
        let mut e = engine();
        e.set_override(
            0.0,
            OverrideSpec {
                mode: Some(ShiftMode::HighPerformance),
                ..spec(OverrideDuration::Indefinite)
            },
        );
        assert_eq!(e.tick(0.0, &sig()).shift_mode, ShiftMode::HighPerformance);
        let d = e.tick(1.0, &throttled());
        assert_eq!(d.shift_mode, ShiftMode::Balanced);
        assert!(d.should_write_shift);
        assert!(
            d.reason.contains("hw throttle caps override"),
            "{}",
            d.reason
        );
    }

    #[test]
    fn throttle_recovery_stage2_boost_waits_longer_in_quiet() {
        let first_boost = |b: NoiseBudget| {
            let mut e = budget(b);
            run(&mut e, 0.0, 120.0, 1.0, &throttled())
                .into_iter()
                .find(|(_, d)| d.cooler_boost)
                .map(|(t, d)| {
                    assert!(d.reason.contains("hw throttle: Cooler Boost active"));
                    assert!(!d.emergency);
                    t
                })
                .unwrap()
        };
        assert_eq!(first_boost(NoiseBudget::Balanced), 15.0);
        assert_eq!(first_boost(NoiseBudget::Uncapped), 15.0);
        assert_eq!(first_boost(NoiseBudget::Quiet), 30.0);
    }

    #[test]
    fn throttle_clear_holds_boost_and_cooling_for_cooldown() {
        let calm = SystemSignals {
            cpu_throttled: false,
            ..throttled()
        };

        // Boost engaged (at 15 s), then the throttle clears briefly: both
        // stage 1 cooling and Cooler Boost hold (no flapping).
        let mut e = engine();
        let d = last(&mut e, 0.0, 20.0, 1.0, &throttled());
        assert!(d.cooler_boost);
        let d = e.tick(21.0, &calm);
        assert!(d.cooler_boost, "Cooler Boost holds through the cooldown");
        assert_eq!(d.blend_t, 1.0);
        assert!(
            d.reason
                .contains("hw throttle cooldown: holding Cooler Boost"),
            "{}",
            d.reason
        );
        assert_eq!(
            d.os_power_hint.and_then(|h| h.boost_enabled),
            Some(false),
            "turbo stays off through the cooldown"
        );
        // A brief (5 s < 30 s cooldown) clear keeps everything on.
        for (t, d) in run(&mut e, 22.0, 25.0, 1.0, &calm) {
            assert_eq!(d.blend_t, 1.0, "t={t}");
            assert!(d.cooler_boost, "t={t}");
        }
        // Last throttled tick at 20 s + 30 s cooldown.
        for (t, d) in run(&mut e, 26.0, 49.0, 1.0, &calm) {
            assert_eq!(d.blend_t, 1.0, "t={t}");
            assert!(d.cooler_boost, "t={t}");
        }
        // Cooldown expired: Cooler Boost drops, the episode resets and the
        // normal (slow) down-slew resumes.
        let d = e.tick(50.0, &calm);
        assert!(!d.cooler_boost);
        assert!(e.throttle_since.is_none() && e.throttle_cooldown_until.is_none());
        assert!(!e.throttle_boost_active);
        assert!(!d.reason.contains("hw throttle"), "{}", d.reason);
        assert!(d.blend_t < 1.0 && d.blend_t > 0.99, "{}", d.blend_t);
        assert_eq!(d.os_power_hint, None);

        // A brief dip before the 15 s sustain does not reset the sustain
        // timer, and does not engage Cooler Boost on its own.
        let mut e = engine();
        assert!(!last(&mut e, 0.0, 10.0, 1.0, &throttled()).cooler_boost);
        for (t, d) in run(&mut e, 11.0, 13.0, 1.0, &calm) {
            assert!(!d.cooler_boost, "t={t}");
            assert_eq!(d.blend_t, 1.0, "t={t}");
            assert_eq!(e.throttle_since, Some(0.0), "t={t}");
        }
        assert!(!e.tick(14.0, &throttled()).cooler_boost);
        let d = e.tick(15.0, &throttled());
        assert!(d.cooler_boost, "original sustain timer finishes at 15 s");
        assert!(
            d.reason.contains("hw throttle: Cooler Boost active"),
            "{}",
            d.reason
        );
    }

    #[test]
    fn explicit_boost_off_override_wins_over_throttle_boost() {
        let mut e = engine();
        e.set_override(
            0.0,
            OverrideSpec {
                cooler_boost: Some(false),
                ..spec(OverrideDuration::Indefinite)
            },
        );
        let d = last(&mut e, 0.0, 60.0, 1.0, &throttled());
        assert!(!d.cooler_boost);
        assert_eq!(d.blend_t, 1.0, "stage 1 still applies");
        assert!(!d.reason.contains("Cooler Boost active"), "{}", d.reason);
    }

    #[test]
    fn throttle_recovery_can_be_disabled() {
        let mut e = engine_with(|c| c.throttle_recovery_enabled = false);
        let d = last(&mut e, 0.0, 60.0, 1.0, &throttled());
        assert!(d.blend_t < 0.5, "{}", d.blend_t);
        assert!(!d.cooler_boost);
        assert!(!d.reason.contains("hw throttle"), "{}", d.reason);
        assert_eq!(d.os_power_hint, None);

        // Disabling mid-recovery clears all throttle state at once.
        let mut e = engine();
        assert!(last(&mut e, 0.0, 20.0, 1.0, &throttled()).cooler_boost);
        let mut cfg = e.config().clone();
        cfg.throttle_recovery_enabled = false;
        e.update_config(cfg);
        let d = e.tick(21.0, &throttled());
        assert!(!d.cooler_boost);
        assert!(!d.reason.contains("hw throttle"), "{}", d.reason);
        assert!(e.throttle_since.is_none() && e.throttle_cooldown_until.is_none());
        assert!(!e.throttle_boost_active);
    }

    // --- Clamshell ---------------------------------------------------------------

    #[test]
    fn clamshell_floor_applies_after_quiet_cap_and_bounds_rpm_clamp() {
        let settle = |e: &mut AutoModeEngine, s: &SystemSignals| last(e, 0.0, 300.0, 5.0, s);
        // 80 °C under Quiet targets above the 0.25 ceiling.
        let docked = SystemSignals {
            cpu_temp_c: 80,
            lid_open: false,
            display_on: true,
            ..sig()
        };

        let mut q = budget(NoiseBudget::Quiet);
        let d = settle(&mut q, &docked);
        assert!((d.blend_t - 0.50).abs() < 1e-6, "{}", d.blend_t);
        assert!(
            d.reason.contains("clamshell: cooling floor"),
            "{}",
            d.reason
        );
        // A loud fan clamps the blend to the floor, not to 0.
        let d = last(
            &mut q,
            305.0,
            400.0,
            5.0,
            &SystemSignals {
                fan_rpm: 3500,
                ..docked
            },
        );
        assert!(d.reason.contains("soft rpm clamp"), "{}", d.reason);
        assert!((d.blend_t - 0.50).abs() < 1e-6, "{}", d.blend_t);

        // Lid open: Quiet's ceiling holds.
        let mut q = budget(NoiseBudget::Quiet);
        let d = settle(
            &mut q,
            &SystemSignals {
                lid_open: true,
                ..docked
            },
        );
        assert!((d.blend_t - 0.25).abs() < 1e-6, "{}", d.blend_t);
        assert!(!d.reason.contains("clamshell"));

        // `clamshell_cool_bias = 0.0` disables the floor.
        let mut q = engine_with(|c| {
            c.default_noise_budget = NoiseBudget::Quiet;
            c.clamshell_cool_bias = 0.0;
        });
        let d = settle(&mut q, &docked);
        assert!((d.blend_t - 0.25).abs() < 1e-6, "{}", d.blend_t);
        assert!(!d.reason.contains("clamshell"));

        // Cool and docked under Balanced: lifted off the quiet anchor.
        let mut b = engine();
        let d = settle(
            &mut b,
            &SystemSignals {
                cpu_temp_c: 45,
                ..docked
            },
        );
        assert!((d.blend_t - 0.50).abs() < 1e-6, "{}", d.blend_t);
    }

    // --- Smooth predictive thermal shaping --------------------------------------

    fn hints_on(b: NoiseBudget) -> AutoModeEngine {
        engine_with(|c| {
            c.default_noise_budget = b;
            c.os_power_hints_enabled = true;
        })
    }

    fn hint(d: &PolicyDecision) -> OsPowerHint {
        d.os_power_hint.clone().expect("OS power hint")
    }

    #[test]
    fn shaping_clamshell_ramp_progresses_smoothly() {
        let mut e = hints_on(NoiseBudget::Balanced);
        let slew_step = e.config().slew_up_per_min / 60.0;
        let docked = |temp: u8| SystemSignals {
            cpu_temp_c: temp,
            cpu_util_pct: 100.0,
            lid_open: false,
            display_on: true,
            ..sig()
        };
        // Settle at 60 °C, then a CPU-Z style +1 °C/s ramp to 91 °C, held.
        let mut ds = run(&mut e, 0.0, 20.0, 1.0, &docked(60));
        let first = &ds[0].1;
        assert_eq!(first.shift_mode, ShiftMode::Balanced, "{}", first.reason);
        assert!(
            first.reason.contains("clamshell: high performance capped"),
            "{}",
            first.reason
        );
        assert_eq!(hint(first).epp_percent, Some(60), "docked clamshell EPP");
        let mut t = 21.0;
        for temp in 61..=91u8 {
            ds.push((t, e.tick(t, &docked(temp))));
            t += 1.0;
        }
        ds.extend(run(&mut e, t, t + 10.0, 1.0, &docked(91)));
        assert!(ds.iter().all(|(_, d)| !d.emergency));

        let first_at = |pred: &dyn Fn(&PolicyDecision) -> bool| {
            ds.iter()
                .find(|(_, d)| pred(d))
                .map(|(t, _)| *t)
                .expect("stage reached")
        };
        let epp70 = first_at(&|d| hint(d).epp_percent == Some(70));
        let epp85 = first_at(&|d| hint(d).epp_percent == Some(85));
        let boost_off = first_at(&|d| hint(d).boost_enabled == Some(false));
        let cpu90 = first_at(&|d| hint(d).max_cpu_pct == Some(90));
        let cpu80 = first_at(&|d| hint(d).max_cpu_pct == Some(80));
        let cpu70 = first_at(&|d| hint(d).max_cpu_pct == Some(70));
        let silent = first_at(&|d| d.shift_mode == ShiftMode::Silent);
        let snap = first_at(&|d| d.reason.contains("fan blend snapped up"));
        assert!(epp70 < epp85, "{epp70} {epp85}");
        assert!(epp85 < boost_off, "{epp85} {boost_off}");
        assert!(boost_off < cpu90, "{boost_off} {cpu90}");
        assert!(cpu90 < cpu80 && cpu80 < cpu70, "{cpu90} {cpu80} {cpu70}");
        assert!(silent >= cpu80, "{silent} {cpu80}");

        // Adaptive slew: faster than the configured rate before the snap.
        assert!(
            ds.windows(2)
                .any(|w| w[1].0 < snap && w[1].1.blend_t - w[0].1.blend_t > slew_step + 1e-4),
            "no adaptive up-slew before the snap"
        );
        // The snap lands airflow before the overshoot, bypassing dwell.
        let (_, d) = ds.iter().find(|(t, _)| *t == snap).unwrap();
        assert!(d.should_write_curve, "snap bypasses curve dwell");
        assert!(60.0 + (snap - 20.0) < 88.0, "snapped too late at t={snap}");
        let (_, d) = ds.iter().find(|(t, _)| *t == silent).unwrap();
        assert!(d.should_write_shift);
        assert!(
            d.reason.contains("shaping: shift cut to silent"),
            "{}",
            d.reason
        );
    }

    #[test]
    fn shaping_ignores_brief_browsing_spike() {
        let mut e = hints_on(NoiseBudget::Balanced);
        let at = |temp: u8| SystemSignals {
            cpu_temp_c: temp,
            cpu_util_pct: 30.0,
            ..sig()
        };
        let mut ds = run(&mut e, 0.0, 29.0, 1.0, &at(58));
        ds.extend(run(&mut e, 30.0, 31.0, 1.0, &at(78)));
        ds.extend(run(&mut e, 32.0, 90.0, 1.0, &at(60)));
        for (t, d) in &ds {
            let h = hint(d);
            assert_eq!(h.boost_enabled, Some(true), "t={t}: {}", d.reason);
            assert_eq!(h.max_cpu_pct, Some(100), "t={t}: {}", d.reason);
            assert!(!d.reason.contains("snapped up"), "t={t}: {}", d.reason);
            assert!(d.blend_t < 0.05, "t={t}: {}", d.blend_t);
            assert_eq!(d.shift_mode, ShiftMode::Balanced, "t={t}");
        }
    }

    #[test]
    fn shaping_ladder_tightens_at_once_and_relaxes_one_step_per_interval() {
        let b = NoiseBudget::Balanced;
        let stages = |l: &ThermalLadderState| {
            (
                l.stage_epp,
                l.boost_cut,
                l.throttle_step,
                l.shift_cut_silent,
            )
        };
        let mut l = ThermalLadderState::default();
        l.update(0.0, 92.0, 92.0, b, true);
        assert_eq!(stages(&l), (3, true, 3, true));
        assert_eq!(l.boost_cut_at, Some(0.0));
        assert_eq!(
            l.last_relax_at,
            Some(0.0),
            "tightening restarts the relax clock"
        );

        // Regression: a just-tightened step must not relax on the next tick,
        // even with a cool `t_rel`.
        let before = l;
        l.update(2.0, 60.0, 60.0, b, true);
        assert_eq!(l, before, "relaxed 2 s after tightening");

        // Tighten-only mode never relaxes, even once the interval elapsed.
        let mut frozen = l;
        frozen.update(100.0, 50.0, 50.0, b, false);
        assert_eq!(frozen, l, "relaxed with allow_relax = false");

        // Cool: one step per 30 s, most aggressive lever first.
        for (now, want) in [
            (30.0, (3, true, 2, true)),
            (60.0, (3, true, 1, true)),
            (90.0, (3, true, 0, true)),
            (120.0, (3, true, 0, false)),
            (150.0, (3, false, 0, false)),
            (180.0, (2, false, 0, false)),
            (210.0, (1, false, 0, false)),
            (240.0, (0, false, 0, false)),
        ] {
            let before = l;
            l.update(now - 1.0, 60.0, 60.0, b, true);
            assert_eq!(l, before, "relaxed inside the interval at t={}", now - 1.0);
            l.update(now, 60.0, 60.0, b, true);
            assert_eq!(stages(&l), want, "t={now}");
            assert_eq!(l.last_relax_at, Some(now));
        }

        // Re-tightens at once and restarts the relax clock, so nothing
        // (including the Boost Off cut, held >= 20 s anyway) relaxes for 30 s.
        l.update(260.0, 85.0, 85.0, b, true);
        assert_eq!(stages(&l), (3, true, 0, false));
        assert_eq!(l.boost_cut_at, Some(260.0));
        assert_eq!(l.last_relax_at, Some(260.0));
        let before = l;
        l.update(289.0, 60.0, 60.0, b, true);
        assert_eq!(l, before, "relaxed inside the post-tighten hold");
        l.update(290.0, 60.0, 60.0, b, true);
        assert!(!l.boost_cut, "boost relaxes first once the hold elapsed");
        assert_eq!(l.boost_cut_at, None);
        assert_eq!(l.stage_epp, 3);

        // A prediction that still calls for a stage blocks relaxing it.
        let mut l = ThermalLadderState::default();
        l.update(0.0, 86.0, 86.0, b, true);
        l.update(100.0, 86.0, 70.0, b, true);
        assert_eq!(stages(&l), (3, true, 1, false));
        assert_eq!(l.last_relax_at, Some(0.0));
    }

    #[test]
    fn shaping_budgets_differ_and_respect_user_baselines() {
        use NoiseBudget::{Balanced, Quiet, Uncapped};
        // Quiet shapes earliest, Uncapped waits for 90 °C+.
        assert_eq!(
            (
                ladder_targets(Quiet, 75.0).stage_epp,
                ladder_targets(Balanced, 75.0).stage_epp,
                ladder_targets(Uncapped, 75.0).stage_epp
            ),
            (3, 1, 0)
        );
        let q82 = ladder_targets(Quiet, 82.0);
        assert!(q82.boost_cut && q82.throttle_step == 1);
        assert!(!ladder_targets(Balanced, 82.0).boost_cut);
        assert_eq!(
            ladder_targets(Uncapped, 89.0),
            LadderTargets {
                stage_epp: 0,
                boost_cut: false,
                throttle_step: 0,
                shift_cut_silent: false,
            }
        );
        assert!(ladder_targets(Uncapped, 90.0).boost_cut);
        assert_eq!(ladder_targets(Uncapped, 91.0).throttle_step, 1);
        assert!(!ladder_targets(Quiet, 95.0).shift_cut_silent);

        // End to end at a steady 76 °C (slope 0, lid open).
        let steady = |temp: u8| SystemSignals {
            cpu_temp_c: temp,
            ..sig()
        };
        let epp_at = |b: NoiseBudget| hint(&hints_on(b).tick(0.0, &steady(76))).epp_percent;
        assert_eq!(epp_at(Quiet), Some(100));
        assert_eq!(epp_at(Balanced), Some(70));
        assert_eq!(epp_at(Uncapped), Some(15), "Uncapped keeps the baseline");

        // User baselines: EPP takes the max, Max CPU the min, boost 0 stays 0.
        let custom = || {
            engine_with(|c| {
                c.os_power_hints_enabled = true;
                c.os_epp_balanced = 90;
                c.os_max_cpu_pct_balanced = 60;
                c.os_boost_balanced = 0;
            })
        };
        let off_hint = |epp: u8, max_cpu: u8| OsPowerHint {
            epp_percent: Some(epp),
            boost_enabled: Some(false),
            boost_mode: Some(0),
            max_cpu_pct: Some(max_cpu),
        };
        assert_eq!(hint(&custom().tick(0.0, &steady(73))), off_hint(90, 60));
        let d = custom().tick(0.0, &steady(86));
        assert_eq!(hint(&d), off_hint(100, 60));
        assert!(d.reason.contains("shaping: EPP 100"), "{}", d.reason);
        // Default baselines at 86 °C.
        let d = hints_on(Balanced).tick(0.0, &steady(86));
        assert_eq!(hint(&d), off_hint(100, 90));
        assert!(
            d.reason
                .contains("shaping: EPP 100, boost off, max CPU 90%"),
            "{}",
            d.reason
        );
        // Shaping disabled: the exact baseline.
        let mut off = engine_with(|c| {
            c.os_power_hints_enabled = true;
            c.thermal_shaping_enabled = false;
        });
        let d = off.tick(0.0, &steady(86));
        assert_eq!(
            d.os_power_hint,
            Some(OsPowerHint {
                epp_percent: Some(50),
                boost_enabled: Some(true),
                boost_mode: Some(2),
                max_cpu_pct: Some(100),
            })
        );
        assert!(!d.reason.contains("shaping"), "{}", d.reason);
    }

    #[test]
    fn shaping_disabled_restores_clamshell_bursts_and_resets_ladder() {
        let mut e = engine_with(|c| c.thermal_shaping_enabled = false);
        let docked_busy = SystemSignals {
            cpu_util_pct: 100.0,
            lid_open: false,
            display_on: true,
            ..sig()
        };
        assert_eq!(
            e.tick(0.0, &docked_busy).shift_mode,
            ShiftMode::HighPerformance
        );
        assert_eq!(e.ladder, ThermalLadderState::default());
    }

    #[test]
    fn shaping_env_offset_slews_and_resume_reseeds() {
        let mut e = engine();
        e.tick(0.0, &sig());
        assert_eq!(e.env_offset_c, 0.0);
        let docked = SystemSignals {
            lid_open: false,
            display_on: true,
            ..sig()
        };
        e.tick(1.0, &docked);
        assert!((e.env_offset_c - 1.0).abs() < 1e-6, "{}", e.env_offset_c);
        e.tick(3.0, &docked);
        assert!((e.env_offset_c - 3.0).abs() < 1e-6, "{}", e.env_offset_c);
        e.tick(10.0, &docked);
        assert!((e.env_offset_c - 4.0).abs() < 1e-6, "{}", e.env_offset_c);
        // A resume-sized gap re-seeds the EMA and clears the slope history.
        e.tick(
            100.0,
            &SystemSignals {
                cpu_temp_c: 80,
                ..docked
            },
        );
        assert_eq!(e.temp_ema, Some(80.0));
        assert_eq!(e.ema_history.len(), 1);
    }

    #[test]
    fn os_power_fallback_shapes_without_touching_fan_or_shift_state() {
        use NoiseBudget::Balanced;
        let mut e = hints_on(Balanced);
        e.tick(0.0, &sig());
        let snapshot = |e: &AutoModeEngine| {
            (
                e.applied_curve,
                e.applied_gpu_curve,
                e.applied_shift,
                e.blend_t,
                e.last_tick,
            )
        };
        let before = snapshot(&e);
        let mut h = None;
        for i in 1..=10 {
            h = e.tick_os_power_fallback(f64::from(i), 92, Balanced, true, true, true, 0, false);
        }
        assert_eq!(snapshot(&e), before);
        assert_eq!(
            h,
            Some(OsPowerHint {
                epp_percent: Some(100),
                boost_enabled: Some(false),
                boost_mode: Some(0),
                max_cpu_pct: Some(70),
            })
        );

        // Tighten-only: a cool thermal-zone reading during the outage never
        // relaxes the active cap, however long it lasts.
        let tightened = e.ladder;
        let capped = h.clone();
        for i in 11..=120 {
            h = e.tick_os_power_fallback(f64::from(i), 50, Balanced, true, true, true, 0, false);
        }
        assert_eq!(e.ladder, tightened, "fallback relaxed the ladder");
        assert_eq!(h, capped, "fallback loosened the OS power cap");

        // A hardware throttle forces turbo off even when cool.
        let mut e = hints_on(Balanced);
        assert_eq!(
            e.tick_os_power_fallback(0.0, 60, Balanced, true, true, true, 0, true),
            Some(OsPowerHint {
                epp_percent: Some(50),
                boost_enabled: Some(false),
                boost_mode: Some(0),
                max_cpu_pct: Some(100),
            })
        );

        // The clamshell offset shapes earlier than with the lid open.
        let epp = |lid_open: bool| {
            hints_on(Balanced)
                .tick_os_power_fallback(0.0, 75, Balanced, lid_open, true, true, 0, false)
                .and_then(|h| h.epp_percent)
        };
        assert_eq!(epp(true), Some(70));
        assert_eq!(epp(false), Some(85));

        // OS power hints off: nothing, except the Bag Guard hint.
        let mut e = engine();
        assert_eq!(
            e.tick_os_power_fallback(0.0, 92, Balanced, true, true, true, 0, false),
            None
        );
        assert_eq!(
            e.tick_os_power_fallback(1.0, 70, Balanced, false, false, false, 0, false),
            Some(BAG_GUARD_HINT)
        );
    }
}
