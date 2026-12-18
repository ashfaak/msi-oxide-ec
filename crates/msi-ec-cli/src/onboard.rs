//! `msi-ec onboard`: guided onboarding for unsupported MSI laptops.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use msi_ec_protocol::{
    error_codes, OnboardVerifyReport, OnboardingPhase, OptionalFeature, Request, Response,
    RpmFormulaWire, StatusSnapshot,
};

use crate::client::PipeClient;
use crate::doctor::{read_redacted_daemon_log_tail, redact_sensitive};
use crate::{connect, emit_to, report, report_client_error, EXIT_FAILURE};

const ISSUE_BASE_URL: &str = "https://github.com/ashfaak/msi-oxide-ec/issues/new";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OnboardArgs {
    pub no_ec_dump: bool,
    pub revert: bool,
    pub commit: bool,
    /// Single step: probe + `OnboardVerify`, then exit.
    pub verify_only: bool,
    /// Single step: `OnboardStartTrial` on the cached verified probe, then exit.
    pub start_trial: bool,
    /// Single step: read-only probe + doctor + log tail bundle, then exit.
    pub export_only: bool,
    /// Single step (elevated helper): run passive + reversible test on an optional feature.
    pub test_feature: Option<OptionalFeature>,
    /// Single step (elevated helper): enable a tested optional feature on the active draft.
    pub enable_feature: Option<OptionalFeature>,
    /// Single step (elevated helper): disable an optional feature on the active draft.
    pub disable_feature: Option<OptionalFeature>,
    /// Interactive walkthrough to test and enable optional features on an active draft.
    pub extras: bool,
    /// RPM formula for `--start-trial` (`None`: verified detection, else
    /// period-divisor).
    pub formula: Option<RpmFormulaWire>,
    pub bundle: Option<PathBuf>,
    pub duration: u32,
    pub non_interactive: bool,
}

impl OnboardArgs {
    /// Rejects combinations of the single-purpose step flags.
    pub fn validate(&self) -> Result<(), String> {
        let steps: Vec<&str> = [
            (self.verify_only, "--verify-only"),
            (self.start_trial, "--start-trial"),
            (self.export_only, "--export-only"),
            (self.commit, "--commit"),
            (self.revert, "--revert"),
            (self.test_feature.is_some(), "--test-feature"),
            (self.enable_feature.is_some(), "--enable-feature"),
            (self.disable_feature.is_some(), "--disable-feature"),
            (self.extras, "--extras"),
        ]
        .into_iter()
        .filter_map(|(on, name)| on.then_some(name))
        .collect();
        if steps.len() > 1 {
            return Err(format!(
                "{} cannot be used together (pick one onboarding step)",
                steps.join(", ")
            ));
        }
        if self.formula.is_some() && !self.start_trial {
            return Err("`--formula` only applies to `--start-trial`".into());
        }
        Ok(())
    }
}

/// Exit code for a single-step helper whose step failed.
const EXIT_STEP_FAILED: u8 = EXIT_FAILURE;

/// When the helper was launched in its own (UAC) console window, keep the
/// window open briefly on error so the user can read the message.
fn pause_on_error(non_interactive: bool) {
    if !non_interactive {
        std::thread::sleep(Duration::from_secs(6));
    }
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

fn bundle_file_name(board_id: &str) -> String {
    format!("msi-oxide-ec-onboarding-{}.md", sanitize_slug(board_id))
}

/// `<user_profile>\Desktop\msi-oxide-ec-onboarding-<slug>.md` when that
/// Desktop folder exists, else the bare file name (current directory).
pub fn default_bundle_path_in(board_id: &str, user_profile: Option<&Path>) -> PathBuf {
    let name = bundle_file_name(board_id);
    match user_profile
        .map(|p| p.join("Desktop"))
        .filter(|d| d.is_dir())
    {
        Some(desktop) => desktop.join(name),
        None => PathBuf::from(name),
    }
}

/// Default bundle location: `%USERPROFILE%\Desktop` when it exists (an
/// elevated prompt often starts in `C:\Windows\System32`), else the current
/// directory.
pub fn default_bundle_path(board_id: &str) -> PathBuf {
    let profile = std::env::var_os("USERPROFILE").map(PathBuf::from);
    default_bundle_path_in(board_id, profile.as_deref())
}

/// Absolute form of `p` for display (falls back to `p` as given).
fn display_path(p: &Path) -> PathBuf {
    std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf())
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

fn write_bundle_file(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
    }
    std::fs::write(path, content).map_err(|e| {
        format!(
            "failed to write onboarding bundle to {}: {e}",
            path.display()
        )
    })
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
            display_path(bundle_path).display()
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

/// Both candidate decodings of a raw CPU fan tachometer value:
/// `(PeriodDivisor = 478000 / raw, LinearFactor = raw)`. `raw == 0` (fan
/// stopped / no reading) has no period-divisor value.
pub fn rpm_decodings(raw: u16) -> (Option<u32>, u32) {
    let period = (raw != 0).then(|| 478_000 / u32::from(raw));
    (period, u32::from(raw))
}

fn fmt_rpm(v: Option<u32>) -> String {
    v.map_or_else(|| "n/a".to_owned(), |r| format!("{r} RPM"))
}

/// Reports a failed single step and returns a non-zero exit code (keeping a
/// UAC console window open briefly so the message can be read).
fn step_failed(
    out: &mut dyn Write,
    json: bool,
    req: &Request,
    label: &str,
    pipe: &str,
    resp: &Response,
    args: &OnboardArgs,
) -> u8 {
    let code = handle_admin_or_other_error(out, json, req, label, pipe, resp);
    pause_on_error(args.non_interactive || json);
    if code == 0 {
        EXIT_STEP_FAILED
    } else {
        code
    }
}

fn step_message_failed(msg: &str, args: &OnboardArgs, json: bool) -> u8 {
    eprintln!("error: {msg}");
    pause_on_error(args.non_interactive || json);
    EXIT_STEP_FAILED
}

/// `ProbeHardwareEx`, falling back to a probe without the (admin-only) EC
/// RAM dump when the caller is not elevated.
fn probe_with_fallback(
    out: &mut dyn Write,
    json: bool,
    client: &mut PipeClient,
    no_ec_dump: bool,
) -> (Request, Result<Response, crate::client::ClientError>) {
    let req = Request::ProbeHardwareEx {
        include_ec_dump: !no_ec_dump,
    };
    let resp = client.call(&req);
    if !no_ec_dump
        && matches!(&resp, Ok(Response::Error(e)) if e.code == error_codes::ADMIN_REQUIRED)
    {
        if !json {
            emit_to(
                out,
                "Note: the full EC RAM dump needs an elevated prompt; probing without it.\n",
            );
        }
        let req = Request::ProbeHardwareEx {
            include_ec_dump: false,
        };
        let resp = client.call(&req);
        return (req, resp);
    }
    (req, resp)
}

/// `--verify-only`: fresh probe + admin write / RPM-formula verification.
fn run_verify_only(
    out: &mut dyn Write,
    json: bool,
    pipe: &str,
    client: &mut PipeClient,
    args: &OnboardArgs,
) -> u8 {
    let (probe_req, probe_resp) = probe_with_fallback(out, json, client, args.no_ec_dump);
    let (probe_id, board_id, firmware) = match probe_resp {
        Ok(Response::ProbeReport {
            probe_id: Some(id),
            board_id,
            firmware,
            ..
        }) => (id, board_id, firmware),
        Ok(Response::ProbeReport { probe_id: None, .. }) => {
            return step_message_failed(
                "the daemon did not cache this probe (a verified administrator probe is \
                 protected, or the daemon is outdated); re-run from an elevated prompt",
                args,
                json,
            )
        }
        Ok(other) => {
            return step_failed(
                out,
                json,
                &probe_req,
                "onboard --verify-only (probe)",
                pipe,
                &other,
                args,
            )
        }
        Err(e) => {
            let code = report_client_error(out, json, &e);
            pause_on_error(args.non_interactive || json);
            return code;
        }
    };
    if !json {
        emit_to(
            out,
            &format!(
                "Probed {board_id} (firmware {firmware}) as {probe_id}; running write & RPM-formula verification...\n"
            ),
        );
    }
    let req = Request::OnboardVerify {
        probe_id,
        include_ec_dump: !args.no_ec_dump,
    };
    match client.call(&req) {
        Ok(Response::OnboardVerified(v)) => {
            if json {
                emit_to(
                    out,
                    &format!("{}\n", serde_json::to_string(&v).unwrap_or_default()),
                );
            } else {
                let (pd_before, lf_before) = rpm_decodings(v.cpu_raw_before);
                let (pd_during, lf_during) = rpm_decodings(v.cpu_raw_during);
                emit_to(
                    out,
                    &format!(
                        "Write checks:        {}\n\
                         Detected formula:    {:?}{}\n\
                         Raw tach:            {} -> {} (Cooler Boost pulse)\n\
                         PeriodDivisor:       {} -> {}\n\
                         LinearFactor:        {lf_before} RPM -> {lf_during} RPM\n",
                        if v.write_checks_ok { "PASS" } else { "FAIL" },
                        v.detected_rpm_formula,
                        if v.ambiguous_rpm { " (ambiguous)" } else { "" },
                        v.cpu_raw_before,
                        v.cpu_raw_during,
                        fmt_rpm(pd_before),
                        fmt_rpm(pd_during),
                    ),
                );
            }
            if v.write_checks_ok {
                if !json {
                    emit_to(
                        out,
                        "Verification complete. Next: `msi-ec onboard --start-trial` (as Administrator).\n",
                    );
                }
                0
            } else {
                step_message_failed(
                    "write verification failed: registers did not accept or restore test values \
                     (Trial Mode will be refused)",
                    args,
                    json,
                )
            }
        }
        Ok(other) => step_failed(out, json, &req, "onboard --verify-only", pipe, &other, args),
        Err(e) => {
            let code = report_client_error(out, json, &e);
            pause_on_error(args.non_interactive || json);
            code
        }
    }
}

/// `--start-trial`: start Trial Mode on the cached, verified probe.
fn run_start_trial(
    out: &mut dyn Write,
    json: bool,
    pipe: &str,
    client: &mut PipeClient,
    args: &OnboardArgs,
) -> u8 {
    let summary = match client.call(&Request::GetStatus) {
        Ok(Response::Standby(sb)) => sb.onboarding,
        Ok(Response::Status(st)) if st.trial.is_some() => {
            return step_message_failed(
                "Trial Mode is already running; use `--commit` or `--revert`",
                args,
                json,
            )
        }
        Ok(Response::Status(_)) => {
            return step_message_failed(
                "a board profile is active; Trial Mode only starts from Standby Mode \
                 (`msi-ec onboard --revert` first for a draft board)",
                args,
                json,
            )
        }
        Ok(other) => {
            return step_failed(
                out,
                json,
                &Request::GetStatus,
                "onboard --start-trial (status)",
                pipe,
                &other,
                args,
            )
        }
        Err(e) => {
            let code = report_client_error(out, json, &e);
            pause_on_error(args.non_interactive || json);
            return code;
        }
    };
    let Some(summary) = summary.filter(|s| s.phase == OnboardingPhase::Verified) else {
        return step_message_failed(
            "no verified probe is cached (or it expired); run `msi-ec onboard --verify-only` \
             as Administrator first",
            args,
            json,
        );
    };
    let Some(probe_id) = summary.probe_id.clone() else {
        return step_message_failed("the daemon reported no probe id", args, json);
    };
    if summary.write_checks_ok == Some(false) {
        return step_message_failed(
            "write verification failed for this probe; Trial Mode would be refused",
            args,
            json,
        );
    }
    let rpm_formula = args
        .formula
        .or(summary.detected_rpm_formula)
        .unwrap_or(RpmFormulaWire::PeriodDivisor);
    let req = Request::OnboardStartTrial {
        probe_id,
        gpu_fan: summary.fan_count >= 2,
        rpm_formula,
        duration_secs: Some(args.duration.clamp(30, 300)),
    };
    match client.call(&req) {
        Ok(Response::TrialStarted(ts)) => {
            if json {
                emit_to(
                    out,
                    &format!("{}\n", serde_json::to_string(&ts).unwrap_or_default()),
                );
            } else {
                emit_to(
                    out,
                    &format!(
                        "Trial Mode started on {} ({:?}, {}s). It auto-reverts unless kept with \
                         `msi-ec onboard --commit`.\n",
                        ts.board_id, ts.rpm_formula, ts.remaining_secs
                    ),
                );
            }
            0
        }
        Ok(other) => step_failed(out, json, &req, "onboard --start-trial", pipe, &other, args),
        Err(e) => {
            let code = report_client_error(out, json, &e);
            pause_on_error(args.non_interactive || json);
            code
        }
    }
}

/// `--export-only`: read-only probe + doctor + daemon log tail bundle.
/// Never calls `OnboardVerify` or `OnboardStartTrial`.
fn run_export_only(out: &mut dyn Write, json: bool, pipe: &str, args: &OnboardArgs) -> u8 {
    // Doctor opens its own pipe connection: run it before ours.
    let mut doctor_buf: Vec<u8> = Vec::new();
    let _ = crate::doctor::run_doctor(&mut doctor_buf, false, pipe, None);
    let doctor_text = String::from_utf8_lossy(&doctor_buf).into_owned();

    let mut client = match connect(pipe) {
        Ok(c) => c,
        Err(e) => return report_client_error(out, json, &e),
    };
    let (probe_req, probe_resp) = probe_with_fallback(out, json, &mut client, args.no_ec_dump);
    let (probe_markdown, firmware, board_id, fan_count) = match probe_resp {
        Ok(Response::ProbeReport {
            markdown,
            firmware,
            board_id,
            fan_count,
            ..
        }) => (markdown, firmware, board_id, fan_count),
        Ok(other) => return report(out, json, &probe_req, "probe", pipe, &other),
        Err(e) => return report_client_error(out, json, &e),
    };
    let mut body = probe_markdown;
    if !body.ends_with('\n') {
        body.push('\n');
    }
    if !doctor_text.trim().is_empty() {
        body.push_str("\n## Doctor Summary\n\n```text\n");
        body.push_str(doctor_text.trim_end());
        body.push_str("\n```\n");
    }
    let log_tail = read_redacted_daemon_log_tail(300);
    let bundle =
        assemble_onboarding_bundle(&board_id, &firmware, &body, None, None, log_tail.as_deref());
    let bundle_path = args
        .bundle
        .clone()
        .unwrap_or_else(|| default_bundle_path(&board_id));
    if json {
        if let Some(parent) = bundle_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            let _ = std::fs::create_dir_all(parent);
        }
        let ok = std::fs::write(&bundle_path, &bundle).is_ok();
        emit_to(
            out,
            &format!(
                "{}\n",
                serde_json::json!({
                    "board_id": board_id,
                    "firmware": firmware,
                    "fan_count": fan_count,
                    "bundle_path": bundle_path,
                    "written": ok,
                    "issue_url": build_issue_url(&board_id, &firmware),
                })
            ),
        );
        return if ok { 0 } else { EXIT_FAILURE };
    }
    write_bundle_and_print_next_steps(out, &bundle_path, &board_id, &firmware, &bundle)
}

pub fn run_onboard(out: &mut dyn Write, json: bool, pipe: &str, args: &OnboardArgs) -> u8 {
    if let Err(e) = args.validate() {
        eprintln!("error: {e}");
        return 2;
    }

    if args.export_only {
        return run_export_only(out, json, pipe, args);
    }

    let mut client = match connect(pipe) {
        Ok(c) => c,
        Err(e) => {
            let code = report_client_error(out, json, &e);
            if args.verify_only
                || args.start_trial
                || args.test_feature.is_some()
                || args.enable_feature.is_some()
                || args.disable_feature.is_some()
            {
                pause_on_error(args.non_interactive || json);
            }
            return code;
        }
    };

    if args.verify_only {
        return run_verify_only(out, json, pipe, &mut client, args);
    }
    if args.start_trial {
        return run_start_trial(out, json, pipe, &mut client, args);
    }
    if let Some(feature) = args.test_feature {
        return run_test_feature(out, json, pipe, &mut client, feature, args);
    }
    if let Some(feature) = args.enable_feature {
        return run_set_feature(out, json, pipe, &mut client, feature, true, args);
    }
    if let Some(feature) = args.disable_feature {
        return run_set_feature(out, json, pipe, &mut client, feature, false, args);
    }
    if args.extras {
        return run_extras_walkthrough(out, json, pipe, &mut client, args);
    }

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

    // Write verification and Trial Mode only make sense from Standby Mode:
    // the daemon refuses them while a board (or a trial) is driving the EC,
    // so an Active daemon gets the read-only probe bundle only.
    let status = client.call(&Request::GetStatus);
    let read_only = matches!(&status, Ok(Response::Status(_)));
    if !json {
        match &status {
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
                    "Daemon is currently in Trial Mode. Exporting the read-only probe bundle only;\n\
                     use `msi-ec onboard --commit` to keep the trial board or `--revert` to discard it.\n",
                );
            }
            Ok(Response::Status(st)) => {
                emit_to(
                    out,
                    &format!(
                        "Daemon is already Active on firmware {}. Running read-only probe & bundle export \
                         (write verification and Trial Mode are skipped)...\n",
                        st.telemetry.firmware
                    ),
                );
            }
            Ok(_) | Err(_) => {}
        }
    }

    let mut probe_req = Request::ProbeHardwareEx {
        include_ec_dump: !args.no_ec_dump,
    };
    let mut probe_resp = client.call(&probe_req);
    if !args.no_ec_dump
        && matches!(&probe_resp, Ok(Response::Error(e)) if e.code == error_codes::ADMIN_REQUIRED)
    {
        // The full EC RAM dump is admin-only: fall back to the plain probe.
        if !json {
            emit_to(
                out,
                "Note: the full EC RAM dump needs an elevated prompt; probing without it.\n",
            );
        }
        probe_req = Request::ProbeHardwareEx {
            include_ec_dump: false,
        };
        probe_resp = client.call(&probe_req);
    }
    let (draft_toml, probe_markdown, firmware, board_id, fan_count, probe_id) = match probe_resp {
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
    if !json {
        emit_to(
            out,
            &format!(
                "Onboarding bundle will be written to: {}\n",
                display_path(&bundle_path).display()
            ),
        );
    }
    let log_tail = read_redacted_daemon_log_tail(300);

    let probe_id = probe_id.filter(|_| !read_only);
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
            if let Err(e) = write_bundle_file(&bundle_path, &bundle) {
                eprintln!("error: {e}");
                return EXIT_FAILURE;
            }
            let _ = serde_json::to_writer(
                &mut *out,
                &serde_json::json!({
                    "board_id": board_id,
                    "firmware": firmware,
                    "fan_count": fan_count,
                    "draft_toml": draft_toml,
                    "read_only": true,
                    "bundle_path": bundle_path,
                }),
            );
            emit_to(out, "\n");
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
                if let Err(e) = write_bundle_file(&bundle_path, &bundle) {
                    eprintln!("error: {e}");
                    return EXIT_FAILURE;
                }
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
            "RPM formula was ambiguous. Choose [1] PeriodDivisor (478000/raw, default) or [2] LinearFactor (raw = RPM): ",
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
        if let Err(e) = write_bundle_file(&bundle_path, &bundle) {
            eprintln!("error: {e}");
            return EXIT_FAILURE;
        }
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

fn feature_name(f: OptionalFeature) -> &'static str {
    match f {
        OptionalFeature::ChargeLimit => "Charge Limit",
        OptionalFeature::KeyboardBacklight => "Keyboard Backlight",
        OptionalFeature::FnSwap => "Win/Fn Swap",
    }
}

fn run_test_feature(
    out: &mut dyn Write,
    json: bool,
    pipe: &str,
    client: &mut PipeClient,
    feature: OptionalFeature,
    args: &OnboardArgs,
) -> u8 {
    let req = Request::OnboardTestFeature { feature };
    match client.call(&req) {
        Ok(Response::FeatureTested(r)) => {
            if json {
                emit_to(
                    out,
                    &format!("{}\n", serde_json::to_string(&r).unwrap_or_default()),
                );
            } else {
                emit_to(
                    out,
                    &format!(
                        "{} (reg 0x{:02X}): candidate={}, writable={}, restored={} — {}\n",
                        feature_name(r.feature),
                        r.reg,
                        r.passive_candidate,
                        r.writable,
                        r.restored,
                        r.note
                    ),
                );
            }
            if r.passive_candidate && r.writable && r.restored {
                0
            } else {
                pause_on_error(args.non_interactive || json);
                EXIT_STEP_FAILED
            }
        }
        Ok(other) => step_failed(
            out,
            json,
            &req,
            "onboard --test-feature",
            pipe,
            &other,
            args,
        ),
        Err(e) => {
            let code = report_client_error(out, json, &e);
            pause_on_error(args.non_interactive || json);
            code
        }
    }
}

fn run_set_feature(
    out: &mut dyn Write,
    json: bool,
    pipe: &str,
    client: &mut PipeClient,
    feature: OptionalFeature,
    enabled: bool,
    args: &OnboardArgs,
) -> u8 {
    let req = Request::OnboardSetFeature { feature, enabled };
    let label = if enabled {
        "onboard --enable-feature"
    } else {
        "onboard --disable-feature"
    };
    match client.call(&req) {
        Ok(resp @ Response::FeatureUpdated { .. }) => report(out, json, &req, label, pipe, &resp),
        Ok(other) => step_failed(out, json, &req, label, pipe, &other, args),
        Err(e) => {
            let code = report_client_error(out, json, &e);
            pause_on_error(args.non_interactive || json);
            code
        }
    }
}

fn run_extras_walkthrough(
    out: &mut dyn Write,
    json: bool,
    pipe: &str,
    client: &mut PipeClient,
    args: &OnboardArgs,
) -> u8 {
    let st = match client.call(&Request::GetStatus) {
        Ok(Response::Status(s)) => s,
        Ok(Response::Standby(_)) => {
            return step_message_failed(
                "daemon is in Standby Mode; onboard and commit a draft board first",
                args,
                json,
            );
        }
        Ok(other) => return report(out, json, &Request::GetStatus, "status", pipe, &other),
        Err(e) => return report_client_error(out, json, &e),
    };
    let Some(cands) = st.onboarding.and_then(|o| o.optional_candidates) else {
        return step_message_failed(
            "extras walkthrough only applies to an active draft board",
            args,
            json,
        );
    };
    let mut to_test = Vec::new();
    if cands.charge_limit_reg.is_some() && !cands.charge_limit_enabled {
        to_test.push((
            OptionalFeature::ChargeLimit,
            "Did the charge-limit register accept and restore the test cap? [y/N]: ",
        ));
    }
    if cands.keyboard_backlight_candidate && !cands.keyboard_backlight_enabled {
        to_test.push((
            OptionalFeature::KeyboardBacklight,
            "Did your keyboard backlight change during the test? [y/N]: ",
        ));
    }
    if cands.fn_swap_candidate && !cands.fn_swap_enabled {
        to_test.push((
            OptionalFeature::FnSwap,
            "Did the Windows key swap with Fn during the 3s test? [y/N]: ",
        ));
    }
    if to_test.is_empty() {
        if !json {
            emit_to(
                out,
                "No unenabled optional feature candidates found on this draft.\n",
            );
        }
        return 0;
    }
    for (feature, question) in to_test {
        if !json {
            emit_to(out, &format!("\nTesting {}...\n", feature_name(feature)));
        }
        let code = run_test_feature(out, json, pipe, client, feature, args);
        if code != 0 || args.non_interactive || json {
            continue;
        }
        let ans = prompt_line(out, question);
        if ans.eq_ignore_ascii_case("y") || ans.eq_ignore_ascii_case("yes") {
            let _ = run_set_feature(out, json, pipe, client, feature, true, args);
        } else {
            emit_to(out, &format!("Skipped {}.\n", feature_name(feature)));
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args() -> OnboardArgs {
        OnboardArgs {
            no_ec_dump: false,
            revert: false,
            commit: false,
            verify_only: false,
            start_trial: false,
            export_only: false,
            test_feature: None,
            enable_feature: None,
            disable_feature: None,
            extras: false,
            formula: None,
            bundle: None,
            duration: 180,
            non_interactive: true,
        }
    }

    #[test]
    fn step_flags_are_mutually_exclusive() {
        assert!(args().validate().is_ok());
        assert!(OnboardArgs {
            verify_only: true,
            ..args()
        }
        .validate()
        .is_ok());
        assert!(OnboardArgs {
            start_trial: true,
            formula: Some(RpmFormulaWire::LinearFactor),
            ..args()
        }
        .validate()
        .is_ok());
        let err = OnboardArgs {
            verify_only: true,
            export_only: true,
            ..args()
        }
        .validate()
        .unwrap_err();
        assert!(err.contains("--verify-only") && err.contains("--export-only"));
        assert!(OnboardArgs {
            commit: true,
            revert: true,
            ..args()
        }
        .validate()
        .is_err());
        assert!(OnboardArgs {
            formula: Some(RpmFormulaWire::PeriodDivisor),
            ..args()
        }
        .validate()
        .is_err());
    }

    #[test]
    fn rpm_decodings_cover_both_formulas() {
        assert_eq!(rpm_decodings(0), (None, 0));
        assert_eq!(rpm_decodings(239), (Some(2000), 239));
        assert_eq!(rpm_decodings(2400), (Some(199), 2400));
    }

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
            default_bundle_path_in("MS-14C4 / Rev 1.0", None),
            PathBuf::from("msi-oxide-ec-onboarding-ms-14c4-rev-1-0.md")
        );
    }

    #[test]
    fn default_bundle_path_prefers_existing_desktop() {
        let home = std::env::temp_dir().join(format!("msi-oxide-ec-home-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        // No Desktop folder: current directory.
        assert_eq!(
            default_bundle_path_in("MS-16V5", Some(&home)),
            PathBuf::from("msi-oxide-ec-onboarding-ms-16v5.md")
        );
        std::fs::create_dir_all(home.join("Desktop")).unwrap();
        assert_eq!(
            default_bundle_path_in("MS-16V5", Some(&home)),
            home.join("Desktop")
                .join("msi-oxide-ec-onboarding-ms-16v5.md")
        );
        let _ = std::fs::remove_dir_all(&home);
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
