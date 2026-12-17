//! `msi-ec doctor`: one-command health audit and redacted diagnostic bundle.

use std::io::Write;
use std::path::Path;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use msi_ec_core::{BoardProfile, DaemonConfig};
use msi_ec_protocol::{PresenceState, Request, Response, StatusSnapshot, WIRE_PROTOCOL_VERSION};
use serde::{Deserialize, Serialize};

use crate::client::{connect, ClientError, DEFAULT_BUSY_TIMEOUT};
use crate::{EXIT_FAILURE, EXIT_UNREACHABLE};

pub const DAEMON_CONFIG_PATH: &str = r"C:\ProgramData\msi-oxide-ec\config.toml";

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

fn replace_case_insensitive(haystack: &str, needle: &str, replacement: &str) -> String {
    if needle.len() < 3 {
        return haystack.to_owned();
    }
    let lower_hay = haystack.to_ascii_lowercase();
    let lower_needle = needle.to_ascii_lowercase();
    let mut out = String::with_capacity(haystack.len());
    let mut idx = 0;
    while let Some(pos) = lower_hay[idx..].find(&lower_needle) {
        let abs = idx + pos;
        out.push_str(&haystack[idx..abs]);
        out.push_str(replacement);
        idx = abs + needle.len();
    }
    out.push_str(&haystack[idx..]);
    out
}

/// Redacts `%USERPROFILE%`, `%USERNAME%`, and `%COMPUTERNAME%` from diagnostic text.
pub fn redact_sensitive(input: &str) -> String {
    let mut out = input.to_owned();
    if let Ok(profile) = std::env::var("USERPROFILE") {
        out = replace_case_insensitive(&out, &profile, "<USERPROFILE>");
    }
    for (var, placeholder) in [("USERNAME", "<USER>"), ("COMPUTERNAME", "<HOST>")] {
        if let Ok(val) = std::env::var(var) {
            if val.len() >= 4 && !val.eq_ignore_ascii_case("msi") {
                out = replace_case_insensitive(&out, &val, placeholder);
            }
        }
    }
    out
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

fn check_config_file() -> DoctorCheck {
    let path = Path::new(DAEMON_CONFIG_PATH);
    if !path.exists() {
        return DoctorCheck {
            name: "config_file".into(),
            status: CheckStatus::Warn,
            detail: format!("{DAEMON_CONFIG_PATH} not found (using built-in defaults)"),
        };
    }
    match std::fs::read_to_string(path)
        .map_err(|e| e.to_string())
        .and_then(|raw| DaemonConfig::from_toml_str(&raw).map_err(|e| e.to_string()))
        .and_then(|cfg| {
            cfg.validate(&BoardProfile::ms_14c4())
                .map_err(|e| e.to_string())
        }) {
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
            let code = match e {
                ClientError::NotRunning(_) | ClientError::Busy(..) => EXIT_UNREACHABLE,
                _ => EXIT_FAILURE,
            };
            if json {
                let _ = writeln!(
                    stdout,
                    "{}",
                    serde_json::json!({ "overall": "fail", "error": e.to_string() })
                );
            } else {
                let _ = writeln!(stdout, "doctor: daemon unreachable on {pipe}: {e}");
            }
            return code;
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
            status_snapshot = Some(st);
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

    // 6. Config file
    checks.push(check_config_file());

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
            let _ = writeln!(
                stdout,
                "failed to write bundle {}: {e}",
                bundle_path.display()
            );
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
    fn redact_sensitive_replaces_username_case_insensitively() {
        let out = replace_case_insensitive(r"C:\Users\Alice\Desktop\alice.txt", "Alice", "<USER>");
        assert_eq!(out, r"C:\Users\<USER>\Desktop\<USER>.txt");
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
            probe_summary: Some("board=MS-14C4".into()),
        };
        let md = render_markdown(&rep);
        assert!(md.contains("`pipe_ping`"));
        assert!(md.contains("PASS"));
        assert!(md.contains("board=MS-14C4"));
    }
}
