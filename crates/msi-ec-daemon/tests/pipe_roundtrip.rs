//! End-to-end: `DaemonRuntime<MockEcBackend>` served over a real Win32 Named
//! Pipe, exercised by a plain synchronous client.
#![cfg(windows)]

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use msi_ec_core::{BoardProfile, MockEcBackend};
use msi_ec_daemon::pipe::PipeServer;
use msi_ec_daemon::runtime::{seeded_mock_backend, DaemonRuntime, RuntimeOptions};
use msi_ec_daemon::telemetry::{FixedSensors, OsSample};
use msi_ec_protocol::{
    decode_line, encode_line, error_codes, ContextHint, NoiseBudget, OverrideDuration, Request,
    Response, ShiftMode, MAX_LINE_BYTES,
};

const ERROR_FILE_NOT_FOUND: i32 = 2;
const ERROR_PIPE_BUSY: i32 = 231;

/// `GENERIC_READ | FILE_WRITE_DATA`: exactly the rights the pipe DACL grants
/// to non-admin users. (`GENERIC_WRITE` would also request
/// `FILE_CREATE_PIPE_INSTANCE`, which the DACL deliberately withholds.)
const CLIENT_ACCESS: u32 = 0x8000_0000 | 0x0000_0002;

/// Opens the pipe the way the zero-admin CLI does.
fn open_pipe(name: &str) -> std::io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    OpenOptions::new().access_mode(CLIENT_ACCESS).open(name)
}

struct Client {
    reader: BufReader<File>,
    writer: File,
}

impl Client {
    fn connect(name: &str) -> Client {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match open_pipe(name) {
                Ok(f) => {
                    let writer = f.try_clone().unwrap();
                    return Client {
                        reader: BufReader::new(f),
                        writer,
                    };
                }
                Err(e)
                    if matches!(
                        e.raw_os_error(),
                        Some(ERROR_PIPE_BUSY) | Some(ERROR_FILE_NOT_FOUND)
                    ) && Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!("connect {name}: {e}"),
            }
        }
    }

    fn send_raw(&mut self, bytes: &[u8]) {
        self.writer.write_all(bytes).unwrap();
    }

    fn read_response(&mut self) -> Response {
        let mut line = String::new();
        let n = self.reader.read_line(&mut line).unwrap();
        assert!(n > 0, "server closed the connection");
        assert!(line.ends_with('\n'));
        decode_line(&line).unwrap_or_else(|e| panic!("bad response {line:?}: {e}"))
    }

    fn call(&mut self, req: &Request) -> Response {
        self.send_raw(encode_line(req).unwrap().as_bytes());
        self.read_response()
    }
}

fn applied(r: Response) -> msi_ec_protocol::VerificationReceipt {
    match r {
        Response::Applied(rc) => rc,
        other => panic!("expected applied, got {other:?}"),
    }
}

fn start_daemon(
    tag: &str,
) -> (
    DaemonRuntime<Arc<MockEcBackend>>,
    Arc<MockEcBackend>,
    String,
) {
    let pid = std::process::id();
    let pipe = format!(r"\\.\pipe\msi-oxide-ec-test-{pid}-{tag}");
    let config_path = std::env::temp_dir()
        .join(format!("msi-oxide-ec-test-{pid}-{tag}"))
        .join("config.toml");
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
    let opts = RuntimeOptions::hermetic(
        pipe.clone(),
        config_path.clone(),
        Duration::from_millis(200),
    );
    let rt =
        DaemonRuntime::start(Arc::clone(&mock), Box::new(sensors), opts).expect("daemon starts");
    assert!(config_path.exists(), "default config auto-created");
    (rt, mock, pipe)
}

#[test]
fn every_request_over_the_pipe_then_fast_shutdown() {
    let (mut rt, mock, pipe) = start_daemon("all");
    let b = BoardProfile::ms_14c4();
    let mut c = Client::connect(&pipe);

    // Ping
    assert_eq!(c.call(&Request::Ping), Response::pong());

    // GetStatus
    let Response::Status(s) = c.call(&Request::GetStatus) else {
        panic!("status")
    };
    assert_eq!(s.telemetry.firmware, "14C4EMS1.116");
    assert!(s.auto_mode_enabled);
    assert_eq!(s.telemetry.battery_pct, 90);
    assert_eq!(s.telemetry.charge_rate_mw, 1_000);
    assert!((s.telemetry.cpu_util_pct - 12.0).abs() < f32::EPSILON);

    // SetShiftMode
    let r = applied(c.call(&Request::SetShiftMode {
        mode: ShiftMode::Silent,
        duration: Some(OverrideDuration::ForSecs(600)),
    }));
    assert!(r.verified, "{r:?}");
    assert!(r
        .operations
        .iter()
        .any(|o| o.reg == b.shift_mode_reg && o.actual == b.shift_modes.silent));
    assert_eq!(mock.peek(b.shift_mode_reg), b.shift_modes.silent);

    // SetNoiseBudget
    let r = applied(c.call(&Request::SetNoiseBudget {
        budget: NoiseBudget::Quiet,
        duration: None,
    }));
    assert!(r.verified, "{r:?}");
    let Response::Status(s) = c.call(&Request::GetStatus) else {
        panic!()
    };
    assert_eq!(s.noise_budget, NoiseBudget::Quiet);
    assert!(!s.auto_mode_enabled);
    // The shift override survives (merged spec) ...
    assert_eq!(s.telemetry.shift_mode, ShiftMode::Silent);
    // ... but the omitted duration defaulted to Indefinite, replacing ForSecs(600).
    assert_eq!(s.active_override_remaining_secs, None);

    // SetCoolerBoost (RMW)
    let r = applied(c.call(&Request::SetCoolerBoost {
        enabled: true,
        duration: Some(OverrideDuration::ForSecs(30)),
    }));
    assert!(r.verified, "{r:?}");
    assert!(r.operations.iter().any(|o| o.reg == b.cooler_boost_reg));
    assert_ne!(mock.peek(b.cooler_boost_reg) & b.cooler_boost_mask, 0);

    // VerifyState
    let Response::Verified(v) = c.call(&Request::VerifyState) else {
        panic!("verified")
    };
    assert!(v.verified, "{v:?}");
    assert!(!v.operations.is_empty());

    // SetAutoMode
    let r = applied(c.call(&Request::SetAutoMode));
    assert!(r.verified, "{r:?}");
    assert_eq!(mock.peek(b.cooler_boost_reg) & b.cooler_boost_mask, 0);
    let Response::Status(s) = c.call(&Request::GetStatus) else {
        panic!()
    };
    assert!(s.auto_mode_enabled);
    assert_eq!(s.telemetry.shift_mode, ShiftMode::Balanced);

    // PushContextHint
    assert_eq!(
        c.call(&Request::PushContextHint(ContextHint {
            source: "integration-test".into(),
            budget_override: Some(NoiseBudget::Quiet),
            ttl_secs: 60,
        })),
        Response::HintAccepted
    );

    // Pipelined requests in one write, CRLF and blank lines tolerated.
    c.send_raw(b"{\"type\":\"ping\"}\r\n\n{\"type\":\"verify_state\"}\n");
    assert!(matches!(c.read_response(), Response::Pong { .. }));
    assert!(matches!(c.read_response(), Response::Verified(_)));

    // Malformed line: bad_request, connection stays open.
    c.send_raw(b"{\"type\":\"reboot\"}\n");
    let Response::Error(e) = c.read_response() else {
        panic!()
    };
    assert_eq!(e.code, error_codes::BAD_REQUEST);
    assert!(matches!(c.call(&Request::Ping), Response::Pong { .. }));

    // An idle client is still connected (server blocked in ReadFile);
    // shutdown must cancel it promptly.
    let idle = Client::connect(&pipe);
    let start = Instant::now();
    rt.shutdown();
    let took = start.elapsed();
    assert!(took < Duration::from_secs(1), "shutdown took {took:?}");

    // EC handed back to firmware: fan mode auto, cooler boost off.
    assert_eq!(mock.peek(b.fan_mode_reg), b.fan_modes.auto);
    assert_eq!(mock.peek(b.cooler_boost_reg) & b.cooler_boost_mask, 0);
    drop(idle);
    drop(c);

    // The pipe is gone.
    let err = open_pipe(&pipe).unwrap_err();
    assert_eq!(err.raw_os_error(), Some(ERROR_FILE_NOT_FOUND), "{err}");
}

#[test]
fn concurrent_clients() {
    let (mut rt, _mock, pipe) = start_daemon("conc");
    let handles: Vec<_> = (0..6)
        .map(|i| {
            let pipe = pipe.clone();
            thread::spawn(move || {
                let mut c = Client::connect(&pipe);
                for _ in 0..15 {
                    assert!(matches!(c.call(&Request::Ping), Response::Pong { .. }));
                    assert!(matches!(c.call(&Request::GetStatus), Response::Status(_)));
                }
                if i % 2 == 0 {
                    assert!(matches!(
                        c.call(&Request::SetShiftMode {
                            mode: ShiftMode::Balanced,
                            duration: None
                        }),
                        Response::Applied(_)
                    ));
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    // Sequential reconnects reuse fresh instances cleanly.
    for _ in 0..10 {
        let mut c = Client::connect(&pipe);
        assert!(matches!(c.call(&Request::Ping), Response::Pong { .. }));
    }
    let start = Instant::now();
    rt.shutdown();
    assert!(start.elapsed() < Duration::from_secs(1));
}

/// Regression: the server must be able to create instance #2 while instance
/// #1 is still connected, even when it runs unelevated (as these tests do).
/// The tightened DACL withholds `FILE_CREATE_PIPE_INSTANCE` from users, so
/// this relies on the `OW` (owner rights) ACE.
#[test]
fn second_instance_available_while_first_client_is_connected() {
    let (mut rt, _mock, pipe) = start_daemon("multi");
    let mut first = Client::connect(&pipe);
    assert!(matches!(first.call(&Request::Ping), Response::Pong { .. }));

    // `first` stays connected the whole time, so a missing ACE would make
    // every CreateNamedPipeW retry fail and `second` could never connect.
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut second = loop {
        match open_pipe(&pipe) {
            Ok(f) => {
                let writer = f.try_clone().unwrap();
                break Client {
                    reader: BufReader::new(f),
                    writer,
                };
            }
            Err(e) if Instant::now() < deadline => {
                assert!(
                    matches!(
                        e.raw_os_error(),
                        Some(ERROR_PIPE_BUSY) | Some(ERROR_FILE_NOT_FOUND)
                    ),
                    "{e}"
                );
                thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("no second pipe instance while the first is connected: {e}"),
        }
    };
    assert!(matches!(second.call(&Request::Ping), Response::Pong { .. }));
    assert!(matches!(first.call(&Request::Ping), Response::Pong { .. }));
    rt.shutdown();
}

#[test]
fn oversized_line_is_rejected_and_closed() {
    let (mut rt, _mock, pipe) = start_daemon("long");
    let mut c = Client::connect(&pipe);
    // Written on this thread (not a helper): reader and writer share one
    // synchronous file object, on which Windows serialises I/O, so a
    // concurrent blocked ReadFile would starve the write. The server consumes
    // every byte before it can tell the line is over the limit, so this
    // write completes.
    let blob = vec![b'x'; MAX_LINE_BYTES + 100];
    c.send_raw(&blob);
    let Response::Error(e) = c.read_response() else {
        panic!()
    };
    assert_eq!(e.code, error_codes::LINE_TOO_LONG);
    // Then EOF / broken pipe.
    let mut rest = Vec::new();
    let _ = c.reader.read_to_end(&mut rest);
    assert!(rest.is_empty());
    rt.shutdown();
}

#[test]
fn pipe_server_shutdown_without_clients_is_fast_and_name_is_exclusive() {
    let name = format!(r"\\.\pipe\msi-oxide-ec-test-{}-bare", std::process::id());
    let handler: msi_ec_daemon::pipe::RequestHandler = Arc::new(|_, _| Response::pong());
    let mut server = PipeServer::start(&name, Arc::clone(&handler)).unwrap();
    // FILE_FLAG_FIRST_PIPE_INSTANCE: a second server on the same name fails.
    assert!(PipeServer::start(&name, handler).is_err());
    thread::sleep(Duration::from_millis(20));
    let start = Instant::now();
    server.shutdown();
    let took = start.elapsed();
    assert!(took < Duration::from_millis(100), "shutdown took {took:?}");
    server.shutdown(); // idempotent
}
