//! Board profiles: data-only register maps loaded from `boards/*.toml`.

use std::collections::HashSet;
use std::path::Path;

use msi_ec_protocol::{FanMode, ShiftMode};
use serde::{Deserialize, Serialize};

use crate::error::{EcError, Result};

/// The MS-14C4 profile shipped in this repository, embedded at compile time.
pub const MS_14C4_TOML: &str = include_str!("../../../boards/ms-14c4.toml");

/// How the six "down" threshold registers are encoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownThresholdMode {
    /// Register holds the hysteresis delta below the matching up threshold.
    Offset,
    /// Register holds the absolute temperature (°C) at which to step down.
    Absolute,
}

/// Raw register values for each [`ShiftMode`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShiftModeValues {
    pub max_battery: u8,
    pub silent: u8,
    pub balanced: u8,
    pub high_performance: u8,
}

impl ShiftModeValues {
    pub fn encode(&self, mode: ShiftMode) -> u8 {
        match mode {
            ShiftMode::MaxBattery => self.max_battery,
            ShiftMode::Silent => self.silent,
            ShiftMode::Balanced => self.balanced,
            ShiftMode::HighPerformance => self.high_performance,
        }
    }

    pub fn decode(&self, raw: u8) -> Option<ShiftMode> {
        ShiftMode::ALL.into_iter().find(|m| self.encode(*m) == raw)
    }
}

/// Raw register values for each [`FanMode`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FanModeValues {
    pub auto: u8,
    pub silent: u8,
    pub basic: u8,
    pub advanced: u8,
}

impl FanModeValues {
    pub fn encode(&self, mode: FanMode) -> u8 {
        match mode {
            FanMode::Auto => self.auto,
            FanMode::Silent => self.silent,
            FanMode::Basic => self.basic,
            FanMode::Advanced => self.advanced,
        }
    }

    pub fn decode(&self, raw: u8) -> Option<FanMode> {
        FanMode::ALL.into_iter().find(|m| self.encode(*m) == raw)
    }
}

/// A complete, data-only description of one laptop board's EC register map.
///
/// Field names match `boards/<board>.toml` 1:1; unknown keys are rejected so
/// typos in a profile fail loudly instead of silently defaulting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BoardProfile {
    pub board_id: String,
    pub model: String,
    pub firmware_prefixes: Vec<String>,
    pub fan_count: u8,

    // Live sensors
    pub cpu_temp_reg: u8,
    pub cpu_fan_pct_reg: u8,
    pub fan_rpm_high_reg: u8,
    pub fan_rpm_low_reg: u8,
    pub rpm_multiplier: u32,

    // Fan curve
    pub up_threshold_regs: [u8; 6],
    pub down_threshold_regs: [u8; 6],
    pub down_threshold_mode: DownThresholdMode,
    pub curve_speed_regs: [u8; 7],
    pub min_speed: u8,
    pub max_speed: u8,

    // Shift mode
    pub shift_mode_reg: u8,
    pub shift_modes: ShiftModeValues,

    // Fan mode
    pub fan_mode_reg: u8,
    pub fan_modes: FanModeValues,

    // Cooler boost (RMW bitfield)
    pub cooler_boost_reg: u8,
    pub cooler_boost_mask: u8,
}

impl BoardProfile {
    /// Parses and validates a profile from TOML text.
    pub fn from_toml_str(s: &str) -> Result<Self> {
        let profile: BoardProfile = toml::from_str(s)?;
        profile.validate()?;
        Ok(profile)
    }

    /// Reads, parses and validates a profile from a file.
    pub fn from_path(path: impl AsRef<Path>) -> Result<Self> {
        let text = std::fs::read_to_string(path)?;
        Self::from_toml_str(&text)
    }

    /// The embedded MS-14C4 profile.
    pub fn ms_14c4() -> Self {
        Self::from_toml_str(MS_14C4_TOML).expect("embedded MS-14C4 profile must be valid")
    }

    /// True if `fw` (surrounding whitespace / NULs ignored) starts with any
    /// configured firmware prefix. Comparison is case-sensitive.
    pub fn matches_firmware(&self, fw: &str) -> bool {
        let fw = fw.trim_matches(|c: char| c.is_whitespace() || c == '\0');
        !fw.is_empty()
            && self
                .firmware_prefixes
                .iter()
                .any(|p| !p.is_empty() && fw.starts_with(p.as_str()))
    }

    /// Returns `Err(FirmwareMismatch)` unless [`Self::matches_firmware`].
    pub fn ensure_firmware(&self, fw: &str) -> Result<()> {
        if self.matches_firmware(fw) {
            Ok(())
        } else {
            Err(EcError::FirmwareMismatch {
                board: self.board_id.clone(),
                expected: self.firmware_prefixes.clone(),
                actual: fw.to_owned(),
            })
        }
    }

    /// The 19 fan-curve registers in canonical order (up, down, speeds).
    pub fn curve_regs(&self) -> impl Iterator<Item = u8> + '_ {
        self.up_threshold_regs
            .iter()
            .chain(self.down_threshold_regs.iter())
            .chain(self.curve_speed_regs.iter())
            .copied()
    }

    /// Structural sanity checks on the profile itself.
    pub fn validate(&self) -> Result<()> {
        let bad = |m: String| Err(EcError::InvalidBoard(m));
        if self.board_id.trim().is_empty() {
            return bad("board_id is empty".into());
        }
        if self.firmware_prefixes.is_empty() || self.firmware_prefixes.iter().any(|p| p.is_empty()) {
            return bad("firmware_prefixes must be non-empty and contain no empty strings".into());
        }
        if self.min_speed > self.max_speed {
            return bad(format!(
                "min_speed {} > max_speed {}",
                self.min_speed, self.max_speed
            ));
        }
        if self.cooler_boost_mask == 0 {
            return bad("cooler_boost_mask must be non-zero".into());
        }
        if self.rpm_multiplier == 0 {
            return bad("rpm_multiplier must be non-zero".into());
        }
        let mut seen = HashSet::new();
        for reg in self.curve_regs() {
            if !seen.insert(reg) {
                return bad(format!("fan curve register 0x{reg:02X} listed twice"));
            }
        }
        for (name, reg) in [
            ("shift_mode_reg", self.shift_mode_reg),
            ("fan_mode_reg", self.fan_mode_reg),
            ("cooler_boost_reg", self.cooler_boost_reg),
        ] {
            if seen.contains(&reg) {
                return bad(format!("{name} 0x{reg:02X} overlaps a fan curve register"));
            }
        }
        let shift: HashSet<u8> = ShiftMode::ALL.iter().map(|m| self.shift_modes.encode(*m)).collect();
        if shift.len() != ShiftMode::ALL.len() {
            return bad("shift_modes values must be distinct".into());
        }
        let fan: HashSet<u8> = FanMode::ALL.iter().map(|m| self.fan_modes.encode(*m)).collect();
        if fan.len() != FanMode::ALL.len() {
            return bad("fan_modes values must be distinct".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_ms_14c4_parses_exactly() {
        let b = BoardProfile::ms_14c4();
        assert_eq!(b.board_id, "MS-14C4");
        assert_eq!(b.model, "Prestige 14Evo A11M");
        assert_eq!(b.firmware_prefixes, vec!["14C4EMS1.".to_string()]);
        assert_eq!(b.fan_count, 1);
        assert_eq!(b.cpu_temp_reg, 0x68);
        assert_eq!(b.cpu_fan_pct_reg, 0x71);
        assert_eq!(b.fan_rpm_high_reg, 0xC8);
        assert_eq!(b.fan_rpm_low_reg, 0xC9);
        assert_eq!(b.rpm_multiplier, 478_000);
        assert_eq!(b.up_threshold_regs, [0x6A, 0x6B, 0x6C, 0x6D, 0x6E, 0x6F]);
        assert_eq!(b.down_threshold_regs, [0x7A, 0x7B, 0x7C, 0x7D, 0x7E, 0x7F]);
        assert_eq!(b.down_threshold_mode, DownThresholdMode::Offset);
        assert_eq!(b.curve_speed_regs, [0x72, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78]);
        assert_eq!((b.min_speed, b.max_speed), (0, 150));
        assert_eq!(b.shift_mode_reg, 0xD2);
        assert_eq!(b.shift_modes.encode(ShiftMode::MaxBattery), 0xC2);
        assert_eq!(b.shift_modes.encode(ShiftMode::Silent), 0xC1);
        assert_eq!(b.shift_modes.encode(ShiftMode::Balanced), 0xC0);
        assert_eq!(b.shift_modes.encode(ShiftMode::HighPerformance), 0xC4);
        assert_eq!(b.fan_mode_reg, 0xD4);
        assert_eq!(b.fan_modes.encode(FanMode::Auto), 0x0D);
        assert_eq!(b.fan_modes.encode(FanMode::Silent), 0x1D);
        assert_eq!(b.fan_modes.encode(FanMode::Basic), 0x4D);
        assert_eq!(b.fan_modes.encode(FanMode::Advanced), 0x8D);
        assert_eq!(b.cooler_boost_reg, 0x98);
        assert_eq!(b.cooler_boost_mask, 0x80);
        assert_eq!(b.curve_regs().count(), 19);
    }

    #[test]
    fn mode_encode_decode_roundtrip() {
        let b = BoardProfile::ms_14c4();
        for m in ShiftMode::ALL {
            assert_eq!(b.shift_modes.decode(b.shift_modes.encode(m)), Some(m));
        }
        for m in FanMode::ALL {
            assert_eq!(b.fan_modes.decode(b.fan_modes.encode(m)), Some(m));
        }
        assert_eq!(b.shift_modes.decode(0x00), None);
        assert_eq!(b.fan_modes.decode(0xFF), None);
    }

    #[test]
    fn firmware_matching() {
        let b = BoardProfile::ms_14c4();
        assert!(b.matches_firmware("14C4EMS1.116"));
        assert!(b.matches_firmware("  14C4EMS1.200\0\0"));
        assert!(!b.matches_firmware("14C4EMS2.116"));
        assert!(!b.matches_firmware("14c4ems1.116"));
        assert!(!b.matches_firmware("14C4EMS1"));
        assert!(!b.matches_firmware(""));
        assert!(b.ensure_firmware("14C4EMS1.116").is_ok());
        assert!(matches!(
            b.ensure_firmware("16V5EMS1.107"),
            Err(EcError::FirmwareMismatch { .. })
        ));
    }

    #[test]
    fn rejects_unknown_keys_and_bad_values() {
        let typo = MS_14C4_TOML.replace("cpu_temp_reg", "cpu_tmp_reg");
        assert!(matches!(
            BoardProfile::from_toml_str(&typo),
            Err(EcError::BoardParse(_))
        ));
        let absolute = MS_14C4_TOML.replace("\"offset\"", "\"absolute\"");
        assert_eq!(
            BoardProfile::from_toml_str(&absolute).unwrap().down_threshold_mode,
            DownThresholdMode::Absolute
        );
        let bogus_mode = MS_14C4_TOML.replace("\"offset\"", "\"relative\"");
        assert!(BoardProfile::from_toml_str(&bogus_mode).is_err());
        let no_mask = MS_14C4_TOML.replace("cooler_boost_mask = 0x80", "cooler_boost_mask = 0x00");
        assert!(matches!(
            BoardProfile::from_toml_str(&no_mask),
            Err(EcError::InvalidBoard(_))
        ));
        let dup_mode = MS_14C4_TOML.replace("silent = 0xC1", "silent = 0xC0");
        assert!(matches!(
            BoardProfile::from_toml_str(&dup_mode),
            Err(EcError::InvalidBoard(_))
        ));
        let speeds = MS_14C4_TOML.replace("min_speed = 0", "min_speed = 200");
        assert!(matches!(
            BoardProfile::from_toml_str(&speeds),
            Err(EcError::InvalidBoard(_))
        ));
    }

    #[test]
    fn loads_from_repo_file() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../boards/ms-14c4.toml");
        assert_eq!(BoardProfile::from_path(path).unwrap(), BoardProfile::ms_14c4());
    }
}
