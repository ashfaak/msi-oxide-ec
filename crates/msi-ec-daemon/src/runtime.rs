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
    AutoModeEngine, BoardProfile, ControllerConfig, DaemonConfig, EcBackend, EcController, EcError,
    ExpectedState, MockEcBackend, PolicyDecision, SystemSignals,
};
use msi_ec_protocol::{
    error_codes, FanMode, NoiseBudget, OverrideDuration, OverrideSpec, PresenceState, Request,
    Response, ShiftMode, StatusSnapshot, VerificationReceipt, PIPE_NAME,
};
use tracing::{debug, error, info, warn};

use crate::pipe::{PipeServer, RequestHandler};
use crate::presence::PresenceTracker;
use crate::telemetry::{OsSample, OsSensors};

/// Default policy tick interval.
pub const DEFAULT_TICK_INTERVAL: Duration = Duration::from_secs(2);
/// Default duration for `set_shift_mode` / `set_noise_budget` without one.
pub const DEFAULT_OVERRIDE_DURATION: OverrideDuration = OverrideDuration::Indefinite;
/// Default duration for `set_cooler_boost` without one: Cooler Boost is loud,
/// so a forgotten manual "on" must not last forever.
pub const DEFAULT_COOLER_BOOST_DURATION: OverrideDuration = OverrideDuration::ForSecs(300);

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

/// Loads and validates the config at `path`. If the file does not exist, a
/// commented default is written there first (parent directories created).
pub fn load_or_create_config(path: &Path, board: &BoardProfile) -> Result<DaemonConfig, DaemonError> {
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
}

impl Default for RuntimeOptions {
    fn default() -> Self {
        Self {
            pipe_name: PIPE_NAME.to_owned(),
            config_path: default_config_path(),
            tick_interval: DEFAULT_TICK_INTERVAL,
            controller_config: ControllerConfig::HARDWARE,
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
    wake_pending: bool,
    shutdown: bool,
}

struct Shared<B: EcBackend> {
    controller: EcController<B>,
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
        _ => error_codes::BACKEND,
    };
    Response::error(code, e.to_string())
}

/// Written ops first, then audit reads for registers this tick didn't write.
fn merge_receipts(written: VerificationReceipt, audit: VerificationReceipt) -> VerificationReceipt {
    let regs: HashSet<u8> = written.operations.iter().map(|o| o.reg).collect();
    let n_written = written.operations.len();
    let mut ops = written.operations;
    ops.extend(audit.operations.into_iter().filter(|o| !regs.contains(&o.reg)));
    let n_audited = ops.len() - n_written;
    let r = VerificationReceipt::from_operations(ops);
    let mismatched = r.operations.iter().filter(|o| !o.is_ok()).count();
    let mut note = format!("wrote {n_written} register(s), audited {n_audited} more");
    if mismatched > 0 {
        note.push_str(&format!("; {mismatched} register(s) differ from expected state"));
    }
    r.with_note(note)
}

fn append_note(r: VerificationReceipt, extra: &str) -> VerificationReceipt {
    let note = match r.note.as_deref() {
        Some(n) if !n.is_empty() => format!("{n}; {extra}"),
        _ => extra.to_owned(),
    };
    VerificationReceipt { note: Some(note), ..r }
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
        if !Self::should_pause_for_standby(st) {
            return;
        }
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
        st.expected = ExpectedState {
            shift_mode: Some(shift),
            fan_mode: Some(FanMode::Auto),
            cooler_boost: Some(false),
            fan_curve: None,
        };
        st.in_standby = true;
        info!(
            ?shift,
            ac_online = os.ac_online,
            "entering standby (display off): handed fan to EC Auto and paused polling"
        );
    }

    /// One policy step: sample, decide, write what changed (or drifted),
    /// record the intended state. Returns the write receipt and decision.
    fn tick_locked(&self, st: &mut State) -> Result<(VerificationReceipt, PolicyDecision), EcError> {
        let os = st.sensors.sample();
        st.last_os = os;
        let low_load = st.engine.config().low_load_cpu_pct;
        st.presence.set_ac_online(os.ac_online);
        st.presence.set_cpu_idle(os.cpu_util_pct < low_load);

        let telem = self.controller.read_telemetry_ec(
            os.ac_online,
            os.battery_pct,
            os.charge_rate_mw,
            os.cpu_util_pct,
        )?;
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
        };
        let d = st.engine.tick(self.now(), &signals);

        let resumed = st.presence.take_resume_reapply();
        if resumed {
            info!("resume / S0ix exit: re-applying full EC state");
        }
        let reapply = resumed || std::mem::take(&mut st.force_reapply);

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
        let result: Result<(), EcError> = (|| {
            if d.should_write_shift || reapply || shift_drift {
                ops.push(self.controller.set_shift_mode(d.shift_mode)?);
            }
            if d.should_write_curve || reapply || curve_drift {
                ops.extend(self.controller.apply_fan_curve(&d.curve)?.operations);
            }
            if reapply || boost_drift {
                ops.push(self.controller.set_cooler_boost(d.cooler_boost)?);
            }
            Ok(())
        })();

        st.expected = ExpectedState {
            shift_mode: Some(d.shift_mode),
            fan_mode: Some(FanMode::Advanced),
            cooler_boost: Some(d.cooler_boost),
            fan_curve: Some(d.curve),
        };
        st.last_decision = Some(d.clone());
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
        let telemetry =
            self.controller
                .read_telemetry_ec(os.ac_online, os.battery_pct, os.charge_rate_mw, os.cpu_util_pct)?;
        let d = st.last_decision.as_ref();
        Ok(StatusSnapshot {
            telemetry,
            auto_mode_enabled: st.engine.active_override().is_none(),
            noise_budget: d.map_or(st.engine.config().default_noise_budget, |d| d.effective_budget),
            presence: st.presence.state(),
            blend_t: st.engine.blend_t(),
            active_override_remaining_secs: d.and_then(|d| d.override_remaining_secs),
            reason: d.map(|d| d.reason.clone()).unwrap_or_default(),
            last_receipt: st.last_receipt.clone(),
        })
    }

    fn handle(&self, req: Request) -> Response {
        let applied = |r: Result<(VerificationReceipt, PolicyDecision), EcError>,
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
                applied(self.apply_now(Audit::Full, |e, _| e.clear_override()), &|_| None)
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
                    st = self.wake.wait(st).unwrap_or_else(|p| p.into_inner());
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
                if !st.in_standby {
                    self.enter_standby_locked(&mut st);
                } else {
                    let os = st.sensors.sample();
                    st.last_os = os;
                    st.presence.set_ac_online(os.ac_online);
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
    /// 1. EC firmware must match the embedded MS-14C4 profile.
    /// 2. Cooler Boost off.
    /// 3. `safe_fallback_curve` applied (verified).
    pub fn start(backend: B, sensors: Box<dyn OsSensors>, opts: RuntimeOptions) -> Result<Self, DaemonError> {
        let board = BoardProfile::ms_14c4();
        let config = load_or_create_config(&opts.config_path, &board)?;
        let controller = EcController::with_config(backend, board, opts.controller_config);

        let fw = controller.check_firmware()?;
        info!(firmware = %fw, board = %controller.board().board_id, "EC firmware verified");
        controller.set_cooler_boost(false)?;
        let safe = controller.apply_fan_curve(&config.safe_fallback_curve)?;
        info!(writes = safe.operations.len(), "startup: cooler boost off, safe fallback curve applied");

        let default_budget: NoiseBudget = config.default_noise_budget;
        let shared = Arc::new(Shared {
            controller,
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
                },
                in_standby: false,
                force_reapply: false,
                wake_pending: false,
                shutdown: false,
            }),
            wake: Condvar::new(),
            epoch: Instant::now(),
            tick_interval: opts.tick_interval,
        });

        // First policy decision synchronously, so status is populated at once.
        {
            let mut st = shared.lock_state();
            match shared.tick_locked(&mut st) {
                Ok((_, d)) => info!(budget = ?default_budget, shift = ?d.shift_mode, "Auto-Mode engaged"),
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
            stopped: false,
        };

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
            PresenceEvent::ResumeAutomatic => st.presence.on_resume_automatic(),
        }
        self.shared.wake(&mut st);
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
        let opts = RuntimeOptions {
            pipe_name: format!(r"\\.\pipe\msi-oxide-ec-unit-{tag}-{}", std::process::id()),
            config_path: temp_config(tag),
            tick_interval: Duration::from_secs(3600),
            controller_config: ControllerConfig::IMMEDIATE,
        };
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
        assert!(matches!(load_or_create_config(&p, &board), Err(DaemonError::Config { .. })));
        std::fs::write(&p, "nonsense_key = 1\n").unwrap();
        assert!(load_or_create_config(&p, &board).is_err());
    }

    #[test]
    fn refuses_wrong_firmware() {
        let mock = seeded_mock_backend();
        mock.set_firmware("16V5EMS1.107");
        let opts = RuntimeOptions {
            pipe_name: format!(r"\\.\pipe\msi-oxide-ec-unit-fw-{}", std::process::id()),
            config_path: temp_config("fw"),
            tick_interval: Duration::from_secs(3600),
            controller_config: ControllerConfig::IMMEDIATE,
        };
        let r = DaemonRuntime::start(mock, Box::new(FixedSensors::default()), opts);
        assert!(matches!(r, Err(DaemonError::Ec(EcError::FirmwareMismatch { .. }))));
    }

    #[test]
    fn startup_and_shutdown_sequences() {
        let mock = Arc::new(seeded_mock_backend());
        let b = BoardProfile::ms_14c4();
        mock.poke(b.cooler_boost_reg, b.cooler_boost_mask | 0x02);
        let opts = RuntimeOptions {
            pipe_name: format!(r"\\.\pipe\msi-oxide-ec-unit-seq-{}", std::process::id()),
            config_path: temp_config("seq"),
            tick_interval: Duration::from_secs(3600),
            controller_config: ControllerConfig::IMMEDIATE,
        };
        let mut rt = DaemonRuntime::start(Arc::clone(&mock), Box::new(FixedSensors::default()), opts).unwrap();
        // Cooler boost off first (RMW preserved bit 1), then the safe curve.
        let log = mock.write_log();
        assert_eq!(log[0], (b.cooler_boost_reg, 0x02));
        assert_eq!(log[1], (b.fan_mode_reg, b.fan_modes.advanced));
        assert_eq!(log[2].0, b.up_threshold_regs[0]);
        assert_eq!(log[2].1, DaemonConfig::default().safe_fallback_curve.up_thresholds[0]);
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
        assert!(r.operations.iter().any(|o| o.reg == b.shift_mode_reg && o.expected == b.shift_modes.silent));
        assert_eq!(rt.controller().read_shift_mode().unwrap(), ShiftMode::Silent);

        let Response::Status(s) = rt.handle_request(Request::GetStatus) else { panic!() };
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
        let Response::Status(s) = rt.handle_request(Request::GetStatus) else { panic!() };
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

        let Response::Verified(v) = rt.handle_request(Request::VerifyState) else { panic!() };
        assert!(v.verified, "{v:?}");

        // Tamper with the EC: verify_state reports it without writing.
        let writes = rt.controller().backend().write_log().len();
        rt.controller().backend().poke(b.shift_mode_reg, b.shift_modes.high_performance);
        let Response::Verified(v) = rt.handle_request(Request::VerifyState) else { panic!() };
        assert!(!v.verified);
        assert_eq!(rt.controller().backend().write_log().len(), writes);

        // Auto mode clears the override and corrects the drift.
        let Response::Applied(r) = rt.handle_request(Request::SetAutoMode) else { panic!() };
        assert!(r.verified, "{r:?}");
        assert!(!rt.controller().read_cooler_boost().unwrap());
        let Response::Status(s) = rt.handle_request(Request::GetStatus) else { panic!() };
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
        rt.controller().backend().set_sticky_bits(b.shift_mode_reg, 0xFF, b.shift_modes.balanced);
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
        rt.controller().backend().poke(b.fan_mode_reg, b.fan_modes.auto);
        rt.controller().backend().clear_write_log();
        rt.notify(PresenceEvent::DisplayOn(false));
        rt.notify(PresenceEvent::DisplayOn(true));
        // Run the pending tick synchronously via an IPC command.
        let Response::Applied(_) = rt.handle_request(Request::SetAutoMode) else { panic!() };
        let log = rt.controller().backend().write_log();
        assert!(log.iter().any(|&(r, v)| r == b.fan_mode_reg && v == b.fan_modes.advanced));
        assert!(log.iter().any(|&(r, _)| r == b.shift_mode_reg));
        assert!(log.iter().any(|&(r, _)| r == b.cooler_boost_reg));
    }

    #[test]
    fn standby_pauses_polling_and_hands_fan_to_ec_auto() {
        let mock = seeded_mock_backend();
        let opts = RuntimeOptions {
            pipe_name: format!(r"\\.\pipe\msi-oxide-ec-test-standby-{}", std::process::id()),
            config_path: temp_config("standby"),
            tick_interval: Duration::from_millis(20),
            controller_config: ControllerConfig::IMMEDIATE,
        };
        let rt = DaemonRuntime::start(mock, Box::new(FixedSensors::default()), opts).unwrap();
        // Wait for at least one active tick to set Advanced mode.
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(rt.controller().read_fan_mode().unwrap(), FanMode::Advanced);

        // Display turns off -> daemon hands fan to EC Auto and pauses polling.
        rt.notify(PresenceEvent::DisplayOn(false));
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(rt.controller().read_fan_mode().unwrap(), FanMode::Auto);
        assert_eq!(rt.controller().read_shift_mode().unwrap(), ShiftMode::Silent);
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
}
