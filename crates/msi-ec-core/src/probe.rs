//! Hardware probe: reads the well-known MSI EC register banks of an unknown
//! board and produces a draft `boards/<slug>.toml` plus a PR-ready Markdown
//! hardware report.
//!
//! [`run_probe_readonly`] never writes. [`run_probe_with_write_check`]
//! additionally performs a reversible write test on the Shift register
//! (`0xD2`) and the top CPU curve point (`0x78`); a drop guard restores the
//! original bytes on every exit path (success, error or panic).

use std::fmt::Write as _;
use std::thread;
use std::time::Duration;

use crate::backend::EcBackend;
use crate::board::{BoardProfile, DownThresholdMode, RpmFormula};
use crate::error::Result;

/// Register layout of one fan bank (sensors + 7-point curve).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BankRegs {
    pub temp: u8,
    pub pct: u8,
    pub rpm_high: u8,
    pub rpm_low: u8,
    pub up: [u8; 6],
    pub down: [u8; 6],
    pub speeds: [u8; 7],
}

/// Standard MSI CPU fan bank.
pub const CPU_BANK: BankRegs = BankRegs {
    temp: 0x68,
    pct: 0x71,
    rpm_high: 0xC8,
    rpm_low: 0xC9,
    up: [0x6A, 0x6B, 0x6C, 0x6D, 0x6E, 0x6F],
    down: [0x7A, 0x7B, 0x7C, 0x7D, 0x7E, 0x7F],
    speeds: [0x72, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78],
};

/// Standard MSI GPU / fan-2 bank.
pub const GPU_BANK: BankRegs = BankRegs {
    temp: 0x80,
    pct: 0x89,
    rpm_high: 0xCA,
    rpm_low: 0xCB,
    up: [0x82, 0x83, 0x84, 0x85, 0x86, 0x87],
    down: [0x92, 0x93, 0x94, 0x95, 0x96, 0x97],
    speeds: [0x8A, 0x8B, 0x8C, 0x8D, 0x8E, 0x8F, 0x90],
};

/// Tachometer constant used by every MSI board verified so far.
pub const DEFAULT_RPM_MULTIPLIER: u32 = 478_000;

pub const SHIFT_REG: u8 = 0xD2;
pub const FAN_MODE_REG: u8 = 0xD4;
pub const COOLER_BOOST_REG: u8 = 0x98;
pub const CHARGE_LIMIT_REG: u8 = 0xD7;
pub const KEYBOARD_BACKLIGHT_REG: u8 = 0xD3;
pub const FN_SWAP_REG: u8 = 0xE8;
pub const WEBCAM_REG: u8 = 0x2E;
pub const WEBCAM_BLOCK_REG: u8 = 0x2F;
pub const LED_REG_A: u8 = 0x2C;
pub const LED_REG_B: u8 = 0x2D;
pub const USB_SHARE_REG: u8 = 0xBF;

/// MSI-default Shift values: max battery, silent, balanced, high performance.
const DEFAULT_SHIFT: [u8; 4] = [0xC2, 0xC1, 0xC0, 0xC4];
/// MSI-default fan mode values: auto, silent, basic, advanced.
const DEFAULT_FAN_MODES: [u8; 4] = [0x0D, 0x1D, 0x4D, 0x8D];
/// Minimum gap between probe writes on real hardware.
const WRITE_SETTLE: Duration = Duration::from_millis(15);

/// Board identity from SMBIOS (`Win32_BaseBoard` / `Win32_ComputerSystem`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SmbiosInfo {
    pub manufacturer: String,
    pub model: String,
    pub board_id: String,
}

/// Raw contents of one fan bank.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FanBankProbe {
    pub regs: BankRegs,
    pub temp_c: u8,
    pub fan_pct: u8,
    pub rpm_raw: u16,
    pub up: [u8; 6],
    pub down: [u8; 6],
    pub speeds: [u8; 7],
}

impl FanBankProbe {
    pub fn read<B: EcBackend + ?Sized>(backend: &B, regs: BankRegs) -> Result<Self> {
        let mut up = [0; 6];
        let mut down = [0; 6];
        let mut speeds = [0; 7];
        for (d, r) in up.iter_mut().zip(regs.up) {
            *d = backend.read_byte(r)?;
        }
        for (d, r) in down.iter_mut().zip(regs.down) {
            *d = backend.read_byte(r)?;
        }
        for (d, r) in speeds.iter_mut().zip(regs.speeds) {
            *d = backend.read_byte(r)?;
        }
        let hi = backend.read_byte(regs.rpm_high)?;
        let lo = backend.read_byte(regs.rpm_low)?;
        Ok(Self {
            regs,
            temp_c: backend.read_byte(regs.temp)?,
            fan_pct: backend.read_byte(regs.pct)?,
            rpm_raw: u16::from_be_bytes([hi, lo]),
            up,
            down,
            speeds,
        })
    }

    /// RPM using [`DEFAULT_RPM_MULTIPLIER`].
    pub fn rpm(&self) -> u16 {
        RpmFormula::PeriodDivisor.compute(DEFAULT_RPM_MULTIPLIER, self.rpm_raw)
    }

    /// False when the bank's live sensors are all zero (or all `0xFF`):
    /// nothing is wired to it.
    pub fn looks_present(&self) -> bool {
        let dead = |v: u8| v == 0 || v == 0xFF;
        let rpm_dead = self.rpm_raw == 0 || self.rpm_raw == 0xFFFF;
        !(dead(self.temp_c) && dead(self.fan_pct) && rpm_dead)
    }
}

/// Raw single-byte control registers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControlRegisters {
    pub shift: u8,
    pub fan_mode: u8,
    pub cooler_boost: u8,
    pub charge_limit: u8,
    pub keyboard_backlight: u8,
    pub fn_swap: u8,
    pub webcam: u8,
    pub webcam_block: u8,
    pub led_a: u8,
    pub led_b: u8,
    pub usb_share: u8,
}

impl ControlRegisters {
    fn read<B: EcBackend + ?Sized>(b: &B) -> Result<Self> {
        Ok(Self {
            shift: b.read_byte(SHIFT_REG)?,
            fan_mode: b.read_byte(FAN_MODE_REG)?,
            cooler_boost: b.read_byte(COOLER_BOOST_REG)?,
            charge_limit: b.read_byte(CHARGE_LIMIT_REG)?,
            keyboard_backlight: b.read_byte(KEYBOARD_BACKLIGHT_REG)?,
            fn_swap: b.read_byte(FN_SWAP_REG)?,
            webcam: b.read_byte(WEBCAM_REG)?,
            webcam_block: b.read_byte(WEBCAM_BLOCK_REG)?,
            led_a: b.read_byte(LED_REG_A)?,
            led_b: b.read_byte(LED_REG_B)?,
            usb_share: b.read_byte(USB_SHARE_REG)?,
        })
    }

    /// `offset 0x80 + 1..=100 %`.
    pub fn charge_limit_pct(&self) -> Option<u8> {
        self.charge_limit
            .checked_sub(0x80)
            .filter(|p| (1..=100).contains(p))
    }

    /// `base 0x80 + 0..=3`.
    pub fn keyboard_level(&self) -> Option<u8> {
        self.keyboard_backlight
            .checked_sub(0x80)
            .filter(|l| *l <= 3)
    }
}

/// Outcome of one reversible write test.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteCheck {
    pub reg: u8,
    pub what: &'static str,
    pub original: u8,
    pub test_value: u8,
    pub read_back: u8,
    /// Value read after writing `original` back.
    pub restored_value: u8,
}

impl WriteCheck {
    pub fn writable(&self) -> bool {
        self.read_back == self.test_value
    }

    pub fn restored(&self) -> bool {
        self.restored_value == self.original
    }
}

/// Everything learned about the board.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeReport {
    pub smbios: SmbiosInfo,
    pub firmware: String,
    pub cpu_fan: FanBankProbe,
    /// `None` when the down registers fit neither encoding.
    pub down_threshold_mode: Option<DownThresholdMode>,
    /// The GPU bank is always read; see [`Self::has_gpu_fan`].
    pub gpu_fan: FanBankProbe,
    pub has_gpu_fan: bool,
    pub controls: ControlRegisters,
    /// Empty for a read-only probe.
    pub write_checks: Vec<WriteCheck>,
    pub notes: Vec<String>,
}

/// `Offset` when every down register is a small delta (`<= 25` and below
/// half its up threshold); otherwise `Absolute` when the down registers are
/// monotonic and each sits below its up threshold; otherwise `None`.
pub fn detect_down_threshold_mode(up: &[u8; 6], down: &[u8; 6]) -> Option<DownThresholdMode> {
    let offset = up.iter().zip(down).all(|(&u, &d)| d <= 25 && d < u / 2);
    if offset {
        return Some(DownThresholdMode::Offset);
    }
    let monotonic = down.windows(2).all(|w| w[0] <= w[1]);
    let below = up.iter().zip(down).all(|(&u, &d)| d < u);
    (monotonic && below).then_some(DownThresholdMode::Absolute)
}

/// Reads every probed register; never writes.
pub fn run_probe_readonly<B: EcBackend + ?Sized>(
    backend: &B,
    smbios: SmbiosInfo,
) -> Result<ProbeReport> {
    let firmware = backend
        .read_firmware_version()?
        .trim_matches(|c: char| c.is_whitespace() || c == '\0')
        .to_owned();
    let cpu_fan = FanBankProbe::read(backend, CPU_BANK)?;
    let gpu_fan = FanBankProbe::read(backend, GPU_BANK)?;
    let controls = ControlRegisters::read(backend)?;
    let down_threshold_mode = detect_down_threshold_mode(&cpu_fan.up, &cpu_fan.down);
    let has_gpu_fan = gpu_fan.looks_present();

    let mut notes = Vec::new();
    if firmware.is_empty() {
        notes.push("EC firmware string is empty; firmware_prefixes uses a placeholder.".into());
    }
    if !cpu_fan.looks_present() {
        notes.push(
            "CPU fan bank (0x68/0x71/0xC8) reads all zeros: this board may use a \
             different register layout. Do not use the draft profile as-is."
                .into(),
        );
    }
    if down_threshold_mode.is_none() {
        notes.push(format!(
            "Down-threshold encoding undetermined (up {:?}, down {:?}); the draft assumes `offset`.",
            cpu_fan.up, cpu_fan.down
        ));
    }
    if !DEFAULT_SHIFT.contains(&controls.shift) {
        notes.push(format!(
            "Shift register 0x{SHIFT_REG:02X} holds 0x{:02X}, not an MSI-default value; \
             verify [shift_modes] before use.",
            controls.shift
        ));
    }
    if !DEFAULT_FAN_MODES.contains(&controls.fan_mode) {
        notes.push(format!(
            "Fan mode register 0x{FAN_MODE_REG:02X} holds 0x{:02X}, not an MSI-default value; \
             verify [fan_modes] before use.",
            controls.fan_mode
        ));
    }
    Ok(ProbeReport {
        smbios,
        firmware,
        cpu_fan,
        down_threshold_mode,
        gpu_fan,
        has_gpu_fan,
        controls,
        write_checks: Vec::new(),
        notes,
    })
}

/// Restores saved bytes when dropped, so a failed or panicking write test
/// never leaves a probe value in the EC.
struct RestoreGuard<'a, B: EcBackend + ?Sized> {
    backend: &'a B,
    saved: Vec<(u8, u8)>,
}

impl<B: EcBackend + ?Sized> Drop for RestoreGuard<'_, B> {
    fn drop(&mut self) {
        for (reg, val) in self.saved.drain(..).rev() {
            if let Err(e) = self.backend.write_byte(reg, val) {
                tracing::error!(reg, val, "probe: failed to restore original EC byte: {e}");
            }
        }
    }
}

fn write_test<B: EcBackend + ?Sized>(
    guard: &mut RestoreGuard<'_, B>,
    reg: u8,
    what: &'static str,
    test_value: u8,
    settle: Duration,
) -> Result<WriteCheck> {
    let b = guard.backend;
    let original = b.read_byte(reg)?;
    // Armed before the first write: any failure below restores `original`.
    guard.saved.push((reg, original));
    b.write_byte(reg, test_value)?;
    thread::sleep(settle);
    let read_back = b.read_byte(reg)?;
    thread::sleep(settle);
    b.write_byte(reg, original)?;
    thread::sleep(settle);
    let restored_value = b.read_byte(reg)?;
    if restored_value == original {
        guard.saved.pop();
    }
    Ok(WriteCheck {
        reg,
        what,
        original,
        test_value,
        read_back,
        restored_value,
    })
}

pub(crate) fn run_probe_with_write_check_timed<B: EcBackend + ?Sized>(
    backend: &B,
    smbios: SmbiosInfo,
    settle: Duration,
) -> Result<ProbeReport> {
    let mut report = run_probe_readonly(backend, smbios)?;
    let shift_test = if report.controls.shift == 0xC0 {
        0xC1
    } else {
        0xC0
    };
    let top = report.cpu_fan.speeds[6];
    let speed_test = if top > 0 { top - 1 } else { 1 };
    let mut guard = RestoreGuard {
        backend,
        saved: Vec::new(),
    };
    let checks = [
        (SHIFT_REG, "shift mode", shift_test),
        (CPU_BANK.speeds[6], "top CPU curve point", speed_test),
    ];
    for (reg, what, val) in checks {
        let c = write_test(&mut guard, reg, what, val, settle)?;
        if !c.writable() {
            report.notes.push(format!(
                "Write test on 0x{reg:02X} ({what}): wrote 0x{val:02X} but read back 0x{:02X}.",
                c.read_back
            ));
        }
        if !c.restored() {
            report.notes.push(format!(
                "Write test on 0x{reg:02X} ({what}): restore read back 0x{:02X} instead of 0x{:02X}; \
                 the guard retried the restore.",
                c.restored_value, c.original
            ));
        }
        report.write_checks.push(c);
    }
    drop(guard);
    Ok(report)
}

/// [`run_probe_readonly`] plus a reversible write test on `0xD2` (Shift)
/// and `0x78` (top CPU curve point). The original bytes are always restored.
pub fn run_probe_with_write_check<B: EcBackend + ?Sized>(
    backend: &B,
    smbios: SmbiosInfo,
) -> Result<ProbeReport> {
    run_probe_with_write_check_timed(backend, smbios, WRITE_SETTLE)
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

fn hex(v: u8) -> String {
    format!("0x{v:02X}")
}

fn hex_list(regs: &[u8]) -> String {
    let items: Vec<String> = regs.iter().map(|r| hex(*r)).collect();
    format!("[{}]", items.join(", "))
}

fn dec_list(vals: &[u8]) -> String {
    let items: Vec<String> = vals.iter().map(u8::to_string).collect();
    format!("[{}]", items.join(", "))
}

fn toml_str(s: &str) -> String {
    toml::Value::String(s.to_owned()).to_string()
}

fn usable(s: &str) -> Option<&str> {
    let s = s.trim();
    let junk = [
        "",
        "default string",
        "to be filled by o.e.m.",
        "not applicable",
        "none",
    ];
    (!junk.contains(&s.to_ascii_lowercase().as_str())).then_some(s)
}

fn mode_name(m: DownThresholdMode) -> &'static str {
    match m {
        DownThresholdMode::Offset => "offset",
        DownThresholdMode::Absolute => "absolute",
    }
}

impl ProbeReport {
    pub fn fan_count(&self) -> u8 {
        if self.has_gpu_fan {
            2
        } else {
            1
        }
    }

    /// SMBIOS baseboard id, else `MS-` + the first four firmware characters
    /// (MSI firmware names start with the board number, e.g. `14C4EMS1.116`).
    pub fn board_id(&self) -> String {
        if let Some(id) = usable(&self.smbios.board_id) {
            return id.to_owned();
        }
        let head: String = self
            .firmware
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .take(4)
            .collect();
        if head.len() == 4 {
            format!("MS-{}", head.to_ascii_uppercase())
        } else {
            "UNKNOWN".into()
        }
    }

    pub fn model(&self) -> String {
        usable(&self.smbios.model)
            .unwrap_or("Unknown MSI laptop")
            .to_owned()
    }

    /// File-name slug for `boards/<slug>.toml`, e.g. `ms-14c4`.
    pub fn slug(&self) -> String {
        let mut out = String::new();
        for c in self.board_id().chars() {
            if c.is_ascii_alphanumeric() {
                out.push(c.to_ascii_lowercase());
            } else if !out.ends_with('-') {
                out.push('-');
            }
        }
        let out = out.trim_matches('-').to_owned();
        if out.is_empty() {
            "unknown-board".into()
        } else {
            out
        }
    }

    /// Everything up to and including the last `.` of the firmware string
    /// (`14C4EMS1.116` -> `14C4EMS1.`).
    pub fn firmware_prefix(&self) -> String {
        let fw = self.firmware.trim();
        if fw.is_empty() {
            return "UNKNOWN".into();
        }
        match fw.rfind('.') {
            Some(i) if i > 0 => fw[..=i].to_owned(),
            _ => fw.to_owned(),
        }
    }

    fn mode_or_default(&self) -> DownThresholdMode {
        self.down_threshold_mode
            .unwrap_or(DownThresholdMode::Offset)
    }

    /// A draft `boards/<slug>.toml`. It always parses with
    /// [`BoardProfile::from_toml_str`] and passes `validate()`; the values
    /// that cannot be measured read-only (mode encodings) are MSI defaults
    /// and are marked for review.
    pub fn to_draft_toml(&self) -> String {
        let c = &self.cpu_fan;
        let ctl = &self.controls;
        let max_speed = |speeds: &[u8; 7]| speeds.iter().copied().max().unwrap_or(0).max(150);
        let mut t = String::new();
        let _ = writeln!(
            t,
            "# DRAFT board profile generated by `msi-ec-daemon probe`."
        );
        let _ = writeln!(
            t,
            "# SMBIOS: manufacturer={:?} model={:?} board={:?}; EC firmware {:?}.",
            self.smbios.manufacturer, self.smbios.model, self.smbios.board_id, self.firmware
        );
        let _ = writeln!(
            t,
            "# Review before use: [shift_modes] / [fan_modes] are MSI defaults, not measured."
        );
        let _ = writeln!(t, "#");
        let _ = writeln!(
            t,
            "# TOML assigns every key after a `[table]` header to that table, so all"
        );
        let _ = writeln!(t, "# top-level keys come first.\n");
        let _ = writeln!(t, "board_id = {}", toml_str(&self.board_id()));
        let _ = writeln!(t, "model = {}", toml_str(&self.model()));
        let _ = writeln!(
            t,
            "firmware_prefixes = [{}]",
            toml_str(&self.firmware_prefix())
        );
        let _ = writeln!(t, "fan_count = {}\n", self.fan_count());

        let _ = writeln!(
            t,
            "# Live sensor & RPM registers (observed: {} C, {} %, {} rpm)",
            c.temp_c,
            c.fan_pct,
            c.rpm()
        );
        let _ = writeln!(t, "cpu_temp_reg = {}", hex(c.regs.temp));
        let _ = writeln!(t, "cpu_fan_pct_reg = {}", hex(c.regs.pct));
        let _ = writeln!(t, "fan_rpm_high_reg = {}", hex(c.regs.rpm_high));
        let _ = writeln!(t, "fan_rpm_low_reg = {}", hex(c.regs.rpm_low));
        let _ = writeln!(t, "rpm_multiplier = {DEFAULT_RPM_MULTIPLIER}\n");

        let _ = writeln!(
            t,
            "# 7-point CPU fan curve (observed up {} / down {} / speeds {})",
            dec_list(&c.up),
            dec_list(&c.down),
            dec_list(&c.speeds)
        );
        let _ = writeln!(t, "up_threshold_regs = {}", hex_list(&c.regs.up));
        let _ = writeln!(t, "down_threshold_regs = {}", hex_list(&c.regs.down));
        let _ = writeln!(
            t,
            "down_threshold_mode = \"{}\"{}",
            mode_name(self.mode_or_default()),
            if self.down_threshold_mode.is_some() {
                "  # detected"
            } else {
                "  # UNDETERMINED - verify"
            }
        );
        let _ = writeln!(t, "curve_speed_regs = {}", hex_list(&c.regs.speeds));
        let _ = writeln!(t, "min_speed = 0");
        let _ = writeln!(t, "max_speed = {}\n", max_speed(&c.speeds));

        let _ = writeln!(
            t,
            "shift_mode_reg = {}  # observed {}",
            hex(SHIFT_REG),
            hex(ctl.shift)
        );
        let _ = writeln!(
            t,
            "fan_mode_reg = {}  # observed {}",
            hex(FAN_MODE_REG),
            hex(ctl.fan_mode)
        );
        let _ = writeln!(
            t,
            "cooler_boost_reg = {}  # observed {}",
            hex(COOLER_BOOST_REG),
            hex(ctl.cooler_boost)
        );
        let _ = writeln!(t, "cooler_boost_mask = 0x80\n");

        let _ = writeln!(t, "[shift_modes]");
        for (k, v) in ["max_battery", "silent", "balanced", "high_performance"]
            .iter()
            .zip(DEFAULT_SHIFT)
        {
            let _ = writeln!(t, "{k} = {}", hex(v));
        }
        let _ = writeln!(t, "\n[fan_modes]");
        for (k, v) in ["auto", "silent", "basic", "advanced"]
            .iter()
            .zip(DEFAULT_FAN_MODES)
        {
            let _ = writeln!(t, "{k} = {}", hex(v));
        }

        if let Some(p) = ctl.charge_limit_pct() {
            let _ = writeln!(
                t,
                "\n# Battery charge limit (observed {} = 0x80 + {p} %)",
                hex(ctl.charge_limit)
            );
            let _ = writeln!(
                t,
                "[charge_limit]\nreg = {}\noffset = 0x80\nmin_pct = 50\nmax_pct = 100",
                hex(CHARGE_LIMIT_REG)
            );
        }
        if let Some(l) = ctl.keyboard_level() {
            let _ = writeln!(
                t,
                "\n# Keyboard backlight (observed {} = level {l})",
                hex(ctl.keyboard_backlight)
            );
            let _ = writeln!(
                t,
                "[keyboard_backlight]\nreg = {}\nbase = 0x80\nmax_level = 3",
                hex(KEYBOARD_BACKLIGHT_REG)
            );
        }
        if ctl.fn_swap != 0xFF {
            let _ = writeln!(
                t,
                "\n# Win/Fn swap bitfield (observed {})",
                hex(ctl.fn_swap)
            );
            let _ = writeln!(
                t,
                "[fn_swap]\nreg = {}\nmask = 0x10\nswapped_bits = 0x10\nnormal_bits = 0x00",
                hex(FN_SWAP_REG)
            );
        }
        if self.has_gpu_fan {
            let g = &self.gpu_fan;
            let _ = writeln!(
                t,
                "\n# Second (GPU) fan (observed {} C, {} %, {} rpm; up {} / down {} / speeds {})",
                g.temp_c,
                g.fan_pct,
                g.rpm(),
                dec_list(&g.up),
                dec_list(&g.down),
                dec_list(&g.speeds)
            );
            let _ = writeln!(t, "[gpu_fan]");
            let _ = writeln!(t, "temp_reg = {}", hex(g.regs.temp));
            let _ = writeln!(t, "fan_pct_reg = {}", hex(g.regs.pct));
            let _ = writeln!(t, "rpm_high_reg = {}", hex(g.regs.rpm_high));
            let _ = writeln!(t, "rpm_low_reg = {}", hex(g.regs.rpm_low));
            let _ = writeln!(t, "rpm_multiplier = {DEFAULT_RPM_MULTIPLIER}");
            let _ = writeln!(t, "up_threshold_regs = {}", hex_list(&g.regs.up));
            let _ = writeln!(t, "down_threshold_regs = {}", hex_list(&g.regs.down));
            let _ = writeln!(t, "curve_speed_regs = {}", hex_list(&g.regs.speeds));
            let _ = writeln!(t, "min_speed = 0");
            let _ = writeln!(t, "max_speed = {}", max_speed(&g.speeds));
        }
        let _ = writeln!(
            t,
            "\n# Unverified bitfields: uncomment once confirmed on this board.\n\
             # Webcam (observed {} / block {})\n\
             # [webcam]\n# reg = {}\n# mask = 0x02\n# enabled_bits = 0x02\n# disabled_bits = 0x00\n\
             # USB power share (observed {})\n\
             # [usb_share]\n# reg = {}\n# mask = 0x20\n# enabled_bits = 0x20\n# disabled_bits = 0x00",
            hex(ctl.webcam),
            hex(ctl.webcam_block),
            hex(WEBCAM_REG),
            hex(ctl.usb_share),
            hex(USB_SHARE_REG)
        );
        t
    }

    /// GitHub PR-ready hardware summary (includes the draft profile).
    pub fn to_markdown_report(&self) -> String {
        let mut m = String::new();
        let ctl = &self.controls;
        let _ = writeln!(
            m,
            "## Hardware report: {} ({})\n",
            self.model(),
            self.board_id()
        );
        let _ = writeln!(m, "| Field | Value |\n|---|---|");
        let row = |m: &mut String, k: &str, v: &str| {
            let _ = writeln!(m, "| {k} | {} |", v.replace('|', "\\|"));
        };
        row(
            &mut m,
            "Manufacturer",
            usable(&self.smbios.manufacturer).unwrap_or("unknown"),
        );
        row(&mut m, "Model", &self.model());
        row(&mut m, "Board", &self.board_id());
        row(&mut m, "EC firmware", &format!("`{}`", self.firmware));
        row(&mut m, "Fans", &self.fan_count().to_string());
        row(
            &mut m,
            "Down-threshold mode",
            &match self.down_threshold_mode {
                Some(d) => format!("{} (detected)", mode_name(d)),
                None => "undetermined".into(),
            },
        );
        row(
            &mut m,
            "Probe",
            if self.write_checks.is_empty() {
                "read-only"
            } else {
                "read + reversible write test"
            },
        );

        let bank = |m: &mut String, title: &str, b: &FanBankProbe| {
            let _ = writeln!(m, "\n### {title}\n");
            let _ = writeln!(m, "| Item | Registers | Value |\n|---|---|---|");
            let _ = writeln!(
                m,
                "| Temperature | `{}` | {} °C |",
                hex(b.regs.temp),
                b.temp_c
            );
            let _ = writeln!(m, "| Fan duty | `{}` | {} % |", hex(b.regs.pct), b.fan_pct);
            let _ = writeln!(
                m,
                "| Fan RPM | `{}:{}` | raw 0x{:04X} = {} rpm |",
                hex(b.regs.rpm_high),
                hex(b.regs.rpm_low),
                b.rpm_raw,
                b.rpm()
            );
            let _ = writeln!(
                m,
                "| Up thresholds | `{}..{}` | {} |",
                hex(b.regs.up[0]),
                hex(b.regs.up[5]),
                dec_list(&b.up)
            );
            let _ = writeln!(
                m,
                "| Down thresholds | `{}..{}` | {} |",
                hex(b.regs.down[0]),
                hex(b.regs.down[5]),
                dec_list(&b.down)
            );
            let _ = writeln!(
                m,
                "| Curve speeds | `{}..{}` | {} |",
                hex(b.regs.speeds[0]),
                hex(b.regs.speeds[6]),
                dec_list(&b.speeds)
            );
        };
        bank(&mut m, "CPU fan bank", &self.cpu_fan);
        bank(
            &mut m,
            if self.has_gpu_fan {
                "GPU / fan 2 bank (detected)"
            } else {
                "GPU / fan 2 bank (not present)"
            },
            &self.gpu_fan,
        );

        let _ = writeln!(m, "\n### Control registers\n");
        let _ = writeln!(
            m,
            "| Register | Purpose | Raw | Decoded (MSI defaults) |\n|---|---|---|---|"
        );
        let shift_name = match ctl.shift {
            0xC2 => "max battery",
            0xC1 => "silent",
            0xC0 => "balanced",
            0xC4 => "high performance",
            _ => "unknown",
        };
        let fan_name = match ctl.fan_mode {
            0x0D => "auto",
            0x1D => "silent",
            0x4D => "basic",
            0x8D => "advanced",
            _ => "unknown",
        };
        let on_off = |b: bool| if b { "on" } else { "off" };
        let rows: Vec<(u8, &str, u8, String)> = vec![
            (SHIFT_REG, "Shift mode", ctl.shift, shift_name.into()),
            (FAN_MODE_REG, "Fan mode", ctl.fan_mode, fan_name.into()),
            (
                COOLER_BOOST_REG,
                "Cooler Boost (bit 7)",
                ctl.cooler_boost,
                on_off(ctl.cooler_boost & 0x80 != 0).into(),
            ),
            (
                CHARGE_LIMIT_REG,
                "Charge limit",
                ctl.charge_limit,
                ctl.charge_limit_pct()
                    .map_or("n/a".into(), |p| format!("{p} %")),
            ),
            (
                KEYBOARD_BACKLIGHT_REG,
                "Keyboard backlight",
                ctl.keyboard_backlight,
                ctl.keyboard_level()
                    .map_or("n/a".into(), |l| format!("level {l}")),
            ),
            (
                FN_SWAP_REG,
                "Win/Fn swap (bit 4)",
                ctl.fn_swap,
                on_off(ctl.fn_swap & 0x10 != 0).into(),
            ),
            (
                WEBCAM_REG,
                "Webcam (bit 1)",
                ctl.webcam,
                on_off(ctl.webcam & 0x02 != 0).into(),
            ),
            (
                WEBCAM_BLOCK_REG,
                "Webcam block (bit 1)",
                ctl.webcam_block,
                on_off(ctl.webcam_block & 0x02 != 0).into(),
            ),
            (
                LED_REG_A,
                "LEDs (mic mute / mute)",
                ctl.led_a,
                format!("0b{:08b}", ctl.led_a),
            ),
            (
                LED_REG_B,
                "LEDs (mic mute / mute)",
                ctl.led_b,
                format!("0b{:08b}", ctl.led_b),
            ),
            (
                USB_SHARE_REG,
                "USB power share (bit 5)",
                ctl.usb_share,
                on_off(ctl.usb_share & 0x20 != 0).into(),
            ),
        ];
        for (reg, what, raw, decoded) in rows {
            let _ = writeln!(
                m,
                "| `{}` | {what} | `{}` | {decoded} |",
                hex(reg),
                hex(raw)
            );
        }

        if !self.write_checks.is_empty() {
            let _ = writeln!(m, "\n### Reversible write test\n");
            let _ = writeln!(
                m,
                "| Register | Purpose | Original | Wrote | Read back | Restored |\n|---|---|---|---|---|---|"
            );
            for c in &self.write_checks {
                let _ = writeln!(
                    m,
                    "| `{}` | {} | `{}` | `{}` | `{}` {} | `{}` {} |",
                    hex(c.reg),
                    c.what,
                    hex(c.original),
                    hex(c.test_value),
                    hex(c.read_back),
                    if c.writable() { "✅" } else { "❌" },
                    hex(c.restored_value),
                    if c.restored() { "✅" } else { "❌" },
                );
            }
        }

        if !self.notes.is_empty() {
            let _ = writeln!(m, "\n### Notes\n");
            for n in &self.notes {
                let _ = writeln!(m, "- {n}");
            }
        }

        let _ = writeln!(
            m,
            "\n<details><summary>Draft <code>boards/{}.toml</code></summary>\n\n```toml\n{}```\n\n</details>",
            self.slug(),
            self.to_draft_toml()
        );
        m
    }

    /// Parses [`Self::to_draft_toml`] back into a validated profile.
    pub fn draft_profile(&self) -> Result<BoardProfile> {
        BoardProfile::from_toml_str(&self.to_draft_toml())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::MockEcBackend;
    use crate::error::EcError;

    fn smbios(board: &str, model: &str) -> SmbiosInfo {
        SmbiosInfo {
            manufacturer: "Micro-Star International Co., Ltd.".into(),
            model: model.into(),
            board_id: board.into(),
        }
    }

    fn poke_bank(
        m: &MockEcBackend,
        r: BankRegs,
        live: (u8, u8, u16),
        up: [u8; 6],
        down: [u8; 6],
        speeds: [u8; 7],
    ) {
        m.poke(r.temp, live.0);
        m.poke(r.pct, live.1);
        let [hi, lo] = live.2.to_be_bytes();
        m.poke(r.rpm_high, hi);
        m.poke(r.rpm_low, lo);
        for (reg, v) in r.up.iter().zip(up) {
            m.poke(*reg, v);
        }
        for (reg, v) in r.down.iter().zip(down) {
            m.poke(*reg, v);
        }
        for (reg, v) in r.speeds.iter().zip(speeds) {
            m.poke(*reg, v);
        }
    }

    /// Live MS-14C4 (14C4EMS1.116) style: single fan, offset hysteresis.
    fn ms_14c4_mock() -> MockEcBackend {
        let m = MockEcBackend::new("14C4EMS1.116");
        poke_bank(
            &m,
            CPU_BANK,
            (48, 30, 0x00C8),
            [50, 58, 65, 72, 80, 88],
            [4, 4, 4, 5, 5, 6],
            [0, 35, 50, 65, 80, 100, 150],
        );
        m.poke(SHIFT_REG, 0xC0);
        m.poke(FAN_MODE_REG, 0x0D);
        m.poke(COOLER_BOOST_REG, 0x02);
        m.poke(CHARGE_LIMIT_REG, 0xBC);
        m.poke(KEYBOARD_BACKLIGHT_REG, 0x80);
        m.poke(FN_SWAP_REG, 0x00);
        m
    }

    /// Dual-fan gaming board with absolute down thresholds.
    fn gaming_mock() -> MockEcBackend {
        let m = MockEcBackend::new("17S1IMS1.10A");
        poke_bank(
            &m,
            CPU_BANK,
            (62, 45, 0x0096),
            [55, 63, 70, 76, 82, 90],
            [48, 57, 64, 70, 76, 84],
            [0, 40, 55, 70, 85, 100, 120],
        );
        poke_bank(
            &m,
            GPU_BANK,
            (58, 40, 0x00A0),
            [55, 61, 67, 73, 79, 85],
            [50, 56, 62, 68, 74, 80],
            [0, 45, 60, 70, 85, 100, 110],
        );
        m.poke(SHIFT_REG, 0xC4);
        m.poke(FAN_MODE_REG, 0x8D);
        m.poke(COOLER_BOOST_REG, 0x80);
        m.poke(CHARGE_LIMIT_REG, 0xE4);
        m.poke(KEYBOARD_BACKLIGHT_REG, 0x00);
        m.poke(FN_SWAP_REG, 0xFF);
        m.poke(WEBCAM_REG, 0x0B);
        m.poke(USB_SHARE_REG, 0x28);
        m
    }

    #[test]
    fn detects_down_threshold_modes() {
        use DownThresholdMode::*;
        assert_eq!(
            detect_down_threshold_mode(&[50, 58, 65, 72, 80, 88], &[4, 4, 4, 5, 5, 6]),
            Some(Offset)
        );
        assert_eq!(
            detect_down_threshold_mode(&[55, 63, 70, 76, 82, 90], &[48, 57, 64, 70, 76, 84]),
            Some(Absolute)
        );
        // A delta of 26 is too large for an offset.
        assert_eq!(
            detect_down_threshold_mode(&[60, 70, 80, 85, 90, 95], &[26, 26, 26, 26, 26, 26]),
            Some(Absolute)
        );
        // Non-monotonic and too large: neither.
        assert_eq!(
            detect_down_threshold_mode(&[50, 58, 65, 72, 80, 88], &[45, 30, 60, 70, 78, 86]),
            None
        );
        // Down above up: neither.
        assert_eq!(
            detect_down_threshold_mode(&[50, 58, 65, 72, 80, 88], &[52, 60, 66, 73, 81, 89]),
            None
        );
        // All zeros (dead bank): neither.
        assert_eq!(detect_down_threshold_mode(&[0; 6], &[0; 6]), None);
    }

    #[test]
    fn single_fan_offset_board_ms_14c4_style() {
        let m = ms_14c4_mock();
        let r = run_probe_readonly(&m, smbios("MS-14C4", "Prestige 14Evo A11M")).unwrap();
        assert!(m.write_log().is_empty(), "read-only probe must not write");
        assert_eq!(r.firmware, "14C4EMS1.116");
        assert_eq!(r.down_threshold_mode, Some(DownThresholdMode::Offset));
        assert!(!r.has_gpu_fan);
        assert_eq!(r.fan_count(), 1);
        assert_eq!(r.cpu_fan.rpm(), 2390, "478000 / 0xC8");
        assert_eq!(r.controls.charge_limit_pct(), Some(60));
        assert_eq!(r.controls.keyboard_level(), Some(0));
        assert!(r.notes.is_empty(), "{:?}", r.notes);
        assert_eq!(r.slug(), "ms-14c4");
        assert_eq!(r.firmware_prefix(), "14C4EMS1.");

        // The draft reproduces the hand-written MS-14C4 profile exactly.
        let draft = r.draft_profile().unwrap();
        assert_eq!(draft, BoardProfile::ms_14c4());
        let md = r.to_markdown_report();
        assert!(md.contains("## Hardware report: Prestige 14Evo A11M (MS-14C4)"));
        assert!(md.contains("| Fans | 1 |"));
        assert!(md.contains("not present"));
        assert!(md.contains("```toml\n"));
    }

    #[test]
    fn dual_fan_absolute_gaming_board() {
        let m = gaming_mock();
        let r = run_probe_readonly(&m, smbios("MS-17S1", "Raider GE78HX")).unwrap();
        assert!(m.write_log().is_empty());
        assert_eq!(r.down_threshold_mode, Some(DownThresholdMode::Absolute));
        assert!(r.has_gpu_fan);
        assert_eq!(r.fan_count(), 2);
        assert_eq!(r.controls.charge_limit_pct(), Some(100));
        assert_eq!(r.controls.keyboard_level(), None);

        let b = r.draft_profile().unwrap();
        assert_eq!(b.board_id, "MS-17S1");
        assert_eq!(b.model, "Raider GE78HX");
        assert_eq!(b.firmware_prefixes, vec!["17S1IMS1.".to_string()]);
        assert_eq!(b.fan_count, 2);
        assert_eq!(b.down_threshold_mode, DownThresholdMode::Absolute);
        let g = b.gpu_fan.unwrap();
        assert_eq!(g.temp_reg, 0x80);
        assert_eq!(g.curve_speed_regs, Some(GPU_BANK.speeds));
        assert!(g.has_curve_regs());
        assert_eq!(g.rpm_formula, RpmFormula::PeriodDivisor);
        assert!(b.charge_limit.is_some());
        assert!(
            b.keyboard_backlight.is_none(),
            "0x00 is not a plausible backlight byte"
        );
        assert!(b.fn_swap.is_none(), "0xFF means unimplemented");
        assert!(
            b.webcam.is_none() && b.usb_share.is_none(),
            "bitfields stay commented out"
        );
        assert!(b.matches_firmware("17S1IMS1.10A"));

        // The decoded curve from the live bytes matches what the draft says.
        let curve = crate::curve::FanCurve::decode_from_regs(&b, |reg| Ok(m.peek(reg))).unwrap();
        assert_eq!(curve.down_deltas, [7, 6, 6, 6, 6, 6]);

        let md = r.to_markdown_report();
        assert!(md.contains("| Fans | 2 |"));
        assert!(md.contains("GPU / fan 2 bank (detected)"));
        assert!(md.contains("absolute (detected)"));
    }

    #[test]
    fn draft_toml_roundtrips_for_odd_inputs() {
        // Unknown layout: zeros everywhere, empty SMBIOS, weird firmware.
        let m = MockEcBackend::new("  \0");
        let r = run_probe_readonly(&m, SmbiosInfo::default()).unwrap();
        assert_eq!(r.down_threshold_mode, None);
        assert!(!r.has_gpu_fan);
        assert!(r.notes.len() >= 3, "{:?}", r.notes);
        let b = r.draft_profile().unwrap();
        assert_eq!(b.board_id, "UNKNOWN");
        assert_eq!(b.firmware_prefixes, vec!["UNKNOWN".to_string()]);
        assert_eq!(r.slug(), "unknown");

        // Quotes / backslashes in SMBIOS strings and speeds above 150.
        let m = gaming_mock();
        m.poke(CPU_BANK.speeds[6], 200);
        m.set_firmware("E16V5IMS.10B");
        let r = run_probe_readonly(&m, smbios("Default string", "Stealth \"16\" \\ AI")).unwrap();
        let b = r.draft_profile().unwrap();
        assert_eq!(b.model, "Stealth \"16\" \\ AI");
        assert_eq!(b.board_id, "MS-E16V");
        assert_eq!(b.max_speed, 200);
        assert_eq!(b.firmware_prefixes, vec!["E16V5IMS.".to_string()]);
        // Every draft is also stable through serialisation.
        let again = BoardProfile::from_toml_str(&toml::to_string(&b).unwrap()).unwrap();
        assert_eq!(again, b);
    }

    #[test]
    fn write_check_restores_original_bytes() {
        let m = ms_14c4_mock();
        let before = m.snapshot();
        let r =
            run_probe_with_write_check_timed(&m, smbios("MS-14C4", "x"), Duration::ZERO).unwrap();
        assert_eq!(m.snapshot(), before, "EC unchanged after the write test");
        assert_eq!(r.write_checks.len(), 2);
        assert!(r.write_checks.iter().all(|c| c.writable() && c.restored()));
        assert_eq!(r.write_checks[0].test_value, 0xC1);
        assert_eq!(r.write_checks[1].test_value, 149);
        assert_eq!(
            m.write_log(),
            vec![(0xD2, 0xC1), (0xD2, 0xC0), (0x78, 149), (0x78, 150)]
        );
        assert!(r.to_markdown_report().contains("Reversible write test"));
    }

    #[test]
    fn write_check_reports_read_only_registers() {
        let m = ms_14c4_mock();
        m.set_sticky_bits(SHIFT_REG, 0xFF, 0xC0);
        let r =
            run_probe_with_write_check_timed(&m, smbios("MS-14C4", "x"), Duration::ZERO).unwrap();
        assert!(!r.write_checks[0].writable());
        assert!(r.write_checks[0].restored());
        assert!(r.notes.iter().any(|n| n.contains("0xD2")));
        assert_eq!(m.peek(SHIFT_REG), 0xC0);
    }

    /// Fails the first read of `reg` after `test_value` is written to it.
    struct FailAfterWrite {
        inner: MockEcBackend,
        reg: u8,
        test_value: u8,
        armed: std::sync::atomic::AtomicBool,
    }

    impl EcBackend for FailAfterWrite {
        fn read_firmware_version(&self) -> Result<String> {
            self.inner.read_firmware_version()
        }
        fn read_byte(&self, reg: u8) -> Result<u8> {
            if reg == self.reg && self.armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
                return Err(EcError::Backend("injected".into()));
            }
            self.inner.read_byte(reg)
        }
        fn write_byte(&self, reg: u8, val: u8) -> Result<()> {
            // Arm on the probe's test write (not on the restore).
            if reg == self.reg && val == self.test_value {
                self.armed.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            self.inner.write_byte(reg, val)
        }
    }

    #[test]
    fn write_check_guard_restores_on_error() {
        // MS-14C4 mock: Shift 0xC0 -> test 0xC1; top speed 150 -> test 149.
        for (reg, test_value) in [(SHIFT_REG, 0xC1), (CPU_BANK.speeds[6], 149)] {
            let b = FailAfterWrite {
                inner: ms_14c4_mock(),
                reg,
                test_value,
                armed: false.into(),
            };
            let before = b.inner.snapshot();
            let err = run_probe_with_write_check_timed(&b, SmbiosInfo::default(), Duration::ZERO)
                .unwrap_err();
            assert!(matches!(err, EcError::Backend(_)));
            assert_eq!(b.inner.snapshot(), before, "guard restored 0x{reg:02X}");
            let log = b.inner.write_log();
            assert_eq!(log.last().map(|(r, _)| *r), Some(reg), "{log:x?}");
        }
    }
}
