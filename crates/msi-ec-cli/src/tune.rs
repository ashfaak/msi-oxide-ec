use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

use msi_ec_core::tune::{build_sweep_curve, compute_calibration, RpmSample};
use msi_ec_core::DaemonConfig;
use msi_ec_protocol::{FanCurveSpec, FanTarget, Request, Response, StatusSnapshot};

use crate::client::PipeClient;
use crate::{connect, emit_to, report, report_client_error, EXIT_FAILURE};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TuneArgs {
    pub sweep: bool,
    pub dry_run: bool,
    pub apply: bool,
    pub out: Option<PathBuf>,
}

struct AutoRestoreGuard<'a> {
    pipe: &'a str,
    active: bool,
}

impl Drop for AutoRestoreGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            if let Ok(mut c) = connect(self.pipe) {
                let _ = c.call(&Request::SetAutoMode);
            }
        }
    }
}

fn fetch_status(
    client: &mut PipeClient,
    out: &mut dyn Write,
    json: bool,
    pipe: &str,
) -> Result<StatusSnapshot, u8> {
    match client.call(&Request::GetStatus) {
        Ok(Response::Status(s)) => Ok(s),
        Ok(Response::Standby(_)) => {
            let resp = Response::error(
                msi_ec_protocol::error_codes::STANDBY_MODE,
                "daemon is in Standby Mode (no active board profile); run `msi-ec onboard`",
            );
            Err(report(
                out,
                json,
                &Request::GetStatus,
                "status",
                pipe,
                &resp,
            ))
        }
        Ok(other) => Err(report(
            out,
            json,
            &Request::GetStatus,
            "status",
            pipe,
            &other,
        )),
        Err(e) => Err(report_client_error(out, json, &e)),
    }
}

pub fn run_tune(out: &mut dyn Write, json: bool, pipe: &str, args: &TuneArgs) -> u8 {
    let mut client = match connect(pipe) {
        Ok(c) => c,
        Err(e) => return report_client_error(out, json, &e),
    };

    let sample_count = if args.dry_run { 1 } else { 3 };
    let mut temp_sum: u32 = 0;
    let mut rpm_sum: u32 = 0;
    for i in 0..sample_count {
        if i > 0 {
            std::thread::sleep(Duration::from_secs(1));
        }
        let s = match fetch_status(&mut client, out, json, pipe) {
            Ok(s) => s,
            Err(code) => return code,
        };
        temp_sum += u32::from(s.telemetry.cpu_temp_c);
        rpm_sum += u32::from(s.telemetry.fan_rpm);
    }
    let idle_temp_c = (temp_sum / sample_count) as u8;
    let idle_rpm = (rpm_sum / sample_count) as u16;

    let mut samples = Vec::new();
    if args.sweep && !args.dry_run {
        if !json {
            emit_to(
                out,
                "Running safe 4-step fan sweep (25%, 40%, 55%, 70%) with 85 °C thermal backstop...\n",
            );
        }
        let mut guard = AutoRestoreGuard { pipe, active: true };
        for duty in [25u8, 40, 55, 70] {
            let req = Request::PreviewCurve {
                curve: FanCurveSpec::from(build_sweep_curve(duty)),
                ttl_secs: 10,
                fan: FanTarget::Cpu,
            };
            match client.call(&req) {
                Ok(Response::Applied(r)) if r.verified => {}
                Ok(other) => return report(out, json, &req, "preview_curve", pipe, &other),
                Err(e) => return report_client_error(out, json, &e),
            }
            std::thread::sleep(Duration::from_millis(3500));
            let s = match fetch_status(&mut client, out, json, pipe) {
                Ok(s) => s,
                Err(code) => return code,
            };
            samples.push(RpmSample {
                duty_pct: duty,
                rpm: s.telemetry.fan_rpm,
                temp_c: s.telemetry.cpu_temp_c,
            });
            if s.telemetry.cpu_temp_c >= 88 {
                if !json {
                    eprintln!(
                        "warning: CPU reached {} °C; stopping sweep early",
                        s.telemetry.cpu_temp_c
                    );
                }
                break;
            }
        }
        guard.active = false;
        let _ = client.call(&Request::SetAutoMode);
    }

    let result = compute_calibration(idle_temp_c, idle_rpm, &samples, &DaemonConfig::default());
    let snippet = result.to_toml_snippet();

    if let Some(path) = &args.out {
        if let Err(e) = std::fs::write(path, &snippet) {
            eprintln!("error: failed to write {}: {e}", path.display());
            return EXIT_FAILURE;
        }
    }

    let mut applied_note: Option<String> = None;
    if args.apply && !args.dry_run {
        let mut cfg = match std::fs::read_to_string(crate::doctor::DAEMON_CONFIG_PATH) {
            Ok(raw) => match DaemonConfig::from_toml_str(&raw) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!(
                        "error: existing {} is invalid: {e}",
                        crate::doctor::DAEMON_CONFIG_PATH
                    );
                    return EXIT_FAILURE;
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => DaemonConfig::default(),
            Err(e) => {
                eprintln!(
                    "error: failed to read {}: {e}",
                    crate::doctor::DAEMON_CONFIG_PATH
                );
                return EXIT_FAILURE;
            }
        };
        cfg.quiet_max_rpm = result.recommended_quiet_max_rpm;
        cfg.balanced_max_rpm = result.recommended_balanced_max_rpm;
        cfg.quiet_anchor = result.recommended_quiet_anchor;
        cfg.max_anchor = result.recommended_max_anchor;
        let toml = match cfg.to_toml_string() {
            Ok(s) => s,
            Err(e) => {
                eprintln!("error: failed to serialize config: {e}");
                return EXIT_FAILURE;
            }
        };
        let req = Request::SaveConfig { toml };
        match client.call(&req) {
            Ok(Response::ConfigReloaded { note }) => {
                applied_note = Some(note.unwrap_or_else(|| {
                    format!("saved and reloaded {}", crate::doctor::DAEMON_CONFIG_PATH)
                }));
            }
            Ok(other) => return report(out, json, &req, "tune --apply", pipe, &other),
            Err(e) => return report_client_error(out, json, &e),
        }
    }

    if json {
        match serde_json::to_string(&result) {
            Ok(line) => {
                emit_to(out, &format!("{line}\n"));
            }
            Err(e) => {
                eprintln!("error: serialize calibration result: {e}");
                return EXIT_FAILURE;
            }
        }
        return 0;
    }

    emit_to(out, "Acoustic calibration summary\n");
    emit_to(
        out,
        &format!("  Idle baseline     {idle_temp_c} °C  ({idle_rpm} RPM)\n"),
    );
    if !result.samples.is_empty() {
        emit_to(out, "  Measured sweep:\n");
        for sample in &result.samples {
            emit_to(
                out,
                &format!(
                    "    {:>3}% -> {:>4} RPM  ({} °C)\n",
                    sample.duty_pct, sample.rpm, sample.temp_c
                ),
            );
        }
    }
    emit_to(
        out,
        &format!(
            "  Recommended caps  quiet_max_rpm = {}, balanced_max_rpm = {}\n\n",
            result.recommended_quiet_max_rpm, result.recommended_balanced_max_rpm
        ),
    );
    emit_to(out, &snippet);
    if let Some(path) = &args.out {
        emit_to(out, &format!("\nSaved snippet to {}\n", path.display()));
    }
    if let Some(note) = applied_note {
        emit_to(out, &format!("\nApplied to daemon: {note}\n"));
    } else {
        emit_to(
            out,
            "\nMerge the snippet into C:\\ProgramData\\msi-oxide-ec\\config.toml and run `msi-ec reload` (or pass `--apply`).\n",
        );
    }
    0
}
