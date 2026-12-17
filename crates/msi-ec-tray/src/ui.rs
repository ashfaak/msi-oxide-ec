//! `eframe`/`egui` 3-tab UI: Dashboard (with 4-stop Profile Slider ending on `Auto`),
//! Anchor Curve Editor, and Automation Rules.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use eframe::egui;
use msi_ec_core::{blend_curves, BoardProfile, DaemonConfig, FanCurve};
use msi_ec_protocol::{
    ContextHint, NoiseBudget, OverrideDuration, Request, Response, ShiftMode, StatusSnapshot,
};

use crate::icon::{build_tray_icon, TrayVisualState};
use crate::pipe_client;
use crate::rules::{SessionContext, TrayRulesConfig};

pub const DAEMON_CONFIG_PATH: &str = r"C:\ProgramData\msi-oxide-ec\config.toml";

const BG_CANVAS: egui::Color32 = egui::Color32::from_rgb(20, 23, 31); // #14171F
const BG_CARD: egui::Color32 = egui::Color32::from_rgb(28, 33, 44); // #1C212C
const BG_WELL: egui::Color32 = egui::Color32::from_rgb(24, 28, 38); // #181C26
const BORDER_SUBTLE: egui::Color32 = egui::Color32::from_rgb(42, 49, 64); // #2A3140
const TEXT_PRIMARY: egui::Color32 = egui::Color32::from_rgb(230, 236, 245); // #E6ECF5
const TEXT_MUTED: egui::Color32 = egui::Color32::from_rgb(139, 149, 168); // #8B95A8

const COL_QUIET: egui::Color32 = egui::Color32::from_rgb(32, 178, 140); // #20B28C
const COL_BALANCED: egui::Color32 = egui::Color32::from_rgb(56, 152, 236); // #3898EC
const COL_UNCAPPED: egui::Color32 = egui::Color32::from_rgb(245, 158, 11); // #F59E0B
const COL_AUTO: egui::Color32 = egui::Color32::from_rgb(34, 211, 238); // #22D3EE
const COL_BOOST: egui::Color32 = egui::Color32::from_rgb(239, 68, 68); // #EF4444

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
    Indefinite,
    Mins30,
    Hour1,
    UntilIdle,
}

impl OverrideChoice {
    pub fn to_duration(self) -> OverrideDuration {
        match self {
            OverrideChoice::Indefinite => OverrideDuration::Indefinite,
            OverrideChoice::Mins30 => OverrideDuration::ForSecs(1800),
            OverrideChoice::Hour1 => OverrideDuration::ForSecs(3600),
            OverrideChoice::UntilIdle => OverrideDuration::UntilIdle,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            OverrideChoice::Indefinite => "Indefinite",
            OverrideChoice::Mins30 => "30m",
            OverrideChoice::Hour1 => "1h",
            OverrideChoice::UntilIdle => "Until Idle",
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

#[derive(Clone)]
pub struct TrayMenuIds {
    pub id_open: tray_icon::menu::MenuId,
    pub id_auto: tray_icon::menu::MenuId,
    pub id_quiet: tray_icon::menu::MenuId,
    pub id_balanced: tray_icon::menu::MenuId,
    pub id_uncapped: tray_icon::menu::MenuId,
    pub id_cooler_boost: tray_icon::menu::MenuId,
    pub id_quit: tray_icon::menu::MenuId,
}

pub struct TrayHandles {
    pub tray_icon: tray_icon::TrayIcon,
    pub ids: TrayMenuIds,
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
    pub hwnd: Option<isize>,
    pub egui_ctx: Option<egui::Context>,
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
            hwnd: None,
            egui_ctx: None,
        }
    }

    pub fn visual_state(&self) -> TrayVisualState {
        let Some(st) = &self.latest_status else {
            return TrayVisualState::Disconnected;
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
        SetForegroundWindow, ShowWindowAsync, SW_SHOWNORMAL,
    };
    if let Some(h) = hwnd {
        // SAFETY: `h` is the application's own top-level HWND from CreationContext.
        unsafe {
            let hwnd = HWND(h as *mut _);
            let _ = ShowWindowAsync(hwnd, SW_SHOWNORMAL);
            let _ = SetForegroundWindow(hwnd);
        }
    }
}

#[cfg(not(windows))]
pub fn win32_show_window(_hwnd: Option<isize>) {}

#[cfg(windows)]
pub fn win32_hide_window(hwnd: Option<isize>) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{ShowWindowAsync, SW_HIDE};
    if let Some(h) = hwnd {
        // SAFETY: `h` is the application's own top-level HWND from CreationContext.
        unsafe {
            let _ = ShowWindowAsync(HWND(h as *mut _), SW_HIDE);
        }
    }
}

#[cfg(not(windows))]
pub fn win32_hide_window(_hwnd: Option<isize>) {}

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

fn configure_visuals(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = BG_CANVAS;
    visuals.window_fill = BG_CARD;
    visuals.faint_bg_color = BG_WELL;
    visuals.extreme_bg_color = BG_CANVAS;
    visuals.override_text_color = Some(TEXT_PRIMARY);
    visuals.window_stroke = egui::Stroke::new(1.0_f32, BORDER_SUBTLE);
    visuals.widgets.noninteractive.bg_fill = BG_CARD;
    visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0_f32, BORDER_SUBTLE);
    visuals.widgets.noninteractive.corner_radius = egui::CornerRadius::same(8);
    visuals.widgets.inactive.bg_fill = egui::Color32::from_rgb(36, 43, 58);
    visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0_f32, BORDER_SUBTLE);
    visuals.widgets.inactive.corner_radius = egui::CornerRadius::same(6);
    visuals.widgets.hovered.bg_fill = egui::Color32::from_rgb(46, 55, 74);
    visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0_f32, COL_BALANCED);
    visuals.widgets.hovered.corner_radius = egui::CornerRadius::same(6);
    visuals.widgets.active.bg_fill = egui::Color32::from_rgb(54, 66, 88);
    visuals.widgets.active.corner_radius = egui::CornerRadius::same(6);
    visuals.selection.bg_fill = egui::Color32::from_rgba_unmultiplied(56, 152, 236, 70);
    visuals.selection.stroke = egui::Stroke::new(1.0_f32, COL_BALANCED);
    ctx.set_visuals(visuals);
}

fn card_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(BG_CARD)
        .stroke(egui::Stroke::new(1.0_f32, BORDER_SUBTLE))
        .corner_radius(egui::CornerRadius::same(8))
        .inner_margin(egui::Margin::same(12))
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
    top_up_target_input: u8,
    override_choice: OverrideChoice,
    start_at_login: bool,
    hide_after_first_frame: bool,
    frames_rendered: u32,
}

impl TrayApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        shared: Arc<Mutex<SharedState>>,
        tray: Option<TrayHandles>,
        start_minimized: bool,
    ) -> Self {
        configure_visuals(&cc.egui_ctx);

        let hwnd = raw_window_handle::HasWindowHandle::window_handle(cc)
            .ok()
            .and_then(|h| match h.as_raw() {
                raw_window_handle::RawWindowHandle::Win32(w) => Some(w.hwnd.get()),
                _ => None,
            });

        let daemon_cfg = load_daemon_config_or_default();
        let (quiet_apps_text, uncapped_apps_text) = {
            let mut guard = shared.lock().unwrap();
            guard.hwnd = hwnd;
            guard.egui_ctx = Some(cc.egui_ctx.clone());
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
            top_up_target_input: 100,
            override_choice: OverrideChoice::Indefinite,
            start_at_login: crate::startup::is_startup_enabled(),
            hide_after_first_frame: start_minimized,
            frames_rendered: 0,
        }
    }

    fn handle_startup_toggle(&mut self, ui: &mut egui::Ui, label: &str) {
        if ui.checkbox(&mut self.start_at_login, label).changed() {
            match crate::startup::set_startup_enabled(self.start_at_login) {
                Ok(msg) => {
                    self.shared.lock().unwrap().last_action_msg = Some(msg);
                }
                Err(e) => {
                    self.start_at_login = !self.start_at_login;
                    self.shared.lock().unwrap().last_action_msg =
                        Some(format!("Startup setting failed: {e}"));
                }
            }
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
            Ok(Response::Applied(receipt)) | Ok(Response::Verified(receipt)) => {
                let refreshed = pipe_client::call_ok(&pipe, &Request::GetStatus);
                if let Ok(Response::Status(st)) = refreshed {
                    let mut g = self.shared.lock().unwrap();
                    g.latest_status = Some(st);
                    g.last_error = None;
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
            Ok(other) => format!("{label}: {other:?}"),
            Err(e) => format!("{label} failed: {e}"),
        };
        let mut g = self.shared.lock().unwrap();
        g.last_action_msg = Some(msg);
    }

    fn apply_slider_stop(&self, stop: u8) {
        match stop {
            0 => self.send_command(
                Request::SetNoiseBudget {
                    budget: NoiseBudget::Quiet,
                    duration: Some(self.override_choice.to_duration()),
                },
                "Profile Quiet",
            ),
            1 => self.send_command(
                Request::SetNoiseBudget {
                    budget: NoiseBudget::Balanced,
                    duration: Some(self.override_choice.to_duration()),
                },
                "Profile Balanced",
            ),
            2 => self.send_command(
                Request::SetNoiseBudget {
                    budget: NoiseBudget::Uncapped,
                    duration: Some(self.override_choice.to_duration()),
                },
                "Profile Uncapped",
            ),
            _ => self.send_command(Request::SetAutoMode, "Profile Auto"),
        }
    }

    fn sync_tray_visuals(&mut self) {
        let (visual_state, tooltip) = {
            let g = self.shared.lock().unwrap();
            let vs = g.visual_state();
            let tip = match &g.latest_status {
                Some(st) => {
                    let mode = if st.telemetry.cooler_boost {
                        "Cooler Boost"
                    } else if st.auto_mode_enabled {
                        "Auto"
                    } else {
                        match st.noise_budget {
                            NoiseBudget::Quiet => "Quiet",
                            NoiseBudget::Balanced => "Balanced",
                            NoiseBudget::Uncapped => "Uncapped",
                        }
                    };
                    format!(
                        "Oxide EC: {mode} | {}°C | {} RPM | {:?}",
                        st.telemetry.cpu_temp_c, st.telemetry.fan_rpm, st.telemetry.shift_mode
                    )
                }
                None => "Oxide EC: disconnected".to_owned(),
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

    fn draw_header(&mut self, ui: &mut egui::Ui, status: Option<&StatusSnapshot>) {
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
                    .color(TEXT_PRIMARY),
            );

            ui.add_space(16.0);
            ui.selectable_value(&mut self.tab, ActiveTab::Dashboard, "Dashboard");
            ui.selectable_value(&mut self.tab, ActiveTab::CurveEditor, "Curves");
            ui.selectable_value(&mut self.tab, ActiveTab::Automation, "Automation");

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let (pill_text, pill_col) = match status {
                    Some(st) => {
                        let verified = st
                            .last_receipt
                            .as_ref()
                            .map(|r| r.verified)
                            .unwrap_or(true);
                        let fw = st
                            .telemetry
                            .firmware
                            .chars()
                            .take(7)
                            .collect::<String>();
                        if verified {
                            (format!("● Verified • {fw}"), COL_QUIET)
                        } else {
                            (format!("● Mismatch • {fw}"), COL_UNCAPPED)
                        }
                    }
                    None => ("● Disconnected".to_owned(), TEXT_MUTED),
                };
                egui::Frame::new()
                    .fill(BG_WELL)
                    .stroke(egui::Stroke::new(1.0_f32, BORDER_SUBTLE))
                    .corner_radius(egui::CornerRadius::same(12))
                    .inner_margin(egui::Margin::symmetric(10, 4))
                    .show(ui, |ui| {
                        ui.label(egui::RichText::new(pill_text).size(11.5).color(pill_col));
                    });
            });
        });
    }

    fn draw_footer(
        &self,
        ui: &mut egui::Ui,
        status: Option<&StatusSnapshot>,
        last_action: Option<&str>,
    ) {
        ui.horizontal(|ui| {
            let summary = if let Some(msg) = last_action {
                msg.to_owned()
            } else if let Some(st) = status {
                format!(
                    "{:?} • Shift: {:?} • {}",
                    st.presence, st.telemetry.shift_mode, st.reason
                )
            } else {
                "Waiting for msi-oxide-ec pipe...".to_owned()
            };
            ui.label(egui::RichText::new(summary).size(11.5).color(TEXT_MUTED));

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Verify EC").clicked() {
                    self.send_command(Request::VerifyState, "Verify EC");
                }
            });
        });
    }

    fn draw_dashboard(&mut self, ui: &mut egui::Ui) {
        let (status, last_err) = {
            let g = self.shared.lock().unwrap();
            (g.latest_status.clone(), g.last_error.clone())
        };

        if let Some(err) = last_err {
            ui.colored_label(COL_BOOST, format!("Pipe status: {err}"));
            ui.add_space(6.0);
        }

        let Some(st) = status else {
            card_frame().show(ui, |ui| {
                ui.label("Waiting for telemetry from msi-oxide-ec daemon...");
                ui.add_space(6.0);
                if ui.button("Retry Now").clicked() {
                    self.send_command(Request::GetStatus, "GetStatus");
                }
            });
            return;
        };

        // 1. 3-column telemetry row.
        ui.columns(3, |cols| {
            card_frame().show(&mut cols[0], |ui| {
                ui.label(egui::RichText::new("CPU").size(11.5).color(TEXT_MUTED));
                ui.label(
                    egui::RichText::new(format!("{} °C", st.telemetry.cpu_temp_c))
                        .size(22.0)
                        .strong(),
                );
                let frac = (st.telemetry.cpu_temp_c as f32 / 100.0).clamp(0.0, 1.0);
                let col = if st.telemetry.cpu_temp_c >= 85 {
                    COL_BOOST
                } else if st.telemetry.cpu_temp_c >= 70 {
                    COL_UNCAPPED
                } else {
                    COL_QUIET
                };
                draw_thin_bar(ui, frac, col);
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new(format!("Load {:.0}%", st.telemetry.cpu_util_pct))
                        .size(11.5)
                        .color(TEXT_MUTED),
                );
            });

            card_frame().show(&mut cols[1], |ui| {
                ui.label(egui::RichText::new("Fan").size(11.5).color(TEXT_MUTED));
                ui.label(
                    egui::RichText::new(format!("{} RPM", st.telemetry.fan_rpm))
                        .size(22.0)
                        .strong(),
                );
                let frac = (st.telemetry.fan_pct as f32 / 100.0).clamp(0.0, 1.0);
                draw_thin_bar(ui, frac, COL_BALANCED);
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new(format!(
                        "Blend {:.0}% • {:?}",
                        st.blend_t * 100.0,
                        st.telemetry.fan_mode
                    ))
                    .size(11.5)
                    .color(TEXT_MUTED),
                );
            });

            card_frame().show(&mut cols[2], |ui| {
                ui.label(egui::RichText::new("Power").size(11.5).color(TEXT_MUTED));
                ui.label(
                    egui::RichText::new(format!(
                        "{} • {}%",
                        if st.telemetry.ac_online { "AC" } else { "Battery" },
                        st.telemetry.battery_pct
                    ))
                    .size(22.0)
                    .strong(),
                );
                ui.horizontal(|ui| {
                    let cap_str = st
                        .telemetry
                        .charge_limit_pct
                        .map(|p| format!("Cap {p}%"))
                        .unwrap_or_else(|| "Cap n/a".to_owned());
                    ui.label(egui::RichText::new(cap_str).size(11.5).color(TEXT_MUTED));
                    if st.top_up_active {
                        if ui.small_button("Cancel Top-Up").clicked() {
                            self.send_command(Request::CancelTopUp, "Cancel Top-Up");
                        }
                    } else {
                        ui.add(
                            egui::DragValue::new(&mut self.top_up_target_input)
                                .range(50..=100)
                                .suffix("%"),
                        );
                        if ui.small_button("Top-Up").clicked() {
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
                ui.label(
                    egui::RichText::new(format!("{} mW", st.telemetry.charge_rate_mw))
                        .size(11.0)
                        .color(TEXT_MUTED),
                );
            });
        });

        ui.add_space(10.0);

        // 2. Hero Profile Card with 4-stop slider (Quiet — Balanced — Uncapped — Auto).
        card_frame().show(ui, |ui| {
            let active_stop = profile_slider_stop(&st);
            let (badge_text, badge_col) = match active_stop {
                0 => ("Quiet", COL_QUIET),
                1 => ("Balanced", COL_BALANCED),
                2 => ("Uncapped", COL_UNCAPPED),
                _ => ("Auto", COL_AUTO),
            };

            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("Profile").size(15.0).strong());
                ui.add_space(8.0);
                egui::Frame::new()
                    .fill(BG_WELL)
                    .stroke(egui::Stroke::new(1.0_f32, badge_col))
                    .corner_radius(egui::CornerRadius::same(10))
                    .inner_margin(egui::Margin::symmetric(8, 2))
                    .show(ui, |ui| {
                        ui.label(egui::RichText::new(badge_text).size(11.5).color(badge_col));
                    });
                if let Some(rem) = st.active_override_remaining_secs {
                    ui.label(
                        egui::RichText::new(format!("({}m {}s left)", rem / 60, rem % 60))
                            .size(11.5)
                            .color(TEXT_MUTED),
                    );
                }
            });

            ui.add_space(8.0);
            if let Some(new_stop) = draw_profile_slider(ui, active_stop) {
                self.apply_slider_stop(new_stop);
            }

            let caption = match active_stop {
                0 => "Quiet — caps fan RPM and scales down power first under heat.",
                1 => "Balanced — stays quiet at idle and ramps smoothly under sustained load.",
                2 => "Uncapped — prioritizes full thermal headroom over fan noise.",
                _ => "Auto Fan & Power — dynamically blending Quiet ↔ Max curves.",
            };
            ui.label(egui::RichText::new(caption).size(12.0).color(TEXT_MUTED));

            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("Override:").size(12.0).color(TEXT_MUTED));
                for choice in [
                    OverrideChoice::Indefinite,
                    OverrideChoice::Mins30,
                    OverrideChoice::Hour1,
                    OverrideChoice::UntilIdle,
                ] {
                    ui.selectable_value(&mut self.override_choice, choice, choice.label());
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let cb_on = st.telemetry.cooler_boost;
                    let btn = egui::Button::new(
                        egui::RichText::new(if cb_on {
                            "Cooler Boost: ON"
                        } else {
                            "Cooler Boost"
                        })
                        .color(if cb_on { TEXT_PRIMARY } else { COL_BOOST }),
                    )
                    .fill(if cb_on {
                        egui::Color32::from_rgb(153, 27, 27)
                    } else {
                        BG_WELL
                    })
                    .stroke(egui::Stroke::new(1.0_f32, COL_BOOST));
                    if ui.add(btn).clicked() {
                        self.send_command(
                            Request::SetCoolerBoost {
                                enabled: !cb_on,
                                duration: None,
                            },
                            "Cooler Boost",
                        );
                    }
                });
            });
        });

        ui.add_space(10.0);

        // 3. Compact Advanced Card (Shift override & Charge Cap).
        card_frame().show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new("Shift:").size(12.0).color(TEXT_MUTED));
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
                                duration: Some(self.override_choice.to_duration()),
                            },
                            label,
                        );
                    }
                }
                ui.add_space(12.0);
                ui.label(egui::RichText::new("Charge Cap %:").size(12.0).color(TEXT_MUTED));
                ui.add(egui::DragValue::new(&mut self.charge_limit_input).range(50..=100));
                if ui.button("Apply Cap").clicked() {
                    self.send_command(
                        Request::SetChargeLimit {
                            percent: self.charge_limit_input,
                        },
                        "Set Charge Limit",
                    );
                }
                ui.add_space(12.0);
                self.handle_startup_toggle(ui, "Start with Windows");
            });
        });
    }

    fn draw_curve_editor(&mut self, ui: &mut egui::Ui) {
        let board = BoardProfile::ms_14c4();
        card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label("Anchor:");
                ui.selectable_value(
                    &mut self.curve_target,
                    CurveTarget::QuietAnchor,
                    "Quiet Anchor (t=0.0)",
                );
                ui.selectable_value(
                    &mut self.curve_target,
                    CurveTarget::MaxAnchor,
                    "Max Anchor (t=1.0)",
                );
                ui.add_space(16.0);
                ui.label("Preview Blend:");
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

            ui.add_space(6.0);
            draw_curve_plot(
                ui,
                &self.daemon_cfg.quiet_anchor,
                &self.daemon_cfg.max_anchor,
                &blended,
                board.max_speed,
                cpu_temp,
            );
        });

        ui.add_space(10.0);

        card_frame().show(ui, |ui| {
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
                if ui.button("Reload").clicked() {
                    self.daemon_cfg = load_daemon_config_or_default();
                    self.curve_feedback =
                        Some("Reloaded config from disk (or defaults).".to_owned());
                }
                let save_btn = egui::Button::new(
                    egui::RichText::new("Save & Reload").color(TEXT_PRIMARY),
                )
                .fill(egui::Color32::from_rgb(30, 96, 160));
                if ui.add(save_btn).clicked() {
                    self.curve_feedback = Some(self.save_and_reload_config(&board));
                }
            });

            if let Some(fb) = &self.curve_feedback {
                ui.add_space(6.0);
                ui.label(egui::RichText::new(fb).size(12.0).color(TEXT_MUTED));
            }
        });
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
        card_frame().show(ui, |ui| {
            ui.label(egui::RichText::new("Windows Startup").size(14.0).strong());
            ui.add_space(4.0);
            self.handle_startup_toggle(ui, "Start Oxide EC with Windows (minimized to tray)");
        });

        ui.add_space(10.0);

        let (session, hint) = {
            let g = self.shared.lock().unwrap();
            (g.last_session.clone(), g.last_hint.clone())
        };

        card_frame().show(ui, |ui| {
            ui.label(egui::RichText::new("Live Session Sensors").size(14.0).strong());
            ui.add_space(4.0);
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
        });

        ui.add_space(10.0);

        card_frame().show(ui, |ui| {
            ui.label(egui::RichText::new("Automation Rules").size(14.0).strong());
            ui.add_space(4.0);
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
                ui.label(egui::RichText::new(fb).size(12.0).color(TEXT_MUTED));
            }
        });
    }
}

impl eframe::App for TrayApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.sync_tray_visuals();

        if ctx.input(|i| i.viewport().close_requested()) {
            let (quitting, hwnd) = {
                let g = self.shared.lock().unwrap();
                (g.quitting, g.hwnd)
            };
            if !quitting {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                self.shared.lock().unwrap().window_visible = false;
                win32_hide_window(hwnd);
            }
        }

        if self.hide_after_first_frame && self.frames_rendered >= 1 {
            self.hide_after_first_frame = false;
            let hwnd = {
                let mut g = self.shared.lock().unwrap();
                g.window_visible = false;
                g.hwnd
            };
            win32_hide_window(hwnd);
        }
        self.frames_rendered = self.frames_rendered.saturating_add(1);

        let (status_snap, last_action) = {
            let g = self.shared.lock().unwrap();
            (g.latest_status.clone(), g.last_action_msg.clone())
        };

        // Always render panels so eframe never presents an uninitialized black framebuffer.
        egui::TopBottomPanel::top("header")
            .frame(
                egui::Frame::new()
                    .fill(BG_CANVAS)
                    .inner_margin(egui::Margin::symmetric(14, 10)),
            )
            .show(ctx, |ui| {
                self.draw_header(ui, status_snap.as_ref());
            });

        egui::TopBottomPanel::bottom("footer")
            .frame(
                egui::Frame::new()
                    .fill(BG_CANVAS)
                    .inner_margin(egui::Margin::symmetric(14, 8)),
            )
            .show(ctx, |ui| {
                self.draw_footer(ui, status_snap.as_ref(), last_action.as_deref());
            });

        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(BG_CANVAS)
                    .inner_margin(egui::Margin::symmetric(14, 6)),
            )
            .show(ctx, |ui| match self.tab {
                ActiveTab::Dashboard => self.draw_dashboard(ui),
                ActiveTab::CurveEditor => self.draw_curve_editor(ui),
                ActiveTab::Automation => self.draw_automation(ui),
            });

        if self.shared.lock().unwrap().window_visible {
            ctx.request_repaint_after(Duration::from_millis(500));
        }
    }
}

fn draw_thin_bar(ui: &mut egui::Ui, frac: f32, color: egui::Color32) {
    let desired = egui::vec2(ui.available_width().max(60.0), 5.0);
    let (rect, _) = ui.allocate_exact_size(desired, egui::Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 2.5, BG_WELL);
    let fill_rect = egui::Rect::from_min_size(
        rect.min,
        egui::vec2(rect.width() * frac.clamp(0.0, 1.0), rect.height()),
    );
    painter.rect_filled(fill_rect, 2.5, color);
}

/// Renders a 4-stop stepped profile slider (`Quiet` — `Balanced` — `Uncapped` — `Auto`).
/// Returns `Some(stop)` when the user clicks a stop or finishes dragging onto a new stop.
fn draw_profile_slider(ui: &mut egui::Ui, active_stop: u8) -> Option<u8> {
    let desired = egui::vec2(ui.available_width().max(260.0), 46.0);
    let (rect, response) = ui.allocate_exact_size(desired, egui::Sense::click_and_drag());
    let painter = ui.painter_at(rect);

    let pad_x = 28.0_f32;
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

    // Base track.
    painter.line_segment(
        [egui::pos2(left_x, track_y), egui::pos2(right_x, track_y)],
        egui::Stroke::new(4.0_f32, BG_WELL),
    );
    // Active filled track segment.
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
            if is_selected { col } else { BORDER_SUBTLE },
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
            if is_selected { TEXT_PRIMARY } else { TEXT_MUTED },
        );
    }

    commit_stop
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
    let desired = egui::vec2(ui.available_width().max(320.0), 195.0);
    let (rect, _) = ui.allocate_exact_size(desired, egui::Sense::hover());
    let painter = ui.painter_at(rect);

    painter.rect_filled(rect, 6.0, BG_WELL);
    painter.rect_stroke(
        rect,
        6.0,
        egui::Stroke::new(1.0_f32, BORDER_SUBTLE),
        egui::StrokeKind::Outside,
    );

    let to_screen = |temp: f32, speed: f32| -> egui::Pos2 {
        let x_norm = ((temp - 30.0) / 70.0).clamp(0.0, 1.0);
        let y_norm = (speed / max_speed.max(1) as f32).clamp(0.0, 1.0);
        egui::pos2(
            rect.left() + 14.0 + x_norm * (rect.width() - 28.0),
            rect.bottom() - 14.0 - y_norm * (rect.height() - 28.0),
        )
    };

    // Subtle background grid at 40/60/80°C and 25/50/75/100%.
    let grid_col = egui::Color32::from_rgb(37, 44, 58); // #252C3A
    for temp in [40.0_f32, 60.0, 80.0] {
        let x = to_screen(temp, 0.0).x;
        painter.line_segment(
            [egui::pos2(x, rect.top() + 8.0), egui::pos2(x, rect.bottom() - 8.0)],
            egui::Stroke::new(1.0_f32, grid_col),
        );
    }
    for pct in [25.0_f32, 50.0, 75.0, 100.0] {
        let y = to_screen(30.0, pct).y;
        painter.line_segment(
            [egui::pos2(rect.left() + 8.0, y), egui::pos2(rect.right() - 8.0, y)],
            egui::Stroke::new(1.0_f32, grid_col),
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

    if let Some(t) = cpu_temp {
        let x = to_screen(t as f32, 0.0).x;
        painter.line_segment(
            [egui::pos2(x, rect.top() + 8.0), egui::pos2(x, rect.bottom() - 8.0)],
            egui::Stroke::new(1.2_f32, COL_BOOST),
        );
    }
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
        }
    }

    #[test]
    fn slider_stop_maps_budgets_and_auto_as_last() {
        assert_eq!(profile_slider_stop(&sample_status(false, NoiseBudget::Quiet)), 0);
        assert_eq!(
            profile_slider_stop(&sample_status(false, NoiseBudget::Balanced)),
            1
        );
        assert_eq!(
            profile_slider_stop(&sample_status(false, NoiseBudget::Uncapped)),
            2
        );
        assert_eq!(profile_slider_stop(&sample_status(true, NoiseBudget::Quiet)), 3);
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
}
