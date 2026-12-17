//! `msi-ec`: zero-admin command-line client for the msi-oxide-ec daemon.
//!
//! Exit codes: `0` success, `1` the daemon reported an error or a write /
//! verification did not read back as expected, `2` usage error, `3` the
//! daemon could not be reached (not running, access denied, busy, I/O).

mod client;
mod duration;
mod format;

use std::io::Write;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum};
use msi_ec_protocol::{
    ContextHint, NoiseBudget, OverrideDuration, Request, Response, ShiftMode, PIPE_NAME,
    PROTOCOL_VERSION,
};

use crate::client::{ClientError, PipeClient, DEFAULT_BUSY_TIMEOUT};
use crate::duration::{format_duration, parse_duration};

const EXIT_FAILURE: u8 = 1;
const EXIT_UNREACHABLE: u8 = 3;

// ---------------------------------------------------------------------------
// CLI definition
// ---------------------------------------------------------------------------

#[derive(Parser, Debug)]
#[command(
    name = "msi-ec",
    version,
    about = "Control the msi-oxide-ec daemon (no admin rights needed)",
    after_help = "Durations accept 30s, 15m, 2h, 1h30m, 1d or plain seconds (90).\n\
                  Exit codes: 0 ok, 1 error / unverified, 2 usage, 3 daemon unreachable."
)]
struct Cli {
    /// Named Pipe the daemon listens on.
    #[arg(long, global = true, value_name = "NAME", default_value = PIPE_NAME)]
    pipe: String,

    /// Print raw JSON responses (one line each) instead of formatted text.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug, Clone, PartialEq)]
enum Command {
    /// Check that the daemon is reachable and report its version.
    Ping,
    /// Show telemetry and policy state.
    Status,
    /// Set the shift (performance) mode, or `auto` to hand control back to Auto-Mode.
    Mode {
        #[arg(value_enum)]
        mode: ModeArg,
        #[command(flatten)]
        duration: DurationArgs,
    },
    /// Set the fan-noise budget.
    Budget {
        #[arg(value_enum)]
        budget: BudgetArg,
        #[command(flatten)]
        duration: DurationArgs,
    },
    /// Turn Cooler Boost (max fan) on, off, or toggle it.
    Boost {
        #[arg(value_enum)]
        state: BoostArg,
        #[command(flatten)]
        duration: DurationArgs,
    },
    /// Re-read the EC and compare every managed register with the expected value.
    Verify,
    /// Refresh the status dashboard until Ctrl-C.
    Watch {
        /// Refresh interval (e.g. 2, 5s, 1m).
        #[arg(long, short, value_name = "DUR", default_value = "2", value_parser = parse_duration)]
        interval: u64,
    },
    /// Push an advisory context hint (e.g. from a session agent).
    Hint {
        /// Identifier of the hint producer.
        #[arg(long)]
        source: String,
        /// Noise budget the hint asks for.
        #[arg(long, value_enum)]
        budget: BudgetArg,
        /// Hint lifetime (seconds, or e.g. 5m).
        #[arg(long, value_name = "SECS", value_parser = parse_duration)]
        ttl: u64,
    },
}

/// How long a manual override lasts. Neither flag: the daemon's default.
#[derive(Args, Debug, Clone, Copy, PartialEq, Eq, Default)]
struct DurationArgs {
    /// Revert after this long (e.g. 30s, 15m, 2h, 1h30m, 90).
    #[arg(long = "for", value_name = "DUR", value_parser = parse_duration, conflicts_with = "until_idle")]
    for_secs: Option<u64>,
    /// Revert once the machine is idle again.
    #[arg(long)]
    until_idle: bool,
}

impl DurationArgs {
    fn to_override(self) -> Option<OverrideDuration> {
        match (self.for_secs, self.until_idle) {
            (Some(s), _) => Some(OverrideDuration::ForSecs(s)),
            (None, true) => Some(OverrideDuration::UntilIdle),
            (None, false) => None,
        }
    }

    fn is_set(self) -> bool {
        self.for_secs.is_some() || self.until_idle
    }

    fn suffix(self) -> String {
        match self.to_override() {
            Some(OverrideDuration::ForSecs(s)) => format!(" for {}", format_duration(s)),
            Some(OverrideDuration::UntilIdle) => " until idle".into(),
            Some(OverrideDuration::Indefinite) | None => String::new(),
        }
    }
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
enum ModeArg {
    Auto,
    MaxBattery,
    Silent,
    Balanced,
    #[value(name = "high-perf", alias = "high-performance")]
    HighPerf,
}

impl ModeArg {
    fn shift(self) -> Option<ShiftMode> {
        match self {
            ModeArg::Auto => None,
            ModeArg::MaxBattery => Some(ShiftMode::MaxBattery),
            ModeArg::Silent => Some(ShiftMode::Silent),
            ModeArg::Balanced => Some(ShiftMode::Balanced),
            ModeArg::HighPerf => Some(ShiftMode::HighPerformance),
        }
    }
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
enum BudgetArg {
    Quiet,
    Balanced,
    Uncapped,
}

impl From<BudgetArg> for NoiseBudget {
    fn from(b: BudgetArg) -> Self {
        match b {
            BudgetArg::Quiet => NoiseBudget::Quiet,
            BudgetArg::Balanced => NoiseBudget::Balanced,
            BudgetArg::Uncapped => NoiseBudget::Uncapped,
        }
    }
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
enum BoostArg {
    On,
    Off,
    Toggle,
}

// ---------------------------------------------------------------------------
// Command -> request plan
// ---------------------------------------------------------------------------

/// What a command needs to do over the pipe.
#[derive(Debug, Clone, PartialEq)]
enum Plan {
    /// One request, one response, rendered with `label` where relevant.
    Single { request: Request, label: String },
    /// `boost toggle`: read status, then send the opposite state.
    ToggleBoost { duration: DurationArgs },
    Watch { interval: Duration },
}

fn plan(cmd: &Command) -> Result<Plan, String> {
    let single = |request: Request, label: String| Ok(Plan::Single { request, label });
    match *cmd {
        Command::Ping => single(Request::Ping, "ping".into()),
        Command::Status => single(Request::GetStatus, "status".into()),
        Command::Verify => single(Request::VerifyState, "verify".into()),
        Command::Mode { mode, duration } => match mode.shift() {
            None if duration.is_set() => Err(
                "`mode auto` hands control back to Auto-Mode and cancels every override; \
                 it does not take --for or --until-idle"
                    .into(),
            ),
            None => single(Request::SetAutoMode, "Auto-Mode restored".into()),
            Some(m) => single(
                Request::SetShiftMode {
                    mode: m,
                    duration: duration.to_override(),
                },
                format!("Shift mode -> {}{}", format::shift_name(m), duration.suffix()),
            ),
        },
        Command::Budget { budget, duration } => {
            let budget = NoiseBudget::from(budget);
            single(
                Request::SetNoiseBudget {
                    budget,
                    duration: duration.to_override(),
                },
                format!("Noise budget -> {}{}", format::budget_name(budget), duration.suffix()),
            )
        }
        Command::Boost { state, duration } => match state {
            BoostArg::Toggle => Ok(Plan::ToggleBoost { duration }),
            BoostArg::On | BoostArg::Off => Ok(boost_plan(state == BoostArg::On, duration, None)),
        },
        Command::Watch { interval } => Ok(Plan::Watch {
            interval: Duration::from_secs(interval),
        }),
        Command::Hint { ref source, budget, ttl } => {
            if source.trim().is_empty() {
                return Err("--source must not be empty".into());
            }
            let budget = NoiseBudget::from(budget);
            single(
                Request::PushContextHint(ContextHint {
                    source: source.clone(),
                    budget_override: Some(budget),
                    ttl_secs: ttl,
                }),
                format!(
                    "source={source}, budget={}, ttl={}",
                    format::budget_name(budget),
                    format_duration(ttl)
                ),
            )
        }
    }
}

fn boost_plan(enabled: bool, duration: DurationArgs, toggled_from: Option<bool>) -> Plan {
    let from = toggled_from
        .map(|b| format!(" (toggled from {})", format::on_off(b)))
        .unwrap_or_default();
    Plan::Single {
        request: Request::SetCoolerBoost {
            enabled,
            duration: duration.to_override(),
        },
        label: format!("Cooler boost -> {}{}{from}", format::on_off(enabled), duration.suffix()),
    }
}

// ---------------------------------------------------------------------------
// Output
// ---------------------------------------------------------------------------

/// Writes to `out`; a closed stdout (e.g. `msi-ec status | Select -First 1`)
/// is not an error worth reporting, so failures just return `false`.
fn emit_to(out: &mut dyn Write, text: &str) -> bool {
    out.write_all(text.as_bytes()).and_then(|_| out.flush()).is_ok()
}

fn emit(text: &str) -> bool {
    emit_to(&mut std::io::stdout().lock(), text)
}

/// One compact JSON line. `Response` always serialises (plain data).
fn json_line(value: &Response) -> String {
    serde_json::to_string(value).unwrap_or_else(|e| {
        format!("{{\"type\":\"error\",\"code\":\"internal\",\"message\":\"serialise: {e}\"}}")
    }) + "\n"
}

/// Renders `resp` for `request` to `out` (stderr for diagnostics) and
/// returns the exit code.
fn report(
    out: &mut dyn Write,
    json: bool,
    request: &Request,
    label: &str,
    pipe: &str,
    resp: &Response,
) -> u8 {
    let mut emit = |text: &str| emit_to(out, text);
    let failed = match resp {
        Response::Error(_) => true,
        Response::Applied(r) | Response::Verified(r) => !r.verified,
        _ => false,
    };
    let expected = matches!(
        (request, resp),
        (Request::Ping, Response::Pong { .. })
            | (Request::GetStatus, Response::Status(_))
            | (Request::VerifyState, Response::Verified(_))
            | (Request::PushContextHint(_), Response::HintAccepted)
            | (
                Request::SetAutoMode
                    | Request::SetShiftMode { .. }
                    | Request::SetNoiseBudget { .. }
                    | Request::SetCoolerBoost { .. },
                Response::Applied(_)
            )
            | (_, Response::Error(_))
    );

    if json {
        emit(&json_line(resp));
    } else {
        match resp {
            _ if !expected => eprintln!("error: unexpected response from daemon: {resp:?}"),
            Response::Pong { version } => {
                emit(&format!("pong: msi-oxide-ec daemon v{version} on {pipe}\n"));
                if version != PROTOCOL_VERSION {
                    eprintln!(
                        "warning: daemon protocol v{version} differs from this client (v{PROTOCOL_VERSION})"
                    );
                }
            }
            Response::Status(s) => {
                emit(&format::render_status(s));
            }
            Response::Applied(r) => {
                emit(&format::render_receipt(label, r));
                if !r.verified {
                    eprintln!("error: the EC did not read back the requested state");
                }
            }
            Response::Verified(r) => {
                emit(&format::render_verify(r));
                if !r.verified {
                    eprintln!("error: EC registers do not match the daemon's expected state");
                }
            }
            Response::HintAccepted => {
                emit(&format!("hint accepted: {label}\n"));
            }
            Response::Error(e) => eprintln!("error: {} [{}]", e.message, e.code),
        }
    }

    if failed || !expected {
        EXIT_FAILURE
    } else {
        0
    }
}

fn report_client_error(out: &mut dyn Write, json: bool, e: &ClientError) -> u8 {
    if json {
        emit_to(out, &json_line(&Response::error(e.code(), e.to_string())));
    } else {
        eprintln!("error: {e}");
    }
    EXIT_UNREACHABLE
}

// ---------------------------------------------------------------------------
// Execution
// ---------------------------------------------------------------------------

fn connect(pipe: &str) -> Result<PipeClient, ClientError> {
    client::connect(pipe, DEFAULT_BUSY_TIMEOUT)
}

fn run(cli: &Cli, plan: Plan) -> u8 {
    let stdout = &mut std::io::stdout().lock() as &mut dyn Write;
    let (json, pipe) = (cli.json, cli.pipe.as_str());
    match plan {
        Plan::Watch { interval } => watch(cli, interval),
        Plan::Single { request, label } => {
            match connect(pipe).and_then(|mut c| c.call(&request)) {
                Ok(resp) => report(stdout, json, &request, &label, pipe, &resp),
                Err(e) => report_client_error(stdout, json, &e),
            }
        }
        Plan::ToggleBoost { duration } => {
            let mut c = match connect(pipe) {
                Ok(c) => c,
                Err(e) => return report_client_error(stdout, json, &e),
            };
            let current = match c.call(&Request::GetStatus) {
                Ok(Response::Status(s)) => s.telemetry.cooler_boost,
                Ok(other) => return report(stdout, json, &Request::GetStatus, "status", pipe, &other),
                Err(e) => return report_client_error(stdout, json, &e),
            };
            let Plan::Single { request, label } = boost_plan(!current, duration, Some(current)) else {
                unreachable!("boost_plan always returns Plan::Single")
            };
            match c.call(&request) {
                Ok(resp) => report(stdout, json, &request, &label, pipe, &resp),
                Err(e) => report_client_error(stdout, json, &e),
            }
        }
    }
}

/// Best-effort: enable ANSI escape processing on legacy Windows consoles.
#[cfg(windows)]
fn enable_ansi() -> bool {
    use windows::Win32::System::Console::{
        GetConsoleMode, GetStdHandle, SetConsoleMode, CONSOLE_MODE, ENABLE_VIRTUAL_TERMINAL_PROCESSING,
        STD_OUTPUT_HANDLE,
    };
    // SAFETY: plain console API calls on this process's stdout handle.
    unsafe {
        let Ok(h) = GetStdHandle(STD_OUTPUT_HANDLE) else { return false };
        let mut mode = CONSOLE_MODE::default();
        if GetConsoleMode(h, &mut mode).is_err() {
            return false;
        }
        mode.0 & ENABLE_VIRTUAL_TERMINAL_PROCESSING.0 != 0
            || SetConsoleMode(h, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING).is_ok()
    }
}

#[cfg(not(windows))]
fn enable_ansi() -> bool {
    true
}

/// Polls `GetStatus` forever, reconnecting if the daemon goes away.
/// `--json` prints one status line per tick (NDJSON).
fn watch(cli: &Cli, interval: Duration) -> u8 {
    use std::io::IsTerminal;
    let ansi = !cli.json && std::io::stdout().is_terminal() && enable_ansi();
    if ansi {
        emit("\x1b[2J");
    }
    let mut conn: Option<PipeClient> = None;
    loop {
        let result = match conn.take() {
            Some(c) => Ok(c),
            None => connect(&cli.pipe),
        }
        .and_then(|mut c| c.call(&Request::GetStatus).map(|r| (c, r)));

        let frame = match result {
            Ok((c, resp)) => {
                conn = Some(c);
                if cli.json {
                    json_line(&resp)
                } else {
                    match resp {
                        Response::Status(s) => format::render_status(&s),
                        Response::Error(e) => format!("error: {} [{}]\n", e.message, e.code),
                        other => format!("error: unexpected response from daemon: {other:?}\n"),
                    }
                }
            }
            Err(e) if cli.json => json_line(&Response::error(e.code(), e.to_string())),
            Err(e) => format!("error: {e}\n(retrying)\n"),
        };

        let text = if cli.json {
            frame
        } else {
            let header = format!(
                "msi-ec watch: every {}, Ctrl-C to quit\n\n",
                format_duration(interval.as_secs())
            );
            if ansi {
                // Home cursor, draw, clear whatever the previous frame left below.
                format!("\x1b[H{header}{}\x1b[J", frame.replace('\n', "\x1b[K\n"))
            } else {
                format!("{header}{frame}\n")
            }
        };
        if !emit(&text) {
            return 0; // stdout closed: stop quietly.
        }
        std::thread::sleep(interval);
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let plan = match plan(&cli.command) {
        Ok(p) => p,
        Err(msg) => Cli::command()
            .error(clap::error::ErrorKind::ArgumentConflict, msg)
            .exit(),
    };
    if let Err(e) = client::validate_pipe_name(&cli.pipe) {
        Cli::command()
            .error(clap::error::ErrorKind::InvalidValue, e.to_string())
            .exit();
    }
    ExitCode::from(run(&cli, plan))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use clap::error::ErrorKind;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("msi-ec").chain(args.iter().copied()))
    }

    fn plan_of(args: &[&str]) -> Plan {
        plan(&parse(args).unwrap().command).unwrap()
    }

    fn request_of(args: &[&str]) -> Request {
        match plan_of(args) {
            Plan::Single { request, .. } => request,
            other => panic!("expected single request, got {other:?}"),
        }
    }

    #[test]
    fn clap_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn global_flags() {
        let c = parse(&["status"]).unwrap();
        assert_eq!(c.pipe, PIPE_NAME);
        assert!(!c.json);
        // Global flags work before or after the subcommand.
        let c = parse(&["--json", "status", "--pipe", r"\\.\pipe\x"]).unwrap();
        assert!(c.json);
        assert_eq!(c.pipe, r"\\.\pipe\x");
        assert_eq!(c.command, Command::Status);
    }

    #[test]
    fn simple_requests() {
        assert_eq!(request_of(&["ping"]), Request::Ping);
        assert_eq!(request_of(&["status"]), Request::GetStatus);
        assert_eq!(request_of(&["verify"]), Request::VerifyState);
        assert_eq!(request_of(&["mode", "auto"]), Request::SetAutoMode);
    }

    #[test]
    fn mode_requests_and_durations() {
        assert_eq!(
            request_of(&["mode", "silent", "--for", "30m"]),
            Request::SetShiftMode {
                mode: ShiftMode::Silent,
                duration: Some(OverrideDuration::ForSecs(1800))
            }
        );
        assert_eq!(
            request_of(&["mode", "high-perf", "--until-idle"]),
            Request::SetShiftMode {
                mode: ShiftMode::HighPerformance,
                duration: Some(OverrideDuration::UntilIdle)
            }
        );
        assert_eq!(
            request_of(&["mode", "high-performance"]),
            Request::SetShiftMode {
                mode: ShiftMode::HighPerformance,
                duration: None
            }
        );
        assert_eq!(
            request_of(&["mode", "max-battery", "--for", "90"]),
            Request::SetShiftMode {
                mode: ShiftMode::MaxBattery,
                duration: Some(OverrideDuration::ForSecs(90))
            }
        );
        assert_eq!(
            request_of(&["mode", "balanced"]),
            Request::SetShiftMode {
                mode: ShiftMode::Balanced,
                duration: None
            }
        );
        match plan_of(&["mode", "silent", "--for", "1h30m"]) {
            Plan::Single { label, .. } => assert_eq!(label, "Shift mode -> Silent for 1h30m"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn budget_and_boost_requests() {
        assert_eq!(
            request_of(&["budget", "uncapped", "--until-idle"]),
            Request::SetNoiseBudget {
                budget: NoiseBudget::Uncapped,
                duration: Some(OverrideDuration::UntilIdle)
            }
        );
        assert_eq!(
            request_of(&["budget", "quiet", "--for", "2h"]),
            Request::SetNoiseBudget {
                budget: NoiseBudget::Quiet,
                duration: Some(OverrideDuration::ForSecs(7200))
            }
        );
        assert_eq!(
            request_of(&["boost", "on"]),
            Request::SetCoolerBoost {
                enabled: true,
                duration: None
            }
        );
        assert_eq!(
            request_of(&["boost", "off", "--for", "5m"]),
            Request::SetCoolerBoost {
                enabled: false,
                duration: Some(OverrideDuration::ForSecs(300))
            }
        );
        assert_eq!(
            plan_of(&["boost", "toggle", "--until-idle"]),
            Plan::ToggleBoost {
                duration: DurationArgs {
                    for_secs: None,
                    until_idle: true
                }
            }
        );
        match boost_plan(false, DurationArgs::default(), Some(true)) {
            Plan::Single { request, label } => {
                assert_eq!(
                    request,
                    Request::SetCoolerBoost {
                        enabled: false,
                        duration: None
                    }
                );
                assert_eq!(label, "Cooler boost -> off (toggled from ON)");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn hint_and_watch() {
        assert_eq!(
            request_of(&["hint", "--source", "test", "--budget", "quiet", "--ttl", "60"]),
            Request::PushContextHint(ContextHint {
                source: "test".into(),
                budget_override: Some(NoiseBudget::Quiet),
                ttl_secs: 60
            })
        );
        assert_eq!(
            request_of(&["hint", "--source", "a", "--budget", "uncapped", "--ttl", "5m"]),
            Request::PushContextHint(ContextHint {
                source: "a".into(),
                budget_override: Some(NoiseBudget::Uncapped),
                ttl_secs: 300
            })
        );
        assert_eq!(plan_of(&["watch"]), Plan::Watch { interval: Duration::from_secs(2) });
        assert_eq!(
            plan_of(&["watch", "--interval", "5"]),
            Plan::Watch { interval: Duration::from_secs(5) }
        );
        assert_eq!(plan_of(&["watch", "-i", "1m"]), Plan::Watch { interval: Duration::from_secs(60) });
    }

    #[test]
    fn usage_errors() {
        let kind = |args: &[&str]| parse(args).unwrap_err().kind();
        assert_eq!(kind(&[]), ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand);
        assert_eq!(kind(&["mode", "turbo"]), ErrorKind::InvalidValue);
        assert_eq!(kind(&["mode", "silent", "--for", "0"]), ErrorKind::ValueValidation);
        assert_eq!(kind(&["mode", "silent", "--for", "soon"]), ErrorKind::ValueValidation);
        assert_eq!(
            kind(&["mode", "silent", "--for", "5m", "--until-idle"]),
            ErrorKind::ArgumentConflict
        );
        assert_eq!(kind(&["budget", "loud"]), ErrorKind::InvalidValue);
        assert_eq!(kind(&["boost", "maybe"]), ErrorKind::InvalidValue);
        assert_eq!(kind(&["hint", "--source", "x", "--budget", "quiet"]), ErrorKind::MissingRequiredArgument);
        assert_eq!(
            kind(&["hint", "--source", "x", "--budget", "quiet", "--ttl", "0"]),
            ErrorKind::ValueValidation
        );
        assert_eq!(kind(&["watch", "--interval", "0"]), ErrorKind::ValueValidation);
        assert_eq!(kind(&["status", "--pipe"]), ErrorKind::InvalidValue);

        // Semantic errors caught after parsing.
        let auto_with_duration = parse(&["mode", "auto", "--for", "5m"]).unwrap();
        assert!(plan(&auto_with_duration.command).unwrap_err().contains("mode auto"));
        let auto_until_idle = parse(&["mode", "auto", "--until-idle"]).unwrap();
        assert!(plan(&auto_until_idle.command).is_err());
        let blank_source = parse(&["hint", "--source", " ", "--budget", "quiet", "--ttl", "5"]).unwrap();
        assert!(plan(&blank_source.command).is_err());
    }

    #[test]
    fn report_exit_codes() {
        use msi_ec_protocol::{RegisterVerification, VerificationReceipt};
        let pipe = PIPE_NAME;
        let ok = VerificationReceipt::from_operations(vec![RegisterVerification {
            reg: 0xD2,
            before: 0xC0,
            expected: 0xC1,
            actual: 0xC1,
            retries: 0,
        }]);
        let mut bad = ok.clone();
        bad.operations[0].actual = 0xC0;
        bad.verified = false;
        let set = Request::SetShiftMode {
            mode: ShiftMode::Silent,
            duration: None,
        };
        let run = |json: bool, req: &Request, resp: Response| {
            let mut out = Vec::new();
            let code = report(&mut out, json, req, "Shift mode -> Silent", pipe, &resp);
            (code, String::from_utf8(out).unwrap())
        };
        for json in [false, true] {
            assert_eq!(run(json, &Request::Ping, Response::pong()).0, 0);
            assert_eq!(run(json, &set, Response::Applied(ok.clone())).0, 0);
            assert_eq!(run(json, &set, Response::Applied(bad.clone())).0, EXIT_FAILURE);
            assert_eq!(run(json, &Request::VerifyState, Response::Verified(ok.clone())).0, 0);
            assert_eq!(run(json, &Request::VerifyState, Response::Verified(bad.clone())).0, EXIT_FAILURE);
            assert_eq!(run(json, &set, Response::error("backend", "boom")).0, EXIT_FAILURE);
            // Mismatched response type.
            assert_eq!(run(json, &Request::Ping, Response::HintAccepted).0, EXIT_FAILURE);
            let mut out = Vec::new();
            assert_eq!(
                report_client_error(&mut out, json, &ClientError::NotRunning(pipe.into())),
                EXIT_UNREACHABLE
            );
            if json {
                let line = String::from_utf8(out).unwrap();
                let Response::Error(e) = msi_ec_protocol::decode_line(&line).unwrap() else { panic!() };
                assert_eq!(e.code, "daemon_not_running");
            } else {
                assert!(out.is_empty(), "human errors go to stderr");
            }
        }

        // Human output: rendered tables; --json: exactly one parseable line.
        let (_, text) = run(false, &set, Response::Applied(ok.clone()));
        assert!(text.starts_with("Shift mode -> Silent: VERIFIED"), "{text}");
        let (_, text) = run(false, &Request::Ping, Response::pong());
        assert_eq!(text, format!("pong: msi-oxide-ec daemon v{PROTOCOL_VERSION} on {pipe}\n"));
        let (_, text) = run(true, &set, Response::Applied(bad.clone()));
        assert_eq!(text.lines().count(), 1);
        assert_eq!(msi_ec_protocol::decode_line::<Response>(&text).unwrap(), Response::Applied(bad));
        // Error responses print nothing on stdout in human mode.
        assert_eq!(run(false, &set, Response::error("backend", "boom")).1, "");
    }
}
