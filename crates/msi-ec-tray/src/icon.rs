//! Programmatic 32x32 RGBA radial-gauge tray icons and 64x64 window icon.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayVisualState {
    Disconnected,
    Quiet,
    Balanced,
    Uncapped,
    CoolerBoost,
    Auto,
    /// Daemon in read-only Standby Mode (unsupported board, onboarding pending).
    Standby,
}

/// Standby amber (#F59E0B).
pub const STANDBY_AMBER: [u8; 3] = [245, 158, 11];

fn lerp_rgb(a: [u8; 3], b: [u8; 3], t: f32) -> [u8; 3] {
    let t = t.clamp(0.0, 1.0);
    [
        (a[0] as f32 + (b[0] as f32 - a[0] as f32) * t).round() as u8,
        (a[1] as f32 + (b[1] as f32 - a[1] as f32) * t).round() as u8,
        (a[2] as f32 + (b[2] as f32 - a[2] as f32) * t).round() as u8,
    ]
}

/// Tray icon edge length (pixels).
pub const TRAY_ICON_SIZE: u32 = 32;

/// Generates a 32x32 RGBA radial-gauge tray icon with high contrast on light or dark taskbars.
pub fn build_tray_icon(state: TrayVisualState) -> Result<tray_icon::Icon, String> {
    tray_icon::Icon::from_rgba(tray_icon_rgba(state), TRAY_ICON_SIZE, TRAY_ICON_SIZE)
        .map_err(|e| format!("icon build failed: {e}"))
}

/// Raw 32x32 RGBA pixels of the tray icon for `state`.
pub fn tray_icon_rgba(state: TrayVisualState) -> Vec<u8> {
    const SIZE: u32 = TRAY_ICON_SIZE;
    let mut rgba = Vec::with_capacity((SIZE * SIZE * 4) as usize);

    let center = (SIZE as f32 - 1.0) / 2.0;
    for y in 0..SIZE {
        for x in 0..SIZE {
            let dx = x as f32 - center;
            let dy = y as f32 - center;
            let dist = (dx * dx + dy * dy).sqrt();
            let angle_deg = dy.atan2(dx).to_degrees();
            // 270° clockwise sweep starting at 135° (bottom-left) leaving a 90° notch at bottom.
            let cw_deg = (angle_deg - 135.0).rem_euclid(360.0);

            if dist > 15.0 {
                rgba.extend_from_slice(&[0, 0, 0, 0]);
                continue;
            }

            // Outer dark backing disc for crisp edges on both light & dark taskbars.
            let alpha = if dist > 13.8 {
                ((15.0 - dist) / 1.2 * 255.0).clamp(0.0, 255.0) as u8
            } else {
                255
            };

            let rgb = match state {
                TrayVisualState::Disconnected => {
                    if (7.5..=12.0).contains(&dist) {
                        [100, 116, 139] // #64748B hollow slate ring
                    } else {
                        [24, 28, 36] // #181C24
                    }
                }
                TrayVisualState::Quiet | TrayVisualState::Balanced | TrayVisualState::Uncapped => {
                    if (7.2..=12.2).contains(&dist) && cw_deg <= 270.0 {
                        let frac = cw_deg / 270.0;
                        let (limit, active_rgb) = match state {
                            TrayVisualState::Quiet => (1.0 / 3.0, [32, 178, 140]), // #20B28C
                            TrayVisualState::Balanced => (2.0 / 3.0, [56, 152, 236]), // #3898EC
                            TrayVisualState::Uncapped => (1.0, [245, 158, 11]),    // #F59E0B
                            _ => unreachable!(),
                        };
                        if frac <= limit {
                            active_rgb
                        } else {
                            [43, 50, 64] // #2B3240 inactive track
                        }
                    } else {
                        [24, 28, 36]
                    }
                }
                TrayVisualState::CoolerBoost => {
                    if dist <= 5.0 {
                        [254, 202, 202] // bright crimson-white turbo core
                    } else if (7.2..=12.4).contains(&dist) {
                        [239, 68, 68] // #EF4444
                    } else {
                        [24, 28, 36]
                    }
                }
                TrayVisualState::Auto => {
                    if dist <= 4.5 {
                        [34, 211, 238] // #22D3EE center auto dot
                    } else if (7.2..=12.4).contains(&dist) {
                        let t = (angle_deg.to_radians().cos() + 1.0) * 0.5;
                        lerp_rgb([34, 211, 238], [139, 92, 246], t) // #22D3EE -> #8B5CF6
                    } else {
                        [24, 28, 36]
                    }
                }
                TrayVisualState::Standby => {
                    // Full amber ring with an amber "standby" dot: no gauge
                    // sweep, so it never reads as a noise budget.
                    if dist <= 3.8 || (7.5..=12.0).contains(&dist) {
                        STANDBY_AMBER
                    } else {
                        [24, 28, 36]
                    }
                }
            };

            rgba.extend_from_slice(&[rgb[0], rgb[1], rgb[2], alpha]);
        }
    }

    rgba
}

/// Generates a 64x64 RGBA window/app icon (rounded dark-slate tile with teal-to-oxide arc).
pub fn build_window_icon() -> eframe::egui::IconData {
    const SIZE: u32 = 64;
    let mut rgba = Vec::with_capacity((SIZE * SIZE * 4) as usize);
    let center = (SIZE as f32 - 1.0) / 2.0;
    let corner_r = 12.0_f32;
    let half = 30.0_f32;

    for y in 0..SIZE {
        for x in 0..SIZE {
            let dx = x as f32 - center;
            let dy = y as f32 - center;

            // Signed distance to rounded square.
            let qx = dx.abs() - (half - corner_r);
            let qy = dy.abs() - (half - corner_r);
            let sd =
                (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt() + qx.max(qy).min(0.0) - corner_r;

            if sd > 1.0 {
                rgba.extend_from_slice(&[0, 0, 0, 0]);
                continue;
            }
            let alpha = if sd > 0.0 {
                ((1.0 - sd) * 255.0).clamp(0.0, 255.0) as u8
            } else {
                255
            };

            let dist = (dx * dx + dy * dy).sqrt();
            let angle_deg = dy.atan2(dx).to_degrees();
            let cw_deg = (angle_deg - 135.0).rem_euclid(360.0);

            let rgb = if dist <= 5.5 {
                [249, 115, 22] // #F97316 oxide-orange core dot
            } else if (13.0..=20.0).contains(&dist) && cw_deg <= 270.0 {
                let t = cw_deg / 270.0;
                lerp_rgb([32, 178, 140], [249, 115, 22], t) // #20B28C -> #F97316
            } else if (13.0..=20.0).contains(&dist) {
                [38, 46, 62]
            } else {
                [22, 27, 36] // #161B24 rounded tile
            };

            rgba.extend_from_slice(&[rgb[0], rgb[1], rgb[2], alpha]);
        }
    }

    eframe::egui::IconData {
        rgba,
        width: SIZE,
        height: SIZE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_icons_for_all_states() {
        for state in [
            TrayVisualState::Disconnected,
            TrayVisualState::Quiet,
            TrayVisualState::Balanced,
            TrayVisualState::Uncapped,
            TrayVisualState::CoolerBoost,
            TrayVisualState::Auto,
            TrayVisualState::Standby,
        ] {
            assert!(build_tray_icon(state).is_ok());
            assert_eq!(
                tray_icon_rgba(state).len(),
                (TRAY_ICON_SIZE * TRAY_ICON_SIZE * 4) as usize
            );
        }
    }

    #[test]
    fn standby_icon_is_distinct_amber() {
        let standby = tray_icon_rgba(TrayVisualState::Standby);
        assert!(build_tray_icon(TrayVisualState::Standby).is_ok());
        // Centre pixel (15, 15) is the amber standby dot.
        let i = ((15 * TRAY_ICON_SIZE + 15) * 4) as usize;
        assert_eq!(&standby[i..i + 3], &STANDBY_AMBER);
        assert_eq!(standby[i + 3], 255);
        for other in [
            TrayVisualState::Disconnected,
            TrayVisualState::Uncapped,
            TrayVisualState::Auto,
        ] {
            assert_ne!(standby, tray_icon_rgba(other), "{other:?}");
        }
    }

    #[test]
    fn auto_icon_has_no_9_oclock_seam() {
        let auto = tray_icon_rgba(TrayVisualState::Auto);
        // Compare two adjacent ring pixels across the 9-o'clock line (x=5, y=15 vs y=16).
        let idx_a = ((15 * TRAY_ICON_SIZE + 5) * 4) as usize;
        let idx_b = ((16 * TRAY_ICON_SIZE + 5) * 4) as usize;
        for ch in 0..3 {
            let diff = auto[idx_a + ch].abs_diff(auto[idx_b + ch]);
            assert!(
                diff <= 8,
                "expected smooth gradient across 9-o'clock seam, channel {ch} diff={diff}"
            );
        }
    }

    #[test]
    fn builds_window_icon() {
        let icon = build_window_icon();
        assert_eq!(icon.width, 64);
        assert_eq!(icon.height, 64);
        assert_eq!(icon.rgba.len(), 64 * 64 * 4);
    }
}
