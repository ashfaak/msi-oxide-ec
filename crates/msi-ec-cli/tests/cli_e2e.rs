//! End-to-end: the real compiled `msi-ec` binary talking to an in-process
//! `DaemonRuntime<MockEcBackend>` over a unique, real Win32 Named Pipe.
#![cfg(windows)]

use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use msi_ec_core::{BoardProfile, MockEcBackend};
use msi_ec_daemon::runtime::{seeded_mock_backend, DaemonRuntime, RuntimeOptions};
use msi_ec_daemon::telemetry::{FixedSensors, OsSample};
use msi_ec_protocol::{
    decode_line, error_codes, NoiseBudget, OptionalFeature, Request, Response, RpmFormulaWire,
    ShiftMode, StatusSnapshot, PROTOCOL_VERSION,
};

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
        assert!(
            self.stdout.contains(needle),
            "stdout missing {needle:?}:\n{self:#?}"
        );
        self
    }

    fn err_has(self, needle: &str) -> Self {
        assert!(
            self.stderr.contains(needle),
            "stderr missing {needle:?}:\n{self:#?}"
        );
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
    format!(
        r"\\.\pipe\msi-oxide-ec-cli-e2e-{}-{tag}",
        std::process::id()
    )
}

fn config_path(tag: &str) -> std::path::PathBuf {
    std::env::temp_dir()
        .join(format!("msi-oxide-ec-cli-e2e-{}-{tag}", std::process::id()))
        .join("config.toml")
}

fn start_daemon(
    tag: &str,
) -> (
    DaemonRuntime<Arc<MockEcBackend>>,
    Arc<MockEcBackend>,
    String,
) {
    let pipe = unique_pipe(tag);
    let config_path = config_path(tag);
    let _ = std::fs::remove_file(&config_path);
    let mock = Arc::new(seeded_mock_backend());
    let sensors = FixedSensors(OsSample {
        ac_online: true,
        battery_pct: 90,
        charge_rate_mw: 1_000,
        cpu_util_pct: 12.0,
        battery_health: Default::default(),
        cpu_freq_mhz: None,
        cpu_perf_pct: None,
        thermal_zone_temp_c: None,
    });
    // Long tick: nothing but our own requests touches the EC, so the
    // register-poking assertions below are race-free.
    let opts = RuntimeOptions::hermetic(pipe.clone(), config_path, Duration::from_secs(600));
    let rt =
        DaemonRuntime::start(Arc::clone(&mock), Box::new(sensors), opts).expect("daemon starts");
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
    assert_eq!(
        msi_ec(&pipe, &["--json", "ping"]).ok().json(),
        Response::pong()
    );

    // --- status -----------------------------------------------------------
    msi_ec(&pipe, &["status"])
        .ok()
        .has("Firmware      14C4EMS1.116")
        .has("CPU Temp      48 °C")
        .has("Fan           30%")
        .has("Shift         Balanced")
        .has("Fan Mode")
        .has("Cooler Boost  off")
        .has("Charge Limit  60%")
        .has("Kbd Backlight 0 (off)")
        .has("Win/Fn Swap   off")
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
    msi_ec(&pipe, &["status"])
        .ok()
        .has("Control       Manual override")
        .has("remaining");

    // --- budget uncapped --until-idle --------------------------------------
    msi_ec(&pipe, &["budget", "uncapped", "--until-idle"])
        .ok()
        .has("Noise budget -> Uncapped until idle: VERIFIED");
    let s = status(&pipe);
    assert_eq!(s.noise_budget, NoiseBudget::Uncapped);
    // Merged override: the shift mode is still held.
    assert_eq!(s.telemetry.shift_mode, ShiftMode::Silent);

    // --- boost on / toggle --------------------------------------------------
    msi_ec(&pipe, &["boost", "on"])
        .ok()
        .has("Cooler boost -> ON: VERIFIED");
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
    msi_ec(
        &pipe,
        &[
            "hint", "--source", "test", "--budget", "quiet", "--ttl", "60",
        ],
    )
    .ok()
    .has("hint accepted: source=test, budget=Quiet, ttl=1m");
    assert_eq!(
        msi_ec(
            &pipe,
            &["--json", "hint", "--source", "test", "--budget", "quiet", "--ttl", "60"]
        )
        .ok()
        .json(),
        Response::HintAccepted
    );

    // --- mode auto ----------------------------------------------------------
    msi_ec(&pipe, &["mode", "auto"])
        .ok()
        .has("Auto-Mode restored: VERIFIED");
    let s = status(&pipe);
    assert!(s.auto_mode_enabled);
    assert_eq!(s.active_override_remaining_secs, None);
    assert!(!s.telemetry.cooler_boost);

    // --- usage errors never reach the daemon --------------------------------
    msi_ec(&pipe, &["mode", "auto", "--for", "5m"])
        .failed_with(2)
        .err_has("mode auto");
    msi_ec(&pipe, &["mode", "silent", "--for", "0"])
        .failed_with(2)
        .err_has("greater than zero");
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
fn hardware_preferences_and_top_up() {
    let (mut rt, mock, pipe) = start_daemon("prefs");
    let b = BoardProfile::ms_14c4();
    let (cl, kb, fs) = (
        b.charge_limit.unwrap(),
        b.keyboard_backlight.unwrap(),
        b.fn_swap.unwrap(),
    );

    // --- charge-limit -------------------------------------------------------
    msi_ec(&pipe, &["charge-limit", "80"])
        .ok()
        .has("Charge limit -> 80%: VERIFIED")
        .has("0xD7  0xBC    0xD0      0xD0");
    assert_eq!(mock.peek(cl.reg), cl.encode(80));
    assert_eq!(status(&pipe).telemetry.charge_limit_pct, Some(80));
    // Out of range: usage error, never sent.
    msi_ec(&pipe, &["charge-limit", "40"]).failed_with(2);
    msi_ec(&pipe, &["charge-limit", "80", "--revert", "60"])
        .failed_with(2)
        .err_has("--revert");
    assert_eq!(mock.peek(cl.reg), cl.encode(80));

    // --- top-up ---------------------------------------------------------------
    msi_ec(&pipe, &["charge-limit", "top-up"])
        .ok()
        .has("Charge limit top-up -> 100%: VERIFIED")
        .has("auto-reverts to 80%");
    assert_eq!(mock.peek(cl.reg), cl.encode(100));
    msi_ec(&pipe, &["status"])
        .ok()
        .has("Charge Limit  100%  (top-up -> 80%)");
    let s = status(&pipe);
    assert!(s.top_up_active);
    assert_eq!(s.top_up_revert_pct, Some(80));
    msi_ec(&pipe, &["charge-limit", "cancel-top-up"])
        .ok()
        .has("Charge limit top-up cancelled: VERIFIED")
        .has("restored to 80%");
    assert_eq!(mock.peek(cl.reg), cl.encode(80));
    assert!(!status(&pipe).top_up_active);

    msi_ec(&pipe, &["charge-limit", "top-up", "--revert", "60"])
        .ok()
        .has("(then 60%)")
        .has("auto-reverts to 60%");
    match msi_ec(&pipe, &["--json", "status"]).ok().json() {
        Response::Status(s) => assert_eq!((s.top_up_active, s.top_up_revert_pct), (true, Some(60))),
        other => panic!("{other:?}"),
    }
    // A plain limit cancels the top-up.
    msi_ec(&pipe, &["charge-limit", "70"])
        .ok()
        .has("top-up cancelled");
    assert!(!status(&pipe).top_up_active);
    assert_eq!(mock.peek(cl.reg), cl.encode(70));

    // --- kbd ------------------------------------------------------------------
    msi_ec(&pipe, &["kbd", "high"])
        .ok()
        .has("Keyboard backlight -> 3 (high): VERIFIED");
    assert_eq!(mock.peek(kb.reg), kb.encode(3));
    msi_ec(&pipe, &["kbd", "1"]).ok();
    assert_eq!(mock.peek(kb.reg), kb.encode(1));
    msi_ec(&pipe, &["status"]).ok().has("Kbd Backlight 1 (low)");
    msi_ec(&pipe, &["kbd", "off"]).ok();
    assert_eq!(mock.peek(kb.reg), kb.encode(0));
    msi_ec(&pipe, &["kbd", "4"]).failed_with(2);

    // --- fn-swap --------------------------------------------------------------
    mock.poke(fs.reg, 0x41); // unrelated bits must survive
    msi_ec(&pipe, &["fn-swap", "on"])
        .ok()
        .has("Win/Fn swap -> ON: VERIFIED");
    assert_eq!(mock.peek(fs.reg), 0x51);
    msi_ec(&pipe, &["fn-swap", "toggle"])
        .ok()
        .has("Win/Fn swap -> off (toggled from ON): VERIFIED");
    assert_eq!(mock.peek(fs.reg), 0x41);
    msi_ec(&pipe, &["fn-swap", "toggle"])
        .ok()
        .has("(toggled from off)");
    assert_eq!(status(&pipe).telemetry.fn_swapped, Some(true));
    msi_ec(&pipe, &["status"]).ok().has("Win/Fn Swap   ON");

    // --- verify covers the tracked preferences --------------------------------
    let out = msi_ec(&pipe, &["verify"]).ok();
    for reg in [cl.reg, kb.reg, fs.reg] {
        assert!(out.stdout.contains(&format!("0x{reg:02X}")), "{out:#?}");
    }
    mock.poke(kb.reg, kb.encode(2));
    msi_ec(&pipe, &["verify"]).failed_with(1).has("MISMATCH");
    mock.poke(kb.reg, kb.encode(0));

    // Shutdown leaves the persistent preferences exactly as set.
    rt.shutdown();
    assert_eq!(
        (mock.peek(cl.reg), mock.peek(kb.reg), mock.peek(fs.reg)),
        (cl.encode(70), kb.encode(0), 0x51)
    );
}

#[test]
fn reload_applies_valid_config_and_rolls_back_invalid() {
    let (_rt, _mock, pipe) = start_daemon("reload");
    let path = config_path("reload");
    assert_eq!(status(&pipe).noise_budget, NoiseBudget::Balanced);

    std::fs::write(&path, "default_noise_budget = \"quiet\"\n").unwrap();
    msi_ec(&pipe, &["reload"])
        .ok()
        .has("config reloaded: reloaded")
        .has("applied immediately");
    assert_eq!(status(&pipe).noise_budget, NoiseBudget::Quiet);
    match msi_ec(&pipe, &["--json", "reload"]).ok().json() {
        Response::ConfigReloaded { note } => assert!(note.unwrap().contains("no changes")),
        other => panic!("{other:?}"),
    }

    // Invalid TOML: error, exit 1, running config untouched.
    std::fs::write(&path, "default_noise_budget = [\n").unwrap();
    msi_ec(&pipe, &["reload"])
        .failed_with(1)
        .err_has("invalid_config")
        .err_has("running config unchanged");
    assert_eq!(status(&pipe).noise_budget, NoiseBudget::Quiet);

    // Valid TOML that fails validation: same.
    std::fs::write(
        &path,
        "default_noise_budget = \"uncapped\"\nslew_up_per_min = 0.0\n",
    )
    .unwrap();
    match msi_ec(&pipe, &["--json", "reload"]).failed_with(1).json() {
        Response::Error(e) => {
            assert_eq!(e.code, "invalid_config");
            assert!(e.message.contains("slew_up_per_min"), "{e:?}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(status(&pipe).noise_budget, NoiseBudget::Quiet);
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
    msi_ec(r"C:\Windows\win.ini", &["ping"])
        .failed_with(2)
        .err_has("invalid pipe name");
    msi_ec(r"\\otherhost\pipe\msi-oxide-ec", &["ping"]).failed_with(2);
}

#[test]
fn probe_and_tune_dry_run_against_mock_daemon() {
    let (mut rt, _mock, pipe) = start_daemon("probe-tune");

    msi_ec(&pipe, &["probe"])
        .ok()
        .has("board_id = \"MS-14C4\"")
        .has("down_threshold_mode = \"offset\"")
        .has("[charge_limit]");

    msi_ec(&pipe, &["tune", "--dry-run"])
        .ok()
        .has("Acoustic calibration summary")
        .has("quiet_max_rpm")
        .has("[quiet_anchor]")
        .has("[max_anchor]");

    rt.shutdown();
}

#[test]
fn doctor_and_record_against_mock_daemon() {
    let (mut rt, _mock, pipe) = start_daemon("doctor-record");
    let tmp_dir = std::env::temp_dir().join(format!("msi-ec-e2e-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&tmp_dir);

    let bundle_path = tmp_dir.join("bundle.md");
    let doc_out = msi_ec(
        &pipe,
        &[
            "--json",
            "doctor",
            "--bundle",
            bundle_path.to_str().unwrap(),
        ],
    )
    .ok();
    let doc_json: serde_json::Value = serde_json::from_str(doc_out.stdout.trim()).unwrap();
    assert!(doc_json.get("checks").and_then(|c| c.as_array()).is_some());
    let bundle_text = std::fs::read_to_string(&bundle_path).unwrap();
    assert!(bundle_text.contains("# msi-oxide-ec Diagnostic Report"));
    assert!(bundle_text.contains("`ec_verify`"));

    let csv_path = tmp_dir.join("rec.csv");
    msi_ec(
        &pipe,
        &[
            "record",
            "--out",
            csv_path.to_str().unwrap(),
            "--count",
            "2",
            "--interval",
            "1",
        ],
    )
    .ok()
    .has("Recorded 2 samples");
    let csv_lines: Vec<String> = std::fs::read_to_string(&csv_path)
        .unwrap()
        .lines()
        .map(ToOwned::to_owned)
        .collect();
    assert_eq!(csv_lines.len(), 3);
    assert!(csv_lines[0].starts_with("timestamp_unix,cpu_temp_c"));

    let jsonl_path = tmp_dir.join("rec.jsonl");
    msi_ec(
        &pipe,
        &[
            "record",
            "--out",
            jsonl_path.to_str().unwrap(),
            "--count",
            "2",
            "--interval",
            "1",
        ],
    )
    .ok()
    .has("Recorded 2 samples");
    let jsonl_lines: Vec<String> = std::fs::read_to_string(&jsonl_path)
        .unwrap()
        .lines()
        .map(ToOwned::to_owned)
        .collect();
    assert_eq!(jsonl_lines.len(), 2);
    let parsed: serde_json::Value = serde_json::from_str(&jsonl_lines[0]).unwrap();
    assert!(parsed.get("cpu_temp_c").is_some());

    let _ = std::fs::remove_dir_all(&tmp_dir);

    // Custom target top-up: 95% (mock battery is at 90%) then revert to 60%.
    msi_ec(&pipe, &["charge-limit", "60"]).ok();
    msi_ec(&pipe, &["charge-limit", "top-up", "95"])
        .ok()
        .has("Charge limit top-up -> 95%");
    let st_top = status(&pipe);
    assert!(st_top.top_up_active);
    assert_eq!(st_top.top_up_target_pct, Some(95));
    assert_eq!(st_top.top_up_revert_pct, Some(60));
    assert_eq!(st_top.telemetry.charge_limit_pct, Some(95));
    msi_ec(&pipe, &["charge-limit", "cancel-top-up"]).ok();

    rt.shutdown();
}

fn start_standby_daemon(
    tag: &str,
) -> (
    DaemonRuntime<Arc<MockEcBackend>>,
    Arc<MockEcBackend>,
    String,
    std::path::PathBuf,
) {
    let pipe = unique_pipe(tag);
    let root =
        std::env::temp_dir().join(format!("msi-oxide-ec-cli-e2e-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let boards_dir = root.join("boards");
    std::fs::create_dir_all(&boards_dir).unwrap();
    let cfg_path = root.join("config.toml");

    let mock = Arc::new(seeded_mock_backend());
    mock.set_firmware("16V5EMS1.107");
    let sensors = FixedSensors(OsSample {
        ac_online: true,
        battery_pct: 90,
        charge_rate_mw: 1_000,
        cpu_util_pct: 12.0,
        battery_health: Default::default(),
        cpu_freq_mhz: None,
        cpu_perf_pct: None,
        thermal_zone_temp_c: None,
    });
    let mut opts = RuntimeOptions::hermetic(pipe.clone(), cfg_path, Duration::from_secs(600));
    opts.boards_dir = Some(boards_dir);
    if let Some(s) = opts.smbios.as_mut() {
        s.board_id = "MS-16V5".into();
        s.model = "Vector GP68HX".into();
    }
    let rt =
        DaemonRuntime::start(Arc::clone(&mock), Box::new(sensors), opts).expect("daemon starts");
    (rt, mock, pipe, root)
}

#[test]
fn standby_mode_cli_e2e() {
    let (mut rt, mock, pipe, root) = start_standby_daemon("standby");

    // status (human + --json)
    msi_ec(&pipe, &["status"])
        .ok()
        .has("Standby Mode")
        .has("Known Prefixes ");
    assert!(matches!(
        msi_ec(&pipe, &["--json", "status"]).ok().json(),
        Response::Standby(_)
    ));

    // doctor returns WARN + exit 0
    msi_ec(&pipe, &["doctor"]).ok().has("[WARN]");

    // onboard --export-only writes redacted bundle with zero EC writes
    let bundle_path = root.join("export-bundle.md");
    mock.clear_write_log();
    msi_ec(
        &pipe,
        &[
            "onboard",
            "--export-only",
            "--bundle",
            bundle_path.to_str().unwrap(),
            "--non-interactive",
        ],
    )
    .ok();
    assert!(mock.write_log().is_empty(), "export-only must not write EC");
    let bundle_text = std::fs::read_to_string(&bundle_path).unwrap();
    assert!(bundle_text.contains("# msi-oxide-ec Onboarding Bundle"));

    // onboard --verify-only --non-interactive:
    // - unelevated (local dev) -> ADMIN_REQUIRED, exit 1
    // - elevated (e.g. GitHub Actions runneradmin) -> ProbeReport, exit 0
    let verify_out = msi_ec(
        &pipe,
        &["--json", "onboard", "--verify-only", "--non-interactive"],
    );
    match verify_out.code {
        1 => match verify_out.json() {
            Response::Error(e) => assert_eq!(e.code, error_codes::ADMIN_REQUIRED),
            other => panic!("expected ADMIN_REQUIRED, got {other:?}"),
        },
        0 => {
            let last = verify_out
                .stdout
                .lines()
                .last()
                .unwrap_or_else(|| panic!("expected JSON output on exit 0:\n{verify_out:#?}"));
            let val: serde_json::Value = serde_json::from_str(last)
                .unwrap_or_else(|e| panic!("expected JSON verify payload ({e}):\n{verify_out:#?}"));
            assert_eq!(
                val.get("write_checks_ok").and_then(|v| v.as_bool()),
                Some(true),
                "expected write_checks_ok=true on elevated verify:\n{verify_out:#?}"
            );
        }
        other => {
            panic!("unexpected exit code {other} from onboard --verify-only:\n{verify_out:#?}")
        }
    }

    // Active-only commands all exit 1 cleanly in Standby Mode.
    msi_ec(&pipe, &["mode", "silent"]).failed_with(1);
    msi_ec(&pipe, &["verify"]).failed_with(1);
    msi_ec(&pipe, &["capabilities"]).failed_with(1);
    msi_ec(&pipe, &["boost", "toggle"]).failed_with(1);
    msi_ec(&pipe, &["fn-swap", "toggle"]).failed_with(1);
    msi_ec(&pipe, &["tune", "--dry-run"]).failed_with(1);

    let rec_path = root.join("should-not-exist.csv");
    msi_ec(
        &pipe,
        &[
            "record",
            "--out",
            rec_path.to_str().unwrap(),
            "--count",
            "1",
        ],
    )
    .failed_with(1);
    assert!(
        !rec_path.exists(),
        "record must not create output file when daemon is in Standby Mode"
    );

    rt.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn full_onboarding_lifecycle_cli_e2e() {
    let (mut rt, _mock, pipe, root) = start_standby_daemon("lifecycle");

    // 1. Admin probe -> verify -> start trial
    let probe_id = match rt.handle_request(Request::ProbeHardwareEx {
        include_ec_dump: false,
    }) {
        Response::ProbeReport {
            probe_id: Some(id), ..
        } => id,
        other => panic!("unexpected probe response: {other:?}"),
    };
    match rt.handle_request(Request::OnboardVerify {
        probe_id: probe_id.clone(),
        include_ec_dump: false,
    }) {
        Response::OnboardVerified(v) => assert!(v.write_checks_ok, "{v:?}"),
        other => panic!("unexpected verify response: {other:?}"),
    }
    match rt.handle_request(Request::OnboardStartTrial {
        probe_id,
        gpu_fan: false,
        rpm_formula: RpmFormulaWire::PeriodDivisor,
        duration_secs: Some(120),
    }) {
        Response::TrialStarted(_) => {}
        other => panic!("unexpected start_trial response: {other:?}"),
    }

    // Verify CLI status (Trial Mode) & capabilities
    msi_ec(&pipe, &["status"]).ok().has("Trial Mode");
    msi_ec(&pipe, &["capabilities"]).ok();

    // 2. Commit draft board
    match rt.handle_request(Request::OnboardCommit) {
        Response::BoardCommitted { .. } => {}
        other => panic!("unexpected commit response: {other:?}"),
    }
    msi_ec(&pipe, &["status"]).ok().has("Draft Board");

    // 3. Test & enable optional features, then exercise real CLI
    for feat in [
        OptionalFeature::ChargeLimit,
        OptionalFeature::KeyboardBacklight,
        OptionalFeature::FnSwap,
    ] {
        match rt.handle_request(Request::OnboardTestFeature { feature: feat }) {
            Response::FeatureTested(r) => {
                assert!(
                    r.writable && r.restored,
                    "feature {feat:?} test failed: {r:?}"
                );
            }
            other => panic!("unexpected test_feature response: {other:?}"),
        }
        match rt.handle_request(Request::OnboardSetFeature {
            feature: feat,
            enabled: true,
        }) {
            Response::FeatureUpdated { enabled, .. } => assert!(enabled),
            other => panic!("unexpected set_feature response: {other:?}"),
        }
    }

    msi_ec(&pipe, &["capabilities"]).ok();
    msi_ec(&pipe, &["charge-limit", "80"]).ok();
    msi_ec(&pipe, &["kbd", "high"]).ok();
    msi_ec(&pipe, &["fn-swap", "on"]).ok();
    msi_ec(&pipe, &["verify"]).ok();

    // 4. Disable optional features -> CLI rejects them
    for feat in [
        OptionalFeature::ChargeLimit,
        OptionalFeature::KeyboardBacklight,
        OptionalFeature::FnSwap,
    ] {
        match rt.handle_request(Request::OnboardSetFeature {
            feature: feat,
            enabled: false,
        }) {
            Response::FeatureUpdated { enabled, .. } => assert!(!enabled),
            other => panic!("unexpected set_feature response: {other:?}"),
        }
    }
    msi_ec(&pipe, &["charge-limit", "80"]).failed_with(1);
    msi_ec(&pipe, &["kbd", "high"]).failed_with(1);
    msi_ec(&pipe, &["fn-swap", "on"]).failed_with(1);

    // 5. Revert -> back in Standby Mode
    match rt.handle_request(Request::OnboardRevert) {
        Response::BoardReverted { .. } => {}
        other => panic!("unexpected revert response: {other:?}"),
    }
    msi_ec(&pipe, &["status"]).ok().has("Standby Mode");

    rt.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}
