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
use tray_icon::menu::{Menu, MenuItem, PredefinedMenuItem};
use tray_icon::TrayIconBuilder;

use crate::icon::{build_tray_icon, TrayVisualState};
use crate::rules::{evaluate_rules, TrayRulesConfig};
use crate::ui::{SharedState, TrayApp, TrayHandles, TrayMenuIds};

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

#[cfg(windows)]
fn spawn_tray_event_threads(shared: Arc<Mutex<SharedState>>, ids: TrayMenuIds, ui_tid: u32) {
    std::thread::spawn(move || {
        for ev in tray_icon::TrayIconEvent::receiver().iter() {
            if matches!(
                ev,
                tray_icon::TrayIconEvent::DoubleClick { .. }
                    | tray_icon::TrayIconEvent::Click {
                        button: tray_icon::MouseButton::Left,
                        button_state: tray_icon::MouseButtonState::Up,
                        ..
                    }
            ) {
                post_thread_msg(ui_tid, WM_APP_OPEN_DASHBOARD);
            }
        }
    });

    std::thread::spawn(move || {
        for ev in tray_icon::menu::MenuEvent::receiver().iter() {
            if ev.id == ids.id_open {
                post_thread_msg(ui_tid, WM_APP_OPEN_DASHBOARD);
            } else if ev.id == ids.id_auto {
                execute_tray_action(&shared, Request::SetAutoMode, "Auto Mode");
                post_thread_msg(ui_tid, WM_APP_SYNC_TRAY);
            } else if ev.id == ids.id_quiet {
                execute_tray_action(
                    &shared,
                    Request::SetNoiseBudget {
                        budget: NoiseBudget::Quiet,
                        duration: None,
                    },
                    "Profile Quiet",
                );
                post_thread_msg(ui_tid, WM_APP_SYNC_TRAY);
            } else if ev.id == ids.id_balanced {
                execute_tray_action(
                    &shared,
                    Request::SetNoiseBudget {
                        budget: NoiseBudget::Balanced,
                        duration: None,
                    },
                    "Profile Balanced",
                );
                post_thread_msg(ui_tid, WM_APP_SYNC_TRAY);
            } else if ev.id == ids.id_uncapped {
                execute_tray_action(
                    &shared,
                    Request::SetNoiseBudget {
                        budget: NoiseBudget::Uncapped,
                        duration: None,
                    },
                    "Profile Uncapped",
                );
                post_thread_msg(ui_tid, WM_APP_SYNC_TRAY);
            } else if ev.id == ids.id_cooler_boost {
                let current_cb = shared
                    .lock()
                    .unwrap()
                    .latest_status
                    .as_ref()
                    .map(|s| s.telemetry.cooler_boost)
                    .unwrap_or(false);
                execute_tray_action(
                    &shared,
                    Request::SetCoolerBoost {
                        enabled: !current_cb,
                        duration: None,
                    },
                    "Toggle Cooler Boost",
                );
                post_thread_msg(ui_tid, WM_APP_SYNC_TRAY);
            } else if ev.id == ids.id_quit {
                shared.lock().unwrap().quitting = true;
                let _ = single_instance::request_dashboard_quit();
                post_thread_msg(ui_tid, 0x0012); // WM_QUIT
                break;
            }
        }
    });
}

fn build_tray_handles() -> Result<TrayHandles, String> {
    let menu = Menu::new();
    let status_item = MenuItem::new("Oxide EC: connecting...", false, None);
    let open = MenuItem::new("Open Dashboard", true, None);
    let auto = MenuItem::new("Resume Auto", true, None);
    let quiet = MenuItem::new("Profile: Quiet", true, None);
    let balanced = MenuItem::new("Profile: Balanced", true, None);
    let uncapped = MenuItem::new("Profile: Uncapped", true, None);
    let cb = MenuItem::new("Toggle Cooler Boost", true, None);
    let quit = MenuItem::new("Quit", true, None);

    menu.append(&status_item).map_err(|e| e.to_string())?;
    menu.append(&PredefinedMenuItem::separator())
        .map_err(|e| e.to_string())?;
    menu.append(&open).map_err(|e| e.to_string())?;
    menu.append(&PredefinedMenuItem::separator())
        .map_err(|e| e.to_string())?;
    menu.append(&auto).map_err(|e| e.to_string())?;
    menu.append(&quiet).map_err(|e| e.to_string())?;
    menu.append(&balanced).map_err(|e| e.to_string())?;
    menu.append(&uncapped).map_err(|e| e.to_string())?;
    menu.append(&cb).map_err(|e| e.to_string())?;
    menu.append(&PredefinedMenuItem::separator())
        .map_err(|e| e.to_string())?;
    menu.append(&quit).map_err(|e| e.to_string())?;

    let icon = build_tray_icon(TrayVisualState::Disconnected)?;
    let tray_icon = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("Oxide EC: connecting...")
        .with_icon(icon)
        .build()
        .map_err(|e| format!("failed to create tray icon: {e}"))?;

    let id_cooler_boost = cb.id().clone();
    Ok(TrayHandles {
        tray_icon,
        status_item,
        cooler_boost_item: cb,
        last_tooltip: "Oxide EC: connecting...".to_owned(),
        last_menu_status: "Oxide EC: connecting...".to_owned(),
        last_cooler_boost_on: false,
        ids: TrayMenuIds {
            id_open: open.id().clone(),
            id_auto: auto.id().clone(),
            id_quiet: quiet.id().clone(),
            id_balanced: balanced.id().clone(),
            id_uncapped: uncapped.id().clone(),
            id_cooler_boost,
            id_quit: quit.id().clone(),
        },
        last_visual_state: TrayVisualState::Disconnected,
    })
}

#[cfg(windows)]
fn open_or_focus_dashboard(pipe: &str) {
    if single_instance::signal_dashboard_show() {
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        tracing::warn!("failed to resolve current_exe for dashboard launch");
        return;
    };
    if let Err(e) = std::process::Command::new(exe)
        .args(["--dashboard-window", "--pipe", pipe])
        .spawn()
    {
        tracing::warn!("failed to launch dashboard window: {e}");
    }
}

fn run_dashboard_window(pipe: String) -> ExitCode {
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

    let native_options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("Oxide EC")
            .with_icon(Arc::new(icon::build_window_icon()))
            .with_inner_size([800.0, 620.0])
            .with_min_inner_size([700.0, 520.0]),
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
        DispatchMessageW, GetMessageW, PeekMessageW, TranslateMessage, MSG, PM_NOREMOVE, WM_QUIT,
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
            return run_dashboard_window(pipe);
        }
    };

    let shared = Arc::new(Mutex::new(SharedState::new(pipe.clone())));
    spawn_tray_event_threads(Arc::clone(&shared), tray.ids.clone(), ui_tid);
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
        open_or_focus_dashboard(&pipe);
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
            open_or_focus_dashboard(&pipe);
        } else {
            // SAFETY: `msg` was retrieved from `GetMessageW` on this thread.
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    shared.lock().unwrap().quitting = true;
    drop(tray);
    instance.signal_exit();
    ExitCode::SUCCESS
}

#[cfg(not(windows))]
fn run_tray_host(pipe: String, _start_minimized: bool) -> ExitCode {
    run_dashboard_window(pipe)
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
        return run_dashboard_window(cli.pipe);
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
