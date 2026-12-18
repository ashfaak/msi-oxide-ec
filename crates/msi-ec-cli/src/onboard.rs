//! `msi-ec onboard`: guided onboarding for unsupported MSI laptops.

use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::time::Duration;

use msi_ec_protocol::{
    error_codes, OnboardVerifyReport, Request, Response, RpmFormulaWire, StatusSnapshot,
};

use crate::client::PipeClient;
use crate::doctor::{read_redacted_daemon_log_tail, redact_sensitive};
use crate::{connect, emit_to, report, report_client_error, EXIT_FAILURE};

const ISSUE_BASE_URL: &str = "https://github.com/Ashfaak/msi-oxide-ec/issues/new";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OnboardArgs {
    pub no_ec_dump: bool,
    pub revert: bool,
    pub commit: bool,
    pub bundle: Option<PathBuf>,
    pub duration: u32,
    pub non_interactive: bool,
}

fn sanitize_slug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut last_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "msi-board".into()
    } else {
        out
    }
}

fn url_encode_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() * 2);
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub fn build_issue_url(board_id: &str, firmware: &str) -> String {
    let title = format!("Board support: {board_id} ({firmware})");
    format!(
        "{ISSUE_BASE_URL}?template=board-probe.yml&title={}",
        url_encode_component(&title)
    )
}

pub fn default_bundle_path(board_id: &str) -> PathBuf {
    PathBuf::from(format!(
        "msi-oxide-ec-onboarding-{}.md",
        sanitize_slug(board_id)
    ))
}

pub fn assemble_onboarding_bundle(
    board_id: &str,
    firmware: &str,
    probe_markdown: &str,
    verify: Option<&OnboardVerifyReport>,
    trial_status: Option<&StatusSnapshot>,
    log_tail: Option<&str>,
) -> String {
    let mut md = String::new();
    md.push_str(&format!(
        "# msi-oxide-ec Onboarding Bundle — {board_id}\n\n"
    ));
    md.push_str(
        "> **Privacy notice:** Local paths (`%USERPROFILE%`), Windows usernames, host/domain names, \
         `OneDrive - <Org>` segments, and Windows SIDs (`S-1-5-21-...`) have been automatically redacted. \
         Please skim this file before attaching it to a public GitHub issue.\n\n",
    );
    md.push_str(&format!("- **Board ID:** `{board_id}`\n"));
    md.push_str(&format!("- **EC Firmware:** `{firmware}`\n\n"));

    if let Some(v) = verify {
        md.push_str("## Write & RPM-Formula Verification\n\n");
        md.push_str(&format!("- **Write checks OK:** `{}`\n", v.write_checks_ok));
        md.push_str(&format!(
            "- **Detected RPM formula:** `{:?}` (ambiguous: `{}`)\n",
            v.detected_rpm_formula, v.ambiguous_rpm
        ));
        md.push_str(&format!(
            "- **CPU raw tach (before -> Cooler Boost pulse):** `{}` -> `{}`\n\n",
            v.cpu_raw_before, v.cpu_raw_during
        ));
        if !v.markdown.trim().is_empty() {
            md.push_str(&v.markdown);
            md.push_str("\n\n");
        }
    }

    md.push_str(probe_markdown);
    if !probe_markdown.ends_with('\n') {
        md.push('\n');
    }

    if let Some(st) = trial_status {
        md.push_str("\n## Trial Telemetry Snapshot\n\n```json\n");
        if let Ok(pretty) = serde_json::to_string_pretty(st) {
            md.push_str(&pretty);
        }
        md.push_str("\n```\n");
    }

    if let Some(tail) = log_tail {
        md.push_str(
            "\n<details>\n<summary>Redacted daemon log tail (up to 300 lines)</summary>\n\n```text\n",
        );
        md.push_str(tail);
        if !tail.ends_with('\n') {
            md.push('\n');
        }
        md.push_str("```\n\n</details>\n");
    }

    redact_sensitive(&md)
}

fn write_bundle_and_print_next_steps(
    out: &mut dyn Write,
    bundle_path: &PathBuf,
    board_id: &str,
    firmware: &str,
    content: &str,
) -> u8 {
    if let Some(parent) = bundle_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Err(e) = std::fs::write(bundle_path, content) {
        eprintln!(
            "error: failed to write onboarding bundle to {}: {e}",
            bundle_path.display()
        );
        return EXIT_FAILURE;
    }
    let issue_url = build_issue_url(board_id, firmware);
    emit_to(
        out,
        &format!(
            "\nOnboarding bundle written to: {}\n\
             Open this URL and drag-and-drop the .md file to share your board profile:\n  {issue_url}\n",
            bundle_path.display()
        ),
    );
    0
}

fn prompt_line(out: &mut dyn Write, prompt: &str) -> String {
    emit_to(out, prompt);
    let mut line = String::new();
    let stdin = std::io::stdin();
    let _ = stdin.lock().read_line(&mut line);
    line.trim().to_owned()
}

fn handle_admin_or_other_error(
    out: &mut dyn Write,
    json: bool,
    req: &Request,
    label: &str,
    pipe: &str,
    resp: &Response,
) -> u8 {
    if let Response::Error(e) = resp {
        if e.code == error_codes::ADMIN_REQUIRED && !json {
            emit_to(
                out,
                "Administrator privileges are required for this onboarding step.\n\
                 Re-run this command from an elevated PowerShell prompt (Run as Administrator).\n",
            );
            return EXIT_FAILURE;
        }
    }
    report(out, json, req, label, pipe, resp)
}

fn fetch_trial_status(client: &mut PipeClient) -> Option<StatusSnapshot> {
    match client.call(&Request::GetStatus) {
        Ok(Response::Status(s)) => Some(s),
        _ => None,
    }
}

pub fn run_onboard(out: &mut dyn Write, json: bool, pipe: &str, args: &OnboardArgs) -> u8 {
    if args.revert && args.commit {
        eprintln!("error: `--revert` and `--commit` cannot be used together");
        return 2;
    }

    let mut client = match connect(pipe) {
        Ok(c) => c,
        Err(e) => return report_client_error(out, json, &e),
    };

    if args.revert {
        let req = Request::OnboardRevert;
        return match client.call(&req) {
            Ok(resp) => {
                handle_admin_or_other_error(out, json, &req, "onboard --revert", pipe, &resp)
            }
            Err(e) => report_client_error(out, json, &e),
        };
    }

    if args.commit {
        let req = Request::OnboardCommit;
        return match client.call(&req) {
            Ok(resp) => {
                handle_admin_or_other_error(out, json, &req, "onboard --commit", pipe, &resp)
            }
            Err(e) => report_client_error(out, json, &e),
        };
    }

    if !json {
        match client.call(&Request::GetStatus) {
            Ok(Response::Standby(sb)) => {
                emit_to(
                    out,
                    &format!(
                        "Daemon is in Standby Mode (firmware={}, model={}). Starting guided onboarding...\n",
                        sb.firmware, sb.smbios_model
                    ),
                );
            }
            Ok(Response::Status(st)) if st.trial.is_some() => {
                emit_to(
                    out,
                    "Daemon is currently in Trial Mode; probing hardware...\n",
                );
            }
            Ok(Response::Status(st)) => {
                emit_to(
                    out,
                    &format!(
                        "Daemon is already Active on firmware {}. Running read-only probe & bundle export...\n",
                        st.telemetry.firmware
                    ),
                );
            }
            Ok(_) | Err(_) => {}
        }
    }

    let probe_req = Request::ProbeHardwareEx {
        include_ec_dump: !args.no_ec_dump,
    };
    let (draft_toml, probe_markdown, firmware, board_id, fan_count, probe_id) =
        match client.call(&probe_req) {
            Ok(Response::ProbeReport {
                draft_toml,
                markdown,
                firmware,
                board_id,
                fan_count,
                probe_id,
            }) => (
                draft_toml, markdown, firmware, board_id, fan_count, probe_id,
            ),
            Ok(other) => return report(out, json, &probe_req, "probe", pipe, &other),
            Err(e) => return report_client_error(out, json, &e),
        };

    let bundle_path = args
        .bundle
        .clone()
        .unwrap_or_else(|| default_bundle_path(&board_id));
    let log_tail = read_redacted_daemon_log_tail(300);

    let Some(probe_id) = probe_id else {
        let bundle = assemble_onboarding_bundle(
            &board_id,
            &firmware,
            &probe_markdown,
            None,
            None,
            log_tail.as_deref(),
        );
        if json {
            let _ = serde_json::to_writer(
                &mut *out,
                &serde_json::json!({
                    "board_id": board_id,
                    "firmware": firmware,
                    "fan_count": fan_count,
                    "draft_toml": draft_toml,
                    "bundle_path": bundle_path,
                }),
            );
            emit_to(out, "\n");
            let _ = std::fs::write(&bundle_path, bundle);
            return 0;
        }
        return write_bundle_and_print_next_steps(out, &bundle_path, &board_id, &firmware, &bundle);
    };

    let verify_req = Request::OnboardVerify {
        probe_id: probe_id.clone(),
        include_ec_dump: !args.no_ec_dump,
    };
    let verify_report = match client.call(&verify_req) {
        Ok(Response::OnboardVerified(v)) => {
            if !json {
                emit_to(
                    out,
                    &format!(
                        "Verification: write_checks_ok={}, detected_rpm_formula={:?}, cpu_raw={} -> {}\n",
                        v.write_checks_ok, v.detected_rpm_formula, v.cpu_raw_before, v.cpu_raw_during
                    ),
                );
            }
            Some(v)
        }
        Ok(Response::Error(e)) if e.code == error_codes::ADMIN_REQUIRED => {
            if !json {
                emit_to(
                    out,
                    "\nNote: Write-verification and Trial Mode require an elevated PowerShell prompt (Run as Administrator).\n\
                     Exporting the read-only probe bundle now so you can still inspect or share it.\n",
                );
            }
            let bundle = assemble_onboarding_bundle(
                &board_id,
                &firmware,
                &probe_markdown,
                None,
                None,
                log_tail.as_deref(),
            );
            if json {
                let _ = std::fs::write(&bundle_path, &bundle);
                emit_to(
                    out,
                    &format!(
                        "{}\n",
                        serde_json::json!({
                            "admin_required": true,
                            "board_id": board_id,
                            "firmware": firmware,
                            "bundle_path": bundle_path,
                        })
                    ),
                );
                return 0;
            }
            return write_bundle_and_print_next_steps(
                out,
                &bundle_path,
                &board_id,
                &firmware,
                &bundle,
            );
        }
        Ok(other) => return report(out, json, &verify_req, "onboard verify", pipe, &other),
        Err(e) => return report_client_error(out, json, &e),
    };

    let mut rpm_formula = verify_report
        .as_ref()
        .and_then(|v| v.detected_rpm_formula)
        .unwrap_or(RpmFormulaWire::PeriodDivisor);
    let ambiguous = verify_report
        .as_ref()
        .is_some_and(|v| v.ambiguous_rpm || v.detected_rpm_formula.is_none());

    if !args.non_interactive && !json && ambiguous {
        let choice = prompt_line(
            out,
            "RPM formula was ambiguous. Choose [1] PeriodDivisor (478000/raw, default) or [2] LinearFactor (raw*100): ",
        );
        if choice == "2" {
            rpm_formula = RpmFormulaWire::LinearFactor;
        }
    }

    let mut trial_snapshot: Option<StatusSnapshot> = None;
    if !args.non_interactive && !json {
        let start_ans = prompt_line(
            out,
            &format!(
                "Start conservative {}s Trial Mode (in-memory only, auto-reverts if not kept)? [Y/n]: ",
                args.duration.clamp(30, 300)
            ),
        );
        if start_ans.is_empty()
            || start_ans.eq_ignore_ascii_case("y")
            || start_ans.eq_ignore_ascii_case("yes")
        {
            let trial_req = Request::OnboardStartTrial {
                probe_id,
                gpu_fan: fan_count >= 2,
                rpm_formula,
                duration_secs: Some(args.duration.clamp(30, 300)),
            };
            match client.call(&trial_req) {
                Ok(Response::TrialStarted(ts)) => {
                    emit_to(
                        out,
                        &format!(
                            "Trial Mode started ({}s remaining). Sampling live telemetry in 3s...\n",
                            ts.remaining_secs
                        ),
                    );
                    std::thread::sleep(Duration::from_secs(3));
                    if let Some(st) = fetch_trial_status(&mut client) {
                        emit_to(out, &crate::format::render_status(&st));
                        trial_snapshot = Some(st);
                    }
                    let keep = prompt_line(
                        out,
                        "Does telemetry look accurate and fans respond safely? Keep draft board? [y/N]: ",
                    );
                    if keep.eq_ignore_ascii_case("y") || keep.eq_ignore_ascii_case("yes") {
                        match client.call(&Request::OnboardCommit) {
                            Ok(Response::BoardCommitted {
                                path,
                                board_id: cb,
                                firmware: cf,
                            }) => {
                                emit_to(
                                    out,
                                    &format!(
                                        "Committed draft board {cb} ({cf}) to {path}.\n\
                                         Next step: run `msi-ec tune --sweep --apply` to calibrate RPM caps.\n"
                                    ),
                                );
                            }
                            Ok(other) => {
                                let _ = report(
                                    out,
                                    json,
                                    &Request::OnboardCommit,
                                    "onboard commit",
                                    pipe,
                                    &other,
                                );
                            }
                            Err(e) => {
                                let _ = report_client_error(out, json, &e);
                            }
                        }
                    } else {
                        let _ = client.call(&Request::OnboardRevert);
                        emit_to(
                            out,
                            "Reverted Trial Mode back to EC Auto and Standby Mode.\n",
                        );
                    }
                }
                Ok(other) => {
                    let _ = report(out, json, &trial_req, "onboard start trial", pipe, &other);
                }
                Err(e) => {
                    let _ = report_client_error(out, json, &e);
                }
            }
        }
    }

    let bundle = assemble_onboarding_bundle(
        &board_id,
        &firmware,
        &probe_markdown,
        verify_report.as_ref(),
        trial_snapshot.as_ref(),
        log_tail.as_deref(),
    );

    if json {
        let _ = std::fs::write(&bundle_path, &bundle);
        emit_to(
            out,
            &format!(
                "{}\n",
                serde_json::json!({
                    "board_id": board_id,
                    "firmware": firmware,
                    "fan_count": fan_count,
                    "verify": verify_report,
                    "bundle_path": bundle_path,
                    "issue_url": build_issue_url(&board_id, &firmware),
                })
            ),
        );
        return 0;
    }

    let _ = draft_toml;
    write_bundle_and_print_next_steps(out, &bundle_path, &board_id, &firmware, &bundle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issue_url_is_short_and_url_encoded() {
        let url = build_issue_url("MS-16V5", "16V5EMS1.107");
        assert!(url.starts_with(ISSUE_BASE_URL));
        assert!(url.contains("template=board-probe.yml"));
        assert!(url.contains("MS-16V5"));
        assert!(url.contains("16V5EMS1.107"));
        assert!(url.len() < 200);
    }

    #[test]
    fn default_bundle_path_sanitizes_slug() {
        assert_eq!(
            default_bundle_path("MS-14C4 / Rev 1.0"),
            PathBuf::from("msi-oxide-ec-onboarding-ms-14c4-rev-1-0.md")
        );
    }

    #[test]
    fn bundle_assembly_includes_privacy_notice_and_redacts_sids() {
        let md = assemble_onboarding_bundle(
            "MS-16V5",
            "16V5EMS1.107",
            "## Probe\n- ok\n",
            None,
            None,
            Some(r"User S-1-5-21-111-222-333-1001 in C:\Users\Someone\OneDrive - Acme Corp\x"),
        );
        assert!(md.contains("Privacy notice"));
        assert!(md.contains("<SID>"));
        assert!(md.contains("OneDrive - <REDACTED_ORG>"));
    }
}
