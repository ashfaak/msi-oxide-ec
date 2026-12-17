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
use crate::rules::evaluate_rules;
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

fn spawn_background_poller(shared: Arc<Mutex<SharedState>>) {
    std::thread::spawn(move || {
        let mut last_hint_sent = Instant::now() - Duration::from_secs(60);
        // Set once capabilities were fetched (or found unsupported) for the
        // current connection; reset when the daemon disconnects.
        let mut caps_resolved = false;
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
                    let need_caps = !caps_resolved && shared.lock().unwrap().capabilities.is_none();
                    let info = if need_caps {
                        fetch_daemon_info(&pipe)
                    } else {
                        None
                    };
                    let mut g = shared.lock().unwrap();
                    g.latest_status = Some(st);
                    g.last_error = None;
                    if let Some((proto, caps)) = info {
                        caps_resolved = true;
                        g.daemon_protocol_version = Some(proto);
                        g.capabilities = caps;
                    }
                    g.egui_ctx.clone()
                }
                Ok(_) => shared.lock().unwrap().egui_ctx.clone(),
                Err(e) => {
                    caps_resolved = false;
                    let mut g = shared.lock().unwrap();
                    g.last_error = Some(e);
                    g.capabilities = None;
                    g.daemon_protocol_version = None;
                    g.egui_ctx.clone()
                }
            };

            if last_hint_sent.elapsed() >= Duration::from_secs(5) {
                let ctx = sensors::sample_session_context();
                let hint = evaluate_rules(&rules, &ctx);
                {
                    let mut g = shared.lock().unwrap();
                    g.last_session = ctx;
                    g.last_hint = hint.clone();
                }
                if let Some(h) = hint {
                    let _ = pipe_client::call_ok(&pipe, &Request::PushContextHint(h));
                }
                last_hint_sent = Instant::now();
            }

            if let Some(ctx) = egui_ctx {
                ctx.request_repaint();
            }

            std::thread::sleep(Duration::from_secs(2));
        }
    });
}

fn execute_tray_action(shared: &Arc<Mutex<SharedState>>, req: Request, label: &str) {
    let pipe = shared.lock().unwrap().pipe_name.clone();
    let msg = match pipe_client::call_ok(&pipe, &req) {
        Ok(Response::Applied(r)) | Ok(Response::Verified(r)) => format!(
            "{label}: {} ({} ops)",
            if r.verified { "verified" } else { "mismatch" },
            r.operations.len()
        ),
        Ok(other) => format!("{label}: {other:?}"),
        Err(e) => format!("{label} failed: {e}"),
    };
    let refreshed = pipe_client::call_ok(&pipe, &Request::GetStatus);
    let egui_ctx = {
        let mut g = shared.lock().unwrap();
        g.last_action_msg = Some(msg);
        if let Ok(Response::Status(st)) = refreshed {
            g.latest_status = Some(st);
            g.last_error = None;
        }
        g.egui_ctx.clone()
    };
    if let Some(ctx) = egui_ctx {
        ctx.request_repaint();
    }
}

fn spawn_tray_event_threads(shared: Arc<Mutex<SharedState>>, ids: TrayMenuIds) {
    let shared_click = Arc::clone(&shared);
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
                let (hwnd, egui_ctx) = {
                    let mut g = shared_click.lock().unwrap();
                    g.window_visible = true;
                    (g.hwnd, g.egui_ctx.clone())
                };
                ui::win32_show_window(hwnd);
                if let Some(ctx) = egui_ctx {
                    ctx.request_repaint();
                }
            }
        }
    });

    std::thread::spawn(move || {
        for ev in tray_icon::menu::MenuEvent::receiver().iter() {
            if ev.id == ids.id_open {
                let (hwnd, egui_ctx) = {
                    let mut g = shared.lock().unwrap();
                    g.window_visible = true;
                    (g.hwnd, g.egui_ctx.clone())
                };
                ui::win32_show_window(hwnd);
                if let Some(ctx) = egui_ctx {
                    ctx.request_repaint();
                }
            } else if ev.id == ids.id_auto {
                execute_tray_action(&shared, Request::SetAutoMode, "Auto Mode");
            } else if ev.id == ids.id_quiet {
                execute_tray_action(
                    &shared,
                    Request::SetNoiseBudget {
                        budget: NoiseBudget::Quiet,
                        duration: None,
                    },
                    "Profile Quiet",
                );
            } else if ev.id == ids.id_balanced {
                execute_tray_action(
                    &shared,
                    Request::SetNoiseBudget {
                        budget: NoiseBudget::Balanced,
                        duration: None,
                    },
                    "Profile Balanced",
                );
            } else if ev.id == ids.id_uncapped {
                execute_tray_action(
                    &shared,
                    Request::SetNoiseBudget {
                        budget: NoiseBudget::Uncapped,
                        duration: None,
                    },
                    "Profile Uncapped",
                );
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
            } else if ev.id == ids.id_quit {
                let (hwnd, egui_ctx) = {
                    let mut g = shared.lock().unwrap();
                    g.quitting = true;
                    (g.hwnd, g.egui_ctx.clone())
                };
                ui::win32_show_window(hwnd);
                ui::win32_close_window(hwnd);
                if let Some(ctx) = egui_ctx {
                    ctx.request_repaint();
                }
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

    Ok(TrayHandles {
        tray_icon,
        status_item,
        last_menu_status: "Oxide EC: connecting...".to_owned(),
        ids: TrayMenuIds {
            id_open: open.id().clone(),
            id_auto: auto.id().clone(),
            id_quiet: quiet.id().clone(),
            id_balanced: balanced.id().clone(),
            id_uncapped: uncapped.id().clone(),
            id_cooler_boost: cb.id().clone(),
            id_quit: quit.id().clone(),
        },
        last_visual_state: TrayVisualState::Disconnected,
    })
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
        if single_instance::request_quit() {
            println!("asked the running msi-ec-tray to quit");
        } else {
            println!("msi-ec-tray is not running");
        }
        return ExitCode::SUCCESS;
    }

    let start_minimized = cli.minimized && !cli.show;
    let mut instance = match single_instance::acquire(!start_minimized) {
        single_instance::InstanceGuard::Primary(g) => g,
        single_instance::InstanceGuard::Secondary => return ExitCode::SUCCESS,
    };

    let start_visible = !start_minimized;
    let shared = Arc::new(Mutex::new(SharedState::new(cli.pipe, start_visible)));
    instance.spawn_show_listener(Arc::clone(&shared));
    spawn_background_poller(Arc::clone(&shared));

    let tray = match build_tray_handles() {
        Ok(t) => {
            spawn_tray_event_threads(Arc::clone(&shared), t.ids.clone());
            Some(t)
        }
        Err(e) => {
            tracing::warn!("tray icon unavailable ({e}); running window only");
            None
        }
    };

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
        Box::new(move |cc| Ok(Box::new(TrayApp::new(cc, shared, tray, start_minimized)))),
    );
    // Quit: wake and join the show-listener; the mutex is released on drop.
    instance.signal_exit();
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("eframe error: {e}");
            ExitCode::from(1)
        }
    }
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
    fn cli_rejects_unknown_flag() {
        assert!(Cli::try_parse_from(["msi-ec-tray", "--quit-now"]).is_err());
    }
}
