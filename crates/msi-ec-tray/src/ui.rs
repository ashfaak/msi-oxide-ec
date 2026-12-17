//! `eframe`/`egui` 3-tab UI: Dashboard, Anchor Curve Editor, and Automation Rules.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use eframe::egui;
use msi_ec_core::{blend_curves, BoardProfile, DaemonConfig, FanCurve};
use msi_ec_protocol::{
    ContextHint, NoiseBudget, Request, Response, ShiftMode, StatusSnapshot,
};

use crate::icon::{build_tray_icon, TrayVisualState};
use crate::pipe_client;
use crate::rules::{SessionContext, TrayRulesConfig};

pub const DAEMON_CONFIG_PATH: &str = r"C:\ProgramData\msi-oxide-ec\config.toml";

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

pub struct TrayHandles {
    pub tray_icon: tray_icon::TrayIcon,
    pub id_open: tray_icon::menu::MenuId,
    pub id_auto: tray_icon::menu::MenuId,
    pub id_quiet: tray_icon::menu::MenuId,
    pub id_balanced: tray_icon::menu::MenuId,
    pub id_uncapped: tray_icon::menu::MenuId,
    pub id_cooler_boost: tray_icon::menu::MenuId,
    pub id_quit: tray_icon::menu::MenuId,
    pub last_visual_state: TrayVisualState,
}

pub struct SharedState {
    pub pipe_name: String,
    pub latest_status: Option<StatusSnapshot>,
    pub last_error: Option<String>,
    pub last_action_msg: Option<String>,
    pub rules: TrayRulesConfig,
    pub last_session: SessionContext,
    pub last_hint: Option<ContextHint>,
    pub window_visible: bool,
    pub quitting: bool,
}

impl SharedState {
    pub fn new(pipe_name: String, window_visible: bool) -> Self {
        Self {
            pipe_name,
            latest_status: None,
            last_error: None,
            last_action_msg: None,
            rules: TrayRulesConfig::load_or_default(),
            last_session: SessionContext::default(),
            last_hint: None,
            window_visible,
            quitting: false,
        }
    }

    pub fn visual_state(&self) -> TrayVisualState {
        let Some(st) = &self.latest_status else {
            return TrayVisualState::Disconnected;
        };
        if st.telemetry.cooler_boost {
            return TrayVisualState::CoolerBoost;
        }
        match st.noise_budget {
            NoiseBudget::Quiet => TrayVisualState::Quiet,
            NoiseBudget::Balanced => TrayVisualState::Balanced,
            NoiseBudget::Uncapped => TrayVisualState::Uncapped,
        }
    }
}

pub struct TrayApp {
    pub shared: Arc<Mutex<SharedState>>,
    pub tray: Option<TrayHandles>,
    tab: ActiveTab,
    daemon_cfg: DaemonConfig,
    curve_target: CurveTarget,
    preview_blend_t: f32,
    curve_feedback: Option<String>,
    quiet_apps_text: String,
    uncapped_apps_text: String,
    rules_feedback: Option<String>,
    charge_limit_input: u8,
}

impl TrayApp {
    pub fn new(shared: Arc<Mutex<SharedState>>, tray: Option<TrayHandles>) -> Self {
        let daemon_cfg = load_daemon_config_or_default();
        let (quiet_apps_text, uncapped_apps_text) = {
            let guard = shared.lock().unwrap();
            (
                guard.rules.quiet_apps.join(", "),
                guard.rules.uncapped_apps.join(", "),
            )
        };
        Self {
            shared,
            tray,
            tab: ActiveTab::Dashboard,
            daemon_cfg,
            curve_target: CurveTarget::QuietAnchor,
            preview_blend_t: 0.35,
            curve_feedback: None,
            quiet_apps_text,
            uncapped_apps_text,
            rules_feedback: None,
            charge_limit_input: 80,
        }
    }

    fn send_command(&self, req: Request, label: &str) {
        let pipe = self.shared.lock().unwrap().pipe_name.clone();
        let msg = match pipe_client::call_ok(&pipe, &req) {
            Ok(Response::Status(st)) => {
                let mut g = self.shared.lock().unwrap();
                g.latest_status = Some(st);
                g.last_error = None;
                format!("{label}: refreshed")
            }
            Ok(Response::Applied(receipt)) | Ok(Response::Verified(receipt)) => format!(
                "{label}: {} ({} ops)",
                if receipt.verified {
                    "verified"
                } else {
                    "mismatch"
                },
                receipt.operations.len()
            ),
            Ok(Response::ConfigReloaded { note }) => {
                format!("{label}: reloaded ({})", note.unwrap_or_default())
            }
            Ok(other) => format!("{label}: {other:?}"),
            Err(e) => format!("{label} failed: {e}"),
        };
        let mut g = self.shared.lock().unwrap();
        g.last_action_msg = Some(msg);
    }

    fn poll_tray_events(&mut self, ctx: &egui::Context) {
        while let Ok(ev) = tray_icon::TrayIconEvent::receiver().try_recv() {
            if matches!(
                ev,
                tray_icon::TrayIconEvent::DoubleClick { .. }
                    | tray_icon::TrayIconEvent::Click {
                        button: tray_icon::MouseButton::Left,
                        button_state: tray_icon::MouseButtonState::Up,
                        ..
                    }
            ) {
                self.show_window(ctx);
            }
        }

        while let Ok(ev) = tray_icon::menu::MenuEvent::receiver().try_recv() {
            let action = self.tray.as_ref().and_then(|t| {
                if ev.id == t.id_open {
                    Some("open")
                } else if ev.id == t.id_auto {
                    Some("auto")
                } else if ev.id == t.id_quiet {
                    Some("quiet")
                } else if ev.id == t.id_balanced {
                    Some("balanced")
                } else if ev.id == t.id_uncapped {
                    Some("uncapped")
                } else if ev.id == t.id_cooler_boost {
                    Some("cb")
                } else if ev.id == t.id_quit {
                    Some("quit")
                } else {
                    None
                }
            });

            match action {
                Some("open") => self.show_window(ctx),
                Some("auto") => self.send_command(Request::SetAutoMode, "Auto Mode"),
                Some("quiet") => self.send_command(
                    Request::SetNoiseBudget {
                        budget: NoiseBudget::Quiet,
                        duration: None,
                    },
                    "Budget Quiet",
                ),
                Some("balanced") => self.send_command(
                    Request::SetNoiseBudget {
                        budget: NoiseBudget::Balanced,
                        duration: None,
                    },
                    "Budget Balanced",
                ),
                Some("uncapped") => self.send_command(
                    Request::SetNoiseBudget {
                        budget: NoiseBudget::Uncapped,
                        duration: None,
                    },
                    "Budget Uncapped",
                ),
                Some("cb") => {
                    let current_cb = self
                        .shared
                        .lock()
                        .unwrap()
                        .latest_status
                        .as_ref()
                        .map(|s| s.telemetry.cooler_boost)
                        .unwrap_or(false);
                    self.send_command(
                        Request::SetCoolerBoost {
                            enabled: !current_cb,
                            duration: None,
                        },
                        "Toggle Cooler Boost",
                    );
                }
                Some("quit") => {
                    self.shared.lock().unwrap().quitting = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                _ => {}
            }
        }
    }

    fn show_window(&self, ctx: &egui::Context) {
        self.shared.lock().unwrap().window_visible = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    }

    fn sync_tray_visuals(&mut self) {
        let (visual_state, tooltip) = {
            let g = self.shared.lock().unwrap();
            let vs = g.visual_state();
            let tip = match &g.latest_status {
                Some(st) => format!(
                    "msi-oxide-ec: {}°C | {} RPM | {:?} | {:?}",
                    st.telemetry.cpu_temp_c,
                    st.telemetry.fan_rpm,
                    st.noise_budget,
                    st.telemetry.shift_mode
                ),
                None => "msi-oxide-ec: disconnected".to_owned(),
            };
            (vs, tip)
        };

        if let Some(tray) = &mut self.tray {
            let _ = tray.tray_icon.set_tooltip(Some(tooltip));
            if tray.last_visual_state != visual_state {
                if let Ok(icon) = build_tray_icon(visual_state) {
                    let _ = tray.tray_icon.set_icon(Some(icon));
                    tray.last_visual_state = visual_state;
                }
            }
        }
    }

    fn draw_dashboard(&mut self, ui: &mut egui::Ui) {
        let (status, last_err, last_action) = {
            let g = self.shared.lock().unwrap();
            (
                g.latest_status.clone(),
                g.last_error.clone(),
                g.last_action_msg.clone(),
            )
        };

        if let Some(err) = last_err {
            ui.colored_label(egui::Color32::LIGHT_RED, format!("Pipe status: {err}"));
            ui.add_space(6.0);
        }

        if let Some(st) = status {
            egui::Grid::new("dash_telemetry")
                .num_columns(2)
                .spacing([16.0, 6.0])
                .show(ui, |ui| {
                    ui.label("CPU Temperature");
                    ui.label(format!("{} °C", st.telemetry.cpu_temp_c));
                    ui.end_row();

                    ui.label("Fan Speed");
                    ui.label(format!("{} RPM", st.telemetry.fan_rpm));
                    ui.end_row();

                    ui.label("Shift / Fan Mode");
                    ui.label(format!("{:?} / {:?}", st.telemetry.shift_mode, st.telemetry.fan_mode));
                    ui.end_row();

                    ui.label("Noise Budget / Blend");
                    ui.label(format!(
                        "{:?} (auto={}, t={:.2}, cb={})",
                        st.noise_budget, st.auto_mode_enabled, st.blend_t, st.telemetry.cooler_boost
                    ));
                    ui.end_row();

                    ui.label("Power / Battery");
                    ui.label(format!(
                        "{} | {}% | {} mW",
                        if st.telemetry.ac_online { "AC" } else { "Battery" },
                        st.telemetry.battery_pct,
                        st.telemetry.charge_rate_mw
                    ));
                    ui.end_row();

                    ui.label("Presence / Reason");
                    ui.label(format!("{:?} | {}", st.presence, st.reason));
                    ui.end_row();

                    ui.label("Charge Limit");
                    ui.label(format!(
                        "{}{}",
                        st.telemetry
                            .charge_limit_pct
                            .map(|p| format!("{p}%"))
                            .unwrap_or_else(|| "n/a".to_owned()),
                        if st.top_up_active { " (top-up active)" } else { "" }
                    ));
                    ui.end_row();
                });

            ui.separator();
            ui.heading("Quick Controls");
            ui.horizontal_wrapped(|ui| {
                if ui.button("Auto Mode").clicked() {
                    self.send_command(Request::SetAutoMode, "Auto Mode");
                }
                if ui.button("Quiet").clicked() {
                    self.send_command(
                        Request::SetNoiseBudget {
                            budget: NoiseBudget::Quiet,
                            duration: None,
                        },
                        "Quiet",
                    );
                }
                if ui.button("Balanced").clicked() {
                    self.send_command(
                        Request::SetNoiseBudget {
                            budget: NoiseBudget::Balanced,
                            duration: None,
                        },
                        "Balanced",
                    );
                }
                if ui.button("Uncapped").clicked() {
                    self.send_command(
                        Request::SetNoiseBudget {
                            budget: NoiseBudget::Uncapped,
                            duration: None,
                        },
                        "Uncapped",
                    );
                }
                let cb_label = if st.telemetry.cooler_boost {
                    "Cooler Boost: ON"
                } else {
                    "Cooler Boost: OFF"
                };
                if ui.button(cb_label).clicked() {
                    self.send_command(
                        Request::SetCoolerBoost {
                            enabled: !st.telemetry.cooler_boost,
                            duration: None,
                        },
                        "Cooler Boost",
                    );
                }
                if ui.button("Verify EC").clicked() {
                    self.send_command(Request::VerifyState, "Verify EC");
                }
            });

            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.label("Shift Override:");
                for (label, mode) in [
                    ("MaxBattery", ShiftMode::MaxBattery),
                    ("Silent", ShiftMode::Silent),
                    ("Balanced", ShiftMode::Balanced),
                    ("HighPerf", ShiftMode::HighPerformance),
                ] {
                    if ui.button(label).clicked() {
                        self.send_command(
                            Request::SetShiftMode {
                                mode,
                                duration: None,
                            },
                            label,
                        );
                    }
                }
            });

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label("Charge Limit %:");
                ui.add(egui::DragValue::new(&mut self.charge_limit_input).range(50..=100));
                if ui.button("Apply Limit").clicked() {
                    self.send_command(
                        Request::SetChargeLimit {
                            percent: self.charge_limit_input,
                        },
                        "Set Charge Limit",
                    );
                }
                if ui.button("Top-Up 100%").clicked() {
                    self.send_command(
                        Request::StartTopUp { revert_pct: None },
                        "Start Top-Up",
                    );
                }
                if st.top_up_active && ui.button("Cancel Top-Up").clicked() {
                    self.send_command(Request::CancelTopUp, "Cancel Top-Up");
                }
            });
        } else {
            ui.label("Waiting for telemetry from msi-oxide-ec daemon...");
            if ui.button("Retry Now").clicked() {
                self.send_command(Request::GetStatus, "GetStatus");
            }
        }

        if let Some(msg) = last_action {
            ui.add_space(8.0);
            ui.label(format!("Last action: {msg}"));
        }
    }

    fn draw_curve_editor(&mut self, ui: &mut egui::Ui) {
        let board = BoardProfile::ms_14c4();
        ui.horizontal(|ui| {
            ui.label("Edit anchor:");
            ui.selectable_value(&mut self.curve_target, CurveTarget::QuietAnchor, "Quiet Anchor (t=0.0)");
            ui.selectable_value(&mut self.curve_target, CurveTarget::MaxAnchor, "Max Anchor (t=1.0)");
            ui.add_space(16.0);
            ui.label("Blend preview t:");
            ui.add(egui::Slider::new(&mut self.preview_blend_t, 0.0..=1.0).step_by(0.05));
        });

        let blended = blend_curves(
            &self.daemon_cfg.quiet_anchor,
            &self.daemon_cfg.max_anchor,
            self.preview_blend_t,
            self.daemon_cfg.min_low_hysteresis_c,
        );
        let cpu_temp = self
            .shared
            .lock()
            .unwrap()
            .latest_status
            .as_ref()
            .map(|s| s.telemetry.cpu_temp_c);

        draw_curve_plot(
            ui,
            &self.daemon_cfg.quiet_anchor,
            &self.daemon_cfg.max_anchor,
            &blended,
            board.max_speed,
            cpu_temp,
        );

        ui.add_space(8.0);
        let curve = match self.curve_target {
            CurveTarget::QuietAnchor => &mut self.daemon_cfg.quiet_anchor,
            CurveTarget::MaxAnchor => &mut self.daemon_cfg.max_anchor,
        };

        egui::Grid::new("curve_table")
            .num_columns(8)
            .spacing([8.0, 4.0])
            .show(ui, |ui| {
                ui.label("Band");
                for i in 0..7 {
                    ui.label(format!("B{i}"));
                }
                ui.end_row();

                ui.label("Speed (%)");
                for s in &mut curve.speeds {
                    ui.add(egui::DragValue::new(s).range(board.min_speed..=board.max_speed));
                }
                ui.end_row();

                ui.label("Up (°C)");
                for t in &mut curve.up_thresholds {
                    ui.add(egui::DragValue::new(t).range(25..=100));
                }
                ui.label("-");
                ui.end_row();

                ui.label("Hyst (°C)");
                for d in &mut curve.down_deltas {
                    ui.add(egui::DragValue::new(d).range(1..=25));
                }
                ui.label("-");
                ui.end_row();
            });

        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if ui.button("Validate").clicked() {
                self.curve_feedback = Some(match self.daemon_cfg.validate(&board) {
                    Ok(()) => "Config & curves are valid for MS-14C4.".to_owned(),
                    Err(e) => format!("Validation error: {e}"),
                });
            }
            if ui.button("Reload from Disk").clicked() {
                self.daemon_cfg = load_daemon_config_or_default();
                self.curve_feedback = Some("Reloaded config from disk (or defaults).".to_owned());
            }
            if ui.button("Save & Reload Daemon").clicked() {
                self.curve_feedback = Some(self.save_and_reload_config(&board));
            }
        });

        if let Some(fb) = &self.curve_feedback {
            ui.add_space(6.0);
            ui.label(fb);
        }
    }

    fn save_and_reload_config(&self, board: &BoardProfile) -> String {
        if let Err(e) = self.daemon_cfg.validate(board) {
            return format!("Validation failed: {e}");
        }
        let body = match toml::to_string_pretty(&self.daemon_cfg) {
            Ok(b) => b,
            Err(e) => return format!("TOML serialization failed: {e}"),
        };

        let target = PathBuf::from(DAEMON_CONFIG_PATH);
        match std::fs::write(&target, &body) {
            Ok(()) => {
                let pipe = self.shared.lock().unwrap().pipe_name.clone();
                match pipe_client::call_ok(&pipe, &Request::ReloadConfig) {
                    Ok(_) => format!("Saved {} and reloaded daemon.", target.display()),
                    Err(e) => format!("Saved {}, but daemon reload failed: {e}", target.display()),
                }
            }
            Err(e) => {
                let draft = std::env::var_os("LOCALAPPDATA")
                    .map(PathBuf::from)
                    .map(|p| p.join("msi-oxide-ec").join("config.draft.toml"));
                if let Some(draft_path) = draft {
                    if let Some(parent) = draft_path.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    if std::fs::write(&draft_path, &body).is_ok() {
                        return format!(
                            "No write access to {} ({e}). Wrote draft to {}. Copy it elevated and run `msi-ec reload`.",
                            target.display(),
                            draft_path.display()
                        );
                    }
                }
                format!("Failed to write {}: {e}", target.display())
            }
        }
    }

    fn draw_automation(&mut self, ui: &mut egui::Ui) {
        let (session, hint) = {
            let g = self.shared.lock().unwrap();
            (g.last_session.clone(), g.last_hint.clone())
        };

        ui.heading("Live Session Sensors");
        ui.label(format!(
            "Foreground exe: {}",
            session.foreground_exe.as_deref().unwrap_or("<none>")
        ));
        ui.label(format!("Mic active: {}", session.mic_active));
        ui.label(format!("Local hour: {:02}:00", session.local_hour));
        ui.label(match hint {
            Some(h) => format!(
                "Active ContextHint: {} -> {:?} (ttl {}s)",
                h.source, h.budget_override, h.ttl_secs
            ),
            None => "Active ContextHint: <none>".to_owned(),
        });

        ui.separator();
        ui.heading("Automation Rules");
        let mut rules = self.shared.lock().unwrap().rules.clone();

        ui.checkbox(&mut rules.enabled, "Enable user-session ContextHint automation");
        ui.checkbox(&mut rules.mic_active_quiet, "Force Quiet budget while microphone is active");
        ui.checkbox(&mut rules.quiet_hours_enabled, "Enable Quiet Hours window");

        ui.horizontal(|ui| {
            ui.label("Quiet hours start (0-23):");
            ui.add(egui::DragValue::new(&mut rules.quiet_hours_start_hour).range(0..=23));
            ui.label("end (0-23):");
            ui.add(egui::DragValue::new(&mut rules.quiet_hours_end_hour).range(0..=23));
            ui.label("Hint TTL (s):");
            ui.add(egui::DragValue::new(&mut rules.ttl_secs).range(5..=300));
        });

        ui.add_space(6.0);
        ui.label("Quiet apps (comma-separated exe names, e.g. zoom.exe, teams.exe):");
        ui.text_edit_singleline(&mut self.quiet_apps_text);

        ui.label("Uncapped apps (comma-separated exe names, e.g. blender.exe, rustc.exe):");
        ui.text_edit_singleline(&mut self.uncapped_apps_text);

        rules.quiet_apps = parse_csv_list(&self.quiet_apps_text);
        rules.uncapped_apps = parse_csv_list(&self.uncapped_apps_text);
        self.shared.lock().unwrap().rules = rules.clone();

        ui.add_space(8.0);
        if ui.button("Save Rules").clicked() {
            self.rules_feedback = Some(match rules.save() {
                Ok(p) => format!("Saved rules to {}", p.display()),
                Err(e) => format!("Failed to save rules: {e}"),
            });
        }

        if let Some(fb) = &self.rules_feedback {
            ui.label(fb);
        }
    }
}

impl eframe::App for TrayApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_tray_events(ctx);
        self.sync_tray_visuals();

        if ctx.input(|i| i.viewport().close_requested()) {
            let quitting = self.shared.lock().unwrap().quitting;
            if !quitting {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                self.shared.lock().unwrap().window_visible = false;
            }
        }

        ctx.request_repaint_after(Duration::from_millis(250));

        if !self.shared.lock().unwrap().window_visible {
            return;
        }

        egui::TopBottomPanel::top("tabs").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.tab, ActiveTab::Dashboard, "Dashboard");
                ui.selectable_value(&mut self.tab, ActiveTab::CurveEditor, "Curve Editor");
                ui.selectable_value(&mut self.tab, ActiveTab::Automation, "Automation");
            });
        });

        egui::CentralPanel::default().show(ctx, |ui| match self.tab {
            ActiveTab::Dashboard => self.draw_dashboard(ui),
            ActiveTab::CurveEditor => self.draw_curve_editor(ui),
            ActiveTab::Automation => self.draw_automation(ui),
        });
    }
}

fn load_daemon_config_or_default() -> DaemonConfig {
    let Ok(raw) = std::fs::read_to_string(DAEMON_CONFIG_PATH) else {
        return DaemonConfig::default();
    };
    DaemonConfig::from_toml_str(&raw).unwrap_or_default()
}

fn parse_csv_list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn draw_curve_plot(
    ui: &mut egui::Ui,
    quiet: &FanCurve,
    max: &FanCurve,
    blended: &FanCurve,
    max_speed: u8,
    cpu_temp: Option<u8>,
) {
    let desired = egui::vec2(ui.available_width().max(320.0), 190.0);
    let (rect, _) = ui.allocate_exact_size(desired, egui::Sense::hover());
    let painter = ui.painter_at(rect);

    painter.rect_filled(rect, 4.0, egui::Color32::from_gray(24));
    painter.rect_stroke(
        rect,
        4.0,
        egui::Stroke::new(1.0_f32, egui::Color32::from_gray(60)),
        egui::StrokeKind::Outside,
    );

    let to_screen = |temp: f32, speed: f32| -> egui::Pos2 {
        let x_norm = ((temp - 30.0) / 70.0).clamp(0.0, 1.0);
        let y_norm = (speed / max_speed.max(1) as f32).clamp(0.0, 1.0);
        egui::pos2(
            rect.left() + 12.0 + x_norm * (rect.width() - 24.0),
            rect.bottom() - 12.0 - y_norm * (rect.height() - 24.0),
        )
    };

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
        egui::Stroke::new(1.5_f32, egui::Color32::from_rgb(32, 178, 140)),
    ));
    painter.add(egui::Shape::line(
        curve_points(max),
        egui::Stroke::new(1.5_f32, egui::Color32::from_rgb(245, 158, 11)),
    ));
    painter.add(egui::Shape::line(
        curve_points(blended),
        egui::Stroke::new(2.0_f32, egui::Color32::from_rgb(56, 152, 236)),
    ));

    if let Some(t) = cpu_temp {
        let x = to_screen(t as f32, 0.0).x;
        painter.line_segment(
            [egui::pos2(x, rect.top() + 6.0), egui::pos2(x, rect.bottom() - 6.0)],
            egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(239, 68, 68)),
        );
    }
}
