//! End-to-end: the real compiled `msi-ec` binary talking to an in-process
//! `DaemonRuntime<MockEcBackend>` over a unique, real Win32 Named Pipe.
#![cfg(windows)]

use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use msi_ec_core::{BoardProfile, ControllerConfig, MockEcBackend};
use msi_ec_daemon::runtime::{seeded_mock_backend, DaemonRuntime, RuntimeOptions};
use msi_ec_daemon::telemetry::{FixedSensors, OsSample};
use msi_ec_protocol::{decode_line, NoiseBudget, Response, ShiftMode, StatusSnapshot, PROTOCOL_VERSION};

const BIN: &str = env!("CARGO_BIN_EXE_msi-ec");
/// Per-invocation watchdog so a hung CLI fails the test instead of hanging it.
const CLI_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug)]
struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Out {
    fn ok(self) -> Self {
        assert_eq!(self.code, 0, "expected success:\n{self:#?}");
        self
    }

    fn failed_with(self, code: i32) -> Self {
        assert_eq!(self.code, code, "expected exit {code}:\n{self:#?}");
        self
    }

    fn has(self, needle: &str) -> Self {
        assert!(self.stdout.contains(needle), "stdout missing {needle:?}:\n{self:#?}");
        self
    }

    fn err_has(self, needle: &str) -> Self {
        assert!(self.stderr.contains(needle), "stderr missing {needle:?}:\n{self:#?}");
        self
    }

    /// Exactly one JSON line on stdout, decoded.
    fn json(&self) -> Response {
        let lines: Vec<&str> = self.stdout.lines().collect();
        assert_eq!(lines.len(), 1, "expected one JSON line:\n{self:#?}");
        decode_line(lines[0]).unwrap_or_else(|e| panic!("bad JSON ({e}):\n{self:#?}"))
    }
}

/// Runs `msi-ec --pipe <pipe> <args...>`.
fn msi_ec(pipe: &str, args: &[&str]) -> Out {
    let mut cmd = Command::new(BIN);
    cmd.arg("--pipe")
        .arg(pipe)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(cmd.output());
    });
    let out = rx
        .recv_timeout(CLI_TIMEOUT)
        .unwrap_or_else(|_| panic!("msi-ec {args:?} did not finish within {CLI_TIMEOUT:?}"))
        .expect("spawn msi-ec");
    Out {
        code: out.status.code().expect("exit code"),
        stdout: String::from_utf8(out.stdout).expect("utf-8 stdout"),
        stderr: String::from_utf8(out.stderr).expect("utf-8 stderr"),
    }
}

fn status(pipe: &str) -> StatusSnapshot {
    match msi_ec(pipe, &["status", "--json"]).ok().json() {
        Response::Status(s) => s,
        other => panic!("expected status, got {other:?}"),
    }
}

fn unique_pipe(tag: &str) -> String {
    format!(r"\\.\pipe\msi-oxide-ec-cli-e2e-{}-{tag}", std::process::id())
}

fn start_daemon(tag: &str) -> (DaemonRuntime<Arc<MockEcBackend>>, Arc<MockEcBackend>, String) {
    let pipe = unique_pipe(tag);
    let config_path = std::env::temp_dir()
        .join(format!("msi-oxide-ec-cli-e2e-{}-{tag}", std::process::id()))
        .join("config.toml");
    let _ = std::fs::remove_file(&config_path);
    let mock = Arc::new(seeded_mock_backend());
    let sensors = FixedSensors(OsSample {
        ac_online: true,
        battery_pct: 90,
        charge_rate_mw: 1_000,
        cpu_util_pct: 12.0,
    });
    let opts = RuntimeOptions {
        pipe_name: pipe.clone(),
        config_path,
        // Long tick: nothing but our own requests touches the EC, so the
        // register-poking assertions below are race-free.
        tick_interval: Duration::from_secs(600),
        controller_config: ControllerConfig::IMMEDIATE,
    };
    let rt = DaemonRuntime::start(Arc::clone(&mock), Box::new(sensors), opts).expect("daemon starts");
    (rt, mock, pipe)
}

#[test]
fn full_cli_session_against_mock_daemon() {
    let (mut rt, mock, pipe) = start_daemon("session");
    let b = BoardProfile::ms_14c4();
    let boost_on = || mock.peek(b.cooler_boost_reg) & b.cooler_boost_mask != 0;

    // --- ping -------------------------------------------------------------
    msi_ec(&pipe, &["ping"])
        .ok()
        .has("pong")
        .has(&format!("v{PROTOCOL_VERSION}"))
        .has(&pipe);
    assert_eq!(msi_ec(&pipe, &["--json", "ping"]).ok().json(), Response::pong());

    // --- status -----------------------------------------------------------
    msi_ec(&pipe, &["status"])
        .ok()
        .has("Firmware      14C4EMS1.116")
        .has("CPU Temp      48 °C")
        .has("Fan           30%")
        .has("Shift         Balanced")
        .has("Fan Mode")
        .has("Cooler Boost  off")
        .has("Power         AC  |  battery 90%  |  charging +1.00 W")
        .has("CPU Util      12.0%")
        .has("Presence")
        .has("Budget")
        .has("Blend t")
        .has("Control       Auto-Mode")
        .has("Override      none")
        .has("Reason")
        .has("Last Receipt");
    let s = status(&pipe);
    assert_eq!(s.telemetry.firmware, "14C4EMS1.116");
    assert!(s.auto_mode_enabled);
    assert_eq!(s.telemetry.battery_pct, 90);

    // --- mode silent --for 30m ---------------------------------------------
    msi_ec(&pipe, &["mode", "silent", "--for", "30m"])
        .ok()
        .has("Shift mode -> Silent for 30m: VERIFIED")
        .has("Reg   Before  Expected  Actual  Retries")
        .has(&format!("0x{:02X}", b.shift_mode_reg));
    assert_eq!(mock.peek(b.shift_mode_reg), b.shift_modes.silent);
    let s = status(&pipe);
    assert_eq!(s.telemetry.shift_mode, ShiftMode::Silent);
    assert!(!s.auto_mode_enabled);
    let left = s.active_override_remaining_secs.expect("override TTL");
    assert!((1_700..=1_800).contains(&left), "TTL {left}");
    msi_ec(&pipe, &["status"]).ok().has("Control       Manual override").has("remaining");

    // --- budget uncapped --until-idle --------------------------------------
    msi_ec(&pipe, &["budget", "uncapped", "--until-idle"])
        .ok()
        .has("Noise budget -> Uncapped until idle: VERIFIED");
    let s = status(&pipe);
    assert_eq!(s.noise_budget, NoiseBudget::Uncapped);
    // Merged override: the shift mode is still held.
    assert_eq!(s.telemetry.shift_mode, ShiftMode::Silent);

    // --- boost on / toggle --------------------------------------------------
    msi_ec(&pipe, &["boost", "on"]).ok().has("Cooler boost -> ON: VERIFIED");
    assert!(boost_on());
    assert!(status(&pipe).telemetry.cooler_boost);

    msi_ec(&pipe, &["boost", "toggle"])
        .ok()
        .has("Cooler boost -> off (toggled from ON): VERIFIED");
    assert!(!boost_on());

    msi_ec(&pipe, &["boost", "toggle", "--for", "5m"])
        .ok()
        .has("Cooler boost -> ON for 5m (toggled from off): VERIFIED");
    assert!(boost_on());
    msi_ec(&pipe, &["boost", "off"]).ok();
    assert!(!boost_on());

    // --- verify -------------------------------------------------------------
    msi_ec(&pipe, &["verify"])
        .ok()
        .has("EC state: VERIFIED")
        .has("Register  Expected  Actual  Status")
        .has(&format!("0x{:02X}", b.shift_mode_reg));
    match msi_ec(&pipe, &["--json", "verify"]).ok().json() {
        Response::Verified(r) => assert!(r.verified && !r.operations.is_empty(), "{r:?}"),
        other => panic!("{other:?}"),
    }

    // Something else changes the EC behind the daemon's back: verify must
    // report the mismatch and exit non-zero.
    mock.poke(b.shift_mode_reg, b.shift_modes.balanced);
    msi_ec(&pipe, &["verify"])
        .failed_with(1)
        .has("UNVERIFIED")
        .has("MISMATCH")
        .err_has("do not match");
    match msi_ec(&pipe, &["--json", "verify"]).failed_with(1).json() {
        Response::Verified(r) => assert!(!r.verified),
        other => panic!("{other:?}"),
    }
    mock.poke(b.shift_mode_reg, b.shift_modes.silent);
    msi_ec(&pipe, &["verify"]).ok();

    // A write the EC silently drops: never verified, so non-zero exit.
    mock.drop_next_writes(b.shift_mode_reg, 1_000);
    let out = msi_ec(&pipe, &["mode", "high-perf"]).failed_with(1);
    assert!(
        out.stdout.contains("UNVERIFIED") || out.stderr.contains("error"),
        "{out:#?}"
    );
    mock.drop_next_writes(b.shift_mode_reg, 0);

    // --- --json on a write --------------------------------------------------
    match msi_ec(&pipe, &["mode", "balanced", "--json"]).ok().json() {
        Response::Applied(r) => assert!(r.verified, "{r:?}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(mock.peek(b.shift_mode_reg), b.shift_modes.balanced);

    // --- hint ---------------------------------------------------------------
    msi_ec(&pipe, &["hint", "--source", "test", "--budget", "quiet", "--ttl", "60"])
        .ok()
        .has("hint accepted: source=test, budget=Quiet, ttl=1m");
    assert_eq!(
        msi_ec(&pipe, &["--json", "hint", "--source", "test", "--budget", "quiet", "--ttl", "60"])
            .ok()
            .json(),
        Response::HintAccepted
    );

    // --- mode auto ----------------------------------------------------------
    msi_ec(&pipe, &["mode", "auto"]).ok().has("Auto-Mode restored: VERIFIED");
    let s = status(&pipe);
    assert!(s.auto_mode_enabled);
    assert_eq!(s.active_override_remaining_secs, None);
    assert!(!s.telemetry.cooler_boost);

    // --- usage errors never reach the daemon --------------------------------
    msi_ec(&pipe, &["mode", "auto", "--for", "5m"])
        .failed_with(2)
        .err_has("mode auto");
    msi_ec(&pipe, &["mode", "silent", "--for", "0"]).failed_with(2).err_has("greater than zero");
    msi_ec(&pipe, &["mode", "turbo"]).failed_with(2);
    msi_ec(&pipe, &["budget", "quiet", "--for", "1m", "--until-idle"]).failed_with(2);

    rt.shutdown();

    // Daemon gone: friendly error, exit 3.
    msi_ec(&pipe, &["status"])
        .failed_with(3)
        .err_has("not running")
        .err_has(&pipe)
        .err_has("msi-ec-daemon");
}

#[test]
fn unreachable_daemon_and_bad_pipe_name() {
    let pipe = unique_pipe("nobody-home");

    msi_ec(&pipe, &["ping"])
        .failed_with(3)
        .err_has("not running")
        .err_has(&pipe)
        .err_has("msi-ec-daemon");

    // --json: machine-readable error on stdout, still exit 3.
    let out = msi_ec(&pipe, &["--json", "status"]).failed_with(3);
    match out.json() {
        Response::Error(e) => {
            assert_eq!(e.code, "daemon_not_running");
            assert!(e.message.contains(&pipe), "{e:?}");
        }
        other => panic!("{other:?}"),
    }

    // Default pipe name is the protocol's.
    let help = Command::new(BIN).arg("--help").output().unwrap();
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains(r"\\.\pipe\msi-oxide-ec"));

    // Not a local pipe path: rejected before any I/O.
    msi_ec(r"C:\Windows\win.ini", &["ping"]).failed_with(2).err_has("invalid pipe name");
    msi_ec(r"\\otherhost\pipe\msi-oxide-ec", &["ping"]).failed_with(2);
}
