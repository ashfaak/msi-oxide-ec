//! Human-readable rendering of daemon responses.

use std::fmt::Write as _;

use msi_ec_protocol::{
    BoardCapabilities, FanMode, NoiseBudget, OnboardingPhase, PresenceState, RpmFormulaWire,
    ShiftMode, StandbyReason, StandbyStatus, StatusSnapshot, VerificationReceipt,
};

use crate::duration::format_duration;

const LABEL_WIDTH: usize = 14;

pub fn shift_name(m: ShiftMode) -> &'static str {
    match m {
        ShiftMode::MaxBattery => "Max Battery",
        ShiftMode::Silent => "Silent",
        ShiftMode::Balanced => "Balanced",
        ShiftMode::HighPerformance => "High Performance",
    }
}

pub fn fan_mode_name(m: FanMode) -> &'static str {
    match m {
        FanMode::Auto => "Auto",
        FanMode::Silent => "Silent",
        FanMode::Basic => "Basic",
        FanMode::Advanced => "Advanced",
    }
}

pub fn budget_name(b: NoiseBudget) -> &'static str {
    match b {
        NoiseBudget::Quiet => "Quiet",
        NoiseBudget::Balanced => "Balanced",
        NoiseBudget::Uncapped => "Uncapped",
    }
}

pub fn presence_name(p: PresenceState) -> &'static str {
    match p {
        PresenceState::Active => "Active",
        PresenceState::IdlePresent => "Idle (present)",
        PresenceState::Away => "Away",
        PresenceState::Locked => "Locked",
        PresenceState::BagGuard => "Bag guard (lid closed)",
    }
}

pub fn on_off(b: bool) -> &'static str {
    if b {
        "ON"
    } else {
        "off"
    }
}

/// `0 (off)`, `1 (low)`, `2 (med)`, `3 (high)`; other levels as a number.
pub fn kbd_level_name(level: u8) -> String {
    match level {
        0 => "0 (off)".into(),
        1 => "1 (low)".into(),
        2 => "2 (med)".into(),
        3 => "3 (high)".into(),
        n => n.to_string(),
    }
}

fn charge_limit_line(s: &StatusSnapshot) -> String {
    let base = match s.telemetry.charge_limit_pct {
        Some(p) => format!("{p}%"),
        None => "n/a".into(),
    };
    if !s.top_up_active {
        return base;
    }
    let target_tag = match s.top_up_target_pct {
        Some(t) if t < 100 => format!(" {t}%"),
        _ => String::new(),
    };
    match s.top_up_revert_pct {
        Some(r) => format!("{base}  (top-up{target_tag} -> {r}%)"),
        None => format!("{base}  (top-up{target_tag})"),
    }
}

/// `+1.50 W` / `-12.35 W`; `0 W` when idle.
pub fn watts(mw: i32) -> String {
    if mw == 0 {
        "0 W".into()
    } else {
        format!("{:+.2} W", f64::from(mw) / 1000.0)
    }
}

/// `[######----]` for `t` in `0.0..=1.0` (clamped; NaN renders empty).
pub fn blend_bar(t: f32, width: usize) -> String {
    let t = if t.is_nan() { 0.0 } else { t.clamp(0.0, 1.0) };
    let filled = ((t * width as f32).round() as usize).min(width);
    format!("[{}{}]", "#".repeat(filled), "-".repeat(width - filled))
}

fn row(out: &mut String, label: &str, value: impl std::fmt::Display) {
    if label.len() >= LABEL_WIDTH {
        let _ = writeln!(out, "  {label} {value}");
    } else {
        let _ = writeln!(out, "  {label:<LABEL_WIDTH$}{value}");
    }
}

fn battery_health_line(t: &msi_ec_protocol::TelemetrySnapshot) -> Option<String> {
    let pct = t.battery_health_pct?;
    let mut s = format!("{pct:.1}%");
    if let (Some(full), Some(design)) = (t.battery_full_capacity_mwh, t.battery_design_capacity_mwh)
    {
        s.push_str(&format!(
            "  ({:.1} / {:.1} Wh",
            f64::from(full) / 1000.0,
            f64::from(design) / 1000.0
        ));
        if let Some(cycles) = t.battery_cycle_count {
            s.push_str(&format!(", {cycles} cycles"));
        }
        s.push(')');
    } else if let Some(cycles) = t.battery_cycle_count {
        s.push_str(&format!("  ({cycles} cycles)"));
    }
    Some(s)
}

pub fn boost_mode_name(mode: u8) -> &'static str {
    match mode {
        0 => "Disabled",
        1 => "Enabled",
        2 => "Aggressive",
        3 => "Efficient Enabled",
        4 => "Efficient Aggressive",
        5 => "Aggressive At Guaranteed",
        6 => "Efficient Aggressive At Guaranteed",
        _ => "Custom",
    }
}

fn os_power_line(t: &msi_ec_protocol::TelemetrySnapshot) -> Option<String> {
    let base = match (t.os_epp_percent, t.os_boost_mode) {
        (Some(epp), Some(boost)) => Some(format!(
            "EPP {epp}%  |  Boost {} ({boost})",
            boost_mode_name(boost)
        )),
        (Some(epp), None) => Some(format!("EPP {epp}%")),
        (None, Some(boost)) => Some(format!("Boost {} ({boost})", boost_mode_name(boost))),
        (None, None) => None,
    };
    let autonomous = match t.os_autonomous_mode {
        Some(true) => Some("Autonomous on"),
        Some(false) => Some("Autonomous off (PERFEPP inactive)"),
        None => None,
    };
    let mut parts: Vec<String> = Vec::new();
    parts.extend(base);
    parts.extend(autonomous.map(str::to_owned));
    parts.extend(t.os_max_cpu_pct.map(|pct| format!("Max CPU {pct}%")));
    parts.extend(
        t.os_power_overlay
            .as_deref()
            .map(|label| format!("Overlay {label}")),
    );
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("  |  "))
    }
}

/// `1.47 GHz (49%)`: live clock plus `% Processor Performance` of nominal.
fn cpu_clock_line(t: &msi_ec_protocol::TelemetrySnapshot) -> Option<String> {
    let mhz = t.cpu_freq_mhz?;
    let ghz = f64::from(mhz) / 1000.0;
    Some(match t.cpu_perf_pct {
        Some(p) => format!("{ghz:.2} GHz ({p:.0}%)"),
        None => format!("{ghz:.2} GHz"),
    })
}

/// One-line hardware-throttle warning with recovery steps.
fn cpu_throttle_warning(t: &msi_ec_protocol::TelemetrySnapshot) -> String {
    let clock = cpu_clock_line(t).map_or_else(String::new, |c| format!(" at {c}"));
    format!(
        "CPU clock{clock} is hardware-throttled far below what Windows requests \
         (lid-closed DPTF or EC BD PROCHOT); recover: open the lid, switch Shift / \
         Performance Mode, or unplug and replug AC"
    )
}

fn power_line(s: &StatusSnapshot) -> String {
    let t = &s.telemetry;
    let source = if t.ac_online { "AC" } else { "Battery" };
    let flow = match t.charge_rate_mw {
        r if r > 0 => "charging",
        r if r < 0 => "discharging",
        _ => "idle",
    };
    format!(
        "{source}  |  battery {}%  |  {flow} {}",
        t.battery_pct,
        watts(t.charge_rate_mw)
    )
}

/// `54 °C  |  fan 42% (2950 RPM)`; `asleep` while the dGPU sleeps.
fn gpu_line(s: &StatusSnapshot) -> String {
    let t = &s.telemetry;
    let temp = t
        .gpu_temp_c
        .map_or_else(|| "asleep".to_owned(), |c| format!("{c} °C"));
    let pct = t
        .gpu_fan_pct
        .map_or_else(|| "n/a".to_owned(), |p| format!("{p}%"));
    let rpm = t
        .gpu_fan_rpm
        .map_or_else(|| "n/a".to_owned(), |r| r.to_string());
    format!("{temp}  |  fan {pct} ({rpm} RPM)")
}

fn override_line(s: &StatusSnapshot) -> String {
    match (s.auto_mode_enabled, s.active_override_remaining_secs) {
        (true, _) => "none (Auto-Mode in control)".into(),
        (false, Some(secs)) => format!("active, {} remaining", format_duration(secs)),
        (false, None) => "active, no timer (indefinite or until idle)".into(),
    }
}

pub fn receipt_summary(r: &VerificationReceipt) -> String {
    let total = r.operations.len();
    if r.verified {
        format!(
            "VERIFIED ({total} register{})",
            if total == 1 { "" } else { "s" }
        )
    } else {
        let bad = r.operations.iter().filter(|o| !o.is_ok()).count();
        format!("UNVERIFIED ({bad} of {total} mismatched)")
    }
}

/// Aligned multi-line status dashboard.
pub fn render_status(s: &StatusSnapshot) -> String {
    let t = &s.telemetry;
    let mut out = String::new();
    let _ = writeln!(out, "msi-oxide-ec status");
    if let Some(w) = &s.state_warning {
        row(&mut out, "WARNING", w);
    }
    if t.cpu_throttled {
        row(&mut out, "THROTTLED", cpu_throttle_warning(t));
    }
    if let Some(t) = &s.trial {
        let formula = match t.rpm_formula {
            RpmFormulaWire::PeriodDivisor => "period_divisor",
            RpmFormulaWire::LinearFactor => "linear_factor",
        };
        row(
            &mut out,
            "Trial Mode",
            format!(
                "{} remaining ({} / {}, {}, gpu_fan={}) — in-memory only; run `msi-ec onboard --commit` to keep or `--revert` to stop",
                format_duration(t.remaining_secs),
                t.board_id,
                t.firmware,
                formula,
                yes_no(t.gpu_fan)
            ),
        );
    }
    if let Some(ob) = &s.onboarding {
        if ob.phase == OnboardingPhase::DraftActive {
            let mut parts = Vec::new();
            if let Some(p) = &ob.draft_path {
                parts.push(p.clone());
            }
            if let Some(c) = &ob.optional_candidates {
                let mut enabled = Vec::new();
                let mut candidates = Vec::new();
                if c.charge_limit_enabled {
                    enabled.push("charge-limit");
                } else if c.charge_limit_reg.is_some() {
                    candidates.push("charge-limit");
                }
                if c.keyboard_backlight_enabled {
                    enabled.push("kbd-backlight");
                } else if c.keyboard_backlight_candidate {
                    candidates.push("kbd-backlight");
                }
                if c.fn_swap_enabled {
                    enabled.push("fn-swap");
                } else if c.fn_swap_candidate {
                    candidates.push("fn-swap");
                }
                if enabled.is_empty() {
                    parts.push("extras enabled: none".to_owned());
                } else {
                    parts.push(format!("extras enabled: {}", enabled.join(", ")));
                }
                if !candidates.is_empty() {
                    parts.push(format!(
                        "candidates: {} — run `msi-ec onboard --extras`",
                        candidates.join(", ")
                    ));
                }
            }
            let detail = if parts.is_empty() {
                "active".to_owned()
            } else {
                parts.join("  |  ")
            };
            row(&mut out, "Draft Board", detail);
        }
    }
    row(&mut out, "Firmware", &t.firmware);
    row(&mut out, "CPU Temp", format!("{} °C", t.cpu_temp_c));
    row(
        &mut out,
        "Fan",
        format!("{}%  ({} RPM)", t.fan_pct, t.fan_rpm),
    );
    if t.gpu_temp_c.is_some() || t.gpu_fan_pct.is_some() || t.gpu_fan_rpm.is_some() {
        row(&mut out, "GPU", gpu_line(s));
    }
    row(&mut out, "Shift", shift_name(t.shift_mode));
    row(&mut out, "Fan Mode", fan_mode_name(t.fan_mode));
    row(&mut out, "Cooler Boost", on_off(t.cooler_boost));
    row(&mut out, "Charge Limit", charge_limit_line(s));
    row(
        &mut out,
        "Kbd Backlight",
        t.keyboard_backlight
            .map_or_else(|| "n/a".into(), kbd_level_name),
    );
    row(&mut out, "Win/Fn Swap", t.fn_swapped.map_or("n/a", on_off));
    row(&mut out, "Power", power_line(s));
    if let Some(health) = battery_health_line(t) {
        row(&mut out, "Batt Health", health);
    }
    if let Some(os_pwr) = os_power_line(t) {
        row(&mut out, "OS Power", os_pwr);
    }
    row(&mut out, "CPU Util", format!("{:.1}%", t.cpu_util_pct));
    if let Some(clock) = cpu_clock_line(t) {
        row(&mut out, "CPU Clock", clock);
    }
    row(&mut out, "Presence", presence_name(s.presence));
    row(&mut out, "Budget", budget_name(s.noise_budget));
    row(
        &mut out,
        "Blend t",
        format!("{:.2}  {}", s.blend_t, blend_bar(s.blend_t, 20)),
    );
    row(
        &mut out,
        "Control",
        if s.auto_mode_enabled {
            "Auto-Mode"
        } else {
            "Manual override"
        },
    );
    row(&mut out, "Override", override_line(s));
    row(
        &mut out,
        "Reason",
        if s.reason.is_empty() { "-" } else { &s.reason },
    );
    let last = match &s.last_receipt {
        None => "none yet".to_owned(),
        Some(r) => match &r.note {
            Some(n) => format!("{}  ({n})", receipt_summary(r)),
            None => receipt_summary(r),
        },
    };
    row(&mut out, "Last Receipt", last);
    out
}

/// Human-readable status view when the daemon is in read-only Standby Mode.
pub fn render_standby(s: &StandbyStatus) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "msi-oxide-ec status (Standby Mode — read-only)");
    let reason = match s.reason {
        StandbyReason::UnsupportedBoard => "unsupported board (no matching board profile)",
        StandbyReason::WmiUnavailable => "MSI_ACPI WMI unavailable",
    };
    row(&mut out, "State", reason);
    row(&mut out, "Firmware", &s.firmware);
    row(
        &mut out,
        "Model",
        format!("{} ({})", s.smbios_model, s.smbios_board_id),
    );
    row(&mut out, "Boards Dir", &s.boards_dir);
    if !s.known_prefixes.is_empty() {
        row(&mut out, "Known Prefixes", s.known_prefixes.join(", "));
    }
    if let Some(rev) = &s.last_trial_revert_reason {
        row(&mut out, "Last Revert", rev);
    }
    if let Some(ob) = &s.onboarding {
        if ob.phase == OnboardingPhase::Verified {
            row(
                &mut out,
                "Onboarding",
                format!(
                    "verified ({} / {}) — run `msi-ec onboard --start-trial`",
                    ob.board_id, ob.firmware
                ),
            );
        }
    }
    let _ = writeln!(
        out,
        "\nNo EC writes are active. Run `msi-ec onboard` from an elevated PowerShell prompt \
         to probe this laptop, test a conservative Trial Mode, and export an onboarding bundle."
    );
    out
}

fn yes_no(b: bool) -> &'static str {
    if b {
        "yes"
    } else {
        "no"
    }
}

/// `yes (writable, speed 0..150)` / `yes (read-only)` / `no`.
fn gpu_fan_capability(c: &BoardCapabilities) -> String {
    match (c.has_gpu_fan, c.gpu_curve_writable, c.gpu_speed_range) {
        (false, _, _) => "no".into(),
        (true, false, _) => "yes (read-only)".into(),
        (true, true, Some((lo, hi))) => format!("yes (writable, speed {lo}..{hi})"),
        (true, true, None) => "yes (writable)".into(),
    }
}

/// Aligned board-capabilities table for `capabilities`.
pub fn render_capabilities(c: &BoardCapabilities) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "msi-oxide-ec board capabilities");
    row(&mut out, "Board", format!("{} ({})", c.board_id, c.model));
    row(&mut out, "Firmware", &c.firmware);
    row(
        &mut out,
        "Fans",
        format!("{}  (speed {}..{})", c.fan_count, c.min_speed, c.max_speed),
    );
    row(&mut out, "GPU Fan", gpu_fan_capability(c));
    row(
        &mut out,
        "Charge Limit",
        c.charge_limit_range
            .map_or_else(|| "unsupported".into(), |(lo, hi)| format!("{lo}-{hi}%")),
    );
    row(
        &mut out,
        "Kbd Backlight",
        c.keyboard_backlight_max
            .map_or_else(|| "unsupported".into(), |m| format!("levels 0..{m}")),
    );
    row(&mut out, "Win/Fn Swap", yes_no(c.has_fn_swap));
    row(&mut out, "Webcam", yes_no(c.has_webcam));
    row(&mut out, "USB Share", yes_no(c.has_usb_share));
    out
}

/// Register-level write receipt for `mode` / `budget` / `boost`.
pub fn render_receipt(action: &str, r: &VerificationReceipt) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "{action}: {}", receipt_summary(r));
    if r.operations.is_empty() {
        let _ = writeln!(out, "  (no register writes were needed)");
    } else {
        out.push_str("  Reg   Before  Expected  Actual  Retries  Result\n");
        for o in &r.operations {
            let _ = writeln!(
                out,
                "  0x{:02X}  0x{:02X}    0x{:02X}      0x{:02X}    {:<9}{}",
                o.reg,
                o.before,
                o.expected,
                o.actual,
                o.retries,
                if o.is_ok() { "ok" } else { "MISMATCH" }
            );
        }
    }
    if let Some(n) = &r.note {
        let _ = writeln!(out, "  note: {n}");
    }
    out
}

/// Register-by-register expected vs actual table for `verify`.
pub fn render_verify(r: &VerificationReceipt) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "EC state: {}", receipt_summary(r));
    if r.operations.is_empty() {
        let _ = writeln!(out, "  (daemon has no expected register state yet)");
    } else {
        out.push_str("  Register  Expected  Actual  Status\n");
        for o in &r.operations {
            let _ = writeln!(
                out,
                "  0x{:02X}      0x{:02X}      0x{:02X}    {}",
                o.reg,
                o.expected,
                o.actual,
                if o.is_ok() { "ok" } else { "MISMATCH" }
            );
        }
    }
    if let Some(n) = &r.note {
        let _ = writeln!(out, "  note: {n}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use msi_ec_protocol::{RegisterVerification, TelemetrySnapshot};

    fn op(reg: u8, expected: u8, actual: u8) -> RegisterVerification {
        RegisterVerification {
            reg,
            before: 0xC0,
            expected,
            actual,
            retries: 0,
        }
    }

    fn status() -> StatusSnapshot {
        StatusSnapshot {
            telemetry: TelemetrySnapshot {
                firmware: "14C4EMS1.116".into(),
                cpu_temp_c: 61,
                fan_pct: 42,
                fan_rpm: 3120,
                shift_mode: ShiftMode::HighPerformance,
                fan_mode: FanMode::Auto,
                cooler_boost: true,
                ac_online: false,
                battery_pct: 87,
                charge_rate_mw: -12_345,
                cpu_util_pct: 17.4,
                charge_limit_pct: Some(100),
                keyboard_backlight: Some(2),
                fn_swapped: Some(true),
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
            auto_mode_enabled: false,
            noise_budget: NoiseBudget::Quiet,
            presence: PresenceState::IdlePresent,
            blend_t: 0.5,
            active_override_remaining_secs: Some(5_400),
            reason: "manual override".into(),
            last_receipt: Some(VerificationReceipt::from_operations(vec![op(
                0xD2, 0xC1, 0xC1,
            )])),
            top_up_active: true,
            top_up_revert_pct: Some(60),
            top_up_target_pct: Some(100),
            state_warning: None,
            trial: None,
            onboarding: None,
        }
    }

    #[test]
    fn status_dashboard_has_every_field_aligned() {
        let out = render_status(&status());
        for needle in [
            "Firmware      14C4EMS1.116",
            "CPU Temp      61 °C",
            "Fan           42%  (3120 RPM)",
            "Shift         High Performance",
            "Fan Mode      Auto",
            "Cooler Boost  ON",
            "Charge Limit  100%  (top-up -> 60%)",
            "Kbd Backlight 2 (med)",
            "Win/Fn Swap   ON",
            "Power         Battery  |  battery 87%  |  discharging -12.35 W",
            "CPU Util      17.4%",
            "Presence      Idle (present)",
            "Budget        Quiet",
            "Blend t       0.50  [##########----------]",
            "Control       Manual override",
            "Override      active, 1h30m remaining",
            "Reason        manual override",
            "Last Receipt  VERIFIED (1 register)",
        ] {
            assert!(out.contains(needle), "missing {needle:?} in:\n{out}");
        }
        // Every row's value starts at the same column.
        for line in out.lines().skip(1) {
            assert_eq!(&line[..2], "  ", "{line:?}");
            let b = line.as_bytes();
            assert_eq!(b[1 + LABEL_WIDTH], b' ', "label too long? {line:?}");
            assert_ne!(b[2 + LABEL_WIDTH], b' ', "value misaligned: {line:?}");
        }
    }

    #[test]
    fn status_auto_and_no_receipt() {
        let mut s = status();
        s.auto_mode_enabled = true;
        s.active_override_remaining_secs = None;
        s.last_receipt = None;
        s.reason.clear();
        s.telemetry.ac_online = true;
        s.telemetry.charge_rate_mw = 0;
        let out = render_status(&s);
        assert!(out.contains("Control       Auto-Mode"), "{out}");
        assert!(
            out.contains("Override      none (Auto-Mode in control)"),
            "{out}"
        );
        assert!(out.contains("Last Receipt  none yet"), "{out}");
        assert!(out.contains("Reason        -"), "{out}");
        assert!(out.contains("AC  |  battery 87%  |  idle 0 W"), "{out}");

        s.auto_mode_enabled = false;
        assert!(render_status(&s).contains("no timer"));
    }

    #[test]
    fn status_cpu_clock_and_throttle_rows() {
        let mut s = status();
        let out = render_status(&s);
        assert!(!out.contains("CPU Clock"), "{out}");
        assert!(!out.contains("THROTTLED"), "{out}");

        s.telemetry.cpu_freq_mhz = Some(1_470);
        s.telemetry.cpu_perf_pct = Some(49.0);
        let out = render_status(&s);
        assert!(out.contains("CPU Clock     1.47 GHz (49%)"), "{out}");
        s.telemetry.cpu_perf_pct = None;
        assert!(render_status(&s).contains("CPU Clock     1.47 GHz\n"));

        s.telemetry.cpu_freq_mhz = Some(200);
        s.telemetry.cpu_perf_pct = Some(7.0);
        s.telemetry.cpu_throttled = true;
        let out = render_status(&s);
        let second = out.lines().nth(1).unwrap();
        assert!(
            second.starts_with("  THROTTLED     CPU clock at 0.20 GHz (7%)"),
            "{out}"
        );
        for needle in ["DPTF", "BD PROCHOT", "open the lid", "replug AC"] {
            assert!(second.contains(needle), "missing {needle:?}: {second}");
        }
    }

    #[test]
    fn status_state_warning_row() {
        let mut s = status();
        assert!(!render_status(&s).contains("WARNING"));
        s.state_warning = Some("Persisted top-up state ignored".into());
        let out = render_status(&s);
        let second = out.lines().nth(1).unwrap();
        assert_eq!(
            second, "  WARNING       Persisted top-up state ignored",
            "{out}"
        );
    }

    #[test]
    fn capabilities_table() {
        let mut c = BoardCapabilities {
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
        let out = render_capabilities(&c);
        for needle in [
            "Board         MS-14C4 (Prestige 14)",
            "Fans          1  (speed 0..150)",
            "GPU Fan       no",
            "Charge Limit  50-100%",
            "Kbd Backlight levels 0..3",
            "Win/Fn Swap   yes",
            "Webcam        no",
        ] {
            assert!(out.contains(needle), "missing {needle:?} in:\n{out}");
        }
        c.charge_limit_range = None;
        c.keyboard_backlight_max = None;
        c.has_gpu_fan = true;
        let out = render_capabilities(&c);
        assert!(out.contains("Charge Limit  unsupported"), "{out}");
        assert!(out.contains("Kbd Backlight unsupported"), "{out}");
        assert!(out.contains("GPU Fan       yes (read-only)"), "{out}");
        c.gpu_curve_writable = true;
        c.gpu_speed_range = Some((0, 150));
        let out = render_capabilities(&c);
        assert!(
            out.contains("GPU Fan       yes (writable, speed 0..150)"),
            "{out}"
        );
        c.gpu_speed_range = None;
        assert!(render_capabilities(&c).contains("GPU Fan       yes (writable)\n"));
    }

    #[test]
    fn status_gpu_row_only_on_dual_fan_boards() {
        // Single-fan board: no GPU row at all.
        let s = status();
        let out = render_status(&s);
        assert!(!out.contains("  GPU "), "{out}");

        let mut s = status();
        s.telemetry.gpu_temp_c = Some(54);
        s.telemetry.gpu_fan_pct = Some(42);
        s.telemetry.gpu_fan_rpm = Some(2950);
        let out = render_status(&s);
        assert!(
            out.contains("GPU           54 °C  |  fan 42% (2950 RPM)"),
            "{out}"
        );
        // The GPU row sits directly after the Fan row.
        let lines: Vec<&str> = out.lines().collect();
        let fan = lines.iter().position(|l| l.starts_with("  Fan  ")).unwrap();
        assert!(lines[fan + 1].starts_with("  GPU  "), "{out}");

        // Sleeping dGPU.
        s.telemetry.gpu_temp_c = None;
        s.telemetry.gpu_fan_pct = Some(0);
        s.telemetry.gpu_fan_rpm = Some(0);
        let out = render_status(&s);
        assert!(
            out.contains("GPU           asleep  |  fan 0% (0 RPM)"),
            "{out}"
        );
        // Alignment still holds with the extra row.
        for line in out.lines().skip(1) {
            let b = line.as_bytes();
            assert_eq!(b[1 + LABEL_WIDTH], b' ', "{line:?}");
            assert_ne!(b[2 + LABEL_WIDTH], b' ', "{line:?}");
        }
    }

    #[test]
    fn status_hardware_preferences() {
        let mut s = status();
        s.top_up_active = false;
        s.top_up_revert_pct = None;
        s.telemetry.charge_limit_pct = Some(60);
        s.telemetry.keyboard_backlight = Some(0);
        s.telemetry.fn_swapped = Some(false);
        let out = render_status(&s);
        assert!(out.contains("Charge Limit  60%\n"), "{out}");
        assert!(out.contains("Kbd Backlight 0 (off)"), "{out}");
        assert!(out.contains("Win/Fn Swap   off"), "{out}");
        // Older daemon / board without the features.
        s.telemetry.charge_limit_pct = None;
        s.telemetry.keyboard_backlight = None;
        s.telemetry.fn_swapped = None;
        let out = render_status(&s);
        assert!(out.contains("Charge Limit  n/a"), "{out}");
        assert!(out.contains("Kbd Backlight n/a"), "{out}");
        assert!(out.contains("Win/Fn Swap   n/a"), "{out}");
        assert_eq!(kbd_level_name(3), "3 (high)");
        assert_eq!(kbd_level_name(7), "7");
    }

    #[test]
    fn receipts() {
        let ok =
            VerificationReceipt::from_operations(vec![op(0xD2, 0xC1, 0xC1), op(0x98, 0x80, 0x80)]);
        let out = render_receipt("Shift mode -> Silent", &ok);
        assert!(
            out.starts_with("Shift mode -> Silent: VERIFIED (2 registers)"),
            "{out}"
        );
        assert!(
            out.contains("0xD2  0xC0    0xC1      0xC1    0        ok"),
            "{out}"
        );

        let bad = VerificationReceipt::from_operations(vec![op(0xD2, 0xC1, 0xC0), op(0x98, 1, 1)])
            .with_note("write dropped");
        let out = render_receipt("x", &bad);
        assert!(out.contains("UNVERIFIED (1 of 2 mismatched)"), "{out}");
        assert!(out.contains("MISMATCH"), "{out}");
        assert!(out.contains("note: write dropped"), "{out}");

        let empty = VerificationReceipt::from_operations(vec![]);
        assert!(render_receipt("x", &empty).contains("no register writes"));
    }

    #[test]
    fn verify_table() {
        let r =
            VerificationReceipt::from_operations(vec![op(0xD2, 0xC1, 0xC1), op(0xD4, 0x0D, 0x8D)]);
        let out = render_verify(&r);
        assert!(out.contains("UNVERIFIED (1 of 2 mismatched)"), "{out}");
        assert!(out.contains("Register  Expected  Actual  Status"), "{out}");
        assert!(out.contains("0xD2      0xC1      0xC1    ok"), "{out}");
        assert!(
            out.contains("0xD4      0x0D      0x8D    MISMATCH"),
            "{out}"
        );
        assert!(render_verify(&VerificationReceipt::from_operations(vec![]))
            .contains("VERIFIED (0 registers)"));
    }

    #[test]
    fn helpers() {
        assert_eq!(watts(1_500), "+1.50 W");
        assert_eq!(watts(-12_345), "-12.35 W");
        assert_eq!(watts(0), "0 W");
        assert_eq!(blend_bar(0.0, 4), "[----]");
        assert_eq!(blend_bar(1.0, 4), "[####]");
        assert_eq!(blend_bar(2.0, 4), "[####]");
        assert_eq!(blend_bar(-1.0, 4), "[----]");
        assert_eq!(blend_bar(f32::NAN, 4), "[----]");
        assert_eq!(on_off(true), "ON");
        for m in ShiftMode::ALL {
            assert!(!shift_name(m).is_empty());
        }
    }

    #[test]
    fn battery_health_row_only_when_present() {
        let mut s = status();
        assert!(!render_status(&s).contains("Batt Health"));
        assert!(!render_status(&s).contains("OS Power"));

        s.telemetry.battery_health_pct = Some(74.4);
        s.telemetry.battery_full_capacity_mwh = Some(38_999);
        s.telemetry.battery_design_capacity_mwh = Some(52_440);
        s.telemetry.battery_cycle_count = Some(142);
        s.telemetry.os_epp_percent = Some(50);
        s.telemetry.os_boost_mode = Some(2);
        let out = render_status(&s);
        assert!(
            out.contains("Batt Health   74.4%")
                && out.contains("39.0 / 52.4 Wh")
                && out.contains("142 cycles")
                && out.contains("OS Power      EPP 50%  |  Boost Aggressive (2)"),
            "{out}"
        );

        s.telemetry.os_autonomous_mode = Some(true);
        let out = render_status(&s);
        assert!(
            out.contains("OS Power      EPP 50%  |  Boost Aggressive (2)  |  Autonomous on"),
            "{out}"
        );
        s.telemetry.os_autonomous_mode = Some(false);
        let out = render_status(&s);
        assert!(
            out.contains("Boost Aggressive (2)  |  Autonomous off (PERFEPP inactive)"),
            "{out}"
        );

        s.telemetry.os_max_cpu_pct = Some(80);
        s.telemetry.os_power_overlay = Some("best_power_efficiency".into());
        let out = render_status(&s);
        assert!(
            out.contains(
                "Autonomous off (PERFEPP inactive)  |  Max CPU 80%  |  Overlay best_power_efficiency"
            ),
            "{out}"
        );
    }

    #[test]
    fn os_power_row_max_cpu_and_overlay_only() {
        let mut s = status();
        s.telemetry.os_max_cpu_pct = Some(50);
        let out = render_status(&s);
        assert!(out.contains("OS Power      Max CPU 50%"), "{out}");
        s.telemetry.os_max_cpu_pct = None;
        s.telemetry.os_power_overlay = Some("balanced".into());
        let out = render_status(&s);
        assert!(out.contains("OS Power      Overlay balanced"), "{out}");
    }

    #[test]
    fn standby_alignment_and_verified_onboarding_row() {
        use msi_ec_protocol::{OnboardingSummary, RpmFormulaWire};
        let mut st = StandbyStatus {
            reason: StandbyReason::UnsupportedBoard,
            firmware: "16V5EMS1.107".into(),
            smbios_model: "Vector GP68HX".into(),
            smbios_board_id: "MS-16V5".into(),
            known_prefixes: vec!["14C4EMS1.".into(), "SIMULATED-UNMATCHED.".into()],
            boards_dir: r"C:\ProgramData\msi-oxide-ec\boards".into(),
            last_trial_revert_reason: None,
            onboarding: None,
        };
        let out = render_standby(&st);
        assert!(
            out.contains("Known Prefixes 14C4EMS1., SIMULATED-UNMATCHED."),
            "{out}"
        );
        assert!(!out.contains("Onboarding"), "{out}");

        st.onboarding = Some(OnboardingSummary {
            phase: OnboardingPhase::Verified,
            probe_id: Some("p1".into()),
            firmware: "16V5EMS1.107".into(),
            board_id: "MS-16V5".into(),
            fan_count: 2,
            write_checks_ok: Some(true),
            detected_rpm_formula: Some(RpmFormulaWire::PeriodDivisor),
            ambiguous_rpm: false,
            cpu_raw_before: None,
            cpu_raw_during: None,
            last_revert_reason: None,
            draft_path: None,
            optional_candidates: None,
        });
        let out = render_standby(&st);
        assert!(
            out.contains("Onboarding    verified (MS-16V5 / 16V5EMS1.107)"),
            "{out}"
        );
        assert!(out.contains("msi-ec onboard --start-trial"), "{out}");
    }

    #[test]
    fn status_draft_board_row() {
        use msi_ec_protocol::{OnboardingSummary, OptionalFeatureCandidates};
        let mut s = status();
        s.onboarding = Some(OnboardingSummary {
            phase: OnboardingPhase::DraftActive,
            probe_id: None,
            firmware: "16V5EMS1.107".into(),
            board_id: "MS-16V5".into(),
            fan_count: 2,
            write_checks_ok: Some(true),
            detected_rpm_formula: None,
            ambiguous_rpm: false,
            cpu_raw_before: None,
            cpu_raw_during: None,
            last_revert_reason: None,
            draft_path: Some(r"boards\drafts\draft-ms-16v5.toml".into()),
            optional_candidates: Some(OptionalFeatureCandidates {
                charge_limit_reg: Some(0xEF),
                charge_limit_enabled: true,
                keyboard_backlight_candidate: true,
                keyboard_backlight_enabled: false,
                fn_swap_candidate: true,
                fn_swap_enabled: false,
            }),
        });
        let out = render_status(&s);
        assert!(out.contains("Draft Board   "), "{out}");
        assert!(out.contains("extras enabled: charge-limit"), "{out}");
        assert!(out.contains("candidates: kbd-backlight, fn-swap"), "{out}");
        assert!(out.contains("msi-ec onboard --extras"), "{out}");
    }
}
