//! `msi-ec record`: opt-in CSV/JSONL telemetry recorder.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use msi_ec_protocol::{error_codes, Request, Response, StatusSnapshot};
use serde::Serialize;

use crate::client::{connect, DEFAULT_BUSY_TIMEOUT};
use crate::{EXIT_FAILURE, EXIT_UNREACHABLE};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordFormat {
    Csv,
    Jsonl,
}

impl RecordFormat {
    pub fn from_path_or_explicit(path: &Path, explicit: Option<Self>) -> Self {
        if let Some(f) = explicit {
            return f;
        }
        let is_jsonl = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("jsonl") || e.eq_ignore_ascii_case("ndjson"));
        if is_jsonl {
            RecordFormat::Jsonl
        } else {
            RecordFormat::Csv
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RecordArgs {
    pub out: PathBuf,
    pub interval: Duration,
    pub duration: Option<Duration>,
    pub count: Option<u64>,
    pub format: Option<RecordFormat>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TelemetryRow {
    pub timestamp_unix: u64,
    pub cpu_temp_c: u8,
    pub cpu_util_pct: f32,
    pub fan_pct: u8,
    pub fan_rpm: u16,
    pub blend_t: f32,
    pub shift_mode: String,
    pub fan_mode: String,
    pub noise_budget: String,
    pub auto_mode: bool,
    pub cooler_boost: bool,
    pub ac_online: bool,
    pub battery_pct: u8,
    pub charge_rate_mw: i32,
    pub presence: String,
    /// dGPU temperature; `None` on single-fan boards or while the dGPU sleeps.
    pub gpu_temp_c: Option<u8>,
    /// GPU fan duty; `None` on single-fan boards.
    pub gpu_fan_pct: Option<u8>,
    /// GPU fan speed; `None` on single-fan boards.
    pub gpu_fan_rpm: Option<u16>,
}

/// Blank CSV cell for `None`.
fn csv_opt<T: std::fmt::Display>(v: Option<T>) -> String {
    v.map_or_else(String::new, |x| x.to_string())
}

impl TelemetryRow {
    pub fn from_status(timestamp_unix: u64, st: &StatusSnapshot) -> Self {
        Self {
            timestamp_unix,
            cpu_temp_c: st.telemetry.cpu_temp_c,
            cpu_util_pct: st.telemetry.cpu_util_pct,
            fan_pct: st.telemetry.fan_pct,
            fan_rpm: st.telemetry.fan_rpm,
            blend_t: st.blend_t,
            shift_mode: format!("{:?}", st.telemetry.shift_mode),
            fan_mode: format!("{:?}", st.telemetry.fan_mode),
            noise_budget: format!("{:?}", st.noise_budget),
            auto_mode: st.auto_mode_enabled,
            cooler_boost: st.telemetry.cooler_boost,
            ac_online: st.telemetry.ac_online,
            battery_pct: st.telemetry.battery_pct,
            charge_rate_mw: st.telemetry.charge_rate_mw,
            presence: format!("{:?}", st.presence),
            gpu_temp_c: st.telemetry.gpu_temp_c,
            gpu_fan_pct: st.telemetry.gpu_fan_pct,
            gpu_fan_rpm: st.telemetry.gpu_fan_rpm,
        }
    }

    pub const CSV_HEADER: &'static str = "timestamp_unix,cpu_temp_c,cpu_util_pct,fan_pct,fan_rpm,blend_t,shift_mode,fan_mode,noise_budget,auto_mode,cooler_boost,ac_online,battery_pct,charge_rate_mw,presence,gpu_temp_c,gpu_fan_pct,gpu_fan_rpm";

    pub fn to_csv_line(&self) -> String {
        format!(
            "{},{},{:.1},{},{},{:.3},{},{},{},{},{},{},{},{},{},{},{},{}",
            self.timestamp_unix,
            self.cpu_temp_c,
            self.cpu_util_pct,
            self.fan_pct,
            self.fan_rpm,
            self.blend_t,
            self.shift_mode,
            self.fan_mode,
            self.noise_budget,
            self.auto_mode,
            self.cooler_boost,
            self.ac_online,
            self.battery_pct,
            self.charge_rate_mw,
            self.presence,
            csv_opt(self.gpu_temp_c),
            csv_opt(self.gpu_fan_pct),
            csv_opt(self.gpu_fan_rpm)
        )
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RecordStats {
    pub samples: u64,
    pub min_temp_c: u8,
    pub sum_temp_c: u64,
    pub max_temp_c: u8,
    pub min_rpm: u16,
    pub sum_rpm: u64,
    pub max_rpm: u16,
}

impl RecordStats {
    pub fn push(&mut self, row: &TelemetryRow) {
        if self.samples == 0 {
            self.min_temp_c = row.cpu_temp_c;
            self.max_temp_c = row.cpu_temp_c;
            self.min_rpm = row.fan_rpm;
            self.max_rpm = row.fan_rpm;
        } else {
            self.min_temp_c = self.min_temp_c.min(row.cpu_temp_c);
            self.max_temp_c = self.max_temp_c.max(row.cpu_temp_c);
            self.min_rpm = self.min_rpm.min(row.fan_rpm);
            self.max_rpm = self.max_rpm.max(row.fan_rpm);
        }
        self.samples += 1;
        self.sum_temp_c += u64::from(row.cpu_temp_c);
        self.sum_rpm += u64::from(row.fan_rpm);
    }

    pub fn avg_temp_c(&self) -> f64 {
        if self.samples == 0 {
            0.0
        } else {
            self.sum_temp_c as f64 / self.samples as f64
        }
    }

    pub fn avg_rpm(&self) -> f64 {
        if self.samples == 0 {
            0.0
        } else {
            self.sum_rpm as f64 / self.samples as f64
        }
    }
}

fn record_error(stdout: &mut dyn Write, json: bool, code: &str, msg: &str, exit_code: u8) -> u8 {
    if json {
        if let Ok(line) = msi_ec_protocol::encode_line(&Response::error(code, msg)) {
            let _ = stdout.write_all(line.as_bytes());
        }
    } else {
        eprintln!("error: {msg}");
    }
    exit_code
}

pub fn run_record(stdout: &mut dyn Write, json: bool, pipe: &str, args: &RecordArgs) -> u8 {
    let format = RecordFormat::from_path_or_explicit(&args.out, args.format);

    let mut client = match connect(pipe, DEFAULT_BUSY_TIMEOUT) {
        Ok(c) => c,
        Err(e) => {
            return record_error(
                stdout,
                json,
                e.code(),
                &format!("record: failed to connect to {pipe}: {e}"),
                EXIT_UNREACHABLE,
            );
        }
    };

    let mut first_status = match client.call(&Request::GetStatus) {
        Ok(Response::Status(st)) => Some(st),
        Ok(Response::Standby(_)) => {
            return record_error(
                stdout,
                json,
                error_codes::STANDBY_MODE,
                "daemon is in Standby Mode (no active board profile); run `msi-ec onboard`",
                EXIT_FAILURE,
            );
        }
        Ok(Response::Error(e)) => {
            return record_error(stdout, json, &e.code, &e.message, EXIT_FAILURE);
        }
        Ok(other) => {
            return record_error(
                stdout,
                json,
                error_codes::INTERNAL,
                &format!("record: unexpected status response: {other:?}"),
                EXIT_FAILURE,
            );
        }
        Err(e) => {
            return record_error(
                stdout,
                json,
                e.code(),
                &format!("record: pipe error: {e}"),
                EXIT_UNREACHABLE,
            );
        }
    };

    if let Some(parent) = args.out.parent().filter(|p| !p.as_os_str().is_empty()) {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return record_error(
                stdout,
                json,
                error_codes::INTERNAL,
                &format!("failed to create {}: {e}", parent.display()),
                EXIT_FAILURE,
            );
        }
    }
    let file = match File::create(&args.out) {
        Ok(f) => f,
        Err(e) => {
            return record_error(
                stdout,
                json,
                error_codes::INTERNAL,
                &format!("failed to create {}: {e}", args.out.display()),
                EXIT_FAILURE,
            );
        }
    };
    let mut writer = BufWriter::new(file);
    if format == RecordFormat::Csv && writeln!(writer, "{}", TelemetryRow::CSV_HEADER).is_err() {
        return record_error(
            stdout,
            json,
            error_codes::INTERNAL,
            &format!("record: write error on {}", args.out.display()),
            EXIT_FAILURE,
        );
    }

    let started = Instant::now();
    let mut stats = RecordStats::default();
    loop {
        if let Some(max_samples) = args.count {
            if stats.samples >= max_samples {
                break;
            }
        }
        if let Some(max_dur) = args.duration {
            if stats.samples > 0 && started.elapsed() >= max_dur {
                break;
            }
        }

        let resp = match first_status.take() {
            Some(st) => Ok(Response::Status(st)),
            None => client.call(&Request::GetStatus),
        };
        match resp {
            Ok(Response::Status(st)) => {
                let ts = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let row = TelemetryRow::from_status(ts, &st);
                let line = match format {
                    RecordFormat::Csv => row.to_csv_line(),
                    RecordFormat::Jsonl => serde_json::to_string(&row).unwrap_or_default(),
                };
                if writeln!(writer, "{line}").is_err() || writer.flush().is_err() {
                    return record_error(
                        stdout,
                        json,
                        error_codes::INTERNAL,
                        &format!("record: write error on {}", args.out.display()),
                        EXIT_FAILURE,
                    );
                }
                stats.push(&row);
            }
            Ok(Response::Standby(_)) => {
                return record_error(
                    stdout,
                    json,
                    error_codes::STANDBY_MODE,
                    "daemon entered Standby Mode",
                    EXIT_FAILURE,
                );
            }
            Ok(Response::Error(e)) => {
                return record_error(stdout, json, &e.code, &e.message, EXIT_FAILURE);
            }
            Ok(other) => {
                return record_error(
                    stdout,
                    json,
                    error_codes::INTERNAL,
                    &format!("record: unexpected status response: {other:?}"),
                    EXIT_FAILURE,
                );
            }
            Err(e) => {
                return record_error(
                    stdout,
                    json,
                    e.code(),
                    &format!("record: pipe error: {e}"),
                    EXIT_UNREACHABLE,
                );
            }
        }

        if let Some(max_samples) = args.count {
            if stats.samples >= max_samples {
                break;
            }
        }
        if let Some(max_dur) = args.duration {
            if started.elapsed() >= max_dur {
                break;
            }
        }
        std::thread::sleep(args.interval);
    }

    if json {
        let _ = writeln!(
            stdout,
            "{}",
            serde_json::json!({
                "out": args.out.display().to_string(),
                "format": match format { RecordFormat::Csv => "csv", RecordFormat::Jsonl => "jsonl" },
                "samples": stats.samples,
                "min_temp_c": stats.min_temp_c,
                "avg_temp_c": stats.avg_temp_c(),
                "max_temp_c": stats.max_temp_c,
                "min_rpm": stats.min_rpm,
                "avg_rpm": stats.avg_rpm(),
                "max_rpm": stats.max_rpm,
            })
        );
    } else {
        let _ = writeln!(
            stdout,
            "Recorded {} samples to {} | CPU {}..{}C (avg {:.1}C) | Fan {}..{} RPM (avg {:.0} RPM)",
            stats.samples,
            args.out.display(),
            stats.min_temp_c,
            stats.max_temp_c,
            stats.avg_temp_c(),
            stats.min_rpm,
            stats.max_rpm,
            stats.avg_rpm()
        );
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use msi_ec_protocol::{FanMode, NoiseBudget, PresenceState, ShiftMode, TelemetrySnapshot};

    fn sample_row(temp: u8, rpm: u16) -> TelemetryRow {
        TelemetryRow::from_status(1_700_000_000, &sample_status(temp, rpm))
    }

    fn sample_status(temp: u8, rpm: u16) -> StatusSnapshot {
        StatusSnapshot {
            telemetry: TelemetrySnapshot {
                firmware: "14C4EMS1.116".into(),
                cpu_temp_c: temp,
                fan_pct: 40,
                fan_rpm: rpm,
                shift_mode: ShiftMode::Balanced,
                fan_mode: FanMode::Advanced,
                cooler_boost: false,
                ac_online: true,
                battery_pct: 80,
                charge_rate_mw: 0,
                cpu_util_pct: 25.5,
                charge_limit_pct: Some(80),
                keyboard_backlight: Some(1),
                fn_swapped: Some(false),
                gpu_temp_c: None,
                gpu_fan_pct: None,
                gpu_fan_rpm: None,
                battery_design_capacity_mwh: None,
                battery_full_capacity_mwh: None,
                battery_health_pct: None,
                battery_cycle_count: None,
                os_epp_percent: None,
                os_boost_mode: None,
                os_autonomous_mode: None,
                os_max_cpu_pct: None,
                os_power_overlay: None,
                cpu_freq_mhz: None,
                cpu_perf_pct: None,
                cpu_throttled: false,
            },
            auto_mode_enabled: true,
            noise_budget: NoiseBudget::Balanced,
            presence: PresenceState::Active,
            blend_t: 0.25,
            active_override_remaining_secs: None,
            reason: "ok".into(),
            last_receipt: None,
            top_up_active: false,
            top_up_revert_pct: None,
            top_up_target_pct: None,
            state_warning: None,
            trial: None,
            onboarding: None,
        }
    }

    #[test]
    fn format_auto_detection_uses_extension() {
        assert_eq!(
            RecordFormat::from_path_or_explicit(Path::new("out.csv"), None),
            RecordFormat::Csv
        );
        assert_eq!(
            RecordFormat::from_path_or_explicit(Path::new("out.jsonl"), None),
            RecordFormat::Jsonl
        );
        assert_eq!(
            RecordFormat::from_path_or_explicit(Path::new("out.ndjson"), None),
            RecordFormat::Jsonl
        );
        assert_eq!(
            RecordFormat::from_path_or_explicit(Path::new("out.csv"), Some(RecordFormat::Jsonl)),
            RecordFormat::Jsonl
        );
    }

    #[test]
    fn csv_and_stats_are_consistent() {
        let r1 = sample_row(50, 2000);
        let r2 = sample_row(70, 3000);
        assert_eq!(TelemetryRow::CSV_HEADER.split(',').count(), 18);
        assert_eq!(r1.to_csv_line().split(',').count(), 18);

        let mut stats = RecordStats::default();
        stats.push(&r1);
        stats.push(&r2);
        assert_eq!(stats.samples, 2);
        assert_eq!(stats.min_temp_c, 50);
        assert_eq!(stats.max_temp_c, 70);
        assert!((stats.avg_temp_c() - 60.0).abs() < 1e-6);
        assert_eq!(stats.min_rpm, 2000);
        assert_eq!(stats.max_rpm, 3000);
        assert!((stats.avg_rpm() - 2500.0).abs() < 1e-6);
    }

    #[test]
    fn gpu_columns_blank_when_absent() {
        let r = sample_row(50, 2000);
        assert!(TelemetryRow::CSV_HEADER.ends_with(",presence,gpu_temp_c,gpu_fan_pct,gpu_fan_rpm"));
        let line = r.to_csv_line();
        let cols: Vec<&str> = line.split(',').collect();
        assert_eq!(cols.len(), 18);
        assert_eq!(cols[14], "Active");
        assert_eq!(&cols[15..], ["", "", ""]);
        assert!(line.ends_with("Active,,,"), "{line}");

        let v: serde_json::Value = serde_json::to_value(&r).unwrap();
        assert!(v["gpu_temp_c"].is_null());
        assert!(v["gpu_fan_pct"].is_null());
        assert!(v["gpu_fan_rpm"].is_null());
        assert!(v.as_object().unwrap().contains_key("gpu_temp_c"));
    }

    #[test]
    fn gpu_columns_filled_when_present() {
        let mut st = sample_status(50, 2000);
        st.telemetry.gpu_temp_c = Some(62);
        st.telemetry.gpu_fan_pct = Some(48);
        st.telemetry.gpu_fan_rpm = Some(3400);
        let r = TelemetryRow::from_status(1_700_000_000, &st);
        let line = r.to_csv_line();
        let cols: Vec<&str> = line.split(',').collect();
        assert_eq!(cols.len(), 18);
        assert_eq!(&cols[15..], ["62", "48", "3400"]);

        let v: serde_json::Value = serde_json::to_value(&r).unwrap();
        assert_eq!(v["gpu_temp_c"], 62);
        assert_eq!(v["gpu_fan_pct"], 48);
        assert_eq!(v["gpu_fan_rpm"], 3400);

        // Sleeping dGPU: temperature blank, fan columns still present.
        st.telemetry.gpu_temp_c = None;
        let r = TelemetryRow::from_status(1_700_000_000, &st);
        let line = r.to_csv_line();
        let cols: Vec<&str> = line.split(',').collect();
        assert_eq!(&cols[15..], ["", "48", "3400"]);
        assert!(serde_json::to_value(&r).unwrap()["gpu_temp_c"].is_null());
    }
}
