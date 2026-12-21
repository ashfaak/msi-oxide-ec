//! `eframe`/`egui` 3-tab UI: Dashboard, Curves, and Settings.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;
use msi_ec_core::{blend_curves, BoardProfile, DaemonConfig, FanCurve, TopUpSchedule, Weekday};
use msi_ec_protocol::{
    error_codes, BoardCapabilities, ContextHint, FanCurveSpec, FanMode, FanTarget, NoiseBudget,
    OnboardingPhase, OnboardingSummary, OptionalFeatureCandidates, OverrideDuration, PresenceState,
    Request, Response, RpmFormulaWire, ShiftMode, StandbyStatus, StatusSnapshot, TelemetrySnapshot,
    WIRE_PROTOCOL_VERSION,
};

use crate::icon::{build_tray_icon, TrayVisualState};
use crate::pipe_client;
use crate::rules::{SessionContext, TrayRulesConfig};
use crate::sensors::{format_end_clock, list_running_gui_apps, local_time_hm};

pub const DAEMON_CONFIG_PATH: &str = r"C:\ProgramData\msi-oxide-ec\config.toml";

const COL_QUIET: egui::Color32 = egui::Color32::from_rgb(32, 178, 140); // #20B28C
const COL_BALANCED: egui::Color32 = egui::Color32::from_rgb(56, 152, 236); // #3898EC
const COL_UNCAPPED: egui::Color32 = egui::Color32::from_rgb(245, 158, 11); // #F59E0B
const COL_AUTO: egui::Color32 = egui::Color32::from_rgb(34, 211, 238); // #22D3EE
const COL_BOOST: egui::Color32 = egui::Color32::from_rgb(239, 68, 68); // #EF4444

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeMode {
    System,
    Dark,
    Light,
}

#[derive(Debug, Clone, Copy)]
struct ThemePalette {
    is_light: bool,
    canvas: egui::Color32,
    card: egui::Color32,
    well: egui::Color32,
    border: egui::Color32,
    text_primary: egui::Color32,
    text_muted: egui::Color32,
    grid: egui::Color32,
    widget_inactive: egui::Color32,
    widget_hovered: egui::Color32,
    widget_active: egui::Color32,
}

impl ThemePalette {
    fn dark() -> Self {
        Self {
            is_light: false,
            canvas: egui::Color32::from_rgb(20, 23, 31),
            card: egui::Color32::from_rgb(28, 33, 44),
            well: egui::Color32::from_rgb(24, 28, 38),
            border: egui::Color32::from_rgb(42, 49, 64),
            text_primary: egui::Color32::from_rgb(230, 236, 245),
            text_muted: egui::Color32::from_rgb(139, 149, 168),
            grid: egui::Color32::from_rgb(37, 44, 58),
            widget_inactive: egui::Color32::from_rgb(36, 43, 58),
            widget_hovered: egui::Color32::from_rgb(46, 55, 74),
            widget_active: egui::Color32::from_rgb(54, 66, 88),
        }
    }

    fn light() -> Self {
        Self {
            is_light: true,
            canvas: egui::Color32::from_rgb(243, 245, 249),
            card: egui::Color32::from_rgb(255, 255, 255),
            well: egui::Color32::from_rgb(234, 238, 245),
            border: egui::Color32::from_rgb(210, 217, 229),
            text_primary: egui::Color32::from_rgb(23, 28, 38),
            text_muted: egui::Color32::from_rgb(92, 103, 125),
            grid: egui::Color32::from_rgb(222, 228, 238),
            widget_inactive: egui::Color32::from_rgb(235, 239, 246),
            widget_hovered: egui::Color32::from_rgb(220, 227, 240),
            widget_active: egui::Color32::from_rgb(205, 216, 235),
        }
    }
}

#[derive(Debug, Clone)]
struct Toast {
    text: String,
    is_error: bool,
    created: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveTab {
    Dashboard,
    CurveEditor,
    Automation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CurveTarget {
    QuietAnchor,
    MaxAnchor,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverrideChoice {
    Mins30,
    Hour1,
    UntilIdle,
    Indefinite,
}

impl OverrideChoice {
    pub fn to_duration(self) -> OverrideDuration {
        match self {
            OverrideChoice::Mins30 => OverrideDuration::ForSecs(1800),
            OverrideChoice::Hour1 => OverrideDuration::ForSecs(3600),
            OverrideChoice::UntilIdle => OverrideDuration::UntilIdle,
            OverrideChoice::Indefinite => OverrideDuration::Indefinite,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            OverrideChoice::Mins30 => "30 min",
            OverrideChoice::Hour1 => "1 hour",
            OverrideChoice::UntilIdle => "Until idle",
            OverrideChoice::Indefinite => "Until I change it",
        }
    }

    pub fn tooltip(self) -> &'static str {
        match self {
            OverrideChoice::Mins30 => {
                "Hold this manual profile for 30 minutes, then return to Auto."
            }
            OverrideChoice::Hour1 => "Hold this manual profile for 1 hour, then return to Auto.",
            OverrideChoice::UntilIdle => {
                "Hold until CPU load settles below low-load threshold, then return to Auto."
            }
            OverrideChoice::Indefinite => {
                "Keep this manual profile active until you switch back to Auto."
            }
        }
    }
}

/// Maps live daemon state to the 4-stop stepped slider (`0=Quiet`, `1=Balanced`, `2=Uncapped`, `3=Auto`).
pub fn profile_slider_stop(st: &StatusSnapshot) -> u8 {
    if st.auto_mode_enabled {
        3
    } else {
        match st.noise_budget {
            NoiseBudget::Quiet => 0,
            NoiseBudget::Balanced => 1,
            NoiseBudget::Uncapped => 2,
        }
    }
}

/// User-friendly label for EC `ShiftMode` (CPU power ceiling).
pub fn perf_mode_label(mode: ShiftMode) -> &'static str {
    match mode {
        ShiftMode::MaxBattery => "Battery Saver",
        ShiftMode::Silent => "Silent",
        ShiftMode::Balanced => "Balanced",
        ShiftMode::HighPerformance => "Performance",
    }
}

pub fn budget_label(budget: NoiseBudget) -> &'static str {
    match budget {
        NoiseBudget::Quiet => "Quiet",
        NoiseBudget::Balanced => "Balanced",
        NoiseBudget::Uncapped => "Uncapped",
    }
}

pub fn fan_mode_label(mode: FanMode) -> &'static str {
    match mode {
        FanMode::Auto => "Auto",
        FanMode::Silent => "Silent",
        FanMode::Basic => "Basic",
        FanMode::Advanced => "Advanced",
    }
}

pub fn presence_label(presence: PresenceState) -> &'static str {
    match presence {
        PresenceState::Active => "Active",
        PresenceState::IdlePresent => "Idle",
        PresenceState::Away => "Away",
        PresenceState::Locked => "Locked",
        PresenceState::BagGuard => "Bag Guard",
    }
}

pub fn rpm_formula_label(formula: RpmFormulaWire) -> &'static str {
    match formula {
        RpmFormulaWire::PeriodDivisor => "Period Divisor",
        RpmFormulaWire::LinearFactor => "Linear Factor",
    }
}

/// Derives a [`BoardProfile`] using live [`BoardCapabilities`] when available,
/// falling back to `BoardProfile::ms_14c4()` only when `caps` is `None`.
pub fn effective_board_profile(caps: Option<&BoardCapabilities>) -> BoardProfile {
    let mut board = BoardProfile::ms_14c4();
    if let Some(c) = caps {
        board.board_id = c.board_id.clone();
        board.model = c.model.clone();
        board.min_speed = c.min_speed;
        board.max_speed = c.max_speed;
    }
    board
}

/// Resets automation & policy limits to `DaemonConfig::default()` while
/// preserving the user's custom CPU/GPU fan curves.
pub fn restore_policy_defaults_preserving_curves(cfg: &mut DaemonConfig) {
    let quiet = cfg.quiet_anchor;
    let max = cfg.max_anchor;
    let gpu_quiet = cfg.gpu_quiet_anchor;
    let gpu_max = cfg.gpu_max_anchor;
    *cfg = DaemonConfig::default();
    cfg.quiet_anchor = quiet;
    cfg.max_anchor = max;
    cfg.gpu_quiet_anchor = gpu_quiet;
    cfg.gpu_max_anchor = gpu_max;
}

/// One timestamped telemetry sample for the Dashboard sparklines.
#[derive(Debug, Clone, Copy)]
pub struct TelemetrySample {
    pub cpu_temp_c: u8,
    pub fan_rpm: u16,
    pub gpu_temp_c: Option<u8>,
    pub recorded_at: Instant,
}

/// Appends a [`TelemetrySample`] to the rolling 60-sample history buffer.
pub fn push_telemetry_sample(history: &mut VecDeque<TelemetrySample>, sample: TelemetrySample) {
    while history.len() >= 60 {
        history.pop_front();
    }
    history.push_back(sample);
}

/// Formats how old a sparkline sample is relative to now (`"Now"`, `"-12s"`, `"-1m 05s"`).
pub fn format_sample_age(age_secs: u64) -> String {
    if age_secs == 0 {
        "Now".to_owned()
    } else if age_secs < 60 {
        format!("-{age_secs}s")
    } else {
        format!("-{}m {:02}s", age_secs / 60, age_secs % 60)
    }
}

/// Maps a horizontal pointer coordinate inside a sparkline rect to a sample index in `0..len`.
pub fn sparkline_hover_index(pointer_x: f32, left: f32, width: f32, len: usize) -> Option<usize> {
    if len < 2 || width <= 0.0 {
        return None;
    }
    let frac = ((pointer_x - left) / width).clamp(0.0, 1.0);
    Some((frac * (len - 1) as f32).round() as usize)
}

/// Shown instead of "not connected" while the daemon is alive but its pipe
/// stayed busy (e.g. a slow EC read): the pollers keep retrying.
pub const SERVICE_BUSY_TEXT: &str = "Service busy — retrying...";

/// Formats the footer connection status line. `busy`: the last poll failed
/// only because the pipe stayed busy.
pub fn footer_connection_text(
    status: Option<&StatusSnapshot>,
    standby: Option<&StandbyStatus>,
    busy: bool,
) -> String {
    match (status, standby) {
        (Some(st), _) => format!(
            "Connected to Oxide EC service • {}",
            perf_mode_label(st.telemetry.shift_mode),
        ),
        (None, Some(_)) => "Connected to Oxide EC service • Standby Mode (read-only)".to_owned(),
        (None, None) if busy => SERVICE_BUSY_TEXT.to_owned(),
        (None, None) => "Service not connected".to_owned(),
    }
}

/// `(title, detail)` for the Dashboard card shown without any daemon status.
pub fn disconnected_banner_text(last_error: Option<&str>, busy: bool) -> (String, String) {
    if busy {
        return (
            SERVICE_BUSY_TEXT.to_owned(),
            "The Oxide EC service is running but did not answer in time; \
             the dashboard refreshes automatically."
                .to_owned(),
        );
    }
    (
        "Service not running".to_owned(),
        last_error.map_or_else(
            || "Start the msi-oxide-ec Windows service, or click Retry below.".to_owned(),
            str::to_owned,
        ),
    )
}

/// `1.47 GHz`: live CPU clock from `cpu_freq_mhz`.
pub fn format_cpu_clock(mhz: u32) -> String {
    format!("{:.2} GHz", f64::from(mhz) / 1000.0)
}

/// CPU card footer: `Load 23% • 1.47 GHz • Mode: Balanced` (clock only when known).
pub fn cpu_load_line(t: &msi_ec_protocol::TelemetrySnapshot) -> String {
    let clock = t
        .cpu_freq_mhz
        .map(|mhz| format!(" • {}", format_cpu_clock(mhz)))
        .unwrap_or_default();
    format!(
        "Load {:.0}%{clock} • Mode: {}",
        t.cpu_util_pct,
        perf_mode_label(t.shift_mode)
    )
}

/// Dashboard banner text while the CPU is hardware-throttled below Windows
/// (`None` when it is not). Mentions the daemon's recovery cooling when the
/// policy reason shows it engaged.
pub fn cpu_throttle_banner(st: &StatusSnapshot) -> Option<String> {
    let t = &st.telemetry;
    if !t.cpu_throttled {
        return None;
    }
    let clock = t
        .cpu_freq_mhz
        .map(|mhz| format!(" ({})", format_cpu_clock(mhz)))
        .unwrap_or_default();
    let recovery = if st.reason.contains("hw throttle") {
        " Recovery cooling active (max fans, Shift capped; turbo off when OS power sync is on)."
    } else {
        ""
    };
    Some(format!(
        "CPU hardware-throttled{clock}: the clock is far below what Windows requests \
         (lid-closed DPTF or EC BD PROCHOT).{recovery} Open the lid, switch Performance Mode, \
         or unplug and replug AC."
    ))
}

/// Formats `(tooltip, status_menu_text)` for the system tray icon. `busy`:
/// the last poll failed only because the pipe stayed busy.
pub fn tray_status_strings(
    status: Option<&StatusSnapshot>,
    standby: Option<&StandbyStatus>,
    busy: bool,
) -> (String, String) {
    match (status, standby) {
        (Some(st), _) => {
            let mode = if st.telemetry.cooler_boost {
                "Cooler Boost"
            } else if st.auto_mode_enabled {
                "Auto"
            } else {
                budget_label(st.noise_budget)
            };
            let override_tag = st
                .active_override_remaining_secs
                .map(|rem| format!(" (Auto at {})", format_end_clock(local_time_hm(), rem)))
                .unwrap_or_default();
            let tip = format!(
                "Oxide EC: {mode}{override_tag} | {}°C | {} RPM | {}",
                st.telemetry.cpu_temp_c,
                st.telemetry.fan_rpm,
                perf_mode_label(st.telemetry.shift_mode)
            );
            let menu_str = format!(
                "{mode}{override_tag} • {}°C • {} RPM",
                st.telemetry.cpu_temp_c, st.telemetry.fan_rpm
            );
            (tip, menu_str)
        }
        (None, Some(sb)) => (
            "Oxide EC: Standby — Click to open Guided Onboarding".to_owned(),
            format!("Standby ({}) • Click to open Onboarding", sb.firmware),
        ),
        (None, None) if busy => (
            format!("Oxide EC: {SERVICE_BUSY_TEXT}"),
            format!("Oxide EC: {SERVICE_BUSY_TEXT}"),
        ),
        (None, None) => (
            "Oxide EC: disconnected".to_owned(),
            "Oxide EC: disconnected".to_owned(),
        ),
    }
}

/// Charge-limit range (%) to offer. Unknown capabilities (not fetched yet, or
/// a pre-v2 daemon) fall back to the legacy `50..=100`.
pub fn charge_limit_range(caps: Option<&BoardCapabilities>) -> Option<(u8, u8)> {
    caps.map_or(Some((50, 100)), |c| c.charge_limit_range)
}

/// Highest keyboard backlight level; legacy default `3` when unknown.
pub fn keyboard_backlight_max(caps: Option<&BoardCapabilities>) -> Option<u8> {
    caps.map_or(Some(3), |c| c.keyboard_backlight_max)
}

/// Whether the Win/Fn swap toggle applies; assumed supported when unknown.
pub fn fn_swap_supported(caps: Option<&BoardCapabilities>) -> bool {
    caps.is_none_or(|c| c.has_fn_swap)
}

/// Whether to show GPU telemetry: the board reports a GPU fan, or live
/// telemetry carries any GPU field. Single-fan boards stay unchanged.
fn has_gpu_ui(caps: Option<&BoardCapabilities>, st: Option<&StatusSnapshot>) -> bool {
    caps.is_some_and(|c| c.has_gpu_fan)
        || st.is_some_and(|s| {
            let t = &s.telemetry;
            t.gpu_temp_c.is_some() || t.gpu_fan_pct.is_some() || t.gpu_fan_rpm.is_some()
        })
}

/// Whether the Curves tab may edit a separate GPU curve.
fn has_gpu_curve_editor(caps: Option<&BoardCapabilities>) -> bool {
    caps.is_some_and(|c| c.has_gpu_fan && c.gpu_curve_writable)
}

/// `62°C`, or `Asleep` while the dGPU sleeps.
fn format_gpu_temp(temp: Option<u8>) -> String {
    match temp {
        Some(t) => format!("{t}°C"),
        None => "Asleep".to_owned(),
    }
}

/// One-line note when the daemon's wire protocol differs from this tray's.
pub fn protocol_mismatch_note(daemon: Option<u32>) -> Option<String> {
    match daemon? {
        v if v < WIRE_PROTOCOL_VERSION => Some(format!(
            "The Oxide EC service is older than this app (protocol v{v}, app v{WIRE_PROTOCOL_VERSION}). \
             Update the service; some controls use default ranges."
        )),
        v if v > WIRE_PROTOCOL_VERSION => Some(format!(
            "The Oxide EC service is newer than this app (protocol v{v}, app v{WIRE_PROTOCOL_VERSION}). \
             Update the tray app for full support."
        )),
        _ => None,
    }
}

/// Formats milliwatts into compact signed Watts (`+18.4 W`, `-9.2 W`, `0.0 W`).
pub fn format_watts(mw: i32) -> String {
    if mw == 0 {
        "0.0 W".to_owned()
    } else {
        format!("{:+.1} W", mw as f32 / 1000.0)
    }
}

// ---------------------------------------------------------------------------
// Guided onboarding wizard (pure helpers, unit-tested)
// ---------------------------------------------------------------------------

/// Trial window (seconds) the wizard requests via `msi-ec onboard --start-trial`.
pub const WIZARD_TRIAL_SECS: u32 = 180;
/// The trial must run at least this long before "Keep Draft Board" unlocks.
pub const TRIAL_COMMIT_MIN_ELAPSED_SECS: u64 = 15;
/// Period-divisor RPM constant (`RPM = 478000 / raw`).
pub const RPM_PERIOD_DIVISOR: u32 = 478_000;
const GITHUB_REPO_URL: &str = "https://github.com/ashfaak/msi-oxide-ec";
const ISSUE_BASE_URL: &str = "https://github.com/ashfaak/msi-oxide-ec/issues/new";

/// The four wizard steps, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum WizardStep {
    IdentifyProbe,
    Verify,
    SafeTrial,
    ExportCalibrate,
}

impl WizardStep {
    pub const ALL: [WizardStep; 4] = [
        WizardStep::IdentifyProbe,
        WizardStep::Verify,
        WizardStep::SafeTrial,
        WizardStep::ExportCalibrate,
    ];

    pub fn number(self) -> u8 {
        match self {
            WizardStep::IdentifyProbe => 1,
            WizardStep::Verify => 2,
            WizardStep::SafeTrial => 3,
            WizardStep::ExportCalibrate => 4,
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            WizardStep::IdentifyProbe => "Identify & Probe",
            WizardStep::Verify => "Verify (Admin)",
            WizardStep::SafeTrial => "Safe Trial (Admin)",
            WizardStep::ExportCalibrate => "Export & Calibrate",
        }
    }
}

/// The wizard step the daemon's onboarding summary resumes on.
///
/// `Standby` (or no summary from an older daemon) -> Identify & Probe;
/// Whether the Dashboard should show the Guided Onboarding card.
pub fn should_show_dashboard_wizard(
    trial_active: bool,
    is_draft_active: bool,
    draft_dismissed: bool,
) -> bool {
    trial_active || (is_draft_active && !draft_dismissed)
}

fn dismissed_marker_path() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .map(|p| p.join("msi-oxide-ec").join("onboarding_dismissed.txt"))
}

fn is_draft_dismissed_for_fw(firmware: &str) -> bool {
    let Some(path) = dismissed_marker_path() else {
        return false;
    };
    std::fs::read_to_string(path).is_ok_and(|s| s.trim() == firmware.trim())
}

fn persist_draft_dismissed_for_fw(firmware: &str) {
    let Some(path) = dismissed_marker_path() else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(path, firmware.trim());
}

/// `Probed` -> Verify; `Verified` -> Safe Trial when the write checks passed
/// (else stay on Verify to show the failure); `Trial` -> Safe Trial;
/// `DraftActive` -> Export & Calibrate.
pub fn wizard_step_for(summary: Option<&OnboardingSummary>) -> WizardStep {
    let Some(s) = summary else {
        return WizardStep::IdentifyProbe;
    };
    match s.phase {
        OnboardingPhase::Standby => WizardStep::IdentifyProbe,
        OnboardingPhase::Probed => WizardStep::Verify,
        OnboardingPhase::Verified if s.write_checks_ok == Some(true) => WizardStep::SafeTrial,
        OnboardingPhase::Verified => WizardStep::Verify,
        OnboardingPhase::Trial => WizardStep::SafeTrial,
        OnboardingPhase::DraftActive => WizardStep::ExportCalibrate,
    }
}

/// Both candidate decodings of a raw fan tachometer value:
/// `(PeriodDivisor = 478000 / raw, LinearFactor = raw)`. A zero reading
/// (fan stopped) has no period-divisor value.
pub fn rpm_formula_preview(raw: u16) -> (Option<u32>, u32) {
    let period = (raw != 0).then(|| RPM_PERIOD_DIVISOR / u32::from(raw));
    (period, u32::from(raw))
}

/// `--formula` value for `msi-ec onboard --start-trial`.
pub fn formula_cli_arg(f: RpmFormulaWire) -> &'static str {
    match f {
        RpmFormulaWire::PeriodDivisor => "period-divisor",
        RpmFormulaWire::LinearFactor => "linear-factor",
    }
}

/// "Keep Draft Board" is allowed once the write checks passed and the trial
/// has run for at least [`TRIAL_COMMIT_MIN_ELAPSED_SECS`]. `trial_duration_secs`
/// is the trial window (or the largest remaining time observed for it).
pub fn trial_commit_allowed(
    write_checks_ok: Option<bool>,
    remaining_secs: u64,
    trial_duration_secs: u64,
) -> bool {
    write_checks_ok == Some(true)
        && trial_duration_secs.saturating_sub(remaining_secs) >= TRIAL_COMMIT_MIN_ELAPSED_SECS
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

/// Short pre-filled "board support" issue URL (the bundle is attached by hand).
pub fn onboarding_issue_url(board_id: &str, firmware: &str) -> String {
    let title = format!("Board support: {board_id} ({firmware})");
    format!(
        "{ISSUE_BASE_URL}?template=board-probe.yml&title={}",
        url_encode_component(&title)
    )
}

fn format_countdown(secs: u64) -> String {
    format!("{}:{:02}", secs / 60, secs % 60)
}

pub struct TrayHandles {
    pub tray_icon: tray_icon::TrayIcon,
    pub last_tooltip: String,
    pub last_menu_status: String,
    pub last_cooler_boost_on: bool,
    pub last_visual_state: TrayVisualState,
}

pub struct SharedState {
    pub pipe_name: String,
    pub latest_status: Option<StatusSnapshot>,
    pub last_standby: Option<StandbyStatus>,
    pub last_error: Option<String>,
    /// `last_error` came from a busy pipe (daemon alive but slow), not a
    /// stopped service: show "busy — retrying" instead of "disconnected".
    pub last_error_is_busy: bool,
    pub last_action_msg: Option<(String, bool)>,
    pub rules: TrayRulesConfig,
    pub last_session: SessionContext,
    pub last_hint: Option<ContextHint>,
    pub quitting: bool,
    pub hwnd: Option<isize>,
    pub egui_ctx: Option<egui::Context>,
    /// Board feature set from `get_capabilities`; `None` until fetched, while
    /// disconnected, or when the daemon predates protocol v2.
    pub capabilities: Option<BoardCapabilities>,
    /// Wire protocol version reported by the daemon's `pong`.
    pub daemon_protocol_version: Option<u32>,
}

impl SharedState {
    pub fn new(pipe_name: String) -> Self {
        Self {
            pipe_name,
            latest_status: None,
            last_standby: None,
            last_error: None,
            last_error_is_busy: false,
            last_action_msg: None,
            rules: TrayRulesConfig::load_or_default(),
            last_session: SessionContext::default(),
            last_hint: None,
            quitting: false,
            hwnd: None,
            egui_ctx: None,
            capabilities: None,
            daemon_protocol_version: None,
        }
    }

    /// The last poll failed only because the daemon's pipe stayed busy.
    pub fn connection_busy(&self) -> bool {
        self.last_error.is_some() && self.last_error_is_busy
    }

    pub fn visual_state(&self) -> TrayVisualState {
        let Some(st) = &self.latest_status else {
            return if self.last_standby.is_some() {
                TrayVisualState::Standby
            } else {
                TrayVisualState::Disconnected
            };
        };
        if st.telemetry.cooler_boost {
            return TrayVisualState::CoolerBoost;
        }
        if st.auto_mode_enabled {
            return TrayVisualState::Auto;
        }
        match st.noise_budget {
            NoiseBudget::Quiet => TrayVisualState::Quiet,
            NoiseBudget::Balanced => TrayVisualState::Balanced,
            NoiseBudget::Uncapped => TrayVisualState::Uncapped,
        }
    }
}

#[cfg(windows)]
pub fn win32_show_window(hwnd: Option<isize>) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        IsIconic, SetForegroundWindow, ShowWindowAsync, SW_RESTORE, SW_SHOWNORMAL,
    };
    if let Some(h) = hwnd {
        // SAFETY: `h` is the application's own top-level HWND from CreationContext.
        unsafe {
            let hwnd = HWND(h as *mut _);
            let cmd = if IsIconic(hwnd).as_bool() {
                SW_RESTORE
            } else {
                SW_SHOWNORMAL
            };
            let _ = ShowWindowAsync(hwnd, cmd);
            let _ = SetForegroundWindow(hwnd);
        }
    }
}

#[cfg(not(windows))]
pub fn win32_show_window(_hwnd: Option<isize>) {}

#[cfg(windows)]
pub fn win32_close_window(hwnd: Option<isize>) {
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};
    if let Some(h) = hwnd {
        // SAFETY: `h` is the application's own top-level HWND from CreationContext.
        unsafe {
            let _ = PostMessageW(Some(HWND(h as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
}

#[cfg(not(windows))]
pub fn win32_close_window(_hwnd: Option<isize>) {}

/// Applies the embedded Win32 icon resource (ID `1`) to both `ICON_BIG` (Alt-Tab / taskbar)
/// and `ICON_SMALL` (title bar) so Windows taskbar & Explorer show the Oxide EC icon cleanly.
#[cfg(windows)]
pub fn win32_apply_taskbar_icon(hwnd: Option<isize>) {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, LoadImageW, SendMessageW, ICON_BIG, ICON_SMALL, IMAGE_ICON, LR_SHARED,
        SM_CXICON, SM_CXSMICON, SM_CYICON, SM_CYSMICON, WM_SETICON,
    };

    let Some(h) = hwnd else {
        return;
    };
    // SAFETY: `h` is the application's own top-level HWND; resource ID 1 is embedded by build.rs.
    unsafe {
        let Ok(hinst) = GetModuleHandleW(None) else {
            return;
        };
        let hwnd = HWND(h as *mut _);
        let res_id = PCWSTR(1usize as *const u16);

        let big_w = GetSystemMetrics(SM_CXICON).max(32);
        let big_h = GetSystemMetrics(SM_CYICON).max(32);
        if let Ok(hicon_big) = LoadImageW(
            Some(hinst.into()),
            res_id,
            IMAGE_ICON,
            big_w,
            big_h,
            LR_SHARED,
        ) {
            let _ = SendMessageW(
                hwnd,
                WM_SETICON,
                Some(WPARAM(ICON_BIG as usize)),
                Some(LPARAM(hicon_big.0 as isize)),
            );
        }

        let sm_w = GetSystemMetrics(SM_CXSMICON).max(16);
        let sm_h = GetSystemMetrics(SM_CYSMICON).max(16);
        if let Ok(hicon_sm) = LoadImageW(
            Some(hinst.into()),
            res_id,
            IMAGE_ICON,
            sm_w,
            sm_h,
            LR_SHARED,
        ) {
            let _ = SendMessageW(
                hwnd,
                WM_SETICON,
                Some(WPARAM(ICON_SMALL as usize)),
                Some(LPARAM(hicon_sm.0 as isize)),
            );
        }
    }
}

#[cfg(not(windows))]
pub fn win32_apply_taskbar_icon(_hwnd: Option<isize>) {}

fn configure_visuals(ctx: &egui::Context, p: &ThemePalette) {
    let mut visuals = if p.is_light {
        egui::Visuals::light()
    } else {
        egui::Visuals::dark()
    };
    visuals.panel_fill = p.canvas;
    visuals.window_fill = p.card;
    visuals.faint_bg_color = p.well;
    visuals.extreme_bg_color = p.canvas;
    visuals.override_text_color = Some(p.text_primary);
    visuals.window_stroke = egui::Stroke::new(1.0_f32, p.border);
    visuals.widgets.noninteractive.bg_fill = p.card;
    visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0_f32, p.border);
    visuals.widgets.noninteractive.corner_radius = egui::CornerRadius::same(8);
    visuals.widgets.inactive.bg_fill = p.widget_inactive;
    visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0_f32, p.border);
    visuals.widgets.inactive.corner_radius = egui::CornerRadius::same(6);
    visuals.widgets.hovered.bg_fill = p.widget_hovered;
    visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0_f32, COL_BALANCED);
    visuals.widgets.hovered.corner_radius = egui::CornerRadius::same(6);
    visuals.widgets.active.bg_fill = p.widget_active;
    visuals.widgets.active.corner_radius = egui::CornerRadius::same(6);
    visuals.selection.bg_fill = egui::Color32::from_rgba_unmultiplied(56, 152, 236, 70);
    visuals.selection.stroke = egui::Stroke::new(1.0_f32, COL_BALANCED);
    ctx.set_visuals(visuals);
}

fn card_frame(p: &ThemePalette) -> egui::Frame {
    egui::Frame::new()
        .fill(p.card)
        .stroke(egui::Stroke::new(1.0_f32, p.border))
        .corner_radius(egui::CornerRadius::same(8))
        .inner_margin(egui::Margin::same(12))
}

pub struct TrayApp {
    pub shared: Arc<Mutex<SharedState>>,
    tab: ActiveTab,
    theme_mode: ThemeMode,
    applied_light: Option<bool>,
    daemon_cfg: DaemonConfig,
    saved_daemon_cfg: DaemonConfig,
    saved_rules: TrayRulesConfig,
    curve_target: CurveTarget,
    /// Fan bank edited on the Curves tab; forced to CPU unless the board has
    /// a writable GPU curve.
    curve_fan: FanTarget,
    preview_blend_t: f32,
    new_quiet_app_input: String,
    new_uncapped_app_input: String,
    running_apps_cache: Vec<String>,
    diag_lines: Vec<(bool, String)>,
    diag_running: bool,
    diag_rx: Option<mpsc::Receiver<Vec<(bool, String)>>>,
    history: VecDeque<TelemetrySample>,
    last_history_push: Option<Instant>,
    hovered_sparkline_idx: Option<usize>,
    last_theme_check: Instant,
    cached_system_light: bool,
    charge_limit_input: u8,
    charge_limit_synced: bool,
    charge_limit_dirty: bool,
    top_up_target_input: u8,
    override_choice: OverrideChoice,
    start_at_login: bool,
    preview_test_until: Option<Instant>,
    toast: Option<Toast>,
    /// RPM formula chosen in the onboarding wizard for `--start-trial`.
    selected_formula: RpmFormulaWire,
    /// Probe whose detected RPM formula last seeded `selected_formula`.
    formula_synced_probe: Option<String>,
    /// The Guided Onboarding Wizard is shown in Standby Mode.
    wizard_open: bool,
    /// Auto-open the wizard once per run when onboarding is in progress.
    wizard_auto_checked: bool,
    /// Largest `remaining_secs` observed for the current trial (its window
    /// as far as this dashboard knows); `None` outside Trial Mode.
    trial_max_remaining: Option<u64>,
    /// User dismissed (or navigated away from) the post-commit Step 4 card.
    draft_wizard_dismissed: bool,
    /// Firmware for which `draft_wizard_dismissed` was loaded from disk.
    draft_dismiss_checked_fw: Option<String>,
    /// Optional features tested via UAC `[Test]` in this session (`ChargeLimit`,
    /// `KeyboardBacklight`, `FnSwap`).
    tested_optional_features: [bool; 3],
}

impl TrayApp {
    pub fn new(cc: &eframe::CreationContext<'_>, shared: Arc<Mutex<SharedState>>) -> Self {
        let is_light = crate::startup::system_prefers_light_theme();
        let palette = if is_light {
            ThemePalette::light()
        } else {
            ThemePalette::dark()
        };
        configure_visuals(&cc.egui_ctx, &palette);

        let hwnd = raw_window_handle::HasWindowHandle::window_handle(cc)
            .ok()
            .and_then(|h| match h.as_raw() {
                raw_window_handle::RawWindowHandle::Win32(w) => Some(w.hwnd.get()),
                _ => None,
            });
        win32_apply_taskbar_icon(hwnd);

        let daemon_cfg = load_daemon_config_or_default();
        let saved_rules = {
            let mut guard = shared.lock().unwrap();
            guard.hwnd = hwnd;
            guard.egui_ctx = Some(cc.egui_ctx.clone());
            guard.rules.clone()
        };
        Self {
            shared,
            tab: ActiveTab::Dashboard,
            theme_mode: ThemeMode::System,
            applied_light: Some(is_light),
            saved_daemon_cfg: daemon_cfg.clone(),
            daemon_cfg,
            saved_rules,
            curve_target: CurveTarget::QuietAnchor,
            curve_fan: FanTarget::Cpu,
            preview_blend_t: 0.35,
            new_quiet_app_input: String::new(),
            new_uncapped_app_input: String::new(),
            running_apps_cache: Vec::new(),
            diag_lines: Vec::new(),
            diag_running: false,
            diag_rx: None,
            history: VecDeque::with_capacity(60),
            last_history_push: None,
            hovered_sparkline_idx: None,
            last_theme_check: Instant::now(),
            cached_system_light: is_light,
            charge_limit_input: 80,
            charge_limit_synced: false,
            charge_limit_dirty: false,
            top_up_target_input: 100,
            override_choice: OverrideChoice::Indefinite,
            start_at_login: crate::startup::is_startup_enabled(),
            preview_test_until: None,
            toast: None,
            selected_formula: RpmFormulaWire::PeriodDivisor,
            formula_synced_probe: None,
            wizard_open: false,
            wizard_auto_checked: false,
            trial_max_remaining: None,
            draft_wizard_dismissed: false,
            draft_dismiss_checked_fw: None,
            tested_optional_features: [false; 3],
        }
    }

    fn current_palette(&mut self, ctx: &egui::Context) -> ThemePalette {
        let want_light = match self.theme_mode {
            ThemeMode::System => {
                if self.last_theme_check.elapsed() >= Duration::from_secs(3) {
                    self.cached_system_light = crate::startup::system_prefers_light_theme();
                    self.last_theme_check = Instant::now();
                }
                self.cached_system_light
            }
            ThemeMode::Dark => false,
            ThemeMode::Light => true,
        };
        let p = if want_light {
            ThemePalette::light()
        } else {
            ThemePalette::dark()
        };
        if self.applied_light != Some(want_light) {
            configure_visuals(ctx, &p);
            self.applied_light = Some(want_light);
        }
        p
    }

    fn show_toast(&mut self, text: impl Into<String>, is_error: bool) {
        self.toast = Some(Toast {
            text: text.into(),
            is_error,
            created: Instant::now(),
        });
    }

    fn send_command(&mut self, req: Request, label: &str) -> bool {
        let pipe = self.shared.lock().unwrap().pipe_name.clone();
        let mut ok = true;
        let msg = match pipe_client::call_ok(&pipe, &req) {
            Ok(Response::Status(st)) => {
                let mut g = self.shared.lock().unwrap();
                g.latest_status = Some(st);
                g.last_error = None;
                format!("{label}: refreshed")
            }
            Ok(Response::Applied(receipt)) | Ok(Response::Verified(receipt)) => {
                let refreshed = pipe_client::call_ok(&pipe, &Request::GetStatus);
                if let Ok(Response::Status(st)) = refreshed {
                    let mut g = self.shared.lock().unwrap();
                    g.latest_status = Some(st);
                    g.last_error = None;
                }
                if !receipt.verified {
                    ok = false;
                }
                format!(
                    "{label}: {} ({} ops)",
                    if receipt.verified {
                        "verified"
                    } else {
                        "mismatch"
                    },
                    receipt.operations.len()
                )
            }
            Ok(Response::ConfigReloaded { note }) => {
                format!("{label}: reloaded ({})", note.unwrap_or_default())
            }
            // Standby Mode is a valid state, not an error (e.g. "Refresh Status").
            Ok(Response::Standby(sb)) => {
                let mut g = self.shared.lock().unwrap();
                g.last_standby = Some(sb);
                g.latest_status = None;
                g.last_error = None;
                format!("{label}: Standby Mode (read-only)")
            }
            Ok(other) => format!("{label}: {other:?}"),
            Err(e) => {
                ok = false;
                format!("{label} failed: {e}")
            }
        };
        self.show_toast(msg, !ok);
        ok
    }

    fn apply_slider_stop(&mut self, stop: u8) {
        match stop {
            0 => {
                self.send_command(
                    Request::SetNoiseBudget {
                        budget: NoiseBudget::Quiet,
                        duration: Some(self.override_choice.to_duration()),
                    },
                    "Profile Quiet",
                );
            }
            1 => {
                self.send_command(
                    Request::SetNoiseBudget {
                        budget: NoiseBudget::Balanced,
                        duration: Some(self.override_choice.to_duration()),
                    },
                    "Profile Balanced",
                );
            }
            2 => {
                self.send_command(
                    Request::SetNoiseBudget {
                        budget: NoiseBudget::Uncapped,
                        duration: Some(self.override_choice.to_duration()),
                    },
                    "Profile Uncapped",
                );
            }
            _ => {
                self.send_command(Request::SetAutoMode, "Profile Auto");
            }
        }
    }

    // Tray visual synchronization is handled by the Win32 tray host via `sync_tray_handles`.

    fn curves_dirty(&self) -> bool {
        self.daemon_cfg.quiet_anchor != self.saved_daemon_cfg.quiet_anchor
            || self.daemon_cfg.max_anchor != self.saved_daemon_cfg.max_anchor
            || self.daemon_cfg.gpu_quiet_anchor != self.saved_daemon_cfg.gpu_quiet_anchor
            || self.daemon_cfg.gpu_max_anchor != self.saved_daemon_cfg.gpu_max_anchor
    }

    fn settings_dirty(&self) -> bool {
        self.daemon_cfg != self.saved_daemon_cfg
            || self.shared.lock().unwrap().rules != self.saved_rules
    }

    fn draw_header(
        &mut self,
        ui: &mut egui::Ui,
        p: &ThemePalette,
        status: Option<&StatusSnapshot>,
        standby: Option<&StandbyStatus>,
    ) {
        ui.horizontal(|ui| {
            let (emblem_rect, _) =
                ui.allocate_exact_size(egui::vec2(20.0, 20.0), egui::Sense::hover());
            let c = emblem_rect.center();
            ui.painter()
                .circle_stroke(c, 8.0, egui::Stroke::new(2.2_f32, COL_QUIET));
            ui.painter().circle_filled(c, 2.5, COL_UNCAPPED);

            ui.label(
                egui::RichText::new("Oxide EC")
                    .size(16.0)
                    .strong()
                    .color(p.text_primary),
            );

            ui.add_space(16.0);
            let prev_tab = self.tab;
            let curves_dirty = self.curves_dirty();
            let settings_dirty = self.settings_dirty();
            ui.selectable_value(&mut self.tab, ActiveTab::Dashboard, "Dashboard");
            let curves_resp = ui.selectable_value(&mut self.tab, ActiveTab::CurveEditor, "Curves");
            if curves_dirty {
                let dot_pos =
                    egui::pos2(curves_resp.rect.right() - 2.0, curves_resp.rect.top() + 3.0);
                ui.painter().circle_filled(dot_pos, 3.0, COL_UNCAPPED);
            }
            let settings_resp =
                ui.selectable_value(&mut self.tab, ActiveTab::Automation, "Settings");
            if settings_dirty {
                let dot_pos = egui::pos2(
                    settings_resp.rect.right() - 2.0,
                    settings_resp.rect.top() + 3.0,
                );
                ui.painter().circle_filled(dot_pos, 3.0, COL_UNCAPPED);
            }
            if self.tab != prev_tab && self.tab != ActiveTab::Dashboard {
                if let Some(st) = status {
                    if let Some(o) = st
                        .onboarding
                        .as_ref()
                        .filter(|o| o.phase == OnboardingPhase::DraftActive)
                    {
                        self.draft_wizard_dismissed = true;
                        self.draft_dismiss_checked_fw = Some(o.firmware.clone());
                        persist_draft_dismissed_for_fw(&o.firmware);
                    }
                }
            }

            let busy = self.shared.lock().unwrap().connection_busy();
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let (pill_text, pill_col) = match (status, standby) {
                    (Some(st), _) => {
                        let verified = st.last_receipt.as_ref().map(|r| r.verified).unwrap_or(true);
                        let fw = st.telemetry.firmware.chars().take(7).collect::<String>();
                        if verified {
                            (format!("Verified • {fw}"), COL_QUIET)
                        } else {
                            (format!("Mismatch • {fw}"), COL_UNCAPPED)
                        }
                    }
                    (None, Some(sb)) => {
                        let fw = sb.firmware.chars().take(7).collect::<String>();
                        (format!("Standby • {fw}"), COL_UNCAPPED)
                    }
                    (None, None) if busy => ("Busy • retrying".to_owned(), COL_UNCAPPED),
                    (None, None) => ("Disconnected".to_owned(), p.text_muted),
                };
                egui::Frame::new()
                    .fill(p.well)
                    .stroke(egui::Stroke::new(1.0_f32, p.border))
                    .corner_radius(egui::CornerRadius::same(12))
                    .inner_margin(egui::Margin::symmetric(10, 4))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            let (dot_rect, _) =
                                ui.allocate_exact_size(egui::vec2(7.0, 7.0), egui::Sense::hover());
                            ui.painter().circle_filled(dot_rect.center(), 3.5, pill_col);
                            ui.label(egui::RichText::new(pill_text).size(11.5).color(pill_col))
                                .on_hover_text(
                                    "Live EC read-back verification status and active firmware ID.",
                                );
                        });
                    });
            });
        });
    }

    fn draw_footer(
        &self,
        ui: &mut egui::Ui,
        p: &ThemePalette,
        status: Option<&StatusSnapshot>,
        standby: Option<&StandbyStatus>,
    ) {
        let (pipe, busy) = {
            let g = self.shared.lock().unwrap();
            (g.pipe_name.clone(), g.connection_busy())
        };
        let conn = footer_connection_text(status, standby, busy);
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(conn).size(11.5).color(p.text_muted))
                .on_hover_text(format!("IPC pipe: {pipe}"));

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let link_resp = ui
                    .add(
                        egui::Label::new(
                            egui::RichText::new("GitHub ↗")
                                .size(11.5)
                                .color(COL_BALANCED),
                        )
                        .sense(egui::Sense::click()),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(format!("Open {GITHUB_REPO_URL}"));
                if link_resp.clicked() {
                    let _ = crate::open_url_in_browser(GITHUB_REPO_URL);
                }
                ui.label(
                    egui::RichText::new(format!("v{} •", env!("CARGO_PKG_VERSION")))
                        .size(11.5)
                        .color(p.text_muted),
                );
            });
        });
    }

    fn draw_toast(&mut self, ctx: &egui::Context, p: &ThemePalette) {
        let Some(t) = self.toast.clone() else {
            return;
        };
        if !t.is_error && t.created.elapsed() >= Duration::from_secs(3) {
            self.toast = None;
            return;
        }
        let stroke_col = if t.is_error { COL_BOOST } else { COL_QUIET };
        egui::Area::new(egui::Id::new("toast_overlay"))
            .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-16.0, -34.0))
            .show(ctx, |ui| {
                ui.set_max_width(480.0);
                egui::Frame::new()
                    .fill(p.card)
                    .stroke(egui::Stroke::new(1.2_f32, stroke_col))
                    .corner_radius(egui::CornerRadius::same(8))
                    .inner_margin(egui::Margin::symmetric(12, 8))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::Label::new(egui::RichText::new(&t.text).size(12.0).color(
                                    if t.is_error {
                                        COL_BOOST
                                    } else {
                                        p.text_primary
                                    },
                                ))
                                .wrap(),
                            );
                            if ui.small_button("×").clicked() {
                                self.toast = None;
                            }
                        });
                    });
            });
    }

    fn draw_dashboard(&mut self, ui: &mut egui::Ui, p: &ThemePalette) {
        let (status, standby, last_err, busy, active_hint, caps, daemon_proto) = {
            let g = self.shared.lock().unwrap();
            (
                g.latest_status.clone(),
                g.last_standby.clone(),
                g.last_error.clone(),
                g.connection_busy(),
                g.last_hint.clone(),
                g.capabilities.clone(),
                g.daemon_protocol_version,
            )
        };
        let charge_range = charge_limit_range(caps.as_ref());
        let kbd_max = keyboard_backlight_max(caps.as_ref());
        let fn_swap_ok = fn_swap_supported(caps.as_ref());

        let Some(st) = status else {
            self.trial_max_remaining = None;
            if let Some(sb) = standby {
                let summary = sb.onboarding.clone();
                // Resume an onboarding in progress when the dashboard reopens.
                if !self.wizard_auto_checked {
                    self.wizard_auto_checked = true;
                    if summary.as_ref().is_some_and(|s| {
                        matches!(s.phase, OnboardingPhase::Probed | OnboardingPhase::Verified)
                    }) {
                        self.wizard_open = true;
                    }
                }
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    card_frame(p).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        if self.wizard_open {
                            ui.horizontal(|ui| {
                                ui.label(
                                    egui::RichText::new("Standby Mode")
                                        .size(12.5)
                                        .strong()
                                        .color(COL_UNCAPPED),
                                );
                                ui.label(
                                    egui::RichText::new(format!(
                                        "• {} • {} ({})",
                                        sb.firmware, sb.smbios_model, sb.smbios_board_id
                                    ))
                                    .size(12.0)
                                    .color(p.text_muted),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui.small_button("Refresh").clicked() {
                                            self.send_command(
                                                Request::GetStatus,
                                                "Refresh Status",
                                            );
                                        }
                                    },
                                );
                            });
                        } else {
                            ui.label(
                                egui::RichText::new("Standby Mode (unsupported board)")
                                    .size(15.0)
                                    .strong()
                                    .color(COL_UNCAPPED),
                            );
                            ui.add_space(4.0);
                            ui.label(
                                egui::RichText::new(format!(
                                    "Firmware: {}  •  Model: {} ({})",
                                    sb.firmware, sb.smbios_model, sb.smbios_board_id
                                ))
                                .size(12.5)
                                .color(p.text_primary),
                            );
                            ui.add_space(4.0);
                            ui.label(
                                egui::RichText::new(
                                    "No EC writes active. Run Guided Onboarding to safely probe, test, and save a draft profile.",
                                )
                                .size(12.0)
                                .color(p.text_muted),
                            );
                            if let Some(rev) = &sb.last_trial_revert_reason {
                                ui.add_space(4.0);
                                ui.label(
                                    egui::RichText::new(format!("Last trial revert: {rev}"))
                                        .size(11.5)
                                        .color(COL_UNCAPPED),
                                );
                            }
                            ui.add_space(8.0);
                            ui.horizontal(|ui| {
                                if ui
                                    .add(
                                        egui::Button::new(
                                            egui::RichText::new("Start Guided Onboarding")
                                                .strong()
                                                .color(egui::Color32::BLACK),
                                        )
                                        .fill(COL_UNCAPPED),
                                    )
                                    .on_hover_text(
                                        "Step-by-step: probe, verify (Admin), safe trial (Admin), export.",
                                    )
                                    .clicked()
                                {
                                    self.wizard_open = true;
                                }
                                if ui.button("Refresh Status").clicked() {
                                    self.send_command(Request::GetStatus, "Refresh Status");
                                }
                            });
                        }
                    });
                    if self.wizard_open {
                        ui.add_space(10.0);
                        self.draw_onboarding_wizard(ui, p, summary.as_ref(), Some(&sb), None);
                    }
                });
                return;
            }
            card_frame(p).show(ui, |ui| {
                ui.set_width(ui.available_width());
                let (title, detail) = disconnected_banner_text(last_err.as_deref(), busy);
                ui.label(egui::RichText::new(title).size(15.0).strong());
                ui.add_space(4.0);
                ui.label(egui::RichText::new(detail).size(12.0).color(p.text_muted));
                ui.add_space(8.0);
                if ui.button("Retry Now").clicked() {
                    self.send_command(Request::GetStatus, "GetStatus");
                }
            });
            return;
        };

        if (!self.charge_limit_synced || !self.charge_limit_dirty)
            && st.telemetry.charge_limit_pct.is_some()
        {
            if let Some(pct) = st.telemetry.charge_limit_pct {
                self.charge_limit_input = pct;
                self.charge_limit_synced = true;
            }
        }
        if let Some((lo, hi)) = charge_range {
            self.charge_limit_input = self.charge_limit_input.clamp(lo, hi);
            self.top_up_target_input = self.top_up_target_input.clamp(lo, hi);
        }

        let prev_max = self.trial_max_remaining;
        self.trial_max_remaining = st
            .trial
            .as_ref()
            .map(|t| prev_max.map_or(t.remaining_secs, |m| m.max(t.remaining_secs)));
        let is_draft_active = st
            .onboarding
            .as_ref()
            .is_some_and(|o| o.phase == OnboardingPhase::DraftActive);
        if is_draft_active {
            let fw = &st
                .onboarding
                .as_ref()
                .map(|o| o.firmware.as_str())
                .unwrap_or("");
            if self.draft_dismiss_checked_fw.as_deref() != Some(*fw) {
                self.draft_dismiss_checked_fw = Some((*fw).to_owned());
                self.draft_wizard_dismissed = is_draft_dismissed_for_fw(fw);
            }
        } else {
            self.draft_wizard_dismissed = false;
            self.draft_dismiss_checked_fw = None;
        }
        let wizard_visible = should_show_dashboard_wizard(
            st.trial.is_some(),
            is_draft_active,
            self.draft_wizard_dismissed,
        );

        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            // Guided onboarding (Trial Mode / newly committed draft board).
            if wizard_visible {
                let summary = st.onboarding.clone();
                egui::CollapsingHeader::new(
                    egui::RichText::new("Guided Onboarding")
                        .strong()
                        .color(COL_UNCAPPED),
                )
                .id_salt("onboarding_wizard_active")
                .default_open(true)
                .show(ui, |ui| {
                    self.draw_onboarding_wizard(ui, p, summary.as_ref(), None, Some(&st));
                });
                ui.add_space(8.0);
            }

            // 0. Daemon warnings (hardware CPU throttle, degraded state, Trial
            //    Mode when wizard hidden, protocol mismatch).
            let banners: Vec<(String, egui::Color32)> = cpu_throttle_banner(&st)
                .map(|b| (format!("[!] {b}"), COL_BOOST))
                .into_iter()
                .chain(
                    st.state_warning
                        .iter()
                        .map(|w| (format!("[!] {w}"), COL_UNCAPPED)),
                )
                .chain(
                    st.trial
                        .iter()
                        .filter(|_| !wizard_visible)
                        .map(|t| {
                            (
                                format!(
                                    "Trial Mode ({}s remaining) — in-memory only; run `msi-ec onboard --commit` to keep",
                                    t.remaining_secs
                                ),
                                COL_UNCAPPED,
                            )
                        }),
                )
                .chain(protocol_mismatch_note(daemon_proto).map(|n| (n, p.text_muted)))
                .collect();
            for (text, col) in banners {
                egui::Frame::new()
                    .fill(p.well)
                    .stroke(egui::Stroke::new(1.0_f32, col))
                    .corner_radius(egui::CornerRadius::same(6))
                    .inner_margin(egui::Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(egui::RichText::new(text).size(12.0).color(col));
                    });
                ui.add_space(8.0);
            }

            // 1. Telemetry row: CPU & Fan on single-fan boards; CPU, GPU &
            //    Fans when the board has a second (GPU) fan.
            let now = Instant::now();
            let synced_hover = self
                .hovered_sparkline_idx
                .filter(|&idx| idx < self.history.len());
            let mut next_hover: Option<usize> = None;
            if has_gpu_ui(caps.as_ref(), Some(&st)) {
                let gpu_read_only = caps
                    .as_ref()
                    .is_some_and(|c| c.has_gpu_fan && !c.gpu_curve_writable);
                ui.columns(3, |cols| {
                    if let Some(i) =
                        draw_cpu_card(&mut cols[0], p, &st, &self.history, synced_hover, now)
                    {
                        next_hover = Some(i);
                    }
                    if let Some(i) = draw_gpu_card(
                        &mut cols[1],
                        p,
                        &st,
                        gpu_read_only,
                        &self.history,
                        synced_hover,
                        now,
                    ) {
                        next_hover = Some(i);
                    }
                    if let Some(i) =
                        draw_fan_card(&mut cols[2], p, &st, true, &self.history, synced_hover, now)
                    {
                        next_hover = Some(i);
                    }
                });
            } else {
                ui.columns(2, |cols| {
                    if let Some(i) =
                        draw_cpu_card(&mut cols[0], p, &st, &self.history, synced_hover, now)
                    {
                        next_hover = Some(i);
                    }
                    if let Some(i) = draw_fan_card(
                        &mut cols[1],
                        p,
                        &st,
                        false,
                        &self.history,
                        synced_hover,
                        now,
                    ) {
                        next_hover = Some(i);
                    }
                });
            }
            if next_hover != self.hovered_sparkline_idx {
                self.hovered_sparkline_idx = next_hover;
                ui.ctx().request_repaint();
            }

            ui.add_space(10.0);

            // 2. Hero Thermal & Fan Profile Card.
            card_frame(p).show(ui, |ui| {
                let active_stop = profile_slider_stop(&st);
                let (badge_text, badge_col) = match active_stop {
                    0 => ("Quiet", COL_QUIET),
                    1 => ("Balanced", COL_BALANCED),
                    2 => ("Uncapped", COL_UNCAPPED),
                    _ => ("Auto", COL_AUTO),
                };

                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("Thermal & Fan Profile")
                            .size(15.0)
                            .strong(),
                    );
                    ui.add_space(8.0);
                    egui::Frame::new()
                        .fill(p.well)
                        .stroke(egui::Stroke::new(1.0_f32, badge_col))
                        .corner_radius(egui::CornerRadius::same(10))
                        .inner_margin(egui::Margin::symmetric(8, 2))
                        .show(ui, |ui| {
                            ui.label(egui::RichText::new(badge_text).size(11.5).color(badge_col));
                        });
                    if let Some(rem) = st.active_override_remaining_secs {
                        let end_at = format_end_clock(local_time_hm(), rem);
                        ui.label(
                            egui::RichText::new(format!(
                                "back to Auto at {end_at} ({}m left)",
                                rem.div_ceil(60)
                            ))
                            .size(11.5)
                            .color(p.text_muted),
                        );
                        if ui
                            .small_button("Resume Auto")
                            .on_hover_text("Cancel this timed override and return to Auto-Mode now.")
                            .clicked()
                        {
                            self.send_command(Request::SetAutoMode, "Resume Auto");
                        }
                    }
                });

                ui.add_space(8.0);
                if let Some(new_stop) = draw_profile_slider(ui, p, active_stop) {
                    self.apply_slider_stop(new_stop);
                }

                let caption = match active_stop {
                    0 => "Quiet — caps fan RPM and scales down CPU power first under heat."
                        .to_owned(),
                    1 => "Balanced — stays quiet at idle and ramps smoothly under sustained load."
                        .to_owned(),
                    2 => "Uncapped — prioritizes full thermal headroom over fan noise.".to_owned(),
                    _ => {
                        let base = "Auto — dynamically blending Quiet <-> Max curves";
                        match active_hint.as_ref() {
                            Some(h) => {
                                let b = h.budget_override.map_or("None", budget_label);
                                format!("{base} • {} ({b})", h.source)
                            }
                            None => base.to_owned(),
                        }
                    }
                };
                ui.label(egui::RichText::new(caption).size(12.0).color(p.text_muted));

                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    if active_stop < 3 {
                        ui.label(egui::RichText::new("Hold for:").size(12.0).color(p.text_muted))
                            .on_hover_text(
                                "Choose how long to hold this manual profile before returning to Auto.",
                            );
                        for choice in [
                            OverrideChoice::Mins30,
                            OverrideChoice::Hour1,
                            OverrideChoice::UntilIdle,
                            OverrideChoice::Indefinite,
                        ] {
                            let resp = ui
                                .selectable_value(&mut self.override_choice, choice, choice.label())
                                .on_hover_text(choice.tooltip());
                            if resp.clicked() {
                                self.apply_slider_stop(active_stop);
                            }
                        }
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let cb_on = st.telemetry.cooler_boost;
                        let btn = egui::Button::new(
                            egui::RichText::new(if cb_on {
                                "Cooler Boost: ON"
                            } else {
                                "Cooler Boost"
                            })
                            .color(if cb_on {
                                egui::Color32::WHITE
                            } else {
                                COL_BOOST
                            }),
                        )
                        .fill(if cb_on {
                            egui::Color32::from_rgb(153, 27, 27)
                        } else {
                            p.well
                        })
                        .stroke(egui::Stroke::new(1.0_f32, COL_BOOST));
                        if ui
                            .add(btn)
                            .on_hover_text(
                                "Runs fan at 100% max speed until turned off or timer expires. Very loud.",
                            )
                            .clicked()
                        {
                            self.send_command(
                                Request::SetCoolerBoost {
                                    enabled: !cb_on,
                                    duration: if !cb_on {
                                        Some(self.override_choice.to_duration())
                                    } else {
                                        None
                                    },
                                },
                                "Cooler Boost",
                            );
                        }
                    });
                });

                ui.add_space(6.0);
                ui.separator();
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        egui::RichText::new("Performance Mode:")
                            .size(12.0)
                            .color(p.text_muted),
                    )
                    .on_hover_text(
                        "CPU power ceiling (MSI 'Shift' EC register 0xD2). Auto-Mode manages this automatically; clicking a mode applies an override.",
                    );
                    for (mode, tip) in [
                        (
                            ShiftMode::MaxBattery,
                            "Lowest CPU power limits for maximum battery life.",
                        ),
                        (ShiftMode::Silent, "Reduced power ceiling to keep fans quiet."),
                        (ShiftMode::Balanced, "Standard CPU power and boost behaviour."),
                        (
                            ShiftMode::HighPerformance,
                            "Maximum CPU boost power limits (runs hotter/louder).",
                        ),
                    ] {
                        let active = st.telemetry.shift_mode == mode;
                        let btn = egui::Button::new(perf_mode_label(mode)).selected(active);
                        if ui.add(btn).on_hover_text(tip).clicked() {
                            self.send_command(
                                Request::SetShiftMode {
                                    mode,
                                    duration: Some(self.override_choice.to_duration()),
                                },
                                perf_mode_label(mode),
                            );
                        }
                    }
                });
            });

            ui.add_space(10.0);

            // 3. Dedicated Battery Card.
            card_frame(p).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Battery").size(15.0).strong());
                    ui.add_space(2.0);
                    let src = if st.telemetry.ac_online {
                        "Plugged in"
                    } else {
                        "On battery"
                    };
                    ui.label(
                        egui::RichText::new(format!(
                            "{}% • {} • {}",
                            st.telemetry.battery_pct,
                            src,
                            format_watts(st.telemetry.charge_rate_mw)
                        ))
                        .size(12.5)
                        .color(p.text_muted),
                    );
                });

                if let Some(health) = format_battery_health(&st.telemetry) {
                    ui.add_space(2.0);
                    ui.label(egui::RichText::new(health).size(11.5).color(p.text_muted))
                        .on_hover_text(
                            "Full-charge capacity relative to factory design capacity (queried from Windows battery driver).",
                        );
                }

                ui.add_space(4.0);
                draw_battery_charge_bar(
                    ui,
                    p,
                    st.telemetry.battery_pct,
                    st.telemetry.charge_limit_pct,
                    st.top_up_active.then_some(st.top_up_target_pct).flatten(),
                );
                ui.add_space(6.0);
                let Some((charge_lo, charge_hi)) = charge_range else {
                    ui.label(
                        egui::RichText::new(
                            "Charge limit control isn't supported on this board.",
                        )
                        .size(12.0)
                        .color(p.text_muted),
                    );
                    return;
                };
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        egui::RichText::new("Charge cap:")
                            .size(12.0)
                            .color(p.text_muted),
                    )
                    .on_hover_text(
                        "Stops charging at this percentage to extend battery lifespan (persists in EC across reboots).",
                    );

                    for preset in [60u8, 80, 100]
                        .into_iter()
                        .filter(|pct| (charge_lo..=charge_hi).contains(pct))
                    {
                        let active = st.telemetry.charge_limit_pct == Some(preset);
                        if ui
                            .add(egui::Button::new(format!("{preset}%")).selected(active))
                            .clicked()
                        {
                            self.charge_limit_input = preset;
                            self.charge_limit_dirty = false;
                            self.send_command(
                                Request::SetChargeLimit { percent: preset },
                                &format!("Charge Cap {preset}%"),
                            );
                        }
                    }

                    let drag = ui
                        .add(
                            egui::DragValue::new(&mut self.charge_limit_input)
                                .range(charge_lo..=charge_hi)
                                .suffix("%"),
                        )
                        .on_hover_text(format!(
                            "Custom charge limit ({charge_lo}–{charge_hi}%). Click Apply to write to EC."
                        ));
                    if drag.changed() {
                        self.charge_limit_dirty = true;
                    }
                    if ui.button("Apply").clicked() {
                        self.charge_limit_dirty = false;
                        self.send_command(
                            Request::SetChargeLimit {
                                percent: self.charge_limit_input,
                            },
                            "Set Charge Cap",
                        );
                    }
                });

                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        egui::RichText::new("One-shot top-up:")
                            .size(12.0)
                            .color(p.text_muted),
                    )
                    .on_hover_text(
                        "Temporarily raises the charge limit to the target once, then automatically restores your previous cap when reached or unplugged.",
                    );
                    if st.top_up_active {
                        let t = st.top_up_target_pct.unwrap_or(100);
                        let r = st.top_up_revert_pct.unwrap_or(60);
                        ui.label(
                            egui::RichText::new(format!(
                                "Active: charging to {t}% (reverts to {r}%)"
                            ))
                            .size(12.0)
                            .color(COL_BALANCED),
                        );
                        if ui.button("Cancel Top-Up").clicked() {
                            self.send_command(Request::CancelTopUp, "Cancel Top-Up");
                        }
                    } else {
                        ui.add(
                            egui::DragValue::new(&mut self.top_up_target_input)
                                .range(charge_lo..=charge_hi)
                                .suffix("%"),
                        )
                        .on_hover_text("Target percentage to charge to once (default 100%).");
                        if ui
                            .button("Charge Once")
                            .on_hover_text("Start one-shot charge to target %, then auto-revert.")
                            .clicked()
                        {
                            self.send_command(
                                Request::StartTopUp {
                                    target_pct: Some(self.top_up_target_input),
                                    revert_pct: None,
                                },
                                "Start Top-Up",
                            );
                        }
                    }
                });
            });

            ui.add_space(10.0);

            // 4. Device Controls Card.
            card_frame(p).show(ui, |ui| {
                ui.label(egui::RichText::new("Device Controls").size(15.0).strong());
                ui.add_space(4.0);
                if kbd_max.is_none() && !fn_swap_ok {
                    ui.label(
                        egui::RichText::new("No device controls are supported on this board.")
                            .size(12.0)
                            .color(p.text_muted),
                    );
                    return;
                }
                ui.horizontal_wrapped(|ui| {
                    if let Some(max) = kbd_max {
                        ui.label(
                            egui::RichText::new("Keyboard Backlight:")
                                .size(12.0)
                                .color(p.text_muted),
                        )
                        .on_hover_text("Set EC keyboard backlight brightness.");
                        for level in 0..=max {
                            let label = match (max, level) {
                                (_, 0) => "Off".to_owned(),
                                (3, 1) => "Low".to_owned(),
                                (3, 2) => "Med".to_owned(),
                                (3, 3) => "High".to_owned(),
                                (_, n) => n.to_string(),
                            };
                            let active = st.telemetry.keyboard_backlight == Some(level);
                            if ui
                                .add(egui::Button::new(&label).selected(active))
                                .clicked()
                            {
                                self.send_command(
                                    Request::SetKeyboardBacklight { level },
                                    &format!("Keyboard {label}"),
                                );
                            }
                        }
                        ui.add_space(16.0);
                    }

                    if !fn_swap_ok {
                        return;
                    }
                    let mut swapped = st.telemetry.fn_swapped.unwrap_or(false);
                    if ui
                        .checkbox(&mut swapped, "Swap Win & Fn keys")
                        .on_hover_text(
                            "Swaps the Windows and Fn keys in EC firmware (register 0xE8 bit 4).",
                        )
                        .changed()
                    {
                        self.send_command(Request::SetFnSwap { swapped }, "Win/Fn Swap");
                    }
                });
            });
        });
    }

    // -----------------------------------------------------------------------
    // Guided Onboarding Wizard
    // -----------------------------------------------------------------------

    /// Launches `msi-ec onboard <args> --pipe <pipe>` elevated (UAC). The
    /// wizard advances on its own once the daemon reports the new phase.
    /// Returns `true` when the elevated launch was accepted.
    fn launch_admin_step(&mut self, args: &[&str], label: &str) -> bool {
        let pipe = self.shared.lock().unwrap().pipe_name.clone();
        let mut full: Vec<&str> = args.to_vec();
        full.push("--pipe");
        full.push(pipe.as_str());
        match crate::launch_elevated_onboard(&full) {
            Ok(()) => {
                self.show_toast(
                    format!("{label}: approve the UAC prompt; the wizard updates automatically"),
                    false,
                );
                true
            }
            Err(e) => {
                self.show_toast(format!("{label} failed: {e}"), true);
                false
            }
        }
    }

    /// Unprivileged read-only probe, then an immediate status refresh so
    /// the wizard advances without waiting for the poller.
    fn run_readonly_probe(&mut self) {
        let pipe = self.shared.lock().unwrap().pipe_name.clone();
        match pipe_client::call_ok(
            &pipe,
            &Request::ProbeHardwareEx {
                include_ec_dump: false,
            },
        ) {
            Ok(Response::ProbeReport {
                board_id,
                firmware,
                fan_count,
                probe_id,
                ..
            }) => {
                let kept = if probe_id.is_none() {
                    " (verified administrator probe kept)"
                } else {
                    ""
                };
                self.show_toast(
                    format!("Probe complete: {board_id} • {firmware} • {fan_count} fan(s){kept}"),
                    false,
                );
            }
            Ok(other) => {
                self.show_toast(format!("Probe failed: unexpected response {other:?}"), true)
            }
            Err(e) => self.show_toast(format!("Probe failed: {e}"), true),
        }
        match pipe_client::call_ok(&pipe, &Request::GetStatus) {
            Ok(Response::Standby(sb)) => {
                let mut g = self.shared.lock().unwrap();
                g.last_standby = Some(sb);
                g.latest_status = None;
                g.last_error = None;
            }
            Ok(Response::Status(st)) => {
                let mut g = self.shared.lock().unwrap();
                g.latest_status = Some(st);
                g.last_standby = None;
                g.last_error = None;
            }
            Ok(_) | Err(_) => {}
        }
    }

    fn export_bundle(&mut self) {
        let pipe = self.shared.lock().unwrap().pipe_name.clone();
        crate::spawn_export_bundle(Arc::clone(&self.shared), pipe);
        self.show_toast(
            "Exporting the redacted onboarding bundle to the Desktop...",
            false,
        );
    }

    fn open_issue(&mut self, board_id: &str, firmware: &str) {
        let url = onboarding_issue_url(board_id, firmware);
        if let Err(e) = crate::open_url_in_browser(&url) {
            self.show_toast(format!("Open GitHub issue failed: {e}"), true);
        }
    }

    fn draw_onboarding_wizard(
        &mut self,
        ui: &mut egui::Ui,
        p: &ThemePalette,
        summary: Option<&OnboardingSummary>,
        standby: Option<&StandbyStatus>,
        status: Option<&StatusSnapshot>,
    ) {
        let step = if status.is_some_and(|st| st.trial.is_some()) {
            WizardStep::SafeTrial
        } else {
            wizard_step_for(summary)
        };
        // Seed the formula selector once per verification result.
        if let Some(s) = summary.filter(|s| s.write_checks_ok.is_some()) {
            if s.probe_id != self.formula_synced_probe {
                self.formula_synced_probe = s.probe_id.clone();
                if let Some(f) = s.detected_rpm_formula {
                    self.selected_formula = f;
                }
            }
        }
        let firmware = summary
            .map(|s| s.firmware.clone())
            .filter(|f| !f.is_empty())
            .or_else(|| standby.map(|sb| sb.firmware.clone()))
            .or_else(|| status.map(|st| st.telemetry.firmware.clone()))
            .unwrap_or_default();
        let board_id = summary
            .map(|s| s.board_id.clone())
            .filter(|b| !b.is_empty())
            .or_else(|| standby.map(|sb| sb.smbios_board_id.clone()))
            .filter(|b| !b.is_empty())
            .unwrap_or_else(|| "unknown".to_owned());
        let model = standby
            .map(|sb| sb.smbios_model.clone())
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| "—".to_owned());
        let in_standby = status.is_none();

        card_frame(p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("Guided Onboarding Wizard")
                        .size(15.0)
                        .strong(),
                );
                ui.label(
                    egui::RichText::new(format!("Step {} of 4 • {}", step.number(), step.title()))
                        .size(12.0)
                        .color(p.text_muted),
                );
                if in_standby {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("Close").clicked() {
                            self.wizard_open = false;
                        }
                    });
                }
            });
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                for s in WizardStep::ALL {
                    let col = if s < step {
                        COL_QUIET
                    } else if s == step {
                        COL_UNCAPPED
                    } else {
                        p.text_muted
                    };
                    let (dot_rect, _) =
                        ui.allocate_exact_size(egui::vec2(10.0, 14.0), egui::Sense::hover());
                    let center = dot_rect.center();
                    if s < step {
                        ui.painter().circle_filled(center, 4.0, col);
                    } else if s == step {
                        ui.painter().circle_filled(center, 4.0, col);
                        ui.painter()
                            .circle_stroke(center, 5.5, egui::Stroke::new(1.0_f32, col));
                    } else {
                        ui.painter()
                            .circle_stroke(center, 3.5, egui::Stroke::new(1.2_f32, col));
                    }
                    let mut text = egui::RichText::new(format!("{}. {}", s.number(), s.title()))
                        .size(12.0)
                        .color(col);
                    if s == step {
                        text = text.strong();
                    }
                    ui.label(text);
                    if s != WizardStep::ExportCalibrate {
                        ui.label(egui::RichText::new(">").size(12.0).color(p.text_muted));
                    }
                }
            });
            ui.separator();

            match step {
                WizardStep::IdentifyProbe => {
                    self.wizard_step_identify(ui, p, summary, &model, &board_id, &firmware)
                }
                WizardStep::Verify => self.wizard_step_verify(ui, p, summary),
                WizardStep::SafeTrial => self.wizard_step_trial(ui, p, summary, status),
                WizardStep::ExportCalibrate => {
                    self.wizard_step_export(ui, p, summary, &board_id, &firmware)
                }
            }

            // The Standby card already shows its own revert reason.
            if let Some(rev) = summary.and_then(|s| s.last_revert_reason.as_deref()) {
                if in_standby && standby.is_some_and(|sb| sb.last_trial_revert_reason.is_none()) {
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new(format!("Last revert: {rev}"))
                            .size(11.5)
                            .color(COL_UNCAPPED),
                    );
                }
            }

            if step != WizardStep::ExportCalibrate {
                ui.separator();
                self.wizard_export_row(ui, p, &board_id, &firmware);
            }
        });
    }

    fn wizard_step_identify(
        &mut self,
        ui: &mut egui::Ui,
        p: &ThemePalette,
        summary: Option<&OnboardingSummary>,
        model: &str,
        board_id: &str,
        firmware: &str,
    ) {
        ui.label(
            egui::RichText::new("1. Identify & Probe")
                .size(13.5)
                .strong(),
        );
        ui.add_space(2.0);
        egui::Grid::new("wizard_identify_grid")
            .num_columns(2)
            .spacing([12.0, 2.0])
            .show(ui, |ui| {
                for (k, v) in [
                    ("Model", model),
                    ("Board ID", board_id),
                    ("Firmware", firmware),
                ] {
                    ui.label(egui::RichText::new(k).size(12.0).color(p.text_muted));
                    ui.label(egui::RichText::new(v).size(12.0).color(p.text_primary));
                    ui.end_row();
                }
            });
        ui.add_space(4.0);
        ui.label(
            egui::RichText::new("Read-only EC check — no registers written.")
                .size(12.0)
                .color(p.text_muted),
        );
        if let Some(id) = summary.and_then(|s| s.probe_id.as_deref()) {
            ui.label(
                egui::RichText::new(format!(
                    "Cached probe: {id} • {} fan(s)",
                    summary.map_or(0, |s| s.fan_count)
                ))
                .size(11.5)
                .color(COL_QUIET),
            );
        }
        ui.add_space(6.0);
        if ui
            .add(
                egui::Button::new(
                    egui::RichText::new("Run Read-Only Probe")
                        .strong()
                        .color(egui::Color32::WHITE),
                )
                .fill(COL_BALANCED),
            )
            .clicked()
        {
            self.run_readonly_probe();
        }
    }

    fn wizard_step_verify(
        &mut self,
        ui: &mut egui::Ui,
        p: &ThemePalette,
        summary: Option<&OnboardingSummary>,
    ) {
        ui.label(
            egui::RichText::new("2. Verify (Admin / UAC)")
                .size(13.5)
                .strong(),
        );
        ui.add_space(2.0);
        ui.label(
            egui::RichText::new(
                "Run write & fan pulse check (UAC) to confirm registers and RPM formula.",
            )
            .size(12.0)
            .color(p.text_muted),
        );
        if let Some(s) = summary.filter(|s| s.write_checks_ok.is_some()) {
            ui.add_space(4.0);
            self.draw_verify_results(ui, p, s);
        }
        ui.add_space(6.0);
        if ui
            .add(
                egui::Button::new(
                    egui::RichText::new("Verify Hardware (Admin)")
                        .strong()
                        .color(egui::Color32::BLACK),
                )
                .fill(COL_UNCAPPED),
            )
            .on_hover_text("Launches `msi-ec onboard --verify-only` elevated (UAC prompt).")
            .clicked()
        {
            self.launch_admin_step(&["onboard", "--verify-only"], "Verify Hardware");
        }
    }

    /// Write-check result plus both RPM decodings with the formula selector.
    fn draw_verify_results(&mut self, ui: &mut egui::Ui, p: &ThemePalette, s: &OnboardingSummary) {
        let (text, col) = match s.write_checks_ok {
            Some(true) => ("Write checks: PASS", COL_QUIET),
            Some(false) => (
                "Write checks: FAIL — registers did not accept or restore test values; \
                 Trial Mode will be refused. Export the bundle and open an issue.",
                COL_BOOST,
            ),
            None => ("Write checks: not run yet", p.text_muted),
        };
        ui.label(egui::RichText::new(text).size(12.0).strong().color(col));

        let tag = |f: RpmFormulaWire| {
            if s.detected_rpm_formula == Some(f) {
                "  (detected)"
            } else {
                ""
            }
        };
        let fmt = |v: Option<u32>| v.map_or_else(|| "n/a".to_owned(), |r| format!("{r} RPM"));
        let (pd_text, lf_text) = match (s.cpu_raw_before, s.cpu_raw_during) {
            (Some(before), Some(during)) => {
                let (pd_b, lf_b) = rpm_formula_preview(before);
                let (pd_d, lf_d) = rpm_formula_preview(during);
                ui.label(
                    egui::RichText::new(format!(
                        "Raw CPU fan tach: {before} -> {during} during the Cooler Boost pulse"
                    ))
                    .size(11.5)
                    .color(p.text_muted),
                );
                (
                    format!(
                        "PeriodDivisor (478000 / raw): {} -> {}{}",
                        fmt(pd_b),
                        fmt(pd_d),
                        tag(RpmFormulaWire::PeriodDivisor)
                    ),
                    format!(
                        "LinearFactor (raw): {lf_b} RPM -> {lf_d} RPM{}",
                        tag(RpmFormulaWire::LinearFactor)
                    ),
                )
            }
            _ => (
                format!(
                    "PeriodDivisor (478000 / raw){}",
                    tag(RpmFormulaWire::PeriodDivisor)
                ),
                format!("LinearFactor (raw){}", tag(RpmFormulaWire::LinearFactor)),
            ),
        };
        ui.label(
            egui::RichText::new("Fan RPM formula for the trial:")
                .size(12.0)
                .color(p.text_primary),
        );
        ui.radio_value(
            &mut self.selected_formula,
            RpmFormulaWire::PeriodDivisor,
            egui::RichText::new(pd_text).size(12.0),
        );
        ui.radio_value(
            &mut self.selected_formula,
            RpmFormulaWire::LinearFactor,
            egui::RichText::new(lf_text).size(12.0),
        );
        if s.ambiguous_rpm || s.detected_rpm_formula.is_none() {
            ui.label(
                egui::RichText::new(
                    "The pulse could not tell the formulas apart: pick the decoding whose RPM \
                     rises plausibly during the pulse (typically 2000–6000 RPM).",
                )
                .size(11.5)
                .color(COL_UNCAPPED),
            );
        }
    }

    fn wizard_step_trial(
        &mut self,
        ui: &mut egui::Ui,
        p: &ThemePalette,
        summary: Option<&OnboardingSummary>,
        status: Option<&StatusSnapshot>,
    ) {
        let live = status.and_then(|st| st.trial.as_ref().map(|t| (st, t)));
        let Some((st, t)) = live else {
            ui.label(
                egui::RichText::new(format!(
                    "Runs a conservative {WIZARD_TRIAL_SECS}s in-memory Trial Mode; auto-reverts to EC Auto if not kept."
                ))
                .size(12.0)
                .color(p.text_muted),
            );
            if let Some(s) = summary {
                ui.add_space(4.0);
                self.draw_verify_results(ui, p, s);
            }
            ui.add_space(6.0);
            let can_start = summary.is_some_and(|s| s.write_checks_ok == Some(true));
            let formula = formula_cli_arg(self.selected_formula);
            let duration = WIZARD_TRIAL_SECS.to_string();
            if ui
                .add_enabled(
                    can_start,
                    egui::Button::new(
                        egui::RichText::new("Start Safe Trial (Admin)")
                            .strong()
                            .color(egui::Color32::BLACK),
                    )
                    .fill(COL_UNCAPPED),
                )
                .on_hover_text(format!(
                    "Launches `msi-ec onboard --start-trial --formula {formula} --duration {duration}` elevated."
                ))
                .on_disabled_hover_text("Requires a verified probe whose write checks passed.")
                .clicked()
            {
                self.launch_admin_step(
                    &[
                        "onboard",
                        "--start-trial",
                        "--formula",
                        formula,
                        "--duration",
                        duration.as_str(),
                    ],
                    "Start Safe Trial",
                );
            }
            return;
        };

        // Live trial.
        let window = self.trial_max_remaining.unwrap_or(t.remaining_secs).max(1);
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(egui::RichText::new("CPU").size(11.5).color(p.text_muted));
                ui.label(
                    egui::RichText::new(format!("{}°C", st.telemetry.cpu_temp_c))
                        .size(20.0)
                        .strong()
                        .color(temp_color(st.telemetry.cpu_temp_c)),
                );
            });
            ui.add_space(18.0);
            ui.vertical(|ui| {
                ui.label(egui::RichText::new("Fan").size(11.5).color(p.text_muted));
                ui.label(
                    egui::RichText::new(format!("{} RPM", st.telemetry.fan_rpm))
                        .size(20.0)
                        .strong(),
                );
            });
            ui.add_space(18.0);
            ui.vertical(|ui| {
                ui.label(
                    egui::RichText::new("Auto-revert in")
                        .size(11.5)
                        .color(p.text_muted),
                );
                ui.label(
                    egui::RichText::new(format_countdown(t.remaining_secs))
                        .size(20.0)
                        .strong()
                        .color(COL_UNCAPPED),
                );
            });
        });
        draw_thin_bar(
            ui,
            p,
            (t.remaining_secs as f32 / window as f32).clamp(0.0, 1.0),
            COL_UNCAPPED,
        );
        ui.add_space(2.0);
        ui.label(
            egui::RichText::new(format!(
                "Board {} • formula {} • GPU fan {}",
                t.board_id,
                rpm_formula_label(t.rpm_formula),
                if t.gpu_fan { "on" } else { "off" }
            ))
            .size(11.5)
            .color(p.text_muted),
        );
        ui.add_space(6.0);

        let can_commit = trial_commit_allowed(
            summary.and_then(|s| s.write_checks_ok),
            t.remaining_secs,
            window,
        );
        ui.horizontal(|ui| {
            if ui
                .add(
                    egui::Button::new(
                        egui::RichText::new("Revert Now (Admin)")
                            .strong()
                            .color(egui::Color32::WHITE),
                    )
                    .fill(COL_BOOST),
                )
                .on_hover_text(
                    "Hand the fans back to EC Auto immediately (`msi-ec onboard --revert`).",
                )
                .clicked()
            {
                self.launch_admin_step(&["onboard", "--revert"], "Revert Trial");
            }
            ui.add_space(8.0);
            if ui
                .add_enabled(
                    can_commit,
                    egui::Button::new(
                        egui::RichText::new("Keep Draft Board (Commit)")
                            .strong()
                            .color(egui::Color32::BLACK),
                    )
                    .fill(COL_QUIET),
                )
                .on_hover_text("Save this board to boards\\drafts (`msi-ec onboard --commit`).")
                .on_disabled_hover_text(format!(
                    "Available once the write checks passed and the trial ran for at least \
                     {TRIAL_COMMIT_MIN_ELAPSED_SECS}s with plausible temperatures and fan RPM."
                ))
                .clicked()
            {
                self.launch_admin_step(&["onboard", "--commit"], "Keep Draft Board");
            }
        });
        if !can_commit {
            let elapsed = window.saturating_sub(t.remaining_secs);
            let wait_secs = TRIAL_COMMIT_MIN_ELAPSED_SECS.saturating_sub(elapsed).max(1);
            ui.label(
                egui::RichText::new(format!(
                    "Watch the temperature and fan RPM. Keep unlocks in {wait_secs}s..."
                ))
                .size(11.5)
                .color(p.text_muted),
            );
        }
    }

    fn wizard_step_export(
        &mut self,
        ui: &mut egui::Ui,
        p: &ThemePalette,
        summary: Option<&OnboardingSummary>,
        board_id: &str,
        firmware: &str,
    ) {
        ui.label(
            egui::RichText::new("4. Export & Calibrate")
                .size(13.5)
                .strong(),
        );
        ui.add_space(2.0);
        if let Some(s) = summary.filter(|s| s.phase == OnboardingPhase::DraftActive) {
            ui.label(
                egui::RichText::new("Draft saved. You're set up.")
                    .size(12.5)
                    .strong()
                    .color(COL_QUIET),
            );
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if ui
                    .add(
                        egui::Button::new(
                            egui::RichText::new("Done")
                                .strong()
                                .color(egui::Color32::BLACK),
                        )
                        .fill(COL_QUIET),
                    )
                    .clicked()
                {
                    self.draft_wizard_dismissed = true;
                    self.draft_dismiss_checked_fw = Some(s.firmware.clone());
                    persist_draft_dismissed_for_fw(&s.firmware);
                }
                if ui.button("Export Bundle").clicked() {
                    self.export_bundle();
                }
                if ui.button("Open GitHub Issue").clicked() {
                    self.open_issue(board_id, firmware);
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add(
                            egui::Button::new(
                                egui::RichText::new("Revert Draft (Admin)")
                                    .color(egui::Color32::WHITE),
                            )
                            .fill(COL_BOOST),
                        )
                        .on_hover_text(
                            "Delete the draft and return to Standby Mode (`msi-ec onboard --revert`).",
                        )
                        .clicked()
                    {
                        self.launch_admin_step(&["onboard", "--revert"], "Revert Draft");
                    }
                });
            });
            ui.add_space(4.0);
            if let Some(cands) = s.optional_candidates.as_ref().filter(|c| {
                c.charge_limit_reg.is_some()
                    || c.charge_limit_enabled
                    || c.keyboard_backlight_candidate
                    || c.keyboard_backlight_enabled
                    || c.fn_swap_candidate
                    || c.fn_swap_enabled
            }) {
                egui::CollapsingHeader::new(
                    egui::RichText::new("Enable battery & keyboard controls (optional)")
                        .size(12.0)
                        .color(p.text_primary),
                )
                .id_salt("wizard_optional_extras")
                .default_open(false)
                .show(ui, |ui| {
                    self.draw_optional_extras_section(ui, p, cands);
                });
                ui.add_space(4.0);
            }
            egui::CollapsingHeader::new(
                egui::RichText::new("Details").size(11.5).color(p.text_muted),
            )
            .id_salt("wizard_export_details")
            .default_open(false)
            .show(ui, |ui| {
                if let Some(path) = &s.draft_path {
                    ui.label(egui::RichText::new(path).size(11.5).color(p.text_muted));
                }
                ui.label(
                    egui::RichText::new(
                        "Draft Probation watchdog stays armed (auto-reverts on stalled fan, critical temp, or write mismatch).",
                    )
                    .size(11.5)
                    .color(p.text_muted),
                );
                ui.label(
                    egui::RichText::new(
                        "Tune curves in Curves or run `msi-ec tune --sweep --apply` to measure PWM -> RPM.",
                    )
                    .size(11.5)
                    .color(p.text_muted),
                );
            });
            return;
        }
        self.wizard_export_row(ui, p, board_id, firmware);
    }

    fn wizard_export_row(
        &mut self,
        ui: &mut egui::Ui,
        p: &ThemePalette,
        board_id: &str,
        firmware: &str,
    ) {
        ui.label(
            egui::RichText::new(
                "Share this board: export the redacted Markdown bundle (written to your Desktop), \
                 then attach it to a GitHub issue.",
            )
            .size(11.5)
            .color(p.text_muted),
        );
        ui.horizontal(|ui| {
            if ui
                .button("Export Redacted Bundle to Desktop")
                .on_hover_text("Runs `msi-ec onboard --export-only` (read-only, no elevation).")
                .clicked()
            {
                self.export_bundle();
            }
            if ui.button("Open GitHub Issue").clicked() {
                self.open_issue(board_id, firmware);
            }
        });
    }

    fn draw_unsaved_bar(
        &mut self,
        ui: &mut egui::Ui,
        p: &ThemePalette,
        board: &BoardProfile,
        in_standby: bool,
    ) {
        if self.daemon_cfg == self.saved_daemon_cfg {
            return;
        }
        egui::Frame::new()
            .fill(p.well)
            .stroke(egui::Stroke::new(1.0_f32, COL_UNCAPPED))
            .corner_radius(egui::CornerRadius::same(6))
            .inner_margin(egui::Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        egui::RichText::new("Unsaved changes")
                            .size(12.0)
                            .color(COL_UNCAPPED),
                    );
                    if ui.button("Discard").clicked() {
                        self.daemon_cfg = self.saved_daemon_cfg.clone();
                        self.show_toast("Discarded unsaved edits.", false);
                    }
                    let save_btn = egui::Button::new(
                        egui::RichText::new("Save & Reload").color(egui::Color32::WHITE),
                    )
                    .fill(egui::Color32::from_rgb(30, 96, 160));
                    if ui
                        .add_enabled(!in_standby, save_btn)
                        .on_disabled_hover_text("Disabled in Standby Mode (read-only).")
                        .clicked()
                    {
                        let (msg, ok) = self.save_and_reload_config(board);
                        self.show_toast(msg, !ok);
                    }
                });
            });
        ui.add_space(8.0);
    }

    fn draw_curve_editor(&mut self, ui: &mut egui::Ui, p: &ThemePalette) {
        let (status_snap, standby_snap, caps) = {
            let g = self.shared.lock().unwrap();
            (
                g.latest_status.clone(),
                g.last_standby.clone(),
                g.capabilities.clone(),
            )
        };
        let in_standby = status_snap.is_none() && standby_snap.is_some();
        let board = effective_board_profile(caps.as_ref());
        let gpu_editor = has_gpu_curve_editor(caps.as_ref());
        if !gpu_editor {
            self.curve_fan = FanTarget::Cpu;
        }

        if let Some(deadline) = self.preview_test_until {
            if Instant::now() >= deadline {
                self.preview_test_until = None;
            }
        }

        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            self.draw_unsaved_bar(ui, p, &board, in_standby);

            card_frame(p).show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    if gpu_editor {
                        ui.label("Fan:");
                        ui.selectable_value(&mut self.curve_fan, FanTarget::Cpu, "CPU")
                            .on_hover_text("Edit the CPU fan's Quiet/Max curves.");
                        ui.selectable_value(&mut self.curve_fan, FanTarget::Gpu, "GPU")
                            .on_hover_text(
                                "Edit the GPU fan's Quiet/Max curves (gpu_quiet_anchor / gpu_max_anchor). \
                                 Until edited, the GPU fan follows the CPU curves.",
                            );
                        ui.add_space(16.0);
                    }
                    ui.label("Anchor:");
                    let quiet_sel = self.curve_target == CurveTarget::QuietAnchor;
                    let quiet_btn = egui::Button::new(
                        egui::RichText::new("Quiet").color(if quiet_sel {
                            p.text_primary
                        } else {
                            COL_QUIET
                        }),
                    )
                    .fill(if quiet_sel {
                        egui::Color32::from_rgba_unmultiplied(32, 178, 140, 55)
                    } else {
                        p.well
                    })
                    .stroke(egui::Stroke::new(1.2_f32, COL_QUIET));
                    if ui
                        .add(quiet_btn)
                        .on_hover_text("Edit the quietest boundary curve (used at 0% Auto blend).")
                        .clicked()
                    {
                        self.curve_target = CurveTarget::QuietAnchor;
                    }

                    let max_sel = self.curve_target == CurveTarget::MaxAnchor;
                    let max_btn = egui::Button::new(
                        egui::RichText::new("Max").color(if max_sel {
                            p.text_primary
                        } else {
                            COL_UNCAPPED
                        }),
                    )
                    .fill(if max_sel {
                        egui::Color32::from_rgba_unmultiplied(245, 158, 11, 55)
                    } else {
                        p.well
                    })
                    .stroke(egui::Stroke::new(1.2_f32, COL_UNCAPPED));
                    if ui
                        .add(max_btn)
                        .on_hover_text(
                            "Edit the maximum cooling boundary curve (used at 100% Auto blend).",
                        )
                        .clicked()
                    {
                        self.curve_target = CurveTarget::MaxAnchor;
                    }

                    ui.add_space(16.0);
                    ui.label("Preview (Quiet ↔ Max):")
                        .on_hover_text(
                            "Preview how Auto-Mode blends between Quiet (0%) and Max (100%).",
                        );
                    ui.add(
                        egui::Slider::new(&mut self.preview_blend_t, 0.0..=1.0)
                            .step_by(0.05)
                            .custom_formatter(|v, _| format!("{:.0}%", v * 100.0)),
                    );
                });

                let editing_gpu = self.curve_fan == FanTarget::Gpu;
                let quiet = anchor_for(&self.daemon_cfg, self.curve_fan, CurveTarget::QuietAnchor);
                let max = anchor_for(&self.daemon_cfg, self.curve_fan, CurveTarget::MaxAnchor);
                let blended = blend_curves(
                    &quiet,
                    &max,
                    self.preview_blend_t,
                    self.daemon_cfg.min_low_hysteresis_c,
                );
                let (marker_temp, marker_label) = if editing_gpu {
                    (
                        status_snap.as_ref().and_then(|s| s.telemetry.gpu_temp_c),
                        "GPU",
                    )
                } else {
                    (status_snap.as_ref().map(|s| s.telemetry.cpu_temp_c), "CPU")
                };
                let plot_max_speed = if editing_gpu {
                    gpu_speed_bounds(caps.as_ref(), &board).1
                } else {
                    board.max_speed
                };

                ui.add_space(6.0);
                draw_curve_plot(
                    ui,
                    p,
                    &quiet,
                    &max,
                    &blended,
                    plot_max_speed,
                    marker_temp,
                    marker_label,
                );

                ui.add_space(4.0);
                let readout = match &status_snap {
                    Some(st) if editing_gpu => {
                        let t = &st.telemetry;
                        let temp = match t.gpu_temp_c {
                            Some(c) => format!("GPU {c}°C"),
                            None => "GPU asleep".to_owned(),
                        };
                        format!(
                            "Now: {temp}  •  {} RPM ({}%)  •  Live Auto blend {:.0}%",
                            t.gpu_fan_rpm.unwrap_or(0),
                            t.gpu_fan_pct.unwrap_or(0),
                            st.blend_t * 100.0
                        )
                    }
                    Some(st) => format!(
                        "Now: {}°C  •  {} RPM ({}%)  •  Live Auto blend {:.0}%",
                        st.telemetry.cpu_temp_c,
                        st.telemetry.fan_rpm,
                        st.telemetry.fan_pct,
                        st.blend_t * 100.0
                    ),
                    None if in_standby => "Standby Mode — read-only curve preview".to_owned(),
                    None => "Daemon disconnected — showing offline curve preview".to_owned(),
                };
                ui.label(egui::RichText::new(readout).size(12.0).color(p.text_muted));
            });

            ui.add_space(10.0);

            let (tint_fill, tint_stroke) = match self.curve_target {
                CurveTarget::QuietAnchor => (
                    egui::Color32::from_rgba_unmultiplied(32, 178, 140, 22),
                    COL_QUIET,
                ),
                CurveTarget::MaxAnchor => (
                    egui::Color32::from_rgba_unmultiplied(245, 158, 11, 22),
                    COL_UNCAPPED,
                ),
            };

            card_frame(p).show(ui, |ui| {
                egui::Frame::new()
                    .fill(tint_fill)
                    .stroke(egui::Stroke::new(1.0_f32, tint_stroke))
                    .corner_radius(egui::CornerRadius::same(6))
                    .inner_margin(egui::Margin::same(10))
                    .show(ui, |ui| {
                        // Edit a copy and write back only on change, so viewing
                        // the GPU tab never materializes `gpu_*_anchor`.
                        let original = anchor_for(&self.daemon_cfg, self.curve_fan, self.curve_target);
                        let mut edited = original;
                        let curve = &mut edited;
                        let (spd_lo, spd_hi) = if self.curve_fan == FanTarget::Gpu {
                            gpu_speed_bounds(caps.as_ref(), &board)
                        } else {
                            (board.min_speed, board.max_speed)
                        };

                        egui::Grid::new("curve_table")
                            .num_columns(8)
                            .spacing([8.0, 4.0])
                            .show(ui, |ui| {
                                ui.label("Step");
                                for i in 0..7 {
                                    ui.label(format!("B{i}"));
                                }
                                ui.end_row();

                                ui.label("Speed (%)").on_hover_text(
                                    "Target fan speed in EC units for each temperature band.",
                                );
                                for s in &mut curve.speeds {
                                    ui.add(egui::DragValue::new(s).range(spd_lo..=spd_hi));
                                }
                                ui.end_row();

                                ui.label("Up (°C)").on_hover_text(
                                    "Temperature where the fan steps up to the next band.",
                                );
                                for t in &mut curve.up_thresholds {
                                    ui.add(egui::DragValue::new(t).range(25..=100));
                                }
                                ui.label("-");
                                ui.end_row();

                                ui.label("Hyst (°C)").on_hover_text(
                                    "Degrees below Up (°C) before stepping back down.",
                                );
                                for (idx, d) in curve.down_deltas.iter_mut().enumerate() {
                                    let off_at = curve.up_thresholds[idx].saturating_sub(*d);
                                    ui.add(egui::DragValue::new(d).range(1..=25))
                                        .on_hover_text(format!("Turns off at {off_at}°C"));
                                }
                                ui.label("-");
                                ui.end_row();
                            });

                        if edited != original {
                            set_anchor(
                                &mut self.daemon_cfg,
                                self.curve_fan,
                                self.curve_target,
                                edited,
                            );
                        }

                        ui.add_space(4.0);
                        match edited.validate(spd_lo, spd_hi) {
                            Ok(()) => {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "Curve valid ({spd_lo}..={spd_hi}%)"
                                    ))
                                    .size(11.5)
                                    .color(COL_QUIET),
                                );
                            }
                            Err(e) => {
                                ui.label(
                                    egui::RichText::new(format!("[!] {e}"))
                                        .size(11.5)
                                        .color(COL_BOOST),
                                );
                            }
                        }
                    });

                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    if let Some(deadline) = self.preview_test_until {
                        let secs_left = deadline
                            .saturating_duration_since(Instant::now())
                            .as_secs()
                            .max(1);
                        ui.label(
                            egui::RichText::new(format!("Testing curve… {secs_left}s"))
                                .color(COL_BALANCED),
                        );
                        if ui.button("Stop Test").clicked() {
                            self.preview_test_until = None;
                            self.send_command(Request::SetAutoMode, "Stop Curve Test");
                        }
                    } else if ui
                        .add_enabled(!in_standby, egui::Button::new("Test 15s"))
                        .on_hover_text(
                            "Temporarily apply the selected curve to the live EC for 15 seconds to hear it before saving.",
                        )
                        .on_disabled_hover_text("Disabled in Standby Mode (read-only).")
                        .clicked()
                    {
                        let fan = self.curve_fan;
                        let curve = anchor_for(&self.daemon_cfg, fan, self.curve_target);
                        let valid = match fan {
                            FanTarget::Cpu => curve.validate_for_board(&board),
                            FanTarget::Gpu => {
                                let (lo, hi) = gpu_speed_bounds(caps.as_ref(), &board);
                                curve.validate(lo, hi)
                            }
                        };
                        if let Err(e) = valid {
                            self.show_toast(format!("Cannot test invalid curve: {e}"), true);
                        } else {
                            let spec = FanCurveSpec {
                                up_thresholds: curve.up_thresholds,
                                down_deltas: curve.down_deltas,
                                speeds: curve.speeds,
                            };
                            if self.send_command(
                                Request::PreviewCurve {
                                    curve: spec,
                                    ttl_secs: 15,
                                    fan,
                                },
                                "Preview Curve (15s)",
                            ) {
                                self.preview_test_until =
                                    Some(Instant::now() + Duration::from_secs(15));
                            }
                        }
                    }

                    if ui
                        .button("Restore Defaults")
                        .on_hover_text(if self.curve_fan == FanTarget::Gpu {
                            "Clear the GPU curves so the GPU fan follows the CPU curves again (unsaved until Save & Reload)."
                        } else {
                            "Reset the CPU Quiet/Max curves to the built-in defaults (unsaved until Save & Reload)."
                        })
                        .clicked()
                    {
                        restore_default_anchors(&mut self.daemon_cfg, self.curve_fan);
                        self.show_toast(
                            match self.curve_fan {
                                FanTarget::Cpu => "CPU curves reset to defaults (not saved yet).",
                                FanTarget::Gpu => "GPU curves cleared; GPU fan follows CPU curves (not saved yet).",
                            },
                            false,
                        );
                    }

                    if ui
                        .button("Validate")
                        .on_hover_text(
                            "Check thresholds, hysteresis, and speeds against board limits.",
                        )
                        .clicked()
                    {
                        match self.daemon_cfg.validate(&board) {
                            Ok(()) => {
                                self.show_toast(
                                    format!("Config & curves are valid for {}.", board.board_id),
                                    false,
                                );
                            }
                            Err(e) => self.show_toast(format!("Validation error: {e}"), true),
                        }
                    }
                    if ui
                        .button("Reload")
                        .on_hover_text("Discard unsaved edits and reload from config.toml.")
                        .clicked()
                    {
                        self.daemon_cfg = load_daemon_config_or_default();
                        self.saved_daemon_cfg = self.daemon_cfg.clone();
                        self.show_toast("Reloaded config from disk (or defaults).", false);
                    }
                    if ui
                        .add_enabled(!in_standby, egui::Button::new("Calibrate Fans (Admin)"))
                        .on_hover_text(
                            "Run elevated PWM -> RPM sweep calibration (`msi-ec tune --sweep --apply`).",
                        )
                        .on_disabled_hover_text("Disabled in Standby Mode (read-only).")
                        .clicked()
                    {
                        self.launch_admin_step(&["tune", "--sweep", "--apply"], "Calibrate Fans");
                    }
                    let save_btn = egui::Button::new(
                        egui::RichText::new("Save & Reload").color(egui::Color32::WHITE),
                    )
                    .fill(egui::Color32::from_rgb(30, 96, 160));
                    if ui
                        .add_enabled(!in_standby, save_btn)
                        .on_hover_text(
                            "Validate and persist config.toml via the daemon (no UAC required).",
                        )
                        .on_disabled_hover_text("Disabled in Standby Mode (read-only).")
                        .clicked()
                    {
                        let (msg, ok) = self.save_and_reload_config(&board);
                        self.show_toast(msg, !ok);
                    }
                });
            });
        });
    }

    fn save_and_reload_config(&mut self, board: &BoardProfile) -> (String, bool) {
        if let Err(e) = self.daemon_cfg.validate(board) {
            return (format!("Validation failed: {e}"), false);
        }
        let body = match toml::to_string_pretty(&self.daemon_cfg) {
            Ok(b) => b,
            Err(e) => return (format!("TOML serialization failed: {e}"), false),
        };

        let pipe = self.shared.lock().unwrap().pipe_name.clone();
        match pipe_client::call_ok(&pipe, &Request::SaveConfig { toml: body.clone() }) {
            Ok(Response::ConfigReloaded { note }) => {
                self.saved_daemon_cfg = self.daemon_cfg.clone();
                let msg = match note {
                    Some(n) => format!("Saved config.toml ({n})."),
                    None => "Saved config.toml and applied live.".to_owned(),
                };
                (msg, true)
            }
            Ok(other) => (format!("Unexpected daemon response: {other:?}"), false),
            Err(e) => {
                let draft = std::env::var_os("LOCALAPPDATA")
                    .map(PathBuf::from)
                    .map(|p| p.join("msi-oxide-ec").join("config.draft.toml"));
                if let Some(draft_path) = draft {
                    if let Some(parent) = draft_path.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    if std::fs::write(&draft_path, &body).is_ok() {
                        return (
                            format!(
                                "Daemon save failed ({e}). Wrote draft to {}.",
                                draft_path.display()
                            ),
                            false,
                        );
                    }
                }
                (format!("Daemon save failed: {e}"), false)
            }
        }
    }

    fn start_in_app_diagnostics(&mut self, ctx: &egui::Context) {
        if self.diag_running {
            return;
        }
        let pipe = self.shared.lock().unwrap().pipe_name.clone();
        let (tx, rx) = mpsc::channel();
        let ctx_clone = ctx.clone();
        self.diag_running = true;
        self.diag_rx = Some(rx);

        std::thread::spawn(move || {
            let mut out = Vec::new();

            match pipe_client::call_ok(&pipe, &Request::Ping) {
                Ok(Response::Pong { version, .. }) => {
                    out.push((true, format!("[PASS] pipe_ping: protocol v{version}")));
                }
                Ok(other) => out.push((false, format!("[FAIL] pipe_ping: {other:?}"))),
                Err(e) => {
                    out.push((false, format!("[FAIL] pipe_ping: {e}")));
                    let _ = tx.send(out);
                    ctx_clone.request_repaint();
                    return;
                }
            }

            match pipe_client::call_ok(&pipe, &Request::VerifyState) {
                Ok(Response::Verified(r)) => {
                    let n = r.operations.len();
                    out.push((
                        r.verified,
                        format!(
                            "[{}] ec_verify: {n}/{n} registers verified",
                            if r.verified { "PASS" } else { "FAIL" }
                        ),
                    ));
                }
                Ok(Response::Error(e)) if e.code == error_codes::STANDBY_MODE => {
                    out.push((true, "[WARN] ec_verify: skipped in Standby Mode".to_owned()));
                }
                Ok(other) => out.push((false, format!("[FAIL] ec_verify: {other:?}"))),
                Err(e) => out.push((false, format!("[FAIL] ec_verify: {e}"))),
            }

            match pipe_client::call_ok(&pipe, &Request::ProbeHardware) {
                Ok(Response::ProbeReport {
                    board_id,
                    firmware,
                    fan_count,
                    ..
                }) => out.push((
                    true,
                    format!("[PASS] hardware_probe: {board_id} fw={firmware} fans={fan_count}"),
                )),
                Ok(other) => out.push((false, format!("[WARN] hardware_probe: {other:?}"))),
                Err(e) => out.push((false, format!("[WARN] hardware_probe: {e}"))),
            }

            match pipe_client::call_ok(&pipe, &Request::GetStatus) {
                Ok(Response::Status(st)) => {
                    let ok = st.telemetry.cpu_temp_c < 90;
                    out.push((
                        ok,
                        format!(
                            "[{}] thermal_health: {}°C • {} RPM • {}",
                            if ok { "PASS" } else { "WARN" },
                            st.telemetry.cpu_temp_c,
                            st.telemetry.fan_rpm,
                            presence_label(st.presence)
                        ),
                    ));
                }
                Ok(Response::Standby(sb)) => {
                    out.push((
                        true,
                        format!(
                            "[WARN] standby_mode: Unsupported board ({}) — run `msi-ec onboard`",
                            sb.firmware
                        ),
                    ));
                }
                Ok(other) => out.push((false, format!("[FAIL] thermal_health: {other:?}"))),
                Err(e) => out.push((false, format!("[FAIL] thermal_health: {e}"))),
            }

            let _ = tx.send(out);
            ctx_clone.request_repaint();
        });
    }

    fn draw_settings(&mut self, ui: &mut egui::Ui, p: &ThemePalette) {
        let (session, hint, latest_status, standby, caps) = {
            let g = self.shared.lock().unwrap();
            (
                g.last_session.clone(),
                g.last_hint.clone(),
                g.latest_status.clone(),
                g.last_standby.clone(),
                g.capabilities.clone(),
            )
        };
        let in_standby = latest_status.is_none() && standby.is_some();
        let board = effective_board_profile(caps.as_ref());

        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            self.draw_unsaved_bar(ui, p, &board, in_standby);

            // 1. Appearance & Windows Startup Card.
            card_frame(p).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    egui::RichText::new("Appearance & Windows Startup")
                        .size(14.0)
                        .strong(),
                );
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label("Theme:");
                    ui.selectable_value(&mut self.theme_mode, ThemeMode::System, "System");
                    ui.selectable_value(&mut self.theme_mode, ThemeMode::Dark, "Dark");
                    ui.selectable_value(&mut self.theme_mode, ThemeMode::Light, "Light");
                });
                ui.add_space(4.0);
                if ui
                    .checkbox(
                        &mut self.start_at_login,
                        "Start Oxide EC with Windows (minimized to tray)",
                    )
                    .on_hover_text(
                        "Registers HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Run\\OxideEC to launch minimized at login (no admin required).",
                    )
                    .changed()
                {
                    match crate::startup::set_startup_enabled(self.start_at_login) {
                        Ok(msg) => self.show_toast(msg, false),
                        Err(e) => {
                            self.start_at_login = !self.start_at_login;
                            self.show_toast(format!("Startup setting failed: {e}"), true);
                        }
                    }
                }
            });

            ui.add_space(10.0);

            // 2. Smart Automation Card.
            card_frame(p).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    egui::RichText::new("Smart Automation (User Session)")
                        .size(14.0)
                        .strong(),
                );
                ui.add_space(4.0);
                let live = format!(
                    "Currently: App={} • Mic={} • Time={:02}:00 • Rule={}",
                    session.foreground_exe.as_deref().unwrap_or("<none>"),
                    if session.mic_active { "active" } else { "idle" },
                    session.local_hour,
                    hint.as_ref()
                        .map(|h| {
                            format!(
                                "{} -> {}",
                                h.source,
                                h.budget_override.map_or("None", budget_label)
                            )
                        })
                        .unwrap_or_else(|| "none".to_owned())
                );
                ui.label(egui::RichText::new(live).size(11.5).color(p.text_muted));
                ui.add_space(6.0);

                let mut rules = self.shared.lock().unwrap().rules.clone();

                ui.checkbox(
                    &mut rules.enabled,
                    "Adjust automatically based on desktop activity",
                )
                .on_hover_text("Sends advisory ContextHint signals to Auto-Mode every 5 seconds.");
                ui.checkbox(
                    &mut rules.mic_active_quiet,
                    "Prefer Quiet while microphone is active",
                )
                .on_hover_text(
                    "Detects active audio capture sessions (calls/recordings) and requests Quiet budget.",
                );
                ui.checkbox(&mut rules.quiet_hours_enabled, "Enable Quiet Hours schedule")
                    .on_hover_text("Prefers Quiet budget during the configured local hour window.");

                ui.horizontal_wrapped(|ui| {
                    ui.label("Quiet hours:");
                    egui::ComboBox::from_id_salt("qh_start")
                        .width(72.0)
                        .selected_text(format!("{:02}:00", rules.quiet_hours_start_hour % 24))
                        .show_ui(ui, |ui| {
                            for h in 0u8..24 {
                                ui.selectable_value(
                                    &mut rules.quiet_hours_start_hour,
                                    h,
                                    format!("{h:02}:00"),
                                );
                            }
                        });
                    ui.label("->");
                    egui::ComboBox::from_id_salt("qh_end")
                        .width(72.0)
                        .selected_text(format!("{:02}:00", rules.quiet_hours_end_hour % 24))
                        .show_ui(ui, |ui| {
                            for h in 0u8..24 {
                                ui.selectable_value(
                                    &mut rules.quiet_hours_end_hour,
                                    h,
                                    format!("{h:02}:00"),
                                );
                            }
                        });
                    ui.add_space(10.0);
                    ui.label("Rule interval (s):")
                        .on_hover_text("Seconds each ContextHint stays active before expiring.");
                    ui.add(egui::DragValue::new(&mut rules.ttl_secs).range(5..=300));
                });

                ui.add_space(6.0);
                draw_app_chip_editor(
                    ui,
                    p,
                    "Quiet apps:",
                    "quiet_apps_picker",
                    &mut rules.quiet_apps,
                    &mut self.new_quiet_app_input,
                    &mut self.running_apps_cache,
                );
                ui.add_space(4.0);
                draw_app_chip_editor(
                    ui,
                    p,
                    "Uncapped apps:",
                    "uncapped_apps_picker",
                    &mut rules.uncapped_apps,
                    &mut self.new_uncapped_app_input,
                    &mut self.running_apps_cache,
                );

                self.shared.lock().unwrap().rules = rules.clone();

                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    if ui.button("Save Rules").clicked() {
                        match rules.save() {
                            Ok(path) => {
                                self.saved_rules = rules.clone();
                                self.show_toast(
                                    format!("Saved rules to {}", path.display()),
                                    false,
                                );
                            }
                            Err(e) => self.show_toast(format!("Failed to save rules: {e}"), true),
                        }
                    }
                    if rules != self.saved_rules {
                        ui.label(
                            egui::RichText::new("Unsaved rule changes")
                                .size(12.0)
                                .color(COL_UNCAPPED),
                        );
                        if ui.small_button("Discard").clicked() {
                            self.shared.lock().unwrap().rules = self.saved_rules.clone();
                            self.show_toast("Discarded unsaved rule changes.", false);
                        }
                    }
                });
            });

            ui.add_space(10.0);

            // 3. Diagnostics Card.
            card_frame(p).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(egui::RichText::new("Diagnostics").size(14.0).strong());
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .button("Verify EC")
                        .on_hover_text("Re-read all managed EC registers and compare against daemon state.")
                        .clicked()
                    {
                        self.send_command(Request::VerifyState, "Verify EC");
                    }
                    let check_lbl = if self.diag_running {
                        "Running Health Check..."
                    } else {
                        "Run Health Check"
                    };
                    if ui
                        .add_enabled(!self.diag_running, egui::Button::new(check_lbl))
                        .on_hover_text("Run pipe ping, EC verify, hardware probe, and thermal checks.")
                        .clicked()
                    {
                        self.start_in_app_diagnostics(ui.ctx());
                    }
                    if !self.diag_lines.is_empty()
                        && ui
                            .button("Copy Report")
                            .on_hover_text("Copy diagnostics output to clipboard.")
                            .clicked()
                    {
                        let report = self
                            .diag_lines
                            .iter()
                            .map(|(_, line)| line.as_str())
                            .collect::<Vec<_>>()
                            .join("\n");
                        ui.ctx().copy_text(report);
                        self.show_toast("Copied health report to clipboard.", false);
                    }
                });
                if !self.diag_lines.is_empty() {
                    ui.add_space(6.0);
                    for (ok, line) in &self.diag_lines {
                        let dot_col = if line.starts_with("[WARN]") {
                            COL_UNCAPPED
                        } else if *ok {
                            COL_QUIET
                        } else {
                            COL_BOOST
                        };
                        ui.horizontal(|ui| {
                            let (dot_rect, _) =
                                ui.allocate_exact_size(egui::vec2(10.0, 14.0), egui::Sense::hover());
                            ui.painter().circle_filled(dot_rect.center(), 3.5, dot_col);
                            ui.label(egui::RichText::new(line).size(11.5).color(dot_col));
                        });
                    }
                }
            });

            ui.add_space(10.0);

            // 4. Collapsible Advanced Policy Limits Card.
            card_frame(p).show(ui, |ui| {
                ui.set_width(ui.available_width());
                egui::CollapsingHeader::new(
                    egui::RichText::new("Advanced — Automation & Policy Limits")
                        .size(14.0)
                        .strong(),
                )
                .default_open(false)
                .show(ui, |ui| {

                    ui.label(
                        egui::RichText::new("Behaviour")
                            .size(12.5)
                            .strong()
                            .color(p.text_muted),
                    );
                    ui.checkbox(
                        &mut self.daemon_cfg.os_power_hints_enabled,
                        "Sync Windows power mode (PERFEPP / PERFBOOSTMODE)",
                    )
                    .on_hover_text(
                        "config.toml: os_power_hints_enabled — steers Windows processor EPP (PERFEPP + PERFEPP1 for hybrid P-core/E-core CPUs) and boost mode (PERFBOOSTMODE) to match your noise budget. When PERFAUTONOMOUS = 1 (Autonomous CPPC), PERFEPP steers boost aggressiveness while PERFBOOSTMODE 1..=4 all act as Boost Enabled.",
                    );
                    let autonomous_live = latest_status
                        .as_ref()
                        .and_then(|s| s.telemetry.os_autonomous_mode);
                    let os_pwr_live = latest_status
                        .as_ref()
                        .and_then(|s| format_os_power(&s.telemetry));
                    let live_line = match os_pwr_live {
                        Some(text) if self.daemon_cfg.os_power_hints_enabled => {
                            format!("Live Windows scheme: {text} (managed)")
                        }
                        Some(text) => {
                            format!("Live Windows scheme: {text} (read-only — enable above to manage)")
                        }
                        None => "Live Windows scheme: unavailable".to_owned(),
                    };
                    ui.indent("os_power_limits_indent", |ui| {
                        ui.label(egui::RichText::new(live_line).size(11.5).color(p.text_muted));
                        if let Some(text) = autonomous_status_label(autonomous_live) {
                            ui.label(egui::RichText::new(text).size(11.5).color(p.text_muted));
                        }
                        let overlay_live = latest_status
                            .as_ref()
                            .and_then(|s| s.telemetry.os_power_overlay.clone());
                        if let Some(warn) = os_power_overlay_warning(overlay_live.as_deref()) {
                            ui.label(egui::RichText::new(warn).size(11.5).color(COL_UNCAPPED));
                        }
                        ui.label(
                            egui::RichText::new(
                                "Note: disable Windows Settings → Power & battery → 'Always use energy saver' when using Windows Power Mode sync.",
                            )
                            .size(11.0)
                            .color(p.text_muted),
                        );
                        ui.add_space(4.0);
                        ui.add_enabled_ui(self.daemon_cfg.os_power_hints_enabled, |ui| {
                            ui.checkbox(
                                &mut self.daemon_cfg.os_power_auto_balanced_overlay,
                                "Auto-switch Windows Power mode overlay to Balanced (reverts when disabled)",
                            )
                            .on_hover_text(
                                "config.toml: os_power_auto_balanced_overlay — automatically switches Windows 11 Power mode to Balanced while sync is enabled so overlays don't override EPP/Boost/Max CPU, and restores your previous Power mode when unchecked, disabled, or when the service stops.",
                            );
                            ui.add_space(4.0);
                            ui.label(
                                egui::RichText::new("Windows Power Mode Limits")
                                    .size(12.0)
                                    .strong()
                                    .color(p.text_muted),
                            )
                            .on_hover_text(
                                "Per-budget PERFEPP (0% = max performance, 100% = max efficiency; also written to PERFEPP1 for hybrid P-core/E-core CPUs) and PERFBOOSTMODE (0 = Disabled, 1 = Enabled, 2 = Aggressive, ..6). When PERFAUTONOMOUS = 1 (Autonomous CPPC), PERFEPP steers boost aggressiveness while PERFBOOSTMODE 1..=4 all act as Boost Enabled. Greyed out when 'Sync Windows power mode' is disabled.",
                            );
                            egui::Grid::new("os_power_limits_grid")
                                .num_columns(4)
                                .spacing([12.0, 4.0])
                                .show(ui, |ui| {
                                    ui.label(egui::RichText::new("Profile").size(11.5).color(p.text_muted));
                                    ui.label(egui::RichText::new("EPP (0-100%)").size(11.5).color(p.text_muted));
                                    ui.label(egui::RichText::new("Boost Mode").size(11.5).color(p.text_muted));
                                    ui.label(egui::RichText::new("Max CPU (%)").size(11.5).color(p.text_muted))
                                        .on_hover_text(
                                            "Maximum processor state written to PROCTHROTTLEMAX (and best-effort PROCTHROTTLEMAX1 for the E-cores on hybrid CPUs), 5-100%. 100% = no cap. config.toml: os_max_cpu_pct_quiet / _balanced / _uncapped.",
                                        );
                                    ui.end_row();

                                    let boost_options = os_boost_dropdown_options(autonomous_live);
                                    let rows: [(&str, &str, &mut u8, &mut u8, &mut u8); 3] = [
                                        (
                                            "Quiet",
                                            "os_epp_quiet / os_boost_quiet",
                                            &mut self.daemon_cfg.os_epp_quiet,
                                            &mut self.daemon_cfg.os_boost_quiet,
                                            &mut self.daemon_cfg.os_max_cpu_pct_quiet,
                                        ),
                                        (
                                            "Balanced",
                                            "os_epp_balanced / os_boost_balanced",
                                            &mut self.daemon_cfg.os_epp_balanced,
                                            &mut self.daemon_cfg.os_boost_balanced,
                                            &mut self.daemon_cfg.os_max_cpu_pct_balanced,
                                        ),
                                        (
                                            "Uncapped",
                                            "os_epp_uncapped / os_boost_uncapped",
                                            &mut self.daemon_cfg.os_epp_uncapped,
                                            &mut self.daemon_cfg.os_boost_uncapped,
                                            &mut self.daemon_cfg.os_max_cpu_pct_uncapped,
                                        ),
                                    ];
                                    for (label, id, epp, boost, max_cpu) in rows {
                                        ui.label(label);
                                        ui.add(
                                            egui::DragValue::new(epp)
                                                .range(0..=100)
                                                .suffix("%"),
                                        );
                                        egui::ComboBox::from_id_salt(id)
                                            .selected_text(os_boost_selected_text(
                                                *boost,
                                                autonomous_live,
                                            ))
                                            .show_ui(ui, |ui| {
                                                for &mode in boost_options {
                                                    let text = if autonomous_live == Some(true) {
                                                        os_boost_autonomous_label(mode)
                                                    } else {
                                                        os_boost_numbered_label(mode).to_owned()
                                                    };
                                                    ui.selectable_value(boost, mode, text);
                                                }
                                            });
                                        ui.add(
                                            egui::DragValue::new(max_cpu)
                                                .range(5..=100)
                                                .suffix("%"),
                                        )
                                        .on_hover_text(
                                            "PROCTHROTTLEMAX / PROCTHROTTLEMAX1 (maximum processor state) for this budget.",
                                        );
                                        ui.end_row();
                                    }
                                });
                        });
                    });
                    ui.checkbox(
                        &mut self.daemon_cfg.away_boost_enabled,
                        "Allow sustained HighPerformance while away on AC",
                    )
                    .on_hover_text(
                        "config.toml: away_boost_enabled — permits full performance cooling when you are away, plugged in, with the lid open.",
                    );
                    ui.checkbox(
                        &mut self.daemon_cfg.quiet_allow_max_battery,
                        "Allow Battery Saver (MaxBattery) in Quiet mode",
                    )
                    .on_hover_text(
                        "When CPU temperature climbs during Quiet mode, Quiet Hours, or active-mic calls, drop EC Shift to Battery Saver (~10-15 W package limit) before ramping fans or triggering Cooler Boost.",
                    );
                    ui.checkbox(
                        &mut self.daemon_cfg.throttle_recovery_enabled,
                        "Hardware-throttle recovery cooling",
                    )
                    .on_hover_text(
                        "config.toml: throttle_recovery_enabled — when the CPU is hardware-throttled, Stage 1 snaps fans to the Max anchor and caps Shift at once (and turns OS turbo off when OS power sync is on); Stage 2 escalates to Cooler Boost if the throttle lasts 15 s (2× wait, 30 s, in Quiet). The cooling, including Cooler Boost once engaged, is held for a 30 s cooldown after the throttle clears.",
                    );
                    ui.checkbox(
                        &mut self.daemon_cfg.thermal_shaping_enabled,
                        "Smooth thermal power shaping",
                    )
                    .on_hover_text(
                        "Progressively steps EPP, fan slew, Turbo Boost, and Max CPU % ahead of heat spikes (including during lid-closed and fast-charging load) to stay cool and smooth without 200 MHz lockups.",
                    );

                    if let Some((c_lo, c_hi)) = charge_limit_range(caps.as_ref()) {
                        ui.add_space(6.0);
                        ui.label(
                            egui::RichText::new("Scheduled One-Shot Top-Up")
                                .size(12.5)
                                .strong()
                                .color(p.text_muted),
                        );
                        let mut sched_enabled = self
                            .daemon_cfg
                            .top_up_schedule
                            .as_ref()
                            .is_some_and(|s| s.enabled);
                        if ui
                            .checkbox(
                                &mut sched_enabled,
                                "Enable scheduled top-up on AC (triggers once per day in a 30-min window)",
                            )
                            .on_hover_text(
                                "config.toml: [top_up_schedule] — starts a one-shot top-up at the scheduled local time if plugged in.",
                            )
                            .changed()
                        {
                            let s = self
                                .daemon_cfg
                                .top_up_schedule
                                .get_or_insert_with(TopUpSchedule::default);
                            s.enabled = sched_enabled;
                        }
                        if let Some(sched) = &mut self.daemon_cfg.top_up_schedule {
                            if sched.enabled {
                                ui.horizontal_wrapped(|ui| {
                                    ui.label("Time:");
                                    ui.add(
                                        egui::DragValue::new(&mut sched.hour)
                                            .range(0..=23)
                                            .custom_formatter(|v, _| format!("{:02}", v as u8)),
                                    );
                                    ui.label(":");
                                    ui.add(
                                        egui::DragValue::new(&mut sched.minute)
                                            .range(0..=59)
                                            .custom_formatter(|v, _| format!("{:02}", v as u8)),
                                    );
                                    ui.add_space(8.0);
                                    ui.label("Target:");
                                    ui.add(
                                        egui::DragValue::new(&mut sched.target_pct)
                                            .range(c_lo..=c_hi)
                                            .suffix("%"),
                                    );
                                });
                                ui.horizontal_wrapped(|ui| {
                                    ui.label("Days:")
                                        .on_hover_text("Leave all unchecked to run every day.");
                                    for (day, label) in [
                                        (Weekday::Mon, "Mon"),
                                        (Weekday::Tue, "Tue"),
                                        (Weekday::Wed, "Wed"),
                                        (Weekday::Thu, "Thu"),
                                        (Weekday::Fri, "Fri"),
                                        (Weekday::Sat, "Sat"),
                                        (Weekday::Sun, "Sun"),
                                    ] {
                                        let mut on = sched.days.contains(&day);
                                        if ui.selectable_label(on, label).clicked() {
                                            on = !on;
                                            if on {
                                                sched.days.push(day);
                                            } else {
                                                sched.days.retain(|d| *d != day);
                                            }
                                        }
                                    }
                                });
                            }
                        }
                    }

                    if let Some(max_lvl) = keyboard_backlight_max(caps.as_ref()) {
                        ui.add_space(6.0);
                        ui.label(
                            egui::RichText::new("Keyboard Backlight Auto-Dim")
                                .size(12.5)
                                .strong()
                                .color(p.text_muted),
                        );
                        ui.horizontal_wrapped(|ui| {
                            ui.checkbox(
                                &mut self.daemon_cfg.kbd_auto_dim_on_battery,
                                "Auto-dim on battery",
                            )
                            .on_hover_text(
                                "config.toml: kbd_auto_dim_on_battery — dims keyboard backlight on AC->Battery and restores on AC unless changed manually.",
                            );
                            ui.label("Battery level:");
                            ui.add(
                                egui::DragValue::new(&mut self.daemon_cfg.kbd_battery_level)
                                    .range(0..=max_lvl),
                            );
                        });
                        ui.checkbox(
                            &mut self.daemon_cfg.kbd_dim_on_lid_close,
                            "Turn off keyboard backlight when lid closes",
                        )
                        .on_hover_text(
                            "config.toml: kbd_dim_on_lid_close — turns off keyboard backlight when lid closes and restores when opened.",
                        );
                    }

                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new("Fan & Blend Limits")
                            .size(12.5)
                            .strong()
                            .color(p.text_muted),
                    );
                    egui::Grid::new("adv_fan_limits")
                        .num_columns(2)
                        .spacing([12.0, 4.0])
                        .show(ui, |ui| {
                            ui.label("Quiet max fan (RPM)")
                                .on_hover_text("config.toml: quiet_max_rpm — soft RPM ceiling for Quiet budget.");
                            ui.add(
                                egui::DragValue::new(&mut self.daemon_cfg.quiet_max_rpm)
                                    .range(1200..=6000)
                                    .speed(50.0),
                            );
                            ui.end_row();

                            ui.label("Balanced max fan (RPM)")
                                .on_hover_text("config.toml: balanced_max_rpm — soft RPM ceiling for Balanced budget.");
                            ui.add(
                                egui::DragValue::new(&mut self.daemon_cfg.balanced_max_rpm)
                                    .range(1500..=6500)
                                    .speed(50.0),
                            );
                            ui.end_row();

                            ui.label("Quiet max blend (%)")
                                .on_hover_text("config.toml: quiet_max_blend_t — highest Quiet↔Max blend allowed under Quiet budget.");
                            let mut q_pct = (self.daemon_cfg.quiet_max_blend_t * 100.0).round();
                            if ui
                                .add(egui::DragValue::new(&mut q_pct).range(0.0..=100.0).suffix("%"))
                                .changed()
                            {
                                self.daemon_cfg.quiet_max_blend_t = (q_pct / 100.0).clamp(0.0, 1.0);
                            }
                            ui.end_row();

                            ui.label("Clamshell cooling floor (%)")
                                .on_hover_text("config.toml: clamshell_cool_bias — minimum fan blend while docked with the lid closed and a display on, keeping steady airflow (overrides the Quiet ceiling). 0% = off.");
                            let mut c_pct = (self.daemon_cfg.clamshell_cool_bias * 100.0).round();
                            if ui
                                .add(
                                    egui::DragValue::new(&mut c_pct)
                                        .range(0.0..=100.0)
                                        .fixed_decimals(0)
                                        .suffix("%"),
                                )
                                .changed()
                            {
                                self.daemon_cfg.clamshell_cool_bias =
                                    (c_pct.round() / 100.0).clamp(0.0, 1.0);
                            }
                            ui.end_row();
                        });

                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new("Battery Thresholds")
                            .size(12.5)
                            .strong()
                            .color(p.text_muted),
                    );
                    egui::Grid::new("adv_batt_limits")
                        .num_columns(2)
                        .spacing([12.0, 4.0])
                        .show(ui, |ui| {
                            ui.label("Low battery -> Battery Saver (%)")
                                .on_hover_text("config.toml: low_battery_pct — caps Shift to MaxBattery on battery at/below this %.");
                            ui.add(
                                egui::DragValue::new(&mut self.daemon_cfg.low_battery_pct)
                                    .range(5..=60)
                                    .suffix("%"),
                            );
                            ui.end_row();

                            ui.label("Mid battery -> Silent (%)")
                                .on_hover_text("config.toml: mid_battery_pct — caps Shift to Silent on battery at/below this %.");
                            ui.add(
                                egui::DragValue::new(&mut self.daemon_cfg.mid_battery_pct)
                                    .range(10..=90)
                                    .suffix("%"),
                            );
                            ui.end_row();
                        });

                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new("Smoothing (Slew & Dwell)")
                            .size(12.5)
                            .strong()
                            .color(p.text_muted),
                    );
                    egui::Grid::new("adv_smoothing")
                        .num_columns(2)
                        .spacing([12.0, 4.0])
                        .show(ui, |ui| {
                            ui.label("Ramp up speed (%/min)")
                                .on_hover_text("config.toml: slew_up_per_min — max blend_t increase per minute.");
                            let mut up_pct = (self.daemon_cfg.slew_up_per_min * 100.0).round();
                            if ui
                                .add(egui::DragValue::new(&mut up_pct).range(5.0..=200.0).suffix("%/m"))
                                .changed()
                            {
                                self.daemon_cfg.slew_up_per_min = up_pct / 100.0;
                            }
                            ui.end_row();

                            ui.label("Ramp down speed (%/min)")
                                .on_hover_text("config.toml: slew_down_per_min — max blend_t decrease per minute.");
                            let mut dn_pct = (self.daemon_cfg.slew_down_per_min * 100.0).round();
                            if ui
                                .add(egui::DragValue::new(&mut dn_pct).range(5.0..=200.0).suffix("%/m"))
                                .changed()
                            {
                                self.daemon_cfg.slew_down_per_min = dn_pct / 100.0;
                            }
                            ui.end_row();

                            ui.label("Min curve dwell (s)")
                                .on_hover_text("config.toml: min_curve_dwell_secs — minimum seconds between curve writes.");
                            ui.add(
                                egui::DragValue::new(&mut self.daemon_cfg.min_curve_dwell_secs)
                                    .range(5.0..=180.0)
                                    .suffix("s"),
                            );
                            ui.end_row();

                            ui.label("Min mode dwell (s)")
                                .on_hover_text("config.toml: min_shift_dwell_secs — minimum seconds between Shift changes.");
                            ui.add(
                                egui::DragValue::new(&mut self.daemon_cfg.min_shift_dwell_secs)
                                    .range(10.0..=300.0)
                                    .suffix("s"),
                            );
                            ui.end_row();
                        });

                    ui.add_space(8.0);
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .button("Reload Daemon")
                            .on_hover_text("Tell daemon to reload config.toml from disk now.")
                            .clicked()
                        {
                            self.daemon_cfg = load_daemon_config_or_default();
                            self.saved_daemon_cfg = self.daemon_cfg.clone();
                            self.send_command(Request::ReloadConfig, "Reload Config");
                        }
                        if ui
                            .button("Save & Reload Daemon")
                            .on_hover_text("Validate and persist config.toml via the daemon (no UAC required).")
                            .clicked()
                        {
                            let (msg, ok) = self.save_and_reload_config(&board);
                            self.show_toast(msg, !ok);
                        }
                        if ui
                            .button("Restore Policy Defaults")
                            .on_hover_text("Reset in-memory policy settings to built-in defaults while preserving your fan curves (click Save & Reload to apply).")
                            .clicked()
                        {
                            restore_policy_defaults_preserving_curves(&mut self.daemon_cfg);
                            self.show_toast(
                                "Restored policy defaults in editor (fan curves preserved; click Save & Reload to apply).",
                                false,
                            );
                        }
                    });
                });
            });

            let draft_summary = {
                self.shared
                    .lock()
                    .unwrap()
                    .latest_status
                    .as_ref()
                    .and_then(|st| st.onboarding.clone())
                    .filter(|o| o.phase == OnboardingPhase::DraftActive)
            };
            if let Some(s) = draft_summary {
                ui.add_space(10.0);
                card_frame(p).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            egui::RichText::new(format!(
                                "Draft board active ({}) • Probation watchdog armed",
                                s.board_id
                            ))
                            .size(12.0)
                            .strong()
                            .color(COL_QUIET),
                        );
                        if ui.small_button("Export Bundle").clicked() {
                            self.export_bundle();
                        }
                        if ui.small_button("Open GitHub Issue").clicked() {
                            self.open_issue(&s.board_id, &s.firmware);
                        }
                        if ui
                            .add(
                                egui::Button::new(
                                    egui::RichText::new("Revert Draft (Admin)")
                                        .size(11.5)
                                        .color(egui::Color32::WHITE),
                                )
                                .fill(COL_BOOST),
                            )
                            .clicked()
                        {
                            self.launch_admin_step(&["onboard", "--revert"], "Revert Draft");
                        }
                    });
                    if let Some(cands) = s.optional_candidates.as_ref().filter(|c| {
                        c.charge_limit_reg.is_some()
                            || c.charge_limit_enabled
                            || c.keyboard_backlight_candidate
                            || c.keyboard_backlight_enabled
                            || c.fn_swap_candidate
                            || c.fn_swap_enabled
                    }) {
                        ui.add_space(6.0);
                        ui.separator();
                        ui.add_space(4.0);
                        ui.label(
                            egui::RichText::new("Optional Features (Extras)")
                                .size(12.0)
                                .strong()
                                .color(p.text_primary),
                        );
                        self.draw_optional_extras_section(ui, p, cands);
                    }
                });
            }
        });
    }

    fn draw_optional_extras_section(
        &mut self,
        ui: &mut egui::Ui,
        p: &ThemePalette,
        cands: &OptionalFeatureCandidates,
    ) {
        let rows: [(usize, bool, bool, String, &str, &str, &str); 3] = [
            (
                0,
                cands.charge_limit_reg.is_some() || cands.charge_limit_enabled,
                cands.charge_limit_enabled,
                match cands.charge_limit_reg {
                    Some(r) => format!("Battery Charge Limit (0x{r:02X})"),
                    None => "Battery Charge Limit".to_owned(),
                },
                "Test (Admin)",
                "Read-back test passed? Enable 50-100% cap:",
                "charge-limit",
            ),
            (
                1,
                cands.keyboard_backlight_candidate || cands.keyboard_backlight_enabled,
                cands.keyboard_backlight_enabled,
                "Keyboard Backlight (0xD3)".to_owned(),
                "Test Flash (Admin)",
                "Did your keyboard backlight change?",
                "keyboard-backlight",
            ),
            (
                2,
                cands.fn_swap_candidate || cands.fn_swap_enabled,
                cands.fn_swap_enabled,
                "Win / Fn Swap (0xE8)".to_owned(),
                "Test Swap 3s (Admin)",
                "Did Win key swap during the 3s test?",
                "fn-swap",
            ),
        ];

        for (idx, available, enabled, label, test_btn, confirm_q, cli_name) in rows {
            if !available {
                continue;
            }
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new(label).size(12.0).color(p.text_primary));
                if enabled {
                    ui.label(egui::RichText::new("Enabled").size(11.5).color(COL_QUIET));
                    if ui.small_button("Disable (Admin)").clicked() {
                        self.tested_optional_features[idx] = false;
                        self.launch_admin_step(
                            &["onboard", "--disable-feature", cli_name],
                            "Disable Optional Feature",
                        );
                    }
                } else if !self.tested_optional_features[idx] {
                    if ui.small_button(test_btn).clicked()
                        && self.launch_admin_step(
                            &["onboard", "--test-feature", cli_name],
                            "Test Optional Feature",
                        )
                    {
                        self.tested_optional_features[idx] = true;
                    }
                } else {
                    ui.label(
                        egui::RichText::new(confirm_q)
                            .size(11.5)
                            .color(COL_UNCAPPED),
                    );
                    if ui
                        .add(
                            egui::Button::new(
                                egui::RichText::new("Yes, Enable (Admin)")
                                    .size(11.5)
                                    .color(egui::Color32::BLACK),
                            )
                            .fill(COL_QUIET),
                        )
                        .clicked()
                    {
                        self.launch_admin_step(
                            &["onboard", "--enable-feature", cli_name],
                            "Enable Optional Feature",
                        );
                    }
                    if ui.small_button("Re-test").clicked() {
                        self.launch_admin_step(
                            &["onboard", "--test-feature", cli_name],
                            "Test Optional Feature",
                        );
                    }
                }
            });
        }
    }
}

impl eframe::App for TrayApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let pending_msg = self.shared.lock().unwrap().last_action_msg.take();
        if let Some((msg, is_err)) = pending_msg {
            self.show_toast(msg, is_err);
        }

        if let Some(rx) = &self.diag_rx {
            if let Ok(out) = rx.try_recv() {
                let all_ok = out.iter().all(|(ok, _)| *ok);
                self.diag_lines = out;
                self.diag_running = false;
                self.diag_rx = None;
                self.show_toast(
                    if all_ok {
                        "Health check passed."
                    } else {
                        "Health check reported warnings/failures."
                    },
                    !all_ok,
                );
            }
        }

        let palette = self.current_palette(ctx);
        let (status_snap, standby_snap) = {
            let g = self.shared.lock().unwrap();
            (g.latest_status.clone(), g.last_standby.clone())
        };

        if let Some(st) = status_snap.as_ref() {
            if self
                .last_history_push
                .is_none_or(|t| t.elapsed() >= Duration::from_millis(900))
            {
                let now = Instant::now();
                push_telemetry_sample(
                    &mut self.history,
                    TelemetrySample {
                        cpu_temp_c: st.telemetry.cpu_temp_c,
                        fan_rpm: st.telemetry.fan_rpm,
                        gpu_temp_c: st.telemetry.gpu_temp_c,
                        recorded_at: now,
                    },
                );
                self.last_history_push = Some(now);
            }
        }

        // Always render panels so eframe never presents an uninitialized black framebuffer.
        egui::TopBottomPanel::top("header")
            .frame(
                egui::Frame::new()
                    .fill(palette.canvas)
                    .inner_margin(egui::Margin::symmetric(14, 10)),
            )
            .show(ctx, |ui| {
                self.draw_header(ui, &palette, status_snap.as_ref(), standby_snap.as_ref());
            });

        egui::TopBottomPanel::bottom("footer")
            .frame(
                egui::Frame::new()
                    .fill(palette.canvas)
                    .inner_margin(egui::Margin::symmetric(14, 8)),
            )
            .show(ctx, |ui| {
                self.draw_footer(ui, &palette, status_snap.as_ref(), standby_snap.as_ref());
            });

        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(palette.canvas)
                    .inner_margin(egui::Margin::symmetric(14, 6)),
            )
            .show(ctx, |ui| match self.tab {
                ActiveTab::Dashboard => self.draw_dashboard(ui, &palette),
                ActiveTab::CurveEditor => self.draw_curve_editor(ui, &palette),
                ActiveTab::Automation => self.draw_settings(ui, &palette),
            });

        self.draw_toast(ctx, &palette);

        ctx.request_repaint_after(Duration::from_secs(1));
    }
}

/// Updates the Win32 tray icon, tooltip, and status menu item from the latest
/// daemon status snapshot.
pub fn sync_tray_handles(
    tray: &mut TrayHandles,
    status: Option<&StatusSnapshot>,
    standby: Option<&StandbyStatus>,
    visual_state: TrayVisualState,
    busy: bool,
) {
    let (tooltip, menu_status) = tray_status_strings(status, standby, busy);

    if tray.last_tooltip != tooltip {
        let _ = tray.tray_icon.set_tooltip(Some(&tooltip));
        tray.last_tooltip = tooltip;
    }
    if tray.last_menu_status != menu_status {
        tray.last_menu_status = menu_status;
    }
    let cb_on = status.is_some_and(|st| st.telemetry.cooler_boost);
    if tray.last_cooler_boost_on != cb_on {
        tray.last_cooler_boost_on = cb_on;
    }
    if tray.last_visual_state != visual_state {
        if let Ok(icon) = build_tray_icon(visual_state) {
            let _ = tray.tray_icon.set_icon(Some(icon));
            tray.last_visual_state = visual_state;
        }
    }
}

fn draw_app_chip_editor(
    ui: &mut egui::Ui,
    p: &ThemePalette,
    label: &str,
    salt: &str,
    list: &mut Vec<String>,
    manual_input: &mut String,
    running_cache: &mut Vec<String>,
) {
    ui.horizontal_wrapped(|ui| {
        ui.label(egui::RichText::new(label).size(12.0).color(p.text_muted));
        let mut remove_idx = None;
        for (idx, exe) in list.iter().enumerate() {
            egui::Frame::new()
                .fill(p.well)
                .stroke(egui::Stroke::new(1.0_f32, p.border))
                .corner_radius(egui::CornerRadius::same(10))
                .inner_margin(egui::Margin::symmetric(8, 2))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new(exe).size(11.5));
                        if ui.small_button("×").clicked() {
                            remove_idx = Some(idx);
                        }
                    });
                });
        }
        if let Some(i) = remove_idx {
            list.remove(i);
        }

        let picker = egui::ComboBox::from_id_salt(salt)
            .width(120.0)
            .selected_text("Add app…")
            .show_ui(ui, |ui| {
                if running_cache.is_empty() || ui.small_button("Refresh list").clicked() {
                    *running_cache = list_running_gui_apps();
                }
                for app in running_cache.iter() {
                    let already = list.iter().any(|e| e.eq_ignore_ascii_case(app));
                    if !already && ui.selectable_label(false, app).clicked() {
                        list.push(app.clone());
                    }
                }
            });
        picker
            .response
            .on_hover_text("Pick a currently running app to add to this rule.");

        let edit_resp = ui.add(
            egui::TextEdit::singleline(manual_input)
                .desired_width(110.0)
                .hint_text("app.exe"),
        );
        let enter_pressed = edit_resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        if ui.small_button("+").clicked() || enter_pressed {
            let trimmed = manual_input.trim();
            if !trimmed.is_empty() && !list.iter().any(|e| e.eq_ignore_ascii_case(trimmed)) {
                list.push(trimmed.to_owned());
            }
            manual_input.clear();
        }
    });
}

fn temp_color(temp_c: u8) -> egui::Color32 {
    if temp_c >= 85 {
        COL_BOOST
    } else if temp_c >= 70 {
        COL_UNCAPPED
    } else {
        COL_QUIET
    }
}

fn draw_cpu_card(
    ui: &mut egui::Ui,
    p: &ThemePalette,
    st: &StatusSnapshot,
    history: &VecDeque<TelemetrySample>,
    synced_hover: Option<usize>,
    now: Instant,
) -> Option<usize> {
    let mut hovered_idx = None;
    card_frame(p).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("CPU").size(11.5).color(p.text_muted));
            if let Some(sample) = synced_hover.and_then(|i| history.get(i)) {
                let age = format_sample_age(now.saturating_duration_since(sample.recorded_at).as_secs());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        egui::RichText::new(format!("{}°C • {age}", sample.cpu_temp_c))
                            .size(11.0)
                            .color(temp_color(sample.cpu_temp_c)),
                    );
                });
            }
        });
        let col = temp_color(st.telemetry.cpu_temp_c);
        ui.label(
            egui::RichText::new(format!("{}°C", st.telemetry.cpu_temp_c))
                .size(22.0)
                .strong(),
        );
        let frac = (st.telemetry.cpu_temp_c as f32 / 100.0).clamp(0.0, 1.0);
        draw_thin_bar(ui, p, frac, col);
        ui.add_space(4.0);
        let cpu_hist: Vec<Option<f32>> =
            history.iter().map(|s| Some(s.cpu_temp_c as f32)).collect();
        hovered_idx = draw_sparkline(ui, p, &cpu_hist, 25.0, 100.0, col, synced_hover);
        ui.add_space(4.0);
        ui.label(
            egui::RichText::new(cpu_load_line(&st.telemetry))
                .size(11.5)
                .color(if st.telemetry.cpu_throttled {
                    COL_UNCAPPED
                } else {
                    p.text_muted
                }),
        );
        if let Some(os_pwr) = format_os_power(&st.telemetry) {
            ui.label(
                egui::RichText::new(os_pwr)
                    .size(11.0)
                    .color(p.text_muted),
            )
            .on_hover_text(
                "Active Windows power-scheme PERFEPP (0% = max performance, 100% = max efficiency; mirrored to PERFEPP1 for hybrid P-core/E-core CPUs) and PERFBOOSTMODE. When PERFAUTONOMOUS = 1 (Autonomous CPPC), PERFEPP steers boost aggressiveness while PERFBOOSTMODE 1..=4 all act as Boost Enabled. Managed automatically only when Settings -> Advanced -> Sync Windows power mode is enabled.",
            );
        }
    });
    hovered_idx
}

/// GPU card (dual-fan boards only): dGPU temperature and GPU fan.
fn draw_gpu_card(
    ui: &mut egui::Ui,
    p: &ThemePalette,
    st: &StatusSnapshot,
    read_only: bool,
    history: &VecDeque<TelemetrySample>,
    synced_hover: Option<usize>,
    now: Instant,
) -> Option<usize> {
    let t = &st.telemetry;
    let mut hovered_idx = None;
    card_frame(p).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("GPU").size(11.5).color(p.text_muted));
            if let Some(sample) = synced_hover.and_then(|i| history.get(i)) {
                let age =
                    format_sample_age(now.saturating_duration_since(sample.recorded_at).as_secs());
                let (txt, c) = match sample.gpu_temp_c {
                    Some(g) => (format!("{g}°C • {age}"), temp_color(g)),
                    None => (format!("— • {age}"), p.text_muted),
                };
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(egui::RichText::new(txt).size(11.0).color(c));
                });
            }
        });
        let temp_text = egui::RichText::new(format_gpu_temp(t.gpu_temp_c))
            .size(22.0)
            .strong();
        ui.label(if t.gpu_temp_c.is_some() {
            temp_text
        } else {
            temp_text.color(p.text_muted)
        });
        let col = t.gpu_temp_c.map_or(p.text_muted, temp_color);
        match t.gpu_temp_c {
            Some(c) => draw_thin_bar(ui, p, (c as f32 / 100.0).clamp(0.0, 1.0), col),
            None => draw_thin_bar(ui, p, 0.0, COL_QUIET),
        }
        ui.add_space(4.0);
        let gpu_hist: Vec<Option<f32>> = history
            .iter()
            .map(|s| s.gpu_temp_c.map(|v| v as f32))
            .collect();
        hovered_idx = draw_sparkline(ui, p, &gpu_hist, 25.0, 100.0, col, synced_hover);
        ui.add_space(4.0);
        let rpm = t
            .gpu_fan_rpm
            .map_or_else(|| "—".to_owned(), |r| format!("{r} RPM"));
        let pct = t
            .gpu_fan_pct
            .map_or_else(|| "—".to_owned(), |v| format!("{v}%"));
        ui.label(
            egui::RichText::new(format!("Fan {rpm} • {pct}"))
                .size(11.5)
                .color(p.text_muted),
        );
        if read_only {
            ui.label(
                egui::RichText::new("GPU curve: read-only on this firmware")
                    .size(10.5)
                    .italics()
                    .color(p.text_muted),
            );
        }
    });
    hovered_idx
}

/// CPU fan card. `dual` relabels it "Fans" and lists both duties.
fn draw_fan_card(
    ui: &mut egui::Ui,
    p: &ThemePalette,
    st: &StatusSnapshot,
    dual: bool,
    history: &VecDeque<TelemetrySample>,
    synced_hover: Option<usize>,
    now: Instant,
) -> Option<usize> {
    let t = &st.telemetry;
    let mut hovered_idx = None;
    card_frame(p).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new(if dual { "Fans" } else { "Fan" })
                    .size(11.5)
                    .color(p.text_muted),
            );
            if let Some(sample) = synced_hover.and_then(|i| history.get(i)) {
                let age =
                    format_sample_age(now.saturating_duration_since(sample.recorded_at).as_secs());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        egui::RichText::new(format!("{} RPM • {age}", sample.fan_rpm))
                            .size(11.0)
                            .color(COL_BALANCED),
                    );
                });
            }
        });
        ui.label(
            egui::RichText::new(format!("{} RPM", t.fan_rpm))
                .size(22.0)
                .strong(),
        );
        let frac = (t.fan_pct as f32 / 100.0).clamp(0.0, 1.0);
        draw_thin_bar(ui, p, frac, COL_BALANCED);
        ui.add_space(4.0);
        let fan_hist: Vec<Option<f32>> = history.iter().map(|s| Some(s.fan_rpm as f32)).collect();
        hovered_idx = draw_sparkline(ui, p, &fan_hist, 0.0, 6500.0, COL_BALANCED, synced_hover);
        ui.add_space(4.0);
        let mode_lbl = fan_mode_label(t.fan_mode);
        let footer = if dual {
            format!(
                "Auto blend {:.0}% • {mode_lbl} • CPU {}%",
                st.blend_t * 100.0,
                t.fan_pct
            )
        } else {
            format!(
                "Auto blend {:.0}% • {mode_lbl} ({}%)",
                st.blend_t * 100.0,
                t.fan_pct
            )
        };
        ui.label(egui::RichText::new(footer).size(11.5).color(p.text_muted));
    });
    hovered_idx
}

fn draw_sparkline(
    ui: &mut egui::Ui,
    p: &ThemePalette,
    samples: &[Option<f32>],
    min_val: f32,
    max_val: f32,
    color: egui::Color32,
    synced_hover: Option<usize>,
) -> Option<usize> {
    let desired = egui::vec2(ui.available_width().max(60.0), 38.0);
    let (rect, resp) = ui.allocate_exact_size(desired, egui::Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 4.0, p.well);

    let n = samples.len();
    if n < 2 {
        return None;
    }
    let span = (max_val - min_val).max(1.0);
    let inner = rect.shrink2(egui::vec2(2.0, 3.0));
    let mut pts: Vec<Option<egui::Pos2>> = Vec::with_capacity(n);
    for (idx, &opt) in samples.iter().enumerate() {
        let pos = opt.map(|v| {
            let x = inner.left() + (idx as f32 / (n - 1) as f32) * inner.width();
            let y_norm = ((v - min_val) / span).clamp(0.0, 1.0);
            let y = inner.bottom() - y_norm * inner.height();
            egui::pos2(x, y)
        });
        pts.push(pos);
    }

    let fill_col = egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 36);
    for w in pts.windows(2) {
        if let (Some(a), Some(b)) = (w[0], w[1]) {
            let quad = vec![
                a,
                b,
                egui::pos2(b.x, inner.bottom()),
                egui::pos2(a.x, inner.bottom()),
            ];
            painter.add(egui::Shape::convex_polygon(
                quad,
                fill_col,
                egui::Stroke::NONE,
            ));
            painter.line_segment([a, b], egui::Stroke::new(1.5_f32, color));
        }
    }

    let hovered_this = resp
        .hover_pos()
        .and_then(|pos| sparkline_hover_index(pos.x, inner.left(), inner.width(), n));
    if let Some(idx) = hovered_this.or(synced_hover).filter(|&i| i < n) {
        let x = inner.left() + (idx as f32 / (n - 1) as f32) * inner.width();
        painter.line_segment(
            [egui::pos2(x, inner.top()), egui::pos2(x, inner.bottom())],
            egui::Stroke::new(1.0_f32, p.text_muted),
        );
        if let Some(pt) = pts[idx] {
            painter.circle_filled(pt, 3.5, color);
            painter.circle_stroke(pt, 3.5, egui::Stroke::new(1.2_f32, p.card));
        }
    }
    hovered_this
}

fn draw_battery_charge_bar(
    ui: &mut egui::Ui,
    p: &ThemePalette,
    battery_pct: u8,
    charge_limit_pct: Option<u8>,
    top_up_target_pct: Option<u8>,
) {
    let desired = egui::vec2(ui.available_width().max(60.0), 8.0);
    let (rect, _) = ui.allocate_exact_size(desired, egui::Sense::hover());
    let painter = ui.painter_at(rect);
    let bar_rect = rect.shrink2(egui::vec2(0.0, 1.5));
    painter.rect_filled(bar_rect, 2.5, p.well);

    let fill_frac = (battery_pct as f32 / 100.0).clamp(0.0, 1.0);
    let fill_col = if battery_pct <= 20 {
        COL_UNCAPPED
    } else {
        COL_QUIET
    };
    let fill_rect = egui::Rect::from_min_size(
        bar_rect.min,
        egui::vec2(bar_rect.width() * fill_frac, bar_rect.height()),
    );
    painter.rect_filled(fill_rect, 2.5, fill_col);

    if let Some(limit) = charge_limit_pct {
        let x = rect.left() + (limit.min(100) as f32 / 100.0) * rect.width();
        painter.line_segment(
            [egui::pos2(x, rect.top()), egui::pos2(x, rect.bottom())],
            egui::Stroke::new(2.0_f32, p.text_primary),
        );
    }
    if let Some(target) = top_up_target_pct {
        let x = rect.left() + (target.min(100) as f32 / 100.0) * rect.width();
        painter.line_segment(
            [egui::pos2(x, rect.top()), egui::pos2(x, rect.bottom())],
            egui::Stroke::new(1.5_f32, COL_BALANCED),
        );
    }
}

fn draw_thin_bar(ui: &mut egui::Ui, p: &ThemePalette, frac: f32, color: egui::Color32) {
    let desired = egui::vec2(ui.available_width().max(60.0), 5.0);
    let (rect, _) = ui.allocate_exact_size(desired, egui::Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 2.5, p.well);
    let fill_rect = egui::Rect::from_min_size(
        rect.min,
        egui::vec2(rect.width() * frac.clamp(0.0, 1.0), rect.height()),
    );
    painter.rect_filled(fill_rect, 2.5, color);
}

/// Renders a 4-stop stepped profile slider (`Quiet` — `Balanced` — `Uncapped` — `Auto`).
/// Returns `Some(stop)` when the user clicks a stop or finishes dragging onto a new stop.
fn draw_profile_slider(ui: &mut egui::Ui, p: &ThemePalette, active_stop: u8) -> Option<u8> {
    let desired = egui::vec2(ui.available_width().max(260.0), 46.0);
    let (rect, response) = ui.allocate_exact_size(desired, egui::Sense::click_and_drag());
    let painter = ui.painter_at(rect);

    let pad_x = 32.0_f32;
    let track_y = rect.top() + 14.0;
    let left_x = rect.left() + pad_x;
    let right_x = rect.right() - pad_x;
    let span = (right_x - left_x).max(1.0);

    let stop_x = |i: u8| -> f32 { left_x + span * (i as f32 / 3.0) };

    let mut preview_stop = active_stop;
    let mut commit_stop = None;

    if let Some(pos) = response.interact_pointer_pos() {
        let rel = ((pos.x - left_x) / span).clamp(0.0, 1.0);
        let nearest = (rel * 3.0).round() as u8;
        if response.dragged() {
            preview_stop = nearest;
        }
        if (response.clicked() || response.drag_stopped()) && nearest != active_stop {
            commit_stop = Some(nearest);
        }
    }

    let stop_color = |s: u8| -> egui::Color32 {
        match s {
            0 => COL_QUIET,
            1 => COL_BALANCED,
            2 => COL_UNCAPPED,
            _ => COL_AUTO,
        }
    };

    painter.line_segment(
        [egui::pos2(left_x, track_y), egui::pos2(right_x, track_y)],
        egui::Stroke::new(4.0_f32, p.well),
    );
    let active_x = stop_x(preview_stop);
    let col = stop_color(preview_stop);
    painter.line_segment(
        [egui::pos2(left_x, track_y), egui::pos2(active_x, track_y)],
        egui::Stroke::new(4.0_f32, col),
    );

    let labels = ["Quiet", "Balanced", "Uncapped", "Auto"];
    for (idx, label) in labels.iter().enumerate() {
        let x = stop_x(idx as u8);
        let is_selected = idx as u8 == preview_stop;
        painter.circle_filled(
            egui::pos2(x, track_y),
            if is_selected { 8.0 } else { 4.5 },
            if is_selected { col } else { p.border },
        );
        if is_selected {
            painter.circle_stroke(
                egui::pos2(x, track_y),
                11.0,
                egui::Stroke::new(1.5_f32, col),
            );
        }
        painter.text(
            egui::pos2(x, track_y + 20.0),
            egui::Align2::CENTER_CENTER,
            label,
            egui::FontId::proportional(if is_selected { 12.5 } else { 11.5 }),
            if is_selected {
                p.text_primary
            } else {
                p.text_muted
            },
        );
    }

    response.on_hover_text(
        "Quiet: low RPM, caps CPU power first.\n\
         Balanced: quiet at idle, ramps under sustained load.\n\
         Uncapped: full cooling & full CPU power.\n\
         Auto: blends Quiet ↔ Max from load, battery, and rules.",
    );

    commit_stop
}

fn load_daemon_config_or_default() -> DaemonConfig {
    let Ok(raw) = std::fs::read_to_string(DAEMON_CONFIG_PATH) else {
        return DaemonConfig::default();
    };
    DaemonConfig::from_toml_str(&raw).unwrap_or_default()
}

/// The anchor curve the Curves tab shows for `fan` / `target`. GPU anchors
/// fall back to the CPU ones until set (`effective_gpu_*`).
fn anchor_for(cfg: &DaemonConfig, fan: FanTarget, target: CurveTarget) -> FanCurve {
    match (fan, target) {
        (FanTarget::Cpu, CurveTarget::QuietAnchor) => cfg.quiet_anchor,
        (FanTarget::Cpu, CurveTarget::MaxAnchor) => cfg.max_anchor,
        (FanTarget::Gpu, CurveTarget::QuietAnchor) => cfg.effective_gpu_quiet_anchor(),
        (FanTarget::Gpu, CurveTarget::MaxAnchor) => cfg.effective_gpu_max_anchor(),
    }
}

/// Stores an edited anchor; GPU edits materialize `gpu_*_anchor`.
fn set_anchor(cfg: &mut DaemonConfig, fan: FanTarget, target: CurveTarget, curve: FanCurve) {
    match (fan, target) {
        (FanTarget::Cpu, CurveTarget::QuietAnchor) => cfg.quiet_anchor = curve,
        (FanTarget::Cpu, CurveTarget::MaxAnchor) => cfg.max_anchor = curve,
        (FanTarget::Gpu, CurveTarget::QuietAnchor) => cfg.gpu_quiet_anchor = Some(curve),
        (FanTarget::Gpu, CurveTarget::MaxAnchor) => cfg.gpu_max_anchor = Some(curve),
    }
}

/// CPU: built-in default anchors. GPU: clear the overrides so the GPU fan
/// follows the CPU anchors again.
fn restore_default_anchors(cfg: &mut DaemonConfig, fan: FanTarget) {
    match fan {
        FanTarget::Cpu => {
            let d = DaemonConfig::default();
            cfg.quiet_anchor = d.quiet_anchor;
            cfg.max_anchor = d.max_anchor;
        }
        FanTarget::Gpu => {
            cfg.gpu_quiet_anchor = None;
            cfg.gpu_max_anchor = None;
        }
    }
}

/// GPU fan speed range: from capabilities, else the board profile, else the
/// CPU fan's range.
fn gpu_speed_bounds(caps: Option<&BoardCapabilities>, board: &BoardProfile) -> (u8, u8) {
    caps.and_then(|c| c.gpu_speed_range)
        .or_else(|| board.gpu_fan.as_ref().map(|g| (g.min_speed, g.max_speed)))
        .unwrap_or((board.min_speed, board.max_speed))
}

fn curve_speed_at_temp(c: &FanCurve, temp: u8) -> u8 {
    let mut band = 0usize;
    for (i, &t) in c.up_thresholds.iter().enumerate() {
        if temp >= t {
            band = i + 1;
        }
    }
    c.speeds[band]
}

#[allow(clippy::too_many_arguments)]
fn draw_curve_plot(
    ui: &mut egui::Ui,
    p: &ThemePalette,
    quiet: &FanCurve,
    max: &FanCurve,
    blended: &FanCurve,
    max_speed: u8,
    marker_temp: Option<u8>,
    marker_label: &'static str,
) {
    let desired = egui::vec2(ui.available_width().max(320.0), 210.0);
    let (rect, response) = ui.allocate_exact_size(desired, egui::Sense::hover());
    let painter = ui.painter_at(rect);

    painter.rect_filled(rect, 6.0, p.well);
    painter.rect_stroke(
        rect,
        6.0,
        egui::Stroke::new(1.0_f32, p.border),
        egui::StrokeKind::Outside,
    );

    let plot_left = rect.left() + 38.0;
    let plot_right = rect.right() - 14.0;
    let plot_top = rect.top() + 20.0;
    let plot_bottom = rect.bottom() - 24.0;
    let plot_w = (plot_right - plot_left).max(1.0);
    let plot_h = (plot_bottom - plot_top).max(1.0);

    let to_screen = |temp: f32, speed: f32| -> egui::Pos2 {
        let x_norm = ((temp - 30.0) / 70.0).clamp(0.0, 1.0);
        let y_norm = (speed / max_speed.max(1) as f32).clamp(0.0, 1.0);
        egui::pos2(plot_left + x_norm * plot_w, plot_bottom - y_norm * plot_h)
    };

    for temp in [30u8, 40, 50, 60, 70, 80, 90, 100] {
        let x = to_screen(temp as f32, 0.0).x;
        painter.line_segment(
            [egui::pos2(x, plot_top), egui::pos2(x, plot_bottom)],
            egui::Stroke::new(1.0_f32, p.grid),
        );
        let lbl = if temp == 100 {
            "100°C".to_owned()
        } else {
            format!("{temp}°")
        };
        painter.text(
            egui::pos2(x, plot_bottom + 11.0),
            egui::Align2::CENTER_CENTER,
            lbl,
            egui::FontId::proportional(10.5),
            p.text_muted,
        );
    }
    for pct in [0u8, 25, 50, 75, 100] {
        let speed_val = (pct as f32 / 100.0) * max_speed as f32;
        let y = to_screen(30.0, speed_val).y;
        painter.line_segment(
            [egui::pos2(plot_left, y), egui::pos2(plot_right, y)],
            egui::Stroke::new(1.0_f32, p.grid),
        );
        painter.text(
            egui::pos2(plot_left - 6.0, y),
            egui::Align2::RIGHT_CENTER,
            format!("{pct}%"),
            egui::FontId::proportional(10.5),
            p.text_muted,
        );
    }

    let curve_points = |c: &FanCurve| -> Vec<egui::Pos2> {
        let mut pts = Vec::with_capacity(8);
        pts.push(to_screen(30.0, c.speeds[0] as f32));
        for i in 0..6 {
            let t = c.up_thresholds[i] as f32;
            pts.push(to_screen(t, c.speeds[i] as f32));
            pts.push(to_screen(t, c.speeds[i + 1] as f32));
        }
        pts.push(to_screen(100.0, c.speeds[6] as f32));
        pts
    };

    painter.add(egui::Shape::line(
        curve_points(quiet),
        egui::Stroke::new(1.5_f32, COL_QUIET),
    ));
    painter.add(egui::Shape::line(
        curve_points(max),
        egui::Stroke::new(1.5_f32, COL_UNCAPPED),
    ));
    painter.add(egui::Shape::line(
        curve_points(blended),
        egui::Stroke::new(2.2_f32, COL_BALANCED),
    ));

    if let Some(t) = marker_temp {
        let x = to_screen(t as f32, 0.0).x;
        painter.line_segment(
            [egui::pos2(x, plot_top), egui::pos2(x, plot_bottom)],
            egui::Stroke::new(1.2_f32, COL_BOOST),
        );
        let spd = curve_speed_at_temp(blended, t);
        let dot = to_screen(t as f32, spd as f32);
        painter.circle_filled(dot, 4.5, COL_BOOST);
        painter.circle_stroke(dot, 6.5, egui::Stroke::new(1.2_f32, p.text_primary));
    }

    if let Some(pos) = response.hover_pos() {
        if pos.x >= plot_left && pos.x <= plot_right && pos.y >= plot_top && pos.y <= plot_bottom {
            let hover_t = (30.0 + ((pos.x - plot_left) / plot_w) * 70.0)
                .round()
                .clamp(30.0, 100.0) as u8;
            let hx = to_screen(hover_t as f32, 0.0).x;
            painter.line_segment(
                [egui::pos2(hx, plot_top), egui::pos2(hx, plot_bottom)],
                egui::Stroke::new(1.0_f32, p.text_muted),
            );
            let q_s = curve_speed_at_temp(quiet, hover_t);
            let b_s = curve_speed_at_temp(blended, hover_t);
            let m_s = curve_speed_at_temp(max, hover_t);
            let readout = format!("{hover_t}°C • Quiet {q_s} • Preview {b_s} • Max {m_s}");
            let galley =
                painter.layout_no_wrap(readout, egui::FontId::proportional(10.5), p.text_primary);
            let pill_rect = egui::Rect::from_min_size(
                egui::pos2(plot_left + 6.0, plot_top + 4.0),
                galley.size() + egui::vec2(10.0, 6.0),
            );
            painter.rect_filled(pill_rect, 4.0, p.card);
            painter.rect_stroke(
                pill_rect,
                4.0,
                egui::Stroke::new(1.0_f32, p.border),
                egui::StrokeKind::Outside,
            );
            painter.galley(pill_rect.min + egui::vec2(5.0, 3.0), galley, p.text_primary);
        }
    }

    let legend = [
        ("Quiet", COL_QUIET),
        ("Max", COL_UNCAPPED),
        ("Preview", COL_BALANCED),
        (marker_label, COL_BOOST),
    ];
    let mut rx = plot_right;
    for (name, col) in legend.iter().rev() {
        let galley = painter.layout_no_wrap(
            (*name).to_owned(),
            egui::FontId::proportional(10.5),
            p.text_muted,
        );
        let text_w = galley.size().x;
        let text_left = rx - text_w;
        painter.galley(
            egui::pos2(text_left, rect.top() + 10.0 - galley.size().y * 0.5),
            galley,
            p.text_muted,
        );
        let dot_x = text_left - 6.0;
        painter.circle_filled(egui::pos2(dot_x, rect.top() + 10.0), 3.5, *col);
        rx = dot_x - 14.0;
    }
}

fn os_boost_label(b: u8) -> &'static str {
    match b {
        0 => "Off",
        1 => "Enabled",
        2 => "Aggressive",
        3 => "Eff. Enabled",
        4 => "Eff. Aggressive",
        5 => "Aggr. Guar.",
        6 => "Eff. Aggr. Guar.",
        _ => "Custom",
    }
}

/// Numbered `PERFBOOSTMODE` label for the Boost Mode dropdown (non-autonomous / unknown).
fn os_boost_numbered_label(b: u8) -> &'static str {
    match b {
        0 => "0: Off",
        1 => "1: Enabled",
        2 => "2: Aggressive",
        3 => "3: Eff. Enabled",
        4 => "4: Eff. Aggressive",
        5 => "5: Aggr. Guar.",
        6 => "6: Eff. Aggr. Guar.",
        _ => "Custom",
    }
}

/// Boost Mode label under Autonomous CPPC, where `PERFBOOSTMODE` `1..=4` all act as
/// "Boost On". Stored `2..=4` values are shown verbatim so they stay visible and intact.
fn os_boost_autonomous_label(b: u8) -> String {
    match b {
        0 => "0: Off".to_owned(),
        1 => "1: On".to_owned(),
        2..=4 => format!("On (stored: {b} {})", os_boost_label(b)),
        _ => os_boost_numbered_label(b).to_owned(),
    }
}

/// Boost Mode dropdown choices: under Autonomous CPPC only the distinct behaviours
/// (`0` Off, `1` On, `5`/`6` at-guaranteed variants); otherwise all of `0..=6`.
fn os_boost_dropdown_options(autonomous: Option<bool>) -> &'static [u8] {
    if autonomous == Some(true) {
        &[0, 1, 5, 6]
    } else {
        &[0, 1, 2, 3, 4, 5, 6]
    }
}

/// Selected text for the Boost Mode dropdown given the live autonomous mode.
fn os_boost_selected_text(b: u8, autonomous: Option<bool>) -> String {
    if autonomous == Some(true) {
        os_boost_autonomous_label(b)
    } else {
        os_boost_numbered_label(b).to_owned()
    }
}

/// Human label for a daemon `os_power_overlay` wire value.
fn os_power_overlay_label(ov: &str) -> &'static str {
    match ov {
        "balanced" => "Balanced",
        "best_power_efficiency" => "Best power efficiency",
        "best_performance" => "Best performance",
        _ => "Custom",
    }
}

/// Amber warning shown when the Windows Settings Power mode overlay is not Balanced.
fn os_power_overlay_warning(ov: Option<&str>) -> Option<String> {
    let ov = ov?;
    (ov != "balanced").then(|| {
        format!(
            "⚠ Windows Power mode is '{}': its overlay can override EPP/Boost/Max CPU writes. \
             Set Settings > System > Power & battery > Power mode to Balanced.",
            os_power_overlay_label(ov)
        )
    })
}

/// Live `PERFAUTONOMOUS` (Autonomous CPPC) status line for Settings -> Advanced.
fn autonomous_status_label(mode: Option<bool>) -> Option<&'static str> {
    match mode {
        Some(true) => Some("Autonomous CPPC: Enabled — boost strength follows EPP"),
        Some(false) => {
            Some("Autonomous CPPC: Disabled (PERFEPP ignored; Boost Enabled vs Aggressive active)")
        }
        None => None,
    }
}

fn format_os_power(t: &TelemetrySnapshot) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    match (t.os_epp_percent, t.os_boost_mode) {
        (Some(epp), Some(b)) => parts.push(format!("EPP {epp}% • Boost: {}", os_boost_label(b))),
        (Some(epp), None) => parts.push(format!("EPP {epp}%")),
        (None, Some(b)) => parts.push(format!("Boost: {}", os_boost_label(b))),
        (None, None) => {}
    }
    if let Some(pct) = t.os_max_cpu_pct {
        parts.push(format!("Max CPU {pct}%"));
    }
    if let Some(ov) = t.os_power_overlay.as_deref() {
        parts.push(format!("Overlay: {}", os_power_overlay_label(ov)));
    }
    (!parts.is_empty()).then(|| parts.join(" • "))
}

fn format_battery_health(t: &TelemetrySnapshot) -> Option<String> {
    let pct = t.battery_health_pct?;
    let mut s = format!("Health {pct:.0}%");
    if let (Some(full), Some(design)) = (t.battery_full_capacity_mwh, t.battery_design_capacity_mwh)
    {
        s.push_str(&format!(
            " ({:.1} / {:.1} Wh",
            f64::from(full) / 1000.0,
            f64::from(design) / 1000.0
        ));
        if let Some(cycles) = t.battery_cycle_count {
            s.push_str(&format!(", {cycles} cycles"));
        }
        s.push(')');
    } else if let Some(cycles) = t.battery_cycle_count {
        s.push_str(&format!(" ({cycles} cycles)"));
    }
    Some(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use msi_ec_protocol::{FanMode, PresenceState, TelemetrySnapshot};

    fn sample_status(auto_mode_enabled: bool, noise_budget: NoiseBudget) -> StatusSnapshot {
        StatusSnapshot {
            telemetry: TelemetrySnapshot {
                firmware: "14C4EMS1.116".to_owned(),
                cpu_temp_c: 58,
                fan_pct: 32,
                fan_rpm: 2420,
                shift_mode: ShiftMode::Balanced,
                fan_mode: FanMode::Advanced,
                cooler_boost: false,
                ac_online: true,
                battery_pct: 80,
                charge_rate_mw: 0,
                cpu_util_pct: 12.0,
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
            auto_mode_enabled,
            noise_budget,
            presence: PresenceState::Active,
            blend_t: 0.18,
            active_override_remaining_secs: None,
            reason: "test".to_owned(),
            last_receipt: None,
            top_up_active: false,
            top_up_revert_pct: None,
            top_up_target_pct: None,
            state_warning: None,
            trial: None,
            onboarding: None,
        }
    }

    fn summary(phase: OnboardingPhase, write_checks_ok: Option<bool>) -> OnboardingSummary {
        OnboardingSummary {
            phase,
            probe_id: Some("probe-1".into()),
            firmware: "16V5EMS1.107".into(),
            board_id: "MS-16V5".into(),
            fan_count: 2,
            write_checks_ok,
            detected_rpm_formula: Some(RpmFormulaWire::PeriodDivisor),
            ambiguous_rpm: false,
            cpu_raw_before: Some(239),
            cpu_raw_during: Some(120),
            last_revert_reason: None,
            draft_path: None,
            optional_candidates: None,
        }
    }

    #[test]
    fn wizard_step_follows_onboarding_phase() {
        assert_eq!(wizard_step_for(None), WizardStep::IdentifyProbe);
        let progression = [
            (OnboardingPhase::Standby, None, WizardStep::IdentifyProbe),
            (OnboardingPhase::Probed, None, WizardStep::Verify),
            (OnboardingPhase::Verified, Some(true), WizardStep::SafeTrial),
            (OnboardingPhase::Trial, Some(true), WizardStep::SafeTrial),
            (
                OnboardingPhase::DraftActive,
                Some(true),
                WizardStep::ExportCalibrate,
            ),
        ];
        let mut last = WizardStep::IdentifyProbe;
        for (phase, ok, want) in progression {
            let step = wizard_step_for(Some(&summary(phase, ok)));
            assert_eq!(step, want, "{phase:?}");
            assert!(step >= last, "steps never go backwards");
            last = step;
        }
        // Failed write checks keep the wizard on Verify to show the failure.
        assert_eq!(
            wizard_step_for(Some(&summary(OnboardingPhase::Verified, Some(false)))),
            WizardStep::Verify
        );
        assert_eq!(WizardStep::ALL.map(WizardStep::number), [1, 2, 3, 4]);
    }

    #[test]
    fn rpm_formula_preview_decodes_both_formulas() {
        assert_eq!(rpm_formula_preview(0), (None, 0));
        assert_eq!(rpm_formula_preview(239), (Some(2000), 239));
        assert_eq!(rpm_formula_preview(120), (Some(3983), 120));
        assert_eq!(rpm_formula_preview(u16::MAX), (Some(7), 65535));
        assert_eq!(
            formula_cli_arg(RpmFormulaWire::PeriodDivisor),
            "period-divisor"
        );
        assert_eq!(
            formula_cli_arg(RpmFormulaWire::LinearFactor),
            "linear-factor"
        );
    }

    #[test]
    fn trial_commit_gate() {
        let d = u64::from(WIZARD_TRIAL_SECS);
        assert!(!trial_commit_allowed(Some(true), d, d), "just started");
        assert!(!trial_commit_allowed(Some(true), d - 14, d));
        assert!(trial_commit_allowed(Some(true), d - 15, d));
        assert!(trial_commit_allowed(Some(true), 0, d));
        assert!(
            !trial_commit_allowed(Some(false), 0, d),
            "write checks failed"
        );
        assert!(!trial_commit_allowed(None, 0, d), "unverified");
    }

    #[test]
    fn issue_url_and_countdown() {
        let url = onboarding_issue_url("MS-16V5", "16V5EMS1.107");
        assert!(url.starts_with("https://github.com/"));
        assert!(url.contains("template=board-probe.yml"));
        assert!(url.contains("MS-16V5") && !url.contains(' '));
        assert!(url.len() < 200);
        assert_eq!(format_countdown(180), "3:00");
        assert_eq!(format_countdown(65), "1:05");
    }

    #[test]
    fn visual_state_standby_when_only_standby_known() {
        let mut s = SharedState {
            pipe_name: "x".into(),
            latest_status: None,
            last_standby: None,
            last_error: None,
            last_error_is_busy: false,
            last_action_msg: None,
            rules: TrayRulesConfig::default(),
            last_session: SessionContext::default(),
            last_hint: None,
            quitting: false,
            hwnd: None,
            egui_ctx: None,
            capabilities: None,
            daemon_protocol_version: None,
        };
        assert_eq!(s.visual_state(), TrayVisualState::Disconnected);
        s.last_standby = Some(StandbyStatus {
            reason: msi_ec_protocol::StandbyReason::UnsupportedBoard,
            firmware: "16V5EMS1.107".into(),
            smbios_model: "Stealth 16".into(),
            smbios_board_id: "MS-16V5".into(),
            known_prefixes: vec![],
            boards_dir: "boards".into(),
            last_trial_revert_reason: None,
            onboarding: Some(summary(OnboardingPhase::Standby, None)),
        });
        assert_eq!(s.visual_state(), TrayVisualState::Standby);
        assert!(build_tray_icon(s.visual_state()).is_ok());
        s.latest_status = Some(sample_status(true, NoiseBudget::Balanced));
        assert_eq!(s.visual_state(), TrayVisualState::Auto);
    }

    #[test]
    fn slider_stop_maps_budgets_and_auto_as_last() {
        assert_eq!(
            profile_slider_stop(&sample_status(false, NoiseBudget::Quiet)),
            0
        );
        assert_eq!(
            profile_slider_stop(&sample_status(false, NoiseBudget::Balanced)),
            1
        );
        assert_eq!(
            profile_slider_stop(&sample_status(false, NoiseBudget::Uncapped)),
            2
        );
        assert_eq!(
            profile_slider_stop(&sample_status(true, NoiseBudget::Quiet)),
            3
        );
        assert_eq!(
            profile_slider_stop(&sample_status(true, NoiseBudget::Uncapped)),
            3
        );
    }

    #[test]
    fn override_choice_maps_to_expected_durations() {
        assert_eq!(
            OverrideChoice::Indefinite.to_duration(),
            OverrideDuration::Indefinite
        );
        assert_eq!(
            OverrideChoice::Mins30.to_duration(),
            OverrideDuration::ForSecs(1800)
        );
        assert_eq!(
            OverrideChoice::Hour1.to_duration(),
            OverrideDuration::ForSecs(3600)
        );
        assert_eq!(
            OverrideChoice::UntilIdle.to_duration(),
            OverrideDuration::UntilIdle
        );
    }

    #[test]
    fn format_watts_and_perf_mode_label_work() {
        assert_eq!(format_watts(0), "0.0 W");
        assert_eq!(format_watts(18_400), "+18.4 W");
        assert_eq!(format_watts(-9_200), "-9.2 W");
        assert_eq!(perf_mode_label(ShiftMode::MaxBattery), "Battery Saver");
        assert_eq!(perf_mode_label(ShiftMode::HighPerformance), "Performance");
    }

    fn caps(charge: Option<(u8, u8)>, kbd: Option<u8>, fn_swap: bool) -> BoardCapabilities {
        BoardCapabilities {
            board_id: "MS-TEST".to_owned(),
            model: "Test".to_owned(),
            firmware: "TESTEMS1.000".to_owned(),
            fan_count: 1,
            min_speed: 0,
            max_speed: 150,
            has_gpu_fan: false,
            gpu_curve_writable: false,
            charge_limit_range: charge,
            keyboard_backlight_max: kbd,
            has_fn_swap: fn_swap,
            has_webcam: false,
            has_usb_share: false,
            gpu_speed_range: None,
        }
    }

    #[test]
    fn capability_gates_default_to_legacy_when_unknown() {
        assert_eq!(charge_limit_range(None), Some((50, 100)));
        assert_eq!(keyboard_backlight_max(None), Some(3));
        assert!(fn_swap_supported(None));

        let c = caps(Some((40, 80)), Some(2), false);
        assert_eq!(charge_limit_range(Some(&c)), Some((40, 80)));
        assert_eq!(keyboard_backlight_max(Some(&c)), Some(2));
        assert!(!fn_swap_supported(Some(&c)));

        let bare = caps(None, None, false);
        assert_eq!(charge_limit_range(Some(&bare)), None);
        assert_eq!(keyboard_backlight_max(Some(&bare)), None);
    }

    fn dual_caps(writable: bool) -> BoardCapabilities {
        BoardCapabilities {
            fan_count: 2,
            has_gpu_fan: true,
            gpu_curve_writable: writable,
            gpu_speed_range: Some((0, 120)),
            ..caps(Some((50, 100)), Some(3), true)
        }
    }

    #[test]
    fn gpu_ui_only_on_dual_fan_boards() {
        let single = caps(Some((50, 100)), Some(3), true);
        let st = sample_status(true, NoiseBudget::Balanced);
        assert!(!has_gpu_ui(None, None));
        assert!(!has_gpu_ui(Some(&single), Some(&st)));
        assert!(!has_gpu_ui(None, Some(&st)));

        // Capabilities alone are enough (e.g. dGPU asleep, no telemetry yet).
        assert!(has_gpu_ui(Some(&dual_caps(false)), None));

        // Telemetry alone is enough (pre-v2 daemon without capabilities).
        let mut gpu_st = sample_status(true, NoiseBudget::Balanced);
        gpu_st.telemetry.gpu_fan_rpm = Some(2950);
        assert!(has_gpu_ui(None, Some(&gpu_st)));
        let mut temp_only = sample_status(true, NoiseBudget::Balanced);
        temp_only.telemetry.gpu_temp_c = Some(54);
        assert!(has_gpu_ui(Some(&single), Some(&temp_only)));
    }

    #[test]
    fn gpu_curve_editor_requires_writable_gpu_curve() {
        assert!(!has_gpu_curve_editor(None));
        assert!(!has_gpu_curve_editor(Some(&caps(None, None, false))));
        assert!(!has_gpu_curve_editor(Some(&dual_caps(false))));
        assert!(has_gpu_curve_editor(Some(&dual_caps(true))));
        // Inconsistent caps (writable without a GPU fan) stay disabled.
        let mut odd = caps(None, None, false);
        odd.gpu_curve_writable = true;
        assert!(!has_gpu_curve_editor(Some(&odd)));
    }

    #[test]
    fn gpu_temp_formatting() {
        assert_eq!(format_gpu_temp(Some(62)), "62°C");
        assert_eq!(format_gpu_temp(Some(0)), "0°C");
        assert_eq!(format_gpu_temp(None), "Asleep");
    }

    #[test]
    fn gpu_anchors_fall_back_to_cpu_and_restore_clears_them() {
        let mut cfg = DaemonConfig::default();
        assert_eq!(
            anchor_for(&cfg, FanTarget::Gpu, CurveTarget::QuietAnchor),
            cfg.quiet_anchor
        );
        assert_eq!(
            anchor_for(&cfg, FanTarget::Gpu, CurveTarget::MaxAnchor),
            cfg.max_anchor
        );

        // First GPU edit materializes the override from the effective curve.
        let mut g = anchor_for(&cfg, FanTarget::Gpu, CurveTarget::MaxAnchor);
        g.speeds[6] = g.speeds[6].saturating_sub(10);
        set_anchor(&mut cfg, FanTarget::Gpu, CurveTarget::MaxAnchor, g);
        assert_eq!(cfg.gpu_max_anchor, Some(g));
        assert_eq!(cfg.gpu_quiet_anchor, None);
        assert_eq!(cfg.max_anchor, DaemonConfig::default().max_anchor);
        assert_eq!(anchor_for(&cfg, FanTarget::Gpu, CurveTarget::MaxAnchor), g);

        // CPU edits never touch the GPU overrides.
        let mut c = cfg.quiet_anchor;
        c.speeds[0] = c.speeds[0].saturating_add(1);
        set_anchor(&mut cfg, FanTarget::Cpu, CurveTarget::QuietAnchor, c);
        assert_eq!(cfg.quiet_anchor, c);
        assert_eq!(cfg.gpu_max_anchor, Some(g));

        restore_default_anchors(&mut cfg, FanTarget::Gpu);
        assert_eq!(cfg.gpu_quiet_anchor, None);
        assert_eq!(cfg.gpu_max_anchor, None);
        assert_eq!(cfg.quiet_anchor, c, "GPU restore leaves CPU curves alone");

        restore_default_anchors(&mut cfg, FanTarget::Cpu);
        assert_eq!(cfg, DaemonConfig::default());
    }

    #[test]
    fn gpu_speed_bounds_prefer_capabilities() {
        let board = BoardProfile::ms_14c4();
        assert_eq!(gpu_speed_bounds(Some(&dual_caps(true)), &board), (0, 120));
        assert_eq!(
            gpu_speed_bounds(None, &board),
            board
                .gpu_fan
                .as_ref()
                .map_or((board.min_speed, board.max_speed), |g| (
                    g.min_speed,
                    g.max_speed
                ))
        );
    }

    #[test]
    fn protocol_mismatch_note_only_on_mismatch() {
        assert_eq!(protocol_mismatch_note(None), None);
        assert_eq!(protocol_mismatch_note(Some(WIRE_PROTOCOL_VERSION)), None);
        assert!(protocol_mismatch_note(Some(WIRE_PROTOCOL_VERSION - 1))
            .unwrap()
            .contains("older"));
        assert!(protocol_mismatch_note(Some(WIRE_PROTOCOL_VERSION + 1))
            .unwrap()
            .contains("newer"));
    }

    #[test]
    fn battery_health_formatting() {
        let mut st = sample_status(true, NoiseBudget::Balanced);
        assert_eq!(format_battery_health(&st.telemetry), None);

        st.telemetry.battery_health_pct = Some(74.4);
        st.telemetry.battery_full_capacity_mwh = Some(38_999);
        st.telemetry.battery_design_capacity_mwh = Some(52_440);
        st.telemetry.battery_cycle_count = Some(88);
        assert_eq!(
            format_battery_health(&st.telemetry).as_deref(),
            Some("Health 74% (39.0 / 52.4 Wh, 88 cycles)")
        );

        assert_eq!(format_os_power(&st.telemetry), None);
        st.telemetry.os_epp_percent = Some(50);
        st.telemetry.os_boost_mode = Some(2);
        assert_eq!(
            format_os_power(&st.telemetry).as_deref(),
            Some("EPP 50% • Boost: Aggressive")
        );

        assert_eq!(
            autonomous_status_label(st.telemetry.os_autonomous_mode),
            None
        );
        assert!(autonomous_status_label(Some(true))
            .unwrap()
            .starts_with("Autonomous CPPC: Enabled"));
        assert!(autonomous_status_label(Some(false))
            .unwrap()
            .starts_with("Autonomous CPPC: Disabled"));
    }

    #[test]
    fn os_boost_numbered_labels() {
        let expected = [
            "0: Off",
            "1: Enabled",
            "2: Aggressive",
            "3: Eff. Enabled",
            "4: Eff. Aggressive",
            "5: Aggr. Guar.",
            "6: Eff. Aggr. Guar.",
        ];
        for (b, want) in (0u8..=6).zip(expected) {
            assert_eq!(os_boost_numbered_label(b), want);
        }
        assert_eq!(os_boost_numbered_label(7), "Custom");
        assert_eq!(os_boost_dropdown_options(None), &[0, 1, 2, 3, 4, 5, 6]);
        assert_eq!(
            os_boost_dropdown_options(Some(false)),
            &[0, 1, 2, 3, 4, 5, 6]
        );
    }

    #[test]
    fn os_boost_autonomous_labels_keep_stored_values_visible() {
        assert_eq!(os_boost_autonomous_label(0), "0: Off");
        assert_eq!(os_boost_autonomous_label(1), "1: On");
        assert_eq!(os_boost_autonomous_label(2), "On (stored: 2 Aggressive)");
        assert_eq!(os_boost_autonomous_label(3), "On (stored: 3 Eff. Enabled)");
        assert_eq!(
            os_boost_autonomous_label(4),
            "On (stored: 4 Eff. Aggressive)"
        );
        assert_eq!(os_boost_autonomous_label(5), "5: Aggr. Guar.");
        assert_eq!(os_boost_autonomous_label(6), "6: Eff. Aggr. Guar.");
        assert_eq!(os_boost_dropdown_options(Some(true)), &[0, 1, 5, 6]);
        // Selected-text helper switches on autonomous mode.
        assert_eq!(
            os_boost_selected_text(2, Some(true)),
            "On (stored: 2 Aggressive)"
        );
        assert_eq!(os_boost_selected_text(2, Some(false)), "2: Aggressive");
        assert_eq!(os_boost_selected_text(2, None), "2: Aggressive");
        assert!(autonomous_status_label(Some(true))
            .unwrap()
            .contains("boost strength follows EPP"));
    }

    #[test]
    fn os_power_overlay_label_formatting() {
        assert_eq!(os_power_overlay_label("balanced"), "Balanced");
        assert_eq!(
            os_power_overlay_label("best_power_efficiency"),
            "Best power efficiency"
        );
        assert_eq!(
            os_power_overlay_label("best_performance"),
            "Best performance"
        );
        assert_eq!(os_power_overlay_label("custom"), "Custom");
        assert_eq!(os_power_overlay_warning(None), None);
        assert_eq!(os_power_overlay_warning(Some("balanced")), None);
        let w = os_power_overlay_warning(Some("best_performance")).unwrap();
        assert!(
            w.contains("Best performance") && w.contains("Balanced"),
            "{w}"
        );

        let mut st = sample_status(true, NoiseBudget::Balanced);
        st.telemetry.os_epp_percent = Some(50);
        st.telemetry.os_boost_mode = Some(2);
        st.telemetry.os_max_cpu_pct = Some(80);
        st.telemetry.os_power_overlay = Some("best_power_efficiency".into());
        assert_eq!(
            format_os_power(&st.telemetry).as_deref(),
            Some("EPP 50% • Boost: Aggressive • Max CPU 80% • Overlay: Best power efficiency")
        );
    }

    #[test]
    fn dashboard_wizard_hides_after_draft_dismissal_but_stays_for_trial() {
        assert!(!should_show_dashboard_wizard(false, false, false));
        assert!(should_show_dashboard_wizard(true, false, true));
        assert!(should_show_dashboard_wizard(false, true, false));
        assert!(!should_show_dashboard_wizard(false, true, true));
    }

    #[test]
    fn sparkline_history_caps_at_60_samples() {
        let mut hist = VecDeque::new();
        let now = Instant::now();
        for i in 0..75u16 {
            push_telemetry_sample(
                &mut hist,
                TelemetrySample {
                    cpu_temp_c: 40 + (i % 40) as u8,
                    fan_rpm: 1500 + i * 10,
                    gpu_temp_c: Some(50),
                    recorded_at: now,
                },
            );
        }
        assert_eq!(hist.len(), 60);
        // Oldest 15 samples (0..15) should be evicted; first remaining is i=15.
        assert_eq!(hist.front().unwrap().fan_rpm, 1500 + 15 * 10);
        assert_eq!(hist.back().unwrap().fan_rpm, 1500 + 74 * 10);
    }

    #[test]
    fn sample_age_and_hover_index_helpers() {
        assert_eq!(format_sample_age(0), "Now");
        assert_eq!(format_sample_age(14), "-14s");
        assert_eq!(format_sample_age(65), "-1m 05s");

        assert_eq!(sparkline_hover_index(10.0, 0.0, 100.0, 1), None);
        assert_eq!(sparkline_hover_index(0.0, 0.0, 100.0, 11), Some(0));
        assert_eq!(sparkline_hover_index(50.0, 0.0, 100.0, 11), Some(5));
        assert_eq!(sparkline_hover_index(100.0, 0.0, 100.0, 11), Some(10));
    }

    #[test]
    fn standby_footer_and_tray_tooltip_helpers() {
        let sb = StandbyStatus {
            reason: msi_ec_protocol::StandbyReason::UnsupportedBoard,
            firmware: "16V5EMS1.107".into(),
            smbios_model: "Stealth 16".into(),
            smbios_board_id: "MS-16V5".into(),
            known_prefixes: vec![],
            boards_dir: "boards".into(),
            last_trial_revert_reason: None,
            onboarding: None,
        };
        assert_eq!(
            footer_connection_text(None, None, false),
            "Service not connected"
        );
        assert_eq!(
            footer_connection_text(None, Some(&sb), false),
            "Connected to Oxide EC service • Standby Mode (read-only)"
        );
        let st = sample_status(true, NoiseBudget::Balanced);
        assert!(footer_connection_text(Some(&st), None, false).contains("Balanced"));

        let (tip, menu) = tray_status_strings(None, Some(&sb), false);
        assert_eq!(tip, "Oxide EC: Standby — Click to open Guided Onboarding");
        assert!(menu.contains("16V5EMS1.107"));
    }

    #[test]
    fn busy_and_disconnected_strings_differ() {
        // Busy pipe: alive but slow, never "not connected" / "disconnected".
        assert_eq!(
            footer_connection_text(None, None, true),
            "Service busy — retrying..."
        );
        let (tip, menu) = tray_status_strings(None, None, true);
        assert_eq!(tip, "Oxide EC: Service busy — retrying...");
        assert_eq!(menu, tip);
        let (title, detail) = disconnected_banner_text(Some("pipe stayed busy"), true);
        assert_eq!(title, SERVICE_BUSY_TEXT);
        assert!(!detail.contains("Start the"), "{detail}");

        // Really down.
        let (tip, menu) = tray_status_strings(None, None, false);
        assert_eq!(tip, "Oxide EC: disconnected");
        assert_eq!(menu, tip);
        let (title, detail) = disconnected_banner_text(Some("daemon is not running"), false);
        assert_eq!(title, "Service not running");
        assert_eq!(detail, "daemon is not running");
        let (_, detail) = disconnected_banner_text(None, false);
        assert!(detail.starts_with("Start the msi-oxide-ec Windows service"));

        // A live status always wins over a stale busy flag.
        let st = sample_status(true, NoiseBudget::Balanced);
        assert!(footer_connection_text(Some(&st), None, true).starts_with("Connected"));
        assert!(tray_status_strings(Some(&st), None, true)
            .0
            .starts_with("Oxide EC: Auto"));

        // `connection_busy` needs both an error and the busy flag.
        let mut s = SharedState {
            pipe_name: "x".into(),
            latest_status: None,
            last_standby: None,
            last_error: None,
            last_error_is_busy: true,
            last_action_msg: None,
            rules: TrayRulesConfig::default(),
            last_session: SessionContext::default(),
            last_hint: None,
            quitting: false,
            hwnd: None,
            egui_ctx: None,
            capabilities: None,
            daemon_protocol_version: None,
        };
        assert!(!s.connection_busy());
        s.last_error = Some("busy".into());
        assert!(s.connection_busy());
        s.last_error_is_busy = false;
        assert!(!s.connection_busy());
    }

    #[test]
    fn cpu_clock_and_throttle_helpers() {
        let mut st = sample_status(true, NoiseBudget::Balanced);
        st.telemetry.cpu_util_pct = 23.4;
        assert!(!cpu_load_line(&st.telemetry).contains("GHz"));
        assert!(cpu_throttle_banner(&st).is_none());

        assert_eq!(format_cpu_clock(1_470), "1.47 GHz");
        assert_eq!(format_cpu_clock(200), "0.20 GHz");
        st.telemetry.cpu_freq_mhz = Some(1_470);
        let line = cpu_load_line(&st.telemetry);
        assert!(line.starts_with("Load 23% • 1.47 GHz • Mode: "), "{line}");

        st.telemetry.cpu_freq_mhz = Some(200);
        st.telemetry.cpu_throttled = true;
        st.reason = "budget=balanced".into();
        let banner = cpu_throttle_banner(&st).unwrap();
        assert!(banner.contains("(0.20 GHz)"), "{banner}");
        for needle in [
            "DPTF",
            "BD PROCHOT",
            "Open the lid",
            "Performance Mode",
            "replug AC",
        ] {
            assert!(banner.contains(needle), "missing {needle:?}: {banner}");
        }
        assert!(!banner.contains("Recovery cooling"), "{banner}");

        // The daemon's recovery cooling is engaged.
        st.reason = "budget=balanced; hw throttle: recovery cooling".into();
        let banner = cpu_throttle_banner(&st).unwrap();
        assert!(banner.contains("Recovery cooling active"), "{banner}");
        assert!(banner.contains("Shift capped"), "{banner}");
        assert!(
            banner.contains("turbo off when OS power sync is on"),
            "{banner}"
        );
        assert!(!banner.contains("max fans, turbo off)"), "{banner}");
        assert!(banner.contains("Open the lid"), "{banner}");
        st.reason = "budget=balanced; hw throttle cooldown: holding cooling".into();
        assert!(cpu_throttle_banner(&st)
            .unwrap()
            .contains("Recovery cooling active"));

        st.telemetry.cpu_freq_mhz = None;
        assert!(cpu_throttle_banner(&st)
            .unwrap()
            .starts_with("CPU hardware-throttled:"));
    }

    #[test]
    fn restore_policy_defaults_preserves_custom_curves() {
        let mut cfg = DaemonConfig::default();
        cfg.quiet_anchor.speeds[0] = 22;
        cfg.max_anchor.speeds[6] = 95;
        cfg.gpu_quiet_anchor = Some(cfg.quiet_anchor);
        cfg.gpu_max_anchor = Some(cfg.max_anchor);
        cfg.quiet_max_rpm = 4200;
        cfg.away_boost_enabled = false;
        cfg.throttle_recovery_enabled = false;
        cfg.clamshell_cool_bias = 0.0;

        let expected_q = cfg.quiet_anchor;
        let expected_m = cfg.max_anchor;
        let expected_gq = cfg.gpu_quiet_anchor;
        let expected_gm = cfg.gpu_max_anchor;

        restore_policy_defaults_preserving_curves(&mut cfg);
        assert_eq!(cfg.quiet_anchor, expected_q);
        assert_eq!(cfg.max_anchor, expected_m);
        assert_eq!(cfg.gpu_quiet_anchor, expected_gq);
        assert_eq!(cfg.gpu_max_anchor, expected_gm);
        assert_eq!(cfg.quiet_max_rpm, DaemonConfig::default().quiet_max_rpm);
        assert_eq!(
            cfg.away_boost_enabled,
            DaemonConfig::default().away_boost_enabled
        );
        // New safety defaults come back on: recovery on, 50% clamshell floor.
        assert!(cfg.throttle_recovery_enabled);
        assert_eq!(cfg.clamshell_cool_bias, 0.50);
    }

    #[test]
    fn effective_board_profile_uses_capabilities_when_present() {
        let c = caps(Some((50, 100)), Some(3), true);
        let b = effective_board_profile(Some(&c));
        assert_eq!(b.board_id, "MS-TEST");
        assert_eq!(b.min_speed, 0);
        assert_eq!(b.max_speed, 150);

        let fallback = effective_board_profile(None);
        assert_eq!(fallback.board_id, BoardProfile::ms_14c4().board_id);
    }

    #[test]
    fn human_readable_labels_do_not_expose_debug_names() {
        assert_eq!(budget_label(NoiseBudget::Quiet), "Quiet");
        assert_eq!(fan_mode_label(FanMode::Advanced), "Advanced");
        assert_eq!(presence_label(PresenceState::IdlePresent), "Idle");
        assert_eq!(presence_label(PresenceState::BagGuard), "Bag Guard");
        assert_eq!(
            rpm_formula_label(RpmFormulaWire::PeriodDivisor),
            "Period Divisor"
        );
    }
}
