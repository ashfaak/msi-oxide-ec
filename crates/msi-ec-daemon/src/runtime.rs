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

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use msi_ec_core::{
    run_probe_readonly, AutoModeEngine, BoardProfile, BoardRegistry, ControllerConfig,
    DaemonConfig, EcBackend, EcController, EcError, ExpectedState, FanCurve, MockEcBackend,
    PolicyDecision, SmbiosInfo, SystemSignals,
};
use msi_ec_protocol::{
    error_codes, BoardCapabilities, FanCurveSpec, FanMode, FanTarget, NoiseBudget,
    OverrideDuration, OverrideSpec, PresenceState, RegisterVerification, Request, Response,
    ShiftMode, StatusSnapshot, VerificationReceipt, PIPE_NAME,
};
use tracing::{debug, error, info, warn};

use crate::os_power::{NoopOsPowerActuator, OsPowerActuator, WindowsOsPowerActuator};
use crate::pipe::{PipeServer, RequestHandler};
use crate::presence::PresenceTracker;
use crate::state_store::{
    self, LocalWallClock, PersistedState, PersistedTopUp, DEFAULT_TOP_UP_UNPLUG_DEBOUNCE,
    STATE_SCHEMA_VERSION,
};
use crate::telemetry::{BatteryHealth, OsSample, OsSensors};
use crate::wmi_events::MsiEventWatcher;

/// Default policy tick interval.
pub const DEFAULT_TICK_INTERVAL: Duration = Duration::from_secs(2);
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
/// matching `fw`, or fails with [`EcError::FirmwareMismatch`].
pub fn resolve_board(boards_dir: Option<&Path>, fw: &str) -> Result<BoardProfile, EcError> {
    let registry = BoardRegistry::load(boards_dir);
    for (path, e) in registry.load_errors() {
        warn!(path = %path.display(), "skipping board profile: {e}");
    }
    match registry.find_for_firmware(fw) {
        Some(b) => {
            info!(
                board = %b.board_id,
                model = %b.model,
                firmware = %fw,
                source = if registry.is_external(b) { "external file" } else { "embedded" },
                "board profile selected"
            );
            Ok(b.clone())
        }
        None => Err(EcError::FirmwareMismatch {
            board: "any known board".into(),
            expected: registry.known_prefixes(),
            actual: fw.to_owned(),
        }),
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
        std::fs::write(path, text)?;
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
}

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

struct State {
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
    wake_pending: bool,
    shutdown: bool,
}

struct Shared<B: EcBackend> {
    controller: EcController<B>,
    firmware: String,
    /// Source for `reload_config`.
    config_path: PathBuf,
    /// Crash-safe top-up state (`None`: in-memory only).
    state_path: Option<PathBuf>,
    /// Lock the state folder's DACL on save (production path only).
    lock_state_acl: bool,
    top_up_unplug_debounce: Duration,
    /// SMBIOS identity for `probe_hardware` (lazily read from WMI).
    smbios: Mutex<Option<SmbiosInfo>>,
    state: Mutex<State>,
    wake: Condvar,
    epoch: Instant,
    tick_interval: Duration,
}

/// Which registers an `applied` receipt audits after the tick.
#[derive(Debug, Clone, Copy)]
enum Audit {
    Shift,
    CoolerBoost,
    Full,
}

fn ec_error_response(e: &EcError) -> Response {
    let code = match e {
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
    fn lock_state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn now(&self) -> f64 {
        self.epoch.elapsed().as_secs_f64()
    }

    fn wake(&self, st: &mut State) {
        st.wake_pending = true;
        self.wake.notify_all();
    }

    fn should_pause_for_standby(st: &State) -> bool {
        !st.presence.display_on()
            && !(st.engine.config().away_boost_enabled
                && st.presence.lid_open()
                && st.last_os.ac_online)
    }

    fn enter_standby_locked(&self, st: &mut State) {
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
        if let Err(e) = self.controller.set_cooler_boost(false) {
            warn!("standby handover: failed to disable cooler boost: {e}");
        }
        if let Err(e) = self.controller.set_shift_mode(shift) {
            warn!("standby handover: failed to set shift mode: {e}");
        }
        if let Err(e) = self.controller.set_fan_mode(FanMode::Auto) {
            warn!("standby handover: failed to set FanMode::Auto: {e}");
        }
        st.expected.shift_mode = Some(shift);
        st.expected.fan_mode = Some(FanMode::Auto);
        st.expected.cooler_boost = Some(false);
        st.expected.fan_curve = None;
        st.expected.gpu_fan_curve = None;
        st.in_standby = true;
        info!(
            ?shift,
            ac_online = os.ac_online,
            "entering standby (display off): handed fan to EC Auto and paused polling"
        );
    }

    /// Ends an active top-up once the battery reached `top_up_complete_pct`
    /// or AC has been gone for `top_up_unplug_debounce`, restoring the revert
    /// limit. A failed write keeps the top-up active so the next tick retries.
    fn check_top_up_locked(&self, st: &mut State, os: OsSample) {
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
        match self.controller.set_charge_limit(revert) {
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

    fn fallback_revert_pct(st: &State) -> u8 {
        st.engine
            .config()
            .default_charge_limit_pct
            .unwrap_or(DEFAULT_TOP_UP_REVERT_PCT)
    }

    /// When a pending AC-offline debounce expires (the standby ticker must
    /// wake for it even though it otherwise sleeps until an event).
    fn top_up_debounce_deadline(&self, st: &State) -> Option<Instant> {
        st.top_up_ac_offline_since
            .filter(|_| st.top_up_active)
            .map(|since| since + self.top_up_unplug_debounce)
    }

    /// The active top-up as it is (or would be) persisted.
    fn current_top_up(st: &State) -> Option<PersistedTopUp> {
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
        state_store::save(
            path,
            &PersistedState {
                schema_version: STATE_SCHEMA_VERSION,
                board_id: self.controller.board().board_id.clone(),
                top_up,
                last_scheduled_top_up_date: last_scheduled_top_up_date.map(str::to_owned),
            },
            self.lock_state_acl,
        )
    }

    /// Persists "no active top-up" (keeping the last scheduled date).
    fn persist_no_top_up_locked(&self, st: &State) {
        if let Err(e) = self.persist_top_up_state(None, st.last_scheduled_top_up_date.as_deref()) {
            warn!("cannot update persisted top-up state: {e}");
        }
    }

    /// Forgets the top-up in memory and on disk (the persisted state is now
    /// known-good, so any earlier state warning is resolved too). Callers
    /// own the EC write and `expected.charge_limit_pct`.
    fn clear_top_up_locked(&self, st: &mut State) {
        st.top_up_active = false;
        st.top_up_revert_pct = None;
        st.top_up_target_pct = None;
        st.top_up_started_at_unix = None;
        st.top_up_ac_offline_since = None;
        st.state_warning = None;
        self.persist_no_top_up_locked(st);
    }

    /// Startup: resumes a top-up persisted by a previous run.
    ///
    /// The EC is only touched when it still holds the persisted target (so
    /// the raised limit is provably ours); otherwise the state is dropped and
    /// the user's cap is left alone. Unreadable state is reported via
    /// `state_warning` and kept on disk for inspection.
    fn recover_top_up_locked(&self, st: &mut State) {
        let Some(path) = self.state_path.as_deref() else {
            return;
        };
        let untrusted = |st: &mut State, why: String| {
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
        let board = self.controller.board();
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
        match self.controller.read_charge_limit() {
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
            match self.controller.set_charge_limit(revert) {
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
    fn adopt_hardware_hotkeys_locked(&self, st: &mut State) {
        if !std::mem::take(&mut st.hotkey_pending) {
            return;
        }
        match self.controller.read_cooler_boost() {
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
                }
                st.expected.cooler_boost = Some(on);
            }
            Ok(_) => {}
            Err(e) => warn!("hotkey adoption: reading Cooler Boost failed: {e}"),
        }
        if let Some(want) = st.expected.keyboard_backlight {
            match self.controller.read_keyboard_backlight() {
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
            match self.controller.read_fn_swap() {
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

    /// Read-only probe of the live EC (serialised with policy traffic).
    fn probe_hardware(&self) -> Response {
        info!("IPC: probe_hardware");
        let smbios = self.smbios();
        let _st = self.lock_state();
        match run_probe_readonly(self.controller.backend(), smbios) {
            Ok(r) => Response::ProbeReport {
                draft_toml: r.to_draft_toml(),
                markdown: r.to_markdown_report(),
                firmware: r.firmware.clone(),
                board_id: r.board_id(),
                fan_count: r.fan_count(),
            },
            Err(e) => {
                warn!("probe_hardware failed: {e}");
                ec_error_response(&e)
            }
        }
    }

    /// Writes `curve` to the GPU fan bank. A read-back mismatch is not an
    /// error here: it counts a strike (see [`Self::record_gpu_mismatch`]) and
    /// the write is retried on the next tick. Other errors propagate.
    fn write_gpu_curve_locked(
        &self,
        st: &mut State,
        curve: &FanCurve,
        ops: &mut Vec<RegisterVerification>,
    ) -> Result<(), EcError> {
        match self.controller.apply_gpu_fan_curve(curve) {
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
    fn record_gpu_mismatch(st: &mut State, e: &EcError) {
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

    /// One policy step: sample, decide, write what changed (or drifted),
    /// record the intended state. Returns the write receipt and decision.
    fn tick_locked(
        &self,
        st: &mut State,
    ) -> Result<(VerificationReceipt, PolicyDecision), EcError> {
        let os = st.sensors.sample();
        st.last_os = os;
        self.check_top_up_locked(st, os);
        self.maybe_trigger_scheduled_top_up_locked(st, os);
        self.adopt_hardware_hotkeys_locked(st);
        let lid_open = st.presence.lid_open();
        self.update_kbd_auto_dim_locked(st, os.ac_online, lid_open);
        let low_load = st.engine.config().low_load_cpu_pct;
        st.presence.set_ac_online(os.ac_online);
        st.presence.set_cpu_idle(os.cpu_util_pct < low_load);

        let mut telem = self.controller.read_telemetry_ec(
            os.ac_online,
            os.battery_pct,
            os.charge_rate_mw,
            os.cpu_util_pct,
        )?;
        apply_battery_health(&mut telem, os.battery_health);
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
        };
        let d = st.engine.tick(self.now(), &signals);

        let resumed = st.presence.take_resume_reapply();
        if resumed {
            info!("resume / S0ix exit: re-applying full EC state");
        }
        let mut reapply = resumed || std::mem::take(&mut st.force_reapply);

        let gpu_emergency_temp_c = st.engine.config().gpu_emergency_temp_c;
        let mut active_preview: Option<FanCurve> = None;
        let mut active_gpu_preview: Option<FanCurve> = None;
        if let Some((fan, preview, deadline)) = st.preview_curve {
            let gpu_hot = fan == FanTarget::Gpu
                && telem.gpu_temp_c.is_some_and(|t| t >= gpu_emergency_temp_c);
            if Instant::now() >= deadline {
                info!(?fan, "preview curve TTL expired; restoring Auto-Mode curve");
                st.preview_curve = None;
                reapply = true;
            } else if telem.cpu_temp_c >= PREVIEW_ABORT_TEMP_C || gpu_hot || d.bag_guard {
                info!(
                    ?fan,
                    temp = telem.cpu_temp_c,
                    gpu_temp = ?telem.gpu_temp_c,
                    bag_guard = d.bag_guard,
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
        let boost_drift = telem.cooler_boost != d.cooler_boost;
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
            if d.should_write_shift || reapply || shift_drift {
                ops.push(self.controller.set_shift_mode(d.shift_mode)?);
            }
            if active_preview.is_none() && (d.should_write_curve || reapply || curve_drift) {
                ops.extend(self.controller.apply_fan_curve(&d.curve)?.operations);
            } else if active_preview.is_some() && (reapply || curve_drift) {
                ops.extend(self.controller.apply_fan_curve(&target_curve)?.operations);
            }
            Ok(())
        })();
        if result.is_ok() && st.gpu_curve_writable {
            let policy_write = active_gpu_preview.is_none() && d.should_write_gpu_curve;
            if policy_write || reapply || curve_drift || st.gpu_write_pending {
                result = self.write_gpu_curve_locked(st, &target_gpu_curve, &mut ops);
            }
        }
        if result.is_ok() && (reapply || boost_drift) {
            result = self
                .controller
                .set_cooler_boost(d.cooler_boost)
                .map(|v| ops.push(v));
        }

        st.expected.shift_mode = Some(d.shift_mode);
        st.expected.fan_mode = Some(FanMode::Advanced);
        st.expected.cooler_boost = Some(d.cooler_boost);
        st.expected.fan_curve = Some(target_curve);
        st.last_decision = Some(d.clone());
        if st.engine.config().os_power_hints_enabled {
            if let Some(hint) = &d.os_power_hint {
                if let Err(e) = st.os_power.apply(hint, os.ac_online) {
                    warn!("os_power apply failed: {e}");
                }
            }
        }
        if let Err(e) = result {
            st.force_reapply = true;
            return Err(e);
        }
        let receipt = VerificationReceipt::from_operations(ops);
        if !receipt.operations.is_empty() {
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
        let audit = self.controller.verify_expected_state(&scope)?;
        let r = merge_receipts(written, audit);
        st.last_receipt = Some(r.clone());
        Ok((r, d))
    }

    fn status(&self) -> Result<StatusSnapshot, EcError> {
        let st = self.lock_state();
        let os = st.last_os;
        let mut telemetry = self.controller.read_telemetry_ec(
            os.ac_online,
            os.battery_pct,
            os.charge_rate_mw,
            os.cpu_util_pct,
        )?;
        apply_battery_health(&mut telemetry, os.battery_health);
        let (epp, boost) = st.os_power.read_current(os.ac_online);
        telemetry.os_epp_percent = epp;
        telemetry.os_boost_mode = boost;
        let d = st.last_decision.as_ref();
        Ok(StatusSnapshot {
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
        })
    }

    /// Records a single verified preference write as the last receipt.
    fn preference_applied(
        &self,
        st: &mut State,
        v: RegisterVerification,
        note: String,
    ) -> Response {
        let r = VerificationReceipt::from_operations(vec![v]).with_note(note);
        st.last_receipt = Some(r.clone());
        Response::Applied(r)
    }

    fn apply_config(&self, new_cfg: DaemonConfig, verb: &str) -> Response {
        let path = self.config_path.display().to_string();
        let mut st = self.lock_state();
        let was_os_power = st.engine.config().os_power_hints_enabled;
        let now_os_power = new_cfg.os_power_hints_enabled;
        let changed = st.engine.config() != &new_cfg;
        st.engine.update_config(new_cfg);
        if was_os_power && !now_os_power {
            if let Err(e) = st.os_power.restore() {
                warn!("{verb}: os_power restore failed: {e}");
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
        let path = self.config_path.display().to_string();
        info!(%path, "IPC: reload_config");
        let loaded = DaemonConfig::from_path(&self.config_path)
            .and_then(|c| c.validate(self.controller.board()).map(|()| c));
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
        let path = self.config_path.display().to_string();
        info!(%path, "IPC: save_config");
        let parsed = DaemonConfig::from_toml_str(toml_str)
            .and_then(|c| c.validate(self.controller.board()).map(|()| c));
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
        if let Err(e) = std::fs::write(&self.config_path, body) {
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
        match self.controller.set_charge_limit(percent) {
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
        let Some(cl) = self.controller.board().charge_limit else {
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
        let mut st = self.lock_state();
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
    fn default_revert_pct(&self, st: &State, target: u8) -> Result<u8, EcError> {
        match self.controller.read_charge_limit() {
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
        st: &mut State,
        target: u8,
        revert: u8,
    ) -> Result<RegisterVerification, Response> {
        let previous = Self::current_top_up(st);
        let started_at_unix = state_store::now_unix_secs();
        let next = PersistedTopUp {
            target_pct: target,
            revert_pct: revert,
            started_at_unix,
        };
        if let Err(e) =
            self.persist_top_up_state(Some(next), st.last_scheduled_top_up_date.as_deref())
        {
            warn!("start top-up: {e}; charge limit unchanged");
            return Err(Response::error(
                error_codes::INTERNAL,
                format!("cannot persist top-up state ({e}); charge limit unchanged"),
            ));
        }
        st.state_warning = None;
        match self.controller.set_charge_limit(target) {
            Ok(v) => {
                st.top_up_active = true;
                st.top_up_revert_pct = Some(revert);
                st.top_up_target_pct = Some(target);
                st.top_up_started_at_unix = Some(started_at_unix);
                st.top_up_ac_offline_since = None;
                st.expected.charge_limit_pct = Some(target);
                Ok(v)
            }
            Err(e) => {
                warn!("start top-up failed: {e}");
                if let Err(re) =
                    self.persist_top_up_state(previous, st.last_scheduled_top_up_date.as_deref())
                {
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
    fn maybe_trigger_scheduled_top_up_locked(&self, st: &mut State, os: OsSample) {
        let Some(schedule) = st.engine.config().top_up_schedule.clone() else {
            return;
        };
        if !os.ac_online || st.top_up_active {
            return;
        }
        let Some(cl) = self.controller.board().charge_limit else {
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
    fn update_kbd_auto_dim_locked(&self, st: &mut State, ac_online: bool, lid_open: bool) {
        let Some(kb) = self.controller.board().keyboard_backlight else {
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
            let current = match self.controller.read_keyboard_backlight() {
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
                match self.controller.set_keyboard_backlight(target) {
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
        match self.controller.read_keyboard_backlight() {
            Ok(Some(cur)) if cur == s.written_level => {
                if cur == s.saved_level {
                    return;
                }
                match self.controller.set_keyboard_backlight(s.saved_level) {
                    Ok(_) => {
                        info!(
                            level = s.saved_level,
                            "keyboard backlight auto-dim restored"
                        );
                        st.expected.keyboard_backlight = Some(s.saved_level);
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
        if !st.top_up_active {
            return Response::Applied(
                VerificationReceipt::from_operations(vec![]).with_note("no top-up was active"),
            );
        }
        let revert = st
            .top_up_revert_pct
            .unwrap_or_else(|| Self::fallback_revert_pct(&st));
        match self.controller.set_charge_limit(revert) {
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

    fn handle(&self, req: Request) -> Response {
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
                Ok(s) => Response::Status(s),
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
                match self.controller.verify_expected_state(&st.expected) {
                    Ok(r) => Response::Verified(r),
                    Err(e) => ec_error_response(&e),
                }
            }
            Request::PushContextHint(hint) => {
                info!(source = %hint.source, budget = ?hint.budget_override, ttl = hint.ttl_secs, "IPC: context hint");
                let mut st = self.lock_state();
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
                match self.controller.set_keyboard_backlight(level) {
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
                match self.controller.set_fn_swap(swapped) {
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
            Request::ProbeHardware => self.probe_hardware(),
            Request::PreviewCurve {
                curve,
                ttl_secs,
                fan,
            } => self.preview_curve(curve, ttl_secs, fan),
            Request::GetCapabilities => {
                let gpu_curve_writable = self.lock_state().gpu_curve_writable;
                let b = self.controller.board();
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
        let board = self.controller.board();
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
        let mut st = self.lock_state();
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
        let telem = match self.controller.read_telemetry_ec(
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
            FanTarget::Cpu => self.controller.apply_fan_curve(&fan_curve),
            FanTarget::Gpu => self.controller.apply_gpu_fan_curve(&fan_curve),
        };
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
                        if let Err(e) = self.controller.set_shift_mode(shift) {
                            warn!("standby power update: failed to set shift mode: {e}");
                        } else {
                            st.expected.shift_mode = Some(shift);
                        }
                    }
                }
            } else {
                if st.in_standby {
                    st.in_standby = false;
                    st.force_reapply = true;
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
            .field("controller", &self.shared.controller)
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
        let fw = backend.read_firmware_version()?;
        let board = resolve_board(opts.boards_dir.as_deref(), &fw)?;
        let config = load_or_create_config(&opts.config_path, &board)?;
        let controller = EcController::with_config(backend, board, opts.controller_config);

        let fw = controller.check_firmware()?;
        info!(firmware = %fw, board = %controller.board().board_id, "EC firmware verified");
        controller.set_cooler_boost(false)?;
        let safe = controller.apply_fan_curve(&config.safe_fallback_curve)?;
        info!(
            writes = safe.operations.len(),
            "startup: cooler boost off, safe fallback curve applied"
        );
        // GPU fan (separate curve registers only). Firmware that ignores
        // the registers must not stop the daemon: count a strike instead.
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
        let safe = VerificationReceipt::from_operations(startup_ops);

        let default_budget: NoiseBudget = config.default_noise_budget;
        let lock_state_acl = opts.state_path.as_deref() == Some(default_state_path().as_path());
        let shared = Arc::new(Shared {
            controller,
            firmware: fw,
            config_path: opts.config_path.clone(),
            state_path: opts.state_path.clone(),
            lock_state_acl,
            top_up_unplug_debounce: opts.top_up_unplug_debounce,
            smbios: Mutex::new(opts.smbios.clone()),
            state: Mutex::new(State {
                engine: AutoModeEngine::new(config.clone()),
                presence: PresenceTracker::new(),
                sensors,
                last_os: OsSample::default(),
                last_decision: None,
                last_receipt: Some(safe.with_note("startup: safe fallback curve")),
                expected: ExpectedState {
                    shift_mode: None,
                    fan_mode: Some(FanMode::Advanced),
                    cooler_boost: Some(false),
                    fan_curve: Some(config.safe_fallback_curve),
                    gpu_fan_curve: gpu_expected,
                    // Hardware preferences are only tracked once set over IPC.
                    ..Default::default()
                },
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
                wake_pending: false,
                shutdown: false,
            }),
            wake: Condvar::new(),
            epoch: Instant::now(),
            tick_interval: opts.tick_interval,
        });

        // Resume a persisted top-up, then make the first policy decision
        // synchronously so status is populated at once (that tick also
        // starts the unplug debounce if AC is already offline).
        {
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
        let handler: RequestHandler = Arc::new(move |req| h.handle(req));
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

    /// Handles one request in-process (same path as the pipe).
    pub fn handle_request(&self, req: Request) -> Response {
        self.shared.handle(req)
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

    pub fn controller(&self) -> &EcController<B> {
        &self.shared.controller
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
        drop(st);
        let _st = self.shared.lock_state();
        let c = &self.shared.controller;
        if let Err(e) = c.set_cooler_boost(false) {
            error!("shutdown: failed to disable cooler boost: {e}");
        }
        match c.set_fan_mode(FanMode::Auto) {
            Ok(_) => info!("shutdown: EC returned to firmware fan control (auto)"),
            Err(e) => error!("shutdown: failed to restore fan mode auto: {e}"),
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
    let board = resolve_board(boards_dir, &fw)?;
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
    Ok(())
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
    fn refuses_wrong_firmware() {
        let mock = seeded_mock_backend();
        mock.set_firmware("16V5EMS1.107");
        let opts = RuntimeOptions::hermetic(
            format!(r"\\.\pipe\msi-oxide-ec-unit-fw-{}", std::process::id()),
            temp_config("fw"),
            Duration::from_secs(3600),
        );
        let r = DaemonRuntime::start(mock, Box::new(FixedSensors::default()), opts);
        assert!(matches!(
            r,
            Err(DaemonError::Ec(EcError::FirmwareMismatch { .. }))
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

    fn tick(rt: &DaemonRuntime<Arc<MockEcBackend>>) {
        let mut st = rt.shared.lock_state();
        rt.shared.tick_locked(&mut st).unwrap();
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
        m.poke(
            b.cooler_boost_reg,
            m.peek(b.cooler_boost_reg) | b.cooler_boost_mask,
        );
        m.clear_write_log();
        rt.notify_hardware_hotkey_event();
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
        m.poke(
            b.cooler_boost_reg,
            m.peek(b.cooler_boost_reg) & !b.cooler_boost_mask,
        );
        rt.notify_hardware_hotkey_event();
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
        m.poke(
            b.cooler_boost_reg,
            m.peek(b.cooler_boost_reg) & !b.cooler_boost_mask,
        );
        rt.notify_hardware_hotkey_event();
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

        m.clear_write_log();
        rt.notify_hardware_hotkey_event();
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
        rt2.controller().backend().poke(0xD3, 0x83);
        rt2.notify_hardware_hotkey_event();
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
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(rt.controller().read_fan_mode().unwrap(), FanMode::Advanced);

        // Display turns off -> daemon hands fan to EC Auto and pauses polling.
        rt.notify(PresenceEvent::DisplayOn(false));
        std::thread::sleep(Duration::from_millis(50));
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
        std::thread::sleep(Duration::from_millis(60));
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
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(rt.controller().read_fan_curve().unwrap(), preview);

        // 3. After TTL expires (1s), ticker restores Auto-Mode curve.
        std::thread::sleep(Duration::from_millis(1100));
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
        std::thread::sleep(Duration::from_millis(80));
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
        for pair in gpu_safe.encode_for_gpu_fan(&b).unwrap() {
            assert!(log.contains(&pair), "GPU safe curve write {pair:?} missing");
        }
        assert!(log.iter().any(|&(r, _)| r == b.up_threshold_regs[0]));
        let caps = capabilities(&rt);
        assert!(caps.has_gpu_fan && caps.gpu_curve_writable);
        {
            let st = rt.shared.lock_state();
            let d = st.last_decision.clone().unwrap();
            assert_eq!(st.expected.gpu_fan_curve, Some(d.gpu_curve));
            assert_eq!(st.expected.fan_curve, Some(d.curve));
            assert!(gpu_regs_hold(&rt, &d.gpu_curve));
            assert_eq!(st.gpu_write_mismatch_strikes, 0);
        }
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
        {
            let st = rt.shared.lock_state();
            let d = st.last_decision.clone().unwrap();
            assert_eq!(st.expected.gpu_fan_curve, Some(d.gpu_curve));
            assert!(gpu_regs_hold(&rt, &d.gpu_curve));
        }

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
}
