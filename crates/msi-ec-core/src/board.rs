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

/// Battery charge-limit register: holds `offset + percent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChargeLimitConfig {
    pub reg: u8,
    pub offset: u8,
    pub min_pct: u8,
    pub max_pct: u8,
}

impl ChargeLimitConfig {
    pub fn contains(&self, pct: u8) -> bool {
        (self.min_pct..=self.max_pct).contains(&pct)
    }

    /// Raw byte for `pct` (caller validates the range).
    pub fn encode(&self, pct: u8) -> u8 {
        self.offset.wrapping_add(pct)
    }

    /// Percentage held by `raw`, if it is `offset + 0..=100`.
    pub fn decode(&self, raw: u8) -> Option<u8> {
        raw.checked_sub(self.offset).filter(|p| *p <= 100)
    }
}

/// Keyboard backlight register: holds `base + level`, `level` in `0..=max_level`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeyboardBacklightConfig {
    pub reg: u8,
    pub base: u8,
    pub max_level: u8,
}

impl KeyboardBacklightConfig {
    pub fn encode(&self, level: u8) -> u8 {
        self.base.wrapping_add(level)
    }

    pub fn decode(&self, raw: u8) -> Option<u8> {
        raw.checked_sub(self.base).filter(|l| *l <= self.max_level)
    }
}

/// Win/Fn swap bitfield (read-modify-write within `mask`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FnSwapConfig {
    pub reg: u8,
    pub mask: u8,
    pub swapped_bits: u8,
    pub normal_bits: u8,
}

impl FnSwapConfig {
    /// Masked bits for the requested state.
    pub fn bits(&self, swapped: bool) -> u8 {
        if swapped {
            self.swapped_bits
        } else {
            self.normal_bits
        }
    }

    /// Full byte after applying `swapped` to `current` (unmasked bits kept).
    pub fn encode(&self, current: u8, swapped: bool) -> u8 {
        (current & !self.mask) | (self.bits(swapped) & self.mask)
    }

    pub fn decode(&self, raw: u8) -> Option<bool> {
        match raw & self.mask {
            b if b == self.swapped_bits => Some(true),
            b if b == self.normal_bits => Some(false),
            _ => None,
        }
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

    // Optional hardware preferences; boards without them omit the table.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charge_limit: Option<ChargeLimitConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keyboard_backlight: Option<KeyboardBacklightConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fn_swap: Option<FnSwapConfig>,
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

        // Every named register (sensors, controls, optional features) must be
        // distinct from every other one and from the fan curve block.
        let mut named: Vec<(&str, u8)> = vec![
            ("cpu_temp_reg", self.cpu_temp_reg),
            ("cpu_fan_pct_reg", self.cpu_fan_pct_reg),
            ("fan_rpm_high_reg", self.fan_rpm_high_reg),
            ("fan_rpm_low_reg", self.fan_rpm_low_reg),
            ("shift_mode_reg", self.shift_mode_reg),
            ("fan_mode_reg", self.fan_mode_reg),
            ("cooler_boost_reg", self.cooler_boost_reg),
        ];
        if let Some(c) = &self.charge_limit {
            if c.min_pct == 0 || c.min_pct > c.max_pct || c.max_pct > 100 {
                return bad(format!(
                    "charge_limit: require 1 <= min_pct ({}) <= max_pct ({}) <= 100",
                    c.min_pct, c.max_pct
                ));
            }
            if c.offset.checked_add(c.max_pct).is_none() {
                return bad("charge_limit: offset + max_pct overflows a byte".into());
            }
            named.push(("charge_limit.reg", c.reg));
        }
        if let Some(k) = &self.keyboard_backlight {
            if k.max_level == 0 {
                return bad("keyboard_backlight: max_level must be >= 1".into());
            }
            if k.base.checked_add(k.max_level).is_none() {
                return bad("keyboard_backlight: base + max_level overflows a byte".into());
            }
            named.push(("keyboard_backlight.reg", k.reg));
        }
        if let Some(f) = &self.fn_swap {
            if f.mask == 0 {
                return bad("fn_swap: mask must be non-zero".into());
            }
            if (f.swapped_bits | f.normal_bits) & !f.mask != 0 {
                return bad("fn_swap: swapped_bits / normal_bits must lie within mask".into());
            }
            if f.swapped_bits == f.normal_bits {
                return bad("fn_swap: swapped_bits and normal_bits must differ".into());
            }
            named.push(("fn_swap.reg", f.reg));
        }
        let mut owner: std::collections::HashMap<u8, &str> = std::collections::HashMap::new();
        for (name, reg) in named {
            if seen.contains(&reg) {
                return bad(format!("{name} 0x{reg:02X} overlaps a fan curve register"));
            }
            if let Some(prev) = owner.insert(reg, name) {
                return bad(format!("{name} 0x{reg:02X} overlaps {prev}"));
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
        assert_eq!(
            b.charge_limit,
            Some(ChargeLimitConfig {
                reg: 0xD7,
                offset: 0x80,
                min_pct: 50,
                max_pct: 100
            })
        );
        assert_eq!(
            b.keyboard_backlight,
            Some(KeyboardBacklightConfig {
                reg: 0xD3,
                base: 0x80,
                max_level: 3
            })
        );
        assert_eq!(
            b.fn_swap,
            Some(FnSwapConfig {
                reg: 0xE8,
                mask: 0x10,
                swapped_bits: 0x10,
                normal_bits: 0x00
            })
        );
    }

    #[test]
    fn optional_feature_encodings_match_live_values() {
        let b = BoardProfile::ms_14c4();
        let c = b.charge_limit.unwrap();
        assert_eq!(c.decode(0xBC), Some(60));
        assert_eq!(c.encode(60), 0xBC);
        assert_eq!(c.encode(100), 0xE4);
        assert_eq!(c.decode(0x10), None);
        assert_eq!(c.decode(0xFF), None);
        assert!(c.contains(50) && c.contains(100) && !c.contains(49) && !c.contains(101));
        let k = b.keyboard_backlight.unwrap();
        assert_eq!(k.decode(0x80), Some(0));
        assert_eq!(k.encode(3), 0x83);
        assert_eq!(k.decode(0x84), None);
        assert_eq!(k.decode(0x00), None);
        let f = b.fn_swap.unwrap();
        assert_eq!(f.decode(0x00), Some(false));
        assert_eq!(f.decode(0x10), Some(true));
        assert_eq!(f.decode(0xEF), Some(false));
        assert_eq!(f.encode(0xA5, true), 0xB5);
        assert_eq!(f.encode(0xB5, false), 0xA5);
    }

    #[test]
    fn optional_sections_may_be_omitted() {
        let start = MS_14C4_TOML.find("[charge_limit]").unwrap();
        let bare = BoardProfile::from_toml_str(&MS_14C4_TOML[..start]).unwrap();
        assert_eq!(bare.charge_limit, None);
        assert_eq!(bare.keyboard_backlight, None);
        assert_eq!(bare.fn_swap, None);
    }

    #[test]
    fn rejects_bad_optional_sections() {
        let invalid = |from: &str, to: &str| {
            let text = MS_14C4_TOML.replace(from, to);
            assert_ne!(text, MS_14C4_TOML, "{from:?} not found");
            assert!(
                matches!(BoardProfile::from_toml_str(&text), Err(EcError::InvalidBoard(_))),
                "{from:?} -> {to:?} should be rejected"
            );
        };
        // Register overlaps.
        invalid("reg = 0xD7", "reg = 0xD2");
        invalid("reg = 0xD3", "reg = 0x72");
        invalid("reg = 0xE8", "reg = 0xD7");
        invalid("reg = 0xE8", "reg = 0x68");
        // Ranges.
        invalid("min_pct = 50", "min_pct = 0");
        invalid("min_pct = 50", "min_pct = 101");
        invalid("max_pct = 100", "max_pct = 101");
        invalid("offset = 0x80", "offset = 0xF0");
        invalid("max_level = 3", "max_level = 0");
        invalid("base = 0x80", "base = 0xFE");
        // Masks.
        invalid("mask = 0x10", "mask = 0x00");
        invalid("swapped_bits = 0x10", "swapped_bits = 0x20");
        invalid("swapped_bits = 0x10", "swapped_bits = 0x00");
        // Unknown keys in a section are typos, not ignored.
        let typo = MS_14C4_TOML.replace("max_level = 3", "max_lvl = 3");
        assert!(matches!(BoardProfile::from_toml_str(&typo), Err(EcError::BoardParse(_))));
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
