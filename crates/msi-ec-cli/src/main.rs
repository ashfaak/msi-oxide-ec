//! `msi-ec`: zero-admin command-line client for the msi-oxide-ec daemon.
//!
//! Exit codes: `0` success, `1` the daemon reported an error or a write /
//! verification did not read back as expected, `2` usage error, `3` the
//! daemon could not be reached (not running, access denied, busy, I/O).

mod client;
mod doctor;
mod duration;
mod format;
mod onboard;
mod record;
mod tune;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum};
use msi_ec_protocol::{
    ContextHint, NoiseBudget, OptionalFeature, OverrideDuration, Request, Response, RpmFormulaWire,
    ShiftMode, StatusSnapshot, PIPE_NAME, PROTOCOL_VERSION, WIRE_PROTOCOL_VERSION,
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
    /// Show the active board's capabilities (fans, charge-limit range, toggles).
    #[command(alias = "caps")]
    Capabilities,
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
        state: SwitchArg,
        #[command(flatten)]
        duration: DurationArgs,
    },
    /// Re-read the daemon's config.toml and apply it (rejected files leave
    /// the running config untouched).
    Reload,
    /// Set the battery charge limit (50..100), or charge to a target once (default 100%).
    #[command(name = "charge-limit")]
    ChargeLimit {
        /// A percentage (50..100), `top-up` (charge once then revert), or `cancel-top-up`.
        #[arg(value_name = "50..100|top-up|cancel-top-up", value_parser = parse_charge_arg)]
        value: ChargeArg,
        /// With `top-up`: target percentage to charge to once (default: 100).
        #[arg(value_name = "50..100", value_parser = parse_charge_pct)]
        target: Option<u8>,
        /// With `top-up`: the limit to restore afterwards (default: the
        /// current limit, else the daemon's default_charge_limit_pct, else 60).
        #[arg(long, value_name = "50..100", value_parser = parse_charge_pct)]
        revert: Option<u8>,
    },
    /// Set the keyboard backlight level.
    Kbd {
        #[arg(value_name = "0|1|2|3|off|low|med|high", value_parser = parse_kbd_level)]
        level: u8,
    },
    /// Swap the Win and Fn keys on, off, or toggle it.
    #[command(name = "fn-swap")]
    FnSwap {
        #[arg(value_enum)]
        state: SwitchArg,
    },
    /// Re-read the EC and compare every managed register with the expected value.
    Verify,
    /// Read-only hardware probe: print a draft board profile (TOML) for this
    /// laptop, or a Markdown hardware report for a GitHub PR.
    Probe {
        /// Write the draft `boards/<board>.toml` here.
        #[arg(long, value_name = "PATH")]
        out_toml: Option<PathBuf>,
        /// Write the Markdown hardware report here.
        #[arg(long, value_name = "PATH")]
        out_md: Option<PathBuf>,
        /// Print the Markdown report instead of the draft TOML.
        #[arg(long)]
        markdown: bool,
    },
    /// Sample idle temps (and optionally sweep fan duty) to calibrate config.toml.
    Tune {
        /// Run a safe 4-step fan sweep (25%, 40%, 55%, 70%) to measure PWM -> RPM.
        #[arg(long)]
        sweep: bool,
        /// Sample once without writing any test curves to the EC.
        #[arg(long)]
        dry_run: bool,
        /// Merge the recommended values into `C:\ProgramData\msi-oxide-ec\config.toml` and reload.
        #[arg(long, conflicts_with = "dry_run")]
        apply: bool,
        /// Write the recommended config.toml snippet to this file.
        #[arg(long, value_name = "PATH")]
        out: Option<PathBuf>,
    },
    /// Guided onboarding for unsupported MSI laptops (probe, verify, Trial Mode, redacted bundle).
    Onboard {
        /// Skip the read-only 256-byte EC RAM dump during probing.
        #[arg(long)]
        no_ec_dump: bool,
        /// Revert an active Trial Mode or draft board back to EC Auto and Standby Mode.
        #[arg(long)]
        revert: bool,
        /// Commit an active Trial Mode board to `boards/drafts/`.
        #[arg(long, conflicts_with = "revert")]
        commit: bool,
        /// Single step (elevated helper): probe + admin write / RPM-formula
        /// verification, then exit.
        #[arg(long, conflicts_with_all = ["start_trial", "export_only", "commit", "revert"])]
        verify_only: bool,
        /// Single step (elevated helper): start Trial Mode on the verified probe, then exit.
        #[arg(long, conflicts_with_all = ["export_only", "commit", "revert"])]
        start_trial: bool,
        /// Single step: read-only probe + doctor + log tail written as a
        /// redacted Markdown bundle (no verification, no Trial Mode).
        #[arg(long, conflicts_with_all = ["commit", "revert"])]
        export_only: bool,
        /// Single step (elevated helper): test an optional feature (`charge-limit`,
        /// `keyboard-backlight`, `fn-swap`) on the active draft, then exit.
        #[arg(long, value_enum, conflicts_with_all = ["verify_only", "start_trial", "export_only", "commit", "revert", "enable_feature", "disable_feature", "extras"])]
        test_feature: Option<FeatureArg>,
        /// Single step (elevated helper): enable a tested optional feature on the active draft.
        #[arg(long, value_enum, conflicts_with_all = ["verify_only", "start_trial", "export_only", "commit", "revert", "test_feature", "disable_feature", "extras"])]
        enable_feature: Option<FeatureArg>,
        /// Single step (elevated helper): disable an optional feature on the active draft.
        #[arg(long, value_enum, conflicts_with_all = ["verify_only", "start_trial", "export_only", "commit", "revert", "test_feature", "enable_feature", "extras"])]
        disable_feature: Option<FeatureArg>,
        /// Interactive walkthrough to test & enable optional features on an active draft.
        #[arg(long, conflicts_with_all = ["verify_only", "start_trial", "export_only", "commit", "revert", "test_feature", "enable_feature", "disable_feature"])]
        extras: bool,
        /// RPM formula for `--start-trial` (default: the verified detection,
        /// else period-divisor).
        #[arg(long, value_enum, requires = "start_trial")]
        formula: Option<FormulaArg>,
        /// Output path for the redacted Markdown onboarding bundle.
        #[arg(long, value_name = "PATH")]
        bundle: Option<PathBuf>,
        /// Trial Mode duration in seconds (30..=300, default 180).
        #[arg(long, value_name = "SECS", default_value_t = 180,
              value_parser = clap::value_parser!(u32).range(30..=300))]
        duration: u32,
        /// Skip interactive prompts (exports bundle without starting interactive trial).
        #[arg(long)]
        non_interactive: bool,
    },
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
    /// Run a health audit and optionally write a redacted diagnostic bundle.
    Doctor {
        /// Write a redacted Markdown (or .json) diagnostic bundle to this path.
        #[arg(long, value_name = "PATH")]
        bundle: Option<PathBuf>,
    },
    /// Record live telemetry samples to a CSV or JSONL file.
    Record {
        /// Output file path (.csv or .jsonl).
        #[arg(long, value_name = "PATH")]
        out: PathBuf,
        /// Sampling interval (e.g. 2s, 5s, 1m; integer seconds).
        #[arg(long, value_name = "DUR", default_value = "2", value_parser = parse_duration)]
        interval: u64,
        /// Stop after this duration (e.g. 30s, 5m).
        #[arg(long, value_name = "DUR", value_parser = parse_duration)]
        duration: Option<u64>,
        /// Stop after recording this many samples.
        #[arg(long)]
        count: Option<u64>,
        /// Force output format instead of inferring from file extension.
        #[arg(long, value_enum)]
        format: Option<RecordFormatArg>,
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

/// Fan RPM decoding formula for `onboard --start-trial --formula`.
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
enum FormulaArg {
    /// `RPM = 478000 / raw`.
    PeriodDivisor,
    /// `RPM = raw`.
    LinearFactor,
}

impl From<FormulaArg> for RpmFormulaWire {
    fn from(f: FormulaArg) -> Self {
        match f {
            FormulaArg::PeriodDivisor => RpmFormulaWire::PeriodDivisor,
            FormulaArg::LinearFactor => RpmFormulaWire::LinearFactor,
        }
    }
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
enum FeatureArg {
    ChargeLimit,
    KeyboardBacklight,
    FnSwap,
}

impl From<FeatureArg> for OptionalFeature {
    fn from(f: FeatureArg) -> Self {
        match f {
            FeatureArg::ChargeLimit => OptionalFeature::ChargeLimit,
            FeatureArg::KeyboardBacklight => OptionalFeature::KeyboardBacklight,
            FeatureArg::FnSwap => OptionalFeature::FnSwap,
        }
    }
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
enum RecordFormatArg {
    Csv,
    Jsonl,
}

impl From<RecordFormatArg> for record::RecordFormat {
    fn from(f: RecordFormatArg) -> Self {
        match f {
            RecordFormatArg::Csv => record::RecordFormat::Csv,
            RecordFormatArg::Jsonl => record::RecordFormat::Jsonl,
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
enum SwitchArg {
    On,
    Off,
    Toggle,
}

/// `charge-limit` argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChargeArg {
    Percent(u8),
    TopUp,
    CancelTopUp,
}

const CHARGE_MIN_PCT: u8 = 50;
const CHARGE_MAX_PCT: u8 = 100;

fn parse_charge_pct(s: &str) -> Result<u8, String> {
    let s = s.trim().trim_end_matches('%');
    match s.parse::<u8>() {
        Ok(p) if (CHARGE_MIN_PCT..=CHARGE_MAX_PCT).contains(&p) => Ok(p),
        _ => Err(format!(
            "expected a percentage from {CHARGE_MIN_PCT} to {CHARGE_MAX_PCT}"
        )),
    }
}

fn parse_charge_arg(s: &str) -> Result<ChargeArg, String> {
    match s.trim().to_ascii_lowercase().as_str() {
        "top-up" | "topup" => Ok(ChargeArg::TopUp),
        "cancel-top-up" | "cancel" => Ok(ChargeArg::CancelTopUp),
        other => parse_charge_pct(other)
            .map(ChargeArg::Percent)
            .map_err(|e| format!("{e}, `top-up` or `cancel-top-up`")),
    }
}

fn parse_kbd_level(s: &str) -> Result<u8, String> {
    match s.trim().to_ascii_lowercase().as_str() {
        "0" | "off" => Ok(0),
        "1" | "low" => Ok(1),
        "2" | "med" | "medium" => Ok(2),
        "3" | "high" => Ok(3),
        _ => Err("expected 0, 1, 2, 3, off, low, med or high".into()),
    }
}

// ---------------------------------------------------------------------------
// Command -> request plan
// ---------------------------------------------------------------------------

/// What a command needs to do over the pipe.
#[derive(Debug, Clone, PartialEq)]
enum Plan {
    /// One request, one response, rendered with `label` where relevant.
    Single {
        request: Request,
        label: String,
    },
    /// `boost toggle`: read status, then send the opposite state.
    ToggleBoost {
        duration: DurationArgs,
    },
    /// `fn-swap toggle`: read status, then send the opposite state.
    ToggleFnSwap,
    Watch {
        interval: Duration,
    },
    /// `probe`: `probe_hardware`, then save / print the results.
    Probe {
        out_toml: Option<PathBuf>,
        out_md: Option<PathBuf>,
        markdown: bool,
    },
    Tune(tune::TuneArgs),
    Onboard(onboard::OnboardArgs),
    Doctor {
        bundle: Option<PathBuf>,
    },
    Record(record::RecordArgs),
}

fn plan(cmd: &Command) -> Result<Plan, String> {
    let single = |request: Request, label: String| Ok(Plan::Single { request, label });
    match *cmd {
        Command::Probe {
            ref out_toml,
            ref out_md,
            markdown,
        } => Ok(Plan::Probe {
            out_toml: out_toml.clone(),
            out_md: out_md.clone(),
            markdown,
        }),
        Command::Tune {
            dry_run: true,
            apply: true,
            ..
        } => Err("`--apply` and `--dry-run` cannot be used together".into()),
        Command::Tune {
            sweep,
            dry_run,
            apply,
            ref out,
        } => Ok(Plan::Tune(tune::TuneArgs {
            sweep,
            dry_run,
            apply,
            out: out.clone(),
        })),
        Command::Onboard {
            no_ec_dump,
            revert,
            commit,
            verify_only,
            start_trial,
            export_only,
            test_feature,
            enable_feature,
            disable_feature,
            extras,
            formula,
            ref bundle,
            duration,
            non_interactive,
        } => {
            let args = onboard::OnboardArgs {
                no_ec_dump,
                revert,
                commit,
                verify_only,
                start_trial,
                export_only,
                test_feature: test_feature.map(Into::into),
                enable_feature: enable_feature.map(Into::into),
                disable_feature: disable_feature.map(Into::into),
                extras,
                formula: formula.map(Into::into),
                bundle: bundle.clone(),
                duration,
                non_interactive,
            };
            args.validate()?;
            Ok(Plan::Onboard(args))
        }
        Command::Doctor { ref bundle } => Ok(Plan::Doctor {
            bundle: bundle.clone(),
        }),
        Command::Record {
            ref out,
            interval,
            duration,
            count,
            format,
        } => Ok(Plan::Record(record::RecordArgs {
            out: out.clone(),
            interval: Duration::from_secs(interval),
            duration: duration.map(Duration::from_secs),
            count,
            format: format.map(Into::into),
        })),
        Command::Ping => single(Request::Ping, "ping".into()),
        Command::Status => single(Request::GetStatus, "status".into()),
        Command::Capabilities => single(Request::GetCapabilities, "capabilities".into()),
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
                format!(
                    "Shift mode -> {}{}",
                    format::shift_name(m),
                    duration.suffix()
                ),
            ),
        },
        Command::Budget { budget, duration } => {
            let budget = NoiseBudget::from(budget);
            single(
                Request::SetNoiseBudget {
                    budget,
                    duration: duration.to_override(),
                },
                format!(
                    "Noise budget -> {}{}",
                    format::budget_name(budget),
                    duration.suffix()
                ),
            )
        }
        Command::Boost { state, duration } => match state {
            SwitchArg::Toggle => Ok(Plan::ToggleBoost { duration }),
            SwitchArg::On | SwitchArg::Off => {
                Ok(boost_plan(state == SwitchArg::On, duration, None))
            }
        },
        Command::Reload => single(Request::ReloadConfig, "config reloaded".into()),
        Command::ChargeLimit {
            value,
            target,
            revert,
        } => match (value, target, revert) {
            (ChargeArg::TopUp, target, revert) => {
                let t = target.unwrap_or(100);
                single(
                    Request::StartTopUp {
                        target_pct: target,
                        revert_pct: revert,
                    },
                    match revert {
                        Some(r) => format!("Charge limit top-up -> {t}% (then {r}%)"),
                        None => format!("Charge limit top-up -> {t}%"),
                    },
                )
            }
            (_, Some(_), _) => {
                Err("target percentage only applies to `charge-limit top-up`".into())
            }
            (_, None, Some(_)) => Err("--revert only applies to `charge-limit top-up`".into()),
            (ChargeArg::Percent(p), None, None) => single(
                Request::SetChargeLimit { percent: p },
                format!("Charge limit -> {p}%"),
            ),
            (ChargeArg::CancelTopUp, None, None) => {
                single(Request::CancelTopUp, "Charge limit top-up cancelled".into())
            }
        },
        Command::Kbd { level } => single(
            Request::SetKeyboardBacklight { level },
            format!("Keyboard backlight -> {}", format::kbd_level_name(level)),
        ),
        Command::FnSwap { state } => match state {
            SwitchArg::Toggle => Ok(Plan::ToggleFnSwap),
            SwitchArg::On | SwitchArg::Off => Ok(fn_swap_plan(state == SwitchArg::On, None)),
        },
        Command::Watch { interval } => Ok(Plan::Watch {
            interval: Duration::from_secs(interval),
        }),
        Command::Hint {
            ref source,
            budget,
            ttl,
        } => {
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
        label: format!(
            "Cooler boost -> {}{}{from}",
            format::on_off(enabled),
            duration.suffix()
        ),
    }
}

fn fn_swap_plan(swapped: bool, toggled_from: Option<bool>) -> Plan {
    let from = toggled_from
        .map(|b| format!(" (toggled from {})", format::on_off(b)))
        .unwrap_or_default();
    Plan::Single {
        request: Request::SetFnSwap { swapped },
        label: format!("Win/Fn swap -> {}{from}", format::on_off(swapped)),
    }
}

// ---------------------------------------------------------------------------
// Output
// ---------------------------------------------------------------------------

/// Writes to `out`; a closed stdout (e.g. `msi-ec status | Select -First 1`)
/// is not an error worth reporting, so failures just return `false`.
fn emit_to(out: &mut dyn Write, text: &str) -> bool {
    out.write_all(text.as_bytes())
        .and_then(|_| out.flush())
        .is_ok()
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
            | (
                Request::GetStatus,
                Response::Status(_) | Response::Standby(_)
            )
            | (Request::VerifyState, Response::Verified(_))
            | (Request::PushContextHint(_), Response::HintAccepted)
            | (
                Request::ReloadConfig | Request::SaveConfig { .. },
                Response::ConfigReloaded { .. }
            )
            | (
                Request::ProbeHardware | Request::ProbeHardwareEx { .. },
                Response::ProbeReport { .. }
            )
            | (Request::GetCapabilities, Response::Capabilities(_))
            | (Request::OnboardVerify { .. }, Response::OnboardVerified(_))
            | (Request::OnboardStartTrial { .. }, Response::TrialStarted(_))
            | (Request::OnboardCommit, Response::BoardCommitted { .. })
            | (Request::OnboardRevert, Response::BoardReverted { .. })
            | (
                Request::OnboardTestFeature { .. },
                Response::FeatureTested(_)
            )
            | (
                Request::OnboardSetFeature { .. },
                Response::FeatureUpdated { .. }
            )
            | (
                Request::SetAutoMode
                    | Request::SetShiftMode { .. }
                    | Request::SetNoiseBudget { .. }
                    | Request::SetCoolerBoost { .. }
                    | Request::SetChargeLimit { .. }
                    | Request::StartTopUp { .. }
                    | Request::CancelTopUp
                    | Request::SetKeyboardBacklight { .. }
                    | Request::SetFnSwap { .. },
                Response::Applied(_)
            )
            | (_, Response::Error(_))
    );

    if json {
        emit(&json_line(resp));
    } else {
        match resp {
            _ if !expected => eprintln!("error: unexpected response from daemon: {resp:?}"),
            Response::Pong {
                version,
                protocol_version,
            } => {
                emit(&format!(
                    "pong: msi-oxide-ec daemon v{version} (protocol v{protocol_version}) on {pipe}\n"
                ));
                if *protocol_version != WIRE_PROTOCOL_VERSION {
                    eprintln!(
                        "warning: daemon speaks wire protocol v{protocol_version}, this client v{WIRE_PROTOCOL_VERSION}; \
                         some commands may be unsupported"
                    );
                } else if version != PROTOCOL_VERSION {
                    eprintln!(
                        "note: daemon v{version} differs from this client (v{PROTOCOL_VERSION})"
                    );
                }
            }
            Response::Status(s) => {
                emit(&format::render_status(s));
                if let Some(w) = &s.state_warning {
                    eprintln!("warning: {w}");
                }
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
            Response::ConfigReloaded { note } => {
                emit(&match note {
                    Some(n) => format!("{label}: {n}\n"),
                    None => format!("{label}\n"),
                });
            }
            Response::ProbeReport { draft_toml, .. } => {
                emit(draft_toml);
            }
            Response::Capabilities(c) => {
                emit(&format::render_capabilities(c));
            }
            Response::Standby(s) => {
                emit(&format::render_standby(s));
            }
            Response::OnboardVerified(v) => {
                emit(&format!(
                    "write_checks_ok={}, detected_rpm_formula={:?}, cpu_raw={} -> {}\n",
                    v.write_checks_ok, v.detected_rpm_formula, v.cpu_raw_before, v.cpu_raw_during
                ));
            }
            Response::TrialStarted(t) => {
                emit(&format!(
                    "Trial Mode started for {} ({}): {}s remaining\n",
                    t.board_id, t.firmware, t.remaining_secs
                ));
            }
            Response::BoardCommitted {
                path,
                board_id,
                firmware,
            } => {
                emit(&format!(
                    "Committed draft board {board_id} ({firmware}) to {path}\n"
                ));
            }
            Response::BoardReverted { note } => {
                emit(&format!("{note}\n"));
            }
            Response::FeatureTested(r) => {
                emit(&format!(
                    "{:?} @ 0x{:02X}: candidate={}, writable={}, restored={} \
                     (0x{:02X} -> 0x{:02X} read 0x{:02X}, restored 0x{:02X}): {}\n",
                    r.feature,
                    r.reg,
                    r.passive_candidate,
                    r.writable,
                    r.restored,
                    r.original,
                    r.test_value,
                    r.read_back,
                    r.restored_value,
                    r.note
                ));
            }
            Response::FeatureUpdated {
                feature,
                enabled,
                path,
                note,
            } => {
                emit(&format!(
                    "{feature:?} {} in {path}: {note}\n",
                    if *enabled { "enabled" } else { "disabled" }
                ));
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

/// Saves and renders a `probe_hardware` response. Non-probe responses
/// (errors) go through [`report`].
fn probe_output(
    out: &mut dyn Write,
    json: bool,
    markdown_only: bool,
    out_toml: Option<&Path>,
    out_md: Option<&Path>,
    pipe: &str,
    resp: &Response,
) -> u8 {
    let Response::ProbeReport {
        draft_toml,
        markdown,
        firmware,
        board_id,
        fan_count,
        ..
    } = resp
    else {
        return report(out, json, &Request::ProbeHardware, "probe", pipe, resp);
    };
    let mut code = 0;
    let mut saved = Vec::new();
    for (path, text, what) in [
        (out_toml, draft_toml, "draft board profile"),
        (out_md, markdown, "Markdown report"),
    ] {
        let Some(path) = path else { continue };
        match std::fs::write(path, text) {
            Ok(()) => saved.push(format!("{what} written to {}\n", path.display())),
            Err(e) => {
                eprintln!("error: cannot write {what} to {}: {e}", path.display());
                code = EXIT_FAILURE;
            }
        }
    }
    if json {
        emit_to(out, &json_line(resp));
        return code;
    }
    let plural = if *fan_count == 1 { "" } else { "s" };
    let mut text = format!("Probed {board_id} (EC firmware {firmware}, {fan_count} fan{plural}); nothing was written to the EC.\n");
    for s in &saved {
        text.push_str(s);
    }
    if markdown_only {
        text = markdown.clone();
    } else if out_toml.is_none() {
        text.push('\n');
        text.push_str(draft_toml);
    }
    emit_to(out, &text);
    code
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
        Plan::Probe {
            out_toml,
            out_md,
            markdown,
        } => match connect(pipe).and_then(|mut c| c.call(&Request::ProbeHardware)) {
            Ok(resp) => probe_output(
                stdout,
                json,
                markdown,
                out_toml.as_deref(),
                out_md.as_deref(),
                pipe,
                &resp,
            ),
            Err(e) => report_client_error(stdout, json, &e),
        },
        Plan::Tune(args) => tune::run_tune(stdout, json, pipe, &args),
        Plan::Onboard(args) => onboard::run_onboard(stdout, json, pipe, &args),
        Plan::Doctor { bundle } => doctor::run_doctor(stdout, json, pipe, bundle.as_deref()),
        Plan::Record(args) => record::run_record(stdout, json, pipe, &args),
        Plan::Single { request, label } => match connect(pipe).and_then(|mut c| c.call(&request)) {
            Ok(resp) => report(stdout, json, &request, &label, pipe, &resp),
            Err(e) => report_client_error(stdout, json, &e),
        },
        Plan::ToggleBoost { duration } => toggle(
            stdout,
            json,
            pipe,
            |s| Some(s.telemetry.cooler_boost),
            |cur| boost_plan(!cur, duration, Some(cur)),
        ),
        Plan::ToggleFnSwap => toggle(
            stdout,
            json,
            pipe,
            |s| s.telemetry.fn_swapped,
            |cur| fn_swap_plan(!cur, Some(cur)),
        ),
    }
}

/// Reads the current state via `GetStatus`, then sends the plan built from it.
fn toggle(
    out: &mut dyn Write,
    json: bool,
    pipe: &str,
    current: impl Fn(&StatusSnapshot) -> Option<bool>,
    flip: impl Fn(bool) -> Plan,
) -> u8 {
    let mut c = match connect(pipe) {
        Ok(c) => c,
        Err(e) => return report_client_error(out, json, &e),
    };
    let cur = match c.call(&Request::GetStatus) {
        Ok(Response::Status(s)) => current(&s),
        Ok(Response::Standby(_)) => {
            let resp = Response::error(
                msi_ec_protocol::error_codes::STANDBY_MODE,
                "daemon is in Standby Mode (no active board profile); run `msi-ec onboard`",
            );
            return report(out, json, &Request::GetStatus, "status", pipe, &resp);
        }
        Ok(other) => return report(out, json, &Request::GetStatus, "status", pipe, &other),
        Err(e) => return report_client_error(out, json, &e),
    };
    let Some(cur) = cur else {
        let resp = Response::error(
            msi_ec_protocol::error_codes::UNSUPPORTED,
            "the daemon does not report this setting's current state, so it cannot be toggled",
        );
        return report(out, json, &Request::GetStatus, "status", pipe, &resp);
    };
    let Plan::Single { request, label } = flip(cur) else {
        unreachable!("toggle plans are always Plan::Single")
    };
    match c.call(&request) {
        Ok(resp) => report(out, json, &request, &label, pipe, &resp),
        Err(e) => report_client_error(out, json, &e),
    }
}

/// Best-effort: enable ANSI escape processing on legacy Windows consoles.
#[cfg(windows)]
fn enable_ansi() -> bool {
    use windows::Win32::System::Console::{
        GetConsoleMode, GetStdHandle, SetConsoleMode, CONSOLE_MODE,
        ENABLE_VIRTUAL_TERMINAL_PROCESSING, STD_OUTPUT_HANDLE,
    };
    // SAFETY: plain console API calls on this process's stdout handle.
    unsafe {
        let Ok(h) = GetStdHandle(STD_OUTPUT_HANDLE) else {
            return false;
        };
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
                        Response::Standby(s) => format::render_standby(&s),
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
    fn phase6_requests() {
        assert_eq!(request_of(&["reload"]), Request::ReloadConfig);
        assert_eq!(
            request_of(&["charge-limit", "80"]),
            Request::SetChargeLimit { percent: 80 }
        );
        assert_eq!(
            request_of(&["charge-limit", "50"]),
            Request::SetChargeLimit { percent: 50 }
        );
        assert_eq!(
            request_of(&["charge-limit", "100%"]),
            Request::SetChargeLimit { percent: 100 }
        );
        assert_eq!(
            request_of(&["charge-limit", "top-up"]),
            Request::StartTopUp {
                target_pct: None,
                revert_pct: None
            }
        );
        assert_eq!(
            request_of(&["charge-limit", "top-up", "75"]),
            Request::StartTopUp {
                target_pct: Some(75),
                revert_pct: None
            }
        );
        assert_eq!(
            request_of(&["charge-limit", "top-up", "75", "--revert", "60"]),
            Request::StartTopUp {
                target_pct: Some(75),
                revert_pct: Some(60)
            }
        );
        assert_eq!(
            request_of(&["charge-limit", "top-up", "--revert", "70"]),
            Request::StartTopUp {
                target_pct: None,
                revert_pct: Some(70)
            }
        );
        assert_eq!(
            request_of(&["charge-limit", "cancel-top-up"]),
            Request::CancelTopUp
        );
        match plan_of(&["charge-limit", "top-up", "--revert", "60"]) {
            Plan::Single { label, .. } => {
                assert_eq!(label, "Charge limit top-up -> 100% (then 60%)")
            }
            other => panic!("{other:?}"),
        }
        match plan_of(&["charge-limit", "top-up", "75", "--revert", "60"]) {
            Plan::Single { label, .. } => {
                assert_eq!(label, "Charge limit top-up -> 75% (then 60%)")
            }
            other => panic!("{other:?}"),
        }
        for (arg, level) in [
            ("0", 0),
            ("off", 0),
            ("1", 1),
            ("low", 1),
            ("2", 2),
            ("med", 2),
            ("medium", 2),
            ("3", 3),
            ("HIGH", 3),
        ] {
            assert_eq!(
                request_of(&["kbd", arg]),
                Request::SetKeyboardBacklight { level },
                "{arg}"
            );
        }
        match plan_of(&["kbd", "med"]) {
            Plan::Single { label, .. } => assert_eq!(label, "Keyboard backlight -> 2 (med)"),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            request_of(&["fn-swap", "on"]),
            Request::SetFnSwap { swapped: true }
        );
        assert_eq!(
            request_of(&["fn-swap", "off"]),
            Request::SetFnSwap { swapped: false }
        );
        assert_eq!(plan_of(&["fn-swap", "toggle"]), Plan::ToggleFnSwap);
        match fn_swap_plan(true, Some(false)) {
            Plan::Single { request, label } => {
                assert_eq!(request, Request::SetFnSwap { swapped: true });
                assert_eq!(label, "Win/Fn swap -> ON (toggled from off)");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn phase6_usage_errors() {
        let kind = |args: &[&str]| parse(args).unwrap_err().kind();
        assert_eq!(kind(&["charge-limit"]), ErrorKind::MissingRequiredArgument);
        for bad in ["49", "101", "0", "sixty", "top"] {
            assert_eq!(
                kind(&["charge-limit", bad]),
                ErrorKind::ValueValidation,
                "{bad}"
            );
        }
        assert_eq!(
            kind(&["charge-limit", "top-up", "--revert", "40"]),
            ErrorKind::ValueValidation
        );
        assert_eq!(kind(&["kbd", "4"]), ErrorKind::ValueValidation);
        assert_eq!(kind(&["kbd", "max"]), ErrorKind::ValueValidation);
        assert_eq!(kind(&["fn-swap", "maybe"]), ErrorKind::InvalidValue);
        assert_eq!(kind(&["reload", "now"]), ErrorKind::UnknownArgument);
        // --revert only makes sense with top-up.
        let c = parse(&["charge-limit", "80", "--revert", "60"]).unwrap();
        assert!(plan(&c.command).unwrap_err().contains("--revert"));
        let c = parse(&["charge-limit", "cancel-top-up", "--revert", "60"]).unwrap();
        assert!(plan(&c.command).is_err());
        let c = parse(&["charge-limit", "80", "75"]).unwrap();
        assert!(plan(&c.command).unwrap_err().contains("top-up"));
    }

    #[test]
    fn phase6_report_exit_codes() {
        let pipe = PIPE_NAME;
        let run = |json: bool, req: &Request, resp: Response| {
            let mut out = Vec::new();
            let code = report(&mut out, json, req, "config reloaded", pipe, &resp);
            (code, String::from_utf8(out).unwrap())
        };
        let ok = Response::ConfigReloaded {
            note: Some("reloaded x".into()),
        };
        assert_eq!(
            run(false, &Request::ReloadConfig, ok.clone()),
            (0, "config reloaded: reloaded x\n".into())
        );
        assert_eq!(run(true, &Request::ReloadConfig, ok.clone()).0, 0);
        assert_eq!(
            run(
                false,
                &Request::ReloadConfig,
                Response::error("invalid_config", "bad")
            )
            .0,
            EXIT_FAILURE
        );
        // Wrong response type for the request.
        assert_eq!(run(false, &Request::Ping, ok).0, EXIT_FAILURE);
        let empty = Response::Applied(msi_ec_protocol::VerificationReceipt::from_operations(
            vec![],
        ));
        for req in [
            Request::SetChargeLimit { percent: 60 },
            Request::StartTopUp {
                target_pct: None,
                revert_pct: None,
            },
            Request::CancelTopUp,
            Request::SetKeyboardBacklight { level: 1 },
            Request::SetFnSwap { swapped: true },
        ] {
            assert_eq!(run(false, &req, empty.clone()).0, 0, "{req:?}");
        }
    }

    #[test]
    fn probe_plan_and_output() {
        assert_eq!(
            plan_of(&["probe"]),
            Plan::Probe {
                out_toml: None,
                out_md: None,
                markdown: false
            }
        );
        assert_eq!(
            plan_of(&[
                "probe",
                "--out-toml",
                "a.toml",
                "--out-md",
                "r.md",
                "--markdown"
            ]),
            Plan::Probe {
                out_toml: Some("a.toml".into()),
                out_md: Some("r.md".into()),
                markdown: true
            }
        );
        let resp = Response::ProbeReport {
            draft_toml: "board_id = \"MS-14C4\"\n".into(),
            markdown: "## Hardware report\n".into(),
            firmware: "14C4EMS1.116".into(),
            board_id: "MS-14C4".into(),
            fan_count: 1,
            probe_id: None,
        };
        let run = |json: bool, md: bool, t: Option<&Path>, m: Option<&Path>, resp: &Response| {
            let mut out = Vec::new();
            let code = probe_output(&mut out, json, md, t, m, PIPE_NAME, resp);
            (code, String::from_utf8(out).unwrap())
        };
        let (code, text) = run(false, false, None, None, &resp);
        assert_eq!(code, 0);
        assert!(
            text.starts_with("Probed MS-14C4 (EC firmware 14C4EMS1.116, 1 fan)"),
            "{text}"
        );
        assert!(text.ends_with("board_id = \"MS-14C4\"\n"));
        assert_eq!(
            run(false, true, None, None, &resp).1,
            "## Hardware report\n"
        );
        let (_, j) = run(true, false, None, None, &resp);
        assert_eq!(msi_ec_protocol::decode_line::<Response>(&j).unwrap(), resp);

        let dir = std::env::temp_dir().join(format!("msi-ec-cli-probe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (t, m) = (dir.join("ms-14c4.toml"), dir.join("report.md"));
        let (code, text) = run(false, false, Some(&t), Some(&m), &resp);
        assert_eq!(code, 0);
        assert!(
            text.contains("draft board profile written to") && !text.contains("board_id ="),
            "{text}"
        );
        assert_eq!(
            std::fs::read_to_string(&t).unwrap(),
            "board_id = \"MS-14C4\"\n"
        );
        assert_eq!(std::fs::read_to_string(&m).unwrap(), "## Hardware report\n");
        // Unwritable path: still prints, exits 1.
        let bad = dir.join("missing-dir").join("x.toml");
        assert_eq!(run(false, false, Some(&bad), None, &resp).0, EXIT_FAILURE);
        let _ = std::fs::remove_dir_all(&dir);
        // Daemon errors map like every other command.
        assert_eq!(
            run(false, false, None, None, &Response::error("backend", "x")).0,
            EXIT_FAILURE
        );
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
        assert_eq!(
            plan_of(&["watch"]),
            Plan::Watch {
                interval: Duration::from_secs(2)
            }
        );
        assert_eq!(
            plan_of(&["watch", "--interval", "5"]),
            Plan::Watch {
                interval: Duration::from_secs(5)
            }
        );
        assert_eq!(
            plan_of(&["watch", "-i", "1m"]),
            Plan::Watch {
                interval: Duration::from_secs(60)
            }
        );
    }

    #[test]
    fn usage_errors() {
        let kind = |args: &[&str]| parse(args).unwrap_err().kind();
        assert_eq!(
            kind(&[]),
            ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
        );
        assert_eq!(kind(&["mode", "turbo"]), ErrorKind::InvalidValue);
        assert_eq!(
            kind(&["mode", "silent", "--for", "0"]),
            ErrorKind::ValueValidation
        );
        assert_eq!(
            kind(&["mode", "silent", "--for", "soon"]),
            ErrorKind::ValueValidation
        );
        assert_eq!(
            kind(&["mode", "silent", "--for", "5m", "--until-idle"]),
            ErrorKind::ArgumentConflict
        );
        assert_eq!(kind(&["budget", "loud"]), ErrorKind::InvalidValue);
        assert_eq!(kind(&["boost", "maybe"]), ErrorKind::InvalidValue);
        assert_eq!(
            kind(&["hint", "--source", "x", "--budget", "quiet"]),
            ErrorKind::MissingRequiredArgument
        );
        assert_eq!(
            kind(&["hint", "--source", "x", "--budget", "quiet", "--ttl", "0"]),
            ErrorKind::ValueValidation
        );
        assert_eq!(
            kind(&["watch", "--interval", "0"]),
            ErrorKind::ValueValidation
        );
        assert_eq!(kind(&["status", "--pipe"]), ErrorKind::InvalidValue);
        assert_eq!(
            kind(&["tune", "--apply", "--dry-run"]),
            ErrorKind::ArgumentConflict
        );
        assert_eq!(
            kind(&["onboard", "--duration", "600"]),
            ErrorKind::ValueValidation
        );
        assert_eq!(
            kind(&["onboard", "--duration", "29"]),
            ErrorKind::ValueValidation
        );
        assert!(parse(&["onboard", "--duration", "300"]).is_ok());
        for pair in [
            ["--verify-only", "--start-trial"],
            ["--verify-only", "--export-only"],
            ["--verify-only", "--commit"],
            ["--start-trial", "--revert"],
            ["--export-only", "--commit"],
            ["--commit", "--revert"],
        ] {
            assert_eq!(
                kind(&["onboard", pair[0], pair[1]]),
                ErrorKind::ArgumentConflict,
                "{pair:?}"
            );
        }
        assert_eq!(
            kind(&["onboard", "--formula", "linear-factor"]),
            ErrorKind::MissingRequiredArgument
        );
        match plan_of(&[
            "onboard",
            "--start-trial",
            "--formula",
            "linear-factor",
            "--duration",
            "120",
        ]) {
            Plan::Onboard(a) => {
                assert!(a.start_trial && !a.verify_only && !a.export_only);
                assert_eq!(a.formula, Some(RpmFormulaWire::LinearFactor));
                assert_eq!(a.duration, 120);
            }
            other => panic!("unexpected plan {other:?}"),
        }
        match plan_of(&["onboard", "--verify-only", "--no-ec-dump"]) {
            Plan::Onboard(a) => assert!(a.verify_only && a.no_ec_dump),
            other => panic!("unexpected plan {other:?}"),
        }

        // Semantic errors caught after parsing.
        let auto_with_duration = parse(&["mode", "auto", "--for", "5m"]).unwrap();
        assert!(plan(&auto_with_duration.command)
            .unwrap_err()
            .contains("mode auto"));
        let auto_until_idle = parse(&["mode", "auto", "--until-idle"]).unwrap();
        assert!(plan(&auto_until_idle.command).is_err());
        let blank_source =
            parse(&["hint", "--source", " ", "--budget", "quiet", "--ttl", "5"]).unwrap();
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
            assert_eq!(
                run(json, &set, Response::Applied(bad.clone())).0,
                EXIT_FAILURE
            );
            assert_eq!(
                run(json, &Request::VerifyState, Response::Verified(ok.clone())).0,
                0
            );
            assert_eq!(
                run(json, &Request::VerifyState, Response::Verified(bad.clone())).0,
                EXIT_FAILURE
            );
            assert_eq!(
                run(json, &set, Response::error("backend", "boom")).0,
                EXIT_FAILURE
            );
            // Mismatched response type.
            assert_eq!(
                run(json, &Request::Ping, Response::HintAccepted).0,
                EXIT_FAILURE
            );
            let mut out = Vec::new();
            assert_eq!(
                report_client_error(&mut out, json, &ClientError::NotRunning(pipe.into())),
                EXIT_UNREACHABLE
            );
            if json {
                let line = String::from_utf8(out).unwrap();
                let Response::Error(e) = msi_ec_protocol::decode_line(&line).unwrap() else {
                    panic!()
                };
                assert_eq!(e.code, "daemon_not_running");
            } else {
                assert!(out.is_empty(), "human errors go to stderr");
            }
        }

        // Human output: rendered tables; --json: exactly one parseable line.
        let (_, text) = run(false, &set, Response::Applied(ok.clone()));
        assert!(text.starts_with("Shift mode -> Silent: VERIFIED"), "{text}");
        let (_, text) = run(false, &Request::Ping, Response::pong());
        assert_eq!(
            text,
            format!(
                "pong: msi-oxide-ec daemon v{PROTOCOL_VERSION} (protocol v{WIRE_PROTOCOL_VERSION}) on {pipe}\n"
            )
        );
        // get_capabilities: plan + formatted output.
        assert_eq!(
            plan_of(&["capabilities"]),
            Plan::Single {
                request: Request::GetCapabilities,
                label: "capabilities".into()
            }
        );
        assert_eq!(parse(&["caps"]).unwrap().command, Command::Capabilities);
        let caps = msi_ec_protocol::BoardCapabilities {
            board_id: "MS-14C4".into(),
            model: "Prestige 14".into(),
            firmware: "14C4EMS1.116".into(),
            fan_count: 1,
            min_speed: 0,
            max_speed: 150,
            has_gpu_fan: false,
            gpu_curve_writable: false,
            charge_limit_range: Some((50, 100)),
            keyboard_backlight_max: Some(3),
            has_fn_swap: true,
            has_webcam: false,
            has_usb_share: false,
            gpu_speed_range: None,
        };
        let (code, text) = run(
            false,
            &Request::GetCapabilities,
            Response::Capabilities(caps),
        );
        assert_eq!(code, 0);
        assert!(text.contains("Charge Limit  50-100%"), "{text}");
        assert_eq!(
            run(false, &Request::GetCapabilities, Response::HintAccepted).0,
            EXIT_FAILURE
        );
        let (_, text) = run(true, &set, Response::Applied(bad.clone()));
        assert_eq!(text.lines().count(), 1);
        assert_eq!(
            msi_ec_protocol::decode_line::<Response>(&text).unwrap(),
            Response::Applied(bad)
        );
        // Error responses print nothing on stdout in human mode.
        assert_eq!(run(false, &set, Response::error("backend", "boom")).1, "");
    }
}
