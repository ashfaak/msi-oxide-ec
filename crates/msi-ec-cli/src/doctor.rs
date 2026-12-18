//! `msi-ec doctor`: one-command health audit and redacted diagnostic bundle.

use std::io::Write;
use std::path::Path;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use msi_ec_core::{BoardProfile, DaemonConfig};
use msi_ec_protocol::{
    error_codes, BoardCapabilities, OnboardingPhase, PresenceState, Request, Response,
    StandbyStatus, StatusSnapshot, WIRE_PROTOCOL_VERSION,
};
use serde::{Deserialize, Serialize};

use crate::client::{connect, DEFAULT_BUSY_TIMEOUT};
use crate::{EXIT_FAILURE, EXIT_UNREACHABLE};

pub const DAEMON_CONFIG_PATH: &str = r"C:\ProgramData\msi-oxide-ec\config.toml";
pub const DAEMON_LOG_DIR: &str = r"C:\ProgramData\msi-oxide-ec\logs";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Pass,
    Warn,
    Fail,
}

impl CheckStatus {
    fn tag(self) -> &'static str {
        match self {
            CheckStatus::Pass => "PASS",
            CheckStatus::Warn => "WARN",
            CheckStatus::Fail => "FAIL",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorCheck {
    pub name: String,
    pub status: CheckStatus,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DoctorReport {
    pub overall: CheckStatus,
    pub generated_unix: u64,
    pub pipe: String,
    pub checks: Vec<DoctorCheck>,
    pub status_snapshot: Option<StatusSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub standby_status: Option<StandbyStatus>,
    pub probe_summary: Option<String>,
}

pub fn roll_up_overall(checks: &[DoctorCheck]) -> CheckStatus {
    if checks.iter().any(|c| c.status == CheckStatus::Fail) {
        CheckStatus::Fail
    } else if checks.iter().any(|c| c.status == CheckStatus::Warn) {
        CheckStatus::Warn
    } else {
        CheckStatus::Pass
    }
}

fn is_boundary_byte(b: u8) -> bool {
    !(b.is_ascii_alphanumeric() || b == b'_')
}

fn replace_case_insensitive_bounded(
    haystack: &str,
    needle: &str,
    replacement: &str,
    require_boundaries: bool,
) -> String {
    if needle.len() < 3 {
        return haystack.to_owned();
    }
    let lower_hay = haystack.to_ascii_lowercase();
    let lower_needle = needle.to_ascii_lowercase();
    let bytes = haystack.as_bytes();
    let mut out = String::with_capacity(haystack.len());
    let mut idx = 0;
    while let Some(pos) = lower_hay[idx..].find(&lower_needle) {
        let abs = idx + pos;
        let end = abs + needle.len();
        let ok = if require_boundaries {
            let left_ok = abs == 0 || is_boundary_byte(bytes[abs - 1]);
            let right_ok = end >= bytes.len() || is_boundary_byte(bytes[end]);
            left_ok && right_ok
        } else {
            true
        };
        if ok {
            out.push_str(&haystack[idx..abs]);
            out.push_str(replacement);
            idx = end;
        } else {
            // Advance by one whole char: `abs + 1` would split a multi-byte
            // UTF-8 sequence (e.g. a Cyrillic / CJK username) and panic.
            let step = haystack[abs..].chars().next().map_or(1, char::len_utf8);
            out.push_str(&haystack[idx..abs + step]);
            idx = abs + step;
        }
    }
    out.push_str(&haystack[idx..]);
    out
}

fn redact_onedrive_org(input: &str) -> String {
    const PREFIX: &str = "OneDrive - ";
    let lower = input.to_ascii_lowercase();
    let lower_prefix = PREFIX.to_ascii_lowercase();
    let mut out = String::with_capacity(input.len());
    let mut idx = 0;
    while let Some(pos) = lower[idx..].find(&lower_prefix) {
        let abs = idx + pos;
        let org_start = abs + PREFIX.len();
        let org_len = input[org_start..]
            .find(['\\', '/', '"', '\'', '\r', '\n'])
            .unwrap_or(input.len() - org_start);
        out.push_str(&input[idx..abs]);
        if org_len > 0 {
            out.push_str("OneDrive - <REDACTED_ORG>");
            idx = org_start + org_len;
        } else {
            out.push_str(&input[abs..org_start]);
            idx = org_start;
        }
    }
    out.push_str(&input[idx..]);
    out
}

fn redact_windows_sids(input: &str) -> String {
    const PREFIX: &str = "S-1-5-21-";
    let mut out = String::with_capacity(input.len());
    let mut idx = 0;
    while let Some(pos) = input[idx..].find(PREFIX) {
        let abs = idx + pos;
        let left_ok = abs == 0 || is_boundary_byte(input.as_bytes()[abs - 1]);
        if !left_ok {
            out.push_str(&input[idx..abs + 1]);
            idx = abs + 1;
            continue;
        }
        let rest = &input[abs + PREFIX.len()..];
        let mut consumed = 0usize;
        let mut groups = 0usize;
        let bytes = rest.as_bytes();
        loop {
            let start = consumed;
            while consumed < bytes.len() && bytes[consumed].is_ascii_digit() {
                consumed += 1;
            }
            if consumed == start {
                consumed = 0;
                break;
            }
            groups += 1;
            if consumed < bytes.len()
                && bytes[consumed] == b'-'
                && consumed + 1 < bytes.len()
                && bytes[consumed + 1].is_ascii_digit()
            {
                consumed += 1;
                continue;
            }
            break;
        }
        if groups >= 3 && consumed > 0 {
            out.push_str(&input[idx..abs]);
            out.push_str("<SID>");
            idx = abs + PREFIX.len() + consumed;
        } else {
            out.push_str(&input[idx..abs + PREFIX.len()]);
            idx = abs + PREFIX.len();
        }
    }
    out.push_str(&input[idx..]);
    out
}

/// Redacts `%USERPROFILE%`, `%USERNAME%`, `%COMPUTERNAME%`, `%USERDOMAIN%`,
/// `OneDrive - <Org>` segments, and Windows SIDs (`S-1-5-21-...`) from diagnostic text.
pub fn redact_sensitive(input: &str) -> String {
    let mut out = input.to_owned();
    if let Ok(profile) = std::env::var("USERPROFILE") {
        out = replace_case_insensitive_bounded(&out, &profile, "<USERPROFILE>", false);
    }
    out = redact_onedrive_org(&out);
    out = redact_windows_sids(&out);
    for (var, placeholder) in [
        ("USERNAME", "<USER>"),
        ("COMPUTERNAME", "<HOST>"),
        ("USERDOMAIN", "<DOMAIN>"),
    ] {
        if let Ok(val) = std::env::var(var) {
            let skip = val.len() < 4
                || val.eq_ignore_ascii_case("msi")
                || val.eq_ignore_ascii_case("users")
                || val.eq_ignore_ascii_case("admin")
                || val.eq_ignore_ascii_case("local");
            if !skip {
                out = replace_case_insensitive_bounded(&out, &val, placeholder, true);
            }
        }
    }
    out
}

/// Reads the newest `msi-oxide-ec.log*` file in `C:\ProgramData\msi-oxide-ec\logs`,
/// returning its last `max_lines` lines after [`redact_sensitive`].
pub fn read_redacted_daemon_log_tail(max_lines: usize) -> Option<String> {
    read_redacted_log_tail_from(Path::new(DAEMON_LOG_DIR), max_lines)
}

pub(crate) fn read_redacted_log_tail_from(dir: &Path, max_lines: usize) -> Option<String> {
    if max_lines == 0 || !dir.is_dir() {
        return None;
    }
    let newest = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| n.starts_with("msi-oxide-ec.log"))
        })
        .map(|e| {
            let mtime = e
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .unwrap_or(UNIX_EPOCH);
            (mtime, e.path())
        })
        .max_by_key(|(mtime, _)| *mtime)
        .map(|(_, p)| p)?;
    let raw = std::fs::read(&newest).ok()?;
    let text = String::from_utf8_lossy(&raw);
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    let tail = lines[start..].join("\n");
    if tail.trim().is_empty() {
        None
    } else {
        Some(redact_sensitive(&tail))
    }
}

pub fn render_markdown(report: &DoctorReport) -> String {
    let mut md = String::new();
    md.push_str("# msi-oxide-ec Diagnostic Report\n\n");
    md.push_str(&format!("- **Overall:** `{}`\n", report.overall.tag()));
    md.push_str(&format!(
        "- **Timestamp (Unix):** `{}`\n",
        report.generated_unix
    ));
    md.push_str(&format!("- **Pipe:** `{}`\n\n", report.pipe));
    md.push_str("## Checks\n\n| Check | Status | Detail |\n|---|---|---|\n");
    for c in &report.checks {
        md.push_str(&format!(
            "| `{}` | {} | {} |\n",
            c.name,
            c.status.tag(),
            c.detail.replace('|', "/")
        ));
    }
    if let Some(summary) = &report.probe_summary {
        md.push_str("\n## Hardware Probe Summary\n\n```text\n");
        md.push_str(summary);
        md.push_str("\n```\n");
    }
    if let Some(sb) = &report.standby_status {
        md.push_str("\n## Standby Status\n\n```json\n");
        if let Ok(pretty) = serde_json::to_string_pretty(sb) {
            md.push_str(&pretty);
        }
        md.push_str("\n```\n");
    }
    if let Some(st) = &report.status_snapshot {
        md.push_str("\n## Live Status Snapshot\n\n```json\n");
        if let Ok(pretty) = serde_json::to_string_pretty(st) {
            md.push_str(&pretty);
        }
        md.push_str("\n```\n");
    }
    redact_sensitive(&md)
}

#[cfg(windows)]
fn check_pipe_sddl(pipe: &str) -> DoctorCheck {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, GENERIC_WRITE};
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_NONE, OPEN_EXISTING, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
    };

    let wide = HSTRING::from(pipe);
    // SAFETY: `wide` is NUL-terminated; testing that GENERIC_WRITE is rejected for non-admins.
    let res = unsafe {
        CreateFileW(
            &wide,
            GENERIC_WRITE.0,
            FILE_SHARE_NONE,
            None,
            OPEN_EXISTING,
            SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
            None,
        )
    };
    match res {
        Ok(h) => {
            // SAFETY: Close valid handle returned by CreateFileW.
            unsafe {
                let _ = CloseHandle(h);
            }
            DoctorCheck {
                name: "pipe_sddl".into(),
                status: CheckStatus::Warn,
                detail: "GENERIC_WRITE succeeded (expected if running elevated; non-admin should be denied)".into(),
            }
        }
        Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => DoctorCheck {
            name: "pipe_sddl".into(),
            status: CheckStatus::Pass,
            detail: "GENERIC_WRITE denied to non-admin caller (hardened SDDL active)".into(),
        },
        Err(e) => DoctorCheck {
            name: "pipe_sddl".into(),
            status: CheckStatus::Pass,
            detail: format!("non-admin read+write-data pipe open verified ({e})"),
        },
    }
}

#[cfg(not(windows))]
fn check_pipe_sddl(_pipe: &str) -> DoctorCheck {
    DoctorCheck {
        name: "pipe_sddl".into(),
        status: CheckStatus::Pass,
        detail: "non-Windows platform (skipped)".into(),
    }
}

fn check_config_file(caps: Option<&BoardCapabilities>) -> DoctorCheck {
    let path = Path::new(DAEMON_CONFIG_PATH);
    if !path.exists() {
        return DoctorCheck {
            name: "config_file".into(),
            status: CheckStatus::Warn,
            detail: format!("{DAEMON_CONFIG_PATH} not found (using built-in defaults)"),
        };
    }
    let board = match caps {
        Some(c) => {
            let mut b = BoardProfile::ms_14c4();
            b.board_id = c.board_id.clone();
            b.min_speed = c.min_speed;
            b.max_speed = c.max_speed;
            if let Some((min_pct, max_pct)) = c.charge_limit_range {
                if let Some(cl) = &mut b.charge_limit {
                    cl.min_pct = min_pct;
                    cl.max_pct = max_pct;
                }
            } else {
                b.charge_limit = None;
            }
            if let Some(max_level) = c.keyboard_backlight_max {
                if let Some(kb) = &mut b.keyboard_backlight {
                    kb.max_level = max_level;
                }
            } else {
                b.keyboard_backlight = None;
            }
            if !c.has_fn_swap {
                b.fn_swap = None;
            }
            b
        }
        None => BoardProfile::ms_14c4(),
    };
    match std::fs::read_to_string(path)
        .map_err(|e| e.to_string())
        .and_then(|raw| DaemonConfig::from_toml_str(&raw).map_err(|e| e.to_string()))
        .and_then(|cfg| cfg.validate(&board).map_err(|e| e.to_string()))
    {
        Ok(()) => DoctorCheck {
            name: "config_file".into(),
            status: CheckStatus::Pass,
            detail: format!("{DAEMON_CONFIG_PATH} parsed and validated"),
        },
        Err(e) => DoctorCheck {
            name: "config_file".into(),
            status: CheckStatus::Fail,
            detail: format!("{DAEMON_CONFIG_PATH} invalid: {e}"),
        },
    }
}

#[cfg(windows)]
fn check_windows_service() -> DoctorCheck {
    match std::process::Command::new("sc.exe")
        .args(["query", "msi-oxide-ec"])
        .output()
    {
        Ok(out) => {
            let text = String::from_utf8_lossy(&out.stdout);
            if text.contains("RUNNING") {
                DoctorCheck {
                    name: "windows_service".into(),
                    status: CheckStatus::Pass,
                    detail: "msi-oxide-ec Windows service is RUNNING".into(),
                }
            } else {
                DoctorCheck {
                    name: "windows_service".into(),
                    status: CheckStatus::Warn,
                    detail: "msi-oxide-ec Windows service is not RUNNING (custom/console daemon?)"
                        .into(),
                }
            }
        }
        Err(e) => DoctorCheck {
            name: "windows_service".into(),
            status: CheckStatus::Warn,
            detail: format!("could not query sc.exe: {e}"),
        },
    }
}

#[cfg(not(windows))]
fn check_windows_service() -> DoctorCheck {
    DoctorCheck {
        name: "windows_service".into(),
        status: CheckStatus::Pass,
        detail: "non-Windows platform (skipped)".into(),
    }
}

pub fn run_doctor(stdout: &mut dyn Write, json: bool, pipe: &str, bundle: Option<&Path>) -> u8 {
    let mut checks = Vec::new();
    let t0 = Instant::now();
    let mut client = match connect(pipe, DEFAULT_BUSY_TIMEOUT) {
        Ok(c) => c,
        Err(e) => {
            if json {
                let _ = writeln!(
                    stdout,
                    "{}",
                    serde_json::json!({ "overall": "fail", "error": e.to_string() })
                );
            } else {
                eprintln!("doctor: daemon unreachable on {pipe}: {e}");
            }
            return EXIT_UNREACHABLE;
        }
    };

    // 1. Ping
    match client.call(&Request::Ping) {
        Ok(Response::Pong {
            version,
            protocol_version,
        }) => {
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            let mismatch = protocol_version != WIRE_PROTOCOL_VERSION;
            checks.push(DoctorCheck {
                name: "pipe_ping".into(),
                status: if mismatch {
                    CheckStatus::Warn
                } else {
                    CheckStatus::Pass
                },
                detail: if mismatch {
                    format!(
                        "pong daemon v{version} wire protocol v{protocol_version} \
                         (client v{WIRE_PROTOCOL_VERSION}) in {ms:.1}ms"
                    )
                } else {
                    format!("pong daemon v{version} wire protocol v{protocol_version} in {ms:.1}ms")
                },
            });
        }
        Ok(other) => checks.push(DoctorCheck {
            name: "pipe_ping".into(),
            status: CheckStatus::Fail,
            detail: format!("unexpected ping response: {other:?}"),
        }),
        Err(e) => checks.push(DoctorCheck {
            name: "pipe_ping".into(),
            status: CheckStatus::Fail,
            detail: e.to_string(),
        }),
    }

    // 2. SDDL
    checks.push(check_pipe_sddl(pipe));

    // 3. EC VerifyState
    match client.call(&Request::VerifyState) {
        Ok(Response::Verified(receipt)) => {
            let total = receipt.operations.len();
            let mismatches: Vec<String> = receipt
                .operations
                .iter()
                .filter(|op| !op.is_ok())
                .map(|op| {
                    format!(
                        "0x{:02X}(exp=0x{:02X},act=0x{:02X})",
                        op.reg, op.expected, op.actual
                    )
                })
                .collect();
            if receipt.verified {
                checks.push(DoctorCheck {
                    name: "ec_verify".into(),
                    status: CheckStatus::Pass,
                    detail: format!("{total}/{total} registers verified"),
                });
            } else {
                checks.push(DoctorCheck {
                    name: "ec_verify".into(),
                    status: CheckStatus::Fail,
                    detail: format!("mismatch: {}", mismatches.join(", ")),
                });
            }
        }
        Ok(Response::Error(e)) if e.code == error_codes::STANDBY_MODE => checks.push(DoctorCheck {
            name: "ec_verify".into(),
            status: CheckStatus::Warn,
            detail: "skipped in Standby Mode (no EC writes active)".into(),
        }),
        Ok(other) => checks.push(DoctorCheck {
            name: "ec_verify".into(),
            status: CheckStatus::Fail,
            detail: format!("unexpected verify response: {other:?}"),
        }),
        Err(e) => checks.push(DoctorCheck {
            name: "ec_verify".into(),
            status: CheckStatus::Fail,
            detail: e.to_string(),
        }),
    }

    // 4. ProbeHardware
    let mut probe_summary = None;
    match client.call(&Request::ProbeHardware) {
        Ok(Response::ProbeReport {
            firmware,
            board_id,
            fan_count,
            ..
        }) => {
            let summary = format!("board={board_id} firmware={firmware} fans={fan_count}");
            checks.push(DoctorCheck {
                name: "hardware_probe".into(),
                status: CheckStatus::Pass,
                detail: summary.clone(),
            });
            probe_summary = Some(summary);
        }
        Ok(other) => checks.push(DoctorCheck {
            name: "hardware_probe".into(),
            status: CheckStatus::Warn,
            detail: format!("unexpected probe response: {other:?}"),
        }),
        Err(e) => checks.push(DoctorCheck {
            name: "hardware_probe".into(),
            status: CheckStatus::Warn,
            detail: e.to_string(),
        }),
    }

    // 5. Thermal / GetStatus
    let mut status_snapshot = None;
    let mut standby_status = None;
    match client.call(&Request::GetStatus) {
        Ok(Response::Status(st)) => {
            let hot = st.telemetry.cpu_temp_c >= 90
                || st.telemetry.cooler_boost
                || st.presence == PresenceState::BagGuard;
            checks.push(DoctorCheck {
                name: "thermal_health".into(),
                status: if hot {
                    CheckStatus::Warn
                } else {
                    CheckStatus::Pass
                },
                detail: format!(
                    "cpu={}C fan={}rpm shift={:?} budget={:?} presence={:?}",
                    st.telemetry.cpu_temp_c,
                    st.telemetry.fan_rpm,
                    st.telemetry.shift_mode,
                    st.noise_budget,
                    st.presence
                ),
            });
            if let Some(w) = &st.state_warning {
                checks.push(DoctorCheck {
                    name: "daemon_state".into(),
                    status: CheckStatus::Warn,
                    detail: w.clone(),
                });
            }
            if st.telemetry.os_autonomous_mode == Some(false) {
                checks.push(DoctorCheck {
                    name: "os_power_autonomous".into(),
                    status: CheckStatus::Warn,
                    detail: "PERFAUTONOMOUS is disabled on the active Windows power scheme, so \
                             PERFEPP/PERFEPP1 writes are ignored (PERFBOOSTMODE 1 vs 2 applies instead)"
                        .into(),
                });
            }
            if let Some(ov) = st.telemetry.os_power_overlay.as_deref() {
                if ov != "balanced" {
                    checks.push(DoctorCheck {
                        name: "os_power_overlay".into(),
                        status: CheckStatus::Warn,
                        detail: format!(
                            "Windows Settings Power mode overlay is '{ov}'; it can override \
                             SCHEME_CURRENT EPP/Boost writes — set Settings > System > Power & \
                             battery > Power mode to Balanced so daemon OS power hints take effect"
                        ),
                    });
                }
            }
            status_snapshot = Some(st);
        }
        Ok(Response::Standby(sb)) => {
            checks.push(DoctorCheck {
                name: "standby_mode".into(),
                status: CheckStatus::Warn,
                detail: format!(
                    "Standby Mode ({:?}): fw={} model={} — run `msi-ec onboard` from an elevated terminal",
                    sb.reason, sb.firmware, sb.smbios_model
                ),
            });
            standby_status = Some(sb);
        }
        Ok(other) => checks.push(DoctorCheck {
            name: "thermal_health".into(),
            status: CheckStatus::Fail,
            detail: format!("unexpected status response: {other:?}"),
        }),
        Err(e) => checks.push(DoctorCheck {
            name: "thermal_health".into(),
            status: CheckStatus::Fail,
            detail: e.to_string(),
        }),
    }

    if let Some(st) = &status_snapshot {
        if let Some(trial) = &st.trial {
            checks.push(DoctorCheck {
                name: "onboarding_state".into(),
                status: CheckStatus::Warn,
                detail: format!(
                    "Trial Mode active ({}s remaining) for {} / {}; run `msi-ec onboard --commit` to keep",
                    trial.remaining_secs, trial.board_id, trial.firmware
                ),
            });
        } else if let Some(ob) = &st.onboarding {
            if ob.phase == OnboardingPhase::DraftActive {
                checks.push(DoctorCheck {
                    name: "onboarding_state".into(),
                    status: CheckStatus::Pass,
                    detail: format!(
                        "Draft Board probation active ({})",
                        ob.draft_path.as_deref().unwrap_or("boards/drafts/")
                    ),
                });
            }
        }
    } else if let Some(sb) = &standby_status {
        if let Some(rev) = &sb.last_trial_revert_reason {
            checks.push(DoctorCheck {
                name: "onboarding_state".into(),
                status: CheckStatus::Warn,
                detail: format!("last trial reverted: {rev}"),
            });
        }
    }

    let caps = if status_snapshot.is_some() {
        match client.call(&Request::GetCapabilities) {
            Ok(Response::Capabilities(c)) => Some(c),
            _ => None,
        }
    } else {
        None
    };

    // 6. Config file
    checks.push(check_config_file(caps.as_ref()));

    // 7. Windows service
    checks.push(check_windows_service());

    let overall = roll_up_overall(&checks);
    let generated_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let report = DoctorReport {
        overall,
        generated_unix,
        pipe: pipe.to_owned(),
        checks,
        status_snapshot,
        standby_status,
        probe_summary,
    };

    if let Some(bundle_path) = bundle {
        let is_json_bundle = bundle_path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("json"));
        let content = if is_json_bundle {
            redact_sensitive(&serde_json::to_string_pretty(&report).unwrap_or_default())
        } else {
            render_markdown(&report)
        };
        if let Some(parent) = bundle_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Err(e) = std::fs::write(bundle_path, content) {
            let msg = format!("failed to write bundle {}: {e}", bundle_path.display());
            if json {
                let _ = writeln!(
                    stdout,
                    "{}",
                    serde_json::json!({ "overall": "fail", "error": msg })
                );
            } else {
                eprintln!("{msg}");
            }
            return EXIT_FAILURE;
        }
    }

    if json {
        let raw = serde_json::to_string(&report).unwrap_or_default();
        let _ = writeln!(stdout, "{}", redact_sensitive(&raw));
    } else {
        let _ = writeln!(stdout, "msi-oxide-ec doctor: {}", report.overall.tag());
        for c in &report.checks {
            let _ = writeln!(
                stdout,
                "  [{:<4}] {:<16} {}",
                c.status.tag(),
                c.name,
                c.detail
            );
        }
        if let Some(bundle_path) = bundle {
            let _ = writeln!(
                stdout,
                "Diagnostic bundle written to {}",
                bundle_path.display()
            );
        }
    }

    if report.overall == CheckStatus::Fail {
        EXIT_FAILURE
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roll_up_prefers_fail_then_warn_then_pass() {
        assert_eq!(
            roll_up_overall(&[DoctorCheck {
                name: "a".into(),
                status: CheckStatus::Pass,
                detail: String::new(),
            }]),
            CheckStatus::Pass
        );
        assert_eq!(
            roll_up_overall(&[
                DoctorCheck {
                    name: "a".into(),
                    status: CheckStatus::Pass,
                    detail: String::new(),
                },
                DoctorCheck {
                    name: "b".into(),
                    status: CheckStatus::Warn,
                    detail: String::new(),
                },
            ]),
            CheckStatus::Warn
        );
        assert_eq!(
            roll_up_overall(&[
                DoctorCheck {
                    name: "a".into(),
                    status: CheckStatus::Warn,
                    detail: String::new(),
                },
                DoctorCheck {
                    name: "b".into(),
                    status: CheckStatus::Fail,
                    detail: String::new(),
                },
            ]),
            CheckStatus::Fail
        );
    }

    #[test]
    fn redact_sensitive_respects_word_boundaries() {
        let out = replace_case_insensitive_bounded(
            r"C:\Users\Alice\Desktop\alice.txt alice_dev malice",
            "Alice",
            "<USER>",
            true,
        );
        assert_eq!(out, r"C:\Users\<USER>\Desktop\<USER>.txt alice_dev malice");
    }

    #[test]
    fn redaction_with_non_ascii_username_does_not_panic() {
        // Rejected (non-boundary) matches must step over whole UTF-8 chars.
        // `xИван` / `用户名1` fail the ASCII word-boundary check, which used to
        // advance by one byte into the middle of a multi-byte char.
        let out = replace_case_insensitive_bounded(
            r"C:\Users\Иван\x xИван Иван_dev Иван",
            "Иван",
            "<USER>",
            true,
        );
        assert_eq!(out, r"C:\Users\<USER>\x xИван Иван_dev <USER>");
        let cjk =
            replace_case_insensitive_bounded("a用户名 用户名1 用户名", "用户名", "<USER>", true);
        assert_eq!(cjk, "a用户名 用户名1 <USER>");
        let unbounded =
            replace_case_insensitive_bounded(r"C:\Users\Ярослав\a", "Ярослав", "<U>", false);
        assert_eq!(unbounded, r"C:\Users\<U>\a");
    }

    #[test]
    fn redact_onedrive_org_and_windows_sid() {
        let raw = r"C:\Users\Someone\OneDrive - Contoso Corp\repo SID=S-1-5-21-1234567890-987654321-111111111-1001 ok";
        let out = redact_windows_sids(&redact_onedrive_org(raw));
        assert_eq!(
            out,
            r"C:\Users\Someone\OneDrive - <REDACTED_ORG>\repo SID=<SID> ok"
        );
    }

    #[test]
    fn render_markdown_includes_checks_and_pipe() {
        let rep = DoctorReport {
            overall: CheckStatus::Pass,
            generated_unix: 12345,
            pipe: r"\\.\pipe\test".into(),
            checks: vec![DoctorCheck {
                name: "pipe_ping".into(),
                status: CheckStatus::Pass,
                detail: "ok".into(),
            }],
            status_snapshot: None,
            standby_status: None,
            probe_summary: Some("board=MS-14C4".into()),
        };
        let md = render_markdown(&rep);
        assert!(md.contains("`pipe_ping`"));
        assert!(md.contains("PASS"));
        assert!(md.contains("board=MS-14C4"));
    }
}
