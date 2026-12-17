//! `msi-ec-tray`: lightweight Windows system tray, egui anchor-curve GUI,
//! and user-session `ContextHint` automation agent.

mod icon;
mod pipe_client;
mod rules;
mod sensors;
mod ui;

use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clap::Parser;
use msi_ec_protocol::{Request, Response, PIPE_NAME};
use tray_icon::menu::{Menu, MenuItem, PredefinedMenuItem};
use tray_icon::TrayIconBuilder;

use crate::icon::{build_tray_icon, TrayVisualState};
use crate::rules::evaluate_rules;
use crate::ui::{SharedState, TrayApp, TrayHandles};

#[derive(Debug, Parser)]
#[command(name = "msi-ec-tray", about = "System tray, GUI & ContextHint agent for msi-oxide-ec")]
struct Cli {
    /// Override the daemon Named Pipe path.
    #[arg(long, default_value = PIPE_NAME)]
    pipe: String,

    /// Show the dashboard window on startup instead of starting minimized to tray.
    #[arg(long)]
    show: bool,

    /// Headless non-admin smoke check: Ping + GetStatus over the Named Pipe and exit.
    #[arg(long)]
    check: bool,
}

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

            match pipe_client::call_ok(&pipe, &Request::GetStatus) {
                Ok(Response::Status(st)) => {
                    let mut g = shared.lock().unwrap();
                    g.latest_status = Some(st);
                    g.last_error = None;
                }
                Ok(_) => {}
                Err(e) => {
                    let mut g = shared.lock().unwrap();
                    g.last_error = Some(e);
                }
            }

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

            std::thread::sleep(Duration::from_secs(2));
        }
    });
}

fn build_tray_handles() -> Result<TrayHandles, String> {
    let menu = Menu::new();
    let open = MenuItem::new("Open Dashboard", true, None);
    let auto = MenuItem::new("Auto Mode", true, None);
    let quiet = MenuItem::new("Budget: Quiet", true, None);
    let balanced = MenuItem::new("Budget: Balanced", true, None);
    let uncapped = MenuItem::new("Budget: Uncapped", true, None);
    let cb = MenuItem::new("Toggle Cooler Boost", true, None);
    let quit = MenuItem::new("Quit", true, None);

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
        .with_tooltip("msi-oxide-ec: connecting...")
        .with_icon(icon)
        .build()
        .map_err(|e| format!("failed to create tray icon: {e}"))?;

    Ok(TrayHandles {
        tray_icon,
        id_open: open.id().clone(),
        id_auto: auto.id().clone(),
        id_quiet: quiet.id().clone(),
        id_balanced: balanced.id().clone(),
        id_uncapped: uncapped.id().clone(),
        id_cooler_boost: cb.id().clone(),
        id_quit: quit.id().clone(),
        last_visual_state: TrayVisualState::Disconnected,
    })
}

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let cli = Cli::parse();
    if cli.check {
        return run_headless_check(&cli.pipe);
    }

    let shared = Arc::new(Mutex::new(SharedState::new(cli.pipe, cli.show)));
    spawn_background_poller(Arc::clone(&shared));

    let tray = match build_tray_handles() {
        Ok(t) => Some(t),
        Err(e) => {
            tracing::warn!("tray icon unavailable ({e}); running window only");
            shared.lock().unwrap().window_visible = true;
            None
        }
    };

    let initial_visible = shared.lock().unwrap().window_visible;
    let native_options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("MSI Oxide EC")
            .with_inner_size([760.0, 560.0])
            .with_visible(initial_visible),
        ..Default::default()
    };

    let res = eframe::run_native(
        "MSI Oxide EC",
        native_options,
        Box::new(move |_cc| Ok(Box::new(TrayApp::new(shared, tray)))),
    );
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("eframe error: {e}");
            ExitCode::from(1)
        }
    }
}
