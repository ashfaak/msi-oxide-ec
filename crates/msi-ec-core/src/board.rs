//! Board profiles: data-only register maps loaded from `boards/*.toml`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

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

/// How a raw 16-bit tachometer reading converts to RPM.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RpmFormula {
    /// Register holds a tach period: `rpm = multiplier / raw` (0 if `raw == 0`).
    #[default]
    PeriodDivisor,
    /// Register holds a scaled speed: `rpm = raw * multiplier`.
    LinearFactor,
}

impl RpmFormula {
    /// RPM for `raw`, saturating at [`u16::MAX`].
    pub fn compute(self, multiplier: u32, raw: u16) -> u16 {
        match self {
            RpmFormula::PeriodDivisor => {
                if raw == 0 {
                    0
                } else {
                    (multiplier / u32::from(raw)).min(u32::from(u16::MAX)) as u16
                }
            }
            RpmFormula::LinearFactor => u32::from(raw)
                .saturating_mul(multiplier)
                .min(u32::from(u16::MAX)) as u16,
        }
    }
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

fn default_gpu_min_speed() -> u8 {
    0
}

fn default_gpu_max_speed() -> u8 {
    150
}

/// Second (GPU) fan bank on dual-fan boards: live sensors plus, optionally,
/// its own 7-point curve. Shares `down_threshold_mode`, the fan mode register
/// and Cooler Boost with the CPU fan.
///
/// Boards whose EC drives both fans from the CPU curve ("shared curve")
/// omit all three curve register arrays; they must be all present or all
/// absent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecondaryFanConfig {
    pub temp_reg: u8,
    pub fan_pct_reg: u8,
    pub rpm_high_reg: u8,
    pub rpm_low_reg: u8,
    pub rpm_multiplier: u32,
    #[serde(default)]
    pub rpm_formula: RpmFormula,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub up_threshold_regs: Option<[u8; 6]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub down_threshold_regs: Option<[u8; 6]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub curve_speed_regs: Option<[u8; 7]>,
    #[serde(default = "default_gpu_min_speed")]
    pub min_speed: u8,
    #[serde(default = "default_gpu_max_speed")]
    pub max_speed: u8,
}

impl SecondaryFanConfig {
    /// True when the bank has its own (writable) curve registers.
    pub fn has_curve_regs(&self) -> bool {
        self.up_threshold_regs.is_some()
            && self.down_threshold_regs.is_some()
            && self.curve_speed_regs.is_some()
    }

    /// The 19 curve registers in canonical order (up, down, speeds); empty
    /// unless [`Self::has_curve_regs`].
    pub fn curve_regs(&self) -> impl Iterator<Item = u8> + '_ {
        let all = self.has_curve_regs();
        let up = self.up_threshold_regs.as_ref().filter(|_| all);
        let down = self.down_threshold_regs.as_ref().filter(|_| all);
        let speeds = self.curve_speed_regs.as_ref().filter(|_| all);
        up.into_iter()
            .flatten()
            .chain(down.into_iter().flatten())
            .chain(speeds.into_iter().flatten())
            .copied()
    }
}

/// A single on/off feature stored as bits of one register (read-modify-write
/// within `mask`), e.g. the webcam or USB power share.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BitfieldFeatureConfig {
    pub reg: u8,
    pub mask: u8,
    pub enabled_bits: u8,
    pub disabled_bits: u8,
}

impl BitfieldFeatureConfig {
    pub fn bits(&self, enabled: bool) -> u8 {
        if enabled {
            self.enabled_bits
        } else {
            self.disabled_bits
        }
    }

    /// Full byte after applying `enabled` to `current` (unmasked bits kept).
    pub fn encode(&self, current: u8, enabled: bool) -> u8 {
        (current & !self.mask) | (self.bits(enabled) & self.mask)
    }

    pub fn decode(&self, raw: u8) -> Option<bool> {
        match raw & self.mask {
            b if b == self.enabled_bits => Some(true),
            b if b == self.disabled_bits => Some(false),
            _ => None,
        }
    }

    fn validate(&self, name: &str) -> Result<()> {
        let bad = |m: String| Err(EcError::InvalidBoard(m));
        if self.mask == 0 {
            return bad(format!("{name}: mask must be non-zero"));
        }
        if (self.enabled_bits | self.disabled_bits) & !self.mask != 0 {
            return bad(format!(
                "{name}: enabled_bits / disabled_bits must lie within mask"
            ));
        }
        if self.enabled_bits == self.disabled_bits {
            return bad(format!(
                "{name}: enabled_bits and disabled_bits must differ"
            ));
        }
        Ok(())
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
    #[serde(default)]
    pub rpm_formula: RpmFormula,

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
    /// Second fan bank (dual-fan gaming boards).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_fan: Option<SecondaryFanConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webcam: Option<BitfieldFeatureConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usb_share: Option<BitfieldFeatureConfig>,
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

    /// Serializes this profile to pretty TOML.
    pub fn to_toml_string(&self) -> Result<String> {
        toml::to_string_pretty(self).map_err(|e| EcError::InvalidBoard(e.to_string()))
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
        if self.firmware_prefixes.is_empty() || self.firmware_prefixes.iter().any(|p| p.is_empty())
        {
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
        if let Some(w) = &self.webcam {
            w.validate("webcam")?;
            named.push(("webcam.reg", w.reg));
        }
        if let Some(u) = &self.usb_share {
            u.validate("usb_share")?;
            named.push(("usb_share.reg", u.reg));
        }
        if let Some(g) = &self.gpu_fan {
            if g.min_speed > g.max_speed {
                return bad(format!(
                    "gpu_fan: min_speed {} > max_speed {}",
                    g.min_speed, g.max_speed
                ));
            }
            if g.rpm_multiplier == 0 {
                return bad("gpu_fan: rpm_multiplier must be non-zero".into());
            }
            // Curve registers are all-or-nothing: either a separate GPU curve
            // or a shared-curve board with none of them.
            let present = [
                g.up_threshold_regs.is_some(),
                g.down_threshold_regs.is_some(),
                g.curve_speed_regs.is_some(),
            ];
            if present.iter().any(|p| *p) && !g.has_curve_regs() {
                return bad(
                    "gpu_fan: up_threshold_regs, down_threshold_regs and curve_speed_regs \
                     must all be present (separate GPU curve) or all omitted (shared curve)"
                        .into(),
                );
            }
            // The GPU curve block must be internally distinct and disjoint
            // from the CPU curve block.
            if g.has_curve_regs() {
                for reg in g.curve_regs() {
                    if !seen.insert(reg) {
                        return bad(format!(
                            "gpu_fan curve register 0x{reg:02X} listed twice or overlaps the CPU fan curve"
                        ));
                    }
                }
            }
            named.extend([
                ("gpu_fan.temp_reg", g.temp_reg),
                ("gpu_fan.fan_pct_reg", g.fan_pct_reg),
                ("gpu_fan.rpm_high_reg", g.rpm_high_reg),
                ("gpu_fan.rpm_low_reg", g.rpm_low_reg),
            ]);
        }
        if !(1..=2).contains(&self.fan_count) {
            return bad(format!("fan_count {} must be 1 or 2", self.fan_count));
        }
        if (self.fan_count == 2) != self.gpu_fan.is_some() {
            return bad(format!(
                "fan_count = {} but the [gpu_fan] table is {}",
                self.fan_count,
                if self.gpu_fan.is_some() {
                    "present"
                } else {
                    "missing"
                }
            ));
        }
        let mut owner: HashMap<u8, &str> = HashMap::new();
        for (name, reg) in named {
            if seen.contains(&reg) {
                return bad(format!("{name} 0x{reg:02X} overlaps a fan curve register"));
            }
            if let Some(prev) = owner.insert(reg, name) {
                return bad(format!("{name} 0x{reg:02X} overlaps {prev}"));
            }
        }
        let shift: HashSet<u8> = ShiftMode::ALL
            .iter()
            .map(|m| self.shift_modes.encode(*m))
            .collect();
        if shift.len() != ShiftMode::ALL.len() {
            return bad("shift_modes values must be distinct".into());
        }
        let fan: HashSet<u8> = FanMode::ALL
            .iter()
            .map(|m| self.fan_modes.encode(*m))
            .collect();
        if fan.len() != FanMode::ALL.len() {
            return bad("fan_modes values must be distinct".into());
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Registry
// ---------------------------------------------------------------------------

/// All known board profiles: external `*.toml` files from a directory first
/// (sorted by file name), then the embedded built-ins.
///
/// An external profile with the same `board_id` as a built-in replaces it,
/// and because externals are searched first they also win any firmware
/// prefix overlap, so users can test or override boards without a rebuild.
#[derive(Debug, Clone, Default)]
pub struct BoardRegistry {
    profiles: Vec<BoardProfile>,
    /// File each entry of `profiles` was loaded from (`None` = embedded).
    sources: Vec<Option<PathBuf>>,
    /// Files that failed to load: `(path, error)`. Never fatal.
    errors: Vec<(PathBuf, String)>,
    /// Number of leading entries in `profiles` that came from explicit `boards/*.toml` files.
    external: usize,
    /// Index where fallback `boards/drafts/*.toml` profiles begin in `profiles`.
    drafts_start: usize,
}

/// A registry lookup result: the matched profile plus where it came from.
#[derive(Debug, Clone, PartialEq)]
pub struct BoardMatch {
    pub profile: BoardProfile,
    /// Loaded from `boards/drafts/` (an onboarding draft).
    pub is_draft: bool,
    /// File the profile was loaded from; `None` for embedded profiles.
    pub source_path: Option<PathBuf>,
}

impl BoardRegistry {
    /// Just the profiles compiled into the binary.
    pub fn builtin() -> Self {
        Self {
            profiles: vec![BoardProfile::ms_14c4()],
            sources: vec![None],
            errors: Vec::new(),
            external: 0,
            drafts_start: 1,
        }
    }

    fn load_toml_dir(
        dir: &Path,
        out: &mut Vec<(BoardProfile, PathBuf)>,
        errors: &mut Vec<(PathBuf, String)>,
    ) {
        match std::fs::read_dir(dir) {
            Ok(entries) => {
                let mut paths: Vec<PathBuf> = entries
                    .filter_map(|e| e.ok().map(|e| e.path()))
                    .filter(|p| {
                        p.is_file()
                            && p.extension()
                                .is_some_and(|x| x.eq_ignore_ascii_case("toml"))
                    })
                    .collect();
                paths.sort();
                for p in paths {
                    match BoardProfile::from_path(&p) {
                        Ok(b) => {
                            if let Some(prev) =
                                out.iter().position(|(x, _)| x.board_id == b.board_id)
                            {
                                errors.push((
                                    p.clone(),
                                    format!(
                                        "duplicate board_id {:?}; this file replaces the earlier one",
                                        b.board_id
                                    ),
                                ));
                                out.remove(prev);
                            }
                            out.push((b, p));
                        }
                        Err(e) => errors.push((p, e.to_string())),
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => errors.push((dir.to_owned(), e.to_string())),
        }
    }

    /// Built-ins plus every `*.toml` in `dir` (explicit overrides) and
    /// `dir/drafts/*.toml` (fallback drafts). A missing directory is not an
    /// error; unreadable or invalid files are recorded in
    /// [`Self::load_errors`] and skipped.
    pub fn load(dir: Option<&Path>) -> Self {
        let mut external: Vec<(BoardProfile, PathBuf)> = Vec::new();
        let mut drafts: Vec<(BoardProfile, PathBuf)> = Vec::new();
        let mut errors = Vec::new();
        if let Some(dir) = dir {
            Self::load_toml_dir(dir, &mut external, &mut errors);
            Self::load_toml_dir(&dir.join("drafts"), &mut drafts, &mut errors);
        }
        let n = external.len();
        let (mut profiles, mut sources): (Vec<_>, Vec<_>) =
            external.into_iter().map(|(b, p)| (b, Some(p))).unzip();
        for b in Self::builtin().profiles {
            if !profiles[..n].iter().any(|x| x.board_id == b.board_id) {
                profiles.push(b);
                sources.push(None);
            }
        }
        let drafts_start = profiles.len();
        for (d, p) in drafts {
            if !profiles.iter().any(|x| x.board_id == d.board_id) {
                profiles.push(d);
                sources.push(Some(p));
            }
        }
        Self {
            profiles,
            sources,
            errors,
            external: n,
            drafts_start,
        }
    }

    /// The first profile whose firmware prefixes match `fw`.
    pub fn find_for_firmware(&self, fw: &str) -> Option<&BoardProfile> {
        self.profiles.iter().find(|b| b.matches_firmware(fw))
    }

    /// Like [`Self::find_for_firmware`], also reporting whether the match is
    /// an onboarding draft and which file it was loaded from.
    pub fn find_match(&self, fw: &str) -> Option<BoardMatch> {
        let i = self.profiles.iter().position(|b| b.matches_firmware(fw))?;
        Some(BoardMatch {
            profile: self.profiles[i].clone(),
            is_draft: i >= self.drafts_start,
            source_path: self.sources.get(i).cloned().flatten(),
        })
    }

    /// File `profile` (a reference returned by this registry) was loaded from.
    pub fn source_path(&self, profile: &BoardProfile) -> Option<&Path> {
        let i = self
            .profiles
            .iter()
            .position(|p| std::ptr::eq(p, profile))?;
        self.sources.get(i)?.as_deref()
    }

    /// Whether `profile` (a reference returned by this registry) came from an explicit file.
    pub fn is_external(&self, profile: &BoardProfile) -> bool {
        self.profiles[..self.external]
            .iter()
            .any(|p| std::ptr::eq(p, profile))
    }

    /// Whether `profile` (a reference returned by this registry) came from `boards/drafts/`.
    pub fn is_draft(&self, profile: &BoardProfile) -> bool {
        self.profiles[self.drafts_start..]
            .iter()
            .any(|p| std::ptr::eq(p, profile))
    }

    pub fn profiles(&self) -> &[BoardProfile] {
        &self.profiles
    }

    pub fn load_errors(&self) -> &[(PathBuf, String)] {
        &self.errors
    }

    /// Every firmware prefix the registry knows, for error messages.
    pub fn known_prefixes(&self) -> Vec<String> {
        self.profiles
            .iter()
            .flat_map(|p| p.firmware_prefixes.iter().cloned())
            .collect()
    }
}

#[cfg(test)]
pub(crate) mod tests {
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
        assert_eq!(
            b.curve_speed_regs,
            [0x72, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78]
        );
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
                matches!(
                    BoardProfile::from_toml_str(&text),
                    Err(EcError::InvalidBoard(_))
                ),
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
        assert!(matches!(
            BoardProfile::from_toml_str(&typo),
            Err(EcError::BoardParse(_))
        ));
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
            BoardProfile::from_toml_str(&absolute)
                .unwrap()
                .down_threshold_mode,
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
        assert_eq!(
            BoardProfile::from_path(path).unwrap(),
            BoardProfile::ms_14c4()
        );
    }

    const GPU_FAN: &str = r#"
[gpu_fan]
temp_reg = 0x80
fan_pct_reg = 0x89
rpm_high_reg = 0xCA
rpm_low_reg = 0xCB
rpm_multiplier = 478000
up_threshold_regs = [0x82, 0x83, 0x84, 0x85, 0x86, 0x87]
down_threshold_regs = [0x92, 0x93, 0x94, 0x95, 0x96, 0x97]
curve_speed_regs = [0x8A, 0x8B, 0x8C, 0x8D, 0x8E, 0x8F, 0x90]
min_speed = 0
max_speed = 150
"#;

    const EXTRAS: &str = r#"
[webcam]
reg = 0x2E
mask = 0x02
enabled_bits = 0x02
disabled_bits = 0x00

[usb_share]
reg = 0xBF
mask = 0x20
enabled_bits = 0x20
disabled_bits = 0x00
"#;

    pub(crate) fn dual_fan_toml() -> String {
        MS_14C4_TOML.replace("fan_count = 1", "fan_count = 2") + GPU_FAN + EXTRAS
    }

    #[test]
    fn ms_14c4_has_no_phase8_sections() {
        let b = BoardProfile::ms_14c4();
        assert_eq!((b.gpu_fan, b.webcam, b.usb_share), (None, None, None));
        // Serialising omits them, so the round trip stays identical.
        let text = toml::to_string(&b).unwrap();
        assert!(
            !text.contains("gpu_fan") && !text.contains("webcam") && !text.contains("usb_share")
        );
        assert_eq!(BoardProfile::from_toml_str(&text).unwrap(), b);
    }

    #[test]
    fn dual_fan_and_bitfield_sections_parse() {
        let b = BoardProfile::from_toml_str(&dual_fan_toml()).unwrap();
        let g = b.gpu_fan.unwrap();
        assert_eq!(g.temp_reg, 0x80);
        assert_eq!(g.curve_regs().count(), 19);
        let w = b.webcam.unwrap();
        assert_eq!(w.decode(0x03), Some(true));
        assert_eq!(w.decode(0x01), Some(false));
        assert_eq!(w.encode(0xF0, true), 0xF2);
        assert_eq!(b.usb_share.unwrap().encode(0xFF, false), 0xDF);
    }

    #[test]
    fn rejects_bad_phase8_sections() {
        let base = dual_fan_toml();
        let invalid = |from: &str, to: &str| {
            let text = base.replace(from, to);
            assert_ne!(text, base, "{from:?} not found");
            assert!(
                matches!(
                    BoardProfile::from_toml_str(&text),
                    Err(EcError::InvalidBoard(_))
                ),
                "{from:?} -> {to:?} should be rejected"
            );
        };
        // GPU curve overlapping the CPU curve or itself.
        invalid("0x8A, 0x8B", "0x72, 0x8B");
        invalid("0x8A, 0x8B", "0x8B, 0x8B");
        // GPU sensors overlapping other named registers.
        invalid("temp_reg = 0x80", "temp_reg = 0x68");
        invalid("fan_pct_reg = 0x89", "fan_pct_reg = 0xD2");
        invalid("rpm_low_reg = 0xCB", "rpm_low_reg = 0x2E");
        // Bitfields.
        invalid("reg = 0x2E", "reg = 0xBF");
        invalid("reg = 0xBF", "reg = 0x98");
        invalid("mask = 0x02", "mask = 0x00");
        invalid("enabled_bits = 0x02", "enabled_bits = 0x04");
        invalid("enabled_bits = 0x20", "enabled_bits = 0x00");
        // fan_count must agree with [gpu_fan].
        invalid("fan_count = 2", "fan_count = 1");
        invalid("fan_count = 2", "fan_count = 3");
        let no_gpu = MS_14C4_TOML.replace("fan_count = 1", "fan_count = 2");
        assert!(BoardProfile::from_toml_str(&no_gpu).is_err());
        invalid(
            "min_speed = 0\nmax_speed = 150\n\n[webcam]",
            "min_speed = 160\nmax_speed = 150\n\n[webcam]",
        );
        let typo = base.replace("fan_pct_reg = 0x89", "fan_pct = 0x89");
        assert!(matches!(
            BoardProfile::from_toml_str(&typo),
            Err(EcError::BoardParse(_))
        ));
    }

    #[test]
    fn rpm_formula_period_divisor() {
        let f = RpmFormula::PeriodDivisor;
        assert_eq!(RpmFormula::default(), f);
        assert_eq!(f.compute(478_000, 0), 0);
        assert_eq!(f.compute(478_000, 150), 3186);
        assert_eq!(f.compute(478_000, 1), u16::MAX, "saturates");
        assert_eq!(f.compute(478_000, 0xFFFF), 7);
    }

    #[test]
    fn rpm_formula_linear_factor() {
        let f = RpmFormula::LinearFactor;
        assert_eq!(f.compute(1, 0), 0);
        assert_eq!(f.compute(1, 2450), 2450);
        assert_eq!(f.compute(100, 34), 3400);
        assert_eq!(f.compute(100, 0xFFFF), u16::MAX, "saturates");
        assert_eq!(f.compute(u32::MAX, 0xFFFF), u16::MAX, "no u32 overflow");
    }

    #[test]
    fn rpm_formula_parses_from_toml_and_defaults() {
        assert_eq!(
            BoardProfile::ms_14c4().rpm_formula,
            RpmFormula::PeriodDivisor
        );
        let text = MS_14C4_TOML.replace(
            "rpm_multiplier = 478000",
            "rpm_multiplier = 1\nrpm_formula = \"linear_factor\"",
        );
        assert_ne!(text, MS_14C4_TOML, "rpm_multiplier line not found");
        let b = BoardProfile::from_toml_str(&text).unwrap();
        assert_eq!(b.rpm_formula, RpmFormula::LinearFactor);
        let bogus = text.replace("\"linear_factor\"", "\"quadratic\"");
        assert!(BoardProfile::from_toml_str(&bogus).is_err());
    }

    const SHARED_CURVE_GPU_FAN: &str = r#"
[gpu_fan]
temp_reg = 0x80
fan_pct_reg = 0x89
rpm_high_reg = 0xCA
rpm_low_reg = 0xCB
rpm_multiplier = 100
rpm_formula = "linear_factor"
"#;

    pub(crate) fn shared_curve_toml() -> String {
        MS_14C4_TOML.replace("fan_count = 1", "fan_count = 2") + SHARED_CURVE_GPU_FAN
    }

    #[test]
    fn shared_curve_gpu_fan_omits_curve_registers() {
        let b = BoardProfile::from_toml_str(&shared_curve_toml()).unwrap();
        let g = b.gpu_fan.unwrap();
        assert!(!g.has_curve_regs());
        assert_eq!(g.curve_regs().count(), 0);
        assert_eq!(
            (
                g.up_threshold_regs,
                g.down_threshold_regs,
                g.curve_speed_regs
            ),
            (None, None, None)
        );
        assert_eq!((g.min_speed, g.max_speed), (0, 150), "defaults");
        assert_eq!(g.rpm_formula, RpmFormula::LinearFactor);
        // Serialising omits the absent arrays, so the round trip is exact.
        let text = toml::to_string(&b).unwrap();
        assert!(text.contains("[gpu_fan]"));
        assert_eq!(
            text.matches("curve_speed_regs").count(),
            1,
            "only the CPU curve: {text}"
        );
        assert_eq!(BoardProfile::from_toml_str(&text).unwrap(), b);
        // The separate-curve board still reports all 19 registers.
        let dual = BoardProfile::from_toml_str(&dual_fan_toml()).unwrap();
        let g = dual.gpu_fan.unwrap();
        assert!(g.has_curve_regs());
        assert_eq!(g.curve_regs().count(), 19);
        assert_eq!(g.rpm_formula, RpmFormula::PeriodDivisor);
    }

    #[test]
    fn rejects_partial_gpu_curve_registers() {
        let base = dual_fan_toml();
        for line in [
            "up_threshold_regs = [0x82, 0x83, 0x84, 0x85, 0x86, 0x87]\n",
            "down_threshold_regs = [0x92, 0x93, 0x94, 0x95, 0x96, 0x97]\n",
            "curve_speed_regs = [0x8A, 0x8B, 0x8C, 0x8D, 0x8E, 0x8F, 0x90]\n",
        ] {
            let text = base.replacen(line, "", 1);
            assert_ne!(text, base, "{line:?} not found");
            assert!(
                matches!(
                    BoardProfile::from_toml_str(&text),
                    Err(EcError::InvalidBoard(_))
                ),
                "dropping only {line:?} must be rejected"
            );
        }
        // Only one array present is rejected too.
        let one =
            shared_curve_toml() + "curve_speed_regs = [0x8A, 0x8B, 0x8C, 0x8D, 0x8E, 0x8F, 0x90]\n";
        assert!(matches!(
            BoardProfile::from_toml_str(&one),
            Err(EcError::InvalidBoard(_))
        ));
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("msi-oxide-ec-boards-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn registry_builtin_and_missing_dir() {
        let r = BoardRegistry::builtin();
        assert_eq!(
            r.find_for_firmware("14C4EMS1.116").unwrap().board_id,
            "MS-14C4"
        );
        assert!(r.find_for_firmware("16V5EMS1.107").is_none());
        let r = BoardRegistry::load(Some(Path::new(r"Z:\definitely\missing\boards")));
        assert_eq!(r.profiles().len(), 1);
        assert!(r.load_errors().is_empty());
        assert!(!r.is_external(r.find_for_firmware("14C4EMS1.1").unwrap()));
        assert_eq!(
            BoardRegistry::load(None).profiles(),
            BoardRegistry::builtin().profiles()
        );
    }

    #[test]
    fn registry_external_files_take_precedence() {
        let d = temp_dir("prec");
        // Override of the built-in board (same board_id, different model).
        std::fs::write(
            d.join("ms-14c4.toml"),
            MS_14C4_TOML.replace("Prestige 14Evo A11M", "Overridden"),
        )
        .unwrap();
        // A brand-new dual-fan board.
        std::fs::write(
            d.join("ms-16v5.toml"),
            dual_fan_toml()
                .replace("MS-14C4", "MS-16V5")
                .replace("14C4EMS1.", "16V5EMS1."),
        )
        .unwrap();
        std::fs::write(d.join("broken.toml"), "board_id = ").unwrap();
        std::fs::write(d.join("notes.txt"), "ignored").unwrap();

        let r = BoardRegistry::load(Some(&d));
        assert_eq!(r.profiles().len(), 2, "override replaces the built-in");
        let b = r.find_for_firmware("14C4EMS1.116").unwrap();
        assert_eq!(b.model, "Overridden");
        assert!(r.is_external(b));
        let g = r.find_for_firmware("16V5EMS1.107").unwrap();
        assert_eq!(g.fan_count, 2);
        assert_eq!(r.load_errors().len(), 1);
        assert!(r.load_errors()[0].0.ends_with("broken.toml"));
        assert!(r.known_prefixes().contains(&"16V5EMS1.".to_string()));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn registry_drafts_are_fallback_only() {
        let d = temp_dir("drafts");
        let drafts = d.join("drafts");
        std::fs::create_dir_all(&drafts).unwrap();
        // A draft trying to shadow MS-14C4 must NOT override the embedded profile.
        std::fs::write(
            drafts.join("draft-ms-14c4.toml"),
            MS_14C4_TOML.replace("Prestige 14Evo A11M", "DraftShadow"),
        )
        .unwrap();
        // A draft for an unknown board IS loaded as fallback.
        std::fs::write(
            drafts.join("draft-ms-16v5.toml"),
            dual_fan_toml()
                .replace("MS-14C4", "MS-16V5")
                .replace("14C4EMS1.", "16V5EMS1.107"),
        )
        .unwrap();

        let r = BoardRegistry::load(Some(&d));
        let builtin = r.find_for_firmware("14C4EMS1.116").unwrap();
        assert_eq!(builtin.model, "Prestige 14Evo A11M");
        assert!(!r.is_draft(builtin));

        let draft = r.find_for_firmware("16V5EMS1.107").unwrap();
        assert_eq!(draft.board_id, "MS-16V5");
        assert!(r.is_draft(draft));
        assert!(!r.is_external(draft));
        assert_eq!(
            r.source_path(draft),
            Some(drafts.join("draft-ms-16v5.toml").as_path())
        );
        assert_eq!(r.source_path(builtin), None);

        let m = r.find_match("16V5EMS1.107").unwrap();
        assert!(m.is_draft);
        assert_eq!(m.profile.board_id, "MS-16V5");
        assert_eq!(m.source_path, Some(drafts.join("draft-ms-16v5.toml")));
        let m = r.find_match("14C4EMS1.116").unwrap();
        assert!(!m.is_draft);
        assert_eq!(m.source_path, None);
        assert!(r.find_match("XXXXEMS1.000").is_none());
        let _ = std::fs::remove_dir_all(&d);
    }
}
