//! Programmatic 32x32 RGBA tray icon generator colored by daemon state.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayVisualState {
    Disconnected,
    Quiet,
    Balanced,
    Uncapped,
    CoolerBoost,
}

impl TrayVisualState {
    fn color(self) -> [u8; 3] {
        match self {
            TrayVisualState::Disconnected => [128, 134, 145],
            TrayVisualState::Quiet => [32, 178, 140],
            TrayVisualState::Balanced => [56, 152, 236],
            TrayVisualState::Uncapped => [245, 158, 11],
            TrayVisualState::CoolerBoost => [239, 68, 68],
        }
    }
}

/// Generates a 32x32 RGBA icon with an anti-aliased outer ring and colored core.
pub fn build_tray_icon(state: TrayVisualState) -> Result<tray_icon::Icon, String> {
    const SIZE: u32 = 32;
    let [r, g, b] = state.color();
    let mut rgba = Vec::with_capacity((SIZE * SIZE * 4) as usize);

    let center = (SIZE as f32 - 1.0) / 2.0;
    for y in 0..SIZE {
        for x in 0..SIZE {
            let dx = x as f32 - center;
            let dy = y as f32 - center;
            let dist = (dx * dx + dy * dy).sqrt();

            if dist <= 9.5 {
                rgba.extend_from_slice(&[r, g, b, 255]);
            } else if dist <= 13.0 {
                // Dark border ring for contrast on both light and dark Windows taskbars.
                rgba.extend_from_slice(&[24, 28, 36, 255]);
            } else if dist <= 14.5 {
                let alpha = ((14.5 - dist) / 1.5 * 255.0).clamp(0.0, 255.0) as u8;
                rgba.extend_from_slice(&[24, 28, 36, alpha]);
            } else {
                rgba.extend_from_slice(&[0, 0, 0, 0]);
            }
        }
    }

    tray_icon::Icon::from_rgba(rgba, SIZE, SIZE).map_err(|e| format!("icon build failed: {e}"))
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
        ] {
            assert!(build_tray_icon(state).is_ok());
        }
    }
}
