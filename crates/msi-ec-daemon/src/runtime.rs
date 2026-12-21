//! Generic daemon runtime: config, startup safety, the policy tick loop, IPC
//! request handling and clean shutdown, over any [`EcBackend`].
//!
//! ```text
//!  PipeServer ──Request──► Shared::handle ─┐
//!  service events ──► DaemonRuntime::notify ─┼─► State (engine, presence, sensors)
//!  ticker thread (2 s / woken early) ───────┘        │
//!                                                    ▼
//!                                       EcController (verified writes)
//! ```
//!
//! One mutex ([`State`]) serialises the policy engine, so a tick and an IPC
//! command can never interleave half-way. IPC `set_*` commands run a tick
//! synchronously and answer with the resulting read-back receipt.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use msi_ec_core::{
    detect_optional_candidates, dump_ec_ram, run_probe_readonly, run_probe_with_write_check_timed,
    run_rpm_formula_pulse, test_optional_feature, AutoModeEngine, BoardMatch, BoardProfile,
    BoardRegistry, ChargeLimitConfig, ControllerConfig, DaemonConfig, EcBackend, EcController,
    EcError, ExpectedState, FanCurve, FnSwapConfig, KeyboardBacklightConfig, MockEcBackend,
    OptionalCandidates, PolicyDecision, ProbeEvent, ProbeReport, RpmFormula, SmbiosInfo,
    SystemSignals, RPM_PULSE_DURATION,
};
use msi_ec_protocol::{
    error_codes, BoardCapabilities, FanCurveSpec, FanMode, FanTarget, NoiseBudget,
    OnboardVerifyReport, OnboardingPhase, OnboardingSummary, OnboardingTrialStatus,
    OptionalFeature, OptionalFeatureCandidates, OsPowerHint, OverrideDuration, OverrideSpec,
    PresenceState, RegisterVerification, Request, Response, RpmFormulaWire, ShiftMode,
    StandbyReason, StandbyStatus, StatusSnapshot, VerificationReceipt, PIPE_NAME,
};
use tracing::{debug, error, info, warn};

use crate::os_power::{NoopOsPowerActuator, OsPowerActuator, WindowsOsPowerActuator};
use crate::pipe::{PeerIdentity, PipeServer, RequestHandler};
use crate::presence::PresenceTracker;
use crate::state_store::{
    self, LocalWallClock, PersistedOnboardingState, PersistedState, PersistedTopUp,
    DEFAULT_TOP_UP_UNPLUG_DEBOUNCE, STATE_SCHEMA_VERSION,
};
use crate::telemetry::{is_cpu_hw_throttled, BatteryHealth, OsSample, OsSensors};
use crate::wmi_events::MsiEventWatcher;

/// Default policy tick interval.
pub const DEFAULT_TICK_INTERVAL: Duration = Duration::from_secs(2);
/// Default [`RuntimeOptions::status_cache_ttl`]: a little over one tick, so
/// `get_status` polls rarely contend with slow EC reads for the state lock.
pub const DEFAULT_STATUS_CACHE_TTL: Duration = Duration::from_secs(3);
/// Consecutive hardware-throttled ticks before `cpu_throttled` is reported.
pub const CPU_THROTTLE_TICKS: u8 = 2;
/// Minimum spacing between throttled samples that count toward the streak,
/// so bursts of immediate ticks (`apply_now`) cannot fake "consecutive".
const CPU_THROTTLE_MIN_SAMPLE_GAP: Duration = Duration::from_secs(1);
/// Default duration for `set_shift_mode` / `set_noise_budget` without one.
pub const DEFAULT_OVERRIDE_DURATION: OverrideDuration = OverrideDuration::Indefinite;
/// Default duration for `set_cooler_boost` without one: Cooler Boost is loud,
/// so a forgotten manual "on" must not last forever.
pub const DEFAULT_COOLER_BOOST_DURATION: OverrideDuration = OverrideDuration::ForSecs(300);
/// Top-up revert target when neither the request, the EC (already at 100%),
/// nor `default_charge_limit_pct` supplies one.
pub const DEFAULT_TOP_UP_REVERT_PCT: u8 = 60;
/// Maximum TTL (seconds) allowed for `Request::PreviewCurve`.
pub const PREVIEW_MAX_TTL_SECS: u64 = 30;
/// CPU temperature (°C) at or above which `PreviewCurve` is refused / aborted.
pub const PREVIEW_ABORT_TEMP_C: u8 = 90;
/// Consecutive GPU curve verification failures after which GPU curve control
/// is downgraded to read-only for the rest of the daemon's life.
pub const GPU_MISMATCH_STRIKE_LIMIT: u8 = 3;
/// How long a probe stays valid for `OnboardVerify` / `OnboardStartTrial`.
pub const PROBE_TTL: Duration = Duration::from_secs(10 * 60);
/// Trial Mode duration bounds and default (seconds); the CLI uses the same.
pub const TRIAL_MIN_SECS: u32 = 30;
pub const TRIAL_MAX_SECS: u32 = 300;
pub const TRIAL_DEFAULT_SECS: u32 = 180;
/// Consecutive anomalous ticks (0 RPM while hot, write read-back mismatch)
/// after which a trial or draft board is reverted to EC Auto + Standby.
pub const PROBATION_STRIKE_LIMIT: u8 = 3;
/// CPU temperature (°C) at or above which a stalled (0 RPM) fan counts as a
/// probation strike.
pub const PROBATION_ZERO_RPM_TEMP_C: u8 = 80;

/// Errors that stop the daemon from starting.
#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
    #[error(transparent)]
    Ec(#[from] EcError),
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("config {path}: {source}")]
    Config { path: PathBuf, source: Box<EcError> },
}

// ---------------------------------------------------------------------------
// Paths & config
// ---------------------------------------------------------------------------

/// `%ProgramData%\msi-oxide-ec` (falls back to `C:\ProgramData\msi-oxide-ec`).
pub fn data_dir() -> PathBuf {
    std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
        .join("msi-oxide-ec")
}

/// `%ProgramData%\msi-oxide-ec`.
pub fn default_data_dir() -> PathBuf {
    data_dir()
}

/// `%ProgramData%\msi-oxide-ec\config.toml`.
pub fn default_config_path() -> PathBuf {
    data_dir().join("config.toml")
}

/// `%ProgramData%\msi-oxide-ec\logs`.
pub fn default_log_dir() -> PathBuf {
    data_dir().join("logs")
}

/// `%ProgramData%\msi-oxide-ec\state\state.json`: crash-safe daemon state
/// (active top-up). Its folder is locked to `SYSTEM` + `Administrators`.
pub fn default_state_path() -> PathBuf {
    data_dir().join("state").join("state.json")
}

/// `%ProgramData%\msi-oxide-ec\boards`: user board profiles (`*.toml`),
/// searched before the embedded ones.
pub fn default_boards_dir() -> PathBuf {
    data_dir().join("boards")
}

/// Loads the [`BoardRegistry`] (logging skipped files) and picks the profile
/// matching `fw`, also reporting whether it came from `boards/drafts/` and
/// which file it was loaded from.
pub fn resolve_board_with_source(
    boards_dir: Option<&Path>,
    fw: &str,
) -> Result<BoardMatch, EcError> {
    let registry = BoardRegistry::load(boards_dir);
    for (path, e) in registry.load_errors() {
        warn!(path = %path.display(), "skipping board profile: {e}");
    }
    match registry.find_match(fw) {
        Some(m) => {
            info!(
                board = %m.profile.board_id,
                model = %m.profile.model,
                firmware = %fw,
                source = if m.is_draft {
                    "draft"
                } else if m.source_path.is_some() {
                    "external file"
                } else {
                    "embedded"
                },
                path = ?m.source_path,
                "board profile selected"
            );
            Ok(m)
        }
        None => Err(EcError::FirmwareMismatch {
            board: "any known board".into(),
            expected: registry.known_prefixes(),
            actual: fw.to_owned(),
        }),
    }
}

/// Loads the [`BoardRegistry`] (logging skipped files) and picks the profile
/// matching `fw`, or fails with [`EcError::FirmwareMismatch`].
pub fn resolve_board(boards_dir: Option<&Path>, fw: &str) -> Result<BoardProfile, EcError> {
    resolve_board_with_source(boards_dir, fw).map(|m| m.profile)
}

/// Loads and validates `path` for `board` without creating it: a missing or
/// invalid file falls back to [`DaemonConfig::default`] (logged). Used for
/// onboarding Trial Mode / commit, which must not fail on a stale config.
pub fn load_config_or_default(path: &Path, board: &BoardProfile) -> DaemonConfig {
    if !path.exists() {
        return DaemonConfig::default();
    }
    match DaemonConfig::from_path(path).and_then(|c| c.validate(board).map(|()| c)) {
        Ok(c) => {
            info!(path = %path.display(), board = %board.board_id, "using config.toml");
            c
        }
        Err(e) => {
            warn!(path = %path.display(), "config.toml unusable for {}: {e}; using defaults", board.board_id);
            DaemonConfig::default()
        }
    }
}

/// Loads and validates the config at `path`. If the file does not exist, a
/// commented default is written there first (parent directories created).
pub fn load_or_create_config(
    path: &Path,
    board: &BoardProfile,
) -> Result<DaemonConfig, DaemonError> {
    let cfg_err = |source: EcError| DaemonError::Config {
        path: path.to_owned(),
        source: Box::new(source),
    };
    let config = if path.exists() {
        let c = DaemonConfig::from_path(path).map_err(cfg_err)?;
        info!(path = %path.display(), "loaded config");
        c
    } else {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let c = DaemonConfig::default();
        let body = c.to_toml_string().map_err(cfg_err)?;
        let text = format!(
            "# msi-oxide-ec daemon configuration. Every key is optional;\n\
             # missing keys use the built-in defaults shown here.\n\n{body}"
        );
        crate::state_store::write_bytes_atomic(path, text.as_bytes())?;
        info!(path = %path.display(), "wrote default config");
        c
    };
    config.validate(board).map_err(cfg_err)?;
    Ok(config)
}

/// A [`MockEcBackend`] with decodable MS-14C4 register values (Balanced /
/// Auto / 48 °C), for `--mock` runs and tests.
pub fn seeded_mock_backend() -> MockEcBackend {
    let b = BoardProfile::ms_14c4();
    let m = MockEcBackend::default();
    m.poke(b.shift_mode_reg, b.shift_modes.balanced);
    m.poke(b.fan_mode_reg, b.fan_modes.auto);
    m.poke(b.cpu_temp_reg, 48);
    m.poke(b.cpu_fan_pct_reg, 30);
    m.poke(b.fan_rpm_high_reg, 0x00);
    m.poke(b.fan_rpm_low_reg, 0xC8);
    // Live MS-14C4 (14C4EMS1.116) preference bytes: 60 % charge limit,
    // keyboard backlight off, Win/Fn not swapped.
    if let Some(c) = b.charge_limit {
        m.poke(c.reg, c.encode(60));
    }
    if let Some(k) = b.keyboard_backlight {
        m.poke(k.reg, k.encode(0));
    }
    if let Some(f) = b.fn_swap {
        m.poke(f.reg, f.encode(0x00, false));
    }
    m
}

// ---------------------------------------------------------------------------
// Options & events
// ---------------------------------------------------------------------------

/// Runtime settings.
#[derive(Debug, Clone)]
pub struct RuntimeOptions {
    pub pipe_name: String,
    pub config_path: PathBuf,
    pub tick_interval: Duration,
    pub controller_config: ControllerConfig,
    /// Extra board profiles (`*.toml`) searched before the embedded ones;
    /// `None` uses only the embedded profiles.
    pub boards_dir: Option<PathBuf>,
    /// Subscribe to `ROOT\WMI` `MSI_Event` to adopt hardware hotkey changes.
    pub watch_msi_events: bool,
    /// SMBIOS identity for `probe_hardware`; `None` reads WMI on first use.
    pub smbios: Option<SmbiosInfo>,
    /// Crash-safe `state.json` for an active top-up; `None` keeps top-ups
    /// in memory only.
    pub state_path: Option<PathBuf>,
    /// How long AC must stay offline before an active top-up is ended.
    pub top_up_unplug_debounce: Duration,
    /// How long `get_status` may serve the EC telemetry cached by the last
    /// policy tick instead of re-reading the EC under the state lock
    /// (`Duration::ZERO` always reads the EC). Any EC write invalidates it.
    pub status_cache_ttl: Duration,
    /// How long the hardware preferences (charge limit, keyboard backlight,
    /// Win/Fn swap) read with live telemetry may be reused instead of being
    /// re-read every tick (`Duration::ZERO` always reads them). Preference
    /// writes, hotkeys, resume and standby invalidate it.
    pub prefs_cache_ttl: Duration,
}

/// Default [`RuntimeOptions::prefs_cache_ttl`].
pub const DEFAULT_PREFS_CACHE_TTL: Duration = Duration::from_secs(30);

impl Default for RuntimeOptions {
    fn default() -> Self {
        Self {
            pipe_name: PIPE_NAME.to_owned(),
            config_path: default_config_path(),
            tick_interval: DEFAULT_TICK_INTERVAL,
            controller_config: ControllerConfig::HARDWARE,
            boards_dir: Some(default_boards_dir()),
            watch_msi_events: true,
            smbios: None,
            state_path: Some(default_state_path()),
            top_up_unplug_debounce: DEFAULT_TOP_UP_UNPLUG_DEBOUNCE,
            status_cache_ttl: DEFAULT_STATUS_CACHE_TTL,
            prefs_cache_ttl: DEFAULT_PREFS_CACHE_TTL,
        }
    }
}

impl RuntimeOptions {
    /// Hermetic options for tests and `--mock`: embedded boards only, no
    /// WMI event subscription, fixed SMBIOS identity, no write pacing, no
    /// persisted state, no unplug debounce.
    pub fn hermetic(
        pipe_name: impl Into<String>,
        config_path: PathBuf,
        tick_interval: Duration,
    ) -> Self {
        Self {
            pipe_name: pipe_name.into(),
            config_path,
            tick_interval,
            controller_config: ControllerConfig::IMMEDIATE,
            boards_dir: None,
            watch_msi_events: false,
            smbios: Some(SmbiosInfo {
                manufacturer: "Micro-Star International Co., Ltd.".into(),
                model: "Prestige 14Evo A11M".into(),
                board_id: "MS-14C4".into(),
            }),
            state_path: None,
            top_up_unplug_debounce: Duration::ZERO,
            status_cache_ttl: Duration::ZERO,
            prefs_cache_ttl: Duration::ZERO,
        }
    }
}

/// OS power / presence notifications forwarded by the service handler.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresenceEvent {
    LidOpen(bool),
    DisplayOn(bool),
    UserPresent(bool),
    SessionLocked(bool),
    /// `PBT_APMPOWERSTATUSCHANGE`: AC plugged/unplugged, battery changed.
    PowerStatusChanged,
    /// `PBT_APMRESUMEAUTOMATIC`.
    ResumeAutomatic,
}

// ---------------------------------------------------------------------------
// Shared state
// ---------------------------------------------------------------------------

/// An active keyboard backlight auto-dim (battery and/or lid closed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct KbdAutoDimState {
    /// Level restored once neither trigger holds any more.
    saved_level: u8,
    /// Level the daemon last wrote; a different EC value at restore time
    /// means the user changed it (Fn key / other tool), so it is kept.
    written_level: u8,
    on_battery: bool,
    on_lid_closed: bool,
}

/// Copies the cached battery wear data into a telemetry snapshot.
fn apply_battery_health(t: &mut msi_ec_protocol::TelemetrySnapshot, h: BatteryHealth) {
    t.battery_design_capacity_mwh = h.design_capacity_mwh;
    t.battery_full_capacity_mwh = h.full_capacity_mwh;
    t.battery_health_pct = h.health_pct;
    t.battery_cycle_count = h.cycle_count;
}

/// Copies every OS-side field of `os` (and the filtered throttle flag) into
/// a telemetry snapshot, so a cached EC snapshot is served with fresh OS data.
fn apply_os_sample(t: &mut msi_ec_protocol::TelemetrySnapshot, os: &OsSample, throttled: bool) {
    t.ac_online = os.ac_online;
    t.battery_pct = os.battery_pct;
    t.charge_rate_mw = os.charge_rate_mw;
    t.cpu_util_pct = os.cpu_util_pct;
    t.cpu_freq_mhz = os.cpu_freq_mhz;
    t.cpu_perf_pct = os.cpu_perf_pct;
    t.cpu_throttled = throttled;
    apply_battery_health(t, os.battery_health);
}

/// The context hint last logged at `INFO`, used to demote periodic
/// keep-alive refreshes of the same hint to `DEBUG`.
#[derive(Debug, Clone)]
struct LastLoggedHint {
    source: String,
    budget_override: Option<NoiseBudget>,
    /// `None` when `now + ttl` overflows `Instant` (effectively never).
    expires_at: Option<Instant>,
}

impl LastLoggedHint {
    fn new(hint: &msi_ec_protocol::ContextHint, now: Instant) -> Self {
        Self {
            source: hint.source.clone(),
            budget_override: hint.budget_override,
            expires_at: now.checked_add(Duration::from_secs(hint.ttl_secs)),
        }
    }
}

/// `true` when `hint` deserves an `INFO` line: it is the first one, its
/// source or budget changed, or the previous hint had already expired.
fn should_log_hint_info(
    prev: Option<&LastLoggedHint>,
    hint: &msi_ec_protocol::ContextHint,
    now: Instant,
) -> bool {
    prev.is_none_or(|p| {
        p.source != hint.source
            || p.budget_override != hint.budget_override
            || p.expires_at.is_some_and(|e| now >= e)
    })
}

/// Next consecutive-throttled-tick count (saturating; reset on a normal tick).
fn next_throttle_streak(streak: u8, throttled_now: bool) -> u8 {
    if throttled_now {
        streak.saturating_add(1)
    } else {
        0
    }
}

/// A thermal-zone reading unchanged for longer than this counts as stale:
/// some firmware only refreshes ACPI `_TMP` on its own slow polling period.
const TZ_STALE_AFTER: Duration = Duration::from_secs(30);
/// EMA weight of each new `EC - thermal zone` offset sample.
const TZ_OFFSET_ALPHA: f32 = 0.1;
/// Bound on the learned `EC - thermal zone` offset (°C).
const TZ_OFFSET_MAX_C: f32 = 15.0;

/// Tracks when the thermal-zone reading last changed and returns it while
/// fresh: `None` when missing, or once it has stayed identical for more than
/// [`TZ_STALE_AFTER`].
fn update_tz_tracker(last: &mut Option<(u8, Instant)>, tz: Option<u8>, now: Instant) -> Option<u8> {
    let Some(tz) = tz else {
        *last = None;
        return None;
    };
    match *last {
        Some((prev, since)) if prev == tz => {
            (now.saturating_duration_since(since) <= TZ_STALE_AFTER).then_some(tz)
        }
        _ => {
            *last = Some((tz, now));
            Some(tz)
        }
    }
}

/// The last `probe_hardware` result, gating `OnboardVerify` / `OnboardStartTrial`.
#[derive(Debug, Clone)]
struct CachedProbe {
    probe_id: String,
    firmware: String,
    created_at: Instant,
    report: ProbeReport,
    /// `OnboardVerify` ran on this probe.
    verified: bool,
    /// Every reversible write test read back its value and was restored.
    write_checks_ok: bool,
    /// `0xD2` Shift and `0xD4` fan mode held recognised MSI defaults.
    layout_defaults_ok: bool,
    /// Probed by an elevated administrator.
    admin: bool,
    /// RPM formula detected by the `OnboardVerify` Cooler Boost pulse.
    detected_rpm_formula: Option<RpmFormulaWire>,
    /// The pulse could not tell the two RPM formulas apart.
    ambiguous_rpm: bool,
    /// Raw CPU fan tachometer value before / during the pulse.
    cpu_raw_before: Option<u16>,
    cpu_raw_during: Option<u16>,
}

impl CachedProbe {
    fn expired(&self) -> bool {
        self.created_at.elapsed() >= PROBE_TTL
    }

    /// A verified admin probe that is still valid: unprivileged probes must
    /// not replace it (that would void the verification gate mid-onboarding).
    fn protected(&self) -> bool {
        self.admin && self.verified && !self.expired()
    }
}

#[derive(Debug, Clone)]
struct TrialState {
    board: BoardProfile,
    deadline: Instant,
    rpm_formula: RpmFormulaWire,
    gpu_fan: bool,
}

/// Anomaly counters for the Trial / Draft Probation watchdog.
#[derive(Debug, Clone, Copy, Default)]
struct ProbationStrikes {
    zero_rpm_hot: u8,
    mismatch: u8,
    /// Consecutive critical CPU/GPU temperature ticks on a committed draft
    /// (a trial trips on the first one).
    critical_temp_strikes: u8,
}

/// Clears [`Shared::onboarding_busy`] when the probe / verify finishes.
struct OnboardingBusyGuard<'a>(&'a AtomicBool);

impl Drop for OnboardingBusyGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

struct State<B: EcBackend> {
    controller: Option<Arc<EcController<Arc<B>>>>,
    standby: Option<StandbyStatus>,
    /// The active controller runs an onboarding draft (`boards/drafts/`),
    /// committed this run or loaded at startup: the probation watchdog
    /// stays armed.
    active_is_draft: bool,
    /// Draft file to delete on `OnboardRevert` / quarantine on watchdog revert.
    committed_draft_path: Option<PathBuf>,
    /// Optional features that passed `onboard_test_feature` on the active
    /// draft, keyed to the verified register. Cleared on revert / new trial.
    verified_optional_features: HashMap<OptionalFeature, u8>,
    /// Read-only optional-feature candidates for the active draft (detected
    /// at commit / draft startup). Cleared on revert / new trial.
    cached_optional_candidates: Option<OptionalFeatureCandidates>,
    cached_probe: Option<CachedProbe>,
    trial: Option<TrialState>,
    probation: ProbationStrikes,
    /// Controller whose EC Auto hand-back failed during a revert to Standby
    /// Mode: the ticker retries `restore_ec_auto` until it is confirmed.
    pending_auto_restore: Option<Arc<EcController<Arc<B>>>>,
    next_probe_seq: u64,
    onboarding_events: Vec<ProbeEvent>,
    /// Persisted onboarding journal (`onboarding.json`): last revert reason
    /// and recent trial / draft events, surviving restarts.
    onboarding_journal: PersistedOnboardingState,
    engine: AutoModeEngine,
    presence: PresenceTracker,
    sensors: Box<dyn OsSensors>,
    last_os: OsSample,
    last_decision: Option<PolicyDecision>,
    last_receipt: Option<VerificationReceipt>,
    /// What the daemon intends the EC to hold (audited by `verify_state`).
    expected: ExpectedState,
    /// True while the display is off (S0ix standby) and polling is paused.
    in_standby: bool,
    /// Re-write everything on the next tick (after a failed write).
    force_reapply: bool,
    /// A one-shot charge to 100% is running (charge limit raised).
    top_up_active: bool,
    /// Limit restored when the top-up ends.
    top_up_revert_pct: Option<u8>,
    /// Target charge limit (%) for an active top-up.
    top_up_target_pct: Option<u8>,
    /// Wall-clock start of the active top-up (as persisted).
    top_up_started_at_unix: Option<u64>,
    /// When AC was first seen offline during an active top-up (debounce).
    top_up_ac_offline_since: Option<Instant>,
    /// Problem with the persisted state, surfaced in `get_status`.
    state_warning: Option<String>,
    /// An `MSI_Event` fired: on the next tick, adopt hardware-key changes
    /// (Cooler Boost, keyboard backlight, Win/Fn swap) instead of undoing them.
    hotkey_pending: bool,
    /// Temporary fan curve preview (for `msi-ec tune --sweep`) on one fan,
    /// auto-reverted on TTL expiry or thermal safety abort.
    preview_curve: Option<(FanTarget, FanCurve, Instant)>,
    /// The GPU curve registers accept writes. Starts true on boards with
    /// GPU curve registers; permanently false once the firmware ignored
    /// them `GPU_MISMATCH_STRIKE_LIMIT` times in a row.
    gpu_curve_writable: bool,
    /// Consecutive GPU curve writes that failed read-back verification.
    gpu_write_mismatch_strikes: u8,
    /// The last GPU curve write failed verification: retry next tick.
    gpu_write_pending: bool,
    os_power: Box<dyn OsPowerActuator>,
    /// Local date (`YYYY-MM-DD`) the scheduled top-up last fired (persisted).
    last_scheduled_top_up_date: Option<String>,
    /// Local wall clock for the top-up schedule (injectable for tests).
    clock: Box<dyn Fn() -> LocalWallClock + Send>,
    /// Active keyboard backlight auto-dim, if any.
    kbd_auto_dim: Option<KbdAutoDimState>,
    /// AC / lid state seen by the previous auto-dim check (`None` = not yet
    /// seen, so the first observation never counts as a transition).
    last_ac_for_kbd: Option<bool>,
    last_lid_for_kbd: Option<bool>,
    /// EC telemetry read by the last write-free policy tick, served by
    /// `get_status` within `status_cache_ttl`. Cleared by every EC write.
    cached_telemetry: Option<(msi_ec_protocol::TelemetrySnapshot, Instant)>,
    /// Consecutive ticks the CPU looked hardware-throttled
    /// (see [`is_cpu_hw_throttled`]); reported at [`CPU_THROTTLE_TICKS`].
    cpu_throttle_streak: u8,
    /// When the last throttle sample was counted (see
    /// [`CPU_THROTTLE_MIN_SAMPLE_GAP`]).
    last_throttle_sample: Option<Instant>,
    /// Context hint last pushed over IPC (log de-duplication only).
    last_logged_hint: Option<LastLoggedHint>,
    /// Since when `cpu_throttled` has held, for the telemetry-timeout
    /// Cooler Boost fallback (mirrors the engine's stage-2 sustain timer).
    fallback_throttle_since: Option<Instant>,
    /// Cooler Boost forced on by the telemetry-timeout fallback is held
    /// until this instant, even across healthy ticks.
    fallback_boost_until: Option<Instant>,
    /// Learned `EC CPU temp - ACPI thermal zone` offset (°C, EMA), used to
    /// estimate the CPU temperature from the thermal zone while EC
    /// telemetry is unavailable.
    tz_ec_offset_c: f32,
    /// `tz_ec_offset_c` has been seeded from a first valid pair.
    tz_ec_offset_seeded: bool,
    /// Last distinct thermal-zone reading and when it changed (stale ACPI
    /// `_TMP` guard, see [`update_tz_tracker`]).
    tz_last_change: Option<(u8, Instant)>,
    /// Hardware preferences from the last full EC read (`charge_limit_pct`,
    /// `keyboard_backlight`, `fn_swapped`, fetched at), reused within
    /// `prefs_cache_ttl`.
    cached_prefs: Option<CachedPrefs>,
    wake_pending: bool,
    shutdown: bool,
}

/// See [`State::cached_prefs`].
type CachedPrefs = (Option<u8>, Option<u8>, Option<bool>, Instant);

impl<B: EcBackend> State<B> {
    /// Hardware throttling seen for [`CPU_THROTTLE_TICKS`] ticks in a row.
    fn cpu_throttled(&self) -> bool {
        self.cpu_throttle_streak >= CPU_THROTTLE_TICKS
    }

    /// Learns the `EC CPU temp - thermal zone` offset from a healthy tick
    /// with a fresh thermal-zone reading: seeded from the first pair, then
    /// a slow EMA, bounded to `±TZ_OFFSET_MAX_C`.
    fn learn_tz_offset(&mut self, ec_c: u8, tz_c: u8) {
        if ec_c == 0 {
            return; // Not a real EC reading.
        }
        let sample = (f32::from(ec_c) - f32::from(tz_c)).clamp(-TZ_OFFSET_MAX_C, TZ_OFFSET_MAX_C);
        self.tz_ec_offset_c = if self.tz_ec_offset_seeded {
            (self.tz_ec_offset_c + TZ_OFFSET_ALPHA * (sample - self.tz_ec_offset_c))
                .clamp(-TZ_OFFSET_MAX_C, TZ_OFFSET_MAX_C)
        } else {
            sample
        };
        self.tz_ec_offset_seeded = true;
    }

    /// Whether the next live telemetry read must include the preference
    /// registers (cache disabled, empty or older than `ttl`).
    fn prefs_due(&self, ttl: Duration) -> bool {
        ttl.is_zero()
            || self
                .cached_prefs
                .is_none_or(|(_, _, _, at)| at.elapsed() >= ttl)
    }

    /// After a live EC read: refreshes the preference cache from `t` when
    /// the preferences were read, otherwise overlays the cached ones.
    fn sync_prefs(&mut self, t: &mut msi_ec_protocol::TelemetrySnapshot, read_prefs: bool) {
        if read_prefs {
            self.cached_prefs = Some((
                t.charge_limit_pct,
                t.keyboard_backlight,
                t.fn_swapped,
                Instant::now(),
            ));
        } else if let Some((charge, kbd, fn_swap, _)) = self.cached_prefs {
            t.charge_limit_pct = charge;
            t.keyboard_backlight = kbd;
            t.fn_swapped = fn_swap;
        }
    }
}

struct Shared<B: EcBackend> {
    backend: Arc<B>,
    firmware: String,
    controller_config: ControllerConfig,
    boards_dir: Option<PathBuf>,
    /// Source for `reload_config`.
    config_path: PathBuf,
    /// Crash-safe top-up state (`None`: in-memory only).
    state_path: Option<PathBuf>,
    /// Lock the state folder's DACL on save (production path only).
    lock_state_acl: bool,
    top_up_unplug_debounce: Duration,
    /// SMBIOS identity for `probe_hardware` (lazily read from WMI).
    smbios: Mutex<Option<SmbiosInfo>>,
    /// A slow onboarding probe / verify is running outside the state lock;
    /// concurrent onboarding requests are refused instead of queueing.
    onboarding_busy: AtomicBool,
    /// Cooler Boost hold for the RPM-formula pulse (zero in hermetic tests).
    rpm_pulse_duration: Duration,
    /// See [`RuntimeOptions::status_cache_ttl`].
    status_cache_ttl: Duration,
    /// See [`RuntimeOptions::prefs_cache_ttl`].
    prefs_cache_ttl: Duration,
    state: Mutex<State<B>>,
    wake: Condvar,
    epoch: Instant,
    tick_interval: Duration,
}

fn standby_error() -> Response {
    Response::error(
        error_codes::STANDBY_MODE,
        "daemon is in Standby Mode (no active board profile); run `msi-ec onboard`",
    )
}

/// Wire form of passive optional-feature candidates (the `*_enabled` flags
/// are filled from the live board when the summary is built).
fn candidates_to_wire(c: OptionalCandidates) -> OptionalFeatureCandidates {
    OptionalFeatureCandidates {
        charge_limit_reg: c.charge_limit_reg,
        keyboard_backlight_candidate: c.keyboard_backlight_candidate,
        fn_swap_candidate: c.fn_swap_candidate,
        ..OptionalFeatureCandidates::default()
    }
}

/// Whether `feature` is configured on `board`.
fn optional_feature_enabled(board: &BoardProfile, feature: OptionalFeature) -> bool {
    match feature {
        OptionalFeature::ChargeLimit => board.charge_limit.is_some(),
        OptionalFeature::KeyboardBacklight => board.keyboard_backlight.is_some(),
        OptionalFeature::FnSwap => board.fn_swap.is_some(),
    }
}

fn formula_from_wire(w: RpmFormulaWire) -> RpmFormula {
    match w {
        RpmFormulaWire::PeriodDivisor => RpmFormula::PeriodDivisor,
        RpmFormulaWire::LinearFactor => RpmFormula::LinearFactor,
    }
}

fn formula_to_wire(f: RpmFormula) -> RpmFormulaWire {
    match f {
        RpmFormula::PeriodDivisor => RpmFormulaWire::PeriodDivisor,
        RpmFormula::LinearFactor => RpmFormulaWire::LinearFactor,
    }
}

/// Which registers an `applied` receipt audits after the tick.
#[derive(Debug, Clone, Copy)]
enum Audit {
    Shift,
    CoolerBoost,
    Full,
}

/// The error for EC operations that need an active board profile.
fn standby_ec_error() -> EcError {
    EcError::StandbyMode("no active board profile; run `msi-ec onboard`".into())
}

fn precondition(msg: impl Into<String>) -> Response {
    Response::error(error_codes::PRECONDITION_FAILED, msg)
}

fn ec_error_response(e: &EcError) -> Response {
    let code = match e {
        EcError::StandbyMode(_) => error_codes::STANDBY_MODE,
        EcError::VerificationMismatch { .. } => error_codes::VERIFICATION_FAILED,
        EcError::FirmwareMismatch { .. } => error_codes::UNSUPPORTED_FIRMWARE,
        EcError::InvalidConfig(_) | EcError::InvalidCurve(_) | EcError::InvalidBoard(_) => {
            error_codes::INTERNAL
        }
        EcError::Unsupported(_) => error_codes::UNSUPPORTED,
        EcError::InvalidArgument(_) => error_codes::INVALID_ARGUMENT,
        _ => error_codes::BACKEND,
    };
    Response::error(code, e.to_string())
}

/// Written ops first, then audit reads for registers this tick didn't write.
fn merge_receipts(written: VerificationReceipt, audit: VerificationReceipt) -> VerificationReceipt {
    let regs: HashSet<u8> = written.operations.iter().map(|o| o.reg).collect();
    let n_written = written.operations.len();
    let mut ops = written.operations;
    ops.extend(
        audit
            .operations
            .into_iter()
            .filter(|o| !regs.contains(&o.reg)),
    );
    let n_audited = ops.len() - n_written;
    let r = VerificationReceipt::from_operations(ops);
    let mismatched = r.operations.iter().filter(|o| !o.is_ok()).count();
    let mut note = format!("wrote {n_written} register(s), audited {n_audited} more");
    if mismatched > 0 {
        note.push_str(&format!(
            "; {mismatched} register(s) differ from expected state"
        ));
    }
    r.with_note(note)
}

fn append_note(r: VerificationReceipt, extra: &str) -> VerificationReceipt {
    let note = match r.note.as_deref() {
        Some(n) if !n.is_empty() => format!("{n}; {extra}"),
        _ => extra.to_owned(),
    };
    VerificationReceipt {
        note: Some(note),
        ..r
    }
}

fn merge_override(
    engine: &mut AutoModeEngine,
    now: f64,
    duration: OverrideDuration,
    edit: impl FnOnce(&mut OverrideSpec),
) {
    let mut spec = engine.active_override().cloned().unwrap_or(OverrideSpec {
        mode: None,
        budget: None,
        cooler_boost: None,
        duration,
    });
    spec.duration = duration;
    edit(&mut spec);
    engine.set_override(now, spec);
}

impl<B: EcBackend> Shared<B> {
    fn lock_state(&self) -> MutexGuard<'_, State<B>> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn now(&self) -> f64 {
        self.epoch.elapsed().as_secs_f64()
    }

    fn wake(&self, st: &mut State<B>) {
        // Something changed (presence, power, hotkey, hint): the next status
        // must not be served from the pre-event snapshot.
        st.cached_telemetry = None;
        st.wake_pending = true;
        self.wake.notify_all();
    }

    fn should_pause_for_standby(st: &State<B>) -> bool {
        !st.presence.display_on()
            && !(st.engine.config().away_boost_enabled
                && st.presence.lid_open()
                && st.last_os.ac_online)
    }

    fn enter_standby_locked(&self, st: &mut State<B>) {
        let Some(ctrl) = st.controller.as_ref().cloned() else {
            return;
        };
        let os = st.sensors.sample();
        st.last_os = os;
        st.presence.set_ac_online(os.ac_online);
        self.check_top_up_locked(st, os);
        self.maybe_trigger_scheduled_top_up_locked(st, os);
        let lid_open = st.presence.lid_open();
        self.update_kbd_auto_dim_locked(st, os.ac_online, lid_open);
        if !Self::should_pause_for_standby(st) {
            return;
        }
        // Charge limit, keyboard backlight and Win/Fn swap are persistent
        // hardware preferences: the handover leaves them alone.
        let shift = if os.ac_online {
            ShiftMode::Silent
        } else {
            ShiftMode::MaxBattery
        };
        if let Err(e) = ctrl.set_cooler_boost(false) {
            warn!("standby handover: failed to disable cooler boost: {e}");
        }
        if let Err(e) = ctrl.set_shift_mode(shift) {
            warn!("standby handover: failed to set shift mode: {e}");
        }
        if let Err(e) = ctrl.set_fan_mode(FanMode::Auto) {
            warn!("standby handover: failed to set FanMode::Auto: {e}");
        }
        st.expected.shift_mode = Some(shift);
        st.expected.fan_mode = Some(FanMode::Auto);
        st.expected.cooler_boost = Some(false);
        st.expected.fan_curve = None;
        // Post-standby throttling must wait the full sustain time again.
        st.fallback_throttle_since = None;
        st.fallback_boost_until = None;
        st.expected.gpu_fan_curve = None;
        st.in_standby = true;
        st.cached_prefs = None;
        info!(
            ?shift,
            ac_online = os.ac_online,
            "entering standby (display off): handed fan to EC Auto and paused polling"
        );
    }

    /// Ends an active top-up once the battery reached `top_up_complete_pct`
    /// or AC has been gone for `top_up_unplug_debounce`, restoring the revert
    /// limit. A failed write keeps the top-up active so the next tick retries.
    fn check_top_up_locked(&self, st: &mut State<B>, os: OsSample) {
        let Some(ctrl) = st.controller.as_ref().cloned() else {
            return;
        };
        if !st.top_up_active {
            return;
        }
        if os.ac_online {
            st.top_up_ac_offline_since = None;
        }
        let target = st.top_up_target_pct.unwrap_or(100);
        let complete = if target >= 100 {
            st.engine.config().top_up_complete_pct
        } else {
            target
        };
        let why = if !os.ac_online {
            let since = *st.top_up_ac_offline_since.get_or_insert_with(Instant::now);
            if since.elapsed() < self.top_up_unplug_debounce {
                return;
            }
            "AC unplugged".to_owned()
        } else if os.battery_pct >= complete {
            format!("battery reached {}% (>= {complete}%)", os.battery_pct)
        } else if target < 100
            && os.battery_pct >= target.saturating_sub(1)
            && os.charge_rate_mw <= 0
        {
            format!(
                "battery settled at {}% near {target}% target",
                os.battery_pct
            )
        } else {
            return;
        };
        let revert = st
            .top_up_revert_pct
            .unwrap_or_else(|| Self::fallback_revert_pct(st));
        match ctrl.set_charge_limit(revert) {
            Ok(v) => {
                self.clear_top_up_locked(st);
                st.expected.charge_limit_pct = Some(revert);
                let note = format!("top-up finished ({why}): charge limit restored to {revert}%");
                info!("{note}");
                st.last_receipt =
                    Some(VerificationReceipt::from_operations(vec![v]).with_note(note));
            }
            Err(e) => {
                warn!("top-up finished ({why}) but restoring {revert}% failed (will retry): {e}")
            }
        }
    }

    fn fallback_revert_pct(st: &State<B>) -> u8 {
        st.engine
            .config()
            .default_charge_limit_pct
            .unwrap_or(DEFAULT_TOP_UP_REVERT_PCT)
    }

    /// When a pending AC-offline debounce expires (the standby ticker must
    /// wake for it even though it otherwise sleeps until an event).
    fn top_up_debounce_deadline(&self, st: &State<B>) -> Option<Instant> {
        st.top_up_ac_offline_since
            .filter(|_| st.top_up_active)
            .map(|since| since + self.top_up_unplug_debounce)
    }

    /// The active top-up as it is (or would be) persisted.
    fn current_top_up(st: &State<B>) -> Option<PersistedTopUp> {
        if !st.top_up_active {
            return None;
        }
        Some(PersistedTopUp {
            target_pct: st.top_up_target_pct?,
            revert_pct: st.top_up_revert_pct?,
            started_at_unix: st.top_up_started_at_unix?,
        })
    }

    /// Writes the persisted top-up and last scheduled top-up date; deletes
    /// `state.json` when both are `None`. A no-op without a state path.
    fn persist_top_up_state(
        &self,
        st: &State<B>,
        top_up: Option<PersistedTopUp>,
        last_scheduled_top_up_date: Option<&str>,
    ) -> Result<(), String> {
        let Some(path) = self.state_path.as_deref() else {
            return Ok(());
        };
        if top_up.is_none() && last_scheduled_top_up_date.is_none() {
            state_store::remove(path);
            return Ok(());
        }
        let board_id = st
            .controller
            .as_ref()
            .map(|c| c.board().board_id.clone())
            .unwrap_or_default();
        state_store::save(
            path,
            &PersistedState {
                schema_version: STATE_SCHEMA_VERSION,
                board_id,
                top_up,
                last_scheduled_top_up_date: last_scheduled_top_up_date.map(str::to_owned),
            },
            self.lock_state_acl,
        )
    }

    /// `onboarding.json` next to `state.json` (`None`: in-memory only).
    fn onboarding_path(&self) -> Option<PathBuf> {
        self.state_path
            .as_deref()
            .map(state_store::onboarding_path_for)
    }

    /// Appends `event` to the onboarding journal (setting the last revert
    /// reason when given) and saves `onboarding.json` best-effort.
    fn record_onboarding_locked(
        &self,
        st: &mut State<B>,
        event: &str,
        revert_reason: Option<&str>,
    ) {
        if let Some(r) = revert_reason {
            st.onboarding_journal.last_revert_reason = Some(r.to_owned());
        }
        st.onboarding_journal.push_event(event);
        if let Some(path) = self.onboarding_path() {
            if let Err(e) =
                state_store::save_onboarding(&path, &st.onboarding_journal, self.lock_state_acl)
            {
                warn!("cannot persist onboarding journal: {e}");
            }
        }
    }

    /// Onboarding progress for `get_status`: Trial / DraftActive while a
    /// controller runs an onboarding board, Standby / Probed / Verified in
    /// Standby Mode, `None` on embedded / explicit boards.
    fn onboarding_summary_locked(&self, st: &State<B>) -> Option<OnboardingSummary> {
        let probe = st.cached_probe.as_ref().filter(|c| !c.expired());
        let last_revert_reason = st
            .standby
            .as_ref()
            .and_then(|s| s.last_trial_revert_reason.clone())
            .or_else(|| st.onboarding_journal.last_revert_reason.clone());
        let verified = probe.filter(|c| c.verified);
        let mut summary = OnboardingSummary {
            phase: OnboardingPhase::Standby,
            probe_id: probe.map(|c| c.probe_id.clone()),
            firmware: self.firmware.clone(),
            board_id: String::new(),
            fan_count: 0,
            write_checks_ok: verified.map(|c| c.write_checks_ok),
            detected_rpm_formula: verified.and_then(|c| c.detected_rpm_formula),
            ambiguous_rpm: verified.is_some_and(|c| c.ambiguous_rpm),
            cpu_raw_before: verified.and_then(|c| c.cpu_raw_before),
            cpu_raw_during: verified.and_then(|c| c.cpu_raw_during),
            last_revert_reason,
            draft_path: st
                .committed_draft_path
                .as_ref()
                .map(|p| p.display().to_string()),
            optional_candidates: None,
        };
        match st.controller.as_ref() {
            Some(ctrl) => {
                let board = match st.trial.as_ref() {
                    Some(t) => {
                        summary.phase = OnboardingPhase::Trial;
                        &t.board
                    }
                    None if st.active_is_draft => {
                        summary.phase = OnboardingPhase::DraftActive;
                        let live = ctrl.board();
                        summary.optional_candidates =
                            st.cached_optional_candidates.clone().map(|mut c| {
                                c.charge_limit_enabled = live.charge_limit.is_some();
                                c.keyboard_backlight_enabled = live.keyboard_backlight.is_some();
                                c.fn_swap_enabled = live.fn_swap.is_some();
                                c
                            });
                        live
                    }
                    None => return None,
                };
                summary.board_id = board.board_id.clone();
                summary.fan_count = 1 + u8::from(board.gpu_fan.is_some());
            }
            None => {
                summary.phase = match probe {
                    None => OnboardingPhase::Standby,
                    Some(c) if c.verified => OnboardingPhase::Verified,
                    Some(_) => OnboardingPhase::Probed,
                };
                match probe {
                    Some(c) => {
                        summary.board_id = c.report.board_id();
                        summary.fan_count = c.report.fan_count();
                    }
                    None => {
                        summary.board_id = st
                            .standby
                            .as_ref()
                            .map(|s| s.smbios_board_id.clone())
                            .unwrap_or_default();
                    }
                }
            }
        }
        Some(summary)
    }

    /// Persists "no active top-up" (keeping the last scheduled date).
    fn persist_no_top_up_locked(&self, st: &State<B>) {
        if let Err(e) =
            self.persist_top_up_state(st, None, st.last_scheduled_top_up_date.as_deref())
        {
            warn!("cannot update persisted top-up state: {e}");
        }
    }

    /// Forgets the top-up in memory and on disk (the persisted state is now
    /// known-good, so any earlier state warning is resolved too). Callers
    /// own the EC write and `expected.charge_limit_pct`.
    fn clear_top_up_locked(&self, st: &mut State<B>) {
        st.top_up_active = false;
        st.top_up_revert_pct = None;
        st.top_up_target_pct = None;
        st.top_up_started_at_unix = None;
        st.top_up_ac_offline_since = None;
        st.state_warning = None;
        st.cached_prefs = None;
        self.persist_no_top_up_locked(st);
    }

    /// Startup: resumes a top-up persisted by a previous run.
    ///
    /// The EC is only touched when it still holds the persisted target (so
    /// the raised limit is provably ours); otherwise the state is dropped and
    /// the user's cap is left alone. Unreadable state is reported via
    /// `state_warning` and kept on disk for inspection.
    fn recover_top_up_locked(&self, st: &mut State<B>) {
        let Some(ctrl) = st.controller.as_ref().cloned() else {
            return;
        };
        let Some(path) = self.state_path.as_deref() else {
            return;
        };
        let untrusted = |st: &mut State<B>, why: String| {
            warn!("{why}; EC charge limit left untouched");
            st.state_warning = Some(format!(
                "Persisted top-up state ignored: {why}. The charge limit was left unchanged."
            ));
        };
        let persisted = match state_store::load(path) {
            Ok(None) => return,
            Ok(Some(s)) => s,
            Err(e) => return untrusted(st, e),
        };
        let board = ctrl.board();
        if persisted.board_id != board.board_id {
            warn!(
                persisted = %persisted.board_id,
                running = %board.board_id,
                "persisted state is for another board; discarding it (EC untouched)"
            );
            state_store::remove(path);
            return;
        }
        // Remembered even when the top-up itself is dropped, so a restart
        // inside the schedule window does not fire it a second time.
        st.last_scheduled_top_up_date = persisted.last_scheduled_top_up_date.clone();
        let (Some(top_up), Some(cl)) = (persisted.top_up, board.charge_limit) else {
            if persisted.top_up.is_some() || st.last_scheduled_top_up_date.is_none() {
                self.persist_no_top_up_locked(st);
            }
            return;
        };
        let target = top_up.target_pct.clamp(cl.min_pct, cl.max_pct);
        let revert = top_up.revert_pct.clamp(cl.min_pct, cl.max_pct);
        if target <= revert {
            return untrusted(
                st,
                format!("{}: target {target}% <= revert {revert}%", path.display()),
            );
        }
        match ctrl.read_charge_limit() {
            Ok(Some(cur)) if cur == target => {}
            Ok(cur) => {
                info!(
                    ec = ?cur,
                    target,
                    "persisted top-up not resumed: EC no longer holds its target (EC untouched)"
                );
                self.persist_no_top_up_locked(st);
                return;
            }
            Err(e) => return untrusted(st, format!("cannot read the EC charge limit: {e}")),
        }
        if let Some(why) = top_up.expiry_reason(state_store::now_unix_secs()) {
            match ctrl.set_charge_limit(revert) {
                Ok(_) => {
                    info!("persisted top-up expired ({why}): charge limit restored to {revert}%");
                    st.expected.charge_limit_pct = Some(revert);
                    self.persist_no_top_up_locked(st);
                }
                // State kept: the next start retries the revert.
                Err(e) => untrusted(
                    st,
                    format!("expired top-up ({why}) but restoring {revert}% failed: {e}"),
                ),
            }
            return;
        }
        st.top_up_active = true;
        st.top_up_target_pct = Some(target);
        st.top_up_revert_pct = Some(revert);
        st.top_up_started_at_unix = Some(top_up.started_at_unix);
        st.expected.charge_limit_pct = Some(target);
        info!(target, revert, "resumed persisted top-up");
    }

    /// After an `MSI_Event`, treats EC changes to the hotkey-owned settings
    /// as user intent rather than drift:
    ///
    /// * Cooler Boost turned on by the hardware key: a
    ///   [`DEFAULT_COOLER_BOOST_DURATION`] override is installed; turned off:
    ///   any Cooler Boost override is cleared (thermal safety still applies).
    /// * Keyboard backlight / Win/Fn swap: `expected` adopts the new value.
    ///
    /// No-op unless an event is pending. Never writes to the EC.
    fn adopt_hardware_hotkeys_locked(&self, st: &mut State<B>) {
        let Some(ctrl) = st.controller.as_ref().cloned() else {
            st.hotkey_pending = false;
            return;
        };
        if !std::mem::take(&mut st.hotkey_pending) {
            return;
        }
        // A hardware key may have changed the backlight or Win/Fn swap.
        st.cached_prefs = None;
        match ctrl.read_cooler_boost() {
            Ok(on) if st.expected.cooler_boost.is_some_and(|e| e != on) => {
                let now = self.now();
                if on {
                    info!(
                        "Cooler Boost turned ON by hardware key: adopting it as a {:?} override",
                        DEFAULT_COOLER_BOOST_DURATION
                    );
                    merge_override(&mut st.engine, now, DEFAULT_COOLER_BOOST_DURATION, |s| {
                        s.cooler_boost = Some(true)
                    });
                } else {
                    info!("Cooler Boost turned OFF by hardware key: clearing the Cooler Boost override");
                    if let Some(mut spec) = st.engine.active_override().cloned() {
                        spec.cooler_boost = None;
                        if spec.mode.is_none() && spec.budget.is_none() {
                            st.engine.clear_override();
                        } else {
                            st.engine.set_override(now, spec);
                        }
                    }
                    // Drop the throttle fallback latch too, or the next tick
                    // would immediately flip Cooler Boost back on.
                    st.fallback_boost_until = None;
                    st.fallback_throttle_since = None;
                }
                st.expected.cooler_boost = Some(on);
            }
            Ok(_) => {}
            Err(e) => warn!("hotkey adoption: reading Cooler Boost failed: {e}"),
        }
        if let Some(want) = st.expected.keyboard_backlight {
            match ctrl.read_keyboard_backlight() {
                Ok(Some(level)) if level != want => {
                    info!(
                        from = want,
                        to = level,
                        "keyboard backlight changed by hardware key: adopted"
                    );
                    st.expected.keyboard_backlight = Some(level);
                    // The user picked a level: never "restore" over it.
                    st.kbd_auto_dim = None;
                }
                Ok(_) => {}
                Err(e) => debug!("hotkey adoption: keyboard backlight unreadable: {e}"),
            }
        }
        if let Some(want) = st.expected.fn_swapped {
            match ctrl.read_fn_swap() {
                Ok(Some(swapped)) if swapped != want => {
                    info!(swapped, "Win/Fn swap changed by hardware key: adopted");
                    st.expected.fn_swapped = Some(swapped);
                }
                Ok(_) => {}
                Err(e) => debug!("hotkey adoption: Win/Fn swap unreadable: {e}"),
            }
        }
    }

    fn notify_hardware_hotkey_event(&self) {
        let mut st = self.lock_state();
        debug!("MSI_Event: hardware hotkey pressed; adopting EC changes on the next tick");
        st.hotkey_pending = true;
        self.wake(&mut st);
    }

    fn smbios(&self) -> SmbiosInfo {
        let mut s = self.smbios.lock().unwrap_or_else(|p| p.into_inner());
        s.get_or_insert_with(crate::smbios::read_smbios).clone()
    }

    /// Marks a slow onboarding operation as running, or refuses with
    /// `PRECONDITION_FAILED` if one already is.
    #[allow(clippy::result_large_err)]
    fn begin_onboarding(&self) -> Result<OnboardingBusyGuard<'_>, Response> {
        self.onboarding_busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| OnboardingBusyGuard(&self.onboarding_busy))
            .map_err(|_| {
                precondition(
                    "another onboarding probe / verify is already running; retry when it finishes",
                )
            })
    }

    /// `(pass delay, time budget)` for EC RAM dumps on this backend.
    fn dump_pacing(&self, hardware_budget: Duration) -> (Duration, Duration) {
        if self.controller_config.min_write_spacing.is_zero() {
            (Duration::ZERO, Duration::from_secs(5))
        } else {
            (Duration::from_millis(200), hardware_budget)
        }
    }

    /// Read-only probe of the live EC.
    ///
    /// The slow WMI reads run without the state lock (policy ticks and IPC
    /// continue); the lock is only taken to record the result. A full EC
    /// RAM dump needs an elevated caller.
    fn probe_hardware(&self, include_ec_dump: bool, peer: PeerIdentity) -> Response {
        info!(
            include_ec_dump,
            admin = peer.is_elevated_admin,
            "IPC: probe_hardware"
        );
        if include_ec_dump {
            if let Err(r) = Self::require_admin(peer) {
                return r;
            }
        }
        let _busy = match self.begin_onboarding() {
            Ok(g) => g,
            Err(r) => return r,
        };
        let smbios = self.smbios();
        let mut r = match run_probe_readonly(self.backend.as_ref(), smbios) {
            Ok(r) => r,
            Err(e) => {
                warn!("probe_hardware failed: {e}");
                return ec_error_response(&e);
            }
        };
        if include_ec_dump {
            let (delay, budget) = self.dump_pacing(Duration::from_secs(10));
            r.ec_dump = Some(dump_ec_ram(self.backend.as_ref(), 3, delay, 8, budget));
        }

        let mut st = self.lock_state();
        r.events.extend(st.onboarding_events.iter().cloned());
        let draft_toml = r.to_draft_toml();
        let markdown = r.to_markdown_report();
        let firmware = r.firmware.clone();
        let board_id = r.board_id();
        let fan_count = r.fan_count();
        let keep_existing =
            !peer.is_elevated_admin && st.cached_probe.as_ref().is_some_and(CachedProbe::protected);
        let probe_id = if keep_existing {
            info!("unprivileged probe: keeping the verified administrator probe cached");
            None
        } else {
            st.next_probe_seq += 1;
            let probe_id = format!("probe-{}", st.next_probe_seq);
            st.cached_probe = Some(CachedProbe {
                probe_id: probe_id.clone(),
                firmware: firmware.clone(),
                created_at: Instant::now(),
                layout_defaults_ok: r.layout_defaults_ok(),
                report: r,
                verified: false,
                write_checks_ok: false,
                admin: peer.is_elevated_admin,
                detected_rpm_formula: None,
                ambiguous_rpm: false,
                cpu_raw_before: None,
                cpu_raw_during: None,
            });
            Some(probe_id)
        };
        Response::ProbeReport {
            draft_toml,
            markdown,
            firmware,
            board_id,
            fan_count,
            probe_id,
        }
    }

    #[allow(clippy::result_large_err)]
    fn require_admin(peer: PeerIdentity) -> Result<(), Response> {
        if peer.is_elevated_admin {
            Ok(())
        } else {
            Err(Response::error(
                error_codes::ADMIN_REQUIRED,
                "administrator privileges required (run from an elevated PowerShell)",
            ))
        }
    }

    /// The cached probe `probe_id`, if it exists and has not expired.
    #[allow(clippy::result_large_err)]
    fn check_cached_probe<'a>(
        st: &'a State<B>,
        probe_id: &str,
    ) -> Result<&'a CachedProbe, Response> {
        let Some(cached) = st.cached_probe.as_ref() else {
            return Err(precondition("no cached probe; run probe_hardware first"));
        };
        if cached.probe_id != probe_id {
            return Err(Response::error(
                error_codes::INVALID_ARGUMENT,
                format!("probe_id {probe_id:?} does not match active probe"),
            ));
        }
        if cached.expired() {
            return Err(precondition(format!(
                "cached probe expired (older than {} min); re-run probe_hardware",
                PROBE_TTL.as_secs() / 60
            )));
        }
        Ok(cached)
    }

    fn onboard_verify(
        &self,
        probe_id: &str,
        include_ec_dump: bool,
        peer: PeerIdentity,
    ) -> Response {
        if let Err(r) = Self::require_admin(peer) {
            return r;
        }
        info!(probe_id, include_ec_dump, "IPC: onboard_verify");
        let _busy = match self.begin_onboarding() {
            Ok(g) => g,
            Err(r) => return r,
        };
        let smbios = self.smbios();

        // Preconditions under the lock; the slow EC work runs without it.
        // While `_busy` is held no other probe / verify / trial start can
        // run, and in Standby Mode the ticker never touches the EC.
        let (cached_fw, cached_dump) = {
            let st = self.lock_state();
            if st.controller.is_some() || st.trial.is_some() {
                return precondition(
                    "write verification only runs in Standby Mode; a board profile or \
                     Trial Mode is active (`msi-ec onboard --revert` first)",
                );
            }
            let cached = match Self::check_cached_probe(&st, probe_id) {
                Ok(c) => c,
                Err(r) => return r,
            };
            if cached.firmware != self.firmware {
                return precondition("EC firmware changed since probe; re-run probe_hardware");
            }
            (cached.firmware.clone(), cached.report.ec_dump.clone())
        };
        match self.backend.read_firmware_version() {
            Ok(live) if live.trim_matches(|c: char| c.is_whitespace() || c == '\0') == cached_fw => {}
            Ok(live) => {
                return precondition(format!(
                    "live EC firmware {live:?} differs from the probed {cached_fw:?}; re-run probe_hardware"
                ))
            }
            Err(e) => return ec_error_response(&e),
        }

        let baseline_dump = if include_ec_dump {
            cached_dump.or_else(|| {
                let (delay, budget) = self.dump_pacing(Duration::from_secs(15));
                Some(dump_ec_ram(self.backend.as_ref(), 2, delay, 8, budget))
            })
        } else {
            None
        };
        let settle = self.controller_config.min_write_spacing;
        let checked = run_probe_with_write_check_timed(self.backend.as_ref(), smbios, settle);
        let pulse = checked.as_ref().ok().map(|_| {
            run_rpm_formula_pulse(
                self.backend.as_ref(),
                baseline_dump.as_ref(),
                self.rpm_pulse_duration,
            )
        });

        let mut st = self.lock_state();
        let mut report = match checked {
            Ok(r) => r,
            Err(e) => {
                st.onboarding_events.push(ProbeEvent {
                    step: "onboard_verify".into(),
                    operation: "write_check".into(),
                    register: None,
                    detail: e.to_string(),
                    reverted: Some(true),
                    readback: None,
                });
                return ec_error_response(&e);
            }
        };
        let pulse = pulse.expect("pulse runs whenever the write check succeeded");
        report.ec_dump = baseline_dump;
        report.pulse_diff = pulse.pulse_diff;
        st.onboarding_events.extend(pulse.events.iter().cloned());
        report.events.extend(st.onboarding_events.iter().cloned());

        let write_checks_ok = !report.write_checks.is_empty()
            && report
                .write_checks
                .iter()
                .all(|c| c.writable() && c.restored());
        let layout_ok = report.layout_defaults_ok();
        let markdown = report.to_markdown_report();
        match st.cached_probe.as_mut() {
            Some(c) if c.probe_id == probe_id => {
                c.report = report;
                c.verified = true;
                c.write_checks_ok = write_checks_ok;
                c.layout_defaults_ok &= layout_ok;
                c.detected_rpm_formula = pulse.detected_formula.map(formula_to_wire);
                c.ambiguous_rpm = pulse.ambiguous;
                c.cpu_raw_before = Some(pulse.cpu_raw_before);
                c.cpu_raw_during = Some(pulse.cpu_raw_during);
            }
            _ => {
                return precondition(
                    "cached probe was replaced during verification; re-run onboarding",
                )
            }
        }
        Response::OnboardVerified(OnboardVerifyReport {
            probe_id: probe_id.to_owned(),
            write_checks_ok,
            detected_rpm_formula: pulse.detected_formula.map(formula_to_wire),
            ambiguous_rpm: pulse.ambiguous,
            cpu_raw_before: pulse.cpu_raw_before,
            cpu_raw_during: pulse.cpu_raw_during,
            markdown,
        })
    }

    fn onboard_start_trial(
        &self,
        probe_id: &str,
        gpu_fan: bool,
        rpm_formula: RpmFormulaWire,
        duration_secs: Option<u32>,
        peer: PeerIdentity,
    ) -> Response {
        if let Err(r) = Self::require_admin(peer) {
            return r;
        }
        info!(probe_id, gpu_fan, ?rpm_formula, "IPC: onboard_start_trial");
        // Never start a trial while a probe / verify is touching the EC.
        let _busy = match self.begin_onboarding() {
            Ok(g) => g,
            Err(r) => return r,
        };
        let mut st = self.lock_state();
        if st.controller.is_some() || st.trial.is_some() {
            return precondition(
                "Trial Mode can only start from Standby Mode (a board profile or trial is already active)",
            );
        }
        let cached = match Self::check_cached_probe(&st, probe_id) {
            Ok(c) => c,
            Err(r) => return r,
        };
        if cached.firmware != self.firmware {
            return precondition("EC firmware changed since probe; re-run probe_hardware");
        }
        if !cached.verified {
            return precondition("probe not verified; run OnboardVerify (`msi-ec onboard`) first");
        }
        if !cached.write_checks_ok {
            return precondition(
                "write verification failed (registers did not accept or restore test values); \
                 Trial Mode refused",
            );
        }
        if !cached.layout_defaults_ok {
            return precondition(
                "Shift (0xD2) / fan mode (0xD4) registers do not hold MSI-default values; this board \
                 likely uses a different register layout, so Trial Mode is refused",
            );
        }
        let board = match cached
            .report
            .build_conservative_profile(gpu_fan, formula_from_wire(rpm_formula))
        {
            Ok(b) => b,
            Err(e) => return ec_error_response(&e),
        };

        let config = load_config_or_default(&self.config_path, &board);
        if let Err(e) = config.validate(&board) {
            return Response::error(error_codes::INVALID_CONFIG, e.to_string());
        }

        let ctrl = Arc::new(EcController::with_config(
            Arc::clone(&self.backend),
            board.clone(),
            self.controller_config,
        ));
        if let Err(e) = ctrl
            .set_cooler_boost(false)
            .and_then(|_| ctrl.apply_fan_curve(&config.safe_fallback_curve))
        {
            let _ = ctrl.set_cooler_boost(false);
            let _ = ctrl.set_fan_mode(FanMode::Auto);
            st.onboarding_events.push(ProbeEvent {
                step: "trial_start".into(),
                operation: "startup_safety_apply".into(),
                register: None,
                detail: e.to_string(),
                reverted: Some(true),
                readback: None,
            });
            return ec_error_response(&e);
        }

        let secs = u64::from(
            duration_secs
                .unwrap_or(TRIAL_DEFAULT_SECS)
                .clamp(TRIAL_MIN_SECS, TRIAL_MAX_SECS),
        );
        st.controller = Some(ctrl);
        st.pending_auto_restore = None;
        st.standby = None;
        st.active_is_draft = false;
        st.verified_optional_features.clear();
        st.cached_optional_candidates = None;
        st.probation = ProbationStrikes::default();
        st.engine = AutoModeEngine::new(config.clone());
        st.expected = ExpectedState {
            shift_mode: None,
            fan_mode: Some(FanMode::Advanced),
            cooler_boost: Some(false),
            fan_curve: Some(config.safe_fallback_curve),
            gpu_fan_curve: None,
            ..Default::default()
        };
        st.gpu_curve_writable = false;
        st.gpu_write_mismatch_strikes = 0;
        st.gpu_write_pending = false;
        st.force_reapply = true;
        st.trial = Some(TrialState {
            board: board.clone(),
            deadline: Instant::now() + Duration::from_secs(secs),
            rpm_formula,
            gpu_fan,
        });
        if let Err(e) = self.tick_locked(&mut st) {
            warn!("initial trial tick failed (reverting to standby): {e}");
            if st.controller.is_some() {
                self.revert_to_standby_locked(&mut st, format!("initial trial tick failed: {e}"));
            }
            return ec_error_response(&e);
        }
        self.record_onboarding_locked(
            &mut st,
            &format!(
                "trial started: {} ({secs}s, {rpm_formula:?}, gpu_fan={gpu_fan})",
                board.board_id
            ),
            None,
        );
        Response::TrialStarted(OnboardingTrialStatus {
            remaining_secs: secs,
            board_id: board.board_id,
            firmware: self.firmware.clone(),
            rpm_formula,
            gpu_fan,
        })
    }

    fn onboard_commit(&self, peer: PeerIdentity) -> Response {
        if let Err(r) = Self::require_admin(peer) {
            return r;
        }
        info!("IPC: onboard_commit");
        let mut st = self.lock_state();
        let Some(trial) = st.trial.as_ref() else {
            return Response::error(
                error_codes::PRECONDITION_FAILED,
                "no active onboarding trial to commit",
            );
        };
        if Instant::now() >= trial.deadline {
            let why = "onboarding trial auto-reverted: trial window expired without commit";
            let note = self.revert_to_standby_locked(&mut st, why.to_owned());
            return Response::error(
                error_codes::PRECONDITION_FAILED,
                format!("onboarding trial expired before commit; {note}"),
            );
        }
        let boards_dir = self.boards_dir.clone().unwrap_or_else(default_boards_dir);
        let drafts_dir = boards_dir.join("drafts");
        let mut slug = String::new();
        let mut prev_dash = true;
        for c in trial.board.board_id.chars() {
            if c.is_ascii_alphanumeric() {
                slug.push(c.to_ascii_lowercase());
                prev_dash = false;
            } else if !prev_dash {
                slug.push('-');
                prev_dash = true;
            }
        }
        if slug.ends_with('-') {
            slug.pop();
        }
        if slug.is_empty() {
            slug.push_str("msi-board");
        }
        let path = drafts_dir.join(format!("draft-{slug}.toml"));
        let toml_body = match trial.board.to_toml_string() {
            Ok(s) => s,
            Err(e) => return ec_error_response(&e),
        };
        if let Err(e) = crate::state_store::write_bytes_atomic(&path, toml_body.as_bytes()) {
            return Response::error(
                error_codes::INTERNAL,
                format!("failed to write {}: {e}", path.display()),
            );
        }
        let board_id = trial.board.board_id.clone();
        // The committed board keeps running on the user's config.toml (when
        // it validates for this board), as it will after the next restart.
        let config = load_config_or_default(&self.config_path, &trial.board);
        if st.engine.config() != &config {
            st.engine.update_config(config);
            st.force_reapply = true;
        }
        st.trial = None;
        // The Draft Probation watchdog stays armed after commit.
        st.active_is_draft = true;
        st.committed_draft_path = Some(path.clone());
        // Quick read-only optional-feature detection (opt-in via
        // `onboard_test_feature` / `onboard_set_feature`).
        st.verified_optional_features.clear();
        st.cached_optional_candidates = Some(candidates_to_wire(detect_optional_candidates(
            self.backend.as_ref(),
        )));
        self.record_onboarding_locked(
            &mut st,
            &format!("trial committed: {board_id} -> {}", path.display()),
            None,
        );
        Response::BoardCommitted {
            path: path.display().to_string(),
            board_id,
            firmware: self.firmware.clone(),
        }
    }

    fn onboard_revert(&self, peer: PeerIdentity) -> Response {
        if let Err(r) = Self::require_admin(peer) {
            return r;
        }
        info!("IPC: onboard_revert");
        let mut st = self.lock_state();
        if st.controller.is_none() {
            // A draft that failed at startup is still on disk: remove it.
            let note = match st.committed_draft_path.take() {
                Some(path) => match remove_draft_file(&path) {
                    Ok(()) => format!("already in Standby Mode; removed draft {}", path.display()),
                    Err(e) => format!(
                        "already in Standby Mode; WARNING: failed to remove draft {}: {e}",
                        path.display()
                    ),
                },
                None => "already in Standby Mode".into(),
            };
            return Response::BoardReverted { note };
        }
        if st.trial.is_none() && !st.active_is_draft {
            return precondition(
                "active board is an embedded/explicit profile, not an onboarding draft",
            );
        }
        let mut notes = Vec::new();
        if let Some(path) = st.committed_draft_path.take() {
            match remove_draft_file(&path) {
                Ok(()) => notes.push(format!("removed draft {}", path.display())),
                Err(e) => notes.push(format!(
                    "WARNING: failed to remove draft {}: {e}",
                    path.display()
                )),
            }
        }
        st.active_is_draft = false;
        notes.insert(
            0,
            self.revert_to_standby_locked(&mut st, "reverted by user".into()),
        );
        Response::BoardReverted {
            note: format!("returned to Standby Mode; {}", notes.join("; ")),
        }
    }

    /// Optional-feature onboarding only runs on a committed draft board.
    #[allow(clippy::result_large_err)]
    fn require_draft_locked(st: &State<B>) -> Result<(), Response> {
        if st.controller.is_none() || st.trial.is_some() || !st.active_is_draft {
            return Err(precondition(
                "optional features can only be tested or set while a committed draft board is \
                 active (run `msi-ec onboard` and commit the trial first)",
            ));
        }
        Ok(())
    }

    /// Admin-only reversible write test of one optional feature register on
    /// the active draft board. The slow test (it holds the test value for up
    /// to a few seconds so the user can see it) runs without the state lock.
    fn onboard_test_feature(&self, feature: OptionalFeature, peer: PeerIdentity) -> Response {
        if let Err(r) = Self::require_admin(peer) {
            return r;
        }
        info!(?feature, "IPC: onboard_test_feature");
        let _busy = match self.begin_onboarding() {
            Ok(g) => g,
            Err(r) => return r,
        };
        {
            let st = self.lock_state();
            if let Err(r) = Self::require_draft_locked(&st) {
                return r;
            }
            // The policy loop owns an enabled feature's register; testing it
            // unlocked could race the ticker's writes.
            if st
                .controller
                .as_ref()
                .is_some_and(|c| optional_feature_enabled(c.board(), feature))
            {
                return precondition(format!(
                    "{feature:?} is already enabled on the draft board; disable it before re-testing"
                ));
            }
        }

        let hold = if self.controller_config.min_write_spacing.is_zero() {
            Duration::ZERO
        } else {
            match feature {
                OptionalFeature::ChargeLimit => Duration::from_millis(20),
                OptionalFeature::KeyboardBacklight => Duration::from_millis(2000),
                OptionalFeature::FnSwap => Duration::from_millis(3000),
            }
        };
        let result = test_optional_feature(self.backend.as_ref(), feature, hold);

        let mut st = self.lock_state();
        let report = match result {
            Ok(r) => r,
            Err(e) => {
                warn!(?feature, "onboard_test_feature failed: {e}");
                st.verified_optional_features.remove(&feature);
                st.onboarding_events.push(ProbeEvent {
                    step: "optional_feature".into(),
                    operation: format!("test_{feature:?}"),
                    register: None,
                    detail: e.to_string(),
                    reverted: None,
                    readback: None,
                });
                return ec_error_response(&e);
            }
        };
        let passed = report.passive_candidate && report.writable && report.restored;
        // The draft may have been reverted while the test ran unlocked.
        if passed && st.active_is_draft && st.controller.is_some() {
            st.verified_optional_features.insert(feature, report.reg);
        } else {
            st.verified_optional_features.remove(&feature);
        }
        if !report.restored {
            error!(
                ?feature,
                reg = report.reg,
                "optional feature test: original byte not confirmed restored"
            );
        }
        self.record_onboarding_locked(
            &mut st,
            &format!(
                "optional feature {feature:?} tested ({}): {}",
                if passed { "passed" } else { "not verified" },
                report.note
            ),
            None,
        );
        Response::FeatureTested(report)
    }

    /// Admin-only: enables (after a passed `onboard_test_feature`) or
    /// disables an optional feature on the active draft board, rewrites the
    /// draft file atomically and hot-swaps the controller.
    fn onboard_set_feature(
        &self,
        feature: OptionalFeature,
        enabled: bool,
        peer: PeerIdentity,
    ) -> Response {
        if let Err(r) = Self::require_admin(peer) {
            return r;
        }
        info!(?feature, enabled, "IPC: onboard_set_feature");
        let mut st = self.lock_state();
        if let Err(r) = Self::require_draft_locked(&st) {
            return r;
        }
        let Some(path) = st.committed_draft_path.clone() else {
            return precondition("the active draft board has no file on disk to update");
        };
        let Some(ctrl) = st.controller.as_ref().cloned() else {
            return standby_error();
        };
        let verified_reg = match (
            enabled,
            st.verified_optional_features.get(&feature).copied(),
        ) {
            (false, _) => None,
            (true, Some(reg)) => Some(reg),
            (true, None) => {
                return precondition(format!(
                    "{feature:?} has not passed onboard_test_feature on this draft board; \
                     test it first"
                ))
            }
        };
        if !enabled && feature == OptionalFeature::ChargeLimit && st.top_up_active {
            return precondition(
                "a charge top-up is active; cancel it before disabling the charge limit",
            );
        }

        let mut board = ctrl.board().clone();
        match feature {
            OptionalFeature::ChargeLimit => {
                board.charge_limit = verified_reg.map(|reg| ChargeLimitConfig {
                    reg,
                    offset: 0x80,
                    min_pct: 50,
                    max_pct: 100,
                });
            }
            OptionalFeature::KeyboardBacklight => {
                board.keyboard_backlight = verified_reg.map(|reg| KeyboardBacklightConfig {
                    reg,
                    base: 0x80,
                    max_level: 3,
                });
            }
            OptionalFeature::FnSwap => {
                board.fn_swap = verified_reg.map(|reg| FnSwapConfig {
                    reg,
                    mask: 0x10,
                    swapped_bits: 0x10,
                    normal_bits: 0x00,
                });
            }
        }
        if let Err(e) = board.validate() {
            return ec_error_response(&e);
        }
        let toml_body = match board.to_toml_string() {
            Ok(s) => s,
            Err(e) => return ec_error_response(&e),
        };
        // The draft must reload at the next startup exactly as it runs now.
        if let Err(e) = BoardProfile::from_toml_str(&toml_body) {
            return Response::error(
                error_codes::INTERNAL,
                format!("updated draft board does not re-parse: {e}"),
            );
        }
        if let Err(e) = state_store::write_bytes_atomic(&path, toml_body.as_bytes()) {
            return Response::error(
                error_codes::INTERNAL,
                format!("failed to write {}: {e}", path.display()),
            );
        }

        // Hot-swap the controller onto the updated board.
        let config = load_config_or_default(&self.config_path, &board);
        st.controller = Some(Arc::new(EcController::with_config(
            Arc::clone(&self.backend),
            board,
            self.controller_config,
        )));
        if st.engine.config() != &config {
            st.engine.update_config(config);
        }
        if !enabled {
            match feature {
                OptionalFeature::ChargeLimit => st.expected.charge_limit_pct = None,
                OptionalFeature::KeyboardBacklight => {
                    st.expected.keyboard_backlight = None;
                    st.kbd_auto_dim = None;
                }
                OptionalFeature::FnSwap => st.expected.fn_swapped = None,
            }
        }
        st.force_reapply = true;
        let cached = st.cached_optional_candidates.get_or_insert_with(|| {
            candidates_to_wire(detect_optional_candidates(self.backend.as_ref()))
        });
        if let (OptionalFeature::ChargeLimit, Some(reg)) = (feature, verified_reg) {
            cached.charge_limit_reg = Some(reg);
        }

        let note = match verified_reg {
            Some(reg) => format!("{feature:?} enabled at 0x{reg:02X} on the draft board"),
            None => format!("{feature:?} disabled on the draft board"),
        };
        self.record_onboarding_locked(
            &mut st,
            &format!("optional feature: {note} ({})", path.display()),
            None,
        );
        self.wake(&mut st);
        Response::FeatureUpdated {
            feature,
            enabled,
            path: path.display().to_string(),
            note,
        }
    }

    /// Hands the fan back to firmware: Cooler Boost off, then `FanMode::Auto`
    /// confirmed by an independent read-back.
    fn restore_ec_auto(ctrl: &EcController<Arc<B>>) -> Result<(), EcError> {
        let boost = ctrl.set_cooler_boost(false).map(|_| ());
        ctrl.set_fan_mode(FanMode::Auto)?;
        match ctrl.read_fan_mode()? {
            FanMode::Auto => boost,
            other => Err(EcError::InvalidArgument(format!(
                "fan mode reads back {other:?} after writing Auto"
            ))),
        }
    }

    /// Drops the active controller (trial or draft) and enters Standby Mode,
    /// returning the EC hand-back outcome (`"EC Auto restored"` or a
    /// `WARNING: ...`), which is also appended to `last_trial_revert_reason`.
    fn revert_to_standby_locked(&self, st: &mut State<B>, reason: String) -> String {
        st.cached_telemetry = None;
        st.cached_prefs = None;
        st.fallback_throttle_since = None;
        st.fallback_boost_until = None;
        st.cpu_throttle_streak = 0;
        st.last_throttle_sample = None;
        let note = match st.controller.take() {
            Some(ctrl) => match Self::restore_ec_auto(&ctrl) {
                Ok(()) => {
                    st.pending_auto_restore = None;
                    "EC Auto restored".to_owned()
                }
                Err(e) => {
                    error!("revert to Standby Mode: failed to confirm EC Auto: {e}");
                    // Keep the controller alive so the ticker can retry.
                    st.pending_auto_restore = Some(ctrl);
                    format!("WARNING: failed to confirm EC Auto (will retry): {e}")
                }
            },
            None => "no active board (EC untouched)".to_owned(),
        };
        let reason = format!("{reason}; {note}");
        let was = if st.trial.is_some() { "trial" } else { "draft" };
        self.record_onboarding_locked(
            st,
            &format!("{was} reverted: {reason}"),
            Some(reason.as_str()),
        );
        st.active_is_draft = false;
        st.verified_optional_features.clear();
        st.cached_optional_candidates = None;
        st.probation = ProbationStrikes::default();
        let _ = st.os_power.restore();
        st.trial = None;
        st.preview_curve = None;
        st.in_standby = false;
        st.expected = ExpectedState::default();
        st.onboarding_events.push(ProbeEvent {
            step: "trial".into(),
            operation: "revert_to_standby".into(),
            register: None,
            detail: reason.clone(),
            reverted: Some(true),
            readback: None,
        });
        let smbios = self.smbios();
        let registry = BoardRegistry::load(self.boards_dir.as_deref());
        let boards_dir = self
            .boards_dir
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| default_boards_dir().display().to_string());
        st.standby = Some(StandbyStatus {
            reason: StandbyReason::UnsupportedBoard,
            firmware: self.firmware.clone(),
            smbios_model: smbios.model,
            smbios_board_id: smbios.board_id,
            known_prefixes: registry.known_prefixes(),
            boards_dir,
            last_trial_revert_reason: Some(reason),
            onboarding: None,
        });
        note
    }

    /// Standby Mode with an unconfirmed EC hand-back: retries
    /// [`Self::restore_ec_auto`] on the held controller. On success the
    /// controller is released and the revert reason / journal updated.
    fn retry_pending_auto_restore_locked(&self, st: &mut State<B>) {
        if st.controller.is_some() {
            // A new trial / board owns the EC now.
            st.pending_auto_restore = None;
            return;
        }
        let Some(ctrl) = st.pending_auto_restore.clone() else {
            return;
        };
        match Self::restore_ec_auto(&ctrl) {
            Ok(()) => {
                st.pending_auto_restore = None;
                info!("pending EC Auto hand-back confirmed on retry");
                let reason = match st
                    .standby
                    .as_ref()
                    .and_then(|s| s.last_trial_revert_reason.clone())
                    .or_else(|| st.onboarding_journal.last_revert_reason.clone())
                {
                    Some(prev) => format!("{prev}; EC Auto restored on retry"),
                    None => "EC Auto restored on retry".to_owned(),
                };
                if let Some(sb) = st.standby.as_mut() {
                    sb.last_trial_revert_reason = Some(reason.clone());
                }
                self.record_onboarding_locked(
                    st,
                    "pending EC Auto hand-back confirmed on retry",
                    Some(reason.as_str()),
                );
            }
            Err(e) => warn!("pending EC Auto hand-back retry failed: {e}"),
        }
    }

    /// Writes `curve` to the GPU fan bank. A read-back mismatch is not an
    /// error here: it counts a strike (see [`Self::record_gpu_mismatch`]) and
    /// the write is retried on the next tick. Other errors propagate.
    fn write_gpu_curve_locked(
        &self,
        ctrl: &EcController<Arc<B>>,
        st: &mut State<B>,
        curve: &FanCurve,
        ops: &mut Vec<RegisterVerification>,
    ) -> Result<(), EcError> {
        match ctrl.apply_gpu_fan_curve(curve) {
            Ok(r) => {
                st.gpu_write_mismatch_strikes = 0;
                st.gpu_write_pending = false;
                ops.extend(r.operations);
                st.expected.gpu_fan_curve = Some(*curve);
                Ok(())
            }
            Err(e @ EcError::VerificationMismatch { .. }) => {
                Self::record_gpu_mismatch(st, &e);
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// Counts a GPU curve verification failure; at
    /// [`GPU_MISMATCH_STRIKE_LIMIT`] GPU curve control is downgraded to
    /// read-only for good (resume / reapply never re-enable it).
    fn record_gpu_mismatch(st: &mut State<B>, e: &EcError) {
        st.gpu_write_mismatch_strikes = st.gpu_write_mismatch_strikes.saturating_add(1);
        if st.gpu_write_mismatch_strikes < GPU_MISMATCH_STRIKE_LIMIT {
            st.gpu_write_pending = true;
            warn!(
                strikes = st.gpu_write_mismatch_strikes,
                limit = GPU_MISMATCH_STRIKE_LIMIT,
                "GPU curve write failed verification (will retry): {e}"
            );
            return;
        }
        warn!(
            strikes = st.gpu_write_mismatch_strikes,
            "GPU curve registers ignored by firmware; downgrading GPU curve control to read-only ({e})"
        );
        st.gpu_curve_writable = false;
        st.gpu_write_pending = false;
        st.expected.gpu_fan_curve = None;
        if st
            .preview_curve
            .is_some_and(|(fan, _, _)| fan == FanTarget::Gpu)
        {
            st.preview_curve = None;
        }
    }

    /// Trial Mode dead-man's switch and Draft Probation watchdog. Returns why
    /// the trial / draft board must be reverted to EC Auto, or `None`. A
    /// no-op for vetted (embedded / explicit) boards.
    ///
    /// Trips on: trial expiry; a 0 °C CPU reading (trial only); critical
    /// CPU / GPU temperature (first reading in a trial,
    /// [`PROBATION_STRIKE_LIMIT`] consecutive ticks on a committed draft); 0 RPM at >= [`PROBATION_ZERO_RPM_TEMP_C`] for
    /// [`PROBATION_STRIKE_LIMIT`] ticks; [`PROBATION_STRIKE_LIMIT`]
    /// consecutive write read-back mismatches (any write failure in a trial).
    fn probation_check(
        st: &mut State<B>,
        telem: &msi_ec_protocol::TelemetrySnapshot,
        result: &Result<(), EcError>,
    ) -> Option<String> {
        let is_trial = st.trial.is_some();
        if !is_trial && !st.active_is_draft {
            return None;
        }
        if st
            .trial
            .as_ref()
            .is_some_and(|t| Instant::now() >= t.deadline)
        {
            return Some("trial window expired without commit".into());
        }
        if is_trial && telem.cpu_temp_c == 0 {
            return Some("telemetry anomaly (CPU temperature reads 0 C)".into());
        }
        let cfg = st.engine.config();
        let (crit, gpu_crit) = (cfg.critical_temp_c, cfg.gpu_critical_temp_c);
        let critical = if telem.cpu_temp_c >= crit {
            Some(format!(
                "critical CPU temperature ({} C >= {crit} C)",
                telem.cpu_temp_c
            ))
        } else {
            telem
                .gpu_temp_c
                .filter(|&g| g >= gpu_crit)
                .map(|g| format!("critical GPU temperature ({g} C >= {gpu_crit} C)"))
        };
        let p = &mut st.probation;
        match critical {
            // A trial trips on the first critical reading.
            Some(why) if is_trial => return Some(why),
            // A committed draft tolerates brief spikes: it trips only after
            // PROBATION_STRIKE_LIMIT consecutive critical ticks.
            Some(why) => {
                p.critical_temp_strikes = p.critical_temp_strikes.saturating_add(1);
                if p.critical_temp_strikes >= PROBATION_STRIKE_LIMIT {
                    return Some(format!(
                        "{why} for {PROBATION_STRIKE_LIMIT} consecutive ticks"
                    ));
                }
            }
            None => p.critical_temp_strikes = 0,
        }
        if telem.cpu_temp_c >= PROBATION_ZERO_RPM_TEMP_C && telem.fan_rpm == 0 {
            p.zero_rpm_hot = p.zero_rpm_hot.saturating_add(1);
            if p.zero_rpm_hot >= PROBATION_STRIKE_LIMIT {
                return Some(format!(
                    "fan RPM stayed 0 at >= {PROBATION_ZERO_RPM_TEMP_C} C for {PROBATION_STRIKE_LIMIT} ticks"
                ));
            }
        } else {
            p.zero_rpm_hot = 0;
        }
        match result {
            Ok(()) => p.mismatch = 0,
            Err(e) if is_trial || matches!(e, EcError::VerificationMismatch { .. }) => {
                p.mismatch = p.mismatch.saturating_add(1);
                if p.mismatch >= PROBATION_STRIKE_LIMIT {
                    return Some(format!(
                        "{PROBATION_STRIKE_LIMIT} consecutive EC write verification failures (last: {e})"
                    ));
                }
            }
            // Transient backend errors on a committed draft neither count
            // nor clear the mismatch streak.
            Err(_) => {}
        }
        None
    }

    /// EC telemetry failed (e.g. a WMI timeout with the CPU throttled to a
    /// few hundred MHz), so the engine cannot tick: once the throttle has
    /// outlasted the stage-2 sustain, engage Cooler Boost directly with a
    /// single write and latch it for `throttle_cooldown_secs` (held across
    /// healthy ticks by `tick_locked`). Skipped during a trial and when the
    /// user explicitly turned Cooler Boost off.
    /// `shaped_hint_applied`: [`Self::telemetry_failure_os_power_fallback_locked`]
    /// already applied a complete (turbo-off when throttled) hint this tick,
    /// so the partial turbo-off hint is not sent on top of it.
    fn telemetry_failure_boost_fallback_locked(
        &self,
        st: &mut State<B>,
        ctrl: &EcController<Arc<B>>,
        now: Instant,
        ac_online: bool,
        shaped_hint_applied: bool,
    ) {
        let cfg = st.engine.config();
        if st.trial.is_some() || !cfg.throttle_recovery_enabled || !st.cpu_throttled() {
            return;
        }
        let manual_boost_off =
            st.engine.active_override().and_then(|o| o.cooler_boost) == Some(false);
        let effective_budget = st
            .last_decision
            .as_ref()
            .map_or(cfg.default_noise_budget, |d| d.effective_budget);
        let sustain = Duration::from_secs_f64(
            cfg.throttle_boost_sustain_secs
                * if effective_budget == NoiseBudget::Quiet {
                    2.0
                } else {
                    1.0
                },
        );
        let cooldown = Duration::from_secs_f64(cfg.throttle_cooldown_secs);
        let os_power_hints = cfg.os_power_hints_enabled;
        if manual_boost_off
            || !st
                .fallback_throttle_since
                .is_some_and(|t| now.saturating_duration_since(t) >= sustain)
        {
            return;
        }
        st.fallback_boost_until = Some(now + cooldown);
        if st.expected.cooler_boost != Some(true) {
            warn!(
                sustain_secs = sustain.as_secs_f64(),
                "EC telemetry unavailable while CPU is hardware-throttled: \
                 forcing Cooler Boost on (fallback)"
            );
            // Write-only and uncancelled: no read can be fast-failed by a
            // stuck WMI worker, and a timed-out write still runs later.
            match ctrl.force_cooler_boost_on_best_effort() {
                Ok(()) => {
                    st.expected.cooler_boost = Some(true);
                    st.cached_telemetry = None;
                }
                Err(e) if e.to_string().contains("left queued") => warn!(
                    "fallback Cooler Boost write timed out behind a stuck WMI call; \
                     it stays queued and will execute once that call returns \
                     (will re-apply): {e}"
                ),
                Err(e) => warn!("fallback Cooler Boost write failed (will retry): {e}"),
            }
        }
        if os_power_hints && !shaped_hint_applied {
            let hint = OsPowerHint {
                epp_percent: None,
                boost_enabled: Some(false),
                boost_mode: Some(0),
                max_cpu_pct: None,
            };
            if let Err(e) = st.os_power.apply(&hint, ac_online) {
                warn!("os_power apply (fallback turbo off) failed: {e}");
            }
        }
    }

    /// EC telemetry failed, but the ACPI thermal zone (PDH, no WMI) is
    /// fresh: keep smooth OS power shaping running on the CPU temperature
    /// estimated from it (plus the learned EC offset). Only with both
    /// `os_power_hints_enabled` and `thermal_shaping_enabled`. Never touches
    /// the EC or the engine's fan / Shift state. Returns whether a merged
    /// hint was applied.
    fn telemetry_failure_os_power_fallback_locked(
        &self,
        st: &mut State<B>,
        tz_c: Option<u8>,
        os: OsSample,
    ) -> bool {
        let cfg = st.engine.config();
        if !(cfg.os_power_hints_enabled && cfg.thermal_shaping_enabled) {
            return false;
        }
        let Some(tz) = tz_c else {
            return false;
        };
        let budget = st
            .last_decision
            .as_ref()
            .map_or(cfg.default_noise_budget, |d| d.effective_budget);
        let est_cpu_c = (f32::from(tz) + st.tz_ec_offset_c)
            .round()
            .clamp(0.0, 120.0) as u8;
        let cpu_throttled = st.cpu_throttled();
        let lid_open = st.presence.lid_open();
        let display_on = st.presence.display_on();
        let Some(hint) = st.engine.tick_os_power_fallback(
            self.now(),
            est_cpu_c,
            budget,
            lid_open,
            display_on,
            os.ac_online,
            os.charge_rate_mw,
            cpu_throttled,
        ) else {
            return false;
        };
        debug!(
            thermal_zone_c = tz,
            est_cpu_c,
            ?hint,
            "EC telemetry unavailable: OS power shaping on the ACPI thermal zone"
        );
        if let Err(e) = st.os_power.apply(&hint, os.ac_online) {
            warn!("os_power apply (thermal-zone fallback) failed: {e}");
        }
        true
    }

    /// One policy step: sample, decide, write what changed (or drifted),
    /// record the intended state. Returns the write receipt and decision.
    fn tick_locked(
        &self,
        st: &mut State<B>,
    ) -> Result<(VerificationReceipt, PolicyDecision), EcError> {
        // Re-populated below only by a tick that read the EC and wrote nothing.
        st.cached_telemetry = None;
        let ctrl = st
            .controller
            .as_ref()
            .cloned()
            .ok_or_else(standby_ec_error)?;
        // Trial dead-man's switch: enforced before any EC access, so a
        // failing telemetry read cannot keep an expired trial alive.
        if st
            .trial
            .as_ref()
            .is_some_and(|t| Instant::now() >= t.deadline)
        {
            let why = "onboarding trial auto-reverted: trial window expired without commit";
            warn!("{why}; reverting to EC Auto + Standby Mode");
            let note = self.revert_to_standby_locked(st, why.to_owned());
            return Err(EcError::StandbyMode(format!("{why}; {note}")));
        }
        if !Self::should_pause_for_standby(st) && !st.in_standby {
            st.wake_pending = false;
        }
        let os = st.sensors.sample();
        st.last_os = os;
        let os_max_cpu_pct = st.os_power.read_max_cpu_pct(os.ac_online);
        let throttled_now = is_cpu_hw_throttled(
            os.cpu_freq_mhz,
            os.cpu_perf_pct,
            os_max_cpu_pct,
            os.cpu_util_pct,
        );
        // A normal reading always resets; a throttled one only counts when
        // spaced from the previous sample (rapid `apply_now` ticks don't).
        let now = Instant::now();
        let throttle_counted = !throttled_now
            || st
                .last_throttle_sample
                .is_none_or(|t| now.duration_since(t) >= CPU_THROTTLE_MIN_SAMPLE_GAP);
        if throttle_counted {
            st.cpu_throttle_streak = next_throttle_streak(st.cpu_throttle_streak, throttled_now);
            st.last_throttle_sample = Some(now);
        }
        // Fresh ACPI thermal zone (`None` once frozen for 30 s).
        let tz_c = update_tz_tracker(&mut st.tz_last_change, os.thermal_zone_temp_c, now);
        self.check_top_up_locked(st, os);
        self.maybe_trigger_scheduled_top_up_locked(st, os);
        self.adopt_hardware_hotkeys_locked(st);
        let lid_open = st.presence.lid_open();
        self.update_kbd_auto_dim_locked(st, os.ac_online, lid_open);
        let low_load = st.engine.config().low_load_cpu_pct;
        st.presence.set_ac_online(os.ac_online);
        st.presence.set_cpu_idle(os.cpu_util_pct < low_load);

        // Throttle episode for the telemetry-timeout Cooler Boost fallback,
        // tracked here because the engine only ticks on a healthy EC read.
        if !st.engine.config().throttle_recovery_enabled {
            st.fallback_throttle_since = None;
            st.fallback_boost_until = None;
        } else if st.cpu_throttled() {
            st.fallback_throttle_since = st.fallback_throttle_since.or(Some(now));
            if st.fallback_boost_until.is_some() {
                let cooldown = Duration::from_secs_f64(st.engine.config().throttle_cooldown_secs);
                st.fallback_boost_until = Some(now + cooldown);
            }
        } else if st.fallback_boost_until.is_none_or(|u| now >= u) {
            st.fallback_throttle_since = None;
            st.fallback_boost_until = None;
        }

        let read_prefs = st.prefs_due(self.prefs_cache_ttl);
        let mut telem = match ctrl.read_telemetry_ec_opts(
            os.ac_online,
            os.battery_pct,
            os.charge_rate_mw,
            os.cpu_util_pct,
            read_prefs,
        ) {
            Ok(mut t) => {
                st.sync_prefs(&mut t, read_prefs);
                t
            }
            Err(e) => {
                // A timed-out write may have landed (or not): reconcile the
                // whole EC state once reads recover.
                st.force_reapply = true;
                let shaped_hint_applied =
                    self.telemetry_failure_os_power_fallback_locked(st, tz_c, os);
                self.telemetry_failure_boost_fallback_locked(
                    st,
                    &ctrl,
                    now,
                    os.ac_online,
                    shaped_hint_applied,
                );
                // During a trial, repeated telemetry failures count as
                // probation strikes so the trial cannot run blind.
                if st.trial.is_some() {
                    st.probation.mismatch = st.probation.mismatch.saturating_add(1);
                    if st.probation.mismatch >= PROBATION_STRIKE_LIMIT {
                        let why = format!(
                            "onboarding trial auto-reverted: {PROBATION_STRIKE_LIMIT} consecutive EC failures (last telemetry read: {e})"
                        );
                        warn!("{why}; reverting to EC Auto + Standby Mode");
                        let note = self.revert_to_standby_locked(st, why.clone());
                        return Err(EcError::StandbyMode(format!("{why}; {note}")));
                    }
                }
                return Err(e);
            }
        };
        // Logged once on entry (the streak saturates past the threshold).
        if throttle_counted && st.cpu_throttle_streak == CPU_THROTTLE_TICKS {
            warn!(
                freq_mhz = ?os.cpu_freq_mhz,
                perf_pct = ?os.cpu_perf_pct,
                os_max_cpu_pct = ?os_max_cpu_pct,
                cpu_temp_c = telem.cpu_temp_c,
                "CPU clock hardware-throttled far below the OS request \
                 (lid-closed DPTF / EC BD PROCHOT?)"
            );
        }
        if let Some(tz) = tz_c {
            st.learn_tz_offset(telem.cpu_temp_c, tz);
        }
        apply_os_sample(&mut telem, &os, st.cpu_throttled());
        let signals = SystemSignals {
            cpu_temp_c: telem.cpu_temp_c,
            fan_rpm: telem.fan_rpm,
            cpu_util_pct: os.cpu_util_pct,
            ac_online: os.ac_online,
            battery_pct: os.battery_pct,
            charge_rate_mw: os.charge_rate_mw,
            presence: st.presence.state(),
            lid_open: st.presence.lid_open(),
            display_on: st.presence.display_on(),
            gpu_temp_c: telem.gpu_temp_c,
            gpu_fan_rpm: telem.gpu_fan_rpm,
            // Debounced on this very tick (streak updated above).
            cpu_throttled: telem.cpu_throttled,
        };
        let d = st.engine.tick(self.now(), &signals);

        let resumed = st.presence.take_resume_reapply();
        if resumed {
            info!("resume / S0ix exit: re-applying full EC state");
        }
        let mut reapply = resumed || std::mem::take(&mut st.force_reapply);

        let gpu_emergency_temp_c = st.engine.config().gpu_emergency_temp_c;
        // A fan preview must never block hardware-throttle recovery cooling.
        let throttle_abort = telem.cpu_throttled && st.engine.config().throttle_recovery_enabled;
        let mut active_preview: Option<FanCurve> = None;
        let mut active_gpu_preview: Option<FanCurve> = None;
        if let Some((fan, preview, deadline)) = st.preview_curve {
            let gpu_hot = fan == FanTarget::Gpu
                && telem.gpu_temp_c.is_some_and(|t| t >= gpu_emergency_temp_c);
            if Instant::now() >= deadline {
                info!(?fan, "preview curve TTL expired; restoring Auto-Mode curve");
                st.preview_curve = None;
                reapply = true;
            } else if telem.cpu_temp_c >= PREVIEW_ABORT_TEMP_C
                || gpu_hot
                || d.bag_guard
                || throttle_abort
            {
                info!(
                    ?fan,
                    temp = telem.cpu_temp_c,
                    gpu_temp = ?telem.gpu_temp_c,
                    bag_guard = d.bag_guard,
                    cpu_throttled = throttle_abort,
                    "preview curve aborted for thermal/bag safety; restoring Auto-Mode curve"
                );
                st.preview_curve = None;
                reapply = true;
            } else {
                match fan {
                    FanTarget::Cpu => active_preview = Some(preview),
                    FanTarget::Gpu => active_gpu_preview = Some(preview),
                }
            }
        }

        let target_curve = active_preview.unwrap_or(d.curve);
        let target_gpu_curve = active_gpu_preview.unwrap_or(d.gpu_curve);
        let shift_drift = !d.should_write_shift && telem.shift_mode != d.shift_mode;
        let curve_drift = !d.should_write_curve && telem.fan_mode != FanMode::Advanced;
        // A Cooler Boost forced on by the telemetry-timeout fallback is held
        // through its cooldown unless the user explicitly turned it off.
        let manual_boost_off =
            st.engine.active_override().and_then(|o| o.cooler_boost) == Some(false);
        let fallback_boost_hold = !manual_boost_off
            && st.engine.config().throttle_recovery_enabled
            && st.fallback_boost_until.is_some_and(|u| Instant::now() < u);
        let want_cooler_boost = d.cooler_boost || fallback_boost_hold;
        let boost_drift = telem.cooler_boost != want_cooler_boost;
        let write_boost = reapply || boost_drift;
        if shift_drift || curve_drift {
            info!(
                ec_shift = ?telem.shift_mode,
                want_shift = ?d.shift_mode,
                ec_fan_mode = ?telem.fan_mode,
                "EC drifted from policy state; correcting"
            );
        }

        let mut ops = Vec::new();
        let mut result: Result<(), EcError> = (|| {
            // Cooler Boost ON goes first: if a later curve write times out,
            // the fans already run flat out and `force_reapply` retries the
            // rest on the next tick.
            if want_cooler_boost && write_boost {
                ops.push(ctrl.set_cooler_boost(true)?);
            }
            if d.should_write_shift || reapply || shift_drift {
                ops.push(ctrl.set_shift_mode(d.shift_mode)?);
            }
            if active_preview.is_none() && (d.should_write_curve || reapply || curve_drift) {
                ops.extend(ctrl.apply_fan_curve(&d.curve)?.operations);
            } else if active_preview.is_some() && (reapply || curve_drift) {
                ops.extend(ctrl.apply_fan_curve(&target_curve)?.operations);
            }
            Ok(())
        })();
        if result.is_ok() && st.gpu_curve_writable {
            let policy_write = active_gpu_preview.is_none() && d.should_write_gpu_curve;
            if policy_write || reapply || curve_drift || st.gpu_write_pending {
                result = self.write_gpu_curve_locked(&ctrl, st, &target_gpu_curve, &mut ops);
            }
        }
        // Cooler Boost OFF goes last, once Shift and the curve are in place,
        // so the fans never dip before the new curve lands.
        if result.is_ok() && !want_cooler_boost && write_boost {
            result = ctrl.set_cooler_boost(false).map(|v| ops.push(v));
        }

        st.expected.shift_mode = Some(d.shift_mode);
        st.expected.fan_mode = Some(FanMode::Advanced);
        st.expected.cooler_boost = Some(want_cooler_boost);
        st.expected.fan_curve = Some(target_curve);
        st.last_decision = Some(d.clone());
        if st.engine.config().os_power_hints_enabled {
            if st.engine.config().os_power_auto_balanced_overlay {
                if let Err(e) = st.os_power.set_balanced_overlay(os.ac_online) {
                    warn!("os_power set_balanced_overlay failed: {e}");
                }
            }
            if let Some(hint) = &d.os_power_hint {
                if let Err(e) = st.os_power.apply(hint, os.ac_online) {
                    warn!("os_power apply failed: {e}");
                }
            }
        }

        // Trial Mode dead-man's switch / Draft Probation watchdog.
        if let Some(why) = Self::probation_check(st, &telem, &result) {
            let is_trial = st.trial.is_some();
            let label = if is_trial {
                "onboarding trial"
            } else {
                "draft board"
            };
            warn!(reason = %why, "{label} auto-reverting to EC Auto + Standby Mode");
            let mut why = format!("{label} auto-reverted: {why}");
            if !is_trial {
                if let Some(path) = st.committed_draft_path.take() {
                    match quarantine_draft_file(&path) {
                        Ok(q) => why.push_str(&format!("; draft quarantined as {q}")),
                        Err(e) => why.push_str(&format!(
                            "; WARNING: failed to quarantine draft {}: {e}",
                            path.display()
                        )),
                    }
                }
            }
            let note = self.revert_to_standby_locked(st, why.clone());
            return Err(EcError::StandbyMode(format!("{why}; {note}")));
        }

        if let Err(e) = result {
            st.force_reapply = true;
            return Err(e);
        }
        let receipt = VerificationReceipt::from_operations(ops);
        if receipt.operations.is_empty() {
            // Nothing written after the read: `telem` is still what the EC holds.
            st.cached_telemetry = Some((telem, Instant::now()));
        } else {
            debug!(writes = receipt.operations.len(), reason = %d.reason, "policy applied");
            st.last_receipt = Some(receipt.clone());
        }
        Ok((receipt, d))
    }

    /// Mutates the engine, ticks immediately and audits the relevant registers.
    fn apply_now(
        &self,
        audit: Audit,
        mutate: impl FnOnce(&mut AutoModeEngine, f64),
    ) -> Result<(VerificationReceipt, PolicyDecision), EcError> {
        let mut st = self.lock_state();
        let ctrl = st
            .controller
            .as_ref()
            .cloned()
            .ok_or_else(standby_ec_error)?;
        // Adopt a pending hardware-key change first, so this explicit
        // request is applied on top of it rather than undone by it.
        self.adopt_hardware_hotkeys_locked(&mut st);
        mutate(&mut st.engine, self.now());
        let (written, d) = self.tick_locked(&mut st)?;
        let e = &st.expected;
        let scope = match audit {
            Audit::Shift => ExpectedState {
                shift_mode: e.shift_mode,
                ..Default::default()
            },
            Audit::CoolerBoost => ExpectedState {
                cooler_boost: e.cooler_boost,
                ..Default::default()
            },
            Audit::Full => e.clone(),
        };
        let audit = ctrl.verify_expected_state(&scope)?;
        let r = merge_receipts(written, audit);
        st.last_receipt = Some(r.clone());
        Ok((r, d))
    }

    fn status(&self) -> Result<Response, EcError> {
        let mut st = self.lock_state();
        let Some(ctrl) = st.controller.as_ref().cloned() else {
            let mut sb = st.standby.clone().unwrap_or_else(|| StandbyStatus {
                reason: StandbyReason::UnsupportedBoard,
                firmware: self.firmware.clone(),
                smbios_model: String::new(),
                smbios_board_id: String::new(),
                known_prefixes: Vec::new(),
                boards_dir: default_boards_dir().display().to_string(),
                last_trial_revert_reason: None,
                onboarding: None,
            });
            if sb.last_trial_revert_reason.is_none() {
                sb.last_trial_revert_reason = st.onboarding_journal.last_revert_reason.clone();
            }
            sb.onboarding = self.onboarding_summary_locked(&st);
            return Ok(Response::Standby(sb));
        };
        let os = st.last_os;
        // A fresh write-free tick snapshot avoids a slow EC round trip under
        // the state lock (tray / CLI polls would otherwise queue behind it).
        let cached = st
            .cached_telemetry
            .as_ref()
            .filter(|(_, at)| {
                !self.status_cache_ttl.is_zero() && at.elapsed() < self.status_cache_ttl
            })
            .map(|(t, _)| t.clone());
        let mut telemetry = match cached {
            Some(t) => t,
            None => {
                let read_prefs = st.prefs_due(self.prefs_cache_ttl);
                let mut t = ctrl.read_telemetry_ec_opts(
                    os.ac_online,
                    os.battery_pct,
                    os.charge_rate_mw,
                    os.cpu_util_pct,
                    read_prefs,
                )?;
                st.sync_prefs(&mut t, read_prefs);
                t
            }
        };
        apply_os_sample(&mut telemetry, &os, st.cpu_throttled());
        let (epp, boost) = st.os_power.read_current(os.ac_online);
        telemetry.os_epp_percent = epp;
        telemetry.os_boost_mode = boost;
        telemetry.os_autonomous_mode = st.os_power.read_autonomous(os.ac_online);
        telemetry.os_max_cpu_pct = st.os_power.read_max_cpu_pct(os.ac_online);
        telemetry.os_power_overlay = st.os_power.read_power_overlay();
        let d = st.last_decision.as_ref();
        let trial = st.trial.as_ref().map(|t| OnboardingTrialStatus {
            remaining_secs: t
                .deadline
                .saturating_duration_since(Instant::now())
                .as_secs(),
            board_id: t.board.board_id.clone(),
            firmware: self.firmware.clone(),
            rpm_formula: t.rpm_formula,
            gpu_fan: t.gpu_fan,
        });
        Ok(Response::Status(StatusSnapshot {
            telemetry,
            auto_mode_enabled: st.engine.active_override().is_none(),
            noise_budget: d.map_or(st.engine.config().default_noise_budget, |d| {
                d.effective_budget
            }),
            presence: st.presence.state(),
            blend_t: st.engine.blend_t(),
            active_override_remaining_secs: d.and_then(|d| d.override_remaining_secs),
            reason: d.map(|d| d.reason.clone()).unwrap_or_default(),
            last_receipt: st.last_receipt.clone(),
            top_up_active: st.top_up_active,
            top_up_revert_pct: st.top_up_revert_pct.filter(|_| st.top_up_active),
            top_up_target_pct: st.top_up_target_pct.filter(|_| st.top_up_active),
            state_warning: st.state_warning.clone(),
            trial,
            onboarding: self.onboarding_summary_locked(&st),
        }))
    }

    /// Records a single verified preference write as the last receipt.
    fn preference_applied(
        &self,
        st: &mut State<B>,
        v: RegisterVerification,
        note: String,
    ) -> Response {
        let r = VerificationReceipt::from_operations(vec![v]).with_note(note);
        st.last_receipt = Some(r.clone());
        st.cached_telemetry = None;
        st.cached_prefs = None;
        Response::Applied(r)
    }

    fn apply_config(&self, new_cfg: DaemonConfig, verb: &str) -> Response {
        let path = self.config_path.display().to_string();
        let mut st = self.lock_state();
        let was_os_power = st.engine.config().os_power_hints_enabled;
        let now_os_power = new_cfg.os_power_hints_enabled;
        let was_overlay = was_os_power && st.engine.config().os_power_auto_balanced_overlay;
        let now_overlay = now_os_power && new_cfg.os_power_auto_balanced_overlay;
        let changed = st.engine.config() != &new_cfg;
        st.engine.update_config(new_cfg);
        if was_os_power && !now_os_power {
            if let Err(e) = st.os_power.restore() {
                warn!("{verb}: os_power restore failed: {e}");
            }
        } else if was_overlay && !now_overlay {
            if let Err(e) = st.os_power.restore_overlay() {
                warn!("{verb}: os_power restore_overlay failed: {e}");
            }
        }
        let mut note = format!(
            "{verb} {path}{}",
            if changed { "" } else { " (no changes)" }
        );
        if st.in_standby {
            note.push_str("; standby: applies when the display wakes");
        } else {
            match self.tick_locked(&mut st) {
                Ok((r, _)) => note.push_str(&format!(
                    "; applied immediately ({} register write(s))",
                    r.operations.len()
                )),
                Err(e) => {
                    warn!("policy tick after {verb} failed (will retry): {e}");
                    note.push_str(&format!("; immediate policy tick failed, will retry: {e}"));
                }
            }
        }
        info!("{note}");
        Response::ConfigReloaded { note: Some(note) }
    }

    fn reload_config(&self) -> Response {
        let ctrl = {
            let st = self.lock_state();
            match st.controller.as_ref().cloned() {
                Some(c) => c,
                None => return standby_error(),
            }
        };
        let path = self.config_path.display().to_string();
        info!(%path, "IPC: reload_config");
        let loaded = DaemonConfig::from_path(&self.config_path)
            .and_then(|c| c.validate(ctrl.board()).map(|()| c));
        let new_cfg = match loaded {
            Ok(c) => c,
            Err(e) => {
                warn!(%path, "config reload rejected; running config unchanged: {e}");
                return Response::error(
                    error_codes::INVALID_CONFIG,
                    format!("{path}: {e} (running config unchanged)"),
                );
            }
        };
        self.apply_config(new_cfg, "reloaded")
    }

    fn save_config(&self, toml_str: &str) -> Response {
        let ctrl = {
            let st = self.lock_state();
            if st.trial.is_some() {
                return Response::error(
                    error_codes::STANDBY_MODE,
                    "commit onboarding trial (`msi-ec onboard --commit`) before saving config.toml",
                );
            }
            match st.controller.as_ref().cloned() {
                Some(c) => c,
                None => return standby_error(),
            }
        };
        let path = self.config_path.display().to_string();
        info!(%path, "IPC: save_config");
        let parsed = DaemonConfig::from_toml_str(toml_str)
            .and_then(|c| c.validate(ctrl.board()).map(|()| c));
        let new_cfg = match parsed {
            Ok(c) => c,
            Err(e) => {
                warn!(%path, "save_config rejected; disk and running config unchanged: {e}");
                return Response::error(
                    error_codes::INVALID_CONFIG,
                    format!("{e} (config unchanged)"),
                );
            }
        };
        let body = match new_cfg.to_toml_string() {
            Ok(b) => b,
            Err(e) => {
                return Response::error(
                    error_codes::INTERNAL,
                    format!("failed to serialize config: {e}"),
                );
            }
        };
        if let Some(dir) = self
            .config_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
        {
            if let Err(e) = std::fs::create_dir_all(dir) {
                return Response::error(
                    error_codes::INTERNAL,
                    format!("failed to create {}: {e}", dir.display()),
                );
            }
        }
        if let Err(e) = crate::state_store::write_bytes_atomic(&self.config_path, body.as_bytes()) {
            return Response::error(
                error_codes::INTERNAL,
                format!("failed to write {path}: {e}"),
            );
        }
        self.apply_config(new_cfg, "saved")
    }

    fn set_charge_limit(&self, percent: u8) -> Response {
        info!(percent, "IPC: set_charge_limit");
        let mut st = self.lock_state();
        let Some(ctrl) = st.controller.as_ref().cloned() else {
            return standby_error();
        };
        match ctrl.set_charge_limit(percent) {
            Ok(v) => {
                let mut note = format!("charge limit set to {percent}%");
                if st.top_up_active {
                    if let Some(r) = st.top_up_revert_pct {
                        note.push_str(&format!("; top-up cancelled (would have reverted to {r}%)"));
                    }
                }
                self.clear_top_up_locked(&mut st);
                st.expected.charge_limit_pct = Some(percent);
                self.preference_applied(&mut st, v, note)
            }
            Err(e) => {
                warn!("set_charge_limit failed: {e}");
                ec_error_response(&e)
            }
        }
    }

    fn start_top_up(&self, target_opt: Option<u8>, explicit: Option<u8>) -> Response {
        info!(target = ?target_opt, revert = ?explicit, "IPC: start_top_up");
        let mut st = self.lock_state();
        let Some(ctrl) = st.controller.as_ref().cloned() else {
            return standby_error();
        };
        let Some(cl) = ctrl.board().charge_limit else {
            return ec_error_response(&EcError::Unsupported("charge limit"));
        };
        let target = match target_opt {
            Some(p) if !cl.contains(p) => {
                return ec_error_response(&EcError::InvalidArgument(format!(
                    "top-up target {p}% outside {}..={}%",
                    cl.min_pct, cl.max_pct
                )));
            }
            Some(p) => p,
            None => cl.max_pct,
        };
        let os = st.sensors.sample();
        st.last_os = os;
        let complete = if target >= cl.max_pct {
            st.engine.config().top_up_complete_pct
        } else {
            target
        };
        if !os.ac_online {
            return Response::error(
                error_codes::PRECONDITION_FAILED,
                "top-up needs AC power (it ends as soon as AC is unplugged)",
            );
        }
        if os.battery_pct >= complete {
            return Response::error(
                error_codes::PRECONDITION_FAILED,
                format!(
                    "battery already at {}% (target = {complete}%)",
                    os.battery_pct
                ),
            );
        }
        let revert = match explicit {
            Some(p) if !cl.contains(p) => {
                return ec_error_response(&EcError::InvalidArgument(format!(
                    "revert limit {p}% outside {}..={}%",
                    cl.min_pct, cl.max_pct
                )));
            }
            Some(p) => p,
            // Restarting a running top-up keeps its original revert target.
            None if st.top_up_active && st.top_up_revert_pct.is_some() => {
                st.top_up_revert_pct.unwrap_or(DEFAULT_TOP_UP_REVERT_PCT)
            }
            None => match self.default_revert_pct(&st, target) {
                Ok(p) => p,
                Err(e) => return ec_error_response(&e),
            },
        };
        let revert = revert.clamp(cl.min_pct, cl.max_pct);
        if target <= revert {
            return ec_error_response(&EcError::InvalidArgument(format!(
                "top-up target {target}% must be greater than revert limit {revert}%"
            )));
        }
        match self.begin_top_up_locked(&mut st, target, revert) {
            Ok(v) => {
                let note = format!(
                    "top-up started: charge limit {target}%; auto-reverts to {revert}% \
                     when the battery reaches {complete}% or AC is unplugged"
                );
                info!("{note}");
                self.preference_applied(&mut st, v, note)
            }
            Err(r) => r,
        }
    }

    /// Revert limit for a top-up to `target` when none is given: the
    /// current EC limit if it is below `target`, else the config fallback.
    fn default_revert_pct(&self, st: &State<B>, target: u8) -> Result<u8, EcError> {
        let ctrl = st.controller.as_ref().ok_or_else(standby_ec_error)?;
        match ctrl.read_charge_limit() {
            Ok(Some(cur)) if cur < target => Ok(cur),
            Ok(_) | Err(EcError::UnknownRegisterValue { .. }) => Ok(Self::fallback_revert_pct(st)),
            Err(e) => Err(e),
        }
    }

    /// Starts (or restarts) a top-up with validated `target` > `revert`.
    ///
    /// Write-ahead: the state is persisted before the limit is raised, so a
    /// crash can never leave a raised limit that no restarted daemon knows
    /// to revert. If the EC write fails, the earlier persisted state
    /// (nothing, or a still-running top-up) is restored. `Err` carries the
    /// IPC error response.
    #[allow(clippy::result_large_err)]
    fn begin_top_up_locked(
        &self,
        st: &mut State<B>,
        target: u8,
        revert: u8,
    ) -> Result<RegisterVerification, Response> {
        let ctrl = st.controller.as_ref().cloned().ok_or_else(standby_error)?;
        let previous = Self::current_top_up(st);
        let started_at_unix = state_store::now_unix_secs();
        let next = PersistedTopUp {
            target_pct: target,
            revert_pct: revert,
            started_at_unix,
        };
        if let Err(e) =
            self.persist_top_up_state(st, Some(next), st.last_scheduled_top_up_date.as_deref())
        {
            warn!("start top-up: {e}; charge limit unchanged");
            return Err(Response::error(
                error_codes::INTERNAL,
                format!("cannot persist top-up state ({e}); charge limit unchanged"),
            ));
        }
        st.state_warning = None;
        match ctrl.set_charge_limit(target) {
            Ok(v) => {
                st.top_up_active = true;
                st.top_up_revert_pct = Some(revert);
                st.top_up_target_pct = Some(target);
                st.top_up_started_at_unix = Some(started_at_unix);
                st.top_up_ac_offline_since = None;
                st.expected.charge_limit_pct = Some(target);
                st.cached_prefs = None;
                Ok(v)
            }
            Err(e) => {
                warn!("start top-up failed: {e}");
                if let Err(re) = self.persist_top_up_state(
                    st,
                    previous,
                    st.last_scheduled_top_up_date.as_deref(),
                ) {
                    warn!("start top-up: rolling back persisted state failed: {re}");
                }
                Err(ec_error_response(&e))
            }
        }
    }

    /// Fires the configured recurring top-up once per scheduled day: when
    /// the schedule window is open (see
    /// [`state_store::scheduled_top_up_due_date`]), AC is online, no top-up
    /// is running, the board has a charge limit and the battery is below
    /// the completion threshold. The fired date is persisted with the
    /// write-ahead state; a failed start forgets it so the next tick
    /// inside the window retries.
    fn maybe_trigger_scheduled_top_up_locked(&self, st: &mut State<B>, os: OsSample) {
        let Some(ctrl) = st.controller.as_ref().cloned() else {
            return;
        };
        let Some(schedule) = st.engine.config().top_up_schedule.clone() else {
            return;
        };
        if !os.ac_online || st.top_up_active {
            return;
        }
        let Some(cl) = ctrl.board().charge_limit else {
            return;
        };
        let now = (st.clock)();
        let Some(date) = state_store::scheduled_top_up_due_date(
            &schedule,
            now,
            st.last_scheduled_top_up_date.as_deref(),
        ) else {
            return;
        };
        let target = schedule.target_pct.clamp(cl.min_pct, cl.max_pct);
        let complete = if target >= cl.max_pct {
            st.engine.config().top_up_complete_pct
        } else {
            target
        };
        if os.battery_pct >= complete {
            debug!(
                battery = os.battery_pct,
                complete, "scheduled top-up due but the battery is already charged"
            );
            return;
        }
        let revert = match schedule.revert_pct {
            Some(p) => p,
            None => match self.default_revert_pct(st, target) {
                Ok(p) => p,
                Err(e) => {
                    warn!("scheduled top-up: cannot read the charge limit (will retry): {e}");
                    return;
                }
            },
        }
        .clamp(cl.min_pct, cl.max_pct);
        if target <= revert {
            debug!(
                target,
                revert, "scheduled top-up skipped: target is not above the revert limit"
            );
            return;
        }
        let prev_date = st.last_scheduled_top_up_date.replace(date.clone());
        match self.begin_top_up_locked(st, target, revert) {
            Ok(v) => {
                let note = format!(
                    "scheduled top-up ({date}) started: charge limit {target}%; auto-reverts \
                     to {revert}% when the battery reaches {complete}% or AC is unplugged"
                );
                info!("{note}");
                st.last_receipt =
                    Some(VerificationReceipt::from_operations(vec![v]).with_note(note));
            }
            Err(_) => {
                st.last_scheduled_top_up_date = prev_date;
                self.persist_no_top_up_locked(st);
                warn!("scheduled top-up ({date}) could not start; will retry inside the window");
            }
        }
    }

    /// Event-driven keyboard backlight auto-dim (opt-in via
    /// `kbd_auto_dim_on_battery` / `kbd_dim_on_lid_close`).
    ///
    /// Only AC-online → battery and lid-open → closed *transitions* dim, so
    /// starting the daemon on battery or with the lid closed never does. The
    /// pre-dim level is restored once both triggers have cleared, but only
    /// if the EC still holds the level the daemon wrote: a manual change in
    /// between (Fn key, IPC, another tool) wins.
    fn update_kbd_auto_dim_locked(&self, st: &mut State<B>, ac_online: bool, lid_open: bool) {
        let Some(ctrl) = st.controller.as_ref().cloned() else {
            return;
        };
        let Some(kb) = ctrl.board().keyboard_backlight else {
            return;
        };
        let cfg = st.engine.config();
        let dim_on_battery = cfg.kbd_auto_dim_on_battery;
        let dim_on_lid = cfg.kbd_dim_on_lid_close;
        let battery_level = cfg.kbd_battery_level.min(kb.max_level);
        let prev_ac = st.last_ac_for_kbd.replace(ac_online);
        let prev_lid = st.last_lid_for_kbd.replace(lid_open);

        let mut on_battery = st.kbd_auto_dim.is_some_and(|s| s.on_battery);
        let mut on_lid_closed = st.kbd_auto_dim.is_some_and(|s| s.on_lid_closed);
        let mut dim = false;
        match (prev_ac, ac_online) {
            (Some(true), false) if dim_on_battery => {
                on_battery = true;
                dim = true;
            }
            (Some(false), true) => on_battery = false,
            _ => {}
        }
        match (prev_lid, lid_open) {
            (Some(true), false) if dim_on_lid => {
                on_lid_closed = true;
                dim = true;
            }
            (Some(false), true) => on_lid_closed = false,
            _ => {}
        }

        if dim {
            let current = match ctrl.read_keyboard_backlight() {
                Ok(Some(l)) => l,
                Ok(None) => return,
                Err(e) => {
                    warn!("keyboard auto-dim: reading the backlight failed: {e}");
                    return;
                }
            };
            let mut s = st.kbd_auto_dim.unwrap_or(KbdAutoDimState {
                saved_level: current,
                written_level: current,
                on_battery: false,
                on_lid_closed: false,
            });
            s.on_battery = on_battery;
            s.on_lid_closed = on_lid_closed;
            let target = if on_lid_closed { 0 } else { battery_level };
            if current > target {
                match ctrl.set_keyboard_backlight(target) {
                    Ok(_) => {
                        info!(
                            from = current,
                            to = target,
                            on_battery,
                            lid_closed = on_lid_closed,
                            "keyboard backlight auto-dimmed"
                        );
                        s.written_level = target;
                        st.expected.keyboard_backlight = Some(target);
                        st.cached_prefs = None;
                    }
                    Err(e) => warn!("keyboard auto-dim: writing level {target} failed: {e}"),
                }
            } else {
                // Already at or below the target: nothing to write, and the
                // current level is what a restore must find untouched.
                s.written_level = current;
            }
            st.kbd_auto_dim = Some(s);
            return;
        }

        let Some(mut s) = st.kbd_auto_dim else {
            return;
        };
        if on_battery || on_lid_closed {
            s.on_battery = on_battery;
            s.on_lid_closed = on_lid_closed;
            st.kbd_auto_dim = Some(s);
            return;
        }
        st.kbd_auto_dim = None;
        match ctrl.read_keyboard_backlight() {
            Ok(Some(cur)) if cur == s.written_level => {
                if cur == s.saved_level {
                    return;
                }
                match ctrl.set_keyboard_backlight(s.saved_level) {
                    Ok(_) => {
                        info!(
                            level = s.saved_level,
                            "keyboard backlight auto-dim restored"
                        );
                        st.expected.keyboard_backlight = Some(s.saved_level);
                        st.cached_prefs = None;
                    }
                    Err(e) => warn!(
                        "keyboard auto-dim: restoring level {} failed: {e}",
                        s.saved_level
                    ),
                }
            }
            Ok(cur) => info!(
                ec = ?cur,
                dimmed_to = s.written_level,
                "keyboard backlight changed while dimmed: keeping the user's level"
            ),
            Err(e) => warn!("keyboard auto-dim: reading the backlight failed, not restoring: {e}"),
        }
    }

    fn cancel_top_up(&self) -> Response {
        info!("IPC: cancel_top_up");
        let mut st = self.lock_state();
        let Some(ctrl) = st.controller.as_ref().cloned() else {
            return standby_error();
        };
        if !st.top_up_active {
            return Response::Applied(
                VerificationReceipt::from_operations(vec![]).with_note("no top-up was active"),
            );
        }
        let revert = st
            .top_up_revert_pct
            .unwrap_or_else(|| Self::fallback_revert_pct(&st));
        match ctrl.set_charge_limit(revert) {
            Ok(v) => {
                self.clear_top_up_locked(&mut st);
                st.expected.charge_limit_pct = Some(revert);
                self.preference_applied(
                    &mut st,
                    v,
                    format!("top-up cancelled: charge limit restored to {revert}%"),
                )
            }
            Err(e) => {
                warn!("cancel_top_up failed (top-up still active): {e}");
                ec_error_response(&e)
            }
        }
    }

    /// Requests that never write the EC (nor change what it should hold).
    fn is_read_only(req: &Request) -> bool {
        matches!(
            req,
            Request::Ping
                | Request::GetStatus
                | Request::VerifyState
                | Request::GetCapabilities
                | Request::ProbeHardware
                | Request::ProbeHardwareEx { .. }
        )
    }

    fn handle(&self, req: Request, peer: PeerIdentity) -> Response {
        let read_only = Self::is_read_only(&req);
        let resp = self.dispatch(req, peer);
        if !read_only {
            // Belt and braces for every mutating path (shift / mode / budget /
            // override / auto, cooler boost, preferences, top-up, config,
            // onboarding, preview): the next status re-reads the EC.
            let mut st = self.lock_state();
            st.cached_telemetry = None;
            st.cached_prefs = None;
        }
        resp
    }

    fn dispatch(&self, req: Request, peer: PeerIdentity) -> Response {
        let applied =
            |r: Result<(VerificationReceipt, PolicyDecision), EcError>,
             check: &dyn Fn(&PolicyDecision) -> Option<String>| match r {
                Ok((receipt, d)) => Response::Applied(match check(&d) {
                    Some(n) => append_note(receipt, &n),
                    None => receipt,
                }),
                Err(e) => {
                    warn!("request failed: {e}");
                    ec_error_response(&e)
                }
            };
        match req {
            Request::Ping => Response::pong(),
            Request::GetStatus => match self.status() {
                Ok(resp) => resp,
                Err(e) => ec_error_response(&e),
            },
            Request::SetAutoMode => {
                info!("IPC: set_auto_mode");
                {
                    let mut st = self.lock_state();
                    if st.preview_curve.take().is_some() {
                        st.force_reapply = true;
                    }
                }
                applied(
                    self.apply_now(Audit::Full, |e, _| e.clear_override()),
                    &|_| None,
                )
            }
            Request::SetShiftMode { mode, duration } => {
                let duration = duration.unwrap_or(DEFAULT_OVERRIDE_DURATION);
                info!(?mode, ?duration, "IPC: set_shift_mode");
                let r = self.apply_now(Audit::Shift, |e, now| {
                    merge_override(e, now, duration, |s| s.mode = Some(mode))
                });
                applied(r, &|d| {
                    (d.shift_mode != mode).then(|| {
                        format!(
                            "requested {mode:?} but safety policy holds {:?} ({})",
                            d.shift_mode, d.reason
                        )
                    })
                })
            }
            Request::SetNoiseBudget { budget, duration } => {
                let duration = duration.unwrap_or(DEFAULT_OVERRIDE_DURATION);
                info!(?budget, ?duration, "IPC: set_noise_budget");
                let r = self.apply_now(Audit::Full, |e, now| {
                    merge_override(e, now, duration, |s| s.budget = Some(budget))
                });
                applied(r, &|d: &PolicyDecision| {
                    (d.effective_budget != budget)
                        .then(|| format!("effective budget is {:?}", d.effective_budget))
                })
            }
            Request::SetCoolerBoost { enabled, duration } => {
                let duration = duration.unwrap_or(DEFAULT_COOLER_BOOST_DURATION);
                info!(enabled, ?duration, "IPC: set_cooler_boost");
                let r = self.apply_now(Audit::CoolerBoost, |e, now| {
                    merge_override(e, now, duration, |s| s.cooler_boost = Some(enabled))
                });
                applied(r, &|d| {
                    (d.cooler_boost != enabled).then(|| {
                        format!(
                            "cooler boost held {} by thermal safety ({})",
                            if d.cooler_boost { "on" } else { "off" },
                            d.reason
                        )
                    })
                })
            }
            Request::VerifyState => {
                let st = self.lock_state();
                let Some(ctrl) = st.controller.as_ref() else {
                    return standby_error();
                };
                match ctrl.verify_expected_state(&st.expected) {
                    Ok(r) => Response::Verified(r),
                    Err(e) => ec_error_response(&e),
                }
            }
            Request::PushContextHint(hint) => {
                let mut st = self.lock_state();
                // Agents re-push the same hint as a keep-alive: only a new,
                // changed or re-armed (after expiry) hint is logged at INFO.
                let wall = Instant::now();
                if should_log_hint_info(st.last_logged_hint.as_ref(), &hint, wall) {
                    info!(source = %hint.source, budget = ?hint.budget_override, ttl = hint.ttl_secs, "IPC: context hint");
                } else {
                    debug!(source = %hint.source, budget = ?hint.budget_override, ttl = hint.ttl_secs, "IPC: context hint refreshed");
                }
                st.last_logged_hint = Some(LastLoggedHint::new(&hint, wall));
                let now = self.now();
                st.engine.push_context_hint(now, hint);
                self.wake(&mut st);
                Response::HintAccepted
            }
            Request::ReloadConfig => self.reload_config(),
            Request::SaveConfig { toml } => self.save_config(&toml),
            Request::SetChargeLimit { percent } => self.set_charge_limit(percent),
            Request::StartTopUp {
                target_pct,
                revert_pct,
            } => self.start_top_up(target_pct, revert_pct),
            Request::CancelTopUp => self.cancel_top_up(),
            Request::SetKeyboardBacklight { level } => {
                info!(level, "IPC: set_keyboard_backlight");
                let mut st = self.lock_state();
                let Some(ctrl) = st.controller.as_ref().cloned() else {
                    return standby_error();
                };
                match ctrl.set_keyboard_backlight(level) {
                    Ok(v) => {
                        st.expected.keyboard_backlight = Some(level);
                        // An explicit level ends any auto-dim (no restore).
                        st.kbd_auto_dim = None;
                        self.preference_applied(
                            &mut st,
                            v,
                            format!("keyboard backlight set to level {level}"),
                        )
                    }
                    Err(e) => {
                        warn!("set_keyboard_backlight failed: {e}");
                        ec_error_response(&e)
                    }
                }
            }
            Request::SetFnSwap { swapped } => {
                info!(swapped, "IPC: set_fn_swap");
                let mut st = self.lock_state();
                let Some(ctrl) = st.controller.as_ref().cloned() else {
                    return standby_error();
                };
                match ctrl.set_fn_swap(swapped) {
                    Ok(v) => {
                        st.expected.fn_swapped = Some(swapped);
                        let note = if swapped {
                            "Win/Fn keys swapped"
                        } else {
                            "Win/Fn keys normal"
                        };
                        self.preference_applied(&mut st, v, note.into())
                    }
                    Err(e) => {
                        warn!("set_fn_swap failed: {e}");
                        ec_error_response(&e)
                    }
                }
            }
            Request::ProbeHardware => self.probe_hardware(false, peer),
            Request::ProbeHardwareEx { include_ec_dump } => {
                self.probe_hardware(include_ec_dump, peer)
            }
            Request::OnboardVerify {
                probe_id,
                include_ec_dump,
            } => self.onboard_verify(&probe_id, include_ec_dump, peer),
            Request::OnboardStartTrial {
                probe_id,
                gpu_fan,
                rpm_formula,
                duration_secs,
            } => self.onboard_start_trial(&probe_id, gpu_fan, rpm_formula, duration_secs, peer),
            Request::OnboardCommit => self.onboard_commit(peer),
            Request::OnboardRevert => self.onboard_revert(peer),
            Request::OnboardTestFeature { feature } => self.onboard_test_feature(feature, peer),
            Request::OnboardSetFeature { feature, enabled } => {
                self.onboard_set_feature(feature, enabled, peer)
            }
            Request::PreviewCurve {
                curve,
                ttl_secs,
                fan,
            } => self.preview_curve(curve, ttl_secs, fan),
            Request::GetCapabilities => {
                let st = self.lock_state();
                let Some(ctrl) = st.controller.as_ref() else {
                    return standby_error();
                };
                let gpu_curve_writable = st.gpu_curve_writable;
                let b = ctrl.board();
                Response::Capabilities(BoardCapabilities {
                    board_id: b.board_id.clone(),
                    model: b.model.clone(),
                    firmware: self.firmware.clone(),
                    fan_count: b.fan_count,
                    min_speed: b.min_speed,
                    max_speed: b.max_speed,
                    has_gpu_fan: b.gpu_fan.is_some(),
                    gpu_curve_writable,
                    charge_limit_range: b.charge_limit.map(|c| (c.min_pct, c.max_pct)),
                    keyboard_backlight_max: b.keyboard_backlight.map(|k| k.max_level),
                    has_fn_swap: b.fn_swap.is_some(),
                    has_webcam: b.webcam.is_some(),
                    has_usb_share: b.usb_share.is_some(),
                    gpu_speed_range: b.gpu_fan.map(|g| (g.min_speed, g.max_speed)),
                })
            }
        }
    }

    fn preview_curve(&self, curve: FanCurveSpec, ttl_secs: u64, fan: FanTarget) -> Response {
        let fan_curve = FanCurve::from(curve);
        let mut st = self.lock_state();
        let Some(ctrl) = st.controller.as_ref().cloned() else {
            return standby_error();
        };
        let board = ctrl.board();
        let valid = match fan {
            FanTarget::Cpu => fan_curve.validate_for_board(board),
            FanTarget::Gpu => match board.gpu_fan.filter(|g| g.has_curve_regs()) {
                Some(g) => fan_curve.validate(g.min_speed, g.max_speed),
                None => {
                    return Response::error(
                        error_codes::UNSUPPORTED,
                        "this board has no separate GPU fan curve",
                    )
                }
            },
        };
        if let Err(e) = valid {
            return Response::error(error_codes::INVALID_ARGUMENT, e.to_string());
        }
        let ttl = ttl_secs.clamp(1, PREVIEW_MAX_TTL_SECS);
        if fan == FanTarget::Gpu && !st.gpu_curve_writable {
            return Response::error(
                error_codes::UNSUPPORTED,
                "GPU fan curve control is read-only (firmware ignored the curve registers)",
            );
        }
        if st.in_standby || st.presence.state() == PresenceState::BagGuard {
            return Response::error(
                error_codes::PRECONDITION_FAILED,
                "cannot preview curve during standby or Bag Guard",
            );
        }
        let os = st.sensors.sample();
        let telem = match ctrl.read_telemetry_ec(
            os.ac_online,
            os.battery_pct,
            os.charge_rate_mw,
            os.cpu_util_pct,
        ) {
            Ok(t) => t,
            Err(e) => return ec_error_response(&e),
        };
        if telem.cpu_temp_c >= PREVIEW_ABORT_TEMP_C {
            return Response::error(
                error_codes::PRECONDITION_FAILED,
                format!(
                    "CPU temperature {} °C >= {} °C safety limit; preview refused",
                    telem.cpu_temp_c, PREVIEW_ABORT_TEMP_C
                ),
            );
        }
        let gpu_limit = st.engine.config().gpu_emergency_temp_c;
        if fan == FanTarget::Gpu && !telem.gpu_temp_c.is_none_or(|t| t < gpu_limit) {
            return Response::error(
                error_codes::PRECONDITION_FAILED,
                format!(
                    "GPU temperature {} °C >= {gpu_limit} °C safety limit; preview refused",
                    telem.gpu_temp_c.unwrap_or(0)
                ),
            );
        }
        let applied = match fan {
            FanTarget::Cpu => ctrl.apply_fan_curve(&fan_curve),
            FanTarget::Gpu => ctrl.apply_gpu_fan_curve(&fan_curve),
        };
        st.cached_telemetry = None;
        match applied {
            Ok(r) => {
                // Previewing the other fan ends its preview: restore it.
                if st.preview_curve.is_some_and(|(prev, _, _)| prev != fan) {
                    st.force_reapply = true;
                }
                st.preview_curve =
                    Some((fan, fan_curve, Instant::now() + Duration::from_secs(ttl)));
                st.expected.fan_mode = Some(FanMode::Advanced);
                match fan {
                    FanTarget::Cpu => st.expected.fan_curve = Some(fan_curve),
                    FanTarget::Gpu => {
                        st.gpu_write_mismatch_strikes = 0;
                        st.gpu_write_pending = false;
                        st.expected.gpu_fan_curve = Some(fan_curve);
                    }
                }
                let receipt = r.with_note(format!("{fan:?} preview curve active for {ttl}s"));
                st.last_receipt = Some(receipt.clone());
                info!(?fan, ttl_secs = ttl, "IPC: preview_curve applied");
                Response::Applied(receipt)
            }
            Err(e) => {
                if fan == FanTarget::Gpu && matches!(e, EcError::VerificationMismatch { .. }) {
                    Self::record_gpu_mismatch(&mut st, &e);
                }
                warn!(?fan, "preview_curve failed: {e}");
                ec_error_response(&e)
            }
        }
    }

    fn ticker(self: Arc<Self>) {
        let mut next = Instant::now() + self.tick_interval;
        loop {
            let mut st = self.lock_state();
            loop {
                if st.shutdown {
                    return;
                }
                if st.wake_pending {
                    break;
                }
                if st.in_standby {
                    // Asleep until an event, unless a top-up's unplug
                    // debounce is pending: then wake when it expires (paced
                    // by `next`, so a failing revert write cannot spin).
                    st = match self.top_up_debounce_deadline(&st).map(|d| d.max(next)) {
                        Some(deadline) => {
                            let now = Instant::now();
                            if now >= deadline {
                                break;
                            }
                            self.wake
                                .wait_timeout(st, deadline - now)
                                .unwrap_or_else(|p| p.into_inner())
                                .0
                        }
                        None => self.wake.wait(st).unwrap_or_else(|p| p.into_inner()),
                    };
                    continue;
                }
                let now = Instant::now();
                if now >= next {
                    break;
                }
                st = self
                    .wake
                    .wait_timeout(st, next - now)
                    .unwrap_or_else(|p| p.into_inner())
                    .0;
            }
            st.wake_pending = false;
            // Standby handover / power updates below may write the EC;
            // an active tick re-populates the cache itself.
            st.cached_telemetry = None;
            if st.controller.is_none() {
                self.retry_pending_auto_restore_locked(&mut st);
                drop(st);
                next = Instant::now() + self.tick_interval;
                continue;
            }
            if Self::should_pause_for_standby(&st) {
                // Standby hands the EC to firmware and resume re-applies
                // everything; a hotkey seen now must not be adopted later.
                st.hotkey_pending = false;
                if !st.in_standby {
                    self.enter_standby_locked(&mut st);
                } else {
                    let os = st.sensors.sample();
                    st.last_os = os;
                    st.presence.set_ac_online(os.ac_online);
                    // AC unplugged while asleep still ends a top-up (after
                    // the debounce): a forgotten 100% limit is exactly what
                    // it must avoid.
                    self.check_top_up_locked(&mut st, os);
                    // A scheduled top-up still fires while the display is
                    // off (e.g. an early-morning charge on a docked laptop).
                    self.maybe_trigger_scheduled_top_up_locked(&mut st, os);
                    let lid_open = st.presence.lid_open();
                    self.update_kbd_auto_dim_locked(&mut st, os.ac_online, lid_open);
                    let shift = if os.ac_online {
                        ShiftMode::Silent
                    } else {
                        ShiftMode::MaxBattery
                    };
                    if st.expected.shift_mode != Some(shift) {
                        if let Some(ctrl) = st.controller.as_ref().cloned() {
                            if let Err(e) = ctrl.set_shift_mode(shift) {
                                warn!("standby power update: failed to set shift mode: {e}");
                            } else {
                                st.expected.shift_mode = Some(shift);
                            }
                        }
                    }
                }
            } else {
                if st.in_standby {
                    st.in_standby = false;
                    st.force_reapply = true;
                    st.cached_prefs = None;
                    info!("exiting standby: resuming active policy loop");
                }
                if let Err(e) = self.tick_locked(&mut st) {
                    warn!("policy tick failed: {e}");
                }
            }
            drop(st);
            next = Instant::now() + self.tick_interval;
        }
    }
}

// ---------------------------------------------------------------------------
// Public runtime
// ---------------------------------------------------------------------------

/// A board profile that passed the startup safety sequence.
struct ActiveStart<B: EcBackend> {
    controller: Arc<EcController<Arc<B>>>,
    config: DaemonConfig,
    receipt: VerificationReceipt,
    expected: ExpectedState,
    gpu_curve_writable: bool,
    gpu_write_mismatch_strikes: u8,
}

/// Startup safety for a matched `board`: config load + validation, firmware
/// check, Cooler Boost off, verified safe fallback curve(s).
fn activate_board<B: EcBackend>(
    backend: &Arc<B>,
    board: BoardProfile,
    opts: &RuntimeOptions,
) -> Result<ActiveStart<B>, DaemonError> {
    let config = load_or_create_config(&opts.config_path, &board)?;
    let controller = Arc::new(EcController::with_config(
        Arc::clone(backend),
        board,
        opts.controller_config,
    ));

    let fw = controller.check_firmware()?;
    info!(firmware = %fw, board = %controller.board().board_id, "EC firmware verified");
    controller.set_cooler_boost(false)?;
    let safe = controller.apply_fan_curve(&config.safe_fallback_curve)?;
    info!(
        writes = safe.operations.len(),
        "startup: cooler boost off, safe fallback curve applied"
    );
    let gpu_curve_writable = controller
        .board()
        .gpu_fan
        .is_some_and(|g| g.has_curve_regs());
    let mut gpu_write_mismatch_strikes = 0u8;
    let mut gpu_expected = None;
    let mut startup_ops = safe.operations;
    if gpu_curve_writable {
        let gpu_safe = config.effective_gpu_safe_fallback_curve();
        match controller.apply_gpu_fan_curve(&gpu_safe) {
            Ok(r) => {
                info!(
                    writes = r.operations.len(),
                    "startup: GPU safe fallback curve applied"
                );
                startup_ops.extend(r.operations);
                gpu_expected = Some(gpu_safe);
            }
            Err(e @ EcError::VerificationMismatch { .. }) => {
                gpu_write_mismatch_strikes = 1;
                warn!("startup: GPU safe fallback curve failed verification (will retry): {e}");
            }
            Err(e) => return Err(e.into()),
        }
    }
    let expected = ExpectedState {
        shift_mode: None,
        fan_mode: Some(FanMode::Advanced),
        cooler_boost: Some(false),
        fan_curve: Some(config.safe_fallback_curve),
        gpu_fan_curve: gpu_expected,
        ..Default::default()
    };
    Ok(ActiveStart {
        controller,
        config,
        receipt: VerificationReceipt::from_operations(startup_ops)
            .with_note("startup: safe fallback curve"),
        expected,
        gpu_curve_writable,
        gpu_write_mismatch_strikes,
    })
}

/// The running daemon: policy ticker + Named Pipe server over one backend.
pub struct DaemonRuntime<B: EcBackend + 'static> {
    shared: Arc<Shared<B>>,
    pipe: Option<PipeServer>,
    ticker: Option<JoinHandle<()>>,
    events: Option<MsiEventWatcher>,
    stopped: bool,
}

impl<B: EcBackend + 'static> std::fmt::Debug for DaemonRuntime<B> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DaemonRuntime")
            .field("firmware", &self.shared.firmware)
            .field("pipe", &self.pipe)
            .field("stopped", &self.stopped)
            .finish()
    }
}

impl<B: EcBackend + 'static> DaemonRuntime<B> {
    /// Loads config, runs the startup safety sequence, starts the ticker
    /// and the pipe server.
    ///
    /// Startup safety (before Auto-Mode gets control):
    /// 1. The EC firmware selects a profile from the [`BoardRegistry`]
    ///    (`opts.boards_dir` files first, then embedded profiles); no match
    ///    is a [`EcError::FirmwareMismatch`].
    /// 2. Cooler Boost off.
    /// 3. `safe_fallback_curve` applied (verified); on boards with separate
    ///    GPU curve registers also `effective_gpu_safe_fallback_curve()`
    ///    (a read-back mismatch there is a strike, not a startup failure).
    /// 4. A top-up persisted in `opts.state_path` is resumed, expired or
    ///    discarded (see `recover_top_up_locked`).
    pub fn start(
        backend: B,
        sensors: Box<dyn OsSensors>,
        opts: RuntimeOptions,
    ) -> Result<Self, DaemonError> {
        if opts.config_path == default_config_path() {
            let data = default_data_dir();
            let boards = default_boards_dir();
            crate::state_store::lock_data_dir_acl(&data);
            crate::state_store::lock_data_dir_acl(&boards);
            crate::state_store::lock_data_dir_acl(&boards.join("drafts"));
        }

        let backend = Arc::new(backend);
        let fw = backend.read_firmware_version()?;
        let lock_state_acl = opts.state_path.as_deref() == Some(default_state_path().as_path());
        let mut smbios_cache = opts.smbios.clone();
        let boards_dir_str = opts
            .boards_dir
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| default_boards_dir().display().to_string());
        // A draft board's file: `OnboardRevert` must delete it even after a
        // reboot (or after the draft failed at startup).
        let mut draft_path: Option<PathBuf> = None;

        let (
            controller,
            standby,
            active_is_draft,
            config,
            safe_receipt,
            expected,
            gpu_curve_writable,
            gpu_write_mismatch_strikes,
        ) = match resolve_board_with_source(opts.boards_dir.as_deref(), &fw) {
            Ok(BoardMatch {
                profile: board,
                is_draft,
                source_path,
            }) => match activate_board(&backend, board.clone(), &opts) {
                Ok(a) => {
                    if is_draft {
                        draft_path = source_path;
                        warn!(
                            board = %board.board_id,
                            path = ?draft_path,
                            "running an onboarding DRAFT board: Draft Probation watchdog armed"
                        );
                    }
                    (
                        Some(a.controller),
                        None,
                        is_draft,
                        a.config,
                        Some(a.receipt),
                        a.expected,
                        a.gpu_curve_writable,
                        a.gpu_write_mismatch_strikes,
                    )
                }
                // A draft must never brick startup: hand the EC back to
                // firmware and serve Standby Mode so `msi-ec onboard
                // --revert` (or a fixed config) can recover.
                Err(e) if is_draft => {
                    let ctrl = EcController::with_config(
                        Arc::clone(&backend),
                        board.clone(),
                        opts.controller_config,
                    );
                    let note = match Shared::<B>::restore_ec_auto(&ctrl) {
                        Ok(()) => "EC Auto restored".to_owned(),
                        Err(re) => format!("WARNING: failed to confirm EC Auto: {re}"),
                    };
                    let where_ = source_path
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_default();
                    let reason = format!(
                        "draft board {} ({where_}) failed at startup: {e}; {note}",
                        board.board_id
                    );
                    error!("{reason}; falling back to Standby Mode");
                    draft_path = source_path;
                    let smbios = smbios_cache
                        .get_or_insert_with(crate::smbios::read_smbios)
                        .clone();
                    (
                        None,
                        Some(StandbyStatus {
                            reason: StandbyReason::UnsupportedBoard,
                            firmware: fw.clone(),
                            smbios_model: smbios.model,
                            smbios_board_id: smbios.board_id,
                            known_prefixes: BoardRegistry::load(opts.boards_dir.as_deref())
                                .known_prefixes(),
                            boards_dir: boards_dir_str.clone(),
                            last_trial_revert_reason: Some(reason),
                            onboarding: None,
                        }),
                        false,
                        DaemonConfig::default(),
                        None,
                        ExpectedState::default(),
                        false,
                        0,
                    )
                }
                Err(e) => return Err(e),
            },
            Err(EcError::FirmwareMismatch {
                expected, actual, ..
            }) => {
                let smbios = smbios_cache
                    .get_or_insert_with(crate::smbios::read_smbios)
                    .clone();
                warn!(
                    firmware = %actual,
                    model = %smbios.model,
                    board = %smbios.board_id,
                    "unrecognized EC firmware; starting in read-only Standby Mode (zero EC writes)"
                );
                (
                    None,
                    Some(StandbyStatus {
                        reason: StandbyReason::UnsupportedBoard,
                        firmware: actual,
                        smbios_model: smbios.model,
                        smbios_board_id: smbios.board_id,
                        known_prefixes: expected,
                        boards_dir: boards_dir_str.clone(),
                        last_trial_revert_reason: None,
                        onboarding: None,
                    }),
                    false,
                    DaemonConfig::default(),
                    None,
                    ExpectedState::default(),
                    false,
                    0,
                )
            }
            Err(e) => return Err(e.into()),
        };

        let default_budget: NoiseBudget = config.default_noise_budget;
        let is_active = controller.is_some();
        // A draft loaded at startup: quick read-only optional-feature scan.
        let cached_optional_candidates = (active_is_draft && is_active)
            .then(|| candidates_to_wire(detect_optional_candidates(backend.as_ref())));
        // The onboarding journal survives restarts so the last trial / draft
        // revert reason stays visible in Standby Mode.
        let onboarding_journal = match opts
            .state_path
            .as_deref()
            .map(state_store::onboarding_path_for)
        {
            Some(p) => match state_store::load_onboarding(&p) {
                Ok(j) => j.unwrap_or_default(),
                Err(e) => {
                    warn!("ignoring unreadable onboarding journal: {e}");
                    PersistedOnboardingState::default()
                }
            },
            None => PersistedOnboardingState::default(),
        };
        // A draft that failed at startup: journal the reason (persisted below).
        let startup_revert_reason = standby
            .as_ref()
            .and_then(|s| s.last_trial_revert_reason.clone());
        let mut standby = standby;
        if let Some(sb) = standby.as_mut() {
            if sb.last_trial_revert_reason.is_none() {
                sb.last_trial_revert_reason = onboarding_journal.last_revert_reason.clone();
            }
        }
        let shared = Arc::new(Shared {
            backend,
            firmware: fw,
            controller_config: opts.controller_config,
            boards_dir: opts.boards_dir.clone(),
            config_path: opts.config_path.clone(),
            state_path: opts.state_path.clone(),
            lock_state_acl,
            top_up_unplug_debounce: opts.top_up_unplug_debounce,
            smbios: Mutex::new(smbios_cache),
            onboarding_busy: AtomicBool::new(false),
            rpm_pulse_duration: if opts.controller_config.min_write_spacing.is_zero() {
                Duration::ZERO
            } else {
                RPM_PULSE_DURATION
            },
            status_cache_ttl: opts.status_cache_ttl,
            prefs_cache_ttl: opts.prefs_cache_ttl,
            state: Mutex::new(State {
                controller,
                standby,
                active_is_draft,
                committed_draft_path: draft_path,
                verified_optional_features: HashMap::new(),
                cached_optional_candidates,
                cached_probe: None,
                trial: None,
                probation: ProbationStrikes::default(),
                pending_auto_restore: None,
                next_probe_seq: 0,
                onboarding_events: Vec::new(),
                onboarding_journal,
                engine: AutoModeEngine::new(config),
                presence: PresenceTracker::new(),
                sensors,
                last_os: OsSample::default(),
                last_decision: None,
                last_receipt: safe_receipt,
                expected,
                in_standby: false,
                force_reapply: false,
                top_up_active: false,
                top_up_revert_pct: None,
                top_up_target_pct: None,
                top_up_started_at_unix: None,
                top_up_ac_offline_since: None,
                state_warning: None,
                hotkey_pending: false,
                preview_curve: None,
                gpu_curve_writable,
                gpu_write_mismatch_strikes,
                gpu_write_pending: gpu_write_mismatch_strikes > 0 && gpu_curve_writable,
                os_power: if cfg!(test) {
                    Box::new(NoopOsPowerActuator::default())
                } else {
                    Box::new(WindowsOsPowerActuator::new())
                },
                last_scheduled_top_up_date: None,
                clock: Box::new(state_store::local_wall_clock),
                kbd_auto_dim: None,
                last_ac_for_kbd: None,
                last_lid_for_kbd: None,
                cached_telemetry: None,
                cpu_throttle_streak: 0,
                last_throttle_sample: None,
                last_logged_hint: None,
                fallback_throttle_since: None,
                fallback_boost_until: None,
                tz_ec_offset_c: 0.0,
                tz_ec_offset_seeded: false,
                tz_last_change: None,
                cached_prefs: None,
                wake_pending: false,
                shutdown: false,
            }),
            wake: Condvar::new(),
            epoch: Instant::now(),
            tick_interval: opts.tick_interval,
        });

        if let Some(reason) = startup_revert_reason {
            let mut st = shared.lock_state();
            shared.record_onboarding_locked(
                &mut st,
                &format!("draft reverted at startup: {reason}"),
                Some(reason.as_str()),
            );
        }

        if is_active {
            let mut st = shared.lock_state();
            shared.recover_top_up_locked(&mut st);
            match shared.tick_locked(&mut st) {
                Ok((_, d)) => {
                    info!(budget = ?default_budget, shift = ?d.shift_mode, "Auto-Mode engaged")
                }
                Err(e) => warn!("initial policy tick failed (will retry): {e}"),
            }
        }

        let t = Arc::clone(&shared);
        let ticker = thread::Builder::new()
            .name("policy-tick".into())
            .spawn(move || t.ticker())?;

        let mut rt = Self {
            shared,
            pipe: None,
            ticker: Some(ticker),
            events: None,
            stopped: false,
        };
        if opts.watch_msi_events {
            // Best-effort: never fails startup (see `wmi_events`).
            let s = Arc::clone(&rt.shared);
            rt.events = MsiEventWatcher::start(Arc::new(move || s.notify_hardware_hotkey_event()));
        }

        let h = Arc::clone(&rt.shared);
        let handler: RequestHandler = Arc::new(move |req, peer| h.handle(req, peer));
        match PipeServer::start(&opts.pipe_name, handler) {
            Ok(p) => rt.pipe = Some(p),
            Err(e) => {
                error!(pipe = %opts.pipe_name, "failed to start pipe server: {e}");
                rt.shutdown();
                return Err(e.into());
            }
        }
        Ok(rt)
    }

    /// Handles one request in-process as an elevated admin (same path as the pipe).
    pub fn handle_request(&self, req: Request) -> Response {
        self.shared.handle(
            req,
            PeerIdentity {
                is_elevated_admin: true,
            },
        )
    }

    /// Handles one request in-process with an explicit [`PeerIdentity`].
    pub fn handle_request_as(&self, req: Request, peer: PeerIdentity) -> Response {
        self.shared.handle(req, peer)
    }

    /// Forwards an OS presence / power notification and wakes the ticker.
    pub fn notify(&self, ev: PresenceEvent) {
        debug!(?ev, "presence event");
        let mut st = self.shared.lock_state();
        match ev {
            PresenceEvent::LidOpen(v) => st.presence.set_lid_open(v),
            PresenceEvent::DisplayOn(v) => st.presence.set_display_on(v),
            PresenceEvent::UserPresent(v) => st.presence.set_user_present(v),
            PresenceEvent::SessionLocked(v) => st.presence.set_session_locked(v),
            PresenceEvent::PowerStatusChanged => {}
            PresenceEvent::ResumeAutomatic => {
                st.presence.on_resume_automatic();
                // Firmware may have reset preferences across sleep.
                st.cached_prefs = None;
                // A wake (e.g. a scheduled wake timer) inside the schedule
                // window starts the top-up before the system sleeps again.
                let os = st.sensors.sample();
                st.last_os = os;
                self.shared
                    .maybe_trigger_scheduled_top_up_locked(&mut st, os);
            }
        }
        // Sets `wake_pending` so the ticker runs at once.
        self.shared.wake(&mut st);
    }

    /// A hardware hotkey (`MSI_Event`) fired: the next tick adopts the
    /// changed Cooler Boost / keyboard backlight / Win/Fn state instead of
    /// reverting it, and the ticker is woken so that happens immediately.
    pub fn notify_hardware_hotkey_event(&self) {
        self.shared.notify_hardware_hotkey_event();
    }

    /// Current presence classification.
    pub fn presence(&self) -> PresenceState {
        self.shared.lock_state().presence.state()
    }

    pub fn controller(&self) -> Arc<EcController<Arc<B>>> {
        self.shared
            .lock_state()
            .controller
            .clone()
            .expect("controller is not active (Standby Mode)")
    }

    pub fn pipe_name(&self) -> Option<&str> {
        self.pipe.as_ref().map(PipeServer::name)
    }

    /// Stops the pipe server and ticker, then hands the EC back to firmware
    /// control: Cooler Boost off, fan mode Auto. Idempotent.
    pub fn shutdown(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        info!("daemon shutting down");
        if let Some(mut w) = self.events.take() {
            w.stop();
        }
        if let Some(mut p) = self.pipe.take() {
            p.shutdown();
        }
        {
            let mut st = self.shared.lock_state();
            st.shutdown = true;
            self.shared.wake.notify_all();
        }
        if let Some(t) = self.ticker.take() {
            if t.join().is_err() {
                warn!("policy ticker panicked");
            }
        }
        let mut st = self.shared.lock_state();
        if let Err(e) = st.os_power.restore() {
            warn!("shutdown: failed to restore OS power plan settings: {e}");
        }
        let ctrl = st.controller.take();
        drop(st);
        if let Some(c) = ctrl {
            if let Err(e) = c.set_cooler_boost(false) {
                error!("shutdown: failed to disable cooler boost: {e}");
            }
            match c.set_fan_mode(FanMode::Auto) {
                Ok(_) => info!("shutdown: EC returned to firmware fan control (auto)"),
                Err(e) => error!("shutdown: failed to restore fan mode auto: {e}"),
            }
        }
    }
}

impl<B: EcBackend + 'static> Drop for DaemonRuntime<B> {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Reverts any persisted top-up for the detected board, removes `state.json`,
/// disables Cooler Boost, and restores firmware `FanMode::Auto`. Used by
/// `msi-ec-daemon reset-ec` before uninstallation.
pub fn reset_ec_with_backend<B: EcBackend>(
    backend: B,
    boards_dir: Option<&Path>,
    state_path: Option<&Path>,
    controller_cfg: ControllerConfig,
) -> Result<(), EcError> {
    let fw = backend.read_firmware_version()?;
    let board = match resolve_board(boards_dir, &fw) {
        Ok(b) => b,
        Err(e @ EcError::FirmwareMismatch { .. }) => {
            let has_draft = boards_dir.is_some_and(|dir| {
                std::fs::read_dir(dir.join("drafts"))
                    .ok()
                    .into_iter()
                    .flatten()
                    .flatten()
                    .any(|entry| {
                        let p = entry.path();
                        p.is_file()
                            && p.extension()
                                .is_some_and(|x| x.eq_ignore_ascii_case("toml"))
                    })
            });
            let has_top_up = state_path
                .and_then(|sp| state_store::load(sp).ok().flatten())
                .is_some_and(|ps| ps.top_up.is_some());
            if !has_draft && !has_top_up {
                info!(
                    firmware = %fw,
                    "reset-ec: no matching board profile (Standby Mode); nothing to reset"
                );
                return Ok(());
            }
            return Err(e);
        }
        Err(e) => return Err(e),
    };
    let controller = EcController::with_config(backend, board.clone(), controller_cfg);
    if let Some(sp) = state_path {
        match state_store::load(sp) {
            Ok(Some(ps)) if ps.board_id == board.board_id => {
                if let (Some(tu), Some(cl)) = (ps.top_up, board.charge_limit) {
                    let revert = tu.revert_pct.clamp(cl.min_pct, cl.max_pct);
                    controller.set_charge_limit(revert)?;
                    info!(revert, "reset-ec: restored persisted top-up charge limit");
                }
            }
            Ok(Some(ps)) => {
                warn!(
                    persisted = %ps.board_id,
                    board = %board.board_id,
                    "reset-ec: persisted state belongs to another board; leaving charge limit untouched"
                );
            }
            Ok(None) => {}
            Err(e) => {
                warn!("reset-ec: persisted state unreadable ({e}); leaving charge limit untouched");
            }
        }
        state_store::remove(sp);
    }
    controller.set_cooler_boost(false)?;
    controller.set_fan_mode(FanMode::Auto)?;
    match controller.read_fan_mode()? {
        FanMode::Auto => Ok(()),
        other => Err(EcError::InvalidArgument(format!(
            "fan mode reads back {other:?} after writing Auto"
        ))),
    }
}

/// Deletes an onboarding draft file (already gone counts as success).
fn remove_draft_file(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => {
            info!(path = %path.display(), "removed onboarding draft");
            Ok(())
        }
    }
}

/// Takes a misbehaving draft out of the registry by renaming
/// `x.toml` -> `x.toml.reverted` (kept for the bug report); deletes it if
/// the rename fails. Returns a description of what happened.
fn quarantine_draft_file(path: &Path) -> io::Result<String> {
    let mut q = path.as_os_str().to_owned();
    q.push(".reverted");
    let q = PathBuf::from(q);
    let _ = std::fs::remove_file(&q);
    match std::fs::rename(path, &q) {
        Ok(()) => {
            warn!(from = %path.display(), to = %q.display(), "quarantined onboarding draft");
            Ok(q.display().to_string())
        }
        Err(e) => {
            warn!(path = %path.display(), "cannot quarantine draft ({e}); deleting it");
            remove_draft_file(path)
                .map(|()| format!("{} (deleted; rename failed: {e})", path.display()))
        }
    }
}

/// Removes every `boards_dir/drafts/*.toml`, returning the removed paths.
pub fn remove_onboarding_drafts(boards_dir: &Path) -> Vec<PathBuf> {
    let mut removed = Vec::new();
    let Ok(entries) = std::fs::read_dir(boards_dir.join("drafts")) else {
        return removed;
    };
    for p in entries.flatten().map(|e| e.path()) {
        let is_toml = p
            .extension()
            .is_some_and(|x| x.eq_ignore_ascii_case("toml"));
        if p.is_file() && is_toml {
            match remove_draft_file(&p) {
                Ok(()) => removed.push(p),
                Err(e) => warn!(path = %p.display(), "cannot remove onboarding draft: {e}"),
            }
        }
    }
    removed
}

/// Offline `msi-ec-daemon onboard --revert` (service stopped).
///
/// Order matters: the EC is reset *first*, while the draft profile is still
/// on disk, so [`reset_ec_with_backend`] can match this firmware and restore
/// (and confirm) EC Auto. The drafts are removed afterwards either way; if
/// the reset failed, the error is returned so the user knows EC Auto was not
/// confirmed.
pub fn offline_onboard_revert_with_backend<B: EcBackend>(
    backend: B,
    boards_dir: &Path,
    state_path: Option<&Path>,
    controller_cfg: ControllerConfig,
) -> Result<Vec<PathBuf>, String> {
    let reset = reset_ec_with_backend(backend, Some(boards_dir), state_path, controller_cfg);
    let removed = remove_onboarding_drafts(boards_dir);
    match reset {
        Ok(()) => Ok(removed),
        Err(e) => Err(format!(
            "EC Auto was NOT confirmed: {e} (removed {} stale draft file(s) anyway)",
            removed.len()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::FixedSensors;
    use msi_ec_protocol::{ContextHint, ShiftMode};

    fn temp_config(tag: &str) -> PathBuf {
        std::env::temp_dir()
            .join(format!("msi-oxide-ec-rt-{tag}-{}", std::process::id()))
            .join("config.toml")
    }

    fn start(tag: &str, mock: MockEcBackend) -> DaemonRuntime<Arc<MockEcBackend>> {
        let opts = RuntimeOptions::hermetic(
            format!(r"\\.\pipe\msi-oxide-ec-unit-{tag}-{}", std::process::id()),
            temp_config(tag),
            Duration::from_secs(3600),
        );
        let _ = std::fs::remove_file(&opts.config_path);
        DaemonRuntime::start(Arc::new(mock), Box::new(FixedSensors::default()), opts).unwrap()
    }

    #[test]
    fn creates_default_config_and_rejects_invalid() {
        let board = BoardProfile::ms_14c4();
        let p = temp_config("cfg");
        let _ = std::fs::remove_file(&p);
        let c = load_or_create_config(&p, &board).unwrap();
        assert_eq!(c, DaemonConfig::default());
        assert!(p.exists());
        // Re-load the written file.
        assert_eq!(load_or_create_config(&p, &board).unwrap(), c);
        std::fs::write(&p, "slew_up_per_min = 0.0\n").unwrap();
        assert!(matches!(
            load_or_create_config(&p, &board),
            Err(DaemonError::Config { .. })
        ));
        std::fs::write(&p, "nonsense_key = 1\n").unwrap();
        assert!(load_or_create_config(&p, &board).is_err());
    }

    #[test]
    fn enters_standby_on_unknown_firmware_with_zero_writes() {
        let mock = Arc::new(seeded_mock_backend());
        mock.set_firmware("16V5EMS1.107");
        let opts = RuntimeOptions::hermetic(
            format!(r"\\.\pipe\msi-oxide-ec-unit-fw-{}", std::process::id()),
            temp_config("fw"),
            Duration::from_secs(3600),
        );
        let rt = DaemonRuntime::start(Arc::clone(&mock), Box::new(FixedSensors::default()), opts)
            .unwrap();
        assert!(mock.write_log().is_empty(), "standby must not write EC");
        assert!(matches!(
            rt.handle_request(Request::GetStatus),
            Response::Standby(StandbyStatus {
                reason: StandbyReason::UnsupportedBoard,
                firmware,
                ..
            }) if firmware == "16V5EMS1.107"
        ));
        match rt.handle_request(Request::GetStatus) {
            Response::Standby(sb) => {
                let ob = sb
                    .onboarding
                    .expect("standby carries an onboarding summary");
                assert_eq!(ob.phase, OnboardingPhase::Standby);
                assert_eq!(ob.probe_id, None);
                assert_eq!(ob.firmware, "16V5EMS1.107");
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(matches!(
            rt.handle_request(Request::SetAutoMode),
            Response::Error(e) if e.code == error_codes::STANDBY_MODE
        ));
    }

    #[test]
    fn startup_and_shutdown_sequences() {
        let mock = Arc::new(seeded_mock_backend());
        let b = BoardProfile::ms_14c4();
        mock.poke(b.cooler_boost_reg, b.cooler_boost_mask | 0x02);
        let opts = RuntimeOptions::hermetic(
            format!(r"\\.\pipe\msi-oxide-ec-unit-seq-{}", std::process::id()),
            temp_config("seq"),
            Duration::from_secs(3600),
        );
        let mut rt =
            DaemonRuntime::start(Arc::clone(&mock), Box::new(FixedSensors::default()), opts)
                .unwrap();
        // Cooler boost off first (RMW preserved bit 1), then the safe curve.
        let log = mock.write_log();
        assert_eq!(log[0], (b.cooler_boost_reg, 0x02));
        assert_eq!(log[1], (b.fan_mode_reg, b.fan_modes.advanced));
        assert_eq!(log[2].0, b.up_threshold_regs[0]);
        assert_eq!(
            log[2].1,
            DaemonConfig::default().safe_fallback_curve.up_thresholds[0]
        );
        assert_eq!(rt.controller().read_fan_mode().unwrap(), FanMode::Advanced);

        rt.shutdown();
        assert_eq!(mock.peek(b.fan_mode_reg), b.fan_modes.auto);
        assert_eq!(mock.peek(b.cooler_boost_reg) & b.cooler_boost_mask, 0);
        rt.shutdown(); // idempotent
    }

    #[test]
    fn requests_in_process() {
        let mock = seeded_mock_backend();
        let rt = start("req", mock);
        let b = BoardProfile::ms_14c4();

        let Response::Applied(r) = rt.handle_request(Request::SetShiftMode {
            mode: ShiftMode::Silent,
            duration: None,
        }) else {
            panic!()
        };
        assert!(r.verified, "{r:?}");
        assert!(r
            .operations
            .iter()
            .any(|o| o.reg == b.shift_mode_reg && o.expected == b.shift_modes.silent));
        assert_eq!(
            rt.controller().read_shift_mode().unwrap(),
            ShiftMode::Silent
        );

        let Response::Status(s) = rt.handle_request(Request::GetStatus) else {
            panic!()
        };
        assert!(!s.auto_mode_enabled);
        assert_eq!(s.telemetry.shift_mode, ShiftMode::Silent);

        // Budget override keeps the shift override (merged spec).
        let Response::Applied(r) = rt.handle_request(Request::SetNoiseBudget {
            budget: NoiseBudget::Quiet,
            duration: Some(OverrideDuration::ForSecs(60)),
        }) else {
            panic!()
        };
        assert!(r.verified);
        let Response::Status(s) = rt.handle_request(Request::GetStatus) else {
            panic!()
        };
        assert_eq!(s.noise_budget, NoiseBudget::Quiet);
        assert_eq!(s.telemetry.shift_mode, ShiftMode::Silent);
        assert!(s.active_override_remaining_secs.is_some());

        let Response::Applied(r) = rt.handle_request(Request::SetCoolerBoost {
            enabled: true,
            duration: None,
        }) else {
            panic!()
        };
        assert!(r.verified);
        assert!(rt.controller().read_cooler_boost().unwrap());

        let Response::Verified(v) = rt.handle_request(Request::VerifyState) else {
            panic!()
        };
        assert!(v.verified, "{v:?}");

        // Tamper with the EC: verify_state reports it without writing.
        let writes = rt.controller().backend().write_log().len();
        rt.controller()
            .backend()
            .poke(b.shift_mode_reg, b.shift_modes.high_performance);
        let Response::Verified(v) = rt.handle_request(Request::VerifyState) else {
            panic!()
        };
        assert!(!v.verified);
        assert_eq!(rt.controller().backend().write_log().len(), writes);

        // Auto mode clears the override and corrects the drift.
        let Response::Applied(r) = rt.handle_request(Request::SetAutoMode) else {
            panic!()
        };
        assert!(r.verified, "{r:?}");
        assert!(!rt.controller().read_cooler_boost().unwrap());
        let Response::Status(s) = rt.handle_request(Request::GetStatus) else {
            panic!()
        };
        assert!(s.auto_mode_enabled);
        assert_eq!(s.telemetry.shift_mode, ShiftMode::Balanced);

        assert_eq!(
            rt.handle_request(Request::PushContextHint(ContextHint {
                source: "t".into(),
                budget_override: Some(NoiseBudget::Quiet),
                ttl_secs: 10
            })),
            Response::HintAccepted
        );
    }

    #[test]
    fn backend_failures_map_to_protocol_errors() {
        let rt = start("err", seeded_mock_backend());
        rt.controller().backend().fail_next_writes(1);
        let Response::Error(e) = rt.handle_request(Request::SetShiftMode {
            mode: ShiftMode::Silent,
            duration: None,
        }) else {
            panic!()
        };
        assert_eq!(e.code, error_codes::BACKEND);
        // A sticky bit defeats read-back verification.
        let b = BoardProfile::ms_14c4();
        rt.controller()
            .backend()
            .set_sticky_bits(b.shift_mode_reg, 0xFF, b.shift_modes.balanced);
        let Response::Error(e) = rt.handle_request(Request::SetShiftMode {
            mode: ShiftMode::HighPerformance,
            duration: None,
        }) else {
            panic!()
        };
        assert_eq!(e.code, error_codes::VERIFICATION_FAILED);
    }

    #[test]
    fn resume_event_forces_full_reapply() {
        let rt = start("resume", seeded_mock_backend());
        let b = BoardProfile::ms_14c4();
        // Firmware reset the EC during S0ix.
        rt.controller()
            .backend()
            .poke(b.fan_mode_reg, b.fan_modes.auto);
        rt.controller().backend().clear_write_log();
        rt.notify(PresenceEvent::DisplayOn(false));
        rt.notify(PresenceEvent::DisplayOn(true));
        // Run the pending tick synchronously via an IPC command.
        let Response::Applied(_) = rt.handle_request(Request::SetAutoMode) else {
            panic!()
        };
        let log = rt.controller().backend().write_log();
        assert!(log
            .iter()
            .any(|&(r, v)| r == b.fan_mode_reg && v == b.fan_modes.advanced));
        assert!(log.iter().any(|&(r, _)| r == b.shift_mode_reg));
        assert!(log.iter().any(|&(r, _)| r == b.cooler_boost_reg));
    }

    /// Sensors the test can change between ticks.
    #[derive(Clone, Default)]
    struct SharedSensors(Arc<Mutex<OsSample>>);

    impl SharedSensors {
        fn set(&self, f: impl FnOnce(&mut OsSample)) {
            f(&mut self.0.lock().unwrap());
        }
    }

    impl OsSensors for SharedSensors {
        fn sample(&mut self) -> OsSample {
            *self.0.lock().unwrap()
        }
    }

    fn start_with_sensors(
        tag: &str,
        sensors: SharedSensors,
        config: Option<&str>,
    ) -> (DaemonRuntime<Arc<MockEcBackend>>, PathBuf) {
        let path = temp_config(tag);
        let _ = std::fs::remove_file(&path);
        if let Some(text) = config {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
        }
        let opts = RuntimeOptions::hermetic(
            format!(r"\\.\pipe\msi-oxide-ec-unit-{tag}-{}", std::process::id()),
            path.clone(),
            Duration::from_secs(3600),
        );
        let rt =
            DaemonRuntime::start(Arc::new(seeded_mock_backend()), Box::new(sensors), opts).unwrap();
        (rt, path)
    }

    fn tick<B: EcBackend>(rt: &DaemonRuntime<B>) {
        let mut st = rt.shared.lock_state();
        rt.shared.tick_locked(&mut st).unwrap();
    }

    fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) {
        let deadline = Instant::now() + timeout;
        while !pred() {
            assert!(Instant::now() < deadline, "timed out waiting for condition");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn poke_and_notify_hotkey(rt: &DaemonRuntime<Arc<MockEcBackend>>, poke: impl FnOnce()) {
        let mut st = rt.shared.lock_state();
        poke();
        st.hotkey_pending = true;
        rt.shared.wake.notify_all();
    }

    fn status_of(rt: &DaemonRuntime<Arc<MockEcBackend>>) -> StatusSnapshot {
        match rt.handle_request(Request::GetStatus) {
            Response::Status(s) => s,
            other => panic!("{other:?}"),
        }
    }

    fn applied(r: Response) -> VerificationReceipt {
        match r {
            Response::Applied(r) => r,
            other => panic!("expected applied, got {other:?}"),
        }
    }

    fn error_code(r: Response) -> String {
        match r {
            Response::Error(e) => e.code,
            other => panic!("expected error, got {other:?}"),
        }
    }

    /// Ticks until a write-free tick has cached the EC telemetry.
    fn tick_until_cached<B: EcBackend>(rt: &DaemonRuntime<B>) {
        for _ in 0..10 {
            tick(rt);
            if rt.shared.lock_state().cached_telemetry.is_some() {
                return;
            }
        }
        panic!("no write-free tick populated the status cache");
    }

    #[test]
    fn status_cache_serves_within_ttl_refreshes_after_and_invalidates_on_write() {
        let ttl = Duration::from_secs(5);
        let path = temp_config("statcache");
        let _ = std::fs::remove_file(&path);
        let mut opts = RuntimeOptions::hermetic(
            format!(
                r"\\.\pipe\msi-oxide-ec-unit-statcache-{}",
                std::process::id()
            ),
            path,
            Duration::from_secs(3600),
        );
        opts.status_cache_ttl = ttl;
        let rt = DaemonRuntime::start(
            Arc::new(seeded_mock_backend()),
            Box::new(FixedSensors::default()),
            opts,
        )
        .unwrap();
        let m = Arc::clone(rt.controller().backend());
        assert_eq!(status_of(&rt).telemetry.charge_limit_pct, Some(60));

        // Within the TTL the cached EC snapshot is served: a change made
        // behind the daemon's back is not seen yet.
        tick_until_cached(&rt);
        m.poke(0xD7, 0xD0); // 80%
        assert_eq!(status_of(&rt).telemetry.charge_limit_pct, Some(60));

        // Once the entry is older than the TTL, status re-reads the EC.
        {
            let mut st = rt.shared.lock_state();
            let (_, at) = st.cached_telemetry.as_mut().unwrap();
            *at = Instant::now()
                .checked_sub(ttl + Duration::from_secs(1))
                .unwrap();
        }
        assert_eq!(status_of(&rt).telemetry.charge_limit_pct, Some(80));

        // A daemon write invalidates the cache immediately.
        tick_until_cached(&rt);
        applied(rt.handle_request(Request::SetChargeLimit { percent: 70 }));
        assert!(rt.shared.lock_state().cached_telemetry.is_none());
        assert_eq!(status_of(&rt).telemetry.charge_limit_pct, Some(70));

        tick_until_cached(&rt);
        applied(rt.handle_request(Request::SetShiftMode {
            mode: ShiftMode::Silent,
            duration: None,
        }));
        assert_eq!(status_of(&rt).telemetry.shift_mode, ShiftMode::Silent);

        // Hermetic options never cache.
        assert_eq!(
            RuntimeOptions::hermetic("p", PathBuf::new(), Duration::from_secs(1)).status_cache_ttl,
            Duration::ZERO
        );
        assert_eq!(
            RuntimeOptions::default().status_cache_ttl,
            DEFAULT_STATUS_CACHE_TTL
        );
    }

    #[test]
    fn cpu_throttled_needs_two_consecutive_ticks() {
        let sensors = SharedSensors::default();
        let (rt, _) = start_with_sensors("throttle", sensors.clone(), None);
        let set_clock = |mhz: u32, perf: f32, busy: f32| {
            sensors.set(|o| {
                o.cpu_freq_mhz = Some(mhz);
                o.cpu_perf_pct = Some(perf);
                o.cpu_util_pct = busy;
            })
        };
        // Simulates a scheduled tick at least CPU_THROTTLE_MIN_SAMPLE_GAP
        // after the previous one.
        let spaced_tick = |rt: &DaemonRuntime<Arc<MockEcBackend>>| {
            rt.shared.lock_state().last_throttle_sample = None;
            tick(rt);
        };

        set_clock(2_800, 100.0, 100.0);
        spaced_tick(&rt);
        let s = status_of(&rt);
        assert!(!s.telemetry.cpu_throttled);
        assert_eq!(s.telemetry.cpu_freq_mhz, Some(2_800));
        assert_eq!(s.telemetry.cpu_perf_pct, Some(100.0));

        // Idle at 450 MHz is not throttling, however long it lasts.
        set_clock(450, 15.0, 5.0);
        for _ in 0..3 {
            spaced_tick(&rt);
        }
        assert!(!status_of(&rt).telemetry.cpu_throttled);

        // One throttled tick is filtered out; the second one is reported.
        set_clock(200, 7.0, 100.0);
        spaced_tick(&rt);
        assert!(!status_of(&rt).telemetry.cpu_throttled);
        // Back-to-back ticks (e.g. `apply_now`) don't count as consecutive.
        tick(&rt);
        tick(&rt);
        assert!(!status_of(&rt).telemetry.cpu_throttled);
        spaced_tick(&rt);
        let s = status_of(&rt);
        assert!(s.telemetry.cpu_throttled);
        assert_eq!(s.telemetry.cpu_freq_mhz, Some(200));

        // A single normal tick clears it, even an immediate one.
        set_clock(1_470, 49.0, 100.0);
        tick(&rt);
        assert!(!status_of(&rt).telemetry.cpu_throttled);

        // Alternating readings never report.
        for i in 0..6 {
            if i % 2 == 0 {
                set_clock(200, 7.0, 100.0);
            } else {
                set_clock(1_470, 49.0, 100.0);
            }
            spaced_tick(&rt);
            assert!(!status_of(&rt).telemetry.cpu_throttled, "tick {i}");
        }

        assert_eq!(next_throttle_streak(u8::MAX, true), u8::MAX);
        assert_eq!(next_throttle_streak(5, false), 0);
    }

    #[test]
    fn cpu_throttled_drives_recovery_cooling_on_the_reporting_tick() {
        let sensors = SharedSensors::default();
        let (rt, _) = start_with_sensors("throttle-recovery", sensors.clone(), None);
        sensors.set(|o| {
            o.cpu_freq_mhz = Some(200);
            o.cpu_perf_pct = Some(7.0);
            o.cpu_util_pct = 100.0;
        });
        let spaced_tick = || {
            let mut st = rt.shared.lock_state();
            st.last_throttle_sample = None;
            rt.shared.tick_locked(&mut st).unwrap().1
        };

        // First throttled sample: filtered, no recovery yet.
        let d = spaced_tick();
        assert!(!d.reason.contains("hw throttle"), "{}", d.reason);
        // Second one: reported and fed to the engine on that same tick.
        let d = spaced_tick();
        assert_eq!(d.blend_t, 1.0);
        assert!(
            d.reason.contains("hw throttle: recovery cooling"),
            "{}",
            d.reason
        );
        assert!(status_of(&rt).telemetry.cpu_throttled);
    }

    #[test]
    fn telemetry_failure_while_throttled_forces_and_holds_cooler_boost() {
        let sensors = SharedSensors::default();
        let (rt, _) = start_with_sensors("throttle-fallback", sensors.clone(), None);
        let m = Arc::clone(rt.controller().backend());
        let b = BoardProfile::ms_14c4();
        let boost_on = || m.peek(b.cooler_boost_reg) & b.cooler_boost_mask != 0;
        let throttle = |on: bool| {
            sensors.set(|o| {
                o.cpu_freq_mhz = Some(if on { 200 } else { 2_800 });
                o.cpu_perf_pct = Some(if on { 7.0 } else { 100.0 });
                o.cpu_util_pct = 100.0;
            })
        };
        let spaced_tick = || {
            let mut st = rt.shared.lock_state();
            st.last_throttle_sample = None;
            rt.shared.tick_locked(&mut st).map(|_| ())
        };
        let ago = |secs: u64| {
            Instant::now()
                .checked_sub(Duration::from_secs(secs))
                .unwrap()
        };
        // Throttled long past the stage-2 sustain (even Quiet's doubled one),
        // as far as the daemon's own episode timer is concerned.
        let throttle_past_sustain = || {
            throttle(true);
            spaced_tick().unwrap();
            spaced_tick().unwrap();
            let mut st = rt.shared.lock_state();
            assert!(st.cpu_throttled());
            assert!(st.fallback_throttle_since.is_some());
            st.fallback_throttle_since = Some(ago(120));
        };

        throttle_past_sustain();
        assert!(!boost_on(), "engine sustain not reached on the wall clock");

        // The EC read times out: Cooler Boost is written directly.
        m.fail_next_reads(1);
        assert!(spaced_tick().is_err());
        assert!(boost_on(), "fallback forced Cooler Boost on");
        {
            let st = rt.shared.lock_state();
            assert_eq!(st.expected.cooler_boost, Some(true));
            assert!(st.fallback_boost_until.is_some());
            assert!(st.force_reapply, "failed read reconciles on recovery");
        }

        // Healthy again and no longer throttled: the latch holds it on even
        // though the engine itself does not want Cooler Boost.
        throttle(false);
        spaced_tick().unwrap();
        assert!(boost_on(), "held through the cooldown");
        assert_eq!(rt.shared.lock_state().expected.cooler_boost, Some(true));

        // Cooldown over: dropped on the next tick.
        rt.shared.lock_state().fallback_boost_until = Some(ago(1));
        spaced_tick().unwrap();
        assert!(!boost_on());
        {
            let st = rt.shared.lock_state();
            assert_eq!(st.expected.cooler_boost, Some(false));
            assert!(st.fallback_boost_until.is_none() && st.fallback_throttle_since.is_none());
        }

        // An explicit "Cooler Boost off" override wins over the fallback.
        applied(rt.handle_request(Request::SetCoolerBoost {
            enabled: false,
            duration: Some(OverrideDuration::Indefinite),
        }));
        throttle_past_sustain();
        m.fail_next_reads(1);
        assert!(spaced_tick().is_err());
        assert!(!boost_on());
        assert!(rt.shared.lock_state().fallback_boost_until.is_none());
        // ...and a latch left over from before does not hold it either.
        rt.shared.lock_state().fallback_boost_until =
            Some(Instant::now() + Duration::from_secs(60));
        spaced_tick().unwrap();
        assert!(!boost_on());
    }

    /// OS power actuator recording every applied hint.
    #[derive(Clone, Default)]
    struct RecordingOsPower(Arc<Mutex<Vec<OsPowerHint>>>);

    impl OsPowerActuator for RecordingOsPower {
        fn apply(&mut self, hint: &OsPowerHint, _ac_online: bool) -> Result<(), String> {
            self.0.lock().unwrap().push(hint.clone());
            Ok(())
        }
        fn restore(&mut self) -> Result<(), String> {
            Ok(())
        }
        fn read_current(&self, _ac_online: bool) -> (Option<u8>, Option<u8>) {
            (None, None)
        }
    }

    #[test]
    fn telemetry_failure_shapes_os_power_from_fresh_thermal_zone() {
        let sensors = SharedSensors::default();
        let (rt, _) = start_with_sensors(
            "tz-fallback",
            sensors.clone(),
            Some("os_power_hints_enabled = true\n"),
        );
        let rec = RecordingOsPower::default();
        rt.shared.lock_state().os_power = Box::new(rec.clone());
        let m = Arc::clone(rt.controller().backend());
        let b = BoardProfile::ms_14c4();
        let hints = || rec.0.lock().unwrap().clone();
        let failing_tick = || {
            m.fail_next_reads(1);
            let mut st = rt.shared.lock_state();
            assert!(rt.shared.tick_locked(&mut st).is_err());
        };

        // Healthy tick: EC 60 °C vs thermal zone 50 °C seeds a +10 °C offset.
        m.poke(b.cpu_temp_reg, 60);
        sensors.set(|o| o.thermal_zone_temp_c = Some(50));
        tick(&rt);
        {
            let st = rt.shared.lock_state();
            assert!(st.tz_ec_offset_seeded);
            assert!(
                (st.tz_ec_offset_c - 10.0).abs() < 1e-6,
                "{}",
                st.tz_ec_offset_c
            );
        }

        // EC read fails; the zone reads 82 °C → estimated CPU 92 °C: one
        // merged, fully shaped hint (no partial hint on top).
        sensors.set(|o| o.thermal_zone_temp_c = Some(82));
        let before = hints().len();
        failing_tick();
        let after = hints();
        assert_eq!(after.len(), before + 1, "{after:?}");
        assert_eq!(
            after.last(),
            Some(&OsPowerHint {
                epp_percent: Some(100),
                boost_enabled: Some(false),
                boost_mode: Some(0),
                max_cpu_pct: Some(70),
            })
        );
        // A zone frozen at the same value for > 30 s is stale: no hint.
        rt.shared.lock_state().tz_last_change = Some((
            82,
            Instant::now().checked_sub(Duration::from_secs(31)).unwrap(),
        ));
        let before = hints().len();
        failing_tick();
        assert_eq!(hints().len(), before, "stale thermal zone ignored");

        // Shaping disabled: no thermal-zone fallback either.
        sensors.set(|o| o.thermal_zone_temp_c = Some(83));
        rt.shared.lock_state().engine.update_config(DaemonConfig {
            os_power_hints_enabled: true,
            thermal_shaping_enabled: false,
            ..Default::default()
        });
        let before = hints().len();
        failing_tick();
        assert_eq!(hints().len(), before);
    }

    #[test]
    fn tz_tracker_flags_frozen_readings_as_stale() {
        let t0 = Instant::now();
        let mut last = None;
        assert_eq!(update_tz_tracker(&mut last, Some(50), t0), Some(50));
        assert_eq!(
            update_tz_tracker(&mut last, Some(50), t0 + Duration::from_secs(30)),
            Some(50)
        );
        assert_eq!(
            update_tz_tracker(&mut last, Some(50), t0 + Duration::from_secs(31)),
            None,
            "unchanged for > 30 s"
        );
        // Any change makes it fresh again.
        let t1 = t0 + Duration::from_secs(32);
        assert_eq!(update_tz_tracker(&mut last, Some(51), t1), Some(51));
        assert_eq!(last, Some((51, t1)));
        // Missing readings reset the tracker.
        assert_eq!(update_tz_tracker(&mut last, None, t1), None);
        assert_eq!(last, None);
    }

    #[test]
    fn cooler_boost_on_is_written_before_the_curve_and_off_after() {
        let (rt, _) = start_with_sensors("boost-order", SharedSensors::default(), None);
        let m = Arc::clone(rt.controller().backend());
        let b = BoardProfile::ms_14c4();
        let curve_reg = b.up_threshold_regs[0];
        // Firmware reset the fan mode and one curve register: both the
        // curve and Cooler Boost need writing on the same tick.
        let scramble = || {
            m.poke(b.fan_mode_reg, b.fan_modes.auto);
            m.poke(curve_reg, m.peek(curve_reg).wrapping_add(1));
            m.clear_write_log();
            rt.shared.lock_state().force_reapply = true;
        };
        let positions = || {
            let log = m.write_log();
            let pos = |reg: u8| {
                log.iter()
                    .position(|&(r, _)| r == reg)
                    .unwrap_or_else(|| panic!("0x{reg:02X} not written: {log:x?}"))
            };
            (
                pos(b.cooler_boost_reg),
                [pos(b.shift_mode_reg), pos(b.fan_mode_reg), pos(curve_reg)],
            )
        };

        scramble();
        applied(rt.handle_request(Request::SetCoolerBoost {
            enabled: true,
            duration: None,
        }));
        let (boost, others) = positions();
        assert!(
            others.iter().all(|&p| boost < p),
            "ON first: {boost} vs {others:?}"
        );

        scramble();
        applied(rt.handle_request(Request::SetCoolerBoost {
            enabled: false,
            duration: None,
        }));
        let (boost, others) = positions();
        assert!(
            others.iter().all(|&p| boost > p),
            "OFF last: {boost} vs {others:?}"
        );
        assert_eq!(m.peek(b.cooler_boost_reg) & b.cooler_boost_mask, 0);
    }

    #[test]
    fn prefs_cache_skips_preference_reads_within_ttl() {
        let path = temp_config("prefscache");
        let _ = std::fs::remove_file(&path);
        let mut opts = RuntimeOptions::hermetic(
            format!(
                r"\\.\pipe\msi-oxide-ec-unit-prefscache-{}",
                std::process::id()
            ),
            path,
            Duration::from_secs(3600),
        );
        opts.prefs_cache_ttl = Duration::from_secs(30);
        let rt = DaemonRuntime::start(
            Arc::new(seeded_mock_backend()),
            Box::new(FixedSensors::default()),
            opts,
        )
        .unwrap();
        let m = Arc::clone(rt.controller().backend());
        let b = BoardProfile::ms_14c4();
        let cl = b.charge_limit.unwrap();
        let kb = b.keyboard_backlight.unwrap();
        // The startup tick read and cached the preferences.
        assert!(rt.shared.lock_state().cached_prefs.is_some());

        // Within the TTL, ticks and status overlay the cached values: a
        // change behind the daemon's back is not read yet.
        m.poke(cl.reg, cl.encode(80));
        tick(&rt);
        let t = status_of(&rt).telemetry;
        assert_eq!(t.charge_limit_pct, Some(60));
        assert_eq!(t.keyboard_backlight, Some(0));
        assert_eq!(t.fn_swapped, Some(false));

        // Past the TTL the next live read refreshes them.
        {
            let mut st = rt.shared.lock_state();
            let p = st.cached_prefs.as_mut().unwrap();
            p.3 = Instant::now().checked_sub(Duration::from_secs(31)).unwrap();
        }
        tick(&rt);
        assert_eq!(status_of(&rt).telemetry.charge_limit_pct, Some(80));

        // A preference write invalidates the cache at once.
        m.poke(kb.reg, kb.encode(2));
        assert_eq!(status_of(&rt).telemetry.keyboard_backlight, Some(0));
        applied(rt.handle_request(Request::SetChargeLimit { percent: 70 }));
        assert!(rt.shared.lock_state().cached_prefs.is_none());
        let t = status_of(&rt).telemetry;
        assert_eq!(t.charge_limit_pct, Some(70));
        assert_eq!(t.keyboard_backlight, Some(2));

        // Hermetic options never cache; the default is 30 s.
        assert_eq!(
            RuntimeOptions::hermetic("p", PathBuf::new(), Duration::from_secs(1)).prefs_cache_ttl,
            Duration::ZERO
        );
        assert_eq!(
            RuntimeOptions::default().prefs_cache_ttl,
            DEFAULT_PREFS_CACHE_TTL
        );
    }

    #[test]
    fn context_hint_info_log_is_deduplicated() {
        let hint = |source: &str, budget: Option<NoiseBudget>, ttl: u64| ContextHint {
            source: source.into(),
            budget_override: budget,
            ttl_secs: ttl,
        };
        let quiet = hint("agent", Some(NoiseBudget::Quiet), 60);
        let t0 = Instant::now();

        // First: INFO.
        assert!(should_log_hint_info(None, &quiet, t0));
        let prev = LastLoggedHint::new(&quiet, t0);
        // Same hint again within its TTL: DEBUG.
        let t1 = t0 + Duration::from_secs(30);
        assert!(!should_log_hint_info(Some(&prev), &quiet, t1));
        // The refresh re-arms the expiry.
        let prev = LastLoggedHint::new(&quiet, t1);
        assert!(!should_log_hint_info(
            Some(&prev),
            &quiet,
            t1 + Duration::from_secs(59)
        ));
        // Changed budget or source: INFO.
        let uncapped = hint("agent", Some(NoiseBudget::Uncapped), 60);
        assert!(should_log_hint_info(Some(&prev), &uncapped, t1));
        let other = hint("other", Some(NoiseBudget::Quiet), 60);
        assert!(should_log_hint_info(Some(&prev), &other, t1));
        // Repeat after the previous one expired: INFO.
        assert!(should_log_hint_info(
            Some(&prev),
            &quiet,
            t1 + Duration::from_secs(60)
        ));
        // A TTL overflowing `Instant` never counts as expired.
        let forever = hint("agent", None, u64::MAX);
        let prev = LastLoggedHint::new(&forever, t0);
        assert_eq!(prev.expires_at, None);
        assert!(!should_log_hint_info(
            Some(&prev),
            &forever,
            t0 + Duration::from_secs(3600)
        ));

        // The IPC handler records what it logged.
        let (rt, _) = start_with_sensors("hint-dedup", SharedSensors::default(), None);
        assert!(matches!(
            rt.handle_request(Request::PushContextHint(quiet)),
            Response::HintAccepted
        ));
        let last = rt.shared.lock_state().last_logged_hint.clone().unwrap();
        assert_eq!(last.source, "agent");
        assert_eq!(last.budget_override, Some(NoiseBudget::Quiet));
        assert!(last.expires_at.is_some());
    }

    #[test]
    fn hardware_preferences_verified_tracked_and_persistent() {
        let sensors = SharedSensors::default();
        let (mut rt, _) = start_with_sensors("prefs", sensors, None);
        let m = Arc::clone(rt.controller().backend());

        // Seeded live values appear in telemetry.
        let s = status_of(&rt);
        assert_eq!(s.telemetry.charge_limit_pct, Some(60));
        assert_eq!(s.telemetry.keyboard_backlight, Some(0));
        assert_eq!(s.telemetry.fn_swapped, Some(false));
        assert!(!s.top_up_active);

        let r = applied(rt.handle_request(Request::SetChargeLimit { percent: 80 }));
        assert!(r.verified);
        assert_eq!(
            r.operations,
            vec![RegisterVerification {
                reg: 0xD7,
                before: 0xBC,
                expected: 0xD0,
                actual: 0xD0,
                retries: 0
            }]
        );
        let r = applied(rt.handle_request(Request::SetKeyboardBacklight { level: 2 }));
        assert_eq!((r.operations[0].reg, r.operations[0].actual), (0xD3, 0x82));
        m.poke(0xE8, 0x03);
        let r = applied(rt.handle_request(Request::SetFnSwap { swapped: true }));
        assert_eq!(
            (r.operations[0].reg, r.operations[0].expected),
            (0xE8, 0x13)
        );
        let s = status_of(&rt);
        assert_eq!(
            (
                s.telemetry.charge_limit_pct,
                s.telemetry.keyboard_backlight,
                s.telemetry.fn_swapped
            ),
            (Some(80), Some(2), Some(true))
        );
        assert_eq!(
            s.last_receipt.unwrap().note.as_deref(),
            Some("Win/Fn keys swapped")
        );

        // Out-of-range values never reach the EC.
        let writes = m.write_log().len();
        assert_eq!(
            error_code(rt.handle_request(Request::SetChargeLimit { percent: 40 })),
            error_codes::INVALID_ARGUMENT
        );
        assert_eq!(
            error_code(rt.handle_request(Request::SetKeyboardBacklight { level: 4 })),
            error_codes::INVALID_ARGUMENT
        );
        assert_eq!(m.write_log().len(), writes);

        // verify_state audits the tracked preferences.
        let Response::Verified(v) = rt.handle_request(Request::VerifyState) else {
            panic!()
        };
        assert!(v.verified, "{v:?}");
        assert!([0xD7, 0xD3, 0xE8]
            .iter()
            .all(|r| v.operations.iter().any(|o| o.reg == *r)));
        m.poke(0xD3, 0x80);
        let Response::Verified(v) = rt.handle_request(Request::VerifyState) else {
            panic!()
        };
        assert!(!v.verified);
        assert_eq!(
            v.operations
                .iter()
                .filter(|o| !o.is_ok())
                .map(|o| o.reg)
                .collect::<Vec<_>>(),
            vec![0xD3]
        );
        m.poke(0xD3, 0x82);

        // Policy ticks, standby handover and shutdown never touch them.
        m.clear_write_log();
        tick(&rt);
        rt.notify(PresenceEvent::DisplayOn(false));
        {
            let mut st = rt.shared.lock_state();
            rt.shared.enter_standby_locked(&mut st);
            assert!(st.in_standby);
            assert_eq!(
                st.expected.charge_limit_pct,
                Some(80),
                "standby keeps tracking"
            );
        }
        rt.shutdown();
        let touched: Vec<u8> = m.write_log().iter().map(|(r, _)| *r).collect();
        assert!(
            !touched.iter().any(|r| [0xD7, 0xD3, 0xE8].contains(r)),
            "{touched:x?}"
        );
        assert_eq!(
            (m.peek(0xD7), m.peek(0xD3), m.peek(0xE8)),
            (0xD0, 0x82, 0x13)
        );
    }

    #[test]
    fn top_up_reverts_when_battery_is_full() {
        let sensors = SharedSensors::default();
        sensors.set(|o| {
            o.ac_online = true;
            o.battery_pct = 70;
        });
        let (rt, _) = start_with_sensors("topup-full", sensors.clone(), None);
        let m = Arc::clone(rt.controller().backend());

        let r = applied(rt.handle_request(Request::StartTopUp {
            target_pct: None,
            revert_pct: None,
        }));
        assert!(r.verified);
        assert_eq!(r.operations[0].expected, 0x80 + 100);
        let note = r.note.unwrap();
        assert!(
            note.contains("auto-reverts to 60%") && note.contains("99%"),
            "{note}"
        );
        let s = status_of(&rt);
        assert!(s.top_up_active);
        assert_eq!(s.top_up_revert_pct, Some(60));
        assert_eq!(s.telemetry.charge_limit_pct, Some(100));

        // Restarting keeps the original revert target (EC now reads 100%).
        applied(rt.handle_request(Request::StartTopUp {
            target_pct: None,
            revert_pct: None,
        }));
        assert_eq!(status_of(&rt).top_up_revert_pct, Some(60));

        sensors.set(|o| o.battery_pct = 98);
        tick(&rt);
        assert_eq!(m.peek(0xD7), 0x80 + 100, "still charging");
        sensors.set(|o| o.battery_pct = 99);
        tick(&rt);
        assert_eq!(m.peek(0xD7), 0x80 + 60);
        let s = status_of(&rt);
        assert!(!s.top_up_active);
        assert_eq!(s.top_up_revert_pct, None);
        assert_eq!(s.telemetry.charge_limit_pct, Some(60));
        assert!(s
            .last_receipt
            .unwrap()
            .note
            .unwrap()
            .contains("battery reached 99%"));
        let Response::Verified(v) = rt.handle_request(Request::VerifyState) else {
            panic!()
        };
        assert!(v.verified);
        assert!(v
            .operations
            .iter()
            .any(|o| o.reg == 0xD7 && o.expected == 0x80 + 60));
    }

    #[test]
    fn top_up_reverts_on_ac_unplug_and_can_be_cancelled() {
        let sensors = SharedSensors::default();
        sensors.set(|o| o.battery_pct = 50);
        let (rt, _) = start_with_sensors(
            "topup-unplug",
            sensors.clone(),
            Some("default_charge_limit_pct = 70\n"),
        );
        let m = Arc::clone(rt.controller().backend());

        // Explicit revert target.
        applied(rt.handle_request(Request::StartTopUp {
            target_pct: None,
            revert_pct: Some(80),
        }));
        assert_eq!(status_of(&rt).top_up_revert_pct, Some(80));
        sensors.set(|o| o.ac_online = false);
        // PowerStatusChanged wakes the ticker; run its tick synchronously here.
        tick(&rt);
        assert_eq!(m.peek(0xD7), 0x80 + 80);
        assert!(!status_of(&rt).top_up_active);

        // Starting on battery is refused without writing.
        let writes = m.write_log().len();
        assert_eq!(
            error_code(rt.handle_request(Request::StartTopUp {
                target_pct: None,
                revert_pct: None,
            })),
            error_codes::PRECONDITION_FAILED
        );
        assert_eq!(m.write_log().len(), writes);
        sensors.set(|o| o.ac_online = true);
        assert_eq!(
            error_code(rt.handle_request(Request::StartTopUp {
                target_pct: None,
                revert_pct: Some(30),
            })),
            error_codes::INVALID_ARGUMENT
        );

        // Current EC limit (80) is the revert target when none is given.
        applied(rt.handle_request(Request::StartTopUp {
            target_pct: None,
            revert_pct: None,
        }));
        assert_eq!(status_of(&rt).top_up_revert_pct, Some(80));
        let r = applied(rt.handle_request(Request::CancelTopUp));
        assert!(r.note.unwrap().contains("restored to 80%"));
        assert_eq!(m.peek(0xD7), 0x80 + 80);
        // Nothing to cancel: no writes.
        let r = applied(rt.handle_request(Request::CancelTopUp));
        assert!(r.operations.is_empty() && r.note.unwrap().contains("no top-up"));

        // EC already at 100%: falls back to default_charge_limit_pct.
        m.poke(0xD7, 0x80 + 100);
        applied(rt.handle_request(Request::StartTopUp {
            target_pct: None,
            revert_pct: None,
        }));
        assert_eq!(status_of(&rt).top_up_revert_pct, Some(70));
        // An explicit set_charge_limit cancels the top-up.
        let r = applied(rt.handle_request(Request::SetChargeLimit { percent: 90 }));
        assert!(r.note.unwrap().contains("top-up cancelled"));
        assert!(!status_of(&rt).top_up_active);
        sensors.set(|o| o.ac_online = false);
        tick(&rt);
        assert_eq!(m.peek(0xD7), 0x80 + 90, "cancelled top-up never reverts");
    }

    #[test]
    fn top_up_reverts_on_unplug_during_standby() {
        let sensors = SharedSensors::default();
        sensors.set(|o| o.battery_pct = 50);
        let (rt, _) = start_with_sensors("topup-standby", sensors.clone(), None);
        applied(rt.handle_request(Request::StartTopUp {
            target_pct: None,
            revert_pct: Some(75),
        }));
        rt.notify(PresenceEvent::DisplayOn(false));
        {
            let mut st = rt.shared.lock_state();
            rt.shared.enter_standby_locked(&mut st);
            assert!(
                st.top_up_active,
                "handover itself leaves the top-up running"
            );
            sensors.set(|o| o.ac_online = false);
            let os = st.sensors.sample();
            rt.shared.check_top_up_locked(&mut st, os);
            assert!(!st.top_up_active);
        }
        assert_eq!(rt.controller().backend().peek(0xD7), 0x80 + 75);
    }

    #[test]
    fn custom_target_top_up_and_early_settle() {
        let sensors = SharedSensors::default();
        sensors.set(|o| {
            o.battery_pct = 50;
            o.charge_rate_mw = 15_000;
        });
        let (rt, _) = start_with_sensors("topup-custom", sensors.clone(), None);
        let m = Arc::clone(rt.controller().backend());

        // Validation: target <= revert and already-at-target are rejected.
        assert_eq!(
            error_code(rt.handle_request(Request::StartTopUp {
                target_pct: Some(60),
                revert_pct: Some(60),
            })),
            error_codes::INVALID_ARGUMENT
        );
        sensors.set(|o| o.battery_pct = 75);
        assert_eq!(
            error_code(rt.handle_request(Request::StartTopUp {
                target_pct: Some(75),
                revert_pct: None,
            })),
            error_codes::PRECONDITION_FAILED
        );

        // Charge to 75%, auto-revert to 60%.
        sensors.set(|o| o.battery_pct = 50);
        let r = applied(rt.handle_request(Request::StartTopUp {
            target_pct: Some(75),
            revert_pct: None,
        }));
        assert_eq!(m.peek(0xD7), 0x80 + 75);
        assert!(r.note.unwrap().contains("charge limit 75%"));
        let s = status_of(&rt);
        assert_eq!(s.top_up_target_pct, Some(75));
        assert_eq!(s.top_up_revert_pct, Some(60));

        sensors.set(|o| o.battery_pct = 75);
        tick(&rt);
        assert_eq!(m.peek(0xD7), 0x80 + 60);
        assert!(!status_of(&rt).top_up_active);
        assert_eq!(status_of(&rt).top_up_target_pct, None);

        // Early settle: EC stops 1% shy (74%) with 0 mW charge rate.
        sensors.set(|o| {
            o.battery_pct = 50;
            o.charge_rate_mw = 12_000;
        });
        applied(rt.handle_request(Request::StartTopUp {
            target_pct: Some(75),
            revert_pct: None,
        }));
        sensors.set(|o| {
            o.battery_pct = 74;
            o.charge_rate_mw = 0;
        });
        tick(&rt);
        assert_eq!(m.peek(0xD7), 0x80 + 60);
        assert!(!status_of(&rt).top_up_active);
    }

    fn temp_state(tag: &str) -> PathBuf {
        let p = temp_config(tag).with_file_name("state").join("state.json");
        let _ = std::fs::remove_file(&p);
        p
    }

    /// Like `start_with_sensors`, but on a caller-owned EC and with top-ups
    /// persisted to `state_path` (so a test can "restart" the daemon).
    fn start_persistent(
        tag: &str,
        sensors: &SharedSensors,
        mock: &Arc<MockEcBackend>,
        state_path: &Path,
        debounce: Duration,
    ) -> DaemonRuntime<Arc<MockEcBackend>> {
        let config = temp_config(tag);
        let _ = std::fs::remove_file(&config);
        let mut opts = RuntimeOptions::hermetic(
            format!(r"\\.\pipe\msi-oxide-ec-unit-{tag}-{}", std::process::id()),
            config,
            Duration::from_secs(3600),
        );
        opts.state_path = Some(state_path.to_owned());
        opts.top_up_unplug_debounce = debounce;
        DaemonRuntime::start(Arc::clone(mock), Box::new(sensors.clone()), opts).unwrap()
    }

    fn persisted(board: &str, target_pct: u8, revert_pct: u8, started_at: u64) -> PersistedState {
        PersistedState {
            schema_version: STATE_SCHEMA_VERSION,
            board_id: board.into(),
            top_up: Some(PersistedTopUp {
                target_pct,
                revert_pct,
                started_at_unix: started_at,
            }),
            last_scheduled_top_up_date: None,
        }
    }

    #[test]
    fn top_up_is_written_ahead_and_resumed_after_restart() {
        let sensors = SharedSensors::default();
        sensors.set(|o| o.battery_pct = 50);
        let mock = Arc::new(seeded_mock_backend());
        let path = temp_state("persist");

        let rt = start_persistent("persist", &sensors, &mock, &path, Duration::ZERO);
        applied(rt.handle_request(Request::StartTopUp {
            target_pct: Some(90),
            revert_pct: Some(70),
        }));
        let saved = state_store::load(&path).unwrap().unwrap();
        assert_eq!(saved.board_id, "MS-14C4");
        let t = saved.top_up.unwrap();
        assert_eq!((t.target_pct, t.revert_pct), (90, 70));
        drop(rt); // daemon restart

        let rt = start_persistent("persist", &sensors, &mock, &path, Duration::ZERO);
        let s = status_of(&rt);
        assert!(s.top_up_active);
        assert_eq!(
            (s.top_up_target_pct, s.top_up_revert_pct),
            (Some(90), Some(70))
        );
        assert_eq!(s.state_warning, None);

        // Completion reverts the limit and deletes the state.
        sensors.set(|o| o.battery_pct = 90);
        tick(&rt);
        assert_eq!(mock.peek(0xD7), 0x80 + 70);
        assert!(!status_of(&rt).top_up_active);
        assert!(!path.exists());
    }

    #[test]
    fn failed_ec_write_rolls_back_persisted_state() {
        let sensors = SharedSensors::default();
        sensors.set(|o| o.battery_pct = 50);
        let mock = Arc::new(seeded_mock_backend());
        let path = temp_state("rollback");
        let rt = start_persistent("rollback", &sensors, &mock, &path, Duration::ZERO);
        let top_up = |target| {
            rt.handle_request(Request::StartTopUp {
                target_pct: Some(target),
                revert_pct: Some(70),
            })
        };

        // No earlier top-up: the write-ahead file is removed again.
        mock.fail_next_writes(100);
        error_code(top_up(90));
        mock.fail_next_writes(0);
        assert!(!path.exists());
        assert_eq!(mock.peek(0xD7), 0x80 + 60);

        // Re-trigger of a running top-up: the earlier state is restored.
        applied(top_up(90));
        let before = state_store::load(&path).unwrap();
        mock.fail_next_writes(100);
        error_code(top_up(95));
        mock.fail_next_writes(0);
        assert_eq!(state_store::load(&path).unwrap(), before);
        assert_eq!(status_of(&rt).top_up_target_pct, Some(90));
    }

    #[test]
    fn startup_recovery_never_trusts_foreign_stale_or_corrupt_state() {
        let sensors = SharedSensors::default();
        sensors.set(|o| o.battery_pct = 50);
        let mock = Arc::new(seeded_mock_backend());
        let path = temp_state("recover");
        let now = state_store::now_unix_secs();
        let save = |s: PersistedState| state_store::save(&path, &s, false).unwrap();
        let boot = || {
            let rt = start_persistent("recover", &sensors, &mock, &path, Duration::ZERO);
            status_of(&rt)
        };

        // Another board: discarded, EC untouched.
        mock.poke(0xD7, 0x80 + 100);
        save(persisted("MS-OTHER", 100, 60, now));
        assert!(!boot().top_up_active);
        assert!(!path.exists());
        assert_eq!(mock.peek(0xD7), 0x80 + 100);

        // EC no longer holds the target (e.g. crash between write-ahead and
        // EC write, or another tool changed it): discarded, EC untouched.
        save(persisted("MS-14C4", 90, 60, now));
        assert!(!boot().top_up_active);
        assert!(!path.exists());
        assert_eq!(mock.peek(0xD7), 0x80 + 100);

        // Older than 24 h, or from the future: expired, revert restored.
        for started in [now - state_store::TOP_UP_MAX_AGE_SECS - 10, now + 3600] {
            mock.poke(0xD7, 0x80 + 100);
            save(persisted("MS-14C4", 100, 60, started));
            assert!(!boot().top_up_active);
            assert!(!path.exists());
            assert_eq!(mock.peek(0xD7), 0x80 + 60);
        }

        // Corrupt: warning surfaced, file kept, EC untouched.
        mock.poke(0xD7, 0x80 + 100);
        std::fs::write(&path, "{ not json").unwrap();
        let s = boot();
        assert!(!s.top_up_active);
        assert!(s
            .state_warning
            .unwrap()
            .contains("Persisted top-up state ignored"));
        assert!(path.exists());
        assert_eq!(mock.peek(0xD7), 0x80 + 100);

        // A new top-up replaces the bad file and clears the warning.
        let rt = start_persistent("recover", &sensors, &mock, &path, Duration::ZERO);
        mock.poke(0xD7, 0x80 + 60);
        applied(rt.handle_request(Request::StartTopUp {
            target_pct: None,
            revert_pct: Some(60),
        }));
        assert_eq!(status_of(&rt).state_warning, None);
        assert!(state_store::load(&path).unwrap().is_some());
    }

    #[test]
    fn unplug_debounce_ignores_brief_ac_loss() {
        let sensors = SharedSensors::default();
        sensors.set(|o| o.battery_pct = 50);
        let mock = Arc::new(seeded_mock_backend());
        let path = temp_state("debounce");
        let rt = start_persistent(
            "debounce",
            &sensors,
            &mock,
            &path,
            Duration::from_millis(400),
        );
        applied(rt.handle_request(Request::StartTopUp {
            target_pct: None,
            revert_pct: Some(70),
        }));
        let set_ac = |on: bool| {
            sensors.set(|o| o.ac_online = on);
            tick(&rt);
        };

        set_ac(false);
        thread::sleep(Duration::from_millis(250));
        set_ac(true); // replug resets the debounce
        set_ac(false);
        thread::sleep(Duration::from_millis(250));
        set_ac(false);
        assert!(
            status_of(&rt).top_up_active,
            "AC was only off for ~250 ms at a time"
        );

        thread::sleep(Duration::from_millis(250));
        set_ac(false);
        assert!(!status_of(&rt).top_up_active);
        assert_eq!(mock.peek(0xD7), 0x80 + 70);
        assert!(!path.exists());
    }

    #[test]
    fn reload_config_applies_atomically_or_rolls_back() {
        let sensors = SharedSensors::default();
        let (rt, path) = start_with_sensors("reload", sensors, None);
        // Override survives a reload.
        applied(rt.handle_request(Request::SetShiftMode {
            mode: ShiftMode::Silent,
            duration: None,
        }));

        std::fs::write(
            &path,
            "default_noise_budget = \"quiet\"\ntop_up_complete_pct = 90\n",
        )
        .unwrap();
        let Response::ConfigReloaded { note } = rt.handle_request(Request::ReloadConfig) else {
            panic!()
        };
        let note = note.unwrap();
        assert!(
            note.contains("reloaded") && !note.contains("no changes"),
            "{note}"
        );
        {
            let st = rt.shared.lock_state();
            assert_eq!(st.engine.config().default_noise_budget, NoiseBudget::Quiet);
            assert_eq!(st.engine.config().top_up_complete_pct, 90);
            assert_eq!(
                st.engine.active_override().unwrap().mode,
                Some(ShiftMode::Silent)
            );
        }
        let s = status_of(&rt);
        assert_eq!(s.telemetry.shift_mode, ShiftMode::Silent);

        // Same file again: no changes.
        let Response::ConfigReloaded { note } = rt.handle_request(Request::ReloadConfig) else {
            panic!()
        };
        assert!(note.unwrap().contains("no changes"));

        // Broken TOML, invalid values, unknown keys, missing file: rejected,
        // running config untouched.
        for bad in [
            "default_noise_budget = ",
            "slew_up_per_min = 0.0\n",
            "bogus_key = 1\n",
            "top_up_complete_pct = 0\n",
        ] {
            std::fs::write(&path, bad).unwrap();
            assert_eq!(
                error_code(rt.handle_request(Request::ReloadConfig)),
                error_codes::INVALID_CONFIG,
                "{bad:?}"
            );
            let st = rt.shared.lock_state();
            assert_eq!(st.engine.config().default_noise_budget, NoiseBudget::Quiet);
            assert_eq!(st.engine.config().top_up_complete_pct, 90);
        }
        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            error_code(rt.handle_request(Request::ReloadConfig)),
            error_codes::INVALID_CONFIG
        );
    }

    #[test]
    fn save_config_validates_writes_and_applies() {
        let sensors = SharedSensors::default();
        let (rt, path) = start_with_sensors("save-cfg", sensors, None);

        // Invalid TOML is rejected and does not touch disk or running config.
        let before_disk = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            error_code(rt.handle_request(Request::SaveConfig {
                toml: "bogus_key = true\n".into(),
            })),
            error_codes::INVALID_CONFIG
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before_disk);
        assert!(
            !rt.shared
                .lock_state()
                .engine
                .config()
                .os_power_hints_enabled
        );

        // Valid TOML persists canonically to disk and updates live config.
        let cfg = DaemonConfig {
            os_power_hints_enabled: true,
            quiet_max_rpm: 2600,
            ..Default::default()
        };
        let toml = cfg.to_toml_string().unwrap();
        let Response::ConfigReloaded { note } = rt.handle_request(Request::SaveConfig { toml })
        else {
            panic!()
        };
        assert!(note.unwrap().contains("saved "), "expected saved note");
        {
            let st = rt.shared.lock_state();
            assert!(st.engine.config().os_power_hints_enabled);
            assert_eq!(st.engine.config().quiet_max_rpm, 2600);
        }
        let disk_cfg = DaemonConfig::from_path(&path).unwrap();
        assert!(disk_cfg.os_power_hints_enabled);
        assert_eq!(disk_cfg.quiet_max_rpm, 2600);
    }

    #[test]
    fn hardware_cooler_boost_key_is_adopted_not_reverted() {
        let (rt, _) = start_with_sensors("hotkey-boost", SharedSensors::default(), None);
        let m = Arc::clone(rt.controller().backend());
        let b = BoardProfile::ms_14c4();
        assert!(status_of(&rt).auto_mode_enabled);

        // Without an MSI_Event, a changed bit is drift and gets corrected.
        m.poke(
            b.cooler_boost_reg,
            m.peek(b.cooler_boost_reg) | b.cooler_boost_mask,
        );
        tick(&rt);
        assert!(
            !rt.controller().read_cooler_boost().unwrap(),
            "drift corrected"
        );

        // Hardware key ON + MSI_Event: adopted as a 300 s override, no write.
        poke_and_notify_hotkey(&rt, || {
            m.poke(
                b.cooler_boost_reg,
                m.peek(b.cooler_boost_reg) | b.cooler_boost_mask,
            );
            m.clear_write_log();
        });
        tick(&rt);
        assert!(
            rt.controller().read_cooler_boost().unwrap(),
            "hardware key press kept"
        );
        assert!(
            !m.write_log().iter().any(|(r, _)| *r == b.cooler_boost_reg),
            "{:x?}",
            m.write_log()
        );
        {
            let st = rt.shared.lock_state();
            let o = st.engine.active_override().expect("override installed");
            assert_eq!(o.cooler_boost, Some(true));
            assert_eq!(o.duration, OverrideDuration::ForSecs(300));
            assert_eq!(st.expected.cooler_boost, Some(true));
        }
        let s = status_of(&rt);
        assert!(!s.auto_mode_enabled);
        assert!(s.active_override_remaining_secs.unwrap() <= 300);
        let Response::Verified(v) = rt.handle_request(Request::VerifyState) else {
            panic!()
        };
        assert!(v.verified, "{v:?}");

        // Hardware key OFF + MSI_Event: the Cooler Boost override is cleared.
        poke_and_notify_hotkey(&rt, || {
            m.poke(
                b.cooler_boost_reg,
                m.peek(b.cooler_boost_reg) & !b.cooler_boost_mask,
            );
        });
        tick(&rt);
        assert!(!rt.controller().read_cooler_boost().unwrap());
        assert!(rt.shared.lock_state().engine.active_override().is_none());
        assert!(status_of(&rt).auto_mode_enabled);

        // OFF while a shift override is active keeps the shift override.
        applied(rt.handle_request(Request::SetShiftMode {
            mode: ShiftMode::Silent,
            duration: None,
        }));
        applied(rt.handle_request(Request::SetCoolerBoost {
            enabled: true,
            duration: None,
        }));
        poke_and_notify_hotkey(&rt, || {
            m.poke(
                b.cooler_boost_reg,
                m.peek(b.cooler_boost_reg) & !b.cooler_boost_mask,
            );
        });
        tick(&rt);
        assert!(!rt.controller().read_cooler_boost().unwrap());
        let st = rt.shared.lock_state();
        let o = st.engine.active_override().unwrap();
        assert_eq!((o.mode, o.cooler_boost), (Some(ShiftMode::Silent), None));
    }

    #[test]
    fn hotkey_event_is_adopted_before_an_ipc_request() {
        let (rt, _) = start_with_sensors("hotkey-ipc", SharedSensors::default(), None);
        let m = Arc::clone(rt.controller().backend());
        let b = BoardProfile::ms_14c4();
        m.poke(
            b.cooler_boost_reg,
            m.peek(b.cooler_boost_reg) | b.cooler_boost_mask,
        );
        {
            // Event pending but the ticker has not run yet.
            let mut st = rt.shared.lock_state();
            st.hotkey_pending = true;
        }
        // An unrelated IPC request must not revert the key press.
        applied(rt.handle_request(Request::SetShiftMode {
            mode: ShiftMode::Silent,
            duration: None,
        }));
        assert!(rt.controller().read_cooler_boost().unwrap());
        let st = rt.shared.lock_state();
        let o = st.engine.active_override().unwrap();
        assert_eq!(
            (o.mode, o.cooler_boost),
            (Some(ShiftMode::Silent), Some(true))
        );
    }

    #[test]
    fn hardware_backlight_and_fn_swap_keys_are_adopted() {
        let (rt, _) = start_with_sensors("hotkey-prefs", SharedSensors::default(), None);
        let m = Arc::clone(rt.controller().backend());
        applied(rt.handle_request(Request::SetKeyboardBacklight { level: 2 }));
        applied(rt.handle_request(Request::SetFnSwap { swapped: false }));

        // Fn+F-key changes both; without an event verify_state flags them.
        m.poke(0xD3, 0x80 + 1);
        m.poke(0xE8, 0x10);
        tick(&rt);
        let Response::Verified(v) = rt.handle_request(Request::VerifyState) else {
            panic!()
        };
        assert_eq!(v.operations.iter().filter(|o| !o.is_ok()).count(), 2);

        poke_and_notify_hotkey(&rt, || {
            m.clear_write_log();
        });
        tick(&rt);
        let Response::Verified(v) = rt.handle_request(Request::VerifyState) else {
            panic!()
        };
        assert!(v.verified, "{v:?}");
        {
            let st = rt.shared.lock_state();
            assert_eq!(st.expected.keyboard_backlight, Some(1));
            assert_eq!(st.expected.fn_swapped, Some(true));
        }
        assert!(
            !m.write_log().iter().any(|(r, _)| [0xD3, 0xE8].contains(r)),
            "adoption never writes: {:x?}",
            m.write_log()
        );
        assert_eq!((m.peek(0xD3), m.peek(0xE8)), (0x81, 0x10));

        // Untracked preferences stay untracked.
        let (rt2, _) = start_with_sensors("hotkey-untracked", SharedSensors::default(), None);
        let m2 = Arc::clone(rt2.controller().backend());
        poke_and_notify_hotkey(&rt2, || {
            m2.poke(0xD3, 0x83);
        });
        tick(&rt2);
        assert_eq!(rt2.shared.lock_state().expected.keyboard_backlight, None);
    }

    #[test]
    fn standby_discards_pending_hotkey_event() {
        let (rt, _) = start_with_sensors("hotkey-standby", SharedSensors::default(), None);
        rt.notify(PresenceEvent::DisplayOn(false));
        rt.notify_hardware_hotkey_event();
        // The ticker thread processes the wake while the display is off.
        let deadline = Instant::now() + Duration::from_secs(5);
        while rt.shared.lock_state().hotkey_pending || !rt.shared.lock_state().in_standby {
            assert!(
                Instant::now() < deadline,
                "ticker did not process the event"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn probe_hardware_over_ipc_is_read_only() {
        let rt = start("probe", seeded_mock_backend());
        let m = Arc::clone(rt.controller().backend());
        let snap = m.snapshot();
        m.clear_write_log();
        let Response::ProbeReport {
            draft_toml,
            markdown,
            firmware,
            board_id,
            fan_count,
            probe_id,
        } = rt.handle_request(Request::ProbeHardware)
        else {
            panic!()
        };
        assert!(m.write_log().is_empty(), "probe must not write");
        assert_eq!(m.snapshot(), snap);
        assert_eq!(firmware, "14C4EMS1.116");
        assert_eq!(board_id, "MS-14C4");
        assert_eq!(fan_count, 1);
        let b = BoardProfile::from_toml_str(&draft_toml).unwrap();
        assert_eq!(b.board_id, "MS-14C4");
        assert_eq!(b.model, "Prestige 14Evo A11M");
        assert!(markdown.contains("## Hardware report"));
        // Fits one protocol frame with room to spare.
        let line = msi_ec_protocol::encode_line(&Response::ProbeReport {
            draft_toml,
            markdown,
            firmware,
            board_id,
            fan_count,
            probe_id,
        })
        .unwrap();
        assert!(
            line.len() < msi_ec_protocol::MAX_LINE_BYTES / 2,
            "{}",
            line.len()
        );
    }

    #[test]
    fn board_registry_selects_external_profiles() {
        let dir =
            std::env::temp_dir().join(format!("msi-oxide-ec-rt-boards-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let toml = msi_ec_core::board::MS_14C4_TOML
            .replace("MS-14C4", "MS-TEST")
            .replace("14C4EMS1.", "TESTEMS1.");
        std::fs::write(dir.join("ms-test.toml"), toml).unwrap();
        assert_eq!(
            resolve_board(Some(&dir), "TESTEMS1.100").unwrap().board_id,
            "MS-TEST"
        );
        assert_eq!(
            resolve_board(Some(&dir), "14C4EMS1.116").unwrap().board_id,
            "MS-14C4"
        );
        assert_eq!(
            resolve_board(None, "14C4EMS1.116").unwrap().board_id,
            "MS-14C4"
        );
        match resolve_board(Some(&dir), "16V5EMS1.107") {
            Err(EcError::FirmwareMismatch { expected, .. }) => {
                assert!(
                    expected.contains(&"TESTEMS1.".to_string())
                        && expected.contains(&"14C4EMS1.".to_string())
                )
            }
            other => panic!("{other:?}"),
        }

        // The daemon starts on a board known only from the external file.
        let mock = seeded_mock_backend();
        mock.set_firmware("TESTEMS1.100");
        let mut opts = RuntimeOptions::hermetic(
            format!(
                r"\\.\pipe\msi-oxide-ec-unit-extboard-{}",
                std::process::id()
            ),
            temp_config("extboard"),
            Duration::from_secs(3600),
        );
        opts.boards_dir = Some(dir.clone());
        let rt = DaemonRuntime::start(mock, Box::new(FixedSensors::default()), opts).unwrap();
        assert_eq!(rt.controller().board().board_id, "MS-TEST");
        drop(rt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn standby_pauses_polling_and_hands_fan_to_ec_auto() {
        let mock = seeded_mock_backend();
        let opts = RuntimeOptions::hermetic(
            format!(r"\\.\pipe\msi-oxide-ec-test-standby-{}", std::process::id()),
            temp_config("standby"),
            Duration::from_millis(20),
        );
        let rt = DaemonRuntime::start(mock, Box::new(FixedSensors::default()), opts).unwrap();
        // Wait for at least one active tick to set Advanced mode.
        wait_until(Duration::from_secs(2), || {
            rt.controller().read_fan_mode().ok() == Some(FanMode::Advanced)
        });
        assert_eq!(rt.controller().read_fan_mode().unwrap(), FanMode::Advanced);

        // Display turns off -> daemon hands fan to EC Auto and pauses polling.
        rt.notify(PresenceEvent::DisplayOn(false));
        wait_until(Duration::from_secs(2), || {
            rt.shared.lock_state().in_standby
                && rt.controller().read_fan_mode().ok() == Some(FanMode::Auto)
        });
        assert_eq!(rt.controller().read_fan_mode().unwrap(), FanMode::Auto);
        assert_eq!(
            rt.controller().read_shift_mode().unwrap(),
            ShiftMode::Silent
        );
        assert!(!rt.controller().read_cooler_boost().unwrap());

        // Verify no EC writes happen while asleep over multiple tick intervals.
        rt.controller().backend().clear_write_log();
        std::thread::sleep(Duration::from_millis(120));
        assert!(
            rt.controller().backend().write_log().is_empty(),
            "expected zero EC writes during standby, got {:?}",
            rt.controller().backend().write_log()
        );

        // Display turns back on -> daemon exits standby and re-applies Advanced curve.
        rt.notify(PresenceEvent::DisplayOn(true));
        wait_until(Duration::from_secs(2), || {
            !rt.shared.lock_state().in_standby
                && rt.controller().read_fan_mode().ok() == Some(FanMode::Advanced)
        });
        assert_eq!(rt.controller().read_fan_mode().unwrap(), FanMode::Advanced);
    }

    #[test]
    fn preview_curve_applies_expires_and_aborts_on_heat() {
        let mock = seeded_mock_backend();
        let b = BoardProfile::ms_14c4();
        let opts = RuntimeOptions::hermetic(
            format!(r"\\.\pipe\msi-oxide-ec-test-preview-{}", std::process::id()),
            temp_config("preview"),
            Duration::from_millis(20),
        );
        let rt = DaemonRuntime::start(mock, Box::new(FixedSensors::default()), opts).unwrap();

        // 1. Invalid curve -> INVALID_ARGUMENT.
        let bad = FanCurveSpec {
            up_thresholds: [60, 50, 70, 75, 80, 90],
            down_deltas: [4, 4, 4, 4, 4, 3],
            speeds: [0, 30, 30, 30, 30, 100, 130],
        };
        let Response::Error(e) = rt.handle_request(Request::PreviewCurve {
            curve: bad,
            ttl_secs: 5,
            fan: FanTarget::Cpu,
        }) else {
            panic!("expected invalid curve error");
        };
        assert_eq!(e.code, error_codes::INVALID_ARGUMENT);

        // 2. Valid preview curve applies and persists across ticks before TTL expires.
        let preview = msi_ec_core::tune::build_sweep_curve(42);
        let Response::Applied(r) = rt.handle_request(Request::PreviewCurve {
            curve: preview.into(),
            ttl_secs: 1,
            fan: FanTarget::Cpu,
        }) else {
            panic!("expected applied");
        };
        assert!(r.verified);
        tick(&rt);
        assert_eq!(rt.controller().read_fan_curve().unwrap(), preview);

        // 3. After TTL expires (1s), ticker restores Auto-Mode curve.
        wait_until(Duration::from_secs(3), || {
            rt.controller().read_fan_curve().ok() != Some(preview)
        });
        assert_ne!(rt.controller().read_fan_curve().unwrap(), preview);

        // 4. Thermal safety abort at >= 90 °C restores Auto-Mode immediately.
        let Response::Applied(_) = rt.handle_request(Request::PreviewCurve {
            curve: preview.into(),
            ttl_secs: 10,
            fan: FanTarget::Cpu,
        }) else {
            panic!("expected applied");
        };
        rt.controller().backend().poke(b.cpu_temp_reg, 91);
        wait_until(Duration::from_secs(2), || {
            rt.controller().read_fan_curve().ok() != Some(preview)
        });
        assert_ne!(rt.controller().read_fan_curve().unwrap(), preview);
    }

    const DUAL_GPU_FAN: &str = r#"
[gpu_fan]
temp_reg = 0x80
fan_pct_reg = 0x89
rpm_high_reg = 0xCA
rpm_low_reg = 0xCB
rpm_multiplier = 478000
up_threshold_regs = [0x82, 0x83, 0x84, 0x85, 0x86, 0x87]
down_threshold_regs = [0x92, 0x93, 0x94, 0x95, 0x96, 0x97]
curve_speed_regs = [0x8A, 0x8B, 0x8C, 0x8D, 0x8E, 0x8F, 0x90]
"#;
    const DUAL_GPU_TEMP_REG: u8 = 0x80;

    /// Starts the daemon on an external dual-fan (separate GPU curve) board.
    fn start_dual(
        tag: &str,
        mock: Arc<MockEcBackend>,
    ) -> (DaemonRuntime<Arc<MockEcBackend>>, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("msi-oxide-ec-rt-dual-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let toml = msi_ec_core::board::MS_14C4_TOML
            .replace("fan_count = 1", "fan_count = 2")
            .replace("MS-14C4", "MS-DUAL")
            .replace("14C4EMS1.", "DUALEMS1.")
            + DUAL_GPU_FAN;
        std::fs::write(dir.join("ms-dual.toml"), toml).unwrap();
        mock.set_firmware("DUALEMS1.100");
        let mut opts = RuntimeOptions::hermetic(
            format!(
                r"\\.\pipe\msi-oxide-ec-unit-dual-{tag}-{}",
                std::process::id()
            ),
            temp_config(&format!("dual-{tag}")),
            Duration::from_secs(3600),
        );
        let _ = std::fs::remove_file(&opts.config_path);
        opts.boards_dir = Some(dir.clone());
        let rt = DaemonRuntime::start(mock, Box::new(FixedSensors::default()), opts).unwrap();
        assert_eq!(rt.controller().board().board_id, "MS-DUAL");
        (rt, dir)
    }

    fn gpu_regs_hold(rt: &DaemonRuntime<Arc<MockEcBackend>>, curve: &FanCurve) -> bool {
        curve
            .encode_for_gpu_fan(rt.controller().board())
            .unwrap()
            .into_iter()
            .all(|(reg, val)| rt.controller().backend().peek(reg) == val)
    }

    fn capabilities(rt: &DaemonRuntime<Arc<MockEcBackend>>) -> BoardCapabilities {
        match rt.handle_request(Request::GetCapabilities) {
            Response::Capabilities(c) => c,
            other => panic!("{other:?}"),
        }
    }

    fn verified(rt: &DaemonRuntime<Arc<MockEcBackend>>) -> VerificationReceipt {
        match rt.handle_request(Request::VerifyState) {
            Response::Verified(r) => r,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn dual_fan_startup_and_ticks_apply_cpu_and_gpu_curves() {
        let mock = Arc::new(seeded_mock_backend());
        mock.poke(DUAL_GPU_TEMP_REG, 60); // dGPU awake
        let (rt, dir) = start_dual("apply", Arc::clone(&mock));
        let b = rt.controller().board().clone();
        let g = b.gpu_fan.unwrap();
        let cfg = DaemonConfig::default();

        // Startup wrote the GPU safe fallback curve (then the first tick's
        // policy curve), alongside the CPU one.
        let log = mock.write_log();
        let gpu_safe = cfg.effective_gpu_safe_fallback_curve();
        // Registers already holding their value (0 on the fresh mock) are
        // verified without a write.
        for pair in gpu_safe
            .encode_for_gpu_fan(&b)
            .unwrap()
            .into_iter()
            .filter(|&(_, v)| v != 0)
        {
            assert!(log.contains(&pair), "GPU safe curve write {pair:?} missing");
        }
        assert!(log.iter().any(|&(r, _)| r == b.up_threshold_regs[0]));
        let caps = capabilities(&rt);
        assert!(caps.has_gpu_fan && caps.gpu_curve_writable);
        let d = {
            let st = rt.shared.lock_state();
            let d = st.last_decision.clone().unwrap();
            assert_eq!(st.expected.gpu_fan_curve, Some(d.gpu_curve));
            assert_eq!(st.expected.fan_curve, Some(d.curve));
            assert_eq!(st.gpu_write_mismatch_strikes, 0);
            d
        };
        assert!(gpu_regs_hold(&rt, &d.gpu_curve));
        let r = verified(&rt);
        assert!(r.verified, "{r:?}");
        let gpu_regs: Vec<u8> = g.curve_regs().collect();
        assert!(r.operations.iter().any(|o| gpu_regs.contains(&o.reg)));

        // A critical dGPU drives an immediate emergency re-tick; both curves are written.
        mock.poke(DUAL_GPU_TEMP_REG, 87);
        mock.clear_write_log();
        let r = applied(rt.handle_request(Request::SetAutoMode));
        assert!(r.verified, "{r:?}");
        let log = mock.write_log();
        assert!(log.iter().any(|&(r, _)| gpu_regs.contains(&r)), "{log:?}");
        assert!(
            log.iter().any(|&(r, _)| b.curve_speed_regs.contains(&r)),
            "{log:?}"
        );
        assert!(status_of(&rt).reason.contains("GPU 87°C"));
        let d = {
            let st = rt.shared.lock_state();
            let d = st.last_decision.clone().unwrap();
            assert_eq!(st.expected.gpu_fan_curve, Some(d.gpu_curve));
            d
        };
        assert!(gpu_regs_hold(&rt, &d.gpu_curve));

        // GPU preview: applied when cool, then aborted once the dGPU runs hot.
        mock.poke(DUAL_GPU_TEMP_REG, 60);
        tick(&rt);
        let preview = msi_ec_core::tune::build_sweep_curve(42);
        let r = applied(rt.handle_request(Request::PreviewCurve {
            curve: preview.into(),
            ttl_secs: 10,
            fan: FanTarget::Gpu,
        }));
        assert!(r.verified);
        assert!(gpu_regs_hold(&rt, &preview));
        tick(&rt);
        assert!(gpu_regs_hold(&rt, &preview), "preview survives a tick");
        mock.poke(DUAL_GPU_TEMP_REG, 86);
        tick(&rt);
        assert!(!gpu_regs_hold(&rt, &preview), "hot dGPU aborts the preview");
        assert!(rt.shared.lock_state().preview_curve.is_none());
        assert_eq!(
            error_code(rt.handle_request(Request::PreviewCurve {
                curve: preview.into(),
                ttl_secs: 10,
                fan: FanTarget::Gpu,
            })),
            error_codes::PRECONDITION_FAILED
        );

        drop(rt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gpu_curve_mismatch_strikes_downgrade_to_read_only() {
        let mock = Arc::new(seeded_mock_backend());
        mock.poke(DUAL_GPU_TEMP_REG, 60);
        // The firmware ignores one GPU speed register: it always reads 0.
        let ignored_reg = 0x8B;
        mock.set_sticky_bits(ignored_reg, 0xFF, 0x00);
        // Strike 1: startup safe curve; strike 2: the initial policy tick.
        // Neither fails startup.
        let (rt, dir) = start_dual("strikes", Arc::clone(&mock));
        {
            let st = rt.shared.lock_state();
            assert_eq!(st.gpu_write_mismatch_strikes, 2);
            assert!(st.gpu_curve_writable);
            assert_eq!(st.expected.gpu_fan_curve, None);
        }
        assert!(capabilities(&rt).gpu_curve_writable);

        // Strike 3: the retry on the next tick downgrades to read-only.
        tick(&rt);
        {
            let st = rt.shared.lock_state();
            assert_eq!(st.gpu_write_mismatch_strikes, GPU_MISMATCH_STRIKE_LIMIT);
            assert!(!st.gpu_curve_writable);
            assert_eq!(st.expected.gpu_fan_curve, None);
        }
        let caps = capabilities(&rt);
        assert!(caps.has_gpu_fan && !caps.gpu_curve_writable);
        let r = verified(&rt);
        assert!(r.verified, "{r:?}");

        // Never re-enabled: forced re-ticks and resume leave the GPU bank alone.
        let gpu_regs: Vec<u8> = rt
            .controller()
            .board()
            .gpu_fan
            .unwrap()
            .curve_regs()
            .collect();
        mock.clear_write_log();
        let r = applied(rt.handle_request(Request::SetAutoMode));
        assert!(r.verified, "{r:?}");
        rt.notify(PresenceEvent::ResumeAutomatic);
        tick(&rt);
        let log = mock.write_log();
        assert!(!log.iter().any(|&(r, _)| gpu_regs.contains(&r)), "{log:?}");
        assert!(!capabilities(&rt).gpu_curve_writable);
        assert_eq!(
            error_code(rt.handle_request(Request::PreviewCurve {
                curve: msi_ec_core::tune::build_sweep_curve(42).into(),
                ttl_secs: 5,
                fan: FanTarget::Gpu,
            })),
            error_codes::UNSUPPORTED
        );
        assert!(verified(&rt).verified);

        drop(rt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn get_capabilities_reports_ms_14c4_features() {
        let rt = start("caps", seeded_mock_backend());
        let Response::Capabilities(caps) = rt.handle_request(Request::GetCapabilities) else {
            panic!("expected Capabilities response");
        };
        assert_eq!(caps.board_id, "MS-14C4");
        assert_eq!(caps.fan_count, 1);
        assert!(!caps.has_gpu_fan);
        assert_eq!(caps.charge_limit_range, Some((50, 100)));
        assert_eq!(caps.keyboard_backlight_max, Some(3));
        assert!(caps.has_fn_swap);
        assert!(!caps.has_webcam);
        assert!(!caps.has_usb_share);
    }

    #[test]
    fn reset_ec_reverts_persisted_top_up_removes_state_and_sets_fan_auto() {
        let b = BoardProfile::ms_14c4();
        let mock = Arc::new(seeded_mock_backend());
        mock.poke(
            b.charge_limit.unwrap().reg,
            b.charge_limit.unwrap().encode(100),
        );
        mock.poke(b.cooler_boost_reg, b.cooler_boost_mask);
        mock.poke(b.fan_mode_reg, b.fan_modes.encode(FanMode::Advanced));

        let sp = temp_config("reset-ec").with_file_name("state.json");
        state_store::save(
            &sp,
            &PersistedState {
                schema_version: STATE_SCHEMA_VERSION,
                board_id: b.board_id.clone(),
                top_up: Some(PersistedTopUp {
                    target_pct: 100,
                    revert_pct: 60,
                    started_at_unix: state_store::now_unix_secs(),
                }),
                last_scheduled_top_up_date: None,
            },
            false,
        )
        .unwrap();

        reset_ec_with_backend(
            Arc::clone(&mock),
            None,
            Some(&sp),
            ControllerConfig::IMMEDIATE,
        )
        .unwrap();

        let cl_raw = mock.read_byte(b.charge_limit.unwrap().reg).unwrap();
        assert_eq!(b.charge_limit.unwrap().decode(cl_raw), Some(60));
        let cb_raw = mock.read_byte(b.cooler_boost_reg).unwrap();
        assert_eq!(cb_raw & b.cooler_boost_mask, 0);
        let fm_raw = mock.read_byte(b.fan_mode_reg).unwrap();
        assert_eq!(b.fan_modes.decode(fm_raw), Some(FanMode::Auto));
        assert!(!sp.exists());
    }

    #[test]
    fn scheduled_top_up_fires_once_in_window_and_dedupes() {
        let dir =
            std::env::temp_dir().join(format!("msi-oxide-ec-sched-topup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.toml");
        let state_path = dir.join("state.json");

        let cfg = DaemonConfig {
            top_up_schedule: Some(msi_ec_core::TopUpSchedule {
                enabled: true,
                hour: 6,
                minute: 30,
                days: vec![msi_ec_core::Weekday::Mon],
                target_pct: 100,
                revert_pct: Some(60),
            }),
            ..Default::default()
        };
        std::fs::write(&cfg_path, cfg.to_toml_string().unwrap()).unwrap();

        let sensors = SharedSensors(Arc::new(Mutex::new(OsSample {
            ac_online: true,
            battery_pct: 60,
            ..Default::default()
        })));
        let clock_val = Arc::new(Mutex::new(state_store::LocalWallClock {
            year: 2026,
            month: 3,
            day: 2,
            weekday: msi_ec_core::Weekday::Mon,
            hour: 6,
            minute: 15,
        }));
        let mock = Arc::new(seeded_mock_backend());
        let mut opts = RuntimeOptions::hermetic(
            format!(r"\\.\pipe\msi-oxide-ec-sched-{}", std::process::id()),
            cfg_path,
            Duration::from_secs(3600),
        );
        opts.state_path = Some(state_path.clone());
        let mut rt =
            DaemonRuntime::start(Arc::clone(&mock), Box::new(sensors.clone()), opts.clone())
                .unwrap();
        {
            let mut st = rt.shared.lock_state();
            let c = Arc::clone(&clock_val);
            st.clock = Box::new(move || *c.lock().unwrap());
        }

        // Before 06:30: nothing fires.
        tick(&rt);
        assert!(!status_of(&rt).top_up_active);

        // Inside [06:30, 07:00): triggers scheduled top-up and persists date.
        *clock_val.lock().unwrap() = state_store::LocalWallClock {
            year: 2026,
            month: 3,
            day: 2,
            weekday: msi_ec_core::Weekday::Mon,
            hour: 6,
            minute: 40,
        };
        tick(&rt);
        let st_snap = status_of(&rt);
        assert!(st_snap.top_up_active);
        assert_eq!(st_snap.telemetry.charge_limit_pct, Some(100));

        // Cancelling does not re-trigger on the same day, even across restart.
        let _ = rt.handle_request(Request::CancelTopUp);
        assert!(!status_of(&rt).top_up_active);
        tick(&rt);
        assert!(!status_of(&rt).top_up_active);
        rt.shutdown();

        let mut rt2 = DaemonRuntime::start(Arc::clone(&mock), Box::new(sensors), opts).unwrap();
        {
            let mut st = rt2.shared.lock_state();
            let c = Arc::clone(&clock_val);
            st.clock = Box::new(move || *c.lock().unwrap());
        }
        tick(&rt2);
        assert!(!status_of(&rt2).top_up_active);
        rt2.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn start_kbd_test(
        tag: &str,
        initial_os: OsSample,
        initial_kbd: u8,
        dim_on_battery: bool,
        dim_on_lid: bool,
    ) -> (
        DaemonRuntime<Arc<MockEcBackend>>,
        SharedSensors,
        Arc<MockEcBackend>,
    ) {
        let cfg_path = temp_config(tag);
        let _ = std::fs::remove_file(&cfg_path);
        if let Some(p) = cfg_path.parent() {
            std::fs::create_dir_all(p).unwrap();
        }
        let cfg = DaemonConfig {
            kbd_auto_dim_on_battery: dim_on_battery,
            kbd_battery_level: 0,
            kbd_dim_on_lid_close: dim_on_lid,
            ..Default::default()
        };
        std::fs::write(&cfg_path, cfg.to_toml_string().unwrap()).unwrap();

        let b = BoardProfile::ms_14c4();
        let mock = Arc::new(seeded_mock_backend());
        mock.poke(
            b.keyboard_backlight.unwrap().reg,
            b.keyboard_backlight.unwrap().encode(initial_kbd),
        );
        let sensors = SharedSensors(Arc::new(Mutex::new(initial_os)));
        let opts = RuntimeOptions::hermetic(
            format!(r"\\.\pipe\msi-oxide-ec-unit-{tag}-{}", std::process::id()),
            cfg_path,
            Duration::from_secs(3600),
        );
        let rt = DaemonRuntime::start(Arc::clone(&mock), Box::new(sensors.clone()), opts).unwrap();
        (rt, sensors, mock)
    }

    #[test]
    fn kbd_auto_dim_dims_on_battery_and_restores_on_ac() {
        let (rt, sensors, _) = start_kbd_test(
            "kbd-ac-bat",
            OsSample {
                ac_online: true,
                battery_pct: 80,
                ..Default::default()
            },
            3,
            true,
            false,
        );
        assert_eq!(rt.controller().read_keyboard_backlight().unwrap(), Some(3));

        // AC -> Battery dims to 0.
        sensors.set(|o| o.ac_online = false);
        tick(&rt);
        assert_eq!(rt.controller().read_keyboard_backlight().unwrap(), Some(0));

        // Battery -> AC restores 3.
        sensors.set(|o| o.ac_online = true);
        tick(&rt);
        assert_eq!(rt.controller().read_keyboard_backlight().unwrap(), Some(3));
    }

    #[test]
    fn kbd_auto_dim_skips_restore_after_manual_fn_change() {
        let (rt, sensors, mock) = start_kbd_test(
            "kbd-fn",
            OsSample {
                ac_online: true,
                battery_pct: 80,
                ..Default::default()
            },
            3,
            true,
            false,
        );
        sensors.set(|o| o.ac_online = false);
        tick(&rt);
        assert_eq!(rt.controller().read_keyboard_backlight().unwrap(), Some(0));

        // User presses Fn key on battery to set level 2.
        let k = rt.controller().board().keyboard_backlight.unwrap();
        mock.poke(k.reg, k.encode(2));

        // Battery -> AC must NOT overwrite the user's manual level 2.
        sensors.set(|o| o.ac_online = true);
        tick(&rt);
        assert_eq!(rt.controller().read_keyboard_backlight().unwrap(), Some(2));
    }

    #[test]
    fn kbd_auto_dim_holds_until_both_battery_and_lid_clear() {
        let (rt, sensors, _) = start_kbd_test(
            "kbd-both",
            OsSample {
                ac_online: true,
                battery_pct: 80,
                ..Default::default()
            },
            2,
            true,
            true,
        );

        // AC -> Battery dims to 0.
        sensors.set(|o| o.ac_online = false);
        tick(&rt);
        assert_eq!(rt.controller().read_keyboard_backlight().unwrap(), Some(0));

        // Lid closes while display stays on (docked/test) -> stays 0.
        {
            let mut st = rt.shared.lock_state();
            st.presence.set_lid_open(false);
        }
        tick(&rt);
        assert_eq!(rt.controller().read_keyboard_backlight().unwrap(), Some(0));

        // AC returns while lid is still closed -> stays 0.
        sensors.set(|o| o.ac_online = true);
        tick(&rt);
        assert_eq!(rt.controller().read_keyboard_backlight().unwrap(), Some(0));

        // Lid opens while AC is online -> both reasons cleared -> restores 2.
        rt.notify(PresenceEvent::LidOpen(true));
        tick(&rt);
        assert_eq!(rt.controller().read_keyboard_backlight().unwrap(), Some(2));
    }

    #[test]
    fn kbd_auto_dim_does_not_dim_on_startup_while_on_battery() {
        let (rt, _, _) = start_kbd_test(
            "kbd-startup-bat",
            OsSample {
                ac_online: false,
                battery_pct: 80,
                ..Default::default()
            },
            2,
            true,
            false,
        );
        tick(&rt);
        assert_eq!(rt.controller().read_keyboard_backlight().unwrap(), Some(2));
    }

    #[test]
    fn onboard_admin_gate_trial_commit_and_revert() {
        let mock = Arc::new(seeded_mock_backend());
        mock.set_firmware("16V5EMS1.107");
        let boards_dir =
            std::env::temp_dir().join(format!("msi-oxide-ec-onb-boards-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&boards_dir);
        std::fs::create_dir_all(&boards_dir).unwrap();
        let mut opts = RuntimeOptions::hermetic(
            format!(r"\\.\pipe\msi-oxide-ec-unit-onb-{}", std::process::id()),
            temp_config("onb"),
            Duration::from_secs(3600),
        );
        opts.boards_dir = Some(boards_dir.clone());
        let rt = DaemonRuntime::start(Arc::clone(&mock), Box::new(FixedSensors::default()), opts)
            .unwrap();

        let probe_id = match rt.handle_request(Request::ProbeHardwareEx {
            include_ec_dump: true,
        }) {
            Response::ProbeReport {
                probe_id: Some(id),
                markdown,
                ..
            } => {
                assert!(markdown.contains("Full EC RAM dump"));
                id
            }
            other => panic!("unexpected probe response: {other:?}"),
        };

        // Non-admin caller must be rejected for OnboardVerify / StartTrial / Commit / Revert.
        let non_admin = PeerIdentity {
            is_elevated_admin: false,
        };
        assert!(matches!(
            rt.handle_request_as(
                Request::OnboardVerify {
                    probe_id: probe_id.clone(),
                    include_ec_dump: false,
                },
                non_admin
            ),
            Response::Error(e) if e.code == error_codes::ADMIN_REQUIRED
        ));

        // Admin verify succeeds.
        assert!(matches!(
            rt.handle_request(Request::OnboardVerify {
                probe_id: probe_id.clone(),
                include_ec_dump: true,
            }),
            Response::OnboardVerified(v) if v.write_checks_ok
        ));

        // Start trial -> status includes trial, SaveConfig is blocked until committed.
        assert!(matches!(
            rt.handle_request(Request::OnboardStartTrial {
                probe_id: probe_id.clone(),
                gpu_fan: false,
                rpm_formula: RpmFormulaWire::PeriodDivisor,
                duration_secs: Some(120),
            }),
            Response::TrialStarted(_)
        ));
        assert!(matches!(
            rt.handle_request(Request::GetStatus),
            Response::Status(s) if s.trial.is_some()
        ));
        assert!(matches!(
            rt.handle_request(Request::SaveConfig {
                toml: String::new(),
            }),
            Response::Error(e) if e.code == error_codes::STANDBY_MODE
        ));

        // Commit writes pinned draft TOML into boards/drafts/ and clears trial.
        let committed_path = match rt.handle_request(Request::OnboardCommit) {
            Response::BoardCommitted { path, firmware, .. } => {
                assert_eq!(firmware, "16V5EMS1.107");
                PathBuf::from(path)
            }
            other => panic!("unexpected commit response: {other:?}"),
        };
        assert!(committed_path.exists());
        assert!(matches!(
            rt.handle_request(Request::GetStatus),
            Response::Status(s) if s.trial.is_none()
        ));

        // Revert removes committed draft, returns EC to Auto, and enters Standby.
        assert!(matches!(
            rt.handle_request(Request::OnboardRevert),
            Response::BoardReverted { .. }
        ));
        assert!(!committed_path.exists());
        assert!(matches!(
            rt.handle_request(Request::GetStatus),
            Response::Standby(_)
        ));
        let _ = std::fs::remove_dir_all(&boards_dir);
    }

    #[test]
    fn trial_dead_mans_switch_auto_reverts_on_critical_temp() {
        let mock = Arc::new(seeded_mock_backend());
        mock.set_firmware("16V5EMS1.107");
        let opts = RuntimeOptions::hermetic(
            format!(
                r"\\.\pipe\msi-oxide-ec-unit-trial-rev-{}",
                std::process::id()
            ),
            temp_config("trial-rev"),
            Duration::from_secs(3600),
        );
        let rt = DaemonRuntime::start(Arc::clone(&mock), Box::new(FixedSensors::default()), opts)
            .unwrap();
        let probe_id = probe_and_verify(&rt);
        start_trial(&rt, &probe_id);

        // Simulate critical CPU temperature -> dead-man's switch reverts to Standby + EC Auto.
        mock.poke(BoardProfile::ms_14c4().cpu_temp_reg, 97);
        {
            let mut st = rt.shared.lock_state();
            let err = rt.shared.tick_locked(&mut st).unwrap_err();
            assert!(matches!(err, EcError::StandbyMode(_)), "{err:?}");
            assert_eq!(
                ec_error_response(&err),
                Response::error(error_codes::STANDBY_MODE, err.to_string())
            );
        }
        match rt.handle_request(Request::GetStatus) {
            Response::Standby(s) => {
                let why = s.last_trial_revert_reason.unwrap();
                assert!(why.contains("critical CPU temperature"), "{why}");
                assert!(why.contains("EC Auto restored"), "{why}");
            }
            other => panic!("{other:?}"),
        }
        let b = BoardProfile::ms_14c4();
        assert_eq!(mock.peek(b.fan_mode_reg), b.fan_modes.auto);
    }

    // -----------------------------------------------------------------------
    // Phase 1.5 onboarding hardening
    // -----------------------------------------------------------------------

    const NON_ADMIN: PeerIdentity = PeerIdentity {
        is_elevated_admin: false,
    };
    const ADMIN: PeerIdentity = PeerIdentity {
        is_elevated_admin: true,
    };
    const UNKNOWN_FW: &str = "16V5EMS1.107";

    fn onboarding_boards_dir(tag: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("msi-oxide-ec-onb15-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Starts a hermetic daemon over `mock` with `boards_dir`, reporting
    /// SMBIOS board id `board_id`, and an optional config.toml body.
    fn start_onboarding_rt(
        tag: &str,
        mock: &Arc<MockEcBackend>,
        boards_dir: &Path,
        config: Option<&str>,
    ) -> Result<DaemonRuntime<Arc<MockEcBackend>>, DaemonError> {
        let cfg = temp_config(&format!("onb15-{tag}"));
        let _ = std::fs::remove_file(&cfg);
        if let Some(text) = config {
            std::fs::create_dir_all(cfg.parent().unwrap()).unwrap();
            std::fs::write(&cfg, text).unwrap();
        }
        let mut opts = RuntimeOptions::hermetic(
            format!(
                r"\\.\pipe\msi-oxide-ec-unit-onb15-{tag}-{}",
                std::process::id()
            ),
            cfg,
            Duration::from_secs(3600),
        );
        opts.boards_dir = Some(boards_dir.to_path_buf());
        if let Some(s) = opts.smbios.as_mut() {
            s.board_id = "MS-16V5".into();
        }
        DaemonRuntime::start(Arc::clone(mock), Box::new(FixedSensors::default()), opts)
    }

    /// A Standby daemon on an unknown firmware, ready for onboarding.
    fn standby_rt(
        tag: &str,
    ) -> (
        DaemonRuntime<Arc<MockEcBackend>>,
        Arc<MockEcBackend>,
        PathBuf,
    ) {
        let mock = Arc::new(seeded_mock_backend());
        mock.set_firmware(UNKNOWN_FW);
        let dir = onboarding_boards_dir(tag);
        let rt = start_onboarding_rt(tag, &mock, &dir, None).unwrap();
        assert!(matches!(
            rt.handle_request(Request::GetStatus),
            Response::Standby(_)
        ));
        (rt, mock, dir)
    }

    fn probe_as(rt: &DaemonRuntime<Arc<MockEcBackend>>, peer: PeerIdentity) -> Option<String> {
        match rt.handle_request_as(
            Request::ProbeHardwareEx {
                include_ec_dump: false,
            },
            peer,
        ) {
            Response::ProbeReport { probe_id, .. } => probe_id,
            other => panic!("unexpected probe response: {other:?}"),
        }
    }

    fn probe_and_verify(rt: &DaemonRuntime<Arc<MockEcBackend>>) -> String {
        let id = probe_as(rt, ADMIN).unwrap();
        match rt.handle_request(Request::OnboardVerify {
            probe_id: id.clone(),
            include_ec_dump: false,
        }) {
            Response::OnboardVerified(v) => assert!(v.write_checks_ok, "{v:?}"),
            other => panic!("unexpected verify response: {other:?}"),
        }
        id
    }

    fn start_trial_req(probe_id: &str) -> Request {
        Request::OnboardStartTrial {
            probe_id: probe_id.to_owned(),
            gpu_fan: false,
            rpm_formula: RpmFormulaWire::PeriodDivisor,
            duration_secs: Some(120),
        }
    }

    fn start_trial(rt: &DaemonRuntime<Arc<MockEcBackend>>, probe_id: &str) {
        match rt.handle_request(start_trial_req(probe_id)) {
            Response::TrialStarted(_) => {}
            other => panic!("unexpected trial response: {other:?}"),
        }
    }

    fn commit(rt: &DaemonRuntime<Arc<MockEcBackend>>) -> PathBuf {
        match rt.handle_request(Request::OnboardCommit) {
            Response::BoardCommitted { path, .. } => PathBuf::from(path),
            other => panic!("unexpected commit response: {other:?}"),
        }
    }

    /// A draft profile for [`UNKNOWN_FW`] using the MS-14C4 register layout.
    fn write_draft(boards_dir: &Path) -> PathBuf {
        let drafts = boards_dir.join("drafts");
        std::fs::create_dir_all(&drafts).unwrap();
        let p = drafts.join("draft-ms-16v5.toml");
        let toml = msi_ec_core::board::MS_14C4_TOML
            .replace("MS-14C4", "MS-16V5")
            .replace("\"14C4EMS1.\"", &format!("\"{UNKNOWN_FW}\""));
        std::fs::write(&p, toml).unwrap();
        p
    }

    fn onboarding_of(rt: &DaemonRuntime<Arc<MockEcBackend>>) -> Option<OnboardingSummary> {
        match rt.handle_request(Request::GetStatus) {
            Response::Standby(sb) => sb.onboarding,
            Response::Status(s) => s.onboarding,
            other => panic!("unexpected status response: {other:?}"),
        }
    }

    // -----------------------------------------------------------------------
    // Phase 2.5 opt-in optional feature verification
    // -----------------------------------------------------------------------

    fn test_feature_req(feature: OptionalFeature) -> Request {
        Request::OnboardTestFeature { feature }
    }

    fn set_feature_req(feature: OptionalFeature, enabled: bool) -> Request {
        Request::OnboardSetFeature { feature, enabled }
    }

    fn capabilities_of(rt: &DaemonRuntime<Arc<MockEcBackend>>) -> BoardCapabilities {
        match rt.handle_request(Request::GetCapabilities) {
            Response::Capabilities(c) => c,
            other => panic!("unexpected capabilities response: {other:?}"),
        }
    }

    fn draft_on_disk(path: &Path) -> BoardProfile {
        BoardProfile::from_toml_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    /// Standby -> probe -> verify -> trial -> commit: a conservative draft
    /// (no optional features) is active.
    fn committed_draft_rt(
        tag: &str,
    ) -> (
        DaemonRuntime<Arc<MockEcBackend>>,
        Arc<MockEcBackend>,
        PathBuf,
        PathBuf,
    ) {
        let (rt, mock, dir) = standby_rt(tag);
        let id = probe_and_verify(&rt);
        start_trial(&rt, &id);
        let path = commit(&rt);
        (rt, mock, dir, path)
    }

    #[test]
    fn optional_feature_requests_need_admin_and_a_draft() {
        let (rt, _mock, dir) = standby_rt("optfeat-gate");
        // Standby Mode: no draft board yet.
        assert_eq!(
            error_code(rt.handle_request(test_feature_req(OptionalFeature::ChargeLimit))),
            error_codes::PRECONDITION_FAILED
        );
        assert_eq!(
            error_code(rt.handle_request(set_feature_req(OptionalFeature::FnSwap, false))),
            error_codes::PRECONDITION_FAILED
        );
        // Trial Mode is not a committed draft either.
        let id = probe_and_verify(&rt);
        start_trial(&rt, &id);
        assert_eq!(
            error_code(rt.handle_request(test_feature_req(OptionalFeature::FnSwap))),
            error_codes::PRECONDITION_FAILED
        );
        let path = commit(&rt);

        // Non-admin callers are rejected before anything else.
        for req in [
            test_feature_req(OptionalFeature::ChargeLimit),
            set_feature_req(OptionalFeature::ChargeLimit, true),
            set_feature_req(OptionalFeature::KeyboardBacklight, false),
        ] {
            assert_eq!(
                error_code(rt.handle_request_as(req, NON_ADMIN)),
                error_codes::ADMIN_REQUIRED
            );
        }
        // Enabling without a passed test is refused; the draft is untouched.
        let before = std::fs::read_to_string(&path).unwrap();
        for f in [
            OptionalFeature::ChargeLimit,
            OptionalFeature::KeyboardBacklight,
            OptionalFeature::FnSwap,
        ] {
            assert_eq!(
                error_code(rt.handle_request(set_feature_req(f, true))),
                error_codes::PRECONDITION_FAILED,
                "{f:?}"
            );
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        assert!(!rt.shared.onboarding_busy.load(Ordering::SeqCst));

        let _ = rt.handle_request(Request::OnboardRevert);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn optional_feature_test_enable_disable_round_trip() {
        let (rt, mock, dir, path) = committed_draft_rt("optfeat-flow");
        let caps = capabilities_of(&rt);
        assert_eq!(caps.charge_limit_range, None);
        assert_eq!(caps.keyboard_backlight_max, None);
        assert!(!caps.has_fn_swap);

        // Passive candidates from the seeded MS-14C4-style bytes.
        let cands = onboarding_of(&rt).unwrap().optional_candidates.unwrap();
        assert_eq!(cands.charge_limit_reg, Some(0xD7));
        assert!(cands.keyboard_backlight_candidate && cands.fn_swap_candidate);
        assert!(!cands.charge_limit_enabled && !cands.keyboard_backlight_enabled);
        assert!(!cands.fn_swap_enabled);

        // Charge limit: test (reversible), then enable.
        let cl_before = mock.peek(0xD7);
        match rt.handle_request(test_feature_req(OptionalFeature::ChargeLimit)) {
            Response::FeatureTested(r) => {
                assert_eq!(r.reg, 0xD7);
                assert!(r.passive_candidate && r.writable && r.restored, "{r:?}");
            }
            other => panic!("unexpected test response: {other:?}"),
        }
        assert_eq!(mock.peek(0xD7), cl_before, "test must restore the byte");
        match rt.handle_request(set_feature_req(OptionalFeature::ChargeLimit, true)) {
            Response::FeatureUpdated {
                feature,
                enabled,
                path: p,
                ..
            } => {
                assert_eq!(feature, OptionalFeature::ChargeLimit);
                assert!(enabled);
                assert_eq!(PathBuf::from(p), path);
            }
            other => panic!("unexpected set response: {other:?}"),
        }
        assert_eq!(capabilities_of(&rt).charge_limit_range, Some((50, 100)));
        let disk = draft_on_disk(&path);
        let cl = disk
            .charge_limit
            .expect("charge_limit persisted to the draft");
        assert_eq!(
            (cl.reg, cl.offset, cl.min_pct, cl.max_pct),
            (0xD7, 0x80, 50, 100)
        );
        assert!(
            onboarding_of(&rt)
                .unwrap()
                .optional_candidates
                .unwrap()
                .charge_limit_enabled
        );
        // An enabled feature belongs to the policy loop: no re-test.
        assert_eq!(
            error_code(rt.handle_request(test_feature_req(OptionalFeature::ChargeLimit))),
            error_codes::PRECONDITION_FAILED
        );

        // Fn swap: bit-4-only test, enable.
        match rt.handle_request(test_feature_req(OptionalFeature::FnSwap)) {
            Response::FeatureTested(r) => {
                assert_eq!(r.test_value ^ r.original, 0x10);
                assert!(r.writable && r.restored, "{r:?}");
            }
            other => panic!("unexpected test response: {other:?}"),
        }
        assert!(matches!(
            rt.handle_request(set_feature_req(OptionalFeature::FnSwap, true)),
            Response::FeatureUpdated { enabled: true, .. }
        ));
        assert!(capabilities_of(&rt).has_fn_swap);
        let fs = draft_on_disk(&path).fn_swap.unwrap();
        assert_eq!(
            (fs.reg, fs.mask, fs.swapped_bits, fs.normal_bits),
            (0xE8, 0x10, 0x10, 0x00)
        );
        assert!(
            draft_on_disk(&path).charge_limit.is_some(),
            "earlier feature kept"
        );

        // Disabling clears it from the live board and the draft file.
        assert!(matches!(
            rt.handle_request(set_feature_req(OptionalFeature::ChargeLimit, false)),
            Response::FeatureUpdated { enabled: false, .. }
        ));
        assert_eq!(capabilities_of(&rt).charge_limit_range, None);
        assert!(draft_on_disk(&path).charge_limit.is_none());
        assert!(draft_on_disk(&path).fn_swap.is_some());
        let cands = onboarding_of(&rt).unwrap().optional_candidates.unwrap();
        assert!(!cands.charge_limit_enabled && cands.fn_swap_enabled);

        // Revert clears the verification cache.
        assert!(matches!(
            rt.handle_request(Request::OnboardRevert),
            Response::BoardReverted { .. }
        ));
        {
            let st = rt.shared.lock_state();
            assert!(st.verified_optional_features.is_empty());
            assert!(st.cached_optional_candidates.is_none());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn optional_feature_non_candidate_is_not_verified() {
        let (rt, mock, dir, _path) = committed_draft_rt("optfeat-skip");
        // Keyboard backlight byte out of range: passive check fails, no write.
        mock.poke(0xD3, 0x00);
        mock.clear_write_log();
        match rt.handle_request(test_feature_req(OptionalFeature::KeyboardBacklight)) {
            Response::FeatureTested(r) => {
                assert!(!r.passive_candidate && !r.writable, "{r:?}");
            }
            other => panic!("unexpected test response: {other:?}"),
        }
        assert!(
            !mock.write_log().iter().any(|(reg, _)| *reg == 0xD3),
            "non-candidate must not be written"
        );
        assert_eq!(
            error_code(
                rt.handle_request(set_feature_req(OptionalFeature::KeyboardBacklight, true))
            ),
            error_codes::PRECONDITION_FAILED
        );
        let _ = rt.handle_request(Request::OnboardRevert);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn onboarding_summary_tracks_phases() {
        let (rt, _mock, dir) = standby_rt("phases");
        let phase = |rt: &DaemonRuntime<Arc<MockEcBackend>>| onboarding_of(rt).map(|o| o.phase);
        assert_eq!(phase(&rt), Some(OnboardingPhase::Standby));

        let id = probe_as(&rt, ADMIN).unwrap();
        let ob = onboarding_of(&rt).unwrap();
        assert_eq!(ob.phase, OnboardingPhase::Probed);
        assert_eq!(ob.probe_id.as_deref(), Some(id.as_str()));
        assert_eq!(ob.write_checks_ok, None);

        let id = probe_and_verify(&rt);
        let ob = onboarding_of(&rt).unwrap();
        assert_eq!(ob.phase, OnboardingPhase::Verified);
        assert_eq!(ob.probe_id.as_deref(), Some(id.as_str()));
        assert_eq!(ob.write_checks_ok, Some(true));
        assert!(ob.cpu_raw_before.is_some());

        start_trial(&rt, &id);
        let ob = onboarding_of(&rt).unwrap();
        assert_eq!(ob.phase, OnboardingPhase::Trial);
        assert!(ob.fan_count >= 1);

        let path = commit(&rt);
        let ob = onboarding_of(&rt).unwrap();
        assert_eq!(ob.phase, OnboardingPhase::DraftActive);
        assert_eq!(ob.draft_path, Some(path.display().to_string()));

        assert!(matches!(
            rt.handle_request(Request::OnboardRevert),
            Response::BoardReverted { .. }
        ));
        let ob = onboarding_of(&rt).unwrap();
        assert_ne!(ob.phase, OnboardingPhase::DraftActive);
        assert!(ob
            .last_revert_reason
            .as_deref()
            .is_some_and(|r| r.contains("reverted by user")));
        let journal = rt.shared.lock_state().onboarding_journal.clone();
        assert!(journal.events.iter().any(|e| e.contains("trial committed")));
        drop(rt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn trial_without_verify_is_rejected() {
        let (rt, mock, dir) = standby_rt("noverify");
        let id = probe_as(&rt, ADMIN).unwrap();
        // Unverified probe.
        assert_eq!(
            error_code(rt.handle_request(start_trial_req(&id))),
            error_codes::PRECONDITION_FAILED
        );
        assert!(rt.shared.lock_state().controller.is_none());
        // Wrong probe id.
        assert_eq!(
            error_code(rt.handle_request(start_trial_req("probe-999"))),
            error_codes::INVALID_ARGUMENT
        );

        // Verified but expired probe.
        let id = probe_and_verify(&rt);
        if let Some(old) = Instant::now().checked_sub(PROBE_TTL + Duration::from_secs(1)) {
            rt.shared
                .lock_state()
                .cached_probe
                .as_mut()
                .unwrap()
                .created_at = old;
            assert_eq!(
                error_code(rt.handle_request(start_trial_req(&id))),
                error_codes::PRECONDITION_FAILED
            );
        }

        // Verified, but the Shift register is not an MSI default value:
        // unknown register layout, so no trial.
        mock.poke(msi_ec_core::probe::SHIFT_REG, 0x55);
        let id = probe_and_verify(&rt);
        assert!(
            !rt.shared
                .lock_state()
                .cached_probe
                .as_ref()
                .unwrap()
                .layout_defaults_ok
        );
        assert_eq!(
            error_code(rt.handle_request(start_trial_req(&id))),
            error_codes::PRECONDITION_FAILED
        );

        // Restored layout + fresh verified probe: accepted.
        mock.poke(msi_ec_core::probe::SHIFT_REG, 0xC0);
        let id = probe_and_verify(&rt);
        start_trial(&rt, &id);
        // A second trial while one is running is refused.
        assert_eq!(
            error_code(rt.handle_request(start_trial_req(&id))),
            error_codes::PRECONDITION_FAILED
        );
        drop(rt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_while_active_is_rejected() {
        // Active embedded board.
        let rt = start("verify-active", seeded_mock_backend());
        let id = probe_as(&rt, ADMIN).unwrap();
        let writes = rt.controller().backend().write_log().len();
        assert_eq!(
            error_code(rt.handle_request(Request::OnboardVerify {
                probe_id: id,
                include_ec_dump: false,
            })),
            error_codes::PRECONDITION_FAILED
        );
        assert_eq!(
            rt.controller().backend().write_log().len(),
            writes,
            "a rejected verify must not write the EC"
        );

        // Trial Mode is just as off-limits.
        let (rt, _mock, dir) = standby_rt("verify-trial");
        let id = probe_and_verify(&rt);
        start_trial(&rt, &id);
        assert_eq!(
            error_code(rt.handle_request(Request::OnboardVerify {
                probe_id: id,
                include_ec_dump: false,
            })),
            error_codes::PRECONDITION_FAILED
        );
        drop(rt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_rechecks_live_firmware() {
        let (rt, mock, dir) = standby_rt("verify-fw");
        let id = probe_as(&rt, ADMIN).unwrap();
        mock.set_firmware("16V5EMS1.108");
        assert_eq!(
            error_code(rt.handle_request(Request::OnboardVerify {
                probe_id: id,
                include_ec_dump: false,
            })),
            error_codes::PRECONDITION_FAILED
        );
        drop(rt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn revert_after_simulated_restart_deletes_draft() {
        let mock = Arc::new(seeded_mock_backend());
        mock.set_firmware(UNKNOWN_FW);
        let dir = onboarding_boards_dir("restart");
        let rt = start_onboarding_rt("restart-a", &mock, &dir, None).unwrap();
        let id = probe_and_verify(&rt);
        start_trial(&rt, &id);
        let draft = commit(&rt);
        assert!(draft.exists());
        drop(rt); // "reboot"

        let rt = start_onboarding_rt("restart-b", &mock, &dir, None).unwrap();
        {
            let st = rt.shared.lock_state();
            assert!(st.controller.is_some(), "draft board loads after restart");
            assert!(st.active_is_draft);
            assert_eq!(st.committed_draft_path.as_deref(), Some(draft.as_path()));
        }
        match rt.handle_request(Request::OnboardRevert) {
            Response::BoardReverted { note } => {
                assert!(note.contains("EC Auto restored"), "{note}");
                assert!(note.contains("removed draft"), "{note}");
            }
            other => panic!("{other:?}"),
        }
        assert!(
            !draft.exists(),
            "revert must delete the draft after a restart"
        );
        assert!(matches!(
            rt.handle_request(Request::GetStatus),
            Response::Standby(_)
        ));
        let b = BoardProfile::ms_14c4();
        assert_eq!(mock.peek(b.fan_mode_reg), b.fan_modes.auto);
        drop(rt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Counts EC writes made while the draft file is already gone.
    struct DraftWatchingBackend {
        inner: Arc<MockEcBackend>,
        draft: PathBuf,
        writes: Arc<std::sync::atomic::AtomicUsize>,
        writes_without_draft: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl EcBackend for DraftWatchingBackend {
        fn read_firmware_version(&self) -> msi_ec_core::Result<String> {
            self.inner.read_firmware_version()
        }
        fn read_byte(&self, reg: u8) -> msi_ec_core::Result<u8> {
            self.inner.read_byte(reg)
        }
        fn write_byte(&self, reg: u8, val: u8) -> msi_ec_core::Result<()> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            if !self.draft.exists() {
                self.writes_without_draft.fetch_add(1, Ordering::SeqCst);
            }
            self.inner.write_byte(reg, val)
        }
    }

    #[test]
    fn offline_revert_resets_ec_before_deleting_draft() {
        let b = BoardProfile::ms_14c4();
        let dir = onboarding_boards_dir("offline");
        let draft = write_draft(&dir);
        let mock = Arc::new(seeded_mock_backend());
        mock.set_firmware(UNKNOWN_FW);
        mock.poke(b.fan_mode_reg, b.fan_modes.advanced);
        mock.poke(b.cooler_boost_reg, b.cooler_boost_mask);
        let writes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let orphan = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let backend = DraftWatchingBackend {
            inner: Arc::clone(&mock),
            draft: draft.clone(),
            writes: Arc::clone(&writes),
            writes_without_draft: Arc::clone(&orphan),
        };
        let removed =
            offline_onboard_revert_with_backend(backend, &dir, None, ControllerConfig::IMMEDIATE)
                .unwrap();
        assert_eq!(removed, vec![draft.clone()]);
        assert!(!draft.exists());
        assert!(writes.load(Ordering::SeqCst) > 0, "EC was reset");
        assert_eq!(
            orphan.load(Ordering::SeqCst),
            0,
            "every EC write happened while the draft was still on disk"
        );
        assert_eq!(mock.peek(b.fan_mode_reg), b.fan_modes.auto);
        assert_eq!(mock.peek(b.cooler_boost_reg) & b.cooler_boost_mask, 0);

        // A failed reset still removes stale drafts but reports the error.
        let stale = write_draft(&dir);
        let other = Arc::new(seeded_mock_backend());
        other.set_firmware("XXXXEMS1.000");
        let err = offline_onboard_revert_with_backend(
            Arc::clone(&other),
            &dir,
            None,
            ControllerConfig::IMMEDIATE,
        )
        .unwrap_err();
        assert!(err.contains("NOT confirmed"), "{err}");
        assert!(!stale.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failing_draft_at_startup_falls_back_to_standby() {
        let b = BoardProfile::ms_14c4();

        // 1) config.toml fails validation for the draft board.
        let dir = onboarding_boards_dir("draft-badcfg");
        let draft = write_draft(&dir);
        let mock = Arc::new(seeded_mock_backend());
        mock.set_firmware(UNKNOWN_FW);
        mock.poke(b.fan_mode_reg, b.fan_modes.advanced);
        let rt = start_onboarding_rt("draft-badcfg", &mock, &dir, Some("slew_up_per_min = 0.0\n"))
            .expect("a failing draft must not fail startup");
        match rt.handle_request(Request::GetStatus) {
            Response::Standby(s) => {
                let why = s.last_trial_revert_reason.unwrap();
                assert!(why.contains("failed at startup"), "{why}");
                assert!(why.contains("EC Auto restored"), "{why}");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(mock.peek(b.fan_mode_reg), b.fan_modes.auto);
        // Revert from Standby removes the broken draft.
        assert!(matches!(
            rt.handle_request(Request::OnboardRevert),
            Response::BoardReverted { note } if note.contains("removed draft")
        ));
        assert!(!draft.exists());
        drop(rt);
        let _ = std::fs::remove_dir_all(&dir);

        // 2) the initial safe-curve write fails read-back verification.
        let dir = onboarding_boards_dir("draft-badcurve");
        write_draft(&dir);
        let mock = Arc::new(seeded_mock_backend());
        mock.set_firmware(UNKNOWN_FW);
        mock.set_sticky_bits(b.up_threshold_regs[0], 0xFF, 0x00);
        let rt = start_onboarding_rt("draft-badcurve", &mock, &dir, None)
            .expect("a failing draft must not fail startup");
        assert!(matches!(
            rt.handle_request(Request::GetStatus),
            Response::Standby(s)
                if s.last_trial_revert_reason.as_deref().is_some_and(|w| w.contains("failed at startup"))
        ));
        assert_eq!(mock.peek(b.fan_mode_reg), b.fan_modes.auto);
        drop(rt);
        let _ = std::fs::remove_dir_all(&dir);

        // A non-draft board with a broken config still fails startup.
        let p = temp_config("draft-embedded-badcfg");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, "slew_up_per_min = 0.0\n").unwrap();
        let opts = RuntimeOptions::hermetic(
            format!(r"\\.\pipe\msi-oxide-ec-unit-embbad-{}", std::process::id()),
            p,
            Duration::from_secs(3600),
        );
        assert!(matches!(
            DaemonRuntime::start(
                seeded_mock_backend(),
                Box::new(FixedSensors::default()),
                opts
            ),
            Err(DaemonError::Config { .. })
        ));
    }

    #[test]
    fn draft_probation_watchdog_quarantines_after_commit() {
        let b = BoardProfile::ms_14c4();
        let (rt, mock, dir) = standby_rt("probation");
        let id = probe_and_verify(&rt);
        start_trial(&rt, &id);
        let draft = commit(&rt);
        assert!(rt.shared.lock_state().active_is_draft);

        // Fan stalled while hot: strikes 1 and 2 are tolerated, 3 reverts.
        mock.poke(b.cpu_temp_reg, 82);
        mock.poke(b.fan_rpm_high_reg, 0);
        mock.poke(b.fan_rpm_low_reg, 0);
        for _ in 0..2 {
            let mut st = rt.shared.lock_state();
            let _ = rt.shared.tick_locked(&mut st);
            assert!(st.controller.is_some());
        }
        {
            let mut st = rt.shared.lock_state();
            let err = rt.shared.tick_locked(&mut st).unwrap_err();
            assert!(matches!(err, EcError::StandbyMode(_)), "{err:?}");
        }
        match rt.handle_request(Request::GetStatus) {
            Response::Standby(s) => {
                let why = s.last_trial_revert_reason.unwrap();
                assert!(why.contains("draft board auto-reverted"), "{why}");
                assert!(why.contains("quarantined"), "{why}");
                assert!(why.contains("EC Auto restored"), "{why}");
            }
            other => panic!("{other:?}"),
        }
        assert!(!draft.exists());
        let mut q = draft.clone().into_os_string();
        q.push(".reverted");
        assert!(PathBuf::from(q).exists(), "draft kept as *.toml.reverted");
        assert_eq!(mock.peek(b.fan_mode_reg), b.fan_modes.auto);
        // The quarantined file is not loaded as a board any more.
        assert!(BoardRegistry::load(Some(&dir))
            .find_for_firmware(UNKNOWN_FW)
            .is_none());
        drop(rt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn commit_rejects_expired_trial_and_reverts() {
        let b = BoardProfile::ms_14c4();
        let (rt, mock, dir) = standby_rt("expired-commit");
        let id = probe_and_verify(&rt);
        start_trial(&rt, &id);
        rt.shared.lock_state().trial.as_mut().unwrap().deadline = Instant::now();
        assert_eq!(
            error_code(rt.handle_request(Request::OnboardCommit)),
            error_codes::PRECONDITION_FAILED
        );
        assert!(matches!(
            rt.handle_request(Request::GetStatus),
            Response::Standby(_)
        ));
        let drafts = std::fs::read_dir(dir.join("drafts"))
            .map(|d| d.count())
            .unwrap_or(0);
        assert_eq!(drafts, 0, "expired trial must not write a draft");
        assert_eq!(mock.peek(b.fan_mode_reg), b.fan_modes.auto);
        drop(rt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn committed_draft_tolerates_brief_critical_spikes() {
        let b = BoardProfile::ms_14c4();
        let (rt, mock, dir) = standby_rt("crit-spike");
        let id = probe_and_verify(&rt);
        start_trial(&rt, &id);
        let draft = commit(&rt);
        // Fan spinning, so only the critical-temperature counter is in play.
        mock.poke(b.fan_rpm_high_reg, 0x02);
        mock.poke(b.fan_rpm_low_reg, 0x00);
        let tick = || {
            let mut st = rt.shared.lock_state();
            let r = rt.shared.tick_locked(&mut st);
            (r, st.controller.is_some())
        };

        // Two critical ticks, then a cool one resets the streak.
        mock.poke(b.cpu_temp_reg, 97);
        for _ in 0..2 {
            assert!(tick().1, "draft must survive a brief critical spike");
        }
        mock.poke(b.cpu_temp_reg, 60);
        assert!(tick().1);

        // Two more critical ticks are tolerated; the third reverts.
        mock.poke(b.cpu_temp_reg, 97);
        for _ in 0..2 {
            assert!(tick().1, "streak must restart after a cool tick");
        }
        let (r, alive) = tick();
        assert!(!alive);
        assert!(
            matches!(r, Err(EcError::StandbyMode(_))),
            "{:?}",
            r.as_ref().err()
        );
        match rt.handle_request(Request::GetStatus) {
            Response::Standby(s) => {
                let why = s.last_trial_revert_reason.unwrap();
                assert!(why.contains("critical CPU temperature"), "{why}");
                assert!(why.contains("consecutive ticks"), "{why}");
            }
            other => panic!("{other:?}"),
        }
        assert!(!draft.exists(), "draft quarantined");
        assert_eq!(mock.peek(b.fan_mode_reg), b.fan_modes.auto);
        drop(rt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn non_admin_ec_dump_probe_is_rejected() {
        let (rt, _mock, dir) = standby_rt("dump-admin");
        assert_eq!(
            error_code(rt.handle_request_as(
                Request::ProbeHardwareEx {
                    include_ec_dump: true,
                },
                NON_ADMIN
            )),
            error_codes::ADMIN_REQUIRED
        );
        // The plain read-only probe stays open to everyone.
        assert!(probe_as(&rt, NON_ADMIN).is_some());

        // An unprivileged probe never replaces a verified admin probe.
        let admin_id = probe_and_verify(&rt);
        assert_eq!(probe_as(&rt, NON_ADMIN), None);
        assert_eq!(
            rt.shared
                .lock_state()
                .cached_probe
                .as_ref()
                .unwrap()
                .probe_id,
            admin_id
        );
        start_trial(&rt, &admin_id);
        drop(rt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_onboarding_requests_are_refused_while_busy() {
        let (rt, _mock, dir) = standby_rt("busy");
        rt.shared.onboarding_busy.store(true, Ordering::SeqCst);
        assert_eq!(
            error_code(rt.handle_request(Request::ProbeHardware)),
            error_codes::PRECONDITION_FAILED
        );
        rt.shared.onboarding_busy.store(false, Ordering::SeqCst);
        // The RAII guard clears the flag after each request.
        let id = probe_and_verify(&rt);
        assert!(!rt.shared.onboarding_busy.load(Ordering::SeqCst));
        // Status stays responsive (the state lock is not held by probes).
        assert!(matches!(
            rt.handle_request(Request::GetStatus),
            Response::Standby(_)
        ));
        start_trial(&rt, &id);
        assert!(!rt.shared.onboarding_busy.load(Ordering::SeqCst));
        drop(rt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn trial_duration_is_clamped_to_30_300() {
        let (rt, _mock, dir) = standby_rt("clamp");
        let id = probe_and_verify(&rt);
        match rt.handle_request(Request::OnboardStartTrial {
            probe_id: id,
            gpu_fan: false,
            rpm_formula: RpmFormulaWire::PeriodDivisor,
            duration_secs: Some(10_000),
        }) {
            Response::TrialStarted(t) => assert_eq!(t.remaining_secs, 300),
            other => panic!("{other:?}"),
        }
        drop(rt);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
