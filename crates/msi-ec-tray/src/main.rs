//! `msi-ec-tray`: lightweight Windows system tray, egui anchor-curve GUI,
//! and user-session `ContextHint` automation agent.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod icon;
mod pipe_client;
mod rules;
mod sensors;
mod startup;
mod ui;

use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clap::Parser;
use msi_ec_protocol::{NoiseBudget, Request, Response, PIPE_NAME};
use tray_icon::menu::{Menu, MenuItem, PredefinedMenuItem};
use tray_icon::TrayIconBuilder;

use crate::icon::{build_tray_icon, TrayVisualState};
use crate::rules::evaluate_rules;
use crate::ui::{SharedState, TrayApp, TrayHandles, TrayMenuIds};

#[derive(Debug, Parser)]
#[command(name = "msi-ec-tray", about = "System tray, GUI & ContextHint agent for msi-oxide-ec")]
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
}

#[cfg(windows)]
fn attach_parent_console_if_needed() {
    use windows::Win32::System::Console::{
        AttachConsole, GetStdHandle, ATTACH_PARENT_PROCESS, STD_OUTPUT_HANDLE,
    };

    let needs_console = std::env::args()
        .skip(1)
        .any(|a| matches!(a.as_str(), "--check" | "--help" | "-h" | "--version" | "-V"));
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

fn spawn_background_poller(shared: Arc<Mutex<SharedState>>) {
    std::thread::spawn(move || {
        let mut last_hint_sent = Instant::now() - Duration::from_secs(60);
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
                    let mut g = shared.lock().unwrap();
                    g.latest_status = Some(st);
                    g.last_error = None;
                    g.egui_ctx.clone()
                }
                Ok(_) => shared.lock().unwrap().egui_ctx.clone(),
                Err(e) => {
                    let mut g = shared.lock().unwrap();
                    g.last_error = Some(e);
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

    let start_minimized = cli.minimized && !cli.show;
    let start_visible = !start_minimized;
    let shared = Arc::new(Mutex::new(SharedState::new(cli.pipe, start_visible)));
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
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("eframe error: {e}");
            ExitCode::from(1)
        }
    }
}
