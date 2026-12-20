//! IPC protocol for `msi-oxide-ec`.
//!
//! Transport: a Windows Named Pipe at [`PIPE_NAME`], carrying
//! **newline-delimited JSON** (one UTF-8 JSON object per line, terminated by
//! `\n`). Every client line is a [`Request`]; the server answers each request
//! with exactly one [`Response`] line, in order.
//!
//! [`Request`] and [`Response`] are internally tagged on a `"type"` field using
//! `snake_case` variant names, e.g. `{"type":"ping"}` / `{"type":"pong","version":"0.1.0"}`.
//! See `docs/ipc-protocol.md` for the full wire specification.

#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};

/// Named Pipe endpoint served by the daemon.
pub const PIPE_NAME: &str = r"\\.\pipe\msi-oxide-ec";

/// Protocol/crate version reported in [`Response::Pong`].
pub const PROTOCOL_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Wire-protocol revision reported in [`Response::Pong`]. Daemons that
/// predate this field are treated as revision `1`.
pub const WIRE_PROTOCOL_VERSION: u32 = 3;

fn default_wire_protocol_version() -> u32 {
    1
}

/// Upper bound on a single framed line (bytes, excluding the newline).
/// Servers should reject longer lines to bound memory use.
pub const MAX_LINE_BYTES: usize = 64 * 1024;

// ---------------------------------------------------------------------------
// Enumerations
// ---------------------------------------------------------------------------

/// Firmware "shift" / performance profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShiftMode {
    MaxBattery,
    Silent,
    Balanced,
    HighPerformance,
}

impl ShiftMode {
    pub const ALL: [ShiftMode; 4] = [
        ShiftMode::MaxBattery,
        ShiftMode::Silent,
        ShiftMode::Balanced,
        ShiftMode::HighPerformance,
    ];
}

/// EC fan control mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FanMode {
    Auto,
    Silent,
    Basic,
    Advanced,
}

impl FanMode {
    pub const ALL: [FanMode; 4] = [
        FanMode::Auto,
        FanMode::Silent,
        FanMode::Basic,
        FanMode::Advanced,
    ];
}

/// How much fan noise the policy engine is allowed to spend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoiseBudget {
    Quiet,
    Balanced,
    Uncapped,
}

/// User-presence classification used by the policy engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PresenceState {
    Active,
    IdlePresent,
    Away,
    Locked,
    /// Lid closed / laptop believed to be in a bag: thermal safety first.
    BagGuard,
}

/// How long a manual override stays in force.
///
/// Wire form (externally tagged): `{"for_secs":300}`, `"until_idle"`, `"indefinite"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverrideDuration {
    ForSecs(u64),
    UntilIdle,
    Indefinite,
}

/// Which fan bank a curve request targets. Defaults to [`FanTarget::Cpu`]
/// so pre-Phase-12 clients that omit it keep their meaning.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FanTarget {
    #[default]
    Cpu,
    Gpu,
}

// ---------------------------------------------------------------------------
// Structured payloads
// ---------------------------------------------------------------------------

/// A complete manual override as tracked by the daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverrideSpec {
    #[serde(default)]
    pub mode: Option<ShiftMode>,
    #[serde(default)]
    pub budget: Option<NoiseBudget>,
    #[serde(default)]
    pub cooler_boost: Option<bool>,
    pub duration: OverrideDuration,
}

/// Advisory hint pushed by an external agent (e.g. a per-session agent that
/// knows a video call is in progress). Extension seam; the daemon may ignore it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextHint {
    /// Free-form identifier of the hint producer, e.g. `"session-agent"`.
    pub source: String,
    #[serde(default)]
    pub budget_override: Option<NoiseBudget>,
    /// Hint expires this many seconds after acceptance.
    pub ttl_secs: u64,
}

/// OS power-plan knobs the daemon steers when `os_power_hints_enabled` is
/// enabled or during safety overrides (hot-in-bag / thermal emergency).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OsPowerHint {
    /// Energy Performance Preference, 0 (performance) ..= 100 (efficiency).
    #[serde(default)]
    pub epp_percent: Option<u8>,
    /// Legacy boolean boost toggle (`true` → Enabled (2), `false` → Disabled (0)).
    #[serde(default)]
    pub boost_enabled: Option<bool>,
    /// Explicit `PERFBOOSTMODE` index (`0..=6`: Disabled, Enabled, Aggressive,
    /// EfficientEnabled, EfficientAggressive, AggressiveAtGuaranteed,
    /// EfficientAggressiveAtGuaranteed). Takes precedence over `boost_enabled`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boost_mode: Option<u8>,
    /// Maximum processor state (`PROCTHROTTLEMAX` / `PROCTHROTTLEMAX1`), `5..=100` %.
    /// `None` leaves the OS value untouched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cpu_pct: Option<u8>,
}

/// Wire form of a 7-point fan curve (mirrors `msi_ec_core::FanCurve`, which
/// converts to and from it). Plain data: the daemon validates it against the
/// active board before use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FanCurveSpec {
    /// Temperatures (°C) at which the fan steps up to the next band.
    pub up_thresholds: [u8; 6],
    /// Hysteresis (°C) below each up threshold before stepping back down.
    pub down_deltas: [u8; 6],
    /// Fan speed for each of the seven bands (board units).
    pub speeds: [u8; 7],
}

/// Evidence for a single register write: what was there, what we wanted,
/// what we read back, and how many retries it took.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RegisterVerification {
    pub reg: u8,
    pub before: u8,
    pub expected: u8,
    pub actual: u8,
    pub retries: u8,
}

impl RegisterVerification {
    pub fn is_ok(&self) -> bool {
        self.expected == self.actual
    }
}

/// Read-back proof for one logical operation (one or more register writes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationReceipt {
    pub verified: bool,
    pub operations: Vec<RegisterVerification>,
    #[serde(default)]
    pub note: Option<String>,
}

impl VerificationReceipt {
    /// Builds a receipt whose `verified` flag is true iff every operation's
    /// read-back matched its expected value.
    pub fn from_operations(operations: Vec<RegisterVerification>) -> Self {
        let verified = operations.iter().all(RegisterVerification::is_ok);
        Self {
            verified,
            operations,
            note: None,
        }
    }

    pub fn with_note(mut self, note: impl Into<String>) -> Self {
        self.note = Some(note.into());
        self
    }
}

/// Raw hardware + OS telemetry at one instant.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TelemetrySnapshot {
    pub firmware: String,
    pub cpu_temp_c: u8,
    pub fan_pct: u8,
    pub fan_rpm: u16,
    pub shift_mode: ShiftMode,
    pub fan_mode: FanMode,
    pub cooler_boost: bool,
    pub ac_online: bool,
    pub battery_pct: u8,
    /// Positive while charging, negative while discharging (milliwatts).
    pub charge_rate_mw: i32,
    pub cpu_util_pct: f32,
    /// Battery charge limit (%); `None` if the board has no such register
    /// or it holds an undecodable value.
    #[serde(default)]
    pub charge_limit_pct: Option<u8>,
    /// Keyboard backlight level (`0` = off); `None` if unsupported.
    #[serde(default)]
    pub keyboard_backlight: Option<u8>,
    /// `true` when the Win and Fn keys are swapped; `None` if unsupported.
    #[serde(default)]
    pub fn_swapped: Option<bool>,
    /// Discrete GPU temperature (°C); `None` on single-fan boards or while
    /// the dGPU sleeps (register reads `0x00` / `0xFF`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_temp_c: Option<u8>,
    /// Second (GPU) fan duty (%); `None` on single-fan boards.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_fan_pct: Option<u8>,
    /// Second (GPU) fan speed (RPM); `None` on single-fan boards.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_fan_rpm: Option<u16>,
    /// Sum of the batteries' design capacity (mWh); `None` if unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub battery_design_capacity_mwh: Option<u32>,
    /// Sum of the batteries' full-charge capacity (mWh); `None` if unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub battery_full_capacity_mwh: Option<u32>,
    /// `full / design * 100` (may exceed 100 on new cells); `None` if unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub battery_health_pct: Option<f32>,
    /// Charge cycle count; `None` if unknown or not reported by the firmware.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub battery_cycle_count: Option<u32>,
    /// Active Windows power-scheme `PERFEPP` (0 = max performance .. 100 = max efficiency).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_epp_percent: Option<u8>,
    /// Active Windows power-scheme `PERFBOOSTMODE` (0 = Disabled, 2 = Aggressive, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_boost_mode: Option<u8>,
    /// Active Windows power-scheme `PERFAUTONOMOUS` (Autonomous CPPC): `Some(true)` when
    /// the CPU firmware governs P-states autonomously (PERFEPP/PERFEPP1 steer boost
    /// aggressiveness; `PERFBOOSTMODE` `1..=4` all act as Boost Enabled).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_autonomous_mode: Option<bool>,
    /// Active Windows power-scheme `PROCTHROTTLEMAX` (maximum processor state, %).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_max_cpu_pct: Option<u8>,
    /// Effective Windows Settings "Power mode" overlay: `"balanced"`,
    /// `"best_power_efficiency"`, `"best_performance"` or `"custom"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_power_overlay: Option<String>,
    /// Actual live CPU clock (MHz); `None` when the OS counter is unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_freq_mhz: Option<u32>,
    /// `% Processor Performance`: actual clock as a percentage of the nominal
    /// base clock (may exceed 100 while turbo boosting).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_perf_pct: Option<f32>,
    /// `true` when the CPU clock is severely throttled below what Windows asks
    /// for (e.g. lid-closed DPTF or EC BD PROCHOT).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cpu_throttled: bool,
}

/// Full daemon status: telemetry plus policy state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StatusSnapshot {
    pub telemetry: TelemetrySnapshot,
    pub auto_mode_enabled: bool,
    pub noise_budget: NoiseBudget,
    pub presence: PresenceState,
    /// Policy blend factor between quiet (0.0) and performance (1.0) targets.
    pub blend_t: f32,
    #[serde(default)]
    pub active_override_remaining_secs: Option<u64>,
    /// Human-readable explanation of the current policy decision.
    pub reason: String,
    #[serde(default)]
    pub last_receipt: Option<VerificationReceipt>,
    /// A one-shot charge to 100% is in progress.
    #[serde(default)]
    pub top_up_active: bool,
    /// Charge limit restored when the top-up completes or AC is unplugged.
    #[serde(default)]
    pub top_up_revert_pct: Option<u8>,
    /// Target charge limit (%) for an active top-up (`None` implies 100%).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_up_target_pct: Option<u8>,
    /// Human-readable warning about daemon state (e.g. a degraded backend).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_warning: Option<String>,
    /// Active onboarding trial state (in-memory only until committed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trial: Option<OnboardingTrialStatus>,
    /// Onboarding progress summary (`Some` only during Trial / DraftActive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub onboarding: Option<OnboardingSummary>,
}

/// Where the daemon is in the guided onboarding flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnboardingPhase {
    /// Unsupported board, no probe cached yet.
    Standby,
    /// A read-only probe is cached.
    Probed,
    /// Admin write-checks / RPM-formula verification ran on the cached probe.
    Verified,
    /// An in-memory Trial Mode board is active (auto-reverts).
    Trial,
    /// A committed draft board (`boards/drafts/`) is active.
    DraftActive,
}

/// Snapshot of onboarding progress so UIs can resume on the exact step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnboardingSummary {
    pub phase: OnboardingPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe_id: Option<String>,
    pub firmware: String,
    pub board_id: String,
    pub fan_count: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_checks_ok: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detected_rpm_formula: Option<RpmFormulaWire>,
    #[serde(default)]
    pub ambiguous_rpm: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_raw_before: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_raw_during: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_revert_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft_path: Option<String>,
    /// Passive optional-feature candidates and their enablement on the draft
    /// board (`Some` only while a committed draft board is active).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub optional_candidates: Option<OptionalFeatureCandidates>,
}

/// Optional board feature that can be verified and opted into on a draft board.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OptionalFeature {
    ChargeLimit,
    KeyboardBacklight,
    FnSwap,
}

/// Result of an admin-gated reversible write test of one optional feature.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OptionalFeatureTestReport {
    pub feature: OptionalFeature,
    /// Register that was tested.
    pub reg: u8,
    /// Value read before the test.
    pub original: u8,
    /// Value written during the test.
    pub test_value: u8,
    /// Value read back after writing `test_value`.
    pub read_back: u8,
    /// Value read back after restoring `original`.
    pub restored_value: u8,
    /// The passive (read-only) check considered the register a candidate.
    pub passive_candidate: bool,
    /// The test write was confirmed by read-back.
    pub writable: bool,
    /// The original value was confirmed restored by read-back.
    pub restored: bool,
    pub note: String,
}

/// Passive optional-feature detection results plus whether each feature is
/// currently enabled on the active draft board.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct OptionalFeatureCandidates {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charge_limit_reg: Option<u8>,
    #[serde(default)]
    pub charge_limit_enabled: bool,
    #[serde(default)]
    pub keyboard_backlight_candidate: bool,
    #[serde(default)]
    pub keyboard_backlight_enabled: bool,
    #[serde(default)]
    pub fn_swap_candidate: bool,
    #[serde(default)]
    pub fn_swap_enabled: bool,
}

/// Why the daemon is running in read-only Standby Mode instead of Active Mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StandbyReason {
    UnsupportedBoard,
    WmiUnavailable,
}

/// Status returned by `GetStatus` when the daemon is in read-only Standby Mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StandbyStatus {
    pub reason: StandbyReason,
    pub firmware: String,
    pub smbios_model: String,
    pub smbios_board_id: String,
    pub known_prefixes: Vec<String>,
    pub boards_dir: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_trial_revert_reason: Option<String>,
    /// Onboarding progress (Standby / Probed / Verified).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub onboarding: Option<OnboardingSummary>,
}

/// Wire representation of fan RPM decoding formula.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RpmFormulaWire {
    PeriodDivisor,
    LinearFactor,
}

/// Active onboarding trial status (in-memory only, auto-reverts unless committed).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnboardingTrialStatus {
    pub remaining_secs: u64,
    pub board_id: String,
    pub firmware: String,
    pub rpm_formula: RpmFormulaWire,
    pub gpu_fan: bool,
}

/// Result of admin-gated onboarding write & RPM-formula verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnboardVerifyReport {
    pub probe_id: String,
    pub write_checks_ok: bool,
    pub detected_rpm_formula: Option<RpmFormulaWire>,
    pub ambiguous_rpm: bool,
    pub cpu_raw_before: u16,
    pub cpu_raw_during: u16,
    pub markdown: String,
}

/// Static feature set of the active board, returned by `get_capabilities`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardCapabilities {
    pub board_id: String,
    pub model: String,
    pub firmware: String,
    pub fan_count: u8,
    pub min_speed: u8,
    pub max_speed: u8,
    pub has_gpu_fan: bool,
    pub gpu_curve_writable: bool,
    /// Inclusive charge-limit range (%); `None` if unsupported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charge_limit_range: Option<(u8, u8)>,
    /// Highest keyboard backlight level; `None` if unsupported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keyboard_backlight_max: Option<u8>,
    pub has_fn_swap: bool,
    pub has_webcam: bool,
    pub has_usb_share: bool,
    /// Inclusive GPU fan speed range (board units); `None` on single-fan boards.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_speed_range: Option<(u8, u8)>,
}

/// Machine-readable error returned in [`Response::Error`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtocolError {
    /// Stable `snake_case` code, e.g. `"bad_request"`, see [`error_codes`].
    pub code: String,
    pub message: String,
}

impl ProtocolError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for ProtocolError {}

/// Well-known [`ProtocolError::code`] values.
pub mod error_codes {
    /// Line was not valid JSON or not a known request.
    pub const BAD_REQUEST: &str = "bad_request";
    /// Line exceeded [`super::MAX_LINE_BYTES`].
    pub const LINE_TOO_LONG: &str = "line_too_long";
    /// EC backend failure (WMI error, timeout, ...).
    pub const BACKEND: &str = "backend";
    /// A write was not confirmed by read-back.
    pub const VERIFICATION_FAILED: &str = "verification_failed";
    /// Firmware does not match the loaded board profile.
    pub const UNSUPPORTED_FIRMWARE: &str = "unsupported_firmware";
    /// Request is valid but not supported by this daemon/board.
    pub const UNSUPPORTED: &str = "unsupported";
    /// Unexpected internal error.
    pub const INTERNAL: &str = "internal";
    /// `reload_config`: the file could not be read, parsed or validated.
    /// The running configuration is unchanged.
    pub const INVALID_CONFIG: &str = "invalid_config";
    /// A request argument is out of range for this board.
    pub const INVALID_ARGUMENT: &str = "invalid_argument";
    /// The request is valid but cannot run in the current state
    /// (e.g. `start_top_up` on battery power).
    pub const PRECONDITION_FAILED: &str = "precondition_failed";
    /// Caller is not an elevated local Administrator.
    pub const ADMIN_REQUIRED: &str = "admin_required";
    /// Daemon is in read-only Standby Mode (or uncommitted Trial Mode).
    pub const STANDBY_MODE: &str = "standby_mode";
}

// ---------------------------------------------------------------------------
// Request / Response
// ---------------------------------------------------------------------------

/// Client -> daemon message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    Ping,
    GetStatus,
    /// Return control to the automatic policy, cancelling any active override.
    SetAutoMode,
    SetShiftMode {
        mode: ShiftMode,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration: Option<OverrideDuration>,
    },
    SetNoiseBudget {
        budget: NoiseBudget,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration: Option<OverrideDuration>,
    },
    SetCoolerBoost {
        enabled: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration: Option<OverrideDuration>,
    },
    /// Re-read the EC and compare it against the daemon's intended state.
    VerifyState,
    PushContextHint(ContextHint),
    /// Re-read and validate `config.toml`; apply it atomically on success.
    ReloadConfig,
    /// Validate, canonically re-serialize, write `config.toml`, and apply it atomically.
    SaveConfig {
        toml: String,
    },
    /// Persistently set the battery charge limit (cancels any top-up).
    SetChargeLimit {
        percent: u8,
    },
    /// Charge to `target_pct` (default `100%`) once, then restore `revert_pct`
    /// (or the current limit) when reached or when AC is unplugged.
    StartTopUp {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_pct: Option<u8>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        revert_pct: Option<u8>,
    },
    /// Abort a top-up and restore its revert limit now.
    CancelTopUp,
    SetKeyboardBacklight {
        level: u8,
    },
    SetFnSwap {
        swapped: bool,
    },
    /// Read-only hardware probe of the live EC (never writes).
    ProbeHardware,
    /// Temporarily apply `curve` (for calibration). The daemon clamps
    /// `ttl_secs` to `1..=30`; the preview ends on expiry, at CPU >= 90 °C,
    /// under Bag Guard, or on `set_auto_mode`, and Auto-Mode resumes.
    PreviewCurve {
        curve: FanCurveSpec,
        ttl_secs: u64,
        /// Fan bank to preview on; omitted means [`FanTarget::Cpu`].
        #[serde(default)]
        fan: FanTarget,
    },
    /// Return the active board's [`BoardCapabilities`].
    GetCapabilities,
    /// Read-only hardware probe with optional 256-byte EC RAM dump.
    ProbeHardwareEx {
        #[serde(default)]
        include_ec_dump: bool,
    },
    /// Admin-only: run reversible write-checks + RPM-formula pulse on a cached probe.
    OnboardVerify {
        probe_id: String,
        #[serde(default)]
        include_ec_dump: bool,
    },
    /// Admin-only: start an in-memory Trial Mode with conservative defaults.
    OnboardStartTrial {
        probe_id: String,
        gpu_fan: bool,
        rpm_formula: RpmFormulaWire,
        /// Trial window in seconds; the daemon clamps it to `30..=300`
        /// (default 180).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_secs: Option<u32>,
    },
    /// Admin-only: persist the active Trial Mode board to `boards/drafts/`.
    OnboardCommit,
    /// Admin-only: revert Trial Mode or a draft board back to EC Auto + Standby.
    OnboardRevert,
    /// Admin-only (draft board active): reversibly write-test one optional
    /// feature register and restore it.
    OnboardTestFeature {
        feature: OptionalFeature,
    },
    /// Admin-only (draft board active): enable (requires a passed
    /// `onboard_test_feature`) or disable an optional feature on the draft.
    OnboardSetFeature {
        feature: OptionalFeature,
        enabled: bool,
    },
}

/// Daemon -> client message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    Pong {
        version: String,
        #[serde(default = "default_wire_protocol_version")]
        protocol_version: u32,
    },
    Status(StatusSnapshot),
    Applied(VerificationReceipt),
    Verified(VerificationReceipt),
    HintAccepted,
    /// `reload_config` succeeded and the new configuration is live.
    ConfigReloaded {
        #[serde(default)]
        note: Option<String>,
    },
    /// Result of `probe_hardware`: a draft `boards/<slug>.toml` and a
    /// Markdown hardware report.
    ProbeReport {
        draft_toml: String,
        markdown: String,
        firmware: String,
        board_id: String,
        fan_count: u8,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        probe_id: Option<String>,
    },
    /// Result of `get_capabilities`.
    Capabilities(BoardCapabilities),
    /// Daemon is running in read-only Standby Mode (no EC writes).
    Standby(StandbyStatus),
    /// Result of `onboard_verify`.
    OnboardVerified(OnboardVerifyReport),
    /// Result of `onboard_start_trial`.
    TrialStarted(OnboardingTrialStatus),
    /// Result of `onboard_commit`.
    BoardCommitted {
        path: String,
        board_id: String,
        firmware: String,
    },
    /// Result of `onboard_revert`.
    BoardReverted {
        note: String,
    },
    /// Result of `onboard_test_feature`.
    FeatureTested(OptionalFeatureTestReport),
    /// Result of `onboard_set_feature`.
    FeatureUpdated {
        feature: OptionalFeature,
        enabled: bool,
        path: String,
        note: String,
    },
    Error(ProtocolError),
}

impl Response {
    pub fn pong() -> Self {
        Response::Pong {
            version: PROTOCOL_VERSION.to_owned(),
            protocol_version: WIRE_PROTOCOL_VERSION,
        }
    }

    pub fn error(code: impl Into<String>, message: impl Into<String>) -> Self {
        Response::Error(ProtocolError::new(code, message))
    }
}

// ---------------------------------------------------------------------------
// Framing helpers
// ---------------------------------------------------------------------------

/// Serialises `msg` as a single JSON line terminated by `\n`.
///
/// `serde_json` never emits raw newlines in compact mode (they are escaped
/// inside strings), so the output is always exactly one frame.
pub fn encode_line<T: Serialize>(msg: &T) -> serde_json::Result<String> {
    let mut s = serde_json::to_string(msg)?;
    s.push('\n');
    Ok(s)
}

/// Parses one frame. Trailing `\r\n` / `\n` and surrounding whitespace are ignored.
pub fn decode_line<'a, T: Deserialize<'a>>(line: &'a str) -> serde_json::Result<T> {
    serde_json::from_str(line.trim())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde::de::DeserializeOwned;
    use serde_json::{json, Value};
    use std::fmt::Debug;

    fn roundtrip<T>(v: &T) -> T
    where
        T: Serialize + DeserializeOwned + PartialEq + Debug,
    {
        let line = encode_line(v).expect("serialize");
        assert!(line.ends_with('\n'));
        assert_eq!(line.matches('\n').count(), 1, "frame must be one line");
        let back: T = decode_line(&line).expect("deserialize");
        assert_eq!(&back, v);
        back
    }

    fn sample_receipt() -> VerificationReceipt {
        VerificationReceipt {
            verified: true,
            operations: vec![
                RegisterVerification {
                    reg: 0xD2,
                    before: 0xC0,
                    expected: 0xC1,
                    actual: 0xC1,
                    retries: 0,
                },
                RegisterVerification {
                    reg: 0x98,
                    before: 0x02,
                    expected: 0x82,
                    actual: 0x82,
                    retries: 1,
                },
            ],
            note: Some("line1\nline2 \"quoted\"".into()),
        }
    }

    fn sample_telemetry() -> TelemetrySnapshot {
        TelemetrySnapshot {
            firmware: "14C4EMS1.116".into(),
            cpu_temp_c: 61,
            fan_pct: 42,
            fan_rpm: 3120,
            shift_mode: ShiftMode::Balanced,
            fan_mode: FanMode::Auto,
            cooler_boost: false,
            ac_online: true,
            battery_pct: 87,
            charge_rate_mw: -12_345,
            cpu_util_pct: 17.25,
            charge_limit_pct: Some(60),
            keyboard_backlight: Some(0),
            fn_swapped: Some(false),
            gpu_temp_c: None,
            gpu_fan_pct: None,
            gpu_fan_rpm: None,
            battery_design_capacity_mwh: None,
            battery_full_capacity_mwh: None,
            battery_health_pct: None,
            battery_cycle_count: None,
            os_epp_percent: None,
            os_boost_mode: None,
            os_autonomous_mode: None,
            os_max_cpu_pct: None,
            os_power_overlay: None,
            cpu_freq_mhz: None,
            cpu_perf_pct: None,
            cpu_throttled: false,
        }
    }

    fn sample_status() -> StatusSnapshot {
        StatusSnapshot {
            telemetry: sample_telemetry(),
            auto_mode_enabled: true,
            noise_budget: NoiseBudget::Balanced,
            presence: PresenceState::IdlePresent,
            blend_t: 0.375,
            active_override_remaining_secs: Some(120),
            reason: "idle, quiet budget".into(),
            last_receipt: Some(sample_receipt()),
            top_up_active: true,
            top_up_revert_pct: Some(60),
            top_up_target_pct: Some(100),
            state_warning: None,
            trial: None,
            onboarding: None,
        }
    }

    fn sample_onboarding(phase: OnboardingPhase) -> OnboardingSummary {
        OnboardingSummary {
            phase,
            probe_id: Some("probe-1".into()),
            firmware: "16V5EMS1.107".into(),
            board_id: "MS-16V5".into(),
            fan_count: 2,
            write_checks_ok: Some(true),
            detected_rpm_formula: Some(RpmFormulaWire::PeriodDivisor),
            ambiguous_rpm: false,
            cpu_raw_before: Some(180),
            cpu_raw_during: Some(95),
            last_revert_reason: Some("trial expired".into()),
            draft_path: None,
            optional_candidates: None,
        }
    }

    #[test]
    fn onboarding_summary_roundtrip() {
        for (phase, name) in [
            (OnboardingPhase::Standby, "standby"),
            (OnboardingPhase::Probed, "probed"),
            (OnboardingPhase::Verified, "verified"),
            (OnboardingPhase::Trial, "trial"),
            (OnboardingPhase::DraftActive, "draft_active"),
        ] {
            assert_eq!(serde_json::to_value(phase).unwrap(), json!(name));
            roundtrip(&phase);
            roundtrip(&sample_onboarding(phase));
        }

        // Minimal summary: optional fields omitted on the wire and default back.
        let bare = OnboardingSummary {
            phase: OnboardingPhase::Standby,
            probe_id: None,
            firmware: "X".into(),
            board_id: "Y".into(),
            fan_count: 1,
            write_checks_ok: None,
            detected_rpm_formula: None,
            ambiguous_rpm: false,
            cpu_raw_before: None,
            cpu_raw_during: None,
            last_revert_reason: None,
            draft_path: None,
            optional_candidates: None,
        };
        let v = serde_json::to_value(&bare).unwrap();
        assert!(v.get("probe_id").is_none());
        assert!(v.get("draft_path").is_none());
        assert!(v.get("optional_candidates").is_none());
        roundtrip(&bare);

        // Draft summary with optional-feature candidates.
        let draft = OnboardingSummary {
            optional_candidates: Some(OptionalFeatureCandidates {
                charge_limit_reg: Some(0xD7),
                charge_limit_enabled: true,
                keyboard_backlight_candidate: true,
                keyboard_backlight_enabled: false,
                fn_swap_candidate: false,
                fn_swap_enabled: false,
            }),
            ..sample_onboarding(OnboardingPhase::DraftActive)
        };
        let v = serde_json::to_value(&draft).unwrap();
        assert_eq!(v["optional_candidates"]["charge_limit_reg"], 0xD7);
        roundtrip(&draft);
        roundtrip(&OptionalFeatureCandidates::default());

        // StatusSnapshot / StandbyStatus carry it optionally.
        let status = StatusSnapshot {
            onboarding: Some(sample_onboarding(OnboardingPhase::Trial)),
            ..sample_status()
        };
        assert_eq!(
            serde_json::to_value(&status).unwrap()["onboarding"]["phase"],
            "trial"
        );
        roundtrip(&status);
        let v = serde_json::to_value(sample_status()).unwrap();
        assert!(v.get("onboarding").is_none());

        let sb = StandbyStatus {
            reason: StandbyReason::UnsupportedBoard,
            firmware: "16V5EMS1.107".into(),
            smbios_model: "Stealth 16".into(),
            smbios_board_id: "MS-16V5".into(),
            known_prefixes: vec![],
            boards_dir: "boards".into(),
            last_trial_revert_reason: None,
            onboarding: Some(sample_onboarding(OnboardingPhase::Verified)),
        };
        roundtrip(&Response::Standby(sb.clone()));
        // A Phase-1 daemon payload without `onboarding` still parses.
        let mut v = serde_json::to_value(&sb).unwrap();
        v.as_object_mut().unwrap().remove("onboarding");
        let back: StandbyStatus = serde_json::from_value(v).unwrap();
        assert_eq!(back.onboarding, None);
    }

    fn sample_capabilities() -> BoardCapabilities {
        BoardCapabilities {
            board_id: "MS-14C4".into(),
            model: "Prestige 14Evo A11M".into(),
            firmware: "14C4EMS1.116".into(),
            fan_count: 1,
            min_speed: 0,
            max_speed: 150,
            has_gpu_fan: false,
            gpu_curve_writable: false,
            charge_limit_range: Some((50, 100)),
            keyboard_backlight_max: Some(3),
            has_fn_swap: true,
            has_webcam: true,
            has_usb_share: false,
            gpu_speed_range: None,
        }
    }

    #[test]
    fn gpu_telemetry_roundtrip() {
        // Present: all three fields serialize and round-trip.
        let with = TelemetrySnapshot {
            gpu_temp_c: Some(62),
            gpu_fan_pct: Some(48),
            gpu_fan_rpm: Some(3400),
            ..sample_telemetry()
        };
        let v = serde_json::to_value(&with).unwrap();
        assert_eq!(v["gpu_temp_c"], 62);
        assert_eq!(v["gpu_fan_pct"], 48);
        assert_eq!(v["gpu_fan_rpm"], 3400);
        roundtrip(&with);

        // Fan present but dGPU asleep: only the temperature is absent.
        let asleep = TelemetrySnapshot {
            gpu_temp_c: None,
            ..with.clone()
        };
        let v = serde_json::to_value(&asleep).unwrap();
        assert!(v.get("gpu_temp_c").is_none());
        assert_eq!(v["gpu_fan_rpm"], 3400);
        roundtrip(&asleep);

        // Absent: omitted on the wire, and old payloads parse as `None`.
        let without = sample_telemetry();
        let v = serde_json::to_value(&without).unwrap();
        assert!(v.get("gpu_temp_c").is_none());
        assert!(v.get("gpu_fan_pct").is_none());
        assert!(v.get("gpu_fan_rpm").is_none());
        let back: TelemetrySnapshot = serde_json::from_value(v).unwrap();
        assert_eq!(
            (back.gpu_temp_c, back.gpu_fan_pct, back.gpu_fan_rpm),
            (None, None, None)
        );
        roundtrip(&without);
    }

    #[test]
    fn battery_health_roundtrip() {
        let with = TelemetrySnapshot {
            battery_design_capacity_mwh: Some(52_000),
            battery_full_capacity_mwh: Some(47_840),
            battery_health_pct: Some(92.0),
            battery_cycle_count: Some(143),
            os_epp_percent: Some(50),
            os_boost_mode: Some(2),
            ..sample_telemetry()
        };
        let v = serde_json::to_value(&with).unwrap();
        assert_eq!(v["battery_design_capacity_mwh"], 52_000);
        assert_eq!(v["battery_full_capacity_mwh"], 47_840);
        assert_eq!(v["battery_health_pct"], 92.0);
        assert_eq!(v["battery_cycle_count"], 143);
        assert_eq!(v["os_epp_percent"], 50);
        assert_eq!(v["os_boost_mode"], 2);
        roundtrip(&with);
        roundtrip(&StatusSnapshot {
            telemetry: with,
            ..sample_status()
        });

        // Partially known (e.g. no cycle count from the firmware).
        let partial = TelemetrySnapshot {
            battery_design_capacity_mwh: Some(52_000),
            battery_full_capacity_mwh: Some(53_000),
            battery_health_pct: Some(101.92),
            ..sample_telemetry()
        };
        let v = serde_json::to_value(&partial).unwrap();
        assert!(v.get("battery_cycle_count").is_none());
        roundtrip(&partial);
    }

    #[test]
    fn battery_health_omitted_is_backward_compatible() {
        let without = sample_telemetry();
        let v = serde_json::to_value(&without).unwrap();
        for k in [
            "battery_design_capacity_mwh",
            "battery_full_capacity_mwh",
            "battery_health_pct",
            "battery_cycle_count",
        ] {
            assert!(v.get(k).is_none(), "{k}");
        }
        // A pre-Phase-13 daemon payload parses with every field `None`.
        let back: TelemetrySnapshot = serde_json::from_value(v).unwrap();
        assert_eq!(back, without);
        assert_eq!(
            (
                back.battery_design_capacity_mwh,
                back.battery_full_capacity_mwh,
                back.battery_health_pct,
                back.battery_cycle_count
            ),
            (None, None, None, None)
        );
        let status: StatusSnapshot =
            serde_json::from_value(serde_json::to_value(sample_status()).unwrap()).unwrap();
        assert_eq!(status.telemetry.battery_health_pct, None);
    }

    #[test]
    fn os_autonomous_mode_roundtrip_and_backward_compatible() {
        let with = TelemetrySnapshot {
            os_autonomous_mode: Some(true),
            ..sample_telemetry()
        };
        let v = serde_json::to_value(&with).unwrap();
        assert_eq!(v["os_autonomous_mode"], true);
        roundtrip(&with);
        roundtrip(&TelemetrySnapshot {
            os_autonomous_mode: Some(false),
            ..sample_telemetry()
        });

        // Omitted when unknown; an older daemon payload without the key parses as `None`.
        let without = sample_telemetry();
        let mut v = serde_json::to_value(&without).unwrap();
        assert!(v.get("os_autonomous_mode").is_none());
        v.as_object_mut().unwrap().remove("os_autonomous_mode");
        let back: TelemetrySnapshot = serde_json::from_value(v).unwrap();
        assert_eq!(back.os_autonomous_mode, None);
        assert_eq!(back, without);
    }

    #[test]
    fn os_max_cpu_and_overlay_roundtrip_and_backward_compatible() {
        let with = TelemetrySnapshot {
            os_max_cpu_pct: Some(80),
            os_power_overlay: Some("best_power_efficiency".into()),
            ..sample_telemetry()
        };
        let v = serde_json::to_value(&with).unwrap();
        assert_eq!(v["os_max_cpu_pct"], 80);
        assert_eq!(v["os_power_overlay"], "best_power_efficiency");
        roundtrip(&with);
        roundtrip(&StatusSnapshot {
            telemetry: with,
            ..sample_status()
        });

        // Omitted when unknown; an older daemon payload without the keys parses as `None`.
        let without = sample_telemetry();
        let mut v = serde_json::to_value(&without).unwrap();
        assert!(v.get("os_max_cpu_pct").is_none());
        assert!(v.get("os_power_overlay").is_none());
        let obj = v.as_object_mut().unwrap();
        obj.remove("os_max_cpu_pct");
        obj.remove("os_power_overlay");
        let back: TelemetrySnapshot = serde_json::from_value(v).unwrap();
        assert_eq!(back.os_max_cpu_pct, None);
        assert_eq!(back.os_power_overlay, None);
        assert_eq!(back, without);
    }

    #[test]
    fn cpu_clock_and_throttle_roundtrip_and_backward_compatible() {
        let with = TelemetrySnapshot {
            cpu_freq_mhz: Some(1470),
            cpu_perf_pct: Some(49.0),
            cpu_throttled: true,
            ..sample_telemetry()
        };
        let v = serde_json::to_value(&with).unwrap();
        assert_eq!(v["cpu_freq_mhz"], 1470);
        assert_eq!(v["cpu_perf_pct"], 49.0);
        assert_eq!(v["cpu_throttled"], true);
        roundtrip(&with);

        // Omitted when unknown / not throttled; an older daemon payload
        // without the keys parses with the defaults.
        let without = sample_telemetry();
        let v = serde_json::to_value(&without).unwrap();
        for k in ["cpu_freq_mhz", "cpu_perf_pct", "cpu_throttled"] {
            assert!(v.get(k).is_none(), "{k}");
        }
        let back: TelemetrySnapshot = serde_json::from_value(v).unwrap();
        assert_eq!(back, without);
        assert!(!back.cpu_throttled);
    }

    #[test]
    fn fan_target_wire_names() {
        assert_eq!(FanTarget::default(), FanTarget::Cpu);
        assert_eq!(serde_json::to_value(FanTarget::Cpu).unwrap(), json!("cpu"));
        assert_eq!(serde_json::to_value(FanTarget::Gpu).unwrap(), json!("gpu"));
        roundtrip(&FanTarget::Cpu);
        roundtrip(&FanTarget::Gpu);
    }

    #[test]
    fn preview_curve_gpu_target_and_backward_compat() {
        let gpu = Request::PreviewCurve {
            curve: sample_curve(),
            ttl_secs: 15,
            fan: FanTarget::Gpu,
        };
        let v = serde_json::to_value(&gpu).unwrap();
        assert_eq!(v["fan"], "gpu");
        roundtrip(&gpu);

        // A pre-Phase-12 client omits `fan`: it means the CPU fan.
        let old: Request = decode_line(
            r#"{"type":"preview_curve","curve":{"up_thresholds":[40,50,60,70,85,90],"down_deltas":[4,4,4,4,4,3],"speeds":[40,40,40,40,40,100,130]},"ttl_secs":10}"#,
        )
        .unwrap();
        assert_eq!(
            old,
            Request::PreviewCurve {
                curve: sample_curve(),
                ttl_secs: 10,
                fan: FanTarget::Cpu,
            }
        );
        assert!(decode_line::<Request>(
            r#"{"type":"preview_curve","curve":{"up_thresholds":[40,50,60,70,85,90],"down_deltas":[4,4,4,4,4,3],"speeds":[40,40,40,40,40,100,130]},"ttl_secs":10,"fan":"chipset"}"#
        )
        .is_err());
    }

    #[test]
    fn capabilities_gpu_speed_range_is_optional() {
        let with = BoardCapabilities {
            fan_count: 2,
            has_gpu_fan: true,
            gpu_curve_writable: true,
            gpu_speed_range: Some((0, 150)),
            ..sample_capabilities()
        };
        let v = serde_json::to_value(&with).unwrap();
        assert_eq!(v["gpu_speed_range"], json!([0, 150]));
        roundtrip(&with);
        roundtrip(&Response::Capabilities(with));

        let without = sample_capabilities();
        let v = serde_json::to_value(&without).unwrap();
        assert!(v.get("gpu_speed_range").is_none());
        assert_eq!(
            serde_json::from_value::<BoardCapabilities>(v).unwrap(),
            without
        );
        roundtrip(&without);
    }

    #[test]
    fn capabilities_roundtrip() {
        assert_eq!(
            serde_json::to_value(Request::GetCapabilities).unwrap(),
            json!({"type": "get_capabilities"})
        );
        roundtrip(&Request::GetCapabilities);

        let caps = sample_capabilities();
        let r = Response::Capabilities(caps.clone());
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["type"], "capabilities");
        assert_eq!(v["charge_limit_range"], json!([50, 100]));
        roundtrip(&r);

        // Optional ranges are omitted when absent and default to `None`.
        let bare = BoardCapabilities {
            charge_limit_range: None,
            keyboard_backlight_max: None,
            ..caps
        };
        let v = serde_json::to_value(Response::Capabilities(bare.clone())).unwrap();
        assert!(v.get("charge_limit_range").is_none());
        assert!(v.get("keyboard_backlight_max").is_none());
        assert_eq!(
            serde_json::from_value::<Response>(v).unwrap(),
            Response::Capabilities(bare)
        );
    }

    #[test]
    fn pong_v1_defaults_protocol_version_to_1() {
        let r: Response = decode_line(r#"{"type":"pong","version":"0.1.0"}"#).unwrap();
        assert_eq!(
            r,
            Response::Pong {
                version: "0.1.0".into(),
                protocol_version: 1
            }
        );
    }

    #[test]
    fn pong_v2_carries_protocol_version() {
        let r: Response =
            decode_line(r#"{"type":"pong","version":"0.2.0","protocol_version":2}"#).unwrap();
        assert!(matches!(
            r,
            Response::Pong {
                protocol_version: 2,
                ..
            }
        ));
        assert_eq!(
            serde_json::to_value(Response::pong()).unwrap(),
            json!({"type": "pong", "version": PROTOCOL_VERSION, "protocol_version": WIRE_PROTOCOL_VERSION})
        );
    }

    #[test]
    fn status_state_warning_is_optional() {
        let without = sample_status();
        let v = serde_json::to_value(&without).unwrap();
        assert!(v.get("state_warning").is_none());
        assert_eq!(
            serde_json::from_value::<StatusSnapshot>(v).unwrap(),
            without
        );

        let with = StatusSnapshot {
            state_warning: Some("EC backend degraded".into()),
            ..sample_status()
        };
        let v = serde_json::to_value(&with).unwrap();
        assert_eq!(v["state_warning"], "EC backend degraded");
        roundtrip(&with);
    }

    #[test]
    fn all_enums_roundtrip_with_snake_case_names() {
        let shift = [
            (ShiftMode::MaxBattery, "max_battery"),
            (ShiftMode::Silent, "silent"),
            (ShiftMode::Balanced, "balanced"),
            (ShiftMode::HighPerformance, "high_performance"),
        ];
        for (v, name) in shift {
            assert_eq!(serde_json::to_value(v).unwrap(), json!(name));
            roundtrip(&v);
        }
        let fan = [
            (FanMode::Auto, "auto"),
            (FanMode::Silent, "silent"),
            (FanMode::Basic, "basic"),
            (FanMode::Advanced, "advanced"),
        ];
        for (v, name) in fan {
            assert_eq!(serde_json::to_value(v).unwrap(), json!(name));
            roundtrip(&v);
        }
        let budget = [
            (NoiseBudget::Quiet, "quiet"),
            (NoiseBudget::Balanced, "balanced"),
            (NoiseBudget::Uncapped, "uncapped"),
        ];
        for (v, name) in budget {
            assert_eq!(serde_json::to_value(v).unwrap(), json!(name));
            roundtrip(&v);
        }
        let presence = [
            (PresenceState::Active, "active"),
            (PresenceState::IdlePresent, "idle_present"),
            (PresenceState::Away, "away"),
            (PresenceState::Locked, "locked"),
            (PresenceState::BagGuard, "bag_guard"),
        ];
        for (v, name) in presence {
            assert_eq!(serde_json::to_value(v).unwrap(), json!(name));
            roundtrip(&v);
        }
        assert_eq!(ShiftMode::ALL.len(), 4);
        assert_eq!(FanMode::ALL.len(), 4);
    }

    #[test]
    fn override_duration_wire_forms() {
        let cases = [
            (OverrideDuration::ForSecs(300), json!({"for_secs": 300})),
            (
                OverrideDuration::ForSecs(u64::MAX),
                json!({"for_secs": u64::MAX}),
            ),
            (OverrideDuration::UntilIdle, json!("until_idle")),
            (OverrideDuration::Indefinite, json!("indefinite")),
        ];
        for (v, wire) in cases {
            assert_eq!(serde_json::to_value(v).unwrap(), wire);
            roundtrip(&v);
        }
    }

    #[test]
    fn override_spec_roundtrip() {
        roundtrip(&OverrideSpec {
            mode: Some(ShiftMode::HighPerformance),
            budget: Some(NoiseBudget::Uncapped),
            cooler_boost: Some(true),
            duration: OverrideDuration::ForSecs(60),
        });
        let empty = OverrideSpec {
            mode: None,
            budget: None,
            cooler_boost: None,
            duration: OverrideDuration::Indefinite,
        };
        roundtrip(&empty);
        // Optional fields may be omitted entirely.
        let parsed: OverrideSpec =
            serde_json::from_value(json!({"duration": "indefinite"})).unwrap();
        assert_eq!(parsed, empty);
    }

    #[test]
    fn hints_roundtrip() {
        roundtrip(&ContextHint {
            source: "session-agent".into(),
            budget_override: Some(NoiseBudget::Quiet),
            ttl_secs: 900,
        });
        roundtrip(&ContextHint {
            source: String::new(),
            budget_override: None,
            ttl_secs: 0,
        });
        roundtrip(&OsPowerHint {
            epp_percent: Some(33),
            boost_enabled: Some(false),
            boost_mode: Some(2),
            max_cpu_pct: Some(80),
        });
        let p: OsPowerHint = serde_json::from_value(json!({})).unwrap();
        assert_eq!(
            p,
            OsPowerHint {
                epp_percent: None,
                boost_enabled: None,
                boost_mode: None,
                max_cpu_pct: None,
            }
        );
    }

    #[test]
    fn os_power_hint_max_cpu_roundtrip_and_backward_compatible() {
        let with = OsPowerHint {
            epp_percent: Some(70),
            boost_enabled: None,
            boost_mode: Some(1),
            max_cpu_pct: Some(50),
        };
        let v = serde_json::to_value(&with).unwrap();
        assert_eq!(v["max_cpu_pct"], 50);
        roundtrip(&with);

        // Omitted when `None`; an older payload without the key parses as `None`.
        let without = OsPowerHint {
            max_cpu_pct: None,
            ..with.clone()
        };
        let v = serde_json::to_value(&without).unwrap();
        assert!(v.get("max_cpu_pct").is_none());
        let back: OsPowerHint =
            serde_json::from_value(json!({"epp_percent": 70, "boost_mode": 1})).unwrap();
        assert_eq!(back.max_cpu_pct, None);
        assert_eq!(back, without);
    }

    #[test]
    fn receipts_roundtrip() {
        let r = sample_receipt();
        roundtrip(&r);
        roundtrip(&r.operations[0]);
        let built = VerificationReceipt::from_operations(r.operations.clone());
        assert!(built.verified);
        let bad = VerificationReceipt::from_operations(vec![RegisterVerification {
            reg: 1,
            before: 0,
            expected: 2,
            actual: 3,
            retries: 1,
        }])
        .with_note("mismatch");
        assert!(!bad.verified);
        roundtrip(&bad);
        assert!(VerificationReceipt::from_operations(vec![]).verified);
    }

    #[test]
    fn telemetry_and_status_roundtrip() {
        roundtrip(&sample_telemetry());
        roundtrip(&sample_status());
        let mut minimal = sample_status();
        minimal.active_override_remaining_secs = None;
        minimal.last_receipt = None;
        minimal.top_up_active = false;
        minimal.top_up_revert_pct = None;
        minimal.top_up_target_pct = None;
        minimal.telemetry.charge_limit_pct = None;
        minimal.telemetry.keyboard_backlight = None;
        minimal.telemetry.fn_swapped = None;
        roundtrip(&minimal);
    }

    #[test]
    fn phase5_payloads_without_new_fields_still_parse() {
        // A pre-Phase-6 daemon omits every new field.
        let mut v = serde_json::to_value(sample_status()).unwrap();
        let o = v.as_object_mut().unwrap();
        o.remove("top_up_active");
        o.remove("top_up_revert_pct");
        let t = o.get_mut("telemetry").unwrap().as_object_mut().unwrap();
        t.remove("charge_limit_pct");
        t.remove("keyboard_backlight");
        t.remove("fn_swapped");
        let s: StatusSnapshot = serde_json::from_value(v).unwrap();
        assert!(!s.top_up_active);
        assert_eq!(s.top_up_revert_pct, None);
        assert_eq!(s.telemetry.charge_limit_pct, None);
        assert_eq!(s.telemetry.keyboard_backlight, None);
        assert_eq!(s.telemetry.fn_swapped, None);
    }

    #[test]
    fn protocol_error_roundtrip_and_display() {
        let e = ProtocolError::new(error_codes::BAD_REQUEST, "nope");
        roundtrip(&e);
        assert_eq!(e.to_string(), "bad_request: nope");
    }

    #[test]
    fn every_request_variant_roundtrips() {
        let all = vec![
            Request::Ping,
            Request::GetStatus,
            Request::SetAutoMode,
            Request::SetShiftMode {
                mode: ShiftMode::Silent,
                duration: None,
            },
            Request::SetShiftMode {
                mode: ShiftMode::HighPerformance,
                duration: Some(OverrideDuration::ForSecs(600)),
            },
            Request::SetNoiseBudget {
                budget: NoiseBudget::Quiet,
                duration: Some(OverrideDuration::UntilIdle),
            },
            Request::SetNoiseBudget {
                budget: NoiseBudget::Uncapped,
                duration: None,
            },
            Request::SetCoolerBoost {
                enabled: true,
                duration: Some(OverrideDuration::Indefinite),
            },
            Request::SetCoolerBoost {
                enabled: false,
                duration: None,
            },
            Request::VerifyState,
            Request::PushContextHint(ContextHint {
                source: "session-agent".into(),
                budget_override: Some(NoiseBudget::Quiet),
                ttl_secs: 30,
            }),
            Request::ReloadConfig,
            Request::SaveConfig {
                toml: "default_noise_budget = \"quiet\"\n".into(),
            },
            Request::SetChargeLimit { percent: 60 },
            Request::StartTopUp {
                target_pct: None,
                revert_pct: None,
            },
            Request::StartTopUp {
                target_pct: Some(75),
                revert_pct: Some(60),
            },
            Request::CancelTopUp,
            Request::SetKeyboardBacklight { level: 3 },
            Request::SetFnSwap { swapped: true },
            Request::ProbeHardware,
            Request::PreviewCurve {
                curve: sample_curve(),
                ttl_secs: 10,
                fan: FanTarget::Cpu,
            },
            Request::PreviewCurve {
                curve: sample_curve(),
                ttl_secs: 10,
                fan: FanTarget::Gpu,
            },
            Request::GetCapabilities,
            Request::OnboardTestFeature {
                feature: OptionalFeature::ChargeLimit,
            },
            Request::OnboardTestFeature {
                feature: OptionalFeature::KeyboardBacklight,
            },
            Request::OnboardSetFeature {
                feature: OptionalFeature::FnSwap,
                enabled: true,
            },
            Request::OnboardSetFeature {
                feature: OptionalFeature::ChargeLimit,
                enabled: false,
            },
        ];
        for r in &all {
            roundtrip(r);
        }
        assert_eq!(
            serde_json::to_value(Request::OnboardTestFeature {
                feature: OptionalFeature::FnSwap
            })
            .unwrap(),
            json!({"type": "onboard_test_feature", "feature": "fn_swap"})
        );
        assert_eq!(
            serde_json::to_value(Request::OnboardSetFeature {
                feature: OptionalFeature::KeyboardBacklight,
                enabled: true
            })
            .unwrap(),
            json!({"type": "onboard_set_feature", "feature": "keyboard_backlight", "enabled": true})
        );
        for (f, name) in [
            (OptionalFeature::ChargeLimit, "charge_limit"),
            (OptionalFeature::KeyboardBacklight, "keyboard_backlight"),
            (OptionalFeature::FnSwap, "fn_swap"),
        ] {
            assert_eq!(serde_json::to_value(f).unwrap(), json!(name));
            roundtrip(&f);
        }
    }

    fn sample_curve() -> FanCurveSpec {
        FanCurveSpec {
            up_thresholds: [40, 50, 60, 70, 85, 90],
            down_deltas: [4, 4, 4, 4, 4, 3],
            speeds: [40, 40, 40, 40, 40, 100, 130],
        }
    }

    #[test]
    fn preview_curve_wire_format() {
        let r = Request::PreviewCurve {
            curve: sample_curve(),
            ttl_secs: 10,
            fan: FanTarget::Cpu,
        };
        let wire = json!({
            "type": "preview_curve",
            "curve": {
                "up_thresholds": [40, 50, 60, 70, 85, 90],
                "down_deltas": [4, 4, 4, 4, 4, 3],
                "speeds": [40, 40, 40, 40, 40, 100, 130]
            },
            "ttl_secs": 10,
            "fan": "cpu"
        });
        assert_eq!(serde_json::to_value(&r).unwrap(), wire);
        assert_eq!(serde_json::from_value::<Request>(wire).unwrap(), r);
        // Wrong array lengths / missing fields are rejected.
        assert!(decode_line::<Request>(
            r#"{"type":"preview_curve","curve":{"up_thresholds":[1,2,3],"down_deltas":[1,1,1,1,1,1],"speeds":[0,0,0,0,0,0,0]},"ttl_secs":5}"#
        )
        .is_err());
        assert!(decode_line::<Request>(r#"{"type":"preview_curve","ttl_secs":5}"#).is_err());
    }

    #[test]
    fn probe_wire_format() {
        assert_eq!(
            serde_json::to_value(Request::ProbeHardware).unwrap(),
            json!({"type": "probe_hardware"})
        );
        let r = Response::ProbeReport {
            draft_toml: "board_id = \"MS-14C4\"\n# \"quoted\" \\ path\n".into(),
            markdown: "## Hardware report\n\n| a | b |\n".into(),
            firmware: "14C4EMS1.116".into(),
            board_id: "MS-14C4".into(),
            fan_count: 1,
            probe_id: None,
        };
        assert_eq!(
            serde_json::to_value(&r).unwrap(),
            json!({
                "type": "probe_report",
                "draft_toml": "board_id = \"MS-14C4\"\n# \"quoted\" \\ path\n",
                "markdown": "## Hardware report\n\n| a | b |\n",
                "firmware": "14C4EMS1.116",
                "board_id": "MS-14C4",
                "fan_count": 1
            })
        );
        // Multi-line payloads still frame as exactly one line.
        roundtrip(&r);
        assert!(
            decode_line::<Response>("{\"type\":\"probe_report\",\"draft_toml\":\"\"}").is_err()
        );
    }

    #[test]
    fn every_response_variant_roundtrips() {
        let all = vec![
            Response::pong(),
            Response::Status(sample_status()),
            Response::Applied(sample_receipt()),
            Response::Verified(sample_receipt()),
            Response::HintAccepted,
            Response::ConfigReloaded { note: None },
            Response::ConfigReloaded {
                note: Some("default_noise_budget: balanced -> quiet".into()),
            },
            Response::error(error_codes::BACKEND, "WMI call failed"),
            Response::error(error_codes::INVALID_CONFIG, "expected `=`"),
            Response::ProbeReport {
                draft_toml: "fan_count = 2\n".into(),
                markdown: String::new(),
                firmware: "17S1IMS1.10A".into(),
                board_id: "MS-17S1".into(),
                fan_count: 2,
                probe_id: Some("probe-1".into()),
            },
            Response::Capabilities(sample_capabilities()),
            Response::Standby(StandbyStatus {
                reason: StandbyReason::UnsupportedBoard,
                firmware: "16V5EMS1.107".into(),
                smbios_model: "Stealth 16".into(),
                smbios_board_id: "MS-16V5".into(),
                known_prefixes: vec!["14C4EMS1.".into()],
                boards_dir: r"C:\ProgramData\msi-oxide-ec\boards".into(),
                last_trial_revert_reason: None,
                onboarding: None,
            }),
            Response::OnboardVerified(OnboardVerifyReport {
                probe_id: "probe-1".into(),
                write_checks_ok: true,
                detected_rpm_formula: Some(RpmFormulaWire::PeriodDivisor),
                ambiguous_rpm: false,
                cpu_raw_before: 180,
                cpu_raw_during: 95,
                markdown: "## Report".into(),
            }),
            Response::TrialStarted(OnboardingTrialStatus {
                remaining_secs: 180,
                board_id: "MS-16V5".into(),
                firmware: "16V5EMS1.107".into(),
                rpm_formula: RpmFormulaWire::PeriodDivisor,
                gpu_fan: false,
            }),
            Response::BoardCommitted {
                path: r"C:\ProgramData\msi-oxide-ec\boards\drafts\draft-ms-16v5.toml".into(),
                board_id: "MS-16V5".into(),
                firmware: "16V5EMS1.107".into(),
            },
            Response::BoardReverted {
                note: "reverted to standby".into(),
            },
            Response::FeatureTested(OptionalFeatureTestReport {
                feature: OptionalFeature::FnSwap,
                reg: 0xE8,
                original: 0x05,
                test_value: 0x15,
                read_back: 0x15,
                restored_value: 0x05,
                passive_candidate: true,
                writable: true,
                restored: true,
                note: "ok".into(),
            }),
            Response::FeatureUpdated {
                feature: OptionalFeature::ChargeLimit,
                enabled: true,
                path: r"C:\ProgramData\msi-oxide-ec\boards\drafts\draft-ms-16v5.toml".into(),
                note: "charge limit enabled at 0xD7".into(),
            },
        ];
        for r in &all {
            roundtrip(r);
        }
    }

    #[test]
    fn request_wire_format_is_stable() {
        let cases: Vec<(Request, Value)> = vec![
            (Request::Ping, json!({"type": "ping"})),
            (Request::GetStatus, json!({"type": "get_status"})),
            (Request::SetAutoMode, json!({"type": "set_auto_mode"})),
            (
                Request::SetShiftMode {
                    mode: ShiftMode::Silent,
                    duration: None,
                },
                json!({"type": "set_shift_mode", "mode": "silent"}),
            ),
            (
                Request::SetNoiseBudget {
                    budget: NoiseBudget::Quiet,
                    duration: Some(OverrideDuration::ForSecs(60)),
                },
                json!({"type": "set_noise_budget", "budget": "quiet", "duration": {"for_secs": 60}}),
            ),
            (
                Request::SetCoolerBoost {
                    enabled: true,
                    duration: Some(OverrideDuration::UntilIdle),
                },
                json!({"type": "set_cooler_boost", "enabled": true, "duration": "until_idle"}),
            ),
            (Request::VerifyState, json!({"type": "verify_state"})),
            (
                Request::PushContextHint(ContextHint {
                    source: "agent".into(),
                    budget_override: None,
                    ttl_secs: 5,
                }),
                json!({"type": "push_context_hint", "source": "agent", "budget_override": null, "ttl_secs": 5}),
            ),
            (Request::ReloadConfig, json!({"type": "reload_config"})),
            (
                Request::SaveConfig {
                    toml: "default_noise_budget = \"quiet\"\n".into(),
                },
                json!({"type": "save_config", "toml": "default_noise_budget = \"quiet\"\n"}),
            ),
            (
                Request::SetChargeLimit { percent: 80 },
                json!({"type": "set_charge_limit", "percent": 80}),
            ),
            (
                Request::StartTopUp {
                    target_pct: None,
                    revert_pct: None,
                },
                json!({"type": "start_top_up"}),
            ),
            (
                Request::StartTopUp {
                    target_pct: Some(75),
                    revert_pct: None,
                },
                json!({"type": "start_top_up", "target_pct": 75}),
            ),
            (
                Request::StartTopUp {
                    target_pct: None,
                    revert_pct: Some(60),
                },
                json!({"type": "start_top_up", "revert_pct": 60}),
            ),
            (
                Request::StartTopUp {
                    target_pct: Some(75),
                    revert_pct: Some(60),
                },
                json!({"type": "start_top_up", "target_pct": 75, "revert_pct": 60}),
            ),
            (Request::CancelTopUp, json!({"type": "cancel_top_up"})),
            (
                Request::SetKeyboardBacklight { level: 2 },
                json!({"type": "set_keyboard_backlight", "level": 2}),
            ),
            (
                Request::SetFnSwap { swapped: false },
                json!({"type": "set_fn_swap", "swapped": false}),
            ),
        ];
        for (req, wire) in cases {
            assert_eq!(serde_json::to_value(&req).unwrap(), wire, "{req:?}");
            let parsed: Request = serde_json::from_value(wire).unwrap();
            assert_eq!(parsed, req);
        }
    }

    #[test]
    fn response_wire_format_is_stable() {
        assert_eq!(
            serde_json::to_value(Response::Pong {
                version: "1.2.3".into(),
                protocol_version: 2
            })
            .unwrap(),
            json!({"type": "pong", "version": "1.2.3", "protocol_version": 2})
        );
        assert_eq!(
            serde_json::to_value(Response::HintAccepted).unwrap(),
            json!({"type": "hint_accepted"})
        );
        assert_eq!(
            serde_json::to_value(Response::error("x", "y")).unwrap(),
            json!({"type": "error", "code": "x", "message": "y"})
        );
        let applied = serde_json::to_value(Response::Applied(
            VerificationReceipt::from_operations(vec![]),
        ))
        .unwrap();
        assert_eq!(
            applied,
            json!({"type": "applied", "verified": true, "operations": [], "note": null})
        );
        assert_eq!(
            serde_json::to_value(Response::ConfigReloaded {
                note: Some("ok".into())
            })
            .unwrap(),
            json!({"type": "config_reloaded", "note": "ok"})
        );
        let bare: Response = serde_json::from_value(json!({"type": "config_reloaded"})).unwrap();
        assert_eq!(bare, Response::ConfigReloaded { note: None });
    }

    #[test]
    fn decode_tolerates_crlf_and_whitespace() {
        let r: Request = decode_line("  {\"type\":\"ping\"}\r\n").unwrap();
        assert_eq!(r, Request::Ping);
    }

    #[test]
    fn decode_rejects_garbage() {
        assert!(decode_line::<Request>("").is_err());
        assert!(decode_line::<Request>("{\"type\":\"reboot\"}").is_err());
        assert!(decode_line::<Request>("{\"type\":\"set_shift_mode\"}").is_err());
        assert!(
            decode_line::<Request>("{\"type\":\"set_shift_mode\",\"mode\":\"turbo\"}").is_err()
        );
        assert!(decode_line::<Request>("not json").is_err());
        assert!(decode_line::<Request>("{\"type\":\"set_charge_limit\"}").is_err());
        assert!(decode_line::<Request>("{\"type\":\"set_charge_limit\",\"percent\":300}").is_err());
        assert!(decode_line::<Request>("{\"type\":\"set_fn_swap\",\"swapped\":\"yes\"}").is_err());
    }

    #[test]
    fn constants() {
        assert_eq!(PIPE_NAME, r"\\.\pipe\msi-oxide-ec");
        assert_eq!(PROTOCOL_VERSION, "0.1.3");
        match Response::pong() {
            Response::Pong {
                version,
                protocol_version,
            } => {
                assert_eq!(version, PROTOCOL_VERSION);
                assert_eq!(protocol_version, WIRE_PROTOCOL_VERSION);
            }
            other => panic!("unexpected {other:?}"),
        }
    }
}
