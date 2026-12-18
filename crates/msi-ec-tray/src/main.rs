//! `msi-ec-tray`: lightweight Windows system tray, egui anchor-curve GUI,
//! and user-session `ContextHint` automation agent.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod icon;
mod pipe_client;
mod rules;
mod sensors;
mod single_instance;
mod startup;
mod ui;

use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clap::Parser;
use msi_ec_protocol::{BoardCapabilities, NoiseBudget, Request, Response, PIPE_NAME};
use tray_icon::TrayIconBuilder;

use crate::icon::{build_tray_icon, TrayVisualState};
use crate::rules::{evaluate_rules, TrayRulesConfig};
use crate::ui::{SharedState, TrayApp, TrayHandles};

#[derive(Debug, Parser)]
#[command(
    name = "msi-ec-tray",
    about = "System tray, GUI & ContextHint agent for msi-oxide-ec"
)]
struct Cli {
    /// Override the daemon Named Pipe path.
    #[arg(long, default_value = PIPE_NAME)]
    pipe: String,

    /// Show the dashboard window on startup (default when `--minimized` is not set).
    #[arg(long)]
    show: bool,

    /// Start hidden in the system tray (e.g., for login / Startup shortcuts).
    #[arg(long)]
    minimized: bool,

    /// Headless non-admin smoke check: Ping + GetStatus over the Named Pipe and exit.
    #[arg(long)]
    check: bool,

    /// Register "Start with Windows" for the current user (HKCU Run key) and exit.
    #[arg(long)]
    enable_startup: bool,

    /// Ask a running tray instance to quit (no-op if none is running) and exit.
    #[arg(long)]
    quit: bool,

    /// Internal: run only the on-demand egui dashboard window (spawned by the tray host).
    #[arg(long, hide = true)]
    dashboard_window: bool,

    /// Internal: anchor the dashboard window relative to the tray pointer.
    #[arg(long, hide = true)]
    from_tray: bool,
}

#[cfg(windows)]
fn attach_parent_console_if_needed() {
    use windows::Win32::System::Console::{
        AttachConsole, GetStdHandle, ATTACH_PARENT_PROCESS, STD_OUTPUT_HANDLE,
    };

    let needs_console = std::env::args().skip(1).any(|a| {
        matches!(
            a.as_str(),
            "--check" | "--enable-startup" | "--quit" | "--help" | "-h" | "--version" | "-V"
        )
    });
    if !needs_console {
        return;
    }

    // SAFETY: Standard Win32 console handle check before attaching to parent console.
    unsafe {
        let missing_stdout = match GetStdHandle(STD_OUTPUT_HANDLE) {
            Ok(h) => h.is_invalid() || h.0.is_null(),
            Err(_) => true,
        };
        if missing_stdout {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

#[cfg(not(windows))]
fn attach_parent_console_if_needed() {}

fn run_headless_check(pipe: &str) -> ExitCode {
    if let Err(e) = pipe_client::call_ok(pipe, &Request::Ping) {
        eprintln!("ping failed: {e}");
        return ExitCode::from(1);
    }
    match pipe_client::call_ok(pipe, &Request::GetStatus) {
        Ok(Response::Status(st)) => {
            println!(
                "msi-ec-tray check ok: cpu={}C fan={}rpm shift={:?} budget={:?} auto={}",
                st.telemetry.cpu_temp_c,
                st.telemetry.fan_rpm,
                st.telemetry.shift_mode,
                st.noise_budget,
                st.auto_mode_enabled
            );
            ExitCode::SUCCESS
        }
        Ok(Response::Standby(sb)) => {
            println!(
                "msi-ec-tray check ok: standby ({:?}) fw={} model={}",
                sb.reason, sb.firmware, sb.smbios_model
            );
            ExitCode::SUCCESS
        }
        Ok(other) => {
            eprintln!("unexpected GetStatus response: {other:?}");
            ExitCode::from(1)
        }
        Err(e) => {
            eprintln!("GetStatus failed: {e}");
            ExitCode::from(1)
        }
    }
}

/// First wire protocol version that implements `get_capabilities`.
const CAPABILITIES_MIN_PROTOCOL: u32 = 2;

/// Pings the daemon for its wire protocol version and, when supported,
/// fetches its [`BoardCapabilities`]. Returns `None` on a transient pipe
/// failure (retry on the next poll); `Some((version, None))` when the daemon
/// is too old or the board reports no capabilities (don't retry until the
/// next reconnect).
fn fetch_daemon_info(pipe: &str) -> Option<(u32, Option<BoardCapabilities>)> {
    let proto = match pipe_client::call_ok(pipe, &Request::Ping) {
        Ok(Response::Pong {
            protocol_version, ..
        }) => protocol_version,
        Ok(_) | Err(_) => return None,
    };
    if proto < CAPABILITIES_MIN_PROTOCOL {
        tracing::info!(
            "daemon speaks protocol v{proto} (< v{CAPABILITIES_MIN_PROTOCOL}); using legacy defaults"
        );
        return Some((proto, None));
    }
    match pipe_client::connect_and_call(
        pipe,
        pipe_client::DEFAULT_BUSY_TIMEOUT,
        &Request::GetCapabilities,
    ) {
        Ok(Response::Capabilities(c)) => Some((proto, Some(c))),
        Ok(other) => {
            tracing::warn!("get_capabilities: unexpected response {other:?}");
            Some((proto, None))
        }
        Err(e) => {
            tracing::warn!("get_capabilities failed: {e}");
            None
        }
    }
}

#[cfg(windows)]
const WM_APP_SYNC_TRAY: u32 = 0x8000 + 1; // WM_APP + 1
#[cfg(windows)]
const WM_APP_OPEN_DASHBOARD: u32 = 0x8000 + 2; // WM_APP + 2
#[cfg(windows)]
const WM_APP_SHOW_MENU: u32 = 0x8000 + 3; // WM_APP + 3

#[cfg(windows)]
fn post_thread_msg(tid: u32, msg: u32) {
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::PostThreadMessageW;
    // SAFETY: `tid` is the tray host's live Win32 UI thread ID with an initialized queue.
    unsafe {
        let _ = PostThreadMessageW(tid, msg, WPARAM(0), LPARAM(0));
    }
}

fn spawn_dashboard_poller(shared: Arc<Mutex<SharedState>>) {
    std::thread::spawn(move || {
        let mut last_hint_eval = Instant::now() - Duration::from_secs(60);
        let mut caps_resolved = false;
        let mut last_caps_key: Option<(bool, bool, bool)> = None;
        let mut consecutive_errors: u8 = 0;
        loop {
            let (pipe, rules, quitting) = {
                let g = shared.lock().unwrap();
                (g.pipe_name.clone(), g.rules.clone(), g.quitting)
            };
            if quitting {
                break;
            }

            let egui_ctx = match pipe_client::call_ok(&pipe, &Request::GetStatus) {
                Ok(Response::Status(st)) => {
                    consecutive_errors = 0;
                    let caps_key = st
                        .onboarding
                        .as_ref()
                        .and_then(|o| o.optional_candidates.as_ref())
                        .map(|c| {
                            (
                                c.charge_limit_enabled,
                                c.keyboard_backlight_enabled,
                                c.fn_swap_enabled,
                            )
                        });
                    let need_caps = (!caps_resolved
                        && shared.lock().unwrap().capabilities.is_none())
                        || caps_key != last_caps_key;
                    let info = if need_caps {
                        fetch_daemon_info(&pipe)
                    } else {
                        None
                    };
                    let mut g = shared.lock().unwrap();
                    g.latest_status = Some(st);
                    g.last_standby = None;
                    g.last_error = None;
                    if let Some((proto, caps)) = info {
                        caps_resolved = true;
                        last_caps_key = caps_key;
                        g.daemon_protocol_version = Some(proto);
                        g.capabilities = caps;
                    }
                    g.egui_ctx.clone()
                }
                Ok(Response::Standby(sb)) => {
                    consecutive_errors = 0;
                    caps_resolved = false;
                    last_caps_key = None;
                    let mut g = shared.lock().unwrap();
                    g.latest_status = None;
                    g.last_standby = Some(sb);
                    g.last_error = None;
                    g.capabilities = None;
                    g.egui_ctx.clone()
                }
                Ok(_) => shared.lock().unwrap().egui_ctx.clone(),
                Err(e) => {
                    consecutive_errors = consecutive_errors.saturating_add(1);
                    caps_resolved = false;
                    last_caps_key = None;
                    let mut g = shared.lock().unwrap();
                    if consecutive_errors >= 2 {
                        g.latest_status = None;
                    }
                    g.last_error = Some(e);
                    g.last_standby = None;
                    g.capabilities = None;
                    g.daemon_protocol_version = None;
                    g.egui_ctx.clone()
                }
            };

            if last_hint_eval.elapsed() >= Duration::from_secs(5) {
                let ctx =
                    sensors::sample_session_context_with(rules.enabled && rules.mic_active_quiet);
                let hint = evaluate_rules(&rules, &ctx);
                let mut g = shared.lock().unwrap();
                g.last_session = ctx;
                g.last_hint = hint;
                last_hint_eval = Instant::now();
            }

            if let Some(ctx) = egui_ctx {
                ctx.request_repaint();
            }

            std::thread::sleep(Duration::from_secs(1));
        }
    });
}

#[cfg(windows)]
fn spawn_tray_host_poller(shared: Arc<Mutex<SharedState>>, ui_tid: u32) {
    std::thread::spawn(move || {
        let mut last_hint_sent = Instant::now() - Duration::from_secs(60);
        let mut last_rules_mtime = TrayRulesConfig::rules_path()
            .and_then(|p| std::fs::metadata(p).ok())
            .and_then(|m| m.modified().ok());
        loop {
            let (pipe, mut rules, quitting) = {
                let g = shared.lock().unwrap();
                (g.pipe_name.clone(), g.rules.clone(), g.quitting)
            };
            if quitting {
                break;
            }

            match pipe_client::call_ok(&pipe, &Request::GetStatus) {
                Ok(Response::Status(st)) => {
                    let mut g = shared.lock().unwrap();
                    g.latest_status = Some(st);
                    g.last_standby = None;
                    g.last_error = None;
                }
                Ok(Response::Standby(sb)) => {
                    let mut g = shared.lock().unwrap();
                    g.latest_status = None;
                    g.last_standby = Some(sb);
                    g.last_error = None;
                }
                Ok(_) => {}
                Err(e) => {
                    let mut g = shared.lock().unwrap();
                    g.last_error = Some(e);
                    g.latest_status = None;
                    g.last_standby = None;
                }
            }
            post_thread_msg(ui_tid, WM_APP_SYNC_TRAY);

            if last_hint_sent.elapsed() >= Duration::from_secs(5) {
                let cur_mtime = TrayRulesConfig::rules_path()
                    .and_then(|p| std::fs::metadata(p).ok())
                    .and_then(|m| m.modified().ok());
                if cur_mtime != last_rules_mtime {
                    rules = TrayRulesConfig::load_or_default();
                    shared.lock().unwrap().rules = rules.clone();
                    last_rules_mtime = cur_mtime;
                }
                let ctx =
                    sensors::sample_session_context_with(rules.enabled && rules.mic_active_quiet);
                let hint = evaluate_rules(&rules, &ctx);
                if let Some(h) = hint {
                    let _ = pipe_client::call_ok(&pipe, &Request::PushContextHint(h));
                }
                last_hint_sent = Instant::now();
            }

            std::thread::sleep(Duration::from_secs(2));
        }
    });
}

// ---------------------------------------------------------------------------
// Onboarding helpers: elevated `msi-ec onboard` steps, export, browser.
// ---------------------------------------------------------------------------

/// `msi-ec.exe` next to this executable, else the bare name (resolved on `PATH`).
fn msi_ec_exe_path() -> std::path::PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("msi-ec.exe")))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| std::path::PathBuf::from("msi-ec.exe"))
}

/// `msi-ec.exe` next to this executable, required to exist. Used for the
/// elevated launch: never resolved via `PATH`, so a planted `msi-ec.exe`
/// earlier on `PATH` cannot be run as admin.
#[cfg(windows)]
fn sibling_msi_ec_exe() -> Result<std::path::PathBuf, String> {
    let exe = std::env::current_exe()
        .map_err(|e| format!("cannot locate msi-ec-tray executable: {e}"))?;
    let dir = exe
        .parent()
        .ok_or_else(|| format!("{} has no parent directory", exe.display()))?;
    let path = dir.join("msi-ec.exe");
    if path.is_file() {
        Ok(path)
    } else {
        Err(format!(
            "msi-ec.exe not found next to msi-ec-tray ({}); reinstall msi-oxide-ec",
            path.display()
        ))
    }
}

/// Quotes one argument for a Windows command line (`CommandLineToArgvW` rules).
fn quote_windows_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
        return arg.to_owned();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                out.extend(std::iter::repeat_n('\\', backslashes));
                out.push(c);
                backslashes = 0;
            }
        }
    }
    out.extend(std::iter::repeat_n('\\', backslashes * 2));
    out.push('"');
    out
}

/// Joins `args` into a Windows command-line parameter string.
fn windows_command_line(args: &[&str]) -> String {
    args.iter()
        .map(|a| quote_windows_arg(a))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(windows)]
fn shell_execute(verb: &str, file: &str, params: Option<&str>) -> Result<(), String> {
    use windows::core::{HSTRING, PCWSTR};
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let verb_w = HSTRING::from(verb);
    let file_w = HSTRING::from(file);
    let params_w = params.map(HSTRING::from);
    // SAFETY: every string is a NUL-terminated HSTRING that outlives the call.
    let h = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(verb_w.as_ptr()),
            PCWSTR(file_w.as_ptr()),
            params_w
                .as_ref()
                .map_or(PCWSTR::null(), |p| PCWSTR(p.as_ptr())),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    // ShellExecuteW returns a value > 32 on success.
    let code = h.0 as isize;
    if code > 32 {
        Ok(())
    } else if code == 5 {
        Err("access denied or the UAC prompt was cancelled".to_owned())
    } else if code == 2 || code == 3 {
        Err(format!("{file} not found"))
    } else {
        Err(format!("ShellExecuteW failed (code {code})"))
    }
}

/// Launches `msi-ec.exe <args>` elevated via the `runas` verb (UAC prompt)
/// in its own console window. Returns once the launch was accepted.
#[cfg(windows)]
pub(crate) fn launch_elevated_onboard(args: &[&str]) -> Result<(), String> {
    let exe = sibling_msi_ec_exe()?;
    let params = windows_command_line(args);
    tracing::info!(exe = %exe.display(), %params, "launching elevated msi-ec");
    shell_execute("runas", &exe.display().to_string(), Some(&params))
}

#[cfg(not(windows))]
pub(crate) fn launch_elevated_onboard(_args: &[&str]) -> Result<(), String> {
    Err("elevated onboarding steps are only supported on Windows".to_owned())
}

/// Opens `url` in the default browser (`ShellExecuteW("open")`).
#[cfg(windows)]
pub(crate) fn open_url_in_browser(url: &str) -> Result<(), String> {
    if !url.starts_with("https://") {
        return Err("refusing to open a non-https URL".to_owned());
    }
    shell_execute("open", url, None)
}

#[cfg(not(windows))]
pub(crate) fn open_url_in_browser(_url: &str) -> Result<(), String> {
    Err("opening a browser is only supported on Windows".to_owned())
}

/// Runs `msi-ec onboard --export-only` (no elevation, no console window) on a
/// worker thread and reports the outcome as a dashboard toast.
pub(crate) fn spawn_export_bundle(shared: Arc<Mutex<SharedState>>, pipe: String) {
    std::thread::spawn(move || {
        let mut cmd = std::process::Command::new(msi_ec_exe_path());
        cmd.args([
            "onboard",
            "--export-only",
            "--non-interactive",
            "--pipe",
            pipe.as_str(),
        ]);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let (msg, is_err) = match cmd.output() {
            Ok(out) if out.status.success() => {
                let stdout = String::from_utf8_lossy(&out.stdout);
                let path = stdout
                    .lines()
                    .find_map(|l| l.trim().strip_prefix("Onboarding bundle written to:"))
                    .map(|p| p.trim().to_owned());
                let text = match path {
                    Some(p) => format!("Export: bundle written to {p}"),
                    None => "Export: onboarding bundle written to the Desktop".to_owned(),
                };
                (text, false)
            }
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr);
                let detail = stderr
                    .lines()
                    .rev()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("unknown error")
                    .trim()
                    .to_owned();
                (format!("Export failed: {detail}"), true)
            }
            Err(e) => (format!("Export failed: cannot run msi-ec.exe ({e})"), true),
        };
        let ctx = {
            let mut g = shared.lock().unwrap();
            g.last_action_msg = Some((msg, is_err));
            g.egui_ctx.clone()
        };
        if let Some(ctx) = ctx {
            ctx.request_repaint();
        }
    });
}

fn execute_tray_action(shared: &Arc<Mutex<SharedState>>, req: Request, label: &str) {
    let pipe = shared.lock().unwrap().pipe_name.clone();
    match pipe_client::call_ok(&pipe, &req) {
        Ok(Response::Applied(_)) | Ok(Response::Verified(_)) => {
            if let Ok(Response::Status(st)) = pipe_client::call_ok(&pipe, &Request::GetStatus) {
                let mut g = shared.lock().unwrap();
                g.latest_status = Some(st);
                g.last_error = None;
            }
        }
        Ok(other) => {
            tracing::warn!("{label}: unexpected response {other:?}");
        }
        Err(e) => {
            tracing::warn!("{label} failed: {e}");
        }
    }
}

/// Computes the initial logical dashboard size `(width, height)`, clamped to fit the work area.
pub fn compute_dashboard_size(work_w_logical: f32, work_h_logical: f32) -> (f32, f32) {
    let w = (work_w_logical - 32.0).clamp(700.0, 820.0);
    let h = (work_h_logical - 48.0).clamp(560.0, 740.0);
    (w, h)
}

/// Computes the physical top-left `(x, y)` for the dashboard window when opened from the tray.
/// `mon` and `work` are `(left, top, right, bottom)` in physical pixels.
pub fn compute_dashboard_anchor_pos(
    cursor_x: i32,
    cursor_y: i32,
    mon: (i32, i32, i32, i32),
    work: (i32, i32, i32, i32),
    win_w_px: i32,
    win_h_px: i32,
) -> (i32, i32) {
    let x = (cursor_x - win_w_px / 2).clamp(work.0 + 8, (work.2 - win_w_px - 8).max(work.0 + 8));
    let mon_mid_y = (mon.1 + mon.3) / 2;
    let y = if cursor_y < mon_mid_y {
        // Top taskbar: open cleanly below the taskbar/pointer.
        work.1 + 8
    } else {
        // Bottom taskbar: open cleanly above the taskbar.
        (work.3 - win_h_px - 8).max(work.1 + 8)
    };
    (x, y)
}

/// Computes `(x, y, align_top, align_right)` for `TrackPopupMenuEx` so the tray menu opens
/// directly below the pointer on a top taskbar and directly above on a bottom taskbar.
pub fn compute_tray_menu_anchor(
    cursor_x: i32,
    cursor_y: i32,
    mon: (i32, i32, i32, i32),
    work: (i32, i32, i32, i32),
) -> (i32, i32, bool, bool) {
    let x = cursor_x.clamp(work.0, work.2);
    let align_right = (work.2 - cursor_x) < 220;
    let mon_mid_y = (mon.1 + mon.3) / 2;
    if cursor_y < mon_mid_y {
        (x, (cursor_y + 4).max(work.1), true, align_right)
    } else {
        (x, (cursor_y - 4).min(work.3), false, align_right)
    }
}

#[cfg(windows)]
#[allow(clippy::type_complexity)]
fn win32_cursor_and_monitor() -> Option<(i32, i32, (i32, i32, i32, i32), (i32, i32, i32, i32), f32)>
{
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

    let mut pt = POINT::default();
    // SAFETY: standard Win32 cursor and monitor queries.
    unsafe {
        if GetCursorPos(&mut pt).is_err() {
            return None;
        }
        let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(hmon, &mut mi).as_bool() {
            return None;
        }
        let mut dpi_x: u32 = 96;
        let mut dpi_y: u32 = 96;
        let scale = if GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).is_ok()
            && dpi_x > 0
        {
            dpi_x as f32 / 96.0
        } else {
            1.0
        };
        let mon = (
            mi.rcMonitor.left,
            mi.rcMonitor.top,
            mi.rcMonitor.right,
            mi.rcMonitor.bottom,
        );
        let work = (
            mi.rcWork.left,
            mi.rcWork.top,
            mi.rcWork.right,
            mi.rcWork.bottom,
        );
        Some((pt.x, pt.y, mon, work, scale))
    }
}

#[cfg(windows)]
fn spawn_tray_event_threads(ui_tid: u32) {
    std::thread::spawn(move || {
        for ev in tray_icon::TrayIconEvent::receiver().iter() {
            match ev {
                tray_icon::TrayIconEvent::DoubleClick {
                    button: tray_icon::MouseButton::Left,
                    ..
                }
                | tray_icon::TrayIconEvent::Click {
                    button: tray_icon::MouseButton::Left,
                    button_state: tray_icon::MouseButtonState::Up,
                    ..
                } => {
                    post_thread_msg(ui_tid, WM_APP_OPEN_DASHBOARD);
                }
                tray_icon::TrayIconEvent::Click {
                    button: tray_icon::MouseButton::Right,
                    button_state: tray_icon::MouseButtonState::Up,
                    ..
                } => {
                    post_thread_msg(ui_tid, WM_APP_SHOW_MENU);
                }
                _ => {}
            }
        }
    });
}

fn build_tray_handles() -> Result<TrayHandles, String> {
    let icon = build_tray_icon(TrayVisualState::Disconnected)?;
    let tray_icon = TrayIconBuilder::new()
        .with_menu_on_left_click(false)
        .with_tooltip("Oxide EC: connecting...")
        .with_icon(icon)
        .build()
        .map_err(|e| format!("failed to create tray icon: {e}"))?;

    Ok(TrayHandles {
        tray_icon,
        last_tooltip: "Oxide EC: connecting...".to_owned(),
        last_menu_status: "Oxide EC: connecting...".to_owned(),
        last_cooler_boost_on: false,
        last_visual_state: TrayVisualState::Disconnected,
    })
}

#[cfg(windows)]
const MENU_CMD_OPEN: u32 = 1;
#[cfg(windows)]
const MENU_CMD_AUTO: u32 = 2;
#[cfg(windows)]
const MENU_CMD_QUIET: u32 = 3;
#[cfg(windows)]
const MENU_CMD_BALANCED: u32 = 4;
#[cfg(windows)]
const MENU_CMD_UNCAPPED: u32 = 5;
#[cfg(windows)]
const MENU_CMD_COOLER_BOOST: u32 = 6;
#[cfg(windows)]
const MENU_CMD_QUIT: u32 = 7;

#[cfg(windows)]
unsafe extern "system" fn menu_host_wnd_proc(
    hwnd: windows::Win32::Foundation::HWND,
    msg: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    // SAFETY: forwards messages for the hidden tray menu owner window to DefWindowProcW.
    unsafe { windows::Win32::UI::WindowsAndMessaging::DefWindowProcW(hwnd, msg, wparam, lparam) }
}

#[cfg(windows)]
fn create_menu_host_window() -> Option<windows::Win32::Foundation::HWND> {
    use windows::core::w;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, RegisterClassW, WINDOW_EX_STYLE, WNDCLASSW, WS_POPUP,
    };

    // SAFETY: Registers a minimal hidden top-level owner window on the tray UI thread.
    unsafe {
        let hinst = GetModuleHandleW(None).ok()?;
        let class_name = w!("OxideEcTrayMenuHost");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(menu_host_wnd_proc),
            hInstance: hinst.into(),
            lpszClassName: class_name,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class_name,
            w!("OxideEcTrayMenuHost"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinst.into()),
            None,
        )
        .ok()
    }
}

#[cfg(windows)]
fn show_native_tray_menu(
    menu_hwnd: windows::Win32::Foundation::HWND,
    tray: &TrayHandles,
) -> Option<u32> {
    use windows::core::{HSTRING, PCWSTR};
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, DestroyMenu, PostMessageW, SetForegroundWindow,
        TrackPopupMenuEx, MF_GRAYED, MF_SEPARATOR, MF_STRING, TPM_BOTTOMALIGN, TPM_LEFTALIGN,
        TPM_RETURNCMD, TPM_RIGHTALIGN, TPM_RIGHTBUTTON, TPM_TOPALIGN, WM_NULL,
    };

    let (x, y, align_top, align_right) = match win32_cursor_and_monitor() {
        Some((cx, cy, mon, work, _)) => compute_tray_menu_anchor(cx, cy, mon, work),
        None => (0, 0, true, false),
    };

    // SAFETY: `menu_hwnd` is a valid hidden top-level window on the current thread.
    unsafe {
        let Ok(hmenu) = CreatePopupMenu() else {
            return None;
        };

        let status_w = HSTRING::from(tray.last_menu_status.as_str());
        let _ = AppendMenuW(hmenu, MF_STRING | MF_GRAYED, 0, PCWSTR(status_w.as_ptr()));
        let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());

        let open_w = HSTRING::from("Open Dashboard");
        let _ = AppendMenuW(
            hmenu,
            MF_STRING,
            MENU_CMD_OPEN as usize,
            PCWSTR(open_w.as_ptr()),
        );
        let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());

        let cb_label = if tray.last_cooler_boost_on {
            "Cooler Boost: ON"
        } else {
            "Toggle Cooler Boost"
        };
        for (id, label) in [
            (MENU_CMD_AUTO, "Resume Auto"),
            (MENU_CMD_QUIET, "Profile: Quiet"),
            (MENU_CMD_BALANCED, "Profile: Balanced"),
            (MENU_CMD_UNCAPPED, "Profile: Uncapped"),
            (MENU_CMD_COOLER_BOOST, cb_label),
        ] {
            let label_w = HSTRING::from(label);
            let _ = AppendMenuW(hmenu, MF_STRING, id as usize, PCWSTR(label_w.as_ptr()));
        }
        let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());
        let quit_w = HSTRING::from("Quit");
        let _ = AppendMenuW(
            hmenu,
            MF_STRING,
            MENU_CMD_QUIT as usize,
            PCWSTR(quit_w.as_ptr()),
        );

        let _ = SetForegroundWindow(menu_hwnd);
        let mut flags = TPM_RETURNCMD | TPM_RIGHTBUTTON;
        flags |= if align_top {
            TPM_TOPALIGN
        } else {
            TPM_BOTTOMALIGN
        };
        flags |= if align_right {
            TPM_RIGHTALIGN
        } else {
            TPM_LEFTALIGN
        };
        let cmd = TrackPopupMenuEx(hmenu, flags.0, x, y, menu_hwnd, None);
        let _ = PostMessageW(Some(menu_hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(hmenu);

        if cmd.as_bool() && cmd.0 > 0 {
            Some(cmd.0 as u32)
        } else {
            None
        }
    }
}

#[cfg(windows)]
fn open_or_focus_dashboard(pipe: &str, from_tray: bool) {
    if single_instance::signal_dashboard_show() {
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        tracing::warn!("failed to resolve current_exe for dashboard launch");
        return;
    };
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["--dashboard-window", "--pipe", pipe]);
    if from_tray {
        cmd.arg("--from-tray");
    }
    if let Err(e) = cmd.spawn() {
        tracing::warn!("failed to launch dashboard window: {e}");
    }
}

fn run_dashboard_window(pipe: String, from_tray: bool) -> ExitCode {
    let mut instance = match single_instance::acquire_dashboard(true) {
        single_instance::InstanceGuard::Primary(g) => g,
        single_instance::InstanceGuard::Secondary => return ExitCode::SUCCESS,
    };

    let shared = Arc::new(Mutex::new(SharedState::new(pipe)));
    let shared_show = Arc::clone(&shared);
    let shared_quit = Arc::clone(&shared);
    instance.spawn_listener(
        move || {
            let (hwnd, egui_ctx) = {
                let g = shared_show.lock().unwrap();
                if g.quitting {
                    return;
                }
                (g.hwnd, g.egui_ctx.clone())
            };
            ui::win32_show_window(hwnd);
            if let Some(ctx) = egui_ctx {
                ctx.request_repaint();
            }
        },
        move || {
            let (hwnd, egui_ctx) = {
                let mut g = shared_quit.lock().unwrap();
                g.quitting = true;
                (g.hwnd, g.egui_ctx.clone())
            };
            ui::win32_close_window(hwnd);
            if let Some(ctx) = egui_ctx {
                ctx.request_repaint();
            }
        },
    );
    spawn_dashboard_poller(Arc::clone(&shared));

    #[cfg(windows)]
    let (win_w, win_h, win_pos) = match win32_cursor_and_monitor() {
        Some((cx, cy, mon, work, scale)) => {
            let work_w_log = (work.2 - work.0) as f32 / scale;
            let work_h_log = (work.3 - work.1) as f32 / scale;
            let (w, h) = compute_dashboard_size(work_w_log, work_h_log);
            let pos = if from_tray {
                let (px, py) = compute_dashboard_anchor_pos(
                    cx,
                    cy,
                    mon,
                    work,
                    (w * scale).round() as i32,
                    (h * scale).round() as i32,
                );
                Some([px as f32 / scale, py as f32 / scale])
            } else {
                None
            };
            (w, h, pos)
        }
        None => (820.0, 740.0, None),
    };
    #[cfg(not(windows))]
    let (win_w, win_h, win_pos): (f32, f32, Option<[f32; 2]>) = {
        let _ = from_tray;
        (820.0, 740.0, None)
    };

    let mut viewport = eframe::egui::ViewportBuilder::default()
        .with_title("Oxide EC")
        .with_icon(Arc::new(icon::build_window_icon()))
        .with_inner_size([win_w, win_h])
        .with_min_inner_size([700.0, 520.0]);
    if let Some(pos) = win_pos {
        viewport = viewport.with_position(pos);
    }

    let native_options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    let res = eframe::run_native(
        "Oxide EC",
        native_options,
        Box::new(move |cc| Ok(Box::new(TrayApp::new(cc, shared)))),
    );
    instance.signal_exit();
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("eframe error: {e}");
            ExitCode::from(1)
        }
    }
}

#[cfg(windows)]
fn run_tray_host(pipe: String, start_minimized: bool) -> ExitCode {
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{
        DestroyWindow, DispatchMessageW, GetMessageW, PeekMessageW, TranslateMessage, MSG,
        PM_NOREMOVE, WM_QUIT,
    };

    let mut instance = match single_instance::acquire(!start_minimized) {
        single_instance::InstanceGuard::Primary(g) => g,
        single_instance::InstanceGuard::Secondary => return ExitCode::SUCCESS,
    };

    // Initialize this thread's Win32 message queue before any worker calls PostThreadMessageW.
    let mut msg = MSG::default();
    // SAFETY: standard Win32 message queue initialization on the current thread.
    unsafe {
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
    }
    let ui_tid = unsafe { GetCurrentThreadId() };

    let mut tray = match build_tray_handles() {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!("tray icon unavailable ({e}); falling back to dashboard window");
            instance.signal_exit();
            return run_dashboard_window(pipe, false);
        }
    };
    let menu_hwnd = create_menu_host_window();

    let shared = Arc::new(Mutex::new(SharedState::new(pipe.clone())));
    spawn_tray_event_threads(ui_tid);
    spawn_tray_host_poller(Arc::clone(&shared), ui_tid);

    let shared_quit = Arc::clone(&shared);
    instance.spawn_listener(
        move || {
            post_thread_msg(ui_tid, WM_APP_OPEN_DASHBOARD);
        },
        move || {
            shared_quit.lock().unwrap().quitting = true;
            let _ = single_instance::request_dashboard_quit();
            post_thread_msg(ui_tid, WM_QUIT);
        },
    );

    if !start_minimized {
        open_or_focus_dashboard(&pipe, false);
    }

    // SAFETY: standard blocking Win32 message pump on the tray owner thread.
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
        if msg.message == WM_APP_SYNC_TRAY {
            let (status, standby, vs) = {
                let g = shared.lock().unwrap();
                (
                    g.latest_status.clone(),
                    g.last_standby.clone(),
                    g.visual_state(),
                )
            };
            ui::sync_tray_handles(&mut tray, status.as_ref(), standby.as_ref(), vs);
        } else if msg.message == WM_APP_OPEN_DASHBOARD {
            open_or_focus_dashboard(&pipe, true);
        } else if msg.message == WM_APP_SHOW_MENU {
            if let Some(hwnd) = menu_hwnd {
                if let Some(cmd) = show_native_tray_menu(hwnd, &tray) {
                    match cmd {
                        MENU_CMD_OPEN => open_or_focus_dashboard(&pipe, true),
                        MENU_CMD_QUIT => {
                            shared.lock().unwrap().quitting = true;
                            let _ = single_instance::request_dashboard_quit();
                            post_thread_msg(ui_tid, WM_QUIT);
                        }
                        MENU_CMD_AUTO
                        | MENU_CMD_QUIET
                        | MENU_CMD_BALANCED
                        | MENU_CMD_UNCAPPED
                        | MENU_CMD_COOLER_BOOST => {
                            let shared_bg = Arc::clone(&shared);
                            std::thread::spawn(move || {
                                match cmd {
                                    MENU_CMD_AUTO => execute_tray_action(
                                        &shared_bg,
                                        Request::SetAutoMode,
                                        "Auto Mode",
                                    ),
                                    MENU_CMD_QUIET => execute_tray_action(
                                        &shared_bg,
                                        Request::SetNoiseBudget {
                                            budget: NoiseBudget::Quiet,
                                            duration: None,
                                        },
                                        "Profile Quiet",
                                    ),
                                    MENU_CMD_BALANCED => execute_tray_action(
                                        &shared_bg,
                                        Request::SetNoiseBudget {
                                            budget: NoiseBudget::Balanced,
                                            duration: None,
                                        },
                                        "Profile Balanced",
                                    ),
                                    MENU_CMD_UNCAPPED => execute_tray_action(
                                        &shared_bg,
                                        Request::SetNoiseBudget {
                                            budget: NoiseBudget::Uncapped,
                                            duration: None,
                                        },
                                        "Profile Uncapped",
                                    ),
                                    MENU_CMD_COOLER_BOOST => {
                                        let current_cb = shared_bg
                                            .lock()
                                            .unwrap()
                                            .latest_status
                                            .as_ref()
                                            .map(|s| s.telemetry.cooler_boost)
                                            .unwrap_or(false);
                                        execute_tray_action(
                                            &shared_bg,
                                            Request::SetCoolerBoost {
                                                enabled: !current_cb,
                                                duration: None,
                                            },
                                            "Toggle Cooler Boost",
                                        );
                                    }
                                    _ => {}
                                }
                                post_thread_msg(ui_tid, WM_APP_SYNC_TRAY);
                            });
                        }
                        _ => {}
                    }
                }
            }
        } else {
            // SAFETY: `msg` was retrieved from `GetMessageW` on this thread.
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    shared.lock().unwrap().quitting = true;
    if let Some(hwnd) = menu_hwnd {
        // SAFETY: `hwnd` was created on this thread via `create_menu_host_window`.
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    }
    drop(tray);
    instance.signal_exit();
    ExitCode::SUCCESS
}

#[cfg(not(windows))]
fn run_tray_host(pipe: String, _start_minimized: bool) -> ExitCode {
    run_dashboard_window(pipe, false)
}

fn main() -> ExitCode {
    attach_parent_console_if_needed();

    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let cli = Cli::parse();
    if cli.check {
        return run_headless_check(&cli.pipe);
    }
    if cli.enable_startup {
        return match startup::set_startup_enabled(true) {
            Ok(msg) => {
                println!("{msg}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("failed to enable startup: {e}");
                ExitCode::FAILURE
            }
        };
    }
    if cli.quit {
        let _ = single_instance::request_dashboard_quit();
        if single_instance::request_quit() {
            println!("asked the running msi-ec-tray to quit");
        } else {
            println!("msi-ec-tray is not running");
        }
        return ExitCode::SUCCESS;
    }

    if cli.dashboard_window {
        return run_dashboard_window(cli.pipe, cli.from_tray);
    }

    let start_minimized = cli.minimized && !cli.show;
    run_tray_host(cli.pipe, start_minimized)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_defaults_have_no_oneshot_flags() {
        let cli = Cli::try_parse_from(["msi-ec-tray"]).unwrap();
        assert!(!cli.enable_startup);
        assert!(!cli.quit);
        assert!(!cli.check);
        assert!(!cli.dashboard_window);
    }

    #[test]
    fn cli_parses_dashboard_window() {
        let cli = Cli::try_parse_from(["msi-ec-tray", "--dashboard-window"]).unwrap();
        assert!(cli.dashboard_window);
        assert!(!cli.from_tray);

        let cli_tray =
            Cli::try_parse_from(["msi-ec-tray", "--dashboard-window", "--from-tray"]).unwrap();
        assert!(cli_tray.dashboard_window);
        assert!(cli_tray.from_tray);
    }

    #[test]
    fn dashboard_size_and_anchor_respect_top_and_bottom_taskbar() {
        assert_eq!(compute_dashboard_size(1920.0, 1080.0), (820.0, 740.0));
        assert_eq!(compute_dashboard_size(800.0, 600.0), (768.0, 560.0));

        let mon = (0, 0, 1920, 1080);
        // Top taskbar (48px): work starts at y=48
        let top_work = (0, 48, 1920, 1080);
        let (x_top, y_top) = compute_dashboard_anchor_pos(1650, 24, mon, top_work, 820, 740);
        assert_eq!(y_top, 56);
        assert_eq!(x_top, 1920 - 820 - 8);

        // Bottom taskbar (48px): work ends at y=1032
        let bot_work = (0, 0, 1920, 1032);
        let (x_bot, y_bot) = compute_dashboard_anchor_pos(960, 1055, mon, bot_work, 820, 740);
        assert_eq!(y_bot, 1032 - 740 - 8);
        assert_eq!(x_bot, 960 - 410);
    }

    #[test]
    fn tray_menu_anchor_flips_for_top_and_bottom_taskbars() {
        let mon = (0, 0, 1920, 1080);
        // Top taskbar
        let (x, y, align_top, align_right) =
            compute_tray_menu_anchor(1600, 22, mon, (0, 48, 1920, 1080));
        assert_eq!((x, y), (1600, 48));
        assert!(align_top);
        assert!(!align_right);

        // Top taskbar near right edge
        let (_, _, align_top_r, align_right_r) =
            compute_tray_menu_anchor(1850, 22, mon, (0, 48, 1920, 1080));
        assert!(align_top_r);
        assert!(align_right_r);

        // Bottom taskbar
        let (x_b, y_b, align_top_b, _) =
            compute_tray_menu_anchor(1600, 1058, mon, (0, 0, 1920, 1032));
        assert_eq!((x_b, y_b), (1600, 1032));
        assert!(!align_top_b);
    }

    #[test]
    fn cli_parses_enable_startup() {
        let cli = Cli::try_parse_from(["msi-ec-tray", "--enable-startup"]).unwrap();
        assert!(cli.enable_startup);
        assert!(!cli.quit);
    }

    #[test]
    fn cli_parses_quit() {
        let cli = Cli::try_parse_from(["msi-ec-tray", "--quit"]).unwrap();
        assert!(cli.quit);
        assert!(!cli.enable_startup);
    }

    #[test]
    fn windows_command_line_quoting() {
        assert_eq!(
            windows_command_line(&[
                "onboard",
                "--verify-only",
                "--pipe",
                r"\\.\pipe\msi-oxide-ec"
            ]),
            r"onboard --verify-only --pipe \\.\pipe\msi-oxide-ec"
        );
        assert_eq!(quote_windows_arg("a b"), "\"a b\"");
        assert_eq!(quote_windows_arg(""), "\"\"");
        assert_eq!(
            quote_windows_arg(r"C:\dir with space\"),
            r#""C:\dir with space\\""#
        );
        assert_eq!(quote_windows_arg(r#"say "hi""#), r#""say \"hi\"""#);
    }

    #[test]
    fn cli_rejects_unknown_flag() {
        assert!(Cli::try_parse_from(["msi-ec-tray", "--quit-now"]).is_err());
    }
}
